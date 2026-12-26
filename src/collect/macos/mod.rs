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

mod ioreport;
mod sample;
mod scan;
mod sensors;

use ioreport::*;
use sample::*;
use scan::*;
use sensors::*;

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

impl Ids {
    fn register(reg: &mut Registry, ncores: usize, n_s: usize) -> (Self, Vec<u32>) {
        // Keep the exact registration order (`core_ids` before `cpu.max`..`cpu.s`)
        // so series IDs stay stable across restarts and tests.
        let mut id = Self {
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
        (id, core_ids)
    }
}

impl Keys {
    fn new() -> Self {
        Self {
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
        }
    }
}

impl BattKeys {
    fn new() -> Self {
        Self {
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
        }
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
        let (id, core_ids) = Ids::register(reg, ncores, n_s);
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
            k: Keys::new(),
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
            bk: BattKeys::new(),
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
        m.init_ioreport_metrics(reg);
        m.temps = m.init_temps(reg);
        m.init_battery_and_gpu(reg);
        m.scan(reg);
        Ok(m)
    }

    fn init_ioreport_metrics(&mut self, reg: &mut Registry) {
        let dvfs = read_dvfs_tables();
        let has_cpu_dvfs = !dvfs.ecpu.is_empty() || !dvfs.pcpu.is_empty();
        let has_gpu_dvfs = !dvfs.gpu.is_empty();
        self.ior = self.init_ioreport(dvfs);
        if let Some(ior) = &self.ior {
            if has_cpu_dvfs {
                self.cpu_mhz_id = Some(reg.add("cpu.mhz", 1));
            }
            if has_gpu_dvfs {
                self.gpu_clk_id = Some(reg.add("m0.clk", 1));
            }
            if ior.has_cpu_e_dvfs && !ior.dvfs.ecpu.is_empty() {
                self.cpu_e_mhz_id = Some(reg.add("cpu.e.mhz", 1));
            }
            if ior.has_cpu_p_dvfs && !ior.dvfs.pcpu.is_empty() {
                self.cpu_p_mhz_id = Some(reg.add("cpu.p.mhz", 1));
            }
            if ior.has_cpu_s_dvfs && !ior.dvfs.pcpu.is_empty() {
                self.cpu_s_mhz_id = Some(reg.add("cpu.s.mhz", 1));
            }
            if ior.has_ane_dev {
                self.ane_u_id = Some(reg.add("ane.u", 1));
            }
            if ior.has_media_enc {
                self.media_enc_id = Some(reg.add("media.enc", 1));
            }
            if ior.has_media_dec {
                self.media_dec_id = Some(reg.add("media.dec", 1));
            }
            if ior.has_mem_bw {
                self.mem_bw_id = Some(reg.add("mem.bw", 10));
            }
        }
        if let Some(r) = self.ior.as_ref().map(|ior| ior.r).or_else(d::IOReport::load) {
            self.ior_intr = self.init_ioreport_intr(r, reg);
        }
    }

    fn init_battery_and_gpu(&mut self, reg: &mut Registry) {
        // SAFETY: literal class name; the matching dictionary is consumed by the call.
        self.batt = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"AppleSmartBattery".as_ptr())) };
        if self.batt != 0 {
            // Desktop Macs (Mac mini / Studio) expose AppleSmartBattery for
            // PowerTelemetryData with BatteryInstalled = false and MaxCapacity = 0.
            let k_inst = d::cfstr("BatteryInstalled");
            self.has_batt = match d::io_property(self.batt, &k_inst).and_then(|p| d::to_i64(p.ptr())) {
                Some(v) => v != 0,
                None => d::io_property(self.batt, &self.k.max_cap).and_then(|p| d::to_i64(p.ptr())).is_some_and(|v| v > 0),
            };
            if !self.has_batt
                && let Some(t) = d::io_property(self.batt, &self.k.telemetry)
            {
                self.psu_loss_last = telemetry_uwh_watts(d::dict_i64(t.ptr(), &self.k.eff_loss));
            }
        }
        self.init_smc(reg);
        if self.has_batt {
            self.batt_w_id = Some(reg.add("batt.w", 10));
        }
        if self.batt != 0 {
            self.p_in_id = Some(reg.add("p.in", 10));
        }
        self.init_fans(reg);
        // SAFETY: literal class name; the matching dictionary is consumed by the call.
        self.agx = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"AGXAccelerator".as_ptr())) };
        if self.agx != 0 {
            let k_gc = d::cfstr("gpu-core-count");
            self.gpu_cores = d::io_property(self.agx, &k_gc).and_then(|p| d::to_i64(p.ptr())).filter(|&c| c > 0 && c <= 256).map(|c| c as u32);
        }
        if self.ior.is_none() && self.agx == 0 {
            self.init_ioacc_gpus(reg);
        }
        let mut tok: c_int = 0;
        // SAFETY: literal notification name; tok is a valid out-pointer.
        if unsafe { d::notify_register_check(c"com.apple.system.thermalpressurelevel".as_ptr(), &mut tok) } == 0 {
            self.thermal_token = Some(tok);
        }
    }

    // ------------------------------------------------------------ setup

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
        let mut partial = ecpu;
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
        assert!(smc_is_gpu_die_key("gpu", *b"Tg05"));
        assert!(smc_is_gpu_die_key("gpu", *b"TVDG"));
        assert!(!smc_is_gpu_die_key("gpu", *b"TC20"));
        assert!(!smc_is_gpu_die_key("battery", *b"TG0B"));
        assert!(keep_smc_key_at_init("gpu", *b"Tg05", 0.0));
        assert!(keep_smc_key_at_init("gpu", *b"Tg05", 9.2));
        assert!(!keep_smc_key_at_init("gpu", *b"Tg05", -5.0));
        assert!(!keep_smc_key_at_init("gpu", *b"Tg05", 150.0));
        assert!(!keep_smc_key_at_init("gpu", *b"TC20", 0.0));
        assert!(!keep_smc_key_at_init("gpu", *b"TC20", 9.2));
        assert!(keep_smc_key_at_init("gpu", *b"TC20", 46.0));
        assert!(!keep_smc_key_at_init("other", *b"TaLP", 0.0));
        assert!(!keep_smc_key_at_init("other", *b"TaLP", 9.2));
        assert!(keep_smc_key_at_init("other", *b"TaLP", 25.0));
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
