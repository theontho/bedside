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
pub const ROLLUP_COLS: usize = 5;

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
    let need = e.ncols.checked_mul(slots).ok_or(Corrupt)?;
    if slots == 0 || cols.len() < need {
        return Err(Corrupt);
    }
    let mut r = Reader::new(e.body);
    for col in cols[..need].chunks_mut(slots) {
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

fn format_chunk_name(buf: &mut [u8; 28], start: i64) -> &str {
    use std::io::Write;
    let mut cur = std::io::Cursor::new(&mut buf[..]);
    let _ = write!(cur, "{start}.vch");
    let n = cur.position() as usize;
    std::str::from_utf8(&buf[..n]).expect("ascii chunk name")
}

pub(crate) fn chunk_path_into(dir: &Path, start: i64, out: &mut PathBuf) {
    out.clear();
    out.push(dir);
    let mut nb = [0u8; 28];
    out.push(format_chunk_name(&mut nb, start));
}

/// Read a chunk at `path` into a reusable buffer (failing if > 256 MiB).
pub(crate) fn read_chunk_path_into(path: &Path, buf: &mut Vec<u8>) -> io::Result<()> {
    read_chunk_path_stamped(path, buf).map(|_| ())
}

/// Read a chunk at `path` into a reusable buffer (failing if > 256 MiB),
/// returning its file stamp from the open handle (`fstat`).
fn read_chunk_path_stamped(path: &Path, buf: &mut Vec<u8>) -> io::Result<FileStamp> {
    use std::io::Read;
    const MAX: usize = 256 << 20;
    let mut f = std::fs::File::open(path)?;
    let m = f.metadata()?;
    if m.is_file() && m.len() > MAX as u64 {
        return Err(io::Error::other("file too large"));
    }
    let stamp = FileStamp::of(&m);
    buf.clear();
    // +32 keeps spare capacity >= default_read_to_end's 32-byte probe
    // threshold after reading the whole file, avoiding a trailing realloc.
    let want = (m.len() as usize).min(MAX).saturating_add(32);
    if buf.capacity() < want {
        buf.reserve(want - buf.len());
    }
    let n = (&mut f).take(MAX as u64 + 1).read_to_end(buf)?;
    if n > MAX {
        return Err(io::Error::other("file too large"));
    }
    Ok(stamp)
}

/// Read a chunk into a reusable buffer (failing if > 256 MiB).
pub(crate) fn read_chunk_into(dir: &Path, start: i64, buf: &mut Vec<u8>) -> io::Result<()> {
    let mut path = PathBuf::with_capacity(dir.as_os_str().len() + 32);
    chunk_path_into(dir, start, &mut path);
    read_chunk_path_into(&path, buf)
}

/// Move an unreadable chunk aside (name.bad) instead of overwriting it.
pub fn preserve_corrupt(dir: &Path, start: i64) {
    let _ = std::fs::rename(dir.join(chunk_name(start)), dir.join(format!("{start}.vch.bad")));
}

mod cache;
mod fold;
mod query;
mod rebuild;
mod rollup;

pub use cache::*;
#[cfg(feature = "storage")]
pub(crate) use fold::fold_raw_i32;
use fold::*;
pub(crate) use fold::{SlotWindow, slot_window};
pub use query::*;
pub use rebuild::rebuild_rollup;
pub use rollup::*;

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

/// Cached counterpart of [`names_in`] backed by `cache`'s per-chunk name
/// catalog and tier chunk list. Returns the exact same names in the exact same
/// order as [`names_in`], with zero disk I/O on warm hits.
#[allow(clippy::too_many_arguments)]
pub fn names_in_cached<'a>(
    root: &Path,
    tiers: &Tiers,
    start: i64,
    end: i64,
    now: i64,
    more: impl Iterator<Item = &'a [u8]>,
    cache: &mut ChunkCache,
    scratch: &mut QueryScratch,
) -> Vec<String> {
    cache.begin(root);
    let now_ns = sys::mono_ns();
    let span = end.saturating_sub(start);
    let fits = |t: &Tier| span <= 64 * t.chunk_secs as i64 && start >= now.saturating_sub(t.retention);
    let mut list: Vec<String> = Vec::new();
    let mut seen_ids: Vec<bool> = Vec::new();
    let mut seen_lists: std::collections::HashSet<usize, sys::FastBuildHasher> = Default::default();
    // Hold strong `Arc<NameList>` clones for every pointer in `seen_lists` so
    // `enforce_catalog_cap` cannot free and reuse an `Arc` address mid-loop (ABA).
    let mut kept_lists: Vec<std::sync::Arc<cache::NameList>> = Vec::new();
    let mut names_epoch = cache.names.epoch();
    let mut seen_names: Option<std::collections::HashSet<String, sys::FastBuildHasher>> = None;
    for tier in [tiers.raw, tiers.m1].into_iter().filter(fits).chain([tiers.m15]) {
        let dir = tier_dir(root, tier.name);
        let dir_id = cache.dir_id(&dir);
        let chunks = cache.tier_chunks(&dir);
        let chunk_secs = tier.chunk_secs as i64;
        let first = chunks.partition_point(|&s| s.saturating_add(chunk_secs) <= start);
        let mut found_in_tier = false;
        for &s in &chunks[first..] {
            if s >= end {
                break;
            }
            let Some(nl) = cache.chunk_names(&dir, dir_id, s, now_ns, &mut scratch.path_buf, &mut scratch.file_buf) else { continue };
            if cache.names.epoch() != names_epoch {
                // `enforce_catalog_cap` reset `cache.names` mid-scan: fall back
                // to string-based deduplication seeded from `list` so we never
                // conflate old and new `sid`s.
                names_epoch = cache.names.epoch();
                seen_lists.clear();
                kept_lists.clear();
                seen_ids.clear();
                seen_names.get_or_insert_with(|| list.iter().cloned().collect());
            }
            let ptr = std::sync::Arc::as_ptr(&nl) as usize;
            if !seen_lists.insert(ptr) {
                continue;
            }
            if seen_ids.len() < cache.names.len() {
                seen_ids.resize(cache.names.len(), false);
            }
            for &sid in &nl.ordered {
                let idx = sid as usize;
                if !seen_ids[idx] {
                    seen_ids[idx] = true;
                    found_in_tier = true;
                    let name = cache.names.name(sid);
                    if !crate::series::removed(name) {
                        if let Some(have) = seen_names.as_mut() {
                            if !have.contains(name) {
                                let owned = name.to_string();
                                have.insert(owned.clone());
                                list.push(owned);
                            }
                        } else {
                            list.push(name.to_string());
                        }
                    }
                }
            }
            kept_lists.push(nl);
        }
        if found_in_tier {
            break;
        }
    }
    for d in more {
        let Ok(mut cr) = ChunkReader::open(d) else { continue };
        let have = seen_names.get_or_insert_with(|| list.iter().cloned().collect());
        while let Ok(Some(e)) = cr.next_entry() {
            if !crate::series::removed(&e.name) && !have.contains(e.name.as_ref()) {
                let owned = e.name.into_owned();
                have.insert(owned.clone());
                list.push(owned);
            }
        }
    }
    list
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
        // COR-082: undersized buffer, zero slots, and ncols*slots overflow return Err(Corrupt).
        assert!(decode_entry(&e1, &mut out[..3599], 3600, &mut u).is_err());
        assert!(decode_entry(&e1, &mut out, 0, &mut u).is_err());
        let big = Entry { name: std::borrow::Cow::Borrowed("x"), scale: 1, ncols: usize::MAX, body: &[] };
        assert!(decode_entry(&big, &mut out, 2, &mut u).is_err());
        // COR-085: CRC-valid chunk with huge interval must not OOM in hours_with_data.
        let mut huge = ChunkWriter::new(Kind::Raw, 1_700_000_000, u32::MAX, 100);
        huge.add_series(&mut s, "cpu", 10, &[&vec![1i64; 100]]).unwrap();
        assert!(hours_with_data(&huge.finish()).is_empty());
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
        // the query reads it like any other, and the cache only keeps and
        // charges for the one parsed series (not the 4096 claimed)
        let raw = Tiers::default().raw;
        let mut cache = ChunkCache::new(CACHE_BYTES);
        let got = cached_query(&root.0, &raw, &["x"], day, day + 3600, 3600, &mut cache);
        assert_same(&got, &uncached_query(&root.0, &raw, &["x"], day, day + 3600, 3600), "claimed");
        assert_eq!(got.series[0].aggs[0].n, 3600);
        let did = cache.find_dir_id(&dir).unwrap();
        let c = &cache.chunks[&(did, day)];
        assert_eq!(c.names.ordered.len(), 1);
        assert_eq!(cache.bytes(), CHUNK_META_OVERHEAD + SERIES_OVERHEAD + 3600 * 4);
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

        let mut cache = ChunkCache::new(CACHE_BYTES);
        fn series_decoded<'a>(cache: &'a ChunkCache, dir: &Path, start: i64, name: &str) -> &'a Decoded {
            let did = cache.find_dir_id(dir).unwrap();
            let sid = cache.names.get(name).unwrap();
            &cache.chunks[&(did, start)].series[&sid].vals.slice()[0].vals
        }

        // Query only the compact series first: cache grows by meta + entry overhead + slots * 4
        for round in 0..2 {
            let got = cached_query(root, &tiers.raw, &["compact"], day, day + 3600, 60, &mut cache);
            let want = uncached_query(root, &tiers.raw, &["compact"], day, day + 3600, 60);
            assert_same(&got, &want, &format!("compact raw round {round}"));
            assert_eq!(got.series[0].aggs[0].n, 3);
            assert_eq!(got.series[0].aggs[0].min, i32::MIN as i64 + 1);
            assert_eq!(got.series[0].aggs[0].max, i32::MAX as i64);
        }
        assert_eq!(cache.bytes(), CHUNK_META_OVERHEAD + SERIES_OVERHEAD + slots * 4);
        assert!(matches!(series_decoded(&cache, &raw_dir, day, "compact"), Decoded::I32(_)));

        // Query the i32::MIN series: falls back to I64, cache grows by entry overhead + slots * 8
        for round in 0..2 {
            let got = cached_query(root, &tiers.raw, &["min32"], day, day + 3600, 1, &mut cache);
            let want = uncached_query(root, &tiers.raw, &["min32"], day, day + 3600, 1);
            assert_same(&got, &want, &format!("min32 raw round {round}"));
            assert_eq!(got.series[0].aggs[0].n, 1);
            assert_eq!(got.series[0].aggs[0].min, i32::MIN as i64);
            assert_eq!(got.series[0].aggs[0].max, i32::MIN as i64);
        }
        assert_eq!(cache.bytes(), CHUNK_META_OVERHEAD + 2 * SERIES_OVERHEAD + slots * 4 + slots * 8);
        assert!(matches!(series_decoded(&cache, &raw_dir, day, "min32"), Decoded::I64(_)));

        // Query the i32::MAX + 1 series: falls back to I64, cache grows by entry overhead + slots * 8
        for round in 0..2 {
            let got = cached_query(root, &tiers.raw, &["wide"], day, day + 3600, 7, &mut cache);
            let want = uncached_query(root, &tiers.raw, &["wide"], day, day + 3600, 7);
            assert_same(&got, &want, &format!("wide raw round {round}"));
            assert_eq!(got.series[0].aggs[0].n, 2);
            assert_eq!(got.series[0].aggs[0].max, i32::MAX as i64 + 1);
        }
        assert_eq!(cache.bytes(), CHUNK_META_OVERHEAD + 3 * SERIES_OVERHEAD + slots * 4 + slots * 8 + slots * 8);
        assert!(matches!(series_decoded(&cache, &raw_dir, day, "wide"), Decoded::I64(_)));

        // Rollup tier: both I32 and I64 series match uncached across cached hits
        let mut rcache = ChunkCache::new(CACHE_BYTES);
        for round in 0..2 {
            let got = cached_query(root, &tiers.m1, &["compact", "min32", "wide"], day, day + 86400, 3600, &mut rcache);
            let want = uncached_query(root, &tiers.m1, &["compact", "min32", "wide"], day, day + 86400, 3600);
            assert_same(&got, &want, &format!("rollup round {round}"));
        }
        let m1_dir = tier_dir(root, "1m");
        assert!(matches!(series_decoded(&rcache, &m1_dir, day, "compact"), Decoded::I32(_)));
        assert!(matches!(series_decoded(&rcache, &m1_dir, day, "min32"), Decoded::I64(_)));
        assert!(matches!(series_decoded(&rcache, &m1_dir, day, "wide"), Decoded::I64(_)));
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
        let raw_dir = tier_dir(root, "raw");
        let did = cache.find_dir_id(&raw_dir).unwrap();
        let k0 = (did, day);
        let k1 = (did, day + 3600);
        assert_eq!(cache.chunks.len(), 2);
        let chunk_bytes = |cache: &ChunkCache, k: ChunkKey| -> usize {
            let c = &cache.chunks[&k];
            c.meta_bytes + c.series.values().map(|s| s.bytes).sum::<usize>()
        };
        let b0 = chunk_bytes(&cache, k0);
        let b1 = chunk_bytes(&cache, k1);
        assert_eq!(cache.bytes(), b0 + b1);

        // Anchor timestamps deterministically: k0 idle for 6 min, k1 idle for 2 min
        let now = 1_000_000_000_000u64;
        for (k, age_min) in [(k0, 6u64), (k1, 2u64)] {
            let ts = now - age_min * 60 * 1_000_000_000;
            let c = cache.chunks.get_mut(&k).unwrap();
            c.last_used_ns = ts;
            for s in c.series.values_mut() {
                s.last_used_ns = ts;
            }
        }

        let freed = cache.evict_idle(now, CACHE_IDLE_TTL_NS);
        assert_eq!(freed, b0);
        assert_eq!(cache.bytes(), b1);
        assert!(!cache.chunks.contains_key(&k0));
        assert!(cache.chunks.contains_key(&k1));

        // A cache hit refreshes last_used_ns to current monotonic time
        let before_hit = sys::mono_ns();
        let _ = cached_query(root, &raw, &["a"], day + 3600, day + 2 * 3600, 60, &mut cache);
        assert!(cache.chunks[&k1].last_used_ns >= before_hit);
        assert_eq!(cache.evict_idle(sys::mono_ns(), CACHE_IDLE_TTL_NS), 0);
        assert_eq!(cache.bytes(), b1);

        // Advancing past TTL evicts the remaining chunk, resets bytes to 0, and shrinks map
        let future = cache.chunks[&k1].last_used_ns + CACHE_IDLE_TTL_NS;
        let freed2 = cache.evict_idle(future, CACHE_IDLE_TTL_NS);
        assert_eq!(freed2, b1);
        assert_eq!(cache.bytes(), 0);
        assert!(cache.chunks.is_empty());
        assert_eq!(cache.chunks.capacity(), 0);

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
        let raw_dir = tier_dir(root, "raw");
        let has_chunk = |cache: &ChunkCache, h: i64| -> bool {
            let Some(did) = cache.find_dir_id(&raw_dir) else { return false };
            cache.chunks.get(&(did, day + h * 3600)).is_some_and(|c| !c.series.is_empty())
        };

        // Load hour 0, then hour 1
        let _ = cached_query(root, &raw, &["a"], day, day + 3600, 60, &mut cache);
        let _ = cached_query(root, &raw, &["a"], day + 3600, day + 2 * 3600, 60, &mut cache);
        assert!(has_chunk(&cache, 0) && has_chunk(&cache, 1));
        assert!(cache.bytes() <= cap);

        // Touch hour 0 again so hour 1 becomes least recently used
        let _ = cached_query(root, &raw, &["a"], day, day + 3600, 60, &mut cache);

        // Loading hour 2 must evict hour 1 (LRU), keeping hour 0 and hour 2
        let _ = cached_query(root, &raw, &["a"], day + 2 * 3600, day + 3 * 3600, 60, &mut cache);
        assert!(cache.bytes() <= cap, "{} > {cap}", cache.bytes());
        assert!(has_chunk(&cache, 0), "recently touched chunk 0 should stay");
        assert!(!has_chunk(&cache, 1), "least recently used chunk 1 should be evicted");
        assert!(has_chunk(&cache, 2), "newly read chunk 2 should be cached");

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

    #[test]
    fn hours_with_data_col0_early_exit_and_bounds() {
        let mut s = Scratch::new();
        let day: i64 = 1_796_515_200;
        let slots = 1440usize;
        let zeros = vec![0i64; slots];
        let ones = vec![1i64; slots];

        // Rollup chunk: series 0 covers hours {2, 5}, series 1 covers {0, 2, 10},
        // series 2 has n=0 everywhere (must NOT count as present in Rollup).
        let mut n0 = vec![MISSING; slots];
        n0[2 * 60 + 5] = 60;
        n0[5 * 60 + 59] = 1;
        let mut n1 = vec![MISSING; slots];
        n1[0] = 60;
        n1[2 * 60] = 60;
        n1[10 * 60 + 30] = 5;
        let mut w = ChunkWriter::new(Kind::Rollup, day, 60, slots as u32);
        w.add_series(&mut s, "s0", 1, &[&n0, &ones, &ones, &ones, &ones]).unwrap();
        w.add_series(&mut s, "s1", 1, &[&n1, &ones, &ones, &ones, &ones]).unwrap();
        w.add_series(&mut s, "s2", 1, &[&zeros, &ones, &ones, &ones, &ones]).unwrap();
        let chunk = w.finish();

        // Full scan returns sorted hours across all series.
        assert_eq!(hours_with_data(&chunk), vec![day, day + 2 * 3600, day + 5 * 3600, day + 10 * 3600]);

        // max_hour cap and pre-populated hours set skip already-covered/future hours.
        let mut set = std::collections::BTreeSet::new();
        hours_with_data_into(&chunk, day - 1, &mut set);
        assert!(set.is_empty());
        hours_with_data_into(&chunk, day, &mut set);
        assert_eq!(set.iter().copied().collect::<Vec<_>>(), vec![day]);
        hours_with_data_into(&chunk, day + 5 * 3600 - 1, &mut set);
        assert_eq!(set.iter().copied().collect::<Vec<_>>(), vec![day, day + 2 * 3600]);
        hours_with_data_into(&chunk, day + 5 * 3600, &mut set);
        assert_eq!(set.iter().copied().collect::<Vec<_>>(), vec![day, day + 2 * 3600, day + 5 * 3600]);

        // Dense rollup chunk: series 0 covers all 24h -> early exit still returns all 24h.
        let mut dw = ChunkWriter::new(Kind::Rollup, day, 60, slots as u32);
        dw.add_series(&mut s, "dense", 1, &[&ones, &ones, &ones, &ones, &ones]).unwrap();
        dw.add_series(&mut s, "extra", 1, &[&zeros, &ones, &ones, &ones, &ones]).unwrap();
        let dense = dw.finish();
        let want24: Vec<i64> = (0..24).map(|h| day + h * 3600).collect();
        assert_eq!(hours_with_data(&dense), want24);

        // Raw chunk: value 0 counts as present (only MISSING is absent).
        let mut rw = ChunkWriter::new(Kind::Raw, day, 1, 3600);
        let mut raw_v = vec![MISSING; 3600];
        raw_v[1234] = 0;
        rw.add_series(&mut s, "cpu", 10, &[&raw_v]).unwrap();
        assert_eq!(hours_with_data(&rw.finish()), vec![day]);

        // Non-dividing interval (iv=7, slots=515 => secs=3605, bucket 1 has 0 slots)
        // and interval > 1h (iv=7200, slots=2 => buckets 0 and 2 only).
        let mut nw = ChunkWriter::new(Kind::Raw, day, 7, 515);
        nw.add_series(&mut s, "x", 1, &[&vec![1i64; 515]]).unwrap();
        assert_eq!(hours_with_data(&nw.finish()), vec![day]);
        let mut bw = ChunkWriter::new(Kind::Raw, day, 7200, 2);
        bw.add_series(&mut s, "x", 1, &[&[1i64, 1]]).unwrap();
        assert_eq!(hours_with_data(&bw.finish()), vec![day, day + 2 * 3600]);

        // Corrupt bytes return empty.
        assert!(hours_with_data(b"not a chunk").is_empty());
    }

    #[test]
    fn per_series_cache_avoids_whole_file_cliff_negative_caches_absent_and_handles_wide_overflow() {
        let root = TmpDir::new("qperseries");
        let root = &root.0;
        let tiers = Tiers::default();
        let raw_dir = tier_dir(root, "raw");
        sys::mkdirp(&raw_dir).unwrap();
        let day: i64 = 1_796_515_200;
        let mut s = Scratch::new();
        let mut rng = codec::Rng(42);
        // 4 raw chunks with 40 series each (~200 KiB total compressed on disk).
        // Under a 100 KiB cap, whole-file caching could hold at most ~1 chunk
        // and would thrash on every repeat query; per-series caching holds 1
        // series across all 4 chunks in ~59 KiB (< 100 KiB) with 100% warm hits!
        let series_names: Vec<String> = (0..40).map(|i| format!("s{i:02}")).collect();
        let mut total_disk_bytes = 0usize;
        let mut one_chunk_bytes = 0usize;
        for h in 0..4i64 {
            let start = day + h * 3600;
            let mut w = ChunkWriter::new(Kind::Raw, start, 1, 3600);
            for (si, nm) in series_names.iter().enumerate() {
                let vals: Vec<i64> = (0..3600).map(|k| rng.range(0, 64) + (si as i64) * 100 + (k % 32)).collect();
                w.add_series(&mut s, nm, 1, &[&vals]).unwrap();
            }
            let data = w.finish();
            one_chunk_bytes = one_chunk_bytes.max(data.len());
            total_disk_bytes += data.len();
            sys::write_atomic(&raw_dir, &chunk_name(start), &data).unwrap();
        }
        bump_generation(root).unwrap();

        let cap = 100_000usize;
        assert!(total_disk_bytes > cap * 2, "disk bytes {total_disk_bytes} should greatly exceed cap {cap}");
        let mut cache = ChunkCache::new(cap);

        // Cold query for 1 series across all 4 chunks
        let r0 = cached_query(root, &tiers.raw, &["s00"], day, day + 4 * 3600, 60, &mut cache);
        let want0 = uncached_query(root, &tiers.raw, &["s00"], day, day + 4 * 3600, 60);
        assert_same(&r0, &want0, "single series cold");
        assert!(cache.bytes() <= cap, "{} > {cap}", cache.bytes());
        assert_eq!((cache.hits, cache.misses), (0, 4));

        // Warm repeat for the same series: 100% cache hit (0 misses!)
        let r1 = cached_query(root, &tiers.raw, &["s00"], day, day + 4 * 3600, 60, &mut cache);
        assert_same(&r1, &want0, "single series warm");
        assert_eq!((cache.hits, cache.misses), (4, 4));

        // Negative cache hit: querying an absent series across all 4 chunks
        // knows it is absent from each chunk's NameList with 0 disk misses!
        let absent = cached_query(root, &tiers.raw, &["does.not.exist"], day, day + 4 * 3600, 60, &mut cache);
        assert_same(&absent, &uncached_query(root, &tiers.raw, &["does.not.exist"], day, day + 4 * 3600, 60), "absent");
        assert_eq!((cache.hits, cache.misses), (8, 4));

        // Wide single-chunk overflow: query ALL 40 series (576 KiB decoded >
        // wcap, while 1 compressed chunk <= wcap/2) across consecutive time
        // slices hitting the same chunk. Slice 2+ must hit `last_raw` with 0
        // disk misses and exact parity!
        let wcap = (one_chunk_bytes * 3).clamp(250_000, 450_000);
        assert!(wcap < 40 * 3600 * 4, "wcap {wcap} must be smaller than all 40 decoded series");
        let mut wcache = ChunkCache::new(wcap);
        let all_refs: Vec<&str> = series_names.iter().map(String::as_str).collect();
        let slice1 = cached_query(root, &tiers.raw, &all_refs, day, day + 1800, 1, &mut wcache);
        assert_same(&slice1, &uncached_query(root, &tiers.raw, &all_refs, day, day + 1800, 1), "wide slice 1");
        assert!(wcache.bytes() <= wcap);
        assert!(wcache.last_raw.is_some(), "single wide chunk overflow installs last_raw");
        assert_eq!((wcache.hits, wcache.misses), (0, 1));

        let slice2 = cached_query(root, &tiers.raw, &all_refs, day + 1800, day + 3600, 1, &mut wcache);
        assert_same(&slice2, &uncached_query(root, &tiers.raw, &all_refs, day + 1800, day + 3600, 1), "wide slice 2");
        assert!(wcache.bytes() <= wcap);
        assert_eq!((wcache.hits, wcache.misses), (1, 1), "slice 2 against same wide chunk hits last_raw with 0 misses");
    }

    #[test]
    fn file_query_session_opens_each_chunk_once_across_subchunk_slices() {
        let root = TmpDir::new("qsess1");
        let root = &root.0;
        let day = cache_data(root);
        let tiers = Tiers::default();
        // 6 raw hours + 1 corrupt file ("junk") at hour 6; slice into 600s
        // sub-chunk windows (6 slices per hour = 42 slices total!).
        let names = &["a", "b", "c", "bad", "zz"];
        let mut sess = FileQuerySession::new(root, tiers.raw, names).without_hours(vec![day + 2 * 3600]);
        let mut got = QueryResult::new(names, day, day, 10, "raw");
        let mut want = QueryResult::new(names, day, day, 10, "raw");
        for k in 0..42 {
            let s0 = day + k * 600;
            let s1 = s0 + 600;
            got.reset(s0, s1);
            want.reset(s0, s1);
            sess.fill(&mut got);
            // Reference: fresh one-shot session with the same without_hours and preserved scale
            FileQuerySession::new(root, tiers.raw, names).without_hours(vec![day + 2 * 3600]).fill(&mut want);
            assert_same(&got, &want, &format!("raw sub-chunk slice {k}"));
        }
        // Only 7 chunk files exist (6 valid + 1 junk); each must be opened ONCE across all 42 slices!
        assert_eq!(sess.chunk_opens, 7, "expected 1 open per chunk across 42 slices");

        // Also verify 1m rollup tier with 12 sub-chunk slices of 2 hours each.
        let mut rsess = FileQuerySession::new(root, tiers.m1, &["a", "b", "c"]);
        let mut rgot = QueryResult::new(&["a", "b", "c"], day, day, 60, "1m");
        for k in 0..12 {
            let s0 = day + k * 7200;
            let s1 = s0 + 7200;
            rgot.reset(s0, s1);
            rsess.fill(&mut rgot);
            let mut rwant = QueryResult::new(&["a", "b", "c"], s0, s1, 60, "1m");
            query_files(root, &tiers.m1, &mut rwant);
            assert_same(&rgot, &rwant, &format!("1m sub-chunk slice {k}"));
        }
        assert_eq!(rsess.chunk_opens, 1, "1m day chunk opened once across 12 slices");
    }

    #[test]
    fn encode_raw_i32_and_rollup_into_i32_are_bit_identical_to_i64_paths() {
        let root_i64 = TmpDir::new("seal-i64");
        let root_i32 = TmpDir::new("seal-i32");
        let tiers = Tiers::default();
        let day: i64 = 1_796_515_200;
        let mut rng = codec::Rng(99);

        let mut v0_64 = vec![MISSING; 3600];
        let mut v1_64 = vec![MISSING; 3600];
        for i in 0..3600 {
            if i % 7 != 0 {
                v0_64[i] = rng.range(-50_000, 50_000);
            }
            if i % 5 != 0 {
                v1_64[i] = rng.range(0, 1_000_000);
            }
        }
        // Exercise exact i32 boundary values
        v0_64[0] = i32::MIN as i64 + 1;
        v0_64[1] = 0;
        v0_64[2] = i32::MAX as i64;
        v0_64[3] = MISSING;

        let to_i32 = |vs: &[i64]| -> Vec<i32> { vs.iter().map(|&v| if v == MISSING { NONE32 } else { v as i32 }).collect() };
        let v0_32 = to_i32(&v0_64);
        let v1_32 = to_i32(&v1_64);

        let mut s64 = Scratch::new();
        let mut s32 = Scratch::new();
        let h64 = Hour {
            start: day,
            interval: 1,
            series: vec![OwnedSeries { name: "cpu".into(), scale: 10, vals: v0_64.clone() }, OwnedSeries { name: "mem".into(), scale: 1, vals: v1_64.clone() }],
        };
        let raw64 = h64.encode(&mut s64).unwrap();
        let raw32_in = [RawSeries32 { name: "cpu", scale: 10, vals: &v0_32 }, RawSeries32 { name: "mem", scale: 1, vals: &v1_32 }];
        let raw32 = encode_raw_i32(&mut s32, day, 1, &raw32_in).unwrap();
        assert_eq!(raw32, raw64, "raw chunk bytes must be bit-identical");

        let raws64 = [RawSeries { name: "cpu", scale: 10, vals: &v0_64 }, RawSeries { name: "mem", scale: 1, vals: &v1_64 }];
        for t in tiers.rollups() {
            rollup_into(&mut s64, &root_i64.0, &t, day, 1, &raws64).unwrap();
            rollup_into_i32(&mut s32, &root_i32.0, &t, day, 1, &raw32_in).unwrap();
            let cstart = t.chunk_start(day);
            let b64 = read_chunk(&tier_dir(&root_i64.0, t.name), cstart).unwrap();
            let b32 = read_chunk(&tier_dir(&root_i32.0, t.name), cstart).unwrap();
            assert_eq!(b32, b64, "{} rollup chunk bytes must be bit-identical", t.name);
        }

        // Extreme alternating i32::MIN+1 / i32::MAX / NONE32 values must not
        // overflow under overflow-checks and must remain bit-identical to i64.
        let extreme_64: Vec<i64> = (0..3600)
            .map(|i| match i % 3 {
                0 => i32::MIN as i64 + 1,
                1 => i32::MAX as i64,
                _ => MISSING,
            })
            .collect();
        let extreme_32 = to_i32(&extreme_64);
        let all_min_64 = vec![i32::MIN as i64 + 1; 3600];
        let all_min_32 = to_i32(&all_min_64);
        let all_max_64 = vec![i32::MAX as i64; 3600];
        let all_max_32 = to_i32(&all_max_64);
        let h_ext = Hour {
            start: day + 3600,
            interval: 1,
            series: vec![
                OwnedSeries { name: "alt".into(), scale: 1, vals: extreme_64.clone() },
                OwnedSeries { name: "lo".into(), scale: 10, vals: all_min_64.clone() },
                OwnedSeries { name: "hi".into(), scale: 100, vals: all_max_64.clone() },
            ],
        };
        let ext32_in = [
            RawSeries32 { name: "alt", scale: 1, vals: &extreme_32 },
            RawSeries32 { name: "lo", scale: 10, vals: &all_min_32 },
            RawSeries32 { name: "hi", scale: 100, vals: &all_max_32 },
        ];
        assert_eq!(encode_raw_i32(&mut s32, day + 3600, 1, &ext32_in).unwrap(), h_ext.encode(&mut s64).unwrap());
        let ext64_in = [
            RawSeries { name: "alt", scale: 1, vals: &extreme_64 },
            RawSeries { name: "lo", scale: 10, vals: &all_min_64 },
            RawSeries { name: "hi", scale: 100, vals: &all_max_64 },
        ];
        for t in tiers.rollups() {
            rollup_into(&mut s64, &root_i64.0, &t, day + 3600, 1, &ext64_in).unwrap();
            rollup_into_i32(&mut s32, &root_i32.0, &t, day + 3600, 1, &ext32_in).unwrap();
            let cstart = t.chunk_start(day + 3600);
            assert_eq!(read_chunk(&tier_dir(&root_i32.0, t.name), cstart).unwrap(), read_chunk(&tier_dir(&root_i64.0, t.name), cstart).unwrap());
        }
    }

    #[test]
    fn negative_cache_invalidates_on_rewrite_with_and_without_generation() {
        let root = TmpDir::new("qneg");
        let root = &root.0;
        let raw = Tiers::default().raw;
        let dir = tier_dir(root, "raw");
        sys::mkdirp(&dir).unwrap();
        let day: i64 = 1_796_515_200;
        let mut s = Scratch::new();

        let write_chunk = |s: &mut Scratch, series: &[(&str, i64)]| {
            let mut w = ChunkWriter::new(Kind::Raw, day, 1, 3600);
            for &(nm, val) in series {
                w.add_series(s, nm, 1, &[&vec![val; 3600]]).unwrap();
            }
            sys::write_atomic(&dir, &chunk_name(day), &w.finish()).unwrap();
        };

        // 1) Without `generation`: negative-cache "added", then rewrite chunk
        //    to include "added" -> FileStamp catches rewrite and returns data.
        write_chunk(&mut s, &[("cpu", 10)]);
        let mut cache = ChunkCache::new(CACHE_BYTES);
        let r0 = cached_query(root, &raw, &["added"], day, day + 3600, 3600, &mut cache);
        assert_eq!(r0.series[0].aggs[0].n, 0);
        let r1 = cached_query(root, &raw, &["added"], day, day + 3600, 3600, &mut cache);
        assert_eq!(r1.series[0].aggs[0].n, 0);
        assert_eq!((cache.hits, cache.misses), (1, 1), "negative cache hit");

        std::thread::sleep(std::time::Duration::from_millis(5));
        write_chunk(&mut s, &[("cpu", 10), ("added", 77)]);
        let r2 = cached_query(root, &raw, &["added"], day, day + 3600, 3600, &mut cache);
        assert_eq!(r2.series[0].aggs[0].n, 3600);
        assert_eq!(r2.series[0].aggs[0].max, 77);

        // 2) With `generation` (e.g. fsck --repair external rewrite): negative-cache
        //    "repaired", then rewrite + bump_generation -> negative cache & name
        //    catalog both invalidate immediately.
        bump_generation(root).unwrap();
        let r3 = cached_query(root, &raw, &["repaired"], day, day + 3600, 3600, &mut cache);
        assert_eq!(r3.series[0].aggs[0].n, 0);
        let (h0, m0) = (cache.hits, cache.misses);
        let r4 = cached_query(root, &raw, &["repaired"], day, day + 3600, 3600, &mut cache);
        assert_eq!(r4.series[0].aggs[0].n, 0);
        assert_eq!((cache.hits, cache.misses), (h0 + 1, m0));

        write_chunk(&mut s, &[("cpu", 10), ("added", 77), ("repaired", 99)]);
        bump_generation(root).unwrap();
        let r5 = cached_query(root, &raw, &["repaired"], day, day + 3600, 3600, &mut cache);
        assert_eq!(r5.series[0].aggs[0].n, 3600);
        assert_eq!(r5.series[0].aggs[0].max, 99);
        let mut scratch = QueryScratch::default();
        let names = names_in_cached(root, &Tiers::default(), day, day + 3600, day + 3600, std::iter::empty(), &mut cache, &mut scratch);
        assert_eq!(names, ["cpu", "added", "repaired"]);
    }

    #[test]
    fn cache_enforces_strict_cap_under_1000_series_churn_and_sweeps_catalog_when_idle() {
        let root = TmpDir::new("qchurn1000");
        let root = &root.0;
        let raw = Tiers::default().raw;
        let dir = tier_dir(root, "raw");
        sys::mkdirp(&dir).unwrap();
        let day: i64 = 1_796_515_200;
        let mut s = Scratch::new();
        let names: Vec<String> = (0..1000).map(|i| format!("m{i:04}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        // Two 1,000-series raw chunks (~28.8 MiB decoded total > 16 MiB cap).
        for h in 0..2i64 {
            let start = day + h * 3600;
            let mut w = ChunkWriter::new(Kind::Raw, start, 1, 3600);
            for (i, nm) in names.iter().enumerate() {
                let vals = vec![(i as i64) + h * 1000; 3600];
                w.add_series(&mut s, nm, 1, &[&vals]).unwrap();
            }
            sys::write_atomic(&dir, &chunk_name(start), &w.finish()).unwrap();
        }
        bump_generation(root).unwrap();

        // Tight 4 MiB cap forces heavy eviction + last_raw installation across slices.
        let cap = 4 << 20;
        let mut cache = ChunkCache::new(cap);
        for slice in 0..4i64 {
            let s0 = day + slice * 1800;
            let s1 = s0 + 1800;
            let got = cached_query(root, &raw, &refs, s0, s1, 60, &mut cache);
            let want = uncached_query(root, &raw, &refs, s0, s1, 60);
            assert_same(&got, &want, &format!("1000-series slice {slice}"));
            assert!(cache.bytes() <= cap, "bytes {} > cap {cap}", cache.bytes());
            cache.debug_assert_accounting();
        }
        assert!(!cache.name_catalog.is_empty());
        assert!(cache.catalog_bytes() <= CATALOG_CAP);

        // Full idle eviction clears chunks, last_raw, AND the name catalog/pool.
        let future = sys::mono_ns() + CACHE_IDLE_TTL_NS + 1_000_000;
        let freed = cache.evict_idle(future, CACHE_IDLE_TTL_NS);
        assert!(freed > 0);
        assert_eq!(cache.bytes(), 0);
        assert!(cache.is_empty());
        assert!(cache.name_catalog.is_empty());
        assert_eq!(cache.names.len(), 0);
        assert_eq!(cache.catalog_bytes(), 0);
    }

    #[test]
    fn file_query_session_handles_missing_corrupt_empty_and_different_series_queries() {
        let root = TmpDir::new("qsess-edge");
        let root = &root.0;
        let tiers = Tiers::default();
        let dir = tier_dir(root, "raw");
        sys::mkdirp(&dir).unwrap();
        let day: i64 = 1_796_515_200;
        let mut s = Scratch::new();

        // Hour 0: valid chunk with "a" = 11, "b" = 22
        let mut w0 = ChunkWriter::new(Kind::Raw, day, 1, 3600);
        w0.add_series(&mut s, "a", 1, &[&vec![11i64; 3600]]).unwrap();
        w0.add_series(&mut s, "b", 1, &[&vec![22i64; 3600]]).unwrap();
        sys::write_atomic(&dir, &chunk_name(day), &w0.finish()).unwrap();
        // Hour 1: corrupt chunk
        sys::write_atomic(&dir, &chunk_name(day + 3600), b"not-a-chunk").unwrap();
        // Hour 2: missing (gap)
        // Hour 3: valid chunk with "a" = 33, "b" = 44
        let mut w3 = ChunkWriter::new(Kind::Raw, day + 3 * 3600, 1, 3600);
        w3.add_series(&mut s, "a", 1, &[&vec![33i64; 3600]]).unwrap();
        w3.add_series(&mut s, "b", 1, &[&vec![44i64; 3600]]).unwrap();
        sys::write_atomic(&dir, &chunk_name(day + 3 * 3600), &w3.finish()).unwrap();

        // Empty query (nb == 0 and empty series) must be safe no-ops
        let mut empty_sess = FileQuerySession::new(root, tiers.raw, &[]);
        let mut empty_nb = QueryResult::new(&["a"], day, day, 60, "raw");
        empty_sess.fill(&mut empty_nb);
        assert_eq!(empty_nb.nb, 0);
        let mut empty_series = QueryResult::new(&[], day, day + 3600, 60, "raw");
        empty_sess.fill(&mut empty_series);
        assert!(empty_series.series.is_empty());

        // Straddling slice boundaries across valid -> corrupt -> missing -> valid
        let mut sess = FileQuerySession::new(root, tiers.raw, &["a", "b"]);
        let mut got = QueryResult::new(&["a", "b"], day, day, 300, "raw");
        for (s0, s1) in [(day + 1200, day + 2400), (day + 2400, day + 4800), (day + 4800, day + 12000), (day + 12000, day + 14400)] {
            got.reset(s0, s1);
            sess.fill(&mut got);
            let mut want = QueryResult::new(&["a", "b"], s0, s1, 300, "raw");
            query_files(root, &tiers.raw, &mut want);
            assert_same(&got, &want, &format!("straddle {s0}..{s1}"));
        }
        assert_eq!(sess.chunk_opens, 3, "only the 3 existing chunk files opened once each");

        // Reusing a small session (name_idx = None) with a different 1-element
        // series list on the same active chunk must NOT serve the wrong series.
        let mut reuse_sess = FileQuerySession::new(root, tiers.raw, &[]);
        let mut ra = QueryResult::new(&["a"], day, day + 600, 60, "raw");
        reuse_sess.fill(&mut ra);
        assert_eq!(ra.series[0].aggs[0].max, 11);
        let mut rb = QueryResult::new(&["b"], day + 600, day + 1200, 60, "raw");
        reuse_sess.fill(&mut rb);
        assert_eq!(rb.series[0].aggs[0].max, 22);
    }

    #[test]
    fn names_in_cached_survives_catalog_cap_reset_and_evict_idle_cleans_name_pool() {
        let root = TmpDir::new("qcatcap");
        let root = &root.0;
        let tiers = Tiers::default();
        let raw_dir = tier_dir(root, "raw");
        sys::mkdirp(&raw_dir).unwrap();
        let day: i64 = 1_796_515_200;
        let mut s = Scratch::new();

        // Write 8 hourly raw chunks, each introducing distinct series names so
        // `enforce_catalog_cap` triggers repeatedly mid-`names_in_cached`.
        for h in 0..8i64 {
            let start = day + h * 3600;
            let mut w = ChunkWriter::new(Kind::Raw, start, 1, 3600);
            for k in 0..6 {
                let name = format!("ephemeral.h{h}.s{k}");
                w.add_series(&mut s, &name, 1, &[&vec![h * 10 + k; 3600]]).unwrap();
            }
            std::fs::write(raw_dir.join(chunk_name(start)), w.finish()).unwrap();
        }
        bump_generation(root).unwrap();

        let now = day + 8 * 3600;
        let want = names_in(root, &tiers, day, now, now, std::iter::empty());
        assert_eq!(want.len(), 48);

        // Tiny catalog cap forces repeated resets mid-loop: must not panic,
        // must not lose names to Arc::as_ptr ABA reuse, and must bound NamePool
        // even when chunks are cached.
        let mut cache = ChunkCache::new(CACHE_BYTES);
        cache.catalog_cap = 512;
        let mut qscratch = QueryScratch::default();
        let got = names_in_cached(root, &tiers, day, now, now, std::iter::empty(), &mut cache, &mut qscratch);
        assert_eq!(got, want);

        // Now populate `cache.chunks` with a data query, then churn `names_in_cached`
        // again: `NamePool` must remain bounded even when `!chunks.is_empty()`.
        let mut res = QueryResult::new(&["ephemeral.h0.s0"], day, day + 3600, 60, "raw");
        let mut sess = FileQuerySession::with_scratch(root, tiers.raw, &["ephemeral.h0.s0"], qscratch);
        sess.fill_cached(&mut res, &mut cache);
        let mut qscratch = sess.into_scratch();
        assert!(!cache.is_empty());
        let got2 = names_in_cached(root, &tiers, day, now, now, std::iter::empty(), &mut cache, &mut qscratch);
        assert_eq!(got2, want);
        assert!(cache.catalog_bytes() <= 4096, "NamePool/catalog must stay bounded, got {}", cache.catalog_bytes());

        // `evict_idle` must clean `NamePool` and `dirs` even when `name_catalog`
        // is already empty (e.g., after a data-only query or catalog clear).
        cache.name_catalog.clear();
        let future = sys::mono_ns().saturating_add(CACHE_IDLE_TTL_NS * 4);
        cache.evict_idle(future, CACHE_IDLE_TTL_NS);
        assert!(cache.is_empty());
        assert!(cache.names.is_empty(), "evict_idle must clear NamePool even when name_catalog is empty");
    }

    #[test]
    fn active_chunk_cap_bounds_rss_and_preserves_exact_results() {
        let root = TmpDir::new("qactivecap");
        let root = &root.0;
        let tiers = Tiers::default();
        let raw_dir = tier_dir(root, "raw");
        sys::mkdirp(&raw_dir).unwrap();
        let day: i64 = 1_796_515_200;
        let mut s = Scratch::new();

        let mut w = ChunkWriter::new(Kind::Raw, day, 1, 3600);
        for k in 0..8 {
            let vals: Vec<i64> = (0..3600).map(|i| (k * 100 + (i % 50)) as i64).collect();
            w.add_series(&mut s, &format!("s{k}"), 1, &[&vals]).unwrap();
        }
        std::fs::write(raw_dir.join(chunk_name(day)), w.finish()).unwrap();

        let names: Vec<String> = (0..8).map(|k| format!("s{k}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();

        // With a tiny active_cap (smaller than 8 * 3600 * 4 B = 115 KiB),
        // FileQuerySession must refuse to retain ActiveChunk and fall back to
        // streaming while producing bit-identical results across slices.
        let mut capped = FileQuerySession::new(root, tiers.raw, &refs);
        capped.active_cap = 16 * 1024;
        let mut uncapped = FileQuerySession::new(root, tiers.raw, &refs);

        for slice in 0..4 {
            let t0 = day + slice * 600;
            let t1 = t0 + 600;
            let mut r_cap = QueryResult::new(&refs, t0, t1, 60, "raw");
            let mut r_uncap = QueryResult::new(&refs, t0, t1, 60, "raw");
            capped.fill(&mut r_cap);
            uncapped.fill(&mut r_uncap);
            assert_same(&r_cap, &r_uncap, &format!("slice {slice}"));
        }
        assert_eq!(uncapped.chunk_opens, 1, "uncapped session should reuse ActiveChunk");
        assert_eq!(capped.chunk_opens, 4, "capped session must not retain oversized ActiveChunk");
    }

    /// Streaming batched `rebuild_rollup` (forced via small agg_budget) must
    /// produce byte-for-byte identical rollup chunks to single-pass direct
    /// rebuild for both `1m` (from `raw`) and `15m` (from `1m` + `raw`),
    /// including merging over pre-existing series and differing scales.
    #[test]
    fn rebuild_rollup_batched_matches_direct_bit_for_bit() {
        let tiers = Tiers::default();
        let week: i64 = 1_796_601_600; // Monday 00:00 UTC
        let day = week;

        let build_store = |tag: &str| {
            let root = TmpDir::new(tag);
            let r = &root.0;
            let raw_dir = tier_dir(r, "raw");
            sys::mkdirp(&raw_dir).unwrap();
            let mut s = Scratch::new();
            // 3 raw hours with 10 series, varying series presence and values across hours
            for h in 0..3i64 {
                let start = day + h * 3600;
                let mut w = ChunkWriter::new(Kind::Raw, start, 1, 3600);
                for si in 0..10usize {
                    if h == 0 && si == 9 {
                        continue; // introduced in hour 1
                    }
                    let name = format!("s.{si:02}");
                    let scale = if si % 3 == 0 { 10 } else { 1 };
                    let vals: Vec<i64> =
                        (0..3600).map(|k| if (k + si) % 17 == 0 { MISSING } else { ((h * 100 + si as i64 * 13 + k as i64) % 500) * scale as i64 }).collect();
                    w.add_series(&mut s, &name, scale, &[&vals]).unwrap();
                }
                sys::write_atomic(&raw_dir, &chunk_name(start), &w.finish()).unwrap();
            }
            // Also seed a 1m chunk for day+1 (only in 1m, not in raw) so 15m rebuild exercises both 1m + raw passes.
            let m1_vals: Vec<i64> = (0..3600).map(|k| 100 + (k % 50)).collect();
            let raws: Vec<RawSeries> = (0..6)
                .map(|si| RawSeries {
                    name: match si {
                        0 => "s.00",
                        1 => "s.02",
                        2 => "s.04",
                        3 => "only1m.a",
                        4 => "only1m.b",
                        _ => "s.09",
                    },
                    scale: 1,
                    vals: &m1_vals,
                })
                .collect();
            rollup_into(&mut s, r, &tiers.m1, day + 86400, 1, &raws).unwrap();
            // Seed a pre-existing 15m chunk with one kept series and one series at a different scale
            let keep_vals = vec![77i64; 3600];
            rollup_into(
                &mut s,
                r,
                &tiers.m15,
                day + 2 * 86400,
                1,
                &[RawSeries { name: "kept", scale: 1, vals: &keep_vals }, RawSeries { name: "s.00", scale: 100, vals: &keep_vals }],
            )
            .unwrap();
            root
        };

        let direct = build_store("rb-direct");
        let batched_1 = build_store("rb-batch1");
        let batched_3 = build_store("rb-batch3");

        let mut sc = Scratch::new();
        // Rebuild 1m day chunk: direct (128 MiB budget) vs batch_cap=1 vs batch_cap=3
        let slots_1m = tiers.m1.slots() as usize;
        let per_1m = slots_1m * std::mem::size_of::<Agg>();
        assert!(rebuild::rebuild_rollup_with_budget(&mut sc, &direct.0, &tiers, &tiers.m1, day, 128 << 20).unwrap());
        assert!(rebuild::rebuild_rollup_with_budget(&mut sc, &batched_1.0, &tiers, &tiers.m1, day, 1).unwrap());
        assert!(rebuild::rebuild_rollup_with_budget(&mut sc, &batched_3.0, &tiers, &tiers.m1, day, per_1m * 3).unwrap());
        let d_m1 = read_chunk(&tier_dir(&direct.0, "1m"), day).unwrap();
        let b1_m1 = read_chunk(&tier_dir(&batched_1.0, "1m"), day).unwrap();
        let b3_m1 = read_chunk(&tier_dir(&batched_3.0, "1m"), day).unwrap();
        assert_eq!(b1_m1, d_m1, "1m rebuild with batch_cap=1 must be byte-identical to direct");
        assert_eq!(b3_m1, d_m1, "1m rebuild with batch_cap=3 must be byte-identical to direct");

        // Rebuild 15m week chunk (merges 1m pass then raw pass over existing `kept` + rescaled `s.00`)
        let slots_15m = tiers.m15.slots() as usize;
        let per_15m = slots_15m * std::mem::size_of::<Agg>();
        assert!(rebuild::rebuild_rollup_with_budget(&mut sc, &direct.0, &tiers, &tiers.m15, week, 128 << 20).unwrap());
        assert!(rebuild::rebuild_rollup_with_budget(&mut sc, &batched_1.0, &tiers, &tiers.m15, week, 1).unwrap());
        assert!(rebuild::rebuild_rollup_with_budget(&mut sc, &batched_3.0, &tiers, &tiers.m15, week, per_15m * 3).unwrap());
        let d_m15 = read_chunk(&tier_dir(&direct.0, "15m"), week).unwrap();
        let b1_m15 = read_chunk(&tier_dir(&batched_1.0, "15m"), week).unwrap();
        let b3_m15 = read_chunk(&tier_dir(&batched_3.0, "15m"), week).unwrap();
        assert_eq!(b1_m15, d_m15, "15m rebuild with batch_cap=1 must be byte-identical to direct");
        assert_eq!(b3_m15, d_m15, "15m rebuild with batch_cap=3 must be byte-identical to direct");

        // Empty span returns false and writes nothing.
        assert!(!rebuild::rebuild_rollup_with_budget(&mut sc, &batched_1.0, &tiers, &tiers.m1, day - 10 * 86400, 1).unwrap());
    }
}
