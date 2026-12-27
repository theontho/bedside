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
//!   readable without root or capabilities: their sockets are listed with
//!   the uid but no process.
//! - macOS: libproc, in-process: `PROC_PIDLISTFDS` and
//!   `PROC_PIDFDSOCKETINFO` for each process. Other users' processes are
//!   not readable without root; with the root helper running
//!   (`bedside macos-helper`, its `S` query) every process is.
//! - Windows: `GetExtendedTcpTable` and `GetExtendedUdpTable` (iphlpapi),
//!   which give every socket's owning pid.
mod linux;

#[cfg(target_os = "linux")]
pub(crate) use linux::proc_fd_uid_filter;
#[cfg(target_os = "linux")]
use linux::{FastMap, FastSet};

#[cfg(any(target_os = "macos", windows, test))]
use bedside_proto::listening::Listener;
use bedside_proto::listening::{EnvStatus, Listening, Proto};
use std::net::IpAddr;
use std::rc::Rc;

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
    pub(super) proc_root: String,
    /// inode → (pid, fd) of each process holding it, from the last walk
    #[cfg(target_os = "linux")]
    pub(super) owners: FastMap<u64, Vec<(u32, u32)>>,
    /// inodes the last walk found no process for
    #[cfg(target_os = "linux")]
    pub(super) orphans: FastSet<u64>,
    /// pid → `/proc/<pid>/fd` `st_size` observed when that pid's fds were last scanned
    #[cfg(target_os = "linux")]
    pub(super) pid_fd_sizes: FastMap<u32, i64>,
    #[cfg(target_os = "linux")]
    pub(super) walked_ns: u64,
    /// processes whose descriptors the last walk could not read
    #[cfg(target_os = "linux")]
    pub(super) unreadable: u32,
    #[cfg(target_os = "macos")]
    helper: crate::macos_helper::Client,
    /// whole walks done (Linux; for tests)
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub walks: u64,
    /// incremental-only walks done (Linux; for tests)
    #[cfg(all(test, target_os = "linux"))]
    pub incremental_walks: u64,
    /// total per-PID fd directories scanned across walks (Linux; for tests)
    #[cfg(all(test, target_os = "linux"))]
    pub scanned_pids: u64,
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
            pid_fd_sizes: FastMap::default(),
            #[cfg(target_os = "linux")]
            walked_ns: 0,
            #[cfg(target_os = "linux")]
            unreadable: 0,
            #[cfg(target_os = "macos")]
            helper: crate::macos_helper::Client::default_path(),
            walks: 0,
            #[cfg(all(test, target_os = "linux"))]
            incremental_walks: 0,
            #[cfg(all(test, target_os = "linux"))]
            scanned_pids: 0,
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
pub(super) fn listing(unreadable: u32, source: &str) -> Listening {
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
pub(super) fn cut_args(s: &str) -> String {
    crate::sys::str_prefix(s, bedside_proto::listening::MAX_ARGS).to_string()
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
    use super::linux::{has_proc_fd_cap, parse_cap_eff, parse_hex_addr, parse_proc_net, socket_inode};
    use super::*;

    #[test]
    fn cap_eff_parsing_and_proc_fd_capabilities() {
        let status = "Name:\tbedside\nUid:\t1000\t1000\t1000\t1000\nCapInh:\t0000000000000000\nCapPrm:\t0000000000080004\nCapEff:\t0000000000080004\n";
        let eff = parse_cap_eff(status).unwrap();
        assert_eq!(eff, (1 << 19) | (1 << 2));
        assert!(has_proc_fd_cap(1 << 2), "CAP_DAC_READ_SEARCH");
        assert!(has_proc_fd_cap(1 << 19), "CAP_SYS_PTRACE");
        assert!(!has_proc_fd_cap(0));
        assert!(!has_proc_fd_cap(1 << 10), "unrelated cap");
        assert_eq!(parse_cap_eff("Name:\tbedside\n"), None);
    }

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

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_incremental_walk_resolves_new_socket_without_rescanning_unchanged_pids() {
        let dir = crate::store::TmpDir::new("lsn-inc");
        let root = dir.0.to_str().unwrap().to_string();
        std::fs::create_dir_all(format!("{root}/net")).unwrap();
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let row_80 = "   0: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 100 1 0\n";
        let row_8080 = "   1: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 200 1 0\n";
        std::fs::write(format!("{root}/net/tcp"), format!("{header}{row_80}")).unwrap();

        // PID 42 holds port 80; PID 99 is an unrelated process holding non-socket fds.
        std::fs::create_dir_all(format!("{root}/42/fd")).unwrap();
        std::os::unix::fs::symlink("socket:[100]", format!("{root}/42/fd/3")).unwrap();
        std::os::unix::fs::symlink("/dev/null", format!("{root}/42/fd/0")).unwrap();
        std::fs::write(format!("{root}/42/stat"), "42 (srv) S 1 42 42 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 100 0 0").unwrap();
        std::fs::create_dir_all(format!("{root}/99/fd")).unwrap();
        for fd in 0..8 {
            std::os::unix::fs::symlink("/dev/null", format!("{root}/99/fd/{fd}")).unwrap();
        }

        let mut c = Collector::new_at(&root);
        let l1 = c.collect(false).unwrap();
        assert_eq!(c.walks, 1);
        assert_eq!(c.incremental_walks, 0);
        assert_eq!(c.scanned_pids, 2);
        assert_eq!(l1.listeners.len(), 1);
        assert_eq!((l1.listeners[0].port, l1.listeners[0].pid), (80, Some(42)));

        // New PID 150 opens port 8080 (inode 200): incremental walk must scan ONLY PID 150.
        std::fs::create_dir_all(format!("{root}/150/fd")).unwrap();
        std::os::unix::fs::symlink("socket:[200]", format!("{root}/150/fd/3")).unwrap();
        std::fs::write(format!("{root}/150/stat"), "150 (api) S 1 150 150 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 100 0 0").unwrap();
        std::fs::write(format!("{root}/net/tcp"), format!("{header}{row_80}{row_8080}")).unwrap();

        let l2 = c.collect(false).unwrap();
        assert_eq!(c.walks, 1, "new socket in new PID must not trigger a full walk");
        assert_eq!(c.incremental_walks, 1);
        assert_eq!(c.scanned_pids, 3, "only new PID 150 should be scanned; unchanged PIDs 42 and 99 skipped");
        assert_eq!(l2.listeners.len(), 2);
        assert!(l2.listeners.iter().any(|r| r.port == 80 && r.pid == Some(42)));
        assert!(l2.listeners.iter().any(|r| r.port == 8080 && r.pid == Some(150) && r.name == "api"));

        // Closing port 8080 prunes stale owners without walking any PID.
        std::fs::write(format!("{root}/net/tcp"), format!("{header}{row_80}")).unwrap();
        let l3 = c.collect(false).unwrap();
        assert_eq!(c.walks, 1);
        assert_eq!(c.incremental_walks, 1);
        assert_eq!(c.scanned_pids, 3, "closing a socket must scan 0 PIDs");
        assert_eq!(l3.listeners.len(), 1);
        assert_eq!((l3.listeners[0].port, l3.listeners[0].pid), (80, Some(42)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_incremental_walk_keeps_high_fd_coholders() {
        let dir = crate::store::TmpDir::new("lsn-cohold");
        let root = dir.0.to_str().unwrap().to_string();
        std::fs::create_dir_all(format!("{root}/net")).unwrap();
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let row_80 = "   0: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 100 1 0\n";
        let row_443 = "   1: 00000000:01BB 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 443 1 0\n";
        std::fs::write(format!("{root}/net/tcp"), format!("{header}{row_80}")).unwrap();
        std::fs::create_dir_all(format!("{root}/42/fd")).unwrap();
        std::os::unix::fs::symlink("socket:[100]", format!("{root}/42/fd/3")).unwrap();
        std::fs::write(format!("{root}/42/stat"), "42 (srv) S 1 42 42 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 100 0 0").unwrap();

        let mut c = Collector::new_at(&root);
        let _ = c.collect(false).unwrap();

        // Two new co-holders share inode 443: small PID 200 (2 FDs) and high-FD PID 201 (300 FDs).
        std::fs::create_dir_all(format!("{root}/200/fd")).unwrap();
        std::os::unix::fs::symlink("socket:[443]", format!("{root}/200/fd/3")).unwrap();
        std::fs::write(format!("{root}/200/stat"), "200 (master) S 1 200 200 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 100 0 0").unwrap();

        std::fs::create_dir_all(format!("{root}/201/fd")).unwrap();
        for fd in 0..300 {
            std::os::unix::fs::symlink("/dev/null", format!("{root}/201/fd/{fd}")).unwrap();
        }
        std::os::unix::fs::symlink("socket:[443]", format!("{root}/201/fd/300")).unwrap();
        std::fs::write(format!("{root}/201/stat"), "201 (worker) S 200 200 200 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 100 0 0").unwrap();
        std::fs::write(format!("{root}/net/tcp"), format!("{header}{row_80}{row_443}")).unwrap();

        let l = c.collect(false).unwrap();
        let pids: Vec<Option<u32>> = l.listeners.iter().filter(|r| r.port == 443).map(|r| r.pid).collect();
        assert!(pids.contains(&Some(200)) && pids.contains(&Some(201)), "high-FD co-holder dropped: {pids:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_incremental_walk_falls_back_on_exact_count_fd_replacement() {
        let dir = crate::store::TmpDir::new("lsn-fallback");
        let root = dir.0.to_str().unwrap().to_string();
        std::fs::create_dir_all(format!("{root}/net")).unwrap();
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let row_80 = "   0: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 100 1 0\n";
        let row_9090 = "   1: 00000000:2382 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 300 1 0\n";
        std::fs::write(format!("{root}/net/tcp"), format!("{header}{row_80}")).unwrap();

        std::fs::create_dir_all(format!("{root}/42/fd")).unwrap();
        std::os::unix::fs::symlink("socket:[100]", format!("{root}/42/fd/3")).unwrap();
        std::fs::write(format!("{root}/42/stat"), "42 (srv) S 1 42 42 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 100 0 0").unwrap();
        std::fs::create_dir_all(format!("{root}/99/fd")).unwrap();
        std::os::unix::fs::symlink("/dev/null", format!("{root}/99/fd/0")).unwrap();
        std::os::unix::fs::symlink("/dev/null", format!("{root}/99/fd/1")).unwrap();
        std::fs::write(format!("{root}/99/stat"), "99 (worker) S 1 99 99 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 100 0 0").unwrap();

        let mut c = Collector::new_at(&root);
        let _ = c.collect(false).unwrap();
        assert_eq!(c.walks, 1);

        // Replace PID 99's fd/1 in-place (exact same FD count / st_size) with socket:[300].
        std::fs::remove_file(format!("{root}/99/fd/1")).unwrap();
        std::os::unix::fs::symlink("socket:[300]", format!("{root}/99/fd/1")).unwrap();
        std::fs::write(format!("{root}/net/tcp"), format!("{header}{row_80}{row_9090}")).unwrap();

        let l2 = c.collect(false).unwrap();
        assert_eq!(c.walks, 2, "unresolved exact-count replacement must fall back to unchanged PIDs");
        assert!(l2.listeners.iter().any(|r| r.port == 80 && r.pid == Some(42)));
        assert!(l2.listeners.iter().any(|r| r.port == 9090 && r.pid == Some(99) && r.name == "worker"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_live_incremental_walk_finds_newly_bound_and_closed_socket() {
        let mut c = Collector::new();
        let _ = c.collect(false).unwrap();
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        let me = std::process::id();
        let l = c.collect(false).unwrap();
        assert!(l.listeners.iter().any(|r| r.proto == Proto::Tcp && r.port == port && r.pid == Some(me)));
        drop(tcp);
        let l2 = c.collect(false).unwrap();
        assert!(!l2.listeners.iter().any(|r| r.proto == Proto::Tcp && r.port == port && r.pid == Some(me)));
    }
}
