//! Linux sampler: /proc and /sys through files kept open and re-read with
//! pread, NVML through dlopen, and root-only sysfs/debugfs counters directly
//! or through the Tier-1 bedside-read helper. No process is spawned per sample.
use super::cgroup::{self, ContainerCgroup};
use super::fs::Fs;
use super::netif;
use super::nl80211::Nl80211;
use super::nvml::{self, Nvml};
use super::parse::{self, CpuTicks, DiskCounters};
use super::qcom::{Mode as QcomMode, QcomDebug};
use super::rapl::{Mode, Rapl};
use super::rpi_power::{self, PeriphState, Pi4Model, client as vcio};
use super::vcio_raw::VcioReading;
use super::{Prof, clean_cpu_name};
use crate::procgpu::{MsmGpuSample, MsmGpuScan};
use crate::sensors::{self, Hwmon};
use crate::series::{Registry, Sample};
use crate::sys;
use crate::sys::{pread_all, pread_one};
use std::fs::File;
use std::io;
use std::path::Path;

const MAX_DISKS: usize = 128;
/// Physical interfaces and tunnels; `netif` caps the virtual ones.
const MAX_NETS: usize = 64;
const MAX_TEMPS: usize = 128;
const MAX_FANS: usize = 32;
const MAX_ZRAM: usize = 32;
const MAX_AMD: usize = 16;
const RESCAN_NS: u64 = 60_000_000_000;
const SLOW_NS: u64 = 30_000_000_000;
const SLOW_DEV_NS: u64 = 10_000_000_000;
const MEDIUM_NS: u64 = 5_000_000_000;
/// The secondary counters (requests, packets, errors, interrupts, TCP): each
/// new value costs about 6 bytes of history, for every disk and NIC.
const RATE_NS: u64 = 30_000_000_000;
const MAX_CORETEMPS: usize = 1024;
/// How long the temperature of a spinning disk that does no I/O is held:
/// reading it can restart the disk's standby timer.
const IDLE_DRIVE_NS: u64 = 1_800_000_000_000;
const PHASES: [&str; 9] = ["temps", "rapl", "nvml", "gpu", "procs", "stat", "psi", "mem", "disk+net"];

struct DiskState {
    name: String,
    ids: [u32; 3], // r w u
    /// rio wio await
    io_ids: [u32; 3],
    prev: Option<DiskCounters>,
    /// the counters at the last rate tick
    prev_io: Option<DiskCounters>,
    seen: bool,
}

struct NetState {
    name: String,
    kind: &'static str,
    ifindex: Option<u32>,
    ids: [u32; 4], // rx tx rxtot txtot
    prev: Option<[u64; 2]>,
    /// packets, errors and drops (`parse::NET_DETAIL`) of a physical NIC,
    /// and their counters at the last rate tick
    detail: Option<[u32; 6]>,
    prev_detail: Option<[u64; 6]>,
    seen: bool,
}

/// Values measured less often than every sample.
#[derive(Default)]
struct Held {
    /// Written every sample: those that rarely change, when a held value
    /// costs next to nothing to store.
    kept: Vec<(u32, i64)>,
    /// Written once, at their tick: those that change with every reading,
    /// which take a fifth of the space that way.
    once: Vec<(u32, i64)>,
}

impl Held {
    fn clear(&mut self) {
        self.kept.clear();
        self.once.clear();
    }

    fn stored(scale: u32, v: f64) -> Option<i64> {
        v.is_finite().then(|| (v * f64::from(scale)).clamp(0.0, 2e9).round() as i64)
    }

    fn keep(&mut self, id: u32, scale: u32, v: f64) {
        self.kept.extend(Self::stored(scale, v).map(|v| (id, v)));
    }

    fn once(&mut self, id: u32, scale: u32, v: f64) {
        self.once.extend(Self::stored(scale, v).map(|v| (id, v)));
    }

    fn write(&mut self, s: &mut Sample) {
        for &(id, v) in self.kept.iter().chain(&self.once) {
            s.set(id, v);
        }
        self.once.clear();
    }
}

/// TTL for `write_linux_extra_sensors` output cached in `Linux::sensor_list`
/// (matches `Hwmon::refresh_fast`'s 2 s cadence).
const EXTRA_SENSORS_TTL_NS: u64 = 2_000_000_000;
/// How long recent `SENSORS` (`N`) demand keeps slow panel-only polling active
/// on `slow_tick` before returning to zero background panel overhead on idle hosts.
const SENSORS_DEMAND_TTL_NS: u64 = 30_000_000_000;

mod hw;
mod sample;
mod scan;
mod slow_poller;
mod soc;

use hw::*;
use soc::*;

#[derive(Default)]
struct Ids {
    cpu: u32,
    usr: u32,
    sys: u32,
    iow: u32,
    nice: u32,
    irq: u32,
    /// registered once the hypervisor has taken any time
    steal: Option<u32>,
    ctxt: u32,
    intr: u32,
    /// estab retrans active passive
    tcp: [u32; 4],
    load1: u32,
    load5: u32,
    load15: u32,
    mhz: u32,
    mhz_e: Option<u32>,
    mhz_p: Option<u32>,
    mhz_s: Option<u32>,
    run: u32,
    blk: u32,
    threads: u32,
    forks: u32,
    psi: [u32; 6],
    /// stall.* ms/s, same order as psi
    stall: [u32; 6],
    cmax: u32,
    cbusy: u32,
    mtotal: u32,
    mavail: u32,
    mused: u32,
    mcache: u32,
    mfree: u32,
    mwired: u32,
    mapp: u32,
    mdirty: u32,
    mwback: u32,
    mslab: u32,
    /// mem.huge, mem.hugefree: only where huge pages are set aside
    mhuge: Option<[u32; 2]>,
    swused: u32,
    swtotal: u32,
    swin: u32,
    swout: u32,
    majflt: u32,
    zorig: u32,
    zmem: u32,
    arc: u32,
    archit: u32,
    pkg: Option<u32>,
    rapl_core: Option<u32>,
    rapl_dram: Option<u32>,
    rapl_psys: Option<u32>,
    cpu_e: Option<u32>,
    cpu_p: Option<u32>,
    cpu_s: Option<u32>,
    procs: u32,
}

impl Ids {
    fn add_rapl(&mut self, reg: &mut Registry, domains: parse::RaplDomains) {
        if domains.pkg {
            self.pkg = Some(reg.add("p.pkg", 10));
        }
        if domains.core {
            self.rapl_core = Some(reg.add("p.core", 10));
        }
        if domains.dram {
            self.rapl_dram = Some(reg.add("p.dram", 10));
        }
        if domains.psys {
            self.rapl_psys = Some(reg.add("p.psys", 10));
        }
    }

    fn sample_rapl(&self, s: &mut Sample, watts: parse::RaplWatts) {
        if let (Some(id), Some(v)) = (self.pkg, watts.pkg) {
            s.set_f(id, 10, v);
        }
        if let (Some(id), Some(v)) = (self.rapl_core, watts.core) {
            s.set_f(id, 10, v);
        }
        if let (Some(id), Some(v)) = (self.rapl_dram, watts.dram) {
            s.set_f(id, 10, v);
        }
        if let (Some(id), Some(v)) = (self.rapl_psys, watts.psys) {
            s.set_f(id, 10, v);
        }
    }
}

pub struct Linux {
    pub nv: Option<Nvml>,
    nv_reload: nvml::Reload,
    /// PCI address -> N of `gN`, for every GPU seen in this run
    nv_known: Vec<(String, usize)>,
    buf: Vec<u8>,
    /// refreshed on the rate tick
    held: Held,
    /// the last two rate ticks
    last_rate: [Option<u64>; 2],
    /// what did not fit its cap (`truncated` in the info)
    truncated: Vec<&'static str>,
    /// total ticks, context switches and interrupts at the last rate tick
    stat_prev: Option<(CpuTicks, u64, u64)>,
    f_snmp: Option<File>,
    tcp_prev: Option<parse::TcpCounters>,
    cores_prev: Vec<CpuTicks>,
    cores_cur: Vec<CpuTicks>,
    /// Per-core tier (`b'E'`, `b'P'`, `b'S'`) when heterogeneous, empty when homogeneous.
    core_tiers: Vec<u8>,
    ncores: usize,
    total_prev: Option<CpuTicks>,
    forks_prev: Option<u64>,
    prev_ns: u64,
    f_stat: Option<File>,
    f_load: Option<File>,
    f_mem: Option<File>,
    f_vm: Option<File>,
    f_disk: Option<File>,
    f_net: Option<File>,
    f_psi: [Option<File>; 3],
    psi_prev: [[Option<u64>; 2]; 3],
    vm_prev: Option<parse::VmStat>,
    f_arc: Option<File>,
    arc_prev: Option<parse::Arc>,
    zram: Vec<File>,
    disks: Vec<DiskState>,
    nets: Vec<NetState>,
    temps: Vec<TempState>,
    /// `drm_cards` at the last rescan, and the AMD and Intel GPUs seen
    drm_sig: Vec<(String, u64)>,
    amd: Vec<AmdState>,
    amd_known: Vec<String>,
    intel: Vec<IntelGpuState>,
    intel_known: Vec<String>,
    /// Qualcomm Adreno GPUs discovered via `/sys/class/devfreq` (`qN.*`)
    adreno: Vec<AdrenoState>,
    /// Unprivileged `msm` DRM `fdinfo` scanner for real Adreno GPU busy % and resident memory
    msm_scan: Option<MsmGpuScan>,
    /// Optional Tier-1 `bedside-read` helper (or direct debugfs) for Hexagon NPU `cdsp` and global `msm` GEM memory
    qcom: QcomDebug,
    /// Qualcomm multi-zone GPU thermal files (maximum -> `q0.t`, cached on `medium_tick`)
    adreno_temps: Vec<File>,
    adreno_temp_last: Option<i64>,
    /// Qualcomm Hexagon NPU (HVX/HMX) thermal files (maximum -> `t.npu`, cached on `medium_tick`)
    npu_temps: Vec<File>,
    npu_temp_last: Option<i64>,
    npu_temp_id: Option<u32>,
    /// Qualcomm Hexagon NPU active utilization % (`npu.u`) from `qcom_stats/cdsp`
    npu_u_id: Option<u32>,
    /// Qualcomm Hexagon CDSP remoteproc `state` file (for sensors panel + `npu=` info)
    cdsp_state: Option<File>,
    /// Qualcomm multi-zone CPU thermal files (maximum -> `t.cpu`, cached on `medium_tick`)
    cpu_multi_files: Vec<File>,
    cpu_multi_id: Option<u32>,
    cpu_multi_last: Option<i64>,
    /// Qualcomm per-core thermal sensors: `(cpu_idx, t.c.N id, indices into cpu_multi_files, last_max)`
    qcom_core_temps: Vec<(usize, u32, Vec<usize>, Option<i64>)>,
    /// this is a container's network namespace
    in_container: bool,
    nv_ids: Vec<[u32; 14]>,
    /// held between slow ticks: limit, fan, pstate, enc, dec
    nv_slow: Vec<[Option<f64>; 5]>,
    /// held between medium ticks: memory used, total (bytes)
    nv_mem: Vec<(Option<u64>, Option<u64>)>,
    last_slow_dev: Option<u64>,
    nv_paged: usize,
    rapl: Rapl,
    last_scan: u64,
    last_slow: Option<u64>,
    cpu_name: String,
    fs: Fs,
    boot_time: Option<i64>,
    /// CPU frequency: CPU number and scaling_cur_freq (kHz), else /proc/cpuinfo
    freq: Vec<(usize, File)>,
    f_cpuinfo: Option<File>,
    mhz_last: Option<f64>,
    mhz_tiers_last: [Option<f64>; 3],
    media_codec: Option<MediaCodecState>,
    cooling: Vec<CoolingState>,
    thermal_id: Option<u32>,
    thermal_last: Option<i64>,
    last_medium: Option<u64>,
    /// Intel coretemp "Core K" inputs and their last values
    ct_files: Vec<File>,
    ct_last: Vec<Option<i64>>,
    /// per logical CPU: (coretemp slot, t.c.N series id); slot usize::MAX = none
    ct_of_cpu: Vec<(usize, u32)>,
    ct_scanned: bool,
    id: Ids,
    core_ids: Vec<u32>,
    prof: Prof<9>,
    /// every hwmon reading, for the sensors panel; board temperatures and
    /// chassis fans also become series (t.board, fan.N)
    hw: Hwmon,
    module_ids: Option<[u32; 4]>,
    /// Single-rail I2C INA2xx hardware power monitor (`p.module`)
    ina_power_id: Option<u32>,
    /// Raspberry Pi 4 software power model state (active only when no hardware
    /// power monitor is present)
    pi4_model: Option<Pi4Model>,
    /// `(p.sys, p.cpu, Option<p.gpu>)` series ids for the Pi 4 power model
    pi4_ids: Option<(u32, u32, Option<u32>)>,
    pi4_periph: PeriphState,
    pi4_wall_last: Option<f64>,
    /// Raspberry Pi VideoCore `/dev/vcio` mailbox client (direct or `bedside-vcio`)
    vcio: vcio::Vcio,
    vcio_last: VcioReading,
    orin_gpu_temp: Option<File>,
    jetson_load: Option<(u32, File)>,
    board_id: Option<u32>,
    fan_ids: Vec<(u32, usize)>,
    batt_id: Option<u32>,
    /// batt (%), ac (0/1) and batt.min (to empty, or to full when on AC)
    batt_ids: Option<[u32; 3]>,
    /// the battery's dynamic sysfs handles (or uevent fallback), kept open and
    /// polled asynchronously on `slow_tick`, plus its most recent reading
    batt_file: Option<std::sync::Arc<sensors::BatteryFile>>,
    batt_last: Option<sensors::Battery>,
    /// true right after `scan_sensors` populates `batt_last` from `BatteryFile::find()`,
    /// so the very first `slow_tick` reuses it instead of re-reading immediately
    batt_seeded: bool,
    /// true when the background slow poller's `batt_file.read()` returned None,
    /// triggering a re-probe at the next 60 s rescan
    batt_lost: bool,
    /// `sensors::hwmon_sig` at the last rescan (None: not scanned yet)
    hw_sig: Option<Vec<(String, u64)>>,
    /// incremented whenever `hw.scan_with_temps()` runs so in-flight slow-poller hwmon indices stay valid
    hw_gen: u64,
    /// lazy background worker for slow-blocking `slow_tick` device reads
    slow_poller: Option<slow_poller::SlowPoller>,
    /// true once slow hwmon drive values for `hw_gen` are populated (or when no slow hwmon items exist)
    slow_hw_ready: bool,
    /// `hw_gen` currently in flight on `slow_poller` (avoids duplicate submissions)
    hw_in_flight_gen: u64,
    /// monotonic ns of last `sensor_list()` demand (0 = never demanded)
    sensors_demanded_ns: u64,
    /// monotonic ns when a `poll_ps_sensors` request was last submitted (0 = none in flight)
    ps_in_flight_ns: u64,
    /// Wi-Fi reading drained during `sensor_list(&Registry)` awaiting `&mut Registry` on next `sample()`
    pending_wifi: Option<slow_poller::WifiRaw>,
    /// cached output of fast Linux extra sensors (devfreq, backlight, governor) and its timestamp
    extra_sensors: String,
    extra_sensors_ns: u64,
    /// cached output of `/sys/class/power_supply` extra sensors (USB-C PD, charge limit, HID),
    /// populated off-thread by `SlowPoller` so EC/PMIC-GLINK never stalls `SENSORS` (`N`)
    ps_sensors: String,
    ps_sensors_ready: bool,
    /// /proc/net/wireless: wifi.rssi and wifi.noise (dBm), registered once a
    /// wireless interface reports a level, refreshed every 10 s on `slow_tick`.
    wifi: WifiState,
    /// device-tree board name (ARM boards: "Raspberry Pi 4 Model B Rev 1.2")
    board: Option<String>,
    /// Broadcom V3D (Raspberry Pi 4/5): gpu_stats, reusable queue buffers, v0.u id
    v3d: Option<V3dState>,
    /// Raspberry Pi firmware under-voltage alarm (rpi_volt in0_lcrit_alarm), pi.uv id
    uv: Option<(File, u32)>,
    /// when the under-voltage alarm was last seen set (monotonic ns: a
    /// Pi without a clock battery steps its wall clock at NTP sync)
    uv_last: Option<u64>,
    /// Linux container cgroup v2 handle (None on bare-metal/VM hosts)
    cgroup: Option<ContainerCgroup>,
    /// Host total physical memory in bytes from `/proc/meminfo` (for comparing
    /// against cgroup v2 `memory.max` in `info()` and `sample_mem()`)
    host_mem_bytes: u64,
    /// Storage health (F-13): ZFS pool state, mdraid state, and NVMe/SATA SMART.
    storage_health: super::storage_health::StorageHealth,
}

#[derive(Clone, Copy)]
struct WifiLast {
    rssi: Option<i64>,
    noise: Option<i64>,
    rate: Option<f64>,
    cca: Option<f64>,
}

struct WifiState {
    file: Option<std::sync::Arc<File>>,
    #[cfg(test)]
    nl: Option<Nl80211>,
    #[cfg(test)]
    nl_tried: bool,
    ids: Option<[u32; 2]>,
    rate_id: Option<u32>,
    cca_id: Option<u32>,
    /// `(ifindex, freq_mhz, active_ms, busy_ms)` baseline; reset if iface or channel changes.
    prev_survey: Option<(u32, Option<u32>, u64, u64)>,
    channel: String,
    channel_dirty: bool,
    last: Option<WifiLast>,
}

/// Broadcom V3D `gpu_stats` state with reusable per-queue runtime buffers
/// (zero per-tick heap allocations).
struct V3dState {
    file: File,
    prev_ts: Option<u64>,
    prev_run: Vec<u64>,
    cur_run: Vec<u64>,
    id: u32,
}

fn open(path: impl AsRef<Path>) -> Option<File> {
    File::open(path).ok()
}

/// /proc and /sys text is ASCII; tolerate stray bytes rather than drop the read.
fn text(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap_or_else(|e| std::str::from_utf8(&b[..e.valid_up_to()]).unwrap_or(""))
}

fn read_text<'a>(f: &Option<File>, buf: &'a mut [u8]) -> Option<&'a str> {
    pread_all(f.as_ref()?, buf).map(text)
}

fn read_text_one<'a>(f: &Option<File>, buf: &'a mut [u8]) -> Option<&'a str> {
    pread_one(f.as_ref()?, buf).map(text)
}

/// A sysfs file holding one unsigned number.
fn read_u64(f: &File) -> Option<u64> {
    let mut b = [0u8; 64];
    parse::parse_u64_trimmed(pread_one(f, &mut b)?)
}

/// A sysfs file holding one signed number.
fn read_i64(f: &File) -> Option<i64> {
    let mut b = [0u8; 64];
    parse::parse_i64_bytes(pread_one(f, &mut b)?)
}

/// A sysfs temperature (millidegrees) in whole degrees, rounded.
fn read_temp(f: &File) -> Option<i64> {
    read_i64(f).map(|v| v.saturating_add(500).div_euclid(1000))
}

const ORIN_GPU: &str = "Orin (nvgpu)";

/// The platform bus links to each bound device regardless of its address
/// or nesting under host1x. Never guess between multiple integrated GPUs.
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
fn jetson_load(drivers: &Path) -> Option<File> {
    let mut device = None;
    for driver in ["gk20a", "nvgpu"] {
        let Ok(entries) = std::fs::read_dir(drivers.join(driver)) else { continue };
        for entry in entries.flatten() {
            if entry.file_name() == "module" || !entry.path().is_dir() {
                continue;
            }
            if device.replace(entry.path()).is_some() {
                return None;
            }
        }
    }
    open(device?.join("load"))
}

/// Only a single nvgpu entry may use the platform counter. A discrete
/// GPU can precede it in NVML's enumeration.
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
fn jetson_index<'a>(names: impl Iterator<Item = &'a str>) -> Option<usize> {
    let mut integrated = names.enumerate().filter(|(_, name)| name.ends_with("(nvgpu)"));
    let (index, _) = integrated.next()?;
    integrated.next().is_none().then_some(index)
}

fn jetson_percent(file: &File) -> Option<i64> {
    let load = read_u64(file)?;
    (load <= 1000).then(|| ((load + 5) / 10) as i64)
}

fn gpu_util(g: &nvml::Stats, load: Option<&File>) -> Option<i64> {
    if let Some(percent) = g.util.filter(|&v| v <= 100) {
        return Some(i64::from(percent));
    }
    if g.suspended {
        return None;
    }
    jetson_percent(load?)
}

impl Linux {
    /// Active NVIDIA NVML handle, for per-process GPU queries.
    pub fn nvml(&self) -> Option<&Nvml> {
        self.nv.as_ref()
    }

    pub fn new(reg: &mut Registry) -> io::Result<Linux> {
        let mut l = Linux {
            nv: None,
            nv_reload: Default::default(),
            nv_known: Vec::new(),
            buf: vec![0; 256 * 1024],
            held: Held::default(),
            last_rate: [None; 2],
            truncated: Vec::new(),
            stat_prev: None,
            f_snmp: open("/proc/net/snmp"),
            tcp_prev: None,
            cores_prev: Vec::new(),
            cores_cur: Vec::new(),
            core_tiers: detect_core_tiers_in(Path::new("/sys/devices/system/cpu")),
            ncores: 0,
            total_prev: None,
            forks_prev: None,
            prev_ns: 0,
            f_stat: open("/proc/stat"),
            f_load: open("/proc/loadavg"),
            f_mem: open("/proc/meminfo"),
            f_vm: open("/proc/vmstat"),
            f_disk: open("/proc/diskstats"),
            f_net: open("/proc/net/dev"),
            f_psi: [open("/proc/pressure/cpu"), open("/proc/pressure/memory"), open("/proc/pressure/io")],
            psi_prev: [[None; 2]; 3],
            vm_prev: None,
            f_arc: open("/proc/spl/kstat/zfs/arcstats"),
            arc_prev: None,
            zram: Vec::new(),
            disks: Vec::new(),
            nets: Vec::new(),
            temps: Vec::new(),
            drm_sig: Vec::new(),
            amd: Vec::new(),
            amd_known: Vec::new(),
            intel: Vec::new(),
            intel_known: Vec::new(),
            adreno: Vec::new(),
            msm_scan: None,
            qcom: QcomDebug::new_inactive(),
            adreno_temps: Vec::new(),
            adreno_temp_last: None,
            npu_temps: Vec::new(),
            npu_temp_last: None,
            npu_temp_id: None,
            npu_u_id: None,
            cdsp_state: discover_qcom_cdsp_state(Path::new("/sys/class/remoteproc")).and_then(open),
            cpu_multi_files: Vec::new(),
            cpu_multi_id: None,
            cpu_multi_last: None,
            qcom_core_temps: Vec::new(),
            in_container: false,
            nv_ids: Vec::new(),
            nv_slow: Vec::new(),
            nv_mem: Vec::new(),
            last_slow_dev: None,
            nv_paged: 0,
            rapl: Rapl::new_inactive(),
            last_scan: 0,
            last_slow: None,
            cpu_name: String::new(),
            fs: Fs::default(),
            boot_time: None,
            freq: Vec::new(),
            f_cpuinfo: None,
            mhz_last: None,
            mhz_tiers_last: [None; 3],
            media_codec: None,
            cooling: Vec::new(),
            thermal_id: None,
            thermal_last: None,
            last_medium: None,
            ct_files: Vec::new(),
            ct_last: Vec::new(),
            ct_of_cpu: Vec::new(),
            ct_scanned: false,
            id: Ids::default(),
            core_ids: Vec::new(),
            prof: Prof::new(PHASES, sys::mono_ns),
            hw: Hwmon::default(),
            module_ids: None,
            ina_power_id: None,
            pi4_model: None,
            pi4_ids: None,
            pi4_periph: PeriphState::default(),
            pi4_wall_last: None,
            vcio: vcio::Vcio::new_inactive(),
            vcio_last: VcioReading::default(),
            orin_gpu_temp: None,
            jetson_load: None,
            board_id: None,
            fan_ids: Vec::new(),
            batt_id: None,
            batt_ids: None,
            batt_file: None,
            batt_last: None,
            batt_seeded: false,
            batt_lost: false,
            hw_sig: None,
            hw_gen: 0,
            slow_poller: None,
            slow_hw_ready: true,
            hw_in_flight_gen: 0,
            sensors_demanded_ns: 0,
            ps_in_flight_ns: 0,
            pending_wifi: None,
            extra_sensors: String::new(),
            extra_sensors_ns: 0,
            ps_sensors: String::new(),
            ps_sensors_ready: false,
            wifi: WifiState {
                file: open("/proc/net/wireless").map(std::sync::Arc::new),
                #[cfg(test)]
                nl: None,
                #[cfg(test)]
                nl_tried: false,
                ids: None,
                rate_id: None,
                cca_id: None,
                prev_survey: None,
                channel: String::new(),
                channel_dirty: false,
                last: None,
            },
            board: None,
            v3d: None,
            uv: None,
            uv_last: None,
            cgroup: ContainerCgroup::detect(),
            host_mem_bytes: 0,
            storage_health: super::storage_health::StorageHealth::default(),
        };
        l.in_container = l.cgroup.is_some() || cgroup::has_container_marker(Path::new("/"), Path::new("/proc"));
        l.register_fixed(reg);
        l.read_cpu_name();
        l.open_freq(reg);
        l.load_nvml(reg);
        let now_ns = sys::mono_ns();
        l.rapl = Rapl::new(now_ns);
        if l.rapl.mode != Mode::None {
            l.add_rapl(reg);
        }
        l.pi4_model = l.board.as_deref().and_then(rpi_power::parse_pi4_model);
        if l.board.as_deref().is_some_and(|b| b.starts_with("Raspberry Pi")) {
            l.vcio = vcio::Vcio::new(now_ns);
            if l.vcio.mode != vcio::Mode::None {
                l.vcio_last = l.vcio.read(now_ns);
            }
        }
        if l.pi4_model.is_some() {
            l.pi4_periph = rpi_power::probe_peripherals_in(Path::new("/sys"));
        }
        l.rescan(reg, now_ns);
        let has_qcom = !l.adreno.is_empty() || l.cdsp_state.is_some() || !l.npu_temps.is_empty();
        if has_qcom {
            l.qcom = QcomDebug::new(true, now_ns);
            if l.qcom.has_cdsp && l.npu_u_id.is_none() {
                l.npu_u_id = Some(reg.add("npu.u", 1));
            }
        }
        if let Some((act, susp)) = discover_media_codec_in(Path::new("/sys/class/video4linux"))
            && let (Some(fa), Some(fs)) = (open(act), open(susp))
        {
            l.media_codec = Some(MediaCodecState { active_ms: fa, suspended_ms: fs, prev_pm: None, id_dec: reg.add("media.dec", 1), last_pct: None });
        }
        l.cooling = discover_cooling_devices_in(Path::new("/sys/class/thermal"));
        if !l.cooling.is_empty() {
            l.thermal_id = Some(reg.add("thermal", 1));
        }
        l.last_scan = now_ns;
        Ok(l)
    }

    /// Load NVML (again) and register its GPUs' series. The old handles are
    /// closed first: while they are open the driver cannot be unloaded.
    fn load_nvml(&mut self, reg: &mut Registry) {
        self.nv = None;
        self.nv_ids.clear();
        self.nv_slow.clear();
        self.nv_mem.clear();
        let Some(mut nv) = Nvml::load() else { return };
        nv.keep_slots(&mut self.nv_known);
        let _ = nv.read(0, true, true);
        self.nv_paged = Nvml::page_out_init_memory();
        const NAMES: [&str; 14] = ["u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps", "enc", "dec"];
        for i in 0..nv.n() {
            let slot = nv.slot(i);
            let mut ids = [0u32; 14];
            for (k, n) in NAMES.iter().enumerate() {
                ids[k] = reg.add(&format!("g{slot}.{n}"), if k == 4 { 10 } else { 1 });
            }
            self.nv_ids.push(ids);
            self.nv_slow.push([None; 5]);
            self.nv_mem.push((None, None));
        }
        if nv.over {
            self.truncate("gpus", nvml::MAX_DEVS);
        }
        self.nv = Some(nv);
    }

    /// Note, and log the first time, that only `max` of something are recorded.
    fn truncate(&mut self, what: &'static str, max: usize) {
        if !self.truncated.contains(&what) {
            crate::elog!("this machine has more {what} than the {max} bedside records; the rest are left out");
            self.truncated.push(what);
        }
    }

    fn add_rapl(&mut self, reg: &mut Registry) {
        self.id.add_rapl(reg, self.rapl.domains());
    }

    fn register_fixed(&mut self, r: &mut Registry) {
        let id = &mut self.id;
        id.cpu = r.add("cpu", 10);
        id.usr = r.add("cpu.usr", 1);
        id.sys = r.add("cpu.sys", 1);
        id.iow = r.add("cpu.iow", 1);
        id.nice = r.add("cpu.nice", 1);
        id.irq = r.add("cpu.irq", 10);
        id.ctxt = r.add("ctxt", 1);
        id.intr = r.add("intr", 1);
        id.load1 = r.add("load1", 100);
        id.load5 = r.add("load5", 100);
        id.load15 = r.add("load15", 100);
        id.run = r.add("procs.run", 1);
        id.blk = r.add("procs.blk", 1);
        id.threads = r.add("procs.threads", 1);
        id.forks = r.add("forks", 1);
        for (i, n) in ["psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"].iter().enumerate() {
            id.psi[i] = r.add(n, 1);
        }
        id.mtotal = r.add("mem.total", 1);
        id.mavail = r.add("mem.avail", 1);
        id.mused = r.add("mem.used", 1);
        id.mcache = r.add("mem.cache", 1);
        id.mfree = r.add("mem.free", 1);
        id.mwired = r.add("mem.wired", 1);
        id.mapp = r.add("mem.app", 1);
        id.mdirty = r.add("mem.dirty", 1);
        id.mwback = r.add("mem.wback", 1);
        id.mslab = r.add("mem.slab", 1);
        if self.f_snmp.is_some() {
            id.tcp = [r.add("tcp.estab", 1), r.add("tcp.retrans", 100), r.add("tcp.active", 100), r.add("tcp.passive", 100)];
        }
        id.swused = r.add("swap.used", 1);
        id.swtotal = r.add("swap.total", 1);
        id.swin = r.add("swap.in", 1);
        id.swout = r.add("swap.out", 1);
        id.majflt = r.add("majflt", 1);
        id.procs = r.add("procs", 1);
        if self.f_arc.is_some() {
            id.arc = r.add("arc.size", 1);
            id.archit = r.add("arc.hit", 1);
        }
        id.cmax = r.add("cpu.max", 10);
        id.cbusy = r.add("cpu.nbusy", 1);
        if self.core_tiers.contains(&b'E') {
            id.cpu_e = Some(r.add("cpu.e", 1));
        }
        if self.core_tiers.contains(&b'P') {
            id.cpu_p = Some(r.add("cpu.p", 1));
        }
        if self.core_tiers.contains(&b'S') {
            id.cpu_s = Some(r.add("cpu.s", 1));
        }
        // kernels without PSI (or with psi=0) get no stall.* series
        if self.f_psi.iter().any(Option::is_some) {
            for (i, n) in ["stall.cpu", "stall.cpu.f", "stall.mem", "stall.mem.f", "stall.io", "stall.io.f"].iter().enumerate() {
                id.stall[i] = r.add(n, 1);
            }
        }
    }

    fn open_freq(&mut self, reg: &mut Registry) {
        // an offline CPU has no cpufreq: look at every one there is
        for cpu in parse::cpu_numbers(&sys::list_dir("/sys/devices/system/cpu")) {
            if let Some(f) = open(format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq")) {
                self.freq.push((cpu, f));
            }
        }
        if self.freq.is_empty() {
            self.f_cpuinfo = open("/proc/cpuinfo");
            if self.f_cpuinfo.is_none() {
                return;
            }
        }
        self.id.mhz = reg.add("cpu.mhz", 1);
        if !self.freq.is_empty() {
            if self.core_tiers.contains(&b'E') {
                self.id.mhz_e = Some(reg.add("cpu.e.mhz", 1));
            }
            if self.core_tiers.contains(&b'P') {
                self.id.mhz_p = Some(reg.add("cpu.p.mhz", 1));
            }
            if self.core_tiers.contains(&b'S') {
                self.id.mhz_s = Some(reg.add("cpu.s.mhz", 1));
            }
        }
    }

    fn read_mhz(&self, buf: &mut [u8]) -> (Option<f64>, [Option<f64>; 3]) {
        if !self.freq.is_empty() {
            let (mut sum, mut n) = (0f64, 0usize);
            let mut tsum = [0f64; 3];
            let mut tn = [0usize; 3];
            for &(cpu, ref f) in &self.freq {
                let Some(v) = read_u64(f) else { continue };
                let khz = v as f64;
                sum += khz;
                n += 1;
                if let Some(ti) = match self.core_tiers.get(cpu).copied() {
                    Some(b'E') => Some(0),
                    Some(b'P') => Some(1),
                    Some(b'S') => Some(2),
                    _ => None,
                } {
                    tsum[ti] += khz;
                    tn[ti] += 1;
                }
            }
            let tiers = std::array::from_fn(|i| (tn[i] > 0).then(|| tsum[i] / tn[i] as f64 / 1000.0));
            return ((n > 0).then(|| sum / n as f64 / 1000.0), tiers);
        }
        (parse::parse_cpuinfo_mhz(read_text(&self.f_cpuinfo, buf).unwrap_or("")), [None; 3])
    }

    pub fn info_dirty(&mut self) -> bool {
        std::mem::take(&mut self.wifi.channel_dirty)
    }

    /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
    pub fn info(&self, out: &mut String) {
        use std::fmt::Write as _;
        out.push_str("os=linux\n");
        if let Some(cg) = &self.cgroup {
            out.push_str("container=1\n");
            if cg.v1 {
                out.push_str("note.cgroup=cgroup v1: this container's limits are not read; CPU and memory are the host's\n");
            }
            let lim = cg.limits();
            if let Some(cpus) = lim.constrained_cpus(self.ncores) {
                let _ = writeln!(out, "cgroup.cpu_quota={}", cgroup::format_cpu_quota(cpus));
            }
            if let Some(mem) = lim.constrained_mem_bytes(self.host_mem_bytes) {
                let _ = writeln!(out, "cgroup.mem_limit={mem}");
            }
        }
        self.fs.info(out);
        self.storage_health.info(out);
        let _ = write!(out, "cpu={}\ncores={}\n", self.cpu_name, self.ncores);
        write_core_tiers_info(&self.core_tiers, out);
        if let Some(b) = &self.board {
            let _ = writeln!(out, "board={b}");
        }
        let full: Vec<&str> = self.truncated.iter().copied().chain(self.fs.over.then_some("filesystems")).collect();
        if !full.is_empty() {
            let _ = writeln!(out, "truncated={}", full.join(","));
        }
        // gpu_series.<p>: vendor and the names of the usage, memory used,
        // memory total, power and temperature series (docs/PROTOCOL.md)
        if self.v3d.is_some() {
            out.push_str("gpu.v0=V3D\ngpu_series.v0=broadcom,v0.u,,,,\n");
        }
        if let Some(b) = self.boot_time {
            let _ = writeln!(out, "boot={b}");
        }
        if let Some(nv) = &self.nv {
            for i in 0..nv.n() {
                let n = nv.slot(i);
                let _ = writeln!(out, "gpu.g{n}={}\ngpu_series.g{n}=nvidia,g{n}.u,g{n}.mem,g{n}.memt,g{n}.pw,g{n}.t", nv.dev_name(i));
                if !nv.pci_id(i).is_empty() {
                    let _ = writeln!(out, "gpu_id.g{n}={}", nv.pci_id(i));
                }
            }
        } else if self.jetson_load.is_some() {
            out.push_str("gpu.g0=NVIDIA Tegra (nvgpu)\ngpu_series.g0=nvidia,g0.u,,,,\n");
        }
        for a in &self.amd {
            let i = a.idx;
            let _ = writeln!(out, "gpu_id.a{i}={}", a.pci);
            let _ = writeln!(out, "gpu.a{i}={}", if a.apu { "Radeon (integrated)" } else { "Radeon" });
            // an APU's graphics power is p.apu.gfx; a discrete GPU's aN.pw
            let pw = if a.apu { "p.apu.gfx".to_string() } else { format!("a{i}.pw") };
            let _ = writeln!(out, "gpu_series.a{i}=amd,a{i}.u,a{i}.vram,a{i}.vramt,{pw},a{i}.t");
        }
        for g in &self.intel {
            let i = g.idx;
            let _ = writeln!(out, "gpu_id.i{i}={}", g.pci);
            let name = if g.discrete { "Intel Graphics" } else { "Intel Graphics (integrated)" };
            let _ = writeln!(out, "gpu.i{i}={name}");
            let u = if g.id_u.is_some() { format!("i{i}.u") } else { String::new() };
            let mem = if g.id_mem.is_some() { format!("i{i}.mem") } else { String::new() };
            let memt = if g.id_memt.is_some() { format!("i{i}.memt") } else { String::new() };
            let pw = if g.id_pw.is_some() { format!("i{i}.pw") } else { String::new() };
            let t = if g.id_t.is_some() { format!("i{i}.t") } else { String::new() };
            let _ = writeln!(out, "gpu_series.i{i}=intel,{u},{mem},{memt},{pw},{t}");
        }
        for g in &self.adreno {
            let i = g.idx;
            let _ = writeln!(out, "gpu.q{i}={}", g.name);
            let u = if g.id_u.is_some() { format!("q{i}.u") } else { String::new() };
            let mem = if g.id_mem.is_some() { format!("q{i}.mem") } else { String::new() };
            let memt = if g.id_memt.is_some() { format!("q{i}.memt") } else { String::new() };
            let t = if g.id_t.is_some() { format!("q{i}.t") } else { String::new() };
            let _ = writeln!(out, "gpu_series.q{i}=qualcomm,{u},{mem},{memt},,{t}");
        }
        if self.cdsp_state.is_some() || !self.npu_temps.is_empty() || self.npu_u_id.is_some() {
            out.push_str("npu=Qualcomm Hexagon\n");
        }
        let addrs = sys::ipv4_addrs();
        for n in &self.nets {
            let _ = writeln!(out, "if.{}={}", n.name, n.kind);
            if let Some(a) = sys::ipv4_in(&addrs, &n.name) {
                let _ = writeln!(out, "addr.{}={a}", n.name);
            }
        }
        if !self.wifi.channel.is_empty() {
            let _ = writeln!(out, "wifi.channel={}", self.wifi.channel);
        }
        if !self.rapl.problem.is_empty() && self.rapl.mode == Mode::None {
            let _ = writeln!(out, "note.rapl={}", self.rapl.problem);
        }
        match self.rapl.mode {
            Mode::Helper => out.push_str("rapl=helper\n"),
            Mode::Direct => out.push_str("rapl=direct\n"),
            Mode::None => {}
        }
        if self.pi4_ids.is_some() {
            out.push_str("power_method=model\n");
        }
        match self.vcio.mode {
            vcio::Mode::Helper => out.push_str("vcio=helper\n"),
            vcio::Mode::Direct => out.push_str("vcio=direct\n"),
            vcio::Mode::None => {
                if !self.vcio.problem.is_empty() {
                    let _ = writeln!(out, "note.vcio={}", self.vcio.problem);
                }
            }
        }
        if !self.qcom.problem.is_empty() && self.qcom.mode == QcomMode::None {
            let _ = writeln!(out, "note.qcom={}", self.qcom.problem);
        }
        match self.qcom.mode {
            QcomMode::Helper => out.push_str("qcom=helper\n"),
            QcomMode::Direct => out.push_str("qcom=direct\n"),
            QcomMode::None => {}
        }
        for (k, &(_, item)) in self.fan_ids.iter().enumerate() {
            let it = &self.hw.items[item];
            let _ = writeln!(out, "fan.{k}={}", it.label);
            if let Some(x) = it.max {
                let _ = writeln!(out, "fan.{k}.max={:.0}", x);
            }
        }
        out.push_str("sensors=1\n");
        if self.nv_paged > 0 {
            let _ = writeln!(out, "nvml_paged_kib={}", self.nv_paged / 1024);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapl_domains_register_and_sample_all_zones() {
        let mut reg = Registry::new();
        let mut ids = Ids::default();
        ids.add_rapl(&mut reg, parse::RaplDomains { pkg: true, core: true, dram: true, psys: true });
        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        ids.sample_rapl(&mut s, parse::RaplWatts { pkg: Some(42.5), core: Some(28.0), dram: Some(6.4), psys: Some(65.1) });
        assert_eq!(s.get(reg.find("p.pkg").unwrap()), 425);
        assert_eq!(s.get(reg.find("p.core").unwrap()), 280);
        assert_eq!(s.get(reg.find("p.dram").unwrap()), 64);
        assert_eq!(s.get(reg.find("p.psys").unwrap()), 651);

        let mut reg2 = Registry::new();
        let mut ids2 = Ids::default();
        ids2.add_rapl(&mut reg2, parse::RaplDomains { pkg: true, core: false, dram: true, psys: false });
        assert!(reg2.find("p.pkg").is_some());
        assert!(reg2.find("p.core").is_none());
        assert!(reg2.find("p.dram").is_some());
        assert!(reg2.find("p.psys").is_none());
    }

    #[test]
    fn intel_gpu_i915_and_xe_sampling() {
        let tmp = crate::store::TmpDir::new("intel-drm");
        let root = &tmp.0;
        // card0: i915 integrated GPU (rc6 + frequency)
        put(root, "card0/device/vendor", "0x8086\n");
        std::fs::create_dir_all(root.join("drivers/i915")).unwrap();
        std::os::unix::fs::symlink(root.join("drivers/i915"), root.join("card0/device/driver")).unwrap();
        put(root, "card0/gt/gt0/rc6_residency_ms", "1000\n");
        put(root, "card0/gt/gt0/rps_act_freq_mhz", "750\n");
        // card1: xe discrete GPU (idle residency + freq + energy1_input + power1_max + temp + vram)
        put(root, "card1/device/vendor", "0x8086\n");
        std::fs::create_dir_all(root.join("drivers/xe")).unwrap();
        std::os::unix::fs::symlink(root.join("drivers/xe"), root.join("card1/device/driver")).unwrap();
        put(root, "card1/device/tile0/gt0/gtidle/idle_residency_ms", "5000\n");
        put(root, "card1/device/tile0/gt0/freq0/act_freq", "2100\n");
        put(root, "card1/device/mem_info_vram_total", &(8u64 << 30).to_string());
        put(root, "card1/device/mem_info_vram_used", &(2u64 << 30).to_string());
        put(root, "card1/device/hwmon/hwmon4/name", "xe\n");
        put(root, "card1/device/hwmon/hwmon4/energy1_input", "10000000\n");
        put(root, "card1/device/hwmon/hwmon4/power1_max", "190000000\n");
        put(root, "card1/device/hwmon/hwmon4/temp1_input", "54400\n");

        let found = parse::discover_intel_gpus_in(root, &sys::list_dir(root));
        assert_eq!(found.len(), 2);
        let mut reg = Registry::new();
        let mut gpus: Vec<IntelGpuState> = found.iter().enumerate().filter_map(|(i, p)| open_intel_gpu(p, i, &mut reg)).collect();
        assert_eq!(gpus.len(), 2);
        assert!(!gpus[0].discrete);
        assert!(gpus[1].discrete);

        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        for g in &mut gpus {
            sample_intel_gpu(g, &mut s, 0.0);
        }
        assert_eq!(s.get(reg.find("i0.sm").unwrap()), 750);
        assert_eq!(s.get(reg.find("i1.sm").unwrap()), 2100);
        assert_eq!(s.get(reg.find("i1.mem").unwrap()), 2048);
        assert_eq!(s.get(reg.find("i1.memt").unwrap()), 8192);
        assert_eq!(s.get(reg.find("i1.pl").unwrap()), 190);
        assert_eq!(s.get(reg.find("i1.t").unwrap()), 54);
        assert_eq!(s.get(reg.find("i0.u").unwrap()), crate::codec::MISSING);
        assert_eq!(s.get(reg.find("i1.pw").unwrap()), crate::codec::MISSING);

        put(root, "card0/gt/gt0/rc6_residency_ms", "1250\n");
        put(root, "card1/device/tile0/gt0/gtidle/idle_residency_ms", "5400\n");
        put(root, "card1/device/hwmon/hwmon4/energy1_input", "55000000\n");
        s.reset(reg.count(), sys::now());
        for g in &mut gpus {
            sample_intel_gpu(g, &mut s, 1.0);
        }
        assert_eq!(s.get(reg.find("i0.u").unwrap()), 75);
        assert_eq!(s.get(reg.find("i1.u").unwrap()), 60);
        assert_eq!(s.get(reg.find("i1.pw").unwrap()), 450);
    }

    fn put(root: &Path, p: &str, body: &str) {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn jetson_load_follows_platform_links_and_rejects_ambiguity() {
        let tmp = crate::store::TmpDir::new("jetson-drivers");
        let root = &tmp.0;
        put(root, "other/gpu.0/load", "800");
        put(root, "gk20a/module/load", "500");
        assert!(jetson_load(root).is_none());
        for (driver, device) in [("gk20a", "host1x/57000000.gpu"), ("nvgpu", "gpu.0")] {
            put(root, &format!("devices/{device}/load"), "730");
            let link = root.join(driver).join("gpu");
            std::fs::create_dir_all(root.join(driver)).unwrap();
            std::os::unix::fs::symlink(root.join("devices").join(device), &link).unwrap();
            assert_eq!(jetson_percent(&jetson_load(root).unwrap()), Some(73));
            std::fs::remove_file(link).unwrap();
            assert!(jetson_load(root).is_none());
        }
        put(root, "gk20a/first/load", "250");
        std::fs::create_dir(root.join("gk20a/second")).unwrap();
        assert!(jetson_load(root).is_none());
        put(root, "gk20a/second/load", "350");
        assert!(jetson_load(root).is_none());
    }

    #[test]
    fn jetson_load_matches_only_one_integrated_nvml_device() {
        assert_eq!(jetson_index(["GeForce"].into_iter()), None);
        assert_eq!(jetson_index(["GeForce", "Tegra (nvgpu)"].into_iter()), Some(1));
        assert_eq!(jetson_index([ORIN_GPU, "Tegra (nvgpu)"].into_iter()), None);
    }

    #[test]
    fn jetson_util_preserves_nvml_and_skips_suspended_gpu() {
        let tmp = crate::store::TmpDir::new("orin-util");
        put(&tmp.0, "load", "987\n");
        let file = open(tmp.0.join("load"));
        let mut g = nvml::Stats::default();
        assert_eq!(gpu_util(&g, None), None);
        for v in [0, 42, 100] {
            g.util = Some(v);
            assert_eq!(gpu_util(&g, file.as_ref()), Some(i64::from(v)));
        }
        g.util = Some(101);
        assert_eq!(gpu_util(&g, file.as_ref()), Some(99));
        g.suspended = true;
        g.util = None;
        assert_eq!(gpu_util(&g, file.as_ref()), None);
    }

    #[test]
    fn jetson_util_rounds_per_mille_and_drops_bad_samples() {
        let tmp = crate::store::TmpDir::new("orin-load");
        put(&tmp.0, "load", "0");
        let file = open(tmp.0.join("load")).unwrap();
        let g = nvml::Stats::default();
        for (raw, expected) in [
            ("0\n", Some(0)),
            ("494", Some(49)),
            ("495", Some(50)),
            ("1000", Some(100)),
            ("1001", None),
            ("-1", None),
            ("", None),
            ("bad", None),
            ("18446744073709551615", None),
            ("230", Some(23)),
        ] {
            put(&tmp.0, "load", raw);
            assert_eq!(gpu_util(&g, Some(&file)), expected, "{raw:?}");
        }
    }

    /// A failed read publishes nothing; a device that goes away is dropped
    /// at the rescan and picked up again under its new hwmonN.
    #[test]
    fn temps_no_stale_value_and_device_moves() {
        let tmp = crate::store::TmpDir::new("temps");
        let root = tmp.0.to_string_lossy().into_owned();
        put(&tmp.0, "hwmon0/name", "k10temp\n");
        put(&tmp.0, "hwmon0/temp1_input", "61400\n");
        put(&tmp.0, "hwmon1/name", "drivetemp\n");
        put(&tmp.0, "hwmon1/temp1_input", "38000\n");
        put(&tmp.0, "hwmon1/device/block/sda/size", "1\n");
        let mut reg = Registry::new();
        let mut temps = Vec::new();
        let mut s = Sample::new();
        let mut sig = None;
        let mut step = |temps: &mut Vec<TempState>, reg: &mut Registry, rescan: bool, slow: bool| {
            // a rescan with the tree unchanged keeps every open file
            if rescan && hwmon_changed(&mut sig, &root) {
                assert!(sync_temps(temps, reg, &sensors::temp_sources(&root).temps));
            }
            s.reset(reg.count(), sys::now());
            sample_temps(temps, slow, 0, |_| None, &mut s);
            let get = |n: &str| reg.find(n).map(|id| s.get(id)).filter(|&v| v != crate::codec::MISSING);
            (get("t.cpu"), get("t.sda"))
        };
        assert_eq!(step(&mut temps, &mut reg, true, false), (Some(61), Some(38)));
        let sda = reg.find("t.sda").unwrap();

        // between slow ticks the drive value is held
        put(&tmp.0, "hwmon1/temp1_input", "39000\n");
        assert_eq!(step(&mut temps, &mut reg, false, false), (Some(61), Some(38)));
        assert_eq!(step(&mut temps, &mut reg, false, true), (Some(61), Some(39)));

        // failed reads (sysfs answers ENODEV; here, unparsable): no value
        put(&tmp.0, "hwmon0/temp1_input", "");
        put(&tmp.0, "hwmon1/temp1_input", "");
        assert_eq!(step(&mut temps, &mut reg, false, true), (None, None));
        put(&tmp.0, "hwmon0/temp1_input", "62000\n");
        assert_eq!(step(&mut temps, &mut reg, false, false), (Some(62), None));

        // a rescan of an unchanged tree reopens nothing: the files kept open
        // still answer
        let paths: Vec<String> = temps.iter().map(|t| t.path.clone()).collect();
        let mut sig2 = None;
        assert!(hwmon_changed(&mut sig2, &root));
        assert!(!hwmon_changed(&mut sig2, &root));
        assert_eq!(step(&mut temps, &mut reg, true, true), (Some(62), None));
        assert_eq!(temps.iter().map(|t| t.path.clone()).collect::<Vec<_>>(), paths);

        // the drive disappears: dropped at the rescan
        std::fs::remove_dir_all(tmp.0.join("hwmon1")).unwrap();
        assert!(hwmon_changed(&mut sig2, &root));
        assert_eq!(step(&mut temps, &mut reg, true, true), (Some(62), None));
        assert_eq!(temps.len(), 1);

        // and returns as hwmon7: reopened there, same series id, read at once
        put(&tmp.0, "hwmon7/name", "drivetemp\n");
        put(&tmp.0, "hwmon7/temp1_input", "41000\n");
        put(&tmp.0, "hwmon7/device/block/sda/size", "1\n");
        assert_eq!(step(&mut temps, &mut reg, true, false), (Some(62), Some(41)));
        assert_eq!(reg.find("t.sda"), Some(sda));
        assert!(temps.iter().any(|t| t.name == "sda" && t.path.ends_with("hwmon7/temp1_input")));
    }

    /// A spinning disk doing no I/O is not asked for its temperature: the
    /// question can keep it from going to standby.
    #[test]
    fn an_idle_spinning_disk_is_left_alone() {
        let tmp = crate::store::TmpDir::new("spin");
        put(&tmp.0, "hwmon1/name", "drivetemp\n");
        put(&tmp.0, "hwmon1/temp1_input", "38000\n");
        let path = tmp.0.join("hwmon1/temp1_input").to_string_lossy().into_owned();
        assert!(spins("no-such-disk", &path));
        let mut reg = Registry::new();
        let mut temps = Vec::new();
        assert!(sync_temps(&mut temps, &mut reg, &[("no-such-disk".into(), path)]));
        let mut s = Sample::new();
        let mut step = |t_s: u64, ios: u64, deg: u32| {
            put(&tmp.0, "hwmon1/temp1_input", &format!("{deg}000\n"));
            s.reset(reg.count(), sys::now());
            sample_temps(&mut temps, true, t_s * 1_000_000_000, |_| Some(ios), &mut s);
            s.get(0)
        };
        assert_eq!(step(10, 500, 38), 38);
        assert_eq!(step(20, 501, 39), 39);
        assert_eq!(step(30, 501, 30), 39); // idle: the last value
        assert_eq!(step(1800, 501, 30), 39);
        assert_eq!(step(1821, 501, 30), 30); // half an hour after the last read
        assert_eq!(step(1830, 502, 35), 35); // busy again
    }

    #[test]
    fn drm_cards_are_numbered_by_address_and_change_with_their_inodes() {
        let tmp = crate::store::TmpDir::new("drmsig");
        for n in ["card10", "card1", "card1-DP-1", "renderD128", "card", "version"] {
            std::fs::create_dir_all(tmp.0.join(n)).unwrap();
        }
        let root = tmp.0.to_string_lossy().into_owned();
        let a = drm_cards(&root);
        assert_eq!(a.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["card1", "card10"]);
        std::fs::create_dir_all(tmp.0.join("card1-HDMI-A-1")).unwrap();
        assert_eq!(drm_cards(&root), a);
        std::fs::rename(tmp.0.join("card1"), tmp.0.join("old")).unwrap();
        std::fs::create_dir_all(tmp.0.join("card1")).unwrap();
        assert_ne!(drm_cards(&root), a);
        assert_eq!(card_pci(&tmp.0, "card1"), "card1");
        std::os::unix::fs::symlink("../../0000:0a:00.0", tmp.0.join("card1/device")).unwrap();
        assert_eq!(card_pci(&tmp.0, "card1"), "0000:0a:00.0");
        // the second of two GPUs keeps its number when the first goes
        let mut known = Vec::new();
        assert_eq!((gpu_index(&mut known, "0000:03:00.0"), gpu_index(&mut known, "0000:0a:00.0")), (0, 1));
        assert_eq!(gpu_index(&mut known, "0000:0a:00.0"), 1);
    }

    #[test]
    fn noisy_values_are_written_once_and_steady_ones_every_sample() {
        let mut h = Held::default();
        h.once(0, 10, 12.34);
        h.once(0, 10, f64::NAN);
        h.keep(1, 100, 0.5);
        let mut read = || {
            let mut s = Sample::new();
            s.reset(2, 0);
            h.write(&mut s);
            (s.get(0), s.get(1))
        };
        assert_eq!(read(), (123, 50));
        assert_eq!(read(), (crate::codec::MISSING, 50));
    }

    #[test]
    fn slow_rates_keep_a_rare_error() {
        let mut h = Held::default();
        h.keep(0, 100, slow_rate(1, 10.0));
        h.keep(1, 100, slow_rate(123_456, 10.0));
        h.keep(2, 100, slow_rate(0, 10.0));
        assert_eq!(h.kept, [(0, 10), (1, 1_200_000), (2, 0)]);
    }

    #[test]
    fn wifi_throttles_to_slow_tick_and_clears_when_gone() {
        let tmp = crate::store::TmpDir::new("wifi");
        let path = tmp.0.join("wireless");
        let hdr = "Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE\n face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22\n";
        std::fs::write(&path, format!("{hdr} wlan0: 0000   70.  -42.  -95.       0      0      0      0      0        0\n")).unwrap();
        let mut reg = Registry::new();
        let mut w = WifiState {
            file: open(&path).map(std::sync::Arc::new),
            nl: None,
            nl_tried: true,
            ids: None,
            rate_id: None,
            cca_id: None,
            prev_survey: None,
            channel: String::new(),
            channel_dirty: false,
            last: None,
        };
        let mut s = Sample::new();

        let step = |w: &mut WifiState, reg: &mut Registry, s: &mut Sample, slow: bool| {
            s.reset(reg.count(), sys::now());
            sample_wifi(w, &[], reg, s, slow);
            let get = |n: &str| reg.find(n).map(|id| s.get(id)).filter(|&v| v != crate::codec::MISSING);
            (get("wifi.rssi"), get("wifi.noise"))
        };

        // First slow_tick reads and caches
        assert_eq!(step(&mut w, &mut reg, &mut s, true), (Some(-42), Some(-95)));

        // Non-slow ticks reuse cached value without re-reading the file
        std::fs::write(&path, format!("{hdr} wlan0: 0000   50.  -61.  -92.       0      0      0      0      0        0\n")).unwrap();
        assert_eq!(step(&mut w, &mut reg, &mut s, false), (Some(-42), Some(-95)));

        // Next slow_tick picks up the new reading
        assert_eq!(step(&mut w, &mut reg, &mut s, true), (Some(-61), Some(-92)));

        // Disconnecting clears the cached reading on slow_tick (after holding until then)
        std::fs::write(&path, hdr).unwrap();
        assert_eq!(step(&mut w, &mut reg, &mut s, false), (Some(-61), Some(-92)));
        assert_eq!(step(&mut w, &mut reg, &mut s, true), (None, None));
        assert_eq!(step(&mut w, &mut reg, &mut s, false), (None, None));
    }

    #[test]
    fn amd_throttles_vram_gtt_and_prefers_apu_gpu_metrics() {
        let tmp = crate::store::TmpDir::new("amd");
        let root = &tmp.0;
        put(root, "busy", "12\n");
        put(root, "vram", &(512u64 << 20).to_string());
        put(root, "gtt", &(256u64 << 20).to_string());
        put(root, "temp", "41000\n");
        put(root, "power", "15000000\n");

        let mut reg = Registry::new();
        let make_ids = |reg: &mut Registry, apu: bool| -> [u32; 10] {
            let p = if apu { "a1" } else { "a0" };
            let mut ids = [0u32; 10];
            for (k, n) in ["u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"].iter().enumerate() {
                if n.is_empty() || (apu && k == 5) {
                    continue;
                }
                ids[k] = reg.add(&format!("{p}.{n}"), if k == 5 { 10 } else { 1 });
            }
            if apu {
                ids[5] = reg.add("p.apu", 10);
                ids[6] = reg.add("p.apu.cpu", 10);
                ids[7] = reg.add("p.apu.soc", 10);
                ids[8] = reg.add("p.apu.gfx", 10);
            }
            ids
        };

        // 1. Discrete GPU: vram/gtt held between medium_ticks; busy/temp/power live every tick
        let mut dgpu = AmdState {
            idx: 0,
            pci: String::new(),
            apu: false,
            busy: open(root.join("busy")),
            vram: open(root.join("vram")),
            vram_last: None,
            gtt: open(root.join("gtt")),
            gtt_last: None,
            power: open(root.join("power")),
            metrics: None,
            temp: open(root.join("temp")),
            vram_total: 8 << 30,
            gtt_total: 16 << 30,
            ids: make_ids(&mut reg, false),
        };
        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut dgpu, &mut s, true);
        assert_eq!(s.get(dgpu.ids[0]), 12);
        assert_eq!(s.get(dgpu.ids[1]), 512);
        assert_eq!(s.get(dgpu.ids[2]), 8192);
        assert_eq!(s.get(dgpu.ids[3]), 256);
        assert_eq!(s.get(dgpu.ids[4]), 16384);
        assert_eq!(s.get(dgpu.ids[5]), 150);
        assert_eq!(s.get(dgpu.ids[9]), 41);

        put(root, "busy", "34\n");
        put(root, "vram", &(1024u64 << 20).to_string());
        put(root, "gtt", &(512u64 << 20).to_string());
        put(root, "temp", "49000\n");
        put(root, "power", "22000000\n");
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut dgpu, &mut s, false);
        assert_eq!(s.get(dgpu.ids[0]), 34);
        assert_eq!(s.get(dgpu.ids[1]), 512);
        assert_eq!(s.get(dgpu.ids[3]), 256);
        assert_eq!(s.get(dgpu.ids[5]), 220);
        assert_eq!(s.get(dgpu.ids[9]), 49);

        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut dgpu, &mut s, true);
        assert_eq!(s.get(dgpu.ids[1]), 1024);
        assert_eq!(s.get(dgpu.ids[3]), 512);

        // a GPU that stops answering: not its size alone, from memory
        put(root, "vram", "");
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut dgpu, &mut s, true);
        assert_eq!((s.get(dgpu.ids[1]), s.get(dgpu.ids[2])), (crate::codec::MISSING, crate::codec::MISSING));
        assert_eq!(s.get(dgpu.ids[4]), 16384);

        // 2. APU with gpu_metrics v2.2: temp/busy/socket power come from gpu_metrics,
        // skipping redundant sysfs reads; falls back to sysfs when fields are 0xFFFF.
        let mut gm = [0u8; 80];
        gm[2] = 2;
        gm[3] = 2;
        gm[4..6].copy_from_slice(&5460u16.to_le_bytes()); // 54.6 C -> 55
        gm[28..30].copy_from_slice(&6740u16.to_le_bytes()); // 67.4 % -> 67
        gm[40..42].copy_from_slice(&18u16.to_le_bytes()); // 18 W
        gm[42..44].copy_from_slice(&6000u16.to_le_bytes());
        gm[44..46].copy_from_slice(&5000u16.to_le_bytes());
        gm[46..48].copy_from_slice(&3000u16.to_le_bytes());
        std::fs::write(root.join("gpu_metrics"), gm).unwrap();

        let mut apu = AmdState {
            idx: 1,
            pci: String::new(),
            apu: true,
            busy: open(root.join("busy")),
            vram: open(root.join("vram")),
            vram_last: None,
            gtt: open(root.join("gtt")),
            gtt_last: None,
            power: open(root.join("power")),
            metrics: open(root.join("gpu_metrics")),
            temp: open(root.join("temp")),
            vram_total: 512 << 20,
            gtt_total: 8 << 30,
            ids: make_ids(&mut reg, true),
        };
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut apu, &mut s, true);
        assert_eq!(s.get(apu.ids[0]), 67);
        assert_eq!(s.get(apu.ids[9]), 55);
        assert_eq!(s.get(apu.ids[5]), 180);
        assert_eq!(s.get(apu.ids[6]), 60);
        assert_eq!(s.get(apu.ids[7]), 20);
        assert_eq!(s.get(apu.ids[8]), 30);

        // Unsupported temp/busy/socket in gpu_metrics (0xFFFF) fall back to sysfs
        gm[4..6].copy_from_slice(&0xFFFFu16.to_le_bytes());
        gm[28..30].copy_from_slice(&0xFFFFu16.to_le_bytes());
        gm[40..42].copy_from_slice(&0u16.to_le_bytes());
        std::fs::write(root.join("gpu_metrics"), gm).unwrap();
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut apu, &mut s, false);
        assert_eq!(s.get(apu.ids[0]), 34);
        assert_eq!(s.get(apu.ids[9]), 49);
        assert_eq!(s.get(apu.ids[5]), 220);

        // v2.0 (content_revision == 0) has a different header layout -> (None, None)
        gm[3] = 0;
        assert_eq!(amd_metrics_v2_temp_busy(&gm), (None, None));
    }

    #[test]
    fn adreno_gpu_discovery_and_sampling() {
        let tmp = crate::store::TmpDir::new("adreno");
        let root = &tmp.0;
        std::fs::create_dir_all(root.join("drivers/adreno")).unwrap();
        std::fs::create_dir_all(root.join("drivers/other")).unwrap();
        put(root, "devfreq/3d00000.gpu/cur_freq", "680000000\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_active_time", "1000\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "9000\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_status", "suspended\n");
        std::os::unix::fs::symlink(root.join("drivers/adreno"), root.join("devfreq/3d00000.gpu/device/driver")).unwrap();
        put(root, "devfreq/1d84000.ufshc/cur_freq", "200000000\n");
        std::fs::create_dir_all(root.join("devfreq/1d84000.ufshc/device")).unwrap();
        std::os::unix::fs::symlink(root.join("drivers/other"), root.join("devfreq/1d84000.ufshc/device/driver")).unwrap();
        put(root, "t0", "29400\n");
        put(root, "t1", "33600\n");

        let found = discover_adreno_in(&root.join("devfreq"));
        assert_eq!(found.len(), 1);
        let temps = vec![open(root.join("t0")).unwrap(), open(root.join("t1")).unwrap()];
        let mut reg = Registry::new();
        let mut gpu = open_adreno_gpu(&found[0], 0, true, &mut reg).unwrap();
        let mut s = Sample::new();

        // First sample establishes PM baseline; suspended -> 0 MHz; max temp -> 34 C; memt = 16 GiB / 2 = 8192 MiB
        let host_mem = 16u64 << 30;
        let t_gpu = max_temp(&temps);
        s.reset(reg.count(), sys::now());
        sample_adreno_gpu(&mut gpu, t_gpu, None, None, host_mem, &mut s);
        assert_eq!(s.get(reg.find("q0.u").unwrap()), crate::codec::MISSING);
        assert_eq!(s.get(reg.find("q0.mem").unwrap()), crate::codec::MISSING);
        assert_eq!(s.get(reg.find("q0.memt").unwrap()), 8192);
        assert_eq!(s.get(reg.find("q0.sm").unwrap()), 0);
        assert_eq!(s.get(reg.find("q0.t").unwrap()), 34);

        // Active with 750 ms active / 250 ms suspended -> 75% busy fallback, 680 MHz
        put(root, "devfreq/3d00000.gpu/device/power/runtime_active_time", "1750\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "9250\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_status", "active\n");
        s.reset(reg.count(), sys::now());
        sample_adreno_gpu(&mut gpu, t_gpu, None, None, host_mem, &mut s);
        assert_eq!(s.get(reg.find("q0.u").unwrap()), 75);
        assert_eq!(s.get(reg.find("q0.sm").unwrap()), 680);
        assert_eq!(s.get(reg.find("q0.t").unwrap()), 34);

        // Real `msm` fdinfo overrides PM busy % and supplies unprivileged memory;
        // privileged global GEM resident bytes override fdinfo memory when present.
        let msm = MsmGpuSample { util_pct: Some(12.4), mem_bytes: Some(460 << 20), clients: 3 };
        s.reset(reg.count(), sys::now());
        sample_adreno_gpu(&mut gpu, t_gpu, Some(msm), None, host_mem, &mut s);
        assert_eq!(s.get(reg.find("q0.u").unwrap()), 12);
        assert_eq!(s.get(reg.find("q0.mem").unwrap()), 460);

        s.reset(reg.count(), sys::now());
        sample_adreno_gpu(&mut gpu, t_gpu, Some(msm), Some(593 << 20), host_mem, &mut s);
        assert_eq!(s.get(reg.find("q0.u").unwrap()), 12);
        assert_eq!(s.get(reg.find("q0.mem").unwrap()), 593);

        // Counter reset is safely ignored without underflow
        assert_eq!(adreno_busy_pct((2000, 5000), (100, 5000)), None);
        assert_eq!(adreno_busy_pct((2000, 5000), (2000, 5000)), None);
    }

    #[test]
    fn adreno_suspended_skips_fdinfo_on_fast_ticks_refreshes_on_medium_and_resumes_on_activity() {
        assert_eq!(PHASES[3], "gpu");
        let tmp = crate::store::TmpDir::new("adreno-idle-skip");
        let root = &tmp.0;
        std::fs::create_dir_all(root.join("drivers/adreno")).unwrap();
        put(root, "devfreq/3d00000.gpu/cur_freq", "680000000\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_active_time", "1000\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "9000\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_status", "suspended\n");
        std::os::unix::fs::symlink(root.join("drivers/adreno"), root.join("devfreq/3d00000.gpu/device/driver")).unwrap();

        let proc_root = root.join("proc");
        let p1 = proc_root.join("100");
        std::fs::create_dir_all(p1.join("fd")).unwrap();
        std::fs::create_dir_all(p1.join("fdinfo")).unwrap();
        std::os::unix::fs::symlink("/dev/dri/renderD128", p1.join("fd/3")).unwrap();
        put(&p1, "fdinfo/3", "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t200 MiB\ndrm-engine-gpu:\t1000000000 ns\n");

        let found = discover_adreno_in(&root.join("devfreq"));
        let mut reg = Registry::new();
        let mut gpu = open_adreno_gpu(&found[0], 0, false, &mut reg).unwrap();
        let mut scan = MsmGpuScan::new_at(proc_root.to_str().unwrap());
        let mut s = Sample::new();
        let host_mem = 16u64 << 30;
        let id_u = reg.find("q0.u").unwrap();
        let id_mem = reg.find("q0.mem").unwrap();
        let id_sm = reg.find("q0.sm").unwrap();

        // Sample 0 (t=10s, medium_tick): establishes PM + fdinfo baseline even if GPU starts suspended.
        let t0 = 10_000_000_000u64;
        s.reset(reg.count(), 0);
        sample_adreno_with_scan(
            &mut gpu,
            Some(&mut scan),
            AdrenoSampleCtx { temp: None, gem_res_bytes: None, host_mem_bytes: host_mem, now_ns: t0, medium_tick: true },
            &mut s,
        );
        assert_eq!(scan.discover_calls(), 1);
        assert_eq!(scan.fdinfo_reads(), 1);
        assert_eq!(s.get(id_u), crate::codec::MISSING);
        assert_eq!(s.get(id_mem), 200);
        assert_eq!(s.get(id_sm), 0);

        // Sample 1 (t=11s, fast tick): GPU still suspended with d_active_ms == 0.
        // Mutate fdinfo memory on disk to 300 MiB to verify fdinfo is not touched.
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "10000\n");
        put(&p1, "fdinfo/3", "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t300 MiB\ndrm-engine-gpu:\t1000000000 ns\n");
        s.reset(reg.count(), 0);
        sample_adreno_with_scan(
            &mut gpu,
            Some(&mut scan),
            AdrenoSampleCtx { temp: None, gem_res_bytes: None, host_mem_bytes: host_mem, now_ns: t0 + 1_000_000_000, medium_tick: false },
            &mut s,
        );
        assert_eq!(scan.fdinfo_reads(), 1, "fast tick while suspended with d_active_ms == 0 must skip fdinfo");
        assert_eq!(s.get(id_u), 0);
        assert_eq!(s.get(id_mem), 200, "cached q0.mem held on skipped fast tick");
        assert_eq!(s.get(id_sm), 0);

        // Sample 2 (t=15s, medium_tick, no gem_res_bytes): refreshes q0.mem from fdinfo without re-discovering.
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "14000\n");
        s.reset(reg.count(), 0);
        sample_adreno_with_scan(
            &mut gpu,
            Some(&mut scan),
            AdrenoSampleCtx { temp: None, gem_res_bytes: None, host_mem_bytes: host_mem, now_ns: t0 + 5_000_000_000, medium_tick: true },
            &mut s,
        );
        assert_eq!(scan.fdinfo_reads(), 2, "medium_tick without gem_res_bytes refreshes q0.mem");
        assert_eq!(scan.discover_calls(), 1, "suspended GPU skips discovery when targets exist");
        assert_eq!(s.get(id_u), 0);
        assert_eq!(s.get(id_mem), 300);

        // Sample 3 (t=20s, medium_tick, gem_res_bytes present): skips fdinfo completely.
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "19000\n");
        s.reset(reg.count(), 0);
        sample_adreno_with_scan(
            &mut gpu,
            Some(&mut scan),
            AdrenoSampleCtx { temp: None, gem_res_bytes: Some(450 << 20), host_mem_bytes: host_mem, now_ns: t0 + 10_000_000_000, medium_tick: true },
            &mut s,
        );
        assert_eq!(scan.fdinfo_reads(), 2, "medium_tick with authoritative gem_res_bytes skips fdinfo");
        assert_eq!(s.get(id_u), 0);
        assert_eq!(s.get(id_mem), 450);

        // Sample 4 (t=21s, fast tick): GPU wakes up (d_active_ms = 400 > 0) -> resumes immediately.
        put(root, "devfreq/3d00000.gpu/device/power/runtime_status", "active\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_active_time", "1400\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "19600\n");
        put(&p1, "fdinfo/3", "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t500 MiB\ndrm-engine-gpu:\t1400000000 ns\n");
        s.reset(reg.count(), 0);
        sample_adreno_with_scan(
            &mut gpu,
            Some(&mut scan),
            AdrenoSampleCtx { temp: None, gem_res_bytes: None, host_mem_bytes: host_mem, now_ns: t0 + 11_000_000_000, medium_tick: false },
            &mut s,
        );
        assert_eq!(scan.fdinfo_reads(), 3, "d_active_ms > 0 resumes fdinfo scanning immediately");
        assert_eq!(s.get(id_u), 40, "idle baseline advance preserves exact 40% busy on wake");
        assert_eq!(s.get(id_mem), 500);
        assert_eq!(s.get(id_sm), 680);

        // Sample 5 (t=22s, fast tick): GPU ran 250 ms then re-suspended before the tick (d_active_ms > 0).
        put(root, "devfreq/3d00000.gpu/device/power/runtime_status", "suspended\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_active_time", "1650\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "20350\n");
        put(&p1, "fdinfo/3", "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t510 MiB\ndrm-engine-gpu:\t1650000000 ns\n");
        s.reset(reg.count(), 0);
        sample_adreno_with_scan(
            &mut gpu,
            Some(&mut scan),
            AdrenoSampleCtx { temp: None, gem_res_bytes: None, host_mem_bytes: host_mem, now_ns: t0 + 12_000_000_000, medium_tick: false },
            &mut s,
        );
        assert_eq!(scan.fdinfo_reads(), 4, "suspended with d_active_ms > 0 must still scan fdinfo");
        assert_eq!(s.get(id_u), 25);
        assert_eq!(s.get(id_mem), 510);
        assert_eq!(s.get(id_sm), 0);
    }

    #[test]
    fn cpu_multi_thermals_pace_to_medium_tick_and_hold_between_ticks() {
        let tmp = crate::store::TmpDir::new("cpu-multi-pace");
        let root = &tmp.0;
        put(root, "z0", "45000\n");
        put(root, "z1", "52000\n");
        put(root, "z2", "48000\n");
        let files = vec![open(root.join("z0")).unwrap(), open(root.join("z1")).unwrap(), open(root.join("z2")).unwrap()];
        let mut reg = Registry::new();
        let id_cpu = reg.add("t.cpu", 1);
        let id_c0 = reg.add("t.c.0", 1);
        let id_c1 = reg.add("t.c.1", 1);
        let mut cpu_last = None;
        let mut qcom_cores = vec![(0, id_c0, vec![0, 1], None), (1, id_c1, vec![2], None)];
        let mut s = Sample::new();

        // Medium tick reads all zones and populates both t.cpu max and per-core maxima.
        s.reset(reg.count(), 0);
        sample_cpu_multi_temps(&files, Some(id_cpu), &mut cpu_last, &mut qcom_cores, true, &mut s);
        assert_eq!(s.get(id_cpu), 52);
        assert_eq!(qcom_cores[0].3, Some(52));
        assert_eq!(qcom_cores[1].3, Some(48));

        // Non-medium fast tick holds the cached maximum without re-reading the zone files.
        put(root, "z0", "67000\n");
        put(root, "z1", "61000\n");
        put(root, "z2", "59000\n");
        s.reset(reg.count(), 0);
        sample_cpu_multi_temps(&files, Some(id_cpu), &mut cpu_last, &mut qcom_cores, false, &mut s);
        assert_eq!(s.get(id_cpu), 52);
        assert_eq!(qcom_cores[0].3, Some(52));

        // Next medium tick picks up the new temperatures.
        s.reset(reg.count(), 0);
        sample_cpu_multi_temps(&files, Some(id_cpu), &mut cpu_last, &mut qcom_cores, true, &mut s);
        assert_eq!(s.get(id_cpu), 67);
        assert_eq!(qcom_cores[0].3, Some(67));
        assert_eq!(qcom_cores[1].3, Some(59));

        // Also works without per-core map (qcom_core_temps empty).
        let mut empty_cores = Vec::new();
        put(root, "z0", "71000\n");
        s.reset(reg.count(), 0);
        sample_cpu_multi_temps(&files, Some(id_cpu), &mut cpu_last, &mut empty_cores, false, &mut s);
        assert_eq!(s.get(id_cpu), 67);
        s.reset(reg.count(), 0);
        sample_cpu_multi_temps(&files, Some(id_cpu), &mut cpu_last, &mut empty_cores, true, &mut s);
        assert_eq!(s.get(id_cpu), 71);

        // Unreadable zones on medium tick clear cached value instead of publishing stale data.
        put(root, "z0", "");
        put(root, "z1", "");
        put(root, "z2", "");
        s.reset(reg.count(), 0);
        sample_cpu_multi_temps(&files, Some(id_cpu), &mut cpu_last, &mut qcom_cores, true, &mut s);
        assert_eq!(s.get(id_cpu), crate::codec::MISSING);
        assert_eq!(qcom_cores[0].3, None);
    }

    #[test]
    fn qcom_core_map_matches_cluster_and_core_topology() {
        let tmp = crate::store::TmpDir::new("qcom-topo");
        let root = &tmp.0;
        for (cpu, cluster, core) in [(0, 0, 0), (1, 0, 1), (6, 1, 0)] {
            put(root, &format!("cpu{cpu}/topology/cluster_id"), &format!("{cluster}\n"));
            put(root, &format!("cpu{cpu}/topology/core_id"), &format!("{core}\n"));
        }
        let multi = vec![
            ("cpu_0_0_0_thermal".into(), "/hw/0".into()),
            ("cpu_0_0_1_thermal".into(), "/hw/1".into()),
            ("cpu_1_0_0_thermal".into(), "/hw/6".into()),
            ("cpuss0_thermal".into(), "/hw/ss".into()),
        ];
        let map = build_qcom_core_map(root, &multi);
        assert_eq!(map, vec![(0, vec!["/hw/0".into(), "/hw/1".into()]), (6, vec!["/hw/6".into()])]);
    }

    #[test]
    fn detect_core_tiers_handles_homogeneous_two_tier_three_tier_and_non_contiguous() {
        // 1. Homogeneous: returns empty.
        let tmp = crate::store::TmpDir::new("tiers-hom");
        for c in 0..4 {
            put(&tmp.0, &format!("cpu{c}/cpu_capacity"), "1024\n");
        }
        assert!(detect_core_tiers_in(&tmp.0).is_empty());

        // 2. Two-tier Snapdragon-style (6 E @ 553, 12 P @ 1024): contiguous cores.e=6.
        let tmp2 = crate::store::TmpDir::new("tiers-2");
        for c in 0..6 {
            put(&tmp2.0, &format!("cpu{c}/cpu_capacity"), "553\n");
        }
        for c in 6..18 {
            put(&tmp2.0, &format!("cpu{c}/cpu_capacity"), "1024\n");
        }
        let t2 = detect_core_tiers_in(&tmp2.0);
        assert_eq!(t2, [vec![b'E'; 6], vec![b'P'; 12]].concat());
        let mut info2 = String::new();
        write_core_tiers_info(&t2, &mut info2);
        assert_eq!(info2, "cores.e=6\ncores.types=EEEEEEPPPPPPPPPPPP\n");

        // 3. Three-tier (4 E, 4 P, 2 S) via cpu_capacity: emits cores.types.
        let tmp3 = crate::store::TmpDir::new("tiers-3");
        for (c, cap) in [(0, 400), (1, 400), (2, 400), (3, 400), (4, 800), (5, 800), (6, 800), (7, 800), (8, 1024), (9, 1024)] {
            put(&tmp3.0, &format!("cpu{c}/cpu_capacity"), &format!("{cap}\n"));
        }
        let t3 = detect_core_tiers_in(&tmp3.0);
        assert_eq!(t3, b"EEEEPPPPSS");
        let mut info3 = String::new();
        write_core_tiers_info(&t3, &mut info3);
        assert_eq!(info3, "cores.types=EEEEPPPPSS\n");

        // 4. Non-contiguous hybrid (Intel P-first via cpufreq fallback): emits cores.types.
        let tmp4 = crate::store::TmpDir::new("tiers-intel");
        for c in 0..4 {
            put(&tmp4.0, &format!("cpu{c}/cpufreq/cpuinfo_max_freq"), "5400000\n");
        }
        for c in 4..8 {
            put(&tmp4.0, &format!("cpu{c}/cpufreq/cpuinfo_max_freq"), "4200000\n");
        }
        let t4 = detect_core_tiers_in(&tmp4.0);
        assert_eq!(t4, b"PPPPEEEE");
        let mut info4 = String::new();
        write_core_tiers_info(&t4, &mut info4);
        assert_eq!(info4, "cores.types=PPPPEEEE\n");

        // 5. Hexagon CDSP remoteproc discovery.
        let rtmp = crate::store::TmpDir::new("qcom-rproc");
        put(&rtmp.0, "remoteproc1/name", "adsp\n");
        put(&rtmp.0, "remoteproc1/state", "running\n");
        put(&rtmp.0, "remoteproc2/name", "cdsp\n");
        put(&rtmp.0, "remoteproc2/state", "running\n");
        assert_eq!(discover_qcom_cdsp_state(&rtmp.0), Some(rtmp.0.join("remoteproc2/state")));
    }

    #[test]
    fn thermal_level_ratio_tiers() {
        assert_eq!(thermal_level_from_ratio(0.0), 0);
        assert_eq!(thermal_level_from_ratio(0.1), 1);
        assert_eq!(thermal_level_from_ratio(0.3), 2);
        assert_eq!(thermal_level_from_ratio(0.6), 3);
        assert_eq!(thermal_level_from_ratio(0.9), 4);
    }

    #[test]
    fn discover_media_codec_skips_broken_symlink() {
        let vtmp = crate::store::TmpDir::new("iris-v4l");
        let dev = vtmp.0.join("aa00000.video-codec");
        put(&dev, "power/runtime_active_time", "1000\n");
        put(&dev, "power/runtime_suspended_time", "9000\n");
        // Earlier video node with dangling `device` symlink must not abort discovery.
        put(&vtmp.0, "v4l/video15/name", "qcom-iris-encoder\n");
        std::os::unix::fs::symlink(vtmp.0.join("missing-device"), vtmp.0.join("v4l/video15/device")).unwrap();
        put(&vtmp.0, "v4l/video16/name", "qcom-iris-decoder\n");
        std::os::unix::fs::symlink(&dev, vtmp.0.join("v4l/video16/device")).unwrap();
        assert!(discover_media_codec_in(&vtmp.0.join("v4l")).is_some());
    }

    #[test]
    fn discover_cooling_devices_maps_labels() {
        let ctmp = crate::store::TmpDir::new("cooling");
        put(&ctmp.0, "cooling_device0/type", "cpufreq-cpu0\n");
        put(&ctmp.0, "cooling_device0/cur_state", "2\n");
        put(&ctmp.0, "cooling_device0/max_state", "18\n");
        put(&ctmp.0, "cooling_device1/type", "devfreq-3d00000.gpu\n");
        put(&ctmp.0, "cooling_device1/cur_state", "0\n");
        put(&ctmp.0, "cooling_device1/max_state", "10\n");
        put(&ctmp.0, "cooling_device2/type", "ath12k_thermal\n");
        put(&ctmp.0, "cooling_device2/cur_state", "0\n");
        put(&ctmp.0, "cooling_device2/max_state", "100\n");
        let cool = discover_cooling_devices_in(&ctmp.0);
        assert_eq!(cool.len(), 3);
        assert_eq!(cool[0].label, "CPU cluster 0 throttle");
        assert_eq!(cool[1].label, "GPU throttle");
        assert_eq!(cool[2].label, "Wi-Fi throttle");
    }

    #[test]
    fn linux_extra_sensors_devfreq_backlight_pd_and_hid() {
        let stmp = crate::store::TmpDir::new("extra-sensors");
        put(&stmp.0, "devfreq/ddr/cur_freq", "2736000000\n");
        put(&stmp.0, "devfreq/ddr/max_freq", "4761000000\n");
        put(&stmp.0, "devfreq/ddr-qos/cur_freq", "25\n");
        put(&stmp.0, "devfreq/ddr-qos/max_freq", "100\n");
        put(&stmp.0, "devfreq/llcc/cur_freq", "725000000\n");
        put(&stmp.0, "devfreq/llcc/max_freq", "1211000000\n");
        put(&stmp.0, "backlight/dp_aux_backlight/brightness", "1024\n");
        put(&stmp.0, "backlight/dp_aux_backlight/max_brightness", "2048\n");
        put(&stmp.0, "cpu/cpufreq/policy0/scaling_governor", "schedutil\n");
        put(&stmp.0, "acpi_profile", "balanced\n");
        put(&stmp.0, "ps/bat0/type", "Battery\n");
        put(&stmp.0, "ps/bat0/charge_control_end_threshold", "80\n");
        put(&stmp.0, "ps/hidpp_battery_0/type", "Battery\n");
        put(&stmp.0, "ps/hidpp_battery_0/scope", "Device\n");
        put(&stmp.0, "ps/hidpp_battery_0/model_name", "MX Master 3S\n");
        put(&stmp.0, "ps/hidpp_battery_0/capacity", "74\n");
        put(&stmp.0, "ps/hidpp_battery_0/charge_control_end_threshold", "60\n");
        put(&stmp.0, "ps/hidpp_battery_1/type", "Battery\n");
        put(&stmp.0, "ps/hidpp_battery_1/scope", "Device\n");
        put(&stmp.0, "ps/hidpp_battery_1/capacity_level", "High\n");
        put(&stmp.0, "ps/hidpp_battery_2/type", "Battery\n");
        put(&stmp.0, "ps/hidpp_battery_2/scope", "Device\n");
        put(&stmp.0, "ps/hidpp_battery_2/model_name", "MX Master 3S\n");
        put(&stmp.0, "ps/hidpp_battery_2/capacity", "50\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/type", "USB\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/online", "1\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/voltage_now", "20000000\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/current_now", "2000000\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/voltage_max", "20000000\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/current_max", "3250000\n");
        let mut out = String::from("t=1\n\n");
        write_linux_extra_sensors(
            &stmp.0.join("devfreq"),
            &stmp.0.join("ps"),
            &stmp.0.join("backlight"),
            &stmp.0.join("cpu"),
            &stmp.0.join("acpi_profile"),
            &mut out,
        );
        assert!(out.contains("memory\tDDR Clock\tMHz\t2736"), "{out}");
        assert!(out.contains("memory\tDDR Demand\t%\t25"), "{out}");
        assert!(out.contains("soc\tSystem Cache (LLCC)\tMHz\t725"), "{out}");
        assert!(out.contains("power\tDisplay brightness\t%\t50"), "{out}");
        assert!(out.contains("power\tPower profile\t\tbalanced"), "{out}");
        assert!(out.contains("power\tCPU governor\t\tschedutil"), "{out}");
        assert!(out.contains("battery\tCharge limit\t%\t80"), "{out}");
        assert!(!out.contains("battery\tCharge limit\t%\t60"), "{out}");
        assert!(out.contains("battery\tMX Master 3S\t%\t74"), "{out}");
        assert!(out.contains("battery\tMX Master 3S 2\t%\t50"), "{out}");
        assert!(out.contains("battery\tHID device 1\t\tHigh"), "{out}");
        assert!(out.contains("power\tUSB-C PD\tW\t40"), "{out}");
    }

    #[test]
    fn battery_discovery_cached_for_first_sample_rescan_and_sensor_list() {
        let root = crate::store::TmpDir::new("linux-batt-cache");
        let put_f = |p: &str, body: &str| {
            let path = root.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        put_f("BAT0/type", "Battery\n");
        put_f("BAT0/scope", "System\n");
        put_f("BAT0/status", "Discharging\n");
        put_f("BAT0/capacity", "50\n");
        put_f("BAT0/power_now", "10000000\n");
        put_f("BAT0/energy_now", "25000000\n");
        put_f("BAT0/energy_full", "50000000\n");
        put_f("BAT0/energy_full_design", "50000000\n");

        let mut reg = Registry::new();
        let mut l = Linux::new(&mut reg).unwrap();
        let (bf, initial) = sensors::BatteryFile::find_at(root.0.to_str().unwrap()).unwrap();
        assert_eq!(initial.pct, Some(50.0));
        l.batt_file = Some(std::sync::Arc::new(bf));
        l.batt_last = Some(initial);
        l.batt_seeded = true;
        l.batt_lost = false;
        if l.batt_id.is_none() {
            l.batt_id = Some(reg.add("batt.w", 10));
            l.batt_ids = Some([reg.add("batt", 1), reg.add("ac", 1), reg.add("batt.min", 1)]);
        }
        let [pct_id, ac_id, _] = l.batt_ids.unwrap();

        // Change capacity on disk before the first sample(): it must reuse the
        // discovery reading instead of performing a duplicate sysfs read.
        put_f("BAT0/capacity", "77\n");
        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        l.sample_battery_and_wifi(&mut reg, &mut s, sys::mono_ns(), true, true, Vec::new(), Vec::new());
        assert_eq!(s.get(pct_id), 50);
        assert_eq!(s.get(ac_id), 0);
        assert!(!l.batt_seeded);
        assert!(l.slow_poller.is_none(), "idle sample 1 without sensor demand must not spawn slow poller");

        // 60 s rescan must not re-read the battery while `batt_last` is live.
        l.scan_sensors(&mut reg, false);
        assert_eq!(l.batt_last.as_ref().and_then(|b| b.pct), Some(50.0));

        // Next 10 s slow_tick refreshes asynchronously via SlowPoller.
        s.reset(reg.count(), sys::now());
        l.sample_battery_and_wifi(&mut reg, &mut s, sys::mono_ns(), true, false, Vec::new(), Vec::new());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && l.batt_last.as_ref().and_then(|b| b.pct) != Some(77.0) {
            l.drain_slow(&mut reg);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(l.batt_last.as_ref().and_then(|b| b.pct), Some(77.0));

        // `sensor_list()` reuses `batt_last` instead of hitting sysfs again.
        put_f("BAT0/capacity", "88\n");
        let mut out = String::new();
        l.sensor_list(&reg, &s, &mut out);
        assert!(out.contains("battery\tCharge\t%\t77"), "{out}");
    }

    #[test]
    fn hwmon_refresh_fast_skips_slow_drives_and_accepts_async_values() {
        let tmp = crate::store::TmpDir::new("hwmon-fast-slow");
        put(&tmp.0, "hwmon0/name", "k10temp\n");
        put(&tmp.0, "hwmon0/temp1_input", "55000\n");
        put(&tmp.0, "hwmon1/name", "nvme\n");
        put(&tmp.0, "hwmon1/temp1_input", "39850\n");
        put(&tmp.0, "hwmon1/temp2_input", "41250\n");

        let mut hw = Hwmon::default();
        hw.root = tmp.0.to_string_lossy().into_owned();
        hw.scan();
        hw.scan_ns = 1_000_000_000;
        assert!(hw.has_slow());
        let slow = hw.slow_items();
        assert_eq!(slow.len(), 2);

        // refresh_fast reads k10temp but leaves slow NVMe items untouched (None).
        hw.refresh_fast(2_000_000_000);
        assert_eq!(hw.value_at(0), Some(55.0));
        assert_eq!(hw.value_at(slow[0].0), None);
        assert_eq!(hw.value_at(slow[1].0), None);

        // Background poller populates slow NVMe items via set_value; subsequent
        // refresh_fast updates fast items without overwriting or re-reading slow items.
        hw.set_value(slow[0].0, Some(39.85));
        hw.set_value(slow[1].0, Some(41.25));
        put(&tmp.0, "hwmon0/temp1_input", "60000\n");
        put(&tmp.0, "hwmon1/temp1_input", "99000\n");
        hw.refresh_fast(5_000_000_000);
        assert_eq!(hw.value_at(0), Some(60.0));
        assert_eq!(hw.value_at(slow[0].0), Some(39.85));
        assert_eq!(hw.value_at(slow[1].0), Some(41.25));
    }

    #[test]
    fn idle_host_does_not_spawn_slow_poller_or_poll_ps_without_sensor_demand() {
        let mut reg = Registry::new();
        let mut l = Linux::new(&mut reg).unwrap();
        // Simulate an idle headless host (no battery, no Wi-Fi, no slow temps, no SENSORS demand).
        l.batt_file = None;
        l.batt_id = None;
        l.nets.retain(|n| n.kind != "wifi");
        l.wifi.last = None;
        l.sensors_demanded_ns = 0;
        l.ps_sensors_ready = false;

        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        l.sample_battery_and_wifi(&mut reg, &mut s, sys::mono_ns(), true, false, Vec::new(), Vec::new());
        assert!(l.slow_poller.is_none(), "idle headless host with no SENSORS demand must not spawn bedside-slow");
        assert!(!l.ps_sensors_ready, "ps_sensors_ready must remain false until actually populated");
    }

    #[test]
    fn sample1_primes_slow_drive_temps_synchronously_without_spawning_poller() {
        let tmp = crate::store::TmpDir::new("sample1-nvme");
        let p = tmp.0.join("temp1_input");
        std::fs::write(&p, "42400\n").unwrap();
        let mut reg = Registry::new();
        let mut l = Linux::new(&mut reg).unwrap();
        l.batt_file = None;
        l.batt_id = None;
        l.nets.retain(|n| n.kind != "wifi");
        l.wifi.last = None;
        let id = reg.add("t.nvme_test", 1);
        let path_s = p.to_string_lossy().into_owned();
        let file = std::sync::Arc::new(File::open(&p).unwrap());
        l.temps.push(TempState {
            name: "nvme_test".into(),
            path: path_s.clone(),
            file: std::sync::Arc::clone(&file),
            id,
            last: None,
            fresh: false,
            spins: false,
            read_ns: 0,
            io: None,
        });

        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        let due = vec![slow_poller::SlowTempReq { path: path_s, file }];
        l.sample_battery_and_wifi(&mut reg, &mut s, sys::mono_ns(), true, true, due, Vec::new());
        assert_eq!(s.get(id), 42, "Sample 1 must include NVMe drive temperature immediately");
        assert!(l.slow_poller.is_none(), "Sample 1 synchronous priming must not spawn bedside-slow");
    }

    #[test]
    fn battery_seeded_flag_avoids_duplicate_read_on_first_slow_tick() {
        let mut reg = Registry::new();
        let mut l = Linux::new(&mut reg).unwrap();
        if l.batt_file.is_some() {
            assert!(l.batt_last.is_some(), "scan_sensors must retain BatteryFile::find()'s initial reading");
            assert!(l.batt_seeded, "initial battery reading must set batt_seeded");
        }
        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        l.sample(&mut reg, &mut s);
        assert!(!l.batt_seeded);
        if l.batt_file.is_some() {
            assert!(l.batt_last.is_some());
            assert_ne!(s.get(l.batt_ids.unwrap()[0]), crate::codec::MISSING);
        }
        drop(l);
    }

    /// Live check on a real host: `cargo test sample_live -- --ignored --nocapture`.
    /// Prints every series after a second sample, the info keys, and the
    /// mean per-sample cost (wall and thread CPU) over 20 more samples.
    #[test]
    #[ignore]
    fn sample_live() {
        let mut reg = Registry::new();
        let mut l = Linux::new(&mut reg).unwrap();
        let mut s = Sample::new();
        for _ in 0..2 {
            s.reset(reg.count(), sys::now());
            l.sample(&mut reg, &mut s);
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
        for id in 0..reg.count() as u32 {
            let se = reg.get(id);
            let v = s.get(id);
            if v == crate::codec::MISSING {
                println!("{:<16} -", se.name);
            } else {
                println!("{:<16} {}", se.name, v as f64 / se.scale as f64);
            }
        }
        let mut info = String::new();
        l.info(&mut info);
        print!("{info}");
        l.set_profile(true);
        let n = 20;
        let (mut wall, mut cpu) = (0u64, 0u64);
        for _ in 0..n {
            std::thread::sleep(std::time::Duration::from_millis(500));
            s.reset(reg.count(), sys::now());
            let (w0, c0) = (sys::mono_ns(), sys::thread_cpu_ns());
            l.sample(&mut reg, &mut s);
            wall += sys::mono_ns() - w0;
            cpu += sys::thread_cpu_ns() - c0;
        }
        println!("per sample: {} us wall, {} us cpu ({} series)", wall / n / 1000, cpu / n / 1000, reg.count());
        for (name, ns) in l.profile() {
            println!("  {name:<9} {} us", ns / n / 1000);
        }
    }
}
