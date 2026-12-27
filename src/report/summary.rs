use super::*;

// ---------------------------------------------------------------- summary

pub(super) struct Stats {
    pub(super) name: String,
    pub(super) unit: &'static str,
    pub(super) avg: f64,
    pub(super) p5: f64,
    pub(super) p50: f64,
    pub(super) p95: f64,
    pub(super) max: f64,
    pub(super) thr: Option<f64>,
    /// % of time above thr, by the buckets' means
    pub(super) above: Option<f64>,
    /// % of time in buckets whose maximum is above thr: the time above is
    /// at most this
    pub(super) above_max: Option<f64>,
}

/// Bucket count threshold before compacting into delta-varint sorted runs.
/// Keeps short queries (e.g. `--since 1h` = 3,600 buckets) on the direct O(N)
/// `select_nth_unstable` path with zero encoding overhead, and reuses the same
/// pending buffer across compactions without reallocation.
const COMPACT_AT: usize = 4096;

#[inline]
fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn get_varint(buf: &[u8], pos: &mut usize) -> u64 {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        let b = buf[*pos];
        *pos += 1;
        v |= u64::from(b & 0x7F) << shift;
        if b < 0x80 {
            return v;
        }
        shift += 7;
    }
}

struct RunReader<'a> {
    buf: &'a [u8],
    pos: usize,
    base_w: u64,
    prev_v: i32,
    started: bool,
}

impl<'a> RunReader<'a> {
    fn new(buf: &'a [u8], base_w: u32) -> Self {
        Self { buf, pos: 0, base_w: u64::from(base_w), prev_v: 0, started: false }
    }
}

impl Iterator for RunReader<'_> {
    type Item = (i32, u64);

    #[inline]
    fn next(&mut self) -> Option<(i32, u64)> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let (v, w) = if !self.started {
            self.started = true;
            let v = i32::from_le_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
            self.pos += 4;
            let w = get_varint(self.buf, &mut self.pos);
            (v, w)
        } else {
            let tag = get_varint(self.buf, &mut self.pos);
            let delta = (tag >> 1) + 1;
            let v = (i64::from(self.prev_v) + delta as i64) as i32;
            let w = if (tag & 1) == 0 { self.base_w } else { get_varint(self.buf, &mut self.pos) };
            (v, w)
        };
        self.prev_v = v;
        Some((v, w))
    }
}

struct RunWriter<'a> {
    out: &'a mut Vec<u8>,
    base_w: u64,
    cur: Option<(i32, u64)>,
    prev_v: i32,
    started: bool,
}

impl<'a> RunWriter<'a> {
    fn new(out: &'a mut Vec<u8>, base_w: u32) -> Self {
        out.clear();
        Self { out, base_w: u64::from(base_w), cur: None, prev_v: 0, started: false }
    }

    #[inline]
    fn emit(&mut self, v: i32, w: u64) {
        if !self.started {
            self.started = true;
            self.out.extend_from_slice(&v.to_le_bytes());
            put_varint(self.out, w);
        } else {
            let delta = (i64::from(v) - i64::from(self.prev_v)) as u64;
            debug_assert!(delta >= 1);
            let is_base = w == self.base_w;
            let tag = ((delta - 1) << 1) | u64::from(!is_base);
            put_varint(self.out, tag);
            if !is_base {
                put_varint(self.out, w);
            }
        }
        self.prev_v = v;
    }

    #[inline]
    fn push(&mut self, v: i32, w: u64) {
        match &mut self.cur {
            Some((cv, cw)) if *cv == v => *cw = cw.saturating_add(w),
            Some((cv, cw)) => {
                let (pv, pw) = (*cv, *cw);
                *cv = v;
                *cw = w;
                self.emit(pv, pw);
            }
            None => self.cur = Some((v, w)),
        }
    }

    fn finish(mut self) {
        if let Some((v, w)) = self.cur.take() {
            self.emit(v, w);
        }
    }
}

fn merge_sorted(mut a: impl Iterator<Item = (i32, u64)>, mut b: impl Iterator<Item = (i32, u64)>, mut on_item: impl FnMut(i32, u64)) {
    let mut na = a.next();
    let mut nb = b.next();
    while let (Some((va, wa)), Some((vb, wb))) = (na, nb) {
        if va < vb {
            on_item(va, wa);
            na = a.next();
        } else if vb < va {
            on_item(vb, wb);
            nb = b.next();
        } else {
            on_item(va, wa.saturating_add(wb));
            na = a.next();
            nb = b.next();
        }
    }
    while let Some((va, wa)) = na {
        on_item(va, wa);
        na = a.next();
    }
    while let Some((vb, wb)) = nb {
        on_item(vb, wb);
        nb = b.next();
    }
}

/// Exact `p5, p50, p95` for uniform integer weights in O(N) time via
/// `select_nth_unstable`, bit-identical to sorting and scanning `weighted_percentile`.
fn uniform_percentiles(vals: &mut [i32], w: u32, total: f64) -> (i32, i32, i32) {
    let n = vals.len();
    let wf = f64::from(w);
    let idx = |p: f64| -> usize {
        let target = p * total;
        let mut k = ((target / wf).ceil() as usize).saturating_sub(1).min(n - 1);
        while k > 0 && (k as f64) * wf >= target {
            k -= 1;
        }
        while k + 1 < n && ((k + 1) as f64) * wf < target {
            k += 1;
        }
        k
    };
    let (k5, k50, k95) = (idx(0.05), idx(0.50), idx(0.95));
    let (left, &mut p50, right) = vals.select_nth_unstable(k50);
    let p5 = if k5 == k50 { p50 } else { *left.select_nth_unstable(k5).1 };
    let p95 = if k95 == k50 { p50 } else { *right.select_nth_unstable(k95 - k50 - 1).1 };
    (p5, p50, p95)
}

struct PercentileTracker {
    t5: f64,
    t50: f64,
    t95: f64,
    cum: u64,
    p5: Option<i32>,
    p50: Option<i32>,
    p95: Option<i32>,
    last: i32,
}

impl PercentileTracker {
    fn new(total: f64) -> Self {
        Self { t5: 0.05 * total, t50: 0.50 * total, t95: 0.95 * total, cum: 0, p5: None, p50: None, p95: None, last: 0 }
    }

    #[inline]
    fn push(&mut self, v: i32, w: u64) {
        self.cum = self.cum.saturating_add(w);
        let cf = self.cum as f64;
        if self.p5.is_none() && cf >= self.t5 {
            self.p5 = Some(v);
        }
        if self.p50.is_none() && cf >= self.t50 {
            self.p50 = Some(v);
        }
        if self.p95.is_none() && cf >= self.t95 {
            self.p95 = Some(v);
        }
        self.last = v;
    }

    fn finish(self) -> (i32, i32, i32) {
        (self.p5.unwrap_or(self.last), self.p50.unwrap_or(self.last), self.p95.unwrap_or(self.last))
    }
}

fn scan_sorted_percentiles(iter: impl Iterator<Item = (i32, u64)>, total: f64) -> (i32, i32, i32) {
    let mut pt = PercentileTracker::new(total);
    for (v, w) in iter {
        pt.push(v, w);
    }
    pt.finish()
}

fn scan_kway_percentiles(mut readers: Vec<RunReader<'_>>, total: f64) -> (i32, i32, i32) {
    let mut heads: Vec<(i32, u64)> = Vec::with_capacity(readers.len());
    let mut i = 0;
    while i < readers.len() {
        if let Some(item) = readers[i].next() {
            heads.push(item);
            i += 1;
        } else {
            readers.swap_remove(i);
        }
    }
    let mut pt = PercentileTracker::new(total);
    while !heads.is_empty() {
        let mut min_v = heads[0].0;
        for &(v, _) in &heads[1..] {
            if v < min_v {
                min_v = v;
            }
        }
        let mut w_sum = 0u64;
        let mut k = 0;
        while k < heads.len() {
            if heads[k].0 == min_v {
                w_sum = w_sum.saturating_add(heads[k].1);
                if let Some(next) = readers[k].next() {
                    heads[k] = next;
                    k += 1;
                } else {
                    heads.swap_remove(k);
                    readers.swap_remove(k);
                }
            } else {
                k += 1;
            }
        }
        pt.push(min_v, w_sum);
    }
    pt.finish()
}

enum Pending {
    Uniform { w: u32, vals: Vec<i32> },
    Mixed(Vec<(i32, u32)>),
}

impl Pending {
    fn is_empty(&self) -> bool {
        match self {
            Pending::Uniform { vals, .. } => vals.is_empty(),
            Pending::Mixed(pairs) => pairs.is_empty(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Pending::Uniform { vals, .. } => vals.len(),
            Pending::Mixed(pairs) => pairs.len(),
        }
    }
}

enum ValStore {
    Empty,
    /// Uncompacted uniform-weight fast path (4 B/entry, lazy growth).
    Uniform {
        w: u32,
        vals: Vec<i32>,
    },
    /// Size-tiered stack of delta-varint sorted `(value, weight)` runs plus a
    /// small pending buffer. Adjacent levels merge when `top.len() * 2 >= prev.len()`,
    /// keeping total merge work O(N log N) instead of quadratic across slices.
    Packed {
        base_w: u32,
        levels: Vec<Box<[u8]>>,
        pending: Pending,
    },
    /// Fallback only if a non-integer or `> u32::MAX` weight is ever supplied.
    Float(Vec<(i32, f64)>),
}

impl ValStore {
    #[inline]
    fn is_empty(&self) -> bool {
        matches!(self, ValStore::Empty)
    }

    fn pack_pending(base_w: u32, pending: &mut Pending, scratch: &mut Vec<u8>) -> Box<[u8]> {
        let mut rw = RunWriter::new(scratch, base_w);
        match pending {
            Pending::Uniform { w, vals } => {
                vals.sort_unstable();
                let pw = u64::from(*w);
                for &x in vals.iter() {
                    rw.push(x, pw);
                }
                vals.clear();
            }
            Pending::Mixed(pairs) => {
                pairs.sort_unstable_by_key(|&(v, _)| v);
                for &(v, w) in pairs.iter() {
                    rw.push(v, u64::from(w));
                }
                pairs.clear();
            }
        }
        rw.finish();
        scratch.as_slice().into()
    }

    fn push_level(base_w: u32, levels: &mut Vec<Box<[u8]>>, run: Box<[u8]>, scratch: &mut Vec<u8>) {
        if run.is_empty() {
            return;
        }
        levels.push(run);
        while levels.len() >= 2 {
            let n = levels.len();
            if levels[n - 1].len().saturating_mul(2) < levels[n - 2].len() {
                break;
            }
            let top = levels.pop().unwrap();
            let below = levels.pop().unwrap();
            let mut rw = RunWriter::new(scratch, base_w);
            merge_sorted(RunReader::new(&below, base_w), RunReader::new(&top, base_w), |v, w| rw.push(v, w));
            rw.finish();
            levels.push(scratch.as_slice().into());
        }
    }

    #[inline]
    fn push(&mut self, v: i32, w: f64, scratch: &mut Vec<u8>) {
        // `energy::bucket_secs` always yields an exact integer in `1..=u32::MAX`.
        let wi = w as u32;
        if wi == 0 || f64::from(wi) != w {
            self.push_float(v, w);
            return;
        }
        match self {
            ValStore::Empty => {
                *self = ValStore::Uniform { w: wi, vals: vec![v] };
            }
            ValStore::Uniform { w: uw, vals } => {
                if *uw == wi {
                    vals.push(v);
                    if vals.len() >= COMPACT_AT {
                        let base_w = *uw;
                        let mut pending = Pending::Uniform { w: base_w, vals: std::mem::take(vals) };
                        let run = Self::pack_pending(base_w, &mut pending, scratch);
                        *self = ValStore::Packed { base_w, levels: vec![run], pending };
                    }
                } else if vals.len() <= 16 {
                    // Partial leading boundary bucket(s): pack them once and keep
                    // the 4-byte uniform fast path for the interior buckets.
                    let old_w = *uw;
                    let mut pending = Pending::Uniform { w: old_w, vals: std::mem::take(vals) };
                    let run = Self::pack_pending(wi, &mut pending, scratch);
                    *self = ValStore::Packed { base_w: wi, levels: vec![run], pending: Pending::Uniform { w: wi, vals: vec![v] } };
                } else {
                    let old_w = *uw;
                    let mut pairs = Vec::with_capacity(vals.len() + 1);
                    for &x in vals.iter() {
                        pairs.push((x, old_w));
                    }
                    pairs.push((v, wi));
                    *self = ValStore::Packed { base_w: old_w, levels: Vec::new(), pending: Pending::Mixed(pairs) };
                }
            }
            ValStore::Packed { base_w, levels, pending } => {
                match pending {
                    Pending::Uniform { w: pw, vals } => {
                        if vals.is_empty() {
                            *pw = wi;
                            vals.push(v);
                        } else if *pw == wi {
                            vals.push(v);
                        } else {
                            let old_w = *pw;
                            let mut pairs = Vec::with_capacity(vals.len() + 1);
                            for &x in vals.iter() {
                                pairs.push((x, old_w));
                            }
                            pairs.push((v, wi));
                            *pending = Pending::Mixed(pairs);
                        }
                    }
                    Pending::Mixed(pairs) => {
                        pairs.push((v, wi));
                    }
                }
                if pending.len() >= COMPACT_AT {
                    let run = Self::pack_pending(*base_w, pending, scratch);
                    Self::push_level(*base_w, levels, run, scratch);
                }
            }
            ValStore::Float(pairs) => {
                pairs.push((v, w));
            }
        }
    }

    fn push_float(&mut self, v: i32, w: f64) {
        let mut pairs = match std::mem::replace(self, ValStore::Empty) {
            ValStore::Empty => Vec::new(),
            ValStore::Uniform { w: uw, vals } => vals.into_iter().map(|x| (x, f64::from(uw))).collect(),
            ValStore::Packed { base_w, levels, pending } => {
                let mut out: Vec<(i32, f64)> = Vec::new();
                for lvl in &levels {
                    out.extend(RunReader::new(lvl, base_w).map(|(x, rw)| (x, rw as f64)));
                }
                match pending {
                    Pending::Uniform { w: pw, vals } => out.extend(vals.into_iter().map(|x| (x, f64::from(pw)))),
                    Pending::Mixed(ps) => out.extend(ps.into_iter().map(|(x, pw)| (x, f64::from(pw)))),
                }
                out
            }
            ValStore::Float(ps) => ps,
        };
        pairs.push((v, w));
        *self = ValStore::Float(pairs);
    }

    fn percentiles(self, total: f64) -> (i32, i32, i32) {
        match self {
            ValStore::Empty => unreachable!("non-empty"),
            ValStore::Uniform { w, mut vals } => uniform_percentiles(&mut vals, w, total),
            ValStore::Packed { base_w, mut levels, mut pending } => {
                if levels.is_empty() {
                    return match pending {
                        Pending::Uniform { w, mut vals } => uniform_percentiles(&mut vals, w, total),
                        Pending::Mixed(mut pairs) => {
                            pairs.sort_unstable_by_key(|&(v, _)| v);
                            scan_sorted_percentiles(pairs.iter().map(|&(v, w)| (v, u64::from(w))), total)
                        }
                    };
                }
                if levels.len() == 1 && !pending.is_empty() {
                    let mut pt = PercentileTracker::new(total);
                    match pending {
                        Pending::Uniform { w, mut vals } => {
                            vals.sort_unstable();
                            let pw = u64::from(w);
                            merge_sorted(RunReader::new(&levels[0], base_w), vals.iter().map(|&x| (x, pw)), |v, w| pt.push(v, w));
                        }
                        Pending::Mixed(mut pairs) => {
                            pairs.sort_unstable_by_key(|&(v, _)| v);
                            merge_sorted(RunReader::new(&levels[0], base_w), pairs.iter().map(|&(v, w)| (v, u64::from(w))), |v, w| pt.push(v, w));
                        }
                    }
                    return pt.finish();
                }
                if !pending.is_empty() {
                    let mut scratch = Vec::new();
                    let run = Self::pack_pending(base_w, &mut pending, &mut scratch);
                    levels.push(run);
                }
                match levels.len() {
                    1 => scan_sorted_percentiles(RunReader::new(&levels[0], base_w), total),
                    2 => {
                        let mut pt = PercentileTracker::new(total);
                        merge_sorted(RunReader::new(&levels[0], base_w), RunReader::new(&levels[1], base_w), |v, w| pt.push(v, w));
                        pt.finish()
                    }
                    _ => {
                        let readers = levels.iter().map(|b| RunReader::new(b, base_w)).collect();
                        scan_kway_percentiles(readers, total)
                    }
                }
            }
            ValStore::Float(mut pairs) => {
                pairs.sort_unstable_by_key(|&(v, _)| v);
                (weighted_percentile(&pairs, total, 0.05), weighted_percentile(&pairs, total, 0.50), weighted_percentile(&pairs, total, 0.95))
            }
        }
    }
}

pub(super) struct SeriesAccum {
    pub(super) name: String,
    pub(super) scale: u32,
    pub(super) thr: Option<f64>,
    pub(super) sum: f64,
    pub(super) n: f64,
    pub(super) mx_raw: i32,
    pub(super) above: f64,
    pub(super) above_max: f64,
    vals: ValStore,
}

impl SeriesAccum {
    pub(super) fn new(name: String, thresholds: &[Threshold]) -> Self {
        let thr = threshold_for(&name, thresholds);
        SeriesAccum { name, scale: 0, thr, sum: 0.0, n: 0.0, mx_raw: i32::MIN, above: 0.0, above_max: 0.0, vals: ValStore::Empty }
    }

    fn feed_with(&mut self, s: &impl Buckets, interval: u32, step: u32, scratch: &mut Vec<u8>) {
        let s_scale = s.scale();
        for (_, raw_avg, raw_max, w) in s.data(interval, step) {
            if w <= 0.0 {
                continue;
            }
            if self.scale == 0 {
                self.scale = s_scale;
            }
            let (avg_raw, max_raw) = if s_scale == self.scale {
                (raw_avg, raw_max)
            } else {
                (store::rescale(raw_avg as i64, s_scale, self.scale) as i32, store::rescale(raw_max as i64, s_scale, self.scale) as i32)
            };
            let scale = self.scale as f64;
            let v = avg_raw as f64 / scale;
            self.vals.push(avg_raw, w, scratch);
            self.sum += v * w;
            self.n += w;
            if max_raw > self.mx_raw {
                self.mx_raw = max_raw;
            }
            if let Some(t) = self.thr {
                if v > t {
                    self.above += w;
                }
                if max_raw as f64 / scale > t {
                    self.above_max += w;
                }
            }
        }
    }

    pub(super) fn finish(self) -> Option<Stats> {
        if self.vals.is_empty() {
            return None;
        }
        let scale = self.scale.max(1) as f64;
        let (p5, p50, p95) = self.vals.percentiles(self.n);
        Some(Stats {
            unit: unit_suffix(&self.name),
            name: self.name,
            avg: self.sum / self.n,
            p5: p5 as f64 / scale,
            p50: p50 as f64 / scale,
            p95: p95 as f64 / scale,
            max: self.mx_raw as f64 / scale,
            thr: self.thr,
            above: self.thr.map(|_| 100.0 * self.above / self.n),
            above_max: self.thr.map(|_| 100.0 * self.above_max / self.n),
        })
    }
}

/// Series of the hour-of-day breakdown.
pub(super) const HOURLY: [&str; 3] = ["cpu", "load1", "mem.used"];

/// Add a series slice to the sums of each local hour of the day (0..23),
/// weighted by the time they cover: bucket `i` covers `[start + i*step, +step)` and
/// counts for the hour its middle falls in. `hour_of` maps a Unix time to
/// its local hour, so DST changes are followed (the repeated hour of a
/// fall-back night gets both, a skipped spring-forward hour nothing).
pub(super) fn feed_by_hour(sum: &mut [(f64, f64); 24], s: &impl Buckets, start: i64, step: u32, interval: u32, hour_of: &dyn Fn(i64) -> u32) {
    let scale = s.scale() as f64;
    for (i, avg, _, w) in s.data(interval, step) {
        let mid = start + i as i64 * step as i64 + step as i64 / 2;
        let h = (hour_of(mid) % 24) as usize;
        sum[h].0 += (avg as f64 / scale) * w;
        sum[h].1 += w;
    }
}

/// The means of [`feed_by_hour`]'s sums (None: no data).
pub(super) fn hour_means(sum: [(f64, f64); 24]) -> [Option<f64>; 24] {
    sum.map(|(v, n)| (n > 0.0).then(|| v / n))
}

/// Cached hour-of-day lookup in a zone (`--tz`): verifies and extends
/// constant-offset spans in 14-day steps (shorter than any real-world DST
/// pause, including Ramadan schedules), binary-searching the exact transition
/// second on the ~2 DST days per year. Keeps two verified ranges so slices
/// swept repeatedly by `cpu`, `load1`, and `mem.used` across a DST boundary
/// stay in the cache with zero extra `localtime_r` calls.
pub(super) struct LocalHourCache {
    slots: std::cell::Cell<[(i64, i64, i32); 2]>,
    zone: Zone,
}

impl LocalHourCache {
    /// Span probe step: 14 days (strictly shorter than the ~29-day minimum
    /// spacing of any real IANA/POSIX reversible DST shift).
    const PROBE_STEP: i64 = 14 * 86_400;
    /// Safe instant bounds matching `tz.rs` so `t + offset` cannot overflow.
    const MIN_T: i64 = -62_167_219_200 + 86_400;
    const MAX_T: i64 = 253_402_300_799 - 86_400;
    const EMPTY: (i64, i64, i32) = (i64::MAX, i64::MIN, 0);

    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::new_in(Zone::Local)
    }

    pub(super) fn new_in(z: Zone) -> Self {
        Self { slots: std::cell::Cell::new([Self::EMPTY, Self::EMPTY]), zone: z }
    }

    #[inline]
    fn hour_with_offset(t: i64, off: i32) -> u32 {
        (t + i64::from(off)).div_euclid(3600).rem_euclid(24) as u32
    }

    /// Find the first instant `trans` in `(lo, hi]` whose UTC offset differs
    /// from `lo_off` (given `offset_at(lo) == lo_off` and `offset_at(hi) != lo_off`).
    fn find_transition(&self, mut lo: i64, mut hi: i64, lo_off: i32) -> i64 {
        let mut lo_h = lo.div_euclid(3600);
        let mut hi_h = hi.div_euclid(3600);
        while lo_h + 1 < hi_h {
            let mid_h = lo_h + (hi_h - lo_h) / 2;
            let mid = mid_h * 3600;
            if self.zone.offset_at(mid) == lo_off {
                lo_h = mid_h;
                lo = mid;
            } else {
                hi_h = mid_h;
                hi = mid;
            }
        }
        // Fast path: nearly all DST transitions occur on exact hour boundaries.
        let boundary = hi_h * 3600;
        if boundary > lo && boundary <= hi && (boundary == hi || self.zone.offset_at(boundary) != lo_off) {
            if self.zone.offset_at(boundary - 1) == lo_off {
                return boundary;
            }
            hi = boundary - 1;
        }
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if self.zone.offset_at(mid) == lo_off {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        hi
    }

    fn extend_slot(&self, target: (i64, i64, i32), other: (i64, i64, i32), t: i64) -> u32 {
        let next_hi = target.1.saturating_add(Self::PROBE_STEP).min(Self::MAX_T);
        let next_off = self.zone.offset_at(next_hi);
        if next_off == target.2 {
            self.slots.set([(target.0, next_hi, target.2), other]);
            return Self::hour_with_offset(t, target.2);
        }
        let trans = self.find_transition(target.1, next_hi, target.2);
        let pre = (target.0, trans - 1, target.2);
        let after_off = self.zone.offset_at(trans);
        let post = if after_off == next_off { (trans, next_hi, after_off) } else { (trans, trans, after_off) };
        self.slots.set([post, pre]);
        if t < trans {
            Self::hour_with_offset(t, target.2)
        } else if t <= post.1 {
            Self::hour_with_offset(t, after_off)
        } else {
            self.zone.civil(t).hour
        }
    }

    pub(super) fn hour(&self, t: i64) -> u32 {
        if !(Self::MIN_T..=Self::MAX_T).contains(&t) {
            return self.zone.civil(t).hour;
        }
        match self.zone {
            Zone::Utc => return Self::hour_with_offset(t, 0),
            Zone::Fixed(off) => return Self::hour_with_offset(t, off),
            _ => {}
        }
        let [s0, s1] = self.slots.get();
        if t >= s0.0 && t <= s0.1 {
            return Self::hour_with_offset(t, s0.2);
        }
        if t >= s1.0 && t <= s1.1 {
            return Self::hour_with_offset(t, s1.2);
        }
        if s0.0 <= s0.1 && t > s0.1 && t <= s0.1.saturating_add(Self::PROBE_STEP).min(Self::MAX_T) {
            return self.extend_slot(s0, s1, t);
        }
        if s1.0 <= s1.1 && t > s1.1 && t <= s1.1.saturating_add(Self::PROBE_STEP).min(Self::MAX_T) {
            return self.extend_slot(s1, s0, t);
        }
        let off = self.zone.offset_at(t);
        let next_hi = t.saturating_add(Self::PROBE_STEP).min(Self::MAX_T);
        if next_hi > t {
            let next_off = self.zone.offset_at(next_hi);
            if next_off == off {
                self.slots.set([(t, next_hi, off), s0]);
            } else {
                let trans = self.find_transition(t, next_hi, off);
                let pre = (t, trans - 1, off);
                let after_off = self.zone.offset_at(trans);
                if after_off == next_off {
                    self.slots.set([pre, (trans, next_hi, after_off)]);
                } else {
                    self.slots.set([pre, s0]);
                }
            }
        } else {
            self.slots.set([(t, t, off), s0]);
        }
        Self::hour_with_offset(t, off)
    }
}

/// The local hour of a Unix time (on the machine running bedside).
#[cfg(test)]
pub(super) fn local_hour(t: i64) -> u32 {
    sys::local_tm(t).hour
}

#[derive(Default)]
pub(super) struct EnergyStats {
    pub(super) kwh: f64,
    pub(super) covered_s: f64,
    pub(super) avg_w: f64,
    pub(super) idle_w: Option<f64>,
    pub(super) method: Option<energy::Method>,
}

/// Wall energy over a query's buckets, as `WallPlan` estimates it.
#[derive(Default)]
pub(super) struct EnergyAcc {
    pub(super) es: EnergyStats,
    pub(super) joules: f64,
    pub(super) ws: Vec<(f64, f64)>,
}

impl EnergyAcc {
    /// Add buckets `0..nb` of `series`; `inputs` are the plan's series (the
    /// time a bucket covers: that of its most-covered input).
    pub(super) fn feed<S: Buckets>(&mut self, plan: &energy::WallPlan, series: &[S], inputs: &[usize], nb: usize, interval: u32, step: u32) {
        for i in 0..nb {
            let Some(wl) = plan.eval(|idx| series[idx].avg(i)) else { continue };
            let covered = inputs.iter().map(|&idx| series[idx].secs(i, interval, step)).fold(0.0, f64::max);
            if covered <= 0.0 {
                continue;
            }
            self.es.method = Some(match self.es.method {
                Some(energy::Method::BatteryModel) if wl.method == energy::Method::System => energy::Method::BatteryModel,
                _ => wl.method,
            });
            self.joules += wl.w * covered;
            self.es.covered_s += covered;
            self.ws.push((wl.w, covered));
        }
    }

    pub(super) fn finish(mut self) -> EnergyStats {
        let mut es = self.es;
        es.kwh = self.joules / 3.6e6;
        if es.covered_s > 0.0 {
            es.avg_w = self.joules / es.covered_s;
        }
        if !self.ws.is_empty() {
            self.ws.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            es.idle_w = Some(weighted_percentile(&self.ws, es.covered_s, 0.05));
        }
        es
    }
}

/// What `summary` adds up while the slices of its query arrive.
pub(super) struct SummaryAcc<'a> {
    pub(super) accs: Vec<SeriesAccum>,
    pub(super) cpu_idx: Option<usize>,
    /// seconds `cpu` has samples for
    pub(super) cpu_s: f64,
    pub(super) nb_total: u64,
    pub(super) hourly_idxs: [Option<usize>; 3],
    pub(super) hour_sums: [[(f64, f64); 24]; 3],
    pub(super) wall_plan: Option<energy::WallPlan>,
    pub(super) energy_idxs: Vec<usize>,
    pub(super) energy: EnergyAcc,
    pub(super) interval: u32,
    pub(super) step: u32,
    pub(super) hour_of: &'a dyn Fn(i64) -> u32,
}

impl SummaryAcc<'_> {
    /// One slice: `series` in query order, `nb` buckets of `f_step` from `f_start`.
    pub(super) fn feed<S: Buckets>(&mut self, series: &[S], f_start: i64, f_step: u32, nb: usize) {
        self.nb_total += nb as u64;
        let mut pack_buf = Vec::new();
        for (acc, s) in self.accs.iter_mut().zip(series) {
            acc.feed_with(s, self.interval, f_step, &mut pack_buf);
        }
        if let Some(ci) = self.cpu_idx {
            let s = &series[ci];
            self.cpu_s += (0..s.nb()).map(|i| s.secs(i, self.interval, f_step)).sum::<f64>();
        }
        if f_step > 0 && f_step <= 3600 {
            for (k, idx) in self.hourly_idxs.iter().enumerate() {
                if let Some(si) = idx {
                    feed_by_hour(&mut self.hour_sums[k], &series[*si], f_start, f_step, self.interval, self.hour_of);
                }
            }
        }
        if let Some(plan) = &self.wall_plan {
            self.energy.feed(plan, series, &self.energy_idxs, nb, self.interval, self.step);
        }
    }
}

/// What `bedside summary` reports, before it is formatted.
pub(super) struct Summary {
    pub(super) label: String,
    /// the range: `start` is aligned down to a bucket boundary
    pub(super) start: i64,
    pub(super) end: i64,
    pub(super) step: u32,
    /// a bucket is one sample, not a mean of several
    pub(super) fine: bool,
    pub(super) tier: String,
    /// % of the range's `cpu` samples recorded (0 without `cpu`)
    pub(super) coverage: f64,
    pub(super) stats: Vec<Stats>,
    pub(super) energy: EnergyStats,
    /// mean by local hour of day of the HOURLY series the host has
    pub(super) hours: Vec<(&'static str, [Option<f64>; 24])>,
    pub(super) price: Option<f64>,
    pub(super) currency: String,
    /// the zone its times and hours of day are in (`--tz`)
    pub(super) tz: Zone,
}

pub fn summary(cfg: &Config, host: Option<&str>, since: Option<&str>, until: Option<&str>, metrics: Option<&str>, as_json: bool) -> io::Result<()> {
    let mut src = Source::open_unlisted(cfg, host)?;
    let (start, end) = range_in(since, "7d", until, &src.zone())?;
    src.list_recorded(start, end)?;
    let names = metrics.map(|m| src.metrics(m, start, end)).transpose()?;
    let s = compute_summary(&mut src, &cfg.thresholds, names, start, end)?;
    write_out(&if as_json { summary_json(&s, &cfg.thresholds) } else { summary_text(&s) })
}

/// Bucket step for `summary`: starts from [`pick_step`] with `MAX_BUCKETS`,
/// then snaps coarse mean steps (`step > interval`, where `summary` already
/// reports bucket means rather than individual samples) up to the next rollup
/// tier boundary when close:
/// - `45..60` (e.g. `--since 30d` = `52s`) -> `60s` (`1m` tier, ~10× less I/O)
/// - `600..900` (e.g. `--since 1y` = `660s`) -> `900s` (`15m` tier, ~15× faster)
pub(super) fn summary_step(interval: u32, span: i64) -> u32 {
    let step = pick_step(interval, span, MAX_BUCKETS);
    if step <= interval.max(1) {
        return step;
    }
    if (45..60).contains(&step) {
        60
    } else if (600..900).contains(&step) {
        900
    } else {
        step
    }
}

/// Statistics of the series `names` (None: all but the per-core ones) from
/// `start_raw` to `end`.
pub(super) fn compute_summary(src: &mut Source, thresholds: &[Threshold], names: Option<Vec<String>>, start_raw: i64, end: i64) -> io::Result<Summary> {
    let (start, step) = src.grid(start_raw, summary_step(src.interval, end - start_raw))?;
    let wanted_names: Vec<String> = names.unwrap_or_else(|| src.names.iter().filter(|n| wanted(n)).cloned().collect());
    let energy_inputs = energy::inputs(&src.names);
    let mut query_names: Vec<&str> = wanted_names.iter().map(String::as_str).collect();
    // what the coverage and the energy are read from, also when not shown
    let has_cpu = src.names.iter().any(|n| n == "cpu");
    for inp in has_cpu.then_some("cpu").into_iter().chain(energy_inputs.iter().map(String::as_str)) {
        if !query_names.contains(&inp) {
            query_names.push(inp);
        }
    }
    let interval = src.interval;
    let hour_cache = LocalHourCache::new_in(src.zone());
    let hour_of = |t: i64| hour_cache.hour(t);
    let params = src.params();

    let accs: Vec<SeriesAccum> = wanted_names.iter().map(|n| SeriesAccum::new(n.clone(), thresholds)).collect();
    let energy_idxs: Vec<usize> = energy_inputs.iter().filter_map(|e| query_names.iter().position(|&n| n == e)).collect();
    let wall_plan = (!energy_idxs.is_empty()).then(|| energy::WallPlan::new(&src.names, |nm| query_names.iter().position(|&q| q == nm), params));
    let mut acc = SummaryAcc {
        accs,
        cpu_idx: query_names.iter().position(|n| *n == "cpu"),
        cpu_s: 0.0,
        nb_total: 0,
        hourly_idxs: std::array::from_fn(|k| wanted_names.iter().position(|n| n == HOURLY[k])),
        hour_sums: [[(0.0, 0.0); 24]; 3],
        energy: EnergyAcc::default(),
        wall_plan,
        energy_idxs,
        interval,
        step,
        hour_of: &hour_of,
    };

    let mut tier = String::new();
    if !src.is_remote() {
        // Keep the reusable QueryResult L3-resident (~4-10 MB) and skip RFrame/Bucket conversion.
        let max_slice = (327_680 / query_names.len().max(1)).clamp(256, 4096);
        tier = query_local_sliced(src, &query_names, start, end, step, max_slice, |res| {
            acc.feed(&res.series, res.start, res.step, res.nb);
            Ok(())
        })?;
    } else {
        query_time_sliced_ref(src, &query_names, start, end, step, |f| {
            acc.feed(&f.series, f.start, f.step, f.nb as usize);
            tier.clone_from(&f.tier);
            Ok(())
        })?;
    }

    let stats: Vec<Stats> = std::mem::take(&mut acc.accs).into_iter().filter_map(SeriesAccum::finish).collect();
    let coverage = if acc.cpu_idx.is_some() { coverage_pct(acc.cpu_s, step, acc.nb_total) } else { 0.0 };
    let mut hours = Vec::new();
    // (buckets over an hour cannot be split by hour)
    if step <= 3600 {
        for (k, idx) in acc.hourly_idxs.iter().enumerate() {
            if idx.is_some() {
                hours.push((HOURLY[k], hour_means(acc.hour_sums[k])));
            }
        }
    }
    let es = std::mem::take(&mut acc.energy).finish();
    Ok(Summary {
        label: src.label.clone(),
        start,
        end,
        step,
        fine: step <= interval,
        tier,
        coverage,
        stats,
        energy: es,
        hours,
        price: src.num("price_per_kwh"),
        currency: src.get("currency").unwrap_or("$").to_string(),
        tz: src.zone(),
    })
}

/// `summary --json`: `thresholds` are the [thresholds] entries in effect.
pub(super) fn summary_json(s: &Summary, thresholds: &[Threshold]) -> String {
    let Summary { label, start, end, step, fine: _, tier, coverage, stats, energy: es, hours, price, currency: cur, tz } = s;
    let price = *price;
    let mut o = String::new();
    let _ = write!(
        o,
        "{{\"host\":{},\"start\":{start},\"end\":{end},\"start_iso\":{},\"end_iso\":{},\"tz\":{},\"step\":{step},\"tier\":{},\"coverage_pct\":",
        json::quote(label),
        json::quote(&tz.iso(*start)),
        json::quote(&tz.iso(*end)),
        json::quote(&tz.label()),
        json::quote(tier)
    );
    json_num(&mut o, Some(*coverage));
    o.push_str(",\"series\":[");
    for (i, s) in stats.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        let _ = write!(o, "{{\"name\":{},\"unit\":{}", json::quote(&s.name), json::quote(s.unit));
        for (k, v) in [("avg", s.avg), ("p5", s.p5), ("p50", s.p50), ("p95", s.p95), ("max", s.max)] {
            let _ = write!(o, ",\"{k}\":");
            json_num(&mut o, Some(v));
        }
        o.push_str(",\"threshold\":");
        json_num(&mut o, s.thr);
        o.push_str(",\"above_pct\":");
        json_num(&mut o, s.above);
        o.push_str(",\"above_max_pct\":");
        json_num(&mut o, s.above_max);
        o.push('}');
    }
    o.push_str("],\"energy\":{\"kwh\":");
    json_num(&mut o, Some(es.kwh));
    o.push_str(",\"avg_w\":");
    json_num(&mut o, Some(es.avg_w));
    o.push_str(",\"covered_s\":");
    json_num(&mut o, Some(es.covered_s));
    o.push_str(",\"cost\":");
    json_num(&mut o, price.map(|p| es.kwh * p));
    let _ = write!(o, ",\"currency\":{},\"idle_w\":", json::quote(cur));
    json_num(&mut o, es.idle_w);
    o.push_str(",\"idle_kwh_year\":");
    json_num(&mut o, es.idle_w.map(|w| w * 8.766));
    o.push_str(",\"idle_cost_year\":");
    json_num(&mut o, es.idle_w.zip(price).map(|(w, p)| w * 8.766 * p));
    let _ = write!(o, ",\"method\":{}}}", json::quote(es.method.map_or("none", |m| m.tag())));
    // local hour of day -> mean, 24 entries each (null = no data)
    o.push_str(",\"by_hour\":{");
    for (k, (name, hs)) in hours.iter().enumerate() {
        if k > 0 {
            o.push(',');
        }
        let _ = write!(o, "{}:[", json::quote(name));
        for (h, v) in hs.iter().enumerate() {
            if h > 0 {
                o.push(',');
            }
            json_num(&mut o, *v);
        }
        o.push(']');
    }
    // the [thresholds] entries in effect (before the built-in defaults)
    o.push_str("},\"thresholds\":[");
    for (k, t) in thresholds.iter().enumerate() {
        if k > 0 {
            o.push(',');
        }
        let _ = write!(o, "{{\"pattern\":{},\"limit\":", json::quote(&t.pattern));
        json_num(&mut o, t.limit);
        o.push('}');
    }
    o.push_str("]}\n");
    o
}

/// `summary` as text.
pub(super) fn summary_text(s: &Summary) -> String {
    let Summary { label, start, end, step, fine, tier, coverage, stats, energy: es, hours, price, currency: cur, tz } = s;
    let price = *price;
    let mut o = String::new();
    let zone = if matches!(tz, Zone::Local) { String::new() } else { format!(" ({})", tz.label()) };
    let _ = writeln!(o, "{}  ·  {} → {}{zone}  ·  coverage {coverage:.1}%  ·  {tier} tier, {step}s buckets\n", label, fmt_in(tz, *start), fmt_in(tz, *end));
    let _ = writeln!(o, "{:<18} {:>6} {:>9} {:>9} {:>9} {:>9} {:>9}  time above", "series", "unit", "avg", "p5", "p50", "p95", "max");
    for s in stats {
        let above = match (s.above, s.thr) {
            (Some(p), Some(t)) => match s.above_max {
                // its peaks were averaged away: how much it can be at most
                Some(m) if format!("{m:.1}") != format!("{p:.1}") => format!("{p:>5.1}% >{t}  (at most {m:.1}%)"),
                _ => format!("{p:>5.1}% >{t}"),
            },
            _ => String::new(),
        };
        let _ = writeln!(o, "{:<18} {:>6} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>9.1}  {above}", s.name, s.unit, s.avg, s.p5, s.p50, s.p95, s.max);
    }
    if !fine {
        let _ = writeln!(o, "(p5, p50, p95 and time above are of {step}-second means)");
    }
    o.push('\n');
    match es.method {
        Some(m) => {
            let approx = if m.is_model() { "≈" } else { "" };
            let avg_s = if es.avg_w < 10.0 && m.is_model() { format!("{:.1}", es.avg_w) } else { format!("{:.0}", es.avg_w) };
            let _ = writeln!(o, "energy   {approx}{:.2} kWh over {:.1} h  ·  avg {approx}{avg_s} W  ·  {}", es.kwh, es.covered_s / 3600.0, m.text());
            if let Some(p) = price {
                let _ = writeln!(o, "cost     {approx}{cur}{:.2} at {cur}{p}/kWh", es.kwh * p);
            }
            if let Some(w) = es.idle_w {
                let _ = write!(o, "idle     floor (p5) {w:.0} W  ·  {:.0} kWh/year", w * 8.766);
                if let Some(p) = price {
                    let _ = write!(o, "  ·  {cur}{:.0}/year", w * 8.766 * p);
                }
                o.push('\n');
            }
        }
        None => o.push_str("energy   no power series recorded\n"),
    }
    hour_table(&mut o, hours, &if matches!(tz, Zone::Local) { "local".to_string() } else { tz.label() });
    o
}

/// `--metrics a,b,g0.*`: names as given, globs expanded in the host's
/// series order; each series once.
pub(super) fn expand_metrics(list: &str, names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if crate::series::is_glob(item) {
            for n in names.iter().filter(|n| crate::series::glob_match(item.as_bytes(), n.as_bytes())) {
                if !out.contains(n) {
                    out.push(n.clone());
                }
            }
        } else if !out.iter().any(|o| o == item) {
            out.push(item.to_string());
        }
    }
    out
}

/// "by hour of day (local), averages:" (or the zone's name, `--tz`) and a
/// row per hour with data.
pub(super) fn hour_table(o: &mut String, hours: &[(&str, [Option<f64>; 24])], zone: &str) {
    if hours.is_empty() {
        return;
    }
    let _ = write!(o, "\nby hour of day ({zone}), averages:\nhour");
    for (name, _) in hours {
        let label = if *name == "mem.used" { "mem.used G" } else { name };
        let _ = write!(o, " {label:>10}");
    }
    o.push('\n');
    for h in 0..24 {
        if hours.iter().all(|(_, hs)| hs[h].is_none()) {
            continue;
        }
        let _ = write!(o, "{h:02}  ");
        for (name, hs) in hours {
            match hs[h] {
                Some(v) if *name == "mem.used" => {
                    let _ = write!(o, " {:>10.1}", v / 1024.0);
                }
                Some(v) if *name == "load1" => {
                    let _ = write!(o, " {:>10.2}", v);
                }
                Some(v) => {
                    let _ = write!(o, " {:>10.1}", v);
                }
                None => {
                    let _ = write!(o, " {:>10}", "-");
                }
            }
        }
        o.push('\n');
    }
}

pub(crate) fn write_out(s: &str) -> io::Result<()> {
    let mut so = io::stdout().lock();
    match so.write_all(s.as_bytes()).and_then(|_| so.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ref_percentiles(pairs: &[(i32, f64)]) -> (i32, i32, i32) {
        let mut sorted = pairs.to_vec();
        sorted.sort_unstable_by_key(|&(v, _)| v);
        let total: f64 = sorted.iter().map(|&(_, w)| w).sum();
        (weighted_percentile(&sorted, total, 0.05), weighted_percentile(&sorted, total, 0.50), weighted_percentile(&sorted, total, 0.95))
    }

    fn check_val_store(pairs: &[(i32, f64)], label: &str) {
        let mut vs = ValStore::Empty;
        let mut scratch = Vec::new();
        let mut total = 0.0;
        for &(v, w) in pairs {
            vs.push(v, w, &mut scratch);
            total += w;
        }
        assert_eq!(vs.is_empty(), pairs.is_empty(), "{label}");
        if !pairs.is_empty() {
            assert_eq!(vs.percentiles(total), ref_percentiles(pairs), "{label}");
        }
    }

    #[test]
    fn val_store_matches_reference_percentiles() {
        check_val_store(&[], "empty");
        check_val_store(&[(42, 1.0)], "single");
        check_val_store(&[(100, 13.0), (10, 13.0)], "two");
        check_val_store(&[(i32::MIN, 60.0), (0, 60.0), (i32::MAX, 60.0)], "extremes-uniform");

        // Uniform below COMPACT_AT (select_nth_unstable path)
        let mut s = 0x1234_5678u32;
        let mut next = || {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            s
        };
        for n in [1usize, 2, 3, 19, 20, 21, 100, 1000, COMPACT_AT - 1] {
            let pairs: Vec<(i32, f64)> = (0..n).map(|_| ((next() as i32) % 500, 13.0)).collect();
            check_val_store(&pairs, &format!("uniform-small-{n}"));
        }

        // Uniform above COMPACT_AT: low cardinality (heavy dedup)
        let low_card: Vec<(i32, f64)> = (0..15_000).map(|_| ((next() % 120) as i32 - 60, 13.0)).collect();
        check_val_store(&low_card, "uniform-low-card-15k");

        // Uniform above COMPACT_AT: high cardinality across full i32 range (multi-level merge)
        let mut high_card: Vec<(i32, f64)> = (0..20_000).map(|_| (next() as i32, 60.0)).collect();
        high_card[0].0 = i32::MIN;
        high_card[1].0 = i32::MAX;
        check_val_store(&high_card, "uniform-high-card-20k");

        // Partial leading and trailing boundary buckets (real-world query shape)
        let mut bounded: Vec<(i32, f64)> = Vec::with_capacity(10_002);
        bounded.push((999, 4.0));
        for _ in 0..10_000 {
            bounded.push(((next() % 5000) as i32, 13.0));
        }
        bounded.push((-500, 7.0));
        check_val_store(&bounded, "boundary-partial-weights");

        // Adversarial alternating mixed weights across multiple compactions
        let mixed: Vec<(i32, f64)> = (0..10_000)
            .map(|i| {
                (
                    ((next() % 3000) as i32) - 1500,
                    if i % 3 == 0 {
                        1.0
                    } else if i % 3 == 1 {
                        13.0
                    } else {
                        900.0
                    },
                )
            })
            .collect();
        check_val_store(&mixed, "alternating-mixed-10k");

        // Huge weights summing past u32::MAX (verifies u64 weight accumulation)
        let huge_w: Vec<(i32, f64)> = (0..60_000i32).map(|i| (i % 3, 86_400.0)).collect();
        check_val_store(&huge_w, "huge-u64-weight-sum");

        // Fractional weight fallback
        let frac: Vec<(i32, f64)> = (0..5_000i32).map(|i| (i % 77, if i == 4_500 { 2.5 } else { 10.0 })).collect();
        check_val_store(&frac, "fractional-fallback");
    }

    #[test]
    fn summary_step_snaps_tier_cliffs_monotonically() {
        let d = 86_400i64;
        assert_eq!(summary_step(1, 3600), 1);
        assert_eq!(summary_step(1, d), 2);
        assert_eq!(summary_step(1, 7 * d), 13);
        assert_eq!(summary_step(1, 14 * d), 25);
        assert_eq!(summary_step(1, 25 * d), 44);
        assert_eq!(summary_step(1, 28 * d), 60);
        assert_eq!(summary_step(1, 30 * d), 60);
        assert_eq!(summary_step(1, 31 * d), 60);
        assert_eq!(summary_step(1, 60 * d), 120);
        assert_eq!(summary_step(1, 180 * d), 360);
        assert_eq!(summary_step(1, 300 * d), 540);
        assert_eq!(summary_step(1, 365 * d), 900);
        assert_eq!(summary_step(1, 730 * d), 1320);
        // Never snaps a coarse sampling interval that already matches `step`.
        assert_eq!(summary_step(50, 3600), 50);
        assert_eq!(summary_step(600, 3600), 600);
        // Monotonic across all spans from 1 minute to 10 years.
        let mut prev = 0;
        for hours in (1..=3650 * 24).step_by(17) {
            let s = summary_step(1, hours * 3600);
            assert!(s >= prev, "non-monotonic at {hours}h: {s} < {prev}");
            prev = s;
        }
    }

    fn verify_hour_cache_year(zone: Zone, label: &str) {
        let cache = LocalHourCache::new_in(zone.clone());
        // Full 366-day year starting 2026-01-01T00:00:00Z in 15m buckets
        let start = 1_767_225_600i64;
        let end = start + 366 * 86_400;
        // 1. Sequential 15m sweep across the entire year (35,136 buckets)
        for t in (start..end).step_by(900) {
            assert_eq!(cache.hour(t), zone.civil(t).hour, "{label} seq t={t}");
        }
        // 2. Interleaved 3-series slice sweeps (8.5-day slices) across DST boundaries
        let cache2 = LocalHourCache::new_in(zone.clone());
        let slice = 8 * 86_400 + 43_200;
        let mut s0 = start;
        while s0 < end {
            let s1 = (s0 + slice).min(end);
            for _series in 0..3 {
                for t in (s0..s1).step_by(900) {
                    assert_eq!(cache2.hour(t), zone.civil(t).hour, "{label} interleaved t={t}");
                }
            }
            s0 = s1;
        }
        // 3. Extreme / pre-epoch timestamps
        for t in [i64::MIN, -86_400 * 500, -1, 0, i64::MAX] {
            assert_eq!(cache2.hour(t), zone.civil(t).hour, "{label} extreme t={t}");
        }
    }

    #[test]
    fn local_hour_cache_matches_civil_across_full_year_dst() {
        if let Ok(tz) = std::env::var("BEDSIDE_HOUR_CACHE_TZ") {
            verify_hour_cache_year(Zone::Local, &tz);
            return;
        }
        verify_hour_cache_year(Zone::Utc, "UTC");
        verify_hour_cache_year(Zone::Fixed(5 * 3600 + 30 * 60), "+05:30");
        // Verify real libc localtime_r rules across Northern, Southern, and 30-min DST zones.
        for tz in ["EST5EDT,M3.2.0,M11.1.0", "NZST-12NZDT,M9.5.0,M4.1.0/3", "LHST-10:30LHDT-11:00,M10.1.0,M4.1.0"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "report::summary::tests::local_hour_cache_matches_civil_across_full_year_dst", "--test-threads=1"])
                .env("BEDSIDE_HOUR_CACHE_TZ", tz)
                .env("TZ", tz)
                .output()
                .unwrap();
            assert!(out.status.success(), "{tz}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        }
    }

    #[cfg(feature = "storage")]
    #[test]
    fn summary_30d_and_1y_select_rollup_tiers() {
        let data = crate::store::TmpDir::new("summary-tiers");
        let cfg = Config {
            data_dir: data.0.clone(),
            socket: data.0.join("no-daemon").to_string_lossy().into_owned(),
            interval: 1,
            tiers: store::Tiers::default(),
            ..Config::default()
        };
        let now = sys::now();
        let hour = now - now.rem_euclid(3600) - 7200;
        let mut scratch = crate::codec::Scratch::new();
        let vals = vec![250i64; 3600];
        let raw_dir = store::tier_dir(&data.0, "raw");
        sys::mkdirp(&raw_dir).unwrap();
        let h = store::Hour { start: hour, interval: 1, series: vec![store::OwnedSeries { name: "cpu".into(), scale: 10, vals: vals.clone() }] };
        std::fs::write(raw_dir.join(store::chunk_name(hour)), h.encode(&mut scratch).unwrap()).unwrap();
        let raw = [store::RawSeries { name: "cpu", scale: 10, vals: &vals }];
        for t in cfg.tiers.rollups() {
            store::rollup_into(&mut scratch, &data.0, &t, hour, 1, &raw).unwrap();
        }
        let mut src = Source::open(&cfg, None).unwrap();
        for (days, want_tier, want_step) in [(7, "raw", 13), (30, "1m", 60), (365, "15m", 900)] {
            let s = compute_summary(&mut src, &[], None, now - days * 86_400, now).unwrap();
            assert_eq!((s.tier.as_str(), s.step), (want_tier, want_step), "{days}d");
            assert_eq!(s.stats.len(), 1);
            assert!((s.stats[0].avg - 25.0).abs() < 1e-6);
        }
    }
}
