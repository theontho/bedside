//! Per-process statistics for the process panel (live only, never stored).
//!
//! The daemon scans processes only while a client asks for them (a `p`
//! request in the last 10 s); otherwise this costs nothing. A scan reads, per
//! process, CPU time, memory, disk bytes and (macOS) energy; rates are deltas
//! against the previous scan. Names, users and command lines are looked up
//! only for the rows sent. See docs/PROTOCOL.md (`p` / `P`) for the text format.
//!
//! What each OS gives without root:
//! - Linux: /proc/<pid>/stat for every process (CPU, RSS); /proc/<pid>/io
//!   (disk) only for processes of the daemon's user; per-process network
//!   needs eBPF or netlink sock_diag with root, so it is not offered; energy
//!   is an estimate: CPU package power split by CPU time share ("est").
//! - macOS: proc_pid_rusage for processes of the daemon's user only (others
//!   are counted as unreadable, unless the root helper is installed and reads
//!   them all): CPU time, phys_footprint, disk bytes and ri_energy_nj
//!   (measured energy). Network per process comes from /usr/bin/nettop, run
//!   every 5 s on a thread of its own while a client sorts by network.
//! - Windows: NtQuerySystemInformation lists every process of every user:
//!   CPU time, private working set, I/O bytes (all reads and writes, not
//!   only disk). No per-process network; CPU power split by CPU time when metered.
// The Linux readers (procfs, hwmon) are compiled everywhere so their
// tests run on any host; the few macOS-only items say so one by one.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
use crate::sensors::field;
use crate::sys;
use std::collections::HashMap;
use std::fmt::Write as _;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

/// Signal numbers for the signal menu (Windows has no kill(2): see
/// `crate::win::procs::signal` for what each one does there).
#[cfg(unix)]
pub mod sig {
    pub use libc::{SIGCONT, SIGHUP, SIGINT, SIGKILL, SIGSTOP, SIGTERM};
}
#[cfg(windows)]
pub mod sig {
    pub const SIGHUP: i32 = 1;
    pub const SIGINT: i32 = 2;
    pub const SIGKILL: i32 = 9;
    pub const SIGTERM: i32 = 15;
    pub const SIGCONT: i32 = 18;
    pub const SIGSTOP: i32 = 19;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Key {
    #[default]
    Cpu = 0,
    Mem = 1,
    Disk = 2,
    Net = 3,
    Energy = 4,
    /// cumulative CPU time (TIME+); daemons before it never offer it
    Time = 5,
}
pub const KEY_COUNT: usize = 6;
pub const KEY_NAMES: [&str; KEY_COUNT] = ["cpu", "mem", "disk", "net", "energy", "time"];
pub const KEYS: [Key; KEY_COUNT] = [Key::Cpu, Key::Mem, Key::Disk, Key::Net, Key::Energy, Key::Time];

impl Key {
    pub fn from_u8(v: u8) -> Option<Key> {
        KEYS.get(v as usize).copied()
    }
    pub fn name(self) -> &'static str {
        KEY_NAMES[self as usize]
    }
    pub fn from_name(s: &str) -> Option<Key> {
        KEY_NAMES.iter().position(|n| *n == s).map(|i| KEYS[i])
    }
}

/// One process in a scan. Rates are None when unknown (first scan, or not
/// readable for this process).
#[derive(Clone, Default, Debug)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub state: char,
    pub threads: u32,
    /// % of one core
    pub cpu: Option<f32>,
    /// bytes (Linux RSS, macOS phys_footprint)
    pub mem: Option<u64>,
    /// disk bytes/s
    pub rd: Option<f64>,
    pub wr: Option<f64>,
    /// network bytes/s
    pub rx: Option<f64>,
    pub tx: Option<f64>,
    pub watts: Option<f32>,
    /// cumulative CPU seconds (user + system)
    pub time_s: Option<f64>,
    /// cumulative disk bytes read / written (None: not readable)
    pub rdtot: Option<u64>,
    pub wrtot: Option<u64>,
    /// cumulative network bytes (macOS nettop, while sampled)
    pub rxtot: Option<u64>,
    pub txtot: Option<u64>,
    pub name: String,
    /// GPU % (NVIDIA NVML, Linux DRM fdinfo, macOS Apple GPU)
    pub gpu: Option<f32>,
    /// resident GPU VRAM, bytes (NVIDIA NVML, Linux DRM fdinfo; None on unified memory / macOS)
    pub gpu_mem: Option<u64>,
    /// macOS: joules over the 12-hour ledger (its app name), power assertion codes
    pub e12: Option<f64>,
    pub sleep: String,
    /// start time, Unix ms (Linux: boot time + starttime ticks; macOS:
    /// p_starttime; Windows: CreateTime)
    pub start_ms: Option<i64>,
    /// process group and its terminal's foreground group (Linux, macOS;
    /// tpgid None without a terminal)
    pub pgid: Option<i32>,
    pub tpgid: Option<i32>,
}

impl Proc {
    /// Reset all numeric/optional fields while preserving heap allocations
    /// (`name`, `sleep`) for reuse across scans.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn reset_keep_bufs(&mut self) {
        let mut name = std::mem::take(&mut self.name);
        let mut sleep = std::mem::take(&mut self.sleep);
        name.clear();
        sleep.clear();
        *self = Proc { name, sleep, ..Default::default() };
    }

    /// Linux `comm` may hold any byte but NUL: control characters become
    /// '?' so a name never carries a terminal escape sequence. Reuses
    /// `self.name`'s existing capacity on the common printable-ASCII path.
    fn set_name(&mut self, s: &[u8]) {
        let s = sys::utf8_prefix(s, 32);
        self.name.clear();
        if s.iter().all(|&b| (0x20..0x7f).contains(&b))
            && let Ok(ascii) = std::str::from_utf8(s)
        {
            self.name.push_str(ascii);
            return;
        }
        for c in String::from_utf8_lossy(s).chars() {
            self.name.push(if is_control(c) { '?' } else { c });
        }
    }

    /// Windows UTF-16 image name (already stripped of `.exe`), bounded to
    /// 32 UTF-8 bytes and sanitized against control characters in one pass.
    #[cfg(windows)]
    fn set_name_utf16(&mut self, w: &[u16]) {
        let mut buf = [0u8; 32];
        if w.len() <= buf.len() && w.iter().all(|&c| c < 0x80) {
            for (dst, &c) in buf.iter_mut().zip(w) {
                let b = c as u8;
                *dst = if b < 0x20 || b == 0x7f { b'?' } else { b };
            }
            self.name.clear();
            self.name.push_str(std::str::from_utf8(&buf[..w.len()]).unwrap_or_default());
            return;
        }
        let raw = String::from_utf16_lossy(w);
        self.set_name(raw.as_bytes());
    }

    /// The value a sort key ranks by (higher first; None, unknown, last).
    pub fn rank(&self, k: Key) -> Option<f64> {
        match k {
            Key::Mem => self.mem.map(|m| m as f64),
            Key::Disk => sum2(self.rd, self.wr),
            Key::Net => sum2(self.rx, self.tx),
            Key::Energy => self.watts.map(f64::from),
            Key::Cpu => self.cpu.map(f64::from),
            Key::Time => self.time_s,
        }
    }
}

fn sum2(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    if a.is_none() && b.is_none() { None } else { Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)) }
}

/// The order of an answer's rows: highest `k` first, then by pid.
fn by_rank(list: &[Proc], k: Key, a: usize, b: usize) -> std::cmp::Ordering {
    let (ra, rb) = (list[a].rank(k), list[b].rank(k));
    if ra != rb {
        // Some(x) > None: the unknown go last
        return rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal);
    }
    list[a].pid.cmp(&list[b].pid)
}

/// Indices of the `n` highest-ranked processes for `k` (ties: lower pid).
pub fn top_n(list: &[Proc], k: Key, n: usize) -> Vec<usize> {
    if n == 0 || list.is_empty() {
        return Vec::new();
    }
    let mut idx: Vec<usize> = (0..list.len()).collect();
    let cmp = |&a: &usize, &b: &usize| by_rank(list, k, a, b);
    if n < idx.len() {
        idx.select_nth_unstable_by(n, cmp);
        idx.truncate(n);
    }
    idx.sort_unstable_by(cmp);
    idx
}

/// [`top_n`] among the processes whose pid is in `pids`.
pub fn top_of(list: &[Proc], k: Key, n: usize, pids: &[u32]) -> Vec<usize> {
    let want: std::collections::HashSet<u32, sys::FastBuildHasher> = pids.iter().copied().collect();
    let mut idx: Vec<usize> = (0..list.len()).filter(|&i| u32::try_from(list[i].pid).is_ok_and(|p| want.contains(&p))).collect();
    idx.sort_unstable_by(|&a, &b| by_rank(list, k, a, b));
    idx.truncate(n);
    idx
}

/// Case-insensitive substring match against an already-lowercased needle,
/// without allocating on the common ASCII path.
fn contains_lower(haystack: &str, needle_lower: &str, needle_ascii: bool) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_ascii && haystack.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        return h.windows(n.len()).any(|w| w.iter().zip(n).all(|(&a, &b)| a.to_ascii_lowercase() == b));
    }
    haystack.to_lowercase().contains(needle_lower)
}

/// Format `pid` into a stack buffer and test whether its decimal bytes contain
/// `needle` (without allocating a `String`).
fn pid_contains(pid: i32, needle: &[u8]) -> bool {
    let mut buf = [0u8; 16];
    let mut i = buf.len();
    let mut u = pid.unsigned_abs();
    if u == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while u > 0 {
            i -= 1;
            buf[i] = b'0' + (u % 10) as u8;
            u /= 10;
        }
    }
    if pid < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    let s = &buf[i..];
    needle.len() <= s.len() && s.windows(needle.len()).any(|w| w == needle)
}

/// [`top_n`] among the processes whose name or pid holds `text` (whatever
/// the case), and how many there are.
fn top_named(list: &[Proc], k: Key, n: usize, text: &str) -> (Vec<usize>, usize) {
    let lower = text.to_lowercase();
    let ascii = lower.is_ascii();
    let nb = lower.as_bytes();
    let could_be_pid = !nb.is_empty() && nb.iter().all(|&b| b.is_ascii_digit() || b == b'-');
    let mut idx: Vec<usize> =
        (0..list.len()).filter(|&i| contains_lower(&list[i].name, &lower, ascii) || (could_be_pid && pid_contains(list[i].pid, nb))).collect();
    let all = idx.len();
    let cmp = |&a: &usize, &b: &usize| by_rank(list, k, a, b);
    if n < idx.len() {
        idx.select_nth_unstable_by(n, cmp);
        idx.truncate(n);
    }
    idx.sort_unstable_by(cmp);
    (idx, all)
}

mod actions;
mod emit;
mod parse;
mod scan;

pub use actions::*;
pub use parse::*;
// ---------------------------------------------------------------- users

/// uid -> user name, cached (getpwuid once per uid).
#[derive(Default)]
pub struct Users {
    map: HashMap<u32, String, sys::FastBuildHasher>,
}

impl Users {
    pub fn name(&mut self, uid: u32) -> &str {
        self.map.entry(uid).or_insert_with(|| {
            #[cfg(windows)]
            return uid.to_string();
            #[cfg(unix)]
            {
                // SAFETY: zeroed passwd is a valid out-parameter for getpwuid_r.
                let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
                let mut res: *mut libc::passwd = std::ptr::null_mut();
                let mut buf = vec![0u8; 1024];
                loop {
                    // SAFETY: `pwd`, `buf`, and `res` are valid caller-owned buffers;
                    // `getpwuid_r` is thread-safe and writes into `buf` only.
                    let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
                    if rc == libc::ERANGE && buf.len() < 65_536 {
                        buf.resize(buf.len() * 2, 0);
                        continue;
                    }
                    if rc != 0 || res.is_null() || pwd.pw_name.is_null() {
                        return uid.to_string();
                    }
                    // SAFETY: `getpwuid_r` succeeded with non-null `res` and `pw_name`
                    // pointing to a NUL-terminated string inside `buf`.
                    let s = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }.to_bytes();
                    return String::from_utf8_lossy(sys::utf8_prefix(s, 23)).into_owned();
                }
            }
        })
    }
}

// ---------------------------------------------------------------- scanner

#[derive(Default)]
struct Prev {
    start: u64,
    /// Linux clock ticks; macOS ns
    cpu: u64,
    rd: Option<u64>,
    wr: Option<u64>,
    /// nJ
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    energy: Option<u64>,
    io_denied: bool,
    /// Linux: /proc/<pid>/stat kept open (pread is ~2.5x cheaper than
    /// openat + read + close); closed with the entry. Counted in
    /// `Scanner::open_fds`, so taken out (or closed) through the scanner.
    #[cfg(unix)]
    stat_fd: Option<OwnedFd>,
    /// Linux: /proc/<pid>/io kept open the same way (read only for a
    /// process that used CPU since the last scan)
    #[cfg(unix)]
    io_fd: Option<OwnedFd>,
}

impl Prev {
    /// The readings without the fds.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn values(&self) -> Prev {
        Prev {
            #[cfg(unix)]
            stat_fd: None,
            #[cfg(unix)]
            io_fd: None,
            ..*self
        }
    }
}

// ---------------------------------------------------------------- scan period

/// How often to scan while a client wants process data. A scan costs about
/// the same per process (mostly the kernel generating /proc/<pid>/stat), so
/// a host with many processes scans half as often: every 2 s up to about
/// 1,000 processes, every 4 s above. The choice is made from the last
/// scan's count (processes seen, unreadable ones included) with hysteresis
/// so it does not flap: 2 s -> 4 s above `LARGE_ABOVE`, 4 s -> 2 s below
/// `SMALL_BELOW`. Rates are always computed over the actual time between
/// the two scans, so they stay right at either period.
pub const PERIOD_SMALL_NS: u64 = 2_000_000_000;
pub const PERIOD_LARGE_NS: u64 = 4_000_000_000;
pub const LARGE_ABOVE: usize = 1100;
pub const SMALL_BELOW: usize = 900;

/// How often macOS scans walk `IOAccelerator` user clients for per-PID GPU %.
/// The first two scans after reset sample immediately so a new client sees
/// GPU % on its very first rate window; steady-state scans sample every 4 s.
#[cfg(target_os = "macos")]
const GPU_EVERY_NS: u64 = 4_000_000_000;
/// How often macOS scans query `IOPMCopyAssertionsByProcess` (power assertions
/// are long-lived state, not rates).
#[cfg(target_os = "macos")]
const ASSERTS_EVERY_NS: u64 = 6_000_000_000;

/// The period after a scan that saw `procs` processes, from the current one.
pub fn next_period(cur: u64, procs: usize) -> u64 {
    if cur == PERIOD_LARGE_NS {
        if procs < SMALL_BELOW { PERIOD_SMALL_NS } else { PERIOD_LARGE_NS }
    } else if procs > LARGE_ABOVE {
        PERIOD_LARGE_NS
    } else {
        PERIOD_SMALL_NS
    }
}

#[cfg(any(windows, test))]
fn split_cpu_watts(list: &mut [Proc], watts: f64) {
    let total: f32 = list.iter().filter_map(|p| p.cpu).sum();
    if total > 0.0 {
        for p in list {
            p.watts = p.cpu.map(|cpu| watts as f32 * cpu / total);
        }
    }
}

#[test]
fn windows_cpu_watts_share() {
    let mut list = [Proc::default(), Proc { cpu: Some(150.0), ..Default::default() }, Proc { cpu: Some(50.0), ..Default::default() }];
    split_cpu_watts(&mut list, 8.0);
    assert_eq!(list.map(|p| p.watts), [None, Some(6.0), Some(2.0)]);
}

/// The mean CPU package power over a scan window, for the Linux and Windows energy
/// split: the caller adds each sample taken since the last scan and takes
/// the mean at the next one, so a 4 s window splits 4 s of power, not the
/// last second's.
#[derive(Clone, Copy, Default, Debug)]
pub struct PowerMean {
    sum: f64,
    n: u32,
}

impl PowerMean {
    pub fn add(&mut self, w: Option<f64>) {
        let Some(x) = w else { return };
        if !x.is_finite() {
            return;
        }
        self.sum += x;
        self.n += 1;
    }

    /// The mean since the last take (`fallback` when nothing was added); clears.
    pub fn take(&mut self, fallback: Option<f64>) -> Option<f64> {
        let r = if self.n > 0 { Some(self.sum / self.n as f64) } else { fallback };
        *self = PowerMean::default();
        r
    }
}

// ---------------------------------------------------------------- scanner

struct ProcMeta {
    start: u64,
    epoch: u32,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    ppid: i32,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    state: char,
    name: String,
    user: String,
    args: Option<String>,
    /// Linux: `None` if not yet read (`snapshot_top`), `Some(label)` once read per `(pid, start)`.
    cgroup: Option<Option<String>>,
    /// macOS: cached outermost `.app` bundle name from `KERN_PROCARGS2` exec path.
    bundle: Option<String>,
}

/// Per-process network bytes of one run of nettop, and the rates since the
/// run before.
#[derive(Default)]
struct NetReading {
    t_ns: u64,
    totals: HashMap<i32, [u64; 2], sys::FastBuildHasher>,
    rates: HashMap<i32, [f64; 2], sys::FastBuildHasher>,
}

impl NetReading {
    /// The reading after `self` from nettop's output. Its counters are per
    /// open socket, so a closed socket lowers a total: such deltas count as 0.
    fn next(&self, t_ns: u64, out: &str) -> NetReading {
        let dt = if self.t_ns > 0 { t_ns.saturating_sub(self.t_ns) as f64 / 1e9 } else { 0.0 };
        let mut r = NetReading { t_ns, ..Default::default() };
        for (pid, rx, tx) in out.split('\n').filter_map(parse_nettop_line) {
            r.totals.insert(pid, [rx, tx]);
            if dt > 0.0
                && let Some(p) = self.totals.get(&pid)
            {
                r.rates.insert(pid, [rx.saturating_sub(p[0]) as f64 / dt, tx.saturating_sub(p[1]) as f64 / dt]);
            }
        }
        r
    }
}

/// nettop on a thread of its own: a run takes up to a second and a half,
/// and the daemon's one thread (samples, clients) must not wait for it. The
/// thread starts when a client first wants network data and ends by itself
/// once none has for NET_KEEP_NS.
#[derive(Default)]
struct NetPoller {
    shared: std::sync::Arc<NetShared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct NetShared {
    last: std::sync::Mutex<NetReading>,
    until_ns: std::sync::atomic::AtomicU64,
}

const NET_KEEP_NS: u64 = 10_000_000_000;
const NET_EVERY: std::time::Duration = std::time::Duration::from_millis(4900);

impl NetPoller {
    /// Keep `run` (nettop's output) going for NET_KEEP_NS from now.
    fn want(&mut self, now_ns: u64, run: fn() -> Option<String>) {
        use std::sync::atomic::Ordering::Relaxed;
        self.shared.until_ns.store(now_ns.saturating_add(NET_KEEP_NS), Relaxed);
        if self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        // what an earlier thread read is from before the pause
        self.shared = Default::default();
        self.shared.until_ns.store(now_ns.saturating_add(NET_KEEP_NS), Relaxed);
        let sh = self.shared.clone();
        let body = move || {
            while sys::mono_ns() < sh.until_ns.load(Relaxed) {
                if let Some(out) = run()
                    && let Ok(mut last) = sh.last.lock()
                {
                    *last = last.next(sys::mono_ns(), &out);
                }
                std::thread::park_timeout(NET_EVERY);
            }
        };
        self.thread = std::thread::Builder::new().name("nettop".into()).spawn(body).ok();
    }

    /// The last reading while one is wanted; never waits for nettop.
    fn with_latest(&self, now_ns: u64, f: impl FnOnce(&NetReading)) {
        if now_ns < self.shared.until_ns.load(std::sync::atomic::Ordering::Relaxed)
            && let Ok(last) = self.shared.last.lock()
        {
            f(&last);
        }
    }
}

impl Drop for NetPoller {
    fn drop(&mut self) {
        self.shared.until_ns.store(0, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }
}

fn nettop() -> Option<String> {
    let out = run_capture("/usr/bin/nettop", &["-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"], 1500)?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

pub struct Scanner {
    pub list: Vec<Proc>,
    prev: HashMap<i32, Prev, sys::FastBuildHasher>,
    next: HashMap<i32, Prev, sys::FastBuildHasher>,
    meta: HashMap<i32, ProcMeta, sys::FastBuildHasher>,
    scan_gen: u32,
    pub last_ns: u64,
    pub window_s: f64,
    unreadable: usize,
    /// scan period chosen from the last scan's process count (next_period)
    pub period_ns: u64,
    users: Users,
    energy_est: bool,
    // Linux
    #[cfg(unix)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    croot: std::ffi::CString,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    dtks: Vec<u64>,
    /// Linux: boot time, Unix ms (`btime`), and clock ticks per second,
    /// for start times
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    boot_ms: Option<i64>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    hz: u64,
    #[cfg(unix)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    proc_fd: Option<OwnedFd>,
    page: u64,
    /// stat files kept open, and how many may be (below RLIMIT_NOFILE)
    pub open_fds: usize,
    fd_budget: usize,
    // macOS
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pids: Vec<i32>,
    /// proc_pid_rusage with its timebase (macOS)
    #[cfg(target_os = "macos")]
    rusage: crate::rusage::RusageReader,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    args_buf: Vec<u8>,
    /// Windows: the system process list buffer, kept between scans
    #[cfg(windows)]
    win_buf: Vec<u64>,
    #[cfg(target_os = "macos")]
    helper: crate::macos_helper::Client,
    /// 12-hour per-app energy (macOS; ticked by tick_ledger)
    #[cfg(target_os = "macos")]
    apps: crate::appenergy::Tracker,
    /// cumulative GPU ns per pid at the previous and this scan (macOS)
    #[cfg(target_os = "macos")]
    gpu_prev: HashMap<i32, u64, sys::FastBuildHasher>,
    #[cfg(target_os = "macos")]
    gpu_now: HashMap<i32, u64, sys::FastBuildHasher>,
    /// rusage `start` of each pid in `gpu_now` when it was sampled, for exact
    /// PID-reuse detection across multi-scan GPU windows (macOS)
    #[cfg(target_os = "macos")]
    gpu_prev_starts: HashMap<i32, u64, sys::FastBuildHasher>,
    /// cached non-zero per-pid GPU % from the last GPU sample: pid -> (start, pct)
    #[cfg(target_os = "macos")]
    gpu_rates: HashMap<i32, (u64, f32), sys::FastBuildHasher>,
    #[cfg(target_os = "macos")]
    gpu_have_prev: bool,
    #[cfg(target_os = "macos")]
    gpu_have_rates: bool,
    #[cfg(target_os = "macos")]
    gpu_last_ns: u64,
    /// pid -> power assertion codes, refreshed every ASSERTS_EVERY_NS (macOS)
    #[cfg(target_os = "macos")]
    asserts: HashMap<i32, String, sys::FastBuildHasher>,
    /// rusage `start` of each pid in `asserts` when queried, so PID exit or
    /// reuse between powerd refreshes invalidates stale assertions (macOS)
    #[cfg(target_os = "macos")]
    asserts_starts: HashMap<i32, u64, sys::FastBuildHasher>,
    #[cfg(target_os = "macos")]
    asserts_last_ns: u64,
    /// the process table, for start times and process groups at each scan (macOS)
    #[cfg(target_os = "macos")]
    table: crate::rusage::ProcTable,
    /// reusable pid -> index map into `table.procs` (macOS)
    #[cfg(target_os = "macos")]
    table_by_pid: HashMap<i32, usize, sys::FastBuildHasher>,
    // per-PID GPU (NVML on Linux/Windows; DRM fdinfo on Linux; WDDM D3DKMT on Windows)
    #[cfg(any(target_os = "linux", windows))]
    nvml: crate::procgpu::NvmlProcScan,
    #[cfg(windows)]
    win_gpu_prev: HashMap<i32, (u64, i64), sys::FastBuildHasher>,
    #[cfg(windows)]
    win_gpu_next: HashMap<i32, (u64, i64), sys::FastBuildHasher>,
    /// Windows: active Win32 service PID -> `"svc:..."` map (refreshed every 10 s).
    #[cfg(windows)]
    win_svcs: HashMap<u32, String>,
    #[cfg(windows)]
    win_svcs_ns: u64,
    #[cfg(windows)]
    win_svc_helper: crate::win_helper::Client,
    #[cfg(target_os = "linux")]
    drm: Option<crate::procgpu::ProcDrmScan>,
    // network (macOS nettop), on demand
    net: NetPoller,
    net_ok: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_stat_with_a_hostile_command_name() {
        let text = b"4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 15400960 2468 18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n";
        let st = parse_stat(text).unwrap();
        assert_eq!(st.comm, b"tmux: server (x) ");
        assert_eq!(st.state, b'S');
        assert_eq!(st.ppid, 1);
        assert_eq!((st.pgrp, st.tpgid), (4242, None));
        assert_eq!(st.ticks, 165);
        assert_eq!(st.threads, 3);
        assert_eq!(st.start, 99887766);
        assert_eq!(st.rss_pages, 2468);
        assert!(parse_stat(b"12 (x) S 1 2").is_none());
        assert!(parse_stat(b"garbage").is_none());
    }

    #[test]
    fn parse_proc_io_status_uid_and_cmdline() {
        let io = b"rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n";
        assert_eq!(parse_io(io), Some([4096, 8192]));
        assert_eq!(parse_io(b"rchar: 1\n"), None);
        assert_eq!(parse_status_uid(b"Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n"), Some(1000));
        assert_eq!(cmdline(b"python3\x00-c\x00print(1)\t\x00", 64), "python3 -c print(1) ");
        assert_eq!(cmdline(b"", 64), "");
        // C1 controls (UTF-8 encoded) and ESC never reach the terminal
        assert_eq!(cmdline("a\u{9b}2J\x1b]0;x\x07b".as_bytes(), 64), "a 2J ]0;x b");
    }

    #[test]
    fn macos_kern_procargs2_and_nettop_lines() {
        let mut raw = 2i32.to_le_bytes().to_vec();
        raw.extend_from_slice(b"/bin/zsh\x00\x00\x00zsh\x00-l\x00HOME=/x\x00");
        assert_eq!(proc_args2(&raw, 64), "zsh -l");
        assert_eq!(parse_nettop_line("com.apple.WebKi.8123,3141120,3747468,"), Some((8123, 3141120, 3747468)));
        assert_eq!(parse_nettop_line(",bytes_in,bytes_out,"), None);
    }

    #[test]
    fn macos_per_process_agx_gpu_pct_math() {
        // 0.5 s of GPU time over a 2.0 s window -> 25.0%
        assert_eq!(gpu_busy_pct(Some(1_000_000_000), Some(1_500_000_000), false, 2.0), Some(25.0));
        // Multiple queues summing above wall time cap cleanly at 100.0%
        assert_eq!(gpu_busy_pct(Some(1_000_000_000), Some(4_000_000_000), false, 2.0), Some(100.0));
        // Closed user client lowered cumulative counter -> 0.0% (no underflow)
        assert_eq!(gpu_busy_pct(Some(2_000_000_000), Some(500_000_000), false, 2.0), Some(0.0));
        // Reused PID ignores the old process's accumulated GPU time
        assert_eq!(gpu_busy_pct(Some(9_000_000_000), Some(400_000_000), true, 2.0), Some(20.0));
        // Brand-new client opened since previous scan counts from 0
        assert_eq!(gpu_busy_pct(None, Some(200_000_000), false, 2.0), Some(10.0));
        // Process without any GPU client reports 0.0%
        assert_eq!(gpu_busy_pct(None, None, false, 2.0), Some(0.0));
        // Invalid or zero dt returns None
        assert_eq!(gpu_busy_pct(Some(0), Some(100), false, 0.0), None);
        assert_eq!(gpu_busy_pct(Some(0), Some(100), false, -1.0), None);
        assert_eq!(gpu_busy_pct(Some(0), Some(100), false, f64::NAN), None);
    }

    #[test]
    fn top_n_by_each_key_unknown_values_last() {
        let list = vec![
            Proc { pid: 10, cpu: Some(5.0), mem: Some(300), rd: Some(10.0), wr: Some(0.0), watts: Some(0.5), ..Default::default() },
            Proc { pid: 11, cpu: Some(50.0), mem: Some(100), ..Default::default() },
            Proc { pid: 12, cpu: None, mem: Some(900), rd: Some(0.0), wr: Some(1000.0), rx: Some(5.0), watts: Some(2.0), ..Default::default() },
            Proc { pid: 13, cpu: Some(50.0), mem: Some(200), ..Default::default() },
        ];
        for (k, first) in [(Key::Cpu, [11, 13]), (Key::Mem, [12, 10]), (Key::Disk, [12, 10]), (Key::Net, [12, 10]), (Key::Energy, [12, 10])] {
            let top = top_n(&list, k, 2);
            assert_eq!(top.len(), 2);
            assert_eq!([list[top[0]].pid, list[top[1]].pid], first, "{k:?}");
        }
        let all = top_n(&list, Key::Cpu, 99);
        assert_eq!(list[all[3]].pid, 12); // unknown cpu last
    }

    #[test]
    fn process_names_lose_control_characters() {
        let mut p = Proc::default();
        p.set_name(b"\x1b]0;pwned\x07x\x7f\xc2\x9b");
        assert_eq!(p.name, "?]0;pwned?x??");
        p.set_name("ok 名前".as_bytes());
        assert_eq!(p.name, "ok 名前");
    }

    #[test]
    fn proc_reset_keeps_string_capacity_and_clears_all_fields() {
        let mut p = Proc {
            pid: 42,
            ppid: 1,
            state: 'R',
            threads: 4,
            cpu: Some(12.5),
            mem: Some(4096),
            rd: Some(1.0),
            wr: Some(2.0),
            watts: Some(0.5),
            time_s: Some(10.0),
            rdtot: Some(100),
            wrtot: Some(200),
            gpu: Some(42.5),
            gpu_mem: Some(1 << 30),
            start_ms: Some(1234),
            pgid: Some(42),
            tpgid: Some(42),
            ..Default::default()
        };
        p.set_name(b"rust-analyzer");
        let ptr_before = p.name.as_ptr();
        let cap_before = p.name.capacity();
        assert!(cap_before >= 13);

        p.reset_keep_bufs();
        assert_eq!((p.pid, p.ppid, p.state, p.threads), (0, 0, '\0', 0));
        assert!(p.cpu.is_none() && p.mem.is_none() && p.rd.is_none() && p.wr.is_none() && p.watts.is_none());
        assert!(p.time_s.is_none() && p.rdtot.is_none() && p.wrtot.is_none() && p.start_ms.is_none() && p.pgid.is_none() && p.tpgid.is_none());
        assert!(p.gpu.is_none() && p.gpu_mem.is_none());
        assert!(p.name.is_empty());

        // Writing a shorter or equal ASCII name reuses the existing heap allocation
        p.set_name(b"systemd");
        assert_eq!(p.name, "systemd");
        assert_eq!(p.name.as_ptr(), ptr_before);
        assert_eq!(p.name.capacity(), cap_before);
    }

    #[test]
    fn write_row_and_parse_preserve_start_ms() {
        let mut out = String::from("\n");
        let p = Proc { pid: 42, ppid: 1, state: 'S', threads: 2, start_ms: Some(1_700_000_123_456), ..Default::default() };
        write_row(&mut out, &p, "alice", "sleep 10", None, None);
        let (_, rows) = parse(out.as_bytes(), 8);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid, 42);
        assert_eq!(rows[0].start_ms, Some(1_700_000_123_456));

        let mut no_start = String::from("\n");
        let p2 = Proc { pid: 43, ppid: 1, state: 'S', threads: 1, start_ms: Some(0), ..Default::default() };
        write_row(&mut no_start, &p2, "alice", "sleep 10", None, None);
        let (_, rows2) = parse(no_start.as_bytes(), 8);
        assert_eq!(rows2[0].start_ms, None);
    }

    #[cfg(unix)]
    #[test]
    fn inspect_linux_at_classifies_fd_symlinks_via_readlinkat() {
        let tmp = crate::store::TmpDir::new("inspect-fd");
        let pdir = tmp.0.join("4242");
        let fddir = pdir.join("fd");
        std::fs::create_dir_all(&fddir).unwrap();
        std::fs::write(
            pdir.join("status"),
            "RssAnon:\t100 kB\nRssFile:\t200 kB\nRssShmem:\t50 kB\nVmSwap:\t10 kB\nvoluntary_ctxt_switches:\t7\nnonvoluntary_ctxt_switches:\t3\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("socket:[12345]", fddir.join("3")).unwrap();
        std::os::unix::fs::symlink("pipe:[67890]", fddir.join("4")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", fddir.join("5")).unwrap();
        std::os::unix::fs::symlink("anon_inode:[eventfd]", fddir.join("6")).unwrap();

        let mut out = Inspect::default();
        inspect_linux_at(tmp.0.to_str().unwrap(), 4242, &mut out);
        assert_eq!(out.fds, Some(4));
        assert_eq!((out.sockets, out.files, out.pipes), (1, 1, 1));
        assert_eq!(out.anon, Some(100 * 1024));
        assert_eq!(out.file, Some(200 * 1024));
        assert_eq!(out.shmem, Some(50 * 1024));
        assert_eq!(out.swap, Some(10 * 1024));
        assert_eq!(out.ctx, Some((7, 3)));
        // a missing process: nothing
        let mut missing = Inspect::default();
        inspect_linux_at(tmp.0.to_str().unwrap(), 4243, &mut missing);
        assert_eq!(missing, Inspect::default());
    }

    #[test]
    fn p_payload_round_trip() {
        let mut b = String::from("sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n");
        let mut p = Proc {
            pid: 77,
            cpu: Some(12.34),
            mem: Some(1 << 30),
            rd: Some(512.0),
            wr: None,
            watts: Some(1.5),
            time_s: Some(65.432),
            rdtot: Some(4096),
            wrtot: Some(0),
            ..Default::default()
        };
        // set_name would clean the tab; the wire format must cope anyway
        p.name = "my\tproc".to_string();
        write_row(&mut b, &p, "alice", "my proc --flag\twith tab", None, None);
        b += "88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n";
        let (hdr, rows) = parse(b.as_bytes(), 4);
        assert_eq!(rows.len(), 2);
        assert_eq!(hdr.sort, Key::Mem);
        assert!(hdr.keys[Key::Disk as usize] && !hdr.keys[Key::Net as usize]);
        assert!(hdr.energy_est);
        assert_eq!(hdr.procs, 412);
        assert_eq!(hdr.unreadable, 3);
        assert_eq!(hdr.interval, 4.0);
        assert_eq!(rows[0].pid, 77);
        assert_eq!(rows[0].user, "alice");
        assert!((rows[0].cpu.unwrap() - 12.3).abs() < 0.001);
        assert_eq!(rows[0].mem, Some((1u64 << 30) as f64));
        assert!(rows[0].wr.is_none() && rows[0].rx.is_none());
        assert_eq!(rows[0].name, "my proc");
        assert_eq!(rows[0].args, "my proc --flag with tab");
        assert_eq!(rows[0].time, Some(65.43));
        assert_eq!((rows[0].rdtot, rows[0].wrtot, rows[0].rxtot), (Some(4096.0), Some(0.0), None));
        assert_eq!(rows[1].name, "sh");
        assert!(rows[1].mem.is_none());
        assert!(rows[1].time.is_none() && rows[1].rdtot.is_none());
        assert!(rows[1].gpu.is_none() && rows[1].e12.is_none() && rows[1].sleep.is_empty());
        assert!(rows[0].gpu.is_none() && rows[0].sleep.is_empty());
        // GPU %, VRAM bytes, 12-hour joules, assertion codes, cgroup; e12span header
        let mut b = String::from("sort=cpu\ne12span=3600\n\n");
        let q = Proc { pid: 5, gpu: Some(12.5), gpu_mem: Some(2_147_483_648), e12: Some(3600.4), sleep: "sys,disp".into(), ..Default::default() };
        write_row(&mut b, &q, "u", "", Some("docker:a1b2c3d4e5f6"), Some("Visual Studio Code - Insiders.app"));
        let (h, r) = parse(b.as_bytes(), 4);
        assert_eq!(h.e12span, 3600.0);
        assert_eq!(r[0].gpu, Some(12.5));
        assert_eq!(r[0].gpu_mem, Some(2_147_483_648));
        assert_eq!(r[0].e12, Some(3600.0));
        assert_eq!(r[0].sleep, "sys,disp");
        assert_eq!(r[0].cgroup, "docker:a1b2c3d4e5f6");
        assert_eq!(r[0].bundle, "Visual Studio Code - Insiders.app");
        let proto_p = bedside_proto::procs::parse(b.as_bytes()).unwrap();
        assert_eq!(
            (proto_p.processes[0].gpu, proto_p.processes[0].gpu_mem, proto_p.processes[0].cgroup.as_deref(), proto_p.processes[0].app_bundle.as_deref(),),
            (Some(12.5), Some(2_147_483_648), Some("docker:a1b2c3d4e5f6"), Some("Visual Studio Code - Insiders.app"))
        );
        // an old or garbled answer: no rows, defaults
        assert!(parse(b"", 4).1.is_empty());
        let (h, r) = parse(b"sort=bogus\n\nnot-a-pid\tx\n", 4);
        assert!(r.is_empty());
        assert_eq!(h.sort, Key::Cpu);
    }

    #[test]
    fn kern_procargs2_exec_path_detects_app_bundles_without_arg_false_positives() {
        let make_procargs2 = |exec: &str, argv: &[&str]| -> Vec<u8> {
            let mut raw = Vec::new();
            raw.extend_from_slice(&(argv.len() as i32).to_le_bytes());
            raw.extend_from_slice(exec.as_bytes());
            raw.extend_from_slice(b"\0\0\0");
            for a in argv {
                raw.extend_from_slice(a.as_bytes());
                raw.push(0);
            }
            raw
        };

        // Hyphenated app name ("Visual Studio Code - Insiders.app") must match!
        let vscode = make_procargs2(
            "/Applications/Visual Studio Code - Insiders.app/Contents/MacOS/Electron",
            &["/Applications/Visual Studio Code - Insiders.app/Contents/MacOS/Electron", "--type=renderer"],
        );
        assert_eq!(proc_exec_path2(&vscode).and_then(mac_app_bundle_from_exec), Some("Visual Studio Code - Insiders.app"));

        // Nested helper bundle rolls up to the outer `.app` bundle.
        let brave_helper = make_procargs2(
            "/Applications/Brave Browser.app/Contents/Frameworks/Brave Browser Helper (Renderer).app/Contents/MacOS/Brave Browser Helper (Renderer)",
            &["Brave Browser Helper (Renderer)", "--type=renderer"],
        );
        assert_eq!(proc_exec_path2(&brave_helper).and_then(mac_app_bundle_from_exec), Some("Brave Browser.app"));

        // CLI process passing a relative or absolute `.app/Contents/...` argument must NOT match!
        let cat_rel = make_procargs2("/bin/cat", &["/bin/cat", "Applications/Foo.app/Contents/Resources/config.json"]);
        assert_eq!(proc_args2(&cat_rel, 512), "/bin/cat Applications/Foo.app/Contents/Resources/config.json");
        assert_eq!(proc_exec_path2(&cat_rel).and_then(mac_app_bundle_from_exec), None);

        let open_abs = make_procargs2("/usr/bin/open", &["/usr/bin/open", "/Applications/Safari.app/Contents/Info.plist"]);
        assert_eq!(proc_exec_path2(&open_abs).and_then(mac_app_bundle_from_exec), None);
    }

    #[test]
    fn cgroup_v2_label_normalization_covers_containers_systemd_and_edge_cases() {
        use crate::collect::cgroup::{MAX_CGROUP_LABEL_LEN, normalize_cgroup_label, parse_proc_cgroup_label};

        // Docker (systemd scope & cgroupfs, plus inner systemd slice inside container)
        assert_eq!(parse_proc_cgroup_label("0::/system.slice/docker-a1b2c3d4e5f678901234567890abcdef.scope\n").as_deref(), Some("docker:a1b2c3d4e5f6"));
        assert_eq!(parse_proc_cgroup_label("0::/docker/deadbeef1234567890\n").as_deref(), Some("docker:deadbeef1234"));
        assert_eq!(
            parse_proc_cgroup_label("0::/system.slice/docker-0123456789abcdef0123456789abcdef.scope/system.slice/nginx.service\n").as_deref(),
            Some("docker:0123456789ab")
        );
        // Docker daemon itself is a systemd service, not a container
        assert_eq!(parse_proc_cgroup_label("0::/system.slice/docker.service\n").as_deref(), Some("docker.service"));

        // Podman (rootless & rootful)
        assert_eq!(
            parse_proc_cgroup_label("0::/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-abcdef0123456789abcdef.scope/container\n").as_deref(),
            Some("podman:abcdef012345")
        );
        assert_eq!(parse_proc_cgroup_label("0::/machine.slice/libpod-conmon-1122334455667788.scope\n").as_deref(), Some("podman:112233445566"));

        // Containerd / Kubernetes / CRI-O
        assert_eq!(
            parse_proc_cgroup_label("0::/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod999.slice/cri-containerd-fedcba98765432100000.scope\n")
                .as_deref(),
            Some("ctr:fedcba987654")
        );
        assert_eq!(parse_proc_cgroup_label("0::/kubepods/burstable/pod1234/99887766554433221100aabbccdd\n").as_deref(), Some("ctr:998877665544"));
        assert_eq!(
            parse_proc_cgroup_label("0::/kubepods.slice/kubepods-besteffort.slice/crio-aabbccddeeff00112233.scope\n").as_deref(),
            Some("crio:aabbccddeeff")
        );

        // LXC & systemd-nspawn (with systemd \x2d escape)
        assert_eq!(parse_proc_cgroup_label("0::/lxc.payload.web01/system.slice/nginx.service\n").as_deref(), Some("lxc:web01"));
        assert_eq!(parse_proc_cgroup_label("0::/machine.slice/machine-lxc\\x2d101.scope\n").as_deref(), Some("lxc:101"));
        assert_eq!(parse_proc_cgroup_label("0::/machine.slice/machine-my\\x2dbox.scope/system.slice/dbus.service\n").as_deref(), Some("nspawn:my-box"));

        // Systemd services, sessions, user app scopes, init.scope
        assert_eq!(parse_proc_cgroup_label("0::/system.slice/postgresql.service\n").as_deref(), Some("postgresql.service"));
        assert_eq!(parse_proc_cgroup_label("0::/user.slice/user-1000.slice/session-2.scope\n").as_deref(), Some("session-2.scope"));
        assert_eq!(
            parse_proc_cgroup_label("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.mozilla.firefox-1a2b3c4d.scope\n").as_deref(),
            Some("org.mozilla.firefox")
        );
        assert_eq!(
            parse_proc_cgroup_label("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.mozilla.firefox-12345.scope\n").as_deref(),
            Some("org.mozilla.firefox")
        );
        assert_eq!(
            parse_proc_cgroup_label("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-graphical.slice/app-Hyprland-foot-fee367ef.scope\n")
                .as_deref(),
            Some("foot")
        );
        assert_eq!(
            parse_proc_cgroup_label(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-graphical.slice/app-Hyprland-omarchy\\x2ddrive\\x2dautomount-4faa4c88.scope\n"
            )
            .as_deref(),
            Some("omarchy-drive-automount")
        );
        // Escaped hyphen belongs to the app ID, not a launcher prefix
        assert_eq!(
            parse_proc_cgroup_label("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-sway\\x2dnotification\\x2dcenter-1a2b3c4d.scope\n")
                .as_deref(),
            Some("sway-notification-center")
        );
        assert_eq!(
            parse_proc_cgroup_label("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-sway-foot-1a2b3c4d.scope\n").as_deref(),
            Some("foot")
        );
        assert_eq!(
            parse_proc_cgroup_label(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-graphical.slice/tmux-spawn-0a72f41a-db34-47f5-ae86-33965b12c739.scope\n"
            )
            .as_deref(),
            Some("tmux")
        );
        assert_eq!(parse_proc_cgroup_label("0::/user.slice/user-1000.slice/user@1000.service/init.scope\n").as_deref(), Some("user@1000.service"));
        assert_eq!(parse_proc_cgroup_label("0::/init.scope\n").as_deref(), Some("init.scope"));

        // Hybrid v1+v2 picks 0:: line
        let hybrid = "12:memory:/docker/old\n0::/system.slice/redis.service\r\n";
        assert_eq!(parse_proc_cgroup_label(hybrid).as_deref(), Some("redis.service"));

        // Root cgroup, empty, traversal, and v1-only -> None
        assert_eq!(parse_proc_cgroup_label("0::/\n"), None);
        assert_eq!(parse_proc_cgroup_label("0::\n"), None);
        assert_eq!(parse_proc_cgroup_label("1:name=systemd:/system.slice/foo.service\n"), None);
        assert_eq!(normalize_cgroup_label("/system.slice/../etc/passwd"), None);

        // Length capping, tab/control sanitization, and multibyte UTF-8 short_id safety
        let long = format!("/system.slice/{}.service", "a".repeat(120));
        let capped = normalize_cgroup_label(&long).unwrap();
        assert!(capped.len() <= MAX_CGROUP_LABEL_LEN);
        let tab = normalize_cgroup_label("/system.slice/foo\tbar.service").unwrap();
        assert!(!tab.contains('\t') && tab == "foo bar.service");
        assert_eq!(normalize_cgroup_label("/docker/abcdefghijkéx").as_deref(), Some("docker:abcdefghijk"));
        assert_eq!(normalize_cgroup_label("/podman/abcdefghijkéx").as_deref(), Some("podman:abcdefghijk"));
        assert_eq!(normalize_cgroup_label("/containerd/abcdefghijkéx").as_deref(), Some("ctr:abcdefghijk"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_fake_proc_cgroup_extraction_and_meta_caching() {
        let root = crate::store::TmpDir::new("fakeproc-cgroup");
        fake_proc(&root.0, 100, 1000, 77, 0);
        fake_proc(&root.0, 200, 500, 88, 0);
        fake_write(&root.0.join("100"), "cgroup", "0::/system.slice/docker-a1b2c3d4e5f67890.scope\n");
        fake_write(&root.0.join("200"), "cgroup", "0::/\n");

        let mut s = Scanner::new_at(root.0.to_str().unwrap());
        s.scan(1_000_000_000, None);
        let mut out = String::new();
        s.write(&mut out, Opts { key: Key::Cpu, n: 10, args: false });
        let (_, rows) = parse(out.as_bytes(), 10);
        let r100 = rows.iter().find(|r| r.pid == 100).unwrap();
        let r200 = rows.iter().find(|r| r.pid == 200).unwrap();
        assert_eq!(r100.cgroup, "docker:a1b2c3d4e5f6");
        assert_eq!(r200.cgroup, "");

        // Remove `/proc/100/cgroup` and run a steady-state scan + write (including
        // toggling `args: true` so meta misses TTL/args check): cgroup stays cached
        // for the same `(pid, start)` with zero `/proc/<pid>/cgroup` re-reads.
        std::fs::remove_file(root.0.join("100/cgroup")).unwrap();
        fake_proc(&root.0, 100, 1100, 77, 0);
        s.scan(3_000_000_000, None);
        out.clear();
        s.write(&mut out, Opts { key: Key::Cpu, n: 10, args: true });
        let (_, rows2) = parse(out.as_bytes(), 10);
        assert_eq!(rows2.iter().find(|r| r.pid == 100).unwrap().cgroup, "docker:a1b2c3d4e5f6");

        // Reused PID with a different start invalidates cache and reads the new cgroup.
        fake_proc(&root.0, 100, 10, 999, 0);
        fake_write(&root.0.join("100"), "cgroup", "0::/system.slice/postgres.service\n");
        s.scan(5_000_000_000, None);
        out.clear();
        s.write(&mut out, Opts { key: Key::Cpu, n: 10, args: false });
        let (_, rows3) = parse(out.as_bytes(), 10);
        assert_eq!(rows3.iter().find(|r| r.pid == 100).unwrap().cgroup, "postgres.service");
    }

    #[test]
    fn meta_cache_preserves_cgroup_across_writes_for_same_pid_and_start() {
        let mut s = Scanner::new();
        s.list.push(Proc { pid: 42, name: "worker".into(), mem: Some(1024), ..Default::default() });
        s.prev.insert(42, Prev { start: 555, ..Default::default() });
        s.meta.insert(
            42,
            ProcMeta {
                start: 555,
                epoch: s.scan_gen,
                ppid: 1,
                state: 'S',
                name: "worker".into(),
                user: "alice".into(),
                args: Some("worker --run".into()),
                cgroup: Some(Some("docker:a1b2c3d4e5f6".into())),
                bundle: None,
            },
        );
        let mut out = String::new();
        s.write(&mut out, Opts { key: Key::Mem, n: 5, args: true });
        let (_, rows) = parse(out.as_bytes(), 5);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cgroup, "docker:a1b2c3d4e5f6");
        let proto_p = bedside_proto::procs::parse(out.as_bytes()).unwrap();
        assert_eq!(proto_p.processes[0].cgroup.as_deref(), Some("docker:a1b2c3d4e5f6"));
    }

    #[test]
    fn a_live_scan_of_this_machine() {
        let mut s = Scanner::new();
        s.scan(sys::mono_ns(), Some(10.0));
        std::thread::sleep(std::time::Duration::from_millis(50));
        s.scan(sys::mono_ns(), Some(10.0));
        assert!(!s.list.is_empty());
        // our own process is readable and has memory
        let me = std::process::id() as i32;
        let p = s.list.iter().find(|p| p.pid == me).expect("own process listed");
        assert!(p.mem.unwrap() > 0);
        assert!(p.cpu.is_some());
        #[cfg(target_os = "macos")]
        if s.gpu_have_prev {
            assert!(p.gpu.is_some_and(|g| (0.0..=100.0).contains(&g)), "gpu={:?}", p.gpu);
        }
        let mut b = String::new();
        s.write(&mut b, Opts { key: Key::Mem, n: 5, args: true });
        let (_, rows) = parse(b.as_bytes(), 8);
        assert!(!rows.is_empty() && rows.len() <= 5);
        assert!(!rows[0].name.is_empty());
        #[cfg(target_os = "macos")]
        if s.gpu_have_prev {
            assert!(rows[0].gpu.is_some_and(|g| (0.0..=100.0).contains(&g)), "row gpu={:?}", rows[0].gpu);
        }
        if rows.len() > 1 {
            assert!(rows[0].mem.unwrap() >= rows[1].mem.unwrap());
        }
    }

    /// A name asked for is looked for among all processes, not the top
    /// ones; users and arguments are not (a client may not be sent them).
    #[test]
    fn a_name_is_found_below_the_top_rows() {
        let mut s = Scanner::new();
        s.scan(sys::mono_ns(), None);
        let o = Opts { key: Key::Mem, n: 1, args: true };
        let all = s.list.len();
        let mut ask = |text: &str| {
            let mut b = String::new();
            s.write_named(&mut b, o, text);
            let (h, rows) = parse(b.as_bytes(), 8);
            (h.matches.unwrap(), rows)
        };
        let me = std::process::id().to_string();
        let (n, rows) = ask(&me);
        assert!((1..=all).contains(&n) && rows.len() == 1, "{n}");
        let name = rows[0].name.clone();
        let (n, rows) = ask(&name.to_uppercase());
        assert!(n >= 1 && rows.len() == 1, "{name}");
        assert!(rows[0].name.to_lowercase().contains(&name.to_lowercase()));
        // this test's arguments hold no such name
        assert_eq!(ask("no process is called this").0, 0);
    }

    /// The start time, process group and foreground group columns, read
    /// back as bedside-proto's parser reads them: this process started
    /// before now and after the machine booted, and is in a group.
    #[test]
    fn own_process_start_and_groups() {
        let mut s = Scanner::new();
        s.scan(sys::mono_ns(), None);
        let mut b = String::new();
        s.write_pids(&mut b, Opts { key: Key::Mem, n: 10, args: false }, &[std::process::id()]);
        let p = bedside_proto::procs::parse(b.as_bytes()).unwrap();
        let me = p.processes.iter().find(|r| r.pid == std::process::id()).expect("own process");
        let start = me.start.expect("start time");
        let now = std::time::SystemTime::now();
        assert!(start <= now && start > now - std::time::Duration::from_secs(86400 * 365), "{start:?}");
        #[cfg(unix)]
        {
            // SAFETY: getpgrp cannot fail.
            assert_eq!(me.pgid, Some(unsafe { libc::getpgrp() } as u32));
        }
        #[cfg(windows)]
        assert_eq!((me.pgid, me.tpgid), (None, None));
    }

    /// Linux, on a made-up /proc: start = btime + starttime ticks; the
    /// groups from stat, no foreground group without a terminal.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_start_time_and_groups_from_a_fake_proc() {
        let root = crate::store::TmpDir::new("fakeproc-start");
        fake_proc(&root.0, 100, 1000, 250, 0);
        fake_write(&root.0, "stat", "cpu 1 2 3\nbtime 1700000000\n");
        let mut s = Scanner::new_at(root.0.to_str().unwrap());
        s.scan(1_000_000_000, None);
        let mut b = String::new();
        s.write(&mut b, Opts { key: Key::Cpu, n: 5, args: false });
        let p = bedside_proto::procs::parse(b.as_bytes()).unwrap();
        let r = &p.processes[0];
        // SAFETY: sysconf has no memory arguments.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
        assert_eq!(r.start, Some(std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_700_000_000_000 + 250_000 / hz)));
        assert_eq!((r.pgid, r.tpgid), (Some(1), None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_fake_proc_drm_fdinfo_populates_gpu_and_gpu_mem_on_selected_pids() {
        let root = crate::store::TmpDir::new("fakeproc-drm");
        fake_proc(&root.0, 100, 1000, 77, 0);
        fake_proc(&root.0, 200, 500, 88, 0);
        let p100 = root.0.join("100");
        std::fs::create_dir_all(p100.join("fd")).unwrap();
        std::fs::create_dir_all(p100.join("fdinfo")).unwrap();
        std::os::unix::fs::symlink("/dev/dri/renderD128", p100.join("fd/3")).unwrap();
        std::fs::write(
            p100.join("fdinfo/3"),
            "drm-driver:\tamdgpu\ndrm-client-id:\t1\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t128 MiB\ndrm-engine-compute:\t1000000000 ns\n",
        )
        .unwrap();

        let mut s = Scanner::new_at(root.0.to_str().unwrap());
        s.drm = Some(crate::procgpu::ProcDrmScan::new_at(root.0.to_str().unwrap()));
        s.scan(1_000_000_000, None);
        let mut b = String::new();
        s.write_pids_at(&mut b, Opts { key: Key::Cpu, n: 10, args: false }, &[100, 200], 1_000_000_000);
        let p1 = bedside_proto::procs::parse(b.as_bytes()).unwrap();
        let r100 = p1.processes.iter().find(|r| r.pid == 100).unwrap();
        let r200 = p1.processes.iter().find(|r| r.pid == 200).unwrap();
        // First scan: baseline only for gpu%, immediate VRAM bytes
        assert_eq!((r100.gpu, r100.gpu_mem), (None, Some(128 << 20)));
        assert_eq!((r200.gpu, r200.gpu_mem), (None, None));

        // Second scan 2s later: +1.5 s busy -> 75.0%, VRAM 256 MiB
        std::fs::write(
            p100.join("fdinfo/3"),
            "drm-driver:\tamdgpu\ndrm-client-id:\t1\ndrm-pdev:\t0000:03:00.0\ndrm-resident-vram:\t256 MiB\ndrm-engine-compute:\t2500000000 ns\n",
        )
        .unwrap();
        s.scan(3_000_000_000, None);
        b.clear();
        s.write_pids_at(&mut b, Opts { key: Key::Cpu, n: 10, args: false }, &[100], 3_000_000_000);
        let p2 = bedside_proto::procs::parse(b.as_bytes()).unwrap();
        assert_eq!(p2.processes.len(), 1);
        assert_eq!((p2.processes[0].gpu, p2.processes[0].gpu_mem), (Some(75.0), Some(256 << 20)));
        // Repeating write_pids on the same scan reuses the merged reading without double-counting VRAM
        b.clear();
        s.write_pids_at(&mut b, Opts { key: Key::Cpu, n: 10, args: false }, &[100], 3_100_000_000);
        let p2b = bedside_proto::procs::parse(b.as_bytes()).unwrap();
        assert_eq!((p2b.processes[0].gpu, p2b.processes[0].gpu_mem), (Some(75.0), Some(256 << 20)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_keeps_stat_fds_between_scans_and_drops_them_on_reset() {
        let mut s = Scanner::new();
        s.scan(sys::mono_ns(), None);
        let n1 = s.open_fds;
        assert!(n1 > 0 && n1 <= s.fd_budget);
        std::thread::sleep(std::time::Duration::from_millis(20));
        s.scan(sys::mono_ns(), Some(10.0));
        // the same processes reuse their fds: no growth beyond new arrivals
        assert!(s.open_fds <= n1 + 64);
        let held: usize = s.prev.values().map(|v| usize::from(v.stat_fd.is_some()) + usize::from(v.io_fd.is_some())).sum();
        assert_eq!(s.open_fds, held);
        s.reset();
        assert_eq!(s.open_fds, 0);
    }

    #[test]
    fn scan_period_2s_up_to_about_1000_processes_4s_above_with_hysteresis() {
        let (sm, lg) = (PERIOD_SMALL_NS, PERIOD_LARGE_NS);
        assert_eq!(next_period(sm, 0), sm);
        assert_eq!(next_period(sm, 1100), sm);
        assert_eq!(next_period(sm, 1101), lg);
        assert_eq!(next_period(lg, 1101), lg);
        assert_eq!(next_period(lg, 1000), lg); // between: no flapping
        assert_eq!(next_period(lg, 900), lg);
        assert_eq!(next_period(lg, 899), sm);
        assert_eq!(next_period(sm, 1000), sm);
        let mut m = PowerMean::default();
        assert_eq!(m.take(Some(7.0)), Some(7.0));
        assert_eq!(m.take(None), None);
        m.add(Some(10.0));
        m.add(None);
        m.add(Some(f64::NAN));
        m.add(Some(20.0));
        assert_eq!(m.take(Some(99.0)), Some(15.0));
        assert_eq!(m.take(Some(99.0)), Some(99.0)); // cleared
    }

    /// Regression: nettop ran on the caller's thread, the daemon's only one.
    #[test]
    fn network_readings_come_from_another_thread() {
        let mut a = NetReading::default().next(1_000_000_000, "time,,\nfoo.12,1000,200,\nbar.7,50,0,\n");
        assert_eq!((a.totals.len(), a.rates.len()), (2, 0));
        a = a.next(3_000_000_000, "foo.12,3000,100,\nnew.9,1,1,\n");
        assert_eq!(a.rates.get(&12), Some(&[1000.0, 0.0]));
        assert!(!a.rates.contains_key(&9) && !a.totals.contains_key(&7));

        static GATE: std::sync::OnceLock<(std::sync::Mutex<bool>, std::sync::Condvar)> = std::sync::OnceLock::new();
        let (lock, cv) = GATE.get_or_init(|| (std::sync::Mutex::new(false), std::sync::Condvar::new()));
        *lock.lock().unwrap() = false;
        fn slow() -> Option<String> {
            let (lock, cv) = GATE.get().unwrap();
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
            Some("foo.12,1000,200,\n".into())
        }
        let mut p = NetPoller::default();
        let t0 = sys::mono_ns();
        let seen = |p: &NetPoller| {
            let mut n = 0;
            p.with_latest(sys::mono_ns(), |r| n = r.totals.len());
            n
        };
        p.want(t0, slow);
        assert_eq!(seen(&p), 0);
        assert!(sys::mono_ns() - t0 < 250_000_000, "waited for the reading");
        *lock.lock().unwrap() = true;
        cv.notify_all();
        let until = t0 + 20_000_000_000;
        while seen(&p) == 0 && sys::mono_ns() < until {
            p.want(sys::mono_ns(), slow);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(seen(&p), 1);
        // nobody wants it any more: nothing is shown
        p.shared.until_ns.store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(seen(&p), 0);
    }

    /// Regression: huge values from /proc overflowed (an abort in release
    /// builds), and CPU and time assumed 100 ticks a second.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_absurd_proc_values_saturate_and_the_tick_rate_counts() {
        let root = crate::store::TmpDir::new("fakeproc-huge");
        let stat = |pid: i32, ticks: u64| {
            fake_write(&root.0.join(pid.to_string()), "stat", &format!("{pid} (x) S 1 1 1 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 7 100 {} 0\n", u64::MAX));
        };
        for pid in [10, 11, 12] {
            stat(pid, if pid == 12 { 1000 } else { 0 });
        }
        let mut s = Scanner::new_at(root.0.to_str().unwrap());
        s.hz = 1000;
        s.scan(1_000_000_000, Some(10.0));
        assert_eq!(s.list[0].mem, Some(u64::MAX));
        stat(10, u64::MAX);
        stat(11, u64::MAX);
        stat(12, 2000);
        s.scan(3_000_000_000, Some(10.0));
        let p = s.list.iter().find(|p| p.pid == 12).unwrap();
        assert_eq!((p.time_s, p.cpu), (Some(2.0), Some(50.0)));
    }

    #[test]
    fn status_detail_saturates() {
        let mut i = Inspect::default();
        parse_status_detail(&format!("RssAnon: {} kB\nVmSwap: 2 kB\n", u64::MAX), &mut i);
        assert_eq!((i.anon, i.swap), (Some(u64::MAX), Some(2048)));
    }

    /// (raw fd, (dev, ino)) of a kept fd, to see it closed later.
    #[cfg(unix)]
    fn fd_id(fd: &Option<OwnedFd>) -> (i32, (u64, u64)) {
        let f = fd.as_ref().expect("fd kept");
        let m = std::fs::File::from(f.try_clone().unwrap()).metadata().unwrap();
        (f.as_raw_fd(), (sys::MetadataExt::dev(&m), sys::MetadataExt::ino(&m)))
    }

    #[cfg(unix)]
    #[test]
    fn prev_fds_close_with_their_entry_and_are_counted() {
        let d = crate::store::TmpDir::new("prevfd");
        let open = |n: &str| -> Option<OwnedFd> {
            std::fs::write(d.0.join(n), n).unwrap();
            Some(std::fs::File::open(d.0.join(n)).unwrap().into())
        };
        let mut map: HashMap<i32, Prev, sys::FastBuildHasher> = HashMap::default();
        map.insert(1, Prev { stat_fd: open("s1"), io_fd: open("i1"), ..Default::default() });
        map.insert(2, Prev { stat_fd: open("s2"), ..Default::default() });
        let ids = [fd_id(&map[&1].stat_fd), fd_id(&map[&1].io_fd), fd_id(&map[&2].stat_fd)];
        assert!(ids.iter().all(|&(fd, id)| sys::fd_is(fd, id)));
        // values() copies the readings, not the fds
        assert!(map[&1].values().stat_fd.is_none());
        // removing an entry closes its fds
        drop(map.remove(&2));
        assert!(!sys::fd_is(ids[2].0, ids[2].1));
        assert!(sys::fd_is(ids[0].0, ids[0].1));
        // close_fds closes and uncounts what the entries hold
        let mut open_fds = 2;
        Scanner::close_fds(&mut map, &mut open_fds);
        assert_eq!(open_fds, 0);
        assert!(ids[..2].iter().all(|&(fd, id)| !sys::fd_is(fd, id)));
        assert!(map[&1].stat_fd.is_none() && map[&1].io_fd.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_fake_proc_fds_close_when_the_process_goes_or_the_scanner_drops() {
        let root = crate::store::TmpDir::new("fakeproc-fds");
        fake_proc(&root.0, 100, 1000, 77, 0);
        fake_proc(&root.0, 200, 500, 88, 0);
        fake_write(&root.0, "uptime", "1 1\n"); // not a process
        let mut s = Scanner::new_at(root.0.to_str().unwrap());
        let ms = 1_000_000u64;
        s.scan(1000 * ms, None);
        assert_eq!(s.list.len(), 2);
        assert_eq!(s.open_fds, 4); // stat and io of each
        let (st100, io100, st200) = (fd_id(&s.prev[&100].stat_fd), fd_id(&s.prev[&100].io_fd), fd_id(&s.prev[&200].stat_fd));
        // kept fds are reused while the process lives
        fake_proc(&root.0, 100, 1100, 77, 4096);
        s.scan(3000 * ms, None);
        assert_eq!(s.open_fds, 4);
        assert_eq!(fd_id(&s.prev[&100].stat_fd), st100);
        assert_eq!(fd_id(&s.prev[&100].io_fd), io100);
        assert_eq!(s.list.iter().find(|p| p.pid == 100).unwrap().rd, Some(2048.0));
        // a process that is gone: its fds close after the next scan; rename
        // instead of unlinking so the inodes stay allocated until cleanup and
        // cannot be recycled by a parallel test before fd_is() checks them
        std::fs::rename(root.0.join("100"), root.0.join("gone-100")).unwrap();
        s.scan(5000 * ms, None);
        assert_eq!(s.list.len(), 1);
        assert_eq!(s.open_fds, 2);
        assert!(!sys::fd_is(st100.0, st100.1) && !sys::fd_is(io100.0, io100.1));
        assert!(sys::fd_is(st200.0, st200.1));
        drop(s);
        assert!(!sys::fd_is(st200.0, st200.1));
    }

    #[cfg(target_os = "linux")]
    fn fake_write(dir: &std::path::Path, name: &str, data: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), data).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn fake_proc(root: &std::path::Path, pid: i32, ticks: u64, start: u64, rd: u64) {
        let dir = root.join(pid.to_string());
        fake_write(&dir, "stat", &format!("{pid} (x y) S 1 1 1 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 {start} 100 25 0\n"));
        fake_write(&dir, "io", &format!("rchar: 1\nread_bytes: {rd}\nwrite_bytes: 0\n"));
    }

    #[cfg(target_os = "linux")]
    fn fake_stat_only(root: &std::path::Path, pid: i32) {
        fake_write(&root.join(pid.to_string()), "stat", &format!("{pid} (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 {pid} 100 25 0\n"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_fake_proc_root_the_period_follows_the_process_count_rates_over_the_elapsed_time() {
        let root = crate::store::TmpDir::new("fakeproc-period");
        fake_proc(&root.0, 100, 1000, 77, 0);
        fake_proc(&root.0, 200, 500, 88, 0);
        // 1,148 idle processes: 1,150 in all
        for i in 0..1148 {
            fake_stat_only(&root.0, 1000 + i);
        }
        let mut s = Scanner::new_at(root.0.to_str().unwrap());
        let ms = 1_000_000u64;
        let find = |s: &Scanner, pid: i32| s.list.iter().find(|p| p.pid == pid).cloned().unwrap();
        assert_eq!(s.period_ns, PERIOD_SMALL_NS);
        s.scan(1000 * ms, Some(10.0));
        assert_eq!(s.list.len(), 1150);
        // above 1,100: 4 s, but the scan after a first reading comes at 2 s
        assert_eq!(s.period_ns, PERIOD_LARGE_NS);
        assert_eq!(s.period_now(), PERIOD_SMALL_NS);
        assert!(!s.due(2900 * ms, 0) && s.due(3000 * ms, 0));
        s.scan(3000 * ms, Some(10.0));
        assert_eq!(s.period_now(), PERIOD_LARGE_NS);
        assert!(!s.due(6900 * ms, 0) && s.due(6900 * ms, 100 * ms) && s.due(7000 * ms, 0));
        {
            let mut b = String::new();
            s.write(&mut b, Opts { key: Key::Cpu, n: 1, args: false });
            let (hdr, _) = parse(b.as_bytes(), 1);
            assert_eq!(hdr.interval, 4.0);
            assert_eq!(hdr.procs, 1150);
        }
        // 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
        // too; package power over the window is 12 W: rates are per second of
        // the 4 s, not of 2 s
        fake_proc(&root.0, 100, 1200, 77, 8192);
        fake_proc(&root.0, 200, 700, 88, 0);
        s.scan(7000 * ms, Some(12.0));
        let p = find(&s, 100);
        assert!((s.window_s - 4.0).abs() < 1e-9);
        assert!((p.cpu.unwrap() - 50.0).abs() < 0.001);
        assert_eq!(p.rd, Some(2048.0));
        assert!((p.watts.unwrap() - 6.0).abs() < 0.001); // half the ticks
        assert!((find(&s, 200).watts.unwrap() - 6.0).abs() < 0.001);
        assert_eq!(find(&s, 1000).cpu, Some(0.0));
        // down to 950 (between the thresholds): stays at 4 s
        for i in 948..1148 {
            std::fs::remove_dir_all(root.0.join((1000 + i).to_string())).unwrap();
        }
        s.scan(11000 * ms, Some(10.0));
        assert_eq!(s.list.len(), 950);
        assert_eq!(s.period_ns, PERIOD_LARGE_NS);
        // below 900: back to 2 s
        for i in 848..948 {
            std::fs::remove_dir_all(root.0.join((1000 + i).to_string())).unwrap();
        }
        s.scan(15000 * ms, Some(10.0));
        assert_eq!(s.list.len(), 850);
        assert_eq!(s.period_ns, PERIOD_SMALL_NS);
        // up to 1,050 (between): stays at 2 s
        for i in 848..1048 {
            fake_stat_only(&root.0, 1000 + i);
        }
        s.scan(17000 * ms, Some(10.0));
        assert_eq!(s.list.len(), 1050);
        assert_eq!(s.period_ns, PERIOD_SMALL_NS);
        // a pause keeps the period (it follows the host) but needs a new window
        s.reset();
        assert!(s.due(17001 * ms, 0));
        assert_eq!(s.period_now(), PERIOD_SMALL_NS);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_scanner_uses_helper_socket_when_available() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = crate::store::TmpDir::new("phlp");
        let sock = dir.0.join("h.sock").to_string_lossy().into_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock.clone();
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let h = std::thread::spawn(move || {
            let _ = crate::macos_helper::serve(&sock_bg, Some(uid), None, false, Some(&stop_bg));
        });
        for _ in 0..40 {
            if crate::macos_helper::probe_path(&sock) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        let mut sc = Scanner::new_with_helper(sock);
        sc.scan(1_000_000_000, None);
        sc.scan(3_000_000_000, None);
        assert!(sc.helper.is_active());
        let mut out = String::new();
        sc.write(&mut out, Opts { key: Key::Mem, n: 20, args: true });
        let (_hdr, rows) = parse(out.as_bytes(), 20);
        assert!(!rows.is_empty());
        assert!(rows.iter().any(|r| !r.name.is_empty() && !r.user.is_empty()));

        stop.store(true, Ordering::Relaxed);
        let _ = h.join();
    }

    #[test]
    fn time_key_menu_actions_and_status_detail() {
        let list = vec![
            Proc { pid: 1, time_s: Some(5.0), ..Default::default() },
            Proc { pid: 2, time_s: Some(50.0), ..Default::default() },
            Proc { pid: 3, ..Default::default() },
        ];
        let top = top_n(&list, Key::Time, 3);
        assert_eq!(top.iter().map(|&i| list[i].pid).collect::<Vec<_>>(), vec![2, 1, 3]);
        assert_eq!(Key::from_u8(5), Some(Key::Time));
        assert_eq!(Key::from_name("time"), Some(Key::Time));
        assert!(Scanner::new().keys_text().ends_with(",time"));
        #[cfg(unix)]
        {
            assert_eq!(PAction::from_menu_key(b'2'), Some(PAction::Signal(sig::SIGKILL, "KILL")));
            assert_eq!(PAction::from_menu_key(b'5'), Some(PAction::Signal(sig::SIGSTOP, "STOP")));
            assert_eq!(PAction::from_menu_key(b'7'), None);
            assert_eq!(PAction::Renice(5).label(), "nice +5");
        }
        #[cfg(windows)]
        {
            assert_eq!(PAction::from_menu_key(b'2'), Some(PAction::Signal(sig::SIGSTOP, "suspend")));
            assert_eq!(PAction::from_menu_key(b'4'), None);
            assert_eq!(PAction::Signal(sig::SIGTERM, "end").label(), "end");
            assert_eq!(PAction::Renice(5).label(), "priority down");
            use crate::win::procs::{priority_name, step_nice};
            assert_eq!(
                [step_nice(0, true), step_nice(10, true), step_nice(19, true), step_nice(10, false), step_nice(-10, false), step_nice(-20, true)],
                [10, 19, 19, 0, -10, -5]
            );
            assert_eq!(
                [priority_name(19), priority_name(10), priority_name(0), priority_name(-5), priority_name(-10)],
                ["low", "below normal", "normal", "above normal", "high"]
            );
        }
        assert_eq!(PAction::from_menu_key(b'-'), Some(PAction::Renice(-RENICE_STEP)));
        assert!(act(1, PAction::Signal(sig::SIGCONT, "CONT")).is_err());
        assert!(act(0, PAction::Renice(5)).is_err());
        let mut d = Inspect::default();
        parse_status_detail(
            "Name:\tx\nVmSwap:\t     8 kB\nRssAnon:\t    1024 kB\nRssFile:\t  512 kB\nRssShmem:\t       0 kB\nvoluntary_ctxt_switches:\t12\nnonvoluntary_ctxt_switches:\t3\n",
            &mut d,
        );
        assert_eq!((d.anon, d.file, d.shmem, d.swap, d.ctx), (Some(1 << 20), Some(512 << 10), Some(0), Some(8 << 10), Some((12, 3))));
        assert_eq!([fd_kind(b"socket:[123]"), fd_kind(b"/dev/null"), fd_kind(b"pipe:[9]"), fd_kind(b"anon_inode:[eventfd]")], [0, 1, 2, 3]);
    }

    /// Wall time of the process scan and of a `P` answer on this machine
    /// (cargo test -- --ignored --nocapture windows_proc_costs).
    #[test]
    #[cfg(windows)]
    #[ignore]
    fn windows_proc_costs() {
        let mut s = Scanner::new();
        s.scan(sys::mono_ns(), None);
        let time = |name: &str, n: u64, f: &mut dyn FnMut()| {
            let mut v: Vec<u64> = (0..n)
                .map(|_| {
                    let t0 = sys::mono_ns();
                    f();
                    sys::mono_ns() - t0
                })
                .collect();
            v.sort_unstable();
            eprintln!("{name:28} median {:6} us  min {:6} us", v[v.len() / 2] / 1000, v[0] / 1000);
        };
        time("scan", 20, &mut || s.scan(sys::mono_ns(), None));
        let mut out = String::new();
        time("write cpu top 40, args", 20, &mut || {
            out.clear();
            s.write(&mut out, Opts { key: Key::Cpu, n: 40, args: true });
        });
        time("write cpu top 40, no args", 20, &mut || {
            out.clear();
            s.write(&mut out, Opts { key: Key::Cpu, n: 40, args: false });
        });
        let pids: Vec<u32> = s.list.iter().map(|p| p.pid as u32).collect();
        time(&format!("user_of x{}", pids.len()), 5, &mut || {
            for &p in &pids {
                std::hint::black_box(crate::win::procs::user_of(p));
            }
        });
        let mut scratch = Vec::new();
        time(&format!("command_line x{}", pids.len()), 5, &mut || {
            for &p in &pids {
                std::hint::black_box(crate::win::command_line(p, &mut scratch));
            }
        });
        eprintln!("{} processes, answer {} bytes", s.list.len(), out.len());
    }

    #[test]
    #[cfg(windows)]
    fn inspector_reads_this_process_windows() {
        let me = std::process::id() as i32;
        let d = inspect(me);
        // a priority class (CI runners start tests below normal)
        assert!(matches!(d.nice, Some(-10 | -5 | 0 | 10 | 19)), "{d:?}");
        assert!(d.fds.unwrap() >= 3 && d.resident.unwrap() > 0 && d.anon.unwrap() > 0 && d.commit.unwrap() > 0 && d.csw.unwrap() > 0, "{d:?}");
        assert!(d.swap.is_none(), "Windows should not misreport private commit as swap: {d:?}");
        assert!(d.arch.is_none_or(|a| matches!(a, "ARM64" | "x64" | "x86" | "x64 (Prism)" | "x86 (Prism)")), "{d:?}");

        // Windows service attribution keeps win_svcs authoritative across refreshes
        // without retaining stopped services or duplicating svchost arg prefixes.
        let mut sc = Scanner::new();
        sc.win_svcs_ns = sys::mono_ns().max(1);
        sc.win_svcs.insert(9999, "svc:Dhcp".into());
        sc.list.push(Proc { pid: 9999, ppid: 4, state: 'S', threads: 2, name: "svchost".into(), mem: Some(4096), ..Default::default() });
        sc.prev.insert(9999, Prev { start: 12345, ..Default::default() });
        sc.meta.insert(
            9999,
            ProcMeta {
                start: 12345,
                epoch: sc.scan_gen,
                ppid: 4,
                state: 'S',
                name: "svchost".into(),
                user: "SYSTEM".into(),
                args: Some(r"C:\Windows\system32\svchost.exe -k LocalService".into()),
                cgroup: Some(None),
                bundle: None,
            },
        );
        let mut w1 = String::new();
        sc.write(&mut w1, Opts { key: Key::Mem, n: 5, args: true });
        let r1 = parse(w1.as_bytes(), 5).1;
        assert_eq!(r1[0].cgroup, "svc:Dhcp");
        assert!(r1[0].args.starts_with("Dhcp · C:\\Windows"), "{}", r1[0].args);

        // Service set changes: no duplicate prefix
        sc.win_svcs.insert(9999, "svc:Dhcp,EventLog".into());
        let mut w2 = String::new();
        sc.write(&mut w2, Opts { key: Key::Mem, n: 5, args: true });
        let r2 = parse(w2.as_bytes(), 5).1;
        assert_eq!(r2[0].cgroup, "svc:Dhcp,EventLog");
        assert_eq!(r2[0].args, r"Dhcp,EventLog · C:\Windows\system32\svchost.exe -k LocalService");

        // Service stops: stale label cleared and raw command line restored
        sc.win_svcs.remove(&9999);
        let mut w3 = String::new();
        sc.write(&mut w3, Opts { key: Key::Mem, n: 5, args: true });
        let r3 = parse(w3.as_bytes(), 5).1;
        assert_eq!(r3[0].cgroup, "");
        assert_eq!(r3[0].args, r"C:\Windows\system32\svchost.exe -k LocalService");
        let mut s = Scanner::new();
        s.scan(sys::mono_ns(), None);
        std::thread::sleep(std::time::Duration::from_millis(200));
        s.scan(sys::mono_ns(), None);
        let p = s.list.iter().find(|p| p.pid == me).expect("this process is listed");
        assert!(p.cpu.is_some() && p.mem.unwrap() > 0 && p.threads >= 1 && p.ppid > 0 && !p.name.is_empty(), "{p:?}");
        let mut out = String::new();
        s.write(&mut out, Opts { key: Key::Mem, n: 5, args: true });
        assert!(out.contains("sort=mem\n") && out.lines().count() > 8, "{out}");
    }

    #[test]
    #[cfg(unix)]
    fn inspector_reads_this_process() {
        let me = std::process::id() as i32;
        let d = inspect(me);
        assert!(d.nice.is_some());
        let f = std::fs::File::open("/dev/null").unwrap();
        let d2 = inspect(me);
        assert!(d2.fds.unwrap() >= 1 && d2.files >= 1, "{d2:?}");
        drop(f);
        #[cfg(target_os = "macos")]
        {
            let k = kinfo(me).unwrap();
            assert_eq!(k.pid, me, "kinfo_proc p_pid offset");
            assert_eq!(d.arch, Some(if cfg!(target_arch = "x86_64") { "Intel" } else { "Apple" }));
            assert!(d.idle_wakeups.is_some() && d.footprint.unwrap() > 0);
        }
        #[cfg(target_os = "linux")]
        assert!(d.anon.is_some() && d.ctx.is_some());
    }

    #[test]
    fn reset_releases_idle_peak_buffers() {
        #[cfg(target_os = "macos")]
        let mut s = Scanner::new_with_helper(String::new());
        #[cfg(not(target_os = "macos"))]
        let mut s = Scanner::new();
        let t0 = sys::mono_ns();
        s.scan(t0, None);
        let mut out = String::new();
        s.write(&mut out, Opts { key: Key::Mem, n: 10, args: true });
        assert!(!s.list.is_empty());
        assert!(s.prev.capacity() > 0);
        #[cfg(target_os = "macos")]
        {
            assert!(s.table.raw_capacity() > 0);
            assert!(s.table_by_pid.capacity() > 0);
            assert!(s.args_buf.capacity() >= 256 * 1024);
        }

        s.reset();
        assert_eq!(s.list.capacity(), 0);
        assert_eq!(s.prev.capacity(), 0);
        assert_eq!(s.next.capacity(), 0);
        assert_eq!(s.meta.capacity(), 0);
        assert_eq!(s.dtks.capacity(), 0);
        assert_eq!(s.pids.capacity(), 0);
        assert_eq!(s.args_buf.capacity(), 0);
        assert_eq!(s.last_ns, 0);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(s.table.raw_capacity(), 0);
            assert_eq!(s.table.procs.capacity(), 0);
            assert_eq!(s.table_by_pid.capacity(), 0);
            assert_eq!(s.gpu_prev.capacity(), 0);
            assert_eq!(s.gpu_now.capacity(), 0);
            assert_eq!(s.gpu_prev_starts.capacity(), 0);
            assert_eq!(s.gpu_rates.capacity(), 0);
            assert_eq!(s.asserts.capacity(), 0);
            assert_eq!(s.asserts_starts.capacity(), 0);
            assert!(!s.gpu_have_prev && !s.gpu_have_rates);
            assert_eq!((s.gpu_last_ns, s.asserts_last_ns), (0, 0));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_scan_shares_ledger_snapshot_and_throttles_gpu_and_assertions() {
        let mut s = Scanner::new();
        let t0 = 10_000_000_000u64;
        // Scan #1: baseline scan also satisfies initial ledger sweep (no separate tick_ledger RPC needed)
        s.scan(t0, None);
        assert!(!s.apps.due(t0), "first scan should feed the due ledger");
        assert_eq!(s.gpu_last_ns, t0);
        assert_eq!(s.asserts_last_ns, t0);
        // Scan #2 (2s later): computes first GPU rates immediately when an
        // IOAccelerator exists (on VMs without one, GPU stays throttled until
        // GPU_EVERY_NS); assertions stay throttled (< 6s).
        let t1 = t0 + 2_000_000_000;
        let had_gpu_prev = s.gpu_have_prev;
        s.scan(t1, None);
        let gpu_after_t1 = if had_gpu_prev { t1 } else { t0 };
        assert_eq!(s.gpu_last_ns, gpu_after_t1);
        assert_eq!(s.asserts_last_ns, t0);
        let me = std::process::id() as i32;
        if had_gpu_prev && s.gpu_have_prev {
            assert!(s.gpu_have_rates);
            assert!(s.list.iter().find(|p| p.pid == me).unwrap().gpu.is_some());
        }
        // Cached assertions are invalidated when a PID's start changes (PID reuse)
        // before the next ASSERTS_EVERY_NS refresh.
        s.asserts.insert(me, "sys".into());
        s.asserts_starts.insert(me, u64::MAX);
        // Scan #3 (2s after t1, < 4s GPU_EVERY_NS from gpu_after_t1 if had_gpu_prev,
        // and < 6s ASSERTS_EVERY_NS): assertions stay throttled and stale entry is dropped.
        let t2 = t1 + 2_000_000_000;
        s.scan(t2, None);
        assert_eq!(s.asserts_last_ns, t0);
        assert!(s.list.iter().find(|p| p.pid == me).unwrap().sleep.is_empty(), "reused PID must not inherit cached assertion");
        if had_gpu_prev {
            assert_eq!(s.gpu_last_ns, t1);
            if s.gpu_have_rates {
                assert!(s.list.iter().find(|p| p.pid == me).unwrap().gpu.is_some());
            }
        }
        // Scan #4 (4s after t1, 6s after t0): both GPU and assertions refresh
        let t3 = t1 + GPU_EVERY_NS;
        s.scan(t3, None);
        assert_eq!(s.gpu_last_ns, t3);
        assert_eq!(s.asserts_last_ns, t3);

        // When active scanning is running and the 60s ledger becomes due, tick_ledger defers
        // to the scan in the same tick so we never issue duplicate helper.procs() / rusage sweeps.
        let t_due = t0 + crate::appenergy::SWEEP_NS;
        s.last_ns = t_due - 2_000_000_000;
        assert!(s.apps.due(t_due));
        s.tick_ledger(t_due);
        assert!(s.apps.due(t_due), "active scan should defer ledger sweep to scan_with_gpu");
        s.scan(t_due, None);
        assert!(!s.apps.due(t_due), "scan_with_gpu should feed the due ledger");

        // When idle (after reset), tick_ledger sweeps directly.
        s.reset();
        let t_idle = t_due + crate::appenergy::SWEEP_NS;
        assert!(s.apps.due(t_idle));
        s.tick_ledger(t_idle);
        assert!(!s.apps.due(t_idle), "idle tick_ledger should sweep immediately");
    }

    #[test]
    fn snapshot_top_selects_unique_union_of_cpu_gpu_and_mem() {
        let mut s = Scanner::new();
        s.list = vec![
            Proc { pid: 10, name: "train".into(), cpu: Some(150.0), mem: Some(200 << 20), gpu: Some(90.0), gpu_mem: Some(4 << 30), ..Default::default() },
            Proc { pid: 20, name: "postgres".into(), cpu: Some(5.0), mem: Some(8 << 30), ..Default::default() },
            Proc { pid: 30, name: "render".into(), cpu: Some(12.0), mem: Some(100 << 20), gpu: Some(45.0), ..Default::default() },
            Proc { pid: 40, name: "worker".into(), cpu: Some(95.0), mem: Some(50 << 20), ..Default::default() },
            Proc { pid: 50, name: "idle".into(), cpu: Some(0.0), mem: Some(10 << 20), ..Default::default() },
        ];
        let snap = s.snapshot_top(3, 1_000_000_000);
        assert_eq!(snap.len(), 3);
        let pids: Vec<i32> = snap.iter().map(|p| p.pid).collect();
        // Top CPU: 10, 40; GPU adds 30 (since 10 already included). Unique count = 3.
        assert!(pids.contains(&10));
        assert!(pids.contains(&40));
        assert!(pids.contains(&30));

        let snap4 = s.snapshot_top(4, 1_000_000_000);
        assert_eq!(snap4.len(), 4);
        assert!(snap4.iter().any(|p| p.pid == 20));

        // Disk-heavy process with low CPU & memory must still be captured within disk quota.
        s.list.push(Proc {
            pid: 60,
            name: "rsync".into(),
            cpu: Some(0.0),
            mem: Some(1 << 20),
            rd: Some((80 << 20) as f64),
            wr: Some((40 << 20) as f64),
            ..Default::default()
        });
        let snap_disk = s.snapshot_top(4, 1_000_000_000);
        assert!(snap_disk.iter().any(|p| p.pid == 60), "disk-heavy process should be captured: {snap_disk:?}");
    }

    #[test]
    fn top_named_matches_ascii_unicode_and_pid_without_case() {
        let list = vec![
            Proc { pid: 101, name: "Firefox".into(), cpu: Some(12.0), ..Default::default() },
            Proc { pid: 2024, name: "fire-worker".into(), cpu: Some(45.0), ..Default::default() },
            Proc { pid: 303, name: "ÜberApp".into(), cpu: Some(30.0), ..Default::default() },
            Proc { pid: 404, name: "rustc".into(), cpu: Some(80.0), ..Default::default() },
        ];
        // ASCII case-insensitive + top-1 truncation preserves total match count
        let (idx, total) = top_named(&list, Key::Cpu, 1, "FIRE");
        assert_eq!(total, 2);
        assert_eq!(idx, vec![1]);
        // Non-ASCII case-insensitive match
        let (idx, total) = top_named(&list, Key::Cpu, 5, "über");
        assert_eq!(total, 1);
        assert_eq!(idx, vec![2]);
        // PID substring match
        let (idx, total) = top_named(&list, Key::Cpu, 5, "202");
        assert_eq!(total, 1);
        assert_eq!(idx, vec![1]);
        // Non-matching query
        let (idx, total) = top_named(&list, Key::Cpu, 5, "zzz");
        assert_eq!(total, 0);
        assert!(idx.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn snapshot_top_scopes_drm_to_candidates_and_known_drm_pids() {
        let td = crate::store::TmpDir::new("top-drm-scope");
        let root = td.0.to_str().unwrap();
        let mk_drm_pid = |pid: i32, busy_ns: u64, vram_kib: u64| {
            std::fs::create_dir_all(format!("{root}/{pid}/fd")).unwrap();
            std::fs::create_dir_all(format!("{root}/{pid}/fdinfo")).unwrap();
            std::os::unix::fs::symlink("/dev/dri/renderD128", format!("{root}/{pid}/fd/3")).unwrap();
            std::fs::write(
                format!("{root}/{pid}/fdinfo/3"),
                format!(
                    "drm-driver:\tamdgpu\ndrm-pdev:\t0000:01:00.0\ndrm-client-id:\t{pid}\ndrm-engine-gfx:\t{busy_ns} ns\ndrm-resident-vram:\t{vram_kib} KiB\n"
                ),
            )
            .unwrap();
        };
        mk_drm_pid(500, 1_000_000_000, 65_536);
        mk_drm_pid(501, 1_000_000_000, 65_536);

        let mut s = Scanner::new_at(root);
        s.drm = Some(crate::procgpu::ProcDrmScan::new_at(root));
        s.scan_gen = 1;
        // Pre-discover pid 500 as a known DRM client on an earlier scan.
        assert!(s.drm.as_mut().unwrap().sample_pid_once(500, 77, 1_000_000_000, 0).is_some());

        // Populate DRM_CANDIDATES + 20 higher-ranked non-DRM processes so pids 500
        // and 501 both rank well outside top CPU and top RSS.
        let n_high = emit::DRM_CANDIDATES + 20;
        for i in 1..=(n_high as i32) {
            s.prev.insert(i, Prev { start: i as u64, ..Default::default() });
            s.list.push(Proc { pid: i, name: format!("busy{i}"), cpu: Some(10.0 + i as f32), mem: Some((10 + i as u64) << 20), ..Default::default() });
        }
        s.prev.insert(500, Prev { start: 77, ..Default::default() });
        s.list.push(Proc { pid: 500, name: "known_gpu".into(), cpu: Some(0.0), mem: Some(4096), ..Default::default() });
        s.prev.insert(501, Prev { start: 88, ..Default::default() });
        s.list.push(Proc { pid: 501, name: "tail_gpu".into(), cpu: Some(0.0), mem: Some(4096), ..Default::default() });

        let snap = s.snapshot_top(8, 2_000_000_000);
        // Known DRM pid 500 is still sampled despite tiny CPU & RSS, and included via GPU quota.
        let p500 = snap.iter().find(|p| p.pid == 500).expect("known DRM pid must stay tracked");
        assert_eq!(p500.gpu_mem, Some(65_536 << 10));
        // Unrelated tail pid 501 outside top CPU & top RSS was skipped by candidate scoping.
        assert!(!snap.iter().any(|p| p.pid == 501), "out-of-scope tail pid should be skipped");
        assert!(!s.drm.as_ref().unwrap().has_known_drm(501, 88));

        // When process count <= DRM_CANDIDATES, every process with mem > 0 is sampled.
        s.list.retain(|p| p.pid == 500 || p.pid == 501);
        s.scan_gen = 2;
        let small = s.snapshot_top(8, 3_000_000_000);
        assert!(small.iter().any(|p| p.pid == 501 && p.gpu_mem == Some(65_536 << 10)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disable_fd_cache_prevents_holding_proc_fds() {
        let td = crate::store::TmpDir::new("top-nofd");
        let root = td.0.to_str().unwrap();
        std::fs::create_dir_all(format!("{root}/42")).unwrap();
        std::fs::write(format!("{root}/42/stat"), "42 (worker) R 1 42 42 0 -1 0 0 0 0 0 100 0 0 0 20 0 1 0 500 0 1000").unwrap();
        std::fs::write(format!("{root}/42/io"), "read_bytes: 1024\nwrite_bytes: 2048\n").unwrap();

        let mut s = Scanner::new_at(root);
        s.disable_fd_cache();
        s.scan(1_000_000_000, None);
        assert_eq!(s.open_fds, 0, "fd cache disabled must keep zero cached fds");
        assert_eq!(s.list.len(), 1);
        assert_eq!(s.list[0].pid, 42);

        std::fs::write(format!("{root}/42/stat"), "42 (worker) R 1 42 42 0 -1 0 0 0 0 0 150 0 0 0 20 0 1 0 500 0 1000").unwrap();
        std::fs::write(format!("{root}/42/io"), "read_bytes: 5120\nwrite_bytes: 6144\n").unwrap();
        s.scan(2_000_000_000, None);
        assert_eq!(s.open_fds, 0);
        assert!(s.list[0].cpu.unwrap_or(0.0) > 0.0);
        assert_eq!(s.list[0].rd, Some(4096.0));
        assert_eq!(s.list[0].wr, Some(4096.0));
    }
}
