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
            // SAFETY: all bytes are 7-bit ASCII.
            self.name = std::str::from_utf8(&buf[..w.len()]).unwrap_or_default().to_string();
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

/// [`top_n`] among the processes whose name or pid holds `text` (whatever
/// the case), and how many there are.
fn top_named(list: &[Proc], k: Key, n: usize, text: &str) -> (Vec<usize>, usize) {
    let text = text.to_lowercase();
    let mut idx: Vec<usize> = (0..list.len()).filter(|&i| list[i].name.to_lowercase().contains(&text) || list[i].pid.to_string().contains(&text)).collect();
    let all = idx.len();
    idx.sort_by(|&a, &b| by_rank(list, k, a, b));
    idx.truncate(n);
    (idx, all)
}

// ---------------------------------------------------------------- Linux parsers

#[derive(Debug, PartialEq)]
pub struct StatFields<'a> {
    pub comm: &'a [u8],
    pub state: u8,
    pub ppid: i32,
    /// process group
    pub pgrp: i32,
    /// foreground process group of the controlling terminal, if any
    pub tpgid: Option<i32>,
    /// utime + stime
    pub ticks: u64,
    pub threads: u32,
    /// starttime, clock ticks after boot
    pub start: u64,
    pub rss_pages: u64,
}

#[inline]
fn parse_u64_bytes(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(v)
}

#[inline]
pub(crate) fn parse_i32_bytes(s: &[u8]) -> Option<i32> {
    let (neg, d) = match s.first() {
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    };
    let u = parse_u64_bytes(d)?;
    if neg {
        if u > (i32::MAX as u64) + 1 {
            return None;
        }
        Some((u as i64).wrapping_neg() as i32)
    } else {
        i32::try_from(u).ok()
    }
}

/// Parse /proc/<pid>/stat. The command name may hold spaces and parentheses,
/// so the fields start after the last ')'. Allocation-free.
pub fn parse_stat(text: &[u8]) -> Option<StatFields<'_>> {
    let open = text.iter().position(|&b| b == b'(')?;
    let close = text.iter().rposition(|&b| b == b')')?;
    if close < open || close + 2 > text.len() {
        return None;
    }
    let mut f: [&[u8]; 22] = [&[]; 22];
    let mut count = 0usize;
    let rest = &text[close + 1..];
    let mut i = 0;
    while i < rest.len() && count < 22 {
        while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\n') {
            i += 1;
        }
        let start = i;
        while i < rest.len() && rest[i] != b' ' && rest[i] != b'\n' {
            i += 1;
        }
        if i > start {
            f[count] = &rest[start..i];
            count += 1;
        }
    }
    if count < 22 {
        return None;
    }
    let u = |s: &[u8]| parse_u64_bytes(s).unwrap_or(0);
    Some(StatFields {
        comm: &text[open + 1..close],
        state: f[0].first().copied().unwrap_or(b'?'),
        ppid: parse_i32_bytes(f[1]).unwrap_or(0),
        pgrp: parse_i32_bytes(f[2]).unwrap_or(0),
        tpgid: parse_i32_bytes(f[5]).filter(|&g| g > 0),
        ticks: u(f[11]).saturating_add(u(f[12])),
        threads: u(f[17]).min(u32::MAX as u64) as u32,
        start: u(f[19]),
        rss_pages: u(f[21]),
    })
}

#[inline]
fn trim_space_tab(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b == b' ' || b == b'\t' {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b == b' ' || b == b'\t' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

/// read_bytes and write_bytes from /proc/<pid>/io (storage I/O, not cache).
pub fn parse_io(text: &[u8]) -> Option<[u64; 2]> {
    let mut out = [None, None];
    for line in text.split(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"read_bytes:") {
            out[0] = parse_u64_bytes(trim_space_tab(rest));
        } else if let Some(rest) = line.strip_prefix(b"write_bytes:") {
            out[1] = parse_u64_bytes(trim_space_tab(rest));
        }
    }
    Some([out[0]?, out[1]?])
}

/// Real uid from /proc/<pid>/status ("Uid:\treal\teffective...").
pub fn parse_status_uid(text: &[u8]) -> Option<u32> {
    for line in text.split(|&b| b == b'\n') {
        let Some(rest) = line.strip_prefix(b"Uid:") else { continue };
        let first = rest.split(|&b| b == b' ' || b == b'\t').find(|x| !x.is_empty())?;
        return parse_u64_bytes(first).and_then(|v| u32::try_from(v).ok());
    }
    None
}

/// /proc/<pid>/cmdline (NUL-separated) as one line, tabs and controls
/// replaced, at most `max` bytes.
pub fn cmdline(raw: &[u8], max: usize) -> String {
    let mut s = raw;
    while let [rest @ .., 0] = s {
        s = rest;
    }
    let n = s.len().min(max);
    let b: Vec<u8> = s[..n].iter().map(|&ch| if ch < 0x20 || ch == 0x7f { b' ' } else { ch }).collect();
    no_controls(String::from_utf8_lossy(sys::utf8_prefix(&b, n)).into_owned(), ' ')
}

#[inline]
fn is_control(c: char) -> bool {
    c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c)
}

/// `s` with C0, DEL and C1 control characters replaced by `with` (C1 ones
/// arrive UTF-8 encoded, so a byte filter alone misses them; some terminals
/// act on them like ESC sequences).
pub(crate) fn no_controls(s: String, with: char) -> String {
    if !s.contains(is_control) {
        return s;
    }
    s.chars().map(|c| if is_control(c) { with } else { c }).collect()
}

/// macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
/// Returns the NUL-terminated kernel executable path (before `argv[]`), if valid UTF-8.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn proc_exec_path2(raw: &[u8]) -> Option<&str> {
    if raw.len() < 5 {
        return None;
    }
    let tail = &raw[4..];
    let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    (end > 0).then(|| std::str::from_utf8(&tail[..end]).ok()).flatten()
}

/// Extract the outermost macOS `.app` bundle name (e.g. `"Brave Browser.app"`,
/// `"Visual Studio Code - Insiders.app"`) from a process's kernel executable
/// path (never from space-joined CLI arguments).
///
/// Nested helper bundles (e.g. `.../Brave Browser.app/Contents/Frameworks/Brave Browser Helper.app/...`)
/// roll up to the outer `.app` bundle.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn mac_app_bundle_from_exec(exec_path: &str) -> Option<&str> {
    if !exec_path.starts_with('/') {
        return None;
    }
    const MARKER: &str = ".app/Contents/";
    let at = exec_path.find(MARKER)?;
    let rest = &exec_path[at + MARKER.len()..];
    if !["MacOS/", "Frameworks/", "Helpers/", "XPCServices/", "Library/", "PlugIns/", "Resources/", "SharedSupport/"].iter().any(|sub| rest.starts_with(sub)) {
        return None;
    }
    let slash = exec_path[..at].rfind('/')?;
    let name = &exec_path[slash + 1..at + 4];
    (!name.starts_with('.') && name.len() > 4).then_some(name)
}

/// macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
/// Returns argc and the bytes from the first argument on.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn procargs2_split(raw: &[u8]) -> Option<(i32, &[u8])> {
    if raw.len() < 4 {
        return None;
    }
    let argc = i32::from_le_bytes(raw[..4].try_into().unwrap());
    let mut i = 4;
    while i < raw.len() && raw[i] != 0 {
        i += 1; // exec path
    }
    while i < raw.len() && raw[i] == 0 {
        i += 1; // padding
    }
    Some((argc, &raw[i..]))
}

/// The environment block of a KERN_PROCARGS2 buffer: the `NAME=value`
/// strings after the arguments (empty when the kernel left them out, as
/// current macOS does for any process but the caller's own unless root).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn procargs2_env(raw: &[u8]) -> &[u8] {
    let Some((argc, mut rest)) = procargs2_split(raw) else { return &[] };
    for _ in 0..argc.max(0) {
        match rest.iter().position(|&b| b == 0) {
            Some(i) => rest = &rest[i + 1..],
            None => return &[],
        }
    }
    rest
}

/// The variables `names` of `pid`'s environment (macOS, KERN_PROCARGS2),
/// in `buf`; None when the kernel gives no environment for it (another
/// process than this one, without root).
#[cfg(target_os = "macos")]
pub(crate) fn mac_env(pid: i32, buf: &mut Vec<u8>, names: &[String]) -> Option<Vec<(String, String)>> {
    if buf.is_empty() {
        *buf = vec![0u8; 256 * 1024];
    }
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
    // SAFETY: buf holds len bytes; mib has 3 entries.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    let block = procargs2_env(&buf[..len]);
    // an empty block: left out, not a process without an environment
    if block.first().is_none_or(|&b| b == 0) {
        return None;
    }
    Some(crate::listening::pick_env(block, names))
}

/// All `NAME=value` environment entries of `pid` from `KERN_PROCARGS2`
/// (macOS; used by `macos-helper`'s `EA` query for own-UID processes).
#[cfg(target_os = "macos")]
pub(crate) fn mac_env_all(pid: i32, buf: &mut Vec<u8>) -> Option<Vec<String>> {
    if buf.len() < 1 << 20 {
        *buf = vec![0u8; 1 << 20];
    }
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
    // SAFETY: buf holds len bytes; mib has 3 entries.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    let block = procargs2_env(&buf[..len]);
    let mut out = Vec::new();
    for entry in block.split(|&b| b == 0) {
        if entry.is_empty() {
            break;
        }
        out.push(String::from_utf8_lossy(entry).into_owned());
        if out.len() >= 8192 {
            break;
        }
    }
    Some(out)
}

/// The arguments of a KERN_PROCARGS2 buffer joined by spaces, at most
/// `max` bytes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn proc_args2(raw: &[u8], max: usize) -> String {
    let Some((argc, raw)) = procargs2_split(raw) else { return String::new() };
    let mut i = 0;
    let mut o: Vec<u8> = Vec::new();
    let mut k = 0;
    while k < argc && i < raw.len() && o.len() < max {
        if k > 0 {
            o.push(b' ');
        }
        while i < raw.len() && raw[i] != 0 && o.len() < max {
            let ch = raw[i];
            o.push(if ch < 0x20 || ch == 0x7f { b' ' } else { ch });
            i += 1;
        }
        i += 1;
        k += 1;
    }
    o.truncate(max);
    let n = o.len();
    no_controls(String::from_utf8_lossy(sys::utf8_prefix(&o, n)).into_owned(), ' ')
}

/// A process's metadata from libproc (macOS), as the helper's `M` query
/// and the unprivileged scan both read it.
#[cfg(target_os = "macos")]
pub(crate) struct MacMeta {
    /// proc_name, else the 16-byte comm (empty: neither readable)
    pub name: String,
    /// (uid, ppid, state) when proc_bsdshortinfo is readable
    pub ids: Option<(u32, i32, char)>,
    /// joined arguments, at most 512 bytes (empty unless asked for)
    pub args: String,
    /// outermost `.app` bundle name from `KERN_PROCARGS2` exec path (empty if none)
    pub bundle: String,
}

/// `pid`'s name, ids and, given a buffer for KERN_PROCARGS2, arguments.
#[cfg(target_os = "macos")]
pub(crate) fn mac_meta(pid: i32, args_buf: Option<&mut Vec<u8>>) -> MacMeta {
    use crate::collect::darwin as d;
    let mut name = crate::appenergy::proc_name(pid);
    let mut si = d::BsdShortInfo::default();
    let sz = std::mem::size_of::<d::BsdShortInfo>() as i32;
    // SAFETY: si is a proc_bsdshortinfo-sized buffer.
    let ids = (unsafe { d::proc_pidinfo(pid, 13, 0, &mut si as *mut _ as *mut libc::c_void, sz) } == sz).then(|| {
        if name.is_empty() {
            let end = si.comm.iter().position(|&b| b == 0).unwrap_or(16);
            name = String::from_utf8_lossy(sys::utf8_prefix(&si.comm[..end], 32)).into_owned();
        }
        let state = match si.status {
            1 => 'I',
            2 => 'R',
            3 => 'S',
            4 => 'T',
            5 => 'Z',
            _ => '\0',
        };
        (si.uid, si.ppid as i32, state)
    });
    let mut args = String::new();
    let mut bundle = String::new();
    if let Some(buf) = args_buf {
        // the argument area includes the environment: it can be far over a
        // page, and a short buffer fails the call
        if buf.is_empty() {
            *buf = vec![0u8; 256 * 1024];
        }
        let mut len = buf.len();
        let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
        // SAFETY: buf holds len bytes; mib has 3 entries.
        if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } == 0 {
            let raw = &buf[..len];
            args = proc_args2(raw, 512);
            if let Some(b) = proc_exec_path2(raw).and_then(mac_app_bundle_from_exec) {
                bundle = no_controls(sys::str_prefix(b, crate::collect::cgroup::MAX_CGROUP_LABEL_LEN).to_string(), ' ');
            }
        }
    }
    MacMeta { name, ids, args, bundle }
}

/// One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,".
pub fn parse_nettop_line(line: &str) -> Option<(i32, u64, u64)> {
    let mut it = line.split(',');
    let who = it.next()?;
    let dot = who.rfind('.')?;
    let pid = who[dot + 1..].parse().ok()?;
    let rx = it.next()?.parse().ok()?;
    let tx = it.next()?.parse().ok()?;
    Some((pid, rx, tx))
}

/// Per-process GPU busy % over a scan window `dt_s` from cumulative GPU
/// nanoseconds (`IOAccelerator` / `AGXDeviceUserClient` `AppUsage`
/// `accumulatedGPUTime`). A reused PID resets its baseline to 0; a decreased
/// counter (closed user client) yields 0%.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn gpu_busy_pct(prev_ns: Option<u64>, now_ns: Option<u64>, pid_reused: bool, dt_s: f64) -> Option<f32> {
    if !dt_s.is_finite() || dt_s <= 0.0 {
        return None;
    }
    let now = now_ns.unwrap_or(0);
    let was = if pid_reused { 0 } else { prev_ns.unwrap_or(0) };
    let delta = now.saturating_sub(was);
    Some((delta as f64 / 1e9 / dt_s * 100.0).clamp(0.0, 100.0) as f32)
}

// ---------------------------------------------------------------- wire format

/// Options for an answer.
#[derive(Clone, Copy)]
pub struct Opts {
    pub key: Key,
    pub n: usize,
    /// send command lines (`[api] proc_args` allows them to this client)
    pub args: bool,
}

/// Header fields of a `P` answer.
#[derive(Clone, Copy, Default, Debug)]
pub struct Header {
    pub sort: Key,
    pub keys: [bool; KEY_COUNT],
    pub energy_est: bool,
    pub procs: usize,
    pub unreadable: usize,
    pub window: f64,
    /// seconds between the daemon's scans (0: no answer yet)
    pub interval: f64,
    /// seconds the 12-hour energy column covers (0: not offered)
    pub e12span: f64,
    /// the answer to a request for single pids, not the top rows
    pub by_pid: bool,
    /// the answer to a request for a name: how many processes match it
    pub matches: Option<usize>,
}

#[derive(Clone, Default, Debug)]
pub struct Row {
    pub pid: i32,
    pub ppid: i32,
    pub state: char,
    pub threads: u32,
    pub user: String,
    pub cpu: Option<f64>,
    pub mem: Option<f64>,
    pub rd: Option<f64>,
    pub wr: Option<f64>,
    pub rx: Option<f64>,
    pub tx: Option<f64>,
    pub watts: Option<f64>,
    pub name: String,
    pub args: String,
    /// cumulative CPU seconds; disk and network byte totals (None: not
    /// readable)
    pub time: Option<f64>,
    pub rdtot: Option<f64>,
    pub wrtot: Option<f64>,
    pub rxtot: Option<f64>,
    pub txtot: Option<f64>,
    /// GPU % (NVIDIA NVML, Linux DRM fdinfo, macOS Apple GPU)
    pub gpu: Option<f64>,
    /// resident GPU VRAM, bytes (NVIDIA NVML, Linux DRM fdinfo)
    pub gpu_mem: Option<u64>,
    /// joules over the host's 12-hour ledger (macOS)
    pub e12: Option<f64>,
    /// power assertion codes, comma-joined: sys disp bg net (macOS)
    pub sleep: String,
    /// start time, Unix ms (None: unknown or omitted)
    pub start_ms: Option<i64>,
    /// normalized cgroup v2 container or systemd unit label (Linux; empty when absent)
    pub cgroup: String,
    /// outermost `.app` bundle name from the kernel executable path (macOS; empty when absent)
    pub bundle: String,
}

fn opt_num(s: &str) -> Option<f64> {
    if s.is_empty() || s == "-" {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn opt_u64(s: &str) -> Option<u64> {
    if s.is_empty() || s == "-" {
        return None;
    }
    s.parse::<u64>().ok().or_else(|| opt_num(s).filter(|v| *v >= 0.0 && *v < 1.8e19).map(|v| v as u64))
}

/// Parse a `P` payload: header lines (key=value) up to an empty line, then
/// one tab-separated row per process, at most `max` rows. Unknown header
/// keys and extra columns are ignored.
pub fn parse(payload: &[u8], max: usize) -> (Header, Vec<Row>) {
    let text = String::from_utf8_lossy(payload);
    let mut hdr = Header::default();
    let mut it = text.split('\n');
    for line in it.by_ref() {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "sort" => hdr.sort = Key::from_name(v).unwrap_or(Key::Cpu),
            "keys" => {
                for name in v.split(',') {
                    if let Some(kk) = Key::from_name(name) {
                        hdr.keys[kk as usize] = true;
                    }
                }
            }
            "energy" => hdr.energy_est = v == "est",
            "procs" => hdr.procs = v.parse().unwrap_or(0),
            "unreadable" => hdr.unreadable = v.parse().unwrap_or(0),
            "window" => hdr.window = opt_num(v).unwrap_or(0.0),
            "interval" => hdr.interval = opt_num(v).unwrap_or(0.0),
            "e12span" => hdr.e12span = opt_num(v).unwrap_or(0.0),
            "pids" => hdr.by_pid = true,
            "matches" => hdr.matches = v.parse().ok(),
            _ => {}
        }
    }
    let mut rows = Vec::new();
    for line in it {
        if rows.len() == max {
            break;
        }
        if line.is_empty() {
            continue;
        }
        let mut f = line.split('\t');
        let Some(Ok(pid)) = f.next().map(str::parse::<i32>) else { continue };
        let mut next = || f.next().unwrap_or("");
        let user = next().to_string();
        let cpu = opt_num(next());
        let mem = opt_num(next());
        let rd = opt_num(next());
        let wr = opt_num(next());
        let rx = opt_num(next());
        let tx = opt_num(next());
        let watts = opt_num(next());
        let name = next().to_string();
        let args = next().to_string();
        let ppid = next().parse::<i32>().unwrap_or(0);
        let state = next().chars().next().filter(|&c| c != '-').unwrap_or('\0');
        let threads = next().parse::<u32>().unwrap_or(0);
        let time = opt_num(next());
        let rdtot = opt_num(next());
        let wrtot = opt_num(next());
        let rxtot = opt_num(next());
        let txtot = opt_num(next());
        let gpu = opt_num(next());
        let e12 = opt_num(next());
        let sleep = next();
        let sleep = if sleep == "-" { String::new() } else { sleep.to_string() };
        let start_ms = next().parse::<i64>().ok().filter(|&v| v > 0);
        let _pgid = next();
        let _tpgid = next();
        let gpu_mem = opt_u64(next());
        let cg = next();
        let cgroup = if cg == "-" { String::new() } else { cg.to_string() };
        let bnd = next();
        let bundle = if bnd == "-" { String::new() } else { bnd.to_string() };
        rows.push(Row {
            pid,
            ppid,
            state,
            threads,
            user,
            cpu,
            mem,
            rd,
            wr,
            rx,
            tx,
            watts,
            name,
            args,
            time,
            rdtot,
            wrtot,
            rxtot,
            txtot,
            gpu,
            gpu_mem,
            e12,
            sleep,
            start_ms,
            cgroup,
            bundle,
        });
    }
    (hdr, rows)
}

fn num(out: &mut String, v: Option<f64>, prec: usize) {
    match v {
        Some(x) if x.is_finite() => {
            let _ = write!(out, "{:.*}", prec, x);
        }
        _ => out.push('-'),
    }
}

/// Write one row (see parse for the column order).
pub fn write_row(out: &mut String, p: &Proc, user: &str, args: &str, cgroup: Option<&str>, bundle: Option<&str>) {
    let _ = write!(out, "{}\t", p.pid);
    field(out, user);
    out.push('\t');
    num(out, p.cpu.map(f64::from), 1);
    out.push('\t');
    num(out, p.mem.map(|m| m as f64), 0);
    out.push('\t');
    num(out, p.rd, 0);
    out.push('\t');
    num(out, p.wr, 0);
    out.push('\t');
    num(out, p.rx, 0);
    out.push('\t');
    num(out, p.tx, 0);
    out.push('\t');
    num(out, p.watts.map(f64::from), 3);
    out.push('\t');
    field(out, &p.name);
    out.push('\t');
    field(out, args);
    out.push('\t');
    let _ = write!(out, "{}\t", p.ppid);
    if p.state != '\0' {
        out.push(p.state);
    } else {
        out.push('-');
    }
    let _ = write!(out, "\t{}\t", p.threads);
    num(out, p.time_s, 2);
    for v in [p.rdtot, p.wrtot, p.rxtot, p.txtot] {
        out.push('\t');
        num(out, v.map(|x| x as f64), 0);
    }
    out.push('\t');
    num(out, p.gpu.map(f64::from), 1);
    out.push('\t');
    num(out, p.e12, 0);
    out.push('\t');
    if p.sleep.is_empty() {
        out.push('-');
    } else {
        field(out, &p.sleep);
    }
    for v in [p.start_ms.filter(|&v| v > 0), p.pgid.map(i64::from).filter(|&v| v > 0), p.tpgid.map(i64::from)] {
        out.push('\t');
        match v {
            Some(v) => {
                let _ = write!(out, "{v}");
            }
            None => out.push('-'),
        }
    }
    out.push('\t');
    match p.gpu_mem {
        Some(v) => {
            let _ = write!(out, "{v}");
        }
        None => out.push('-'),
    }
    out.push('\t');
    match cgroup.map(|s| sys::str_prefix(s, crate::collect::cgroup::MAX_CGROUP_LABEL_LEN)).filter(|s| !s.is_empty() && *s != "-") {
        Some(cg) => field(out, cg),
        None => out.push('-'),
    }
    if let Some(b) = bundle.map(|s| sys::str_prefix(s, crate::collect::cgroup::MAX_CGROUP_LABEL_LEN)).filter(|s| !s.is_empty() && *s != "-") {
        out.push('\t');
        field(out, b);
    }
    out.push('\n');
}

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
                // SAFETY: getpwuid returns NULL or a pointer to a static passwd
                // whose pw_name is NUL-terminated; it is copied at once.
                let pw = unsafe { libc::getpwuid(uid) };
                if pw.is_null() || unsafe { (*pw).pw_name }.is_null() {
                    return uid.to_string();
                }
                let s = unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) }.to_bytes();
                String::from_utf8_lossy(sys::utf8_prefix(s, 23)).into_owned()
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
    /// Linux: cached normalized cgroup v2 label (read once per `(pid, start)`).
    cgroup: Option<String>,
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

impl Default for Scanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Scanner {
    pub fn new() -> Scanner {
        Self::new_at("/proc")
    }

    /// A scanner reading processes under `root` (Linux; tests use a fake one).
    pub fn new_at(root: &str) -> Scanner {
        #[cfg(not(unix))]
        let _ = root;
        #[cfg_attr(windows, allow(unused_mut))]
        let mut s = Scanner {
            list: Vec::new(),
            prev: HashMap::default(),
            next: HashMap::default(),
            meta: HashMap::default(),
            scan_gen: 0,
            last_ns: 0,
            window_s: 0.0,
            unreadable: 0,
            period_ns: PERIOD_SMALL_NS,
            users: Users::default(),
            energy_est: sys::IS_LINUX || sys::IS_WINDOWS,
            #[cfg(unix)]
            croot: std::ffi::CString::new(root).unwrap_or_default(),
            dtks: Vec::new(),
            boot_ms: None,
            hz: 100,
            #[cfg(unix)]
            proc_fd: None,
            page: 4096,
            open_fds: 0,
            fd_budget: 0,
            pids: Vec::new(),
            #[cfg(target_os = "macos")]
            rusage: crate::rusage::RusageReader::new(),
            args_buf: Vec::new(),
            #[cfg(windows)]
            win_buf: Vec::new(),
            #[cfg(target_os = "macos")]
            helper: crate::macos_helper::Client::default_path(),
            #[cfg(target_os = "macos")]
            apps: Default::default(),
            #[cfg(target_os = "macos")]
            gpu_prev: HashMap::default(),
            #[cfg(target_os = "macos")]
            gpu_now: HashMap::default(),
            #[cfg(target_os = "macos")]
            gpu_prev_starts: HashMap::default(),
            #[cfg(target_os = "macos")]
            gpu_rates: HashMap::default(),
            #[cfg(target_os = "macos")]
            gpu_have_prev: false,
            #[cfg(target_os = "macos")]
            gpu_have_rates: false,
            #[cfg(target_os = "macos")]
            gpu_last_ns: 0,
            #[cfg(target_os = "macos")]
            asserts: HashMap::default(),
            #[cfg(target_os = "macos")]
            asserts_starts: HashMap::default(),
            #[cfg(target_os = "macos")]
            asserts_last_ns: 0,
            #[cfg(target_os = "macos")]
            table: Default::default(),
            #[cfg(target_os = "macos")]
            table_by_pid: HashMap::default(),
            #[cfg(any(target_os = "linux", windows))]
            nvml: Default::default(),
            #[cfg(windows)]
            win_gpu_prev: HashMap::default(),
            #[cfg(windows)]
            win_gpu_next: HashMap::default(),
            #[cfg(windows)]
            win_svcs: HashMap::new(),
            #[cfg(windows)]
            win_svcs_ns: 0,
            #[cfg(windows)]
            win_svc_helper: crate::win_helper::Client::default(),
            #[cfg(target_os = "linux")]
            drm: (root == "/proc" && crate::procgpu::has_drm()).then(crate::procgpu::ProcDrmScan::new),
            net: NetPoller::default(),
            net_ok: false,
        };
        #[cfg(target_os = "linux")]
        {
            // SAFETY: s.croot is NUL-terminated; flags are valid for open(2); a
            // returned fd is new and owned by nothing else.
            s.proc_fd = unsafe {
                let fd = libc::open(s.croot.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
                (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
            };
            // SAFETY: sysconf has no memory arguments.
            let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if ps > 0 {
                s.page = ps as u64;
            }
            // SAFETY: as above.
            let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            if hz > 0 {
                s.hz = hz as u64;
            }
            s.boot_ms =
                std::fs::read_to_string(format!("{root}/stat")).ok().and_then(|t| crate::collect::parse::parse_btime(&t)).map(|b| b.saturating_mul(1000));
            // room for a stat fd per process: raise the soft limit toward
            // the hard one, and leave 512 for clients and collectors
            let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            // SAFETY: rl is a valid out-pointer.
            if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } == 0 {
                let want = rl.rlim_max.min(16384);
                if rl.rlim_cur < want {
                    rl.rlim_cur = want;
                    // SAFETY: as above.
                    unsafe {
                        libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
                        libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl);
                    }
                }
                s.fd_budget = (rl.rlim_cur.min(16384) as usize).saturating_sub(512);
            }
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: literal path.
            s.net_ok = unsafe { libc::access(c"/usr/bin/nettop".as_ptr(), libc::X_OK) } == 0;
        }
        s
    }

    /// Close the fds the entries of `map` hold (the entries stay).
    fn close_fds(map: &mut HashMap<i32, Prev, sys::FastBuildHasher>, open_fds: &mut usize) {
        #[cfg(unix)]
        for v in map.values_mut() {
            for fd in [&mut v.stat_fd, &mut v.io_fd] {
                if fd.take().is_some() {
                    *open_fds = open_fds.saturating_sub(1);
                }
            }
        }
        #[cfg(not(unix))]
        let _ = (map, open_fds);
    }

    /// Forget previous readings and release peak scan buffers while idle (a
    /// scan after a long pause would average rates over the whole pause). The
    /// period is kept: it follows the host's process count, not the client.
    pub fn reset(&mut self) {
        self.list.clear();
        self.list.shrink_to_fit();
        Self::close_fds(&mut self.prev, &mut self.open_fds);
        Self::close_fds(&mut self.next, &mut self.open_fds);
        self.prev.clear();
        self.prev.shrink_to_fit();
        self.next.clear();
        self.next.shrink_to_fit();
        self.meta.clear();
        self.meta.shrink_to_fit();
        self.dtks.clear();
        self.dtks.shrink_to_fit();
        self.pids.clear();
        self.pids.shrink_to_fit();
        self.args_buf = Vec::new();
        self.last_ns = 0;
        self.window_s = 0.0;
        #[cfg(windows)]
        {
            self.win_buf = Vec::new();
            self.win_gpu_prev.clear();
            self.win_gpu_prev.shrink_to_fit();
            self.win_gpu_next.clear();
            self.win_gpu_next.shrink_to_fit();
        }
        #[cfg(target_os = "macos")]
        {
            self.table.release();
            self.table_by_pid.clear();
            self.table_by_pid.shrink_to_fit();
            self.gpu_prev.clear();
            self.gpu_prev.shrink_to_fit();
            self.gpu_now.clear();
            self.gpu_now.shrink_to_fit();
            self.gpu_prev_starts.clear();
            self.gpu_prev_starts.shrink_to_fit();
            self.gpu_rates.clear();
            self.gpu_rates.shrink_to_fit();
            self.gpu_have_prev = false;
            self.gpu_have_rates = false;
            self.gpu_last_ns = 0;
            self.asserts.clear();
            self.asserts.shrink_to_fit();
            self.asserts_starts.clear();
            self.asserts_starts.shrink_to_fit();
            self.asserts_last_ns = 0;
        }
        #[cfg(any(target_os = "linux", windows))]
        self.nvml.reset();
        #[cfg(target_os = "linux")]
        if let Some(drm) = &mut self.drm {
            drm.reset();
        }
    }

    /// Keep the 12-hour per-app energy ledger (macOS; sweeps once a minute
    /// whether or not anyone is looking). When active process scanning is
    /// running, defers to [`Scanner::scan_with_gpu`] so both share one
    /// `helper.procs()` / `proc_pid_rusage` snapshot instead of issuing two in
    /// the same tick. A no-op elsewhere.
    pub fn tick_ledger(&mut self, now_ns: u64) {
        #[cfg(target_os = "macos")]
        if self.apps.due(now_ns) {
            let scan_active = self.last_ns != 0 && now_ns.saturating_sub(self.last_ns) <= self.period_now().saturating_add(1_000_000_000);
            if !scan_active {
                self.apps.sweep(now_ns, &mut self.helper, &mut self.rusage);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = now_ns;
    }

    /// Time from the last scan to the next one. A scan without rates (the
    /// first after a pause) is followed by one at the short period, so a
    /// client that just opened the box sees rates as soon as on a small host.
    pub fn period_now(&self) -> u64 {
        if self.window_s == 0.0 { PERIOD_SMALL_NS } else { self.period_ns }
    }

    /// A scan is due at `now` (`slack`: how early a periodic caller may be).
    pub fn due(&self, now_ns: u64, slack_ns: u64) -> bool {
        self.last_ns == 0 || now_ns.saturating_sub(self.last_ns) + slack_ns >= self.period_now()
    }

    /// Sort keys this host can answer.
    pub fn keys(&self) -> [bool; KEY_COUNT] {
        let mut k = [true; KEY_COUNT];
        k[Key::Net as usize] = sys::IS_MACOS && self.net_ok;
        k
    }

    pub fn keys_text(&self) -> String {
        let k = self.keys();
        KEY_NAMES.iter().enumerate().filter(|(i, _)| k[*i]).map(|(_, n)| *n).collect::<Vec<_>>().join(",")
    }

    /// Read every process; rates are against the previous scan. `cpu_w` is
    /// the CPU package power for the Linux and Windows energy estimate (None: none).
    #[cfg(test)]
    pub fn scan(&mut self, now_ns: u64, cpu_w: Option<f64>) {
        self.scan_with_gpu(now_ns, cpu_w, None);
    }

    /// Like [`Scanner::scan`], also attaching NVIDIA NVML per-PID GPU % and
    /// VRAM when `nv` is active (Linux and Windows; no-op on macOS, which uses
    /// Apple AGX user clients).
    pub fn scan_with_gpu(&mut self, now_ns: u64, cpu_w: Option<f64>, nv: Option<&crate::collect::nvml::Nvml>) {
        let dt = if self.last_ns > 0 && now_ns > self.last_ns { (now_ns - self.last_ns) as f64 / 1e9 } else { 0.0 };
        #[cfg(not(target_os = "linux"))]
        self.list.clear();
        self.next.clear();
        self.unreadable = 0;
        #[cfg(target_os = "linux")]
        self.scan_linux(dt, cpu_w);
        #[cfg(target_os = "macos")]
        {
            let _ = (cpu_w, nv);
            self.scan_mac(now_ns, dt);
        }
        #[cfg(windows)]
        {
            self.scan_win(dt);
            // CPU percentages cover the same scan window; PID 0 (idle)
            // is already excluded by scan_raw.
            if let Some(w) = cpu_w {
                split_cpu_watts(&mut self.list, w);
            }
        }
        #[cfg(any(target_os = "linux", windows))]
        if let Some(nv) = nv {
            self.nvml.scan(nv, dt > 0.0);
            if !self.nvml.pids.is_empty() {
                for p in &mut self.list {
                    if let Some(&g) = self.nvml.pids.get(&p.pid) {
                        p.gpu = g.gpu;
                        p.gpu_mem = g.vram;
                    }
                }
            }
        }
        Self::close_fds(&mut self.prev, &mut self.open_fds); // processes that are gone
        std::mem::swap(&mut self.prev, &mut self.next);
        self.next.clear();
        self.scan_gen = self.scan_gen.wrapping_add(1);
        if !self.meta.is_empty() {
            let live = &self.prev;
            self.meta.retain(|pid, m| live.get(pid).is_some_and(|v| v.start == m.start));
        }
        #[cfg(target_os = "linux")]
        if let Some(drm) = &mut self.drm {
            let live = &self.prev;
            drm.prune(|pid, start| live.get(&pid).is_some_and(|v| v.start == start));
        }
        self.window_s = dt;
        self.last_ns = now_ns;
        self.period_ns = next_period(self.period_ns, self.list.len() + self.unreadable);
        self.net.with_latest(now_ns, |r| {
            for p in &mut self.list {
                if let Some(&[rx, tx]) = r.rates.get(&p.pid) {
                    (p.rx, p.tx) = (Some(rx), Some(tx));
                }
                if let Some(&[rx, tx]) = r.totals.get(&p.pid) {
                    (p.rxtot, p.txtot) = (Some(rx), Some(tx));
                }
            }
        });
    }

    /// Populate per-process GPU % and committed GPU memory via WDDM
    /// `D3DKMTQueryStatistics`: full utilization + memory for non-NVML GPUs
    /// and NPUs, and committed memory only for NVML-covered WDDM adapters
    /// (where NVML reports `N/A`), without overwriting any real NVML value.
    /// Runs right after [`Self::scan_with_gpu`] so `self.prev` holds the
    /// current scan's process start times and `self.window_s` holds the
    /// elapsed scan window.
    #[cfg(windows)]
    pub(crate) fn fill_win_gpu(&mut self, gpu: Option<&crate::collect::wingpu::WinGpu>, npu: Option<&crate::collect::wingpu::WinNpu>) {
        let has_generic = gpu.is_some_and(|g| g.n() > 0) || npu.is_some();
        let has_nvml_mem = gpu.is_some_and(crate::collect::wingpu::WinGpu::has_nvml_mem);
        if !has_generic && !has_nvml_mem {
            return;
        }
        self.win_gpu_next.clear();
        for p in &mut self.list {
            if p.pid <= 0 {
                continue;
            }
            let need_generic = has_generic && (p.gpu.is_none() || p.gpu_mem.is_none());
            let need_nvml_mem = has_nvml_mem && p.gpu_mem.is_none();
            if !need_generic && !need_nvml_mem {
                continue;
            }
            let pid = p.pid as u32;
            let Some(proc_h) = crate::win::Handle::process(pid, crate::win::ffi::PROCESS_QUERY_INFORMATION) else {
                continue;
            };
            let (mut generic_pct, mut generic_rt, mut generic_mem) = (None, 0i64, 0u64);
            if need_generic {
                let gs = gpu.filter(|g| g.n() > 0).and_then(|g| g.query_proc_stats_handle(proc_h.0));
                let ns = npu.and_then(|n| n.query_proc_stats_handle(proc_h.0));
                if let Some((cur_rt, cur_mem)) = match (gs, ns) {
                    (Some((gr, gm)), Some((nr, nm))) => Some((gr.saturating_add(nr), gm.saturating_add(nm))),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                } {
                    let cur_start = self.prev.get(&p.pid).map_or(0, |v| v.start);
                    let prev = self.win_gpu_prev.get(&p.pid).copied();
                    let reused = prev.is_some_and(|(old_start, _)| cur_start == 0 || old_start == 0 || old_start != cur_start);
                    generic_pct = crate::collect::wingpu::proc_gpu_pct(prev.map(|(_, rt)| rt), cur_rt, reused, self.window_s);
                    self.win_gpu_next.insert(p.pid, (cur_start, cur_rt));
                    generic_rt = cur_rt;
                    generic_mem = cur_mem;
                }
            }
            let nvml_wddm_mem = if need_nvml_mem { gpu.and_then(|g| g.query_proc_nvml_mem_handle(proc_h.0)) } else { None };
            crate::collect::wingpu::merge_win_gpu_proc(&mut p.gpu, &mut p.gpu_mem, generic_pct, generic_rt, generic_mem, nvml_wddm_mem);
        }
        std::mem::swap(&mut self.win_gpu_prev, &mut self.win_gpu_next);
        self.win_gpu_next.clear();
    }

    /// The process root's fd, for openat (None when it could not be opened).
    #[cfg(target_os = "linux")]
    fn proc_raw(&self) -> Option<i32> {
        self.proc_fd.as_ref().map(|f| f.as_raw_fd())
    }

    #[cfg(target_os = "linux")]
    fn scan_linux(&mut self, dt: f64, cpu_w: Option<f64>) {
        let Some(pfd) = self.proc_raw() else {
            self.list.clear();
            return;
        };
        let Some(dir) = sys::ProcDir::open(&self.croot) else {
            self.list.clear();
            return;
        };
        let mut total_dticks: u64 = 0;
        let mut buf = [0u8; 1024];
        let mut n_procs = 0usize;
        self.dtks.clear();
        for e in dir {
            let pid = e.pid;
            let name = e.name();
            // Single HashMap lookup into `self.prev` takes both kept fds
            // (a read fails once its process is gone, even if the pid was reused).
            let mut fd: Option<OwnedFd> = None;
            let mut old_io_fd: Option<OwnedFd> = None;
            let mut n: Option<usize> = None;
            let old = if let Some(o) = self.prev.get_mut(&pid) {
                if let Some(f) = o.stat_fd.take() {
                    n = pread_all(f.as_fd(), &mut buf);
                    if n.is_some() {
                        fd = Some(f);
                    } else {
                        // f closes here
                        self.open_fds = self.open_fds.saturating_sub(1);
                    }
                }
                old_io_fd = o.io_fd.take();
                Some(o.values())
            } else {
                None
            };
            if n.is_none()
                && let Some(f) = open_at_parts(pfd, name, b"/stat")
            {
                n = pread_all(f.as_fd(), &mut buf);
                if n.is_some() && self.open_fds < self.fd_budget {
                    fd = Some(f);
                    self.open_fds += 1;
                }
            }
            let Some(st) = n.and_then(|k| parse_stat(&buf[..k])) else {
                if fd.take().is_some() {
                    self.open_fds = self.open_fds.saturating_sub(1);
                }
                if old_io_fd.take().is_some() {
                    self.open_fds = self.open_fds.saturating_sub(1);
                }
                continue;
            };
            let state = if st.state.is_ascii_graphic() { st.state as char } else { '\0' };
            // Reuse existing `Proc` slots (and their `name` String buffers) across scans
            // so steady-state scans perform zero per-process String heap allocations.
            if n_procs == self.list.len() {
                self.list.push(Proc::default());
            } else {
                self.list[n_procs].reset_keep_bufs();
            }
            let p = &mut self.list[n_procs];
            p.pid = pid;
            p.ppid = st.ppid;
            p.state = state;
            p.threads = st.threads;
            p.mem = Some(st.rss_pages.saturating_mul(self.page));
            p.set_name(st.comm);
            p.pgid = Some(st.pgrp);
            p.tpgid = st.tpgid;
            p.start_ms = self.boot_ms.and_then(|b| linux_start_ms(b, self.hz, st.start));
            p.time_s = Some(st.ticks as f64 / self.hz.max(1) as f64);
            let same = old.as_ref().is_some_and(|o| o.start == st.start);
            let o = old.unwrap_or_default();
            let mut np = Prev { start: st.start, cpu: st.ticks, stat_fd: fd, ..Default::default() };
            let mut dtk_for_energy = u64::MAX;
            if same && dt > 0.0 {
                let dtk = st.ticks.saturating_sub(o.cpu);
                total_dticks = total_dticks.saturating_add(dtk);
                dtk_for_energy = dtk;
                p.cpu = Some((dtk as f64 / self.hz.max(1) as f64 / dt * 100.0) as f32);
            }
            // storage I/O: readable for our own processes only; a denied
            // process is not retried. /proc/<pid>/io sums every thread and
            // costs as much as stat, so a process that used no CPU since the
            // last scan (it cannot have issued I/O) keeps its counters.
            let mut io_fd = if same {
                old_io_fd
            } else {
                if old_io_fd.take().is_some() {
                    self.open_fds = self.open_fds.saturating_sub(1);
                }
                None
            };
            let idle = same && st.ticks == o.cpu && !o.io_denied;
            if idle {
                np.rd = o.rd;
                np.wr = o.wr;
                np.io_denied = o.io_denied;
                np.io_fd = io_fd;
                if dt > 0.0 && np.rd.is_some() {
                    p.rd = Some(0.0);
                    p.wr = Some(0.0);
                }
            } else if !(same && o.io_denied) {
                let mut ib = [0u8; 512];
                let mut got = None;
                if let Some(f) = io_fd.take() {
                    got = pread_all(f.as_fd(), &mut ib);
                    if got.is_some() {
                        io_fd = Some(f);
                    } else {
                        // f closes here
                        self.open_fds = self.open_fds.saturating_sub(1);
                    }
                }
                if got.is_none()
                    && let Some(f) = open_at_parts(pfd, name, b"/io")
                {
                    got = pread_all(f.as_fd(), &mut ib);
                    if got.is_some() && self.open_fds < self.fd_budget {
                        io_fd = Some(f);
                        self.open_fds += 1;
                    }
                }
                np.io_fd = io_fd;
                match got {
                    Some(k) => {
                        if let Some(io) = parse_io(&ib[..k]) {
                            np.rd = Some(io[0]);
                            np.wr = Some(io[1]);
                            if same
                                && dt > 0.0
                                && let (Some(r0), Some(w0)) = (o.rd, o.wr)
                            {
                                p.rd = Some(io[0].saturating_sub(r0) as f64 / dt);
                                p.wr = Some(io[1].saturating_sub(w0) as f64 / dt);
                            }
                        }
                    }
                    None => np.io_denied = true,
                }
            } else {
                np.io_denied = true;
                if io_fd.take().is_some() {
                    self.open_fds = self.open_fds.saturating_sub(1);
                }
            }
            p.rdtot = np.rd;
            p.wrtot = np.wr;
            self.next.insert(pid, np);
            n_procs += 1;
            self.dtks.push(dtk_for_energy);
        }
        self.list.truncate(n_procs);
        // energy estimate: package power split by each process's CPU time
        if let Some(w) = cpu_w
            && total_dticks > 0
            && dt > 0.0
        {
            let inv = w / total_dticks as f64;
            for (p, &dtk) in self.list.iter_mut().zip(&self.dtks) {
                if dtk != u64::MAX {
                    p.watts = Some((dtk as f64 * inv) as f32);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[cfg(test)]
    pub fn new_with_helper(sock: String) -> Scanner {
        let mut s = Self::new();
        s.helper = crate::macos_helper::Client::new(sock);
        s
    }

    #[cfg(target_os = "macos")]
    fn scan_mac(&mut self, now_ns: u64, dt: f64) {
        self.scan_mac_rusage(now_ns, dt);
        // start times and process groups of this scan's processes (one
        // KERN_PROC_ALL sysctl for all, avoiding per-row KERN_PROC_PID calls)
        if self.table.load() {
            self.table_by_pid.clear();
            self.table_by_pid.reserve(self.table.procs.len());
            for (idx, e) in self.table.procs.iter().enumerate() {
                self.table_by_pid.insert(e.pid, idx);
            }
            for p in &mut self.list {
                if let Some(&idx) = self.table_by_pid.get(&p.pid) {
                    let e = self.table.procs[idx];
                    if e.start_us > 0 {
                        p.start_ms = Some((e.start_us / 1000) as i64);
                        p.pgid = Some(e.pgid);
                        p.tpgid = e.tpgid;
                    }
                }
            }
        }
        // GPU time of every Metal client: walk IOAccelerator on the baseline
        // scan, immediately on the first rate scan, and then every GPU_EVERY_NS
        // (computing exact deltas over the actual elapsed time between samples).
        let sample_gpu = self.gpu_last_ns == 0
            || (!self.gpu_have_rates && self.gpu_have_prev && now_ns > self.gpu_last_ns)
            || now_ns.saturating_sub(self.gpu_last_ns) >= GPU_EVERY_NS;
        if sample_gpu {
            let gpu_dt = if self.gpu_last_ns > 0 && now_ns > self.gpu_last_ns { (now_ns - self.gpu_last_ns) as f64 / 1e9 } else { 0.0 };
            std::mem::swap(&mut self.gpu_prev, &mut self.gpu_now);
            let gpu_ok = crate::appenergy::gpu_times(&mut self.gpu_now);
            let have_gpu = gpu_ok && self.gpu_have_prev && gpu_dt > 0.0;
            self.gpu_have_prev = gpu_ok;
            self.gpu_have_rates = have_gpu;
            self.gpu_last_ns = now_ns.max(1);
            self.gpu_rates.clear();
            if have_gpu {
                for p in &mut self.list {
                    let cur_start = self.next.get(&p.pid).map_or(0, |cur| cur.start);
                    let prev_ns = self.gpu_prev.get(&p.pid).copied();
                    // Rebaseline if either start time is unknown or changed, so a
                    // PID that was unreadable during the previous GPU walk cannot
                    // have its counter subtracted from a replacement process.
                    let pid_reused = prev_ns.is_some() && (cur_start == 0 || self.gpu_prev_starts.get(&p.pid).is_none_or(|&old| old == 0 || old != cur_start));
                    let pct = gpu_busy_pct(prev_ns, self.gpu_now.get(&p.pid).copied(), pid_reused, gpu_dt);
                    p.gpu = pct;
                    if let Some(g) = pct
                        && g > 0.0
                        && cur_start != 0
                    {
                        self.gpu_rates.insert(p.pid, (cur_start, g));
                    }
                }
            }
            self.gpu_prev_starts.clear();
            for &pid in self.gpu_now.keys() {
                if let Some(cur) = self.next.get(&pid)
                    && cur.start != 0
                {
                    self.gpu_prev_starts.insert(pid, cur.start);
                }
            }
        } else if self.gpu_have_rates {
            for p in &mut self.list {
                let cur_start = self.next.get(&p.pid).map_or(0, |cur| cur.start);
                let pct = if cur_start != 0 { self.gpu_rates.get(&p.pid).filter(|&&(s, _)| s == cur_start).map_or(0.0, |&(_, g)| g) } else { 0.0 };
                p.gpu = Some(pct);
            }
        }
        // Power assertions are long-lived state: query powerd at most every ASSERTS_EVERY_NS.
        let fresh_asserts = self.asserts_last_ns == 0 || now_ns.saturating_sub(self.asserts_last_ns) >= ASSERTS_EVERY_NS;
        if fresh_asserts {
            crate::appenergy::assertions(&mut self.asserts);
            self.asserts_starts.clear();
            for &pid in self.asserts.keys() {
                if let Some(cur) = self.next.get(&pid)
                    && cur.start != 0
                {
                    self.asserts_starts.insert(pid, cur.start);
                }
            }
            self.asserts_last_ns = now_ns.max(1);
        } else if !self.asserts.is_empty() {
            // Invalidate cached assertions if the owning process exited or its PID was reused.
            self.asserts.retain(|pid, _| self.next.get(pid).is_some_and(|cur| cur.start != 0 && self.asserts_starts.get(pid) == Some(&cur.start)));
            self.asserts_starts.retain(|pid, _| self.asserts.contains_key(pid));
        }
        if !self.asserts.is_empty() {
            for p in &mut self.list {
                if let Some(a) = self.asserts.get(&p.pid) {
                    p.sleep = a.clone();
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn scan_mac_rusage(&mut self, now_ns: u64, dt: f64) {
        let feed_apps = self.apps.due(now_ns);
        if let Some((rows, unreadable)) = self.helper.procs() {
            self.unreadable = unreadable;
            if feed_apps {
                self.apps.sweep_rows(now_ns, &rows);
            }
            for r in rows {
                self.push_mac_proc(dt, r.pid, r.start, r.cpu_ns, r.mem, r.rd, r.wr, r.energy_nj);
                if let Some(p) = self.list.last_mut() {
                    p.threads = r.threads;
                }
            }
            return;
        }
        use crate::collect::darwin as d;
        if feed_apps {
            self.apps.begin(now_ns);
        }
        let mut pids = std::mem::take(&mut self.pids);
        // SAFETY: RusageV6 is plain old data.
        let mut ri: d::RusageV6 = unsafe { std::mem::zeroed() };
        for &pid in d::list_all_pids(&mut pids) {
            if pid <= 0 {
                continue;
            }
            let Some(r) = self.rusage.proc_row(pid, &mut ri) else {
                self.unreadable += 1;
                continue;
            };
            if feed_apps && let Some(e) = r.energy_nj {
                self.apps.observe(r.pid, r.start, e, || crate::appenergy::proc_name(r.pid));
            }
            self.push_mac_proc(dt, r.pid, r.start, r.cpu_ns, r.mem, r.rd, r.wr, r.energy_nj);
        }
        self.pids = pids;
        if feed_apps {
            self.apps.end();
        }
    }

    #[cfg(windows)]
    fn scan_win(&mut self, dt: f64) {
        let mut buf = std::mem::take(&mut self.win_buf);
        crate::win::procs::scan_raw(&mut buf, |w, name| {
            self.push_mac_proc(dt, w.pid as i32, w.start, w.cpu_ns, w.mem, w.rd, w.wr, None);
            if let Some(p) = self.list.last_mut() {
                p.ppid = w.ppid as i32;
                p.start_ms = filetime_to_ms(w.start);
                p.state = w.state;
                p.threads = w.threads;
                p.set_name_utf16(crate::collect::winsensors::strip_exe_utf16(name));
            }
            true
        });
        if buf.capacity() > crate::collect::winsensors::PROC_BUF_MAX_RETAIN_WORDS {
            buf = Vec::new();
        }
        self.win_buf = buf;
    }

    #[cfg(any(target_os = "macos", windows))]
    #[allow(clippy::too_many_arguments)]
    fn push_mac_proc(&mut self, dt: f64, pid: i32, start: u64, cpu_ns: u64, mem: u64, rd: u64, wr: u64, energy: Option<u64>) {
        let mut p = Proc { pid, mem: Some(mem), time_s: Some(cpu_ns as f64 / 1e9), rdtot: Some(rd), wrtot: Some(wr), ..Default::default() };
        let np = Prev { start, cpu: cpu_ns, rd: Some(rd), wr: Some(wr), energy, ..Default::default() };
        if let Some(old) = self.prev.get(&pid)
            && old.start == np.start
            && dt > 0.0
        {
            p.cpu = Some((cpu_ns.saturating_sub(old.cpu) as f64 / 1e9 / dt * 100.0) as f32);
            p.rd = Some(rd.saturating_sub(old.rd.unwrap_or(0)) as f64 / dt);
            p.wr = Some(wr.saturating_sub(old.wr.unwrap_or(0)) as f64 / dt);
            if let (Some(e), Some(e0)) = (energy, old.energy) {
                p.watts = Some((e.saturating_sub(e0) as f64 / 1e9 / dt) as f32);
            }
        }
        self.next.insert(pid, np);
        self.list.push(p);
    }

    /// Keep network sampling on while a client sorts by network.
    pub fn want_net(&mut self, now_ns: u64) {
        if sys::IS_MACOS && self.net_ok {
            self.net.want(now_ns, nettop);
        }
    }

    /// The start time of `list[i]`'s process (0: unknown), and whether its
    /// cached name, user and arguments can be used: same process, younger
    /// than its ttl (8-12 scans, staggered by pid), with arguments when
    /// asked for (Linux: and the name still the same; it changes at exec).
    fn meta_hit(&self, i: usize, args: bool) -> (u64, bool) {
        let pid = self.list[i].pid;
        let start = self.prev.get(&pid).map_or(0, |v| v.start);
        let ttl = 8 + (pid as u32 % 5);
        let hit = start != 0
            && self.meta.get(&pid).is_some_and(|m| {
                m.start == start && self.scan_gen.wrapping_sub(m.epoch) < ttl && (!args || m.args.is_some()) && (!sys::IS_LINUX || m.name == self.list[i].name)
            });
        (start, hit)
    }

    /// Select top CPU, GPU, and memory processes from the latest scan
    /// without reading command-line args or spawning external helpers.
    pub fn snapshot_top(&mut self, max_rows: usize, now_ns: u64) -> Vec<crate::proto::top_procs::TopProc> {
        #[cfg(target_os = "linux")]
        if let Some(drm) = &mut self.drm {
            for p in &mut self.list {
                if p.mem.is_none_or(|m| m == 0) {
                    continue;
                }
                let start = self.prev.get(&p.pid).map_or(0, |v| v.start);
                if let Some(g) = drm.sample_pid_once(p.pid, start, now_ns, self.scan_gen) {
                    let mut merged = crate::procgpu::PidGpu { gpu: p.gpu, vram: p.gpu_mem };
                    merged.merge(g);
                    p.gpu = merged.gpu;
                    p.gpu_mem = merged.vram;
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = now_ns;

        let cap = max_rows.clamp(1, crate::proto::top_procs::MAX_ROWS_PER_SNAPSHOT);
        let mut chosen: Vec<usize> = Vec::with_capacity(cap);
        fn push_unique(chosen: &mut Vec<usize>, cap: usize, idx: usize) {
            if chosen.len() < cap && !chosen.contains(&idx) {
                chosen.push(idx);
            }
        }

        let cpu_quota = cap.div_ceil(2);
        let mut by_cpu: Vec<usize> = (0..self.list.len()).filter(|&i| self.list[i].cpu.is_some_and(|c| c > 0.1)).collect();
        by_cpu.sort_by(|&a, &b| self.list[b].cpu.unwrap_or(0.0).total_cmp(&self.list[a].cpu.unwrap_or(0.0)));
        for &i in by_cpu.iter().take(cpu_quota) {
            push_unique(&mut chosen, cap, i);
        }

        let mut by_gpu: Vec<usize> =
            (0..self.list.len()).filter(|&i| self.list[i].gpu.is_some_and(|g| g > 0.5) || self.list[i].gpu_mem.is_some_and(|m| m > 0)).collect();
        by_gpu.sort_by(|&a, &b| {
            self.list[b]
                .gpu
                .unwrap_or(0.0)
                .total_cmp(&self.list[a].gpu.unwrap_or(0.0))
                .then_with(|| self.list[b].gpu_mem.unwrap_or(0).cmp(&self.list[a].gpu_mem.unwrap_or(0)))
        });
        for &i in by_gpu.iter().take(2) {
            push_unique(&mut chosen, cap, i);
        }

        let disk_quota = if cap >= 3 { (cap / 4).clamp(1, 2) } else { 0 };
        if disk_quota > 0 {
            let disk_of = |i: usize| self.list[i].rd.unwrap_or(0.0) + self.list[i].wr.unwrap_or(0.0);
            let mut by_disk: Vec<usize> = (0..self.list.len()).filter(|&i| disk_of(i) > 0.0).collect();
            by_disk.sort_by(|&a, &b| disk_of(b).total_cmp(&disk_of(a)));
            for &i in by_disk.iter().take(disk_quota) {
                push_unique(&mut chosen, cap, i);
            }
        }

        for i in top_n(&self.list, Key::Mem, cap) {
            if chosen.len() >= cap {
                break;
            }
            if self.list[i].mem.is_some_and(|m| m > 0) {
                push_unique(&mut chosen, cap, i);
            }
        }
        if chosen.len() < cap {
            for i in top_n(&self.list, Key::Cpu, cap) {
                push_unique(&mut chosen, cap, i);
            }
        }
        if chosen.len() < cap {
            for i in top_n(&self.list, Key::Mem, cap) {
                push_unique(&mut chosen, cap, i);
            }
        }

        let mut out = Vec::with_capacity(chosen.len());
        for &i in &chosen {
            let pid = self.list[i].pid;
            let (start, hit) = self.meta_hit(i, false);
            let mut user = if hit { self.meta[&pid].user.clone() } else { String::new() };
            #[cfg(target_os = "macos")]
            if hit && self.list[i].name.is_empty() && !self.meta[&pid].name.is_empty() {
                self.list[i].set_name(self.meta[&pid].name.as_bytes());
            }
            if !hit {
                #[cfg(target_os = "linux")]
                {
                    let mut pbuf = [0u8; 12];
                    let pbytes = fmt_pid_bytes(&mut pbuf, pid);
                    let mut sb = [0u8; 2048];
                    if let Some(k) = self.proc_raw().and_then(|fd| read_at_parts(fd, pbytes, b"/status", &mut sb))
                        && let Some(uid) = parse_status_uid(&sb[..k])
                    {
                        user = self.users.name(uid).to_string();
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    let m = mac_meta(pid, None);
                    if !m.name.is_empty() {
                        self.list[i].name = m.name;
                    }
                    if let Some((uid, ppid, state)) = m.ids {
                        user = self.users.name(uid).to_string();
                        self.list[i].ppid = ppid;
                        self.list[i].state = state;
                    }
                }
                #[cfg(windows)]
                {
                    user = crate::win::procs::user_of(pid as u32).unwrap_or_default();
                }
                if start != 0 {
                    self.meta.insert(
                        pid,
                        ProcMeta {
                            start,
                            epoch: self.scan_gen,
                            ppid: self.list[i].ppid,
                            state: self.list[i].state,
                            name: self.list[i].name.clone(),
                            user: user.clone(),
                            args: None,
                            cgroup: None,
                            bundle: None,
                        },
                    );
                }
            }

            let p = &self.list[i];
            let mut tp = crate::proto::top_procs::TopProc::new(p.pid, &user, &p.name);
            tp.cpu = p.cpu.filter(|v| v.is_finite() && *v >= 0.0);
            tp.mem = p.mem;
            tp.rd = p.rd.filter(|v| v.is_finite() && *v >= 0.0).map(|v| v.round() as u64);
            tp.wr = p.wr.filter(|v| v.is_finite() && *v >= 0.0).map(|v| v.round() as u64);
            tp.gpu = p.gpu.filter(|v| v.is_finite() && *v >= 0.0);
            tp.gpu_mem = p.gpu_mem;
            out.push(tp);
        }

        out.sort_by(|a, b| {
            b.cpu
                .unwrap_or(0.0)
                .total_cmp(&a.cpu.unwrap_or(0.0))
                .then_with(|| b.gpu.unwrap_or(0.0).total_cmp(&a.gpu.unwrap_or(0.0)))
                .then_with(|| b.mem.unwrap_or(0).cmp(&a.mem.unwrap_or(0)))
        });
        out
    }

    /// Close cached `/proc` file descriptors while retaining `prev` counters.
    pub fn release_fds(&mut self) {
        Self::close_fds(&mut self.prev, &mut self.open_fds);
        Self::close_fds(&mut self.next, &mut self.open_fds);
    }

    /// Answer: header, then the top `o.n` rows for `o.key`.
    pub fn write(&mut self, out: &mut String, o: Opts) {
        self.write_pids(out, o, &[]);
    }

    /// [`Scanner::write`] for the processes in `pids` only (none: every
    /// process), still sorted by `o.key` and at most `o.n`; the header
    /// says `pids=` how many were asked for. A pid the scan did not see
    /// (gone, or not readable) has no row.
    pub fn write_pids(&mut self, out: &mut String, o: Opts, pids: &[u32]) {
        self.write_pids_at(out, o, pids, sys::mono_ns());
    }

    fn write_pids_at(&mut self, out: &mut String, o: Opts, pids: &[u32], now_ns: u64) {
        let top = if pids.is_empty() { top_n(&self.list, o.key, o.n.min(500)) } else { top_of(&self.list, o.key, o.n.min(500), pids) };
        self.write_head(out, o, if pids.is_empty() { None } else { Some(("pids", pids.len())) });
        self.write_rows(out, o, top, now_ns);
    }

    /// [`Scanner::write`] for the processes whose name or pid holds `text`;
    /// the header says `matches=` how many do. It looks at what every client
    /// is sent only: not at users or command lines, which are read for the
    /// rows of an answer, not for every process.
    pub fn write_named(&mut self, out: &mut String, o: Opts, text: &str) {
        // the names this scan left out (macOS), once per scan
        #[cfg(target_os = "macos")]
        for p in self.list.iter_mut().filter(|p| p.name.is_empty()) {
            match self.meta.get(&p.pid).filter(|m| self.prev.get(&p.pid).is_some_and(|v| v.start == m.start)) {
                Some(m) => p.set_name(m.name.as_bytes()),
                None => p.set_name(crate::appenergy::proc_name(p.pid).as_bytes()),
            }
        }
        let (top, all) = top_named(&self.list, o.key, o.n.min(500), text);
        self.write_head(out, o, Some(("matches", all)));
        self.write_rows(out, o, top, sys::mono_ns());
    }

    /// The answer's header; `sel`: what its rows were selected by.
    fn write_head(&self, out: &mut String, o: Opts, sel: Option<(&str, usize)>) {
        let _ = write!(
            out,
            "sort={}\nkeys={}\nenergy={}\nprocs={}\nunreadable={}\nwindow={:.2}\ninterval={}\n\n",
            o.key.name(),
            self.keys_text(),
            if self.energy_est { "est" } else { "measured" },
            self.list.len() + self.unreadable,
            self.unreadable,
            self.window_s,
            self.period_ns / 1_000_000_000
        );
        #[cfg(target_os = "macos")]
        {
            // inserted before the blank line that ends the header
            out.pop();
            let _ = write!(out, "e12span={}\n\n", self.apps.ledger.span_s(sys::mono_ns()));
        }
        if let Some((what, n)) = sel {
            out.pop();
            let _ = write!(out, "{what}={n}\n\n");
        }
    }

    fn write_rows(&mut self, out: &mut String, o: Opts, top: Vec<usize>, now_ns: u64) {
        // Linux DRM fdinfo (AMD/Intel): read on demand for the selected rows
        // only (requested pids for `p <pids>`, or top-N rows for unfiltered
        // `p`), at most once per scan_gen so repeated answers cost nothing.
        #[cfg(target_os = "linux")]
        if let Some(drm) = &mut self.drm {
            for &i in &top {
                let pid = self.list[i].pid;
                let start = self.prev.get(&pid).map_or(0, |v| v.start);
                if let Some(g) = drm.sample_pid_once(pid, start, now_ns, self.scan_gen) {
                    let mut merged = crate::procgpu::PidGpu { gpu: self.list[i].gpu, vram: self.list[i].gpu_mem };
                    merged.merge(g);
                    self.list[i].gpu = merged.gpu;
                    self.list[i].gpu_mem = merged.vram;
                }
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = now_ns;
        #[cfg(target_os = "macos")]
        let helper_meta: HashMap<i32, crate::macos_helper::MetaRow, sys::FastBuildHasher> = if self.helper.is_active() {
            let missed: Vec<i32> = top.iter().filter(|&&i| !self.meta_hit(i, o.args).1).map(|&i| self.list[i].pid).collect();
            if missed.is_empty() { HashMap::default() } else { self.helper.meta(&missed, o.args).unwrap_or_default().into_iter().map(|r| (r.pid, r)).collect() }
        } else {
            HashMap::default()
        };
        #[cfg(windows)]
        let mut cmd_buf = Vec::new();
        #[cfg(windows)]
        {
            const WIN_SVCS_EVERY_NS: u64 = 10_000_000_000;
            if self.win_svcs_ns == 0 || now_ns.saturating_sub(self.win_svcs_ns) >= WIN_SVCS_EVERY_NS {
                self.win_svcs_ns = now_ns.max(1);
                match crate::win::procs::service_pids() {
                    Ok(map) => self.win_svcs = map,
                    Err(5) => {
                        self.win_svc_helper.try_connect();
                        if let Some(map) = self.win_svc_helper.query_services() {
                            self.win_svcs = map;
                        }
                    }
                    Err(_) => {}
                }
            }
        }
        for i in top {
            let pid = self.list[i].pid;
            let (start, hit) = self.meta_hit(i, o.args);
            if hit {
                let m = &self.meta[&pid];
                #[cfg(target_os = "macos")]
                {
                    if self.list[i].name.is_empty() && !m.name.is_empty() {
                        self.list[i].set_name(m.name.as_bytes());
                    }
                    if self.list[i].ppid == 0 {
                        self.list[i].ppid = m.ppid;
                    }
                    if self.list[i].state == '\0' {
                        self.list[i].state = m.state;
                    }
                }
                #[cfg(windows)]
                let cg = self.win_svcs.get(&(pid as u32)).map(String::as_str).or_else(|| m.cgroup.as_deref().filter(|s| !s.starts_with("svc:")));
                #[cfg(not(windows))]
                let cg = m.cgroup.as_deref();
                let raw_args = if o.args { m.args.as_deref().unwrap_or("") } else { "" };
                let bundle = if o.args { m.bundle.as_deref() } else { None };
                #[cfg(windows)]
                let svc_args: String;
                #[cfg(windows)]
                let args = if o.args
                    && let Some(svc) = cg.and_then(|s| s.strip_prefix("svc:"))
                    && (raw_args.is_empty() || self.list[i].name.eq_ignore_ascii_case("svchost"))
                {
                    svc_args = if raw_args.is_empty() { svc.to_string() } else { format!("{svc} · {raw_args}") };
                    svc_args.as_str()
                } else {
                    raw_args
                };
                #[cfg(not(windows))]
                let args = raw_args;
                #[cfg(target_os = "macos")]
                {
                    if self.list[i].threads == 0
                        && let Some((thr, _)) = crate::collect::darwin::read_task_info(pid)
                    {
                        self.list[i].threads = thr;
                    }
                    self.list[i].e12 = self.apps.ledger.total(&self.list[i].name);
                }
                write_row(out, &self.list[i], &m.user, args, cg, bundle);
                continue;
            }
            #[cfg(windows)]
            let (user, args, cgroup) = {
                let cmd = if o.args {
                    crate::win::command_line(pid as u32, &mut cmd_buf).map(|a| sys::str_prefix(&a, 512).to_string()).unwrap_or_default()
                } else {
                    String::new()
                };
                // Keep `win_svcs` authoritative and cache only undecorated
                // command lines in `ProcMeta`; decorate `svchost` at write time.
                (crate::win::procs::user_of(pid as u32).unwrap_or_default(), cmd, None::<String>)
            };
            #[cfg(unix)]
            let mut user = String::new();
            #[cfg(unix)]
            let mut args = String::new();
            #[cfg(unix)]
            #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
            let mut cgroup: Option<String> = None;
            #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
            let mut bundle: Option<String> = None;
            #[cfg(target_os = "linux")]
            {
                let mut pbuf = [0u8; 12];
                let pbytes = fmt_pid_bytes(&mut pbuf, pid);
                let mut sb = [0u8; 2048];
                if let Some(k) = self.proc_raw().and_then(|fd| read_at_parts(fd, pbytes, b"/status", &mut sb))
                    && let Some(uid) = parse_status_uid(&sb[..k])
                {
                    user = self.users.name(uid).to_string();
                }
                if o.args {
                    let mut cb = [0u8; 512];
                    if let Some(k) = self.proc_raw().and_then(|fd| read_at_parts(fd, pbytes, b"/cmdline", &mut cb)) {
                        args = cmdline(&cb[..k], 512);
                    }
                }
                // Reuse cached cgroup for the same `(pid, start)` when still
                // running the same executable (e.g. TTL refresh or args toggle)
                // so steady-state scans perform zero extra `/proc/<pid>/cgroup` opens.
                if start != 0
                    && let Some(prev_meta) = self.meta.get(&pid)
                    && prev_meta.start == start
                    && prev_meta.name == self.list[i].name
                {
                    cgroup = prev_meta.cgroup.clone();
                } else {
                    let mut cgb = [0u8; 1024];
                    if let Some(k) = self.proc_raw().and_then(|fd| read_at_parts(fd, pbytes, b"/cgroup", &mut cgb))
                        && let Ok(text) = std::str::from_utf8(sys::utf8_prefix(&cgb[..k], k))
                    {
                        cgroup = crate::collect::cgroup::parse_proc_cgroup_label(text);
                    }
                }
            }
            #[cfg(target_os = "macos")]
            {
                if let Some(hm) = helper_meta.get(&pid) {
                    if !hm.name.is_empty() {
                        self.list[i].set_name(hm.name.as_bytes());
                    }
                    self.list[i].ppid = hm.ppid;
                    self.list[i].state = hm.state;
                    user = self.users.name(hm.uid).to_string();
                    if o.args {
                        args = hm.args.clone();
                        if !hm.bundle.is_empty() {
                            bundle = Some(hm.bundle.clone());
                        }
                    }
                } else {
                    let m = mac_meta(pid, o.args.then_some(&mut self.args_buf));
                    if !m.name.is_empty() {
                        self.list[i].name = m.name;
                    }
                    if let Some((uid, ppid, state)) = m.ids {
                        user = self.users.name(uid).to_string();
                        self.list[i].ppid = ppid;
                        self.list[i].state = state;
                    }
                    args = m.args;
                    if !m.bundle.is_empty() {
                        bundle = Some(m.bundle);
                    }
                }
            }
            #[cfg(target_os = "macos")]
            {
                if self.list[i].threads == 0
                    && let Some((thr, _)) = crate::collect::darwin::read_task_info(pid)
                {
                    self.list[i].threads = thr;
                }
                self.list[i].e12 = self.apps.ledger.total(&self.list[i].name);
            }
            #[cfg(windows)]
            {
                let cg = self.win_svcs.get(&(pid as u32)).map(String::as_str);
                let svc_args: String;
                let shown_args = if o.args
                    && let Some(svc) = cg.and_then(|s| s.strip_prefix("svc:"))
                    && (args.is_empty() || self.list[i].name.eq_ignore_ascii_case("svchost"))
                {
                    svc_args = if args.is_empty() { svc.to_string() } else { format!("{svc} · {args}") };
                    svc_args.as_str()
                } else {
                    args.as_str()
                };
                write_row(out, &self.list[i], &user, shown_args, cg, bundle.as_deref());
            }
            #[cfg(not(windows))]
            write_row(out, &self.list[i], &user, &args, cgroup.as_deref(), bundle.as_deref());
            if start != 0 {
                self.meta.insert(
                    pid,
                    ProcMeta {
                        start,
                        epoch: self.scan_gen,
                        ppid: self.list[i].ppid,
                        state: self.list[i].state,
                        name: self.list[i].name.clone(),
                        user,
                        args: if o.args { Some(args) } else { None },
                        cgroup,
                        bundle,
                    },
                );
            }
        }
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        Self::close_fds(&mut self.prev, &mut self.open_fds);
        Self::close_fds(&mut self.next, &mut self.open_fds);
    }
}

// ---------------------------------------------------------------- actions

/// What the process box can do to a local process (never to a remote host:
/// the TUI checks that the host is this machine before calling `act`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PAction {
    /// send a signal (number, name without "SIG")
    Signal(i32, &'static str),
    /// change the nice value by this much (clamped to -20..19)
    Renice(i32),
}

/// Signals offered by the signal menu, in menu order (keys 1-6).
#[cfg(unix)]
pub const SIGNALS: &[(i32, &str)] =
    &[(sig::SIGTERM, "TERM"), (sig::SIGKILL, "KILL"), (sig::SIGHUP, "HUP"), (sig::SIGINT, "INT"), (sig::SIGSTOP, "STOP"), (sig::SIGCONT, "CONT")];
/// What Windows can do to another process: end it (there is no polite
/// request to send an arbitrary process), suspend or resume it.
#[cfg(windows)]
pub const SIGNALS: &[(i32, &str)] = &[(sig::SIGTERM, "end"), (sig::SIGSTOP, "suspend"), (sig::SIGCONT, "resume")];
/// `K`: the first entry (SIGTERM; on Windows, end).
pub const TERM: (i32, &str) = SIGNALS[0];
/// The menu as the process box's bottom line and the detail card show it.
#[cfg(unix)]
pub const MENU: (&str, &str) = ("1term 2kill 3hup 4int 5stop 6cont 0other +/-nice", " signal: 1-6 · 0 other · +/- nice ");
#[cfg(windows)]
pub const MENU: (&str, &str) = ("1end 2suspend 3resume +/-priority", " 1 end · 2 suspend · 3 resume · +/- priority ");

/// Every signal by its name, for the menu's `0`.
#[cfg(unix)]
const ALL_SIGNALS: &[(i32, &str)] = &[
    (libc::SIGHUP, "HUP"),
    (libc::SIGINT, "INT"),
    (libc::SIGQUIT, "QUIT"),
    (libc::SIGILL, "ILL"),
    (libc::SIGTRAP, "TRAP"),
    (libc::SIGABRT, "ABRT"),
    (libc::SIGBUS, "BUS"),
    (libc::SIGFPE, "FPE"),
    (libc::SIGKILL, "KILL"),
    (libc::SIGUSR1, "USR1"),
    (libc::SIGSEGV, "SEGV"),
    (libc::SIGUSR2, "USR2"),
    (libc::SIGPIPE, "PIPE"),
    (libc::SIGALRM, "ALRM"),
    (libc::SIGTERM, "TERM"),
    (libc::SIGCHLD, "CHLD"),
    (libc::SIGCONT, "CONT"),
    (libc::SIGSTOP, "STOP"),
    (libc::SIGTSTP, "TSTP"),
    (libc::SIGTTIN, "TTIN"),
    (libc::SIGTTOU, "TTOU"),
    (libc::SIGURG, "URG"),
    (libc::SIGXCPU, "XCPU"),
    (libc::SIGXFSZ, "XFSZ"),
    (libc::SIGVTALRM, "VTALRM"),
    (libc::SIGPROF, "PROF"),
    (libc::SIGWINCH, "WINCH"),
    (libc::SIGIO, "IO"),
    (libc::SIGSYS, "SYS"),
    #[cfg(target_os = "linux")]
    (libc::SIGPWR, "PWR"),
    #[cfg(target_os = "macos")]
    (libc::SIGINFO, "INFO"),
];
#[cfg(windows)]
const ALL_SIGNALS: &[(i32, &str)] = SIGNALS;

/// How much `+` / `-` in the signal menu change the nice value.
pub const RENICE_STEP: i32 = 5;

impl PAction {
    /// Menu entry `k` (b'1'..b'6' signals, b'+' / b'-' renice).
    pub fn from_menu_key(k: u8) -> Option<PAction> {
        match k {
            b'1'..=b'9' => SIGNALS.get((k - b'1') as usize).map(|&(n, s)| PAction::Signal(n, s)),
            b'+' | b'=' => Some(PAction::Renice(RENICE_STEP)),
            b'-' | b'_' => Some(PAction::Renice(-RENICE_STEP)),
            _ => None,
        }
    }

    /// The signal called `text`: "usr1", "SIGUSR1" or its number here.
    pub fn from_signal_name(text: &str) -> Option<PAction> {
        let t = text.trim().to_ascii_uppercase();
        let name = t.strip_prefix("SIG").unwrap_or(&t);
        let num = name.parse::<i32>().ok();
        ALL_SIGNALS.iter().find(|(n, s)| num == Some(*n) || s.eq_ignore_ascii_case(name)).map(|&(n, s)| PAction::Signal(n, s))
    }

    /// "SIGKILL", "nice +5"; on Windows "end", "priority down"
    pub fn label(self) -> String {
        match self {
            PAction::Signal(_, s) if sys::IS_WINDOWS => s.to_string(),
            PAction::Signal(_, s) => format!("SIG{s}"),
            PAction::Renice(d) if sys::IS_WINDOWS => format!("priority {}", if d > 0 { "down" } else { "up" }),
            PAction::Renice(d) => format!("nice {d:+}"),
        }
    }
}

#[cfg(windows)]
pub fn nice_of(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    crate::win::procs::nice_of(pid as u32)
}

/// The local user's name (the process box's scope filter).
pub fn my_user() -> String {
    #[cfg(windows)]
    return crate::win::procs::my_user();
    #[cfg(unix)]
    // SAFETY: getuid has no arguments and cannot fail.
    return Users::default().name(unsafe { libc::getuid() }).to_string();
}

#[cfg(target_os = "linux")]
fn errno_loc() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__errno_location() }
}
#[cfg(target_os = "macos")]
fn errno_loc() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__error() }
}

/// The nice value of a process (None: gone or unreadable).
#[cfg(unix)]
pub fn nice_of(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    // getpriority can return -1 legitimately: errno tells them apart
    // SAFETY: errno_loc points at this thread's errno.
    unsafe { *errno_loc() = 0 };
    // SAFETY: getpriority has no memory arguments.
    let v = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };
    // SAFETY: as above.
    if v == -1 && unsafe { *errno_loc() } != 0 { None } else { Some(v) }
}

#[cfg(windows)]
fn filetime_to_ms(ft: u64) -> Option<i64> {
    // FILETIME: 100 ns ticks since 1601
    (ft > 0).then(|| (ft / 10_000) as i64 - 11_644_473_600_000).filter(|&v| v > 0)
}

#[cfg(target_os = "linux")]
fn linux_start_ms(boot_ms: i64, hz: u64, start_ticks: u64) -> Option<i64> {
    Some(boot_ms.saturating_add((start_ticks.saturating_mul(1000) / hz.max(1)).min(i64::MAX as u64) as i64)).filter(|&v| v > 0)
}

/// When the local process `pid` started, in Unix milliseconds: matches
/// `Row::start_ms` so a reused PID never passes for the displayed row
/// (None: gone, unreadable, or unknown).
pub fn start_of(pid: i32) -> Option<i64> {
    #[cfg(windows)]
    return filetime_to_ms(crate::win::procs::start_of(u32::try_from(pid).ok()?)?);
    #[cfg(target_os = "macos")]
    return kinfo(pid).map(|k| k.start_ms).filter(|&v| v > 0);
    #[cfg(target_os = "linux")]
    {
        static CLK: std::sync::OnceLock<Option<(i64, u64)>> = std::sync::OnceLock::new();
        let (boot_ms, hz) = (*CLK.get_or_init(|| {
            // SAFETY: sysconf has no memory arguments.
            let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            let hz = if hz > 0 { hz as u64 } else { 100 };
            let boot_ms = std::fs::read_to_string("/proc/stat").ok().and_then(|t| crate::collect::parse::parse_btime(&t))?.saturating_mul(1000);
            Some((boot_ms, hz))
        }))?;
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let st = parse_stat(&stat)?;
        linux_start_ms(boot_ms, hz, st.start)
    }
}

/// Do `a` to the local process `pid`; Ok holds a status line. pid 0 and 1
/// (and negative pids, which mean process groups) are refused.
pub fn act(pid: i32, a: PAction) -> Result<String, String> {
    if pid <= 1 {
        return Err(format!("refusing to act on pid {pid}"));
    }
    match a {
        PAction::Signal(sig, name) => {
            #[cfg(windows)]
            return match crate::win::procs::signal(pid as u32, sig) {
                Ok(()) => Ok(format!("{} pid {pid}", crate::win::procs::past_tense(name))),
                Err(e) => Err(format!("cannot {name} pid {pid}: {e}")),
            };
            // SAFETY: kill(2) to one user-confirmed local pid.
            #[cfg(unix)]
            let sent = unsafe { libc::kill(pid, sig) } == 0;
            #[cfg(unix)]
            let e = std::io::Error::last_os_error();
            #[cfg(unix)]
            if sent { Ok(format!("sent SIG{name} to pid {pid}")) } else { Err(format!("cannot SIG{name} pid {pid}: {e}")) }
        }
        #[cfg(windows)]
        PAction::Renice(d) => {
            use crate::win::procs::{priority_name, set_nice, step_nice};
            let Some(cur) = nice_of(pid) else { return Err(format!("cannot read the priority of pid {pid}: {}", std::io::Error::last_os_error())) };
            let new = step_nice(cur, d > 0);
            match set_nice(pid as u32, new) {
                Ok(()) => Ok(format!("pid {pid} priority {} -> {}", priority_name(cur), priority_name(new))),
                Err(e) => Err(format!("cannot change the priority of pid {pid}: {e}")),
            }
        }
        #[cfg(unix)]
        PAction::Renice(d) => {
            let Some(cur) = nice_of(pid) else { return Err(format!("cannot read nice of pid {pid}: {}", std::io::Error::last_os_error())) };
            let new = cur.saturating_add(d).clamp(-20, 19);
            // SAFETY: setpriority has no memory arguments.
            let done = unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, new) } == 0;
            if done {
                Ok(format!("pid {pid} nice {cur} -> {new}"))
            } else {
                let e = std::io::Error::last_os_error();
                let hint = if new < cur { " (lowering nice needs root)" } else { "" };
                Err(format!("cannot renice pid {pid}: {e}{hint}"))
            }
        }
    }
}

// ---------------------------------------------------------------- inspector

/// Details of one local process for the detail card, read on demand (only
/// while the card is open, every few seconds): what is too costly to read
/// for every process in a scan. Fields are None when the OS does not give
/// them or the process is not readable (another user's, without root).
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Inspect {
    pub nice: Option<i32>,
    /// open descriptors, and of them sockets, files (vnodes) and pipes
    pub fds: Option<usize>,
    pub sockets: usize,
    pub files: usize,
    pub pipes: usize,
    /// macOS: "Apple" or "Intel" (Rosetta 2 translated, or an Intel Mac)
    pub arch: Option<&'static str>,
    /// macOS: thread count from `PROC_PIDTASKINFO`
    pub threads: Option<u32>,
    /// macOS: package idle wakeups since start (ri_pkg_idle_wkups)
    pub idle_wakeups: Option<u64>,
    /// macOS: resident and footprint bytes
    pub resident: Option<u64>,
    pub footprint: Option<u64>,
    /// Linux /proc/<pid>/status: RssAnon (private), RssFile, RssShmem (shared), VmSwap
    pub anon: Option<u64>,
    pub file: Option<u64>,
    pub shmem: Option<u64>,
    pub swap: Option<u64>,
    /// Windows: private commit charge (`PagefileUsage`)
    pub commit: Option<u64>,
    /// Linux: voluntary / involuntary context switches
    pub ctx: Option<(u64, u64)>,
    /// macOS / Windows: total context switches (`PROC_PIDTASKINFO` / `SYSTEM_THREAD_INFORMATION.ContextSwitches`)
    pub csw: Option<u64>,
}

/// Fields of /proc/<pid>/status the inspector shows (kB values in bytes).
pub fn parse_status_detail(text: &str, out: &mut Inspect) {
    let mut vol = None;
    let mut inv = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let num = || v.trim().trim_end_matches("kB").trim().parse::<u64>().ok();
        match k {
            "Threads" => out.threads = num().map(|x| x.min(u32::MAX as u64) as u32),
            "RssAnon" => out.anon = num().map(|x| x.saturating_mul(1024)),
            "RssFile" => out.file = num().map(|x| x.saturating_mul(1024)),
            "RssShmem" => out.shmem = num().map(|x| x.saturating_mul(1024)),
            "VmSwap" => out.swap = num().map(|x| x.saturating_mul(1024)),
            "voluntary_ctxt_switches" => vol = num(),
            "nonvoluntary_ctxt_switches" => inv = num(),
            _ => {}
        }
    }
    if let (Some(a), Some(b)) = (vol, inv) {
        out.ctx = Some((a, b));
    }
}

/// Kind of a /proc/<pid>/fd link target: 0 socket, 1 file, 2 pipe, 3 other.
pub fn fd_kind(target: &[u8]) -> u8 {
    if target.starts_with(b"socket:") {
        0
    } else if target.starts_with(b"pipe:") {
        2
    } else if target.starts_with(b"/") {
        1
    } else {
        3
    }
}

/// Most descriptors counted per inspection (a process with more shows this many).
pub const INSPECT_MAX_FDS: usize = 8192;

#[cfg(unix)]
struct DirGuard(std::ptr::NonNull<libc::DIR>);

#[cfg(unix)]
impl Drop for DirGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from opendir and is closed once here.
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}

#[cfg(unix)]
/// Linux inspector reading `<root>/<pid>/…` (tests use a fake root).
/// Walks `fd/` with `opendir` + `readlinkat` into a 16-byte stack buffer so
/// inspecting a process with thousands of FDs does zero `PathBuf` allocations
/// and avoids repeated full-path VFS lookups.
pub fn inspect_linux_at(root: &str, pid: i32, out: &mut Inspect) {
    if let Ok(t) = std::fs::read_to_string(format!("{root}/{pid}/status")) {
        parse_status_detail(&t, out);
    }
    let Ok(fd_dir) = std::ffi::CString::new(format!("{root}/{pid}/fd")) else { return };
    // SAFETY: `fd_dir` is NUL-terminated.
    let Some(dir) = std::ptr::NonNull::new(unsafe { libc::opendir(fd_dir.as_ptr()) }).map(DirGuard) else { return };
    // SAFETY: `dir.0` is a live DIR*.
    let dfd = unsafe { libc::dirfd(dir.0.as_ptr()) };
    if dfd < 0 {
        return;
    }
    let mut n = 0;
    let mut link_buf = [0u8; 16];
    while n < INSPECT_MAX_FDS {
        // SAFETY: `dir.0` is a live DIR*; returned pointer is valid until next readdir/closedir.
        let ent = unsafe { libc::readdir(dir.0.as_ptr()) };
        if ent.is_null() {
            break;
        }
        // SAFETY: `d_name` is NUL-terminated inside dirent.
        let dname = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = dname.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        n += 1;
        // SAFETY: `dfd` is an open directory fd, `dname` is NUL-terminated, `link_buf` is valid for its len.
        let r = unsafe { libc::readlinkat(dfd, dname.as_ptr(), link_buf.as_mut_ptr().cast(), link_buf.len()) };
        if r <= 0 {
            continue;
        }
        match fd_kind(&link_buf[..r as usize]) {
            0 => out.sockets += 1,
            1 => out.files += 1,
            2 => out.pipes += 1,
            _ => {}
        }
    }
    out.fds = Some(n);
}

/// Read the inspector fields of local process `pid`.
pub fn inspect(pid: i32) -> Inspect {
    let mut out = Inspect { nice: nice_of(pid), ..Default::default() };
    #[cfg(target_os = "linux")]
    inspect_linux_at("/proc", pid, &mut out);
    #[cfg(target_os = "macos")]
    inspect_mac_with_helper(pid, &mut out);
    #[cfg(windows)]
    {
        if let Some(info) = crate::win::procs::find_pid(pid as u32) {
            out.fds = Some(info.handles as usize);
            out.resident = Some(info.working_set);
            out.anon = Some(info.private_ws);
            out.commit = Some(info.pagefile);
            out.csw = Some(info.ctx_switches);
        }
        out.arch = crate::win::procs::arch_of(pid as u32);
    }
    out
}

/// kinfo_proc (macOS) is 648 bytes; kp_proc.p_flag is at 32 and p_pid at
/// 40 (extern_proc: a 16-byte union, two pointers, p_flag, p_stat, p_pid).
#[cfg(target_os = "macos")]
const KINFO_SIZE: usize = 648;
#[cfg(target_os = "macos")]
const P_TRANSLATED: i32 = 0x0002_0000;

/// What sysctl kern.proc.pid says of a process (macOS, any user's).
#[cfg(target_os = "macos")]
pub struct Kinfo {
    pub flag: i32,
    pub pid: i32,
    /// p_starttime, Unix ms
    pub start_ms: i64,
    pub pgid: i32,
    /// the controlling terminal's foreground group, if any
    pub tpgid: Option<i32>,
}

/// kinfo_proc of any user's process: p_starttime (timeval) at 0, p_flag at
/// 32, p_pid at 40, kp_eproc.e_pgid at 564 and e_tpgid at 576 (arm64 and
/// x86_64 alike).
#[cfg(target_os = "macos")]
pub fn kinfo(pid: i32) -> Option<Kinfo> {
    let mut buf = [0u8; KINFO_SIZE];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    // SAFETY: buf holds len bytes; mib has 4 entries.
    let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 4, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) };
    if rc != 0 || len < KINFO_SIZE {
        return None;
    }
    let rd = |o: usize| i32::from_ne_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
    let sec = i64::from_ne_bytes(buf[0..8].try_into().unwrap_or_default());
    Some(Kinfo {
        flag: rd(32),
        pid: rd(40),
        start_ms: sec.saturating_mul(1000).saturating_add(i64::from(rd(8)) / 1000),
        pgid: rd(564),
        tpgid: Some(rd(576)).filter(|&g| g > 0),
    })
}

/// (p_flag, p_pid) of any user's process, from sysctl kern.proc.pid.
#[cfg(target_os = "macos")]
pub fn kinfo_flag(pid: i32) -> Option<(i32, i32)> {
    kinfo(pid).map(|k| (k.flag, k.pid))
}

#[cfg(target_os = "macos")]
fn inspect_mac(pid: i32, out: &mut Inspect) {
    use crate::collect::darwin as d;
    if let Some((flag, p)) = kinfo_flag(pid)
        && p == pid
    {
        out.arch = Some(if flag & P_TRANSLATED != 0 || cfg!(target_arch = "x86_64") { "Intel" } else { "Apple" });
    }
    // SAFETY: RusageV6 is plain old data.
    let mut ri: d::RusageV6 = unsafe { std::mem::zeroed() };
    // SAFETY: ri is larger than rusage_info_v4.
    if unsafe { d::proc_pid_rusage(pid, 4, &mut ri) } == 0 {
        out.idle_wakeups = Some(ri.f[2]);
        out.resident = Some(ri.f[6]);
        out.footprint = Some(ri.f[7]);
    }
    if let Some((threads, csw)) = d::read_task_info(pid) {
        out.threads = Some(threads);
        out.csw = Some(csw);
    }
    // PROC_PIDLISTFDS: an array of proc_fdinfo { int32 fd; uint32 type }
    let mut cap = 1024usize;
    let mut fds = vec![0u32; cap * 2];
    loop {
        let bytes = (cap * 8) as i32;
        // SAFETY: fds holds `bytes` bytes.
        let n = unsafe { d::proc_pidinfo(pid, 1, 0, fds.as_mut_ptr() as *mut libc::c_void, bytes) };
        if n <= 0 {
            return;
        }
        let cnt = n as usize / 8;
        if cnt >= cap && cap < INSPECT_MAX_FDS {
            cap = (cap * 4).min(INSPECT_MAX_FDS);
            fds.resize(cap * 2, 0);
            continue;
        }
        for i in 0..cnt {
            match fds[2 * i + 1] {
                1 => out.files += 1,   // PROX_FDTYPE_VNODE
                2 => out.sockets += 1, // PROX_FDTYPE_SOCKET
                6 => out.pipes += 1,   // PROX_FDTYPE_PIPE
                _ => {}
            }
        }
        out.fds = Some(cnt);
        return;
    }
}

/// Fill missing macOS `Inspect` fields via the optional root `macos-helper`
/// (`I <pid>`) when unprivileged `proc_pid_rusage`/`proc_pidinfo` hit `EPERM`.
#[cfg(target_os = "macos")]
fn inspect_mac_with_helper(pid: i32, out: &mut Inspect) {
    inspect_mac(pid, out);
    if out.footprint.is_none()
        && out.threads.is_none()
        && out.fds.is_none()
        && let Some(h) = crate::macos_helper::inspect_pid(pid)
    {
        out.idle_wakeups = out.idle_wakeups.or(h.idle_wakeups);
        out.resident = out.resident.or(h.resident);
        out.footprint = out.footprint.or(h.footprint);
        out.threads = out.threads.or(h.threads);
        out.csw = out.csw.or(h.csw);
        if out.fds.is_none()
            && let Some(n) = h.fds
        {
            out.fds = Some(n);
            out.files = h.files;
            out.sockets = h.sockets;
            out.pipes = h.pipes;
        }
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn open_at_parts(dirfd: i32, pid: &[u8], suffix: &[u8]) -> Option<OwnedFd> {
    let total = pid.len() + suffix.len();
    if total >= 48 || pid.contains(&0) || suffix.contains(&0) {
        return None;
    }
    let mut path = [0u8; 48];
    path[..pid.len()].copy_from_slice(pid);
    path[pid.len()..total].copy_from_slice(suffix);
    // path[total] is already 0 (NUL terminator)
    // SAFETY: path is NUL-terminated; dirfd is an open directory or the call
    // fails; a returned fd is new and owned by nothing else.
    unsafe {
        let fd = libc::openat(dirfd, path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC);
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn read_at_parts(dirfd: i32, pid: &[u8], suffix: &[u8], buf: &mut [u8]) -> Option<usize> {
    pread_all(open_at_parts(dirfd, pid, suffix)?.as_fd(), buf)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn fmt_pid_bytes(buf: &mut [u8; 12], pid: i32) -> &[u8] {
    let mut v = pid.max(0) as u32;
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    &buf[i..]
}

/// "/proc/<pid><suffix>", NUL-terminated in `buf` (for readers that keep
/// no /proc directory fd).
#[cfg(target_os = "linux")]
pub(crate) fn proc_path(buf: &mut [u8; 48], pid: i32, suffix: &[u8]) -> *const libc::c_char {
    let mut pb = [0u8; 12];
    let p = fmt_pid_bytes(&mut pb, pid);
    let n = 6 + p.len();
    buf[..6].copy_from_slice(b"/proc/");
    buf[6..n].copy_from_slice(p);
    buf[n..n + suffix.len()].copy_from_slice(suffix);
    buf[n + suffix.len()] = 0;
    buf.as_ptr().cast()
}

/// Read "/proc/<pid><suffix>" into `buf` with one pread; None when it
/// cannot be opened or read, or is empty.
#[cfg(target_os = "linux")]
pub(crate) fn read_proc(pid: i32, suffix: &[u8], buf: &mut [u8]) -> Option<usize> {
    let mut path = [0u8; 48];
    let p = proc_path(&mut path, pid, suffix);
    // SAFETY: p is NUL-terminated; a returned fd is new and owned by nothing else.
    let fd = unsafe {
        let fd = libc::open(p, libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return None;
        }
        OwnedFd::from_raw_fd(fd)
    };
    pread_all(fd.as_fd(), buf).filter(|&k| k > 0)
}

#[cfg(unix)]
/// Single-shot pread at offset 0 into `buf`; None on a read error.
/// Procfs seq_files (stat, io, status, cmdline) return their full contents
/// in one syscall when smaller than `buf.len()`, halving syscalls per scan.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn pread_all(fd: std::os::fd::BorrowedFd<'_>, buf: &mut [u8]) -> Option<usize> {
    loop {
        // SAFETY: buf is valid for writes of its length; fd is open.
        let r = unsafe { libc::pread(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        if r < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        return Some(r as usize);
    }
}

#[cfg(windows)]
fn run_capture(_prog: &str, _args: &[&str], _ms: u64) -> Option<Vec<u8>> {
    None
}

#[cfg(unix)]
/// Run a program (no shell, empty environment) and collect its stdout,
/// waiting at most `ms`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn run_capture(prog: &str, args: &[&str], ms: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(prog).args(args).env_clear().stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped()).spawn().ok()?;
    let mut so = child.stdout.take()?;
    let deadline = sys::mono_ns() + ms * 1_000_000;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let now = sys::mono_ns();
        if now >= deadline {
            break;
        }
        let mut pfd = [crate::sys::pollfd(so.as_raw_fd(), crate::sys::POLLIN)];
        if crate::sys::poll(&mut pfd, ((deadline - now) / 1_000_000 + 1) as i32) <= 0 {
            break;
        }
        match so.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
        if out.len() > 4 << 20 {
            break;
        }
    }
    drop(so);
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    Some(out)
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
                cgroup: Some("docker:a1b2c3d4e5f6".into()),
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
        let list =
            [(1, "init", 9.0), (7, "Äpfel", 1.0), (70, "x", 2.0)].map(|(pid, name, cpu)| Proc { pid, name: name.into(), cpu: Some(cpu), ..Default::default() });
        assert_eq!(top_named(&list, Key::Cpu, 9, "äP"), (vec![1], 1));
        assert_eq!(top_named(&list, Key::Cpu, 1, "7"), (vec![2], 2));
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
        let root = std::env::temp_dir().join(format!("bedside-fakeproc-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        fake_proc(&root, 100, 1000, 250, 0);
        fake_write(&root, "stat", "cpu 1 2 3\nbtime 1700000000\n");
        let mut s = Scanner::new_at(root.to_str().unwrap());
        s.scan(1_000_000_000, None);
        let mut b = String::new();
        s.write(&mut b, Opts { key: Key::Cpu, n: 5, args: false });
        let p = bedside_proto::procs::parse(b.as_bytes()).unwrap();
        let r = &p.processes[0];
        // SAFETY: sysconf has no memory arguments.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
        assert_eq!(r.start, Some(std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_700_000_000_000 + 250_000 / hz)));
        assert_eq!((r.pgid, r.tpgid), (Some(1), None));
        drop(s);
        let _ = std::fs::remove_dir_all(&root);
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

        fn slow() -> Option<String> {
            std::thread::sleep(std::time::Duration::from_millis(300));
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
        let until = t0 + 20_000_000_000;
        while seen(&p) == 0 && sys::mono_ns() < until {
            p.want(sys::mono_ns(), slow);
            std::thread::sleep(std::time::Duration::from_millis(10));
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
        let root = std::env::temp_dir().join(format!("bedside-fakeproc-huge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let stat = |pid: i32, ticks: u64| {
            fake_write(&root.join(pid.to_string()), "stat", &format!("{pid} (x) S 1 1 1 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 7 100 {} 0\n", u64::MAX));
        };
        for pid in [10, 11, 12] {
            stat(pid, if pid == 12 { 1000 } else { 0 });
        }
        let mut s = Scanner::new_at(root.to_str().unwrap());
        s.hz = 1000;
        s.scan(1_000_000_000, Some(10.0));
        assert_eq!(s.list[0].mem, Some(u64::MAX));
        stat(10, u64::MAX);
        stat(11, u64::MAX);
        stat(12, 2000);
        s.scan(3_000_000_000, Some(10.0));
        let p = s.list.iter().find(|p| p.pid == 12).unwrap();
        assert_eq!((p.time_s, p.cpu), (Some(2.0), Some(50.0)));
        drop(s);
        std::fs::remove_dir_all(&root).unwrap();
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
        let d = std::env::temp_dir().join(format!("bedside-prevfd-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let open = |n: &str| -> Option<OwnedFd> {
            std::fs::write(d.join(n), n).unwrap();
            Some(std::fs::File::open(d.join(n)).unwrap().into())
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
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_fake_proc_fds_close_when_the_process_goes_or_the_scanner_drops() {
        let root = std::env::temp_dir().join(format!("bedside-fakeproc-fds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        fake_proc(&root, 100, 1000, 77, 0);
        fake_proc(&root, 200, 500, 88, 0);
        fake_write(&root, "uptime", "1 1\n"); // not a process
        let mut s = Scanner::new_at(root.to_str().unwrap());
        let ms = 1_000_000u64;
        s.scan(1000 * ms, None);
        assert_eq!(s.list.len(), 2);
        assert_eq!(s.open_fds, 4); // stat and io of each
        let (st100, io100, st200) = (fd_id(&s.prev[&100].stat_fd), fd_id(&s.prev[&100].io_fd), fd_id(&s.prev[&200].stat_fd));
        // kept fds are reused while the process lives
        fake_proc(&root, 100, 1100, 77, 4096);
        s.scan(3000 * ms, None);
        assert_eq!(s.open_fds, 4);
        assert_eq!(fd_id(&s.prev[&100].stat_fd), st100);
        assert_eq!(fd_id(&s.prev[&100].io_fd), io100);
        assert_eq!(s.list.iter().find(|p| p.pid == 100).unwrap().rd, Some(2048.0));
        // a process that is gone: its fds close after the next scan; rename
        // instead of unlinking so the inodes stay allocated until cleanup and
        // cannot be recycled by a parallel test before fd_is() checks them
        std::fs::rename(root.join("100"), root.join("gone-100")).unwrap();
        s.scan(5000 * ms, None);
        assert_eq!(s.list.len(), 1);
        assert_eq!(s.open_fds, 2);
        assert!(!sys::fd_is(st100.0, st100.1) && !sys::fd_is(io100.0, io100.1));
        assert!(sys::fd_is(st200.0, st200.1));
        drop(s);
        assert!(!sys::fd_is(st200.0, st200.1));
        std::fs::remove_dir_all(&root).unwrap();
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
        let root = std::env::temp_dir().join(format!("bedside-fakeproc-period-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        fake_proc(&root, 100, 1000, 77, 0);
        fake_proc(&root, 200, 500, 88, 0);
        // 1,148 idle processes: 1,150 in all
        for i in 0..1148 {
            fake_stat_only(&root, 1000 + i);
        }
        let mut s = Scanner::new_at(root.to_str().unwrap());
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
        fake_proc(&root, 100, 1200, 77, 8192);
        fake_proc(&root, 200, 700, 88, 0);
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
            std::fs::remove_dir_all(root.join((1000 + i).to_string())).unwrap();
        }
        s.scan(11000 * ms, Some(10.0));
        assert_eq!(s.list.len(), 950);
        assert_eq!(s.period_ns, PERIOD_LARGE_NS);
        // below 900: back to 2 s
        for i in 848..948 {
            std::fs::remove_dir_all(root.join((1000 + i).to_string())).unwrap();
        }
        s.scan(15000 * ms, Some(10.0));
        assert_eq!(s.list.len(), 850);
        assert_eq!(s.period_ns, PERIOD_SMALL_NS);
        // up to 1,050 (between): stays at 2 s
        for i in 848..1048 {
            fake_stat_only(&root, 1000 + i);
        }
        s.scan(17000 * ms, Some(10.0));
        assert_eq!(s.list.len(), 1050);
        assert_eq!(s.period_ns, PERIOD_SMALL_NS);
        // a pause keeps the period (it follows the host) but needs a new window
        s.reset();
        assert!(s.due(17001 * ms, 0));
        assert_eq!(s.period_now(), PERIOD_SMALL_NS);
        drop(s);
        std::fs::remove_dir_all(&root).unwrap();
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

    #[test]
    #[cfg(unix)]
    fn linux_inspector_counts_descriptors_from_a_fake_proc() {
        let root = crate::store::TmpDir::new("insp");
        let base = root.0.join("42");
        sys::mkdirp(base.join("fd")).unwrap();
        std::fs::write(base.join("status"), "RssAnon:\t 4 kB\nvoluntary_ctxt_switches:\t1\nnonvoluntary_ctxt_switches:\t2\n").unwrap();
        for (n, t) in [("0", "/dev/null"), ("1", "socket:[1]"), ("2", "socket:[2]"), ("3", "pipe:[3]"), ("4", "anon_inode:[x]")] {
            std::os::unix::fs::symlink(t, base.join("fd").join(n)).unwrap();
        }
        let mut d = Inspect::default();
        inspect_linux_at(root.0.to_str().unwrap(), 42, &mut d);
        assert_eq!((d.fds, d.sockets, d.files, d.pipes), (Some(5), 2, 1, 1));
        assert_eq!((d.anon, d.ctx), (Some(4096), Some((1, 2))));
        // a missing process: nothing
        let mut e = Inspect::default();
        inspect_linux_at(root.0.to_str().unwrap(), 43, &mut e);
        assert_eq!(e, Inspect::default());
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
                cgroup: None,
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
            let (_, pid) = kinfo_flag(me).unwrap();
            assert_eq!(pid, me, "kinfo_proc p_pid offset");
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
}
