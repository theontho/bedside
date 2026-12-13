//! Incremental reading of append-only logs: each file keeps its identity
//! (device, inode) and the offset of the first byte not yet consumed. A pass
//! reads only appended bytes, hands out complete lines, and leaves a torn
//! last line (no newline yet) for the next pass. A file that shrank or was
//! replaced (new inode) starts again at 0. Reads are bounded by a byte
//! budget shared by all files of a pass; a line longer than `MAX_LINE` is
//! skipped without being held in memory.
use super::parse::{Ctx, Kind};
use crate::sys::{FileExt, MetadataExt};
use std::fs::File;
use std::io;
use std::path::PathBuf;

/// Index of the first newline of `b` (libc's memchr; an iterator scan
/// for it cost a tenth of a first-start backfill's CPU).
fn newline(b: &[u8]) -> Option<usize> {
    if b.is_empty() {
        return None;
    }
    // SAFETY: b is valid for b.len() bytes.
    let p = unsafe { libc::memchr(b.as_ptr().cast(), b'\n' as libc::c_int, b.len()) };
    (!p.is_null()).then(|| p as usize - b.as_ptr() as usize)
}

pub const CHUNK: usize = 1 << 20;
pub const MAX_LINE: usize = 8 << 20;

#[derive(Clone, Debug, Default)]
pub struct Tail {
    pub path: PathBuf,
    pub kind: Option<Kind>,
    pub dev: u64,
    pub ino: u64,
    /// first byte not consumed (the start of a torn line, if any)
    pub off: u64,
    /// size and modification time at the last stat
    pub size: u64,
    pub mtime: i64,
    /// inside a line longer than MAX_LINE: drop bytes up to its newline
    pub skipping: bool,
    pub ctx: Ctx,
    /// local day and minute of the last event (sessions and active
    /// minutes per day)
    pub last_day: String,
    pub last_min: i64,
    /// next stat of a cold file (Unix seconds)
    pub next_stat: i64,
    /// missing at the last discovery
    pub gone: bool,
    /// (time, tokens) of recent events, for tokens per minute (not persisted)
    pub recent: Vec<(i64, super::parse::Tk)>,
    /// per-minute token totals over the last hour (minute, tokens; kept in
    /// the state file's `S` lines)
    pub spark: Vec<(i64, super::parse::Tk)>,
    /// hash of the log's start (first line, at most HEAD bytes): a file
    /// replaced by one that starts the same is the same log rewritten (a
    /// sync, an editor), read on from where it was instead of counted again
    pub head: u64,
    /// kept in the cold file (a log quiet for a week), not the state file:
    /// cleared when it changes again
    pub cold: bool,
    /// hash of its lines as the state file or journal last got them (not
    /// persisted; see `Tracker::append_journal`)
    pub saved: u64,
    /// its directory is watched (`super::watch`): stat'ed when an event
    /// names it (`poke`), not every pass (not persisted)
    pub watched: bool,
    pub poke: bool,
    /// its own watch could not be added while it may be written (macOS:
    /// out of kqueue descriptors, or the open failed): polled meanwhile
    pub unreported: bool,
}

/// Bytes of a log's start that identify it.
pub const HEAD: usize = 512;

/// FNV-1a of the first line in `b` (at most HEAD bytes); 0 when empty.
fn head_bytes(b: &[u8]) -> u64 {
    let b = &b[..b.len().min(HEAD)];
    let end = b.iter().position(|&c| c == b'\n').unwrap_or(b.len());
    if end == 0 {
        return 0;
    }
    b[..end].iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &c| (h ^ c as u64).wrapping_mul(0x100_0000_01b3))
}

/// FNV-1a of the file's first line (at most HEAD bytes); 0 when empty.
fn head_of(f: &File) -> u64 {
    let mut b = [0u8; HEAD];
    let n = f.read_at(&mut b, 0).unwrap_or(0);
    head_bytes(&b[..n])
}

/// (device, inode) of the file at `p`, whose `metadata` is `m`: from `m`
/// on Unix (no second stat: a pass stats every log), by opening it on
/// Windows (its volume and file index).
pub fn id_of(m: &std::fs::Metadata, p: &std::path::Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let _ = p;
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        let _ = m;
        crate::sys::file_id(p)
    }
}

impl Tail {
    pub fn new(path: PathBuf, kind: Kind) -> Tail {
        Tail { path, kind: Some(kind), ..Tail::default() }
    }

    /// stat the file: true when there is something new to read (it grew,
    /// shrank or was replaced).
    pub fn changed(&mut self) -> io::Result<bool> {
        let m = std::fs::metadata(&self.path)?;
        self.size = m.len();
        self.mtime = m.mtime();
        let (dev, ino) = id_of(&m, &self.path)?;
        Ok(dev != self.dev || ino != self.ino || m.len() != self.off)
    }

    /// Read what was appended since the last call, at most `*budget` bytes
    /// (taken from it), calling `on_line` for each complete line (without
    /// its newline or a trailing CR). `buf` is scratch space.
    pub fn read_new(&mut self, budget: &mut usize, buf: &mut Vec<u8>, mut on_line: impl FnMut(&[u8], &mut Ctx)) -> io::Result<u64> {
        let f = File::open(&self.path)?;
        let m = f.metadata()?;
        #[cfg(unix)]
        let (dev, ino) = (m.dev(), m.ino());
        #[cfg(windows)]
        let (dev, ino) = crate::sys::file_id_of(&f)?;
        let size = m.len();
        self.size = size;
        self.mtime = m.mtime();
        let replaced = dev != self.dev || ino != self.ino;
        if replaced && size >= self.off && self.off > 0 && self.head != 0 && head_of(&f) == self.head {
            // the same log rewritten (same start, at least as long): read on
            self.dev = dev;
            self.ino = ino;
        } else if replaced || size < self.off {
            // replaced or truncated: a new log at the same path. What it has
            // counted before stays counted; Codex totals start again.
            if self.dev != 0 || self.ino != 0 || self.off != 0 {
                self.ctx.tot = [0; 5];
                self.ctx.last_ids.clear();
                // the turn and running subagents come from the log again
                // (counting its starts twice would leave phantom ones)
                self.ctx.turn_open = false;
                self.ctx.bg = 0;
            }
            self.dev = dev;
            self.ino = ino;
            self.off = 0;
            self.skipping = false;
            self.head = 0;
        }
        if self.head == 0 && size > 0 && self.off > 0 {
            self.head = head_of(&f);
        }
        let mut pos = self.off;
        let mut read = 0u64;
        // Keep `buf` initialized across chunks so we don't re-zero CHUNK bytes
        // on every read; `len` tracks valid bytes currently held at the front.
        let mut len = 0usize;
        while pos + (len as u64) < size && *budget > 0 {
            let at = pos + len as u64;
            let n = (CHUNK as u64).min(size - at).min(*budget as u64) as usize;
            let need = len + n;
            if buf.len() < need {
                buf.resize(need, 0);
            }
            let got = f.read_at(&mut buf[len..need], at)?;
            len += got;
            *budget = budget.saturating_sub(got);
            read += got as u64;
            if got == 0 {
                break;
            }
            if self.head == 0 && pos == 0 && (len >= HEAD || len as u64 >= size) {
                self.head = head_bytes(&buf[..len]);
            }
            let mut start = 0;
            if self.skipping {
                match newline(&buf[..len]) {
                    Some(nl) => {
                        start = nl + 1;
                        self.skipping = false;
                    }
                    None => {
                        pos += len as u64;
                        len = 0;
                        continue;
                    }
                }
            }
            while let Some(k) = newline(&buf[start..len]) {
                let mut line = &buf[start..start + k];
                if line.last() == Some(&b'\r') {
                    line = &line[..line.len() - 1];
                }
                if !line.is_empty() && line.len() <= MAX_LINE {
                    on_line(line, &mut self.ctx);
                }
                start += k + 1;
            }
            pos += start as u64;
            if start > 0 {
                buf.copy_within(start..len, 0);
                len -= start;
            }
            if len >= MAX_LINE {
                pos += len as u64;
                len = 0;
                self.skipping = true;
            }
        }
        if self.head == 0 && size > 0 {
            self.head = head_of(&f);
        }
        self.off = pos;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn lines_of(t: &mut Tail, budget: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut b = budget;
        let mut buf = Vec::new();
        t.read_new(&mut b, &mut buf, |l, _| out.push(String::from_utf8_lossy(l).into_owned())).unwrap();
        out
    }

    fn append(p: &std::path::Path, s: &[u8]) {
        std::fs::OpenOptions::new().append(true).create(true).open(p).unwrap().write_all(s).unwrap();
    }

    /// A torn last line waits for its newline; appends are read from the
    /// offset; a truncated or replaced file starts again at 0; the budget
    /// bounds a pass.
    #[test]
    fn offsets_torn_tails_truncation_rotation_and_budget() {
        let d = crate::store::TmpDir::new("agents-tail");
        let p = d.0.join("a.jsonl");
        append(&p, b"one\ntwo\nthr");
        let mut t = Tail::new(p.clone(), Kind::Claude);
        assert!(t.changed().unwrap());
        assert_eq!(lines_of(&mut t, 1 << 20), ["one", "two"]);
        assert_eq!(t.off, 8);
        assert!(t.changed().unwrap(), "the torn line is still pending");
        assert!(lines_of(&mut t, 1 << 20).is_empty());
        append(&p, b"ee\r\nfour\n");
        assert_eq!(lines_of(&mut t, 1 << 20), ["three", "four"]);
        assert!(!t.changed().unwrap());
        // truncated (rewritten shorter): from 0
        std::fs::write(&p, b"x\n").unwrap();
        assert_eq!(lines_of(&mut t, 1 << 20), ["x"]);
        // replaced by a new file (rename over): new inode, from 0
        let q = d.0.join("b.tmp");
        std::fs::write(&q, b"new1\nnew2\nnew3\n").unwrap();
        std::fs::rename(&q, &p).unwrap();
        assert!(t.changed().unwrap());
        // a budget of 6 bytes reads "new1\n" and part of the next line
        assert_eq!(lines_of(&mut t, 6), ["new1"]);
        assert_eq!(t.off, 5);
        assert_eq!(lines_of(&mut t, 1 << 20), ["new2", "new3"]);
    }

    #[test]
    fn a_log_rewritten_with_the_same_start_is_read_on_not_counted_again() {
        let d = crate::store::TmpDir::new("agents-rewrite");
        let p = d.0.join("a.jsonl");
        append(&p, b"{\"type\":\"session\",\"id\":\"s1\"}\nmsg1\n");
        let mut t = Tail::new(p.clone(), Kind::Pi);
        assert_eq!(lines_of(&mut t, 1 << 20).len(), 2);
        // a sync writes the whole log again (new inode) with one more line
        let q = d.0.join("a.tmp");
        std::fs::write(&q, b"{\"type\":\"session\",\"id\":\"s1\"}\nmsg1\nmsg2\n").unwrap();
        std::fs::rename(&q, &p).unwrap();
        assert!(t.changed().unwrap());
        assert_eq!(lines_of(&mut t, 1 << 20), ["msg2"]);
        // another log at the same path: from 0
        std::fs::write(&q, b"{\"type\":\"session\",\"id\":\"s2\"}\nother\n").unwrap();
        std::fs::rename(&q, &p).unwrap();
        assert_eq!(lines_of(&mut t, 1 << 20).len(), 2);
    }

    #[test]
    fn an_overlong_line_is_skipped() {
        let d = crate::store::TmpDir::new("agents-long");
        let p = d.0.join("a.jsonl");
        let mut data = b"a\n".to_vec();
        data.extend(std::iter::repeat_n(b'x', MAX_LINE + 10));
        data.extend_from_slice(b"\nb\n");
        std::fs::write(&p, &data).unwrap();
        let mut t = Tail::new(p, Kind::Codex);
        let got = lines_of(&mut t, usize::MAX);
        assert!(got == ["a", "b"], "{} lines", got.len());
        assert_eq!(t.off, data.len() as u64);
    }
}
