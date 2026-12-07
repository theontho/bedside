//! Per-job tracking for agent-coord leases (Linux, cgroup v2).
//!
//! Every 2 s: discover agent-coord job cgroups under the user manager
//! (`agent-coord-<lease>-<pid>.scope` and the leases' `run_unit`/`unit`
//! services), map them to lease id, label and requester from agent-coord's
//! state.json (read-only), and sample cpu.stat, memory.current/peak, io.stat,
//! pressure and NVML per-process VRAM/SM. Series go to jobs/<day>.vjs in
//! 5-minute blocks; a summary line goes to jobs/<YYYY-MM>.jsonl when the job
//! ends. See docs/FORMAT.md ("Job files").
use crate::codec::{self, MISSING, Put, Reader, Scratch};
use crate::collect::Collector;
use crate::collect::parse::{self, CpuStat};
use crate::config::Config;
use crate::json::{self, Value};
use crate::store::QueryResult;
use crate::sys;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Write as _};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const INTERVAL: u32 = 2;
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

/// vitals keeps lease strings in 96-byte buffers; truncate the same way
/// (at a char boundary) so summaries match.
const STR_MAX: usize = 96;
fn short(s: &str) -> String {
    let mut n = s.len().min(STR_MAX);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    s[..n].to_string()
}

#[derive(Clone, Debug, Default)]
pub struct Lease {
    pub id: String,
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
            cpu_delta_us: 0.0,
            block_start: 0,
            block: Box::new([[i32::MIN; BLOCK_SLOTS]; NS]),
            block_used: false,
            last: [MISSING; NS],
            spark: [f32::NAN; 60],
            spark_head: 0,
            alive: true,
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
        const FILES: [&str; 8] =
            ["cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"];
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
        j.block[si][slot] = v.clamp(i32::MIN as i64 + 1, i32::MAX as i64) as i32;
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

/// pread from offset 0 until EOF or `buf` is full; None on error or non-UTF-8.
fn read_text<'a>(f: &Option<File>, buf: &'a mut [u8]) -> Option<&'a str> {
    let f = f.as_ref()?;
    let mut n = 0;
    while n < buf.len() {
        match f.read_at(&mut buf[n..], n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    std::str::from_utf8(&buf[..n]).ok()
}

const PROF_NAMES: [&str; 8] = ["leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util"];

pub struct Tracker {
    agent_coord_dir: PathBuf,
    cgroup_root: PathBuf,
    retention_s: i64,
    jobs: Vec<Job>,
    leases: Vec<Lease>,
    state_mtime: Option<SystemTime>,
    state_checked_ns: Option<u64>,
    // accumulated machine energy since the last job tick
    acc_busy_us: f64,
    acc_pkg_j: f64,
    acc_pkg_known: bool,
    acc_gpu_j: [f64; crate::collect::MAX_GPUS],
    last_gpu_query: i64,
    last_persist: i64,
    last_retention: i64,
    files: Files,
    #[cfg(target_os = "linux")]
    procs_buf: Vec<crate::collect::nvml::ProcessInfo>,
    #[cfg(target_os = "linux")]
    putil_buf: Vec<crate::collect::nvml::ProcessUtil>,
    prof_ns: [u64; 8],
    shut: bool,
}

fn mark(prof: &mut [u64; 8], slot: usize, t: &mut u64) {
    let n = sys::thread_cpu_ns();
    prof[slot] += n.saturating_sub(*t);
    *t = n;
}

impl Tracker {
    pub fn new(cfg: &Config) -> io::Result<Tracker> {
        let dir = cfg.data_dir.join("jobs");
        sys::mkdirp(&dir)?;
        Ok(Tracker {
            agent_coord_dir: cfg.agent_coord_dir.clone(),
            cgroup_root: cfg.cgroup_root.clone(),
            retention_s: cfg.jobs_retention,
            jobs: Vec::new(),
            leases: Vec::new(),
            state_mtime: None,
            state_checked_ns: None,
            acc_busy_us: 0.0,
            acc_pkg_j: 0.0,
            acc_pkg_known: false,
            acc_gpu_j: [0.0; crate::collect::MAX_GPUS],
            last_gpu_query: 0,
            last_persist: 0,
            last_retention: 0,
            files: Files { dir, scratch: Scratch::new() },
            #[cfg(target_os = "linux")]
            procs_buf: vec![Default::default(); 256],
            #[cfg(target_os = "linux")]
            putil_buf: vec![Default::default(); 256],
            prof_ns: [0; 8],
            shut: false,
        })
    }

    // ------------------------------------------------------------ agent-coord state

    /// Re-read the leases from state.json if it changed (rate-limited).
    fn refresh_leases(&mut self, force: bool) {
        let now_ns = sys::mono_ns();
        if !force && self.state_checked_ns.is_some_and(|t| now_ns - t < 60_000_000_000) {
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
        self.leases
            .iter()
            .find(|l| (!l.run_unit.is_empty() && l.run_unit == unit) || (!l.unit.is_empty() && l.unit == unit))
            .cloned()
    }

    // ------------------------------------------------------------ discovery

    fn discover(&mut self, now: i64) {
        let root = self.cgroup_root.clone();
        for slice_name in sys::list_dir(&root) {
            if !slice_name.ends_with(".slice") {
                continue;
            }
            let sdir = root.join(&slice_name);
            for unit in sys::list_dir(&sdir) {
                let is_scope = unit.starts_with("agent-coord-L") && unit.ends_with(".scope");
                let is_service = unit.ends_with(".service") && unit != "agent-coord.service";
                if !is_scope && !is_service {
                    continue;
                }
                if let Some(j) = self.jobs.iter_mut().find(|j| j.unit == unit) {
                    j.last_seen = now;
                    continue;
                }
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
                self.add_job(lease, &unit, &sdir.join(&unit), now);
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

        // finished jobs: cgroup gone
        let mut i = 0;
        while i < self.jobs.len() {
            if !self.jobs[i].alive && now - self.jobs[i].last_seen > 10 {
                let mut j = self.jobs.swap_remove(i);
                self.finish(&mut j, now);
            } else {
                i += 1;
            }
        }
        mark(&mut self.prof_ns, 5, &mut pt);
        if now - self.last_persist >= 60 {
            self.persist();
            self.last_persist = now;
        }
        if now - self.last_retention >= 86400 {
            self.retention(now);
            self.last_retention = now;
        }
        mark(&mut self.prof_ns, 4, &mut pt);
    }

    /// Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup.
    /// NVML per-process queries cost ~1.5 ms each, so they run every 10 s and
    /// the values are held in between (also skipped when no job is running).
    #[cfg(target_os = "linux")]
    fn sample_gpu(&mut self, col: &mut Collector, now: i64) {
        let Some(nv) = col.nv.as_mut() else { return };
        let any = self.jobs.iter().any(|j| j.alive);
        if any && now - self.last_gpu_query >= GPU_EVERY {
            self.last_gpu_query = now;
            for j in &mut self.jobs {
                j.vram_now = 0;
                j.sm_now = 0.0;
                j.sm_seen = false;
            }
            for d in 0..nv.n() {
                let mut pt = sys::thread_cpu_ns();
                let np = nv.processes(d, &mut self.procs_buf);
                mark(&mut self.prof_ns, 6, &mut pt);
                for p in &self.procs_buf[..np] {
                    let Some(ji) = job_of_pid(&self.jobs, p.pid) else { continue };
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
                    let Some(ji) = job_of_pid(&self.jobs, u.pid) else { continue };
                    let j = &mut self.jobs[ji];
                    j.sm_now += sum / cnt;
                    j.sm_seen = true;
                }
            }
            for j in &mut self.jobs {
                j.sm_now = j.sm_now.min(100.0);
            }
        }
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
    fn sample_gpu(&mut self, _col: &mut Collector, _now: i64) {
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
        let Ok(mut f) = sys::open_append(&path) else { return };
        if f.write_all(b.as_bytes()).is_ok() {
            let _ = sys::fsync(&f);
        }
    }

    /// Persist live accumulators so a daemon restart keeps job energy and peaks.
    fn persist(&self) {
        let mut b = String::new();
        for j in self.jobs.iter().filter(|j| j.alive) {
            let _ = writeln!(
                b,
                "{} {} {:.3} {:.3} {:.3} {} {} {:.1} {} {:.1}",
                j.unit, j.start, crate::sys::zf(j.e_cpu_j), crate::sys::zf(j.e_gpu_j), crate::sys::zf(j.cores_max), j.mem_peak, j.vram_peak, crate::sys::zf(j.sm_sum), j.sm_n, crate::sys::zf(j.gpu_active_s));
        }
        let _ = sys::write_atomic(&self.files.dir, "live.state", b.as_bytes());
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

    /// JSON for the 'j' request: `{"live":[...],"done":[...]}`, with summaries
    /// of jobs that ended at or after `since` (none when `since` is 0).
    pub fn write_json(&self, out: &mut String, since: i64) {
        let now = sys::now();
        out.push_str("{\"live\":[");
        for (i, j) in self.jobs.iter().filter(|j| j.alive).enumerate() {
            if i > 0 {
                out.push(',');
            }
            live_json(out, j, now);
        }
        out.push_str("],\"done\":[");
        if since > 0 {
            append_summaries(&self.files.dir, since, out);
        }
        out.push_str("]}");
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
        self.prof_ns = [0; 8];
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        self.shutdown();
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
    let num = |t: &str| parse::parse_u64(t.trim_matches([' ', '\n']));
    if let Some(cur) = read_text(&j.files[1], &mut buf).and_then(num) {
        files.record(j, now, s::MEM, (cur >> 20) as i64);
        j.mem_sum += cur as f64;
        j.mem_n += 1;
        j.mem_peak = j.mem_peak.max(cur);
    }
    if let Some(pk) = read_text(&j.files[2], &mut buf).and_then(num) {
        j.mem_peak = j.mem_peak.max(pk);
    }
    if let Some(m) = read_text(&j.files[3], &mut buf) {
        let io = parse::parse_io_stat(m);
        if j.io_base.is_none() {
            j.io_base = Some(io);
        }
        if let Some(p) = j.prev_io
            && dt > 0.0
        {
            files.record(j, now, s::IO_R, parse::sig(io[0].saturating_sub(p[0]) as f64 / 1024.0 / dt, 2) as i64);
            files.record(j, now, s::IO_W, parse::sig(io[1].saturating_sub(p[1]) as f64 / 1024.0 / dt, 2) as i64);
        }
        j.prev_io = Some(io);
        j.io = io;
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

#[cfg(target_os = "linux")]
fn job_of_pid(jobs: &[Job], pid: u32) -> Option<usize> {
    let text = sys::read_small(format!("/proc/{pid}/cgroup"))?;
    let cg = parse::cgroup_v2_path(&text)?;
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
    kv(b, "res_cores", format_args!("{:.2}", crate::sys::zf(j.lease.cores)));
    kv(b, "res_mem", format_args!("{:.0}", crate::sys::zf(j.lease.mem)));
    let base = j.cpu_base.unwrap_or(j.cpu);
    let user_s = j.cpu.user_us.saturating_sub(base.user_us) as f64 / 1e6;
    let sys_s = j.cpu.system_us.saturating_sub(base.system_us) as f64 / 1e6;
    // CPU time since the cgroup was created when we saw it from the start
    let total_user = j.cpu.user_us as f64 / 1e6;
    let total_sys = j.cpu.system_us as f64 / 1e6;
    kv(b, "cpu_user_s", format_args!("{total_user:.1}", total_user = crate::sys::zf(total_user)));
    kv(b, "cpu_sys_s", format_args!("{total_sys:.1}", total_sys = crate::sys::zf(total_sys)));
    kv(b, "cpu_seen_s", format_args!("{:.1}", crate::sys::zf(user_s + sys_s)));
    let wall = (now - j.start).max(1) as f64;
    // without a grant time the cgroup may predate what we saw: use observed CPU only
    let avg = if j.lease.granted > 0.0 {
        (total_user + total_sys) / wall
    } else {
        (user_s + sys_s) / (now - j.seen_start).max(1) as f64
    };
    kv(b, "cores_avg", format_args!("{avg:.2}", avg = crate::sys::zf(avg)));
    kv(b, "cores_p95", format_args!("{:.2}", crate::sys::zf(cores_p95(j))));
    kv(b, "cores_max", format_args!("{:.2}", crate::sys::zf(j.cores_max)));
    kv(b, "mem_peak", format_args!("{}", j.mem_peak));
    kv(b, "mem_avg", format_args!("{:.0}", crate::sys::zf(if j.mem_n > 0 { j.mem_sum / j.mem_n as f64 } else { 0.0 })));
    kv(b, "io_r", format_args!("{}", j.io[0]));
    kv(b, "io_w", format_args!("{}", j.io[1]));
    kv(b, "psi_cpu_s", format_args!("{:.1}", crate::sys::zf(j.psi_us[0] as f64 / 1e6)));
    kv(b, "psi_mem_s", format_args!("{:.1}", crate::sys::zf(j.psi_us[1] as f64 / 1e6)));
    kv(b, "psi_io_s", format_args!("{:.1}", crate::sys::zf(j.psi_us[2] as f64 / 1e6)));
    kv(b, "vram_peak", format_args!("{}", j.vram_peak));
    kv(b, "sm_avg", format_args!("{:.1}", crate::sys::zf(if j.sm_n > 0 { j.sm_sum / j.sm_n as f64 } else { 0.0 })));
    kv(b, "gpu_active_s", format_args!("{:.0}", crate::sys::zf(j.gpu_active_s)));
    kv(b, "e_cpu_wh", format_args!("{:.3}", crate::sys::zf(j.e_cpu_j / 3600.0)));
    kv(b, "e_gpu_wh", format_args!("{:.3}", crate::sys::zf(j.e_gpu_j / 3600.0)));
    kv(b, "e_wh", format_args!("{:.3}", crate::sys::zf((j.e_cpu_j + j.e_gpu_j) / 3600.0)));
}

fn summary_json(b: &mut String, j: &Job, now: i64) {
    common_json(b, j, now);
    kv(b, "end", format_args!("{now}"));
    b.push('}');
}

fn live_json(b: &mut String, j: &Job, now: i64) {
    common_json(b, j, now);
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
            let _ = write!(b, "{x:.2}", x = crate::sys::zf(x));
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
    // civil from days (Howard Hinnant)
    let z = ts.clamp(0, MAX_MONTH_TS) / 86400 + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}")
}

/// Unix time of the first second of month `m` (1-12) of year `y`, UTC.
fn month_start(y: i32, m: i32) -> i64 {
    // days from civil (Howard Hinnant)
    let yy = if m <= 2 { y as i64 - 1 } else { y as i64 };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let mp = (m as i64 + 9).rem_euclid(12);
    let doy = (153 * mp + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146097 + doe - 719468) * 86400
}

/// Append summary objects (comma-separated) of jobs that ended at or after `since`.
pub fn append_summaries(dir: &Path, since: i64, out: &mut String) {
    let mut names: Vec<String> = sys::list_dir(dir).into_iter().filter(|n| n.len() == 13 && n.ends_with(".jsonl")).collect();
    names.sort();
    let since_month = month_name(since);
    let mut first = true;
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
            let Some(e) = line.find("\"end\":") else { continue };
            let rest = &line[e + 6..];
            let k = rest.find(|c: char| !(c.is_ascii_digit() || c == '-')).unwrap_or(rest.len());
            let Ok(end) = rest[..k].parse::<i64>() else { continue };
            if end < since {
                continue;
            }
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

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
        for i in 0..BLOCK_SLOTS {
            block[s::CPU][i] = (i * 10) as i32;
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
}
