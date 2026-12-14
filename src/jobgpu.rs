//! Per-process GPU use of agent-coord jobs beyond NVML (see jobs.rs).
//!
//! - Linux, any DRM driver with the standard fdinfo keys (amdgpu, i915, xe,
//!   ...): uses the shared DRM fdinfo parser and fd listing helpers in
//!   `crate::procgpu`. `drm-client-id` (with `drm-pdev`) dedupes a client
//!   seen through several fds or processes of a job.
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
// The DRM job scanner is used on Linux only; its tests run everywhere.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

pub use crate::procgpu::{DrmClient, DrmPrev, busy_frac};

/// Per-scan state shared by the platform scanners: previous readings by key.
#[derive(Default)]
pub struct Deltas {
    prev: Vec<DrmPrev>,
    next: Vec<DrmPrev>,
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
            self.next.push(DrmPrev { key: c.key, busy_ns: c.busy_ns, cyc: c.cyc, n_cyc: c.n_cyc, t_ns: now_ns });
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
pub use crate::procgpu::has_drm;
#[cfg(target_os = "linux")]
pub use linux::DrmScan;

#[cfg(target_os = "linux")]
mod linux {
    use super::{Deltas, JobGpu};
    use crate::procgpu::{fd_count, list_drm_fds, parse_fdinfo};
    use crate::procs::read_proc;

    /// Rescan an fd table at least this often when st_size gives no count.
    const RELIST_S: u64 = 60;

    struct PidFds {
        pid: i32,
        /// fd count when listed (st_size of /proc/PID/fd); None: list again
        nfds: Option<i64>,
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
                        self.pids.insert(i, PidFds { pid, nfds: None, listed_ns: 0, fds: Vec::new(), scan_gen: 0 });
                        i
                    }
                };
                let pf = &mut self.pids[i];
                pf.scan_gen = self.scan_gen;
                let Some(n) = fd_count(pid) else { continue };
                let stale = Some(n) != pf.nfds || (n == 0 && self.now_ns.saturating_sub(pf.listed_ns) >= RELIST_S * 1_000_000_000);
                if stale {
                    list_drm_fds(pid, &mut pf.fds);
                    pf.nfds = Some(n);
                    pf.listed_ns = self.now_ns;
                }
                for k in 0..self.pids[i].fds.len() {
                    let fd = self.pids[i].fds[k];
                    let suffix = format!("/fdinfo/{fd}");
                    self.fds_read += 1;
                    let Some(len) = read_proc(pid, suffix.as_bytes(), &mut self.buf) else {
                        self.pids[i].nfds = None;
                        continue;
                    };
                    let Some(c) = std::str::from_utf8(&self.buf[..len]).ok().and_then(parse_fdinfo) else {
                        // the fd number now names something else
                        self.pids[i].nfds = None;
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

// ---------------------------------------------------------------- macOS AGX

#[cfg(target_os = "macos")]
pub use mac::AgxScan;

#[cfg(target_os = "macos")]
mod mac {
    use super::{Deltas, DrmClient, JobGpu};
    use crate::appenergy::{app_usage_ns, parse_creator, walk_accelerator_clients};
    use crate::collect::darwin as d;
    use d::Cf;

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

    impl Drop for AgxScan {
        fn drop(&mut self) {
            if self.agx != 0 {
                d::IOObjectRelease(self.agx);
            }
        }
    }

    impl AgxScan {
        /// None without a GPU accelerator (Apple Silicon `AGXAccelerator` or
        /// generic `IOAccelerator`).
        pub fn new() -> Option<AgxScan> {
            // SAFETY: the matching dictionaries are consumed by the calls.
            let mut agx = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"AGXAccelerator".as_ptr())) };
            if agx == 0 {
                // SAFETY: literal class name; matching dictionary consumed.
                agx = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"IOAccelerator".as_ptr())) };
            }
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
            let k_creator = &self.k_creator;
            let k_usage = &self.k_usage;
            let k_time = &self.k_time;
            let found = &mut self.found;
            self.clients += walk_accelerator_clients(self.agx, |ch| {
                if let Some(cr) = d::io_property(ch, k_creator)
                    && let Some(pid) = parse_creator(d::to_str(cr.ptr(), &mut [0; 256]))
                    && let Some(ji) = job_of(pid)
                    && let Some(u) = d::io_property(ch, k_usage)
                {
                    let ns = app_usage_ns(u.ptr(), k_time);
                    match found.iter_mut().find(|f| f.1 == pid) {
                        Some(f) => f.2 = f.2.saturating_add(ns),
                        None => found.push((ji, pid, ns)),
                    }
                }
            });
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
