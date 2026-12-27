//! Live time-series database: the open raw chunk in memory, an append-only WAL
//! for crash safety, hourly sealing into chunk files, rollups and retention.
use crate::codec::{self, MISSING, Put, Reader, Scratch};
use crate::series::Registry;
use crate::store::{self, HOUR, Hour, OwnedSeries, QueryResult, RawSeries, RawSeries32, Tiers};
use crate::{elog, sys};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

pub const NONE32: i32 = i32::MIN;

fn clamp32(v: i64) -> i64 {
    v.clamp(i32::MIN as i64 + 1, i32::MAX as i64)
}

pub struct Db {
    pub root: PathBuf,
    pub tiers: Tiers,
    pub interval: u32,
    pub open_start: i64,
    slots: u32,
    /// Per registry id: open-chunk column (allocated on first value).
    cols: Vec<Option<Box<[i32]>>>,
    scratch: Scratch,
    wal: Option<File>,
    wal_buf: Vec<u8>,
    wal_scratch: Vec<u8>,
    wal_defined: usize,
    wal_prev: Vec<i64>,
    last_sync_ns: u64,
    pub sync_every_ns: u64,
    pub wal_bytes: u64,
    pub sealed: u64,
    pub quiet: bool,
    /// [budget] size limits, applied after time retention (crate::budget)
    pub budgets: crate::budget::Budgets,
    /// time retention counts from before a jump of the clock
    /// (store::trusted_now); logged once
    clock_doubted: bool,
    /// the retention the time pass deletes raw, 1m and 15m files by, when
    /// not the tiers' own (the storage planner's under a total:
    /// crate::storageplan::time_retention)
    pub time_retention: Option<[i64; 3]>,
    /// the start of the oldest chunk of raw, 1m and 15m (None: none),
    /// refreshed by each retention pass; queries pick a tier by what it
    /// holds ([`Db::query_tiers`])
    oldest: Option<[Option<i64>; 3]>,
    /// Sealed hours not yet stored (a full disk), oldest first: stored in
    /// that order, so that a later seal of the same hour wins
    pending: VecDeque<Pending>,
    /// n for the next `wal.<n>`
    next_pending: u64,
    last_retry_ns: u64,
    pub retry_every_ns: u64,
    /// The last WAL write failed part way: cut the file back to `wal_bytes`
    /// before writing again
    wal_torn: bool,
    wal_failing: bool,
    /// the file `wal` holds samples of the open hour: of this run, or of the
    /// last one, which no other file has until the hour is stored
    wal_on_disk: bool,
    /// `recover` ran. The WAL may still be missing (a full disk): samples
    /// are then collected in memory, and creating it is retried.
    recovered: bool,
    last_wal_try_ns: u64,
    /// the open hour was opened before: its columns started as what was
    /// stored of it, so queries read it from here and not from the files
    reopened: bool,
    /// Sealed chunks and series that earlier queries read (`query`)
    pub cache: store::ChunkCache,
    /// Reusable decode/I/O scratch buffers kept across `query` calls
    query_scratch: store::QueryScratch,
    /// the daemon's change journal (`y`): each sample's time, and each
    /// hour stored late (it was neither open nor in the files meanwhile),
    /// noted before it is written
    pub changes: Option<crate::changes::Shared>,
    /// the earliest time the longest retention still keeps
    kept_from: i64,
    /// the hour `seal_open` is storing: it was the open hour until now, so
    /// queries saw it already
    fresh_seal: i64,
    /// Steps that fail as on a full disk (see `fault`)
    #[cfg(test)]
    pub(crate) faults: Vec<&'static str>,
}

/// More sealed hours than this waiting to be stored: the oldest leaves
/// memory (its `wal.<n>`, if any, stays for the next start).
const MAX_PENDING: usize = 168;
/// Shrink `Db::wal_buf` back down to `WAL_BUF_KEEP` when it exceeds this
/// capacity (e.g., after startup WAL recovery / rewrite).
const WAL_BUF_SHRINK_AT: usize = 32 * 1024;
const WAL_BUF_KEEP: usize = 16 * 1024;

/// A sealed hour waiting to be stored.
struct Pending {
    start: i64,
    /// the hour encoded as a raw chunk file (at its own interval)
    chunk: Vec<u8>,
    /// `wal.<n>`: the hour's WAL, kept so that a crash does not lose it
    /// (several when the hour was reopened while it waited)
    wals: Vec<PathBuf>,
}

struct Replay {
    ok: bool,
    torn: bool,
    samples: usize,
}

/// Compact in-memory representation of a sealed open hour, retaining the
/// already-allocated `Box<[i32]>` columns from `Db::cols` instead of expanding
/// every series into a `Vec<i64>` during sealing.
struct OpenSeries {
    name: String,
    scale: u32,
    vals: Box<[i32]>,
}

struct OpenHour {
    start: i64,
    interval: u32,
    series: Vec<OpenSeries>,
}

impl OpenHour {
    fn into_hour(self) -> Hour {
        let series = self
            .series
            .into_iter()
            .map(|s| {
                let vals = s.vals.iter().map(|&x| if x == NONE32 { MISSING } else { x as i64 }).collect();
                OwnedSeries { name: s.name, scale: s.scale, vals }
            })
            .collect();
        Hour { start: self.start, interval: self.interval, series }
    }
}

const MAX_WAL_BYTES: u64 = 1 << 30;

enum ReadStatus {
    Full,
    CleanEof,
    ShortEof,
}

fn read_exact_status(r: &mut impl Read, buf: &mut [u8]) -> io::Result<ReadStatus> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => return Ok(if got == 0 { ReadStatus::CleanEof } else { ReadStatus::ShortEof }),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(ReadStatus::Full)
}

impl Db {
    pub fn new(root: &Path, tiers: Tiers) -> io::Result<Db> {
        sys::mkdirp(root)?;
        sys::mkdirp(root.join("raw"))?;
        Ok(Db::detached(root, tiers))
    }

    /// A Db that has touched nothing on disk yet.
    fn detached(root: &Path, tiers: Tiers) -> Db {
        Db {
            root: root.to_path_buf(),
            tiers,
            interval: tiers.raw.interval,
            open_start: 0,
            slots: tiers.raw.slots(),
            cols: Vec::new(),
            scratch: Scratch::new(),
            wal: None,
            wal_buf: Vec::new(),
            wal_scratch: Vec::with_capacity(256),
            wal_defined: 0,
            wal_prev: Vec::new(),
            last_sync_ns: 0,
            sync_every_ns: 30_000_000_000,
            wal_bytes: 0,
            sealed: 0,
            quiet: false,
            budgets: crate::budget::Budgets::default(),
            clock_doubted: false,
            time_retention: None,
            oldest: None,
            pending: VecDeque::new(),
            next_pending: 0,
            last_retry_ns: 0,
            retry_every_ns: 60_000_000_000,
            wal_torn: false,
            wal_failing: false,
            wal_on_disk: false,
            recovered: false,
            kept_from: i64::MIN,
            last_wal_try_ns: 0,
            reopened: false,
            cache: store::ChunkCache::new(store::CACHE_BYTES),
            query_scratch: store::QueryScratch::default(),
            changes: None,
            fresh_seal: i64::MIN,
            #[cfg(test)]
            faults: Vec::new(),
        }
    }

    /// The open hour that `root/wal` holds and the series it defines, read
    /// only; None without a WAL, or when its hour is already sealed.
    pub fn read_wal(root: &Path, tiers: Tiers) -> Option<(Db, Registry)> {
        let mut db = Db::detached(root, tiers);
        let mut reg = Registry::new();
        let (res, _) = db.replay_file(&mut reg, &root.join("wal")).ok()?;
        if !res.ok || root.join("raw").join(store::chunk_name(db.open_start)).exists() {
            return None;
        }
        Some((db, reg))
    }

    /// Add this Db's open-hour slots into `res` if the open hour overlaps `res`.
    pub fn add_open_to_result(&self, reg: &Registry, res: &mut QueryResult) {
        if res.nb == 0 || res.series.is_empty() || self.interval == 0 || self.cols.is_empty() {
            return;
        }
        let Some(w) = store::slot_window(self.open_start, self.interval, self.slots as usize, res, res.start, res.end()) else {
            return;
        };
        for si in 0..res.series.len() {
            let Some(id) = reg.find(&res.series[si].name) else { continue };
            let Some(Some(c)) = self.cols.get(id as usize) else { continue };
            let sr = &mut res.series[si];
            let scale = reg.get(id).scale;
            if sr.scale == 0 {
                sr.scale = scale;
            }
            let to_scale = sr.scale;
            store::fold_raw_i32(&w, c, &mut sr.aggs, scale, to_scale);
        }
    }

    /// Add the samples of `root/wal` to `res`, reading only: what a client
    /// sees of the open hour when no daemon is running (a stopped daemon,
    /// or right after a crash, before the next start seals it). Nothing is
    /// added when that hour was already sealed into a chunk file, which the
    /// file query has read.
    #[cfg(test)]
    pub fn add_wal_readonly(root: &Path, tiers: Tiers, res: &mut QueryResult) {
        let Some((db, reg)) = Db::read_wal(root, tiers) else { return };
        db.add_open_to_result(&reg, res);
    }

    fn wal_path(&self) -> PathBuf {
        self.root.join("wal")
    }

    // ------------------------------------------------------------ open chunk

    fn put(&mut self, id: u32, slot: u32, v: i64) {
        let id = id as usize;
        if self.cols.len() <= id {
            self.cols.resize_with(id + 1, || None);
        }
        let slots = self.slots as usize;
        let c = self.cols[id].get_or_insert_with(|| vec![NONE32; slots].into_boxed_slice());
        c[slot as usize] = clamp32(v) as i32;
    }

    /// Value of series `id` at the slot for time t, or MISSING.
    #[cfg(test)]
    pub fn value_at(&self, id: u32, t: i64) -> i64 {
        let Some(Some(c)) = self.cols.get(id as usize) else { return MISSING };
        if t < self.open_start {
            return MISSING;
        }
        let slot = (t - self.open_start) / self.interval as i64;
        match c.get(slot as usize) {
            Some(&v) if v != NONE32 => v as i64,
            _ => MISSING,
        }
    }

    fn clear_open(&mut self) {
        self.cols.iter_mut().for_each(|c| *c = None);
    }

    // ------------------------------------------------------------ WAL

    fn wal_record(&mut self, payload: &[u8]) {
        self.wal_buf.u32le(payload.len() as u32);
        self.wal_buf.u32le(codec::crc32(payload));
        self.wal_buf.extend_from_slice(payload);
    }

    fn wal_header(&mut self) {
        let mut p = [0u8; 13];
        p[0] = b'H';
        p[1..9].copy_from_slice(&self.open_start.to_le_bytes());
        p[9..13].copy_from_slice(&self.interval.to_le_bytes());
        self.wal_record(&p);
        self.wal_defined = 0;
        self.wal_prev.clear();
    }

    fn wal_sample(&mut self, reg: &Registry, slot: u32, vals: &[i64]) {
        let mut p = std::mem::take(&mut self.wal_scratch);
        // definitions for new series first
        while self.wal_defined < vals.len() {
            let id = self.wal_defined;
            let s = reg.get(id as u32);
            p.clear();
            p.push(b'D');
            p.varint(id as u64);
            p.varint(s.scale as u64);
            p.vstr(s.name.as_bytes());
            self.wal_record(&p);
            self.wal_defined += 1;
            self.wal_prev.push(0);
        }
        p.clear();
        p.push(b'S');
        p.varint(slot as u64);
        p.varint(vals.len() as u64);
        for (i, &v) in vals.iter().enumerate() {
            if v == MISSING {
                p.varint(0);
            } else {
                let cv = clamp32(v);
                p.varint(codec::zigzag(cv - self.wal_prev[i]) + 1);
                self.wal_prev[i] = cv;
            }
        }
        self.wal_record(&p);
        self.wal_scratch = p;
    }

    fn clear_wal_buf(&mut self) {
        self.wal_buf.clear();
        if self.wal_buf.capacity() > WAL_BUF_SHRINK_AT {
            self.wal_buf.shrink_to(WAL_BUF_KEEP);
        }
    }

    /// Write buffered WAL records and fsync. On failure the records stay
    /// buffered (and in memory) for the next call.
    pub fn sync(&mut self) {
        if self.wal_buf.is_empty() || self.wal.is_none() {
            return;
        }
        match self.write_wal() {
            Ok(()) => {
                if self.wal_failing && !self.quiet {
                    elog!("WAL writes work again");
                }
                self.wal_failing = false;
                self.wal_bytes += self.wal_buf.len() as u64;
                self.clear_wal_buf();
            }
            Err(e) => {
                // once, not every few seconds while the disk stays full
                if !self.wal_failing {
                    elog!("WAL write failed: {e}; retrying");
                }
                self.wal_failing = true;
            }
        }
    }

    /// Append `wal_buf` to the WAL and fsync. A write that fails part way
    /// leaves a torn record; the file is cut back to its last good length
    /// (`wal_bytes`) before anything else is appended, or replay would stop
    /// at that record and drop every one after it.
    fn write_wal(&mut self) -> io::Result<()> {
        if self.wal_torn {
            self.truncate_wal()?;
            self.wal_torn = false;
        }
        let fault = self.fault("wal");
        let f = self.wal.as_mut().expect("checked by sync");
        let res = match fault {
            // half a write, as a full disk can leave
            Err(e) => f.write_all(&self.wal_buf[..self.wal_buf.len() / 2]).and(Err(e)),
            Ok(()) => f.write_all(&self.wal_buf),
        };
        if let Err(e) = res {
            self.wal_torn = self.truncate_wal().is_err();
            return Err(e);
        }
        // the WAL's replay drops a torn tail, so ordering is enough (not a
        // full drive cache flush every 30 s); seals use sys::fsync
        let _ = sys::fsync_barrier(f);
        Ok(())
    }

    fn truncate_wal(&self) -> io::Result<()> {
        // through a second handle: Windows refuses set_len on one opened for append
        OpenOptions::new().write(true).open(self.wal_path())?.set_len(self.wal_bytes)
    }

    /// Test hook: fail `step` the way a full disk would.
    fn fault(&self, step: &str) -> io::Result<()> {
        #[cfg(test)]
        if self.faults.contains(&step) {
            return Err(io::Error::new(io::ErrorKind::StorageFull, format!("injected failure at {step}")));
        }
        let _ = step;
        Ok(())
    }

    /// Start the open hour's WAL: a new file with the header and the samples
    /// in memory, put in place of the old one once it is on disk. When that
    /// fails (a full disk) the hour is collected in memory only, and
    /// `append` tries again about once a minute.
    fn start_wal(&mut self, reg: &Registry) {
        self.wal = None;
        self.wal_buf.clear();
        self.wal_torn = false;
        self.wal_header();
        self.rewrite_wal(reg);
        self.last_wal_try_ns = sys::mono_ns();
        let r = self.fault("wal_start").and_then(|()| sys::write_atomic(&self.root, "wal", &self.wal_buf));
        match r.and_then(|()| sys::private(OpenOptions::new().append(true)).open(self.wal_path())) {
            Ok(f) => {
                if self.wal_failing && !self.quiet {
                    elog!("WAL writes work again");
                }
                self.wal_failing = false;
                self.wal_on_disk = true;
                self.wal = Some(f);
                self.wal_bytes = self.wal_buf.len() as u64;
            }
            Err(e) => {
                if !self.wal_failing {
                    elog!("cannot create the WAL: {e}; collecting in memory, retrying every minute");
                }
                self.wal_failing = true;
            }
        }
        self.clear_wal_buf();
    }

    /// Open the hour of `t`, with a new WAL. An hour stored before (the
    /// clock was set back, or a restart within a sealed hour) starts with
    /// what was stored of it, at least when that has the same interval.
    fn open_hour(&mut self, reg: &mut Registry, t: i64) {
        self.clear_open();
        self.open_start = self.tiers.raw.chunk_start(t);
        self.interval = self.tiers.raw.interval;
        self.slots = self.tiers.raw.slots();
        self.reopened = false;
        // the stored part needs no WAL: sealing merges with it again
        self.start_wal(reg);
        let stored = match self.pending.iter().find(|p| p.start == self.open_start) {
            Some(p) => Hour::decode(&p.chunk, p.start).ok(),
            None => store::read_chunk(&self.root.join("raw"), self.open_start).ok().and_then(|d| Hour::decode(&d, self.open_start).ok()),
        };
        let Some(h) = stored.filter(|h| h.interval == self.interval) else { return };
        for s in h.series.iter().filter(|s| !crate::series::removed(&s.name)) {
            let id = reg.add(&s.name, s.scale);
            let scale = reg.get(id).scale;
            for (slot, &v) in s.vals.iter().enumerate() {
                if v != MISSING {
                    self.put(id, slot as u32, store::rescale(v, s.scale, scale));
                }
            }
        }
        self.reopened = true;
    }

    /// Recover the open chunk from the WAL (tolerating a torn tail), then
    /// start a fresh WAL. A chunk that is not the current hour (past, or
    /// ahead of a clock that was set back) or was sampled at another
    /// interval is sealed right away, as is one whose raw chunk file exists
    /// already (merged into it). Hours whose seal had failed (`wal.<n>`) are
    /// queued first.
    pub fn recover(&mut self, reg: &mut Registry, now: i64) -> io::Result<()> {
        self.recovered = true;
        self.load_pending();
        let wal_path = self.wal_path();
        let (res, non_empty) = match self.replay_file(reg, &wal_path) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.open_hour(reg, now);
                sys::release_heap();
                return Ok(());
            }
            // not taken for an empty one: kept as `wal.<n>`, which the next
            // start reads
            Err(e) => {
                self.clear_open();
                let kept = self.set_wal_aside().map_err(|_| io::Error::new(e.kind(), format!("{}: {e}", wal_path.display())))?;
                elog!("{}: {e}; kept as {}", wal_path.display(), kept.display());
                self.open_hour(reg, now);
                sys::release_heap();
                return Ok(());
            }
        };
        if !res.ok {
            if non_empty {
                let bad = self.root.join("wal.bad");
                let moved = std::fs::rename(&wal_path, &bad).is_ok();
                elog!("the WAL does not read{}", if moved { format!("; moved to {}", bad.display()) } else { String::new() });
            }
            self.open_hour(reg, now);
            sys::release_heap();
            return Ok(());
        }
        self.wal_on_disk = true;
        // A raw chunk file for the WAL's hour: either sealed before a
        // crash cut the WAL (then sealing again changes nothing in it,
        // but rebuilds rollups a crash may have cut short) or an hour
        // reopened after the clock was set back (then the WAL holds
        // samples the file lacks). Merging covers both.
        let stored = self.root.join("raw").join(store::chunk_name(self.open_start)).exists() || self.pending.iter().any(|p| p.start == self.open_start);
        if stored || self.open_start != self.tiers.raw.chunk_start(now) || self.interval != self.tiers.raw.interval {
            self.seal_open(reg)?;
            self.open_hour(reg, now);
        } else {
            // the recovered open chunk under current ids
            self.start_wal(reg);
        }
        if res.torn && !self.quiet {
            elog!("WAL: dropped torn tail after {} samples", res.samples);
        }
        sys::release_heap();
        Ok(())
    }

    /// Stream and replay WAL records from `path` using a bounded 64 KiB read
    /// buffer so recovery never retains the full WAL file in memory.
    fn replay_file(&mut self, reg: &mut Registry, path: &Path) -> io::Result<(Replay, bool)> {
        let f = File::open(path)?;
        let file_len = f.metadata()?.len();
        if file_len > MAX_WAL_BYTES {
            return Err(io::Error::other("file too large"));
        }
        let non_empty = file_len > 0;
        let mut br = BufReader::with_capacity(64 * 1024, f);
        let mut pos = 0u64;
        let mut hdr = [0u8; 8];
        let mut payload: Vec<u8> = Vec::new();
        // wal id -> name, scale and registry id; a series joins the registry
        // with its first value, so that one no longer recorded drops out
        let mut map: Vec<(String, u32, Option<u32>)> = Vec::new();
        let mut prev: Vec<i64> = Vec::new();
        let mut have_header = false;
        let mut samples = 0;
        let torn = |ok: bool, samples: usize| Ok((Replay { ok, torn: true, samples }, non_empty));
        loop {
            match read_exact_status(&mut br, &mut hdr)? {
                ReadStatus::CleanEof => break,
                ReadStatus::ShortEof => return torn(have_header, samples),
                ReadStatus::Full => {}
            }
            pos += 8;
            let len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
            if len as u64 > file_len.saturating_sub(pos) {
                return torn(have_header, samples);
            }
            payload.resize(len, 0);
            match read_exact_status(&mut br, &mut payload)? {
                ReadStatus::Full => pos += len as u64,
                ReadStatus::CleanEof | ReadStatus::ShortEof => return torn(have_header, samples),
            }
            if payload.is_empty() || codec::crc32(&payload) != crc {
                return torn(have_header, samples);
            }
            let mut pr = Reader::new(&payload);
            let Ok(tag) = pr.byte() else {
                return torn(have_header, samples);
            };
            match tag {
                b'H' => {
                    let (Ok(start), Ok(iv)) = (pr.i64le(), pr.u32le()) else { return torn(false, 0) };
                    // a WAL has one header: the columns are sized by it
                    if have_header {
                        break;
                    }
                    // the interval it was sampled at, whatever is configured now
                    if iv == 0 || !HOUR.is_multiple_of(iv) {
                        return Ok((Replay { ok: false, torn: false, samples: 0 }, non_empty));
                    }
                    // a CRC-valid header with an absurd start would overflow
                    // slot times (start + slot * interval) and the seal check
                    if !sys::sane_time(start) {
                        return Ok((Replay { ok: false, torn: false, samples: 0 }, non_empty));
                    }
                    self.open_start = start;
                    self.interval = iv;
                    self.slots = HOUR / iv;
                    have_header = true;
                }
                b'D' => {
                    let (Ok(id), Ok(scale), Ok(name)) = (pr.varint(), pr.varint(), pr.vstr()) else { break };
                    if id != map.len() as u64 {
                        break;
                    }
                    map.push((String::from_utf8_lossy(name).into_owned(), scale.clamp(1, 1 << 30) as u32, None));
                    prev.push(0);
                }
                b'S' => {
                    if !have_header {
                        break;
                    }
                    let (Ok(slot), Ok(n)) = (pr.varint(), pr.varint()) else { break };
                    if slot >= self.slots as u64 || n > map.len() as u64 {
                        break;
                    }
                    for i in 0..n as usize {
                        let Ok(x) = pr.varint() else { break };
                        if x == 0 {
                            continue;
                        }
                        // wrapping: a CRC-valid but nonsensical record must not abort recovery
                        prev[i] = prev[i].wrapping_add(codec::unzigzag(x - 1));
                        let (name, scale, id) = &mut map[i];
                        if crate::series::removed(name) {
                            continue;
                        }
                        let id = *id.get_or_insert_with(|| reg.add(name, *scale));
                        self.put(id, slot as u32, prev[i]);
                    }
                    samples += 1;
                }
                _ => break,
            }
        }
        Ok((Replay { ok: have_header, torn: false, samples }, non_empty))
    }

    fn rewrite_wal(&mut self, reg: &Registry) {
        let nreg = reg.count();
        let mut vals = vec![MISSING; nreg];
        for slot in 0..self.slots as usize {
            let mut any = false;
            for (id, v) in vals.iter_mut().enumerate() {
                *v = MISSING;
                if let Some(Some(c)) = self.cols.get(id)
                    && c[slot] != NONE32
                {
                    *v = c[slot] as i64;
                    any = true;
                }
            }
            if any {
                self.wal_sample(reg, slot as u32, &vals);
            }
        }
    }

    // ------------------------------------------------------------ append / seal

    /// Append a sample (values indexed by registry id) at unix time t.
    pub fn append(&mut self, reg: &mut Registry, t: i64, vals: &[i64]) -> io::Result<()> {
        self.fault("append")?;
        if !self.recovered {
            self.recover(reg, t)?;
        }
        crate::changes::note(&self.changes, t, t);
        if !self.pending.is_empty() && sys::mono_ns().saturating_sub(self.last_retry_ns) >= self.retry_every_ns {
            self.retry_pending();
        }
        // The hour is over, or the clock was set back before it: seal it and
        // open the hour of t. After a step back that hour may have a raw
        // chunk file already; sealing merges into it.
        if t >= self.open_start + self.tiers.raw.chunk_secs as i64 || t < self.open_start {
            self.seal_open(reg)?;
            self.open_hour(reg, t);
        }
        let slot = ((t - self.open_start) / self.interval as i64) as u32;
        for (id, &v) in vals.iter().enumerate() {
            if v != MISSING {
                self.put(id as u32, slot, v);
            }
        }
        let mono = sys::mono_ns();
        if self.wal.is_some() {
            self.wal_sample(reg, slot, vals);
        } else if mono.saturating_sub(self.last_wal_try_ns) >= self.retry_every_ns {
            self.start_wal(reg);
        }
        if mono - self.last_sync_ns >= self.sync_every_ns {
            self.sync();
            self.last_sync_ns = mono;
        }
        Ok(())
    }

    /// Extract and clear the open hour without expanding `Box<[i32]>` columns
    /// into `Vec<i64>`; None when it holds no value.
    fn take_open_i32(&mut self, reg: &Registry) -> Option<OpenHour> {
        if self.cols.iter().all(|c| c.is_none()) {
            return None;
        }
        let series = (self.cols.iter_mut().enumerate())
            .filter_map(|(id, c)| {
                let vals = c.take()?;
                let s = reg.get(id as u32);
                Some(OpenSeries { name: s.name.clone(), scale: s.scale, vals })
            })
            .collect();
        Some(OpenHour { start: self.open_start, interval: self.interval, series })
    }

    /// Seal the open chunk: store it right away when nothing else is
    /// queued, or queue it behind earlier unstored hours. One that cannot be
    /// stored (a full disk) stays queued and is retried from `append` about
    /// once a minute, while the next hour is collected as usual; its WAL is
    /// renamed `wal.<n>` so that a crash before then does not lose it. The
    /// caller starts a new WAL.
    fn seal_open(&mut self, reg: &Registry) -> io::Result<()> {
        let Some(open) = self.take_open_i32(reg) else { return Ok(()) };
        let start = self.open_start;
        self.fresh_seal = start;
        let r = {
            if self.pending.is_empty() {
                match self.store_open(&open) {
                    Ok(()) => Ok(()),
                    Err(e) => self.queue_open(open, None).and(Err(e)),
                }
            } else {
                self.queue_open(open, None)?;
                self.store_pending()
            }
        };
        // `open` (all `Box<[i32]>` columns) is now dropped; return freed brk
        // pages to the OS instead of pinning them for the daemon's lifetime.
        sys::release_heap();
        self.fresh_seal = i64::MIN;
        let Err(e) = r else {
            self.wal_on_disk = false;
            return Ok(());
        };
        // still queued: store_pending stops at the first failure
        self.sync();
        self.wal = None;
        // (also one that is not open: the last run's, just recovered)
        if self.wal_on_disk {
            match self.set_wal_aside() {
                Ok(path) => {
                    if let Some(p) = self.pending.iter_mut().find(|p| p.start == start) {
                        p.wals.push(path);
                    }
                }
                Err(re) => elog!("cannot keep the WAL of hour {start} ({re}); only memory holds it until it is stored"),
            }
        }
        if self.pending.len() > MAX_PENDING {
            let p = self.pending.pop_front().expect("not empty");
            elog!("{MAX_PENDING} hours wait to be stored: dropping hour {} from memory", p.start);
        }
        elog!("storing hour {start} failed: {e}; {} hour(s) kept, retrying every minute", self.pending.len());
        self.last_retry_ns = sys::mono_ns();
        Ok(())
    }

    /// Rename `wal` to the next `wal.<n>`.
    fn set_wal_aside(&mut self) -> io::Result<PathBuf> {
        let path = self.root.join(format!("wal.{}", self.next_pending));
        std::fs::rename(self.wal_path(), &path)?;
        self.wal_on_disk = false;
        sys::fsync_dir(&self.root);
        self.next_pending += 1;
        Ok(path)
    }

    /// Queue a compact open hour without allocating `Vec<i64>` columns when no
    /// merge with a pending or on-disk chunk is needed.
    fn queue_open(&mut self, open: OpenHour, wal: Option<PathBuf>) -> io::Result<()> {
        let same = self.pending.iter().position(|p| p.start == open.start);
        let raw_exists = self.root.join("raw").join(store::chunk_name(open.start)).exists();
        if same.is_none() && !raw_exists {
            let raws: Vec<RawSeries32> = open.series.iter().map(|s| RawSeries32 { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
            let chunk = store::encode_raw_i32(&mut self.scratch, open.start, open.interval, &raws)?;
            let mut wals = Vec::new();
            wals.extend(wal);
            self.pending.push_back(Pending { start: open.start, chunk, wals });
            return Ok(());
        }
        self.queue(open.into_hour(), wal)
    }

    /// Queue an hour that waits to be stored. One of the same hour that
    /// waits already, or is in the files, is merged into it (the newer
    /// sample wins): queries read it from here and not from the files.
    fn queue(&mut self, mut hour: Hour, wal: Option<PathBuf>) -> io::Result<()> {
        let mut wals = Vec::new();
        let same = self.pending.iter().position(|p| p.start == hour.start);
        if let Some(p) = same.map(|i| &self.pending[i]) {
            if let Ok(old) = Hour::decode(&p.chunk, p.start) {
                hour.merge(old);
            }
            wals.clone_from(&p.wals);
        }
        if let Ok(old) = store::read_chunk(&self.root.join("raw"), hour.start)
            && let Ok(old) = Hour::decode(&old, hour.start)
        {
            hour.merge(old);
        }
        wals.extend(wal);
        let p = Pending { start: hour.start, chunk: hour.encode(&mut self.scratch)?, wals };
        match same {
            Some(i) => self.pending[i] = p,
            None => self.pending.push_back(p),
        }
        Ok(())
    }

    /// Store queued hours oldest first, stopping at the first failure.
    fn store_pending(&mut self) -> io::Result<()> {
        while let Some(p) = self.pending.pop_front() {
            match Hour::decode(&p.chunk, p.start) {
                Ok(mut h) => {
                    if let Err(e) = self.store(&mut h) {
                        self.pending.push_front(p);
                        return Err(e);
                    }
                }
                // cannot happen (`queue` wrote it); do not block the queue
                Err(_) => elog!("hour {} does not decode; dropping it", p.start),
            }
            for w in &p.wals {
                let _ = std::fs::remove_file(w);
            }
        }
        Ok(())
    }

    fn retry_pending(&mut self) {
        self.last_retry_ns = sys::mono_ns();
        let n = self.pending.len();
        if self.store_pending().is_ok() && !self.quiet {
            elog!("stored {n} hour(s) that had failed to store");
        }
    }

    /// Queue the hours left in `wal.<n>` files (seals that failed before a
    /// restart), in order of n, and try to store them.
    fn load_pending(&mut self) {
        let mut ns: Vec<u64> = sys::list_dir(&self.root).iter().filter_map(|n| n.strip_prefix("wal.")?.parse().ok()).collect();
        ns.sort_unstable();
        for n in ns {
            self.next_pending = self.next_pending.max(n + 1);
            let path = self.root.join(format!("wal.{n}"));
            if self.pending.iter().any(|p| p.wals.contains(&path)) {
                continue;
            }
            let mut db = Db::detached(&self.root, self.tiers);
            let mut reg = Registry::new();
            let replay = match db.replay_file(&mut reg, &path) {
                Ok((r, _)) => r,
                // not "empty": it is tried again at the next start
                Err(e) => {
                    elog!("{}: {e}; leaving it for the next start", path.display());
                    continue;
                }
            };
            let open = if replay.ok { db.take_open_i32(&reg) } else { None };
            match open {
                Some(h) => {
                    if let Err(e) = self.queue_open(h, Some(path.clone())) {
                        elog!("{}: {e}", path.display());
                    }
                }
                None => {
                    elog!("{}: no samples to recover, removing it", path.display());
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        if !self.pending.is_empty() {
            self.retry_pending();
        }
    }

    /// Invalidate cached entries for the raw/1m/15m chunks of `start` and, when
    /// the write succeeded, pre-populate the newly written raw chunk's series
    /// names in the catalog.
    fn finish_store_cache<'a>(&mut self, start: i64, ok: bool, raw_names: impl Iterator<Item = &'a str>) {
        let raw_dir = self.root.join("raw");
        let mut paths = vec![raw_dir.join(store::chunk_name(start))];
        for t in self.tiers.rollups() {
            paths.push(store::tier_dir(&self.root, t.name).join(store::chunk_name(t.chunk_start(start))));
        }
        self.cache.changed(&self.root, &paths);
        if ok {
            self.cache.record_chunk_names(&raw_dir, start, raw_names);
        }
    }

    /// Store a compact open hour directly from its `i32` columns when no
    /// existing raw chunk needs merging (falling back to `Hour::merge` only
    /// when a raw chunk for `start` already exists on disk).
    fn store_open(&mut self, open: &OpenHour) -> io::Result<()> {
        let start = open.start;
        if start != self.fresh_seal {
            crate::changes::note(&self.changes, start, start + HOUR as i64 - 1);
        }
        let dir = self.root.join("raw");
        let existing = match store::read_chunk(&dir, start) {
            Ok(old) => match Hour::decode(&old, start) {
                Ok(old) => Some(old),
                Err(_) => {
                    store::preserve_corrupt(&dir, start);
                    None
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                self.retention(sys::now());
                self.finish_store_cache(start, false, std::iter::empty());
                return Err(e);
            }
        };
        if let Some(old) = existing {
            let mut hour = Hour {
                start: open.start,
                interval: open.interval,
                series: open
                    .series
                    .iter()
                    .map(|s| OwnedSeries {
                        name: s.name.clone(),
                        scale: s.scale,
                        vals: s.vals.iter().map(|&x| if x == NONE32 { MISSING } else { x as i64 }).collect(),
                    })
                    .collect(),
            };
            hour.merge(old);
            let r = self.store_files_merged(&hour);
            if r.is_err() {
                self.retention(sys::now());
            }
            self.finish_store_cache(start, r.is_ok(), hour.series.iter().map(|s| s.name.as_str()));
            return r;
        }
        let r = self.store_open_files(open);
        if r.is_err() {
            self.retention(sys::now());
        }
        self.finish_store_cache(start, r.is_ok(), open.series.iter().map(|s| s.name.as_str()));
        r
    }

    fn store_open_files(&mut self, open: &OpenHour) -> io::Result<()> {
        let dir = self.root.join("raw");
        let start = open.start;
        self.fault("rollup")?;
        let raws: Vec<RawSeries32> = open.series.iter().map(|s| RawSeries32 { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
        for tier in self.tiers.rollups() {
            store::rollup_into_i32(&mut self.scratch, &self.root, &tier, start, open.interval, &raws)?;
        }
        let data = store::encode_raw_i32(&mut self.scratch, start, open.interval, &raws)?;
        self.fault("raw")?;
        sys::write_atomic(&dir, &store::chunk_name(start), &data)?;
        self.sealed += 1;
        self.retention(sys::now());
        Ok(())
    }

    /// Store one sealed hour: merge with a raw chunk already there for that
    /// hour (one sealed before a crash cut the WAL, or an hour reopened after
    /// the clock was set back; a chunk there that does not decode is moved
    /// aside), write the rollups, then the raw chunk, then enforce retention
    /// and budgets (or on error, still run retention so a full disk can free
    /// space for the retry). The rollups go first so that an existing raw
    /// chunk means its rollups were written too: running them again is
    /// harmless, since an hour only overwrites its own buckets.
    fn store(&mut self, hour: &mut Hour) -> io::Result<()> {
        let start = hour.start;
        if start != self.fresh_seal {
            crate::changes::note(&self.changes, start, start + HOUR as i64 - 1);
        }
        let r = self.store_files(hour);
        if r.is_err() {
            self.retention(sys::now());
        }
        self.finish_store_cache(start, r.is_ok(), hour.series.iter().map(|s| s.name.as_str()));
        r
    }

    fn store_files(&mut self, hour: &mut Hour) -> io::Result<()> {
        let dir = self.root.join("raw");
        let start = hour.start;
        match store::read_chunk(&dir, start) {
            Ok(old) => match Hour::decode(&old, start) {
                Ok(old) => hour.merge(old),
                Err(_) => store::preserve_corrupt(&dir, start),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.store_files_merged(hour)
    }

    fn store_files_merged(&mut self, hour: &Hour) -> io::Result<()> {
        let dir = self.root.join("raw");
        let start = hour.start;
        self.fault("rollup")?;
        let raws: Vec<RawSeries> = hour.series.iter().map(|s| RawSeries { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
        for tier in self.tiers.rollups() {
            store::rollup_into(&mut self.scratch, &self.root, &tier, start, hour.interval, &raws)?;
        }
        let data = hour.encode(&mut self.scratch)?;
        self.fault("raw")?;
        sys::write_atomic(&dir, &store::chunk_name(start), &data)?;
        self.sealed += 1;
        // time retention and budgets, counting this newly written chunk
        self.retention(sys::now());
        Ok(())
    }

    /// Time retention per tier, then the size budgets. Returns what the
    /// budgets deleted. After a jump of the clock by a week or more the time
    /// pass goes by the time before it, until a day of samples is stored at
    /// the new time.
    pub fn retention(&mut self, now: i64) -> crate::budget::Trimmed {
        let mut removed = 0;
        let mut hours = store::list_chunks(&self.root.join("raw"));
        hours.extend(self.pending.iter().map(|p| p.start));
        hours.sort_unstable();
        hours.dedup();
        let trusted = store::trusted_now(&hours, now);
        if trusted != now && !self.clock_doubted {
            elog!("nothing was stored for {} days before now: keeping old data until a day of samples is stored", (now - trusted) / 86400);
        }
        self.clock_doubted = trusted != now;
        self.kept_from = trusted;
        for (i, mut t) in self.tiers.all().into_iter().enumerate() {
            if let Some(r) = self.time_retention {
                t.retention = r[i];
            }
            self.kept_from = self.kept_from.min(trusted.saturating_sub(t.retention));
            removed += store::apply_retention(&self.root, &t, trusted);
        }
        let t = crate::budget::enforce(&self.root, &self.tiers, &self.budgets, now);
        self.oldest = None;
        if t.count() > 0 && !self.quiet {
            elog!("storage budget: {}", t.describe());
        }
        // deleted files are no longer listed, so nothing to forget
        if removed + t.count() > 0 {
            self.cache.changed(&self.root, &[]);
        }
        t
    }

    /// What is older than this has passed every retention (as of the last
    /// retention pass).
    pub fn kept_from(&self) -> i64 {
        self.kept_from
    }

    /// Flush (the open chunk stays in the WAL for the next start).
    pub fn close(&mut self) {
        self.sync();
    }

    // ------------------------------------------------------------ queries

    /// The tiers a query picks from, by what each holds
    /// ([`store::bound_tiers`]).
    pub fn query_tiers(&mut self, now: i64) -> Tiers {
        let oldest = self.oldest_files();
        store::bound_tiers(&self.tiers, oldest, now)
    }

    /// The start of each tier's oldest chunk, kept between retention passes.
    fn oldest_files(&mut self) -> [Option<i64>; 3] {
        *self.oldest.get_or_insert_with(|| store::oldest_chunks(&self.root, &self.tiers))
    }

    /// The series with data in [start, end), those recorded no longer
    /// included ([`store::names_in_cached`]).
    pub fn names_in(&mut self, reg: &Registry, start: i64, end: i64) -> Vec<String> {
        let now = sys::now();
        let tiers = self.query_tiers(now);
        let overlaps = |h: i64| h < end && h.saturating_add(HOUR as i64) > start;
        let waiting = self.pending.iter().filter(|p| overlaps(p.start)).map(|p| p.chunk.as_slice());
        let mut names = store::names_in_cached(&self.root, &tiers, start, end, now, waiting, &mut self.cache, &mut self.query_scratch);
        if overlaps(self.open_start) {
            let have: std::collections::HashSet<&str, sys::FastBuildHasher> = names.iter().map(String::as_str).collect();
            let extra: Vec<String> =
                reg.list.iter().zip(&self.cols).filter(|(s, c)| c.is_some() && !have.contains(s.name.as_str())).map(|(s, _)| s.name.clone()).collect();
            names.extend(extra);
        }
        names
    }

    /// The first time each tier (raw, 1m, 15m) holds: its oldest chunk,
    /// or the open hour (which queries of every tier read) when that is
    /// earlier or the tier has no file yet.
    pub fn oldest_held(&mut self) -> [Option<i64>; 3] {
        let oldest = self.oldest_files();
        let open = self.cols.iter().any(|c| c.is_some()).then_some(self.open_start);
        oldest.map(|o| match (o, open) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        })
    }

    /// Release reusable query scratch buffers when the query cache goes idle.
    pub fn shrink_query_scratch(&mut self) {
        self.query_scratch.clear_and_shrink();
    }

    /// Range query across files of the chosen tier plus the hours in memory.
    pub fn query(&mut self, reg: &Registry, names: &[&str], start: i64, end: i64, step: u32) -> QueryResult {
        let mut res = QueryResult::new(&[], start, start, step, "");
        self.query_into(reg, names, start, end, step, &mut res);
        res
    }

    /// Like [`Db::query`], reusing `res`'s per-series bucket allocations across
    /// back-to-back queries (avoids repeated multi-MiB mmap/munmap page faults).
    pub fn query_into(&mut self, reg: &Registry, names: &[&str], start: i64, end: i64, step: u32, res: &mut QueryResult) {
        let now = sys::now();
        let tier = store::pick_tier(&self.query_tiers(now), start, step, now);
        res.reuse(names, start, end, step, tier.name);
        if res.nb > 0 && !res.series.is_empty() {
            // hours held whole in memory: what the files have of them (a
            // reopened hour's first part, rollups written before a seal
            // failed) is not counted again
            let reopened = self.reopened.then_some(self.open_start);
            let waiting = self.pending.iter().filter(|p| Some(p.start) != reopened);
            let held: Vec<i64> = waiting.clone().map(|p| p.start).chain(reopened).collect();
            self.cache.begin(&self.root);
            let scratch = std::mem::take(&mut self.query_scratch);
            let mut sess = store::FileQuerySession::with_scratch(&self.root, tier, names, scratch).without_hours(held);
            sess.fill_cached(res, &mut self.cache);
            let mut scratch = sess.into_scratch();
            if !self.pending.is_empty() {
                let mut raw = store::FileQuerySession::with_scratch(&self.root, self.tiers.raw, names, scratch);
                for p in waiting {
                    raw.fold_chunk(&p.chunk, res);
                }
                scratch = raw.into_scratch();
            }
            self.query_scratch = scratch;
        }
        self.add_open_to_result(reg, res);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    /// Append a WAL record (length, CRC32, payload) to `w`.
    fn wal_rec(w: &mut Vec<u8>, p: &[u8]) {
        w.u32le(p.len() as u32);
        w.u32le(codec::crc32(p));
        w.extend_from_slice(p);
    }

    /// An hour well inside raw retention, which every seal applies with
    /// the real clock.
    fn recent_hour() -> i64 {
        Tiers::default().raw.chunk_start(sys::now()) - 10 * 3600
    }

    /// Value of `name` at `slot` in the raw chunk file of hour `start`.
    fn raw_at(root: &Path, start: i64, name: &str, slot: usize) -> i64 {
        let data = store::read_chunk(&root.join("raw"), start).unwrap();
        let s = Hour::decode(&data, start).unwrap().series;
        s.iter().find(|s| s.name == name).map_or(MISSING, |s| s.vals[slot])
    }

    /// Samples of "cpu" in minute `minute` of `hour`, from the 1m files.
    fn m1_n(root: &Path, hour: i64, minute: usize) -> i64 {
        let mut res = QueryResult::new(&["cpu"], hour, hour + 3600, 60, "1m");
        store::query_files(root, &Tiers::default().m1, &mut res);
        res.series[0].aggs[minute].n
    }

    fn fresh_db(root: &Path) -> (Db, Registry) {
        let mut db = Db::new(root, Tiers::default()).unwrap();
        db.quiet = true;
        (db, Registry::new())
    }

    /// The daemon's queries answer from its chunk cache as from the files,
    /// across its own seals, which forget only the chunks they rewrote and
    /// count each seal in the generation.
    #[test]
    fn queries_pick_the_tier_that_holds_the_data() {
        let root = TmpDir::new("dbpick");
        let (mut db, _reg) = fresh_db(&root.0);
        let now = sys::now();
        let day = 86400;
        // raw extended to a year, 1m to ten, holding 40 and 400 days
        db.tiers.raw.retention = 365 * day;
        db.tiers.m1.retention = 3650 * day;
        for (t, age) in [("raw", 40 * day), ("1m", 400 * day)] {
            let d = store::tier_dir(&root.0, t);
            sys::mkdirp(&d).unwrap();
            std::fs::write(d.join(store::chunk_name(now - age - (now - age).rem_euclid(3600))), b"x").unwrap();
        }
        let pick = |db: &mut Db, start: i64| store::pick_tier(&db.query_tiers(now), start, 1, now).name;
        assert_eq!(pick(&mut db, now - 35 * day), "raw");
        assert_eq!(pick(&mut db, now - 60 * day), "1m", "raw holds 40 days, not its year");
        assert_eq!(pick(&mut db, now - 1000 * day), "15m", "1m holds 400 days");
        // ST-3: a disk limit left raw 10 hours: 1m has the rest
        let short = TmpDir::new("dbpick-short");
        let (mut sdb, _reg) = fresh_db(&short.0);
        for (t, age) in [(sdb.tiers.raw, 10 * 3600), (sdb.tiers.m1, 20 * day)] {
            let d = store::tier_dir(&short.0, t.name);
            sys::mkdirp(&d).unwrap();
            std::fs::write(d.join(store::chunk_name(t.chunk_start(now - age))), b"x").unwrap();
        }
        assert_eq!(pick(&mut sdb, now - 5 * 3600), "raw");
        assert_eq!(pick(&mut sdb, now - 3 * day), "1m");
        // an empty tier, or one younger than its default: as before
        db.tiers.raw.retention = 30 * day;
        assert_eq!(pick(&mut db, now - 29 * day), "raw");
        let fresh = TmpDir::new("dbpick-fresh");
        let (mut db, _reg) = fresh_db(&fresh.0);
        assert_eq!(pick(&mut db, now - 3 * 3600), "raw");
    }

    #[test]
    fn cached_queries_follow_seals() {
        let root = TmpDir::new("dbcache");
        let root = &root.0;
        let (mut db, mut reg) = fresh_db(root);
        reg.add("cpu", 1);
        let hour = recent_hour();
        let uncached = |db: &Db, reg: &Registry, step: u32| {
            let tier = store::pick_tier(&db.tiers, hour, step, sys::now());
            let mut res = QueryResult::new(&["cpu", "x"], hour, hour + 4 * 3600, step, tier.name);
            store::query_files(root, &tier, &mut res);
            db.add_open_to_result(reg, &mut res);
            res
        };
        let gen_len = || store::generation(root).map_or(0, |g| g.0);
        for h in 0..3 {
            for t in (hour + h * 3600..hour + (h + 1) * 3600).step_by(7) {
                db.append(&mut reg, t, &[t % 1000]).unwrap();
            }
            let g = gen_len();
            // the first sample of the next hour seals this one
            db.append(&mut reg, hour + (h + 1) * 3600, &[1]).unwrap();
            assert!(gen_len() > g, "a seal counts in the generation");
            let held = db.cache.bytes();
            let (hits, misses) = (db.cache.hits, db.cache.misses);
            for step in [1, 60, 900] {
                for _ in 0..2 {
                    let got = db.query(&reg, &["cpu", "x"], hour, hour + 4 * 3600, step);
                    let want = uncached(&db, &reg, step);
                    for (a, b) in got.series.iter().zip(&want.series) {
                        for (x, y) in a.aggs.iter().zip(&b.aggs) {
                            assert_eq!((x.n, x.min, x.max, x.sum.to_bits()), (y.n, y.min, y.max, y.sum.to_bits()));
                        }
                    }
                }
            }
            if h > 0 {
                // the raw hours sealed before stay cached
                assert!(held > 0 && db.cache.hits >= hits + h as u64, "hits {} -> {}", hits, db.cache.hits);
                assert!(db.cache.misses > misses, "the rewritten rollups are read again");
            }
        }
    }

    #[test]
    fn rollups_are_rebuilt_after_a_crash_between_raw_chunk_and_rollups() {
        // regression (#48): recover took an existing raw chunk as a finished
        // seal and dropped the WAL, so rollups a crash had cut short were
        // never built
        let root = TmpDir::new("sealcrash");
        let root = &root.0;
        let hour = recent_hour();
        let wal = {
            let (mut db, mut reg) = fresh_db(root);
            db.recover(&mut reg, hour).unwrap();
            reg.add("cpu", 1);
            for t in hour..hour + 100 {
                db.append(&mut reg, t, &[t - hour]).unwrap();
            }
            db.sync();
            let wal = std::fs::read(root.join("wal")).unwrap();
            db.append(&mut reg, hour + 3600, &[1]).unwrap();
            wal
        };
        assert_eq!(m1_n(root, hour, 0), 60);
        // the state such a crash leaves: raw chunk written, rollups not, WAL intact
        std::fs::remove_dir_all(root.join("1m")).unwrap();
        std::fs::remove_dir_all(root.join("15m")).unwrap();
        std::fs::write(root.join("wal"), &wal).unwrap();
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour + 3605).unwrap();
        assert_eq!((m1_n(root, hour, 0), m1_n(root, hour, 1)), (60, 40));
        assert_eq!(raw_at(root, hour, "cpu", 99), 99);
    }

    #[test]
    fn a_failed_rollup_keeps_the_hour_until_it_can_be_stored() {
        // regression (#48): a rollup that failed was only logged, after the
        // raw chunk was written, so its hour never got rollups
        let root = TmpDir::new("rollupfail");
        let root = &root.0;
        let hour = recent_hour();
        {
            let (mut db, mut reg) = fresh_db(root);
            db.recover(&mut reg, hour).unwrap();
            reg.add("cpu", 1);
            for t in hour..hour + 10 {
                db.append(&mut reg, t, &[t - hour]).unwrap();
            }
            db.faults = vec!["rollup"];
            db.append(&mut reg, hour + 3600, &[1]).unwrap();
            assert!(store::list_chunks(&root.join("raw")).is_empty(), "no raw chunk without its rollups");
            assert!(root.join("wal.0").exists());
            db.sync();
            // a crash
        }
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour + 3605).unwrap();
        assert_eq!(raw_at(root, hour, "cpu", 9), 9);
        assert_eq!(m1_n(root, hour, 0), 10);
        assert!(!root.join("wal.0").exists());
        // the open hour survived too
        assert_eq!(db.value_at(reg.find("cpu").unwrap(), hour + 3600), 1);
    }

    #[test]
    fn a_full_disk_keeps_collecting_and_stores_the_hour_later() {
        // regression (#49): a failed seal dropped every later sample, and
        // retention, which could have freed space, ran only after a seal
        // that succeeded
        let root = TmpDir::new("diskfull");
        let root = &root.0;
        let hour = recent_hour();
        let expired = hour - 40 * 86400;
        let (mut db, mut reg) = fresh_db(root);
        let j = crate::changes::Journal::open(None, hour).shared();
        db.changes = Some(j.clone());
        std::fs::write(root.join("raw").join(store::chunk_name(expired)), b"old").unwrap();
        // a day stored since: the clock is not in doubt
        for h in 1..=24 {
            std::fs::write(root.join("raw").join(store::chunk_name(hour - h * 3600)), b"x").unwrap();
        }
        db.recover(&mut reg, hour).unwrap();
        let cpu = reg.add("cpu", 1);
        for t in hour..hour + 10 {
            db.append(&mut reg, t, &[t - hour]).unwrap();
        }
        db.faults = vec!["rollup", "raw"];
        db.append(&mut reg, hour + 3600, &[7]).unwrap();
        db.append(&mut reg, hour + 3601, &[8]).unwrap();
        assert_eq!((db.value_at(cpu, hour + 3600), db.value_at(cpu, hour + 3601)), (7, 8));
        let raw = || store::list_chunks(&root.join("raw"));
        assert!(!raw().contains(&expired) && !raw().contains(&hour), "retention ran before the write");
        assert!(root.join("wal.0").exists());
        // a client syncs while the hour waits: it is in neither the files
        // nor the open hour, so storing it later is a change into the past
        let c = j.borrow_mut().cursor();
        assert!(j.borrow().since(&c).unwrap() > hour);
        // space is free again; the next retry (once a minute) stores the hour
        db.faults.clear();
        db.append(&mut reg, hour + 3602, &[9]).unwrap();
        assert!(!raw().contains(&hour), "not retried within the minute");
        db.retry_every_ns = 0;
        db.append(&mut reg, hour + 3603, &[9]).unwrap();
        assert_eq!(raw_at(root, hour, "cpu", 9), 9);
        assert_eq!(m1_n(root, hour, 0), 10);
        assert_eq!(j.borrow().since(&c).unwrap(), hour);
        assert!(!root.join("wal.0").exists());
        assert_eq!(db.value_at(cpu, hour + 3601), 8);
    }

    #[test]
    fn a_wal_write_that_fails_part_way_does_not_corrupt_the_wal() {
        // regression (#50): the retry appended the whole buffer after the
        // torn record, where replay stops
        let root = TmpDir::new("waltorn");
        let root = &root.0;
        let hour = recent_hour();
        {
            let (mut db, mut reg) = fresh_db(root);
            db.recover(&mut reg, hour).unwrap();
            reg.add("cpu", 1);
            for t in hour..hour + 10 {
                db.append(&mut reg, t, &[t - hour]).unwrap();
            }
            db.sync();
            for t in hour + 10..hour + 20 {
                db.append(&mut reg, t, &[t - hour]).unwrap();
            }
            db.faults = vec!["wal"];
            db.sync();
            db.faults.clear();
            for t in hour + 20..hour + 30 {
                db.append(&mut reg, t, &[t - hour]).unwrap();
            }
            db.sync();
            // a crash
        }
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour + 40).unwrap();
        let cpu = reg.find("cpu").unwrap();
        assert_eq!((db.value_at(cpu, hour + 15), db.value_at(cpu, hour + 29)), (15, 29));
    }

    #[test]
    fn a_clock_set_back_seals_and_reopens_the_earlier_hour() {
        // regression (#54): samples before the open hour were dropped until
        // the clock came round to it again
        let root = TmpDir::new("clockback");
        let root = &root.0;
        let hour = recent_hour();
        let (mut db, mut reg) = fresh_db(root);
        let j = crate::changes::Journal::open(None, hour).shared();
        db.changes = Some(j.clone());
        db.recover(&mut reg, hour).unwrap();
        let cpu = reg.add("cpu", 1);
        for t in hour..hour + 10 {
            db.append(&mut reg, t, &[t - hour]).unwrap();
        }
        // the clock jumps ahead (sealing `hour`), then is set back into `hour`
        for t in hour + 5 * 3600 + 10..hour + 5 * 3600 + 20 {
            db.append(&mut reg, t, &[1000]).unwrap();
        }
        // a client synced at the jump sees the writes behind it
        let c = j.borrow_mut().cursor();
        for t in hour + 20..hour + 30 {
            db.append(&mut reg, t, &[t - hour]).unwrap();
        }
        assert_eq!((db.open_start, db.value_at(cpu, hour + 25)), (hour, 25));
        assert_eq!(j.borrow().since(&c).unwrap(), hour + 20);
        assert_eq!(raw_at(root, hour + 5 * 3600, "cpu", 15), 1000);
        // sealing `hour` again merges with its raw chunk rather than replacing it
        db.append(&mut reg, hour + 3600, &[1]).unwrap();
        assert_eq!((raw_at(root, hour, "cpu", 5), raw_at(root, hour, "cpu", 25)), (5, 25));
        assert_eq!(m1_n(root, hour, 0), 20);
    }

    #[test]
    fn recover_seals_a_wal_hour_ahead_of_the_clock() {
        // regression (#54): a WAL hour in the future survived restarts, and
        // every sample before it was dropped
        let root = TmpDir::new("walahead");
        let root = &root.0;
        let hour = recent_hour();
        {
            let (mut db, mut reg) = fresh_db(root);
            db.recover(&mut reg, hour + 5 * 3600).unwrap();
            reg.add("cpu", 1);
            db.append(&mut reg, hour + 5 * 3600 + 3, &[3]).unwrap();
            db.close();
        }
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour + 5).unwrap();
        assert_eq!(db.open_start, hour);
        assert_eq!(raw_at(root, hour + 5 * 3600, "cpu", 3), 3);
        let cpu = reg.find("cpu").unwrap();
        db.append(&mut reg, hour + 6, &[6]).unwrap();
        assert_eq!(db.value_at(cpu, hour + 6), 6);
    }

    #[test]
    fn the_wal_is_readable_without_a_daemon() {
        let root = TmpDir::new("walro");
        let root = &root.0;
        let hour: i64 = 1_796_594_400;
        {
            let mut reg = Registry::new();
            let mut db = Db::new(root, Tiers::default()).unwrap();
            db.recover(&mut reg, hour + 10).unwrap();
            reg.add("cpu", 10);
            for t in hour + 10..hour + 20 {
                db.append(&mut reg, t, &[t - hour]).unwrap();
            }
            db.sync();
            // a crash: no seal
        }
        let wal = std::fs::read(root.join("wal")).unwrap();
        let mut res = QueryResult::new(&["cpu", "nope"], hour, hour + 30, 1, "raw");
        Db::add_wal_readonly(root, Tiers::default(), &mut res);
        let cpu = res.find("cpu").unwrap();
        assert_eq!(cpu.scale, 10);
        assert_eq!((cpu.aggs[9].n, cpu.aggs[10].n, cpu.aggs[19].max, cpu.aggs[20].n), (0, 1, 19, 0));
        assert!(res.find("nope").unwrap().aggs.iter().all(|a| a.n == 0));
        assert_eq!(std::fs::read(root.join("wal")).unwrap(), wal, "read only");
        // once that hour is sealed, its chunk file holds it: not counted twice
        std::fs::write(root.join("raw").join(store::chunk_name(hour)), b"x").unwrap();
        let mut res = QueryResult::new(&["cpu"], hour, hour + 30, 1, "raw");
        Db::add_wal_readonly(root, Tiers::default(), &mut res);
        assert!(res.series[0].aggs.iter().all(|a| a.n == 0));
    }

    #[test]
    fn append_recover_torn_tail_seal() {
        let root = TmpDir::new("db");
        let root = &root.0;
        let hour = recent_hour();
        {
            let mut reg = Registry::new();
            let mut db = Db::new(root, Tiers::default()).unwrap();
            db.recover(&mut reg, hour + 10).unwrap();
            reg.add("cpu", 10);
            reg.add("mem.used", 1);
            for t in hour + 10..hour + 110 {
                db.append(&mut reg, t, &[(t % 7) * 10, 1000 + t % 3]).unwrap();
            }
            db.sync();
            // a torn write: half a record
            let mut f = OpenOptions::new().append(true).open(root.join("wal")).unwrap();
            f.write_all(&[50, 0, 0, 0, 1, 2]).unwrap();
            // no close(): crash
        }
        {
            let mut reg = Registry::new();
            reg.add("mem.used", 1); // a different registration order after restart
            let mut db = Db::new(root, Tiers::default()).unwrap();
            db.quiet = true;
            db.recover(&mut reg, hour + 200).unwrap();
            let cpu = reg.find("cpu").unwrap();
            let mem = reg.find("mem.used").unwrap();
            assert_eq!(db.value_at(cpu, hour + 50), ((hour + 50) % 7) * 10);
            assert_eq!(db.value_at(mem, hour + 109), 1000 + (hour + 109) % 3);
            assert_eq!(db.value_at(mem, hour + 110), MISSING);
            let mut vals = [5, MISSING];
            vals[mem as usize] = 7;
            vals[cpu as usize] = 3;
            db.append(&mut reg, hour + 200, &vals).unwrap();
            db.append(&mut reg, hour + 3600 + 5, &vals).unwrap();
            let q = db.query(&reg, &["cpu", "mem.used"], hour, hour + 7200, 60);
            assert_eq!(q.tier, "1m");
            assert_eq!(q.find("cpu").unwrap().aggs[1].n, 50);
            assert_eq!(q.find("cpu").unwrap().aggs[60].n, 1); // open chunk
            let r = db.query(&reg, &["cpu"], hour, hour + 7200, 1);
            assert_eq!(r.tier, "raw");
            assert_eq!(r.series[0].aggs[200].min, 3);
            db.close();
        }
        {
            let mut reg = Registry::new();
            let mut db = Db::new(root, Tiers::default()).unwrap();
            db.recover(&mut reg, hour + 3700).unwrap();
            assert_eq!(db.value_at(reg.find("cpu").unwrap(), hour + 3605), 3);
            db.sync();
        }
        {
            let mut reg = Registry::new();
            let mut db = Db::new(root, Tiers::default()).unwrap();
            db.recover(&mut reg, hour + 4 * 3600).unwrap();
            assert_eq!(store::list_chunks(&root.join("raw")), vec![hour, hour + 3600]);
        }
    }

    #[test]
    fn wal_garbage_is_tolerated() {
        let root = TmpDir::new("walfuzz");
        let _no_flush = sys::test_no_flush();
        let mut rng = codec::Rng(99);
        for _ in 0..200 {
            let mut reg = Registry::new();
            let mut db = Db::new(&root.0, Tiers::default()).unwrap();
            db.quiet = true;
            let n = rng.below(300) as usize;
            let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            std::fs::write(root.0.join("wal"), &junk).unwrap();
            db.recover(&mut reg, 1_796_594_400 + 5).unwrap();
        }
    }

    #[test]
    fn wal_with_valid_crc_but_wild_deltas_is_tolerated() {
        // CRC-valid records whose deltas overflow i64 when summed
        let root = TmpDir::new("walwild");
        let mut w = Vec::new();
        let mut rec = |p: &[u8]| wal_rec(&mut w, p);
        let mut h = vec![b'H'];
        h.i64le(1_796_594_400);
        h.u32le(1);
        rec(&h);
        let mut d = vec![b'D'];
        d.varint(0);
        d.varint(1);
        d.vstr(b"x");
        rec(&d);
        for slot in 0..3u64 {
            let mut s = vec![b'S'];
            s.varint(slot);
            s.varint(1);
            s.varint(u64::MAX - 1); // zigzag delta of about -2^63
            rec(&s);
        }
        sys::write_atomic(&root.0, "wal", &w).unwrap();
        let mut reg = Registry::new();
        let mut db = Db::new(&root.0, Tiers::default()).unwrap();
        db.recover(&mut reg, 1_796_594_400 + 5).unwrap();
        assert!(reg.find("x").is_some());
    }

    #[test]
    fn wal_replay_ignores_a_crc_valid_header_with_an_absurd_start() {
        // regression: start + slot * interval overflowed i64 (daemon crash loop)
        let now: i64 = 1_796_594_400 + 5;
        for start in [i64::MAX - 100, i64::MIN + 7, 1_796_594_400] {
            let root = TmpDir::new("walstart");
            let mut w = Vec::new();
            let mut rec = |p: &[u8]| wal_rec(&mut w, p);
            let mut h = vec![b'H'];
            h.i64le(start);
            h.u32le(1);
            rec(&h);
            let mut d = vec![b'D'];
            d.varint(0);
            d.varint(0); // scale 0 is invalid too
            d.vstr(b"x");
            rec(&d);
            let mut sm = vec![b'S'];
            sm.varint(3599);
            sm.varint(1);
            sm.varint(5);
            rec(&sm);
            sys::write_atomic(&root.0, "wal", &w).unwrap();
            let mut reg = Registry::new();
            let mut db = Db::new(&root.0, Tiers::default()).unwrap();
            db.quiet = true;
            db.recover(&mut reg, now).unwrap();
            assert_eq!(db.open_start, Tiers::default().raw.chunk_start(now));
            match reg.find("x") {
                Some(id) => {
                    assert!(sys::sane_time(start));
                    assert_eq!(reg.get(id).scale, 1);
                    db.append(&mut reg, now + 1, &[7]).unwrap();
                }
                None => {
                    assert!(!sys::sane_time(start));
                    db.append(&mut reg, now + 1, &[]).unwrap();
                }
            }
        }
    }

    #[test]
    fn wal_buf_shrinks_after_recovery_and_sync() {
        let root = TmpDir::new("walshrink");
        let hour = recent_hour();
        let mut reg = Registry::new();
        let mut db = fresh_db(&root.0).0;
        db.sync_every_ns = u64::MAX; // hold samples in wal_buf until explicit sync()
        db.recover(&mut reg, hour).unwrap();
        for i in 0..32 {
            reg.add(&format!("s.{i}"), 1);
        }
        let mut vals = vec![0i64; 32];
        for dt in 0..800 {
            for (i, v) in vals.iter_mut().enumerate() {
                *v = (dt * 17 + i as i64) % 1000;
            }
            db.append(&mut reg, hour + dt, &vals).unwrap();
        }
        assert!(db.wal_buf.capacity() > WAL_BUF_SHRINK_AT, "cap={}", db.wal_buf.capacity());
        db.sync();
        assert!(db.wal_buf.is_empty());
        assert!(db.wal_buf.capacity() <= WAL_BUF_KEEP, "cap={} after sync", db.wal_buf.capacity());
        drop(db);

        // Recovery replays the large WAL and rewrites it into wal_buf before syncing.
        let mut reg2 = Registry::new();
        let mut db2 = fresh_db(&root.0).0;
        db2.recover(&mut reg2, hour + 900).unwrap();
        assert!(db2.wal_buf.is_empty());
        assert!(db2.wal_buf.capacity() <= WAL_BUF_KEEP, "cap={} after recover", db2.wal_buf.capacity());
        assert_eq!(db2.value_at(reg2.find("s.5").unwrap(), hour + 500), (500 * 17 + 5) % 1000);
    }

    #[test]
    fn hourly_seal_rollups_match_raw_chunk_decode() {
        let root = TmpDir::new("sealdirect");
        let ref_root = TmpDir::new("sealref");
        let hour = recent_hour();
        let (mut db, mut reg) = fresh_db(&root.0);
        db.recover(&mut reg, hour).unwrap();
        reg.add("cpu", 10);
        reg.add("mem.used", 1);

        // First seal of `hour` (nothing to merge).
        for t in hour..hour + 180 {
            db.append(&mut reg, t, &[(t % 13) * 10, 1000 + t % 7]).unwrap();
        }
        db.append(&mut reg, hour + 3600, &[1, 2]).unwrap();

        let (tiers, interval) = (db.tiers, db.interval);
        let assert_rollups_match = |hours: &[i64], ref_dir: &Path| {
            let mut scratch = Scratch::new();
            for &h in hours {
                let raw_bytes = store::read_chunk(&root.0.join("raw"), h).unwrap();
                let decoded = Hour::decode(&raw_bytes, h).unwrap().series;
                let raws: Vec<RawSeries> = decoded.iter().map(|s| RawSeries { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
                for tier in tiers.rollups() {
                    store::rollup_into(&mut scratch, ref_dir, &tier, h, interval, &raws).unwrap();
                }
            }
            for tier in tiers.rollups() {
                let got = std::fs::read(store::tier_dir(&root.0, tier.name).join(store::chunk_name(tier.chunk_start(hour)))).unwrap();
                let want = std::fs::read(store::tier_dir(ref_dir, tier.name).join(store::chunk_name(tier.chunk_start(hour)))).unwrap();
                assert_eq!(got, want, "rollup mismatch for tier {}", tier.name);
            }
        };
        assert_rollups_match(&[hour], &ref_root.0);

        // Second seal of `hour` after clock set back (exercises the merge too).
        for t in hour + 180..hour + 300 {
            db.append(&mut reg, t, &[(t % 11) * 10, 2000 + t % 5]).unwrap();
        }
        db.append(&mut reg, hour + 3600 + 1, &[3, 4]).unwrap();
        let ref_root2 = TmpDir::new("sealref2");
        assert_rollups_match(&[hour + 3600, hour], &ref_root2.0);
    }

    /// Run `f` while `path` cannot be read (as with EMFILE or EIO).
    #[cfg(unix)]
    fn unreadable(path: &Path, f: impl FnOnce()) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o0)).unwrap();
        let root = File::open(path).is_ok(); // root reads it all the same
        if !root {
            f();
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// ST-2: a rollup chunk or a `wal.<n>` that could not be read was taken
    /// for absent, and overwritten or deleted.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_is_not_overwritten() {
        let root = TmpDir::new("unreadable");
        let root = &root.0;
        let hour = recent_hour() / 86400 * 86400; // three hours of one day
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour).unwrap();
        reg.add("cpu", 1);
        for t in hour..hour + 10 {
            db.append(&mut reg, t, &[1]).unwrap();
        }
        db.append(&mut reg, hour + 3600, &[2]).unwrap();
        let day = root.join("1m").join(store::chunk_name(hour));
        let before = std::fs::read(&day).unwrap();
        unreadable(&day, || {
            db.append(&mut reg, hour + 7200, &[3]).unwrap();
            assert_eq!(db.pending.len(), 1, "the hour waits");
        });
        if db.pending.is_empty() {
            return; // running as root
        }
        assert_eq!(std::fs::read(&day).unwrap(), before);
        db.sync();
        drop(db);
        let wal0 = root.join("wal.0");
        unreadable(&wal0, || {
            let (mut db, mut reg) = fresh_db(root);
            db.recover(&mut reg, hour + 7201).unwrap();
        });
        assert!(wal0.exists());
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour + 7202).unwrap();
        assert!(!wal0.exists());
        assert_eq!((m1_n(root, hour, 0), m1_n(root, hour + 3600, 0)), (10, 1));
    }

    /// ST-4: without a WAL (a full disk) sampling goes on in memory, and the
    /// WAL is created, with what was collected meanwhile, once it can be.
    #[test]
    fn samples_are_collected_while_the_wal_cannot_be_created() {
        let root = TmpDir::new("nowal");
        let root = &root.0;
        let hour = recent_hour();
        let (mut db, mut reg) = fresh_db(root);
        db.faults = vec!["wal_start", "rollup"];
        db.recover(&mut reg, hour).unwrap();
        let cpu = reg.add("cpu", 1);
        for t in hour..hour + 10 {
            db.append(&mut reg, t, &[5]).unwrap();
        }
        // the hour cannot be stored either, nor the next one's WAL created
        db.append(&mut reg, hour + 3600, &[6]).unwrap();
        db.append(&mut reg, hour + 3601, &[7]).unwrap();
        assert_eq!((db.pending.len(), db.value_at(cpu, hour + 3600), db.value_at(cpu, hour + 3601)), (1, 6, 7));
        assert!(db.wal.is_none() && db.wal_buf.is_empty());
        db.faults.clear();
        db.append(&mut reg, hour + 3602, &[8]).unwrap();
        assert!(db.wal.is_none(), "not retried within the minute");
        db.retry_every_ns = 0;
        db.append(&mut reg, hour + 3603, &[9]).unwrap();
        assert!(db.wal.is_some() && db.pending.is_empty());
        db.append(&mut reg, hour + 3604, &[10]).unwrap();
        db.sync();
        drop(db); // a crash
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour + 3605).unwrap();
        let cpu = reg.find("cpu").unwrap();
        assert_eq!([0, 1, 2, 3, 4].map(|s| db.value_at(cpu, hour + 3600 + s)), [6, 7, 8, 9, 10]);
        assert_eq!(m1_n(root, hour, 0), 10);
    }

    /// ST-7: the old log stays until its rewritten copy is on disk.
    #[test]
    fn a_start_that_cannot_write_its_wal_leaves_the_old_one() {
        let root = TmpDir::new("walkeep");
        let root = &root.0;
        let hour = recent_hour();
        {
            let (mut db, mut reg) = fresh_db(root);
            db.recover(&mut reg, hour).unwrap();
            reg.add("cpu", 1);
            db.append(&mut reg, hour + 5, &[5]).unwrap();
            db.sync();
        }
        let wal = std::fs::read(root.join("wal")).unwrap();
        let (mut db, mut reg) = fresh_db(root);
        db.faults = vec!["wal_start"];
        db.recover(&mut reg, hour + 6).unwrap();
        assert_eq!(std::fs::read(root.join("wal")).unwrap(), wal);
        drop(db);
        // and a start that can has it on disk at once, without a sync
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour + 6).unwrap();
        drop(db);
        assert_eq!(Db::read_wal(root, Tiers::default()).unwrap().0.value_at(0, hour + 5), 5);
    }

    /// A recovered hour that cannot be stored keeps its WAL as `wal.<n>`:
    /// a second stop before the disk has room again must not lose it.
    #[test]
    fn a_recovered_hour_that_cannot_be_stored_survives_another_stop() {
        // (at the start itself; or at the end of the hour, after a start
        // that could not make a new WAL)
        for (step, later) in [("rollup", false), ("raw", false), ("rollup", true), ("raw", true)] {
            let root = TmpDir::new("recfail");
            let root = &root.0;
            let hour = recent_hour();
            {
                let (mut db, mut reg) = fresh_db(root);
                db.recover(&mut reg, hour).unwrap();
                reg.add("cpu", 1);
                db.append(&mut reg, hour + 5, &[5]).unwrap();
                db.sync();
            }
            {
                let (mut db, mut reg) = fresh_db(root);
                if later {
                    db.faults = vec!["wal_start"];
                    db.recover(&mut reg, hour + 6).unwrap();
                    db.faults = vec![step];
                    let _ = db.append(&mut reg, hour + 3600, &[6]);
                } else {
                    db.faults = vec![step];
                    db.recover(&mut reg, hour + 3600).unwrap();
                }
                assert!(root.join("wal.0").exists(), "{step} later={later}");
            }
            let (mut db, mut reg) = fresh_db(root);
            db.recover(&mut reg, hour + 3601).unwrap();
            let r = db.query(&reg, &["cpu"], hour, hour + 3600, 3600);
            assert_eq!((r.series[0].aggs[0].n, r.series[0].aggs[0].max), (1, 5), "{step} later={later}");
        }
    }

    /// ST-8: a changed `interval` keeps the open hour, the waiting hours
    /// and the stored chunks, each at the interval it was sampled at.
    #[test]
    fn a_changed_interval_keeps_what_was_sampled_before() {
        let root = TmpDir::new("newinterval");
        let root = &root.0;
        let hour = recent_hour();
        let at = |iv: u32| {
            let mut tiers = Tiers::default();
            tiers.raw.interval = iv;
            let mut db = Db::new(root, tiers).unwrap();
            db.quiet = true;
            (db, Registry::new())
        };
        {
            let (mut db, mut reg) = at(1);
            db.recover(&mut reg, hour).unwrap();
            reg.add("cpu", 1);
            db.append(&mut reg, hour, &[4]).unwrap();
            db.faults = vec!["rollup"];
            // `hour` waits in wal.0, the next one is open
            for t in hour + 3600..hour + 3600 + 600 {
                db.append(&mut reg, t, &[10]).unwrap();
            }
            db.sync();
        }
        let (mut db, mut reg) = at(2);
        db.recover(&mut reg, hour + 3600 + 600).unwrap();
        let cpu = reg.add("cpu", 1);
        assert_eq!(raw_at(root, hour, "cpu", 0), 4);
        assert_eq!(raw_at(root, hour + 3600, "cpu", 599), 10);
        let mut vals = vec![MISSING; reg.count()];
        vals[cpu as usize] = 20;
        for t in (hour + 3600 + 600..hour + 7200).step_by(2) {
            db.append(&mut reg, t, &vals).unwrap();
        }
        let n = |db: &mut Db, reg: &Registry, step| {
            let q = db.query(reg, &["cpu"], hour + 3600, hour + 7200, step);
            (q.series[0].aggs.iter().map(|a| a.n).sum::<i64>(), q.series[0].aggs.iter().map(|a| a.sum).sum::<f64>())
        };
        assert_eq!(n(&mut db, &reg, 2).0, 600 + 1500);
        db.append(&mut reg, hour + 7200, &vals).unwrap();
        // merged on 1 s slots, each 2 s sample filling two
        assert!(store::list_chunks(&root.join("raw")).contains(&(hour + 3600)));
        assert!(!root.join("raw").join(format!("{}.vch.bad", hour + 3600)).exists());
        for step in [1, 60] {
            assert_eq!(n(&mut db, &reg, step), (3600, 600.0 * 10.0 + 3000.0 * 20.0));
        }
    }

    /// ST-8: a WAL that does not read is moved aside, not cleared.
    #[test]
    fn a_wal_that_does_not_read_is_kept() {
        let root = TmpDir::new("walbad");
        std::fs::write(root.0.join("wal"), b"not a log").unwrap();
        let (mut db, mut reg) = fresh_db(&root.0);
        db.recover(&mut reg, recent_hour()).unwrap();
        assert_eq!(std::fs::read(root.0.join("wal.bad")).unwrap(), b"not a log");
    }

    /// ST-10: hours that wait to be stored are in query answers, once,
    /// also when their rollups were written before the failure.
    #[test]
    fn queries_read_the_hours_that_wait() {
        let root = TmpDir::new("pendq");
        let hour = recent_hour();
        for fault in ["rollup", "raw"] {
            let root = root.0.join(fault);
            let (mut db, mut reg) = fresh_db(&root);
            db.recover(&mut reg, hour).unwrap();
            reg.add("cpu", 1);
            for t in hour..hour + 100 {
                db.append(&mut reg, t, &[3]).unwrap();
            }
            db.faults = vec![fault];
            db.append(&mut reg, hour + 3600, &[4]).unwrap();
            assert_eq!(db.pending.len(), 1);
            for step in [1, 60, 900] {
                let q = db.query(&reg, &["cpu"], hour - 3600, hour + 7200, step);
                let total: (i64, f64) = q.series[0].aggs.iter().fold((0, 0.0), |(n, s), a| (n + a.n, s + a.sum));
                assert_eq!(total, (101, 304.0), "{fault}, step {step}");
            }
        }
    }

    /// ST-13: an hour opened again counts each slot once, at the newer
    /// value, before it is sealed again as after.
    #[test]
    fn a_reopened_hour_is_counted_once() {
        let root = TmpDir::new("reopen");
        let root = &root.0;
        let hour = recent_hour();
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour).unwrap();
        reg.add("cpu", 1);
        for t in hour..hour + 120 {
            db.append(&mut reg, t, &[10]).unwrap();
        }
        db.append(&mut reg, hour + 3600, &[0]).unwrap();
        // the clock goes back by an hour: 60 s are sampled a second time
        for t in hour + 60..hour + 180 {
            db.append(&mut reg, t, &[25]).unwrap();
        }
        for sealed in [false, true] {
            for step in [1, 60, 900] {
                let q = db.query(&reg, &["cpu"], hour, hour + 3600, step);
                let total: (i64, f64) = q.series[0].aggs.iter().fold((0, 0.0), |(n, s), a| (n + a.n, s + a.sum));
                assert_eq!(total, (180, 3600.0), "sealed {sealed}, step {step}");
            }
            if !sealed {
                db.append(&mut reg, hour + 3601, &[0]).unwrap();
            }
        }
    }

    /// D-24: series without a value in the WAL's hour, and those of removed
    /// features, do not come back at each start.
    #[test]
    fn series_no_longer_recorded_leave_the_registry() {
        let root = TmpDir::new("regdrop");
        let root = &root.0;
        let hour = recent_hour();
        {
            let (mut db, mut reg) = fresh_db(root);
            db.recover(&mut reg, hour).unwrap();
            for n in ["cpu", "gone", "tok.cost"] {
                reg.add(n, 1);
            }
            db.append(&mut reg, hour + 1, &[1, MISSING, 3]).unwrap();
            db.sync();
        }
        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour + 2).unwrap();
        assert_eq!(reg.list.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["cpu"]);
    }

    /// ST-5: one sample from a clock a month ahead expires nothing.
    #[test]
    fn a_clock_jump_does_not_expire_history() {
        let root = TmpDir::new("clockjump");
        let (mut db, _reg) = fresh_db(&root.0);
        let now = sys::now();
        let raw = root.0.join("raw");
        let hours: Vec<i64> = (1..=30).map(|h| db.tiers.raw.chunk_start(now) - h * 3600).collect();
        for &h in &hours {
            std::fs::write(raw.join(store::chunk_name(h)), b"x").unwrap();
        }
        db.retention(now + 31 * 86400);
        assert_eq!(store::list_chunks(&raw).len(), 30);
        // a day of samples at the new time
        for h in 0..24 {
            std::fs::write(raw.join(store::chunk_name(hours[0] + 31 * 86400 + h * 3600)), b"x").unwrap();
        }
        db.retention(now + 32 * 86400);
        assert_eq!(store::list_chunks(&raw).len(), 24);
    }

    /// Bit-identical parity of `Db::add_open_to_result` (window-clipped,
    /// division-free `fold_raw::<i32>`) against a naive slot-by-slot reference
    /// across intervals, steps, tail/misaligned windows, gaps, extremes, and rescaling.
    #[test]
    fn add_open_to_result_matches_naive_reference() {
        fn naive_open(db: &Db, reg: &Registry, res: &mut QueryResult) {
            if res.nb == 0 || db.interval == 0 {
                return;
            }
            let (rstart, step, nb, end, iv) = (res.start, res.step.max(1) as i64, res.nb as i64, res.end(), db.interval as i64);
            let slots = db.slots as usize;
            let any_slot_in_range = (0..slots).any(|i| {
                let t = db.open_start.saturating_add(i as i64 * iv);
                t >= rstart && t < end && (t - rstart) / step < nb
            });
            if !any_slot_in_range {
                return;
            }
            for si in 0..res.series.len() {
                let Some(id) = reg.find(&res.series[si].name) else { continue };
                let Some(Some(c)) = db.cols.get(id as usize) else { continue };
                let scale = reg.get(id).scale;
                let sr = &mut res.series[si];
                if sr.scale == 0 {
                    sr.scale = scale;
                }
                let to_scale = sr.scale;
                for (i, &raw) in c.iter().enumerate() {
                    let t = db.open_start.saturating_add(i as i64 * iv);
                    if t >= end {
                        break;
                    }
                    if t < rstart || raw == NONE32 {
                        continue;
                    }
                    let b = (t - rstart) / step;
                    if b >= nb {
                        break;
                    }
                    let v = raw as i64;
                    let a = &mut sr.aggs[b as usize];
                    a.add_raw(if scale == to_scale { v } else { store::rescale(v, scale, to_scale) });
                    a.add_secs(iv);
                }
            }
        }

        let hour = recent_hour();
        for interval in [1u32, 2, 5] {
            let mut tiers = Tiers::default();
            tiers.raw.interval = interval;
            let mut db = Db::detached(Path::new("/nonexistent"), tiers);
            db.open_start = hour;
            let mut reg = Registry::new();
            let id_dense = reg.add("cpu", 10);
            let id_gaps = reg.add("d.nvme0.u", 100);
            let id_ext = reg.add("extreme", 1);
            let _id_empty = reg.add("empty", 10);
            let slots = db.slots as usize;
            for s in 0..slots {
                db.put(id_dense, s as u32, ((s as i64 * 17) % 1000) - 250);
                if s % 7 != 0 && s % 11 != 3 {
                    db.put(id_gaps, s as u32, (s as i64 * 31) % 5000);
                }
                match s % 5 {
                    0 => db.put(id_ext, s as u32, i32::MIN as i64 + 1),
                    1 => db.put(id_ext, s as u32, i32::MAX as i64),
                    2 => db.put(id_ext, s as u32, 0),
                    _ => {}
                }
            }
            let names = ["cpu", "d.nvme0.u", "extreme", "empty", "missing_series"];
            let windows = [
                (hour + 3599, hour + 3600), // 1s tail
                (hour + 3570, hour + 3600), // 30s tail
                (hour, hour + 3600),        // full hour
                (hour - 13, hour + 1807),   // misaligned across start
                (hour + 7, hour + 3593),    // misaligned interior
                (hour + 1800, hour + 5400), // overlapping end
                (hour - 3600, hour),        // completely before
                (hour + 3600, hour + 7200), // completely after
                (hour + 100, hour + 100),   // empty query (nb == 0)
            ];
            for step in [1u32, 2, 13, 60, 3600] {
                for (q0, q1) in windows {
                    for preset_scale in [0u32, 1000] {
                        let mut got = QueryResult::new(&names, q0, q1, step, "raw");
                        let mut want = QueryResult::new(&names, q0, q1, step, "raw");
                        if preset_scale != 0 {
                            got.series[0].scale = preset_scale;
                            want.series[0].scale = preset_scale;
                        }
                        db.add_open_to_result(&reg, &mut got);
                        naive_open(&db, &reg, &mut want);
                        for si in 0..names.len() {
                            assert_eq!(got.series[si].scale, want.series[si].scale, "iv={interval} step={step} [{q0},{q1}) si={si} preset={preset_scale}");
                            for (b, (g, w)) in got.series[si].aggs.iter().zip(&want.series[si].aggs).enumerate() {
                                assert_eq!(
                                    (g.n, g.min, g.max, g.sum.to_bits(), g.secs),
                                    (w.n, w.min, w.max, w.sum.to_bits(), w.secs),
                                    "iv={interval} step={step} [{q0},{q1}) si={si} b={b} preset={preset_scale}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn db_names_in_caches_hits_updates_on_seal_and_invalidates_on_delete_and_generation() {
        let root = TmpDir::new("dbnames");
        let root = &root.0;
        let (mut db, mut reg) = fresh_db(root);
        let hour = recent_hour();
        let cpu = reg.add("cpu", 10);
        let mem = reg.add("mem.used", 1);

        // Seal hour 0 with cpu + mem.used
        db.append(&mut reg, hour, &[50, 1000]).unwrap();
        db.append(&mut reg, hour + 3600, &[60, MISSING]).unwrap();

        // First names_in populates catalog on hour 0; second hits catalog with 0 misses.
        let n0 = db.names_in(&reg, hour, hour + 3600);
        assert_eq!(n0, ["cpu", "mem.used"]);
        let (hits0, misses0) = (db.cache.name_catalog_hits, db.cache.name_catalog_misses);
        let n1 = db.names_in(&reg, hour, hour + 3600);
        assert_eq!(n1, n0);
        assert!(db.cache.name_catalog_hits > hits0, "repeat names_in should hit catalog");
        assert_eq!(db.cache.name_catalog_misses, misses0, "repeat names_in should have 0 catalog misses");

        // Sealing hour 1 with a new series ("disk.r") pre-populates the raw chunk
        // catalog immediately so names_in sees "disk.r" with 0 catalog misses!
        let disk = reg.add("disk.r", 1);
        assert_eq!(disk, 2);
        db.append(&mut reg, hour + 3601, &[61, MISSING, 99]).unwrap();
        db.append(&mut reg, hour + 2 * 3600, &[70, MISSING, MISSING]).unwrap();
        let (hits1, misses1) = (db.cache.name_catalog_hits, db.cache.name_catalog_misses);
        let n2 = db.names_in(&reg, hour, hour + 2 * 3600);
        assert_eq!(n2, ["cpu", "mem.used", "disk.r"]);
        assert!(db.cache.name_catalog_hits >= hits1 + 2);
        assert_eq!(db.cache.name_catalog_misses, misses1, "sealed raw chunk pre-populated name catalog");

        // Matches uncached store::names_in exactly.
        let now = sys::now();
        let tiers = db.query_tiers(now);
        let uncached = store::names_in(root, &tiers, hour, hour + 2 * 3600, now, std::iter::empty());
        assert_eq!(n2, uncached);

        // Deleting hour 1 + calling changed() (as retention does) prunes deleted
        // chunks so "disk.r" disappears from names_in!
        std::fs::remove_file(root.join("raw").join(store::chunk_name(hour + 3600))).unwrap();
        db.cache.changed(root, &[]);
        let n3 = db.names_in(&reg, hour, hour + 2 * 3600);
        assert_eq!(n3, ["cpu", "mem.used"]);

        // External rewrite + generation bump invalidates catalog and reveals new series.
        let mut s = Scratch::new();
        let mut w = store::ChunkWriter::new(store::Kind::Raw, hour, 1, 3600);
        w.add_series(&mut s, "net.rx", 1, &[&vec![1i64; 3600]]).unwrap();
        sys::write_atomic(root.join("raw"), &store::chunk_name(hour), &w.finish()).unwrap();
        store::bump_generation(root).unwrap();
        let n4 = db.names_in(&reg, hour, hour + 3600);
        assert_eq!(n4, ["net.rx"]);
        let _ = (cpu, mem);
    }

    #[test]
    fn streaming_wal_replay_tolerates_corrupt_oversized_record_length() {
        let root = TmpDir::new("walhuge");
        let root = &root.0;
        let hour = recent_hour();
        {
            let (mut db, mut reg) = fresh_db(root);
            db.recover(&mut reg, hour).unwrap();
            reg.add("cpu", 10);
            db.append(&mut reg, hour + 5, &[420]).unwrap();
            db.sync();
        }
        // Append a torn record claiming u32::MAX payload length: streaming replay
        // must treat it as a torn tail without trying to allocate 4 GiB.
        let mut wal = std::fs::read(root.join("wal")).unwrap();
        wal.u32le(u32::MAX);
        wal.u32le(0xdead_beef);
        std::fs::write(root.join("wal"), &wal).unwrap();

        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, hour + 3600).unwrap();
        assert_eq!(raw_at(root, hour, "cpu", 5), 420);
        assert_eq!(m1_n(root, hour, 0), 1);
    }

    #[test]
    fn streaming_wal_replay_handles_mid_record_truncation_torn_header_bad_crc_and_i32_extremes() {
        let hour = recent_hour();
        // Build a valid WAL containing 2 samples with extreme i32 values.
        let src = TmpDir::new("waledge-src");
        {
            let (mut db, mut reg) = fresh_db(&src.0);
            db.recover(&mut reg, hour).unwrap();
            reg.add("lo", 1);
            reg.add("hi", 1);
            db.append(&mut reg, hour + 1, &[i32::MIN as i64 + 1, i32::MAX as i64]).unwrap();
            db.append(&mut reg, hour + 2, &[i32::MAX as i64, i32::MIN as i64 + 1]).unwrap();
            db.sync();
        }
        let good_wal = std::fs::read(src.0.join("wal")).unwrap();
        // 1) Truncate mid-payload inside the second sample record (last 3 bytes).
        {
            let root = TmpDir::new("waledge-mid");
            std::fs::write(root.0.join("wal"), &good_wal[..good_wal.len() - 3]).unwrap();
            let (mut db, mut reg) = fresh_db(&root.0);
            db.recover(&mut reg, hour + 3600).unwrap();
            assert_eq!(raw_at(&root.0, hour, "lo", 1), i32::MIN as i64 + 1);
            assert_eq!(raw_at(&root.0, hour, "hi", 1), i32::MAX as i64);
            assert_eq!(raw_at(&root.0, hour, "lo", 2), MISSING, "truncated second sample dropped");
        }
        // 2) Torn 5-byte record header appended at EOF.
        {
            let root = TmpDir::new("waledge-eofhdr");
            let mut w = good_wal.clone();
            w.extend_from_slice(&[1, 2, 3, 4, 5]);
            std::fs::write(root.0.join("wal"), &w).unwrap();
            let (mut db, mut reg) = fresh_db(&root.0);
            db.recover(&mut reg, hour + 3600).unwrap();
            assert_eq!(raw_at(&root.0, hour, "lo", 1), i32::MIN as i64 + 1);
            assert_eq!(raw_at(&root.0, hour, "lo", 2), i32::MAX as i64);
            assert_eq!(raw_at(&root.0, hour, "hi", 2), i32::MIN as i64 + 1);
        }
        // 3) Bad CRC on an appended valid-length record.
        {
            let root = TmpDir::new("waledge-crc");
            let mut w = good_wal;
            w.u32le(4);
            w.u32le(0x1234_5678);
            w.extend_from_slice(b"junk");
            std::fs::write(root.0.join("wal"), &w).unwrap();
            let (mut db, mut reg) = fresh_db(&root.0);
            db.recover(&mut reg, hour + 3600).unwrap();
            assert_eq!(raw_at(&root.0, hour, "lo", 2), i32::MAX as i64);
            assert_eq!(m1_n(&root.0, hour, 0), 0); // "cpu" absent
            let mut q = QueryResult::new(&["lo", "hi"], hour, hour + 3600, 60, "1m");
            store::query_files(&root.0, &Tiers::default().m1, &mut q);
            assert_eq!(q.find("lo").unwrap().aggs[0].min, i32::MIN as i64 + 1);
            assert_eq!(q.find("lo").unwrap().aggs[0].max, i32::MAX as i64);
            assert_eq!(q.find("hi").unwrap().aggs[0].min, i32::MIN as i64 + 1);
            assert_eq!(q.find("hi").unwrap().aggs[0].max, i32::MAX as i64);
        }
        // 4) Real Db::retention removes an expired chunk and updates Db::names_in.
        {
            let root = TmpDir::new("dbnames-ret");
            let (mut db, mut reg) = fresh_db(&root.0);
            let now = sys::now();
            let recent = db.tiers.raw.chunk_start(now) - 2 * 3600;
            let expired = db.tiers.raw.chunk_start(now) - 40 * 86400;
            let raw_dir = root.0.join("raw");
            let mut s = Scratch::new();
            let write_raw = |s: &mut Scratch, start: i64, nm: &str| {
                let mut w = store::ChunkWriter::new(store::Kind::Raw, start, 1, 3600);
                w.add_series(s, nm, 1, &[&vec![1i64; 3600]]).unwrap();
                sys::write_atomic(&raw_dir, &store::chunk_name(start), &w.finish()).unwrap();
            };
            write_raw(&mut s, expired, "old.disk");
            // 24 recent hours so clock-jump guard trusts `now`
            for h in 1..=24 {
                write_raw(&mut s, recent - h * 3600, "cpu");
            }
            store::bump_generation(&root.0).unwrap();
            // Start with 50d raw retention so `names_in` caches `expired`, then
            // tighten retention to 30d (as `reload` does) and run `db.retention`.
            db.tiers.raw.retention = 50 * 86400;
            let before = db.names_in(&reg, expired, expired + 3600);
            assert_eq!(before, ["old.disk"]);
            db.tiers.raw.retention = 30 * 86400;
            db.retention(now);
            // Re-widen retention so `names_in` inspects `raw` again and proves
            // the deleted chunk was pruned from both `tier_chunks` and `name_catalog`.
            db.tiers.raw.retention = 50 * 86400;
            let after = db.names_in(&reg, expired, expired + 3600);
            assert!(after.is_empty(), "expired chunk pruned from names_in after retention");
            let live = db.names_in(&reg, recent - 2 * 3600, recent);
            assert_eq!(live, ["cpu"]);
            let _ = &mut reg;
        }
    }
}
