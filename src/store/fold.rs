//! Slot-window mapping and raw/rollup column folding helpers for queries.
use super::*;

/// Sentinel for `MISSING` inside `Decoded::I32`.
pub(super) const NONE32: i32 = i32::MIN;

pub(super) trait SlotVal: Copy {
    fn decode(self) -> Option<i64>;
}

impl SlotVal for i64 {
    #[inline(always)]
    fn decode(self) -> Option<i64> {
        (self != MISSING).then_some(self)
    }
}

impl SlotVal for i32 {
    #[inline(always)]
    fn decode(self) -> Option<i64> {
        (self != NONE32).then_some(self as i64)
    }
}

pub(super) fn fold_decoded(kind: Kind, ws: &[SlotWindow], vals: &Decoded, slots: usize, sr: &mut SeriesResult, scale: u32) {
    match vals {
        Decoded::I32(v) => fold_entry(kind, ws, v, slots, sr, scale),
        Decoded::I64(v) => fold_entry(kind, ws, v, slots, sr, scale),
        Decoded::Bad => {}
    }
}

/// Fold one decoded entry (at `scale`) into its series' buckets.
pub(super) fn fold_entry<T: SlotVal>(kind: Kind, ws: &[SlotWindow], cols: &[T], slots: usize, sr: &mut SeriesResult, scale: u32) {
    if sr.scale == 0 {
        sr.scale = scale;
    }
    let to_scale = sr.scale;
    if kind == Kind::Raw {
        for w in ws {
            fold_raw(w, cols, &mut sr.aggs, scale, to_scale);
        }
    } else if let Some(w) = ws.first() {
        let csecs = (cols.len() >= ROLLUP_COLS * slots).then(|| &cols[COL_SECS * slots..]);
        let inferred = csecs.is_none().then(|| SampleSecs::of(&cols[..slots], w.iv));
        for w in ws {
            fold_rollup(w, cols, slots, csecs, inferred.as_ref(), &mut sr.aggs, scale, to_scale);
        }
    }
}

/// How long each raw sample counted in a rollup chunk stood for, read off
/// its counts: a bucket sampled throughout holds bucket length / interval
/// samples. Taken per stretch of the chunk (an hour of 1m buckets, 2 h of
/// 15m ones), as the interval may have been changed; a stretch without
/// several full buckets (the machine slept) goes by the whole chunk.
pub(super) struct SampleSecs {
    pub(super) stretch: usize,
    pub(super) secs: Vec<i64>,
}

impl SampleSecs {
    pub(super) fn of<T: SlotVal>(ns: &[T], iv: i64) -> Self {
        let stretch = (3600 / iv.max(1)).max(8) as usize;
        let whole = Self::measure(ns, iv, 1).unwrap_or(1);
        SampleSecs { stretch, secs: ns.chunks(stretch).map(|c| Self::measure(c, iv, 4).unwrap_or(whole)).collect() }
    }

    /// The seconds a sample from the fullest buckets, when at least `least`
    /// are that full.
    pub(super) fn measure<T: SlotVal>(ns: &[T], iv: i64, least: usize) -> Option<i64> {
        let (mut max, mut hits) = (0, 0);
        // the closest two buckets with data
        let (mut last, mut gap) = (None, usize::MAX);
        for (i, n) in ns.iter().enumerate() {
            let Some(n) = n.decode().filter(|&n| n > 0) else { continue };
            if n > max {
                (max, hits) = (n, 0);
            }
            hits += (n == max) as usize;
            if let Some(l) = last.replace(i) {
                gap = gap.min(i - l);
            }
        }
        match max {
            0 => None,
            _ if hits < least => None,
            // an interval of a bucket or longer: one sample every so many
            1 => Some(iv.saturating_mul(if gap == usize::MAX { 1 } else { gap as i64 })),
            _ => Some((iv.saturating_add(max / 2) / max).max(1)),
        }
    }

    /// The seconds the `n` samples of slot `i` (of `iv` seconds) cover.
    pub(super) fn covered(&self, i: usize, n: i64, iv: i64) -> i64 {
        let each = self.secs[i / self.stretch];
        n.saturating_mul(each).min(iv.max(each))
    }
}

/// Where a chunk's slots land in a query's buckets: the slots
/// [i_start, i_end) fall in the part of the query asked for, the first of
/// them in bucket `b0` at `rem0` seconds into it.
#[derive(Clone, Copy)]
pub(crate) struct SlotWindow {
    pub(super) i_start: usize,
    pub(super) i_end: usize,
    pub(super) b0: usize,
    pub(super) rem0: i64,
    /// slot interval and bucket step (s)
    pub(super) iv: i64,
    pub(super) step: i64,
    pub(super) step_q: usize,
    pub(super) step_r: i64,
    pub(super) nb: usize,
}

impl SlotWindow {
    /// The next slot's bucket and offset in it, without a division per slot.
    pub(super) fn advance(&self, b: &mut usize, rem: &mut i64) {
        *b = b.saturating_add(self.step_q);
        *rem += self.step_r;
        if *rem >= self.step {
            *rem -= self.step;
            *b = b.saturating_add(1);
        }
    }
}

/// The slots of a chunk starting at `cstart` that fall in [from, end), a
/// part of `res`; None when none do.
pub(crate) fn slot_window(cstart: i64, interval: u32, slots: usize, res: &QueryResult, from: i64, end: i64) -> Option<SlotWindow> {
    if interval == 0 || slots == 0 || res.nb == 0 {
        return None;
    }
    let step = res.step.max(1) as i64;
    let iv = interval as i64;
    // Precompute the exact slot index range [i_start, i_end) that falls in [from, end).
    let iv128 = iv as i128;
    let i_start = if cstart >= from {
        0usize
    } else {
        let diff = from as i128 - cstart as i128;
        let k = (diff + iv128 - 1) / iv128;
        if k >= slots as i128 {
            return None;
        }
        k as usize
    };
    let i_end = {
        let diff = end as i128 - cstart as i128;
        if diff <= 0 {
            return None;
        }
        let k = (diff + iv128 - 1) / iv128;
        (k.min(slots as i128)) as usize
    };
    if i_start >= i_end {
        return None;
    }
    // Compute starting bucket and remainder once; advance without division in the inner loop.
    let t0 = cstart as i128 + i_start as i128 * iv128;
    let off0 = t0 - res.start as i128;
    if off0 < 0 {
        return None;
    }
    let b0_128 = off0 / step as i128;
    if b0_128 >= res.nb as i128 {
        return None;
    }
    let b0 = b0_128 as usize;
    let rem0 = (off0 % step as i128) as i64;
    Some(SlotWindow { i_start, i_end, b0, rem0, iv, step, step_q: (iv / step) as usize, step_r: iv % step, nb: res.nb })
}

/// Fold an open-hour `i32` column (`NONE32` = missing) over a precomputed [`SlotWindow`].
#[cfg(feature = "storage")]
pub(crate) fn fold_raw_i32(w: &SlotWindow, vals: &[i32], aggs: &mut [Agg], from_scale: u32, to_scale: u32) {
    fold_raw(w, vals, aggs, from_scale, to_scale);
}

/// Add the raw values `vals` (one per slot, at `from_scale`) in the window
/// to `aggs` (at `to_scale`).
pub(super) fn fold_raw<T: SlotVal>(w: &SlotWindow, vals: &[T], aggs: &mut [Agg], from_scale: u32, to_scale: u32) {
    let i_start = w.i_start;
    let i_end = w.i_end.min(vals.len());
    if i_start >= i_end {
        return;
    }
    let (b0, nb, iv, step) = (w.b0, w.nb, w.iv, w.step);
    let same_scale = from_scale == to_scale;
    if iv == step && same_scale {
        let count = (i_end - i_start).min(nb - b0);
        for (&raw, agg) in vals[i_start..i_start + count].iter().zip(&mut aggs[b0..b0 + count]) {
            if let Some(v) = raw.decode() {
                agg.add_raw(v);
                agg.add_secs(iv);
            }
        }
    } else if same_scale && step % iv == 0 {
        // a whole number of slots per bucket: after the first
        // (partial) bucket, every bucket takes step / iv slots,
        // so fold each run into its bucket in registers (the
        // same additions, in the same order)
        let per = (step / iv) as usize;
        let mut take = ((step - w.rem0 + iv - 1) / iv) as usize;
        let mut i = i_start;
        let mut b = b0;
        while i < i_end && b < nb {
            let n = take.min(i_end - i);
            let agg = &mut aggs[b];
            let (mut cnt, mut lo, mut hi, mut sum) = (agg.n, agg.min, agg.max, agg.sum);
            for &raw in &vals[i..i + n] {
                if let Some(v) = raw.decode() {
                    cnt += 1;
                    lo = lo.min(v);
                    hi = hi.max(v);
                    sum += v as f64;
                }
            }
            let secs = agg.secs.saturating_add((cnt - agg.n).saturating_mul(iv));
            *agg = Agg { n: cnt, min: lo, max: hi, sum, secs };
            i += n;
            b += 1;
            take = per;
        }
    } else {
        let mut b = b0;
        let mut rem = w.rem0;
        for &raw in &vals[i_start..i_end] {
            if b >= nb {
                break;
            }
            if let Some(v) = raw.decode() {
                aggs[b].add_raw(if same_scale { v } else { rescale(v, from_scale, to_scale) });
                aggs[b].add_secs(iv);
            }
            w.advance(&mut b, &mut rem);
        }
    }
}

/// Add the rollup buckets in `cols` (4 columns for legacy files, or 5 with
/// persisted `COL_SECS`, of `slots` each, at `from_scale`) in the window to
/// `aggs` (at `to_scale`).
#[allow(clippy::too_many_arguments)]
pub(super) fn fold_rollup<T: SlotVal>(
    w: &SlotWindow,
    cols: &[T],
    slots: usize,
    csecs: Option<&[T]>,
    inferred: Option<&SampleSecs>,
    aggs: &mut [Agg],
    from_scale: u32,
    to_scale: u32,
) {
    let same_scale = from_scale == to_scale;
    let cn = &cols[COL_N * slots..];
    let cmin = &cols[COL_MIN * slots..];
    let cavg = &cols[COL_AVG * slots..];
    let cmax = &cols[COL_MAX * slots..];
    let mut b = w.b0;
    let mut rem = w.rem0;
    for i in w.i_start..w.i_end {
        if b >= w.nb {
            break;
        }
        if let Some(n) = cn[i].decode()
            && n > 0
        {
            let cov = csecs.and_then(|s| s[i].decode()).filter(|&s| s > 0).unwrap_or_else(|| inferred.map_or_else(|| n.min(w.iv), |ss| ss.covered(i, n, w.iv)));
            aggs[b].add_secs(cov);
            let min = cmin[i].decode().unwrap_or(MISSING);
            let avg = cavg[i].decode().unwrap_or(MISSING);
            let max = cmax[i].decode().unwrap_or(MISSING);
            if same_scale {
                aggs[b].add_rollup(n, min, avg, max);
            } else {
                aggs[b].add_rollup(n, rescale(min, from_scale, to_scale), rescale(avg, from_scale, to_scale), rescale(max, from_scale, to_scale));
            }
        }
        w.advance(&mut b, &mut rem);
    }
}
