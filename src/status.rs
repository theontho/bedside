//! `bedside status`, `bedside fsck` and development commands
//! (chunk-stats, bench-sample, fuzz-chunks; bench-jobs is `jobs::bench`).
use crate::Args;
use crate::budget;
use crate::codec::{self, MISSING};
use crate::collect::Collector;
use crate::config::Config;
use crate::proto::{self, resp};
use crate::series::{Registry, Sample};
use crate::store::{self, ChunkReader, QueryResult, Tier};
use crate::sys;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Path;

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
    let mut daemon_info = None;
    match crate::proto::open(&cfg.socket) {
        Ok(mut cn) => {
            let mut b = Vec::new();
            proto::simple(&mut b, proto::req::INFO);
            let info = cn.request(&b, resp::INFO, crate::proto::ms(3000)).unwrap_or_default();
            let _ = writeln!(o, "daemon     running ({})", cfg.socket);
            let info = String::from_utf8_lossy(&info).into_owned();
            for line in info.split('\n').filter(|l| !l.is_empty() && !l.starts_with("store.")) {
                let _ = writeln!(o, "  {line}");
            }
            daemon_info = Some(info);
        }
        Err(_) => {
            let _ = writeln!(o, "daemon     not running (no answer on {})", cfg.socket);
        }
    }
    let _ = writeln!(o, "data       {}", cfg.data_dir.display());
    if let Some(w) = sys::file_size(cfg.data_dir.join("wal")) {
        let _ = writeln!(o, "wal        {}", sys::human_bytes(w as f64));
    }
    match storage_note(daemon_info.as_deref()) {
        Some(note) => {
            let _ = writeln!(o, "storage    {note}");
        }
        None => storage(&mut o, cfg, now),
    }
    #[cfg(feature = "collector")]
    if cfg.collector.on() {
        collector(&mut o, cfg, now);
    }
    print(&o)
}

/// The collector's copies: per host, when it was last pulled, its files
/// and size, how far its history goes, and the last error.
#[cfg(feature = "collector")]
fn collector(o: &mut String, cfg: &Config, now: i64) {
    use crate::collector::{self, copy};
    let c = &cfg.collector;
    let opts = collector::Opts::from_config(cfg);
    let use_ = collector::usage(&opts.dir);
    let total: u64 = use_.iter().map(|u| u.2).sum();
    let budget = c.budget.map_or("no budget".to_string(), |b| format!("budget {}", budget::fmt_size(b)));
    let _ = writeln!(
        o,
        "collector  {} host(s) every {}, {} at once, {} in {} ({budget})",
        opts.targets.len(),
        copy::ago(c.every),
        c.concurrency,
        sys::human_bytes(total as f64),
        opts.dir.display()
    );
    let _ = writeln!(o, "  {:<16} {:>10} {:>6} {:>10} {:>17}  note", "host", "pulled", "files", "size", "until");
    let mut names: Vec<String> = opts.targets.iter().map(|t| copy::dir_name(&t.name)).collect();
    for u in &use_ {
        if !names.contains(&u.0) {
            names.push(u.0.clone());
        }
    }
    for n in names {
        let (files, bytes, st) = use_.iter().find(|u| u.0 == n).map_or((0, 0, collector::State::default()), |u| (u.1, u.2, u.3.clone()));
        let configured = opts.targets.iter().any(|t| copy::dir_name(&t.name) == n);
        let until = st.next.iter().copied().max().unwrap_or(0);
        let note = if !configured {
            "not configured (kept until retention or the budget removes it)".to_string()
        } else if st.tried == 0 {
            "not pulled yet".to_string()
        } else {
            st.err.clone()
        };
        let _ = writeln!(
            o,
            "  {:<16} {:>10} {:>6} {:>10} {:>17}  {note}",
            n,
            if st.ok > 0 { format!("{} ago", copy::ago(now - st.ok)) } else { "never".into() },
            files,
            sys::human_bytes(bytes as f64),
            if until > 0 { sys::fmt_local(until) } else { "-".into() }
        );
    }
}

/// What `status` says instead of the disk-use table, if anything: the
/// daemon's own answer decides whether it keeps history on disk
/// (`storage=memory`: a daemon built without storage); a client built
/// without storage cannot measure the files itself.
fn storage_note(daemon_info: Option<&str>) -> Option<String> {
    let get = |k: &str| daemon_info?.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('='));
    if get("storage") == Some("memory") {
        let h = get("history").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        return Some(format!("memory only: the daemon keeps the last {} min, nothing on disk (built without the storage feature)", h / 60));
    }
    if !cfg!(feature = "storage") {
        return Some("disk use not shown: this bedside was built without the storage feature, so it cannot read the store".into());
    }
    None
}

/// `bedside reload`: the local daemon re-reads `[retention]` and `[budget]`
/// (as SIGHUP does; the request is refused over TCP).
pub fn reload(cfg: &Config) -> io::Result<()> {
    let mut cn = crate::proto::open(&cfg.socket).map_err(|e| io::Error::new(e.kind(), format!("no daemon on {}: {e}", cfg.socket)))?;
    let mut b = Vec::new();
    proto::simple(&mut b, proto::req::RELOAD);
    let m = cn.request(&b, resp::RELOADED, crate::proto::ms(5000)).map_err(|e| io::Error::other(format!("reload: {}", crate::proto::conn_why(&e))))?;
    print(&format!("{}\n", String::from_utf8_lossy(&m)))
}

/// Disk use per category (tiers and jobs), the budgets, and the steady
/// size each retention leads to at the recent growth (stat only).
fn storage(o: &mut String, cfg: &Config, now: i64) {
    let u = budget::usage(&cfg.data_dir, &cfg.tiers, cfg.jobs_retention, &cfg.budgets, now);
    storage_table(o, &u);
}

fn storage_table(o: &mut String, u: &[budget::Usage; 5]) {
    let _ = writeln!(o, "{:<6} {:>6} {:>11} {:>12} {:>17}  retention", "store", "files", "size", "per day", "oldest");
    for (i, x) in u[..4].iter().enumerate() {
        let _ = writeln!(
            o,
            "{:<6} {:>6} {:>11} {:>12} {:>17}  {}d",
            budget::NAMES[i],
            x.files,
            sys::human_bytes(x.bytes as f64),
            x.per_day.map_or("-".into(), sys::human_bytes),
            if x.files > 0 { sys::fmt_local(x.oldest) } else { "-".into() },
            x.retention.div_euclid(86400)
        );
    }
    let st = budget::total_steady(u);
    let _ = writeln!(o, "projection (growth from the last week's complete files):");
    for (i, x) in u.iter().enumerate() {
        let _ = writeln!(o, "  {}", budget::projection_line(if i == 4 { "total" } else { budget::NAMES[i] }, x, st));
    }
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
        // mode byte of the first column, after its presence runs (see
        // "Column encoding" in FORMAT.md)
        let mut r = codec::Reader::new(e.body);
        let mode = (|| {
            for _ in 0..r.varint()? {
                r.varint()?;
            }
            r.byte()
        })()
        .unwrap_or(0);
        let _ = writeln!(
            o,
            "{:<20} {:>6} B  {:>5} present  {:>5} changes  {:.2} bits/value  mode {mode}",
            e.name,
            e.body.len(),
            present,
            runs,
            (e.body.len() * 8) as f64 / present.max(1) as f64
        );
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
fn rusage_us() -> i64 {
    crate::sys::rusage().0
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
/// copies of DATA's chunks (valid CRCs) into DIR/{raw,1m,15m}/ for `fsck` or
/// `summary --data DIR`, and decode + query them in process.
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The storage line follows the daemon's answer, not this build: a
    /// live-only daemon says so whatever the client, and a client without
    /// storage says it cannot measure, not that the daemon has no disk.
    #[test]
    fn the_storage_line_follows_the_daemon() {
        let live = "host=h\nstorage=memory\nhistory=3600\n";
        assert!(storage_note(Some(live)).unwrap().starts_with("memory only: the daemon keeps the last 60 min"));
        let disk = "host=h\nstore.raw=0,,2592000,,0\n";
        // with storage: the disk table; without: why it is not shown
        let want = (!cfg!(feature = "storage"))
            .then(|| "disk use not shown: this bedside was built without the storage feature, so it cannot read the store".to_string());
        for info in [Some(disk), None] {
            assert_eq!(storage_note(info), want);
        }
    }

    /// `fuzz-chunks` over chunks a store sealed (raw, 1m and 15m), with
    /// series of the shapes the codec encodes differently: constant,
    /// counters, noise, large and negative values, gaps. CI runs it with
    /// the other tests; `bedside fuzz-chunks -n N` runs more.
    #[cfg(feature = "storage")]
    #[test]
    fn fuzz_chunks_over_sealed_chunks() {
        use crate::db::Db;
        use crate::store::{Tiers, TmpDir};
        let data = TmpDir::new("fuzz-from");
        let out = TmpDir::new("fuzz-out");
        let hour = (sys::now() / 3600 - 2) * 3600;
        let mut reg = Registry::new();
        let mut db = Db::new(&data.0, Tiers::default()).unwrap();
        db.quiet = true;
        db.recover(&mut reg, hour).unwrap();
        let names = ["cpu", "mem.used", "p.sys", "c.0", "net.rx", "big", "neg"];
        for (i, n) in names.iter().enumerate() {
            reg.add(n, [10, 1, 100, 1000, 1, 1, 10][i]);
        }
        let mut rng = codec::Rng(67);
        let mut ctr = 0i64;
        // an hour and a bit: the append past the hour seals it (raw, and
        // its 1m and 15m rollups)
        for t in (hour..hour + 3600 + 10).step_by(2) {
            ctr += rng.below(5000) as i64;
            let gap = t % 600 < 30;
            let v = [
                rng.below(1000) as i64,
                1 << 30,
                if gap { MISSING } else { (t % 97) * 3 },
                rng.range(-5, 5),
                ctr,
                if gap { MISSING } else { i64::MAX / 4 + rng.below(1 << 40) as i64 },
                -(rng.below(1 << 20) as i64),
            ];
            db.append(&mut reg, t, &v).unwrap();
        }
        db.close();
        for tier in ["raw", "1m", "15m"] {
            assert!(!store::list_chunks(&data.0.join(tier)).is_empty(), "a {tier} chunk");
        }
        let a = |v: &[&str]| crate::parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        let (from, to) = (data.0.to_str().unwrap(), out.0.to_str().unwrap());
        fuzz_chunks(&a(&["fuzz-chunks", "--from", from, "--out", to, "-n", "150", "--seed", "67"])).unwrap();
        // without --out: decode only
        fuzz_chunks(&a(&["fuzz-chunks", "--from", from, "-n", "300", "--seed", "68"])).unwrap();
    }

    #[test]
    fn storage_table_shows_use_budgets_and_projection() {
        let day = 86400;
        let raw = budget::Usage { files: 73, bytes: 10 << 20, oldest: 0, per_day: Some(2.0 * 1048576.0), retention: 30 * day, budget: Some(50 << 20) };
        let m1 = budget::Usage { files: 0, bytes: 0, oldest: 0, per_day: None, retention: 730 * day, budget: None };
        let jobs = budget::Usage { files: 4, bytes: 4096, oldest: 0, per_day: Some(1024.0), retention: 180 * day, budget: None };
        let total =
            budget::Usage { files: 77, bytes: (10 << 20) + 4096, oldest: 0, per_day: Some(2.0 * 1048576.0 + 1024.0), retention: 0, budget: Some(1 << 30) };
        let mut o = String::new();
        storage_table(&mut o, &[raw, m1, m1, jobs, total]);
        let lines: Vec<&str> = o.lines().collect();
        assert_eq!(lines[0], "store   files        size      per day            oldest  retention");
        assert!(lines[1].starts_with("raw        73    10.0 MiB      2.0 MiB ") && lines[1].ends_with("  30d"), "{}", lines[1]);
        assert!(lines[2].starts_with("1m          0         0 B            -                 -  730d"), "{}", lines[2]);
        assert_eq!(lines[6], "  raw   10.0 MiB, ~2.0 MiB/day, 30 d → ~60.0 MiB steady; budget 50.0 MiB holds ~25 d");
        assert_eq!(lines[7], "  1m    0 B, 730 d retention (no complete files yet); no budget");
        assert_eq!(lines[9], "  jobs  4.0 KiB, ~1.0 KiB/day, 180 d → ~180.0 KiB steady; no budget");
        assert_eq!(lines[10], "  total 10.0 MiB, ~2.0 MiB/day → ~60.2 MiB steady; budget 1.0 GiB, fits");
    }
}
