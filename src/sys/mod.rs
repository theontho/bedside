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

/// Prevent glibc's dynamic `mmap`/`trim` thresholds from climbing to 32–64 MiB
/// across collector worker thread arenas (which `malloc_trim(0)` does not trim
/// from non-main arena top chunks, permanently pinning ~150+ MiB idle RSS).
///
/// Uses a conservative 4 MiB `M_MMAP_THRESHOLD` so all normal daemon
/// allocations stay in standard glibc arenas while multi-megabyte collector
/// frames/chunks are returned immediately via `munmap`, and honors explicit
/// `MALLOC_*` environment overrides.
#[cfg_attr(not(feature = "collector"), allow(dead_code))]
pub fn tune_collector_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
        }
        const M_TRIM_THRESHOLD: libc::c_int = -1;
        const M_MMAP_THRESHOLD: libc::c_int = -3;
        // SAFETY: standard glibc mallopt tuning calls (thread-safe inside glibc).
        unsafe {
            if std::env::var_os("MALLOC_TRIM_THRESHOLD_").is_none() {
                mallopt(M_TRIM_THRESHOLD, 256 * 1024);
            }
            if std::env::var_os("MALLOC_MMAP_THRESHOLD_").is_none() {
                mallopt(M_MMAP_THRESHOLD, 4 * 1024 * 1024);
            }
        }
    }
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

mod file;
mod log;
pub use file::*;
pub use log::*;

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
    if host.eq_ignore_ascii_case("localhost") {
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

#[allow(clippy::unnecessary_cast)]
pub fn local_tm(t: i64) -> Tm {
    // Clamp to what the platform's localtime accepts (years 0..9999 on 64-bit
    // Unix, time_t range on 32-bit Unix, 1970..3000 on Windows UCRT).
    #[cfg(windows)]
    let (lo, hi) = (0_i64, 32_535_215_999 - 86400);
    #[cfg(unix)]
    let (lo, hi) = (
        (libc::time_t::MIN as i64).saturating_add(86400).max(-62_167_219_200 + 86400),
        (libc::time_t::MAX as i64).saturating_sub(86400).min(253_402_300_799 - 86400),
    );
    let tt = t.clamp(lo, hi) as libc::time_t;
    // SAFETY: zeroed tm is a valid value; localtime_r/localtime_s only write into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    #[cfg(unix)]
    let ok = !unsafe { libc::localtime_r(&tt, &mut tm) }.is_null();
    #[cfg(windows)]
    let ok = unsafe { libc::localtime_s(&mut tm, &tt) } == 0;
    if !ok {
        return Tm { year: 1970, mon: 1, mday: 1, hour: 0, min: 0, sec: 0 };
    }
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
        for a in [
            "nas:7777", "127.example.com:7777", "127.tailnet.ts.net", "192.0.2.1:7777", "[2001:db8::1]:7777", "2001:db8::1", "[ff02::1]:7777",
            "[::ffff:192.0.2.1]:1", "",
        ] {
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
        for t in [i64::MIN, -1_000_000_000_000_000, -1, 0, 32_535_216_000, i64::MAX] {
            let tm = local_tm(t);
            assert!((0..=9999).contains(&tm.year), "{t}: {}", tm.year);
            assert!((1..=12).contains(&tm.mon), "{t}: mon={}", tm.mon);
            assert!((1..=31).contains(&tm.mday), "{t}: mday={}", tm.mday);
            assert!(tm.hour < 24 && tm.min < 60 && tm.sec <= 60, "{t}: {tm:?}");
        }
        assert_eq!(parse_duration("999999999999999999y"), None);
    }

    #[test]
    fn appended_and_atomic_files_can_be_synced() {
        let tmp = crate::store::TmpDir::new("sync");
        let d = &tmp.0;
        let mut f = open_append(d.join("a")).unwrap();
        f.write_all(b"x").unwrap();
        fsync(&f).unwrap();
        drop(f);
        write_atomic(d, "b", b"y").unwrap();
        write_atomic(d, "b", b"z").unwrap();
        assert_eq!(fs::read(d.join("b")).unwrap(), b"z");
        // a rename that fails leaves no temp file
        mkdirp(d.join("c/full")).unwrap();
        assert!(write_atomic(d, "c", b"x").is_err());
        assert!(!d.join(".tmp-c").exists());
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
        let tmp = crate::store::TmpDir::new("procdir");
        let d = &tmp.0;
        for n in ["1", "42", "2147483647", "self", "12a", "a12", "2147483648", "99999999999", "0x1f"] {
            mkdirp(d.join(n)).unwrap();
        }
        File::create(d.join("777")).unwrap();
        File::create(d.join("uptime")).unwrap();
        let c = std::ffi::CString::new(d.to_str().unwrap()).unwrap();
        let mut dir = ProcDir::open(&c).unwrap();
        let fd = dir.fd().unwrap();
        let m = fs::metadata(d).unwrap();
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
