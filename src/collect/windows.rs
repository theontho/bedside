//! Windows collector, from the Win32 and Native APIs (no WMI, no PDH, no
//! administrator rights):
//!
//! - CPU per logical processor: NtQuerySystemInformation(SystemProcessor-
//!   PerformanceInformation); user and system split, busiest core.
//! - Load average: Windows keeps none. `load1/5/15` are the Unix formula
//!   (exponentially damped over 1, 5 and 15 minutes) applied to the number
//!   of runnable threads (running or ready) counted every 5 s, as the Unix
//!   kernels sample it,
//!   from the system process list, which also gives `procs`.
//! - Memory: GlobalMemoryStatusEx and GetPerformanceInfo. `mem.avail` is
//!   Windows' available memory (free, zeroed and standby pages), `mem.wired`
//!   the non-paged kernel pool, `mem.cache` the system cache (the standby
//!   list and the cache's working set), `mem.free` available less that
//!   cache (a lower bound); the page files are `swap.*`.
//! - Disks: IOCTL_DISK_PERFORMANCE on each \\.\PhysicalDriveN (bytes read
//!   and written, busy % from the idle time), plus drive temperatures via
//!   IOCTL_STORAGE_QUERY_PROPERTY (StorageDeviceTemperatureProperty) every 5 s.
//! - Network: GetIfTable2 (physical adapters and Tailscale), plus Wi-Fi RSSI
//!   and link rate via dynamically loaded `wlanapi.dll` every 10 s.
//! - Filesystems: fixed drives (collect::fs). Battery: GetSystemPowerStatus
//!   plus unprivileged IOCTL_BATTERY_* details for `batt.w` and the sensors
//!   panel. Paging: `majflt` and `swap.out`
//!   from NtQuerySystemInformation(SystemPerformanceInformation), and
//!   `procs.blk` from paging-blocked thread wait reasons.
//! - GPUs: NVIDIA GPUs via dynamically loaded `nvml.dll` (utilization, VRAM,
//!   power, clocks, throttle reasons, fan, P-state, NVENC/NVDEC, and GPU
//!   sensors); AMD, Intel and virtual GPUs (or NVIDIA when `nvml.dll` is
//!   absent) via dynamically loaded `dxgi.dll` and `gdi32.dll` D3DKMT
//!   (utilization and dedicated/shared VRAM, skipping software renderers).
//! - PerfLib V2 (where provided): ACPI zone temperatures, Energy Meter
//!   rails and per-core Actual Frequency (fallback: CallNtPowerInformation).
//!   No general chassis fan reader.
use super::nvml::{self, Nvml};
use super::parse::core_summary;
use super::smart_raw::SmartHealth;
use super::storage_health::{ROT_SMART_REFRESH_NS, SMART_REFRESH_NS};
use super::wingpu::{self, WinGpu, WinNpu};
use super::winperf::{Queries, Readings};
use super::winsensors::{self, CpuClusters, DriveTemps, SysPerfCounters, SystemPowerFallback, WifiSample, WinBatteryReader, WinWifi};
use super::{Prof, clean_cpu_name, kib_per_s};
use crate::collect::fs::Fs;
use crate::sensors::Battery;
use crate::series::{Registry, Sample};
use crate::sys;
use crate::win::Handle;
use crate::win::ffi::*;
use std::io;
use std::sync::{Arc, Condvar, Mutex};

const MAX_CORES: usize = 1024;
const MAX_DISKS: usize = 64;
const MAX_NETS: usize = 64;
const RESCAN_NS: u64 = 60_000_000_000;
const MEDIUM_NS: u64 = 5_000_000_000;
const SLOW_DEV_NS: u64 = 10_000_000_000;
/// Slow rate series (disk IOPS/await, net packets/errors/drops, TCP, ctxt, threads)
const STAT30_NS: u64 = 30_000_000_000;
/// The system process list (processes, threads, load) is read this
/// often: it is the costliest call here, a few ms with ~1000 threads.
const LOAD_NS: u64 = 5_000_000_000;
const PHASES: [&str; 6] = ["cpu", "procs", "mem", "disk+net", "gpu", "other"];
/// SystemPageFileInformation
const PAGE_FILE_INFORMATION: u32 = 18;

#[derive(Default)]
struct Ids {
    cpu: u32,
    usr: u32,
    sys: u32,
    irq: u32,
    intr: u32,
    ctxt: u32,
    load1: u32,
    load5: u32,
    load15: u32,
    run: u32,
    blk: u32,
    mtotal: u32,
    mavail: u32,
    mused: u32,
    mcache: u32,
    mfree: u32,
    mwired: u32,
    mapp: u32,
    mcomp: u32,
    mpress: u32,
    mpress_pct: u32,
    swused: u32,
    swtotal: u32,
    swin: u32,
    swout: u32,
    majflt: u32,
    procs: u32,
    procs_threads: u32,
    cmax: u32,
    cbusy: u32,
    mhz: u32,
}

/// Target SATA/ATA drive descriptor handed to [`SmartPoller`].
#[derive(Clone)]
struct SataDiskTarget {
    num: usize,
    name: String,
    rotational: bool,
}

/// Completed background SATA SMART scan consumed non-blockingly by `Win::sample`.
struct SataPollResult {
    items: Vec<(SmartHealth, bool)>,
    note_smart: &'static str,
    helper_connected: bool,
    included_rot: bool,
}

#[derive(Default)]
struct SmartPollInner {
    request: Option<(Vec<SataDiskTarget>, bool)>,
    latest: Option<SataPollResult>,
    stop: bool,
}

/// Background worker for blocking SATA SMART IOCTLs and `win-helper` IPC so
/// slow drives or an unresponsive helper never stall `Win::sample`.
/// The worker thread is spawned lazily on the first SATA disk request.
#[derive(Default)]
struct SmartPoller {
    shared: Option<Arc<(Mutex<SmartPollInner>, Condvar)>>,
}

impl SmartPoller {
    fn request(&mut self, targets: Vec<SataDiskTarget>, include_rot: bool) {
        let shared = self.shared.get_or_insert_with(|| {
            let pair = Arc::new((Mutex::new(SmartPollInner::default()), Condvar::new()));
            let bg = pair.clone();
            let _ = std::thread::Builder::new().name("bedside sata smart".into()).spawn(move || {
                let mut helper = crate::win_helper::Client::default();
                let (lock, cv) = &*bg;
                loop {
                    let req = {
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !st.stop && st.request.is_none() {
                            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        if st.stop {
                            break;
                        }
                        st.request.take()
                    };
                    let Some((disks, inc_rot)) = req else { continue };
                    let res = poll_sata_smart(&disks, inc_rot, &mut helper);
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if st.stop {
                        break;
                    }
                    st.latest = Some(res);
                }
            });
            pair
        });
        let (lock, cv) = &**shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.request = Some((targets, include_rot));
        cv.notify_one();
    }

    fn take_ready(&self) -> Option<SataPollResult> {
        let shared = self.shared.as_ref()?;
        let mut st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        st.latest.take()
    }
}

impl Drop for SmartPoller {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            let (lock, cv) = &**shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            cv.notify_one();
        }
    }
}

fn poll_sata_smart(disks: &[SataDiskTarget], include_rot: bool, helper: &mut crate::win_helper::Client) -> SataPollResult {
    let mut out = Vec::new();
    let mut partial = Vec::new();
    let mut denied = false;
    for d in disks {
        if d.rotational && !include_rot {
            continue;
        }
        match winsensors::query_sata_smart(d.num, &d.name) {
            winsensors::SataSmartResult::Ok(sh) => out.push((sh, d.rotational)),
            winsensors::SataSmartResult::Partial(sh) => {
                denied = true;
                partial.push((sh, d.rotational));
            }
            winsensors::SataSmartResult::AccessDenied => denied = true,
            winsensors::SataSmartResult::Unsupported => {}
        }
    }
    let note_smart = if denied {
        let was_connected = helper.connected();
        if !was_connected {
            helper.try_connect();
        }
        let mut helper_items = helper.query_smart(include_rot);
        if helper_items.is_none() && was_connected {
            // Helper service may have restarted since the previous cycle; reconnect once.
            helper.try_connect();
            helper_items = helper.query_smart(include_rot);
        }
        let ok = helper_items.is_some();
        winsensors::merge_sata_partial_and_helper(&mut out, partial, helper_items);
        if ok { "" } else { "SATA SMART requires Administrator or bedside-helper ('bedside service enable --helper')" }
    } else {
        winsensors::merge_sata_partial_and_helper(&mut out, partial, None);
        ""
    };
    SataPollResult { items: out, note_smart, helper_connected: helper.connected(), included_rot: include_rot }
}

struct Disk {
    num: usize,
    name: String,
    /// None for a disk people unplug: an open handle may keep Windows from
    /// letting it go, so it is opened for each reading
    h: Option<Handle>,
    /// Fixed ATA/SATA drive (queried via SATA SMART rather than NVMe protocol log)
    is_sata: bool,
    /// Rotational HDD (`StorageDeviceSeekPenaltyProperty`), sampled at 30 min SMART cadence
    rotational: bool,
    ids: [u32; 3],
    /// rio wio await (30 s averages)
    io_ids: [u32; 3],
    /// bytes read, bytes written, idle time, query time (100 ns)
    prev: Option<[u64; 4]>,
    /// ReadCount, WriteCount, ReadTime + WriteTime (100 ns) at last 30 s tick
    io_prev: Option<[u64; 3]>,
    /// lazily registered `t.<name>` series id
    temp_id: Option<u32>,
    /// None = probe on next medium tick, Some(false) = retry on 60 s rescan
    temp_supported: Option<bool>,
    /// latest parsed `StorageDeviceTemperatureProperty` snapshot (reused in place)
    temps: Option<DriveTemps>,
}

impl Disk {
    fn with_handle<T>(&self, f: impl FnOnce(HANDLE) -> T) -> Option<T> {
        match &self.h {
            Some(h) => Some(f(h.0)),
            None => open_disk(self.num).map(|h| f(h.0)),
        }
    }
}

/// `\\.\PhysicalDrive<n>`, without read or write access: no administrator
/// rights needed.
fn open_disk(n: usize) -> Option<Handle> {
    let (path, _) = winsensors::physical_drive_wide(n);
    // SAFETY: path is NUL-terminated; no security attributes or template.
    let h = unsafe { CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
    (h != INVALID_HANDLE_VALUE).then_some(Handle(h))
}

struct Net {
    luid: u64,
    index: u32,
    name: String,
    kind: &'static str,
    ids: [u32; 4],
    prev: Option<[u64; 2]>,
    /// rxpk txpk rxerr txerr rxdrop txdrop (ether/wifi only, 30 s averages)
    detail: Option<[u32; 6]>,
    prev_detail: Option<[u64; 6]>,
    /// held 30 s error/drop rates: rxerr txerr rxdrop txdrop
    err_held: [Option<f64>; 4],
    seen: bool,
    /// True when the interface disappeared (`ERROR_FILE_NOT_FOUND` or absent
    /// from `GetIfTable2`), so 1 Hz ticks skip `GetIfEntry2` until the next
    /// 60 s rescan sees it again.
    absent: bool,
    /// True when this adapter is currently paired as an Azure/Hyper-V SR-IOV
    /// VF under a Hyper-V synthetic master and excluded from sampling/info.
    suppressed: bool,
}

pub struct Win {
    pub nv: Option<Nvml>,
    gpu_reload: nvml::Reload,
    /// the gN of every GPU seen in this run
    gpu_known: Vec<(String, usize)>,
    /// more interfaces than MAX_NETS were found (logged once)
    nets_over: bool,
    /// NtQuerySystemInformationEx, for more than one processor group
    query_ex: Option<FnQueryEx>,
    nv_ids: Vec<[u32; 14]>,
    /// held between slow ticks: limit, fan, pstate, enc, dec
    nv_slow: Vec<[Option<f64>; 5]>,
    /// held between medium ticks: memory used, total (bytes)
    nv_mem: Vec<(Option<u64>, Option<u64>)>,
    last_slow_dev: Option<u64>,
    generic_gpu: Option<WinGpu>,
    /// (gN index, [u, mem, memt] series ids)
    generic_gpu_ids: Vec<(usize, [u32; 3])>,
    /// optional (gN.enc, gN.dec) series ids per generic GPU with video engines
    generic_gpu_enc_dec: Vec<(Option<u32>, Option<u32>)>,
    /// optional `gN.sm` (core clock MHz) series id per generic GPU supporting NodePerfData
    generic_gpu_sm: Vec<Option<u32>>,
    /// optional `g{gi}.t` series id for a lone generic GPU with an ACPI GPU thermal zone
    generic_gpu_temp_id: Option<u32>,
    npu: Option<WinNpu>,
    npu_ids: Option<[u32; 3]>,
    id: Ids,
    core_ids: Vec<u32>,
    cpu_clusters: CpuClusters,
    cpu_ep_ids: Option<[u32; 2]>,
    cpu_s_id: Option<u32>,
    cpu_cluster_mhz_ids: [Option<u32>; 3],
    prev: Vec<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>,
    cur: Vec<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>,
    active_cores: usize,
    ncores: usize,
    prev_ns: u64,
    prev_cpu_ns: u64,
    disks: Vec<Disk>,
    nets: Vec<Net>,
    last_scan: u64,
    last_medium: Option<u64>,
    last_stat30: u64,
    ctxt_prev: Option<u32>,
    tcp_ids: Option<[u32; 4]>,
    tcp_prev: Option<[u32; 3]>,
    power_buf: Vec<PROCESSOR_POWER_INFORMATION>,
    mhz_last: Option<f64>,
    queries: Queries,
    rapl: crate::win_helper::PowerPoller,
    readings: Readings,
    fs: Fs,
    cpu_name: String,
    boot: i64,
    load: Option<[f64; 3]>,
    last_load: Option<u64>,
    proc_buf: Vec<u64>,
    pf_buf: Vec<u64>,
    perf_buf: Vec<u64>,
    perf_prev: Option<SysPerfCounters>,
    /// WorkingSetSize (bytes) of Windows' "Memory Compression" process from scan_brief
    mem_comp_bytes: u64,
    wifi: WinWifi,
    wifi_ids: Option<[u32; 2]>,
    wifi_last: Option<WifiSample>,
    batt_ids: Option<[u32; 3]>,
    batt_w_id: Option<u32>,
    batt_w_last: Option<f64>,
    batt_t_id: Option<u32>,
    batt_t_last: Option<f64>,
    batt_reader: WinBatteryReader,
    batt_sensor: Option<Battery>,
    batt_sensor_ns: u64,
    power_policy: (Option<String>, Option<&'static str>),
    power_policy_ns: u64,
    /// per-core busy %, kept between samples for its allocation
    busy: Vec<f64>,
    storage_health: super::storage_health::StorageHealth,
    sata_poller: SmartPoller,
    nvme_smart: Vec<(SmartHealth, bool)>,
    sata_smart: Vec<(SmartHealth, bool)>,
    last_nvme_smart_ns: u64,
    last_sata_smart_ns: u64,
    last_sata_rot_ns: u64,
    sata_helper_connected: bool,
    smart_info_dirty: bool,
    prof: Prof<6>,
}

/// "Ethernet 2" -> "ethernet-2": series names keep [a-z0-9_.-].
fn net_name(alias: &str) -> String {
    let mut out = String::new();
    for c in alias.chars() {
        match c {
            'A'..='Z' => out.push(c.to_ascii_lowercase()),
            'a'..='z' | '0'..='9' | '_' | '-' => out.push(c),
            _ if !out.ends_with('-') => out.push('-'),
            _ => {}
        }
    }
    let t = out.trim_matches('-');
    if t.is_empty() { "if".into() } else { sys::str_prefix(t, 32).to_string() }
}

/// Exponentially damped moving averages as the Unix kernels keep them.
fn damp(load: &mut [f64; 3], n: f64, dt: f64) {
    for (l, period) in load.iter_mut().zip([60.0, 300.0, 900.0]) {
        let e = (-dt / period).exp();
        *l = *l * e + n * (1.0 - e);
    }
}

impl Win {
    /// Active NVIDIA NVML handle, for per-process GPU queries.
    pub fn nvml(&self) -> Option<&Nvml> {
        self.nv.as_ref()
    }

    /// Active generic DXGI/D3DKMT GPU handle, for per-process GPU queries.
    pub(crate) fn generic_gpu(&self) -> Option<&WinGpu> {
        self.generic_gpu.as_ref()
    }

    /// Active DXCore/D3DKMT hardware NPU handle, for per-process accelerator queries.
    pub(crate) fn npu(&self) -> Option<&WinNpu> {
        self.npu.as_ref()
    }

    pub fn new(reg: &mut Registry) -> io::Result<Win> {
        let mut w = Win {
            nv: None,
            gpu_reload: Default::default(),
            gpu_known: Vec::new(),
            nets_over: false,
            query_ex: load_query_ex(),
            nv_ids: Vec::new(),
            nv_slow: Vec::new(),
            nv_mem: Vec::new(),
            last_slow_dev: None,
            generic_gpu: None,
            generic_gpu_ids: Vec::new(),
            generic_gpu_enc_dec: Vec::new(),
            generic_gpu_sm: Vec::new(),
            generic_gpu_temp_id: None,
            npu: None,
            npu_ids: None,
            id: Ids::default(),
            core_ids: Vec::new(),
            cpu_clusters: CpuClusters::default(),
            cpu_ep_ids: None,
            cpu_s_id: None,
            cpu_cluster_mhz_ids: [None; 3],
            prev: Vec::new(),
            cur: Vec::new(),
            active_cores: active_processor_count(),
            ncores: 0,
            prev_ns: 0,
            prev_cpu_ns: 0,
            disks: Vec::new(),
            nets: Vec::new(),
            last_scan: 0,
            last_medium: None,
            last_stat30: 0,
            ctxt_prev: None,
            tcp_ids: None,
            tcp_prev: None,
            power_buf: Vec::new(),
            mhz_last: None,
            queries: Queries::default(),
            rapl: crate::win_helper::PowerPoller::new(),
            readings: Readings::with_acpi_zones(winsensors::query_acpi_thermal_zones()),
            fs: Fs::default(),
            cpu_name: String::new(),
            // SAFETY: no arguments.
            boot: sys::now() - (unsafe { GetTickCount64() } / 1000) as i64,
            load: None,
            last_load: None,
            proc_buf: Vec::new(),
            pf_buf: Vec::new(),
            perf_buf: Vec::new(),
            perf_prev: None,
            mem_comp_bytes: 0,
            wifi: WinWifi::default(),
            wifi_ids: None,
            wifi_last: None,
            batt_ids: None,
            batt_w_id: None,
            batt_w_last: None,
            batt_t_id: None,
            batt_t_last: None,
            batt_reader: WinBatteryReader::default(),
            batt_sensor: None,
            batt_sensor_ns: 0,
            power_policy: winsensors::query_power_policy(),
            power_policy_ns: sys::mono_ns(),
            busy: Vec::new(),
            storage_health: super::storage_health::StorageHealth::default(),
            sata_poller: SmartPoller::default(),
            nvme_smart: Vec::new(),
            sata_smart: Vec::new(),
            last_nvme_smart_ns: 0,
            last_sata_smart_ns: 0,
            last_sata_rot_ns: 0,
            sata_helper_connected: false,
            smart_info_dirty: false,
            prof: Prof::new(PHASES, sys::mono_ns),
        };
        let r = reg;
        let id = &mut w.id;
        id.cpu = r.add("cpu", 10);
        id.usr = r.add("cpu.usr", 1);
        id.sys = r.add("cpu.sys", 1);
        id.irq = r.add("cpu.irq", 10);
        id.intr = r.add("intr", 1);
        id.ctxt = r.add("ctxt", 1);
        id.load1 = r.add("load1", 100);
        id.load5 = r.add("load5", 100);
        id.load15 = r.add("load15", 100);
        id.run = r.add("procs.run", 1);
        id.blk = r.add("procs.blk", 1);
        id.mtotal = r.add("mem.total", 1);
        id.mavail = r.add("mem.avail", 1);
        id.mused = r.add("mem.used", 1);
        id.mcache = r.add("mem.cache", 1);
        id.mfree = r.add("mem.free", 1);
        id.mwired = r.add("mem.wired", 1);
        id.mapp = r.add("mem.app", 1);
        id.mcomp = r.add("mem.comp", 1);
        id.mpress = r.add("mem.press", 1);
        id.mpress_pct = r.add("mem.press.pct", 1);
        id.swused = r.add("swap.used", 1);
        id.swtotal = r.add("swap.total", 1);
        id.swin = r.add("swap.in", 1);
        id.swout = r.add("swap.out", 1);
        id.majflt = r.add("majflt", 1);
        id.procs = r.add("procs", 1);
        id.procs_threads = r.add("procs.threads", 1);
        id.cmax = r.add("cpu.max", 10);
        id.cbusy = r.add("cpu.nbusy", 1);
        id.mhz = r.add("cpu.mhz", 1);
        let raw = crate::win::reg_string(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString").unwrap_or_default();
        w.cpu_name = if raw.is_empty() { "CPU".into() } else { clean_cpu_name(&raw) };
        let mut ps = SYSTEM_POWER_STATUS::default();
        // SAFETY: valid out-pointer.
        if unsafe { GetSystemPowerStatus(&mut ps) } != 0 && ps.BatteryFlag != 128 && ps.BatteryFlag != 255 {
            w.batt_ids = Some([r.add("batt", 1), r.add("ac", 1), r.add("batt.min", 1)]);
        }
        w.load_gpus(r);
        w.rescan(r);
        w.last_scan = sys::mono_ns();
        let initial_sata: Vec<SataDiskTarget> =
            w.disks.iter().filter(|d| d.is_sata).map(|d| SataDiskTarget { num: d.num, name: d.name.clone(), rotational: d.rotational }).collect();
        if !initial_sata.is_empty() {
            w.last_sata_smart_ns = w.last_scan.max(1);
            w.last_sata_rot_ns = w.last_scan.max(1);
            w.sata_poller.request(initial_sata, true);
        }
        Ok(w)
    }

    fn gpu_count(&self) -> usize {
        self.nv.as_ref().map_or(0, Nvml::n) + self.generic_gpu_ids.len()
    }

    /// List the GPUs (again), those seen before under their old gN.
    fn load_gpus(&mut self, reg: &mut Registry) {
        (self.nv, self.generic_gpu) = (None, None);
        self.nv_ids.clear();
        self.nv_slow.clear();
        self.nv_mem.clear();
        self.generic_gpu_ids.clear();
        self.generic_gpu_enc_dec.clear();
        self.generic_gpu_sm.clear();
        self.generic_gpu_temp_id = None;
        self.nv = Nvml::load();
        if let Some(nv) = &mut self.nv {
            nv.keep_slots(&mut self.gpu_known);
            for i in 0..nv.n() {
                self.nv_ids.push(wingpu::register_nvml_series(reg, nv.slot(i)));
                self.nv_slow.push([None; 5]);
                self.nv_mem.push((None, None));
            }
        }
        let nv_count = self.nv.as_ref().map_or(0, Nvml::n);
        let nv_pci = self.nv.as_ref().map_or_else(Vec::new, Nvml::pci_addrs);
        self.generic_gpu = WinGpu::load(nv_count > 0, &nv_pci, nvml::MAX_DEVS.saturating_sub(nv_count));
        if let Some(gg) = &self.generic_gpu {
            let names: Vec<&str> = (0..gg.n()).map(|k| gg.dev_name(k)).collect();
            let found: Vec<(usize, String)> = (0..gg.n()).map(|k| (nv_count + k, wingpu::generic_id(&names, k))).collect();
            for (k, gi) in nvml::assign_slots(&mut self.gpu_known, &found).into_iter().enumerate() {
                self.generic_gpu_ids.push((gi, wingpu::register_generic_series(reg, gi)));
                let enc_id = gg.has_encode(k).then(|| reg.add(&format!("g{gi}.enc"), 1));
                let dec_id = gg.has_decode(k).then(|| reg.add(&format!("g{gi}.dec"), 1));
                self.generic_gpu_enc_dec.push((enc_id, dec_id));
                let sm_id = gg.has_clock(k).then(|| reg.add(&format!("g{gi}.sm"), 1));
                self.generic_gpu_sm.push(sm_id);
            }
        }
        self.npu = WinNpu::load();
        if self.npu.is_some() && self.npu_ids.is_none() {
            self.npu_ids = Some(wingpu::register_npu_series(reg));
        }
    }

    fn rescan(&mut self, reg: &mut Registry) {
        self.active_cores = active_processor_count();
        self.cpu_clusters = winsensors::query_cpu_clusters();
        // a disk whose last reading failed was unplugged; its number goes to
        // the next one
        self.disks.retain(|d| d.prev.is_some());
        for d in &mut self.disks {
            if d.temp_supported == Some(false) {
                d.temp_supported = None;
            }
        }
        self.scan_disks(reg);
        self.queries.rescan();
        self.wifi.try_open();
        self.batt_reader.refresh_info();
    }

    /// The physical drives that answer IOCTL_DISK_PERFORMANCE.
    fn scan_disks(&mut self, reg: &mut Registry) {
        for n in 0..MAX_DISKS {
            if self.disks.iter().any(|d| d.num == n) {
                continue;
            }
            let Some(h) = open_disk(n) else { continue };
            if disk_perf(h.0).is_none() {
                continue; // dropped: closes the handle
            }
            let name = format!("disk{n}");
            let ids = super::disk_ids(reg, &name);
            let io_ids = [("rio", 10), ("wio", 10), ("await", 100)].map(|(k, sc)| reg.add(&format!("d.{name}.{k}"), sc));
            let temps = winsensors::query_drive_temps(h.0);
            let temp_supported = Some(temps.is_some());
            let temp_id = temps.as_ref().map(|_| reg.add(&format!("t.{name}"), 1));
            let bus = winsensors::query_disk_bus_info(h.0);
            let h = (!bus.removable).then_some(h);
            self.disks.push(Disk {
                num: n,
                name,
                h,
                is_sata: bus.is_sata,
                rotational: bus.rotational,
                ids,
                io_ids,
                prev: None,
                io_prev: None,
                temp_id,
                temp_supported,
                temps,
            });
        }
    }

    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample) {
        let now_ns = sys::mono_ns();
        let mut pt = self.prof.start();
        let rescan = now_ns - self.last_scan >= RESCAN_NS;
        if rescan {
            self.rescan(reg);
            self.last_scan = now_ns;
        }
        let dt = if self.prev_ns != 0 { (now_ns - self.prev_ns) as f64 / 1e9 } else { 0.0 };
        let stat30_dt = if self.last_stat30 == 0 {
            self.last_stat30 = now_ns;
            None
        } else if now_ns.saturating_sub(self.last_stat30) >= STAT30_NS {
            let wide = (now_ns - self.last_stat30) as f64 / 1e9;
            self.last_stat30 = now_ns;
            Some(wide)
        } else {
            None
        };
        self.sample_cpu(reg, s, now_ns);
        self.prof.mark(0, &mut pt);
        if self.last_load.is_none_or(|t| now_ns - t >= LOAD_NS) {
            let ldt = self.last_load.map_or(0.0, |t| (now_ns - t) as f64 / 1e9);
            self.last_load = Some(now_ns);
            self.sample_procs(s, ldt);
        }
        if let Some(l) = self.load {
            s.set_f(self.id.load1, 100, l[0]);
            s.set_f(self.id.load5, 100, l[1]);
            s.set_f(self.id.load15, 100, l[2]);
        }
        self.prof.mark(1, &mut pt);
        self.sample_mem(s, dt, stat30_dt);
        self.prof.mark(2, &mut pt);
        self.sample_disks(s, dt, stat30_dt);
        self.sample_nets(reg, s, dt, rescan || self.prev_ns == 0, stat30_dt);
        self.sample_tcp(reg, s, stat30_dt, self.prev_ns == 0);
        self.prof.mark(3, &mut pt);
        let medium_tick = self.last_medium.is_none_or(|t| now_ns - t >= MEDIUM_NS);
        let slow_tick = self.last_slow_dev.is_none_or(|t| now_ns - t >= SLOW_DEV_NS);
        let lost = self.sample_gpus(s, dt, slow_tick, medium_tick);
        let missing = self.gpu_count() < self.gpu_known.len();
        if self.gpu_reload.check(now_ns, lost, missing) {
            if lost {
                crate::elog!("a GPU has not answered for 30 s; listing the GPUs again");
            } else {
                crate::elog!("a GPU is missing; listing the GPUs again");
            }
            self.load_gpus(reg);
        }
        if slow_tick {
            self.last_slow_dev = Some(now_ns);
        }
        self.prof.mark(4, &mut pt);
        if medium_tick {
            self.last_medium = Some(now_ns);
        }
        self.sample_storage_health(reg, s, now_ns);
        self.sample_drive_temps(reg, s, medium_tick);
        self.sample_wifi(reg, s, slow_tick);
        self.sample_battery(reg, s, slow_tick, now_ns);
        let on_battery = self.batt_ids.is_some_and(|ids| s.get(ids[1]) == 0);
        let actual = self.queries.sample(&mut self.readings, on_battery, medium_tick);
        self.readings.record(reg, s);
        self.readings.record_cluster_temps(&self.cpu_clusters, reg, s);
        self.readings.record_rapl(self.rapl.latest(), reg, s);
        if self.nv.is_none()
            && self.generic_gpu_ids.len() == 1
            && let Some(gt) = self.readings.gpu_temp()
        {
            let gi = self.generic_gpu_ids[0].0;
            let tid = *self.generic_gpu_temp_id.get_or_insert_with(|| reg.add(&format!("g{gi}.t"), 1));
            s.set_f(tid, 1, gt);
        }
        if actual.is_some() || medium_tick {
            self.mhz_last = actual.or_else(|| cpu_mhz(self.ncores.max(1), &mut self.power_buf));
        }
        if let Some(v) = self.mhz_last {
            s.set_f(self.id.mhz, 1, super::parse::quantize_mhz(v));
        }
        if actual.is_some() && !self.cpu_clusters.core_keys.is_empty() {
            const CLUSTER_MHZ_NAMES: [&str; 3] = ["cpu.e.mhz", "cpu.p.mhz", "cpu.s.mhz"];
            for (i, mhz) in self.readings.cluster_mhz(&self.cpu_clusters).into_iter().enumerate() {
                if let Some(v) = mhz {
                    let id = *self.cpu_cluster_mhz_ids[i].get_or_insert_with(|| reg.add(CLUSTER_MHZ_NAMES[i], 1));
                    s.set_f(id, 1, super::parse::quantize_mhz(v));
                }
            }
        }
        self.fs.sample(reg, s, now_ns);
        self.prof.mark(5, &mut pt);
        self.prev_ns = now_ns;
    }

    fn sample_storage_health(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64) {
        let mut dirty = false;
        if self.last_nvme_smart_ns == 0 || now_ns.saturating_sub(self.last_nvme_smart_ns) >= SMART_REFRESH_NS {
            self.last_nvme_smart_ns = now_ns.max(1);
            self.nvme_smart = self
                .disks
                .iter()
                .filter(|d| !d.is_sata)
                .filter_map(|d| d.h.as_ref().and_then(|h| winsensors::query_nvme_smart(h.0, &d.name)).map(|sh| (sh, false)))
                .collect();
            dirty = true;
        }
        let sata_targets: Vec<SataDiskTarget> =
            self.disks.iter().filter(|d| d.is_sata).map(|d| SataDiskTarget { num: d.num, name: d.name.clone(), rotational: d.rotational }).collect();
        let has_sata = !sata_targets.is_empty();
        if !has_sata {
            if !self.sata_smart.is_empty() || !self.storage_health.note_smart.is_empty() || self.sata_helper_connected {
                self.sata_smart.clear();
                self.storage_health.note_smart = "";
                self.sata_helper_connected = false;
                self.smart_info_dirty = true;
                dirty = true;
            }
        } else if self.last_sata_smart_ns == 0 || now_ns.saturating_sub(self.last_sata_smart_ns) >= SMART_REFRESH_NS {
            self.last_sata_smart_ns = now_ns.max(1);
            let include_rot = self.last_sata_rot_ns == 0 || now_ns.saturating_sub(self.last_sata_rot_ns) >= ROT_SMART_REFRESH_NS;
            if include_rot {
                self.last_sata_rot_ns = now_ns.max(1);
            }
            if sata_targets.iter().any(|t| include_rot || !t.rotational) {
                self.sata_poller.request(sata_targets, include_rot);
            }
        }
        if let Some(res) = self.sata_poller.take_ready()
            && has_sata
        {
            if res.included_rot {
                self.sata_smart = res.items;
            } else {
                let mut next = res.items;
                for (sh, rot) in self.sata_smart.drain(..) {
                    if rot && self.disks.iter().any(|d| d.is_sata && d.name == sh.dev) && !next.iter().any(|(existing, _)| existing.dev == sh.dev) {
                        next.push((sh, rot));
                    }
                }
                self.sata_smart = next;
            }
            self.storage_health.note_smart = res.note_smart;
            self.sata_helper_connected = res.helper_connected;
            self.smart_info_dirty = true;
            dirty = true;
        }
        if dirty {
            let mut combined = self.nvme_smart.clone();
            for item in &self.sata_smart {
                if !combined.iter().any(|(existing, _)| existing.dev == item.0.dev) {
                    combined.push(item.clone());
                }
            }
            self.storage_health.set_smart(reg, combined, false);
        }
        self.storage_health.record_sample(s);
    }

    /// Read every CPU's times into `cur`; how many there are.
    fn cpu_times(&mut self) -> Option<usize> {
        let sz = std::mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
        let mut cap = self.active_cores.clamp(1, MAX_CORES);
        let mut ret = 0u32;
        for attempt in 0..2 {
            if self.cur.len() < cap {
                self.cur.resize(cap, Default::default());
            }
            // SAFETY: cur holds at least cap entries of sz bytes.
            let st = unsafe { NtQuerySystemInformation(SystemProcessorPerformanceInformation, self.cur.as_mut_ptr().cast(), (cap * sz) as u32, &mut ret) };
            if st == STATUS_INFO_LENGTH_MISMATCH && attempt == 0 {
                // CPU hot-plug between rescans: refresh active core count and retry.
                cap = active_processor_count().max((ret as usize).div_ceil(sz)).clamp(1, MAX_CORES);
                self.active_cores = cap;
                continue;
            }
            if st != 0 {
                return None;
            }
            break;
        }
        Some((ret as usize / sz).min(cap))
    }

    /// The same one processor group at a time, where there are several: the
    /// plain call may answer for the caller's group only (64 CPUs at most).
    /// None with one group, or when that fails.
    fn cpu_times_by_group(&mut self) -> Option<usize> {
        // SAFETY: no arguments.
        let groups = unsafe { GetActiveProcessorGroupCount() };
        if groups < 2 {
            return None;
        }
        let query = self.query_ex?;
        let sz = std::mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
        let mut n = 0;
        for group in 0..groups {
            // SAFETY: no memory arguments.
            let cpus = unsafe { GetActiveProcessorCount(group) } as usize;
            if n + cpus > MAX_CORES {
                break;
            }
            if self.cur.len() < n + cpus {
                self.cur.resize(n + cpus, Default::default());
            }
            let mut ret = 0u32;
            // SAFETY: the input is the group number; cur holds cpus entries of
            // sz bytes from n on.
            let st = unsafe {
                query(SystemProcessorPerformanceInformation, (&group as *const u16).cast(), 2, self.cur[n..].as_mut_ptr().cast(), (cpus * sz) as u32, &mut ret)
            };
            if st != 0 || ret as usize != cpus * sz {
                return None;
            }
            n += cpus;
        }
        (n > 0).then_some(n)
    }

    fn sample_cpu(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64) {
        let n = match self.cpu_times_by_group() {
            Some(n) => n,
            None => match self.cpu_times() {
                Some(n) => n,
                None => return,
            },
        };
        let cpu_dt = if self.prev_cpu_ns != 0 { (now_ns.saturating_sub(self.prev_cpu_ns)) as f64 / 1e9 } else { 0.0 };
        self.prev_cpu_ns = now_ns;
        for i in self.core_ids.len()..n {
            self.core_ids.push(reg.add(&format!("c.{i}"), 1));
        }
        if self.prev.len() == n {
            let (mut tot, mut idle, mut user, mut irq_time, mut intr_cnt) = (0u64, 0u64, 0u64, 0u64, 0u64);
            let (mut e_busy, mut e_tot, mut p_busy, mut p_tot, mut s_busy, mut s_tot) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
            let types = self.cpu_clusters.types.as_bytes();
            let has_clusters = types.len() == n;
            let busy = &mut self.busy;
            busy.clear();
            for (i, (c, p)) in self.cur[..n].iter().zip(&self.prev).enumerate() {
                let di = c.IdleTime.wrapping_sub(p.IdleTime).max(0) as u64;
                let dk = c.KernelTime.wrapping_sub(p.KernelTime).max(0) as u64;
                let du = c.UserTime.wrapping_sub(p.UserTime).max(0) as u64;
                let ddpc = c.DpcTime.wrapping_sub(p.DpcTime).max(0) as u64;
                let dirq = c.InterruptTime.wrapping_sub(p.InterruptTime).max(0) as u64;
                let t = dk + du; // kernel time includes idle time
                let ci = di.min(t);
                let cb = t - ci;
                tot += t;
                idle += ci;
                user += du;
                irq_time = irq_time.saturating_add(ddpc.saturating_add(dirq).min(cb));
                intr_cnt = intr_cnt.saturating_add(u64::from(c.InterruptCount.wrapping_sub(p.InterruptCount)));
                if has_clusters {
                    match types[i] {
                        b'E' => {
                            e_busy += cb;
                            e_tot += t;
                        }
                        b'S' => {
                            s_busy += cb;
                            s_tot += t;
                        }
                        _ => {
                            p_busy += cb;
                            p_tot += t;
                        }
                    }
                }
                if t > 0 {
                    let b = 100.0 * cb as f64 / t as f64;
                    s.set_f(self.core_ids[i], 1, b);
                    busy.push(b);
                }
            }
            if tot > 0 {
                let b = (tot - idle) as f64;
                s.set_f(self.id.cpu, 10, 100.0 * b / tot as f64);
                s.set_f(self.id.usr, 1, 100.0 * user as f64 / tot as f64);
                s.set_f(self.id.sys, 1, 100.0 * (b - user as f64).max(0.0) / tot as f64);
                s.set_f(self.id.irq, 10, (100.0 * irq_time as f64 / tot as f64).clamp(0.0, 100.0));
            }
            if cpu_dt > 0.0 {
                s.set_f(self.id.intr, 1, super::parse::sig(intr_cnt as f64 / cpu_dt, 2));
            }
            if has_clusters && (e_tot > 0 || p_tot > 0 || s_tot > 0) {
                let [e_id, p_id] = *self.cpu_ep_ids.get_or_insert_with(|| [reg.add("cpu.e", 1), reg.add("cpu.p", 1)]);
                if e_tot > 0 {
                    s.set_f(e_id, 1, 100.0 * e_busy as f64 / e_tot as f64);
                }
                if p_tot > 0 {
                    s.set_f(p_id, 1, 100.0 * p_busy as f64 / p_tot as f64);
                }
                if s_tot > 0 {
                    let s_id = *self.cpu_s_id.get_or_insert_with(|| reg.add("cpu.s", 1));
                    s.set_f(s_id, 1, 100.0 * s_busy as f64 / s_tot as f64);
                }
            }
            if let Some((mx, nb)) = core_summary(busy.iter().copied()) {
                s.set_f(self.id.cmax, 10, mx);
                s.set(self.id.cbusy, nb);
            }
        }
        self.ncores = n;
        // O(1) swap instead of copying n*48 bytes every second.
        std::mem::swap(&mut self.prev, &mut self.cur);
        self.prev.truncate(n);
    }

    /// Process, runnable-thread and paging-blocked thread counts (one system
    /// call), load; `dt` is the time since the last call.
    fn sample_procs(&mut self, s: &mut Sample, dt: f64) {
        let (mut n, mut run, mut blk, mut comp_bytes) = (0i64, 0u32, 0u32, 0u64);
        let mut buf = std::mem::take(&mut self.proc_buf);
        let ok = crate::win::procs::scan_brief(&mut buf, |name, runnable, blocked, ws| {
            n += 1;
            run += runnable;
            blk += blocked;
            if winsensors::wide_eq_ascii_ci(name, b"memory compression") {
                comp_bytes = ws;
            }
        });
        // the scan reserves room for growth; keep it from creeping past 4 MiB
        if buf.capacity() > winsensors::PROC_BUF_MAX_RETAIN_WORDS {
            buf = Vec::new();
        }
        self.proc_buf = buf;
        if !ok {
            return;
        }
        self.mem_comp_bytes = comp_bytes;
        s.set(self.id.procs, n);
        s.set(self.id.run, run as i64);
        s.set(self.id.blk, blk as i64);
        let r = run as f64;
        let load = self.load.get_or_insert([r; 3]);
        if dt > 0.0 {
            damp(load, r, dt);
        }
    }

    fn sample_mem(&mut self, s: &mut Sample, dt: f64, stat30_dt: Option<f64>) {
        let id = &self.id;
        let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        let mut pi = PERFORMANCE_INFORMATION { cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32, ..Default::default() };
        // SAFETY: both structures carry their sizes.
        let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
        let ok_pi = unsafe { K32GetPerformanceInfo(&mut pi, pi.cb) } != 0;
        let mib = |b: u64| (b.saturating_add(1 << 19) >> 20) as i64;
        if ok_pi && (stat30_dt.is_some() || self.prev_ns == 0) && pi.ThreadCount > 0 {
            s.set(id.procs_threads, i64::from(pi.ThreadCount));
        }
        if ok {
            let used = m.ullTotalPhys.saturating_sub(m.ullAvailPhys);
            s.set(id.mtotal, mib(m.ullTotalPhys));
            s.set(id.mavail, mib(m.ullAvailPhys));
            s.set(id.mused, mib(used));
            if ok_pi {
                let page = pi.PageSize as u64;
                let wired = pi.KernelNonpaged as u64 * page;
                let comp = self.mem_comp_bytes.min(used.saturating_sub(wired));
                // the system cache counts the standby list (part of
                // available memory) and the cache's working set
                let cache = pi.SystemCache as u64 * page;
                s.set(id.mwired, mib(wired));
                s.set(id.mcomp, mib(comp));
                s.set(id.mcache, mib(cache));
                s.set(id.mfree, mib(m.ullAvailPhys.saturating_sub(cache)));
                s.set(id.mapp, mib(used.saturating_sub(wired).saturating_sub(comp)));
                if let Some((pct, level)) = winsensors::windows_mem_pressure(pi.CommitTotal as u64, pi.CommitLimit as u64) {
                    s.set_f(id.mpress_pct, 1, pct);
                    s.set(id.mpress, level);
                }
            }
        }
        let page_size = if ok_pi && pi.PageSize > 0 { pi.PageSize as u64 } else { 4096 };
        let (swtotal, swused, swin, swout, majflt, ctxt_id) = (id.swtotal, id.swused, id.swin, id.swout, id.majflt, id.ctxt);
        if let Some((total, used)) = self.pagefiles(page_size) {
            s.set(swtotal, mib(total));
            s.set(swused, mib(used));
        }
        if let Some(cur) = winsensors::query_sys_perf_info(&mut self.perf_buf) {
            if let Some(prev) = self.perf_prev
                && let Some((mf, si, so)) = winsensors::paging_rates(prev, cur, dt)
            {
                s.set_f(majflt, 1, mf);
                s.set_f(swin, 1, si);
                s.set_f(swout, 1, so);
            }
            if let Some(cs) = cur.context_switches {
                if let Some(wide) = stat30_dt {
                    if let Some(prev_cs) = self.ctxt_prev.replace(cs)
                        && let Some(rate) = winsensors::ctxt_rate(prev_cs, cs, wide)
                    {
                        s.set_f(ctxt_id, 1, rate);
                    }
                } else if self.ctxt_prev.is_none() {
                    self.ctxt_prev = Some(cs);
                }
            }
            self.perf_prev = Some(cur);
        } else {
            self.perf_prev = None;
            self.ctxt_prev = None;
        }
    }

    /// (size, in use) of all page files, bytes.
    fn pagefiles(&mut self, page_size: u64) -> Option<(u64, u64)> {
        if self.pf_buf.is_empty() {
            self.pf_buf.resize(512, 0);
        }
        let mut ret = 0u32;
        for _ in 0..2 {
            let cap = (self.pf_buf.len() * 8) as u32;
            // SAFETY: pf_buf holds len*8 bytes, 8-aligned.
            let st = unsafe { NtQuerySystemInformation(PAGE_FILE_INFORMATION, self.pf_buf.as_mut_ptr().cast(), cap, &mut ret) };
            if st == STATUS_INFO_LENGTH_MISMATCH && ret > cap && ret <= 65_536 {
                self.pf_buf.resize((ret as usize).div_ceil(8), 0);
                continue;
            }
            if st != 0 {
                return None;
            }
            let n = (ret as usize).min(self.pf_buf.len() * 8);
            // SAFETY: pf_buf holds len*8 initialized bytes.
            let bytes = unsafe { std::slice::from_raw_parts(self.pf_buf.as_ptr().cast::<u8>(), n) };
            return Some(winsensors::parse_pagefiles(bytes, page_size));
        }
        None
    }

    fn sample_disks(&mut self, s: &mut Sample, dt: f64, stat30_dt: Option<f64>) {
        for d in &mut self.disks {
            let Some(p) = d.with_handle(disk_perf).flatten() else {
                d.prev = None;
                d.io_prev = None;
                continue;
            };
            let cur = [p.BytesRead as u64, p.BytesWritten as u64, p.IdleTime as u64, p.QueryTime as u64];
            if let Some(o) = d.prev
                && dt > 0.0
            {
                s.set_f(d.ids[0], 1, kib_per_s(cur[0].saturating_sub(o[0]), dt));
                s.set_f(d.ids[1], 1, kib_per_s(cur[1].saturating_sub(o[1]), dt));
                let q = cur[3].saturating_sub(o[3]);
                if q > 0 {
                    let idle = cur[2].saturating_sub(o[2]).min(q);
                    s.set_f(d.ids[2], 1, 100.0 * (q - idle) as f64 / q as f64);
                }
            }
            d.prev = Some(cur);
            let io_cur = [u64::from(p.ReadCount), u64::from(p.WriteCount), (p.ReadTime.max(0) as u64).saturating_add(p.WriteTime.max(0) as u64)];
            if let Some(wide) = stat30_dt {
                if let Some(prev_io) = d.io_prev.replace(io_cur)
                    && let Some((rio, wio, await_ms)) = winsensors::disk_io_since(io_cur, prev_io, wide)
                {
                    s.set_f(d.io_ids[0], 10, rio);
                    s.set_f(d.io_ids[1], 10, wio);
                    if let Some(ms) = await_ms {
                        s.set_f(d.io_ids[2], 100, ms);
                    }
                }
            } else if d.io_prev.is_none() {
                d.io_prev = Some(io_cur);
            }
        }
    }

    /// Every known interface by its LUID (`GetIfEntry2`, stack-allocated, zero
    /// kernel table copy) on 1 Hz ticks; full `GetIfTable2` only on startup
    /// and 60 s rescan, reusing the returned table rows directly to avoid
    /// redundant `GetIfEntry2` calls on rescan ticks.
    fn sample_nets(&mut self, reg: &mut Registry, s: &mut Sample, dt: f64, rescan: bool, stat30_dt: Option<f64>) {
        if rescan && self.scan_and_sample_nets(reg, s, dt, stat30_dt) {
            return;
        }
        for n in &mut self.nets {
            if n.suppressed || n.absent {
                n.seen = false;
                n.prev = None;
                n.prev_detail = None;
                n.err_held = [None; 4];
                continue;
            }
            // SAFETY: plain data; all zeroes is a valid MIB_IF_ROW2.
            let mut row: MIB_IF_ROW2 = unsafe { std::mem::zeroed() };
            row.InterfaceLuid = n.luid;
            // SAFETY: row is a MIB_IF_ROW2 with its LUID set.
            let rc = unsafe { GetIfEntry2(&mut row) };
            if rc != 0 {
                n.seen = false;
                n.prev = None;
                n.prev_detail = None;
                n.err_held = [None; 4];
                if rc == ERROR_FILE_NOT_FOUND {
                    n.absent = true;
                }
                continue;
            }
            n.seen = true;
            super::set_net(s, &n.ids, &mut n.prev, row.InOctets, row.OutOctets, dt);
            record_net_detail(s, n, &row, stat30_dt);
        }
    }

    /// Physical adapters (Ethernet, Wi-Fi, mobile broadband), Tailscale and
    /// other VPN tunnels that carried traffic; filter drivers
    /// and virtual switches are skipped. Also records counters directly from
    /// the returned table rows so rescan ticks make zero extra `GetIfEntry2`
    /// calls.
    fn scan_and_sample_nets(&mut self, reg: &mut Registry, s: &mut Sample, dt: f64, stat30_dt: Option<f64>) -> bool {
        let mut t: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        // SAFETY: GetIfTable2 allocates the table; freed below.
        if unsafe { GetIfTable2(&mut t) } != 0 || t.is_null() {
            return false;
        }
        // SAFETY: the table holds NumEntries rows.
        let rows = unsafe { std::slice::from_raw_parts((*t).Table.as_ptr(), (*t).NumEntries as usize) };
        let hyperv_macs: Vec<&[u8]> = rows
            .iter()
            .filter(|r| (r.InterfaceAndOperStatusFlags & 1 != 0) && (r.InterfaceAndOperStatusFlags & 2 == 0) && r.Type == 6)
            .filter(|r| is_hyperv_master_wide(&r.Description))
            .filter_map(|r| mac_bytes(r.PhysicalAddressLength, &r.PhysicalAddress))
            .collect();
        for n in &mut self.nets {
            n.suppressed = false;
            n.seen = false;
            n.absent = true;
        }
        for r in rows {
            let hw = r.InterfaceAndOperStatusFlags & 1 != 0;
            let filter = r.InterfaceAndOperStatusFlags & 2 != 0;
            let is_tailscale = winsensors::wide_starts_with_ascii_ci(&r.Alias, b"tailscale");
            let paired_vf =
                !is_tailscale && hw && !filter && r.Type == 6 && is_paired_vf_wide(&r.Description, r.PhysicalAddressLength, &r.PhysicalAddress, &hyperv_macs);
            if let Some(n) = self.nets.iter_mut().find(|n| n.luid == r.InterfaceLuid) {
                n.absent = false;
                n.index = r.InterfaceIndex;
                set_net_suppressed(n, paired_vf);
                if !n.suppressed {
                    n.seen = true;
                    super::set_net(s, &n.ids, &mut n.prev, r.InOctets, r.OutOctets, dt);
                    record_net_detail(s, n, r, stat30_dt);
                } else {
                    n.prev_detail = None;
                    n.err_held = [None; 4];
                }
                continue;
            }
            if paired_vf {
                continue;
            }
            let kind = if is_tailscale {
                "tailscale"
            } else {
                let octets = r.InOctets.saturating_add(r.OutOctets);
                // IfOperStatusUp
                let up = r.OperStatus == 1;
                let Some(k) = winsensors::net_kind(hw, filter, r.Type, &crate::win::from_wide(&r.Description), octets, up) else { continue };
                k
            };
            if self.nets.len() == MAX_NETS {
                // one that is gone makes room
                let Some(gone) = self.nets.iter().position(|n| n.absent && !rows.iter().any(|r| r.InterfaceLuid == n.luid)) else {
                    if !self.nets_over {
                        crate::elog!("this machine has more interfaces than the {MAX_NETS} bedside records; the rest are left out");
                    }
                    self.nets_over = true;
                    continue;
                };
                self.nets.swap_remove(gone);
            }
            let alias = crate::win::from_wide(&r.Alias);
            let mut name = net_name(&alias);
            if self.nets.iter().any(|n| n.name == name) {
                name = format!("{name}-{}", r.InterfaceIndex);
            }
            let ids = super::net_ids(reg, &name);
            let detail = matches!(kind, "ether" | "wifi").then(|| super::parse::NET_DETAIL.map(|k| reg.add(&format!("n.{name}.{k}"), 100)));
            let mut prev = None;
            super::set_net(s, &ids, &mut prev, r.InOctets, r.OutOctets, dt);
            let prev_detail = detail.map(|_| net_detail_counters(r));
            self.nets.push(Net {
                luid: r.InterfaceLuid,
                index: r.InterfaceIndex,
                name,
                kind,
                ids,
                prev,
                detail,
                prev_detail,
                err_held: [None; 4],
                seen: true,
                absent: false,
                suppressed: false,
            });
        }
        for n in &mut self.nets {
            if n.absent {
                n.prev = None;
                n.prev_detail = None;
                n.err_held = [None; 4];
            }
        }
        // SAFETY: allocated by GetIfTable2.
        unsafe { FreeMibTable(t.cast()) };
        true
    }

    /// System-wide TCP stats (`tcp.estab`, `tcp.retrans`, `tcp.active`,
    /// `tcp.passive`) every 30 s via unprivileged `GetTcpStatisticsEx` (IPv4 + IPv6).
    fn sample_tcp(&mut self, reg: &mut Registry, s: &mut Sample, stat30_dt: Option<f64>, first: bool) {
        if !first && stat30_dt.is_none() {
            return;
        }
        let Some((estab, cur)) = query_tcp_stats() else {
            self.tcp_prev = None;
            return;
        };
        let ids = *self
            .tcp_ids
            .get_or_insert_with(|| [reg.add("tcp.estab", 1), reg.add("tcp.retrans", 100), reg.add("tcp.active", 100), reg.add("tcp.passive", 100)]);
        s.set(ids[0], i64::from(estab));
        if let Some(wide) = stat30_dt {
            if let Some(prev) = self.tcp_prev.replace(cur)
                && let Some((retrans, active, passive)) = winsensors::tcp_rates_since(prev, cur, wide)
            {
                s.set_f(ids[1], 100, retrans);
                s.set_f(ids[2], 100, active);
                s.set_f(ids[3], 100, passive);
            }
        } else if self.tcp_prev.is_none() {
            self.tcp_prev = Some(cur);
        }
    }

    /// True when a GPU that should answer did not.
    fn sample_gpus(&mut self, s: &mut Sample, dt: f64, slow_tick: bool, medium_tick: bool) -> bool {
        let mut lost = false;
        if let Some(nv) = &mut self.nv {
            for i in 0..nv.n() {
                let Some(mut g) = nv.read_paced(i, slow_tick, medium_tick || slow_tick) else { continue };
                if g.dead() {
                    lost = true;
                    continue;
                }
                if medium_tick || slow_tick {
                    self.nv_mem[i] = (g.mem_used, g.mem_total);
                } else {
                    (g.mem_used, g.mem_total) = self.nv_mem[i];
                }
                if slow_tick {
                    self.nv_slow[i] = [g.limit_w, g.fan.map(f64::from), g.pstate.map(f64::from), g.enc.map(f64::from), g.dec.map(f64::from)];
                } else {
                    let held = self.nv_slow[i];
                    g.limit_w = held[0];
                    g.fan = held[1].map(|f| f as u32);
                    g.pstate = held[2].map(|p| p as i32);
                    g.enc = held[3].map(|v| v as u32);
                    g.dec = held[4].map(|v| v as u32);
                }
                let ids = self.nv_ids[i];
                let set = |s: &mut Sample, k: usize, v: Option<i64>| {
                    if let Some(v) = v {
                        s.set(ids[k], v);
                    }
                };
                set(s, 0, g.util.filter(|&v| v <= 100).map(i64::from));
                set(s, 1, g.mem_util.map(i64::from));
                set(s, 2, g.mem_used.map(|v| (v >> 20) as i64));
                set(s, 3, g.mem_total.map(|v| (v >> 20) as i64));
                if let Some(v) = g.power_w {
                    s.set_f(ids[4], 10, v);
                }
                if let Some(v) = g.limit_w {
                    s.set_f(ids[5], 1, v);
                }
                set(s, 6, g.temp.map(i64::from));
                set(s, 7, g.sm_mhz.map(i64::from));
                set(s, 8, g.mem_mhz.map(i64::from));
                set(s, 9, g.reasons.map(|v| (v & 0x7fff_ffff) as i64));
                set(s, 10, g.fan.map(i64::from));
                set(s, 11, g.pstate.map(i64::from));
                set(s, 12, g.enc.map(i64::from));
                set(s, 13, g.dec.map(i64::from));
            }
        }
        if let Some(gg) = &mut self.generic_gpu {
            let read_mem = medium_tick || slow_tick;
            for (k, &(_, ids)) in self.generic_gpu_ids.iter().enumerate() {
                let st = gg.sample(k, dt, read_mem);
                wingpu::apply_generic_sample(s, ids, st);
                if let Some(&(enc_id, dec_id)) = self.generic_gpu_enc_dec.get(k) {
                    if let (Some(id), Some(v)) = (enc_id, st.enc) {
                        s.set(id, i64::from(v));
                    }
                    if let (Some(id), Some(v)) = (dec_id, st.dec) {
                        s.set(id, i64::from(v));
                    }
                }
                if let Some(&Some(id)) = self.generic_gpu_sm.get(k)
                    && let Some(mhz) = st.sm_mhz
                {
                    s.set(id, i64::from(mhz));
                }
            }
            lost |= gg.lost();
        }
        if let (Some(npu), Some(ids)) = (&mut self.npu, self.npu_ids) {
            let st = npu.sample(dt, medium_tick || slow_tick);
            wingpu::apply_generic_sample(s, ids, st);
        }
        lost
    }

    fn sample_drive_temps(&mut self, reg: &mut Registry, s: &mut Sample, medium_tick: bool) {
        for d in &mut self.disks {
            if medium_tick && d.temp_supported != Some(false) {
                let mut slot = d.temps.take().unwrap_or_default();
                let ok = d.with_handle(|h| winsensors::query_drive_temps_into(h, &mut slot)).unwrap_or(false);
                d.temps = Some(slot);
                if ok {
                    d.temp_supported = Some(true);
                    if d.temp_id.is_none() {
                        d.temp_id = Some(reg.add(&format!("t.{}", d.name), 1));
                    }
                } else {
                    if d.temp_supported.is_none() {
                        d.temp_supported = Some(false);
                    }
                    if d.temp_id.is_none() {
                        d.temps = None;
                    }
                }
            }
            let temp = d.temps.as_ref().and_then(DriveTemps::primary_temp).or_else(|| self.storage_health.smart_temp(&d.name).map(f64::from));
            if let Some(temp) = temp {
                let tid = *d.temp_id.get_or_insert_with(|| reg.add(&format!("t.{}", d.name), 1));
                s.set_f(tid, 1, temp);
            }
        }
    }

    fn sample_wifi(&mut self, reg: &mut Registry, s: &mut Sample, slow_tick: bool) {
        if slow_tick {
            self.wifi_last = self.wifi.sample();
        }
        if let Some(w) = self.wifi_last {
            let ids = *self.wifi_ids.get_or_insert_with(|| [reg.add("wifi.rssi", 1), reg.add("wifi.rate", 10)]);
            if let Some(rssi) = w.rssi_dbm {
                s.set(ids[0], i64::from(rssi));
            }
            if let Some(rate) = w.rate_mbps {
                s.set_f(ids[1], 10, super::parse::quantize_wifi_rate(rate));
            }
        }
    }

    fn sample_battery(&mut self, reg: &mut Registry, s: &mut Sample, slow_tick: bool, now_ns: u64) {
        let Some(ids) = self.batt_ids else { return };
        let mut ps = SYSTEM_POWER_STATUS::default();
        // SAFETY: valid out-pointer.
        let ok = unsafe { GetSystemPowerStatus(&mut ps) } != 0;
        if ok {
            if ps.BatteryLifePercent <= 100 {
                s.set(ids[0], ps.BatteryLifePercent as i64);
            }
            if ps.ACLineStatus <= 1 {
                s.set(ids[1], ps.ACLineStatus as i64);
            }
            if ps.BatteryLifeTime != u32::MAX && ps.ACLineStatus == 0 {
                s.set(ids[2], (ps.BatteryLifeTime / 60) as i64);
            }
        }
        if slow_tick {
            let fb = (ok && ps.BatteryFlag != 128 && ps.BatteryFlag != 255).then_some(SystemPowerFallback {
                ac_line: ps.ACLineStatus,
                battery_flag: ps.BatteryFlag,
                life_pct: ps.BatteryLifePercent,
                life_secs: ps.BatteryLifeTime,
            });
            self.batt_sensor = self.batt_reader.read(fb);
            self.batt_sensor_ns = now_ns;
            self.batt_w_last = self.batt_sensor.as_ref().and_then(|b| b.watts);
            self.batt_t_last = self.batt_sensor.as_ref().and_then(|b| b.temp);
        }
        if let Some(w) = self.batt_w_last {
            let id = *self.batt_w_id.get_or_insert_with(|| reg.add("batt.w", 10));
            s.set_f(id, 10, w);
        }
        if let Some(t) = self.batt_t_last {
            let id = *self.batt_t_id.get_or_insert_with(|| reg.add("t.batt", 1));
            s.set_f(id, 1, t);
        }
    }

    pub(crate) fn has_sensors(&self) -> bool {
        self.readings.has_sensors()
            || self.rapl.latest().is_some()
            || self.nv.is_some()
            || self.batt_ids.is_some()
            || self.power_policy.0.is_some()
            || self.power_policy.1.is_some()
            || self.disks.iter().any(|d| d.temps.as_ref().is_some_and(|t| !t.sensors.is_empty()))
            || self.storage_health.has_sensors()
    }

    /// Thermal zones, power rails, per-core clocks, power plan/mode, drives,
    /// NVIDIA GPU sensors and battery details (`IOCTL_BATTERY_*` with `GetSystemPowerStatus` fallback).
    pub fn sensor_list(&mut self, reg: &Registry, s: &Sample, out: &mut String) {
        self.readings.write_sensors(out);
        self.readings.write_rapl(self.rapl.latest(), out);
        self.readings.write_core_clocks(&self.cpu_clusters, out);
        let now_ns = sys::mono_ns();
        if self.power_policy_ns == 0 || now_ns.saturating_sub(self.power_policy_ns) >= 2_000_000_000 {
            self.power_policy = winsensors::query_power_policy();
            self.power_policy_ns = now_ns;
        }
        if let Some(plan) = &self.power_policy.0 {
            crate::sensors::write_text(out, "power", "Power Plan", plan);
        }
        if let Some(mode) = self.power_policy.1 {
            crate::sensors::write_text(out, "power", "Power Mode", mode);
        }
        let sval = |id: u32| super::sval(reg, s, id);
        for d in &self.disks {
            if let Some(t) = &d.temps {
                t.write_sensors(&d.name, out);
            }
        }
        if let Some(nv) = &self.nv {
            for (i, &ids) in self.nv_ids.iter().enumerate().take(nv.n()) {
                let name = nv.dev_name(i);
                crate::sensors::write_row(out, "gpu", &format!("{name} Die"), "C", sval(ids[6]), None);
                crate::sensors::write_row(out, "gpu", &format!("{name} Fan"), "%", sval(ids[10]), Some(100.0));
                crate::sensors::write_row(out, "gpu", &format!("{name} Power"), "W", sval(ids[4]), sval(ids[5]));
            }
        }
        if self.batt_ids.is_some() {
            let now_ns = sys::mono_ns();
            if self.batt_sensor_ns == 0 || now_ns.saturating_sub(self.batt_sensor_ns) >= 2_000_000_000 {
                self.batt_sensor = self.batt_reader.read(read_system_power_fallback());
                self.batt_sensor_ns = now_ns;
            }
            if let Some(b) = &self.batt_sensor {
                b.write(out);
            }
        }
        self.storage_health.write_sensors(out);
    }

    pub fn info_dirty(&mut self) -> bool {
        std::mem::take(&mut self.smart_info_dirty)
    }

    pub fn info(&self, out: &mut String) {
        use std::fmt::Write as _;
        out.push_str("os=windows\n");
        self.fs.info(out);
        self.storage_health.info(out);
        let _ = write!(out, "cpu={}\ncores={}\nboot={}\n", self.cpu_name, self.ncores, self.boot);
        if self.cpu_clusters.leading_e > 0 && self.cpu_clusters.is_efficiency.len() == self.ncores {
            let _ = writeln!(out, "cores.e={}", self.cpu_clusters.leading_e);
        }
        if !self.cpu_clusters.types.is_empty() && self.cpu_clusters.types.len() == self.ncores {
            let _ = writeln!(out, "cores.types={}", self.cpu_clusters.types);
        }
        if let Some(nv) = &self.nv {
            for i in 0..nv.n() {
                wingpu::write_nvml_info(out, nv.slot(i), nv.dev_name(i));
                if !nv.pci_id(i).is_empty() {
                    let _ = writeln!(out, "gpu_id.g{}={}", nv.slot(i), nv.pci_id(i));
                }
            }
        }
        if let Some(gg) = &self.generic_gpu {
            let single = self.nv.is_none() && self.generic_gpu_ids.len() == 1;
            let p_gpu = (single && self.readings.has_gpu_power()).then_some("p.gpu");
            let t_gpu = (single && self.generic_gpu_temp_id.is_some()).then(|| format!("g{}.t", self.generic_gpu_ids[0].0));
            for (k, &(gi, _)) in self.generic_gpu_ids.iter().enumerate() {
                wingpu::write_generic_info(out, gi, gg.dev_name(k), gg.dev_vendor(k), p_gpu, t_gpu.as_deref());
            }
        }
        if let Some(npu) = &self.npu {
            let _ = writeln!(out, "npu={}", npu.name());
        }
        let gpus_over = self.nv.as_ref().is_some_and(|nv| nv.over);
        let over = [(self.nets_over, "interfaces"), (self.fs.over, "filesystems"), (gpus_over, "GPUs")];
        let full: Vec<&str> = over.iter().filter(|o| o.0).map(|o| o.1).collect();
        if !full.is_empty() {
            let _ = writeln!(out, "truncated={}", full.join(","));
        }
        let addrs = sys::ipv4_addrs();
        for n in self.nets.iter().filter(|n| n.seen) {
            let _ = writeln!(out, "if.{}={}", n.name, n.kind);
            // Windows lists addresses by interface index
            if let Some(a) = sys::ipv4_in(&addrs, &n.index.to_string()) {
                let _ = writeln!(out, "addr.{}={a}", n.name);
            }
        }
        if self.has_sensors() {
            out.push_str("sensors=1\n");
        }
        if self.queries.using_helper() || self.rapl.latest().is_some() || self.sata_helper_connected {
            out.push_str("helper=1\n");
        } else if self.queries.access_denied() {
            out.push_str("note.power=PerfLib V2 denied; install helper ('bedside service enable --helper' as Administrator)\n");
        }
    }

    pub fn set_profile(&mut self, on: bool) {
        self.prof.set(on);
    }

    /// Wall ns per phase, summed over samples since `set_profile(true)`.
    pub fn profile(&self) -> Vec<(&'static str, u64)> {
        self.prof.list()
    }
}

fn net_detail_counters(r: &MIB_IF_ROW2) -> [u64; 6] {
    [r.InUcastPkts.saturating_add(r.InNUcastPkts), r.OutUcastPkts.saturating_add(r.OutNUcastPkts), r.InErrors, r.OutErrors, r.InDiscards, r.OutDiscards]
}

fn record_net_detail(s: &mut Sample, n: &mut Net, r: &MIB_IF_ROW2, stat30_dt: Option<f64>) {
    let Some(ids) = n.detail else { return };
    if let Some(wide) = stat30_dt {
        let cur = net_detail_counters(r);
        if let Some(prev) = n.prev_detail.replace(cur)
            && let Some(rates) = winsensors::net_detail_rates(prev, cur, wide)
        {
            s.set_f(ids[0], 100, rates[0]);
            s.set_f(ids[1], 100, rates[1]);
            for k in 0..4 {
                n.err_held[k] = Some(rates[k + 2]);
                s.set_f(ids[k + 2], 100, rates[k + 2]);
            }
        }
    } else {
        if n.prev_detail.is_none() {
            n.prev_detail = Some(net_detail_counters(r));
        }
        for (k, v) in n.err_held.iter().enumerate() {
            if let Some(rate) = v {
                s.set_f(ids[k + 2], 100, *rate);
            }
        }
    }
}

/// Summed IPv4 + IPv6 TCP stats from `GetTcpStatisticsEx`:
/// `(estab, [retrans, active, passive])`.
fn query_tcp_stats() -> Option<(u32, [u32; 3])> {
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    let mut ok_any = false;
    let mut estab = 0u32;
    let mut retrans = 0u32;
    let mut active = 0u32;
    let mut passive = 0u32;
    for af in [AF_INET, AF_INET6] {
        let mut st = MIB_TCPSTATS_LH::default();
        // SAFETY: st is a valid MIB_TCPSTATS_LH out-pointer.
        if unsafe { GetTcpStatisticsEx(&mut st, af) } == 0 {
            ok_any = true;
            estab = estab.saturating_add(st.dwCurrEstab);
            retrans = retrans.wrapping_add(st.dwRetransSegs);
            active = active.wrapping_add(st.dwActiveOpens);
            passive = passive.wrapping_add(st.dwPassiveOpens);
        }
    }
    ok_any.then_some((estab, [retrans, active, passive]))
}

fn read_system_power_fallback() -> Option<SystemPowerFallback> {
    let mut ps = SYSTEM_POWER_STATUS::default();
    // SAFETY: valid out-pointer.
    if unsafe { GetSystemPowerStatus(&mut ps) } == 0 || ps.BatteryFlag == 128 || ps.BatteryFlag == 255 {
        return None;
    }
    Some(SystemPowerFallback { ac_line: ps.ACLineStatus, battery_flag: ps.BatteryFlag, life_pct: ps.BatteryLifePercent, life_secs: ps.BatteryLifeTime })
}

fn disk_perf(h: HANDLE) -> Option<DISK_PERFORMANCE> {
    let mut p = DISK_PERFORMANCE::default();
    let mut ret = 0u32;
    // SAFETY: p is a DISK_PERFORMANCE-sized out-buffer.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_PERFORMANCE,
            std::ptr::null_mut(),
            0,
            (&mut p as *mut DISK_PERFORMANCE).cast(),
            std::mem::size_of::<DISK_PERFORMANCE>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(p)
}

type FnQueryEx = unsafe extern "system" fn(u32, *const std::ffi::c_void, u32, *mut std::ffi::c_void, u32, *mut u32) -> i32;

/// ntdll's NtQuerySystemInformationEx (Windows 7 and later). ntdll is in
/// every process and never unloaded.
fn load_query_ex() -> Option<FnQueryEx> {
    let name = crate::win::wide("ntdll.dll");
    // SAFETY: a NUL-terminated name looked up in System32 only; the symbol
    // has the signature above.
    unsafe {
        let lib = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if lib.is_null() { None } else { crate::sys::dlsym(lib, c"NtQuerySystemInformationEx") }
    }
}

fn active_processor_count() -> usize {
    // SAFETY: no memory arguments.
    (unsafe { GetActiveProcessorCount(0xFFFF) } as usize).clamp(1, MAX_CORES)
}

/// Non-zero hardware address bytes of an interface row.
fn mac_bytes(len: u32, addr: &[u8]) -> Option<&[u8]> {
    let n = (len as usize).min(addr.len());
    (n > 0 && addr[..n].iter().any(|&b| b != 0)).then_some(&addr[..n])
}

/// Zero-alloc UTF-16 check for a Hyper-V synthetic NIC that teams with an SR-IOV / MANA VF.
fn is_hyperv_master_wide(desc: &[u16]) -> bool {
    winsensors::wide_starts_with_ascii_ci(desc, b"microsoft hyper-v network adapter")
}

/// Zero-alloc UTF-16 check for an Azure / Hyper-V SR-IOV VF adapter sharing a Hyper-V master's MAC.
fn is_paired_vf_wide(desc: &[u16], len: u32, addr: &[u8], hyperv_macs: &[&[u8]]) -> bool {
    !is_hyperv_master_wide(desc) && mac_bytes(len, addr).is_some_and(|m| hyperv_macs.contains(&m))
}

/// True for a Hyper-V synthetic NIC that teams with an SR-IOV / MANA VF.
#[cfg(test)]
fn is_hyperv_master(desc: &str) -> bool {
    desc.to_ascii_lowercase().starts_with("microsoft hyper-v network adapter")
}

/// True for an Azure / Hyper-V SR-IOV VF adapter sharing a Hyper-V master's MAC.
#[cfg(test)]
fn is_paired_vf(desc: &str, len: u32, addr: &[u8], hyperv_macs: &[&[u8]]) -> bool {
    !is_hyperv_master(desc) && mac_bytes(len, addr).is_some_and(|m| hyperv_macs.contains(&m))
}

/// Update suppression state on a cached interface, clearing `seen` and `prev`
/// so a VF that pairs after initial discovery stops reporting immediately and
/// does not emit a stale delta if unpaired later.
fn set_net_suppressed(n: &mut Net, suppressed: bool) {
    n.suppressed = suppressed;
    if suppressed {
        n.seen = false;
        n.prev = None;
    }
}

/// Mean current clock of the logical processors, MHz. Reuses `buf` across calls.
fn cpu_mhz(n: usize, buf: &mut Vec<PROCESSOR_POWER_INFORMATION>) -> Option<f64> {
    if buf.len() < n {
        buf.resize(n, PROCESSOR_POWER_INFORMATION::default());
    }
    let slice = &mut buf[..n];
    let sz = (n * std::mem::size_of::<PROCESSOR_POWER_INFORMATION>()) as u32;
    // SAFETY: slice holds n entries.
    if unsafe { CallNtPowerInformation(ProcessorInformation, std::ptr::null_mut(), 0, slice.as_mut_ptr().cast(), sz) } != 0 {
        return None;
    }
    let (sum, k) = slice.iter().filter(|p| p.CurrentMhz > 0).fold((0f64, 0usize), |(s, k), p| (s + p.CurrentMhz as f64, k + 1));
    (k > 0).then(|| sum / k as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_load() {
        assert_eq!(net_name("Ethernet 2"), "ethernet-2");
        assert_eq!(net_name("Wi-Fi"), "wi-fi");
        assert_eq!(net_name("vEthernet (WSL (Hyper-V firewall))"), "vethernet-wsl-hyper-v-firewall");
        let mut l = [0.0; 3];
        for _ in 0..60 {
            damp(&mut l, 4.0, 1.0);
        }
        assert!((l[0] - 4.0 * (1.0 - (-1.0f64).exp())).abs() < 1e-9, "{l:?}");
        assert!(l[0] > l[1] && l[1] > l[2]);
    }

    #[test]
    fn skips_azure_vf_adapter_sharing_hyperv_mac() {
        let mac = [0x70, 0xA8, 0xA5, 0x24, 0x9B, 0x4C, 0, 0];
        let other = [0x70, 0xA8, 0xA5, 0x24, 0x9B, 0x4D, 0, 0];
        let zero = [0u8; 6];
        let masters: [&[u8]; 1] = [&mac[..6]];
        assert!(!is_paired_vf("Microsoft Hyper-V Network Adapter", 6, &mac, &masters));
        assert!(is_paired_vf("Microsoft Azure Network Adapter", 6, &mac, &masters));
        assert!(is_paired_vf("Mellanox ConnectX-5 Virtual Function", 6, &mac, &masters));
        assert!(!is_paired_vf("Microsoft Azure Network Adapter", 6, &other, &masters));
        assert!(!is_paired_vf("Microsoft Azure Network Adapter", 6, &zero, &[&zero]));
        assert!(!is_paired_vf("Intel(R) Ethernet Controller", 6, &mac, &[]));

        let mut cached = Net {
            luid: 42,
            index: 7,
            name: "ethernet-2".into(),
            kind: "ether",
            ids: [1, 2, 3, 4],
            prev: Some([100, 200]),
            detail: None,
            prev_detail: None,
            err_held: [None; 4],
            seen: true,
            absent: false,
            suppressed: false,
        };
        set_net_suppressed(&mut cached, true);
        assert!(cached.suppressed);
        assert!(!cached.seen);
        assert_eq!(cached.prev, None);
        set_net_suppressed(&mut cached, false);
        assert!(!cached.suppressed);

        // Zero-alloc UTF-16 VF detection matches the UTF-8 helper
        let hv_w: Vec<u16> = "Microsoft Hyper-V Network Adapter #2\0".encode_utf16().collect();
        let vf_w: Vec<u16> = "Microsoft Azure Network Adapter\0".encode_utf16().collect();
        assert!(is_hyperv_master_wide(&hv_w));
        assert!(!is_paired_vf_wide(&hv_w, 6, &mac, &masters));
        assert!(is_paired_vf_wide(&vf_w, 6, &mac, &masters));
        assert!(!is_paired_vf_wide(&vf_w, 6, &other, &masters));
    }

    /// Cost of each call on the real machine (cargo test -- --ignored).
    #[test]
    #[ignore]
    fn call_costs() {
        let n = 200;
        let t = |name: &str, f: &mut dyn FnMut()| {
            let (c0, w0) = (crate::win::thread_cpu_ns(), sys::mono_ns());
            for _ in 0..n {
                f();
            }
            eprintln!("{name:12} {:6} us CPU {:6} us wall per call", (crate::win::thread_cpu_ns() - c0) / n / 1000, (sys::mono_ns() - w0) / n / 1000);
        };
        let mut cur = vec![SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION::default(); 64];
        t("cores", &mut || {
            let mut ret = 0;
            unsafe {
                NtQuerySystemInformation(
                    SystemProcessorPerformanceInformation,
                    cur.as_mut_ptr().cast(),
                    (64 * std::mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>()) as u32,
                    &mut ret,
                )
            };
        });
        t("count", &mut || {
            unsafe { GetActiveProcessorCount(0xFFFF) };
        });
        let mut buf = Vec::new();
        t("proc list", &mut || {
            crate::win::procs::scan_raw(&mut buf, |_, _| true);
        });
        let mut power_buf = Vec::new();
        t("mhz", &mut || {
            cpu_mhz(6, &mut power_buf);
        });
        let mut reg = Registry::new();
        let mut w = Win::new(&mut reg).unwrap();
        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        t("mem", &mut || w.sample_mem(&mut s, 1.0, None));
        t("net table", &mut || w.sample_nets(&mut reg, &mut s, 1.0, true, None));
        t("net entries", &mut || w.sample_nets(&mut reg, &mut s, 1.0, false, None));
        t("disks", &mut || w.sample_disks(&mut s, 1.0, None));
        t("batt", &mut || w.sample_battery(&mut reg, &mut s, false, sys::mono_ns()));
    }

    /// Two samples on the real machine; prints every series.
    #[test]
    fn samples_twice() {
        let mut reg = Registry::new();
        let mut w = Win::new(&mut reg).unwrap();
        let mut s = Sample::new();
        let get = |reg: &Registry, s: &Sample, n: &str| reg.find(n).map(|id| s.get(id)).filter(|&v| v != crate::series::MISSING);
        for i in 0..2 {
            s.reset(reg.count(), sys::now());
            w.sample(&mut reg, &mut s);
            // the process list is read on the first sample, then every 5 s
            assert_eq!(get(&reg, &s, "procs").is_some_and(|v| v > 10), i == 0);
            assert!(get(&reg, &s, "load1").is_some());
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        assert!(get(&reg, &s, "cpu").is_some() && get(&reg, &s, "mem.total").is_some_and(|v| v > 0));
        for i in 0..reg.count() as u32 {
            let v = s.get(i);
            if v != crate::series::MISSING {
                eprintln!("{} = {}", reg.get(i).name, v as f64 / reg.get(i).scale as f64);
            }
        }
        let mut info = String::new();
        w.info(&mut info);
        eprintln!("{info}");
        assert!(info.contains("os=windows\n"));
        let parsed = crate::proto::info::Info::parse(info.as_bytes());
        let gpus = parsed.gpus();
        for (i, g) in gpus.iter().enumerate() {
            assert_eq!(g.prefix, format!("g{i}"));
            assert!(!g.name.is_empty());
            assert!(!g.name.to_ascii_lowercase().starts_with("microsoft basic render driver"), "{g:?}");
        }
        let mut sensors_out = String::new();
        w.sensor_list(&reg, &s, &mut sensors_out);
        assert_eq!(parsed.serves_sensors(), w.has_sensors());
        if w.generic_gpu().is_some() || w.npu().is_some() {
            let mut scanner = crate::procs::Scanner::new();
            let t0 = sys::mono_ns();
            scanner.scan_with_gpu(t0, None, w.nvml());
            scanner.fill_win_gpu(w.generic_gpu(), w.npu());
            std::thread::sleep(std::time::Duration::from_millis(50));
            let t1 = sys::mono_ns();
            scanner.scan_with_gpu(t1, None, w.nvml());
            scanner.fill_win_gpu(w.generic_gpu(), w.npu());
            assert!(!scanner.list.is_empty());
        }
    }
}
