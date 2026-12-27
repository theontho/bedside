use super::weighted_percentile;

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

pub(super) enum Pending {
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

pub(super) enum ValStore {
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
    pub(super) fn is_empty(&self) -> bool {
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
    pub(super) fn push(&mut self, v: i32, w: f64, scratch: &mut Vec<u8>) {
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

    pub(super) fn percentiles(self, total: f64) -> (i32, i32, i32) {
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
}
