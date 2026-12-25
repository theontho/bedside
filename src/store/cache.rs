use super::*;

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
    pub(super) map: std::collections::HashMap<PathBuf, CachedChunk, sys::FastBuildHasher>,
    /// Sorted chunk start times per tier directory, valid while `seen` holds a
    /// present generation (`Some(Some(_))`).
    pub(super) tier_chunks: Vec<(PathBuf, std::sync::Arc<[i64]>)>,
    pub(super) bytes: usize,
    pub(super) cap: usize,
    /// queries begun; a chunk's `used` is the last one that read it
    pub(super) tick: u64,
    /// the generation the contents are valid for; None: unknown (cleared
    /// at the next `begin`)
    pub(super) seen: Option<Generation>,
    pub hits: u64,
    pub misses: u64,
    #[cfg(test)]
    pub(super) tier_list_hits: u64,
    #[cfg(test)]
    pub(super) tier_list_misses: u64,
    #[cfg(test)]
    pub(super) chunk_stats: u64,
}

pub(super) struct CachedChunk {
    /// length and modification time of the file read
    pub(super) stamp: (u64, Option<std::time::SystemTime>),
    /// the whole file, CRC verified
    pub(super) data: Box<[u8]>,
    pub(super) kind: Kind,
    pub(super) start: i64,
    pub(super) interval: u32,
    pub(super) slots: u32,
    /// in file order, up to the first that does not parse (as ChunkReader)
    pub(super) entries: Vec<CachedEntry>,
    /// memory held: the file, the entries and the values decoded
    pub(super) bytes: usize,
    pub(super) used: u64,
    /// monotonic timestamp (`sys::mono_ns`) of the last insert or cache hit
    pub(super) last_used_ns: u64,
}

pub(super) struct CachedEntry {
    pub(super) name: Box<str>,
    pub(super) scale: u32,
    pub(super) ncols: usize,
    /// the encoded columns: data[body.0..body.1]
    pub(super) body: (usize, usize),
    pub(super) vals: Decoded,
}

pub(super) fn fits_i32(vals: &[i64]) -> bool {
    const LO: i64 = i32::MIN as i64 + 1;
    const HI: i64 = i32::MAX as i64;
    vals.iter().all(|&v| v == MISSING || (LO..=HI).contains(&v))
}

pub(super) enum Decoded {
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
    pub(super) fn from_i64(vals: &[i64]) -> Self {
        if fits_i32(vals) {
            Self::I32(vals.iter().map(|&v| if v == MISSING { NONE32 } else { v as i32 }).collect())
        } else {
            Self::I64(vals.to_vec().into_boxed_slice())
        }
    }

    pub(super) fn bytes(&self) -> usize {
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
    pub(super) fn load(path: &Path) -> Option<CachedChunk> {
        use std::io::Read;
        const MAX: usize = 256 << 20;
        let mut f = std::fs::File::open(path).ok()?;
        // the file read: chunk files are replaced by rename, never written
        // in place
        let m = f.metadata().ok()?;
        // +1 avoids read_to_end doubling the Vec on its final 0-byte EOF probe
        let mut data = Vec::with_capacity((m.len() as usize).min(MAX).saturating_add(1));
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

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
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
    pub(super) fn tier_chunks(&mut self, dir: &Path) -> std::sync::Arc<[i64]> {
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
    pub(super) fn lookup(&mut self, path: &Path) -> bool {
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

    pub(super) fn insert(&mut self, path: PathBuf, mut c: CachedChunk) {
        c.used = self.tick;
        c.last_used_ns = sys::mono_ns();
        self.bytes += c.bytes;
        if let Some(old) = self.map.insert(path, c) {
            self.bytes -= old.bytes;
        }
    }

    /// Drop the chunks least recently read until `need` more bytes fit,
    /// never one this query read; false when they would still not fit.
    pub(super) fn make_room(&mut self, need: usize) -> bool {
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
    let owned: Vec<String> = if res.series.len() > 8 { res.series.iter().map(|s| s.name.clone()).collect() } else { Vec::new() };
    let names: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut sess = FileQuerySession::new(root, *tier, &names);
    sess.fill(res);
}
