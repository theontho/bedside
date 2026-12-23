//! macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses.
//!
//! - CPU: host_processor_info ticks per core; E/P cluster averages.
//! - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
//!   compressed), vm.swapusage, swap in/out and page-in rates.
//! - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
//!   SystemConfiguration, Tailscale = utun with a 100.64/10 address, another
//!   tunnel with an IPv4 address = VPN.
//! - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
//! - Power, GPU and clocks: IOReport "Energy Model" (CPU/GPU/ANE/DRAM energy),
//!   "GPU Stats" residency (`GPUPH`) and "CPU Stats" ("CPU Complex Performance
//!   States") mapped through `pmgr` `voltage-states*` DVFS tables, as macmon
//!   does; whole-machine power from SMC `PSTR`, else AppleSmartBattery
//!   PowerTelemetryData (SystemLoad).
//! - Temperatures: IOHIDEventSystem sensors (no SMC, no sudo) and AppleSMC
//!   core die sensors, every 10 s.
//! - Thermal pressure via notify(3); battery percent and AC state.
use super::darwin::{self as d, CFTypeRef, Cf, io_object_t};
use super::fs::Fs;
use super::parse::sig;
use super::{Prof, kib_per_s};
use crate::series::{Registry, Sample};
use crate::sys::{mono_ns, thread_cpu_ns};
use std::ffi::{c_int, c_uint, c_void};
use std::io;
use std::sync::OnceLock;

const MAX_CORES: usize = 64;
const MAX_NETS: usize = 32;
/// Of those, VPN tunnels: each new connection may be another utunN.
const MAX_VPNS: usize = 8;
const MAX_DISKS: usize = 64;
const MAX_TEMPS: usize = 16;
const MAX_IOACC_GPUS: usize = 4;
const SEC: u64 = 1_000_000_000;
const IOR_EVERY_NS: u64 = 3_900_000_000;
/// GPU memory (a copy of the AGX PerformanceStatistics dictionary, ~20 us)
/// is read about every 5 s and held in between: it changes slowly.
const GMEM_EVERY_NS: u64 = 4_900_000_000;
/// Built-in display backlight power (SMC `PDBR`/`PBwo`, ~22 us CPU / ~168 us
/// wall) changes only on brightness adjustments or display sleep/wake, so read
/// it about every 5 s and hold the last value in between.
const DISP_EVERY_NS: u64 = 4_900_000_000;
const PROF_NAMES: [&str; 10] = ["scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"];

/// Per-interface 30 s detail series available from macOS `IFMIB_IFDATA`.
/// (`txdrop` is intentionally omitted: `struct ifmibdata` does not expose a
/// transmit drop counter on macOS.)
const MAC_NET_DETAIL: [&str; 5] = ["rxpk", "txpk", "rxerr", "txerr", "rxdrop"];

struct Net {
    name: String,
    kind: &'static str,
    index: u32,
    /// rx tx rxtot txtot
    ids: [u32; 4],
    prev: Option<[u64; 2]>,
    /// rxpk txpk rxerr txerr rxdrop (ether/wifi only, 30 s averages)
    detail: Option<[u32; 5]>,
    prev_detail: Option<[u64; 5]>,
    /// held 30 s error/drop rates: rxerr txerr rxdrop (emitted between 30 s ticks, like Linux)
    err_held: [Option<f64>; 3],
    seen: bool,
}

struct Disk {
    name: String,
    obj: io_object_t,
    /// r w u
    ids: [u32; 3],
    /// rio wio await (30 s averages)
    io_ids: [u32; 3],
    prev: Option<[u64; 3]>,
    /// [ops_r, ops_w, total_time_ns] at previous 30 s tick
    prev_io: Option<[u64; 3]>,
    seen: bool,
}

/// Non-Apple-Silicon GPU discovered via IOKit `IOAccelerator` (Intel iGPU,
/// discrete AMD Radeon, or Thunderbolt eGPU on Intel Macs).
struct IoAccGpu {
    obj: io_object_t,
    name: String,
    vendor: &'static str,
    /// `gN.u`, `gN.mem`, `gN.memt`
    ids: [u32; 3],
    vram_total_mb: Option<i64>,
    vram_total_bytes: Option<i64>,
}

/// Parsed utilization (%) and memory (MiB) from an `IOAccelerator`'s
/// `PerformanceStatistics` dictionary plus optional static VRAM properties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct IoAccStats {
    util_pct: Option<i64>,
    mem_used_mib: Option<i64>,
    mem_total_mib: Option<i64>,
}

/// Decode a 4-byte or 8-byte little-endian integer from an IOKit `CFData`
/// property (such as `VRAM,totalMB` or `VRAM,totalsize` on PCI GPUs).
fn decode_le_int(bytes: &[u8]) -> Option<i64> {
    match bytes.len() {
        4 => Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64),
        8 => i64::try_from(u64::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]])).ok(),
        _ => None,
    }
}

/// Decode an IOKit `model` property (often NUL-terminated `CFData` on Intel/AMD
/// PCI GPUs, or `CFString`), falling back to `IOClass` then `"GPU"`.
fn decode_ioacc_name(model_str: Option<&str>, model_data: Option<&[u8]>, io_class: &str) -> String {
    let clean = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.replace(['\r', '\n'], " "))
    };
    if let Some(s) = model_str.and_then(clean) {
        return s;
    }
    if let Some(raw) = model_data {
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        if let Some(s) = clean(&String::from_utf8_lossy(&raw[..end])) {
            return s;
        }
    }
    clean(io_class).unwrap_or_else(|| "GPU".to_string())
}

/// Map an `IOAccelerator` model name / `IOClass` to the `gpu_series` vendor
/// name (`amd`, `nvidia`, or `other` for Intel/generic accelerators).
fn classify_ioacc_vendor(name: &str, io_class: &str) -> &'static str {
    let lo_name = name.to_ascii_lowercase();
    let lo_cls = io_class.to_ascii_lowercase();
    if lo_name.contains("amd") || lo_name.contains("radeon") || lo_cls.contains("amd") || lo_cls.contains("ati") {
        "amd"
    } else if lo_name.contains("nvidia") || lo_name.contains("geforce") || lo_name.contains("quadro") || lo_cls.starts_with("nv") || lo_cls.contains("nvidia") {
        "nvidia"
    } else {
        "other"
    }
}

/// Parse an `IOAccelerator` `PerformanceStatistics` dictionary (as key/value
/// pairs) together with optional static `VRAM,totalMB` / `VRAM,totalsize`
/// properties read from the accelerator or its parent `IOPCIDevice`.
fn parse_ioacc_stats<'a>(perf: impl IntoIterator<Item = (&'a str, i64)>, static_vram_mb: Option<i64>, static_vram_bytes: Option<i64>) -> IoAccStats {
    let mut util_dev = None;
    let mut util_act = None;
    let mut util_core = None;
    let mut util_rend = None;
    let mut vram_used = None;
    let mut vram_free = None;
    let mut in_use = None;
    let mut alloc = None;
    let mut perf_vram_mb = None;
    let mut perf_vram_bytes = None;

    for (k, v) in perf {
        match k {
            "Device Utilization %" => util_dev = Some(v),
            "GPU Activity(%)" => util_act = Some(v),
            "Core Utilization %" => util_core = Some(v),
            "Renderer Utilization %" => util_rend = Some(v),
            "vramUsedBytes" => vram_used = Some(v),
            "vramFreeBytes" => vram_free = Some(v),
            "In use system memory" | "inUseSystemMemory" => {
                if in_use.is_none() {
                    in_use = Some(v);
                }
            }
            "Alloc system memory" | "allocSystemMemory" => {
                if alloc.is_none() {
                    alloc = Some(v);
                }
            }
            "VRAM,totalMB" => perf_vram_mb = Some(v),
            "VRAM,totalsize" => perf_vram_bytes = Some(v),
            _ => {}
        }
    }

    let util_pct = util_dev.or(util_act).or(util_core).or(util_rend).filter(|&v| v >= 0).map(|v| v.min(100));
    let mem_total_mib = perf_vram_mb
        .or(static_vram_mb)
        .filter(|&v| v > 0)
        .or_else(|| perf_vram_bytes.or(static_vram_bytes).filter(|&v| v > 0).map(|b| b >> 20).filter(|&m| m > 0))
        .or_else(|| alloc.filter(|&v| v > 0).map(|b| b >> 20).filter(|&m| m > 0));
    let mem_used_mib = vram_used.filter(|&v| v >= 0).map(|b| b >> 20).or_else(|| in_use.filter(|&v| v >= 0).map(|b| b >> 20)).or_else(|| {
        let free_mib = vram_free.filter(|&v| v >= 0)? >> 20;
        let total_mib = mem_total_mib?;
        Some((total_mib - free_mib).max(0))
    });

    IoAccStats { util_pct, mem_used_mib, mem_total_mib }
}

/// Pre-interned `CFString` keys for `IOAccelerator` `PerformanceStatistics`
/// lookups (avoids per-tick `CFDictionaryGetKeysAndValues` + `String` allocs).
struct IoAccPerfKeys {
    entries: [(&'static str, d::StaticCf); 12],
}

fn ioacc_perf_keys() -> &'static IoAccPerfKeys {
    static KEYS: OnceLock<IoAccPerfKeys> = OnceLock::new();
    KEYS.get_or_init(|| IoAccPerfKeys {
        entries: [
            ("Device Utilization %", d::StaticCf::cfstr("Device Utilization %")),
            ("GPU Activity(%)", d::StaticCf::cfstr("GPU Activity(%)")),
            ("Core Utilization %", d::StaticCf::cfstr("Core Utilization %")),
            ("Renderer Utilization %", d::StaticCf::cfstr("Renderer Utilization %")),
            ("vramUsedBytes", d::StaticCf::cfstr("vramUsedBytes")),
            ("vramFreeBytes", d::StaticCf::cfstr("vramFreeBytes")),
            ("In use system memory", d::StaticCf::cfstr("In use system memory")),
            ("inUseSystemMemory", d::StaticCf::cfstr("inUseSystemMemory")),
            ("Alloc system memory", d::StaticCf::cfstr("Alloc system memory")),
            ("allocSystemMemory", d::StaticCf::cfstr("allocSystemMemory")),
            ("VRAM,totalMB", d::StaticCf::cfstr("VRAM,totalMB")),
            ("VRAM,totalsize", d::StaticCf::cfstr("VRAM,totalsize")),
        ],
    })
}

/// Extract integer entries from a `PerformanceStatistics` `CFDictionary` and
/// parse them with [`parse_ioacc_stats`] without heap allocations.
fn parse_ioacc_dict(dict: CFTypeRef, static_vram_mb: Option<i64>, static_vram_bytes: Option<i64>) -> Option<IoAccStats> {
    if d::type_of(dict) != d::CFDictionaryGetTypeID() {
        return None;
    }
    let keys = ioacc_perf_keys();
    let mut pairs = [("", 0i64); 12];
    let mut n = 0usize;
    for (name, key) in &keys.entries {
        // SAFETY: dict is a verified CFDictionary.
        if let Some(num) = unsafe { d::dict_i64_raw(dict, key.as_cf()) } {
            pairs[n] = (name, num);
            n += 1;
        }
    }
    Some(parse_ioacc_stats(pairs[..n].iter().copied(), static_vram_mb, static_vram_bytes))
}

fn format_ioacc_gpu_info(idx: usize, name: &str, vendor: &str, out: &mut String) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "gpu.g{idx}={name}\ngpu_series.g{idx}={vendor},g{idx}.u,g{idx}.mem,g{idx}.memt,,");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TempKind {
    Cpu = 0,
    Gpu = 1,
    Ssd = 2,
    Batt = 3,
}

struct Keys {
    stats: Cf,
    bytes_r: Cf,
    bytes_w: Cf,
    ops_r: Cf,
    ops_w: Cf,
    time_r: Cf,
    time_w: Cf,
    bsd: Cf,
    telemetry: Cf,
    sys_load: Cf,
    power_in: Cf,
    eff_loss: Cf,
    wall_est: Cf,
    cur_cap: Cf,
    max_cap: Cf,
    ext: Cf,
    channels: Cf,
    product: Cf,
    protocol: Cf,
    interconnect: Cf,
}

struct Ids {
    cpu: u32,
    usr: u32,
    sys: u32,
    nice: u32,
    cpu_e: u32,
    cpu_p: u32,
    cpu_s: Option<u32>,
    load1: u32,
    load5: u32,
    load15: u32,
    mtotal: u32,
    mavail: u32,
    mused: u32,
    mcache: u32,
    mapp: u32,
    mwired: u32,
    mcomp: u32,
    mfree: u32,
    swtotal: u32,
    swused: u32,
    swin: u32,
    swout: u32,
    majflt: u32,
    procs: u32,
    /// p.cpu p.gpu p.ane p.dram m0.u, in power_last order
    power: [u32; 5],
    p_sys: u32,
    p_disp: u32,
    gmem: u32,
    gmemt: u32,
    t: [u32; 4],
    batt: u32,
    ac: u32,
    thermal: u32,
    cmax: u32,
    cbusy: u32,
    mpress: u32,
    mpress_pct: u32,
    dcmp: u32,
    mcorig: u32,
}

/// Active P-state frequencies (MHz, lowest to highest) decoded from the Apple
/// Silicon `pmgr` device's `voltage-states*` IORegistry tables. Empty on Intel
/// Macs or when `pmgr` is absent.
#[derive(Clone, Debug, Default, PartialEq)]
struct DvfsTables {
    ecpu: Vec<f64>,
    pcpu: Vec<f64>,
    gpu: Vec<f64>,
}

/// Decode a `pmgr` `voltage-states*` byte blob (8-byte little-endian pairs of
/// `(freq, voltage_mv)`) into active frequencies in MHz (skipping 0 Hz OFF
/// entries). M1–M3 store Hz (>= 20_000_000); M4+ store kHz (>= 20_000) so
/// clocks above 4.29 GHz fit in u32.
fn decode_voltage_states(raw: &[u8]) -> Vec<f64> {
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
fn read_dvfs_from(service_name: &std::ffi::CStr) -> DvfsTables {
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
fn read_sgx_gpu_dvfs() -> Vec<f64> {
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
fn read_dvfs_tables() -> DvfsTables {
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
fn parse_perf_tiers(ncores: usize, levels: &[(Option<&str>, usize)]) -> (usize, usize) {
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
fn detect_perf_tiers(ncores: usize) -> (usize, usize) {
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

struct Ior {
    r: d::IOReport,
    /// IOReportSubscriptionRef; kept for the process lifetime (never released, as in bedside).
    sub: *const c_void,
    chans: Cf,
    /// Subscribed-channel dictionary returned by `IOReportCreateSubscription`,
    /// retained alongside `sub` and released on Drop.
    _subbed: Option<Cf>,
    prev: Option<Cf>,
    prev_ns: u64,
    /// Reusable buffer of delta channel pointers (avoids a Vec allocation per sample).
    items: Vec<CFTypeRef>,
    /// What each channel of a delta sample is, by position, so the strings
    /// are read once per subscription rather than every sample.
    slots: Vec<ChanSlot>,
    dvfs: DvfsTables,
    /// True when unprivileged `Energy Model` is missing CPU or ANE energy
    /// (M6+), so `macos-helper` `R` (powermetrics) should be polled when active.
    need_helper_power: bool,
    has_cpu_e_dvfs: bool,
    has_cpu_p_dvfs: bool,
    has_cpu_s_dvfs: bool,
    has_ane_dev: bool,
    has_media_enc: bool,
    has_media_dec: bool,
    has_mem_bw: bool,
}

/// Separate 30 s `IOReport` subscription for `Interrupt Statistics (by index)`
/// so its ~1,000 channels never run on the 4 s power sampling path.
struct IorIntr {
    r: d::IOReport,
    sub: *const c_void,
    chans: Cf,
    _subbed: Option<Cf>,
    prev: Option<Cf>,
    prev_ns: u64,
    items: Vec<CFTypeRef>,
    id: u32,
}

/// What `sample_power` does with an IOReport channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChanKind {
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
const PMP_ENERGY_HZ: f64 = 4400.0;

/// Strip an optional `DIE_<N>_` prefix from multi-die Apple Silicon channel names.
fn strip_die_prefix(name: &str) -> Option<&str> {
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
fn classify_cpu_dvfs(name: &str) -> Option<ChanKind> {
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
fn classify_cpu_core_dvfs(name: &str) -> Option<ChanKind> {
    let rest = strip_die_prefix(name)?;
    let after = rest.strip_prefix("PACC")?;
    let tail = after.trim_start_matches(|c: char| c.is_ascii_digit()).strip_prefix('_')?;
    let (kind, num) = if let Some(n) = tail.strip_prefix("PCPU") { (ChanKind::CpuDvfsS, n) } else { (ChanKind::CpuDvfsM, tail.strip_prefix("MCPU")?) };
    (!num.is_empty() && num.len() <= 2 && num.bytes().all(|b| b.is_ascii_digit())).then_some(kind)
}

/// Match `SoC Stats` / `Device States` channels for Apple Neural Engine
/// (`ANE_SYS`, `ANE0_SYS`, `ANE1_SYS`), hardware video encoder (`VENC_SYS`,
/// `AVE_SYS`), and hardware video decoder (`AVD_SYS`).
fn classify_soc_device(name: &str) -> Option<ChanKind> {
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
fn classify_pmp_media(sub_group: &str, name: &str) -> Option<ChanKind> {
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
fn classify_pmp_bw(name: &str) -> Option<ChanKind> {
    let rest = strip_die_prefix(name)?;
    (rest == "AMCC RD+WR" || rest == "RD+WR").then_some(ChanKind::PmpMemBw)
}

/// Match `AMC Stats` / `Perf Counters` exact total DRAM byte counter (`DCS`).
fn classify_amc_bw(name: &str) -> Option<ChanKind> {
    let rest = strip_die_prefix(name)?;
    (rest == "DCS").then_some(ChanKind::AmcMemBw)
}

/// Match `PMP` / `Energy` watt-histogram channels (`EACC0`, `EACC0 SRAM`,
/// `PACC0`, `PACC0 SRAM`, `AGX`, `AGX SRAM`, optional `DIE_<N>_` prefix).
fn classify_pmp_energy(name: &str) -> Option<ChanKind> {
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
fn parse_pmp_bucket_watts(label: &str) -> Option<f64> {
    let s = label.trim().strip_suffix('W')?.trim();
    let v = s.parse::<f64>().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

/// Parse one `PMP` / `DCS BW` state bucket label (e.g. `"   4GB/s"`, `" 100GB/s"`)
/// into its upper-bound bandwidth in GB/s.
fn parse_pmp_bucket_gbs(label: &str) -> Option<f64> {
    let s = label.trim().strip_suffix("GB/s")?.trim();
    let v = s.parse::<f64>().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

/// Convert a channel's `PMP` / `Energy` bucket upper-bound labels into bin
/// midpoints `(upper - 0.5 * step).max(0.0)` so idle bucket `[0]` (`<= step`)
/// does not double-count.
fn pmp_bucket_midpoints(upper: &[Option<f64>]) -> Vec<Option<f64>> {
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
fn pmp_channel_watts(weighted_w: f64, samples: f64, dt: f64) -> f64 {
    if samples <= 0.0 || dt <= 0.0 {
        return 0.0;
    }
    weighted_w / (PMP_ENERGY_HZ * dt).max(samples)
}

fn classify_channel(group: &str, sub_group: &str, name: &str) -> ChanKind {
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
fn dvfs_state_active(st: &str) -> bool {
    st != "OFF" && st != "IDLE" && st != "DOWN"
}

/// `SoC Stats` / `Device States` and `PMP` media floor states that count as
/// active/busy (`RUNMAX`, `ON`, `ACT`, `F1`, `F2`, `FNOM`, `FMAX`, ...;
/// excludes `PWROFF`, `CLKOFF`, `OFF`, `IDLE`, `DOWN`, `INACT`, `SLEEP`,
/// `FMIN`, `VMIN`).
fn soc_dev_state_active(st: &str) -> bool {
    !matches!(st, "PWROFF" | "CLKOFF" | "OFF" | "IDLE" | "DOWN" | "INACT" | "SLEEP" | "FMIN" | "VMIN")
}

/// One cached state entry of an IOReport state channel (`GPUPH`, CPU DVFS, or
/// `PMP` / `Energy` watt-bin histogram).
struct ChanState {
    name: Option<Cf>,
    active: bool,
    active_idx: Option<usize>,
    pmp_mid_w: Option<f64>,
}

/// A channel's classification, keyed by the (retained, so the addresses stay
/// theirs) group, subgroup, name and unit strings it was made from. IOReport
/// hands out the same string objects every sample, so a pointer compare
/// confirms the slot; anything else is classified again from the strings.
struct ChanSlot {
    keys: [Option<Cf>; 4],
    kind: ChanKind,
    /// energy unit divisor (to joules)
    div: f64,
    states: Vec<ChanState>,
}

fn same(k: &Option<Cf>, p: CFTypeRef) -> bool {
    k.as_ref().map_or(std::ptr::null(), Cf::ptr) == p
}

/// Joules per channel kind, GPU busy/all residency, DVFS weighted frequency
/// sums, and optional `PMP` / `Energy` fallback watts from one delta sample.
#[derive(Debug, Default, PartialEq)]
struct PowerDelta {
    cpu_j: f64,
    gpu_j: f64,
    ane_j: f64,
    dram_j: f64,
    gpu0_j: f64,
    have_cpu_energy: bool,
    have_gpu_energy: bool,
    have_gpu0_energy: bool,
    have_ane_energy: bool,
    have_dram_energy: bool,
    have_pmp_cpu: bool,
    have_pmp_gpu: bool,
    pmp_cpu_w: f64,
    pmp_gpu_w: f64,
    gpu_busy: f64,
    gpu_all: f64,
    gpu_freq_res: f64,
    gpu_freq_weighted: f64,
    cpu_freq_res: f64,
    cpu_freq_weighted: f64,
    cpu_e_res: f64,
    cpu_e_all: f64,
    cpu_e_weighted: f64,
    cpu_p_res: f64,
    cpu_p_all: f64,
    cpu_p_weighted: f64,
    cpu_s_res: f64,
    cpu_s_all: f64,
    cpu_s_weighted: f64,
    cpu_m_res: f64,
    cpu_m_all: f64,
    cpu_m_weighted: f64,
    ane_busy: f64,
    ane_all: f64,
    media_enc_busy: f64,
    media_enc_all: f64,
    media_dec_busy: f64,
    media_dec_all: f64,
    have_mem_bw: bool,
    mem_bw_gbs: f64,
    have_amc_mem_bw: bool,
    amc_mem_bw_bytes: f64,
}

/// Residency-weighted mean frequency in MHz from active DVFS states. When
/// `zero_when_idle` is set and total residency was observed with zero active
/// residency (e.g. GPU 100% `OFF`), returns `Some(0.0)`.
fn weighted_mhz(weighted_sum: f64, active_res: f64, total_res: f64, zero_when_idle: bool) -> Option<f64> {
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
fn power_delta(r: &d::IOReport, items: &[CFTypeRef], slots: &mut Vec<ChanSlot>, dvfs: &DvfsTables, dt: f64) -> PowerDelta {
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

struct Temps {
    h: d::Hid,
    _client: Cf,
    /// Owns the service clients that `list` and `mtr_cores` borrow.
    _services: Cf,
    list: Vec<(CFTypeRef, TempKind)>,
    /// Per-core MTR sensors (M2+): `(IOHIDServiceClient, slot in Mac::core_temp_last)`.
    mtr_cores: Vec<(CFTypeRef, usize)>,
}

/// Parse an Apple Silicon IOHID MTR CPU sensor product name such as
/// `"eACC MTR Temp Sensor0"`, `"pACC MTR Temp Sensor4"`, or `"pACC1 MTR Temp Sensor2"`
/// into `(is_p_core, cluster_idx, sensor_idx)`.
fn parse_mtr_core_sensor(name: &str) -> Option<(bool, u32, u32)> {
    let (is_p, rest) = if let Some(r) = name.strip_prefix("eACC") { (false, r) } else { (true, name.strip_prefix("pACC")?) };
    let cdigits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let cluster = if cdigits == 0 { 0 } else { rest[..cdigits].parse::<u32>().ok()? };
    let after = rest[cdigits..].strip_prefix(" MTR Temp Sensor")?;
    if after.is_empty() || !after.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sensor = after.parse::<u32>().ok()?;
    Some((is_p, cluster, sensor))
}

struct HidTempSet<T> {
    mtr_e: Vec<((u32, u32), T)>,
    mtr_p: Vec<((u32, u32), T)>,
    list: Vec<(T, TempKind)>,
    hid_has_mtr: [bool; 2],
}

/// Partition IOHID temperature services into E/P MTR core sensors and general sensors.
/// Parses numbered and unnumbered `eACC*`/`pACC*` MTR core sensors before the
/// generic `classify_temp` / `"ACC MTR Temp"` gates so numbered clusters like
/// `eACC0 MTR Temp Sensor3` and `pACC1 MTR Temp Sensor2` are discovered too.
fn classify_hid_services<T: Copy>(items: impl IntoIterator<Item = (String, T)>) -> HidTempSet<T> {
    let mut per = [0usize; 4];
    let mut list = Vec::new();
    let mut mtr_e: Vec<((u32, u32), T)> = Vec::new();
    let mut mtr_p: Vec<((u32, u32), T)> = Vec::new();
    let mut hid_has_mtr = [false; 2];
    for (pname, svc) in items {
        if let Some((is_p, cluster, sensor)) = parse_mtr_core_sensor(&pname) {
            hid_has_mtr[0] = true;
            let key = (cluster, sensor);
            let dst = if is_p { &mut mtr_p } else { &mut mtr_e };
            if !dst.iter().any(|(k, _)| *k == key) {
                dst.push((key, svc));
            }
            continue;
        }
        let Some(kind) = classify_temp(&pname) else { continue };
        if pname.contains("ACC MTR Temp") {
            hid_has_mtr[0] = true;
        } else if pname.starts_with("GPU MTR Temp") {
            hid_has_mtr[1] = true;
        }
        let cap = match kind {
            TempKind::Cpu => 6,
            TempKind::Gpu => 4,
            _ => 1,
        };
        if per[kind as usize] >= cap || list.len() == MAX_TEMPS {
            continue;
        }
        per[kind as usize] += 1;
        list.push((svc, kind));
    }
    mtr_e.sort_unstable_by_key(|(k, _)| *k);
    mtr_p.sort_unstable_by_key(|(k, _)| *k);
    HidTempSet { mtr_e, mtr_p, list, hid_has_mtr }
}

/// Map positional per-tier sensor presence flags (`true` = key/group available)
/// onto `(table_idx, logical_cpu)` pairs (`0..n_e`, `n_e..n_e+n_s`,
/// `n_e+n_s..ncores`). Unavailable nonterminal sensors stay omitted instead of
/// shifting subsequent cores onto earlier CPU slots.
fn map_positional_core_sensors_3tier(
    e_present: &[bool],
    s_present: &[bool],
    p_present: &[bool],
    n_e: usize,
    n_s: usize,
    ncores: usize,
) -> [Vec<(usize, usize)>; 3] {
    let e_lim = n_e.min(ncores);
    let s_lim = n_s.min(ncores.saturating_sub(e_lim));
    let p_lim = ncores.saturating_sub(e_lim + s_lim);
    let e = e_present.iter().enumerate().take(e_lim).filter_map(|(i, &ok)| ok.then_some((i, i))).collect();
    let s = s_present.iter().enumerate().take(s_lim).filter_map(|(i, &ok)| ok.then_some((i, e_lim + i))).collect();
    let p = p_present.iter().enumerate().take(p_lim).filter_map(|(i, &ok)| ok.then_some((i, e_lim + s_lim + i))).collect();
    [e, s, p]
}

/// Map discovered E-core and P-core temperature sensors onto logical CPU indices
/// (`0..n_e` for efficiency cores, `n_e..ncores` for performance cores), matching
/// `c.N` ordering on Apple Silicon without ever assigning a P-core sensor to an
/// E-core slot or exceeding `ncores`.
fn map_core_sensors(e_count: usize, p_count: usize, n_e: usize, ncores: usize) -> (Vec<usize>, Vec<usize>) {
    let e_lim = n_e.min(ncores);
    let p_lim = ncores.saturating_sub(e_lim);
    let e_cpus = (0..e_count.min(e_lim)).collect();
    let p_cpus = (0..p_count.min(p_lim)).map(|i| e_lim + i).collect();
    (e_cpus, p_cpus)
}

const MAX_FANS: usize = 4;

/// A plausible SMC reading by key kind (T temperature, P power, V volts,
/// else amps): absent sensors read 0 or junk, power-gated Apple Silicon GPU
/// die diodes (`Tg0*`) read their ~9.2 C unpowered ADC floor, and some power
/// keys hold round placeholder values.
fn smc_plausible(kind: u8, v: f64) -> bool {
    match kind {
        b'T' => v > 10.0 && v < 150.0,
        b'P' => v != 0.0 && v.abs() < 400.0 && !(v.abs() >= 100.0 && v == v.round()),
        b'V' => v != 0.0 && v.abs() <= 60.0,
        _ => v != 0.0 && v.abs() <= 40.0,
    }
}

/// Whether an SMC key in the `"gpu"` group measures a GPU die/core diode
/// (`Tg*`, `TVDG`, or Intel `TG*`) rather than a VRM/board sensor (`TC2*`).
/// Used both to retain idle power-gated GPU die diodes at init and to decide
/// whether `sensor_list` needs the IOHID `GPU Die` fallback.
fn smc_is_gpu_die_key(group: &str, kb: &[u8; 4]) -> bool {
    group == "gpu" && kb[0] == b'T' && (matches!(kb[1], b'g' | b'G') || kb == b"TVDG")
}

/// Whether an SMC key discovered during `enumerate_smc` should be kept in
/// `smc_list`. Power-gated GPU die sensors (`Tg0*`, `TVDG`) can read `0.0` or
/// their ~9.2 C unpowered floor when the daemon starts with an idle GPU; keep
/// them so `sensor_list` (which still filters via `smc_plausible`) shows them
/// once the GPU wakes up.
fn keep_smc_key_at_init(group: &str, kb: &[u8; 4], v: f64) -> bool {
    smc_plausible(kb[0], v) || (smc_is_gpu_die_key(group, kb) && (0.0..150.0).contains(&v))
}

/// Mean of plausible SMC temperature readings (`smc_plausible(b'T', v)`).
/// Returns `None` when every sensor is absent or power-gated (e.g. ~9.2 C on
/// an idle Apple Silicon GPU) so callers fall back to IOHID.
fn smc_temp_mean(values: impl IntoIterator<Item = f64>) -> Option<f64> {
    let (mut sum, mut n) = (0.0, 0u32);
    for v in values {
        if smc_plausible(b'T', v) {
            sum += v;
            n += 1;
        }
    }
    (n > 0).then(|| sum / f64::from(n))
}

/// A HID temperature worth keeping: NaN fails every comparison, so it is
/// tested the positive way.
fn plausible_temp(v: f64) -> bool {
    v > 0.0 && v <= 150.0
}

/// SMC fan key F<n><suffix> (n < MAX_FANS, one digit).
fn fan_key(n: usize, suffix: &[u8; 2]) -> u32 {
    d::fourcc(&[b'F', b'0' + n as u8, suffix[0], suffix[1]])
}

struct SmcKey {
    key: u32,
    info: [u32; 2],
    group: &'static str,
    label: String,
    unit: &'static str,
    kind: u8,
    value: Option<f64>,
    rail: bool,
}

/// Re-read the next `max` keys of `list` that are rails (or temperatures,
/// `rail` false), continuing round from `*cur`; one pass over the list at most.
fn reread_smc(sm: &d::Smc, list: &mut [SmcKey], cur: &mut usize, rail: bool, max: usize) {
    let n = list.len();
    let (mut done, mut i) = (0, 0);
    while i < n && done < max {
        i += 1;
        *cur = (*cur + 1) % n;
        let k = &mut list[*cur];
        if k.rail != rail {
            continue;
        }
        k.value = sm.read_value(k.key, k.info);
        done += 1;
    }
}

enum SmcScan {
    NotAsked,
    Running(std::sync::mpsc::Receiver<Vec<SmcKey>>),
    Done,
}

/// Every SMC temperature, power, voltage and current key worth showing.
/// Takes about 0.4 s (some two thousand keys at 0.2 ms).
fn list_smc(sm: &d::Smc, chip: crate::sensors::SmcChip) -> Vec<SmcKey> {
    let mut found = Vec::new();
    for i in 0..sm.key_count().min(8192) {
        let Some(key) = sm.key_at(i) else { continue };
        let kb = key.to_be_bytes();
        let Some((group, what)) = crate::sensors::smc_describe_for(&kb, chip) else { continue };
        let Some(inf) = sm.key_info(key) else { continue };
        if !d::Smc::numeric_type(inf) {
            continue;
        }
        let Some(v) = sm.read_value(key, inf) else { continue };
        if !keep_smc_key_at_init(group, &kb, v) {
            continue;
        }
        let unit = match kb[0] {
            b'T' => "C",
            b'P' => "W",
            b'V' => "V",
            _ => "A",
        };
        found.push((key, kb, inf, group, what, unit, kb[0], v));
    }
    // On M1-family SoCs, drop `+0` raw and `+2` unfiltered-peak shadow keys
    // whenever their `+1` calibrated diode sibling is present.
    if chip == crate::sensors::SmcChip::M1 {
        let present: std::collections::HashSet<[u8; 4]> = found.iter().map(|e| e.1).collect();
        found.retain(|e| crate::sensors::m1_triplet_calibrated_sibling(&e.1).is_none_or(|cal| !present.contains(&cal)));
    }
    let desc: Vec<_> = found.iter().map(|e| (e.3, e.4, e.1)).collect();
    let labels = crate::sensors::format_smc_labels(&desc);
    found
        .into_iter()
        .zip(labels)
        .map(|((key, _, info, group, _, unit, kind, v), label)| SmcKey { key, info, group, label, unit, kind, value: Some(v), rail: kind != b'T' })
        .collect()
}

struct BattKeys {
    voltage: Cf,
    amperage: Cf,
    cycles: Cf,
    design_cycles: Cf,
    to_empty: Cf,
    to_full: Cf,
    charging: Cf,
    full: Cf,
    data: Cf,
    design_cap: Cf,
    raw_max: Cf,
    nominal: Cf,
    adapter: Cf,
    watts: Cf,
    temp: Cf,
}

pub struct Mac {
    host: d::mach_port_t,
    page: u64,
    ncores: usize,
    n_e: usize,
    n_s: usize,
    cpu_name: String,
    prev: [[u32; 4]; MAX_CORES],
    prev_len: usize,
    prev_vm: Option<d::VmStats64>,
    prev_ns: u64,
    mem_total: u64,
    nets: Vec<Net>,
    disks: Vec<Disk>,
    ifbuf: Vec<u8>,
    last_scan: u64,
    last_slow: u64,
    last_rate: u64,
    last_procs: u64,
    oid_mpress: Option<d::SysctlOid>,
    oid_mpress_pct: Option<d::SysctlOid>,
    oid_swap: Option<d::SysctlOid>,
    ior: Option<Ior>,
    ior_intr: Option<IorIntr>,
    procs_threads_id: Option<u32>,
    power_last: [Option<f64>; 5],
    cpu_mhz_id: Option<u32>,
    cpu_mhz_last: Option<f64>,
    cpu_e_mhz_id: Option<u32>,
    cpu_e_mhz_last: Option<f64>,
    cpu_p_mhz_id: Option<u32>,
    cpu_p_mhz_last: Option<f64>,
    cpu_s_mhz_id: Option<u32>,
    cpu_s_mhz_last: Option<f64>,
    gpu_clk_id: Option<u32>,
    gpu_clk_last: Option<f64>,
    ane_u_id: Option<u32>,
    ane_u_last: Option<f64>,
    media_enc_id: Option<u32>,
    media_enc_last: Option<f64>,
    media_dec_id: Option<u32>,
    media_dec_last: Option<f64>,
    mem_bw_id: Option<u32>,
    mem_bw_last: Option<f64>,
    /// Privileged power rails from `macos-helper` (`R`, powermetrics), polled
    /// on a background thread only when unprivileged Energy Model is incomplete.
    helper_power: crate::macos_helper::PowerPoller,
    temps: Option<Temps>,
    temp_last: [Option<f64>; 4],
    /// Per-core temperature series `t.c.N` (scale 1, °C), parallel to `core_temp_last`.
    core_temp_ids: Vec<u32>,
    core_temp_last: Vec<Option<f64>>,
    batt: io_object_t,
    has_batt: bool,
    fs: Fs,
    smc: Option<d::Smc>,
    /// PSTR key info
    smc_sys: Option<[u32; 2]>,
    smc_disp_key: u32,
    /// PDBR / PBwo key info
    smc_disp: Option<[u32; 2]>,
    /// last display backlight read (mono ns) and watts
    p_disp_ns: u64,
    p_disp_last: Option<f32>,
    /// Direct AppleSMC CPU/GPU die temperature keys (used on M1/M1 Pro where
    /// IOHID only exposes PMIC `PMU tdie*`/`PMU TP*g` sensors). The optional
    /// slot indexes `core_temp_last` for per-core `t.c.N`.
    smc_cpu_temp: Vec<(u32, [u32; 2], Option<usize>)>,
    /// Direct AppleSMC per-core temperature keys read in addition to `t.cpu`
    /// (used on M6 where `TCMb` feeds `t.cpu` while IOHID lacks MTR core
    /// sensors; multiple diodes sharing a slot take the hottest reading).
    smc_core_temp: Vec<(u32, [u32; 2], usize)>,
    smc_gpu_temp: Vec<(u32, [u32; 2])>,
    hid_has_mtr: [bool; 2],
    agx: io_object_t,
    /// Apple Silicon GPU core count from `AGXAccelerator` `gpu-core-count`, when exposed.
    gpu_cores: Option<u32>,
    /// Generic `IOAccelerator` GPUs (Intel Mac / eGPU fallback when Apple
    /// Silicon `IOReport` and `AGXAccelerator` are absent).
    ioacc_gpus: Vec<IoAccGpu>,
    /// last GPU memory read (mono ns) and its [in use, allocated] bytes
    gmem_ns: u64,
    gmem_last: Option<[i64; 2]>,
    k_perf: Cf,
    k_gin: Cf,
    k_galloc: Cf,
    thermal_token: Option<c_int>,
    thermal_last: Option<i64>,
    k: Keys,
    id: Ids,
    core_ids: Vec<u32>,
    prof: Prof<10>,
    sc_tried: bool,
    sc: Option<d::Sc>,
    // fans (SMC F<n>Ac) and battery power, every 10 s
    /// (SMC F<n>Ac key, its key info) for each fan kept: n is the SMC index,
    /// which differs from the position once a fan is skipped
    fan_info: Vec<(u32, [u32; 2])>,
    fan_tg_info: Vec<Option<(u32, [u32; 2])>>,
    fan_ids: Vec<u32>,
    fan_max: Vec<Option<f64>>,
    fan_last: Vec<Option<f64>>,
    fan_tg_last: Vec<Option<f64>>,
    /// Bluetooth / Apple wireless HID peripheral batteries (refreshed every 60 s)
    bt_batts: Vec<(String, f64)>,
    /// TCP stats (30 s averages, from helper `T` or direct sysctl):
    /// `(captured_mono_ns, counters)` for exact elapsed-time deltas.
    tcp_ids: Option<[u32; 4]>,
    tcp_prev: Option<(u64, d::TcpStats)>,
    tcp_from_helper: bool,
    tcp_retrans_held: Option<f64>,
    batt_w_id: Option<u32>,
    batt_w_last: Option<f64>,
    batt_pct_last: Option<f64>,
    ac_last: Option<i64>,
    /// batt.min: minutes to empty (on battery) or to full (charging)
    batt_min_id: Option<u32>,
    batt_min_last: Option<f64>,
    /// adapter input (PowerTelemetryData SystemPowerIn), every 10 s
    p_in_id: Option<u32>,
    p_in_last: Option<f64>,
    /// desktop Mac internal AC/DC PSU loss (PowerTelemetryData AdapterEfficiencyLoss),
    /// refreshed every 10 s and added to SMC PSTR so p.sys reflects wall power
    psu_loss_last: Option<f64>,
    // sensors panel: every SMC temperature, power, voltage and current key
    smc_list: Vec<SmcKey>,
    /// the thread listing those keys, once asked for, until it has answered
    smc_scan: SmcScan,
    /// what did not fit its cap (`truncated` in the info)
    truncated: Vec<&'static str>,
    smc_temps_ns: u64,
    smc_tcur: usize,
    smc_rcur: usize,
    bk: BattKeys,
    /// Wi-Fi readings from the helper, asked for on a thread (`wdutil` is slow)
    wifi: crate::macos_helper::WifiPoller,
    /// Last `(probed, active, stale)` macOS helper state observed by `info_dirty()`.
    /// Lets the daemon refresh cached `INFO` promptly when `bedside-helper`
    /// connects, disconnects, or changes staleness without blocking ticks.
    last_helper_info: (bool, bool, bool),
    /// Unprivileged CoreWLAN fallback (loaded lazily when the helper is absent)
    cw_tried: bool,
    cw: Option<d::CoreWlan>,
    wifi_ids: Option<[u32; 3]>,
    wifi_last: [Option<f64>; 3],
    wifi_cca_id: Option<u32>,
    wifi_cca_last: Option<f64>,
    wifi_channel: String,
    storage_health: super::storage_health::StorageHealth,
}

/// Zero-alloc exact process count via `proc_listallpids` into a 16 KiB stack
/// buffer (4096 PIDs), falling back to a temporary heap buffer only above 4096.
fn count_procs() -> Option<i64> {
    let mut stack = [0 as c_int; 4096];
    let bytes = std::mem::size_of_val(&stack) as c_int;
    // SAFETY: `stack` is writable for `bytes` bytes.
    let n = unsafe { d::proc_listallpids(stack.as_mut_ptr().cast(), bytes) };
    if n <= 0 {
        return None;
    }
    if (n as usize) < stack.len() {
        return Some(i64::from(n));
    }
    let mut heap = Vec::new();
    let len = d::list_all_pids(&mut heap).len() as i64;
    (len > 0).then_some(len)
}

// SAFETY: the raw pointers are CF/IOReport/IOHID objects owned by this value and
// only used through `&mut self`; moving them to another thread is fine (CF
// reference counting is thread-safe), and Mac is not Sync.
unsafe impl Send for Mac {}

impl Drop for Mac {
    fn drop(&mut self) {
        for dk in &self.disks {
            if dk.obj != 0 {
                d::IOObjectRelease(dk.obj);
            }
        }
        if self.batt != 0 {
            d::IOObjectRelease(self.batt);
        }
        if self.agx != 0 {
            d::IOObjectRelease(self.agx);
        }
        for g in &self.ioacc_gpus {
            d::IOObjectRelease(g.obj);
        }
        if let Some(tok) = self.thermal_token {
            // SAFETY: tok came from notify_register_check.
            unsafe { d::notify_cancel(tok) };
        }
        // SAFETY: host came from mach_host_self (one send right per call).
        unsafe { d::mach_port_deallocate(d::mach_task_self(), self.host) };
    }
}

impl Mac {
    /// macOS uses Apple AGX user clients rather than NVML.
    pub fn nvml(&self) -> Option<&super::nvml::Nvml> {
        None
    }

    pub fn new(reg: &mut Registry) -> io::Result<Mac> {
        let page = d::sysctl_int::<u64>(c"hw.pagesize").unwrap_or(16384);
        let mem_total = d::sysctl_int::<u64>(c"hw.memsize").unwrap_or(0);
        let ncores = (d::sysctl_int::<u32>(c"hw.ncpu").unwrap_or(1) as usize).min(MAX_CORES);
        // On Apple Silicon the efficiency cores come first (0..n_e), followed
        // by super cores (n_e..n_e+n_s) on 3-tier chips (M6), then performance cores.
        let (n_e, n_s) = detect_perf_tiers(ncores);
        let cpu_name = d::sysctl_str(c"machdep.cpu.brand_string").unwrap_or_else(|| "Mac".into());
        let id = Ids {
            cpu: reg.add("cpu", 10),
            usr: reg.add("cpu.usr", 1),
            sys: reg.add("cpu.sys", 1),
            nice: reg.add("cpu.nice", 1),
            cpu_e: reg.add("cpu.e", 1),
            cpu_p: reg.add("cpu.p", 1),
            cpu_s: None,
            load1: reg.add("load1", 100),
            load5: reg.add("load5", 100),
            load15: reg.add("load15", 100),
            mtotal: reg.add("mem.total", 1),
            mavail: reg.add("mem.avail", 1),
            mused: reg.add("mem.used", 1),
            mcache: reg.add("mem.cache", 1),
            mapp: reg.add("mem.app", 1),
            mwired: reg.add("mem.wired", 1),
            mcomp: reg.add("mem.comp", 1),
            mfree: reg.add("mem.free", 1),
            swtotal: reg.add("swap.total", 1),
            swused: reg.add("swap.used", 1),
            swin: reg.add("swap.in", 1),
            swout: reg.add("swap.out", 1),
            majflt: reg.add("majflt", 1),
            procs: reg.add("procs", 1),
            power: [reg.add("p.cpu", 10), reg.add("p.gpu", 10), reg.add("p.ane", 10), reg.add("p.dram", 10), 0],
            p_sys: reg.add("p.sys", 10),
            p_disp: reg.add("p.display", 10),
            gmem: reg.add("m0.mem", 1),
            gmemt: reg.add("m0.memt", 1),
            t: [0; 4],
            batt: 0,
            ac: 0,
            thermal: 0,
            cmax: 0,
            cbusy: 0,
            mpress: 0,
            dcmp: 0,
            mcorig: 0,
            mpress_pct: 0,
        };
        let mut id = id;
        id.power[4] = reg.add("m0.u", 1);
        id.t = [reg.add("t.cpu", 1), reg.add("m0.t", 1), reg.add("t.ssd", 1), reg.add("t.batt", 1)];
        id.batt = reg.add("batt", 1);
        id.ac = reg.add("ac", 1);
        id.thermal = reg.add("thermal", 1);
        let core_ids = (0..ncores).map(|i| reg.add(&format!("c.{i}"), 1)).collect();
        id.cmax = reg.add("cpu.max", 10);
        id.cbusy = reg.add("cpu.nbusy", 1);
        id.mpress = reg.add("mem.press", 1);
        id.dcmp = reg.add("mem.dcmp", 1);
        id.mcorig = reg.add("mem.comp.orig", 1);
        id.mpress_pct = reg.add("mem.press.pct", 1);
        if n_s > 0 {
            id.cpu_s = Some(reg.add("cpu.s", 1));
        }
        let k = Keys {
            stats: d::cfstr("Statistics"),
            bytes_r: d::cfstr("Bytes (Read)"),
            bytes_w: d::cfstr("Bytes (Write)"),
            ops_r: d::cfstr("Operations (Read)"),
            ops_w: d::cfstr("Operations (Write)"),
            time_r: d::cfstr("Total Time (Read)"),
            time_w: d::cfstr("Total Time (Write)"),
            bsd: d::cfstr("BSD Name"),
            telemetry: d::cfstr("PowerTelemetryData"),
            sys_load: d::cfstr("SystemLoad"),
            power_in: d::cfstr("SystemPowerIn"),
            eff_loss: d::cfstr("AdapterEfficiencyLoss"),
            wall_est: d::cfstr("WallEnergyEstimate"),
            cur_cap: d::cfstr("CurrentCapacity"),
            max_cap: d::cfstr("MaxCapacity"),
            ext: d::cfstr("ExternalConnected"),
            channels: d::cfstr("IOReportChannels"),
            product: d::cfstr("Product"),
            protocol: d::cfstr("Protocol Characteristics"),
            interconnect: d::cfstr("Physical Interconnect"),
        };
        let mut m = Mac {
            host: d::mach_host_self(),
            page,
            ncores,
            n_e,
            n_s,
            cpu_name,
            prev: [[0; 4]; MAX_CORES],
            prev_len: 0,
            prev_vm: None,
            prev_ns: 0,
            mem_total,
            nets: Vec::new(),
            disks: Vec::new(),
            ifbuf: Vec::new(),
            last_scan: mono_ns(),
            last_slow: 0,
            last_rate: 0,
            last_procs: 0,
            oid_mpress: d::SysctlOid::resolve(c"kern.memorystatus_vm_pressure_level"),
            oid_mpress_pct: d::SysctlOid::resolve(c"kern.memorystatus_level"),
            oid_swap: d::SysctlOid::resolve(c"vm.swapusage"),
            ior: None,
            ior_intr: None,
            procs_threads_id: None,
            power_last: [None; 5],
            cpu_mhz_id: None,
            cpu_mhz_last: None,
            cpu_e_mhz_id: None,
            cpu_e_mhz_last: None,
            cpu_p_mhz_id: None,
            cpu_p_mhz_last: None,
            cpu_s_mhz_id: None,
            cpu_s_mhz_last: None,
            gpu_clk_id: None,
            gpu_clk_last: None,
            ane_u_id: None,
            ane_u_last: None,
            media_enc_id: None,
            media_enc_last: None,
            media_dec_id: None,
            media_dec_last: None,
            mem_bw_id: None,
            mem_bw_last: None,
            helper_power: crate::macos_helper::PowerPoller::default_path(),
            temps: None,
            temp_last: [None; 4],
            core_temp_ids: Vec::new(),
            core_temp_last: Vec::new(),
            batt: 0,
            has_batt: false,
            fs: Fs::default(),
            smc: None,
            smc_sys: None,
            smc_disp_key: 0,
            smc_disp: None,
            p_disp_ns: 0,
            p_disp_last: None,
            smc_cpu_temp: Vec::new(),
            smc_core_temp: Vec::new(),
            smc_gpu_temp: Vec::new(),
            hid_has_mtr: [false; 2],
            agx: 0,
            gpu_cores: None,
            ioacc_gpus: Vec::new(),
            gmem_ns: 0,
            gmem_last: None,
            k_perf: d::cfstr("PerformanceStatistics"),
            k_gin: d::cfstr("In use system memory"),
            k_galloc: d::cfstr("Alloc system memory"),
            thermal_token: None,
            thermal_last: None,
            k,
            id,
            core_ids,
            prof: Prof::new(PROF_NAMES, thread_cpu_ns),
            sc_tried: false,
            sc: None,
            fan_info: Vec::new(),
            fan_tg_info: Vec::new(),
            fan_ids: Vec::new(),
            fan_max: Vec::new(),
            fan_last: Vec::new(),
            fan_tg_last: Vec::new(),
            bt_batts: Vec::new(),
            tcp_ids: None,
            tcp_prev: None,
            tcp_from_helper: false,
            tcp_retrans_held: None,
            batt_w_id: None,
            batt_w_last: None,
            batt_pct_last: None,
            ac_last: None,
            batt_min_id: None,
            batt_min_last: None,
            p_in_id: None,
            p_in_last: None,
            psu_loss_last: None,
            smc_list: Vec::new(),
            smc_scan: SmcScan::NotAsked,
            truncated: Vec::new(),
            smc_temps_ns: 0,
            smc_tcur: 0,
            smc_rcur: 0,
            bk: BattKeys {
                voltage: d::cfstr("Voltage"),
                amperage: d::cfstr("Amperage"),
                cycles: d::cfstr("CycleCount"),
                design_cycles: d::cfstr("DesignCycleCount9C"),
                to_empty: d::cfstr("AvgTimeToEmpty"),
                to_full: d::cfstr("AvgTimeToFull"),
                charging: d::cfstr("IsCharging"),
                full: d::cfstr("FullyCharged"),
                data: d::cfstr("BatteryData"),
                design_cap: d::cfstr("DesignCapacity"),
                raw_max: d::cfstr("AppleRawMaxCapacity"),
                nominal: d::cfstr("NominalChargeCapacity"),
                adapter: d::cfstr("AdapterDetails"),
                watts: d::cfstr("Watts"),
                temp: d::cfstr("Temperature"),
            },
            wifi: crate::macos_helper::WifiPoller::default_path(),
            last_helper_info: (false, false, false),
            cw_tried: false,
            cw: None,
            wifi_ids: None,
            wifi_last: [None; 3],
            wifi_cca_id: None,
            wifi_cca_last: None,
            wifi_channel: String::new(),
            storage_health: super::storage_health::StorageHealth::default(),
        };
        let dvfs = read_dvfs_tables();
        let has_cpu_dvfs = !dvfs.ecpu.is_empty() || !dvfs.pcpu.is_empty();
        let has_gpu_dvfs = !dvfs.gpu.is_empty();
        m.ior = m.init_ioreport(dvfs);
        if let Some(ior) = &m.ior {
            if has_cpu_dvfs {
                m.cpu_mhz_id = Some(reg.add("cpu.mhz", 1));
            }
            if has_gpu_dvfs {
                m.gpu_clk_id = Some(reg.add("m0.clk", 1));
            }
            if ior.has_cpu_e_dvfs && !ior.dvfs.ecpu.is_empty() {
                m.cpu_e_mhz_id = Some(reg.add("cpu.e.mhz", 1));
            }
            if ior.has_cpu_p_dvfs && !ior.dvfs.pcpu.is_empty() {
                m.cpu_p_mhz_id = Some(reg.add("cpu.p.mhz", 1));
            }
            if ior.has_cpu_s_dvfs && !ior.dvfs.pcpu.is_empty() {
                m.cpu_s_mhz_id = Some(reg.add("cpu.s.mhz", 1));
            }
            if ior.has_ane_dev {
                m.ane_u_id = Some(reg.add("ane.u", 1));
            }
            if ior.has_media_enc {
                m.media_enc_id = Some(reg.add("media.enc", 1));
            }
            if ior.has_media_dec {
                m.media_dec_id = Some(reg.add("media.dec", 1));
            }
            if ior.has_mem_bw {
                m.mem_bw_id = Some(reg.add("mem.bw", 10));
            }
        }
        if let Some(r) = m.ior.as_ref().map(|ior| ior.r).or_else(d::IOReport::load) {
            m.ior_intr = m.init_ioreport_intr(r, reg);
        }
        m.temps = m.init_temps(reg);
        // SAFETY: literal class name; the matching dictionary is consumed by the call.
        m.batt = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"AppleSmartBattery".as_ptr())) };
        if m.batt != 0 {
            // Desktop Macs (Mac mini / Studio) expose AppleSmartBattery for
            // PowerTelemetryData with BatteryInstalled = false and MaxCapacity = 0.
            let k_inst = d::cfstr("BatteryInstalled");
            m.has_batt = match d::io_property(m.batt, &k_inst).and_then(|p| d::to_i64(p.ptr())) {
                Some(v) => v != 0,
                None => d::io_property(m.batt, &m.k.max_cap).and_then(|p| d::to_i64(p.ptr())).is_some_and(|v| v > 0),
            };
            if !m.has_batt
                && let Some(t) = d::io_property(m.batt, &m.k.telemetry)
            {
                m.psu_loss_last = telemetry_uwh_watts(d::dict_i64(t.ptr(), &m.k.eff_loss));
            }
        }
        m.init_smc(reg);
        if m.has_batt {
            m.batt_w_id = Some(reg.add("batt.w", 10));
        }
        if m.batt != 0 {
            m.p_in_id = Some(reg.add("p.in", 10));
        }
        m.init_fans(reg);
        // SAFETY: literal class name; the matching dictionary is consumed by the call.
        m.agx = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"AGXAccelerator".as_ptr())) };
        if m.agx != 0 {
            let k_gc = d::cfstr("gpu-core-count");
            m.gpu_cores = d::io_property(m.agx, &k_gc).and_then(|p| d::to_i64(p.ptr())).filter(|&c| c > 0 && c <= 256).map(|c| c as u32);
        }
        if m.ior.is_none() && m.agx == 0 {
            m.init_ioacc_gpus(reg);
        }
        let mut tok: c_int = 0;
        // SAFETY: literal notification name; tok is a valid out-pointer.
        if unsafe { d::notify_register_check(c"com.apple.system.thermalpressurelevel".as_ptr(), &mut tok) } == 0 {
            m.thermal_token = Some(tok);
        }
        m.scan(reg);
        Ok(m)
    }

    // ------------------------------------------------------------ setup

    fn init_ioreport_intr(&self, r: d::IOReport, reg: &mut Registry) -> Option<IorIntr> {
        let g = d::cfstr("Interrupt Statistics (by index)");
        // SAFETY: CFString argument; result is +1 (Copy rule).
        let ch0 = Cf::new(unsafe { (r.copy_channels_in_group)(g.ptr(), std::ptr::null(), 0, 0, 0) })?;
        let arr0 = d::dict_get(ch0.ptr(), &self.k.channels);
        if arr0.is_null() {
            return None;
        }
        // SAFETY: ch0 is a CFDictionary; the copy is +1.
        let ch = Cf::new(unsafe { d::CFDictionaryCreateMutableCopy(std::ptr::null(), 0, ch0.ptr()) })?;
        // SAFETY: kCFTypeArrayCallBacks is the CF-provided callbacks struct; result is +1.
        let keep = Cf::new(unsafe { d::CFArrayCreateMutable(std::ptr::null(), 0, &d::kCFTypeArrayCallBacks) })?;
        let mut nbuf = [0u8; 256];
        let mut kept = 0usize;
        d::for_each_array_item(arr0, |it| {
            // SAFETY: `it` is a channel dictionary from `arr0` (borrowed).
            let name = d::to_str(unsafe { (r.channel_get_channel_name)(it) }, &mut nbuf);
            if is_first_level_intr_channel(name) {
                // SAFETY: `keep` is a mutable CFArray retaining its values.
                unsafe { d::CFArrayAppendValue(keep.ptr(), it) };
                kept += 1;
            }
        });
        if kept == 0 {
            return None;
        }
        // SAFETY: `ch` is a mutable CFDictionary with CFType callbacks.
        unsafe { d::CFDictionarySetValue(ch.ptr(), self.k.channels.ptr(), keep.ptr()) };
        let mut subbed: CFTypeRef = std::ptr::null();
        // SAFETY: ch is a channel dictionary; subbed is a valid out-pointer (+1 on success).
        let sub = unsafe { (r.create_subscription)(std::ptr::null(), ch.ptr(), &mut subbed, 0, std::ptr::null()) };
        let _subbed = Cf::new(subbed);
        if sub.is_null() {
            return None;
        }
        Some(IorIntr { r, sub, chans: ch, _subbed, prev: None, prev_ns: 0, items: Vec::new(), id: reg.add("intr", 1) })
    }

    fn init_ioreport(&self, dvfs: DvfsTables) -> Option<Ior> {
        let r = d::IOReport::load()?;
        let mut groups: Vec<(&str, Option<&str>)> = vec![
            ("Energy Model", None),
            ("GPU Stats", Some("GPU Performance States")),
            ("SoC Stats", Some("Device States")),
            ("AMC Stats", Some("Perf Counters")),
            ("PMP", Some("DCS BW")),
        ];
        if !dvfs.ecpu.is_empty() || !dvfs.pcpu.is_empty() {
            groups.push(("CPU Stats", Some("CPU Complex Performance States")));
            if self.n_s > 0 && !dvfs.pcpu.is_empty() {
                groups.push(("CPU Stats", Some("CPU Core Performance States")));
            }
        }
        let mut all: Option<Cf> = None;
        let merge_group = |all: &mut Option<Cf>, g: &str, sub: Option<&str>| {
            let (g, sub) = (d::cfstr(g), sub.map(d::cfstr));
            let subp = sub.as_ref().map_or(std::ptr::null(), Cf::ptr);
            // SAFETY: CFString arguments; the result is +1 (Copy rule).
            let Some(ch) = Cf::new(unsafe { (r.copy_channels_in_group)(g.ptr(), subp, 0, 0, 0) }) else { return };
            match all {
                // SAFETY: ch is a CFDictionary; the copy is +1.
                None => *all = Cf::new(unsafe { d::CFDictionaryCreateMutableCopy(std::ptr::null(), d::CFDictionaryGetCount(ch.ptr()), ch.ptr()) }),
                // SAFETY: both are IOReport channel dictionaries; `a` is mutable.
                Some(a) => unsafe { (r.merge_channels)(a.ptr(), ch.ptr(), std::ptr::null()) },
            }
        };
        for (g, sub) in groups {
            merge_group(&mut all, g, sub);
        }
        let mut all = all?;
        // Detect whether Energy Model exposes CPU / GPU / ANE energy directly (M1–M5),
        // and whether SoC Stats / Device States exposes video encode/decode (M2+).
        // On M6 (`pmgr2,arch`), Energy Model omits CPU Energy and ANE, so merge `PMP` / `Energy`
        // and enable `macos-helper` `R` polling. On M1-family SoCs where `SoC Stats` / `Device
        // States` is absent, merge `PMP` for `AVE*`/`AVD*` floor residency (`ane.u` stays
        // intentionally omitted on M1–M5 because `Cluster Power States / ANE0` only reflects
        // power-gate wake state, not compute utilization; see docs/PLATFORM-SUPPORT.md).
        let (mut has_em_cpu, mut has_em_gpu, mut has_em_ane) = (false, false, false);
        let (mut has_dev_enc, mut has_dev_dec) = (false, false);
        let (mut gbuf, mut sgbuf, mut nbuf) = ([0u8; 256], [0u8; 256], [0u8; 256]);
        let arr0 = d::dict_get(all.ptr(), &self.k.channels);
        if !arr0.is_null() {
            d::for_each_array_item(arr0, |it| {
                // SAFETY: it is an IOReport channel dictionary; Get rule (borrowed).
                let grp = d::to_str(unsafe { (r.channel_get_group)(it) }, &mut gbuf);
                // SAFETY: as above.
                let sgrp = d::to_str(unsafe { (r.channel_get_sub_group)(it) }, &mut sgbuf);
                // SAFETY: as above.
                let name = d::to_str(unsafe { (r.channel_get_channel_name)(it) }, &mut nbuf);
                if grp == "SoC Stats" && sgrp == "Device States" {
                    match classify_soc_device(name) {
                        Some(ChanKind::MediaEnc) => has_dev_enc = true,
                        Some(ChanKind::MediaDec) => has_dev_dec = true,
                        _ => {}
                    }
                    return;
                }
                if grp != "Energy Model" {
                    return;
                }
                if name == "CPU Energy" {
                    has_em_cpu = true;
                } else if name == "GPU Energy" || name == "GPU0" {
                    has_em_gpu = true;
                } else if name.starts_with("ANE") && !name.contains("DTL") {
                    has_em_ane = true;
                }
            });
        }
        let want_pmp_cpu = !has_em_cpu;
        let want_pmp_gpu = !has_em_gpu;
        let need_helper_power = !has_em_cpu || !has_em_ane;
        let want_pmp_enc = !has_dev_enc;
        let want_pmp_dec = !has_dev_dec;
        if want_pmp_enc || want_pmp_dec {
            let mut opt = Some(all);
            merge_group(&mut opt, "PMP", None);
            all = opt?;
        } else if want_pmp_cpu || want_pmp_gpu {
            let mut opt = Some(all);
            merge_group(&mut opt, "PMP", Some("Energy"));
            all = opt?;
        }
        // Subscribe only to the channels we read: sampling cost scales with
        // the channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
        // Always keep `PMP / DCS BW` alongside `AMC Stats / Perf Counters / DCS`
        // because M6 exposes `AMC Stats` in the catalog but silently rejects it
        // from unprivileged subscriptions (`sample_power` still prefers AMC when
        // it delivers bytes).
        // SAFETY: all is a CFDictionary; the copy is +1.
        let ch = Cf::new(unsafe { d::CFDictionaryCreateMutableCopy(std::ptr::null(), 0, all.ptr()) })?;
        let arr = d::dict_get(all.ptr(), &self.k.channels);
        if !arr.is_null() {
            // SAFETY: kCFTypeArrayCallBacks is the CF-provided callbacks struct; result is +1.
            let keep = Cf::new(unsafe { d::CFArrayCreateMutable(std::ptr::null(), 0, &d::kCFTypeArrayCallBacks) })?;
            d::for_each_array_item(arr, |it| {
                // SAFETY: it is an IOReport channel dictionary; Get rule (borrowed).
                let grp = d::to_str(unsafe { (r.channel_get_group)(it) }, &mut gbuf);
                // SAFETY: as above.
                let sgrp = d::to_str(unsafe { (r.channel_get_sub_group)(it) }, &mut sgbuf);
                // SAFETY: as above.
                let name = d::to_str(unsafe { (r.channel_get_channel_name)(it) }, &mut nbuf);
                let kind = classify_channel(grp, sgrp, name);
                let ok = match kind {
                    ChanKind::Skip => false,
                    ChanKind::PmpCpu => want_pmp_cpu,
                    ChanKind::PmpGpu => want_pmp_gpu,
                    ChanKind::PmpMediaEnc => want_pmp_enc,
                    ChanKind::PmpMediaDec => want_pmp_dec,
                    ChanKind::CpuDvfsS | ChanKind::CpuDvfsM => self.n_s > 0,
                    _ => true,
                };
                if ok {
                    // SAFETY: keep is a mutable CFArray retaining its values.
                    unsafe { d::CFArrayAppendValue(keep.ptr(), it) };
                }
            });
            // SAFETY: ch is a mutable CFDictionary with CFType callbacks.
            unsafe { d::CFDictionarySetValue(ch.ptr(), self.k.channels.ptr(), keep.ptr()) };
        }
        let mut subbed: CFTypeRef = std::ptr::null();
        // SAFETY: ch is a channel dictionary; subbed is a valid out-pointer (+1 on success).
        let sub = unsafe { (r.create_subscription)(std::ptr::null(), ch.ptr(), &mut subbed, 0, std::ptr::null()) };
        let _subbed = Cf::new(subbed);
        if sub.is_null() {
            return None;
        }
        // Derive capability flags from the channels the kernel actually subscribed
        // (omitting channels rejected unprivileged, e.g. `AMC Stats` on M6).
        let (mut has_cpu_e_dvfs, mut has_cpu_p_dvfs, mut has_cpu_s_dvfs) = (false, false, false);
        let (mut has_ane_dev, mut has_media_enc, mut has_media_dec, mut has_mem_bw) = (false, false, false, false);
        let sub_arr = _subbed.as_ref().map_or(std::ptr::null(), |s| d::dict_get(s.ptr(), &self.k.channels));
        let check_arr = if !sub_arr.is_null() { sub_arr } else { d::dict_get(ch.ptr(), &self.k.channels) };
        if !check_arr.is_null() {
            d::for_each_array_item(check_arr, |it| {
                // SAFETY: it is an IOReport channel dictionary; Get rule (borrowed).
                let grp = d::to_str(unsafe { (r.channel_get_group)(it) }, &mut gbuf);
                // SAFETY: as above.
                let sgrp = d::to_str(unsafe { (r.channel_get_sub_group)(it) }, &mut sgbuf);
                // SAFETY: as above.
                let name = d::to_str(unsafe { (r.channel_get_channel_name)(it) }, &mut nbuf);
                match classify_channel(grp, sgrp, name) {
                    ChanKind::CpuDvfsE => has_cpu_e_dvfs = true,
                    ChanKind::CpuDvfsP | ChanKind::CpuDvfsM => has_cpu_p_dvfs = true,
                    ChanKind::CpuDvfsS => has_cpu_s_dvfs = true,
                    ChanKind::AneDev => has_ane_dev = true,
                    ChanKind::MediaEnc | ChanKind::PmpMediaEnc => has_media_enc = true,
                    ChanKind::MediaDec | ChanKind::PmpMediaDec => has_media_dec = true,
                    ChanKind::PmpMemBw | ChanKind::AmcMemBw => has_mem_bw = true,
                    _ => {}
                }
            });
        }
        Some(Ior {
            r,
            sub,
            chans: ch,
            _subbed,
            prev: None,
            prev_ns: 0,
            items: Vec::new(),
            slots: Vec::new(),
            dvfs,
            need_helper_power,
            has_cpu_e_dvfs,
            has_cpu_p_dvfs,
            has_cpu_s_dvfs,
            has_ane_dev,
            has_media_enc,
            has_media_dec,
            has_mem_bw,
        })
    }

    fn init_temps(&mut self, reg: &mut Registry) -> Option<Temps> {
        let h = d::Hid::load()?;
        // SAFETY: default allocator; result is +1.
        let client = Cf::new(unsafe { (h.client_create)(std::ptr::null()) })?;
        // SAFETY: CF-provided callback structs; result is +1.
        let matching =
            Cf::new(unsafe { d::CFDictionaryCreateMutable(std::ptr::null(), 0, &d::kCFTypeDictionaryKeyCallBacks, &d::kCFTypeDictionaryValueCallBacks) })?;
        for (key, v) in [("PrimaryUsagePage", 0xff00i32), ("PrimaryUsage", 5)] {
            // SAFETY: v is a valid i32 for kCFNumberSInt32Type; result is +1.
            let n = Cf::new(unsafe { d::CFNumberCreate(std::ptr::null(), d::kCFNumberSInt32Type, &v as *const i32 as *const c_void) })?;
            let key = d::cfstr(key);
            // SAFETY: matching is a mutable CFDictionary that retains key and value.
            unsafe { d::CFDictionarySetValue(matching.ptr(), key.ptr(), n.ptr()) };
        }
        // SAFETY: client and matching are live CF objects.
        unsafe { (h.set_matching)(client.ptr(), matching.ptr()) };
        // SAFETY: client is live; result is +1.
        let services = Cf::new(unsafe { (h.copy_services)(client.ptr()) })?;
        // Keep a handful of sensors per kind: reading each one is an IPC.
        // M2+ eACC/pACC MTR sensors are deduplicated and sorted by (cluster, sensor)
        // so they map deterministically to per-core `t.c.N` while also feeding `t.cpu`.
        let mut named = Vec::new();
        d::for_each_array_item(services.ptr(), |s| {
            // SAFETY: s is an IOHIDServiceClient; result is +1.
            if let Some(p) = Cf::new(unsafe { (h.service_copy_property)(s, self.k.product.ptr()) }) {
                named.push((d::to_string(p.ptr()), s));
            }
        });
        let HidTempSet { mtr_e, mtr_p, mut list, hid_has_mtr } = classify_hid_services(named);
        self.hid_has_mtr = hid_has_mtr;
        let mut cpu_count = list.iter().filter(|(_, k)| *k == TempKind::Cpu).count();
        let (e_cpus, p_cpus) = map_core_sensors(mtr_e.len(), mtr_p.len(), self.n_e, self.ncores);
        let mut mtr_cores = Vec::new();
        for (cpu, &(_, svc)) in e_cpus.iter().zip(&mtr_e).chain(p_cpus.iter().zip(&mtr_p)) {
            let slot = self.core_temp_ids.len();
            self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
            self.core_temp_last.push(None);
            mtr_cores.push((svc, slot));
        }
        // Any excess MTR sensors beyond core count still feed `t.cpu` max.
        for &(_, svc) in mtr_e.iter().skip(e_cpus.len()).chain(mtr_p.iter().skip(p_cpus.len())) {
            if cpu_count >= 6 || list.len() == MAX_TEMPS {
                break;
            }
            cpu_count += 1;
            list.push((svc, TempKind::Cpu));
        }
        Some(Temps { h, _client: client, _services: services, list, mtr_cores })
    }

    /// Discover interfaces, disks, and Bluetooth HID peripherals (startup and every 60 s).
    fn scan(&mut self, reg: &mut Registry) {
        self.scan_nets(reg);
        self.scan_disks(reg);
        self.bt_batts = d::read_bt_batteries();
    }

    fn scan_nets(&mut self, reg: &mut Registry) {
        // interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
        let mut wifi = Vec::new();
        let mut ether = Vec::new();
        if !self.sc_tried {
            self.sc_tried = true;
            self.sc = d::Sc::load();
        }
        if let Some(sc) = self.sc
            // SAFETY: no arguments; result is +1.
            && let Some(all) = Cf::new(unsafe { (sc.copy_all)() })
        {
            let (mut bbuf, mut tbuf) = ([0u8; 256], [0u8; 256]);
            d::for_each_array_item(all.ptr(), |ifc| {
                // SAFETY: ifc is an SCNetworkInterface; both getters follow the Get rule.
                let (bsd, ty) = unsafe { (d::to_str((sc.get_bsd_name)(ifc), &mut bbuf), d::to_str((sc.get_type)(ifc), &mut tbuf)) };
                if bsd.is_empty() {
                    return;
                }
                if ty == "IEEE80211" && wifi.len() < MAX_NETS {
                    wifi.push(bsd.to_owned());
                } else if ty == "Ethernet" && ether.len() < MAX_NETS {
                    ether.push(bsd.to_owned());
                }
            });
        }
        let (ts_name, tunnels) = tunnels();
        for n in &mut self.nets {
            n.seen = false;
        }
        let mut vpns = self.nets.iter().filter(|n| n.kind == "vpn").count();
        let mut full = None;
        d::for_each_if_mib(&mut self.ifbuf, |e| {
            // only interfaces that are up and have carried traffic
            if e.flags & 1 == 0 || (e.ibytes == 0 && e.obytes == 0) {
                return;
            }
            let Ok(name) = std::str::from_utf8(e.name) else { return };
            let kind = if ts_name.as_deref() == Some(name) {
                "tailscale"
            } else if wifi.iter().any(|w| w == name) {
                "wifi"
            } else if ether.iter().any(|w| w == name) {
                "ether"
            } else if tunnels.iter().any(|t| t == name) {
                "vpn"
            } else {
                return;
            };
            let Some(index) = d::name_to_index(e.name) else { return };
            if let Some(n) = self.nets.iter_mut().find(|n| n.name == name) {
                n.seen = true;
                n.index = index;
                // a utunN goes from one VPN program to another
                n.kind = kind;
                return;
            }
            if self.nets.len() == MAX_NETS || (kind == "vpn" && vpns == MAX_VPNS) {
                full = Some(if kind == "vpn" { MAX_VPNS } else { MAX_NETS });
                return;
            }
            vpns += usize::from(kind == "vpn");
            let ids = super::net_ids(reg, name);
            let detail = matches!(kind, "ether" | "wifi").then(|| MAC_NET_DETAIL.map(|k| reg.add(&format!("n.{name}.{k}"), 100)));
            self.nets.push(Net { name: name.to_owned(), kind, index, ids, prev: None, detail, prev_detail: None, err_held: [None; 3], seen: true });
        });
        if let Some(max) = full {
            self.truncate("interfaces", max);
        }
    }

    /// Note, and log the first time, that only `max` of something are recorded.
    fn truncate(&mut self, what: &'static str, max: usize) {
        if !self.truncated.contains(&what) {
            crate::elog!("this machine has more {what} than the {max} bedside records; the rest are left out");
            self.truncated.push(what);
        }
    }

    fn scan_disks(&mut self, reg: &mut Registry) {
        let mut iter: io_object_t = 0;
        // SAFETY: literal class name; matching dict consumed; iter is a valid out-pointer.
        if unsafe { d::IOServiceGetMatchingServices(0, d::IOServiceMatching(c"IOBlockStorageDriver".as_ptr()), &mut iter) } != 0 {
            return;
        }
        for dk in &mut self.disks {
            dk.seen = false;
        }
        loop {
            let obj = d::IOIteratorNext(iter);
            if obj == 0 {
                break;
            }
            let mut child: io_object_t = 0;
            let mut nm = String::new();
            // SAFETY: obj is a live registry entry; child is a valid out-pointer.
            if unsafe { d::IORegistryEntryGetChildEntry(obj, c"IOService".as_ptr(), &mut child) } == 0 {
                if let Some(p) = d::io_property(child, &self.k.bsd) {
                    nm = d::to_string(p.ptr());
                }
                d::IOObjectRelease(child);
            }
            if nm.is_empty() {
                d::IOObjectRelease(obj);
                continue;
            }
            // rescans (every 60 s) add disks attached since: external drives
            if let Some(i) = self.disks.iter().position(|dk| dk.name == nm) {
                if self.disks[i].obj != 0 && d::IOObjectIsEqualTo(self.disks[i].obj, obj) != 0 {
                    self.disks[i].seen = true;
                    d::IOObjectRelease(obj);
                } else if self.is_virtual(obj) {
                    d::IOObjectRelease(obj);
                } else {
                    // that disk went away and another took its name: keep the series
                    let dk = &mut self.disks[i];
                    if dk.obj != 0 {
                        d::IOObjectRelease(dk.obj);
                    }
                    dk.obj = obj;
                    dk.prev = None;
                    dk.prev_io = None;
                    dk.seen = true;
                }
                continue;
            }
            // physical disks only: skip disk images ("Virtual Interface") and idle readers
            if self.is_virtual(obj) || !self.disk_has_io(obj) {
                d::IOObjectRelease(obj);
                continue;
            }
            if self.disks.len() == MAX_DISKS {
                d::IOObjectRelease(obj);
                self.truncate("disks", MAX_DISKS);
                continue;
            }
            let ids = super::disk_ids(reg, &nm);
            let io_ids = [("rio", 10), ("wio", 10), ("await", 100)].map(|(k, scale)| reg.add(&format!("d.{nm}.{k}"), scale));
            self.disks.push(Disk { name: nm, obj, ids, io_ids, prev: None, prev_io: None, seen: true });
        }
        d::IOObjectRelease(iter);
        // Release handles for disconnected external disks so sample_disk skips them.
        for dk in &mut self.disks {
            if !dk.seen && dk.obj != 0 {
                d::IOObjectRelease(dk.obj);
                dk.obj = 0;
                dk.prev = None;
                dk.prev_io = None;
            }
        }
    }

    fn is_virtual(&self, obj: io_object_t) -> bool {
        // SAFETY: obj is live; plane literal; key is a CFString; result is +1.
        // Options 3 = kIORegistryIterateRecursively | kIORegistryIterateParents.
        let pc = unsafe { d::IORegistryEntrySearchCFProperty(obj, c"IOService".as_ptr(), self.k.protocol.ptr(), std::ptr::null(), 3) };
        let Some(pc) = Cf::new(pc) else { return false };
        d::to_str(d::dict_get(pc.ptr(), &self.k.interconnect), &mut [0; 256]) == "Virtual Interface"
    }

    fn disk_has_io(&self, obj: io_object_t) -> bool {
        self.disk_stats(obj).is_some_and(|st| st[0] + st[1] > 0)
    }

    fn disk_stats(&self, obj: io_object_t) -> Option<[u64; 5]> {
        let p = d::io_property(obj, &self.k.stats)?;
        if d::type_of(p.ptr()) != d::CFDictionaryGetTypeID() {
            return None;
        }
        // SAFETY: p.ptr() is a verified CFDictionary.
        let get = |k: &Cf| unsafe { d::dict_i64_raw(p.ptr(), k) }.unwrap_or(0).max(0) as u64;
        Some([get(&self.k.bytes_r), get(&self.k.bytes_w), get(&self.k.time_r) + get(&self.k.time_w), get(&self.k.ops_r), get(&self.k.ops_w)])
    }

    // ------------------------------------------------------------ sampling

    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample) {
        let now_ns = mono_ns();
        let dt = if self.prev_ns > 0 { (now_ns - self.prev_ns) as f64 / 1e9 } else { 0.0 };
        self.prev_ns = now_ns;
        let mut pt = self.prof.start();
        if now_ns - self.last_scan > 60 * SEC {
            self.last_scan = now_ns;
            self.scan(reg);
        }
        self.prof.mark(0, &mut pt);
        self.sample_cpu(s);
        let mut la = [0f64; 3];
        // SAFETY: la holds 3 doubles.
        if unsafe { libc::getloadavg(la.as_mut_ptr(), 3) } == 3 {
            s.set_f(self.id.load1, 100, la[0]);
            s.set_f(self.id.load5, 100, la[1]);
            s.set_f(self.id.load15, 100, la[2]);
        }
        let rate = if self.last_rate == 0 || now_ns.saturating_sub(self.last_rate) >= 30 * SEC {
            let wide = if self.last_rate > 0 { (now_ns - self.last_rate) as f64 / 1e9 } else { 0.0 };
            self.last_rate = now_ns;
            Some(wide)
        } else {
            None
        };
        self.prof.mark(1, &mut pt);
        self.sample_mem(s, dt);
        self.prof.mark(2, &mut pt);
        self.sample_net(s, dt, rate);
        self.sample_tcp(reg, s, now_ns, rate);
        if rate.is_some() {
            self.sample_intr(s, now_ns);
        }
        self.prof.mark(3, &mut pt);
        self.sample_disk(s, dt, rate);
        self.fs.sample(reg, s, now_ns);
        self.storage_health.sample_with(reg, s, now_ns, |_| d::read_nvme_smart().into_iter().map(|sh| (sh, false)).collect());
        self.prof.mark(4, &mut pt);
        // IOReport sampling costs ~4.5 ms of CPU (mostly inside the Energy
        // Model driver), so it runs every 4 s; counters are cumulative, so
        // energy stays exact and the held power is the 4 s average.
        if let Some(ior) = &self.ior
            && (ior.prev_ns == 0 || now_ns - ior.prev_ns >= IOR_EVERY_NS)
        {
            self.sample_power(now_ns);
        }
        for (i, v) in self.power_last.iter().enumerate() {
            if let Some(w) = v {
                s.set_f(self.id.power[i], if i == 4 { 1 } else { 10 }, *w);
            }
        }
        if let (Some(id), Some(mhz)) = (self.cpu_mhz_id, self.cpu_mhz_last) {
            s.set_f(id, 1, super::parse::quantize_mhz(mhz));
        }
        if let (Some(id), Some(mhz)) = (self.cpu_e_mhz_id, self.cpu_e_mhz_last) {
            s.set_f(id, 1, super::parse::quantize_mhz(mhz));
        }
        if let (Some(id), Some(mhz)) = (self.cpu_p_mhz_id, self.cpu_p_mhz_last) {
            s.set_f(id, 1, super::parse::quantize_mhz(mhz));
        }
        if let (Some(id), Some(mhz)) = (self.cpu_s_mhz_id, self.cpu_s_mhz_last) {
            s.set_f(id, 1, super::parse::quantize_mhz(mhz));
        }
        if let (Some(id), Some(clk)) = (self.gpu_clk_id, self.gpu_clk_last) {
            s.set_f(id, 1, super::parse::quantize_mhz(clk));
        }
        if let (Some(id), Some(u)) = (self.ane_u_id, self.ane_u_last) {
            s.set_f(id, 1, u);
        }
        if let (Some(id), Some(u)) = (self.media_enc_id, self.media_enc_last) {
            s.set_f(id, 1, u);
        }
        if let (Some(id), Some(u)) = (self.media_dec_id, self.media_dec_last) {
            s.set_f(id, 1, u);
        }
        if let (Some(id), Some(bw)) = (self.mem_bw_id, self.mem_bw_last) {
            s.set_f(id, 10, bw);
        }
        self.prof.mark(5, &mut pt);
        // SMC first: the battery's SystemLoad is the fallback when PSTR is
        // missing or fails to read this sample
        let sys_from_smc = self.sample_smc(s, now_ns);
        self.sample_battery(s, sys_from_smc);
        self.sample_gpu_mem(s, now_ns);
        self.sample_ioacc_gpus(s);
        self.prof.mark(6, &mut pt);
        if self.last_slow == 0 || now_ns - self.last_slow >= 10 * SEC {
            self.last_slow = now_ns;
            self.read_temps();
            self.read_fans();
            self.read_battery_slow(reg);
            self.read_wifi_slow(reg);
        }
        if let Some(ids) = self.wifi_ids {
            if let Some(v) = self.wifi_last[0] {
                s.set(ids[0], v.round() as i64);
            }
            if let Some(v) = self.wifi_last[1] {
                s.set(ids[1], v.round() as i64);
            }
            if let Some(v) = self.wifi_last[2] {
                s.set_f(ids[2], 10, super::parse::quantize_wifi_rate(v));
            }
        }
        if let (Some(id), Some(cca)) = (self.wifi_cca_id, self.wifi_cca_last) {
            s.set(id, cca.round() as i64);
        }
        if let Some(pct) = self.batt_pct_last {
            s.set_f(self.id.batt, 1, pct);
        }
        if let Some(e) = self.ac_last {
            s.set(self.id.ac, e);
        }
        if let (Some(id), Some(m)) = (self.batt_min_id, self.batt_min_last) {
            s.set(id, m.round() as i64);
        }
        for (k, v) in self.fan_last.iter().enumerate() {
            if let Some(v) = v {
                s.set_f(self.fan_ids[k], 1, *v);
            }
        }
        if let Some(bid) = self.batt_w_id
            && let Some(w) = self.batt_w_last
        {
            s.set_f(bid, 10, w);
        }
        if let Some(id) = self.p_in_id
            && let Some(w) = self.p_in_last
        {
            s.set_f(id, 10, w);
        }
        for (i, t) in self.temp_last.iter().enumerate() {
            if let Some(v) = t {
                s.set(self.id.t[i], v.round() as i64);
            }
        }
        for (&id, &t) in self.core_temp_ids.iter().zip(&self.core_temp_last) {
            if let Some(v) = t {
                s.set(id, v.round() as i64);
            }
        }
        self.prof.mark(7, &mut pt);
        self.sample_thermal(s);
        self.prof.mark(8, &mut pt);
        if self.last_procs == 0 || now_ns - self.last_procs >= 30 * SEC {
            self.last_procs = now_ns;
            self.scan_procs(reg, s);
        }
        self.prof.mark(9, &mut pt);
    }

    fn sample_cpu(&mut self, s: &mut Sample) {
        let mut ncpu: d::natural_t = 0;
        let mut info: *mut c_int = std::ptr::null_mut();
        let mut cnt: c_uint = 0;
        // SAFETY: all three are valid out-pointers.
        if unsafe { d::host_processor_info(self.host, d::PROCESSOR_CPU_LOAD_INFO, &mut ncpu, &mut info, &mut cnt) } != 0 || info.is_null() {
            return;
        }
        let n = (ncpu as usize).min(self.ncores);
        // SAFETY: the kernel returned `cnt` ints (4 per CPU, n <= ncpu) at `info`.
        let ticks = unsafe { std::slice::from_raw_parts(info as *const u32, cnt as usize) };
        let count = n.min(ticks.len() / 4);
        let have_prev = self.prev_len == count;
        let mut tot = [0u64; 4]; // user, system, idle, nice
        let mut grp = [[0f64; 2]; 3]; // [e/p/s][busy, total]
        let mut busy_pct = [0f64; MAX_CORES];
        let mut nb = 0;
        for i in 0..count {
            let base = i * 4;
            let c = [ticks[base], ticks[base + 1], ticks[base + 2], ticks[base + 3]];
            if have_prev {
                let p = self.prev[i];
                // u32 counters wrap
                let dl: [u64; 4] = std::array::from_fn(|k| c[k].wrapping_sub(p[k]) as u64);
                let all: u64 = dl[0] + dl[1] + dl[2] + dl[3];
                for k in 0..4 {
                    tot[k] += dl[k];
                }
                if all > 0 {
                    let busy = all - dl[2];
                    busy_pct[nb] = 100.0 * busy as f64 / all as f64;
                    s.set_f(self.core_ids[i], 1, busy_pct[nb]);
                    nb += 1;
                    let g = if i < self.n_e {
                        0
                    } else if self.n_s > 0 && i < self.n_e + self.n_s {
                        2
                    } else {
                        1
                    };
                    grp[g][0] += busy as f64;
                    grp[g][1] += all as f64;
                }
            }
            self.prev[i] = c;
        }
        // SAFETY: the array was vm_allocate'd for us; `ticks` is not used after this.
        unsafe { d::vm_deallocate(d::mach_task_self(), info as usize, cnt as usize * size_of::<c_int>()) };
        self.prev_len = count;
        if have_prev {
            let all: u64 = tot[0] + tot[1] + tot[2] + tot[3];
            if all > 0 {
                let f = 100.0 / all as f64;
                s.set_f(self.id.cpu, 10, (all - tot[2]) as f64 * f);
                s.set_f(self.id.usr, 1, tot[0] as f64 * f);
                s.set_f(self.id.sys, 1, tot[1] as f64 * f);
                s.set_f(self.id.nice, 1, tot[3] as f64 * f);
            }
            if let Some((mx, n)) = crate::collect::parse::core_summary(busy_pct[..nb].iter().copied()) {
                s.set_f(self.id.cmax, 10, mx);
                s.set(self.id.cbusy, n);
            }
            if self.n_e > 0 && grp[0][1] > 0.0 {
                s.set_f(self.id.cpu_e, 1, 100.0 * grp[0][0] / grp[0][1]);
            }
            if self.n_e > 0 && grp[1][1] > 0.0 {
                s.set_f(self.id.cpu_p, 1, 100.0 * grp[1][0] / grp[1][1]);
            }
            if let Some(id_s) = self.id.cpu_s
                && grp[2][1] > 0.0
            {
                s.set_f(id_s, 1, 100.0 * grp[2][0] / grp[2][1]);
            }
        }
    }

    fn sample_mem(&mut self, s: &mut Sample, dt: f64) {
        let mut vm = d::VmStats64::default();
        let mut cnt = (size_of::<d::VmStats64>() / size_of::<c_int>()) as c_uint;
        // SAFETY: vm is a host_vm_info64 buffer of `cnt` integers.
        if unsafe { d::host_statistics64(self.host, d::HOST_VM_INFO64, &mut vm as *mut _ as *mut c_void, &mut cnt) } == 0 {
            let pg = self.page;
            let app = (vm.internal_page_count as u64).saturating_sub(vm.purgeable_count as u64) * pg;
            let wired = vm.wire_count as u64 * pg;
            let compressed = vm.compressor_page_count as u64 * pg;
            let used = app + wired + compressed;
            let cache = (vm.external_page_count as u64 + vm.purgeable_count as u64) * pg;
            s.set(self.id.mtotal, (self.mem_total >> 20) as i64);
            s.set(self.id.mused, (used >> 20) as i64);
            s.set(self.id.mavail, (self.mem_total.saturating_sub(used) >> 20) as i64);
            s.set(self.id.mcache, (cache >> 20) as i64);
            s.set(self.id.mapp, (app >> 20) as i64);
            s.set(self.id.mwired, (wired >> 20) as i64);
            s.set(self.id.mcomp, (compressed >> 20) as i64);
            s.set(self.id.mfree, (((vm.free_count as u64 + vm.speculative_count as u64) * pg) >> 20) as i64);
            // what the compressor holds, uncompressed
            s.set(self.id.mcorig, ((vm.total_uncompressed_pages_in_compressor * pg) >> 20) as i64);
            if let Some(p) = self.prev_vm
                && dt > 0.0
            {
                let rate = |a: u64, b: u64| sig(a.saturating_sub(b) as f64 / dt, 2);
                s.set_f(self.id.swin, 1, rate(vm.swapins, p.swapins));
                s.set_f(self.id.swout, 1, rate(vm.swapouts, p.swapouts));
                s.set_f(self.id.majflt, 1, rate(vm.pageins, p.pageins));
                s.set_f(self.id.dcmp, 1, rate(vm.decompressions, p.decompressions));
            }
            self.prev_vm = Some(vm);
        }
        if let Some(l) = self.oid_mpress.and_then(|o| o.read::<c_int>()).and_then(pressure_level) {
            s.set(self.id.mpress, l);
        }
        if let Some(p) = self.oid_mpress_pct.and_then(|o| o.read::<c_int>()).and_then(pressure_pct) {
            s.set(self.id.mpress_pct, p);
        }
        if let Some(xs) = self.oid_swap.and_then(|o| o.read::<d::XswUsage>()) {
            s.set(self.id.swtotal, (xs.total >> 20) as i64);
            s.set(self.id.swused, (xs.used >> 20) as i64);
        }
    }

    fn sample_net(&mut self, s: &mut Sample, dt: f64, rate: Option<f64>) {
        if self.nets.is_empty() {
            return;
        }
        // Query each tracked interface directly via IFMIB_IFDATA (180-byte
        // struct ifmibdata with true 64-bit byte, packet, error, and drop
        // counters; ~23x faster than NET_RT_IFLIST2 and verifies interface name).
        let mut buf = [0u8; d::IFMIB_SIZE];
        for n in self.nets.iter_mut().filter(|n| n.seen) {
            let entry = match d::if_mib_for(n.index, &mut buf) {
                Some(e) if e.name == n.name.as_bytes() => Some(e),
                _ => {
                    // Interface index may have changed between 60 s scans (e.g. VPN reconnect).
                    if let Some(idx) = d::name_to_index(n.name.as_bytes()) {
                        n.index = idx;
                        d::if_mib_for(idx, &mut buf).filter(|e| e.name == n.name.as_bytes())
                    } else {
                        None
                    }
                }
            };
            if let Some(e) = entry {
                super::set_net(s, &n.ids, &mut n.prev, e.ibytes, e.obytes, dt);
                if let Some(ids) = n.detail {
                    if let Some(wide) = rate {
                        let cur = [e.ipackets, e.opackets, e.ierrors, e.oerrors, e.iqdrops];
                        if let Some(p) = n.prev_detail.replace(cur)
                            && wide > 0.0
                        {
                            for k in 0..5 {
                                let v = slow_rate(cur[k].saturating_sub(p[k]), wide);
                                if k < 2 {
                                    s.set_f(ids[k], 100, v);
                                } else {
                                    n.err_held[k - 2] = Some(v);
                                }
                            }
                        }
                    }
                    for k in 0..3 {
                        if let Some(v) = n.err_held[k] {
                            s.set_f(ids[k + 2], 100, v);
                        }
                    }
                }
            } else {
                // Missed IFMIB read: clear byte baseline immediately and, on a
                // 30 s rate tick, clear detail baseline + held error/drop rates
                // so recovery does not divide multi-interval growth by one tick.
                n.prev = None;
                if rate.is_some() {
                    n.prev_detail = None;
                    n.err_held = [None; 3];
                }
            }
        }
    }

    fn sample_tcp(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64, rate: Option<f64>) {
        if rate.is_some() {
            let reading = match self.wifi.latest_tcp() {
                Some((cap_ns, t)) => Some((true, cap_ns, d::TcpStats { estab: t.estab, retrans: t.retrans, active: t.active, passive: t.passive })),
                None => d::read_tcp_stats().map(|t| (false, now_ns, t)),
            };
            if let Some((estab, rates)) = advance_tcp_rates(&mut self.tcp_prev, &mut self.tcp_from_helper, &mut self.tcp_retrans_held, reading) {
                let ids = *self
                    .tcp_ids
                    .get_or_insert_with(|| [reg.add("tcp.estab", 1), reg.add("tcp.retrans", 100), reg.add("tcp.active", 100), reg.add("tcp.passive", 100)]);
                s.set(ids[0], estab as i64);
                if let Some((active, passive)) = rates {
                    s.set_f(ids[2], 100, active);
                    s.set_f(ids[3], 100, passive);
                }
            }
        }
        if let (Some(ids), Some(r)) = (self.tcp_ids, self.tcp_retrans_held) {
            s.set_f(ids[1], 100, r);
        }
    }

    fn sample_disk(&mut self, s: &mut Sample, dt: f64, rate: Option<f64>) {
        for i in 0..self.disks.len() {
            let obj = self.disks[i].obj;
            if obj == 0 {
                continue;
            }
            let Some(cur) = self.disk_stats(obj) else {
                let dk = &mut self.disks[i];
                dk.prev = None;
                if rate.is_some() {
                    dk.prev_io = None;
                }
                continue;
            };
            let dk = &mut self.disks[i];
            if let Some(p) = dk.prev
                && dt > 0.0
            {
                s.set_f(dk.ids[0], 1, kib_per_s(cur[0].saturating_sub(p[0]), dt));
                s.set_f(dk.ids[1], 1, kib_per_s(cur[1].saturating_sub(p[1]), dt));
                s.set_f(dk.ids[2], 1, (cur[2].saturating_sub(p[2]) as f64 / 1e7 / dt).min(100.0));
            }
            dk.prev = Some([cur[0], cur[1], cur[2]]);
            if let Some(wide) = rate
                && let Some(p) = dk.prev_io.replace([cur[3], cur[4], cur[2]])
                && wide > 0.0
            {
                let (rio, wio, await_ms) = disk_io_since([cur[3], cur[4], cur[2]], p, wide);
                s.set_f(dk.io_ids[0], 10, rio);
                s.set_f(dk.io_ids[1], 10, wio);
                if let Some(ms) = await_ms {
                    s.set_f(dk.io_ids[2], 100, ms);
                }
            }
        }
    }

    fn sample_intr(&mut self, s: &mut Sample, now_ns: u64) {
        let Some(intr) = &mut self.ior_intr else { return };
        let r = intr.r;
        // SAFETY: sub and chans came from a successful IOReportCreateSubscription; result is +1.
        let Some(cur) = Cf::new(unsafe { (r.create_samples)(intr.sub, intr.chans.ptr(), std::ptr::null()) }) else { return };
        let prev_ns = intr.prev_ns;
        intr.prev_ns = now_ns;
        let Some(prev) = intr.prev.replace(cur) else { return };
        let elapsed = (now_ns.saturating_sub(prev_ns)) as f64 / 1e9;
        if elapsed <= 0.0 {
            return;
        }
        let cur = intr.prev.as_ref().map_or(std::ptr::null(), Cf::ptr);
        // SAFETY: two sample dictionaries from the same subscription; result is +1.
        let Some(delta) = Cf::new(unsafe { (r.create_samples_delta)(prev.ptr(), cur, std::ptr::null()) }) else { return };
        d::array_items_into(d::dict_get(delta.ptr(), &self.k.channels), &mut intr.items);
        let mut total: u64 = 0;
        for &it in &intr.items {
            // kIOReportFormatSimple = 1
            // SAFETY: `it` is a channel dictionary from `delta`.
            if unsafe { (r.channel_get_format)(it) } == 1 {
                // SAFETY: format 1 is simple integer.
                let v = unsafe { (r.simple_get_integer_value)(it, 0) };
                if v > 0 {
                    total = total.saturating_add(v as u64);
                }
            }
        }
        s.set_f(intr.id, 1, super::parse::sig(total as f64 / elapsed, 2));
    }

    fn sample_power(&mut self, now_ns: u64) {
        let Some(ior) = &mut self.ior else { return };
        let r = ior.r;
        // SAFETY: sub and chans came from a successful IOReportCreateSubscription; result is +1.
        let Some(cur) = Cf::new(unsafe { (r.create_samples)(ior.sub, ior.chans.ptr(), std::ptr::null()) }) else { return };
        let prev_ns = ior.prev_ns;
        ior.prev_ns = now_ns;
        let Some(prev) = ior.prev.replace(cur) else { return };
        let dt = (now_ns - prev_ns) as f64 / 1e9;
        if dt <= 0.0 {
            return;
        }
        let cur = ior.prev.as_ref().map_or(std::ptr::null(), Cf::ptr);
        // SAFETY: two sample dictionaries from the same subscription; result is +1.
        let Some(delta) = Cf::new(unsafe { (r.create_samples_delta)(prev.ptr(), cur, std::ptr::null()) }) else { return };
        d::array_items_into(d::dict_get(delta.ptr(), &self.k.channels), &mut ior.items);
        let need_helper = ior.need_helper_power;
        let has_ecpu = !ior.dvfs.ecpu.is_empty();
        let has_pcpu = !ior.dvfs.pcpu.is_empty();
        let has_gpu = !ior.dvfs.gpu.is_empty();
        let p = power_delta(&r, &ior.items, &mut ior.slots, &ior.dvfs, dt);
        let hp = if need_helper { self.helper_power.latest() } else { None };
        let [cpu_w, gpu_w, ane_w, dram_w] = merge_power_rails(&p, dt, hp.as_ref());
        let util = (p.gpu_all > 0.0).then(|| 100.0 * p.gpu_busy / p.gpu_all);
        self.power_last = [cpu_w, gpu_w, ane_w, dram_w, util];
        self.cpu_mhz_last = weighted_mhz(p.cpu_freq_weighted, p.cpu_freq_res, p.cpu_freq_res, false);
        self.cpu_e_mhz_last = weighted_mhz(p.cpu_e_weighted, p.cpu_e_res, p.cpu_e_all, has_ecpu && p.cpu_e_res == 0.0);
        // On 3-tier M6+, PACC0_MCPU* isolates Performance cores from Super cores;
        // on 2-tier Apple Silicon (or if MCPU channels are absent), use the P cluster.
        self.cpu_p_mhz_last = if p.cpu_m_all > 0.0 {
            weighted_mhz(p.cpu_m_weighted, p.cpu_m_res, p.cpu_m_all, has_pcpu && p.cpu_m_res == 0.0)
        } else {
            weighted_mhz(p.cpu_p_weighted, p.cpu_p_res, p.cpu_p_all, has_pcpu && p.cpu_p_res == 0.0)
        };
        self.cpu_s_mhz_last = weighted_mhz(p.cpu_s_weighted, p.cpu_s_res, p.cpu_s_all, has_pcpu && p.cpu_s_res == 0.0);
        self.gpu_clk_last = weighted_mhz(p.gpu_freq_weighted, p.gpu_freq_res, p.gpu_all, has_gpu && p.gpu_busy == 0.0);
        self.ane_u_last = (p.ane_all > 0.0).then(|| (100.0 * p.ane_busy / p.ane_all).clamp(0.0, 100.0));
        self.media_enc_last = (p.media_enc_all > 0.0).then(|| (100.0 * p.media_enc_busy / p.media_enc_all).clamp(0.0, 100.0));
        self.media_dec_last = (p.media_dec_all > 0.0).then(|| (100.0 * p.media_dec_busy / p.media_dec_all).clamp(0.0, 100.0));
        self.mem_bw_last = if p.have_amc_mem_bw && dt > 0.0 {
            Some(p.amc_mem_bw_bytes / (1e9 * dt))
        } else if p.have_mem_bw {
            Some(p.mem_bw_gbs)
        } else {
            None
        };
    }

    /// SMC power keys (as macmon reads them): PSTR = whole-system power,
    /// PDBR (M1-M4) or PBwo (M5) = built-in display backlight. Both are
    /// instantaneous watts, read every sample.
    fn init_smc(&mut self, reg: &mut Registry) {
        let Some(sm) = d::Smc::open() else { return };
        self.smc_sys = sm.key_info(d::fourcc(b"PSTR"));
        for k in [b"PDBR", b"PBwo"] {
            if let Some(inf) = sm.key_info(d::fourcc(k)) {
                self.smc_disp_key = d::fourcc(k);
                self.smc_disp = Some(inf);
                break;
            }
        }
        // CPU temperature: on the M1 family the mean of the core sensors,
        // as iStat Menus shows it (TCMb runs a few degrees above); elsewhere
        // TCMb (the die mean), else a sample of the Tp*/Te* sensors.
        let numeric = |k: &[u8; 4]| sm.key_info(d::fourcc(k)).filter(|&i| d::Smc::numeric_type(i)).map(|i| (d::fourcc(k), i));
        // the first `max` of `keys` the SMC has
        let some = |keys: &[&[u8; 4]], max: usize| -> Vec<(u32, [u32; 2])> { keys.iter().filter_map(|k| numeric(k)).take(max).collect() };
        if crate::sensors::is_m1_family(&self.cpu_name) {
            // Separate E-core and P-core keys so E-cores map to `t.c.0..n_e`
            // and P-cores map to `t.c.n_e..ncores` (matching `c.N` ordering).
            let mut e_keys = Vec::new();
            let mut p_keys = Vec::new();
            for &(k, label) in &crate::sensors::M1_CORE_KEYS {
                let Some(entry) = numeric(k) else { continue };
                if label == "E-core" {
                    e_keys.push(entry);
                } else {
                    p_keys.push(entry);
                }
            }
            let map_cores = !self.hid_has_mtr[0] && self.core_temp_ids.is_empty();
            let (e_cpus, p_cpus) = if map_cores { map_core_sensors(e_keys.len(), p_keys.len(), self.n_e, self.ncores) } else { (Vec::new(), Vec::new()) };
            for (idx, (k, inf)) in e_keys.into_iter().enumerate() {
                let slot = e_cpus.get(idx).map(|&cpu| {
                    let s = self.core_temp_ids.len();
                    self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                    self.core_temp_last.push(None);
                    s
                });
                self.smc_cpu_temp.push((k, inf, slot));
            }
            for (idx, (k, inf)) in p_keys.into_iter().enumerate() {
                let slot = p_cpus.get(idx).map(|&cpu| {
                    let s = self.core_temp_ids.len();
                    self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                    self.core_temp_last.push(None);
                    s
                });
                self.smc_cpu_temp.push((k, inf, slot));
            }
        }
        if crate::sensors::SmcChip::from_cpu(&self.cpu_name) == crate::sensors::SmcChip::M6 && !self.hid_has_mtr[0] && self.core_temp_ids.is_empty() {
            let e_keys: Vec<_> = crate::sensors::M6_E_CORE_KEYS.iter().map(|k| numeric(k)).collect();
            let s_groups: Vec<Vec<_>> = crate::sensors::M6_S_CORE_KEY_GROUPS.iter().map(|grp| grp.iter().filter_map(|k| numeric(k)).collect()).collect();
            let p_keys: Vec<_> = crate::sensors::M6_P_CORE_KEYS.iter().map(|k| numeric(k)).collect();
            let e_present: Vec<bool> = e_keys.iter().map(Option::is_some).collect();
            let s_present: Vec<bool> = s_groups.iter().map(|g| !g.is_empty()).collect();
            let p_present: Vec<bool> = p_keys.iter().map(Option::is_some).collect();
            let [e_map, s_map, p_map] = map_positional_core_sensors_3tier(&e_present, &s_present, &p_present, self.n_e, self.n_s, self.ncores);
            for (idx, cpu) in e_map {
                let (k, inf) = e_keys[idx].expect("e_present checked");
                let slot = self.core_temp_ids.len();
                self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                self.core_temp_last.push(None);
                self.smc_core_temp.push((k, inf, slot));
            }
            for (idx, cpu) in s_map {
                let slot = self.core_temp_ids.len();
                self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                self.core_temp_last.push(None);
                for &(k, inf) in &s_groups[idx] {
                    self.smc_core_temp.push((k, inf, slot));
                }
            }
            for (idx, cpu) in p_map {
                let (k, inf) = p_keys[idx].expect("p_present checked");
                let slot = self.core_temp_ids.len();
                self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                self.core_temp_last.push(None);
                self.smc_core_temp.push((k, inf, slot));
            }
        }
        let tcmb = numeric(b"TCMb").or_else(|| numeric(b"TVDC"));
        if !self.smc_cpu_temp.is_empty() {
            // the M1 core sensors above
        } else if let Some((k, inf)) = tcmb {
            self.smc_cpu_temp.push((k, inf, None));
        } else {
            self.smc_cpu_temp = some(&[b"Tp01", b"Tp02", b"Tp05", b"Tp06", b"Tp09", b"Tp0A", b"Te00", b"Te01", b"Te02"], 6)
                .into_iter()
                .map(|(k, inf)| (k, inf, None))
                .collect();
        }
        self.smc_gpu_temp = some(&[b"Tg04", b"Tg05", b"Tg0C", b"Tg0D", b"Tg0f", b"Tg0j"], 4);
        if self.smc_gpu_temp.is_empty() {
            // M6+ virtual-die calibrated GPU sensor (matches TCMb/TVDC),
            // else raw M6+ GPU die diodes.
            if let Some(tvdg) = numeric(b"TVDG") {
                self.smc_gpu_temp.push(tvdg);
            } else {
                self.smc_gpu_temp = some(&[b"Tg01", b"Tg07", b"Tg09", b"Tg0a", b"Tg0b", b"Tg0c", b"Tg10", b"Tg1a"], 4);
            }
        }
        // kept open even without power keys: fans and the sensors panel use it
        self.smc = Some(sm);
    }

    /// Fans from the SMC: F<n>Ac (actual rpm), F<n>Tg (target rpm), F<n>Mx (limit).
    fn init_fans(&mut self, reg: &mut Registry) {
        let Some(sm) = &self.smc else { return };
        let mut n = 0usize;
        if let Some(inf) = sm.key_info(d::fourcc(b"FNum")) {
            n = sm.read_value(d::fourcc(b"FNum"), inf).filter(|v| *v >= 0.0).map_or(0, |v| (v as usize).min(MAX_FANS));
        }
        for i in 0..n.min(MAX_FANS) {
            let key = fan_key(i, b"Ac");
            let Some(inf) = sm.key_info(key) else { continue };
            if !d::Smc::numeric_type(inf) {
                continue;
            }
            let k = self.fan_ids.len();
            self.fan_info.push((key, inf));
            let tk = fan_key(i, b"Tg");
            self.fan_tg_info.push(sm.key_info(tk).filter(|&ti| d::Smc::numeric_type(ti)).map(|ti| (tk, ti)));
            self.fan_ids.push(reg.add(&format!("fan.{k}"), 1));
            let mk = fan_key(i, b"Mx");
            self.fan_max.push(sm.key_info(mk).and_then(|li| sm.read_value(mk, li)));
            self.fan_last.push(None);
            self.fan_tg_last.push(None);
        }
    }

    fn read_fans(&mut self) {
        let Some(sm) = &self.smc else { return };
        for k in 0..self.fan_ids.len() {
            let (key, inf) = self.fan_info[k];
            self.fan_last[k] = sm.read_value(key, inf).filter(|x| (0.0..30000.0).contains(x));
            self.fan_tg_last[k] = self.fan_tg_info[k].and_then(|(tk, ti)| sm.read_value(tk, ti)).filter(|x| (0.0..30000.0).contains(x));
        }
    }

    /// Every AppleSmartBattery property, in one IOKit IPC (instead of one
    /// per property).
    fn batt_props(&self) -> Option<Cf> {
        if self.batt == 0 {
            return None;
        }
        let mut raw_dict: CFTypeRef = std::ptr::null();
        // SAFETY: self.batt is a live io_object_t; raw_dict is a valid out-pointer (+1 on success).
        if unsafe { d::IORegistryEntryCreateCFProperties(self.batt, &mut raw_dict, std::ptr::null(), 0) } != 0 {
            return None;
        }
        Cf::new(raw_dict)
    }

    /// Charge % from the battery properties.
    fn batt_pct(&self, dict: &Cf) -> Option<f64> {
        let bprop = |k: &Cf| d::dict_i64(dict.ptr(), k);
        match (bprop(&self.k.cur_cap), bprop(&self.k.max_cap)) {
            (Some(cur), Some(max)) if max > 0 => Some(100.0 * cur as f64 / max as f64),
            _ => None,
        }
    }

    /// AvgTimeToFull while charging, AvgTimeToEmpty on battery (not on
    /// `ext`ernal power); 65535 means "still calculating".
    fn batt_minutes(&self, dict: &Cf, charging: bool, ext: bool) -> Option<f64> {
        let mins = if charging {
            d::dict_i64(dict.ptr(), &self.bk.to_full)
        } else if !ext {
            d::dict_i64(dict.ptr(), &self.bk.to_empty)
        } else {
            None
        };
        mins.filter(|&t| t > 0 && t < 65535).map(|t| t as f64)
    }

    /// Read battery %, AC status, battery watts, and adapter input watts on
    /// the 10 s slow tick via targeted `IORegistryEntryCreateCFProperty` calls
    /// (~37 us vs ~264 us for copying the full `AppleSmartBattery` property tree).
    fn read_battery_slow(&mut self, reg: &mut Registry) {
        if self.batt == 0 {
            return;
        }
        if self.has_batt {
            let prop_i64 = |k: &Cf| d::io_property(self.batt, k).and_then(|p| d::to_i64(p.ptr()));
            self.batt_pct_last = match (prop_i64(&self.k.cur_cap), prop_i64(&self.k.max_cap)) {
                (Some(cur), Some(max)) if max > 0 => Some(100.0 * cur as f64 / max as f64),
                _ => None,
            };
            self.ac_last = prop_i64(&self.k.ext);
            let ext = self.ac_last.unwrap_or(0) != 0;
            let charging = prop_i64(&self.bk.charging).unwrap_or(0) != 0;
            let mins = if charging {
                prop_i64(&self.bk.to_full)
            } else if !ext {
                prop_i64(&self.bk.to_empty)
            } else {
                None
            };
            self.batt_min_last = mins.filter(|&t| t > 0 && t < 65535).map(|t| t as f64);
            if self.batt_min_last.is_some() && self.batt_min_id.is_none() {
                self.batt_min_id = Some(reg.add("batt.min", 1));
            }
            self.batt_w_last = match (prop_i64(&self.bk.voltage), prop_i64(&self.bk.amperage)) {
                (Some(v), Some(a)) => Some(v as f64 * a as f64 / 1e6),
                _ => None,
            };
        }
        if self.p_in_id.is_some() {
            if let Some(t) = d::io_property(self.batt, &self.k.telemetry) {
                self.p_in_last = telemetry_watts(d::dict_i64(t.ptr(), &self.k.power_in));
                if !self.has_batt {
                    self.psu_loss_last = telemetry_uwh_watts(d::dict_i64(t.ptr(), &self.k.eff_loss));
                }
            } else {
                self.p_in_last = None;
            }
        }
    }

    fn battery(&self, s: &Sample) -> Option<crate::sensors::Battery> {
        if !self.has_batt {
            return None;
        }
        let dict = self.batt_props()?;
        let bprop = |k: &Cf| d::dict_i64(dict.ptr(), k);
        let mut b = crate::sensors::Battery { pct: self.batt_pct(&dict), ..Default::default() };
        let f = |v: Option<i64>| v.map(|y| y as f64);
        b.cycles = f(bprop(&self.bk.cycles));
        b.design_cycles = f(bprop(&self.bk.design_cycles));
        b.volts = bprop(&self.bk.voltage).map(|v| v as f64 / 1000.0);
        b.amps = bprop(&self.bk.amperage).map(|a| a as f64 / 1000.0);
        if let (Some(v), Some(a)) = (b.volts, b.amps) {
            b.watts = Some(v * a);
        }
        let ext = bprop(&self.k.ext).unwrap_or(0) != 0;
        let charging = bprop(&self.bk.charging).unwrap_or(0) != 0;
        let full = bprop(&self.bk.full).unwrap_or(0) != 0;
        b.state = if charging {
            "charging"
        } else if full {
            "full"
        } else if ext {
            "on AC, not charging"
        } else {
            "discharging"
        };
        b.minutes = self.batt_minutes(&dict, charging, ext);
        // dict_i64 is None unless BatteryData / AdapterDetails are dictionaries
        let dd = d::dict_get(dict.ptr(), &self.bk.data);
        let design = d::dict_i64(dd, &self.bk.design_cap);
        let raw = d::dict_i64(dd, &self.bk.raw_max).or_else(|| d::dict_i64(dd, &self.bk.nominal));
        b.design_mah = f(design);
        b.full_mah = f(raw);
        if let (Some(de), Some(r)) = (design, raw)
            && de > 0
        {
            b.health = Some(100.0 * r as f64 / de as f64);
        }
        if ext {
            b.adapter_w = f(d::dict_i64(d::dict_get(dict.ptr(), &self.bk.adapter), &self.bk.watts));
        }
        // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
        if let Some(t) = bprop(&self.bk.temp) {
            b.temp = Some(t as f64 / 100.0);
        } else if s.get(self.id.t[3]) != crate::series::MISSING {
            b.temp = Some(s.get(self.id.t[3]) as f64);
        }
        Some(b)
    }

    /// List the sensors panel's SMC keys on a thread with a connection of its
    /// own, as that takes far longer than a sample may: the panel has them
    /// from its next refresh.
    fn enumerate_smc(&mut self) {
        match &self.smc_scan {
            SmcScan::NotAsked if self.smc.is_some() => {
                let chip = crate::sensors::SmcChip::from_cpu(&self.cpu_name);
                let (tx, rx) = std::sync::mpsc::channel();
                let run = move || drop(tx.send(d::Smc::open().map(|sm| list_smc(&sm, chip)).unwrap_or_default()));
                if std::thread::Builder::new().name("smc-keys".into()).spawn(run).is_ok() {
                    self.smc_scan = SmcScan::Running(rx);
                }
            }
            SmcScan::Running(rx) => match rx.try_recv() {
                Ok(list) => {
                    self.smc_list = list;
                    self.smc_temps_ns = mono_ns();
                    self.smc_scan = SmcScan::Done;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(_) => self.smc_scan = SmcScan::Done,
            },
            _ => {}
        }
    }

    /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`). SMC
    /// reads cost about 90 us each and there are hundreds of keys, so each
    /// refresh (at most every 4 s, however many clients ask) re-reads a
    /// slice of them in turn: 40 temperatures and 8 rails, about 4 ms.
    pub fn sensor_list(&mut self, _reg: &Registry, s: &Sample, out: &mut String) {
        use crate::sensors::write_row;
        self.enumerate_smc();
        let now = mono_ns();
        if now.saturating_sub(self.smc_temps_ns) >= 4 * SEC {
            self.smc_temps_ns = now;
            if let Some(sm) = &self.smc {
                // temperatures from one cursor, rails from the other
                reread_smc(sm, &mut self.smc_list, &mut self.smc_tcur, false, 40);
                reread_smc(sm, &mut self.smc_list, &mut self.smc_rcur, true, 8);
            }
        }
        // no max: the SMC publishes no temperature limit (no Tjmax key on
        // Apple Silicon; an Intel Mac's is in an MSR that needs root)
        let mut have_smc_gpu_die = false;
        for k in &self.smc_list {
            let v = k.value.filter(|x| smc_plausible(k.kind, *x));
            if smc_is_gpu_die_key(k.group, &k.key.to_be_bytes()) && v.is_some() {
                have_smc_gpu_die = true;
            }
            write_row(out, k.group, &k.label, k.unit, v, None);
        }
        // When Apple Silicon GPU SMC diodes (`Tg0*`, `TVDG`) are power-gated at
        // idle (~0–9.2 C), surface the IOHID GPU fallback temperature even if
        // GPU VRM sensors (`TC2*`) are reading normally.
        if !have_smc_gpu_die && let Some(t) = self.temp_last[1] {
            write_row(out, "gpu", "GPU Die", "C", Some(t), None);
        }
        if !self.has_batt
            && let Some(loss) = self.psu_loss_last
        {
            write_row(out, "power", "Internal PSU Loss", "W", Some(loss), None);
        }
        if let Some(mode) = d::read_power_mode(!self.has_batt || self.ac_last.unwrap_or(1) != 0) {
            crate::sensors::write_text(out, "power", "Power Mode", mode);
        }
        for k in 0..self.fan_ids.len() {
            write_row(out, "fans", &format!("Fan {}", k + 1), "rpm", self.fan_last[k], self.fan_max[k]);
            if let Some(tg) = self.fan_tg_last[k] {
                write_row(out, "fans", &format!("Fan {} Target", k + 1), "rpm", Some(tg), self.fan_max[k]);
            }
        }
        if let Some(b) = self.battery(s) {
            b.write(out);
        }
        for (name, pct) in &self.bt_batts {
            write_row(out, "battery", name, "%", Some(*pct), None);
        }
        self.storage_health.write_sensors(out);
    }

    /// SMC system and display power; true when p.sys came from PSTR.
    /// `PSTR` is read every sample; `PDBR`/`PBwo` (display backlight) is
    /// refreshed every ~5 s and held in between.
    fn sample_smc(&mut self, s: &mut Sample, now_ns: u64) -> bool {
        let Some(sm) = &self.smc else { return false };
        let mut sys = false;
        if let Some(inf) = self.smc_sys
            && let Some(w) = sm.read_float(d::fourcc(b"PSTR"), inf)
            && w > 0.0
        {
            s.set_f(self.id.p_sys, 10, desktop_wall_watts(w as f64, self.has_batt, self.psu_loss_last));
            sys = true;
        }
        if let Some(inf) = self.smc_disp {
            if self.p_disp_ns == 0 || now_ns.saturating_sub(self.p_disp_ns) >= DISP_EVERY_NS {
                self.p_disp_ns = now_ns;
                self.p_disp_last = sm.read_float(self.smc_disp_key, inf).filter(|&w| w >= 0.0);
            }
            if let Some(w) = self.p_disp_last {
                s.set_f(self.id.p_disp, 10, w as f64);
            }
        }
        sys
    }

    /// Thermal pressure via `notify_check` (~20 ns shared-memory poll); only
    /// makes the `notify_get_state` Mach IPC on first sample or when the
    /// kernel posts a change.
    fn sample_thermal(&mut self, s: &mut Sample) {
        let Some(tok) = self.thermal_token else { return };
        let mut changed: c_int = 0;
        // SAFETY: tok came from notify_register_check; changed is a valid out-pointer.
        let check_rc = unsafe { d::notify_check(tok, &mut changed) };
        if self.thermal_last.is_none() || check_rc != 0 || changed != 0 {
            let mut st = 0u64;
            // SAFETY: tok came from notify_register_check; st is a valid out-pointer.
            if unsafe { d::notify_get_state(tok, &mut st) } == 0 {
                self.thermal_last = Some(st.min(100) as i64);
            } else {
                self.thermal_last = None;
            }
        }
        if let Some(v) = self.thermal_last {
            s.set(self.id.thermal, v);
        }
    }

    /// Unified memory the GPU has in use / has allocated (bytes -> MiB).
    fn sample_gpu_mem(&mut self, s: &mut Sample, now_ns: u64) {
        if self.agx == 0 {
            return;
        }
        if self.gmem_ns == 0 || now_ns.saturating_sub(self.gmem_ns) >= GMEM_EVERY_NS {
            self.gmem_ns = now_ns;
            self.gmem_last = self.read_gpu_mem();
        }
        if let Some([used, alloc]) = self.gmem_last {
            s.set(self.id.gmem, used >> 20);
            s.set(self.id.gmemt, alloc >> 20);
        }
    }

    /// GPU memory in use and allocated (bytes), from one registry copy.
    fn read_gpu_mem(&self) -> Option<[i64; 2]> {
        let ps = d::io_property(self.agx, &self.k_perf)?;
        let (used, alloc) = (d::dict_i64(ps.ptr(), &self.k_gin)?, d::dict_i64(ps.ptr(), &self.k_galloc)?);
        (used >= 0 && alloc > 0).then_some([used, alloc])
    }

    /// Discover generic `IOAccelerator` GPUs on Intel Macs and eGPUs (called
    /// only when Apple Silicon `IOReport` and `AGXAccelerator` are absent).
    fn init_ioacc_gpus(&mut self, reg: &mut Registry) {
        let mut iter: io_object_t = 0;
        // SAFETY: literal class name; matching dictionary consumed; iter is a valid out-pointer.
        if unsafe { d::IOServiceGetMatchingServices(0, d::IOServiceMatching(c"IOAccelerator".as_ptr()), &mut iter) } != 0 {
            return;
        }
        let k_model = d::cfstr("model");
        let k_class = d::cfstr("IOClass");
        let k_vram_mb = d::cfstr("VRAM,totalMB");
        let k_vram_sz = d::cfstr("VRAM,totalsize");
        let search_prop = |obj: io_object_t, key: &Cf| -> Option<Cf> {
            // SAFETY: obj is live; plane literal; key is a CFString; options 3 = recursive + parents.
            Cf::new(unsafe { d::IORegistryEntrySearchCFProperty(obj, c"IOService".as_ptr(), key.ptr(), std::ptr::null(), 3) })
        };
        let search_int = |obj: io_object_t, key: &Cf| -> Option<i64> {
            let p = search_prop(obj, key)?;
            d::to_i64(p.ptr()).or_else(|| d::data_bytes(p.ptr()).and_then(|b| decode_le_int(&b)))
        };
        loop {
            let obj = d::IOIteratorNext(iter);
            if obj == 0 {
                break;
            }
            if self.ioacc_gpus.len() >= MAX_IOACC_GPUS {
                d::IOObjectRelease(obj);
                continue;
            }
            // Only keep accelerators that actually expose PerformanceStatistics.
            let has_perf = d::io_property(obj, &self.k_perf).is_some_and(|p| d::type_of(p.ptr()) == d::CFDictionaryGetTypeID());
            if !has_perf {
                d::IOObjectRelease(obj);
                continue;
            }
            let io_class = d::io_property(obj, &k_class).map(|p| d::to_string(p.ptr())).unwrap_or_default();
            let model_prop = search_prop(obj, &k_model);
            let model_str = model_prop.as_ref().map(|p| d::to_string(p.ptr()));
            let model_data = model_prop.as_ref().and_then(|p| d::data_bytes(p.ptr()));
            let name = decode_ioacc_name(model_str.as_deref(), model_data.as_deref(), &io_class);
            let vendor = classify_ioacc_vendor(&name, &io_class);
            let vram_total_mb = search_int(obj, &k_vram_mb);
            let vram_total_bytes = search_int(obj, &k_vram_sz);
            let idx = self.ioacc_gpus.len();
            let ids = [reg.add(&format!("g{idx}.u"), 1), reg.add(&format!("g{idx}.mem"), 1), reg.add(&format!("g{idx}.memt"), 1)];
            self.ioacc_gpus.push(IoAccGpu { obj, name, vendor, ids, vram_total_mb, vram_total_bytes });
        }
        d::IOObjectRelease(iter);
    }

    /// Sample generic `IOAccelerator` `PerformanceStatistics` (Intel Mac / eGPU).
    fn sample_ioacc_gpus(&self, s: &mut Sample) {
        for g in &self.ioacc_gpus {
            let Some(ps) = d::io_property(g.obj, &self.k_perf) else { continue };
            let Some(st) = parse_ioacc_dict(ps.ptr(), g.vram_total_mb, g.vram_total_bytes) else { continue };
            if let Some(u) = st.util_pct {
                s.set(g.ids[0], u);
            }
            if let Some(m) = st.mem_used_mib {
                s.set(g.ids[1], m);
            }
            if let Some(t) = st.mem_total_mib {
                s.set(g.ids[2], t);
            }
        }
    }

    fn sample_battery(&self, s: &mut Sample, sys_from_smc: bool) {
        if self.batt == 0 || sys_from_smc {
            return;
        }
        if let Some(t) = d::io_property(self.batt, &self.k.telemetry) {
            let wall = (!self.has_batt).then(|| telemetry_uwh_watts(d::dict_i64(t.ptr(), &self.k.wall_est))).flatten();
            let sys_load = d::dict_i64(t.ptr(), &self.k.sys_load).filter(|&mw| mw > 0).map(|mw| mw as f64 / 1000.0);
            if let Some(w) = wall.or(sys_load) {
                s.set_f(self.id.p_sys, 10, w);
            }
        }
    }

    fn read_corewlan_wifi(&mut self) -> Option<(crate::macos_helper::WifiInfo, i32)> {
        if !self.cw_tried {
            self.cw_tried = true;
            self.cw = d::CoreWlan::load();
        }
        let phy = self.cw?.read_phy()?;
        let ch_num = if phy.power_on && phy.associated && phy.channel_num > 0 { phy.channel_num as i32 } else { 0 };
        let w = parse_corewlan_phy(phy, self.wifi.latest_cca(ch_num))?;
        Some((w, ch_num))
    }

    fn read_wifi_slow(&mut self, reg: &mut Registry) {
        // Try unprivileged CoreWLAN + IOReport CCA first so `macos-helper`
        // does not spawn `/usr/bin/wdutil info` every 10 s when unprivileged
        // Wi-Fi telemetry is already complete.
        let (cw_w, cw_ch) = match self.read_corewlan_wifi() {
            Some((w, ch)) => (Some(w), ch),
            None => (None, 0),
        };
        let cw_complete = cw_w.as_ref().is_some_and(|w| w.rssi.is_some() && w.noise.is_some() && w.tx_rate.is_some() && !w.channel.is_empty());
        let need_helper_wifi = !cw_complete || (cw_ch > 0 && self.wifi.cca_unavailable());
        self.wifi.set_need_wifi(need_helper_wifi);
        self.wifi.set_cca_channel(cw_ch);
        let helper_w = self.wifi.latest();
        let Some(w) = resolve_wifi(helper_w.as_ref(), cw_w.as_ref()) else {
            self.wifi_last = [None; 3];
            self.wifi_cca_last = None;
            self.wifi_channel.clear();
            return;
        };
        if self.wifi_ids.is_none() {
            self.wifi_ids = Some([reg.add("wifi.rssi", 1), reg.add("wifi.noise", 1), reg.add("wifi.rate", 10)]);
        }
        self.wifi_last = [w.rssi.map(f64::from), w.noise.map(f64::from), w.tx_rate];
        self.wifi_cca_last = w.cca.filter(|&c| (0..=100).contains(&c)).map(f64::from);
        if self.wifi_cca_last.is_some() && self.wifi_cca_id.is_none() {
            self.wifi_cca_id = Some(reg.add("wifi.cca", 1));
        }
        self.wifi_channel = w.channel;
    }

    fn read_temps(&mut self) {
        self.core_temp_last.fill(None);
        // On M1/M1 Pro, IOHID only exposes PMIC `PMU tdie*`/`PMU TP*g` (~32-53 C);
        // read real AppleSMC CPU/GPU die keys first whenever IOHID lacks MTR
        // sensors, so we skip the redundant HID IPCs whose values would be
        // immediately overwritten (falling back to HID when SMC is absent or
        // power-gated, e.g. M1 Pro `Tg0*` reading ~9.2 C on an idle GPU).
        let mut smc_cpu_ok = false;
        let mut smc_gpu_ok = false;
        if let Some(sm) = &self.smc {
            if !self.hid_has_mtr[0] && !self.smc_cpu_temp.is_empty() {
                let (mut sum, mut n) = (0.0, 0u32);
                for &(k, inf, slot) in &self.smc_cpu_temp {
                    if let Some(v) = sm.read_value(k, inf).filter(|&x| smc_plausible(b'T', x)) {
                        sum += v;
                        n += 1;
                        if let Some(slot) = slot
                            && let Some(dst) = self.core_temp_last.get_mut(slot)
                        {
                            *dst = Some(v);
                        }
                    }
                }
                if n > 0 {
                    self.temp_last[0] = Some(sum / n as f64);
                    smc_cpu_ok = true;
                } else if self.temps.is_none() {
                    self.temp_last[0] = None;
                }
            }
            if !self.hid_has_mtr[0] && !self.smc_core_temp.is_empty() {
                for &(k, inf, slot) in &self.smc_core_temp {
                    if let Some(v) = sm.read_value(k, inf).filter(|&x| smc_plausible(b'T', x))
                        && let Some(dst) = self.core_temp_last.get_mut(slot)
                    {
                        *dst = Some(dst.map_or(v, |prev| prev.max(v)));
                    }
                }
            }
            if !self.hid_has_mtr[1] && !self.smc_gpu_temp.is_empty() {
                if let Some(mean) = smc_temp_mean(self.smc_gpu_temp.iter().filter_map(|&(k, inf)| sm.read_value(k, inf))) {
                    self.temp_last[1] = Some(mean);
                    smc_gpu_ok = true;
                } else if self.temps.is_none() {
                    self.temp_last[1] = None;
                }
            }
        }
        if let Some(t) = &self.temps {
            let mut sum = [0f64; 4];
            let mut max = [-1000f64; 4];
            let mut cnt = [0u32; 4];
            let read_hid = |svc: CFTypeRef| -> Option<f64> {
                // SAFETY: svc is a service client kept alive by t._services; result is +1.
                let ev = Cf::new(unsafe { (t.h.service_copy_event)(svc, 15, 0, 0) })?;
                // SAFETY: ev is a temperature event (type 15); field 15 << 16 is its level.
                let v = unsafe { (t.h.event_get_float_value)(ev.ptr(), 15 << 16) };
                plausible_temp(v).then_some(v)
            };
            for &(svc, kind) in &t.list {
                if (kind == TempKind::Cpu && smc_cpu_ok) || (kind == TempKind::Gpu && smc_gpu_ok) {
                    continue;
                }
                let Some(v) = read_hid(svc) else { continue };
                let k = kind as usize;
                sum[k] += v;
                cnt[k] += 1;
                max[k] = max[k].max(v);
            }
            if !smc_cpu_ok {
                for &(svc, slot) in &t.mtr_cores {
                    let Some(v) = read_hid(svc) else { continue };
                    if let Some(dst) = self.core_temp_last.get_mut(slot) {
                        *dst = Some(v);
                    }
                    sum[0] += v;
                    cnt[0] += 1;
                    max[0] = max[0].max(v);
                }
            }
            for k in 0..4 {
                if (k == 0 && smc_cpu_ok) || (k == 1 && smc_gpu_ok) {
                    continue;
                }
                // CPU: hottest die sensor on MTR hosts; others: average
                self.temp_last[k] = match cnt[k] {
                    0 => None,
                    _ if k == 0 => Some(max[k]),
                    c => Some(sum[k] / c as f64),
                };
            }
        }
    }

    fn scan_procs(&mut self, reg: &mut Registry, s: &mut Sample) {
        if let Some(n) = count_procs() {
            s.set(self.id.procs, n);
        }
        if let Some(t) = d::system_thread_count(self.host) {
            let id = *self.procs_threads_id.get_or_insert_with(|| reg.add("procs.threads", 1));
            s.set(id, i64::from(t));
        }
    }

    /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
    pub fn info(&self, out: &mut String) {
        use std::fmt::Write as _;
        out.push_str("os=macos\n");
        self.fs.info(out);
        self.storage_health.info(out);
        let _ = write!(out, "cpu={}\ncores={}\n", self.cpu_name, self.ncores);
        if self.n_e > 0 {
            let _ = writeln!(out, "cores.e={}", self.n_e);
        }
        if self.n_s > 0 {
            let _ = writeln!(out, "cores.s={}", self.n_s);
        }
        if let Some(bt) = d::sysctl_int::<libc::timeval>(c"kern.boottime")
            && bt.tv_sec > 0
        {
            let _ = writeln!(out, "boot={}", bt.tv_sec);
        }
        if self.ior.is_some() {
            match self.gpu_cores {
                Some(c) => {
                    let _ = writeln!(out, "gpu.m0={} GPU ({c}-core)\ngpu_series.m0=apple,m0.u,m0.mem,m0.memt,p.gpu,m0.t", self.cpu_name);
                }
                None => {
                    let _ = writeln!(out, "gpu.m0={} GPU\ngpu_series.m0=apple,m0.u,m0.mem,m0.memt,p.gpu,m0.t", self.cpu_name);
                }
            }
        } else {
            for (i, g) in self.ioacc_gpus.iter().enumerate() {
                format_ioacc_gpu_info(i, &g.name, g.vendor, out);
            }
        }
        let full: Vec<&str> = self.truncated.iter().copied().chain(self.fs.over.then_some("filesystems")).collect();
        if !full.is_empty() {
            let _ = writeln!(out, "truncated={}", full.join(","));
        }
        let addrs = crate::sys::ipv4_addrs();
        for n in &self.nets {
            let _ = writeln!(out, "if.{}={}", n.name, n.kind);
            if let Some(a) = crate::sys::ipv4_in(&addrs, &n.name) {
                let _ = writeln!(out, "addr.{}={a}", n.name);
            }
        }
        if self.ior.is_none() {
            out.push_str("note.power=IOReport unavailable\n");
        }
        // fan_max runs parallel to fan_ids
        for (k, max) in self.fan_max.iter().enumerate() {
            let _ = writeln!(out, "fan.{k}=Fan {}", k + 1);
            if let Some(x) = max {
                let _ = writeln!(out, "fan.{k}.max={:.0}", x);
            }
        }
        if !self.wifi_channel.is_empty() {
            let _ = writeln!(out, "wifi.channel={}", self.wifi_channel);
        }
        if self.smc.is_some() || self.has_batt || !self.bt_batts.is_empty() || self.storage_health.has_sensors() {
            out.push_str("sensors=1\n");
        }
        if self.wifi.is_active() || self.helper_power.is_active() || (!self.wifi.has_probed() && crate::macos_helper::probe_default()) {
            out.push_str("helper=1\n");
        }
        if self.wifi.is_stale() {
            let _ = writeln!(out, "note.helper=stale (update {})", crate::service::HELPER_BIN);
        }
    }

    /// True when cached macOS helper state changed since the last check (for
    /// example, `com.theontho.bedside-helper` bound its socket right after the
    /// user daemon started, stopped, or was updated), so the daemon should
    /// rebuild its cached `INFO`. Reads only background poller state and never
    /// blocks the daemon's event loop.
    pub fn info_dirty(&mut self) -> bool {
        let state = (self.wifi.has_probed(), self.wifi.is_active() || self.helper_power.is_active(), self.wifi.is_stale());
        if state != self.last_helper_info {
            self.last_helper_info = state;
            true
        } else {
            false
        }
    }

    pub fn set_profile(&mut self, on: bool) {
        self.prof.set(on);
    }

    pub fn profile(&self) -> Vec<(&'static str, u64)> {
        self.prof.list()
    }
}

/// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical;
/// anything else is not a level (0 before the kernel has set one).
fn pressure_level(v: c_int) -> Option<i64> {
    matches!(v, 1 | 2 | 4).then_some(v as i64)
}

/// `kern.memorystatus_level` is the 0–100 system-wide memory free percentage;
/// Activity Monitor and iStat Menus graph `100 - level` as memory pressure %.
fn pressure_pct(free_level: c_int) -> Option<i64> {
    (0..=100).contains(&free_level).then_some((100 - free_level) as i64)
}

/// A PowerTelemetryData milliwatt field as watts (negative = not a reading).
fn telemetry_watts(mw: Option<i64>) -> Option<f64> {
    mw.filter(|&v| v >= 0).map(|v| v as f64 / 1000.0)
}

/// A PowerTelemetryData 1-second micro-watt-hour energy field
/// (`AdapterEfficiencyLoss`, `WallEnergyEstimate`) converted to watts:
/// `1 uWh / 1 s = 3.6 mW = 0.0036 W`.
fn telemetry_uwh_watts(uwh: Option<i64>) -> Option<f64> {
    uwh.filter(|&v| v > 0).map(|v| v as f64 * 0.0036).filter(|&w| w < 500.0)
}

/// Slow 30 s per-second rate (packets, errors, drops, TCP opens/retransmits),
/// matching Linux's `slow_rate` rounding so quiet values keep 2 decimals while
/// busy values compress to 2 significant digits.
fn slow_rate(delta: u64, dt: f64) -> f64 {
    let v = delta as f64 / dt;
    if v < 10.0 { v } else { sig(v, 2) }
}

/// Disk read IOPS, write IOPS, and mean I/O latency (ms) over `dt` seconds
/// from `[ops_r, ops_w, total_time_ns]` deltas.
fn disk_io_since(cur: [u64; 3], prev: [u64; 3], dt: f64) -> (f64, f64, Option<f64>) {
    let dr = cur[0].saturating_sub(prev[0]);
    let dw = cur[1].saturating_sub(prev[1]);
    let dt_ns = cur[2].saturating_sub(prev[2]);
    let ops = dr.saturating_add(dw);
    let two = |v: f64| if v < 10.0 { v } else { sig(v, 2) };
    let await_ms = (ops > 0).then(|| two(dt_ns as f64 / 1e6 / ops as f64));
    (two(dr as f64 / dt), two(dw as f64 / dt), await_ms)
}

/// Merge Apple Silicon power rails (`[cpu, gpu, ane, dram]` in watts) with
/// precedence: direct unprivileged `Energy Model` > `macos-helper` `powermetrics`
/// (exact Apple-entitled energy on M6+) > unprivileged `PMP` / `Energy` histogram.
fn merge_power_rails(p: &PowerDelta, dt: f64, helper: Option<&crate::macos_helper::PowerInfo>) -> [Option<f64>; 4] {
    let cpu_w = if p.have_cpu_energy {
        Some(p.cpu_j / dt)
    } else if let Some(w) = helper.and_then(|h| h.cpu_w) {
        Some(w)
    } else if p.have_pmp_cpu {
        Some(p.pmp_cpu_w)
    } else {
        None
    };
    let gpu_w = if p.have_gpu_energy {
        Some(p.gpu_j / dt)
    } else if p.have_gpu0_energy {
        Some(p.gpu0_j / dt)
    } else if let Some(w) = helper.and_then(|h| h.gpu_w) {
        Some(w)
    } else if p.have_pmp_gpu {
        Some(p.pmp_gpu_w)
    } else {
        None
    };
    let ane_w = if p.have_ane_energy { Some(p.ane_j / dt) } else { helper.and_then(|h| h.ane_w) };
    let dram_w = if p.have_dram_energy { Some(p.dram_j / dt) } else { helper.and_then(|h| h.dram_w) };
    [cpu_w, gpu_w, ane_w, dram_w]
}

/// Whole-system power from SMC `PSTR`: on battery-equipped laptops `PSTR` is
/// the DC system draw directly; on battery-less desktop Macs (Mac mini, Mac
/// Studio, iMac) whose AC/DC PSU is inside the chassis, add `PowerTelemetryData`
/// `AdapterEfficiencyLoss` so `p.sys` matches AC wall draw (`WallEnergyEstimate`)
/// while preserving `PSTR`'s 1 Hz responsiveness.
fn desktop_wall_watts(dc_w: f64, has_batt: bool, psu_loss_w: Option<f64>) -> f64 {
    if has_batt { dc_w } else { dc_w + psu_loss_w.unwrap_or(0.0) }
}

/// Convert raw CoreWLAN `CWInterface` readings into a `WifiInfo`. Returns
/// `None` when Wi-Fi is off, unassociated, or has no valid PHY readings.
/// Convert raw CoreWLAN `CWInterface` + `CWChannel` PHY readings (plus optional
/// background IOReport CCA %) into `WifiInfo`.
fn parse_corewlan_phy(phy: d::CoreWlanPhy, fallback_cca: Option<i32>) -> Option<crate::macos_helper::WifiInfo> {
    if !phy.power_on || !phy.associated {
        return None;
    }
    let rssi = (-128..0).contains(&phy.rssi).then_some(phy.rssi as i32);
    let noise = (-128..0).contains(&phy.noise).then_some(phy.noise as i32);
    let tx_rate = (phy.tx_rate.is_finite() && phy.tx_rate > 0.0).then_some(phy.tx_rate);
    if rssi.is_none() && noise.is_none() && tx_rate.is_none() {
        return None;
    }
    let cca = fallback_cca.filter(|&c| (0..=100).contains(&c));
    let channel = d::format_corewlan_channel(phy.channel_num, phy.channel_band, phy.channel_width, phy.phy_mode);
    Some(crate::macos_helper::WifiInfo { rssi, noise, tx_rate, cca, channel })
}

/// Merge Wi-Fi PHY readings with `macos-helper` taking precedence over the
/// unprivileged CoreWLAN + IOReport fallback on every field the helper provides.
fn resolve_wifi(helper: Option<&crate::macos_helper::WifiInfo>, fallback: Option<&crate::macos_helper::WifiInfo>) -> Option<crate::macos_helper::WifiInfo> {
    let rssi = helper.and_then(|h| h.rssi).or_else(|| fallback.and_then(|f| f.rssi));
    let noise = helper.and_then(|h| h.noise).or_else(|| fallback.and_then(|f| f.noise));
    let tx_rate = helper.and_then(|h| h.tx_rate).or_else(|| fallback.and_then(|f| f.tx_rate));
    if rssi.is_none() && noise.is_none() && tx_rate.is_none() {
        return None;
    }
    let cca = helper.and_then(|h| h.cca).or_else(|| fallback.and_then(|f| f.cca));
    let channel = helper
        .and_then(|h| (!h.channel.is_empty()).then(|| h.channel.clone()))
        .or_else(|| fallback.and_then(|f| (!f.channel.is_empty()).then(|| f.channel.clone())))
        .unwrap_or_default();
    Some(crate::macos_helper::WifiInfo { rssi, noise, tx_rate, cca, channel })
}

#[cfg(test)]
fn want_channel(group: &str, name: &str) -> bool {
    match group {
        "Energy Model" => {
            !name.contains("DTL") && (name == "CPU Energy" || name == "GPU Energy" || name.starts_with("ANE") || name.starts_with("DRAM") || name == "GPU0")
        }
        "GPU Stats" => name == "GPUPH",
        "CPU Stats" => classify_cpu_dvfs(name).is_some(),
        _ => false,
    }
}

/// What an IOReport energy counter in `unit` is divided by for joules.
fn energy_div(unit: &str) -> f64 {
    match unit {
        "uJ" => 1e6,
        "nJ" => 1e9,
        _ => 1e3, // mJ and unlabelled
    }
}

#[cfg(test)]
fn energy_j(v: f64, unit: &str) -> f64 {
    v / energy_div(unit)
}

/// Sensor product name -> kind, for Apple Silicon generations seen so far:
/// M1/M1 Pro "PMU tdie*" (CPU die) and "PMU TP*g" (GPU); M2+ "pACC/eACC MTR
/// Temp Sensor*" and "GPU MTR Temp Sensor*"; "NAND CH0 temp"; "gas gauge battery".
pub fn classify_temp(name: &str) -> Option<TempKind> {
    if name.starts_with("PMU tdie") || name.contains("ACC MTR Temp") || parse_mtr_core_sensor(name).is_some() {
        Some(TempKind::Cpu)
    } else if name.starts_with("GPU MTR Temp") || (name.starts_with("PMU TP") && name.len() > 6 && name.ends_with('g')) {
        Some(TempKind::Gpu)
    } else if name.starts_with("NAND") {
        Some(TempKind::Ssd)
    } else if name == "gas gauge battery" {
        Some(TempKind::Batt)
    } else {
        None
    }
}

/// The Tailscale interface and the other tunnels with an IPv4 address.
fn tunnels() -> (Option<String>, Vec<String>) {
    let mut addrs = Vec::new();
    crate::sys::for_each_ipv4(|name, a| addrs.push((name.to_string_lossy().into_owned(), a)));
    split_tunnels(addrs.iter().map(|(n, a)| (n.as_str(), a[0], a[1])))
}

/// Tailscale is a utun with an address in 100.64.0.0/10. macOS keeps several
/// utun of its own, without an IPv4 address: those are no VPN.
fn split_tunnels<'a>(addrs: impl Iterator<Item = (&'a str, u8, u8)>) -> (Option<String>, Vec<String>) {
    let (mut tailscale, mut rest) = (None, Vec::new());
    for (name, a, b) in addrs {
        if name.starts_with("utun") && a == 100 && (b & 0xc0) == 64 {
            tailscale = Some(name.to_owned());
        } else if ["utun", "ipsec", "ppp", "tun", "tap"].iter().any(|p| name.starts_with(p)) && !rest.iter().any(|r| r == name) {
            rest.push(name.to_owned());
        }
    }
    (tailscale, rest)
}

/// Whether an `Interrupt Statistics (by index)` channel represents the
/// first-level hardware interrupt count (excluding second-level handler counts,
/// handler CPU/system times in MATUs, and wakeup statistics).
fn is_first_level_intr_channel(name: &str) -> bool {
    name.trim() == "First Level Interrupt Handler Count"
}

/// Advance the TCP rate baseline from a timestamped snapshot
/// `(from_helper, captured_mono_ns, stats)`.
///
/// - `None` (helper failed and direct sysctl was redacted) clears `prev` and
///   `retrans_held` so recovery never divides multi-interval growth by one tick.
/// - Switching sources resets the baseline without emitting a bogus delta.
/// - Re-seeing the same cached helper `captured_mono_ns` leaves the baseline
///   and held retransmit rate untouched rather than emitting zeros.
/// - Otherwise divides deltas by actual snapshot elapsed time (`cap_ns - prev_ns`).
fn advance_tcp_rates(
    prev: &mut Option<(u64, d::TcpStats)>,
    from_helper: &mut bool,
    retrans_held: &mut Option<f64>,
    reading: Option<(bool, u64, d::TcpStats)>,
) -> Option<(u64, Option<(f64, f64)>)> {
    let Some((src_helper, cap_ns, t)) = reading else {
        *prev = None;
        *retrans_held = None;
        return None;
    };
    if prev.is_some() && src_helper != *from_helper {
        *prev = None;
        *retrans_held = None;
    }
    *from_helper = src_helper;
    if let Some((prev_ns, p)) = *prev {
        if cap_ns <= prev_ns {
            return Some((t.estab, None));
        }
        let elapsed = (cap_ns - prev_ns) as f64 / 1e9;
        *prev = Some((cap_ns, t));
        *retrans_held = Some(slow_rate(t.retrans.saturating_sub(p.retrans), elapsed));
        let active = slow_rate(t.active.saturating_sub(p.active), elapsed);
        let passive = slow_rate(t.passive.saturating_sub(p.passive), elapsed);
        Some((t.estab, Some((active, passive))))
    } else {
        *prev = Some((cap_ns, t));
        Some((t.estab, None))
    }
}

/// Read-only unit tests for macOS helpers and collectors.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_temp_names() {
        assert_eq!(classify_temp("PMU tdie3"), Some(TempKind::Cpu));
        assert_eq!(classify_temp("PMU TP2g"), Some(TempKind::Gpu));
        assert_eq!(classify_temp("PMU TP2s"), None);
        assert_eq!(classify_temp("pACC MTR Temp Sensor4"), Some(TempKind::Cpu));
        assert_eq!(classify_temp("GPU MTR Temp Sensor1"), Some(TempKind::Gpu));
        assert_eq!(classify_temp("NAND CH0 temp"), Some(TempKind::Ssd));
        assert_eq!(classify_temp("gas gauge battery"), Some(TempKind::Batt));
    }

    #[test]
    fn sig_and_energy() {
        assert_eq!(sig(0.0, 2), 0.0);
        assert_eq!(sig(f64::NAN, 2), 0.0);
        assert_eq!(sig(7.4, 2), 7.0);
        assert_eq!(sig(1234.0, 2), 1200.0);
        assert_eq!(energy_j(5000.0, "mJ"), 5.0);
        assert_eq!(energy_j(5e6, "uJ"), 5.0);
        assert!(want_channel("Energy Model", "ANE0"));
        assert!(!want_channel("Energy Model", "GPU SRAM"));
        assert!(!want_channel("Energy Model", "CPU Energy DTL"));
        assert!(!want_channel("Energy Model", "ECPU"));
        assert!(!want_channel("Energy Model", "PCPU1"));
        assert!(want_channel("GPU Stats", "GPUPH"));
        assert!(!want_channel("GPU Stats", "GPU0"));
        assert!(want_channel("CPU Stats", "ECPU"));
        assert!(want_channel("CPU Stats", "PCPU"));
        assert!(want_channel("CPU Stats", "PCPU1"));
        assert!(want_channel("CPU Stats", "DIE_0_PCPU1"));
        assert!(want_channel("CPU Stats", "EACC"));
        assert!(want_channel("CPU Stats", "PACC0"));
        assert!(want_channel("CPU Stats", "DIE_0_PACC0"));
        assert!(!want_channel("CPU Stats", "ECPM"));
        assert!(!want_channel("CPU Stats", "PCPM1"));
        assert!(!want_channel("CPU Stats", "EACC_CPM"));
        assert!(!want_channel("CPU Stats", "PACC0_CPM_IDLE"));
        assert!(!want_channel("CPU Stats", "EACC_ECPU0"));
        assert!(!want_channel("CPU Stats", "PACC0_PCPU0"));
        assert!(!want_channel("CPU Stats", "PACC0_MCPU2"));
        assert!(!want_channel("CPU Stats", "ECPU000"));
    }

    #[test]
    fn perf_tier_parsing_handles_two_and_three_tier_apple_silicon() {
        // Intel / homogeneous
        assert_eq!(parse_perf_tiers(8, &[(None, 8)]), (0, 0));
        // M1 Pro / M4 Pro: 2 tiers (Performance, Efficiency)
        assert_eq!(parse_perf_tiers(10, &[(Some("Performance"), 8), (Some("Efficiency"), 2)]), (2, 0));
        assert_eq!(parse_perf_tiers(14, &[(Some("Performance"), 10), (Some("Efficiency"), 4)]), (4, 0));
        // M6: 3 tiers (Super, Performance, Efficiency)
        assert_eq!(parse_perf_tiers(12, &[(Some("Super"), 2), (Some("Performance"), 4), (Some("Efficiency"), 6)]), (6, 2));
        // Unnamed 2-tier fallback uses last level as efficiency
        assert_eq!(parse_perf_tiers(8, &[(None, 4), (None, 4)]), (4, 0));
        // Degenerate / clamped counts never panic or exceed ncores
        assert_eq!(parse_perf_tiers(4, &[(Some("Efficiency"), 4), (Some("Performance"), 0)]), (0, 0));
        assert_eq!(parse_perf_tiers(8, &[(Some("Super"), 10), (Some("Performance"), 4), (Some("Efficiency"), 6)]), (6, 2));
    }

    #[test]
    fn pmp_energy_bucket_parsing_and_watts() {
        assert_eq!(parse_pmp_bucket_watts(" 0.250W"), Some(0.25));
        assert_eq!(parse_pmp_bucket_watts("   12W"), Some(12.0));
        assert_eq!(parse_pmp_bucket_watts(" 0.062W"), Some(0.062));
        assert_eq!(parse_pmp_bucket_watts("OFF"), None);
        assert_eq!(parse_pmp_bucket_watts("-1W"), None);

        let e_mids = pmp_bucket_midpoints(&[Some(0.25), Some(0.5), Some(0.75), Some(1.0)]);
        assert_eq!(e_mids, vec![Some(0.125), Some(0.375), Some(0.625), Some(0.875)]);
        let p_mids = pmp_bucket_midpoints(&[Some(1.0), Some(2.0), Some(12.0)]);
        assert_eq!(p_mids, vec![Some(0.5), Some(1.5), Some(11.5)]);

        // 100% active at 11.5 W (4400 ticks in 1 s) -> 11.5 W
        assert!((pmp_channel_watts(4400.0 * 11.5, 4400.0, 1.0) - 11.5).abs() < 1e-9);
        // 10% awake (440 ticks in 1 s at 11.5 W) -> 1.15 W (not 11.5 W)
        assert!((pmp_channel_watts(440.0 * 11.5, 440.0, 1.0) - 1.15).abs() < 1e-9);
        // Slightly faster tick rate than nominal (4600 ticks in 1 s) clamps denominator to samples
        assert!((pmp_channel_watts(4600.0 * 11.5, 4600.0, 1.0) - 11.5).abs() < 1e-9);
        assert_eq!(pmp_channel_watts(0.0, 0.0, 1.0), 0.0);
    }

    #[test]
    fn tunnels_with_an_ipv4_address_are_vpns() {
        let found = [("en0", 192, 168), ("utun4", 100, 101), ("utun6", 10, 8), ("utun6", 10, 9), ("ppp0", 172, 16), ("bridge100", 192, 168)];
        assert_eq!(split_tunnels(found.into_iter()), (Some("utun4".into()), vec!["utun6".into(), "ppp0".into()]));
        assert_eq!(split_tunnels([("utun1", 100, 128)].into_iter()), (None, vec!["utun1".into()]));
    }

    /// The panel's keys come from a thread, so no request waits for them.
    #[test]
    fn smc_keys_are_listed_without_holding_up_the_caller() {
        let mut reg = Registry::new();
        let Ok(mut m) = Mac::new(&mut reg) else { return };
        if m.smc.is_none() {
            return;
        }
        m.enumerate_smc();
        assert!(matches!(m.smc_scan, SmcScan::Running(_)) && m.smc_list.is_empty());
        let t0 = std::time::Instant::now();
        while matches!(m.smc_scan, SmcScan::Running(_)) && t0.elapsed().as_secs() < 30 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            m.enumerate_smc();
        }
        assert!(matches!(m.smc_scan, SmcScan::Done));
    }

    fn encode_voltage_states(pairs: &[(u32, u32)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(pairs.len() * 8);
        for &(freq, mv) in pairs {
            out.extend_from_slice(&freq.to_le_bytes());
            out.extend_from_slice(&mv.to_le_bytes());
        }
        out
    }

    #[test]
    fn decode_pmgr_voltage_states() {
        // M1-M3 Hz encoding (E-core table)
        let ecpu = encode_voltage_states(&[(600_000_000, 565), (972_000_000, 565), (2_064_000_000, 721)]);
        assert_eq!(decode_voltage_states(&ecpu), vec![600.0, 972.0, 2064.0]);

        // M1-M3 GPU table with leading 0 Hz OFF entry
        let gpu = encode_voltage_states(&[(0, 400), (388_800_000, 625), (1_296_000_000, 890)]);
        assert_eq!(decode_voltage_states(&gpu), vec![388.8, 1296.0]);

        // M4+ kHz encoding (clocks above 4.29 GHz fit in u32)
        let m4_pcpu = encode_voltage_states(&[(1_260_000, 600), (4_404_000, 1050)]);
        assert_eq!(decode_voltage_states(&m4_pcpu), vec![1260.0, 4404.0]);

        // Trailing partial bytes are ignored without panicking
        let mut partial = ecpu.clone();
        partial.extend_from_slice(&[0xaa, 0xbb, 0xcc]);
        assert_eq!(decode_voltage_states(&partial), vec![600.0, 972.0, 2064.0]);

        // Non-frequency tables (small indices like voltage-states0) and empty inputs return empty
        let indices = encode_voltage_states(&[(0, 0), (1, 0), (2, 0)]);
        assert!(decode_voltage_states(&indices).is_empty());
        assert!(decode_voltage_states(&[]).is_empty());
        assert!(decode_voltage_states(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn dvfs_weighted_mhz_math() {
        // Active-residency weighted mean across E and P clusters:
        // ECPU: 25% at 600 MHz, 75% at 2064 MHz (res 100 + 300)
        // PCPU: 50% IDLE, 50% at 3228 MHz (active res 200)
        let weighted = 100.0 * 600.0 + 300.0 * 2064.0 + 200.0 * 3228.0;
        let active = 100.0 + 300.0 + 200.0;
        let mhz = weighted_mhz(weighted, active, active, false).unwrap();
        assert!((mhz - (60_000.0 + 619_200.0 + 645_600.0) / 600.0).abs() < 1e-6);

        // GPU active 10% at 1296 MHz, 90% OFF -> reports active effective clock 1296 MHz
        assert_eq!(weighted_mhz(10.0 * 1296.0, 10.0, 100.0, true), Some(1296.0));
        // GPU 100% OFF with known table -> 0 MHz (zero_when_idle = has_table && gpu_busy == 0.0)
        assert_eq!(weighted_mhz(0.0, 0.0, 100.0, true), Some(0.0));
        // GPU 100% active in an unmapped P-state (gpu_busy > 0, gpu_freq_res == 0) -> None (not 0 MHz)
        assert_eq!(weighted_mhz(0.0, 0.0, 100.0, false), None);
        // GPU 100% OFF without table (or no residency observed) -> None
        assert_eq!(weighted_mhz(0.0, 0.0, 0.0, true), None);
        // CPU with zero active residency -> None
        assert_eq!(weighted_mhz(0.0, 0.0, 0.0, false), None);
    }

    #[test]
    fn per_core_temp_sensor_mapping() {
        assert_eq!(parse_mtr_core_sensor("eACC MTR Temp Sensor0"), Some((false, 0, 0)));
        assert_eq!(parse_mtr_core_sensor("eACC0 MTR Temp Sensor3"), Some((false, 0, 3)));
        assert_eq!(parse_mtr_core_sensor("pACC MTR Temp Sensor4"), Some((true, 0, 4)));
        assert_eq!(parse_mtr_core_sensor("pACC1 MTR Temp Sensor2"), Some((true, 1, 2)));
        assert_eq!(parse_mtr_core_sensor("GPU MTR Temp Sensor0"), None);
        assert_eq!(parse_mtr_core_sensor("PMU tdie3"), None);
        assert_eq!(parse_mtr_core_sensor("pACC MTR Temp Sensor"), None);
        assert_eq!(classify_temp("eACC0 MTR Temp Sensor3"), Some(TempKind::Cpu));
        assert_eq!(classify_temp("pACC1 MTR Temp Sensor2"), Some(TempKind::Cpu));

        // Discovery path handles numbered clusters (eACC0/pACC1) alongside GPU/SSD sensors
        let HidTempSet { mtr_e, mtr_p, list, hid_has_mtr } = classify_hid_services([
            ("pACC1 MTR Temp Sensor2".to_string(), 10usize),
            ("eACC0 MTR Temp Sensor3".to_string(), 11),
            ("eACC0 MTR Temp Sensor0".to_string(), 12),
            ("eACC0 MTR Temp Sensor3".to_string(), 13), // duplicate key skipped
            ("pACC0 MTR Temp Sensor1".to_string(), 14),
            ("GPU MTR Temp Sensor0".to_string(), 15),
            ("NAND CH0 temp".to_string(), 16),
        ]);
        assert_eq!(hid_has_mtr, [true, true]);
        assert_eq!(mtr_e, vec![((0, 0), 12), ((0, 3), 11)]);
        assert_eq!(mtr_p, vec![((0, 1), 14), ((1, 2), 10)]);
        assert_eq!(list, vec![(15, TempKind::Gpu), (16, TempKind::Ssd)]);

        // M1 Pro / Max: 2 E-cores (c.0..1) + 8 P-cores (c.2..9)
        assert_eq!(map_core_sensors(2, 8, 2, 10), (vec![0, 1], vec![2, 3, 4, 5, 6, 7, 8, 9]));
        // Base M1: 4 E-cores (only 2 E sensors), 4 P-cores -> P-cores still start at c.4
        assert_eq!(map_core_sensors(2, 4, 4, 8), (vec![0, 1], vec![4, 5, 6, 7]));
        // M4 Pro: 4 E + 10 P with excess MTR sensors capped cleanly
        assert_eq!(map_core_sensors(6, 12, 4, 14), (vec![0, 1, 2, 3], vec![4, 5, 6, 7, 8, 9, 10, 11, 12, 13]));
        // Homogeneous CPU (n_e = 0): P-sensors start at c.0
        assert_eq!(map_core_sensors(2, 4, 0, 4), (vec![], vec![0, 1, 2, 3]));

        // Verify M1_CORE_KEYS E/P partition maps all 10 M1 Pro cores with E first
        let e_cnt = crate::sensors::M1_CORE_KEYS.iter().filter(|(_, l)| *l == "E-core").count();
        let p_cnt = crate::sensors::M1_CORE_KEYS.iter().filter(|(_, l)| *l == "P-core").count();
        assert_eq!((e_cnt, p_cnt), (2, 8));
        assert_eq!(map_core_sensors(e_cnt, p_cnt, 2, 10), (vec![0, 1], vec![2, 3, 4, 5, 6, 7, 8, 9]));

        // M6 3-tier: 6 E-cores (c.0..5), 2 S-cores (c.6..7), 4 P-cores (c.8..11)
        assert_eq!(
            map_positional_core_sensors_3tier(
                &[true; crate::sensors::M6_E_CORE_KEYS.len()],
                &[true; crate::sensors::M6_S_CORE_KEY_GROUPS.len()],
                &[true; crate::sensors::M6_P_CORE_KEYS.len()],
                6,
                2,
                12
            ),
            [vec![(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (5, 5)], vec![(0, 6), (1, 7)], vec![(0, 8), (1, 9), (2, 10), (3, 11)]]
        );
        // Missing nonterminal E key, empty S group, and missing nonterminal P key leave their
        // CPU slots unreported instead of shifting later sensors onto earlier cores
        assert_eq!(
            map_positional_core_sensors_3tier(&[true, false, true, true, false, true], &[false, true], &[true, false, true, true], 6, 2, 12),
            [vec![(0, 0), (2, 2), (3, 3), (5, 5)], vec![(1, 7)], vec![(0, 8), (2, 10), (3, 11)]]
        );
        // Excess table entries are capped to each tier's core count without crossing tiers
        assert_eq!(
            map_positional_core_sensors_3tier(&[true; 8], &[true; 4], &[true; 6], 6, 2, 12),
            [vec![(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (5, 5)], vec![(0, 6), (1, 7)], vec![(0, 8), (1, 9), (2, 10), (3, 11)]]
        );
    }

    fn collect_two() -> (Registry, Sample, Mac) {
        let mut reg = Registry::new();
        let mut m = Mac::new(&mut reg).expect("collector");
        let mut s = Sample::new();
        s.reset(reg.count(), 0);
        m.sample(&mut reg, &mut s);
        std::thread::sleep(std::time::Duration::from_millis(2100));
        s.reset(reg.count(), 0);
        m.sample(&mut reg, &mut s);
        (reg, s, m)
    }

    #[test]
    fn samples_twice() {
        let (reg, s, m) = collect_two();
        let get = |n: &str| reg.find(n).map(|id| s.get(id)).filter(|&v| v != crate::series::MISSING);
        let cpu = get("cpu").expect("cpu");
        assert!((0..=1000).contains(&cpu), "cpu {cpu}");
        assert!(get("mem.total").expect("mem.total") > 0);
        assert!(get("c.0").is_some());
        let mut info = String::new();
        m.info(&mut info);
        assert!(info.starts_with("os=macos\nfs.root=/\n"), "{info}");
        assert!(info.contains("\ncpu=") && info.contains("\nboot="), "{info}");
        assert!(get("fs.root.size").is_some() && get("mem.app").is_some());
        // registration order matches bedside
        let names: Vec<&str> = (0..reg.count() as u32).map(|i| reg.get(i).name.as_str()).collect();
        assert_eq!(&names[..10], ["cpu", "cpu.usr", "cpu.sys", "cpu.nice", "cpu.e", "cpu.p", "load1", "load5", "load15", "mem.total"]);
        assert_eq!(&names[13..17], ["mem.app", "mem.wired", "mem.comp", "mem.free"]);
        assert_eq!(names[39], "c.0");
        assert!(get("cpu.max").is_some_and(|v| (0..=1000).contains(&v)));
        assert!(get("cpu.nbusy").is_some());
        assert!(matches!(get("mem.press"), Some(1 | 2 | 4)));
        assert!(get("mem.press.pct").is_some_and(|v| (0..=100).contains(&v)));
        assert!(get("mem.dcmp").is_some() && get("mem.comp.orig").is_some());
        if !m.core_temp_ids.is_empty() {
            assert!(get("t.c.0").is_some_and(|v| (10..=150).contains(&v)));
        }
        if let Some(gt) = get("m0.t") {
            assert!((11..=150).contains(&gt), "m0.t should never report power-gated <=10 C floor: {gt}");
        }
    }

    #[test]
    fn smc_gpu_power_gated_floor_rejected_and_retained_at_init() {
        // M1 Pro idle/power-gated Tg0* sensors report 0.0 C and ~9.2 C
        assert!(!smc_plausible(b'T', 0.0));
        assert!(!smc_plausible(b'T', 9.2));
        assert!(!smc_plausible(b'T', 10.0));
        assert!(smc_plausible(b'T', 32.5));
        assert!(!smc_plausible(b'T', 150.0));

        // All power-gated -> None (triggers IOHID PMU TP*g fallback)
        assert_eq!(smc_temp_mean([0.0, 9.2, 0.0, 9.2]), None);
        // Active die sensors ignore zero/power-gated slots
        assert_eq!(smc_temp_mean([0.0, 48.0, 9.2, 52.0]), Some(50.0));

        // enumerate_smc retains power-gated GPU die temp keys for later wake-up,
        // but rejects dead/unplugged VRM or non-GPU temperature keys (and GPU
        // VRM `TC2*` never counts as a GPU die diode for the IOHID fallback).
        assert!(smc_is_gpu_die_key("gpu", b"Tg05"));
        assert!(smc_is_gpu_die_key("gpu", b"TVDG"));
        assert!(!smc_is_gpu_die_key("gpu", b"TC20"));
        assert!(!smc_is_gpu_die_key("battery", b"TG0B"));
        assert!(keep_smc_key_at_init("gpu", b"Tg05", 0.0));
        assert!(keep_smc_key_at_init("gpu", b"Tg05", 9.2));
        assert!(!keep_smc_key_at_init("gpu", b"Tg05", -5.0));
        assert!(!keep_smc_key_at_init("gpu", b"Tg05", 150.0));
        assert!(!keep_smc_key_at_init("gpu", b"TC20", 0.0));
        assert!(!keep_smc_key_at_init("gpu", b"TC20", 9.2));
        assert!(keep_smc_key_at_init("gpu", b"TC20", 46.0));
        assert!(!keep_smc_key_at_init("other", b"TaLP", 0.0));
        assert!(!keep_smc_key_at_init("other", b"TaLP", 9.2));
        assert!(keep_smc_key_at_init("other", b"TaLP", 25.0));
    }

    #[test]
    fn pressure_level_and_telemetry_watts() {
        assert_eq!(pressure_level(1), Some(1));
        assert_eq!(pressure_level(2), Some(2));
        assert_eq!(pressure_level(4), Some(4));
        assert_eq!(pressure_level(0), None);
        assert_eq!(pressure_level(3), None);
        assert_eq!(pressure_pct(100), Some(0));
        assert_eq!(pressure_pct(75), Some(25));
        assert_eq!(pressure_pct(0), Some(100));
        assert_eq!(pressure_pct(-1), None);
        assert_eq!(pressure_pct(101), None);
        assert_eq!(telemetry_watts(Some(61_234)), Some(61.234));
        assert_eq!(telemetry_watts(Some(0)), Some(0.0), "on battery");
        assert_eq!(telemetry_watts(Some(-1)), None);
        assert_eq!(telemetry_watts(None), None);
    }

    /// Prints every series of a live sample, to check the collector by eye:
    /// `cargo test --release dump_sample -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dump_sample() {
        let (reg, s, mut m) = collect_two();
        for i in 0..reg.count() as u32 {
            let sr = reg.get(i);
            let v = s.get(i);
            if v != crate::series::MISSING {
                println!("{:<16} {}", sr.name, v as f64 / sr.scale as f64);
            }
        }
        let mut info = String::new();
        m.info(&mut info);
        print!("{info}");
        // per-sample CPU cost (thread time), ~20 samples 100 ms apart
        let mut reg2 = reg;
        let mut s2 = Sample::new();
        m.set_profile(true);
        let n = 20;
        let t0 = thread_cpu_ns();
        for _ in 0..n {
            std::thread::sleep(std::time::Duration::from_millis(100));
            s2.reset(reg2.count(), 0);
            m.sample(&mut reg2, &mut s2);
        }
        let per = (thread_cpu_ns() - t0) as f64 / n as f64 / 1e3;
        println!("per-sample cpu: {per:.1} us (n={n})");
        for name in ["p.cpu", "p.gpu", "p.ane", "p.dram", "m0.u", "cpu.mhz", "m0.clk", "ane.u", "media.enc", "media.dec", "mem.bw", "t.c.0", "procs"] {
            if let Some(id) = reg2.find(name) {
                println!("  last {name} = {}", s2.get(id) as f64 / reg2.get(id).scale as f64);
            }
        }
        for (name, ns) in m.profile() {
            println!("  {name:<9} {:.1} us", ns as f64 / n as f64 / 1e3);
        }
    }

    #[test]
    fn channel_classification() {
        use ChanKind::*;
        let em = |n| classify_channel("Energy Model", "", n);
        assert_eq!(em("CPU Energy"), Cpu);
        assert_eq!(em("GPU Energy"), Gpu);
        assert_eq!(em("GPU0"), GpuN);
        assert_eq!(em("GPU SRAM0"), Skip);
        assert_eq!(em("ANE0"), Ane);
        assert_eq!(em("DRAM0"), Dram);
        assert_eq!(em("CPU Energy DTL"), Skip);
        assert_eq!(em("GPU0 DTL"), Skip);
        assert_eq!(em("ECPU0"), Skip);
        assert_eq!(classify_channel("GPU Stats", "GPU Performance States", "GPUPH"), GpuPh);
        assert_eq!(classify_channel("GPU Stats", "", "GPU0"), Skip);
        assert_eq!(classify_channel("Energy Model", "", "GPUPH"), GpuN, "an energy channel by that name is energy");
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "ECPU"), CpuDvfsE);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "ECPU0"), CpuDvfsE);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "DIE_0_ECPU"), CpuDvfsE);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "EACC"), CpuDvfsE);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "EACC0"), CpuDvfsE);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "PCPU"), CpuDvfsP);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "PCPU1"), CpuDvfsP);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "DIE_1_PCPU1"), CpuDvfsP);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "PACC0"), CpuDvfsP);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "DIE_0_PACC0"), CpuDvfsP);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "ECPM"), Skip);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "PCPM1"), Skip);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "EACC_CPM"), Skip);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "PACC0_CPM_IDLE"), Skip);
        assert_eq!(classify_channel("CPU Stats", "CPU Core Performance States", "EACC_ECPU0"), Skip);
        assert_eq!(classify_channel("CPU Stats", "CPU Core Performance States", "PACC0_PCPU0"), CpuDvfsS);
        assert_eq!(classify_channel("CPU Stats", "CPU Core Performance States", "PACC0_MCPU2"), CpuDvfsM);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "PACC0_MCPU2"), Skip);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "ECPU000"), Skip);
        assert_eq!(classify_channel("CPU Stats", "CPU Complex Performance States", "DIE__ECPU"), Skip);
        assert_eq!(classify_channel("PMP", "Energy", "EACC0"), PmpCpu);
        assert_eq!(classify_channel("PMP", "Energy", "EACC0 SRAM"), PmpCpu);
        assert_eq!(classify_channel("PMP", "Energy", "PACC0"), PmpCpu);
        assert_eq!(classify_channel("PMP", "Energy", "PACC0 SRAM"), PmpCpu);
        assert_eq!(classify_channel("PMP", "Energy", "AGX"), PmpGpu);
        assert_eq!(classify_channel("PMP", "Energy", "AGX SRAM"), PmpGpu);
        assert_eq!(classify_channel("PMP", "DCS BW", "AMCC RD+WR"), PmpMemBw);
        assert_eq!(classify_channel("PMP", "DCS BW", "RD+WR"), PmpMemBw);
        assert_eq!(classify_channel("PMP", "DCS BW", "AMCC RD"), Skip);
        assert_eq!(classify_channel("AMC Stats", "Perf Counters", "DCS"), AmcMemBw);
        assert_eq!(classify_channel("AMC Stats", "Perf Counters", "DCS RD"), Skip);
        assert_eq!(classify_channel("PMP", "SOC Floor", "EACC0"), Skip);
        assert_eq!(classify_channel("PMP", "AF BW", "AGX RD"), Skip);
        assert_eq!(classify_channel("SoC Stats", "Device States", "ANE0_SYS"), AneDev);
        assert_eq!(classify_channel("SoC Stats", "Device States", "ANE1_SYS"), AneDev);
        assert_eq!(classify_channel("SoC Stats", "Device States", "VENC_SYS"), MediaEnc);
        assert_eq!(classify_channel("SoC Stats", "Device States", "AVD_SYS"), MediaDec);
        assert_eq!(classify_channel("SoC Stats", "Device States", "ISP_SYS"), Skip);
        // Cluster Power States / ANE0 only reflects power-gate wake state, not compute utilization
        assert_eq!(classify_channel("SoC Stats", "Cluster Power States", "ANE0"), Skip);
        assert_eq!(classify_channel("SoC Stats", "Cluster Power States", "DIE_0_ANE1"), Skip);
        assert_eq!(classify_channel("SoC Stats", "Cluster Power States", "AVEMSR"), Skip);
        assert_eq!(classify_channel("SoC Stats", "Cluster Power States", "EACC"), Skip);
        // M1-family fallbacks: PMP AVE/AVD frequency floor channels
        assert_eq!(classify_channel("PMP", "AVEMSR0_AVE Flo", "AVE0"), PmpMediaEnc);
        assert_eq!(classify_channel("PMP", "AVEMSR1_AVE Flo", "DIE_1_AVE1"), PmpMediaEnc);
        assert_eq!(classify_channel("PMP", "SOC0_AVD Floor", "AVD0"), PmpMediaDec);
        assert_eq!(classify_channel("PMP", "SOC1_AVD Floor", "DIE_0_AVD1"), PmpMediaDec);
        assert_eq!(classify_channel("PMP", "FAB_AFNCX Floor", "AVE0"), Skip);
        assert_eq!(classify_channel("PMP", "DCS Floor", "AVD0"), Skip);
        assert_eq!(classify_channel("PMP", "AFR Floor", "AVE0"), Skip);
        assert_eq!(classify_channel("PMP", "AVEMSR0_MSR Flo", "MSR0"), Skip);
        assert_eq!(classify_channel("PMP", "SOC0_ANE_SYS Fl", "ANE0-BW"), Skip);
        assert!(!dvfs_state_active("OFF") && !dvfs_state_active("IDLE") && !dvfs_state_active("DOWN"));
        assert!(dvfs_state_active("P1") && dvfs_state_active("V4P0") && dvfs_state_active(""));
        assert_eq!(energy_div("nJ"), 1e9);
    }

    fn live_delta(m: &Mac) -> Option<(Cf, d::IOReport)> {
        let ior = m.ior.as_ref()?;
        let r = ior.r;
        // SAFETY: as in sample_power.
        let a = Cf::new(unsafe { (r.create_samples)(ior.sub, ior.chans.ptr(), std::ptr::null()) })?;
        std::thread::sleep(std::time::Duration::from_millis(300));
        // SAFETY: as in sample_power.
        let b = Cf::new(unsafe { (r.create_samples)(ior.sub, ior.chans.ptr(), std::ptr::null()) })?;
        // SAFETY: as in sample_power.
        Some((Cf::new(unsafe { (r.create_samples_delta)(a.ptr(), b.ptr(), std::ptr::null()) })?, r))
    }

    /// The pre-cache classification, reading every string every sample.
    fn power_delta_strings(r: &d::IOReport, items: &[CFTypeRef], dvfs: &DvfsTables, dt: f64) -> PowerDelta {
        let mut o = PowerDelta::default();
        for &it in items {
            // SAFETY: channel dictionaries of a delta sample.
            let (grp, sgrp, name) = unsafe {
                (d::to_string((r.channel_get_group)(it)), d::to_string((r.channel_get_sub_group)(it)), d::to_string((r.channel_get_channel_name)(it)))
            };
            if grp == "Energy Model" {
                if name.contains("DTL") {
                    continue;
                }
                // SAFETY: as above.
                let (unit, v) = unsafe { (d::to_string((r.channel_get_unit_label)(it)), (r.simple_get_integer_value)(it, 0)) };
                let j = energy_j(v as f64, &unit);
                if name == "CPU Energy" {
                    o.cpu_j += j;
                    o.have_cpu_energy = true;
                } else if name == "GPU Energy" {
                    o.gpu_j += j;
                    o.have_gpu_energy = true;
                } else if name.starts_with("GPU") && !name.starts_with("GPU SRAM") {
                    o.gpu0_j += j;
                    o.have_gpu0_energy = true;
                } else if name.starts_with("ANE") {
                    o.ane_j += j;
                    o.have_ane_energy = true;
                } else if name.starts_with("DRAM") {
                    o.dram_j += j;
                    o.have_dram_energy = true;
                }
            } else if grp == "GPU Stats" && name == "GPUPH" {
                let mut active_idx = 0usize;
                // SAFETY: as above.
                unsafe {
                    for k in 0..(r.state_get_count)(it) {
                        let res = (r.state_get_residency)(it, k).max(0) as f64;
                        let st = d::to_string((r.state_get_name_for_index)(it, k));
                        o.gpu_all += res;
                        if dvfs_state_active(&st) {
                            o.gpu_busy += res;
                            if let Some(&mhz) = dvfs.gpu.get(active_idx) {
                                o.gpu_freq_res += res;
                                o.gpu_freq_weighted += res * mhz;
                            }
                            active_idx += 1;
                        }
                    }
                }
            } else if grp == "CPU Stats" {
                let kind = if sgrp == "CPU Core Performance States" { classify_cpu_core_dvfs(&name) } else { classify_cpu_dvfs(&name) };
                if let Some(kind) = kind {
                    let table = if kind == ChanKind::CpuDvfsE { &dvfs.ecpu } else { &dvfs.pcpu };
                    let mut active_idx = 0usize;
                    // SAFETY: as above.
                    unsafe {
                        for k in 0..(r.state_get_count)(it) {
                            let res = (r.state_get_residency)(it, k).max(0) as f64;
                            let st = d::to_string((r.state_get_name_for_index)(it, k));
                            match kind {
                                ChanKind::CpuDvfsE => o.cpu_e_all += res,
                                ChanKind::CpuDvfsP => o.cpu_p_all += res,
                                ChanKind::CpuDvfsS => o.cpu_s_all += res,
                                ChanKind::CpuDvfsM => o.cpu_m_all += res,
                                _ => {}
                            }
                            if dvfs_state_active(&st) {
                                if let Some(&mhz) = table.get(active_idx) {
                                    match kind {
                                        ChanKind::CpuDvfsE => {
                                            o.cpu_freq_res += res;
                                            o.cpu_freq_weighted += res * mhz;
                                            o.cpu_e_res += res;
                                            o.cpu_e_weighted += res * mhz;
                                        }
                                        ChanKind::CpuDvfsP => {
                                            o.cpu_freq_res += res;
                                            o.cpu_freq_weighted += res * mhz;
                                            o.cpu_p_res += res;
                                            o.cpu_p_weighted += res * mhz;
                                        }
                                        ChanKind::CpuDvfsS => {
                                            o.cpu_s_res += res;
                                            o.cpu_s_weighted += res * mhz;
                                        }
                                        ChanKind::CpuDvfsM => {
                                            o.cpu_m_res += res;
                                            o.cpu_m_weighted += res * mhz;
                                        }
                                        _ => {}
                                    }
                                }
                                active_idx += 1;
                            }
                        }
                    }
                }
            } else if grp == "AMC Stats" && sgrp == "Perf Counters" && classify_amc_bw(&name).is_some() {
                // SAFETY: `DCS` is a simple integer byte counter.
                let v = unsafe { (r.simple_get_integer_value)(it, 0) };
                o.amc_mem_bw_bytes += v.max(0) as f64;
                o.have_amc_mem_bw = true;
            } else if grp == "PMP"
                && (sgrp == "Energy" || sgrp == "DCS BW")
                && let Some(kind) = if sgrp == "Energy" { classify_pmp_energy(&name) } else { classify_pmp_bw(&name) }
            {
                // SAFETY: as above.
                let n = unsafe { (r.state_get_count)(it) }.max(0);
                let mut uppers = Vec::with_capacity(n as usize);
                for k in 0..n {
                    // SAFETY: as above.
                    let st = unsafe { d::to_string((r.state_get_name_for_index)(it, k)) };
                    uppers.push(if kind == ChanKind::PmpMemBw { parse_pmp_bucket_gbs(&st) } else { parse_pmp_bucket_watts(&st) });
                }
                let mids = pmp_bucket_midpoints(&uppers);
                let (mut v_sum, mut cnt) = (0.0, 0.0);
                for (k, mid) in mids.into_iter().enumerate() {
                    // SAFETY: as above.
                    let res = unsafe { (r.state_get_residency)(it, k as i32) }.max(0) as f64;
                    if res > 0.0
                        && let Some(v) = mid
                    {
                        v_sum += res * v;
                        cnt += res;
                    }
                }
                let avg = pmp_channel_watts(v_sum, cnt, dt);
                match kind {
                    ChanKind::PmpCpu => {
                        o.pmp_cpu_w += avg;
                        o.have_pmp_cpu = true;
                    }
                    ChanKind::PmpGpu => {
                        o.pmp_gpu_w += avg;
                        o.have_pmp_gpu = true;
                    }
                    ChanKind::PmpMemBw => {
                        o.mem_bw_gbs += avg;
                        o.have_mem_bw = true;
                    }
                    _ => {}
                }
            } else if let Some(kind) = if grp == "SoC Stats" && sgrp == "Device States" {
                classify_soc_device(&name)
            } else if grp == "PMP" {
                classify_pmp_media(&sgrp, &name)
            } else {
                None
            } {
                // SAFETY: as above.
                unsafe {
                    for k in 0..(r.state_get_count)(it) {
                        let res = (r.state_get_residency)(it, k).max(0) as f64;
                        let st = d::to_string((r.state_get_name_for_index)(it, k));
                        let act = soc_dev_state_active(&st);
                        match kind {
                            ChanKind::AneDev => {
                                o.ane_all += res;
                                if act {
                                    o.ane_busy += res;
                                }
                            }
                            ChanKind::MediaEnc | ChanKind::PmpMediaEnc => {
                                o.media_enc_all += res;
                                if act {
                                    o.media_enc_busy += res;
                                }
                            }
                            ChanKind::MediaDec | ChanKind::PmpMediaDec => {
                                o.media_dec_all += res;
                                if act {
                                    o.media_dec_busy += res;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        o
    }

    /// The cached classification sums the same joules and residencies as
    /// reading every string, on first use, on reuse and after a stale slot.
    #[test]
    fn power_delta_matches_strings() {
        let mut reg = Registry::new();
        let m = Mac::new(&mut reg).expect("collector");
        let Some((delta, r)) = live_delta(&m) else { return };
        let dvfs = &m.ior.as_ref().unwrap().dvfs;
        let items = d::array_items(d::dict_get(delta.ptr(), &m.k.channels));
        let dt = 0.3;
        let want = power_delta_strings(&r, &items, dvfs, dt);
        let mut slots = Vec::new();
        assert_eq!(power_delta(&r, &items, &mut slots, dvfs, dt), want);
        assert_eq!(slots.len(), items.len());
        assert!(slots.iter().any(|s| matches!(s.kind, ChanKind::Cpu | ChanKind::PmpCpu)), "CPU Energy or PMP CPU Energy subscribed");
        assert_eq!(power_delta(&r, &items, &mut slots, dvfs, dt), want, "reused slots");
        // slots from another channel order are noticed and redone
        slots.rotate_left(1);
        for sl in &mut slots {
            sl.states.reverse();
        }
        assert_eq!(power_delta(&r, &items, &mut slots, dvfs, dt), want, "stale slots");
        assert_eq!(power_delta(&r, &items[1..], &mut slots, dvfs, dt), power_delta_strings(&r, &items[1..], dvfs, dt), "fewer channels");
        if !dvfs.ecpu.is_empty() || !dvfs.pcpu.is_empty() {
            let mhz = weighted_mhz(want.cpu_freq_weighted, want.cpu_freq_res, want.cpu_freq_res, false).expect("cpu.mhz");
            assert!((300.0..=6000.0).contains(&mhz), "realistic cpu.mhz: {mhz}");
        }
        if !dvfs.gpu.is_empty() {
            let clk = weighted_mhz(want.gpu_freq_weighted, want.gpu_freq_res, want.gpu_all, true).expect("m0.clk");
            assert!((0.0..=3000.0).contains(&clk), "realistic m0.clk: {clk}");
        }
    }

    /// GPU memory is read every ~5 s and the last read is reported in between.
    #[test]
    fn gpu_mem_held_between_reads() {
        let mut reg = Registry::new();
        let mut m = Mac::new(&mut reg).expect("collector");
        if m.agx == 0 {
            return;
        }
        let mut s = Sample::new();
        let mut at = |m: &mut Mac, t: u64| {
            s.reset(reg.count(), 0);
            m.sample_gpu_mem(&mut s, t);
            (s.get(m.id.gmem), s.get(m.id.gmemt))
        };
        let first = at(&mut m, 100 * SEC);
        let real = m.read_gpu_mem().expect("AGX PerformanceStatistics");
        assert_eq!(first.1, real[1] >> 20);
        // a marker value shows whether the registry is read again
        m.gmem_last = Some([7 << 20, 9 << 20]);
        for t in [101, 102, 103, 104] {
            assert_eq!(at(&mut m, t * SEC), (7, 9), "held at {t} s");
        }
        let again = at(&mut m, 105 * SEC);
        assert_eq!(again.1, real[1] >> 20, "read again after 5 s");
        assert_eq!(m.gmem_ns, 105 * SEC);
        // a failed read reports nothing rather than an old value
        m.gmem_last = None;
        assert_eq!(at(&mut m, 106 * SEC), (crate::series::MISSING, crate::series::MISSING));
    }

    #[test]
    fn ioacc_perf_stats_parsing_and_info() {
        // Intel Mac integrated GPU: Device Utilization %, inUseSystemMemory, static VRAM,totalMB
        let intel = parse_ioacc_stats([("Device Utilization %", 37), ("inUseSystemMemory", 512 << 20), ("allocSystemMemory", 1024 << 20)], Some(1536), None);
        assert_eq!(intel, IoAccStats { util_pct: Some(37), mem_used_mib: Some(512), mem_total_mib: Some(1536) });

        // AMD Radeon Pro / Thunderbolt eGPU: vramUsedBytes + VRAM,totalMB in PerformanceStatistics
        let amd = parse_ioacc_stats([("Device Utilization %", 84), ("vramUsedBytes", 3072 << 20), ("VRAM,totalMB", 8192)], Some(4096), None);
        assert_eq!(amd, IoAccStats { util_pct: Some(84), mem_used_mib: Some(3072), mem_total_mib: Some(8192) });

        // Older AMD driver: GPU Activity(%) + vramFreeBytes + static VRAM,totalsize (bytes)
        let amd_old = parse_ioacc_stats([("GPU Activity(%)", 120), ("vramFreeBytes", 1024 << 20)], None, Some(4096 << 20));
        assert_eq!(amd_old, IoAccStats { util_pct: Some(100), mem_used_mib: Some(3072), mem_total_mib: Some(4096) });

        // Shared-memory fallback when VRAM,totalMB / VRAM,totalsize are absent
        let shared = parse_ioacc_stats([("Core Utilization %", 15), ("In use system memory", 256 << 20), ("Alloc system memory", 1024 << 20)], None, None);
        assert_eq!(shared, IoAccStats { util_pct: Some(15), mem_used_mib: Some(256), mem_total_mib: Some(1024) });

        // Negative utilization / empty dictionary -> None
        let bad = parse_ioacc_stats([("Device Utilization %", -5)], None, None);
        assert_eq!(bad, IoAccStats::default());

        // Little-endian CFData integer decoding (4-byte and 8-byte)
        assert_eq!(decode_le_int(&1536u32.to_le_bytes()), Some(1536));
        assert_eq!(decode_le_int(&(8192u64 << 20).to_le_bytes()), Some(8192 << 20));
        assert_eq!(decode_le_int(&[1, 2]), None);

        // Model name decoding (CFString, NUL-terminated CFData, IOClass fallback) and vendor classification
        assert_eq!(decode_ioacc_name(Some("Intel Iris Plus Graphics"), None, "IntelAccelerator"), "Intel Iris Plus Graphics");
        assert_eq!(decode_ioacc_name(None, Some(b"AMD Radeon Pro 5500M\0\0"), "AMDRadeonX6000"), "AMD Radeon Pro 5500M");
        assert_eq!(decode_ioacc_name(None, None, "IntelAccelerator"), "IntelAccelerator");
        assert_eq!(decode_ioacc_name(None, None, ""), "GPU");
        assert_eq!(classify_ioacc_vendor("AMD Radeon Pro 5500M", "AMDRadeonX6000"), "amd");
        assert_eq!(classify_ioacc_vendor("NVIDIA GeForce GT 750M", "NVAccelerator"), "nvidia");
        assert_eq!(classify_ioacc_vendor("Intel UHD Graphics 630", "IntelAccelerator"), "other");

        // gpu.g0 / gpu_series.g0 round-trip through bedside-proto Info
        let mut info_text = String::new();
        format_ioacc_gpu_info(0, "Intel UHD Graphics 630", "other", &mut info_text);
        format_ioacc_gpu_info(1, "AMD Radeon Pro 5500M", "amd", &mut info_text);
        let parsed = bedside_proto::info::Info::parse(info_text.as_bytes());
        let gpus = parsed.gpus();
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].prefix, "g0");
        assert_eq!(gpus[0].name, "Intel UHD Graphics 630");
        assert_eq!(gpus[0].vendor, bedside_proto::info::GpuVendor::Other);
        assert_eq!((gpus[0].usage.as_deref(), gpus[0].mem_used.as_deref(), gpus[0].mem_total.as_deref()), (Some("g0.u"), Some("g0.mem"), Some("g0.memt")));
        assert_eq!(gpus[1].prefix, "g1");
        assert_eq!(gpus[1].vendor, bedside_proto::info::GpuVendor::Amd);

        // Real CFDictionary round-trip through parse_ioacc_dict
        // SAFETY: CF containers with standard callbacks; values outlive CFDictionarySetValue.
        unsafe {
            let dict = Cf::new(d::CFDictionaryCreateMutable(std::ptr::null(), 0, &d::kCFTypeDictionaryKeyCallBacks, &d::kCFTypeDictionaryValueCallBacks))
                .expect("CFDictionary");
            let put = |k: &str, v: i64| {
                let ck = d::cfstr(k);
                let cn = Cf::new(d::CFNumberCreate(std::ptr::null(), d::kCFNumberSInt64Type, &v as *const i64 as *const c_void)).expect("CFNumber");
                d::CFDictionarySetValue(dict.ptr(), ck.ptr(), cn.ptr());
            };
            put("Device Utilization %", 42);
            put("vramUsedBytes", 1024 << 20);
            assert_eq!(
                parse_ioacc_dict(dict.ptr(), Some(4096), None),
                Some(IoAccStats { util_pct: Some(42), mem_used_mib: Some(1024), mem_total_mib: Some(4096) })
            );

            // Second dict exercising alternate Intel/shared-memory keys via zero-alloc StaticCf lookup
            let dict2 = Cf::new(d::CFDictionaryCreateMutable(std::ptr::null(), 0, &d::kCFTypeDictionaryKeyCallBacks, &d::kCFTypeDictionaryValueCallBacks))
                .expect("CFDictionary");
            let put2 = |k: &str, v: i64| {
                let ck = d::cfstr(k);
                let cn = Cf::new(d::CFNumberCreate(std::ptr::null(), d::kCFNumberSInt64Type, &v as *const i64 as *const c_void)).expect("CFNumber");
                d::CFDictionarySetValue(dict2.ptr(), ck.ptr(), cn.ptr());
            };
            put2("Renderer Utilization %", 19);
            put2("inUseSystemMemory", 512 << 20);
            put2("VRAM,totalsize", 2048 << 20);
            assert_eq!(parse_ioacc_dict(dict2.ptr(), None, None), Some(IoAccStats { util_pct: Some(19), mem_used_mib: Some(512), mem_total_mib: Some(2048) }));
        }
    }

    #[test]
    fn ifmib_record_parsing_and_live_lookup() {
        assert_eq!(d::parse_ifmib_record(&[0u8; d::IFMIB_SIZE - 1]), None);
        let mut rec = [0u8; d::IFMIB_SIZE];
        rec[..3].copy_from_slice(b"en0");
        rec[20..24].copy_from_slice(&0x8863u32.to_le_bytes());
        let rx_64 = (190u64 << 30) + 12345;
        let tx_64 = (545u64 << 30) + 67890;
        rec[116..124].copy_from_slice(&rx_64.to_le_bytes());
        rec[124..132].copy_from_slice(&tx_64.to_le_bytes());
        let e = d::parse_ifmib_record(&rec).expect("valid ifmib record");
        assert_eq!(e.name, b"en0");
        assert_eq!(e.flags, 0x8863);
        assert_eq!(e.ibytes, rx_64);
        assert_eq!(e.obytes, tx_64);

        // Full 16-byte non-NUL name does not panic
        rec[..16].copy_from_slice(b"0123456789abcdef");
        assert_eq!(d::parse_ifmib_record(&rec).unwrap().name, b"0123456789abcdef");

        // Live IFMIB_IFALLDATA + IFMIB_IFDATA round-trip on lo0
        let mut buf = Vec::new();
        let mut saw_lo0 = false;
        d::for_each_if_mib(&mut buf, |entry| {
            if entry.name == b"lo0" {
                saw_lo0 = true;
            }
        });
        assert!(saw_lo0, "lo0 should appear in IFMIB_IFALLDATA");
        let lo_idx = d::name_to_index(b"lo0").expect("lo0 index");
        let mut one = [0u8; d::IFMIB_SIZE];
        let lo = d::if_mib_for(lo_idx, &mut one).expect("IFMIB_IFDATA for lo0");
        assert_eq!(lo.name, b"lo0");
        assert_eq!(d::name_to_index(b""), None);
        assert_eq!(d::name_to_index(b"a\0b"), None);
    }

    #[test]
    fn sysctl_oid_matches_sysctlbyname() {
        let oid_pg = d::SysctlOid::resolve(c"hw.pagesize").expect("hw.pagesize OID");
        assert_eq!(oid_pg.read::<u64>(), d::sysctl_int::<u64>(c"hw.pagesize"));
        let oid_sw = d::SysctlOid::resolve(c"vm.swapusage").expect("vm.swapusage OID");
        let xs = oid_sw.read::<d::XswUsage>().expect("swapusage via OID");
        let xs_by_name = d::sysctl_int::<d::XswUsage>(c"vm.swapusage").expect("swapusage by name");
        // macOS can grow swap dynamically between calls; validate each snapshot independently.
        assert!(xs.used <= xs.total && xs.avail <= xs.total);
        assert!(xs_by_name.used <= xs_by_name.total && xs_by_name.avail <= xs_by_name.total);
        assert!(d::SysctlOid::resolve(c"kern.nonexistent_bedside_sysctl_key").is_none());
    }

    #[test]
    fn zero_alloc_proc_count_matches_live_processes() {
        let n = count_procs().expect("proc_listallpids count");
        assert!((10..100_000).contains(&n), "plausible process count: {n}");
        let mut table = crate::rusage::ProcTable::default();
        assert!(table.load(), "ProcTable::load");
        let live = table.procs.len() as i64;
        assert!((n - live).abs() <= 16, "count_procs ({n}) should match live ProcTable ({live})");
    }

    /// Display backlight power (`p.display`) is read every ~5 s and held in between.
    #[test]
    fn p_disp_held_between_reads() {
        let mut reg = Registry::new();
        let mut m = Mac::new(&mut reg).expect("collector");
        if m.smc.is_none() || m.smc_disp.is_none() {
            return;
        }
        let mut s = Sample::new();
        let mut at = |m: &mut Mac, t: u64| {
            s.reset(reg.count(), 0);
            m.sample_smc(&mut s, t);
            s.get(m.id.p_disp)
        };
        let first = at(&mut m, 100 * SEC);
        assert_ne!(first, crate::series::MISSING);
        assert_eq!(m.p_disp_ns, 100 * SEC);
        // Marker value proves SMC is not re-read during the 5 s hold window
        m.p_disp_last = Some(3.7);
        for t in [101, 102, 103, 104] {
            assert_eq!(at(&mut m, t * SEC), 37, "held at {t} s");
        }
        let _again = at(&mut m, 105 * SEC);
        assert_eq!(m.p_disp_ns, 105 * SEC);
        // Failed read reports MISSING rather than stale watts
        m.p_disp_last = None;
        assert_eq!(at(&mut m, 106 * SEC), crate::series::MISSING);
    }

    /// Thermal pressure caches the last state and serves it via `notify_check`.
    #[test]
    fn thermal_pressure_notify_check_caches_value() {
        let mut reg = Registry::new();
        let mut m = Mac::new(&mut reg).expect("collector");
        if m.thermal_token.is_none() {
            return;
        }
        let mut s = Sample::new();
        s.reset(reg.count(), 0);
        m.sample_thermal(&mut s);
        let first = s.get(m.id.thermal);
        assert_ne!(first, crate::series::MISSING);
        assert_eq!(m.thermal_last, Some(first));
        // Second immediate tick serves the cached state (or a freshly refreshed
        // state if macOS actually posted a thermal transition between calls).
        s.reset(reg.count(), 0);
        m.sample_thermal(&mut s);
        let second = s.get(m.id.thermal);
        assert_ne!(second, crate::series::MISSING);
        assert_eq!(m.thermal_last, Some(second));
        assert!((0..=100).contains(&second));
    }

    #[test]
    fn corewlan_phy_and_helper_precedence() {
        use crate::macos_helper::WifiInfo;
        let mk = |power_on, associated, rssi, noise, tx_rate, channel_num, channel_band, channel_width, phy_mode| d::CoreWlanPhy {
            power_on,
            associated,
            rssi,
            noise,
            tx_rate,
            channel_num,
            channel_band,
            channel_width,
            phy_mode,
        };

        // Off or unassociated -> None
        assert_eq!(parse_corewlan_phy(mk(false, true, -55, -90, 866.0, 153, 2, 3, 6), None), None);
        assert_eq!(parse_corewlan_phy(mk(true, false, -55, -90, 866.0, 153, 2, 3, 6), None), None);
        // Associated with all zeros / invalid readings -> None
        assert_eq!(parse_corewlan_phy(mk(true, true, 0, 0, 0.0, 0, 0, 0, 0), None), None);
        assert_eq!(parse_corewlan_phy(mk(true, true, 5, 0, f64::NAN, 0, 0, 0, 0), None), None);

        // Valid associated reading with channel + PHY mode + IOReport CCA fallback
        let cw = parse_corewlan_phy(mk(true, true, -59, -87, 576.0, 153, 2, 3, 6), Some(19)).expect("corewlan");
        assert_eq!(cw.rssi, Some(-59));
        assert_eq!(cw.noise, Some(-87));
        assert_eq!(cw.tx_rate, Some(576.0));
        assert_eq!(cw.cca, Some(19));
        assert_eq!(cw.channel, "5g153/80 ax");

        // Helper takes strict precedence over CoreWLAN when active
        let helper = WifiInfo { rssi: Some(-52), noise: Some(-91), tx_rate: Some(1200.0), cca: Some(12), channel: "36 (5GHz, 80MHz)".into() };
        let resolved = resolve_wifi(Some(&helper), Some(&cw)).expect("helper wins");
        assert_eq!(resolved, helper);

        // Partial helper fills missing fields (including channel & cca) from CoreWLAN/IOReport
        let partial = WifiInfo { rssi: Some(-53), noise: None, tx_rate: None, cca: None, channel: String::new() };
        let merged = resolve_wifi(Some(&partial), Some(&cw)).expect("merged");
        assert_eq!(merged.rssi, Some(-53));
        assert_eq!(merged.noise, Some(-87));
        assert_eq!(merged.tx_rate, Some(576.0));
        assert_eq!(merged.cca, Some(19));
        assert_eq!(merged.channel, "5g153/80 ax");

        // Without helper (None or empty), CoreWLAN supplies PHY + channel + CCA
        assert_eq!(resolve_wifi(None, Some(&cw)), Some(cw.clone()));
        assert_eq!(resolve_wifi(Some(&WifiInfo::default()), Some(&cw)), Some(cw));

        // Neither available -> None
        assert_eq!(resolve_wifi(None, None), None);
        assert_eq!(resolve_wifi(Some(&WifiInfo::default()), None), None);

        // Live CoreWLAN dynamic lookup on macOS should load cleanly without sudo
        let loaded = d::CoreWlan::load().expect("CoreWLAN framework loads on macOS");
        if let Some(phy) = loaded.read_phy()
            && let Some(w) = parse_corewlan_phy(phy, None)
        {
            if let Some(r) = w.rssi {
                assert!((-128..0).contains(&r), "plausible rssi: {r}");
            }
            if let Some(n) = w.noise {
                assert!((-128..0).contains(&n), "plausible noise: {n}");
            }
            if let Some(rate) = w.tx_rate {
                assert!(rate > 0.0 && rate < 100_000.0, "plausible tx_rate: {rate}");
            }
        }
    }

    #[test]
    fn desktop_psu_loss_and_wall_estimate_conversion() {
        // Real Mac mini M6 PowerTelemetryData values:
        // idle: SystemLoad=1077 mW (SysEnC=299 uWh), EffLoss=453 uWh -> WallEst=752 uWh (~2.71 W)
        assert!((telemetry_uwh_watts(Some(453)).unwrap() - 1.6308).abs() < 1e-9);
        assert!((telemetry_uwh_watts(Some(752)).unwrap() - 2.7072).abs() < 1e-9);
        // 12-core burn: SystemLoad=16059 mW (SysEnC=4460 uWh), EffLoss=597 uWh -> WallEst=5057 uWh (~18.21 W)
        assert!((telemetry_uwh_watts(Some(597)).unwrap() - 2.1492).abs() < 1e-9);
        assert!((telemetry_uwh_watts(Some(5057)).unwrap() - 18.2052).abs() < 1e-9);
        // Absent, zero, negative, or implausibly large values are rejected
        assert_eq!(telemetry_uwh_watts(None), None);
        assert_eq!(telemetry_uwh_watts(Some(0)), None);
        assert_eq!(telemetry_uwh_watts(Some(-10)), None);
        assert_eq!(telemetry_uwh_watts(Some(200_000)), None);

        // Desktop Mac (no battery) adds internal PSU loss to SMC PSTR;
        // battery-equipped MacBook keeps DC PSTR untouched.
        assert!((desktop_wall_watts(1.15, false, Some(1.6308)) - 2.7808).abs() < 1e-9);
        assert!((desktop_wall_watts(1.15, false, None) - 1.15).abs() < 1e-9);
        assert!((desktop_wall_watts(8.7, true, Some(1.6308)) - 8.7).abs() < 1e-9);
    }

    #[test]
    fn soc_devices_pmp_bw_core_dvfs_and_helper_power_merge() {
        // ANE / Media device states
        assert_eq!(classify_soc_device("ANE_SYS"), Some(ChanKind::AneDev));
        assert_eq!(classify_soc_device("ANE0_SYS"), Some(ChanKind::AneDev));
        assert_eq!(classify_soc_device("ANE1_SYS"), Some(ChanKind::AneDev));
        assert_eq!(classify_soc_device("DIE_0_ANE0_SYS"), Some(ChanKind::AneDev));
        assert_eq!(classify_soc_device("VENC_SYS"), Some(ChanKind::MediaEnc));
        assert_eq!(classify_soc_device("AVE0_SYS"), Some(ChanKind::MediaEnc));
        assert_eq!(classify_soc_device("AVD_SYS"), Some(ChanKind::MediaDec));
        assert_eq!(classify_soc_device("ANE0_CPU"), None);
        assert_eq!(classify_soc_device("ISP_SYS"), None);
        assert_eq!(classify_pmp_media("AVEMSR0_AVE Flo", "AVE0"), Some(ChanKind::PmpMediaEnc));
        assert_eq!(classify_pmp_media("SOC0_AVD Floor", "AVD0"), Some(ChanKind::PmpMediaDec));
        assert_eq!(classify_pmp_media("DCS Floor", "AVE0"), None);
        assert!(
            !soc_dev_state_active("PWROFF")
                && !soc_dev_state_active("CLKOFF")
                && !soc_dev_state_active("INACT")
                && !soc_dev_state_active("FMIN")
                && !soc_dev_state_active("VMIN")
                && soc_dev_state_active("RUNMAX")
                && soc_dev_state_active("ACT")
                && soc_dev_state_active("FNOM")
                && soc_dev_state_active("FMAX")
        );

        // M6 per-core Super / Performance DVFS channels
        assert_eq!(classify_cpu_core_dvfs("PACC0_PCPU0"), Some(ChanKind::CpuDvfsS));
        assert_eq!(classify_cpu_core_dvfs("DIE_1_PACC0_PCPU1"), Some(ChanKind::CpuDvfsS));
        assert_eq!(classify_cpu_core_dvfs("PACC0_MCPU2"), Some(ChanKind::CpuDvfsM));
        assert_eq!(classify_cpu_core_dvfs("EACC_ECPU0"), None);
        assert_eq!(classify_cpu_core_dvfs("PACC0_CPM"), None);

        // PMP DCS BW histogram labels & AMC Stats exact byte counter
        assert_eq!(classify_pmp_bw("AMCC RD+WR"), Some(ChanKind::PmpMemBw));
        assert_eq!(classify_pmp_bw("RD+WR"), Some(ChanKind::PmpMemBw));
        assert_eq!(classify_pmp_bw("DIE_0_AMCC RD+WR"), Some(ChanKind::PmpMemBw));
        assert_eq!(classify_pmp_bw("AMCC RD"), None);
        assert_eq!(classify_amc_bw("DCS"), Some(ChanKind::AmcMemBw));
        assert_eq!(classify_amc_bw("DIE_0_DCS"), Some(ChanKind::AmcMemBw));
        assert_eq!(classify_amc_bw("DCS RD"), None);
        assert_eq!(parse_pmp_bucket_gbs("   4GB/s"), Some(4.0));
        assert_eq!(parse_pmp_bucket_gbs(" 100GB/s"), Some(100.0));
        assert_eq!(parse_pmp_bucket_gbs("12W"), None);

        // Power rail merge precedence: Energy Model > helper powermetrics > PMP histogram
        let helper = crate::macos_helper::PowerInfo { cpu_w: Some(0.45), gpu_w: Some(0.20), ane_w: Some(1.10), dram_w: Some(0.30) };
        let m6_delta = PowerDelta {
            have_gpu_energy: true,
            gpu_j: 0.8, // 0.2 W over 4s
            have_pmp_cpu: true,
            pmp_cpu_w: 0.60,
            ..Default::default()
        };
        assert_eq!(merge_power_rails(&m6_delta, 4.0, Some(&helper)), [Some(0.45), Some(0.20), Some(1.10), Some(0.30)]);
        // Without helper, falls back to PMP for CPU and omits absent ANE/DRAM
        assert_eq!(merge_power_rails(&m6_delta, 4.0, None), [Some(0.60), Some(0.20), None, None]);
        // With direct Energy Model (M1-M5), Energy Model wins over helper
        let m1_delta = PowerDelta {
            have_cpu_energy: true,
            cpu_j: 4.0,
            have_gpu_energy: true,
            gpu_j: 2.0,
            have_ane_energy: true,
            ane_j: 0.4,
            have_dram_energy: true,
            dram_j: 1.6,
            ..Default::default()
        };
        assert_eq!(merge_power_rails(&m1_delta, 4.0, Some(&helper)), [Some(1.0), Some(0.5), Some(0.1), Some(0.4)]);
    }

    #[test]
    fn disk_iops_ifmib_packets_and_tcp_parsers() {
        // Disk IOPS + latency math (ns -> ms)
        let (rio, wio, await_ms) = disk_io_since([300, 600, 300_000_000], [150, 300, 150_000_000], 30.0);
        assert!((rio - 5.0).abs() < 1e-9);
        assert!((wio - 10.0).abs() < 1e-9);
        // 150 ms across 450 ops -> 0.3333 ms
        assert!((await_ms.unwrap() - (150.0 / 450.0)).abs() < 1e-9);
        assert_eq!(disk_io_since([10, 20, 0], [10, 20, 0], 30.0), (0.0, 0.0, None));
        assert!((slow_rate(15, 30.0) - 0.5).abs() < 1e-9);
        assert_eq!(slow_rate(3750, 30.0), 130.0); // 125 -> 2 sig figs

        // IFMIB packet/error/drop offsets inside 180-byte struct ifmibdata
        let mut rec = [0u8; d::IFMIB_SIZE];
        rec[..3].copy_from_slice(b"en1");
        rec[20..24].copy_from_slice(&1u32.to_le_bytes());
        rec[76..84].copy_from_slice(&1000u64.to_le_bytes()); // ipackets
        rec[84..92].copy_from_slice(&2u64.to_le_bytes()); // ierrors
        rec[92..100].copy_from_slice(&2000u64.to_le_bytes()); // opackets
        rec[100..108].copy_from_slice(&3u64.to_le_bytes()); // oerrors
        rec[116..124].copy_from_slice(&500_000u64.to_le_bytes()); // ibytes
        rec[124..132].copy_from_slice(&600_000u64.to_le_bytes()); // obytes
        rec[148..156].copy_from_slice(&4u64.to_le_bytes()); // iqdrops
        let e = d::parse_ifmib_record(&rec).expect("parsed ifmib");
        assert_eq!((e.ipackets, e.opackets, e.ierrors, e.oerrors, e.iqdrops), (1000, 2000, 2, 3, 4));

        // tcpstat parser
        let mut ts = [0u8; 912];
        ts[0..4].copy_from_slice(&939u32.to_le_bytes());
        ts[4..8].copy_from_slice(&827u32.to_le_bytes());
        ts[72..76].copy_from_slice(&613u32.to_le_bytes());
        assert_eq!(d::parse_tcpstat_bytes(&ts), Some((613, 939, 827)));

        // pcblist parser (24-byte header + two 524-byte xtcpcb records + 24-byte trailer)
        let mut pcb = vec![0u8; 24 + 524 * 2 + 24];
        pcb[0..4].copy_from_slice(&24u32.to_le_bytes());
        pcb[24..28].copy_from_slice(&524u32.to_le_bytes());
        pcb[24 + 244..24 + 248].copy_from_slice(&4i32.to_le_bytes()); // ESTABLISHED
        pcb[548..552].copy_from_slice(&524u32.to_le_bytes());
        pcb[548 + 244..548 + 248].copy_from_slice(&1i32.to_le_bytes()); // LISTEN
        pcb[1072..1076].copy_from_slice(&24u32.to_le_bytes());
        assert_eq!(d::parse_pcblist_established(&pcb), Some(1));
        assert_eq!(d::parse_pcblist_established(&[0u8; 48]), None);
    }

    /// CPU per call of the parts sampled on the collector's tick:
    /// `cargo test --release call_costs -- --ignored --nocapture`.
    #[test]
    fn mac_net_detail_omits_unmeasured_txdrop() {
        assert!(!MAC_NET_DETAIL.contains(&"txdrop"));
        assert_eq!(MAC_NET_DETAIL, ["rxpk", "txpk", "rxerr", "txerr", "rxdrop"]);
    }

    #[test]
    fn advance_tcp_rates_uses_capture_timestamps_and_resets_on_failure() {
        let mut prev = None;
        let mut from_helper = false;
        let mut retrans_held = None;

        // First helper snapshot seeds baseline only.
        let s0 = d::TcpStats { estab: 10, retrans: 100, active: 1000, passive: 500 };
        assert_eq!(advance_tcp_rates(&mut prev, &mut from_helper, &mut retrans_held, Some((true, 100 * SEC, s0))), Some((10, None)));
        assert_eq!(retrans_held, None);

        // Same cached snapshot timestamp on next tick: no bogus 0/s delta.
        assert_eq!(advance_tcp_rates(&mut prev, &mut from_helper, &mut retrans_held, Some((true, 100 * SEC, s0))), Some((10, None)));
        assert_eq!(retrans_held, None);

        // New helper snapshot 31 s later: divides by actual 31 s elapsed (exact 100/s active).
        let s1 = d::TcpStats { estab: 12, retrans: 131, active: 4100, passive: 1120 };
        let (estab, rates) = advance_tcp_rates(&mut prev, &mut from_helper, &mut retrans_held, Some((true, 131 * SEC, s1))).unwrap();
        assert_eq!(estab, 12);
        let (active, passive) = rates.unwrap();
        assert!((active - 100.0).abs() < 1e-6, "active={active}");
        assert!((passive - 20.0).abs() < 1e-6, "passive={passive}");
        assert!((retrans_held.unwrap() - 1.0).abs() < 1e-6);

        // Re-seeing s1 before helper polls again preserves retrans_held and emits no new delta.
        assert_eq!(advance_tcp_rates(&mut prev, &mut from_helper, &mut retrans_held, Some((true, 131 * SEC, s1))), Some((12, None)));
        assert!((retrans_held.unwrap() - 1.0).abs() < 1e-6);

        // Failed read clears baseline and held retransmits so recovery never inflates rates.
        assert_eq!(advance_tcp_rates(&mut prev, &mut from_helper, &mut retrans_held, None), None);
        assert_eq!(prev, None);
        assert_eq!(retrans_held, None);

        // Recovery after failure starts fresh baseline without emitting an inflated delta.
        let s2 = d::TcpStats { estab: 15, retrans: 500, active: 9000, passive: 3000 };
        assert_eq!(advance_tcp_rates(&mut prev, &mut from_helper, &mut retrans_held, Some((true, 195 * SEC, s2))), Some((15, None)));
        assert_eq!(retrans_held, None);

        // Switching source (helper -> direct) resets baseline cleanly.
        let s3 = d::TcpStats { estab: 16, retrans: 530, active: 9300, passive: 3300 };
        assert_eq!(advance_tcp_rates(&mut prev, &mut from_helper, &mut retrans_held, Some((false, 225 * SEC, s3))), Some((16, None)));
        assert!(!from_helper);
        assert_eq!(retrans_held, None);
    }

    #[test]
    fn first_level_intr_channel_filter() {
        assert!(is_first_level_intr_channel("               First Level Interrupt Handler Count"));
        assert!(is_first_level_intr_channel("First Level Interrupt Handler Count"));
        assert!(!is_first_level_intr_channel("              Second Level Interrupt Handler Count"));
        assert!(!is_first_level_intr_channel("        First Level Interrupt Handler Time (MATUs)"));
        assert!(!is_first_level_intr_channel("   Second Level Interrupt Handler CPU Time (MATUs)"));
        assert!(!is_first_level_intr_channel("Second Level Interrupt Handler System Time (MATUs)"));
    }

    #[test]
    fn live_system_thread_count_and_task_info() {
        let threads = d::system_thread_count(d::mach_host_self()).expect("system thread count");
        assert!(threads >= 10, "expected >= 10 system threads, got {threads}");
        let (self_threads, self_csw) = d::read_task_info(std::process::id() as c_int).expect("self task info");
        assert!(self_threads >= 1, "expected >= 1 thread for self, got {self_threads}");
        assert!(self_csw >= 1, "expected >= 1 context switch for self, got {self_csw}");
    }

    #[test]
    #[ignore]
    fn call_costs() {
        fn per(n: u32, mut f: impl FnMut()) -> f64 {
            let t0 = thread_cpu_ns();
            for _ in 0..n {
                f();
            }
            (thread_cpu_ns() - t0) as f64 / n as f64 / 1e3
        }
        let mut reg = Registry::new();
        let m = Mac::new(&mut reg).expect("collector");
        let n = 2000;
        println!(
            "AGX PerformanceStatistics read: {:.2} us",
            per(n, || {
                std::hint::black_box(m.read_gpu_mem());
            })
        );
        for dk in &m.disks {
            println!(
                "disk_stats {}: {:.2} us",
                dk.name,
                per(n, || {
                    std::hint::black_box(m.disk_stats(dk.obj));
                })
            );
        }
        let Some((delta, r)) = live_delta(&m) else { return };
        let items = d::array_items(d::dict_get(delta.ptr(), &m.k.channels));
        println!("IOReport channels: {}", items.len());
        let dvfs = &m.ior.as_ref().unwrap().dvfs;
        println!(
            "power loop, strings: {:.2} us",
            per(n, || {
                std::hint::black_box(power_delta_strings(&r, &items, dvfs, 0.3));
            })
        );
        let mut slots = Vec::new();
        println!(
            "power loop, cached: {:.2} us",
            per(n, || {
                std::hint::black_box(power_delta(&r, &items, &mut slots, dvfs, 0.3));
            })
        );
        let mut buf = [0u8; 256];
        // SAFETY: a channel dictionary of the delta.
        let name = unsafe { (r.channel_get_channel_name)(items[0]) };
        println!(
            "to_string: {:.3} us",
            per(n * 10, || {
                std::hint::black_box(d::to_string(name));
            })
        );
        println!(
            "to_str: {:.3} us",
            per(n * 10, || {
                std::hint::black_box(d::to_str(name, &mut buf).len());
            })
        );
    }

    #[test]
    fn info_dirty_tracks_poller_state_without_blocking_on_hung_helper() {
        use std::io::{BufRead as _, BufReader, Write as _};
        let mut reg = Registry::new();
        let mut m = Mac::new(&mut reg).expect("collector");

        // Case 1: Hung helper socket — once the background poller finishes its
        // first attempt, info_dirty() and info() must never block.
        let hung_dir = crate::store::TmpDir::new("mih");
        let hung_sock = hung_dir.0.join("s");
        let hung_l = std::os::unix::net::UnixListener::bind(&hung_sock).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        let hung_t = std::thread::spawn(move || {
            let _ = hung_l.set_nonblocking(true);
            let mut held = Vec::new();
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok((c, _)) = hung_l.accept() {
                    held.push(c);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            drop(held);
        });

        m.wifi = crate::macos_helper::WifiPoller::new(hung_sock.to_string_lossy().into_owned());
        m.wifi.set_need_wifi(false);
        m.last_helper_info = (false, false, false);
        assert!(!m.info_dirty());
        let _ = m.wifi.latest();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !m.wifi.has_probed() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(m.wifi.has_probed());
        assert!(m.info_dirty(), "first completed probe should mark INFO dirty once");
        let t0 = std::time::Instant::now();
        for _ in 0..50 {
            assert!(!m.info_dirty());
        }
        let mut out = String::new();
        m.info(&mut out);
        assert!(t0.elapsed() < std::time::Duration::from_millis(100), "info_dirty/info blocked: {:?}", t0.elapsed());
        assert!(!out.contains("helper=1\n"), "{out}");

        // Case 2: Live helper connects — info_dirty() flips true and info() emits helper=1.
        let live_dir = crate::store::TmpDir::new("mil");
        let live_sock = live_dir.0.join("s");
        let live_l = std::os::unix::net::UnixListener::bind(&live_sock).unwrap();
        let live_t = std::thread::spawn(move || {
            let (mut c, _) = live_l.accept().unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                match line.trim() {
                    "V" => {
                        let _ = c.write_all(format!("ok {}\n\n", crate::macos_helper::HELPER_VERSION).as_bytes());
                    }
                    "C" => {
                        let _ = c.write_all(b"err unknown\n\n");
                    }
                    "T" => {
                        let _ = c.write_all(b"estab=1\nretrans=0\nactive=0\npassive=0\n\n");
                    }
                    _ => break,
                }
            }
        });

        m.wifi = crate::macos_helper::WifiPoller::new(live_sock.to_string_lossy().into_owned());
        m.wifi.set_need_wifi(false);
        let _ = m.wifi.latest();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !(m.wifi.is_active() && m.wifi.is_stale()) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(m.info_dirty(), "active + stale transition should mark INFO dirty");
        assert!(!m.info_dirty());
        out.clear();
        m.info(&mut out);
        assert!(out.contains("helper=1\n"), "{out}");
        assert!(out.contains("note.helper=stale"), "{out}");

        drop(m);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = hung_t.join();
        let _ = live_t.join();
    }
}
