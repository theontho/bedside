use super::*;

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
    pub(super) total: Total,
    pub(super) retention: [Option<i64>; 3],
    pub(super) pinned: [Option<Option<u64>>; 3],
    pub(super) set: [bool; 3],
    pub(super) by: Option<(usize, RowVal)>,
    pub(super) sizes: [f64; 3],
    pub(super) limit: f64,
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

    pub(super) fn of(st: &Storage, m: StorageAuto) -> Choice {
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
    pub(super) fn freeze(&mut self, p: &Plan) {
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

    pub(super) fn origin_now(&self, input: &Input) -> Origin {
        let p = plan(input, self);
        let sizes = p.rows.map(|r| r.proj);
        let limit = p.total.map_or_else(|| sizes.iter().sum(), |t| t as f64);
        Origin { total: self.total, retention: self.retention, pinned: self.pinned, set: self.set, by: self.by, sizes, limit }
    }

    pub(super) fn restore(o: &Origin) -> Choice {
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
    pub(super) fn scale_from(&mut self, input: &Input, o: Origin, t: Total) -> Option<String> {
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
pub(super) fn ceil_mib(b: f64) -> u64 {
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
pub(super) fn round_unit(b: f64, up: bool) -> u64 {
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
pub(super) fn round_budget(b: f64) -> u64 {
    let b = b.max(0.0) as u64;
    let unit = if b >= 10 * MB { MB } else { 1024 };
    (b / unit * unit).max(1024)
}

/// A row set by hand under ★auto: its retention (seconds) and what it
/// comes to. A budget alone keeps as long as it holds (the retention
/// follows it, up to the tier's ceiling); a retention alone takes its
/// growth over it.
pub(super) fn pinned_row(c: usize, rate: f64, choice: &Choice) -> (i64, f64) {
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
pub(super) fn plan_written(input: &Input, ch: &Choice, total: Option<u64>) -> Plan {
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
