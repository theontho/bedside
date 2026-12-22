//! Recorded periodic top-process snapshot store (`top_procs/YYYY-MM-DD.tsv`, F-1).
//!
//! Stores compact daily UTC TSV files when the `storage` feature is enabled
//! (and drops oldest days according to `[top_procs] retention` and `budget`),
//! or keeps a 360-snapshot in-memory ring when built without `storage`.

use crate::elog;
use crate::proto::top_procs::{MAX_ROWS_PER_SNAPSHOT, MAX_SNAPSHOTS, TopProc, TopSnapshot};
use crate::tz::Zone;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};

/// Subdirectory under `<data_dir>` holding daily TSV snapshots.
pub const DIR: &str = "top_procs";
/// Maximum snapshots retained in memory when disk storage is unavailable.
const MEM_RING_CAP: usize = 360;
/// Cap range scans to 366 UTC day files.
const MAX_QUERY_DAYS: i64 = 366;

fn day_index(t: i64) -> i64 {
    t.div_euclid(86400)
}

fn day_filename(day: i64) -> String {
    let tm = Zone::Utc.civil(day.saturating_mul(86400));
    format!("{:04}-{:02}-{:02}.tsv", tm.year, tm.mon, tm.mday)
}

fn parse_day_filename(name: &str) -> Option<i64> {
    let stem = name.strip_suffix(".tsv")?;
    if stem.len() != 10 {
        return None;
    }
    let t = Zone::Utc.parse_local(stem)?;
    Some(day_index(t))
}

fn opt_scale10_encode(v: Option<f32>, buf: &mut String) {
    match v {
        Some(x) if x.is_finite() && x >= 0.0 => {
            let scaled = (f64::from(x) * 10.0).round().clamp(0.0, 1_000_000.0) as u64;
            let _ = write!(buf, "{scaled}");
        }
        _ => buf.push('-'),
    }
}

fn opt_mib_encode(bytes: Option<u64>, buf: &mut String) {
    match bytes {
        Some(b) => {
            let mib = b.saturating_add(524_288) >> 20;
            let _ = write!(buf, "{mib}");
        }
        None => buf.push('-'),
    }
}

fn opt_kib_encode(bps: Option<u64>, buf: &mut String) {
    match bps {
        Some(b) => {
            let kib = b.saturating_add(512) >> 10;
            let _ = write!(buf, "{kib}");
        }
        None => buf.push('-'),
    }
}

fn encode_snapshot_lines(snap: &TopSnapshot, out: &mut String) {
    for p in snap.procs.iter().take(MAX_ROWS_PER_SNAPSHOT) {
        let user = if p.user.is_empty() { "-" } else { &p.user };
        let name = if p.name.is_empty() { "-" } else { &p.name };
        let _ = write!(out, "{}\t{}\t{}\t{}\t", snap.t, p.pid, user, name);
        opt_scale10_encode(p.cpu, out);
        out.push('\t');
        opt_mib_encode(p.mem, out);
        out.push('\t');
        opt_kib_encode(p.rd, out);
        out.push('\t');
        opt_kib_encode(p.wr, out);
        out.push('\t');
        opt_scale10_encode(p.gpu, out);
        out.push('\t');
        opt_mib_encode(p.gpu_mem, out);
        out.push('\n');
    }
}

fn parse_opt_u64(tok: &str) -> Option<u64> {
    if tok == "-" { None } else { tok.parse::<u64>().ok() }
}

fn parse_tsv_line(line: &str) -> Option<(i64, TopProc)> {
    let mut cols = line.split('\t');
    let (Some(ts), Some(pids), Some(user), Some(name), Some(cpu), Some(mem), Some(rd), Some(wr), Some(gpu), Some(gpu_mem)) =
        (cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next(), cols.next())
    else {
        return None;
    };
    let t = ts.parse::<i64>().ok().filter(|&v| crate::sys::sane_time(v))?;
    let pid = pids.parse::<i32>().ok()?;
    let u = if user == "-" { "" } else { user };
    let n = if name == "-" { "" } else { name };
    let mut p = TopProc::new(pid, u, n);
    if let Some(c) = parse_opt_u64(cpu) {
        p = p.with_cpu(c as f32 / 10.0);
    }
    if let Some(m) = parse_opt_u64(mem) {
        p = p.with_mem(m.saturating_mul(1 << 20));
    }
    if let Some(r) = parse_opt_u64(rd) {
        p = p.with_rd(r.saturating_mul(1 << 10));
    }
    if let Some(w) = parse_opt_u64(wr) {
        p = p.with_wr(w.saturating_mul(1 << 10));
    }
    if let Some(g) = parse_opt_u64(gpu) {
        p = p.with_gpu(g as f32 / 10.0);
    }
    if let Some(gm) = parse_opt_u64(gpu_mem) {
        p = p.with_gpu_mem(gm.saturating_mul(1 << 20));
    }
    Some((t, p))
}

fn downsample(mut snaps: Vec<TopSnapshot>) -> Vec<TopSnapshot> {
    if snaps.len() <= MAX_SNAPSHOTS {
        return snaps;
    }
    let step = snaps.len().div_ceil(MAX_SNAPSHOTS).max(2);
    let mut out = Vec::with_capacity(MAX_SNAPSHOTS);
    for (i, snap) in snaps.drain(..).enumerate() {
        if i % step == 0 && out.len() < MAX_SNAPSHOTS {
            out.push(snap);
        }
    }
    out
}

/// Query snapshots in `[start, end)` from daily UTC TSV files in `dir`.
pub fn query_dir(dir: &Path, start: i64, end: i64) -> io::Result<Vec<TopSnapshot>> {
    if end <= start {
        return Ok(Vec::new());
    }
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let first_day = day_index(start);
    let last_day = day_index(end.saturating_sub(1));
    let span_days = last_day.saturating_sub(first_day).saturating_add(1).min(MAX_QUERY_DAYS);
    let start_day = last_day.saturating_sub(span_days).saturating_add(1);

    let mut snaps: Vec<TopSnapshot> = Vec::new();
    let mut stride: usize = 1;
    let mut snap_index: usize = 0;
    let mut cur_snap: Option<TopSnapshot> = None;
    let mut last_snap: Option<TopSnapshot> = None;

    let flush_snap = |snap: TopSnapshot, snaps: &mut Vec<TopSnapshot>, last_snap: &mut Option<TopSnapshot>, stride: &mut usize, snap_index: &mut usize| {
        *last_snap = Some(snap.clone());
        if (*snap_index).is_multiple_of(*stride) {
            if snaps.len() >= MAX_SNAPSHOTS {
                let mut kept = 0usize;
                for i in 0..snaps.len() {
                    if i.is_multiple_of(2) {
                        snaps.swap(kept, i);
                        kept += 1;
                    }
                }
                snaps.truncate(kept);
                *stride = stride.saturating_mul(2);
            }
            if (*snap_index).is_multiple_of(*stride) {
                snaps.push(snap);
            }
        }
        *snap_index += 1;
    };

    for d in start_day..=last_day {
        let p = dir.join(day_filename(d));
        let f = match File::open(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let mut reader = BufReader::new(f);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            let Some((t, proc)) = parse_tsv_line(trimmed) else { continue };
            if t < start || t >= end {
                continue;
            }
            if let Some(cur) = cur_snap.as_mut()
                && cur.t == t
            {
                if cur.procs.len() < MAX_ROWS_PER_SNAPSHOT {
                    cur.procs.push(proc);
                }
            } else {
                if let Some(prev) = cur_snap.take() {
                    flush_snap(prev, &mut snaps, &mut last_snap, &mut stride, &mut snap_index);
                }
                cur_snap = Some(TopSnapshot::new(t, vec![proc]));
            }
        }
    }
    if let Some(prev) = cur_snap.take() {
        flush_snap(prev, &mut snaps, &mut last_snap, &mut stride, &mut snap_index);
    }
    if let Some(ls) = last_snap
        && snaps.last().is_none_or(|s| s.t < ls.t)
    {
        if snaps.len() < MAX_SNAPSHOTS {
            snaps.push(ls);
        } else if let Some(slot) = snaps.last_mut() {
            *slot = ls;
        }
    }
    Ok(snaps)
}

/// Daemon-side store for recorded top-process snapshots.
pub struct Store {
    dir: Option<PathBuf>,
    retention: i64,
    budget: Option<u64>,
    mem_ring: VecDeque<TopSnapshot>,
    err_logged: bool,
    line_buf: String,
}

impl Store {
    /// Open a store backed by `dir` (daily TSV files) or an in-memory ring when `dir` is `None`.
    pub fn open(dir: Option<PathBuf>, retention: i64, budget: Option<u64>) -> Self {
        Self { dir, retention, budget, mem_ring: VecDeque::new(), err_logged: false, line_buf: String::with_capacity(512) }
    }

    /// Record one snapshot. Errors on disk write are logged once without failing the daemon tick.
    pub fn append(&mut self, snap: &TopSnapshot) {
        if snap.procs.is_empty() {
            return;
        }
        let Some(dir) = &self.dir else {
            if self.mem_ring.len() >= MEM_RING_CAP {
                self.mem_ring.pop_front();
            }
            self.mem_ring.push_back(snap.clone());
            return;
        };
        self.line_buf.clear();
        encode_snapshot_lines(snap, &mut self.line_buf);
        if self.line_buf.is_empty() {
            return;
        }
        let res = (|| -> io::Result<()> {
            fs::create_dir_all(dir)?;
            let path = dir.join(day_filename(day_index(snap.t)));
            let mut f = OpenOptions::new().create(true).append(true).open(path)?;
            f.write_all(self.line_buf.as_bytes())?;
            Ok(())
        })();
        if let Err(e) = res
            && !self.err_logged
        {
            self.err_logged = true;
            elog!("top_procs store write failed: {e}");
        }
    }

    /// Query recorded snapshots in `[start, end)`.
    pub fn query(&self, start: i64, end: i64) -> Vec<TopSnapshot> {
        if end <= start {
            return Vec::new();
        }
        let Some(dir) = &self.dir else {
            let matching: Vec<TopSnapshot> = self.mem_ring.iter().filter(|s| s.t >= start && s.t < end).cloned().collect();
            return downsample(matching);
        };
        match query_dir(dir, start, end) {
            Ok(v) => v,
            Err(e) => {
                elog!("top_procs store read failed: {e}");
                Vec::new()
            }
        }
    }

    /// Prune expired or over-budget day files while always keeping today's file.
    pub fn prune(&mut self, now: i64) {
        let Some(dir) = &self.dir else { return };
        let Ok(rd) = fs::read_dir(dir) else { return };
        let today = day_index(now);
        let min_keep_day = if self.retention > 0 { day_index(now.saturating_sub(self.retention)) } else { today };

        let mut files: Vec<(i64, PathBuf, u64)> = Vec::new();
        for ent in rd.flatten() {
            let path = ent.path();
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else { continue };
            let Some(day) = parse_day_filename(fname) else { continue };
            if day < min_keep_day && day < today {
                let _ = fs::remove_file(&path);
                continue;
            }
            let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
            files.push((day, path, sz));
        }

        if let Some(limit) = self.budget {
            files.sort_by_key(|(day, _, _)| *day);
            let mut total: u64 = files.iter().map(|(_, _, sz)| *sz).sum();
            for (day, path, sz) in files {
                if total <= limit || day >= today {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    total = total.saturating_sub(sz);
                }
            }
        }
    }
}

/// Merge `incoming` snapshots into daily UTC TSV files under `dir`, skipping
/// timestamps already present in each day file so repeated collector pulls are
/// idempotent.
pub fn merge_snapshots(dir: &Path, incoming: &[TopSnapshot]) -> io::Result<()> {
    if incoming.is_empty() {
        return Ok(());
    }
    let mut by_day: std::collections::BTreeMap<i64, Vec<&TopSnapshot>> = std::collections::BTreeMap::new();
    for snap in incoming {
        if !snap.procs.is_empty() {
            by_day.entry(day_index(snap.t)).or_default().push(snap);
        }
    }
    if by_day.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let mut buf = String::with_capacity(1024);
    for (day, mut list) in by_day {
        list.sort_by_key(|s| s.t);
        let path = dir.join(day_filename(day));
        let mut seen = std::collections::HashSet::new();
        if let Ok(f) = File::open(&path) {
            let mut r = BufReader::new(f);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                if let Some(ts) = line.split('\t').next().and_then(|s| s.parse::<i64>().ok()) {
                    seen.insert(ts);
                }
                line.clear();
            }
        }
        buf.clear();
        for snap in list {
            if seen.insert(snap.t) {
                encode_snapshot_lines(snap, &mut buf);
            }
        }
        if !buf.is_empty() {
            let mut f = OpenOptions::new().create(true).append(true).open(path)?;
            f.write_all(buf.as_bytes())?;
        }
    }
    Ok(())
}

/// Prune daily TSV files in `dir` older than `retention` seconds before `now`
/// (always keeping today's file). Returns `(removed_files, removed_bytes)`.
pub fn prune_dir(dir: &Path, retention: i64, now: i64) -> (usize, u64) {
    let Ok(rd) = fs::read_dir(dir) else { return (0, 0) };
    let today = day_index(now);
    let min_keep_day = if retention > 0 { day_index(now.saturating_sub(retention)) } else { today };
    let mut files = 0usize;
    let mut bytes = 0u64;
    for ent in rd.flatten() {
        let path = ent.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else { continue };
        let Some(day) = parse_day_filename(fname) else { continue };
        if day < min_keep_day && day < today {
            let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
            if fs::remove_file(&path).is_ok() {
                files += 1;
                bytes = bytes.saturating_add(sz);
            }
        }
    }
    (files, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(name: &str) -> Self {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("bedside-top-procs-{name}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn disk_store_round_trips_across_midnight_and_prunes() {
        let dir = TmpDir::new("disk");
        let mut st = Store::open(Some(dir.0.clone()), 2 * 86400, Some(200));

        // Day 0, Day 1, and Day 3 (just before and after midnight).
        let day0_t = 1_799_884_700; // 2027-01-13 23:58:20 UTC? exact day index doesn't matter
        let d0 = day_index(day0_t);
        let t_old = d0 * 86400 + 60;
        let t_mid1 = (d0 + 2) * 86400 + 86340;
        let t_mid2 = (d0 + 3) * 86400 + 60;

        let p = TopProc::new(100, "postgres", "postgres")
            .with_cpu(42.5)
            .with_mem(256 << 20)
            .with_rd(10 << 10)
            .with_wr(20 << 10)
            .with_gpu(5.0)
            .with_gpu_mem(64 << 20);
        st.append(&TopSnapshot::new(t_old, vec![p.clone()]));
        st.append(&TopSnapshot::new(t_mid1, vec![p.clone()]));
        st.append(&TopSnapshot::new(t_mid2, vec![p.clone()]));

        // Query across midnight (d0+2 to d0+3).
        let got = st.query(t_mid1 - 10, t_mid2 + 10);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].t, t_mid1);
        assert_eq!(got[1].t, t_mid2);
        assert_eq!(got[0].procs[0].cpu, Some(42.5));
        assert_eq!(got[0].procs[0].mem, Some(256 << 20));
        assert_eq!(got[0].procs[0].rd, Some(10 << 10));
        assert_eq!(got[0].procs[0].wr, Some(20 << 10));
        assert_eq!(got[0].procs[0].gpu, Some(5.0));
        assert_eq!(got[0].procs[0].gpu_mem, Some(64 << 20));

        // Prune at t_mid2 + 100 with 2d retention and tiny 200B budget: removes d0 and d0+2, keeps today (d0+3).
        st.prune(t_mid2 + 100);
        assert!(!dir.0.join(day_filename(d0)).exists());
        assert!(dir.0.join(day_filename(d0 + 3)).exists());
    }

    #[test]
    fn memory_ring_caps_and_downsamples() {
        let mut st = Store::open(None, 3600, None);
        let p = TopProc::new(1, "root", "init").with_cpu(1.0);
        for i in 0..400 {
            st.append(&TopSnapshot::new(1_800_000_000 + i * 60, vec![p.clone()]));
        }
        let all = st.query(0, i64::MAX);
        assert_eq!(all.len(), MEM_RING_CAP);
        assert_eq!(all.first().unwrap().t, 1_800_000_000 + 40 * 60);

        let many: Vec<TopSnapshot> = (0..5000).map(|i| TopSnapshot::new(1_800_000_000 + i, vec![p.clone()])).collect();
        let capped = downsample(many);
        assert!(capped.len() <= MAX_SNAPSHOTS);

        // Streaming query_dir keeps working set <= MAX_SNAPSHOTS and retains first + last snapshot.
        let dir = TmpDir::new("streamcap");
        let mut dstore = Store::open(Some(dir.0.clone()), 7 * 86400, None);
        let t0 = 1_800_000_000;
        let total = MAX_SNAPSHOTS as i64 + 500;
        for i in 0..total {
            dstore.append(&TopSnapshot::new(t0 + i * 10, vec![p.clone()]));
        }
        let queried = dstore.query(t0, t0 + total * 10);
        assert!(queried.len() <= MAX_SNAPSHOTS, "len={}", queried.len());
        assert_eq!(queried.first().unwrap().t, t0);
        assert_eq!(queried.last().unwrap().t, t0 + (total - 1) * 10);
    }

    #[test]
    fn merge_snapshots_is_idempotent_and_prunes() {
        let dir = TmpDir::new("merge");
        let t0 = 1_800_000_000;
        let s1 = TopSnapshot::new(t0, vec![TopProc::new(10, "alice", "cargo").with_cpu(55.0)]);
        let s2 = TopSnapshot::new(t0 + 60, vec![TopProc::new(11, "alice", "rustc").with_cpu(95.0)]);
        let s3 = TopSnapshot::new(t0 + 3 * 86400, vec![TopProc::new(12, "alice", "python").with_cpu(40.0)]);
        merge_snapshots(&dir.0, &[s2.clone(), s1.clone()]).unwrap();
        // Repeat s1/s2 and add s3: must not duplicate s1 or s2
        merge_snapshots(&dir.0, &[s1.clone(), s2.clone(), s3.clone()]).unwrap();
        let got = query_dir(&dir.0, t0 - 1, t0 + 4 * 86400).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].t, t0);
        assert_eq!(got[1].t, t0 + 60);
        assert_eq!(got[2].t, t0 + 3 * 86400);

        // prune_dir removes the older day file while keeping the newer day
        let (removed, bytes) = prune_dir(&dir.0, 86400, t0 + 3 * 86400 + 100);
        assert_eq!(removed, 1);
        assert!(bytes > 0);
        let after = query_dir(&dir.0, t0 - 1, t0 + 4 * 86400).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].t, t0 + 3 * 86400);
    }
}
