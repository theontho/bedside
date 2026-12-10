//! Chunk files, rollup tiers, retention and range queries. See docs/FORMAT.md.
use crate::codec::{self, Corrupt, MISSING, Put, Reader, Scratch};
use crate::sys;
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
        ChunkWriter { out, body: Vec::new(), nseries: 0, ncols: if kind == Kind::Raw { 1 } else { 4 } }
    }

    pub fn add_series(&mut self, scratch: &mut Scratch, name: &str, scale: u32, cols: &[&[i64]]) -> io::Result<()> {
        assert_eq!(cols.len(), self.ncols);
        self.body.clear();
        for col in cols {
            codec::encode_column(scratch, &mut self.body, col)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Overflow"))?;
        }
        self.out.vstr(name.as_bytes());
        self.out.varint(scale as u64);
        self.out.push(self.ncols as u8);
        self.out.varint(self.body.len() as u64);
        self.out.extend_from_slice(&self.body);
        self.nseries += 1;
        Ok(())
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
    /// UTF-8 per FORMAT.md; invalid bytes are replaced (Zig keeps them raw)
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
        if ncols != if self.kind == Kind::Raw { 1 } else { 4 } {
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

pub fn read_chunk(dir: &Path, start: i64) -> io::Result<Vec<u8>> {
    sys::read_file(dir.join(chunk_name(start)), 256 << 20)
}

// ---------------------------------------------------------------- batch

/// Deferred durable writes, for `import-host-telemetry` (see "Durability of
/// import-host-telemetry" in docs/FORMAT.md). A chunk written through a
/// batch goes to its temp file `.tmp-<name>` with no sync and is not
/// renamed; reads of it through the batch (`path`) see the temp file.
/// `flush` full-syncs every pending temp file once, then renames the
/// rollup-tier files and full-syncs their directories, then renames the raw
/// chunks and full-syncs the raw directory. So until a flush the store is
/// unchanged, a crash in a flush can leave rollups updated for raw hours
/// that are still missing (an import run again writes those hours and the
/// same buckets again) but never a raw chunk whose rollups were not
/// written, and no rename can become durable ahead of its file's data.
/// Dropping a batch without a flush deletes the pending temp files.
pub struct Batch {
    root: PathBuf,
    pub pending: Vec<(PathBuf, String)>,
}

impl Batch {
    /// Import flushes, at a whole raw hour or a whole source file, once this
    /// many files are pending: about ten days of raw hours with their
    /// rollups. Bounds the temp files, the batch's memory and the imported
    /// data a crash can lose.
    pub const LIMIT: usize = 256;

    pub fn new(root: &Path) -> Self {
        Batch { root: root.to_path_buf(), pending: Vec::new() }
    }

    fn tmp(dir: &Path, name: &str) -> PathBuf {
        dir.join(format!(".tmp-{name}"))
    }

    fn find(&self, dir: &Path, name: &str) -> bool {
        self.pending.iter().any(|(d, n)| d == dir && n == name)
    }

    /// The file to read for dir/name: its pending temp file, or itself.
    pub fn path(&self, dir: &Path, name: &str) -> PathBuf {
        if self.find(dir, name) { Self::tmp(dir, name) } else { dir.join(name) }
    }

    pub fn write(&mut self, dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
        use std::io::Write;
        if !self.find(dir, name) {
            self.pending.push((dir.to_path_buf(), name.to_string()));
        }
        let mut f = crate::sys::private(std::fs::OpenOptions::new().write(true).create(true).truncate(true)).open(Self::tmp(dir, name))?;
        f.write_all(data)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let raw_dir = tier_dir(&self.root, "raw");
        for (d, n) in &self.pending {
            sys::fsync_path(Self::tmp(d, n))?;
        }
        sys::fsync_dir(&self.root); // tier directories this import created
        for raw in [false, true] {
            for (d, n) in &self.pending {
                if (*d == raw_dir) == raw {
                    std::fs::rename(Self::tmp(d, n), d.join(n))?;
                }
            }
            for (i, (d, _)) in self.pending.iter().enumerate() {
                if (*d == raw_dir) == raw && !self.pending[..i].iter().any(|(q, _)| q == d) {
                    sys::fsync_dir(d);
                }
            }
        }
        self.pending.clear();
        Ok(())
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        for (d, n) in &self.pending {
            let _ = std::fs::remove_file(Self::tmp(d, n));
        }
    }
}

fn write_chunk(batch: Option<&mut Batch>, dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    match batch {
        Some(b) => b.write(dir, name, data),
        None => sys::write_atomic(dir, name, data),
    }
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

/// The first raw series named `name` not yet merged; marks it merged.
fn take_raw(raw: &[RawSeries], used: &mut [bool], name: &str) -> Option<usize> {
    let i = (0..raw.len()).find(|&i| !used[i] && raw[i].name == name)?;
    used[i] = true;
    Some(i)
}

/// One raw series as input to rollups (slots at the raw interval).
pub struct RawSeries<'a> {
    pub name: &'a str,
    pub scale: u32,
    pub vals: &'a [i64],
}

pub fn rescale(v: i64, from: u32, to: u32) -> i64 {
    if from == to {
        return v;
    }
    (v as f64 * to as f64 / from as f64).round() as i64
}

/// Column-major buffer of the 4 rollup columns of one chunk.
struct Cols {
    buf: Vec<i64>,
    slots: usize,
}

impl Cols {
    fn new(slots: usize) -> Self {
        Cols { buf: vec![MISSING; 4 * slots], slots }
    }
    fn col(&mut self, c: usize) -> &mut [i64] {
        &mut self.buf[c * self.slots..(c + 1) * self.slots]
    }
    fn refs(&self) -> [&[i64]; 4] {
        let s = self.slots;
        [&self.buf[..s], &self.buf[s..2 * s], &self.buf[2 * s..3 * s], &self.buf[3 * s..]]
    }
}

/// Read the existing rollup chunk at `cstart`, if valid; a corrupt or
/// mismatched one is moved aside. Its entries are read with `entries_of`.
fn old_rollup(dir: &Path, tier: &Tier, cstart: i64, batch: Option<&Batch>) -> Option<Vec<u8>> {
    let data = match batch {
        Some(b) => sys::read_file(b.path(dir, &chunk_name(cstart)), 256 << 20),
        None => read_chunk(dir, cstart),
    }
    .ok()?;
    match ChunkReader::open(&data) {
        Ok(o) if o.slots == tier.slots() && o.interval == tier.interval && o.start == cstart && o.kind == Kind::Rollup => {
            Some(data)
        }
        _ => {
            preserve_corrupt(dir, cstart);
            None
        }
    }
}

/// Merge buckets computed from a raw window into the rollup chunk for `tier`
/// and rewrite that chunk atomically. Existing series keep their file order
/// and scale; new series are appended in `raw` order.
pub fn rollup_into(
    scratch: &mut Scratch,
    root: &Path,
    tier: &Tier,
    raw_start: i64,
    raw_interval: u32,
    raw: &[RawSeries],
    batch: Option<&mut Batch>,
) -> io::Result<()> {
    let dir = tier_dir(root, tier.name);
    sys::mkdirp(&dir)?;
    let cstart = tier.chunk_start(raw_start);
    let slots = tier.slots() as usize;
    let old_data = old_rollup(&dir, tier, cstart, batch.as_deref());
    let mut w = ChunkWriter::new(Kind::Rollup, cstart, tier.interval, slots as u32);
    let mut cols = Cols::new(slots);
    let mut u = Vec::new();
    let mut used = vec![false; raw.len()];
    if let Some(d) = &old_data {
        let mut o = entries_of(d);
        while let Ok(Some(e)) = o.next_entry() {
            if decode_entry(&e, &mut cols.buf, slots, &mut u).is_err() {
                continue;
            }
            if let Some(i) = take_raw(raw, &mut used, &e.name) {
                bucketize(&mut cols, cstart, tier.interval, raw[i].vals, raw_start, raw_interval, e.scale, raw[i].scale);
            }
            w.add_series(scratch, &e.name, e.scale, &cols.refs())?;
        }
    }
    for (i, rs) in raw.iter().enumerate() {
        if used[i] || rs.vals.iter().all(|&v| v == MISSING) {
            continue;
        }
        cols.buf.fill(MISSING);
        bucketize(&mut cols, cstart, tier.interval, rs.vals, raw_start, raw_interval, rs.scale, rs.scale);
        w.add_series(scratch, rs.name, rs.scale, &cols.refs())?;
    }
    write_chunk(batch, &dir, &chunk_name(cstart), &w.finish())
}

/// In-memory accumulator for a single rollup chunk across multiple raw hours
/// (used by `import-host-telemetry` to avoid decoding and re-encoding the same
/// day's 1m chunk and week's 15m chunk for every hour). Produces byte-identical
/// chunks to repeated `rollup_into` calls.
pub struct RollupAccum {
    tier: Tier,
    cstart: i64,
    loaded: bool,
    series: Vec<(String, u32, Cols)>,
}

impl RollupAccum {
    pub fn new(tier: Tier) -> Self {
        RollupAccum { tier, cstart: 0, loaded: false, series: Vec::new() }
    }

    pub fn add_hour(
        &mut self,
        scratch: &mut Scratch,
        root: &Path,
        raw_start: i64,
        raw_interval: u32,
        raw: &[RawSeries],
        mut batch: Option<&mut Batch>,
    ) -> io::Result<()> {
        let cstart = self.tier.chunk_start(raw_start);
        if self.loaded && self.cstart != cstart {
            self.flush(scratch, root, batch.as_deref_mut())?;
        }
        let slots = self.tier.slots() as usize;
        if !self.loaded {
            self.cstart = cstart;
            self.loaded = true;
            self.series.clear();
            let dir = tier_dir(root, self.tier.name);
            sys::mkdirp(&dir)?;
            if let Some(d) = old_rollup(&dir, &self.tier, cstart, batch.as_deref()) {
                let mut o = entries_of(&d);
                let mut u = Vec::new();
                while let Ok(Some(e)) = o.next_entry() {
                    let mut cols = Cols::new(slots);
                    if decode_entry(&e, &mut cols.buf, slots, &mut u).is_err() {
                        continue;
                    }
                    self.series.push((e.name.into_owned(), e.scale, cols));
                }
            }
        }
        let mut used = vec![false; raw.len()];
        for (name, scale, cols) in &mut self.series {
            if let Some(i) = take_raw(raw, &mut used, name) {
                bucketize(cols, cstart, self.tier.interval, raw[i].vals, raw_start, raw_interval, *scale, raw[i].scale);
            }
        }
        for (i, rs) in raw.iter().enumerate() {
            if used[i] || rs.vals.iter().all(|&v| v == MISSING) {
                continue;
            }
            let mut cols = Cols::new(slots);
            bucketize(&mut cols, cstart, self.tier.interval, rs.vals, raw_start, raw_interval, rs.scale, rs.scale);
            self.series.push((rs.name.to_string(), rs.scale, cols));
        }
        Ok(())
    }

    pub fn flush(&mut self, scratch: &mut Scratch, root: &Path, batch: Option<&mut Batch>) -> io::Result<()> {
        if !self.loaded {
            return Ok(());
        }
        let dir = tier_dir(root, self.tier.name);
        sys::mkdirp(&dir)?;
        let slots = self.tier.slots();
        let mut w = ChunkWriter::new(Kind::Rollup, self.cstart, self.tier.interval, slots);
        for (name, scale, cols) in &self.series {
            w.add_series(scratch, name, *scale, &cols.refs())?;
        }
        write_chunk(batch, &dir, &chunk_name(self.cstart), &w.finish())?;
        self.series.clear();
        self.loaded = false;
        Ok(())
    }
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
    }
}

/// Pre-aggregated buckets for one series (e.g. imported rollups); buckets
/// with n <= 0 are absent.
pub struct BucketSeries<'a> {
    pub name: &'a str,
    pub scale: u32,
    pub start: i64,
    pub interval: u32,
    pub n: &'a [i64],
    pub min: &'a [i64],
    pub avg: &'a [i64],
    pub max: &'a [i64],
}

/// Merge pre-aggregated buckets into the `tier` chunk(s) they fall in:
/// n summed, n-weighted avg, min of mins, max of maxes. Tier buckets that
/// receive input are replaced, others kept. `in.interval` must divide the
/// tier interval.
pub fn merge_buckets(scratch: &mut Scratch, root: &Path, tier: &Tier, input: &[BucketSeries], mut batch: Option<&mut Batch>) -> io::Result<()> {
    let dir = tier_dir(root, tier.name);
    sys::mkdirp(&dir)?;
    let mut lo = i64::MAX;
    let mut hi = i64::MIN;
    for bs in input.iter().filter(|b| !b.n.is_empty() && sys::sane_time(b.start)) {
        lo = lo.min(tier.chunk_start(bs.start));
        hi = hi.max(tier.chunk_start(bs.start.saturating_add((bs.n.len() as i64 - 1).saturating_mul(bs.interval as i64))));
    }
    if lo > hi {
        return Ok(());
    }
    let slots = tier.slots() as usize;
    let mut cols = Cols::new(slots);
    let mut sums = vec![0f64; slots];
    let mut hit = vec![false; slots];
    let mut u = Vec::new();
    let mut cstart = lo;
    while cstart <= hi {
        let old_data = old_rollup(&dir, tier, cstart, batch.as_deref());
        let mut w = ChunkWriter::new(Kind::Rollup, cstart, tier.interval, slots as u32);
        let mut used = vec![false; input.len()];
        let mut any = false;
        if let Some(d) = &old_data {
            let mut o = entries_of(d);
            while let Ok(Some(e)) = o.next_entry() {
                if decode_entry(&e, &mut cols.buf, slots, &mut u).is_err() {
                    continue;
                }
                for (i, bs) in input.iter().enumerate() {
                    if !used[i] && bs.name == e.name.as_ref() {
                        used[i] = true;
                        combine(&mut cols, &mut sums, &mut hit, cstart, tier.interval, bs, e.scale);
                    }
                }
                w.add_series(scratch, &e.name, e.scale, &cols.refs())?;
                any = true;
            }
        }
        for (i, bs) in input.iter().enumerate() {
            if used[i] {
                continue;
            }
            cols.buf.fill(MISSING);
            if !combine(&mut cols, &mut sums, &mut hit, cstart, tier.interval, bs, bs.scale) {
                continue;
            }
            w.add_series(scratch, bs.name, bs.scale, &cols.refs())?;
            any = true;
        }
        if any {
            write_chunk(batch.as_deref_mut(), &dir, &chunk_name(cstart), &w.finish())?;
        }
        cstart += tier.chunk_secs as i64;
    }
    Ok(())
}

/// Fold `bs` into the rollup columns of the chunk at `cstart`, replacing every
/// bucket it has data for; returns whether any bucket received data.
fn combine(cols: &mut Cols, sums: &mut [f64], hit: &mut [bool], cstart: i64, interval: u32, bs: &BucketSeries, to_scale: u32) -> bool {
    let slots = cols.slots;
    let cend = cstart + slots as i64 * interval as i64;
    sums.fill(0.0);
    hit.fill(false);
    let mut touched = false;
    if !sys::sane_time(bs.start) {
        return false;
    }
    for (i, &n) in bs.n.iter().enumerate() {
        if n <= 0 {
            continue;
        }
        let t = bs.start + i as i64 * bs.interval as i64;
        if t < cstart || t >= cend {
            continue;
        }
        let b = (t - cstart).div_euclid(interval as i64) as usize;
        if !hit[b] {
            hit[b] = true;
            cols.col(COL_N)[b] = 0;
            cols.col(COL_MIN)[b] = i64::MAX;
            cols.col(COL_MAX)[b] = i64::MIN;
        }
        cols.col(COL_N)[b] = cols.col(COL_N)[b].saturating_add(n);
        let mn = rescale(bs.min[i], bs.scale, to_scale);
        let mx = rescale(bs.max[i], bs.scale, to_scale);
        cols.col(COL_MIN)[b] = cols.col(COL_MIN)[b].min(mn);
        cols.col(COL_MAX)[b] = cols.col(COL_MAX)[b].max(mx);
        sums[b] += rescale(bs.avg[i], bs.scale, to_scale) as f64 * n as f64;
        touched = true;
    }
    for b in 0..slots {
        if hit[b] {
            let n = cols.col(COL_N)[b];
            cols.col(COL_AVG)[b] = (sums[b] / n as f64).round() as i64;
        }
    }
    touched
}

// ---------------------------------------------------------------- retention

/// Delete chunks whose whole span is older than now - retention. Returns count removed.
pub fn apply_retention(root: &Path, tier: &Tier, now: i64) -> usize {
    let dir = tier_dir(root, tier.name);
    let mut removed = 0;
    for s in list_chunks(&dir) {
        if s.saturating_add(tier.chunk_secs as i64) <= now.saturating_sub(tier.retention) {
            let _ = std::fs::remove_file(dir.join(chunk_name(s)));
            removed += 1;
        }
    }
    removed
}

// ---------------------------------------------------------------- queries

#[derive(Clone, Copy, Debug)]
pub struct Agg {
    pub n: i64,
    pub min: i64,
    pub max: i64,
    pub sum: f64,
}

impl Default for Agg {
    fn default() -> Self {
        Agg { n: 0, min: i64::MAX, max: i64::MIN, sum: 0.0 }
    }
}

impl Agg {
    pub fn add_raw(&mut self, v: i64) {
        self.n += 1;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        self.sum += v as f64;
    }
    pub fn add_rollup(&mut self, n: i64, lo: i64, mean: i64, hi: i64) {
        self.n = self.n.saturating_add(n);
        self.min = self.min.min(lo);
        self.max = self.max.max(hi);
        self.sum += mean as f64 * n as f64;
    }
    pub fn avg(&self) -> Option<f64> {
        if self.n == 0 { None } else { Some(self.sum / self.n as f64) }
    }
}

pub struct SeriesResult {
    pub name: String,
    /// 0 until the first data is seen (then the first source's scale)
    pub scale: u32,
    pub aggs: Vec<Agg>,
}

pub struct QueryResult {
    pub start: i64,
    pub step: u32,
    pub nb: usize,
    pub tier: String,
    pub series: Vec<SeriesResult>,
}

/// Buckets of `step` seconds covering [start, end) (none when end <= start).
fn bucket_count(start: i64, end: i64, step: i64) -> usize {
    // saturating: start and end may come from a client or the command line
    let span = end.saturating_sub(start).max(0);
    (span / step + (span % step != 0) as i64) as usize
}

impl QueryResult {
    pub fn new(names: &[&str], start: i64, end: i64, step: u32, tier: &str) -> Self {
        let step = step.max(1);
        let nb = bucket_count(start, end, step as i64);
        let series = names
            .iter()
            .map(|n| SeriesResult { name: n.to_string(), scale: 0, aggs: vec![Agg::default(); nb] })
            .collect();
        QueryResult { start, step, nb, tier: tier.to_string(), series }
    }

    #[cfg(test)]
    pub fn find(&self, name: &str) -> Option<&SeriesResult> {
        self.series.iter().find(|s| s.name == name)
    }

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
            sr.aggs.resize(nb, Agg::default());
            sr.aggs[..nb].fill(Agg::default());
        }
    }

    /// Add raw slots (e.g. the in-memory open chunk) into the buckets.
    pub fn add_raw_slots(&mut self, si: usize, start: i64, interval: u32, vals: impl Iterator<Item = i64>, scale: u32) {
        if self.nb == 0 || interval == 0 {
            return;
        }
        let (rstart, step, nb) = (self.start, self.step as i64, self.nb as i64);
        let end = self.end();
        let s = &mut self.series[si];
        if s.scale == 0 {
            s.scale = scale;
        }
        if start >= end {
            return;
        }
        let same_scale = scale == s.scale;
        let to_scale = s.scale;
        let iv = interval as i64;
        for (i, v) in vals.enumerate() {
            if v == MISSING || v == i32::MIN as i64 {
                continue;
            }
            let t = start.saturating_add((i as i64).saturating_mul(iv));
            if t < rstart || t >= end {
                continue;
            }
            let Some(off) = t.checked_sub(rstart) else { continue };
            let b = off.div_euclid(step);
            if b >= nb {
                continue;
            }
            s.aggs[b as usize].add_raw(if same_scale { v } else { rescale(v, scale, to_scale) });
        }
    }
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

/// Reusable session for ascending time-sliced local file queries: lists the tier's
/// chunks once, reuses decode/file buffers across slices, and advances a cursor
/// monotonically so each chunk file is opened and CRC-verified once.
pub struct FileQuerySession {
    dir: PathBuf,
    tier: Tier,
    chunks: Vec<i64>,
    cursor: usize,
    name_idx: Option<std::collections::HashMap<String, usize, sys::FastBuildHasher>>,
    cols: Vec<i64>,
    u: Vec<u64>,
    file_buf: Vec<u8>,
}

impl FileQuerySession {
    pub fn new(root: &Path, tier: Tier, names: &[&str]) -> Self {
        let dir = tier_dir(root, tier.name);
        let chunks = list_chunks(&dir);
        let name_idx = if names.len() > 8 {
            let mut m = std::collections::HashMap::with_capacity_and_hasher(names.len(), sys::FastBuildHasher::default());
            for (i, &n) in names.iter().enumerate() {
                m.entry(n.to_string()).or_insert(i);
            }
            Some(m)
        } else {
            None
        };
        FileQuerySession { dir, tier, chunks, cursor: 0, name_idx, cols: Vec::new(), u: Vec::new(), file_buf: Vec::new() }
    }

    pub fn fill(&mut self, res: &mut QueryResult) {
        if res.nb == 0 || res.series.is_empty() {
            return;
        }
        let end = res.end();
        let step = res.step as i64;
        let chunk_secs = self.tier.chunk_secs as i64;
        // Advance cursor past chunks that end at or before res.start (ascending queries).
        while self.cursor < self.chunks.len() && self.chunks[self.cursor].saturating_add(chunk_secs) <= res.start {
            self.cursor += 1;
        }
        for ci in self.cursor..self.chunks.len() {
            let s = self.chunks[ci];
            if s >= end {
                break;
            }
            if s.saturating_add(chunk_secs) <= res.start {
                continue;
            }
            if read_chunk_into(&self.dir, s, &mut self.file_buf).is_err() {
                continue;
            }
            let Ok(mut cr) = ChunkReader::open(&self.file_buf) else { continue };
            // A CRC-valid header with an absurd start (far from the file name)
            // would overflow the slot times below; it cannot hold real data.
            if !sys::sane_time(cr.start) {
                continue;
            }
            let slots = cr.slots as usize;
            let iv = cr.interval as i64;
            // Precompute the exact slot index range [i_start, i_end) that falls in [res.start, end).
            let iv128 = iv as i128;
            let i_start = if cr.start >= res.start {
                0usize
            } else {
                let diff = res.start as i128 - cr.start as i128;
                let k = (diff + iv128 - 1) / iv128;
                if k >= slots as i128 {
                    continue;
                }
                k as usize
            };
            let i_end = {
                let diff = end as i128 - cr.start as i128;
                if diff <= 0 {
                    continue;
                }
                let k = (diff + iv128 - 1) / iv128;
                (k.min(slots as i128)) as usize
            };
            if i_start >= i_end {
                continue;
            }
            // Compute starting bucket and remainder once; advance without division in the inner loop.
            let t0 = cr.start as i128 + i_start as i128 * iv128;
            let off0 = t0 - res.start as i128;
            if off0 < 0 {
                continue;
            }
            let b0 = (off0 / step as i128) as usize;
            let rem0 = (off0 % step as i128) as i64;
            if b0 >= res.nb {
                continue;
            }
            let one_to_one = iv == step;
            let iv_le_step = iv <= step;
            // the next slot's bucket and offset in it, without a division per slot
            let advance = |b: &mut usize, rem: &mut i64| {
                *rem += iv;
                if *rem >= step {
                    if iv_le_step {
                        *rem -= step;
                        *b += 1;
                    } else {
                        *b += (*rem / step) as usize;
                        *rem %= step;
                    }
                }
            };
            while let Ok(Some(e)) = cr.next_entry() {
                let si = match &self.name_idx {
                    Some(m) => match m.get(e.name.as_ref()) {
                        Some(&i) => i,
                        None => continue,
                    },
                    None => match res.series.iter().position(|r| r.name == e.name.as_ref()) {
                        Some(i) => i,
                        None => continue,
                    },
                };
                self.cols.resize(slots * e.ncols, 0);
                if decode_entry(&e, &mut self.cols, slots, &mut self.u).is_err() {
                    continue;
                }
                let sr = &mut res.series[si];
                if sr.scale == 0 {
                    sr.scale = e.scale;
                }
                let same_scale = e.scale == sr.scale;
                let to_scale = sr.scale;
                let aggs = &mut sr.aggs;
                let nb = res.nb;
                if cr.kind == Kind::Raw {
                    if one_to_one && same_scale {
                        let count = (i_end - i_start).min(nb - b0);
                        for (v, agg) in self.cols[i_start..i_start + count].iter().zip(&mut aggs[b0..b0 + count]) {
                            if *v != MISSING {
                                agg.add_raw(*v);
                            }
                        }
                    } else if same_scale && step % iv == 0 {
                        // a whole number of slots per bucket: after the first
                        // (partial) bucket, every bucket takes step / iv slots,
                        // so fold each run into its bucket in registers (the
                        // same additions, in the same order)
                        let per = (step / iv) as usize;
                        let mut take = ((step - rem0 + iv - 1) / iv) as usize;
                        let mut i = i_start;
                        let mut b = b0;
                        while i < i_end && b < nb {
                            let n = take.min(i_end - i);
                            let agg = &mut aggs[b];
                            let (mut cnt, mut lo, mut hi, mut sum) = (agg.n, agg.min, agg.max, agg.sum);
                            for &v in &self.cols[i..i + n] {
                                if v != MISSING {
                                    cnt += 1;
                                    lo = lo.min(v);
                                    hi = hi.max(v);
                                    sum += v as f64;
                                }
                            }
                            *agg = Agg { n: cnt, min: lo, max: hi, sum };
                            i += n;
                            b += 1;
                            take = per;
                        }
                    } else {
                        let mut b = b0;
                        let mut rem = rem0;
                        for &v in &self.cols[i_start..i_end] {
                            if b >= nb {
                                break;
                            }
                            if v != MISSING {
                                aggs[b].add_raw(if same_scale { v } else { rescale(v, e.scale, to_scale) });
                            }
                            advance(&mut b, &mut rem);
                        }
                    }
                } else {
                    let cn = &self.cols[COL_N * slots..];
                    let cmin = &self.cols[COL_MIN * slots..];
                    let cavg = &self.cols[COL_AVG * slots..];
                    let cmax = &self.cols[COL_MAX * slots..];
                    let mut b = b0;
                    let mut rem = rem0;
                    for i in i_start..i_end {
                        if b >= nb {
                            break;
                        }
                        let n = cn[i];
                        if n != MISSING && n > 0 {
                            if same_scale {
                                aggs[b].add_rollup(n, cmin[i], cavg[i], cmax[i]);
                            } else {
                                aggs[b].add_rollup(
                                    n,
                                    rescale(cmin[i], e.scale, to_scale),
                                    rescale(cavg[i], e.scale, to_scale),
                                    rescale(cmax[i], e.scale, to_scale),
                                );
                            }
                        }
                        advance(&mut b, &mut rem);
                    }
                }
            }
        }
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
        let p = base.join(format!(
            "bedside-test-{tag}-{}-{}-{}",
            std::process::id(),
            sys::mono_ns(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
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
        rollup_into(&mut s, root, &tiers.m1, day, 1, &[RawSeries { name: "x", scale: 1, vals: &vals }], None).unwrap();
        rollup_into(&mut s, root, &tiers.m15, day, 1, &[RawSeries { name: "x", scale: 1, vals: &vals }], None).unwrap();
        for (i, v) in vals.iter_mut().enumerate() {
            *v = if i < 600 { MISSING } else { 50 };
        }
        rollup_into(
            &mut s,
            root,
            &tiers.m1,
            day + 3600,
            1,
            &[RawSeries { name: "x", scale: 1, vals: &vals }, RawSeries { name: "y", scale: 10, vals: &vals }],
            None,
        )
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
    fn a_batch_changes_nothing_until_flush_then_renames_everything() {
        let root = TmpDir::new("batch");
        let refd = TmpDir::new("batchref");
        let root = &root.0;
        let mut s = Scratch::new();
        let tiers = Tiers::default();
        let day: i64 = 1_796_515_200;
        let vals: Vec<i64> = (0..3600).collect();
        let raw = [RawSeries { name: "x", scale: 1, vals: &vals }];
        for k in 0..2 {
            rollup_into(&mut s, &refd.0, &tiers.m1, day + k * 3600, 1, &raw, None).unwrap();
            rollup_into(&mut s, &refd.0, &tiers.m15, day + k * 3600, 1, &raw, None).unwrap();
        }
        let m1 = tier_dir(root, "1m");
        let name = chunk_name(day);
        {
            // dropped without a flush: no chunk, no temp file left
            let mut b = Batch::new(root);
            rollup_into(&mut s, root, &tiers.m1, day, 1, &raw, Some(&mut b)).unwrap();
            assert!(!m1.join(&name).exists());
        }
        assert!(list_chunks(&m1).is_empty());
        assert!(!m1.join(format!(".tmp-{name}")).exists());
        let mut b = Batch::new(root);
        for k in 0..2 {
            rollup_into(&mut s, root, &tiers.m1, day + k * 3600, 1, &raw, Some(&mut b)).unwrap();
            rollup_into(&mut s, root, &tiers.m15, day + k * 3600, 1, &raw, Some(&mut b)).unwrap();
        }
        assert_eq!(b.pending.len(), 2); // one file per tier, rewritten
        assert!(!m1.join(&name).exists());
        b.flush().unwrap();
        assert!(b.pending.is_empty());
        for (tn, cs) in [("1m", day), ("15m", tiers.m15.chunk_start(day))] {
            assert_eq!(read_chunk(&tier_dir(root, tn), cs).unwrap(), read_chunk(&tier_dir(&refd.0, tn), cs).unwrap());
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
    fn merge_buckets_folds_1m_into_15m() {
        let root = TmpDir::new("merge");
        let mut scratch = Scratch::new();
        let tiers = Tiers::default();
        let start: i64 = 1_796_601_600;
        let mut n = [60i64; 30];
        let mn: Vec<i64> = (0..30).collect();
        let av: Vec<i64> = (10..40).collect();
        let mx: Vec<i64> = (100..130).collect();
        n[5] = 0;
        let bs = [BucketSeries { name: "cpu", scale: 10, start, interval: 60, n: &n, min: &mn, avg: &av, max: &mx }];
        merge_buckets(&mut scratch, &root.0, &tiers.m15, &bs, None).unwrap();
        let mut res = QueryResult::new(&["cpu"], start, start + 1800, 900, "15m");
        query_files(&root.0, &tiers.m15, &mut res);
        let s = res.find("cpu").unwrap();
        assert_eq!(s.aggs[0].n, 14 * 60);
        assert_eq!(s.aggs[0].min, 0);
        assert_eq!(s.aggs[0].max, 114);
        assert_eq!(s.aggs[1].n, 15 * 60);
        assert_eq!(s.aggs[1].max, 129);
        let want = (255 - 15) as f64 / 14.0;
        assert!((s.aggs[0].sum / s.aggs[0].n as f64 - want).abs() <= 0.5);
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
}
