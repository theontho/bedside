use super::*;

/// Active P-state frequencies (MHz, lowest to highest) decoded from the Apple
/// Silicon `pmgr` device's `voltage-states*` IORegistry tables. Empty on Intel
/// Macs or when `pmgr` is absent.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct DvfsTables {
    pub(super) ecpu: Vec<f64>,
    pub(super) pcpu: Vec<f64>,
    pub(super) gpu: Vec<f64>,
}

/// Decode a `pmgr` `voltage-states*` byte blob (8-byte little-endian pairs of
/// `(freq, voltage_mv)`) into active frequencies in MHz (skipping 0 Hz OFF
/// entries). M1–M3 store Hz (>= 20_000_000); M4+ store kHz (>= 20_000) so
/// clocks above 4.29 GHz fit in u32.
pub(super) fn decode_voltage_states(raw: &[u8]) -> Vec<f64> {
    let freqs: Vec<u32> = raw.as_chunks::<8>().0.iter().map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).filter(|&f| f > 0).collect();
    let Some(&max_raw) = freqs.iter().max() else { return Vec::new() };
    let div = if max_raw >= 20_000_000 {
        1e6
    } else if max_raw >= 20_000 {
        1e3
    } else {
        return Vec::new();
    };
    freqs.into_iter().map(|f| f as f64 / div).collect()
}

/// Read `voltage-states*` DVFS tables from one `pmgr` / `pmgr-child` IORegistry node.
pub(super) fn read_dvfs_from(service_name: &std::ffi::CStr) -> DvfsTables {
    // SAFETY: NUL-terminated service name; matching dictionary is consumed by the call.
    let node = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceNameMatching(service_name.as_ptr())) };
    if node == 0 {
        return DvfsTables::default();
    }
    let read = |prop: &str| {
        let key = d::cfstr(prop);
        d::io_property(node, &key).and_then(|p| d::data_bytes(p.ptr())).map(|b| decode_voltage_states(&b)).unwrap_or_default()
    };
    let ecpu = read("voltage-states1-sram");
    let pcpu = read("voltage-states5-sram");
    let mut gpu = read("voltage-states9");
    if gpu.is_empty() {
        gpu = read("voltage-states9-sram");
    }
    d::IOObjectRelease(node);
    DvfsTables { ecpu, pcpu, gpu }
}

/// Read GPU `perf-states` / `perf-states-sram` from the `sgx` device node as a
/// fallback when neither `pmgr` nor `pmgr-child` carries `voltage-states9*`.
pub(super) fn read_sgx_gpu_dvfs() -> Vec<f64> {
    // SAFETY: literal service name; matching dictionary is consumed by the call.
    let sgx = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceNameMatching(c"sgx".as_ptr())) };
    if sgx == 0 {
        return Vec::new();
    }
    let read = |prop: &str| {
        let key = d::cfstr(prop);
        d::io_property(sgx, &key).and_then(|p| d::data_bytes(p.ptr())).map(|b| decode_voltage_states(&b)).unwrap_or_default()
    };
    let mut gpu = read("perf-states");
    if gpu.is_empty() {
        gpu = read("perf-states-sram");
    }
    d::IOObjectRelease(sgx);
    gpu
}

/// Read Apple Silicon ECPU, PCPU and GPU DVFS frequency tables once from
/// `pmgr` (M1–M5) or `pmgr-child` (M6 `pmgr2,arch`), falling back to `sgx`
/// for GPU states (no privileges required; empty on Intel Macs).
pub(super) fn read_dvfs_tables() -> DvfsTables {
    let mut tables = read_dvfs_from(c"pmgr");
    if tables.ecpu.is_empty() || tables.pcpu.is_empty() || tables.gpu.is_empty() {
        let child = read_dvfs_from(c"pmgr-child");
        if tables.ecpu.is_empty() {
            tables.ecpu = child.ecpu;
        }
        if tables.pcpu.is_empty() {
            tables.pcpu = child.pcpu;
        }
        if tables.gpu.is_empty() {
            tables.gpu = child.gpu;
        }
    }
    if tables.gpu.is_empty() {
        tables.gpu = read_sgx_gpu_dvfs();
    }
    tables
}

/// Resolve `(efficiency_cores, super_cores)` from `hw.perflevel*` metadata.
/// On 2-tier Apple Silicon (M1–M5: Performance, Efficiency) returns `(n_e, 0)`;
/// on 3-tier Apple Silicon (M6: Super, Performance, Efficiency) returns
/// `(n_e, n_s)` where logical CPUs are ordered E (`0..n_e`), S (`n_e..n_e+n_s`),
/// P (`n_e+n_s..ncores`).
pub(super) fn parse_perf_tiers(ncores: usize, levels: &[(Option<&str>, usize)]) -> (usize, usize) {
    if levels.len() <= 1 || ncores == 0 {
        return (0, 0);
    }
    let e_raw = levels.iter().find(|(name, _)| name.is_some_and(|n| n.eq_ignore_ascii_case("efficiency"))).or_else(|| levels.last()).map_or(0, |&(_, c)| c);
    let n_e = e_raw.min(ncores);
    if n_e == 0 || n_e >= ncores {
        return (0, 0);
    }
    let s_raw =
        if levels.len() >= 3 { levels.iter().find(|(name, _)| name.is_some_and(|n| n.eq_ignore_ascii_case("super"))).map_or(0, |&(_, c)| c) } else { 0 };
    let n_s = s_raw.min(ncores.saturating_sub(n_e));
    (n_e, n_s)
}

/// Query macOS `hw.nperflevels` and `hw.perflevelN.{name,logicalcpu}` sysctls.
pub(super) fn detect_perf_tiers(ncores: usize) -> (usize, usize) {
    let nlevels = d::sysctl_int::<u32>(c"hw.nperflevels").unwrap_or(1).min(8) as usize;
    if nlevels <= 1 {
        return (0, 0);
    }
    let mut owned = Vec::with_capacity(nlevels);
    for i in 0..nlevels {
        let name_key = std::ffi::CString::new(format!("hw.perflevel{i}.name")).expect("no NUL");
        let cpu_key = std::ffi::CString::new(format!("hw.perflevel{i}.logicalcpu")).expect("no NUL");
        let name = d::sysctl_str(&name_key);
        let count = d::sysctl_int::<u32>(&cpu_key).unwrap_or(0) as usize;
        owned.push((name, count));
    }
    let refs: Vec<(Option<&str>, usize)> = owned.iter().map(|(n, c)| (n.as_deref(), *c)).collect();
    parse_perf_tiers(ncores, &refs)
}

pub(super) struct Ior {
    pub(super) r: d::IOReport,
    /// IOReportSubscriptionRef; kept for the process lifetime (never released, as in bedside).
    pub(super) sub: *const c_void,
    pub(super) chans: Cf,
    /// Subscribed-channel dictionary returned by `IOReportCreateSubscription`,
    /// retained alongside `sub` and released on Drop.
    pub(super) _subbed: Option<Cf>,
    pub(super) prev: Option<Cf>,
    pub(super) prev_ns: u64,
    /// Reusable buffer of delta channel pointers (avoids a Vec allocation per sample).
    pub(super) items: Vec<CFTypeRef>,
    /// What each channel of a delta sample is, by position, so the strings
    /// are read once per subscription rather than every sample.
    pub(super) slots: Vec<ChanSlot>,
    pub(super) dvfs: DvfsTables,
    /// True when unprivileged `Energy Model` is missing CPU or ANE energy
    /// (M6+), so `macos-helper` `R` (powermetrics) should be polled when active.
    pub(super) need_helper_power: bool,
    pub(super) has_cpu_e_dvfs: bool,
    pub(super) has_cpu_p_dvfs: bool,
    pub(super) has_cpu_s_dvfs: bool,
    pub(super) has_ane_dev: bool,
    pub(super) has_media_enc: bool,
    pub(super) has_media_dec: bool,
    pub(super) has_mem_bw: bool,
}

/// Separate 30 s `IOReport` subscription for `Interrupt Statistics (by index)`
/// so its ~1,000 channels never run on the 4 s power sampling path.
pub(super) struct IorIntr {
    pub(super) r: d::IOReport,
    pub(super) sub: *const c_void,
    pub(super) chans: Cf,
    pub(super) _subbed: Option<Cf>,
    pub(super) prev: Option<Cf>,
    pub(super) prev_ns: u64,
    pub(super) items: Vec<CFTypeRef>,
    pub(super) id: u32,
}

/// What `sample_power` does with an IOReport channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChanKind {
    Skip,
    Cpu,
    Gpu,
    /// per-GPU energy (GPU0 ...), used when there is no "GPU Energy"
    GpuN,
    Ane,
    Dram,
    /// GPU performance-state residency
    GpuPh,
    /// Efficiency cluster CPU performance-state residency
    CpuDvfsE,
    /// Performance/Super cluster CPU performance-state residency
    CpuDvfsP,
    /// M6+ 3-tier Super per-core DVFS residency (`PACC0_PCPU*`)
    CpuDvfsS,
    /// M6+ 3-tier Performance per-core DVFS residency (`PACC0_MCPU*`)
    CpuDvfsM,
    /// M6+ `PMP` / `Energy` CPU cluster watt-bin histogram (`EACC*`, `PACC*`),
    /// used only when `Energy Model` does not expose `CPU Energy`
    PmpCpu,
    /// M6+ `PMP` / `Energy` GPU watt-bin histogram (`AGX`, `AGX SRAM`),
    /// used only when `Energy Model` does not expose `GPU Energy` / `GPU0`
    PmpGpu,
    /// `SoC Stats` / `Device States` Neural Engine (`ANE_SYS`, `ANE0_SYS`, `ANE1_SYS`)
    AneDev,
    /// `SoC Stats` / `Device States` video encoder (`VENC_SYS`, `AVE_SYS`)
    MediaEnc,
    /// `SoC Stats` / `Device States` video decoder (`AVD_SYS`)
    MediaDec,
    /// M1-family fallback: `PMP` / `*AVE*Flo*` video encoder (`AVE0`, ...)
    PmpMediaEnc,
    /// M1-family fallback: `PMP` / `*AVD*Flo*` video decoder (`AVD0`, ...)
    PmpMediaDec,
    /// `PMP` / `DCS BW` unified memory bandwidth (`AMCC RD+WR` on M6+, `RD+WR` on M1–M5, GB/s histogram)
    PmpMemBw,
    /// `AMC Stats` / `Perf Counters` exact DRAM bandwidth counter (`DCS`, bytes)
    AmcMemBw,
}

/// Approximate `PMP` / `Energy` histogram sampling rate (Hz) while a power
/// domain is awake on Apple M6 (`pmgr2,arch`, ~227 us per tick).
pub(super) const PMP_ENERGY_HZ: f64 = 4400.0;

/// Strip an optional `DIE_<N>_` prefix from multi-die Apple Silicon channel names.
pub(super) fn strip_die_prefix(name: &str) -> Option<&str> {
    if let Some(after) = name.strip_prefix("DIE_") {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || after.as_bytes().get(digits) != Some(&b'_') {
            return None;
        }
        Some(&after[digits + 1..])
    } else {
        Some(name)
    }
}

/// Match Apple Silicon CPU complex DVFS channel names (`ECPU`, `ECPU0`, `PCPU`,
/// `PCPU1`, `DIE_0_PCPU1`, and M6 `EACC`, `PACC0`, `DIE_0_PACC0`) while
/// skipping fabric (`ECPM`/`PCPM`/`EACC_CPM`/`PACC0_CPM_IDLE`) and per-core
/// (`ECPU000`/`EACC_ECPU0`/`PACC0_PCPU0`/`PACC0_MCPU2`) channels.
pub(super) fn classify_cpu_dvfs(name: &str) -> Option<ChanKind> {
    let rest = strip_die_prefix(name)?;
    let (kind, tail) = if let Some(t) = rest.strip_prefix("ECPU").or_else(|| rest.strip_prefix("EACC")) {
        (ChanKind::CpuDvfsE, t)
    } else {
        (ChanKind::CpuDvfsP, rest.strip_prefix("PCPU").or_else(|| rest.strip_prefix("PACC"))?)
    };
    (tail.len() <= 2 && tail.bytes().all(|b| b.is_ascii_digit())).then_some(kind)
}

/// Match M6+ 3-tier per-core DVFS channels under `CPU Stats` /
/// `CPU Core Performance States` to separate Super (`PACC0_PCPU*`) and
/// Performance (`PACC0_MCPU*`) clocks within the shared `PACC*` complex.
pub(super) fn classify_cpu_core_dvfs(name: &str) -> Option<ChanKind> {
    let rest = strip_die_prefix(name)?;
    let after = rest.strip_prefix("PACC")?;
    let tail = after.trim_start_matches(|c: char| c.is_ascii_digit()).strip_prefix('_')?;
    let (kind, num) = if let Some(n) = tail.strip_prefix("PCPU") { (ChanKind::CpuDvfsS, n) } else { (ChanKind::CpuDvfsM, tail.strip_prefix("MCPU")?) };
    (!num.is_empty() && num.len() <= 2 && num.bytes().all(|b| b.is_ascii_digit())).then_some(kind)
}

/// Match `SoC Stats` / `Device States` channels for Apple Neural Engine
/// (`ANE_SYS`, `ANE0_SYS`, `ANE1_SYS`), hardware video encoder (`VENC_SYS`,
/// `AVE_SYS`), and hardware video decoder (`AVD_SYS`).
pub(super) fn classify_soc_device(name: &str) -> Option<ChanKind> {
    let rest = strip_die_prefix(name)?;
    let base = rest.strip_suffix("_SYS")?;
    let match_num = |prefix: &str| base.strip_prefix(prefix).is_some_and(|t| t.len() <= 2 && t.bytes().all(|b| b.is_ascii_digit()));
    if match_num("ANE") {
        Some(ChanKind::AneDev)
    } else if match_num("VENC") || match_num("AVE") {
        Some(ChanKind::MediaEnc)
    } else if match_num("AVD") {
        Some(ChanKind::MediaDec)
    } else {
        None
    }
}

/// Match M1-family `PMP` video encoder/decoder frequency-floor residency
/// channels (`AVEMSR0_AVE Flo` / `AVE0`, `SOC0_AVD Floor` / `AVD0`) when
/// `SoC Stats` / `Device States` does not expose `VENC_SYS` / `AVD_SYS`.
pub(super) fn classify_pmp_media(sub_group: &str, name: &str) -> Option<ChanKind> {
    if !sub_group.contains("Flo") {
        return None;
    }
    let rest = strip_die_prefix(name)?;
    let match_num = |prefix: &str| rest.strip_prefix(prefix).is_some_and(|t| t.len() <= 2 && t.bytes().all(|b| b.is_ascii_digit()));
    if sub_group.contains("_AVE") && match_num("AVE") {
        Some(ChanKind::PmpMediaEnc)
    } else if sub_group.contains("_AVD") && match_num("AVD") {
        Some(ChanKind::PmpMediaDec)
    } else {
        None
    }
}

/// Match `PMP` / `DCS BW` total unified-memory bandwidth channel (`AMCC RD+WR`
/// on M6+ or `RD+WR` on M1–M5).
pub(super) fn classify_pmp_bw(name: &str) -> Option<ChanKind> {
    let rest = strip_die_prefix(name)?;
    (rest == "AMCC RD+WR" || rest == "RD+WR").then_some(ChanKind::PmpMemBw)
}

/// Match `AMC Stats` / `Perf Counters` exact total DRAM byte counter (`DCS`).
pub(super) fn classify_amc_bw(name: &str) -> Option<ChanKind> {
    let rest = strip_die_prefix(name)?;
    (rest == "DCS").then_some(ChanKind::AmcMemBw)
}

/// Match `PMP` / `Energy` watt-histogram channels (`EACC0`, `EACC0 SRAM`,
/// `PACC0`, `PACC0 SRAM`, `AGX`, `AGX SRAM`, optional `DIE_<N>_` prefix).
pub(super) fn classify_pmp_energy(name: &str) -> Option<ChanKind> {
    let rest = strip_die_prefix(name)?;
    let base = rest.strip_suffix(" SRAM").unwrap_or(rest);
    if let Some(t) = base.strip_prefix("EACC").or_else(|| base.strip_prefix("PACC")) {
        return (t.len() <= 2 && t.bytes().all(|b| b.is_ascii_digit())).then_some(ChanKind::PmpCpu);
    }
    if let Some(t) = base.strip_prefix("AGX") {
        return (t.len() <= 2 && t.bytes().all(|b| b.is_ascii_digit())).then_some(ChanKind::PmpGpu);
    }
    None
}

/// Parse one `PMP` / `Energy` state bucket label (e.g. `" 0.250W"`, `"  12W"`)
/// into its upper-bound wattage.
pub(super) fn parse_pmp_bucket_watts(label: &str) -> Option<f64> {
    let s = label.trim().strip_suffix('W')?.trim();
    let v = s.parse::<f64>().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

/// Parse one `PMP` / `DCS BW` state bucket label (e.g. `"   4GB/s"`, `" 100GB/s"`)
/// into its upper-bound bandwidth in GB/s.
pub(super) fn parse_pmp_bucket_gbs(label: &str) -> Option<f64> {
    let s = label.trim().strip_suffix("GB/s")?.trim();
    let v = s.parse::<f64>().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

/// Convert a channel's `PMP` / `Energy` bucket upper-bound labels into bin
/// midpoints `(upper - 0.5 * step).max(0.0)` so idle bucket `[0]` (`<= step`)
/// does not double-count.
pub(super) fn pmp_bucket_midpoints(upper: &[Option<f64>]) -> Vec<Option<f64>> {
    let mut vals = upper.iter().flatten().copied();
    let step = match (vals.next(), vals.next()) {
        (Some(a), Some(b)) if b > a => b - a,
        (Some(a), _) => a,
        _ => 0.0,
    };
    upper.iter().map(|u| u.map(|v| (v - 0.5 * step).max(0.0))).collect()
}

/// Time-averaged watts for one `PMP` / `Energy` channel over `dt` seconds.
/// PMP increments the histogram at ~`PMP_ENERGY_HZ` while the domain is awake
/// and records zero ticks while power-gated.
pub(super) fn pmp_channel_watts(weighted_w: f64, samples: f64, dt: f64) -> f64 {
    if samples <= 0.0 || dt <= 0.0 {
        return 0.0;
    }
    weighted_w / (PMP_ENERGY_HZ * dt).max(samples)
}

pub(super) fn classify_channel(group: &str, sub_group: &str, name: &str) -> ChanKind {
    if group == "Energy Model" {
        // skip the per-state "DTL" breakdowns
        if name.contains("DTL") {
            ChanKind::Skip
        } else if name == "CPU Energy" {
            ChanKind::Cpu
        } else if name == "GPU Energy" {
            ChanKind::Gpu
        } else if name.starts_with("GPU") && !name.starts_with("GPU SRAM") {
            ChanKind::GpuN
        } else if name.starts_with("ANE") {
            ChanKind::Ane
        } else if name.starts_with("DRAM") {
            ChanKind::Dram
        } else {
            ChanKind::Skip
        }
    } else if group == "GPU Stats" && name == "GPUPH" {
        ChanKind::GpuPh
    } else if group == "CPU Stats" {
        if sub_group == "CPU Core Performance States" {
            classify_cpu_core_dvfs(name).unwrap_or(ChanKind::Skip)
        } else {
            classify_cpu_dvfs(name).unwrap_or(ChanKind::Skip)
        }
    } else if group == "PMP" && sub_group == "Energy" {
        classify_pmp_energy(name).unwrap_or(ChanKind::Skip)
    } else if group == "PMP" && sub_group == "DCS BW" {
        classify_pmp_bw(name).unwrap_or(ChanKind::Skip)
    } else if group == "PMP" {
        classify_pmp_media(sub_group, name).unwrap_or(ChanKind::Skip)
    } else if group == "AMC Stats" && sub_group == "Perf Counters" {
        classify_amc_bw(name).unwrap_or(ChanKind::Skip)
    } else if group == "SoC Stats" && sub_group == "Device States" {
        classify_soc_device(name).unwrap_or(ChanKind::Skip)
    } else {
        ChanKind::Skip
    }
}

/// DVFS performance states that count as active/busy.
pub(super) fn dvfs_state_active(st: &str) -> bool {
    st != "OFF" && st != "IDLE" && st != "DOWN"
}

/// `SoC Stats` / `Device States` and `PMP` media floor states that count as
/// active/busy (`RUNMAX`, `ON`, `ACT`, `F1`, `F2`, `FNOM`, `FMAX`, ...;
/// excludes `PWROFF`, `CLKOFF`, `OFF`, `IDLE`, `DOWN`, `INACT`, `SLEEP`,
/// `FMIN`, `VMIN`).
pub(super) fn soc_dev_state_active(st: &str) -> bool {
    !matches!(st, "PWROFF" | "CLKOFF" | "OFF" | "IDLE" | "DOWN" | "INACT" | "SLEEP" | "FMIN" | "VMIN")
}

/// One cached state entry of an IOReport state channel (`GPUPH`, CPU DVFS, or
/// `PMP` / `Energy` watt-bin histogram).
pub(super) struct ChanState {
    pub(super) name: Option<Cf>,
    pub(super) active: bool,
    pub(super) active_idx: Option<usize>,
    pub(super) pmp_mid_w: Option<f64>,
}

/// A channel's classification, keyed by the (retained, so the addresses stay
/// theirs) group, subgroup, name and unit strings it was made from. IOReport
/// hands out the same string objects every sample, so a pointer compare
/// confirms the slot; anything else is classified again from the strings.
pub(super) struct ChanSlot {
    pub(super) keys: [Option<Cf>; 4],
    pub(super) kind: ChanKind,
    /// energy unit divisor (to joules)
    pub(super) div: f64,
    pub(super) states: Vec<ChanState>,
}

pub(super) fn same(k: &Option<Cf>, p: CFTypeRef) -> bool {
    k.as_ref().map_or(std::ptr::null(), Cf::ptr) == p
}

/// Joules per channel kind, GPU busy/all residency, DVFS weighted frequency
/// sums, and optional `PMP` / `Energy` fallback watts from one delta sample.
#[derive(Debug, Default, PartialEq)]
pub(super) struct PowerDelta {
    pub(super) cpu_j: f64,
    pub(super) gpu_j: f64,
    pub(super) ane_j: f64,
    pub(super) dram_j: f64,
    pub(super) gpu0_j: f64,
    pub(super) have_cpu_energy: bool,
    pub(super) have_gpu_energy: bool,
    pub(super) have_gpu0_energy: bool,
    pub(super) have_ane_energy: bool,
    pub(super) have_dram_energy: bool,
    pub(super) have_pmp_cpu: bool,
    pub(super) have_pmp_gpu: bool,
    pub(super) pmp_cpu_w: f64,
    pub(super) pmp_gpu_w: f64,
    pub(super) gpu_busy: f64,
    pub(super) gpu_all: f64,
    pub(super) gpu_freq_res: f64,
    pub(super) gpu_freq_weighted: f64,
    pub(super) cpu_freq_res: f64,
    pub(super) cpu_freq_weighted: f64,
    pub(super) cpu_e_res: f64,
    pub(super) cpu_e_all: f64,
    pub(super) cpu_e_weighted: f64,
    pub(super) cpu_p_res: f64,
    pub(super) cpu_p_all: f64,
    pub(super) cpu_p_weighted: f64,
    pub(super) cpu_s_res: f64,
    pub(super) cpu_s_all: f64,
    pub(super) cpu_s_weighted: f64,
    pub(super) cpu_m_res: f64,
    pub(super) cpu_m_all: f64,
    pub(super) cpu_m_weighted: f64,
    pub(super) ane_busy: f64,
    pub(super) ane_all: f64,
    pub(super) media_enc_busy: f64,
    pub(super) media_enc_all: f64,
    pub(super) media_dec_busy: f64,
    pub(super) media_dec_all: f64,
    pub(super) have_mem_bw: bool,
    pub(super) mem_bw_gbs: f64,
    pub(super) have_amc_mem_bw: bool,
    pub(super) amc_mem_bw_bytes: f64,
}

/// Residency-weighted mean frequency in MHz from active DVFS states. When
/// `zero_when_idle` is set and total residency was observed with zero active
/// residency (e.g. GPU 100% `OFF`), returns `Some(0.0)`.
pub(super) fn weighted_mhz(weighted_sum: f64, active_res: f64, total_res: f64, zero_when_idle: bool) -> Option<f64> {
    if active_res > 0.0 {
        Some(weighted_sum / active_res)
    } else if zero_when_idle && total_res > 0.0 {
        Some(0.0)
    } else {
        None
    }
}

/// Sum a delta sample's channels (`items`), classifying each channel once
/// and reusing that through `slots`.
pub(super) fn power_delta(r: &d::IOReport, items: &[CFTypeRef], slots: &mut Vec<ChanSlot>, dvfs: &DvfsTables, dt: f64) -> PowerDelta {
    let mut out = PowerDelta::default();
    slots.truncate(items.len());
    let (mut buf, mut buf2, mut buf3) = ([0u8; 256], [0u8; 256], [0u8; 256]);
    for (i, &it) in items.iter().enumerate() {
        // SAFETY: it is a channel dictionary from the delta sample; Get rule.
        let keys = unsafe { [(r.channel_get_group)(it), (r.channel_get_sub_group)(it), (r.channel_get_channel_name)(it), (r.channel_get_unit_label)(it)] };
        if slots.get(i).is_none_or(|sl| !sl.keys.iter().zip(keys).all(|(k, p)| same(k, p))) {
            let kind = classify_channel(d::to_str(keys[0], &mut buf), d::to_str(keys[1], &mut buf2), d::to_str(keys[2], &mut buf3));
            let div = energy_div(d::to_str(keys[3], &mut buf));
            let sl = ChanSlot { keys: keys.map(Cf::retain), kind, div, states: Vec::new() };
            if i < slots.len() {
                slots[i] = sl;
            } else {
                slots.push(sl);
            }
        }
        let sl = &mut slots[i];
        let div = sl.div;
        let j = || {
            // SAFETY: an Energy Model channel is a simple (integer) channel.
            unsafe { (r.simple_get_integer_value)(it, 0) as f64 / div }
        };
        match sl.kind {
            ChanKind::Skip => {}
            ChanKind::Cpu => {
                out.cpu_j += j();
                out.have_cpu_energy = true;
            }
            ChanKind::Gpu => {
                out.gpu_j += j();
                out.have_gpu_energy = true;
            }
            ChanKind::GpuN => {
                out.gpu0_j += j();
                out.have_gpu0_energy = true;
            }
            ChanKind::Ane => {
                out.ane_j += j();
                out.have_ane_energy = true;
            }
            ChanKind::Dram => {
                out.dram_j += j();
                out.have_dram_energy = true;
            }
            ChanKind::AmcMemBw => {
                // SAFETY: `AMC Stats` / `Perf Counters` `DCS` is a simple integer byte counter.
                let v = unsafe { (r.simple_get_integer_value)(it, 0) };
                out.amc_mem_bw_bytes += v.max(0) as f64;
                out.have_amc_mem_bw = true;
            }
            ChanKind::GpuPh
            | ChanKind::CpuDvfsE
            | ChanKind::CpuDvfsP
            | ChanKind::CpuDvfsS
            | ChanKind::CpuDvfsM
            | ChanKind::PmpCpu
            | ChanKind::PmpGpu
            | ChanKind::PmpMemBw
            | ChanKind::AneDev
            | ChanKind::MediaEnc
            | ChanKind::MediaDec
            | ChanKind::PmpMediaEnc
            | ChanKind::PmpMediaDec => {
                // SAFETY: GPUPH, CPU DVFS, SoC Device States and PMP channels are state channels; indices stay below their count.
                let n = unsafe { (r.state_get_count)(it) }.max(0) as usize;
                let mut stale = sl.states.len() != n;
                if !stale {
                    for (k, entry) in sl.states.iter().enumerate() {
                        // SAFETY: as above.
                        let st = unsafe { (r.state_get_name_for_index)(it, k as i32) };
                        if !same(&entry.name, st) {
                            stale = true;
                            break;
                        }
                    }
                }
                let is_pmp_energy = matches!(sl.kind, ChanKind::PmpCpu | ChanKind::PmpGpu);
                let is_pmp_bw = sl.kind == ChanKind::PmpMemBw;
                let is_soc_dev = matches!(sl.kind, ChanKind::AneDev | ChanKind::MediaEnc | ChanKind::MediaDec | ChanKind::PmpMediaEnc | ChanKind::PmpMediaDec);
                if stale {
                    sl.states.clear();
                    if is_pmp_energy || is_pmp_bw {
                        let mut uppers = Vec::with_capacity(n);
                        let mut refs = Vec::with_capacity(n);
                        for k in 0..n {
                            // SAFETY: as above.
                            let st = unsafe { (r.state_get_name_for_index)(it, k as i32) };
                            let s = d::to_str(st, &mut buf);
                            uppers.push(if is_pmp_bw { parse_pmp_bucket_gbs(s) } else { parse_pmp_bucket_watts(s) });
                            refs.push(Cf::retain(st));
                        }
                        let mids = pmp_bucket_midpoints(&uppers);
                        for (name, pmp_mid_w) in refs.into_iter().zip(mids) {
                            sl.states.push(ChanState { name, active: true, active_idx: None, pmp_mid_w });
                        }
                    } else if is_soc_dev {
                        for k in 0..n {
                            // SAFETY: as above.
                            let st = unsafe { (r.state_get_name_for_index)(it, k as i32) };
                            let active = soc_dev_state_active(d::to_str(st, &mut buf));
                            sl.states.push(ChanState { name: Cf::retain(st), active, active_idx: None, pmp_mid_w: None });
                        }
                    } else {
                        let mut active_idx = 0usize;
                        for k in 0..n {
                            // SAFETY: as above.
                            let st = unsafe { (r.state_get_name_for_index)(it, k as i32) };
                            let active = dvfs_state_active(d::to_str(st, &mut buf));
                            let idx = if active {
                                let cur = active_idx;
                                active_idx += 1;
                                Some(cur)
                            } else {
                                None
                            };
                            sl.states.push(ChanState { name: Cf::retain(st), active, active_idx: idx, pmp_mid_w: None });
                        }
                    }
                }
                if is_pmp_energy || is_pmp_bw {
                    let (mut v_sum, mut cnt) = (0.0, 0.0);
                    for (k, entry) in sl.states.iter().enumerate() {
                        // SAFETY: as above.
                        let res = unsafe { (r.state_get_residency)(it, k as i32) }.max(0) as f64;
                        if res > 0.0
                            && let Some(v) = entry.pmp_mid_w
                        {
                            v_sum += res * v;
                            cnt += res;
                        }
                    }
                    let avg = pmp_channel_watts(v_sum, cnt, dt);
                    match sl.kind {
                        ChanKind::PmpCpu => {
                            out.pmp_cpu_w += avg;
                            out.have_pmp_cpu = true;
                        }
                        ChanKind::PmpGpu => {
                            out.pmp_gpu_w += avg;
                            out.have_pmp_gpu = true;
                        }
                        ChanKind::PmpMemBw => {
                            out.mem_bw_gbs += avg;
                            out.have_mem_bw = true;
                        }
                        _ => {}
                    }
                } else if is_soc_dev {
                    for (k, entry) in sl.states.iter().enumerate() {
                        // SAFETY: as above.
                        let res = unsafe { (r.state_get_residency)(it, k as i32) }.max(0) as f64;
                        match sl.kind {
                            ChanKind::AneDev => {
                                out.ane_all += res;
                                if entry.active {
                                    out.ane_busy += res;
                                }
                            }
                            ChanKind::MediaEnc | ChanKind::PmpMediaEnc => {
                                out.media_enc_all += res;
                                if entry.active {
                                    out.media_enc_busy += res;
                                }
                            }
                            ChanKind::MediaDec | ChanKind::PmpMediaDec => {
                                out.media_dec_all += res;
                                if entry.active {
                                    out.media_dec_busy += res;
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    let table: &[f64] = match sl.kind {
                        ChanKind::GpuPh => &dvfs.gpu,
                        ChanKind::CpuDvfsE => &dvfs.ecpu,
                        ChanKind::CpuDvfsP | ChanKind::CpuDvfsS | ChanKind::CpuDvfsM => &dvfs.pcpu,
                        _ => &[],
                    };
                    for (k, entry) in sl.states.iter().enumerate() {
                        // SAFETY: as above.
                        let res = unsafe { (r.state_get_residency)(it, k as i32) }.max(0) as f64;
                        match sl.kind {
                            ChanKind::GpuPh => {
                                out.gpu_all += res;
                                if entry.active {
                                    out.gpu_busy += res;
                                    if let Some(mhz) = entry.active_idx.and_then(|idx| table.get(idx)) {
                                        out.gpu_freq_res += res;
                                        out.gpu_freq_weighted += res * mhz;
                                    }
                                }
                            }
                            ChanKind::CpuDvfsE => {
                                out.cpu_e_all += res;
                                if entry.active
                                    && let Some(mhz) = entry.active_idx.and_then(|idx| table.get(idx))
                                {
                                    out.cpu_freq_res += res;
                                    out.cpu_freq_weighted += res * mhz;
                                    out.cpu_e_res += res;
                                    out.cpu_e_weighted += res * mhz;
                                }
                            }
                            ChanKind::CpuDvfsP => {
                                out.cpu_p_all += res;
                                if entry.active
                                    && let Some(mhz) = entry.active_idx.and_then(|idx| table.get(idx))
                                {
                                    out.cpu_freq_res += res;
                                    out.cpu_freq_weighted += res * mhz;
                                    out.cpu_p_res += res;
                                    out.cpu_p_weighted += res * mhz;
                                }
                            }
                            ChanKind::CpuDvfsS => {
                                out.cpu_s_all += res;
                                if entry.active
                                    && let Some(mhz) = entry.active_idx.and_then(|idx| table.get(idx))
                                {
                                    out.cpu_s_res += res;
                                    out.cpu_s_weighted += res * mhz;
                                }
                            }
                            ChanKind::CpuDvfsM => {
                                out.cpu_m_all += res;
                                if entry.active
                                    && let Some(mhz) = entry.active_idx.and_then(|idx| table.get(idx))
                                {
                                    out.cpu_m_res += res;
                                    out.cpu_m_weighted += res * mhz;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    out
}
