//! The marks a daemon keeps (`m`, `w`; docs/PROTOCOL.md, "Marks"; the file
//! is described in docs/FORMAT.md, "Marks"): notes on times of the history.
//!
//! The daemon adds its own for a boot, its start and a suspend; the user
//! adds notes over the local socket. They are few and short: at most
//! [`MAX_MARKS`] of at most 200 bytes of text, so all are in memory, a new
//! one is one line appended, and anything else writes the file again.
use crate::elog;
use crate::proto::marks::{self, MAX_MARKS, Mark, MarkKind};
use crate::sys;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// The file in the data directory.
pub const FILE: &str = "marks";
const HEADER: &str = "bedside marks 1\n";
const MAX_FILE: usize = 4 << 20;

/// A suspend shorter than this gets no mark.
const SUSPEND_MIN: i64 = 60;
/// A suspend this soon after another's end is the same one: a sleeping Mac
/// wakes for moments of its own.
const SUSPEND_JOIN: i64 = 300;
/// Boot times this close are one boot: the systems work them out from the
/// clock, which is set while they run.
const SAME_BOOT: i64 = 120;
/// A start this soon after one of the same version gets no mark: a service
/// manager restarts a daemon that fails again and again.
const START_AGAIN: i64 = 60;

#[derive(Debug, Default)]
pub struct Marks {
    /// None: kept in memory only
    path: Option<PathBuf>,
    /// kept open for appending lines without reopening on every `add`
    file: Option<std::fs::File>,
    /// in the order of their times
    list: Vec<Mark>,
    /// the file lacks something: write it whole next time
    stale: bool,
    /// bytes have been written to `file` since the last `fsync` / rewrite
    dirty: bool,
    /// a failed write was logged
    said: bool,
}

impl Marks {
    /// The marks of the file at `path` (None: in memory only).
    pub fn open(path: Option<PathBuf>) -> Marks {
        let mut m = Marks::default();
        m.path = path;
        let Some(p) = &m.path else { return m };
        match read(p) {
            Ok((list, whole)) => (m.list, m.stale) = (list, !whole),
            Err(e) if e.kind() == io::ErrorKind::NotFound => m.stale = true,
            // not ours to write over
            Err(e) => {
                elog!("{}: {e}; marks are kept in memory until the daemon restarts", p.display());
                m.path = None;
            }
        }
        m
    }

    /// Those with any part in `[start, stop)`.
    pub fn within(&self, start: i64, stop: i64) -> Vec<Mark> {
        self.list.iter().filter(|m| m.overlaps(start, stop)).cloned().collect()
    }

    /// Keep `m`. When there are too many, a sixteenth goes: the oldest of
    /// the daemon's own, then the oldest notes.
    pub fn add(&mut self, m: Mark) {
        let at = self.list.partition_point(|x| x.t <= m.t);
        let mut line = String::new();
        marks::write_line(&mut line, &m);
        self.list.insert(at, m);
        if self.list.len() > MAX_MARKS {
            let mut drop = MAX_MARKS / 16;
            for own in [true, false] {
                self.list.retain(|x| {
                    let go = drop > 0 && (x.kind != MarkKind::Note) == own;
                    drop -= usize::from(go);
                    !go
                });
            }
            self.stale = true;
        }
        self.write(Some(&line));
    }

    /// Drop the marks that ended before `t`: the history around them is
    /// gone by the retention.
    pub fn expire(&mut self, t: i64) {
        // (the list is in order, so nearly always the first tells)
        if self.list.first().is_none_or(|m| m.t >= t) {
            return;
        }
        let n = self.list.len();
        self.list.retain(|m| m.overlaps(t, i64::MAX));
        if self.list.len() < n {
            self.stale = true;
            self.write(None);
        }
    }

    /// The daemon starts at `now`, on a host that booted at `boot`; history
    /// is kept from `kept` on.
    pub fn started(&mut self, now: i64, boot: Option<i64>, kept: i64, version: &str) {
        let known = |m: &Mark, b: i64| m.kind == MarkKind::Boot && m.t.abs_diff(b) <= SAME_BOOT as u64;
        if let Some(b) = boot.filter(|&b| b > 0 && b >= kept && b <= now.saturating_add(SAME_BOOT))
            && !self.list.iter().any(|m| known(m, b))
        {
            self.add(Mark::new(b, MarkKind::Boot));
        }
        let m = Mark::new(now, MarkKind::Start).with_text(&format!("bedside {version}"));
        let again = |x: &Mark| x.kind == MarkKind::Start && x.text == m.text && x.t.abs_diff(now) < START_AGAIN as u64;
        if !self.list.iter().any(again) {
            self.add(m);
        }
    }

    /// The host was suspended for `secs` up to `now`. The mark of it, when
    /// it was long enough for one.
    pub fn suspended(&mut self, now: i64, secs: i64) -> Option<Mark> {
        if secs < SUSPEND_MIN {
            return None;
        }
        let start = now.saturating_sub(secs);
        let last = self.list.iter_mut().rev().find(|m| m.kind == MarkKind::Suspend);
        if let Some(m) = last.filter(|m| m.t <= start && m.end.is_some_and(|e| e <= now && start.saturating_sub(e) <= SUSPEND_JOIN)) {
            m.end = Some(now);
            let m = m.clone();
            self.stale = true;
            self.write(None);
            return Some(m);
        }
        let m = Mark::new(start, MarkKind::Suspend).with_end(now);
        self.add(m.clone());
        Some(m)
    }

    /// Record an AC ↔ battery power-source transition (`power: AC connected` /
    /// `power: on battery`), debounced so a noisy charger never spams marks.
    pub fn power_changed(&mut self, now: i64, on_ac: bool) -> Option<Mark> {
        let kind = MarkKind::Other("power".into());
        let text = if on_ac { "AC connected" } else { "on battery" };
        if self.list.iter().rev().find(|m| m.kind == kind).is_some_and(|m| m.text == text || m.t.abs_diff(now) < START_AGAIN as u64) {
            return None;
        }
        let m = Mark::new(now, kind).with_text(text);
        self.add(m.clone());
        Some(m)
    }

    /// Flush buffered mark appends to durable storage (`fsync`) and release the
    /// append handle so idle daemons hold zero marks FDs and never pin unlinked
    /// inodes. No-op when nothing has been appended since the last sync or
    /// atomic rewrite.
    pub fn sync(&mut self) {
        if !self.dirty {
            self.file = None;
            return;
        }
        let Some(p) = &self.path else {
            self.file = None;
            self.dirty = false;
            return;
        };
        let r = match self.file.take() {
            Some(f) => sys::fsync(&f),
            None => sys::open_append(p).and_then(|f| sys::fsync(&f)),
        };
        match r {
            Ok(()) => {
                self.dirty = false;
                self.said = false;
            }
            Err(e) => {
                self.stale = true;
                self.dirty = false;
                if !self.said {
                    elog!("{}: {e}; trying again at the next mark", p.display());
                    self.said = true;
                }
            }
        }
    }

    /// Bring the file up to date: `line` is what it lacks, unless it is
    /// stale. Appends go directly to the open handle (immediately visible in
    /// the OS page cache across process crashes) and defer `fsync` to
    /// [`Marks::sync`] (called once per daemon tick and on clean shutdown).
    /// One that cannot be written is written whole the next time.
    fn write(&mut self, line: Option<&str>) {
        let Some(p) = &self.path else { return };
        let r = match line {
            Some(l) if !self.stale => {
                let res = match self.file.as_mut() {
                    Some(f) => f.write_all(l.as_bytes()),
                    None => sys::open_append(p).and_then(|mut f| {
                        f.write_all(l.as_bytes())?;
                        self.file = Some(f);
                        Ok(())
                    }),
                };
                if res.is_ok() {
                    self.dirty = true;
                } else {
                    self.file = None;
                    self.dirty = false;
                }
                res
            }
            _ => {
                // Close any append handle before atomic rename (required on
                // Windows, and ensures future appends open the new inode).
                self.file = None;
                let mut s = HEADER.to_string();
                self.list.iter().for_each(|m| marks::write_line(&mut s, m));
                let dir = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or(FILE);
                let res = sys::write_atomic(dir, name, s.as_bytes());
                self.dirty = false;
                res
            }
        };
        self.stale = r.is_err();
        match r {
            Err(e) if !self.said => {
                elog!("{}: {e}; trying again at the next mark", p.display());
                self.said = true;
            }
            Err(_) => {}
            Ok(()) => self.said = false,
        }
    }
}

impl Drop for Marks {
    fn drop(&mut self) {
        self.sync();
    }
}

/// The marks of the file at `path`, in order, and whether it can be
/// appended to. Lines that do not read (one cut short by a crash) are left
/// out; a file that is not one of marks is an error.
pub fn read(path: &Path) -> io::Result<(Vec<Mark>, bool)> {
    let data = sys::read_file(path, MAX_FILE)?;
    let text = String::from_utf8_lossy(&data);
    let Some(lines) = text.strip_prefix(HEADER) else {
        if text.is_empty() {
            return Ok((Vec::new(), false));
        }
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file of marks this version reads"));
    };
    let mut list: Vec<Mark> = lines.split_inclusive('\n').filter(|l| l.ends_with('\n')).filter_map(marks::parse_line).collect();
    let whole = list.len() <= MAX_MARKS && text.ends_with('\n');
    list.sort_by_key(|m| m.t);
    list.drain(..list.len().saturating_sub(MAX_MARKS));
    Ok((list, whole))
}

/// Merge `incoming` marks into `<dir>/marks`, dropping marks that ended before
/// `keep_since`, deduplicating identical marks, and rewriting atomically only
/// when the stored list changes. Used by the history collector.
pub fn merge_to_dir(dir: &Path, incoming: &[Mark], keep_since: i64) -> io::Result<()> {
    let path = dir.join(FILE);
    let existing = match read(&path) {
        Ok((list, _)) => list,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let mut merged: Vec<Mark> = existing.iter().chain(incoming.iter()).filter(|m| m.overlaps(keep_since, i64::MAX)).cloned().collect();
    merged.sort_by(|a, b| a.t.cmp(&b.t).then_with(|| a.kind.name().cmp(b.kind.name())).then_with(|| a.end.cmp(&b.end)).then_with(|| a.text.cmp(&b.text)));
    merged.dedup();
    // Suspend marks are mutable (`Marks::suspended` extends `end` when another
    // suspend occurs within five minutes). Coalesce suspend marks sharing the
    // same start time to the latest `end` without collapsing independent notes.
    let mut coalesced: Vec<Mark> = Vec::with_capacity(merged.len());
    for m in merged {
        if m.kind == MarkKind::Suspend
            && let Some(prev) = coalesced.last_mut()
            && prev.kind == MarkKind::Suspend
            && prev.t == m.t
            && prev.text == m.text
        {
            prev.end = prev.end.max(m.end);
            continue;
        }
        coalesced.push(m);
    }
    let mut merged = coalesced;
    if merged.len() > MAX_MARKS {
        merged.drain(..merged.len() - MAX_MARKS);
    }
    if merged == existing && (path.exists() || merged.is_empty()) {
        return Ok(());
    }
    let mut s = HEADER.to_string();
    merged.iter().for_each(|m| marks::write_line(&mut s, m));
    sys::write_atomic(dir, FILE, s.as_bytes())
}

/// Expire marks in `<dir>/marks` that ended before `keep_since`.
pub fn expire_dir(dir: &Path, keep_since: i64) {
    let path = dir.join(FILE);
    let Ok((mut list, _)) = read(&path) else { return };
    let before = list.len();
    list.retain(|m| m.overlaps(keep_since, i64::MAX));
    if list.len() < before {
        let mut s = HEADER.to_string();
        list.iter().for_each(|m| marks::write_line(&mut s, m));
        if let Err(e) = sys::write_atomic(dir, FILE, s.as_bytes()) {
            elog!("{}: {e}", path.display());
        }
    }
}

/// Fuzzing (with the `changes` target): the file at `path` as the marks
/// read at start. Whatever it holds, a note added then is there after
/// another start, unless the file is not one of marks.
#[cfg(any(test, fuzzing))]
pub fn fuzz_input(path: &Path, now: i64) {
    let mut m = Marks::open(Some(path.to_path_buf()));
    m.started(now, Some(now - 5000), 0, "1");
    m.suspended(now + 900, 600);
    let note = Mark::new(now, MarkKind::Note).with_text("n");
    m.add(note.clone());
    m.expire(now - 86400);
    assert!(m.list.len() <= MAX_MARKS && m.list.is_sorted_by_key(|m| m.t));
    if m.path.is_some() && !m.stale {
        let back = Marks::open(Some(path.to_path_buf()));
        assert!(back.list.contains(&note) && back.list.len() == m.list.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    const T: i64 = 1_800_000_000;

    fn kinds(m: &Marks) -> Vec<(&str, i64)> {
        m.list.iter().map(|m| (m.kind.name(), m.t - T)).collect()
    }

    #[test]
    fn marks_survive_a_restart_and_a_torn_line() {
        let dir = TmpDir::new("marks");
        let p = dir.0.join(FILE);
        let mut m = Marks::open(Some(p.clone()));
        m.started(T, Some(T - 50), 0, "1.0");
        m.add(Mark::new(T + 5, MarkKind::Note).with_text("new\tkernel"));
        assert_eq!(Marks::open(Some(p.clone())).list, m.list);
        sys::open_append(&p).unwrap().write_all(b"t=1800000009\tkind=no").unwrap();
        let mut m = Marks::open(Some(p.clone()));
        assert_eq!(kinds(&m), [("boot", -50), ("start", 0), ("note", 5)]);
        m.add(Mark::new(T + 9, MarkKind::Note).with_text("b"));
        let back = Marks::open(Some(p.clone()));
        assert_eq!(back.list, m.list);
        assert_eq!(back.list[2].text, "new kernel");
        // a file that is not ours is left as it is
        std::fs::write(&p, "dear diary\n").unwrap();
        let mut m = Marks::open(Some(p.clone()));
        m.add(Mark::new(T, MarkKind::Note).with_text("c"));
        assert_eq!((m.list.len(), std::fs::read_to_string(&p).unwrap().as_str()), (1, "dear diary\n"));
    }

    #[test]
    fn one_mark_per_boot_and_per_start() {
        let mut m = Marks::open(None);
        m.started(T, Some(T - 1000), 0, "1.0");
        // the service manager again; the boot time moved with the clock
        m.started(T + 10, Some(T - 998), 0, "1.0");
        assert_eq!(kinds(&m), [("boot", -1000), ("start", 0)]);
        m.started(T + 20, Some(T - 1000), 0, "1.1");
        m.started(T + 9000, Some(T + 8990), 0, "1.1");
        assert_eq!(kinds(&m), [("boot", -1000), ("start", 0), ("start", 20), ("boot", 8990), ("start", 9000)]);
        // a boot from before the history kept is not brought back
        let mut m = Marks::open(None);
        m.started(T, Some(T - 1000), T - 500, "1.0");
        assert_eq!(kinds(&m), [("start", 0)]);
    }

    #[test]
    fn suspends_close_together_are_one() {
        let mut m = Marks::open(None);
        assert_eq!(m.suspended(T, 59), None);
        m.suspended(T, 3600);
        m.suspended(T + 1000, 900);
        assert_eq!(kinds(&m), [("suspend", -3600)]);
        assert_eq!(m.list[0].end, Some(T + 1000));
        m.suspended(T + 2000, 100);
        assert_eq!(kinds(&m), [("suspend", -3600), ("suspend", 1900)]);
    }

    #[test]
    fn the_list_is_bounded_and_notes_stay_longest() {
        let dir = TmpDir::new("marks-cap");
        let p = dir.0.join(FILE);
        let mut m = Marks::open(Some(p.clone()));
        m.list = (0..MAX_MARKS as i64).map(|i| Mark::new(T + i, if i < 100 { MarkKind::Note } else { MarkKind::Boot })).collect();
        m.add(Mark::new(T + 9000, MarkKind::Note));
        assert_eq!(m.list.len(), MAX_MARKS + 1 - MAX_MARKS / 16);
        assert_eq!(m.list.iter().filter(|m| m.kind == MarkKind::Note).count(), 101);
        assert_eq!(Marks::open(Some(p.clone())).list.len(), m.list.len());
        // the retention
        m.expire(T + 5000);
        assert_eq!(kinds(&m), [("note", 9000)]);
        assert_eq!(Marks::open(Some(p)).list, m.list);
    }

    #[test]
    fn power_change_marks_transition_and_debounce() {
        let mut m = Marks::open(None);
        let first = m.power_changed(T, true).unwrap();
        assert_eq!((first.kind.name(), first.text.as_str()), ("power", "AC connected"));
        // Same state ignored
        assert!(m.power_changed(T + 10, true).is_none());
        // Flip within 60s debounced
        assert!(m.power_changed(T + 30, false).is_none());
        // Flip after 60s recorded
        let bat = m.power_changed(T + 120, false).unwrap();
        assert_eq!((bat.kind.name(), bat.text.as_str()), ("power", "on battery"));
    }

    #[test]
    fn merge_to_dir_dedups_and_expires() {
        let dir = TmpDir::new("marks-merge");
        let a = Mark::new(T + 10, MarkKind::Note).with_text("deploy A");
        let b = Mark::new(T + 20, MarkKind::Boot);
        let old = Mark::new(T - 500, MarkKind::Note).with_text("too old");
        merge_to_dir(&dir.0, &[a.clone(), b.clone(), old], T).unwrap();
        let (list, _) = read(&dir.0.join(FILE)).unwrap();
        assert_eq!(list, vec![a.clone(), b.clone()]);

        // Merging overlapping + new mark deduplicates cleanly
        let c = Mark::new(T + 30, MarkKind::Note).with_text("deploy B");
        merge_to_dir(&dir.0, &[a.clone(), c.clone()], T).unwrap();
        let (list2, _) = read(&dir.0.join(FILE)).unwrap();
        assert_eq!(list2, vec![a, b, c]);

        // Updated suspend mark with the same start time coalesces to the latest end,
        // while independent notes at the same timestamp stay distinct.
        let s1 = Mark::new(T + 40, MarkKind::Suspend).with_end(T + 100);
        let s2 = Mark::new(T + 40, MarkKind::Suspend).with_end(T + 220);
        let n1 = Mark::new(T + 40, MarkKind::Note).with_text("note A");
        let n2 = Mark::new(T + 40, MarkKind::Note).with_text("note B");
        merge_to_dir(&dir.0, &[s1, n1.clone()], T).unwrap();
        merge_to_dir(&dir.0, &[s2.clone(), n2.clone()], T).unwrap();
        let (list3, _) = read(&dir.0.join(FILE)).unwrap();
        assert_eq!(list3.iter().filter(|m| m.kind == MarkKind::Suspend).count(), 1);
        assert_eq!(list3.iter().find(|m| m.kind == MarkKind::Suspend), Some(&s2));
        assert!(list3.contains(&n1) && list3.contains(&n2));

        // expire_dir drops old marks
        expire_dir(&dir.0, T + 35);
        // COR-044: Marks::write rewrites custom filenames to `p`, not hardcoded "marks".
        let custom = dir.0.join("custom-marks");
        let mut m = Marks::open(Some(custom.clone()));
        m.add(Mark::new(T + 10, MarkKind::Note).with_text("one"));
        m.expire(T + 100);
        m.add(Mark::new(T + 200, MarkKind::Note).with_text("two"));
        let (got, _) = read(&custom).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "two");
        let (list4, _) = read(&dir.0.join(FILE)).unwrap();
        assert_eq!(list4, vec![n1, n2, s2]);
    }

    #[test]
    fn buffered_append_sync_trim_reopen_and_drop_flush() {
        let dir = TmpDir::new("marks-sync");
        let p = dir.0.join(FILE);
        let mut m = Marks::open(Some(p.clone()));
        // First mark creates the file atomically (clean, no open append handle yet).
        m.add(Mark::new(T, MarkKind::Note).with_text("first"));
        assert!(!m.dirty && m.file.is_none());

        // Subsequent marks reuse one open append handle and defer fsync until sync().
        for i in 1..=20 {
            m.add(Mark::new(T + i, MarkKind::Note).with_text(&format!("note-{i}")));
        }
        assert!(m.dirty && m.file.is_some());
        // Already visible on disk (OS page cache) before sync().
        assert_eq!(Marks::open(Some(p.clone())).list, m.list);
        m.sync();
        assert!(!m.dirty && m.file.is_none(), "sync() must close the append FD so idle daemons hold 0 marks FDs");
        // Second sync is a no-op; subsequent append reopens cleanly.
        m.sync();
        assert!(!m.dirty && m.file.is_none());
        m.add(Mark::new(T + 21, MarkKind::Note).with_text("after-sync"));
        assert!(m.dirty && m.file.is_some());
        m.sync();
        assert!(!m.dirty && m.file.is_none());

        // Atomic trim (exceeding MAX_MARKS) closes old handle, rewrites atomically,
        // and the next append reopens the new inode cleanly.
        m.list = (0..MAX_MARKS as i64).map(|i| Mark::new(T + i, MarkKind::Boot)).collect();
        m.add(Mark::new(T + 10_000, MarkKind::Note).with_text("after-trim"));
        assert!(!m.dirty && m.file.is_none());
        m.add(Mark::new(T + 10_001, MarkKind::Note).with_text("reopened-inode"));
        assert!(m.dirty && m.file.is_some());
        let expected = m.list.clone();
        // Dropping `m` flushes pending dirty writes cleanly.
        drop(m);
        assert_eq!(Marks::open(Some(p)).list, expected);
    }
}
