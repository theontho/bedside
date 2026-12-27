//! Append-only WAL writing, flushing, truncation, and streaming crash recovery.
use super::*;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

/// Shrink `Db::wal_buf` back down to `WAL_BUF_KEEP` when it exceeds this
/// capacity (e.g., after startup WAL recovery / rewrite).
pub(super) const WAL_BUF_SHRINK_AT: usize = 32 * 1024;
pub(super) const WAL_BUF_KEEP: usize = 16 * 1024;
const MAX_WAL_BYTES: u64 = 1 << 30;

pub(super) struct CleanWal {
    pub(super) bytes: u64,
    pub(super) wal_id_to_reg: Vec<u32>,
    pub(super) prev: Vec<i64>,
}

pub(super) struct Replay {
    pub(super) ok: bool,
    pub(super) torn: bool,
    pub(super) samples: usize,
    pub(super) clean: Option<CleanWal>,
}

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
    pub(super) fn wal_path(&self) -> PathBuf {
        self.root.join("wal")
    }

    pub(super) fn wal_record(&mut self, payload: &[u8]) {
        self.wal_buf.u32le(payload.len() as u32);
        self.wal_buf.u32le(codec::crc32(payload));
        self.wal_buf.extend_from_slice(payload);
    }

    pub(super) fn wal_header(&mut self) {
        let mut p = [0u8; 13];
        p[0] = b'H';
        p[1..9].copy_from_slice(&self.open_start.to_le_bytes());
        p[9..13].copy_from_slice(&self.interval.to_le_bytes());
        self.wal_record(&p);
        self.wal_defined = 0;
        self.wal_prev.clear();
        self.wal_id_to_reg.clear();
        self.wal_reg_to_id.clear();
    }

    pub(super) fn wal_sample(&mut self, reg: &Registry, slot: u32, vals: &[i64]) {
        let mut p = std::mem::take(&mut self.wal_scratch);
        if self.wal_id_to_reg.is_empty() {
            // identity mode: wal_id == reg_id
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
        } else {
            // remapped mode: resumed clean WAL whose D ids differ from current registry ids
            let mut n_write = 0usize;
            for (rid, &v) in vals.iter().enumerate() {
                if v == MISSING {
                    continue;
                }
                if rid >= self.wal_reg_to_id.len() {
                    self.wal_reg_to_id.resize(rid + 1, u32::MAX);
                }
                let wid = if self.wal_reg_to_id[rid] == u32::MAX {
                    let wid = self.wal_defined;
                    let s = reg.get(rid as u32);
                    p.clear();
                    p.push(b'D');
                    p.varint(wid as u64);
                    p.varint(s.scale as u64);
                    p.vstr(s.name.as_bytes());
                    self.wal_record(&p);
                    self.wal_defined += 1;
                    self.wal_prev.push(0);
                    self.wal_id_to_reg.push(rid as u32);
                    self.wal_reg_to_id[rid] = wid as u32;
                    wid
                } else {
                    self.wal_reg_to_id[rid] as usize
                };
                n_write = n_write.max(wid + 1);
            }
            p.clear();
            p.push(b'S');
            p.varint(slot as u64);
            p.varint(n_write as u64);
            for wid in 0..n_write {
                let rid = self.wal_id_to_reg[wid] as usize;
                let v = vals.get(rid).copied().unwrap_or(MISSING);
                if v == MISSING {
                    p.varint(0);
                } else {
                    let cv = clamp32(v);
                    p.varint(codec::zigzag(cv - self.wal_prev[wid]) + 1);
                    self.wal_prev[wid] = cv;
                }
            }
        }
        self.wal_record(&p);
        self.wal_scratch = p;
    }

    pub(super) fn clear_wal_buf(&mut self) {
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

    /// Start the open hour's WAL: a new file with the header and the samples
    /// in memory, put in place of the old one once it is on disk. When that
    /// fails (a full disk) the hour is collected in memory only, and
    /// `append` tries again about once a minute.
    pub(super) fn start_wal(&mut self, reg: &Registry) {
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

    /// Reopen a clean current-hour WAL in append mode without rewriting all
    /// recovered samples. Falls back to `start_wal` if the file cannot be
    /// reopened at the exact recovered length (unless `wal_start` fault is
    /// injected, which preserves the existing WAL on disk just like `start_wal`).
    fn resume_wal(&mut self, reg: &Registry, clean: CleanWal) {
        self.wal = None;
        self.clear_wal_buf();
        self.wal_torn = false;
        self.last_wal_try_ns = sys::mono_ns();
        if let Err(e) = self.fault("wal_start") {
            if !self.wal_failing {
                elog!("cannot create the WAL: {e}; collecting in memory, retrying every minute");
            }
            self.wal_failing = true;
            return;
        }
        let reopened = sys::private(OpenOptions::new().append(true))
            .open(self.wal_path())
            .and_then(|f| if f.metadata()?.len() == clean.bytes { Ok(f) } else { Err(io::Error::other("WAL length changed during recovery")) });
        match reopened {
            Ok(f) => {
                if self.wal_failing && !self.quiet {
                    elog!("WAL writes work again");
                }
                self.wal_failing = false;
                self.wal_on_disk = true;
                self.wal = Some(f);
                self.wal_bytes = clean.bytes;
                self.wal_defined = clean.prev.len();
                self.wal_prev = clean.prev;
                let identity = clean.wal_id_to_reg.iter().enumerate().all(|(wid, &rid)| wid == rid as usize);
                self.wal_id_to_reg.clear();
                self.wal_reg_to_id.clear();
                if !identity {
                    let max_rid = clean.wal_id_to_reg.iter().copied().max().map_or(0, |m| m as usize + 1).max(reg.count());
                    self.wal_reg_to_id.resize(max_rid, u32::MAX);
                    for (wid, &rid) in clean.wal_id_to_reg.iter().enumerate() {
                        self.wal_reg_to_id[rid as usize] = wid as u32;
                    }
                    self.wal_id_to_reg = clean.wal_id_to_reg;
                }
            }
            Err(_) => self.start_wal(reg),
        }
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
        } else if let Some(clean) = res.clean {
            // clean current-hour WAL: resume appending in place instead of rewriting every sample
            self.resume_wal(reg, clean);
        } else {
            // torn tail, removed/unreferenced series, or schema mismatch: rewrite under current ids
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
    pub(super) fn replay_file(&mut self, reg: &mut Registry, path: &Path) -> io::Result<(Replay, bool)> {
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
        let mut clean = true;
        let torn = |ok: bool, samples: usize| Ok((Replay { ok, torn: true, samples, clean: None }, non_empty));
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
                        clean = false;
                        break;
                    }
                    // the interval it was sampled at, whatever is configured now
                    if iv == 0 || !HOUR.is_multiple_of(iv) {
                        return Ok((Replay { ok: false, torn: false, samples: 0, clean: None }, non_empty));
                    }
                    // a CRC-valid header with an absurd start would overflow
                    // slot times (start + slot * interval) and the seal check
                    if !sys::sane_time(start) {
                        return Ok((Replay { ok: false, torn: false, samples: 0, clean: None }, non_empty));
                    }
                    if pr.rest() != 0 {
                        clean = false;
                    }
                    self.open_start = start;
                    self.interval = iv;
                    self.slots = HOUR / iv;
                    have_header = true;
                }
                b'D' => {
                    let (Ok(id), Ok(scale), Ok(name)) = (pr.varint(), pr.varint(), pr.vstr()) else {
                        clean = false;
                        break;
                    };
                    if id != map.len() as u64 {
                        clean = false;
                        break;
                    }
                    let clamped_scale = scale.clamp(1, 1 << 30) as u32;
                    if pr.rest() != 0 || u64::from(clamped_scale) != scale || std::str::from_utf8(name).is_err() {
                        clean = false;
                    }
                    map.push((String::from_utf8_lossy(name).into_owned(), clamped_scale, None));
                    prev.push(0);
                }
                b'S' => {
                    if !have_header {
                        clean = false;
                        break;
                    }
                    let (Ok(slot), Ok(n)) = (pr.varint(), pr.varint()) else {
                        clean = false;
                        break;
                    };
                    if slot >= self.slots as u64 || n > map.len() as u64 {
                        clean = false;
                        break;
                    }
                    for i in 0..n as usize {
                        let Ok(x) = pr.varint() else {
                            clean = false;
                            break;
                        };
                        if x == 0 {
                            continue;
                        }
                        // wrapping: a CRC-valid but nonsensical record must not abort recovery
                        prev[i] = prev[i].wrapping_add(codec::unzigzag(x - 1));
                        if clamp32(prev[i]) != prev[i] {
                            clean = false;
                        }
                        let (name, scale, id) = &mut map[i];
                        if crate::series::removed(name) {
                            clean = false;
                            continue;
                        }
                        let id = *id.get_or_insert_with(|| reg.add(name, *scale));
                        self.put(id, slot as u32, prev[i]);
                    }
                    if pr.rest() != 0 {
                        clean = false;
                    }
                    samples += 1;
                }
                _ => {
                    clean = false;
                    break;
                }
            }
        }
        let clean_wal = if have_header && clean && pos == file_len {
            let mut seen = vec![false; reg.count()];
            let mut wal_id_to_reg = Vec::with_capacity(map.len());
            let mut ok = true;
            for (name, scale, id) in &map {
                if crate::series::removed(name) {
                    ok = false;
                    break;
                }
                let Some(rid) = (*id).or_else(|| reg.find(name)) else {
                    ok = false;
                    break;
                };
                let r = rid as usize;
                if reg.get(rid).scale != *scale || seen[r] {
                    ok = false;
                    break;
                }
                seen[r] = true;
                wal_id_to_reg.push(rid);
            }
            ok.then_some(CleanWal { bytes: file_len, wal_id_to_reg, prev })
        } else {
            None
        };
        Ok((Replay { ok: have_header, torn: false, samples, clean: clean_wal }, non_empty))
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
}
