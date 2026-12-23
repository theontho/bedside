//! OS helpers: time, files, atomic writes, local time, durations, sizes.
//! Most of this is std; libc is used for localtime and hostname.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// bedside's version (Cargo.toml), shown by `--version`, the daemon's info
/// answer and the TUI help.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What this binary is: its version and, for a development build (built
/// from a git checkout off the release tag; build.rs, src/buildinfo.rs),
/// the branch, commit or build time it came from. Shown by `--version`,
/// the TUI help and the daemon's info (`build=`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Build {
    pub version: &'static str,
    pub dev: bool,
    /// empty for a release
    pub label: &'static str,
    /// static identity prefix of a development build's bar in the TUI
    /// (`branch - commit`); empty for a release
    pub bar: &'static str,
    /// Unix seconds of the build/commit for the dev bar; None when unknown or release
    pub time: Option<i64>,
}

/// Parse an optional decimal Unix timestamp at compile time.
pub(crate) const fn parse_build_time(s: Option<&str>) -> Option<i64> {
    let Some(s) = s else { return None };
    let b = s.as_bytes();
    if b.is_empty() {
        return None;
    }
    let (neg, digits) = match b[0] {
        b'-' => (true, b.split_at(1).1),
        b'+' => (false, b.split_at(1).1),
        _ => (false, b),
    };
    if digits.is_empty() {
        return None;
    }
    let mut v: i64 = 0;
    let mut i = 0;
    while i < digits.len() {
        let c = digits[i];
        if !c.is_ascii_digit() {
            return None;
        }
        let d = (c - b'0') as i64;
        v = match v.checked_mul(10) {
            Some(x) => match if neg { x.checked_sub(d) } else { x.checked_add(d) } {
                Some(y) => y,
                None => return None,
            },
            None => return None,
        };
        i += 1;
    }
    Some(v)
}

/// This binary's build. option_env: fuzz/ compiles this source without
/// build.rs, as a release.
pub const BUILD: Build = Build {
    version: VERSION,
    dev: matches!(option_env!("BEDSIDE_DEV"), Some(v) if matches!(v.as_bytes(), b"1")),
    label: match option_env!("BEDSIDE_BUILD_LABEL") {
        Some(l) => l,
        None => "",
    },
    bar: match option_env!("BEDSIDE_BUILD_BAR") {
        Some(b) => b,
        None => "",
    },
    time: parse_build_time(option_env!("BEDSIDE_BUILD_TIME")),
};

/// Fit `s` to at most `max_w` terminal cells, ending with `…` when truncated.
pub fn fit_ellipsis(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if crate::textfmt::str_width(s) <= max_w {
        return s.to_string();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = crate::textfmt::char_width(ch);
        if w + cw > max_w - 1 {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

impl Build {
    /// The marker after a development build's version.
    pub const DEV_MARK: &'static str = "dev";

    /// `0.3.0`, or `0.3.0dev` for a development build.
    pub fn version_text(&self) -> String {
        if self.dev { format!("{}{}", self.version, Self::DEV_MARK) } else { self.version.to_string() }
    }

    /// The label under the version: a development build's branch, commit
    /// or build time; None for a release.
    pub fn label(&self) -> Option<&'static str> {
        (self.dev && !self.label.is_empty()).then_some(self.label)
    }

    /// The static identity prefix of the bar (`branch - commit`), skipping
    /// `label` when it is just the UTC fallback of `self.time`.
    fn bar_head(&self) -> Option<&'static str> {
        if !self.bar.is_empty() {
            return Some(self.bar);
        }
        if self.label.is_empty() {
            return None;
        }
        if let Some(t) = self.time {
            let c = crate::tz::Zone::Utc.civil(t);
            let utc = format!("{:04}-{:02}-{:02} {:02}:{:02} UTC", c.year, c.mon, c.mday, c.hour, c.min);
            if self.label == utc {
                return None;
            }
        }
        Some(self.label)
    }

    /// The zone used for the local dev bar (`--tz`, defaulting to this machine's zone).
    fn bar_zone() -> crate::tz::Zone {
        match crate::tz::view() {
            crate::tz::View::Zone(z) => z,
            crate::tz::View::Host => crate::tz::Zone::Local,
        }
    }

    /// The TUI's top bar of a development build at `now_s` in `zone`,
    /// formatted without width clipping; None for a release.
    #[cfg(test)]
    pub fn bar_at(&self, zone: &crate::tz::Zone, now_s: i64) -> Option<String> {
        self.bar_fit(zone, now_s, usize::MAX)
    }

    /// The TUI's top bar of a development build at `now_s` in `zone`, fit to
    /// at most `max_w` characters without overflowing; None for a release.
    pub fn bar_fit(&self, zone: &crate::tz::Zone, now_s: i64, max_w: usize) -> Option<String> {
        if !self.dev {
            return None;
        }
        if max_w == 0 {
            return Some(String::new());
        }
        let head = self.bar_head();
        let Some(t) = self.time else {
            return Some(fit_ellipsis(head.unwrap_or(Self::DEV_MARK), max_w));
        };
        let tm = zone.civil(t);
        let dt = format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.year, tm.mon, tm.mday, tm.hour, tm.min);
        let hm = format!("{:02}:{:02}", tm.hour, tm.min);
        let age = format!("{} ago", crate::textfmt::span(now_s.saturating_sub(t)));
        let age_cells = crate::textfmt::str_width(&age);
        if let Some(h) = head {
            for cand in [format!("{h} · {dt} ({age})"), format!("{h} · {hm} ({age})"), format!("{h} · {age}")] {
                if crate::textfmt::str_width(&cand) <= max_w {
                    return Some(cand);
                }
            }
            if max_w >= age_cells + 5 {
                let h_fit = fit_ellipsis(h, max_w - age_cells - 3);
                return Some(format!("{h_fit} · {age}"));
            }
        } else {
            for cand in [format!("{dt} ({age})"), format!("{hm} ({age})")] {
                if crate::textfmt::str_width(&cand) <= max_w {
                    return Some(cand);
                }
            }
        }
        Some(fit_ellipsis(&age, max_w))
    }

    /// The TUI's top bar of a development build in the active timezone, fit
    /// to `max_w` characters; None for a release.
    pub fn bar_for(&self, max_w: usize) -> Option<String> {
        self.bar_fit(&Self::bar_zone(), now(), max_w)
    }

    /// The daemon's `build` info value: `dev LABEL` for a development
    /// build, None (no key) for a release.
    pub fn info_value(&self) -> Option<String> {
        self.dev.then(|| self.label().map_or_else(|| Self::DEV_MARK.to_string(), |l| format!("{} {l}", Self::DEV_MARK)))
    }

    /// `bedside --version`: `bedside 0.3.0` with the features left out;
    /// a development build says `0.3.0dev` (the `dev` in colour when
    /// `color`) and its label on the next line.
    pub fn version_lines(&self, missing: &str, color: bool) -> String {
        let mut s = format!("bedside {}", self.version);
        if self.dev {
            if color {
                s += &format!("\x1b[1;35m{}\x1b[0m", Self::DEV_MARK);
            } else {
                s += Self::DEV_MARK;
            }
        }
        if !missing.is_empty() {
            s += &format!(" (without {missing})");
        }
        s.push('\n');
        if let Some(l) = self.label() {
            s += l;
            s.push('\n');
        }
        s
    }
}

pub const IS_LINUX: bool = cfg!(target_os = "linux");
pub const IS_MACOS: bool = cfg!(target_os = "macos");
pub const IS_WINDOWS: bool = cfg!(windows);

// ---------------------------------------------------------------- sockets and poll
// One set of names for both families, from bedside-client's transport
// (shared by the daemon and every client). The local connection to the
// daemon is a Unix socket on Unix and a named pipe on Windows; the loops
// wait with poll(2), or WSAPoll on Windows.
pub use bedside_client::transport::{AsRawFd, LocalListener, LocalStream, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, PollFd, RawFd, is_socket_path, pollfd};

/// poll(2) / WSAPoll over `fds` for up to `timeout_ms` (-1 = forever); the
/// number ready, or < 0 on error.
pub fn poll(fds: &mut [PollFd], timeout_ms: i32) -> i32 {
    let t = u64::try_from(timeout_ms).ok().map(std::time::Duration::from_millis);
    bedside_client::transport::poll(fds, t)
}

// ---------------------------------------------------------------- file metadata
// The Unix extension traits, and on Windows the same methods from what
// Windows keeps: times from the last-write and creation FILETIMEs, the
// creation time standing in for the inode (a replaced log is a new file),
// no owners or mode bits (files under the profile are private by ACL).

#[cfg(unix)]
pub use std::os::unix::fs::{FileExt, MetadataExt};

#[cfg(windows)]
pub trait MetadataExt {
    fn ino(&self) -> u64;
    fn mtime(&self) -> i64;
    fn mtime_nsec(&self) -> i64;
    fn ctime(&self) -> i64;
    fn ctime_nsec(&self) -> i64;
    fn size(&self) -> u64;
}

#[cfg(windows)]
impl MetadataExt for fs::Metadata {
    fn ino(&self) -> u64 {
        std::os::windows::fs::MetadataExt::creation_time(self)
    }
    fn mtime(&self) -> i64 {
        crate::win::filetime_unix(std::os::windows::fs::MetadataExt::last_write_time(self))
    }
    fn mtime_nsec(&self) -> i64 {
        (std::os::windows::fs::MetadataExt::last_write_time(self) % 10_000_000) as i64 * 100
    }
    fn ctime(&self) -> i64 {
        self.mtime()
    }
    fn ctime_nsec(&self) -> i64 {
        self.mtime_nsec()
    }
    fn size(&self) -> u64 {
        self.len()
    }
}

/// pread-style reads (Windows: seek_read, which also moves the file
/// position; every caller reads by offset only).
#[cfg(windows)]
pub trait FileExt {
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<usize>;
}

#[cfg(windows)]
impl FileExt for File {
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(self, buf, off)
    }
}

/// The real user id (0 on Windows, which has none).
pub fn uid() -> u32 {
    #[cfg(unix)]
    // SAFETY: getuid has no arguments and cannot fail.
    return unsafe { libc::getuid() };
    #[cfg(windows)]
    return 0;
}

/// Owner-only permissions for a new file (Unix 0600; on Windows files under
/// the user's profile are private by inheritance).
pub fn private(o: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    o.mode(0o600);
    o
}

/// Unix seconds (wall clock).
pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) + test_skew()
}

/// Unix nanoseconds (wall clock).
pub fn now_ns() -> i128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0) + test_skew() as i128 * 1_000_000_000
}

/// Tests only: BEDSIDE_TEST_SKEW_DAYS=N moves the wall clock N days ahead,
/// to catch tests that only pass near the date they were written.
#[cfg(test)]
fn test_skew() -> i64 {
    static SKEW: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *SKEW.get_or_init(|| std::env::var("BEDSIDE_TEST_SKEW_DAYS").ok().and_then(|d| d.parse::<i64>().ok()).unwrap_or(0) * 86400)
}

#[cfg(not(test))]
fn test_skew() -> i64 {
    0
}

/// CLOCK_MONOTONIC in nanoseconds (time since boot, as in bedside): large from
/// the first call, so "last run at 0" means "due now" for periodic work.
#[cfg(windows)]
pub fn mono_ns() -> u64 {
    crate::win::mono_ns()
}

#[cfg(unix)]
fn clock_ns(clock: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid out-pointer; the clocks used here always exist.
    unsafe { libc::clock_gettime(clock, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(unix)]
pub fn mono_ns() -> u64 {
    clock_ns(libc::CLOCK_MONOTONIC)
}

/// Monotonic time excluding suspend, for measuring output stalls.
pub fn awake_ns() -> u64 {
    #[cfg(target_os = "macos")]
    return clock_ns(libc::CLOCK_UPTIME_RAW);
    #[cfg(windows)]
    return crate::win::awake_ns();
    #[cfg(not(any(target_os = "macos", windows)))]
    mono_ns()
}

/// How long the machine has been suspended since it booted, in nanoseconds:
/// a clock that goes on in suspend less one that stops.
pub fn asleep_ns() -> u64 {
    #[cfg(target_os = "macos")]
    return clock_ns(libc::CLOCK_MONOTONIC_RAW).saturating_sub(clock_ns(libc::CLOCK_UPTIME_RAW));
    #[cfg(target_os = "linux")]
    return clock_ns(libc::CLOCK_BOOTTIME).saturating_sub(clock_ns(libc::CLOCK_MONOTONIC));
    #[cfg(windows)]
    return crate::win::asleep_ns();
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    0
}

/// Advise the platform allocator to return freed heap pages to the OS after
/// releasing a large batch of cached buffers.
#[cfg_attr(not(feature = "storage"), allow(dead_code))]
pub fn release_heap() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: libc::size_t) -> libc::size_t;
        }
        // SAFETY: NULL zone examines all zones; goal 0 requests maximal release.
        unsafe {
            malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        // SAFETY: pad 0 trims all freeable pages from glibc arenas.
        unsafe {
            malloc_trim(0);
        }
    }
}

/// CPU time of the calling thread in ns (for per-phase profiles).
#[cfg(all(unix, any(target_os = "macos", test)))]
pub fn thread_cpu_ns() -> u64 {
    clock_ns(libc::CLOCK_THREAD_CPUTIME_ID)
}

/// Read a whole file, failing if it exceeds `max` bytes.
pub fn read_file(path: impl AsRef<Path>, max: usize) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let mut v = Vec::new();
    let n = (&mut f).take(max as u64 + 1).read_to_end(&mut v)?;
    if n > max {
        return Err(io::Error::other("file too large"));
    }
    Ok(v)
}

/// Read a small sysfs-style file, trimmed. None on any error.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn read_small(path: impl AsRef<Path>) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 256];
    let n = f.read(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).trim().to_string())
}

/// pread from offset 0 until EOF or `buf` is full.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn pread_all<'a>(f: &File, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let mut n = 0;
    while n < buf.len() {
        match f.read_at(&mut buf[n..], n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(&buf[..n])
}

/// Single-shot pread at offset 0, for small sysfs, procfs and cgroupfs
/// files (< buf.len()): they arrive whole in one call, without a second
/// pread just to observe EOF.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn pread_one<'a>(f: &File, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    loop {
        match f.read_at(buf, 0) {
            Ok(k) => return Some(&buf[..k]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

// ---------------------------------------------------------------- process directory

/// The numeric entries of a process directory (/proc, or a fake root in
/// tests): one opendir, closed when dropped, yielding each pid with its
/// name bytes (for openat relative to `fd()`). Entries that are not all
/// digits or do not fit an i32 are skipped.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // Linux walkers; tests everywhere
pub struct ProcDir {
    dir: std::ptr::NonNull<libc::DIR>,
}

/// One process entry of a `ProcDir`.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy)]
pub struct ProcEntry {
    pub pid: i32,
    name: [u8; 10],
    len: u8,
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl ProcEntry {
    /// The entry's name: the pid in decimal, as the directory lists it.
    pub fn name(&self) -> &[u8] {
        &self.name[..self.len as usize]
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl ProcDir {
    pub fn open(path: &std::ffi::CStr) -> Option<ProcDir> {
        // SAFETY: path is NUL-terminated.
        let dir = unsafe { libc::opendir(path.as_ptr()) };
        std::ptr::NonNull::new(dir).map(|dir| ProcDir { dir })
    }

    #[cfg(test)]
    pub fn fd(&self) -> Option<RawFd> {
        // SAFETY: dir is a live DIR* until drop.
        let fd = unsafe { libc::dirfd(self.dir.as_ptr()) };
        (fd >= 0).then_some(fd)
    }
}

#[cfg(unix)]
impl Iterator for ProcDir {
    type Item = ProcEntry;

    fn next(&mut self) -> Option<ProcEntry> {
        loop {
            // SAFETY: dir is a live DIR* until drop; readdir returns NULL
            // at the end, and the entry stays valid until the next call.
            let ent = unsafe { libc::readdir(self.dir.as_ptr()) };
            if ent.is_null() {
                return None;
            }
            // SAFETY: d_name is NUL-terminated inside the dirent.
            let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
            if let Some(e) = proc_entry(name) {
                return Some(e);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ProcDir {
    fn drop(&mut self) {
        // SAFETY: dir came from opendir and is closed only here.
        unsafe { libc::closedir(self.dir.as_ptr()) };
    }
}

/// A directory entry name as a pid: all digits, fitting an i32.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn proc_entry(name: &[u8]) -> Option<ProcEntry> {
    if name.is_empty() || name.len() > 10 || !name.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let v = name.iter().fold(0u64, |v, &c| v * 10 + u64::from(c - b'0'));
    let pid = i32::try_from(v).ok()?;
    let mut e = ProcEntry { pid, name: [0; 10], len: name.len() as u8 };
    e.name[..name.len()].copy_from_slice(name);
    Some(e)
}

/// Tests: whether `fd` is open on the file with this (dev, ino); false
/// once it is closed (or reused for another file by a parallel test).
#[cfg(all(test, unix))]
pub(crate) fn fd_is(fd: RawFd, id: (u64, u64)) -> bool {
    // SAFETY: st is a valid out-pointer; a closed fd fails with EBADF.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut st) }) == 0 && (st.st_dev as u64, st.st_ino as u64) == id
}

pub fn mkdirp(path: impl AsRef<Path>) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(path)
}

#[cfg(test)]
thread_local! {
    static NO_FLUSH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tests only: fsync() on this thread does nothing while the guard lives,
/// for tests that write many files and do not test durability (a full
/// flush takes ~10 ms on macOS).
#[cfg(test)]
#[must_use]
pub fn test_no_flush() -> NoFlush {
    NO_FLUSH.with(|f| f.set(true));
    NoFlush
}

#[cfg(test)]
pub struct NoFlush;

#[cfg(test)]
impl Drop for NoFlush {
    fn drop(&mut self) {
        NO_FLUSH.with(|f| f.set(false));
    }
}

#[cfg(test)]
fn no_flush() -> bool {
    NO_FLUSH.with(|f| f.get())
}

/// The fuzz targets (`--cfg fuzzing`) write files for every input and test
/// no durability: a flush per input would make them crawl.
#[cfg(all(fuzzing, not(test)))]
fn no_flush() -> bool {
    true
}

#[cfg(not(any(test, fuzzing)))]
fn no_flush() -> bool {
    false
}

/// Make a file's data and metadata durable, like fsync. On macOS fsync()
/// only hands the data to the drive, which may keep it in its write cache;
/// F_FULLFSYNC also flushes that cache. It falls back to fsync() where the
/// file system does not support it.
#[cfg(windows)]
pub fn fsync(f: &File) -> io::Result<()> {
    if no_flush() {
        return Ok(());
    }
    f.sync_all()
}

#[cfg(unix)]
pub fn fsync(f: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if no_flush() {
        return Ok(());
    }
    let fd = f.as_raw_fd();
    #[cfg(target_os = "macos")]
    if unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) } == 0 {
        return Ok(());
    }
    if unsafe { libc::fsync(fd) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Order a file's writes before later ones, for a log that tolerates losing
/// its tail: on macOS F_BARRIERFSYNC, a write barrier that does not flush
/// the drive's whole cache as F_FULLFSYNC does (each one costs every app on
/// the machine a cache flush); on Linux `fdatasync` (avoids flushing inode
/// metadata like mtime on every append). Elsewhere, and where the file system
/// does not support it, the same as `fsync`.
#[cfg(target_os = "macos")]
pub fn fsync_barrier(f: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if no_flush() {
        return Ok(());
    }
    let fd = f.as_raw_fd();
    if unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) } == 0 {
        return Ok(());
    }
    if unsafe { libc::fsync(fd) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
pub fn fsync_barrier(f: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if no_flush() {
        return Ok(());
    }
    // SAFETY: f owns a valid open file descriptor.
    if unsafe { libc::fdatasync(f.as_raw_fd()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn fsync_barrier(f: &File) -> io::Result<()> {
    fsync(f)
}

pub fn fsync_dir(dir: impl AsRef<Path>) {
    // Windows cannot open a directory as a file (and NTFS journals renames)
    #[cfg(windows)]
    let _ = dir;
    #[cfg(unix)]
    if let Ok(f) = File::open(dir) {
        let _ = fsync(&f);
    }
}

/// Write `data` to dir/name atomically: temp file, fsync, rename, fsync dir.
/// The temp name is fixed, so one left by a crash is written over: for
/// files of one writer (the store's). [`replace_file`] is for the others.
pub fn write_atomic(dir: impl AsRef<Path>, name: &str, data: &[u8]) -> io::Result<()> {
    let dir = dir.as_ref();
    let tmp = dir.join(format!(".tmp-{name}"));
    let f = private(OpenOptions::new().write(true).create(true).truncate(true)).open(&tmp);
    write_renamed(f, &tmp, &dir.join(name), data)
}

/// The second half of an atomic write: `data` into the open temp file `f`
/// (at `tmp`), then the rename to `dst`. The temp file goes on any error.
fn write_renamed(f: io::Result<File>, tmp: &Path, dst: &Path, data: &[u8]) -> io::Result<()> {
    let res = f.and_then(|mut f| {
        f.write_all(data)?;
        fsync(&f)?;
        drop(f);
        fs::rename(tmp, dst)
    });
    if let Err(e) = res {
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    if let Some(dir) = dst.parent() {
        fsync_dir(dir);
    }
    Ok(())
}

/// Write `data` over a file that people and several processes write (the
/// config file), atomically: a symlink stays and its target is written, the
/// file keeps its mode and, where this user may set it, its owner, and the
/// temp name is this call's own. A new file is 0600; missing parent
/// directories are made.
pub fn replace_file(path: &Path, data: &[u8]) -> io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dst = resolve_links(path)?;
    let dir = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    mkdirp(dir)?;
    let name = dst.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file name"))?;
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp-{}-{}-{seq}", name.to_string_lossy(), std::process::id()));
    let old = fs::metadata(&dst).ok();
    // a leftover of an earlier process with this pid
    let _ = fs::remove_file(&tmp);
    let f = private(OpenOptions::new().write(true).create_new(true)).open(&tmp)?;
    #[cfg(unix)]
    let f = match &old {
        Some(m) => {
            use std::os::unix::fs::MetadataExt;
            // the owner first: changing it can clear mode bits
            let _ = std::os::unix::fs::fchown(&f, Some(m.uid()), Some(m.gid()));
            f.set_permissions(m.permissions()).map(|()| f)
        }
        None => Ok(f),
    };
    #[cfg(not(unix))]
    let f = {
        let _ = old;
        Ok(f)
    };
    write_renamed(f, &tmp, &dst, data)
}

/// `path` with the symlinks of its last part followed, also to a target
/// that does not exist (yet).
fn resolve_links(path: &Path) -> io::Result<PathBuf> {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        match fs::read_link(&p) {
            // a relative target is relative to the link's directory
            Ok(to) => p = p.parent().unwrap_or_else(|| Path::new("")).join(to),
            Err(_) => return Ok(p),
        }
    }
    Err(io::Error::other(format!("{}: too many symbolic links", path.display())))
}

/// Open for append (create, 0600).
pub fn open_append(path: impl AsRef<Path>) -> io::Result<File> {
    private(OpenOptions::new().append(true).create(true)).open(path)
}

pub fn file_size(path: impl AsRef<Path>) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

/// The filesystem holding `path` (which must exist): its mount point, its
/// size and the bytes free to this user. The mount point is the last
/// parent on the same device (Unix) or the drive (Windows).
#[cfg(unix)]
pub fn fs_space(path: &Path) -> Option<(String, u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let p = fs::canonicalize(path).ok()?;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs is plain old data the call fills; c is NUL-terminated.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    // field widths differ between Linux and macOS
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    let (frsize, blocks, avail) = (st.f_frsize as u64, st.f_blocks as u64, st.f_bavail as u64);
    let dev = fs::metadata(&p).ok()?.dev();
    let mut mount = p.as_path();
    while let Some(up) = mount.parent() {
        if fs::metadata(up).map(|m| m.dev()).ok() != Some(dev) {
            break;
        }
        mount = up;
    }
    Some((mount.to_string_lossy().into_owned(), frsize.saturating_mul(blocks), frsize.saturating_mul(avail)))
}

/// The filesystem holding `path` (Windows): its drive, size and the bytes
/// free to this user.
#[cfg(windows)]
pub fn fs_space(path: &Path) -> Option<(String, u64, u64)> {
    let w = crate::win::wide(path.as_os_str());
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: w is NUL-terminated; three out-pointers to u64s.
    if unsafe { crate::win::ffi::GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return None;
    }
    let s = path.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let drive = if s.len() >= 2 && s.as_bytes()[1] == b':' { format!("{}\\", &s[..2]) } else { s.to_string() };
    Some((drive, total, avail))
}

/// Directory entry names (skips unreadable entries); empty when missing.
pub fn list_dir(path: impl AsRef<Path>) -> Vec<String> {
    match fs::read_dir(path) {
        Ok(rd) => rd.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).collect(),
        Err(_) => Vec::new(),
    }
}

#[cfg(windows)]
pub fn hostname() -> String {
    crate::win::hostname()
}

#[cfg(windows)]
pub fn ipv4_addrs() -> Vec<(String, String)> {
    crate::win::ipv4_addrs()
}

#[cfg(unix)]
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for buf.len() bytes.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if r != 0 {
        return "localhost".into();
    }
    let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let s = String::from_utf8_lossy(&buf[..n]).to_string();
    match s.find('.') {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}

/// Call `f` with the interface name and the address (network order) of
/// every IPv4 address of this machine's interfaces, in getifaddrs order.
#[cfg(unix)]
pub fn for_each_ipv4(mut f: impl FnMut(&std::ffi::CStr, [u8; 4])) {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return;
    }
    let mut it = head;
    while !it.is_null() {
        // SAFETY: `it` is a node of the list returned by getifaddrs.
        let ifa = unsafe { &*it };
        it = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
            continue;
        }
        // SAFETY: ifa_addr points to a sockaddr; for AF_INET it is a sockaddr_in.
        let sa = unsafe { &*ifa.ifa_addr };
        if sa.sa_family as i32 != libc::AF_INET {
            continue;
        }
        let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        // SAFETY: ifa_name is a NUL-terminated C string.
        f(unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }, sin.sin_addr.s_addr.to_ne_bytes());
    }
    // SAFETY: head came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(head) };
}

/// Every IPv4 address of this machine's interfaces as (interface, dotted text),
/// in getifaddrs order.
#[cfg(unix)]
pub fn ipv4_addrs() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for_each_ipv4(|name, a| out.push((name.to_string_lossy().into_owned(), format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]))));
    out
}

/// The address of interface `name` (Windows: its index) in `ipv4_addrs()`
/// (the first one).
pub fn ipv4_in<'a>(addrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    addrs.iter().find(|(n, _)| n == name).map(|(_, a)| a.as_str())
}

/// Resolve `name` in the dlopen handle `lib` as a function pointer of type `F`.
///
/// # Safety
/// `lib` is a live dlopen handle and `F` the `extern "C"` fn pointer type of
/// the symbol's real signature.
#[cfg(unix)]
pub unsafe fn dlsym<F: Copy>(lib: *mut libc::c_void, name: &std::ffi::CStr) -> Option<F> {
    assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*mut libc::c_void>());
    // SAFETY: lib is a live dlopen handle.
    let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
    // SAFETY: the caller guarantees F is the symbol's fn pointer type; sizes match.
    (!p.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut libc::c_void, F>(&p) })
}

/// Resolve `name` in the loaded DLL `lib` as a function pointer of type `F`.
///
/// # Safety
/// `lib` is a live module handle from `LoadLibrary*` and `F` is the function
/// pointer type matching the exported symbol's ABI and signature.
#[cfg(windows)]
pub unsafe fn dlsym<F: Copy>(lib: *mut std::ffi::c_void, name: &std::ffi::CStr) -> Option<F> {
    assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*mut std::ffi::c_void>());
    // SAFETY: lib is a live HMODULE and name is NUL-terminated.
    let p = unsafe { crate::win::ffi::GetProcAddress(lib, name.as_ptr()) };
    // SAFETY: the caller guarantees F is the symbol's fn pointer type; sizes match.
    (!p.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut std::ffi::c_void, F>(&p) })
}

/// True when `addr` ("host:port" or "host"; IPv6 in brackets, or bare
/// without a port) names this machine: localhost, a loopback address, or an
/// address of one of its interfaces (e.g. its tailnet IP).
pub fn is_local_addr(addr: &str) -> bool {
    use std::net::{IpAddr, UdpSocket};
    let (host, _) = crate::proto::split_host_port(addr, 0);
    if host.eq_ignore_ascii_case("localhost") || host.starts_with("127.") {
        return true;
    }
    match host.parse::<IpAddr>().map(|ip| ip.to_canonical()) {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ipv4_addrs().iter().any(|(_, a)| *a == ip.to_string()),
        // only an address of this machine can be bound to
        Ok(IpAddr::V6(ip)) => !ip.is_multicast() && (ip.is_loopback() || ip.is_unspecified() || UdpSocket::bind((ip, 0)).is_ok()),
        Err(_) => false,
    }
}

pub fn getenv(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

pub fn home() -> String {
    #[cfg(windows)]
    if let Some(h) = getenv("USERPROFILE") {
        return h;
    }
    getenv("HOME").unwrap_or_else(|| if IS_WINDOWS { std::env::temp_dir().to_string_lossy().into_owned() } else { "/tmp".into() })
}

// ---------------------------------------------------------------- local time

#[derive(Clone, Copy, Debug, Default)]
pub struct Tm {
    pub year: i32,
    pub mon: u32,
    pub mday: u32,
    pub hour: u32,
    pub min: u32,
    pub sec: u32,
}

pub use bedside_proto::{SANE_TIME, sane_time};

/// The longest prefix of `s` of at most `max` bytes that does not end in the
/// middle of a UTF-8 sequence.
pub fn utf8_prefix(s: &[u8], max: usize) -> &[u8] {
    if s.len() <= max {
        return s;
    }
    let mut n = max;
    while n > 0 && s[n] & 0xC0 == 0x80 {
        n -= 1;
    }
    &s[..n]
}

/// The longest prefix of `s` of at most `max` bytes on a char boundary.
pub fn str_prefix(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut n = max;
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

/// The first `n` chars of `s` (labels cut to a column width).
pub fn ucut(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

pub fn local_tm(t: i64) -> Tm {
    // years 0..9999 only: times can come from another host or from disk
    let tt = t.clamp(-62_167_219_200 + 86400, 253_402_300_799 - 86400) as libc::time_t;
    // SAFETY: zeroed tm is a valid value; localtime_r only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    #[cfg(unix)]
    unsafe {
        libc::localtime_r(&tt, &mut tm)
    };
    #[cfg(windows)]
    unsafe {
        libc::localtime_s(&mut tm, &tt)
    };
    Tm { year: tm.tm_year + 1900, mon: (tm.tm_mon + 1) as u32, mday: tm.tm_mday as u32, hour: tm.tm_hour as u32, min: tm.tm_min as u32, sec: tm.tm_sec as u32 }
}

/// "2026-12-06 14:05" in local time.
pub fn fmt_local(t: i64) -> String {
    let tm = local_tm(t);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.year, tm.mon, tm.mday, tm.hour, tm.min)
}

/// Parse a duration like 30s, 15m, 12h, 7d, 2w, 3mo, 1y -> seconds.
pub fn parse_duration(s: &str) -> Option<i64> {
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let n: i64 = s[..digits].parse().ok()?;
    let mult = match &s[digits..] {
        "" | "s" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 7 * 86400,
        "mo" => 30 * 86400,
        "y" => 365 * 86400,
        _ => return None,
    };
    n.checked_mul(mult)
}

/// Parse a time that is the same in every zone: a duration back from now, or
/// epoch seconds. (Dates are read in a zone: `tz::Zone::parse_local`.)
pub fn parse_time(s: &str, now_s: i64) -> Option<i64> {
    let d = parse_duration(s)?;
    if d > 1_000_000_000 && s.bytes().all(|b| b.is_ascii_digit()) {
        return Some(d);
    }
    Some(now_s.saturating_sub(d))
}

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

const FX_K: u64 = 0x517c_c1b7_2722_0a95;

impl FastHasher {
    #[inline]
    fn add_word(&mut self, w: u64) {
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
const LOG_MAX: u64 = 1 << 20;
/// A message repeated within this time is counted, not written again.
const LOG_REPEAT_NS: u64 = 60_000_000_000;

/// What the daemon's log keeps between messages.
#[derive(Default)]
struct Log {
    /// the file `log_to` writes to
    path: Option<std::path::PathBuf>,
    /// whether repeats are collapsed (`log_collapse`)
    collapse: bool,
    /// messages of the last minute: text, when written, repeats since
    recent: Vec<(String, u64, u64)>,
}

static LOG: std::sync::Mutex<Log> = std::sync::Mutex::new(Log { path: None, collapse: false, recent: Vec::new() });

impl Log {
    /// The lines to write for `msg` at `now` (monotonic ns).
    fn say(&mut self, msg: String, now: u64) -> Vec<String> {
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
    fn due(&mut self, now: u64) -> Vec<String> {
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

fn log_write(lines: &[String]) {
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
    open_log(path)?;
    LOG.lock().unwrap_or_else(|e| e.into_inner()).path = Some(path.to_path_buf());
    Ok(())
}

fn open_log(path: &Path) -> io::Result<()> {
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
        use std::os::fd::IntoRawFd;
        // one an earlier bedside made (not a device or a pipe)
        if f.metadata().is_ok_and(|m| m.is_file() && m.mode() & 0o077 != 0) {
            let _ = f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600));
        }
        // SAFETY: fd is ours; dup2 makes it fd 2 (the original is closed).
        let fd = f.into_raw_fd();
        if unsafe { libc::dup2(fd, 2) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd 2 now refers to the file too.
        unsafe { libc::close(fd) };
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        // SAFETY: the handle is ours from here on (std reads it anew for
        // every write to stderr).
        if unsafe { crate::win::ffi::SetStdHandle(crate::win::ffi::STD_ERROR_HANDLE, f.into_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

static LOG_STAMPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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

fn stamp_at(zone: &crate::tz::Zone, t: i64) -> String {
    let c = zone.civil(t);
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02} ", c.year, c.mon, c.mday, c.hour, c.min, c.sec)
}

#[macro_export]
macro_rules! elog {
    ($($arg:tt)*) => { $crate::sys::log(format_args!($($arg)*)) };
}

/// (user+system CPU microseconds, max RSS KiB) of this process.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
pub fn rusage() -> (i64, i64) {
    // SAFETY: getrusage fills a zeroed rusage.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let us = (ru.ru_utime.tv_sec + ru.ru_stime.tv_sec) as i64 * 1_000_000 + (ru.ru_utime.tv_usec + ru.ru_stime.tv_usec) as i64;
    let rss = if cfg!(target_os = "macos") { ru.ru_maxrss as i64 / 1024 } else { ru.ru_maxrss as i64 };
    (us, rss)
}

#[cfg(windows)]
pub fn rusage() -> (i64, i64) {
    crate::win::rusage()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_addresses_of_both_families() {
        for a in ["localhost:7777", "LOCALHOST", "127.0.0.1:7777", "127.9.9.9", "[::1]:7777", "::1", "[::ffff:127.0.0.1]:1", "[::]:7777"] {
            assert!(is_local_addr(a), "{a}");
        }
        for a in ["nas:7777", "192.0.2.1:7777", "[2001:db8::1]:7777", "2001:db8::1", "[ff02::1]:7777", "[::ffff:192.0.2.1]:1", ""] {
            assert!(!is_local_addr(a), "{a}");
        }
        for (_, a) in ipv4_addrs() {
            assert!(is_local_addr(&format!("{a}:7777")), "{a}");
        }
    }

    #[test]
    fn hardening_helpers() {
        assert!(sane_time(0) && sane_time((1 << 62) - 1) && !sane_time(1 << 62) && !sane_time(i64::MIN));
        assert_eq!(utf8_prefix(b"ab", 5), b"ab");
        assert_eq!(utf8_prefix("a\u{e9}".as_bytes(), 2), b"a");
        assert_eq!(utf8_prefix("a\u{e9}b".as_bytes(), 3), "a\u{e9}".as_bytes());
        assert_eq!(utf8_prefix("\u{20ac}".as_bytes(), 2), b"");
        assert_eq!(str_prefix("a\u{e9}", 2), "a");
        assert_eq!(ucut("\u{20ac}\u{20ac}\u{20ac}", 2), "\u{20ac}\u{20ac}");
        assert_eq!(ucut("ab", 9), "ab");
        for t in [i64::MIN, -1_000_000_000_000_000, 0, i64::MAX] {
            let tm = local_tm(t);
            assert!((0..=9999).contains(&tm.year), "{t}: {}", tm.year);
        }
        assert_eq!(parse_duration("999999999999999999y"), None);
    }

    #[test]
    fn appended_and_atomic_files_can_be_synced() {
        let d = std::env::temp_dir().join(format!("bedside-sync-{}", std::process::id()));
        mkdirp(&d).unwrap();
        let mut f = open_append(d.join("a")).unwrap();
        f.write_all(b"x").unwrap();
        fsync(&f).unwrap();
        drop(f);
        write_atomic(&d, "b", b"y").unwrap();
        write_atomic(&d, "b", b"z").unwrap();
        assert_eq!(fs::read(d.join("b")).unwrap(), b"z");
        // a rename that fails leaves no temp file
        mkdirp(d.join("c/full")).unwrap();
        assert!(write_atomic(&d, "c", b"x").is_err());
        assert!(!d.join(".tmp-c").exists());
        let _ = fs::remove_dir_all(&d);
    }

    /// `replace_file` writes through symlinks (dangling ones too), keeps
    /// the mode and leaves nothing beside the file.
    #[cfg(unix)]
    #[test]
    fn replacing_a_file_keeps_its_link_and_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = crate::store::TmpDir::new("replace-file");
        let d = &tmp.0;
        mkdirp(d.join("dots")).unwrap();
        fs::write(d.join("dots/real"), b"old").unwrap();
        fs::set_permissions(d.join("dots/real"), fs::Permissions::from_mode(0o640)).unwrap();
        symlink("dots/real", d.join("link")).unwrap();
        replace_file(&d.join("link"), b"new").unwrap();
        assert!(fs::symlink_metadata(d.join("link")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(d.join("dots/real")).unwrap(), b"new");
        assert_eq!(fs::metadata(d.join("dots/real")).unwrap().permissions().mode() & 0o777, 0o640);
        // a link to a file that is not there yet, in a directory that is not
        symlink("later/real", d.join("dangling")).unwrap();
        replace_file(&d.join("dangling"), b"x").unwrap();
        assert_eq!(fs::read(d.join("later/real")).unwrap(), b"x");
        assert_eq!(fs::metadata(d.join("later/real")).unwrap().permissions().mode() & 0o777, 0o600);
        symlink("loop", d.join("loop")).unwrap();
        assert!(replace_file(&d.join("loop"), b"x").is_err());
        // a failed rename cleans up
        mkdirp(d.join("dir/full")).unwrap();
        assert!(replace_file(&d.join("dir"), b"x").is_err());
        // two writers at once: one of the two texts, whole
        std::thread::scope(|s| {
            for b in *b"ab" {
                let p = d.join("link");
                s.spawn(move || (0..20).for_each(|_| replace_file(&p, &[b; 4096]).unwrap()));
            }
        });
        let got = fs::read(d.join("link")).unwrap();
        assert!(got.len() == 4096 && got.iter().all(|&b| b == got[0]));
        for dir in [d.clone(), d.join("dots"), d.join("later")] {
            assert!(!fs::read_dir(&dir).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".tmp-")), "{}", dir.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn proc_dir_yields_numeric_entries_and_closes_on_drop() {
        let d = std::env::temp_dir().join(format!("bedside-procdir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for n in ["1", "42", "2147483647", "self", "12a", "a12", "2147483648", "99999999999", "0x1f"] {
            mkdirp(d.join(n)).unwrap();
        }
        File::create(d.join("777")).unwrap();
        File::create(d.join("uptime")).unwrap();
        let c = std::ffi::CString::new(d.to_str().unwrap()).unwrap();
        let mut dir = ProcDir::open(&c).unwrap();
        let fd = dir.fd().unwrap();
        let m = fs::metadata(&d).unwrap();
        let id = (m.dev(), m.ino());
        assert!(fd_is(fd, id));
        let mut got: Vec<(i32, Vec<u8>)> = dir.by_ref().map(|e| (e.pid, e.name().to_vec())).collect();
        got.sort();
        let want: Vec<(i32, Vec<u8>)> = [1, 42, 777, i32::MAX].iter().map(|&p| (p, p.to_string().into_bytes())).collect();
        assert_eq!(got, want);
        assert!(dir.next().is_none());
        drop(dir);
        assert!(!fd_is(fd, id), "closedir on drop");
        assert!(ProcDir::open(c"/nonexistent-bedside-procdir").is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("7d"), Some(7 * 86400));
        assert_eq!(parse_duration("90"), Some(90));
        assert_eq!(parse_duration("30m"), Some(1800));
        assert_eq!(parse_duration("x"), None);
        assert_eq!(parse_time("1h", 10_000), Some(10_000 - 3600));
        assert_eq!(parse_time("1796600000", 1), Some(1_796_600_000));
        assert_eq!(parse_time("2026-12-01 08:00", 0), None, "a date is read in a zone");
    }

    /// X-1: a message that repeats is written once, then once a minute with
    /// how often it came; other messages go through.
    #[test]
    fn the_log_collapses_repeats() {
        let sec = 1_000_000_000;
        let mut l = Log::default();
        assert_eq!((l.say("a".into(), 0), l.say("a".into(), 1)), (vec!["a".to_string()], vec!["a".to_string()]), "not in a command");
        l.collapse = true;
        let mut lines = Vec::new();
        for t in 0..130 {
            lines.extend(l.say("tick failed".into(), t * sec));
            if t == 5 {
                lines.extend(l.say("other".into(), t * sec));
            }
        }
        lines.extend(l.due(400 * sec));
        assert_eq!(lines, ["tick failed", "other", "tick failed (repeated 59 times)", "tick failed (repeated 60 times)", "tick failed (repeated 10 times)"]);
        assert!(l.due(500 * sec).is_empty() && l.recent.is_empty());
        for i in 0..40 {
            assert_eq!(l.say(format!("m{i}"), 500 * sec).len(), 1);
        }
        assert!(l.recent.len() <= 16);
    }
}
