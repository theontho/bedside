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
        crate::changes::note(&self.changes, t, t);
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

    /// Slot indices whose timestamp lies in `[start, end)`, sorted by timestamp ascending.
    fn slots_in(&self, start: i64, end: i64) -> Vec<usize> {
        if start >= end {
            return Vec::new();
        }
        let iv = self.interval as i64;
        let q_lo = start.div_euclid(iv);
        let q_hi = (end - 1).div_euclid(iv);
        let q_count = q_hi as i128 - q_lo as i128 + 1;
        if q_lo >= 0 && q_count < self.slots as i128 {
            // Narrow window: every q in [q_lo, q_hi] maps to a distinct ring slot,
            // and valid timestamps in [start, end) are guaranteed strictly increasing.
            let slots = self.slots as u64;
            let mut out = Vec::with_capacity(q_count as usize);
            let mut slot = (q_lo as u64 % slots) as usize;
            for _ in 0..q_count as usize {
                let t = self.times[slot];
                if t != 0 && t >= start && t < end {
                    out.push(slot);
                }
                slot += 1;
                if slot == self.slots {
                    slot = 0;
                }
            }
            return out;
        }
        // Full-window (or negative timestamp) scan: start right after `last_t`'s slot
        // so the common monotonic ring is already sorted without needing a sort.
        let last_slot = (self.last_t.div_euclid(iv) as u64 % self.slots as u64) as usize;
        let start_slot = if last_slot + 1 == self.slots { 0 } else { last_slot + 1 };
        let mut out = Vec::with_capacity(self.slots);
        let mut prev_t = i64::MIN;
        let mut sorted = true;
        for slot in (start_slot..self.slots).chain(0..start_slot) {
            let t = self.times[slot];
            if t != 0 && t >= start && t < end {
                if t < prev_t {
                    sorted = false;
                }
                prev_t = t;
                out.push(slot);
            }
        }
        if !sorted {
            out.sort_unstable_by_key(|&i| self.times[i]);
        }
        out
    }

    /// The series with a value in [start, end).
    pub fn names_in(&mut self, reg: &Registry, start: i64, end: i64) -> Vec<String> {
        let span = self.slots as i64 * self.interval as i64;
        let start = start.max(self.last_t.saturating_sub(span).saturating_add(1));
        let end = end.min(self.last_t.saturating_add(1));
        let slots = self.slots_in(start, end);
        let has = |c: &Option<Box<[i32]>>| c.as_ref().is_some_and(|c| slots.iter().any(|&i| c[i] != NONE32));
        reg.list.iter().zip(&self.cols).filter(|(_, c)| has(c)).map(|(s, _)| s.name.clone()).collect()
    }

    /// The samples in [start, end) bucketed by `step`, from memory.
    pub fn query_into(&mut self, reg: &Registry, names: &[&str], start: i64, end: i64, step: u32, res: &mut QueryResult) {
        res.reuse(names, start, end, step, "raw");
        if res.nb == 0 || res.series.is_empty() {
            return;
        }
        // only the window before the last sample, whatever older slots hold
        let span = self.slots as i64 * self.interval as i64;
        let (start, end) = (start.max(self.last_t.saturating_sub(span).saturating_add(1)), res.end().min(self.last_t.saturating_add(1)));
        let order = self.slots_in(start, end);
        if order.is_empty() {
            return;
        }
        // Precompute bucket runs once across all series (oldest first so every
        // series folds in ascending time order without per-sample divisions).
        enum LiveRun {
            SameBucket { b: usize, s0: usize, s1: usize },
            OneToOne { b0: usize, s0: usize, len: usize },
        }
        let rstart = res.start as i128;
        let step128 = res.step.max(1) as i128;
        let nb = res.nb;
        let mut runs: Vec<LiveRun> = Vec::new();
        let mut cur_b: usize = 0;
        let mut bucket_end: i128 = i128::MIN;
        for s in order {
            let t = self.times[s] as i128;
            let b = if t < bucket_end {
                cur_b
            } else if t < bucket_end + step128 {
                cur_b += 1;
                bucket_end += step128;
                cur_b
            } else {
                let off = t - rstart;
                if off < 0 {
                    continue;
                }
                let b128 = off / step128;
                if b128 >= nb as i128 {
                    break;
                }
                cur_b = b128 as usize;
                bucket_end = rstart + (b128 + 1) * step128;
                cur_b
            };
            if b >= nb {
                break;
            }
            match runs.last_mut() {
                Some(LiveRun::SameBucket { b: pb, s1, .. }) if *pb == b && s == *s1 => {
                    *s1 += 1;
                }
                Some(last @ LiveRun::SameBucket { .. }) => {
                    if let LiveRun::SameBucket { b: pb, s0, s1 } = *last
                        && s1 - s0 == 1
                        && b == pb + 1
                        && s == s1
                    {
                        *last = LiveRun::OneToOne { b0: pb, s0, len: 2 };
                    } else {
                        runs.push(LiveRun::SameBucket { b, s0: s, s1: s + 1 });
                    }
                }
                Some(LiveRun::OneToOne { b0, s0, len }) if b == *b0 + *len && s == *s0 + *len => {
                    *len += 1;
                }
                _ => runs.push(LiveRun::SameBucket { b, s0: s, s1: s + 1 }),
            }
        }
        if runs.is_empty() {
            return;
        }
        let iv = self.interval as i64;
        for si in 0..res.series.len() {
            let Some(id) = reg.find(&res.series[si].name) else { continue };
            let Some(Some(c)) = self.cols.get(id as usize) else { continue };
            let sr = &mut res.series[si];
            let aggs = &mut sr.aggs;
            let mut any = false;
            for run in &runs {
                match *run {
                    LiveRun::SameBucket { b, s0, s1 } => {
                        let agg = &mut aggs[b];
                        let (mut cnt, mut lo, mut hi, mut sum) = (agg.n, agg.min, agg.max, agg.sum);
                        for &raw in &c[s0..s1] {
                            if raw != NONE32 {
                                let v = raw as i64;
                                cnt += 1;
                                lo = lo.min(v);
                                hi = hi.max(v);
                                sum += v as f64;
                            }
                        }
                        if cnt != agg.n {
                            let secs = agg.secs.saturating_add((cnt - agg.n).saturating_mul(iv));
                            *agg = crate::store::Agg { n: cnt, min: lo, max: hi, sum, secs };
                            any = true;
                        }
                    }
                    LiveRun::OneToOne { b0, s0, len } => {
                        for (&raw, agg) in c[s0..s0 + len].iter().zip(&mut aggs[b0..b0 + len]) {
                            if raw != NONE32 {
                                agg.add_raw(raw as i64);
                                agg.add_secs(iv);
                                any = true;
                            }
                        }
                    }
                }
            }
            if any && sr.scale == 0 {
                sr.scale = reg.get(id).scale;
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

    #[test]
    fn query_into_matches_naive_across_wrap_tail_gaps_and_steps() {
        fn naive_query(db: &Db, reg: &Registry, names: &[&str], start: i64, end: i64, step: u32) -> QueryResult {
            let mut res = QueryResult::new(names, start, end, step, "raw");
            if res.nb == 0 {
                return res;
            }
            let span = db.slots as i64 * db.interval as i64;
            let (s0, e0) = (start.max(db.last_t.saturating_sub(span).saturating_add(1)), res.end().min(db.last_t.saturating_add(1)));
            let mut order: Vec<usize> = (0..db.slots).filter(|&i| db.times[i] != 0 && db.times[i] >= s0 && db.times[i] < e0).collect();
            order.sort_unstable_by_key(|&i| db.times[i]);
            for si in 0..res.series.len() {
                let Some(id) = reg.find(&res.series[si].name) else { continue };
                let Some(Some(c)) = db.cols.get(id as usize) else { continue };
                let scale = reg.get(id).scale;
                for &i in &order {
                    if c[i] != NONE32 {
                        res.add_raw_slots(si, db.times[i], db.interval, std::iter::once(c[i] as i64), scale);
                    }
                }
            }
            res
        }

        for interval in [1u32, 60] {
            let mut tiers = Tiers::default();
            tiers.raw.interval = interval;
            let mut db = Db::new(Path::new("/nonexistent"), tiers).unwrap();
            let mut reg = Registry::new();
            let id_cpu = reg.add("cpu", 10) as usize;
            let id_sparse = reg.add("d.nvme0.u", 100) as usize;
            let id_empty = reg.add("empty", 1) as usize;
            let t0: i64 = 1_800_000_000;
            let iv = interval as i64;
            // Write more than one full ring so the circular buffer wraps, with a
            // short sampling gap and sparse missing values.
            let total = db.slots as i64 + (db.slots as i64 / 3) + 7;
            for k in 0..total {
                if k == db.slots as i64 + 5 || k == db.slots as i64 + 6 {
                    continue; // sampling gap
                }
                let mut vals = vec![MISSING; reg.count()];
                vals[id_cpu] = ((k * 23) % 1000) - 100;
                if k % 5 == 0 {
                    vals[id_sparse] = if k % 15 == 0 { i32::MIN as i64 + 1 } else { k * 7 };
                }
                let _ = id_empty;
                // Add slight timestamp jitter within the interval when interval > 1
                let jitter = if iv > 1 { (k % 5) * 3 } else { 0 };
                db.append(&mut reg, t0 + k * iv + jitter, &vals).unwrap();
            }

            let names = ["cpu", "d.nvme0.u", "empty", "unknown"];
            let last = db.last_t;
            let windows = [
                (last - iv + 1, last + 1),       // 1-slot tail
                (last - 30 * iv, last + 1),      // 30-slot tail (narrow fast path)
                (last - 100 * iv + 3, last + 7), // misaligned narrow window
                (t0, last + 60),                 // full ring + expired prefix
                (last - 3600, last + 1),         // exact full window
                (last + 100, last + 200),        // future empty
                (t0 - 7200, t0 - 3600),          // past empty
            ];
            let mut reused = QueryResult::new(&[], t0, t0, 1, "raw");
            for step in [1u32, 2, 7, 30, 60, 3600] {
                for (q0, q1) in windows {
                    db.query_into(&reg, &names, q0, q1, step, &mut reused);
                    let want = naive_query(&db, &reg, &names, q0, q1, step);
                    assert_eq!(reused.nb, want.nb);
                    for si in 0..names.len() {
                        assert_eq!(reused.series[si].scale, want.series[si].scale, "iv={interval} step={step} [{q0},{q1}) si={si}");
                        for (b, (g, w)) in reused.series[si].aggs.iter().zip(&want.series[si].aggs).enumerate() {
                            assert_eq!(
                                (g.n, g.min, g.max, g.sum.to_bits(), g.secs),
                                (w.n, w.min, w.max, w.sum.to_bits(), w.secs),
                                "iv={interval} step={step} [{q0},{q1}) si={si} b={b}"
                            );
                        }
                    }
                }
            }
            assert_eq!(db.names_in(&reg, last - 30 * iv, last + 1), ["cpu", "d.nvme0.u"]);
            assert!(db.names_in(&reg, last + 100, last + 200).is_empty());
        }
    }
}
