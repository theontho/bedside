//! Chunk files, rollup tiers, retention and range queries. See docs/FORMAT.md.
use crate::codec::{self, Corrupt, MISSING, Put, Reader, Scratch};
use crate::{elog, sys};
pub use bedside_proto::query::{Agg, QueryResult, SeriesResult, rescale};
use std::io;
use std::path::{Path, PathBuf};

pub const MAGIC: &[u8; 4] = b"VTLC";
pub const VERSION: u16 = 1;
pub const HEADER_LEN: usize = 28;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Raw = 0,
    Rollup = 1,
}

/// Rollup columns per series.
pub const COL_N: usize = 0;
pub const COL_MIN: usize = 1;
pub const COL_AVG: usize = 2;
pub const COL_MAX: usize = 3;
pub const COL_SECS: usize = 4;
const ROLLUP_COLS: usize = 5;

#[derive(Clone, Copy, Debug)]
pub struct Tier {
    pub name: &'static str,
    /// seconds per slot (raw tier: sampling interval)
    pub interval: u32,
    pub chunk_secs: u32,
    /// seconds
    pub retention: i64,
}

impl Tier {
    pub fn slots(&self) -> u32 {
        self.chunk_secs / self.interval
    }
    pub fn chunk_start(&self, ts: i64) -> i64 {
        ts - ts.rem_euclid(self.chunk_secs as i64)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Tiers {
    pub raw: Tier,
    pub m1: Tier,
    pub m15: Tier,
}

impl Default for Tiers {
    fn default() -> Self {
        Tiers {
            raw: Tier { name: "raw", interval: 1, chunk_secs: 3600, retention: 30 * 86400 },
            m1: Tier { name: "1m", interval: 60, chunk_secs: 86400, retention: 2 * 365 * 86400 },
            m15: Tier { name: "15m", interval: 900, chunk_secs: 7 * 86400, retention: 10 * 365 * 86400 },
        }
    }
}

impl Tiers {
    pub fn rollups(&self) -> [Tier; 2] {
        [self.m1, self.m15]
    }
    pub fn all(&self) -> [Tier; 3] {
        [self.raw, self.m1, self.m15]
    }
}

// ---------------------------------------------------------------- writer

pub struct ChunkWriter {
    out: Vec<u8>,
    body: Vec<u8>,
    nseries: u32,
    ncols: usize,
}

impl ChunkWriter {
    pub fn new(kind: Kind, start: i64, interval: u32, slots: u32) -> Self {
        let mut out = Vec::with_capacity(64 * 1024);
        out.extend_from_slice(MAGIC);
        out.u16le(VERSION);
        out.push(kind as u8);
        out.push(0);
        out.i64le(start);
        out.u32le(interval);
        out.u32le(slots);
        out.u32le(0); // nseries, patched in finish
        ChunkWriter { out, body: Vec::new(), nseries: 0, ncols: if kind == Kind::Raw { 1 } else { ROLLUP_COLS } }
    }

    pub fn add_series(&mut self, scratch: &mut Scratch, name: &str, scale: u32, cols: &[&[i64]]) -> io::Result<()> {
        assert_eq!(cols.len(), self.ncols);
        self.body.clear();
        for col in cols {
            codec::encode_column(scratch, &mut self.body, col).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Overflow"))?;
        }
        self.out.vstr(name.as_bytes());
        self.out.varint(scale as u64);
        self.out.push(self.ncols as u8);
        self.out.varint(self.body.len() as u64);
        self.out.extend_from_slice(&self.body);
        self.nseries += 1;
        Ok(())
    }

    /// Add a series whose columns are already encoded (an entry of another
    /// chunk of the same kind and slot count), copying them as they are.
    pub fn add_encoded(&mut self, name: &str, scale: u32, ncols: usize, body: &[u8]) {
        self.out.vstr(name.as_bytes());
        self.out.varint(scale as u64);
        self.out.push(ncols as u8);
        self.out.varint(body.len() as u64);
        self.out.extend_from_slice(body);
        self.nseries += 1;
    }

    /// Patch the series count, append the CRC; returns the encoded file.
    pub fn finish(mut self) -> Vec<u8> {
        self.out[24..28].copy_from_slice(&self.nseries.to_le_bytes());
        let crc = codec::crc32(&self.out);
        self.out.u32le(crc);
        self.out
    }
}

// ---------------------------------------------------------------- reader

pub struct Entry<'a> {
    /// UTF-8 per FORMAT.md; invalid bytes are replaced
    pub name: std::borrow::Cow<'a, str>,
    pub scale: u32,
    pub ncols: usize,
    pub body: &'a [u8],
}

pub struct ChunkReader<'a> {
    pub kind: Kind,
    pub start: i64,
    pub interval: u32,
    pub slots: u32,
    pub nseries: u32,
    pub seen: u32,
    r: Reader<'a>,
}

impl<'a> ChunkReader<'a> {
    pub fn open(data: &'a [u8]) -> Result<Self, Corrupt> {
        if data.len() < HEADER_LEN + 4 || &data[0..4] != MAGIC {
            return Err(Corrupt);
        }
        let (body, crc) = data.split_at(data.len() - 4);
        if codec::crc32(body) != u32::from_le_bytes(crc.try_into().unwrap()) {
            return Err(Corrupt);
        }
        Self::open_header(body)
    }

    /// Open a chunk whose length and CRC32 were already verified.
    fn open_header(body: &'a [u8]) -> Result<Self, Corrupt> {
        let mut r = Reader::new(body);
        r.take(4)?;
        if r.u16le()? != VERSION {
            return Err(Corrupt);
        }
        let kind = match r.byte()? {
            0 => Kind::Raw,
            1 => Kind::Rollup,
            _ => return Err(Corrupt),
        };
        r.byte()?;
        let start = r.i64le()?;
        let interval = r.u32le()?;
        let slots = r.u32le()?;
        let nseries = r.u32le()?;
        if interval == 0 || slots == 0 || slots > 1 << 20 {
            return Err(Corrupt);
        }
        Ok(ChunkReader { kind, start, interval, slots, nseries, seen: 0, r })
    }

    pub fn next_entry(&mut self) -> Result<Option<Entry<'a>>, Corrupt> {
        if self.seen >= self.nseries {
            return Ok(None);
        }
        let name = String::from_utf8_lossy(self.r.vstr()?);
        let scale = self.r.varint()?;
        let ncols = self.r.byte()? as usize;
        let blen = self.r.varint()?;
        if blen > self.r.rest() as u64 {
            return Err(Corrupt);
        }
        let body = self.r.take(blen as usize)?;
        self.seen += 1;
        let valid = match self.kind {
            Kind::Raw => ncols == 1,
            Kind::Rollup => ncols == 4 || ncols == ROLLUP_COLS,
        };
        if !valid {
            return Err(Corrupt);
        }
        Ok(Some(Entry { name, scale: scale.min(u32::MAX as u64) as u32, ncols, body }))
    }
}

/// Decode all columns of an entry into `cols` (ncols * slots values, column-major).
pub fn decode_entry(e: &Entry, cols: &mut [i64], slots: usize, u: &mut Vec<u64>) -> Result<(), Corrupt> {
    let mut r = Reader::new(e.body);
    for col in cols[..e.ncols * slots].chunks_mut(slots) {
        codec::decode_column(&mut r, col, u)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- paths

pub fn tier_dir(root: &Path, tier: &str) -> PathBuf {
    root.join(tier)
}

pub fn chunk_name(start: i64) -> String {
    format!("{start}.vch")
}

/// Parse "<start>.vch".
pub fn parse_chunk_name(name: &str) -> Option<i64> {
    name.strip_suffix(".vch")?.parse().ok()
}

/// Sorted chunk start times in a tier directory.
pub fn list_chunks(dir: &Path) -> Vec<i64> {
    let mut v: Vec<i64> = sys::list_dir(dir).iter().filter_map(|n| parse_chunk_name(n)).collect();
    v.sort_unstable();
    v
}

/// Fallible chunk listing: returns `Ok(Vec::new())` when `dir` does not exist
/// yet, and `Err` if opening or reading `dir` fails so callers avoid caching an
/// incomplete listing.
fn try_list_chunks(dir: &Path) -> io::Result<Vec<i64>> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut v = Vec::new();
    for entry in rd {
        let entry = entry?;
        if let Some(s) = entry.file_name().to_str().and_then(parse_chunk_name) {
            v.push(s);
        }
    }
    v.sort_unstable();
    Ok(v)
}

pub fn read_chunk(dir: &Path, start: i64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    read_chunk_into(dir, start, &mut buf)?;
    Ok(buf)
}

/// Read a chunk into a reusable buffer (failing if > 256 MiB).
fn read_chunk_into(dir: &Path, start: i64, buf: &mut Vec<u8>) -> io::Result<()> {
    use std::io::Read;
    const MAX: usize = 256 << 20;
    let mut f = std::fs::File::open(dir.join(chunk_name(start)))?;
    buf.clear();
    let n = (&mut f).take(MAX as u64 + 1).read_to_end(buf)?;
    if n > MAX {
        return Err(io::Error::other("file too large"));
    }
    Ok(())
}

/// Move an unreadable chunk aside (name.bad) instead of overwriting it.
pub fn preserve_corrupt(dir: &Path, start: i64) {
    let _ = std::fs::rename(dir.join(chunk_name(start)), dir.join(format!("{start}.vch.bad")));
}

// ---------------------------------------------------------------- rollups

/// The entries of a chunk that `old_rollup` validated.
fn entries_of(data: &[u8]) -> ChunkReader<'_> {
    ChunkReader::open_header(&data[..data.len() - 4]).expect("validated by old_rollup")
}

/// O(1) first-unused index lookup by series name, preserving duplicate-name order.
struct NameIndex<'a> {
    head: std::collections::HashMap<&'a str, usize, sys::FastBuildHasher>,
    next: Vec<usize>,
    used: Vec<bool>,
}

impl<'a> NameIndex<'a> {
    fn new<I>(names: I, len: usize) -> Self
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

    fn peek(&self, name: &str) -> Option<usize> {
        self.head.get(name).copied()
    }

    fn consume(&mut self, name: &str) -> Option<usize> {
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

    fn is_used(&self, i: usize) -> bool {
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

fn gcd(a: u32, b: u32) -> u32 {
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
    fn regrid(&mut self, to: u32) {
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
struct Cols {
    buf: Vec<i64>,
    slots: usize,
}

impl Cols {
    fn new(slots: usize) -> Self {
        Cols { buf: vec![MISSING; ROLLUP_COLS * slots], slots }
    }
    fn col(&mut self, c: usize) -> &mut [i64] {
        &mut self.buf[c * self.slots..(c + 1) * self.slots]
    }
    fn refs(&self) -> [&[i64]; ROLLUP_COLS] {
        let s = self.slots;
        [&self.buf[..s], &self.buf[s..2 * s], &self.buf[2 * s..3 * s], &self.buf[3 * s..4 * s], &self.buf[4 * s..]]
    }
}

/// Read the existing rollup chunk at `cstart`: None when there is none, or
/// when it is corrupt or mismatched (it is moved aside). One that cannot be
/// read is an error: taking it for absent would overwrite it. Its entries
/// are read with `entries_of`.
fn old_rollup(dir: &Path, tier: &Tier, cstart: i64) -> io::Result<Option<Vec<u8>>> {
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
trait RollupSource {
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
fn merge_rollup<S: RollupSource>(scratch: &mut Scratch, root: &Path, tier: &Tier, cstart: i64, src: &[S]) -> io::Result<()> {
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
struct RawWindow<'a> {
    s: &'a RawSeries<'a>,
    cstart: i64,
    /// the tier's interval
    interval: u32,
    raw_start: i64,
    raw_interval: u32,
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
fn bucketize(cols: &mut Cols, cstart: i64, interval: u32, vals: &[i64], raw_start: i64, raw_interval: u32, to_scale: u32, from_scale: u32) {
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
        if s.saturating_add(tier.chunk_secs as i64) <= now.saturating_sub(tier.retention) {
            let _ = std::fs::remove_file(path);
            removed += 1;
        }
    }
    removed
}

/// A gap in the stored hours this long may be a clock that jumped ahead.
const JUMP_SECS: i64 = 7 * 86400;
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

/// The hours the chunk file `data` has a value for, of any of its series,
/// ascending (none when it does not read).
pub fn hours_with_data(data: &[u8]) -> Vec<i64> {
    let Ok(mut cr) = ChunkReader::open(data) else { return Vec::new() };
    let (start, secs) = (cr.start, cr.slots as i64 * cr.interval as i64);
    if !sys::sane_time(start) || secs <= 0 {
        return Vec::new();
    }
    let mut names = Vec::new();
    while let Ok(Some(e)) = cr.next_entry() {
        names.push(e.name.into_owned());
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut res = QueryResult::new(&names, start, start + secs, HOUR, "");
    FileQuerySession::new(Path::new(""), Tiers::default().m15, &names).fold_chunk(data, &mut res);
    (0..res.nb).filter(|&i| res.series.iter().any(|s| s.aggs[i].n > 0)).map(|i| start + i as i64 * HOUR as i64).collect()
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

// ---------------------------------------------------------------- series names

/// Series names in the order found, each once.
#[derive(Default)]
struct Names {
    list: Vec<String>,
    seen: std::collections::HashSet<String, sys::FastBuildHasher>,
}

impl Names {
    fn add(&mut self, name: &str) {
        if !self.seen.contains(name) {
            self.seen.insert(name.to_string());
            self.list.push(name.to_string());
        }
    }

    /// The names in a chunk file (its entries are not decoded).
    fn add_chunk(&mut self, data: &[u8]) {
        let Ok(mut cr) = ChunkReader::open(data) else { return };
        while let Ok(Some(e)) = cr.next_entry() {
            self.add(&e.name);
        }
    }

    /// The names in the chunks of `tier` that overlap [start, end).
    fn add_tier(&mut self, root: &Path, tier: &Tier, start: i64, end: i64) {
        let dir = tier_dir(root, tier.name);
        let mut buf = Vec::new();
        for s in list_chunks(&dir) {
            if s < end && s.saturating_add(tier.chunk_secs as i64) > start && read_chunk_into(&dir, s, &mut buf).is_ok() {
                self.add_chunk(&buf);
            }
        }
    }
}

/// The series that have data in the files around [start, end), also those
/// recorded no longer (a disk or GPU since removed), without the ones of
/// removed features. Whole chunks are looked at, of the finest tier that
/// has files for the range and holds it in at most 64 of them, so a name may
/// come from a little outside the range. `tiers` are as [`held_tiers`] gives them; `more` are
/// encoded chunks that are not in the files.
pub fn names_in<'a>(root: &Path, tiers: &Tiers, start: i64, end: i64, now: i64, more: impl Iterator<Item = &'a [u8]>) -> Vec<String> {
    let span = end.saturating_sub(start);
    let fits = |t: &Tier| span <= 64 * t.chunk_secs as i64 && start >= now.saturating_sub(t.retention);
    let mut names = Names::default();
    for tier in [tiers.raw, tiers.m1].into_iter().filter(fits).chain([tiers.m15]) {
        names.add_tier(root, &tier, start, end);
        if !names.list.is_empty() {
            break;
        }
    }
    more.for_each(|d| names.add_chunk(d));
    names.list.retain(|n| !crate::series::removed(n));
    names.list
}

// ---------------------------------------------------------------- queries

/// `tiers` for picking the one a query reads ([`pick_tier`]): each with its
/// retention at most what it holds, given the start of its oldest chunk
/// (raw, 1m, 15m). A tier a disk limit keeps shorter than its retention, or
/// whose retention was just extended, so sends a query to the coarser tier
/// that has the data. While no coarser tier holds anything older (a new
/// install), the finest one keeps its default retention.
pub fn bound_tiers(tiers: &Tiers, oldest: [Option<i64>; 3], now: i64) -> Tiers {
    let def = Tiers::default().all();
    let all = tiers.all();
    let mut t = *tiers;
    for (i, tier) in [&mut t.raw, &mut t.m1, &mut t.m15].into_iter().enumerate() {
        let held = oldest[i].map_or(0, |o| now.saturating_sub(o).max(0));
        // a coarser chunk before the one that this tier's oldest is in
        let older = |o: i64| (i + 1..3).any(|c| oldest[c].is_some_and(|x| x < all[c].chunk_start(o)));
        let least = if oldest[i].is_some_and(older) { 0 } else { def[i].retention };
        tier.retention = tier.retention.min(held.max(least));
    }
    t
}

/// The start of the oldest chunk of each tier.
pub fn oldest_chunks(root: &Path, tiers: &Tiers) -> [Option<i64>; 3] {
    tiers.all().map(|t| list_chunks(&tier_dir(root, t.name)).first().copied())
}

/// [`bound_tiers`] by the files under `root`.
pub fn held_tiers(root: &Path, tiers: &Tiers, now: i64) -> Tiers {
    bound_tiers(tiers, oldest_chunks(root, tiers), now)
}

/// The coarsest tier with slot interval <= step that still retains `start`;
/// else the finest tier that does.
pub fn pick_tier(tiers: &Tiers, start: i64, step: u32, now: i64) -> Tier {
    let all = tiers.all();
    if let Some(t) = all.iter().rev().find(|t| t.interval <= step && start >= now - t.retention) {
        return *t;
    }
    all.iter().find(|t| start >= now - t.retention).copied().unwrap_or(tiers.m15)
}

/// Reusable session for ascending time-sliced local file queries: lists the tier's
/// chunks once, reuses decode/file buffers across slices, and advances a cursor
/// monotonically so each chunk file is opened and CRC-verified once.
pub struct FileQuerySession {
    dir: PathBuf,
    tier: Tier,
    chunks: Option<std::sync::Arc<[i64]>>,
    cursor: usize,
    name_idx: Option<std::collections::HashMap<String, usize, sys::FastBuildHasher>>,
    cols: Vec<i64>,
    u: Vec<u64>,
    file_buf: Vec<u8>,
    /// (entry index, series index) of the entries a cached chunk adds
    matches: Vec<(usize, usize)>,
    /// starts of the hours not read from the files, ascending
    without: Vec<i64>,
}

impl FileQuerySession {
    pub fn new(root: &Path, tier: Tier, names: &[&str]) -> Self {
        let dir = tier_dir(root, tier.name);
        let name_idx = if names.len() > 8 {
            let mut m = std::collections::HashMap::with_capacity_and_hasher(names.len(), sys::FastBuildHasher::default());
            for (i, &n) in names.iter().enumerate() {
                m.entry(n.to_string()).or_insert(i);
            }
            Some(m)
        } else {
            None
        };
        FileQuerySession {
            dir,
            tier,
            chunks: None,
            cursor: 0,
            name_idx,
            cols: Vec::new(),
            u: Vec::new(),
            file_buf: Vec::new(),
            matches: Vec::new(),
            without: Vec::new(),
        }
    }

    /// Leave out what the files hold of the hours that start at `hours`
    /// (the caller has them whole elsewhere).
    pub fn without_hours(mut self, mut hours: Vec<i64>) -> Self {
        hours.sort_unstable();
        self.without = hours;
        self
    }

    /// Where the slots of a chunk land in `res`, the hours of
    /// `without_hours` left out.
    fn windows(&self, cstart: i64, interval: u32, slots: usize, res: &QueryResult) -> Vec<SlotWindow> {
        let (mut from, end) = (res.start, res.end());
        let mut out = Vec::new();
        for &h in &self.without {
            let h_end = h.saturating_add(HOUR as i64);
            if h_end <= from || h >= end {
                continue;
            }
            out.extend(slot_window(cstart, interval, slots, res, from, h));
            from = h_end;
        }
        out.extend(slot_window(cstart, interval, slots, res, from, end));
        out
    }

    /// Fill `res` from the chunk files, reading and decoding each one.
    pub fn fill(&mut self, res: &mut QueryResult) {
        self.fill_with(res, None);
    }

    /// Fill `res` as `fill` does, taking the chunks (and the series decoded
    /// from them) from `cache` where it holds them, and adding what it reads
    /// to the cache. The answer is the same as `fill`'s. The caller checks
    /// the generation first (`ChunkCache::begin`).
    pub fn fill_cached(&mut self, res: &mut QueryResult, cache: &mut ChunkCache) {
        self.fill_with(res, Some(cache));
    }

    fn fill_with(&mut self, res: &mut QueryResult, mut cache: Option<&mut ChunkCache>) {
        if res.nb == 0 || res.series.is_empty() {
            return;
        }
        let chunks = match &self.chunks {
            Some(c) => std::sync::Arc::clone(c),
            None => {
                let c: std::sync::Arc<[i64]> = match cache.as_deref_mut() {
                    Some(c) => c.tier_chunks(&self.dir),
                    None => list_chunks(&self.dir).into(),
                };
                self.chunks = Some(std::sync::Arc::clone(&c));
                c
            }
        };
        let end = res.end();
        let chunk_secs = self.tier.chunk_secs as i64;
        // Advance cursor past chunks that end at or before res.start (ascending queries).
        while self.cursor < chunks.len() && chunks[self.cursor].saturating_add(chunk_secs) <= res.start {
            self.cursor += 1;
        }
        for &s in &chunks[self.cursor..] {
            if s >= end {
                break;
            }
            if s.saturating_add(chunk_secs) <= res.start {
                continue;
            }
            match cache.as_deref_mut() {
                Some(c) => self.fill_chunk_cached(s, res, c),
                None => self.fill_chunk(s, res),
            }
        }
    }

    /// The series of `res` an entry named `name` adds to.
    fn series_index(&self, res: &QueryResult, name: &str) -> Option<usize> {
        match &self.name_idx {
            Some(m) => m.get(name).copied(),
            None => res.series.iter().position(|r| r.name == name),
        }
    }

    fn fill_chunk(&mut self, s: i64, res: &mut QueryResult) {
        let mut buf = std::mem::take(&mut self.file_buf);
        if read_chunk_into(&self.dir, s, &mut buf).is_ok() {
            self.fold_chunk(&buf, res);
        }
        self.file_buf = buf;
    }

    /// Add the chunk file `data` to `res` (nothing when it does not read).
    pub fn fold_chunk(&mut self, data: &[u8], res: &mut QueryResult) {
        let Ok(mut cr) = ChunkReader::open(data) else { return };
        // A CRC-valid header with an absurd start (far from the file name)
        // would overflow the slot times below; it cannot hold real data.
        if !sys::sane_time(cr.start) {
            return;
        }
        let slots = cr.slots as usize;
        let ws = self.windows(cr.start, cr.interval, slots, res);
        if ws.is_empty() {
            return;
        }
        while let Ok(Some(e)) = cr.next_entry() {
            let Some(si) = self.series_index(res, &e.name) else { continue };
            self.cols.resize(slots * e.ncols, 0);
            if decode_entry(&e, &mut self.cols, slots, &mut self.u).is_err() {
                continue;
            }
            fold_entry(cr.kind, &ws, &self.cols, slots, &mut res.series[si], e.scale);
        }
    }

    fn fill_chunk_cached(&mut self, s: i64, res: &mut QueryResult, cache: &mut ChunkCache) {
        let path = self.dir.join(chunk_name(s));
        // a chunk that does not fit (the chunks this query read already
        // fill the cache) is read for this query alone
        let mut alone = None;
        if !cache.lookup(&path) {
            let Some(c) = CachedChunk::load(&path) else { return };
            if cache.make_room(c.bytes) {
                cache.insert(path.clone(), c);
            } else {
                alone = Some(c);
            }
        }
        let keep = alone.is_none();
        let c = alone.as_ref().unwrap_or_else(|| cache.map.get(&path).expect("looked up or inserted above"));
        if !sys::sane_time(c.start) {
            return;
        }
        let (kind, slots) = (c.kind, c.slots as usize);
        let ws = self.windows(c.start, c.interval, slots, res);
        if ws.is_empty() {
            return;
        }
        // the entries this query reads, in file order
        self.matches.clear();
        for (ei, e) in c.entries.iter().enumerate() {
            let Some(si) = self.series_index(res, &e.name) else { continue };
            self.matches.push((ei, si));
        }
        // Fold them in file order, decoding those no query read before. Of a
        // cached chunk the decoded values are kept, as compact i32 (or i64)
        // columns, whenever their exact size fits in the cache cap.
        let mut at = 0;
        while at < self.matches.len() {
            let c = alone.as_mut().unwrap_or_else(|| cache.map.get_mut(&path).expect("make_room keeps the chunks of this query"));
            let mut decoded = None;
            while decoded.is_none() && at < self.matches.len() {
                let (ei, si) = self.matches[at];
                at += 1;
                let e = &mut c.entries[ei];
                let sr = &mut res.series[si];
                match &e.vals {
                    Decoded::I32(v) => fold_entry(kind, &ws, v, slots, sr, e.scale),
                    Decoded::I64(v) => fold_entry(kind, &ws, v, slots, sr, e.scale),
                    Decoded::Bad => {}
                    Decoded::Not => {
                        let entry = Entry { name: std::borrow::Cow::Borrowed(""), scale: e.scale, ncols: e.ncols, body: &c.data[e.body.0..e.body.1] };
                        let n = slots * e.ncols;
                        self.cols.resize(n, 0);
                        if decode_entry(&entry, &mut self.cols, slots, &mut self.u).is_err() {
                            e.vals = Decoded::Bad;
                            continue;
                        }
                        fold_entry(kind, &ws, &self.cols[..n], slots, sr, e.scale);
                        if keep {
                            decoded = Some((ei, n));
                        }
                    }
                }
            }
            let Some((ei, n)) = decoded else { continue };
            let compact = fits_i32(&self.cols[..n]);
            let added = n * if compact { std::mem::size_of::<i32>() } else { std::mem::size_of::<i64>() };
            if cache.make_room(added) {
                let vals = if compact {
                    Decoded::I32(self.cols[..n].iter().map(|&v| if v == MISSING { NONE32 } else { v as i32 }).collect())
                } else {
                    Decoded::I64(self.cols[..n].to_vec().into_boxed_slice())
                };
                debug_assert_eq!(vals.bytes(), added);
                let c = cache.map.get_mut(&path).expect("make_room keeps the chunks of this query");
                c.entries[ei].vals = vals;
                c.bytes += added;
                cache.bytes += added;
            }
        }
    }
}

/// Sentinel for `MISSING` inside `Decoded::I32`.
const NONE32: i32 = i32::MIN;

trait SlotVal: Copy {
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

/// Fold one decoded entry (at `scale`) into its series' buckets.
fn fold_entry<T: SlotVal>(kind: Kind, ws: &[SlotWindow], cols: &[T], slots: usize, sr: &mut SeriesResult, scale: u32) {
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
struct SampleSecs {
    stretch: usize,
    secs: Vec<i64>,
}

impl SampleSecs {
    fn of<T: SlotVal>(ns: &[T], iv: i64) -> Self {
        let stretch = (3600 / iv.max(1)).max(8) as usize;
        let whole = Self::measure(ns, iv, 1).unwrap_or(1);
        SampleSecs { stretch, secs: ns.chunks(stretch).map(|c| Self::measure(c, iv, 4).unwrap_or(whole)).collect() }
    }

    /// The seconds a sample from the fullest buckets, when at least `least`
    /// are that full.
    fn measure<T: SlotVal>(ns: &[T], iv: i64, least: usize) -> Option<i64> {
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
    fn covered(&self, i: usize, n: i64, iv: i64) -> i64 {
        let each = self.secs[i / self.stretch];
        n.saturating_mul(each).min(iv.max(each))
    }
}

/// Where a chunk's slots land in a query's buckets: the slots
/// [i_start, i_end) fall in the part of the query asked for, the first of
/// them in bucket `b0` at `rem0` seconds into it.
struct SlotWindow {
    i_start: usize,
    i_end: usize,
    b0: usize,
    rem0: i64,
    /// slot interval and bucket step (s)
    iv: i64,
    step: i64,
    nb: usize,
}

impl SlotWindow {
    /// The next slot's bucket and offset in it, without a division per slot.
    fn advance(&self, b: &mut usize, rem: &mut i64) {
        *rem += self.iv;
        if *rem >= self.step {
            if self.iv <= self.step {
                *rem -= self.step;
                *b += 1;
            } else {
                *b += (*rem / self.step) as usize;
                *rem %= self.step;
            }
        }
    }
}

/// The slots of a chunk starting at `cstart` that fall in [from, end), a
/// part of `res`; None when none do.
fn slot_window(cstart: i64, interval: u32, slots: usize, res: &QueryResult, from: i64, end: i64) -> Option<SlotWindow> {
    let step = res.step as i64;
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
    let b0 = (off0 / step as i128) as usize;
    let rem0 = (off0 % step as i128) as i64;
    if b0 >= res.nb {
        return None;
    }
    Some(SlotWindow { i_start, i_end, b0, rem0, iv, step, nb: res.nb })
}

/// Add the raw values `vals` (one per slot, at `from_scale`) in the window
/// to `aggs` (at `to_scale`).
fn fold_raw<T: SlotVal>(w: &SlotWindow, vals: &[T], aggs: &mut [Agg], from_scale: u32, to_scale: u32) {
    let (i_start, i_end, b0, nb, iv, step) = (w.i_start, w.i_end, w.b0, w.nb, w.iv, w.step);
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
fn fold_rollup<T: SlotVal>(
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

// ---------------------------------------------------------------- query cache

/// `<data>/generation`: every writer that rewrites or deletes sealed chunk
/// files appends one byte to it afterwards, so its length counts the
/// changes (appends are atomic, so writers in several processes never lose
/// a count). See docs/FORMAT.md.
pub const GENERATION: &str = "generation";

/// The generation file's length and modification time; None while it does
/// not exist (no change counted yet).
pub type Generation = Option<(u64, Option<std::time::SystemTime>)>;

pub fn generation(root: &Path) -> Generation {
    let m = std::fs::metadata(root.join(GENERATION)).ok()?;
    Some((m.len(), m.modified().ok()))
}

/// Count a change to the chunk files under `root`: call it after the
/// change, never before. Returns the generation right after this append.
pub fn bump_generation(root: &Path) -> io::Result<Generation> {
    use std::io::Write;
    let mut f = sys::private(std::fs::OpenOptions::new().append(true).create(true)).open(root.join(GENERATION))?;
    f.write_all(b"+")?;
    let m = f.metadata()?;
    Ok(Some((m.len(), m.modified().ok())))
}

/// The default bound of a `ChunkCache` (16 MiB).
pub const CACHE_BYTES: usize = 16 << 20;

/// Default idle lifetime of a cached chunk before periodic eviction (5 min).
pub const CACHE_IDLE_TTL_NS: u64 = 5 * 60 * 1_000_000_000;

/// Chunk files read by earlier queries, with the series decoded from them,
/// keyed by path. Bounded by `cap` bytes (the files plus the decoded
/// values); the chunks least recently read are dropped first, but never one
/// the current query read, so a query that reads more than the cap holds
/// keeps the chunks it read first instead of cycling through all of them.
///
/// Valid while the generation stays what `begin` saw last (the daemon's own
/// writes go through `changed`); when `generation` is absent or unknown, each
/// chunk is also checked against its file's length and modification time.
pub struct ChunkCache {
    map: std::collections::HashMap<PathBuf, CachedChunk>,
    /// Sorted chunk start times per tier directory, valid while `seen` holds a
    /// present generation (`Some(Some(_))`).
    tier_chunks: Vec<(PathBuf, std::sync::Arc<[i64]>)>,
    bytes: usize,
    cap: usize,
    /// queries begun; a chunk's `used` is the last one that read it
    tick: u64,
    /// the generation the contents are valid for; None: unknown (cleared
    /// at the next `begin`)
    seen: Option<Generation>,
    pub hits: u64,
    pub misses: u64,
    #[cfg(test)]
    tier_list_hits: u64,
    #[cfg(test)]
    tier_list_misses: u64,
    #[cfg(test)]
    chunk_stats: u64,
}

struct CachedChunk {
    /// length and modification time of the file read
    stamp: (u64, Option<std::time::SystemTime>),
    /// the whole file, CRC verified
    data: Box<[u8]>,
    kind: Kind,
    start: i64,
    interval: u32,
    slots: u32,
    /// in file order, up to the first that does not parse (as ChunkReader)
    entries: Vec<CachedEntry>,
    /// memory held: the file, the entries and the values decoded
    bytes: usize,
    used: u64,
    /// monotonic timestamp (`sys::mono_ns`) of the last insert or cache hit
    last_used_ns: u64,
}

struct CachedEntry {
    name: Box<str>,
    scale: u32,
    ncols: usize,
    /// the encoded columns: data[body.0..body.1]
    body: (usize, usize),
    vals: Decoded,
}

fn fits_i32(vals: &[i64]) -> bool {
    const LO: i64 = i32::MIN as i64 + 1;
    const HI: i64 = i32::MAX as i64;
    vals.iter().all(|&v| v == MISSING || (LO..=HI).contains(&v))
}

enum Decoded {
    /// not decoded yet (no query read it, or it did not fit)
    Not,
    /// does not decode: skipped, as an uncached read skips it
    Bad,
    /// compact columns (ncols * slots values, column-major; `NONE32` = `MISSING`)
    I32(Box<[i32]>),
    /// full-width columns when any non-missing value is outside `(i32::MIN + 1)..=i32::MAX`
    I64(Box<[i64]>),
}

impl Decoded {
    #[cfg(test)]
    fn from_i64(vals: &[i64]) -> Self {
        if fits_i32(vals) {
            Self::I32(vals.iter().map(|&v| if v == MISSING { NONE32 } else { v as i32 }).collect())
        } else {
            Self::I64(vals.to_vec().into_boxed_slice())
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Decoded::Not | Decoded::Bad => 0,
            Decoded::I32(v) => std::mem::size_of_val(&**v),
            Decoded::I64(v) => std::mem::size_of_val(&**v),
        }
    }
}

impl CachedChunk {
    /// Read and index the chunk at `path`; None when it cannot be read or
    /// fails its CRC (it is skipped then, as an uncached read skips it).
    fn load(path: &Path) -> Option<CachedChunk> {
        use std::io::Read;
        const MAX: usize = 256 << 20;
        let mut f = std::fs::File::open(path).ok()?;
        // the file read: chunk files are replaced by rename, never written
        // in place
        let m = f.metadata().ok()?;
        // sized up front, so that boxing it below does not reallocate
        let mut data = Vec::with_capacity((m.len() as usize).min(MAX));
        if (&mut f).take(MAX as u64 + 1).read_to_end(&mut data).ok()? > MAX {
            return None;
        }
        let data = data.into_boxed_slice();
        let mut cr = ChunkReader::open(&data).ok()?;
        let mut entries = Vec::with_capacity(cr.nseries.min(4096) as usize);
        let base = data.as_ptr() as usize;
        // the boxed file, this struct and its key (a copy of `path`)
        let mut bytes = data.len() + std::mem::size_of::<CachedChunk>() + path.as_os_str().len();
        while let Ok(Some(e)) = cr.next_entry() {
            let at = e.body.as_ptr() as usize - base;
            bytes += e.name.len();
            entries.push(CachedEntry { name: e.name.into(), scale: e.scale, ncols: e.ncols, body: (at, at + e.body.len()), vals: Decoded::Not });
        }
        // the header's series count only sized the vector: keep (and count)
        // room for the entries that parsed, not for the ones it claimed
        entries.shrink_to_fit();
        bytes += entries.capacity() * std::mem::size_of::<CachedEntry>();
        let (kind, start, interval, slots) = (cr.kind, cr.start, cr.interval, cr.slots);
        Some(CachedChunk { stamp: (m.len(), m.modified().ok()), data, kind, start, interval, slots, entries, bytes, used: 0, last_used_ns: 0 })
    }
}

impl ChunkCache {
    pub fn new(cap: usize) -> Self {
        ChunkCache {
            map: Default::default(),
            tier_chunks: Vec::new(),
            bytes: 0,
            cap,
            tick: 0,
            seen: None,
            hits: 0,
            misses: 0,
            #[cfg(test)]
            tier_list_hits: 0,
            #[cfg(test)]
            tier_list_misses: 0,
            #[cfg(test)]
            chunk_stats: 0,
        }
    }

    /// Memory held (bytes).
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.tier_chunks.clear();
        self.bytes = 0;
    }

    /// Drop chunks not read for at least `ttl_ns` as of `now_ns` (monotonic
    /// nanoseconds from `sys::mono_ns`), shrinking the map when empty.
    /// Returns the number of cached bytes freed.
    pub fn evict_idle(&mut self, now_ns: u64, ttl_ns: u64) -> usize {
        let before = self.bytes;
        self.map.retain(|_, c| {
            if now_ns.saturating_sub(c.last_used_ns) >= ttl_ns {
                self.bytes -= c.bytes;
                false
            } else {
                true
            }
        });
        if self.map.is_empty() {
            if self.map.capacity() > 0 {
                self.map.shrink_to_fit();
            }
            if before > 0 && !self.tier_chunks.is_empty() {
                self.tier_chunks.clear();
                self.tier_chunks.shrink_to_fit();
            }
        }
        before - self.bytes
    }

    /// Start a query on the data under `root`: drop everything when the
    /// generation changed since the last query (one stat).
    pub fn begin(&mut self, root: &Path) {
        self.tick += 1;
        let g = generation(root);
        if self.seen != Some(g) {
            self.clear();
            self.seen = Some(g);
        }
    }

    /// This process rewrote (or moved aside) the chunk files `paths`, or
    /// deleted chunk files: forget those, bump the generation, and keep the
    /// rest unless another writer bumped it too.
    pub fn changed(&mut self, root: &Path, paths: &[PathBuf]) {
        for p in paths {
            if let Some(c) = self.map.remove(p) {
                self.bytes -= c.bytes;
            }
        }
        self.tier_chunks.clear();
        let len = |g: Generation| g.map_or(0, |(n, _)| n);
        self.seen = match (self.seen, bump_generation(root)) {
            // nobody else appended since `begin` saw `before`
            (Some(before), Ok(after)) if len(after) == len(before) + 1 => Some(after),
            (_, Err(e)) => {
                elog!("{}: {e}", root.join(GENERATION).display());
                None
            }
            _ => None,
        };
    }

    /// Sorted chunk start times for tier directory `dir`. Cached across
    /// queries while `generation` is present and unchanged (only when directory
    /// enumeration succeeds); falls back to `list_chunks` when `generation` is
    /// absent or unknown.
    fn tier_chunks(&mut self, dir: &Path) -> std::sync::Arc<[i64]> {
        if !matches!(self.seen, Some(Some(_))) {
            #[cfg(test)]
            {
                self.tier_list_misses += 1;
            }
            return list_chunks(dir).into();
        }
        if let Some((_, chunks)) = self.tier_chunks.iter().find(|(d, _)| d == dir) {
            #[cfg(test)]
            {
                self.tier_list_hits += 1;
            }
            return std::sync::Arc::clone(chunks);
        }
        #[cfg(test)]
        {
            self.tier_list_misses += 1;
        }
        match try_list_chunks(dir) {
            Ok(v) => {
                let chunks: std::sync::Arc<[i64]> = v.into();
                self.tier_chunks.push((dir.to_path_buf(), std::sync::Arc::clone(&chunks)));
                chunks
            }
            Err(_) => std::sync::Arc::from([]),
        }
    }

    /// Whether `path` is cached and unchanged; marks it read by this query.
    /// Trusts `generation` without a per-file `stat()` when `generation` is
    /// present and matched at `begin`; otherwise falls back to checking
    /// file length and modification time.
    fn lookup(&mut self, path: &Path) -> bool {
        let trust_generation = matches!(self.seen, Some(Some(_)));
        let Some(c) = self.map.get_mut(path) else {
            self.misses += 1;
            return false;
        };
        if !trust_generation {
            #[cfg(test)]
            {
                self.chunk_stats += 1;
            }
            let now = std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()));
            if now != Some(c.stamp) {
                let b = c.bytes;
                self.map.remove(path);
                self.bytes -= b;
                self.misses += 1;
                return false;
            }
        }
        c.used = self.tick;
        c.last_used_ns = sys::mono_ns();
        self.hits += 1;
        true
    }

    fn insert(&mut self, path: PathBuf, mut c: CachedChunk) {
        c.used = self.tick;
        c.last_used_ns = sys::mono_ns();
        self.bytes += c.bytes;
        if let Some(old) = self.map.insert(path, c) {
            self.bytes -= old.bytes;
        }
    }

    /// Drop the chunks least recently read until `need` more bytes fit,
    /// never one this query read; false when they would still not fit.
    fn make_room(&mut self, need: usize) -> bool {
        if need > self.cap {
            return false;
        }
        while self.bytes.saturating_add(need) > self.cap {
            let Some(p) = self.map.iter().filter(|(_, c)| c.used < self.tick).min_by_key(|(_, c)| c.used).map(|(p, _)| p.clone()) else {
                return false;
            };
            let c = self.map.remove(&p).expect("found above");
            self.bytes -= c.bytes;
        }
        true
    }
}

/// Fill `res` from the chunk files of `tier` under root.
pub fn query_files(root: &Path, tier: &Tier, res: &mut QueryResult) {
    if res.nb == 0 || res.series.is_empty() {
        return;
    }
    let names: Vec<&str> = res.series.iter().map(|s| s.name.as_str()).collect();
    let mut sess = FileQuerySession::new(root, *tier, &names);
    sess.fill(res);
}

// ---------------------------------------------------------------- tests

/// A fresh temp directory for tests (removed by the guard's Drop).
#[cfg(test)]
pub struct TmpDir(pub PathBuf);
#[cfg(test)]
impl TmpDir {
    pub fn new(tag: &str) -> TmpDir {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let base = std::env::temp_dir();
        let p = base.join(format!("bedside-test-{tag}-{}-{}-{}", std::process::id(), sys::mono_ns(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        sys::mkdirp(&p).unwrap();
        TmpDir(p)
    }
}
#[cfg(test)]
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_round_trip_and_crc() {
        let mut s = Scratch::new();
        let mut w = ChunkWriter::new(Kind::Raw, 3600, 1, 3600);
        let a: Vec<i64> = (0..3600).map(|i| i % 100).collect();
        let mut b = vec![MISSING; 3600];
        b[5] = -7;
        w.add_series(&mut s, "cpu", 10, &[&a]).unwrap();
        w.add_series(&mut s, "n.eth0.rx", 1, &[&b]).unwrap();
        let data = w.finish();
        let mut cr = ChunkReader::open(&data).unwrap();
        assert_eq!(cr.nseries, 2);
        let mut out = vec![0i64; 3600];
        let mut u = Vec::new();
        let e1 = cr.next_entry().unwrap().unwrap();
        assert_eq!(e1.name, "cpu");
        assert_eq!(e1.scale, 10);
        decode_entry(&e1, &mut out, 3600, &mut u).unwrap();
        assert_eq!(a, out);
        let e2 = cr.next_entry().unwrap().unwrap();
        decode_entry(&e2, &mut out, 3600, &mut u).unwrap();
        assert_eq!(b, out);
        assert!(cr.next_entry().unwrap().is_none());
        let mut copy = data.clone();
        copy[40] ^= 0x10;
        assert!(ChunkReader::open(&copy).is_err());
    }

    #[test]
    fn rollups_merge_hours_and_queries_read_them() {
        let root = TmpDir::new("rollup");
        let root = &root.0;
        let mut s = Scratch::new();
        let tiers = Tiers::default();
        let day: i64 = 1_796_515_200;
        let mut vals: Vec<i64> = (0..3600).collect();
        rollup_into(&mut s, root, &tiers.m1, day, 1, &[RawSeries { name: "x", scale: 1, vals: &vals }]).unwrap();
        rollup_into(&mut s, root, &tiers.m15, day, 1, &[RawSeries { name: "x", scale: 1, vals: &vals }]).unwrap();
        for (i, v) in vals.iter_mut().enumerate() {
            *v = if i < 600 { MISSING } else { 50 };
        }
        rollup_into(&mut s, root, &tiers.m1, day + 3600, 1, &[RawSeries { name: "x", scale: 1, vals: &vals }, RawSeries { name: "y", scale: 10, vals: &vals }])
            .unwrap();
        let mut res = QueryResult::new(&["x", "y", "z"], day, day + 7200, 60, "1m");
        query_files(root, &tiers.m1, &mut res);
        let x = res.find("x").unwrap();
        assert_eq!(x.aggs[0].n, 60);
        assert_eq!(x.aggs[0].min, 0);
        assert_eq!(x.aggs[0].max, 59);
        assert!((x.aggs[0].avg().unwrap() - 29.5).abs() <= 0.51);
        assert_eq!(x.aggs[60].n, 0);
        assert_eq!(x.aggs[70].min, 50);
        let y = res.find("y").unwrap();
        assert_eq!(y.scale, 10);
        assert_eq!(y.aggs[0].n, 0);
        assert_eq!(y.aggs[100].n, 60);
        assert_eq!(res.find("z").unwrap().aggs[0].n, 0);

        let mut r2 = QueryResult::new(&["x"], day, day + 3600, 3600, "15m");
        query_files(root, &tiers.m15, &mut r2);
        assert_eq!(r2.series[0].aggs[0].n, 3600);
        assert_eq!(r2.series[0].aggs[0].max, 3599);
        assert!((r2.series[0].aggs[0].avg().unwrap() - 1799.5).abs() <= 0.6);

        let mut t2 = tiers.m1;
        t2.retention = 86400;
        assert_eq!(apply_retention(root, &t2, day + 86400 + 100), 0);
        assert_eq!(apply_retention(root, &t2, day + 2 * 86400 + 100), 1);
    }

    #[test]
    fn raw_queries_match_slot_by_slot_bucketing() {
        // every bucketing path of fill (1:1, whole slots per bucket, other
        // steps) against add_raw_slots, which divides per slot
        let root = TmpDir::new("rawq");
        let root = &root.0;
        let tiers = Tiers::default();
        let mut raw = tiers.raw;
        raw.interval = 2;
        let day: i64 = 1_796_515_200;
        let mut rng = codec::Rng(7);
        let vals: Vec<i64> = (0..1800).map(|i| if i % 13 == 5 { MISSING } else { rng.range(-1000, 1_000_000) }).collect();
        let mut w = ChunkWriter::new(Kind::Raw, day, 2, 1800);
        w.add_series(&mut Scratch::new(), "x", 1, &[&vals]).unwrap();
        let dir = tier_dir(root, "raw");
        sys::mkdirp(&dir).unwrap();
        std::fs::write(dir.join(chunk_name(day)), w.finish()).unwrap();
        for step in [2u32, 3, 4, 6, 14, 60, 3600, 7200] {
            for (s0, e0) in [(day, day + 3600), (day - 7, day + 1801), (day + 1, day + 3599), (day + 5, day + 3600), (day + 3598, day + 9000)] {
                let mut got = QueryResult::new(&["x"], s0, e0, step, "raw");
                query_files(root, &raw, &mut got);
                let mut want = QueryResult::new(&["x"], s0, e0, step, "raw");
                want.add_raw_slots(0, day, 2, vals.iter().copied(), 1);
                for (b, (g, w)) in got.series[0].aggs.iter().zip(&want.series[0].aggs).enumerate() {
                    assert_eq!((g.n, g.min, g.max, g.sum.to_bits()), (w.n, w.min, w.max, w.sum.to_bits()), "step {step} from {s0} bucket {b}");
                }
            }
        }
    }

    #[test]
    fn pick_tier_rules() {
        let t = Tiers::default();
        let now = 1_800_000_000;
        assert_eq!(pick_tier(&t, now - 3600, 1, now).name, "raw");
        assert_eq!(pick_tier(&t, now - 86400, 120, now).name, "1m");
        assert_eq!(pick_tier(&t, now - 40 * 86400, 1, now).name, "1m");
        assert_eq!(pick_tier(&t, now - 30 * 86400, 3600, now).name, "15m");
    }

    #[test]
    fn queries_survive_scale_0_and_absurd_chunk_starts() {
        // regressions: a header start near i64::MAX overflowed
        // `cr.start + i * interval`; a stray file name near i64::MAX
        // overflowed `s + chunk_secs`
        let root = TmpDir::new("badchunks");
        let mut s = Scratch::new();
        let tiers = Tiers::default();
        let hour: i64 = 1_796_594_400;
        let dir = tier_dir(&root.0, "raw");
        sys::mkdirp(&dir).unwrap();
        let vals = vec![50i64; 3600];
        for (name_start, hdr_start, scale) in [
            (hour, hour, 10),
            (hour + 3600, hour + 3600, 0),
            (hour + 7200, hour + 7200, 10),
            (hour + 10800, i64::MAX - 100, 10),
            (hour + 14400, i64::MIN + 100, 10),
        ] {
            let mut w = ChunkWriter::new(Kind::Raw, hdr_start, 1, 3600);
            w.add_series(&mut s, "x", scale, &[&vals]).unwrap();
            sys::write_atomic(&dir, &chunk_name(name_start), &w.finish()).unwrap();
        }
        sys::write_atomic(&dir, &chunk_name(i64::MAX - 5), b"junk").unwrap();
        for step in [1u32, 2, 3600] {
            let mut res = QueryResult::new(&["x"], hour, hour + 5 * 3600, step, "raw");
            query_files(&root.0, &tiers.raw, &mut res);
            let x = res.find("x").unwrap();
            assert_eq!(x.scale, 10);
            assert_eq!(x.aggs[0].min, 50);
            assert!(x.aggs[((3600 + 5) / step) as usize].n > 0);
        }
        assert_eq!(apply_retention(&root.0, &tiers.raw, hour), 0);
        assert_eq!(rescale(5, 0, 10), i64::MAX);
        assert_eq!(rescale(-5, 0, 10), i64::MIN);
        assert_eq!(rescale(0, 0, 10), 0);
        assert_eq!(rescale(i64::MAX, 1, 1000), i64::MAX);
        // the in-memory open chunk path
        let mut res = QueryResult::new(&["x"], i64::MIN + 10, i64::MIN + 20, 1, "raw");
        res.add_raw_slots(0, i64::MAX - 5, 1, [1i64, 2, 3].into_iter(), 1);
        res.add_raw_slots(0, 0, 1, [1i64].into_iter(), 1);
        assert_eq!(res.series[0].aggs[0].n, 0);
    }

    #[test]
    fn new_result_saturates_extreme_ranges() {
        let r = QueryResult::new(&["x"], i64::MAX - 10, i64::MIN, 1, "raw");
        assert_eq!(r.nb, 0);
        let r2 = QueryResult::new(&["x"], i64::MAX - 10, i64::MAX, u32::MAX, "raw");
        assert_eq!(r2.nb, 1);
        let _ = r2.end();
    }

    #[test]
    fn rescaled_and_rollup_queries_match_slot_by_slot_bucketing() {
        // the paths raw_queries_match_slot_by_slot_bucketing leaves out:
        // raw values at another scale than the result's, and rollup chunks
        // (one at another scale), for steps below, at and above the slot
        // interval, against a reference that places each slot on its own
        let root = TmpDir::new("rollq");
        let root = &root.0;
        let tiers = Tiers::default();
        let mut s = Scratch::new();
        let mut rng = codec::Rng(11);
        let day: i64 = 1_796_515_200;
        let mut r = || {
            let v: Vec<i64> = (0..3600).map(|i| if i % 11 == 3 { MISSING } else { rng.range(-1000, 1_000_000) }).collect();
            v
        };
        // raw: the first hour at scale 1 (the result's), the next at 10
        let raw_dir = tier_dir(root, "raw");
        sys::mkdirp(&raw_dir).unwrap();
        let hours = [(day, 1u32, r()), (day + 3600, 10, r())];
        for (h, scale, vals) in &hours {
            let mut w = ChunkWriter::new(Kind::Raw, *h, 1, 3600);
            w.add_series(&mut s, "x", *scale, &[vals]).unwrap();
            sys::write_atomic(&raw_dir, &chunk_name(*h), &w.finish()).unwrap();
        }
        for step in [1u32, 2, 7, 60, 3600, 7200] {
            for (s0, e0) in [(day, day + 7200), (day + 13, day + 7000), (day + 3590, day + 3700)] {
                let mut got = QueryResult::new(&["x"], s0, e0, step, "raw");
                query_files(root, &tiers.raw, &mut got);
                let mut want = QueryResult::new(&["x"], s0, e0, step, "raw");
                for (h, scale, vals) in &hours {
                    want.add_raw_slots(0, *h, 1, vals.iter().copied(), *scale);
                }
                for (b, (g, w)) in got.series[0].aggs.iter().zip(&want.series[0].aggs).enumerate() {
                    assert_eq!((g.n, g.min, g.max, g.sum.to_bits()), (w.n, w.min, w.max, w.sum.to_bits()), "raw step {step} from {s0} bucket {b}");
                }
            }
        }
        // 1m rollups: the first day at scale 1, the next at 100
        let m1_dir = tier_dir(root, "1m");
        sys::mkdirp(&m1_dir).unwrap();
        let mut days = Vec::new();
        for (d, scale) in [(day, 1u32), (day + 86400, 100)] {
            let mut cols = vec![MISSING; ROLLUP_COLS * 1440];
            for i in 0..1440 {
                if i % 17 == 4 {
                    continue;
                }
                let (lo, hi) = (rng.range(-500, 500), rng.range(500, 5000));
                let n = rng.range(1, 60);
                cols[COL_N * 1440 + i] = n;
                cols[COL_MIN * 1440 + i] = lo;
                cols[COL_AVG * 1440 + i] = (lo + hi) / 2;
                cols[COL_MAX * 1440 + i] = hi;
                cols[COL_SECS * 1440 + i] = n;
            }
            let mut w = ChunkWriter::new(Kind::Rollup, d, 60, 1440);
            let c: Vec<&[i64]> = cols.chunks(1440).collect();
            w.add_series(&mut s, "x", scale, &c).unwrap();
            sys::write_atomic(&m1_dir, &chunk_name(d), &w.finish()).unwrap();
            days.push((d, scale, cols));
        }
        for step in [1u32, 30, 60, 90, 3600, 7000, 86400] {
            for (s0, e0) in [(day, day + 2 * 86400), (day + 59, day + 86400 + 61), (day + 86000, day + 87000)] {
                let mut got = QueryResult::new(&["x"], s0, e0, step, "1m");
                query_files(root, &tiers.m1, &mut got);
                let mut want = QueryResult::new(&["x"], s0, e0, step, "1m");
                let end = want.end();
                let sr = &mut want.series[0];
                for (d, scale, cols) in &days {
                    if sr.scale == 0 {
                        sr.scale = *scale;
                    }
                    let to = sr.scale;
                    for i in 0..1440 {
                        let t = d + i as i64 * 60;
                        let n = cols[COL_N * 1440 + i];
                        if t < s0 || t >= end || n == MISSING || n <= 0 {
                            continue;
                        }
                        let rs = |c: usize| rescale(cols[c * 1440 + i], *scale, to);
                        sr.aggs[((t - s0) / step as i64) as usize].add_rollup(n, rs(COL_MIN), rs(COL_AVG), rs(COL_MAX));
                    }
                }
                for (b, (g, w)) in got.series[0].aggs.iter().zip(&want.series[0].aggs).enumerate() {
                    assert_eq!((g.n, g.min, g.max, g.sum.to_bits()), (w.n, w.min, w.max, w.sum.to_bits()), "1m step {step} from {s0} bucket {b}");
                }
            }
        }
    }

    #[test]
    fn a_seal_copies_series_it_adds_nothing_to_verbatim() {
        // three series in the day's chunk; the next hour has data for "a"
        // only, nothing at all for "c" and no "b": "b" and "c" are copied
        // as they were, and the file is byte for byte what decoding and
        // encoding every series again (as seals did before) writes
        let root = TmpDir::new("verbatim");
        let root = &root.0;
        let mut s = Scratch::new();
        let tier = Tiers::default().m1;
        let day: i64 = 1_796_515_200;
        let mut rng = codec::Rng(3);
        let mut r = || (0..3600).map(|_| rng.range(-1000, 1000)).collect::<Vec<i64>>();
        let (a, b, c) = (r(), r(), r());
        let first = [RawSeries { name: "a", scale: 1, vals: &a }, RawSeries { name: "b", scale: 10, vals: &b }, RawSeries { name: "c", scale: 1, vals: &c }];
        rollup_into(&mut s, root, &tier, day, 1, &first).unwrap();
        let dir = tier_dir(root, tier.name);
        let before = read_chunk(&dir, day).unwrap();
        let a2 = r();
        let none = vec![MISSING; 3600];
        rollup_into(&mut s, root, &tier, day + 3600, 1, &[RawSeries { name: "a", scale: 1, vals: &a2 }, RawSeries { name: "c", scale: 1, vals: &none }])
            .unwrap();
        let after = read_chunk(&dir, day).unwrap();
        let entries = |d: &[u8]| {
            let mut cr = ChunkReader::open(d).unwrap();
            let mut v = Vec::new();
            while let Some(e) = cr.next_entry().unwrap() {
                v.push((e.name.into_owned(), e.scale, e.body.to_vec()));
            }
            v
        };
        let (old, new) = (entries(&before), entries(&after));
        assert_eq!(new.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_ne!(old[0], new[0], "a took the new hour");
        assert_eq!((&old[1], &old[2]), (&new[1], &new[2]), "b and c copied as they were");
        let mut w = ChunkWriter::new(Kind::Rollup, day, tier.interval, tier.slots());
        let mut cr = ChunkReader::open(&after).unwrap();
        let mut cols = Cols::new(tier.slots() as usize);
        while let Some(e) = cr.next_entry().unwrap() {
            decode_entry(&e, &mut cols.buf, cols.slots, &mut Vec::new()).unwrap();
            w.add_series(&mut s, &e.name, e.scale, &cols.refs()).unwrap();
        }
        assert!(w.finish() == after, "the same bytes as encoding every series again");
    }

    /// Every bucket of `a` and `b` is the same, bit for bit.
    fn assert_same(a: &QueryResult, b: &QueryResult, what: &str) {
        assert_eq!((a.start, a.step, a.nb, &a.tier), (b.start, b.step, b.nb, &b.tier), "{what}");
        assert_eq!(a.series.len(), b.series.len(), "{what}");
        for (x, y) in a.series.iter().zip(&b.series) {
            assert_eq!((&x.name, x.scale), (&y.name, y.scale), "{what}");
            for (i, (g, w)) in x.aggs.iter().zip(&y.aggs).enumerate() {
                assert_eq!((g.n, g.min, g.max, g.sum.to_bits()), (w.n, w.min, w.max, w.sum.to_bits()), "{what}: {} bucket {i}", x.name);
            }
        }
    }

    fn cached_query(root: &Path, tier: &Tier, names: &[&str], start: i64, end: i64, step: u32, cache: &mut ChunkCache) -> QueryResult {
        let mut res = QueryResult::new(names, start, end, step, tier.name);
        cache.begin(root);
        FileQuerySession::new(root, *tier, names).fill_cached(&mut res, cache);
        res
    }

    fn uncached_query(root: &Path, tier: &Tier, names: &[&str], start: i64, end: i64, step: u32) -> QueryResult {
        let mut res = QueryResult::new(names, start, end, step, tier.name);
        query_files(root, tier, &mut res);
        res
    }

    /// Six raw hours with a few series (one at another scale, one twice in
    /// a chunk, one whose columns do not decode), their rollups, and a
    /// chunk file that is not one. Returns the first hour.
    fn cache_data(root: &Path) -> i64 {
        let tiers = Tiers::default();
        let mut s = Scratch::new();
        let mut rng = codec::Rng(5);
        let day: i64 = 1_796_515_200;
        let raw_dir = tier_dir(root, "raw");
        sys::mkdirp(&raw_dir).unwrap();
        for h in 0..6 {
            let start = day + h * 3600;
            let mut series = Vec::new();
            for (name, scale) in [("a", 1u32), ("b", if h % 2 == 0 { 10 } else { 100 }), ("c", 1), ("a", 1)] {
                let vals: Vec<i64> = (0..3600).map(|i| if (i + h) % 13 == 2 { MISSING } else { rng.range(-1000, 1_000_000) }).collect();
                series.push(OwnedSeries { name: name.into(), scale, vals });
            }
            let mut w = ChunkWriter::new(Kind::Raw, start, 1, 3600);
            for o in &series {
                w.add_series(&mut s, &o.name, o.scale, &[&o.vals]).unwrap();
            }
            w.add_encoded("bad", 1, 1, &[9, 9, 9]);
            sys::write_atomic(&raw_dir, &chunk_name(start), &w.finish()).unwrap();
            let raws: Vec<RawSeries> = series.iter().map(|o| RawSeries { name: &o.name, scale: o.scale, vals: &o.vals }).collect();
            for t in tiers.rollups() {
                rollup_into(&mut s, root, &t, start, 1, &raws).unwrap();
            }
        }
        sys::write_atomic(&raw_dir, &chunk_name(day + 6 * 3600), b"junk").unwrap();
        day
    }

    #[test]
    fn cached_queries_answer_as_uncached_ones_and_hit_the_cache() {
        let root = TmpDir::new("qcache");
        let root = &root.0;
        let day = cache_data(root);
        let tiers = Tiers::default();
        let many: Vec<String> = (0..12).map(|i| format!("m{i}")).collect();
        let mut many: Vec<&str> = many.iter().map(|s| s.as_str()).collect();
        many.extend(["c", "a", "bad"]);
        let queries: Vec<(Tier, &[&str], i64, i64, u32)> = vec![
            (tiers.raw, &["a", "b"], day, day + 7 * 3600, 1),
            (tiers.raw, &["b", "a", "bad", "zz"], day + 13, day + 5 * 3600 + 7, 7),
            (tiers.raw, &["c"], day + 3590, day + 3700, 3600),
            (tiers.raw, &many, day, day + 7 * 3600, 60),
            (tiers.m1, &["a", "b", "c"], day, day + 86400, 60),
            (tiers.m1, &["b"], day + 59, day + 20000, 90),
            (tiers.m15, &["a", "c", "b"], day - 86400, day + 7 * 86400, 900),
            (tiers.m15, &many, day, day + 86400, 3600),
        ];
        for cap in [CACHE_BYTES, 300_000, 1] {
            let mut cache = ChunkCache::new(cap);
            for round in 0..3 {
                let (h0, m0) = (cache.hits, cache.misses);
                for (t, names, s0, e0, step) in &queries {
                    let want = uncached_query(root, t, names, *s0, *e0, *step);
                    let got = cached_query(root, t, names, *s0, *e0, *step, &mut cache);
                    assert_same(&got, &want, &format!("cap {cap} round {round} {} {s0}..{e0} step {step}", t.name));
                    assert!(cache.bytes() <= cap, "{} > {cap}", cache.bytes());
                }
                if cap == CACHE_BYTES && round > 0 {
                    // only the file that is not a chunk is read again (by
                    // the two queries that reach it)
                    assert!(cache.hits > h0 && cache.misses == m0 + 2, "round {round}: {} hits, {} misses", cache.hits - h0, cache.misses - m0);
                }
            }
        }
        // a session reused across time slices (report.rs's export)
        let mut cache = ChunkCache::new(CACHE_BYTES);
        for _ in 0..2 {
            cache.begin(root);
            let mut sess = FileQuerySession::new(root, tiers.raw, &["a", "b"]);
            let mut plain = FileQuerySession::new(root, tiers.raw, &["a", "b"]);
            let mut got = QueryResult::new(&["a", "b"], day, day, 10, "raw");
            let mut want = QueryResult::new(&["a", "b"], day, day, 10, "raw");
            for k in 0..7 {
                let (s0, s1) = (day + k * 3600, day + (k + 1) * 3600 - 1800 * (k % 2));
                got.reset(s0, s1);
                want.reset(s0, s1);
                sess.fill_cached(&mut got, &mut cache);
                plain.fill(&mut want);
                assert_same(&got, &want, &format!("slice {k}"));
            }
        }
    }

    #[test]
    fn a_query_that_reads_more_than_the_cap_keeps_what_it_read_first() {
        let root = TmpDir::new("qcap");
        let root = &root.0;
        let day = cache_data(root);
        let raw = Tiers::default().raw;
        let mut cache = ChunkCache::new(200_000);
        let q = |cache: &mut ChunkCache| cached_query(root, &raw, &["a", "b", "c"], day, day + 6 * 3600, 60, cache);
        let first = q(&mut cache);
        assert!(cache.bytes() <= 200_000 && cache.bytes() > 0, "{}", cache.bytes());
        let (h, m) = (cache.hits, cache.misses);
        let again = q(&mut cache);
        assert_same(&again, &first, "again");
        assert!(cache.hits > h && cache.misses > m, "some chunks fit, the others are read again");
        assert!(cache.bytes() <= 200_000);
    }

    #[test]
    fn a_rewrite_by_another_writer_is_read_after_it() {
        let root = TmpDir::new("qrewrite");
        let root = &root.0;
        let m1 = Tiers::default().m1;
        let day: i64 = 1_796_515_200;
        let mut s = Scratch::new();
        let write = |s: &mut Scratch, v: i64| {
            // the same size each time: only the modification time differs
            let vals = vec![v; 3600];
            rollup_into(s, root, &m1, day, 1, &[RawSeries { name: "x", scale: 1, vals: &vals }]).unwrap();
        };
        write(&mut s, 100);
        let mut cache = ChunkCache::new(CACHE_BYTES);
        let max = |cache: &mut ChunkCache| cached_query(root, &m1, &["x"], day, day + 3600, 3600, cache).series[0].aggs[0].max;
        assert_eq!(max(&mut cache), 100);
        assert_eq!(max(&mut cache), 100);
        assert!(cache.bytes() > 0);
        // without a `generation` file, a rewrite is caught by the file's
        // changed modification time
        std::thread::sleep(std::time::Duration::from_millis(5));
        write(&mut s, 150);
        assert_eq!(max(&mut cache), 150);
        // another process rewrites the chunk and counts it: all is dropped
        write(&mut s, 200);
        bump_generation(root).unwrap();
        cache.begin(root);
        assert_eq!(cache.bytes(), 0, "the generation changed");
        assert_eq!(max(&mut cache), 200);
        write(&mut s, 300);
        bump_generation(root).unwrap();
        assert_eq!(max(&mut cache), 300);
        assert_same(&cached_query(root, &m1, &["x"], day, day + 86400, 60, &mut cache), &uncached_query(root, &m1, &["x"], day, day + 86400, 60), "after");
        // a writer of this process forgets what it wrote and keeps the rest
        let day2 = day + 86400;
        let vals = vec![7; 3600];
        rollup_into(&mut s, root, &m1, day2, 1, &[RawSeries { name: "x", scale: 1, vals: &vals }]).unwrap();
        bump_generation(root).unwrap();
        let _ = cached_query(root, &m1, &["x"], day, day + 2 * 86400, 60, &mut cache);
        let len = |r: &Path| generation(r).map_or(0, |g| g.0);
        let g0 = len(root);
        write(&mut s, 400);
        cache.changed(root, &[tier_dir(root, m1.name).join(chunk_name(day))]);
        assert_eq!(len(root), g0 + 1);
        let held = cache.bytes();
        assert!(held > 0, "the other day is kept");
        let (h, m) = (cache.hits, cache.misses);
        assert_eq!(max(&mut cache), 400);
        assert_eq!((cache.hits, cache.misses), (h, m + 1));
        // ... unless another writer counted a change meanwhile
        bump_generation(root).unwrap();
        cache.changed(root, &[]);
        cache.begin(root);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn a_seal_racing_queries_never_mixes_versions_within_a_chunk() {
        // one process rewrites a rollup chunk over and over (each version
        // holds "a" = "b" = k everywhere) while another queries it through
        // a cache; every answer is one version, and the last is the last
        let root = TmpDir::new("qrace");
        let root = &root.0;
        let m15 = Tiers::default().m15;
        let week = m15.chunk_start(1_796_515_200);
        let write = |s: &mut Scratch, k: i64| {
            // a whole day at once: one file write per version
            let vals = vec![k; 86400];
            let raws = [RawSeries { name: "a", scale: 1, vals: &vals }, RawSeries { name: "b", scale: 1, vals: &vals }];
            rollup_into(s, root, &m15, week, 1, &raws).unwrap();
        };
        write(&mut Scratch::new(), 0);
        const N: i64 = 40;
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let mut s = Scratch::new();
                for k in 1..=N {
                    write(&mut s, k);
                    bump_generation(root).unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let mut cache = ChunkCache::new(CACHE_BYTES);
            let mut last = -1;
            loop {
                let finished = done.load(std::sync::atomic::Ordering::SeqCst);
                let r = cached_query(root, &m15, &["a", "b"], week, week + 86400, 3600, &mut cache);
                let k = r.series[0].aggs[0].max;
                for sr in &r.series {
                    assert!(sr.aggs[..24].iter().all(|g| g.min == k && g.max == k), "one version per answer");
                }
                assert!(k >= last, "versions only move forward");
                last = k;
                if finished {
                    break;
                }
            }
            assert_eq!(last, N);
        });
    }

    #[test]
    fn a_header_claiming_more_series_than_parse_is_charged_for_what_is_kept() {
        // a CRC-valid chunk whose header claims 4096 series but holds one
        let root = TmpDir::new("qclaim");
        let dir = tier_dir(&root.0, "raw");
        sys::mkdirp(&dir).unwrap();
        let mut s = Scratch::new();
        let day: i64 = 1_796_515_200;
        let vals = vec![5i64; 3600];
        let mut w = ChunkWriter::new(Kind::Raw, day, 1, 3600);
        w.add_series(&mut s, "x", 1, &[&vals]).unwrap();
        let mut data = w.finish();
        data.truncate(data.len() - 4);
        data[24..28].copy_from_slice(&4096u32.to_le_bytes());
        let crc = codec::crc32(&data);
        data.u32le(crc);
        sys::write_atomic(&dir, &chunk_name(day), &data).unwrap();
        let path = dir.join(chunk_name(day));
        let c = CachedChunk::load(&path).unwrap();
        assert_eq!((c.entries.len(), c.entries.capacity()), (1, 1));
        let held = data.len() + std::mem::size_of::<CachedChunk>() + path.as_os_str().len() + std::mem::size_of::<CachedEntry>() + 1;
        assert_eq!(c.bytes, held);
        // the query reads it like any other, and the cache counts it so
        let raw = Tiers::default().raw;
        let mut cache = ChunkCache::new(CACHE_BYTES);
        let got = cached_query(&root.0, &raw, &["x"], day, day + 3600, 3600, &mut cache);
        assert_same(&got, &uncached_query(&root.0, &raw, &["x"], day, day + 3600, 3600), "claimed");
        assert_eq!(got.series[0].aggs[0].n, 3600);
        assert_eq!(cache.bytes(), held + 3600 * 4);
    }

    #[test]
    fn decoded_compact_i32_and_i64_fallback_preserve_boundary_values() {
        // Direct Decoded::from_i64 representation and byte accounting tests
        let fits = [MISSING, i32::MIN as i64 + 1, -1, 0, 42, i32::MAX as i64];
        let d32 = Decoded::from_i64(&fits);
        assert!(matches!(d32, Decoded::I32(_)));
        assert_eq!(d32.bytes(), fits.len() * 4);

        for boundary in [i32::MIN as i64, i32::MIN as i64 - 1, i32::MAX as i64 + 1, i64::MAX] {
            let wide = [MISSING, 0, boundary];
            let d64 = Decoded::from_i64(&wide);
            assert!(matches!(d64, Decoded::I64(_)), "boundary {boundary} must fall back to I64");
            assert_eq!(d64.bytes(), wide.len() * 8);
        }

        // End-to-end cached vs uncached raw and rollup queries with boundary values
        let root = TmpDir::new("qcompact");
        let root = &root.0;
        let tiers = Tiers::default();
        let raw_dir = tier_dir(root, "raw");
        sys::mkdirp(&raw_dir).unwrap();
        let day: i64 = 1_796_515_200;
        let slots = 3600usize;
        let mut s = Scratch::new();

        // Compact series: MISSING, i32::MIN + 1, i32::MAX
        let mut v_i32 = vec![MISSING; slots];
        v_i32[0] = i32::MIN as i64 + 1;
        v_i32[1] = 0;
        v_i32[2] = i32::MAX as i64;

        // Fallback series 1: contains exact i32::MIN (must NOT collide with NONE32 sentinel)
        let mut v_min32 = vec![MISSING; slots];
        v_min32[0] = i32::MIN as i64;
        v_min32[1] = 100;

        // Fallback series 2: contains i32::MAX + 1
        let mut v_wide = vec![MISSING; slots];
        v_wide[0] = i32::MAX as i64 + 1;
        v_wide[1] = -500;

        let mut w = ChunkWriter::new(Kind::Raw, day, 1, slots as u32);
        w.add_series(&mut s, "compact", 1, &[&v_i32]).unwrap();
        w.add_series(&mut s, "min32", 1, &[&v_min32]).unwrap();
        w.add_series(&mut s, "wide", 1, &[&v_wide]).unwrap();
        let data = w.finish();
        sys::write_atomic(&raw_dir, &chunk_name(day), &data).unwrap();

        let raws = [
            RawSeries { name: "compact", scale: 1, vals: &v_i32 },
            RawSeries { name: "min32", scale: 1, vals: &v_min32 },
            RawSeries { name: "wide", scale: 1, vals: &v_wide },
        ];
        rollup_into(&mut s, root, &tiers.m1, day, 1, &raws).unwrap();

        let path = raw_dir.join(chunk_name(day));
        let base_bytes = CachedChunk::load(&path).unwrap().bytes;

        let mut cache = ChunkCache::new(CACHE_BYTES);
        // Query only the compact series first: cache grows by slots * 4
        for round in 0..2 {
            let got = cached_query(root, &tiers.raw, &["compact"], day, day + 3600, 60, &mut cache);
            let want = uncached_query(root, &tiers.raw, &["compact"], day, day + 3600, 60);
            assert_same(&got, &want, &format!("compact raw round {round}"));
            assert_eq!(got.series[0].aggs[0].n, 3);
            assert_eq!(got.series[0].aggs[0].min, i32::MIN as i64 + 1);
            assert_eq!(got.series[0].aggs[0].max, i32::MAX as i64);
        }
        assert_eq!(cache.bytes(), base_bytes + slots * 4);
        assert!(matches!(cache.map[&path].entries[0].vals, Decoded::I32(_)));

        // Query the i32::MIN series: falls back to I64, cache grows by slots * 8
        for round in 0..2 {
            let got = cached_query(root, &tiers.raw, &["min32"], day, day + 3600, 1, &mut cache);
            let want = uncached_query(root, &tiers.raw, &["min32"], day, day + 3600, 1);
            assert_same(&got, &want, &format!("min32 raw round {round}"));
            assert_eq!(got.series[0].aggs[0].n, 1);
            assert_eq!(got.series[0].aggs[0].min, i32::MIN as i64);
            assert_eq!(got.series[0].aggs[0].max, i32::MIN as i64);
        }
        assert_eq!(cache.bytes(), base_bytes + slots * 4 + slots * 8);
        assert!(matches!(cache.map[&path].entries[1].vals, Decoded::I64(_)));

        // Query the i32::MAX + 1 series: falls back to I64, cache grows by slots * 8
        for round in 0..2 {
            let got = cached_query(root, &tiers.raw, &["wide"], day, day + 3600, 7, &mut cache);
            let want = uncached_query(root, &tiers.raw, &["wide"], day, day + 3600, 7);
            assert_same(&got, &want, &format!("wide raw round {round}"));
            assert_eq!(got.series[0].aggs[0].n, 2);
            assert_eq!(got.series[0].aggs[0].max, i32::MAX as i64 + 1);
        }
        assert_eq!(cache.bytes(), base_bytes + slots * 4 + slots * 8 + slots * 8);
        assert!(matches!(cache.map[&path].entries[2].vals, Decoded::I64(_)));

        // Rollup tier: both I32 and I64 series match uncached across cached hits
        let mut rcache = ChunkCache::new(CACHE_BYTES);
        for round in 0..2 {
            let got = cached_query(root, &tiers.m1, &["compact", "min32", "wide"], day, day + 86400, 3600, &mut rcache);
            let want = uncached_query(root, &tiers.m1, &["compact", "min32", "wide"], day, day + 86400, 3600);
            assert_same(&got, &want, &format!("rollup round {round}"));
        }
        let m1_path = tier_dir(root, "1m").join(chunk_name(day));
        assert!(matches!(rcache.map[&m1_path].entries[0].vals, Decoded::I32(_)));
        assert!(matches!(rcache.map[&m1_path].entries[1].vals, Decoded::I64(_)));
        assert!(matches!(rcache.map[&m1_path].entries[2].vals, Decoded::I64(_)));
    }

    #[test]
    fn evict_idle_drops_expired_keeps_fresh_and_shrinks_when_empty() {
        let root = TmpDir::new("qidle");
        let root = &root.0;
        let day = cache_data(root);
        let raw = Tiers::default().raw;
        let mut cache = ChunkCache::new(CACHE_BYTES);

        // Populate two chunks (hour 0 and hour 1)
        let _ = cached_query(root, &raw, &["a"], day, day + 2 * 3600, 60, &mut cache);
        let p0 = tier_dir(root, "raw").join(chunk_name(day));
        let p1 = tier_dir(root, "raw").join(chunk_name(day + 3600));
        assert_eq!(cache.map.len(), 2);
        let b0 = cache.map[&p0].bytes;
        let b1 = cache.map[&p1].bytes;
        assert_eq!(cache.bytes(), b0 + b1);

        // Anchor timestamps deterministically: p0 idle for 6 min, p1 idle for 2 min
        let now = 1_000_000_000_000u64;
        cache.map.get_mut(&p0).unwrap().last_used_ns = now - 6 * 60 * 1_000_000_000;
        cache.map.get_mut(&p1).unwrap().last_used_ns = now - 2 * 60 * 1_000_000_000;

        let freed = cache.evict_idle(now, CACHE_IDLE_TTL_NS);
        assert_eq!(freed, b0);
        assert_eq!(cache.bytes(), b1);
        assert!(!cache.map.contains_key(&p0));
        assert!(cache.map.contains_key(&p1));

        // A cache hit refreshes last_used_ns to current monotonic time
        let before_hit = sys::mono_ns();
        let _ = cached_query(root, &raw, &["a"], day + 3600, day + 2 * 3600, 60, &mut cache);
        assert!(cache.map[&p1].last_used_ns >= before_hit);
        assert_eq!(cache.evict_idle(sys::mono_ns(), CACHE_IDLE_TTL_NS), 0);
        assert_eq!(cache.bytes(), b1);

        // Advancing past TTL evicts the remaining chunk, resets bytes to 0, and shrinks map
        let future = cache.map[&p1].last_used_ns + CACHE_IDLE_TTL_NS;
        let freed2 = cache.evict_idle(future, CACHE_IDLE_TTL_NS);
        assert_eq!(freed2, b1);
        assert_eq!(cache.bytes(), 0);
        assert!(cache.map.is_empty());
        assert_eq!(cache.map.capacity(), 0);

        // Calling evict_idle on an already empty cache is a safe no-op
        assert_eq!(cache.evict_idle(future + CACHE_IDLE_TTL_NS, CACHE_IDLE_TTL_NS), 0);
    }

    #[test]
    fn cache_bytes_default_and_lru_eviction_order() {
        assert_eq!(CACHE_BYTES, 16 << 20);
        assert_eq!(CACHE_IDLE_TTL_NS, 5 * 60 * 1_000_000_000);

        let root = TmpDir::new("qlru");
        let root = &root.0;
        let day = cache_data(root);
        let raw = Tiers::default().raw;

        // Measure one decoded raw chunk with series "a" (two entries named "a" in cache_data)
        let mut probe = ChunkCache::new(CACHE_BYTES);
        let _ = cached_query(root, &raw, &["a"], day, day + 3600, 60, &mut probe);
        let one = probe.bytes();
        assert!(one > 0);

        // Cap sized to hold 2 chunks, not 3
        let cap = one * 2 + one / 2;
        let mut cache = ChunkCache::new(cap);
        let p = |h: i64| tier_dir(root, "raw").join(chunk_name(day + h * 3600));

        // Load hour 0, then hour 1
        let _ = cached_query(root, &raw, &["a"], day, day + 3600, 60, &mut cache);
        let _ = cached_query(root, &raw, &["a"], day + 3600, day + 2 * 3600, 60, &mut cache);
        assert!(cache.map.contains_key(&p(0)) && cache.map.contains_key(&p(1)));
        assert!(cache.bytes() <= cap);

        // Touch hour 0 again so hour 1 becomes least recently used
        let _ = cached_query(root, &raw, &["a"], day, day + 3600, 60, &mut cache);

        // Loading hour 2 must evict hour 1 (LRU), keeping hour 0 and hour 2
        let _ = cached_query(root, &raw, &["a"], day + 2 * 3600, day + 3 * 3600, 60, &mut cache);
        assert!(cache.bytes() <= cap, "{} > {cap}", cache.bytes());
        assert!(cache.map.contains_key(&p(0)), "recently touched chunk 0 should stay");
        assert!(!cache.map.contains_key(&p(1)), "least recently used chunk 1 should be evicted");
        assert!(cache.map.contains_key(&p(2)), "newly read chunk 2 should be cached");

        // Smoke test platform heap release helper
        sys::release_heap();
    }

    #[test]
    fn tier_chunk_list_caches_per_generation_and_falls_back_when_absent() {
        let root = TmpDir::new("qtierlist");
        let root = &root.0;
        let tiers = Tiers::default();
        let mut s = Scratch::new();
        let day: i64 = 1_796_515_200;

        let write_raw = |s: &mut Scratch, start: i64, val: i64| {
            let dir = tier_dir(root, "raw");
            sys::mkdirp(&dir).unwrap();
            let vals = vec![val; 3600];
            let mut w = ChunkWriter::new(Kind::Raw, start, 1, 3600);
            w.add_series(s, "x", 1, &[&vals]).unwrap();
            sys::write_atomic(&dir, &chunk_name(start), &w.finish()).unwrap();
        };
        let write_m1 = |s: &mut Scratch, start: i64, val: i64| {
            let vals = vec![val; 3600];
            rollup_into(s, root, &tiers.m1, start, 1, &[RawSeries { name: "x", scale: 1, vals: &vals }]).unwrap();
        };

        write_raw(&mut s, day, 10);
        write_m1(&mut s, day, 10);

        let mut cache = ChunkCache::new(CACHE_BYTES);
        // Without `generation`, every query falls back to `list_chunks()` (0 tier_list_hits).
        let r0 = cached_query(root, &tiers.raw, &["x"], day, day + 3 * 3600, 3600, &mut cache);
        assert_eq!(r0.series[0].aggs[0].max, 10);
        assert_eq!((cache.tier_list_hits, cache.tier_list_misses), (0, 1));
        assert!(cache.tier_chunks.is_empty());

        // Adding another raw chunk without `generation` is immediately visible on next query.
        write_raw(&mut s, day + 3600, 20);
        let r1 = cached_query(root, &tiers.raw, &["x"], day, day + 3 * 3600, 3600, &mut cache);
        assert_eq!(r1.series[0].aggs[1].max, 20);
        assert_eq!((cache.tier_list_hits, cache.tier_list_misses), (0, 2));
        assert!(cache.tier_chunks.is_empty());

        // Create `generation`: first query per tier populates cache, subsequent queries hit it.
        bump_generation(root).unwrap();
        let _ = cached_query(root, &tiers.raw, &["x"], day, day + 3 * 3600, 3600, &mut cache);
        let _ = cached_query(root, &tiers.m1, &["x"], day, day + 86400, 3600, &mut cache);
        assert_eq!((cache.tier_list_hits, cache.tier_list_misses), (0, 4));
        assert_eq!(cache.tier_chunks.len(), 2);

        let _ = cached_query(root, &tiers.raw, &["x"], day, day + 3 * 3600, 3600, &mut cache);
        let _ = cached_query(root, &tiers.m1, &["x"], day, day + 86400, 3600, &mut cache);
        assert_eq!((cache.tier_list_hits, cache.tier_list_misses), (2, 4));

        // Writing a new raw chunk WITHOUT bumping `generation` keeps using the cached list.
        write_raw(&mut s, day + 2 * 3600, 30);
        let r2 = cached_query(root, &tiers.raw, &["x"], day, day + 3 * 3600, 3600, &mut cache);
        assert_eq!(r2.series[0].aggs[2].n, 0, "cached tier list did not re-read dir before generation bump");
        assert_eq!((cache.tier_list_hits, cache.tier_list_misses), (3, 4));

        // Bumping `generation` invalidates the cached tier list and reveals the new chunk.
        bump_generation(root).unwrap();
        let r3 = cached_query(root, &tiers.raw, &["x"], day, day + 3 * 3600, 3600, &mut cache);
        assert_eq!(r3.series[0].aggs[2].max, 30);
        assert_eq!((cache.tier_list_hits, cache.tier_list_misses), (3, 5));

        // `changed()` also invalidates cached tier lists so newly added chunks are discovered.
        write_raw(&mut s, day + 3 * 3600, 40);
        cache.changed(root, &[tier_dir(root, "raw").join(chunk_name(day + 3 * 3600))]);
        assert!(cache.tier_chunks.is_empty());
        let r4 = cached_query(root, &tiers.raw, &["x"], day, day + 4 * 3600, 3600, &mut cache);
        assert_eq!(r4.series[0].aggs[3].max, 40);
        assert_eq!((cache.tier_list_hits, cache.tier_list_misses), (3, 6));
        let _ = cached_query(root, &tiers.raw, &["x"], day, day + 4 * 3600, 3600, &mut cache);
        assert_eq!((cache.tier_list_hits, cache.tier_list_misses), (4, 6));

        // Removing `generation` transitions back to `list_chunks()` fallback cleanly.
        std::fs::remove_file(root.join(GENERATION)).unwrap();
        write_raw(&mut s, day + 4 * 3600, 50);
        let r5 = cached_query(root, &tiers.raw, &["x"], day, day + 5 * 3600, 3600, &mut cache);
        assert_eq!(r5.series[0].aggs[4].max, 50);
        assert_eq!((cache.tier_list_hits, cache.tier_list_misses), (4, 7));
        assert!(cache.tier_chunks.is_empty());

        // Failed directory enumeration (e.g. non-directory blocking `15m`) is NOT cached,
        // so subsequent queries retry and see real chunks once the error clears.
        bump_generation(root).unwrap();
        let m15_path = tier_dir(root, "15m");
        std::fs::write(&m15_path, b"not a dir").unwrap();
        let r6 = cached_query(root, &tiers.m15, &["x"], day, day + 86400, 3600, &mut cache);
        assert_eq!(r6.series[0].aggs[0].n, 0);
        assert!(cache.tier_chunks.iter().all(|(d, _)| d != &m15_path), "failed dir read must not be cached");
        std::fs::remove_file(&m15_path).unwrap();
        rollup_into(&mut s, root, &tiers.m15, day, 1, &[RawSeries { name: "x", scale: 1, vals: &vec![99; 3600] }]).unwrap();
        let r7 = cached_query(root, &tiers.m15, &["x"], day, day + 86400, 3600, &mut cache);
        assert_eq!(r7.series[0].aggs[0].max, 99);
        assert!(cache.tier_chunks.iter().any(|(d, _)| d == &m15_path));
    }

    #[test]
    fn warm_lookup_skips_stat_when_generation_matches_and_falls_back_when_absent() {
        let root = TmpDir::new("qlookup");
        let root = &root.0;
        let m1 = Tiers::default().m1;
        let day: i64 = 1_796_515_200;
        let mut s = Scratch::new();
        let write = |s: &mut Scratch, start: i64, val: i64| {
            let vals = vec![val; 3600];
            rollup_into(s, root, &m1, start, 1, &[RawSeries { name: "x", scale: 1, vals: &vals }]).unwrap();
        };
        write(&mut s, day, 10);
        write(&mut s, day + 86400, 20);

        let mut cache = ChunkCache::new(CACHE_BYTES);
        let q = |cache: &mut ChunkCache| cached_query(root, &m1, &["x"], day, day + 2 * 86400, 86400, cache);

        // Absent `generation`: first query misses and loads both chunks, warm query stats both hits.
        let r0 = q(&mut cache);
        assert_eq!((r0.series[0].aggs[0].max, r0.series[0].aggs[1].max), (10, 20));
        assert_eq!((cache.hits, cache.misses, cache.chunk_stats), (0, 2, 0));

        let r1 = q(&mut cache);
        assert_eq!((r1.series[0].aggs[0].max, r1.series[0].aggs[1].max), (10, 20));
        assert_eq!((cache.hits, cache.misses, cache.chunk_stats), (2, 2, 2));

        // Same-size file modification without `generation` is detected by stat fallback.
        std::thread::sleep(std::time::Duration::from_millis(5));
        write(&mut s, day, 30);
        let r2 = q(&mut cache);
        assert_eq!((r2.series[0].aggs[0].max, r2.series[0].aggs[1].max), (30, 20));
        assert_eq!((cache.hits, cache.misses, cache.chunk_stats), (3, 3, 4));

        // Present `generation`: warm hits skip per-file stat() completely (`chunk_stats` stays 4).
        bump_generation(root).unwrap();
        let r3 = q(&mut cache);
        assert_eq!((r3.series[0].aggs[0].max, r3.series[0].aggs[1].max), (30, 20));
        assert_eq!((cache.hits, cache.misses, cache.chunk_stats), (3, 5, 4));

        for _ in 0..3 {
            let r = q(&mut cache);
            assert_eq!((r.series[0].aggs[0].max, r.series[0].aggs[1].max), (30, 20));
        }
        assert_eq!((cache.hits, cache.misses, cache.chunk_stats), (9, 5, 4));

        // Modifying a chunk without bumping `generation` keeps serving the trusted warm entry
        // (proving no per-file stat() ran) until `generation` bumps.
        std::thread::sleep(std::time::Duration::from_millis(5));
        write(&mut s, day, 40);
        let r4 = q(&mut cache);
        assert_eq!(r4.series[0].aggs[0].max, 30);
        assert_eq!((cache.hits, cache.misses, cache.chunk_stats), (11, 5, 4));

        bump_generation(root).unwrap();
        let r5 = q(&mut cache);
        assert_eq!(r5.series[0].aggs[0].max, 40);
        assert_eq!((cache.hits, cache.misses, cache.chunk_stats), (11, 7, 4));

        // Partial invalidation via `changed()` keeps the untouched chunk warm with 0 per-file stats.
        write(&mut s, day, 50);
        cache.changed(root, &[tier_dir(root, m1.name).join(chunk_name(day))]);
        let r6 = q(&mut cache);
        assert_eq!((r6.series[0].aggs[0].max, r6.series[0].aggs[1].max), (50, 20));
        assert_eq!((cache.hits, cache.misses, cache.chunk_stats), (12, 8, 4));
    }

    #[test]
    fn rollup_into_and_merge_pulled_preserve_order_verbatim_entries_and_duplicates() {
        let root = TmpDir::new("rollmerge");
        let root = &root.0;
        let mut s = Scratch::new();
        let tier = Tiers::default().m1;
        let dir = tier_dir(root, tier.name);
        let day: i64 = 1_796_515_200;
        let mut rng = codec::Rng(17);

        let make_vals = |rng: &mut codec::Rng| -> Vec<i64> { (0..3600).map(|i| if i % 19 == 0 { MISSING } else { rng.range(-500, 5000) }).collect() };
        let v_upd = make_vals(&mut rng);
        let v_keep = make_vals(&mut rng);
        let v_empty_upd = make_vals(&mut rng);
        let v_dup1 = make_vals(&mut rng);
        let v_dup2 = make_vals(&mut rng);
        let v_rescale = make_vals(&mut rng);

        // Initial rollup at hour 0 with mixed series including duplicates.
        let init = [
            RawSeries { name: "upd", scale: 1, vals: &v_upd },
            RawSeries { name: "keep", scale: 10, vals: &v_keep },
            RawSeries { name: "empty_upd", scale: 1, vals: &v_empty_upd },
            RawSeries { name: "dup", scale: 1, vals: &v_dup1 },
            RawSeries { name: "dup", scale: 10, vals: &v_dup2 },
            RawSeries { name: "rescale", scale: 1, vals: &v_rescale },
        ];
        rollup_into(&mut s, root, &tier, day, 1, &init).unwrap();

        let extract = |d: &[u8]| {
            let mut cr = ChunkReader::open(d).unwrap();
            let mut out = Vec::new();
            while let Some(e) = cr.next_entry().unwrap() {
                out.push((e.name.into_owned(), e.scale, e.body.to_vec()));
            }
            out
        };
        let before = extract(&read_chunk(&dir, day).unwrap());

        // Hour 1: updates `upd`, provides all-MISSING for `empty_upd`, omits `keep`,
        // updates both `dup` entries, rescales `rescale` (scale 10 -> chunk scale 1),
        // adds `new_s`, and skips `new_empty`.
        let v_upd2 = make_vals(&mut rng);
        let v_dup1_2 = make_vals(&mut rng);
        let v_dup2_2 = make_vals(&mut rng);
        let v_rescale2 = make_vals(&mut rng);
        let v_new = make_vals(&mut rng);
        let none = vec![MISSING; 3600];
        let hour1 = [
            RawSeries { name: "new_empty", scale: 1, vals: &none },
            RawSeries { name: "dup", scale: 1, vals: &v_dup1_2 },
            RawSeries { name: "empty_upd", scale: 1, vals: &none },
            RawSeries { name: "rescale", scale: 10, vals: &v_rescale2 },
            RawSeries { name: "new_s", scale: 100, vals: &v_new },
            RawSeries { name: "upd", scale: 1, vals: &v_upd2 },
            RawSeries { name: "dup", scale: 10, vals: &v_dup2_2 },
        ];
        rollup_into(&mut s, root, &tier, day + 3600, 1, &hour1).unwrap();
        let raw_after = read_chunk(&dir, day).unwrap();
        let after = extract(&raw_after);

        assert_eq!(after.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["upd", "keep", "empty_upd", "dup", "dup", "rescale", "new_s"]);
        assert_eq!(after[1], before[1], "absent series copied verbatim");
        assert_eq!(after[2], before[2], "all-MISSING series copied verbatim");
        assert_eq!(after[5].1, 1, "existing scale preserved on rescale");
        assert_eq!(after[6].1, 100, "new series keeps its scale");

        // Verify exact bucket values for updated + rescaled + duplicate + new series.
        let mut q = QueryResult::new(&["upd", "keep", "empty_upd", "rescale", "new_s"], day, day + 7200, 60, tier.name);
        query_files(root, &tier, &mut q);
        assert_eq!(q.find("upd").unwrap().aggs[60].n, 56);
        assert_eq!(q.find("keep").unwrap().aggs[0].n, 56);
        assert_eq!(q.find("empty_upd").unwrap().aggs[60].n, 0);
        assert_eq!(q.find("rescale").unwrap().aggs[60].n, 56);
        assert_eq!(q.find("new_s").unwrap().aggs[60].n, 56);

        // Verify byte-for-byte equivalence with full decode + re-encode.
        let mut w = ChunkWriter::new(Kind::Rollup, day, tier.interval, tier.slots());
        let mut cr = ChunkReader::open(&raw_after).unwrap();
        let mut cols = Cols::new(tier.slots() as usize);
        while let Some(e) = cr.next_entry().unwrap() {
            decode_entry(&e, &mut cols.buf, cols.slots, &mut Vec::new()).unwrap();
            w.add_series(&mut s, &e.name, e.scale, &cols.refs()).unwrap();
        }
        assert_eq!(w.finish(), raw_after);

        // `merge_pulled`: empty chunk + empty pulled writes nothing.
        let mroot = TmpDir::new("mpull");
        let mroot = &mroot.0;
        let mdir = tier_dir(mroot, tier.name);
        let empty_b = [bedside_proto::Bucket { n: 0, min: 0, avg: 0, max: 0 }; 10];
        merge_pulled(&mut s, mroot, &tier, day, &[Pulled { name: "noop", scale: 1, first: 0, b: &empty_b, secs: &[] }]).unwrap();
        assert!(!mdir.join(chunk_name(day)).exists());

        // `merge_pulled` with large N (200 series) + mixed existing/unchanged/new/rescaled/duplicate.
        let b_data = |base: i32| -> Vec<bedside_proto::Bucket> {
            (0..5).map(|k| bedside_proto::Bucket { n: 60, min: base + k, avg: base + k + 1, max: base + k + 2 }).collect()
        };
        let names: Vec<String> = (0..200).map(|i| format!("s{i:03}")).collect();
        let b_vecs: Vec<Vec<bedside_proto::Bucket>> = (0..200).map(|i| b_data(i * 10)).collect();
        let initial_pull: Vec<Pulled> = names.iter().zip(&b_vecs).map(|(n, b)| Pulled { name: n, scale: 1, first: 0, b, secs: &[] }).collect();
        merge_pulled(&mut s, mroot, &tier, day, &initial_pull).unwrap();
        let pull_before = extract(&read_chunk(&mdir, day).unwrap());
        assert_eq!(pull_before.len(), 200);

        let b_upd = b_data(9000);
        let b_new = b_data(777);
        let b_rescale = b_data(500);
        let second_pull = [
            Pulled { name: "s000", scale: 1, first: 5, b: &b_upd, secs: &[] },
            Pulled { name: "s050", scale: 1, first: 5, b: &empty_b, secs: &[] },
            Pulled { name: "s199", scale: 10, first: 10, b: &b_rescale, secs: &[] },
            Pulled { name: "brand_new", scale: 10, first: 2, b: &b_new, secs: &[] },
            Pulled { name: "brand_new_empty", scale: 1, first: 0, b: &empty_b, secs: &[] },
        ];
        merge_pulled(&mut s, mroot, &tier, day, &second_pull).unwrap();
        let raw_pull_after = read_chunk(&mdir, day).unwrap();
        let pull_after = extract(&raw_pull_after);
        assert_eq!(pull_after.len(), 201);
        assert_ne!(pull_after[0], pull_before[0], "s000 updated");
        for i in 1..199 {
            assert_eq!(pull_after[i], pull_before[i], "unchanged series {i} copied verbatim");
        }
        assert_ne!(pull_after[199], pull_before[199], "s199 updated");
        assert_eq!(pull_after[199].1, 1, "s199 keeps existing scale");
        assert_eq!(pull_after[200].0, "brand_new");
        assert_eq!(pull_after[200].1, 10);

        // Unchanged bucket slots on `s000` keep initial data while slot 5 takes new data.
        let mut pq = QueryResult::new(&["s000", "s199", "brand_new"], day, day + 86400, 60, tier.name);
        query_files(mroot, &tier, &mut pq);
        assert_eq!(pq.find("s000").unwrap().aggs[0].min, 0);
        assert_eq!(pq.find("s000").unwrap().aggs[5].min, 9000);
        assert_eq!(pq.find("s199").unwrap().aggs[10].min, 50);
        assert_eq!(pq.find("brand_new").unwrap().aggs[2].min, 777);
    }

    /// ST-5: a gap of a week or more is believed once a day's worth of hours
    /// is stored after it; a long power-off expires old data all the same.
    #[test]
    fn a_clock_far_ahead_is_not_trusted_at_once() {
        let (h, day) = (3600i64, 86400i64);
        let t0: i64 = 1_796_515_200;
        let mut hours: Vec<i64> = (0..100).map(|i| t0 + i * h).collect();
        let end = t0 + 100 * h;
        assert_eq!(trusted_now(&hours, end + 10), end + 10);
        assert_eq!(trusted_now(&hours, end + 6 * day), end + 6 * day, "a few days off");
        assert_eq!(trusted_now(&[], end), end);
        let late = end + 31 * day;
        assert_eq!(trusted_now(&hours, late), end);
        hours.extend((0..23).map(|i| late + i * h));
        assert_eq!(trusted_now(&hours, late + 23 * h), end);
        // a second jump before the first one is believed
        assert_eq!(trusted_now(&hours, late + 90 * day), end);
        // the clock is put right again: hours ahead of it do not count
        assert_eq!(trusted_now(&hours, end + 10), end + 10);
        hours.push(late + 23 * h);
        assert_eq!(trusted_now(&hours, late + 24 * h), late + 24 * h, "a day stored at the new time");
        // a machine used for an hour every ten days still expires old data
        let rare: Vec<i64> = (0..60).map(|i| t0 + i * 10 * day).collect();
        assert_eq!(trusted_now(&rare, t0 + 600 * day), t0 + 36 * 10 * day + h);
    }

    /// ST-9: what was moved aside goes with its tier's retention, and
    /// unfinished writes after a day.
    #[test]
    fn retention_takes_stray_files_too() {
        let root = TmpDir::new("stray");
        let tier = Tiers::default().raw;
        let dir = tier_dir(&root.0, "raw");
        sys::mkdirp(&dir).unwrap();
        let now: i64 = 1_796_515_200;
        let old = now - 31 * 86400;
        for n in [format!("{old}.vch.bad"), format!("{now}.vch.bad"), ".tmp-1.vch".into(), ".tmp-2.vch".into(), "notes".into()] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let f = std::fs::OpenOptions::new().write(true).open(dir.join(".tmp-1.vch")).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86400)).unwrap();
        drop(f);
        apply_retention(&root.0, &tier, now);
        let mut left = sys::list_dir(&dir);
        left.sort();
        assert_eq!(left, [".tmp-2.vch".to_string(), format!("{now}.vch.bad"), "notes".into()]);
    }

    /// RPT-8: the covered time of a bucket follows the interval its samples
    /// were taken at, in every tier.
    #[test]
    fn buckets_know_the_seconds_they_cover() {
        let root = TmpDir::new("covered");
        let root = &root.0;
        let mut s = Scratch::new();
        let tiers = Tiers::default();
        sys::mkdirp(tier_dir(root, "raw")).unwrap();
        let day: i64 = 1_796_515_200;
        // eight hours each at 1 s, 2 s and 300 s, then half an hour at 1 s
        for hr in 0..25i64 {
            let iv: u32 = match hr {
                0..8 | 24 => 1,
                8..16 => 2,
                _ => 300,
            };
            let vals: Vec<i64> = (0..3600 / iv).map(|i| if hr == 24 && i >= 1800 { MISSING } else { 5 }).collect();
            let h = Hour { start: day + hr * 3600, interval: iv, series: vec![OwnedSeries { name: "cpu".into(), scale: 1, vals }] };
            std::fs::write(tier_dir(root, "raw").join(chunk_name(h.start)), h.encode(&mut s).unwrap()).unwrap();
            let raws = [RawSeries { name: "cpu", scale: 1, vals: &h.series[0].vals }];
            for t in tiers.rollups() {
                rollup_into(&mut s, root, &t, h.start, iv, &raws).unwrap();
            }
        }
        for t in tiers.all() {
            let mut res = QueryResult::new(&["cpu"], day, day + 25 * 3600, 3600, t.name);
            query_files(root, &t, &mut res);
            let secs: Vec<i64> = res.series[0].aggs.iter().map(|a| a.secs).collect();
            for (h, want) in [(0, 3600), (3, 3600), (12, 3600), (20, 3600), (24, 1800)] {
                assert_eq!(secs[h], want, "{} hour {h}: {secs:?}", t.name);
            }
        }
    }

    /// ST-11: names come from the chunks of the range, whatever is live.
    #[test]
    fn names_of_a_range_include_series_since_gone() {
        let root = TmpDir::new("names");
        let root = &root.0;
        let mut s = Scratch::new();
        let tiers = Tiers::default();
        let day: i64 = 1_796_515_200;
        let now = day + 100 * 86400;
        let v = vec![1i64; 3600];
        for (start, name) in [(day, "d.old.u"), (day, "tok.cost"), (now - 7200, "cpu")] {
            for t in tiers.rollups() {
                rollup_into(&mut s, root, &t, start, 1, &[RawSeries { name, scale: 1, vals: &v }]).unwrap();
            }
        }
        let held = held_tiers(root, &tiers, now);
        let names = |a: i64, b: i64| names_in(root, &held, a, b, now, std::iter::empty());
        assert_eq!(names(day, now), ["d.old.u", "cpu"]);
        assert_eq!(names(day, day + 86400), ["d.old.u"]);
        assert_eq!(names(now - 86400, now), ["cpu"], "raw has no files: 1m");
    }

    /// Covered seconds persist in rollups: sparse buckets and adjacent hours
    /// with different sampling intervals stay exact across tiers, and legacy
    /// 4-column rollups still read and upgrade on merge.
    #[test]
    fn rollup_persists_covered_seconds_and_reads_legacy_4_col_chunks() {
        let root = TmpDir::new("rollup-secs");
        let root = &root.0;
        let mut s = Scratch::new();
        let tiers = Tiers::default();
        let day: i64 = 1_796_515_200;

        // 5 1-second samples alone in a 1m bucket -> 5 covered seconds in 1m and 15m
        let mut sparse = vec![MISSING; 3600];
        for v in &mut sparse[..5] {
            *v = 42;
        }
        for t in tiers.rollups() {
            rollup_into(&mut s, root, &t, day, 1, &[RawSeries { name: "cpu", scale: 1, vals: &sparse }]).unwrap();
        }
        // Adjacent hours at 1 s and 2 s in the same 15m chunk (day + 3600 and day + 7200)
        let hr1 = vec![10i64; 3600];
        let mut hr2 = vec![20i64; 1800];
        hr2[1500..].fill(MISSING); // 3000 covered seconds in hour 2
        for (start, iv, vals) in [(day + 3600, 1u32, &hr1), (day + 7200, 2u32, &hr2)] {
            for t in tiers.rollups() {
                rollup_into(&mut s, root, &t, start, iv, &[RawSeries { name: "cpu", scale: 1, vals }]).unwrap();
            }
        }
        for t in tiers.rollups() {
            let mut q = QueryResult::new(&["cpu"], day, day + 3 * 3600, 3600, t.name);
            query_files(root, &t, &mut q);
            let secs: Vec<i64> = q.series[0].aggs.iter().map(|a| a.secs).collect();
            assert_eq!(secs, [5, 3600, 3000], "{} tier", t.name);
        }

        // Legacy 4-column rollup chunk: reads via SampleSecs fallback and
        // upgrades updated series to 5 columns while keeping untouched ones
        // verbatim.
        let leg_root = TmpDir::new("rollup-legacy");
        let leg_root = &leg_root.0;
        let m1_dir = tier_dir(leg_root, tiers.m1.name);
        sys::mkdirp(&m1_dir).unwrap();
        let slots = tiers.m1.slots() as usize;
        let mut leg_cols = vec![MISSING; 4 * slots];
        for b in 0..60 {
            leg_cols[COL_N * slots + b] = 60;
            leg_cols[COL_MIN * slots + b] = 10;
            leg_cols[COL_AVG * slots + b] = 10;
            leg_cols[COL_MAX * slots + b] = 10;
        }
        // Build a 4-column ChunkWriter manually (like an older bedside release).
        let mut lw = ChunkWriter { out: Vec::new(), body: Vec::new(), nseries: 0, ncols: 4 };
        lw.out.extend_from_slice(MAGIC);
        lw.out.u16le(VERSION);
        lw.out.push(Kind::Rollup as u8);
        lw.out.push(0);
        lw.out.i64le(day);
        lw.out.u32le(tiers.m1.interval);
        lw.out.u32le(slots as u32);
        lw.out.u32le(0);
        let refs: Vec<&[i64]> = leg_cols.chunks(slots).collect();
        lw.add_series(&mut s, "upd", 1, &refs).unwrap();
        lw.add_series(&mut s, "keep", 1, &refs).unwrap();
        sys::write_atomic(&m1_dir, &chunk_name(day), &lw.finish()).unwrap();

        let mut lq = QueryResult::new(&["upd", "keep"], day, day + 3600, 3600, tiers.m1.name);
        query_files(leg_root, &tiers.m1, &mut lq);
        assert_eq!(lq.find("upd").unwrap().aggs[0].secs, 3600);
        assert_eq!(lq.find("keep").unwrap().aggs[0].secs, 3600);

        // Merge an hour at 2 s for "upd" only; "upd" upgrades to 5 columns
        // while "keep" stays 4-column verbatim, and both report exact secs.
        let upd2 = vec![50i64; 1800];
        rollup_into(&mut s, leg_root, &tiers.m1, day + 3600, 2, &[RawSeries { name: "upd", scale: 1, vals: &upd2 }]).unwrap();
        let raw_leg = read_chunk(&m1_dir, day).unwrap();
        let mut cr = ChunkReader::open(&raw_leg).unwrap();
        let e0 = cr.next_entry().unwrap().unwrap();
        let e1 = cr.next_entry().unwrap().unwrap();
        assert_eq!((e0.name.as_ref(), e0.ncols, e1.name.as_ref(), e1.ncols), ("upd", 5, "keep", 4));
        let mut lq2 = QueryResult::new(&["upd", "keep"], day, day + 7200, 3600, tiers.m1.name);
        query_files(leg_root, &tiers.m1, &mut lq2);
        assert_eq!(lq2.find("upd").unwrap().aggs.iter().map(|a| a.secs).collect::<Vec<_>>(), [3600, 3600]);
        assert_eq!(lq2.find("keep").unwrap().aggs.iter().map(|a| a.secs).collect::<Vec<_>>(), [3600, 0]);

        // merge_pulled with explicit secs persists exact covered seconds
        let mroot = TmpDir::new("pull-secs");
        let mroot = &mroot.0;
        let b = [bedside_proto::Bucket { n: 5, min: 10, avg: 10, max: 10 }];
        merge_pulled(&mut s, mroot, &tiers.m1, day, &[Pulled { name: "cpu", scale: 1, first: 0, b: &b, secs: &[5] }]).unwrap();
        let mut pq = QueryResult::new(&["cpu"], day, day + 60, 60, tiers.m1.name);
        query_files(mroot, &tiers.m1, &mut pq);
        assert_eq!(pq.series[0].aggs[0].secs, 5);
    }
}
