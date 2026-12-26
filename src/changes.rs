//! The change journal behind `y` (docs/PROTOCOL.md, "Changes"; the file
//! is described in docs/FORMAT.md, "Change journal").
//!
//! The history store writes data at some data time `d` (a sample's time).
//! Almost always `d` moves forward, so a client that synced when the
//! newest `d` written was `W` (the *frontier*) needs only what is at or
//! after `W`. A cursor carries the frontier of the moment it was handed out.
//!
//! What a frontier misses is a write into the past: below the frontier
//! (an hour stored late after a full disk, or the hour reopened after the
//! clock was set back). Those, and only those, become lines of an append-only
//! journal, each `h d`, numbered from the file's start. A cursor also
//! carries the journal's id and the number of its next line, so a later
//! `y` takes the lowest `d` of the lines written since.
//!
//! - **Restarts.** The journal is a file: lines and numbers survive a
//!   restart, and every start adds one line at the time it starts. The
//!   frontier starts again at that time, so what the new daemon writes into
//!   the past (hours the old one could not store) is journaled, and a clock
//!   that was set back across the restart lowers every cursor's `from` to it.
//! - **Clock changes** do not move line numbers: a write behind the
//!   frontier is journaled whatever the clock says.
//! - **Several clients** each keep their own cursor; the daemon keeps
//!   nothing per client.
//! - **Lost journal.** A missing or unreadable file starts a journal with a
//!   new id: every older cursor gets a full answer (`full=1`).
//!
//! Lines are written before the data they describe, and synced, so a crash
//! between the two leaves an extra line at worst. Consecutive writes into
//! the past do not add lines while no cursor was handed out since a line at
//! or before them.
use crate::elog;
use crate::proto::changes::{CURSOR_LEN, Cursor};
use crate::sys;
use std::cell::RefCell;
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The file in the data directory.
pub const FILE: &str = "changes";
const HEADER: &str = "bedside changes 1";
/// Past this many lines the oldest are folded into the floor, keeping a
/// quarter.
const MAX_LINES: usize = 4096;

/// The store a cursor follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Store {
    History = 0,
}

const TAG: &str = "h";

/// The journal shared by the daemon's store (one thread).
pub type Shared = Rc<RefCell<Journal>>;

/// Note a write of data times `lo..=hi` to `s`, if a journal is attached.
pub fn note(j: &Option<Shared>, s: Store, lo: i64, hi: i64) {
    if let Some(j) = j {
        j.borrow_mut().note(s, lo, hi, sys::now());
    }
}

#[derive(Debug)]
pub struct Journal {
    /// None: kept in memory only (a daemon without storage)
    path: Option<PathBuf>,
    id: u64,
    /// the number of `lines[0]`
    base: u64,
    /// the lowest `d` of the lines folded away (numbers below `base`)
    floor: Option<i64>,
    lines: Vec<i64>,
    /// the newest data time written (never past the clock)
    frontier: i64,
    /// the lowest `d` of the lines written since the last cursor was handed
    /// out (a write into the past at or after it needs no line of its own)
    cover: Option<i64>,
    /// the file could not be written: in memory from then on
    failed: bool,
    /// MAX_LINES (smaller in tests)
    max_lines: usize,
}

impl Journal {
    /// The journal at `path` (None: in memory), started at `now`: read, or
    /// begun with a new id when missing or unreadable; one line at `now`.
    pub fn open(path: Option<PathBuf>, now: i64) -> Journal {
        let mut j = Journal { path, id: 0, base: 0, floor: None, lines: Vec::new(), frontier: now, cover: None, failed: false, max_lines: MAX_LINES };
        let text = j.path.as_ref().map(|p| sys::read_file(p, 1 << 20));
        let mut torn = false;
        match text {
            Some(Ok(t)) => match parse(&String::from_utf8_lossy(&t)) {
                Some((id, base, floor, lines, t)) => (j.id, j.base, j.floor, j.lines, torn) = (id, base, floor, lines, t),
                None => elog!("{}: unreadable; starting a new change journal (clients sync in full once)", j.path.as_ref().expect("read").display()),
            },
            Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => elog!("{}: {e}; starting a new change journal", j.path.as_ref().expect("read").display()),
            _ => {}
        }
        if j.id == 0 {
            j.id = new_id();
            j.rewrite();
        } else if torn {
            // appends go after whole lines only
            j.rewrite();
        }
        j.append(now);
        j
    }

    pub fn shared(self) -> Shared {
        Rc::new(RefCell::new(self))
    }

    /// The number the next line gets.
    fn next(&self) -> u64 {
        self.base + self.lines.len() as u64
    }

    /// `s` wrote data at times `lo..=hi` (`now`: the clock, which bounds
    /// the frontier). Call it before the data is written.
    pub fn note(&mut self, _s: Store, lo: i64, hi: i64, now: i64) {
        if lo < self.frontier && self.cover.is_none_or(|c| lo < c) {
            self.append(lo);
        }
        // a time past the clock would leave every later write behind the
        // frontier; lower frontiers only add lines
        self.frontier = self.frontier.max(hi.min(now));
    }

    /// Add one line `h d`, synced.
    fn append(&mut self, d: i64) {
        self.lines.push(d);
        self.cover = Some(self.cover.map_or(d, |c| c.min(d)));
        if self.lines.len() > self.max_lines {
            let drop = self.lines.len() - self.max_lines / 4;
            for d in self.lines.drain(..drop) {
                self.floor = Some(self.floor.map_or(d, |f| f.min(d)));
            }
            self.base += drop as u64;
            self.rewrite();
            return;
        }
        if self.failed {
            // the file still names the old id: it must go first
            self.drop_file();
            return;
        }
        let Some(p) = self.path.as_ref() else { return };
        let text = format!("{TAG} {d}\n");
        let r = sys::open_append(p).and_then(|mut f| {
            f.write_all(text.as_bytes())?;
            sys::fsync(&f)
        });
        if let Err(e) = r {
            self.fail(&e);
        }
    }

    /// Write the whole file (a new journal, or after folding).
    fn rewrite(&mut self) {
        let Some(p) = self.path.as_ref().filter(|_| !self.failed) else { return };
        let mut s = format!("{HEADER}\nid {:016x}\nbase {}\n", self.id, self.base);
        if let Some(f) = self.floor {
            let _ = writeln!(s, "floor {TAG} {f}");
        }
        for &d in &self.lines {
            let _ = writeln!(s, "{TAG} {d}");
        }
        let (dir, name) =
            (p.parent().unwrap_or_else(|| Path::new(".")).to_path_buf(), p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        if let Err(e) = sys::write_atomic(dir, &name, s.as_bytes()) {
            self.fail(&e);
        }
    }

    /// The file could not be written: go on in memory under a new id, so
    /// that no cursor handed out from now on is taken for one of the file's
    /// after a restart (whose lines would miss these), and remove the file,
    /// so that no cursor handed out before is either: the next start begins
    /// a new journal (every cursor syncs in full once). A removal that
    /// fails too is tried again at each later write into the past.
    fn fail(&mut self, e: &io::Error) {
        elog!("{}: {e}; the change journal is kept in memory until the daemon restarts", self.path.as_ref().map_or(String::new(), |p| p.display().to_string()));
        self.failed = true;
        self.id = new_id();
        self.drop_file();
    }

    fn drop_file(&mut self) {
        let Some(p) = &self.path else { return };
        match std::fs::remove_file(p) {
            Ok(()) => self.path = None,
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.path = None,
            Err(e) => elog!("{}: {e}; cannot remove it either (retried at the next change)", p.display()),
        }
    }

    /// A cursor for what has been written up to now.
    pub fn cursor(&mut self) -> Cursor {
        self.cover = None;
        let mut c = [0u8; CURSOR_LEN];
        c[..8].copy_from_slice(&self.id.to_le_bytes());
        c[8..16].copy_from_slice(&self.next().to_le_bytes());
        c[16..24].copy_from_slice(&self.frontier.to_le_bytes());
        Cursor::from_bytes(c)
    }

    /// The earliest history data time written since `c` was handed out;
    /// None when `c` is not one of this journal's (none, another daemon's,
    /// or of a journal that was lost).
    pub fn since(&self, c: &Cursor) -> Option<i64> {
        let u = |at: usize| u64::from_le_bytes(c.as_bytes()[at..at + 8].try_into().expect("8 bytes"));
        let (id, seq) = (u(0), u(8));
        if id != self.id || seq > self.next() {
            return None;
        }
        let mut from = u(16) as i64;
        if seq < self.base {
            from = from.min(self.floor.unwrap_or(i64::MAX));
        }
        let skip = seq.saturating_sub(self.base) as usize;
        for &d in self.lines.iter().skip(skip) {
            from = from.min(d);
        }
        Some(from)
    }
}

fn new_id() -> u64 {
    let mut b = [0u8; 8];
    loop {
        if crate::auth::random(&mut b).is_err() {
            // no OS randomness: the clock and the pid still tell journals apart
            b = (sys::now_ns() as u64 ^ (u64::from(std::process::id()) << 40)).to_le_bytes();
        }
        let id = u64::from_le_bytes(b);
        if id != 0 {
            return id;
        }
    }
}

/// id, base, floor, lines, and whether a torn last line was left out
type Parsed = (u64, u64, Option<i64>, Vec<i64>, bool);

/// Line numbers stay below this (they are u64 sums on the wire).
const MAX_BASE: u64 = 1 << 62;

/// The file's id, base, floor and lines; None when it is not a journal
/// this build reads. A last line without its newline (a torn append) is
/// left out.
fn parse(text: &str) -> Option<Parsed> {
    let mut lines = text.split_inclusive('\n');
    if lines.next()?.trim_end() != HEADER {
        return None;
    }
    let (mut id, mut base, mut floor, mut out, mut torn) = (None, None, None, Vec::new(), false);
    for l in lines {
        let Some(l) = l.strip_suffix('\n') else {
            torn = true;
            break;
        };
        let f: Vec<&str> = l.split(' ').collect();
        match f[..] {
            ["id", v] if out.is_empty() => id = Some(u64::from_str_radix(v, 16).ok().filter(|&v| v != 0)?),
            ["base", v] if out.is_empty() => base = Some(v.parse::<u64>().ok().filter(|&b| b < MAX_BASE)?),
            ["floor", TAG, d] if out.is_empty() => floor = Some(d.parse().ok()?),
            [TAG, d] => out.push(d.parse().ok()?),
            _ => return None,
        }
    }
    Some((id?, base?, floor, out, torn))
}

/// Fuzzing (the `changes` target): the file at `path` as a journal read at
/// start. Whatever it holds, the journal opens; a cursor handed out then
/// is followed, sees a write into the past, and is still followed after
/// another start.
#[cfg(any(test, fuzzing))]
pub fn fuzz_input(path: &Path, now: i64) {
    let mut j = Journal::open(Some(path.to_path_buf()), now);
    let c = j.cursor();
    assert_eq!(j.since(&c), Some(now));
    j.note(Store::History, now - 100, now - 100, now);
    assert_eq!(j.since(&c), Some(now - 100));
    assert_eq!(j.since(&Cursor::NONE), None);
    let id = j.id;
    drop(j);
    let j = Journal::open(Some(path.to_path_buf()), now + 1);
    if !j.failed {
        assert_eq!(j.id, id, "the journal it wrote reads back");
        assert_eq!(j.since(&c), Some(now - 100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    const T: i64 = 1_800_000_000;

    fn mem() -> Journal {
        Journal::open(None, T)
    }

    #[test]
    fn writes_at_or_past_the_frontier_need_no_line() {
        let mut j = mem();
        let c = j.cursor();
        for t in T..T + 100 {
            j.note(Store::History, t, t, t);
        }
        assert_eq!(j.lines.len(), 1, "the start line only");
        assert_eq!(j.since(&c), Some(T));
        let c2 = j.cursor();
        assert_eq!(j.since(&c2), Some(T + 99));
    }

    #[test]
    fn writes_into_the_past_are_journaled_once_per_cursor() {
        let mut j = mem();
        j.note(Store::History, T + 1000, T + 1000, T + 1000);
        let c = j.cursor();
        let n = j.lines.len();
        j.note(Store::History, T - 3600, T + 1000, T + 1000);
        j.note(Store::History, T - 3000, T + 1000, T + 1000);
        assert_eq!(j.lines.len(), n + 1, "the second is at or after the first line");
        j.note(Store::History, T - 7200, T - 7200, T + 1000);
        assert_eq!(j.lines.len(), n + 2, "earlier than any line since the cursor");
        assert_eq!(j.since(&c), Some(T - 7200));
        // after a new cursor the same write needs a line again
        let c2 = j.cursor();
        j.note(Store::History, T - 3600, T - 3600, T + 1000);
        assert_eq!(j.lines.len(), n + 3);
        assert_eq!(j.since(&c2), Some(T - 3600));
        assert_eq!(j.since(&c), Some(T - 7200));
    }

    #[test]
    fn the_frontier_never_passes_the_clock() {
        let mut j = mem();
        j.note(Store::History, 4_000_000_000, 4_000_000_000, T + 10);
        let c = j.cursor();
        assert_eq!(j.since(&c), Some(T + 10));
        let n = j.lines.len();
        j.note(Store::History, T + 20, T + 20, T + 20);
        assert_eq!(j.lines.len(), n);
    }

    #[test]
    fn foreign_and_future_cursors_are_not_followed() {
        let mut j = mem();
        assert_eq!(j.since(&Cursor::NONE), None);
        let other = mem().cursor();
        assert_eq!(j.since(&other), None);
        let mut b = *j.cursor().as_bytes();
        b[8] = b[8].wrapping_add(1);
        let c = Cursor::from_bytes(b);
        assert_eq!(j.since(&c), None, "a line number not reached yet");
    }

    #[test]
    fn restarts_keep_cursors_and_journal_what_the_new_run_writes_into_the_past() {
        let dir = TmpDir::new("changes-restart");
        let path = dir.0.join(FILE);
        let mut j = Journal::open(Some(path.clone()), T);
        j.note(Store::History, T + 3600, T + 3600, T + 3600);
        let c = j.cursor();
        drop(j);
        // started again two hours later: the WAL's hour is stored late
        let mut j = Journal::open(Some(path.clone()), T + 7200);
        assert_eq!(j.since(&c), Some(T + 3600), "the old cursor's frontier");
        j.note(Store::History, T + 3000, T + 3000, T + 7200);
        assert_eq!(j.since(&c), Some(T + 3000));
        // the file reads back the same
        let j2 = Journal::open(Some(path), T + 7300);
        assert_eq!(j2.id, j.id);
        assert_eq!(j2.since(&c), Some(T + 3000));
    }

    #[test]
    fn a_clock_set_back_across_a_restart_lowers_from() {
        let dir = TmpDir::new("changes-clock");
        let path = dir.0.join(FILE);
        let mut j = Journal::open(Some(path.clone()), T);
        j.note(Store::History, T + 86400, T + 86400, T + 86400);
        let c = j.cursor();
        drop(j);
        let j = Journal::open(Some(path), T + 3600);
        assert_eq!(j.since(&c), Some(T + 3600), "the start's line");
    }

    #[test]
    fn a_lost_or_unreadable_journal_starts_anew() {
        let dir = TmpDir::new("changes-lost");
        let path = dir.0.join(FILE);
        let mut j = Journal::open(Some(path.clone()), T);
        let c = j.cursor();
        std::fs::write(&path, "bedside changes 1\nid zz\n").unwrap();
        let j2 = Journal::open(Some(path.clone()), T);
        assert_eq!(j2.since(&c), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(Journal::open(Some(path.clone()), T).since(&c), None);
        // a torn last line is left out, not the whole file, and the next
        // start writes after whole lines
        let mut j = Journal::open(Some(path.clone()), T);
        let c = j.cursor();
        let mut f = sys::open_append(&path).unwrap();
        f.write_all(b"h 12").unwrap();
        assert_eq!(Journal::open(Some(path.clone()), T).since(&c), Some(T));
        assert_eq!(Journal::open(Some(path.clone()), T).since(&c), Some(T));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("h 12"));
        // the fuzz target's checks, on a few files
        for text in ["", "bedside changes 1\nid 1\nbase 18446744073709551615\n", "bedside changes 1\nid 1\nbase 0\nh -9223372036854775808\nh 1", "x"] {
            std::fs::write(&path, text).unwrap();
            fuzz_input(&path, T);
        }
    }

    /// A journal that cannot be written goes on in memory under a new id
    /// and removes its file: no cursor, from before or after, is followed
    /// after a restart.
    #[cfg(unix)]
    #[test]
    fn a_journal_that_cannot_be_written_is_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TmpDir::new("changes-fail");
        let path = dir.0.join(FILE);
        let mut j = Journal::open(Some(path.clone()), T);
        let before = j.cursor();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        j.note(Store::History, T - 600, T - 600, T);
        assert!(j.failed && !path.exists(), "removed");
        let after = j.cursor();
        assert_eq!(j.since(&after), Some(T), "followed while it runs");
        assert_eq!(j.since(&before), None, "another id now");
        drop(j);
        let j = Journal::open(Some(path), T + 10);
        assert_eq!((j.since(&before), j.since(&after)), (None, None));
    }

    #[test]
    fn folding_keeps_old_cursors_conservative() {
        let dir = TmpDir::new("changes-fold");
        let path = dir.0.join(FILE);
        let mut j = Journal::open(Some(path.clone()), T);
        j.max_lines = 16;
        let c = j.cursor();
        j.note(Store::History, T - 99, T - 99, T);
        for k in 0..40 {
            j.cursor();
            j.note(Store::History, T - k, T - k, T);
        }
        assert!(j.lines.len() <= 16 && j.base > 0);
        let from = j.since(&c).unwrap();
        assert_eq!(from, T - 99, "folded into the floor");
        // a cursor of after the fold sees only the lines since
        let c2 = j.cursor();
        j.note(Store::History, T - 50, T - 50, T);
        assert_eq!(j.since(&c2), Some(T - 50));
        let j2 = Journal::open(Some(path), T);
        assert_eq!(j2.since(&c), Some(T - 99));
        assert_eq!(j2.base, j.base);
    }
}
