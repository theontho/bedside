//! History query results: the buckets a query (`c`) asks for, filled from
//! the store or decoded from an answer (`R`, `C`).
use bedside_core::codec::MISSING;

pub fn rescale(v: i64, from: u32, to: u32) -> i64 {
    if from == to {
        return v;
    }
    (v as f64 * to as f64 / from as f64).round() as i64
}

#[derive(Clone, Copy, Debug)]
pub struct Agg {
    pub n: i64,
    pub min: i64,
    pub max: i64,
    pub sum: f64,
}

impl Default for Agg {
    fn default() -> Self {
        Agg { n: 0, min: i64::MAX, max: i64::MIN, sum: 0.0 }
    }
}

impl Agg {
    pub fn add_raw(&mut self, v: i64) {
        self.n += 1;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        self.sum += v as f64;
    }
    pub fn add_rollup(&mut self, n: i64, lo: i64, mean: i64, hi: i64) {
        self.n = self.n.saturating_add(n);
        self.min = self.min.min(lo);
        self.max = self.max.max(hi);
        self.sum += mean as f64 * n as f64;
    }
    pub fn avg(&self) -> Option<f64> {
        if self.n == 0 { None } else { Some(self.sum / self.n as f64) }
    }
}

pub struct SeriesResult {
    pub name: String,
    /// 0 until the first data is seen (then the first source's scale)
    pub scale: u32,
    pub aggs: Vec<Agg>,
}

pub struct QueryResult {
    pub start: i64,
    pub step: u32,
    pub nb: usize,
    pub tier: String,
    pub series: Vec<SeriesResult>,
}

/// Buckets of `step` seconds covering [start, end) (none when end <= start).
fn bucket_count(start: i64, end: i64, step: i64) -> usize {
    // saturating: start and end may come from a client or the command line
    let span = end.saturating_sub(start).max(0);
    (span / step + (span % step != 0) as i64) as usize
}

impl QueryResult {
    pub fn new(names: &[&str], start: i64, end: i64, step: u32, tier: &str) -> Self {
        let step = step.max(1);
        let nb = bucket_count(start, end, step as i64);
        let series = names.iter().map(|n| SeriesResult { name: n.to_string(), scale: 0, aggs: vec![Agg::default(); nb] }).collect();
        QueryResult { start, step, nb, tier: tier.to_string(), series }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn find(&self, name: &str) -> Option<&SeriesResult> {
        self.series.iter().find(|s| s.name == name)
    }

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
            s.aggs[b as usize].add_raw(if same_scale { v } else { rescale(v, scale, to_scale) });
        }
    }
}
