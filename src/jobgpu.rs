//! Per-process GPU use of agent-coord jobs beyond NVML (see jobs.rs).
//!
//! - Linux, any DRM driver with the standard fdinfo keys (amdgpu, i915, xe,
//!   ...): the DRM file descriptors of a job's processes, read from
//!   /proc/PID/fdinfo/FD. Busy time is the sum of the `drm-engine-<name>`
//!   ns counters of the compute/render engines (each divided by its
//!   `drm-engine-capacity-<name>`), or `drm-cycles-<name>` against
//!   `drm-total-cycles-<name>` (xe); VRAM is the resident memory of the
//!   `vram*`/`local*` regions. `drm-client-id` (with `drm-pdev`) dedupes a
//!   client seen through several fds or processes. A process's fd table is
//!   listed again only when its fd count (st_size of /proc/PID/fd, Linux
//!   6.2+) changes, or once a minute on kernels that report 0.
//! - macOS (Apple GPU): the AGXDeviceUserClient children of AGXAccelerator
//!   carry `IOUserClientCreator` ("pid N, name") and `AppUsage`, an array of
//!   dictionaries with `accumulatedGPUTime` (ns). Only the clients of job
//!   processes have their `AppUsage` read. No per-process VRAM (unified
//!   memory). appenergy.rs reads the same clients for the process panel.
//!
//! Busy % of a job is the summed busy-time delta of its clients over the wall
//! time between scans, capped at 100. A client first seen counts from zero
//! (it was opened since the job's previous scan, or since the job was found),
//! except in jobs that were already running when the daemon started, where
//! the first scan only sets the baseline. Clients closed between scans lose
//! their last interval (undercounted, like a process tree's short-lived
//! children).
// The DRM parser is used on Linux only; its tests run everywhere.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

/// Engines that are not compute or render work (video, copy, DMA).
const NOT_BUSY: [&str; 14] = ["dec", "enc", "jpeg", "vcn", "vpe", "uvd", "vce", "dma", "sdma", "copy", "video", "vcs", "vecs", "bcs"];

fn counted_engine(name: &str) -> bool {
    !NOT_BUSY.iter().any(|p| name.starts_with(p))
}

/// Up to this many cycle-counted engine classes per client (xe: rcs, ccs).
const MAX_CYC: usize = 4;

/// One DRM client as one fdinfo text describes it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DrmClient {
    /// Hash of drm-pdev (or drm-driver) and drm-client-id; 0 without a client id.
    pub key: u64,
    /// nvidia-drm: left to NVML.
    pub nvidia: bool,
    /// Busy ns of the counted engines, each divided by its capacity.
    pub busy_ns: u64,
    /// (class hash, cycles, total cycles) of cycle-counted engines (xe).
    pub cyc: [(u64, u64, u64); MAX_CYC],
    pub n_cyc: usize,
    /// Resident VRAM, bytes.
    pub vram: u64,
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
    r.starts_with("vram") || r.starts_with("local")
}

/// Parse /proc/PID/fdinfo/FD; None when the fd is not a DRM client.
pub fn parse_fdinfo(text: &str) -> Option<DrmClient> {
    let mut c = DrmClient::default();
    let mut driver = "";
    let mut pdev = "";
    let mut id = None;
    // engine name -> (ns, capacity); capacity lines may follow the engine
    let mut eng: [(&str, u64, u64); 12] = [("", 0, 1); 12];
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
                eng[n_eng] = (name, 0, cap);
                n_eng += 1;
            }
        } else if let Some(name) = k.strip_prefix("engine-") {
            let ns = v.strip_suffix("ns").unwrap_or(v).trim().parse::<u64>().unwrap_or(0);
            if let Some(e) = eng[..n_eng].iter_mut().find(|e| e.0 == name) {
                e.1 = e.1.saturating_add(ns);
            } else if n_eng < eng.len() {
                eng[n_eng] = (name, ns, 1);
                n_eng += 1;
            }
        } else if let Some(name) = k.strip_prefix("total-cycles-") {
            if counted_engine(name) && n_tot < MAX_CYC {
                tot_cyc[n_tot] = (name, v.parse().unwrap_or(0));
                n_tot += 1;
            }
        } else if let Some(name) = k.strip_prefix("cycles-") {
            if counted_engine(name) && n_c < MAX_CYC {
                cyc[n_c] = (name, v.parse().unwrap_or(0));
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
    if let Some(id) = id {
        let h = fnv(FNV0, if pdev.is_empty() { driver.as_bytes() } else { pdev.as_bytes() });
        c.key = fnv(h, &id.to_le_bytes()) | 1;
    }
    for &(name, ns, cap) in &eng[..n_eng] {
        if counted_engine(name) {
            c.busy_ns = c.busy_ns.saturating_add(ns / cap);
        }
    }
    for &(name, cy) in &cyc[..n_c] {
        let Some(&(_, tot)) = tot_cyc[..n_tot].iter().find(|t| t.0 == name) else { continue };
        let cap = eng[..n_eng].iter().find(|e| e.0 == name).map_or(1, |e| e.2);
        c.cyc[c.n_cyc] = (fnv(FNV0, name.as_bytes()), cy / cap, tot);
        c.n_cyc += 1;
    }
    c.vram = (0..3).find(|&i| has[i]).map_or(0, |i| vram[i]);
    Some(c)
}

/// A client's reading at a scan, for the next scan's delta.
#[derive(Clone, Copy, Debug)]
struct Prev {
    key: u64,
    busy_ns: u64,
    cyc: [(u64, u64, u64); MAX_CYC],
    n_cyc: usize,
    t_ns: u64,
}

/// Busy fraction (1.0 = one engine busy all the time) of a client since its
/// previous reading; `fresh_since`: the client is new and the job was scanned
/// at that time (count from zero), else None (baseline only).
fn busy_frac(c: &DrmClient, prev: Option<&Prev>, now_ns: u64, fresh_since: Option<u64>) -> f64 {
    match prev {
        Some(p) => {
            let dt = now_ns.saturating_sub(p.t_ns);
            let mut f = if dt > 0 { c.busy_ns.saturating_sub(p.busy_ns) as f64 / dt as f64 } else { 0.0 };
            for &(h, cy, tot) in &c.cyc[..c.n_cyc] {
                if let Some(&(_, pc, pt)) = p.cyc[..p.n_cyc].iter().find(|x| x.0 == h)
                    && tot > pt
                {
                    f += cy.saturating_sub(pc) as f64 / (tot - pt) as f64;
                }
            }
            f
        }
        None => match fresh_since {
            Some(t) if now_ns > t => c.busy_ns as f64 / (now_ns - t) as f64,
            _ => 0.0,
        },
    }
}

/// Per-scan state shared by the platform scanners: previous readings by key.
#[derive(Default)]
pub struct Deltas {
    prev: Vec<Prev>,
    next: Vec<Prev>,
    seen: Vec<u64>,
}

impl Deltas {
    fn begin(&mut self) {
        std::mem::swap(&mut self.prev, &mut self.next);
        self.next.clear();
        self.seen.clear();
    }

    /// Account one client (once per scan); its busy fraction.
    fn client(&mut self, c: &DrmClient, now_ns: u64, fresh_since: Option<u64>) -> Option<f64> {
        if c.key != 0 {
            if self.seen.contains(&c.key) {
                return None;
            }
            self.seen.push(c.key);
        }
        let p = if c.key != 0 { self.prev.iter().find(|p| p.key == c.key) } else { None };
        let f = busy_frac(c, p, now_ns, fresh_since);
        if c.key != 0 {
            self.next.push(Prev { key: c.key, busy_ns: c.busy_ns, cyc: c.cyc, n_cyc: c.n_cyc, t_ns: now_ns });
        }
        Some(f)
    }
}

/// A job's GPU reading from one scan.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct JobGpu {
    /// Busy %, capped at 100.
    pub busy: f64,
    pub vram: u64,
}

// ---------------------------------------------------------------- Linux DRM

#[cfg(target_os = "linux")]
pub use linux::DrmScan;

#[cfg(target_os = "linux")]
mod linux {
    use super::{Deltas, JobGpu, parse_fdinfo};
    use crate::procs::{proc_path, read_proc};

    /// Rescan an fd table at least this often when st_size gives no count.
    const RELIST_S: u64 = 60;

    struct PidFds {
        pid: i32,
        /// fd count when listed (st_size of /proc/PID/fd); -1: list again
        nfds: i64,
        listed_ns: u64,
        fds: Vec<i32>,
        scan_gen: u32,
    }

    pub struct DrmScan {
        pids: Vec<PidFds>,
        deltas: Deltas,
        scan_gen: u32,
        now_ns: u64,
        buf: Vec<u8>,
        pub fds_read: u64,
    }

    /// Any DRM device whose driver is not NVIDIA's (NVML covers those).
    pub fn has_drm() -> bool {
        crate::sys::list_dir("/sys/class/drm").iter().filter(|c| c.starts_with("renderD") || (c.starts_with("card") && !c.contains('-'))).any(|c| {
            std::fs::read_link(format!("/sys/class/drm/{c}/device/driver"))
                .ok()
                .and_then(|p| p.file_name().map(|n| !n.to_string_lossy().starts_with("nvidia")))
                .unwrap_or(false)
        })
    }

    fn fd_count(pid: i32) -> Option<i64> {
        let mut path = [0u8; 48];
        let p = proc_path(&mut path, pid, b"/fd");
        // SAFETY: p is NUL-terminated; st is a valid out-pointer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::stat(p, &mut st) } == 0).then_some(st.st_size)
    }

    /// The fds of `pid` that are DRM device files.
    fn list_drm_fds(pid: i32, out: &mut Vec<i32>) {
        out.clear();
        let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return };
        let mut path = [0u8; 48];
        let mut link = [0u8; 64];
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(fd) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
            let suffix = format!("/fd/{fd}");
            let p = proc_path(&mut path, pid, suffix.as_bytes());
            // SAFETY: p is NUL-terminated; link is writable for its length.
            let n = unsafe { libc::readlink(p, link.as_mut_ptr().cast(), link.len()) };
            if n > 0 && link[..n as usize].starts_with(b"/dev/dri/") {
                out.push(fd);
            }
        }
    }

    impl DrmScan {
        pub fn new() -> DrmScan {
            DrmScan { pids: Vec::new(), deltas: Deltas::default(), scan_gen: 0, now_ns: 0, buf: vec![0; 8192], fds_read: 0 }
        }

        pub fn begin(&mut self, now_ns: u64) {
            self.scan_gen = self.scan_gen.wrapping_add(1);
            self.now_ns = now_ns;
            self.deltas.begin();
        }

        /// The GPU use of a job's processes; None when none has a DRM client.
        /// `fresh_since`: the job's previous scan (mono ns), if any.
        pub fn job(&mut self, pids: &[i32], fresh_since: Option<u64>) -> Option<JobGpu> {
            let mut busy = 0.0;
            let mut vram = 0u64;
            let mut any = false;
            for &pid in pids {
                let i = match self.pids.binary_search_by_key(&pid, |p| p.pid) {
                    Ok(i) => i,
                    Err(i) => {
                        self.pids.insert(i, PidFds { pid, nfds: -1, listed_ns: 0, fds: Vec::new(), scan_gen: 0 });
                        i
                    }
                };
                let pf = &mut self.pids[i];
                pf.scan_gen = self.scan_gen;
                let Some(n) = fd_count(pid) else { continue };
                let stale = n != pf.nfds || (n == 0 && self.now_ns.saturating_sub(pf.listed_ns) >= RELIST_S * 1_000_000_000);
                if stale {
                    list_drm_fds(pid, &mut pf.fds);
                    pf.nfds = n;
                    pf.listed_ns = self.now_ns;
                }
                for k in 0..self.pids[i].fds.len() {
                    let fd = self.pids[i].fds[k];
                    let suffix = format!("/fdinfo/{fd}");
                    self.fds_read += 1;
                    let Some(len) = read_proc(pid, suffix.as_bytes(), &mut self.buf) else {
                        self.pids[i].nfds = -1;
                        continue;
                    };
                    let Some(c) = std::str::from_utf8(&self.buf[..len]).ok().and_then(parse_fdinfo) else {
                        // the fd number now names something else
                        self.pids[i].nfds = -1;
                        continue;
                    };
                    if c.nvidia {
                        continue;
                    }
                    let Some(f) = self.deltas.client(&c, self.now_ns, fresh_since) else { continue };
                    any = true;
                    busy += f;
                    vram = vram.saturating_add(c.vram);
                }
            }
            any.then(|| JobGpu { busy: (busy * 100.0).clamp(0.0, 100.0), vram })
        }

        /// Forget processes no job listed in this scan.
        pub fn end(&mut self) {
            let g = self.scan_gen;
            self.pids.retain(|p| p.scan_gen == g);
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::has_drm;

// ---------------------------------------------------------------- macOS AGX

#[cfg(target_os = "macos")]
pub use mac::AgxScan;

#[cfg(target_os = "macos")]
mod mac {
    use super::{Deltas, DrmClient, JobGpu};
    use crate::appenergy::parse_creator;
    use crate::collect::darwin as d;
    use d::{CFTypeRef, Cf};

    pub struct AgxScan {
        agx: d::io_object_t,
        k_creator: Cf,
        k_usage: Cf,
        k_time: Cf,
        deltas: Deltas,
        now_ns: u64,
        /// (job index, pid, accumulated GPU ns of the pid's clients)
        found: Vec<(usize, i32, u64)>,
        pub clients: u64,
    }

    /// Sum of `accumulatedGPUTime` over an `AppUsage` array.
    pub fn app_usage_ns(arr: CFTypeRef, k_time: &Cf) -> u64 {
        d::array_items(arr).into_iter().filter_map(|e| d::dict_i64(e, k_time)).filter(|&v| v > 0).fold(0u64, |a, v| a.saturating_add(v as u64))
    }

    impl Drop for AgxScan {
        fn drop(&mut self) {
            if self.agx != 0 {
                d::IOObjectRelease(self.agx);
            }
        }
    }

    impl AgxScan {
        /// None without an Apple GPU.
        pub fn new() -> Option<AgxScan> {
            // SAFETY: the matching dictionary is consumed by the call.
            let agx = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"AGXAccelerator".as_ptr())) };
            if agx == 0 {
                return None;
            }
            Some(AgxScan {
                agx,
                k_creator: d::cfstr("IOUserClientCreator"),
                k_usage: d::cfstr("AppUsage"),
                k_time: d::cfstr("accumulatedGPUTime"),
                deltas: Deltas::default(),
                now_ns: 0,
                found: Vec::new(),
                clients: 0,
            })
        }

        /// One pass over the GPU's user clients: GPU time of the processes
        /// `job_of(pid)` places in a job. Then call `job` per job.
        pub fn scan(&mut self, now_ns: u64, mut job_of: impl FnMut(i32) -> Option<usize>) {
            self.now_ns = now_ns;
            self.deltas.begin();
            self.found.clear();
            let mut it: d::io_object_t = 0;
            // SAFETY: agx is a live service; it is a valid out-pointer.
            if unsafe { d::IORegistryEntryGetChildIterator(self.agx, c"IOService".as_ptr(), &mut it) } != 0 {
                return;
            }
            loop {
                let ch = d::IOIteratorNext(it);
                if ch == 0 {
                    break;
                }
                self.clients += 1;
                if let Some(cr) = d::io_property(ch, &self.k_creator)
                    && let Some(pid) = parse_creator(d::to_str(cr.ptr(), &mut [0; 256]))
                    && let Some(ji) = job_of(pid)
                    && let Some(u) = d::io_property(ch, &self.k_usage)
                {
                    let ns = app_usage_ns(u.ptr(), &self.k_time);
                    match self.found.iter_mut().find(|f| f.1 == pid) {
                        Some(f) => f.2 = f.2.saturating_add(ns),
                        None => self.found.push((ji, pid, ns)),
                    }
                }
                d::IOObjectRelease(ch);
            }
            d::IOObjectRelease(it);
        }

        /// Busy % of job `ji` from the last scan; None when it has no client.
        /// `fresh_since`: the job's previous scan (mono ns), if any.
        pub fn job(&mut self, ji: usize, fresh_since: Option<u64>) -> Option<JobGpu> {
            let mut busy = 0.0;
            let mut any = false;
            for k in 0..self.found.len() {
                let (j, pid, ns) = self.found[k];
                if j != ji {
                    continue;
                }
                // a process's clients summed: keyed by pid
                let c = DrmClient { key: (pid as u64) << 1 | 1, busy_ns: ns, ..Default::default() };
                if let Some(f) = self.deltas.client(&c, self.now_ns, fresh_since) {
                    busy += f;
                    any = true;
                }
            }
            any.then(|| JobGpu { busy: (busy * 100.0).clamp(0.0, 100.0), vram: 0 })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::ffi::c_void;

        fn num(v: i64) -> Cf {
            // SAFETY: v is a valid i64 for kCFNumberSInt64Type.
            Cf::new(unsafe { d::CFNumberCreate(std::ptr::null(), d::kCFNumberSInt64Type, &v as *const i64 as *const c_void) }).unwrap()
        }

        #[test]
        fn app_usage_sums_accumulated_gpu_time() {
            // AppUsage = ({"API"="Metal","accumulatedGPUTime"=...}, ...) as ioreg shows it
            let k_time = d::cfstr("accumulatedGPUTime");
            let k_api = d::cfstr("API");
            let metal = d::cfstr("Metal");
            // SAFETY: CF containers with the standard callbacks; values outlive the calls.
            unsafe {
                let arr = Cf::new(d::CFArrayCreateMutable(std::ptr::null(), 0, &d::kCFTypeArrayCallBacks)).unwrap();
                for t in [19_054_697_266_625i64, 216_229_458, 0] {
                    let e = Cf::new(d::CFDictionaryCreateMutable(std::ptr::null(), 0, &d::kCFTypeDictionaryKeyCallBacks, &d::kCFTypeDictionaryValueCallBacks))
                        .unwrap();
                    d::CFDictionarySetValue(e.ptr(), k_api.ptr(), metal.ptr());
                    let n = num(t);
                    d::CFDictionarySetValue(e.ptr(), k_time.ptr(), n.ptr());
                    d::CFArrayAppendValue(arr.ptr(), e.ptr());
                }
                assert_eq!(app_usage_ns(arr.ptr(), &k_time), 19_054_697_266_625 + 216_229_458);
                let empty = Cf::new(d::CFArrayCreateMutable(std::ptr::null(), 0, &d::kCFTypeArrayCallBacks)).unwrap();
                assert_eq!(app_usage_ns(empty.ptr(), &k_time), 0);
            }
        }

        #[test]
        fn agx_scan_runs() {
            // the real registry: no job processes, nothing found
            let Some(mut s) = AgxScan::new() else { return };
            s.scan(1, |_| None);
            assert!(s.clients > 0);
            assert_eq!(s.job(0, None), None);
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

    const XE: &str = "drm-driver:\txe\ndrm-client-id:\t4\ndrm-pdev:\t0000:03:00.0\ndrm-total-system:\t0\ndrm-total-gtt:\t8 MiB\ndrm-total-vram0:\t23992 KiB\n\
drm-resident-vram0:\t23992 KiB\ndrm-cycles-rcs:\t28257900\ndrm-total-cycles-rcs:\t7655183225\ndrm-cycles-bcs:\t0\ndrm-total-cycles-bcs:\t7655183225\n\
drm-cycles-vcs:\t100\ndrm-total-cycles-vcs:\t7655183225\ndrm-engine-capacity-vcs:\t2\ndrm-cycles-ccs:\t0\ndrm-total-cycles-ccs:\t7655183225\n";

    #[test]
    fn fdinfo_amdgpu() {
        let c = parse_fdinfo(AMDGPU).unwrap();
        // gfx + compute; dec/enc are not compute or render work
        assert_eq!(c.busy_ns, 2881347726 + 1000);
        assert_eq!(c.vram, 209236 << 10);
        assert!(!c.nvidia && c.key != 0 && c.n_cyc == 0);
        let o = parse_fdinfo(AMDGPU_OLD).unwrap();
        assert_eq!((o.busy_ns, o.vram), (300, 1 << 20));
        assert_ne!(o.key, c.key);
    }

    #[test]
    fn fdinfo_i915_and_xe() {
        let c = parse_fdinfo(I915).unwrap();
        // render + compute/4 (capacity after the engine line); copy and video not counted
        assert_eq!(c.busy_ns, 9288864723 + 100);
        assert_eq!(c.vram, 3 << 20);
        let x = parse_fdinfo(XE).unwrap();
        assert_eq!(x.busy_ns, 0);
        assert_eq!(x.n_cyc, 2, "rcs and ccs, not bcs/vcs");
        assert_eq!((x.cyc[0].1, x.cyc[0].2), (28257900, 7655183225));
        assert_eq!(x.vram, 23992 << 10);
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
    fn busy_from_deltas_dedupe_and_baseline() {
        let mut d = Deltas::default();
        let c0 = DrmClient { key: 3, busy_ns: 1_000_000_000, ..Default::default() };
        // job's first scan: baseline only
        d.begin();
        assert_eq!(d.client(&c0, 10_000_000_000, None), Some(0.0));
        // 0.5 s busy in 2 s; the same client through a second fd is skipped
        d.begin();
        let c1 = DrmClient { busy_ns: 1_500_000_000, ..c0 };
        assert_eq!(d.client(&c1, 12_000_000_000, None), Some(0.25));
        assert_eq!(d.client(&c1, 12_000_000_000, None), None);
        // a client opened since the job's previous scan counts from zero
        let n = DrmClient { key: 9, busy_ns: 1_000_000_000, ..Default::default() };
        assert_eq!(d.client(&n, 12_000_000_000, Some(10_000_000_000)), Some(0.5));
        // xe cycles: busy = d(cycles) / d(total cycles)
        let mut x = DrmClient { key: 5, n_cyc: 1, ..Default::default() };
        x.cyc[0] = (1, 100, 1000);
        d.begin();
        d.client(&x, 1, None);
        x.cyc[0] = (1, 400, 2000);
        d.begin();
        assert_eq!(d.client(&x, 2, None), Some(0.3));
    }
}
