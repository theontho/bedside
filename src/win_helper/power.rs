//! CPU power snapshots. The helper owns the energy baselines; clients only
//! see rounded watts at the sampling cadence, never counters or MSR numbers.
#![cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cpu {
    BareMetal,
    HyperVRoot,
}

impl Cpu {
    /// A recognized Hyper-V root can read the package, but even there
    /// virtual processor indices do not establish physical core identity.
    pub(super) fn detect(vendor: &[u8; 12], signature: u32, hypervisor: Option<([u32; 3], u32)>) -> Result<Self, State> {
        if vendor == b"GenuineIntel" {
            return Err(State::Intel);
        }
        let base = (signature >> 8) & 15;
        let family = base + if base == 15 { (signature >> 20) & 255 } else { 0 };
        let model = ((signature >> 12) & 0xf0) | ((signature >> 4) & 15);
        if vendor != b"AuthenticAMD" || !matches!((family, model), (0x17, 0x60 | 0x68 | 0x71) | (0x19, 0x21 | 0x40..=0x7f) | (0x1a, 0x40..=0x4f)) {
            return Err(State::Unsupported);
        }
        match hypervisor {
            None => Ok(Self::BareMetal),
            // "Microsoft Hv" and CreatePartitions.
            Some(([0x7263694d, 0x666f736f, 0x76482074], flags)) if flags & 1 != 0 => Ok(Self::HyperVRoot),
            _ => Err(State::Unsupported),
        }
    }

    /// Only the AMD energy MSRs. Keep the core restriction at dispatch too.
    pub(super) fn request(self, counter: Counter) -> Option<[u8; 40]> {
        let msr: u64 = match counter {
            Counter::Units => 0xc0010299,
            Counter::Package => 0xc001029b,
            Counter::Cores if self == Self::BareMetal => 0xc001029a,
            Counter::Cores => return None,
        };
        let mut buf = [0; 40];
        buf[..14].copy_from_slice(b"ioctl_read_msr");
        buf[32..].copy_from_slice(&msr.to_le_bytes());
        Some(buf)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Counter {
    Units,
    Package,
    Cores,
}

/// Validate RelationProcessorCore (0) and RelationProcessorPackage (3)
/// before selecting a single sibling from each core mask.
pub(super) fn core_masks(entries: impl Iterator<Item = (u32, usize)>, active: u32) -> Option<Vec<usize>> {
    let mut package = None;
    let mut seen = 0;
    let mut cores = Vec::new();
    for (relationship, mask) in entries {
        match relationship {
            0 => {
                if mask == 0 || seen & mask != 0 {
                    return None;
                }
                seen |= mask;
                cores.push(mask);
            }
            3 if package.is_none() => package = Some(mask),
            3 => return None,
            _ => {}
        }
    }
    (seen != 0 && Some(seen) == package && seen.count_ones() == active).then_some(cores)
}

#[derive(Default)]
pub(super) struct Energy {
    pub ns: u64,
    pub ms: u64,
    pub exponent: u8,
    pub package: Option<u32>,
    /// Empty unless every physical core was sampled.
    pub cores: Vec<u32>,
}

impl Energy {
    pub(super) fn delta(&self, prev: &Self) -> Option<Power> {
        let dt = self.ns.checked_sub(prev.ns)?;
        if !(500_000_000..=2_000_000_000).contains(&dt) || self.exponent != prev.exponent || !(1..=31).contains(&self.exponent) {
            return None;
        }
        // At the power cap less than one full counter period must fit in
        // the interval. A reset far from the wrap would imply >1000 W.
        let units = 1u64 << self.exponent;
        let max_ticks = (MAX_TENTHS as u128 * dt as u128 * units as u128 / 10_000_000_000) as u64;
        if max_ticks > u32::MAX as u64 {
            return None;
        }
        let delta = |n: u32, p: u32| {
            let ticks = u64::from(n.wrapping_sub(p));
            (n != 0 && p != 0 && (1..=max_ticks).contains(&ticks)).then_some(ticks)
        };
        let tenths = |ticks: u64| {
            let value = (ticks as f64 * 10_000_000_000.0 / units as f64 / dt as f64).round();
            (1.0..=MAX_TENTHS as f64).contains(&value).then_some(value as i32)
        };
        let package = self.package.zip(prev.package).and_then(|(n, p)| delta(n, p)).and_then(tenths);
        let cores = if self.cores.len() == prev.cores.len() {
            self.cores.iter().zip(&prev.cores).try_fold(0u64, |sum, (&n, &p)| sum.checked_add(delta(n, p)?)).and_then(tenths)
        } else {
            None
        };
        Power::new(self.ms, package, cores)
    }
}

const MAX_TENTHS: i32 = 10000;
const PACKAGE: u8 = 1 << 3;
const CORES: u8 = 1 << 4;
pub const MAX_REPLY: usize = 5 + 11 + 2 * 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Power {
    pub ms: u64,
    pub package: Option<i32>,
    pub cores: Option<i32>,
}

impl Power {
    fn new(ms: u64, package: Option<i32>, cores: Option<i32>) -> Option<Self> {
        (package.is_some() || cores.is_some()).then_some(Self { ms, package, cores })
    }
    pub fn fresh(self, now: u64) -> bool {
        now.checked_sub(self.ms).is_some_and(|age| age <= 2000)
    }
    fn mask(self) -> u8 {
        (u8::from(self.package.is_some()) * PACKAGE) | (u8::from(self.cores.is_some()) * CORES)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Off,
    Unsupported,
    Driver,
    Trust,
    Module,
    Warming,
    Active,
    Fault,
    Busy,
    Intel,
}

impl State {
    pub fn caps(self, mask: u8) -> [u8; 4] {
        [0, 1, self as u8, mask]
    }

    pub fn parse(bytes: &[u8]) -> Option<(Self, u8)> {
        let &[0, 1, state, mask] = bytes else { return None };
        let state = *[Self::Off, Self::Unsupported, Self::Driver, Self::Trust, Self::Module, Self::Warming, Self::Active, Self::Fault, Self::Busy, Self::Intel]
            .get(state as usize)?;
        (mask & !(PACKAGE | CORES) == 0 && (state == Self::Active) == (mask != 0)).then_some((state, mask))
    }

    pub fn message(self, mask: u8) -> &'static str {
        match self {
            Self::Off => "off (optional: see INSTALL.md before 'bedside service enable --helper --pawnio' as Administrator)",
            Self::Unsupported => "unsupported CPU, architecture or topology",
            Self::Driver => "official PawnIO 2.2.0 unavailable (check driver and Windows policy; see INSTALL.md)",
            Self::Trust => "rejected image, module hash or permissions (see INSTALL.md)",
            Self::Module => "required signed module missing or rejected (see INSTALL.md)",
            Self::Warming => "waiting for energy counters",
            Self::Active if mask == PACKAGE => "package only",
            Self::Active if mask == CORES => "cores only",
            Self::Active => "package and cores",
            Self::Fault => "no fresh reading (check device if persistent)",
            Self::Busy => "sharing violation (close conflicting handles; restart helper if persistent)",
            Self::Intel => "unsupported: Intel CPU power disabled pending hardware validation",
        }
    }
}

const SLEEP_TOLERANCE_NS: u64 = 50_000_000;

/// Startup retry cadence in seconds. Transient driver startup stops after the
/// initial ramp; sharing conflicts (`Busy`) keep retrying slowly at 60 s so a
/// temporary external lock never leaves power disabled until a restart.
pub(super) fn startup_retry_secs(state: State, attempt: usize) -> Option<u32> {
    const RAMP: [u32; 6] = [1, 2, 4, 8, 16, 30];
    match state {
        State::Busy => Some(RAMP.get(attempt).copied().unwrap_or(60)),
        State::Driver => RAMP.get(attempt).copied(),
        _ => None,
    }
}

/// Inspect a raw `RawSMBIOSData` buffer (`GetSystemFirmwareTable('RSMB', 0)`)
/// for known virtualization vendors in Type 0 (BIOS) or Type 1 (System)
/// strings. Returns false on missing/unparseable tables or bare-metal firmware.
pub(super) fn smbios_is_vm(raw: &[u8]) -> bool {
    const VM_MARKERS: &[&str] = &[
        "vmware", "virtualbox", "innotek", "qemu", "bochs", "parallels", "xen", "bhyve", "kvm", "virtual machine", "amazon ec2", "google compute engine",
        "openstack", "nutanix",
    ];
    if raw.len() < 8 {
        return false;
    }
    let table_len = u32::from_le_bytes(raw[4..8].try_into().unwrap_or([0; 4])) as usize;
    let table = &raw[8..raw.len().min(8usize.saturating_add(table_len))];
    let mut pos = 0usize;
    while pos + 4 <= table.len() {
        let kind = table[pos];
        let len = table[pos + 1] as usize;
        if len < 4 || pos + len > table.len() {
            break;
        }
        let formatted = &table[pos..pos + len];
        let strings_start = pos + len;
        // String section is a sequence of NUL-terminated strings ending in an
        // extra NUL (or two NUL bytes when no strings exist).
        let mut cursor = strings_start;
        let mut strings: Vec<&[u8]> = Vec::new();
        while cursor < table.len() {
            if table[cursor] == 0 {
                if cursor == strings_start {
                    cursor = cursor.saturating_add(2);
                } else {
                    cursor += 1;
                }
                break;
            }
            let end = table[cursor..].iter().position(|&b| b == 0).map_or(table.len(), |i| cursor + i);
            strings.push(&table[cursor..end]);
            cursor = if end < table.len() { end + 1 } else { table.len() };
        }
        if matches!(kind, 0 | 1) {
            for &idx_off in &[4usize, 5usize] {
                if let Some(&str_idx) = formatted.get(idx_off)
                    && str_idx > 0
                    && let Some(bytes) = strings.get(usize::from(str_idx - 1))
                {
                    let lower = String::from_utf8_lossy(bytes).to_ascii_lowercase();
                    if VM_MARKERS.iter().any(|m| lower.contains(m)) {
                        return true;
                    }
                }
            }
        }
        if kind == 127 || cursor <= pos {
            break;
        }
        pos = cursor;
    }
    false
}

#[derive(Default)]
pub(super) struct Sampler {
    prev: Option<(Energy, u64)>,
}

impl Sampler {
    pub fn sample(&mut self, energy: Energy, asleep_before_ns: u64, asleep_after_ns: u64) -> (State, Option<Power>) {
        // Drop the sample and clear the baseline if sleep occurred while
        // reading the MSRs, so a suspend-induced counter reset cannot look
        // like a wrap.
        if asleep_before_ns.abs_diff(asleep_after_ns) > SLEEP_TOLERANCE_NS {
            self.prev = None;
            return (State::Warming, None);
        }
        let old = self.prev.take().filter(|(_, sleep)| sleep.abs_diff(asleep_before_ns) <= SLEEP_TOLERANCE_NS);
        let power = old.as_ref().and_then(|(prev, _)| energy.delta(prev));
        self.prev = Some((energy, asleep_after_ns));
        let state = if power.is_some() {
            State::Active
        } else if old.is_none() {
            State::Warming
        } else {
            State::Fault
        };
        (state, power)
    }
}

#[derive(Default)]
pub(super) struct Cache {
    pub last_poll_ms: Option<u64>,
    pub state: State,
    pub power: Option<Power>,
}

impl Cache {
    pub fn wants_cores(&self, cpu: Cpu, now: u64) -> bool {
        cpu == Cpu::BareMetal && self.last_poll_ms.and_then(|t| now.checked_sub(t)).is_some_and(|age| age <= 5000)
    }

    pub(super) fn reply(&mut self, command: u8, now: u64, out: &mut Vec<u8>) {
        let power = self.power.filter(|p| p.fresh(now));
        if command == b'C' {
            let state = if self.state == State::Active && power.is_none() { State::Fault } else { self.state };
            out.clear();
            out.extend(state.caps(power.map_or(0, Power::mask)));
        } else {
            self.last_poll_ms = Some(now);
            encode(power, out);
        }
    }
}

pub fn encode(power: Option<Power>, out: &mut Vec<u8>) {
    out.clear();
    let Some(p) = power else {
        out.extend([1, 0, 0, 0, 0]);
        return;
    };
    let count = p.mask().count_ones() as u16;
    out.push(0);
    out.extend((11 + 7 * u32::from(count)).to_le_bytes());
    out.push(1);
    out.extend(p.ms.to_le_bytes());
    out.extend(count.to_le_bytes());
    for (kind, v) in [(3, p.package), (4, p.cores)] {
        if let Some(v) = v {
            out.extend([kind, 0, 0]);
            out.extend(v.to_le_bytes());
        }
    }
}

/// Outer None = malformed; inner None = well-framed but unavailable.
pub fn decode(bytes: &[u8]) -> Option<Option<Power>> {
    if bytes == [1, 0, 0, 0, 0] {
        return Some(None);
    }
    if !(23..=MAX_REPLY).contains(&bytes.len()) || bytes[0] != 0 || bytes[5] != 1 {
        return None;
    }
    let len = u32::from_le_bytes(bytes[1..5].try_into().ok()?) as usize;
    let ms = u64::from_le_bytes(bytes[6..14].try_into().ok()?);
    let count = u16::from_le_bytes(bytes[14..16].try_into().ok()?);
    if len != bytes.len() - 5 || len != 11 + usize::from(count) * 7 {
        return None;
    }
    let (mut package, mut cores) = (None, None);
    for record in bytes[16..].as_chunks::<7>().0 {
        let v = i32::from_le_bytes(record[3..].try_into().ok()?);
        if !(1..=MAX_TENTHS).contains(&v) {
            return None;
        }
        match record[..3] {
            [3, 0, 0] if package.is_none() && cores.is_none() => package = Some(v),
            [4, 0, 0] if cores.is_none() => cores = Some(v),
            _ => return None,
        }
    }
    Some(Power::new(ms, package, cores))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_allowlist_and_requests() {
        for sig in [0x870f10, 0xa20f12, 0xa60f12, 0xb40f40] {
            assert_eq!(Cpu::detect(b"AuthenticAMD", sig, None), Ok(Cpu::BareMetal));
        }
        for sig in [0x800f11, 0x830f10, 0xa00f10, 0xa10f80, 0xb20f00, 0xa30f00, 0xc40f00] {
            assert_eq!(Cpu::detect(b"AuthenticAMD", sig, None), Err(State::Unsupported));
        }
        assert_eq!(Cpu::detect(b"GenuineIntel", 0x906ea, None), Err(State::Intel));
        assert_eq!(Cpu::detect(b"UnknownMaker", 0xa20f10, None), Err(State::Unsupported));
        for (counter, msr) in [(Counter::Units, 0xc0010299u64), (Counter::Package, 0xc001029b), (Counter::Cores, 0xc001029a)] {
            let buf = Cpu::BareMetal.request(counter).unwrap();
            assert_eq!(&buf[..14], b"ioctl_read_msr");
            assert_eq!(buf[14..32], [0; 18]);
            assert_eq!(buf[32..], msr.to_le_bytes());
        }
    }

    #[test]
    fn hypervisor_gate_and_recent_poll() {
        let hv = [0x7263694d, 0x666f736f, 0x76482074];
        let detect = |h| Cpu::detect(b"AuthenticAMD", 0xa20f10, Some(h));
        assert_eq!(detect((hv, 0)), Err(State::Unsupported));
        assert_eq!(detect(([0; 3], 1)), Err(State::Unsupported));
        let root = detect((hv, 1)).unwrap();
        assert_eq!(root.request(Counter::Cores), None);
        assert!(root.request(Counter::Package).is_some());
        let mut cache = Cache::default();
        cache.reply(b'C', 100, &mut Vec::new());
        assert!(!cache.wants_cores(Cpu::BareMetal, 101));
        cache.reply(b'H', 102, &mut Vec::new());
        assert!(cache.wants_cores(Cpu::BareMetal, 103));
        assert!(!cache.wants_cores(root, 103));
        assert!(!cache.wants_cores(Cpu::BareMetal, 5103));
    }

    #[test]
    fn single_socket_smt_topology() {
        let masks = |records: &[(u32, usize)]| core_masks(records.iter().copied(), 4);
        assert_eq!(masks(&[(0, 3), (0, 12), (3, 15)]), Some(vec![3, 12]));
        assert_eq!(masks(&[(0, 3), (0, 14), (3, 15)]), None);
        assert_eq!(masks(&[(0, 3), (0, 12), (3, 3), (3, 12)]), None);
        assert_eq!(masks(&[(0, 3), (3, 15)]), None);
        assert_eq!(masks(&[(0, 3), (0, 12)]), None);
    }

    #[test]
    fn ryzen_5600x_captured_counter_arithmetic() {
        // Legacy VBS capture: distinct counters test the arithmetic, NOT
        // physical identity. Under Hyper-V we now only read the package.
        let prev = Energy {
            ns: 0,
            ms: 0,
            exponent: 16,
            package: Some(2_028_730_135),
            cores: vec![1_277_513_185, 281_563_372, 3_600_495_192, 2_824_149_777, 1_966_108_594, 49_686_819],
        };
        let next = Energy {
            ns: 1_000_000_000,
            ms: 1000,
            exponent: 16,
            package: Some(2_033_755_257),
            cores: vec![1_277_992_327, 282_215_277, 3_601_128_157, 2_824_765_171, 1_966_642_229, 50_334_711],
        };
        let masks = [3, 12, 48, 192, 768, 3072];
        let topology = masks.into_iter().map(|m| (0, m)).chain([(3, 4095)]);
        assert_eq!(core_masks(topology, 12).unwrap(), masks);
        assert_eq!(next.delta(&prev), Power::new(1000, Some(767), Some(543)));
    }

    #[test]
    fn energy_domains_fail_independently() {
        let prev = Energy { ns: 200_000_000, ms: 200, exponent: 16, package: Some(123), cores: vec![10, 20] };
        let mut next = Energy { ns: 1_700_000_000, ms: 1700, exponent: 16, package: Some(123 + 18 * 65536), cores: vec![10 + 3 * 65536, 20 + 6 * 65536] };
        assert_eq!(next.delta(&prev), Power::new(1700, Some(120), Some(60)));
        next.package = Some(1);
        assert_eq!(next.delta(&prev), Power::new(1700, None, Some(60)));
        next.cores[0] = 10;
        assert_eq!(next.delta(&prev), None);
        next.package = Some(123 + 18 * 65536);
        next.cores.pop();
        assert_eq!(next.delta(&prev), Power::new(1700, Some(120), None));
        next.exponent = 15;
        assert_eq!(next.delta(&prev), None);
        next.exponent = 16;
        next.ns = 3_200_000_000;
        assert_eq!(next.delta(&prev), None);
    }

    #[test]
    fn sampler_resets_after_sleep_or_a_missing_domain() {
        let mut s = Sampler::default();
        let sample = |i: u64, cores: bool| Energy {
            ns: i * 1_000_000_000,
            ms: i * 1000,
            exponent: 16,
            package: Some(i as u32 * 65536),
            cores: if cores { vec![i as u32 * 32768] } else { Vec::new() },
        };
        assert_eq!(s.sample(sample(1, true), 0, 0), (State::Warming, None));
        assert_eq!(s.sample(sample(2, true), 0, 0), (State::Active, Power::new(2000, Some(10), Some(5))));
        assert_eq!(s.sample(sample(3, false), 0, 0), (State::Active, Power::new(3000, Some(10), None)));
        assert_eq!(s.sample(sample(4, true), 0, 0), (State::Active, Power::new(4000, Some(10), None)));
        assert_eq!(s.sample(sample(5, true), 100_000_000, 100_000_000), (State::Warming, None));
        assert_eq!(s.sample(sample(6, true), 100_000_000, 100_000_000).0, State::Active);
        // Sleep occurring between before and after MSR reads drops the sample and resets baseline.
        assert_eq!(s.sample(sample(7, true), 100_000_000, 250_000_000), (State::Warming, None));
        assert_eq!(s.sample(sample(8, true), 250_000_000, 250_000_000), (State::Warming, None));
        assert_eq!(s.sample(sample(9, true), 250_000_000, 250_000_000).0, State::Active);
        assert_eq!(s.sample(Energy::default(), 250_000_000, 250_000_000), (State::Fault, None));
        assert_eq!(s.sample(sample(11, true), 250_000_000, 250_000_000), (State::Fault, None));
        assert_eq!(s.sample(sample(12, true), 250_000_000, 250_000_000).0, State::Active);
    }

    #[test]
    fn precise_interval_single_wrap_and_reset() {
        let mut prev = Energy { ns: 1, ms: 1000, exponent: 16, package: Some(0xffff_0000), cores: vec![0xffff_8000] };
        let mut next = Energy { ns: 1_250_000_001, ms: 2257, exponent: 16, package: Some(99 * 65536), cores: vec![49 * 65536 + 32768] };
        assert_eq!(next.delta(&prev), Power::new(2257, Some(800), Some(400)));
        next.package = Some(0);
        next.cores[0] = 0;
        assert_eq!(next.delta(&prev), None);
        prev.package = Some(0x8000_0000);
        next.package = Some(65536);
        assert_eq!(next.delta(&prev), None);
        prev.exponent = 24;
        next.exponent = 24;
        assert_eq!(next.delta(&prev), None); // multiple wraps could fit
    }

    #[test]
    fn ryzen_5600x_live_package_wrap_stays_active() {
        // VBS enabled, package only. Wire uptime advanced 1016 ms, but the
        // actual QPC interval was 1.0093156 s (5,015,089 ticks at 2^-16 J).
        let mut sampler = Sampler::default();
        let prev = Energy { package: Some(4_293_921_609), exponent: 16, ..Default::default() };
        let next = Energy { package: Some(3_969_402), exponent: 16, ns: 1_009_315_600, ms: 1016, ..Default::default() };
        assert_eq!(sampler.sample(prev, 0, 0), (State::Warming, None));
        assert_eq!(sampler.sample(next, 0, 0), (State::Active, Power::new(1016, Some(758), None)));
    }

    #[test]
    fn startup_retry_cadence_keeps_retrying_busy() {
        assert_eq!(
            (0..8).map(|i| startup_retry_secs(State::Busy, i)).collect::<Vec<_>>(),
            vec![Some(1), Some(2), Some(4), Some(8), Some(16), Some(30), Some(60), Some(60)]
        );
        assert_eq!(
            (0..8).map(|i| startup_retry_secs(State::Driver, i)).collect::<Vec<_>>(),
            vec![Some(1), Some(2), Some(4), Some(8), Some(16), Some(30), None, None]
        );
        assert_eq!(startup_retry_secs(State::Trust, 0), None);
        assert_eq!(startup_retry_secs(State::Module, 0), None);
    }

    #[test]
    fn smbios_vm_vendor_detection() {
        fn build_raw(records: &[(u8, &[&str])]) -> Vec<u8> {
            let mut body = Vec::new();
            for &(kind, strings) in records {
                body.extend([kind, 6, 0, 0, if !strings.is_empty() { 1 } else { 0 }, if strings.len() > 1 { 2 } else { 0 }]);
                if strings.is_empty() {
                    body.extend([0, 0]);
                } else {
                    for s in strings {
                        body.extend_from_slice(s.as_bytes());
                        body.push(0);
                    }
                    body.push(0);
                }
            }
            let mut raw = vec![0, 3, 3, 0];
            raw.extend((body.len() as u32).to_le_bytes());
            raw.extend(body);
            raw
        }

        assert!(!smbios_is_vm(&[]));
        assert!(!smbios_is_vm(&build_raw(&[
            (0, &["American Megatrends International, LLC.", "F13"]),
            (1, &["Gigabyte Technology Co., Ltd.", "B550I AORUS PRO AX"])
        ])));
        assert!(smbios_is_vm(&build_raw(&[(1, &["Microsoft Corporation", "Virtual Machine"])])));
        assert!(smbios_is_vm(&build_raw(&[(0, &["SeaBIOS", "1.16"]), (1, &["QEMU", "Standard PC (Q35)"])])));
        assert!(smbios_is_vm(&build_raw(&[(1, &["VMware, Inc.", "VMware Virtual Platform"])])));
        assert!(smbios_is_vm(&build_raw(&[(0, &["innotek GmbH", "VirtualBox"])])));
    }

    #[test]
    fn snapshot_wire_and_expiry() {
        let mut cache = Cache { last_poll_ms: None, state: State::Active, power: Power::new(100, Some(110), Some(63)) };
        let mut bytes = Vec::new();
        cache.reply(b'H', 102, &mut bytes);
        assert_eq!(decode(&bytes), Some(cache.power));
        for n in 0..bytes.len() {
            assert_eq!(decode(&bytes[..n]), None);
        }
        for (i, b) in [(0, 1), (1, 255), (5, 2), (14, 3), (16, 4), (17, 1), (23, 3), (29, 255)] {
            let mut bad = bytes.clone();
            bad[i] = b;
            assert_eq!(decode(&bad), None);
        }
        cache.reply(b'C', 102, &mut bytes);
        assert_eq!(State::parse(&bytes), Some((State::Active, 24)));
        assert_eq!(State::parse(&[0, 1, 6, 0]), None);
        assert_eq!(State::parse(&[0, 1, 0, 8]), None);
        cache.reply(b'C', 2101, &mut bytes);
        assert_eq!(State::parse(&bytes), Some((State::Fault, 0)));
        cache.reply(b'H', 2101, &mut bytes);
        assert_eq!(decode(&bytes), Some(None));
    }
}
