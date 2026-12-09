//! NVIDIA Management Library through dlopen("libnvidia-ml.so.1"). No process
//! is ever spawned. Every symbol is optional except init/count/handle.
use std::ffi::{CStr, c_char, c_int, c_uint, c_ulonglong, c_void};

type Ret = c_int;
type Dev = *mut c_void;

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
}

pub const MAX_DEVS: usize = 8;

pub struct Nvml {
    f: F,
    devs: Vec<Dev>,
    names: Vec<String>,
    last_putil_ts: Vec<u64>,
}

/// Resolve `name` in `lib` as a function pointer of type T.
///
/// # Safety
/// T must be the C function pointer type of the symbol.
unsafe fn sym<T>(lib: *mut c_void, name: &CStr) -> Option<T> {
    // SAFETY: dlsym on a valid handle; the caller guarantees T matches.
    let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if p.is_null() { None } else { Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) }) }
}

impl Nvml {
    pub fn load() -> Option<Nvml> {
        // SAFETY: every symbol is cast to the signature documented in nvml.h;
        // a library that found a GPU is never closed, so the pointers stay
        // valid. As in Zig, a library that finds no GPU is shut down and
        // unloaded: on a host with NVIDIA's userspace but no NVIDIA GPU,
        // nvmlInit's ~18 MiB would otherwise stay resident in the daemon.
        unsafe {
            // no NVIDIA kernel driver: nvmlInit would fail, and it loads
            // libcuda first, which stays mapped after dlclose (as Zig)
            if libc::access(c"/proc/driver/nvidia/version".as_ptr(), libc::F_OK) != 0 {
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

    /// # Safety
    /// `lib` is a live dlopen handle of libnvidia-ml.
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
                reasons: sym(lib, c"nvmlDeviceGetCurrentClocksEventReasons")
                    .or_else(|| sym(lib, c"nvmlDeviceGetCurrentClocksThrottleReasons")),
                fan: sym(lib, c"nvmlDeviceGetFanSpeed"),
                pstate: sym(lib, c"nvmlDeviceGetPerformanceState"),
                enc: sym(lib, c"nvmlDeviceGetEncoderUtilization"),
                dec: sym(lib, c"nvmlDeviceGetDecoderUtilization"),
                compute: sym(lib, c"nvmlDeviceGetComputeRunningProcesses_v3")
                    .or_else(|| sym(lib, c"nvmlDeviceGetComputeRunningProcesses_v2")),
                graphics: sym(lib, c"nvmlDeviceGetGraphicsRunningProcesses_v3")
                    .or_else(|| sym(lib, c"nvmlDeviceGetGraphicsRunningProcesses_v2")),
                putil: sym(lib, c"nvmlDeviceGetProcessUtilization"),
            };
            if init() != 0 {
                return None;
            }
            let mut count: c_uint = 0;
            if (f.count)(&mut count) != 0 {
                return None;
            }
            let mut nv = Nvml { f, devs: Vec::new(), names: Vec::new(), last_putil_ts: Vec::new() };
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
                let mut s = name.as_str();
                s = s.strip_prefix("NVIDIA ").unwrap_or(s);
                s = s.strip_prefix("GeForce ").unwrap_or(s);
                let mut s = s.to_string();
                let n = crate::sys::str_prefix(&s, 63).len();
                s.truncate(n);
                nv.devs.push(h);
                nv.names.push(s);
                nv.last_putil_ts.push(0);
            }
            if nv.devs.is_empty() { None } else { Some(nv) }
        }
    }

    pub fn n(&self) -> usize {
        self.devs.len()
    }

    pub fn dev_name(&self, i: usize) -> &str {
        &self.names[i]
    }

    /// nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it
    /// again. Ask the kernel to page those anonymous mappings out
    /// (MADV_PAGEOUT, Linux 5.4+): contents are preserved in swap/zram, where
    /// zero pages cost nothing. Without swap this is a no-op. Returns bytes.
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

    /// Read device i. `slow` also reads the rarely changing, expensive fields
    /// (fan: ~0.5 ms CPU; limit, pstate). The energy counter is never read
    /// per sample (~4 ms of CPU per call on recent drivers).
    pub fn read(&self, i: usize, slow: bool) -> Stats {
        let h = self.devs[i];
        let mut s = Stats::default();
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
            if let Some(g) = f.mem {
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
            if slow {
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

    /// Processes using device i (compute and graphics), VRAM in bytes.
    pub fn processes(&self, i: usize, out: &mut [ProcessInfo]) -> usize {
        let mut n = 0;
        for g in [self.f.compute, self.f.graphics].into_iter().flatten() {
            let mut cnt = (out.len() - n) as c_uint;
            // SAFETY: out[n..] has room for cnt entries of the v2/v3 layout.
            if cnt > 0 && unsafe { g(self.devs[i], &mut cnt, out[n..].as_mut_ptr()) } == 0 {
                n += (cnt as usize).min(out.len() - n);
            }
        }
        n
    }

    /// Per-process SM utilization samples since the previous call.
    pub fn process_util(&mut self, i: usize, out: &mut [ProcessUtil]) -> usize {
        let Some(g) = self.f.putil else { return 0 };
        let mut cnt = out.len() as c_uint;
        // SAFETY: out has room for cnt entries.
        if unsafe { g(self.devs[i], out.as_mut_ptr(), &mut cnt, self.last_putil_ts[i]) } != 0 {
            return 0;
        }
        let cnt = (cnt as usize).min(out.len());
        let newest = out[..cnt].iter().map(|p| p.timestamp).max().unwrap_or(0);
        self.last_putil_ts[i] = self.last_putil_ts[i].max(newest);
        cnt
    }
}

/// The path of a /proc/self/maps line: everything after the five fields
/// (address, perms, offset, dev, inode), spaces included.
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

    #[test]
    fn maps_path_keeps_spaces() {
        assert_eq!(maps_path("7f00-7f10 r-xp 00000000 103:02 1234   /opt/my libs/libnvidia-ml.so.1"), "/opt/my libs/libnvidia-ml.so.1");
        assert_eq!(maps_path("7f00-7f10 rw-p 00000000 00:00 0 "), "");
        assert_eq!(maps_path("7f00-7f10 rw-p 00000000 00:00 0"), "");
    }
}
