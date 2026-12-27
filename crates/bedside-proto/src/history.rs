//! History query answer (`C`) framing, decoding, and bucket types.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(doc)]
use crate::check_query;
use crate::codec::{Corrupt, Put, Reader};
use crate::{Agg, MAX_BUCKETS, MAX_FRAME, NONE, QueryResult, begin, bytes16, clamp32, end, err, read_str16, resp, str16};

/// The header of a history answer: start, step, bucket count, tier,
/// number of series.
fn write_result_head(b: &mut Vec<u8>, res: &QueryResult) {
    b.i64le(res.start);
    b.u32le(res.step);
    b.u32le(res.nb as u32);
    str16(b, &res.tier);
    b.u16le(res.series.len() as u16);
}

/// The history answer would not fit in a frame ([`MAX_FRAME`]):
/// [`history_frame`] wrote nothing, and the daemon answers
/// [`err::TOO_LARGE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(err::TOO_LARGE)
    }
}

impl std::error::Error for TooLarge {}

/// Answer a query (`c`): a `C` frame. Each series is str16 name (the
/// request's raw bytes when given, so a name that is not UTF-8 is echoed
/// back), u32 scale (0 goes out as 1), u32 len, then `len` bytes: for each
/// bucket with data, varint count of empty buckets before it, varint n,
/// svarint avg minus the previous such bucket's avg (0 before the first),
/// svarint avg - min, svarint max - avg; then the varint count of trailing
/// empty buckets, if any. After the last series, for each series in the same
/// order: the seconds its buckets with data cover ([`RSeries::secs`]), as
/// varint `k + 1`, varint count for a run of buckets whose seconds are `k * n`,
/// or varint 0, varint seconds for one bucket.
///
/// [`check_query`] bounds a query by 16 bytes a bucket; packed buckets
/// take a few bytes each, but a series of far-apart values can take up to
/// 23. An answer that would still pass [`MAX_FRAME`] is not written: Err,
/// and `b` is as it was.
pub fn history_frame(b: &mut Vec<u8>, res: &QueryResult, raw: Option<&[&[u8]]>) -> Result<(), TooLarge> {
    history_frame_with_limit(b, res, raw, MAX_FRAME as usize)
}

pub(crate) fn history_frame_with_limit(b: &mut Vec<u8>, res: &QueryResult, raw: Option<&[&[u8]]>, max_frame: usize) -> Result<(), TooLarge> {
    if res.series.len() > u16::MAX as usize || res.nb > u32::MAX as usize {
        return Err(TooLarge);
    }
    let at = begin(b, resp::COMPACT);
    let est = res.series.len().saturating_mul(res.nb.min(512).saturating_mul(4).saturating_add(24)).min(max_frame / 4);
    b.reserve(est);
    write_result_head(b, res);
    for (i, s) in res.series.iter().enumerate() {
        bytes16(b, raw.and_then(|r| r.get(i)).copied().unwrap_or(s.name.as_bytes()));
        b.u32le(if s.scale == 0 { 1 } else { s.scale });
        let len_at = b.len();
        b.u32le(0);
        let mut empty = 0u64;
        let mut prev = 0i64;
        for a in &s.aggs {
            if a.n <= 0 {
                empty += 1;
                continue;
            }
            // Fast path for single-sample raw buckets (n == 1, min == max):
            // skips float division/round and writes zero min/max spreads directly.
            if a.n == 1 && a.min == a.max {
                let avg = clamp32(a.min) as i64;
                let zavg = crate::codec::zigzag(avg - prev);
                if empty == 0 && zavg < 0x80 {
                    b.extend_from_slice(&[0, 1, zavg as u8, 0, 0]);
                } else {
                    b.varint(empty);
                    empty = 0;
                    b.push(1);
                    b.varint(zavg);
                    b.extend_from_slice(&[0, 0]);
                }
                prev = avg;
                continue;
            }
            let bk = Bucket::of(a);
            let avg = bk.avg as i64;
            let zavg = crate::codec::zigzag(avg - prev);
            let zmin = crate::codec::zigzag(avg - bk.min as i64);
            let zmax = crate::codec::zigzag(bk.max as i64 - avg);
            if empty == 0 && (bk.n as u64 | zavg | zmin | zmax) < 0x80 {
                b.extend_from_slice(&[0, bk.n as u8, zavg as u8, zmin as u8, zmax as u8]);
            } else {
                b.varint(empty);
                empty = 0;
                b.varint(bk.n as u64);
                b.varint(zavg);
                b.varint(zmin);
                b.varint(zmax);
            }
            prev = avg;
        }
        if empty > 0 {
            b.varint(empty);
        }
        let len = (b.len() - len_at - 4) as u32;
        b[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
        if b.len() - at - 4 > max_frame {
            b.truncate(at);
            return Err(TooLarge);
        }
    }
    for s in &res.series {
        write_secs(b, &s.aggs);
    }
    if b.len() - at - 4 > max_frame {
        b.truncate(at);
        return Err(TooLarge);
    }
    end(b, at);
    Ok(())
}

/// The seconds a bucket's samples cover, as [`RSeries::secs`] holds them.
#[inline]
fn secs32(a: &Agg) -> u32 {
    if a.n <= 0 { 0 } else { a.secs.clamp(0, u32::MAX as i64) as u32 }
}

/// The covered seconds of a series' buckets with data (see [`history_frame`]).
fn write_secs(b: &mut Vec<u8>, aggs: &[Agg]) {
    // buckets in a row whose seconds are this multiple of their n
    let (mut k, mut count) = (0u64, 0u64);
    let flush = |b: &mut Vec<u8>, k: u64, count: &mut u64| {
        if *count > 0 {
            b.varint(k + 1);
            b.varint(std::mem::take(count));
        }
    };
    for a in aggs {
        if a.n <= 0 {
            continue;
        }
        let secs = a.secs.clamp(0, u32::MAX as i64) as u64;
        let n = a.n.min(i32::MAX as i64) as u64;
        // Fast path: continuing the active constant-ratio run (e.g. 1s or 2s
        // sampling interval) avoids two 64-bit integer divisions per bucket.
        // `k <= u32::MAX` and `n <= i32::MAX`, so `k * n` cannot overflow `u64`.
        if count > 0 && secs == k * n {
            count += 1;
            continue;
        }
        let q = secs / n;
        if q * n != secs {
            flush(b, k, &mut count);
            b.varint(0);
            b.varint(secs);
            continue;
        }
        if q != k {
            flush(b, k, &mut count);
            k = q;
        }
        count += 1;
    }
    flush(b, k, &mut count);
}

/// Read what [`write_secs`] wrote for `buckets` into `out` (reusing `out`'s allocation).
fn read_secs_into(r: &mut Reader, buckets: &[Bucket], out: &mut Vec<u32>) -> Result<(), Corrupt> {
    out.clear();
    out.resize(buckets.len(), 0);
    let (mut k, mut count) = (0u64, 0u64);
    for (o, bk) in out.iter_mut().zip(buckets) {
        if bk.n <= 0 {
            continue;
        }
        if count == 0 {
            match r.varint()? {
                0 => {
                    *o = u32::try_from(r.varint()?).map_err(|_| Corrupt)?;
                    continue;
                }
                v => (k, count) = (v - 1, r.varint()?),
            }
            if count == 0 {
                return Err(Corrupt);
            }
        }
        count -= 1;
        *o = if k == 1 { bk.n as u32 } else { k.checked_mul(bk.n as u64).and_then(|s| u32::try_from(s).ok()).ok_or(Corrupt)? };
    }
    if count > 0 { Err(Corrupt) } else { Ok(()) }
}

/// One bucket of a history answer. Values are stored integers (real value
/// = value / the series' scale); all three are [`NONE`] where `n` is 0.
/// The wire format's fixed four numbers: [`RSeries::bucket`] reads one
/// in real units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bucket {
    /// raw samples in the bucket
    pub n: i32,
    /// the smallest value
    pub min: i32,
    /// the n-weighted mean, rounded
    pub avg: i32,
    /// the largest value
    pub max: i32,
}

impl Bucket {
    /// A query bucket as the wire carries it.
    #[inline]
    pub fn of(a: &Agg) -> Bucket {
        if a.n <= 0 {
            return Bucket { n: 0, min: NONE, avg: NONE, max: NONE };
        }
        if a.n == 1 && a.min == a.max {
            let v = clamp32(a.min);
            return Bucket { n: 1, min: v, avg: v, max: v };
        }
        let avg = a.sum / a.n as f64;
        Bucket { n: a.n.min(i32::MAX as i64) as i32, min: clamp32(a.min), avg: clamp32(avg.round() as i64), max: clamp32(a.max) }
    }
}

/// One series of a history answer. Later versions may add fields: build
/// one with [`RSeries::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RSeries {
    /// the series name (docs/PROTOCOL.md, "Series")
    pub name: String,
    /// stored = real × scale
    pub scale: u32,
    /// the answer's `nb` buckets, stored integers
    pub buckets: Vec<Bucket>,
    /// the seconds the samples of each bucket cover, each sample counted at
    /// the interval it was taken at ([`RSeries::covered`]); 0 for a bucket
    /// without data, and empty when the daemon did not say
    pub secs: Vec<u32>,
}

impl RSeries {
    /// A series of these buckets (stored integers; real = stored / `scale`).
    pub fn new(name: impl Into<String>, scale: u32, buckets: Vec<Bucket>) -> RSeries {
        RSeries { name: name.into(), scale, buckets, secs: Vec::new() }
    }

    /// The seconds bucket i's samples cover; None without data, or when the
    /// daemon did not say (an older one). A sampling interval longer than the
    /// bucket covers more than the bucket's width.
    pub fn covered(&self, i: usize) -> Option<u32> {
        self.secs.get(i).copied().filter(|&s| s > 0)
    }

    /// Real value of bucket i's average, if it has data.
    pub fn avg(&self, i: usize) -> Option<f64> {
        let bk = self.buckets.get(i)?;
        if bk.n <= 0 { None } else { Some(bk.avg as f64 / self.scale.max(1) as f64) }
    }

    /// Bucket i in real units (each value divided by the scale), if it has
    /// data: how many samples, their smallest, mean and largest value.
    pub fn bucket(&self, i: usize) -> Option<BucketStats> {
        let bk = self.buckets.get(i)?;
        if bk.n <= 0 {
            return None;
        }
        let s = self.scale.max(1) as f64;
        Some(BucketStats { n: bk.n as u32, min: bk.min as f64 / s, avg: bk.avg as f64 / s, max: bk.max as f64 / s })
    }
}

/// One bucket of a history answer in real units ([`RSeries::bucket`]).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct BucketStats {
    /// raw samples in the bucket (more than 0)
    pub n: u32,
    /// the smallest value
    pub min: f64,
    /// the n-weighted mean
    pub avg: f64,
    /// the largest value
    pub max: f64,
}

/// `[start, end)` widened to whole multiples of `step` seconds (`start`
/// rounded down, `end` up; Unix time), so that the buckets of a history
/// query fall on the same boundaries whenever it is asked: a bar chart
/// that asks every few seconds keeps its bars still. A query's buckets
/// start at its `start` exactly (docs/PROTOCOL.md, "Query semantics");
/// the daemon does not align them. A step of 0 counts as 1.
///
/// ```
/// assert_eq!(bedside_proto::align(1_000_007, 1_000_100, 60), (999_960, 1_000_140));
/// assert_eq!(bedside_proto::align(-7, 5, 10), (-10, 10));
/// ```
pub fn align(start: i64, end: i64, step: u32) -> (i64, i64) {
    let step = step.max(1) as i64;
    let s = start.div_euclid(step).saturating_mul(step);
    let e = end.div_euclid(step).saturating_mul(step);
    let e = if e < end { e.saturating_add(step) } else { e };
    (s, e)
}

/// Unix seconds as a [`SystemTime`] (times before 1970 too). A time past
/// what the system's `SystemTime` holds (Windows: some 30,000 years, and
/// none before 1601), which only a broken or hostile daemon sends, is
/// [`UNIX_EPOCH`].
pub fn system_time(t: i64) -> SystemTime {
    let d = Duration::from_secs(t.unsigned_abs());
    if t >= 0 { UNIX_EPOCH.checked_add(d) } else { UNIX_EPOCH.checked_sub(d) }.unwrap_or(UNIX_EPOCH)
}

/// A [`SystemTime`] as Unix seconds, rounded down (towards the past).
pub fn unix_secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => {
            let d = e.duration();
            let s = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
            if d.subsec_nanos() > 0 { -s - 1 } else { -s }
        }
    }
}

/// A decoded history answer (`C`). Later versions may add fields: build
/// one with [`RFrame::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RFrame {
    /// start of the first bucket, Unix seconds
    pub start: i64,
    /// bucket width, seconds
    pub step: u32,
    /// number of buckets in each series
    pub nb: u32,
    /// the storage tier the buckets came from (`raw`, `1m`, `15m`)
    pub tier: String,
    /// the series, in the order asked
    pub series: Vec<RSeries>,
}

impl RFrame {
    /// An answer of `nb` buckets of `step` seconds from `start` (Unix
    /// seconds), from storage tier `tier`; each series should hold `nb`
    /// buckets.
    pub fn new(start: i64, step: u32, nb: u32, tier: impl Into<String>, series: Vec<RSeries>) -> RFrame {
        RFrame { start, step, nb, tier: tier.into(), series }
    }

    /// The series named `name`.
    pub fn find(&self, name: &str) -> Option<&RSeries> {
        self.series.iter().find(|s| s.name == name)
    }
    /// Lookup closure over bucket i (real values).
    pub fn at(&self, i: usize) -> impl Fn(&str) -> Option<f64> + '_ {
        move |name| self.find(name).and_then(|s| s.avg(i))
    }

    /// Build a sorted name index for `O(log S)` lookups across many buckets
    /// ([`RFrameIndex`]).
    ///
    /// Prefer this over [`RFrame::find`] / [`RFrame::at`] when reading many
    /// series or iterating over every bucket of a wide answer.
    ///
    /// ```
    /// # let res = bedside_proto::QueryResult::new(&["mem.used", "cpu"], 60, 180, 60, "raw");
    /// # let f = bedside_proto::RFrame::from_result(&res);
    /// let idx = f.index();
    /// assert_eq!(idx.find("cpu").map(|s| s.name.as_str()), Some("cpu"));
    /// assert!(idx.find("missing").is_none());
    /// ```
    pub fn index(&self) -> RFrameIndex<'_> {
        let n = u32::try_from(self.series.len()).expect("RFrame has more than u32::MAX series");
        let mut by_name: Vec<u32> = (0..n).collect();
        // stable: equal names stay in the order stored, matching RFrame::find
        by_name.sort_by(|&a, &b| self.series[a as usize].name.cmp(&self.series[b as usize].name));
        RFrameIndex { frame: self, by_name }
    }

    /// The start of bucket i, Unix seconds (`start + i * step`; buckets
    /// past `nb` are not checked).
    pub fn bucket_start(&self, i: usize) -> i64 {
        self.start.saturating_add((i as i64).saturating_mul(self.step as i64))
    }

    /// The start of bucket i as a [`SystemTime`].
    pub fn bucket_time(&self, i: usize) -> SystemTime {
        system_time(self.bucket_start(i))
    }

    /// The bucket width as a [`Duration`].
    pub fn step_duration(&self) -> Duration {
        Duration::from_secs(self.step as u64)
    }

    /// Each bucket of the series `name` with the time it starts: `nb`
    /// items, None for a bucket without data; nothing when no series has
    /// that name.
    ///
    /// ```
    /// # let res = bedside_proto::QueryResult::new(&["cpu"], 60, 180, 60, "raw");
    /// # let h = bedside_proto::RFrame::from_result(&res);
    /// for (t, b) in h.buckets("cpu") {
    ///     println!("{t:?}: {:?}", b.map(|b| (b.min, b.avg, b.max)));
    /// }
    /// ```
    pub fn buckets<'a>(&'a self, name: &str) -> impl Iterator<Item = (SystemTime, Option<BucketStats>)> + 'a {
        let s = self.find(name);
        let n = if s.is_some() { self.nb as usize } else { 0 };
        (0..n).map(move |i| (self.bucket_time(i), s.and_then(|s| s.bucket(i))))
    }

    /// Convert an in-process query result (the file fallback of the CLI).
    pub fn from_result(res: &QueryResult) -> RFrame {
        let series = res
            .series
            .iter()
            .map(|s| RSeries {
                name: s.name.clone(),
                scale: if s.scale == 0 { 1 } else { s.scale },
                buckets: s.aggs.iter().map(Bucket::of).collect(),
                secs: s.aggs.iter().map(secs32).collect(),
            })
            .collect();
        RFrame { start: res.start, step: res.step, nb: res.nb as u32, tier: res.tier.clone(), series }
    }
}

/// Decode a history answer (`C`) into an existing [`RFrame`], reusing its
/// `series`, `buckets`, and `secs` allocations across time-sliced queries.
pub fn decode_history_into(payload: &[u8], out: &mut RFrame) -> Result<(), Corrupt> {
    let mut r = Reader::new(payload);
    let start = r.i64le()?;
    let step = r.u32le()?;
    let nb = r.u32le()?;
    if nb as u64 > MAX_BUCKETS {
        return Err(Corrupt);
    }
    let nb_us = nb as usize;
    let tier = read_str16(&mut r)?;
    let ns = r.u16le()?;
    // gaps expand to empty buckets without costing wire bytes, so bound the
    // total the way check_query bounds a query on the server: 16 bytes a
    // bucket must fit in one frame
    if ns as u64 * nb as u64 > MAX_FRAME as u64 / 16 {
        return Err(Corrupt);
    }
    let ns_us = ns as usize;
    out.start = start;
    out.step = step;
    out.nb = nb;
    out.tier.clear();
    out.tier.push_str(tier);
    out.series.truncate(ns_us);
    while out.series.len() < ns_us {
        out.series.push(RSeries { name: String::new(), scale: 0, buckets: Vec::new(), secs: Vec::new() });
    }
    let empty = Bucket { n: 0, min: NONE, avg: NONE, max: NONE };
    let i32_of = |v: Option<i64>| v.and_then(|v| i32::try_from(v).ok()).ok_or(Corrupt);
    for s in &mut out.series {
        let name = read_str16(&mut r)?;
        if s.name != name {
            s.name.clear();
            s.name.push_str(name);
        }
        s.scale = r.u32le()?;
        let len = r.u32le()? as usize;
        let mut br = Reader::new(r.take(len)?);
        let b = &mut s.buckets;
        b.clear();
        b.reserve(nb_us);
        let mut prev = 0i64;
        while b.len() < nb_us {
            // Fast path for the common 5-byte contiguous bucket record:
            // gap == 0, 1-byte n (1..=127), 1-byte zigzag davg/dmin/dmax.
            let rem = br.remaining();
            if rem.len() >= 5 && rem[0] == 0 && rem[1] != 0 && (rem[1] | rem[2] | rem[3] | rem[4]) < 0x80 {
                let avg64 = prev + crate::codec::unzigzag(rem[2] as u64);
                let (min64, max64) = if (rem[3] | rem[4]) == 0 {
                    (avg64, avg64)
                } else {
                    (avg64 - crate::codec::unzigzag(rem[3] as u64), avg64 + crate::codec::unzigzag(rem[4] as u64))
                };
                if let (Ok(avg), Ok(min), Ok(max)) = (i32::try_from(avg64), i32::try_from(min64), i32::try_from(max64)) {
                    br.advance(5);
                    prev = avg64;
                    b.push(Bucket { n: rem[1] as i32, min, avg, max });
                    continue;
                }
            }
            let gap = br.varint()?;
            if gap > 0 {
                if gap > (nb_us - b.len()) as u64 {
                    return Err(Corrupt);
                }
                b.resize(b.len() + gap as usize, empty);
                if b.len() == nb_us {
                    break;
                }
            }
            let n = br.varint()?;
            if n == 0 || n > i32::MAX as u64 {
                return Err(Corrupt);
            }
            let avg = i32_of(prev.checked_add(br.svarint()?))?;
            let dmin = br.svarint()?;
            let dmax = br.svarint()?;
            let (min, max) =
                if dmin == 0 && dmax == 0 { (avg, avg) } else { (i32_of((avg as i64).checked_sub(dmin))?, i32_of((avg as i64).checked_add(dmax))?) };
            prev = avg as i64;
            b.push(Bucket { n: n as i32, min, avg, max });
        }
        if br.rest() != 0 {
            return Err(Corrupt);
        }
        s.secs.clear();
    }
    // an older daemon leaves them out
    if r.rest() > 0 {
        for s in &mut out.series {
            read_secs_into(&mut r, &s.buckets, &mut s.secs)?;
        }
    }
    Ok(())
}

/// Decode a history answer: a `C` payload, after the type byte (see
/// [`history_frame`]).
pub fn decode_history(payload: &[u8]) -> Result<RFrame, Corrupt> {
    let mut out = RFrame::new(0, 1, 0, "", Vec::new());
    decode_history_into(payload, &mut out)?;
    Ok(out)
}

/// A sorted name index over an [`RFrame`], built by [`RFrame::index`].
///
/// [`RFrame::find`] and [`RFrame::at`] scan [`RFrame::series`] linearly on
/// every lookup. Building an `RFrameIndex` once takes `O(S log S)` time and
/// answers [`RFrameIndex::find`] and [`RFrameIndex::at`] in `O(log S)` time,
/// matching [`RFrame::find`]'s first-match semantics on duplicate names.
#[derive(Clone, Debug)]
pub struct RFrameIndex<'a> {
    frame: &'a RFrame,
    /// positions in `frame.series`, sorted stably by series name
    by_name: Vec<u32>,
}

impl<'a> RFrameIndex<'a> {
    /// The underlying [`RFrame`].
    pub fn frame(&self) -> &'a RFrame {
        self.frame
    }

    /// The first series named `name`, in `O(log S)` time.
    pub fn find(&self, name: &str) -> Option<&'a RSeries> {
        let at = self.by_name.partition_point(|&i| self.frame.series[i as usize].name.as_str() < name);
        let s = self.frame.series.get(*self.by_name.get(at)? as usize)?;
        (s.name == name).then_some(s)
    }

    /// Lookup closure over bucket `i` (real values), using `O(log S)` name
    /// lookups.
    pub fn at(&self, i: usize) -> impl Fn(&str) -> Option<f64> + '_ {
        move |name| self.find(name).and_then(|s| s.avg(i))
    }

    /// Each bucket of the series `name` with the time it starts, like
    /// [`RFrame::buckets`] with an `O(log S)` name lookup.
    pub fn buckets(&self, name: &str) -> impl Iterator<Item = (SystemTime, Option<BucketStats>)> + 'a {
        let s = self.find(name);
        let frame = self.frame;
        let n = if s.is_some() { frame.nb as usize } else { 0 };
        (0..n).map(move |i| (frame.bucket_time(i), s.and_then(|s| s.bucket(i))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_series(name: &str, scale: u32, vals: &[Option<i32>]) -> RSeries {
        let buckets = vals
            .iter()
            .map(|&v| match v {
                Some(x) => Bucket { n: 1, min: x, avg: x, max: x },
                None => Bucket { n: 0, min: NONE, avg: NONE, max: NONE },
            })
            .collect();
        RSeries { name: name.to_string(), scale, buckets, secs: Vec::new() }
    }

    #[test]
    fn rframe_index_empty_frame() {
        let f = RFrame::new(1000, 60, 0, "raw", Vec::new());
        let idx = f.index();
        assert!(idx.find("cpu").is_none());
        assert!(idx.find("").is_none());
        assert_eq!(idx.at(0)("cpu"), None);
        assert_eq!(idx.buckets("cpu").count(), 0);
        assert_eq!(idx.frame(), &f);
    }

    #[test]
    fn rframe_index_duplicate_names_match_first() {
        let f = RFrame::new(
            1000,
            60,
            2,
            "raw",
            vec![
                mk_series("mem.used", 1, &[Some(500), Some(600)]),
                mk_series("cpu", 10, &[Some(123), None]),
                mk_series("cpu", 10, &[Some(999), Some(888)]),
                mk_series("a.first", 1, &[Some(7), Some(8)]),
                mk_series("cpu", 10, &[Some(444), Some(555)]),
            ],
        );
        let idx = f.index();
        for name in ["cpu", "mem.used", "a.first", "missing", "a", "z", ""] {
            assert_eq!(idx.find(name), f.find(name), "find mismatch for {name:?}");
            for b in 0..3 {
                assert_eq!(idx.at(b)(name), f.at(b)(name), "at({b}) mismatch for {name:?}");
            }
        }
        assert_eq!(idx.at(0)("cpu"), Some(12.3));
        assert_eq!(idx.at(1)("cpu"), None);
    }

    #[test]
    fn rframe_index_large_512_series_parity() {
        let mut series = Vec::with_capacity(512);
        // Deliberately unsorted order (reverse + interleaved prefixes)
        for i in (0..512).rev() {
            let name = match i % 4 {
                0 => format!("cg.pod-{i:04}.cpu"),
                1 => format!("n.eth{i}.rx"),
                2 => format!("c.{i}"),
                _ => format!("d.nvme{i}.u"),
            };
            series.push(mk_series(&name, 10, &[Some(i * 10), (i % 7 != 0).then_some(i * 5)]));
        }
        let f = RFrame::new(1_700_000_000, 60, 2, "1m", series);
        let idx = f.index();
        for s in &f.series {
            assert_eq!(idx.find(&s.name), f.find(&s.name));
            assert_eq!(idx.at(0)(&s.name), f.at(0)(&s.name));
            assert_eq!(idx.at(1)(&s.name), f.at(1)(&s.name));
        }
        for absent in ["", "a", "c.9999", "cg.pod-0000", "n.eth0.tx", "zzz"] {
            assert_eq!(idx.find(absent), None);
            assert_eq!(idx.at(0)(absent), None);
        }
        let b_idx: Vec<_> = idx.buckets(&f.series[42].name).collect();
        let b_lin: Vec<_> = f.buckets(&f.series[42].name).collect();
        assert_eq!(b_idx, b_lin);
    }
}
