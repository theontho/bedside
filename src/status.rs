//! `bedside status`, `bedside fsck` and development commands
//! (chunk-stats, bench-sample, bench-jobs, fuzz-chunks).
use crate::Args;
use crate::codec::{self, MISSING};
use crate::collect::Collector;
use crate::config::Config;
use crate::proto::{self, Conn, resp};
use crate::series::{Registry, Sample};
use crate::store::{self, ChunkReader, QueryResult, Tier};
use crate::sys;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Path;

#[derive(Default)]
struct TierUse {
    files: usize,
    bytes: u64,
    oldest: i64,
    full_bytes: u64,
    full_files: usize,
}

fn tier_use(root: &Path, tier: &Tier, now: i64) -> TierUse {
    let dir = store::tier_dir(root, tier.name);
    let starts = store::list_chunks(&dir);
    let mut u = TierUse { files: starts.len(), oldest: starts.first().copied().unwrap_or(0), ..Default::default() };
    for (i, &s) in starts.iter().enumerate() {
        let size = sys::file_size(dir.join(store::chunk_name(s))).unwrap_or(0);
        u.bytes += size;
        // only complete, fully covered chunks count toward the per-day rate
        if s + tier.chunk_secs as i64 <= now && i > 0 {
            u.full_bytes += size;
            u.full_files += 1;
        }
    }
    u
}

fn print(s: &str) -> io::Result<()> {
    let mut o = io::stdout().lock();
    match o.write_all(s.as_bytes()).and_then(|_| o.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

pub fn status(cfg: &Config) -> io::Result<()> {
    let mut o = String::new();
    let now = sys::now();
    match Conn::open(&cfg.socket) {
        Ok(mut cn) => {
            let mut b = Vec::new();
            proto::simple(&mut b, proto::req::INFO);
            let info = cn.request(&b, resp::INFO, 3000).unwrap_or_default();
            let _ = writeln!(o, "daemon     running ({})", cfg.socket);
            for line in String::from_utf8_lossy(&info).split('\n').filter(|l| !l.is_empty()) {
                let _ = writeln!(o, "  {line}");
            }
        }
        Err(_) => {
            let _ = writeln!(o, "daemon     not running (no answer on {})", cfg.socket);
        }
    }
    let _ = writeln!(o, "data       {}", cfg.data_dir.display());
    if let Some(w) = sys::file_size(cfg.data_dir.join("wal")) {
        let _ = writeln!(o, "wal        {}", sys::human_bytes(w as f64));
    }
    let _ = writeln!(o, "{:<6} {:>6} {:>11} {:>12} {:>17}  retention", "tier", "files", "size", "per day", "oldest");
    let mut projected = 0.0;
    for t in cfg.tiers.all() {
        let u = tier_use(&cfg.data_dir, &t, now);
        let per_day = if u.full_files > 0 { u.full_bytes as f64 / u.full_files as f64 * 86400.0 / t.chunk_secs as f64 } else { 0.0 };
        projected += per_day * t.retention.div_euclid(86400) as f64;
        let _ = writeln!(
            o,
            "{:<6} {:>6} {:>11} {:>12} {:>17}  {}d",
            t.name,
            u.files,
            sys::human_bytes(u.bytes as f64),
            if u.full_files > 0 { sys::human_bytes(per_day) } else { "-".into() },
            if u.files > 0 { sys::fmt_local(u.oldest) } else { "-".into() },
            t.retention.div_euclid(86400)
        );
    }
    let _ = writeln!(o, "full-retention projection: {} (from complete chunks so far)", sys::human_bytes(projected));
    let jdir = cfg.data_dir.join("jobs");
    let names = sys::list_dir(&jdir);
    if !names.is_empty() {
        let bytes: u64 = names.iter().filter_map(|n| sys::file_size(jdir.join(n))).sum();
        let _ = writeln!(o, "jobs       {} files, {}", names.len(), sys::human_bytes(bytes as f64));
    }
    print(&o)
}

/// Fully decode one chunk file. The header is returned whenever it parsed,
/// with `ok` false if any entry is corrupt.
pub fn check_chunk(data: &[u8], cols: &mut Vec<i64>, u: &mut Vec<u64>, nseries: &mut usize) -> Option<(ChunkHeader, bool)> {
    let mut cr = ChunkReader::open(data).ok()?;
    let hdr = ChunkHeader { start: cr.start, interval: cr.interval, slots: cr.slots };
    let slots = cr.slots as usize;
    loop {
        match cr.next_entry() {
            Ok(Some(e)) => {
                cols.resize(slots * e.ncols, 0);
                if store::decode_entry(&e, cols, slots, u).is_err() {
                    return Some((hdr, false));
                }
                *nseries += 1;
            }
            Ok(None) => return Some((hdr, cr.seen == cr.nseries)),
            Err(_) => return Some((hdr, false)),
        }
    }
}

pub struct ChunkHeader {
    pub start: i64,
    pub interval: u32,
    pub slots: u32,
}

/// Verify every chunk file: CRC, header and every column decodes. Returns the bad count.
pub fn fsck(cfg: &Config) -> io::Result<usize> {
    let mut o = String::new();
    let (mut bad, mut total) = (0, 0);
    let (mut cols, mut u) = (Vec::new(), Vec::new());
    for t in cfg.tiers.all() {
        let dir = store::tier_dir(&cfg.data_dir, t.name);
        let starts = store::list_chunks(&dir);
        let mut nseries = 0;
        for &s in &starts {
            total += 1;
            let Ok(data) = store::read_chunk(&dir, s) else {
                let _ = writeln!(o, "{}/{s}.vch: unreadable", dir.display());
                bad += 1;
                continue;
            };
            let res = check_chunk(&data, &mut cols, &mut u, &mut nseries);
            if let Some((h, _)) = &res
                && (h.start != s || h.interval != t.interval || h.slots != t.slots())
            {
                let _ = writeln!(o, "{}/{s}.vch: header does not match tier (interval {}, slots {})", dir.display(), h.interval, h.slots);
            }
            if !matches!(res, Some((_, true))) {
                let _ = writeln!(o, "{}/{s}.vch: CORRUPT", dir.display());
                bad += 1;
            }
        }
        let _ = writeln!(o, "{:<4} {} chunks, {nseries} series columns checked", t.name, starts.len());
    }
    let _ = writeln!(o, "{} of {total} chunk files OK", total - bad);
    print(&o)?;
    Ok(bad)
}

/// Development: per-series encoded size of one chunk file.
pub fn chunk_stats(path: &str) -> io::Result<()> {
    let data = sys::read_file(path, 256 << 20)?;
    let mut cr = ChunkReader::open(&data)?;
    let slots = cr.slots as usize;
    let mut col = vec![0i64; slots * 4];
    let mut u = Vec::new();
    let mut total = 0;
    let mut o = String::new();
    while let Some(e) = cr.next_entry()? {
        store::decode_entry(&e, &mut col, slots, &mut u)?;
        let first = &col[..slots];
        let present = first.iter().filter(|&&v| v != MISSING).count();
        let mut runs = 0;
        let mut prev = MISSING;
        for &v in first {
            if v != prev {
                runs += 1;
            }
            prev = v;
        }
        // mode byte of the first column (see FORMAT.md)
        let mode = e.body.first().copied().unwrap_or(0);
        let _ = writeln!(
            o,
            "{:<20} {:>6} B  {:>5} present  {:>5} changes  {:.2} bits/value  mode {mode}",
            e.name,
            e.body.len(),
            present,
            runs,
            crate::sys::zf((e.body.len() * 8) as f64 / present.max(1) as f64));
        total += e.body.len();
    }
    let _ = writeln!(o, "total {total} B of {} (header+names {})", data.len(), data.len() - total);
    print(&o)
}

// timeval field types differ between Linux and macOS
#[allow(clippy::unnecessary_cast)]
#[cfg(windows)]
fn rusage_us() -> i64 {
    (crate::win::process_cpu_ns() / 1000) as i64
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn rusage_us() -> i64 {
    // SAFETY: zeroed rusage is valid; getrusage writes it.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as i64 * 1_000_000 + t.tv_usec as i64;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

fn arg_num(args: &Args, name: &str, default: u64) -> u64 {
    args.opt(name).and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Development: per-sample collection cost (`bench-sample [-n N] [--sleep-ms MS]`).
pub fn bench_sample(args: &Args) -> io::Result<()> {
    let n = arg_num(args, "-n", 20).max(1);
    let pause = arg_num(args, "--sleep-ms", 100);
    let mut reg = Registry::new();
    let mut col = Collector::new(&mut reg)?;
    let mut s = Sample::new();
    s.reset(reg.count(), sys::now());
    col.sample(&mut reg, &mut s);
    col.set_profile(true);
    let t0 = sys::mono_ns();
    let r0 = rusage_us();
    for _ in 0..n {
        std::thread::sleep(std::time::Duration::from_millis(pause));
        s.reset(reg.count(), sys::now());
        col.sample(&mut reg, &mut s);
    }
    let el = (sys::mono_ns() - t0).saturating_sub(n * pause * 1_000_000);
    let cpu = rusage_us() - r0;
    let mut o = format!("{} series, {n} samples, avg {} us/sample wall, {} us/sample CPU\n", reg.count(), el / n / 1000, cpu / n as i64);
    for (name, ns) in col.profile() {
        let _ = writeln!(o, "  {name:<9} {} us", ns / n / 1000);
    }
    for (i, sr) in reg.list.iter().enumerate() {
        let v = s.get(i as u32);
        if v == MISSING {
            let _ = write!(o, "{}=-  ", sr.name);
        } else {
            let _ = write!(o, "{}={v}/{}  ", sr.name, sr.scale);
        }
    }
    o.push('\n');
    print(&o)
}

/// Development: CPU per job-tracker tick (uses --data for job files).
pub fn bench_jobs(cfg: &Config, args: &Args) -> io::Result<()> {
    let n = arg_num(args, "-n", 20).max(1);
    let mut reg = Registry::new();
    let mut col = Collector::new(&mut reg)?;
    let mut s = Sample::new();
    let mut tr = crate::jobs::Tracker::new(cfg)?;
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
    print(&o)
}

// ---------------------------------------------------------------- fuzzing

/// Mutate `data` in place (1-8 edits), then fix the trailing CRC so the
/// decoder gets past the checksum.
pub fn mutate(rng: &mut codec::Rng, data: &mut Vec<u8>) {
    let edits = 1 + rng.below(8);
    for _ in 0..edits {
        if data.len() < 8 {
            break;
        }
        // keep the magic, aim at header fields and bodies
        let at = 4 + rng.below(data.len() as u64 - 8) as usize;
        match rng.below(6) {
            0 => data[at] ^= 1 << rng.below(8),
            1 => data[at] = rng.next() as u8,
            2 => data[at] = [0, 0xff, 0x7f, 0x80, 1][rng.below(5) as usize],
            3 => {
                data.remove(at);
            }
            4 => data.insert(at, rng.next() as u8),
            _ => {
                // overwrite a run with a repeated byte (long varints, big counts)
                let len = (1 + rng.below(12) as usize).min(data.len() - 4 - at);
                let b = rng.next() as u8 | 0x80;
                data[at..at + len].fill(b);
            }
        }
    }
    let n = data.len() - 4;
    let crc = codec::crc32(&data[..n]);
    data[n..].copy_from_slice(&crc.to_le_bytes());
}

/// `fuzz-chunks --from DATA --out DIR [-n N] [--seed S]`: write N mutated
/// copies of DATA's chunks (valid CRCs) into DIR/{raw,1m,15m}/ for any
/// implementation's fsck/summary, and decode + query them in process.
pub fn fuzz_chunks(args: &Args) -> io::Result<()> {
    let from = Path::new(args.opt("--from").unwrap_or("."));
    let out = args.opt("--out").map(Path::new);
    let n = arg_num(args, "-n", 1000);
    let mut rng = codec::Rng(arg_num(args, "--seed", 1).max(1));
    let tiers = store::Tiers::default();
    let mut corpus: Vec<(Tier, Vec<u8>)> = Vec::new();
    for t in tiers.all() {
        let dir = store::tier_dir(from, t.name);
        for s in store::list_chunks(&dir).into_iter().rev().take(4) {
            if let Ok(d) = store::read_chunk(&dir, s) {
                corpus.push((t, d));
            }
        }
    }
    if corpus.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no chunks under --from"));
    }
    let (mut ok, mut corrupt) = (0, 0);
    let (mut cols, mut u, mut ns) = (Vec::new(), Vec::new(), 0);
    let base = 1_000_000_000i64;
    for i in 0..n {
        let (tier, src) = &corpus[rng.below(corpus.len() as u64) as usize];
        let mut d = src.clone();
        mutate(&mut rng, &mut d);
        match check_chunk(&d, &mut cols, &mut u, &mut ns) {
            Some((_, true)) => ok += 1,
            _ => corrupt += 1,
        }
        if let Some(out) = out {
            let dir = store::tier_dir(out, tier.name);
            sys::mkdirp(&dir)?;
            // one file per mutation, at its own chunk slot after the source
            // chunk, so time-range queries from the source's start reach them all
            let src_start = ChunkReader::open(src).map_or(base, |c| c.start);
            let start = src_start + (i as i64 + 1) * tier.chunk_secs as i64;
            std::fs::write(dir.join(store::chunk_name(start)), &d)?;
        }
    }
    if let Some(out) = out {
        // the query path (what summary/export/TUI history use) over the whole corpus
        for t in tiers.all() {
            for s in store::list_chunks(&store::tier_dir(out, t.name)) {
                let end = s + t.chunk_secs as i64;
                let mut res = QueryResult::new(&["cpu", "mem.used", "p.sys", "c.0"], s, end, t.interval, t.name);
                store::query_files(out, &t, &mut res);
            }
        }
    }
    print(&format!("{n} mutated chunks: {ok} decoded, {corrupt} rejected as corrupt, 0 panics\n"))
}

/// Development: decode a chunk file and encode it again (`recode IN OUT`);
/// the output is byte-identical when the encoder matches the writer of IN.
pub fn recode(input: &str, output: &str) -> io::Result<()> {
    let data = sys::read_file(input, 256 << 20)?;
    let mut cr = ChunkReader::open(&data)?;
    let slots = cr.slots as usize;
    let mut w = store::ChunkWriter::new(cr.kind, cr.start, cr.interval, cr.slots);
    let mut scratch = codec::Scratch::new();
    let (mut cols, mut u) = (vec![0i64; slots * 4], Vec::new());
    while let Some(e) = cr.next_entry()? {
        store::decode_entry(&e, &mut cols, slots, &mut u)?;
        let refs: Vec<&[i64]> = cols[..e.ncols * slots].chunks(slots).collect();
        w.add_series(&mut scratch, &e.name, e.scale, &refs)?;
    }
    let out = w.finish();
    std::fs::write(output, &out)?;
    print(&format!("{} -> {} bytes ({})\n", data.len(), out.len(), if out == data { "identical" } else { "DIFFERENT" }))
}
