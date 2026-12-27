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

/// Hard upper bound for the interned series-name pool and per-chunk name
/// catalog (4 MiB). Normal 2 GiB stores use ~200 KiB (~20× below this cap);
/// ephemeral/adversarial series churn resets the catalog before it can leak.
pub(super) const CATALOG_CAP: usize = 4 << 20;

/// Default idle lifetime of a cached chunk before periodic eviction (5 min).
pub const CACHE_IDLE_TTL_NS: u64 = 5 * 60 * 1_000_000_000;

/// Compact file identity used to detect chunk rewrites when `generation` is
/// absent or when a writer races a cache miss before bumping `generation`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct FileStamp {
    pub(super) len: u64,
    pub(super) modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    pub(super) ino: u64,
}

impl FileStamp {
    pub(super) fn of(m: &std::fs::Metadata) -> Self {
        FileStamp {
            len: m.len(),
            modified: m.modified().ok(),
            #[cfg(unix)]
            ino: std::os::unix::fs::MetadataExt::ino(m),
        }
    }

    pub(super) fn stat(path: &Path) -> Option<Self> {
        std::fs::metadata(path).ok().map(|m| Self::of(&m))
    }
}

/// Compact chunk identifier: `(interned tier directory id, chunk start time)`.
pub(super) type ChunkKey = (u32, i64);

/// Interns series names into compact `u32` IDs shared across cached chunks
/// and the per-chunk name catalog.
#[derive(Default)]
pub(super) struct NamePool {
    names: Vec<std::sync::Arc<str>>,
    index: std::collections::HashMap<std::sync::Arc<str>, u32, sys::FastBuildHasher>,
    bytes: usize,
    epoch: u64,
}

impl NamePool {
    pub(super) fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.index.get(name) {
            return id;
        }
        let id = self.names.len() as u32;
        let arc: std::sync::Arc<str> = std::sync::Arc::from(name);
        self.bytes += name.len() + std::mem::size_of::<std::sync::Arc<str>>() * 2 + std::mem::size_of::<u32>();
        self.names.push(std::sync::Arc::clone(&arc));
        self.index.insert(arc, id);
        id
    }

    pub(super) fn get(&self, name: &str) -> Option<u32> {
        self.index.get(name).copied()
    }

    pub(super) fn name(&self, id: u32) -> &str {
        &self.names[id as usize]
    }

    pub(super) fn len(&self) -> usize {
        self.names.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn clear(&mut self) {
        self.names.clear();
        self.index.clear();
        self.bytes = 0;
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub(super) fn clear_and_shrink(&mut self) {
        self.names = Vec::new();
        self.index = Default::default();
        self.bytes = 0;
        self.epoch = self.epoch.wrapping_add(1);
    }
}

/// Deduplicated series-name list for a chunk: `ordered` preserves file order
/// (including any duplicate series entries) and `sorted` supports O(log S)
/// negative-lookup membership tests.
pub(super) struct NameList {
    pub(super) ordered: Box<[u32]>,
    pub(super) sorted: Box<[u32]>,
}

impl NameList {
    pub(super) fn contains(&self, sid: u32) -> bool {
        self.sorted.binary_search(&sid).is_ok()
    }

    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + std::mem::size_of_val(&*self.ordered) + std::mem::size_of_val(&*self.sorted)
    }
}

fn hash_u32s(ids: &[u32]) -> u64 {
    use std::hash::BuildHasher;
    sys::FastBuildHasher::default().hash_one(ids)
}

pub(super) struct ChunkNames {
    pub(super) stamp: FileStamp,
    pub(super) list: std::sync::Arc<NameList>,
}

/// Decoded series cached across queries under a bounded memory budget (`cap`).
///
/// Instead of retaining whole compressed chunk files (1–3.6 MiB each), the
/// cache stores only per-`(chunk, series)` decoded columns plus compact chunk
/// metadata and a hash-consed per-chunk series-name catalog. When a single wide
/// chunk's decoded columns overflow `cap` during a multi-slice query, at most
/// one compressed chunk buffer (`last_raw`) is retained within `cap` so
/// consecutive slices against that chunk avoid re-opening, re-reading, and
/// re-CRC32ing it.
///
/// Eviction is LRU at `(chunk, series)` granularity, never evicting entries
/// touched by the current query (`used == tick`), so a query larger than `cap`
/// retains its first working set instead of thrashing.
///
/// Valid while the generation stays what `begin` saw last (the daemon's own
/// writes go through `changed`); when `generation` is absent or unknown, each
/// chunk is also checked against its file's stamp.
pub struct ChunkCache {
    /// Interned tier directories `(dir_path, needs_catalog_prune)`.
    pub(super) dirs: Vec<(PathBuf, bool)>,
    pub(super) chunks: std::collections::HashMap<ChunkKey, CachedChunk, sys::FastBuildHasher>,
    /// Optional 1-chunk compressed buffer kept inside `cap` when a single wide
    /// chunk overflows `cap`, avoiding repeated open/read/CRC across slices.
    pub(super) last_raw: Option<LastRawChunk>,
    /// Sorted chunk start times per tier directory, valid while `seen` holds a
    /// present generation (`Some(Some(_))`).
    pub(super) tier_chunks: Vec<(PathBuf, std::sync::Arc<[i64]>)>,
    /// Shared string interner and hash-consed per-chunk series-name catalog
    /// (used both for O(log S) negative lookups and cached `Db::names_in`).
    pub(super) names: NamePool,
    pub(super) name_lists: std::collections::HashMap<u64, Vec<std::sync::Arc<NameList>>, sys::FastBuildHasher>,
    pub(super) name_lists_bytes: usize,
    pub(super) name_catalog: std::collections::HashMap<ChunkKey, ChunkNames, sys::FastBuildHasher>,
    pub(super) last_catalog_used_ns: u64,
    pub(super) bytes: usize,
    pub(super) cap: usize,
    /// Queries begun; an entry's `used` is the last query that read it.
    pub(super) tick: u64,
    /// The generation the contents are valid for; None: unknown (cleared at
    /// the next `begin`).
    pub(super) seen: Option<Generation>,
    pub hits: u64,
    pub misses: u64,
    #[cfg(test)]
    pub(super) tier_list_hits: u64,
    #[cfg(test)]
    pub(super) tier_list_misses: u64,
    #[cfg(test)]
    pub(super) chunk_stats: u64,
    #[cfg(test)]
    pub(crate) name_catalog_hits: u64,
    #[cfg(test)]
    pub(crate) name_catalog_misses: u64,
    #[cfg(test)]
    pub(super) catalog_cap: usize,
}

pub(super) struct CachedDecoded {
    pub(super) scale: u32,
    pub(super) vals: Decoded,
}

pub(super) enum CachedEntryVals {
    One(CachedDecoded),
    Many(Box<[CachedDecoded]>),
}

impl CachedEntryVals {
    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::One(d) => d.vals.bytes(),
            Self::Many(ds) => std::mem::size_of_val(&**ds) + ds.iter().map(|d| d.vals.bytes()).sum::<usize>(),
        }
    }

    pub(super) fn slice(&self) -> &[CachedDecoded] {
        match self {
            Self::One(d) => std::slice::from_ref(d),
            Self::Many(ds) => ds,
        }
    }
}

pub(super) struct CachedSeries {
    pub(super) vals: CachedEntryVals,
    pub(super) bytes: usize,
    pub(super) used: u64,
    pub(super) last_used_ns: u64,
}

/// Fixed per-series map overhead accounted against `ChunkCache::cap`.
pub(super) const SERIES_OVERHEAD: usize = std::mem::size_of::<(u32, CachedSeries)>();

/// Fixed per-chunk metadata overhead accounted against `ChunkCache::cap`.
pub(super) const CHUNK_META_OVERHEAD: usize = std::mem::size_of::<(ChunkKey, CachedChunk)>();

pub(super) struct CachedChunk {
    pub(super) stamp: FileStamp,
    pub(super) kind: Kind,
    pub(super) start: i64,
    pub(super) interval: u32,
    pub(super) slots: u32,
    pub(super) names: std::sync::Arc<NameList>,
    pub(super) series: std::collections::HashMap<u32, CachedSeries, sys::FastBuildHasher>,
    pub(super) meta_bytes: usize,
    pub(super) used: u64,
    /// Lower bound on `s.used` across `self.series` (recomputed lazily during eviction).
    pub(super) min_series_used: u64,
    pub(super) last_used_ns: u64,
}

#[derive(Clone, Copy)]
pub(super) struct RawEntry {
    pub(super) sid: u32,
    pub(super) scale: u32,
    pub(super) ncols: usize,
    pub(super) body: (usize, usize),
}

pub(super) struct LastRawChunk {
    pub(super) key: ChunkKey,
    pub(super) stamp: FileStamp,
    pub(super) kind: Kind,
    pub(super) start: i64,
    pub(super) interval: u32,
    pub(super) slots: u32,
    pub(super) data: Box<[u8]>,
    pub(super) entries: Box<[RawEntry]>,
    pub(super) bytes: usize,
    pub(super) used: u64,
    pub(super) last_used_ns: u64,
}

pub(super) fn fits_i32(vals: &[i64]) -> bool {
    const LO: i64 = i32::MIN as i64 + 1;
    const HI: i64 = i32::MAX as i64;
    vals.iter().all(|&v| v == MISSING || (LO..=HI).contains(&v))
}

pub(super) enum Decoded {
    /// does not decode: skipped, as an uncached read skips it
    Bad,
    /// compact columns (ncols * slots values, column-major; `NONE32` = `MISSING`)
    I32(Box<[i32]>),
    /// full-width columns when any non-missing value is outside `(i32::MIN + 1)..=i32::MAX`
    I64(Box<[i64]>),
}

impl Decoded {
    pub(super) fn from_i64(vals: &[i64]) -> Self {
        if fits_i32(vals) {
            Self::I32(vals.iter().map(|&v| if v == MISSING { NONE32 } else { v as i32 }).collect())
        } else {
            Self::I64(vals.to_vec().into_boxed_slice())
        }
    }

    pub(super) fn encoded_bytes(vals: &[i64]) -> (bool, usize) {
        let compact = fits_i32(vals);
        let bytes = vals.len() * if compact { std::mem::size_of::<i32>() } else { std::mem::size_of::<i64>() };
        (compact, bytes)
    }

    pub(super) fn bytes(&self) -> usize {
        match self {
            Decoded::Bad => 0,
            Decoded::I32(v) => std::mem::size_of_val(&**v),
            Decoded::I64(v) => std::mem::size_of_val(&**v),
        }
    }
}

impl ChunkCache {
    pub fn new(cap: usize) -> Self {
        ChunkCache {
            dirs: Vec::new(),
            chunks: Default::default(),
            last_raw: None,
            tier_chunks: Vec::new(),
            names: NamePool::default(),
            name_lists: Default::default(),
            name_lists_bytes: 0,
            name_catalog: Default::default(),
            last_catalog_used_ns: 0,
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
            #[cfg(test)]
            name_catalog_hits: 0,
            #[cfg(test)]
            name_catalog_misses: 0,
            #[cfg(test)]
            catalog_cap: CATALOG_CAP,
        }
    }

    /// Memory held (bytes).
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn clear(&mut self) {
        self.dirs.clear();
        self.chunks.clear();
        self.last_raw = None;
        self.tier_chunks.clear();
        self.name_catalog.clear();
        self.name_lists.clear();
        self.name_lists_bytes = 0;
        self.names.clear();
        self.bytes = 0;
    }

    /// Approximate bytes held by the series-name interner, hash-consed name
    /// lists, and per-chunk name catalog.
    pub(super) fn catalog_bytes(&self) -> usize {
        self.names.bytes() + self.name_lists_bytes + self.name_catalog.len() * std::mem::size_of::<(ChunkKey, ChunkNames)>()
    }

    fn catalog_cap(&self) -> usize {
        #[cfg(test)]
        {
            self.catalog_cap
        }
        #[cfg(not(test))]
        {
            CATALOG_CAP
        }
    }

    /// Enforce `CATALOG_CAP` BEFORE interning new series names so ephemeral
    /// series churn can never grow metadata memory without bound or cause
    /// perpetual catalog thrash when `!chunks.is_empty()`.
    ///
    /// Returns `true` when `self.names` (along with any `chunks`/`last_raw`
    /// referencing its IDs) was reset, signalling callers holding `sid`s to
    /// re-resolve them.
    pub(super) fn enforce_catalog_cap(&mut self) -> bool {
        let cap = self.catalog_cap();
        if self.catalog_bytes() <= cap {
            return false;
        }
        self.name_catalog.clear();
        self.name_lists.clear();
        self.name_lists_bytes = 0;
        if self.names.bytes() > cap / 2 || (self.chunks.is_empty() && self.last_raw.is_none()) {
            self.chunks.clear();
            self.last_raw = None;
            self.bytes = 0;
            self.names.clear();
            return true;
        }
        false
    }

    /// Debug-only byte-accounting invariant check: `self.bytes` must equal the
    /// exact sum of cached chunk metadata, decoded series, and `last_raw`, and
    /// must never exceed `self.cap`.
    pub(super) fn debug_assert_accounting(&self) {
        #[cfg(debug_assertions)]
        {
            let mut sum = self.last_raw.as_ref().map_or(0, |r| r.bytes);
            for c in self.chunks.values() {
                debug_assert!(c.series.len() <= c.names.sorted.len());
                sum += c.meta_bytes;
                for s in c.series.values() {
                    debug_assert_eq!(s.bytes, s.vals.bytes() + SERIES_OVERHEAD);
                    sum += s.bytes;
                }
            }
            debug_assert_eq!(self.bytes, sum, "ChunkCache byte accounting drifted");
            debug_assert!(self.bytes <= self.cap, "ChunkCache exceeded cap: {} > {}", self.bytes, self.cap);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty() && self.last_raw.is_none()
    }

    pub(super) fn trust_generation(&self) -> bool {
        matches!(self.seen, Some(Some(_)))
    }

    pub(super) fn dir_id(&mut self, dir: &Path) -> u32 {
        if let Some(i) = self.dirs.iter().position(|(d, _)| d == dir) {
            return i as u32;
        }
        let id = self.dirs.len() as u32;
        self.dirs.push((dir.to_path_buf(), false));
        id
    }

    pub(super) fn find_dir_id(&self, dir: &Path) -> Option<u32> {
        self.dirs.iter().position(|(d, _)| d == dir).map(|i| i as u32)
    }

    fn key_of_path(&self, path: &Path) -> Option<ChunkKey> {
        let parent = path.parent()?;
        let s = path.file_name()?.to_str().and_then(parse_chunk_name)?;
        Some((self.find_dir_id(parent)?, s))
    }

    pub(super) fn intern_name_list(&mut self, ordered: &[u32]) -> std::sync::Arc<NameList> {
        let h = hash_u32s(ordered);
        let bucket = self.name_lists.entry(h).or_default();
        if let Some(existing) = bucket.iter().find(|nl| &*nl.ordered == ordered) {
            return std::sync::Arc::clone(existing);
        }
        let mut sorted = ordered.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let nl = std::sync::Arc::new(NameList { ordered: ordered.into(), sorted: sorted.into_boxed_slice() });
        self.name_lists_bytes += nl.bytes();
        bucket.push(std::sync::Arc::clone(&nl));
        nl
    }

    pub(super) fn put_name_catalog(&mut self, key: ChunkKey, stamp: FileStamp, list: std::sync::Arc<NameList>, now_ns: u64) {
        self.last_catalog_used_ns = now_ns;
        self.name_catalog.insert(key, ChunkNames { stamp, list });
    }

    /// Record the series names of a freshly written chunk (e.g. right after
    /// `Db::store_files` seals an hour) so `names_in` never needs to re-read it.
    pub(crate) fn record_chunk_names<'a>(&mut self, dir: &Path, start: i64, names: impl Iterator<Item = &'a str>) {
        if !self.trust_generation() {
            return;
        }
        let mut path = PathBuf::with_capacity(dir.as_os_str().len() + 32);
        chunk_path_into(dir, start, &mut path);
        let Some(stamp) = FileStamp::stat(&path) else { return };
        self.enforce_catalog_cap();
        let sids: Vec<u32> = names.map(|n| self.names.intern(n)).collect();
        let list = self.intern_name_list(&sids);
        let key = (self.dir_id(dir), start);
        self.put_name_catalog(key, stamp, list, sys::mono_ns());
    }

    /// Drop entries not read for at least `ttl_ns` as of `now_ns` (monotonic
    /// nanoseconds from `sys::mono_ns`), shrinking the maps when empty.
    /// Returns the number of cached bytes freed.
    pub fn evict_idle(&mut self, now_ns: u64, ttl_ns: u64) -> usize {
        let before = self.bytes;
        if let Some(raw) = &self.last_raw
            && now_ns.saturating_sub(raw.last_used_ns) >= ttl_ns
        {
            self.bytes -= raw.bytes;
            self.last_raw = None;
        }
        let bytes = &mut self.bytes;
        self.chunks.retain(|_, c| {
            c.series.retain(|_, s| {
                if now_ns.saturating_sub(s.last_used_ns) >= ttl_ns {
                    *bytes -= s.bytes;
                    false
                } else {
                    true
                }
            });
            if c.series.is_empty() && now_ns.saturating_sub(c.last_used_ns) >= ttl_ns {
                *bytes -= c.meta_bytes;
                false
            } else {
                true
            }
        });
        if self.chunks.is_empty() && self.last_raw.is_none() {
            if self.chunks.capacity() > 0 {
                self.chunks.shrink_to_fit();
            }
            let catalog_idle = now_ns.saturating_sub(self.last_catalog_used_ns) >= ttl_ns;
            if (before > 0 || catalog_idle) && !self.tier_chunks.is_empty() {
                self.tier_chunks.clear();
                self.tier_chunks.shrink_to_fit();
            }
            let has_meta = !self.name_catalog.is_empty() || !self.name_lists.is_empty() || !self.names.is_empty() || !self.dirs.is_empty();
            if has_meta && catalog_idle {
                self.name_catalog = Default::default();
                self.name_lists = Default::default();
                self.name_lists_bytes = 0;
                self.names.clear_and_shrink();
                self.dirs = Vec::new();
            }
        }
        self.debug_assert_accounting();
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
        if paths.is_empty() {
            for (_, dirty) in &mut self.dirs {
                *dirty = true;
            }
        } else {
            for p in paths {
                if let Some(key) = self.key_of_path(p) {
                    self.remove_chunk(key);
                    self.name_catalog.remove(&key);
                }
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

    /// Remove a chunk and all of its cached decoded series (and `last_raw` if
    /// matching) from the data cache.
    pub(super) fn remove_chunk(&mut self, key: ChunkKey) {
        if let Some(c) = self.chunks.remove(&key) {
            for (_, s) in c.series {
                self.bytes -= s.bytes;
            }
            self.bytes -= c.meta_bytes;
        }
        if self.last_raw.as_ref().is_some_and(|r| r.key == key) {
            let r = self.last_raw.take().expect("checked");
            self.bytes -= r.bytes;
        }
    }

    /// Sorted chunk start times for tier directory `dir`. Cached across
    /// queries while `generation` is present and unchanged (only when directory
    /// enumeration succeeds); falls back to `list_chunks` when `generation` is
    /// absent or unknown.
    pub(super) fn tier_chunks(&mut self, dir: &Path) -> std::sync::Arc<[i64]> {
        if !self.trust_generation() {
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
                if let Some(did) = self.find_dir_id(dir)
                    && self.dirs[did as usize].1
                {
                    self.dirs[did as usize].1 = false;
                    self.prune_dir(did, &v);
                }
                let chunks: std::sync::Arc<[i64]> = v.into();
                self.tier_chunks.push((dir.to_path_buf(), std::sync::Arc::clone(&chunks)));
                chunks
            }
            Err(_) => std::sync::Arc::from([]),
        }
    }

    /// Remove deleted chunks of `dir_id` from `chunks`, `last_raw`, and
    /// `name_catalog` after retention ran.
    fn prune_dir(&mut self, dir_id: u32, live: &[i64]) {
        self.name_catalog.retain(|&(d, s), _| d != dir_id || live.binary_search(&s).is_ok());
        if self.last_raw.as_ref().is_some_and(|r| r.key.0 == dir_id && live.binary_search(&r.key.1).is_err()) {
            let r = self.last_raw.take().expect("checked");
            self.bytes -= r.bytes;
        }
        let bytes = &mut self.bytes;
        self.chunks.retain(|&(d, s), c| {
            if d == dir_id && live.binary_search(&s).is_err() {
                for cs in c.series.values() {
                    *bytes -= cs.bytes;
                }
                *bytes -= c.meta_bytes;
                false
            } else {
                true
            }
        });
    }

    /// Return the series names in chunk `(dir, s)`, reading only on catalog miss
    /// (or stamp mismatch when `generation` is absent).
    pub(super) fn chunk_names(
        &mut self,
        dir: &Path,
        dir_id: u32,
        s: i64,
        now_ns: u64,
        path_buf: &mut PathBuf,
        buf: &mut Vec<u8>,
    ) -> Option<std::sync::Arc<NameList>> {
        let key = (dir_id, s);
        let trust = self.trust_generation();
        if let Some(cn) = self.name_catalog.get(&key) {
            if trust {
                #[cfg(test)]
                {
                    self.name_catalog_hits += 1;
                }
                let list = std::sync::Arc::clone(&cn.list);
                self.last_catalog_used_ns = now_ns;
                return Some(list);
            }
            chunk_path_into(dir, s, path_buf);
            if FileStamp::stat(path_buf) == Some(cn.stamp) {
                #[cfg(test)]
                {
                    self.name_catalog_hits += 1;
                }
                let list = std::sync::Arc::clone(&cn.list);
                self.last_catalog_used_ns = now_ns;
                return Some(list);
            }
            self.name_catalog.remove(&key);
        }
        #[cfg(test)]
        {
            self.name_catalog_misses += 1;
        }
        chunk_path_into(dir, s, path_buf);
        let stamp = read_chunk_path_stamped(path_buf, buf).ok()?;
        let mut cr = ChunkReader::open(buf).ok()?;
        self.enforce_catalog_cap();
        let mut sids = Vec::with_capacity(cr.nseries.min(4096) as usize);
        while let Ok(Some(e)) = cr.next_entry() {
            sids.push(self.names.intern(&e.name));
        }
        let list = self.intern_name_list(&sids);
        self.put_name_catalog(key, stamp, std::sync::Arc::clone(&list), now_ns);
        Some(list)
    }

    pub(super) fn insert_series(&mut self, key: ChunkKey, sid: u32, vals: CachedEntryVals, now_ns: u64) -> bool {
        let added = vals.bytes() + SERIES_OVERHEAD;
        // Replace any existing entry's size cleanly (should not happen on normal miss).
        let old_bytes = self.chunks.get(&key).and_then(|c| c.series.get(&sid)).map_or(0, |s| s.bytes);
        let net = added.saturating_sub(old_bytes);
        if net > 0 && !self.make_room(net) {
            return false;
        }
        let Some(c) = self.chunks.get_mut(&key) else {
            return false;
        };
        c.used = self.tick;
        c.last_used_ns = now_ns;
        c.min_series_used = c.min_series_used.min(self.tick);
        if let Some(old) = c.series.insert(sid, CachedSeries { vals, bytes: added, used: self.tick, last_used_ns: now_ns }) {
            self.bytes -= old.bytes;
        }
        self.bytes += added;
        self.debug_assert_accounting();
        true
    }

    /// Ensure metadata for `key` is present in `self.chunks` (evicting older
    /// entries if needed). Returns `true` if `key` is now in `self.chunks`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn ensure_chunk_meta(
        &mut self,
        key: ChunkKey,
        stamp: FileStamp,
        kind: Kind,
        start: i64,
        interval: u32,
        slots: u32,
        names: std::sync::Arc<NameList>,
        now_ns: u64,
    ) -> bool {
        if let Some(c) = self.chunks.get_mut(&key) {
            if c.stamp == stamp {
                c.used = self.tick;
                c.last_used_ns = now_ns;
                return true;
            }
            self.remove_chunk(key);
        }
        if !self.make_room(CHUNK_META_OVERHEAD) {
            return false;
        }
        self.chunks.insert(
            key,
            CachedChunk {
                stamp,
                kind,
                start,
                interval,
                slots,
                names,
                series: Default::default(),
                meta_bytes: CHUNK_META_OVERHEAD,
                used: self.tick,
                min_series_used: u64::MAX,
                last_used_ns: now_ns,
            },
        );
        self.bytes += CHUNK_META_OVERHEAD;
        true
    }

    /// Fast check whether `need` bytes can fit (either immediately or by
    /// evicting at least one entry from an earlier query). Avoids entry-header
    /// interning and catalog work on cache misses once the current query has
    /// already filled `cap`.
    pub(super) fn can_fit_any(&self, need: usize) -> bool {
        if need > self.cap {
            return false;
        }
        if self.bytes.saturating_add(need) <= self.cap {
            return true;
        }
        if self.last_raw.as_ref().is_some_and(|r| r.used < self.tick) {
            return true;
        }
        self.chunks.values().any(|c| c.min_series_used < self.tick || (c.series.is_empty() && c.used < self.tick))
    }

    /// Retain `raw` as the single overflow compressed chunk buffer if it fits
    /// within half of `self.cap`, evicting older entries and (if needed)
    /// decoded entries of `raw.key` itself, but never evicting *other* chunks
    /// touched by the current query.
    pub(super) fn install_last_raw(&mut self, raw: LastRawChunk) {
        if raw.bytes.saturating_mul(2) > self.cap {
            return;
        }
        if let Some(old) = self.last_raw.take() {
            self.bytes -= old.bytes;
        }
        let need = raw.bytes;
        let _ = self.make_room(need);
        // If `raw.key` itself filled `cap` during this query, trim decoded
        // series of `raw.key` only so the raw buffer fits inside `cap`.
        if self.bytes.saturating_add(need) > self.cap
            && let Some(c) = self.chunks.get_mut(&raw.key)
        {
            while self.bytes.saturating_add(need) > self.cap {
                let Some(&sid) = c.series.keys().next() else { break };
                if let Some(cs) = c.series.remove(&sid) {
                    self.bytes -= cs.bytes;
                }
            }
            if c.series.is_empty() {
                c.min_series_used = u64::MAX;
            }
        }
        if self.bytes.saturating_add(need) > self.cap {
            return;
        }
        self.bytes += raw.bytes;
        self.last_raw = Some(raw);
        self.debug_assert_accounting();
    }

    /// Drop the entries least recently read until `need` more bytes fit, never
    /// evicting anything this query read; false when they would still not fit.
    pub(super) fn make_room(&mut self, need: usize) -> bool {
        if need > self.cap {
            return false;
        }
        while self.bytes.saturating_add(need) > self.cap {
            if let Some(raw) = &self.last_raw
                && raw.used < self.tick
            {
                let r = self.last_raw.take().expect("checked");
                self.bytes -= r.bytes;
                continue;
            }
            // Find the chunk with the oldest evictable series (`min_series_used < tick`).
            let mut best: Option<(ChunkKey, u64)> = None;
            for (&k, c) in &self.chunks {
                if !c.series.is_empty() && c.min_series_used < self.tick && best.is_none_or(|(_, bu)| c.min_series_used < bu) {
                    best = Some((k, c.min_series_used));
                }
            }
            if let Some((key, target_used)) = best {
                let c = self.chunks.get_mut(&key).expect("found above");
                // Fast O(1)-amortized eviction: collect only enough entries at
                // `target_used` (`min_series_used`) to satisfy `rem`, without
                // scanning the whole map unless `target_used` is stale.
                let mut rem = self.bytes.saturating_add(need).saturating_sub(self.cap);
                let mut first_drop: Option<u32> = None;
                let mut extra_drops: Vec<u32> = Vec::new();
                for (&sid, cs) in &c.series {
                    if cs.used == target_used {
                        if first_drop.is_none() {
                            first_drop = Some(sid);
                        } else {
                            extra_drops.push(sid);
                        }
                        if cs.bytes >= rem {
                            break;
                        }
                        rem -= cs.bytes;
                    }
                }
                if let Some(sid) = first_drop {
                    if let Some(cs) = c.series.remove(&sid) {
                        self.bytes -= cs.bytes;
                    }
                    for sid in extra_drops {
                        if let Some(cs) = c.series.remove(&sid) {
                            self.bytes -= cs.bytes;
                        }
                    }
                    if c.series.is_empty() {
                        if c.used < self.tick {
                            let meta = c.meta_bytes;
                            self.chunks.remove(&key);
                            self.bytes -= meta;
                        } else {
                            c.min_series_used = u64::MAX;
                        }
                    }
                } else {
                    // `min_series_used` was a stale lower bound (entries were
                    // refreshed on hits); recompute exact minimum once.
                    c.min_series_used = c.series.values().map(|s| s.used).min().unwrap_or(u64::MAX);
                }
                continue;
            }
            // Fall back to evicting metadata-only chunks from earlier queries.
            let empty_key = self.chunks.iter().filter(|(_, c)| c.series.is_empty() && c.used < self.tick).min_by_key(|(_, c)| c.used).map(|(&k, _)| k);
            if let Some(k) = empty_key {
                if let Some(c) = self.chunks.remove(&k) {
                    self.bytes -= c.meta_bytes;
                }
                continue;
            }
            return false;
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
