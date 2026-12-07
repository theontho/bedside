//! `vitals-rs import-host-telemetry DIR`: import the archives of the older
//! Python host-telemetry collector (DIR = its state directory with raw/, 1m/
//! and 15m/ holding YYYY-MM-DD.htz (xz) and .csv files).
//!
//! - raw rows become raw chunks (when within raw retention) and are rolled up
//!   into the 1m and 15m tiers exactly as live data would be;
//! - for days without raw files, 1m archives are merged into the 1m and 15m
//!   tiers, and 15m archives into the 15m tier (min is unknown there and is
//!   stored as the average);
//! - hours that already have a raw chunk, and the current hour, are skipped,
//!   so existing data always wins. The daemon must not be running (the data
//!   directory lock is taken).
//!
//! Metric names are mapped to vitals names (see `map_name`); unknown metrics
//! are kept under an `ht.` prefix.
use crate::codec::{Corrupt, MISSING, Scratch};
use crate::config::Config;
use crate::store::{self, BucketSeries, ChunkWriter, Kind, RawSeries, Tier};
use crate::{elog, sys};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Path;

struct Segment {
    specs: Vec<String>,
    /// column-major; cols[0] holds the timestamps
    cols: Vec<Vec<i64>>,
}

impl Segment {
    fn rows(&self) -> usize {
        self.cols.first().map_or(0, Vec::len)
    }
}

#[derive(Default)]
struct Table {
    host: String,
    segments: Vec<Segment>,
}

fn spec_name(spec: &str) -> &str {
    spec.split('/').next().unwrap_or(spec)
}

fn spec_scale(spec: &str) -> u32 {
    // "x/0" would write chunks with scale 0
    spec.split_once('/').and_then(|(_, s)| s.parse().ok()).unwrap_or(1).max(1)
}

/// Timestamps an archive may hold: 1970 to about 2514. Others cannot be
/// real, and the hour and bucket loops over them would overflow or not end.
const MAX_IMPORT_TIME: i64 = 1 << 34;

/// Parse decompressed .htz text or live .csv text.
fn parse_table(text: &str, archive: bool) -> Result<Table, Corrupt> {
    let mut t = Table::default();
    let mut lines = text.split('\n');
    while let Some(line) = lines.next() {
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if line.starts_with("#ht1") {
                if let Some(h) = line.split(' ').find_map(|w| w.strip_prefix("host=")) {
                    t.host = h.to_string();
                }
            } else if let Some(rest) = line.strip_prefix("#cols ") {
                let specs: Vec<String> = rest.split(',').map(String::from).collect();
                let mut cols = vec![Vec::new(); specs.len()];
                if archive {
                    let nrows: usize = lines
                        .next()
                        .and_then(|l| l.strip_prefix("#rows "))
                        .and_then(|n| n.trim_matches([' ', '\r']).parse().ok())
                        .ok_or(Corrupt)?;
                    for col in &mut cols {
                        let cl = lines.next().ok_or(Corrupt)?;
                        *col = Vec::with_capacity(nrows);
                        if nrows > 0 {
                            let mut prev = 0i64;
                            for field in cl.split(',') {
                                if col.len() >= nrows {
                                    return Err(Corrupt);
                                }
                                if field.is_empty() {
                                    col.push(MISSING);
                                } else {
                                    let d: i64 = field.parse().map_err(|_| Corrupt)?;
                                    prev = prev.checked_add(d).ok_or(Corrupt)?;
                                    col.push(prev);
                                }
                            }
                        }
                        if col.len() != nrows {
                            return Err(Corrupt);
                        }
                    }
                }
                t.segments.push(Segment { specs, cols });
            }
            continue;
        }
        if archive {
            continue;
        }
        // live CSV row; a torn last line has the wrong field count
        let Some(seg) = t.segments.last_mut() else { continue };
        let vals: Option<Vec<i64>> =
            line.split(',').map(|f| if f.is_empty() { Some(MISSING) } else { f.parse().ok() }).collect();
        let Some(vals) = vals else { continue };
        if vals.len() != seg.specs.len() || vals[0] == MISSING {
            continue;
        }
        for (col, v) in seg.cols.iter_mut().zip(vals) {
            col.push(v);
        }
    }
    for sg in &t.segments {
        if let Some(ts) = sg.cols.first()
            && ts.iter().any(|&t| !(0..MAX_IMPORT_TIME).contains(&t))
        {
            return Err(Corrupt);
        }
    }
    Ok(t)
}

#[derive(Clone, Debug)]
struct Target {
    name: Cow<'static, str>,
    /// 0 = keep the source scale
    scale: u32,
    mul: f64,
}

fn target(name: impl Into<Cow<'static, str>>, scale: u32) -> Option<Target> {
    Some(Target { name: name.into(), scale, mul: 1.0 })
}

/// host-telemetry metric -> vitals series (None = drop).
fn map_name(name: &str) -> Option<Target> {
    const FIXED: [(&str, &str, u32); 20] = [
        ("cpu", "cpu", 10),
        ("usr", "cpu.usr", 1),
        ("sys", "cpu.sys", 1),
        ("iow", "cpu.iow", 1),
        ("nic", "cpu.nice", 1),
        ("load1", "load1", 100),
        ("run", "procs.run", 1),
        ("blk", "procs.blk", 1),
        ("forks", "forks", 1),
        ("mused", "mem.used", 1),
        ("mavail", "mem.avail", 1),
        ("mcache", "mem.cache", 1),
        ("swap", "swap.used", 1),
        ("zorig", "zram.orig", 1),
        ("zmem", "zram.mem", 1),
        ("arc", "arc.size", 1),
        ("therm", "thermal", 1),
        ("batt", "batt", 1),
        ("ac", "ac", 1),
        ("procs", "procs", 1),
    ];
    if let Some(&(_, to, scale)) = FIXED.iter().find(|f| f.0 == name) {
        return target(to, scale);
    }
    // exact stall time (ms per s) -> % of time stalled
    if let Some(rest) = name.strip_prefix("st.") {
        let (base, full) = match rest.strip_suffix('f') {
            Some(b) => (b, ".f"),
            None => (rest, ""),
        };
        return Some(Target { name: format!("psi.{base}{full}").into(), scale: 1, mul: 0.1 });
    }
    if name.starts_with("psi.") {
        return None; // avg10 windows: vitals keeps exact totals
    }
    let owned = || Cow::Owned(name.to_string());
    if name.starts_with("ag.") || name.starts_with("t.") || name.starts_with("n.") || (name.starts_with("d.") && !name.ends_with(".io")) {
        return target(owned(), 1);
    }
    if name == "p.in" || name == "p.batt" {
        return target(format!("ht.{name}"), 10);
    }
    if name.starts_with("p.") {
        return target(owned(), 10);
    }
    let b = name.as_bytes();
    if b.len() > 3 && b[0] == b'g' && b[1].is_ascii_digit() {
        return target(owned(), if name.ends_with(".pw") { 10 } else { 1 });
    }
    target(format!("ht.{name}"), 0)
}

fn convert(v: i64, from_scale: u32, tgt: &Target) -> i64 {
    let scale = if tgt.scale == 0 { from_scale } else { tgt.scale };
    if scale == from_scale && tgt.mul == 1.0 {
        return v;
    }
    let real = v as f64 / from_scale.max(1) as f64 * tgt.mul;
    // `as` saturates; the Zig version's @intFromFloat would trap on absurd values
    (real * scale as f64).round() as i64
}

#[derive(Default)]
struct Stats {
    hours: usize,
    skipped: usize,
    raw_chunks: usize,
    buckets_files: usize,
    rows: usize,
}

struct Mapped {
    tgt: Target,
    from_scale: u32,
}

impl Mapped {
    fn scale(&self) -> u32 {
        if self.tgt.scale == 0 { self.from_scale } else { self.tgt.scale }
    }
}

fn map_segment(sg: &Segment) -> Vec<Option<Mapped>> {
    sg.specs
        .iter()
        .enumerate()
        .map(|(i, sp)| {
            let name = spec_name(sp);
            if i == 0 || name == "n" || name.ends_with("~max") {
                return None;
            }
            map_name(name).map(|tgt| Mapped { tgt, from_scale: spec_scale(sp) })
        })
        .collect()
}

fn xz_text(blob: &[u8]) -> io::Result<String> {
    let mut out = Vec::new();
    lzma_rs::xz_decompress(&mut io::BufReader::new(blob), &mut out).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
    String::from_utf8(out).map_err(|_| io::Error::from(Corrupt))
}

pub fn run(cfg: &Config, src_dir: &str) -> io::Result<()> {
    let _lock = crate::daemon::lock_data_dir(cfg).inspect_err(|e| {
        if e.kind() == io::ErrorKind::AddrInUse {
            elog!("the daemon is using {}; stop it first (or import into another --data directory)", cfg.data_dir.display());
        }
    })?;
    let mut scratch = Scratch::new();
    let mut st = Stats::default();
    let mut raw_days: Vec<String> = Vec::new();
    let mut m1_days: Vec<String> = Vec::new();
    let now = sys::now();
    let me = sys::hostname();
    let mut so = io::stdout().lock();
    for tier_name in ["raw", "1m", "15m"] {
        let dir = Path::new(src_dir).join(tier_name);
        let mut files: Vec<String> = sys::list_dir(&dir)
            .into_iter()
            .filter(|n| n.len() == 14 && (n.ends_with(".htz") || n.ends_with(".csv")))
            .collect();
        files.sort();
        for name in files {
            let day = &name[..10];
            if tier_name != "raw" && (raw_days.iter().any(|d| d == day) || (tier_name == "15m" && m1_days.iter().any(|d| d == day))) {
                continue;
            }
            let path = dir.join(&name);
            let archive = name.ends_with(".htz");
            let table = sys::read_file(&path, 1 << 30)
                .and_then(|blob| if archive { xz_text(&blob) } else { String::from_utf8(blob).map_err(|_| Corrupt.into()) })
                .and_then(|text| parse_table(&text, archive).map_err(io::Error::from));
            let table = match table {
                Ok(t) => t,
                Err(e) => {
                    writeln!(so, "{}: {e}", path.display())?;
                    continue;
                }
            };
            if !table.host.is_empty() && table.host != me {
                writeln!(so, "note: {name} was recorded on host '{}', importing into this host's data", table.host)?;
            }
            let nrows: usize = table.segments.iter().map(Segment::rows).sum();
            st.rows += nrows;
            if tier_name == "raw" {
                raw_days.push(day.to_string());
                import_raw(cfg, &mut scratch, &table, now, &mut st)?;
            } else {
                let targets: Vec<Tier> = if tier_name == "1m" {
                    m1_days.push(day.to_string());
                    vec![cfg.tiers.m1, cfg.tiers.m15]
                } else {
                    vec![cfg.tiers.m15]
                };
                import_buckets(cfg, &mut scratch, &table, &targets, now, &mut st)?;
            }
            writeln!(so, "{tier_name}/{name}: {nrows} rows")?;
        }
    }
    let mut msg = String::new();
    let _ = writeln!(
        msg,
        "imported {} rows: {} raw hours ({} raw chunks written, {} hours skipped because vitals already has them), {} rollup-only files",
        st.rows, st.hours, st.raw_chunks, st.skipped, st.buckets_files
    );
    so.write_all(msg.as_bytes())
}

fn import_raw(cfg: &Config, scratch: &mut Scratch, t: &Table, now: i64, st: &mut Stats) -> io::Result<()> {
    let iv = cfg.tiers.raw.interval as i64;
    let slots = cfg.tiers.raw.slots() as usize;
    let segs: Vec<&Segment> = t.segments.iter().filter(|s| s.rows() > 0).collect();
    let (Some(lo), Some(hi)) = (segs.iter().map(|s| s.cols[0][0]).min(), segs.iter().map(|s| s.cols[0][s.rows() - 1]).max()) else {
        return Ok(());
    };
    let maps: Vec<Vec<Option<Mapped>>> = segs.iter().map(|s| map_segment(s)).collect();
    let mut cursor = vec![0usize; segs.len()];
    let raw_dir = store::tier_dir(&cfg.data_dir, "raw");
    sys::mkdirp(&raw_dir)?;
    let mut h = lo - lo.rem_euclid(3600);
    // never the current hour
    while h <= hi && h + 3600 <= now - now.rem_euclid(3600) {
        let exists = raw_dir.join(store::chunk_name(h)).exists();
        // this hour's series: (name, scale, slot values) in first-seen order
        let mut raws: Vec<(&str, u32, Vec<i64>)> = Vec::new();
        let mut any = false;
        for (si, sg) in segs.iter().enumerate() {
            let times = &sg.cols[0];
            let mut r = cursor[si];
            while r < times.len() && times[r] < h {
                r += 1;
            }
            let first = r;
            while r < times.len() && times[r] < h + 3600 {
                r += 1;
            }
            cursor[si] = r;
            if r == first || exists {
                continue;
            }
            for (ci, mp) in maps[si].iter().enumerate() {
                let Some(mp) = mp else { continue };
                let k = match raws.iter().position(|x| x.0 == mp.tgt.name) {
                    Some(k) => k,
                    None => {
                        raws.push((&mp.tgt.name, mp.scale(), vec![MISSING; slots]));
                        raws.len() - 1
                    }
                };
                for (&v, &t) in sg.cols[ci][first..r].iter().zip(&times[first..r]) {
                    // rows out of time order can fall before the hour: skipped
                    let slot = (t - h).div_euclid(iv);
                    if v == MISSING || slot < 0 || slot >= slots as i64 {
                        continue;
                    }
                    let slot = slot as usize;
                    raws[k].2[slot] = convert(v, mp.from_scale, &mp.tgt);
                    any = true;
                }
            }
        }
        if exists {
            st.skipped += 1;
        } else if any {
            st.hours += 1;
            let series: Vec<RawSeries> = raws.iter().map(|(n, s, v)| RawSeries { name: n, scale: *s, vals: v }).collect();
            if h + 3600 > now - cfg.tiers.raw.retention {
                let mut w = ChunkWriter::new(Kind::Raw, h, iv as u32, slots as u32);
                for s in &series {
                    w.add_series(scratch, s.name, s.scale, &[s.vals])?;
                }
                sys::write_atomic(&raw_dir, &store::chunk_name(h), &w.finish())?;
                st.raw_chunks += 1;
            }
            for tier in cfg.tiers.rollups() {
                if h + 3600 > now - tier.retention {
                    store::rollup_into(scratch, &cfg.data_dir, &tier, h, iv as u32, &series)?;
                }
            }
        }
        h += 3600;
    }
    Ok(())
}

struct Buckets {
    name: String,
    scale: u32,
    start: i64,
    interval: u32,
    n: Vec<i64>,
    avg: Vec<i64>,
    max: Vec<i64>,
}

fn import_buckets(cfg: &Config, scratch: &mut Scratch, t: &Table, targets: &[Tier], now: i64, st: &mut Stats) -> io::Result<()> {
    let mut list: Vec<Buckets> = Vec::new();
    for sg in t.segments.iter().filter(|s| s.rows() > 0) {
        let rows = sg.rows();
        let times = &sg.cols[0];
        // bucket width from the timestamps (60 or 900)
        let mut width = times.windows(2).map(|w| w[1] - w[0]).filter(|&d| d > 0).min().unwrap_or(0);
        if width <= 0 {
            width = if times[0].rem_euclid(900) == 0 { 900 } else { 60 };
        }
        // buckets wider than the 15m tier's chunk cannot be merged anywhere
        if width > 7 * 86400 {
            continue;
        }
        let start = times[0];
        // rows out of time order: those before the first row are skipped,
        // and a segment whose last row is before its first has no span
        let span = (times[rows - 1] - start).div_euclid(width) + 1;
        if span <= 0 {
            continue;
        }
        let span = span as usize;
        let n_col = sg.specs.iter().position(|sp| spec_name(sp) == "n").map(|i| &sg.cols[i]);
        for (ci, mp) in map_segment(sg).into_iter().enumerate() {
            let Some(mp) = mp else { continue };
            // matching ~max column
            let base = spec_name(&sg.specs[ci]);
            let max_col = sg
                .specs
                .iter()
                .position(|sp| spec_name(sp).strip_prefix(base).is_some_and(|r| r == "~max"))
                .map(|k| &sg.cols[k]);
            let mut b = Buckets {
                name: mp.tgt.name.to_string(),
                scale: mp.scale(),
                start,
                interval: width as u32,
                n: vec![0; span],
                avg: vec![0; span],
                max: vec![0; span],
            };
            let mut any = false;
            for r in 0..rows {
                let v = sg.cols[ci][r];
                let bi = (times[r] - start).div_euclid(width);
                if v == MISSING || bi < 0 || bi >= span as i64 {
                    continue;
                }
                let bi = bi as usize;
                let cnt = n_col.map_or(1, |nc| if nc[r] == MISSING { 1 } else { nc[r] });
                b.n[bi] = cnt.max(1);
                b.avg[bi] = convert(v, mp.from_scale, &mp.tgt);
                let mv = max_col.map_or(v, |mc| if mc[r] == MISSING { v } else { mc[r] });
                b.max[bi] = convert(mv, mp.from_scale, &mp.tgt);
                any = true;
            }
            if any {
                list.push(b);
            }
        }
    }
    let input: Vec<BucketSeries> = list
        .iter()
        .map(|b| BucketSeries { name: &b.name, scale: b.scale, start: b.start, interval: b.interval, n: &b.n, min: &b.avg, avg: &b.avg, max: &b.max })
        .collect();
    for tier in targets {
        let Some(first) = input.first() else { break };
        // skip data past this tier's retention
        if first.start + 86400 <= now - tier.retention || tier.interval % first.interval != 0 {
            continue;
        }
        store::merge_buckets(scratch, &cfg.data_dir, tier, &input)?;
    }
    st.buckets_files += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_archive_and_csv_text() {
        let archive = "#ht1 host=gpu-box os=Linux interval=1\n#meta {\"if\":{\"eth0\":\"ether\"}}\n#cols t,cpu/10,mused\n#rows 3\n1796600000,1,1\n455,,5\n20000,0,-100\n";
        let t = parse_table(archive, true).unwrap();
        assert_eq!(t.host, "gpu-box");
        let sg = &t.segments[0];
        assert_eq!(sg.rows(), 3);
        assert_eq!(sg.cols[0][2], 1796600002);
        assert_eq!(sg.cols[1][1], MISSING);
        assert_eq!(sg.cols[1][2], 460);
        assert_eq!(sg.cols[2][2], 19900);
        let csv = "#ht1 host=gpu-box os=Linux interval=1\n#cols t,cpu/10,load1/100\n1796600000,455,120\n1796600001,,130\n1796600002,44";
        let c = parse_table(csv, false).unwrap();
        assert_eq!(c.segments[0].rows(), 2); // torn last line dropped
        assert_eq!(c.segments[0].cols[1][1], MISSING);
        assert!(parse_table("#cols t,x\n#rows 2\n1\n1,2\n", true).is_err());
        assert!(parse_table("#cols t\n#rows 2\n9223372036854775807,1\n", true).is_err());
    }

    #[test]
    fn name_mapping_and_conversion() {
        let io = map_name("st.iof").unwrap();
        assert_eq!(io.name, "psi.io.f");
        assert_eq!(convert(250, 1, &io), 25); // 250 ms/s stalled = 25%
        assert_eq!(convert(731, 10, &map_name("t.cpu").unwrap()), 73);
        let u = map_name("cbusy").unwrap();
        assert_eq!(u.name, "ht.cbusy");
        assert_eq!(convert(7, 1, &u), 7);
        assert!(map_name("psi.cpu").is_none());
        assert_eq!(map_name("nic").unwrap().name, "cpu.nice");
    }

    #[test]
    fn imports_raw_and_rollup_archives() {
        let root = store::TmpDir::new("import");
        let src = root.0.join("ht");
        let now = sys::now();
        let h = now - now.rem_euclid(3600) - 2 * 3600;
        // raw: two hours of a live CSV; 1m: an archive of a day without raw files
        let mut csv = String::from("#ht1 host=x os=Linux interval=1\n#cols t,cpu/10,mused,st.cpu\n");
        for i in 0..7200 {
            let _ = writeln!(csv, "{},{},{},{}", h + i, i % 1000, 1_000_000 + i, 100);
        }
        std::fs::create_dir_all(src.join("raw")).unwrap();
        std::fs::write(src.join("raw").join("2026-01-01.csv"), csv).unwrap();
        let mut cfg = Config { data_dir: root.0.join("data"), ..Config::default() };
        cfg.tiers.raw.interval = 1;
        run(&cfg, src.to_str().unwrap()).unwrap();
        let raw = store::list_chunks(&root.0.join("data/raw"));
        assert_eq!(raw, vec![h, h + 3600]);
        let mut res = store::QueryResult::new(&["cpu", "psi.cpu", "mem.used"], h, h + 7200, 3600, "1m");
        store::query_files(&cfg.data_dir, &cfg.tiers.m1, &mut res);
        let cpu = res.find("cpu").unwrap();
        assert_eq!(cpu.aggs[0].n, 3600);
        assert_eq!(res.find("psi.cpu").unwrap().aggs[1].max, 10);
        // a second run skips the hours vitals already has
        run(&cfg, src.to_str().unwrap()).unwrap();
        assert_eq!(store::list_chunks(&root.0.join("data/raw")).len(), 2);
    }

    #[test]
    fn archives_with_impossible_timestamps_are_corrupt() {
        assert!(parse_table("#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n", true).is_err());
        assert!(parse_table("#cols t,cpu/10\n#rows 2\n,1\n1,1\n", true).is_err());
        assert!(parse_table("#cols t,cpu/10\n9000000000000000000,5\n", false).is_err());
        assert!(parse_table("#cols t,cpu/10\n1796594400,5\n", false).is_ok());
        assert_eq!(spec_scale("cpu/0"), 1);
    }

    /// Regression (Zig 685bd71): raw rows 3700,100,7300 and 1m rows 1000,100
    /// must be skipped, not panic on a negative slot / span.
    #[test]
    fn rows_out_of_time_order_are_skipped_not_a_panic() {
        let root = store::TmpDir::new("import-order");
        let cfg = Config { data_dir: root.0.clone(), ..Config::default() };
        let mut scratch = crate::codec::Scratch::new();
        let mut st = Stats::default();
        let base: i64 = 1_796_594_400; // an hour boundary
        let raw = parse_table(&format!("#cols t,cpu/10\n{},5\n{},6\n{},7\n", base + 3700, base + 100, base + 7300), false).unwrap();
        import_raw(&cfg, &mut scratch, &raw, base + 30 * 86400, &mut st).unwrap();
        assert_eq!(st.hours, 2);
        let m1 = parse_table(&format!("#cols t,cpu/10\n{},5\n{},6\n", base + 1000, base + 100), false).unwrap();
        import_buckets(&cfg, &mut scratch, &m1, &[cfg.tiers.m1, cfg.tiers.m15], base + 86400, &mut st).unwrap();
        let m1b = parse_table(&format!("#cols t,cpu/10\n{},5\n{},6\n{},7\n", base + 120, base + 60, base + 240), false).unwrap();
        import_buckets(&cfg, &mut scratch, &m1b, &[cfg.tiers.m1, cfg.tiers.m15], base + 86400, &mut st).unwrap();
    }
}
