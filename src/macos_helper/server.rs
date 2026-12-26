use super::*;
use crate::collect::darwin as d;
use crate::sys;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

// ------------------------------------------------------------ server

use std::sync::atomic::AtomicU64;

/// Idle shutdown timeout for the lazy `powermetrics` child (ns).
const PM_IDLE_NS: u64 = 60_000_000_000;
/// Maximum age of a cached `powermetrics` sample before returning empty (ns).
const PM_FRESH_NS: u64 = 15_000_000_000;

#[derive(Default)]
struct PowerRunner {
    cache: std::sync::Mutex<(u64, PowerInfo)>,
    last_req_ns: AtomicU64,
    running: AtomicBool,
    stop: AtomicBool,
}

struct HelperState {
    rusage: crate::rusage::RusageReader,
    pids: Vec<i32>,
    args_buf: Vec<u8>,
    wifi_last_ns: u64,
    /// the last `wdutil` reading, written by the thread that runs it
    wifi_cache: std::sync::Arc<std::sync::Mutex<WifiInfo>>,
    /// a `wdutil` run is in progress
    wifi_running: std::sync::Arc<AtomicBool>,
    /// lazy background `powermetrics` sampler for `R`
    power: std::sync::Arc<PowerRunner>,
    /// `E` is answered (`--allow-env`)
    env: bool,
}

impl Drop for HelperState {
    fn drop(&mut self) {
        self.power.stop.store(true, Ordering::Release);
    }
}

/// The effective, real and saved user of `pid`.
fn uids(pid: i32) -> Option<[u32; 3]> {
    let mut si = d::BsdShortInfo::default();
    let sz = std::mem::size_of::<d::BsdShortInfo>() as i32;
    // SAFETY: si is a proc_bsdshortinfo-sized buffer.
    let n = unsafe { d::proc_pidinfo(pid, 13, 0, (&mut si as *mut d::BsdShortInfo).cast(), sz) };
    (n == sz).then_some([si.uid, si.ruid, si.svuid])
}

/// Whether `peer` may read the environment of a process of these users:
/// all of them are the peer (a set-uid program run by another user, or
/// one that has put its privileges aside, is not only the peer's), or
/// the peer is root.
pub(super) fn env_allowed(uids: [u32; 3], peer: u32) -> bool {
    peer == 0 || uids == [peer; 3]
}

impl HelperState {
    fn new(env: bool) -> Self {
        HelperState {
            env,
            rusage: crate::rusage::RusageReader::new(),
            pids: Vec::with_capacity(1024),
            args_buf: Vec::new(),
            wifi_last_ns: 0,
            wifi_cache: Default::default(),
            wifi_running: Default::default(),
            power: Default::default(),
        }
    }

    /// Answer one request line from a client whose effective uid is
    /// `peer`.
    fn handle(&mut self, line: &str, peer: u32, out: &mut String) {
        out.clear();
        let line = line.trim_end_matches(['\r', '\n']);
        if line == "V" {
            let _ = write!(out, "ok {HELPER_VERSION}\n\n");
            return;
        }
        if line == "C" {
            let _ = write!(out, "{HELPER_CAPS}\n\n");
            return;
        }
        if line == "P" {
            self.handle_procs(out);
            out.push('\n');
            return;
        }
        if let Some(rest) = line.strip_prefix("M ") {
            self.handle_meta(rest, out);
            out.push('\n');
            return;
        }
        if let Some(rest) = line.strip_prefix("I ") {
            self.handle_inspect(rest, out);
            out.push('\n');
            return;
        }
        if let Some(rest) = line.strip_prefix("H ") {
            self.handle_threads(rest, out);
            out.push('\n');
            return;
        }
        if let Some(rest) = line.strip_prefix("EA ") {
            self.handle_env_all(rest, peer, out);
            out.push('\n');
            return;
        }
        if let Some(rest) = line.strip_prefix("E ") {
            self.handle_env(rest, peer, out);
            out.push('\n');
            return;
        }
        if line == "W" {
            self.handle_wifi(out);
            out.push('\n');
            return;
        }
        if line == "R" {
            self.handle_power(out);
            out.push('\n');
            return;
        }
        if line == "T" {
            if let Some(t) = d::read_tcp_stats() {
                format_tcp(out, &TcpInfo { estab: t.estab, retrans: t.retrans, active: t.active, passive: t.passive });
            }
            out.push('\n');
            return;
        }
        if line == "S" {
            let mut socks = Vec::new();
            let unreadable = crate::listening::mac_scan(&mut socks);
            crate::listening::format_helper(out, &socks, unreadable);
            out.push('\n');
            return;
        }
        out.push_str("err unknown\n\n");
    }

    fn handle_procs(&mut self, out: &mut String) {
        let mut pids = std::mem::take(&mut self.pids);
        // SAFETY: RusageV6 is plain old data.
        let mut ri: d::RusageV6 = unsafe { std::mem::zeroed() };
        let mut unreadable = 0usize;
        for &pid in d::list_all_pids(&mut pids) {
            if pid <= 0 {
                continue;
            }
            match self.rusage.proc_row(pid, &mut ri) {
                Some(mut r) => {
                    r.threads = d::read_task_info(pid).map_or(0, |(t, _)| t);
                    format_proc_row(out, &r);
                }
                None => unreadable += 1,
            }
        }
        self.pids = pids;
        let _ = writeln!(out, "unreadable\t{unreadable}");
    }

    fn handle_meta(&mut self, rest: &str, out: &mut String) {
        let (want_args, pids) = parse_meta_request(rest);
        for pid in pids {
            let m = crate::procs::mac_meta(pid, want_args.then_some(&mut self.args_buf));
            let Some((uid, ppid, state)) = m.ids else { continue };
            format_meta_row(out, &MetaRow { pid, uid, ppid, state, name: m.name, args: m.args, bundle: m.bundle });
        }
    }

    /// `I <pid>`: numeric detail-card counters for any process (`Enter` inspect).
    fn handle_inspect(&mut self, rest: &str, out: &mut String) {
        let Ok(pid) = rest.trim().parse::<i32>() else { return };
        if pid <= 0 {
            return;
        }
        let mut info = InspectInfo::default();
        // SAFETY: RusageV6 is plain old data.
        let mut ri: d::RusageV6 = unsafe { std::mem::zeroed() };
        // SAFETY: ri is larger than rusage_info_v4.
        if unsafe { d::proc_pid_rusage(pid, 4, &mut ri) } == 0 {
            info.idle_wakeups = Some(ri.f[2]);
            info.resident = Some(ri.f[6]);
            info.footprint = Some(ri.f[7]);
        }
        if let Some((threads, csw)) = d::read_task_info(pid) {
            info.threads = Some(threads);
            info.csw = Some(csw);
        }
        const MAX_FDS: usize = 65536;
        let mut cap = 1024usize;
        let mut fds = vec![0u32; cap * 2];
        loop {
            let bytes = (cap * 8) as i32;
            // SAFETY: fds holds `bytes` bytes.
            let n = unsafe { d::proc_pidinfo(pid, 1, 0, fds.as_mut_ptr().cast(), bytes) };
            if n <= 0 {
                break;
            }
            let cnt = n as usize / 8;
            if cnt >= cap && cap < MAX_FDS {
                cap = (cap * 4).min(MAX_FDS);
                fds.resize(cap * 2, 0);
                continue;
            }
            for i in 0..cnt {
                match fds[2 * i + 1] {
                    1 => info.files += 1,
                    2 => info.sockets += 1,
                    6 => info.pipes += 1,
                    _ => {}
                }
            }
            info.fds = Some(cnt);
            break;
        }
        format_inspect(out, &info);
    }

    /// `H <pid>`: thread list (`tid`, `state`, `cpu_ns`, `name`) for any process.
    fn handle_threads(&mut self, rest: &str, out: &mut String) {
        let Ok(pid) = rest.trim().parse::<i32>() else { return };
        if pid <= 0 {
            return;
        }
        const MAX_THREADS: usize = 8192;
        const THREAD_BY_ID: i32 = 15;
        const LIST_THREAD_IDS: i32 = 28;
        let mut ids = vec![0u64; MAX_THREADS];
        let sz = (ids.len() * 8) as i32;
        // SAFETY: ids is writable for `sz` bytes.
        let n = unsafe { d::proc_pidinfo(pid, LIST_THREAD_IDS, 0, ids.as_mut_ptr().cast(), sz) }.max(0) as usize / 8;
        for &id in &ids[..n.min(MAX_THREADS)] {
            let mut t = [0u8; 112];
            // SAFETY: t is a 112-byte proc_threadinfo buffer.
            if unsafe { d::proc_pidinfo(pid, THREAD_BY_ID, id, t.as_mut_ptr().cast(), t.len() as i32) } != t.len() as i32 {
                continue;
            }
            let ns = |at: usize| u64::from_ne_bytes(t[at..at + 8].try_into().unwrap_or_default());
            let state = match t[24] {
                1 => "running",
                2 => "stopped",
                3 => "waiting",
                4 => "blocked",
                5 => "halted",
                _ => "-",
            };
            let name = t[48..].split(|&b| b == 0).next().unwrap_or_default();
            format_thread_row(
                out,
                &ThreadRow { tid: id, state: state.into(), cpu_ns: ns(0).saturating_add(ns(8)), name: String::from_utf8_lossy(name).into_owned() },
            );
        }
    }

    /// `EA <pid>`: full environment of one process belonging to `peer`
    /// (strictly gated on `--allow-env` and before/after PID-reuse check).
    fn handle_env_all(&mut self, rest: &str, peer: u32, out: &mut String) {
        if !self.env {
            out.push_str("err environments are off (--allow-env)\n");
            return;
        }
        let Ok(pid) = rest.trim().parse::<i32>() else {
            out.push_str("err gone\n");
            return;
        };
        if pid <= 0 {
            out.push_str("err gone\n");
            return;
        }
        let who = |pid: i32| -> Option<([u32; 3], i64)> {
            let k = crate::procs::kinfo(pid).filter(|k| k.pid == pid)?;
            Some((uids(pid)?, k.start_ms))
        };
        let Some(before) = who(pid) else {
            out.push_str("err gone\n");
            return;
        };
        if !env_allowed(before.0, peer) {
            out.push_str("err not own\n");
            return;
        }
        let mut lines = match crate::procs::mac_env_all(pid, &mut self.args_buf) {
            Some(v) => v,
            None => {
                out.push_str("err gone\n");
                return;
            }
        };
        if who(pid) != Some(before) {
            out.push_str("err gone\n");
            return;
        }
        lines.sort();
        for entry in lines.into_iter().take(8192) {
            if out.len() + entry.len() + 2 > MAX_RESP - 4096 {
                break;
            }
            sanitize_field(out, &entry);
            out.push('\n');
        }
    }

    /// `E pids NAME...`: the named variables of each process the peer
    /// may see: its own user's (which the kernel no longer shows it
    /// unprivileged), every process's for root. Another user's
    /// environment can hold secrets that user's `ps` never showed, and
    /// the user's own are kept from its other programs by the system,
    /// so only a helper started with `--allow-env` answers.
    fn handle_env(&mut self, rest: &str, peer: u32, out: &mut String) {
        if !self.env {
            out.push_str("err environments are off (--allow-env)\n");
            return;
        }
        let (pids, names) = parse_env_request(rest);
        if names.is_empty() {
            return;
        }
        for pid in pids {
            // who owns which incarnation of the pid, before and after
            // the read: a pid reused (or a process that changed its
            // user) in between gets nothing
            let who = |pid: i32| -> Option<([u32; 3], i64)> {
                let k = crate::procs::kinfo(pid).filter(|k| k.pid == pid)?;
                Some((uids(pid)?, k.start_ms))
            };
            let Some(before) = who(pid) else { continue };
            if !env_allowed(before.0, peer) {
                continue;
            }
            let env = crate::procs::mac_env(pid, &mut self.args_buf, &names);
            if let Some(env) = env
                && who(pid) == Some(before)
            {
                format_env_row(out, pid, &env);
            }
        }
    }

    /// The last `wdutil` reading, at once: a stale one starts a run on a
    /// thread of its own (it takes half a second or more), so the
    /// requests of other clients (processes, metadata) never wait
    /// behind it. The first request after starting answers empty.
    fn handle_wifi(&mut self, out: &mut String) {
        let now = sys::mono_ns();
        if (self.wifi_last_ns == 0 || now.saturating_sub(self.wifi_last_ns) >= 10_000_000_000) && !self.wifi_running.swap(true, Ordering::AcqRel) {
            self.wifi_last_ns = now;
            let (cache, running) = (self.wifi_cache.clone(), self.wifi_running.clone());
            let spawned = std::thread::Builder::new().name("wdutil".into()).spawn(move || {
                let w = match run_wdutil(1500) {
                    Some(raw) => parse_wdutil_info(&String::from_utf8_lossy(&raw)),
                    None => WifiInfo::default(),
                };
                if let Ok(mut c) = cache.lock() {
                    *c = w;
                }
                running.store(false, Ordering::Release);
            });
            if spawned.is_err() {
                self.wifi_running.store(false, Ordering::Release);
            }
        }
        if let Ok(w) = self.wifi_cache.lock() {
            format_wifi(out, &w);
        }
    }

    /// Return the freshest cached `powermetrics` reading immediately.
    /// Spawns a single long-lived `/usr/bin/powermetrics` reader on first
    /// request when running as root; it exits automatically after 60 s
    /// without requests or when the helper stops.
    fn handle_power(&mut self, out: &mut String) {
        let now = sys::mono_ns();
        self.power.last_req_ns.store(now, Ordering::Relaxed);
        // SAFETY: geteuid cannot fail.
        if unsafe { libc::geteuid() } == 0 && !self.power.running.swap(true, Ordering::AcqRel) {
            let runner = self.power.clone();
            let spawned = std::thread::Builder::new().name("powermetrics".into()).spawn(move || {
                run_powermetrics(&runner);
                runner.running.store(false, Ordering::Release);
            });
            if spawned.is_err() {
                self.power.running.store(false, Ordering::Release);
            }
        }
        if let Ok(c) = self.power.cache.lock()
            && c.0 != 0
            && now.saturating_sub(c.0) <= PM_FRESH_NS
        {
            format_power(out, &c.1);
        }
    }
}

fn run_powermetrics(runner: &PowerRunner) {
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("/usr/bin/powermetrics")
        .args(["--samplers", "cpu_power,gpu_power,ane_power", "-b", "1", "-i", "4000"])
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
    else {
        return;
    };
    let Some(mut so) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let mut line_buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut cur = PowerInfo::default();
    loop {
        if runner.stop.load(Ordering::Acquire) {
            break;
        }
        let now = sys::mono_ns();
        let last_req = runner.last_req_ns.load(Ordering::Relaxed);
        if last_req != 0 && now.saturating_sub(last_req) > PM_IDLE_NS {
            break;
        }
        let mut pfd = libc::pollfd { fd: so.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let pr = unsafe { libc::poll(&mut pfd, 1, 500) };
        if pr < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if pr == 0 {
            continue;
        }
        match so.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                line_buf.extend_from_slice(&chunk[..n]);
                while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&line_buf[..nl]).into_owned();
                    line_buf.drain(..=nl);
                    let trimmed = line.trim();
                    if trimmed.starts_with("*** Sampled system activity") {
                        if !cur.is_empty()
                            && let Ok(mut c) = runner.cache.lock()
                        {
                            *c = (sys::mono_ns(), cur);
                        }
                        cur = PowerInfo::default();
                    } else if apply_powermetrics_line(&mut cur, trimmed)
                        && !cur.is_empty()
                        && let Ok(mut c) = runner.cache.lock()
                    {
                        *c = (sys::mono_ns(), cur);
                    }
                }
                if line_buf.len() > 64 * 1024 {
                    line_buf.clear();
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_wdutil(ms: u64) -> Option<Vec<u8>> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("/usr/bin/wdutil").arg("info").env_clear().stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped()).spawn().ok()?;
    let mut so = child.stdout.take()?;
    let deadline = sys::mono_ns() + ms * 1_000_000;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let now = sys::mono_ns();
        if now >= deadline {
            break;
        }
        let mut pfd = libc::pollfd { fd: so.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut pfd, 1, ((deadline - now) / 1_000_000 + 1) as libc::c_int) } <= 0 {
            break;
        }
        match so.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
        if out.len() > 256 * 1024 {
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    (!out.is_empty()).then_some(out)
}

/// The peer's effective uid when it may use the helper.
fn peer_allowed(fd: i32, allow_uid: Option<u32>, allow_gid: Option<u32>) -> Option<u32> {
    let mut euid: libc::uid_t = u32::MAX;
    let mut egid: libc::gid_t = u32::MAX;
    // SAFETY: valid out pointers.
    if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } != 0 {
        return None;
    }
    let ok = euid == 0
        || allow_uid == Some(euid)
        || allow_gid == Some(egid)
        // SAFETY: geteuid cannot fail.
        || (allow_uid.is_none() && allow_gid.is_none() && euid == unsafe { libc::geteuid() });
    ok.then_some(euid)
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    let cpath = std::ffi::CString::new(path.to_string_lossy().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad socket path"))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: cpath is NUL-terminated; st is a valid out-pointer.
    if unsafe { libc::lstat(cpath.as_ptr(), &mut st) } == 0 {
        if (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{}: exists and is not a socket", path.display())));
        }
        // SAFETY: verified S_IFSOCK above.
        unsafe { libc::unlink(cpath.as_ptr()) };
    }
    Ok(())
}

struct ClientSlot {
    stream: UnixStream,
    buf: Vec<u8>,
    last_ns: u64,
    /// the client's effective uid
    uid: u32,
    /// what the last poll said of it (0 for one accepted since)
    revents: libc::c_short,
}

impl ClientSlot {
    /// A whole request waits in `buf`.
    fn has_line(&self) -> bool {
        self.buf.contains(&b'\n')
    }
}

/// Most clients at once.
pub(super) const MAX_CLIENTS: usize = 8;

/// Run the read-only helper loop until SIGTERM/SIGINT (or `stop` flag in tests).
pub fn serve(sock_path: &str, allow_uid: Option<u32>, allow_gid: Option<u32>, env: bool, stop: Option<&AtomicBool>) -> io::Result<()> {
    let path = Path::new(sock_path);
    remove_stale_socket(path)?;
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    // Set permissions (0660 when allow_gid is set, else 0600) and optional ownership
    if let Ok(cpath) = std::ffi::CString::new(sock_path) {
        let mode: libc::mode_t = if allow_gid.is_some() { 0o660 } else { 0o600 };
        // SAFETY: cpath is NUL-terminated.
        unsafe {
            libc::chmod(cpath.as_ptr(), mode);
            if libc::geteuid() == 0 && (allow_uid.is_some() || allow_gid.is_some()) {
                let uid = allow_uid.unwrap_or(u32::MAX);
                let gid = allow_gid.unwrap_or(u32::MAX);
                libc::chown(cpath.as_ptr(), uid, gid);
            }
        }
    }
    if stop.is_none() {
        STOP.store(false, Ordering::Relaxed);
        // SAFETY: simple atomic flag signal handler.
        unsafe {
            libc::signal(libc::SIGTERM, on_sig as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_sig as *const () as libc::sighandler_t);
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
    }
    let mut state = HelperState::new(env);
    let mut clients: Vec<ClientSlot> = Vec::with_capacity(8);
    let mut out = String::with_capacity(64 * 1024);
    let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(10);
    let mut tmp = [0u8; 4096];

    loop {
        if stop.map_or_else(|| STOP.load(Ordering::Relaxed), |f| f.load(Ordering::Relaxed)) {
            break;
        }
        pfds.clear();
        pfds.push(libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        for c in &clients {
            pfds.push(libc::pollfd { fd: c.stream.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        // SAFETY: pfds is a contiguous array of valid pollfds.
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, if clients.iter().any(ClientSlot::has_line) { 0 } else { 250 }) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let now = sys::mono_ns();
        // each client keeps its own poll result: accepting, evicting
        // and dropping below move clients, never their results
        for (c, p) in clients.iter_mut().zip(&pfds[1..]) {
            c.revents = p.revents;
        }
        if (pfds[0].revents & libc::POLLIN) != 0 {
            while let Ok((s, _)) = listener.accept() {
                let Some(uid) = peer_allowed(s.as_raw_fd(), allow_uid, allow_gid) else {
                    drop(s);
                    continue;
                };
                let _ = s.set_nonblocking(true);
                let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
                // the one quiet for longest makes room
                if clients.len() >= MAX_CLIENTS
                    && let Some((i, _)) = clients.iter().enumerate().min_by_key(|(_, c)| c.last_ns)
                {
                    clients.remove(i);
                }
                clients.push(ClientSlot { stream: s, buf: Vec::with_capacity(256), last_ns: now, uid, revents: 0 });
            }
        }
        let mut i = 0;
        while i < clients.len() {
            let rev = clients[i].revents;
            let mut drop_it = (rev & (libc::POLLERR | libc::POLLNVAL)) != 0 || now.saturating_sub(clients[i].last_ns) > 60_000_000_000;
            let hup = (rev & libc::POLLHUP) != 0;
            let mut eof = false;
            let c = &mut clients[i];
            if !drop_it && (rev & (libc::POLLIN | libc::POLLHUP)) != 0 && !c.has_line() {
                match c.stream.read(&mut tmp) {
                    Ok(0) => eof = true,
                    Ok(n) => {
                        c.last_ns = now;
                        c.buf.extend_from_slice(&tmp[..n]);
                        drop_it = c.buf.len() > 8192 && !c.has_line();
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => drop_it = true,
                }
            }
            // one request a round, so a client that sends many at once
            // takes turns with the others
            if !drop_it && let Some(nl) = c.buf.iter().position(|&b| b == b'\n') {
                let line = String::from_utf8_lossy(&c.buf[..=nl]).into_owned();
                c.buf.drain(..=nl);
                c.last_ns = now;
                state.handle(&line, c.uid, &mut out);
                let _ = c.stream.set_nonblocking(false);
                drop_it = c.stream.write_all(out.as_bytes()).is_err();
                let _ = c.stream.set_nonblocking(true);
            } else if eof || (hup && !c.has_line()) {
                drop_it = true;
            }
            if drop_it {
                clients.swap_remove(i);
            } else {
                i += 1;
            }
        }
    }
    let _ = remove_stale_socket(path);
    Ok(())
}

pub fn run(sock_path: Option<&str>, allow_uid: Option<u32>, allow_gid: Option<u32>, env: bool) -> io::Result<()> {
    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } == 0
        && let Err(e) = std::env::current_exe().map_err(|e| e.to_string()).and_then(|p| check_root_owned(&p))
    {
        let e = format!("not serving as root from a program others can replace: {e}; see `bedside service helper-plist`");
        if !io::IsTerminal::is_terminal(&io::stderr()) {
            // launchd starts it again at once: say so once an hour, not
            // every ten seconds
            crate::elog!("macos-helper: {e}");
            std::thread::sleep(Duration::from_secs(3600));
        }
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, e));
    }
    serve(sock_path.unwrap_or(DEFAULT_SOCK), allow_uid, allow_gid, env, None)
}
