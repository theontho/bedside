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
        if old.series.is_empty() {
            return;
        }
        let orig_len = self.series.len();
        let mut next = orig_len;
        let targets: Vec<usize> = {
            let mut idx = std::collections::HashMap::with_capacity_and_hasher(orig_len + old.series.len(), sys::FastBuildHasher::default());
            for (i, s) in self.series.iter().enumerate() {
                idx.entry(s.name.as_str()).or_insert(i);
            }
            old.series
                .iter()
                .map(|o| {
                    *idx.entry(o.name.as_str()).or_insert_with(|| {
                        let i = next;
                        next += 1;
                        i
                    })
                })
                .collect()
        };
        self.series.reserve(next - orig_len);
        for (o, target) in old.series.into_iter().zip(targets) {
            if target == self.series.len() {
                self.series.push(o);
            } else {
                let s = &mut self.series[target];
                for (v, &ov) in s.vals.iter_mut().zip(&o.vals) {
                    if *v == MISSING && ov != MISSING {
                        *v = rescale(ov, o.scale, s.scale);
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hour_merge_matches_overlap_disjoint_rescale_regrid_and_duplicates() {
        let mut newer = Hour {
            start: 3600,
            interval: 2,
            series: vec![
                OwnedSeries { name: "cpu".into(), scale: 10, vals: vec![MISSING, 200, MISSING] },
                OwnedSeries { name: "only_new".into(), scale: 1, vals: vec![7, 8, 9] },
            ],
        };
        let older = Hour {
            start: 3600,
            interval: 2,
            series: vec![
                // Overlapping with different scale (1 -> 10): fills MISSING slots only.
                OwnedSeries { name: "cpu".into(), scale: 1, vals: vec![10, 99, 30] },
                // Disjoint series appended in order.
                OwnedSeries { name: "only_old".into(), scale: 10, vals: vec![MISSING, 50, MISSING] },
                // Duplicate in `old` merges into the newly appended "only_old".
                OwnedSeries { name: "only_old".into(), scale: 1, vals: vec![4, 99, 6] },
            ],
        };
        newer.merge(older);
        assert_eq!(newer.series.len(), 3);
        assert_eq!(newer.series[0].name, "cpu");
        assert_eq!(newer.series[0].vals, vec![100, 200, 300]);
        assert_eq!(newer.series[1].name, "only_new");
        assert_eq!(newer.series[1].vals, vec![7, 8, 9]);
        assert_eq!(newer.series[2].name, "only_old");
        assert_eq!(newer.series[2].vals, vec![40, 50, 60]);

        // Also test scale-up with 3,000 overlapping + disjoint series (O(S) path).
        let n = 3_000usize;
        let mut a = Hour {
            start: 7200,
            interval: 1,
            series: (0..n).map(|i| OwnedSeries { name: format!("s.{i:04}"), scale: 10, vals: vec![if i % 2 == 0 { i as i64 } else { MISSING }; 4] }).collect(),
        };
        let b = Hour {
            start: 7200,
            interval: 1,
            series: (0..n)
                .map(|i| {
                    let name = if i < n / 2 { format!("s.{:04}", i * 2) } else { format!("old.{i:04}") };
                    OwnedSeries { name, scale: 10, vals: vec![(i + 1) as i64; 4] }
                })
                .collect(),
        };
        a.merge(b);
        assert_eq!(a.series.len(), n + n / 2);
        assert_eq!(a.series[0].vals, vec![0; 4]); // newer wins over older
        assert_eq!(a.series[1].vals, vec![MISSING; 4]); // untouched odd series
        assert_eq!(a.series[n].name, format!("old.{:04}", n / 2));
        assert_eq!(a.series[n].vals, vec![(n / 2 + 1) as i64; 4]);
    }
}
