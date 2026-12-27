//! The listening sockets of this host, for the `t` request
//! (docs/PROTOCOL.md, "Listening sockets"): every TCP socket in the listen
//! state and every unconnected UDP socket, with the process that holds it.
//! Read only when asked; nothing is spawned (no `lsof`, no `ss`).
//!
//! - Linux: `/proc/net/{tcp,tcp6,udp,udp6}` list the sockets with their
//!   owner's uid and inode; the process holding an inode is found by
//!   reading the `socket:[inode]` links in `/proc/<pid>/fd`. That walk is
//!   the costly part, so its result is kept: a later request only checks
//!   each kept link again, and walks every process only when a socket it
//!   has not seen appears, a kept link is gone, or the last walk is over
//!   60 s old (only a process that came to share a socket already known,
//!   by `fork`, waits for that). Other users' `fd` directories are not
//!   readable without root: their sockets are listed with the uid but no
//!   process.
//! - macOS: libproc, in-process: `PROC_PIDLISTFDS` and
//!   `PROC_PIDFDSOCKETINFO` for each process. Other users' processes are
//!   not readable without root; with the root helper running
//!   (`bedside macos-helper`, its `S` query) every process is.
//! - Windows: `GetExtendedTcpTable` and `GetExtendedUdpTable` (iphlpapi),
//!   which give every socket's owning pid.
#[cfg(target_os = "linux")]
use crate::sys::FastBuildHasher;
use bedside_proto::listening::{EnvStatus, Listener, Listening, Proto};
#[cfg(target_os = "linux")]
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::rc::Rc;

#[cfg(target_os = "linux")]
type FastMap<K, V> = HashMap<K, V, FastBuildHasher>;
#[cfg(target_os = "linux")]
type FastSet<T> = HashSet<T, FastBuildHasher>;

/// A socket as the OS lists it, before its process is looked up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sock {
    pub proto: Proto,
    pub addr: IpAddr,
    pub port: u16,
    pub uid: Option<u32>,
    /// Linux: the socket's inode; elsewhere 0
    pub inode: u64,
    /// macOS and Windows: the process holding it
    pub pid: Option<u32>,
}

/// How long a Linux walk of every process's descriptors stays good. A
/// walk costs ~0.1 s on a host with 5,000 processes; checking the kept
/// links is one readlink each. Sockets that appear, and holders that close theirs or
/// exit, walk at once; only a new holder of a known socket waits for this.
#[cfg(target_os = "linux")]
const WALK_TTL_NS: u64 = 60_000_000_000;

/// How long an answer to `t` is given again to the same question: reading
/// every socket takes tens of milliseconds, and a client may ask as fast as
/// it can write.
const ANSWER_TTL_NS: u64 = 1_000_000_000;

/// The last answer to `t`.
struct Answer {
    /// the question: command lines, the variables named, whether the client
    /// may have them. Another question never gets this answer.
    args: bool,
    names: Vec<String>,
    env_ok: bool,
    at_ns: u64,
    text: Result<Rc<String>, &'static str>,
}

/// The collector, kept by the daemon between requests.
pub struct Collector {
    last: Option<Answer>,
    /// times the sockets were read
    pub reads: u64,
    #[cfg(target_os = "linux")]
    proc_root: String,
    /// inode → (pid, fd) of each process holding it, from the last walk
    #[cfg(target_os = "linux")]
    owners: FastMap<u64, Vec<(u32, u32)>>,
    /// inodes the last walk found no process for
    #[cfg(target_os = "linux")]
    orphans: FastSet<u64>,
    #[cfg(target_os = "linux")]
    walked_ns: u64,
    /// processes whose descriptors the last walk could not read
    #[cfg(target_os = "linux")]
    unreadable: u32,
    #[cfg(target_os = "macos")]
    helper: crate::macos_helper::Client,
    /// walks done (Linux; for tests)
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub walks: u64,
    /// `<pid>/fd` directories opened (Linux; for tests)
    #[cfg(all(test, target_os = "linux"))]
    fd_dirs_opened: u64,
    /// Optional per-PID UID overrides for fake-`/proc` tests (Linux).
    #[cfg(all(test, target_os = "linux"))]
    test_pid_uids: FastMap<u32, u32>,
}

impl Default for Collector {
    fn default() -> Self {
        Collector::new()
    }
}

impl Collector {
    pub fn new() -> Collector {
        Collector {
            last: None,
            reads: 0,
            #[cfg(target_os = "linux")]
            proc_root: "/proc".into(),
            #[cfg(target_os = "linux")]
            owners: FastMap::default(),
            #[cfg(target_os = "linux")]
            orphans: FastSet::default(),
            #[cfg(target_os = "linux")]
            walked_ns: 0,
            #[cfg(target_os = "linux")]
            unreadable: 0,
            #[cfg(target_os = "macos")]
            helper: crate::macos_helper::Client::default_path(),
            walks: 0,
            #[cfg(all(test, target_os = "linux"))]
            fd_dirs_opened: 0,
            #[cfg(all(test, target_os = "linux"))]
            test_pid_uids: FastMap::default(),
        }
    }

    /// The listening sockets now, with command lines when `args`. Err when
    /// no socket table could be read at all.
    #[cfg(test)]
    pub fn collect(&mut self, args: bool) -> Result<Listening, String> {
        self.collect_with(args, &[])
    }

    /// The `T` answer for a client that gets command lines when `args` and
    /// the variables `names` when `env_ok`, or the error's `E` name; one
    /// made less than a second ago for the same question is given again.
    pub fn answer(&mut self, args: bool, names: &[String], env_ok: bool) -> Result<Rc<String>, &'static str> {
        let now = crate::sys::mono_ns();
        if let Some(a) = &self.last
            && now.saturating_sub(a.at_ns) < ANSWER_TTL_NS
            && (a.args, a.env_ok) == (args, env_ok)
            && a.names == names
        {
            return a.text.clone();
        }
        let text = match self.collect_with(args, if env_ok { names } else { &[] }) {
            Ok(mut l) => {
                if !names.is_empty() && !env_ok {
                    l.env = EnvStatus::Withheld;
                }
                fit(&mut l, bedside_proto::MAX_FRAME as usize - 1);
                let mut s = String::new();
                bedside_proto::listening::write(&mut s, &l);
                Ok(Rc::new(s))
            }
            Err(e) => {
                crate::elog!("listening sockets: {e}");
                Err("Sys")
            }
        };
        self.last = Some(Answer { args, names: names.to_vec(), env_ok, at_ns: crate::sys::mono_ns(), text: text.clone() });
        text
    }

    /// Let go of the last answer once it is too old to be given again.
    pub fn sweep(&mut self) {
        if self.last.as_ref().is_some_and(|a| crate::sys::mono_ns().saturating_sub(a.at_ns) >= ANSWER_TTL_NS) {
            self.last = None;
        }
    }

    /// Drop any kept `T` answer so the next request sees a fresh snapshot
    /// (called when the event stream reports a listener change).
    pub fn invalidate(&mut self) {
        self.last = None;
    }

    /// [`Collector::collect`], with the environment variables `env` of each
    /// process (none asked: `env` empty).
    pub fn collect_with(&mut self, args: bool, env: &[String]) -> Result<Listening, String> {
        // a kept answer is older than this look: a client told of a socket
        // by an event must find it when it asks
        self.last = None;
        self.reads += 1;
        let mut l = self.collect_os(args, env)?;
        if !env.is_empty() && l.env == EnvStatus::NotAsked {
            l.env = EnvStatus::Sent;
        }
        // a UDP socket not bound yet: nothing listens
        l.listeners.retain(|r| r.port != 0);
        // names and command lines may hold any byte: no terminal escapes
        for r in &mut l.listeners {
            r.name = crate::procs::no_controls(std::mem::take(&mut r.name), '?');
            if let Some(a) = r.args.take() {
                r.args = Some(crate::procs::no_controls(a, ' '));
            }
        }
        l.time = crate::sys::now();
        bedside_proto::listening::sort(&mut l.listeners);
        let max = bedside_proto::listening::MAX_ROWS;
        if l.listeners.len() > max {
            l.more = (l.listeners.len() - max) as u32;
            l.listeners.truncate(max);
        }
        Ok(l)
    }
}

/// Leave out the last rows of `l` (counted in `more`) until its `T` text
/// fits in `max` bytes: environment variables can make a list of
/// thousands of sockets larger than a frame.
fn fit(l: &mut Listening, max: usize) {
    let mut s = String::new();
    bedside_proto::listening::write_header(&mut s, l);
    // `more=` may come into the header: room for it
    let mut size = s.len() + 16;
    for (i, r) in l.listeners.iter().enumerate() {
        s.clear();
        bedside_proto::listening::write_row(&mut s, r);
        size += s.len();
        if size > max {
            l.more = l.more.saturating_add((l.listeners.len() - i) as u32);
            l.listeners.truncate(i);
            return;
        }
    }
}

/// An empty answer: complete unless some processes were `unreadable`.
fn listing(unreadable: u32, source: &str) -> Listening {
    let mut l = Listening::default();
    l.complete = unreadable == 0;
    l.unreadable = unreadable;
    l.source = source.into();
    l
}

/// The variables `names` of a process's environment block (`NAME=value`
/// entries, each ending in a NUL; an empty entry ends the block), in the
/// order of `names`; the first entry wins when a name repeats, as for
/// getenv. Values are cut to the protocol's limit on a character boundary.
#[cfg_attr(windows, allow(dead_code))]
pub fn pick_env(block: &[u8], names: &[String]) -> Vec<(String, String)> {
    let mut found: Vec<Option<&[u8]>> = vec![None; names.len()];
    for e in block.split(|&b| b == 0) {
        if e.is_empty() {
            break;
        }
        let Some(eq) = e.iter().position(|&b| b == b'=') else { continue };
        let (k, v) = (&e[..eq], &e[eq + 1..]);
        if let Some(i) = names.iter().position(|n| n.as_bytes() == k)
            && found[i].is_none()
        {
            found[i] = Some(v);
        }
    }
    let max = bedside_proto::listening::MAX_ENV_VALUE;
    names
        .iter()
        .zip(found)
        .filter_map(|(n, v)| {
            let v = v?;
            let v = String::from_utf8_lossy(crate::sys::utf8_prefix(v, max.min(v.len()))).into_owned();
            Some((n.clone(), crate::sys::str_prefix(&v, max).to_string()))
        })
        .collect()
}

/// `args` cut to the protocol's limit, on a character boundary.
fn cut_args(s: &str) -> String {
    crate::sys::str_prefix(s, bedside_proto::listening::MAX_ARGS).to_string()
}

// ---------------------------------------------------------------- Linux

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
fn parse_hex_addr(s: &[u8]) -> Option<(IpAddr, u16)> {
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
fn socket_inode(link: &[u8]) -> Option<u64> {
    let n = link.strip_prefix(b"socket:[")?.strip_suffix(b"]")?;
    std::str::from_utf8(n).ok()?.parse().ok()
}

#[cfg(target_os = "linux")]
enum UidFilter<'a> {
    All,
    Only(&'a FastSet<u32>),
    Except(&'a FastSet<u32>),
}

#[cfg(target_os = "linux")]
struct DirGuard(std::ptr::NonNull<libc::DIR>);

#[cfg(target_os = "linux")]
impl Drop for DirGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from opendir/fdopendir and is closed once here.
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}

#[cfg(target_os = "linux")]
fn parse_u32_bytes(b: &[u8]) -> Option<u32> {
    if b.is_empty() || b.len() > 10 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let v = b.iter().fold(0u64, |acc, &c| acc * 10 + u64::from(c - b'0'));
    u32::try_from(v).ok()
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

/// Read `<pid>/fd/<fd>` relative to an open `/proc` directory fd without
/// heap allocations.
#[cfg(target_os = "linux")]
fn readlink_pid_fd(proc_dfd: libc::c_int, pid: u32, fd: u32, buf: &mut [u8]) -> Option<&[u8]> {
    let mut pb = [0u8; 10];
    let mut fb = [0u8; 10];
    let p = fmt_u32_bytes(&mut pb, pid);
    let f = fmt_u32_bytes(&mut fb, fd);
    let mut rel = [0u8; 32];
    let mut pos = 0;
    rel[..p.len()].copy_from_slice(p);
    pos += p.len();
    rel[pos..pos + 4].copy_from_slice(b"/fd/");
    pos += 4;
    rel[pos..pos + f.len()].copy_from_slice(f);
    // rel[pos + f.len()] is already 0 (NUL terminator)
    // SAFETY: `proc_dfd` is an open directory fd, `rel` is NUL-terminated, `buf` holds `buf.len()` bytes.
    let n = unsafe { libc::readlinkat(proc_dfd, rel.as_ptr().cast(), buf.as_mut_ptr().cast(), buf.len()) };
    (n > 0).then(|| &buf[..n as usize])
}

#[cfg(target_os = "linux")]
impl Collector {
    /// A collector reading `root` instead of `/proc` (tests).
    #[cfg(test)]
    pub fn new_at(root: &str) -> Collector {
        Collector { proc_root: root.into(), ..Collector::new() }
    }

    fn collect_os(&mut self, args: bool, env: &[String]) -> Result<Listening, String> {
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
        let want: FastSet<u64> = socks.iter().map(|s| s.inode).filter(|&i| i != 0).collect();
        let stale = self.walked_ns == 0 || now.saturating_sub(self.walked_ns) >= WALK_TTL_NS;
        if stale {
            self.walk_full(&want);
            self.walked_ns = now;
        } else {
            self.prune_owners(&want);
            let missing: FastSet<u64> =
                socks.iter().map(|s| s.inode).filter(|&i| i != 0 && !self.owners.contains_key(&i) && !self.orphans.contains(&i)).collect();
            if !missing.is_empty() {
                self.walk_incremental(&socks, &missing);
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

    fn open_proc_dir(&self) -> Option<DirGuard> {
        let c = std::ffi::CString::new(self.proc_root.as_str()).ok()?;
        // SAFETY: `c` is NUL-terminated.
        std::ptr::NonNull::new(unsafe { libc::opendir(c.as_ptr()) }).map(DirGuard)
    }

    /// Drop closed sockets and verify kept `(pid, fd)` links in place instead
    /// of wiping the entire table on a single closed or replaced descriptor.
    fn prune_owners(&mut self, want: &FastSet<u64>) {
        self.owners.retain(|ino, _| want.contains(ino));
        self.orphans.retain(|ino| want.contains(ino));
        if self.owners.is_empty() {
            return;
        }
        let Some(dir) = self.open_proc_dir() else {
            self.owners.clear();
            return;
        };
        // SAFETY: `dir.0` is a live DIR*.
        let proc_dfd = unsafe { libc::dirfd(dir.0.as_ptr()) };
        if proc_dfd < 0 {
            self.owners.clear();
            return;
        }
        let mut buf = [0u8; 64];
        for (&ino, holders) in &mut self.owners {
            holders.retain(|&(pid, fd)| readlink_pid_fd(proc_dfd, pid, fd, &mut buf).and_then(socket_inode) == Some(ino));
        }
        self.owners.retain(|_, holders| !holders.is_empty());
    }

    /// Full walk of every process's descriptors for the inodes in `want`.
    fn walk_full(&mut self, want: &FastSet<u64>) {
        self.walks += 1;
        self.owners.clear();
        self.orphans.clear();
        self.unreadable = 0;
        self.scan_proc(want, UidFilter::All, true);
        self.orphans = want.iter().copied().filter(|i| !self.owners.contains_key(i)).collect();
    }

    /// Incremental walk for unresolved inodes: first scan only PIDs whose
    /// owner UID matches a missing socket's UID, then fall back to remaining
    /// PIDs if any inode is still unresolved (e.g. `setuid`-inherited FDs).
    fn walk_incremental(&mut self, socks: &[Sock], missing: &FastSet<u64>) {
        self.walks += 1;
        let mut missing_uids = FastSet::default();
        let mut all_have_uid = true;
        for s in socks {
            if missing.contains(&s.inode) {
                match s.uid {
                    Some(uid) => {
                        missing_uids.insert(uid);
                    }
                    None => {
                        all_have_uid = false;
                        break;
                    }
                }
            }
        }
        if all_have_uid && !missing_uids.is_empty() {
            self.scan_proc(missing, UidFilter::Only(&missing_uids), false);
            let still_missing: FastSet<u64> = missing.iter().copied().filter(|i| !self.owners.contains_key(i)).collect();
            if !still_missing.is_empty() {
                self.scan_proc(&still_missing, UidFilter::Except(&missing_uids), false);
            }
        } else {
            self.scan_proc(missing, UidFilter::All, false);
        }
        for &ino in missing {
            if !self.owners.contains_key(&ino) {
                self.orphans.insert(ino);
            }
        }
    }

    fn pid_uid(&self, proc_dfd: libc::c_int, pid: u32, dname: &std::ffi::CStr) -> Option<u32> {
        #[cfg(test)]
        if let Some(&uid) = self.test_pid_uids.get(&pid) {
            return Some(uid);
        }
        #[cfg(not(test))]
        let _ = pid;
        // SAFETY: `proc_dfd` is an open directory fd, `dname` is NUL-terminated, `st` is a valid out-pointer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::fstatat(proc_dfd, dname.as_ptr(), &mut st, 0) } == 0).then_some(st.st_uid)
    }

    /// Scan `/proc/<pid>/fd` using `openat` + `fdopendir` + `readlinkat`
    /// without per-PID or per-FD heap allocations.
    fn scan_proc(&mut self, want: &FastSet<u64>, uid_filter: UidFilter<'_>, count_unreadable: bool) {
        let Some(proc_dir) = self.open_proc_dir() else { return };
        // SAFETY: `proc_dir.0` is a live DIR*.
        let proc_dfd = unsafe { libc::dirfd(proc_dir.0.as_ptr()) };
        if proc_dfd < 0 {
            return;
        }
        let mut link_buf = [0u8; 64];
        let mut fd_path = [0u8; 16];
        loop {
            // SAFETY: `proc_dir.0` is a live DIR*; entry valid until next readdir/closedir.
            let ent = unsafe { libc::readdir(proc_dir.0.as_ptr()) };
            if ent.is_null() {
                break;
            }
            // SAFETY: `d_name` is NUL-terminated inside dirent.
            let dname = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let name_bytes = dname.to_bytes();
            let Some(pid) = parse_u32_bytes(name_bytes) else { continue };
            match uid_filter {
                UidFilter::All => {}
                UidFilter::Only(uids) => {
                    if !self.pid_uid(proc_dfd, pid, dname).is_some_and(|u| uids.contains(&u)) {
                        continue;
                    }
                }
                UidFilter::Except(uids) => {
                    if self.pid_uid(proc_dfd, pid, dname).is_none_or(|u| uids.contains(&u)) {
                        continue;
                    }
                }
            }
            fd_path[..name_bytes.len()].copy_from_slice(name_bytes);
            fd_path[name_bytes.len()..name_bytes.len() + 4].copy_from_slice(b"/fd\0");
            // SAFETY: `proc_dfd` is an open directory fd; `fd_path` is NUL-terminated.
            let dfd = unsafe { libc::openat(proc_dfd, fd_path.as_ptr().cast(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
            if dfd < 0 {
                if count_unreadable && matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EACCES | libc::EPERM)) {
                    self.unreadable += 1;
                }
                continue;
            }
            #[cfg(test)]
            {
                self.fd_dirs_opened += 1;
            }
            if want.is_empty() {
                // SAFETY: `dfd` is a fresh open fd not yet owned by a DIR*.
                unsafe { libc::close(dfd) };
                continue;
            }
            // SAFETY: `dfd` is a valid open directory fd; ownership transfers to DIR* on non-null return.
            let Some(fdd) = std::ptr::NonNull::new(unsafe { libc::fdopendir(dfd) }).map(DirGuard) else {
                // SAFETY: `fdopendir` failed, so we still own `dfd`.
                unsafe { libc::close(dfd) };
                continue;
            };
            loop {
                // SAFETY: `fdd.0` is a live DIR*; entry valid until next readdir/closedir.
                let fent = unsafe { libc::readdir(fdd.0.as_ptr()) };
                if fent.is_null() {
                    break;
                }
                // SAFETY: `d_name` is NUL-terminated inside dirent.
                let fname = unsafe { std::ffi::CStr::from_ptr((*fent).d_name.as_ptr()) };
                let Some(fd_num) = parse_u32_bytes(fname.to_bytes()) else { continue };
                // SAFETY: `dfd` stays open for the lifetime of `fdd`; `fname` is NUL-terminated.
                let n = unsafe { libc::readlinkat(dfd, fname.as_ptr(), link_buf.as_mut_ptr().cast(), link_buf.len()) };
                if n > 0
                    && let Some(ino) = socket_inode(&link_buf[..n as usize])
                    && want.contains(&ino)
                {
                    self.owners.entry(ino).or_default().push((pid, fd_num));
                }
            }
        }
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

// ---------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use crate::collect::darwin as d;

    unsafe extern "C" {
        fn proc_pidfdinfo(pid: libc::c_int, fd: libc::c_int, flavor: libc::c_int, buf: *mut libc::c_void, size: libc::c_int) -> libc::c_int;
    }

    const PROC_PIDLISTFDS: i32 = 1;
    const PROX_FDTYPE_SOCKET: u32 = 2;
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    /// sizeof(struct socket_fdinfo), and the offsets in it of what is read
    /// (xnu's bsd/sys/proc_info.h; the same on arm64 and x86_64)
    const SFI_SIZE: usize = 792;
    const SOI_PROTOCOL: usize = 24 + 156;
    const SOI_KIND: usize = 24 + 232;
    const SOI_PROTO: usize = 24 + 240;
    const INSI_FPORT: usize = SOI_PROTO;
    const INSI_LPORT: usize = SOI_PROTO + 4;
    const INSI_VFLAG: usize = SOI_PROTO + 24;
    const INSI_LADDR: usize = SOI_PROTO + 48;
    const TCPSI_STATE: usize = SOI_PROTO + 80;
    const SOCKINFO_IN: i32 = 1;
    const SOCKINFO_TCP: i32 = 2;
    const TSI_S_LISTEN: i32 = 1;
    const INI_IPV6: u8 = 2;

    fn i32_at(b: &[u8], at: usize) -> i32 {
        i32::from_ne_bytes(b[at..at + 4].try_into().unwrap_or_default())
    }

    /// A listening socket from a `socket_fdinfo`, if it is one.
    pub fn decode(b: &[u8], pid: u32) -> Option<Sock> {
        if b.len() < SFI_SIZE {
            return None;
        }
        let kind = i32_at(b, SOI_KIND);
        let proto = match kind {
            SOCKINFO_TCP if i32_at(b, TCPSI_STATE) == TSI_S_LISTEN => Proto::Tcp,
            SOCKINFO_IN if i32_at(b, SOI_PROTOCOL) == libc::IPPROTO_UDP && i32_at(b, INSI_FPORT) == 0 => Proto::Udp,
            _ => return None,
        };
        // ports are in network order in the low 16 bits
        let port = u16::from_be(i32_at(b, INSI_LPORT) as u16);
        let la: [u8; 16] = b[INSI_LADDR..INSI_LADDR + 16].try_into().ok()?;
        let addr = if b[INSI_VFLAG] & INI_IPV6 != 0 {
            IpAddr::from(la)
        } else {
            // struct in4in6_addr: 12 bytes of padding, then the address
            IpAddr::from(<[u8; 4]>::try_from(&la[12..16]).ok()?)
        };
        // the socket's own stat has no owner (uid 0): the process's is
        // looked up with its name
        Some(Sock { proto, addr, port, uid: None, inode: 0, pid: Some(pid) })
    }

    /// Every listening socket of the processes this one may look into, and
    /// the number it may not.
    pub fn scan(out: &mut Vec<Sock>) -> u32 {
        let mut pids = Vec::with_capacity(1024);
        let mut fds: Vec<u32> = vec![0; 2 * 256];
        let mut sfi = vec![0u8; SFI_SIZE];
        let mut unreadable = 0;
        for &pid in d::list_all_pids(&mut pids) {
            if pid <= 0 {
                continue;
            }
            let cnt = loop {
                let bytes = (fds.len() * 4) as i32;
                // SAFETY: fds holds `bytes` bytes.
                let n = unsafe { d::proc_pidinfo(pid, PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), bytes) };
                if n <= 0 {
                    break None;
                }
                if n >= bytes && fds.len() < 2 * 65536 {
                    fds.resize(fds.len() * 4, 0);
                    continue;
                }
                break Some(n as usize / 8);
            };
            let Some(cnt) = cnt else {
                // EPERM: another user's; ESRCH: gone meanwhile
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
                    unreadable += 1;
                }
                continue;
            };
            for i in 0..cnt {
                if fds[2 * i + 1] != PROX_FDTYPE_SOCKET {
                    continue;
                }
                let fd = fds[2 * i] as i32;
                // SAFETY: sfi holds SFI_SIZE bytes.
                let n = unsafe { proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, sfi.as_mut_ptr().cast(), SFI_SIZE as i32) };
                if n as usize == SFI_SIZE
                    && let Some(s) = decode(&sfi, pid as u32)
                {
                    out.push(s);
                }
            }
        }
        // a socket on several descriptors of one process: once
        out.sort_unstable_by_key(|a| (a.proto, a.port, a.addr, a.pid));
        out.dedup();
        unreadable
    }
}

#[cfg(target_os = "macos")]
pub use mac::scan as mac_scan;

#[cfg(target_os = "macos")]
impl Collector {
    fn collect_os(&mut self, args: bool, env: &[String]) -> Result<Listening, String> {
        // the root helper sees every process; without it, our own
        let mut socks = Vec::new();
        let (unreadable, source) = match self.helper.listening() {
            Some((s, u)) => {
                socks = s;
                (u, "helper")
            }
            None => (mac::scan(&mut socks), "libproc"),
        };
        let mut pids: Vec<i32> = socks.iter().filter_map(|s| s.pid).map(|p| p as i32).collect();
        pids.sort_unstable();
        pids.dedup();
        // pid → (uid, ppid, name, args)
        type Meta = (Option<u32>, Option<u32>, String, Option<String>);
        let mut meta: std::collections::HashMap<i32, Meta> = std::collections::HashMap::new();
        // the helper takes at most MAX_META_PIDS a query
        let from_helper = if source == "helper" {
            pids.chunks(crate::macos_helper::MAX_META_PIDS).map(|c| self.helper.meta(c, args)).collect::<Option<Vec<_>>>().map(|v| v.concat())
        } else {
            None
        };
        match from_helper {
            Some(rows) => {
                for r in rows {
                    let a = args.then(|| cut_args(&r.args)).filter(|a| !a.is_empty());
                    meta.insert(r.pid, (Some(r.uid), u32::try_from(r.ppid).ok(), r.name, a));
                }
            }
            None => {
                let mut buf = Vec::new();
                for &pid in &pids {
                    let m = crate::procs::mac_meta(pid, args.then_some(&mut buf));
                    let a = args.then(|| cut_args(&m.args)).filter(|a| !a.is_empty());
                    meta.insert(pid, (m.ids.map(|i| i.0), m.ids.map(|i| i.1 as u32), m.name, a));
                }
            }
        }
        // environments: the kernel gives an unprivileged process only its
        // own; the root helper (`E`) those of the daemon's user
        let mut envs = crate::macos_helper::Envs::new();
        if !env.is_empty() {
            if let Some(m) = self.helper.env(&pids, env) {
                envs = m;
            }
            let me = std::process::id() as i32;
            if pids.contains(&me)
                && !envs.contains_key(&me)
                && let Some(v) = crate::procs::mac_env(me, &mut Vec::new(), env)
            {
                envs.insert(me, v);
            }
        }
        let mut l = listing(unreadable, source);
        for s in socks {
            let mut r = Listener::new(s.proto, s.addr, s.port);
            r.uid = s.uid;
            r.pid = s.pid;
            if let Some((uid, ppid, name, a)) = s.pid.and_then(|p| meta.get(&(p as i32))) {
                r.uid = r.uid.or(*uid);
                r.ppid = *ppid;
                r.name = name.clone();
                r.args = a.clone();
            }
            r.env = s.pid.and_then(|p| envs.get(&(p as i32))).cloned();
            l.listeners.push(r);
        }
        Ok(l)
    }
}

/// The helper's `S` answer: one line per socket, `proto addr port pid uid`,
/// then `unreadable N`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn format_helper(out: &mut String, socks: &[Sock], unreadable: u32) {
    use std::fmt::Write as _;
    for s in socks {
        let _ = writeln!(out, "{}\t{}\t{}\t{}\t{}", s.proto.name(), s.addr, s.port, s.pid.unwrap_or(0), s.uid.map_or(-1, i64::from));
    }
    let _ = writeln!(out, "unreadable\t{unreadable}");
}

/// Parse the helper's `S` answer; None when it is not one (an error).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_helper(text: &str) -> Option<(Vec<Sock>, u32)> {
    let mut socks = Vec::new();
    let mut unreadable = None;
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        if let Some(n) = line.strip_prefix("unreadable\t") {
            unreadable = n.trim().parse().ok();
            continue;
        }
        let mut f = line.split('\t');
        let (Some(proto), Some(addr), Some(port), Some(pid), Some(uid)) = (
            f.next().and_then(Proto::from_name),
            f.next().and_then(|s| s.parse().ok()),
            f.next().and_then(|s| s.parse().ok()),
            f.next().and_then(|s| s.parse::<u32>().ok()),
            f.next().and_then(|s| s.parse::<i64>().ok()),
        ) else {
            continue;
        };
        socks.push(Sock { proto, addr, port, uid: u32::try_from(uid).ok(), inode: 0, pid: (pid > 0).then_some(pid) });
    }
    Some((socks, unreadable?))
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
impl Collector {
    fn collect_os(&mut self, args: bool, env: &[String]) -> Result<Listening, String> {
        let socks = crate::win::net::listening().map_err(|e| format!("GetExtendedTcpTable: {e}"))?;
        let mut procs: std::collections::HashMap<u32, Option<(u32, String)>> = std::collections::HashMap::with_capacity(socks.len());
        for s in &socks {
            if let Some(pid) = s.pid {
                procs.entry(pid).or_insert(None);
            }
        }
        if !procs.is_empty() {
            let mut buf = Vec::new();
            crate::win::procs::scan_raw(&mut buf, |w, name| {
                if let Some(slot) = procs.get_mut(&w.pid) {
                    *slot = Some((w.ppid, String::from_utf16_lossy(name)));
                }
                true
            });
        }
        let mut l = listing(0, "iphlpapi");
        let mut cmd_buf = Vec::new();
        let mut cmds: std::collections::HashMap<u32, Option<String>> = std::collections::HashMap::new();
        let mut envs: std::collections::HashMap<u32, Option<Vec<(String, String)>>> = std::collections::HashMap::new();
        for s in socks {
            let mut r = Listener::new(s.proto, s.addr, s.port);
            r.pid = s.pid;
            if let Some(pid) = s.pid {
                if let Some(Some((ppid, name))) = procs.get(&pid) {
                    r.ppid = Some(*ppid);
                    r.name = name.clone();
                }
                if args {
                    r.args = cmds.entry(pid).or_insert_with(|| crate::win::command_line(pid, &mut cmd_buf).map(|a| cut_args(&a))).clone();
                }
                if !env.is_empty() {
                    r.env = envs
                        .entry(pid)
                        .or_insert_with(|| {
                            let lines = crate::win::procs::env_of(pid, 8192)?;
                            let mut picked = Vec::new();
                            for want in env {
                                if let Some(val) = lines.iter().find_map(|line| {
                                    let (k, v) = line.split_once('=')?;
                                    k.eq_ignore_ascii_case(want).then_some(v)
                                }) {
                                    picked.push((want.clone(), crate::sys::str_prefix(val, bedside_proto::listening::MAX_ENV_VALUE).to_string()));
                                }
                            }
                            Some(picked)
                        })
                        .clone();
                }
            }
            l.listeners.push(r);
        }
        Ok(l)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_net_lines() {
        let tcp = b"  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1E61 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 123456 1 0000000000000000 100 0 0 10 0
   1: 0100007F:1E61 0100007F:D3C2 01 00000000:00000000 00:00000000 00000000  1000        0 99 1 0000000000000000 20 4 30 10 -1
   2: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 777 1 0000000000000000 100 0 0 10 0
";
        let mut v = Vec::new();
        parse_proc_net(tcp, Proto::Tcp, &mut v);
        assert_eq!(v.len(), 2, "the established one is left out");
        assert_eq!((v[0].addr, v[0].port, v[0].uid, v[0].inode), ("127.0.0.1".parse().unwrap(), 7777, Some(1000), 123456));
        assert_eq!((v[1].addr, v[1].port, v[1].uid, v[1].inode), ("0.0.0.0".parse().unwrap(), 22, Some(0), 777));
        // IPv6: four host-order words
        let tcp6 = b"  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:1E61 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000   501        0 42 1 0000000000000000 100 0 0 10 0
";
        let mut v = Vec::new();
        parse_proc_net(tcp6, Proto::Tcp, &mut v);
        if cfg!(target_endian = "little") {
            assert_eq!(v[0].addr, "::1".parse::<IpAddr>().unwrap());
        }
        assert_eq!((v[0].port, v[0].inode), (7777, 42));
        // UDP: unconnected only
        let udp = b"   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops
  1: 00000000:14E9 00000000:0000 07 00000000:00000000 00:00000000 00000000   101        0 555 2 0000000000000000 0
  2: 0100007F:A1B2 0100007F:0035 01 00000000:00000000 00:00000000 00000000  1000        0 556 2 0000000000000000 0
";
        let mut v = Vec::new();
        parse_proc_net(udp, Proto::Udp, &mut v);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].proto, v[0].port, v[0].inode), (Proto::Udp, 5353, 555));
        assert_eq!(socket_inode(b"socket:[555]"), Some(555));
        assert_eq!(socket_inode(b"pipe:[555]"), None);
        assert!(parse_hex_addr(b"0100007F").is_none());
    }

    #[test]
    fn helper_wire_round_trip() {
        let s = vec![
            Sock { proto: Proto::Tcp, addr: "::".parse().unwrap(), port: 22, uid: Some(0), inode: 0, pid: Some(1) },
            Sock { proto: Proto::Udp, addr: "127.0.0.1".parse().unwrap(), port: 53, uid: None, inode: 0, pid: None },
        ];
        let mut t = String::new();
        format_helper(&mut t, &s, 3);
        t.push('\n');
        assert_eq!(parse_helper(&t), Some((s, 3)));
        assert_eq!(parse_helper("err unknown\n\n"), None);
    }

    /// A list larger than a frame loses its last rows, counted in `more`.
    #[test]
    fn listening_answers_fit_in_a_frame() {
        let mut l = Listening::default();
        for port in 1..=100 {
            let mut r = Listener::new(Proto::Tcp, "127.0.0.1".parse().unwrap(), port);
            r.env = Some(vec![("A".into(), "x".repeat(1000))]);
            l.listeners.push(r);
        }
        let mut whole = String::new();
        bedside_proto::listening::write(&mut whole, &l);
        fit(&mut l, whole.len() + 100);
        assert_eq!((l.listeners.len(), l.more), (100, 0), "fits: untouched");
        fit(&mut l, whole.len() / 2);
        let mut s = String::new();
        bedside_proto::listening::write(&mut s, &l);
        assert!(s.len() <= whole.len() / 2 && l.listeners.len() >= 45, "{} rows, {} bytes", l.listeners.len(), s.len());
        assert_eq!(l.listeners.len() as u32 + l.more, 100);
    }

    #[test]
    fn picks_named_variables_from_an_environment_block() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let block = b"A=1\0B=x=y\0A=2\0NOEQ\0C=\0\0D=after the end\0";
        let got = pick_env(block, &names(&["C", "A", "B", "D", "Z"]));
        assert_eq!(got, [("C".into(), String::new()), ("A".into(), "1".into()), ("B".into(), "x=y".into())]);
        // long values cut on a character boundary; bytes that are not UTF-8 replaced
        let long = format!("L={}\0", "é".repeat(1000));
        let v = &pick_env(long.as_bytes(), &names(&["L"]))[0].1;
        assert!(v.len() <= bedside_proto::listening::MAX_ENV_VALUE && v.len() >= bedside_proto::listening::MAX_ENV_VALUE - 1 && v.chars().all(|c| c == 'é'));
        assert_eq!(pick_env(b"X=\xff\0", &names(&["X"]))[0].1, "\u{fffd}");
    }

    /// The daemon's own environment (Linux, macOS and Windows).
    #[test]
    fn own_listener_environment() {
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        let l = Collector::new().collect_with(false, &["PATH".to_string(), "BEDSIDE_NOT_SET_ANYWHERE".to_string()]).unwrap();
        let me = l.listeners.iter().find(|r| r.port == port && r.pid == Some(std::process::id())).unwrap();
        assert_eq!(l.env, EnvStatus::Sent);
        let env = me.env.as_ref().expect("own environment");
        assert_eq!(env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["PATH"]);
        // as it was at exec, at most MAX_ENV_VALUE bytes of it
        let path = std::env::var("PATH").unwrap_or_default();
        assert_eq!(env[0].1, crate::sys::str_prefix(&path, bedside_proto::listening::MAX_ENV_VALUE));
    }

    /// A socket this process listens on is found, with this process.
    #[test]
    fn finds_our_own_listener() {
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let uport = udp.local_addr().unwrap().port();
        let mut c = Collector::new();
        let l = c.collect(true).unwrap();
        let me = std::process::id();
        let find = |p: Proto, port: u16| l.listeners.iter().find(|r| r.proto == p && r.port == port && r.pid == Some(me));
        let r = find(Proto::Tcp, port).unwrap_or_else(|| panic!("tcp {port} not in {:?}", l.listeners));
        assert_eq!(r.addr, "127.0.0.1".parse::<IpAddr>().unwrap());
        assert!(!r.name.is_empty());
        assert!(r.args.is_some(), "args when asked");
        assert!(find(Proto::Udp, uport).is_some(), "udp {uport}");
        assert!(l.time > 0);
        let l = c.collect(false).unwrap();
        assert!(l.listeners.iter().all(|r| r.args.is_none()), "no args unless asked");
        // a closed one is gone
        drop(tcp);
        let l = c.collect(false).unwrap();
        assert!(!l.listeners.iter().any(|r| r.proto == Proto::Tcp && r.port == port && r.pid == Some(me)));
    }

    /// The same question within a second gets the same answer without
    /// another look; another question (a client that gets no command lines,
    /// other variables) never gets it, and neither does one after the
    /// daemon looked for its events.
    #[test]
    fn an_answer_is_kept_for_the_same_question_only() {
        let mut c = Collector::new();
        let path = ["PATH".to_string()];
        let a = c.answer(true, &[], true).unwrap();
        let t = crate::sys::mono_ns();
        let b = c.answer(true, &[], true).unwrap();
        if crate::sys::mono_ns() - t < ANSWER_TTL_NS / 2 {
            assert!(Rc::ptr_eq(&a, &b) && c.reads == 1, "{} reads", c.reads);
        }
        let n = c.reads;
        assert!(!Rc::ptr_eq(&a, &c.answer(false, &[], true).unwrap()));
        assert!(c.answer(false, &path, false).unwrap().contains("\nenv=withheld\n"));
        assert!(!c.answer(false, &path, true).unwrap().contains("\nenv=withheld\n"));
        assert_eq!(c.reads, n + 3);
        c.collect(false).unwrap();
        c.answer(false, &path, true).unwrap();
        assert_eq!(c.reads, n + 5, "asked again after the daemon looked");
        // an old answer is let go
        c.last.as_mut().unwrap().at_ns = 0;
        c.sweep();
        assert!(c.last.is_none());
    }

    /// Linux, on a made-up /proc: the walk finds the holder, a second
    /// request checks the kept link instead of walking, a link that
    /// changed walks again, and a socket nobody holds has no process.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_cache_on_a_fake_proc() {
        let dir = crate::store::TmpDir::new("lsn");
        let root = dir.0.to_str().unwrap().to_string();
        std::fs::create_dir_all(format!("{root}/net")).unwrap();
        std::fs::write(
            format!("{root}/net/tcp"),
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 100 1 0\n   1: 00000000:0051 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 101 1 0\n",
        )
        .unwrap();
        std::fs::create_dir_all(format!("{root}/42/fd")).unwrap();
        std::os::unix::fs::symlink("socket:[100]", format!("{root}/42/fd/3")).unwrap();
        std::os::unix::fs::symlink("/dev/null", format!("{root}/42/fd/0")).unwrap();
        std::fs::write(format!("{root}/42/stat"), "42 (srv) S 7 42 42 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 100 0 0").unwrap();
        std::fs::write(format!("{root}/42/cmdline"), "srv\0-p\080\0").unwrap();
        std::fs::write(format!("{root}/42/environ"), "HOME=/srv\0TERM_ID=t 1\0TERM_ID=second\0").unwrap();
        let mut c = Collector::new_at(&root);
        let names = ["TERM_ID".to_string(), "NOPE".to_string(), "HOME".to_string()];
        let l = c.collect_with(false, &names).unwrap();
        assert_eq!(l.env, EnvStatus::Sent);
        assert_eq!(l.listeners[0].env, Some(vec![("TERM_ID".into(), "t 1".into()), ("HOME".into(), "/srv".into())]));
        assert_eq!(l.listeners[1].env, None, "no process");
        c.walks = 0;
        let l = c.collect(true).unwrap();
        assert_eq!(c.walks, 0, "kept from the first request");
        c.walks = 1;
        assert_eq!(l.listeners.len(), 2);
        assert_eq!((l.env, l.listeners[0].env.as_ref()), (EnvStatus::NotAsked, None));
        let r = &l.listeners[0];
        assert_eq!((r.port, r.pid, r.ppid, r.uid, r.name.as_str(), r.args.as_deref()), (80, Some(42), Some(7), Some(1000), "srv", Some("srv -p 80")));
        let r = &l.listeners[1];
        assert_eq!((r.port, r.pid, r.uid), (81, None, Some(0)));
        // nothing changed: the kept link is checked, no walk
        c.collect(false).unwrap();
        assert_eq!(c.walks, 1);
        // the descriptor now holds another socket: walk again
        std::fs::remove_file(format!("{root}/42/fd/3")).unwrap();
        std::os::unix::fs::symlink("socket:[555]", format!("{root}/42/fd/3")).unwrap();
        let l = c.collect(false).unwrap();
        assert_eq!(c.walks, 2);
        assert!(l.listeners.iter().all(|r| r.pid.is_none()));
        // a missing /proc/net is an error
        assert!(Collector::new_at(&format!("{root}/nope")).collect(false).is_err());
    }

    /// Incremental walks filter by socket UID, fall back for cross-UID
    /// inherited descriptors, and prune individual dead `(pid, fd)` pairs
    /// without wiping healthy entries.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_incremental_walk_filters_by_uid_and_falls_back_for_cross_uid() {
        let dir = crate::store::TmpDir::new("lsn-uid");
        let root = dir.0.to_str().unwrap().to_string();
        std::fs::create_dir_all(format!("{root}/net")).unwrap();
        let write_tcp = |rows: &[(&str, u32, u64)]| {
            let mut s = String::from("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n");
            for (i, &(port_hex, uid, ino)) in rows.iter().enumerate() {
                s.push_str(&format!("   {i}: 00000000:{port_hex} 00000000:0000 0A 00000000:00000000 00:00000000 00000000 {uid:5} 0 {ino} 1 0\n"));
            }
            std::fs::write(format!("{root}/net/tcp"), s).unwrap();
        };
        let mk_proc = |pid: u32, name: &str| {
            std::fs::create_dir_all(format!("{root}/{pid}/fd")).unwrap();
            std::fs::write(format!("{root}/{pid}/stat"), format!("{pid} ({name}) S 1 {pid} {pid} 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 100 0 0")).unwrap();
        };
        mk_proc(10, "app1");
        mk_proc(20, "other_user");
        mk_proc(30, "app2");
        std::os::unix::fs::symlink("socket:[100]", format!("{root}/10/fd/3")).unwrap();
        for fd in 0..32 {
            std::os::unix::fs::symlink("/dev/null", format!("{root}/20/fd/{fd}")).unwrap();
        }
        write_tcp(&[("0050", 1000, 100)]);

        let mut c = Collector::new_at(&root);
        c.test_pid_uids.insert(10, 1000);
        c.test_pid_uids.insert(20, 2000);
        c.test_pid_uids.insert(30, 1000);

        // 1. Cold full walk inspects all 3 processes.
        let l = c.collect(false).unwrap();
        assert_eq!((c.walks, c.fd_dirs_opened), (1, 3));
        assert_eq!(l.listeners.len(), 1);
        assert_eq!(l.listeners[0].pid, Some(10));

        // 2. New socket owned by uid 1000: incremental walk scans ONLY uid 1000
        //    processes (pids 10 & 30) and skips pid 20 (uid 2000).
        std::os::unix::fs::symlink("socket:[200]", format!("{root}/30/fd/4")).unwrap();
        write_tcp(&[("0050", 1000, 100), ("0051", 1000, 200)]);
        c.fd_dirs_opened = 0;
        let l = c.collect(false).unwrap();
        assert_eq!(c.walks, 2);
        assert_eq!(c.fd_dirs_opened, 2, "uid 2000 process must be skipped");
        assert_eq!(l.listeners.iter().find(|r| r.port == 80).unwrap().pid, Some(10));
        assert_eq!(l.listeners.iter().find(|r| r.port == 81).unwrap().pid, Some(30));

        // 3. Cross-UID socket (uid 0 in /proc/net/tcp, held by pid 20 of uid 2000):
        //    UID-filtered pass misses it and fallback pass finds it on pid 20.
        std::os::unix::fs::symlink("socket:[300]", format!("{root}/20/fd/99")).unwrap();
        write_tcp(&[("0050", 1000, 100), ("0051", 1000, 200), ("0052", 0, 300)]);
        c.fd_dirs_opened = 0;
        let l = c.collect(false).unwrap();
        assert_eq!(c.walks, 3);
        assert_eq!(l.listeners.iter().find(|r| r.port == 82).unwrap().pid, Some(20));

        // 4. Shared socket where one holder closes its fd: dead (pid, fd) is
        //    pruned in place without triggering a walk.
        std::os::unix::fs::symlink("socket:[400]", format!("{root}/10/fd/5")).unwrap();
        std::os::unix::fs::symlink("socket:[400]", format!("{root}/30/fd/5")).unwrap();
        write_tcp(&[("0053", 1000, 400)]);
        let l = c.collect(false).unwrap();
        assert_eq!(l.listeners.len(), 2);
        std::fs::remove_file(format!("{root}/30/fd/5")).unwrap();
        let walks_before = c.walks;
        let l = c.collect(false).unwrap();
        assert_eq!(c.walks, walks_before, "pruning one dead holder must not trigger a walk");
        assert_eq!(l.listeners.len(), 1);
        assert_eq!(l.listeners[0].pid, Some(10));
    }
}
