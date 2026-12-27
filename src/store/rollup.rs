use super::*;

// ---------------------------------------------------------------- rollups

/// The entries of a chunk that `old_rollup` validated.
pub(super) fn entries_of(data: &[u8]) -> ChunkReader<'_> {
    ChunkReader::open_header(&data[..data.len() - 4]).expect("validated by old_rollup")
}

/// O(1) first-unused index lookup by series name, preserving duplicate-name order.
pub(super) struct NameIndex<'a> {
    pub(super) head: std::collections::HashMap<&'a str, usize, sys::FastBuildHasher>,
    pub(super) next: Vec<usize>,
    pub(super) used: Vec<bool>,
}

impl<'a> NameIndex<'a> {
    pub(super) fn new<I>(names: I, len: usize) -> Self
    where
        I: DoubleEndedIterator<Item = &'a str> + ExactSizeIterator,
    {
        let mut head = std::collections::HashMap::with_capacity_and_hasher(len, sys::FastBuildHasher::default());
        let mut next = vec![usize::MAX; len];
        for (i, name) in names.enumerate().rev() {
            if let Some(prev) = head.insert(name, i) {
                next[i] = prev;
            }
        }
        NameIndex { head, next, used: vec![false; len] }
    }

    pub(super) fn peek(&self, name: &str) -> Option<usize> {
        self.head.get(name).copied()
    }

    pub(super) fn consume(&mut self, name: &str) -> Option<usize> {
        let i = self.head.get(name).copied()?;
        self.used[i] = true;
        let nxt = self.next[i];
        if nxt != usize::MAX {
            *self.head.get_mut(name).expect("present") = nxt;
        } else {
            self.head.remove(name);
        }
        Some(i)
    }

    pub(super) fn is_used(&self, i: usize) -> bool {
        self.used[i]
    }
}

/// One raw series as input to rollups (slots at the raw interval).
pub struct RawSeries<'a> {
    pub name: &'a str,
    pub scale: u32,
    pub vals: &'a [i64],
}

/// One series of a raw chunk, decoded (one value per slot).
pub struct OwnedSeries {
    pub name: String,
    pub scale: u32,
    pub vals: Vec<i64>,
}

/// One raw hour: what a raw chunk file holds, decoded.
pub struct Hour {
    pub start: i64,
    /// seconds a slot
    pub interval: u32,
    pub series: Vec<OwnedSeries>,
}

/// Seconds in a raw chunk.
pub const HOUR: u32 = 3600;

pub(super) fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

impl Hour {
    /// Encode as a raw chunk file.
    pub fn encode(&self, scratch: &mut Scratch) -> io::Result<Vec<u8>> {
        let mut w = ChunkWriter::new(Kind::Raw, self.start, self.interval, HOUR / self.interval);
        for s in &self.series {
            w.add_series(scratch, &s.name, s.scale, &[&s.vals])?;
        }
        Ok(w.finish())
    }

    /// The raw chunk file for `start`, at whatever interval it was sampled;
    /// Corrupt when the data is not one.
    pub fn decode(data: &[u8], start: i64) -> Result<Hour, Corrupt> {
        let mut r = ChunkReader::open(data)?;
        if r.kind != Kind::Raw || r.start != start || r.slots.checked_mul(r.interval) != Some(HOUR) {
            return Err(Corrupt);
        }
        let slots = r.slots as usize;
        let (mut series, mut u) = (Vec::new(), Vec::new());
        while let Some(e) = r.next_entry()? {
            let mut vals = vec![MISSING; slots];
            decode_entry(&e, &mut vals, slots, &mut u)?;
            series.push(OwnedSeries { name: e.name.into_owned(), scale: e.scale.max(1), vals });
        }
        Ok(Hour { start, interval: r.interval, series })
    }

    /// Put the hour on slots of `to` seconds (a divisor of its interval).
    /// Each sample fills the slots its interval covered, so that counts,
    /// means and covered time stay right beside finer samples.
    pub(super) fn regrid(&mut self, to: u32) {
        let k = (self.interval / to) as usize;
        if k > 1 {
            for s in &mut self.series {
                s.vals = s.vals.iter().flat_map(|&v| std::iter::repeat_n(v, k)).collect();
            }
        }
        self.interval = to;
    }

    /// Merge the same hour as stored before into this one. A slot keeps the
    /// value it has here and takes the old one only where it has none, so
    /// nothing stored before is lost and the newer sample wins where both
    /// have one. Hours sampled at two intervals (it was changed within the
    /// hour) are merged on the slots both fit.
    pub fn merge(&mut self, mut old: Hour) {
        let iv = gcd(self.interval, old.interval);
        self.regrid(iv);
        old.regrid(iv);
        if self.series.len() > 16 {
            let mut idx: std::collections::HashMap<String, usize, sys::FastBuildHasher> =
                std::collections::HashMap::with_capacity_and_hasher(self.series.len(), sys::FastBuildHasher::default());
            for (i, s) in self.series.iter().enumerate() {
                idx.entry(s.name.clone()).or_insert(i);
            }
            for o in old.series {
                if let Some(&i) = idx.get(&o.name) {
                    let s = &mut self.series[i];
                    for (v, &ov) in s.vals.iter_mut().zip(&o.vals) {
                        if *v == MISSING && ov != MISSING {
                            *v = rescale(ov, o.scale, s.scale);
                        }
                    }
                } else {
                    idx.insert(o.name.clone(), self.series.len());
                    self.series.push(o);
                }
            }
            return;
        }
        for o in old.series {
            match self.series.iter_mut().find(|s| s.name == o.name) {
                Some(s) => {
                    for (v, &ov) in s.vals.iter_mut().zip(&o.vals) {
                        if *v == MISSING && ov != MISSING {
                            *v = rescale(ov, o.scale, s.scale);
                        }
                    }
                }
                None => self.series.push(o),
            }
        }
    }
}

/// Column-major buffer of the rollup columns of one chunk.
pub(super) struct Cols {
    pub(super) buf: Vec<i64>,
    pub(super) slots: usize,
}

impl Cols {
    pub(super) fn new(slots: usize) -> Self {
        Cols { buf: vec![MISSING; ROLLUP_COLS * slots], slots }
    }
    pub(super) fn col(&mut self, c: usize) -> &mut [i64] {
        &mut self.buf[c * self.slots..(c + 1) * self.slots]
    }
    pub(super) fn refs(&self) -> [&[i64]; ROLLUP_COLS] {
        let s = self.slots;
        [&self.buf[..s], &self.buf[s..2 * s], &self.buf[2 * s..3 * s], &self.buf[3 * s..4 * s], &self.buf[4 * s..]]
    }
}

/// Read the existing rollup chunk at `cstart`: None when there is none, or
/// when it is corrupt or mismatched (it is moved aside). One that cannot be
/// read is an error: taking it for absent would overwrite it. Its entries
/// are read with `entries_of`.
pub(super) fn old_rollup(dir: &Path, tier: &Tier, cstart: i64) -> io::Result<Option<Vec<u8>>> {
    let data = match read_chunk(dir, cstart) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", dir.join(chunk_name(cstart)).display()))),
    };
    let sound = |mut o: ChunkReader| {
        while let Some(_e) = o.next_entry()? {}
        Ok::<bool, Corrupt>(o.slots == tier.slots() && o.interval == tier.interval && o.start == cstart && o.kind == Kind::Rollup)
    };
    if ChunkReader::open(&data).and_then(sound) == Ok(true) {
        return Ok(Some(data));
    }
    preserve_corrupt(dir, cstart);
    Ok(None)
}

/// What a rollup chunk takes in: one series with the buckets it adds.
pub(super) trait RollupSource {
    fn name(&self) -> &str;
    fn scale(&self) -> u32;
    /// whether it adds any bucket
    fn has_data(&self) -> bool;
    /// write its buckets into the columns at scale `to`; a bucket it has no
    /// data for keeps what the chunk had
    fn fill(&self, cols: &mut Cols, to: u32, tier_iv: i64);
}

/// Merge `src` into the rollup chunk of `tier` at `cstart` and rewrite it
/// atomically. Existing series keep their file order and scale (copied as
/// they are when nothing is added to them); new ones are appended in `src`
/// order. Nothing to add: nothing is written.
pub(super) fn merge_rollup<S: RollupSource>(scratch: &mut Scratch, root: &Path, tier: &Tier, cstart: i64, src: &[S]) -> io::Result<()> {
    let dir = tier_dir(root, tier.name);
    sys::mkdirp(&dir)?;
    if !src.iter().any(S::has_data) {
        return Ok(());
    }
    let slots = tier.slots() as usize;
    let tier_iv = tier.interval as i64;
    let old_data = old_rollup(&dir, tier, cstart)?;
    let mut w = ChunkWriter::new(Kind::Rollup, cstart, tier.interval, slots as u32);
    let mut cols = Cols::new(slots);
    let mut u = Vec::new();
    let mut index = NameIndex::new(src.iter().map(S::name), src.len());
    if let Some(d) = &old_data {
        let mut o = entries_of(d);
        while let Ok(Some(e)) = o.next_entry() {
            match index.peek(&e.name) {
                Some(i) if src[i].has_data() => {
                    cols.buf.fill(MISSING);
                    if decode_entry(&e, &mut cols.buf, slots, &mut u).is_err() {
                        continue;
                    }
                    index.consume(&e.name);
                    if e.ncols == 4 {
                        let inferred = SampleSecs::of(&cols.buf[..slots], tier_iv);
                        for slot in 0..slots {
                            let n = cols.buf[slot];
                            if n != MISSING && n > 0 {
                                cols.col(COL_SECS)[slot] = inferred.covered(slot, n, tier_iv);
                            }
                        }
                    }
                    src[i].fill(&mut cols, e.scale.max(1), tier_iv);
                    w.add_series(scratch, &e.name, e.scale.max(1), &cols.refs())?;
                }
                Some(_) => {
                    index.consume(&e.name);
                    w.add_encoded(&e.name, e.scale, e.ncols, e.body);
                }
                None => w.add_encoded(&e.name, e.scale, e.ncols, e.body),
            }
        }
    }
    for (i, s) in src.iter().enumerate() {
        if index.is_used(i) || !s.has_data() {
            continue;
        }
        cols.buf.fill(MISSING);
        let scale = s.scale().max(1);
        s.fill(&mut cols, scale, tier_iv);
        w.add_series(scratch, s.name(), scale, &cols.refs())?;
    }
    sys::write_atomic(&dir, &chunk_name(cstart), &w.finish())
}

/// A raw window on its way into the rollup chunk at `cstart`.
pub(super) struct RawWindow<'a> {
    pub(super) s: &'a RawSeries<'a>,
    pub(super) cstart: i64,
    /// the tier's interval
    pub(super) interval: u32,
    pub(super) raw_start: i64,
    pub(super) raw_interval: u32,
}

impl RollupSource for RawWindow<'_> {
    fn name(&self) -> &str {
        self.s.name
    }
    fn scale(&self) -> u32 {
        self.s.scale
    }
    fn has_data(&self) -> bool {
        self.s.vals.iter().any(|&v| v != MISSING)
    }
    fn fill(&self, cols: &mut Cols, to: u32, _tier_iv: i64) {
        bucketize(cols, self.cstart, self.interval, self.s.vals, self.raw_start, self.raw_interval, to, self.s.scale.max(1));
    }
}

/// Merge buckets computed from a raw window into the rollup chunk of `tier`
/// that holds it ([`merge_rollup`]).
pub fn rollup_into(scratch: &mut Scratch, root: &Path, tier: &Tier, raw_start: i64, raw_interval: u32, raw: &[RawSeries]) -> io::Result<()> {
    let cstart = tier.chunk_start(raw_start);
    let src: Vec<RawWindow> = raw.iter().map(|s| RawWindow { s, cstart, interval: tier.interval, raw_start, raw_interval }).collect();
    merge_rollup(scratch, root, tier, cstart, &src)
}

/// One series of buckets pulled from another host's daemon (the
/// collector, src/collector) at a rollup tier's interval: bucket `i` is
/// slot `first + i` of the chunk.
pub struct Pulled<'a> {
    pub name: &'a str,
    pub scale: u32,
    pub first: usize,
    pub b: &'a [bedside_proto::Bucket],
    /// covered seconds per bucket (empty when the peer did not say)
    pub secs: &'a [u32],
}

impl RollupSource for Pulled<'_> {
    fn name(&self) -> &str {
        self.name
    }
    fn scale(&self) -> u32 {
        self.scale
    }
    fn has_data(&self) -> bool {
        self.b.iter().any(|b| b.n > 0)
    }
    fn fill(&self, cols: &mut Cols, to: u32, tier_iv: i64) {
        let from = self.scale.max(1);
        let mut inferred = None;
        for (i, b) in self.b.iter().enumerate() {
            let slot = self.first + i;
            if b.n <= 0 || slot >= cols.slots {
                continue;
            }
            let cov = self.secs.get(i).copied().filter(|&s| s > 0).map(i64::from).unwrap_or_else(|| {
                let ss = inferred.get_or_insert_with(|| {
                    let ns: Vec<i32> = self.b.iter().map(|x| if x.n > 0 { x.n } else { NONE32 }).collect();
                    SampleSecs::of(&ns, tier_iv)
                });
                ss.covered(i, b.n as i64, tier_iv)
            });
            cols.col(COL_N)[slot] = b.n as i64;
            cols.col(COL_MIN)[slot] = rescale(b.min as i64, from, to);
            cols.col(COL_AVG)[slot] = rescale(b.avg as i64, from, to);
            cols.col(COL_MAX)[slot] = rescale(b.max as i64, from, to);
            cols.col(COL_SECS)[slot] = cov;
        }
    }
}

/// Merge pulled buckets into the rollup chunk of `tier` at `cstart` under
/// `root`, as `rollup_into` does for a raw window: a bucket the pull has no
/// data for keeps the chunk's (a host that lost its history does not erase
/// the copy).
pub fn merge_pulled(scratch: &mut Scratch, root: &Path, tier: &Tier, cstart: i64, pulled: &[Pulled]) -> io::Result<()> {
    merge_rollup(scratch, root, tier, cstart, pulled)
}

/// Overwrite the buckets covered by the raw window with n/min/avg/max of the
/// raw values (avg rounded half up: floor((2*sum + n) / 2n)).
#[allow(clippy::too_many_arguments)]
pub(super) fn bucketize(cols: &mut Cols, cstart: i64, interval: u32, vals: &[i64], raw_start: i64, raw_interval: u32, to_scale: u32, from_scale: u32) {
    let slots = cols.slots as i64;
    let iv = interval as i64;
    let riv = raw_interval as i64;
    let mut i = 0usize;
    while i < vals.len() {
        let t = raw_start + i as i64 * riv;
        let b = (t - cstart).div_euclid(iv);
        let b_end_t = cstart + (b + 1) * iv;
        let (mut n, mut lo, mut hi, mut sum) = (0i64, i64::MAX, i64::MIN, 0i128);
        while i < vals.len() && raw_start + i as i64 * riv < b_end_t {
            let v = vals[i];
            i += 1;
            if v == MISSING {
                continue;
            }
            n += 1;
            lo = lo.min(v);
            hi = hi.max(v);
            sum += v as i128;
        }
        if b < 0 || b >= slots || n == 0 {
            // n == 0: keep whatever an earlier merge stored for this bucket
            continue;
        }
        let b = b as usize;
        let avg = (sum * 2 + n as i128).div_euclid(2 * n as i128) as i64;
        cols.col(COL_N)[b] = n;
        cols.col(COL_MIN)[b] = rescale(lo, from_scale, to_scale);
        cols.col(COL_AVG)[b] = rescale(avg, from_scale, to_scale);
        cols.col(COL_MAX)[b] = rescale(hi, from_scale, to_scale);
        cols.col(COL_SECS)[b] = n.saturating_mul(riv).min(iv.max(riv));
    }
}

// ---------------------------------------------------------------- retention

/// Delete what is past the retention of `tier`: chunks, and chunks moved
/// aside (`.vch.bad`), whose whole span is older than now - retention; also
/// the unfinished writes a crash left (`.tmp-*`), after a day. Returns the
/// count of chunks removed.
pub fn apply_retention(root: &Path, tier: &Tier, now: i64) -> usize {
    let dir = tier_dir(root, tier.name);
    let mut removed = 0;
    for name in sys::list_dir(&dir) {
        let path = dir.join(&name);
        if name.starts_with(".tmp-") {
            let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if age.is_some_and(|a| a.as_secs() > 86400) {
                let _ = std::fs::remove_file(path);
            }
            continue;
        }
        let Some(s) = parse_chunk_name(name.strip_suffix(".bad").unwrap_or(&name)) else { continue };
        if s.saturating_add(tier.chunk_secs as i64) <= now.saturating_sub(tier.retention) && std::fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// A gap in the stored hours this long may be a clock that jumped ahead.
pub(super) const JUMP_SECS: i64 = 7 * 86400;
/// This many hours stored after such a gap: the new time is the real one.
pub const JUMP_HOLDS: usize = 24;

/// The time to count retention from. A clock that jumps ahead makes all
/// history look expired, and a machine that was off for long looks the same:
/// so after a gap of a week or more in the stored hours `starts`
/// (ascending), the end of what was stored before it stands for `now` until
/// a day's worth of hours is stored after it.
pub fn trusted_now(starts: &[i64], now: i64) -> i64 {
    let (mut t, mut next, mut after) = (now, now, 0);
    for &s in starts.iter().rev().filter(|&&s| s <= now) {
        if after >= JUMP_HOLDS {
            break;
        }
        let end = s.saturating_add(HOUR as i64);
        if next.saturating_sub(end) >= JUMP_SECS {
            t = end;
        }
        next = s;
        after += 1;
    }
    t
}

/// Maximum span (seconds) a single chunk can cover in [`hours_with_data`].
/// Real chunks are at most 30 days (15m tier); cap at 366 days so a CRC-valid
/// chunk with a huge `interval` cannot OOM.
const MAX_HOURS_SPAN: i64 = 366 * 86400;

/// The hours the chunk file `data` has a value for, of any of its series,
/// ascending (none when it does not read).
pub fn hours_with_data(data: &[u8]) -> Vec<i64> {
    let Ok(mut cr) = ChunkReader::open(data) else { return Vec::new() };
    let start = cr.start;
    let secs = (cr.slots as i64).saturating_mul(cr.interval as i64);
    if !sys::sane_time(start) || secs <= 0 || secs > MAX_HOURS_SPAN || start.checked_add(secs).is_none() {
        return Vec::new();
    }
    let nb = (secs.saturating_add(HOUR as i64 - 1) / HOUR as i64) as usize;
    let mut has = vec![false; nb];
    let slots = cr.slots as usize;
    let iv = cr.interval as i64;
    let mut cols = Vec::new();
    let mut u = Vec::new();
    while let Ok(Some(e)) = cr.next_entry() {
        cols.resize(slots * e.ncols, 0);
        if decode_entry(&e, &mut cols, slots, &mut u).is_err() {
            continue;
        }
        let first = &cols[..slots];
        for (k, &v) in first.iter().enumerate() {
            let present = match cr.kind {
                Kind::Raw => v != MISSING,
                Kind::Rollup => v != MISSING && v > 0,
            };
            if present {
                let b = ((k as i64 * iv) / HOUR as i64) as usize;
                if b < nb {
                    has[b] = true;
                }
            }
        }
    }
    has.into_iter().enumerate().filter_map(|(i, ok)| ok.then_some(start + i as i64 * HOUR as i64)).collect()
}

/// Rebuild the rollup chunk of `tier` at `cstart` from the finer tiers'
/// files (1m, then raw, whose data wins), merging into the chunk there, if
/// any. False when they hold nothing of its span.
pub fn rebuild_rollup(scratch: &mut Scratch, root: &Path, tiers: &Tiers, tier: &Tier, cstart: i64) -> io::Result<bool> {
    let end = cstart.saturating_add(tier.chunk_secs as i64);
    let mut found = false;
    for from in [tiers.m1, tiers.raw].into_iter().filter(|t| t.name != tier.name) {
        let mut names = Names::default();
        names.add_tier(root, &from, cstart, end);
        let names: Vec<&str> = names.list.iter().map(String::as_str).collect();
        let mut res = QueryResult::new(&names, cstart, end, tier.interval, from.name);
        query_files(root, &from, &mut res);
        let buckets: Vec<Vec<bedside_proto::Bucket>> = res.series.iter().map(|s| s.aggs.iter().map(bedside_proto::Bucket::of).collect()).collect();
        let secs: Vec<Vec<u32>> = res.series.iter().map(|s| s.aggs.iter().map(|a| a.secs.clamp(0, u32::MAX as i64) as u32).collect()).collect();
        let src: Vec<Pulled> =
            res.series.iter().zip(&buckets).zip(&secs).map(|((s, b), sc)| Pulled { name: &s.name, scale: s.scale, first: 0, b, secs: sc }).collect();
        found |= src.iter().any(RollupSource::has_data);
        merge_pulled(scratch, root, tier, cstart, &src)?;
    }
    Ok(found)
}

// ---------------------------------------------------------------- deferred 15m rollups

/// One 15m rollup bucket computed directly from a raw hour (`n == 0` = empty).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bucket15m {
    pub n: i64,
    pub min: i64,
    pub avg: i64,
    pub max: i64,
    pub secs: i64,
}

/// One series's 15m buckets for a single sealed hour.
pub struct Hour15mSeries {
    pub name: std::sync::Arc<str>,
    pub scale: u32,
    pub buckets: Box<[Bucket15m]>,
}

/// Exact 15m rollup buckets of one sealed raw hour, buffered in memory until
/// the UTC day boundary or clean shutdown so the weekly 15m chunk is rewritten
/// once per day instead of 24 times per day.
pub struct Hour15m {
    pub start: i64,
    pub interval: u32,
    pub series: Vec<Hour15mSeries>,
    index: std::collections::HashMap<std::sync::Arc<str>, usize, sys::FastBuildHasher>,
}

impl Hour15m {
    /// Compute the exact 15m buckets for `hour` using the same rounding and
    /// covered-seconds math as [`bucketize`].
    pub fn from_hour(hour: &Hour, m15: &Tier) -> Self {
        let iv = m15.interval.max(1) as i64;
        let per_hour = (HOUR / m15.interval.max(1)).max(1) as usize;
        let riv = hour.interval.max(1) as i64;
        let mut series = Vec::with_capacity(hour.series.len());
        let mut index = std::collections::HashMap::with_capacity_and_hasher(hour.series.len(), sys::FastBuildHasher::default());
        for s in &hour.series {
            let mut buckets = vec![Bucket15m::default(); per_hour].into_boxed_slice();
            let mut any = false;
            let mut i = 0usize;
            while i < s.vals.len() {
                let off = i as i64 * riv;
                let b = off.div_euclid(iv);
                let b_end = (b + 1) * iv;
                let (mut n, mut lo, mut hi, mut sum) = (0i64, i64::MAX, i64::MIN, 0i128);
                while i < s.vals.len() && (i as i64) * riv < b_end {
                    let v = s.vals[i];
                    i += 1;
                    if v == MISSING {
                        continue;
                    }
                    n += 1;
                    lo = lo.min(v);
                    hi = hi.max(v);
                    sum += v as i128;
                }
                if b < 0 || b as usize >= per_hour || n == 0 {
                    continue;
                }
                let avg = (sum * 2 + n as i128).div_euclid(2 * n as i128) as i64;
                let secs = n.saturating_mul(riv).min(iv.max(riv));
                buckets[b as usize] = Bucket15m { n, min: lo, avg, max: hi, secs };
                any = true;
            }
            if any {
                let name: std::sync::Arc<str> = std::sync::Arc::from(s.name.as_str());
                let pos = series.len();
                index.entry(std::sync::Arc::clone(&name)).or_insert(pos);
                series.push(Hour15mSeries { name, scale: s.scale.max(1), buckets });
            }
        }
        Hour15m { start: hour.start, interval: m15.interval, series, index }
    }

    pub fn is_empty(&self) -> bool {
        self.series.is_empty()
    }

    /// Fold this hour's buffered 15m buckets into `res`, unless `self.start`
    /// is in `skip_hours` (sorted; hours currently served directly from open,
    /// in-flight sealing, or pending raw data).
    pub fn fold_into(&self, res: &mut QueryResult, skip_hours: &[i64]) {
        if self.series.is_empty() || skip_hours.binary_search(&self.start).is_ok() {
            return;
        }
        let per_hour = (HOUR / self.interval.max(1)).max(1) as usize;
        let Some(w) = slot_window(self.start, self.interval, per_hour, res, res.start, res.end()) else {
            return;
        };
        for sr in &mut res.series {
            let Some(&idx) = self.index.get(sr.name.as_str()) else { continue };
            let hs = &self.series[idx];
            if sr.scale == 0 {
                sr.scale = hs.scale;
            }
            let to_scale = sr.scale;
            let same_scale = hs.scale == to_scale;
            let mut b = w.b0;
            let mut rem = w.rem0;
            for i in w.i_start..w.i_end {
                if b >= w.nb {
                    break;
                }
                let bk = hs.buckets[i];
                if bk.n > 0 {
                    sr.aggs[b].add_secs(bk.secs);
                    if same_scale {
                        sr.aggs[b].add_rollup(bk.n, bk.min, bk.avg, bk.max);
                    } else {
                        sr.aggs[b].add_rollup(
                            bk.n,
                            rescale(bk.min, hs.scale, to_scale),
                            rescale(bk.avg, hs.scale, to_scale),
                            rescale(bk.max, hs.scale, to_scale),
                        );
                    }
                }
                w.advance(&mut b, &mut rem);
            }
        }
    }
}

struct Buffered15mSeries<'a> {
    name: &'a str,
    scale: u32,
    /// `(week_slot, bucket)` pairs in chronological order (later overwrites earlier)
    buckets: Vec<(usize, Bucket15m)>,
}

impl RollupSource for Buffered15mSeries<'_> {
    fn name(&self) -> &str {
        self.name
    }
    fn scale(&self) -> u32 {
        self.scale
    }
    fn has_data(&self) -> bool {
        !self.buckets.is_empty()
    }
    fn fill(&self, cols: &mut Cols, to: u32, _tier_iv: i64) {
        let from = self.scale.max(1);
        for &(slot, bk) in &self.buckets {
            if slot >= cols.slots || bk.n <= 0 {
                continue;
            }
            cols.col(COL_N)[slot] = bk.n;
            cols.col(COL_MIN)[slot] = rescale(bk.min, from, to);
            cols.col(COL_AVG)[slot] = rescale(bk.avg, from, to);
            cols.col(COL_MAX)[slot] = rescale(bk.max, from, to);
            cols.col(COL_SECS)[slot] = bk.secs;
        }
    }
}

/// Merge a batch of buffered `Hour15m`s belonging to `week_start` into the
/// weekly 15m rollup chunk in a single atomic rewrite, preserving exact series
/// order and scale as if each hour had been rolled up individually.
pub fn flush_15m_hours(scratch: &mut Scratch, root: &Path, m15: &Tier, week_start: i64, hours: &[std::sync::Arc<Hour15m>]) -> io::Result<()> {
    if hours.is_empty() {
        return Ok(());
    }
    let iv = m15.interval.max(1) as i64;
    let week_slots = m15.slots() as usize;
    let mut batch: Vec<Buffered15mSeries<'_>> = Vec::new();
    let mut idx: std::collections::HashMap<&str, usize, sys::FastBuildHasher> = std::collections::HashMap::with_hasher(sys::FastBuildHasher::default());
    for h in hours {
        let base_slot = (h.start - week_start).div_euclid(iv);
        for s in &h.series {
            let entry = match idx.get(s.name.as_ref()).copied() {
                Some(i) => &mut batch[i],
                None => {
                    let i = batch.len();
                    idx.insert(s.name.as_ref(), i);
                    batch.push(Buffered15mSeries { name: s.name.as_ref(), scale: s.scale.max(1), buckets: Vec::with_capacity(s.buckets.len()) });
                    &mut batch[i]
                }
            };
            let to = entry.scale;
            let from = s.scale.max(1);
            for (k, &bk) in s.buckets.iter().enumerate() {
                if bk.n <= 0 {
                    continue;
                }
                let slot = base_slot + k as i64;
                if slot < 0 || slot as usize >= week_slots {
                    continue;
                }
                let bk = if from == to {
                    bk
                } else {
                    Bucket15m { n: bk.n, min: rescale(bk.min, from, to), avg: rescale(bk.avg, from, to), max: rescale(bk.max, from, to), secs: bk.secs }
                };
                entry.buckets.push((slot as usize, bk));
            }
        }
    }
    merge_rollup(scratch, root, m15, week_start, &batch)
}

/// Crash-recovery helper for deferred 15m rollups: rebuild the 15m buckets for
/// `[day_start, day_start + m1.chunk_secs)` from `1m/<day_start>.vch` (only for
/// hours missing from `raw/`) and `raw/<h>.vch` (exact, wins), merging into the
/// weekly `15m` chunk.
pub fn rebuild_15m_day(scratch: &mut Scratch, root: &Path, tiers: &Tiers, day_start: i64) -> io::Result<bool> {
    let day_end = day_start.saturating_add(tiers.m1.chunk_secs as i64);
    let week_start = tiers.m15.chunk_start(day_start);
    let raw_dir = tier_dir(root, tiers.raw.name);
    let raw_hours: Vec<i64> = list_chunks(&raw_dir).into_iter().filter(|&h| h >= day_start && h < day_end).collect();
    let mut found = false;

    // Fallback to 1m/<day_start>.vch only for hours no longer present in raw/.
    let hours_per_day = (tiers.m1.chunk_secs / HOUR) as usize;
    if raw_hours.len() < hours_per_day
        && let Ok(m1_data) = read_chunk(&tier_dir(root, tiers.m1.name), day_start)
    {
        let mut names = Names::default();
        names.add_chunk(&m1_data);
        if !names.list.is_empty() {
            let name_refs: Vec<&str> = names.list.iter().map(String::as_str).collect();
            let mut res = QueryResult::new(&name_refs, day_start, day_end, tiers.m15.interval, tiers.m1.name);
            let mut sess = FileQuerySession::new(root, tiers.m1, &name_refs).without_hours(raw_hours.clone());
            sess.fold_chunk(&m1_data, &mut res);
            let first = ((day_start - week_start).div_euclid(tiers.m15.interval as i64)) as usize;
            let buckets: Vec<Vec<bedside_proto::Bucket>> = res.series.iter().map(|s| s.aggs.iter().map(bedside_proto::Bucket::of).collect()).collect();
            let secs: Vec<Vec<u32>> = res.series.iter().map(|s| s.aggs.iter().map(|a| a.secs.clamp(0, u32::MAX as i64) as u32).collect()).collect();
            let src: Vec<Pulled> =
                res.series.iter().zip(&buckets).zip(&secs).map(|((s, b), sc)| Pulled { name: &s.name, scale: s.scale, first, b, secs: sc }).collect();
            if src.iter().any(RollupSource::has_data) {
                found = true;
                merge_pulled(scratch, root, &tiers.m15, week_start, &src)?;
            }
        }
    }

    // Exact 15m buckets from every raw hour of the day, merged in one write.
    let mut hour15ms = Vec::with_capacity(raw_hours.len());
    for h in raw_hours {
        if let Ok(data) = read_chunk(&raw_dir, h)
            && let Ok(hour) = Hour::decode(&data, h)
        {
            let h15 = Hour15m::from_hour(&hour, &tiers.m15);
            if !h15.is_empty() {
                hour15ms.push(std::sync::Arc::new(h15));
            }
        }
    }
    if !hour15ms.is_empty() {
        found = true;
        flush_15m_hours(scratch, root, &tiers.m15, week_start, &hour15ms)?;
    }
    Ok(found)
}
