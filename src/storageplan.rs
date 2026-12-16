//! The storage planner behind the TUI's storage page, `bedside storage`
//! and the daemon's own settings: one disk limit per machine, split over
//! the categories a budget trims (docs/STORAGE.md, "One disk limit per
//! machine"). Everything here is a pure function of [`Input`] (what the
//! host's files and filesystem look like) and a [`Choice`] (the limit and
//! each row's values).
//!
//! - **Last edit wins** ([`Choice::edit_row`], [`Choice::set_limit`],
//!   [`Choice::row_auto`]): a row edit sets that row, keeps the others and
//!   makes the limit their sum; a limit edit scales every row's size by the
//!   same ratio, within each row's minimum and ceiling; ★auto
//!   ([`Total::Auto`]) gives the limit and the rows to the planner, whose
//!   rules follow. Under a size every row is applied as written.
//! - **Notches.** The limit moves along [`NOTCHES`] (powers of two, 8M
//!   to 8G, then no limit); a row's "uses" along [`ROW_BUDGETS`], its
//!   "goes back" along [`ret_notches`].
//! - **Recommendation** ([`recommend`]): the size the history needs at
//!   the default retention (`need`, from each category's growth per day),
//!   and what the data directory's filesystem can spare (`cap`: 2% of its
//!   size or 10% of its free space, whichever is less). The recommended
//!   notch is the smallest that holds `need` plus 10%, or the largest at
//!   most `cap` when that is smaller; never below the first notch (8M).
//!   A need past the last notch recommends 8G: still a limit (at 8G the
//!   history already reaches far past the defaults), "no limit" stays a
//!   choice by hand.
//! - **Auto** ([`Rec::auto_bytes`]): the total when `[budget] total` is
//!   "auto" or absent (the default) is the recommendation capped at
//!   [`AUTO_CAP`] (256 MiB): a machine whose recommendation is lower keeps
//!   it, a larger notch is there to pick by hand. Sizes are binary
//!   throughout (M = MiB, G = GiB).
//! - **Retention** ([`plan_split`], ★auto): with a limit above what the default
//!   retention needs, every retention the planner owns grows by one factor
//!   (the same multiple of its default for each tier, up to
//!   [`CEILING_DAYS`]) until the history settles at the total less 10%.
//!   Below it the retention stays at the default and the budgets shorten
//!   the history (the split).
//! - **Rows set by hand** under ★auto ([`plan_split`]): a row with a
//!   budget or a retention of its own takes its projection (a retention:
//!   its growth over it; a budget: the budget, the retention following
//!   it); the limit stays, and [`Plan::over_limit`] says when they need
//!   more than it.
//! - **Split** ([`plan_split`]): the planner's rows share what the rows set by
//!   hand leave. When it holds every category's steady size at its retention,
//!   they get no budget of their own (the total is the only limit).
//!   Otherwise each first gets a floor ([`FLOOR_DAYS`] of history), then
//!   the rest goes in [`KEEP_ORDER`]: 15m, 1m, raw. So a smaller
//!   total shortens raw history first, then 1m, and 15m last:
//!   the 1-second samples are the costliest per day and the 1-minute
//!   rollups still cover the times they lose, while the 15-minute rollups
//!   are the cheapest and the only record of the oldest times. Too little
//!   for the floors: they too go in that order, raw shrinking first
//!   ([`Plan::below_minimum`]).
//! - **Effect**: each row's history is its budget over its growth per day,
//!   at most its retention; [`deletions`] says what the new settings would
//!   delete at once (time retention, then the budgets, by the daemon's own
//!   rule in [`crate::budget::plan`]).
//! - **What the daemon applies** ([`resolve`]): the plan of its config's
//!   settings, at start, on reload and daily: under a size as written,
//!   under ★auto planned. A retention of the planner's under ★auto is not
//!   a time limit: its files go only when
//!   the total needs the room (oldest past its retention first, by the
//!   budget rule), or past the tier's ceiling. So a total that shrinks, or
//!   growth that speeds up, deletes no more than the total requires.
//!
//! Growth not measured yet (a new install) is estimated from raw's
//! ([`ESTIMATE_RATIO`]) or, without that, from [`TYPICAL_RAW_PER_DAY`].
use crate::budget::{self, Budgets, Cat, DataFile, NAMES, Usage};
use crate::config::{Storage, StorageAuto};
use crate::proto::storage as wire;
use crate::sys;
use std::path::{Path, PathBuf};

pub const DAY: i64 = 86400;
const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;

/// The total's notches, powers of two (M = MiB, G = GiB); index
/// `NOTCHES.len()` is "no limit".
pub const NOTCHES: [u64; 11] = [8 * MB, 16 * MB, 32 * MB, 64 * MB, 128 * MB, AUTO_CAP, 512 * MB, GB, 2 * GB, 4 * GB, 8 * GB];
/// The most "auto" stands for (256 MiB, a notch): a recommendation above
/// it is shown (★) but auto stays here until a larger notch is picked.
pub const AUTO_CAP: u64 = 256 * MB;
/// The notch of [`AUTO_CAP`].
pub const AUTO_CAP_NOTCH: usize = 5;
const _: () = assert!(NOTCHES[AUTO_CAP_NOTCH] == AUTO_CAP);
/// The slider position of "no limit".
pub const NO_LIMIT: usize = NOTCHES.len();
/// A row's own budget, powers of two as the total's (with 1M to 4M below
/// them: a small row's history); past the last is "off" (no budget of
/// its own).
pub const ROW_BUDGETS: [u64; 14] = [MB, 2 * MB, 4 * MB, 8 * MB, 16 * MB, 32 * MB, 64 * MB, 128 * MB, 256 * MB, 512 * MB, GB, 2 * GB, 4 * GB, 8 * GB];
/// Days of history each row keeps before the next row in [`KEEP_ORDER`]
/// gets more (raw, 1m, 15m).
pub const FLOOR_DAYS: [i64; 3] = [7, 90, 365];
/// The order the space past the floors goes in: 15m, 1m, raw. A
/// total too small for everything cuts from the end: raw first.
pub const KEEP_ORDER: [usize; 3] = [2, 1, 0];
/// The longest retention the planner gives each row (raw 1 y, 1m 10 y,
/// 15m 50 y): past a year the 1-minute rollups say what raw
/// would, and 50 years of 15-minute rollups is all of a machine's life.
pub const CEILING_DAYS: [i64; 3] = [365, 3650, 18250];
/// Headroom over the need at default retention the recommendation keeps,
/// and under the total the planner's retention fills.
pub const HEADROOM: f64 = 1.1;
/// Raw growth per day assumed before any is measured: the Rust port's
/// DEV-NOTES (bedside-testlangs, testlangs/rust/docs) has 1.3 MB
/// (macOS, a sample every 2 s) to 3.1 MB (a Linux box with a GPU).
pub const TYPICAL_RAW_PER_DAY: f64 = 3.0 * MB as f64;
/// Growth per day of each category as a share of raw's, for those not
/// measured yet (1m ≈ 316 KB/day against raw's 3.1 MB in the port's DEV-NOTES; 15m
/// has a fifteenth of 1m's buckets).
pub const ESTIMATE_RATIO: [f64; 3] = [1.0, 0.1, 0.007];

/// Retention notches of a row, in days.
pub fn ret_notches(c: usize) -> &'static [i64] {
    match c {
        0 => &[1, 3, 7, 14, 30, 90, 180, 365],
        1 => &[7, 14, 30, 90, 180, 365, 730, 1825, 3650],
        _ => &[30, 90, 180, 365, 730, 1825, 3650, 18250],
    }
}

/// Seconds between the raw samples a config stores (`interval`: a
/// sub-second sampling period still stores one a second).
pub fn raw_every(cfg: &crate::config::Config) -> f64 {
    cfg.interval.max(1) as f64
}

/// The default retentions (seconds): raw, 1m, 15m.
pub fn default_retention() -> [i64; 3] {
    Storage::of(&crate::config::Config::default()).retention
}

/// The data directory's filesystem.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fs {
    pub mount: String,
    pub size: u64,
    pub free: u64,
}

/// What the planner knows of a host.
#[derive(Clone, Debug)]
pub struct Input {
    pub now: i64,
    pub data_dir: String,
    /// the config file a change is written to ("" unknown)
    pub config: String,
    pub fs: Option<Fs>,
    /// raw, 1m, 15m, total: use, growth, and the settings in use
    /// (the planner's resolved: the total and retention the daemon applies)
    pub usage: [Usage; 4],
    /// each category's files (None: not known, as over TCP)
    pub cats: Option<[Cat; 3]>,
    /// which settings are the planner's ([`StorageAuto`])
    pub marks: StorageAuto,
    /// seconds between raw samples (0: not known), for the row's name
    pub raw_every: f64,
}

impl Input {
    /// The settings in use.
    pub fn current(&self) -> Storage {
        Storage {
            retention: std::array::from_fn(|c| self.usage[c].retention),
            budgets: Budgets { cat: std::array::from_fn(|c| self.usage[c].budget), total: self.usage[3].budget },
        }
    }

    /// The retention the time pass applies to the settings in use
    /// ([`time_retention`]).
    pub fn current_time(&self) -> [i64; 3] {
        time_retention(&self.current().retention, &self.marks.retention, self.usage[3].budget)
    }

    /// Measured here: the files under `data_dir`, its filesystem, and the
    /// settings `st` (those in use) whose owners `marks` gives.
    pub fn gather(data_dir: &Path, config: &Path, st: &Storage, marks: StorageAuto, now: i64) -> Input {
        let mut tiers = crate::store::Tiers::default();
        for (t, r) in [&mut tiers.raw, &mut tiers.m1, &mut tiers.m15].into_iter().zip(st.retention) {
            t.retention = r;
        }
        let cats = budget::scan(data_dir, &tiers, now);
        let usage = budget::usage_of(&cats, &st.budgets, now);
        let fs = sys::fs_space(data_dir).map(|(mount, size, free)| Fs { mount, size, free });
        Input {
            now,
            data_dir: data_dir.to_string_lossy().into_owned(),
            config: config.to_string_lossy().into_owned(),
            fs,
            usage,
            cats: Some(cats),
            marks,
            raw_every: 0.0,
        }
    }

    /// From what a daemon's info says (`store.*`): no files, no
    /// filesystem (a TCP client gets no more). `total_auto`: its
    /// `store.limit` is "auto".
    pub fn from_usage(usage: [Usage; 4], total_auto: bool, now: i64) -> Input {
        // the marks are not known: a budget is the planner's (as a missing line is)
        let marks = StorageAuto { total: total_auto, ..StorageAuto::default() };
        Input { now, data_dir: String::new(), config: String::new(), fs: None, usage, cats: None, marks, raw_every: 0.0 }
    }

    /// The settings in use set to `st` (the files' retention too).
    fn set_current(&mut self, st: &Storage) {
        for c in 0..3 {
            self.usage[c].retention = st.retention[c];
            self.usage[c].budget = st.budgets.cat[c];
        }
        self.usage[3].budget = st.budgets.total;
        if let Some(cats) = &mut self.cats {
            for (c, cat) in cats.iter_mut().enumerate() {
                cat.retention = st.retention[c];
            }
        }
    }

    /// The `V` answer for this input.
    pub fn to_facts(&self) -> wire::Facts {
        let mut f = wire::Facts::default();
        f.now = self.now;
        f.data_dir.clone_from(&self.data_dir);
        f.config.clone_from(&self.config);
        if let Some(fs) = &self.fs {
            f.mount.clone_from(&fs.mount);
            f.fs_size = Some(fs.size);
            f.fs_free = Some(fs.free);
        }
        let cat = |u: &Usage, total: bool| {
            let mut c = wire::Category::default();
            c.bytes = u.bytes;
            c.per_day = u.per_day.map(|d| d.round() as u64);
            c.retention = if total { 0 } else { u.retention };
            c.budget = u.budget;
            c.files = u.files as u64;
            c
        };
        f.categories = std::array::from_fn(|i| cat(&self.usage[i], false));
        f.total = cat(&self.usage[3], true);
        f.auto = self.marks.budget;
        f.retention_auto = self.marks.retention;
        f.total_auto = self.marks.total;
        f.interval_ms = (self.raw_every > 0.0).then(|| (self.raw_every * 1000.0).round() as u64);
        if let Some(cats) = &self.cats {
            for (i, c) in cats.iter().enumerate() {
                for x in &c.files {
                    let mut w = wire::File::default();
                    w.category = i;
                    w.start = x.start;
                    w.end = x.end;
                    w.size = x.size;
                    w.keep = x.keep;
                    f.files.push(w);
                }
            }
        }
        f
    }

    /// A `V` answer as an input.
    pub fn from_facts(f: &wire::Facts) -> Input {
        let u = |c: &wire::Category| Usage {
            files: c.files as usize,
            bytes: c.bytes,
            oldest: 0,
            per_day: c.per_day.map(|d| d as f64),
            retention: c.retention,
            budget: c.budget,
        };
        let mut usage: [Usage; 4] = std::array::from_fn(|i| u(f.categories.get(i).unwrap_or(&f.total)));
        let spans = [3600, DAY, 7 * DAY];
        let mut cats: [Cat; 3] = std::array::from_fn(|i| Cat { dir: PathBuf::new(), span: spans[i], retention: usage[i].retention, files: Vec::new() });
        for x in &f.files {
            if let Some(c) = cats.get_mut(x.category) {
                c.files.push(DataFile { name: String::new(), start: x.start, end: x.end, size: x.size, keep: x.keep });
            }
        }
        for c in &mut cats {
            c.files.sort_by_key(|x| x.start);
        }
        for (i, c) in cats.iter().enumerate() {
            usage[i].oldest = c.files.first().map_or(0, |x| x.start);
        }
        let fs = f.fs_size.map(|size| Fs { mount: f.mount.clone(), size, free: f.fs_free.unwrap_or(0) });
        let marks = StorageAuto { total: f.total_auto, budget: f.auto, retention: f.retention_auto };
        Input {
            now: f.now,
            data_dir: f.data_dir.clone(),
            config: f.config.clone(),
            fs,
            usage,
            cats: Some(cats),
            marks,
            raw_every: f.interval_ms.map_or(0.0, |ms| ms as f64 / 1000.0),
        }
    }

    /// Growth per day of each row, and whether it is an estimate.
    pub fn rates(&self) -> [(f64, bool); 3] {
        let raw = self.usage[0].per_day;
        std::array::from_fn(|c| match self.usage[c].per_day {
            Some(d) => (d, false),
            None => (raw.unwrap_or(TYPICAL_RAW_PER_DAY) * ESTIMATE_RATIO[c], ESTIMATE_RATIO[c] > 0.0),
        })
    }
}

/// The settings a daemon applies, from its config's `conf` and `marks`:
/// the files under `data_dir` measured, the planner's settings planned
/// ([`plan`]). The input comes back with them as the settings in use.
pub fn resolve(data_dir: &Path, config: &Path, conf: &Storage, marks: StorageAuto, now: i64) -> (Input, Resolved) {
    let mut input = Input::gather(data_dir, config, conf, marks, now);
    let choice = Choice::configured(conf, marks);
    let p = plan(&input, &choice);
    let st = p.effective();
    input.set_current(&st);
    let r = Resolved { st, time: p.time(), auto: marks, rec: recommend(&input) };
    (input, r)
}

/// What [`resolve`] gives a daemon.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Resolved {
    /// the total, budgets and retention in use (the retention weighs
    /// `total`, and queries pick a tier by it)
    pub st: Storage,
    /// the retention the time pass deletes by ([`time_retention`])
    pub time: [i64; 3],
    pub auto: StorageAuto,
    pub rec: Rec,
}

impl Resolved {
    /// "500M (auto)", "2G", "no limit" for logs and `status`.
    pub fn total_text(&self) -> String {
        let t = size_label(self.st.budgets.total);
        if self.auto.total { format!("{t} (auto)") } else { t }
    }

    /// "raw 35 d, 1m 2.3 y (auto), …": each retention and whose it is.
    pub fn retention_text(&self) -> String {
        let parts: Vec<String> = (0..3)
            .map(|c| format!("{} {}{}", NAMES[c], crate::textfmt::fmt_ret(self.st.retention[c]), if self.auto.retention[c] { " (auto)" } else { "" }))
            .collect();
        parts.join(", ")
    }
}

/// The retention the time pass deletes by: a retention of the planner's
/// under a total is the tier's ceiling (the total decides, by the budget
/// rule, weighing each tier by `retention`); others are as set.
pub fn time_retention(retention: &[i64; 3], auto: &[bool; 3], total: Option<u64>) -> [i64; 3] {
    std::array::from_fn(|c| if auto[c] && total.is_some() { retention[c].max(CEILING_DAYS[c] * DAY) } else { retention[c] })
}

// ---------------------------------------------------------------- notches

/// The bytes "auto" stands for before a row set by hand raises it
/// ([`plan`]): the total the daemon applies while its total is auto and
/// no row is set by hand in its config (it re-evaluates daily), else the
/// recommendation now, capped at [`AUTO_CAP`].
pub fn auto_total(input: &Input) -> u64 {
    let unpinned = input.marks.budget.iter().chain(&input.marks.retention).all(|&m| m);
    match input.usage[3].budget {
        Some(b) if input.marks.total && unpinned => b,
        _ => recommend(input).auto_bytes(),
    }
}

/// The total: the planner's recommendation, no limit, or a size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Total {
    Auto,
    Off,
    Size(u64),
}

impl Total {
    fn of(v: Option<u64>) -> Total {
        v.map_or(Total::Off, Total::Size)
    }
}

/// The limit one notch up (`dir > 0`) or down from `cur` bytes (None: no
/// limit): the notches, then no limit. A value between notches steps to
/// the nearest in that direction.
pub fn step_total(cur: Option<u64>, dir: i32) -> Total {
    let Some(v) = cur else {
        return if dir > 0 { Total::Off } else { Total::Size(NOTCHES[NO_LIMIT - 1]) };
    };
    if dir > 0 {
        NOTCHES.iter().find(|&&n| n > v).map_or(Total::Off, |&n| Total::Size(n))
    } else {
        Total::Size(NOTCHES.iter().rev().find(|&&n| n < v).copied().unwrap_or(NOTCHES[0]))
    }
}

/// A row's "goes back" one notch up or down from `days` ([`ret_notches`]),
/// in seconds; None past the ends.
pub fn step_days(c: usize, days: f64, dir: i32) -> Option<i64> {
    let n = ret_notches(c);
    let d = if dir > 0 { n.iter().find(|&&d| d as f64 > days + 0.5) } else { n.iter().rev().find(|&&d| (d as f64) < days - 0.5) };
    d.map(|d| d * DAY)
}

/// A row's "uses" one notch up or down from `bytes` ([`ROW_BUDGETS`]);
/// None past the ends.
pub fn step_size(bytes: f64, dir: i32) -> Option<u64> {
    if dir > 0 {
        ROW_BUDGETS.iter().find(|&&b| b as f64 > bytes * 1.001).copied()
    } else {
        ROW_BUDGETS.iter().rev().find(|&&b| (b as f64) < bytes * 0.999).copied()
    }
}

/// Where `v` bytes sit on the slider: 0 at the first notch, `NO_LIMIT`
/// for no limit, in between on a log scale between neighbouring notches.
pub fn slider_pos(v: Option<f64>) -> f64 {
    let Some(v) = v else { return NO_LIMIT as f64 };
    if v.is_nan() || v <= NOTCHES[0] as f64 {
        return 0.0;
    }
    for i in 0..NOTCHES.len() - 1 {
        let (a, b) = (NOTCHES[i] as f64, NOTCHES[i + 1] as f64);
        if v <= b {
            return i as f64 + (v / a).ln() / (b / a).ln();
        }
    }
    // past the last notch: towards "no limit", never on it
    let last = NOTCHES[NO_LIMIT - 1] as f64;
    (NO_LIMIT - 1) as f64 + ((v / last).ln() / 2.5f64.ln()).min(0.8)
}

/// The limit on notch `i` (`NO_LIMIT`: no limit).
pub fn total_at(i: usize) -> Total {
    NOTCHES.get(i).map_or(Total::Off, |&n| Total::Size(n))
}

/// "50M", "1G", or "no limit".
pub fn size_label(v: Option<u64>) -> String {
    v.map_or("no limit".into(), budget::fmt_size)
}

// ---------------------------------------------------------------- recommendation

/// The recommended total and why.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rec {
    /// index into [`NOTCHES`]
    pub notch: usize,
    /// bytes at the default retention, at the growth measured (or estimated)
    pub need: f64,
    /// some growth is estimated
    pub estimated: bool,
    /// what the filesystem can spare (None: not known)
    pub cap: Option<u64>,
    /// the notch is the cap's, below what `need` wants
    pub capped: bool,
}

impl Rec {
    pub fn bytes(&self) -> u64 {
        NOTCHES[self.notch]
    }

    /// The notch "auto" takes: the recommended one, at most [`AUTO_CAP`]'s.
    pub fn auto_notch(&self) -> usize {
        self.notch.min(AUTO_CAP_NOTCH)
    }

    /// The total "auto" stands for: the recommendation, at most [`AUTO_CAP`].
    pub fn auto_bytes(&self) -> u64 {
        NOTCHES[self.auto_notch()]
    }

    /// The recommendation is above what auto takes.
    pub fn auto_capped(&self) -> bool {
        self.notch > AUTO_CAP_NOTCH
    }
}

/// The recommendation (module comment).
pub fn recommend(input: &Input) -> Rec {
    let def = default_retention();
    let rates = input.rates();
    let need: f64 = (0..3).map(|c| rates[c].0 * def[c] as f64 / DAY as f64).sum();
    let estimated = rates.iter().any(|r| r.1);
    let want = NOTCHES.iter().position(|&n| n as f64 >= need * HEADROOM).unwrap_or(NO_LIMIT - 1);
    let cap = input.fs.as_ref().map(|fs| (fs.size / 50).min(fs.free / 10));
    let cap_notch = cap.map_or(NO_LIMIT - 1, |c| NOTCHES.iter().rposition(|&n| n <= c).unwrap_or(0));
    Rec { notch: want.min(cap_notch), need, estimated, cap, capped: cap_notch < want }
}

/// "data on / (1.8 TiB, 1.2 TiB free) → 500M; at default retention it
/// needs ~400.0 MiB", with "; auto caps at 256M" when it is above that.
pub fn rec_line(input: &Input, r: &Rec) -> String {
    let h = crate::textfmt::human_bytes;
    let to = budget::fmt_size(r.bytes());
    let need = format!("~{}{}", h(r.need), if r.estimated { ", estimated until growth is measured" } else { "" });
    let line = match &input.fs {
        Some(fs) if r.capped => {
            format!(
                "data on {} ({}, {} free) → {to}, what it can spare (2% of it, 10% of free); default retention needs {need}",
                fs.mount,
                h(fs.size as f64),
                h(fs.free as f64)
            )
        }
        Some(fs) => format!("data on {} ({}, {} free) → {to}; at default retention it needs {need}", fs.mount, h(fs.size as f64), h(fs.free as f64)),
        None => format!("{to}: at default retention it needs {need} (the disk is read on that host itself)"),
    };
    if r.auto_capped() { format!("{line}; auto caps at {}", budget::fmt_size(AUTO_CAP)) } else { line }
}

// ---------------------------------------------------------------- plan

/// A row's value as edited: how far back it goes (seconds), or how much
/// it uses (bytes). The other follows from the row's growth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowVal {
    Days(i64),
    Size(u64),
}

/// Where a run of limit edits started ([`Choice::set_limit`]): the choice
/// then, each row's size and the limit. Every limit of the run scales
/// these sizes, so stepping the limit down and back up gives the same
/// split, and the starting limit gives the starting choice back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Origin {
    total: Total,
    retention: [Option<i64>; 3],
    pinned: [Option<Option<u64>>; 3],
    set: [bool; 3],
    by: Option<(usize, RowVal)>,
    sizes: [f64; 3],
    limit: f64,
}

/// What the user chose (docs/STORAGE.md, "One disk limit per machine"): the
/// disk limit, and each row's retention and budget. With the limit
/// [`Total::Auto`] the planner picks the limit and the rows (a row with a
/// value is set by hand and keeps it); with a size or no limit every row
/// is as written, [`Choice::set`] saying which the user set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Choice {
    pub total: Total,
    /// seconds: raw, 1m, 15m; None: the planner's (auto) or the
    /// default (a size)
    pub retention: [Option<i64>; 3],
    /// a row's own budget (Some(None): none of its own); None: the
    /// planner's (auto) or none
    pub pinned: [Option<Option<u64>>; 3],
    /// the row was set by the user ("set"), not by the planner or a limit
    /// edit ("auto")
    pub set: [bool; 3],
    /// the row edit that set the limit, for the page's header
    pub by: Option<(usize, RowVal)>,
    /// the start of a run of limit edits
    pub origin: Option<Origin>,
}

impl Choice {
    /// ★auto: the planner's limit and rows.
    pub fn auto() -> Choice {
        Choice { total: Total::Auto, retention: [None; 3], pinned: [None; 3], set: [false; 3], by: None, origin: None }
    }

    /// The settings in use ([`StorageAuto`] says whose each is).
    pub fn current(input: &Input) -> Choice {
        Choice::of(&input.current(), input.marks)
    }

    /// The settings of a config file.
    pub fn configured(st: &Storage, marks: StorageAuto) -> Choice {
        Choice::of(st, marks)
    }

    fn of(st: &Storage, m: StorageAuto) -> Choice {
        if m.total {
            let retention = std::array::from_fn(|c| (!m.retention[c]).then_some(st.retention[c]));
            let pinned = std::array::from_fn(|c| (!m.budget[c]).then_some(st.budgets.cat[c]));
            let mut ch = Choice { retention, pinned, ..Choice::auto() };
            ch.set = std::array::from_fn(|c| ch.is_pinned(c));
            return ch;
        }
        Choice {
            total: Total::of(st.budgets.total),
            retention: st.retention.map(Some),
            pinned: st.budgets.cat.map(Some),
            set: std::array::from_fn(|c| !(m.retention[c] && m.budget[c])),
            by: None,
            origin: None,
        }
    }

    /// Under ★auto, row `c` is set by hand: a budget of its own or a
    /// retention. Its size is its own; the others share what is left.
    pub fn is_pinned(&self, c: usize) -> bool {
        self.retention[c].is_some() || matches!(self.pinned[c], Some(Some(_)))
    }

    /// The settings in use exactly, every value as it is (what a change
    /// is compared against).
    pub fn literal(input: &Input) -> Choice {
        let st = input.current();
        let set = Choice::current(input).set;
        Choice { total: Total::of(st.budgets.total), retention: st.retention.map(Some), pinned: st.budgets.cat.map(Some), set, by: None, origin: None }
    }

    /// Every row set to its value in `p`: a row its budget holds short of
    /// its retention to that size (going back as far as it holds), the
    /// others to their retention; whose each is comes from `p`.
    fn freeze(&mut self, p: &Plan) {
        for (c, r) in p.rows.iter().enumerate() {
            match r.budget {
                // any row its budget holds short of its retention keeps that size
                Some(b) if (b as f64) < r.rate * r.retention as f64 / DAY as f64 => {
                    self.pinned[c] = Some(Some(b));
                    self.retention[c] = Some(CEILING_DAYS[c] * DAY);
                }
                _ => {
                    self.retention[c] = Some(r.retention);
                    self.pinned[c] = Some(None);
                }
            }
            self.set[c] = r.set;
        }
    }

    /// A row edit: row `c` set to `v`, the other rows as they are, and the
    /// limit the sum of the rows' sizes (up or down).
    pub fn edit_row(&mut self, input: &Input, c: usize, v: RowVal) {
        let p = plan(input, self);
        self.freeze(&p);
        match v {
            RowVal::Days(d) => {
                self.retention[c] = Some(d);
                self.pinned[c] = Some(None);
            }
            RowVal::Size(b) => {
                self.pinned[c] = Some(Some(b));
                self.retention[c] = Some(CEILING_DAYS[c] * DAY);
            }
        }
        self.set[c] = true;
        self.total = Total::Off;
        let sum: f64 = plan(input, self).rows.iter().map(|r| r.proj).sum();
        self.total = Total::Size(ceil_mib(sum));
        self.by = Some((c, v));
        self.origin = None;
    }

    fn origin_now(&self, input: &Input) -> Origin {
        let p = plan(input, self);
        let sizes = p.rows.map(|r| r.proj);
        let limit = p.total.map_or_else(|| sizes.iter().sum(), |t| t as f64);
        Origin { total: self.total, retention: self.retention, pinned: self.pinned, set: self.set, by: self.by, sizes, limit }
    }

    fn restore(o: &Origin) -> Choice {
        Choice { total: o.total, retention: o.retention, pinned: o.pinned, set: o.set, by: o.by, origin: None }
    }

    /// A limit edit: ★auto gives everything back to the planner; a size
    /// scales every row's size by the same ratio (new limit over the
    /// limit the run of edits started from), each within its minimum and
    /// ceiling ([`FLOOR_DAYS`], [`CEILING_DAYS`]) with what a row clamped
    /// there cannot take shared among the others in proportion; no limit
    /// keeps the rows as they are. Whose each row is stays. When every
    /// row is clamped the limit stops at that edge: the answer says so.
    pub fn set_limit(&mut self, input: &Input, t: Total) -> Option<String> {
        let o = match t {
            Total::Auto => {
                *self = Choice::auto();
                return None;
            }
            _ => self.origin.unwrap_or_else(|| self.origin_now(input)),
        };
        let back = match (t, o.total) {
            (Total::Size(b), Total::Auto) => b as f64 == o.limit,
            (t, ot) => t == ot,
        };
        if back {
            *self = Choice::restore(&o);
            return None;
        }
        self.scale_from(input, o, t)
    }

    /// `bedside storage --target SIZE`: the limit fixed at `b`, also when
    /// that is what ★auto comes to now (which [`Choice::set_limit`] takes
    /// as the slider back at its start, so as ★auto).
    pub fn fix_limit(&mut self, input: &Input, b: u64) -> Option<String> {
        self.origin = None;
        if self.total != Total::Auto {
            return self.set_limit(input, Total::Size(b));
        }
        let o = self.origin_now(input);
        self.scale_from(input, o, Total::Size(b))
    }

    /// The rows of `o` scaled to the limit `t` (not ★auto).
    fn scale_from(&mut self, input: &Input, o: Origin, t: Total) -> Option<String> {
        // the origin's rows as values, then the sizes scaled
        let mut ch = Choice::restore(&o);
        let p0 = plan(input, &ch);
        ch.freeze(&p0);
        ch.by = None;
        ch.origin = Some(o);
        let Total::Size(want) = t else {
            // no limit: the rows as they are now
            let p = plan(input, self);
            ch.freeze(&p);
            ch.set = o.set;
            ch.total = Total::Off;
            *self = ch;
            return None;
        };
        let rates = p0.rows.map(|r| r.rate);
        // a minimum as written (whole units, up), so rows at it add up to
        // no more than the edge
        // (a row already under its minimum stays where it is)
        let lo: [f64; 3] = std::array::from_fn(|c| {
            let floor = rates[c] * FLOOR_DAYS[c] as f64;
            if o.sizes[c] < floor { o.sizes[c] } else { round_unit(floor, true) as f64 }
        });
        let hi: [f64; 3] = std::array::from_fn(|c| (rates[c] * CEILING_DAYS[c] as f64).max(o.sizes[c]));
        let base: f64 = o.sizes.iter().sum();
        let (sizes, mut limit, edge) = if base <= 0.0 || o.limit <= 0.0 {
            (o.sizes, want, None)
        } else {
            let target = base * want as f64 / o.limit;
            let (slo, shi): (f64, f64) = (lo.iter().sum(), hi.iter().sum());
            if target <= slo {
                // the edge: at least what the rows come to as written (below)
                (lo, ceil_mib(slo * o.limit / base), Some(true))
            } else if target >= shi {
                (hi, ceil_mib(shi * o.limit / base), Some(false))
            } else {
                // the multiple m with the clamped sizes summing to target
                let at = |m: f64| -> [f64; 3] { std::array::from_fn(|c| (o.sizes[c] * m).clamp(lo[c], hi[c])) };
                let (mut a, mut b) = (0.0f64, 1.0f64);
                while at(b).iter().sum::<f64>() < target {
                    b *= 2.0;
                }
                for _ in 0..200 {
                    let mid = (a + b) / 2.0;
                    if at(mid).iter().sum::<f64>() < target {
                        a = mid;
                    } else {
                        b = mid;
                    }
                }
                (at(b), want, None)
            }
        };
        for c in 0..3 {
            if rates[c] > 0.0 {
                // whole MiB (KiB under 10 MiB), as written: what is shown
                // is applied; at its ceiling a row needs no size of its own
                let at_ceiling = sizes[c] >= rates[c] * CEILING_DAYS[c] as f64 * (1.0 - 1e-9);
                // (down, so the rows stay within the limit; a minimum is
                // whole units already)
                ch.pinned[c] = Some((!at_ceiling).then(|| round_unit(sizes[c] * (1.0 + 1e-12), false)));
                ch.retention[c] = Some(CEILING_DAYS[c] * DAY);
            }
        }
        ch.set = o.set;
        let msg = match edge {
            Some(below) => {
                ch.total = Total::Off;
                limit = limit.max(ceil_mib(plan(input, &ch).rows.iter().map(|r| r.proj).sum()));
                let (side, at) = if below { ("below", "minimum") } else { ("above", "ceiling") };
                let past = if below { limit > want } else { limit < want };
                past.then(|| format!("disk limit can't go {side} {}: every row at its {at}", size_label(Some(limit))))
            }
            None => None,
        };
        ch.total = Total::Size(limit);
        *self = ch;
        msg
    }

    /// `a` on row `c`: the row the planner's again. Under ★auto it is
    /// planned with the others; under a size the planner splits the limit
    /// (unchanged) among the rows not set by hand, by its own rule; with no
    /// limit the row goes back to its default retention.
    pub fn row_auto(&mut self, input: &Input, c: usize) {
        self.by = None;
        self.origin = None;
        if self.total == Total::Auto {
            self.retention[c] = None;
            self.pinned[c] = None;
            self.set[c] = false;
            return;
        }
        let p = plan(input, self);
        self.freeze(&p);
        self.set[c] = false;
        let mut probe = Choice::auto();
        for d in (0..3).filter(|&d| self.set[d]) {
            probe.retention[d] = self.retention[d];
            probe.pinned[d] = self.pinned[d];
        }
        let total = match self.total {
            Total::Size(t) => Some(t),
            _ => None,
        };
        let q = plan_split(input, &probe, total);
        let set = self.set;
        self.freeze(&q);
        self.set = set;
    }
}

/// `b` bytes rounded up to whole MiB (at least 1 MiB).
fn ceil_mib(b: f64) -> u64 {
    ((b / MB as f64).ceil().max(1.0) as u64) * MB
}

/// One row of a plan.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Row {
    /// bytes per day
    pub rate: f64,
    pub estimated: bool,
    /// steady size at the row's retention
    pub need: f64,
    /// its own budget (None: none)
    pub budget: Option<u64>,
    /// its budget is the planner's (★auto)
    pub auto: bool,
    /// set by the user ("set"; otherwise "auto")
    pub set: bool,
    /// its retention, seconds
    pub retention: i64,
    /// its retention is the planner's (★auto): no time limit under a total
    pub ret_auto: bool,
    /// days of history it keeps ("goes back"): its budget over its
    /// growth, at most its retention
    pub days: f64,
    /// bytes its history comes to ("uses"): `days` of its growth
    pub proj: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    pub total: Option<u64>,
    pub total_auto: bool,
    pub rows: [Row; 3],
    /// the size it settles at (the projected total)
    pub steady: f64,
    /// what the minimum retention ([`FLOOR_DAYS`]) of every row needs
    pub min_need: f64,
    /// the planner's retention is this many times the default
    pub factor: f64,
}

/// The settings in use as a plan, unchanged: every value as it is now
/// (not replanned for today's growth), marked the planner's or not as the
/// config file says. What a change is compared against.
pub fn plan_now(input: &Input) -> Plan {
    let mut p = plan(input, &Choice::literal(input));
    if input.marks.total {
        for (c, r) in p.rows.iter_mut().enumerate() {
            r.auto = input.marks.budget[c];
            r.ret_auto = input.marks.retention[c];
        }
    }
    p.total_auto = input.marks.total;
    p
}

/// The limit in use as shown: "256M ★auto", "1G", "no limit".
pub fn current_total_text(input: &Input) -> String {
    let applied = size_label(input.usage[3].budget);
    if input.marks.total { format!("{applied} ★auto") } else { applied }
}

/// Whether `ch` changes the limit in effect: its size or whose it is.
pub fn total_changes(input: &Input, p: &Plan, ch: &Choice) -> bool {
    (input.usage[3].budget, input.marks.total) != (p.total, ch.total == Total::Auto)
}

/// Whether `choice` writes anything: whose each setting is, the limit, or
/// a value differ from those in use. (Under ★auto the planner's values
/// are the daemon's to keep up to date.)
pub fn changes(input: &Input, choice: &Choice) -> bool {
    let p = plan(input, choice);
    let (st, m) = p.storage(choice);
    let now = Choice::current(input);
    if choice.total != now.total {
        return true;
    }
    let cur = input.current();
    if choice.total != Total::Auto {
        // as written: the values, and which rows were set (not how each
        // line of a hand-written file is marked)
        return st != cur || choice.set != now.set;
    }
    if m != input.marks {
        return true;
    }
    (0..3).any(|c| !m.budget[c] && st.budgets.cat[c] != cur.budgets.cat[c] || !m.retention[c] && st.retention[c] != cur.retention[c])
}

/// `b` bytes in whole MiB, or KiB under 10 MiB, rounded up or down.
fn round_unit(b: f64, up: bool) -> u64 {
    let unit = if b >= 10.0 * MB as f64 { MB as f64 } else { 1024.0 };
    let n = if up { (b / unit).ceil() } else { (b / unit).floor() };
    ((n * unit) as u64).max(1024)
}

impl Plan {
    /// The settings to write, and whose each is: under ★auto the
    /// planner's carry the mark; under a size every row is written as it
    /// is, the rows not set by the user marked.
    pub fn storage(&self, choice: &Choice) -> (Storage, StorageAuto) {
        if choice.total == Total::Auto {
            let st = Storage { retention: self.rows.map(|r| r.retention), budgets: Budgets { cat: self.rows.map(|r| r.budget), total: None } };
            return (st, StorageAuto { total: true, budget: self.rows.map(|r| r.auto), retention: self.rows.map(|r| r.ret_auto) });
        }
        let st = Storage { retention: self.rows.map(|r| r.retention), budgets: Budgets { cat: self.rows.map(|r| r.budget), total: self.total } };
        let marks = self.rows.map(|r| !r.set);
        (st, StorageAuto { total: false, budget: marks, retention: marks })
    }

    /// The settings it applies (the total in bytes).
    pub fn effective(&self) -> Storage {
        Storage { retention: self.rows.map(|r| r.retention), budgets: Budgets { cat: self.rows.map(|r| r.budget), total: self.total } }
    }

    /// The retention the time pass applies ([`time_retention`]).
    pub fn time(&self) -> [i64; 3] {
        time_retention(&self.rows.map(|r| r.retention), &self.rows.map(|r| r.ret_auto), self.total)
    }
}

/// Bytes a planned budget is rounded down to: whole MiB, or KiB under 10 MiB.
fn round_budget(b: f64) -> u64 {
    let b = b.max(0.0) as u64;
    let unit = if b >= 10 * MB { MB } else { 1024 };
    (b / unit * unit).max(1024)
}

/// A row set by hand under ★auto: its retention (seconds) and what it
/// comes to. A budget alone keeps as long as it holds (the retention
/// follows it, up to the tier's ceiling); a retention alone takes its
/// growth over it.
fn pinned_row(c: usize, rate: f64, choice: &Choice) -> (i64, f64) {
    let ceiling = CEILING_DAYS[c] * DAY;
    match (choice.retention[c], choice.pinned[c]) {
        (Some(r), Some(Some(b))) => (r, (rate * r as f64 / DAY as f64).min(b as f64)),
        (Some(r), _) => (r, rate * r as f64 / DAY as f64),
        (None, Some(Some(b))) => {
            let r = if rate > 0.0 { ((b as f64 / rate).ceil() as i64).clamp(1, CEILING_DAYS[c]) * DAY } else { ceiling };
            (r, (rate * r as f64 / DAY as f64).min(b as f64))
        }
        _ => (0, 0.0),
    }
}

/// The plan of `choice`: under ★auto the planner's ([`plan_split`] of
/// [`auto_total`]), else every row as written.
pub fn plan(input: &Input, choice: &Choice) -> Plan {
    match choice.total {
        Total::Auto => {
            let mut p = plan_split(input, choice, Some(auto_total(input)));
            p.total_auto = true;
            p
        }
        Total::Off => plan_written(input, choice, None),
        Total::Size(b) => plan_written(input, choice, Some(b)),
    }
}

/// Every row as written: its retention (the default when None) and its
/// budget, its history the shorter of the two.
fn plan_written(input: &Input, ch: &Choice, total: Option<u64>) -> Plan {
    let rates = input.rates();
    let def = default_retention();
    let rows: [Row; 3] = std::array::from_fn(|c| {
        let (rate, estimated) = rates[c];
        let retention = ch.retention[c].unwrap_or(def[c]);
        let budget = ch.pinned[c].flatten();
        let ret_days = retention as f64 / DAY as f64;
        let days = match budget {
            Some(b) if rate > 0.0 => (b as f64 / rate).min(ret_days),
            _ => ret_days,
        };
        Row { rate, estimated, need: rate * ret_days, budget, auto: !ch.set[c], set: ch.set[c], retention, ret_auto: false, days, proj: rate * days }
    });
    let mut steady: f64 = rows.iter().map(|r| r.proj).sum();
    if let Some(t) = total {
        steady = steady.min(t as f64);
    }
    let min_need: f64 = (0..3).map(|c| rates[c].0 * FLOOR_DAYS[c] as f64).sum();
    Plan { total, total_auto: false, rows, steady, min_need, factor: 1.0 }
}

/// The planner (module comment): the rows set by hand ([`Choice::is_pinned`])
/// take their size, the others share what is left of `total` by the
/// retention factor and the split.
pub fn plan_split(input: &Input, choice: &Choice, total: Option<u64>) -> Plan {
    let rates = input.rates();
    let def = default_retention();
    let pin: [bool; 3] = std::array::from_fn(|c| choice.is_pinned(c));
    let pinned_at: [(i64, f64); 3] = std::array::from_fn(|c| if pin[c] { pinned_row(c, rates[c].0, choice) } else { (0, 0.0) });
    // the planner's retention: its default times `f`, at most the ceiling
    let ret_at = |c: usize, f: f64| -> f64 {
        match choice.retention[c] {
            Some(r) => r as f64,
            None if pin[c] => pinned_at[c].0 as f64,
            None => (def[c] as f64 * f).min((CEILING_DAYS[c] * DAY) as f64).max(def[c] as f64),
        }
    };
    let cost = |f: f64| -> f64 { (0..3).map(|c| if pin[c] { pinned_at[c].1 } else { rates[c].0 * ret_at(c, f) / DAY as f64 }).sum() };
    let mut factor = 1.0;
    if let Some(t) = total {
        let target = t as f64 / HEADROOM;
        let fmax = (0..3).map(|c| (CEILING_DAYS[c] * DAY) as f64 / def[c].max(1) as f64).fold(1.0, f64::max);
        if cost(fmax) <= target {
            factor = fmax;
        } else if cost(1.0) < target {
            let (mut lo, mut hi) = (1.0, fmax);
            for _ in 0..60 {
                let mid = (lo + hi) / 2.0;
                if cost(mid) <= target {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            factor = lo;
        }
    }
    let retention: [i64; 3] = std::array::from_fn(|c| match choice.retention[c] {
        Some(r) => r,
        None if pin[c] => pinned_at[c].0,
        None => (ret_at(c, factor) / DAY as f64).floor() as i64 * DAY,
    });
    let mut rows: [Row; 3] = std::array::from_fn(|c| {
        let (rate, estimated) = rates[c];
        Row {
            rate,
            estimated,
            need: rate * retention[c] as f64 / DAY as f64,
            budget: choice.pinned[c].flatten(),
            auto: choice.pinned[c].is_none(),
            set: pin[c],
            retention: retention[c],
            ret_auto: choice.retention[c].is_none(),
            days: 0.0,
            proj: 0.0,
        }
    });
    let floor: [f64; 3] = std::array::from_fn(|c| rows[c].rate * (FLOOR_DAYS[c] * DAY).min(retention[c]) as f64 / DAY as f64);
    let min_need: f64 = (0..3).map(|c| rates[c].0 * FLOOR_DAYS[c] as f64).sum();
    // what the rows set by hand (and those with no budget by hand) take
    // from the total; the planner's share the rest
    if let Some(t) = total {
        let mut a = t as f64;
        for (c, r) in rows.iter().enumerate() {
            if pin[c] {
                a -= pinned_at[c].1;
            } else if !r.auto {
                a -= r.need;
            }
        }
        let auto: Vec<usize> = (0..3).filter(|&c| !pin[c] && rows[c].auto).collect();
        let want: f64 = auto.iter().map(|&c| rows[c].need).sum();
        if want > a {
            // each first gets its floor, then the rest in KEEP_ORDER; too
            // little for the floors: they too go in KEEP_ORDER, so raw
            // shrinks first
            let mut left = a.max(0.0);
            let mut give = [0.0f64; 3];
            for c in KEEP_ORDER.into_iter().filter(|c| auto.contains(c)) {
                give[c] = floor[c].min(left);
                left -= give[c];
            }
            for c in KEEP_ORDER.into_iter().filter(|c| auto.contains(c)) {
                let more = (rows[c].need - give[c]).max(0.0).min(left);
                give[c] += more;
                left -= more;
            }
            for &c in &auto {
                // a row that gets all it needs is limited by the total alone
                if give[c] < rows[c].need {
                    rows[c].budget = Some(round_budget(give[c]));
                }
            }
        }
    }
    // under a total the planner's retention is no time limit: its files
    // stay until the total needs the room, so the history grows to the
    // total, or to the ceilings when they hold less
    let time = time_retention(&retention, &rows.map(|r| r.ret_auto), total);
    let mut steady = 0.0;
    for (c, r) in rows.iter_mut().enumerate() {
        let ret_days = r.retention as f64 / DAY as f64;
        r.days = match r.budget {
            Some(b) if r.rate > 0.0 => (b as f64 / r.rate).min(ret_days),
            _ => ret_days,
        };
        r.proj = r.rate * r.days;
        let grows = r.rate * time[c] as f64 / DAY as f64;
        steady += r.budget.map_or(grows, |b| grows.min(b as f64));
    }
    if let Some(t) = total {
        steady = steady.min(t as f64);
    }
    Plan { total, total_auto: false, rows, steady, min_need, factor }
}

/// The rows' names: "every 2 s" (the raw interval; "raw samples" when not
/// known), "every minute", "every 15 min".
pub fn tier_names(input: &Input) -> [String; 3] {
    names_every(input.raw_every)
}

/// [`tier_names`] for raw samples every `s` seconds.
pub fn names_every(s: f64) -> [String; 3] {
    let raw = if s <= 0.0 {
        "raw samples".to_string()
    } else if s.fract() == 0.0 {
        format!("every {s:.0} s")
    } else {
        format!("every {} s", (s * 1000.0).round() / 1000.0)
    };
    [raw, "every minute".into(), "every 15 min".into()]
}

pub use crate::textfmt::goes_back_text;

/// "40 MiB", "9.4 MiB", "1.2 GiB": what a row uses.
pub fn uses_text(b: f64) -> String {
    let t = crate::textfmt::human_bytes(b);
    match t.split_once(' ') {
        Some((n, u)) if n.parse::<f64>().is_ok_and(|v| v >= 10.0) => format!("{:.0} {u}", n.parse::<f64>().unwrap_or(0.0)),
        _ => t,
    }
}

impl Plan {
    /// The disk limit as shown: "256M ★auto", "348M (set by every 2 s
    /// 90 d)" just after a row edit, "1G", "no limit".
    pub fn total_text(&self, choice: &Choice, names: &[String; 3]) -> String {
        let t = size_label(self.total);
        match (choice.total, choice.by) {
            (Total::Auto, _) => format!("{t} ★auto"),
            (_, Some((c, v))) => {
                let what = match v {
                    RowVal::Days(d) => crate::textfmt::fmt_ret(d),
                    RowVal::Size(b) => budget::fmt_size(b),
                };
                format!("{t} (set by {} {what})", names[c])
            }
            _ => t,
        }
    }

    /// When the rows use more than the limit: what they come to.
    pub fn over_limit(&self) -> Option<String> {
        let t = self.total? as f64;
        let sum: f64 = if self.total_auto { self.rows.iter().filter(|r| r.set).map(|r| r.proj).sum() } else { self.rows.iter().map(|r| r.proj).sum() };
        (sum > t * 1.0001).then(|| {
            format!(
                "the rows use ~{}, more than the {} limit: the oldest history goes first to stay under it",
                crate::textfmt::human_bytes(sum),
                budget::fmt_size(t as u64)
            )
        })
    }

    /// "below the minimum retention (raw 7 d, …), which needs ~46.1 MiB"
    /// when the limit is below it.
    pub fn below_minimum(&self) -> Option<String> {
        let t = self.total? as f64;
        (t < self.min_need).then(|| {
            format!("below the minimum retention (raw 7 d, 1m 90 d, 15m 1 y), which needs ~{}: raw shrinks first", crate::textfmt::human_bytes(self.min_need))
        })
    }
}

// ---------------------------------------------------------------- deletions

/// What a category loses at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Deleted {
    pub files: usize,
    pub bytes: u64,
    /// the end of the newest file deleted: everything older goes
    pub before: i64,
}

/// What the plan `p` deletes at once on top of what the settings in use
/// would: files past its time retention ([`Plan::time`]), then whole
/// files by the budget rule (crate::budget::plan). None without the files.
pub fn deletions(input: &Input, p: &Plan) -> Option<[Deleted; 3]> {
    let now_del = run_deletions(input, &input.current(), &input.current_time())?;
    let mut out = [Deleted::default(); 3];
    // by file, not by count: a different file can go instead of one
    for (c, f) in run_deletions(input, &p.effective(), &p.time())?.into_iter().filter(|g| !now_del.contains(g)) {
        out[c].files += 1;
        out[c].bytes += f.size;
        out[c].before = out[c].before.max(f.end);
    }
    Some(out)
}

/// The files `st` deletes with time retention `time`: (category, file).
fn run_deletions(input: &Input, st: &Storage, time: &[i64; 3]) -> Option<Vec<(usize, DataFile)>> {
    let cats = input.cats.as_ref()?;
    let now = input.now;
    let mut out = Vec::new();
    let gone = |out: &mut Vec<(usize, DataFile)>, c: usize, f: &DataFile| out.push((c, f.clone()));
    let mut left: [Cat; 3] = cats.clone();
    for (c, cat) in left.iter_mut().enumerate() {
        cat.retention = st.retention[c];
        let cutoff = now.saturating_sub(time[c]);
        // the tiers drop a chunk whose end is at or before the cutoff (store::apply_retention)
        let (old, keep): (Vec<DataFile>, Vec<DataFile>) = cat.files.drain(..).partition(|f| f.end <= cutoff);
        for f in &old {
            gone(&mut out, c, f);
        }
        cat.files = keep;
    }
    let mut del = Vec::new();
    budget::plan(&left, &st.budgets, now, |c, f| del.push((c, f)));
    for (c, f) in del {
        gone(&mut out, c, &left[c].files[f]);
    }
    Some(out)
}

/// "deletes 4.2 MiB older than 12 d" (empty when nothing).
pub fn deleted_line(d: &Deleted, now: i64) -> String {
    if d.files == 0 {
        return String::new();
    }
    let age = now.saturating_sub(d.before).max(0);
    let when = if age >= DAY { format!("{} d", age / DAY) } else { format!("{} h", (age / 3600).max(1)) };
    format!("deletes {} older than {when}", crate::textfmt::human_bytes(d.bytes as f64))
}

/// The `u` request for writing `st` with the marks `auto`: every key, so
/// the file ends up as planned whatever it held.
pub fn settings(st: &Storage, auto: StorageAuto) -> wire::Settings {
    let mut s = wire::Settings::default();
    s.retention = st.retention.map(Some);
    s.budget = st.budgets.cat.map(Some);
    s.total = Some(st.budgets.total);
    s.total_auto = auto.total;
    s.auto = auto.budget;
    s.retention_auto = auto.retention;
    s
}

/// Apply a `u` request to the settings `old`: what changes, and whose
/// each setting is (as it was for those not set).
pub fn apply_settings(old: &Storage, old_auto: StorageAuto, s: &wire::Settings) -> (Storage, StorageAuto) {
    let mut st = *old;
    let mut auto = old_auto;
    for c in 0..3 {
        if let Some(r) = s.retention[c] {
            st.retention[c] = r;
            auto.retention[c] = s.retention_auto[c];
        }
        if let Some(b) = s.budget[c] {
            st.budgets.cat[c] = b;
            auto.budget[c] = s.auto[c];
        }
    }
    if s.total_auto {
        st.budgets.total = None;
        auto.total = true;
    } else if let Some(t) = s.total {
        st.budgets.total = t;
        auto.total = false;
    }
    (st, auto)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_796_601_600;

    fn usage(per_day: [Option<f64>; 3], ret_days: [i64; 3]) -> [Usage; 4] {
        let mut u: [Usage; 4] = Default::default();
        for c in 0..3 {
            u[c] = Usage { files: 0, bytes: 0, oldest: 0, per_day: per_day[c], retention: ret_days[c] * DAY, budget: None };
        }
        u
    }

    /// gpu-box-like growth: raw 3 MiB, 1m 300 KiB, 15m 20 KiB a day
    fn host(fs: Option<(u64, u64)>) -> Input {
        let mut i = Input::from_usage(usage([Some(3.0 * MB as f64), Some(300.0 * 1024.0), Some(20.0 * 1024.0)], [30, 730, 3650]), false, NOW);
        i.fs = fs.map(|(size, free)| Fs { mount: "/".into(), size, free });
        i
    }

    #[test]
    fn notches_step_and_stop() {
        use Total::{Off, Size};
        assert_eq!(NOTCHES.map(budget::fmt_size).join(" "), "8M 16M 32M 64M 128M 256M 512M 1G 2G 4G 8G", "powers of two, in MiB and GiB");
        assert_eq!(step_total(Some(GB), 1), Size(2 * GB));
        assert_eq!(step_total(Some(256 * MB), -1), Size(128 * MB));
        assert_eq!(step_total(Some(8 * MB), -1), Size(8 * MB), "the first notch is the least");
        assert_eq!(step_total(Some(8 * GB), 1), Off, "then no limit");
        assert_eq!(step_total(None, 1), Off);
        assert_eq!(step_total(None, -1), Size(8 * GB));
        assert_eq!(step_total(Some(348 * MB), 1), Size(512 * MB), "off a notch: the next one");
        assert_eq!(step_total(Some(348 * MB), -1), Size(256 * MB));
        assert_eq!(step_total(Some(80 * GB), -1), Size(8 * GB));
        assert_eq!((total_at(5), total_at(NO_LIMIT)), (Size(256 * MB), Off));
        // a row's "goes back" along its notches, "uses" along powers of two
        assert_eq!(step_days(0, 14.0, 1), Some(30 * DAY));
        assert_eq!(step_days(0, 14.0, -1), Some(7 * DAY));
        assert_eq!(step_days(0, 21.3, -1), Some(14 * DAY), "off the notches: the nearest that way");
        assert_eq!(step_days(0, 365.0, 1), None, "raw's ceiling");
        assert_eq!(step_days(2, 3650.0, 1), Some(18250 * DAY));
        assert_eq!(step_size(40.0 * MB as f64, 1), Some(64 * MB));
        assert_eq!(step_size(40.0 * MB as f64, -1), Some(32 * MB));
        assert_eq!(step_size(64.0 * MB as f64, 1), Some(128 * MB));
        assert_eq!(step_size(MB as f64, -1), None);
        assert_eq!(step_size(0.0, 1), Some(MB));
        assert_eq!(slider_pos(Some(8.0 * MB as f64)), 0.0);
        assert_eq!(slider_pos(Some(GB as f64)), 7.0);
        assert!((slider_pos(Some(700.0 * MB as f64)) - 6.45).abs() < 0.01);
        assert_eq!(slider_pos(Some(1.0)), 0.0);
        assert_eq!(slider_pos(None), 11.0);
        assert!(slider_pos(Some(1e15)) < 11.0);
        assert_eq!((size_label(Some(256 * MB)), size_label(None)), ("256M".to_string(), "no limit".to_string()));
        assert_eq!(
            [0.5, 1.0, 14.2, 180.0, 365.0, 730.0, 547.5, 3650.0].map(goes_back_text),
            ["12 hours", "1 day", "14 days", "180 days", "1 year", "2 years", "1.5 years", "10 years"]
        );
        assert_eq!([40.3 * MB as f64, 9.44 * MB as f64, 187.2 * MB as f64, 1.25 * GB as f64].map(uses_text), ["40 MiB", "9.4 MiB", "187 MiB", "1.2 GiB"]);
        assert_eq!(names_every(2.0)[0], "every 2 s");
        assert_eq!(names_every(0.5)[0], "every 0.5 s");
        assert_eq!(names_every(0.0)[0], "raw samples");
        assert_eq!(
            (
                crate::textfmt::fmt_days(12.7),
                crate::textfmt::fmt_days(0.5),
                crate::textfmt::fmt_days(3650.0),
                crate::textfmt::fmt_days(1095.0),
                crate::textfmt::fmt_days(400.0)
            ),
            ("12 d".into(), "12 h".into(), "10 y".into(), "3 y".into(), "1.1 y".into())
        );
        assert_eq!(
            (crate::textfmt::fmt_ret(30 * DAY), crate::textfmt::fmt_ret(730 * DAY), crate::textfmt::fmt_ret(5400), crate::textfmt::fmt_ret(400 * DAY)),
            ("30 d".into(), "2 y".into(), "90 m".into(), "1.1 y".into())
        );
    }

    /// `bedside storage --target` with the size ★auto comes to now fixes
    /// it: the limit is the user's, the rows keep their sizes. (The slider
    /// back at its start means ★auto again.)
    #[test]
    fn a_target_equal_to_the_automatic_limit_is_fixed() {
        let mut i = host(Some((2 << 40, 1 << 40)));
        i.usage[3].budget = Some(256 * MB);
        i.marks = StorageAuto::default();
        let auto = Choice::current(&i);
        let mut slider = auto;
        slider.set_limit(&i, Total::Size(256 * MB));
        assert_eq!(slider.total, Total::Auto);
        let mut c = auto;
        assert_eq!(c.fix_limit(&i, 256 * MB), None);
        assert_eq!((c.total, changes(&i, &c)), (Total::Size(256 * MB), true));
        let (a, b) = (plan(&i, &auto), plan(&i, &c));
        for (x, y) in a.rows.iter().zip(&b.rows) {
            assert!((x.proj - y.proj).abs() <= MB as f64, "{x:?} {y:?}");
        }
        let (st, marks) = b.storage(&c);
        assert_eq!((st.budgets.total, marks.total), (Some(256 * MB), false));
        // once fixed, the same size again changes nothing
        let mut again = c;
        again.fix_limit(&i, 256 * MB);
        assert_eq!(again.total, Total::Size(256 * MB));
    }

    /// The least limit leaves every row its minimum, also one that is at it
    /// already (written down to whole units it came to 89 of 90 days).
    #[test]
    fn the_least_limit_keeps_whole_minimums() {
        for kib in [200.0, 301.3, 307.2, 999.9] {
            let mut i = host(None);
            i.usage[1].per_day = Some(kib * 1024.0);
            i.usage[1].retention = FLOOR_DAYS[1] * DAY;
            i.marks.retention[1] = false;
            let mut c = Choice::current(&i);
            assert!(c.fix_limit(&i, 0).unwrap().contains("every row at its minimum"));
            let p = plan(&i, &c);
            for (r, floor) in p.rows.iter().zip(FLOOR_DAYS) {
                assert!(r.days >= floor as f64, "{kib}: {} of {floor} days", r.days);
            }
            assert!(p.over_limit().is_none(), "{:?}", p.over_limit());
        }
    }

    /// need at default retention: 90 + 214 + 71 ≈ 375 MiB; 10% over it
    /// is 413 MiB, so 512M, unless the disk is small or full. Auto stands
    /// for at most 256M of it.
    #[test]
    fn the_recommendation_follows_need_and_disk() {
        let r = recommend(&host(Some((2 << 40, 1 << 40))));
        assert!((r.need / MB as f64 - 375.2).abs() < 0.5, "{}", r.need / MB as f64);
        assert_eq!((r.bytes(), r.capped, r.estimated), (512 * MB, false, false));
        assert_eq!((r.auto_bytes(), r.auto_notch(), r.auto_capped()), (256 * MB, AUTO_CAP_NOTCH, true));
        assert_eq!(
            rec_line(&host(Some((2 << 40, 1 << 40))), &r),
            "data on / (2.0 TiB, 1.0 TiB free) → 512M; at default retention it needs ~375.2 MiB; auto caps at 256M"
        );
        // a 16 GiB card: 2% is 327 MiB
        let small = host(Some((16 * GB, 12 * GB)));
        let r = recommend(&small);
        assert_eq!((r.bytes(), r.capped, r.auto_bytes(), r.auto_capped()), (256 * MB, true, 256 * MB, false));
        assert!(rec_line(&small, &r).contains("→ 256M, what it can spare") && !rec_line(&small, &r).contains("caps"), "{}", rec_line(&small, &r));
        // nearly full: 10% of 1 GiB free; auto keeps the lower value
        let r = recommend(&host(Some((2 << 40, GB))));
        assert_eq!((r.bytes(), r.auto_bytes()), (64 * MB, 64 * MB));
        // hopeless: never below the first notch
        assert_eq!(recommend(&host(Some((GB, 0)))).bytes(), 8 * MB);
        // no filesystem known (TCP): the need alone
        let r = recommend(&host(None));
        assert_eq!((r.bytes(), r.cap), (512 * MB, None));
        assert!(rec_line(&host(None), &r).starts_with("512M: at default retention it needs ~375.2 MiB"));
        // a need past the last notch: 8G, still a limit
        let mut big = host(None);
        big.usage[0].per_day = Some(400.0 * MB as f64);
        assert_eq!(recommend(&big).bytes(), 8 * GB);
        // a new install: nothing measured, typical growth
        let fresh = Input::from_usage(usage([None; 3], [30, 730, 3650]), true, NOW);
        let r = recommend(&fresh);
        assert!(r.estimated && r.bytes() == 512 * MB && auto_total(&fresh) == 256 * MB, "{r:?}");
        assert!(rec_line(&fresh, &r).contains("estimated until growth is measured"));
        // only raw measured: the others scale from it
        let half = Input::from_usage(usage([Some(MB as f64), None, None], [30, 730, 3650]), true, NOW);
        assert_eq!(half.rates()[1], (0.1 * MB as f64, true));
    }

    /// A Mac's growth (raw 2.8 MiB, 1m 256 KiB, 15m 6.8 KiB a
    /// day) needs ~291 MiB at the default retention: 512M recommended,
    /// auto 256M. Raw gives up the difference: about two and a half weeks of
    /// it, the rest at their defaults.
    #[test]
    fn a_mac_at_the_auto_cap() {
        let mut i = Input::from_usage(usage([Some(2.8 * MB as f64), Some(256.0 * 1024.0), Some(6.8 * 1024.0)], [30, 730, 3650]), true, NOW);
        i.fs = Some(Fs { mount: "/".into(), size: 2 << 40, free: 1 << 40 });
        let r = recommend(&i);
        assert!((r.need / MB as f64 - 290.7).abs() < 0.1, "{}", r.need / MB as f64);
        assert_eq!((r.bytes(), auto_total(&i)), (512 * MB, 256 * MB));
        let p = plan(&i, &Choice::current(&i));
        assert_eq!((p.total, days(&p)), (Some(256 * MB), [30, 730, 3650]));
        assert_eq!(p.rows.map(|r| r.budget.is_some()), [true, false, false], "raw alone pays");
        assert_eq!(p.rows[0].budget, Some(49 * MB));
        assert_eq!(p.rows.map(|r| r.days.floor() as i64), [17, 730, 3650]);
    }

    /// Every row the planner's.
    fn free() -> Choice {
        Choice::auto()
    }

    /// The planner's split of `total` bytes (None: no limit).
    fn split(i: &Input, ch: &Choice, total: Option<u64>) -> Plan {
        plan_split(i, ch, total)
    }

    fn days(p: &Plan) -> [i64; 3] {
        p.rows.map(|r| r.retention / DAY)
    }

    /// Past what the default retention needs (375M), the planner's
    /// retention grows by one factor until the history settles at the
    /// total less 10%, each tier up to its ceiling; the rows get no
    /// budgets of their own. (★auto's split; a limit edit scales it.)
    #[test]
    fn spare_space_extends_retention() {
        let i = host(None);
        // no limit: the defaults
        let p = split(&i, &free(), None);
        assert_eq!((days(&p), p.factor, p.total), ([30, 730, 3650], 1.0, None));
        // 1G: 931M to fill, 375M per default's worth: ×2.48
        let p = split(&i, &free(), Some(GB));
        assert!((p.factor - 2.481).abs() < 0.01, "{}", p.factor);
        assert_eq!(days(&p), [74, 1811, 9057]);
        assert!(p.rows.iter().all(|r| r.budget.is_none() && r.auto && r.ret_auto));
        // the planned keeps fill the total less 10%; past them files stay
        // until the total needs the room: the history grows to the total
        assert!(p.steady == GB as f64, "{}", p.steady / MB as f64);
        assert_eq!(p.rows.map(|r| r.days.round() as i64), [74, 1811, 9057], "history is the whole retention");
        // auto: the recommended 512M capped at 256M, under the 375M the
        // defaults need: the retention stays, raw's budget shortens it
        let p = plan(&i, &free());
        assert_eq!((p.total, p.total_auto, days(&p)), (Some(256 * MB), true, [30, 730, 3650]));
        assert_eq!(p.rows.map(|r| r.budget.is_some()), [true, true, false]);
        // 2G: 1m and 15m almost at their ceilings
        assert_eq!(days(&split(&i, &free(), Some(2 * GB))), [148, 3622, 18114]);
        // 5G: every tier at its ceiling, settling at ~2.5G (the rest is unused: a limit, not reserved)
        let p = split(&i, &free(), Some(5 * GB));
        assert_eq!(days(&p), CEILING_DAYS);
        assert!((p.steady / MB as f64 - 2520.8).abs() < 2.0, "{}", p.steady / MB as f64);
        let (st, m) = plan(&i, &free()).storage(&free());
        assert_eq!((st.budgets.total, m), (None, StorageAuto::default()), "auto is written as auto, not as its size");
        // the time pass: the ceiling for the planner's under a total (the
        // total decides), the retention as set otherwise
        assert_eq!(p.time(), CEILING_DAYS.map(|d| d * DAY));
        assert_eq!(plan(&i, &free()).time(), CEILING_DAYS.map(|d| d * DAY));
        assert_eq!(split(&i, &free(), None).time(), [30, 730, 3650].map(|d| d * DAY));
    }

    /// Rows set by hand keep their retention and budget; the others grow
    /// into what is left.
    #[test]
    fn pinned_rows_stay_and_the_rest_grow() {
        let i = host(None);
        let mut ch = free();
        ch.retention[0] = Some(7 * DAY);
        let p = split(&i, &ch, Some(GB));
        assert_eq!((p.rows[0].retention, p.rows[0].ret_auto, p.rows[0].set), (7 * DAY, false, true));
        assert!(p.rows[1].retention > 1811 * DAY, "the others take raw's room: {}", p.rows[1].retention / DAY);
        assert_eq!(p.time()[0], 7 * DAY, "set by hand: a time limit");
        // a budget set by hand caps its row's cost
        let mut ch = free();
        ch.pinned[1] = Some(Some(100 * MB));
        let p = split(&i, &ch, Some(GB));
        assert_eq!((p.rows[1].budget, p.rows[1].auto), (Some(100 * MB), false));
        assert!(p.rows[0].retention > 74 * DAY, "{}", p.rows[0].retention / DAY);
        // below the default need the retention stays and budgets cut raw first
        let p = split(&i, &free(), Some(350 * MB));
        assert_eq!((days(&p), p.factor), ([30, 730, 3650], 1.0));
        assert_eq!(p.rows.map(|r| r.budget.is_some()), [true, false, false]);
        // a budget alone: its retention follows (64M of 3 MiB a day: 22 d)
        let mut ch = free();
        ch.pinned[0] = Some(Some(64 * MB));
        let p = split(&i, &ch, Some(GB));
        assert_eq!((p.rows[0].budget, p.rows[0].retention, p.rows[0].ret_auto), (Some(64 * MB), 22 * DAY, true));
        assert!((p.rows[0].days - 21.33).abs() < 0.01 && p.rows[0].proj == 64.0 * MB as f64, "{:?}", p.rows[0]);
    }

    /// The auto plan of `host`, its row sizes and its limit.
    fn auto_sizes(i: &Input) -> ([f64; 3], u64) {
        let p = plan(i, &free());
        (p.rows.map(|r| r.proj), p.total.unwrap())
    }

    /// A row edit sets that row; the others stay as they are and the
    /// limit becomes their sum, up or down.
    #[test]
    #[allow(clippy::needless_range_loop)]
    fn a_row_edit_sets_the_limit() {
        let i = host(None);
        let names = names_every(2.0);
        let (before, limit) = auto_sizes(&i);
        assert_eq!(limit, 256 * MB);
        // every 2 s back 90 days: 270M of raw, the rest as they were
        let mut ch = free();
        ch.edit_row(&i, 0, RowVal::Days(90 * DAY));
        let p = plan(&i, &ch);
        assert!((p.rows[0].proj / MB as f64 - 270.0).abs() < 0.01, "{}", p.rows[0].proj / MB as f64);
        for c in 1..3 {
            assert!((p.rows[c].proj - before[c]).abs() < 1.0, "row {c} stays: {} {}", p.rows[c].proj, before[c]);
        }
        let sum: f64 = p.rows.iter().map(|r| r.proj).sum();
        assert_eq!(p.total, Some(ceil_mib(sum)), "the limit is the rows' sum, written exactly (whole MiB)");
        assert!(p.total.unwrap() > limit);
        assert_eq!(p.rows.map(|r| r.set), [true, false, false]);
        let t = p.total_text(&ch, &names);
        assert_eq!(t, format!("{} (set by every 2 s 90 d)", size_label(p.total)));
        // down: back 3 days (auto gives it its week), and the limit drops
        // below auto's
        let mut down = free();
        down.edit_row(&i, 0, RowVal::Days(3 * DAY));
        let q = plan(&i, &down);
        assert!(q.total.unwrap() < limit, "{:?}", q.total);
        // by size: 64M of raw is 21 days; the limit follows
        let mut sz = free();
        sz.edit_row(&i, 0, RowVal::Size(64 * MB));
        let q = plan(&i, &sz);
        assert_eq!((q.rows[0].budget, q.rows[0].days.round()), (Some(64 * MB), 21.0));
        assert_eq!(q.total_text(&sz, &names), format!("{} (set by every 2 s 64M)", size_label(q.total)));
        // a second row edit keeps the first
        sz.edit_row(&i, 1, RowVal::Days(365 * DAY));
        let q = plan(&i, &sz);
        assert_eq!((q.rows[0].budget, q.rows[1].retention, q.rows.map(|r| r.set)), (Some(64 * MB), 365 * DAY, [true, true, false]));
        // written: every row with its value, the rows not set marked, the
        // limit as a size; read back, the same plan
        let (st, m) = p.storage(&ch);
        assert_eq!((st.budgets.total, m.total, m.retention, m.budget), (p.total, false, [false, true, true], [false, true, true]));
        let back = Choice::configured(&st, m);
        let pb = plan(&i, &back);
        assert_eq!((pb.total, pb.rows.map(|r| r.set)), (p.total, p.rows.map(|r| r.set)));
        for c in 0..3 {
            assert!((pb.rows[c].proj - p.rows[c].proj).abs() < MB as f64, "{c}: {} {}", pb.rows[c].proj, p.rows[c].proj);
        }
    }

    /// A limit edit scales every row's size by the same ratio, set or
    /// not, each staying set or auto.
    #[test]
    #[allow(clippy::needless_range_loop)]
    fn a_limit_edit_scales_every_row() {
        let i = host(None);
        let (before, _) = auto_sizes(&i);
        let mut ch = free();
        assert_eq!(ch.set_limit(&i, Total::Size(512 * MB)), None);
        let p = plan(&i, &ch);
        assert_eq!(p.total, Some(512 * MB));
        for c in 0..3 {
            assert!((p.rows[c].proj - 2.0 * before[c]).abs() <= MB as f64, "row {c}: {} → {}", before[c], p.rows[c].proj);
        }
        assert_eq!(p.rows.map(|r| r.set), [false; 3]);
        // a row set by hand scales too, and stays set
        let mut ch = free();
        ch.edit_row(&i, 0, RowVal::Days(30 * DAY));
        let s0 = plan(&i, &ch);
        let t0 = s0.total.unwrap();
        ch.set_limit(&i, Total::Size(t0 / 2));
        let p = plan(&i, &ch);
        assert!((p.rows[0].proj - 0.5 * s0.rows[0].proj).abs() <= MB as f64, "{}", p.rows[0].proj / s0.rows[0].proj);
        assert_eq!(p.rows.map(|r| r.set), [true, false, false]);
        assert_eq!(ch.by, None, "a limit edit is the last edit");
        // with no limit the rows stay
        let mut off = free();
        off.set_limit(&i, Total::Off);
        let p = plan(&i, &off);
        assert_eq!(p.total, None);
        for c in 0..3 {
            assert!((p.rows[c].proj - before[c]).abs() < 1.0);
        }
    }

    /// A row that would cross its minimum or ceiling stops there and the
    /// others share the difference in proportion; with every row at an
    /// edge the limit stops too, and says so.
    #[test]
    #[allow(clippy::needless_range_loop)]
    fn a_limit_edit_clamps_and_shares() {
        let i = host(None);
        let (before, limit) = auto_sizes(&i);
        let rates = i.rates().map(|r| r.0);
        let lo: [f64; 3] = std::array::from_fn(|c| (rates[c] * FLOOR_DAYS[c] as f64).min(before[c]));
        // 96M: raw falls to its week, the others share what it cannot give
        let mut ch = free();
        assert_eq!(ch.set_limit(&i, Total::Size(96 * MB)), None);
        let p = plan(&i, &ch);
        let ratio = 96.0 * MB as f64 / limit as f64;
        assert!((p.rows[0].proj - lo[0]).abs() <= MB as f64, "raw at its minimum: {} {}", p.rows[0].proj, lo[0]);
        assert!((p.rows[0].days - 7.0).abs() < 0.2, "{}", p.rows[0].days);
        let r1 = p.rows[1].proj / before[1];
        assert!(r1 < ratio, "1m gives more than the ratio: {r1} {ratio}");
        let r2 = p.rows[2].proj / before[2];
        assert!((r2 - r1).abs() < 0.03 || (p.rows[2].proj - lo[2]).abs() < 1024.0, "row 2: the same ratio {r2} {r1}");
        let sum: f64 = p.rows.iter().map(|r| r.proj).sum();
        let target: f64 = before.iter().sum::<f64>() * ratio;
        assert!((sum - target).abs() < 2.0 * MB as f64, "the sizes still add up: {sum} {target}");
        // 32M: below every minimum (~54.5M): the limit stops there
        let mut ch = free();
        let m = ch.set_limit(&i, Total::Size(32 * MB));
        let p = plan(&i, &ch);
        let edge = p.total.unwrap();
        assert!(edge > 32 * MB && edge < 64 * MB, "{edge}");
        assert_eq!(m, Some(format!("disk limit can't go below {}: every row at its minimum", size_label(Some(edge)))));
        for c in 0..3 {
            assert!((p.rows[c].proj - lo[c]).abs() <= MB as f64, "row {c} at its minimum");
        }
        // 8G: past every ceiling (~2.5G): stops there
        let mut ch = free();
        let m = ch.set_limit(&i, Total::Size(8 * GB));
        let p = plan(&i, &ch);
        assert!(m.is_some_and(|m| m.starts_with("disk limit can't go above ") && m.ends_with("every row at its ceiling")));
        assert_eq!(p.rows.map(|r| r.days.round() as i64), CEILING_DAYS);
    }

    /// Down and back up gives the same split exactly; back to where the
    /// run started gives the starting choice (★auto) back.
    #[test]
    fn a_limit_edit_round_trips_without_drift() {
        let i = host(None);
        let mut ch = free();
        ch.set_limit(&i, Total::Size(GB));
        let at_1g = ch;
        for t in [128 * MB, 64 * MB, 16 * MB, 8 * GB, 512 * MB, GB] {
            ch.set_limit(&i, Total::Size(t));
        }
        assert_eq!(ch, at_1g, "the same choice at 1G, sizes to the byte");
        ch.set_limit(&i, Total::Size(256 * MB));
        assert_eq!(ch, free(), "auto's own limit: auto again");
        // after a row edit the run starts there
        let mut ch = free();
        ch.edit_row(&i, 0, RowVal::Days(90 * DAY));
        let start = ch;
        let t = plan(&i, &ch).total.unwrap();
        ch.set_limit(&i, Total::Size(2 * GB));
        ch.set_limit(&i, Total::Size(64 * MB));
        ch.set_limit(&i, Total::Size(t));
        assert_eq!(ch, start);
    }

    /// What an edit does not touch stays as it is: a row its budget
    /// limits keeps its size, a hand-written file under a size is not
    /// "changed" by opening it, and sizes it holds are not rounded; rows
    /// at their minimum (whole units) still fit the limit.
    #[test]
    #[allow(clippy::needless_range_loop)]
    fn untouched_rows_and_configs_stay_as_they_are() {
        let i = host(None);
        let def = default_retention();
        // raw 30 d with an 89M budget (29.7 d): editing 1m keeps raw's 89M
        let mut st = Storage { retention: def, budgets: Budgets { cat: [Some(89 * MB), None, None], total: Some(GB) } };
        let mut ch = Choice::configured(&st, StorageAuto { total: false, ..StorageAuto::default() });
        ch.edit_row(&i, 1, RowVal::Days(365 * DAY));
        let p = plan(&i, &ch);
        assert_eq!((p.rows[0].budget, p.rows[0].proj), (Some(89 * MB), 89.0 * MB as f64));
        // `[retention] raw = 7` and `total = "1G"`: as written, nothing to write
        st.budgets.cat[0] = None;
        st.retention[0] = 7 * DAY;
        let mut j = i.clone();
        j.marks = StorageAuto { total: false, budget: [true; 3], retention: [false, true, true] };
        j.set_current(&st);
        assert!(!changes(&j, &Choice::current(&j)));
        // a 10.5M budget of the file's own stays 10.5M
        st.budgets.cat[0] = Some(10 * MB + MB / 2);
        j.set_current(&st);
        let ch = Choice::current(&j);
        assert!(!changes(&j, &ch));
        assert_eq!(plan(&j, &ch).storage(&ch).0.budgets.cat[0], Some(10 * MB + MB / 2));
        // [40, 50, 30] MiB under 128M growing [3.1, 0.3, 0.02]
        // MiB a day, to 60M: the budgets add up to no more than it
        let mut k = Input::from_usage(usage([3.1, 0.3, 0.02].map(|d| Some(d * MB as f64)), [30, 730, 3650]), false, NOW);
        let st = Storage { retention: CEILING_DAYS.map(|d| d * DAY), budgets: Budgets { cat: [40, 50, 30].map(|m| Some(m * MB)), total: Some(128 * MB) } };
        k.set_current(&st);
        let mut ch = Choice::current(&k);
        ch.set_limit(&k, Total::Size(60 * MB));
        let p = plan(&k, &ch);
        let sum: u64 = p.rows.iter().map(|r| r.budget.unwrap()).sum();
        assert!(sum <= p.total.unwrap(), "{sum} {:?}", p.total);
        assert!(p.over_limit().is_none());
    }

    /// `a` on a row: under ★auto the planner's again; under a size the
    /// planner splits the limit (unchanged) among the rows not set.
    #[test]
    fn a_gives_a_row_back() {
        let i = host(None);
        let mut ch = free();
        ch.retention[2] = Some(30 * DAY);
        ch.set[2] = true;
        ch.row_auto(&i, 2);
        assert_eq!(ch, free());
        let mut ch = free();
        ch.edit_row(&i, 0, RowVal::Days(90 * DAY));
        ch.edit_row(&i, 1, RowVal::Days(365 * DAY));
        let t = plan(&i, &ch).total;
        ch.row_auto(&i, 0);
        let p = plan(&i, &ch);
        assert_eq!((p.total, p.rows.map(|r| r.set)), (t, [false, true, false]));
        assert_eq!(p.rows[1].retention, 365 * DAY, "the row set stays");
        let sum: f64 = p.rows.iter().map(|r| r.proj).sum();
        assert!(sum <= t.unwrap() as f64 + 1.0 && sum > 0.8 * t.unwrap() as f64, "the planner fills the limit: {sum}");
        // the limit to ★auto: everything the planner's
        ch.set_limit(&i, Total::Auto);
        assert_eq!(ch, free());
    }

    /// A config by hand: ★auto replans the `# auto` rows and keeps the
    /// others; a size applies every row as written.
    #[test]
    fn a_config_is_applied_as_written() {
        let i = host(None);
        let def = default_retention();
        // `total = "1G"` alone: the default retention, a 1G limit
        let st = Storage { retention: def, budgets: Budgets { cat: [None; 3], total: Some(GB) } };
        let marks = StorageAuto { total: false, ..StorageAuto::default() };
        let p = plan(&i, &Choice::configured(&st, marks));
        assert_eq!((p.total, days(&p), p.rows.map(|r| r.set)), (Some(GB), [30, 730, 3650], [false; 3]));
        assert_eq!(p.time(), def, "as written: time limits");
        // ★auto with raw kept 90 d by hand: raw keeps it, the others share
        // what is left of auto's 256M (over it: said)
        let mut st2 = st;
        st2.retention[0] = 90 * DAY;
        let marks = StorageAuto { retention: [false, true, true], ..StorageAuto::default() };
        let p = plan(&i, &Choice::configured(&st2, marks));
        assert_eq!((p.total, p.rows[0].retention, p.rows[0].set), (Some(256 * MB), 90 * DAY, true));
        assert!(p.over_limit().is_some_and(|m| m.contains("more than the 256M limit")), "{:?}", p.over_limit());
    }

    /// The daemon's view: the config's settings resolved against the
    /// files, re-evaluated as growth and the disk change.
    #[test]
    fn resolving_follows_the_machine() {
        let dir = crate::store::TmpDir::new("plan-resolve");
        let hour = NOW - NOW % 3600;
        let raw = dir.0.join("raw");
        sys::mkdirp(&raw).unwrap();
        // 768 KiB a day of raw: ~97M at the defaults, auto 128M
        for h in 0..30 {
            std::fs::write(raw.join(crate::store::chunk_name(hour - (30 - h) * 3600)), vec![0u8; 32 << 10]).unwrap();
        }
        let cfg = crate::config::Config::default();
        let conf = Storage::of(&cfg);
        let (input, r) = resolve(&dir.0, &dir.0.join("none.toml"), &conf, cfg.storage_auto, NOW);
        assert!(r.auto.total && r.st.budgets.total == Some(r.rec.auto_bytes()));
        assert_eq!(input.current(), r.st, "the input carries what it resolved");
        assert!(r.st.retention[0] > 30 * DAY, "spare room extends raw: {}", r.st.retention[0] / DAY);
        assert_eq!(r.time, CEILING_DAYS.map(|d| d * DAY));
        assert!(r.total_text().ends_with(" (auto)") && r.retention_text().starts_with("raw "), "{}", r.retention_text());
        // four times the growth: the same disk, a bigger total
        for h in 0..30 {
            std::fs::write(raw.join(crate::store::chunk_name(hour - (30 - h) * 3600)), vec![0u8; 128 << 10]).unwrap();
        }
        let (_, r2) = resolve(&dir.0, &dir.0.join("none.toml"), &conf, cfg.storage_auto, NOW);
        assert!(r2.rec.need > r.rec.need * 3.0 && r2.st.budgets.total >= r.st.budgets.total, "{:?} {:?}", r.rec, r2.rec);
        // raw kept a year by hand under auto: it keeps it, under auto's limit
        let mut pinned = conf;
        pinned.retention[0] = 365 * DAY;
        let marks = StorageAuto { retention: [false, true, true], ..cfg.storage_auto };
        let (_, r4) = resolve(&dir.0, &dir.0.join("none.toml"), &pinned, marks, NOW);
        assert_eq!((r4.st.budgets.total, r4.st.retention[0], r4.time[0]), (r2.st.budgets.total, 365 * DAY, 365 * DAY));
        // total "off" and the retention by hand: as written, time limits
        let marks = StorageAuto { total: false, budget: [true; 3], retention: [false; 3] };
        let (_, r3) = resolve(&dir.0, &dir.0.join("none.toml"), &conf, marks, NOW);
        assert_eq!((r3.st.budgets.total, r3.st.retention, r3.time), (None, conf.retention, conf.retention));
    }

    #[test]
    fn a_smaller_total_cuts_raw_first_then_1m() {
        let i = host(None);
        let p = split(&i, &free(), Some(450 * MB));
        assert!(p.rows.iter().all(|r| r.budget.is_none()), "450M holds 375M");
        let p = split(&i, &free(), Some(350 * MB));
        assert_eq!(p.rows.map(|r| r.budget.is_some()), [true, false, false], "raw loses first");
        assert!((p.rows[0].days - 21.5).abs() < 1.0, "{}", p.rows[0].days);
        let p = split(&i, &free(), Some(250 * MB));
        assert_eq!(p.rows.map(|r| r.budget.is_some()), [true, true, false]);
        assert_eq!(p.rows[0].days.round(), 7.0, "raw at its floor");
        assert!(p.rows[1].days > 90.0 && p.rows[1].days < 730.0, "{}", p.rows[1].days);
        assert!(p.below_minimum().is_none() && p.steady <= 250.0 * MB as f64);
        // below the minimum retention (~54.5 MiB): the floors too go
        // raw first, then 1m; 15m keeps its floor, and the page says
        // what the minimum needs
        let p = split(&i, &free(), Some(25 * MB));
        assert!(p.rows.iter().all(|r| r.budget.is_some()));
        let sum: u64 = p.rows.iter().map(|r| r.budget.unwrap()).sum();
        assert!(sum <= 25 * MB, "{sum}");
        assert!(p.rows[0].days < 0.1 && p.rows[1].days < 90.0 && p.rows[1].days > 50.0, "{:?}", p.rows.map(|r| r.days));
        assert_eq!(p.rows[2].days.round() as i64, 365);
        assert_eq!(p.below_minimum().as_deref(), Some("below the minimum retention (raw 7 d, 1m 90 d, 15m 1 y), which needs ~54.5 MiB: raw shrinks first"));
    }

    #[test]
    fn rows_set_by_hand_stay_and_the_rest_rebalance() {
        let i = host(None);
        let mut ch = free();
        ch.pinned[0] = Some(Some(100 * MB));
        let p = split(&i, &ch, Some(250 * MB));
        assert_eq!((p.rows[0].budget, p.rows[0].auto), (Some(100 * MB), false));
        assert_eq!((p.rows[0].days.round(), p.rows[0].retention), (33.0, 34 * DAY), "100M holds 33 d of raw; its retention follows");
        assert!(p.rows[1].budget.is_some() && p.rows[1].days < 500.0, "1m pays for it");
        // a longer retention by hand needs more: 1m at 5 y
        let mut ch = free();
        ch.retention[1] = Some(1825 * DAY);
        let p = split(&i, &ch, Some(GB));
        assert!(p.rows.iter().all(|r| r.budget.is_none()) && (p.rows[1].need / MB as f64 - 534.0).abs() < 1.0);
        // the current settings under a size: every row as written, the
        // rows without the mark set
        let mut j = host(None);
        j.usage[0].budget = Some(64 * MB);
        j.usage[1].budget = Some(32 * MB);
        j.usage[3].budget = Some(GB);
        j.marks.budget[0] = false;
        j.marks.retention = [true, false, true];
        let c = Choice::current(&j);
        assert_eq!((c.total, c.pinned, c.set), (Total::Size(GB), [Some(Some(64 * MB)), Some(Some(32 * MB)), Some(None)], [true, true, false]));
        assert_eq!(c.retention, [30, 730, 3650].map(|d| Some(d * DAY)));
        // under ★auto the marked are the planner's
        j.marks.total = true;
        let c = Choice::current(&j);
        assert_eq!((c.total, c.pinned, c.set), (Total::Auto, [Some(Some(64 * MB)), None, None], [true, true, false]));
        assert_eq!(c.retention, [None, Some(730 * DAY), None]);
        // what changes: whose a setting is, or a value set by hand; not
        // the planner's values (the daemon keeps them up to date)
        assert!(!changes(&j, &Choice::current(&j)));
        let mut ch = Choice::current(&j);
        ch.retention[1] = None;
        assert!(changes(&j, &ch));
        let mut ch = Choice::current(&j);
        ch.set_limit(&j, Total::Size(GB));
        assert!(changes(&j, &ch));
        j.marks = StorageAuto { total: false, budget: [false, false, true], retention: [false, false, true] };
        assert!(!changes(&j, &Choice::current(&j)), "under a size, as written: nothing");
    }

    fn file(start: i64, end: i64, size: u64) -> DataFile {
        DataFile { name: String::new(), start, end, size, keep: false }
    }

    #[test]
    fn deletions_count_retention_then_budgets() {
        let mut i = host(None);
        let del = |i: &Input, ch: &Choice| deletions(i, &plan(i, ch));
        assert!(del(&i, &Choice::literal(&i)).is_none(), "no files: no preview");
        let hour = NOW - NOW % 3600;
        // raw: 20 days of hourly files of 1 MiB, the newest kept
        let mut raw: Vec<DataFile> = (0..480).map(|h| file(hour - (480 - h) * 3600, hour - (479 - h) * 3600, MB)).collect();
        raw.last_mut().unwrap().keep = true;
        let cat = |_name, span, retention, files| Cat { dir: PathBuf::new(), span, retention, files };
        i.cats = Some([
            cat("raw", 3600, 30 * DAY, raw),
            cat("1m", DAY, 730 * DAY, vec![file(NOW - 100 * DAY, NOW - 99 * DAY, 10)]),
            cat("15m", 7 * DAY, 3650 * DAY, vec![]),
        ]);
        let mut ch = Choice::literal(&i);
        assert_eq!(del(&i, &ch), Some([Deleted::default(); 3]), "nothing changes: nothing goes");
        // raw kept 7 days: 13 days of files go by retention
        ch.retention[0] = Some(7 * DAY);
        let d = del(&i, &ch).unwrap();
        assert_eq!((d[0].files, d[0].bytes), (13 * 24, 13 * 24 * MB));
        assert_eq!(deleted_line(&d[0], NOW), "deletes 312.0 MiB older than 7 d");
        // and a 100 MiB budget: the newest 100 hours stay
        ch.pinned[0] = Some(Some(100 * MB));
        let d = del(&i, &ch).unwrap();
        assert_eq!(d[0].files, 380);
        assert_eq!(deleted_line(&d[0], NOW), "deletes 380.0 MiB older than 4 d");
        // 1m at 30 days: its old day goes
        ch.retention[1] = Some(30 * DAY);
        assert_eq!(del(&i, &ch).unwrap()[1].files, 1);
        assert_eq!(deleted_line(&Deleted::default(), NOW), "");
        // a different file going counts even when as many go: a wider
        // file (oldest start) by a budget instead of a day file by retention
        let mut month = file(NOW - 60 * DAY, NOW - 30 * DAY, 10);
        month.name = "month".into();
        let mut day = file(NOW - 50 * DAY, NOW - 49 * DAY, 10);
        day.name = "day".into();
        let mut newest = file(NOW - DAY, NOW, 1);
        newest.keep = true;
        let mut cats = i.cats.clone().unwrap();
        cats[1] = cat("1m", DAY, 45 * DAY, vec![month, day, newest]);
        i.cats = Some(cats);
        i.usage[1].retention = 45 * DAY;
        let mut ch = Choice::literal(&i);
        ch.retention[1] = Some(365 * DAY);
        ch.pinned[1] = Some(Some(15));
        let d = del(&i, &ch).unwrap();
        assert_eq!((d[1].files, d[1].bytes, d[1].before), (1, 10, NOW - 30 * DAY));
    }

    /// The planner's retention under a total is no time limit: files past
    /// it stay while the total has room, and a smaller total deletes only
    /// what it needs, oldest past their retention first.
    #[test]
    fn a_smaller_total_deletes_no_more_than_it_needs() {
        let mut i = host(None);
        let hour = NOW - NOW % 3600;
        // raw: 60 days of 1 MiB hours (1.4 GiB), now kept 365 d of auto 5G
        let raw: Vec<DataFile> = (0..1440).map(|h| file(hour - (1440 - h) * 3600, hour - (1439 - h) * 3600, MB)).collect();
        let cat = |_name, span, retention, files| Cat { dir: PathBuf::new(), span, retention, files };
        i.cats = Some([cat("raw", 3600, 365 * DAY, raw), cat("1m", DAY, 3650 * DAY, vec![]), cat("15m", 7 * DAY, 18250 * DAY, vec![])]);
        i.usage[0].retention = 365 * DAY;
        i.usage[0].bytes = 1440 * MB;
        i.usage[3].budget = Some(5 * GB);
        assert_eq!(i.current_time()[0], 365 * DAY);
        // 1G: raw's plan is 74 d, but 60 d of it fit: nothing goes
        let p = split(&i, &free(), Some(GB));
        assert_eq!(p.rows[0].retention, 74 * DAY);
        assert_eq!(deletions(&i, &p).unwrap()[0].files, 1440 - 1024, "the total trims to 1G, no further");
        // 250M: raw at a budget of its own (its 7-day floor, 21M)
        let d = deletions(&i, &split(&i, &free(), Some(250 * MB))).unwrap();
        assert!((1415..=1420).contains(&d[0].files), "{:?}", d[0]);
        // 2G holds all 1.4G: nothing goes
        assert_eq!(deletions(&i, &split(&i, &free(), Some(2 * GB))).unwrap()[0].files, 0);
        // growth as fast as the files (24M a day): raw's plan at 2G is
        // shorter than the 60 days there, but the total has room
        let mut j = i.clone();
        j.usage[0].per_day = Some(24.0 * MB as f64);
        let p = split(&j, &free(), Some(2 * GB));
        assert!(p.rows[0].retention < 60 * DAY, "{}", p.rows[0].retention / DAY);
        let i = j;
        assert_eq!(deletions(&i, &p).unwrap()[0].files, 0, "the total has room: the files past raw's plan stay");
    }

    #[test]
    fn facts_carry_the_input_both_ways() {
        let dir = crate::store::TmpDir::new("plan-facts");
        let hour = NOW - NOW % 3600;
        let raw = dir.0.join("raw");
        sys::mkdirp(&raw).unwrap();
        for h in 0..30 {
            std::fs::write(raw.join(crate::store::chunk_name(hour - (30 - h) * 3600)), vec![0u8; 1000]).unwrap();
        }
        let cfg = dir.0.join("config.toml");
        std::fs::write(&cfg, "[budget]\nraw = \"5M\"   # auto\ntotal = \"1G\"\n").unwrap();
        let mut st = Storage::of(&crate::config::Config::default());
        st.budgets.cat[0] = Some(5 * MB);
        st.budgets.total = Some(GB);
        let marks = crate::config::storage_auto_marks(&std::fs::read_to_string(&cfg).unwrap());
        let mut i = Input::gather(&dir.0, &cfg, &st, marks, NOW);
        i.raw_every = 2.0;
        // raw is marked, the others have no line: all the planner's; the total is set
        assert_eq!(i.marks, StorageAuto { total: false, ..StorageAuto::default() });
        assert_eq!((i.usage[0].files, i.usage[0].bytes, i.usage[0].per_day), (30, 30_000, Some(24_000.0)));
        assert!(i.fs.as_ref().is_some_and(|f| f.size > 0 && !f.mount.is_empty()), "{:?}", i.fs);
        let mut text = String::new();
        wire::write(&mut text, &i.to_facts());
        let back = Input::from_facts(&wire::parse(text.as_bytes()));
        assert_eq!((back.usage, back.marks, back.fs.clone(), back.now, back.raw_every), (i.usage, i.marks, i.fs.clone(), NOW, 2.0));
        let files = |x: &Input| {
            x.cats.as_ref().unwrap().iter().map(|c| c.files.iter().map(|f| (f.start, f.end, f.size, f.keep)).collect::<Vec<_>>()).collect::<Vec<_>>()
        };
        assert_eq!(files(&back), files(&i));
        assert_eq!(back.current(), st);
        // settings: every key, and applied onto other settings
        let m = StorageAuto { total: false, budget: [true, false, false], retention: [false, true, true] };
        let s = settings(&st, m);
        let (got, auto) = apply_settings(&Storage::of(&crate::config::Config::default()), StorageAuto::default(), &s);
        assert_eq!((got, auto), (st, m));
        let mut only = wire::Settings::default();
        only.retention[2] = Some(DAY);
        let (got, auto) = apply_settings(&st, m, &only);
        assert_eq!((got.retention[2], got.budgets, auto), (DAY, st.budgets, StorageAuto { retention: [false, true, false], ..m }));
        // total auto
        let (got, auto) = apply_settings(&st, m, &settings(&st, StorageAuto::default()));
        assert_eq!((got.budgets.total, auto), (None, StorageAuto::default()));
    }
}
