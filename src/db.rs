//! Live time-series database: the open raw chunk in memory, an append-only WAL
//! for crash safety, hourly sealing into chunk files, rollups and retention.
use crate::codec::{self, MISSING, Put, Reader, Scratch};
use crate::series::Registry;
use crate::store::{self, HOUR, Hour, OwnedSeries, QueryResult, RawSeries, Tiers};
use crate::{elog, sys};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

pub const NONE32: i32 = i32::MIN;
/// Crash-recovery marker listing UTC day starts whose sealed hours have not yet
/// been flushed to their weekly `15m/<week>.vch` chunk.
const PENDING_15M_FILE: &str = "15m.pending";
/// Prefix of in-flight background seal WAL files (`wal.sealing.<id>`).
const SEALING_WAL_PREFIX: &str = "wal.sealing.";

fn clamp32(v: i64) -> i64 {
    v.clamp(i32::MIN as i64 + 1, i32::MAX as i64)
}

/// One series of an open hour moved out of `Db::cols` with zero copy.
struct OpenSeries {
    name: String,
    scale: u32,
    vals: Box<[i32]>,
}

/// Immutable snapshot of a finished open hour shared between the main thread
/// (for lock-free live queries while sealing) and the background seal worker.
struct OpenHour {
    start: i64,
    interval: u32,
    series: Vec<OpenSeries>,
}

impl OpenHour {
    fn to_hour(&self) -> Hour {
        let series = self
            .series
            .iter()
            .map(|s| {
                let vals = s.vals.iter().map(|&x| if x == NONE32 { MISSING } else { x as i64 }).collect();
                OwnedSeries { name: s.name.clone(), scale: s.scale, vals }
            })
            .collect();
        Hour { start: self.start, interval: self.interval, series }
    }

    fn add_to_result(&self, res: &mut QueryResult) {
        let end = res.end();
        if self.start >= end || self.start.saturating_add(HOUR as i64) <= res.start {
            return;
        }
        if res.series.len() > 8 && self.series.len() > 8 {
            let mut by_name: std::collections::HashMap<&str, usize, sys::FastBuildHasher> =
                std::collections::HashMap::with_capacity_and_hasher(self.series.len(), sys::FastBuildHasher::default());
            for (i, s) in self.series.iter().enumerate() {
                by_name.entry(s.name.as_str()).or_insert(i);
            }
            for si in 0..res.series.len() {
                let Some(&idx) = by_name.get(res.series[si].name.as_str()) else { continue };
                let s = &self.series[idx];
                res.add_raw_slots(si, self.start, self.interval, s.vals.iter().map(|&v| v as i64), s.scale);
            }
            return;
        }
        for si in 0..res.series.len() {
            let Some(s) = self.series.iter().find(|s| s.name == res.series[si].name) else { continue };
            res.add_raw_slots(si, self.start, self.interval, s.vals.iter().map(|&v| v as i64), s.scale);
        }
    }
}

/// An hour currently being sealed on the background FIFO worker thread.
struct SealingHour {
    id: u64,
    hour: Arc<OpenHour>,
    /// `wal.sealing.<id>` kept on disk until the raw chunk is durable.
    wal: Option<PathBuf>,
}

struct RetentionCfg {
    tiers: Tiers,
    time_retention: Option<[i64; 3]>,
    budgets: crate::budget::Budgets,
    clock_doubted: bool,
    quiet: bool,
    extra_hours: Vec<i64>,
    now: i64,
}

struct RetentionOut {
    kept_from: i64,
    clock_doubted: bool,
    trimmed: crate::budget::Trimmed,
    removed: usize,
}

enum M15Update {
    None,
    Deferred { day: i64, hour: Arc<store::Hour15m> },
    Flushed { days: Vec<i64>, kept: Option<(i64, Arc<store::Hour15m>)> },
}

enum SealInput {
    Open(Arc<OpenHour>),
    Decoded(Hour),
}

impl SealInput {
    fn start(&self) -> i64 {
        match self {
            SealInput::Open(h) => h.start,
            SealInput::Decoded(h) => h.start,
        }
    }

    fn into_hour(self) -> Hour {
        match self {
            SealInput::Open(h) => h.to_hour(),
            SealInput::Decoded(h) => h,
        }
    }
}

struct SealJob {
    id: u64,
    input: SealInput,
    wal: Option<PathBuf>,
    next_open_start: Option<i64>,
    flush_15m_now: bool,
    ret: RetentionCfg,
    #[cfg(test)]
    faults: Vec<&'static str>,
}

struct SealDone {
    id: u64,
    result: io::Result<()>,
    m15_update: M15Update,
    changed_paths: Vec<PathBuf>,
    retention: RetentionOut,
}

struct Flush15mDone {
    result: io::Result<()>,
    flushed_days: Vec<i64>,
    changed_paths: Vec<PathBuf>,
}

enum SealCmd {
    Seal(Box<SealJob>),
    Flush15m { tiers: Tiers, reply: mpsc::Sender<Flush15mDone> },
    Shutdown { reply: mpsc::Sender<SealCore> },
}

struct SealWorker {
    tx: mpsc::Sender<SealCmd>,
    rx: mpsc::Receiver<SealDone>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(test)]
type SealHook = Arc<dyn Fn(&str, i64) + Send + Sync>;

/// Authoritative sealing state: owned directly by `Db` in synchronous mode, or
/// moved into the single persistent FIFO background seal worker thread when
/// `async_seal` is enabled.
struct SealCore {
    root: PathBuf,
    scratch: Scratch,
    pending_15m: BTreeMap<i64, Vec<Arc<store::Hour15m>>>,
    on_disk_dirty_15m: BTreeSet<i64>,
    #[cfg(test)]
    hook: Option<SealHook>,
}

fn upsert_day_hour(map: &mut BTreeMap<i64, Vec<Arc<store::Hour15m>>>, day: i64, hour: Arc<store::Hour15m>) {
    let hs = map.entry(day).or_default();
    if let Some(existing) = hs.iter_mut().find(|h| h.start == hour.start) {
        *existing = hour;
    } else {
        hs.push(hour);
    }
}

fn read_pending_15m_file(root: &Path) -> BTreeSet<i64> {
    let Ok(data) = sys::read_file(root.join(PENDING_15M_FILE), 1 << 20) else {
        return BTreeSet::new();
    };
    String::from_utf8_lossy(&data).lines().filter_map(|l| l.trim().parse::<i64>().ok()).filter(|&d| sys::sane_time(d)).collect()
}

fn write_pending_15m_file(root: &Path, days: &BTreeSet<i64>) -> io::Result<()> {
    let path = root.join(PENDING_15M_FILE);
    if days.is_empty() {
        match std::fs::remove_file(&path) {
            Ok(()) => {
                sys::fsync_dir(root);
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    } else {
        use std::fmt::Write as _;
        let mut s = String::with_capacity(days.len() * 12);
        for &d in days {
            let _ = writeln!(s, "{d}");
        }
        sys::write_atomic(root, PENDING_15M_FILE, s.as_bytes())
    }
}

fn run_retention(root: &Path, cfg: &RetentionCfg) -> RetentionOut {
    let mut removed = 0;
    let mut hours = store::list_chunks(&root.join("raw"));
    hours.extend(&cfg.extra_hours);
    hours.sort_unstable();
    hours.dedup();
    let trusted = store::trusted_now(&hours, cfg.now);
    if trusted != cfg.now && !cfg.clock_doubted {
        elog!("nothing was stored for {} days before now: keeping old data until a day of samples is stored", (cfg.now - trusted) / 86400);
    }
    let clock_doubted = trusted != cfg.now;
    let mut kept_from = trusted;
    for (i, mut t) in cfg.tiers.all().into_iter().enumerate() {
        if let Some(r) = cfg.time_retention {
            t.retention = r[i];
        }
        kept_from = kept_from.min(trusted.saturating_sub(t.retention));
        removed += store::apply_retention(root, &t, trusted);
    }
    let trimmed = crate::budget::enforce(root, &cfg.tiers, &cfg.budgets, cfg.now);
    if trimmed.count() > 0 && !cfg.quiet {
        elog!("storage budget: {}", trimmed.describe());
    }
    RetentionOut { kept_from, clock_doubted, trimmed, removed }
}

impl SealCore {
    fn new(root: PathBuf) -> Self {
        SealCore {
            root,
            scratch: Scratch::new(),
            pending_15m: BTreeMap::new(),
            on_disk_dirty_15m: BTreeSet::new(),
            #[cfg(test)]
            hook: None,
        }
    }

    fn seal_one(&mut self, job: SealJob) -> SealDone {
        let start = job.input.start();
        let tiers = job.ret.tiers;
        let day = tiers.m1.chunk_start(start);
        let day_end = day.saturating_add(tiers.m1.chunk_secs as i64);
        let mut changed_paths =
            vec![self.root.join("raw").join(store::chunk_name(start)), store::tier_dir(&self.root, tiers.m1.name).join(store::chunk_name(day))];

        #[cfg(test)]
        let check_fault = |step: &str| -> io::Result<()> {
            if job.faults.contains(&step) {
                return Err(io::Error::new(io::ErrorKind::StorageFull, format!("injected failure at {step}")));
            }
            Ok(())
        };
        #[cfg(not(test))]
        let check_fault = |_step: &str| -> io::Result<()> { Ok(()) };

        #[cfg(test)]
        if let Some(h) = &self.hook {
            h("before_write", start);
        }

        let mut hour = job.input.into_hour();

        let mut m15_update = M15Update::None;
        let write_res = (|| -> io::Result<()> {
            let raw_dir = self.root.join("raw");
            match store::read_chunk(&raw_dir, start) {
                Ok(old) => match Hour::decode(&old, start) {
                    Ok(old) => hour.merge(old),
                    Err(_) => store::preserve_corrupt(&raw_dir, start),
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            check_fault("rollup")?;
            let raws: Vec<RawSeries> = hour.series.iter().map(|s| RawSeries { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
            store::rollup_into(&mut self.scratch, &self.root, &tiers.m1, start, hour.interval, &raws)?;

            let hour_15m = Arc::new(store::Hour15m::from_hour(&hour, &tiers.m15));
            let flush_this_day =
                job.flush_15m_now || start.saturating_add(HOUR as i64) >= day_end || job.next_open_start.is_some_and(|next| tiers.m1.chunk_start(next) != day);
            let other_days: Vec<i64> = self.pending_15m.keys().copied().filter(|&d| d != day).collect();

            let mut weeks_to_flush: BTreeMap<i64, Vec<Arc<store::Hour15m>>> = BTreeMap::new();
            let mut flushed_days = Vec::new();
            for &d in &other_days {
                if let Some(hs) = self.pending_15m.get(&d) {
                    let w = tiers.m15.chunk_start(d);
                    weeks_to_flush.entry(w).or_default().extend(hs.iter().cloned());
                    flushed_days.push(d);
                }
            }
            if flush_this_day {
                let w = tiers.m15.chunk_start(day);
                let entry = weeks_to_flush.entry(w).or_default();
                if let Some(hs) = self.pending_15m.get(&day) {
                    for h in hs {
                        if h.start != start {
                            entry.push(Arc::clone(h));
                        }
                    }
                }
                if !hour_15m.is_empty() {
                    entry.push(Arc::clone(&hour_15m));
                }
                flushed_days.push(day);
            }

            for (week, hs) in &weeks_to_flush {
                if !hs.is_empty() {
                    changed_paths.push(store::tier_dir(&self.root, tiers.m15.name).join(store::chunk_name(*week)));
                    store::flush_15m_hours(&mut self.scratch, &self.root, &tiers.m15, *week, hs)?;
                }
            }

            // Record `day` in `<root>/15m.pending` once per day before writing
            // `raw/<start>.vch` so a crash before midnight/shutdown recovers
            // the deferred 15m buckets from raw/1m.
            if !flush_this_day && !hour_15m.is_empty() && !self.on_disk_dirty_15m.contains(&day) {
                let mut next_dirty = self.on_disk_dirty_15m.clone();
                next_dirty.insert(day);
                write_pending_15m_file(&self.root, &next_dirty)?;
                self.on_disk_dirty_15m = next_dirty;
            }

            let data = hour.encode(&mut self.scratch)?;
            check_fault("raw")?;
            sys::write_atomic(&raw_dir, &store::chunk_name(start), &data)?;

            if let Some(wal) = &job.wal {
                let _ = std::fs::remove_file(wal);
            }
            for &d in &flushed_days {
                self.pending_15m.remove(&d);
                self.on_disk_dirty_15m.remove(&d);
            }
            if !flushed_days.is_empty() {
                let _ = write_pending_15m_file(&self.root, &self.on_disk_dirty_15m);
            }
            if !flush_this_day && !hour_15m.is_empty() {
                upsert_day_hour(&mut self.pending_15m, day, Arc::clone(&hour_15m));
                m15_update = if flushed_days.is_empty() {
                    M15Update::Deferred { day, hour: hour_15m }
                } else {
                    M15Update::Flushed { days: flushed_days, kept: Some((day, hour_15m)) }
                };
            } else if !flushed_days.is_empty() {
                m15_update = M15Update::Flushed { days: flushed_days, kept: None };
            }
            Ok(())
        })();

        let retention = run_retention(&self.root, &job.ret);

        #[cfg(test)]
        if let Some(h) = &self.hook {
            h("after_write", start);
        }

        SealDone { id: job.id, result: write_res, m15_update, changed_paths, retention }
    }

    fn flush_all_15m(&mut self, tiers: Tiers) -> Flush15mDone {
        if self.pending_15m.is_empty() && self.on_disk_dirty_15m.is_empty() {
            return Flush15mDone { result: Ok(()), flushed_days: Vec::new(), changed_paths: Vec::new() };
        }
        let mut weeks: BTreeMap<i64, Vec<Arc<store::Hour15m>>> = BTreeMap::new();
        let days: Vec<i64> = self.pending_15m.keys().copied().collect();
        for &d in &days {
            if let Some(hs) = self.pending_15m.get(&d) {
                let w = tiers.m15.chunk_start(d);
                weeks.entry(w).or_default().extend(hs.iter().cloned());
            }
        }
        let mut changed_paths = Vec::new();
        for (week, hs) in &weeks {
            if hs.is_empty() {
                continue;
            }
            changed_paths.push(store::tier_dir(&self.root, tiers.m15.name).join(store::chunk_name(*week)));
            if let Err(e) = store::flush_15m_hours(&mut self.scratch, &self.root, &tiers.m15, *week, hs) {
                return Flush15mDone { result: Err(e), flushed_days: Vec::new(), changed_paths };
            }
        }
        for &d in &days {
            self.pending_15m.remove(&d);
            self.on_disk_dirty_15m.remove(&d);
        }
        let _ = write_pending_15m_file(&self.root, &self.on_disk_dirty_15m);
        Flush15mDone { result: Ok(()), flushed_days: days, changed_paths }
    }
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
    /// Run hourly seals on a background FIFO worker thread instead of blocking
    /// the caller (enabled by the live daemon).
    async_seal: bool,
    /// Next id for `wal.sealing.<id>` and `SealingHour::id`.
    next_sealing: u64,
    /// Hours currently sealing on the background worker (FIFO, oldest first),
    /// readable lock-free from RAM while disk I/O runs off-thread.
    sealing: VecDeque<SealingHour>,
    /// Main-thread view of deferred 15m buckets (shared `Arc<Hour15m>` with
    /// `SealCore`), keyed by UTC day start (`m1.chunk_start`).
    view_15m: BTreeMap<i64, Vec<Arc<store::Hour15m>>>,
    /// Authoritative sealing core when no background worker has been spawned.
    seal_core: Option<SealCore>,
    /// Persistent FIFO background seal worker thread (spawned lazily on the
    /// first async seal).
    worker: Option<SealWorker>,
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

impl Drop for Db {
    fn drop(&mut self) {
        // Always join the background seal worker so no thread outlives `Db`
        // (without calling `sync` or `flush_15m`, so dropping without `close`
        // still faithfully models an ungraceful stop in crash tests).
        self.stop_worker();
    }
}

impl Db {
    pub fn new(root: &Path, tiers: Tiers) -> io::Result<Db> {
        sys::mkdirp(root)?;
        sys::mkdirp(root.join("raw"))?;
        Ok(Db::detached(root, tiers))
    }

    /// Enable non-blocking background hourly sealing on a dedicated FIFO
    /// worker thread (used by the live daemon so seals never freeze clients).
    pub fn enable_async_seal(&mut self) {
        self.async_seal = true;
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
            async_seal: false,
            next_sealing: 0,
            sealing: VecDeque::new(),
            view_15m: BTreeMap::new(),
            seal_core: Some(SealCore::new(root.to_path_buf())),
            worker: None,
            #[cfg(test)]
            faults: Vec::new(),
        }
    }

    /// The open hour that `root/wal` holds and the series it defines, read
    /// only; None without a WAL, or when its hour is already sealed.
    pub fn read_wal(root: &Path, tiers: Tiers) -> Option<(Db, Registry)> {
        let data = sys::read_file(root.join("wal"), 1 << 30).ok()?;
        let mut db = Db::detached(root, tiers);
        let mut reg = Registry::new();
        if !db.replay(&mut reg, &data).ok || root.join("raw").join(store::chunk_name(db.open_start)).exists() {
            return None;
        }
        Some((db, reg))
    }

    /// Add this Db's open-hour slots into `res` if the open hour overlaps `res`.
    pub fn add_open_to_result(&self, reg: &Registry, res: &mut QueryResult) {
        let end = res.end();
        if self.open_start >= end || self.open_start.saturating_add(self.tiers.raw.chunk_secs as i64) <= res.start {
            return;
        }
        for si in 0..res.series.len() {
            let Some(id) = reg.find(&res.series[si].name) else { continue };
            let Some(Some(c)) = self.cols.get(id as usize) else { continue };
            res.add_raw_slots(si, self.open_start, self.interval, c.iter().map(|&v| v as i64), reg.get(id).scale);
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
        let has_samples = self.wal_defined > 0;
        let r = self.fault("wal_start").and_then(|()| {
            if self.wal_on_disk || has_samples {
                // Replacing an existing WAL (startup recovery, ST-7) or
                // persisting samples already collected in memory (ST-4): write
                // atomically so the old WAL stays until the new one is durable.
                sys::write_atomic(&self.root, "wal", &self.wal_buf)?;
                sys::private(OpenOptions::new().append(true)).open(self.wal_path())
            } else {
                // Fresh empty hour after the previous hour's WAL was sealed or
                // moved to `wal.sealing.<id>`: only the 21-byte header, no
                // samples yet. Create directly without blocking the event loop
                // on two synchronous fsync()s; samples sync on the regular WAL
                // sync cadence.
                let mut f = sys::private(OpenOptions::new().write(true).create(true).truncate(true)).open(self.wal_path())?;
                f.write_all(&self.wal_buf)?;
                drop(f);
                sys::private(OpenOptions::new().append(true)).open(self.wal_path())
            }
        });
        match r {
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
        // If the clock stepped back into an hour currently sealing in the
        // background, let that seal finish first so the later re-seal merges
        // cleanly and cannot race with it.
        if self.sealing.iter().any(|s| s.hour.start == self.open_start) {
            self.wait_seals();
        }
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
    /// already (merged into it). Hours whose seal had failed (`wal.<n>`) or
    /// was in flight at a crash (`wal.sealing.<id>`) are queued first, and any
    /// deferred 15m rollups recorded in `15m.pending` are rebuilt.
    pub fn recover(&mut self, reg: &mut Registry, now: i64) -> io::Result<()> {
        self.recovered = true;
        self.load_pending();
        let data = match sys::read_file(self.wal_path(), 1 << 30) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.recover_pending_15m();
                self.open_hour(reg, now);
                return Ok(());
            }
            // not taken for an empty one: kept as `wal.<n>`, which the next
            // start reads
            Err(e) => {
                let kept = self.set_wal_aside().map_err(|_| io::Error::new(e.kind(), format!("{}: {e}", self.wal_path().display())))?;
                elog!("{}: {e}; kept as {}", self.wal_path().display(), kept.display());
                self.recover_pending_15m();
                self.open_hour(reg, now);
                return Ok(());
            }
        };
        let res = self.replay(reg, &data);
        if !res.ok {
            if !data.is_empty() {
                let bad = self.root.join("wal.bad");
                let moved = std::fs::rename(self.wal_path(), &bad).is_ok();
                elog!("the WAL does not read{}", if moved { format!("; moved to {}", bad.display()) } else { String::new() });
            }
            self.recover_pending_15m();
            self.open_hour(reg, now);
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
            // Startup recovery seals synchronously so retention and startup
            // queries see the recovered chunk immediately. If `15m.pending`
            // does not already exist (clean restart), flush 15m directly from
            // memory instead of creating `15m.pending` only to rebuild it below.
            let flush_now = stored || !self.root.join(PENDING_15M_FILE).exists();
            self.seal_open_inner(reg, Some(self.tiers.raw.chunk_start(now)), flush_now, false)?;
            self.recover_pending_15m();
            self.open_hour(reg, now);
        } else {
            self.recover_pending_15m();
            // the recovered open chunk under current ids
            self.start_wal(reg);
        }
        if res.torn && !self.quiet {
            elog!("WAL: dropped torn tail after {} samples", res.samples);
        }
        Ok(())
    }

    /// Rebuild any deferred 15m days left behind by an unclean shutdown
    /// (`<root>/15m.pending`).
    fn recover_pending_15m(&mut self) {
        let days = read_pending_15m_file(&self.root);
        if days.is_empty() {
            return;
        }
        let mut remaining = BTreeSet::new();
        let mut changed = Vec::new();
        let mut scratch = Scratch::new();
        for day in days {
            match store::rebuild_15m_day(&mut scratch, &self.root, &self.tiers, day) {
                Ok(true) => {
                    let week = self.tiers.m15.chunk_start(day);
                    changed.push(store::tier_dir(&self.root, self.tiers.m15.name).join(store::chunk_name(week)));
                    self.view_15m.remove(&day);
                    if let Some(core) = self.seal_core.as_mut() {
                        core.pending_15m.remove(&day);
                    }
                }
                Ok(false) => {
                    self.view_15m.remove(&day);
                    if let Some(core) = self.seal_core.as_mut() {
                        core.pending_15m.remove(&day);
                    }
                }
                Err(e) => {
                    elog!("rebuilding deferred 15m rollup for day {day} failed: {e}; keeping {PENDING_15M_FILE}");
                    remaining.insert(day);
                }
            }
        }
        if let Err(e) = write_pending_15m_file(&self.root, &remaining) {
            elog!("updating {PENDING_15M_FILE}: {e}");
        }
        if let Some(core) = self.seal_core.as_mut() {
            core.on_disk_dirty_15m = remaining;
        }
        if !changed.is_empty() {
            changed.sort();
            changed.dedup();
            self.cache.changed(&self.root, &changed);
            self.oldest = None;
        }
    }

    fn replay(&mut self, reg: &mut Registry, data: &[u8]) -> Replay {
        let mut r = Reader::new(data);
        // wal id -> name, scale and registry id; a series joins the registry
        // with its first value, so that one no longer recorded drops out
        let mut map: Vec<(String, u32, Option<u32>)> = Vec::new();
        let mut prev: Vec<i64> = Vec::new();
        let mut have_header = false;
        let mut samples = 0;
        let torn = |ok: bool, samples: usize| Replay { ok, torn: true, samples };
        while r.rest() > 0 {
            if r.rest() < 8 {
                return torn(have_header, samples);
            }
            let (Ok(len), Ok(crc)) = (r.u32le(), r.u32le()) else {
                return torn(have_header, samples);
            };
            let len = len as usize;
            if len > r.rest() {
                return torn(have_header, samples);
            }
            let Ok(payload) = r.take(len) else {
                return torn(have_header, samples);
            };
            if payload.is_empty() || codec::crc32(payload) != crc {
                return torn(have_header, samples);
            }
            let mut pr = Reader::new(payload);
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
                        return Replay { ok: false, torn: false, samples: 0 };
                    }
                    // a CRC-valid header with an absurd start would overflow
                    // slot times (start + slot * interval) and the seal check
                    if !sys::sane_time(start) {
                        return Replay { ok: false, torn: false, samples: 0 };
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
        Replay { ok: have_header, torn: false, samples }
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
        self.poll_seals();
        crate::changes::note(&self.changes, t, t);
        if !self.pending.is_empty() && sys::mono_ns().saturating_sub(self.last_retry_ns) >= self.retry_every_ns {
            self.retry_pending();
        }
        // The hour is over, or the clock was set back before it: seal it and
        // open the hour of t. After a step back that hour may have a raw
        // chunk file already; sealing merges into it.
        if t >= self.open_start + self.tiers.raw.chunk_secs as i64 || t < self.open_start {
            let next_start = self.tiers.raw.chunk_start(t);
            self.seal_open_inner(reg, Some(next_start), false, self.async_seal)?;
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

    /// Extract and clear the open hour with zero column copy; None when it
    /// holds no value.
    fn take_open_raw(&mut self, reg: &Registry) -> Option<OpenHour> {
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

    /// Extract and clear the open hour decoded as `Hour`; None when empty.
    fn take_open(&mut self, reg: &Registry) -> Option<Hour> {
        self.take_open_raw(reg).map(|h| h.to_hour())
    }

    fn retention_cfg(&self, now: i64, extra: Option<i64>) -> RetentionCfg {
        let mut extra_hours: Vec<i64> = self.pending.iter().map(|p| p.start).chain(self.sealing.iter().map(|s| s.hour.start)).collect();
        if let Some(h) = extra {
            extra_hours.push(h);
        }
        RetentionCfg {
            tiers: self.tiers,
            time_retention: self.time_retention,
            budgets: self.budgets,
            clock_doubted: self.clock_doubted,
            quiet: self.quiet,
            extra_hours,
            now,
        }
    }

    fn ensure_worker(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let mut core = self.seal_core.take().expect("seal_core present when worker absent");
        let (cmd_tx, cmd_rx) = mpsc::channel::<SealCmd>();
        let (done_tx, done_rx) = mpsc::channel::<SealDone>();
        let handle = std::thread::Builder::new()
            .name("bedside-seal".to_string())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        SealCmd::Seal(job) => {
                            let done = core.seal_one(*job);
                            let ok = done.result.is_ok();
                            let _ = done_tx.send(done);
                            if ok {
                                sys::release_heap();
                            }
                        }
                        SealCmd::Flush15m { tiers, reply } => {
                            let done = core.flush_all_15m(tiers);
                            let _ = reply.send(done);
                        }
                        SealCmd::Shutdown { reply } => {
                            let _ = reply.send(core);
                            break;
                        }
                    }
                }
            })
            .expect("spawn seal worker");
        self.worker = Some(SealWorker { tx: cmd_tx, rx: done_rx, handle: Some(handle) });
    }

    fn stop_worker(&mut self) {
        let Some(mut worker) = self.worker.take() else { return };
        let (tx, rx) = mpsc::channel();
        if worker.tx.send(SealCmd::Shutdown { reply: tx }).is_ok()
            && let Ok(core) = rx.recv()
        {
            self.seal_core = Some(core);
        }
        drop(worker.tx);
        if let Some(h) = worker.handle.take() {
            let _ = h.join();
        }
    }

    /// Flush any buffered WAL bytes to the page cache (without fsyncing on the
    /// event loop), close the WAL handle, and rename `<root>/wal` to
    /// `<root>/wal.sealing.<id>` so a crash mid-seal recovers cleanly.
    fn move_wal_to_sealing(&mut self, id: u64) -> Option<PathBuf> {
        if !self.wal_buf.is_empty() && self.wal.is_some() {
            let ok = if self.wal_torn { self.truncate_wal().is_ok() } else { true };
            if ok {
                self.wal_torn = false;
                let f = self.wal.as_mut().expect("checked above");
                if f.write_all(&self.wal_buf).is_ok() {
                    self.wal_bytes += self.wal_buf.len() as u64;
                    self.clear_wal_buf();
                } else {
                    let _ = self.truncate_wal();
                }
            }
        }
        self.wal = None;
        self.clear_wal_buf();
        if !self.wal_on_disk {
            return None;
        }
        let dst = self.root.join(format!("{SEALING_WAL_PREFIX}{id}"));
        match std::fs::rename(self.wal_path(), &dst) {
            Ok(()) => {
                self.wal_on_disk = false;
                Some(dst)
            }
            Err(_) => None,
        }
    }

    /// Apply one completed seal from the background worker (or sync seal).
    fn apply_seal_done(&mut self, done: SealDone, sh: Option<SealingHour>) {
        self.kept_from = done.retention.kept_from;
        self.clock_doubted = done.retention.clock_doubted;
        self.oldest = None;
        match done.m15_update {
            M15Update::None => {}
            M15Update::Deferred { day, hour } => upsert_day_hour(&mut self.view_15m, day, hour),
            M15Update::Flushed { days, kept } => {
                for d in days {
                    self.view_15m.remove(&d);
                }
                if let Some((day, hour)) = kept {
                    upsert_day_hour(&mut self.view_15m, day, hour);
                }
            }
        }
        self.cache.changed(&self.root, &done.changed_paths);
        match done.result {
            Ok(()) => {
                self.sealed += 1;
            }
            Err(e) => {
                if let Some(sh) = sh {
                    let start = sh.hour.start;
                    let wal_kept = sh.wal.and_then(|src| {
                        let dst = self.root.join(format!("wal.{}", self.next_pending));
                        if std::fs::rename(&src, &dst).is_ok() {
                            sys::fsync_dir(&self.root);
                            self.next_pending += 1;
                            Some(dst)
                        } else if src.exists() {
                            Some(src)
                        } else {
                            None
                        }
                    });
                    let hour = sh.hour.to_hour();
                    if let Err(qe) = self.queue(hour, wal_kept) {
                        elog!("queuing failed seal of hour {start}: {qe}");
                    }
                    if self.pending.len() > MAX_PENDING {
                        let p = self.pending.pop_front().expect("not empty");
                        elog!("{MAX_PENDING} hours wait to be stored: dropping hour {} from memory", p.start);
                    }
                    elog!("storing hour {start} failed: {e}; {} hour(s) kept, retrying every minute", self.pending.len());
                    self.last_retry_ns = sys::mono_ns();
                }
            }
        }
    }

    /// Non-blocking drain of completed background seals.
    pub fn poll_seals(&mut self) {
        while !self.sealing.is_empty() {
            let done = match &self.worker {
                Some(w) => match w.rx.try_recv() {
                    Ok(d) => d,
                    Err(_) => break,
                },
                None => break,
            };
            let sh = self.sealing.pop_front();
            debug_assert_eq!(sh.as_ref().map(|s| s.id), Some(done.id));
            self.apply_seal_done(done, sh);
        }
    }

    /// Block until all in-flight background seals have completed and their
    /// state has been applied.
    pub fn wait_seals(&mut self) {
        while !self.sealing.is_empty() {
            let done = match &self.worker {
                Some(w) => match w.rx.recv() {
                    Ok(d) => d,
                    Err(_) => break,
                },
                None => break,
            };
            let sh = self.sealing.pop_front();
            debug_assert_eq!(sh.as_ref().map(|s| s.id), Some(done.id));
            self.apply_seal_done(done, sh);
        }
    }

    /// Flush all buffered deferred 15m rollups to `15m/<week>.vch` on disk.
    pub fn flush_15m(&mut self) -> io::Result<()> {
        self.wait_seals();
        let done = if let Some(worker) = &self.worker {
            let (tx, rx) = mpsc::channel();
            if worker.tx.send(SealCmd::Flush15m { tiers: self.tiers, reply: tx }).is_err() {
                return Ok(());
            }
            match rx.recv() {
                Ok(d) => d,
                Err(_) => return Ok(()),
            }
        } else if let Some(core) = self.seal_core.as_mut() {
            core.flush_all_15m(self.tiers)
        } else {
            return Ok(());
        };
        for d in done.flushed_days {
            self.view_15m.remove(&d);
        }
        if !done.changed_paths.is_empty() {
            self.cache.changed(&self.root, &done.changed_paths);
            self.oldest = None;
        }
        done.result
    }

    /// Execute one seal job synchronously (either directly on `seal_core` or
    /// through the worker if it is already running), applying its result.
    fn run_seal_sync(&mut self, job: SealJob) -> io::Result<()> {
        self.wait_seals();
        let done = if let Some(worker) = &self.worker {
            worker.tx.send(SealCmd::Seal(Box::new(job))).map_err(|_| io::Error::other("seal worker stopped"))?;
            worker.rx.recv().map_err(|_| io::Error::other("seal worker stopped"))?
        } else {
            self.seal_core.as_mut().expect("seal_core present").seal_one(job)
        };
        let res = match &done.result {
            Ok(()) => Ok(()),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        };
        self.apply_seal_done(done, None);
        res
    }

    /// Seal the open chunk: dispatch to the background FIFO worker when
    /// `allow_async` is enabled and nothing is queued in `pending`; otherwise
    /// store synchronously (or queue behind earlier unstored hours). One that
    /// cannot be stored (a full disk) stays queued and is retried from
    /// `append` about once a minute, while the next hour is collected as
    /// usual; its WAL is renamed `wal.<n>` so that a crash before then does
    /// not lose it. The caller starts a new WAL.
    fn seal_open_inner(&mut self, reg: &Registry, next_open_start: Option<i64>, flush_15m_now: bool, allow_async: bool) -> io::Result<()> {
        let Some(open_hour) = self.take_open_raw(reg) else { return Ok(()) };
        let start = open_hour.start;
        if allow_async && self.pending.is_empty() {
            let id = self.next_sealing;
            self.next_sealing += 1;
            let wal = self.move_wal_to_sealing(id);
            let hour = Arc::new(open_hour);
            let ret = self.retention_cfg(sys::now(), Some(start));
            self.sealing.push_back(SealingHour { id, hour: Arc::clone(&hour), wal: wal.clone() });
            let job = SealJob {
                id,
                input: SealInput::Open(hour),
                wal,
                next_open_start,
                flush_15m_now,
                ret,
                #[cfg(test)]
                faults: self.faults.clone(),
            };
            self.ensure_worker();
            let sent = self.worker.as_ref().expect("worker started").tx.send(SealCmd::Seal(Box::new(job)));
            if sent.is_ok() {
                return Ok(());
            }
            // Unreachable unless the worker panicked; reset worker and fall back synchronously.
            let sh = self.sealing.pop_back().expect("pushed above");
            self.worker = None;
            if self.seal_core.is_none() {
                self.seal_core = Some(SealCore::new(self.root.clone()));
            }
            let open_hour = Arc::try_unwrap(sh.hour).unwrap_or_else(|h| OpenHour {
                start: h.start,
                interval: h.interval,
                series: h.series.iter().map(|s| OpenSeries { name: s.name.clone(), scale: s.scale, vals: s.vals.clone() }).collect(),
            });
            let res = self.seal_open_sync(open_hour, next_open_start, flush_15m_now);
            if res.is_ok()
                && let Some(w) = sh.wal
            {
                let _ = std::fs::remove_file(w);
            }
            return res;
        }
        self.seal_open_sync(open_hour, next_open_start, flush_15m_now)
    }

    fn seal_open_sync(&mut self, open_hour: OpenHour, next_open_start: Option<i64>, flush_15m_now: bool) -> io::Result<()> {
        let start = open_hour.start;
        let r = if self.pending.is_empty() {
            let hour_arc = Arc::new(open_hour);
            let job = SealJob {
                id: 0,
                input: SealInput::Open(Arc::clone(&hour_arc)),
                wal: None,
                next_open_start,
                flush_15m_now,
                ret: self.retention_cfg(sys::now(), Some(start)),
                #[cfg(test)]
                faults: self.faults.clone(),
            };
            match self.run_seal_sync(job) {
                Ok(()) => Ok(()),
                Err(e) => self.queue(hour_arc.to_hour(), None).and(Err(e)),
            }
        } else {
            self.queue(open_hour.to_hour(), None)?;
            self.store_pending(Some(start), next_open_start, flush_15m_now)
        };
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
    fn store_pending(&mut self, fresh_start: Option<i64>, next_open_start: Option<i64>, flush_15m_now: bool) -> io::Result<()> {
        while let Some(p) = self.pending.pop_front() {
            match Hour::decode(&p.chunk, p.start) {
                Ok(h) => {
                    if Some(h.start) != fresh_start {
                        crate::changes::note(&self.changes, h.start, h.start + HOUR as i64 - 1);
                    }
                    let job = SealJob {
                        id: 0,
                        input: SealInput::Decoded(h),
                        wal: None,
                        next_open_start,
                        flush_15m_now,
                        ret: self.retention_cfg(sys::now(), Some(p.start)),
                        #[cfg(test)]
                        faults: self.faults.clone(),
                    };
                    if let Err(e) = self.run_seal_sync(job) {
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
        if self.store_pending(None, Some(self.open_start), false).is_ok() && !self.quiet {
            elog!("stored {n} hour(s) that had failed to store");
        }
    }

    fn load_wal_file(&mut self, path: &Path) {
        if self.pending.iter().any(|p| p.wals.iter().any(|w| w == path)) {
            return;
        }
        let data = match sys::read_file(path, 1 << 30) {
            Ok(d) => d,
            // not "empty": it is tried again at the next start
            Err(e) => {
                elog!("{}: {e}; leaving it for the next start", path.display());
                return;
            }
        };
        let mut db = Db::detached(&self.root, self.tiers);
        let mut reg = Registry::new();
        let hour = if db.replay(&mut reg, &data).ok { db.take_open(&reg) } else { None };
        match hour {
            Some(h) => {
                if let Err(e) = self.queue(h, Some(path.to_path_buf())) {
                    elog!("{}: {e}", path.display());
                }
            }
            None => {
                elog!("{}: no samples to recover, removing it", path.display());
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Queue the hours left in `wal.<n>` (seals that failed before a restart)
    /// and `wal.sealing.<id>` (async seals interrupted by a crash), in order,
    /// and try to store them.
    fn load_pending(&mut self) {
        let entries = sys::list_dir(&self.root);
        let mut ns: Vec<u64> = entries.iter().filter_map(|n| n.strip_prefix("wal.")?.parse().ok()).collect();
        ns.sort_unstable();
        for n in ns {
            self.next_pending = self.next_pending.max(n + 1);
            let path = self.root.join(format!("wal.{n}"));
            self.load_wal_file(&path);
        }
        let mut sealing_ids: Vec<u64> = entries.iter().filter_map(|n| n.strip_prefix(SEALING_WAL_PREFIX)?.parse().ok()).collect();
        sealing_ids.sort_unstable();
        for id in sealing_ids {
            self.next_sealing = self.next_sealing.max(id + 1);
            let path = self.root.join(format!("{SEALING_WAL_PREFIX}{id}"));
            self.load_wal_file(&path);
        }
        if !self.pending.is_empty() {
            self.retry_pending();
        }
    }

    /// Time retention per tier, then the size budgets. Returns what the
    /// budgets deleted. After a jump of the clock by a week or more the time
    /// pass goes by the time before it, until a day of samples is stored at
    /// the new time.
    pub fn retention(&mut self, now: i64) -> crate::budget::Trimmed {
        let cfg = self.retention_cfg(now, None);
        let out = run_retention(&self.root, &cfg);
        self.clock_doubted = out.clock_doubted;
        self.kept_from = out.kept_from;
        self.oldest = None;
        if out.removed + out.trimmed.count() > 0 {
            self.cache.changed(&self.root, &[]);
        }
        out.trimmed
    }

    /// What is older than this has passed every retention (as of the last
    /// retention pass).
    pub fn kept_from(&self) -> i64 {
        self.kept_from
    }

    /// Clean shutdown: sync the WAL, drain any in-flight background seals,
    /// flush deferred 15m rollups to disk, and join the seal worker thread
    /// (the open chunk stays in the WAL for the next start).
    pub fn close(&mut self) {
        self.sync();
        self.wait_seals();
        if let Err(e) = self.flush_15m() {
            elog!("flushing deferred 15m rollups on close failed: {e}");
        }
        self.stop_worker();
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
    /// included ([`store::names_in`]).
    pub fn names_in(&mut self, reg: &Registry, start: i64, end: i64) -> Vec<String> {
        self.poll_seals();
        let now = sys::now();
        let tiers = self.query_tiers(now);
        let overlaps = |h: i64| h < end && h.saturating_add(HOUR as i64) > start;
        let waiting = self.pending.iter().filter(|p| overlaps(p.start)).map(|p| p.chunk.as_slice());
        let mut names = store::names_in(&self.root, &tiers, start, end, now, waiting);
        let mut have: std::collections::HashSet<String, sys::FastBuildHasher> = names.iter().cloned().collect();
        for hs in self.view_15m.values() {
            for h in hs {
                if overlaps(h.start) {
                    for s in &h.series {
                        if !crate::series::removed(&s.name) && have.insert(s.name.to_string()) {
                            names.push(s.name.to_string());
                        }
                    }
                }
            }
        }
        for sh in &self.sealing {
            if overlaps(sh.hour.start) {
                for s in &sh.hour.series {
                    if !crate::series::removed(&s.name) && have.insert(s.name.clone()) {
                        names.push(s.name.clone());
                    }
                }
            }
        }
        if overlaps(self.open_start) {
            for (s, c) in reg.list.iter().zip(&self.cols) {
                if c.is_some() && !crate::series::removed(&s.name) && have.insert(s.name.clone()) {
                    names.push(s.name.clone());
                }
            }
        }
        names
    }

    /// The first time each tier (raw, 1m, 15m) holds: its oldest chunk,
    /// or the open/sealing/pending/buffered hours when earlier or when the
    /// tier has no file yet.
    pub fn oldest_held(&mut self) -> [Option<i64>; 3] {
        self.poll_seals();
        let mut oldest = self.oldest_files();
        let open = self.cols.iter().any(|c| c.is_some()).then_some(self.open_start);
        let in_mem = open.into_iter().chain(self.sealing.iter().map(|s| s.hour.start)).chain(self.pending.iter().map(|p| p.start)).min();
        if let Some(m15_first) = self.view_15m.values().flatten().map(|h| h.start).min() {
            oldest[2] = Some(oldest[2].map_or(m15_first, |o| o.min(m15_first)));
        }
        oldest.map(|o| match (o, in_mem) {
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
        self.poll_seals();
        let now = sys::now();
        let tier = store::pick_tier(&self.query_tiers(now), start, step, now);
        res.reuse(names, start, end, step, tier.name);
        if res.nb > 0 && !res.series.is_empty() {
            // Hours held whole in memory (a reopened open hour, in-flight
            // background seals, or failed seals waiting to retry): excluded
            // from files and buffered 15m so each hour is counted once.
            let reopened = self.reopened.then_some(self.open_start);
            let mut held: Vec<i64> = Vec::with_capacity(self.sealing.len() + self.pending.len() + usize::from(reopened.is_some()));
            if let Some(h) = reopened {
                held.push(h);
            }
            for s in &self.sealing {
                if Some(s.hour.start) != reopened {
                    held.push(s.hour.start);
                }
            }
            for p in &self.pending {
                if Some(p.start) != reopened && !self.sealing.iter().any(|s| s.hour.start == p.start) {
                    held.push(p.start);
                }
            }
            held.sort_unstable();
            held.dedup();

            // When reading the 15m tier, also exclude hours buffered in
            // `view_15m` from on-disk 15m files so buffered exact buckets
            // replace any stale or absent slots without double-counting.
            let use_view_15m = tier.name == self.tiers.m15.name && !self.view_15m.is_empty();
            let mut file_without = held.clone();
            if use_view_15m {
                for hs in self.view_15m.values() {
                    for h in hs {
                        file_without.push(h.start);
                    }
                }
            }

            self.cache.begin(&self.root);
            let scratch = std::mem::take(&mut self.query_scratch);
            let mut sess = store::FileQuerySession::with_scratch(&self.root, tier, names, scratch).without_hours(file_without);
            sess.fill_cached(res, &mut self.cache);
            let mut scratch = sess.into_scratch();

            if use_view_15m {
                for hs in self.view_15m.values() {
                    for h in hs {
                        h.fold_into(res, &held);
                    }
                }
            }

            if !self.pending.is_empty() {
                let mut raw = store::FileQuerySession::with_scratch(&self.root, self.tiers.raw, names, scratch);
                for p in self.pending.iter().filter(|p| Some(p.start) != reopened && !self.sealing.iter().any(|s| s.hour.start == p.start)) {
                    raw.fold_chunk(&p.chunk, res);
                }
                scratch = raw.into_scratch();
            }
            self.query_scratch = scratch;

            for s in &self.sealing {
                if Some(s.hour.start) != reopened {
                    s.hour.add_to_result(res);
                }
            }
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
            for step in [1, 60] {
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
            // Mid-day 15m query (served from buffered view_15m before flush)
            // must match the flushed on-disk 15m file bit-for-bit.
            let mid_15m = db.query(&reg, &["cpu", "x"], hour, hour + 4 * 3600, 900);
            if h > 0 {
                // the raw hours sealed before stay cached
                assert!(held > 0 && db.cache.hits >= hits + h as u64, "hits {} -> {}", hits, db.cache.hits);
                assert!(db.cache.misses > misses, "the rewritten rollups are read again");
            }
            db.flush_15m().unwrap();
            let want_15m = uncached(&db, &reg, 900);
            let after_15m = db.query(&reg, &["cpu", "x"], hour, hour + 4 * 3600, 900);
            for got in [&mid_15m, &after_15m] {
                for (a, b) in got.series.iter().zip(&want_15m.series) {
                    for (x, y) in a.aggs.iter().zip(&b.aggs) {
                        assert_eq!((x.n, x.min, x.max, x.sum.to_bits()), (y.n, y.min, y.max, y.sum.to_bits()));
                    }
                }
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
            db.close();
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
        assert!(!store::list_chunks(&root.join("15m")).is_empty(), "15m rollup rebuilt too");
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
        db.flush_15m().unwrap();
        assert_rollups_match(&[hour], &ref_root.0);

        // Second seal of `hour` after clock set back (exercises the merge too).
        for t in hour + 180..hour + 300 {
            db.append(&mut reg, t, &[(t % 11) * 10, 2000 + t % 5]).unwrap();
        }
        db.append(&mut reg, hour + 3600 + 1, &[3, 4]).unwrap();
        db.flush_15m().unwrap();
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

    /// Background async seal: live queries see exact data with zero gap while
    /// the seal has not hit disk yet AND zero double-counting after raw/1m
    /// have been written to disk before `poll_seals()` runs.
    #[test]
    fn async_seal_live_queries_have_no_gap_and_no_double_count() {
        use std::sync::{Condvar, Mutex};

        let root = TmpDir::new("async-live");
        let root = &root.0;
        // Pick an hour early in a recent UTC day so 15m is deferred too.
        let day = (recent_hour() / 86400 - 1) * 86400;
        let hour = day + 3600;
        let (mut db, mut reg) = fresh_db(root);
        db.enable_async_seal();

        // Two-stage deterministic gate: pause worker at before_write and after_write.
        let gate = Arc::new((Mutex::new((String::new(), 0u32)), Condvar::new()));
        let g = Arc::clone(&gate);
        db.seal_core.as_mut().unwrap().hook = Some(Arc::new(move |stage: &str, _start: i64| {
            let (lock, cv) = &*g;
            let mut st = lock.lock().unwrap();
            st.0 = stage.to_string();
            cv.notify_all();
            let target = if stage == "before_write" { 1 } else { 2 };
            while st.1 < target {
                st = cv.wait(st).unwrap();
            }
        }));

        db.recover(&mut reg, hour).unwrap();
        reg.add("cpu", 10);
        for t in hour..hour + 120 {
            db.append(&mut reg, t, &[((t - hour) % 10 + 1) * 10]).unwrap();
        }
        // Trigger background seal of `hour` and open `hour + 3600`.
        db.append(&mut reg, hour + 3600, &[50]).unwrap();

        // Wait until worker reaches `before_write` (no chunk file on disk yet).
        {
            let (lock, cv) = &*gate;
            let mut st = lock.lock().unwrap();
            while st.0 != "before_write" {
                st = cv.wait(st).unwrap();
            }
        }
        assert!(store::list_chunks(&root.join("raw")).is_empty(), "worker paused before disk write");
        assert!(root.join("wal.sealing.0").exists(), "sealing WAL kept on disk during seal");
        assert_eq!(db.sealing.len(), 1);

        let expected_sum: f64 = (0..120).map(|i| ((i % 10 + 1) * 10) as f64).sum::<f64>() + 50.0;
        let check_all_tiers = |db: &mut Db, reg: &Registry, label: &str| {
            for step in [1, 60, 900] {
                let q = db.query(reg, &["cpu"], hour, hour + 7200, step);
                let (n, sum) = q.series[0].aggs.iter().fold((0i64, 0.0f64), |(n, s), a| (n + a.n, s + a.sum));
                assert_eq!(n, 121, "{label} step={step}");
                assert!((sum - expected_sum).abs() < 1e-6, "{label} step={step}: {sum} vs {expected_sum}");
            }
            assert!(db.names_in(reg, hour, hour + 3600).contains(&"cpu".to_string()), "{label} names_in");
            assert_eq!(db.oldest_held()[0], Some(hour), "{label} oldest_held");
        };
        check_all_tiers(&mut db, &reg, "in-flight before_write");

        // Release `before_write`; wait until worker reaches `after_write`
        // (raw + 1m ARE on disk, SealDone has NOT been sent yet!).
        {
            let (lock, cv) = &*gate;
            let mut st = lock.lock().unwrap();
            st.1 = 1;
            cv.notify_all();
            while st.0 != "after_write" {
                st = cv.wait(st).unwrap();
            }
        }
        assert!(root.join("raw").join(store::chunk_name(hour)).exists(), "raw chunk is on disk");
        assert!(!root.join("wal.sealing.0").exists(), "sealing WAL unlinked after raw write");
        assert_eq!(db.sealing.len(), 1, "still tracked in sealing before SealDone");
        check_all_tiers(&mut db, &reg, "in-flight after_write (disk already updated)");

        // Release `after_write` and drain cleanly.
        {
            let (lock, cv) = &*gate;
            let mut st = lock.lock().unwrap();
            st.1 = 2;
            cv.notify_all();
        }
        db.wait_seals();
        assert!(db.sealing.is_empty());
        assert_eq!(db.sealed, 1);
        check_all_tiers(&mut db, &reg, "after wait_seals");
        db.close();
    }

    /// Consecutive multi-hour background seals finish in FIFO order and
    /// `Db::close()` drains all in-flight seals + deferred 15m rollups cleanly.
    #[test]
    fn async_seal_consecutive_hours_finish_fifo_and_close_drains_cleanly() {
        use std::sync::{Condvar, Mutex};

        let root = TmpDir::new("async-fifo");
        let root = &root.0;
        let day = (recent_hour() / 86400 - 1) * 86400;
        let (mut db, mut reg) = fresh_db(root);
        db.enable_async_seal();

        let gate = Arc::new((Mutex::new((false, Vec::<i64>::new())), Condvar::new()));
        let g = Arc::clone(&gate);
        db.seal_core.as_mut().unwrap().hook = Some(Arc::new(move |stage: &str, start: i64| {
            if stage != "before_write" {
                return;
            }
            let (lock, cv) = &*g;
            let mut st = lock.lock().unwrap();
            st.1.push(start);
            cv.notify_all();
            while !st.0 {
                st = cv.wait(st).unwrap();
            }
        }));

        db.recover(&mut reg, day).unwrap();
        reg.add("cpu", 1);
        for h in 0..3 {
            for t in day + h * 3600..day + h * 3600 + 60 {
                db.append(&mut reg, t, &[h + 1]).unwrap();
            }
        }
        // Trigger 3rd hour seal by entering hour 3.
        db.append(&mut reg, day + 3 * 3600, &[4]).unwrap();
        assert_eq!(db.sealing.len(), 3, "all 3 consecutive seals queued while worker is paused");

        // All 3 sealing hours + open hour 3 visible across all tiers.
        for step in [1, 60, 900] {
            let q = db.query(&reg, &["cpu"], day, day + 4 * 3600, step);
            let n: i64 = q.series[0].aggs.iter().map(|a| a.n).sum();
            let sum: f64 = q.series[0].aggs.iter().map(|a| a.sum).sum();
            assert_eq!((n, sum), (181, 60.0 * (1.0 + 2.0 + 3.0) + 4.0), "step={step}");
        }

        // Release worker and close cleanly.
        {
            let (lock, cv) = &*gate;
            let mut st = lock.lock().unwrap();
            st.0 = true;
            cv.notify_all();
        }
        db.close();
        assert!(db.sealing.is_empty());
        assert_eq!(db.sealed, 3);
        assert_eq!(gate.0.lock().unwrap().1, vec![day, day + 3600, day + 7200], "FIFO order");
        assert_eq!(store::list_chunks(&root.join("raw")), vec![day, day + 3600, day + 7200]);
        assert!(!store::list_chunks(&root.join("15m")).is_empty(), "close flushed 15m");
        assert!(!root.join(PENDING_15M_FILE).exists(), "15m.pending removed on close");
        assert!(sys::list_dir(root).iter().all(|n| !n.starts_with(SEALING_WAL_PREFIX)));
    }

    /// Crash recovery replays leftover `wal.sealing.<id>` files in ascending
    /// id order before `<root>/wal`, seals them, and removes them.
    #[test]
    fn async_seal_crash_recovery_replays_wal_sealing_files_in_order() {
        let root = TmpDir::new("wal-sealing-rec");
        let root = &root.0;
        let day = (recent_hour() / 86400 - 1) * 86400;

        // Build valid WAL files for hour 0, hour 1, and an updated hour 0.
        let make_wal = |start: i64, val: i64| {
            let tmp = TmpDir::new("wal-gen");
            let (mut db, mut reg) = fresh_db(&tmp.0);
            db.recover(&mut reg, start).unwrap();
            reg.add("cpu", 1);
            for t in start..start + 60 {
                db.append(&mut reg, t, &[val]).unwrap();
            }
            db.sync();
            std::fs::read(tmp.0.join("wal")).unwrap()
        };
        std::fs::write(root.join("wal.sealing.0"), make_wal(day, 10)).unwrap();
        std::fs::write(root.join("wal.sealing.1"), make_wal(day + 3600, 20)).unwrap();
        std::fs::write(root.join("wal.sealing.2"), make_wal(day, 30)).unwrap();
        std::fs::write(root.join("wal"), make_wal(day + 7200, 40)).unwrap();

        let (mut db, mut reg) = fresh_db(root);
        db.recover(&mut reg, day + 7200 + 120).unwrap();
        assert!(sys::list_dir(root).iter().all(|n| !n.starts_with(SEALING_WAL_PREFIX)), "wal.sealing.* cleaned");
        assert_eq!(store::list_chunks(&root.join("raw")), vec![day, day + 3600]);
        // wal.sealing.2 (val=30) was newer than wal.sealing.0 (val=10).
        assert_eq!(raw_at(root, day, "cpu", 0), 30);
        assert_eq!(raw_at(root, day + 3600, "cpu", 0), 20);
        // Open hour 2 recovered from `wal`.
        assert_eq!(db.value_at(reg.find("cpu").unwrap(), day + 7200), 40);
        db.close();
    }

    /// Background seal failure preserves `wal.sealing.<id>` as `wal.<n>`,
    /// keeps the hour queryable in `pending`, and stores it cleanly on retry.
    #[test]
    fn async_seal_failure_moves_wal_sealing_to_pending_and_retries() {
        let root = TmpDir::new("async-fail");
        let root = &root.0;
        let day = (recent_hour() / 86400 - 1) * 86400;
        let (mut db, mut reg) = fresh_db(root);
        db.enable_async_seal();
        db.recover(&mut reg, day).unwrap();
        reg.add("cpu", 1);
        for t in day..day + 30 {
            db.append(&mut reg, t, &[7]).unwrap();
        }
        db.faults = vec!["rollup"];
        db.append(&mut reg, day + 3600, &[9]).unwrap();
        db.wait_seals();
        assert_eq!(db.pending.len(), 1);
        assert!(root.join("wal.0").exists(), "wal.sealing.0 renamed to wal.0");
        assert!(sys::list_dir(root).iter().all(|n| !n.starts_with(SEALING_WAL_PREFIX)));
        let q = db.query(&reg, &["cpu"], day, day + 7200, 900);
        let n: i64 = q.series[0].aggs.iter().map(|a| a.n).sum();
        assert_eq!(n, 31, "failed hour remains visible in queries");

        db.faults.clear();
        db.retry_every_ns = 0;
        db.append(&mut reg, day + 3601, &[9]).unwrap();
        assert!(db.pending.is_empty());
        assert!(!root.join("wal.0").exists());
        assert_eq!(raw_at(root, day, "cpu", 0), 7);
        db.close();
    }

    /// Deferred 15m rollups: zero 15m disk writes during Hours 0..22, exact
    /// bit-for-bit query parity mid-day, automatic flush at UTC midnight
    /// (Hour 23) matching immediate rollups byte-for-byte, clean shutdown
    /// flush, and lossless crash recovery from `15m.pending` (including 1m
    /// fallback when a raw file was trimmed).
    #[test]
    fn deferred_15m_midday_parity_utc_midnight_flush_shutdown_and_crash_recovery() {
        let _no_flush = sys::test_no_flush();
        let root = TmpDir::new("defer15m");
        let ref_root = TmpDir::new("defer15m-ref");
        // Start on Day 0 of a recent UTC week (well inside 30d raw retention).
        let week = (recent_hour() / (7 * 86400) - 1) * (7 * 86400);
        let day0 = week;
        let day1 = week + 86400;

        let (mut db, mut reg) = fresh_db(&root.0);
        db.recover(&mut reg, day0).unwrap();
        reg.add("cpu", 10);
        reg.add("mem", 1);

        let mut ref_scratch = Scratch::new();
        let roll_ref = |ref_scratch: &mut Scratch, h: i64, cpu_vals: &[i64], mem_vals: &[i64]| {
            let raws = [RawSeries { name: "cpu", scale: 10, vals: cpu_vals }, RawSeries { name: "mem", scale: 1, vals: mem_vals }];
            store::rollup_into(ref_scratch, &ref_root.0, &Tiers::default().m15, h, 1, &raws).unwrap();
        };

        // Seal Hours 0..22 of day0 one by one: NO 15m disk writes yet!
        for h in 0..23i64 {
            let hs = day0 + h * 3600;
            let mut cpu_vals = vec![MISSING; 3600];
            let mut mem_vals = vec![MISSING; 3600];
            for dt in (0..3600i64).step_by(37) {
                let cv = ((h * 131 + dt * 7) % 1000) * 10;
                let mv = 5000 + (h * 19 + dt) % 250;
                cpu_vals[dt as usize] = cv;
                mem_vals[dt as usize] = mv;
                db.append(&mut reg, hs + dt, &[cv, mv]).unwrap();
            }
            // Entering next hour seals `hs`.
            db.append(&mut reg, hs + 3600, &[MISSING, MISSING]).unwrap();
            roll_ref(&mut ref_scratch, hs, &cpu_vals, &mem_vals);

            assert!(store::list_chunks(&root.0.join("15m")).is_empty(), "hour {h}: 15m write must be deferred");
            assert!(root.0.join(PENDING_15M_FILE).exists(), "hour {h}: 15m.pending recorded");

            if h == 0 || h == 11 || h == 22 {
                // Mid-day step=900 query must match immediate 15m rollup bit-for-bit!
                let got = db.query(&reg, &["cpu", "mem"], day0, day1, 900);
                let mut want = QueryResult::new(&["cpu", "mem"], day0, day1, 900, "15m");
                store::query_files(&ref_root.0, &Tiers::default().m15, &mut want);
                for (a, b) in got.series.iter().zip(&want.series) {
                    assert_eq!(a.scale, b.scale);
                    for (x, y) in a.aggs.iter().zip(&b.aggs) {
                        assert_eq!((x.n, x.min, x.max, x.sum.to_bits(), x.secs), (y.n, y.min, y.max, y.sum.to_bits(), y.secs), "hour {h} series {}", a.name);
                    }
                }
            }
        }

        // Seal Hour 23 of day0 (UTC midnight boundary!): flushes all 24h in ONE write!
        {
            let hs = day0 + 23 * 3600;
            let mut cpu_vals = vec![MISSING; 3600];
            let mut mem_vals = vec![MISSING; 3600];
            for dt in (0..3600i64).step_by(37) {
                let cv = ((23 * 131 + dt * 7) % 1000) * 10;
                let mv = 5000 + (23 * 19 + dt) % 250;
                cpu_vals[dt as usize] = cv;
                mem_vals[dt as usize] = mv;
                db.append(&mut reg, hs + dt, &[cv, mv]).unwrap();
            }
            db.append(&mut reg, day1, &[MISSING, MISSING]).unwrap();
            roll_ref(&mut ref_scratch, hs, &cpu_vals, &mem_vals);
        }
        assert!(!root.0.join(PENDING_15M_FILE).exists(), "15m.pending cleared at UTC midnight");
        let got_bytes = std::fs::read(root.0.join("15m").join(store::chunk_name(week))).unwrap();
        let want_bytes = std::fs::read(ref_root.0.join("15m").join(store::chunk_name(week))).unwrap();
        assert_eq!(got_bytes, want_bytes, "flushed 15m chunk must be byte-for-byte identical to immediate rollups");

        // Day 1: seal Hours 0..2, then drop WITHOUT `close()` (simulating SIGKILL / power loss).
        for h in 0..2i64 {
            let hs = day1 + h * 3600;
            let mut cpu_vals = vec![MISSING; 3600];
            let mut mem_vals = vec![MISSING; 3600];
            for dt in (0..3600i64).step_by(41) {
                let cv = ((h * 53 + dt * 11) % 900) * 10;
                let mv = 6000 + (h * 29 + dt) % 100;
                cpu_vals[dt as usize] = cv;
                mem_vals[dt as usize] = mv;
                db.append(&mut reg, hs + dt, &[cv, mv]).unwrap();
            }
            db.append(&mut reg, hs + 3600, &[MISSING, MISSING]).unwrap();
            roll_ref(&mut ref_scratch, hs, &cpu_vals, &mem_vals);
        }
        assert!(root.0.join(PENDING_15M_FILE).exists(), "day1 recorded in 15m.pending");
        drop(db); // crash without close()!

        // On restart, Db::recover() rebuilds day1 from raw/ into 15m/<week>.vch.
        let (mut db2, mut reg2) = fresh_db(&root.0);
        db2.recover(&mut reg2, day1 + 2 * 3600 + 10).unwrap();
        assert!(!root.0.join(PENDING_15M_FILE).exists(), "15m.pending cleared after recovery");
        let got_after_rec = std::fs::read(root.0.join("15m").join(store::chunk_name(week))).unwrap();
        let want_after_rec = std::fs::read(ref_root.0.join("15m").join(store::chunk_name(week))).unwrap();
        assert_eq!(got_after_rec, want_after_rec, "crash-recovered 15m chunk matches reference byte-for-byte");

        // Also test 1m fallback when a raw hour was deleted before crash recovery:
        // Seal Hour 2 of day1, delete raw/hour2, drop without close(), recover.
        let h2 = day1 + 2 * 3600;
        let cpu = reg2.add("cpu", 10);
        let mem = reg2.add("mem", 1);
        let mut vals = vec![MISSING; reg2.count()];
        for dt in 0..120i64 {
            vals[cpu as usize] = 420;
            vals[mem as usize] = 7777;
            db2.append(&mut reg2, h2 + dt, &vals).unwrap();
        }
        let empty = vec![MISSING; reg2.count()];
        db2.append(&mut reg2, h2 + 3600, &empty).unwrap();
        assert!(root.0.join(PENDING_15M_FILE).exists());
        std::fs::remove_file(root.0.join("raw").join(store::chunk_name(h2))).unwrap();
        drop(db2); // crash with raw/h2 missing, only 1m/<day1>.vch holding h2!

        let (mut db3, mut reg3) = fresh_db(&root.0);
        db3.recover(&mut reg3, h2 + 3610).unwrap();
        assert!(!root.0.join(PENDING_15M_FILE).exists());
        let mut q15 = QueryResult::new(&["cpu", "mem"], h2, h2 + 3600, 900, "15m");
        store::query_files(&root.0, &Tiers::default().m15, &mut q15);
        assert_eq!(q15.series[0].aggs[0].n, 120, "1m fallback recovered missing raw hour into 15m");
        assert_eq!((q15.series[0].aggs[0].min, q15.series[0].aggs[0].max), (420, 420));
        assert_eq!(q15.series[1].aggs[0].n, 120);
        db3.close();
    }
}
