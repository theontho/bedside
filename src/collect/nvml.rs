//! NVIDIA Management Library through `dlopen("libnvidia-ml.so.1")` on Linux
//! and `LoadLibraryExW` / `LoadLibraryW` of `nvml.dll` on Windows. No process
//! is ever spawned. Every symbol is optional except init/count/handle.
#![cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
use std::ffi::{CStr, c_char, c_int, c_uint, c_ulonglong, c_void};

type Ret = c_int;
type Dev = *mut c_void;

const NVML_SUCCESS: Ret = 0;
const NVML_ERROR_NOT_FOUND: Ret = 6;
const NVML_ERROR_INSUFFICIENT_SIZE: Ret = 7;

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Utilization {
    pub gpu: c_uint,
    pub memory: c_uint,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Memory {
    pub total: c_ulonglong,
    pub free: c_ulonglong,
    pub used: c_ulonglong,
}
/// nvmlProcessInfo_t (v2/v3 layout).
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct ProcessInfo {
    pub pid: c_uint,
    pub used_gpu_memory: c_ulonglong,
    pub gpu_instance_id: c_uint,
    pub compute_instance_id: c_uint,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct ProcessUtil {
    pub pid: c_uint,
    pub timestamp: c_ulonglong,
    pub sm_util: c_uint,
    pub mem_util: c_uint,
    pub enc_util: c_uint,
    pub dec_util: c_uint,
}

/// nvmlPciInfo_t (v3)
#[repr(C)]
struct PciInfo {
    bus_id_legacy: [c_char; 16],
    domain: c_uint,
    bus: c_uint,
    device: c_uint,
    pci_device_id: c_uint,
    pci_sub_system_id: c_uint,
    bus_id: [c_char; 32],
}

type FnU = unsafe extern "C" fn(Dev, *mut c_uint) -> Ret;
type FnProcs = unsafe extern "C" fn(Dev, *mut c_uint, *mut ProcessInfo) -> Ret;

struct F {
    count: unsafe extern "C" fn(*mut c_uint) -> Ret,
    handle: unsafe extern "C" fn(c_uint, *mut Dev) -> Ret,
    name: Option<unsafe extern "C" fn(Dev, *mut c_char, c_uint) -> Ret>,
    util: Option<unsafe extern "C" fn(Dev, *mut Utilization) -> Ret>,
    mem: Option<unsafe extern "C" fn(Dev, *mut Memory) -> Ret>,
    power: Option<FnU>,
    limit: Option<FnU>,
    temp: Option<unsafe extern "C" fn(Dev, c_int, *mut c_uint) -> Ret>,
    clock: Option<unsafe extern "C" fn(Dev, c_int, *mut c_uint) -> Ret>,
    reasons: Option<unsafe extern "C" fn(Dev, *mut c_ulonglong) -> Ret>,
    fan: Option<FnU>,
    pstate: Option<unsafe extern "C" fn(Dev, *mut c_int) -> Ret>,
    /// nvmlDeviceGetEncoderUtilization / DecoderUtilization (util, sampling period µs)
    enc: Option<unsafe extern "C" fn(Dev, *mut c_uint, *mut c_uint) -> Ret>,
    dec: Option<unsafe extern "C" fn(Dev, *mut c_uint, *mut c_uint) -> Ret>,
    compute: Option<FnProcs>,
    graphics: Option<FnProcs>,
    putil: Option<unsafe extern "C" fn(Dev, *mut ProcessUtil, *mut c_uint, c_ulonglong) -> Ret>,
    pci: Option<unsafe extern "C" fn(Dev, *mut PciInfo) -> Ret>,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    pub util: Option<u32>,
    pub mem_util: Option<u32>,
    pub mem_used: Option<u64>,
    pub mem_total: Option<u64>,
    pub power_w: Option<f64>,
    pub limit_w: Option<f64>,
    pub temp: Option<u32>,
    pub sm_mhz: Option<u32>,
    pub mem_mhz: Option<u32>,
    pub reasons: Option<u64>,
    pub fan: Option<u32>,
    pub pstate: Option<i32>,
    pub enc: Option<u32>,
    pub dec: Option<u32>,
    /// the GPU is runtime-suspended (powered down by the kernel, as an
    /// Optimus laptop's dGPU when unused): nothing was asked of NVML, which
    /// would wake it; busy and power are reported as 0
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub suspended: bool,
}

impl Stats {
    /// Nothing answered, of a GPU that is not powered down: its handle is
    /// dead (the driver was reloaded, the card fell off the bus).
    pub fn dead(&self) -> bool {
        !self.suspended && self.util.is_none() && self.power_w.is_none() && self.temp.is_none() && self.sm_mhz.is_none() && self.reasons.is_none()
    }
}

pub const MAX_DEVS: usize = 32;

/// When to load NVML again: its handles do not survive a driver reload, and
/// the driver can come up after the daemon. Each try that does not help
/// doubles the wait before the next, as loading takes a while on the
/// sampling thread.
pub struct Reload {
    dead_since: Option<u64>,
    next_ns: u64,
    wait_ns: u64,
}

const RELOAD_DEAD_NS: u64 = 30_000_000_000;
const RELOAD_MAX_NS: u64 = 3_600_000_000_000;

impl Default for Reload {
    fn default() -> Self {
        Reload { dead_since: None, next_ns: 0, wait_ns: RELOAD_DEAD_NS }
    }
}

impl Reload {
    /// Whether a load may be tried now; plans the next one.
    pub fn due(&mut self, now_ns: u64) -> bool {
        if now_ns < self.next_ns {
            return false;
        }
        self.dead_since = None;
        self.next_ns = now_ns.saturating_add(self.wait_ns);
        self.wait_ns = (self.wait_ns * 2).min(RELOAD_MAX_NS);
        true
    }

    /// Note a sample in which every GPU answered, or one was dead. True when
    /// one has been for 30 s and it is time to load NVML again.
    pub fn sampled(&mut self, now_ns: u64, dead: bool) -> bool {
        if !dead {
            *self = Reload { next_ns: self.next_ns, ..Reload::default() };
            return false;
        }
        now_ns.saturating_sub(*self.dead_since.get_or_insert(now_ns)) >= RELOAD_DEAD_NS && self.due(now_ns)
    }

    /// Note a sample: `dead` when a loaded GPU handle stopped answering,
    /// `missing` when a previously seen GPU is not currently loaded.
    /// True when it is time to enumerate GPUs again.
    pub fn check(&mut self, now_ns: u64, dead: bool, missing: bool) -> bool {
        if dead {
            return self.sampled(now_ns, true);
        }
        if missing {
            return self.due(now_ns);
        }
        self.sampled(now_ns, false)
    }
}

/// How one GPU's reads go: NVML answers in microseconds, but a failing card
/// or a driver in trouble can take seconds, on the sampling thread. After two
/// slow reads in a row the GPU is left alone for a hundred times as long as
/// the last one took, so it costs at most one tick in a hundred.
#[derive(Default)]
struct Pace {
    slow: u32,
    until_ns: u64,
    /// the last read had no answer
    dead: bool,
}

const SLOW_READ_NS: u64 = 250_000_000;

impl Pace {
    fn resting(&self, now_ns: u64) -> bool {
        now_ns < self.until_ns
    }

    /// Note a read that took `took_ns` and ended at `now_ns`. True when the
    /// GPU is left alone for the first time.
    fn read(&mut self, now_ns: u64, took_ns: u64, dead: bool) -> bool {
        self.dead = dead;
        if took_ns < SLOW_READ_NS {
            self.slow = 0;
            return false;
        }
        self.slow = self.slow.saturating_add(1);
        if self.slow >= 2 {
            self.until_ns = now_ns.saturating_add(took_ns.saturating_mul(100));
        }
        self.slow == 2
    }
}

/// The `gN` numbers of the GPUs `found` now, as (NVML index, PCI address).
/// One seen before in this run (`known`, then extended) keeps its number
/// wherever it is listed now; a new one takes its NVML index, or the first
/// number nobody has had.
pub fn assign_slots(known: &mut Vec<(String, usize)>, found: &[(usize, String)]) -> Vec<usize> {
    let mut out = Vec::with_capacity(found.len());
    for (index, id) in found {
        let id = if id.is_empty() { format!("#{index}") } else { id.clone() };
        let slot = known.iter().find(|k| k.0 == id).map(|k| k.1).unwrap_or_else(|| {
            let free = |n: &usize| !known.iter().any(|k| k.1 == *n);
            let slot = Some(*index).filter(free).or_else(|| (0..).find(free)).unwrap_or(*index);
            known.push((id, slot));
            slot
        });
        out.push(slot);
    }
    out
}

/// A GPU's `power/runtime_status` in sysfs, kept open.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct PowerState {
    path: String,
    file: std::fs::File,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum Power {
    On,
    Suspended,
    /// the file no longer reads: a question could wake the GPU
    Unknown,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl PowerState {
    fn open(path: String) -> Option<PowerState> {
        let file = std::fs::File::open(&path).ok()?;
        Some(PowerState { path, file })
    }

    fn read(&self) -> Power {
        let mut buf = [0u8; 32];
        // sysfs attributes are read again from the start with pread; a node
        // that was re-created needs a new open
        let n = crate::sys::FileExt::read_at(&self.file, &mut buf, 0).or_else(|_| {
            let f = std::fs::File::open(&self.path)?;
            crate::sys::FileExt::read_at(&f, &mut buf, 0)
        });
        match n {
            Ok(n) if is_suspended(&buf[..n]) => Power::Suspended,
            Ok(_) => Power::On,
            Err(_) => Power::Unknown,
        }
    }
}

pub struct Nvml {
    /// the library, closed with the handles (null until it found a GPU)
    lib: *mut c_void,
    shutdown: Option<unsafe extern "C" fn() -> Ret>,
    f: F,
    devs: Vec<Dev>,
    names: Vec<String>,
    /// NVML's index and the PCI address ("0000:07:00.0") of each GPU
    found: Vec<(usize, String)>,
    /// the N of each GPU's `gN` series
    slots: Vec<usize>,
    pace: Vec<Pace>,
    /// GPUs past MAX_DEVS were left out
    pub over: bool,
    /// PCI (bus, device) from nvmlDeviceGetPciInfo_v3, when available.
    pci: Vec<Option<(u32, u32)>>,
    /// None: no runtime power management there, or not found
    #[cfg(target_os = "linux")]
    rpm: Vec<Option<PowerState>>,
}

impl Drop for Nvml {
    fn drop(&mut self) {
        if self.lib.is_null() {
            return;
        }
        // SAFETY: lib is the live module handle load_from was given, and the
        // function pointers into it go away with self.
        unsafe {
            if let Some(f) = self.shutdown {
                f();
            }
            close_lib(self.lib);
        }
    }
}

/// # Safety
/// `lib` is a live module handle that nothing uses any more.
#[allow(unused_variables)]
unsafe fn close_lib(lib: *mut c_void) {
    #[cfg(unix)]
    // SAFETY: as above.
    unsafe {
        libc::dlclose(lib);
    }
    #[cfg(windows)]
    // SAFETY: as above.
    unsafe {
        crate::win::ffi::FreeLibrary(lib);
    }
}

use crate::sys::dlsym as sym;

impl Nvml {
    /// Whether NVIDIA's kernel driver is loaded.
    #[cfg(target_os = "linux")]
    pub fn driver_loaded() -> bool {
        std::path::Path::new("/proc/driver/nvidia/version").exists()
    }

    #[cfg(target_os = "linux")]
    pub fn load() -> Option<Nvml> {
        // SAFETY: every symbol is cast to the signature documented in nvml.h;
        // a library that found a GPU is closed only when its Nvml is dropped,
        // so the pointers stay valid. A library that finds no GPU is shut
        // down and unloaded: on a host with NVIDIA's userspace but no NVIDIA GPU,
        // nvmlInit's ~18 MiB would otherwise stay resident in the daemon.
        unsafe {
            // no NVIDIA kernel driver: nvmlInit would fail, and it loads
            // libcuda first, which stays mapped after dlclose
            if !Self::driver_loaded() {
                return None;
            }
            let lib = libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_LAZY);
            if lib.is_null() {
                return None;
            }
            let nv = Self::load_from(lib);
            if nv.is_none() {
                if let Some(shutdown) = sym::<unsafe extern "C" fn() -> Ret>(lib, c"nvmlShutdown") {
                    // harmless when nvmlInit failed or never ran (NOT_INITIALIZED)
                    shutdown();
                }
                libc::dlclose(lib);
            }
            nv
        }
    }

    #[cfg(windows)]
    pub fn load() -> Option<Nvml> {
        // SAFETY: every symbol is cast to the signature documented in nvml.h;
        // a library that found a GPU is kept loaded until its Nvml is dropped,
        // so the function pointers stay valid. If init fails or no GPU is found, shut down and free it.
        unsafe {
            let lib = load_nvml_dll()?;
            let nv = Self::load_from(lib);
            if nv.is_none() {
                if let Some(shutdown) = sym::<unsafe extern "C" fn() -> Ret>(lib, c"nvmlShutdown") {
                    shutdown();
                }
                crate::win::ffi::FreeLibrary(lib);
            }
            nv
        }
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    pub fn load() -> Option<Nvml> {
        None
    }

    /// # Safety
    /// `lib` is a live module handle of libnvidia-ml / nvml.dll.
    unsafe fn load_from(lib: *mut c_void) -> Option<Nvml> {
        unsafe {
            let init: unsafe extern "C" fn() -> Ret = sym(lib, c"nvmlInit_v2")?;
            let f = F {
                count: sym(lib, c"nvmlDeviceGetCount_v2")?,
                handle: sym(lib, c"nvmlDeviceGetHandleByIndex_v2")?,
                name: sym(lib, c"nvmlDeviceGetName"),
                util: sym(lib, c"nvmlDeviceGetUtilizationRates"),
                mem: sym(lib, c"nvmlDeviceGetMemoryInfo"),
                power: sym(lib, c"nvmlDeviceGetPowerUsage"),
                limit: sym(lib, c"nvmlDeviceGetEnforcedPowerLimit"),
                temp: sym(lib, c"nvmlDeviceGetTemperature"),
                clock: sym(lib, c"nvmlDeviceGetClockInfo"),
                reasons: sym(lib, c"nvmlDeviceGetCurrentClocksEventReasons").or_else(|| sym(lib, c"nvmlDeviceGetCurrentClocksThrottleReasons")),
                fan: sym(lib, c"nvmlDeviceGetFanSpeed"),
                pstate: sym(lib, c"nvmlDeviceGetPerformanceState"),
                enc: sym(lib, c"nvmlDeviceGetEncoderUtilization"),
                dec: sym(lib, c"nvmlDeviceGetDecoderUtilization"),
                compute: sym(lib, c"nvmlDeviceGetComputeRunningProcesses_v3").or_else(|| sym(lib, c"nvmlDeviceGetComputeRunningProcesses_v2")),
                graphics: sym(lib, c"nvmlDeviceGetGraphicsRunningProcesses_v3").or_else(|| sym(lib, c"nvmlDeviceGetGraphicsRunningProcesses_v2")),
                putil: sym(lib, c"nvmlDeviceGetProcessUtilization"),
                pci: sym(lib, c"nvmlDeviceGetPciInfo_v3"),
            };
            if init() != 0 {
                return None;
            }
            let mut count: c_uint = 0;
            if (f.count)(&mut count) != 0 {
                return None;
            }
            let mut nv = Nvml {
                lib: std::ptr::null_mut(),
                shutdown: sym(lib, c"nvmlShutdown"),
                f,
                devs: Vec::new(),
                names: Vec::new(),
                found: Vec::new(),
                slots: Vec::new(),
                pace: Vec::new(),
                over: count as usize > MAX_DEVS,
                pci: Vec::new(),
                #[cfg(target_os = "linux")]
                rpm: Vec::new(),
            };
            for i in 0..count {
                if nv.devs.len() == MAX_DEVS {
                    break;
                }
                let mut h: Dev = std::ptr::null_mut();
                if (nv.f.handle)(i, &mut h) != 0 {
                    continue;
                }
                let mut buf = [0 as c_char; 96];
                let mut name = String::from("NVIDIA GPU");
                if let Some(fname) = nv.f.name
                    && fname(h, buf.as_mut_ptr(), buf.len() as c_uint) == 0
                {
                    name = CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned();
                }
                let s = clean_nvml_name(&name);
                let mut pci_addr = None;
                let mut id = String::new();
                #[cfg(target_os = "linux")]
                let mut rpm = None;
                if let Some(pci) = nv.f.pci {
                    let mut p: PciInfo = std::mem::zeroed();
                    if pci(h, &mut p) == 0 {
                        pci_addr = Some((p.bus, p.device));
                        id = pci_id(p.domain, p.bus, p.device);
                        #[cfg(target_os = "linux")]
                        {
                            rpm = PowerState::open(rpm_path(&id));
                        }
                    }
                }
                nv.devs.push(h);
                nv.names.push(s);
                nv.found.push((i as usize, id));
                nv.slots.push(i as usize);
                nv.pace.push(Pace::default());
                nv.pci.push(pci_addr);
                #[cfg(target_os = "linux")]
                nv.rpm.push(rpm);
            }
            if nv.devs.is_empty() {
                return None;
            }
            nv.lib = lib;
            Some(nv)
        }
    }

    /// Number the GPUs as this run did before (see `assign_slots`).
    pub fn keep_slots(&mut self, known: &mut Vec<(String, usize)>) {
        self.slots = assign_slots(known, &self.found);
    }

    /// The N of GPU i's `gN` series.
    pub fn slot(&self, i: usize) -> usize {
        self.slots[i]
    }

    /// GPU i's PCI address, "" when NVML does not tell.
    pub fn pci_id(&self, i: usize) -> &str {
        &self.found[i].1
    }

    pub fn n(&self) -> usize {
        self.devs.len()
    }

    pub fn dev_name(&self, i: usize) -> &str {
        &self.names[i]
    }

    /// PCI `(bus, device)` addresses of discovered NVML GPUs, for deduplicating
    /// against OS-level adapter enumeration (e.g. DXGI on Windows).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn pci_addrs(&self) -> Vec<(u32, u32)> {
        self.pci.iter().copied().flatten().collect()
    }

    /// nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it
    /// again. Ask the kernel to page those anonymous mappings out
    /// (MADV_PAGEOUT, Linux 5.4+): contents are preserved in swap/zram, where
    /// zero pages cost nothing. Without swap this is a no-op. Returns bytes.
    #[cfg(target_os = "linux")]
    pub fn page_out_init_memory() -> usize {
        let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else { return 0 };
        let mut prev_nv = false;
        let mut total = 0;
        for l in maps.lines() {
            let Some(range) = l.split(' ').next() else { continue };
            let path = maps_path(l);
            let Some((lo, hi)) = range.split_once('-') else { continue };
            let (Ok(lo), Ok(hi)) = (usize::from_str_radix(lo, 16), usize::from_str_radix(hi, 16)) else { continue };
            if path.is_empty() && prev_nv && hi - lo >= 1 << 20 {
                const MADV_PAGEOUT: c_int = 21;
                // SAFETY: the range is an existing anonymous mapping of this
                // process; MADV_PAGEOUT only changes residency, not contents.
                if unsafe { libc::madvise(lo as *mut c_void, hi - lo, MADV_PAGEOUT) } == 0 {
                    total += hi - lo;
                }
            }
            prev_nv = path.contains("libnvidia-ml") || path.contains("libcuda");
        }
        total
    }

    /// GPU i's runtime power state. Asking NVML anything about a suspended
    /// one would power it up (and keep it up, asked every second).
    fn power(&self, i: usize) -> Power {
        #[cfg(target_os = "linux")]
        if let Some(f) = self.rpm.get(i).and_then(Option::as_ref) {
            return f.read();
        }
        let _ = i;
        Power::On
    }

    /// Read device i. `slow` also reads the rarely changing, expensive fields
    /// (fan: ~0.5 ms CPU; limit, pstate, encoder and decoder use); `mem` the
    /// memory use, which costs ~80 us of CPU and ten opens of the caller's
    /// cgroup directories per call (driver 580), against ~5 us for the other
    /// queries. The energy counter is never read per sample (~4 ms of CPU
    /// per call on recent drivers).
    pub fn read(&self, i: usize, slow: bool, mem: bool) -> Stats {
        let h = self.devs[i];
        let mut s = Stats::default();
        match self.power(i) {
            Power::On => {}
            Power::Suspended => return Stats { util: Some(0), mem_util: Some(0), power_w: Some(0.0), suspended: true, ..Stats::default() },
            Power::Unknown => return s,
        }
        let f = &self.f;
        let mut x: c_uint = 0;
        // SAFETY: h is a handle from nvmlDeviceGetHandleByIndex; every out
        // pointer refers to a live local of the documented type.
        unsafe {
            if let Some(g) = f.util {
                let mut u = Utilization::default();
                if g(h, &mut u) == 0 {
                    s.util = Some(u.gpu);
                    s.mem_util = Some(u.memory);
                }
            }
            if mem && let Some(g) = f.mem {
                let mut m = Memory::default();
                if g(h, &mut m) == 0 {
                    s.mem_used = Some(m.used);
                    s.mem_total = Some(m.total);
                }
            }
            if let Some(g) = f.power
                && g(h, &mut x) == 0
            {
                s.power_w = Some(x as f64 / 1000.0);
            }
            if slow
                && let Some(g) = f.limit
                && g(h, &mut x) == 0
            {
                s.limit_w = Some(x as f64 / 1000.0);
            }
            if let Some(g) = f.temp
                && g(h, 0, &mut x) == 0
            {
                s.temp = Some(x);
            }
            if let Some(g) = f.clock {
                if g(h, 1, &mut x) == 0 {
                    s.sm_mhz = Some(x); // NVML_CLOCK_SM
                }
                if g(h, 2, &mut x) == 0 {
                    s.mem_mhz = Some(x); // NVML_CLOCK_MEM
                }
            }
            if let Some(g) = f.reasons {
                let mut r: c_ulonglong = 0;
                if g(h, &mut r) == 0 {
                    s.reasons = Some(r);
                }
            }
            if slow {
                // encoder / decoder use: averages over the driver's own
                // sampling period, rarely nonzero; every 10 s
                let mut period: c_uint = 0;
                if let Some(g) = f.enc
                    && g(h, &mut x, &mut period) == 0
                {
                    s.enc = Some(x);
                }
                if let Some(g) = f.dec
                    && g(h, &mut x, &mut period) == 0
                {
                    s.dec = Some(x);
                }
                if let Some(g) = f.fan
                    && g(h, &mut x) == 0
                {
                    s.fan = Some(x);
                }
                if let Some(g) = f.pstate {
                    let mut p: c_int = 0;
                    if g(h, &mut p) == 0 {
                        s.pstate = Some(p);
                    }
                }
            }
        }
        s
    }

    /// [`Nvml::read`] for the sampling thread: a GPU that is slow to answer is
    /// left alone for a while ([`Pace`]). None then, or no reading at all
    /// (`Stats::dead`) if that is how its last read ended.
    pub fn read_paced(&mut self, i: usize, slow: bool, mem: bool) -> Option<Stats> {
        let t = crate::sys::mono_ns();
        if self.pace[i].resting(t) {
            return self.pace[i].dead.then(Stats::default);
        }
        let s = self.read(i, slow, mem);
        let now = crate::sys::mono_ns();
        if self.pace[i].read(now, now.saturating_sub(t), s.dead()) {
            crate::elog!("NVML takes {} ms to read GPU {} ({}): reading it less often", now.saturating_sub(t) / 1_000_000, self.slots[i], self.names[i]);
        }
        Some(s)
    }

    /// Processes using device i (compute and graphics), VRAM in bytes, into
    /// `out` (growing up to 1024 entries on `NVML_ERROR_INSUFFICIENT_SIZE`).
    /// None while the GPU is runtime-suspended (asking would wake it).
    pub fn processes_into(&self, i: usize, out: &mut Vec<ProcessInfo>) -> usize {
        if self.power(i) != Power::On {
            return 0;
        }
        const MAX_PROCS: usize = 1024;
        if out.len() < 128 {
            out.resize(128, ProcessInfo::default());
        }
        let mut n = 0;
        for g in [self.f.compute, self.f.graphics].into_iter().flatten() {
            let mut tries = 0;
            loop {
                if n >= out.len() {
                    if out.len() >= MAX_PROCS {
                        break;
                    }
                    out.resize((out.len() * 2).min(MAX_PROCS), ProcessInfo::default());
                }
                let mut cnt = (out.len() - n) as c_uint;
                // SAFETY: out[n..] has room for cnt entries of the v2/v3 layout.
                let rc = unsafe { g(self.devs[i], &mut cnt, out[n..].as_mut_ptr()) };
                if rc == NVML_SUCCESS {
                    n += (cnt as usize).min(out.len() - n);
                    break;
                }
                if rc == NVML_ERROR_INSUFFICIENT_SIZE && tries == 0 {
                    tries += 1;
                    let want = n.saturating_add(cnt as usize).min(MAX_PROCS);
                    if want > out.len() {
                        out.resize(want, ProcessInfo::default());
                        continue;
                    }
                }
                break;
            }
        }
        n
    }

    /// Per-process SM utilization samples since `*last_ts` (updated to the
    /// newest sample timestamp seen), into `out` (growing up to 4096 entries
    /// on `NVML_ERROR_INSUFFICIENT_SIZE`). Returns `(count, supported)` where
    /// `supported` is true when NVML returned `SUCCESS` or `NOT_FOUND` (no
    /// new samples). Separate callers keep independent cursors so they do
    /// not steal samples from each other.
    pub fn process_util_since(&self, i: usize, last_ts: &mut u64, out: &mut Vec<ProcessUtil>) -> (usize, bool) {
        let Some(g) = self.f.putil else { return (0, false) };
        if self.power(i) != Power::On {
            return (0, false);
        }
        const MAX_UTIL: usize = 4096;
        if out.len() < 256 {
            out.resize(256, ProcessUtil::default());
        }
        let mut tries = 0;
        loop {
            let mut cnt = out.len() as c_uint;
            // SAFETY: out has room for cnt entries.
            let rc = unsafe { g(self.devs[i], out.as_mut_ptr(), &mut cnt, *last_ts) };
            if rc == NVML_SUCCESS {
                let cnt = (cnt as usize).min(out.len());
                let newest = out[..cnt].iter().map(|p| p.timestamp).max().unwrap_or(0);
                *last_ts = (*last_ts).max(newest);
                return (cnt, true);
            }
            if rc == NVML_ERROR_NOT_FOUND {
                return (0, true);
            }
            if rc == NVML_ERROR_INSUFFICIENT_SIZE && tries == 0 {
                tries += 1;
                let want = (cnt as usize).min(MAX_UTIL);
                if want > out.len() {
                    out.resize(want, ProcessUtil::default());
                    continue;
                }
            }
            return (0, false);
        }
    }
}

/// Strip leading NVIDIA/GeForce prefixes and truncate to at most 63 UTF-8 bytes.
fn clean_nvml_name(name: &str) -> String {
    let s = name.strip_prefix("NVIDIA ").unwrap_or(name);
    let s = s.strip_prefix("GeForce ").unwrap_or(s);
    crate::sys::str_prefix(s, 63).to_string()
}

/// Fallback absolute path of `nvml.dll` on Windows when System32 does not
/// carry it (older non-DCH / Tesla / datacenter drivers install under NVSMI).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn nvml_dll_path(program_files: Option<&str>) -> String {
    // the literal path only without the variable: where the system drive is
    // not C:, anyone may create that directory
    let pf = program_files.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(r"C:\Program Files");
    format!(r"{}\NVIDIA Corporation\NVSMI\nvml.dll", pf.trim_end_matches(['\\', '/']))
}

/// Load `nvml.dll` from System32 first (modern DCH drivers, safe against CWD
/// DLL planting), then from `%ProgramFiles%\NVIDIA Corporation\NVSMI\nvml.dll`.
#[cfg(windows)]
unsafe fn load_nvml_dll() -> Option<*mut c_void> {
    let sys_name = crate::win::wide("nvml.dll");
    // SAFETY: sys_name is NUL-terminated; LOAD_LIBRARY_SEARCH_SYSTEM32 searches
    // only %SystemRoot%\System32.
    let lib = unsafe { crate::win::ffi::LoadLibraryExW(sys_name.as_ptr(), std::ptr::null_mut(), crate::win::ffi::LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if !lib.is_null() {
        return Some(lib);
    }
    let w = crate::win::wide(nvml_dll_path(std::env::var("ProgramFiles").ok().as_deref()));
    let flags = crate::win::ffi::LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | crate::win::ffi::LOAD_LIBRARY_SEARCH_SYSTEM32;
    // SAFETY: w is an absolute, NUL-terminated path; its own imports are
    // looked up beside it and in System32 only.
    let lib = unsafe { crate::win::ffi::LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), flags) };
    (!lib.is_null()).then_some(lib)
}

/// The PCI address of a GPU (its function 0), as sysfs names it.
fn pci_id(domain: c_uint, bus: c_uint, device: c_uint) -> String {
    format!("{domain:04x}:{bus:02x}:{device:02x}.0")
}

/// sysfs runtime power state of the PCI function at address `id`
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn rpm_path(id: &str) -> String {
    format!("/sys/bus/pci/devices/{id}/power/runtime_status")
}

/// `runtime_status` says the device is powered down ("suspended"; not
/// "active", "suspending" or "resuming").
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_suspended(s: &[u8]) -> bool {
    s.trim_ascii() == b"suspended"
}

/// The path of a /proc/self/maps line: everything after the five fields
/// (address, perms, offset, dev, inode), spaces included.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn maps_path(line: &str) -> &str {
    let b = line.as_bytes();
    let mut i = 0;
    for _ in 0..5 {
        while i < b.len() && b[i] == b' ' {
            i += 1;
        }
        while i < b.len() && b[i] != b' ' {
            i += 1;
        }
    }
    while i < b.len() && b[i] == b' ' {
        i += 1;
    }
    &line[i..]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GPU that takes a second to answer holds up two samples, then one
    /// every hundred seconds, until it is quick again.
    #[test]
    fn a_slow_gpu_is_read_less_often() {
        const S: u64 = 1_000_000_000;
        let mut p = Pace::default();
        assert!(!p.read(S, 1000, false) && !p.resting(S));
        assert!(!p.read(2 * S, S, false) && !p.resting(2 * S), "once can be chance");
        assert!(p.read(3 * S, S, true) && p.resting(4 * S) && p.resting(102 * S) && p.dead);
        assert!(!p.resting(103 * S));
        assert!(!p.read(104 * S, S, true) && p.resting(203 * S), "said once");
        assert!(!p.read(205 * S, 1000, false) && !p.resting(205 * S) && !p.dead);
        assert!(!p.read(206 * S, S, false) && !p.resting(206 * S));
    }

    #[test]
    fn runtime_pm_status() {
        assert_eq!(rpm_path(&pci_id(0, 7, 0)), "/sys/bus/pci/devices/0000:07:00.0/power/runtime_status");
        assert_eq!(rpm_path(&pci_id(0x10, 0xa1, 0x1f)), "/sys/bus/pci/devices/0010:a1:1f.0/power/runtime_status");
        assert!(is_suspended(b"suspended\n"));
        for s in [&b"active\n"[..], b"suspending\n", b"resuming", b"unsupported\n", b""] {
            assert!(!is_suspended(s), "{s:?}");
        }
        assert_eq!(std::mem::size_of::<Utilization>(), 8, "nvmlUtilization_t");
        assert_eq!(std::mem::size_of::<Memory>(), 24, "nvmlMemory_t");
        assert_eq!(std::mem::size_of::<ProcessInfo>(), 24, "nvmlProcessInfo_t v2/v3");
        assert_eq!(std::mem::size_of::<ProcessUtil>(), 32, "nvmlProcessUtilizationSample_t");
        assert_eq!(std::mem::size_of::<PciInfo>(), 68, "nvmlPciInfo_t v3");
    }

    /// Regression: a GPU whose handle failed shifted every later one down,
    /// so `g1`'s history went on with another card.
    #[test]
    fn gpus_keep_their_number_when_one_is_missing_or_comes_back() {
        let f = |v: &[(usize, &str)]| -> Vec<(usize, String)> { v.iter().map(|&(i, s)| (i, s.to_string())).collect() };
        let mut known = Vec::new();
        // index 0 gave no handle: the second GPU is g1 all the same
        assert_eq!(assign_slots(&mut known, &f(&[(1, "0000:07:00.0")])), [1]);
        assert_eq!(assign_slots(&mut known, &f(&[(0, "0000:03:00.0"), (1, "0000:07:00.0")])), [0, 1]);
        // after a reload only the second is left, now at index 0
        assert_eq!(assign_slots(&mut known, &f(&[(0, "0000:07:00.0")])), [1]);
        // another card in its place, and one NVML gives no address for
        assert_eq!(assign_slots(&mut known, &f(&[(0, "0000:09:00.0"), (3, "")])), [2, 3]);
        assert_eq!(assign_slots(&mut known, &f(&[(3, ""), (1, "0000:03:00.0")])), [3, 0]);
    }

    #[test]
    fn nvml_is_loaded_again_after_30s_without_an_answer_and_ever_less_often() {
        const S: u64 = 1_000_000_000;
        let mut r = Reload::default();
        assert!(!r.sampled(100 * S, true));
        assert!(!r.sampled(129 * S, true));
        // one good answer starts the count over
        assert!(!r.sampled(130 * S, false));
        assert!(!r.sampled(131 * S, true));
        assert!(r.sampled(161 * S, true));
        // loaded and still dead: the next tries are 30 s, 1 min, 2 min ... apart
        let mut tries = Vec::new();
        for t in 162..162 + 3 * 3600 {
            if r.sampled(t * S, true) {
                tries.push(t);
            }
        }
        assert_eq!(tries[..3], [192, 252, 372]);
        assert!(tries.windows(2).all(|w| w[1] - w[0] <= 3600) && tries.len() < 12, "{tries:?}");
        assert!(!r.sampled(20_000 * S, false));
        // a GPU that dropped out after a reload (dead=false, missing=true) is
        // still retried with backoff, and resets once it returns
        let mut r = Reload::default();
        assert!(!r.check(100 * S, true, false));
        assert!(r.check(130 * S, true, false));
        let mut m_tries = Vec::new();
        for t in 131..131 + 3 * 3600 {
            if r.check(t * S, false, true) {
                m_tries.push(t);
            }
        }
        assert_eq!(m_tries[..3], [160, 220, 340], "{m_tries:?}");
        assert!(m_tries.windows(2).all(|w| w[1] - w[0] <= 3600) && m_tries.len() < 12, "{m_tries:?}");
        // once the missing GPU is back, the backoff resets to 30 s
        assert!(!r.check(20_000 * S, false, false));
        assert!(r.check(20_001 * S, false, true));
        assert!(!r.check(20_030 * S, false, true));
        assert!(r.check(20_031 * S, false, true));
        // not loaded at all: the same waits
        let mut r = Reload::default();
        assert!(r.due(S) && !r.due(20 * S) && r.due(31 * S) && !r.due(62 * S) && r.due(91 * S));
        let alive = Stats { temp: Some(40), ..Stats::default() };
        assert!(Stats::default().dead() && !alive.dead() && !Stats { suspended: true, ..Stats::default() }.dead());
    }

    /// Regression: a status file that stopped reading counted as "powered
    /// on", and the questions that followed could wake the GPU.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_power_state_is_not_on() {
        let tmp = crate::store::TmpDir::new("rpm");
        let path = tmp.0.join("runtime_status");
        std::fs::write(&path, "suspended\n").unwrap();
        let mut p = PowerState::open(path.to_string_lossy().into_owned()).unwrap();
        assert_eq!(p.read(), Power::Suspended);
        // an open file that fails to read (a directory does): opened anew
        p.file = std::fs::File::open(&tmp.0).unwrap();
        assert_eq!(p.read(), Power::Suspended);
        std::fs::write(&path, "active\n").unwrap();
        assert_eq!(p.read(), Power::On);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(p.read(), Power::Unknown);
    }

    #[test]
    fn maps_path_keeps_spaces() {
        assert_eq!(maps_path("7f00-7f10 r-xp 00000000 103:02 1234   /opt/my libs/libnvidia-ml.so.1"), "/opt/my libs/libnvidia-ml.so.1");
        assert_eq!(maps_path("7f00-7f10 rw-p 00000000 00:00 0 "), "");
        assert_eq!(maps_path("7f00-7f10 rw-p 00000000 00:00 0"), "");
    }

    #[test]
    fn windows_nvml_dll_paths_and_name_cleaning() {
        // never C: when ProgramFiles says another drive
        assert_eq!(nvml_dll_path(Some(r"D:\Program Files\")), r"D:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll");
        assert_eq!(nvml_dll_path(None), r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll");
        assert_eq!(nvml_dll_path(Some("  ")), r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll");
        assert_eq!(clean_nvml_name("NVIDIA GeForce RTX 4090"), "RTX 4090");
        assert_eq!(clean_nvml_name("NVIDIA A100-SXM4-80GB"), "A100-SXM4-80GB");
        assert_eq!(clean_nvml_name("GeForce GTX 1080 Ti"), "GTX 1080 Ti");
        let long = format!("NVIDIA {}", "é".repeat(40));
        let cleaned = clean_nvml_name(&long);
        assert!(cleaned.len() <= 63 && cleaned.is_char_boundary(cleaned.len()));
    }
}
