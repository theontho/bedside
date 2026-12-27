//! Generic per-process GPU telemetry (utilization % and resident VRAM bytes)
//! for `procs::Scanner` (`p` -> `P`).
//!
//! - **NVIDIA (Linux and Windows)**: per-PID VRAM (`processes_into`) and SM
//!   utilization (`process_util_since`) via NVML, with its own per-device
//!   timestamp cursor so it does not interfere with any other NVML caller.
//!   Multi-GPU processes sum VRAM and SM % across devices; within a single
//!   device, compute+graphics duplicates take the maximum VRAM reading.
//! - **Linux DRM (AMD/Intel `amdgpu`, `i915`, `xe`, ...)**: parses
//!   `/proc/<pid>/fdinfo/<fd>` for `/dev/dri/*` descriptors. Busy time is the
//!   sum of compute/render `drm-engine-<name>` ns counters (each divided by
//!   `drm-engine-capacity-<name>`), or `drm-cycles-<name>` against
//!   `drm-total-cycles-<name>` (`xe`); VRAM is the resident memory of
//!   `vram*`/`local*` regions. `drm-client-id` (with `drm-pdev`) deduplicates
//!   a client opened via multiple fds. Each PID's fd table is re-listed when
//!   `st_size` of `/proc/<pid>/fd` changes (Linux 6.2+) or after a periodic
//!   timeout (`RELIST_S`), catching fd replacement at an unchanged count and
//!   kernels that report 0.
// The DRM parser and NVML aggregation compile everywhere so their unit tests
// run on every host.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use crate::collect::nvml::{self, Nvml, ProcessInfo, ProcessUtil};
use crate::sys;
use std::collections::HashMap;

/// Threshold above which NVML `used_gpu_memory` is `NVML_VALUE_NOT_AVAILABLE`
/// (`u64::MAX`, e.g. on Windows WDDM).
pub const MAX_VALID_VRAM: u64 = 1 << 50;

/// Per-PID GPU reading from one source (NVML or Linux DRM).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PidGpu {
    /// GPU busy %, summed across GPUs (None when utilization is not yet known).
    pub gpu: Option<f32>,
    /// Resident GPU VRAM, bytes (None when unknown or unified memory).
    pub vram: Option<u64>,
}

impl PidGpu {
    /// Combine two sources (e.g. NVML dGPU + Linux DRM iGPU on a hybrid host).
    pub fn merge(&mut self, other: PidGpu) {
        self.gpu = match (self.gpu, other.gpu) {
            (Some(a), Some(b)) => Some(a + b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        self.vram = match (self.vram, other.vram) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
    }
}

// ---------------------------------------------------------------- NVML per-PID

/// Accumulate one NVML device's `processes` and `process_util` readings into
/// `out` (keyed by PID).
///
/// Within one device, a process that holds both a compute and graphics context
/// can appear twice in `procs`; taking the maximum valid VRAM reading avoids
/// double-counting on one GPU while still summing across separate GPUs.
/// Multiple `utils` samples for the same PID on one device are averaged.
pub fn accumulate_nvml_device(
    procs: &[ProcessInfo],
    utils: &[ProcessUtil],
    emit_util: bool,
    util_supported: bool,
    out: &mut HashMap<i32, PidGpu, sys::FastBuildHasher>,
) {
    // Deduplicate procs on this device: (pid, max valid VRAM on this device).
    let mut dev_procs: Vec<(i32, Option<u64>)> = Vec::with_capacity(procs.len());
    for p in procs {
        if p.pid == 0 {
            continue;
        }
        let Ok(pid) = i32::try_from(p.pid) else { continue };
        let vram = (p.used_gpu_memory < MAX_VALID_VRAM).then_some(p.used_gpu_memory);
        match dev_procs.iter_mut().find(|e| e.0 == pid) {
            Some(e) => {
                if let Some(v) = vram {
                    e.1 = Some(e.1.map_or(v, |prev| prev.max(v)));
                }
            }
            None => dev_procs.push((pid, vram)),
        }
    }
    for &(pid, vram) in &dev_procs {
        if let Some(v) = vram {
            let entry = out.entry(pid).or_default();
            entry.vram = Some(entry.vram.unwrap_or(0).saturating_add(v));
        }
    }
    if !emit_util {
        return;
    }
    // Average SM % per PID on this device (ignoring driver sentinel values > 100).
    let mut dev_util: Vec<(i32, u64, u32)> = Vec::new();
    let mut rejected: Vec<i32> = Vec::new();
    for u in utils {
        if u.pid == 0 {
            continue;
        }
        let Ok(pid) = i32::try_from(u.pid) else { continue };
        if u.sm_util > 100 {
            if !rejected.contains(&pid) {
                rejected.push(pid);
            }
            continue;
        }
        match dev_util.iter_mut().find(|e| e.0 == pid) {
            Some(e) => {
                e.1 = e.1.saturating_add(u64::from(u.sm_util));
                e.2 = e.2.saturating_add(1);
            }
            None => dev_util.push((pid, u64::from(u.sm_util), 1)),
        }
    }
    for &(pid, sum, cnt) in &dev_util {
        let avg = (sum as f64 / f64::from(cnt)).clamp(0.0, 100.0) as f32;
        let entry = out.entry(pid).or_default();
        entry.gpu = Some(entry.gpu.unwrap_or(0.0) + avg);
    }
    // Processes actively holding a context on this device with no SM samples
    // in this window report 0.0% when NVML process utilization is supported.
    // Preserve unknown utilization when every sample returned for a PID was a
    // rejected sentinel (> 100).
    if util_supported {
        for &(pid, _) in &dev_procs {
            if !dev_util.iter().any(|e| e.0 == pid) && !rejected.contains(&pid) {
                out.entry(pid).or_default().gpu.get_or_insert(0.0);
            }
        }
    }
}

/// Per-PID NVML scanner owned by `procs::Scanner`. Keeps its own per-device
/// utilization timestamp cursor so it is independent of any other caller.
pub struct NvmlProcScan {
    last_ts: [u64; nvml::MAX_DEVS],
    procs_buf: Vec<ProcessInfo>,
    putil_buf: Vec<ProcessUtil>,
    pub pids: HashMap<i32, PidGpu, sys::FastBuildHasher>,
}

impl Default for NvmlProcScan {
    fn default() -> Self {
        Self { last_ts: [0; nvml::MAX_DEVS], procs_buf: Vec::new(), putil_buf: Vec::new(), pids: HashMap::default() }
    }
}

impl NvmlProcScan {
    /// Query all active (non-suspended) NVIDIA GPUs.
    ///
    /// `emit_util` is false on a cold start (`window == 0`), where `last_ts`
    /// is still advanced past pre-scan ring-buffer history while instantaneous
    /// VRAM (`gpu_mem`) is populated immediately.
    pub fn scan(&mut self, nv: &Nvml, emit_util: bool) {
        self.pids.clear();
        let n = nv.n().min(nvml::MAX_DEVS);
        for d in 0..n {
            let np = nv.processes_into(d, &mut self.procs_buf);
            let (nu, util_supported) = nv.process_util_since(d, &mut self.last_ts[d], &mut self.putil_buf);
            accumulate_nvml_device(&self.procs_buf[..np], &self.putil_buf[..nu], emit_util, util_supported, &mut self.pids);
        }
    }

    pub fn reset(&mut self) {
        self.last_ts = [0; nvml::MAX_DEVS];
        self.pids.clear();
    }
}

// ---------------------------------------------------------------- DRM fdinfo

/// Engines that are not compute or render work (video, copy, DMA).
const NOT_BUSY: [&str; 14] = ["dec", "enc", "jpeg", "vcn", "vpe", "uvd", "vce", "dma", "sdma", "copy", "video", "vcs", "vecs", "bcs"];

fn counted_engine(name: &str) -> bool {
    !NOT_BUSY.iter().any(|p| name.starts_with(p))
}

/// Up to this many cycle-counted engine classes per client (xe: rcs, ccs).
pub const MAX_CYC: usize = 4;

/// One DRM client as one fdinfo text describes it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DrmClient {
    /// Hash of drm-pdev (or drm-driver) and drm-client-id; 0 without a client id.
    pub key: u64,
    /// Hash of drm-pdev (or drm-driver), for per-device clamping.
    pub pdev_hash: u64,
    /// nvidia-drm: left to NVML.
    pub nvidia: bool,
    /// Qualcomm `msm` DRM driver (Adreno GPU).
    pub is_msm: bool,
    /// Busy ns of the counted engines, each divided by its capacity.
    pub busy_ns: u64,
    /// True when fdinfo carried at least one usable counted busy counter
    /// (`drm-engine-*` or paired `drm-cycles-*` + `drm-total-cycles-*`).
    pub has_busy: bool,
    /// (class hash, cycles, total cycles) of cycle-counted engines (xe).
    pub cyc: [(u64, u64, u64); MAX_CYC],
    pub n_cyc: usize,
    /// Resident VRAM (or unified GPU resident memory on `msm`), bytes.
    pub vram: u64,
    /// True when fdinfo carried any `vram*`/`local*` (or `memory`) region.
    pub has_vram: bool,
}

fn fnv(h: u64, s: &[u8]) -> u64 {
    s.iter().fold(h, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}
const FNV0: u64 = 0xcbf2_9ce4_8422_2325;

/// "209236 KiB" / "12 MiB" / "0" -> bytes.
fn mem_bytes(v: &str) -> Option<u64> {
    let mut it = v.split_ascii_whitespace();
    let n: u64 = it.next()?.parse().ok()?;
    let mul = match it.next() {
        None => 1,
        Some("KiB") => 1 << 10,
        Some("MiB") => 1 << 20,
        Some("GiB") => 1 << 30,
        Some(_) => return None,
    };
    Some(n.saturating_mul(mul))
}

fn vram_region(r: &str) -> bool {
    r.starts_with("vram") || r.starts_with("local") || r == "memory"
}

/// Parse /proc/PID/fdinfo/FD; None when the fd is not a DRM client.
pub fn parse_fdinfo(text: &str) -> Option<DrmClient> {
    let mut c = DrmClient::default();
    let mut driver = "";
    let mut pdev = "";
    let mut id = None;
    // engine name -> (ns, capacity, seen_engine); capacity lines may follow the engine
    let mut eng: [(&str, u64, u64, bool); 12] = [("", 0, 1, false); 12];
    let mut n_eng = 0;
    let mut tot_cyc: [(&str, u64); MAX_CYC] = [("", 0); MAX_CYC];
    let mut n_tot = 0;
    let mut cyc: [(&str, u64); MAX_CYC] = [("", 0); MAX_CYC];
    let mut n_c = 0;
    // VRAM: resident, legacy drm-memory-, total (first present wins)
    let mut vram = [0u64; 3];
    let mut has = [false; 3];
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim();
        let Some(k) = k.trim().strip_prefix("drm-") else { continue };
        if k == "driver" {
            driver = v;
        } else if k == "pdev" {
            pdev = v;
        } else if k == "client-id" {
            id = v.parse::<u64>().ok();
        } else if let Some(name) = k.strip_prefix("engine-capacity-") {
            let cap = v.parse::<u64>().unwrap_or(1).max(1);
            if let Some(e) = eng[..n_eng].iter_mut().find(|e| e.0 == name) {
                e.2 = cap;
            } else if n_eng < eng.len() {
                eng[n_eng] = (name, 0, cap, false);
                n_eng += 1;
            }
        } else if let Some(name) = k.strip_prefix("engine-") {
            if let Ok(ns) = v.strip_suffix("ns").unwrap_or(v).trim().parse::<u64>() {
                if let Some(e) = eng[..n_eng].iter_mut().find(|e| e.0 == name) {
                    e.1 = e.1.saturating_add(ns);
                    e.3 = true;
                } else if n_eng < eng.len() {
                    eng[n_eng] = (name, ns, 1, true);
                    n_eng += 1;
                }
            }
        } else if let Some(name) = k.strip_prefix("total-cycles-") {
            if counted_engine(name)
                && n_tot < MAX_CYC
                && let Ok(val) = v.parse::<u64>()
            {
                tot_cyc[n_tot] = (name, val);
                n_tot += 1;
            }
        } else if let Some(name) = k.strip_prefix("cycles-") {
            if counted_engine(name)
                && n_c < MAX_CYC
                && let Ok(val) = v.parse::<u64>()
            {
                cyc[n_c] = (name, val);
                n_c += 1;
            }
        } else {
            let (slot, region) = if let Some(r) = k.strip_prefix("resident-") {
                (0, r)
            } else if let Some(r) = k.strip_prefix("memory-") {
                (1, r)
            } else if let Some(r) = k.strip_prefix("total-") {
                (2, r)
            } else {
                continue;
            };
            if vram_region(region)
                && let Some(b) = mem_bytes(v)
            {
                vram[slot] = vram[slot].saturating_add(b);
                has[slot] = true;
            }
        }
    }
    if driver.is_empty() {
        return None;
    }
    c.nvidia = driver.starts_with("nvidia");
    c.is_msm = driver == "msm";
    c.pdev_hash = fnv(FNV0, if pdev.is_empty() { driver.as_bytes() } else { pdev.as_bytes() });
    if let Some(id) = id {
        c.key = fnv(c.pdev_hash, &id.to_le_bytes()) | 1;
    }
    for &(name, ns, cap, seen) in &eng[..n_eng] {
        if seen && counted_engine(name) {
            c.busy_ns = c.busy_ns.saturating_add(ns / cap);
            c.has_busy = true;
        }
    }
    for &(name, cy) in &cyc[..n_c] {
        let Some(&(_, tot)) = tot_cyc[..n_tot].iter().find(|t| t.0 == name) else { continue };
        let cap = eng[..n_eng].iter().find(|e| e.0 == name).map_or(1, |e| e.2);
        c.cyc[c.n_cyc] = (fnv(FNV0, name.as_bytes()), cy / cap, tot);
        c.n_cyc += 1;
        c.has_busy = true;
    }
    if let Some(i) = (0..3).find(|&i| has[i]) {
        c.vram = vram[i];
        c.has_vram = true;
    }
    Some(c)
}

/// A client's reading at a scan, for the next scan's delta.
#[derive(Clone, Copy, Debug)]
pub struct DrmPrev {
    pub key: u64,
    pub busy_ns: u64,
    pub has_busy: bool,
    pub cyc: [(u64, u64, u64); MAX_CYC],
    pub n_cyc: usize,
    pub t_ns: u64,
}

/// Rescan an fd table at least this often (catches fd replacement at an
/// unchanged count and kernels where `st_size` of `/proc/<pid>/fd` is 0).
/// Set well above the default `[top_procs] every = 60` so periodic top
/// snapshots hit the cache instead of colliding on every tick.
pub const RELIST_S: u64 = 300;

/// FD-count thresholds and cooldowns for `st_size`-triggered relists on
/// already-cached processes, preventing ±1 FD churn in high-FD servers and
/// browsers from re-walking tens of thousands of descriptors on every 2 s
/// `PROCS` scan or 60 s `top_procs` snapshot.
pub const HIGH_FD_THRESHOLD: i64 = 256;
pub const HIGH_FD_COOLDOWN_S: u64 = 30;
pub const VERY_HIGH_FD_THRESHOLD: i64 = 2048;
pub const VERY_HIGH_FD_COOLDOWN_S: u64 = 120;

/// True when a process's `/proc/<pid>/fd` directory should be re-listed:
/// - Always when uncached or invalidated (`cached` is `None`),
/// - When `RELIST_S` has elapsed since the last listing (catches fd
///   replacement at an unchanged count and kernels where `st_size` is 0),
/// - When `st_size` changed: immediately for `<= HIGH_FD_THRESHOLD` FDs, or
///   after a scaled cooldown (`HIGH_FD_COOLDOWN_S` / `VERY_HIGH_FD_COOLDOWN_S`)
///   for high-FD processes.
pub fn should_relist(n: i64, cached: Option<i64>, listed_ns: u64, now_ns: u64) -> bool {
    let Some(prev) = cached else {
        return true;
    };
    let age_ns = now_ns.saturating_sub(listed_ns);
    if age_ns >= RELIST_S * 1_000_000_000 {
        return true;
    }
    if n == prev {
        return false;
    }
    let max_n = n.max(prev);
    let cooldown_s = if max_n > VERY_HIGH_FD_THRESHOLD {
        VERY_HIGH_FD_COOLDOWN_S
    } else if max_n > HIGH_FD_THRESHOLD {
        HIGH_FD_COOLDOWN_S
    } else {
        0
    };
    age_ns >= cooldown_s * 1_000_000_000
}

/// Busy fraction delta between two DRM readings of the same client, or `None`
/// when either reading lacked usable busy counters or time did not advance.
pub fn drm_busy_delta(c: &DrmClient, prev: &DrmPrev, now_ns: u64) -> Option<f64> {
    if !c.has_busy || !prev.has_busy || now_ns <= prev.t_ns {
        return None;
    }
    let dt = now_ns - prev.t_ns;
    let mut f = c.busy_ns.saturating_sub(prev.busy_ns) as f64 / dt as f64;
    for &(h, cy, tot) in &c.cyc[..c.n_cyc] {
        if let Some(&(_, pc, pt)) = prev.cyc[..prev.n_cyc].iter().find(|x| x.0 == h)
            && tot > pt
        {
            f += cy.saturating_sub(pc) as f64 / (tot - pt) as f64;
        }
    }
    Some(f)
}

// ---------------------------------------------------------------- Linux DRM

#[cfg(target_os = "linux")]
pub use linux::{MsmGpuSample, MsmGpuScan, ProcDrmScan, has_drm};

#[cfg(target_os = "linux")]
mod linux {
    use super::{DrmPrev, PidGpu, drm_busy_delta, parse_fdinfo, should_relist};
    use crate::procs::{proc_path, read_proc};
    use crate::sys;
    use std::collections::{HashMap, HashSet};
    use std::ffi::{CStr, CString};
    use std::ptr::NonNull;

    struct DirGuard(NonNull<libc::DIR>);

    impl Drop for DirGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from opendir and is closed once here.
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    /// Any DRM device whose driver is not NVIDIA's (NVML covers those).
    pub fn has_drm() -> bool {
        sys::list_dir("/sys/class/drm").iter().filter(|c| c.starts_with("renderD") || (c.starts_with("card") && !c.contains('-'))).any(|c| {
            std::fs::read_link(format!("/sys/class/drm/{c}/device/driver"))
                .ok()
                .and_then(|p| p.file_name().map(|n| !n.to_string_lossy().starts_with("nvidia")))
                .unwrap_or(false)
        })
    }

    fn fd_stat_proc(pid: i32) -> Option<(i64, u32)> {
        let mut path = [0u8; 48];
        let p = proc_path(&mut path, pid, b"/fd");
        // SAFETY: p is NUL-terminated; st is a valid out-pointer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::stat(p, &mut st) } == 0).then_some((st.st_size, st.st_uid))
    }

    pub(super) fn fd_stat_at(root: &str, pid: i32) -> Option<(i64, u32)> {
        if root == "/proc" {
            return fd_stat_proc(pid);
        }
        let path = CString::new(format!("{root}/{pid}/fd")).ok()?;
        // SAFETY: path is NUL-terminated; st is a valid out-pointer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::stat(path.as_ptr(), &mut st) } == 0).then_some((st.st_size, st.st_uid))
    }

    #[cfg(test)]
    pub(super) fn fd_count_at(root: &str, pid: i32) -> Option<i64> {
        fd_stat_at(root, pid).map(|(n, _)| n)
    }

    pub fn list_drm_fds_at(root: &str, pid: i32, out: &mut Vec<i32>) {
        out.clear();
        let dir = if root == "/proc" {
            let mut path = [0u8; 48];
            let p = proc_path(&mut path, pid, b"/fd");
            // SAFETY: p is NUL-terminated.
            NonNull::new(unsafe { libc::opendir(p) })
        } else {
            let Ok(path) = CString::new(format!("{root}/{pid}/fd")) else { return };
            // SAFETY: path is NUL-terminated.
            NonNull::new(unsafe { libc::opendir(path.as_ptr()) })
        };
        let Some(dir) = dir.map(DirGuard) else { return };
        // SAFETY: `dir.0` is a live DIR*.
        let dfd = unsafe { libc::dirfd(dir.0.as_ptr()) };
        if dfd < 0 {
            return;
        }
        let mut link = [0u8; 64];
        loop {
            // SAFETY: `dir.0` is a live DIR*; entry valid until next readdir/closedir.
            let ent = unsafe { libc::readdir(dir.0.as_ptr()) };
            if ent.is_null() {
                break;
            }
            // SAFETY: `d_name` is NUL-terminated inside dirent.
            let dname = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
            let Some(fd) = crate::procs::parse_i32_bytes(dname.to_bytes()) else { continue };
            // SAFETY: `dfd` is an open directory fd; `dname` is NUL-terminated; `link` is writable.
            let n = unsafe { libc::readlinkat(dfd, dname.as_ptr(), link.as_mut_ptr().cast(), link.len()) };
            if n > 0 && link[..n as usize].starts_with(b"/dev/dri/") {
                out.push(fd);
            }
        }
    }

    fn read_fdinfo_at(root: &str, pid: i32, fd: i32, buf: &mut [u8]) -> Option<usize> {
        if root == "/proc" {
            let mut suffix = [0u8; 24];
            let mut fb = [0u8; 12];
            let fbytes = crate::procs::fmt_pid_bytes(&mut fb, fd);
            suffix[..8].copy_from_slice(b"/fdinfo/");
            suffix[8..8 + fbytes.len()].copy_from_slice(fbytes);
            return read_proc(pid, &suffix[..8 + fbytes.len()], buf);
        }
        let data = std::fs::read(format!("{root}/{pid}/fdinfo/{fd}")).ok()?;
        let n = data.len().min(buf.len());
        if n == 0 {
            return None;
        }
        buf[..n].copy_from_slice(&data[..n]);
        Some(n)
    }

    struct PidDrm {
        start: u64,
        /// fd count when listed (`st_size` of `/proc/PID/fd`); None: list again
        nfds: Option<i64>,
        listed_ns: u64,
        fds: Vec<i32>,
        prev: Vec<DrmPrev>,
        last_gen: Option<u32>,
    }

    /// On-demand per-PID DRM `fdinfo` scanner for `procs::Scanner`.
    ///
    /// Samples only the PIDs selected for a `P` response (targeted `p <pids>`
    /// or the top-N rows of an unfiltered `p`), caching `/proc/<pid>/fd`
    /// listings by `st_size` and deduplicating within each `scan_gen` so
    /// repeated `write_pids` calls on the same scan incur zero extra syscalls.
    pub struct ProcDrmScan {
        root: String,
        euid: Option<u32>,
        pids: HashMap<i32, PidDrm, sys::FastBuildHasher>,
        buf: Vec<u8>,
        seen_keys: Vec<u64>,
        dev_busy: Vec<(u64, f64)>,
        next_prev: Vec<DrmPrev>,
        #[cfg(test)]
        relist_calls: u64,
    }

    impl ProcDrmScan {
        pub fn new() -> Self {
            Self::new_at("/proc")
        }

        pub fn new_at(root: &str) -> Self {
            let euid = if root == "/proc" {
                // SAFETY: geteuid has no preconditions.
                let uid = unsafe { libc::geteuid() };
                (uid != 0).then_some(uid)
            } else {
                None
            };
            Self {
                root: root.to_string(),
                euid,
                pids: HashMap::default(),
                buf: vec![0; 8192],
                seen_keys: Vec::new(),
                dev_busy: Vec::new(),
                next_prev: Vec::new(),
                #[cfg(test)]
                relist_calls: 0,
            }
        }

        pub fn reset(&mut self) {
            self.pids.clear();
        }

        /// Drop entries for processes that exited or had their PID reused.
        pub fn prune(&mut self, mut is_live: impl FnMut(i32, u64) -> bool) {
            self.pids.retain(|&pid, e| is_live(pid, e.start));
        }

        #[cfg(test)]
        pub fn is_empty(&self) -> bool {
            self.pids.is_empty()
        }

        #[cfg(test)]
        pub fn relist_calls(&self) -> u64 {
            self.relist_calls
        }

        #[cfg(test)]
        pub fn set_euid_for_test(&mut self, euid: Option<u32>) {
            self.euid = euid;
        }

        /// Sample one PID at most once per `scan_gen`.
        ///
        /// Returns `Some(PidGpu)` when freshly sampled and at least one
        /// non-NVIDIA DRM client was found; returns `None` when already
        /// sampled on this `scan_gen`, when the PID has no DRM clients, or
        /// when `/proc/<pid>/fd` is unreadable.
        pub fn sample_pid_once(&mut self, pid: i32, start: u64, now_ns: u64, scan_gen: u32) -> Option<PidGpu> {
            let entry = self.pids.entry(pid).or_insert_with(|| PidDrm { start, nfds: None, listed_ns: 0, fds: Vec::new(), prev: Vec::new(), last_gen: None });
            if entry.start != start {
                entry.start = start;
                entry.nfds = None;
                entry.listed_ns = 0;
                entry.fds.clear();
                entry.prev.clear();
                entry.last_gen = None;
            }
            if entry.last_gen == Some(scan_gen) {
                return None;
            }
            entry.last_gen = Some(scan_gen);
            let Some((n, uid)) = fd_stat_at(&self.root, pid) else {
                entry.fds.clear();
                entry.prev.clear();
                return None;
            };
            if let Some(me) = self.euid
                && uid != me
            {
                entry.fds.clear();
                entry.prev.clear();
                return None;
            }
            if should_relist(n, entry.nfds, entry.listed_ns, now_ns) {
                #[cfg(test)]
                {
                    self.relist_calls += 1;
                }
                list_drm_fds_at(&self.root, pid, &mut entry.fds);
                entry.nfds = Some(n);
                entry.listed_ns = now_ns;
            }
            if entry.fds.is_empty() {
                entry.prev.clear();
                return None;
            }
            self.seen_keys.clear();
            self.next_prev.clear();
            self.dev_busy.clear();
            let mut any_client = false;
            let mut any_delta = false;
            let mut any_vram = false;
            let mut vram = 0u64;
            let mut invalidate = false;
            for &fd in &entry.fds {
                let Some(len) = read_fdinfo_at(&self.root, pid, fd, &mut self.buf) else {
                    invalidate = true;
                    continue;
                };
                let Some(c) = std::str::from_utf8(&self.buf[..len]).ok().and_then(parse_fdinfo) else {
                    invalidate = true;
                    continue;
                };
                if c.nvidia {
                    continue;
                }
                if c.key != 0 {
                    if self.seen_keys.contains(&c.key) {
                        continue;
                    }
                    self.seen_keys.push(c.key);
                }
                any_client = true;
                // Drivers without drm-client-id (c.key == 0) fall back to an
                // even key derived from fd so deltas still work per fd without
                // colliding with odd drm-client-id keys.
                let k = if c.key != 0 { c.key } else { (fd.max(0) as u64 + 1) << 1 };
                if let Some(prev) = entry.prev.iter().find(|p| p.key == k)
                    && let Some(f) = drm_busy_delta(&c, prev, now_ns)
                {
                    match self.dev_busy.iter_mut().find(|d| d.0 == c.pdev_hash) {
                        Some(d) => d.1 += f,
                        None => self.dev_busy.push((c.pdev_hash, f)),
                    }
                    any_delta = true;
                }
                self.next_prev.push(DrmPrev { key: k, busy_ns: c.busy_ns, has_busy: c.has_busy, cyc: c.cyc, n_cyc: c.n_cyc, t_ns: now_ns });
                if c.has_vram {
                    vram = vram.saturating_add(c.vram);
                    any_vram = true;
                }
            }
            if invalidate {
                entry.nfds = None;
            }
            std::mem::swap(&mut entry.prev, &mut self.next_prev);
            if !any_client {
                return None;
            }
            let gpu = any_delta.then(|| {
                let total: f64 = self.dev_busy.iter().map(|&(_, f)| (f * 100.0).clamp(0.0, 100.0)).sum();
                total as f32
            });
            Some(PidGpu { gpu, vram: any_vram.then_some(vram) })
        }
    }

    /// System-wide Qualcomm Adreno (`msm`) reading aggregated from unprivileged
    /// `/proc/<pid>/fdinfo/*` across readable DRM clients.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct MsmGpuSample {
        /// Hardware GPU busy % (`drm-engine-gpu` ns delta / wall dt), `None` on baseline or when no clients are readable.
        pub util_pct: Option<f64>,
        /// Resident GPU memory in bytes summed across deduplicated `msm` DRM clients
        /// (may overcount buffers shared across multiple readable clients).
        pub mem_bytes: Option<u64>,
        /// Number of distinct `msm` DRM clients observed.
        pub clients: usize,
    }

    /// Lightweight system-wide `msm` DRM `fdinfo` scanner for Adreno GPUs.
    ///
    /// Discovers `(pid, fd)` pairs holding `msm` DRM clients periodically
    /// (every `MSM_DISCOVER_NS` = 30 s, skipped while the GPU is suspended if
    /// targets are already known), then reads cached `fdinfo` files using
    /// reusable scratch buffers. On fast ticks (`refresh_idle = false`),
    /// targets that previously reported `0 ns` of GPU engine time are skipped
    /// until the next `medium_tick` (5 s) refresh.
    struct MsmPidCache {
        nfds: i64,
        listed_ns: u64,
        seen_gen: u32,
        msm_fds: Vec<i32>,
    }

    #[derive(Clone, Copy, Debug)]
    struct MsmTarget {
        pid: i32,
        fd: i32,
        key: u64,
        last_mem: Option<u64>,
        zero_busy: bool,
    }

    impl MsmTarget {
        fn new(pid: i32, fd: i32) -> Self {
            Self { pid, fd, key: 0, last_mem: None, zero_busy: false }
        }
    }

    pub struct MsmGpuScan {
        root: String,
        targets: Vec<MsmTarget>,
        pid_cache: HashMap<i32, MsmPidCache, sys::FastBuildHasher>,
        discover_gen: u32,
        prev: HashMap<u64, (u64, u64), sys::FastBuildHasher>,
        next_prev: HashMap<u64, (u64, u64), sys::FastBuildHasher>,
        seen_keys: Vec<u64>,
        fds_scratch: Vec<i32>,
        buf: Vec<u8>,
        last_discover_ns: u64,
        dirty_pids: HashSet<i32, sys::FastBuildHasher>,
        #[cfg(test)]
        fdinfo_reads: u64,
        #[cfg(test)]
        discover_calls: u64,
        #[cfg(test)]
        relist_calls: u64,
    }

    const MSM_DISCOVER_NS: u64 = 30_000_000_000;
    const MSM_DIRTY_MIN_NS: u64 = 5_000_000_000;

    impl MsmGpuScan {
        pub fn new() -> Self {
            Self::new_at("/proc")
        }

        pub fn new_at(root: &str) -> Self {
            Self {
                root: root.to_string(),
                targets: Vec::new(),
                pid_cache: HashMap::default(),
                discover_gen: 0,
                prev: HashMap::default(),
                next_prev: HashMap::default(),
                seen_keys: Vec::new(),
                fds_scratch: Vec::new(),
                buf: vec![0; 8192],
                last_discover_ns: 0,
                dirty_pids: HashSet::default(),
                #[cfg(test)]
                fdinfo_reads: 0,
                #[cfg(test)]
                discover_calls: 0,
                #[cfg(test)]
                relist_calls: 0,
            }
        }

        #[cfg(test)]
        pub fn fdinfo_reads(&self) -> u64 {
            self.fdinfo_reads
        }

        #[cfg(test)]
        pub fn discover_calls(&self) -> u64 {
            self.discover_calls
        }

        #[cfg(test)]
        pub fn relist_calls(&self) -> u64 {
            self.relist_calls
        }

        /// Advance stored client timestamps without reading `/proc` when the
        /// GPU was runtime-suspended for the whole interval (`d_active_ms == 0`),
        /// so the next active sample divides busy ns by the active interval
        /// rather than the entire idle span.
        pub fn advance_idle_baseline(&mut self, now_ns: u64) {
            for (_, prev_t) in self.prev.values_mut() {
                if now_ns > *prev_t {
                    *prev_t = now_ns;
                }
            }
        }

        fn inspect_pid(&mut self, pid: i32, now_ns: u64, epoch: u32, force_relist: bool, euid: Option<u32>) {
            let Some((nfds, uid)) = fd_stat_at(&self.root, pid) else { return };
            if let Some(me) = euid
                && uid != me
            {
                return;
            }
            let pid_dirty = force_relist || self.dirty_pids.contains(&pid);
            if let Some(e) = self.pid_cache.get_mut(&pid)
                && !pid_dirty
                && !should_relist(nfds, Some(e.nfds), e.listed_ns, now_ns)
            {
                e.seen_gen = epoch;
                for &fd in &e.msm_fds {
                    self.targets.push(MsmTarget::new(pid, fd));
                }
                return;
            }
            #[cfg(test)]
            {
                self.relist_calls += 1;
            }
            list_drm_fds_at(&self.root, pid, &mut self.fds_scratch);
            let mut msm_fds = self.pid_cache.remove(&pid).map_or_else(Vec::new, |mut e| {
                e.msm_fds.clear();
                e.msm_fds
            });
            self.seen_keys.clear();
            for i in 0..self.fds_scratch.len() {
                let fd = self.fds_scratch[i];
                let Some(len) = read_fdinfo_at(&self.root, pid, fd, &mut self.buf) else { continue };
                let Some(c) = std::str::from_utf8(&self.buf[..len]).ok().and_then(parse_fdinfo) else { continue };
                if !c.is_msm {
                    continue;
                }
                if c.key != 0 {
                    if self.seen_keys.contains(&c.key) {
                        continue;
                    }
                    self.seen_keys.push(c.key);
                }
                msm_fds.push(fd);
                self.targets.push(MsmTarget::new(pid, fd));
            }
            self.pid_cache.insert(pid, MsmPidCache { nfds, listed_ns: now_ns, seen_gen: epoch, msm_fds });
        }

        /// Rediscover `(pid, fd)` pairs pointing to `msm` DRM clients.
        fn discover(&mut self, now_ns: u64, force_relist: bool) {
            #[cfg(test)]
            {
                self.discover_calls += 1;
            }
            self.targets.clear();
            self.seen_keys.clear();
            self.last_discover_ns = now_ns;
            self.discover_gen = self.discover_gen.wrapping_add(1);
            let epoch = self.discover_gen;
            if self.root == "/proc" {
                // SAFETY: geteuid has no preconditions.
                let uid = unsafe { libc::geteuid() };
                let euid = (uid != 0).then_some(uid);
                if let Some(dir) = sys::ProcDir::open(c"/proc") {
                    for ent in dir {
                        if ent.pid > 0 {
                            self.inspect_pid(ent.pid, now_ns, epoch, force_relist, euid);
                        }
                    }
                }
            } else if let Ok(rd) = std::fs::read_dir(&self.root) {
                for entry in rd.flatten() {
                    let Ok(name) = entry.file_name().into_string() else { continue };
                    let Ok(pid) = name.parse::<i32>() else { continue };
                    if pid > 0 {
                        self.inspect_pid(pid, now_ns, epoch, force_relist, None);
                    }
                }
            }
            self.pid_cache.retain(|_, e| e.seen_gen == epoch);
            self.dirty_pids.clear();
        }

        /// Sample cached `msm` clients with full refresh and rediscovery allowed.
        #[cfg(test)]
        pub fn sample(&mut self, now_ns: u64, rescan: bool) -> MsmGpuSample {
            self.sample_paced(now_ns, true, true, rescan)
        }

        /// Sample cached `msm` clients with pacing:
        /// - `refresh_idle`: when `false` (fast 1 s ticks), skips re-reading
        ///   `fdinfo` for targets whose previous reading had `0 ns` of counted
        ///   GPU engine time, holding their last resident memory and baseline
        ///   until the next `refresh_idle = true` (`medium_tick`, 5 s) pass.
        /// - `allow_discover`: when `false` (GPU runtime-suspended), skips
        ///   periodic `/proc` rediscovery while `targets` is already populated.
        /// - `force_rescan`: forces rediscovery when `allow_discover` or when
        ///   `targets` is empty; otherwise rediscovery is paced to
        ///   `MSM_DISCOVER_NS` (30 s), or `MSM_DIRTY_MIN_NS` (5 s) after a
        ///   cached fd vanishes.
        pub fn sample_paced(&mut self, now_ns: u64, refresh_idle: bool, allow_discover: bool, force_rescan: bool) -> MsmGpuSample {
            let need_initial = self.last_discover_ns == 0;
            let periodic_due = now_ns.saturating_sub(self.last_discover_ns) >= MSM_DISCOVER_NS;
            let dirty_due = !self.dirty_pids.is_empty() && now_ns.saturating_sub(self.last_discover_ns) >= MSM_DIRTY_MIN_NS;
            if (need_initial || force_rescan || periodic_due || dirty_due) && (allow_discover || self.targets.is_empty()) {
                self.discover(now_ns, force_rescan);
            }
            self.seen_keys.clear();
            self.next_prev.clear();
            let mut sum_frac = 0.0f64;
            let mut any_util = false;
            let mut sum_res = 0u64;
            let mut any_mem = false;
            let mut clients = 0usize;
            for t in &mut self.targets {
                if !refresh_idle && t.zero_busy {
                    if t.key != 0 {
                        if self.seen_keys.contains(&t.key) {
                            continue;
                        }
                        self.seen_keys.push(t.key);
                    }
                    clients += 1;
                    if let Some(mem) = t.last_mem {
                        sum_res = sum_res.saturating_add(mem);
                        any_mem = true;
                    }
                    let k = if t.key != 0 { t.key } else { ((t.pid as u64) << 32) | (t.fd.max(0) as u64) };
                    if let Some(&prev) = self.prev.get(&k) {
                        self.next_prev.insert(k, prev);
                    }
                    continue;
                }
                #[cfg(test)]
                {
                    self.fdinfo_reads += 1;
                }
                let Some(len) = read_fdinfo_at(&self.root, t.pid, t.fd, &mut self.buf) else {
                    self.dirty_pids.insert(t.pid);
                    continue;
                };
                let Some(c) = std::str::from_utf8(&self.buf[..len]).ok().and_then(parse_fdinfo) else {
                    self.dirty_pids.insert(t.pid);
                    continue;
                };
                if !c.is_msm {
                    self.dirty_pids.insert(t.pid);
                    continue;
                }
                if c.key != 0 {
                    if self.seen_keys.contains(&c.key) {
                        t.key = c.key;
                        t.last_mem = None;
                        t.zero_busy = true;
                        continue;
                    }
                    self.seen_keys.push(c.key);
                }
                t.key = c.key;
                t.last_mem = c.has_vram.then_some(c.vram);
                t.zero_busy = c.has_busy && c.busy_ns == 0;
                clients += 1;
                if c.has_vram {
                    sum_res = sum_res.saturating_add(c.vram);
                    any_mem = true;
                }
                if c.has_busy {
                    let k = if c.key != 0 { c.key } else { ((t.pid as u64) << 32) | (t.fd.max(0) as u64) };
                    if let Some(&(prev_busy, prev_t)) = self.prev.get(&k)
                        && now_ns > prev_t
                    {
                        sum_frac += c.busy_ns.saturating_sub(prev_busy) as f64 / (now_ns - prev_t) as f64;
                        any_util = true;
                    }
                    self.next_prev.insert(k, (c.busy_ns, now_ns));
                }
            }
            std::mem::swap(&mut self.prev, &mut self.next_prev);
            // Approximate aggregate of `drm-resident-memory` across unique readable
            // clients (exact for a single client; may overcount buffers shared across
            // multiple readable clients when authoritative `dri/<msm>/gem` via
            // `bedside-read` is unavailable).
            MsmGpuSample { util_pct: any_util.then(|| (sum_frac * 100.0).clamp(0.0, 100.0)), mem_bytes: any_mem.then_some(sum_res), clients }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMDGPU: &str = "pos:\t0\nflags:\t02100002\nmnt_id:\t39\nino:\t556\ndrm-driver:\tamdgpu\ndrm-client-id:\t37\ndrm-pdev:\t0000:03:00.0\npasid:\t37\n\
drm-total-cpu:\t0\ndrm-resident-cpu:\t0\ndrm-total-gtt:\t21332 KiB\ndrm-resident-gtt:\t21332 KiB\ndrm-total-vram:\t209236 KiB\ndrm-shared-vram:\t0\n\
drm-resident-vram:\t209236 KiB\ndrm-purgeable-vram:\t0\ndrm-total-gds:\t0\ndrm-memory-vram:\t209236 KiB\ndrm-memory-gtt: \t21332 KiB\ndrm-memory-cpu: \t0 KiB\n\
amd-evicted-vram:\t0 KiB\namd-requested-vram:\t209236 KiB\ndrm-engine-gfx:\t1000 ns\ndrm-engine-compute:\t2881347726 ns\ndrm-engine-dec:\t5000 ns\ndrm-engine-enc:\t7000 ns\n";

    // older amdgpu (before drm-total-*/drm-resident-*)
    const AMDGPU_OLD: &str =
        "drm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\ndrm-client-id:\t5\ndrm-memory-vram:\t1024 KiB\ndrm-memory-gtt: \t2048 KiB\ndrm-engine-gfx:\t300 ns\n";

    const I915: &str = "pos:\t0\nflags:\t02100002\ndrm-driver:\ti915\ndrm-client-id:\t7\ndrm-pdev:\t0000:00:02.0\ndrm-total-system0:\t12 MiB\n\
drm-resident-system0:\t12 MiB\ndrm-total-local0:\t4 MiB\ndrm-resident-local0:\t3 MiB\ndrm-engine-render:\t9288864723 ns\ndrm-engine-copy:\t2035071108 ns\n\
drm-engine-video:\t0 ns\ndrm-engine-capacity-video:\t2\ndrm-engine-video-enhance:\t0 ns\ndrm-engine-compute:\t400 ns\ndrm-engine-capacity-compute:\t4\n";

    const I915_IGPU: &str = "drm-driver:\ti915\ndrm-client-id:\t8\ndrm-pdev:\t0000:00:02.0\ndrm-total-system0:\t12 MiB\n\
drm-resident-system0:\t12 MiB\ndrm-engine-render:\t5000 ns\n";

    const XE: &str = "drm-driver:\txe\ndrm-client-id:\t4\ndrm-pdev:\t0000:03:00.0\ndrm-total-system:\t0\ndrm-total-gtt:\t8 MiB\ndrm-total-vram0:\t23992 KiB\n\
drm-resident-vram0:\t23992 KiB\ndrm-cycles-rcs:\t28257900\ndrm-total-cycles-rcs:\t7655183225\ndrm-cycles-bcs:\t0\ndrm-total-cycles-bcs:\t7655183225\n\
drm-cycles-vcs:\t100\ndrm-total-cycles-vcs:\t7655183225\ndrm-engine-capacity-vcs:\t2\ndrm-cycles-ccs:\t0\ndrm-total-cycles-ccs:\t7655183225\n";

    #[test]
    fn fdinfo_amdgpu() {
        let c = parse_fdinfo(AMDGPU).unwrap();
        // gfx + compute; dec/enc are not compute or render work
        assert_eq!(c.busy_ns, 2881347726 + 1000);
        assert!(c.has_busy);
        assert_eq!(c.vram, 209236 << 10);
        assert!(c.has_vram);
        assert!(!c.nvidia && c.key != 0 && c.n_cyc == 0);
        let o = parse_fdinfo(AMDGPU_OLD).unwrap();
        assert_eq!((o.busy_ns, o.has_busy, o.vram, o.has_vram), (300, true, 1 << 20, true));
        assert_ne!(o.key, c.key);
    }

    #[test]
    fn fdinfo_i915_and_xe() {
        let c = parse_fdinfo(I915).unwrap();
        // render + compute/4 (capacity after the engine line); copy and video not counted
        assert_eq!(c.busy_ns, 9288864723 + 100);
        assert!(c.has_busy);
        assert_eq!((c.vram, c.has_vram), (3 << 20, true));
        let igpu = parse_fdinfo(I915_IGPU).unwrap();
        assert_eq!((igpu.busy_ns, igpu.has_busy, igpu.vram, igpu.has_vram), (5000, true, 0, false));
        let x = parse_fdinfo(XE).unwrap();
        assert_eq!(x.busy_ns, 0);
        assert!(x.has_busy);
        assert_eq!(x.n_cyc, 2, "rcs and ccs, not bcs/vcs");
        assert_eq!((x.cyc[0].1, x.cyc[0].2), (28257900, 7655183225));
        assert_eq!((x.vram, x.has_vram), (23992 << 10, true));
    }

    #[test]
    fn fdinfo_vram_only_has_no_busy_counter_and_yields_no_delta() {
        // Valid DRM fdinfo with VRAM but no engine or cycle accounting.
        let vram_only = "drm-driver:\tamdgpu\ndrm-client-id:\t11\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t128 MiB\n";
        let c = parse_fdinfo(vram_only).unwrap();
        assert_eq!((c.has_busy, c.has_vram, c.vram), (false, true, 128 << 20));
        let prev = DrmPrev { key: c.key, busy_ns: c.busy_ns, has_busy: c.has_busy, cyc: c.cyc, n_cyc: c.n_cyc, t_ns: 1_000_000_000 };
        assert_eq!(drm_busy_delta(&c, &prev, 3_000_000_000), None);

        // Non-counted engine alone, capacity alone, or unpaired cycles do not count as usable busy counters.
        let dec_only = "drm-driver:\tamdgpu\ndrm-client-id:\t12\ndrm-resident-vram:\t64 MiB\ndrm-engine-dec:\t5000 ns\n";
        assert!(!parse_fdinfo(dec_only).unwrap().has_busy);
        let cap_only = "drm-driver:\txe\ndrm-client-id:\t13\ndrm-resident-vram0:\t64 MiB\ndrm-engine-capacity-rcs:\t1\n";
        assert!(!parse_fdinfo(cap_only).unwrap().has_busy);
        let unpaired_cyc = "drm-driver:\txe\ndrm-client-id:\t14\ndrm-resident-vram0:\t64 MiB\ndrm-cycles-rcs:\t100\n";
        assert!(!parse_fdinfo(unpaired_cyc).unwrap().has_busy);

        // Explicit zero engine counter IS a usable busy counter (idle -> 0.0 delta).
        let idle_eng = "drm-driver:\tamdgpu\ndrm-client-id:\t15\ndrm-resident-vram:\t64 MiB\ndrm-engine-gfx:\t0 ns\n";
        let idle = parse_fdinfo(idle_eng).unwrap();
        assert!(idle.has_busy);
        let prev_idle = DrmPrev { key: idle.key, busy_ns: 0, has_busy: true, cyc: idle.cyc, n_cyc: 0, t_ns: 1_000_000_000 };
        assert_eq!(drm_busy_delta(&idle, &prev_idle, 3_000_000_000), Some(0.0));
    }

    #[test]
    fn should_relist_applies_periodic_timeout_to_nonzero_fd_counts() {
        let t0 = 10_000_000_000u64;
        let timeout_ns = RELIST_S * 1_000_000_000;
        // Uncached / invalidated always relists.
        assert!(should_relist(12, None, t0, t0));
        // Changed count relists immediately.
        assert!(should_relist(13, Some(12), t0, t0 + 1));
        // Unchanged nonzero count stays cached before RELIST_S, then relists at RELIST_S.
        assert!(!should_relist(12, Some(12), t0, t0 + timeout_ns - 1));
        assert!(should_relist(12, Some(12), t0, t0 + timeout_ns));
        // Unchanged zero count also follows RELIST_S.
        assert!(!should_relist(0, Some(0), t0, t0 + timeout_ns - 1));
        assert!(should_relist(0, Some(0), t0, t0 + timeout_ns));
    }

    #[test]
    fn should_relist_avoids_60s_collision_and_throttles_high_fd_churn() {
        const { assert!(RELIST_S > 60) };
        let sec = 1_000_000_000u64;
        let t0 = 10 * sec;
        // Default top_procs 60 s interval hits cache for unchanged processes.
        assert!(!should_relist(50_000, Some(50_000), t0, t0 + 60 * sec));
        assert!(!should_relist(50_000, Some(50_000), t0, t0 + 240 * sec));
        assert!(should_relist(50_000, Some(50_000), t0, t0 + RELIST_S * sec));

        // Low-FD (<= HIGH_FD_THRESHOLD) relists immediately on st_size change.
        assert!(should_relist(HIGH_FD_THRESHOLD, Some(HIGH_FD_THRESHOLD - 1), t0, t0 + 1));

        // Mid-high-FD (> HIGH_FD_THRESHOLD, <= VERY_HIGH_FD_THRESHOLD) enforces HIGH_FD_COOLDOWN_S.
        assert!(!should_relist(HIGH_FD_THRESHOLD + 1, Some(HIGH_FD_THRESHOLD), t0, t0 + 2 * sec));
        assert!(!should_relist(HIGH_FD_THRESHOLD + 1, Some(HIGH_FD_THRESHOLD), t0, t0 + (HIGH_FD_COOLDOWN_S - 1) * sec));
        assert!(should_relist(HIGH_FD_THRESHOLD + 1, Some(HIGH_FD_THRESHOLD), t0, t0 + HIGH_FD_COOLDOWN_S * sec));

        // Very-high-FD (> VERY_HIGH_FD_THRESHOLD) enforces VERY_HIGH_FD_COOLDOWN_S (> 60 s).
        const { assert!(VERY_HIGH_FD_COOLDOWN_S > 60) };
        assert!(!should_relist(50_001, Some(50_000), t0, t0 + 2 * sec));
        assert!(!should_relist(50_001, Some(50_000), t0, t0 + 60 * sec));
        assert!(!should_relist(50_001, Some(50_000), t0, t0 + (VERY_HIGH_FD_COOLDOWN_S - 1) * sec));
        assert!(should_relist(50_001, Some(50_000), t0, t0 + VERY_HIGH_FD_COOLDOWN_S * sec));

        // Uncached / invalidated high-FD process still relists immediately.
        assert!(should_relist(50_000, None, t0, t0));
    }

    #[test]
    fn fdinfo_not_drm_and_nvidia() {
        assert_eq!(parse_fdinfo("pos:\t0\nflags:\t02\nmnt_id:\t15\nino:\t1\n"), None);
        assert_eq!(parse_fdinfo(""), None);
        let n = parse_fdinfo("drm-driver:\tnvidia-drm\ndrm-client-id:\t1\n").unwrap();
        assert!(n.nvidia);
        // no client id: no key (not deduplicated)
        assert_eq!(parse_fdinfo("drm-driver:\tv3d\ndrm-engine-render:\t5 ns\n").unwrap().key, 0);
    }

    #[test]
    fn fdinfo_msm_adreno_parses_engine_and_memory() {
        let msm = "pos:\t0\nflags:\t02100002\ndrm-driver:\tmsm\ndrm-client-id:\t36\n\
drm-engine-gpu:\t192904927 ns\ndrm-cycles-gpu:\t73196750\ndrm-maxfreq-gpu:\t1700000000 Hz\n\
drm-total-memory:\t126800 KiB\ndrm-shared-memory:\t37632 KiB\ndrm-resident-memory:\t126800 KiB\n";
        let c = parse_fdinfo(msm).unwrap();
        assert!(c.is_msm);
        assert!(!c.nvidia);
        assert!(c.has_busy);
        assert_eq!(c.busy_ns, 192_904_927);
        assert!(c.has_vram);
        assert_eq!(c.vram, 126_800 << 10);
        assert_ne!(c.key, 0);
    }

    #[cfg(target_os = "linux")]
    fn add_drm_fd(root: &std::path::Path, pid: &str, fd: &str, dev: &str, fdinfo: &str) {
        let pdir = root.join(pid);
        std::fs::create_dir_all(pdir.join("fd")).unwrap();
        std::fs::create_dir_all(pdir.join("fdinfo")).unwrap();
        let link = pdir.join(format!("fd/{fd}"));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(dev, link).unwrap();
        std::fs::write(pdir.join(format!("fdinfo/{fd}")), fdinfo).unwrap();
    }

    #[test]
    fn nvml_device_aggregation_dedupes_single_gpu_and_sums_multi_gpu() {
        let mut out: HashMap<i32, PidGpu, sys::FastBuildHasher> = HashMap::default();
        // GPU 0:
        // - PID 100: compute + graphics (same 4 GiB VRAM reported twice) + 2 util samples (40%, 60%)
        // - PID 200: idle model holding 8 GiB VRAM, no util samples -> synthesized 0.0%
        // - PID 300: WDDM unavailable VRAM (u64::MAX), 25% SM util + sentinel sample -> 25.0%
        // - PID 400: holds context with 2 GiB VRAM, ONLY sentinel SM samples (> 100) -> gpu stays None
        let p0 = [
            ProcessInfo { pid: 100, used_gpu_memory: 4 << 30, ..Default::default() },
            ProcessInfo { pid: 100, used_gpu_memory: 4 << 30, ..Default::default() },
            ProcessInfo { pid: 200, used_gpu_memory: 8 << 30, ..Default::default() },
            ProcessInfo { pid: 300, used_gpu_memory: u64::MAX, ..Default::default() },
            ProcessInfo { pid: 400, used_gpu_memory: 2 << 30, ..Default::default() },
            ProcessInfo { pid: 0, used_gpu_memory: 1 << 20, ..Default::default() },
        ];
        let u0 = [
            ProcessUtil { pid: 100, timestamp: 10, sm_util: 40, ..Default::default() },
            ProcessUtil { pid: 100, timestamp: 20, sm_util: 60, ..Default::default() },
            ProcessUtil { pid: 300, timestamp: 20, sm_util: 25, ..Default::default() },
            ProcessUtil { pid: 300, timestamp: 25, sm_util: u32::MAX, ..Default::default() }, // sentinel ignored; valid sample kept
            ProcessUtil { pid: 400, timestamp: 20, sm_util: u32::MAX, ..Default::default() }, // all samples rejected
            ProcessUtil { pid: 400, timestamp: 25, sm_util: 101, ..Default::default() },
        ];
        accumulate_nvml_device(&p0, &u0, true, true, &mut out);
        // GPU 1:
        // - PID 100 also uses 6 GiB VRAM and 80% SM on GPU 1
        let p1 = [ProcessInfo { pid: 100, used_gpu_memory: 6 << 30, ..Default::default() }];
        let u1 = [ProcessUtil { pid: 100, timestamp: 20, sm_util: 80, ..Default::default() }];
        accumulate_nvml_device(&p1, &u1, true, true, &mut out);

        assert_eq!(out.get(&100), Some(&PidGpu { gpu: Some(130.0), vram: Some(10 << 30) }));
        assert_eq!(out.get(&200), Some(&PidGpu { gpu: Some(0.0), vram: Some(8 << 30) }));
        assert_eq!(out.get(&300), Some(&PidGpu { gpu: Some(25.0), vram: None }));
        assert_eq!(out.get(&400), Some(&PidGpu { gpu: None, vram: Some(2 << 30) }));
        assert!(!out.contains_key(&0));

        // Cold scan (emit_util = false): VRAM populated immediately, GPU % stays None
        out.clear();
        accumulate_nvml_device(&p0, &u0, false, true, &mut out);
        assert_eq!(out.get(&100), Some(&PidGpu { gpu: None, vram: Some(4 << 30) }));
        assert_eq!(out.get(&200), Some(&PidGpu { gpu: None, vram: Some(8 << 30) }));
        assert_eq!(out.get(&300), None);

        // Unsupported putil: idle GPU process does not falsely claim 0.0%
        out.clear();
        accumulate_nvml_device(&p0, &[], true, false, &mut out);
        assert_eq!(out.get(&200), Some(&PidGpu { gpu: None, vram: Some(8 << 30) }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_drm_scan_reads_fake_proc_dedupes_and_caches_per_gen() {
        let root = crate::store::TmpDir::new("procgpu-drm");
        let pdir = root.0.join("100");
        // Two fds pointing to the same DRM client (deduped) plus one non-DRM fd
        let fdinfo_t1 = "drm-driver:\tamdgpu\ndrm-client-id:\t9\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t256 MiB\ndrm-engine-compute:\t1000000000 ns\n";
        add_drm_fd(&root.0, "100", "3", "/dev/dri/renderD128", fdinfo_t1);
        add_drm_fd(&root.0, "100", "4", "/dev/dri/renderD128", fdinfo_t1);
        std::os::unix::fs::symlink("/dev/null", pdir.join("fd/5")).unwrap();

        let mut drm = ProcDrmScan::new_at(root.0.to_str().unwrap());
        // First scan (gen 1): baseline only for busy %, VRAM immediate (not doubled!)
        let g1 = drm.sample_pid_once(100, 77, 1_000_000_000, 1).unwrap();
        assert_eq!(g1, PidGpu { gpu: None, vram: Some(256 << 20) });
        // Same scan_gen: returns None (already sampled & merged)
        assert_eq!(drm.sample_pid_once(100, 77, 1_500_000_000, 1), None);

        // Second scan (gen 2, +2.0 s): +1.0 s busy -> 50.0%, VRAM grows to 512 MiB
        let fdinfo_t2 = "drm-driver:\tamdgpu\ndrm-client-id:\t9\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t512 MiB\ndrm-engine-compute:\t2000000000 ns\n";
        std::fs::write(pdir.join("fdinfo/3"), fdinfo_t2).unwrap();
        std::fs::write(pdir.join("fdinfo/4"), fdinfo_t2).unwrap();
        let g2 = drm.sample_pid_once(100, 77, 3_000_000_000, 2).unwrap();
        assert_eq!(g2, PidGpu { gpu: Some(50.0), vram: Some(512 << 20) });

        // PID reused (different start time): resets baseline instead of computing bogus delta
        let g3 = drm.sample_pid_once(100, 88, 5_000_000_000, 3).unwrap();
        assert_eq!(g3, PidGpu { gpu: None, vram: Some(512 << 20) });

        // Pruning drops exited PIDs
        drm.prune(|_, _| false);
        assert!(drm.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_drm_scan_vram_only_fdinfo_keeps_gpu_none() {
        let root = crate::store::TmpDir::new("procgpu-drm-vram-only");
        let pdir = root.0.join("200");
        add_drm_fd(
            &root.0,
            "200",
            "3",
            "/dev/dri/renderD128",
            "drm-driver:\tamdgpu\ndrm-client-id:\t4\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t128 MiB\n",
        );

        let mut drm = ProcDrmScan::new_at(root.0.to_str().unwrap());
        assert_eq!(drm.sample_pid_once(200, 11, 1_000_000_000, 1), Some(PidGpu { gpu: None, vram: Some(128 << 20) }));
        // Even after time elapses, missing busy counters must keep gpu == None while updating VRAM.
        std::fs::write(pdir.join("fdinfo/3"), "drm-driver:\tamdgpu\ndrm-client-id:\t4\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t256 MiB\n").unwrap();
        assert_eq!(drm.sample_pid_once(200, 11, 3_000_000_000, 2), Some(PidGpu { gpu: None, vram: Some(256 << 20) }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_drm_scan_relists_after_timeout_when_fd_count_unchanged_and_nonzero() {
        let root = crate::store::TmpDir::new("procgpu-drm-relist");
        let root_s = root.0.to_str().unwrap();
        let pdir = root.0.join("300");
        std::fs::create_dir_all(pdir.join("fd")).unwrap();
        std::fs::create_dir_all(pdir.join("fdinfo")).unwrap();
        std::os::unix::fs::symlink("/dev/null", pdir.join("fd/3")).unwrap();

        let n_before = linux::fd_count_at(root_s, 300).unwrap();
        assert!(n_before > 0, "expected nonzero directory st_size");

        let mut drm = ProcDrmScan::new_at(root_s);
        let t0 = 1_000_000_000u64;
        assert_eq!(drm.sample_pid_once(300, 22, t0, 1), None);

        // Replace ordinary fd 3 with a DRM fd without changing the fd count.
        add_drm_fd(&root.0, "300", "3", "/dev/dri/renderD128", "drm-driver:\tamdgpu\ndrm-client-id:\t7\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t64 MiB\n");
        assert_eq!(linux::fd_count_at(root_s, 300), Some(n_before));

        // Before RELIST_S elapses, the cached empty DRM fd list is reused.
        assert_eq!(drm.sample_pid_once(300, 22, t0 + (RELIST_S - 1) * 1_000_000_000, 2), None);
        // Once RELIST_S elapses, the fd table is re-listed even though st_size is nonzero and unchanged.
        assert_eq!(drm.sample_pid_once(300, 22, t0 + RELIST_S * 1_000_000_000, 3), Some(PidGpu { gpu: None, vram: Some(64 << 20) }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_msm_gpu_scan_discovers_dedupes_reuses_cache_and_prunes_exited() {
        let root = crate::store::TmpDir::new("procgpu-msm-scan");
        let p1 = root.0.join("100");
        let p2 = root.0.join("200");
        // PID 100: two fds referencing the same msm client (deduped) plus a non-DRM fd.
        let msm1_t0 = "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t64 MiB\ndrm-engine-gpu:\t1000000000 ns\n";
        add_drm_fd(&root.0, "100", "3", "/dev/dri/renderD128", msm1_t0);
        add_drm_fd(&root.0, "100", "4", "/dev/dri/renderD128", msm1_t0);
        std::os::unix::fs::symlink("/dev/null", p1.join("fd/5")).unwrap();
        // PID 200: distinct msm client.
        let msm2_t0 = "drm-driver:\tmsm\ndrm-client-id:\t20\ndrm-resident-memory:\t32 MiB\ndrm-engine-gpu:\t2000000000 ns\n";
        add_drm_fd(&root.0, "200", "6", "/dev/dri/renderD128", msm2_t0);
        // PID 300: non-msm DRM client (must be ignored by MsmGpuScan).
        add_drm_fd(
            &root.0,
            "300",
            "7",
            "/dev/dri/renderD129",
            "drm-driver:\tamdgpu\ndrm-client-id:\t30\ndrm-resident-vram:\t128 MiB\ndrm-engine-gfx:\t500000000 ns\n",
        );

        let mut scan = linux::MsmGpuScan::new_at(root.0.to_str().unwrap());
        let t0 = 10_000_000_000u64;
        let s0 = scan.sample(t0, false);
        assert_eq!(s0.clients, 2);
        assert_eq!(s0.mem_bytes, Some((64 + 32) << 20));
        assert_eq!(s0.util_pct, None);

        // +2.0 s: PID 100 advances +0.5 s (25%), PID 200 advances +0.25 s (12.5%) -> 37.5%.
        let msm1_t1 = "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t80 MiB\ndrm-engine-gpu:\t1500000000 ns\n";
        let msm2_t1 = "drm-driver:\tmsm\ndrm-client-id:\t20\ndrm-resident-memory:\t40 MiB\ndrm-engine-gpu:\t2250000000 ns\n";
        std::fs::write(p1.join("fdinfo/3"), msm1_t1).unwrap();
        std::fs::write(p1.join("fdinfo/4"), msm1_t1).unwrap();
        std::fs::write(p2.join("fdinfo/6"), msm2_t1).unwrap();
        let t1 = t0 + 2_000_000_000;
        let s1 = scan.sample(t1, false);
        assert_eq!(s1.clients, 2);
        assert_eq!(s1.mem_bytes, Some((80 + 40) << 20));
        assert!((s1.util_pct.unwrap() - 37.5).abs() < 1e-6, "got {:?}", s1.util_pct);

        // PID 200 exits -> cached fd read marks dirty; rescan prunes exited PID cleanly.
        std::fs::remove_dir_all(&p2).unwrap();
        let t2 = t1 + 1_000_000_000;
        let s2 = scan.sample(t2, false);
        assert_eq!(s2.clients, 1);
        assert_eq!(s2.mem_bytes, Some(80 << 20));

        // After MSM_DIRTY_MIN_NS elapses, sample() auto-rediscovers and drops PID 200.
        let msm1_t3 = "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t96 MiB\ndrm-engine-gpu:\t2500000000 ns\n";
        std::fs::write(p1.join("fdinfo/3"), msm1_t3).unwrap();
        std::fs::write(p1.join("fdinfo/4"), msm1_t3).unwrap();
        let t3 = t2 + 5_000_000_000;
        let s3 = scan.sample(t3, false);
        assert_eq!(s3.clients, 1);
        assert_eq!(s3.mem_bytes, Some(96 << 20));
        assert!((s3.util_pct.unwrap() - 20.0).abs() < 1e-6, "got {:?}", s3.util_pct);

        // Single readable client with shared memory must not under-report its resident bytes.
        let one = crate::store::TmpDir::new("procgpu-msm-one");
        add_drm_fd(
            &one.0,
            "300",
            "3",
            "/dev/dri/renderD128",
            "drm-driver:\tmsm\ndrm-client-id:\t9\ndrm-engine-gpu:\t0 ns\ndrm-resident-memory:\t100 MiB\ndrm-shared-memory:\t40 MiB\n",
        );
        let mut scan_one = linux::MsmGpuScan::new_at(one.0.to_str().unwrap());
        let so = scan_one.sample(1_000_000_000, true);
        assert_eq!(so.clients, 1);
        assert_eq!(so.mem_bytes, Some(100 << 20));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_msm_gpu_scan_skips_zero_ns_clients_on_fast_ticks_and_paces_discovery() {
        let root = crate::store::TmpDir::new("procgpu-msm-paced");
        let p1 = root.0.join("100");
        let p2 = root.0.join("200");
        add_drm_fd(
            &root.0,
            "100",
            "3",
            "/dev/dri/renderD128",
            "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t64 MiB\ndrm-engine-gpu:\t1000000000 ns\n",
        );
        add_drm_fd(&root.0, "200", "4", "/dev/dri/renderD128", "drm-driver:\tmsm\ndrm-client-id:\t20\ndrm-resident-memory:\t32 MiB\ndrm-engine-gpu:\t0 ns\n");

        let mut scan = linux::MsmGpuScan::new_at(root.0.to_str().unwrap());
        let t0 = 10_000_000_000u64;
        let s0 = scan.sample_paced(t0, true, true, false);
        assert_eq!(scan.discover_calls(), 1);
        assert_eq!(scan.fdinfo_reads(), 2);
        assert_eq!(s0.clients, 2);
        assert_eq!(s0.mem_bytes, Some((64 + 32) << 20));

        // Fast tick (+1 s): active PID 100 advances +200 ms & 70 MiB; idle 0-ns PID 200
        // changes on disk to 40 MiB / 100 ms, proving its fdinfo is skipped on fast ticks
        // while its cached 32 MiB resident memory is held.
        std::fs::write(p1.join("fdinfo/3"), "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t70 MiB\ndrm-engine-gpu:\t1200000000 ns\n").unwrap();
        std::fs::write(p2.join("fdinfo/4"), "drm-driver:\tmsm\ndrm-client-id:\t20\ndrm-resident-memory:\t40 MiB\ndrm-engine-gpu:\t100000000 ns\n").unwrap();
        let t1 = t0 + 1_000_000_000;
        let s1 = scan.sample_paced(t1, false, true, false);
        assert_eq!(scan.discover_calls(), 1);
        assert_eq!(scan.fdinfo_reads(), 3, "only the active non-zero client should be read on fast ticks");
        assert_eq!(s1.clients, 2);
        assert_eq!(s1.mem_bytes, Some((70 + 32) << 20));
        assert!((s1.util_pct.unwrap() - 20.0).abs() < 1e-6, "got {:?}", s1.util_pct);

        // Medium tick (+5 s from t0): refreshes 0-ns clients, catching PID 200's 100 ms / 5 s = 2.0%.
        let t5 = t0 + 5_000_000_000;
        let s5 = scan.sample_paced(t5, true, true, false);
        assert_eq!(scan.fdinfo_reads(), 5);
        assert_eq!(s5.mem_bytes, Some((70 + 40) << 20));
        assert!((s5.util_pct.unwrap() - 2.0).abs() < 1e-6, "got {:?}", s5.util_pct);

        // Next fast tick (+6 s from t0): PID 200 is now non-zero, so both clients are read.
        let t6 = t0 + 6_000_000_000;
        let _ = scan.sample_paced(t6, false, true, false);
        assert_eq!(scan.fdinfo_reads(), 7);

        // Discovery is paced to 30 s (not 10 s) and skipped while GPU is suspended if targets exist.
        let _ = scan.sample_paced(t0 + 10_000_000_000, false, true, false);
        assert_eq!(scan.discover_calls(), 1, "10 s must not trigger periodic discovery");
        let _ = scan.sample_paced(t0 + 30_000_000_000, true, false, false);
        assert_eq!(scan.discover_calls(), 1, "suspended GPU skips periodic discovery when targets exist");
        let _ = scan.sample_paced(t0 + 30_000_000_000, true, true, false);
        assert_eq!(scan.discover_calls(), 2, "active GPU runs periodic discovery at 30 s");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_msm_gpu_scan_advance_idle_baseline_preserves_exact_wake_util() {
        let root = crate::store::TmpDir::new("procgpu-msm-idle-base");
        let p1 = root.0.join("100");
        add_drm_fd(
            &root.0,
            "100",
            "3",
            "/dev/dri/renderD128",
            "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t64 MiB\ndrm-engine-gpu:\t1000000000 ns\n",
        );
        let mut scan = linux::MsmGpuScan::new_at(root.0.to_str().unwrap());
        let t0 = 10_000_000_000u64;
        let _ = scan.sample_paced(t0, true, true, false);
        let reads_before = scan.fdinfo_reads();
        for step in 1..=4 {
            scan.advance_idle_baseline(t0 + step * 1_000_000_000);
        }
        assert_eq!(scan.fdinfo_reads(), reads_before);
        // GPU wakes in the 5th second and does 500 ms of work.
        std::fs::write(p1.join("fdinfo/3"), "drm-driver:\tmsm\ndrm-client-id:\t10\ndrm-resident-memory:\t64 MiB\ndrm-engine-gpu:\t1500000000 ns\n").unwrap();
        let s = scan.sample_paced(t0 + 5_000_000_000, false, true, false);
        assert!((s.util_pct.unwrap() - 50.0).abs() < 1e-6, "expected 50%, got {:?}", s.util_pct);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_drm_scan_reuses_scratch_without_cross_pid_or_gen_leak() {
        let root = crate::store::TmpDir::new("procgpu-drm-scratch");
        let p1 = root.0.join("101");
        let p2 = root.0.join("102");
        // PID 101: two distinct GPUs + one duplicate fd on GPU 0.
        let d0_t0 = "drm-driver:\tamdgpu\ndrm-client-id:\t1\ndrm-pdev:\t0000:01:00.0\ndrm-resident-vram:\t100 MiB\ndrm-engine-gfx:\t1000000000 ns\n";
        let d1_t0 = "drm-driver:\tamdgpu\ndrm-client-id:\t2\ndrm-pdev:\t0000:02:00.0\ndrm-resident-vram:\t200 MiB\ndrm-engine-gfx:\t2000000000 ns\n";
        add_drm_fd(&root.0, "101", "3", "/dev/dri/renderD128", d0_t0);
        add_drm_fd(&root.0, "101", "4", "/dev/dri/renderD128", d0_t0);
        add_drm_fd(&root.0, "101", "5", "/dev/dri/renderD129", d1_t0);

        // PID 102: single i915 device reusing client id 1 on a different pdev.
        let p2_t0 = "drm-driver:\ti915\ndrm-client-id:\t1\ndrm-pdev:\t0000:00:02.0\ndrm-resident-local0:\t50 MiB\ndrm-engine-render:\t500000000 ns\n";
        add_drm_fd(&root.0, "102", "3", "/dev/dri/renderD128", p2_t0);

        let mut drm = ProcDrmScan::new_at(root.0.to_str().unwrap());
        let t0 = 1_000_000_000u64;
        assert_eq!(drm.sample_pid_once(101, 1, t0, 1), Some(PidGpu { gpu: None, vram: Some(300 << 20) }));
        assert_eq!(drm.sample_pid_once(102, 2, t0, 1), Some(PidGpu { gpu: None, vram: Some(50 << 20) }));

        // +1.0 s: PID 101 has 40% on GPU0 and 60% on GPU1 (100% total); PID 102 has 25%.
        let d0_t1 = "drm-driver:\tamdgpu\ndrm-client-id:\t1\ndrm-pdev:\t0000:01:00.0\ndrm-resident-vram:\t100 MiB\ndrm-engine-gfx:\t1400000000 ns\n";
        let d1_t1 = "drm-driver:\tamdgpu\ndrm-client-id:\t2\ndrm-pdev:\t0000:02:00.0\ndrm-resident-vram:\t200 MiB\ndrm-engine-gfx:\t2600000000 ns\n";
        let p2_t1 = "drm-driver:\ti915\ndrm-client-id:\t1\ndrm-pdev:\t0000:00:02.0\ndrm-resident-local0:\t75 MiB\ndrm-engine-render:\t750000000 ns\n";
        std::fs::write(p1.join("fdinfo/3"), d0_t1).unwrap();
        std::fs::write(p1.join("fdinfo/4"), d0_t1).unwrap();
        std::fs::write(p1.join("fdinfo/5"), d1_t1).unwrap();
        std::fs::write(p2.join("fdinfo/3"), p2_t1).unwrap();

        let t1 = t0 + 1_000_000_000;
        let g1 = drm.sample_pid_once(101, 1, t1, 2).unwrap();
        assert_eq!(g1.vram, Some(300 << 20));
        assert!((g1.gpu.unwrap() - 100.0).abs() < 1e-6, "got {:?}", g1.gpu);
        let g2 = drm.sample_pid_once(102, 2, t1, 2).unwrap();
        assert_eq!(g2.vram, Some(75 << 20));
        assert!((g2.gpu.unwrap() - 25.0).abs() < 1e-6, "got {:?}", g2.gpu);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_drm_scan_caches_60s_snapshots_filters_euid_and_relists_on_closed_drm_fd() {
        let root = crate::store::TmpDir::new("procgpu-drm-policy");
        let sec = 1_000_000_000u64;
        let t0 = 10 * sec;
        let info = "drm-driver:\tamdgpu\ndrm-client-id:\t5\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t64 MiB\n";
        add_drm_fd(&root.0, "100", "3", "/dev/dri/renderD128", info);
        std::fs::create_dir_all(root.0.join("200/fd")).unwrap();
        std::os::unix::fs::symlink("/dev/null", root.0.join("200/fd/0")).unwrap();

        let mut drm = ProcDrmScan::new_at(root.0.to_str().unwrap());
        assert_eq!(drm.sample_pid_once(100, 1, t0, 1), Some(PidGpu { gpu: None, vram: Some(64 << 20) }));
        assert_eq!(drm.sample_pid_once(200, 2, t0, 1), None);
        assert_eq!(drm.relist_calls(), 2);

        // Default 60 s top_procs snapshots hit cache (0 extra relists until RELIST_S).
        for step in 1..=4u64 {
            let t = t0 + step * 60 * sec;
            let scan_gen = 1 + step as u32;
            assert_eq!(drm.sample_pid_once(100, 1, t, scan_gen), Some(PidGpu { gpu: None, vram: Some(64 << 20) }));
            assert_eq!(drm.sample_pid_once(200, 2, t, scan_gen), None);
        }
        assert_eq!(drm.relist_calls(), 2, "60 s snapshots must hit cache instead of relisting");

        // Closing PID 100's known DRM fd invalidates its cache and triggers immediate relist on next scan.
        std::fs::remove_file(root.0.join("100/fd/3")).unwrap();
        std::fs::remove_file(root.0.join("100/fdinfo/3")).unwrap();
        let new_info = "drm-driver:\tamdgpu\ndrm-client-id:\t6\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t128 MiB\n";
        add_drm_fd(&root.0, "100", "9", "/dev/dri/renderD128", new_info);
        // First scan after fd 3 vanishes detects the missing fd and clears entry.nfds.
        assert_eq!(drm.sample_pid_once(100, 1, t0 + 241 * sec, 6), None);
        // Very next scan immediately relists PID 100 and picks up replacement fd 9.
        assert_eq!(drm.sample_pid_once(100, 1, t0 + 242 * sec, 7), Some(PidGpu { gpu: None, vram: Some(128 << 20) }));
        assert_eq!(drm.relist_calls(), 3);

        // Brand-new PID 300 is scanned immediately on first sight.
        add_drm_fd(&root.0, "300", "3", "/dev/dri/renderD128", info);
        assert_eq!(drm.sample_pid_once(300, 3, t0 + 242 * sec, 7), Some(PidGpu { gpu: None, vram: Some(64 << 20) }));
        assert_eq!(drm.relist_calls(), 4);

        // Mismatched euid skips opendir without relisting.
        add_drm_fd(&root.0, "400", "3", "/dev/dri/renderD128", info);
        let (_, dir_uid) = linux::fd_stat_at(root.0.to_str().unwrap(), 400).unwrap();
        drm.set_euid_for_test(Some(dir_uid.wrapping_add(1)));
        assert_eq!(drm.sample_pid_once(400, 4, t0 + 243 * sec, 8), None);
        assert_eq!(drm.relist_calls(), 4, "mismatched st_uid must skip opendir/relist");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_msm_gpu_scan_dirty_rediscovery_only_relists_dirty_or_new_pids() {
        let root = crate::store::TmpDir::new("procgpu-msm-dirty-pid");
        let sec = 1_000_000_000u64;
        let t0 = 10 * sec;
        // PID 100: unrelated non-GPU process.
        std::fs::create_dir_all(root.0.join("100/fd")).unwrap();
        std::os::unix::fs::symlink("/dev/null", root.0.join("100/fd/0")).unwrap();
        // PID 200 and PID 300: two active msm clients.
        add_drm_fd(
            &root.0,
            "200",
            "3",
            "/dev/dri/renderD128",
            "drm-driver:\tmsm\ndrm-client-id:\t20\ndrm-resident-memory:\t64 MiB\ndrm-engine-gpu:\t1000000000 ns\n",
        );
        add_drm_fd(
            &root.0,
            "300",
            "4",
            "/dev/dri/renderD128",
            "drm-driver:\tmsm\ndrm-client-id:\t30\ndrm-resident-memory:\t32 MiB\ndrm-engine-gpu:\t2000000000 ns\n",
        );

        let mut scan = linux::MsmGpuScan::new_at(root.0.to_str().unwrap());
        let s0 = scan.sample(t0, false);
        assert_eq!(s0.clients, 2);
        assert_eq!(scan.discover_calls(), 1);
        assert_eq!(scan.relist_calls(), 3, "initial discovery lists all 3 PIDs");

        // PID 300 closes fd 4 and opens replacement DRM fd 5.
        std::fs::remove_file(root.0.join("300/fd/4")).unwrap();
        std::fs::remove_file(root.0.join("300/fdinfo/4")).unwrap();
        add_drm_fd(
            &root.0,
            "300",
            "5",
            "/dev/dri/renderD128",
            "drm-driver:\tmsm\ndrm-client-id:\t31\ndrm-resident-memory:\t48 MiB\ndrm-engine-gpu:\t500000000 ns\n",
        );
        // Sample before MSM_DIRTY_MIN_NS marks ONLY PID 300 dirty.
        let s1 = scan.sample(t0 + sec, false);
        assert_eq!(s1.clients, 1);
        assert_eq!(scan.discover_calls(), 1);

        // Dirty rediscovery after MSM_DIRTY_MIN_NS must relist ONLY PID 300 (not PID 100 or PID 200).
        let s2 = scan.sample(t0 + 6 * sec, false);
        assert_eq!(scan.discover_calls(), 2);
        assert_eq!(scan.relist_calls(), 4, "dirty rediscovery must not relist unrelated cached PIDs");
        assert_eq!(s2.clients, 2);
        assert_eq!(s2.mem_bytes, Some((64 + 48) << 20));

        // PID 300 exits completely: dirty rediscovery prunes it with 0 relists of surviving PIDs.
        std::fs::remove_dir_all(root.0.join("300")).unwrap();
        let _ = scan.sample(t0 + 7 * sec, false);
        let s3 = scan.sample(t0 + 12 * sec, false);
        assert_eq!(scan.discover_calls(), 3);
        assert_eq!(scan.relist_calls(), 4, "exited dirty PID must not force relist of unrelated PIDs");
        assert_eq!(s3.clients, 1);
        assert_eq!(s3.mem_bytes, Some(64 << 20));

        // New PID 400 spawns: next periodic discovery lists ONLY PID 400, preserving cache on 100 and 200.
        add_drm_fd(
            &root.0,
            "400",
            "3",
            "/dev/dri/renderD128",
            "drm-driver:\tmsm\ndrm-client-id:\t40\ndrm-resident-memory:\t16 MiB\ndrm-engine-gpu:\t100000000 ns\n",
        );
        let s4 = scan.sample(t0 + 42 * sec, false);
        assert_eq!(scan.discover_calls(), 4);
        assert_eq!(scan.relist_calls(), 5, "periodic discovery must only list new PID 400");
        assert_eq!(s4.clients, 2);
        assert_eq!(s4.mem_bytes, Some((64 + 16) << 20));
    }
}
