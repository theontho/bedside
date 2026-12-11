//! Live time-series database: the open raw chunk in memory, an append-only WAL
//! for crash safety, hourly sealing into chunk files, rollups and retention.
use crate::codec::{self, MISSING, Put, Reader, Scratch};
use crate::series::Registry;
use crate::store::{self, ChunkWriter, Kind, QueryResult, RawSeries, Tiers};
use crate::{elog, sys};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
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
    /// Unix time of the last sample appended.
    pub last_t: i64,
    pub sealed: u64,
    pub quiet: bool,
    /// [budget] size limits, applied after time retention, and the jobs
    /// retention they weigh `total` with (crate::budget)
    pub budgets: crate::budget::Budgets,
    pub jobs_retention: i64,
}

struct Replay {
    ok: bool,
    torn: bool,
    samples: usize,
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
            sync_every_ns: 5_000_000_000,
            wal_bytes: 0,
            last_t: 0,
            sealed: 0,
            quiet: false,
            budgets: crate::budget::Budgets::default(),
            jobs_retention: 180 * 86400,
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

    /// Write buffered WAL records and fsync.
    pub fn sync(&mut self) {
        if self.wal_buf.is_empty() {
            return;
        }
        let Some(f) = self.wal.as_mut() else { return };
        if let Err(e) = f.write_all(&self.wal_buf) {
            elog!("WAL write failed: {e}");
            return;
        }
        let _ = sys::fsync(f);
        self.wal_bytes += self.wal_buf.len() as u64;
        self.wal_buf.clear();
    }

    fn wal_reset(&mut self) -> io::Result<()> {
        self.wal = None;
        // Windows opens for append without write-data access, so set_len
        // would be refused there: truncate through a second handle first
        #[cfg(windows)]
        drop(sys::private(OpenOptions::new().write(true).create(true).truncate(true)).open(self.wal_path())?);
        self.wal = Some(sys::private(OpenOptions::new().append(true).create(true).truncate(false)).open(self.wal_path())?);
        // O_APPEND + O_TRUNC is not expressible through OpenOptions; truncate explicitly
        #[cfg(unix)]
        self.wal.as_ref().unwrap().set_len(0)?;
        self.wal_buf.clear();
        self.wal_bytes = 0;
        self.wal_header();
        Ok(())
    }

    /// Recover the open chunk from the WAL (tolerating a torn tail), then start
    /// a fresh WAL. A stale chunk (not the current hour) is sealed right away.
    pub fn recover(&mut self, reg: &mut Registry, now: i64) -> io::Result<()> {
        let data = match sys::read_file(self.wal_path(), 1 << 30) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.open_start = self.tiers.raw.chunk_start(now);
                return self.wal_reset();
            }
            Err(e) => return Err(e),
        };
        let res = self.replay(reg, &data);
        if res.ok {
            let chunk = self.root.join("raw").join(store::chunk_name(self.open_start));
            if chunk.exists() {
                // sealed but not truncated before a crash: the chunk file is complete
                self.clear_open();
                self.open_start = self.tiers.raw.chunk_start(now);
            } else if self.open_start + self.tiers.raw.chunk_secs as i64 <= now {
                self.seal_open(reg)?;
                self.open_start = self.tiers.raw.chunk_start(now);
            }
            if res.torn && !self.quiet {
                elog!("WAL: dropped torn tail after {} samples", res.samples);
            }
        } else {
            self.clear_open();
            self.open_start = self.tiers.raw.chunk_start(now);
        }
        // rewrite the WAL with the recovered open chunk under current ids
        self.wal_reset()?;
        self.rewrite_wal(reg);
        self.sync();
        Ok(())
    }

    fn replay(&mut self, reg: &mut Registry, data: &[u8]) -> Replay {
        let mut r = Reader::new(data);
        let mut map: Vec<u32> = Vec::new(); // wal id -> registry id
        let mut prev: Vec<i64> = Vec::new();
        let mut have_header = false;
        let mut samples = 0;
        let torn = |ok: bool, samples: usize| Replay { ok, torn: true, samples };
        while r.rest() > 0 {
            if r.rest() < 8 {
                return torn(have_header, samples);
            }
            let len = r.u32le().unwrap() as usize;
            let crc = r.u32le().unwrap();
            if len > r.rest() {
                return torn(have_header, samples);
            }
            let payload = r.take(len).unwrap();
            if payload.is_empty() || codec::crc32(payload) != crc {
                return torn(have_header, samples);
            }
            let mut pr = Reader::new(payload);
            match pr.byte().unwrap() {
                b'H' => {
                    let (Ok(start), Ok(iv)) = (pr.i64le(), pr.u32le()) else { return torn(false, 0) };
                    if iv != self.interval {
                        return Replay { ok: false, torn: false, samples: 0 };
                    }
                    // a CRC-valid header with an absurd start would overflow
                    // slot times (start + slot * interval) and the seal check
                    if !sys::sane_time(start) {
                        return Replay { ok: false, torn: false, samples: 0 };
                    }
                    self.open_start = start;
                    have_header = true;
                }
                b'D' => {
                    let (Ok(id), Ok(scale), Ok(name)) = (pr.varint(), pr.varint(), pr.vstr()) else { break };
                    if id != map.len() as u64 {
                        break;
                    }
                    let name = String::from_utf8_lossy(name);
                    map.push(reg.add(&name, scale.clamp(1, 1 << 30) as u32));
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
                        self.put(map[i], slot as u32, prev[i]);
                    }
                    samples += 1;
                    self.last_t = self.open_start + slot as i64 * self.interval as i64;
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
        if self.wal.is_none() {
            self.recover(reg, t)?;
        }
        if t < self.open_start {
            return Ok(()); // clock went backwards; drop
        }
        if t >= self.open_start + self.tiers.raw.chunk_secs as i64 {
            self.seal_open(reg)?;
            self.open_start = self.tiers.raw.chunk_start(t);
            self.wal_reset()?;
        }
        let slot = ((t - self.open_start) / self.interval as i64) as u32;
        for (id, &v) in vals.iter().enumerate() {
            if v != MISSING {
                self.put(id as u32, slot, v);
            }
        }
        self.wal_sample(reg, slot, vals);
        self.last_t = t;
        let mono = sys::mono_ns();
        if mono - self.last_sync_ns >= self.sync_every_ns {
            self.sync();
            self.last_sync_ns = mono;
        }
        Ok(())
    }

    /// Encode the open chunk to raw/<start>.vch, update rollups, apply retention.
    pub fn seal_open(&mut self, reg: &Registry) -> io::Result<()> {
        if self.cols.iter().all(|c| c.is_none()) {
            return Ok(());
        }
        let mut w = ChunkWriter::new(Kind::Raw, self.open_start, self.interval, self.slots);
        // i64 copies of every column, kept for the rollups
        let mut copies: Vec<(u32, Vec<i64>)> = Vec::new();
        for (id, c) in self.cols.iter().enumerate() {
            let Some(c) = c else { continue };
            let v64: Vec<i64> = c.iter().map(|&x| if x == NONE32 { MISSING } else { x as i64 }).collect();
            let s = reg.get(id as u32);
            w.add_series(&mut self.scratch, &s.name, s.scale, &[&v64])?;
            copies.push((id as u32, v64));
        }
        sys::write_atomic(self.root.join("raw"), &store::chunk_name(self.open_start), &w.finish())?;
        let raws: Vec<RawSeries> = copies
            .iter()
            .map(|(id, v)| {
                let s = reg.get(*id);
                RawSeries { name: &s.name, scale: s.scale, vals: v }
            })
            .collect();
        for tier in self.tiers.rollups() {
            if let Err(e) = store::rollup_into(&mut self.scratch, &self.root, &tier, self.open_start, self.interval, &raws) {
                elog!("rollup {} failed: {e}", tier.name);
            }
        }
        self.clear_open();
        self.sealed += 1;
        self.retention(sys::now());
        Ok(())
    }

    /// Time retention per tier, then the size budgets (which also cover
    /// jobs/). Returns what the budgets deleted.
    pub fn retention(&self, now: i64) -> crate::budget::Trimmed {
        for t in self.tiers.all() {
            store::apply_retention(&self.root, &t, now);
        }
        let t = crate::budget::enforce(&self.root, &self.tiers, self.jobs_retention, &self.budgets, now);
        if t.count() > 0 && !self.quiet {
            elog!("storage budget: {}", t.describe());
        }
        t
    }

    /// Flush (the open chunk stays in the WAL for the next start).
    pub fn close(&mut self) {
        self.sync();
    }

    // ------------------------------------------------------------ queries

    /// Range query across files of the chosen tier plus the open chunk.
    pub fn query(&self, reg: &Registry, names: &[&str], start: i64, end: i64, step: u32) -> QueryResult {
        let tier = store::pick_tier(&self.tiers, start, step, sys::now());
        let mut res = QueryResult::new(names, start, end, step, tier.name);
        store::query_files(&self.root, &tier, &mut res);
        // neither the raw nor the rollup files hold the open hour
        self.add_open_to_result(reg, &mut res);
        res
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
        let hour: i64 = 1_796_594_400;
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
        let mut rng = codec::Rng(99);
        for _ in 0..200 {
            let mut reg = Registry::new();
            let mut db = Db::new(&root.0, Tiers::default()).unwrap();
            db.quiet = true;
            let n = rng.below(300) as usize;
            let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            sys::write_atomic(&root.0, "wal", &junk).unwrap();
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
}
