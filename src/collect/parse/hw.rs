use super::*;

// ---------------------------------------------------------------- zfs / zram / misc

#[derive(Clone, Copy, Debug, Default)]
pub struct Arc {
    pub size: u64,
    pub hits: u64,
    pub misses: u64,
}

pub fn parse_arcstats(text: &str) -> Arc {
    let mut a = Arc::default();
    for mut line in text.as_bytes().split(|&b| b == b'\n') {
        let Some(k) = next_field(&mut line) else { continue };
        let slot = match k {
            b"size" => &mut a.size,
            b"hits" => &mut a.hits,
            b"misses" => &mut a.misses,
            _ => continue,
        };
        let _ = next_field(&mut line); // type column
        if let Some(v) = next_field(&mut line).and_then(parse_u64_bytes) {
            *slot = v;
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
#[cfg(test)]
pub fn parse_load(text: &str) -> Option<[f64; 3]> {
    parse_load_threads(text).map(|(l, _)| l)
}

/// 1, 5 and 15-minute load averages plus total kernel scheduling entities
/// (threads) from `/proc/loadavg` field 4 (`running/total`).
pub fn parse_load_threads(text: &str) -> Option<([f64; 3], Option<u64>)> {
    let mut f = fields(text);
    let mut out = [0f64; 3];
    for o in out.iter_mut() {
        *o = f.next()?.parse().ok()?;
    }
    let threads = f.next().and_then(|s| s.split_once('/')).and_then(|(_, tot)| parse_u64(tot));
    Some((out, threads))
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
    for mut line in text.as_bytes().split(|&b| b == b'\n') {
        let Some(k) = next_field(&mut line) else { continue };
        let slot = match k {
            b"usage_usec" => &mut c.usage_us,
            b"user_usec" => &mut c.user_us,
            b"system_usec" => &mut c.system_us,
            _ => continue,
        };
        if let Some(v) = next_field(&mut line).and_then(parse_u64_bytes) {
            *slot = v;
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

/// The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path").
pub fn cgroup_v2_path(text: &str) -> Option<&str> {
    text.split('\n').find_map(|l| l.strip_suffix('\r').unwrap_or(l).strip_prefix("0::"))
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
    let hex = |s: String| u64::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok();
    let imp = hex(val("CPU implementer")?)?;
    let part = val("CPU part").and_then(hex);
    let arm = |p: u64| -> Option<&'static str> {
        Some(match p {
            0xd02 => "Cortex-A34",
            0xd03 => "Cortex-A53",
            0xd04 => "Cortex-A35",
            0xd05 => "Cortex-A55",
            0xd06 => "Cortex-A65",
            0xd07 => "Cortex-A57",
            0xd08 => "Cortex-A72",
            0xd09 => "Cortex-A73",
            0xd0a => "Cortex-A75",
            0xd0b => "Cortex-A76",
            0xd0c => "Neoverse-N1",
            0xd0d => "Cortex-A77",
            0xd0e => "Cortex-A76AE",
            0xd40 => "Neoverse-V1",
            0xd41 => "Cortex-A78",
            0xd42 => "Cortex-A78AE",
            0xd43 => "Cortex-A65AE",
            0xd44 => "Cortex-X1",
            0xd46 => "Cortex-A510",
            0xd47 => "Cortex-A710",
            0xd48 => "Cortex-X2",
            0xd49 => "Neoverse-N2",
            0xd4a => "Neoverse-E1",
            0xd4b => "Cortex-A78C",
            0xd4c => "Cortex-X1C",
            0xd4d => "Cortex-A715",
            0xd4e => "Cortex-X3",
            0xd4f => "Neoverse-V2",
            0xd80 => "Cortex-A520",
            0xd81 => "Cortex-A720",
            0xd82 => "Cortex-X4",
            0xd83 => "Neoverse-V3AE",
            0xd84 => "Neoverse-V3",
            0xd85 => "Cortex-X925",
            0xd87 => "Cortex-A725",
            0xd88 => "Cortex-A520AE",
            0xd89 => "Cortex-A720AE",
            0xd8e => "Neoverse-N3",
            _ => return None,
        })
    };
    let apple = |p: u64| -> &'static str {
        match p {
            0x022 | 0x023 => "Apple M1",
            0x024 | 0x025 => "Apple M1 Pro",
            0x028 | 0x029 => "Apple M1 Max",
            0x032 | 0x033 => "Apple M2",
            0x034 | 0x035 => "Apple M2 Pro",
            0x038 | 0x039 => "Apple M2 Max",
            _ => "Apple",
        }
    };
    let qcom = |p: u64| -> &'static str {
        match p {
            0x001 => "Qualcomm Oryon",
            0x002 => "Qualcomm Oryon-2",
            0x201 | 0x205 | 0x211 => "Qualcomm Kryo",
            0x800 => "Qualcomm Falkor",
            0x801 => "Qualcomm Kryo V2",
            _ => "Qualcomm",
        }
    };
    let ampere = |p: u64| -> &'static str {
        match p {
            0xac3 => "AmpereOne",
            0xac4 => "AmpereOne M",
            _ => "Ampere",
        }
    };
    let msft = |p: u64| -> &'static str {
        match p {
            0xd49 => "Azure Cobalt 100",
            _ => "Microsoft",
        }
    };
    let nvidia = |p: u64| -> &'static str {
        match p {
            0x000 | 0x003 => "NVIDIA Denver",
            0x004 => "NVIDIA Carmel",
            _ => "NVIDIA",
        }
    };
    let name = match imp {
        0x41 => part.and_then(arm).map(str::to_string),
        0x46 => Some(if part == Some(0x001) { "A64FX" } else { "Fujitsu" }.to_string()),
        0x48 => Some(if part == Some(0xd01) { "Kunpeng-920" } else { "HiSilicon" }.to_string()),
        0x4e => Some(part.map_or("NVIDIA", nvidia).to_string()),
        0x51 => Some(part.map_or("Qualcomm", qcom).to_string()),
        0x61 => Some(part.map_or("Apple", apple).to_string()),
        0x6d => Some(part.map_or("Microsoft", msft).to_string()),
        0xc0 => Some(part.map_or("Ampere", ampere).to_string()),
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

/// Qualcomm Snapdragon SoC name from NUL-separated `/proc/device-tree/compatible`.
pub fn qcom_soc_name(raw: &[u8]) -> Option<&'static str> {
    for tok in raw.split(|&b| b == 0).filter_map(|s| std::str::from_utf8(s).ok()) {
        match tok.trim() {
            "qcom,glymur" => return Some("Snapdragon X2 Elite"),
            "qcom,x1e80100" | "qcom,x1e001de" => return Some("Snapdragon X Elite"),
            "qcom,x1p42100" | "qcom,x1p64100" => return Some("Snapdragon X Plus"),
            "qcom,sc8280xp" => return Some("Snapdragon 8cx Gen 3"),
            "qcom,sc8180x" => return Some("Snapdragon 8cx"),
            "qcom,sc7280" => return Some("Snapdragon 7c+ Gen 3"),
            "qcom,sc7180" => return Some("Snapdragon 7c"),
            _ => {}
        }
    }
    None
}

/// Qualcomm Adreno GPU model name from NUL-separated `of_node/compatible`.
pub fn qcom_adreno_name(raw: &[u8]) -> &'static str {
    for tok in raw.split(|&b| b == 0).filter_map(|s| std::str::from_utf8(s).ok()) {
        match tok.trim() {
            "qcom,adreno-44070001" => return "Qualcomm Adreno X2-90",
            "qcom,adreno-43050a01" | "qcom,adreno-43050c01" => return "Qualcomm Adreno X1-85",
            "qcom,adreno-43050a00" => return "Qualcomm Adreno X1-45",
            _ => {}
        }
    }
    "Qualcomm Adreno"
}

/// Broadcom V3D `gpu_stats` (Raspberry Pi 4/5): parse per-queue runtimes into
/// a reusable `run` buffer and return the timestamp (nanoseconds).
pub fn parse_v3d_stats_into(text: &str, run: &mut Vec<u64>) -> Option<u64> {
    run.clear();
    let mut ts = None;
    for l in text.lines().skip(1) {
        let mut f = l.split_whitespace();
        let (_q, t, _jobs, r) = (f.next()?, f.next()?, f.next()?, f.next()?);
        ts = Some(parse_u64(t)?);
        run.push(parse_u64(r)?);
    }
    ts
}

/// Broadcom V3D `gpu_stats` (Raspberry Pi 4/5): "queue timestamp jobs
/// runtime" rows, nanoseconds. Returns (timestamp, runtime per queue).
#[cfg(test)]
pub fn parse_v3d_stats(text: &str) -> Option<(u64, Vec<u64>)> {
    let mut run = Vec::new();
    let ts = parse_v3d_stats_into(text, &mut run)?;
    Some((ts, run))
}

/// GPU busy % between two `gpu_stats` readings: the busiest queue's share
/// of the elapsed time (queues run concurrently, so they are not summed).
pub fn v3d_busy_slices(prev_ts: u64, prev_run: &[u64], cur_ts: u64, cur_run: &[u64]) -> Option<f64> {
    let dt = cur_ts.checked_sub(prev_ts).filter(|&d| d > 0)? as f64;
    let max = cur_run.iter().zip(prev_run).map(|(c, p)| c.saturating_sub(*p)).max()? as f64;
    Some((max / dt * 100.0).clamp(0.0, 100.0))
}

/// GPU busy % between two `gpu_stats` readings: the busiest queue's share
/// of the elapsed time (queues run concurrently, so they are not summed).
#[cfg(test)]
pub fn v3d_busy(prev: &(u64, Vec<u64>), cur: &(u64, Vec<u64>)) -> Option<f64> {
    v3d_busy_slices(prev.0, &prev.1, cur.0, &cur.1)
}

// ---------------------------------------------------------------- Linux RAPL / amd_energy

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaplDomain {
    Pkg,
    Core,
    Dram,
    Psys,
}

impl RaplDomain {
    pub fn from_tag(s: &str) -> Option<RaplDomain> {
        match s {
            "pkg" => Some(RaplDomain::Pkg),
            "core" => Some(RaplDomain::Core),
            "dram" => Some(RaplDomain::Dram),
            "psys" => Some(RaplDomain::Psys),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RaplDomains {
    pub pkg: bool,
    pub core: bool,
    pub dram: bool,
    pub psys: bool,
}

impl RaplDomains {
    pub fn from_slice(domains: &[RaplDomain]) -> RaplDomains {
        let mut out = RaplDomains::default();
        for &d in domains {
            match d {
                RaplDomain::Pkg => out.pkg = true,
                RaplDomain::Core => out.core = true,
                RaplDomain::Dram => out.dram = true,
                RaplDomain::Psys => out.psys = true,
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RaplWatts {
    pub pkg: Option<f64>,
    pub core: Option<f64>,
    pub dram: Option<f64>,
    pub psys: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RaplZonePath {
    pub domain: RaplDomain,
    pub energy_path: std::path::PathBuf,
    pub max_uj: u64,
}

/// Parse a powercap directory name: `intel-rapl:<N>` -> `(N, None)` and
/// `intel-rapl:<N>:<M>` -> `(N, Some(M))`. Rejects `intel-rapl` and
/// `intel-rapl-mmio:*` so MMIO mirrors are never double-counted.
pub fn parse_powercap_zone_name(dir_name: &str) -> Option<(u32, Option<u32>)> {
    let rest = dir_name.strip_prefix("intel-rapl:")?;
    if let Some((pkg, sub)) = rest.split_once(':') {
        if sub.contains(':') {
            return None;
        }
        Some((pkg.parse().ok()?, Some(sub.parse().ok()?)))
    } else {
        Some((rest.parse().ok()?, None))
    }
}

/// Classify a powercap zone's `name` file into a bedside RAPL domain.
pub fn classify_powercap_domain(is_child: bool, zone_name: &str) -> Option<RaplDomain> {
    let name = zone_name.trim();
    if is_child {
        match name {
            "core" => Some(RaplDomain::Core),
            "dram" => Some(RaplDomain::Dram),
            _ => None,
        }
    } else if name == "package" || name.starts_with("package-") {
        Some(RaplDomain::Pkg)
    } else if name == "psys" {
        Some(RaplDomain::Psys)
    } else {
        None
    }
}

/// Classify an `amd_energy` / `zenergy` hwmon label (`Esocket0`, `Ecore000`).
pub fn classify_amd_energy_label(label: &str) -> Option<RaplDomain> {
    let label = label.trim();
    if label.starts_with("Esocket") {
        Some(RaplDomain::Pkg)
    } else if label.starts_with("Ecore") {
        Some(RaplDomain::Core)
    } else {
        None
    }
}

pub(super) fn read_trimmed(path: &std::path::Path) -> Option<String> {
    let s = std::fs::read_to_string(path).ok()?;
    Some(s.trim().to_string())
}

/// Enumerate all `intel-rapl:<N>` and `intel-rapl:<N>:<M>` zones under
/// `powercap_root`, sorted deterministically by socket and subzone index.
pub fn discover_powercap_zones(powercap_root: &std::path::Path) -> Vec<RaplZonePath> {
    let Ok(rd) = std::fs::read_dir(powercap_root) else { return Vec::new() };
    let mut raw: Vec<((u32, Option<u32>), std::path::PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        let Some(key) = parse_powercap_zone_name(&name) else { continue };
        raw.push((key, entry.path()));
    }
    // Also inspect child directories under top-level zones in case a fixture
    // nests intel-rapl:N:M inside intel-rapl:N without flat class symlinks.
    let parents: Vec<(u32, std::path::PathBuf)> = raw.iter().filter(|((_, sub), _)| sub.is_none()).map(|((pkg, _), p)| (*pkg, p.clone())).collect();
    for (pkg, parent) in parents {
        let Ok(sub_rd) = std::fs::read_dir(&parent) else { continue };
        for entry in sub_rd.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            let Some((p, Some(m))) = parse_powercap_zone_name(&name) else { continue };
            if p == pkg && !raw.iter().any(|(k, _)| *k == (p, Some(m))) {
                raw.push(((p, Some(m)), entry.path()));
            }
        }
    }
    raw.sort_by_key(|((pkg, sub), _)| (*pkg, sub.is_some(), sub.unwrap_or(0)));
    let mut out = Vec::new();
    for ((_, sub), dir) in raw {
        if out.len() >= 64 {
            break;
        }
        let Some(zone_name) = read_trimmed(&dir.join("name")) else { continue };
        let Some(domain) = classify_powercap_domain(sub.is_some(), &zone_name) else { continue };
        let energy_path = dir.join("energy_uj");
        if !energy_path.exists() {
            continue;
        }
        let max_uj = read_trimmed(&dir.join("max_energy_range_uj")).and_then(|s| parse_u64(&s)).unwrap_or(0);
        out.push(RaplZonePath { domain, energy_path, max_uj });
    }
    out
}

/// Enumerate `amd_energy` / `zenergy` hwmon energy counters (`Esocket*`,
/// `Ecore*`) under `hwmon_root` (typically `/sys/class/hwmon`).
pub fn discover_amd_energy_zones(hwmon_root: &std::path::Path) -> Vec<RaplZonePath> {
    let Ok(rd) = std::fs::read_dir(hwmon_root) else { return Vec::new() };
    let mut dirs: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    dirs.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    let mut out = Vec::new();
    for hw in dirs {
        let base = hwmon_root.join(&hw);
        let Some(name) = read_trimmed(&base.join("name")) else { continue };
        if name != "amd_energy" && name != "zenergy" {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&base) else { continue };
        let mut indices: Vec<u32> = files
            .flatten()
            .filter_map(|e| {
                let s = e.file_name().into_string().ok()?;
                let mid = s.strip_prefix("energy")?.strip_suffix("_input")?;
                mid.parse::<u32>().ok()
            })
            .collect();
        indices.sort_unstable();
        for idx in indices {
            let Some(label) = read_trimmed(&base.join(format!("energy{idx}_label"))) else { continue };
            let Some(domain) = classify_amd_energy_label(&label) else { continue };
            let energy_path = base.join(format!("energy{idx}_input"));
            if energy_path.exists() {
                out.push(RaplZonePath { domain, energy_path, max_uj: 0 });
            }
        }
    }
    out
}

/// Parse a `bedside-read` RAPL v2 response line (`v2 pkg:123:456 dram:78:90 ...`)
/// into a reusable `out` buffer. Returns false if the line is not a valid v2 response.
pub fn parse_rapl_helper_v2_into(line: &str, out: &mut Vec<(RaplDomain, Option<u64>, u64)>) -> bool {
    out.clear();
    let Some(rest) = line.trim().strip_prefix("v2") else { return false };
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return false;
    }
    for tok in fields(rest) {
        if tok == "-" {
            continue;
        }
        let mut parts = tok.split(':');
        let Some(domain) = parts.next().and_then(RaplDomain::from_tag) else { return false };
        let (Some(val_s), Some(max_s)) = (parts.next(), parts.next()) else { return false };
        if parts.next().is_some() {
            return false;
        }
        let val = if val_s == "-" {
            None
        } else {
            let Some(v) = parse_u64(val_s) else { return false };
            Some(v)
        };
        let max = if max_s == "-" {
            0
        } else {
            let Some(m) = parse_u64(max_s) else { return false };
            m
        };
        out.push((domain, val, max));
    }
    true
}

/// Parse a `bedside-read` RAPL v2 response line: `v2 pkg:123:456 dram:78:90 ...`.
#[cfg(test)]
pub fn parse_rapl_helper_v2(line: &str) -> Option<Vec<(RaplDomain, Option<u64>, u64)>> {
    let mut out = Vec::new();
    parse_rapl_helper_v2_into(line, &mut out).then_some(out)
}

/// Compute per-domain watts from per-counter energy readings (microjoules),
/// wrapping each counter independently before summing sockets/cores in a domain.
/// A domain with any missing counter reading produces `None` rather than a partial total.
pub fn rapl_watts_from_deltas(domains: &[RaplDomain], prev: &[Option<u64>], cur: &[Option<u64>], max: &[u64], dt: f64) -> RaplWatts {
    if dt <= 0.05 {
        return RaplWatts::default();
    }
    let mut count = [0usize; 4];
    let mut failed = [false; 4];
    let mut sum_uj = [0.0f64; 4];
    for (i, &dom) in domains.iter().enumerate() {
        let slot = dom as usize;
        count[slot] += 1;
        if failed[slot] {
            continue;
        }
        match (prev.get(i).copied().flatten(), cur.get(i).copied().flatten()) {
            (Some(p), Some(c)) => {
                let m = max.get(i).copied().unwrap_or(0);
                sum_uj[slot] += wrap_delta(c, p, m) as f64;
            }
            _ => failed[slot] = true,
        }
    }
    let fin = |slot: usize| (count[slot] > 0 && !failed[slot]).then(|| sum_uj[slot] / 1e6 / dt);
    RaplWatts { pkg: fin(0), core: fin(1), dram: fin(2), psys: fin(3) }
}

// ---------------------------------------------------------------- Intel GPU (i915 / xe)

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntelDriver {
    I915,
    Xe,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntelGpuPaths {
    pub card: String,
    pub driver: IntelDriver,
    pub discrete: bool,
    pub busy: Option<std::path::PathBuf>,
    pub idle_ms: Option<std::path::PathBuf>,
    pub freq_mhz: Option<std::path::PathBuf>,
    pub vram_total: u64,
    pub vram_used: Option<std::path::PathBuf>,
    pub vram_avail: Option<std::path::PathBuf>,
    pub power_uw: Option<std::path::PathBuf>,
    pub energy_uj: Option<std::path::PathBuf>,
    pub power_limit_uw: Option<std::path::PathBuf>,
    pub temp: Option<std::path::PathBuf>,
}

pub(super) fn first_existing(paths: &[std::path::PathBuf]) -> Option<std::path::PathBuf> {
    paths.iter().find(|p| p.exists()).cloned()
}

pub(super) fn first_hwmon_dir(dev: &std::path::Path) -> Option<std::path::PathBuf> {
    let hdir = dev.join("hwmon");
    let mut dirs: Vec<String> = std::fs::read_dir(&hdir).ok()?.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    dirs.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    dirs.into_iter().next().map(|h| hdir.join(h))
}

/// Inspect one Intel DRM card directory (`/sys/class/drm/cardN`) with a known driver.
pub fn discover_intel_gpu_at(card_dir: &std::path::Path, card: &str, driver: IntelDriver) -> Option<IntelGpuPaths> {
    let dev = card_dir.join("device");
    if read_trimmed(&dev.join("vendor")).as_deref() != Some("0x8086") {
        return None;
    }
    let busy = first_existing(&[dev.join("gpu_busy_percent")]);
    let idle_ms = match driver {
        IntelDriver::Xe => first_existing(&[dev.join("tile0/gt0/gtidle/idle_residency_ms")]),
        IntelDriver::I915 => first_existing(&[card_dir.join("gt/gt0/rc6_residency_ms"), card_dir.join("power/rc6_residency_ms")]),
    };
    let freq_mhz = match driver {
        IntelDriver::Xe => first_existing(&[dev.join("tile0/gt0/freq0/act_freq"), dev.join("tile0/gt0/freq0/cur_freq")]),
        IntelDriver::I915 => first_existing(&[
            card_dir.join("gt/gt0/rps_act_freq_mhz"),
            card_dir.join("gt_act_freq_mhz"),
            card_dir.join("gt/gt0/rps_cur_freq_mhz"),
            card_dir.join("gt_cur_freq_mhz"),
        ]),
    };
    let vram_total = first_existing(&[
        dev.join("mem_info_vram_total"),
        dev.join("lmem_total_bytes"),
        card_dir.join("lmem_total_bytes"),
        dev.join("tile0/memory/physical_vram_size_bytes"),
    ])
    .and_then(|p| read_trimmed(&p))
    .and_then(|s| parse_u64(&s))
    .unwrap_or(0);
    let vram_used = first_existing(&[dev.join("mem_info_vram_used"), dev.join("lmem_used_bytes"), card_dir.join("lmem_used_bytes")]);
    let vram_avail =
        if vram_used.is_none() && vram_total > 0 { first_existing(&[dev.join("lmem_avail_bytes"), card_dir.join("lmem_avail_bytes")]) } else { None };
    let (mut power_uw, mut energy_uj, mut power_limit_uw, mut temp) = (None, None, None, None);
    if let Some(hw) = first_hwmon_dir(&dev) {
        power_uw = first_existing(&[hw.join("power1_average"), hw.join("power1_input")]);
        if power_uw.is_none() {
            energy_uj = first_existing(&[hw.join("energy1_input")]);
        }
        power_limit_uw = first_existing(&[hw.join("power1_cap"), hw.join("power1_max")]);
        temp = first_existing(&[hw.join("temp1_input")]);
    }
    let any = busy.is_some() || idle_ms.is_some() || freq_mhz.is_some() || vram_total > 0 || power_uw.is_some() || energy_uj.is_some() || temp.is_some();
    if !any {
        return None;
    }
    // i915_hwmon and xe_hwmon only register on discrete Intel GPUs (IS_DGFX).
    let discrete = vram_total > 0 || power_uw.is_some() || energy_uj.is_some() || temp.is_some();
    Some(IntelGpuPaths {
        card: card.to_string(),
        driver,
        discrete,
        busy,
        idle_ms,
        freq_mhz,
        vram_total,
        vram_used,
        vram_avail,
        power_uw,
        energy_uj,
        power_limit_uw,
        temp,
    })
}

/// Enumerate Intel GPUs (`0x8086`, driver `i915` or `xe`) under `drm_root`
/// (typically `/sys/class/drm`) from a pre-listed set of DRM entry names,
/// sorted numerically by card index.
pub fn discover_intel_gpus_in(drm_root: &std::path::Path, card_names: &[String]) -> Vec<IntelGpuPaths> {
    let mut cards: Vec<(u32, &str)> = card_names
        .iter()
        .filter_map(|name| {
            let idx = name.strip_prefix("card")?.parse::<u32>().ok()?;
            Some((idx, name.as_str()))
        })
        .collect();
    cards.sort_unstable();
    let mut out = Vec::new();
    for (_, card) in cards {
        if out.len() >= 4 {
            break;
        }
        let card_dir = drm_root.join(card);
        let drv = std::fs::read_link(card_dir.join("device/driver")).ok();
        let driver = match drv.as_ref().and_then(|p| p.file_name()).and_then(|s| s.to_str()) {
            Some("i915") => IntelDriver::I915,
            Some("xe") => IntelDriver::Xe,
            _ => continue,
        };
        if let Some(gpu) = discover_intel_gpu_at(&card_dir, card, driver) {
            out.push(gpu);
        }
    }
    out
}

/// Enumerate Intel GPUs (`0x8086`, driver `i915` or `xe`) under `drm_root`
/// (typically `/sys/class/drm`), sorted numerically by card index.
#[cfg_attr(not(test), allow(dead_code))]
pub fn discover_intel_gpus(drm_root: &std::path::Path) -> Vec<IntelGpuPaths> {
    let Ok(rd) = std::fs::read_dir(drm_root) else { return Vec::new() };
    let names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    discover_intel_gpus_in(drm_root, &names)
}

/// Active % from two cumulative GT idle residency readings (`rc6_residency_ms`
/// or `idle_residency_ms`). Returns `None` when both readings are 0 (RC6/C6
/// disabled) or on wrap/reset.
pub fn intel_active_pct(prev_idle_ms: u64, cur_idle_ms: u64, dt_s: f64) -> Option<f64> {
    if dt_s <= 0.05 || cur_idle_ms < prev_idle_ms || (prev_idle_ms == 0 && cur_idle_ms == 0) {
        return None;
    }
    let delta_ms = (cur_idle_ms - prev_idle_ms) as f64;
    let dt_ms = dt_s * 1000.0;
    Some(((1.0 - delta_ms / dt_ms) * 100.0).clamp(0.0, 100.0))
}

/// Watts from two cumulative Intel GPU hwmon `energy1_input` readings (microjoules).
pub fn intel_energy_watts(prev_uj: u64, cur_uj: u64, dt_s: f64) -> Option<f64> {
    if dt_s <= 0.05 || cur_uj < prev_uj {
        return None;
    }
    Some((cur_uj - prev_uj) as f64 / 1e6 / dt_s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_arcstats_wireless_mm_stat_load_btime_cpuinfo_and_core_label() {
        let arc = parse_arcstats("name type data\nhits 4 1200\nmisses 4 300\nsize 4 1048576\nother 4 99\n");
        assert_eq!((arc.size, arc.hits, arc.misses), (1_048_576, 1200, 300));

        let wl = "Inter-| sta-|   Quality        |   Discarded packets\n face | tus | link level noise |  nwid  crypt\n  wlan0: 0000   58.  -54.  -92.        0      0\n";
        assert_eq!(parse_wireless(wl), Some(("wlan0", -54.0, Some(-92.0))));
        // -256 noise sentinel is filtered out as None.
        let wl_no_noise = "h1\nh2\n  wlp1s0: 0000   70.  -61.  -256. 0\n";
        assert_eq!(parse_wireless(wl_no_noise), Some(("wlp1s0", -61.0, None)));

        assert_eq!(parse_mm_stat("409600 102400 131072 0 4096\n"), Some([409600, 102400, 131072]));
        assert_eq!(parse_mm_stat("only two"), None);

        assert_eq!(parse_load_threads("1.25 0.75 0.50 2/987 43210\n"), Some(([1.25, 0.75, 0.50], Some(987))));
        assert_eq!(parse_load_threads("0.10 0.20 0.30"), Some(([0.10, 0.20, 0.30], None)));
        assert_eq!(parse_btime("cpu 1 2 3\nbtime 1700000000\nprocesses 42\n"), Some(1_700_000_000));
        assert_eq!(parse_cpuinfo_mhz("processor\t: 0\ncpu MHz\t\t: 2400.0\ncpu MHz\t\t: 3600.0\n"), Some(3000.0));
        assert_eq!(parse_cpuinfo_mhz("processor\t: 0\n"), None);
        assert_eq!(core_label("Core 7\n"), Some(7));
        assert_eq!(core_label("Package id 0"), None);
    }

    #[test]
    fn parse_gpu_metrics_v2_and_intel_helpers() {
        let mut b = [0u8; 64];
        b[2] = 2; // format_revision 2
        b[40..42].copy_from_slice(&35u16.to_le_bytes()); // socket 35 W
        b[42..44].copy_from_slice(&18500u16.to_le_bytes()); // cpu 18.5 W
        b[44..46].copy_from_slice(&6200u16.to_le_bytes()); // soc 6.2 W
        b[46..48].copy_from_slice(&9100u16.to_le_bytes()); // gfx 9.1 W
        let sp = parse_gpu_metrics_v2(&b).expect("valid v2 table");
        assert_eq!(sp.socket, Some(35.0));
        assert!((sp.cpu - 18.5).abs() < 1e-6);
        assert!((sp.soc - 6.2).abs() < 1e-6);
        assert_eq!(sp.gfx, Some(9.1));

        // Corrupt 0xFFFF CPU power or wrong revision -> None.
        let mut bad = b;
        bad[42..44].copy_from_slice(&0xFFFFu16.to_le_bytes());
        assert!(parse_gpu_metrics_v2(&bad).is_none());
        let mut wrong_rev = b;
        wrong_rev[2] = 1;
        assert!(parse_gpu_metrics_v2(&wrong_rev).is_none());

        assert_eq!(intel_active_pct(1000, 1250, 1.0), Some(75.0));
        assert_eq!(intel_active_pct(0, 0, 1.0), None);
        assert_eq!(intel_active_pct(2000, 1000, 1.0), None);
        assert_eq!(intel_active_pct(1000, 1100, 0.01), None);

        assert_eq!(intel_energy_watts(1_000_000, 6_000_000, 2.0), Some(2.5));
        assert_eq!(intel_energy_watts(6_000_000, 1_000_000, 2.0), None);
        assert_eq!(intel_energy_watts(1_000_000, 2_000_000, 0.01), None);
    }

    #[cfg(unix)]
    #[test]
    fn discover_intel_gpus_in_finds_i915_igpu_and_xe_dgpu_sorted() {
        let root = crate::store::TmpDir::new("hw-intel-drm");
        // card2 (i915 iGPU): RC6 idle + freq
        let c2 = root.0.join("card2");
        std::fs::create_dir_all(c2.join("gt/gt0")).unwrap();
        std::fs::create_dir_all(c2.join("device")).unwrap();
        std::fs::write(c2.join("device/vendor"), "0x8086\n").unwrap();
        std::os::unix::fs::symlink("/sys/bus/pci/drivers/i915", c2.join("device/driver")).unwrap();
        std::fs::write(c2.join("gt/gt0/rc6_residency_ms"), "12345\n").unwrap();
        std::fs::write(c2.join("gt/gt0/rps_act_freq_mhz"), "950\n").unwrap();

        // card1 (xe dGPU): VRAM + hwmon temp & power
        let c1 = root.0.join("card1");
        std::fs::create_dir_all(c1.join("device/tile0/gt0/freq0")).unwrap();
        std::fs::create_dir_all(c1.join("device/hwmon/hwmon3")).unwrap();
        std::fs::write(c1.join("device/vendor"), "0x8086\n").unwrap();
        std::os::unix::fs::symlink("/sys/bus/pci/drivers/xe", c1.join("device/driver")).unwrap();
        std::fs::write(c1.join("device/tile0/gt0/freq0/act_freq"), "2100\n").unwrap();
        std::fs::write(c1.join("device/mem_info_vram_total"), "8589934592\n").unwrap();
        std::fs::write(c1.join("device/mem_info_vram_used"), "1073741824\n").unwrap();
        std::fs::write(c1.join("device/hwmon/hwmon3/temp1_input"), "54000\n").unwrap();
        std::fs::write(c1.join("device/hwmon/hwmon3/energy1_input"), "50000000\n").unwrap();

        let gpus = discover_intel_gpus(&root.0);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].card, "card1");
        assert_eq!(gpus[0].driver, IntelDriver::Xe);
        assert!(gpus[0].discrete);
        assert_eq!(gpus[0].vram_total, 8_589_934_592);
        assert!(gpus[0].energy_uj.is_some() && gpus[0].temp.is_some());

        assert_eq!(gpus[1].card, "card2");
        assert_eq!(gpus[1].driver, IntelDriver::I915);
        assert!(!gpus[1].discrete);
        assert!(gpus[1].idle_ms.is_some() && gpus[1].freq_mhz.is_some());
    }
}
