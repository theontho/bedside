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
//! macOS (no cgroups), every 2 s: read state.json when it changed, take one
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
use crate::links::{AgentLink, JobLink};
use crate::rusage::{ProcEntry, ProcTable, RusageReader, Usage};
use crate::store::QueryResult;
use crate::sys;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
#[cfg(not(unix))]
use std::time::SystemTime;

pub const INTERVAL: u32 = 2;

/// Job tracking is off in the daemon's config.
pub const MSG_OFF: &str = "job tracking is off on this host (jobs = false in its bedside config)";
/// No agent-coord state on the host: agent-coord is optional.
pub const MSG_NO_AGENT_COORD: &str = "agent-coord not found on this host (no state.json): no jobs to track";

/// Why `bedside jobs` lists nothing: tracking off (info `jobs=0`), agent-coord
/// not installed (the answer's `agent_coord` is false), or no jobs.
pub fn no_jobs_note(v: &crate::proto::jobs::Jobs, jobs_info: Option<&str>) -> &'static str {
    if jobs_info == Some("0") {
        return MSG_OFF;
    }
    if !v.agent_coord {
        return MSG_NO_AGENT_COORD;
    }
    "no agent-coord jobs in this period"
}
/// 5 minutes per block
pub const BLOCK_SLOTS: usize = 150;
const GPU_EVERY: i64 = 10;
const MAX_JOBS: usize = 64;
/// ended jobs kept between two `take_ended` calls (one per tick)
const MAX_ENDED: usize = 256;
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
    /// the tick it was first seen gone (not alive) since it last ran: its
    /// end, which `job.ended` reports too (it is kept a while longer in
    /// case it comes back: `end_tick`)
    gone_at: Option<i64>,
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
    /// Linux, cgroup without io.stat: disk bytes from /proc/<pid>/io
    proc_io: Option<Box<ProcIo>>,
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
            gone_at: None,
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
            proc_io: None,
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
    /// cgroup.procs of a job without io.stat
    procs_buf: Vec<u8>,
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

/// `text` up to its last newline: a read that filled its buffer may end in
/// a cut line (a pid cut short names another process).
fn whole_lines(text: &str) -> &str {
    text.rfind('\n').map_or("", |i| &text[..=i])
}

type DirStamp = (i64, i64, i64, i64, u64);

fn dir_stamp(p: &Path) -> Option<DirStamp> {
    use crate::sys::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    Some((m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.nlink()))
}

#[cfg(unix)]
type FileStamp = (i64, i64, u64, u64);
#[cfg(not(unix))]
type FileStamp = (SystemTime, u64);

fn file_stamp(m: &std::fs::Metadata) -> Option<FileStamp> {
    #[cfg(unix)]
    {
        use crate::sys::MetadataExt;
        Some((m.mtime(), m.mtime_nsec(), m.ino(), m.len()))
    }
    #[cfg(not(unix))]
    {
        Some((m.modified().ok()?, m.len()))
    }
}

/// Read a whole file into a reusable buffer, failing if it exceeds `max` bytes.
fn read_file_into(path: &Path, buf: &mut Vec<u8>, max: usize) -> io::Result<()> {
    use std::io::Read as _;
    let mut f = File::open(path)?;
    buf.clear();
    let n = (&mut f).take(max as u64 + 1).read_to_end(buf)?;
    if n > max {
        buf.clear();
        return Err(io::Error::other("file too large"));
    }
    Ok(())
}

/// macOS kqueue vnode watcher for agent-coord's state.json (and its directory,
/// or nearest existing ancestor when missing). A non-blocking kevent poll
/// short-circuits idle ticks without APFS path traversal; any event (or
/// non-local/symlinked path) falls back to stat + re-arm.
#[cfg(target_os = "macos")]
struct StateWatch {
    kq: i32,
    dir_fd: i32,
    file_fd: i32,
    armed: bool,
}

#[cfg(target_os = "macos")]
impl StateWatch {
    fn new() -> Self {
        // SAFETY: plain syscalls.
        let kq = unsafe { libc::kqueue() };
        if kq >= 0 {
            unsafe { libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        StateWatch { kq, dir_fd: -1, file_fd: -1, armed: false }
    }

    fn disarm(&mut self) {
        if self.file_fd >= 0 {
            // SAFETY: descriptor owned by this watcher; closing removes its kevent.
            unsafe { libc::close(self.file_fd) };
            self.file_fd = -1;
        }
        if self.dir_fd >= 0 {
            // SAFETY: descriptor owned by this watcher; closing removes its kevent.
            unsafe { libc::close(self.dir_fd) };
            self.dir_fd = -1;
        }
        self.armed = false;
    }

    fn watch_vnode(kq: i32, p: &Path) -> i32 {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return -1 };
        // SAFETY: c is NUL-terminated; O_EVTONLY opens for events only.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return -1;
        }
        let ev = libc::kevent {
            ident: fd as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_ATTRIB | libc::NOTE_REVOKE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one change, no events requested back.
        if unsafe { libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
            unsafe { libc::close(fd) };
            return -1;
        }
        fd
    }

    fn is_local_fs(p: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return false };
        // SAFETY: zeroed statfs is a valid out buffer; c is NUL-terminated.
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        unsafe { libc::statfs(c.as_ptr(), &mut s) == 0 && (s.f_flags & libc::MNT_LOCAL as u32) != 0 }
    }

    fn is_symlink(p: &Path) -> bool {
        std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
    }

    fn has_symlink_component(p: &Path) -> bool {
        let mut cur = Some(p);
        while let Some(c) = cur {
            if Self::is_symlink(c) {
                return true;
            }
            cur = c.parent().filter(|parent| *parent != c);
        }
        false
    }

    /// True if a stat check is needed (unarmed, or any watched vnode changed).
    fn needs_check(&mut self) -> bool {
        if !self.armed || self.kq < 0 {
            return true;
        }
        let mut evs = [libc::kevent { ident: 0, filter: 0, flags: 0, fflags: 0, data: 0, udata: std::ptr::null_mut() }; 4];
        let zero = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: valid out buffer and zero timeout (non-blocking).
        let n = unsafe { libc::kevent(self.kq, std::ptr::null(), 0, evs.as_mut_ptr(), evs.len() as libc::c_int, &zero) };
        if n == 0 {
            return false;
        }
        self.disarm();
        true
    }

    /// Arm vnode watches before stat'ing so any concurrent write is queued.
    fn arm(&mut self, dir: &Path, file: &Path) {
        self.disarm();
        if self.kq < 0 || Self::has_symlink_component(dir) || Self::is_symlink(file) {
            return;
        }
        if dir.is_dir() {
            if !Self::is_local_fs(dir) {
                return;
            }
            let dfd = Self::watch_vnode(self.kq, dir);
            if dfd < 0 {
                return;
            }
            self.dir_fd = dfd;
            if file.is_file() {
                let ffd = Self::watch_vnode(self.kq, file);
                if ffd < 0 {
                    self.disarm();
                    return;
                }
                self.file_fd = ffd;
            }
            self.armed = true;
            return;
        }
        // Directory does not exist yet: watch nearest existing ancestor so its
        // creation triggers a re-check without polling stat every tick.
        let mut child = dir;
        let mut anc = dir.parent();
        while let Some(p) = anc {
            if p.is_dir() {
                if !Self::is_local_fs(p) {
                    return;
                }
                let dfd = Self::watch_vnode(self.kq, p);
                if dfd >= 0 {
                    self.dir_fd = dfd;
                    // Recheck after registering the watch: if a closer directory
                    // appeared in the gap, leave unarmed so the next tick re-stats.
                    if child.exists() {
                        self.disarm();
                    } else {
                        self.armed = true;
                    }
                }
                return;
            }
            child = p;
            anc = p.parent();
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for StateWatch {
    fn drop(&mut self) {
        self.disarm();
        if self.kq >= 0 {
            // SAFETY: kqueue descriptor owned by this watcher.
            unsafe { libc::close(self.kq) };
        }
    }
}

struct SliceCache {
    path: PathBuf,
    stamp: Option<DirStamp>,
    units: Vec<SliceUnit>,
}

struct SliceUnit {
    name: String,
    is_scope: bool,
    /// a service no lease named, as of this `leases_gen`: skipped until
    /// the leases are re-read (they change only then)
    no_lease_gen: Option<u64>,
}

const NPROF: usize = 10;
const PROF_NAMES: [&str; NPROF] = ["leases", "discover", "cgroups", "gpu", "files", "other", "nv.procs", "nv.util", "drm", "agx"];

pub struct Tracker {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    agent_coord_dir: PathBuf,
    state_path: PathBuf,
    cgroup_root: PathBuf,
    retention_s: i64,
    jobs: Vec<Job>,
    leases: Vec<Lease>,
    leases_gen: u64,
    state_stamp: Option<FileStamp>,
    state_checked_ns: Option<u64>,
    state_buf: Vec<u8>,
    #[cfg(target_os = "macos")]
    state_watch: StateWatch,
    root_stamp: Option<DirStamp>,
    slice_cache: Vec<SliceCache>,
    // accumulated machine energy since the last job tick
    acc_busy_us: f64,
    /// the last tick that sampled the jobs: a daemon that samples more
    /// than once a second calls `tick` several times with the same second
    sampled_t: i64,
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
    /// the last per-label totals answered: (since, computed at, details,
    /// JSON); reused for a minute by requests for about the same window
    groups_cache: Option<(i64, i64, bool, String)>,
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
    /// jobs that ended since the last `take_ended`; None until it is first
    /// called (no `jobs.done` alert rule: nothing is kept)
    ended: Option<Vec<crate::links::JobEnd>>,
    shut: bool,
    /// the daemon's change journal (`y`): a summary's end is noted before
    /// it is written
    changes: Option<crate::changes::Shared>,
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
            state_path: cfg.agent_coord_dir.join("state.json"),
            agent_coord_dir: cfg.agent_coord_dir.clone(),
            cgroup_root: cfg.cgroup_root.clone(),
            retention_s: cfg.jobs_retention,
            jobs: Vec::new(),
            leases: Vec::new(),
            leases_gen: 0,
            state_stamp: None,
            state_checked_ns: None,
            state_buf: Vec::new(),
            #[cfg(target_os = "macos")]
            state_watch: StateWatch::new(),
            root_stamp: None,
            slice_cache: Vec::new(),
            acc_busy_us: 0.0,
            sampled_t: i64::MIN,
            acc_pkg_j: 0.0,
            acc_pkg_known: false,
            acc_gpu_j: [0.0; crate::collect::MAX_GPUS],
            last_gpu_query: 0,
            last_persist: 0,
            persisted: None,
            last_retention: 0,
            files: Files { dir, scratch: Scratch::new(), procs_buf: Vec::new() },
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
            ended: None,
            shut: false,
            changes: None,
            table: ProcTable::default(),
            reader: RusageReader::new(),
        })
    }

    // ------------------------------------------------------------ agent-coord state

    /// Re-read the leases from state.json if it changed (rate-limited).
    fn refresh_leases(&mut self, force: bool) {
        if !force {
            let now_ns = sys::mono_ns();
            if self.state_checked_ns.is_some_and(|t| now_ns - t < 60_000_000_000) {
                return;
            }
            self.state_checked_ns = Some(now_ns);
        }
        #[cfg(target_os = "macos")]
        {
            if !self.state_watch.needs_check() {
                return;
            }
            self.state_watch.arm(&self.agent_coord_dir, &self.state_path);
        }
        let Ok(md) = std::fs::metadata(&self.state_path) else {
            if self.state_stamp.is_some() || !self.leases.is_empty() {
                self.leases.clear();
                self.state_stamp = None;
                self.leases_gen = self.leases_gen.wrapping_add(1);
            }
            return;
        };
        let stamp = file_stamp(&md);
        if stamp.is_some() && stamp == self.state_stamp {
            return;
        }
        if read_file_into(&self.state_path, &mut self.state_buf, 64 << 20).is_err() {
            return;
        }
        let Ok(text) = std::str::from_utf8(&self.state_buf) else { return };
        let Some(slice) = leases_slice(text) else { return };
        if slice.len() >= 2 && slice[1..slice.len() - 1].bytes().all(|b| b.is_ascii_whitespace()) {
            self.leases.clear();
        } else {
            let Ok(Value::Arr(items)) = json::parse(slice) else { return };
            self.leases = items.iter().filter_map(parse_lease).collect();
        }
        self.state_stamp = stamp;
        self.leases_gen = self.leases_gen.wrapping_add(1);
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
                            sc.units.push(SliceUnit { name: unit, is_scope, no_lease_gen: None });
                        }
                    }
                }
            }
        }
        // scan the cached matching unit names (in RAM; zero syscalls when steady)
        for si in 0..self.slice_cache.len() {
            let n_units = self.slice_cache[si].units.len();
            for ui in 0..n_units {
                let su = &self.slice_cache[si].units[ui];
                let is_scope = su.is_scope;
                if let Some(j) = self.jobs.iter_mut().find(|j| j.unit == su.name) {
                    j.last_seen = now;
                    continue;
                }
                if !is_scope && su.no_lease_gen == Some(self.leases_gen) {
                    continue;
                }
                // a service is a job only if a lease names it: look it up
                // before copying anything
                let by_unit = if is_scope { None } else { self.find_lease_by_unit(&su.name) };
                if !is_scope && by_unit.is_none() {
                    self.slice_cache[si].units[ui].no_lease_gen = Some(self.leases_gen);
                    continue;
                }
                let unit = self.slice_cache[si].units[ui].name.clone();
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
                    by_unit.unwrap_or_default()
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
        if now.rem_euclid(IV) != 0 || now == self.sampled_t {
            return;
        }
        self.sampled_t = now;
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
        // finished jobs: cgroup (or process tree) gone. A gone job is kept
        // 10 s more, so that one that comes back stays the same job (a
        // restarted managed unit keeps its lease, `add_job`; a lease's pid
        // changes, `restart_tree`); it ended when it was first seen gone.
        let mut i = 0;
        while i < self.jobs.len() {
            let j = &mut self.jobs[i];
            if j.alive {
                j.gone_at = None;
                i += 1;
                continue;
            }
            let end = *j.gone_at.get_or_insert(now);
            if now - j.last_seen > 10 {
                let mut j = self.jobs.swap_remove(i);
                self.finish(&mut j, end);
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
        self.refresh_leases(true);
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

    /// Write the summary of a job that ended at `end` (when it was first
    /// seen gone) and keep it for `j` and the `jobs.done` rules.
    fn finish(&mut self, j: &mut Job, end: i64) {
        self.files.flush_block(j);
        j.close();
        let mut b = String::new();
        summary_json(&mut b, j, end);
        b.push('\n');
        crate::changes::note(&self.changes, crate::changes::Store::Jobs, end, end);
        let path = self.files.dir.join(format!("{}.jsonl", month_name(end)));
        if let Ok(mut f) = sys::open_append(&path)
            && f.write_all(b.as_bytes()).is_ok()
        {
            let _ = sys::fsync(&f);
        }
        b.pop();
        self.recent.push(end, b);
        if let Some(e) = &mut self.ended
            && e.len() < MAX_ENDED
        {
            e.push(crate::links::JobEnd {
                lease: j.lease.id.clone(),
                label: j.lease.label.clone(),
                agent: j.lease.agent.clone(),
                start: j.start,
                end,
                gpu: j.lease.gpu_lock || j.gpu_active_s > 0.0 || j.vram_peak > 0,
            });
        }
    }

    /// Note the summaries written from now on in the daemon's change
    /// journal.
    pub fn set_changes(&mut self, j: crate::changes::Shared) {
        self.changes = Some(j);
    }

    /// The end of the oldest finished job kept (`y`): in the month files,
    /// or in memory (`j` answers those too, also when writing them failed).
    pub fn oldest(&self) -> Option<i64> {
        let mem = self.recent.lines.iter().map(|(end, _)| *end).min();
        match (oldest_kept(&self.files.dir), mem) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The jobs that ended since the last call (`jobs.done` alert rules).
    /// The first call starts the keeping and returns none.
    pub fn take_ended(&mut self) -> Vec<crate::links::JobEnd> {
        self.ended.replace(Vec::new()).unwrap_or_default()
    }

    /// No `jobs.done` rule any more: stop keeping ended jobs (a rule added
    /// later starts from then, not from a stale queue).
    pub fn stop_ended(&mut self) {
        self.ended = None;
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
                start: j.start,
                unit: j.unit.clone(),
            });
        }
        out
    }

    /// JSON for the 'j' request: `{"live":[...],"done":[...]}`, with summaries
    /// of jobs that ended at or after `since` (none when `since` is 0).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn write_json(&self, out: &mut String, since: i64) {
        self.write_json_with_agents(out, since, &[], true);
    }

    /// Same as `write_json`, tagging live jobs matched to an agent session.
    /// Without `details` (`[api] agent_details`) every job's agent-coord
    /// agent (`as`) and repository (`repo`) are empty, its label is "job
    /// N" and a service's unit name is empty (`common_json`).
    pub fn write_json_with_agents(&self, out: &mut String, since: i64, agents: &[AgentLink], details: bool) {
        let now = sys::now();
        // the finished jobs first: in the safe view they are numbered
        // ("job N") before the live ones, oldest first
        let mut done = String::new();
        if since > 0 {
            if details {
                // from memory; only a request reaching back past 25 h reads the files
                if !self.recent.write(since, &mut done) {
                    append_summaries(&self.files.dir, since, &mut done);
                }
            } else {
                let mut first = true;
                let mut put = |line: &str| {
                    if !std::mem::take(&mut first) {
                        done.push(',');
                    }
                    safe_summary(line, &mut done);
                };
                if !self.recent.each(since, &mut put) {
                    for_each_summary(&self.files.dir, since, |_, line| put(line));
                }
            }
        }
        out.push_str("{\"live\":[");
        for (i, j) in self.jobs.iter().filter(|j| j.alive).enumerate() {
            if i > 0 {
                out.push(',');
            }
            let al = agents.iter().find(|a| !a.lease.is_empty() && a.lease == j.lease.id);
            live_json_with_agent(out, j, now, al, details);
        }
        out.push_str("],\"done\":[");
        out.push_str(&done);
        // agent-coord is optional: say whether its state file exists
        let found = std::fs::metadata(&self.state_path).is_ok();
        out.push_str(if found { "],\"agent_coord\":true}" } else { "],\"agent_coord\":false}" });
    }

    /// The `j` answer with `proto::JOBS_GROUPS`: the running jobs and, in
    /// place of every finished one, their totals by label since `since`
    /// (`groups`), and `oldest`, the end of the oldest finished job kept
    /// when the files keep less than asked.
    pub fn write_groups_json(&mut self, out: &mut String, since: i64, agents: &[AgentLink], details: bool) {
        let now = sys::now();
        out.push_str("{\"live\":[");
        for (i, j) in self.jobs.iter().filter(|j| j.alive).enumerate() {
            if i > 0 {
                out.push(',');
            }
            let al = agents.iter().find(|a| !a.lease.is_empty() && a.lease == j.lease.id);
            live_json_with_agent(out, j, now, al, details);
        }
        let _ = write!(out, "],\"from\":{since}");
        let fresh = matches!(&self.groups_cache, Some((s, at, d, _)) if (s - since).abs() < 300 && now - at < 60 && *d == details);
        if !fresh {
            let mut g = String::new();
            groups_json(&self.files.dir, since, details, &mut g);
            self.groups_cache = Some((since, now, details, g));
        }
        if let Some((_, _, _, g)) = &self.groups_cache {
            out.push_str(g);
        }
        let found = std::fs::metadata(&self.state_path).is_ok();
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
    } else if j.files[7].is_some() {
        // io controller not enabled for the cgroup: sum its processes
        let mut pb = std::mem::take(&mut files.procs_buf);
        pb.resize(64 << 10, 0);
        if let Some(pids) = read_text(&j.files[7], &mut pb).map(whole_lines) {
            let pio = j.proc_io.get_or_insert_with(Box::default);
            let io = sample_proc_io(pio, pids);
            record_io(files, j, now, dt, io);
        }
        files.procs_buf = pb;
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
/// tree; the job's totals keep counting. The members of the old tree stay:
/// a process in both trees (the new root's parent or child, a resumed
/// run) adds only what it used since its last sample, not its whole life
/// again (that counted the job's CPU twice in one tick: 37.5 cores on a
/// 10-core Mac).
fn restart_tree(j: &mut Job, l: &Lease) {
    j.tree_root = l.pid as i32;
    j.tree_start = 0;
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
    // the same for vanished grandchildren and further (their parent
    // vanished too): used up in the sample that finds them gone, or dropped
    pass_u: u64,
    pass_s: u64,
    read_ok: bool,
}

pub const MAX_MEMBERS: usize = 4096;

/// A lease's process tree: its members at the last tick and monotonic totals.
///
/// CPU is exact for processes reaped inside the tree: a vanished member's
/// last counted time becomes a credit of its nearest ancestor still here
/// (its parent, or further up when the parent vanished in the same tick)
/// that offsets the jump of that ancestor's child time when it reaps it. Disk bytes and energy are own
/// counters only: a child's activity after its last sample (and all of a
/// child that lived less than one 2 s tick) is not counted. Processes that
/// leave the tree (reparented to launchd) stop counting.
#[derive(Default)]
pub struct Tree {
    members: Vec<Member>,
    next: Vec<Member>,
    /// (pid, start) of every process in the table, sorted: built when a
    /// member vanished, to tell an orphan that runs on from one that exited
    live: Vec<(i32, u64)>,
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

/// A process at a sample, as (pid, ppid, start time); lists of them are
/// sorted by pid. The start time tells a reused pid apart.
trait Seen {
    fn key(&self) -> (i32, i32, u64);
}

impl Seen for Member {
    fn key(&self) -> (i32, i32, u64) {
        (self.pid, self.ppid, self.start_us)
    }
}

impl Seen for IoMember {
    fn key(&self) -> (i32, i32, u64) {
        (self.pid, self.ppid, self.start)
    }
}

/// Index in `now` of the process that inherits what was counted of `gone`,
/// a process of `last` that has vanished: its nearest ancestor (in the tree
/// as it was at `last`) that is still here. The walk passes ancestors that
/// vanished too, or whose pid now names another process: when a child and
/// its own child exit in one tick, both end in the counters of the process
/// that reaps the child, so what was counted of each must offset that jump
/// once, not be lost with the vanished parent and counted again.
///
/// None when `gone`, or the ancestor it would pass through, still runs
/// outside (`outside(pid, start)`, orphaned): nothing here will reap it. An
/// ancestor that was not in `last` (the root's parent, when the tree now
/// follows it) inherits if it is in `now` and started no later than its
/// child, so it is not a reused pid.
///
/// The flag is true when the heir is `gone`'s own parent, false when the
/// walk passed a vanished ancestor.
fn heir<T: Seen>(last: &[T], now: &[T], gone: &T, outside: impl Fn(i32, u64) -> bool) -> Option<(usize, bool)> {
    let (pid, mut ppid, mut start) = gone.key();
    if outside(pid, start) {
        return None;
    }
    // bounded: a pid cycle in a racy snapshot cannot loop forever
    for step in 0..=last.len() {
        let j = last.partition_point(|m| m.key().0 < ppid);
        let Some(a) = last.get(j).filter(|m| m.key().0 == ppid) else {
            let i = now.partition_point(|m| m.key().0 < ppid);
            return now.get(i).filter(|m| m.key().0 == ppid && m.key().2 <= start).map(|_| (i, step == 0));
        };
        let (pid, up, a_start) = a.key();
        let i = now.partition_point(|m| m.key().0 < pid);
        if now.get(i).is_some_and(|m| m.key().0 == pid && m.key().2 == a_start) {
            return Some((i, step == 0));
        }
        if outside(pid, a_start) {
            return None;
        }
        (ppid, start) = (up, a_start);
    }
    None
}

/// What of `jump` (the growth of a member's child time) is new: the part
/// not already counted as a credit. Credit from its own children (`cred`,
/// last time's and this time's) is used first and kept until used up;
/// credit passed from further down (`pass`) is used next, and what is left
/// of it is dropped unless `keep` (the member's counters are held). The
/// leftovers go to `out` (credit, pass).
fn absorb(jump: u64, cred: [u64; 2], pass: [u64; 2], keep: bool, out: [&mut u64; 2]) -> u64 {
    let cred = cred[0].saturating_add(cred[1]);
    let pass = pass[0].saturating_add(pass[1]);
    let take = jump.min(cred);
    let rest = jump - take;
    let take_pass = rest.min(pass);
    let [c, p] = out;
    *c = cred - take;
    *p = if keep { pass - take_pass } else { 0 };
    rest - take_pass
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
        // members that vanished: their counted CPU (and what they held as
        // credit) goes to the credit of the nearest ancestor still here, the
        // one whose child time it ends up in. The process table keeps a
        // zombie until it is reaped, so a member is gone only once reaped:
        // by its parent, whose child time has grown by now, or (orphaned)
        // by launchd. Credit from past a vanished parent is therefore used
        // up in this sample or dropped: what is left of it was reaped by
        // launchd and will never show in the heir's child time.
        let mut live_built = false;
        for o in &self.members {
            if find_in(&next, o.pid, o.start_us).is_some() {
                continue;
            }
            if !live_built {
                self.live.clear();
                self.live.extend(procs.iter().map(|p| (p.pid, p.start_us)));
                self.live.sort_unstable();
                live_built = true;
            }
            // a process still running outside the tree (orphaned to
            // launchd): no member will reap it
            let live = &self.live;
            let outside = |pid, start| live.binary_search(&(pid, start)).is_ok();
            if let Some((p, direct)) = heir(&self.members, &next, o, outside) {
                let p = &mut next[p];
                // its own time and its children's credit are in its
                // parent's child time; what it held from further down
                // (unreadable, so not used up) stays credit from further down
                let (u, s) = (o.usage.u.saturating_add(o.usage.cu).saturating_add(o.cred_u), o.usage.s.saturating_add(o.usage.cs).saturating_add(o.cred_s));
                p.pass_u = p.pass_u.saturating_add(o.pass_u);
                p.pass_s = p.pass_s.saturating_add(o.pass_s);
                if direct {
                    p.cred_u = p.cred_u.saturating_add(u);
                    p.cred_s = p.cred_s.saturating_add(s);
                } else {
                    p.pass_u = p.pass_u.saturating_add(u);
                    p.pass_s = p.pass_s.saturating_add(s);
                }
            }
        }
        let mut mem = 0u64;
        let mut has_e = false;
        for m in next.iter_mut() {
            let o = match find_in(&self.members, m.pid, m.start_us) {
                Some(i) => self.members[i],
                None => Member::default(),
            };
            // an unreadable member's counters are held: its credit waits
            let keep = !m.read_ok;
            let dcu = absorb(m.usage.cu.saturating_sub(o.usage.cu), [o.cred_u, m.cred_u], [o.pass_u, m.pass_u], keep, [&mut m.cred_u, &mut m.pass_u]);
            self.u = self.u.saturating_add(m.usage.u.saturating_sub(o.usage.u).saturating_add(dcu));
            let dcs = absorb(m.usage.cs.saturating_sub(o.usage.cs), [o.cred_s, m.cred_s], [o.pass_s, m.pass_s], keep, [&mut m.cred_s, &mut m.pass_s]);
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

// ---------------------------------------------------------------- Linux: per-process disk I/O

/// One process of a job's cgroup at the last per-process I/O sample.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct IoMember {
    pid: i32,
    ppid: i32,
    /// starttime (clock ticks after boot): tells a reused pid apart
    start: u64,
    /// read_bytes, write_bytes of /proc/<pid>/io
    io: [u64; 2],
    /// bytes already counted for vanished children that the parent's
    /// counters have not absorbed yet (by their reaping)
    cred: [u64; 2],
}

/// Disk bytes of a cgroup whose io controller is not enabled (no io.stat:
/// systemd delegates only cpu, memory and pids to the user manager by
/// default, so agent-coord's scopes have none): the sum of /proc/<pid>/io
/// read_bytes and write_bytes over the processes in cgroup.procs.
///
/// A process's counters include those of the children it reaped, so a
/// vanished member's counted bytes become a credit of its nearest ancestor
/// still in the cgroup, which offsets the jump of its counters when the
/// child is reaped (as for CPU in [`Tree`]). Not counted: processes that
/// lived less than one 2 s tick and were reaped outside the cgroup, and
/// bytes of processes that exited before bedside started. Undercounted:
/// an ancestor's own I/O up to the bytes of a vanished descendant that was
/// orphaned and reaped elsewhere (its credit is never used up).
#[derive(Default)]
struct ProcIo {
    members: Vec<IoMember>,
    next: Vec<IoMember>,
    /// bytes read and written since the job was found
    total: [u64; 2],
}

impl ProcIo {
    /// Add what the cgroup's processes read and wrote since the last call.
    /// `now` gives each process now as (pid, ppid, start, counters), the
    /// counters None when /proc/<pid>/io could not be read.
    fn sample(&mut self, now: impl IntoIterator<Item = (i32, i32, u64, Option<[u64; 2]>)>) -> [u64; 2] {
        let mut next = std::mem::take(&mut self.next);
        next.clear();
        for (pid, ppid, start, io) in now {
            let io = match io {
                Some(io) => io,
                // unreadable now: keep the last counters
                None => match self.find(pid, start) {
                    Some(o) => o.io,
                    None => continue,
                },
            };
            next.push(IoMember { pid, ppid, start, io, cred: [0; 2] });
        }
        next.sort_unstable_by_key(|m| m.pid);
        next.dedup_by_key(|m| m.pid);
        // vanished members: what was counted of them goes to the credit of
        // the nearest ancestor still here (a child and its parent reaped in
        // the same tick both end in the grandparent's counters)
        for o in &self.members {
            if find_io(&next, o.pid, o.start).is_some() {
                continue;
            }
            // a process moved to another cgroup cannot be told apart from
            // one that exited
            if let Some((p, _)) = heir(&self.members, &next, o, |_, _| false) {
                let p = &mut next[p];
                for k in 0..2 {
                    p.cred[k] = p.cred[k].saturating_add(o.io[k].saturating_add(o.cred[k]));
                }
            }
        }
        for m in next.iter_mut() {
            let o = find_io(&self.members, m.pid, m.start).unwrap_or_default();
            for k in 0..2 {
                let mut d = m.io[k].saturating_sub(o.io[k]);
                let cred = o.cred[k].saturating_add(m.cred[k]);
                let take = d.min(cred);
                d -= take;
                m.cred[k] = cred - take;
                self.total[k] = self.total[k].saturating_add(d);
            }
        }
        self.next = std::mem::replace(&mut self.members, next);
        self.total
    }

    fn find(&self, pid: i32, start: u64) -> Option<IoMember> {
        find_io(&self.members, pid, start)
    }
}

fn find_io(list: &[IoMember], pid: i32, start: u64) -> Option<IoMember> {
    let i = list.partition_point(|m| m.pid < pid);
    list.get(i).filter(|m| m.pid == pid && m.start == start).copied()
}

/// ppid, starttime and disk counters of a process from its /proc/<pid>/stat
/// and /proc/<pid>/io texts (counters None when io is unreadable).
fn proc_io_entry(pid: i32, stat: &[u8], io: Option<&[u8]>) -> Option<(i32, i32, u64, Option<[u64; 2]>)> {
    let st = crate::procs::parse_stat(stat)?;
    Some((pid, st.ppid, st.start, io.and_then(crate::procs::parse_io)))
}

/// Per-process disk bytes of the cgroup's processes (`pids_text` is its
/// cgroup.procs).
#[cfg(target_os = "linux")]
fn sample_proc_io(pio: &mut ProcIo, pids_text: &str) -> [u64; 2] {
    let mut sb = [0u8; 1024];
    let mut ib = [0u8; 512];
    pio.sample(pids_text.lines().filter_map(|l| l.trim().parse::<i32>().ok()).filter_map(|pid| {
        let k = crate::procs::read_proc(pid, b"/stat", &mut sb)?;
        let io = crate::procs::read_proc(pid, b"/io", &mut ib).map(|n| &ib[..n]);
        proc_io_entry(pid, &sb[..k], io)
    }))
}

#[cfg(not(target_os = "linux"))]
fn sample_proc_io(pio: &mut ProcIo, _pids_text: &str) -> [u64; 2] {
    pio.total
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

/// `details`: the agent-coord agent (`as`) and repository (`repo`), and
/// the real label and unit; else the first two empty, the label "job N"
/// and a unit that names a service empty (`links::job_label`,
/// `links::job_unit_safe`).
fn common_json(b: &mut String, j: &Job, now: i64, details: bool) {
    b.push_str("{\"v\":1,\"lease\":");
    json::write_str(b, &j.lease.id);
    b.push_str(",\"unit\":");
    json::write_str(b, if details { &j.unit } else { crate::links::job_unit_safe(&j.unit) });
    b.push_str(",\"label\":");
    if details {
        json::write_str(b, &j.lease.label);
    } else {
        json::write_str(b, &crate::links::job_label(if j.lease.id.is_empty() { &j.unit } else { &j.lease.id }));
    }
    b.push_str(",\"as\":");
    json::write_str(b, if details { &j.lease.agent } else { "" });
    b.push_str(",\"repo\":");
    json::write_str(b, if details { &j.lease.repo } else { "" });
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

fn summary_json(b: &mut String, j: &Job, end: i64) {
    common_json(b, j, end, true);
    kv(b, "end", format_args!("{end}"));
    b.push('}');
}

#[cfg(test)]
fn live_json(b: &mut String, j: &Job, now: i64) {
    live_json_with_agent(b, j, now, None, true);
}

fn live_json_with_agent(b: &mut String, j: &Job, now: i64, agent: Option<&AgentLink>, details: bool) {
    common_json(b, j, now, details);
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
    if granted.is_nan() || granted <= 0.0 {
        return now;
    }
    let t = granted as i64;
    if sys::sane_time(t) { t } else { now }
}

/// Latest time month_name handles: the end of year 9999.
const MAX_MONTH_TS: i64 = 253_402_300_799;

/// "YYYY-MM" (UTC) of a timestamp.
pub fn month_name(ts: i64) -> String {
    let (y, m, _) = crate::timeutil::civil_from_days(ts.clamp(0, MAX_MONTH_TS) / 86400);
    format!("{y:04}-{m:02}")
}

/// Unix time of the first second of month `m` (1-12) of year `y`, UTC.
fn month_start(y: i32, m: i32) -> i64 {
    crate::timeutil::days_from_civil(y as i64, m as i64, 1) * 86400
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

/// The span of the first string value of `key` in a summary line. A
/// quote outside a JSON string is never escaped, so `,"key":"` matches
/// only the key itself, and the first one is the summary's own (its nested
/// objects come later).
fn str_field(line: &str, key: &str) -> Option<(usize, usize)> {
    let pat = format!(",\"{key}\":\"");
    let at = line.find(&pat)? + pat.len();
    let s = &line.as_bytes()[at..];
    let mut i = 0;
    while i < s.len() && s[i] != b'"' {
        i += if s[i] == b'\\' { 2 } else { 1 };
    }
    Some((at, (at + i).min(line.len())))
}

/// A finished job's summary (a `common_json` object) as the safe view
/// sends it, as `common_json` without `details` writes it: `as` and
/// `repo` empty, the label "job N" and a service's unit empty.
fn safe_summary(line: &str, out: &mut String) {
    let get = |k| str_field(line, k).map_or("", |(a, b)| &line[a..b]);
    let (lease, unit) = (get("lease"), get("unit"));
    let label = crate::links::job_label(if lease.is_empty() { unit } else { lease });
    let mut cuts: Vec<((usize, usize), &str)> = Vec::with_capacity(4);
    for (k, v) in [("unit", crate::links::job_unit_safe(unit)), ("label", label.as_str()), ("as", ""), ("repo", "")] {
        if let Some(span) = str_field(line, k) {
            cuts.push((span, v));
        }
    }
    cuts.sort_by_key(|c| c.0.0);
    let mut pos = 0;
    for ((a, b), v) in cuts {
        if a < pos {
            continue;
        }
        out.push_str(&line[pos..a]);
        // the values put in need no escapes
        out.push_str(v);
        pos = b;
    }
    out.push_str(&line[pos..]);
}

/// Most labels a `groups` answer lists (the most energy first).
const MAX_GROUPS: usize = 200;

/// `,"groups":[...]` (and `,"oldest":T`): the finished jobs that ended at
/// or after `since`, summed by label; without `details`, all of them in one
/// group, `links::ALL_JOBS` (which jobs shared a label is the label's to tell).
fn groups_json(dir: &Path, since: i64, details: bool, out: &mut String) {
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
        let key = if !details {
            crate::links::ALL_JOBS.to_string()
        } else if label.is_empty() {
            v.str_of("unit").to_string()
        } else {
            label.to_string()
        };
        let g = by.entry(key).or_default();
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
        let mut first = true;
        self.each(since, &mut |l| {
            if !std::mem::take(&mut first) {
                out.push(',');
            }
            out.push_str(l);
        })
    }

    /// Call `f` with each summary that ended at or after `since`, oldest
    /// first; false, calling nothing, when `since` reaches back past what
    /// is held.
    fn each(&self, since: i64, f: &mut dyn FnMut(&str)) -> bool {
        if since < self.floor {
            return false;
        }
        for (_, l) in self.lines.iter().filter(|(e, _)| *e >= since) {
            f(l);
        }
        true
    }
}

/// Development: CPU per job-tracker tick (uses --data for job files).
pub fn bench(cfg: &Config, args: &crate::Args) -> io::Result<()> {
    let n: u64 = args.opt("-n").and_then(|v| v.parse().ok()).unwrap_or(20).max(1);
    let mut reg = crate::series::Registry::new();
    let mut col = Collector::new(&mut reg)?;
    let mut s = crate::series::Sample::new();
    let mut tr = Tracker::new(cfg)?;
    let mut t = sys::now();
    t -= t.rem_euclid(2);
    for _ in 0..2 {
        s.reset(reg.count(), sys::now());
        col.sample(&mut reg, &mut s);
        tr.tick(t, &mut col);
        t += 2;
        std::thread::sleep(std::time::Duration::from_millis(1000));
    }
    tr.reset_profile();
    for _ in 0..n {
        std::thread::sleep(std::time::Duration::from_millis(2000));
        s.reset(reg.count(), sys::now());
        col.sample(&mut reg, &mut s);
        tr.tick(t, &mut col);
        t += 2;
    }
    let mut o = String::new();
    let mut total = 0;
    for (name, ns) in tr.profile() {
        let _ = writeln!(o, "{name}: {} us/tick", ns / n / 1000);
        total += ns;
    }
    let _ = writeln!(o, "total: {} us/tick ({} jobs)", total / n / 1000, tr.job_count());
    let mut so = io::stdout().lock();
    match so.write_all(o.as_bytes()).and_then(|_| so.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    /// A service no lease names is remembered as not a job until state.json
    /// changes; then it is looked up again and found.
    #[test]
    fn discovery_skips_non_job_services_until_the_leases_change() {
        let tmp = TmpDir::new("discover");
        let cg = tmp.0.join("cg");
        let ac = tmp.0.join("ac");
        std::fs::create_dir_all(cg.join("user.slice/foo.service")).unwrap();
        std::fs::create_dir_all(cg.join("user.slice/bar.service")).unwrap();
        std::fs::create_dir_all(&ac).unwrap();
        let state = ac.join("state.json");
        let write_state = |leases: &str, secs: u64| {
            std::fs::write(&state, format!(r#"{{"leases": {leases}}}"#)).unwrap();
            let f = std::fs::File::options().write(true).open(&state).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
        };
        write_state(r#"[{"id": "L1", "run_unit": "bar.service"}]"#, 1_000_000);
        let cfg = Config { data_dir: tmp.0.join("data"), cgroup_root: cg.clone(), agent_coord_dir: ac.clone(), ..Default::default() };
        let mut t = Tracker::new(&cfg).unwrap();
        t.refresh_leases(true);
        let now = sys::now();
        t.discover(now);
        assert_eq!(t.jobs.iter().map(|j| j.lease.id.as_str()).collect::<Vec<_>>(), ["L1"]);
        let foo = |t: &Tracker| t.slice_cache[0].units.iter().find(|u| u.name == "foo.service").unwrap().no_lease_gen;
        assert_eq!(foo(&t), Some(t.leases_gen));
        t.discover(now + 2);
        assert_eq!(t.jobs.len(), 1);
        // a lease now names foo.service, even with the exact same mtime (atomic replacement / size change)
        let tmp_state = ac.join("state.json.tmp");
        std::fs::write(&tmp_state, r#"{"leases": [{"id": "L1", "run_unit": "bar.service"}, {"id": "L2", "unit": "foo.service"}]}"#).unwrap();
        let f = std::fs::File::options().write(true).open(&tmp_state).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000)).unwrap();
        drop(f);
        std::fs::rename(&tmp_state, &state).unwrap();
        t.refresh_leases(true);
        t.discover(now + 4);
        let mut ids: Vec<&str> = t.jobs.iter().map(|j| j.lease.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["L1", "L2"]);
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

    /// The safe view (`[api] agent_details`): a job's agent-coord agent
    /// and repository are empty, live and finished; its label is "job N",
    /// the same for the same lease in every answer; a service's unit name
    /// is withheld; the numbers stay; the groups are one.
    #[test]
    fn agent_repo_and_label_are_withheld_without_details() {
        let tmp = TmpDir::new("jobsdetails");
        let mut cfg = Config { data_dir: tmp.0.clone(), ..Default::default() };
        crate::config::finish(&mut cfg);
        let mut t = Tracker::new(&cfg).unwrap();
        let now = sys::now();
        let lease = |id: &str| Lease {
            id: id.into(),
            label: "build \"as\":\"x secret-label".into(),
            agent: "wt-7".into(),
            repo: "me/secret".into(),
            cores: 4.0,
            ..Default::default()
        };
        let done = Job::new(lease("L9001"), "agent-coord-L9001-1.scope", now - 100);
        let named = Job::new(lease("L9003"), "secret-build.service", now - 100);
        // in memory (`j`) and in the month file (the groups)
        let mut file = String::new();
        for (j, end) in [(&done, now - 10), (&done, now - 5), (&named, now - 4)] {
            let mut line = String::new();
            summary_json(&mut line, j, end);
            file.push_str(&line);
            file.push('\n');
            t.recent.push(end, line);
        }
        std::fs::create_dir_all(&t.files.dir).unwrap();
        std::fs::write(t.files.dir.join(format!("{}.jsonl", month_name(now - 4))), file).unwrap();
        let mut live = Job::new(lease("L9002"), "pid-4242", now - 50);
        live.alive = true;
        t.jobs.push(live);
        let (n1, n2, n3) = (crate::links::job_label("L9001"), crate::links::job_label("L9002"), crate::links::job_label("L9003"));
        assert!(n1 != n2 && n2 != n3 && n1 != n3);
        for groups in [false, true] {
            let (mut full, mut safe) = (String::new(), String::new());
            if groups {
                t.write_groups_json(&mut full, now - 3600, &[], true);
                t.write_groups_json(&mut safe, now - 3600, &[], false);
            } else {
                t.write_json_with_agents(&mut full, now - 3600, &[], true);
                t.write_json_with_agents(&mut safe, now - 3600, &[], false);
            }
            assert!(full.contains("wt-7") && full.contains("me/secret") && full.contains("secret-label"), "{full}");
            for secret in ["wt-7", "me/secret", "secret", "build", "\\\""] {
                assert!(!safe.contains(secret), "{secret}: {safe}");
            }
            // bedside-proto's types hold every member: written back by
            // its writer, the answer is the same JSON
            for text in [&full, &safe] {
                let typed = crate::proto::jobs::parse(text.as_bytes()).unwrap();
                assert_eq!((typed.live.len(), typed.groups.is_some()), (1, groups), "{text}");
                let mut back = String::new();
                crate::proto::jobs::write(&mut back, &typed);
                assert!(crate::json::same_json(&crate::json::parse(text).unwrap(), &crate::json::parse(&back).unwrap()), "daemon: {text}\ncrate: {back}");
            }
            let v = crate::json::parse(&safe).unwrap();
            let jobs: Vec<&crate::json::Value> = ["live", "done"].iter().filter_map(|k| v.get(k)?.as_arr()).flatten().collect();
            assert_eq!(jobs.len(), if groups { 1 } else { 4 }, "{safe}");
            for j in jobs {
                let want = match j.str_of("lease") {
                    "L9001" => (n1.as_str(), "agent-coord-L9001-1.scope"),
                    "L9002" => (n2.as_str(), "pid-4242"),
                    _ => (n3.as_str(), ""),
                };
                assert_eq!((j.str_of("label"), j.str_of("unit"), j.str_of("as"), j.str_of("repo")), (want.0, want.1, "", ""), "{safe}");
                assert_eq!(j.num_of("res_cores"), Some(4.0), "the numbers stay");
            }
            if groups {
                let g = v.get("groups").and_then(|g| g.as_arr()).unwrap();
                assert_eq!(g.len(), 1, "{safe}");
                assert_eq!((g[0].str_of("label"), g[0].num_of("jobs")), (crate::links::ALL_JOBS, Some(3.0)));
            }
        }
        let mut out = String::new();
        safe_summary(r#"{"v":1,"lease":"L9009","unit":"x.service","label":"a\\","as":"a\\","repo":"r\"x","k":{"label":"inner"}}"#, &mut out);
        let n9 = crate::links::job_label("L9009");
        assert_eq!(
            out,
            format!(r#"{{"v":1,"lease":"L9009","unit":"","label":"{n9}","as":"","repo":"","k":{{"label":"inner"}}}}"#),
            "only the summary's own keys"
        );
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
        groups_json(&dir.0, now - 7 * 86400, true, &mut out);
        let v = crate::json::parse(&format!("{{\"x\":0{out}}}")).unwrap();
        let g = v.get("groups").and_then(crate::json::Value::as_arr).unwrap();
        assert_eq!(g.len(), 2, "{out}");
        assert_eq!((g[0].str_of("label"), g[0].num_of("gpu_h"), g[0].num_of("vram_peak")), ("train", Some(0.5), Some(1800.0)));
        assert_eq!((g[1].str_of("label"), g[1].num_of("jobs"), g[1].num_of("wh")), ("build", Some(2.0), Some(5.0)));
        assert_eq!((g[1].num_of("used_core_h"), g[1].num_of("res_core_h")), (Some(4.0), Some(8.0)));
        assert_eq!(v.num_of("oldest"), None, "the files reach back far enough");
        // a year asked, the files keep from the oldest job on
        let mut out = String::new();
        groups_json(&dir.0, now - 365 * 86400, true, &mut out);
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

    /// Ended jobs are kept for alert rules only once asked for, then
    /// handed over once each.
    #[test]
    fn ended_jobs_for_alert_rules() {
        let tmp = TmpDir::new("jobended");
        let cfg = Config { data_dir: tmp.0.clone(), ..Default::default() };
        let mut t = Tracker::new(&cfg).unwrap();
        let now = sys::now();
        let job = |id: &str, gpu_lock: bool| {
            Job::new(Lease { id: id.into(), label: "train".into(), agent: "a1".into(), gpu_lock, ..Default::default() }, "u", now - 60)
        };
        let mut a = job("L1", false);
        t.finish(&mut a, now);
        assert!(t.take_ended().is_empty(), "not kept before the first call");
        let (mut b, mut c) = (job("L2", true), job("L3", false));
        c.vram_peak = 1 << 20;
        let mut d = job("L4", false);
        t.finish(&mut b, now);
        t.finish(&mut c, now);
        t.finish(&mut d, now);
        let got = t.take_ended();
        assert_eq!(got.iter().map(|e| (e.lease.as_str(), e.gpu)).collect::<Vec<_>>(), [("L2", true), ("L3", true), ("L4", false)]);
        assert_eq!((got[0].label.as_str(), got[0].agent.as_str(), got[0].start, got[0].end), ("train", "a1", now - 60, now));
        assert!(t.take_ended().is_empty());
        // the rule went: nothing kept until asked again
        t.stop_ended();
        let mut e = job("L5", false);
        t.finish(&mut e, now);
        assert!(t.take_ended().is_empty(), "not kept while no rule asks");
    }

    /// A job ends when it is first seen gone, as `job.ended` says: the
    /// summary (`j`) and the `jobs.done` rules get that time, not the
    /// tick 10 s later that lets it go; one that comes back in between
    /// is still running.
    #[test]
    fn a_gone_job_ends_when_first_seen_gone() {
        let tmp = TmpDir::new("jobgone");
        let cfg = Config { data_dir: tmp.0.clone(), ..Default::default() };
        let mut t = Tracker::new(&cfg).unwrap();
        t.take_ended();
        let t0 = sys::now() - 100;
        let t0 = t0 - t0.rem_euclid(IV);
        let lease = |id: &str| Lease { id: id.into(), label: "demo-build".into(), granted: t0 as f64, ..Default::default() };
        t.jobs.push(Job::new(lease("L1"), "pid-1", t0));
        t.jobs.push(Job::new(lease("L2"), "pid-2", t0));
        let mut pt = 0;
        // both run 6 s; then L1 is gone for good, L2 gone for one tick
        let mut now = t0;
        while now <= t0 + 6 {
            for j in &mut t.jobs {
                j.alive = true;
                j.last_seen = now;
            }
            t.end_tick(now, &mut pt);
            now += IV;
        }
        let gone = now;
        while t.jobs.iter().any(|j| j.lease.id == "L1") {
            for j in &mut t.jobs {
                j.alive = j.lease.id == "L2" && now != gone;
                if j.alive {
                    j.last_seen = now;
                }
            }
            t.end_tick(now, &mut pt);
            assert!(now - gone <= 12, "let go after the grace");
            now += IV;
        }
        assert!(now - IV >= gone + 10, "kept through the grace");
        let ended = t.take_ended();
        assert_eq!(ended.iter().map(|e| (e.lease.as_str(), e.start, e.end)).collect::<Vec<_>>(), [("L1", t0, gone)]);
        let mut out = String::new();
        t.write_json(&mut out, t0);
        assert!(out.contains(&format!(r#""wall":{},"#, gone - t0)) && out.contains(&format!(r#""end":{gone}}}"#)), "{out}");
        // L2 came back: still running, and its later end is its own
        assert_eq!(t.jobs[0].gone_at, None);
        let back = now;
        t.jobs[0].alive = false;
        while !t.jobs.is_empty() {
            t.end_tick(now, &mut pt);
            now += IV;
        }
        assert_eq!(t.take_ended().iter().map(|e| (e.lease.as_str(), e.end)).collect::<Vec<_>>(), [("L2", back)]);
    }

    /// Answer bytes per 'j' request with a synthetic busy day of 200 finished
    /// jobs: the full 24 h window against the incremental ask.
    #[test]
    fn incremental_answer_is_small() {
        let tmp = TmpDir::new("jobbytes");
        let _no_flush = sys::test_no_flush();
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

    /// A lease whose pid moves to another process of the same tree (here
    /// from the command to the wrapper above it): what was counted is not
    /// counted again, so no tick shows the job's whole CPU at once.
    #[test]
    fn a_lease_pid_change_does_not_count_the_tree_twice() {
        let e = |pid, ppid, start_us| ProcEntry { pid, ppid, start_us };
        let usage = |w: u64, c: u64, g: u64| {
            move |p: i32| match p {
                10 => Some(Usage { u: w, ..Default::default() }),
                11 => Some(Usage { u: c, s: c / 2, ..Default::default() }),
                12 => Some(Usage { u: g, ..Default::default() }),
                _ => None,
            }
        };
        // wrapper 10 -> command 11 -> worker 12
        let mut procs = vec![e(10, 1, 5), e(11, 10, 6), e(12, 11, 7)];
        procs.sort_by_key(|p| (p.ppid, p.pid));
        let mut j = Job::new(Lease { pid: 11, ..Lease::default() }, "pid-11", 100);
        j.tree = Some(Box::default());
        j.tree_root = 11;
        let tr = j.tree.as_mut().unwrap();
        assert!(tr.sample(&procs, 11, 6, usage(1_000, 60_000, 40_000)));
        assert_eq!((tr.u, tr.s), (100_000, 30_000));
        restart_tree(&mut j, &Lease { pid: 10, ..Lease::default() });
        assert_eq!((j.tree_root, j.unit.as_str()), (10, "pid-10"));
        let tr = j.tree.as_mut().unwrap();
        assert!(tr.sample(&procs, 10, 5, usage(1_000, 62_000, 41_000)));
        // the wrapper's own 1000 is new; 11 and 12 add 2000 and 1000
        assert_eq!((tr.u, tr.s), (104_000, 31_000));
    }

    /// The lease's pid moves to the wrapper because the command exited
    /// (and the wrapper reaped it): the command's counted CPU offsets the
    /// wrapper's child-time jump though the wrapper was not in the tree.
    #[test]
    fn a_lease_pid_change_after_the_command_exited_counts_it_once() {
        let e = |pid, ppid, start_us| ProcEntry { pid, ppid, start_us };
        let mut j = Job::new(Lease { pid: 11, ..Lease::default() }, "pid-11", 100);
        j.tree = Some(Box::default());
        j.tree_root = 11;
        let tr = j.tree.as_mut().unwrap();
        assert!(tr.sample(&[e(10, 1, 5), e(11, 10, 6)], 11, 6, |p| (p == 11).then(|| cpu(60_000, 0))));
        assert_eq!(tr.u, 60_000);
        restart_tree(&mut j, &Lease { pid: 10, ..Lease::default() });
        let tr = j.tree.as_mut().unwrap();
        assert!(tr.sample(&[e(10, 1, 5)], 10, 5, |p| (p == 10).then(|| cpu(1_000, 60_000))));
        assert_eq!(tr.u, 61_000);
        // a root's parent that started after it is a reused pid: no credit
        let mut tr = Tree::default();
        assert!(tr.sample(&[e(10, 1, 50), e(11, 10, 6)], 11, 6, |p| (p == 11).then(|| cpu(60_000, 0))));
        assert!(tr.sample(&[e(10, 1, 50)], 10, 50, |p| (p == 10).then(|| cpu(1_000, 5_000))));
        assert_eq!(tr.u, 66_000);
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

    /// /proc/<pid>/stat and /proc/<pid>/io of a process in an agent-coord
    /// scope on a Linux host whose user manager has no io controller
    /// (cgroup.controllers "cpu memory pids", no io.stat), as read there.
    const STAT_BEDSIDE: &[u8] = b"1817489 (bedside) S 1 1806686 1806686 0 -1 4194304 7288 74 7 0 397 1762 0 0 39 19 2 0 12478713 215977984 8948 18446744073709551615 94607992346016 94607995597728 140737072558928 0 0 0 0 4100 17475 0 0 0 17 8 0 0 0 0 0 94607995688656 94607995691344 94608847343616 140737072565036 140737072565241 140737072565241 140737072566209 0\n";
    const IO_BEDSIDE: &[u8] =
        b"rchar: 322300587\nwchar: 11847398\nsyscr: 620129\nsyscw: 5438\nread_bytes: 5570560\nwrite_bytes: 253521920\ncancelled_write_bytes: 0\n";

    #[test]
    fn proc_io_entry_from_real_proc_files() {
        assert_eq!(proc_io_entry(1817489, STAT_BEDSIDE, Some(IO_BEDSIDE)), Some((1817489, 1, 12478713, Some([5570560, 253521920]))));
        // io unreadable (another user's process): counters unknown
        assert_eq!(proc_io_entry(1817489, STAT_BEDSIDE, None), Some((1817489, 1, 12478713, None)));
        assert_eq!(proc_io_entry(1817489, b"garbage", Some(IO_BEDSIDE)), None);
    }

    #[test]
    fn whole_lines_drops_a_cut_pid() {
        assert_eq!(whole_lines("12\n345\n67"), "12\n345\n");
        assert_eq!(whole_lines("12\n345\n"), "12\n345\n");
        assert_eq!(whole_lines("1234"), "");
    }

    #[test]
    fn proc_io_sums_processes_and_counts_reaped_children_once() {
        let mut p = ProcIo::default();
        // first sample: what the live processes did so far
        assert_eq!(p.sample([(10, 1, 100, Some([1000, 2000])), (11, 10, 110, Some([50, 0]))]), [1050, 2000]);
        // the child reads more, a grandchild appears
        assert_eq!(p.sample([(10, 1, 100, Some([1000, 2000])), (11, 10, 110, Some([80, 0])), (12, 11, 120, Some([0, 7]))]), [1080, 2007]);
        // the grandchild exits and 11 reaps it: its 7 written bytes (and 3
        // more after its last sample) appear in 11's counters
        assert_eq!(p.sample([(10, 1, 100, Some([1000, 2000])), (11, 10, 110, Some([80, 10]))]), [1080, 2010]);
        // 11 exits and 10 reaps it: 11's 80/10 move into 10's counters,
        // counted once; 10's own 5 read bytes count
        assert_eq!(p.sample([(10, 1, 100, Some([1085, 2010]))]), [1085, 2010]);
        // a reused pid is a new process; an unreadable one keeps its counters
        assert_eq!(p.sample([(10, 1, 100, None), (11, 10, 999, Some([4, 4]))]), [1089, 2014]);
        // the parent reads 15 bytes itself before reaping the vanished
        // child: the credit holds back 4 until the reap jump, then the total
        // is exact (1089 + 15, the child's writes once)
        assert_eq!(p.sample([(10, 1, 100, Some([1100, 2010]))]), [1100, 2014]);
        assert_eq!(p.sample([(10, 1, 100, Some([1104, 2014]))]), [1104, 2014]);
        // processes reaped outside the cgroup: what was seen stays counted
        assert_eq!(p.sample([]), [1104, 2014]);

        // a child and a grandchild both reaped within one tick: their counted
        // bytes reach the root's credit through the vanished child
        let mut p = ProcIo::default();
        assert_eq!(p.sample([(1, 0, 10, Some([0, 0])), (2, 1, 20, Some([100, 0])), (3, 2, 30, Some([1000, 0]))]), [1100, 0]);
        assert_eq!(p.sample([(1, 0, 10, Some([1100, 0]))]), [1100, 0]);
        assert_eq!(p.sample([(1, 0, 10, Some([1105, 0]))]), [1105, 0]);

        // the parent's pid now names another process: it reaped nothing
        let mut p = ProcIo::default();
        assert_eq!(p.sample([(10, 1, 100, Some([100, 0])), (11, 10, 110, Some([50, 0]))]), [150, 0]);
        assert_eq!(p.sample([(10, 1, 999, Some([20, 0]))]), [170, 0]);
        assert_eq!(p.sample([(10, 1, 999, Some([30, 0]))]), [180, 0]);
    }

    fn tree_procs(mut p: Vec<ProcEntry>) -> Vec<ProcEntry> {
        p.sort_by_key(|e| (e.ppid, e.pid));
        p
    }

    fn pe(pid: i32, ppid: i32, start_us: u64) -> ProcEntry {
        ProcEntry { pid, ppid, start_us }
    }

    fn cpu(u: u64, cu: u64) -> Usage {
        Usage { u, cu, ..Default::default() }
    }

    /// A child and its own child exit in one tick: the grandchild's counted
    /// CPU reaches the root's credit through the vanished child, so the
    /// root's child-time jump (both of them) is not counted again.
    #[test]
    fn tree_child_and_grandchild_exiting_together_count_once() {
        use std::collections::HashMap;
        let mut tr = Tree::default();
        let mut u: HashMap<i32, Usage> = HashMap::new();
        u.insert(10, cpu(1_000, 0));
        u.insert(11, cpu(2_000, 0));
        u.insert(12, cpu(100_000, 0));
        let p1 = tree_procs(vec![pe(10, 1, 5), pe(11, 10, 6), pe(12, 11, 7)]);
        assert!(tr.sample(&p1, 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 103_000);
        // 12 exits and 11 reaps it, 11 exits and 10 reaps it, in one tick
        u.insert(10, cpu(1_000, 2_000 + 100_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 103_000);
        // and the root's own and further child time still count
        u.insert(10, cpu(1_500, 102_000 + 700));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 104_200);
    }

    /// Three generations below the root vanish in one tick, having run on
    /// after their last sample: what they ran after it counts, once.
    #[test]
    fn tree_chain_of_three_vanishing_together_reaches_the_root() {
        use std::collections::HashMap;
        let mut tr = Tree::default();
        let mut u: HashMap<i32, Usage> = HashMap::new();
        u.insert(10, Usage { u: 10, s: 1, ..Default::default() });
        u.insert(11, Usage { u: 100, s: 10, ..Default::default() });
        u.insert(12, Usage { u: 1_000, s: 100, ..Default::default() });
        u.insert(13, Usage { u: 10_000, s: 1_000, ..Default::default() });
        let p1 = tree_procs(vec![pe(10, 1, 5), pe(11, 10, 6), pe(12, 11, 7), pe(13, 12, 8), pe(99, 1, 2)]);
        assert!(tr.sample(&p1, 10, 5, |p| u.get(&p).copied()));
        assert_eq!((tr.u, tr.s), (11_110, 1_111));
        // each runs on (13 by 5, 12 by 4, 11 by 3) before exiting; 12 reaps
        // 13, 11 reaps 12, 10 reaps 11
        let c13 = (10_005, 1_000);
        let c12 = (1_004 + c13.0, 100 + c13.1);
        let c11 = (103 + c12.0, 10 + c12.1);
        u.insert(10, Usage { u: 10, s: 1, cu: c11.0, cs: c11.1, ..Default::default() });
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(99, 1, 2)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!((tr.u, tr.s), (11_122, 1_111));
    }

    /// A pid reused in the same tick: a new child of the root takes the pid
    /// of the vanished child. The grandchild's credit goes to the root,
    /// which reaped both, not to the new process, which reaped nothing.
    #[test]
    fn tree_vanished_parent_whose_pid_is_reused_passes_its_credit_up() {
        use std::collections::HashMap;
        let mut tr = Tree::default();
        let mut u: HashMap<i32, Usage> = HashMap::new();
        u.insert(10, cpu(1_000, 0));
        u.insert(11, cpu(2_000, 0));
        u.insert(12, cpu(100_000, 0));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(11, 10, 6), pe(12, 11, 7)]), 10, 5, |p| u.get(&p).copied()));
        u.insert(10, cpu(1_000, 102_000));
        u.insert(11, cpu(500, 0));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(11, 10, 60)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 103_500);
        // the new 11 reaps a child of its own: counted in full
        u.insert(11, cpu(500, 4_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(11, 10, 60)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 107_500);
    }

    /// A child exits without reaping its own child, which is orphaned to
    /// launchd and runs on outside the tree: only the child's time comes
    /// back to the root, and the root's credit holds only that.
    #[test]
    fn tree_orphaned_grandchild_leaves_no_credit_behind() {
        use std::collections::HashMap;
        let mut tr = Tree::default();
        let mut u: HashMap<i32, Usage> = HashMap::new();
        u.insert(10, cpu(1_000, 0));
        u.insert(11, cpu(2_000, 0));
        u.insert(12, cpu(100_000, 0));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(11, 10, 6), pe(12, 11, 7)]), 10, 5, |p| u.get(&p).copied()));
        // 11 exits (reaped by 10); 12 now belongs to launchd and runs on
        u.insert(10, cpu(1_000, 2_000));
        u.insert(12, cpu(150_000, 0));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(12, 1, 7)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 103_000);
        // the root reaps another child it ran 3000 in: all of it counts
        u.insert(10, cpu(1_000, 5_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(12, 1, 7)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 106_000);
    }

    /// 13 exits and 12 reaps it, then 11 exits and 12 is orphaned to
    /// launchd: 13's CPU is in 12's child time, which the root never
    /// reaps, so it leaves the root no credit.
    #[test]
    fn tree_orphaned_reaper_keeps_its_childrens_credit() {
        use std::collections::HashMap;
        let mut tr = Tree::default();
        let mut u: HashMap<i32, Usage> = HashMap::new();
        u.insert(10, cpu(1_000, 0));
        u.insert(11, cpu(2_000, 0));
        u.insert(12, cpu(3_000, 0));
        u.insert(13, cpu(100_000, 0));
        let p1 = tree_procs(vec![pe(10, 1, 5), pe(11, 10, 6), pe(12, 11, 7), pe(13, 12, 8)]);
        assert!(tr.sample(&p1, 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 106_000);
        u.insert(10, cpu(1_000, 2_000));
        u.insert(12, cpu(3_000, 100_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(12, 1, 7)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 106_000);
        // the root reaps another child it ran 3000 in: all of it counts
        u.insert(10, cpu(1_000, 5_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(12, 1, 7)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 109_000);
    }

    /// 11 exits without reaping 12, and launchd reaps the orphaned 12
    /// before the next snapshot: 12's CPU never reaches the root, so the
    /// root keeps no credit for it to suppress a later child's CPU with.
    #[test]
    fn tree_orphan_reaped_by_launchd_before_the_snapshot_leaves_no_credit() {
        use std::collections::HashMap;
        let mut tr = Tree::default();
        let mut u: HashMap<i32, Usage> = HashMap::new();
        u.insert(10, cpu(1_000, 0));
        u.insert(11, cpu(2_000, 0));
        u.insert(12, cpu(100_000, 0));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(11, 10, 6), pe(12, 11, 7)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 103_000);
        // 11 exits (reaped by 10), 12 is orphaned, exits and is reaped by
        // launchd, all between two samples
        u.insert(10, cpu(1_000, 2_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 103_000);
        // the root reaps an unrelated child that ran 3000: all of it counts
        u.insert(10, cpu(1_000, 5_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 106_000);
    }

    /// A child's credit waits for its parent while the parent cannot be
    /// read (its counters held): the reap jump shows when it can again.
    #[test]
    fn tree_credit_waits_for_an_unreadable_parent() {
        use std::collections::HashMap;
        let mut tr = Tree::default();
        let mut u: HashMap<i32, Usage> = HashMap::new();
        u.insert(10, cpu(1_000, 0));
        u.insert(11, cpu(2_000, 0));
        u.insert(12, cpu(100_000, 0));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(11, 10, 6), pe(12, 11, 7)]), 10, 5, |p| u.get(&p).copied()));
        // 12 exits and 11 reaps it, 11 exits and 10 reaps it; 10 cannot be
        // read this time
        u.remove(&10);
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 103_000);
        u.insert(10, cpu(1_000, 102_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 103_000);
    }

    /// In 10 -> 11 -> 12 -> 13, unreadable 11 reaps 12 while launchd reaps
    /// the orphaned 13; then 10 reaps 11 before 11 is read again. 13's
    /// credit, held by 11, stays credit from past a vanished parent: it is
    /// not kept to hide a later child of 10.
    #[test]
    fn tree_held_credit_of_an_unreadable_member_that_exits_is_not_kept() {
        use std::collections::HashMap;
        let mut tr = Tree::default();
        let mut u: HashMap<i32, Usage> = HashMap::new();
        u.insert(10, cpu(1_000, 0));
        u.insert(11, cpu(2_000, 0));
        u.insert(12, cpu(3_000, 0));
        u.insert(13, cpu(100_000, 0));
        let p1 = tree_procs(vec![pe(10, 1, 5), pe(11, 10, 6), pe(12, 11, 7), pe(13, 12, 8)]);
        assert!(tr.sample(&p1, 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 106_000);
        u.remove(&11);
        u.remove(&12);
        u.remove(&13);
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5), pe(11, 10, 6)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 106_000);
        // 10 reaps 11 (its 2000 and the 3000 of 12 it reaped)
        u.insert(10, cpu(1_000, 5_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 106_000);
        // then an unrelated child that ran 3000: all of it counts
        u.insert(10, cpu(1_000, 8_000));
        assert!(tr.sample(&tree_procs(vec![pe(10, 1, 5)]), 10, 5, |p| u.get(&p).copied()));
        assert_eq!(tr.u, 109_000);
    }

    /// The cost of one sample in which a 256-deep chain under the root
    /// vanishes, with 1000 other processes in the table. Run with
    /// `cargo test --release tree_sample_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn tree_sample_cost() {
        let mut procs: Vec<ProcEntry> = (0..1000).map(|i| pe(5000 + i, 1, 1)).collect();
        procs.push(pe(10, 1, 5));
        for k in 0..256 {
            procs.push(pe(11 + k, 10 + k, 6 + k as u64));
        }
        let full = tree_procs(procs.clone());
        let mut gone = procs.clone();
        gone.retain(|p| !(11..11 + 256).contains(&p.pid));
        let gone = tree_procs(gone);
        let read = |p: i32| Some(cpu(p as u64, 0));
        let n = 20;
        let mut spent = std::time::Duration::ZERO;
        for _ in 0..n {
            let mut tr = Tree::default();
            assert!(tr.sample(&full, 10, 5, read));
            let t = std::time::Instant::now();
            assert!(tr.sample(&gone, 10, 5, read));
            spent += t.elapsed();
        }
        println!("tree_sample_cost: {:.3} ms per sample with the chain vanishing", spent.as_secs_f64() * 1e3 / n as f64);
    }

    /// A process of [`TreeSim`]: its counters as the kernel keeps them.
    #[derive(Clone, Copy)]
    struct SimProc {
        pid: i32,
        ppid: i32,
        start: u64,
        u: u64,
        s: u64,
        cu: u64,
        cs: u64,
    }

    /// Random process trees under a root (pid 10) on a host of `NCORES`
    /// cores: forks, children that live less than a tick, subtrees that
    /// exit bottom up within one tick (each parent reaping its children),
    /// orphans (some reaped by launchd before the next snapshot), processes
    /// that cannot be read at some samples, and pids reused from a small
    /// pool. `real` is the CPU every process of the tree really used while
    /// in it.
    struct TreeSim {
        rng: u64,
        procs: Vec<SimProc>,
        next_start: u64,
        orphans: bool,
        /// some processes cannot be read at a sample (`hidden`)
        unreadable: bool,
        hidden: Vec<i32>,
        budget: u64,
        real: u64,
    }

    const NCORES: u64 = 10;
    const TICK_NS: u64 = 2_000_000_000;

    impl TreeSim {
        fn rand(&mut self, n: u64) -> u64 {
            self.rng = self.rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.rng >> 33) % n.max(1)
        }
        /// Up to one tick of CPU for one process, out of the host's budget.
        fn run(&mut self) -> (u64, u64) {
            let r = self.rand(TICK_NS + 1).min(self.budget);
            self.budget -= r;
            self.real += r;
            let s = self.rand(r + 1) / 4;
            (r - s, s)
        }
        fn in_tree(&self, i: usize) -> bool {
            let mut pid = self.procs[i].pid;
            for _ in 0..self.procs.len() {
                if pid == 10 {
                    return true;
                }
                match self.procs.iter().find(|p| p.pid == pid) {
                    Some(p) => pid = p.ppid,
                    None => return false,
                }
            }
            false
        }
        fn free_pid(&mut self) -> Option<i32> {
            let pid = 11 + self.rand(24) as i32;
            (!self.procs.iter().any(|p| p.pid == pid)).then_some(pid)
        }
        fn spawn(&mut self, ppid: i32) -> Option<usize> {
            let pid = self.free_pid()?;
            self.next_start += 1;
            self.procs.push(SimProc { pid, ppid, start: self.next_start, u: 0, s: 0, cu: 0, cs: 0 });
            Some(self.procs.len() - 1)
        }
        /// `pid` exits after its children (each reaped by it, or orphaned),
        /// and its parent reaps it.
        fn exit(&mut self, pid: i32) {
            let kids: Vec<i32> = self.procs.iter().filter(|p| p.ppid == pid).map(|p| p.pid).collect();
            for k in kids {
                if self.orphans && self.rand(3) == 0 {
                    self.procs.iter_mut().find(|p| p.pid == k).unwrap().ppid = 1;
                    // and maybe exits and is reaped by launchd before the
                    // next snapshot (its own children orphaned in turn)
                    if self.rand(2) == 0 {
                        self.procs.retain(|p| p.pid != k);
                        for p in self.procs.iter_mut().filter(|p| p.ppid == k) {
                            p.ppid = 1;
                        }
                    }
                } else {
                    self.exit(k);
                }
            }
            let i = self.procs.iter().position(|p| p.pid == pid).unwrap();
            let me = self.procs.remove(i);
            if let Some(p) = self.procs.iter_mut().find(|p| p.pid == me.ppid) {
                p.cu += me.u + me.cu;
                p.cs += me.s + me.cs;
            }
        }
        /// One 2 s tick of activity.
        fn tick(&mut self) {
            self.budget = NCORES * TICK_NS;
            for i in 0..self.procs.len() {
                if self.in_tree(i) {
                    let (u, s) = self.run();
                    self.procs[i].u += u;
                    self.procs[i].s += s;
                } else {
                    // orphans run too, outside the tree and its budget
                    self.procs[i].u += 1_000;
                }
            }
            for _ in 0..self.rand(8) {
                let tree: Vec<usize> = (0..self.procs.len()).filter(|&i| self.in_tree(i)).collect();
                let i = tree[self.rand(tree.len() as u64) as usize];
                let pid = self.procs[i].pid;
                match self.rand(3) {
                    0 => {
                        self.spawn(pid);
                    }
                    // a child (with a child of its own) that lives and is
                    // reaped between two samples
                    1 => {
                        if let Some(c) = self.spawn(pid) {
                            let (u, s) = self.run();
                            self.procs[c].u += u;
                            self.procs[c].s += s;
                            let cpid = self.procs[c].pid;
                            if let Some(g) = self.spawn(cpid) {
                                let (u, s) = self.run();
                                self.procs[g].u += u;
                                self.procs[g].s += s;
                            }
                            self.exit(cpid);
                        }
                    }
                    _ => {
                        if pid != 10 {
                            self.exit(pid);
                        }
                    }
                }
            }
        }
        /// Which processes (not the root) cannot be read at the next sample.
        fn hide(&mut self) {
            self.hidden.clear();
            if self.unreadable {
                for i in 0..self.procs.len() {
                    if self.procs[i].pid != 10 && self.rand(4) == 0 {
                        self.hidden.push(self.procs[i].pid);
                    }
                }
            }
        }
        fn table(&self) -> Vec<ProcEntry> {
            let mut v: Vec<ProcEntry> = self.procs.iter().map(|p| pe(p.pid, p.ppid, p.start)).collect();
            v.push(pe(99, 1, 0));
            tree_procs(v)
        }
        fn usage(&self, pid: i32) -> Option<Usage> {
            if self.hidden.contains(&pid) {
                return None;
            }
            let p = self.procs.iter().find(|p| p.pid == pid)?;
            Some(Usage { u: p.u, s: p.s, cu: p.cu, cs: p.cs, ..Default::default() })
        }
    }

    /// Property: whatever the trees do, a tick never counts more CPU than
    /// the tree really used in it (so never more cores than the host has),
    /// the total never exceeds what the processes really used, when
    /// everything is reaped inside the tree the total is exact, and no
    /// credit is left over afterwards to hide a later child's CPU.
    #[test]
    fn tree_cpu_never_exceeds_what_the_processes_used() {
        for seed in 0..1000u64 {
            for (orphans, unreadable) in [(false, false), (true, false), (false, true), (true, true)] {
                let rng = seed * 4 + orphans as u64 * 2 + unreadable as u64;
                let mut sim = TreeSim { rng, procs: Vec::new(), next_start: 100, orphans, unreadable, hidden: Vec::new(), budget: 0, real: 0 };
                sim.procs.push(SimProc { pid: 10, ppid: 1, start: 5, u: 0, s: 0, cu: 0, cs: 0 });
                let mut tr = Tree::default();
                assert!(tr.sample(&sim.table(), 10, 5, |p| sim.usage(p)));
                for t in 0..40 {
                    let (before, real0) = (tr.u + tr.s, sim.real);
                    sim.tick();
                    sim.hide();
                    assert!(tr.sample(&sim.table(), 10, 5, |p| sim.usage(p)));
                    // (a process read again after being unreadable adds the
                    // ticks it missed at once)
                    if !unreadable {
                        let (counted, used) = (tr.u + tr.s - before, sim.real - real0);
                        assert!(counted <= used, "seed {seed} orphans {orphans} tick {t}: counted {counted} > used {used}");
                        assert!(counted <= NCORES * TICK_NS, "seed {seed} tick {t}: {} cores", counted as f64 / TICK_NS as f64);
                    }
                    assert!(tr.u + tr.s <= sim.real, "seed {seed} tick {t}: total {} > real {}", tr.u + tr.s, sim.real);
                }
                // the root reaps all that is left of its tree
                let kids: Vec<i32> = sim.procs.iter().filter(|p| p.ppid == 10).map(|p| p.pid).collect();
                for k in kids {
                    sim.exit(k);
                }
                sim.hidden.clear();
                assert!(tr.sample(&sim.table(), 10, 5, |p| sim.usage(p)));
                if !orphans {
                    assert_eq!(tr.u + tr.s, sim.real, "seed {seed} unreadable {unreadable}");
                }
                // no credit is left over to hide a later child's CPU
                let before = tr.u + tr.s;
                sim.procs.iter_mut().find(|p| p.pid == 10).unwrap().cu += 3_000;
                assert!(tr.sample(&sim.table(), 10, 5, |p| sim.usage(p)));
                assert_eq!(tr.u + tr.s - before, 3_000, "seed {seed} orphans {orphans} unreadable {unreadable}");
            }
        }
    }

    #[test]
    fn refresh_leases_tracks_create_update_remove_and_dir_lifecycle() {
        let tmp = TmpDir::new("leases-watch");
        let ac = tmp.0.join("nested/agent-coord");
        let state = ac.join("state.json");
        let cfg = Config { data_dir: tmp.0.join("data"), cgroup_root: tmp.0.join("cg"), agent_coord_dir: ac.clone(), ..Default::default() };
        let mut t = Tracker::new(&cfg).unwrap();
        let ids = |t: &Tracker| -> Vec<String> { t.leases.iter().map(|l| l.id.clone()).collect() };

        // 1. Directory missing at start: idle refreshes stay empty.
        t.refresh_leases(true);
        t.refresh_leases(true);
        assert!(t.leases.is_empty());

        // 2. Directory and state.json appear.
        std::fs::create_dir_all(&ac).unwrap();
        std::fs::write(&state, r#"{"leases": [{"id": "L1", "pid": 123, "label": "build"}]}"#).unwrap();
        t.refresh_leases(true);
        assert_eq!(ids(&t), ["L1"]);
        // Unchanged tick stays identical.
        t.refresh_leases(true);
        assert_eq!(ids(&t), ["L1"]);

        // 3. Atomic rename with the exact same mtime (different size on all OSes;
        //    on Unix, also same-size rename detected via inode).
        let fixed_mt = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let set_mt = |p: &Path| {
            let f = std::fs::File::options().write(true).open(p).unwrap();
            f.set_modified(fixed_mt).unwrap();
        };
        set_mt(&state);
        t.refresh_leases(true);
        assert_eq!(ids(&t), ["L1"]);

        let tmp_state = ac.join("state.json.tmp");
        std::fs::write(&tmp_state, r#"{"leases": [{"id": "L2", "pid": 456, "label": "train-v2"}]}"#).unwrap();
        set_mt(&tmp_state);
        std::fs::rename(&tmp_state, &state).unwrap();
        t.refresh_leases(true);
        assert_eq!(ids(&t), ["L2"]);

        #[cfg(unix)]
        {
            std::fs::write(&tmp_state, r#"{"leases": [{"id": "L2b", "pid": 45, "label": "train-v2"}]}"#).unwrap();
            set_mt(&tmp_state);
            std::fs::rename(&tmp_state, &state).unwrap();
            t.refresh_leases(true);
            assert_eq!(ids(&t), ["L2b"]);
        }

        // 4. In-place update to empty leases array (fast-path).
        std::fs::write(&state, r#"{"leases": [], "read": {"a": 1}}"#).unwrap();
        t.refresh_leases(true);
        assert!(t.leases.is_empty());

        // 5. Add lease again, then remove state.json -> leases clear.
        std::fs::write(&state, r#"{"leases": [{"id": "L3", "pid": 789}]}"#).unwrap();
        t.refresh_leases(true);
        assert_eq!(ids(&t), ["L3"]);

        std::fs::remove_file(&state).unwrap();
        t.refresh_leases(true);
        assert!(t.leases.is_empty());
        assert!(t.state_stamp.is_none());

        // 6. Recreate state.json, then remove the whole agent_coord_dir -> leases clear.
        std::fs::write(&state, r#"{"leases": [{"id": "L4", "pid": 111}]}"#).unwrap();
        t.refresh_leases(true);
        assert_eq!(ids(&t), ["L4"]);

        std::fs::remove_dir_all(&ac).unwrap();
        t.refresh_leases(true);
        assert!(t.leases.is_empty());

        // 7. Recreate agent_coord_dir and state.json -> detected again.
        std::fs::create_dir_all(&ac).unwrap();
        std::fs::write(&state, r#"{"leases": [{"id": "L5", "pid": 222}]}"#).unwrap();
        t.refresh_leases(true);
        assert_eq!(ids(&t), ["L5"]);
    }
}
