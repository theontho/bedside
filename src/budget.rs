//! Size budgets (`[budget]` in the config) on top of time retention, and the
//! disk-use figures `bedside status`, the daemon's info and the TUI's storage
//! page show. Everything here stats files; nothing is decoded.
//!
//! Four categories hold files that can be trimmed: the `raw`, `1m` and `15m`
//! tiers (`<tier>/<start>.vch`) and `jobs` (`jobs/<day>.vjs` and
//! `jobs/YYYY-MM.jsonl`). A category over its own budget loses its oldest
//! whole files until it fits. Then, while the four together are over `total`,
//! the file deleted is the oldest deletable file of the category whose
//! oldest file is furthest through that category's retention: the largest
//! `(now - file start) / retention`, ties to the earlier category in
//! raw, 1m, 15m, jobs order. Every category so loses about the same share of
//! its configured history. Never deleted: the newest file of each kind (the
//! last sealed raw hour; the newest 1m day, 15m week, .vjs day and .jsonl
//! month) and any file whose span reaches now (today's day, this week, this
//! month). The open raw hour (the WAL), `jobs/live.state` and `agents/` are
//! not counted and never touched.
use crate::store::{self, Tiers};
use crate::sys;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The trimmable categories, in tie-break order.
pub const NAMES: [&str; 4] = ["raw", "1m", "15m", "jobs"];

/// Byte limits: one per category (NAMES order) and one for all of them.
/// None = unlimited (the default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Budgets {
    pub cat: [Option<u64>; 4],
    pub total: Option<u64>,
}

impl Budgets {
    pub fn any(&self) -> bool {
        self.total.is_some() || self.cat.iter().any(Option::is_some)
    }
    /// The limit for a `[budget]` key ("raw", "1m", "15m", "jobs", "total").
    pub fn slot(&mut self, key: &str) -> Option<&mut Option<u64>> {
        match key {
            "total" => Some(&mut self.total),
            k => NAMES.iter().position(|n| *n == k).map(|i| &mut self.cat[i]),
        }
    }
}

/// Upper bound on a budget: far beyond any disk, and small enough that sums
/// of five of them cannot overflow.
pub const MAX_BUDGET: u64 = 1 << 60;

/// A `[budget]` value: "500MB", "2G", "800k", "1.5 GiB", a bare number in
/// MB, or "off" / "none" for no limit. Units are binary (k = 1024 bytes,
/// M = 1024 k, ...), "b" is bytes. Err for anything else, a negative or
/// non-finite number, or more than 2^60 bytes.
pub fn parse_size(v: &str) -> Result<Option<u64>, String> {
    let s = v.trim();
    let bad = || format!("bad size '{v}' (want e.g. 500MB, 2G, 800k, or off)");
    if matches!(s.to_ascii_lowercase().as_str(), "off" | "none" | "unlimited") {
        return Ok(None);
    }
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = (&s[..split], s[split..].trim());
    if num.is_empty() || num.starts_with('.') && num.len() == 1 {
        return Err(bad());
    }
    let n: f64 = num.parse().map_err(|_| bad())?;
    let mult: f64 = match unit.to_ascii_lowercase().as_str() {
        "" | "m" | "mb" | "mib" => (1u64 << 20) as f64,
        "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "g" | "gb" | "gib" => (1u64 << 30) as f64,
        "t" | "tb" | "tib" => (1u64 << 40) as f64,
        _ => return Err(bad()),
    };
    let bytes = n * mult;
    if !bytes.is_finite() || bytes < 0.0 || bytes > MAX_BUDGET as f64 {
        return Err(bad());
    }
    Ok(Some(bytes.round() as u64))
}

/// A budget as it is written back to the config: "500M", "2G", "800k",
/// or the byte count when it is not a whole number of KiB.
pub fn fmt_size(b: u64) -> String {
    for (shift, u) in [(40, "T"), (30, "G"), (20, "M"), (10, "k")] {
        if b >= 1 << shift && b.is_multiple_of(1 << shift) {
            return format!("{}{u}", b >> shift);
        }
    }
    format!("{b}b")
}

// ---------------------------------------------------------------- files

#[derive(Clone, Debug)]
pub struct DataFile {
    pub name: String,
    /// span covered, Unix seconds [start, end)
    pub start: i64,
    pub end: i64,
    pub size: u64,
    /// never deleted by a budget (see the module comment)
    pub keep: bool,
}

/// One category's files, oldest first.
#[derive(Clone, Debug)]
pub struct Cat {
    pub name: &'static str,
    pub dir: PathBuf,
    /// seconds a file normally covers (raw 1 h, 1m a day, 15m a week, jobs a day)
    pub span: i64,
    pub retention: i64,
    pub files: Vec<DataFile>,
}

impl Cat {
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

/// Mark the newest file of each kind (`kind` gives a key per file) and
/// every file that reaches past `now` as kept.
fn mark_keep(files: &mut [DataFile], now: i64, kind: impl Fn(&str) -> u8) {
    let mut seen = Vec::new();
    for f in files.iter_mut().rev() {
        let k = kind(&f.name);
        if !seen.contains(&k) {
            seen.push(k);
            f.keep = true;
        }
        if f.end > now {
            f.keep = true;
        }
    }
}

fn tier_cat(root: &Path, t: &store::Tier, now: i64) -> Cat {
    let dir = store::tier_dir(root, t.name);
    let span = t.chunk_secs as i64;
    let mut files: Vec<DataFile> = store::list_chunks(&dir)
        .into_iter()
        .map(|s| {
            let name = store::chunk_name(s);
            let size = sys::file_size(dir.join(&name)).unwrap_or(0);
            DataFile { name, start: s, end: s.saturating_add(span), size, keep: false }
        })
        .collect();
    mark_keep(&mut files, now, |_| 0);
    Cat { name: t.name, dir, span, retention: t.retention, files }
}

/// Start and end of the UTC month named "YYYY-MM.jsonl".
fn month_span(name: &str) -> Option<(i64, i64)> {
    if name.len() != 13 || !name.ends_with(".jsonl") || name.as_bytes()[4] != b'-' {
        return None;
    }
    let (y, m) = (name[0..4].parse::<i64>().ok()?, name[5..7].parse::<i64>().ok()?);
    if !(1..=12).contains(&m) {
        return None;
    }
    let start = crate::agents::parse::days_from_civil(y, m, 1) * 86400;
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    Some((start, crate::agents::parse::days_from_civil(ny, nm, 1) * 86400))
}

fn jobs_cat(root: &Path, retention: i64, now: i64) -> Cat {
    let dir = root.join("jobs");
    let mut files = Vec::new();
    for name in sys::list_dir(&dir) {
        let span = if let Some(stem) = name.strip_suffix(".vjs") {
            match stem.parse::<i64>() {
                Ok(d) if sys::sane_time(d) => (d, d + 86400),
                _ => continue,
            }
        } else if let Some(s) = month_span(&name) {
            s
        } else {
            continue; // live.state and anything else
        };
        let size = sys::file_size(dir.join(&name)).unwrap_or(0);
        files.push(DataFile { name, start: span.0, end: span.1, size, keep: false });
    }
    files.sort_by(|a, b| (a.start, &a.name).cmp(&(b.start, &b.name)));
    mark_keep(&mut files, now, |n| u8::from(n.ends_with(".jsonl")));
    Cat { name: "jobs", dir, span: 86400, retention, files }
}

/// The four categories as they are on disk now.
pub fn scan(root: &Path, tiers: &Tiers, jobs_retention: i64, now: i64) -> [Cat; 4] {
    [tier_cat(root, &tiers.raw, now), tier_cat(root, &tiers.m1, now), tier_cat(root, &tiers.m15, now), jobs_cat(root, jobs_retention, now)]
}

// ---------------------------------------------------------------- enforcement

/// What a budget pass deleted, per category.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trimmed {
    pub files: [usize; 4],
    pub bytes: [u64; 4],
}

impl Trimmed {
    pub fn count(&self) -> usize {
        self.files.iter().sum()
    }
    /// "deleted 12 files (40.0 MiB): raw 10, jobs 2"
    pub fn describe(&self) -> String {
        let mut s = format!("deleted {} files ({}):", self.count(), sys::human_bytes(self.bytes.iter().sum::<u64>() as f64));
        for (i, n) in self.files.iter().enumerate().filter(|(_, n)| **n > 0) {
            let _ = write!(s, " {} {n},", NAMES[i]);
        }
        s.pop();
        s
    }
}

/// The index of the oldest file `cats[c]` may still lose, from `from[c]` on.
fn next_deletable(cat: &Cat, from: &mut usize) -> Option<usize> {
    while *from < cat.files.len() && cat.files[*from].keep {
        *from += 1;
    }
    (*from < cat.files.len()).then_some(*from)
}

/// Delete whole files until every category fits its budget and all of them
/// fit `total` (rule in the module comment). Run after time retention.
pub fn enforce(root: &Path, tiers: &Tiers, jobs_retention: i64, b: &Budgets, now: i64) -> Trimmed {
    let mut out = Trimmed::default();
    if !b.any() {
        return out;
    }
    let cats = scan(root, tiers, jobs_retention, now);
    plan(&cats, b, now, |c, f| {
        let file = &cats[c].files[f];
        // a file already gone (time retention racing us) still counts as freed
        match std::fs::remove_file(cats[c].dir.join(&file.name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return,
        }
        out.files[c] += 1;
        out.bytes[c] += file.size;
    });
    out
}

/// The budget rule over `cats` without touching disk: calls `del(category,
/// file index)` for each file to delete, in order.
pub fn plan(cats: &[Cat; 4], b: &Budgets, now: i64, mut del: impl FnMut(usize, usize)) {
    let mut used: [u64; 4] = std::array::from_fn(|c| cats[c].bytes());
    let mut next = [0usize; 4];
    for c in 0..4 {
        let Some(limit) = b.cat[c] else { continue };
        while used[c] > limit {
            let Some(f) = next_deletable(&cats[c], &mut next[c]) else { break };
            del(c, f);
            used[c] -= cats[c].files[f].size;
            next[c] += 1;
        }
    }
    let Some(limit) = b.total else { return };
    while used.iter().sum::<u64>() > limit {
        let mut best: Option<(usize, usize, f64)> = None;
        for c in 0..4 {
            let Some(f) = next_deletable(&cats[c], &mut next[c]) else { continue };
            let age = now.saturating_sub(cats[c].files[f].start) as f64;
            let frac = age / cats[c].retention.max(1) as f64;
            if best.is_none_or(|(_, _, bf)| frac > bf) {
                best = Some((c, f, frac));
            }
        }
        let Some((c, f, _)) = best else { break };
        del(c, f);
        used[c] -= cats[c].files[f].size;
        next[c] += 1;
    }
}

// ---------------------------------------------------------------- usage and projection

/// One category's disk use and growth.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub files: usize,
    pub bytes: u64,
    pub oldest: i64,
    /// bytes per day from the recent complete files (None: none yet)
    pub per_day: Option<f64>,
    pub retention: i64,
    pub budget: Option<u64>,
}

impl Usage {
    /// Size at the configured retention when growth stays at `per_day`.
    pub fn steady(&self) -> Option<f64> {
        self.per_day.map(|d| d * self.retention as f64 / 86400.0)
    }
    /// Days of history the budget holds at `per_day`.
    pub fn holds_days(&self) -> Option<f64> {
        match (self.budget, self.per_day) {
            (Some(b), Some(d)) if d > 0.0 => Some(b as f64 / d),
            _ => None,
        }
    }
}

/// Bytes per day of `cat` measured from the recent complete files: for the
/// tiers the mean of up to a week's worth of whole chunks (at least 4),
/// leaving out the oldest file (it is usually partial); for jobs the .vjs
/// bytes of the last (up to) 7 whole days over those days, plus the
/// .jsonl summaries spread over the days since their first month began.
fn per_day(cat: &Cat, now: i64) -> Option<f64> {
    if cat.name != "jobs" {
        let want = ((7 * 86400) / cat.span).max(4) as usize;
        let full: Vec<u64> = cat.files.iter().skip(1).filter(|f| f.end <= now).rev().take(want).map(|f| f.size).collect();
        if full.is_empty() {
            return None;
        }
        return Some(full.iter().sum::<u64>() as f64 / full.len() as f64 * 86400.0 / cat.span as f64);
    }
    let today = now - now.rem_euclid(86400);
    let vjs: Vec<&DataFile> = cat.files.iter().filter(|f| f.name.ends_with(".vjs")).collect();
    let jsonl: Vec<&DataFile> = cat.files.iter().filter(|f| f.name.ends_with(".jsonl")).collect();
    let mut rate = None;
    if let Some(first) = vjs.first() {
        let days = ((today - first.start) / 86400).clamp(0, 7);
        if days > 0 {
            let from = today - days * 86400;
            let b: u64 = vjs.iter().filter(|f| f.start >= from && f.end <= today).map(|f| f.size).sum();
            rate = Some(b as f64 / days as f64);
        }
    }
    if let Some(first) = jsonl.first() {
        let days = ((now - first.start) as f64 / 86400.0).max(1.0);
        let b: u64 = jsonl.iter().map(|f| f.size).sum();
        rate = Some(rate.unwrap_or(0.0) + b as f64 / days);
    }
    rate
}

/// Use of the four categories, then the total (its `retention` is unused).
pub fn usage(root: &Path, tiers: &Tiers, jobs_retention: i64, b: &Budgets, now: i64) -> [Usage; 5] {
    let cats = scan(root, tiers, jobs_retention, now);
    let mut u: [Usage; 5] = Default::default();
    for (i, c) in cats.iter().enumerate() {
        u[i] = Usage {
            files: c.files.len(),
            bytes: c.bytes(),
            oldest: c.files.iter().map(|f| f.start).min().unwrap_or(0),
            per_day: per_day(c, now),
            retention: c.retention,
            budget: b.cat[i],
        };
    }
    let t = &mut u[4].clone();
    for c in &u[..4] {
        t.files += c.files;
        t.bytes += c.bytes;
        if c.per_day.is_some() {
            t.per_day = Some(t.per_day.unwrap_or(0.0) + c.per_day.unwrap_or(0.0));
        }
    }
    t.budget = b.total;
    u[4] = *t;
    u
}

/// The sum of each category's steady size (None until one is known).
pub fn total_steady(u: &[Usage; 5]) -> Option<f64> {
    let known: Vec<f64> = u[..4].iter().filter_map(Usage::steady).collect();
    (!known.is_empty()).then(|| known.iter().sum())
}

fn days(secs: i64) -> String {
    format!("{} d", secs.div_euclid(86400))
}

/// "raw 9.4 MiB, ~2.3 MiB/day, 30 d → ~69.0 MiB steady; budget 50.0 MiB holds ~21 d".
/// `name` is padded to 5 columns; `i` is 0..4 for a category, 4 for the total.
pub fn projection_line(name: &str, u: &Usage, steady_total: Option<f64>) -> String {
    let mut s = format!("{name:<5} {}", sys::human_bytes(u.bytes as f64));
    let steady = if name == "total" { steady_total } else { u.steady() };
    match u.per_day {
        Some(d) if name == "total" => {
            let _ = write!(s, ", ~{}/day", sys::human_bytes(d));
        }
        Some(d) => {
            let _ = write!(s, ", ~{}/day, {}", sys::human_bytes(d), days(u.retention));
        }
        None if name != "total" => {
            let _ = write!(s, ", {} retention (no complete files yet)", days(u.retention));
        }
        None => {}
    }
    if let Some(st) = steady {
        let _ = write!(s, " → ~{} steady", sys::human_bytes(st));
    }
    match u.budget {
        None => s.push_str("; no budget"),
        Some(b) => {
            let _ = write!(s, "; budget {}", sys::human_bytes(b as f64));
            if name == "total" {
                if let Some(st) = steady {
                    s.push_str(if st <= b as f64 { ", fits" } else { ", oldest data trimmed proportionally" });
                }
            } else if let Some(h) = u.holds_days() {
                if h * 86400.0 >= u.retention as f64 {
                    s.push_str(", fits the retention");
                } else {
                    let _ = write!(s, " holds ~{} d", h.floor() as i64);
                }
            }
        }
    }
    s
}

// ---------------------------------------------------------------- info lines

/// `store.<cat>=bytes,per_day,retention_s,budget,files` lines (budget and
/// per_day empty when none) for the daemon's info answer; the total is
/// `store.total=bytes,per_day,,budget,files`.
pub fn info_lines(u: &[Usage; 5], out: &mut String) {
    for (i, x) in u.iter().enumerate() {
        let name = if i == 4 { "total" } else { NAMES[i] };
        let pd = x.per_day.map(|d| format!("{}", d.round() as u64)).unwrap_or_default();
        let ret = if i == 4 { String::new() } else { x.retention.to_string() };
        let b = x.budget.map(|b| b.to_string()).unwrap_or_default();
        let _ = writeln!(out, "store.{name}={},{pd},{ret},{b},{}", x.bytes, x.files);
    }
}

/// One `store.<cat>` value back into a Usage (oldest is not sent).
pub fn parse_info(v: &str) -> Option<Usage> {
    let mut f = v.split(',');
    let bytes = f.next()?.parse().ok()?;
    let opt = |s: Option<&str>| s.filter(|s| !s.is_empty()).and_then(|s| s.parse::<u64>().ok());
    let per_day = opt(f.next()).map(|d| d as f64);
    let retention = opt(f.next()).unwrap_or(0) as i64;
    let budget = opt(f.next());
    let files = opt(f.next()).unwrap_or(0) as usize;
    Some(Usage { files, bytes, oldest: 0, per_day, retention, budget })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    const DAY: i64 = 86400;
    /// A Monday 00:00 UTC, so the 15m week chunks line up with it.
    const NOW0: i64 = 1_796_601_600;

    fn put(root: &Path, sub: &str, name: &str, size: usize) {
        let d = root.join(sub);
        sys::mkdirp(&d).unwrap();
        std::fs::write(d.join(name), vec![0u8; size]).unwrap();
    }

    fn names(root: &Path, sub: &str) -> Vec<String> {
        let mut v = sys::list_dir(root.join(sub));
        v.sort();
        v
    }

    #[test]
    fn sizes_parse_and_reject_nonsense() {
        let ok = |v: &str| parse_size(v).unwrap();
        assert_eq!(ok("500MB"), Some(500 << 20));
        assert_eq!(ok("500"), Some(500 << 20));
        assert_eq!(ok("2G"), Some(2 << 30));
        assert_eq!(ok("2 GiB"), Some(2 << 30));
        assert_eq!(ok("800k"), Some(800 << 10));
        assert_eq!(ok("1.5g"), Some(3 << 29));
        assert_eq!(ok("4096b"), Some(4096));
        assert_eq!(ok("0"), Some(0));
        assert_eq!(ok("off"), None);
        assert_eq!(ok("None"), None);
        for bad in ["", "lots", "-5M", "5Q", "1e3", "inf", "nan", ".", "1..2G", "999999999999T", "18446744073709551616"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        assert!(parse_size("1048576T").is_ok() && parse_size("1048577T").is_err(), "2^60 is the most");
        assert_eq!(fmt_size(500 << 20), "500M");
        assert_eq!(fmt_size(2 << 30), "2G");
        assert_eq!(fmt_size(800 << 10), "800k");
        assert_eq!(fmt_size(1000), "1000b");
        for b in [1u64 << 20, 3 << 29, 4096, 1000, 0] {
            assert_eq!(parse_size(&fmt_size(b)).unwrap(), Some(b), "{b}");
        }
    }

    /// raw: hourly files of 100 B over 3 days; the per-category budget
    /// keeps the newest hours, and never the open hour's predecessor.
    #[test]
    fn a_category_over_budget_loses_its_oldest_files() {
        let root = TmpDir::new("budget-cat");
        let r = &root.0;
        let tiers = Tiers::default();
        let now = NOW0 + 1800;
        for h in 0..72 {
            put(r, "raw", &store::chunk_name(NOW0 - 72 * 3600 + h * 3600), 100);
        }
        put(r, "1m", &store::chunk_name(NOW0 - DAY), 5000);
        let b = Budgets { cat: [Some(1000), None, None, None], total: None };
        let t = enforce(r, &tiers, 180 * DAY, &b, now);
        assert_eq!(t.files, [62, 0, 0, 0]);
        assert_eq!(t.bytes[0], 6200);
        let left = store::list_chunks(&r.join("raw"));
        assert_eq!(left.len(), 10);
        assert_eq!(*left.last().unwrap(), NOW0 - 3600, "the newest hour stays");
        assert_eq!(names(r, "1m").len(), 1, "other categories untouched");
        assert!(t.describe().starts_with("deleted 62 files (6.1 KiB): raw 62"), "{}", t.describe());
        // within budget: nothing more
        assert_eq!(enforce(r, &tiers, 180 * DAY, &b, now).count(), 0);
        // no budget: nothing at all
        assert_eq!(enforce(r, &tiers, 180 * DAY, &Budgets::default(), now).count(), 0);
    }

    /// A budget of 0 deletes everything but the newest and current files.
    #[test]
    fn the_current_files_are_never_deleted() {
        let root = TmpDir::new("budget-keep");
        let r = &root.0;
        let tiers = Tiers::default();
        let now = NOW0 + 3 * DAY + 600;
        for h in 0..5 {
            put(r, "raw", &store::chunk_name(now - now.rem_euclid(3600) - (5 - h) * 3600), 10);
        }
        for d in 0..4 {
            put(r, "1m", &store::chunk_name(NOW0 + d * DAY), 10); // the last is today
        }
        put(r, "15m", &store::chunk_name(NOW0 - 7 * DAY), 10);
        put(r, "15m", &store::chunk_name(NOW0), 10); // this week
        for d in 0..4 {
            put(r, "jobs", &format!("{}.vjs", NOW0 + d * DAY), 10); // the last is today
        }
        put(r, "jobs", "2026-11.jsonl", 10);
        put(r, "jobs", "2026-12.jsonl", 10); // this month (NOW0 is 2026-12-07)
        put(r, "jobs", "live.state", 10);
        let b = Budgets { cat: [Some(0); 4], total: Some(0) };
        let t = enforce(r, &tiers, 180 * DAY, &b, now);
        assert_eq!(t.files, [4, 3, 1, 4]);
        assert_eq!(store::list_chunks(&r.join("raw")), vec![now - now.rem_euclid(3600) - 3600]);
        assert_eq!(store::list_chunks(&r.join("1m")), vec![NOW0 + 3 * DAY]);
        assert_eq!(store::list_chunks(&r.join("15m")), vec![NOW0]);
        assert_eq!(names(r, "jobs"), vec![format!("{}.vjs", NOW0 + 3 * DAY), "2026-12.jsonl".into(), "live.state".into()]);
        assert_eq!(enforce(r, &tiers, 180 * DAY, &b, now).count(), 0, "stable");
    }

    /// `total`: the file deleted next is the oldest one of the category
    /// furthest through its own retention.
    #[test]
    fn total_trims_the_category_furthest_through_its_retention() {
        let mut tiers = Tiers::default();
        tiers.raw.retention = 10 * DAY;
        tiers.m1.retention = 100 * DAY;
        tiers.m15.retention = 1000 * DAY;
        let now = NOW0;
        let file = |start: i64, size: u64| DataFile { name: String::new(), start, end: start + 1, size, keep: false };
        let cat = |name: &'static str, retention: i64, files: Vec<DataFile>| Cat { name, dir: PathBuf::new(), span: DAY, retention, files };
        let mut keep = file(now, 1);
        keep.keep = true;
        let cats = [
            // raw: 5 of 10 days old (0.5), then 2 d (0.2)
            cat("raw", tiers.raw.retention, vec![file(now - 5 * DAY, 100), file(now - 2 * DAY, 100), keep.clone()]),
            // 1m: 60 of 100 (0.6), then 30 (0.3)
            cat("1m", tiers.m1.retention, vec![file(now - 60 * DAY, 100), file(now - 30 * DAY, 100), keep.clone()]),
            // 15m: 400 of 1000 (0.4)
            cat("15m", tiers.m15.retention, vec![file(now - 400 * DAY, 100), keep.clone()]),
            // jobs: 90 of 180 (0.5): ties with raw, raw goes first
            cat("jobs", 180 * DAY, vec![file(now - 90 * DAY, 100), keep.clone()]),
        ];
        let mut order = Vec::new();
        plan(&cats, &Budgets { cat: [None; 4], total: Some(4) }, now, |c, f| order.push((NAMES[c], f)));
        assert_eq!(order, [("1m", 0), ("raw", 0), ("jobs", 0), ("15m", 0), ("1m", 1), ("raw", 1)]);
        // stops as soon as it fits
        order.clear();
        plan(&cats, &Budgets { cat: [None; 4], total: Some(503) }, now, |c, f| order.push((NAMES[c], f)));
        assert_eq!(order, [("1m", 0), ("raw", 0)]);
        // a category budget first, then the total
        order.clear();
        plan(&cats, &Budgets { cat: [None, None, Some(1), None], total: Some(404) }, now, |c, f| order.push((NAMES[c], f)));
        assert_eq!(order, [("15m", 0), ("1m", 0)]);
    }

    #[test]
    fn usage_and_projection() {
        let root = TmpDir::new("budget-usage");
        let r = &root.0;
        let tiers = Tiers::default();
        let now = NOW0 + 3 * DAY + 600;
        // raw: 72 whole hours of 1000 B after a partial first hour
        put(r, "raw", &store::chunk_name(NOW0 - 3600), 10);
        for h in 0..72 {
            put(r, "raw", &store::chunk_name(NOW0 + h * 3600), 1000);
        }
        // jobs: two days with files out of the last three, and a summary
        put(r, "jobs", &format!("{}.vjs", NOW0), 3000);
        put(r, "jobs", &format!("{}.vjs", NOW0 + 2 * DAY), 3000);
        put(r, "jobs", &format!("{}.vjs", NOW0 + 3 * DAY), 999); // today: not measured
        let b = Budgets { cat: [Some(10 << 20), None, None, None], total: Some(1 << 30) };
        let u = usage(r, &tiers, 180 * DAY, &b, now);
        assert_eq!((u[0].files, u[0].bytes), (73, 72_010));
        assert_eq!(u[0].per_day, Some(24_000.0), "a week's worth of whole hours, not the partial first one");
        assert_eq!(u[0].steady(), Some(720_000.0));
        assert_eq!(u[1].per_day, None);
        assert_eq!(u[3].per_day, Some(2000.0), "6000 B over 3 days");
        assert_eq!((u[4].files, u[4].bytes, u[4].per_day, u[4].budget), (76, 79_009, Some(26_000.0), Some(1 << 30)));
        let st = total_steady(&u);
        assert_eq!(st, Some(720_000.0 + 2000.0 * 180.0));
        assert_eq!(projection_line("raw", &u[0], st), "raw   70.3 KiB, ~23.4 KiB/day, 30 d → ~703.1 KiB steady; budget 10.0 MiB, fits the retention");
        let small = Usage { budget: Some(500_000), ..u[0] };
        assert_eq!(projection_line("raw", &small, st), "raw   70.3 KiB, ~23.4 KiB/day, 30 d → ~703.1 KiB steady; budget 488.3 KiB holds ~20 d");
        assert_eq!(projection_line("1m", &u[1], st), "1m    0 B, 730 d retention (no complete files yet); no budget");
        assert_eq!(projection_line("total", &u[4], st), "total 77.2 KiB, ~25.4 KiB/day → ~1.0 MiB steady; budget 1.0 GiB, fits");
        // the info lines carry the same figures
        let mut s = String::new();
        info_lines(&u, &mut s);
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines[0], "store.raw=72010,24000,2592000,10485760,73");
        assert_eq!(lines[1], "store.1m=0,,63072000,,0");
        assert_eq!(lines[4], "store.total=79009,26000,,1073741824,76");
        let back = parse_info(lines[0].split_once('=').unwrap().1).unwrap();
        assert_eq!((back.bytes, back.per_day, back.retention, back.budget, back.files), (72_010, Some(24_000.0), 30 * DAY, Some(10 << 20), 73));
        assert_eq!(parse_info("12,,,,").unwrap().budget, None);
        assert!(parse_info("x").is_none());
    }
}
