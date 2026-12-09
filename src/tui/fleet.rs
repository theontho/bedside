//! Fleet view: every host in the hosts table at once, one btop-style box
//! each. The view keeps its own connections (one per host, opened while it
//! is shown, separate from the main single-host connection) with the same
//! reconnect backoff as the main view, and a short in-memory history per
//! host from live frames.
use super::btop::{self, Reg, Rect, paint_theme, tag, tag_r};
use super::graph::{self, ColorBy, Grad};
use super::term::{Ink, Screen, Style};
use super::{zf, Dir, GpuKind, Hist, Info, btheme, gpus_of, human, power_of, sf, ulen, watts_str};
use crate::config::Host as CfgHost;
use crate::proto::{self, Conn, ConnError, Stream, resp};
use super::input::{Act, Hint, Hits, Nav};
use crate::sys;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::mpsc;

/// Hosts the fleet view connects to and shows (more are counted in the
/// footer); the view scrolls when they do not fit.
pub const MAX_HOSTS: usize = 256;
const MAX_ADDRS: usize = 8;
const MAX_GPU_ROWS: usize = 2;
const PREFILL_SAMPLES: i64 = 300;
const PREFILL_NAMES: [&str; 14] = ["cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HostState {
    Idle,
    Connecting,
    Live,
    Down,
    /// the daemon refused our token, or wants one and we have none: not
    /// retried while the view is open (retries would hit its rate limit)
    AuthFailed,
}

pub struct FHost {
    name: String,
    addr: String,
    /// `[hosts]` token spec ("" = none)
    token: String,
    /// handshake in progress on `conn` (TCP): info and subscription wait for it
    hs: Option<crate::auth::ClientHs>,
    /// App host index (the key that opens this host in the main view).
    idx: usize,
    conn: Option<Conn>,
    /// name lookup in progress (TCP hosts), on its own thread so slow DNS
    /// never freezes the UI; dropping the receiver abandons it
    res: Option<mpsc::Receiver<Vec<SocketAddr>>>,
    /// its addresses, tried in order until one connects
    addrs: Vec<SocketAddr>,
    addr_i: usize,
    /// non-blocking connect in progress
    pend: Option<OwnedFd>,
    pend_until_ns: u64,
    state: HostState,
    dir: Dir,
    info: Info,
    have: bool,
    /// a live frame arrived on the current connection (until then a
    /// reconnected host is not "live", whatever it showed before)
    live_seen: bool,
    last_t: i64,
    last_frame_ns: u64,
    reconnect_at_ns: u64,
    backoff_ms: u64,
    interval_s: u32,
    /// Same machine as an earlier entry (e.g. "local" and its tailnet
    /// address): hidden and not reconnected.
    dup: bool,
    /// history asked for since the connection opened
    prefilled: bool,
    /// ... and received
    filled: bool,
    h_cpu: Hist,
    h_gpu: [Hist; MAX_GPU_ROWS],
    h_ram: Hist,
    h_watts: Hist,
    /// busiest process (daemons with `procs=` in their info), every 5 s
    top_name: String,
    top_cpu: Option<f64>,
    top_req_ns: u64,
    /// reusable buffer for incoming frames (avoids per-frame Vec allocation)
    frame_buf: Vec<u8>,
}

impl FHost {
    fn label(&self) -> std::borrow::Cow<'_, str> {
        super::masked(1, "host ", self.idx + 1, self.info.get("host").unwrap_or(&self.name))
    }

    fn schedule(&mut self) {
        self.backoff_ms = if self.backoff_ms == 0 { 1000 } else { (self.backoff_ms * 2).min(10_000) };
        self.reconnect_at_ns = sys::mono_ns() + self.backoff_ms * 1_000_000;
        self.state = HostState::Down;
    }

    fn failed(&mut self) {
        self.pend = None;
        self.res = None;
        self.schedule();
    }

    fn lost(&mut self) {
        self.conn = None;
        self.schedule();
    }

    fn auth_failed(&mut self) {
        self.conn = None;
        self.hs = None;
        self.reconnect_at_ns = 0;
        self.state = HostState::AuthFailed;
    }

    fn established(&mut self, stream: Stream) {
        let mut cn = Conn::new(stream);
        let mut b = Vec::with_capacity(16);
        self.hs = None;
        if matches!(cn.stream, Stream::Tcp(_)) {
            // protocol 2: authenticate (or learn that we need not) first
            match crate::auth::ClientHs::new(&self.token) {
                Ok(hs) => self.hs = Some(hs),
                Err(_) => return self.auth_failed(),
            }
            crate::auth::ClientHs::hello(&mut b);
        } else {
            proto::simple(&mut b, proto::req::INFO);
            proto::simple(&mut b, proto::req::SUBSCRIBE);
        }
        if cn.send(&b).is_err() {
            return self.lost();
        }
        self.conn = Some(cn);
        self.state = if self.hs.is_some() { HostState::Connecting } else { HostState::Live };
        self.live_seen = false;
        self.prefilled = false;
        self.filled = false;
        self.backoff_ms = 0;
        self.reconnect_at_ns = 0;
        self.last_frame_ns = sys::mono_ns();
    }

    fn start_connect(&mut self) {
        self.state = HostState::Connecting;
        let path = self.addr.strip_prefix("unix:").unwrap_or(&self.addr);
        if path.starts_with('/') || path.starts_with('.') {
            match proto::connect(&self.addr) {
                Ok(s) => self.established(s),
                Err(_) => self.failed(),
            }
            return;
        }
        // resolved again on every attempt (addresses change); the answer is
        // picked up by tick()
        let (host, port) = proto::split_host_port(&self.addr, proto::PORT_DEFAULT);
        let (tx, rx) = mpsc::channel();
        let lookup = move || {
            let list: Vec<SocketAddr> = (host.as_str(), port).to_socket_addrs().map(|it| it.take(MAX_ADDRS).collect()).unwrap_or_default();
            // the fleet gave up on it meanwhile: nobody receives
            let _ = tx.send(list);
        };
        if let Err(e) = std::thread::Builder::new().name("fleet-lookup".into()).spawn(lookup) {
            // no thread: resolve here (blocking, as before)
            drop(e);
            let (host, port) = proto::split_host_port(&self.addr, proto::PORT_DEFAULT);
            self.addrs = (host.as_str(), port).to_socket_addrs().map(|it| it.take(MAX_ADDRS).collect()).unwrap_or_default();
            self.addr_i = 0;
            return self.connect_next();
        }
        self.res = Some(rx);
        self.pend_until_ns = sys::mono_ns() + 10_000_000_000;
        self.take_resolve();
    }

    /// A finished lookup: connect to its first address.
    fn take_resolve(&mut self) {
        let Some(rx) = &self.res else { return };
        match rx.try_recv() {
            Ok(list) => {
                self.res = None;
                self.addrs = list;
                self.addr_i = 0;
                self.connect_next();
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.res = None;
                self.addrs.clear();
                self.addr_i = 0;
                self.connect_next();
            }
        }
    }

    /// Non-blocking connect to the next address of the lookup; every
    /// address failed: down (retried with backoff).
    fn connect_next(&mut self) {
        while self.addr_i < self.addrs.len() {
            match connect_nonblocking(&self.addrs[self.addr_i]) {
                Ok((fd, true)) => {
                    // SAFETY: fd is a connected TCP socket we own.
                    let tcp = unsafe { TcpStream::from_raw_fd(fd.into_raw_fd()) };
                    let _ = tcp.set_nonblocking(false);
                    let _ = tcp.set_nodelay(true);
                    return self.established(Stream::Tcp(tcp));
                }
                Ok((fd, false)) => {
                    self.pend = Some(fd);
                    self.pend_until_ns = sys::mono_ns() + 3_000_000_000;
                    return;
                }
                Err(_) => self.addr_i += 1,
            }
        }
        self.failed();
    }

    /// The pending connect failed or timed out: the next address, if any.
    fn pend_failed(&mut self) {
        self.pend = None;
        self.addr_i += 1;
        self.connect_next();
    }

    fn on_top(&mut self, payload: &[u8]) {
        let (_, rows) = crate::procs::parse(payload, 1);
        match rows.first() {
            Some(r) => {
                // 32 characters, then at most 32 bytes ending on a character
                // boundary (Zig's 32-byte top_name; a daemon other than ours
                // may send any name)
                self.top_name = sys::str_prefix(sys::ucut(&r.name, 32), 32).to_string();
                self.top_cpu = r.cpu;
            }
            None => self.top_name.clear(),
        }
    }
}

/// Start a non-blocking TCP connect: (socket, connected already).
fn connect_nonblocking(sa: &SocketAddr) -> std::io::Result<(OwnedFd, bool)> {
    // SAFETY: plain socket(2)/fcntl(2)/connect(2) calls on a fresh fd with
    // properly sized and zero-initialized sockaddr structures.
    unsafe {
        let fam = if sa.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
        let raw = libc::socket(fam, libc::SOCK_STREAM, 0);
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(raw);
        let fl = libc::fcntl(raw, libc::F_GETFL);
        libc::fcntl(raw, libc::F_SETFL, fl | libc::O_NONBLOCK);
        let r = match sa {
            SocketAddr::V4(a) => {
                let mut s: libc::sockaddr_in = std::mem::zeroed();
                #[cfg(any(target_os = "macos", target_os = "freebsd"))]
                {
                    s.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
                }
                s.sin_family = libc::AF_INET as libc::sa_family_t;
                s.sin_port = a.port().to_be();
                s.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(a.ip().octets()) };
                libc::connect(raw, (&s as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t)
            }
            SocketAddr::V6(a) => {
                let mut s: libc::sockaddr_in6 = std::mem::zeroed();
                #[cfg(any(target_os = "macos", target_os = "freebsd"))]
                {
                    s.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
                }
                s.sin6_family = libc::AF_INET6 as libc::sa_family_t;
                s.sin6_port = a.port().to_be();
                s.sin6_addr = libc::in6_addr { s6_addr: a.ip().octets() };
                s.sin6_scope_id = a.scope_id();
                libc::connect(raw, (&s as *const libc::sockaddr_in6).cast(), std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t)
            }
        };
        if r == 0 {
            libc::fcntl(raw, libc::F_SETFL, fl);
            return Ok((fd, true));
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EINPROGRESS) {
            return Ok((fd, false));
        }
        Err(e)
    }
}

pub struct Fleet {
    hosts: Vec<FHost>,
    /// pollfd index (from the first fleet fd) -> host index, as filled by fds()
    fd_host: Vec<usize>,
    open: bool,
    /// hosts in the table beyond MAX_HOSTS (named in the footer)
    pub extra: usize,
    /// first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End)
    pub scroll: usize,
    /// the grid of the last frame (scroll limits, drag step)
    pub grid: Grid,
}

impl Fleet {
    pub fn new(hosts: &[CfgHost]) -> Fleet {
        let extra = hosts.len().saturating_sub(MAX_HOSTS);
        let hosts = hosts
            .iter()
            .take(MAX_HOSTS)
            .enumerate()
            .map(|(i, h)| FHost {
                name: h.name.clone(),
                addr: h.addr.clone(),
                token: h.token.clone(),
                hs: None,
                idx: i,
                conn: None,
                res: None,
                addrs: Vec::new(),
                addr_i: 0,
                pend: None,
                pend_until_ns: 0,
                state: HostState::Idle,
                dir: Dir::default(),
                info: Info::default(),
                have: false,
                live_seen: false,
                last_t: 0,
                last_frame_ns: 0,
                reconnect_at_ns: 0,
                backoff_ms: 0,
                interval_s: 1,
                dup: false,
                prefilled: false,
                filled: false,
                h_cpu: Hist::default(),
                h_gpu: Default::default(),
                h_ram: Hist::default(),
                h_watts: Hist::default(),
                top_name: String::new(),
                top_cpu: None,
                top_req_ns: 0,
                frame_buf: Vec::new(),
            })
            .collect();
        Fleet { hosts, fd_host: Vec::new(), open: false, extra, scroll: 0, grid: Grid::default() }
    }

    /// Start connecting to every host (non-blocking).
    pub fn open(&mut self) {
        self.open = true;
        for h in &mut self.hosts {
            h.backoff_ms = 0;
            h.reconnect_at_ns = 0;
            if h.conn.is_none() && h.pend.is_none() && h.res.is_none() && !h.dup {
                h.hs = None;
                h.start_connect();
            }
        }
    }

    /// Close every connection (values and history stay for the next open).
    pub fn close(&mut self) {
        self.open = false;
        for h in &mut self.hosts {
            h.conn = None;
            h.hs = None;
            h.pend = None;
            h.res = None;
            h.reconnect_at_ns = 0;
            h.state = HostState::Idle;
        }
    }

    /// Append the pollfds to wait on (connections and pending connects).
    pub fn fds(&mut self, out: &mut Vec<libc::pollfd>) {
        self.fd_host.clear();
        if !self.open {
            return;
        }
        for (i, h) in self.hosts.iter().enumerate() {
            let p = if let Some(cn) = &h.conn {
                libc::pollfd { fd: cn.fd(), events: libc::POLLIN, revents: 0 }
            } else if let Some(fd) = &h.pend {
                libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 }
            } else {
                continue;
            };
            out.push(p);
            self.fd_host.push(i);
        }
    }

    /// Handle poll results for the fds() set; true when something changed.
    pub fn handle(&mut self, pfds: &[libc::pollfd]) -> bool {
        let mut changed = false;
        for (k, p) in pfds.iter().enumerate().take(self.fd_host.len()) {
            if p.revents == 0 {
                continue;
            }
            let hi = self.fd_host[k];
            changed = true;
            let h = &mut self.hosts[hi];
            if let Some(fd) = h.pend.as_ref().filter(|fd| fd.as_raw_fd() == p.fd) {
                let mut err: libc::c_int = 0;
                let mut elen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: SO_ERROR writes one c_int into err.
                unsafe { libc::getsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, (&mut err as *mut libc::c_int).cast(), &mut elen) };
                if err != 0 || p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    h.pend_failed();
                    continue;
                }
                let Some(fd) = h.pend.take() else { continue };
                // SAFETY: fd is a connected TCP socket we own.
                let tcp = unsafe { TcpStream::from_raw_fd(fd.into_raw_fd()) };
                let _ = tcp.set_nonblocking(false);
                let _ = tcp.set_nodelay(true);
                h.established(Stream::Tcp(tcp));
                continue;
            }
            if let Some(cn) = h.conn.as_mut() {
                match cn.fill(0) {
                    Ok(true) => {
                        h.last_frame_ns = sys::mono_ns();
                        drain(h);
                        self.mark_dups();
                    }
                    Ok(false) | Err(ConnError::Io(_)) | Err(ConnError::Corrupt) => h.lost(),
                    Err(_) => {}
                }
            }
        }
        changed
    }

    /// Timers: pending connects that took too long, silent connections,
    /// reconnects that are due. True when something changed.
    pub fn tick(&mut self) -> bool {
        if !self.open {
            return false;
        }
        let now = sys::mono_ns();
        let mut changed = false;
        for h in &mut self.hosts {
            if h.dup {
                continue;
            }
            if h.res.is_some() {
                h.take_resolve();
                if h.res.is_none() {
                    changed = true;
                } else if now >= h.pend_until_ns {
                    h.failed(); // a lookup that does not finish
                    changed = true;
                }
            }
            if h.pend.is_some() && now >= h.pend_until_ns {
                h.pend_failed();
                changed = true;
            }
            // only once the handshake is done: `have` and `info` survive a
            // reconnect, and a request sent mid-handshake is refused by an
            // auth = required daemon, which the handshake then takes as an
            // authentication failure
            if h.have
                && h.hs.is_none()
                && h.state == HostState::Live
                && h.info.get("procs").is_some_and(|v| !v.is_empty())
                && now.saturating_sub(h.top_req_ns) >= 5_000_000_000
                && let Some(cn) = h.conn.as_mut()
            {
                h.top_req_ns = now;
                let _ = cn.send(&[4, 0, 0, 0, b'p', 0, 1, 0]); // cpu, n = 1
            }
            if h.conn.is_some() {
                let quiet = (3 * h.interval_s as u64 * 1_000_000_000).max(10_000_000_000);
                if now.saturating_sub(h.last_frame_ns) > quiet {
                    h.lost();
                    changed = true;
                }
            }
            if h.conn.is_none() && h.pend.is_none() && h.res.is_none() && h.reconnect_at_ns != 0 && now >= h.reconnect_at_ns {
                h.reconnect_at_ns = 0;
                h.start_connect();
                changed = true;
            }
        }
        changed
    }

    /// Milliseconds until the next timer (capped at 1000).
    pub fn timeout_ms(&self) -> i32 {
        if !self.open {
            return 1000;
        }
        let now = sys::mono_ns();
        let mut t: u64 = 1_000_000_000;
        for h in &self.hosts {
            if h.reconnect_at_ns != 0 {
                t = t.min(h.reconnect_at_ns.saturating_sub(now));
            }
            if h.pend.is_some() {
                t = t.min(h.pend_until_ns.saturating_sub(now));
            }
            // a lookup is checked for its answer every 50 ms
            if h.res.is_some() {
                t = t.min(50_000_000);
            }
        }
        (t / 1_000_000 + 1) as i32
    }

    /// Headless: wait until every visible host has a live frame (or failed),
    /// at most `ms`.
    pub fn gather(&mut self, ms: u64) {
        let until = sys::mono_ns() + ms * 1_000_000;
        let mut pfds = Vec::new();
        while sys::mono_ns() < until {
            let mut done = true;
            let mut resolving = false;
            for h in &mut self.hosts {
                if !h.dup && !(h.live_seen && h.filled) && !matches!(h.state, HostState::Down | HostState::AuthFailed) {
                    done = false;
                }
                if h.res.is_some() {
                    h.take_resolve();
                    resolving |= h.res.is_some();
                }
            }
            if done {
                break;
            }
            pfds.clear();
            self.fds(&mut pfds);
            if pfds.is_empty() && !resolving {
                break;
            }
            super::poll_fds(&mut pfds, if resolving { 20 } else { 100 });
            self.handle(&pfds);
            // only pending-connect timeouts here: no reconnects in a dump
            let now = sys::mono_ns();
            for h in &mut self.hosts {
                if h.pend.is_some() && now >= h.pend_until_ns {
                    h.pend_failed();
                }
            }
        }
    }

    /// Hide every host that reports the same name as an earlier, visible
    /// one. Run over all hosts after each read, so the earlier entry wins
    /// whichever host answers first.
    fn mark_dups(&mut self) {
        for i in 0..self.hosts.len() {
            if self.hosts[i].dup {
                continue;
            }
            let Some(name) = self.hosts[i].info.get("host") else { continue };
            let seen = self.hosts[..i].iter().any(|o| !o.dup && o.info.get("host") == Some(name));
            if seen {
                let h = &mut self.hosts[i];
                // hidden for good: drop its connection, and a reconnect in
                // progress (its info is kept from the last connection)
                h.dup = true;
                h.conn = None;
                h.pend = None;
                h.res = None;
                h.reconnect_at_ns = 0;
                h.state = HostState::Idle;
            }
        }
    }
}

// ---------------------------------------------------------------- frames

fn drain(h: &mut FHost) {
    let mut p = std::mem::take(&mut h.frame_buf);
    while let Some(cn) = h.conn.as_mut() {
        let Ok(Some(ty)) = cn.poll_frame_into(&mut p) else { break };
        if let Some(hs) = h.hs.as_mut() {
            let mut out = Vec::new();
            match hs.on_frame(ty, &p, &mut out) {
                Ok(None) => {
                    if !out.is_empty() && cn.send(&out).is_err() {
                        h.lost();
                        break;
                    }
                }
                Ok(Some(_)) => {
                    h.hs = None;
                    proto::simple(&mut out, proto::req::INFO);
                    proto::simple(&mut out, proto::req::SUBSCRIBE);
                    if cn.send(&out).is_err() {
                        h.lost();
                        break;
                    }
                    h.state = HostState::Live;
                }
                Err(_) => {
                    h.auth_failed();
                    break;
                }
            }
            continue;
        }
        match ty {
            resp::DIRECTORY => {
                let _ = h.dir.on_directory(&p);
                if !h.prefilled {
                    prefill(h);
                }
            }
            resp::LIVE => {
                if let Ok(t) = h.dir.on_live(&p) {
                    h.last_t = t;
                    h.have = true;
                    h.live_seen = true;
                    push_hist(h);
                }
            }
            resp::RESULT => on_result(h, &p),
            resp::PROCS => h.on_top(&p),
            resp::INFO => {
                h.info.set(&p);
                if let Some(iv) = h.info.num("interval") {
                    h.interval_s = iv.clamp(1.0, 3600.0) as u32;
                }
            }
            _ => {}
        }
    }
    h.frame_buf = p;
}

/// Ask for the last few minutes so the histories start full (the answer
/// replaces the rings in on_result).
fn prefill(h: &mut FHost) {
    h.prefilled = true;
    let mut names: Vec<String> = PREFILL_NAMES.iter().map(|s| s.to_string()).collect();
    for g in gpus_of(&h.info) {
        names.push(format!("{}.u", g.prefix));
        names.push(format!("{}.pw", g.prefix));
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let step = h.interval_s;
    let end = sys::now();
    let mut b = Vec::new();
    proto::encode_query(&mut b, end - PREFILL_SAMPLES * step as i64, end, step, &names);
    if let Some(cn) = h.conn.as_mut() {
        let _ = cn.send(&b);
    }
}

fn on_result(h: &mut FHost, payload: &[u8]) {
    let Ok(r) = proto::decode_result(payload) else { return };
    let gpu_u: Vec<String> = gpus_of(&h.info).map(|g| format!("{}.u", g.prefix)).collect();
    h.h_cpu.clear();
    h.h_ram.clear();
    h.h_watts.clear();
    h.h_gpu.iter_mut().for_each(Hist::clear);
    for i in 0..r.nb as usize {
        let lk = r.at(i);
        h.h_cpu.push(lk("cpu"));
        for (gi, hg) in h.h_gpu.iter_mut().enumerate() {
            hg.push(gpu_u.get(gi).and_then(|n| lk(n)));
        }
        h.h_ram.push(ram_pct(&lk));
        h.h_watts.push(power_of(&h.info, &lk).total);
    }
    // the newest live value, so the rings end where the meters are
    if h.have {
        push_hist(h);
    }
    h.filled = true;
}

/// Append the current values to the host's history rings.
fn push_hist(h: &mut FHost) {
    let d = &h.dir;
    h.h_cpu.push(d.get("cpu"));
    let gpu_u: Vec<Option<f64>> = gpus_of(&h.info).map(|g| d.get(&sf!(32, "{}.u", g.prefix))).collect();
    for (i, hg) in h.h_gpu.iter_mut().enumerate() {
        hg.push(gpu_u.get(i).copied().flatten());
    }
    h.h_ram.push(ram_pct(&|n| d.get(n)));
    h.h_watts.push(power_of(&h.info, &|n| d.get(n)).total);
}

fn ram_pct(look: super::Look) -> Option<f64> {
    let u = look("mem.used")?;
    let t = look("mem.total")?;
    (t > 0.0).then(|| 100.0 * u / t)
}

// ---------------------------------------------------------------- drawing

fn t() -> btheme::Theme {
    btheme::cur()
}
fn st_(k: Ink) -> Style {
    Style::ink(k)
}
fn title_st() -> Style {
    Style { fg: t().title, bold: true, ..Style::PLAIN }
}
fn hi_st() -> Style {
    Style { fg: t().hi_fg, bold: true, ..Style::PLAIN }
}
fn gtext() -> Style {
    st_(t().graph_text)
}
fn warn_st() -> Style {
    st_(t().available.e)
}
fn pct_style(p: Option<f64>) -> Style {
    match p {
        Some(v) => st_(t().cpu.at(v / 100.0)),
        None => st_(t().inactive_fg),
    }
}

fn box_ink(i: usize) -> Ink {
    let th = t();
    match i % 4 {
        0 => th.cpu_box,
        1 => th.mem_box,
        2 => th.net_box,
        _ => th.proc_box,
    }
}

const SUPERSCRIPT: [&str; 9] = ["¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"];

/// Smallest card that shows CPU, RAM and the info line (border included):
/// below it the view scrolls instead of squeezing the cards.
pub const CARD_MIN: usize = 5;

/// Cards in a grid: `cols` per row, `rows` rows in all, `vis` of them on
/// screen from row `first`; `avail` rows for the cards (the rest is the
/// footer). Scrolls when every row does not fit at CARD_MIN.
#[derive(Clone, Copy, Debug, Default)]
pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    pub vis: usize,
    pub first: usize,
    pub avail: usize,
    pub footer: bool,
}

impl Grid {
    pub fn scrolls(&self) -> bool {
        self.vis < self.rows
    }
    pub fn max_first(&self) -> usize {
        self.rows - self.vis
    }
    /// Height of visible row `ri` (rows share the space, the first ones get
    /// the remainder).
    pub fn row_h(&self, ri: usize) -> usize {
        if self.vis == 0 {
            return 0;
        }
        self.avail / self.vis + usize::from(ri < self.avail % self.vis)
    }
    /// Hosts above and below the visible rows.
    pub fn above(&self) -> usize {
        self.first * self.cols
    }
    pub fn below(&self, n: usize) -> usize {
        n.saturating_sub((self.first + self.vis) * self.cols)
    }
}

pub fn grid_for(w: usize, h: usize, n: usize, scroll: usize) -> Grid {
    // columns: in a short pane (under 24 rows) the hosts sit side by side,
    // as many as get 32 columns each, like the host view's strip; otherwise
    // two on wide screens, or when one column would leave boxes shorter
    // than their content
    let mut g = Grid { footer: h >= 12, ..Grid::default() };
    g.avail = if g.footer { h - 1 } else { h };
    g.cols = if n == 0 {
        1
    } else if h < 24 {
        (w / 32).clamp(1, n)
    } else if n >= 2 && (w >= 160 || (w >= 100 && g.avail / n < 6)) {
        2
    } else {
        1
    };
    g.rows = n.div_ceil(g.cols);
    g.vis = g.rows;
    if g.rows > 0 && g.avail / g.rows < CARD_MIN {
        // a short pane that scrolls gets a footer row for the "more" counts
        if !g.footer && h >= 4 {
            g.footer = true;
            g.avail = h - 1;
        }
        g.vis = (g.avail / CARD_MIN).clamp(1, g.rows);
    }
    g.first = scroll.min(g.rows - g.vis);
    g
}

/// The whole fleet view: boxes in a grid, then the footer (or `status`).
/// Clickable things (cards, the footer's keys and "more" counts) go to `hits`.
pub(crate) fn draw(f: &mut Fleet, s: &mut Screen, status: &str, mut hits: Option<&mut Hits>) {
    btop::set_bare(false);
    let nv = f.hosts.iter().filter(|h| !h.dup).count();
    let g = grid_for(s.w, s.h, nv, f.scroll);
    f.grid = g;
    f.scroll = g.first;
    let vis: Vec<(usize, &FHost)> = f.hosts.iter().filter(|h| !h.dup).enumerate().collect();
    let mut y = 0;
    for vi in 0..g.vis {
        let ri = g.first + vi;
        let bh = g.row_h(vi);
        let first = ri * g.cols;
        let in_row = g.cols.min(nv - first);
        let mut x = 0;
        for ci in 0..in_row {
            let bw = s.w / in_row + usize::from(ci < s.w % in_row);
            let (i, h) = vis[first + ci];
            host_box(s, Rect { x, y, w: bw, h: bh }, h, i);
            if let Some(ht) = hits.as_deref_mut() {
                ht.add(x, y, bw, bh, Act::Host(h.idx));
            }
            x += bw;
        }
        y += bh;
    }
    if g.footer {
        let fy = s.h - 1;
        let up = g.above();
        let down = g.below(nv);
        // only while there is something to scroll to; kept in view (the
        // other hints, or a status message, give way to them)
        let ab = if up > 0 { sf!(24, "▲ {up} more") } else { sf!(24, "") };
        let bb = if down > 0 { sf!(24, "▼ {down} more") } else { sf!(24, "") };
        let more = [Hint::act(&ab, Act::Nav(Nav::PageUp)), Hint::act(&bb, Act::Nav(Nav::PageDown))];
        if !status.is_empty() {
            let segs = [Hint::new(status).styled(warn_st()), more[0], more[1]];
            super::input::hint_line(s, fy, s.w, &segs, 1, hits);
        } else {
            let nb = sf!(24, "1-{} open a host", f.hosts.len().clamp(1, 9));
            let hb = sf!(24, "{nv} hosts");
            // past the fleet's MAX_HOSTS: counted, never shown
            let mb = if f.extra > 0 { sf!(32, "+{} not shown", f.extra) } else { sf!(32, "") };
            let segs = [Hint::new("q quits"), Hint::act("f host view", Act::Key(b'f')), Hint::new(&nb), Hint::new(&hb), Hint::new(&mb), more[0], more[1]];
            super::input::hint_line(s, fy, s.w, &segs, segs.len() - 2, hits);
        }
    }
    paint_theme(s);
}

fn state_label(h: &FHost) -> (super::SBuf<64>, bool) {
    let now = sys::mono_ns();
    match h.state {
        HostState::Live if h.have && h.live_seen => {
            let age = now.saturating_sub(h.last_frame_ns) / 1_000_000_000;
            if age > 2 * h.interval_s as u64 { (sf!(64, "{age}s ago"), true) } else { (sf!(64, "live"), false) }
        }
        HostState::Live if h.have => (sf!(64, "reconnected · waiting…"), true),
        HostState::Live => (sf!(64, "loading…"), false),
        HostState::Connecting => (sf!(64, "connecting…"), false),
        HostState::AuthFailed => (sf!(64, "auth failed"), true),
        HostState::Idle => (if h.have { sf!(64, "paused") } else { sf!(64, "") }, false),
        HostState::Down => {
            let secs = h.reconnect_at_ns.saturating_sub(now).div_ceil(1_000_000_000);
            let secs = secs.max(1);
            (if h.have { sf!(64, "lost · retrying in {secs}s") } else { sf!(64, "unreachable, retrying in {secs}s") }, true)
        }
    }
}

fn host_box(s: &mut Screen, r: Rect, h: &FHost, i: usize) {
    if r.w < 4 || r.h < 2 {
        return;
    }
    let col = box_ink(i);
    btop::frame(s, r, col);
    let num = SUPERSCRIPT.get(h.idx).copied().unwrap_or("");
    let name = h.label();
    let name = super::cut(&name, r.w.saturating_sub(6));
    let mut x = 2;
    x += tag(s, r, x, 0, col, &[(num, hi_st()), (name, title_st())], false);
    let (sl, warn) = state_label(h);
    let pw = if h.have { power_of(&h.info, &|n| h.dir.get(n)).total } else { None };
    let mut end = r.w - 1;
    if let Some(w) = pw {
        let txt = sf!(24, "↯{}", watts_str(w));
        if end > x + ulen(&txt) + 4 {
            end = end.saturating_sub(tag_r(s, r, end, 0, col, &[(&txt, warn_st())], false));
        }
    }
    // battery, as the host view shows it: BAT▼ 82% with a short meter
    if h.have
        && let Some(bp) = h.dir.get("batt")
    {
        let charging = h.dir.get("ac").unwrap_or(0.0) > 0.0;
        let sym = if bp >= 99.5 && charging {
            "■"
        } else if charging {
            "▲"
        } else {
            "▼"
        };
        let bt = sf!(24, "BAT{sym} {bp:.0}%", bp = zf(bp));
        let bst = if bp < 20.0 && !charging { warn_st() } else { title_st() };
        let mw = 8;
        if end > x + ulen(&bt) + mw + 3 + 12 {
            let w = ulen(&bt) + 1 + mw + 2;
            let bx = end - w;
            tag(s, r, bx, 0, col, &[(&bt, bst)], false);
            let mx = bx + 1 + ulen(&bt);
            // the meter sits inside the tag, before its closing corner
            s.put(r.x + mx, r.y, ' ', Style::PLAIN);
            graph::meter(s, r.x + mx + 1, r.y, mw, Some(bp), graph::MeterOpts { grad: t().cpu, empty: t().meter_bg, reverse: true });
            s.put(r.x + mx + 1 + mw, r.y, '┌', st_(col));
            end = bx;
        } else if end > x + ulen(&bt) + 4 + 12 {
            end = end.saturating_sub(tag_r(s, r, end, 0, col, &[(&bt, bst)], false));
        }
    }
    if !sl.is_empty() && end > x + ulen(&sl) + 3 {
        tag_r(s, r, end, 0, col, &[(&sl, if warn { warn_st() } else { gtext() })], false);
    }
    // bottom border: CPU model
    if let Some(model) = h.info.get("cpu")
        && r.h > 2
        && super::privacy() < 2
    {
        let ml = model.len().min(r.w.saturating_sub(8));
        if ml > 4 {
            tag(s, r, 2, r.h - 1, col, &[(super::cut(model, ml), gtext())], true);
        }
    }
    let in_ = Reg { r }.sub(1, 1, r.w - 2, r.h - 2);
    if in_.r.w == 0 || in_.r.h == 0 {
        return;
    }
    if !h.have {
        let msg = if sl.is_empty() { "waiting…" } else { &sl };
        let m = super::cut(msg, in_.r.w);
        in_.text(s, in_.r.w.saturating_sub(ulen(m)) / 2, in_.r.h / 2, m, if warn { warn_st() } else { gtext() });
        return;
    }
    body(s, in_, h);
}

fn body(s: &mut Screen, in_: Reg, h: &FHost) {
    let d = &h.dir;
    let gpus: Vec<_> = gpus_of(&h.info).collect();
    let ng_all = gpus.len();
    // rows by priority: CPU, RAM, info, first GPU, more GPUs
    let has_ram = d.has("mem.total");
    let mut left = in_.r.h.saturating_sub(1); // cpu
    let ram_on = has_ram && left > 0;
    if ram_on {
        left -= 1;
    }
    let info_on = left > 0;
    if info_on {
        left -= 1;
    }
    let want_gpu = ng_all.min(MAX_GPU_ROWS).min(left);
    left -= want_gpu;
    let mut y = 0;
    // spare rows: CPU history above the meters, GPU mirrored below it
    if left >= 2 {
        let gh = left;
        let w = in_.r.w;
        let mirror = want_gpu > 0 && gh >= 4;
        // a divider row between CPU (growing up) and GPU (growing down) when
        // there is room, so an idle GPU half does not read as empty CPU space
        let divider = mirror;
        let body_h = if divider { gh - 1 } else { gh };
        let up_h = if mirror { body_h - body_h / 2 } else { gh };
        let down_y = if divider { up_h + 1 } else { up_h };
        let o = graph::Opts { grad: t().cpu, ..graph::Opts::default() };
        in_.graph_at(s, 0, 0, w, up_h, &h.h_cpu, o);
        if mirror {
            in_.graph_at(s, 0, down_y, w, gh - down_y, &h.h_gpu[0], graph::Opts { dir: graph::Dir::Down, ..o });
        }
        if divider {
            let line = "─".repeat(w);
            in_.text(s, 0, up_h, &line, st_(t().div_line));
            in_.text(s, 1, up_h, " ▲ cpu ", gtext());
            if w >= 20 {
                in_.text(s, w - 8, up_h, " gpu ▼ ", gtext());
            }
        } else {
            // labels over the graph's left edge
            in_.text(s, 0, 0, "cpu", gtext());
            if mirror {
                in_.text(s, 0, gh - 1, "gpu", gtext());
            }
        }
        y = gh;
    }
    // CPU ■■■■■■ 42% ⣀⣤⣶ 66°C
    {
        let right = d.get("t.cpu").map_or(sf!(16, ""), |c| sf!(16, "{c:.0}°C", c = zf(c)));
        meter_row(s, in_.sub(0, y, in_.r.w, 1), "CPU", d.get("cpu"), &h.h_cpu, &right, t().cpu);
        y += 1;
    }
    for (gi, g) in gpus.iter().take(want_gpu).enumerate() {
        let pre = g.prefix;
        let amd = g.kind == GpuKind::Amd;
        let used = d.get(&sf!(32, "{pre}.{}", if amd { "vram" } else { "mem" }));
        let total = d.get(&sf!(32, "{pre}.{}", if amd { "vramt" } else { "memt" }));
        let right = match (used, total) {
            (Some(u), Some(tt)) if tt > 0.0 => sf!(40, "{}/{}", human(u * 1048576.0, ""), human(tt * 1048576.0, "")),
            _ => sf!(40, ""),
        };
        let label = if ng_all > 1 { sf!(8, "GPU{gi}") } else { sf!(8, "GPU") };
        meter_row(s, in_.sub(0, y, in_.r.w, 1), &label, d.get(&sf!(32, "{pre}.u")), &h.h_gpu[gi], &right, t().cpu);
        y += 1;
    }
    if ram_on {
        ram_row(s, in_.sub(0, y, in_.r.w, 1), d);
        y += 1;
    }
    if info_on {
        info_row(s, in_.sub(0, y, in_.r.w, 1), h);
    }
}

/// "LBL ■■■■■■ 42% ⣀⣤⣶ right": label, meter, %, optional history, right text
/// (dropped first when narrow).
fn meter_row(s: &mut Screen, g: Reg, label: &str, pct: Option<f64>, hist: &Hist, right_in: &str, grad: Grad) {
    let w = g.r.w;
    let lw = ulen(label).max(3) + 1;
    let pt = pct.map_or(sf!(8, "n/a"), |p| sf!(8, "{p:.0}%", p = zf(p)));
    if w < lw + 5 {
        g.text(s, 0, 0, label, Style::BOLD);
        g.text_r(s, w, 0, &pt, pct_style(pct));
        return;
    }
    let right = if w < lw + 5 + 4 + ulen(right_in) + 1 { "" } else { right_in };
    let rw = if right.is_empty() { 0 } else { ulen(right) + 1 };
    let room = w - lw - 5 - rw;
    let spark = if room >= 24 { room / 3 } else { 0 };
    let mw = room.saturating_sub(if spark > 0 { spark + 1 } else { 0 });
    g.text(s, 0, 0, label, Style::BOLD);
    if mw > 0 {
        g.meter_g(s, lw, 0, mw, pct, grad);
    }
    g.text_r(s, lw + mw + 5, 0, &pt, pct_style(pct));
    if spark > 0 {
        g.graph_at(s, lw + mw + 6, 0, spark, 1, hist, graph::Opts { top: 100.0, color: ColorBy::Value, grad, baseline: Some(t().inactive_fg), ..graph::Opts::default() });
    }
    if !right.is_empty() {
        g.text_r(s, w, 0, right, Style::PLAIN);
    }
}

/// RAM ■■■■■■■■ 33% 20.4G/62.7G with app / wired / comp / cache stacked.
fn ram_row(s: &mut Screen, g: Reg, d: &Dir) {
    let Some(total) = d.get("mem.total") else { return };
    let comp_name = if d.has("mem.comp") {
        Some("mem.comp")
    } else if d.has("zram.mem") {
        Some("zram.mem")
    } else {
        None
    };
    let mut v = [d.get("mem.app").unwrap_or(0.0), d.get("mem.wired").unwrap_or(0.0), comp_name.and_then(|c| d.get(c)).unwrap_or(0.0), 0.0];
    // hosts without the split: everything used is "app"
    if v[0] == 0.0 && v[1] == 0.0 {
        v[0] = d.get("mem.used").unwrap_or(0.0);
    }
    let free = d.get("mem.free").unwrap_or(0.0);
    let rest = (total - v[0] - v[1] - v[2] - free).max(0.0);
    v[3] = d.get("mem.cache").unwrap_or(rest).min(rest);
    let used = v[0] + v[1] + v[2];
    let pct = 100.0 * used / total.max(1.0);
    let w = g.r.w;
    let mut right = sf!(40, "{}/{}", human(used * 1048576.0, ""), human(total * 1048576.0, ""));
    if w < 4 + 5 + 4 + ulen(&right) + 1 {
        right = sf!(40, "");
    }
    let rw = if right.is_empty() { 0 } else { ulen(&right) + 1 };
    g.text(s, 0, 0, "RAM", Style::BOLD);
    let bw = w.saturating_sub(4 + 5 + rw);
    let inks = btop::mem_inks();
    if bw > 0 {
        let (mut acc, mut drawn) = (0.0, 0);
        for k in 0..4 {
            acc += v[k];
            let upto = ((acc / total).clamp(0.0, 1.0) * bw as f64).round() as usize;
            while drawn < upto {
                g.put(s, 4 + drawn, 0, '■', st_(inks[k]));
                drawn += 1;
            }
        }
        while drawn < bw {
            g.put(s, 4 + drawn, 0, '■', st_(t().meter_bg));
            drawn += 1;
        }
    }
    if w >= 4 + bw + 5 {
        g.text_r(s, 4 + bw + 5, 0, &sf!(8, "{pct:.0}%", pct = zf(pct)), pct_style(Some(pct)));
    }
    if !right.is_empty() {
        g.text_r(s, w, 0, &right, Style::PLAIN);
    }
}

/// "▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8", parts that do not
/// fit are left out.
fn info_row(s: &mut Screen, g: Reg, h: &FHost) {
    let d = &h.dir;
    let mut parts: Vec<super::SBuf<48>> = Vec::new();
    // network: physical interfaces only (as the main view's totals)
    let (mut rx, mut tx, mut any_net) = (0.0, 0.0, false);
    let mut disk: Option<f64> = None;
    let mut tmax: Option<f64> = None;
    for name in &d.names {
        let b = name.as_bytes();
        if name.starts_with("n.") {
            let is_rx = name.ends_with(".rx");
            if (!is_rx && !name.ends_with(".tx")) || name.len() < 5 {
                continue;
            }
            let kind = h.info.get2("if.", &name[2..name.len() - 3]).unwrap_or("");
            if kind != "ether" && kind != "wifi" {
                continue;
            }
            let Some(v) = d.get(name) else { continue };
            any_net = true;
            if is_rx {
                rx += v * 1024.0;
            } else {
                tx += v * 1024.0;
            }
        } else if name.starts_with("d.") && name.ends_with(".u") {
            if let Some(u) = d.get(name) {
                disk = Some(disk.unwrap_or(0.0).max(u));
            }
        } else if (name.starts_with("t.") || (b.len() > 3 && b[1].is_ascii_digit() && name.ends_with(".t")))
            && let Some(c) = d.get(name).filter(|&c| c > 0.0 && c < 150.0)
        {
            tmax = Some(tmax.unwrap_or(0.0).max(c));
        }
    }
    if any_net {
        parts.push(sf!(48, "▼{} ▲{}", human(rx, "/s"), human(tx, "/s")));
    }
    if let Some(u) = disk {
        parts.push(sf!(48, "disk {u:.0}%", u = zf(u)));
    }
    if let Some(c) = tmax {
        parts.push(sf!(48, "max {c:.0}°C", c = zf(c)));
    }
    if let Some(l) = d.get("load1") {
        parts.push(sf!(48, "load {l:.1}", l = zf(l)));
    }
    // coding agents: active sessions and tokens per minute (src/agents)
    let ses = d.get("ses").unwrap_or(0.0);
    let tok: f64 = ["tok.in", "tok.out", "tok.cache_r", "tok.cache_w"].iter().filter_map(|n| d.get(n)).sum();
    if ses > 0.0 || tok > 0.0 {
        parts.push(sf!(48, "agents {:.0} {}tok/m", zf(ses), crate::agents::report::count(tok)));
    }
    // the busiest process (its name hidden at privacy 2)
    if !h.top_name.is_empty()
        && let Some(cpu) = h.top_cpu
    {
        parts.push(if super::privacy() >= 2 { sf!(48, "top {:.0}%", zf(cpu)) } else { sf!(48, "top {} {:.0}%", h.top_name, zf(cpu)) });
    }
    let mut x = 0;
    for (i, p) in parts.iter().enumerate() {
        let sep = if i > 0 { 3 } else { 0 };
        if x + sep + ulen(p) > g.r.w {
            continue;
        }
        if i > 0 && x > 0 {
            x += g.text(s, x, 0, " · ", gtext());
        }
        x += g.text(s, x, 0, p, Style::PLAIN);
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_host(f: &mut Fleet, i: usize, kind: u8) {
        let h = &mut f.hosts[i];
        if kind == b'x' {
            h.state = HostState::Down;
            h.reconnect_at_ns = sys::mono_ns() + 4_000_000_000;
            return;
        }
        let names = ["cpu", "load1", "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app", "mem.wired", "mem.comp", "mem.cache", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "g0.pl", "p.pkg", "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx"];
        h.dir.set_all(names.iter().map(|&n| (n, 1)));
        for (k, v) in h.dir.vals.iter_mut().enumerate() {
            *v = (5 + (k * 37) % 90) as i64;
        }
        h.dir.vals[3] = 64000;
        h.info.set(if kind == b'g' { b"host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n" } else { b"host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n" });
        h.have = true;
        h.live_seen = true;
        h.state = HostState::Live;
        h.last_frame_ns = sys::mono_ns();
        for _ in 0..300 {
            push_hist(h);
        }
    }

    fn hosts(list: &[(&str, &str)]) -> Vec<CfgHost> {
        list.iter().map(|&(n, a)| CfgHost { name: n.into(), addr: a.into(), token: String::new() }).collect()
    }

    #[test]
    fn fleet_layout_writes_stay_inside_the_screen_at_every_size() {
        let hs = hosts(&[("local", "/nonexistent"), ("gpu-box", "127.0.0.1:1"), ("nas", "127.0.0.1:2"), ("away", "127.0.0.1:3")]);
        let mut f = Fleet::new(&hs);
        fake_host(&mut f, 0, b'g');
        fake_host(&mut f, 1, b'g');
        f.hosts[1].info.set(b"host=gpu-box2\ngpu.g0=RTX 3090\n");
        fake_host(&mut f, 2, b'n');
        fake_host(&mut f, 3, b'x');
        let mut s = Screen::default();
        for (w, h) in [(200, 55), (120, 40), (80, 24), (40, 60), (60, 40), (30, 20), (20, 5), (160, 12), (100, 10)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            draw(&mut f, &mut s, "", None);
            assert_eq!(s.clipped, 0, "fleet clipped at {w}x{h}");
        }
    }

    #[test]
    fn fleet_sends_no_request_but_hello_while_a_reconnect_is_authenticating() {
        // regression: after a reconnect `have` and `info` were still set, so
        // the 5 s top-process request went out mid-handshake; a daemon with
        // auth = required refused it, and the card stuck at "auth failed"
        use std::io::Read;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let mut f = Fleet::new(&hosts(&[("gpu-box", &addr)]));
        let h = &mut f.hosts[0];
        h.info.set(b"host=gpu-box\nprocs=cpu,mem\n");
        h.have = true;
        h.established(Stream::Tcp(std::net::TcpStream::connect(&addr).unwrap()));
        assert_eq!(h.state, HostState::Connecting);
        f.open = true;
        f.tick();
        let (mut srv, _) = l.accept().unwrap();
        srv.set_read_timeout(Some(std::time::Duration::from_millis(200))).unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 256];
        while let Ok(n) = srv.read(&mut b) {
            if n == 0 {
                break;
            }
            got.extend_from_slice(&b[..n]);
        }
        let mut hello = Vec::new();
        crate::auth::ClientHs::hello(&mut hello);
        assert_eq!(got, hello, "only the hello frame before authenticating");
    }

    #[test]
    fn fleet_hides_a_host_that_reports_the_same_name_as_an_earlier_one() {
        let hs = hosts(&[("local", "/x"), ("mac", "/y")]);
        let mut f = Fleet::new(&hs);
        f.hosts[0].info.set(b"host=mac\n");
        f.hosts[1].info.set(b"host=mac\n");
        f.mark_dups();
        assert!(!f.hosts[0].dup && f.hosts[1].dup);
    }

    #[test]
    fn fleet_the_top_process_name_is_cut_to_32_bytes_on_a_character_boundary() {
        // regression (RC1): Zig's 32-byte top_name overran for 20 × "Ä";
        // here the name was cut to 32 characters only (up to 128 bytes)
        let hs = hosts(&[("local", "/x")]);
        let mut f = Fleet::new(&hs);
        let h = &mut f.hosts[0];
        let cases = [
            ("Ä".repeat(20), "Ä".repeat(16)),  // 2-byte: 32 bytes exactly
            ("€".repeat(20), "€".repeat(10)),  // 3-byte: 30, not 33
            ("😀".repeat(9), "😀".repeat(8)), // 4-byte: 32
            ("a".repeat(40), "a".repeat(32)),
            ("x".repeat(31) + "Ä", "x".repeat(31)), // a character straddling byte 32
            ("short Ä".to_string(), "short Ä".to_string()),
        ];
        for (name, want) in cases {
            let p = format!("sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t{name}\t\n");
            h.on_top(p.as_bytes());
            assert_eq!(h.top_name, want);
        }
    }

    #[test]
    fn fleet_duplicate_hosts_do_not_depend_on_which_info_frame_arrives_first() {
        // regression (RC3, Zig): the later entry's info arriving first left
        // both shown; a hidden host also drops its reconnect
        let hs = hosts(&[("local", "/x"), ("mac", "/y"), ("other", "/z")]);
        let names: [&[u8]; 3] = [b"host=mac\n", b"host=mac\n", b"host=gpu-box\n"];
        for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0], [1, 2, 0]] {
            let mut f = Fleet::new(&hs);
            let mut peers = Vec::new();
            for h in &mut f.hosts {
                let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
                h.established(Stream::Unix(a));
                peers.push(b);
            }
            f.hosts[1].reconnect_at_ns = 1;
            for i in order {
                f.hosts[i].info.set(names[i]);
                f.mark_dups();
            }
            assert!(!f.hosts[0].dup && f.hosts[1].dup && !f.hosts[2].dup);
            assert!(f.hosts[1].conn.is_none() && f.hosts[1].reconnect_at_ns == 0);
            assert!(f.hosts[0].conn.is_some() && f.hosts[2].conn.is_some());
        }
    }

    /// Regression: a 4-byte `n.tx` / `n.rx` from a daemon sliced past its end.
    #[test]
    fn fleet_survives_short_series_names() {
        let hs = hosts(&[("local", "/nonexistent")]);
        let mut f = Fleet::new(&hs);
        fake_host(&mut f, 0, b'g');
        let h = &mut f.hosts[0];
        let names = ["cpu", "n.rx", "n.tx", "d.u", "g0.u", "fs.size", "n.rxtot"];
        h.dir.set_all(names.iter().map(|&n| (n, 1)));
        h.info.set(b"host=x\nif.=ether\ngpu.=x\nboot=-1e300\n");
        let mut s = Screen::default();
        for (w, ht) in [(120, 40), (50, 20), (23, 9)] {
            s.resize(w, ht);
            s.clear();
            draw(&mut f, &mut s, "", None);
        }
    }

    #[test]
    fn fleet_a_reconnected_host_is_not_live_before_its_first_live_frame() {
        // regression: established() marked the host live with the old values
        let hs = hosts(&[("gpu-box", "127.0.0.1:1")]);
        let mut f = Fleet::new(&hs);
        fake_host(&mut f, 0, b'g');
        let h = &mut f.hosts[0];
        assert_eq!(&*state_label(h).0, "live");
        let (a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
        h.lost();
        h.established(Stream::Unix(a));
        let (t, warn) = state_label(h);
        assert_ne!(&*t, "live");
        assert!(warn);
        // a live frame (t = 1, no values)
        let mut fr = vec![11, 0, 0, 0, resp::LIVE];
        fr.extend_from_slice(&1i64.to_le_bytes());
        fr.extend_from_slice(&0u16.to_le_bytes());
        std::io::Write::write_all(&mut b, &fr).unwrap();
        assert!(matches!(h.conn.as_mut().unwrap().fill(1000), Ok(true)));
        drain(h);
        assert_eq!(&*state_label(h).0, "live");
    }

    #[test]
    fn fleet_tries_every_address_of_a_host_not_only_the_first() {
        // regression: fleet used the first lookup result only; a name
        // resolving to ::1 first failed while the daemon listened on 127.0.0.1
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let hs = hosts(&[("x", "localhost:1")]);
        let mut f = Fleet::new(&hs);
        f.open = true;
        let h = &mut f.hosts[0];
        // a closed port on ::1 (or no IPv6 at all), then the listener
        h.addrs = vec![SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)), SocketAddr::from(([127, 0, 0, 1], port))];
        h.addr_i = 0;
        h.state = HostState::Connecting;
        h.connect_next();
        let until = sys::mono_ns() + 3_000_000_000;
        let mut pfds = Vec::new();
        while f.hosts[0].conn.is_none() && f.hosts[0].state != HostState::Down && sys::mono_ns() < until {
            pfds.clear();
            f.fds(&mut pfds);
            if pfds.is_empty() {
                break;
            }
            super::super::poll_fds(&mut pfds, 100);
            f.handle(&pfds);
        }
        let h = &f.hosts[0];
        assert!(h.conn.is_some());
        // connected; the protocol 2 handshake (`a`) waits for the daemon
        assert_eq!(h.state, HostState::Connecting);
        assert!(h.hs.is_some());
        assert_eq!(h.addr_i, 1);
    }

    #[test]
    fn fleet_lookups_run_off_the_ui_thread_and_resolve_numeric_hosts() {
        let hs = hosts(&[("a", "127.0.0.1:1"), ("b", "127.0.0.1:2")]);
        let mut f = Fleet::new(&hs);
        f.open();
        let until = sys::mono_ns() + 5_000_000_000;
        let mut pfds = Vec::new();
        while (f.hosts[0].state != HostState::Down || f.hosts[1].state != HostState::Down) && sys::mono_ns() < until {
            pfds.clear();
            f.fds(&mut pfds);
            super::super::poll_fds(&mut pfds, 20);
            f.handle(&pfds);
            f.tick();
        }
        // port 1 and 2 on localhost refuse: both down, lookups done
        assert_eq!(f.hosts[0].state, HostState::Down);
        assert!(f.hosts[0].res.is_none());
        // closing with a lookup in flight abandons it
        f.hosts[1].reconnect_at_ns = 1;
        f.tick();
        f.close();
        assert!(f.hosts[1].res.is_none());
    }

    fn screen_line(s: &Screen, y: usize) -> String {
        s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect()
    }

    #[test]
    fn fleet_scroll_math_every_host_reachable_cards_never_squeezed() {
        let sizes = [(40, 80), (80, 24), (120, 40), (200, 60), (50, 100), (60, 40), (100, 10), (30, 5)];
        for n in [1usize, 16, 40, 100] {
            for (w, h) in sizes {
                let g0 = grid_for(w, h, n, 0);
                assert!(g0.vis >= 1 && g0.vis <= g0.rows);
                assert!(g0.rows * g0.cols >= n && (g0.rows - 1) * g0.cols < n);
                // the rows shown share the space exactly
                let sum: usize = (0..g0.vis).map(|r| g0.row_h(r)).sum();
                assert_eq!(g0.avail, sum);
                if g0.scrolls() {
                    // scrolling instead of squeezing: every card gets CARD_MIN
                    if g0.avail >= CARD_MIN {
                        assert!(g0.row_h(g0.vis - 1) >= CARD_MIN);
                    }
                    assert!(g0.footer); // the "more" counts have a row
                    assert_eq!(g0.above(), 0);
                    assert!(g0.below(n) > 0);
                    // scrolled to the end: the last host is shown, nothing below
                    let ge = grid_for(w, h, n, 1 << 20);
                    assert_eq!(ge.first, ge.rows - ge.vis);
                    assert_eq!(ge.below(n), 0);
                    assert!(ge.above() > 0);
                    // above + shown + below = every host, at every offset
                    for sc in 0..=ge.first {
                        let g = grid_for(w, h, n, sc);
                        let shown = n.min((g.first + g.vis) * g.cols) - g.first * g.cols;
                        assert_eq!(n, g.above() + shown + g.below(n));
                    }
                } else {
                    assert_eq!(g0.below(n), 0);
                    if g0.avail >= CARD_MIN * g0.rows {
                        assert!(g0.row_h(g0.vis - 1) >= CARD_MIN);
                    }
                }
            }
        }
        // one host never scrolls; a hundred do where one column holds few
        assert!(!grid_for(80, 24, 1, 0).scrolls());
        assert!(!grid_for(200, 60, 16, 0).scrolls());
        let g = grid_for(80, 24, 100, 0);
        assert_eq!(g.cols, 1);
        assert_eq!(g.vis, 4); // 23 rows / 5
        assert_eq!(grid_for(80, 24, 100, 99).first, 96);
        assert_eq!(grid_for(200, 60, 100, 0).cols, 2);
    }

    #[test]
    fn fleet_scrolls_past_16_hosts_counts_only_when_there_is_more_cards_clickable() {
        let list: Vec<CfgHost> = (0..100).map(|i| CfgHost { name: format!("h{i}"), addr: "/nonexistent".into(), token: String::new() }).collect();
        for n in [1usize, 16, 40, 100] {
            let mut f = Fleet::new(&list[..n]);
            assert_eq!(f.extra, 0);
            for i in 0..n {
                fake_host(&mut f, i, [b'g', b'n', b'x'][i % 3]);
            }
            let mut s = Screen::default();
            for (w, h) in [(40, 80), (80, 24), (120, 40), (200, 60)] {
                s.resize(w, h);
                let mut sc = 0;
                loop {
                    f.scroll = sc;
                    s.clear();
                    s.clipped = 0;
                    let mut hits = Hits::default();
                    draw(&mut f, &mut s, "", Some(&mut hits));
                    assert_eq!(s.clipped, 0);
                    let g = f.grid;
                    let foot = screen_line(&s, s.h - 1);
                    // no misleading UI: a count only when it scrolls somewhere
                    assert_eq!(g.above() > 0, foot.contains('▲'), "{foot}");
                    assert_eq!(g.below(n) > 0, foot.contains('▼'), "{foot}");
                    assert!(!foot.contains("not shown"));
                    // the top-left card is the first host of the first row shown
                    assert_eq!(hits.at(1, 1), Some(Act::Host(g.first * g.cols)));
                    if g.below(n) > 0 {
                        assert!(hits.has(Act::Nav(Nav::PageDown)));
                    }
                    if g.above() > 0 {
                        assert!(hits.has(Act::Nav(Nav::PageUp)));
                    }
                    // a hint is clickable exactly when it is shown whole
                    assert_eq!(foot.contains("f host view"), hits.has(Act::Key(b'f')));
                    if (sc >= g.first && sc > 0) || !g.scrolls() {
                        break;
                    }
                    sc += 1;
                }
                if n == 100 {
                    assert!(f.grid.scrolls());
                }
            }
        }
    }

    #[test]
    fn fleet_footer_counts_hosts_past_the_ones_it_can_show() {
        // regression: hosts past the cap were dropped without a word
        let list: Vec<CfgHost> = (0..MAX_HOSTS + 4).map(|_| CfgHost { name: "h".into(), addr: "/nonexistent".into(), token: String::new() }).collect();
        let mut f = Fleet::new(&list);
        assert_eq!(f.extra, 4);
        let mut s = Screen::default();
        s.resize(200, 60);
        s.clear();
        draw(&mut f, &mut s, "", None);
        assert!(screen_line(&s, s.h - 1).contains("+4 not shown"));
    }
}
