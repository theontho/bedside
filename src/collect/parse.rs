//! Allocation-free parsers for /proc and /sys text (Linux; compiled
//! everywhere so the fixture tests run on any host).
#![allow(dead_code)]

pub fn parse_u64(s: &str) -> Option<u64> {
    s.parse().ok()
}

pub fn parse_i64(s: &str) -> Option<i64> {
    s.trim_matches(|c| c == ' ' || c == '\n' || c == '\t').parse().ok()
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

pub fn fields(line: &str) -> impl Iterator<Item = &str> {
    line.split([' ', '\t']).filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------- /proc/stat

/// user nice system idle iowait irq softirq steal
pub type CpuTicks = [u64; 8];

#[derive(Clone, Copy, Debug, Default)]
pub struct Stat {
    pub total: CpuTicks,
    pub ncores: usize,
    pub procs_running: u64,
    pub procs_blocked: u64,
    pub forks: u64,
}

/// Parse /proc/stat; per-core ticks go into `cores` (up to its length).
pub fn parse_stat(text: &str, cores: &mut [CpuTicks]) -> Stat {
    let mut st = Stat::default();
    for line in text.split('\n') {
        if line.starts_with("cpu") {
            let mut f = fields(line);
            let Some(name) = f.next() else { continue };
            let mut ticks = [0u64; 8];
            for t in ticks.iter_mut() {
                *t = parse_u64(f.next().unwrap_or("0")).unwrap_or(0);
            }
            if name.len() == 3 {
                st.total = ticks;
            } else if st.ncores < cores.len() {
                cores[st.ncores] = ticks;
                st.ncores += 1;
            }
        } else if let Some(v) = line.strip_prefix("procs_running ") {
            st.procs_running = parse_u64(v).unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("procs_blocked ") {
            st.procs_blocked = parse_u64(v).unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("processes ") {
            st.forks = parse_u64(v).unwrap_or(0);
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
    pub steal: f64,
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
        steal: d[7] * k,
    })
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
}

impl MemInfo {
    /// Kernel memory that cannot be reclaimed (kB): the Linux "wired".
    pub fn wired(&self) -> u64 {
        self.sunreclaim.saturating_add(self.kernel_stack).saturating_add(self.page_tables).saturating_add(self.percpu)
    }
}

pub fn parse_meminfo(text: &str) -> MemInfo {
    let mut m = MemInfo::default();
    for line in text.split('\n') {
        let Some(colon) = line.find(':') else { continue };
        let Some(v) = fields(&line[colon + 1..]).next().and_then(parse_u64) else { continue };
        match &line[..colon] {
            "MemTotal" => m.total = v,
            "MemFree" => m.free = v,
            "MemAvailable" => m.available = v,
            "Buffers" => m.buffers = v,
            "Cached" => m.cached = v,
            "SReclaimable" => m.sreclaimable = v,
            "SwapTotal" => m.swap_total = v,
            "SwapFree" => m.swap_free = v,
            "SUnreclaim" => m.sunreclaim = v,
            "KernelStack" => m.kernel_stack = v,
            "PageTables" => m.page_tables = v,
            "Percpu" => m.percpu = v,
            _ => {}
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
    for line in text.split('\n') {
        let mut f = fields(line);
        let (Some(k), Some(n)) = (f.next(), f.next().and_then(parse_u64)) else { continue };
        match k {
            "pswpin" => v.pswpin = n,
            "pswpout" => v.pswpout = n,
            "pgmajfault" => v.pgmajfault = n,
            _ => {}
        }
    }
    v
}

// ---------------------------------------------------------------- pressure

#[derive(Clone, Copy, Debug, Default)]
pub struct Pressure {
    pub some_us: Option<u64>,
    pub full_us: Option<u64>,
    pub some_avg10: Option<f64>,
}

/// /proc/pressure/* or a cgroup's *.pressure.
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
            }
            if let Some(v) = kv.strip_prefix("avg10=") {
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

/// A core counts as busy at or above this share (host-telemetry's `cbusy`).
pub const BUSY_CORE_PCT: f64 = 80.0;

/// Busiest core % and the number of cores at or above BUSY_CORE_PCT, from
/// per-core busy percentages; None without any core.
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

#[derive(Clone, Copy, Debug)]
pub struct Disk<'a> {
    pub name: &'a str,
    pub rd_sectors: u64,
    pub wr_sectors: u64,
    pub io_ms: u64,
}

pub fn diskstats(text: &str) -> impl Iterator<Item = Disk<'_>> {
    text.split('\n').filter_map(|line| {
        let mut cols = [""; 14];
        let mut f = fields(line);
        for c in cols.iter_mut() {
            *c = f.next()?;
        }
        Some(Disk {
            name: cols[2],
            rd_sectors: parse_u64(cols[5]).unwrap_or(0),
            wr_sectors: parse_u64(cols[9]).unwrap_or(0),
            io_ms: parse_u64(cols[12]).unwrap_or(0),
        })
    })
}

#[derive(Clone, Copy, Debug)]
pub struct Net<'a> {
    pub name: &'a str,
    pub rx: u64,
    pub tx: u64,
}

pub fn netdev(text: &str) -> impl Iterator<Item = Net<'_>> {
    text.split('\n').filter_map(|line| {
        let colon = line.find(':')?;
        let name = line[..colon].trim_matches(' ');
        let mut cols = [0u64; 9];
        let mut f = fields(&line[colon + 1..]);
        for c in cols.iter_mut() {
            *c = parse_u64(f.next()?).unwrap_or(0);
        }
        Some(Net { name, rx: cols[0], tx: cols[8] })
    })
}

// ---------------------------------------------------------------- zfs / zram / misc

#[derive(Clone, Copy, Debug, Default)]
pub struct Arc {
    pub size: u64,
    pub hits: u64,
    pub misses: u64,
}

pub fn parse_arcstats(text: &str) -> Arc {
    let mut a = Arc::default();
    for line in text.split('\n') {
        let mut f = fields(line);
        let (Some(k), Some(_), Some(v)) = (f.next(), f.next(), f.next()) else { continue };
        let Some(v) = parse_u64(v) else { continue };
        match k {
            "size" => a.size = v,
            "hits" => a.hits = v,
            "misses" => a.misses = v,
            _ => {}
        }
    }
    a
}

/// /proc/net/wireless: the first interface's signal level and noise (dBm),
/// as (interface, level, noise). Fields carry a trailing '.' ("-54."); a
/// noise outside -150..0 (drivers print -256) means none is reported.
pub fn parse_wireless(text: &str) -> Option<(&str, f64, Option<f64>)> {
    let num = |v: &str| v.trim_end_matches('.').parse::<f64>().ok().filter(|x| (-150.0..0.0).contains(x));
    text.split('\n').skip(2).find_map(|line| {
        let (ifn, rest) = line.split_once(':')?;
        let mut f = fields(rest);
        let (_status, _link) = (f.next()?, f.next()?);
        let level = num(f.next()?)?;
        Some((ifn.trim(), level, f.next().and_then(num)))
    })
}

/// zram mm_stat: (orig_data_size, compr_data_size, mem_used_total) bytes.
pub fn parse_mm_stat(text: &str) -> Option<[u64; 3]> {
    let mut f = fields(text);
    let mut out = [0u64; 3];
    for o in out.iter_mut() {
        *o = parse_u64(f.next()?)?;
    }
    Some(out)
}

/// 1, 5 and 15-minute load averages from /proc/loadavg.
pub fn parse_load(text: &str) -> Option<[f64; 3]> {
    let mut f = fields(text);
    let mut out = [0f64; 3];
    for o in out.iter_mut() {
        *o = f.next()?.parse().ok()?;
    }
    Some(out)
}

/// "btime N" from /proc/stat: boot time in Unix seconds.
pub fn parse_btime(text: &str) -> Option<i64> {
    text.split('\n').find_map(|l| l.strip_prefix("btime ")).and_then(parse_i64)
}

/// Average "cpu MHz" over the processors listed in /proc/cpuinfo.
pub fn parse_cpuinfo_mhz(text: &str) -> Option<f64> {
    let (mut sum, mut n) = (0f64, 0usize);
    for line in text.split('\n') {
        if !line.starts_with("cpu MHz") {
            continue;
        }
        let Some(colon) = line.find(':') else { continue };
        if let Ok(v) = line[colon + 1..].trim_matches(|c| c == ' ' || c == '\t').parse::<f64>() {
            sum += v;
            n += 1;
        }
    }
    (n > 0).then(|| sum / n as f64)
}

/// coretemp label "Core 7" -> 7.
pub fn core_label(label: &str) -> Option<u32> {
    label.trim_matches(|c| c == ' ' || c == '\n').strip_prefix("Core ")?.parse().ok()
}

/// APU power split from an amdgpu gpu_metrics v2.x table (watts).
#[derive(Clone, Copy, Debug)]
pub struct ApuSplit {
    pub socket: Option<f64>,
    pub cpu: f64,
    pub soc: f64,
    pub gfx: Option<f64>,
}

pub fn parse_gpu_metrics_v2(b: &[u8]) -> Option<ApuSplit> {
    if b.len() < 64 || b[2] != 2 {
        return None;
    }
    let rd = |off: usize| u16::from_le_bytes([b[off], b[off + 1]]);
    let (sock, cpu, soc, gfx) = (rd(40), rd(42), rd(44), rd(46));
    if cpu == 0xFFFF || soc == 0xFFFF {
        return None;
    }
    let socket = if sock > 0 && sock < 1000 { Some(sock as f64) } else { None };
    let cpu_w = cpu as f64 / 1000.0;
    let soc_w = soc as f64 / 1000.0;
    if let Some(s) = socket
        && cpu_w > s * 1.5 + 5.0
    {
        return None;
    }
    Some(ApuSplit { socket, cpu: cpu_w, soc: soc_w, gfx: if gfx == 0xFFFF { None } else { Some(gfx as f64 / 1000.0) } })
}

/// cgroup cpu.stat: usage/user/system usec.
#[derive(Clone, Copy, Debug, Default)]
pub struct CpuStat {
    pub usage_us: u64,
    pub user_us: u64,
    pub system_us: u64,
}

pub fn parse_cpu_stat(text: &str) -> CpuStat {
    let mut c = CpuStat::default();
    for line in text.split('\n') {
        let mut f = fields(line);
        let (Some(k), Some(v)) = (f.next(), f.next().and_then(parse_u64)) else { continue };
        match k {
            "usage_usec" => c.usage_us = v,
            "user_usec" => c.user_us = v,
            "system_usec" => c.system_us = v,
            _ => {}
        }
    }
    c
}

/// Increase of a counter that wraps at `max` (RAPL energy_uj): a counter
/// that went down wrapped once, unless the range is unknown or the previous
/// value lies above the stated maximum (then the delta is unknown: 0).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn wrap_delta(cur: u64, prev: u64, max: u64) -> u64 {
    if cur >= prev {
        return cur - prev;
    }
    if max == 0 || prev > max {
        return 0;
    }
    cur.saturating_add(max - prev)
}

/// cgroup io.stat summed over devices: rbytes, wbytes.
pub fn parse_io_stat(text: &str) -> [u64; 2] {
    let mut out = [0u64; 2];
    for line in text.split('\n') {
        for kv in fields(line).skip(1) {
            if let Some(v) = kv.strip_prefix("rbytes=") {
                out[0] = out[0].saturating_add(parse_u64(v).unwrap_or(0));
            }
            if let Some(v) = kv.strip_prefix("wbytes=") {
                out[1] = out[1].saturating_add(parse_u64(v).unwrap_or(0));
            }
        }
    }
    out
}

/// The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path").
pub fn cgroup_v2_path(text: &str) -> Option<&str> {
    text.split('\n').find_map(|l| l.strip_prefix("0::"))
}

/// ARM cores have no "model name" in /proc/cpuinfo: name them from the
/// first "CPU implementer" / "CPU part" pair (Arm Ltd. parts, plus the
/// common non-Arm ones), e.g. 0x41/0xd08 -> "Cortex-A72".
pub fn arm_cpu_name(text: &str) -> Option<String> {
    let val = |key: &str| {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == key).then(|| v.trim().to_string())
        })
    };
    let hex = |s: String| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
    let imp = hex(val("CPU implementer")?)?;
    let part = val("CPU part").and_then(hex);
    let arm = |p: u64| -> Option<&'static str> {
        Some(match p {
            0xd03 => "Cortex-A53",
            0xd04 => "Cortex-A35",
            0xd05 => "Cortex-A55",
            0xd07 => "Cortex-A57",
            0xd08 => "Cortex-A72",
            0xd09 => "Cortex-A73",
            0xd0a => "Cortex-A75",
            0xd0b => "Cortex-A76",
            0xd0c => "Neoverse-N1",
            0xd0d => "Cortex-A77",
            0xd40 => "Neoverse-V1",
            0xd41 => "Cortex-A78",
            0xd44 => "Cortex-X1",
            0xd46 => "Cortex-A510",
            0xd47 => "Cortex-A710",
            0xd48 => "Cortex-X2",
            0xd49 => "Neoverse-N2",
            0xd4b => "Cortex-A78C",
            0xd4d => "Cortex-A715",
            0xd4e => "Cortex-X3",
            0xd4f => "Neoverse-V2",
            0xd80 => "Cortex-A520",
            0xd81 => "Cortex-A720",
            0xd82 => "Cortex-X4",
            0xd87 => "Cortex-A725",
            _ => return None,
        })
    };
    let name = match imp {
        0x41 => part.and_then(arm).map(str::to_string),
        0x61 => Some("Apple".to_string()),
        0x51 => Some("Qualcomm".to_string()),
        0x46 => Some("Fujitsu".to_string()),
        0x48 => Some("HiSilicon".to_string()),
        0xc0 => Some("Ampere".to_string()),
        _ => None,
    };
    name.or_else(|| Some(format!("ARM 0x{imp:02x}/0x{:03x}", part.unwrap_or(0))))
}

/// Board name from the device tree ("Raspberry Pi 4 Model B Rev 1.2\0").
pub fn dt_model(raw: &[u8]) -> Option<String> {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let s = String::from_utf8_lossy(&raw[..end]).trim().to_string();
    (!s.is_empty() && s.len() <= 80).then_some(s)
}

/// Broadcom V3D `gpu_stats` (Raspberry Pi 4/5): "queue timestamp jobs
/// runtime" rows, nanoseconds. Returns (timestamp, runtime per queue).
pub fn parse_v3d_stats(text: &str) -> Option<(u64, Vec<u64>)> {
    let mut ts = None;
    let mut run = Vec::new();
    for l in text.lines().skip(1) {
        let mut f = l.split_whitespace();
        let (_q, t, _jobs, r) = (f.next()?, f.next()?, f.next()?, f.next()?);
        ts = Some(parse_u64(t)?);
        run.push(parse_u64(r)?);
    }
    Some((ts?, run))
}

/// GPU busy % between two `gpu_stats` readings: the busiest queue's share
/// of the elapsed time (queues run concurrently, so they are not summed).
pub fn v3d_busy(prev: &(u64, Vec<u64>), cur: &(u64, Vec<u64>)) -> Option<f64> {
    let dt = cur.0.checked_sub(prev.0).filter(|&d| d > 0)? as f64;
    let max = cur.1.iter().zip(&prev.1).map(|(c, p)| c.saturating_sub(*p)).max()? as f64;
    Some((max / dt * 100.0).clamp(0.0, 100.0))
}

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
        let mut c0 = [[0u64; 8]; 4];
        let mut c1 = [[0u64; 8]; 4];
        parse_stat("cpu  0 0 0 0 0 0 0 0\ncpu0 100 0 0 900 0 0 0 0\ncpu1 100 0 0 900 0 0 0 0\n", &mut c0);
        parse_stat("cpu  0 0 0 0 0 0 0 0\ncpu0 190 0 5 905 0 0 0 0\ncpu1 110 0 0 990 0 0 0 0\n", &mut c1);
        let busy = (0..2).filter_map(|i| cpu_split(&c0[i], &c1[i])).map(|s| s.busy);
        let (mx, n) = core_summary(busy).unwrap();
        assert!((mx - 95.0).abs() < 1e-9, "{mx}");
        assert_eq!(n, 1);
    }

    #[test]
    fn stat_and_cpu_split() {
        let mut cores = [[0u64; 8]; 4];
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
        assert_eq!(e.tx, 7000);
    }

    #[test]
    fn cgroup_files() {
        assert_eq!(parse_cpu_stat("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n").usage_us, 1500);
        let io = parse_io_stat("259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n8:0 rbytes=1 wbytes=2\n");
        assert_eq!(io, [101, 202]);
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
        let io = parse_io_stat("8:0 rbytes=18446744073709551615 wbytes=1\n8:16 rbytes=5 wbytes=2\n");
        assert_eq!(io, [u64::MAX, 3]);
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
        assert_eq!(dt_model(b"Raspberry Pi 4 Model B Rev 1.2\0").as_deref(), Some("Raspberry Pi 4 Model B Rev 1.2"));
        assert_eq!(dt_model(b"\0"), None);
        let a = parse_v3d_stats("queue\ttimestamp\tjobs\truntime\nbin\t1000\t0\t0\nrender\t1000\t3\t500\n").unwrap();
        assert_eq!(a, (1000, vec![0, 500]));
        let b = parse_v3d_stats("queue\ttimestamp\tjobs\truntime\nbin\t2000\t1\t100\nrender\t2000\t9\t750\n").unwrap();
        assert_eq!(v3d_busy(&a, &b), Some(25.0));
        assert_eq!(v3d_busy(&b, &b), None);
        assert_eq!(parse_v3d_stats("queue\ttimestamp\tjobs\truntime\n"), None);
    }
}
