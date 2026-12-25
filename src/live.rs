//! Live-only history for a daemon built without the `storage` feature: the
//! last hour of samples (at most `MAX_SLOTS`) in memory, in place of
//! `crate::db::Db`, with the calls the daemon makes on it.
//!
//! Limits (docs/FEATURES.md): nothing is written to disk, so the history
//! starts empty at every start and queries only reach back `WINDOW_SECS`;
//! there are no rollups, budgets or query cache, and no files for a client
//! to read without the daemon. The info says `storage=memory` and
//! `history=SECONDS`.
use crate::codec::MISSING;
use crate::series::Registry;
use crate::store::{QueryResult, Tiers};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

/// How far back queries reach.
pub const WINDOW_SECS: u32 = 3600;
/// At most this many samples per series (a 1 s interval: the whole hour).
const MAX_SLOTS: u32 = 3600;
/// A slot with no value.
const NONE32: i32 = i32::MIN;

pub struct Db {
    /// the settings the daemon's reload and info read and set
    pub root: PathBuf,
    pub tiers: Tiers,
    pub budgets: crate::budget::Budgets,
    pub sync_every_ns: u64,
    /// never changes: nothing is sealed
    pub sealed: u64,
    interval: u32,
    /// slots in the ring: one sample each
    slots: usize,
    /// the time each slot holds (0 = none yet)
    times: Box<[i64]>,
    /// the time of the last sample appended: a slot is history only within
    /// the window before it (ticks skipped by a suspend leave old slots
    /// behind, and a clock set back leaves "future" ones)
    last_t: i64,
    /// per registry id: the ring of values, allocated on its first value
    cols: Vec<Option<Box<[i32]>>>,
    /// the daemon's change journal (`y`): each sample's time
    pub changes: Option<crate::changes::Shared>,
}

impl Db {
    pub fn new(root: &Path, tiers: Tiers) -> io::Result<Db> {
        let interval = tiers.raw.interval.max(1);
        let slots = (WINDOW_SECS / interval).clamp(1, MAX_SLOTS) as usize;
        Ok(Db {
            root: root.to_path_buf(),
            tiers,
            budgets: crate::budget::Budgets::default(),
            sync_every_ns: 0,
            sealed: 0,
            interval,
            slots,
            times: vec![0; slots].into_boxed_slice(),
            last_t: 0,
            cols: Vec::new(),
            changes: None,
        })
    }

    /// Nothing to recover: the history starts empty.
    pub fn recover(&mut self, _reg: &mut Registry, _now: i64) -> io::Result<()> {
        Ok(())
    }

    /// Nothing on disk to trim.
    pub fn retention(&mut self, _now: i64) {}

    /// What is older than this has left the window.
    pub fn kept_from(&self) -> i64 {
        self.last_t.saturating_sub(i64::from(WINDOW_SECS))
    }

    pub fn sync(&mut self) {}

    pub fn close(&mut self) {}

    /// The info lines that say what history this daemon keeps.
    pub fn info_lines(&self, out: &mut String) {
        let _ = write!(out, "storage=memory\nhistory={}\n", self.slots as u64 * self.interval as u64);
    }

    /// Keep the sample at `t`, overwriting the oldest.
    pub fn append(&mut self, reg: &mut Registry, t: i64, vals: &[i64]) -> io::Result<()> {
        let _ = reg;
        crate::changes::note(&self.changes, crate::changes::Store::History, t, t);
        let slot = (t.div_euclid(self.interval as i64) as u64 % self.slots as u64) as usize;
        self.times[slot] = t;
        self.last_t = t;
        if self.cols.len() < vals.len() {
            self.cols.resize_with(vals.len(), || None);
        }
        let slots = self.slots;
        for (id, c) in self.cols.iter_mut().enumerate() {
            let v = vals.get(id).copied().unwrap_or(MISSING);
            if v == MISSING {
                if let Some(c) = c {
                    c[slot] = NONE32;
                }
                continue;
            }
            let c = c.get_or_insert_with(|| vec![NONE32; slots].into_boxed_slice());
            c[slot] = v.clamp(i32::MIN as i64 + 1, i32::MAX as i64) as i32;
        }
        Ok(())
    }

    /// The first time queries reach (the same for every tier: they are
    /// all answered from memory); None before the first sample.
    pub fn oldest_held(&mut self) -> [Option<i64>; 3] {
        let span = self.slots as i64 * self.interval as i64;
        let first = self.times.iter().copied().filter(|&t| t != 0 && t > self.last_t - span).min();
        [first; 3]
    }

    /// The series with a value in [start, end).
    pub fn names_in(&mut self, reg: &Registry, start: i64, end: i64) -> Vec<String> {
        let start = start.max(self.last_t - self.slots as i64 * self.interval as i64 + 1);
        let slots: Vec<usize> = (0..self.slots).filter(|&i| self.times[i] != 0 && self.times[i] >= start && self.times[i] < end.min(self.last_t + 1)).collect();
        let has = |c: &Option<Box<[i32]>>| c.as_ref().is_some_and(|c| slots.iter().any(|&i| c[i] != NONE32));
        reg.list.iter().zip(&self.cols).filter(|(_, c)| has(c)).map(|(s, _)| s.name.clone()).collect()
    }

    /// The samples in [start, end) bucketed by `step`, from memory.
    pub fn query_into(&mut self, reg: &Registry, names: &[&str], start: i64, end: i64, step: u32, res: &mut QueryResult) {
        res.reuse(names, start, end, step, "raw");
        if res.nb == 0 {
            return;
        }
        // only the window before the last sample, whatever older slots hold
        let span = self.slots as i64 * self.interval as i64;
        let (start, end) = (start.max(self.last_t - span + 1), res.end().min(self.last_t + 1));
        for si in 0..res.series.len() {
            let Some(id) = reg.find(&res.series[si].name) else { continue };
            let Some(Some(c)) = self.cols.get(id as usize) else { continue };
            let scale = reg.get(id).scale;
            // oldest first, so a series' first value sets its scale as from files
            let mut order: Vec<usize> = (0..self.slots).filter(|&i| self.times[i] != 0 && c[i] != NONE32).collect();
            order.sort_unstable_by_key(|&i| self.times[i]);
            for i in order {
                let t = self.times[i];
                if t >= start && t < end {
                    res.add_raw_slots(si, t, self.interval, std::iter::once(c[i] as i64), scale);
                }
            }
        }
    }

    pub fn query(&mut self, reg: &Registry, names: &[&str], start: i64, end: i64, step: u32) -> QueryResult {
        let mut res = QueryResult::new(&[], start, start, step, "raw");
        self.query_into(reg, names, start, end, step, &mut res);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_window_and_answers_queries_from_it() {
        let mut tiers = Tiers::default();
        tiers.raw.interval = 60;
        let mut db = Db::new(Path::new("/nonexistent"), tiers).unwrap();
        assert_eq!(db.slots, 60);
        let mut reg = Registry::new();
        let id = reg.add("cpu", 1);
        let t0: i64 = 1_800_000_020 / 60 * 60;
        // two hours: only the last one stays
        for i in 0..120i64 {
            let mut vals = vec![MISSING; reg.count()];
            vals[id as usize] = i;
            db.append(&mut reg, t0 + i * 60, &vals).unwrap();
        }
        let res = db.query(&reg, &["cpu", "nope"], t0, t0 + 120 * 60, 3600);
        let a = &res.series[0].aggs;
        assert_eq!((a[0].n, a[1].n), (0, 60));
        assert_eq!((a[1].min, a[1].max), (60, 119));
        assert_eq!(res.series[1].aggs[1].n, 0);
        assert_eq!(db.names_in(&reg, t0, t0 + 120 * 60), ["cpu"]);
        assert!(db.names_in(&reg, t0, t0 + 60 * 60).is_empty(), "older than the window");
        let mut s = String::new();
        db.info_lines(&mut s);
        assert_eq!(s, "storage=memory\nhistory=3600\n");
    }

    /// Ticks skipped (a suspend) do not overwrite slots: what is older than
    /// the window before the last sample is gone all the same.
    #[test]
    fn a_sampling_gap_expires_the_samples_before_it() {
        let mut tiers = Tiers::default();
        tiers.raw.interval = 60;
        let mut db = Db::new(Path::new("/nonexistent"), tiers).unwrap();
        let mut reg = Registry::new();
        let id = reg.add("cpu", 1) as usize;
        let t0: i64 = 1_800_000_000 / 3600 * 3600;
        let put = |db: &mut Db, reg: &mut Registry, t: i64, v: i64| {
            let mut vals = vec![MISSING; reg.count()];
            vals[id] = v;
            db.append(reg, t, &vals).unwrap();
        };
        for i in 0..60 {
            put(&mut db, &mut reg, t0 + i * 60, 1);
        }
        // a two-hour suspend, then one sample
        let back = t0 + 3 * 3600 + 120;
        put(&mut db, &mut reg, back, 7);
        let res = db.query(&reg, &["cpu"], t0 - 3600, back + 60, 60);
        let n: i64 = res.series[0].aggs.iter().map(|a| a.n).sum();
        assert_eq!(n, 1, "only the sample after the gap");
        // the clock set back: the later slots are not history either
        put(&mut db, &mut reg, back - 1800, 3);
        let res = db.query(&reg, &["cpu"], t0 - 3600, back + 60, 60);
        let vals: Vec<i64> = res.series[0].aggs.iter().filter(|a| a.n > 0).map(|a| a.max).collect();
        assert_eq!(vals, [3]);
    }
}
