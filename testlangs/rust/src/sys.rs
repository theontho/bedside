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

#[cfg(unix)]
pub use libc::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT};
#[cfg(unix)]
pub use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
pub use std::os::unix::fs::FileExt;
#[cfg(unix)]
pub use std::os::unix::net::{UnixListener as LocalListener, UnixStream as LocalStream};
#[cfg(unix)]
pub type PollFd = libc::pollfd;

#[cfg(windows)]
pub use crate::win::net::{AsRawFd, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, PollFd, RawFd};
#[cfg(windows)]
pub use crate::win::pipe::{LocalListener, LocalStream};

#[cfg(windows)]
#[allow(dead_code)]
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

/// True when `addr` names a local socket/pipe path rather than "host[:port]".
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

/// CLOCK_MONOTONIC in nanoseconds (time since boot, as in vitals): large from
/// the first call, so "last run at 0" means "due now" for periodic work.
#[cfg(unix)]
pub fn mono_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid out-pointer; CLOCK_MONOTONIC always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(windows)]
pub fn mono_ns() -> u64 {
    crate::win::mono_ns()
}

/// CPU time of the calling thread in ns (for per-phase profiles).
#[cfg(unix)]
pub fn thread_cpu_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: ts is a valid out-pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(windows)]
#[allow(dead_code)]
pub fn thread_cpu_ns() -> u64 {
    crate::win::thread_cpu_ns()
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

#[cfg(windows)]
pub fn ipv4_addrs() -> Vec<(String, String)> {
    crate::win::ipv4_addrs()
}

/// Every IPv4 address of this machine's interfaces as (interface, dotted text),
/// in getifaddrs order.
#[cfg(unix)]
pub fn ipv4_addrs() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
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
        let a = u32::from_be(sin.sin_addr.s_addr).to_be_bytes();
        // SAFETY: ifa_name is a NUL-terminated C string.
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
        out.push((name, format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])));
    }
    // SAFETY: head came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(head) };
    out
}

/// The address of interface `name` (Windows: its index) in `ipv4_addrs()`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn ipv4_in<'a>(addrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    addrs.iter().find(|(n, _)| n == name).map(|(_, a)| a.as_str())
}

/// First IPv4 address of interface `name` as dotted text.
#[cfg_attr(windows, allow(dead_code))]
pub fn ipv4_of(name: &str) -> Option<String> {
    ipv4_addrs().into_iter().find(|(n, _)| n == name).map(|(_, a)| a)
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
    // SAFETY: zeroed tm is a valid value; localtime_r/s only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    #[cfg(unix)]
    unsafe {
        libc::localtime_r(&tt, &mut tm);
    }
    #[cfg(windows)]
    unsafe {
        libc::localtime_s(&mut tm, &tt);
    }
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

/// Prefix for messages on stderr.
pub const PROG: &str = "vitals";

/// A float formatted as the Zig twin does with a precision (`{:.1}`): the
/// shortest round-trip decimal rounded half up, so 1.25 shows as 1.3 and
/// 42.5 as 43 (Rust's own formatting rounds the exact binary value, ties to
/// even). Keeps both TUIs' text identical for the same data.
#[derive(Clone, Copy, Debug)]
pub struct Z(pub f64);

pub fn zf<T: Into<f64>>(v: T) -> Z {
    Z(v.into())
}

impl std::fmt::Display for Z {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        // formatted into a stack buffer (no heap): the width is in chars
        let mut b = StackBuf::new();
        match f.precision() {
            Some(p) => fixed_half_up(&mut b, self.0, p),
            None => shortest(&mut b, self.0),
        }
        let txt = b.as_str();
        let n = txt.len(); // ASCII only
        let w = f.width().unwrap_or(0);
        if n >= w {
            return f.write_str(txt);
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
        f.write_str(txt)?;
        for _ in 0..r {
            std::fmt::Write::write_char(f, fill)?;
        }
        Ok(())
    }
}

/// 2^53: below it every whole f64 is exact, and its digits are its own
/// shortest round-trip form.
const EXACT_INT: f64 = 9007199254740992.0;

/// A fixed-size ASCII text buffer on the stack. 384 bytes hold any f64's
/// shortest `{}` form (at most 1 + 309 digits, or "0." and 324 decimals,
/// about 330 bytes) and a fixed form with up to about 70 decimals; longer
/// output is cut short, which no caller asks for.
pub struct StackBuf {
    buf: [u8; 384],
    len: usize,
}

impl StackBuf {
    pub fn new() -> Self {
        StackBuf { buf: [0; 384], len: 0 }
    }
    pub fn as_str(&self) -> &str {
        // only ASCII is ever written
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
    fn push(&mut self, c: u8) {
        if self.len < self.buf.len() {
            self.buf[self.len] = c;
            self.len += 1;
        }
    }
}

impl Default for StackBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Write for StackBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        if n < s.len() { Err(std::fmt::Error) } else { Ok(()) }
    }
}

/// The decimal digits of `n` (no sign) into `d`, most significant first;
/// returns how many (1 for 0).
fn int_digits(mut n: u64, d: &mut [u8; 24]) -> usize {
    let mut tmp = [0u8; 24];
    let mut k = 0;
    loop {
        tmp[k] = (n % 10) as u8;
        k += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for i in 0..k {
        d[i] = tmp[k - 1 - i];
    }
    k
}

/// `v` in its shortest round-trip form, as `{}` prints it (the Zig twin's
/// `{d}`). A whole number below 2^53 prints its digits directly.
pub fn shortest(b: &mut StackBuf, v: f64) {
    if v.abs() < EXACT_INT && v == v.trunc() && !(v == 0.0 && v.is_sign_negative()) {
        if v < 0.0 {
            b.push(b'-');
        }
        let mut d = [0u8; 24];
        let n = int_digits(v.abs() as u64, &mut d);
        for &x in &d[..n] {
            b.push(b'0' + x);
        }
        return;
    }
    let _ = std::fmt::Write::write_fmt(b, format_args!("{v}"));
}

/// `v` with `prec` decimals, rounding its shortest decimal form half up.
/// Works on the stack: the digits of a whole number below 2^53 are taken
/// directly, the others from `{:e}` (the shortest form) in a stack buffer.
fn fixed_half_up(b: &mut StackBuf, v: f64, prec: usize) {
    if !v.is_finite() {
        let _ = std::fmt::Write::write_fmt(b, format_args!("{v:.prec$}"));
        return;
    }
    let neg = v < 0.0;
    let a = v.abs();
    // digits d0 d1 ... (one spare slot in front for a carry) with the
    // decimal point after d0, times 10^exp
    let mut digits = [0u8; 24];
    let mut nd;
    let exp: i64;
    if a < EXACT_INT && a == a.trunc() {
        let mut d = [0u8; 24];
        nd = int_digits(a as u64, &mut d);
        digits[..nd].copy_from_slice(&d[..nd]);
        exp = nd as i64 - 1;
    } else {
        let mut e = StackBuf::new();
        let _ = std::fmt::Write::write_fmt(&mut e, format_args!("{a:e}")); // "1.45e0", "4.25e1"
        let t = &e.buf[..e.len];
        let epos = t.iter().position(|&c| c == b'e').unwrap_or(t.len());
        nd = 0;
        for &c in &t[..epos] {
            if c.is_ascii_digit() && nd < digits.len() {
                digits[nd] = c - b'0';
                nd += 1;
            }
        }
        exp = std::str::from_utf8(t.get(epos + 1..).unwrap_or(b"")).ok().and_then(|x| x.parse().ok()).unwrap_or(0);
    }
    // keep the digits up to 10^-prec
    let mut point = exp + 1; // digits before the decimal point
    let keep = point + prec as i64;
    if keep < 0 {
        nd = 0;
    } else if (keep as usize) < nd {
        let keep = keep as usize;
        let up = digits[keep] >= 5;
        nd = keep;
        if up {
            let mut i = keep;
            loop {
                if i == 0 {
                    // carry out of the first digit: shift right, lead with 1
                    digits.copy_within(0..nd, 1);
                    digits[0] = 1;
                    nd += 1;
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
    // (digits past nd, up to keep, are zeros)
    // integer part: digits before the point (zero-padded), then the fraction
    if neg {
        b.push(b'-');
    }
    let at = |i: i64| -> u8 {
        if i < 0 || i as usize >= nd { b'0' } else { b'0' + digits[i as usize] }
    };
    if point <= 0 {
        b.push(b'0');
    } else {
        for i in 0..point {
            b.push(at(i));
        }
    }
    if prec > 0 {
        b.push(b'.');
        for k in 0..prec as i64 {
            b.push(at(point + k));
        }
    }
}

#[macro_export]
macro_rules! elog {
    ($($arg:tt)*) => { eprintln!("{}: {}", $crate::sys::PROG, format_args!($($arg)*)) };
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
