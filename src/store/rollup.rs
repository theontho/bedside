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

/// Compact `i32` raw series as input to rollups and raw-chunk encoding
/// (`NONE32` = `MISSING`), letting `Db::seal_open` write sealed hours without
/// materializing `N` simultaneous `Vec<i64>` columns.
pub struct RawSeries32<'a> {
    pub name: &'a str,
    pub scale: u32,
    pub vals: &'a [i32],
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

/// A compact `i32` raw window on its way into the rollup chunk at `cstart`.
pub(super) struct RawWindow32<'a> {
    pub(super) s: &'a RawSeries32<'a>,
    pub(super) cstart: i64,
    pub(super) interval: u32,
    pub(super) raw_start: i64,
    pub(super) raw_interval: u32,
}

impl RollupSource for RawWindow32<'_> {
    fn name(&self) -> &str {
        self.s.name
    }
    fn scale(&self) -> u32 {
        self.s.scale
    }
    fn has_data(&self) -> bool {
        self.s.vals.iter().any(|&v| v != NONE32)
    }
    fn fill(&self, cols: &mut Cols, to: u32, _tier_iv: i64) {
        bucketize(cols, self.cstart, self.interval, self.s.vals, self.raw_start, self.raw_interval, to, self.s.scale.max(1));
    }
}

/// Like [`rollup_into`], reading compact `i32` open-hour columns directly
/// without allocating `Vec<i64>` copies for every series.
pub fn rollup_into_i32(scratch: &mut Scratch, root: &Path, tier: &Tier, raw_start: i64, raw_interval: u32, raw: &[RawSeries32]) -> io::Result<()> {
    let cstart = tier.chunk_start(raw_start);
    let src: Vec<RawWindow32> = raw.iter().map(|s| RawWindow32 { s, cstart, interval: tier.interval, raw_start, raw_interval }).collect();
    merge_rollup(scratch, root, tier, cstart, &src)
}

/// Encode compact `i32` raw series into a raw chunk file, reusing a single
/// `Vec<i64>` scratch column across all series.
pub fn encode_raw_i32(scratch: &mut Scratch, start: i64, interval: u32, raw: &[RawSeries32]) -> io::Result<Vec<u8>> {
    let slots = HOUR / interval;
    let mut w = ChunkWriter::new(Kind::Raw, start, interval, slots);
    let mut col = Vec::with_capacity(slots as usize);
    for s in raw {
        col.clear();
        col.extend(s.vals.iter().map(|&x| if x == NONE32 { MISSING } else { x as i64 }));
        w.add_series(scratch, s.name, s.scale, &[&col])?;
    }
    Ok(w.finish())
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
pub(super) fn bucketize<T: SlotVal>(
    cols: &mut Cols,
    cstart: i64,
    interval: u32,
    vals: &[T],
    raw_start: i64,
    raw_interval: u32,
    to_scale: u32,
    from_scale: u32,
) {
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
            let raw = vals[i];
            i += 1;
            let Some(v) = raw.decode() else {
                continue;
            };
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

/// Maximum span (seconds) a single chunk can cover in [`hours_with_data_into`].
/// Real chunks are at most 30 days (15m tier); cap at 366 days so a CRC-valid
/// chunk with a huge `interval` cannot OOM.
const MAX_HOURS_SPAN: i64 = 366 * 86400;

/// Scan a chunk file for hours `<= max_hour` that have a value in any series,
/// skipping hours for which `skip` returns `true`. Decodes only column 0
/// (`COL_N` for rollups, values for raw) and stops as soon as all candidate
/// hours are covered.
fn scan_hours(data: &[u8], max_hour: i64, mut skip: impl FnMut(i64) -> bool) -> Vec<i64> {
    let Ok(mut cr) = ChunkReader::open(data) else { return Vec::new() };
    let start = cr.start;
    let secs = (cr.slots as i64).saturating_mul(cr.interval as i64);
    if !sys::sane_time(start) || secs <= 0 || secs > MAX_HOURS_SPAN || start.checked_add(secs).is_none() || max_hour < start {
        return Vec::new();
    }
    let hour = HOUR as i64;
    let nb_all = (secs.saturating_add(hour - 1) / hour) as usize;
    let nb = (max_hour.saturating_sub(start) / hour).saturating_add(1).min(nb_all as i64) as usize;
    let slots = cr.slots as usize;
    let iv = cr.interval as i64;
    let mut has = vec![false; nb];
    let mut remaining = 0usize;
    for (b, slot_has) in has.iter_mut().enumerate() {
        let k_lo = ((b as i64 * hour + iv - 1) / iv) as usize;
        let k_hi = (((b as i64 + 1) * hour + iv - 1) / iv).min(slots as i64) as usize;
        if k_lo >= k_hi || skip(start + b as i64 * hour) {
            *slot_has = true;
        } else {
            remaining += 1;
        }
    }
    if remaining == 0 {
        return Vec::new();
    }
    let mut found = Vec::with_capacity(remaining);
    let mut col0 = vec![0i64; slots];
    let mut u = Vec::new();
    while remaining > 0 {
        let Ok(Some(e)) = cr.next_entry() else { break };
        if codec::decode_column(&mut Reader::new(e.body), &mut col0, &mut u).is_err() {
            continue;
        }
        for (b, slot_has) in has.iter_mut().enumerate() {
            if *slot_has {
                continue;
            }
            let k_lo = ((b as i64 * hour + iv - 1) / iv) as usize;
            let k_hi = (((b as i64 + 1) * hour + iv - 1) / iv).min(slots as i64) as usize;
            let present = match cr.kind {
                Kind::Raw => col0[k_lo..k_hi].iter().any(|&v| v != MISSING),
                Kind::Rollup => col0[k_lo..k_hi].iter().any(|&v| v != MISSING && v > 0),
            };
            if present {
                *slot_has = true;
                remaining -= 1;
                found.push(start + b as i64 * hour);
                if remaining == 0 {
                    break;
                }
            }
        }
    }
    found
}

/// The hours the chunk file `data` has a value for, of any of its series,
/// ascending (none when it does not read).
#[cfg(test)]
pub fn hours_with_data(data: &[u8]) -> Vec<i64> {
    let mut out = scan_hours(data, i64::MAX, |_| false);
    out.sort_unstable();
    out
}

/// Insert into `hours` every hour `<= max_hour` that the chunk file `data` has
/// a value for, stopping early once all hours not already in `hours` are found.
pub fn hours_with_data_into(data: &[u8], max_hour: i64, hours: &mut std::collections::BTreeSet<i64>) {
    let found = scan_hours(data, max_hour, |h| hours.contains(&h));
    hours.extend(found);
}

/// Target memory ceiling for the per-batch `Agg` grid during `rebuild_rollup`.
const REBUILD_AGG_BUDGET: usize = 4 << 20;
/// Maximum number of source chunk `File` handles kept open across batches.
const REBUILD_MAX_OPEN_FDS: usize = 32;
/// Coalesce adjacent batch entry reads separated by at most this many bytes.
const REBUILD_COALESCE_GAP: usize = 64 * 1024;

impl RollupSource for SeriesResult {
    fn name(&self) -> &str {
        &self.name
    }
    fn scale(&self) -> u32 {
        self.scale
    }
    fn has_data(&self) -> bool {
        self.aggs.iter().any(|a| a.n > 0)
    }
    fn fill(&self, cols: &mut Cols, to: u32, tier_iv: i64) {
        let from = self.scale.max(1);
        let mut inferred = None;
        for (i, a) in self.aggs.iter().enumerate() {
            if a.n <= 0 || i >= cols.slots {
                continue;
            }
            let b = bedside_proto::Bucket::of(a);
            let secs = a.secs.clamp(0, u32::MAX as i64) as u32;
            let cov = if secs > 0 {
                i64::from(secs)
            } else {
                let ss = inferred.get_or_insert_with(|| {
                    let ns: Vec<i32> = self.aggs.iter().map(|x| if x.n > 0 { x.n.min(i32::MAX as i64) as i32 } else { NONE32 }).collect();
                    SampleSecs::of(&ns, tier_iv)
                });
                ss.covered(i, b.n as i64, tier_iv)
            };
            cols.col(COL_N)[i] = b.n as i64;
            cols.col(COL_MIN)[i] = rescale(b.min as i64, from, to);
            cols.col(COL_AVG)[i] = rescale(b.avg as i64, from, to);
            cols.col(COL_MAX)[i] = rescale(b.max as i64, from, to);
            cols.col(COL_SECS)[i] = cov;
        }
    }
}

/// Rebuild the rollup chunk of `tier` at `cstart` from the finer tiers'
/// files (1m, then raw, whose data wins), merging into the chunk there, if
/// any. False when they hold nothing of its span.
pub fn rebuild_rollup(scratch: &mut Scratch, root: &Path, tiers: &Tiers, tier: &Tier, cstart: i64) -> io::Result<bool> {
    rebuild_rollup_with_budget(scratch, root, tiers, tier, cstart, REBUILD_AGG_BUDGET)
}

pub(super) fn rebuild_rollup_with_budget(scratch: &mut Scratch, root: &Path, tiers: &Tiers, tier: &Tier, cstart: i64, agg_budget: usize) -> io::Result<bool> {
    let end = cstart.saturating_add(tier.chunk_secs as i64);
    let mut found = false;
    for from in [tiers.m1, tiers.raw].into_iter().filter(|t| t.name != tier.name) {
        found |= rebuild_from_tier(scratch, root, &from, tier, cstart, end, agg_budget)?;
    }
    Ok(found)
}

fn rebuild_from_tier(scratch: &mut Scratch, root: &Path, from: &Tier, tier: &Tier, cstart: i64, end: i64, agg_budget: usize) -> io::Result<bool> {
    let from_dir = tier_dir(root, from.name);
    let chunk_secs = from.chunk_secs as i64;
    let starts: Vec<i64> = list_chunks(&from_dir).into_iter().filter(|&s| s < end && s.saturating_add(chunk_secs) > cstart).collect();
    if starts.is_empty() {
        return Ok(false);
    }
    let slots = tier.slots() as usize;
    let per_series = slots.saturating_mul(std::mem::size_of::<Agg>()).max(1);
    let batch_cap = (agg_budget / per_series).max(1);

    // Fast single-pass path when all discovered series fit within `agg_budget`.
    match try_rebuild_direct(scratch, root, &from_dir, from, tier, cstart, end, &starts, batch_cap)? {
        DirectOutcome::Done(found) => Ok(found),
        DirectOutcome::Overflow(first_buf) => rebuild_batched(scratch, root, &from_dir, tier, cstart, end, &starts, batch_cap, first_buf),
    }
}

enum DirectOutcome {
    Done(bool),
    /// Series count exceeded `batch_cap`; carries chunk 0's already-read buffer
    /// when overflow was detected on chunk 0 so it is not read or CRC'd twice.
    Overflow(Option<Vec<u8>>),
}

#[allow(clippy::too_many_arguments)]
fn try_rebuild_direct(
    scratch: &mut Scratch,
    root: &Path,
    from_dir: &Path,
    from: &Tier,
    tier: &Tier,
    cstart: i64,
    end: i64,
    starts: &[i64],
    batch_cap: usize,
) -> io::Result<DirectOutcome> {
    let mut res = QueryResult::new(&[], cstart, end, tier.interval, from.name);
    let mut name_idx: std::collections::HashMap<String, usize, sys::FastBuildHasher> = Default::default();
    let mut file_buf = Vec::new();
    let mut path = PathBuf::with_capacity(from_dir.as_os_str().len() + 32);
    let mut cols = Vec::new();
    let mut u = Vec::new();

    for (ci, &s) in starts.iter().enumerate() {
        chunk_path_into(from_dir, s, &mut path);
        if read_chunk_path_into(&path, &mut file_buf).is_err() {
            continue;
        }
        let Ok(mut cr) = ChunkReader::open(&file_buf) else { continue };
        if !sys::sane_time(cr.start) {
            continue;
        }
        let cslots = cr.slots as usize;
        let Some(w) = slot_window(cr.start, cr.interval, cslots, &res, cstart, end) else { continue };
        if cr.nseries as usize > batch_cap {
            return Ok(DirectOutcome::Overflow((ci == 0).then_some(file_buf)));
        }
        let ws = [w];
        while let Ok(Some(e)) = cr.next_entry() {
            let si = match name_idx.get(e.name.as_ref()).copied() {
                Some(id) => id,
                None => {
                    if res.series.len() >= batch_cap {
                        return Ok(DirectOutcome::Overflow((ci == 0).then_some(file_buf)));
                    }
                    let id = res.series.len();
                    let owned = e.name.as_ref().to_owned();
                    name_idx.insert(owned.clone(), id);
                    res.series.push(SeriesResult { name: owned, scale: 0, aggs: vec![Agg::default(); res.nb] });
                    id
                }
            };
            cols.resize(cslots * e.ncols, 0);
            if decode_entry(&e, &mut cols, cslots, &mut u).is_err() {
                continue;
            }
            fold_entry(cr.kind, &ws, &cols, cslots, &mut res.series[si], e.scale);
        }
    }
    drop((file_buf, cols, u, name_idx));
    let found = res.series.iter().any(RollupSource::has_data);
    if found {
        merge_rollup(scratch, root, tier, cstart, &res.series)?;
    }
    Ok(DirectOutcome::Done(found))
}

struct IndexedEntry {
    series_id: u32,
    scale: u32,
    off: u32,
    len: u32,
    ncols: u8,
}

struct IndexedChunk {
    path: PathBuf,
    kind: Kind,
    slots: usize,
    w: SlotWindow,
    entries: Vec<IndexedEntry>,
}

/// Inspect existing rollup chunk without moving a corrupt file aside yet
/// (preserving `merge_rollup`'s rule that nothing on disk changes when the
/// source tier contributes no data).
fn inspect_old_rollup(dir: &Path, tier: &Tier, cstart: i64) -> io::Result<(Option<Vec<u8>>, bool)> {
    let data = match read_chunk(dir, cstart) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((None, false)),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", dir.join(chunk_name(cstart)).display()))),
    };
    let sound = |mut o: ChunkReader| {
        while let Some(_e) = o.next_entry()? {}
        Ok::<bool, Corrupt>(o.slots == tier.slots() && o.interval == tier.interval && o.start == cstart && o.kind == Kind::Rollup)
    };
    if ChunkReader::open(&data).and_then(sound) == Ok(true) { Ok((Some(data), false)) } else { Ok((None, true)) }
}

/// Bounded-memory streaming rebuild for wide stores: indexes each overlapping
/// source chunk in one CRC-verified pass, then decodes and encodes series in
/// batches of `batch_cap` so peak `Agg` memory stays within `agg_budget`.
#[allow(clippy::too_many_arguments)]
fn rebuild_batched(
    scratch: &mut Scratch,
    root: &Path,
    from_dir: &Path,
    tier: &Tier,
    cstart: i64,
    end: i64,
    starts: &[i64],
    batch_cap: usize,
    mut first_buf: Option<Vec<u8>>,
) -> io::Result<bool> {
    let template = QueryResult::new(&[], cstart, end, tier.interval, "");
    let mut series_names: Vec<String> = Vec::new();
    let mut name_to_id: std::collections::HashMap<String, usize, sys::FastBuildHasher> = Default::default();
    let mut indexed: Vec<IndexedChunk> = Vec::with_capacity(starts.len());
    let mut file_buf = Vec::new();

    for (ci, &s) in starts.iter().enumerate() {
        let path = from_dir.join(chunk_name(s));
        let preverified = if ci == 0
            && let Some(b) = first_buf.take()
        {
            file_buf = b;
            true
        } else {
            if read_chunk_path_into(&path, &mut file_buf).is_err() {
                continue;
            }
            false
        };
        let cr = if preverified { ChunkReader::open_header(&file_buf[..file_buf.len() - 4]) } else { ChunkReader::open(&file_buf) };
        let Ok(mut cr) = cr else { continue };
        if !sys::sane_time(cr.start) {
            continue;
        }
        let cslots = cr.slots as usize;
        let Some(w) = slot_window(cr.start, cr.interval, cslots, &template, cstart, end) else { continue };
        let base = file_buf.as_ptr() as usize;
        let mut entries = Vec::with_capacity(cr.nseries.min(4096) as usize);
        while let Ok(Some(e)) = cr.next_entry() {
            let sid = match name_to_id.get(e.name.as_ref()).copied() {
                Some(id) => id,
                None => {
                    let id = series_names.len();
                    let owned = e.name.into_owned();
                    name_to_id.insert(owned.clone(), id);
                    series_names.push(owned);
                    id
                }
            };
            let off = e.body.as_ptr() as usize - base;
            let (Ok(off), Ok(len)) = (u32::try_from(off), u32::try_from(e.body.len())) else { continue };
            entries.push(IndexedEntry { series_id: sid as u32, scale: e.scale, off, len, ncols: e.ncols as u8 });
        }
        if !entries.is_empty() {
            indexed.push(IndexedChunk { path, kind: cr.kind, slots: cslots, w, entries });
        }
    }
    // Release the full-chunk read buffer before allocating batch grids.
    drop(file_buf);
    if series_names.is_empty() || indexed.is_empty() {
        return Ok(false);
    }

    let dir = tier_dir(root, tier.name);
    sys::mkdirp(&dir)?;
    let (old_data, old_corrupt) = inspect_old_rollup(&dir, tier, cstart)?;
    let slots = tier.slots() as usize;
    let tier_iv = tier.interval as i64;
    let mut w = ChunkWriter::new(Kind::Rollup, cstart, tier.interval, slots as u32);
    let mut merge_cols = Cols::new(slots);
    let mut merge_u = Vec::new();
    let mut used = vec![false; series_names.len()];
    let mut found_any = false;

    let keep_fds = indexed.len() <= REBUILD_MAX_OPEN_FDS;
    let mut open_files: Vec<Option<std::fs::File>> = if keep_fds { (0..indexed.len()).map(|_| None).collect() } else { Vec::new() };
    let mut id_to_local = vec![u32::MAX; series_names.len()];
    let mut batch_res: Vec<SeriesResult> = Vec::new();
    let mut matched: Vec<usize> = Vec::new();
    let mut span_buf: Vec<u8> = Vec::new();
    let mut dec_cols: Vec<i64> = Vec::new();
    let mut dec_u: Vec<u64> = Vec::new();

    let mut fold_batch = |batch_ids: &[usize], batch_res: &mut Vec<SeriesResult>| {
        use std::io::{Read, Seek, SeekFrom};
        batch_res.truncate(batch_ids.len());
        for sr in batch_res.iter_mut() {
            sr.scale = 0;
            sr.aggs.fill(Agg::default());
        }
        while batch_res.len() < batch_ids.len() {
            batch_res.push(SeriesResult { name: String::new(), scale: 0, aggs: vec![Agg::default(); template.nb] });
        }
        for (local, &sid) in batch_ids.iter().enumerate() {
            id_to_local[sid] = local as u32;
        }
        for (ci, chunk) in indexed.iter().enumerate() {
            matched.clear();
            for (ei, e) in chunk.entries.iter().enumerate() {
                if id_to_local[e.series_id as usize] != u32::MAX {
                    matched.push(ei);
                }
            }
            if matched.is_empty() {
                continue;
            }
            let mut tmp_file = None;
            let file = if keep_fds {
                if open_files[ci].is_none() {
                    let Ok(f) = std::fs::File::open(&chunk.path) else { continue };
                    open_files[ci] = Some(f);
                }
                open_files[ci].as_mut().expect("opened above")
            } else {
                let Ok(f) = std::fs::File::open(&chunk.path) else { continue };
                tmp_file.insert(f)
            };
            let ws = [SlotWindow {
                i_start: chunk.w.i_start,
                i_end: chunk.w.i_end,
                b0: chunk.w.b0,
                rem0: chunk.w.rem0,
                iv: chunk.w.iv,
                step: chunk.w.step,
                nb: chunk.w.nb,
            }];
            let mut mi = 0;
            while mi < matched.len() {
                let first = &chunk.entries[matched[mi]];
                let span_start = first.off as usize;
                let mut span_end = span_start + first.len as usize;
                let mut mj = mi + 1;
                while mj < matched.len() {
                    let next = &chunk.entries[matched[mj]];
                    let ns = next.off as usize;
                    if ns.saturating_sub(span_end) > REBUILD_COALESCE_GAP {
                        break;
                    }
                    span_end = span_end.max(ns + next.len as usize);
                    mj += 1;
                }
                let span_len = span_end - span_start;
                span_buf.resize(span_len, 0);
                if file.seek(SeekFrom::Start(span_start as u64)).is_ok() && file.read_exact(&mut span_buf[..span_len]).is_ok() {
                    for &ei in &matched[mi..mj] {
                        let e = &chunk.entries[ei];
                        let rel = e.off as usize - span_start;
                        let entry =
                            Entry { name: std::borrow::Cow::Borrowed(""), scale: e.scale, ncols: e.ncols as usize, body: &span_buf[rel..rel + e.len as usize] };
                        dec_cols.resize(chunk.slots * entry.ncols, 0);
                        if decode_entry(&entry, &mut dec_cols, chunk.slots, &mut dec_u).is_err() {
                            continue;
                        }
                        let local = id_to_local[e.series_id as usize] as usize;
                        fold_entry(chunk.kind, &ws, &dec_cols, chunk.slots, &mut batch_res[local], e.scale);
                    }
                }
                mi = mj;
            }
        }
        for &sid in batch_ids {
            id_to_local[sid] = u32::MAX;
        }
    };

    // Phase 1: existing entries from `old_data`, preserving exact file order.
    if let Some(d) = &old_data {
        let mut old_entries = Vec::new();
        let mut o = entries_of(d);
        while let Ok(Some(e)) = o.next_entry() {
            old_entries.push(e);
        }
        let mut pos = 0;
        let mut batch_ids: Vec<usize> = Vec::with_capacity(batch_cap);
        let mut old_local: Vec<Option<(usize, usize)>> = Vec::new();
        while pos < old_entries.len() {
            batch_ids.clear();
            old_local.clear();
            let start_pos = pos;
            while pos < old_entries.len() && batch_ids.len() < batch_cap {
                let matched_sid = name_to_id.get(old_entries[pos].name.as_ref()).copied().filter(|&sid| !used[sid]);
                if let Some(sid) = matched_sid {
                    let local = batch_ids.len();
                    used[sid] = true;
                    batch_ids.push(sid);
                    old_local.push(Some((sid, local)));
                } else {
                    old_local.push(None);
                }
                pos += 1;
            }
            if !batch_ids.is_empty() {
                fold_batch(&batch_ids, &mut batch_res);
            }
            for (e, slot) in old_entries[start_pos..pos].iter().zip(&old_local) {
                match *slot {
                    Some((sid, local)) if batch_res[local].has_data() => {
                        merge_cols.buf.fill(MISSING);
                        if decode_entry(e, &mut merge_cols.buf, slots, &mut merge_u).is_err() {
                            // Match `merge_rollup`: corrupt old entry is dropped without consuming `src`.
                            used[sid] = false;
                            continue;
                        }
                        if e.ncols == 4 {
                            let inferred = SampleSecs::of(&merge_cols.buf[..slots], tier_iv);
                            for s in 0..slots {
                                let n = merge_cols.buf[s];
                                if n != MISSING && n > 0 {
                                    merge_cols.col(COL_SECS)[s] = inferred.covered(s, n, tier_iv);
                                }
                            }
                        }
                        batch_res[local].fill(&mut merge_cols, e.scale.max(1), tier_iv);
                        w.add_series(scratch, &e.name, e.scale.max(1), &merge_cols.refs())?;
                        found_any = true;
                    }
                    _ => w.add_encoded(&e.name, e.scale, e.ncols, e.body),
                }
            }
        }
    }

    // Phase 2: new series in first-seen discovery order, streamed in batches.
    let remaining: Vec<usize> = (0..series_names.len()).filter(|&sid| !used[sid]).collect();
    for chunk_ids in remaining.chunks(batch_cap) {
        fold_batch(chunk_ids, &mut batch_res);
        for (&sid, sr) in chunk_ids.iter().zip(&batch_res) {
            if !sr.has_data() {
                continue;
            }
            found_any = true;
            merge_cols.buf.fill(MISSING);
            let scale = sr.scale.max(1);
            sr.fill(&mut merge_cols, scale, tier_iv);
            w.add_series(scratch, &series_names[sid], scale, &merge_cols.refs())?;
        }
    }

    if !found_any {
        return Ok(false);
    }
    if old_corrupt {
        preserve_corrupt(&dir, cstart);
    }
    sys::write_atomic(&dir, &chunk_name(cstart), &w.finish())?;
    Ok(true)
}
