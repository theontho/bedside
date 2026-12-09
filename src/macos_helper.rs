//! Optional macOS privileged read-only helper (`bedside macos-helper`),
//! designed to run as an opt-in root LaunchDaemon alongside the unprivileged
//! `bedside daemon` (same narrow pattern as Linux's `vitals-rapl`).
//!
//! When running, the helper listens on `/var/run/bedside-helper.sock` (mode
//! `0660`, verified via `getpeereid`) and serves only three read-only queries:
//! - `V\n` -> version/health check (`ok 1\n\n`)
//! - `P\n` -> all-UID process rusage snapshot (`proc_pid_rusage` v6/v4)
//! - `M <0|1> <pid1,pid2,...>\n` -> metadata (`proc_name`, `BsdShortInfo`,
//!   optional `KERN_PROCARGS2`) for up to 500 PIDs
//! - `W\n` -> rate-limited Wi-Fi PHY snapshot from `/usr/bin/wdutil info`
//!
//! When the helper is not installed or unreachable, `bedside` falls back
//! silently to its unprivileged macOS collectors.
#![allow(dead_code)]
use std::fmt::Write as _;

pub const DEFAULT_SOCK: &str = "/var/run/bedside-helper.sock";
/// The socket of a helper installed when bedside was called vitals.
pub const LEGACY_SOCK: &str = "/var/run/vitals-helper.sock";
pub const MAX_META_PIDS: usize = 500;

/// Resolve the helper socket path: `BEDSIDE_HELPER_SOCK` (or the old
/// `VITALS_HELPER_SOCK`), else `DEFAULT_SOCK`, or the socket of a helper
/// installed under the old name while no new one is.
pub fn socket_path() -> String {
    let env = |k| crate::sys::getenv(k).filter(|s: &String| !s.is_empty());
    if let Some(p) = env("BEDSIDE_HELPER_SOCK").or_else(|| env("VITALS_HELPER_SOCK")) {
        return p;
    }
    let exists = |p: &str| std::path::Path::new(p).exists();
    if !exists(DEFAULT_SOCK) && exists(LEGACY_SOCK) { LEGACY_SOCK.to_string() } else { DEFAULT_SOCK.to_string() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcRow {
    pub pid: i32,
    pub start: u64,
    pub cpu_ns: u64,
    pub mem: u64,
    pub rd: u64,
    pub wr: u64,
    pub energy_nj: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaRow {
    pub pid: i32,
    pub uid: u32,
    pub ppid: i32,
    pub state: char,
    pub name: String,
    pub args: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WifiInfo {
    pub rssi: Option<i32>,
    pub noise: Option<i32>,
    pub tx_rate: Option<f64>,
    pub cca: Option<i32>,
    pub channel: String,
}

// ---------------------------------------------------------------- wire format

pub fn sanitize_field(out: &mut String, s: &str) {
    out.extend(s.chars().map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c }));
}

pub fn format_proc_row(out: &mut String, r: &ProcRow) {
    let _ = writeln!(out, "{}\t{}\t{}\t{}\t{}\t{}\t{}", r.pid, r.start, r.cpu_ns, r.mem, r.rd, r.wr, r.energy_nj.unwrap_or(0));
}

pub fn parse_procs_response(text: &str) -> (Vec<ProcRow>, usize) {
    let mut rows = Vec::new();
    let mut unreadable = 0usize;
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        if let Some(rest) = line.strip_prefix("unreadable\t") {
            unreadable = rest.trim().parse().unwrap_or(0);
            continue;
        }
        let mut f = line.split('\t');
        let (Some(pid), Some(start), Some(cpu_ns), Some(mem), Some(rd), Some(wr), Some(en)) = (
            f.next().and_then(|s| s.parse::<i32>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
        ) else {
            continue;
        };
        rows.push(ProcRow { pid, start, cpu_ns, mem, rd, wr, energy_nj: (en > 0).then_some(en) });
    }
    (rows, unreadable)
}

pub fn format_meta_row(out: &mut String, r: &MetaRow) {
    let st = if r.state == '\0' { '-' } else { r.state };
    let _ = write!(out, "{}\t{}\t{}\t{st}\t", r.pid, r.uid, r.ppid);
    sanitize_field(out, &r.name);
    out.push('\t');
    sanitize_field(out, &r.args);
    out.push('\n');
}

pub fn parse_meta_response(text: &str) -> Vec<MetaRow> {
    let mut rows = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        let mut f = line.split('\t');
        let (Some(pid), Some(uid), Some(ppid)) = (
            f.next().and_then(|s| s.parse::<i32>().ok()),
            f.next().and_then(|s| s.parse::<u32>().ok()),
            f.next().and_then(|s| s.parse::<i32>().ok()),
        ) else {
            continue;
        };
        let state = f.next().and_then(|s| s.chars().next()).filter(|&c| c != '-').unwrap_or('\0');
        let name = f.next().unwrap_or("").to_string();
        let args = f.next().unwrap_or("").to_string();
        rows.push(MetaRow { pid, uid, ppid, state, name, args });
    }
    rows
}

/// Parse `/usr/bin/wdutil info` stdout (WIFI section) for PHY metrics.
pub fn parse_wdutil_info(text: &str) -> WifiInfo {
    let mut w = WifiInfo::default();
    let mut in_wifi = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("----") {
            continue;
        }
        if line == "WIFI" {
            in_wifi = true;
            continue;
        }
        if in_wifi && !raw.starts_with(' ') && !raw.starts_with('\t') && line.chars().all(|c| c.is_ascii_uppercase() || c == ' ' || c == '/') {
            break;
        }
        if !in_wifi {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let k = k.trim();
        let v = v.trim();
        let first_num = |s: &str| s.split_whitespace().next().and_then(|t| t.parse::<f64>().ok()).filter(|x| x.is_finite());
        match k {
            "RSSI" => w.rssi = first_num(v).map(|x| x.round() as i32),
            "Noise" => w.noise = first_num(v).map(|x| x.round() as i32),
            "Tx Rate" => w.tx_rate = first_num(v),
            "CCA" => {
                w.cca = v
                    .split_whitespace()
                    .next()
                    .and_then(|t| t.trim_end_matches('%').parse::<f64>().ok())
                    .filter(|x| x.is_finite())
                    .map(|x| x.round() as i32);
            }
            "Channel" => w.channel = v.to_string(),
            _ => {}
        }
    }
    w
}

pub fn format_wifi(out: &mut String, w: &WifiInfo) {
    if let Some(v) = w.rssi {
        let _ = writeln!(out, "rssi={v}");
    }
    if let Some(v) = w.noise {
        let _ = writeln!(out, "noise={v}");
    }
    if let Some(v) = w.tx_rate {
        let _ = writeln!(out, "tx_rate={v:.1}");
    }
    if let Some(v) = w.cca {
        let _ = writeln!(out, "cca={v}");
    }
    if !w.channel.is_empty() {
        out.push_str("channel=");
        sanitize_field(out, &w.channel);
        out.push('\n');
    }
}

pub fn parse_wifi_response(text: &str) -> WifiInfo {
    let mut w = WifiInfo::default();
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "rssi" => w.rssi = v.parse().ok(),
            "noise" => w.noise = v.parse().ok(),
            "tx_rate" => w.tx_rate = v.parse::<f64>().ok().filter(|x| x.is_finite()),
            "cca" => w.cca = v.parse().ok(),
            "channel" => w.channel = v.to_string(),
            _ => {}
        }
    }
    w
}

// ---------------------------------------------------------------- macOS client & server

#[cfg(target_os = "macos")]
mod imp {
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

    const RECONNECT_NS: u64 = 10_000_000_000;
    const MAX_RESP: usize = 2 << 20;

    /// Persistent reconnecting client for the optional macOS helper.
    pub struct Client {
        path: String,
        stream: Option<UnixStream>,
        last_try_ns: u64,
        active: bool,
        buf: Vec<u8>,
    }

    impl Client {
        pub fn new(path: String) -> Self {
            Client { path, stream: None, last_try_ns: 0, active: false, buf: Vec::with_capacity(64 * 1024) }
        }

        pub fn default_path() -> Self {
            Self::new(socket_path())
        }

        pub fn is_active(&self) -> bool {
            self.active
        }

        fn ensure_conn(&mut self, timeout_ms: u64) -> bool {
            if self.stream.is_none() {
                let now = sys::mono_ns();
                if self.last_try_ns != 0 && now.saturating_sub(self.last_try_ns) < RECONNECT_NS {
                    return false;
                }
                self.last_try_ns = now;
                let Ok(s) = UnixStream::connect(&self.path) else {
                    return false;
                };
                self.stream = Some(s);
            }
            if let Some(s) = self.stream.as_mut() {
                let _ = s.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
                let _ = s.set_write_timeout(Some(Duration::from_millis(timeout_ms)));
                true
            } else {
                false
            }
        }

        /// Send one request line and read response lines up to the empty line `\n\n`
        /// (or a single `\n` for an empty body).
        fn call(&mut self, req: &[u8], timeout_ms: u64) -> Option<String> {
            for attempt in 0..2 {
                if !self.ensure_conn(timeout_ms) {
                    self.active = false;
                    return None;
                }
                let Some(s) = self.stream.as_mut() else {
                    self.active = false;
                    return None;
                };
                if s.write_all(req).is_err() {
                    self.stream = None;
                    if attempt == 0 {
                        self.last_try_ns = 0; // immediate one-shot reconnect on broken pipe
                        continue;
                    }
                    self.active = false;
                    return None;
                }
                self.buf.clear();
                let mut tmp = [0u8; 8192];
                let ok = loop {
                    match s.read(&mut tmp) {
                        Ok(0) => break false,
                        Ok(n) => {
                            self.buf.extend_from_slice(&tmp[..n]);
                            if self.buf == b"\n" || self.buf.ends_with(b"\n\n") {
                                break true;
                            }
                            if self.buf.len() > MAX_RESP {
                                break false;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break false,
                    }
                };
                if ok {
                    self.active = true;
                    return Some(String::from_utf8_lossy(&self.buf).into_owned());
                }
                self.stream = None;
                if attempt == 0 {
                    self.last_try_ns = 0;
                    continue;
                }
            }
            self.active = false;
            None
        }

        pub fn ping(&mut self) -> bool {
            self.call(b"V\n", 250).is_some_and(|r| r.starts_with("ok "))
        }

        pub fn procs(&mut self) -> Option<(Vec<ProcRow>, usize)> {
            let text = self.call(b"P\n", 400)?;
            Some(parse_procs_response(&text))
        }

        pub fn meta(&mut self, pids: &[i32], want_args: bool) -> Option<Vec<MetaRow>> {
            if pids.is_empty() {
                return Some(Vec::new());
            }
            let mut req = String::with_capacity(pids.len() * 8 + 8);
            let _ = write!(req, "M {} ", usize::from(want_args));
            for (i, &pid) in pids.iter().take(MAX_META_PIDS).enumerate() {
                if i > 0 {
                    req.push(',');
                }
                let _ = write!(req, "{pid}");
            }
            req.push('\n');
            let text = self.call(req.as_bytes(), 400)?;
            Some(parse_meta_response(&text))
        }

        pub fn wifi(&mut self) -> Option<WifiInfo> {
            let text = self.call(b"W\n", 1800)?;
            Some(parse_wifi_response(&text))
        }
    }

    /// Quick one-shot check whether a helper responds on the configured socket.
    pub fn probe_path(path: &str) -> bool {
        Client::new(path.to_string()).ping()
    }

    pub fn probe_default() -> bool {
        probe_path(&socket_path())
    }

    // ------------------------------------------------------------ server

    struct HelperState {
        tb: (u64, u64),
        v6_ok: bool,
        pids: Vec<i32>,
        args_buf: Vec<u8>,
        wifi_last_ns: u64,
        wifi_cache: WifiInfo,
    }

    impl HelperState {
        fn new() -> Self {
            let mut tb = d::TimebaseInfo::default();
            // SAFETY: tb is a valid out-pointer.
            let ratio = if unsafe { d::mach_timebase_info(&mut tb) } == 0 && tb.denom > 0 {
                (tb.numer as u64, tb.denom as u64)
            } else {
                (1, 1)
            };
            HelperState {
                tb: ratio,
                v6_ok: false,
                pids: Vec::with_capacity(1024),
                args_buf: Vec::new(),
                wifi_last_ns: 0,
                wifi_cache: WifiInfo::default(),
            }
        }

        fn handle(&mut self, line: &str, out: &mut String) {
            out.clear();
            let line = line.trim_end_matches(['\r', '\n']);
            if line == "V" {
                out.push_str("ok 1\n\n");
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
            if line == "W" {
                self.handle_wifi(out);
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
                let mut energy_ok = true;
                // SAFETY: ri is sized past any SDK's rusage_info_v6.
                if unsafe { d::proc_pid_rusage(pid, 6, &mut ri) } != 0 {
                    energy_ok = false;
                    // SAFETY: as above.
                    if self.v6_ok || unsafe { d::proc_pid_rusage(pid, 4, &mut ri) } != 0 {
                        unreadable += 1;
                        continue;
                    }
                }
                if energy_ok {
                    self.v6_ok = true;
                }
                let f = &ri.f;
                let cpu_ns = (f[0].saturating_add(f[1]) as u128 * self.tb.0 as u128 / self.tb.1 as u128).min(u64::MAX as u128) as u64;
                let energy_nj = if energy_ok && f[40] > 0 {
                    Some(f[40])
                } else if f[31] > 0 {
                    Some(f[31])
                } else {
                    None
                };
                format_proc_row(out, &ProcRow { pid, start: f[8], cpu_ns, mem: f[7], rd: f[16], wr: f[17], energy_nj });
            }
            self.pids = pids;
            let _ = writeln!(out, "unreadable\t{unreadable}");
        }

        fn handle_meta(&mut self, rest: &str, out: &mut String) {
            let mut parts = rest.splitn(2, ' ');
            let want_args = parts.next() == Some("1");
            let pid_list = parts.next().unwrap_or("");
            if want_args && self.args_buf.is_empty() {
                self.args_buf = vec![0u8; 256 * 1024];
            }
            for tok in pid_list.split(',').take(MAX_META_PIDS) {
                let Ok(pid) = tok.trim().parse::<i32>() else { continue };
                if pid <= 0 {
                    continue;
                }
                let mut nb = [0u8; 64];
                // SAFETY: nb is writable for its length.
                let k = unsafe { d::proc_name(pid, nb.as_mut_ptr() as *mut libc::c_void, nb.len() as u32) };
                let mut name = if k > 0 {
                    String::from_utf8_lossy(sys::utf8_prefix(&nb[..k as usize], 32)).into_owned()
                } else {
                    String::new()
                };
                let mut si = d::BsdShortInfo::default();
                let sz = std::mem::size_of::<d::BsdShortInfo>() as i32;
                // SAFETY: si is a proc_bsdshortinfo-sized buffer.
                let got_si = unsafe { d::proc_pidinfo(pid, 13, 0, &mut si as *mut _ as *mut libc::c_void, sz) } == sz;
                if !got_si && name.is_empty() {
                    continue;
                }
                let (uid, ppid, state) = if got_si {
                    if name.is_empty() {
                        let end = si.comm.iter().position(|&b| b == 0).unwrap_or(16);
                        name = String::from_utf8_lossy(sys::utf8_prefix(&si.comm[..end], 32)).into_owned();
                    }
                    let st = match si.status {
                        1 => 'I',
                        2 => 'R',
                        3 => 'S',
                        4 => 'T',
                        5 => 'Z',
                        _ => '\0',
                    };
                    (si.uid, si.ppid as i32, st)
                } else {
                    (0, 0, '\0')
                };
                let mut args = String::new();
                if want_args {
                    let mut len = self.args_buf.len();
                    let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
                    // SAFETY: args_buf holds len bytes; mib has 3 entries.
                    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, self.args_buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } == 0 {
                        args = crate::procs::proc_args2(&self.args_buf[..len], 512);
                    }
                }
                format_meta_row(out, &MetaRow { pid, uid, ppid, state, name, args });
            }
        }

        fn handle_wifi(&mut self, out: &mut String) {
            let now = sys::mono_ns();
            if self.wifi_last_ns == 0 || now.saturating_sub(self.wifi_last_ns) >= 10_000_000_000 {
                self.wifi_last_ns = now;
                self.wifi_cache = match run_wdutil(1500) {
                    Some(raw) => parse_wdutil_info(&String::from_utf8_lossy(&raw)),
                    None => WifiInfo::default(),
                };
            }
            format_wifi(out, &self.wifi_cache);
        }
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

    fn peer_allowed(fd: i32, allow_uid: Option<u32>, allow_gid: Option<u32>) -> bool {
        let mut euid: libc::uid_t = u32::MAX;
        let mut egid: libc::gid_t = u32::MAX;
        // SAFETY: valid out pointers.
        if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } != 0 {
            return false;
        }
        if euid == 0 {
            return true;
        }
        if let Some(u) = allow_uid
            && euid == u
        {
            return true;
        }
        if let Some(g) = allow_gid
            && egid == g
        {
            return true;
        }
        // SAFETY: geteuid cannot fail.
        allow_uid.is_none() && allow_gid.is_none() && euid == unsafe { libc::geteuid() }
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
    }

    /// Run the read-only helper loop until SIGTERM/SIGINT (or `stop` flag in tests).
    pub fn serve(sock_path: &str, allow_uid: Option<u32>, allow_gid: Option<u32>, stop: Option<&AtomicBool>) -> io::Result<()> {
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
        let mut state = HelperState::new();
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
            let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 250) };
            if r < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let now = sys::mono_ns();
            if (pfds[0].revents & libc::POLLIN) != 0 {
                while let Ok((s, _)) = listener.accept() {
                    if !peer_allowed(s.as_raw_fd(), allow_uid, allow_gid) {
                        drop(s);
                        continue;
                    }
                    let _ = s.set_nonblocking(true);
                    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
                    if clients.len() >= 8 {
                        clients.remove(0);
                    }
                    clients.push(ClientSlot { stream: s, buf: Vec::with_capacity(256), last_ns: now });
                }
            }
            let mut i = 0;
            while i < clients.len() {
                let rev = pfds.get(i + 1).map_or(0, |p| p.revents);
                let mut drop_it = (rev & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 || now.saturating_sub(clients[i].last_ns) > 60_000_000_000;
                if (rev & libc::POLLIN) != 0 {
                    match clients[i].stream.read(&mut tmp) {
                        Ok(0) => drop_it = true,
                        Ok(n) => {
                            clients[i].last_ns = now;
                            clients[i].buf.extend_from_slice(&tmp[..n]);
                            if clients[i].buf.len() > 8192 {
                                drop_it = true;
                            }
                            while !drop_it
                                && let Some(nl) = clients[i].buf.iter().position(|&b| b == b'\n')
                            {
                                let line = String::from_utf8_lossy(&clients[i].buf[..=nl]).into_owned();
                                clients[i].buf.drain(..=nl);
                                state.handle(&line, &mut out);
                                let _ = clients[i].stream.set_nonblocking(false);
                                if clients[i].stream.write_all(out.as_bytes()).is_err() {
                                    drop_it = true;
                                }
                                let _ = clients[i].stream.set_nonblocking(true);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => drop_it = true,
                    }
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

    pub fn run(sock_path: Option<&str>, allow_uid: Option<u32>, allow_gid: Option<u32>) -> io::Result<()> {
        serve(sock_path.unwrap_or(DEFAULT_SOCK), allow_uid, allow_gid, None)
    }
}

#[cfg(target_os = "macos")]
pub use imp::{Client, probe_default, probe_path, run};
#[cfg(all(target_os = "macos", test))]
pub use imp::serve;

#[cfg(not(target_os = "macos"))]
pub fn run(_sock_path: Option<&str>, _allow_uid: Option<u32>, _allow_gid: Option<u32>) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "macos-helper is only supported on macOS"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procs_and_meta_wire_round_trip() {
        let mut s = String::new();
        format_proc_row(&mut s, &ProcRow { pid: 42, start: 999, cpu_ns: 12345, mem: 65536, rd: 100, wr: 200, energy_nj: Some(777) });
        format_proc_row(&mut s, &ProcRow { pid: 99, start: 1000, cpu_ns: 0, mem: 4096, rd: 0, wr: 0, energy_nj: None });
        s.push_str("unreadable\t3\n\n");
        let (rows, unreadable) = parse_procs_response(&s);
        assert_eq!(unreadable, 3);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pid, 42);
        assert_eq!(rows[0].energy_nj, Some(777));
        assert_eq!(rows[1].energy_nj, None);

        let mut ms = String::new();
        format_meta_row(&mut ms, &MetaRow { pid: 42, uid: 0, ppid: 1, state: 'R', name: "Window\tServer".into(), args: "/System/bin\n--flag".into() });
        ms.push('\n');
        let mrows = parse_meta_response(&ms);
        assert_eq!(mrows.len(), 1);
        assert_eq!(mrows[0].uid, 0);
        assert_eq!(mrows[0].ppid, 1);
        assert_eq!(mrows[0].state, 'R');
        assert_eq!(mrows[0].name, "Window Server");
        assert_eq!(mrows[0].args, "/System/bin --flag");
    }

    #[test]
    fn wdutil_and_wifi_wire_parse() {
        let sample = "\
————————————————————————————————————————————————————————————————————
WIFI
————————————————————————————————————————————————————————————————————
    MAC Address          : aa:bb:cc:dd:ee:ff
    Interface Name       : en0
    RSSI                 : -54 dBm
    Noise                : -91 dBm
    Tx Rate              : 866.7 Mbps
    CCA                  : 12 %
    Channel              : 5g149/80
————————————————————————————————————————————————————————————————————
BLUETOOTH
    Power                : On
";
        let w = parse_wdutil_info(sample);
        assert_eq!(w.rssi, Some(-54));
        assert_eq!(w.noise, Some(-91));
        assert_eq!(w.tx_rate, Some(866.7));
        assert_eq!(w.cca, Some(12));
        assert_eq!(w.channel, "5g149/80");
        let mut wire = String::new();
        format_wifi(&mut wire, &w);
        wire.push('\n');
        assert_eq!(parse_wifi_response(&wire), w);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_helper_server_and_client_end_to_end() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = crate::store::TmpDir::new("hlp");
        let sock = dir.0.join("h.sock").to_string_lossy().into_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock.clone();
        // SAFETY: getuid cannot fail.
        let my_uid = unsafe { libc::getuid() };
        let h = std::thread::spawn(move || {
            let _ = serve(&sock_bg, Some(my_uid), None, Some(&stop_bg));
        });
        // Wait briefly for socket bind
        let mut ok = false;
        for _ in 0..40 {
            if probe_path(&sock) {
                ok = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(ok, "helper socket did not become ready");

        let mut cl = Client::new(sock.clone());
        assert!(cl.ping());
        let (rows, _unreadable) = cl.procs().expect("P response");
        let me = std::process::id() as i32;
        assert!(rows.iter().any(|r| r.pid == me), "current pid must appear in P snapshot");
        let meta = cl.meta(&[me], true).expect("M response");
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].pid, me);
        assert_eq!(meta[0].uid, my_uid);
        assert!(!meta[0].name.is_empty());

        stop.store(true, Ordering::Relaxed);
        let _ = h.join();
    }
}
