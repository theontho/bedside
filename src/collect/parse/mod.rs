//! Allocation-free parsers for /proc and /sys text (Linux; compiled
//! everywhere so the fixture tests run on any host), and a few helpers
//! every OS's collector shares.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

#[inline]
pub fn parse_u64_bytes(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(v)
}

#[inline]
pub fn parse_u64_trimmed(mut s: &[u8]) -> Option<u64> {
    while let Some(&b) = s.first() {
        if b == b' ' || b == b'\n' || b == b'\t' || b == b'\r' {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b == b' ' || b == b'\n' || b == b'\t' || b == b'\r' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    parse_u64_bytes(s)
}

#[inline]
pub fn parse_i64_bytes(mut s: &[u8]) -> Option<i64> {
    while let Some(&b) = s.first() {
        if b == b' ' || b == b'\n' || b == b'\t' || b == b'\r' {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b == b' ' || b == b'\n' || b == b'\t' || b == b'\r' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    let (neg, digits) = match s.first() {
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    };
    let u = parse_u64_bytes(digits)?;
    if neg {
        if u > (i64::MAX as u64) + 1 {
            return None;
        }
        Some(u.wrapping_neg() as i64)
    } else {
        i64::try_from(u).ok()
    }
}

pub fn parse_u64(s: &str) -> Option<u64> {
    parse_u64_bytes(s.as_bytes())
}

pub fn parse_i64(s: &str) -> Option<i64> {
    parse_i64_bytes(s.as_bytes())
}

#[inline]
fn skip_ws(b: &mut &[u8]) {
    while let Some(&c) = b.first() {
        if c == b' ' || c == b'\t' {
            *b = &b[1..];
        } else {
            break;
        }
    }
}

#[inline]
pub(crate) fn next_field<'a>(b: &mut &'a [u8]) -> Option<&'a [u8]> {
    skip_ws(b);
    if b.is_empty() {
        return None;
    }
    let mut i = 0;
    while i < b.len() && b[i] != b' ' && b[i] != b'\t' {
        i += 1;
    }
    let tok = &b[..i];
    *b = &b[i..];
    Some(tok)
}

/// Round to `digits` significant figures (rates rarely need more; it compresses).
pub fn sig(v: f64, digits: u8) -> f64 {
    if v.is_nan() || v <= 0.0 {
        return 0.0;
    }
    let mag = v.log10().floor() + 1.0;
    let p = 10f64.powf(mag - digits as f64);
    if p <= 1.0 {
        return v.round();
    }
    (v / p).round() * p
}

/// Round MHz clocks to the nearest 10 MHz (0.01 GHz precision, 10x finer than
/// TUI display) so 1 MHz jitter does not bloat columnar chunk deltas.
pub fn quantize_mhz(v: f64) -> f64 {
    if !v.is_finite() || v <= 0.0 {
        return 0.0;
    }
    (v / 10.0).round() * 10.0
}

/// Round Wi-Fi link rates >= 10 Mbps to integer Mbps (stored at scale 10) so
/// sub-Mbps jitter on high-speed links does not bloat chunk deltas while
/// preserving 0.1 Mbps precision for slow links.
pub fn quantize_wifi_rate(mbps: f64) -> f64 {
    if !mbps.is_finite() || mbps <= 0.0 {
        return 0.0;
    }
    if mbps >= 10.0 { mbps.round() } else { mbps }
}

pub fn fields(line: &str) -> impl Iterator<Item = &str> {
    line.split([' ', '\t']).filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------- /proc/stat

/// user nice system idle iowait irq softirq steal
pub type CpuTicks = [u64; 8];

#[derive(Clone, Copy, Debug, Default)]
pub struct Stat {
    pub total: CpuTicks,
    /// CPUs online (the `cpuN` lines), which may be fewer than the slots
    pub ncores: usize,
    /// a CPU numbered `MAX_CPUS` or above was left out
    pub over: bool,
    pub ctxt: u64,
    pub intr: u64,
    pub procs_running: u64,
    pub procs_blocked: u64,
    pub forks: u64,
}

/// Logical CPUs recorded: per-CPU series stop at this number.
pub const MAX_CPUS: usize = 1024;

/// Parse /proc/stat. The ticks of `cpuN` go into `cores[N]`, which grows to
/// the highest CPU online; an offline CPU below it has no line, and its slot
/// stays all zero (see `cpu_busy`).
pub fn parse_stat(text: &str, cores: &mut Vec<CpuTicks>) -> Stat {
    let mut st = Stat::default();
    cores.clear();
    for line in text.as_bytes().split(|&b| b == b'\n') {
        match line.first() {
            Some(b'c') if line.starts_with(b"cpu") => {
                let mut rest = line;
                let Some(name) = next_field(&mut rest) else { continue };
                let mut ticks = [0u64; 8];
                for t in ticks.iter_mut() {
                    *t = next_field(&mut rest).and_then(parse_u64_bytes).unwrap_or(0);
                }
                if name.len() == 3 {
                    st.total = ticks;
                } else if let Some(n) = parse_u64_bytes(&name[3..]).and_then(|n| usize::try_from(n).ok()) {
                    if n >= MAX_CPUS {
                        st.over = true;
                        continue;
                    }
                    if n >= cores.len() {
                        cores.resize(n + 1, [0; 8]);
                    }
                    cores[n] = ticks;
                    st.ncores += 1;
                }
            }
            Some(b'c') => {
                if let Some(v) = line.strip_prefix(b"ctxt ") {
                    st.ctxt = parse_u64_bytes(v).unwrap_or(0);
                }
            }
            // the first number is the total; the per-interrupt counts follow
            Some(b'i') => {
                if let Some(mut v) = line.strip_prefix(b"intr ") {
                    st.intr = next_field(&mut v).and_then(parse_u64_bytes).unwrap_or(0);
                }
            }
            Some(b'p') => {
                if let Some(v) = line.strip_prefix(b"procs_running ") {
                    st.procs_running = parse_u64_bytes(v).unwrap_or(0);
                } else if let Some(v) = line.strip_prefix(b"procs_blocked ") {
                    st.procs_blocked = parse_u64_bytes(v).unwrap_or(0);
                } else if let Some(v) = line.strip_prefix(b"processes ") {
                    st.forks = parse_u64_bytes(v).unwrap_or(0);
                }
            }
            _ => {}
        }
    }
    st
}

#[derive(Clone, Copy, Debug)]
pub struct CpuSplit {
    pub busy: f64,
    pub usr: f64,
    pub sys: f64,
    pub iow: f64,
    pub nice: f64,
    /// time in hardware and software interrupts (part of `sys`)
    pub irq: f64,
    /// time a hypervisor ran something else (part of `busy`)
    pub steal: f64,
}

/// Per-core busy percentage only (avoids computing unused usr/sys/iow/nice splits
/// for every logical CPU on each 1 Hz tick). None for a CPU that is offline
/// or was at the last reading (all zero): its counters start from boot.
pub fn cpu_busy(prev: &CpuTicks, cur: &CpuTicks) -> Option<f64> {
    if *prev == [0; 8] {
        return None;
    }
    let mut total = 0u128;
    let mut busy = 0u128;
    for i in 0..8 {
        let d = u128::from(cur[i].saturating_sub(prev[i]));
        total += d;
        if i != 3 && i != 4 {
            busy += d;
        }
    }
    if total == 0 {
        return None;
    }
    Some(busy as f64 * (100.0 / total as f64))
}

pub fn cpu_split(prev: &CpuTicks, cur: &CpuTicks) -> Option<CpuSplit> {
    let mut d = [0f64; 8];
    let mut total = 0.0;
    for i in 0..8 {
        d[i] = cur[i].saturating_sub(prev[i]) as f64;
        total += d[i];
    }
    if total <= 0.0 {
        return None;
    }
    let k = 100.0 / total;
    Some(CpuSplit {
        busy: (total - d[3] - d[4]) * k,
        usr: d[0] * k,
        sys: (d[2] + d[5] + d[6]) * k,
        iow: d[4] * k,
        nice: d[1] * k,
        irq: (d[5] + d[6]) * k,
        steal: d[7] * k,
    })
}

/// The CPU numbers among the entries of /sys/devices/system/cpu ("cpu0",
/// "cpu12"; not "cpufreq"), in order. Offline CPUs are listed too.
pub fn cpu_numbers(names: &[String]) -> Vec<usize> {
    let mut v: Vec<usize> =
        names.iter().filter_map(|n| parse_u64(n.strip_prefix("cpu")?)).filter_map(|n| usize::try_from(n).ok()).filter(|&n| n < MAX_CPUS).collect();
    v.sort_unstable();
    v
}

// ---------------------------------------------------------------- meminfo

/// Values in kB.
#[derive(Clone, Copy, Debug, Default)]
pub struct MemInfo {
    pub total: u64,
    pub free: u64,
    pub available: u64,
    pub buffers: u64,
    pub cached: u64,
    pub sreclaimable: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    pub sunreclaim: u64,
    pub kernel_stack: u64,
    pub page_tables: u64,
    pub percpu: u64,
    pub dirty: u64,
    pub writeback: u64,
    /// pages set aside as huge pages, and those of them not in use
    pub huge_total: u64,
    pub huge_free: u64,
    /// the size of one
    pub huge_size: u64,
}

impl MemInfo {
    /// Kernel slab caches, reclaimable or not (kB).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn slab(&self) -> u64 {
        self.sreclaimable.saturating_add(self.sunreclaim)
    }

    /// Memory set aside for huge pages, and how much of it is free (kB).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn huge(&self) -> (u64, u64) {
        (self.huge_total.saturating_mul(self.huge_size), self.huge_free.saturating_mul(self.huge_size))
    }

    /// Kernel memory that cannot be reclaimed (kB): the Linux "wired".
    pub fn wired(&self) -> u64 {
        self.sunreclaim.saturating_add(self.kernel_stack).saturating_add(self.page_tables).saturating_add(self.percpu)
    }
}

pub fn parse_meminfo(text: &str) -> MemInfo {
    let mut m = MemInfo::default();
    for line in text.as_bytes().split(|&b| b == b'\n') {
        let Some(colon) = line.iter().position(|&b| b == b':') else { continue };
        let slot = match &line[..colon] {
            b"MemTotal" => &mut m.total,
            b"MemFree" => &mut m.free,
            b"MemAvailable" => &mut m.available,
            b"Buffers" => &mut m.buffers,
            b"Cached" => &mut m.cached,
            b"SReclaimable" => &mut m.sreclaimable,
            b"SwapTotal" => &mut m.swap_total,
            b"SwapFree" => &mut m.swap_free,
            b"SUnreclaim" => &mut m.sunreclaim,
            b"KernelStack" => &mut m.kernel_stack,
            b"PageTables" => &mut m.page_tables,
            b"Percpu" => &mut m.percpu,
            b"Dirty" => &mut m.dirty,
            b"Writeback" => &mut m.writeback,
            b"HugePages_Total" => &mut m.huge_total,
            b"HugePages_Free" => &mut m.huge_free,
            b"Hugepagesize" => &mut m.huge_size,
            _ => continue,
        };
        let mut rest = &line[colon + 1..];
        if let Some(v) = next_field(&mut rest).and_then(parse_u64_bytes) {
            *slot = v;
        }
    }
    m
}

// ---------------------------------------------------------------- vmstat

#[derive(Clone, Copy, Debug, Default)]
pub struct VmStat {
    pub pswpin: u64,
    pub pswpout: u64,
    pub pgmajfault: u64,
}

pub fn parse_vmstat(text: &str) -> VmStat {
    let mut v = VmStat::default();
    for mut line in text.as_bytes().split(|&b| b == b'\n') {
        skip_ws(&mut line);
        if line.first() != Some(&b'p') {
            continue;
        }
        let Some(k) = next_field(&mut line) else { continue };
        let slot = match k {
            b"pswpin" => &mut v.pswpin,
            b"pswpout" => &mut v.pswpout,
            b"pgmajfault" => &mut v.pgmajfault,
            _ => continue,
        };
        if let Some(n) = next_field(&mut line).and_then(parse_u64_bytes) {
            *slot = n;
        }
    }
    v
}

// ---------------------------------------------------------------- pressure

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Pressure {
    pub some_us: Option<u64>,
    pub full_us: Option<u64>,
    pub some_avg10: Option<f64>,
}

/// Extract `(some_us, full_us)` `total=` counters from /proc/pressure/* without
/// paying `f64::from_str` for unused `avg10=` fields on the 1 Hz hot path.
pub fn parse_pressure_totals(text: &str) -> (Option<u64>, Option<u64>) {
    let (mut some_us, mut full_us) = (None, None);
    for mut line in text.as_bytes().split(|&b| b == b'\n') {
        let Some(kind) = next_field(&mut line) else { continue };
        let target = match kind {
            b"some" => &mut some_us,
            b"full" => &mut full_us,
            _ => continue,
        };
        let mut total = None;
        while let Some(kv) = next_field(&mut line) {
            if let Some(v) = kv.strip_prefix(b"total=") {
                total = parse_u64_bytes(v);
            }
        }
        *target = total;
    }
    (some_us, full_us)
}

/// /proc/pressure/* or a cgroup's *.pressure.
#[cfg(test)]
pub fn parse_pressure(text: &str) -> Pressure {
    let mut p = Pressure::default();
    for line in text.split('\n') {
        let mut f = fields(line);
        let Some(kind) = f.next() else { continue };
        let mut total = None;
        let mut avg10 = None;
        for kv in f {
            if let Some(v) = kv.strip_prefix("total=") {
                total = parse_u64(v);
            } else if kind == "some"
                && let Some(v) = kv.strip_prefix("avg10=")
            {
                avg10 = v.parse().ok();
            }
        }
        if kind == "some" {
            p.some_us = total;
            p.some_avg10 = avg10;
        } else if kind == "full" {
            p.full_us = total;
        }
    }
    p
}

/// Stalled milliseconds per second between two PSI `total=` readings
/// (microseconds); None for a first reading, a counter that went back, or
/// no elapsed time. Capped at 1000 (all of the interval), which timer
/// jitter would otherwise exceed.
pub fn stall_ms_per_s(prev_us: Option<u64>, cur_us: Option<u64>, dt: f64) -> Option<f64> {
    let (p, c) = (prev_us?, cur_us?);
    if dt <= 0.0 || c < p {
        return None;
    }
    Some(((c - p) as f64 / 1000.0 / dt).min(1000.0))
}

/// A core counts as busy at or above this share.
pub const BUSY_CORE_PCT: f64 = 80.0;

/// Busiest core % and the number of cores at or above BUSY_CORE_PCT, from
/// per-core busy percentages; None without any core.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn core_summary(busy: impl IntoIterator<Item = f64>) -> Option<(f64, i64)> {
    let mut out: Option<(f64, i64)> = None;
    for b in busy {
        let (mx, n) = out.get_or_insert((f64::NEG_INFINITY, 0));
        *mx = mx.max(b);
        if b >= BUSY_CORE_PCT {
            *n += 1;
        }
    }
    out
}

// ---------------------------------------------------------------- diskstats / net

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub struct Disk<'a> {
    pub name: &'a str,
    pub rd_sectors: u64,
    pub wr_sectors: u64,
    pub io_ms: u64,
}

/// Extract the device name (column 2) and remaining bytes of a `/proc/diskstats` line.
pub fn diskstat_name(line: &str) -> Option<(&str, &[u8])> {
    let mut b = line.as_bytes();
    let _ = next_field(&mut b)?; // major
    let _ = next_field(&mut b)?; // minor
    let name = next_field(&mut b)?;
    let name_str = std::str::from_utf8(name).ok()?;
    Some((name_str, b))
}

/// A disk's counters from /proc/diskstats.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DiskCounters {
    pub rd_sectors: u64,
    pub wr_sectors: u64,
    /// time with at least one request in flight
    pub io_ms: u64,
    /// requests completed, and the time they took added up
    pub rd_ios: u64,
    pub wr_ios: u64,
    pub rd_ms: u64,
    pub wr_ms: u64,
}

impl DiskCounters {
    /// Reads and writes completed per second, and the milliseconds each took
    /// on average (None when none completed), since `prev`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn io_since(&self, prev: &DiskCounters, dt: f64) -> Option<(f64, f64, Option<f64>)> {
        if dt <= 0.0 || self.rd_ios < prev.rd_ios || self.wr_ios < prev.wr_ios {
            return None;
        }
        let (r, w) = ((self.rd_ios - prev.rd_ios) as f64, (self.wr_ios - prev.wr_ios) as f64);
        let ms = self.rd_ms.saturating_sub(prev.rd_ms) as f64 + self.wr_ms.saturating_sub(prev.wr_ms) as f64;
        Some((r / dt, w / dt, (r + w > 0.0).then(|| ms / (r + w))))
    }
}

/// Parse the counters in the bytes after column 2 of a `/proc/diskstats`
/// line, requiring all 14 standard columns to be present.
pub fn parse_diskstat_rest(mut rest: &[u8]) -> Option<DiskCounters> {
    let mut c = [0u64; 11]; // columns 3 to 13
    for v in &mut c {
        *v = parse_u64_bytes(next_field(&mut rest)?).unwrap_or(0);
    }
    Some(DiskCounters { rd_ios: c[0], rd_sectors: c[2], rd_ms: c[3], wr_ios: c[4], wr_sectors: c[6], wr_ms: c[7], io_ms: c[9] })
}

#[cfg(test)]
pub fn diskstats(text: &str) -> impl Iterator<Item = Disk<'_>> {
    text.split('\n').filter_map(|line| {
        let (name, rest) = diskstat_name(line)?;
        let DiskCounters { rd_sectors, wr_sectors, io_ms, .. } = parse_diskstat_rest(rest)?;
        Some(Disk { name, rd_sectors, wr_sectors, io_ms })
    })
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub struct Net<'a> {
    pub name: &'a str,
    pub rx: u64,
    pub tx: u64,
}

/// Extract the interface name and bytes after `:` of a `/proc/net/dev` line.
pub fn netdev_name(line: &str) -> Option<(&str, &[u8])> {
    let colon = line.find(':')?;
    Some((line[..colon].trim_matches(' '), &line.as_bytes()[colon + 1..]))
}

/// An interface's counters from /proc/net/dev, received then sent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NetCounters {
    pub rx: u64,
    pub tx: u64,
    /// received and sent packets, errors and drops, in the order of `NET_DETAIL`
    pub detail: [u64; 6],
}

/// The series suffixes of `NetCounters::detail`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const NET_DETAIL: [&str; 6] = ["rxpk", "txpk", "rxerr", "txerr", "rxdrop", "txdrop"];

/// Parse the counters in the bytes after `:` of a `/proc/net/dev` line,
/// requiring at least the columns up to the sent bytes.
pub fn parse_netdev_rest(mut rest: &[u8]) -> Option<NetCounters> {
    let mut c = [0u64; 12];
    for (i, v) in c.iter_mut().enumerate() {
        match next_field(&mut rest) {
            Some(f) => *v = parse_u64_bytes(f).unwrap_or(0),
            None if i > 8 => break,
            None => return None,
        }
    }
    Some(NetCounters { rx: c[0], tx: c[8], detail: [c[1], c[9], c[2], c[10], c[3], c[11]] })
}

#[cfg(test)]
pub fn netdev(text: &str) -> impl Iterator<Item = Net<'_>> {
    text.split('\n').filter_map(|line| {
        let (name, rest) = netdev_name(line)?;
        let NetCounters { rx, tx, .. } = parse_netdev_rest(rest)?;
        Some(Net { name, rx, tx })
    })
}

/// TCP counters from /proc/net/snmp.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TcpCounters {
    /// connections open now (established or closing from the other side)
    pub estab: u64,
    /// segments sent again, connections opened and accepted since boot
    pub retrans: u64,
    pub active: u64,
    pub passive: u64,
}

/// The `Tcp:` pair of lines of /proc/net/snmp: names, then values.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_snmp_tcp(text: &str) -> Option<TcpCounters> {
    let mut lines = text.split('\n').filter_map(|l| l.strip_prefix("Tcp:"));
    let (names, values) = (lines.next()?, lines.next()?);
    let mut t = TcpCounters::default();
    let mut found = false;
    for (k, v) in fields(names).zip(fields(values)) {
        let slot = match k {
            "CurrEstab" => &mut t.estab,
            "RetransSegs" => &mut t.retrans,
            "ActiveOpens" => &mut t.active,
            "PassiveOpens" => &mut t.passive,
            _ => continue,
        };
        *slot = parse_u64(v)?;
        found = true;
    }
    found.then_some(t)
}

mod hw;
pub use hw::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wireless_level_and_noise() {
        let text = "Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE\n face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22\n wlan0: 0000   70.  -54.  -92.        0      0      0      0      0        0\n";
        assert_eq!(parse_wireless(text), Some(("wlan0", -54.0, Some(-92.0))));
        assert_eq!(parse_wireless(&text.replace("-92.", "-256")), Some(("wlan0", -54.0, None)));
        // header only (Wi-Fi down)
        assert_eq!(parse_wireless(&text[..text.rfind(" wlan0").unwrap()]), None);
    }

    const STAT: &str = "cpu  1000 50 300 8000 100 10 20 0 0 0
cpu0 500 25 150 4000 50 5 10 0 0 0
cpu1 500 25 150 4000 50 5 10 0 0 0
intr 12345 1 2 3
ctxt 999
btime 1700000000
processes 4242
procs_running 3
procs_blocked 1
";

    /// /proc/pressure/* as a 6.x kernel prints them (cpu has a "full" line
    /// since 5.13; zeros on the host level).
    const PSI_CPU_T0: &str = "some avg10=2.04 avg60=1.10 avg300=0.52 total=81236548\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
    const PSI_CPU_T1: &str = "some avg10=2.31 avg60=1.15 avg300=0.53 total=81361548\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
    const PSI_IO_T0: &str = "some avg10=0.00 avg60=0.12 avg300=0.40 total=9000000\nfull avg10=0.00 avg60=0.10 avg300=0.33 total=7000000\n";
    const PSI_IO_T1: &str = "some avg10=4.80 avg60=1.12 avg300=0.61 total=9480000\nfull avg10=3.90 avg60=0.90 avg300=0.50 total=7390000\n";

    #[test]
    fn psi_totals_give_exact_stall_ms_per_second() {
        let (a, b) = (parse_pressure(PSI_CPU_T0), parse_pressure(PSI_CPU_T1));
        // 125 000 us stalled over 1 s = 125 ms/s (avg10 says 2.31%)
        assert_eq!(stall_ms_per_s(a.some_us, b.some_us, 1.0), Some(125.0));
        assert_eq!(stall_ms_per_s(a.full_us, b.full_us, 1.0), Some(0.0));
        let (a, b) = (parse_pressure(PSI_IO_T0), parse_pressure(PSI_IO_T1));
        // over 2 s: 480 ms and 390 ms stalled
        assert_eq!(stall_ms_per_s(a.some_us, b.some_us, 2.0), Some(240.0));
        assert_eq!(stall_ms_per_s(a.full_us, b.full_us, 2.0), Some(195.0));
        // first reading, kernels without "full", a reset counter, no time
        assert_eq!(stall_ms_per_s(None, b.some_us, 1.0), None);
        assert_eq!(stall_ms_per_s(a.some_us, None, 1.0), None);
        assert_eq!(stall_ms_per_s(b.some_us, a.some_us, 1.0), None);
        assert_eq!(stall_ms_per_s(a.some_us, b.some_us, 0.0), None);
        // jitter: 1.2 s of stall reported over a 1 s tick is capped
        assert_eq!(stall_ms_per_s(Some(0), Some(1_200_000), 1.0), Some(1000.0));
    }

    #[test]
    fn busiest_core_and_busy_core_count() {
        assert_eq!(core_summary([]), None);
        assert_eq!(core_summary([12.5, 99.6, 80.0, 79.9]), Some((99.6, 2)));
        assert_eq!(core_summary([0.0, 0.0]), Some((0.0, 0)));
        // from /proc/stat ticks, as the Linux collector computes them
        let (mut c0, mut c1) = (Vec::new(), Vec::new());
        parse_stat("cpu  0 0 0 0 0 0 0 0\ncpu0 100 0 0 900 0 0 0 0\ncpu1 100 0 0 900 0 0 0 0\n", &mut c0);
        parse_stat("cpu  0 0 0 0 0 0 0 0\ncpu0 190 0 5 905 0 0 0 0\ncpu1 110 0 0 990 0 0 0 0\n", &mut c1);
        let busy = (0..2).filter_map(|i| cpu_split(&c0[i], &c1[i])).map(|s| s.busy);
        let (mx, n) = core_summary(busy).unwrap();
        assert!((mx - 95.0).abs() < 1e-9, "{mx}");
        assert_eq!(n, 1);
    }

    /// Regression: with a CPU offline, every later one took the slot (and
    /// the series) of the one before it.
    #[test]
    fn an_offline_cpu_keeps_the_others_in_their_slots() {
        let line = |n: usize, busy: u64, idle: u64| format!("cpu{n} {busy} 0 0 {idle} 0 0 0 0 0 0\n");
        let all = "cpu  9 0 0 9 0 0 0 0 0 0\n";
        let (mut prev, mut cur) = (Vec::new(), Vec::new());
        // cpu2 of four is offline
        let st = parse_stat(&format!("{all}{}{}{}", line(0, 100, 900), line(1, 100, 900), line(3, 100, 900)), &mut prev);
        assert_eq!((st.ncores, prev.len(), st.over), (3, 4, false));
        assert_eq!(prev[2], [0; 8]);
        parse_stat(&format!("{all}{}{}{}", line(0, 100, 1000), line(1, 150, 950), line(3, 200, 900)), &mut cur);
        let busy = |a: &[CpuTicks], b: &[CpuTicks]| -> Vec<Option<i64>> { a.iter().zip(b).map(|(a, b)| cpu_busy(a, b).map(|v| v as i64)).collect() };
        assert_eq!(busy(&prev, &cur), [Some(0), Some(50), None, Some(100)]);
        // it comes online: no value made of its counters since boot, then one
        let mut on = Vec::new();
        parse_stat(&format!("{all}{}{}{}{}", line(0, 100, 1100), line(1, 150, 1050), line(2, 500, 500), line(3, 300, 900)), &mut on);
        assert_eq!(busy(&cur, &on), [Some(0), Some(0), None, Some(100)]);
        // and goes offline again: no value
        assert_eq!(cpu_busy(&on[2], &cur[2]), None);
        // the last CPU offline only shortens the list
        let st = parse_stat(&format!("{all}{}", line(0, 1, 1)), &mut on);
        assert_eq!((st.ncores, on.len()), (1, 1));
        let st = parse_stat(&format!("{all}{}cpu99999999 1 1 1 1\n", line(0, 1, 1)), &mut on);
        assert_eq!((st.ncores, on.len(), st.over), (1, 1, true));
        let names = ["cpu10", "cpu2", "cpufreq", "cpuidle", "cpu0", "online", "cpu"].map(String::from);
        assert_eq!(cpu_numbers(&names), [0, 2, 10]);
    }

    #[test]
    fn disk_net_and_tcp_detail_counters() {
        let at = |line: &str| parse_diskstat_rest(diskstat_name(line).unwrap().1).unwrap();
        let a = at("   8       0 sda 100 5 8000 50 200 7 16000 400 0 300 450 0 0 0 0");
        assert_eq!(a, DiskCounters { rd_sectors: 8000, wr_sectors: 16000, io_ms: 300, rd_ios: 100, wr_ios: 200, rd_ms: 50, wr_ms: 400 });
        let b = at("   8       0 sda 110 5 8000 60 230 7 16000 430 0 300 450 0 0 0 0");
        assert_eq!(b.io_since(&a, 5.0), Some((2.0, 6.0, Some(1.0))));
        assert_eq!(b.io_since(&b, 5.0), Some((0.0, 0.0, None)));
        // a disk re-plugged under the same name starts over
        assert_eq!(a.io_since(&b, 5.0), None);
        assert_eq!(b.io_since(&a, 0.0), None);

        let (name, rest) = netdev_name("  eth0: 1000 10 1 2 0 0 0 5 2000 20 3 4 0 0 0 0").unwrap();
        let n = parse_netdev_rest(rest).unwrap();
        assert_eq!((name, n.rx, n.tx, n.detail), ("eth0", 1000, 2000, [10, 20, 1, 3, 2, 4]));
        assert_eq!(parse_netdev_rest(b"1 2 3"), None);

        let snmp = "Ip: Forwarding DefaultTTL\nIp: 1 64\nTcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails EstabResets CurrEstab InSegs OutSegs RetransSegs InErrs OutRsts InCsumErrors\nTcp: 1 200 120000 -1 5021 310 9 80 14 900000 800000 77 0 12 0\nUdp: InDatagrams\nUdp: 4\n";
        assert_eq!(parse_snmp_tcp(snmp), Some(TcpCounters { estab: 14, retrans: 77, active: 5021, passive: 310 }));
        assert_eq!(parse_snmp_tcp("Ip: a\nIp: 1\n"), None);
        assert_eq!(parse_snmp_tcp("Tcp: CurrEstab\n"), None);
    }

    #[test]
    fn steal_interrupts_and_switches() {
        let mut cores = Vec::new();
        let st = parse_stat(STAT, &mut cores);
        assert_eq!((st.intr, st.ctxt), (12345, 999));
        let s = cpu_split(&[0; 8], &[10, 0, 10, 50, 0, 5, 5, 20]).unwrap();
        assert!((s.irq - 10.0).abs() < 1e-9 && (s.steal - 20.0).abs() < 1e-9 && (s.sys - 20.0).abs() < 1e-9, "{s:?}");
        let m = parse_meminfo(
            "Dirty: 2048 kB\nWriteback: 1024 kB\nSReclaimable: 10 kB\nSUnreclaim: 20 kB\nHugePages_Total: 8\nHugePages_Free: 3\nHugepagesize: 2048 kB\n",
        );
        assert_eq!((m.dirty, m.writeback, m.slab(), m.huge()), (2048, 1024, 30, (16384, 6144)));
    }

    #[test]
    fn stat_and_cpu_split() {
        let mut cores = Vec::new();
        let st = parse_stat(STAT, &mut cores);
        assert_eq!(st.ncores, 2);
        assert_eq!(st.total[0], 1000);
        assert_eq!(st.forks, 4242);
        assert_eq!(st.procs_running, 3);
        let mut later = st.total;
        later[0] += 60;
        later[2] += 20;
        later[3] += 100;
        later[4] += 20;
        let s = cpu_split(&st.total, &later).unwrap();
        assert!((s.busy - 40.0).abs() < 1e-9);
        assert!((s.usr - 30.0).abs() < 1e-9);
        assert!((s.iow - 10.0).abs() < 1e-9);
        assert!(cpu_split(&st.total, &st.total).is_none());
    }

    #[test]
    fn meminfo() {
        let m = parse_meminfo(
            "MemTotal:       65000000 kB
MemFree:         1000000 kB
MemAvailable:   30000000 kB
Buffers:          100000 kB
Cached:         20000000 kB
SwapCached:            0 kB
SReclaimable:     500000 kB
SwapTotal:       8000000 kB
SwapFree:        7000000 kB
SUnreclaim:       300000 kB
KernelStack:       20000 kB
PageTables:        60000 kB
Percpu:            10000 kB
",
        );
        assert_eq!(m.wired(), 390000);
        assert_eq!(m.total, 65000000);
        assert_eq!(m.available, 30000000);
        assert_eq!(m.sreclaimable, 500000);
        assert_eq!(m.swap_free, 7000000);
    }

    #[test]
    fn pressure_vmstat_arc_mmstat_load() {
        let p = parse_pressure(
            "some avg10=1.50 avg60=0.80 avg300=0.10 total=123456
full avg10=0.00 avg60=0.00 avg300=0.00 total=789
",
        );
        assert_eq!(p.some_us, Some(123456));
        assert_eq!(p.full_us, Some(789));
        assert!((p.some_avg10.unwrap() - 1.5).abs() < 1e-9);
        assert!(parse_pressure("some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n").full_us.is_none());
        assert_eq!(parse_vmstat("nr_free_pages 1\npswpin 10\npswpout 20\npgmajfault 30\n").pswpout, 20);
        let a = parse_arcstats(
            "13 1 0x01 123 33456 1234 5678
name                            type data
hits                            4    1000
misses                          4    10
size                            4    2147483648
",
        );
        assert_eq!(a.size, 2147483648);
        assert_eq!(a.misses, 10);
        assert_eq!(parse_mm_stat("4096 1024 2048 0 2048 0 0 0 0\n").unwrap()[0], 4096);
        let l = parse_load("2.50 1.00 0.50 2/300 1234\n").unwrap();
        assert!((l[0] - 2.5).abs() < 1e-9);
        assert!((l[2] - 0.5).abs() < 1e-9);
        assert_eq!(parse_btime("cpu 1 2 3\nbtime 1700000000\nprocesses 5\n"), Some(1700000000));
        let mhz = parse_cpuinfo_mhz("processor\t: 0\ncpu MHz\t\t: 2000.000\nprocessor\t: 1\ncpu MHz\t\t: 4000.000\n").unwrap();
        assert!((mhz - 3000.0).abs() < 1e-9);
        assert_eq!(core_label("Core 7\n"), Some(7));
        assert_eq!(core_label("Package id 0\n"), None);
    }

    #[test]
    fn diskstats_and_netdev() {
        let text = " 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0
   8       0 sda 1 2 3
   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0
";
        let mut d = diskstats(text);
        let a = d.next().unwrap();
        assert_eq!(a.name, "nvme0n1");
        assert_eq!(a.rd_sectors, 2048);
        assert_eq!(a.wr_sectors, 4096);
        assert_eq!(a.io_ms, 700);
        assert_eq!(d.next().unwrap().name, "sdb");
        assert!(d.next().is_none());
        let text = "Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0
  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0
";
        let mut n = netdev(text);
        assert_eq!(n.next().unwrap().name, "lo");
        let e = n.next().unwrap();
        assert_eq!(e.name, "eth0");
        assert_eq!(e.rx, 5000);
        assert_eq!(e.tx, 7000);
    }

    #[test]
    fn cgroup_files() {
        assert_eq!(parse_cpu_stat("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n").usage_us, 1500);
        assert_eq!(cgroup_v2_path("0::/user.slice/x.scope\n"), Some("/user.slice/x.scope"));
    }

    #[test]
    fn sig_and_gpu_metrics() {
        assert_eq!(sig(1234.0, 2), 1200.0);
        assert_eq!(sig(7.2, 2), 7.0);
        assert_eq!(sig(-1.0, 2), 0.0);
        let mut b = [0u8; 80];
        b[2] = 2;
        b[40..42].copy_from_slice(&15u16.to_le_bytes());
        b[42..44].copy_from_slice(&6000u16.to_le_bytes());
        b[44..46].copy_from_slice(&4000u16.to_le_bytes());
        b[46..48].copy_from_slice(&0xFFFFu16.to_le_bytes());
        let s = parse_gpu_metrics_v2(&b).unwrap();
        assert!((s.cpu - 6.0).abs() < 1e-9);
        assert!(s.gfx.is_none());
        assert_eq!(s.socket, Some(15.0));
    }

    #[test]
    fn saturating_sums_and_wrap_delta() {
        let m = MemInfo { sunreclaim: u64::MAX, percpu: 10, ..Default::default() };
        assert_eq!(m.wired(), u64::MAX);
        assert_eq!(wrap_delta(15, 10, 100), 5);
        assert_eq!(wrap_delta(5, 90, 100), 15);
        assert_eq!(wrap_delta(5, 90, 0), 0);
        assert_eq!(wrap_delta(5, 500, 100), 0);
        assert_eq!(wrap_delta(5, 10, u64::MAX), u64::MAX - 5);
    }

    #[test]
    fn arm_cpu_names_board_model_and_v3d_busy() {
        let pi4 = "processor\t: 0\nBogoMIPS\t: 108.00\nCPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x0\nCPU part\t: 0xd08\n";
        assert_eq!(arm_cpu_name(pi4).as_deref(), Some("Cortex-A72"));
        assert_eq!(arm_cpu_name("CPU implementer : 0x41\nCPU part : 0xd0b\n").as_deref(), Some("Cortex-A76"));
        assert_eq!(arm_cpu_name("CPU implementer : 0x41\nCPU part : 0xfff\n").as_deref(), Some("ARM 0x41/0xfff"));
        assert_eq!(arm_cpu_name("model name : AMD Ryzen\n"), None);
        assert_eq!(qcom_soc_name(b"asus,zenbook-a14-ux3407na\0qcom,glymur\0"), Some("Snapdragon X2 Elite"));
        assert_eq!(qcom_soc_name(b"lenovo,thinkpad-t14s\0qcom,x1e80100\0"), Some("Snapdragon X Elite"));
        assert_eq!(qcom_soc_name(b"raspberrypi,4-model-b\0brcm,bcm2711\0"), None);
        assert_eq!(qcom_adreno_name(b"qcom,adreno-44070001\0qcom,adreno\0"), "Qualcomm Adreno X2-90");
        assert_eq!(qcom_adreno_name(b"qcom,adreno-43050a01\0qcom,adreno\0"), "Qualcomm Adreno X1-85");
        assert_eq!(qcom_adreno_name(b"qcom,adreno\0"), "Qualcomm Adreno");
        assert_eq!(dt_model(b"Raspberry Pi 4 Model B Rev 1.2\0").as_deref(), Some("Raspberry Pi 4 Model B Rev 1.2"));
        assert_eq!(dt_model(b"\0"), None);
        let a = parse_v3d_stats("queue\ttimestamp\tjobs\truntime\nbin\t1000\t0\t0\nrender\t1000\t3\t500\n").unwrap();
        assert_eq!(a, (1000, vec![0, 500]));
        let b = parse_v3d_stats("queue\ttimestamp\tjobs\truntime\nbin\t2000\t1\t100\nrender\t2000\t9\t750\n").unwrap();
        assert_eq!(v3d_busy(&a, &b), Some(25.0));
        assert_eq!(v3d_busy(&b, &b), None);
        assert_eq!(parse_v3d_stats("queue\ttimestamp\tjobs\truntime\n"), None);
    }

    #[test]
    fn arm64_midr_table_entries() {
        let cases = [
            ("0x41", "0xd0c", "Neoverse-N1"),
            ("0x41", "0xd40", "Neoverse-V1"),
            ("0x41", "0xd42", "Cortex-A78AE"),
            ("0x41", "0xd49", "Neoverse-N2"),
            ("0x41", "0xd4f", "Neoverse-V2"),
            ("0x41", "0xd80", "Cortex-A520"),
            ("0x41", "0xd81", "Cortex-A720"),
            ("0x41", "0xd82", "Cortex-X4"),
            ("0x41", "0xd83", "Neoverse-V3AE"),
            ("0x41", "0xd84", "Neoverse-V3"),
            ("0x41", "0xd85", "Cortex-X925"),
            ("0x41", "0xd87", "Cortex-A725"),
            ("0x41", "0xd88", "Cortex-A520AE"),
            ("0x41", "0xd89", "Cortex-A720AE"),
            ("0x41", "0xd8e", "Neoverse-N3"),
            ("0x46", "0x001", "A64FX"),
            ("0x48", "0xd01", "Kunpeng-920"),
            ("0x4e", "0x004", "NVIDIA Carmel"),
            ("0x51", "0x001", "Qualcomm Oryon"),
            ("0x51", "0x002", "Qualcomm Oryon-2"),
            ("0x51", "0x205", "Qualcomm Kryo"),
            ("0x51", "0x800", "Qualcomm Falkor"),
            ("0x51", "0x801", "Qualcomm Kryo V2"),
            ("0x51", "0x999", "Qualcomm"),
            ("0x61", "0x022", "Apple M1"),
            ("0x61", "0x025", "Apple M1 Pro"),
            ("0x61", "0x029", "Apple M1 Max"),
            ("0x61", "0x032", "Apple M2"),
            ("0x61", "0x035", "Apple M2 Pro"),
            ("0x61", "0x039", "Apple M2 Max"),
            ("0x61", "0x999", "Apple"),
            ("0x6d", "0xd49", "Azure Cobalt 100"),
            ("0xc0", "0xac3", "AmpereOne"),
            ("0xc0", "0xac4", "AmpereOne M"),
            ("0xc0", "0x999", "Ampere"),
            ("0X41", "0XD8E", "Neoverse-N3"),
            ("0x99", "0x123", "ARM 0x99/0x123"),
        ];
        for (imp, part, want) in cases {
            let txt = format!("CPU implementer\t: {imp}\nCPU part\t: {part}\n");
            assert_eq!(arm_cpu_name(&txt).as_deref(), Some(want), "{imp}/{part}");
        }
    }

    #[test]
    fn rapl_zone_parsing_v2_helper_and_multi_socket_deltas() {
        assert_eq!(parse_powercap_zone_name("intel-rapl:0"), Some((0, None)));
        assert_eq!(parse_powercap_zone_name("intel-rapl:1"), Some((1, None)));
        assert_eq!(parse_powercap_zone_name("intel-rapl:0:0"), Some((0, Some(0))));
        assert_eq!(parse_powercap_zone_name("intel-rapl:0:1"), Some((0, Some(1))));
        assert_eq!(parse_powercap_zone_name("intel-rapl"), None);
        assert_eq!(parse_powercap_zone_name("intel-rapl-mmio:0"), None);
        assert_eq!(parse_powercap_zone_name("intel-rapl:0:0:0"), None);

        assert_eq!(classify_powercap_domain(false, "package-0\n"), Some(RaplDomain::Pkg));
        assert_eq!(classify_powercap_domain(false, "package-1"), Some(RaplDomain::Pkg));
        assert_eq!(classify_powercap_domain(false, "psys"), Some(RaplDomain::Psys));
        assert_eq!(classify_powercap_domain(false, "core"), None);
        assert_eq!(classify_powercap_domain(true, "core"), Some(RaplDomain::Core));
        assert_eq!(classify_powercap_domain(true, "dram"), Some(RaplDomain::Dram));
        assert_eq!(classify_powercap_domain(true, "uncore"), None);
        assert_eq!(classify_amd_energy_label("Esocket0\n"), Some(RaplDomain::Pkg));
        assert_eq!(classify_amd_energy_label("Ecore015\n"), Some(RaplDomain::Core));
        assert_eq!(classify_amd_energy_label("other"), None);

        assert_eq!(
            parse_rapl_helper_v2("v2 pkg:1000:5000 core:400:5000 dram:-:2000 psys:9000:0"),
            Some(vec![
                (RaplDomain::Pkg, Some(1000), 5000),
                (RaplDomain::Core, Some(400), 5000),
                (RaplDomain::Dram, None, 2000),
                (RaplDomain::Psys, Some(9000), 0),
            ])
        );
        assert_eq!(parse_rapl_helper_v2("v2 -"), Some(Vec::new()));
        assert_eq!(parse_rapl_helper_v2("2000000 500000 10000000 10000000"), None);
        assert_eq!(parse_rapl_helper_v2("v2 bad:1:2"), None);

        // Dual-socket summation with independent counter wrap on socket 0,
        // both core and dram children on each socket, plus psys.
        let domains = [RaplDomain::Pkg, RaplDomain::Core, RaplDomain::Dram, RaplDomain::Pkg, RaplDomain::Core, RaplDomain::Dram, RaplDomain::Psys];
        let prev = [Some(9_000_000), Some(1_000_000), Some(500_000), Some(4_000_000), Some(2_000_000), Some(800_000), Some(10_000_000)];
        let cur = [Some(1_000_000), Some(2_500_000), Some(1_000_000), Some(7_000_000), Some(3_500_000), Some(1_300_000), Some(18_000_000)];
        let max = [10_000_000, 10_000_000, 10_000_000, 10_000_000, 10_000_000, 10_000_000, 100_000_000];
        let w = rapl_watts_from_deltas(&domains, &prev, &cur, &max, 1.0);
        assert_eq!(w, RaplWatts { pkg: Some(5.0), core: Some(3.0), dram: Some(1.0), psys: Some(8.0) });

        // Missing reading on one socket suppresses that domain rather than emitting a half-sum.
        let mut partial = cur;
        partial[3] = None;
        let w_partial = rapl_watts_from_deltas(&domains, &prev, &partial, &max, 1.0);
        assert_eq!(w_partial.pkg, None);
        assert_eq!(w_partial.core, Some(3.0));
        assert_eq!(w_partial.dram, Some(1.0));
        assert_eq!(w_partial.psys, Some(8.0));

        assert_eq!(rapl_watts_from_deltas(&domains, &prev, &cur, &max, 0.01), RaplWatts::default());
    }

    fn put_fixture(root: &std::path::Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rapl_powercap_filesystem_fixture() {
        let tmp = crate::store::TmpDir::new("rapl-pc");
        put_fixture(&tmp.0, "intel-rapl:0/name", "package-0\n");
        put_fixture(&tmp.0, "intel-rapl:0/energy_uj", "1000\n");
        put_fixture(&tmp.0, "intel-rapl:0/max_energy_range_uj", "262143328850\n");
        put_fixture(&tmp.0, "intel-rapl:0:0/name", "core\n");
        put_fixture(&tmp.0, "intel-rapl:0:0/energy_uj", "500\n");
        put_fixture(&tmp.0, "intel-rapl:0:1/name", "dram\n");
        put_fixture(&tmp.0, "intel-rapl:0:1/energy_uj", "200\n");
        put_fixture(&tmp.0, "intel-rapl:0:2/name", "uncore\n");
        put_fixture(&tmp.0, "intel-rapl:0:2/energy_uj", "100\n");
        put_fixture(&tmp.0, "intel-rapl:1/name", "package-1\n");
        put_fixture(&tmp.0, "intel-rapl:1/energy_uj", "1100\n");
        // Nested child without flat symlink
        put_fixture(&tmp.0, "intel-rapl:1/intel-rapl:1:0/name", "core\n");
        put_fixture(&tmp.0, "intel-rapl:1/intel-rapl:1:0/energy_uj", "600\n");
        put_fixture(&tmp.0, "intel-rapl:2/name", "psys\n");
        put_fixture(&tmp.0, "intel-rapl:2/energy_uj", "3000\n");
        // MMIO mirror must be skipped
        put_fixture(&tmp.0, "intel-rapl-mmio:0/name", "package-0\n");
        put_fixture(&tmp.0, "intel-rapl-mmio:0/energy_uj", "1000\n");

        let zones = discover_powercap_zones(&tmp.0);
        assert_eq!(
            zones.iter().map(|z| z.domain).collect::<Vec<_>>(),
            [RaplDomain::Pkg, RaplDomain::Core, RaplDomain::Dram, RaplDomain::Pkg, RaplDomain::Core, RaplDomain::Psys]
        );
        assert_eq!(zones[0].max_uj, 262_143_328_850);
    }

    #[test]
    fn amd_energy_and_zenergy_filesystem_fixture() {
        let tmp = crate::store::TmpDir::new("amd-energy");
        put_fixture(&tmp.0, "hwmon0/name", "k10temp\n");
        put_fixture(&tmp.0, "hwmon2/name", "amd_energy\n");
        put_fixture(&tmp.0, "hwmon2/energy1_label", "Ecore000\n");
        put_fixture(&tmp.0, "hwmon2/energy1_input", "100\n");
        put_fixture(&tmp.0, "hwmon2/energy2_label", "Ecore001\n");
        put_fixture(&tmp.0, "hwmon2/energy2_input", "200\n");
        put_fixture(&tmp.0, "hwmon2/energy10_label", "Esocket0\n");
        put_fixture(&tmp.0, "hwmon2/energy10_input", "1000\n");
        put_fixture(&tmp.0, "hwmon2/energy11_label", "Esocket1\n");
        put_fixture(&tmp.0, "hwmon2/energy11_input", "2000\n");
        put_fixture(&tmp.0, "hwmon10/name", "zenergy\n");
        put_fixture(&tmp.0, "hwmon10/energy1_label", "Esocket0\n");
        put_fixture(&tmp.0, "hwmon10/energy1_input", "500\n");

        let zones = discover_amd_energy_zones(&tmp.0);
        assert_eq!(zones.iter().map(|z| z.domain).collect::<Vec<_>>(), [RaplDomain::Core, RaplDomain::Core, RaplDomain::Pkg, RaplDomain::Pkg, RaplDomain::Pkg]);
    }

    #[test]
    fn intel_gpu_sysfs_fixtures_and_metrics() {
        let tmp = crate::store::TmpDir::new("intel-gpu");
        // 1) i915 integrated GPU (legacy single-gt layout)
        let igpu = tmp.0.join("card0");
        put_fixture(&igpu, "device/vendor", "0x8086\n");
        put_fixture(&igpu, "power/rc6_residency_ms", "12000\n");
        put_fixture(&igpu, "gt_act_freq_mhz", "650\n");
        let p0 = discover_intel_gpu_at(&igpu, "card0", IntelDriver::I915).unwrap();
        assert!(!p0.discrete);
        assert_eq!(p0.driver, IntelDriver::I915);
        assert!(p0.idle_ms.unwrap().ends_with("rc6_residency_ms"));
        assert!(p0.freq_mhz.unwrap().ends_with("gt_act_freq_mhz"));
        assert!(p0.power_uw.is_none() && p0.energy_uj.is_none() && p0.temp.is_none());

        // 2) i915 discrete GPU (multi-gt layout + energy1_input + lmem_avail_bytes)
        let dgpu = tmp.0.join("card1");
        put_fixture(&dgpu, "device/vendor", "0x8086\n");
        put_fixture(&dgpu, "gt/gt0/rc6_residency_ms", "5000\n");
        put_fixture(&dgpu, "gt/gt0/rps_act_freq_mhz", "1800\n");
        put_fixture(&dgpu, "device/lmem_total_bytes", &(16u64 << 30).to_string());
        put_fixture(&dgpu, "device/lmem_avail_bytes", &(12u64 << 30).to_string());
        put_fixture(&dgpu, "device/hwmon/hwmon3/energy1_input", "50000000\n");
        put_fixture(&dgpu, "device/hwmon/hwmon3/power1_max", "225000000\n");
        put_fixture(&dgpu, "device/hwmon/hwmon3/temp1_input", "58000\n");
        let p1 = discover_intel_gpu_at(&dgpu, "card1", IntelDriver::I915).unwrap();
        assert!(p1.discrete);
        assert_eq!(p1.vram_total, 16u64 << 30);
        assert!(p1.vram_used.is_none() && p1.vram_avail.is_some());
        assert!(p1.power_uw.is_none() && p1.energy_uj.is_some());
        assert!(p1.power_limit_uw.is_some() && p1.temp.is_some());

        // 3) xe discrete GPU (tile0/gt0 + power1_average preferred over energy1_input)
        let xegpu = tmp.0.join("card2");
        put_fixture(&xegpu, "device/vendor", "0x8086\n");
        put_fixture(&xegpu, "device/tile0/gt0/gtidle/idle_residency_ms", "2000\n");
        put_fixture(&xegpu, "device/tile0/gt0/freq0/act_freq", "2400\n");
        put_fixture(&xegpu, "device/mem_info_vram_total", &(12u64 << 30).to_string());
        put_fixture(&xegpu, "device/mem_info_vram_used", &(3u64 << 30).to_string());
        put_fixture(&xegpu, "device/hwmon/hwmon5/power1_average", "75000000\n");
        put_fixture(&xegpu, "device/hwmon/hwmon5/energy1_input", "99999999\n");
        put_fixture(&xegpu, "device/hwmon/hwmon5/power1_cap", "190000000\n");
        put_fixture(&xegpu, "device/hwmon/hwmon5/temp1_input", "62000\n");
        let p2 = discover_intel_gpu_at(&xegpu, "card2", IntelDriver::Xe).unwrap();
        assert!(p2.discrete);
        assert_eq!(p2.driver, IntelDriver::Xe);
        assert!(p2.power_uw.is_some() && p2.energy_uj.is_none());
        assert!(p2.vram_used.is_some() && p2.vram_avail.is_none());

        // Non-Intel vendor rejected
        let amd = tmp.0.join("card3");
        put_fixture(&amd, "device/vendor", "0x1002\n");
        put_fixture(&amd, "gt_act_freq_mhz", "1000\n");
        assert!(discover_intel_gpu_at(&amd, "card3", IntelDriver::I915).is_none());

        // Utilization & energy calculations
        assert_eq!(intel_active_pct(1000, 1000, 1.0), Some(100.0));
        assert_eq!(intel_active_pct(1000, 1250, 1.0), Some(75.0));
        assert_eq!(intel_active_pct(1000, 2000, 1.0), Some(0.0));
        assert_eq!(intel_active_pct(1000, 2200, 1.0), Some(0.0));
        assert_eq!(intel_active_pct(0, 0, 1.0), None);
        assert_eq!(intel_active_pct(2000, 1000, 1.0), None);
        assert_eq!(intel_active_pct(1000, 1100, 0.01), None);

        assert_eq!(intel_energy_watts(10_000_000, 55_000_000, 1.0), Some(45.0));
        assert_eq!(intel_energy_watts(55_000_000, 10_000_000, 1.0), None);
        assert_eq!(intel_energy_watts(10_000_000, 55_000_000, 0.01), None);
    }

    #[cfg(unix)]
    #[test]
    fn intel_gpu_drm_dir_discovery() {
        let tmp = crate::store::TmpDir::new("intel-drm-dir");
        std::fs::create_dir_all(tmp.0.join("drv/i915")).unwrap();
        std::fs::create_dir_all(tmp.0.join("drv/xe")).unwrap();
        std::fs::create_dir_all(tmp.0.join("drv/amdgpu")).unwrap();
        put_fixture(&tmp.0, "card0/device/vendor", "0x8086\n");
        put_fixture(&tmp.0, "card0/gt_act_freq_mhz", "500\n");
        std::os::unix::fs::symlink(tmp.0.join("drv/i915"), tmp.0.join("card0/device/driver")).unwrap();
        put_fixture(&tmp.0, "card0-DP-1/status", "connected\n");
        put_fixture(&tmp.0, "card1/device/vendor", "0x1002\n");
        std::os::unix::fs::symlink(tmp.0.join("drv/amdgpu"), tmp.0.join("card1/device/driver")).unwrap();
        put_fixture(&tmp.0, "card2/device/vendor", "0x8086\n");
        put_fixture(&tmp.0, "card2/device/tile0/gt0/freq0/act_freq", "2000\n");
        std::os::unix::fs::symlink(tmp.0.join("drv/xe"), tmp.0.join("card2/device/driver")).unwrap();

        let gpus = discover_intel_gpus(&tmp.0);
        assert_eq!(gpus.len(), 2);
        assert_eq!((gpus[0].card.as_str(), gpus[0].driver), ("card0", IntelDriver::I915));
        assert_eq!((gpus[1].card.as_str(), gpus[1].driver), ("card2", IntelDriver::Xe));
    }

    #[test]
    fn byte_integer_parsers_handle_boundaries_whitespace_and_overflow() {
        assert_eq!(parse_u64_bytes(b"0"), Some(0));
        assert_eq!(parse_u64_bytes(b"18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_u64_bytes(b"18446744073709551616"), None);
        assert_eq!(parse_u64_bytes(b""), None);
        assert_eq!(parse_u64_bytes(b"-1"), None);
        assert_eq!(parse_u64_bytes(b"12a"), None);

        assert_eq!(parse_u64_trimmed(b"  42\r\n"), Some(42));
        assert_eq!(parse_u64_trimmed(b"\t0\n"), Some(0));
        assert_eq!(parse_u64_trimmed(b"   \n"), None);

        assert_eq!(parse_i64_bytes(b" 0\n"), Some(0));
        assert_eq!(parse_i64_bytes(b"-0"), Some(0));
        assert_eq!(parse_i64_bytes(b"9223372036854775807\n"), Some(i64::MAX));
        assert_eq!(parse_i64_bytes(b"9223372036854775808"), None);
        assert_eq!(parse_i64_bytes(b"-9223372036854775808\r\n"), Some(i64::MIN));
        assert_eq!(parse_i64_bytes(b"-9223372036854775809"), None);
        assert_eq!(parse_i64_bytes(b"-"), None);
        assert_eq!(parse_i64_bytes(b""), None);
    }

    #[test]
    fn cpu_busy_matches_cpu_split_and_handles_u64_max() {
        let cases = [
            ([100, 10, 50, 800, 40, 5, 5, 0], [160, 15, 70, 900, 60, 10, 10, 5]),
            ([100, 0, 0, 900, 0, 0, 0, 0], [100, 0, 0, 900, 0, 0, 0, 0]),
            ([0, 0, 0, 100, 0, 0, 0, 0], [0, 0, 0, 200, 0, 0, 0, 0]),
            ([0, 0, 0, 1, 0, 0, 0, 0], [u64::MAX, 0, 0, u64::MAX, 0, 0, 0, 0]),
        ];
        for (prev, cur) in cases {
            let b = cpu_busy(&prev, &cur);
            let s = cpu_split(&prev, &cur).map(|x| x.busy);
            match (b, s) {
                (None, None) => {}
                (Some(x), Some(y)) => assert!((x - y).abs() < 1e-9, "{x} != {y}"),
                other => panic!("mismatch: {other:?}"),
            }
        }
    }

    #[test]
    fn pressure_totals_diskstat_and_netdev_fast_paths_match_full_parsers() {
        for text in [PSI_CPU_T0, PSI_IO_T1, "some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n", "some avg10=bad total=99\nfull total=12\n", "garbage\n", ""] {
            let full = parse_pressure(text);
            assert_eq!(parse_pressure_totals(text), (full.some_us, full.full_us), "{text:?}");
        }

        // Large /proc/stat with a multi-kilobyte intr line skipped cleanly
        let big_intr = format!("intr {}\n", "0 ".repeat(2000));
        let stat_txt = format!("cpu  10 20 30 40 50 60 70 80\ncpu0 1 2 3 4 5 6 7 8\n{big_intr}processes 777\nprocs_running 4\nprocs_blocked 2\n");
        let mut cores = Vec::new();
        let st = parse_stat(&stat_txt, &mut cores);
        assert_eq!(st.ncores, 1);
        assert_eq!(st.total, [10, 20, 30, 40, 50, 60, 70, 80]);
        assert_eq!(cores[0], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!((st.forks, st.procs_running, st.procs_blocked), (777, 4, 2));

        // Leading whitespace / tabs in vmstat and arcstats
        let vm = parse_vmstat("  nr_free_pages 123\n\tpswpin\t11\npswpout  22\npgmajfault 33\np_other 99\n");
        assert_eq!((vm.pswpin, vm.pswpout, vm.pgmajfault), (11, 22, 33));
        let arc = parse_arcstats("size 4 999\n  hits\t4\t50\nmisses 4 5\nother 4 1\n");
        assert_eq!((arc.size, arc.hits, arc.misses), (999, 50, 5));

        // Buffer reuse for V3D stats and RAPL helper v2 replies
        let mut run = Vec::new();
        assert_eq!(parse_v3d_stats_into("q\tts\tj\tr\nbin\t100\t0\t10\nrender\t100\t1\t20\ncsd\t100\t0\t30\n", &mut run), Some(100));
        assert_eq!(run, [10, 20, 30]);
        assert_eq!(parse_v3d_stats_into("q\tts\tj\tr\nbin\t200\t0\t60\n", &mut run), Some(200));
        assert_eq!(run, [60]); // no stale tail from previous 3-queue parse

        let mut rapl = Vec::new();
        assert!(parse_rapl_helper_v2_into("v2 pkg:10:100 dram:20:200", &mut rapl));
        assert_eq!(rapl.len(), 2);
        assert!(!parse_rapl_helper_v2_into("legacy 1 2 3 4", &mut rapl));
        assert!(parse_rapl_helper_v2_into("v2 -", &mut rapl));
        assert!(rapl.is_empty());

        // Clock (10 MHz) and high-rate Wi-Fi (1 Mbps) quantization for chunk compression
        assert_eq!(quantize_mhz(3154.0), 3150.0);
        assert_eq!(quantize_mhz(3156.0), 3160.0);
        assert_eq!(quantize_mhz(0.0), 0.0);
        assert_eq!(quantize_mhz(-5.0), 0.0);
        assert_eq!(quantize_mhz(f64::NAN), 0.0);
        assert_eq!(quantize_wifi_rate(1441.2), 1441.0);
        assert_eq!(quantize_wifi_rate(866.7), 867.0);
        assert_eq!(quantize_wifi_rate(6.5), 6.5);
        assert_eq!(quantize_wifi_rate(0.0), 0.0);
    }
}
