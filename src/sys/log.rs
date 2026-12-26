use super::*;

/// Fast non-cryptographic hasher seeded once per process (DoS-resistant, ~4-6x
/// faster than SipHash on short ASCII metric names and integer pid keys).
#[derive(Clone, Copy)]
pub struct FastBuildHasher(u64);

impl Default for FastBuildHasher {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEED: AtomicU64 = AtomicU64::new(0);
        let mut s = SEED.load(Ordering::Relaxed);
        if s == 0 {
            s = mono_ns() ^ ((std::process::id() as u64) << 32) ^ 0x517c_c1b7_2722_0a95;
            if s == 0 {
                s = 0x517c_c1b7_2722_0a95;
            }
            SEED.store(s, Ordering::Relaxed);
        }
        FastBuildHasher(s)
    }
}

pub struct FastHasher(u64);

pub(super) const FX_K: u64 = 0x517c_c1b7_2722_0a95;

impl FastHasher {
    #[inline]
    pub(super) fn add_word(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(FX_K);
    }
}

impl std::hash::Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            self.add_word(u64::from_ne_bytes(bytes[..8].try_into().unwrap()));
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            self.add_word(u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as u64);
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            self.add_word(u16::from_ne_bytes(bytes[..2].try_into().unwrap()) as u64);
            bytes = &bytes[2..];
        }
        if let Some(&b) = bytes.first() {
            self.add_word(b as u64);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_word(i as u64);
    }
    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.add_word(i as u32 as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }
}

impl std::hash::BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;
    #[inline]
    fn build_hasher(&self) -> FastHasher {
        FastHasher(self.0)
    }
}

/// Prefix for messages on stderr.
pub const PROG: &str = "bedside";

/// A log over this size is moved to `<log>.1`.
pub(super) const LOG_MAX: u64 = 1 << 20;
/// A message repeated within this time is counted, not written again.
pub(super) const LOG_REPEAT_NS: u64 = 60_000_000_000;

/// What the daemon's log keeps between messages.
#[derive(Default)]
pub(super) struct Log {
    /// the file `log_to` writes to
    pub(super) path: Option<std::path::PathBuf>,
    /// whether repeats are collapsed (`log_collapse`)
    pub(super) collapse: bool,
    /// messages of the last minute: text, when written, repeats since
    pub(super) recent: Vec<(String, u64, u64)>,
}

pub(super) static LOG: std::sync::Mutex<Log> = std::sync::Mutex::new(Log { path: None, collapse: false, recent: Vec::new() });

impl Log {
    /// The lines to write for `msg` at `now` (monotonic ns).
    pub(super) fn say(&mut self, msg: String, now: u64) -> Vec<String> {
        if !self.collapse {
            return vec![msg];
        }
        let mut out = self.due(now);
        if let Some(r) = self.recent.iter_mut().find(|r| r.0 == msg) {
            r.2 += 1;
            return out;
        }
        if self.recent.len() >= 16 {
            let (m, _, n) = self.recent.remove(0);
            out.extend((n > 0).then(|| format!("{m} (repeated {n} times)")));
        }
        out.push(msg.clone());
        self.recent.push((msg, now, 0));
        out
    }

    /// The repeats to report: those of messages written a minute ago. One
    /// that goes on repeating is so written once a minute.
    pub(super) fn due(&mut self, now: u64) -> Vec<String> {
        let mut out = Vec::new();
        self.recent.retain_mut(|(m, at, n)| {
            if now.saturating_sub(*at) < LOG_REPEAT_NS {
                return true;
            }
            if *n == 0 {
                return false;
            }
            out.push(format!("{m} (repeated {n} times)"));
            (*at, *n) = (now, 0);
            true
        });
        out
    }
}

pub(super) fn log_write(lines: &[String]) {
    #[cfg(not(test))]
    use std::io::Write;
    let at = log_stamp();
    for l in lines {
        // not eprintln!, which panics when the write fails (a full disk);
        // but it is what a test's captured output takes
        #[cfg(test)]
        eprintln!("{at}{PROG}: {l}");
        #[cfg(not(test))]
        let _ = writeln!(io::stderr(), "{at}{PROG}: {l}");
    }
}

/// Write a message to stderr (`elog!`).
pub fn log(args: std::fmt::Arguments) {
    let msg = args.to_string();
    let mut l = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let lines = l.say(msg, mono_ns());
    log_write(&lines);
}

/// For the daemon: from now on write a message that repeats within a minute
/// once, then how often it came.
pub fn log_collapse() {
    LOG.lock().unwrap_or_else(|e| e.into_inner()).collapse = true;
}

/// For the daemon, now and then: report the repeats that are due, and start
/// a new log file when `log_to`'s has grown too large.
pub fn log_tend() {
    let mut l = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if l.recent.is_empty() {
        return; // nothing written lately
    }
    let lines = l.due(mono_ns());
    log_write(&lines);
    if let Some(p) = l.path.as_ref().filter(|p| fs::metadata(p).is_ok_and(|m| m.len() > LOG_MAX)) {
        let _ = open_log(p);
    }
}

/// Send this process's stderr (and so `elog!`) to `path`, appended. A log
/// over 1 MiB is moved to `path.1` first, so two at most are kept; the
/// daemon checks again as it runs (`log_tend`). Only the user can read it:
/// messages name clients, addresses and paths.
pub fn log_to(path: &Path) -> io::Result<()> {
    let mut l = LOG.lock().unwrap_or_else(|e| e.into_inner());
    open_log(path)?;
    l.path = Some(path.to_path_buf());
    Ok(())
}

pub(super) fn open_log(path: &Path) -> io::Result<()> {
    if fs::metadata(path).is_ok_and(|m| m.len() > LOG_MAX) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = fs::rename(path, old);
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        mkdirp(dir)?;
    }
    let f = private(OpenOptions::new().create(true).append(true)).open(path)?;
    #[cfg(unix)]
    {
        use std::os::fd::{AsRawFd, IntoRawFd};
        // one an earlier bedside made (not a device or a pipe)
        if f.metadata().is_ok_and(|m| m.is_file() && m.mode() & 0o077 != 0) {
            let _ = f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600));
        }
        let fd = f.as_raw_fd();
        if fd != 2 {
            // SAFETY: fd is a valid open fd owned by `f`; dup2 atomically makes fd 2 refer to it.
            // Dropping `f` afterwards closes `fd` (on both success and error), leaving fd 2 open.
            if unsafe { libc::dup2(fd, 2) } < 0 {
                return Err(io::Error::last_os_error());
            }
        } else {
            // `open` already landed on fd 2: keep it open instead of closing it on drop.
            let _ = f.into_raw_fd();
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        static LOG_HANDLE: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);
        let mut prev = LOG_HANDLE.lock().unwrap_or_else(|e| e.into_inner());
        let _stderr = io::stderr().lock();
        // SAFETY: `f` stays alive in `LOG_HANDLE` while it is STD_ERROR_HANDLE.
        // Holding `stderr().lock()` across `SetStdHandle` and `*prev = Some(f)`
        // ensures `CloseHandle(old_h)` cannot race with concurrent `io::stderr()`
        // writes on another thread (lock order `LOG -> LOG_HANDLE -> Stderr`).
        // On failure `f` drops and closes immediately; on success replacing
        // `*prev` closes the previously installed log handle so subsequent
        // rotations can overwrite `<log>.1`.
        if unsafe { crate::win::ffi::SetStdHandle(crate::win::ffi::STD_ERROR_HANDLE, f.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        *prev = Some(f);
    }
    Ok(())
}

pub(super) static LOG_STAMPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Start each message with the local time from here on, when stderr is a log
/// file: a terminal's reader knows when it is, the journal notes it itself.
pub fn stamp_logs() {
    use std::io::IsTerminal;
    LOG_STAMPS.store(!io::stderr().is_terminal() && getenv("JOURNAL_STREAM").is_none(), std::sync::atomic::Ordering::Relaxed);
}

/// What `elog!` puts before a message: "2026-12-16 08:03:00 ", or nothing.
pub fn log_stamp() -> String {
    if LOG_STAMPS.load(std::sync::atomic::Ordering::Relaxed) { stamp_at(&crate::tz::Zone::Local, now()) } else { String::new() }
}

pub(super) fn stamp_at(zone: &crate::tz::Zone, t: i64) -> String {
    let c = zone.civil(t);
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02} ", c.year, c.mon, c.mday, c.hour, c.min, c.sec)
}

#[macro_export]
macro_rules! elog {
    ($($arg:tt)*) => { $crate::sys::log(format_args!($($arg)*)) };
}
