//! Bounded-memory streaming rollup chunk rebuilds from finer tiers.
use super::rollup::{Cols, RollupSource, merge_rollup};
use super::*;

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
            let ws = [chunk.w];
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
