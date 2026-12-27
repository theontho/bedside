use super::*;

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

/// Reusable decode and I/O scratch buffers kept across `FileQuerySession`s so
/// daemon queries avoid repeated heap allocations and page faults.
#[derive(Default)]
pub struct QueryScratch {
    pub(super) cols: Vec<i64>,
    pub(super) u: Vec<u64>,
    pub(super) file_buf: Vec<u8>,
    pub(super) path_buf: PathBuf,
    pub(super) matches: Vec<(usize, usize, u32)>,
    pub(super) raw_entries: Vec<RawEntry>,
    pub(super) chunk_sids: Vec<u32>,
    pub(super) req_sids: Vec<(usize, Option<u32>)>,
    pub(super) req_hits: Vec<(usize, u32)>,
    pub(super) missing_map: std::collections::HashMap<u32, usize, sys::FastBuildHasher>,
    pub(super) occ: Vec<u32>,
}

impl QueryScratch {
    /// Release scratch allocations when the query cache goes idle.
    pub fn clear_and_shrink(&mut self) {
        self.cols = Vec::new();
        self.u = Vec::new();
        self.file_buf = Vec::new();
        self.path_buf = PathBuf::new();
        self.matches = Vec::new();
        self.raw_entries = Vec::new();
        self.chunk_sids = Vec::new();
        self.req_sids = Vec::new();
        self.req_hits = Vec::new();
        self.missing_map = Default::default();
        self.occ = Vec::new();
    }
}

struct ActiveEntry {
    si: usize,
    scale: u32,
    vals: Decoded,
}

fn hash_series_names(series: &[SeriesResult]) -> u64 {
    use std::hash::{BuildHasher, Hash, Hasher};
    let mut h = sys::FastBuildHasher::default().build_hasher();
    series.len().hash(&mut h);
    for s in series {
        s.name.hash(&mut h);
    }
    h.finish()
}

/// Single currently-active chunk held by `FileQuerySession::fill` across
/// consecutive ascending time slices that land inside the same chunk file.
struct ActiveChunk {
    chunk_s: i64,
    kind: Kind,
    start: i64,
    interval: u32,
    slots: usize,
    nseries: usize,
    req_hash: u64,
    entries: Vec<ActiveEntry>,
}

/// Reusable session for ascending time-sliced local file queries: lists the tier's
/// chunks once, reuses decode/file buffers across slices, holds the currently
/// active chunk decoded in memory across slices that overlap it, and advances a
/// cursor monotonically so each chunk file is opened and CRC-verified once.
pub struct FileQuerySession<'a> {
    pub(super) dir: PathBuf,
    pub(super) tier: Tier,
    pub(super) chunks: Option<std::sync::Arc<[i64]>>,
    pub(super) cursor: usize,
    pub(super) names: &'a [&'a str],
    pub(super) name_idx: Option<std::collections::HashMap<&'a str, usize, sys::FastBuildHasher>>,
    pub(super) scratch: QueryScratch,
    /// starts of the hours not read from the files, ascending
    pub(super) without: Vec<i64>,
    active: Option<ActiveChunk>,
    #[cfg(test)]
    pub(super) chunk_opens: u64,
}

impl<'a> FileQuerySession<'a> {
    pub fn new(root: &Path, tier: Tier, names: &'a [&'a str]) -> Self {
        Self::with_scratch(root, tier, names, QueryScratch::default())
    }

    /// Create a session reusing `scratch` buffers from a prior query.
    pub fn with_scratch(root: &Path, tier: Tier, names: &'a [&'a str], mut scratch: QueryScratch) -> Self {
        let dir = tier_dir(root, tier.name);
        let path_cap = dir.as_os_str().len() + 32;
        if scratch.path_buf.capacity() < path_cap {
            scratch.path_buf = PathBuf::with_capacity(path_cap);
        }
        FileQuerySession {
            dir,
            tier,
            chunks: None,
            cursor: 0,
            names,
            name_idx: None,
            scratch,
            without: Vec::new(),
            active: None,
            #[cfg(test)]
            chunk_opens: 0,
        }
    }

    fn ensure_name_idx(&mut self) {
        if self.name_idx.is_none() && self.names.len() > 8 {
            let mut m = std::collections::HashMap::with_capacity_and_hasher(self.names.len(), sys::FastBuildHasher::default());
            for (i, &n) in self.names.iter().enumerate() {
                m.entry(n).or_insert(i);
            }
            self.name_idx = Some(m);
        }
    }

    /// Reclaim the scratch buffers for reuse in a subsequent query.
    pub fn into_scratch(self) -> QueryScratch {
        self.scratch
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
    pub(super) fn windows(&self, cstart: i64, interval: u32, slots: usize, res: &QueryResult) -> Vec<SlotWindow> {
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

    pub(super) fn fill_with(&mut self, res: &mut QueryResult, mut cache: Option<&mut ChunkCache>) {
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
        self.cursor += chunks[self.cursor..].partition_point(|&s| s.saturating_add(chunk_secs) <= res.start);
        if self.active.as_ref().is_some_and(|ac| ac.chunk_s.saturating_add(chunk_secs) <= res.start) {
            self.active = None;
        }
        match cache {
            Some(c) => {
                self.ensure_name_idx();
                let dir_id = c.dir_id(&self.dir);
                let now_ns = sys::mono_ns();
                // Resolve canonical requested series -> interned IDs once for
                // all chunks visited by this fill (not repeated per chunk).
                let all_unique = self.name_idx.as_ref().is_some_and(|m| m.len() == res.series.len());
                self.scratch.req_sids.clear();
                for si in 0..res.series.len() {
                    if all_unique || self.is_first_series(res, si) {
                        self.scratch.req_sids.push((si, c.names.get(&res.series[si].name)));
                    }
                }
                for &s in &chunks[self.cursor..] {
                    if s >= end {
                        break;
                    }
                    self.fill_chunk_cached(dir_id, s, now_ns, res, c);
                }
            }
            None => {
                for &s in &chunks[self.cursor..] {
                    if s >= end {
                        break;
                    }
                    self.fill_chunk(s, res);
                }
            }
        }
    }

    /// The series of `res` an entry named `name` adds to.
    pub(super) fn series_index(&self, res: &QueryResult, name: &str) -> Option<usize> {
        match &self.name_idx {
            Some(m) => m.get(name).copied(),
            None => res.series.iter().position(|r| r.name == name),
        }
    }

    /// Whether `si` is the canonical (first) occurrence of `res.series[si].name`.
    fn is_first_series(&self, res: &QueryResult, si: usize) -> bool {
        let name = res.series[si].name.as_str();
        match &self.name_idx {
            Some(m) => m.get(name) == Some(&si),
            None => !res.series[..si].iter().any(|r| r.name == name),
        }
    }

    pub(super) fn fill_chunk(&mut self, s: i64, res: &mut QueryResult) {
        let req_hash = hash_series_names(&res.series);
        if let Some(ac) = self.active.as_ref().filter(|ac| ac.chunk_s == s && ac.nseries == res.series.len() && ac.req_hash == req_hash) {
            if !sys::sane_time(ac.start) {
                return;
            }
            let ws = self.windows(ac.start, ac.interval, ac.slots, res);
            if ws.is_empty() {
                return;
            }
            for e in &ac.entries {
                fold_decoded(ac.kind, &ws, &e.vals, ac.slots, &mut res.series[e.si], e.scale);
            }
            return;
        }
        // Moving to a new chunk: release the previous active chunk before loading the next.
        self.active = None;
        #[cfg(test)]
        {
            self.chunk_opens += 1;
        }
        let mut buf = std::mem::take(&mut self.scratch.file_buf);
        chunk_path_into(&self.dir, s, &mut self.scratch.path_buf);
        let may_revisit = res.end() < s.saturating_add(self.tier.chunk_secs as i64);
        if read_chunk_path_into(&self.scratch.path_buf, &mut buf).is_ok() {
            if may_revisit {
                self.fold_and_activate_chunk(s, req_hash, &buf, res);
            } else {
                self.fold_chunk(&buf, res);
            }
        } else if may_revisit {
            self.active = Some(ActiveChunk {
                chunk_s: s,
                kind: Kind::Raw,
                start: i64::MIN,
                interval: 1,
                slots: 0,
                nseries: res.series.len(),
                req_hash,
                entries: Vec::new(),
            });
        }
        self.scratch.file_buf = buf;
    }

    /// Decode requested entries of chunk `s` into `self.active` and fold them
    /// into `res`, so subsequent ascending slices overlapping `s` reuse the
    /// decoded columns with zero open/read/CRC/decode work.
    fn fold_and_activate_chunk(&mut self, chunk_s: i64, req_hash: u64, data: &[u8], res: &mut QueryResult) {
        let Ok(mut cr) = ChunkReader::open(data) else {
            self.active = Some(ActiveChunk {
                chunk_s,
                kind: Kind::Raw,
                start: i64::MIN,
                interval: 1,
                slots: 0,
                nseries: res.series.len(),
                req_hash,
                entries: Vec::new(),
            });
            return;
        };
        if !sys::sane_time(cr.start) {
            self.active = Some(ActiveChunk {
                chunk_s,
                kind: cr.kind,
                start: cr.start,
                interval: cr.interval,
                slots: cr.slots as usize,
                nseries: res.series.len(),
                req_hash,
                entries: Vec::new(),
            });
            return;
        }
        let slots = cr.slots as usize;
        let ws = self.windows(cr.start, cr.interval, slots, res);
        let mut entries = Vec::with_capacity(res.series.len().min(cr.nseries as usize));
        while let Ok(Some(e)) = cr.next_entry() {
            let Some(si) = self.series_index(res, &e.name) else { continue };
            let n = slots * e.ncols;
            self.scratch.cols.resize(n, 0);
            if decode_entry(&e, &mut self.scratch.cols, slots, &mut self.scratch.u).is_err() {
                continue;
            }
            if !ws.is_empty() {
                fold_entry(cr.kind, &ws, &self.scratch.cols[..n], slots, &mut res.series[si], e.scale);
            }
            entries.push(ActiveEntry { si, scale: e.scale, vals: Decoded::from_i64(&self.scratch.cols[..n]) });
        }
        self.active = Some(ActiveChunk { chunk_s, kind: cr.kind, start: cr.start, interval: cr.interval, slots, nseries: res.series.len(), req_hash, entries });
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
        self.ensure_name_idx();
        while let Ok(Some(e)) = cr.next_entry() {
            let Some(si) = self.series_index(res, &e.name) else { continue };
            self.scratch.cols.resize(slots * e.ncols, 0);
            if decode_entry(&e, &mut self.scratch.cols, slots, &mut self.scratch.u).is_err() {
                continue;
            }
            fold_entry(cr.kind, &ws, &self.scratch.cols, slots, &mut res.series[si], e.scale);
        }
    }

    pub(super) fn fill_chunk_cached(&mut self, dir_id: u32, s: i64, now_ns: u64, res: &mut QueryResult, cache: &mut ChunkCache) {
        let key: ChunkKey = (dir_id, s);
        let trust = cache.trust_generation();

        // When `generation` is absent, verify the cached chunk's file stamp before using it.
        if cache.chunks.contains_key(&key) && !trust {
            #[cfg(test)]
            {
                cache.chunk_stats += 1;
            }
            chunk_path_into(&self.dir, s, &mut self.scratch.path_buf);
            if FileStamp::stat(&self.scratch.path_buf) != Some(cache.chunks[&key].stamp) {
                cache.remove_chunk(key);
                cache.name_catalog.remove(&key);
            }
        }
        // Fast path: check whether every requested series for this chunk is
        // already cached (decoded) or known absent via its `NameList`.
        self.scratch.req_hits.clear();
        self.scratch.missing_map.clear();
        let mut have_meta = false;
        if let Some(c) = cache.chunks.get_mut(&key) {
            have_meta = true;
            debug_assert!(c.series.len() <= c.names.sorted.len());
            // When every series present in this chunk is already decoded in
            // `c.series`, no requested series can possibly be missing: fold in
            // a single pass with one lookup per series.
            if c.series.len() == c.names.sorted.len() {
                cache.hits += 1;
                let tick = cache.tick;
                c.used = tick;
                c.last_used_ns = now_ns;
                let (kind, start, interval, slots) = (c.kind, c.start, c.interval, c.slots as usize);
                if !sys::sane_time(start) {
                    return;
                }
                let ws = self.windows(start, interval, slots, res);
                if ws.is_empty() {
                    return;
                }
                for &(si, opt_sid) in &self.scratch.req_sids {
                    let Some(sid) = opt_sid else { continue };
                    if let Some(cs) = c.series.get_mut(&sid) {
                        cs.used = tick;
                        cs.last_used_ns = now_ns;
                        for d in cs.vals.slice() {
                            fold_decoded(kind, &ws, &d.vals, slots, &mut res.series[si], d.scale);
                        }
                    }
                }
                return;
            }
            for &(si, opt_sid) in &self.scratch.req_sids {
                let Some(sid) = opt_sid else { continue };
                if c.series.contains_key(&sid) {
                    self.scratch.req_hits.push((si, sid));
                } else if c.names.contains(sid) {
                    self.scratch.missing_map.insert(sid, si);
                }
            }
            if self.scratch.missing_map.is_empty() {
                cache.hits += 1;
                let tick = cache.tick;
                c.used = tick;
                c.last_used_ns = now_ns;
                let (kind, start, interval, slots) = (c.kind, c.start, c.interval, c.slots as usize);
                if !sys::sane_time(start) {
                    return;
                }
                let ws = self.windows(start, interval, slots, res);
                if ws.is_empty() {
                    return;
                }
                for &(si, sid) in &self.scratch.req_hits {
                    if let Some(cs) = c.series.get_mut(&sid) {
                        cs.used = tick;
                        cs.last_used_ns = now_ns;
                        for d in cs.vals.slice() {
                            fold_decoded(kind, &ws, &d.vals, slots, &mut res.series[si], d.scale);
                        }
                    }
                }
                return;
            }
        }

        // Second path: if the 1-chunk overflow raw buffer holds this exact chunk,
        // serve missing series from it with zero open/read/CRC32.
        if cache.last_raw.as_ref().is_some_and(|r| r.key == key) {
            let valid = if trust || have_meta {
                true
            } else {
                #[cfg(test)]
                {
                    cache.chunk_stats += 1;
                }
                chunk_path_into(&self.dir, s, &mut self.scratch.path_buf);
                FileStamp::stat(&self.scratch.path_buf) == cache.last_raw.as_ref().map(|r| r.stamp)
            };
            if valid {
                cache.hits += 1;
                let tick = cache.tick;
                let mut raw = cache.last_raw.take().expect("checked");
                raw.used = tick;
                raw.last_used_ns = now_ns;
                if let Some(c) = cache.chunks.get_mut(&key) {
                    c.used = tick;
                    c.last_used_ns = now_ns;
                }
                if sys::sane_time(raw.start) {
                    let slots = raw.slots as usize;
                    let ws = self.windows(raw.start, raw.interval, slots, res);
                    if !ws.is_empty() {
                        if !have_meta {
                            for &(si, opt_sid) in &self.scratch.req_sids {
                                if let Some(sid) = opt_sid {
                                    self.scratch.missing_map.insert(sid, si);
                                }
                            }
                        } else if let Some(c) = cache.chunks.get_mut(&key) {
                            for &(si, sid) in &self.scratch.req_hits {
                                if let Some(cs) = c.series.get_mut(&sid) {
                                    cs.used = tick;
                                    cs.last_used_ns = now_ns;
                                    for d in cs.vals.slice() {
                                        fold_decoded(raw.kind, &ws, &d.vals, slots, &mut res.series[si], d.scale);
                                    }
                                }
                            }
                        }
                        self.scratch.matches.clear();
                        for (ei, re) in raw.entries.iter().enumerate() {
                            if let Some(&si) = self.scratch.missing_map.get(&re.sid) {
                                self.scratch.matches.push((ei, si, re.sid));
                            }
                        }
                        let _ = self.decode_and_cache_matches(key, raw.kind, slots, &ws, &raw.data, &raw.entries, have_meta, now_ns, res, cache);
                    }
                }
                cache.last_raw = Some(raw);
                return;
            }
            let old = cache.last_raw.take().expect("checked");
            cache.bytes -= old.bytes;
        }

        // Cache miss: read and CRC32-verify the chunk file once into reusable scratch.
        cache.misses += 1;
        chunk_path_into(&self.dir, s, &mut self.scratch.path_buf);
        let mut buf = std::mem::take(&mut self.scratch.file_buf);
        let Ok(file_stamp) = read_chunk_path_stamped(&self.scratch.path_buf, &mut buf) else {
            self.scratch.file_buf = buf;
            return;
        };

        // Fast bypass when the current query has already filled `cap` and this
        // chunk isn't tracked in the cache: stream-fold directly without
        // interning every entry name or touching cache structures.
        if !have_meta && !cache.can_fit_any(CHUNK_META_OVERHEAD) {
            self.fold_chunk(&buf, res);
            self.scratch.file_buf = buf;
            return;
        }

        let Ok(mut cr) = ChunkReader::open(&buf) else {
            self.scratch.file_buf = buf;
            return;
        };
        let (kind, start, interval, slots_u32) = (cr.kind, cr.start, cr.interval, cr.slots);

        // If a writer rewrote this chunk on disk before bumping `generation`,
        // drop its stale cached entries so we never mix two versions.
        if cache.chunks.get(&key).is_some_and(|c| c.stamp != file_stamp) {
            cache.remove_chunk(key);
            cache.name_catalog.remove(&key);
        }

        let base = buf.as_ptr() as usize;
        let mut raw_entries = std::mem::take(&mut self.scratch.raw_entries);
        raw_entries.clear();
        self.scratch.chunk_sids.clear();
        let prev_names_len = cache.names.len();
        while let Ok(Some(e)) = cr.next_entry() {
            let sid = cache.names.intern(&e.name);
            let at = e.body.as_ptr() as usize - base;
            self.scratch.chunk_sids.push(sid);
            raw_entries.push(RawEntry { sid, scale: e.scale, ncols: e.ncols, body: (at, at + e.body.len()) });
        }
        if cache.names.len() != prev_names_len {
            for (si, opt_sid) in &mut self.scratch.req_sids {
                if opt_sid.is_none() {
                    *opt_sid = cache.names.get(&res.series[*si].name);
                }
            }
        }
        let name_list = cache.intern_name_list(&self.scratch.chunk_sids);
        cache.put_name_catalog(key, file_stamp, std::sync::Arc::clone(&name_list), now_ns);

        let can_cache_chunk = cache.ensure_chunk_meta(key, file_stamp, kind, start, interval, slots_u32, name_list, now_ns);
        if !sys::sane_time(start) {
            self.scratch.raw_entries = raw_entries;
            self.scratch.file_buf = buf;
            return;
        }
        let slots = slots_u32 as usize;
        let ws = self.windows(start, interval, slots, res);
        if ws.is_empty() {
            self.scratch.raw_entries = raw_entries;
            self.scratch.file_buf = buf;
            return;
        }

        // Fold any already-cached requested series (same stamp) and collect the missing ones.
        self.scratch.req_hits.clear();
        self.scratch.missing_map.clear();
        for &(si, opt_sid) in &self.scratch.req_sids {
            let Some(sid) = opt_sid else { continue };
            if cache.chunks.get(&key).is_some_and(|c| c.series.contains_key(&sid)) {
                self.scratch.req_hits.push((si, sid));
            } else {
                self.scratch.missing_map.insert(sid, si);
            }
        }
        if !self.scratch.req_hits.is_empty()
            && let Some(c) = cache.chunks.get_mut(&key)
        {
            let tick = cache.tick;
            for &(si, sid) in &self.scratch.req_hits {
                if let Some(cs) = c.series.get_mut(&sid) {
                    cs.used = tick;
                    cs.last_used_ns = now_ns;
                    for d in cs.vals.slice() {
                        fold_decoded(kind, &ws, &d.vals, slots, &mut res.series[si], d.scale);
                    }
                }
            }
        }

        self.scratch.matches.clear();
        for (ei, re) in raw_entries.iter().enumerate() {
            if let Some(&si) = self.scratch.missing_map.get(&re.sid) {
                self.scratch.matches.push((ei, si, re.sid));
            }
        }

        let any_overflow = self.decode_and_cache_matches(key, kind, slots, &ws, &buf, &raw_entries, can_cache_chunk, now_ns, res, cache);

        // If THIS single wide chunk overflowed `cap` (it populated its own
        // series up to `cap`), retain its compressed buffer in `last_raw`
        // (strictly inside `cap`) so consecutive slices against this same
        // chunk avoid re-opening, re-reading, and re-CRC32ing it.
        if any_overflow && can_cache_chunk && cache.chunks.get(&key).is_some_and(|c| !c.series.is_empty()) {
            let raw_bytes = buf.len() + raw_entries.len() * std::mem::size_of::<RawEntry>() + std::mem::size_of::<LastRawChunk>();
            if raw_bytes.saturating_mul(2) <= cache.cap {
                let raw = LastRawChunk {
                    key,
                    stamp: file_stamp,
                    kind,
                    start,
                    interval,
                    slots: slots_u32,
                    data: buf.into_boxed_slice(),
                    entries: raw_entries.clone().into_boxed_slice(),
                    bytes: raw_bytes,
                    used: cache.tick,
                    last_used_ns: now_ns,
                };
                cache.install_last_raw(raw);
                self.scratch.raw_entries = raw_entries;
                return;
            }
        }
        self.scratch.raw_entries = raw_entries;
        self.scratch.file_buf = buf;
    }

    /// Decode every matched entry in `self.scratch.matches` in file order,
    /// folding into `res` and caching decoded series in `cache` while room
    /// permits. Returns `true` if any entry overflowed `cache.cap`.
    #[allow(clippy::too_many_arguments)]
    fn decode_and_cache_matches(
        &mut self,
        key: ChunkKey,
        kind: Kind,
        slots: usize,
        ws: &[SlotWindow],
        data: &[u8],
        entries: &[RawEntry],
        can_cache: bool,
        now_ns: u64,
        res: &mut QueryResult,
        cache: &mut ChunkCache,
    ) -> bool {
        if self.scratch.matches.is_empty() {
            return false;
        }
        self.scratch.occ.clear();
        self.scratch.occ.resize(res.series.len(), 0);
        for &(_, si, _) in &self.scratch.matches {
            self.scratch.occ[si] += 1;
        }
        let mut cache_decoded = can_cache;
        let mut any_overflow = false;
        let mut dups: std::collections::HashMap<u32, Vec<CachedDecoded>, sys::FastBuildHasher> = Default::default();

        for i in 0..self.scratch.matches.len() {
            let (ei, si, sid) = self.scratch.matches[i];
            let re = entries[ei];
            let entry = Entry { name: std::borrow::Cow::Borrowed(""), scale: re.scale, ncols: re.ncols, body: &data[re.body.0..re.body.1] };
            let n = slots * re.ncols;
            self.scratch.cols.resize(n, 0);
            let ok = decode_entry(&entry, &mut self.scratch.cols, slots, &mut self.scratch.u).is_ok();
            if ok {
                fold_entry(kind, ws, &self.scratch.cols[..n], slots, &mut res.series[si], re.scale);
            }
            if !cache_decoded {
                continue;
            }
            let count = self.scratch.occ[si];
            if count == 1 {
                if ok {
                    let (compact, val_bytes) = Decoded::encoded_bytes(&self.scratch.cols[..n]);
                    let need = val_bytes + SERIES_OVERHEAD;
                    if cache.make_room(need) {
                        let vals = if compact {
                            Decoded::I32(self.scratch.cols[..n].iter().map(|&v| if v == MISSING { NONE32 } else { v as i32 }).collect())
                        } else {
                            Decoded::I64(self.scratch.cols[..n].to_vec().into_boxed_slice())
                        };
                        debug_assert_eq!(vals.bytes(), val_bytes);
                        cache.insert_series(key, sid, CachedEntryVals::One(CachedDecoded { scale: re.scale, vals }), now_ns);
                    } else {
                        any_overflow = true;
                        if compact {
                            cache_decoded = false;
                        }
                    }
                } else if !cache.insert_series(key, sid, CachedEntryVals::One(CachedDecoded { scale: re.scale, vals: Decoded::Bad }), now_ns) {
                    any_overflow = true;
                }
            } else {
                let decoded = if ok { Decoded::from_i64(&self.scratch.cols[..n]) } else { Decoded::Bad };
                let list = dups.entry(sid).or_insert_with(|| Vec::with_capacity(count as usize));
                list.push(CachedDecoded { scale: re.scale, vals: decoded });
                if list.len() as u32 == count {
                    let list = dups.remove(&sid).expect("inserted above");
                    if !cache.insert_series(key, sid, CachedEntryVals::Many(list.into_boxed_slice()), now_ns) {
                        any_overflow = true;
                    }
                }
            }
        }
        any_overflow
    }
}

/// Sentinel for `MISSING` inside `Decoded::I32`.
pub(super) const NONE32: i32 = i32::MIN;

pub(super) trait SlotVal: Copy {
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

fn fold_decoded(kind: Kind, ws: &[SlotWindow], vals: &Decoded, slots: usize, sr: &mut SeriesResult, scale: u32) {
    match vals {
        Decoded::I32(v) => fold_entry(kind, ws, v, slots, sr, scale),
        Decoded::I64(v) => fold_entry(kind, ws, v, slots, sr, scale),
        Decoded::Bad => {}
    }
}

/// Fold one decoded entry (at `scale`) into its series' buckets.
pub(super) fn fold_entry<T: SlotVal>(kind: Kind, ws: &[SlotWindow], cols: &[T], slots: usize, sr: &mut SeriesResult, scale: u32) {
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
pub(super) struct SampleSecs {
    pub(super) stretch: usize,
    pub(super) secs: Vec<i64>,
}

impl SampleSecs {
    pub(super) fn of<T: SlotVal>(ns: &[T], iv: i64) -> Self {
        let stretch = (3600 / iv.max(1)).max(8) as usize;
        let whole = Self::measure(ns, iv, 1).unwrap_or(1);
        SampleSecs { stretch, secs: ns.chunks(stretch).map(|c| Self::measure(c, iv, 4).unwrap_or(whole)).collect() }
    }

    /// The seconds a sample from the fullest buckets, when at least `least`
    /// are that full.
    pub(super) fn measure<T: SlotVal>(ns: &[T], iv: i64, least: usize) -> Option<i64> {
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
    pub(super) fn covered(&self, i: usize, n: i64, iv: i64) -> i64 {
        let each = self.secs[i / self.stretch];
        n.saturating_mul(each).min(iv.max(each))
    }
}

/// Where a chunk's slots land in a query's buckets: the slots
/// [i_start, i_end) fall in the part of the query asked for, the first of
/// them in bucket `b0` at `rem0` seconds into it.
pub(crate) struct SlotWindow {
    pub(super) i_start: usize,
    pub(super) i_end: usize,
    pub(super) b0: usize,
    pub(super) rem0: i64,
    /// slot interval and bucket step (s)
    pub(super) iv: i64,
    pub(super) step: i64,
    pub(super) step_q: usize,
    pub(super) step_r: i64,
    pub(super) nb: usize,
}

impl SlotWindow {
    /// The next slot's bucket and offset in it, without a division per slot.
    pub(super) fn advance(&self, b: &mut usize, rem: &mut i64) {
        *b = b.saturating_add(self.step_q);
        *rem += self.step_r;
        if *rem >= self.step {
            *rem -= self.step;
            *b = b.saturating_add(1);
        }
    }
}

/// The slots of a chunk starting at `cstart` that fall in [from, end), a
/// part of `res`; None when none do.
pub(crate) fn slot_window(cstart: i64, interval: u32, slots: usize, res: &QueryResult, from: i64, end: i64) -> Option<SlotWindow> {
    if interval == 0 || slots == 0 || res.nb == 0 {
        return None;
    }
    let step = res.step.max(1) as i64;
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
    let b0_128 = off0 / step as i128;
    if b0_128 >= res.nb as i128 {
        return None;
    }
    let b0 = b0_128 as usize;
    let rem0 = (off0 % step as i128) as i64;
    Some(SlotWindow { i_start, i_end, b0, rem0, iv, step, step_q: (iv / step) as usize, step_r: iv % step, nb: res.nb })
}

/// Fold an open-hour `i32` column (`NONE32` = missing) over a precomputed [`SlotWindow`].
#[cfg(feature = "storage")]
pub(crate) fn fold_raw_i32(w: &SlotWindow, vals: &[i32], aggs: &mut [Agg], from_scale: u32, to_scale: u32) {
    fold_raw(w, vals, aggs, from_scale, to_scale);
}

/// Add the raw values `vals` (one per slot, at `from_scale`) in the window
/// to `aggs` (at `to_scale`).
pub(super) fn fold_raw<T: SlotVal>(w: &SlotWindow, vals: &[T], aggs: &mut [Agg], from_scale: u32, to_scale: u32) {
    let i_start = w.i_start;
    let i_end = w.i_end.min(vals.len());
    if i_start >= i_end {
        return;
    }
    let (b0, nb, iv, step) = (w.b0, w.nb, w.iv, w.step);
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
pub(super) fn fold_rollup<T: SlotVal>(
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
