//! CPU power snapshots. The helper owns the energy baselines; clients only
//! see rounded watts at the sampling cadence, never counters or MSR numbers.
#![cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cpu {
    Amd,
    Intel,
}

impl Cpu {
    pub(super) fn detect(vendor: &[u8; 12], signature: u32) -> Option<Self> {
        let base = (signature >> 8) & 15;
        let family = base + if base == 15 { (signature >> 20) & 255 } else { 0 };
        let model = ((signature >> 12) & 0xf0) | ((signature >> 4) & 15);
        match (vendor, family, model) {
            (b"AuthenticAMD", 0x17, 0x60 | 0x68 | 0x71) | (b"AuthenticAMD", 0x19, 0x21 | 0x40..=0x7f) | (b"AuthenticAMD", 0x1a, 0x40..=0x4f) => Some(Self::Amd),
            (
                b"GenuineIntel",
                6,
                0x2a | 0x3a | 0x3c | 0x45 | 0x46 | 0x3d | 0x47 | 0x4e | 0x5e | 0x8e | 0x9e | 0x7d | 0x7e | 0xa5 | 0xa6 | 0x8c | 0x8d | 0x97 | 0x9a | 0xb7
                | 0xba | 0xbf,
            ) => Some(Self::Intel),
            _ => None,
        }
    }

    /// The only possible EXECUTE_FN payloads. No address, name or size comes from IPC.
    pub(super) fn request(self, counter: Counter) -> [u8; 40] {
        let msrs: [u64; 3] = match self {
            Self::Amd => [0xc0010299, 0xc001029b, 0xc001029a],
            Self::Intel => [0x606, 0x611, 0x639],
        };
        let mut buf = [0; 40];
        buf[..14].copy_from_slice(b"ioctl_read_msr");
        buf[32..].copy_from_slice(&msrs[counter as usize].to_le_bytes());
        buf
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
    pub ms: u64,
    pub exponent: u8,
    pub package: Option<u32>,
    /// One per physical core on AMD, just the aggregate PP0 on Intel.
    pub cores: Vec<u32>,
}

impl Energy {
    pub(super) fn delta(&self, prev: &Self) -> Option<Power> {
        let dt = self.ms.checked_sub(prev.ms)?;
        if !(500..=2000).contains(&dt) || self.exponent != prev.exponent || !(1..=31).contains(&self.exponent) {
            return None;
        }
        let tenths = |ticks: u64| {
            let value = (ticks as f64 * 10000.0 / (1u64 << self.exponent) as f64 / dt as f64).round();
            (1.0..=MAX_TENTHS as f64).contains(&value).then_some(value as i32)
        };
        let package = self.package.zip(prev.package).and_then(|(n, p)| tenths(n.checked_sub(p)?.into()));
        let cores = (self.cores.len() == prev.cores.len())
            .then_some(())
            .and_then(|_| {
                self.cores.iter().zip(&prev.cores).try_fold(0u64, |sum, (n, p)| {
                    let d = n.checked_sub(*p)?;
                    (d != 0).then_some(sum + u64::from(d))
                })
            })
            .and_then(tenths);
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
}

impl State {
    pub fn caps(self, mask: u8) -> [u8; 4] {
        [0, 1, self as u8, mask]
    }

    pub fn parse(bytes: &[u8]) -> Option<(Self, u8)> {
        let &[0, 1, state, mask] = bytes else { return None };
        let state = *[Self::Off, Self::Unsupported, Self::Driver, Self::Trust, Self::Module, Self::Warming, Self::Active, Self::Fault].get(state as usize)?;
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
            Self::Fault => "no fresh reading (check device, then restart helper)",
        }
    }
}

#[derive(Default)]
pub(super) struct Cache {
    pub state: State,
    pub power: Option<Power>,
}

impl Cache {
    pub(super) fn reply(&self, command: u8, now: u64, out: &mut Vec<u8>) {
        let power = self.power.filter(|p| p.fresh(now));
        if command == b'C' {
            let state = if self.state == State::Active && power.is_none() { State::Fault } else { self.state };
            out.clear();
            out.extend(state.caps(power.map_or(0, Power::mask)));
        } else {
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
    for record in bytes[16..].chunks_exact(7) {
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
            assert_eq!(Cpu::detect(b"AuthenticAMD", sig), Some(Cpu::Amd));
        }
        assert_eq!(Cpu::detect(b"GenuineIntel", 0x906ea), Some(Cpu::Intel));
        assert_eq!(Cpu::detect(b"GenuineIntel", 0xa20f12), None);
        assert_eq!(Cpu::detect(b"AuthenticAMD", 0x800f11), None);
        assert_eq!(Cpu::detect(b"GenuineIntel", 0x50654), None);
        for (cpu, msrs) in [(Cpu::Amd, [0xc0010299u64, 0xc001029b, 0xc001029a]), (Cpu::Intel, [0x606, 0x611, 0x639])] {
            for (counter, msr) in [Counter::Units, Counter::Package, Counter::Cores].into_iter().zip(msrs) {
                let buf = cpu.request(counter);
                assert_eq!(&buf[..14], b"ioctl_read_msr");
                assert_eq!(buf[14..32], [0; 18]);
                assert_eq!(buf[32..], msr.to_le_bytes());
            }
        }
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
    fn ryzen_5600x_package_and_six_physical_cores() {
        // Consecutive Windows captures with 12 logical CPUs. Only uptime
        // is rebased. The package is a separate domain, not a seventh core.
        let prev = Energy {
            ms: 0,
            exponent: 16,
            package: Some(2_028_730_135),
            cores: vec![1_277_513_185, 281_563_372, 3_600_495_192, 2_824_149_777, 1_966_108_594, 49_686_819],
        };
        let next = Energy {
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
        let prev = Energy { ms: 200, exponent: 16, package: Some(123), cores: vec![10, 20] };
        let mut next = Energy { ms: 1700, exponent: 16, package: Some(123 + 18 * 65536), cores: vec![10 + 3 * 65536, 20 + 6 * 65536] };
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
        next.ms = 3200;
        assert_eq!(next.delta(&prev), None);
    }

    #[test]
    fn snapshot_wire_and_expiry() {
        let cache = Cache { state: State::Active, power: Power::new(100, Some(110), Some(63)) };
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
