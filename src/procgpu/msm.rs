//! System-wide Qualcomm Adreno (`msm`) DRM `fdinfo` scanner for Linux.
use super::linux::{fd_stat_at, list_drm_fds_at, read_fdinfo_at};
use super::{RELIST_S, parse_fdinfo, relist_jitter_ns, should_relist};
use crate::sys;
use std::collections::{HashMap, HashSet};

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
    next_relist_ns: u64,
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
    self_pid: i32,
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
    pub(super) fdinfo_reads: u64,
    #[cfg(test)]
    pub(super) discover_calls: u64,
    #[cfg(test)]
    pub(super) relist_calls: u64,
}

const MSM_DISCOVER_NS: u64 = 30_000_000_000;
const MSM_DIRTY_MIN_NS: u64 = 5_000_000_000;

impl MsmGpuScan {
    pub fn new() -> Self {
        Self { self_pid: std::process::id() as i32, ..Self::new_at("/proc") }
    }

    pub fn new_at(root: &str) -> Self {
        Self {
            root: root.to_string(),
            self_pid: 0,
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
    pub fn with_self_pid(mut self, pid: i32) -> Self {
        self.self_pid = pid;
        self
    }

    #[cfg(test)]
    pub fn relist_calls(&self) -> u64 {
        self.relist_calls
    }

    #[cfg(test)]
    pub fn cached_relist_deadlines(&self) -> Vec<(i32, u64)> {
        let mut out: Vec<_> = self.pid_cache.iter().map(|(&pid, e)| (pid, e.next_relist_ns)).collect();
        out.sort_unstable_by_key(|&(pid, _)| pid);
        out
    }

    #[cfg(test)]
    pub fn inspect_pid_for_test(&mut self, pid: i32, now_ns: u64, epoch: u32, force_relist: bool) {
        self.inspect_pid(pid, now_ns, epoch, force_relist, None);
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
        if self.self_pid > 0 && pid == self.self_pid {
            return;
        }
        let Some((nfds, uid)) = fd_stat_at(&self.root, pid) else { return };
        if let Some(me) = euid
            && uid != me
        {
            return;
        }
        let pid_dirty = force_relist || self.dirty_pids.contains(&pid);
        if let Some(e) = self.pid_cache.get_mut(&pid)
            && !pid_dirty
            && now_ns < e.next_relist_ns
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
        let prev_entry = self.pid_cache.remove(&pid);
        let was_cached = prev_entry.is_some();
        let mut msm_fds = prev_entry.map_or_else(Vec::new, |mut e| {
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
        let relist_period = RELIST_S * 1_000_000_000;
        // Jitter initial insertions (and forced full relists) deterministically
        // across (0, RELIST_S] seconds so all PIDs never expire on the same tick.
        let next_relist_ns =
            if !was_cached || force_relist { now_ns.saturating_add(relist_period - relist_jitter_ns(pid)) } else { now_ns.saturating_add(relist_period) };
        self.pid_cache.insert(pid, MsmPidCache { nfds, listed_ns: now_ns, next_relist_ns, seen_gen: epoch, msm_fds });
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
        let self_pid = self.self_pid;
        if self.root == "/proc" {
            let euid = crate::listening::proc_fd_uid_filter();
            if let Some(dir) = sys::ProcDir::open(c"/proc") {
                for ent in dir {
                    if ent.pid > 0 && ent.pid != self_pid {
                        self.inspect_pid(ent.pid, now_ns, epoch, force_relist, euid);
                    }
                }
            }
        } else if let Ok(rd) = std::fs::read_dir(&self.root) {
            for entry in rd.flatten() {
                let Ok(name) = entry.file_name().into_string() else { continue };
                let Ok(pid) = name.parse::<i32>() else { continue };
                if pid > 0 && pid != self_pid {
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
