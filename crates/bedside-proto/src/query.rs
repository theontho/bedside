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
    /// the storage tier the buckets came from (`raw`, `1m`, `15m`)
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
            sr.aggs.clear();
            sr.aggs.resize(nb, Agg::default());
        }
    }

    /// Reuse this `QueryResult`'s `Vec<SeriesResult>` and per-series `Vec<Agg>`
    /// allocations for a fresh query with `names`, `[start, end)`, `step`, and
    /// `tier` (resetting every series' `scale` to 0 and clearing every bucket).
    pub fn reuse(&mut self, names: &[&str], start: i64, end: i64, step: u32, tier: &str) {
        let step = step.max(1);
        let nb = bucket_count(start, end, step as i64);
        self.start = start;
        self.step = step;
        self.nb = nb;
        self.tier.clear();
        self.tier.push_str(tier);
        self.series.truncate(names.len());
        for (sr, &name) in self.series.iter_mut().zip(names) {
            if sr.name != name {
                sr.name.clear();
                sr.name.push_str(name);
            }
            sr.scale = 0;
            sr.aggs.clear();
            sr.aggs.resize(nb, Agg::default());
        }
        for &name in &names[self.series.len()..] {
            self.series.push(SeriesResult { name: name.to_string(), scale: 0, aggs: vec![Agg::default(); nb] });
        }
    }

    /// Release all per-series bucket allocations (e.g. when a daemon goes idle).
    pub fn clear_and_shrink(&mut self) -> usize {
        let freed: usize = self.series.iter().map(|s| s.aggs.capacity() * std::mem::size_of::<Agg>()).sum();
        self.series = Vec::new();
        self.tier = String::new();
        self.nb = 0;
        freed
    }

    /// Add raw slots (e.g. the in-memory open chunk) into the buckets.
    pub fn add_raw_slots(&mut self, si: usize, start: i64, interval: u32, vals: impl Iterator<Item = i64>, scale: u32) {
        if self.nb == 0 || interval == 0 {
            return;
        }
        let rstart = self.start;
        let end = self.end();
        if start >= end {
            return;
        }
        let iv128 = interval as i128;
        let skip: usize = if start >= rstart {
            0
        } else {
            let diff = rstart as i128 - start as i128;
            let k = (diff + iv128 - 1) / iv128;
            let Ok(k) = usize::try_from(k) else { return };
            k
        };
        let t0 = start as i128 + skip as i128 * iv128;
        if t0 >= end as i128 {
            return;
        }
        let take = usize::try_from((end as i128 - t0 + iv128 - 1) / iv128).unwrap_or(usize::MAX);
        let step = self.step.max(1) as i64;
        let off0 = t0 - rstart as i128;
        let b0_128 = off0 / step as i128;
        if b0_128 >= self.nb as i128 {
            return;
        }
        let mut b = b0_128 as usize;
        let mut rem = (off0 % step as i128) as i64;
        let mut it = vals.skip(skip).take(take);
        let Some(first) = it.next() else { return };

        let nb = self.nb;
        let iv = interval as i64;
        let q = (iv / step) as usize;
        let r = iv % step;
        let s = &mut self.series[si];
        if s.scale == 0 {
            s.scale = scale;
        }
        let same_scale = scale == s.scale;
        let to_scale = s.scale;
        for v in std::iter::once(first).chain(it) {
            if b >= nb {
                break;
            }
            if v != MISSING && v != i32::MIN as i64 {
                let a = &mut s.aggs[b];
                a.add_raw(if same_scale { v } else { rescale(v, scale, to_scale) });
                a.add_secs(iv);
            }
            b = b.saturating_add(q);
            rem += r;
            if rem >= step {
                rem -= step;
                b = b.saturating_add(1);
            }
        }
    }
}
