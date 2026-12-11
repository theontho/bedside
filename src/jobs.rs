//! Per-job tracking for agent-coord leases.
//!
//! Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
//! user manager (`agent-coord-<lease>-<pid>.scope` and the leases'
//! `run_unit`/`unit` services), map them to lease id, label and requester
//! from agent-coord's state.json (read-only), and sample cpu.stat,
//! memory.current/peak, io.stat, pressure and per-process GPU use: NVML
//! VRAM/SM on NVIDIA, DRM fdinfo engine time and VRAM on other drivers
//! (see jobgpu.rs).
//!
//! macOS (no cgroups), every 2 s: read state.json when it changed (checked
//! every 10 s, or every tick while a lease's process is still unseen), take one
//! process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's
//! process tree from its `pid`, summing proc_pid_rusage: CPU time (own plus
//! reaped children), phys_footprint, disk bytes and ri_energy_nj, plus GPU
//! time from the Apple GPU's user clients (jobgpu.rs). Pressure and VRAM are
//! unavailable there (null in the JSON, series absent).
//!
//! Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
//! jobs/<YYYY-MM>.jsonl when the job ends. See docs/FORMAT.md ("Job files").
use crate::codec::{self, MISSING, Put, Reader, Scratch};
use crate::collect::Collector;
use crate::collect::parse::{self, CpuStat};
use crate::config::Config;
use crate::json::{self, Value};
use crate::store::QueryResult;
use crate::sys;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const INTERVAL: u32 = 2;

/// Job tracking is off in the daemon's config.
pub const MSG_OFF: &str = "job tracking is off on this host (jobs = false in its bedside config)";
/// No agent-coord state on the host: agent-coord is optional.
/// How often macOS (process tree) tracking looks for new leases while none
/// is waiting for its process.
const TREE_LEASES_EVERY_NS: u64 = 9_900_000_000;
pub const MSG_NO_AGENT_COORD: &str = "agent-coord not found on this host (no state.json): no jobs to track";

/// Why `bedside jobs` lists nothing: tracking off (info `jobs=0`), agent-coord
/// not installed (the answer's `agent_coord` is false), or no jobs.
pub fn no_jobs_note(v: &crate::json::Value, jobs_info: Option<&str>) -> &'static str {
    if jobs_info == Some("0") {
        return MSG_OFF;
    }
    if matches!(v.get("agent_coord"), Some(crate::json::Value::Bool(false))) {
        return MSG_NO_AGENT_COORD;
    }
    "no agent-coord jobs in this period"
}
/// 5 minutes per block
pub const BLOCK_SLOTS: usize = 150;
const GPU_EVERY: i64 = 10;
const MAX_JOBS: usize = 64;
const IV: i64 = INTERVAL as i64;

pub const SERIES_NAMES: [&str; 11] = ["cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"];
pub const SERIES_SCALES: [u32; 11] = [100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10];
const NS: usize = SERIES_NAMES.len();
mod s {
    pub const CPU: usize = 0;
    pub const CPU_SYS: usize = 1;
    pub const MEM: usize = 2;
    pub const IO_R: usize = 3;
    pub const IO_W: usize = 4;
    pub const PSI_CPU: usize = 5;
    pub const VRAM: usize = 8;
    pub const SM: usize = 9;
    pub const W: usize = 10;
}

/// bedside keeps lease strings in 96-byte buffers; truncate the same way
/// (at a char boundary) so summaries match.
const STR_MAX: usize = 96;
fn short(s: &str) -> String {
    sys::str_prefix(s, STR_MAX).to_string()
}

#[derive(Clone, Debug, Default)]
pub struct Lease {
    pub id: String,
    /// macOS: root of the job's process tree (0: none)
    pub pid: i64,
    pub agent: String,
    pub label: String,
    pub repo: String,
    pub run_unit: String,
    pub unit: String,
    pub cores: f64,
    pub mem: f64,
    pub gpu_lock: bool,
    pub locks: String,
    pub granted: f64,
}

type Block = [[i32; BLOCK_SLOTS]; NS];

struct Job {
    lease: Lease,
    unit: String,
    /// cpu.stat memory.current memory.peak io.stat cpu/memory/io.pressure cgroup.procs
    files: [Option<File>; 8],
    start: i64,
    seen_start: i64,
    last_seen: i64,
    // previous counters
    prev_cpu: Option<CpuStat>,
    prev_io: Option<[u64; 2]>,
    prev_psi: [Option<u64>; 3],
    prev_ns: u64,
    // last absolute readings (kept after the cgroup disappears)
    cpu: CpuStat,
    io: [u64; 2],
    psi_us: [u64; 3],
    psi_base: [Option<u64>; 3],
    cpu_base: Option<CpuStat>,
    io_base: Option<[u64; 2]>,
    mem_peak: u64,
    mem_sum: f64,
    mem_n: u64,
    cores_max: f64,
    /// cores in 0.25 steps
    hist: [u32; 256],
    vram_peak: u64,
    sm_sum: f64,
    sm_n: u64,
    gpu_active_s: f64,
    e_cpu_j: f64,
    e_gpu_j: f64,
    // GPU readings of the current tick
    vram_now: u64,
    sm_now: f64,
    sm_seen: bool,
    /// mono ns of the job's previous per-process GPU scan, or of its
    /// discovery when the tracker was already running (GPU time of clients
    /// seen first counts from then); 0: baseline at the first scan
    gpu_scan_ns: u64,
    /// a per-process GPU scan covered the job (macOS: GPU fields not null)
    gpu_read: bool,
    /// the previous DRM/AGX scan found a GPU client of the job
    gpu_had: bool,
    /// macOS: measured energy of this tick (J), for the w series
    tick_e_j: f64,
    cpu_delta_us: f64,
    // current block
    block_start: i64,
    block: Box<Block>,
    block_used: bool,
    // last values for the live view
    last: [i64; NS],
    /// cores, last 2 minutes
    spark: [f32; 60],
    spark_head: usize,
    alive: bool,
    /// macOS: the lease's process tree
    tree: Option<Box<Tree>>,
    tree_root: i32,
    /// the root's start time (µs), 0 until seen
    tree_start: u64,
    /// tree CPU (ns) from before the grant
    life_base: [u64; 2],
    /// energy counter (nJ) at the previous tick (macOS, measured)
    prev_e: Option<u64>,
}

impl Job {
    fn new(lease: Lease, unit: &str, now: i64) -> Job {
        let start = grant_time(lease.granted, now);
        let mut j = Job {
            lease,
            unit: short(unit),
            files: Default::default(),
            start,
            seen_start: now,
            last_seen: now,
            prev_cpu: None,
            prev_io: None,
            prev_psi: [None; 3],
            prev_ns: 0,
            cpu: CpuStat::default(),
            io: [0; 2],
            psi_us: [0; 3],
            psi_base: [None; 3],
            cpu_base: None,
            io_base: None,
            mem_peak: 0,
            mem_sum: 0.0,
            mem_n: 0,
            cores_max: 0.0,
            hist: [0; 256],
            vram_peak: 0,
            sm_sum: 0.0,
            sm_n: 0,
            gpu_active_s: 0.0,
            e_cpu_j: 0.0,
            e_gpu_j: 0.0,
            vram_now: 0,
            sm_now: 0.0,
            sm_seen: false,
            gpu_scan_ns: 0,
            gpu_read: false,
            gpu_had: false,
            tick_e_j: 0.0,
            cpu_delta_us: 0.0,
            block_start: 0,
            block: Box::new([[i32::MIN; BLOCK_SLOTS]; NS]),
            block_used: false,
            last: [MISSING; NS],
            spark: [f32::NAN; 60],
            spark_head: 0,
            alive: true,
            tree: None,
            tree_root: 0,
            tree_start: 0,
            life_base: [0; 2],
            prev_e: None,
        };
        j.clear_block(now - now.rem_euclid(IV));
        j
    }

    fn clear_block(&mut self, start: i64) {
        self.block_start = start;
        for col in self.block.iter_mut() {
            col.fill(i32::MIN);
        }
        self.block_used = false;
    }

    fn open_files(&mut self, cdir: &Path) {
        const FILES: [&str; 8] = ["cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"];
        for (f, name) in self.files.iter_mut().zip(FILES) {
            *f = File::open(cdir.join(name)).ok();
        }
    }

    fn close(&mut self) {
        self.files = Default::default();
    }
}

/// Job files on disk plus the encoder scratch (split from the job list so a
/// job can be flushed while the list is borrowed).
struct Files {
    dir: PathBuf,
    scratch: Scratch,
}

impl Files {
    fn record(&mut self, j: &mut Job, now: i64, si: usize, v: i64) {
        if now >= j.block_start + BLOCK_SLOTS as i64 * IV {
            self.flush_block(j);
            j.clear_block(now - now.rem_euclid(IV));
        }
        if now < j.block_start {
            return;
        }
        let slot = ((now - j.block_start) / IV) as usize;
        j.block[si][slot] = crate::proto::clamp32(v);
        j.block_used = true;
        j.last[si] = v;
    }

    /// Append the job's current block to jobs/<day>.vjs (framed, CRC-checked).
    fn flush_block(&mut self, j: &mut Job) {
        if !j.block_used {
            return;
        }
        let mut p = Vec::new();
        if encode_block(&mut p, &mut self.scratch, &j.lease.id, &j.unit, j.block_start, &j.block).is_err() {
            return;
        }
        let mut frame = Vec::with_capacity(p.len() + 8);
        frame.u32le(p.len() as u32);
        frame.u32le(codec::crc32(&p));
        frame.extend_from_slice(&p);
        let path = self.dir.join(format!("{}.vjs", day_start(j.block_start)));
        let Ok(mut f) = sys::open_append(&path) else { return };
        if f.write_all(&frame).is_err() {
            return;
        }
        let _ = sys::fsync(&f);
        j.block_used = false;
    }
}

fn day_start(ts: i64) -> i64 {
    ts - ts.rem_euclid(86400)
}

fn encode_block(p: &mut Vec<u8>, scratch: &mut Scratch, lease: &str, unit: &str, start: i64, block: &Block) -> Result<(), codec::Overflow> {
    p.vstr(lease.as_bytes());
    p.vstr(unit.as_bytes());
    p.i64le(start);
    p.u32le(INTERVAL);
    p.u32le(BLOCK_SLOTS as u32);
    p.varint(NS as u64);
    let mut v64 = [0i64; BLOCK_SLOTS];
    for si in 0..NS {
        p.vstr(SERIES_NAMES[si].as_bytes());
        p.varint(SERIES_SCALES[si] as u64);
        for (o, &x) in v64.iter_mut().zip(&block[si]) {
            *o = if x == i32::MIN { MISSING } else { x as i64 };
        }
        codec::encode_column(scratch, p, &v64)?;
    }
    Ok(())
}

/// Single-shot pread from offset 0 into `buf`; None on error or non-UTF-8.
/// Cgroupfs seq_files (and small test files) complete in one pread when
/// smaller than `buf.len()`, halving syscalls per tick.
fn read_text<'a>(f: &Option<File>, buf: &'a mut [u8]) -> Option<&'a str> {
    sys::pread_one(f.as_ref()?, buf).and_then(|b| std::str::from_utf8(b).ok())
}

type DirStamp = (i64, i64, i64, i64, u64);

fn dir_stamp(p: &Path) -> Option<DirStamp> {
    use crate::sys::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    Some((m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.nlink()))
}

struct SliceCache {
    path: PathBuf,
    stamp: Option<DirStamp>,
    units: Vec<(String, bool)>, // (unit_name, is_scope)
}

/// Lightweight summary of a live job for linking with live agent sessions.
#[derive(Clone, Debug, Default)]
pub struct JobLink {
    pub lease: String,
    pub label: String,
    pub agent: String,
    pub repo: String,
    pub pid: i32,
    pub cpu_h: f64,
    pub mem_peak: u64,
}

/// Agent session matched to a live job lease (for `req::JOBS` JSON).
#[derive(Clone, Debug, Default)]
pub struct AgentLink {
    pub lease: String,
    pub kind: String,
    pub session: String,
}

const NPROF: usize = 10;
const PROF_NAMES: [&str; NPROF] = ["leases", "discover", "cgroups", "gpu", "files", "other", "nv.procs", "nv.util", "drm", "agx"];

pub struct Tracker {
    agent_coord_dir: PathBuf,
    cgroup_root: PathBuf,
    retention_s: i64,
    jobs: Vec<Job>,
    leases: Vec<Lease>,
    state_mtime: Option<SystemTime>,
    state_checked_ns: Option<u64>,
    root_stamp: Option<DirStamp>,
    slice_cache: Vec<SliceCache>,
    // accumulated machine energy since the last job tick
    acc_busy_us: f64,
    acc_pkg_j: f64,
    acc_pkg_known: bool,
    acc_gpu_j: [f64; crate::collect::MAX_GPUS],
    last_gpu_query: i64,
    last_persist: i64,
    /// what live.state holds (written by this tracker), to skip rewriting it
    persisted: Option<String>,
    last_retention: i64,
    files: Files,
    /// summaries of the jobs that ended in the last 25 h
    recent: Recent,
    /// the last per-label totals answered: (since, computed at, JSON);
    /// reused for a minute by requests for about the same window
    groups_cache: Option<(i64, i64, String)>,
    #[cfg(target_os = "linux")]
    procs_buf: Vec<crate::collect::nvml::ProcessInfo>,
    #[cfg(target_os = "linux")]
    putil_buf: Vec<crate::collect::nvml::ProcessUtil>,
    #[cfg(target_os = "linux")]
    gpu_pid_map: Vec<(u32, Option<usize>)>,
    /// DRM fdinfo scanner (hosts with a non-NVIDIA DRM device)
    #[cfg(target_os = "linux")]
    drm: Option<crate::jobgpu::DrmScan>,
    #[cfg(target_os = "linux")]
    pid_buf: Vec<u8>,
    /// Apple GPU user clients
    #[cfg(target_os = "macos")]
    agx: Option<crate::jobgpu::AgxScan>,
    prof_ns: [u64; NPROF],
    /// a tick has run: jobs found from now on started under this tracker
    ticked: bool,
    shut: bool,
    // macOS process trees
    table: ProcTable,
    reader: RusageReader,
}

fn mark(prof: &mut [u64; NPROF], slot: usize, t: &mut u64) {
    let n = sys::thread_cpu_ns();
    prof[slot] += n.saturating_sub(*t);
    *t = n;
}

impl Tracker {
    pub fn new(cfg: &Config) -> io::Result<Tracker> {
        let dir = cfg.data_dir.join("jobs");
        sys::mkdirp(&dir)?;
        let recent = Recent::load(&dir, sys::now());
        Ok(Tracker {
            agent_coord_dir: cfg.agent_coord_dir.clone(),
            cgroup_root: cfg.cgroup_root.clone(),
            retention_s: cfg.jobs_retention,
            jobs: Vec::new(),
            leases: Vec::new(),
            state_mtime: None,
            state_checked_ns: None,
            root_stamp: None,
            slice_cache: Vec::new(),
            acc_busy_us: 0.0,
            acc_pkg_j: 0.0,
            acc_pkg_known: false,
            acc_gpu_j: [0.0; crate::collect::MAX_GPUS],
            last_gpu_query: 0,
            last_persist: 0,
            persisted: None,
            last_retention: 0,
            files: Files { dir, scratch: Scratch::new() },
            recent,
            groups_cache: None,
            #[cfg(target_os = "linux")]
            procs_buf: vec![Default::default(); 256],
            #[cfg(target_os = "linux")]
            putil_buf: vec![Default::default(); 256],
            #[cfg(target_os = "linux")]
            gpu_pid_map: Vec::new(),
            #[cfg(target_os = "linux")]
            drm: crate::jobgpu::has_drm().then(crate::jobgpu::DrmScan::new),
            #[cfg(target_os = "linux")]
            pid_buf: Vec::new(),
            #[cfg(target_os = "macos")]
            agx: crate::jobgpu::AgxScan::new(),
            prof_ns: [0; NPROF],
            ticked: false,
            shut: false,
            table: ProcTable::default(),
            reader: RusageReader::new(),
        })
    }

    // ------------------------------------------------------------ agent-coord state

    /// Re-read the leases from state.json if it changed (rate-limited).
    fn refresh_leases(&mut self, force: bool) {
        self.refresh_leases_within(if force { 0 } else { 60_000_000_000 });
    }

    /// Re-read the leases from state.json if it changed, checking at most
    /// once per `every_ns`.
    fn refresh_leases_within(&mut self, every_ns: u64) {
        let now_ns = sys::mono_ns();
        if every_ns > 0 && self.state_checked_ns.is_some_and(|t| now_ns.saturating_sub(t) < every_ns) {
            return;
        }
        self.state_checked_ns = Some(now_ns);
        let path = self.agent_coord_dir.join("state.json");
        let Some(mt) = std::fs::metadata(&path).and_then(|m| m.modified()).ok() else { return };
        if Some(mt) == self.state_mtime {
            return;
        }
        let Ok(data) = sys::read_file(&path, 64 << 20) else { return };
        let Ok(text) = std::str::from_utf8(&data) else { return };
        let Some(slice) = leases_slice(text) else { return };
        let Ok(Value::Arr(items)) = json::parse(slice) else { return };
        self.leases = items.iter().filter_map(parse_lease).collect();
        self.state_mtime = Some(mt);
    }

    fn find_lease(&self, id: &str) -> Option<Lease> {
        self.leases.iter().find(|l| l.id == id).cloned()
    }

    fn find_lease_by_unit(&self, unit: &str) -> Option<Lease> {
        self.leases.iter().find(|l| (!l.run_unit.is_empty() && l.run_unit == unit) || (!l.unit.is_empty() && l.unit == unit)).cloned()
    }

    // ------------------------------------------------------------ discovery

    fn discover(&mut self, now: i64) {
        let rstamp = dir_stamp(&self.cgroup_root);
        if rstamp != self.root_stamp {
            self.root_stamp = rstamp;
            let mut old = std::mem::take(&mut self.slice_cache);
            if let Ok(rd) = std::fs::read_dir(&self.cgroup_root) {
                for e in rd.flatten() {
                    let Ok(name) = e.file_name().into_string() else { continue };
                    if !name.ends_with(".slice") {
                        continue;
                    }
                    let path = self.cgroup_root.join(&name);
                    if let Some(pos) = old.iter().position(|s| s.path == path) {
                        self.slice_cache.push(old.swap_remove(pos));
                    } else {
                        self.slice_cache.push(SliceCache { path, stamp: None, units: Vec::new() });
                    }
                }
            }
        }
        for sc in &mut self.slice_cache {
            let st = dir_stamp(&sc.path);
            if st != sc.stamp {
                sc.stamp = st;
                sc.units.clear();
                if let Ok(rd) = std::fs::read_dir(&sc.path) {
                    for e in rd.flatten() {
                        let Ok(unit) = e.file_name().into_string() else { continue };
                        let is_scope = unit.starts_with("agent-coord-L") && unit.ends_with(".scope");
                        let is_service = unit.ends_with(".service") && unit != "agent-coord.service";
                        if is_scope || is_service {
                            sc.units.push((unit, is_scope));
                        }
                    }
                }
            }
        }
        // scan the cached matching unit names (in RAM; zero syscalls when steady)
        for si in 0..self.slice_cache.len() {
            let n_units = self.slice_cache[si].units.len();
            for ui in 0..n_units {
                let is_scope = self.slice_cache[si].units[ui].1;
                if let Some(j) = self.jobs.iter_mut().find(|j| j.unit == self.slice_cache[si].units[ui].0) {
                    j.last_seen = now;
                    continue;
                }
                let unit = self.slice_cache[si].units[ui].0.clone();
                let lease = if is_scope {
                    let rest = &unit["agent-coord-".len()..];
                    let id = &rest[..rest.find('-').unwrap_or(rest.len())];
                    match self.find_lease(id) {
                        Some(l) => l,
                        None => {
                            self.refresh_leases(true);
                            self.find_lease(id).unwrap_or_else(|| Lease { id: short(id), ..Default::default() })
                        }
                    }
                } else {
                    let Some(l) = self.find_lease_by_unit(&unit) else { continue };
                    l
                };
                if self.jobs.len() >= MAX_JOBS {
                    return;
                }
                let cdir = self.slice_cache[si].path.join(&unit);
                self.add_job(lease, &unit, &cdir, now);
            }
        }
    }

    fn add_job(&mut self, lease: Lease, unit: &str, cdir: &Path, now: i64) {
        // a restarted managed unit keeps its lease: reuse the finished entry
        if !lease.id.is_empty()
            && let Some(j) = self.jobs.iter_mut().find(|j| j.lease.id == lease.id)
        {
            j.close();
            j.unit = short(unit);
            j.alive = true;
            j.prev_cpu = None;
            j.prev_io = None;
            j.prev_psi = [None; 3];
            j.cpu_base = None;
            j.io_base = None;
            j.psi_base = [None; 3];
            j.open_files(cdir);
            return;
        }
        let mut j = Job::new(lease, unit, now);
        if self.ticked {
            j.gpu_scan_ns = sys::mono_ns();
        }
        j.open_files(cdir);
        self.restore(&mut j);
        self.jobs.push(j);
    }

    // ------------------------------------------------------------ sampling

    /// Called every daemon tick; samples jobs every 2 s.
    pub fn tick(&mut self, now: i64, col: &mut Collector) {
        let sh = col.shared;
        self.acc_busy_us += sh.busy_us;
        if let Some(w) = sh.pkg_w {
            self.acc_pkg_j += w * sh.dt_s;
            self.acc_pkg_known = true;
        }
        for (acc, w) in self.acc_gpu_j.iter_mut().zip(sh.gpu_w) {
            if let Some(w) = w {
                *acc += w * sh.dt_s;
            }
        }
        if now.rem_euclid(IV) != 0 {
            return;
        }
        let mut pt = sys::thread_cpu_ns();
        if sys::IS_MACOS {
            let gpu_j: f64 = self.acc_gpu_j.iter().sum();
            self.acc_busy_us = 0.0;
            self.acc_pkg_j = 0.0;
            self.acc_pkg_known = false;
            self.acc_gpu_j = [0.0; crate::collect::MAX_GPUS];
            self.tick_trees(now, &mut pt);
            self.gpu_trees(now, gpu_j);
            mark(&mut self.prof_ns, 3, &mut pt);
            self.end_tick(now, &mut pt);
            return;
        }
        self.refresh_leases(false);
        mark(&mut self.prof_ns, 0, &mut pt);
        self.discover(now);
        mark(&mut self.prof_ns, 1, &mut pt);
        let now_ns = sys::mono_ns();
        // per-job cgroup counters
        let mut total_job_cpu = 0.0;
        for j in self.jobs.iter_mut().filter(|j| j.alive) {
            sample_job(&mut self.files, j, now_ns);
            total_job_cpu += j.cpu_delta_us;
        }
        mark(&mut self.prof_ns, 2, &mut pt);
        self.sample_gpu(col, now);
        mark(&mut self.prof_ns, 3, &mut pt);

        // energy apportioning
        let busy = self.acc_busy_us.max(total_job_cpu);
        let mut sm_total = 0.0;
        let mut lock_holders = 0usize;
        for j in self.jobs.iter().filter(|j| j.alive) {
            if j.sm_seen {
                sm_total += j.sm_now;
            }
            if j.lease.gpu_lock {
                lock_holders += 1;
            }
        }
        let gpu_j: f64 = self.acc_gpu_j.iter().sum();
        for j in self.jobs.iter_mut().filter(|j| j.alive) {
            let mut ej = 0.0;
            if self.acc_pkg_known && busy > 0.0 {
                ej = self.acc_pkg_j * (j.cpu_delta_us / busy);
            }
            let mut eg = 0.0;
            if sm_total > 0.0 {
                eg = gpu_j * (j.sm_now / sm_total);
            } else if lock_holders > 0 && j.lease.gpu_lock {
                eg = gpu_j / lock_holders as f64;
            }
            j.e_cpu_j += ej;
            j.e_gpu_j += eg;
            let w = (ej + eg) / INTERVAL as f64;
            self.files.record(j, now, s::W, (w * 10.0).round() as i64);
            if j.vram_now > 0 || j.sm_seen {
                self.files.record(j, now, s::VRAM, (j.vram_now >> 20) as i64);
                self.files.record(j, now, s::SM, j.sm_now.round() as i64);
            }
        }
        self.acc_busy_us = 0.0;
        self.acc_pkg_j = 0.0;
        self.acc_pkg_known = false;
        self.acc_gpu_j = [0.0; crate::collect::MAX_GPUS];
        self.end_tick(now, &mut pt);
    }

    /// Drop finished jobs (summary line), persist and apply retention.
    fn end_tick(&mut self, now: i64, pt: &mut u64) {
        self.ticked = true;
        // finished jobs: cgroup (or process tree) gone
        let mut i = 0;
        while i < self.jobs.len() {
            if !self.jobs[i].alive && now - self.jobs[i].last_seen > 10 {
                let mut j = self.jobs.swap_remove(i);
                self.finish(&mut j, now);
            } else {
                i += 1;
            }
        }
        self.recent.prune(now);
        mark(&mut self.prof_ns, 5, pt);
        if now - self.last_persist >= 60 {
            self.persist();
            self.last_persist = now;
        }
        if now - self.last_retention >= 86400 {
            self.retention(now);
            self.last_retention = now;
        }
        mark(&mut self.prof_ns, 4, pt);
    }

    // ------------------------------------------------------------ macOS trees

    /// Leases with a pid become jobs; each job's process tree is walked in
    /// one process table snapshot.
    fn tick_trees(&mut self, now: i64, pt: &mut u64) {
        // A cold stat of state.json costs 10-50 us: check every tick only
        // while a lease's process is still to become a job.
        let pending = self.leases.iter().any(|l| l.pid > 0 && !self.jobs.iter().any(|j| j.lease.id == l.id));
        self.refresh_leases_within(if pending { 0 } else { TREE_LEASES_EVERY_NS });
        mark(&mut self.prof_ns, 0, pt);
        for j in &mut self.jobs {
            j.alive = false;
        }
        let mut want_new = false;
        for l in &self.leases {
            if l.pid <= 0 {
                continue;
            }
            let Some(j) = self.jobs.iter_mut().find(|j| j.lease.id == l.id) else {
                want_new = true;
                continue;
            };
            if j.tree_root as i64 != l.pid {
                restart_tree(j, l);
            }
            j.alive = true;
        }
        if !want_new && !self.jobs.iter().any(|j| j.alive) {
            return;
        }
        if !self.table.load() {
            return;
        }
        mark(&mut self.prof_ns, 1, pt);
        // a lease becomes a job once its process is seen (a lease whose
        // process has ended is not tracked again)
        if want_new {
            for i in 0..self.leases.len() {
                let l = &self.leases[i];
                if l.pid <= 0 || self.jobs.iter().any(|j| j.lease.id == l.id) {
                    continue;
                }
                if self.jobs.len() >= MAX_JOBS {
                    break;
                }
                if !self.table.has(l.pid as i32) {
                    continue;
                }
                let l = l.clone();
                let mut j = Job::new(l.clone(), &tree_unit(&l), now);
                if self.ticked {
                    j.gpu_scan_ns = sys::mono_ns();
                }
                j.tree = Some(Box::default());
                j.tree_root = l.pid as i32;
                self.restore(&mut j);
                self.jobs.push(j);
            }
        }
        let now_ns = sys::mono_ns();
        for j in self.jobs.iter_mut().filter(|j| j.alive) {
            sample_tree(&mut self.files, &self.table, &mut self.reader, j, now, now_ns);
        }
        mark(&mut self.prof_ns, 2, pt);
    }

    /// Per-process GPU use of the jobs every GPU_EVERY s (values held in
    /// between; nothing runs while no job is alive): NVML per-process VRAM and
    /// SM util mapped to jobs via /proc/PID/cgroup (the queries cost ~1.5 ms
    /// each), then DRM fdinfo of the jobs' own processes (other drivers).
    #[cfg(target_os = "linux")]
    fn sample_gpu(&mut self, col: &mut Collector, now: i64) {
        if col.nv.is_none() && self.drm.is_none() {
            return;
        }
        let any = self.jobs.iter().any(|j| j.alive);
        if any && now - self.last_gpu_query >= GPU_EVERY {
            self.last_gpu_query = now;
            for j in &mut self.jobs {
                j.vram_now = 0;
                j.sm_now = 0.0;
                j.sm_seen = false;
            }
            if let Some(nv) = col.nv.as_mut() {
                self.gpu_pid_map.clear();
                for d in 0..nv.n() {
                    let mut pt = sys::thread_cpu_ns();
                    let np = nv.processes(d, &mut self.procs_buf);
                    mark(&mut self.prof_ns, 6, &mut pt);
                    for p in &self.procs_buf[..np] {
                        let Some(ji) = cached_job_of_pid(&self.jobs, &mut self.gpu_pid_map, p.pid) else { continue };
                        if p.used_gpu_memory < (1 << 50) {
                            self.jobs[ji].vram_now += p.used_gpu_memory;
                        }
                    }
                    mark(&mut self.prof_ns, 6, &mut pt);
                    let nu = nv.process_util(d, &mut self.putil_buf);
                    mark(&mut self.prof_ns, 7, &mut pt);
                    // several samples per pid are possible: average them per pid
                    let ps = &self.putil_buf[..nu];
                    for (k, u) in ps.iter().enumerate() {
                        if ps[..k].iter().any(|e| e.pid == u.pid) {
                            continue;
                        }
                        let (mut sum, mut cnt) = (0.0, 0.0);
                        for e in ps[k..].iter().filter(|e| e.pid == u.pid) {
                            sum += e.sm_util as f64;
                            cnt += 1.0;
                        }
                        let Some(ji) = cached_job_of_pid(&self.jobs, &mut self.gpu_pid_map, u.pid) else { continue };
                        let j = &mut self.jobs[ji];
                        j.sm_now += sum / cnt;
                        j.sm_seen = true;
                    }
                }
            }
            self.sample_drm();
            for j in &mut self.jobs {
                j.sm_now = j.sm_now.min(100.0);
            }
        }
        self.accumulate_gpu();
    }

    /// DRM fdinfo of each live job's processes (its cgroup.procs).
    #[cfg(target_os = "linux")]
    fn sample_drm(&mut self) {
        let Some(drm) = self.drm.as_mut() else { return };
        let mut pt = sys::thread_cpu_ns();
        let now_ns = sys::mono_ns();
        drm.begin(now_ns);
        let mut pids = Vec::new();
        if self.pid_buf.is_empty() {
            self.pid_buf = vec![0; 64 << 10];
        }
        for j in self.jobs.iter_mut().filter(|j| j.alive) {
            pids.clear();
            if let Some(f) = j.files[7].as_ref()
                && let Some(b) = sys::pread_all(f, &mut self.pid_buf)
            {
                pids.extend(std::str::from_utf8(b).unwrap_or("").lines().filter_map(|l| l.trim().parse::<i32>().ok()));
            }
            let fresh = (j.gpu_scan_ns > 0).then_some(j.gpu_scan_ns);
            let g = drm.job(&pids, fresh);
            if let Some(g) = g {
                j.vram_now = j.vram_now.saturating_add(g.vram);
                j.sm_now += g.busy;
                j.sm_seen = true;
                backfill_gpu(j, g.busy, now_ns);
            }
            j.gpu_had = g.is_some();
            j.gpu_scan_ns = now_ns;
            j.gpu_read = true;
        }
        drm.end();
        mark(&mut self.prof_ns, 8, &mut pt);
    }

    /// Peaks, averages and active time from the held GPU readings (every tick).
    fn accumulate_gpu(&mut self) {
        for j in self.jobs.iter_mut().filter(|j| j.alive) {
            j.vram_peak = j.vram_peak.max(j.vram_now);
            if j.sm_seen {
                j.sm_sum += j.sm_now;
                j.sm_n += 1;
                if j.sm_now > 0.0 {
                    j.gpu_active_s += INTERVAL as f64;
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn sample_gpu(&mut self, _col: &mut Collector, _now: i64) {}

    /// macOS: GPU time of each job's process tree from the Apple GPU's user
    /// clients (every GPU_EVERY s), the sm series, and the GPU energy of the
    /// tick (`gpu_j`) split by each job's share of GPU time.
    #[cfg(target_os = "macos")]
    fn gpu_trees(&mut self, now: i64, gpu_j: f64) {
        let Some(agx) = self.agx.as_mut() else { return };
        if !self.jobs.iter().any(|j| j.alive) {
            return;
        }
        if now - self.last_gpu_query >= GPU_EVERY {
            self.last_gpu_query = now;
            let mut pt = sys::thread_cpu_ns();
            let now_ns = sys::mono_ns();
            let jobs = &self.jobs;
            agx.scan(now_ns, |pid| jobs.iter().position(|j| j.alive && j.tree.as_ref().is_some_and(|t| t.has(pid))));
            for (ji, j) in self.jobs.iter_mut().enumerate() {
                j.sm_now = 0.0;
                j.sm_seen = false;
                if !j.alive {
                    continue;
                }
                let fresh = (j.gpu_scan_ns > 0).then_some(j.gpu_scan_ns);
                let g = agx.job(ji, fresh);
                if let Some(g) = g {
                    j.sm_now = g.busy;
                    j.sm_seen = true;
                    backfill_gpu(j, g.busy, now_ns);
                }
                j.gpu_had = g.is_some();
                j.gpu_scan_ns = now_ns;
                j.gpu_read = true;
            }
            mark(&mut self.prof_ns, 9, &mut pt);
        }
        self.accumulate_gpu();
        // GPU time shares of the whole GPU; scaled down if they add up past it
        let total: f64 = self.jobs.iter().filter(|j| j.alive && j.sm_seen).map(|j| j.sm_now / 100.0).sum();
        let scale = if total > 1.0 { 1.0 / total } else { 1.0 };
        for j in self.jobs.iter_mut().filter(|j| j.alive && j.sm_seen) {
            let eg = gpu_j * j.sm_now / 100.0 * scale;
            j.e_gpu_j += eg;
            self.files.record(j, now, s::SM, j.sm_now.round() as i64);
            if eg > 0.0 {
                self.files.record(j, now, s::W, ((j.tick_e_j + eg) / INTERVAL as f64 * 10.0).round() as i64);
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn gpu_trees(&mut self, _now: i64, _gpu_j: f64) {
        let _ = GPU_EVERY;
    }

    // ------------------------------------------------------------ files

    fn finish(&mut self, j: &mut Job, now: i64) {
        self.files.flush_block(j);
        j.close();
        let mut b = String::new();
        summary_json(&mut b, j, now);
        b.push('\n');
        let path = self.files.dir.join(format!("{}.jsonl", month_name(now)));
        if let Ok(mut f) = sys::open_append(&path)
            && f.write_all(b.as_bytes()).is_ok()
        {
            let _ = sys::fsync(&f);
        }
        b.pop();
        self.recent.push(now, b);
    }

    /// Persist live accumulators so a daemon restart keeps job energy and peaks.
    fn persist(&mut self) {
        let mut b = String::new();
        for j in self.jobs.iter().filter(|j| j.alive) {
            let _ = writeln!(
                b,
                "{} {} {:.3} {:.3} {:.3} {} {} {:.1} {} {:.1}",
                j.unit, j.start, j.e_cpu_j, j.e_gpu_j, j.cores_max, j.mem_peak, j.vram_peak, j.sm_sum, j.sm_n, j.gpu_active_s
            );
        }
        // unchanged (no live jobs, most of the time): no rewrite, which is
        // two F_FULLFSYNCs on macOS
        if self.persisted.as_deref() == Some(b.as_str()) {
            return;
        }
        if sys::write_atomic(&self.files.dir, "live.state", b.as_bytes()).is_ok() {
            self.persisted = Some(b);
        }
    }

    fn restore(&self, j: &mut Job) {
        let Ok(data) = sys::read_file(self.files.dir.join("live.state"), 1 << 20) else { return };
        let data = String::from_utf8_lossy(&data);
        for line in data.split('\n') {
            let mut f = line.split(' ').filter(|s| !s.is_empty());
            if f.next() != Some(j.unit.as_str()) {
                continue;
            }
            let mut next = || f.next().unwrap_or("0");
            let st = next().parse().unwrap_or(j.start);
            if sys::sane_time(st) {
                j.start = st;
            }
            j.e_cpu_j = next().parse().unwrap_or(0.0);
            j.e_gpu_j = next().parse().unwrap_or(0.0);
            j.cores_max = next().parse().unwrap_or(0.0);
            j.mem_peak = next().parse().unwrap_or(0);
            j.vram_peak = next().parse().unwrap_or(0);
            j.sm_sum = next().parse().unwrap_or(0.0);
            j.sm_n = next().parse().unwrap_or(0);
            j.gpu_active_s = next().parse().unwrap_or(0.0);
            return;
        }
    }

    fn retention(&self, now: i64) {
        let cutoff = now.saturating_sub(self.retention_s);
        for name in sys::list_dir(&self.files.dir) {
            let old = if let Some(stem) = name.strip_suffix(".vjs") {
                let Ok(d) = stem.parse::<i64>() else { continue };
                d.saturating_add(86400) < cutoff
            } else if name.len() == 13 && name.ends_with(".jsonl") {
                // YYYY-MM.jsonl: drop when the whole month is past the cutoff
                let (Ok(y), Ok(m)) = (name[0..4].parse::<i32>(), name[5..7].parse::<i32>()) else { continue };
                let month_end = if m == 12 { month_start(y + 1, 1) } else { month_start(y, m + 1) };
                month_end < cutoff
            } else {
                false
            };
            if old {
                let _ = std::fs::remove_file(self.files.dir.join(&name));
            }
        }
    }

    // ------------------------------------------------------------ API

    /// Summaries of currently alive jobs for linking with coding-agent sessions.
    pub fn live_links(&self) -> Vec<JobLink> {
        let mut out = Vec::new();
        for j in self.jobs.iter().filter(|j| j.alive) {
            let mut pid = if j.tree_root > 0 { j.tree_root } else { j.lease.pid as i32 };
            if pid <= 0 {
                let mut buf = [0u8; 64];
                if let Some(txt) = read_text(&j.files[7], &mut buf)
                    && let Some(first) = txt.lines().next()
                    && let Ok(p) = first.trim().parse::<i32>()
                {
                    pid = p;
                }
            }
            let cpu_h = j.cpu.user_us.saturating_add(j.cpu.system_us) as f64 / 3.6e9;
            out.push(JobLink {
                lease: j.lease.id.clone(),
                label: j.lease.label.clone(),
                agent: j.lease.agent.clone(),
                repo: j.lease.repo.clone(),
                pid,
                cpu_h,
                mem_peak: j.mem_peak,
            });
        }
        out
    }

    /// JSON for the 'j' request: `{"live":[...],"done":[...]}`, with summaries
    /// of jobs that ended at or after `since` (none when `since` is 0).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn write_json(&self, out: &mut String, since: i64) {
        self.write_json_with_agents(out, since, &[]);
    }

    /// Same as `write_json`, tagging live jobs matched to an agent session.
    pub fn write_json_with_agents(&self, out: &mut String, since: i64, agents: &[AgentLink]) {
        let now = sys::now();
        out.push_str("{\"live\":[");
        for (i, j) in self.jobs.iter().filter(|j| j.alive).enumerate() {
            if i > 0 {
                out.push(',');
            }
            let al = agents.iter().find(|a| !a.lease.is_empty() && a.lease == j.lease.id);
            live_json_with_agent(out, j, now, al);
        }
        out.push_str("],\"done\":[");
        // from memory; only a request reaching back past 25 h reads the files
        if since > 0 && !self.recent.write(since, out) {
            append_summaries(&self.files.dir, since, out);
        }
        // agent-coord is optional: say whether its state file exists
        let found = std::fs::metadata(self.agent_coord_dir.join("state.json")).is_ok();
        out.push_str(if found { "],\"agent_coord\":true}" } else { "],\"agent_coord\":false}" });
    }

    /// The `j` answer with `proto::JOBS_GROUPS`: the running jobs and, in
    /// place of every finished one, their totals by label since `since`
    /// (`groups`), and `oldest`, the end of the oldest finished job kept
    /// when the files keep less than asked.
    pub fn write_groups_json(&mut self, out: &mut String, since: i64, agents: &[AgentLink]) {
        let now = sys::now();
        out.push_str("{\"live\":[");
        for (i, j) in self.jobs.iter().filter(|j| j.alive).enumerate() {
            if i > 0 {
                out.push(',');
            }
            let al = agents.iter().find(|a| !a.lease.is_empty() && a.lease == j.lease.id);
            live_json_with_agent(out, j, now, al);
        }
        let _ = write!(out, "],\"from\":{since}");
        let fresh = matches!(&self.groups_cache, Some((s, at, _)) if (s - since).abs() < 300 && now - at < 60);
        if !fresh {
            let mut g = String::new();
            groups_json(&self.files.dir, since, &mut g);
            self.groups_cache = Some((since, now, g));
        }
        if let Some((_, _, g)) = &self.groups_cache {
            out.push_str(g);
        }
        let found = std::fs::metadata(self.agent_coord_dir.join("state.json")).is_ok();
        out.push_str(if found { ",\"agent_coord\":true}" } else { ",\"agent_coord\":false}" });
    }

    /// Series of one job (lease id or unit) as a query result (tier "job").
    pub fn series(&self, key: &str) -> QueryResult {
        let live = self.jobs.iter().rev().find(|j| j.lease.id == key || j.unit == key);
        let mut res = read_job_series(&self.files.dir, key, live.map_or(0, |j| j.start));
        if let Some(j) = live
            && j.block_used
        {
            for (si, (col, &scale)) in j.block.iter().zip(&SERIES_SCALES).enumerate() {
                let vals = col.iter().map(|&x| if x == i32::MIN { MISSING } else { x as i64 });
                res.add_raw_slots(si, j.block_start, INTERVAL, vals, scale);
            }
        }
        res
    }

    /// Flush blocks and persist live accumulators (also done on Drop).
    /// A reloaded `[retention] jobs` (used from the next daily pass).
    pub fn set_retention(&mut self, secs: i64) {
        self.retention_s = secs;
    }

    pub fn shutdown(&mut self) {
        if self.shut {
            return;
        }
        self.shut = true;
        self.persist();
        for j in &mut self.jobs {
            self.files.flush_block(j);
            j.close();
        }
    }

    /// Tracked jobs (live and recently ended), for bench-jobs.
    pub fn job_count(&self) -> usize {
        self.jobs.len()
    }

    /// Thread CPU ns per phase since the last reset, for bench-jobs.
    pub fn profile(&self) -> Vec<(&'static str, u64)> {
        PROF_NAMES.iter().copied().zip(self.prof_ns).collect()
    }

    pub fn reset_profile(&mut self) {
        self.prof_ns = [0; NPROF];
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A job's GPU clients appeared since its previous scan (or its discovery):
/// their busy time was measured over the ticks since then, which held no
/// reading. Count those ticks too, so a short job's GPU time is not cut by
/// the scan phase. Not for NVML (instantaneous readings).
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
fn backfill_gpu(j: &mut Job, busy: f64, now_ns: u64) {
    if j.gpu_had || j.gpu_scan_ns == 0 {
        return;
    }
    let ticks = now_ns.saturating_sub(j.gpu_scan_ns) / (INTERVAL as u64 * 1_000_000_000);
    let extra = ticks.saturating_sub(1).min(GPU_EVERY as u64 / INTERVAL as u64);
    j.sm_sum += busy * extra as f64;
    j.sm_n += extra;
    if busy > 0.0 {
        j.gpu_active_s += (extra * INTERVAL as u64) as f64;
    }
}

fn sample_job(files: &mut Files, j: &mut Job, now_ns: u64) {
    let mut buf = [0u8; 4096];
    let dt = if j.prev_ns > 0 { now_ns.saturating_sub(j.prev_ns) as f64 / 1e9 } else { 0.0 };
    j.cpu_delta_us = 0.0;
    let now = sys::now();
    let Some(cpu_text) = read_text(&j.files[0], &mut buf) else {
        j.alive = false;
        return;
    };
    j.last_seen = now;
    let cs = parse::parse_cpu_stat(cpu_text);
    record_cpu(files, j, now, dt, cs);
    let num = |t: &str| parse::parse_u64(t.trim_matches([' ', '\n']));
    if let Some(cur) = read_text(&j.files[1], &mut buf).and_then(num) {
        record_mem(files, j, now, cur);
    }
    if let Some(pk) = read_text(&j.files[2], &mut buf).and_then(num) {
        j.mem_peak = j.mem_peak.max(pk);
    }
    if let Some(m) = read_text(&j.files[3], &mut buf) {
        record_io(files, j, now, dt, parse::parse_io_stat(m));
    }
    for k in 0..3 {
        let Some(text) = read_text(&j.files[4 + k], &mut buf) else { continue };
        let Some(v) = parse::parse_pressure(text).some_us else { continue };
        if j.psi_base[k].is_none() {
            j.psi_base[k] = Some(v);
        }
        if let Some(p) = j.prev_psi[k]
            && dt > 0.0
        {
            let pct = (v.saturating_sub(p) as f64 / (dt * 1e4)).min(100.0);
            files.record(j, now, s::PSI_CPU + k, pct.round() as i64);
        }
        j.prev_psi[k] = Some(v);
        j.psi_us[k] = v;
    }
    j.prev_ns = now_ns;
}

/// Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline.
fn record_cpu(files: &mut Files, j: &mut Job, now: i64, dt: f64, cs: CpuStat) {
    if j.cpu_base.is_none() {
        j.cpu_base = Some(cs);
    }
    if let Some(p) = j.prev_cpu
        && dt > 0.0
    {
        let d = cs.usage_us.saturating_sub(p.usage_us) as f64;
        j.cpu_delta_us = d;
        let cores = d / 1e6 / dt;
        files.record(j, now, s::CPU, (cores * 100.0).round() as i64);
        let sys_cores = cs.system_us.saturating_sub(p.system_us) as f64 / 1e6 / dt;
        files.record(j, now, s::CPU_SYS, (sys_cores * 100.0).round() as i64);
        j.cores_max = j.cores_max.max(cores);
        let b = (cores * 4.0).round().min(255.0) as usize;
        j.hist[b] += 1;
        j.spark[j.spark_head] = cores as f32;
        j.spark_head = (j.spark_head + 1) % j.spark.len();
    }
    j.prev_cpu = Some(cs);
    j.cpu = cs;
}

/// Memory in use now (bytes): the mem series, average and peak.
fn record_mem(files: &mut Files, j: &mut Job, now: i64, cur: u64) {
    files.record(j, now, s::MEM, (cur >> 20) as i64);
    j.mem_sum += cur as f64;
    j.mem_n += 1;
    j.mem_peak = j.mem_peak.max(cur);
}

/// Cumulative disk bytes read and written: the io.r and io.w series.
fn record_io(files: &mut Files, j: &mut Job, now: i64, dt: f64, io: [u64; 2]) {
    if j.io_base.is_none() {
        j.io_base = Some(io);
    }
    if let Some(p) = j.prev_io
        && dt > 0.0
    {
        files.record(j, now, s::IO_R, crate::collect::kib_per_s(io[0].saturating_sub(p[0]), dt) as i64);
        files.record(j, now, s::IO_W, crate::collect::kib_per_s(io[1].saturating_sub(p[1]), dt) as i64);
    }
    j.prev_io = Some(io);
    j.io = io;
}

// ---------------------------------------------------------------- macOS process trees

fn tree_unit(l: &Lease) -> String {
    if !l.run_unit.is_empty() {
        l.run_unit.clone()
    } else if !l.unit.is_empty() {
        l.unit.clone()
    } else {
        format!("pid-{}", l.pid)
    }
}

/// The lease's pid changed (a restarted unit or pidfile): follow the new
/// tree; the job's totals keep counting.
fn restart_tree(j: &mut Job, l: &Lease) {
    j.tree_root = l.pid as i32;
    j.tree_start = 0;
    if let Some(t) = j.tree.as_mut() {
        t.members.clear();
    }
    j.unit = short(&tree_unit(l));
}

fn sample_tree(files: &mut Files, table: &ProcTable, reader: &mut RusageReader, j: &mut Job, now: i64, now_ns: u64) {
    if j.tree_start == 0 {
        if let Some(p) = table.procs.iter().find(|p| p.pid == j.tree_root) {
            j.tree_start = p.start_us;
        }
        if j.tree_start == 0 {
            j.alive = false;
            return;
        }
    }
    let Some(mut tr) = j.tree.take() else { return };
    let ok = tr.sample(&table.procs, j.tree_root, j.tree_start, |pid| reader.read(pid));
    let (u, sy, rd, wr, e, mem, has_e) = (tr.u, tr.s, tr.rd, tr.wr, tr.e, tr.mem, tr.has_e);
    j.tree = Some(tr);
    if !ok {
        j.alive = false;
        return;
    }
    j.last_seen = now;
    let dt = if j.prev_ns > 0 { now_ns.saturating_sub(j.prev_ns) as f64 / 1e9 } else { 0.0 };
    j.cpu_delta_us = 0.0;
    // a root older than the grant (hold --pid of a shell): its earlier CPU
    // time is not the job's
    if j.cpu_base.is_none() {
        let root_s = j.tree_start as f64 / 1e6;
        if j.lease.granted > 0.0 && root_s < j.lease.granted - 2.0 {
            j.life_base = [u, sy];
        }
    }
    let user_us = u.saturating_sub(j.life_base[0]) / 1000;
    let sys_us = sy.saturating_sub(j.life_base[1]) / 1000;
    record_cpu(files, j, now, dt, CpuStat { usage_us: user_us + sys_us, user_us, system_us: sys_us });
    record_mem(files, j, now, mem);
    record_io(files, j, now, dt, [rd, wr]);
    j.tick_e_j = 0.0;
    if has_e {
        if let Some(e0) = j.prev_e
            && dt > 0.0
        {
            let ej = e.saturating_sub(e0) as f64 / 1e9;
            j.e_cpu_j += ej;
            j.tick_e_j = ej;
            files.record(j, now, s::W, (ej / dt * 10.0).round() as i64);
        }
        j.prev_e = Some(e);
    }
    j.prev_ns = now_ns;
}

/// One process of the system process table (macOS KERN_PROC_ALL).
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    pub start_us: u64,
}

/// Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and
/// of its reaped children), disk bytes, energy nJ, and its footprint now.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub u: u64,
    pub s: u64,
    pub cu: u64,
    pub cs: u64,
    pub rd: u64,
    pub wr: u64,
    pub e: u64,
    pub mem: u64,
    pub has_e: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct Member {
    pid: i32,
    ppid: i32,
    start_us: u64,
    usage: Usage,
    // CPU already counted for vanished children that the parent's reaped
    // child time has not absorbed yet
    cred_u: u64,
    cred_s: u64,
    read_ok: bool,
}

pub const MAX_MEMBERS: usize = 4096;

/// A lease's process tree: its members at the last tick and monotonic totals.
///
/// CPU is exact for processes reaped inside the tree: a vanished member's
/// last counted time becomes a credit of its parent that offsets the jump of
/// the parent's child time when it reaps it. Disk bytes and energy are own
/// counters only: a child's activity after its last sample (and all of a
/// child that lived less than one 2 s tick) is not counted. Processes that
/// leave the tree (reparented to launchd) stop counting.
#[derive(Default)]
pub struct Tree {
    members: Vec<Member>,
    next: Vec<Member>,
    pub u: u64,
    pub s: u64,
    pub rd: u64,
    pub wr: u64,
    pub e: u64,
    pub mem: u64,
    pub has_e: bool,
}

/// Index of the member with `pid` in `list` (sorted by pid).
fn by_pid(list: &[Member], pid: i32) -> Option<usize> {
    let i = list.partition_point(|m| m.pid < pid);
    (i < list.len() && list[i].pid == pid).then_some(i)
}

fn find_in(list: &[Member], pid: i32, start_us: u64) -> Option<usize> {
    by_pid(list, pid).filter(|&i| list[i].start_us == start_us)
}

impl Tree {
    /// `pid` was a member at the last sample.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn has(&self, pid: i32) -> bool {
        by_pid(&self.members, pid).is_some()
    }

    /// Walk the tree of `root` in `procs` (sorted by ppid, then pid) and add
    /// what its members used since the last call. `read(pid)` gives a
    /// process's counters or None when it cannot be read. False: the root is
    /// gone (or its pid now names another process).
    pub fn sample(&mut self, procs: &[ProcEntry], root: i32, root_start_us: u64, mut read: impl FnMut(i32) -> Option<Usage>) -> bool {
        let Some(re) = procs.iter().find(|p| p.pid == root) else { return false };
        if re.start_us != root_start_us {
            return false;
        }
        let mut next = std::mem::take(&mut self.next);
        next.clear();
        next.push(Member { pid: re.pid, ppid: re.ppid, start_us: re.start_us, ..Default::default() });
        // breadth of the walk: members are appended in visit order
        let mut k = 0;
        while k < next.len() {
            let pid = next[k].pid;
            // children: the run of entries whose ppid is pid
            let mut i = procs.partition_point(|p| p.ppid < pid);
            while i < procs.len() && procs[i].ppid == pid {
                let ch = procs[i];
                i += 1;
                if ch.pid == pid || ch.pid <= 0 {
                    continue;
                }
                if next.len() >= MAX_MEMBERS {
                    break;
                }
                next.push(Member { pid: ch.pid, ppid: ch.ppid, start_us: ch.start_us, ..Default::default() });
            }
            k += 1;
        }
        next.sort_unstable_by_key(|m| m.pid);
        for m in next.iter_mut() {
            if let Some(u) = read(m.pid) {
                m.usage = u;
                m.read_ok = true;
            } else if let Some(o) = find_in(&self.members, m.pid, m.start_us) {
                // unreadable now: keep the last counters
                m.usage = self.members[o].usage;
                m.usage.mem = 0;
            }
        }
        // members that vanished: their counted CPU goes to the parent's credit
        for o in &self.members {
            if find_in(&next, o.pid, o.start_us).is_some() {
                continue;
            }
            if let Some(p) = by_pid(&next, o.ppid) {
                let p = &mut next[p];
                p.cred_u = p.cred_u.saturating_add(o.usage.u.saturating_add(o.usage.cu).saturating_add(o.cred_u));
                p.cred_s = p.cred_s.saturating_add(o.usage.s.saturating_add(o.usage.cs).saturating_add(o.cred_s));
            }
        }
        let mut mem = 0u64;
        let mut has_e = false;
        for m in next.iter_mut() {
            let o = match find_in(&self.members, m.pid, m.start_us) {
                Some(i) => self.members[i],
                None => Member::default(),
            };
            let mut dcu = m.usage.cu.saturating_sub(o.usage.cu);
            let cred = o.cred_u.saturating_add(m.cred_u);
            let take = dcu.min(cred);
            dcu -= take;
            m.cred_u = cred - take;
            self.u = self.u.saturating_add(m.usage.u.saturating_sub(o.usage.u).saturating_add(dcu));
            let mut dcs = m.usage.cs.saturating_sub(o.usage.cs);
            let cred = o.cred_s.saturating_add(m.cred_s);
            let take = dcs.min(cred);
            dcs -= take;
            m.cred_s = cred - take;
            self.s = self.s.saturating_add(m.usage.s.saturating_sub(o.usage.s).saturating_add(dcs));
            self.rd = self.rd.saturating_add(m.usage.rd.saturating_sub(o.usage.rd));
            self.wr = self.wr.saturating_add(m.usage.wr.saturating_sub(o.usage.wr));
            self.e = self.e.saturating_add(m.usage.e.saturating_sub(o.usage.e));
            if m.read_ok {
                mem = mem.saturating_add(m.usage.mem);
            }
            has_e |= m.usage.has_e;
        }
        self.mem = mem;
        self.has_e = has_e;
        self.next = std::mem::replace(&mut self.members, next);
        true
    }
}

/// The process table (macOS): one KERN_PROC_ALL snapshot, sorted by ppid.
#[derive(Default)]
pub(crate) struct ProcTable {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // only the macOS load() fills it
    raw: Vec<u8>,
    pub(crate) procs: Vec<ProcEntry>,
}

impl ProcTable {
    fn has(&self, pid: i32) -> bool {
        self.procs.iter().any(|p| p.pid == pid)
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn load(&mut self) -> bool {
        false
    }

    /// struct kinfo_proc (LP64, arm64 and x86_64): 648 bytes;
    /// kp_proc.p_starttime (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560.
    #[cfg(target_os = "macos")]
    pub(crate) fn load(&mut self) -> bool {
        const KP: usize = 648;
        self.procs.clear();
        let mut mib = [1 as libc::c_int, 14, 0]; // CTL_KERN, KERN_PROC, KERN_PROC_ALL
        let sysctl = |mib: &mut [libc::c_int; 3], buf: *mut libc::c_void, len: &mut usize| unsafe {
            libc::sysctl(mib.as_mut_ptr(), 3, buf, len, std::ptr::null_mut(), 0)
        };
        for _ in 0..4 {
            let mut need = 0usize;
            if self.raw.len() < 64 * KP {
                if sysctl(&mut mib, std::ptr::null_mut(), &mut need) != 0 {
                    return false;
                }
                self.raw.resize(need + need / 4 + 16 * KP, 0);
            }
            let mut len = self.raw.len();
            if sysctl(&mut mib, self.raw.as_mut_ptr() as *mut libc::c_void, &mut len) != 0 {
                // ENOMEM: the table grew past the buffer
                need = 0;
                if sysctl(&mut mib, std::ptr::null_mut(), &mut need) != 0 {
                    return false;
                }
                let n = (need + need / 4).max(self.raw.len() * 2);
                self.raw.resize(n, 0);
                continue;
            }
            let rd32 = |r: &[u8], o: usize| i32::from_le_bytes(r[o..o + 4].try_into().unwrap());
            for r in self.raw[..len].as_chunks::<KP>().0 {
                let sec = i64::from_le_bytes(r[0..8].try_into().unwrap());
                let usec = rd32(r, 8);
                self.procs.push(ProcEntry { pid: rd32(r, 40), ppid: rd32(r, 560), start_us: (sec.max(0) as u64) * 1_000_000 + usec.max(0) as u64 });
            }
            self.procs.sort_unstable_by_key(|p| (p.ppid, p.pid));
            return true;
        }
        false
    }
}

/// proc_pid_rusage reader (macOS): v6 for energy, v4 before macOS 14.
pub(crate) struct RusageReader {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    tb_num: u64,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    tb_den: u64,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    v6_ok: bool,
}

impl RusageReader {
    pub(crate) fn new() -> Self {
        #[allow(unused_mut)]
        let mut r = RusageReader { tb_num: 1, tb_den: 1, v6_ok: false };
        #[cfg(target_os = "macos")]
        {
            use crate::collect::darwin as d;
            let mut tb = d::TimebaseInfo::default();
            if unsafe { d::mach_timebase_info(&mut tb) } == 0 && tb.denom > 0 {
                r.tb_num = tb.numer as u64;
                r.tb_den = tb.denom as u64;
            }
        }
        r
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn read(&mut self, _pid: i32) -> Option<Usage> {
        None
    }

    /// One process's rusage as a helper `P` row: user+system CPU in ns, and
    /// energy from ri_energy_nj (v6), else ri_billed_energy (None when
    /// neither is set). None: not readable.
    #[cfg(target_os = "macos")]
    pub(crate) fn proc_row(&mut self, pid: i32, ri: &mut crate::collect::darwin::RusageV6) -> Option<crate::macos_helper::ProcRow> {
        let v6 = self.raw(pid, ri)?;
        let f = &ri.f;
        let cpu_ns = (f[0].saturating_add(f[1]) as u128 * self.tb_num as u128 / self.tb_den as u128).min(u64::MAX as u128) as u64;
        let energy_nj = if v6 && f[40] > 0 {
            Some(f[40])
        } else if f[31] > 0 {
            Some(f[31])
        } else {
            None
        };
        Some(crate::macos_helper::ProcRow { pid, start: f[8], cpu_ns, mem: f[7], rd: f[16], wr: f[17], energy_nj })
    }

    /// proc_pid_rusage of `pid` into `ri`: v6 (Some(true)), else v4 (macOS
    /// before 14 has no v6; v4 lacks ri_energy_nj). Once v6 worked, a
    /// failure means no access: no second call. None: not readable.
    #[cfg(target_os = "macos")]
    fn raw(&mut self, pid: i32, ri: &mut crate::collect::darwin::RusageV6) -> Option<bool> {
        use crate::collect::darwin as d;
        // SAFETY: ri is larger than any SDK's rusage_info_v6.
        if unsafe { d::proc_pid_rusage(pid, 6, ri) } == 0 {
            self.v6_ok = true;
            return Some(true);
        }
        // SAFETY: as above.
        if self.v6_ok || unsafe { d::proc_pid_rusage(pid, 4, ri) } != 0 {
            return None;
        }
        Some(false)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn read(&mut self, pid: i32) -> Option<Usage> {
        let mut ri = crate::collect::darwin::RusageV6 { uuid: [0; 16], f: [0; 80] };
        let v6 = self.raw(pid, &mut ri)?;
        let f = &ri.f;
        let ns = |x: u64| x.saturating_mul(self.tb_num) / self.tb_den;
        Some(Usage { u: ns(f[0]), s: ns(f[1]), cu: ns(f[10]), cs: ns(f[11]), rd: f[16], wr: f[17], e: if v6 { f[40] } else { 0 }, mem: f[7], has_e: v6 })
    }
}

#[cfg(target_os = "linux")]
fn cached_job_of_pid(jobs: &[Job], cache: &mut Vec<(u32, Option<usize>)>, pid: u32) -> Option<usize> {
    if let Some(&(_, ji)) = cache.iter().find(|&&(p, _)| p == pid) {
        return ji;
    }
    let ji = job_of_pid(jobs, pid);
    cache.push((pid, ji));
    ji
}

#[cfg(target_os = "linux")]
fn job_of_pid(jobs: &[Job], pid: u32) -> Option<usize> {
    let mut buf = [0u8; 512];
    let k = crate::procs::read_proc(i32::try_from(pid).ok()?, b"/cgroup", &mut buf)?;
    let text = std::str::from_utf8(&buf[..k]).ok()?;
    let cg = parse::cgroup_v2_path(text)?;
    jobs.iter().position(|j| j.alive && cg.contains(j.unit.as_str()))
}

fn parse_lease(x: &Value) -> Option<Lease> {
    if !matches!(x, Value::Obj(_)) {
        return None;
    }
    let mut l = Lease {
        id: short(x.str_of("id")),
        agent: short(x.str_of("agent")),
        label: short(x.str_of("label")),
        repo: short(x.str_of("repo")),
        run_unit: short(x.str_of("run_unit")),
        unit: short(x.str_of("unit")),
        pid: match x.num_of("pid") {
            Some(p) if (1.0..=i32::MAX as f64).contains(&p) => p as i64,
            _ => 0,
        },
        cores: x.num_of("cores").unwrap_or(0.0),
        mem: x.num_of("mem").unwrap_or(0.0),
        granted: x.num_of("granted").unwrap_or(0.0),
        ..Default::default()
    };
    if let Some(items) = x.get("locks").and_then(Value::as_arr) {
        for s in items.iter().filter_map(Value::as_str) {
            if s == "gpu" {
                l.gpu_lock = true;
            }
            let sep = if l.locks.is_empty() { 0 } else { 1 };
            if l.locks.len() + sep + s.len() > STR_MAX {
                break;
            }
            if sep == 1 {
                l.locks.push(',');
            }
            l.locks.push_str(s);
        }
    }
    if l.id.is_empty() { None } else { Some(l) }
}

/// The text of the top-level "leases": [...] array of agent-coord's state.json.
pub fn leases_slice(data: &str) -> Option<&str> {
    let b = data.as_bytes();
    let at = data.find("\"leases\"")?;
    let mut i = at + 8;
    while i < b.len() && b[i] != b'[' {
        if !matches!(b[i], b' ' | b':' | b'\n' | b'\t' | b'\r') {
            return None;
        }
        i += 1;
    }
    let start = i;
    let mut depth = 0usize;
    let mut in_str = false;
    while i < b.len() {
        let ch = b[i];
        if in_str {
            if ch == b'\\' {
                i += 1;
            } else if ch == b'"' {
                in_str = false;
            }
        } else {
            match ch {
                b'"' => in_str = true,
                b'[' | b'{' => depth += 1,
                b']' | b'}' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(&data[start..=i]);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------- JSON

fn kv(b: &mut String, key: &str, v: std::fmt::Arguments) {
    b.push(',');
    json::write_str(b, key);
    b.push(':');
    let _ = b.write_fmt(v);
}

fn cores_p95(j: &Job) -> f64 {
    let n: u64 = j.hist.iter().map(|&x| x as u64).sum();
    if n == 0 {
        return 0.0;
    }
    let target = (n * 95).div_ceil(100);
    let mut acc = 0u64;
    for (i, &x) in j.hist.iter().enumerate() {
        acc += x as u64;
        if acc >= target {
            return i as f64 / 4.0;
        }
    }
    j.cores_max
}

fn common_json(b: &mut String, j: &Job, now: i64) {
    b.push_str("{\"v\":1,\"lease\":");
    json::write_str(b, &j.lease.id);
    b.push_str(",\"unit\":");
    json::write_str(b, &j.unit);
    b.push_str(",\"label\":");
    json::write_str(b, &j.lease.label);
    b.push_str(",\"as\":");
    json::write_str(b, &j.lease.agent);
    b.push_str(",\"repo\":");
    json::write_str(b, &j.lease.repo);
    b.push_str(",\"locks\":");
    json::write_str(b, &j.lease.locks);
    kv(b, "start", format_args!("{}", j.start));
    kv(b, "wall", format_args!("{}", now - j.start));
    kv(b, "res_cores", format_args!("{:.2}", j.lease.cores));
    kv(b, "res_mem", format_args!("{:.0}", j.lease.mem));
    let base = j.cpu_base.unwrap_or(j.cpu);
    let user_s = j.cpu.user_us.saturating_sub(base.user_us) as f64 / 1e6;
    let sys_s = j.cpu.system_us.saturating_sub(base.system_us) as f64 / 1e6;
    // CPU time since the cgroup was created when we saw it from the start
    let total_user = j.cpu.user_us as f64 / 1e6;
    let total_sys = j.cpu.system_us as f64 / 1e6;
    kv(b, "cpu_user_s", format_args!("{total_user:.1}"));
    kv(b, "cpu_sys_s", format_args!("{total_sys:.1}"));
    kv(b, "cpu_seen_s", format_args!("{:.1}", user_s + sys_s));
    let wall = (now - j.start).max(1) as f64;
    // without a grant time the cgroup may predate what we saw: use observed CPU only
    let avg = if j.lease.granted > 0.0 { (total_user + total_sys) / wall } else { (user_s + sys_s) / (now - j.seen_start).max(1) as f64 };
    kv(b, "cores_avg", format_args!("{avg:.2}"));
    kv(b, "cores_p95", format_args!("{:.2}", cores_p95(j)));
    kv(b, "cores_max", format_args!("{:.2}", j.cores_max));
    kv(b, "mem_peak", format_args!("{}", j.mem_peak));
    kv(b, "mem_avg", format_args!("{:.0}", if j.mem_n > 0 { j.mem_sum / j.mem_n as f64 } else { 0.0 }));
    kv(b, "io_r", format_args!("{}", j.io[0]));
    kv(b, "io_w", format_args!("{}", j.io[1]));
    if j.tree.is_some() {
        // macOS process trees: no pressure, no VRAM; GPU time when the
        // Apple GPU was read
        for k in ["psi_cpu_s", "psi_mem_s", "psi_io_s", "vram_peak"] {
            kv(b, k, format_args!("null"));
        }
        if j.gpu_read {
            kv(b, "sm_avg", format_args!("{:.1}", if j.sm_n > 0 { j.sm_sum / j.sm_n as f64 } else { 0.0 }));
            kv(b, "gpu_active_s", format_args!("{:.0}", j.gpu_active_s));
        } else {
            kv(b, "sm_avg", format_args!("null"));
            kv(b, "gpu_active_s", format_args!("null"));
        }
    } else {
        kv(b, "psi_cpu_s", format_args!("{:.1}", j.psi_us[0] as f64 / 1e6));
        kv(b, "psi_mem_s", format_args!("{:.1}", j.psi_us[1] as f64 / 1e6));
        kv(b, "psi_io_s", format_args!("{:.1}", j.psi_us[2] as f64 / 1e6));
        kv(b, "vram_peak", format_args!("{}", j.vram_peak));
        kv(b, "sm_avg", format_args!("{:.1}", if j.sm_n > 0 { j.sm_sum / j.sm_n as f64 } else { 0.0 }));
        kv(b, "gpu_active_s", format_args!("{:.0}", j.gpu_active_s));
    }
    kv(b, "e_cpu_wh", format_args!("{:.3}", j.e_cpu_j / 3600.0));
    kv(b, "e_gpu_wh", format_args!("{:.3}", j.e_gpu_j / 3600.0));
    kv(b, "e_wh", format_args!("{:.3}", (j.e_cpu_j + j.e_gpu_j) / 3600.0));
}

fn summary_json(b: &mut String, j: &Job, now: i64) {
    common_json(b, j, now);
    kv(b, "end", format_args!("{now}"));
    b.push('}');
}

#[cfg(test)]
fn live_json(b: &mut String, j: &Job, now: i64) {
    live_json_with_agent(b, j, now, None);
}

fn live_json_with_agent(b: &mut String, j: &Job, now: i64, agent: Option<&AgentLink>) {
    common_json(b, j, now);
    if let Some(a) = agent {
        if !a.kind.is_empty() {
            b.push_str(",\"agent_kind\":");
            json::write_str(b, &a.kind);
        }
        if !a.session.is_empty() {
            b.push_str(",\"agent_session\":");
            json::write_str(b, &a.session);
        }
    }
    b.push_str(",\"now\":{");
    let mut first = true;
    for si in 0..NS {
        if j.last[si] == MISSING {
            continue;
        }
        if !first {
            b.push(',');
        }
        first = false;
        json::write_str(b, SERIES_NAMES[si]);
        let _ = write!(b, ":{}", j.last[si] as f64 / SERIES_SCALES[si] as f64);
    }
    b.push_str("},\"spark\":[");
    for i in 0..j.spark.len() {
        if i > 0 {
            b.push(',');
        }
        let x = j.spark[(j.spark_head + i) % j.spark.len()];
        if x.is_nan() {
            b.push_str("null");
        } else {
            let _ = write!(b, "{x:.2}");
        }
    }
    b.push_str("]}");
}

// ---------------------------------------------------------------- reading

/// Iterates the CRC-checked frames of a .vjs file; stops at a torn or bad frame.
pub struct FrameIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> FrameIter<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        FrameIter { data, pos: 0 }
    }
}

impl<'a> Iterator for FrameIter<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        let rest = &self.data[self.pos..];
        if rest.len() < 8 {
            return None;
        }
        let len = u32::from_le_bytes(rest[0..4].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(rest[4..8].try_into().unwrap());
        if len > rest.len() - 8 {
            return None;
        }
        let payload = &rest[8..8 + len];
        if codec::crc32(payload) != crc {
            return None;
        }
        self.pos += 8 + len;
        Some(payload)
    }
}

/// Every block of job `key` (lease id or unit) from jobs/*.vjs, as a query
/// result at 2 s steps (coarser when the span exceeds ~4000 buckets).
pub fn read_job_series(dir: &Path, key: &str, start_hint: i64) -> QueryResult {
    let mut days: Vec<i64> = sys::list_dir(dir)
        .iter()
        .filter_map(|n| n.strip_suffix(".vjs")?.parse::<i64>().ok())
        .filter(|&d| sys::sane_time(d) && !(start_hint > 0 && d.saturating_add(86400) < start_hint))
        .collect();
    days.sort_unstable();
    let (mut lo, mut hi) = (i64::MAX, i64::MIN);
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    for d in days {
        let Ok(data) = sys::read_file(dir.join(format!("{d}.vjs")), 1 << 30) else { continue };
        for payload in FrameIter::new(&data) {
            let mut r = Reader::new(payload);
            let (Ok(lease), Ok(unit)) = (r.vstr(), r.vstr()) else { continue };
            if lease != key.as_bytes() && unit != key.as_bytes() {
                continue;
            }
            let Ok(st) = r.i64le() else { continue };
            // a CRC-valid block with an absurd start would overflow below
            if !sys::sane_time(st) {
                continue;
            }
            lo = lo.min(st);
            hi = hi.max(st.saturating_add(BLOCK_SLOTS as i64 * IV));
            blocks.push(payload.to_vec());
        }
    }
    if start_hint > 0 && sys::sane_time(start_hint) {
        lo = lo.min(start_hint - start_hint.rem_euclid(IV));
        hi = hi.max(sys::now() + IV);
    }
    if lo > hi {
        lo = 0;
        hi = IV;
    }
    // keep at most ~4000 buckets
    let span = hi.saturating_sub(lo);
    let step = IV.max((span.saturating_add(3999)) / 4000).min(u32::MAX as i64 / 2) as u32;
    let step = step + (INTERVAL - step % INTERVAL) % INTERVAL;
    let mut res = QueryResult::new(&SERIES_NAMES, lo, hi, step, "job");
    for (sr, &scale) in res.series.iter_mut().zip(&SERIES_SCALES) {
        sr.scale = scale;
    }
    let mut u = Vec::new();
    let mut col = [0i64; BLOCK_SLOTS];
    for payload in &blocks {
        let mut r = Reader::new(payload);
        let hdr = (|| Ok::<_, codec::Corrupt>((r.vstr()?, r.vstr()?, r.i64le()?, r.u32le()?, r.u32le()?, r.varint()?)))();
        let Ok((_, _, st, iv, n, ns)) = hdr else { continue };
        if n as usize != BLOCK_SLOTS || iv != INTERVAL {
            continue;
        }
        for _ in 0..ns {
            let Ok(name) = r.vstr() else { break };
            let Ok(scale) = r.varint() else { break };
            if codec::decode_column(&mut r, &mut col, &mut u).is_err() {
                break;
            }
            if scale == 0 || scale > u32::MAX as u64 {
                continue;
            }
            if let Some(si) = SERIES_NAMES.iter().position(|sn| sn.as_bytes() == name) {
                res.add_raw_slots(si, st, iv, col.iter().copied(), scale as u32);
            }
        }
    }
    res
}

/// Unix time of a lease's grant (a float from state.json), or `now` when it
/// is missing or not a plausible time.
fn grant_time(granted: f64, now: i64) -> i64 {
    if !(granted > 0.0) {
        return now;
    }
    let t = granted as i64;
    if sys::sane_time(t) { t } else { now }
}

/// Latest time month_name handles: the end of year 9999.
const MAX_MONTH_TS: i64 = 253_402_300_799;

/// "YYYY-MM" (UTC) of a timestamp.
pub fn month_name(ts: i64) -> String {
    let (y, m, _) = crate::agents::parse::civil_from_days(ts.clamp(0, MAX_MONTH_TS) / 86400);
    format!("{y:04}-{m:02}")
}

/// Unix time of the first second of month `m` (1-12) of year `y`, UTC.
fn month_start(y: i32, m: i32) -> i64 {
    crate::agents::parse::days_from_civil(y as i64, m as i64, 1) * 86400
}

/// Append summary objects (comma-separated) of jobs that ended at or after `since`.
pub fn append_summaries(dir: &Path, since: i64, out: &mut String) {
    let mut first = true;
    for_each_summary(dir, since, |_, line| {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(line);
    });
}

/// Most labels a `groups` answer lists (the most energy first).
const MAX_GROUPS: usize = 200;

/// `,"groups":[...]` (and `,"oldest":T`): the finished jobs that ended at
/// or after `since`, summed by label.
fn groups_json(dir: &Path, since: i64, out: &mut String) {
    #[derive(Default)]
    struct G {
        jobs: u64,
        wall: f64,
        used_core_s: f64,
        res_core_s: f64,
        p95_max: f64,
        mem_peak: f64,
        vram_peak: f64,
        gpu_s: f64,
        e_gpu_wh: f64,
        wh: f64,
        last: i64,
    }
    let mut by: std::collections::HashMap<String, G> = std::collections::HashMap::new();
    for_each_summary(dir, since, |end, line| {
        let Ok(v) = crate::json::parse(line) else { return };
        let n = |k: &str| v.num_of(k).unwrap_or(0.0);
        let label = v.str_of("label");
        let g = by.entry(if label.is_empty() { v.str_of("unit").to_string() } else { label.to_string() }).or_default();
        let wall = n("wall");
        g.jobs += 1;
        g.wall += wall;
        g.used_core_s += n("cores_avg") * wall;
        g.res_core_s += n("res_cores") * wall;
        g.p95_max = g.p95_max.max(n("cores_p95"));
        g.mem_peak = g.mem_peak.max(n("mem_peak"));
        g.vram_peak = g.vram_peak.max(n("vram_peak"));
        g.gpu_s += n("gpu_active_s");
        g.e_gpu_wh += n("e_gpu_wh");
        g.wh += n("e_wh");
        g.last = g.last.max(end);
    });
    let mut list: Vec<(String, G)> = by.into_iter().collect();
    list.sort_by(|a, b| b.1.wh.total_cmp(&a.1.wh).then(b.1.jobs.cmp(&a.1.jobs)));
    out.push_str(",\"groups\":[");
    for (i, (label, g)) in list.iter().take(MAX_GROUPS).enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"label\":");
        crate::json::write_str(out, label);
        let _ = write!(
            out,
            ",\"jobs\":{},\"wall_s\":{:.0},\"used_core_h\":{:.3},\"res_core_h\":{:.3},\"cores_p95_max\":{:.2},\"mem_peak\":{:.0},\"vram_peak\":{:.0},\"gpu_h\":{:.3},\"e_gpu_wh\":{:.3},\"wh\":{:.3},\"last\":{}}}",
            g.jobs,
            g.wall,
            g.used_core_s / 3600.0,
            g.res_core_s / 3600.0,
            g.p95_max,
            g.mem_peak,
            g.vram_peak,
            g.gpu_s / 3600.0,
            g.e_gpu_wh,
            g.wh,
            g.last
        );
    }
    let _ = write!(out, "],\"groups_more\":{}", list.len().saturating_sub(MAX_GROUPS));
    // the files reach back less far than asked (a day of slack)
    if let Some(oldest) = oldest_kept(dir)
        && oldest > since + 86400
    {
        let _ = write!(out, ",\"oldest\":{oldest}");
    }
}

/// The end of the oldest finished job kept: the first summary of the
/// oldest month file.
fn oldest_kept(dir: &Path) -> Option<i64> {
    let mut names: Vec<String> = sys::list_dir(dir).into_iter().filter(|n| n.len() == 13 && n.ends_with(".jsonl")).collect();
    names.sort();
    for name in names {
        let Ok(data) = sys::read_file(dir.join(&name), 256 << 20) else { continue };
        let data = String::from_utf8_lossy(&data);
        if let Some(end) = data.split('\n').filter(|l| l.starts_with('{') && l.ends_with('}')).filter_map(summary_end).min() {
            return Some(end);
        }
    }
    None
}

/// Call `f(end, line)` for each summary line of the month files that ended
/// at or after `since`, in file order (oldest month first).
fn for_each_summary(dir: &Path, since: i64, mut f: impl FnMut(i64, &str)) {
    let mut names: Vec<String> = sys::list_dir(dir).into_iter().filter(|n| n.len() == 13 && n.ends_with(".jsonl")).collect();
    names.sort();
    let since_month = month_name(since);
    for name in names {
        if name.as_bytes()[..7] < *since_month.as_bytes() {
            continue;
        }
        let Ok(data) = sys::read_file(dir.join(&name), 256 << 20) else { continue };
        let Ok(data) = String::from_utf8(data) else { continue };
        for line in data.split('\n') {
            if line.len() < 2 || !line.starts_with('{') || !line.ends_with('}') {
                continue;
            }
            let Some(end) = summary_end(line) else { continue };
            if end >= since {
                f(end, line);
            }
        }
    }
}

/// The `end` field of a summary line.
fn summary_end(line: &str) -> Option<i64> {
    let e = line.find("\"end\":")?;
    let rest = &line[e + 6..];
    let k = rest.find(|c: char| !(c.is_ascii_digit() || c == '-')).unwrap_or(rest.len());
    rest[..k].parse::<i64>().ok()
}

/// Seconds of finished-job summaries the daemon keeps in memory: the 24 h
/// the clients ask for, plus an hour of slack for clock differences.
const RECENT_S: i64 = 25 * 3600;
/// Bounds of that memory (a summary line is about 600 bytes: 20,000 jobs a
/// day fit). Past either, the oldest go first and older requests read the
/// month files.
const RECENT_MAX_LINES: usize = 20_000;
const RECENT_MAX_BYTES: usize = 16 << 20;

/// Summaries of the jobs that ended lately (one JSON line each, as in the
/// month files), so a 'j' request does not re-read the files.
#[derive(Default)]
struct Recent {
    lines: VecDeque<(i64, String)>,
    bytes: usize,
    /// every summary that ended at or after this is held
    floor: i64,
}

impl Recent {
    /// Load the summaries of the last RECENT_S from the month files.
    fn load(dir: &Path, now: i64) -> Recent {
        let floor = now.saturating_sub(RECENT_S);
        let mut r = Recent { floor, ..Recent::default() };
        for_each_summary(dir, floor, |end, line| r.push(end, line.to_string()));
        r
    }

    fn push(&mut self, end: i64, line: String) {
        self.bytes += line.len();
        self.lines.push_back((end, line));
        while self.lines.len() > RECENT_MAX_LINES || self.bytes > RECENT_MAX_BYTES {
            let Some((e, l)) = self.lines.pop_front() else { break };
            self.bytes -= l.len();
            self.floor = self.floor.max(e.saturating_add(1));
        }
    }

    /// Forget summaries older than RECENT_S.
    fn prune(&mut self, now: i64) {
        self.floor = self.floor.max(now.saturating_sub(RECENT_S));
        while let Some((e, l)) = self.lines.front() {
            if *e >= self.floor {
                break;
            }
            self.bytes -= l.len();
            self.lines.pop_front();
        }
    }

    /// Append the summaries that ended at or after `since` (comma-separated);
    /// false, writing nothing, when `since` reaches back past what is held.
    fn write(&self, since: i64, out: &mut String) -> bool {
        if since < self.floor {
            return false;
        }
        let mut first = true;
        for (_, l) in self.lines.iter().filter(|(e, _)| *e >= since) {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str(l);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    /// macOS tracking re-reads state.json every tick only while a lease's
    /// process has not become a job yet; otherwise about every 10 s.
    #[cfg(target_os = "macos")]
    #[test]
    fn tree_leases_checked_every_tick_only_while_pending() {
        let tmp = TmpDir::new("treeleases");
        let coord = tmp.0.join("coord");
        sys::mkdirp(&coord).unwrap();
        let cfg = Config { data_dir: tmp.0.join("data"), agent_coord_dir: coord.clone(), ..Default::default() };
        let mut t = Tracker::new(&cfg).unwrap();
        let me = std::process::id();
        let mut mtime = std::time::SystemTime::now();
        let mut write = |leases: &str| {
            let p = coord.join("state.json");
            std::fs::write(&p, format!(r#"{{"leases": [{leases}]}}"#)).unwrap();
            // distinct mtimes even within the file system's granularity
            mtime += std::time::Duration::from_secs(5);
            File::options().write(true).open(&p).unwrap().set_modified(mtime).unwrap();
        };
        let lease = |id: &str, pid: u32| format!(r#"{{"id": "{id}", "label": "x", "pid": {pid}}}"#);
        let now = sys::now();
        let mut pt = 0;
        write(&lease("L1", me));
        t.tick_trees(now, &mut pt);
        assert_eq!((t.leases.len(), t.jobs.len()), (1, 1), "L1's process is this test");
        // nothing pending: a new lease waits for the ~10 s check
        write(&[lease("L1", me), lease("L2", me)].join(","));
        t.tick_trees(now + 2, &mut pt);
        assert_eq!(t.leases.len(), 1);
        t.state_checked_ns = t.state_checked_ns.map(|c| c - TREE_LEASES_EVERY_NS);
        t.tick_trees(now + 4, &mut pt);
        assert_eq!((t.leases.len(), t.jobs.len()), (2, 2));
        // a lease whose process is not seen (pid beyond any real one) stays
        // pending: state.json is checked on every tick
        write(&[lease("L1", me), lease("L2", me), lease("L3", 99_999_999)].join(","));
        t.state_checked_ns = t.state_checked_ns.map(|c| c - TREE_LEASES_EVERY_NS);
        t.tick_trees(now + 6, &mut pt);
        assert_eq!((t.leases.len(), t.jobs.len()), (3, 2));
        write(&[lease("L1", me), lease("L2", me), lease("L3", 99_999_999), lease("L4", me)].join(","));
        t.tick_trees(now + 8, &mut pt);
        assert_eq!((t.leases.len(), t.jobs.len()), (4, 3), "re-read at once while L3 is pending");
    }

    #[test]
    fn leases_slice_extracts_the_array() {
        let s = r#"{"leases": [{"id": "L1", "label": "a ] b", "locks": ["gpu"], "cores": 4.0}, {"id": "L2", "x": {"y": [1]}}], "queue": [], "messages": [{"text": "x"}]}"#;
        let sl = leases_slice(s).unwrap();
        assert!(sl.starts_with("[{\"id\": \"L1\""));
        assert!(sl.ends_with("}]"));
        let Value::Arr(items) = json::parse(sl).unwrap() else { panic!() };
        assert_eq!(items.len(), 2);
        let l = parse_lease(&items[0]).unwrap();
        assert!(l.gpu_lock);
        assert_eq!(l.locks, "gpu");
        assert_eq!(l.cores, 4.0);
        assert!(leases_slice(r#"{"leases": 3}"#).is_none());
    }

    #[test]
    fn job_block_encode_and_read_back() {
        let dir = TmpDir::new("jobs");
        let mut scratch = Scratch::new();
        let mut block: Box<Block> = Box::new([[i32::MIN; BLOCK_SLOTS]; NS]);
        for (i, v) in block[s::CPU].iter_mut().enumerate() {
            *v = (i * 10) as i32;
        }
        block[s::MEM][3] = 512;
        let mut p = Vec::new();
        let start: i64 = 1_796_600_000;
        encode_block(&mut p, &mut scratch, "L42", "agent-coord-L42-1.scope", start, &block).unwrap();
        let mut frame = Vec::new();
        frame.u32le(p.len() as u32);
        frame.u32le(codec::crc32(&p));
        frame.extend_from_slice(&p);
        frame.extend_from_slice(&[9, 0, 0]); // torn tail
        sys::write_atomic(&dir.0, &format!("{}.vjs", start - start.rem_euclid(86400)), &frame).unwrap();
        let res = read_job_series(&dir.0, "L42", 0);
        let cpu = res.find("cpu").unwrap();
        assert_eq!(cpu.scale, 100);
        assert_eq!(cpu.aggs[0].n, 1);
        assert_eq!(cpu.aggs[1].max, 10);
        assert_eq!(res.find("mem").unwrap().aggs[3].min, 512);
        assert_eq!(read_job_series(&dir.0, "agent-coord-L42-1.scope", 0).find("cpu").unwrap().aggs[149].max, 1490);
        assert_eq!(read_job_series(&dir.0, "L43", 0).find("cpu").unwrap().aggs[0].n, 0);
    }

    #[test]
    fn live_state_is_rewritten_only_when_it_changes() {
        let tmp = TmpDir::new("jobspersist");
        let mut cfg = Config { data_dir: tmp.0.clone(), ..Default::default() };
        crate::config::finish(&mut cfg);
        let mut t = Tracker::new(&cfg).unwrap();
        let path = t.files.dir.join("live.state");
        t.persist();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        // unchanged: not written again (a removed file stays removed)
        std::fs::remove_file(&path).unwrap();
        t.persist();
        assert!(!path.exists());
        // a different content is written
        t.persisted = Some("x".into());
        t.persist();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
    }

    #[test]
    fn month_name_and_month_start() {
        assert_eq!(month_name(1_796_600_000), "2026-12");
        assert_eq!(month_start(2026, 12), 1_796_083_200);
        assert_eq!(month_name(month_start(2000, 3)), "2000-03");
        assert_eq!(month_name(month_start(2000, 3) - 1), "2000-02");
        assert_eq!(month_name(0), "1970-01");
    }

    #[test]
    fn summary_json_and_append() {
        let dir = TmpDir::new("jobsum");
        let lease = Lease { id: "L7".into(), label: "build \"x\"".into(), cores: 4.0, mem: 8e9, granted: 1000.0, ..Default::default() };
        let mut j = Job::new(lease, "agent-coord-L7-9.scope", 1000);
        j.cpu = CpuStat { usage_us: 3_000_000, user_us: 2_000_000, system_us: 1_000_000 };
        j.e_cpu_j = 7200.0;
        j.hist[8] = 10;
        j.cores_max = 2.25;
        let mut b = String::new();
        summary_json(&mut b, &j, 1100);
        assert_eq!(
            b,
            r#"{"v":1,"lease":"L7","unit":"agent-coord-L7-9.scope","label":"build \"x\"","as":"","repo":"","locks":"","start":1000,"wall":100,"res_cores":4.00,"res_mem":8000000000,"cpu_user_s":2.0,"cpu_sys_s":1.0,"cpu_seen_s":0.0,"cores_avg":0.03,"cores_p95":2.00,"cores_max":2.25,"mem_peak":0,"mem_avg":0,"io_r":0,"io_w":0,"psi_cpu_s":0.0,"psi_mem_s":0.0,"psi_io_s":0.0,"vram_peak":0,"sm_avg":0.0,"gpu_active_s":0,"e_cpu_wh":2.000,"e_gpu_wh":0.000,"e_wh":2.000,"end":1100}"#
        );
        std::fs::write(dir.0.join(format!("{}.jsonl", month_name(1100))), format!("{b}\nnot json\n{b}\n")).unwrap();
        let mut out = String::new();
        append_summaries(&dir.0, 1100, &mut out);
        assert_eq!(out, format!("{b},{b}"));
        out.clear();
        append_summaries(&dir.0, 1101, &mut out);
        assert!(out.is_empty());
        let mut live = String::new();
        j.last[s::CPU] = 150;
        live_json(&mut live, &j, 1100);
        assert!(live.contains(r#","now":{"cpu":1.5},"spark":[null,"#));
    }

    /// Totals by label: summed per label (the most energy first), the
    /// window from `since`, and `oldest` when the files keep less.
    #[test]
    fn groups_sum_by_label_and_say_how_far_back() {
        let dir = TmpDir::new("jobgroups");
        let now = 1_800_000_000;
        let line = |l: &str, end: i64, wh: f64, gpu: &str| {
            format!(
                r#"{{"lease":"x","label":"{l}","end":{end},"wall":3600,"res_cores":4,"cores_avg":2,"cores_p95":3.5,"mem_peak":1000,"vram_peak":{gpu},"gpu_active_s":{gpu},"e_gpu_wh":1,"e_wh":{wh}}}"#
            )
        };
        let body = [
            line("build", now - 5 * 86400, 2.0, "null"),
            line("train", now - 3 * 86400, 50.0, "1800"),
            line("build", now - 86400, 3.0, "null"),
            line("old", now - 40 * 86400, 1.0, "null"),
        ]
        .join("\n");
        std::fs::write(dir.0.join(format!("{}.jsonl", month_name(now))), body).unwrap();
        let mut out = String::new();
        groups_json(&dir.0, now - 7 * 86400, &mut out);
        let v = crate::json::parse(&format!("{{\"x\":0{out}}}")).unwrap();
        let g = v.get("groups").and_then(crate::json::Value::as_arr).unwrap();
        assert_eq!(g.len(), 2, "{out}");
        assert_eq!((g[0].str_of("label"), g[0].num_of("gpu_h"), g[0].num_of("vram_peak")), ("train", Some(0.5), Some(1800.0)));
        assert_eq!((g[1].str_of("label"), g[1].num_of("jobs"), g[1].num_of("wh")), ("build", Some(2.0), Some(5.0)));
        assert_eq!((g[1].num_of("used_core_h"), g[1].num_of("res_core_h")), (Some(4.0), Some(8.0)));
        assert_eq!(v.num_of("oldest"), None, "the files reach back far enough");
        // a year asked, the files keep from the oldest job on
        let mut out = String::new();
        groups_json(&dir.0, now - 365 * 86400, &mut out);
        assert!(out.contains(&format!(r#""oldest":{}"#, now - 40 * 86400)), "{out}");
    }

    #[test]
    fn recent_summaries_load_append_cap_and_fall_back() {
        let dir = TmpDir::new("jobrecent");
        let now = 1_800_000_000;
        let line = |l: &str, end: i64| format!(r#"{{"lease":"{l}","end":{end}}}"#);
        // two months of history: one job too old for the cache
        let old = now - RECENT_S - 10;
        let body = |ls: &[(&str, i64)]| ls.iter().map(|(l, e)| line(l, *e) + "\n").collect::<String>();
        std::fs::write(dir.0.join(format!("{}.jsonl", month_name(old))), body(&[("old", old)])).unwrap();
        std::fs::write(dir.0.join(format!("{}.jsonl", month_name(now))), body(&[("a", now - 3600), ("b", now - 60)])).unwrap();
        let mut r = Recent::load(&dir.0, now);
        assert_eq!(r.lines.len(), 2);
        assert_eq!(r.floor, now - RECENT_S);
        let mut out = String::new();
        assert!(r.write(now - 86400, &mut out));
        assert_eq!(out, format!("{},{}", line("a", now - 3600), line("b", now - 60)));
        // same as reading the files
        let mut files = String::new();
        append_summaries(&dir.0, now - 86400, &mut files);
        assert_eq!(out, files);
        // incremental: only what ended since
        out.clear();
        assert!(r.write(now - 120, &mut out));
        assert_eq!(out, line("b", now - 60));
        // older than the cache: the caller reads the files
        out.clear();
        assert!(!r.write(old, &mut out));
        assert!(out.is_empty());
        // a job ends: appended; time passes: the old ones go
        r.push(now + 5, line("c", now + 5));
        r.prune(now + RECENT_S - 1800);
        assert_eq!(r.lines.len(), 2, "a ended before the new floor");
        assert_eq!(r.lines.front().unwrap().1, line("b", now - 60));
        assert_eq!(r.bytes, r.lines.iter().map(|(_, l)| l.len()).sum::<usize>());
        // the line cap drops the oldest and raises the floor past them
        for i in 0..RECENT_MAX_LINES as i64 + 3 {
            r.push(now + 10 + i, line("x", now + 10 + i));
        }
        assert_eq!(r.lines.len(), RECENT_MAX_LINES);
        assert_eq!(r.floor, now + 10 + 3);
        assert!(!r.write(now, &mut out));
        assert!(r.write(now + 13, &mut out));
    }

    #[test]
    fn finished_job_is_answered_from_memory() {
        let tmp = TmpDir::new("jobfin");
        let cfg = Config { data_dir: tmp.0.clone(), ..Default::default() };
        let mut t = Tracker::new(&cfg).unwrap();
        let now = sys::now();
        let lease = Lease { id: "L5".into(), label: "lint".into(), granted: (now - 100) as f64, ..Default::default() };
        let mut j = Job::new(lease, "agent-coord-L5-1.scope", now - 100);
        t.finish(&mut j, now);
        let mut out = String::new();
        t.write_json(&mut out, now - 86400);
        assert!(out.contains(r#""done":[{"v":1,"lease":"L5""#), "{out}");
        // the file holds it too (a restart loads it back)
        let again = Recent::load(&t.files.dir, now);
        assert_eq!(again.lines.len(), 1);
        assert_eq!(again.lines[0].1, t.recent.lines[0].1);
        // incremental: nothing ended since
        out.clear();
        t.write_json(&mut out, now + 1);
        assert!(out.contains(r#""done":[]"#), "{out}");
    }

    /// Answer bytes per 'j' request with a synthetic busy day of 200 finished
    /// jobs: the full 24 h window against the incremental ask.
    #[test]
    fn incremental_answer_is_small() {
        let tmp = TmpDir::new("jobbytes");
        let cfg = Config { data_dir: tmp.0.clone(), ..Default::default() };
        let mut t = Tracker::new(&cfg).unwrap();
        let now = sys::now();
        for i in 0..200i64 {
            let lease = Lease {
                id: format!("L{i}"),
                label: format!("cargo test -p crate{i}"),
                agent: "agent-x".into(),
                cores: 4.0,
                mem: 8e9,
                granted: (now - 86000 + i * 400) as f64,
                ..Default::default()
            };
            let mut j = Job::new(lease, &format!("agent-coord-L{i}-1.scope"), now - 86000 + i * 400);
            t.finish(&mut j, now - 85000 + i * 420);
        }
        let newest = t.recent.lines.back().unwrap().0;
        let (mut full, mut inc) = (String::new(), String::new());
        t.write_json(&mut full, now - 86400);
        t.write_json(&mut inc, newest - 60);
        eprintln!("j answer: full 24 h {} B, incremental {} B", full.len(), inc.len());
        assert!(full.len() > 90_000, "{}", full.len());
        assert!(inc.len() < 1000, "{}", inc.len());
    }

    /// Live, read-only check against the running agent-coord jobs (writes only
    /// to a temp data dir): `cargo test jobs_live -- --ignored --nocapture`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn jobs_live() {
        let tmp = TmpDir::new("jobslive");
        let mut cfg = Config { data_dir: tmp.0.clone(), ..Default::default() };
        crate::config::finish(&mut cfg);
        let mut reg = crate::series::Registry::new();
        let mut col = Collector::new(&mut reg).unwrap();
        let mut t = Tracker::new(&cfg).unwrap();
        let mut smp = crate::series::Sample::new();
        let mut now = sys::now();
        let end = now + 24;
        while now < end {
            smp.reset(reg.count(), now);
            col.sample(&mut reg, &mut smp);
            t.tick(now, &mut col);
            std::thread::sleep(std::time::Duration::from_millis(1000));
            now = sys::now();
        }
        let mut out = String::new();
        t.write_json(&mut out, 0);
        println!("{out}");
        println!("{} jobs, {} leases", t.job_count(), t.leases.len());
        for (name, ns) in t.profile() {
            println!("  {name:<9} {} us/tick", ns / 12 / 1000);
        }
        if let Some(j) = t.jobs.first() {
            let key = j.lease.id.clone();
            t.shutdown();
            let res = t.series(&key);
            let cpu = res.find("cpu").unwrap();
            println!("series {key}: step {} nb {} cpu points {}", res.step, res.nb, cpu.aggs.iter().filter(|a| a.n > 0).count());
        }
    }

    #[test]
    fn extreme_times_clamp() {
        assert_eq!(month_name(i64::MIN), "1970-01");
        assert_eq!(month_name(i64::MAX), "9999-12");
        assert_eq!(grant_time(0.0, 5), 5);
        assert_eq!(grant_time(f64::NAN, 5), 5);
        assert_eq!(grant_time(1e300, 5), 5);
        assert_eq!(grant_time(1000.0, 5), 1000);
        let dir = TmpDir::new("jobsum");
        sys::write_atomic(&dir.0, "2026-11.jsonl", b"{\"lease\":\"b\",\"end\":1793000000}\n").unwrap();
        sys::write_atomic(&dir.0, "2027-01.jsonl", b"{\"lease\":\"c\",\"end\":1799000000}\n").unwrap();
        sys::write_atomic(&dir.0, "2026-10.jsonl", b"{\"lease\":\"a\",\"end\":1790000000}\n").unwrap();
        let mut out = String::new();
        append_summaries(&dir.0, 1, &mut out);
        assert_eq!(out, r#"{"lease":"a","end":1790000000},{"lease":"b","end":1793000000},{"lease":"c","end":1799000000}"#);
        out.clear();
        append_summaries(&dir.0, i64::MAX, &mut out);
        assert!(out.is_empty());
        append_summaries(&dir.0, i64::MIN, &mut out);
        assert!(!out.is_empty());
        // stray day files near i64::MAX must not overflow `d + 86400`
        sys::write_atomic(&dir.0, &format!("{}.vjs", i64::MAX - 5), b"junk").unwrap();
        let _ = read_job_series(&dir.0, "x", i64::MAX - 5);
        let _ = read_job_series(&dir.0, "x", 1_796_594_400);
    }

    #[test]
    fn process_tree_reaped_children_counted_once() {
        use std::collections::HashMap;
        let mut u: HashMap<i32, Usage> = HashMap::new();
        let mut tr = Tree::default();
        let sorted = |mut p: Vec<ProcEntry>| {
            p.sort_by_key(|e| (e.ppid, e.pid));
            p
        };
        let e = |pid, ppid, start_us| ProcEntry { pid, ppid, start_us };
        // root 10 -> child 11 -> grandchild 12; 99 is unrelated
        let p1 = sorted(vec![e(99, 1, 1), e(10, 1, 5), e(11, 10, 6), e(12, 11, 7)]);
        u.insert(99, Usage { u: 1000, ..Default::default() });
        u.insert(10, Usage { u: 100, mem: 1, ..Default::default() });
        u.insert(11, Usage { u: 200, s: 20, rd: 5, mem: 2, ..Default::default() });
        u.insert(12, Usage { u: 300, e: 7, has_e: true, mem: 4, ..Default::default() });
        assert!(tr.sample(&p1, 10, 5, |p| u.get(&p).copied()));
        assert_eq!((tr.u, tr.mem, tr.has_e), (600, 7, true));
        // 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
        let p2 = sorted(vec![e(99, 1, 1), e(10, 1, 5), e(11, 10, 6)]);
        u.insert(11, Usage { u: 210, s: 20, cu: 350, rd: 9, mem: 2, ..Default::default() });
        assert!(tr.sample(&p2, 10, 5, |p| u.get(&p).copied()));
        assert_eq!((tr.u, tr.rd, tr.e), (660, 9, 7));
        // 11 exits (reaped by 10 with child time 210+350), unseen child 13 of
        // 10 lived and was reaped in between (child time +40)
        let p3 = sorted(vec![e(10, 1, 5), e(14, 1, 9)]);
        u.insert(10, Usage { u: 100, cu: 210 + 350 + 40, mem: 1, ..Default::default() });
        assert!(tr.sample(&p3, 10, 5, |p| u.get(&p).copied()));
        assert_eq!((tr.u, tr.s), (700, 20));
        // a pid reused by another process: the root is gone
        assert!(!tr.sample(&[e(10, 1, 50)], 10, 5, |p| u.get(&p).copied()));
        assert!(!tr.sample(&[], 10, 5, |p| u.get(&p).copied()));
    }

    #[test]
    fn tree_job_json_has_null_pressure_and_gpu() {
        let mut j = Job::new(Lease::default(), "pid-1", 100);
        j.tree = Some(Box::default());
        let mut b = String::new();
        summary_json(&mut b, &j, 160);
        assert!(b.contains(r#""psi_cpu_s":null,"psi_mem_s":null,"psi_io_s":null,"vram_peak":null,"sm_avg":null,"gpu_active_s":null,"e_cpu_wh""#), "{b}");
        // once the Apple GPU was read: busy figures, VRAM still null
        j.gpu_read = true;
        j.sm_sum = 150.0;
        j.sm_n = 3;
        j.gpu_active_s = 4.0;
        b.clear();
        summary_json(&mut b, &j, 160);
        assert!(b.contains(r#""vram_peak":null,"sm_avg":50.0,"gpu_active_s":4,"e_cpu_wh""#), "{b}");
    }

    #[test]
    fn gpu_backfill_counts_the_ticks_before_a_new_client() {
        let s = 1_000_000_000u64;
        let mut j = Job::new(Lease::default(), "agent-coord-L1-1.scope", 100);
        // found at daemon start (no time base): no backfill
        backfill_gpu(&mut j, 80.0, 10 * s);
        assert_eq!((j.sm_n, j.gpu_active_s), (0, 0.0));
        // clients new since the scan 10 s ago: 4 earlier ticks (this one is
        // counted by accumulate_gpu)
        j.gpu_scan_ns = 10 * s;
        backfill_gpu(&mut j, 80.0, 20 * s);
        assert_eq!((j.sm_n, j.sm_sum, j.gpu_active_s), (4, 320.0, 8.0));
        // clients already seen at the previous scan: nothing to add
        j.gpu_had = true;
        backfill_gpu(&mut j, 80.0, 30 * s);
        assert_eq!(j.sm_n, 4);
    }
}
