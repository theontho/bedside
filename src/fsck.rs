//! `bedside fsck`: parallel chunk integrity verification and rollup repair.
use crate::codec;
use crate::config::Config;
use crate::report::write_out as print;
use crate::store::{self, ChunkReader};
use crate::{elog, sys};
use std::fmt::Write as _;
use std::io;

/// Fully decode one chunk file: its header and how many series it holds,
/// or what is wrong with it.
pub fn check_chunk(data: &[u8], cols: &mut Vec<i64>, u: &mut Vec<u64>) -> Result<(ChunkHeader, usize), String> {
    let mut cr = ChunkReader::open(data).map_err(|_| "bad checksum or header".to_string())?;
    let hdr = ChunkHeader { start: cr.start, interval: cr.interval, slots: cr.slots, kind: cr.kind };
    let slots = cr.slots as usize;
    let mut n = 0;
    loop {
        match cr.next_entry() {
            Ok(Some(e)) => {
                cols.resize(slots * e.ncols, 0);
                if store::decode_entry(&e, cols, slots, u).is_err() {
                    return Err(format!("series {:?} does not decode", e.name));
                }
                n += 1;
            }
            Ok(None) if cr.seen == cr.nseries => return Ok((hdr, n)),
            Ok(None) => return Err(format!("ends after {} of its {} series", cr.seen, cr.nseries)),
            Err(_) => return Err(format!("series {} of {} is cut short", n + 1, cr.nseries)),
        }
    }
}

#[derive(Debug)]
pub struct ChunkHeader {
    pub start: i64,
    pub interval: u32,
    pub slots: u32,
    pub kind: store::Kind,
}

/// Verify one chunk file of `t` at `s`, reusing caller-supplied buffers.
/// Returns `Ok(nseries)` when sound, or `Err((readable, why))` when damaged.
fn check_tier_chunk(
    dir: &std::path::Path,
    t: &store::Tier,
    s: i64,
    path: &mut std::path::PathBuf,
    buf: &mut Vec<u8>,
    cols: &mut Vec<i64>,
    u: &mut Vec<u64>,
) -> Result<usize, (bool, String)> {
    store::chunk_path_into(dir, s, path);
    if let Err(e) = store::read_chunk_path_into(path, buf) {
        return Err((false, format!("cannot be read: {e}")));
    }
    match check_chunk(buf, cols, u) {
        Err(why) => Err((true, why)),
        Ok((h, _)) if h.start != s => Err((true, format!("its header says it starts at {}", h.start))),
        Ok((h, _)) if (h.kind == store::Kind::Raw) != (t.name == "raw") => Err((true, "it belongs to another tier".to_string())),
        Ok((h, _)) if h.slots.checked_mul(h.interval) != Some(t.chunk_secs) || (t.name != "raw" && h.interval != t.interval) => {
            Err((true, format!("its header has {} slots of {}s, not a {} file's", h.slots, h.interval, t.name)))
        }
        Ok((_, n)) => Ok(n),
    }
}

struct ChunkProblem {
    start: i64,
    readable: bool,
    why: String,
}

/// Target ceiling on simultaneous chunk + decode buffers held by parallel
/// `fsck` workers: keeps ~1 MiB chunk stores at full concurrency (16 threads)
/// while preventing multi-MiB wide-store chunks from spiking RSS on low-RAM hosts.
const FSCK_BUF_BUDGET: usize = 16 << 20;

/// Estimate per-worker memory by sampling up to 16 evenly-spaced chunks across
/// the tier (always including first and last) and taking the maximum file size
/// plus per-worker decode scratch (`cols` + `u`), so a tiny partial oldest
/// chunk never underestimates concurrency limits.
fn estimate_worker_bytes(dir: &std::path::Path, t: &store::Tier, starts: &[i64]) -> usize {
    let n = starts.len();
    let samples = n.min(16);
    let mut max_file = 0usize;
    for i in 0..samples {
        let idx = if samples <= 1 { 0 } else { i * (n - 1) / (samples - 1) };
        if let Some(sz) = sys::file_size(dir.join(store::chunk_name(starts[idx]))) {
            max_file = max_file.max(sz as usize);
        }
    }
    let ncols = if t.name == "raw" { 1 } else { store::ROLLUP_COLS };
    let decode_scratch = (t.slots() as usize).saturating_mul(ncols).saturating_mul(16);
    max_file.saturating_add(decode_scratch)
}

fn fsck_workers(dir: &std::path::Path, t: &store::Tier, starts: &[i64], max_threads: usize) -> usize {
    let per_worker = estimate_worker_bytes(dir, t, starts);
    let mem_cap = FSCK_BUF_BUDGET.checked_div(per_worker).map_or(max_threads, |n| n.max(1));
    max_threads.min(starts.len()).min(mem_cap)
}

/// Verify all chunks in `starts` across up to `max_threads` worker threads,
/// returning `(total_series, sorted_problems)` in deterministic timestamp order.
fn check_tier_chunks(dir: &std::path::Path, t: &store::Tier, starts: &[i64], max_threads: usize) -> (usize, Vec<ChunkProblem>) {
    let workers = fsck_workers(dir, t, starts, max_threads);
    if starts.len() < 4 || workers <= 1 {
        let mut path = std::path::PathBuf::with_capacity(dir.as_os_str().len() + 32);
        let (mut buf, mut cols, mut u) = (Vec::new(), Vec::new(), Vec::new());
        let mut series = 0;
        let mut problems = Vec::new();
        for &s in starts {
            match check_tier_chunk(dir, t, s, &mut path, &mut buf, &mut cols, &mut u) {
                Ok(n) => series += n,
                Err((readable, why)) => problems.push(ChunkProblem { start: s, readable, why }),
            }
        }
        return (series, problems);
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<(usize, Vec<ChunkProblem>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut path = std::path::PathBuf::with_capacity(dir.as_os_str().len() + 32);
                    let (mut buf, mut cols, mut u) = (Vec::new(), Vec::new(), Vec::new());
                    let mut series = 0;
                    let mut problems = Vec::new();
                    loop {
                        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&s) = starts.get(idx) else { break };
                        match check_tier_chunk(dir, t, s, &mut path, &mut buf, &mut cols, &mut u) {
                            Ok(n) => series += n,
                            Err((readable, why)) => problems.push(ChunkProblem { start: s, readable, why }),
                        }
                    }
                    (series, problems)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("fsck worker panicked")).collect()
    });
    let mut series = 0;
    let mut problems = Vec::new();
    for (s, p) in results {
        series += s;
        problems.extend(p);
    }
    problems.sort_unstable_by_key(|p| p.start);
    (series, problems)
}

/// Rebuild multiple independent moved-aside rollup chunks of one tier in
/// parallel, returning outcomes in the exact ascending order of `aside`.
fn rebuild_aside_rollups(cfg: &Config, t: &store::Tier, aside: &[i64], max_threads: usize) -> Vec<io::Result<bool>> {
    let workers = max_threads.min(aside.len());
    if aside.len() < 2 || workers <= 1 {
        let mut sc = codec::Scratch::new();
        return aside.iter().map(|&s| store::rebuild_rollup(&mut sc, &cfg.data_dir, &cfg.tiers, t, s)).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut outcomes: Vec<Option<io::Result<bool>>> = (0..aside.len()).map(|_| None).collect();
    let results: Vec<Vec<(usize, io::Result<bool>)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut sc = codec::Scratch::new();
                    let mut local = Vec::new();
                    loop {
                        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&s) = aside.get(idx) else { break };
                        local.push((idx, store::rebuild_rollup(&mut sc, &cfg.data_dir, &cfg.tiers, t, s)));
                    }
                    local
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("fsck repair worker panicked")).collect()
    });
    for local in results {
        for (idx, res) in local {
            outcomes[idx] = Some(res);
        }
    }
    outcomes.into_iter().map(|r| r.expect("every aside chunk processed")).collect()
}

/// `fsck`: decode every chunk file of every tier, checking its checksum,
/// that its header matches the tier and the file's name, and that every
/// series decodes. A raw chunk has its own interval (the one it was sampled
/// at). Prints one line a tier, one a damaged file and one a file moved
/// aside; returns how many are damaged.
///
/// With `repair` (no daemon may run on the data) a damaged file is moved
/// aside (`.vch.bad`), and rollups moved aside, now or earlier, are rebuilt
/// from the finer tiers as far as those go back. Returns those still
/// damaged.
pub fn fsck(cfg: &Config, repair: bool) -> io::Result<usize> {
    let n_threads = std::thread::available_parallelism().map(usize::from).unwrap_or(1).min(16);
    let (bad, o) = fsck_with_threads(cfg, repair, n_threads)?;
    print(&o)?;
    Ok(bad)
}

pub(crate) fn fsck_with_threads(cfg: &Config, repair: bool, max_threads: usize) -> io::Result<(usize, String)> {
    let _lock = match repair.then(|| crate::daemon::lock_data_dir(cfg)).transpose() {
        Ok(l) => l,
        Err(e) => {
            if e.kind() == io::ErrorKind::AddrInUse {
                elog!("a daemon uses {}: stop it before fsck --repair", cfg.data_dir.display());
            }
            return Err(e);
        }
    };
    let mut fixed = 0;
    let mut o = String::new();
    let (mut bad, mut total) = (0, 0);
    // raw first: rollups are rebuilt from sound files only
    for t in cfg.tiers.all() {
        let dir = store::tier_dir(&cfg.data_dir, t.name);
        let starts = store::list_chunks(&dir);
        let (series, found_problems) = check_tier_chunks(&dir, &t, &starts, max_threads);
        let mut tier_bad = 0;
        let mut problems = String::new();
        for p in found_problems {
            let file = dir.join(store::chunk_name(p.start));
            let _ = writeln!(problems, "  {}: {}", file.display(), p.why);
            if repair && p.readable {
                std::fs::rename(&file, dir.join(format!("{}.vch.bad", p.start)))?;
                fixed += 1;
            } else {
                tier_bad += 1;
            }
        }
        let mut aside: Vec<i64> = sys::list_dir(&dir).iter().filter_map(|n| store::parse_chunk_name(n.strip_suffix(".bad")?)).collect();
        aside.sort_unstable();
        if repair && t.name != "raw" {
            if !aside.is_empty() {
                // Return worker-thread arena pages before rebuilding rollups.
                sys::release_heap();
            }
            // Cap parallel rollup rebuilds at 4 workers to bound combined RSS.
            let rebuilt = rebuild_aside_rollups(cfg, &t, &aside, max_threads.min(4));
            for (s, res) in aside.into_iter().zip(rebuilt) {
                let what = if res? {
                    fixed += 1;
                    "moved aside; rebuilt from the finer tiers as far as they go back"
                } else {
                    "moved aside; no finer data to rebuild it from"
                };
                let _ = writeln!(problems, "  {}.bad: {what}", dir.join(store::chunk_name(s)).display());
            }
        } else {
            for s in aside {
                let what = match t.name {
                    "raw" => "moved aside",
                    _ => "moved aside (--repair rebuilds it)",
                };
                let _ = writeln!(problems, "  {}.bad: {what}", dir.join(store::chunk_name(s)).display());
            }
        }
        total += starts.len();
        bad += tier_bad;
        let state = if tier_bad == 0 { "sound".to_string() } else { format!("{tier_bad} damaged") };
        let files = if starts.len() == 1 { "file " } else { "files" };
        let _ = writeln!(o, "{:<4} {:>6} {files}  {:>8} series  {state}", t.name, starts.len(), series);
        o.push_str(&problems);
    }
    if fixed > 0 {
        store::bump_generation(&cfg.data_dir)?;
    }
    match bad {
        0 if fixed > 0 => {
            let _ = writeln!(o, "the chunk files left are sound");
        }
        0 => {
            let _ = writeln!(o, "all {total} chunk files are sound");
        }
        _ => {
            let _ = writeln!(o, "{bad} of {total} chunk files are damaged");
        }
    }
    Ok((bad, o))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fsck_worker_cap_samples_beyond_first_tiny_chunk() {
        let td = store::TmpDir::new("fsck-cap");
        let tiers = store::Tiers::default();
        let dir = store::tier_dir(&td.0, "raw");
        sys::mkdirp(&dir).unwrap();
        let day: i64 = 1_796_515_200;
        let mut starts = Vec::new();
        // First chunk is tiny (100 B, e.g. partial startup hour), while later
        // chunks are large (6 MiB): sampling must see the large chunks and cap
        // concurrency to <= 2 workers instead of spawning all 16 threads.
        let big = vec![0u8; 6 << 20];
        for h in 0..8i64 {
            let s = day + h * 3600;
            starts.push(s);
            let data: &[u8] = if h == 0 { &[0u8; 100] } else { &big };
            std::fs::write(dir.join(store::chunk_name(s)), data).unwrap();
        }
        let workers = fsck_workers(&dir, &tiers.raw, &starts, 16);
        assert!(workers <= 2, "expected <= 2 workers for 6 MiB chunks under 16 MiB budget, got {workers}");
    }
}
