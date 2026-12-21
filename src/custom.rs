//! Custom metrics (`[custom] dir`; docs/METRICS.md, "Custom metrics"): the
//! daemon reads the files of one directory, lines of `name value`, into the
//! series `x.<name>`. No program is run.
//!
//! The files are read on a thread of their own, as the directory can be on a
//! network mount that hangs: the sampling thread only takes what that thread
//! last read, and takes nothing once it is old.
use crate::procs::no_controls;
use crate::series::{Registry, Sample};
use crate::{elog, sys};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// How often the files are read.
const EVERY: Duration = Duration::from_secs(10);
/// A reading is used for this long: the thread may be stuck.
const HOLD_NS: u64 = 3 * EVERY.as_nanos() as u64;
/// Files read, directory entries looked at, bytes of a file.
const MAX_FILES: usize = 64;
const MAX_ENTRIES: usize = 1024;
const MAX_BYTES: u64 = 16 << 10;
/// Series one run of the daemon records, and the bytes of a name.
const MAX_SERIES: usize = 64;
const MAX_NAME: usize = 48;
/// Two decimals, and what fits a stored value with them.
const SCALE: u32 = 100;
const MAX_VALUE: f64 = 2e7;
/// Problems written to the log in one run, each once.
const MAX_SAID: usize = 50;

/// `name` can be a series' `x.<name>`: ASCII letters, digits, `_`, `-` and
/// `.`, the last only between others.
fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME && name.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
}

/// One line of a file: None for an empty one or a `#` comment.
fn parse_line(line: &str) -> Option<Result<(&str, f64), &'static str>> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut w = line.split_ascii_whitespace();
    let (Some(name), Some(v), None) = (w.next(), w.next(), w.next()) else { return Some(Err("want \"name value\"")) };
    if !valid_name(name) {
        return Some(Err("not a name (letters, digits, '_', '-' and '.', at most 48)"));
    }
    Some(match v.parse::<f64>() {
        Ok(v) if v.abs() <= MAX_VALUE => Ok((name, v)),
        Ok(v) if v.is_finite() => Err("the value is over 20 million: use a larger unit"),
        _ => Err("the value is not a number"),
    })
}

/// Open `path` if it is a regular file of this user or of root, itself and
/// not through a link. Never waits for the other end of a FIFO.
fn open_plain(path: &Path) -> io::Result<File> {
    let refuse = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, why);
    // looked at first: opening a device can do things
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(refuse("not a regular file"));
    }
    let mut o = File::options();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    // FILE_FLAG_OPEN_REPARSE_POINT: a link is opened itself
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut o, 0x0020_0000);
    let f = o.open(path)?;
    let m = f.metadata()?;
    if !m.is_file() {
        return Err(refuse("not a regular file"));
    }
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no arguments and cannot fail.
        let me = unsafe { libc::geteuid() };
        if ![0, me].contains(&std::os::unix::fs::MetadataExt::uid(&m)) {
            return Err(refuse("it belongs to another user"));
        }
    }
    Ok(f)
}

/// The text of `path`; None when it was last written over `max_age` ago (or
/// as far in the future).
fn read_fresh(path: &Path, max_age: Duration, now: SystemTime) -> io::Result<Option<String>> {
    let f = open_plain(path)?;
    let at = f.metadata()?.modified()?;
    let age = now.duration_since(at).unwrap_or_else(|e| e.duration());
    if age > max_age {
        return Ok(None);
    }
    let mut b = Vec::new();
    f.take(MAX_BYTES + 1).read_to_end(&mut b)?;
    if b.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "over 16 KiB"));
    }
    String::from_utf8(b).map(Some).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8 text"))
}

/// The values in the files of `dir`, in the order of the file names (of a
/// name given twice the first), and what was wrong. Hidden files and those
/// that end in `.tmp` or `~` are skipped: a writer's unfinished ones.
fn read_dir(dir: &Path, max_age: Duration, now: SystemTime) -> (Vec<(String, f64)>, Vec<String>) {
    let (mut out, mut wrong) = (Vec::<(String, f64)>::new(), Vec::new());
    let names = match std::fs::read_dir(dir) {
        Ok(d) => d.take(MAX_ENTRIES).filter_map(|e| e.ok()?.file_name().into_string().ok()),
        Err(e) => return (out, vec![format!("{}: {e}", dir.display())]),
    };
    let mut names: Vec<String> = names.filter(|n| !n.starts_with('.') && !n.ends_with(".tmp") && !n.ends_with('~')).collect();
    names.sort();
    if names.len() > MAX_FILES {
        wrong.push(format!("{} has more than {MAX_FILES} files: the rest are not read", dir.display()));
    }
    for n in names.iter().take(MAX_FILES) {
        let shown = no_controls(n.clone(), '?');
        let text = match read_fresh(&dir.join(n), max_age, now) {
            Ok(Some(t)) => t,
            Ok(None) => continue,
            // replaced while it was read
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                wrong.push(format!("{shown}: {e}, ignored"));
                continue;
            }
        };
        for (i, l) in text.lines().enumerate() {
            match parse_line(l) {
                Some(Ok((name, v))) if !out.iter().any(|o| o.0 == name) => out.push((name.to_string(), v)),
                Some(Err(e)) => wrong.push(format!("{shown} line {}: {e}", i + 1)),
                _ => {}
            }
        }
    }
    (out, wrong)
}

#[derive(Default)]
struct Shared {
    /// when the files were last read (`sys::mono_ns`), and what they held
    last: Mutex<(u64, Vec<(String, f64)>)>,
    stop: AtomicBool,
}

/// The `x.*` series of a daemon.
pub struct Custom {
    shared: Arc<Shared>,
    thread: std::thread::Thread,
    /// the series of this run
    ids: Vec<(String, u32)>,
    full: bool,
}

impl Custom {
    /// Start reading `dir`; None (logged) without a thread.
    pub fn start(dir: PathBuf, max_age: Duration) -> Option<Custom> {
        let shared = Arc::new(Shared::default());
        let sh = shared.clone();
        let run = move || {
            let mut said = HashSet::new();
            while !sh.stop.load(Ordering::Relaxed) {
                let (vals, wrong) = read_dir(&dir, max_age, SystemTime::now());
                *sh.last.lock().unwrap_or_else(|e| e.into_inner()) = (sys::mono_ns(), vals);
                for w in wrong {
                    if said.len() < MAX_SAID && said.insert(w.clone()) {
                        elog!("custom metrics: {w}");
                    }
                }
                std::thread::park_timeout(EVERY);
            }
        };
        match std::thread::Builder::new().name("custom".into()).spawn(run) {
            Ok(h) => Some(Custom { shared, thread: h.thread().clone(), ids: Vec::new(), full: false }),
            Err(e) => {
                elog!("custom metrics: cannot start their thread: {e}");
                None
            }
        }
    }

    /// Put the last values read into the sample.
    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample) {
        // (the thread holds the lock only to put a new list there)
        let last = self.shared.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.0 == 0 || sys::mono_ns().saturating_sub(last.0) > HOLD_NS {
            return;
        }
        for (name, v) in &last.1 {
            let id = match self.ids.iter().find(|i| i.0 == *name) {
                Some(i) => i.1,
                None if self.ids.len() < MAX_SERIES => {
                    let id = reg.add(&format!("x.{name}"), SCALE);
                    self.ids.push((name.clone(), id));
                    id
                }
                None => {
                    if !self.full {
                        elog!("custom metrics: more than {MAX_SERIES} names since the start: the rest are left out");
                    }
                    self.full = true;
                    continue;
                }
            };
            s.set_f(id, reg.get(id).scale, *v);
        }
    }

    /// The rows of the sensor list (`n`).
    pub fn sensor_list(&self, reg: &Registry, s: &Sample, out: &mut String) {
        for (name, id) in &self.ids {
            let v = s.get(*id);
            if v != crate::series::MISSING {
                // (a number row without a unit has no decimals)
                crate::sensors::write_text(out, "other", &format!("x.{name}"), &format!("{}", v as f64 / f64::from(reg.get(*id).scale.max(1))));
            }
        }
    }
}

impl Drop for Custom {
    fn drop(&mut self) {
        // not waited for: it can be stuck on the mount
        self.shared.stop.store(true, Ordering::Relaxed);
        self.thread.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    const AGE: Duration = Duration::from_secs(300);

    #[test]
    fn lines_and_names_are_read_strictly() {
        let ok = |l| parse_line(l).unwrap().unwrap();
        assert_eq!(ok("queue.depth 12"), ("queue.depth", 12.0));
        assert_eq!(ok("  a-b_C\t-1.5e3 \r"), ("a-b_C", -1500.0));
        assert!(parse_line("").is_none() && parse_line("  # note").is_none());
        for bad in ["x", "x 1 2", "x nan", "x inf", "x 1e9", "x 1,5", ".x 1", "x. 1", "a..b 1", "a/b 1", "a\u{1b}b 1", "é 1", "x{l=\"1\"} 2"] {
            assert!(parse_line(bad).unwrap().is_err(), "{bad:?}");
        }
        assert!(valid_name(&"a".repeat(MAX_NAME)) && !valid_name(&"a".repeat(MAX_NAME + 1)) && !valid_name(""));
    }

    #[test]
    fn only_fresh_plain_files_of_a_bounded_size_count() {
        let td = TmpDir::new("custom");
        let d = &td.0;
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let put = |n: &str, t: &str| std::fs::write(d.join(n), t).unwrap();
        put("a", "one 1\ntwo 2.25\nbroken\n");
        put("b", "one 9\nthree 3\n");
        put(".hidden", "h 1\n");
        put("c.tmp", "t 1\n");
        put("big", &"big 1\n".repeat(4000));
        put("old", "old 1\n");
        let f = File::options().write(true).open(d.join("old")).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(600)).unwrap();
        put("later", "later 1\n");
        File::options().write(true).open(d.join("later")).unwrap().set_modified(SystemTime::now() + Duration::from_secs(600)).unwrap();
        let (v, wrong) = read_dir(d, AGE, SystemTime::now());
        let v: Vec<(&str, f64)> = v.iter().map(|(n, v)| (n.as_str(), *v)).collect();
        assert_eq!(v, [("one", 1.0), ("two", 2.25), ("three", 3.0)]);
        assert_eq!(wrong, ["a line 3: want \"name value\"", "big: over 16 KiB, ignored", "sub: not a regular file, ignored"]);
        assert_eq!(read_dir(&d.join("none"), AGE, SystemTime::now()).1.len(), 1);
    }

    /// A link out of the directory is not followed, and a FIFO nobody
    /// writes to does not hold up the reader.
    #[cfg(unix)]
    #[test]
    fn links_and_fifos_are_refused() {
        let td = TmpDir::new("custom-fifo");
        let d = &td.0;
        std::fs::create_dir_all(d.join("in")).unwrap();
        std::fs::write(d.join("secret"), "secret 1\n").unwrap();
        std::os::unix::fs::symlink(d.join("secret"), d.join("in/link")).unwrap();
        let p = std::ffi::CString::new(d.join("in/fifo").to_str().unwrap()).unwrap();
        // SAFETY: p is a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(p.as_ptr(), 0o600) }, 0);
        std::fs::write(d.join("in/ok"), "ok 1\n").unwrap();
        let (v, wrong) = read_dir(&d.join("in"), AGE, SystemTime::now());
        assert_eq!(v, [("ok".to_string(), 1.0)]);
        assert_eq!(wrong.len(), 2, "{wrong:?}");
    }

    /// The sampling side: a capped set of series, and nothing from a thread
    /// that has not read for a while.
    #[test]
    fn old_readings_and_surplus_names_are_left_out() {
        let mut c = Custom { shared: Arc::default(), thread: std::thread::current(), ids: Vec::new(), full: false };
        let (mut reg, mut s) = (Registry::new(), Sample::new());
        c.sample(&mut reg, &mut s);
        assert_eq!(reg.count(), 0);
        let many: Vec<(String, f64)> = (0..MAX_SERIES + 5).map(|i| (format!("n{i}"), 1.234)).collect();
        // (a monotonic clock near its start has no time that long ago)
        let now = sys::mono_ns();
        *c.shared.last.lock().unwrap() = (now, many);
        c.sample(&mut reg, &mut s);
        assert_eq!((reg.count(), reg.get(0).name.as_str(), s.get(0)), (MAX_SERIES, "x.n0", 123));
        let mut text = String::from("t=1\n\n");
        c.sensor_list(&reg, &s, &mut text);
        let r = bedside_proto::sensors::parse(text.as_bytes()).unwrap();
        assert_eq!((r.readings.len(), r.readings[0].label.as_str(), r.readings[0].number()), (MAX_SERIES, "x.n0", Some(1.23)));
        if let Some(old) = now.checked_sub(HOLD_NS + 1).filter(|t| *t > 0) {
            c.shared.last.lock().unwrap().0 = old;
            s.reset(reg.count(), 2);
            c.sample(&mut reg, &mut s);
            assert_eq!(s.get(0), crate::series::MISSING);
        }
    }
}
