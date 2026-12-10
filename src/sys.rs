//! OS helpers: time, files, atomic writes, local time, durations, sizes.
//! Most of this is std; libc is used for localtime/mktime and hostname.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const IS_LINUX: bool = cfg!(target_os = "linux");
pub const IS_MACOS: bool = cfg!(target_os = "macos");
pub const IS_WINDOWS: bool = cfg!(windows);

// ---------------------------------------------------------------- sockets and poll
// One set of names for both families. The local connection to the daemon
// is a Unix socket on Unix and a named pipe on Windows (crate::win::pipe);
// the loops wait with poll(2), or WSAPoll on Windows (crate::win::net).

#[cfg(unix)]
pub use libc::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT};
#[cfg(unix)]
pub use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
pub use std::os::unix::net::{UnixListener as LocalListener, UnixStream as LocalStream};
#[cfg(unix)]
pub type PollFd = libc::pollfd;
#[cfg(windows)]
pub use crate::win::net::{AsRawFd, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, PollFd, RawFd};
#[cfg(windows)]
pub use crate::win::pipe::{LocalListener, LocalStream};

// ---------------------------------------------------------------- file metadata
// The Unix extension traits, and on Windows the same methods from what
// Windows keeps: times from the last-write and creation FILETIMEs, the
// creation time standing in for the inode (a replaced log is a new file),
// no owners or mode bits (files under the profile are private by ACL).

#[cfg(unix)]
pub use std::os::unix::fs::{FileExt, MetadataExt};

/// (device, inode) of an open file: its identity, which replacing it under
/// the same name (a rename over it) changes. Windows: (volume serial
/// number, file index).
pub fn file_id_of(f: &fs::File) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let m = f.metadata()?;
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        crate::win::file_id(f)
    }
}

/// `file_id_of` by path (Windows opens it for attributes only, sharing
/// everything, so a writer or a rename is never blocked).
pub fn file_id(p: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let m = fs::metadata(p)?;
        Ok((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let f = fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(crate::win::ffi::FILE_SHARE_READ | crate::win::ffi::FILE_SHARE_WRITE | crate::win::ffi::FILE_SHARE_DELETE)
            .custom_flags(crate::win::ffi::FILE_FLAG_BACKUP_SEMANTICS)
            .open(p)?;
        crate::win::file_id(&f)
    }
}

#[cfg(windows)]
pub trait MetadataExt {
    fn ino(&self) -> u64;
    fn mtime(&self) -> i64;
    fn mtime_nsec(&self) -> i64;
    fn ctime(&self) -> i64;
    fn ctime_nsec(&self) -> i64;
    fn nlink(&self) -> u64;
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
    fn nlink(&self) -> u64 {
        1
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
    fn read_exact_at(&self, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match self.read_at(buf, off) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer")),
                Ok(n) => {
                    buf = &mut buf[n..];
                    off += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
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

/// A pollfd waiting for `events` on `fd` (a negative fd is skipped).
pub fn pollfd(fd: RawFd, events: i16) -> PollFd {
    PollFd { fd, events, revents: 0 }
}

/// poll(2) / WSAPoll over `fds`; the number ready, or < 0 on error.
pub fn poll(fds: &mut [PollFd], timeout_ms: i32) -> i32 {
    #[cfg(unix)]
    // SAFETY: fds is a valid, initialized pollfd slice.
    return unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    #[cfg(windows)]
    return crate::win::net::poll(fds, timeout_ms);
}

/// True when `addr` names a Unix socket path rather than "host[:port]":
/// absolute or ./relative, and on Windows a drive or UNC path too.
pub fn is_socket_path(addr: &str) -> bool {
    let b = addr.as_bytes();
    addr.starts_with('/')
        || addr.starts_with('.')
        || (IS_WINDOWS && (addr.starts_with('\\') || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))))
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
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Unix nanoseconds (wall clock).
pub fn now_ns() -> i128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0)
}

/// CLOCK_MONOTONIC in nanoseconds (time since boot, as in bedside): large from
/// the first call, so "last run at 0" means "due now" for periodic work.
#[cfg(windows)]
pub fn mono_ns() -> u64 {
    crate::win::mono_ns()
}

#[cfg(windows)]
pub fn thread_cpu_ns() -> u64 {
    crate::win::thread_cpu_ns()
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

/// CPU time of the calling thread in ns (for per-phase profiles).
#[cfg(unix)]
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

pub fn mkdirp(path: impl AsRef<Path>) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(path)
}

/// Make a file's data and metadata durable, like fsync. On macOS fsync()
/// only hands the data to the drive, which may keep it in its write cache;
/// F_FULLFSYNC also flushes that cache. It falls back to fsync() where the
/// file system does not support it.
#[cfg(windows)]
pub fn fsync(f: &File) -> io::Result<()> {
    f.sync_all()
}

/// fsync a file by name. Windows flushes only through a handle with write
/// access (FlushFileBuffers), so the file is opened for writing there.
pub fn fsync_path(p: impl AsRef<Path>) -> io::Result<()> {
    let f = if IS_WINDOWS { OpenOptions::new().write(true).open(p)? } else { File::open(p)? };
    fsync(&f)
}

#[cfg(unix)]
pub fn fsync(f: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = f.as_raw_fd();
    #[cfg(target_os = "macos")]
    if unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) } == 0 {
        return Ok(());
    }
    if unsafe { libc::fsync(fd) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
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
pub fn write_atomic(dir: impl AsRef<Path>, name: &str, data: &[u8]) -> io::Result<()> {
    let dir = dir.as_ref();
    let tmp = dir.join(format!(".tmp-{name}"));
    let res = (|| {
        let mut f = private(OpenOptions::new().write(true).create(true).truncate(true)).open(&tmp)?;
        f.write_all(data)?;
        fsync(&f)
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, dir.join(name))?;
    fsync_dir(dir);
    Ok(())
}

/// Open for append (create, 0600).
pub fn open_append(path: impl AsRef<Path>) -> io::Result<File> {
    private(OpenOptions::new().append(true).create(true)).open(path)
}

pub fn file_size(path: impl AsRef<Path>) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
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

/// True when `addr` ("host:port" or "host") names this machine: localhost,
/// 127.x, or an IPv4 address of one of its interfaces (e.g. its tailnet IP).
pub fn is_local_addr(addr: &str) -> bool {
    let host = addr.rfind(':').map_or(addr, |i| &addr[..i]);
    if host == "localhost" || host.starts_with("127.") {
        return true;
    }
    ipv4_addrs().iter().any(|(_, a)| a == host)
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

/// Times from disk or the network outside ±2^62 s cannot be real and would
/// overflow slot arithmetic (start + i * interval); callers skip them.
pub const SANE_TIME: i64 = 1 << 62;
pub fn sane_time(t: i64) -> bool {
    t > -SANE_TIME && t < SANE_TIME
}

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
    unsafe { libc::localtime_r(&tt, &mut tm) };
    #[cfg(windows)]
    unsafe { libc::localtime_s(&mut tm, &tt) };
    Tm {
        year: tm.tm_year + 1900,
        mon: (tm.tm_mon + 1) as u32,
        mday: tm.tm_mday as u32,
        hour: tm.tm_hour as u32,
        min: tm.tm_min as u32,
        sec: tm.tm_sec as u32,
    }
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

/// Parse an absolute or relative time: a duration back from now, epoch
/// seconds, "YYYY-MM-DD" or "YYYY-MM-DD[T ]HH:MM[:SS]" (local).
pub fn parse_time(s: &str, now_s: i64) -> Option<i64> {
    if let Some(d) = parse_duration(s) {
        if !s.contains(['s', 'm', 'h', 'd', 'w', 'y']) && d > 1_000_000_000 {
            return Some(d);
        }
        return Some(now_s - d);
    }
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    // SAFETY: zeroed tm is valid; mktime reads and normalizes it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = s.get(0..4)?.parse::<i32>().ok()? - 1900;
    tm.tm_mon = s.get(5..7)?.parse::<i32>().ok()? - 1;
    tm.tm_mday = s.get(8..10)?.parse().ok()?;
    tm.tm_isdst = -1;
    if b.len() >= 16 && (b[10] == b'T' || b[10] == b' ') {
        tm.tm_hour = s.get(11..13)?.parse().ok()?;
        tm.tm_min = s.get(14..16)?.parse().ok()?;
        if b.len() >= 19 {
            tm.tm_sec = s.get(17..19).and_then(|x| x.parse().ok()).unwrap_or(0);
        }
    }
    #[cfg(unix)]
    return Some(unsafe { libc::mktime(&mut tm) } as i64);
    #[cfg(windows)]
    {
        unsafe extern "C" {
            fn _mktime64(tm: *mut libc::tm) -> i64;
        }
        Some(unsafe { _mktime64(&mut tm) })
    }
}

/// "1.5 KiB" style sizes (binary units).
pub fn human_bytes(n: f64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n;
    let mut i = 0;
    while v.abs() >= 1024.0 && i + 1 < units.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{v:.0} B", v = zf(v)) } else { format!("{v:.1} {}", units[i], v = zf(v)) }
}

/// A duration for tables: "1m05s" (or "1m" without `secs`) under an hour,
/// "2h05m" under `days_from` seconds, else "3d02h".
pub struct Dur {
    pub s: u64,
    pub secs: bool,
    pub days_from: u64,
}

impl std::fmt::Display for Dur {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let s = self.s;
        if s < 3600 {
            if self.secs { write!(f, "{}m{:02}s", s / 60, s % 60) } else { write!(f, "{}m", s / 60) }
        } else if s < self.days_from {
            write!(f, "{}h{:02}m", s / 3600, s % 3600 / 60)
        } else {
            write!(f, "{}d{:02}h", s / 86400, s % 86400 / 3600)
        }
    }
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

/// A float formatted as the Zig twin does with a precision (`{:.1}`): the
/// shortest round-trip decimal rounded half up, so 1.25 shows as 1.3 and
/// 42.5 as 43 (Rust's own formatting rounds the exact binary value, ties to
/// even). Keeps both TUIs' text identical for the same data.
#[derive(Clone, Copy, Debug)]
pub struct Z(pub f64);

pub fn zf<T: Into<f64>>(v: T) -> Z {
    Z(v.into())
}

struct StackFmt<const N: usize> {
    b: [u8; N],
    n: usize,
}

impl<const N: usize> StackFmt<N> {
    #[inline]
    fn new() -> Self {
        StackFmt { b: [0; N], n: 0 }
    }
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        &self.b[..self.n]
    }
}

impl<const N: usize> std::fmt::Write for StackFmt<N> {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let b = s.as_bytes();
        if self.n + b.len() > N {
            return Err(std::fmt::Error);
        }
        self.b[self.n..self.n + b.len()].copy_from_slice(b);
        self.n += b.len();
        Ok(())
    }
}

#[inline]
fn write_padded(f: &mut std::fmt::Formatter, s: &str) -> std::fmt::Result {
    let n = s.len(); // ASCII digits, '.', '-' only
    let w = f.width().unwrap_or(0);
    if n >= w {
        return f.write_str(s);
    }
    let pad = w - n;
    let fill = f.fill();
    let (l, r) = match f.align() {
        Some(std::fmt::Alignment::Left) => (0, pad),
        Some(std::fmt::Alignment::Center) => (pad / 2, pad - pad / 2),
        _ => (pad, 0),
    };
    for _ in 0..l {
        std::fmt::Write::write_char(f, fill)?;
    }
    f.write_str(s)?;
    for _ in 0..r {
        std::fmt::Write::write_char(f, fill)?;
    }
    Ok(())
}

impl std::fmt::Display for Z {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let Some(p) = f.precision() else {
            let mut sb = StackFmt::<48>::new();
            if std::fmt::Write::write_fmt(&mut sb, format_args!("{}", self.0)).is_ok()
                && let Ok(s) = std::str::from_utf8(sb.as_bytes())
            {
                return write_padded(f, s);
            }
            let txt = format!("{}", self.0);
            return write_padded(f, &txt);
        };
        let v = self.0;
        if !v.is_finite() {
            let mut sb = StackFmt::<16>::new();
            let _ = std::fmt::Write::write_fmt(&mut sb, format_args!("{v:.p$}"));
            return write_padded(f, std::str::from_utf8(sb.as_bytes()).unwrap_or(""));
        }
        // Fast path: exact integer with prec == 0 (e.g. bytes, rpm, counts).
        if p == 0 && v.abs() < 4_503_599_627_370_496.0 && v == v.trunc() {
            let mut buf = [0u8; 24];
            let mut i = 24;
            let neg = v < 0.0;
            let mut a = v.abs() as u64;
            loop {
                i -= 1;
                buf[i] = b'0' + (a % 10) as u8;
                a /= 10;
                if a == 0 {
                    break;
                }
            }
            if neg {
                i -= 1;
                buf[i] = b'-';
            }
            let s = std::str::from_utf8(&buf[i..]).unwrap();
            return write_padded(f, s);
        }
        // Stack path: handles virtually all normal numbers with zero heap allocations.
        let mut out_buf = [0u8; 96];
        if let Some(len) = fixed_half_up_stack(v, p, &mut out_buf) {
            let s = std::str::from_utf8(&out_buf[..len]).unwrap();
            return write_padded(f, s);
        }
        let txt = fixed_half_up(v, p);
        write_padded(f, &txt)
    }
}

/// Stack-allocated half-up formatter for finite `v`. Returns `None` only when
/// the formatted result would exceed `out.len()`.
fn fixed_half_up_stack(v: f64, prec: usize, out: &mut [u8; 96]) -> Option<usize> {
    let neg = v < 0.0;
    let mut eb = StackFmt::<40>::new();
    std::fmt::Write::write_fmt(&mut eb, format_args!("{:e}", v.abs())).ok()?;
    let bytes = eb.as_bytes();
    let e_pos = bytes.iter().position(|&b| b == b'e')?;
    // Parse signed exponent directly from ASCII bytes.
    let mut exp: i64 = 0;
    let mut e_neg = false;
    let mut ei = e_pos + 1;
    if ei < bytes.len() && bytes[ei] == b'-' {
        e_neg = true;
        ei += 1;
    } else if ei < bytes.len() && bytes[ei] == b'+' {
        ei += 1;
    }
    while ei < bytes.len() {
        exp = exp * 10 + (bytes[ei] - b'0') as i64;
        ei += 1;
    }
    if e_neg {
        exp = -exp;
    }
    let mut point = exp + 1;
    let keep = point + prec as i64;
    // Quick size check: integer digits + sign + dot + prec <= 96
    let int_digits = if point <= 0 { 1 } else { point as usize };
    if int_digits + prec + 3 > out.len() {
        return None;
    }
    // Extract mantissa digits (at most 17 significant digits for f64).
    let mut digits = [0u8; 96];
    let mut dlen = 0usize;
    for &b in &bytes[..e_pos] {
        if b.is_ascii_digit() {
            digits[dlen] = b - b'0';
            dlen += 1;
        }
    }
    let eff_len = if keep < 0 {
        0
    } else {
        let keep_u = keep as usize;
        if keep_u + 1 >= digits.len() {
            return None;
        }
        let up = keep_u < dlen && digits[keep_u] >= 5;
        if keep_u > dlen {
            digits[dlen..keep_u].fill(0);
        }
        let mut n = keep_u;
        if up {
            let mut i = n;
            loop {
                if i == 0 {
                    // Carry out of most significant digit: shift right by 1 and prepend 1.
                    digits.copy_within(0..n, 1);
                    digits[0] = 1;
                    n += 1;
                    point += 1;
                    break;
                }
                i -= 1;
                if digits[i] == 9 {
                    digits[i] = 0;
                } else {
                    digits[i] += 1;
                    break;
                }
            }
        }
        n
    };
    let mut o = 0usize;
    if neg {
        out[o] = b'-';
        o += 1;
    }
    let at = |i: i64| -> u8 {
        if i < 0 || i as usize >= eff_len { b'0' } else { b'0' + digits[i as usize] }
    };
    if point <= 0 {
        out[o] = b'0';
        o += 1;
    } else {
        for i in 0..point {
            out[o] = at(i);
            o += 1;
        }
    }
    if prec > 0 {
        out[o] = b'.';
        o += 1;
        for k in 0..prec as i64 {
            out[o] = at(point + k);
            o += 1;
        }
    }
    Some(o)
}

/// `v` with `prec` decimals, rounding its shortest decimal form half up.
fn fixed_half_up(v: f64, prec: usize) -> String {
    if !v.is_finite() {
        return format!("{v:.prec$}");
    }
    let neg = v < 0.0;
    let e = format!("{:e}", v.abs()); // "1.45e0", "4.25e1", "0e0"
    let (mant, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i64 = exp.parse().unwrap_or(0);
    let mut digits: Vec<u8> = mant.bytes().filter(u8::is_ascii_digit).map(|b| b - b'0').collect();
    // digits d0 d1 ... with the decimal point after d0, times 10^exp; keep
    // the digits up to 10^-prec
    let mut point = exp + 1; // digits before the decimal point
    let keep = point + prec as i64;
    if keep < 0 {
        digits.clear();
    } else {
        let keep = keep as usize;
        let up = digits.get(keep).is_some_and(|&d| d >= 5);
        digits.resize(keep, 0);
        if up {
            let mut i = keep;
            loop {
                if i == 0 {
                    digits.insert(0, 1);
                    point += 1;
                    break;
                }
                i -= 1;
                if digits[i] == 9 {
                    digits[i] = 0;
                } else {
                    digits[i] += 1;
                    break;
                }
            }
        }
    }
    // integer part: digits before the point (zero-padded), then the fraction
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    let at = |i: i64| -> char {
        if i < 0 || i as usize >= digits.len() { '0' } else { (b'0' + digits[i as usize]) as char }
    };
    if point <= 0 {
        out.push('0');
    } else {
        for i in 0..point {
            out.push(at(i));
        }
    }
    if prec > 0 {
        out.push('.');
        for k in 0..prec as i64 {
            out.push(at(point + k));
        }
    }
    out
}

/// Send this process's stderr (and so `elog!`) to `path`, appended. A log
/// over 1 MiB is moved to `path.1` first, so two at most are kept.
pub fn log_to(path: &Path) -> io::Result<()> {
    if fs::metadata(path).is_ok_and(|m| m.len() > 1 << 20) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = fs::rename(path, old);
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        mkdirp(dir)?;
    }
    let f = OpenOptions::new().create(true).append(true).open(path)?;
    #[cfg(unix)]
    {
        use std::os::fd::IntoRawFd;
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

#[macro_export]
macro_rules! elog {
    ($($arg:tt)*) => { eprintln!("{}: {}", $crate::sys::PROG, format_args!($($arg)*)) };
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
    fn floats_round_like_the_zig_twin() {
        for (v, p, want) in [
            (1.25, 1, "1.3"), (1.45, 1, "1.5"), (42.5, 0, "43"), (0.5, 0, "1"), (0.04, 1, "0.0"), (9.96, 1, "10.0"),
            (99.5, 0, "100"), (0.0, 2, "0.00"), (-1.25, 1, "-1.3"), (1234.5678, 2, "1234.57"), (0.0005, 3, "0.001"), (3.0, 0, "3"),
            (1e-9, 2, "0.00"), (12345678.0, 0, "12345678"),
        ] {
            assert_eq!(format!("{:.*}", p, super::Z(v)), want, "{v} .{p}");
        }
        assert_eq!(format!("{:>6.1}|{:<5.0}|{:3.0}", super::Z(2.25), super::Z(7.5), super::Z(4.0)), "   2.3|8    |  4");
        // Differential check: stack path matches reference heap fixed_half_up across wide range.
        for prec in 0..=4 {
            for &v in &[
                -0.0, 0.0, 0.0005, -0.0005, 0.04, 0.05, 0.15, 0.25, 0.5, -0.5, 0.95, 0.995, 0.9995,
                1.25, 1.45, -1.45, 9.95, 9.96, 9.999, 42.5, 99.5, 99.95, 999.995, 1234.5678,
                1e-9, -1e-9, 1e12, -1e12, 1e30, 1e120, f64::NAN, f64::INFINITY, f64::NEG_INFINITY,
            ] {
                assert_eq!(format!("{:.*}", prec, super::Z(v)), fixed_half_up(v, prec), "v={v} prec={prec}");
            }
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
        fsync_path(d.join("b")).unwrap();
        assert_eq!(fs::read(d.join("b")).unwrap(), b"z");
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
        assert!(parse_time("2026-12-01 08:00", 0).is_some());
    }
}

