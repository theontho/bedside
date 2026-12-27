//! Linux `/proc` listening-socket and socket-inode resolution.
use super::Sock;
#[cfg(target_os = "linux")]
use super::{Collector, cut_args, listing, pick_env};
#[cfg(target_os = "linux")]
use crate::sys::FastBuildHasher;
use bedside_proto::listening::Proto;
#[cfg(target_os = "linux")]
use bedside_proto::listening::{Listener, Listening};
#[cfg(target_os = "linux")]
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

#[cfg(target_os = "linux")]
pub(super) type FastMap<K, V> = HashMap<K, V, FastBuildHasher>;
#[cfg(target_os = "linux")]
pub(super) type FastSet<T> = HashSet<T, FastBuildHasher>;

/// How long a Linux walk of every process's descriptors stays good. A
/// walk costs ~0.1 s on a host with 5,000 processes; checking the kept
/// links is one readlink each. Sockets that appear, and holders that close
/// theirs or exit, resolve incrementally (scanning new or changed-`st_size`
/// PIDs first, prioritizing UID matches, falling back to remaining PIDs only
/// when an inode is still unresolved); only a new holder of an already-known
/// socket waits for this.
#[cfg(target_os = "linux")]
const WALK_TTL_NS: u64 = 60_000_000_000;

/// Parse the `CapEff:` hexadecimal mask from Linux `/proc/self/status`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn parse_cap_eff(status: &str) -> Option<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            return u64::from_str_radix(rest.trim(), 16).ok();
        }
    }
    None
}

/// True when `cap_eff` holds a Linux capability that allows inspecting other
/// users' `/proc/<pid>/fd` directories (`CAP_DAC_READ_SEARCH` or
/// `CAP_SYS_PTRACE`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn has_proc_fd_cap(cap_eff: u64) -> bool {
    const CAP_DAC_READ_SEARCH: u64 = 1 << 2;
    const CAP_SYS_PTRACE: u64 = 1 << 19;
    cap_eff & (CAP_DAC_READ_SEARCH | CAP_SYS_PTRACE) != 0
}

/// Effective UID filter for `/proc/<pid>/fd` shortcuts: returns `None` when
/// running as root, when the process holds `CAP_DAC_READ_SEARCH` or
/// `CAP_SYS_PTRACE`, or when `/proc/self/status` cannot be read (fail-open).
#[cfg(target_os = "linux")]
pub(crate) fn proc_fd_uid_filter() -> Option<u32> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        return None;
    }
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let cap_eff = parse_cap_eff(&status)?;
    if has_proc_fd_cap(cap_eff) {
        return None;
    }
    Some(uid)
}

/// Parse one of `/proc/net/{tcp,tcp6,udp,udp6}` into `out`: TCP sockets in
/// the listen state (0A), UDP sockets not connected (state 07 with no
/// remote port).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_proc_net(text: &[u8], proto: Proto, out: &mut Vec<Sock>) {
    for line in text.split(|&b| b == b'\n').skip(1) {
        let mut f = line.split(|&b| b == b' ').filter(|s| !s.is_empty());
        let (Some(_sl), Some(local), Some(remote), Some(st)) = (f.next(), f.next(), f.next(), f.next()) else { continue };
        let ok = match proto {
            Proto::Tcp => st == b"0A",
            _ => st == b"07" && remote.ends_with(b":0000"),
        };
        if !ok {
            continue;
        }
        // tx:rx, tr:when, retrnsmt, then uid, timeout, inode
        let mut f = f.skip(3);
        let uid = f.next().and_then(|s| std::str::from_utf8(s).ok()?.parse().ok());
        let inode = f.nth(1).and_then(|s| std::str::from_utf8(s).ok()?.parse().ok()).unwrap_or(0);
        let Some((addr, port)) = parse_hex_addr(local) else { continue };
        out.push(Sock { proto, addr, port, uid, inode, pid: None });
    }
}

/// `0100007F:1F90` (IPv4) or 32 hex digits and a port (IPv6): the kernel
/// prints each 32-bit word of the address in the host's byte order.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn parse_hex_addr(s: &[u8]) -> Option<(IpAddr, u16)> {
    let s = std::str::from_utf8(s).ok()?;
    let (a, p) = s.split_once(':')?;
    let port = u16::from_str_radix(p, 16).ok()?;
    let word = |i: usize| u32::from_str_radix(a.get(i * 8..i * 8 + 8)?, 16).ok().map(u32::to_ne_bytes);
    let addr = match a.len() {
        8 => IpAddr::from(word(0)?),
        32 => {
            let mut b = [0u8; 16];
            for i in 0..4 {
                b[i * 4..i * 4 + 4].copy_from_slice(&word(i)?);
            }
            IpAddr::from(b)
        }
        _ => return None,
    };
    Some((addr, port))
}

/// The inode in a descriptor's link text `socket:[12345]`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn socket_inode(link: &[u8]) -> Option<u64> {
    let n = link.strip_prefix(b"socket:[")?.strip_suffix(b"]")?;
    if n.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &b in n {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(v)
}

#[cfg(target_os = "linux")]
fn parse_u32_bytes(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(v)
}

#[cfg(target_os = "linux")]
fn fmt_u32_bytes(buf: &mut [u8; 10], mut v: u32) -> &[u8] {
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

#[cfg(target_os = "linux")]
fn proc_fd_dir_path(buf: &mut [u8; 48], pid: u32) -> *const libc::c_char {
    let mut pb = [0u8; 10];
    let p = fmt_u32_bytes(&mut pb, pid);
    let n = 6 + p.len();
    buf[..6].copy_from_slice(b"/proc/");
    buf[6..n].copy_from_slice(p);
    buf[n..n + 3].copy_from_slice(b"/fd");
    buf[n + 3] = 0;
    buf.as_ptr().cast()
}

#[cfg(target_os = "linux")]
fn readlink_proc_fd(pid: u32, fd: u32, buf: &mut [u8]) -> Option<&[u8]> {
    let mut path = [0u8; 48];
    let mut pb = [0u8; 10];
    let mut fb = [0u8; 10];
    let p = fmt_u32_bytes(&mut pb, pid);
    let f = fmt_u32_bytes(&mut fb, fd);
    let mut n = 6;
    path[..6].copy_from_slice(b"/proc/");
    path[n..n + p.len()].copy_from_slice(p);
    n += p.len();
    path[n..n + 4].copy_from_slice(b"/fd/");
    n += 4;
    path[n..n + f.len()].copy_from_slice(f);
    n += f.len();
    path[n] = 0;
    // SAFETY: path is NUL-terminated; buf holds buf.len() bytes.
    let k = unsafe { libc::readlink(path.as_ptr().cast(), buf.as_mut_ptr().cast(), buf.len()) };
    (k > 0).then(|| &buf[..k as usize])
}

#[cfg(target_os = "linux")]
struct DirGuard(std::ptr::NonNull<libc::DIR>);

#[cfg(target_os = "linux")]
impl Drop for DirGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from opendir and is closed once here.
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}

#[cfg(target_os = "linux")]
enum FdStat {
    Ok { size: i64, uid: u32 },
    PermissionDenied,
    Gone,
}

#[cfg(target_os = "linux")]
fn stat_fd_dir(proc_root: &str, pid: u32) -> FdStat {
    // SAFETY: zeroed stat is valid as an out-pointer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let r = if proc_root == "/proc" {
        let mut path = [0u8; 48];
        let p = proc_fd_dir_path(&mut path, pid);
        // SAFETY: p is NUL-terminated; st is a valid out-pointer.
        unsafe { libc::stat(p, &mut st) }
    } else {
        let Ok(c) = std::ffi::CString::new(format!("{proc_root}/{pid}/fd")) else {
            return FdStat::Gone;
        };
        // SAFETY: c is NUL-terminated; st is a valid out-pointer.
        unsafe { libc::stat(c.as_ptr(), &mut st) }
    };
    if r == 0 {
        FdStat::Ok { size: st.st_size, uid: st.st_uid }
    } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::EACCES) {
        FdStat::PermissionDenied
    } else {
        FdStat::Gone
    }
}

#[cfg(target_os = "linux")]
fn open_proc_dir(proc_root: &str) -> Option<crate::sys::ProcDir> {
    if proc_root == "/proc" {
        return crate::sys::ProcDir::open(c"/proc");
    }
    let c = std::ffi::CString::new(proc_root).ok()?;
    crate::sys::ProcDir::open(&c)
}

/// Scan `<proc_root>/<pid>/fd` for socket inodes in `want`, using `opendir` +
/// `readdir` + `readlinkat` with zero per-FD heap allocations.
///
/// Returns `Ok(())` on success, `Err(true)` on `EACCES` (permission denied),
/// or `Err(false)` if the process disappeared.
#[cfg(target_os = "linux")]
fn scan_pid_fds(proc_root: &str, pid: u32, want: &FastSet<u64>, owners: &mut FastMap<u64, Vec<(u32, u32)>>) -> Result<(), bool> {
    let dir = if proc_root == "/proc" {
        let mut path = [0u8; 48];
        let p = proc_fd_dir_path(&mut path, pid);
        // SAFETY: p is NUL-terminated.
        std::ptr::NonNull::new(unsafe { libc::opendir(p) })
    } else {
        let Ok(c) = std::ffi::CString::new(format!("{proc_root}/{pid}/fd")) else {
            return Err(false);
        };
        // SAFETY: c is NUL-terminated.
        std::ptr::NonNull::new(unsafe { libc::opendir(c.as_ptr()) })
    };
    let Some(dir) = dir.map(DirGuard) else {
        return Err(std::io::Error::last_os_error().raw_os_error() == Some(libc::EACCES));
    };
    if want.is_empty() {
        return Ok(());
    }
    // SAFETY: `dir.0` is a live DIR*.
    let dfd = unsafe { libc::dirfd(dir.0.as_ptr()) };
    if dfd < 0 {
        return Err(false);
    }
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `dir.0` is a live DIR*; entry valid until next readdir/closedir.
        let ent = unsafe { libc::readdir(dir.0.as_ptr()) };
        if ent.is_null() {
            break;
        }
        // SAFETY: `d_name` is NUL-terminated inside dirent.
        let dname = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        let Some(fd) = parse_u32_bytes(dname.to_bytes()) else { continue };
        // SAFETY: `dfd` is an open directory fd; `dname` is NUL-terminated; `buf` is writable.
        let n = unsafe { libc::readlinkat(dfd, dname.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0
            && let Some(ino) = socket_inode(&buf[..n as usize])
            && want.contains(&ino)
        {
            owners.entry(ino).or_default().push((pid, fd));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
impl Collector {
    /// A collector reading `root` instead of `/proc` (tests).
    #[cfg(test)]
    pub fn new_at(root: &str) -> Collector {
        Collector { proc_root: root.into(), ..Collector::new() }
    }

    pub(super) fn collect_os(&mut self, args: bool, env: &[String]) -> Result<Listening, String> {
        let mut socks = Vec::new();
        let mut read_any = false;
        for (file, proto) in [("tcp", Proto::Tcp), ("tcp6", Proto::Tcp), ("udp", Proto::Udp), ("udp6", Proto::Udp)] {
            if let Ok(t) = std::fs::read(format!("{}/net/{file}", self.proc_root)) {
                read_any = true;
                parse_proc_net(&t, proto, &mut socks);
            }
        }
        if !read_any {
            return Err(format!("cannot read {}/net/tcp", self.proc_root));
        }
        let now = crate::sys::mono_ns();
        let active: FastSet<u64> = socks.iter().map(|s| s.inode).filter(|&i| i != 0).collect();
        let stale = self.walked_ns == 0 || now.saturating_sub(self.walked_ns) >= WALK_TTL_NS;
        if stale {
            self.walk_full(&active);
            self.walked_ns = now;
        } else {
            self.owners.retain(|ino, _| active.contains(ino));
            self.orphans.retain(|ino| active.contains(ino));
            self.validate_owners(&active);
            let mut unresolved: FastSet<u64> = active.iter().copied().filter(|ino| !self.owners.contains_key(ino) && !self.orphans.contains(ino)).collect();
            if !unresolved.is_empty() {
                self.walk_incremental(&socks, &mut unresolved);
            }
        }
        let mut l = listing(self.unreadable, "procfs");
        let mut meta: FastMap<u32, Meta> = FastMap::default();
        for s in &socks {
            let holders = self.owners.get(&s.inode).map(Vec::as_slice).unwrap_or(&[]);
            if holders.is_empty() {
                let mut r = Listener::new(s.proto, s.addr, s.port);
                r.uid = s.uid;
                l.listeners.push(r);
                continue;
            }
            // a socket shared by several processes: one row each (a
            // process with it on several descriptors: one)
            let mut seen: Vec<u32> = Vec::with_capacity(holders.len());
            for &(pid, _) in holders {
                if seen.contains(&pid) {
                    continue;
                }
                seen.push(pid);
                let m = meta.entry(pid).or_insert_with(|| self.meta(pid, args, env)).clone();
                let mut r = Listener::new(s.proto, s.addr, s.port);
                r.uid = s.uid;
                r.pid = Some(pid);
                r.ppid = m.ppid;
                r.name = m.name;
                r.args = m.args;
                r.env = m.env;
                l.listeners.push(r);
            }
        }
        Ok(l)
    }

    /// Validate kept `(pid, fd)` links for active sockets, dropping any closed
    /// or replaced descriptor and invalidating its PID's cached `st_size` so
    /// incremental resolution re-scans that PID immediately.
    fn validate_owners(&mut self, active: &FastSet<u64>) {
        let mut buf = [0u8; 64];
        let is_proc = self.proc_root == "/proc";
        let proc_root = &self.proc_root;
        let pid_fd_sizes = &mut self.pid_fd_sizes;
        self.owners.retain(|&ino, holders| {
            if !active.contains(&ino) {
                return false;
            }
            holders.retain(|&(pid, fd)| {
                let link = if is_proc {
                    readlink_proc_fd(pid, fd, &mut buf)
                } else {
                    let p = format!("{proc_root}/{pid}/fd/{fd}");
                    readlink(&p, &mut buf)
                };
                let still_holds = link.and_then(socket_inode) == Some(ino);
                if !still_holds {
                    pid_fd_sizes.remove(&pid);
                }
                still_holds
            });
            !holders.is_empty()
        });
    }

    /// Walk every process's descriptors for the inodes in `want`.
    fn walk_full(&mut self, want: &FastSet<u64>) {
        self.walks += 1;
        self.owners.clear();
        self.orphans.clear();
        self.pid_fd_sizes.clear();
        self.unreadable = 0;
        let euid = (self.proc_root == "/proc").then(proc_fd_uid_filter).flatten();
        let Some(dir) = open_proc_dir(&self.proc_root) else { return };
        for ent in dir {
            let Ok(pid) = u32::try_from(ent.pid) else { continue };
            if pid == 0 {
                continue;
            }
            let st_size = match stat_fd_dir(&self.proc_root, pid) {
                FdStat::Ok { size, uid } => {
                    if let Some(me) = euid
                        && uid != me
                    {
                        self.unreadable += 1;
                        continue;
                    }
                    size
                }
                FdStat::PermissionDenied => {
                    self.unreadable += 1;
                    continue;
                }
                FdStat::Gone => continue,
            };
            #[cfg(test)]
            {
                self.scanned_pids += 1;
            }
            match scan_pid_fds(&self.proc_root, pid, want, &mut self.owners) {
                Ok(()) => {
                    self.pid_fd_sizes.insert(pid, st_size);
                }
                Err(true) => self.unreadable += 1,
                Err(false) => {}
            }
        }
        self.orphans = want.iter().copied().filter(|i| !self.owners.contains_key(i)).collect();
    }

    fn scan_pid_batch(&mut self, pids: &[(u32, i64, u32)], want: &FastSet<u64>, unreadable: &mut u32) {
        for &(pid, st_size, _) in pids {
            #[cfg(test)]
            {
                self.scanned_pids += 1;
            }
            match scan_pid_fds(&self.proc_root, pid, want, &mut self.owners) {
                Ok(()) => {
                    self.pid_fd_sizes.insert(pid, st_size);
                }
                Err(true) => {
                    *unreadable += 1;
                    self.pid_fd_sizes.remove(&pid);
                }
                Err(false) => {
                    self.pid_fd_sizes.remove(&pid);
                }
            }
        }
    }

    /// Resolve `unresolved` socket inodes incrementally without wiping kept
    /// owners or walking unchanged high-FD processes:
    /// 1. Stat `/proc/<pid>/fd` for every live process and partition into new /
    ///    changed-`st_size` PIDs vs unchanged-`st_size` PIDs (`st_size == 0` on
    ///    Linux < 6.2 always goes into `changed`).
    /// 2. Scan all UID-matching `changed` PIDs first (without dropping high-FD
    ///    co-holders), falling back to non-matching `changed` PIDs only when
    ///    any inode is still unowned (e.g. setuid-inherited sockets).
    /// 3. Fall back to `unchanged` PIDs (UID-matching first, then remaining)
    ///    only if any inode is still unresolved (e.g. exact-count FD
    ///    replacement).
    fn walk_incremental(&mut self, socks: &[Sock], unresolved: &mut FastSet<u64>) {
        let euid = (self.proc_root == "/proc").then(proc_fd_uid_filter).flatten();
        let Some(dir) = open_proc_dir(&self.proc_root) else {
            self.orphans.extend(unresolved.iter().copied());
            return;
        };
        let mut want_uids: FastSet<u32> = FastSet::default();
        let mut all_have_uid = true;
        for s in socks {
            if unresolved.contains(&s.inode) {
                match s.uid {
                    Some(uid) => {
                        want_uids.insert(uid);
                    }
                    None => all_have_uid = false,
                }
            }
        }
        let mut unreadable = 0u32;
        let mut live: FastSet<u32> = FastSet::default();
        let mut changed_match: Vec<(u32, i64, u32)> = Vec::new();
        let mut changed_other: Vec<(u32, i64, u32)> = Vec::new();
        let mut unchanged_match: Vec<(u32, i64, u32)> = Vec::new();
        let mut unchanged_other: Vec<(u32, i64, u32)> = Vec::new();
        for ent in dir {
            let Ok(pid) = u32::try_from(ent.pid) else { continue };
            if pid == 0 {
                continue;
            }
            let (st_size, uid) = match stat_fd_dir(&self.proc_root, pid) {
                FdStat::Ok { size, uid } => {
                    if let Some(me) = euid
                        && uid != me
                    {
                        unreadable += 1;
                        continue;
                    }
                    (size, uid)
                }
                FdStat::PermissionDenied => {
                    unreadable += 1;
                    continue;
                }
                FdStat::Gone => continue,
            };
            live.insert(pid);
            let uid_ok = !all_have_uid || want_uids.contains(&uid);
            if st_size > 0 && self.pid_fd_sizes.get(&pid).copied() == Some(st_size) {
                if uid_ok {
                    unchanged_match.push((pid, st_size, uid));
                } else {
                    unchanged_other.push((pid, st_size, uid));
                }
            } else if uid_ok {
                changed_match.push((pid, st_size, uid));
            } else {
                changed_other.push((pid, st_size, uid));
            }
        }
        // Drop exited PIDs while keeping the last actually-scanned st_size for
        // any live PID skipped below.
        self.pid_fd_sizes.retain(|pid, _| live.contains(pid));

        // Pass 1: new or changed-st_size PIDs (UID-matching first, then fallback).
        changed_match.sort_unstable_by_key(|&(_, sz, _)| sz);
        self.scan_pid_batch(&changed_match, unresolved, &mut unreadable);
        unresolved.retain(|ino| !self.owners.contains_key(ino));
        if !unresolved.is_empty() && !changed_other.is_empty() {
            changed_other.sort_unstable_by_key(|&(_, sz, _)| sz);
            self.scan_pid_batch(&changed_other, unresolved, &mut unreadable);
            unresolved.retain(|ino| !self.owners.contains_key(ino));
        }
        if unresolved.is_empty() {
            self.unreadable = unreadable;
            #[cfg(test)]
            {
                self.incremental_walks += 1;
            }
            return;
        }

        // Pass 2 (fallback): unchanged-st_size PIDs (UID-matching first, then remaining).
        self.walks += 1;
        unchanged_match.sort_unstable_by_key(|&(_, sz, _)| sz);
        self.scan_pid_batch(&unchanged_match, unresolved, &mut unreadable);
        unresolved.retain(|ino| !self.owners.contains_key(ino));
        if !unresolved.is_empty() && !unchanged_other.is_empty() {
            unchanged_other.sort_unstable_by_key(|&(_, sz, _)| sz);
            self.scan_pid_batch(&unchanged_other, unresolved, &mut unreadable);
            unresolved.retain(|ino| !self.owners.contains_key(ino));
        }
        for ino in unresolved.iter().copied() {
            if !self.owners.contains_key(&ino) {
                self.orphans.insert(ino);
            }
        }
        self.unreadable = unreadable;
    }

    /// A process's parent, name, (when `args`) command line and (when
    /// any are named) environment variables.
    fn meta(&self, pid: u32, args: bool, env: &[String]) -> Meta {
        let stat = std::fs::read(format!("{}/{pid}/stat", self.proc_root)).unwrap_or_default();
        let (ppid, name) = match crate::procs::parse_stat(&stat) {
            Some(f) => (u32::try_from(f.ppid).ok(), String::from_utf8_lossy(f.comm).into_owned()),
            None => (None, String::new()),
        };
        let a = args
            .then(|| std::fs::read(format!("{}/{pid}/cmdline", self.proc_root)).ok())
            .flatten()
            .map(|raw| crate::procs::cmdline(&raw, 4096))
            .map(|s| cut_args(&s));
        // another user's environ is not readable without root
        let env = (!env.is_empty()).then(|| read_environ(&format!("{}/{pid}/environ", self.proc_root))).flatten().map(|b| pick_env(&b, env));
        Meta { ppid, name, args: a, env }
    }
}

/// What a listener row says of its process (Linux).
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct Meta {
    ppid: Option<u32>,
    name: String,
    args: Option<String>,
    env: Option<Vec<(String, String)>>,
}

/// A process's environment block (at most 1 MiB of it; the kernel's
/// limit on arguments and environment together is about that much).
#[cfg(target_os = "linux")]
fn read_environ(path: &str) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut b = Vec::new();
    std::fs::File::open(path).ok()?.take(1 << 20).read_to_end(&mut b).ok()?;
    Some(b)
}

/// The target of the link at `path` into `buf`.
#[cfg(target_os = "linux")]
fn readlink<'a>(path: &str, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let c = std::ffi::CString::new(path).ok()?;
    // SAFETY: c is NUL-terminated; buf holds buf.len() bytes.
    let n = unsafe { libc::readlink(c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    (n > 0).then(|| &buf[..n as usize])
}
