//! `bedside agents-backfill [--since 30d] [--apply]`: rebuild the agents'
//! token series (`tok.*`, `tok.<kind>.*`, `ses`, `ses.<kind>`) from the
//! agents' own logs.
//!
//! The daemon writes these series live, from what each 5 s pass reads. They
//! miss what happened while it was not running, and they keep whatever a
//! tracker bug counted (oh-my-pi's mirrored sessions were counted as local,
//! again on every sync). This reads every log again with a fresh tracker
//! (the same parsers, a throwaway state directory), sums each kind's tokens
//! per minute, and writes them over the stored values:
//!
//! - raw chunks in the range: the agent series are replaced (every slot of
//!   a minute holds that minute's tokens, as the daemon's held rate does),
//!   the other series are copied unchanged; then their 1m and 15m buckets
//!   are rebuilt from them, as at an hourly seal;
//! - hours without a raw chunk (the daemon was down, or past the raw
//!   tier's retention): the 1m and 15m buckets get the per-minute values.
//!
//! A kind whose logs give nothing in the range (an OpenCode database that
//! could not be read, a kind whose logs were deleted) keeps its stored
//! series; the totals add them in. The open hour (the daemon's write-ahead
//! log) is not touched. Without --apply it only compares; with it, the
//! daemon must be stopped and every chunk it rewrites is copied to
//! `<data>/backfill-backup-<time>/` first.
use super::parse::{KINDS, Kind, Usage};
use super::{COST_SCALE, TOK_FIELDS, Tracker};
use crate::codec::{MISSING, Scratch};
use crate::config::Config;
use crate::store::{self, ChunkReader, ChunkWriter, RawSeries, Tier};
use crate::sys;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

/// One captured event: kind, time, tokens, and its session (`None` for a
/// subagent log: its tokens count, it is no session of its own).
pub struct Captured {
    pub kind: Kind,
    pub ts: i64,
    pub u: Usage,
    pub file: usize,
    pub sub: bool,
}

/// Seconds a session counts as active after an event (the daemon counts a
/// main log written in the last ACTIVE_SECS).
const ACTIVE_MIN: usize = (super::ACTIVE_SECS / 60) as usize;

/// Per-minute values over [start, start + 60 * n).
struct Minutes {
    start: i64,
    n: usize,
    /// kind -> field (TOK_FIELDS order) -> per-minute value in stored units
    /// (tokens per minute; cost in USD per hour times COST_SCALE)
    tok: BTreeMap<Kind, [Vec<i64>; 6]>,
    ses: BTreeMap<Kind, Vec<i64>>,
    /// kinds whose logs give a cost
    cost: HashSet<Kind>,
}

impl Minutes {
    fn at(&self, t: i64) -> Option<usize> {
        let m = (t - self.start).div_euclid(60);
        (m >= 0 && (m as usize) < self.n).then_some(m as usize)
    }
}

fn build(caps: &[Captured], sessions: &[String], start: i64, n: usize) -> Minutes {
    let mut mm = Minutes { start, n, tok: BTreeMap::new(), ses: BTreeMap::new(), cost: HashSet::new() };
    let mut cost_sum: BTreeMap<Kind, Vec<f64>> = BTreeMap::new();
    let mut active: HashMap<(Kind, &str), Vec<usize>> = HashMap::new();
    for c in caps {
        let m = (c.ts - start).div_euclid(60);
        if m < 0 || m as usize >= n {
            continue;
        }
        let m = m as usize;
        let t = mm.tok.entry(c.kind).or_insert_with(|| std::array::from_fn(|_| vec![0; n]));
        // saturating: the counts come from logs (a u64 past i64::MAX, or
        // many large events in one minute, would overflow and abort)
        for (j, v) in [c.u.inp, c.u.out, c.u.cache_r, c.u.cache_w, c.u.reason].into_iter().enumerate() {
            t[j][m] = t[j][m].saturating_add(i64::try_from(v).unwrap_or(i64::MAX));
        }
        if let Some(x) = c.u.cost {
            mm.cost.insert(c.kind);
            cost_sum.entry(c.kind).or_insert_with(|| vec![0.0; n])[m] += x;
        }
        if !c.sub {
            active.entry((c.kind, sessions[c.file].as_str())).or_default().push(m);
        }
    }
    for (k, v) in cost_sum {
        if let Some(t) = mm.tok.get_mut(&k) {
            // the daemon stores the cost rate in USD per hour
            t[5] = v.iter().map(|x| (x * 60.0 * COST_SCALE as f64).round() as i64).collect();
        }
    }
    // sessions: active for ACTIVE_MIN minutes after each event
    for ((k, _), mut ms) in active {
        ms.sort_unstable();
        ms.dedup();
        let d = mm.ses.entry(k).or_insert_with(|| vec![0; n + 1]);
        let mut run: Option<(usize, usize)> = None;
        for m in ms {
            let end = (m + ACTIVE_MIN).min(n);
            run = match run {
                Some((a, b)) if m <= b => Some((a, b.max(end))),
                Some((a, b)) => {
                    d[a] += 1;
                    d[b] -= 1;
                    Some((m, end))
                }
                None => Some((m, end)),
            };
        }
        if let Some((a, b)) = run {
            d[a] += 1;
            d[b] -= 1;
        }
    }
    for d in mm.ses.values_mut() {
        let mut acc = 0;
        for x in d.iter_mut() {
            acc += *x;
            *x = acc;
        }
        d.truncate(n);
    }
    // kinds with sessions but no tokens (cannot happen with events) and the
    // other way round: both get both
    for k in mm.tok.keys().copied().collect::<Vec<_>>() {
        mm.ses.entry(k).or_insert_with(|| vec![0; n]);
    }
    mm
}

fn tok_name(k: Option<Kind>, j: usize) -> String {
    match k {
        Some(k) => format!("tok.{}.{}", k.name(), TOK_FIELDS[j]),
        None => format!("tok.{}", TOK_FIELDS[j]),
    }
}

fn ses_name(k: Option<Kind>) -> String {
    match k {
        Some(k) => format!("ses.{}", k.name()),
        None => "ses".into(),
    }
}

/// The series the backfill owns: every kind's and the totals.
fn managed(name: &str) -> bool {
    name == "ses" || name.starts_with("ses.") || (name.starts_with("tok.") && !name.starts_with("tok_"))
}

/// The new agent series of one chunk window [start, start + slots *
/// interval): `old` holds the window's stored series by name (kinds the
/// logs say nothing about keep theirs, and count in the totals).
fn window(mm: &Minutes, start: i64, interval: u32, slots: usize, old: &HashMap<String, (u32, Vec<i64>)>) -> Vec<(String, u32, Vec<i64>)> {
    let mut out: Vec<(String, u32, Vec<i64>)> = Vec::new();
    let mut tot = [vec![0i64; slots], vec![0i64; slots], vec![0i64; slots], vec![0i64; slots], vec![0i64; slots], vec![0i64; slots]];
    let mut tot_ses = vec![0i64; slots];
    let mut any_cost = false;
    let mut any_tot = false;
    let slot_min: Vec<Option<usize>> = (0..slots).map(|i| mm.at(start + i as i64 * interval as i64)).collect();
    for k in KINDS {
        let scale_of = |j: usize| if j == 5 { COST_SCALE } else { 1 };
        if let Some(t) = mm.tok.get(&k) {
            for j in 0..6 {
                if j == 5 && !mm.cost.contains(&k) {
                    continue;
                }
                let v: Vec<i64> = slot_min.iter().map(|m| m.map_or(0, |m| t[j][m])).collect();
                for (a, x) in tot[j].iter_mut().zip(&v) {
                    *a = a.saturating_add(*x);
                }
                any_cost |= j == 5;
                out.push((tok_name(Some(k), j), scale_of(j), v));
            }
            let s = &mm.ses[&k];
            let v: Vec<i64> = slot_min.iter().map(|m| m.map_or(0, |m| s[m])).collect();
            for (a, x) in tot_ses.iter_mut().zip(&v) {
                *a = a.saturating_add(*x);
            }
            out.push((ses_name(Some(k)), 1, v));
            any_tot = true;
        } else {
            // nothing from its logs: what is stored stays, and is counted
            for (j, tj) in tot.iter_mut().enumerate() {
                if let Some((sc, v)) = old.get(&tok_name(Some(k), j)) {
                    for (a, &x) in tj.iter_mut().zip(v) {
                        if x != MISSING {
                            *a = a.saturating_add(store::rescale(x, *sc, scale_of(j)));
                        }
                    }
                    any_cost |= j == 5;
                    any_tot = true;
                }
            }
            if let Some((_, v)) = old.get(&ses_name(Some(k))) {
                for (a, &x) in tot_ses.iter_mut().zip(v) {
                    if x != MISSING {
                        *a = a.saturating_add(x);
                    }
                }
            }
        }
    }
    if any_tot {
        for (j, v) in tot.into_iter().enumerate() {
            if j == 5 && !any_cost {
                continue;
            }
            out.push((tok_name(None, j), if j == 5 { COST_SCALE } else { 1 }, v));
        }
        out.push((ses_name(None), 1, tot_ses));
    }
    out
}

/// A series: name, scale and values.
type Series = (String, u32, Vec<i64>);

/// Every series of a raw chunk.
fn read_raw(data: &[u8]) -> Option<(ChunkReader<'_>, Vec<Series>)> {
    let mut r = ChunkReader::open(data).ok()?;
    let hdr = ChunkReader::open(data).ok()?;
    let slots = r.slots as usize;
    let mut u = Vec::new();
    let mut out = Vec::new();
    while let Ok(Some(e)) = r.next_entry() {
        let mut col = vec![0i64; slots];
        store::decode_entry(&e, &mut col, slots, &mut u).ok()?;
        out.push((e.name.into_owned(), e.scale, col));
    }
    Some((hdr, out))
}

fn backup(root: &Path, bdir: &Path, tier: &str, start: i64) -> io::Result<()> {
    let src = store::tier_dir(root, tier).join(store::chunk_name(start));
    if !src.exists() {
        return Ok(());
    }
    let dst = bdir.join(tier);
    sys::mkdirp(&dst)?;
    let to = dst.join(store::chunk_name(start));
    if !to.exists() {
        std::fs::copy(&src, &to)?;
    }
    Ok(())
}

/// The directory whose state and days files hold the agents' state with
/// the journal folded in: the agents directory itself, compacted, with
/// `apply`; a compacted copy (removed when the second value goes) for a
/// dry run, which writes nothing. Fails before anything is written when a
/// file is a newer build's (see `super::FORMAT`) or the compaction fails.
pub(super) fn logical_state(cfg: &Config, adir: &std::path::Path, apply: bool) -> io::Result<(std::path::PathBuf, Option<RemoveOnDrop>)> {
    for name in super::STATE_FILES {
        let path = adir.join(name);
        if let Some(v) = std::fs::read_to_string(&path).ok().as_deref().and_then(super::format_of).filter(|&v| v > super::FORMAT) {
            return Err(io::Error::other(format!("{} is format {v}, newer than this build's {}", path.display(), super::FORMAT)));
        }
    }
    if !adir.join(super::JOURNAL_FILE).exists() {
        return Ok((adir.to_path_buf(), None));
    }
    let mut copy = None;
    let dir = if apply {
        adir.to_path_buf()
    } else {
        let tmp = std::env::temp_dir().join(format!("bedside-backfill-state-{}-{}", std::process::id(), sys::mono_ns()));
        sys::mkdirp(&tmp)?;
        copy = Some(RemoveOnDrop(tmp.clone()));
        for name in super::STATE_FILES {
            if adir.join(name).exists() {
                std::fs::copy(adir.join(name), tmp.join(name))?;
            }
        }
        tmp
    };
    let mut o = super::Opts::from_config(cfg);
    o.dir = dir.clone();
    o.watch = false;
    Tracker::new(o).compact_now()?;
    Ok((dir, copy))
}

/// A scratch directory, removed when this goes.
pub(super) struct RemoveOnDrop(std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Sum of a series over a span, in tokens (per-minute rates held over
/// `interval`-second slots).
fn tokens_of(v: &[i64], interval: u32) -> f64 {
    v.iter().filter(|&&x| x != MISSING).map(|&x| x as f64).sum::<f64>() * interval as f64 / 60.0
}

pub fn run(cfg: &Config, args: &crate::Args) -> io::Result<()> {
    let now = sys::now();
    let apply = args.flag("--apply");
    // only the per-day totals (no token series: a long --since would fill
    // the rollups with history nobody plots)
    let days_only = args.flag("--days-only");
    let since = crate::report::parse_since(args.opt("--since"), "30d")?;
    let tiers = cfg.tiers;
    // whole minutes; the open hour belongs to the daemon's write-ahead log
    let start = since.div_euclid(60) * 60;
    let end = tiers.raw.chunk_start(now);
    if end <= start {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "nothing to do: --since is within the open hour"));
    }
    if apply && crate::proto::connect(&cfg.socket).is_ok() {
        return Err(io::Error::other("the daemon is running: stop it first (its next seal would overwrite the rollups)"));
    }
    let root = &cfg.data_dir;
    let adir = root.join("agents");
    let (sdir, dry_copy) = logical_state(cfg, &adir, apply)?;
    // count the rewrite in the generation that a daemon's chunk cache checks
    let _bump = apply.then(|| store::BumpOnDrop(root));
    super::prices::install(cfg);

    // read every log from the start with a throwaway tracker
    let tmp = std::env::temp_dir().join(format!("bedside-backfill-{}", std::process::id()));
    let mut o = super::Opts::from_config(cfg);
    o.dir = tmp.clone();
    o.read_per_pass = usize::MAX / 2;
    o.watch = false;
    o.retention = o.retention.max(now - start + 86400);
    let mut tr = Tracker::new(o);
    tr.capture = Some(Vec::new());
    tr.pass(now);
    tr.settle(now);
    let _ = std::fs::remove_dir_all(&tmp);
    let caps = tr.capture.take().unwrap_or_default();
    let sessions: Vec<String> =
        tr.files.iter().map(|f| if f.ctx.session.is_empty() { f.path.to_string_lossy().into_owned() } else { f.ctx.session.clone() }).collect();
    let n = ((end - start) / 60) as usize;
    let mm = build(&caps, &sessions, start, n);
    eprintln!(
        "read {} logs, {} MB: {} events in range",
        tr.files.len(),
        tr.bytes_read / 1_000_000,
        caps.iter().filter(|c| c.ts >= start && c.ts < end).count()
    );

    // raw chunks in the range
    let raw_dir = store::tier_dir(root, tiers.raw.name);
    let raw_starts: Vec<i64> = if days_only {
        Vec::new()
    } else {
        store::list_chunks(&raw_dir).into_iter().filter(|&s| s >= start && s + tiers.raw.chunk_secs as i64 <= end).collect()
    };
    // compare: tokens per kind, stored (raw chunks) and from the logs
    let mut stored: BTreeMap<String, f64> = BTreeMap::new();
    let mut fresh: BTreeMap<String, f64> = BTreeMap::new();
    let bdir = root.join(format!("backfill-backup-{now}"));
    let mut scratch = Scratch::default();
    let mut raw_minutes: HashSet<i64> = HashSet::new();
    let mut rewritten = 0;
    for &cs in &raw_starts {
        let Ok(data) = store::read_chunk(&raw_dir, cs) else { continue };
        let Some((hdr, series)) = read_raw(&data) else {
            eprintln!("skipped unreadable raw chunk {}", store::chunk_name(cs));
            continue;
        };
        let (interval, slots) = (hdr.interval, hdr.slots as usize);
        let old: HashMap<String, (u32, Vec<i64>)> = series.iter().filter(|(n, ..)| managed(n)).map(|(n, s, v)| (n.clone(), (*s, v.clone()))).collect();
        let new = window(&mm, cs, interval, slots, &old);
        for (name, (_, v)) in &old {
            if name.starts_with("tok.") && !name.ends_with(".cost") && !name.ends_with(".reason") {
                *stored.entry(name.clone()).or_default() += tokens_of(v, interval);
            }
        }
        for (name, _, v) in &new {
            if name.starts_with("tok.") && !name.ends_with(".cost") && !name.ends_with(".reason") {
                *fresh.entry(name.clone()).or_default() += tokens_of(v, interval);
            }
        }
        for i in 0..slots as i64 {
            raw_minutes.insert((cs + i * interval as i64).div_euclid(60));
        }
        if !apply {
            continue;
        }
        backup(root, &bdir, tiers.raw.name, cs)?;
        let mut w = ChunkWriter::new(store::Kind::Raw, cs, interval, slots as u32);
        let new_names: HashSet<&str> = new.iter().map(|(n, ..)| n.as_str()).collect();
        for (name, scale, v) in &series {
            if !new_names.contains(name.as_str()) {
                w.add_series(&mut scratch, name, *scale, &[v])?;
            }
        }
        for (name, scale, v) in &new {
            w.add_series(&mut scratch, name, *scale, &[v])?;
        }
        sys::write_atomic(&raw_dir, &store::chunk_name(cs), &w.finish())?;
        // its 1m and 15m buckets, as the seal did
        let raws: Vec<RawSeries> = new.iter().map(|(n, s, v)| RawSeries { name: n, scale: *s, vals: v }).collect();
        for tier in tiers.rollups() {
            backup(root, &bdir, tier.name, tier.chunk_start(cs))?;
            store::rollup_into(&mut scratch, root, &tier, cs, interval, &raws)?;
        }
        rewritten += 1;
    }
    println!("{:<28} {:>14} {:>14}", "tokens in raw chunks", "stored", "from logs");
    let names: std::collections::BTreeSet<&String> = stored.keys().chain(fresh.keys()).collect();
    for name in names {
        println!("{:<28} {:>14.0} {:>14.0}", name, stored.get(name).copied().unwrap_or(0.0), fresh.get(name).copied().unwrap_or(0.0));
    }
    // hours without a raw chunk: the rollups get the per-minute values
    let mut gap_hours = 0;
    let mut h = start.div_euclid(3600) * 3600;
    while !days_only && h < end {
        let (a, b) = (h.max(start), (h + 3600).min(end));
        h += 3600;
        if raw_minutes.contains(&a.div_euclid(60)) {
            continue;
        }
        gap_hours += 1;
        if !apply {
            continue;
        }
        let slots = ((b - a) / 60) as usize;
        let old = rollup_old(root, &tiers.m1, a, slots);
        let new = window(&mm, a, 60, slots, &old);
        let raws: Vec<RawSeries> = new.iter().map(|(n, s, v)| RawSeries { name: n, scale: *s, vals: v }).collect();
        for tier in tiers.rollups() {
            backup(root, &bdir, tier.name, tier.chunk_start(a))?;
            store::rollup_into(&mut scratch, root, &tier, a, 60, &raws)?;
        }
    }
    // per-day rows stored without a cost that the recount can price (a
    // newer parser reads the cost from the log), in the state file (the
    // last days) and the days file (older ones)
    let mut stored_oldest: Option<String> = None;
    for name in [super::STATE_FILE, super::DAYS_FILE] {
        let path = sdir.join(name);
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        if let Some(((d, ..), _)) = super::parse_state(&text).days.first_key_value()
            && stored_oldest.as_ref().is_none_or(|o| d < o)
        {
            stored_oldest = Some(d.clone());
        }
        let (fixed, n, usd) = fill_day_costs(&text, &tr.days);
        if n == 0 {
            continue;
        }
        if apply {
            sys::mkdirp(&bdir)?;
            std::fs::copy(&path, bdir.join(format!("agents-{name}")))?;
            sys::write_atomic(&adir, name, fixed.as_bytes())?;
            println!("priced {n} per-day rows that had no cost ({name}): ${usd:.2}");
        } else {
            println!("{n} per-day rows without a cost would be priced ({name}): ${usd:.2}");
        }
    }
    drop(dry_copy);
    // days before the oldest one kept (before tracking began, or dropped
    // by an older default retention): from the logs that are still there
    let older: Vec<(&super::DayKey, &super::DayRow)> = tr.days.iter().filter(|((d, ..), _)| stored_oldest.as_ref().is_none_or(|o| d < o)).collect();
    if !older.is_empty() {
        let (first, last) = (&older[0].0.0, &older[older.len() - 1].0.0);
        let usd: f64 = older.iter().filter_map(|(_, r)| r.u.cost).sum();
        if apply {
            let path = adir.join(super::DAYS_FILE);
            let mut days = std::fs::read_to_string(&path).map(|t| super::parse_state(&t).days).unwrap_or_default();
            if path.exists() {
                sys::mkdirp(&bdir)?;
                std::fs::copy(&path, bdir.join("agents-days-before-older"))?;
            }
            for (k, r) in &older {
                days.insert((*k).clone(), (*r).clone());
            }
            let mut s = super::header();
            super::write_day_rows(&mut s, days.iter());
            sys::mkdirp(&adir)?;
            sys::write_atomic(&adir, super::DAYS_FILE, s.as_bytes())?;
            println!("added {} per-day rows from {first} to {last}, before the oldest kept: ${usd:.2}", older.len());
        } else {
            println!("{} per-day rows from {first} to {last} (before the oldest kept) would be added: ${usd:.2}", older.len());
        }
    }
    if days_only {
        println!("token series left as they are (--days-only)");
    } else if apply {
        println!("rewrote {rewritten} raw chunks and backfilled {gap_hours} hours without one; originals in {}", bdir.display());
    } else {
        println!("{} raw chunks and {gap_hours} hours without one would be rewritten (dry run: --apply writes, with the daemon stopped)", raw_starts.len());
    }
    Ok(())
}

/// The state file's text with the cost of each `D` row that has none (`-`)
/// taken from the same row of `days` when that one has a cost. Every other
/// line is kept byte for byte. Returns the text, rows priced, their total.
fn fill_day_costs(text: &str, days: &BTreeMap<super::DayKey, super::DayRow>) -> (String, usize, f64) {
    let unq = |f: &str| crate::json::parse(f).ok().and_then(|v| v.as_str().map(str::to_string));
    let (mut out, mut n, mut usd) = (String::with_capacity(text.len()), 0, 0.0);
    for line in text.split_inclusive('\n') {
        let f: Vec<&str> = line.trim_end_matches('\n').split('\t').collect();
        if f.len() >= 14
            && f[0] == "D"
            && f[10] == "-"
            && let (Some(kind), Some(model), Some(repo)) = (Kind::from_name(f[2]), unq(f[3]), unq(f[4]))
            && let Some(c) = days.get(&(f[1].to_string(), kind, model, repo)).and_then(|r| r.u.cost)
        {
            let mut g = f.clone();
            let cs = c.to_string();
            g[10] = &cs;
            out.push_str(&g.join("\t"));
            out.push('\n');
            n += 1;
            usd += c;
            continue;
        }
        out.push_str(line);
    }
    (out, n, usd)
}

/// The agent series stored in the 1m tier over [a, a + 60 * slots) (their
/// averages), for kinds the logs say nothing about.
fn rollup_old(root: &Path, m1: &Tier, a: i64, slots: usize) -> HashMap<String, (u32, Vec<i64>)> {
    let mut out = HashMap::new();
    let dir: PathBuf = store::tier_dir(root, m1.name);
    let cs = m1.chunk_start(a);
    let Ok(data) = store::read_chunk(&dir, cs) else { return out };
    let Ok(mut r) = ChunkReader::open(&data) else { return out };
    let cslots = r.slots as usize;
    let off = ((a - cs) / m1.interval as i64) as usize;
    let mut cols = vec![0i64; 4 * cslots];
    let mut u = Vec::new();
    while let Ok(Some(e)) = r.next_entry() {
        if !managed(&e.name) || store::decode_entry(&e, &mut cols, cslots, &mut u).is_err() {
            continue;
        }
        // columns: n, min, avg, max; an empty bucket (n = 0) is missing
        let (ns, avg) = (&cols[..cslots], &cols[2 * cslots..3 * cslots]);
        let v: Vec<i64> = (0..slots).map(|i| off + i).map(|b| if b < cslots && ns[b] > 0 { avg[b] } else { MISSING }).collect();
        out.insert(e.name.into_owned(), (e.scale, v));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_rows_without_a_cost_take_the_recounts() {
        let mut days = BTreeMap::new();
        let row = |c: Option<f64>| super::super::DayRow { u: Usage { inp: 5, cost: c, ..Usage::default() }, ..Default::default() };
        days.insert(("2026-12-08".to_string(), Kind::Copilot, "m-x".to_string(), "/r".to_string()), row(Some(0.25)));
        days.insert(("2026-12-09".to_string(), Kind::Copilot, "m-x".to_string(), "/r".to_string()), row(None));
        let text = "bedside-agents 1\n\
D\t2026-12-08\tcopilot\t\"m-x\"\t\"/r\"\t5\t0\t0\t0\t0\t-\t1\t1\t2\n\
D\t2026-12-09\tcopilot\t\"m-x\"\t\"/r\"\t5\t0\t0\t0\t0\t-\t1\t1\t2\n\
D\t2026-12-08\tclaude\t\"m-x\"\t\"/r\"\t5\t0\t0\t0\t0\t1.5\t1\t1\t2\n\
F\tweird line kept\n";
        let (out, n, usd) = fill_day_costs(text, &days);
        assert_eq!((n, usd), (1, 0.25));
        assert_eq!(out, text.replacen("\t-\t1\t1\t2", "\t0.25\t1\t1\t2", 1), "only the priced row changes");
    }

    fn cap(kind: Kind, ts: i64, inp: u64, cost: Option<f64>, file: usize, sub: bool) -> Captured {
        Captured { kind, ts, u: Usage { inp, cost, ..Usage::default() }, file, sub }
    }

    #[test]
    fn minutes_sum_tokens_cost_rate_and_sessions() {
        let s = vec!["a".to_string(), "b".to_string(), "a-sub".to_string()];
        let caps = [
            cap(Kind::Claude, 1000 * 60 + 5, 10, Some(0.5), 0, false),
            cap(Kind::Claude, 1000 * 60 + 50, 5, None, 2, true),
            cap(Kind::Claude, 1002 * 60, 7, None, 1, false),
            cap(Kind::Pi, 1009 * 60, 1, None, 1, false),
            cap(Kind::Claude, 999 * 60, 100, None, 0, false), // before the range
        ];
        let mm = build(&caps, &s, 1000 * 60, 10);
        let c = &mm.tok[&Kind::Claude];
        assert_eq!(&c[0][..3], &[15, 0, 7]);
        assert_eq!(c[5][0], 30_000, "USD 0.5 in a minute = 30 USD/h at scale 1000");
        assert!(mm.cost.contains(&Kind::Claude) && !mm.cost.contains(&Kind::Pi));
        // a: minutes 0-4; b: minutes 2-6; the subagent is no session
        assert_eq!(mm.ses[&Kind::Claude], vec![1, 1, 2, 2, 2, 1, 1, 0, 0, 0]);
        assert_eq!(mm.ses[&Kind::Pi][9], 1);
        // a raw window of 2 s slots: each slot holds its minute's value;
        // codex has no logs: its stored series stays and counts in the total
        let mut old = HashMap::new();
        old.insert("tok.codex.in".to_string(), (1, vec![3i64; 90]));
        let w = window(&mm, 1000 * 60, 2, 90, &old);
        let get = |n: &str| w.iter().find(|(x, ..)| x == n).map(|(_, _, v)| v.clone()).unwrap();
        assert_eq!(get("tok.claude.in")[0], 15);
        assert_eq!(get("tok.claude.in")[30], 0);
        assert_eq!(get("tok.in")[0], 18);
        assert!(!w.iter().any(|(n, ..)| n == "tok.codex.in"), "untouched series are not rewritten");
        assert!(!w.iter().any(|(n, ..)| n == "tok.pi.cost"), "no cost series without a cost");
        assert!(managed("tok.claude.in") && managed("ses") && !managed("cpu") && !managed("tok_x"));
    }

    /// Token sums saturate: counts from logs past i64::MAX (or many large
    /// ones in a minute), and stored series near it, overflowed (an abort
    /// in release builds, which check overflow).
    #[test]
    fn huge_counts_saturate() {
        let s = vec!["a".to_string()];
        let caps = [
            cap(Kind::Claude, 1000 * 60, u64::MAX, None, 0, false),
            cap(Kind::Claude, 1000 * 60 + 1, 1, None, 0, false),
            cap(Kind::Pi, 1000 * 60, 1 << 62, None, 0, false),
            cap(Kind::Pi, 1000 * 60 + 2, 1 << 62, None, 0, false),
        ];
        let mm = build(&caps, &s, 1000 * 60, 2);
        assert_eq!(mm.tok[&Kind::Claude][0][0], i64::MAX);
        assert_eq!(mm.tok[&Kind::Pi][0][0], i64::MAX);
        let mut old = HashMap::new();
        old.insert("tok.codex.in".to_string(), (1, vec![i64::MAX - 1; 60]));
        old.insert("tok.codex.out".to_string(), (1, vec![i64::MAX; 60]));
        old.insert("tok.codex.cost".to_string(), (1, vec![i64::MAX; 60]));
        old.insert("ses.codex".to_string(), (1, vec![i64::MAX; 60]));
        let w = window(&mm, 1000 * 60, 2, 60, &old);
        let get = |n: &str| w.iter().find(|(x, ..)| x == n).map(|(_, _, v)| v.clone()).unwrap();
        assert_eq!(get("tok.in")[0], i64::MAX);
        assert_eq!(get("tok.out")[0], i64::MAX);
        assert_eq!(get("tok.cost")[0], i64::MAX);
        assert_eq!(get("ses")[0], i64::MAX);
    }
}
