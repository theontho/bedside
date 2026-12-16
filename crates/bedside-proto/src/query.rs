//! History query results as a daemon builds them: the buckets a query
//! (`c`) asks for, filled from its store, before they are encoded as an
//! answer (`C`; see [`crate::history_frame`]). A client reads
//! answers as [`crate::RFrame`].
use crate::codec::MISSING;

/// `v` stored at scale `from`, at scale `to` (rounded).
pub fn rescale(v: i64, from: u32, to: u32) -> i64 {
    if from == to {
        return v;
    }
    (v as f64 * to as f64 / from as f64).round() as i64
}

/// One bucket's aggregate: count, minimum, maximum and sum of stored values.
#[derive(Clone, Copy, Debug)]
pub struct Agg {
    /// raw samples counted
    pub n: i64,
    /// the smallest value (`i64::MAX` while empty)
    pub min: i64,
    /// the largest value (`i64::MIN` while empty)
    pub max: i64,
    /// the sum of the values
    pub sum: f64,
    /// the seconds the samples stand for: each one the sampling interval it
    /// was taken at (which may have changed since); 0: not counted
    pub secs: i64,
}

impl Default for Agg {
    fn default() -> Self {
        Agg { n: 0, min: i64::MAX, max: i64::MIN, sum: 0.0, secs: 0 }
    }
}

impl Agg {
    /// Count one raw sample.
    pub fn add_raw(&mut self, v: i64) {
        self.n += 1;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        self.sum += v as f64;
    }
    /// Count a rollup of `n` samples with minimum `lo`, mean `mean` and maximum `hi`.
    pub fn add_rollup(&mut self, n: i64, lo: i64, mean: i64, hi: i64) {
        self.n = self.n.saturating_add(n);
        self.min = self.min.min(lo);
        self.max = self.max.max(hi);
        self.sum += mean as f64 * n as f64;
    }
    /// Count `secs` more seconds covered by the samples.
    pub fn add_secs(&mut self, secs: i64) {
        self.secs = self.secs.saturating_add(secs);
    }
    /// The mean, or None while empty.
    pub fn avg(&self) -> Option<f64> {
        if self.n == 0 { None } else { Some(self.sum / self.n as f64) }
    }
}

/// One series of a [`QueryResult`].
pub struct SeriesResult {
    /// the series name, as asked
    pub name: String,
    /// 0 until the first data is seen (then the first source's scale)
    pub scale: u32,
    /// one aggregate per bucket
    pub aggs: Vec<Agg>,
}

/// The answer to a history query, before it is encoded.
pub struct QueryResult {
    /// start of the first bucket, Unix seconds
    pub start: i64,
    /// bucket width, seconds
    pub step: u32,
    /// number of buckets
    pub nb: usize,
    /// the storage tier the buckets came from (`raw`, `1m`, `15m`, `job`)
    pub tier: String,
    /// one entry per series asked for, in the order asked
    pub series: Vec<SeriesResult>,
}

/// Buckets of `step` seconds covering [start, end) (none when end <= start).
fn bucket_count(start: i64, end: i64, step: i64) -> usize {
    // saturating: start and end may come from a client or the command line
    let span = end.saturating_sub(start).max(0);
    (span / step + (span % step != 0) as i64) as usize
}

impl QueryResult {
    /// Empty buckets of `step` seconds covering `[start, end)` for each of `names`.
    pub fn new(names: &[&str], start: i64, end: i64, step: u32, tier: &str) -> Self {
        let step = step.max(1);
        let nb = bucket_count(start, end, step as i64);
        let series = names.iter().map(|n| SeriesResult { name: n.to_string(), scale: 0, aggs: vec![Agg::default(); nb] }).collect();
        QueryResult { start, step, nb, tier: tier.to_string(), series }
    }

    /// The series named `name`.
    pub fn find(&self, name: &str) -> Option<&SeriesResult> {
        self.series.iter().find(|s| s.name == name)
    }

    /// The end of the last bucket (exclusive).
    pub fn end(&self) -> i64 {
        self.start.saturating_add((self.nb as i64).saturating_mul(self.step as i64))
    }

    /// Reuse this `QueryResult`'s allocations for a new `[start, end)` time slice
    /// (preserving each series' `scale` once established, matching a full-range query).
    pub fn reset(&mut self, start: i64, end: i64) {
        let nb = bucket_count(start, end, self.step.max(1) as i64);
        self.start = start;
        self.nb = nb;
        for sr in &mut self.series {
            sr.aggs.resize(nb, Agg::default());
            sr.aggs[..nb].fill(Agg::default());
        }
    }

    /// Add raw slots (e.g. the in-memory open chunk) into the buckets.
    pub fn add_raw_slots(&mut self, si: usize, start: i64, interval: u32, vals: impl Iterator<Item = i64>, scale: u32) {
        if self.nb == 0 || interval == 0 {
            return;
        }
        let (rstart, step, nb) = (self.start, self.step as i64, self.nb as i64);
        let end = self.end();
        let s = &mut self.series[si];
        if s.scale == 0 {
            s.scale = scale;
        }
        if start >= end {
            return;
        }
        let same_scale = scale == s.scale;
        let to_scale = s.scale;
        let iv = interval as i64;
        for (i, v) in vals.enumerate() {
            if v == MISSING || v == i32::MIN as i64 {
                continue;
            }
            let t = start.saturating_add((i as i64).saturating_mul(iv));
            if t < rstart || t >= end {
                continue;
            }
            let Some(off) = t.checked_sub(rstart) else { continue };
            let b = off.div_euclid(step);
            if b >= nb {
                continue;
            }
            let a = &mut s.aggs[b as usize];
            a.add_raw(if same_scale { v } else { rescale(v, scale, to_scale) });
            a.add_secs(iv);
        }
    }
}
