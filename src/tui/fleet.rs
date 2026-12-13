//! Fleet view: every host in the hosts table at once, one btop-style box
//! each. The view keeps its own connections (one per host, opened while it
//! is shown, separate from the main single-host connection) with the same
//! reconnect backoff as the main view, and a short in-memory history per
//! host from live frames.
//!
//! The agents (`a`) and jobs (`j`) views have fleet versions: while one is
//! shown, every host that tracks them is asked every 2 s over the same
//! connections, and the answers are merged into one list with a host
//! column (`agentsview::View::set_fleet`, `jobsview::View::set_fleet`).
//!
//! With more hosts than the cards fit, a table takes their place, and `e`
//! shows the energy, cost and tokens per host over a period (`table`).
use super::btop::{self, Ctx, Rect, Reg, st_, tag, tag_r};
use super::graph::{self, ColorBy, Grad};
use super::input::{Act, Hint, Hits, Nav};
use super::term::{Ink, Screen, Style};
use super::{Dir, GpuKind, Hist, Info, gpus_of, power_of, sf, short_gpu_name, ulen, watts_str};
use crate::config::Host as CfgHost;
use crate::proto::{self, Conn, Fill, Stream, resp};
use crate::sys;
use crate::sys::AsRawFd;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc;

/// Hosts the fleet view connects to and shows (more are counted in the
/// footer); the view scrolls when they do not fit.
pub const MAX_HOSTS: usize = 256;
const MAX_ADDRS: usize = 8;
const MAX_GPU_ROWS: usize = 2;
const PREFILL_SAMPLES: i64 = 300;
/// How often a fleet sub-view asks each host.
const SUB_EVERY_NS: u64 = 2_000_000_000;
/// A host's answer older than this is dropped from a fleet sub-view (the
/// host stopped answering: down, or lost its tracking).
const SUB_STALE_NS: u64 = 10_000_000_000;
const PREFILL_NAMES: [&str; 18] = [
    "cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg",
    "p.module", "p.module.gpu_soc", "p.module.cpu_cv", "p.module.5v",
];

/// The fleet's sub-view: the cards (or the table), every host's agents or
/// jobs, or the energy, cost and tokens per host over a period (`e`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Sub {
    #[default]
    Cards,
    Agents,
    Jobs,
    Period,
}

/// One host's last answer for a sub-view.
#[derive(Default)]
struct SubAnswer {
    /// the agents answer, in the zone shown (the jobs' are in `jobs_feed`)
    ans: Option<crate::proto::agents::Agents>,
    req_ns: u64,
    at_ns: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HostState {
    Idle,
    Connecting,
    Live,
    Down,
    /// the daemon refused our token, or wants one and we have none: not
    /// retried while the view is open (retries would hit its rate limit)
    AuthFailed,
    /// the daemon speaks another protocol version (its own): not retried
    Version(u32),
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
    pend: Option<TcpStream>,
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
    /// the busiest program was started from a home directory (privacy
    /// shows it as "process N")
    top_home: bool,
    top_cpu: Option<f64>,
    top_req_ns: u64,
    /// active alerts (daemons with `alerts=1`), asked for every 10 s
    alerts_active: usize,
    alerts_req_ns: u64,
    /// reusable buffer for incoming frames (avoids per-frame Vec allocation)
    frame_buf: Vec<u8>,
    /// last agents (`g`) and jobs (`j`) answers, for the fleet sub-views
    /// (the jobs answers are merged into `jobs_feed`, not kept raw)
    agents: SubAnswer,
    jobs: SubAnswer,
    jobs_feed: super::jobsview::Feed,
    /// a job's series (`k` answers; None: `E NoJobs`) for the fleet's job
    /// drill-down, handed to it after each read
    job_series: Vec<Option<proto::RFrame>>,
    /// a connection opened since the drill-down last looked: what it
    /// asked of this host on the old one never comes
    fresh_conn: bool,
    /// when the jobs' totals by label were last asked for (a long period)
    groups_req_ns: u64,
    /// the table's running jobs: when last asked (every 15 s)
    live_jobs_req_ns: u64,
    /// the period view: when its answers were last asked for (every 60 s),
    /// for the period starting at `period_start`
    period_req_ns: u64,
    period_start: i64,
    /// answers asked for and not come yet (headless dumps wait for them)
    pending: u8,
    /// the energy at the wall over the period asked for last
    energy: Option<table::Energy>,
    /// the agents' totals per period (name, tokens, cost, sessions), from
    /// the agents answer of `ag_at_ns`
    ag_periods: Vec<table::AgPeriod>,
    ag_at_ns: u64,
    /// the collector's copy of its history, while it does not answer
    /// (`[collector]` on this machine); read again every minute
    copy: Option<Box<CopyView>>,
    copy_at_ns: u64,
    /// found on the local network ([discovery] browse), not in `[hosts]`
    found: bool,
    /// found, wants a token and there is none for it: never connected
    no_token: bool,
    /// how to give it one (shown in its card)
    hint: [String; 2],
}

impl FHost {
    fn new(h: &CfgHost, idx: usize) -> FHost {
        FHost {
            name: h.name.clone(),
            addr: h.addr.clone(),
            token: h.token.clone(),
            hs: None,
            idx,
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
            top_home: false,
            top_cpu: None,
            top_req_ns: 0,
            alerts_active: 0,
            alerts_req_ns: 0,
            frame_buf: Vec::new(),
            agents: SubAnswer::default(),
            jobs: SubAnswer::default(),
            jobs_feed: Default::default(),
            job_series: Vec::new(),
            fresh_conn: false,
            groups_req_ns: 0,
            live_jobs_req_ns: 0,
            period_req_ns: 0,
            period_start: 0,
            pending: 0,
            energy: None,
            ag_periods: Vec::new(),
            ag_at_ns: 0,
            found: false,
            no_token: false,
            hint: Default::default(),
            copy: None,
            copy_at_ns: 0,
        }
    }
}

/// What the cards show of a host from the collector's copy.
pub(crate) struct CopyView {
    /// when the collector last pulled it, and how far its history goes
    pulled: i64,
    until: i64,
    /// the period start its energy was read for (0: none)
    period: i64,
}

impl FHost {
    /// The card shows the collector's copy: the host does not answer (its
    /// last live values, if any, are stale) and there is a copy.
    pub(crate) fn copy_shown(&self) -> bool {
        self.copy.is_some() && matches!(self.state, HostState::Down | HostState::AuthFailed | HostState::Version(_))
    }

    fn label(&self, privacy: u8) -> std::borrow::Cow<'_, str> {
        super::masked(privacy, 1, "host ", self.idx + 1, self.info.get("host").unwrap_or(&self.name))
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
        // the hello first, on every stream; a token over TCP only
        let token = if cn.stream().is_tcp() { self.token.as_str() } else { "" };
        match crate::auth::client_hs(token) {
            Ok(mut hs) => {
                hs.first_frame(&mut b);
                self.hs = Some(hs);
            }
            Err(_) => return self.auth_failed(),
        }
        if cn.send(&b).is_err() {
            return self.lost();
        }
        self.conn = Some(cn);
        // answers asked for on the last connection never come
        self.pending = 0;
        self.fresh_conn = true;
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
        let path = self.addr.strip_prefix("unix:");
        if path.is_some() || sys::is_socket_path(&self.addr) {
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
                Ok((tcp, true)) => {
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
                // boundary (a daemon other than ours may send any name)
                self.top_name = sys::str_prefix(sys::ucut(&r.name, 32), 32).to_string();
                // started from a home directory: its name can name the work
                self.top_home = super::anon::in_home(&r.args) || super::anon::in_home(&r.name);
                self.top_cpu = r.cpu;
            }
            None => self.top_name.clear(),
        }
    }
}

/// Start a non-blocking TCP connect: (socket, connected already).
#[cfg(unix)]
fn connect_nonblocking(sa: &SocketAddr) -> std::io::Result<(TcpStream, bool)> {
    use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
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
            return Ok((TcpStream::from_raw_fd(fd.into_raw_fd()), true));
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EINPROGRESS) {
            return Ok((TcpStream::from_raw_fd(fd.into_raw_fd()), false));
        }
        Err(e)
    }
}

#[cfg(windows)]
use crate::win::net::connect_nonblocking;

/// Looking for daemons on the local network.
struct Browse {
    disc: crate::config::Discovery,
    /// a browse in progress
    rx: Option<mpsc::Receiver<Vec<crate::discovery::Found>>>,
    /// when the next one is due (while the view is open)
    next_ns: u64,
    /// hosts added from browses
    found: usize,
}

/// A host found, or one whose token turned up since: its number, its
/// entry, and whether it is still without a token (not to be connected).
pub type Added = (usize, CfgHost, bool);

/// How often the fleet view looks for daemons again while it is open.
const BROWSE_EVERY_NS: u64 = 120_000_000_000;

pub struct Fleet {
    hosts: Vec<FHost>,
    /// the number the next host found gets (the app's host list's length)
    next_idx: usize,
    /// [discovery] browse: None when off
    browse: Option<Browse>,
    /// hosts found and not yet taken by `take_added`
    added: Vec<Added>,
    /// pollfd index (from the first fleet fd) -> host index, as filled by fds()
    fd_host: Vec<usize>,
    open: bool,
    /// hosts in the table beyond MAX_HOSTS (named in the footer)
    pub extra: usize,
    /// first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End)
    pub scroll: usize,
    /// the grid of the last frame (scroll limits, drag step)
    pub grid: Grid,
    /// the sub-view shown (agents, jobs) and its merged lists
    sub: Sub,
    sub_dirty: bool,
    /// the privacy level the sub-view's lists were merged at (host labels)
    sub_privacy: u8,
    pub agents: super::agentsview::View,
    pub jobs: super::jobsview::View,
    /// cards, table or either by size (`v`)
    pub layout: table::Layout,
    /// the last frame showed the table (not the cards)
    pub table_on: bool,
    /// hosts whose name holds this (case ignored) are shown (`/`)
    pub filter: String,
    /// typing the filter
    pub filter_edit: bool,
    /// the table's (and the cards') order: a column, or the hosts table's
    /// order (None); `sort_rev` turns it around
    pub sort: Option<table::Col>,
    pub sort_rev: bool,
    /// table rows scrolled past
    pub tscroll: super::ListScroll,
    /// the collector's directory, when this machine runs one: hosts that
    /// do not answer show its copy of their history
    pub copies: Option<std::path::PathBuf>,
    /// the period view (`e`): shown, its period (an index into
    /// `jobsview::periods(agent_days)`), order and scroll
    pub period_on: bool,
    pub pperiod: usize,
    pub psort: Option<table::PCol>,
    pub psort_rev: bool,
    pub pscroll: super::ListScroll,
}

impl Fleet {
    pub fn new(hosts: &[CfgHost]) -> Fleet {
        let extra = hosts.len().saturating_sub(MAX_HOSTS);
        let next_idx = hosts.len();
        let hosts = hosts.iter().take(MAX_HOSTS).enumerate().map(|(i, h)| FHost::new(h, i)).collect();
        Fleet {
            hosts,
            fd_host: Vec::new(),
            open: false,
            extra,
            scroll: 0,
            grid: Grid::default(),
            sub: Sub::Cards,
            sub_dirty: false,
            sub_privacy: 0,
            agents: Default::default(),
            jobs: Default::default(),
            layout: table::Layout::Auto,
            table_on: false,
            filter: String::new(),
            filter_edit: false,
            sort: None,
            sort_rev: false,
            tscroll: Default::default(),
            period_on: false,
            pperiod: 0,
            psort: None,
            psort_rev: false,
            pscroll: Default::default(),
            copies: None,
            next_idx,
            browse: None,
            added: Vec::new(),
        }
    }

    /// Look for daemons on the local network while the view is open
    /// (`[discovery] browse`, `--discover`): at each open and every 2
    /// minutes while it stays open.
    pub fn set_browse(&mut self, d: &crate::config::Discovery) {
        self.browse = Some(Browse { disc: d.clone(), rx: None, next_ns: 0, found: 0 });
    }

    /// A browse is due: start it on a thread of its own.
    fn start_browse(&mut self) {
        let Some(b) = self.browse.as_mut() else { return };
        if b.rx.is_some() {
            return;
        }
        b.next_ns = sys::mono_ns() + BROWSE_EVERY_NS;
        let (tx, rx) = mpsc::channel();
        let run = move || {
            let _ = tx.send(crate::discovery::browse(crate::discovery::BROWSE_MS, crate::discovery::MAX_FOUND).unwrap_or_default());
        };
        if std::thread::Builder::new().name("fleet-browse".into()).spawn(run).is_ok() {
            b.rx = Some(rx);
        }
    }

    /// A finished browse (`wait`: block until it is, at most a second past
    /// its time): its hosts merged in. True when any was added.
    fn take_browse(&mut self, wait: bool) -> bool {
        let Some(b) = self.browse.as_mut() else { return false };
        let Some(rx) = &b.rx else { return false };
        let found = if wait {
            rx.recv_timeout(std::time::Duration::from_millis(crate::discovery::BROWSE_MS + 1000)).map_err(|_| ())
        } else {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return false,
                r => r.map_err(|_| ()),
            }
        };
        b.rx = None;
        self.merge_found(found.unwrap_or_default())
    }

    /// Add the found daemons that are not this machine and not already
    /// shown (by name, case ignored, address, or the name a host reported),
    /// at most `discovery::MAX_FOUND` of them. One that wants a token gets
    /// its key file or `[discovery] token`; without either it is shown as
    /// found and never connected. True when any was added.
    fn merge_found(&mut self, found: Vec<crate::discovery::Found>) -> bool {
        let Some(b) = self.browse.as_mut() else { return false };
        let local = crate::discovery::local_ips();
        let mut added = false;
        for f in found {
            if f.addr.ip().is_loopback() || local.contains(f.addr.ip()) {
                continue;
            }
            let addr = f.addr.to_string();
            // a host found before, at a new address or port (DHCP, a
            // restart): moved there and connected again
            if let Some(h) = self.hosts.iter_mut().find(|h| h.found && h.name == f.name) {
                if h.addr != addr {
                    h.addr = addr;
                    h.conn = None;
                    h.hs = None;
                    h.pend = None;
                    h.res = None;
                    h.addrs.clear();
                    h.reconnect_at_ns = 0;
                    h.backoff_ms = 0;
                    if !matches!(h.state, HostState::AuthFailed | HostState::Version(_)) {
                        h.state = HostState::Idle;
                    }
                    self.added.push((h.idx, CfgHost { name: h.name.clone(), addr: h.addr.clone(), token: h.token.clone() }, h.no_token));
                    if self.open && !h.no_token && !h.dup {
                        h.start_connect();
                    }
                }
                continue;
            }
            if b.found >= crate::discovery::MAX_FOUND || self.hosts.len() >= MAX_HOSTS {
                continue;
            }
            let sa = SocketAddr::V4(f.addr);
            let alias = crate::discovery::safe_name(&f.name);
            let shown = |h: &FHost| {
                h.name.eq_ignore_ascii_case(&f.name)
                    || h.name.eq_ignore_ascii_case(&alias)
                    || h.addr == addr
                    || h.addrs.contains(&sa)
                    || h.info.get("host").is_some_and(|n| n.eq_ignore_ascii_case(&f.name))
            };
            if self.hosts.iter().any(shown) {
                continue;
            }
            // a daemon with auth off is read without a token (one that does
            // not load would stop the connection before it learns that)
            let token = if f.auth { crate::discovery::token_for(&b.disc, &f.name) } else { String::new() };
            let ch = CfgHost { name: f.name.clone(), addr, token };
            let mut h = FHost::new(&ch, self.next_idx);
            h.found = true;
            h.no_token = f.auth && ch.token.is_empty();
            if h.no_token {
                h.hint = crate::discovery::token_hint(&b.disc, &f.name);
            }
            if self.open && !h.no_token {
                h.start_connect();
            }
            self.added.push((h.idx, ch, h.no_token));
            self.hosts.push(h);
            self.next_idx += 1;
            b.found += 1;
            added = true;
        }
        self.refresh_tokens();
        added
    }

    /// A found host without a token whose key file (or `[discovery]
    /// token`) is there now: given it, and connected while the view is
    /// open. Done at each open and after each browse, so saving the line
    /// its card asks for is enough.
    fn refresh_tokens(&mut self) {
        let Some(b) = self.browse.as_ref() else { return };
        for h in self.hosts.iter_mut().filter(|h| h.no_token) {
            let token = crate::discovery::token_for(&b.disc, &h.name);
            if token.is_empty() {
                continue;
            }
            h.token = token;
            h.no_token = false;
            h.hint = Default::default();
            self.added.push((h.idx, CfgHost { name: h.name.clone(), addr: h.addr.clone(), token: h.token.clone() }, false));
            if self.open && h.conn.is_none() && h.pend.is_none() && h.res.is_none() {
                h.start_connect();
            }
        }
    }

    /// The hosts found, or given a token, since the last call, in the order
    /// their numbers were given (the app's host list takes them, so `1`-`9`,
    /// a click and tab open them; one still without a token is not
    /// connected there either).
    pub fn take_added(&mut self) -> Vec<Added> {
        std::mem::take(&mut self.added)
    }

    /// Read the collector's copies of the hosts that do not answer (at
    /// most once a minute each, or at once for another period): their
    /// recent history for the cards, and with `period` the energy of that
    /// many days for the period view.
    pub(crate) fn refresh_copies(&mut self, period: Option<u16>) {
        #[cfg(feature = "collector")]
        if let Some(root) = &self.copies {
            let now_ns = sys::mono_ns();
            let now = sys::now();
            for h in self.hosts.iter_mut().filter(|h| !h.dup && matches!(h.state, HostState::Down | HostState::AuthFailed | HostState::Version(_))) {
                let period = period.map(|d| table::host_period_start(&h.info, d, now));
                let new_period = period.is_some_and(|p| h.copy.as_ref().is_some_and(|c| c.period != p));
                if h.copy_at_ns != 0 && now_ns.saturating_sub(h.copy_at_ns) < 60_000_000_000 && !new_period {
                    continue;
                }
                h.copy_at_ns = now_ns.max(1);
                load_copy(root, h, period);
            }
        }
        #[cfg(not(feature = "collector"))]
        let _ = period;
    }

    /// Start connecting to every host (non-blocking).
    pub fn open(&mut self) {
        self.open = true;
        self.refresh_tokens();
        self.start_browse();
        for h in &mut self.hosts {
            h.backoff_ms = 0;
            h.reconnect_at_ns = 0;
            if h.conn.is_none() && h.pend.is_none() && h.res.is_none() && !h.dup && !h.no_token {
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
    pub fn fds(&mut self, out: &mut Vec<crate::sys::PollFd>) {
        self.fd_host.clear();
        if !self.open {
            return;
        }
        for (i, h) in self.hosts.iter().enumerate() {
            let p = if let Some(cn) = &h.conn {
                crate::sys::PollFd { fd: cn.fd(), events: crate::sys::POLLIN, revents: 0 }
            } else if let Some(fd) = &h.pend {
                crate::sys::PollFd { fd: fd.as_raw_fd(), events: crate::sys::POLLOUT, revents: 0 }
            } else {
                continue;
            };
            out.push(p);
            self.fd_host.push(i);
        }
    }

    /// Handle poll results for the fds() set; true when something changed.
    pub fn handle(&mut self, pfds: &[crate::sys::PollFd]) -> bool {
        let mut changed = false;
        for (k, p) in pfds.iter().enumerate().take(self.fd_host.len()) {
            if p.revents == 0 {
                continue;
            }
            let hi = self.fd_host[k];
            changed = true;
            let h = &mut self.hosts[hi];
            if let Some(fd) = h.pend.as_ref().filter(|fd| fd.as_raw_fd() == p.fd) {
                // SO_ERROR: the connect's outcome
                let failed = !matches!(fd.take_error(), Ok(None));
                if failed || p.revents & (crate::sys::POLLERR | crate::sys::POLLHUP | crate::sys::POLLNVAL) != 0 {
                    h.pend_failed();
                    continue;
                }
                let Some(tcp) = h.pend.take() else { continue };
                let _ = tcp.set_nonblocking(false);
                let _ = tcp.set_nodelay(true);
                h.established(Stream::Tcp(tcp));
                continue;
            }
            self.read_host(hi, 0);
        }
        changed
    }

    /// Read what host `hi`'s connection has (waiting at most `ms`): its
    /// frames, and a job's series to the jobs' drill-down.
    fn read_host(&mut self, hi: usize, ms: u64) {
        let h = &mut self.hosts[hi];
        let Some(cn) = h.conn.as_mut() else { return };
        match cn.fill(proto::ms(ms)) {
            Ok(Fill::Ready) => {
                h.last_frame_ns = sys::mono_ns();
                let before = (h.agents.at_ns, h.jobs.at_ns);
                drain(h);
                if before != (h.agents.at_ns, h.jobs.at_ns) {
                    self.sub_dirty = true;
                }
                for f in std::mem::take(&mut self.hosts[hi].job_series) {
                    match f {
                        Some(f) => self.jobs.on_series_from(hi, &f),
                        None => self.jobs.on_series_error_from(hi),
                    }
                }
                self.mark_dups();
            }
            Ok(Fill::Eof) | Err(_) => h.lost(),
            Ok(Fill::WouldBlock) => {}
        }
    }

    /// Timers: pending connects that took too long, silent connections,
    /// reconnects that are due. True when something changed.
    pub fn tick(&mut self) -> bool {
        if !self.open {
            return false;
        }
        let now = sys::mono_ns();
        let mut changed = self.take_browse(false);
        if self.browse.as_ref().is_some_and(|b| b.rx.is_none() && now >= b.next_ns) {
            self.start_browse();
        }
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
                let _ = cn.send(&[6, 0, 0, 0, b'p', 0, 1, 0, 0, 0]); // cpu, n = 1, no pid list
            }
            if h.hs.is_none()
                && h.state == HostState::Live
                && super::alertsview::served(&h.info)
                && now.saturating_sub(h.alerts_req_ns) >= 10_000_000_000
                && let Some(cn) = h.conn.as_mut()
            {
                h.alerts_req_ns = now;
                let _ = cn.send(&[1, 0, 0, 0, proto::req::ALERTS]);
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
        // a browse is checked for its answer every 100 ms
        if self.browse.as_ref().is_some_and(|b| b.rx.is_some()) {
            t = 100_000_000;
        }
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
        // the hosts a browse finds first (they start connecting as added)
        self.take_browse(true);
        let until = sys::mono_ns() + ms * 1_000_000;
        let mut pfds = Vec::new();
        while sys::mono_ns() < until {
            let mut done = true;
            let mut resolving = false;
            for h in &mut self.hosts {
                if !h.dup && !h.no_token && (!h.live_seen || !h.filled) && !matches!(h.state, HostState::Down | HostState::AuthFailed | HostState::Version(_)) {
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

    /// Ask every host for the agents and jobs again at the next `set_sub` (a
    /// setting of the request changed).
    pub fn ask_sub_now(&mut self) {
        for h in &mut self.hosts {
            h.agents.req_ns = 0;
            h.jobs.req_ns = 0;
            h.groups_req_ns = 0;
            h.period_req_ns = 0;
            h.live_jobs_req_ns = 0;
        }
        self.sub_dirty = true;
    }

    /// Show the cards (or table), every host's agents or jobs, or the
    /// period view. Called before each wait of the main loop: while the
    /// agents or jobs are shown it asks each host that tracks them every
    /// 2 s (at once when the sub-view opens), the table every 15 s for the
    /// running jobs, the period view every minute; it drops answers that
    /// stopped coming. `o`: the options the requests follow (periods,
    /// token kinds).
    pub fn set_sub(&mut self, sub: Sub, o: &super::btheme::Opts) {
        if sub != self.sub {
            for h in &mut self.hosts {
                h.agents.req_ns = 0;
                h.jobs.req_ns = 0;
                h.period_req_ns = 0;
                h.live_jobs_req_ns = 0;
            }
            self.sub = sub;
            self.sub_dirty = true;
        }
        if !self.open {
            return;
        }
        let now = sys::mono_ns();
        // a host connected anew: the drill-down asks it again
        for (i, h) in self.hosts.iter_mut().enumerate() {
            if std::mem::take(&mut h.fresh_conn) {
                self.jobs.host_reconnected(i);
            }
        }
        // the jobs' drill-down: its job's series, from that job's host
        if sub == Sub::Jobs
            && let Some(h) = self.jobs.detail_host().and_then(|i| self.hosts.get_mut(i))
            && h.hs.is_none()
            && h.state == HostState::Live
            && let Some(cn) = h.conn.as_mut()
        {
            self.jobs.ask_series(cn, now);
        }
        let days = self.jobs.days(o.job_days);
        let table_on = self.table_on;
        let pdays = self.period_days(o.agent_days);
        // answers come every 2 s in the agents and jobs views, more slowly
        // in the table (15 s) and the period view (60 s)
        let stale = match sub {
            Sub::Period => 3 * table::PERIOD_EVERY_NS,
            Sub::Cards => 4 * table::LIVE_JOBS_EVERY_NS,
            _ => SUB_STALE_NS,
        };
        for h in &mut self.hosts {
            if h.dup {
                continue;
            }
            for a in [&mut h.agents, &mut h.jobs] {
                if a.at_ns != 0 && now.saturating_sub(a.at_ns) > stale {
                    a.ans = None;
                    a.at_ns = 0;
                    self.sub_dirty = true;
                }
            }
            if h.jobs.at_ns == 0 && h.jobs_feed.have() {
                h.jobs_feed = Default::default();
            }
            // only once the handshake is done (see tick)
            if h.hs.is_some() || h.state != HostState::Live || h.conn.is_none() {
                continue;
            }
            match sub {
                Sub::Cards => {
                    if table_on {
                        table::ask_live_jobs(h, now);
                    }
                    continue;
                }
                Sub::Period => {
                    table::ask_period(h, pdays, o.agent_days, now);
                    continue;
                }
                Sub::Agents | Sub::Jobs => {}
            }
            // tracked: the daemon's info has `agents=` / `jobs=1`
            // a long period of jobs: the totals by label, every minute
            if sub == Sub::Jobs
                && h.info.get("jobs") == Some("1")
                && super::jobsview::groups_due(&h.jobs_feed, days, h.groups_req_ns, now)
                && let Some(cn) = h.conn.as_mut()
            {
                h.groups_req_ns = now;
                let mut b = Vec::with_capacity(16);
                super::jobsview::groups_request_frame(&mut b, days, sys::now());
                let _ = cn.send(&b);
            }
            let (tracked, a) = match sub {
                Sub::Agents => (h.info.get("agents").is_some(), &mut h.agents),
                _ => (h.info.get("jobs") == Some("1"), &mut h.jobs),
            };
            if !tracked || (a.req_ns != 0 && now.saturating_sub(a.req_ns) < SUB_EVERY_NS) {
                continue;
            }
            let Some(cn) = h.conn.as_mut() else { continue };
            a.req_ns = now;
            let mut b = Vec::with_capacity(16);
            if sub == Sub::Agents {
                // with the details at any privacy: the view numbers them
                crate::agentzone::encode_periods(&mut b, o.rate_skip, o.agent_days, &crate::agentzone::view(), sys::now());
            } else {
                super::jobsview::request_frame(&mut b, h.jobs_feed.since(sys::now()));
            }
            let _ = cn.send(&b);
        }
    }

    /// The period view's period in days (`d`: 1, 7, 30, the custom one).
    pub fn period_days(&self, agent_days: u16) -> u16 {
        let p = super::jobsview::periods(agent_days);
        p[self.pperiod.min(p.len() - 1)]
    }

    /// Whether the hosts track the sub-view: Some(true) when one does,
    /// None while some host's info is still on its way, else Some(false).
    fn sub_tracked(&self, sub: Sub) -> Option<bool> {
        let mut pending = false;
        for h in self.hosts.iter().filter(|h| !h.dup) {
            let on = match sub {
                Sub::Agents => h.info.get("agents").is_some(),
                _ => h.info.get("jobs") == Some("1"),
            };
            if on {
                return Some(true);
            }
            if h.info.get("host").is_none() && !h.no_token && !matches!(h.state, HostState::Down | HostState::AuthFailed | HostState::Version(_)) {
                pending = true;
            }
        }
        if pending { None } else { Some(false) }
    }

    /// Merge the hosts' answers into the sub-view's list when one changed.
    fn rebuild_sub(&mut self, o: &super::btheme::Opts, privacy: u8) {
        // a new privacy level names the hosts anew at once
        if !std::mem::take(&mut self.sub_dirty) && self.sub_privacy == privacy {
            return;
        }
        self.sub_privacy = privacy;
        if self.sub == Sub::Agents {
            let answers: Vec<(String, &crate::proto::agents::Agents)> =
                self.hosts.iter().filter(|h| !h.dup).filter_map(|h| Some((h.label(privacy).into_owned(), h.agents.ans.as_ref()?))).collect();
            self.agents.set_fleet(&answers, o.agent_days);
        } else {
            let feeds: Vec<super::jobsview::FleetFeed> = self
                .hosts
                .iter()
                .enumerate()
                .filter(|(_, h)| !h.dup && h.jobs_feed.have())
                .map(|(idx, h)| super::jobsview::FleetFeed {
                    idx,
                    label: h.label(privacy).into_owned(),
                    feed: &h.jobs_feed,
                    price: h.info.num("price_per_kwh"),
                    cur: h.info.get("currency").unwrap_or("$").to_string(),
                    macos: h.info.get("os") == Some("macos"),
                })
                .collect();
            self.jobs.set_fleet(&feeds, o.job_days);
            self.jobs.host_labels = self.hosts.iter().map(|h| h.label(privacy).into_owned()).collect();
            self.jobs.groups_supported = self.hosts.iter().any(|h| !h.dup && h.info.get("jobs") == Some("1"));
        }
    }

    /// Headless: after gather(), ask for the sub-view and wait (at most
    /// `ms`) until every host that tracks it has answered.
    pub fn gather_sub(&mut self, sub: Sub, ms: u64, o: &super::btheme::Opts) {
        let until = sys::mono_ns() + ms * 1_000_000;
        let mut pfds = Vec::new();
        self.set_sub(sub, o);
        while sys::mono_ns() < until {
            let waiting = self.hosts.iter().any(|h| {
                if h.dup || h.conn.is_none() {
                    return false;
                }
                let (on, a) = match sub {
                    Sub::Agents => (h.info.get("agents").is_some(), &h.agents),
                    Sub::Jobs => (h.info.get("jobs") == Some("1"), &h.jobs),
                    // the table's jobs and the period view's answers
                    Sub::Cards | Sub::Period => return h.pending != 0,
                };
                on && a.at_ns == 0
            }) || sub == Sub::Jobs
                && self.jobs.waiting_series()
                && self.jobs.detail_host().and_then(|i| self.hosts.get(i)).is_some_and(|h| h.conn.is_some());
            if !waiting {
                break;
            }
            pfds.clear();
            self.fds(&mut pfds);
            if pfds.is_empty() {
                break;
            }
            super::poll_fds(&mut pfds, 100);
            self.handle(&pfds);
            self.set_sub(sub, o);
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

pub(crate) mod table;

// ---------------------------------------------------------------- frames

fn keep_answer(a: &mut SubAnswer, ans: crate::proto::agents::Agents) {
    a.ans = Some(ans);
    a.at_ns = sys::mono_ns().max(1);
}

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
                    // an encrypted session starts here
                    if hs.finish(cn).is_err() {
                        h.lost();
                        break;
                    }
                    h.hs = None;
                    proto::empty_frame(&mut out, proto::req::INFO);
                    proto::subscribe_frame(&mut out);
                    if cn.send(&out).is_err() {
                        h.lost();
                        break;
                    }
                    h.state = HostState::Live;
                }
                Err(crate::proto::ConnError::Version { daemon }) => {
                    h.auth_failed();
                    h.state = HostState::Version(daemon);
                    break;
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
                    // under a second: one sample a second to the graphs
                    let again = t == h.last_t && h.info.num("interval").is_some_and(|i| i < 1.0);
                    h.last_t = t;
                    h.have = true;
                    h.live_seen = true;
                    if !again {
                        push_hist(h);
                    }
                }
            }
            // one job's series (`k`, the jobs' drill-down): its tier says so
            resp::COMPACT if super::conn::history_tier(&p) == Some(b"job") => {
                if let Ok(f) = proto::decode_history(&p) {
                    h.job_series.push(Some(f));
                }
            }
            resp::ERR if p == b"NoJobs" => {
                h.pending = 0;
                h.job_series.push(None);
            }
            resp::COMPACT => {
                if let Ok(r) = proto::decode_history(&p) {
                    // the period view's energy query is tagged with its start
                    match table::period_tag(&r) {
                        Some(start) => {
                            h.pending &= !table::PEND_ENERGY;
                            table::on_energy(h, &r, start);
                        }
                        None => on_result(h, &r),
                    }
                }
            }
            resp::PROCS => h.on_top(&p),
            resp::AGENTS => {
                h.pending &= !table::PEND_AGENTS;
                // ranges summed for the zone shown: as periods; an answer
                // that does not parse is none
                match super::agentsview::parse_answer(&p) {
                    Some(a) => keep_answer(&mut h.agents, a),
                    None => {
                        h.agents.ans = None;
                        h.agents.at_ns = 0;
                    }
                }
            }
            resp::JOBS => {
                h.pending &= !table::PEND_JOBS;
                h.jobs_feed.merge(&p, sys::now());
                h.jobs.at_ns = sys::mono_ns().max(1);
            }
            resp::ERR => {
                // a request refused: nothing more to wait for in a dump
                h.pending = 0;
            }
            resp::INFO => {
                h.info.set(&p);
                if let Some(iv) = h.info.num("interval") {
                    h.interval_s = iv.clamp(1.0, 3600.0) as u32;
                }
                // its alerts at once (a dump draws them too); none from a
                // daemon that no longer has rules
                if !super::alertsview::served(&h.info) {
                    h.alerts_active = 0;
                } else if let Some(cn) = h.conn.as_mut() {
                    h.alerts_req_ns = sys::mono_ns();
                    let _ = cn.send(&[1, 0, 0, 0, proto::req::ALERTS]);
                }
            }
            resp::ALERTS => h.alerts_active = proto::alerts::parse(&p).active().count(),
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
    proto::query_frame(&mut b, end - PREFILL_SAMPLES * step as i64, end, step, &names);
    if let Some(cn) = h.conn.as_mut() {
        let _ = cn.send(&b);
    }
}

fn on_result(h: &mut FHost, r: &proto::RFrame) {
    fill_hists(&mut h.h_cpu, &mut h.h_gpu, &mut h.h_ram, &mut h.h_watts, &h.info, r);
    // the newest live value, so the rings end where the meters are
    if h.have {
        push_hist(h);
    }
    h.filled = true;
}

/// Replace the history rings with a history answer's buckets.
fn fill_hists(h_cpu: &mut Hist, h_gpu: &mut [Hist; MAX_GPU_ROWS], h_ram: &mut Hist, h_watts: &mut Hist, info: &Info, r: &proto::RFrame) {
    let gpu_u: Vec<String> = gpus_of(info).map(|g| format!("{}.u", g.prefix)).collect();
    h_cpu.clear();
    h_ram.clear();
    h_watts.clear();
    h_gpu.iter_mut().for_each(Hist::clear);
    for i in 0..r.nb as usize {
        let lk = r.at(i);
        h_cpu.push(lk("cpu"));
        for (gi, hg) in h_gpu.iter_mut().enumerate() {
            hg.push(gpu_u.get(gi).and_then(|n| lk(n)));
        }
        h_ram.push(ram_pct(&lk));
        h_watts.push(power_of(info, &lk).total);
    }
}

/// Minutes of history a card shows from the collector's copy.
const COPY_MINUTES: i64 = 300;

/// Read host `h`'s copy under the collector directory `root`: the last
/// hours of history into its rings, and with `period` the energy since
/// then. No copy: none shown.
#[cfg(feature = "collector")]
fn load_copy(root: &std::path::Path, h: &mut FHost, period: Option<i64>) {
    let Some(c) = crate::collector::copy::open(root, &h.name) else {
        h.copy = None;
        return;
    };
    let now = sys::now();
    let mut info = Info::default();
    info.set(c.info.as_bytes());
    let mut names: Vec<String> = PREFILL_NAMES.iter().map(|s| s.to_string()).collect();
    for g in gpus_of(&info) {
        names.push(format!("{}.u", g.prefix));
        names.push(format!("{}.pw", g.prefix));
    }
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    // the copy's last hours, whenever they were
    let end = c.until().max(60).min(now + 60);
    let end = end - end.rem_euclid(60);
    let res = c.query(&refs, end - COPY_MINUTES * 60, end, 60, now);
    fill_hists(&mut h.h_cpu, &mut h.h_gpu, &mut h.h_ram, &mut h.h_watts, &info, &proto::RFrame::from_result(&res));
    if let Some(start) = period {
        let inputs = crate::energy::inputs(&c.names());
        if !inputs.is_empty() {
            let refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
            let stop = now.max(start + 1);
            let res = c.query(&refs, start, stop, table::energy_step(stop - start), now);
            h.energy = Some(table::energy_of(&info, c.interval(), &proto::RFrame::from_result(&res), start));
        }
    }
    // the period view's price and currency come with the info
    if h.info.get("host").is_none() {
        h.info = info;
    }
    h.copy = Some(Box::new(CopyView { pulled: c.pulled_at(), until: c.until(), period: period.unwrap_or(0) }));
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

fn box_ink(cx: &Ctx, i: usize) -> Ink {
    let th = cx.th;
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

/// Minimum card height on narrow mobile viewports (border included):
/// 2 border rows + 4 meter/info rows (CPU, GPU, RAM, info) + 6 graph rows
/// (3 CPU + 1 divider + 2 GPU), so cards never smush vertically on phones
/// and instead start scrolling when hosts overflow.
pub const MOBILE_CARD_MIN: usize = 12;

/// True for narrow mobile fleet viewports (below `BARE_BELOW` columns and
/// tall enough to show mobile cards above the touch dock, excluding very
/// short panes like 40×12 where compact rows or the table fit better).
pub(crate) fn mobile_cards(w: usize, h: usize) -> bool {
    w < btop::BARE_BELOW && h >= 16
}

/// Minimum card height for a fleet viewport of size `w` × `h`.
pub fn card_min(w: usize, h: usize) -> usize {
    if mobile_cards(w, h) { MOBILE_CARD_MIN } else { CARD_MIN }
}

/// Cards in a grid: `cols` per row, `rows` rows in all, `vis` of them on
/// screen from row `first`; `avail` rows for the cards (the rest is the
/// footer). Scrolls when every row does not fit at the minimum card height.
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
    grid_for_min(w, h, n, scroll, card_min(w, h))
}

pub(crate) fn grid_for_min(w: usize, h: usize, n: usize, scroll: usize, min_h: usize) -> Grid {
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
    if g.rows > 0 && g.avail / g.rows < min_h {
        // a short pane that scrolls gets a footer row for the "more" counts
        if !g.footer && h >= 4 {
            g.footer = true;
            g.avail = h - 1;
        }
        g.vis = (g.avail / min_h).clamp(1, g.rows);
    }
    g.first = scroll.min(g.rows - g.vis);
    g
}

/// The whole fleet view: boxes in a grid, then the footer (or `status`).
/// Clickable things (cards, the footer's keys and "more" counts) go to `hits`.
pub(crate) fn draw(f: &mut Fleet, cx: &Ctx, s: &mut Screen, status: &str, mut hits: Option<&mut Hits>) {
    if !f.period_on {
        f.refresh_copies(None);
    }
    if f.period_on {
        f.table_on = false;
        table::draw_period(f, cx, s, status, hits);
        return;
    }
    // the hosts shown (filtered), in the order picked
    let order = table::order(f, cx.privacy);
    f.table_on = table::use_table(f.layout, s.w, s.h, order.len());
    if f.table_on {
        table::draw_table(f, cx, s, status, hits, &order);
        return;
    }
    let nv = order.len();
    let g = grid_for(s.w, s.h, nv, f.scroll);
    f.grid = g;
    f.scroll = g.first;
    let vis: Vec<(usize, &FHost)> = order.iter().enumerate().map(|(i, &hi)| (i, &f.hosts[hi])).collect();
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
            host_box(cx, s, Rect { x, y, w: bw, h: bh }, h, i);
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
        if let Some(fl) = table::filter_hint(f) {
            let segs = [Hint::new(&fl).styled(cx.hi_st()), more[0], more[1]];
            super::input::hint_line(s, fy, s.w, &segs, 1, hits);
        } else if !status.is_empty() {
            let segs = [Hint::new(status).styled(cx.warn_st()), more[0], more[1]];
            super::input::hint_line(s, fy, s.w, &segs, 1, hits);
        } else {
            let nb = sf!(24, "1-{} open a host", f.hosts.len().clamp(1, 9));
            let hb = table::count_hint(f, nv);
            // past the fleet's MAX_HOSTS: counted, never shown
            let mb = if f.extra > 0 { sf!(32, "+{} not shown", f.extra) } else { sf!(32, "") };
            let sb = table::sort_hint(f);
            let segs = [
                Hint::new("q quits"),
                Hint::new(if f.filter.is_empty() { "" } else { &hb }).styled(cx.hi_st()),
                Hint::act("f host view", Act::Key(b'f')),
                Hint::act("a agents", Act::Key(b'a')),
                Hint::act("j jobs", Act::Key(b'j')),
                Hint::act("e periods", Act::Key(b'e')),
                Hint::act(if f.layout == table::Layout::Auto { "v table" } else { "v auto" }, Act::Key(b'v')),
                Hint::act("/ filter", Act::Key(b'/')),
                Hint::new(&nb),
                Hint::new(if f.filter.is_empty() { &hb } else { "" }),
                Hint::new(&mb),
                Hint::new(&sb),
                more[0],
                more[1],
            ];
            super::input::hint_line(s, fy, s.w, &segs, segs.len() - 2, hits);
        }
    }
}

/// The fleet's agents or jobs view: every host's list merged.
pub(crate) fn draw_sub(f: &mut Fleet, cx: &Ctx, s: &mut Screen) {
    let sub = f.sub;
    f.rebuild_sub(cx.o, cx.privacy);
    let tracked = f.sub_tracked(sub);
    let connected = f.hosts.iter().any(|h| !h.dup && (h.conn.is_some() || h.have));
    if sub == Sub::Agents {
        f.agents.draw(cx, s, "fleet", connected, tracked, &super::agentsview::Zoom::default());
    } else {
        f.jobs.draw(cx, s, "fleet", connected, tracked, None, "$", false);
    }
}

fn state_label(h: &FHost) -> (super::SBuf<64>, bool) {
    let now = sys::mono_ns();
    if h.no_token {
        return (sf!(64, "found, no token"), true);
    }
    match h.state {
        HostState::Live if h.have && h.live_seen => {
            let age = now.saturating_sub(h.last_frame_ns) / 1_000_000_000;
            if age > 2 * h.interval_s as u64 { (sf!(64, "{age}s ago"), true) } else { (sf!(64, "live"), false) }
        }
        HostState::Live if h.have => (sf!(64, "reconnected · waiting…"), true),
        HostState::Live => (sf!(64, "loading…"), false),
        HostState::Connecting => (sf!(64, "connecting…"), false),
        HostState::AuthFailed => (sf!(64, "auth failed"), true),
        HostState::Version(v) if v < proto::VERSION => (sf!(64, "protocol {v}: upgrade bedside there"), true),
        HostState::Version(v) => (sf!(64, "protocol {v}: upgrade bedside here"), true),
        HostState::Idle => (if h.have { sf!(64, "paused") } else { sf!(64, "") }, false),
        HostState::Down => {
            let secs = h.reconnect_at_ns.saturating_sub(now).div_ceil(1_000_000_000);
            let secs = secs.max(1);
            (if h.have { sf!(64, "lost · retrying in {secs}s") } else { sf!(64, "unreachable, retrying in {secs}s") }, true)
        }
    }
}

fn host_box(cx: &Ctx, s: &mut Screen, r: Rect, h: &FHost, i: usize) {
    if r.w < 4 || r.h < 2 {
        return;
    }
    let col = box_ink(cx, i);
    btop::frame(cx, s, r, col);
    let num = SUPERSCRIPT.get(h.idx).copied().unwrap_or("");
    let name = h.label(cx.privacy);
    let name = super::cut(&name, r.w.saturating_sub(6));
    let mut x = 2;
    x += tag(cx, s, r, x, 0, col, &[(num, cx.hi_st()), (name, cx.title_st())], false);
    // found on the network, not in [hosts]
    if h.found && r.w > x + 20 {
        x += tag(cx, s, r, x, 0, col, &[("found", cx.gtext())], false);
    }
    if h.alerts_active > 0 && r.w > x + 8 {
        x += tag(cx, s, r, x, 0, col, &[(&sf!(16, "!{}", h.alerts_active), cx.warn_st())], false);
    }
    let (sl, warn) = state_label(h);
    // the last live values of a host shown from its copy are stale
    let live = h.have && !h.copy_shown();
    let pw = if live { power_of(&h.info, &|n| h.dir.get(n)).total } else { None };
    let mut end = r.w - 1;
    if let Some(w) = pw {
        let txt = sf!(24, "↯{}", watts_str(w));
        if end > x + ulen(&txt) + 4 {
            end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(&txt, cx.warn_st())], false));
        }
    }
    // battery, as the host view shows it: BAT▼ 82% with a short meter
    if live && let Some(bp) = h.dir.get("batt") {
        let charging = h.dir.get("ac").unwrap_or(0.0) > 0.0;
        let sym = btop::batt_sym(bp, charging);
        let bt = sf!(24, "BAT{sym} {bp:.0}%");
        let bst = if bp < 20.0 && !charging { cx.warn_st() } else { cx.title_st() };
        let mw = 8;
        if end > x + ulen(&bt) + mw + 3 + 12 {
            let w = ulen(&bt) + 1 + mw + 2;
            let bx = end - w;
            tag(cx, s, r, bx, 0, col, &[(&bt, bst)], false);
            let mx = bx + 1 + ulen(&bt);
            // the meter sits inside the tag, before its closing corner
            s.put(r.x + mx, r.y, ' ', Style::PLAIN);
            graph::meter(s, r.x + mx + 1, r.y, mw, Some(bp), graph::MeterOpts { grad: cx.th.cpu, empty: cx.th.meter_bg, reverse: true });
            s.put(r.x + mx + 1 + mw, r.y, '┌', st_(col));
            end = bx;
        } else if end > x + ulen(&bt) + 4 + 12 {
            end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(&bt, bst)], false));
        }
    }
    if !sl.is_empty() && end > x + ulen(&sl) + 3 {
        tag_r(cx, s, r, end, 0, col, &[(&sl, if warn { cx.warn_st() } else { cx.gtext() })], false);
    }
    // bottom border: CPU and GPU models
    if r.h > 2
        && cx.privacy < 2
        && let Some(model) = models_label(&h.info, r.w.saturating_sub(8))
    {
        let ml = ulen(&model).min(r.w.saturating_sub(8));
        if ml > 4 {
            tag(cx, s, r, 2, r.h - 1, col, &[(super::cut(&model, ml), cx.gtext())], true);
        }
    }
    let in_ = cx.reg(r).sub(1, 1, r.w - 2, r.h - 2);
    if in_.r.w == 0 || in_.r.h == 0 {
        return;
    }
    if h.no_token {
        // the command to give it a token (not at privacy 1: it names hosts)
        let mut lines: Vec<&str> = vec![&sl];
        if cx.privacy == 0 {
            lines.extend(h.hint.iter().map(String::as_str));
        }
        let top = in_.r.h.saturating_sub(lines.len()) / 2;
        for (i, l) in lines.iter().enumerate().take(in_.r.h) {
            let m = super::cut(l, in_.r.w);
            in_.text(s, (in_.r.w - ulen(m)) / 2, top + i, m, if i == 0 { cx.warn_st() } else { cx.gtext() });
        }
        return;
    }
    if let Some(c) = h.copy.as_deref().filter(|_| h.copy_shown()) {
        return copy_body(s, in_, h, c);
    }
    if !h.have {
        let msg = if sl.is_empty() { "waiting…" } else { &sl };
        in_.text_mid(s, msg, if warn { cx.warn_st() } else { cx.gtext() });
        return;
    }
    body(s, in_, h);
}

/// "Ryzen 5 5600X 6-Core · RTX 3090", "Apple M1 Pro · M1 Pro GPU": the
/// CPU model, then the GPUs' without vendor words, or the CPU's alone when
/// that does not fit in `room` (cut to fit by the caller).
fn models_label(info: &Info, room: usize) -> Option<String> {
    let cpu = info.get("cpu").map(str::trim).filter(|c| !c.is_empty());
    let gpus = gpus_of(info).map(|g| short_gpu_name(g.name)).filter(|n| !n.is_empty()).collect::<Vec<_>>().join(", ");
    match cpu {
        _ if gpus.is_empty() => cpu.map(str::to_string),
        None => Some(gpus),
        Some(c) if ulen(c) + 3 + ulen(&gpus) <= room => Some(format!("{c} · {gpus}")),
        Some(c) => Some(c.to_string()),
    }
}

/// A host that does not answer, from the collector's copy: when it was
/// pulled, then the CPU history of the copy's last hours.
fn copy_body(s: &mut Screen, in_: Reg, h: &FHost, c: &CopyView) {
    let cx = in_.cx;
    let now = sys::now();
    let ago = |t: i64| if t > 0 { crate::textfmt::span(now - t) } else { "-".into() };
    let line = sf!(96, "collector copy · pulled {} ago · data to {} ago", ago(c.pulled), ago(c.until));
    in_.text(s, 0, 0, &line, cx.gtext());
    let gh = in_.r.h.saturating_sub(1);
    if gh >= 1 {
        let o = graph::Opts { grad: cx.th.cpu, ..graph::Opts::default() };
        in_.graph_at(s, 0, 1, in_.r.w, gh, &h.h_cpu, o);
        in_.text(s, 0, 1, "cpu", cx.gtext());
    }
}

fn body(s: &mut Screen, in_: Reg, h: &FHost) {
    let cx = in_.cx;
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
        let o = graph::Opts { grad: cx.th.cpu, ..graph::Opts::default() };
        in_.graph_at(s, 0, 0, w, up_h, &h.h_cpu, o);
        if mirror {
            in_.graph_at(s, 0, down_y, w, gh - down_y, &h.h_gpu[0], graph::Opts { dir: graph::Dir::Down, ..o });
        }
        if divider {
            for x in 0..w {
                in_.put(s, x, up_h, '─', st_(cx.th.div_line));
            }
            in_.text(s, 1, up_h, " ▲ cpu ", cx.gtext());
            if w >= 20 {
                in_.text(s, w - 8, up_h, " gpu ▼ ", cx.gtext());
            }
        } else {
            // labels over the graph's left edge
            in_.text(s, 0, 0, "cpu", cx.gtext());
            if mirror {
                in_.text(s, 0, gh - 1, "gpu", cx.gtext());
            }
        }
        y = gh;
    }
    // CPU ■■■■■■ 42% ⣀⣤⣶ 66°C
    {
        let right = d.get("t.cpu").map_or(sf!(16, ""), |c| sf!(16, "{c:.0}°C"));
        meter_row(s, in_.sub(0, y, in_.r.w, 1), "CPU", d.get("cpu"), &h.h_cpu, &right, cx.th.cpu);
        y += 1;
    }
    for (gi, g) in gpus.iter().take(want_gpu).enumerate() {
        let pre = g.prefix;
        let amd = g.kind == GpuKind::Amd;
        let used = d.get(&sf!(32, "{pre}.{}", if amd { "vram" } else { "mem" }));
        let total = d.get(&sf!(32, "{pre}.{}", if amd { "vramt" } else { "memt" }));
        let right = match (used, total) {
            (Some(u), Some(tt)) if tt > 0.0 => sf!(40, "{}/{}", cx.human(u * 1048576.0, ""), cx.human(tt * 1048576.0, "")),
            _ => sf!(40, ""),
        };
        let label = if ng_all > 1 { sf!(8, "GPU{gi}") } else { sf!(8, "GPU") };
        meter_row(s, in_.sub(0, y, in_.r.w, 1), &label, d.get(&sf!(32, "{pre}.u")), &h.h_gpu[gi], &right, cx.th.cpu);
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
    let cx = g.cx;
    let w = g.r.w;
    let lw = ulen(label).max(3) + 1;
    let pt = btop::pct_txt(pct, "n/a");
    if w < lw + 5 {
        g.text(s, 0, 0, label, Style::BOLD);
        g.text_r(s, w, 0, &pt, cx.pct_style(pct));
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
    g.text_r(s, lw + mw + 5, 0, &pt, cx.pct_style(pct));
    if spark > 0 {
        g.graph_at(
            s,
            lw + mw + 6,
            0,
            spark,
            1,
            hist,
            graph::Opts { top: 100.0, color: ColorBy::Value, grad, baseline: Some(cx.th.inactive_fg), ..graph::Opts::default() },
        );
    }
    if !right.is_empty() {
        g.text_r(s, w, 0, right, Style::PLAIN);
    }
}

/// RAM ■■■■■■■■ 33% 20.4G/62.7G with app / wired / comp / cache stacked.
fn ram_row(s: &mut Screen, g: Reg, d: &Dir) {
    let cx = g.cx;
    let Some(total) = d.get("mem.total") else { return };
    // hosts without the split: everything used is "app"
    let v = btop::mem_parts(d, total, true).v;
    let used = v[0] + v[1] + v[2];
    let pct = 100.0 * used / total.max(1.0);
    let w = g.r.w;
    let mut right = sf!(40, "{}/{}", cx.human(used * 1048576.0, ""), cx.human(total * 1048576.0, ""));
    if w < 4 + 5 + 4 + ulen(&right) + 1 {
        right = sf!(40, "");
    }
    let rw = if right.is_empty() { 0 } else { ulen(&right) + 1 };
    g.text(s, 0, 0, "RAM", Style::BOLD);
    let bw = w.saturating_sub(4 + 5 + rw);
    btop::mem_meter(s, g, 4, bw, &v, total);
    if w >= 4 + bw + 5 {
        g.text_r(s, 4 + bw + 5, 0, &sf!(8, "{pct:.0}%"), cx.pct_style(Some(pct)));
    }
    if !right.is_empty() {
        g.text_r(s, w, 0, &right, Style::PLAIN);
    }
}

/// "▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8", parts that do not
/// fit are left out.
fn info_row(s: &mut Screen, g: Reg, h: &FHost) {
    let cx = g.cx;
    let d = &h.dir;
    let mut parts: Vec<super::SBuf<48>> = Vec::new();
    let mut disk: Option<f64> = None;
    let mut tmax: Option<f64> = None;
    for name in &d.names {
        let b = name.as_bytes();
        if name.starts_with("d.") && name.ends_with(".u") {
            if let Some(u) = d.get(name) {
                disk = Some(disk.unwrap_or(0.0).max(u));
            }
        } else if (name.starts_with("t.") || (b.len() > 3 && b[1].is_ascii_digit() && name.ends_with(".t")))
            && let Some(c) = d.get(name).filter(|&c| c > 0.0 && c < 150.0)
        {
            tmax = Some(tmax.unwrap_or(0.0).max(c));
        }
    }
    // network: physical interfaces only (as the main view's totals)
    if let Some((rx, tx)) = super::phys_net(&h.info, &d.names, &|n| d.get(n)) {
        parts.push(sf!(48, "▼{} ▲{}", cx.human(rx, "/s"), cx.human(tx, "/s")));
    }
    if let Some(u) = disk {
        parts.push(sf!(48, "disk {u:.0}%"));
    }
    if let Some(c) = tmax {
        parts.push(sf!(48, "max {c:.0}°C"));
    }
    if let Some(l) = d.get("load1") {
        parts.push(sf!(48, "load {l:.1}"));
    }
    // coding agents: active sessions and tokens per minute (src/agents)
    let ses = d.get("ses").unwrap_or(0.0);
    let tok: f64 = ["tok.in", "tok.out", "tok.cache_r", "tok.cache_w"].iter().filter_map(|n| d.get(n)).sum();
    if ses > 0.0 || tok > 0.0 {
        parts.push(sf!(48, "agents {:.0} {}tok/m", ses, crate::textfmt::count(tok)));
    }
    // the busiest process (its name hidden at privacy 2)
    if !h.top_name.is_empty()
        && let Some(cpu) = h.top_cpu
    {
        parts.push(if cx.privacy >= 2 {
            sf!(48, "top {:.0}%", cpu)
        } else {
            sf!(48, "top {} {:.0}%", cx.program(&h.top_name, if h.top_home { "~/" } else { "" }), cpu)
        });
    }
    let mut x = 0;
    for (i, p) in parts.iter().enumerate() {
        let sep = if i > 0 { 3 } else { 0 };
        if x + sep + ulen(p) > g.r.w {
            continue;
        }
        if i > 0 && x > 0 {
            x += g.text(s, x, 0, " · ", cx.gtext());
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
        let names = [
            "cpu", "load1", "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app", "mem.wired", "mem.comp", "mem.cache", "g0.u", "g0.mem", "g0.memt", "g0.t",
            "g0.pw", "g0.pl", "p.pkg", "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx",
        ];
        h.dir.set_all(names.iter().map(|&n| (n, 1)));
        for (k, v) in h.dir.vals.iter_mut().enumerate() {
            *v = (5 + (k * 37) % 90) as i64;
        }
        h.dir.vals[3] = 64000;
        h.info.set(if kind == b'g' {
            b"host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
        } else {
            b"host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n"
        });
        h.have = true;
        h.live_seen = true;
        h.state = HostState::Live;
        h.last_frame_ns = sys::mono_ns();
        for _ in 0..300 {
            push_hist(h);
        }
    }

    fn hosts(list: &[(&str, &str)]) -> Vec<CfgHost> {
        list.iter().map(|&(n, a)| CfgHost { name: n.into(), addr: a.into(), ..Default::default() }).collect()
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
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
            assert_eq!(s.clipped, 0, "fleet clipped at {w}x{h}");
        }
    }

    #[test]
    fn fleet_cards_name_the_gpu_after_the_cpu_and_hide_both_at_privacy_2() {
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1"), ("nas", "127.0.0.1:2")]));
        fake_host(&mut f, 0, b'g');
        fake_host(&mut f, 1, b'n');
        let mut s = Screen::default();
        s.resize(120, 40);
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        let all: String = (0..40).map(|y| screen_line(&s, y)).collect::<Vec<_>>().join("\n");
        assert!(all.contains("┘Ryzen 5 5600X 6-Core · RTX 3090└"), "{all}");
        assert!(all.contains("┘Ryzen 3 PRO 5350GE└"), "no GPU: the CPU alone: {all}");
        s.clear();
        draw(&mut f, &Ctx { privacy: 2, ..Ctx::DEFAULT }, &mut s, "", None);
        let all: String = (0..40).map(|y| screen_line(&s, y)).collect::<Vec<_>>().join("\n");
        assert!(!all.contains("RTX") && !all.contains("Ryzen"), "{all}");
        // the label: GPUs without vendor words, the CPU's alone when tight
        let mut info = Info::default();
        info.set(b"cpu=Apple M1 Pro\ngpu.m0=Apple M1 Pro GPU\n");
        assert_eq!(models_label(&info, 80).as_deref(), Some("Apple M1 Pro · M1 Pro GPU"));
        assert_eq!(models_label(&info, 20).as_deref(), Some("Apple M1 Pro"));
        info.set(b"cpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\ngpu.g1=NVIDIA GeForce RTX 3060\n");
        assert_eq!(models_label(&info, 80).as_deref(), Some("Ryzen 5 5600X 6-Core · RTX 3090, RTX 3060"));
        info.set(b"gpu.v0=V3D\n");
        assert_eq!(models_label(&info, 80).as_deref(), Some("V3D"));
        info.set(b"host=x\n");
        assert_eq!(models_label(&info, 80), None);
    }

    /// A host that does not answer shows the collector's copy: its CPU
    /// history and when it was pulled in the card, `(copy)` and its energy
    /// in the period view; a host without a copy stays "unreachable".
    #[cfg(feature = "collector")]
    #[test]
    fn fleet_shows_the_collectors_copy_of_a_host_that_does_not_answer() {
        let td = crate::store::TmpDir::new("fleet-copy");
        let now = sys::now();
        let start = now - now.rem_euclid(60) - 6 * 3600;
        let dir = td.0.join("nas");
        let b: Vec<proto::Bucket> = (0..6 * 60 + 1).map(|i| proto::Bucket { n: 60, min: 400 + i, avg: 500 + i, max: 600 + i }).collect();
        let w: Vec<proto::Bucket> = (0..6 * 60 + 1).map(|_| proto::Bucket { n: 60, min: 1200, avg: 1200, max: 1200 }).collect();
        let mut scratch = crate::codec::Scratch::new();
        let t = crate::collector::copy::M1;
        let mut from = start;
        while from < start + 6 * 3600 + 60 {
            let cstart = t.chunk_start(from);
            let to = (cstart + 86400).min(start + 6 * 3600 + 60);
            let (i0, i1) = (((from - start) / 60) as usize, ((to - start) / 60) as usize);
            let first = ((from - cstart) / 60) as usize;
            let p = [
                crate::store::Pulled { name: "cpu", scale: 10, first, b: &b[i0..i1] },
                crate::store::Pulled { name: "p.wall", scale: 10, first, b: &w[i0..i1] },
            ];
            crate::store::merge_pulled(&mut scratch, &dir, &t, cstart, &p).unwrap();
            from = to;
        }
        std::fs::write(dir.join("info"), "host=nas\ninterval=1\nprice_per_kwh=0.5\n").unwrap();
        std::fs::write(dir.join("state"), format!("next.1m={}\nok={}\n", start + 6 * 3600, now - 600)).unwrap();
        let mut f = Fleet::new(&hosts(&[("nas", "127.0.0.1:1"), ("away", "127.0.0.1:2")]));
        f.copies = Some(td.0.clone());
        // nas was live, then went down: its stale values give way to the copy
        fake_host(&mut f, 0, b'n');
        f.hosts[0].state = HostState::Down;
        f.hosts[0].reconnect_at_ns = sys::mono_ns() + 4_000_000_000;
        fake_host(&mut f, 1, b'x');
        let mut s = Screen::default();
        s.resize(100, 20);
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        let text: Vec<String> = (0..20).map(|y| screen_line(&s, y)).collect();
        let all = text.join("\n");
        // 10m stays "10m" for the next 59 seconds (2m would turn into "121s"
        // after one second of a slow runner, #196)
        assert!(all.contains("collector copy · pulled 10m ago"), "{all}");
        assert!(f.hosts[0].copy_shown());
        assert!(all.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)), "the copy's CPU graph: {all}");
        assert!(!f.hosts[1].copy_shown());
        // the period view: today's energy from the copy, 120 W for the
        // part of today it holds (the minute now in it, at least)
        f.period_on = true;
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        let all: String = (0..20).map(|y| screen_line(&s, y)).collect::<Vec<_>>().join("\n");
        assert!(all.contains("nas (copy)"), "{all}");
        let e = f.hosts[0].energy.expect("energy from the copy");
        assert!(e.covered_s > 0.0 && (e.wh * 3600.0 / e.covered_s - 120.0).abs() < 0.01, "{e:?}");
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
        // the hello, with this protocol's version
        let mut hello = Vec::new();
        crate::auth::client_hs("").unwrap().first_frame(&mut hello);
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
        // regression: the name was cut to 32 characters only (up to 128
        // bytes), not to 32 bytes
        let hs = hosts(&[("local", "/x")]);
        let mut f = Fleet::new(&hs);
        let h = &mut f.hosts[0];
        let cases = [
            ("Ä".repeat(20), "Ä".repeat(16)), // 2-byte: 32 bytes exactly
            ("€".repeat(20), "€".repeat(10)), // 3-byte: 30, not 33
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
        // regression: the later entry's info arriving first left
        // both shown; a hidden host also drops its reconnect
        let hs = hosts(&[("local", "/x"), ("mac", "/y"), ("other", "/z")]);
        let names: [&[u8]; 3] = [b"host=mac\n", b"host=mac\n", b"host=gpu-box\n"];
        for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0], [1, 2, 0]] {
            let mut f = Fleet::new(&hs);
            let mut peers = Vec::new();
            for h in &mut f.hosts {
                let (a, b) = crate::sys::LocalStream::pair().unwrap();
                h.established(Stream::Local(a));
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
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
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
        let (a, mut b) = crate::sys::LocalStream::pair().unwrap();
        h.lost();
        h.established(Stream::Local(a));
        assert_ne!(&*state_label(h).0, "live");
        // the daemon's challenge: no token needed
        let mut fr = Vec::new();
        proto::auth::challenge_frame(&mut fr, proto::auth::Mode::Off, None);
        std::io::Write::write_all(&mut b, &fr).unwrap();
        assert!(matches!(h.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        drain(h);
        let (t, warn) = state_label(h);
        assert_ne!(&*t, "live");
        assert!(warn);
        // a live frame (t = 1 s, no values)
        let mut fr = Vec::new();
        proto::live_frame(&mut fr, 1000, std::iter::empty());
        std::io::Write::write_all(&mut b, &fr).unwrap();
        assert!(matches!(h.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        drain(h);
        assert_eq!(&*state_label(h).0, "live");
    }

    #[cfg(feature = "jobs")]
    #[test]
    fn fleet_jobs_asks_for_the_day_once_then_only_what_ended_since() {
        use std::io::{Read, Write};
        // the `since` of the jobs request the fleet sends now
        fn ask(f: &mut Fleet, srv: &mut crate::sys::LocalStream) -> i64 {
            f.hosts[0].jobs.req_ns = 0;
            f.set_sub(Sub::Jobs, &crate::tui::btheme::Opts::DEFAULT);
            let mut fr = [0u8; 14];
            srv.read_exact(&mut fr).unwrap();
            assert_eq!((fr[4], fr[13]), (proto::req::JOBS, 0));
            i64::from_le_bytes(fr[5..13].try_into().unwrap())
        }
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1")]));
        fake_host(&mut f, 0, b'g');
        let (a, mut srv) = crate::sys::LocalStream::pair().unwrap();
        srv.set_read_timeout(Some(std::time::Duration::from_millis(500))).unwrap();
        let h = &mut f.hosts[0];
        h.info.set(b"host=gpu-box\njobs=1\n");
        h.conn = Some(Conn::new(Stream::Local(a)));
        f.open = true;
        let now = sys::now();
        let s0 = ask(&mut f, &mut srv);
        assert!((now - 86400..=now - 86400 + 5).contains(&s0), "the whole day first");
        // the answer: one job ended 100 s ago
        let end = now - 100;
        let body = format!(r#"{{"live":[],"done":[{{"lease":"L3","unit":"u","start":{},"end":{end},"label":"lint"}}]}}"#, end - 50);
        let mut fr = ((body.len() + 1) as u32).to_le_bytes().to_vec();
        fr.push(resp::JOBS);
        fr.extend_from_slice(body.as_bytes());
        srv.write_all(&fr).unwrap();
        let h = &mut f.hosts[0];
        assert!(matches!(h.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        drain(h);
        assert!(h.jobs_feed.have());
        assert_eq!(ask(&mut f, &mut srv), end - 120, "then only what ended since the newest end held");
        f.sub_dirty = true;
        f.rebuild_sub(&crate::tui::btheme::Opts::DEFAULT, 0);
        assert!(f.jobs.feed.have());
        assert_eq!(f.jobs.feed.since(now), end - 120);
    }

    /// The fleet's job drill-down asks the job's own host for its series
    /// (`k`), browses to a job of another host and asks that one; a late
    /// answer from the first host is dropped, the second's is shown, and
    /// a reconnected host is asked again.
    #[test]
    fn fleet_job_drill_down_asks_each_jobs_own_host() {
        use crate::tui::fixtures::{GPU_JOBS, GPU_K_L51544, GPU_K_L51563, MAC_JOBS, MAC_K_L1148, NOW};
        use std::io::{Read, Write};
        let o = crate::tui::btheme::Opts::DEFAULT;
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1"), ("mac", "127.0.0.1:2")]));
        let mut srvs = Vec::new();
        for (i, (info, jobs)) in [(&b"host=gpu-box\njobs=1\n"[..], GPU_JOBS), (&b"host=mac\nos=macos\njobs=1\n"[..], MAC_JOBS)].into_iter().enumerate() {
            fake_host(&mut f, i, b'n');
            let (a, srv) = crate::sys::LocalStream::pair().unwrap();
            srv.set_read_timeout(Some(std::time::Duration::from_millis(500))).unwrap();
            let h = &mut f.hosts[i];
            h.info.set(info);
            h.conn = Some(Conn::new(Stream::Local(a)));
            h.jobs_feed.merge(jobs.as_bytes(), NOW);
            h.jobs.at_ns = sys::mono_ns();
            srvs.push(Some(srv));
        }
        f.mark_dups();
        f.open = true;
        f.sub_dirty = true;
        f.rebuild_sub(&o, 0);
        // gpu-box's running job, then the ended ones newest first: the
        // Mac's, then gpu-box's two
        assert_eq!(f.jobs.feed.running(), 1);
        assert!(f.jobs.open(0));
        assert_eq!(f.jobs.detail_host(), Some(0));
        // the `k` asked (the jobs requests besides are skipped)
        fn asked(srv: &mut crate::sys::LocalStream) -> String {
            loop {
                let mut len = [0u8; 4];
                srv.read_exact(&mut len).unwrap();
                let mut fr = vec![0u8; u32::from_le_bytes(len) as usize];
                srv.read_exact(&mut fr).unwrap();
                if fr[0] == proto::req::JOB_SERIES {
                    return String::from_utf8(fr[3..].to_vec()).unwrap();
                }
            }
        }
        // host `hi` answers with these series (written on a thread: they
        // are larger than a socket pair's buffer), read as they come
        fn answer(f: &mut Fleet, srvs: &mut [Option<crate::sys::LocalStream>], hi: usize, texts: &[&'static str]) {
            let mut srv = srvs[hi].take().unwrap();
            let texts = texts.to_vec();
            let t = std::thread::spawn(move || {
                for text in texts {
                    let p = crate::tui::fixtures::history(text);
                    let mut fr = ((p.len() + 1) as u32).to_le_bytes().to_vec();
                    fr.push(resp::COMPACT);
                    fr.extend_from_slice(&p);
                    srv.write_all(&fr).unwrap();
                }
                srv
            });
            while !t.is_finished() {
                f.read_host(hi, 20);
            }
            for _ in 0..5 {
                f.read_host(hi, 20);
            }
            srvs[hi] = Some(t.join().unwrap());
        }
        let frame = |f: &Fleet| {
            let mut s = Screen::default();
            s.resize(100, 30);
            f.jobs.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), None, "$", false);
            (0..s.h).map(|y| screen_line(&s, y) + "\n").collect::<String>()
        };
        f.set_sub(Sub::Jobs, &o);
        assert_eq!(asked(srvs[0].as_mut().unwrap()), "agent-coord-L51563-2166640.scope");
        // down to the Mac's job: asked of the Mac; then gpu-box's again
        assert!(f.jobs.nav(Nav::Down, 0));
        assert_eq!(f.jobs.detail_host(), Some(1));
        f.set_sub(Sub::Jobs, &o);
        assert_eq!(asked(srvs[1].as_mut().unwrap()), "L1148");
        assert!(f.jobs.nav(Nav::Down, 0));
        f.set_sub(Sub::Jobs, &o);
        assert_eq!(asked(srvs[0].as_mut().unwrap()), "L51544");
        // the Mac answers late: not gpu-box's job
        answer(&mut f, &mut srvs, 1, &[MAC_K_L1148]);
        assert!(f.jobs.waiting_series());
        // gpu-box answers in order: its first job's (dropped), then this one's
        answer(&mut f, &mut srvs, 0, &[GPU_K_L51563, GPU_K_L51544]);
        assert!(!f.jobs.waiting_series());
        let all = frame(&f);
        assert!(all.starts_with("gpu-box · jobs · train-eval moss") && all.contains(" 3 of 4 · ended "), "{all}");
        assert!(all.contains("── gpu busy % "), "{all}");
        // back up to the Mac's: asked again, shown as a Mac job
        assert!(f.jobs.nav(Nav::Up, 0));
        f.set_sub(Sub::Jobs, &o);
        assert_eq!(asked(srvs[1].as_mut().unwrap()), "L1148");
        answer(&mut f, &mut srvs, 1, &[MAC_K_L1148]);
        assert!(!f.jobs.waiting_series());
        let all = frame(&f);
        assert!(all.starts_with("mac · jobs · agent-coord go test") && all.contains(" 2 of 4 · ended "), "{all}");
        assert!(all.contains("pressure stalls: not measured on macOS"), "{all}");
        // to gpu-box's last; its connection drops before the answer: the
        // new connection is asked again
        assert!(f.jobs.nav(Nav::End, 0));
        f.set_sub(Sub::Jobs, &o);
        assert_eq!(asked(srvs[0].as_mut().unwrap()), "agent-coord-L51520-1964692.scope");
        let (a, mut srv) = crate::sys::LocalStream::pair().unwrap();
        srv.set_read_timeout(Some(std::time::Duration::from_millis(500))).unwrap();
        f.hosts[0].established(Stream::Local(a));
        f.hosts[0].hs = None;
        f.hosts[0].state = HostState::Live;
        f.set_sub(Sub::Jobs, &o);
        assert_eq!(asked(&mut srv), "agent-coord-L51520-1964692.scope");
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
                let min_h = card_min(w, h);
                let g0 = grid_for(w, h, n, 0);
                assert!(g0.vis >= 1 && g0.vis <= g0.rows);
                assert!(g0.rows * g0.cols >= n && (g0.rows - 1) * g0.cols < n);
                // the rows shown share the space exactly
                let sum: usize = (0..g0.vis).map(|r| g0.row_h(r)).sum();
                assert_eq!(g0.avail, sum);
                if g0.scrolls() {
                    // scrolling instead of squeezing: every card gets card_min(w, h)
                    if g0.avail >= min_h {
                        assert!(g0.row_h(g0.vis - 1) >= min_h);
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
                    if g0.avail >= min_h * g0.rows {
                        assert!(g0.row_h(g0.vis - 1) >= min_h);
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
    fn mobile_fleet_cards_keep_minimum_height_and_scroll_on_overflow() {
        let g = grid_for(44, 39, 4, 0);
        assert_eq!(g.cols, 1);
        assert!(g.scrolls());
        assert_eq!(g.vis, 3);
        assert!(g.row_h(0) >= MOBILE_CARD_MIN);
        assert!(g.row_h(2) >= MOBILE_CARD_MIN);
        assert_eq!(g.above(), 0);
        assert_eq!(g.below(4), 1);

        let g_short = grid_for(44, 33, 4, 0);
        assert!(g_short.scrolls());
        assert_eq!(g_short.vis, 2);
        assert!(g_short.row_h(1) >= MOBILE_CARD_MIN);
        assert_eq!(g_short.below(4), 2);

        let mut f = Fleet::new(&hosts(&[("alpha", "127.0.0.1:1"), ("bravo", "127.0.0.1:2"), ("charlie", "127.0.0.1:3"), ("delta", "127.0.0.1:4")]));
        for i in 0..4 {
            fake_host(&mut f, i, b'g');
            f.hosts[i].info.set(format!("host=node-{i}\ncpu=Test CPU\ngpu.g0=RTX 3090\n").as_bytes());
        }
        let mut s = Screen::default();
        s.resize(44, 39);
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        assert!(!f.table_on, "mobile Auto should stay in scrolling Cards mode");
        assert!(f.grid.scrolls());
        let all: String = (0..s.h).map(|y| screen_line(&s, y)).collect::<Vec<_>>().join("\n");
        let foot = screen_line(&s, s.h - 1);
        assert!(foot.contains("▼ 1 more"), "{foot}");
        assert!(all.matches("▲ cpu").count() == 3 && all.matches("gpu ▼").count() == 3, "{all}");
        assert!(all.contains("node-0") && all.contains("node-2") && !all.contains("node-3"), "{all}");

        assert!(f.nav(Nav::Down));
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        assert_eq!(f.scroll, 1);
        let foot = screen_line(&s, s.h - 1);
        let all: String = (0..s.h).map(|y| screen_line(&s, y)).collect::<Vec<_>>().join("\n");
        assert!(foot.contains("▲ 1 more"), "{foot}");
        assert!(all.contains("node-3") && !all.contains("node-0"), "{all}");
    }

    #[test]
    fn fleet_scrolls_past_16_hosts_counts_only_when_there_is_more_cards_clickable() {
        let list: Vec<CfgHost> = (0..100).map(|i| CfgHost { name: format!("h{i}"), addr: "/nonexistent".into(), ..Default::default() }).collect();
        for n in [1usize, 16, 40, 100] {
            let mut f = Fleet::new(&list[..n]);
            f.layout = table::Layout::Cards;
            assert_eq!(f.extra, 0);
            for i in 0..n {
                fake_host(&mut f, i, b"gnx"[i % 3]);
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
                    draw(&mut f, &Ctx::DEFAULT, &mut s, "", Some(&mut hits));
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
        let list: Vec<CfgHost> = (0..MAX_HOSTS + 4).map(|_| CfgHost { name: "h".into(), addr: "/nonexistent".into(), ..Default::default() }).collect();
        let mut f = Fleet::new(&list);
        assert_eq!(f.extra, 4);
        let mut s = Screen::default();
        s.resize(200, 60);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        assert!(screen_line(&s, s.h - 1).contains("+4 not shown"));
    }

    fn found(name: &str, addr: &str, auth: bool) -> crate::discovery::Found {
        crate::discovery::Found { name: name.into(), addr: addr.parse().unwrap(), proto: 3, auth }
    }

    #[test]
    fn fleet_found_hosts_are_merged_once_and_one_without_a_token_is_never_connected() {
        let dir = std::env::temp_dir().join(format!("bedside-fleet-found-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gpu-box"), "laptop 00\n").unwrap();
        let hs = hosts(&[("local", "/x"), ("nas", "192.0.2.30:7777")]);
        let mut f = Fleet::new(&hs);
        // off unless asked for
        assert!(!f.merge_found(vec![found("gpu-box", "192.0.2.20:7777", true)]));
        let d = crate::config::Discovery { browse: true, keys: dir.clone(), ..Default::default() };
        f.set_browse(&d);
        f.hosts[0].info.set(b"host=mac\n");
        let list = vec![
            found("NAS", "192.0.2.31:7777", true),    // a [hosts] name (case ignored)
            found("other", "192.0.2.30:7777", false), // a [hosts] address
            found("mac", "192.0.2.10:7777", true),    // the name a shown host reported
            found("self", "127.0.0.1:7777", true),    // this machine
            found("gpu-box", "192.0.2.20:7777", true),
            found("pi", "192.0.2.40:7777", true),
            found("open", "192.0.2.50:7777", false),
        ];
        assert!(f.merge_found(list.clone()));
        let names: Vec<(&str, usize, bool, bool)> = f.hosts.iter().map(|h| (h.name.as_str(), h.idx, h.found, h.no_token)).collect();
        assert_eq!(names, [("local", 0, false, false), ("nas", 1, false, false), ("gpu-box", 2, true, false), ("pi", 3, true, true), ("open", 4, true, false)]);
        assert_eq!(f.hosts[2].token, format!("file:{}", dir.join("gpu-box").display()));
        assert!(f.hosts[3].token.is_empty() && f.hosts[4].token.is_empty());
        assert!(
            f.hosts[3].hint[0].contains("bedside token add") && f.hosts[3].hint[1].ends_with(&format!("{}pi", std::path::MAIN_SEPARATOR)),
            "{:?}",
            f.hosts[3].hint
        );
        // the app's host list takes them in their numbers' order, once
        let added: Vec<String> = f.take_added().into_iter().map(|(i, h, nt)| format!("{i} {} {} {nt}", h.name, h.addr)).collect();
        assert_eq!(added, ["2 gpu-box 192.0.2.20:7777 false", "3 pi 192.0.2.40:7777 true", "4 open 192.0.2.50:7777 false"]);
        assert!(f.take_added().is_empty());
        // a second browse adds nothing new
        assert!(!f.merge_found(list));
        assert_eq!(f.hosts.len(), 5);
        // opening connects to the others, never to the one without a token
        f.open();
        assert!(f.hosts[2].res.is_some() || f.hosts[2].pend.is_some() || f.hosts[2].state != HostState::Idle);
        let pi = &f.hosts[3];
        assert!(pi.res.is_none() && pi.pend.is_none() && pi.conn.is_none() && pi.state == HostState::Idle);
        f.close();
        // its card says so, with the command (not at privacy 1)
        let mut s = Screen::default();
        s.resize(120, 40);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        let all: String = (0..s.h).map(|y| screen_line(&s, y) + "\n").collect();
        assert!(all.contains("found, no token") && all.contains("bedside token add") && all.contains("found"), "{all}");
        assert_eq!(s.clipped, 0);
        // saving its key file is enough: the next open gives it the token
        std::fs::write(dir.join("pi"), "laptop 00\n").unwrap();
        f.open();
        assert!(!f.hosts[3].no_token && f.hosts[3].token.ends_with("pi"));
        assert!(f.hosts[3].res.is_some() || f.hosts[3].pend.is_some() || f.hosts[3].state != HostState::Idle);
        let added = f.take_added();
        assert_eq!(added.len(), 1);
        assert_eq!((added[0].0, added[0].1.name.as_str(), added[0].2), (3, "pi", false));
        f.close();
        // a daemon with auth off gets no token, even with [discovery] token set
        let mut g = Fleet::new(&hosts(&[("local", "/x")]));
        g.set_browse(&crate::config::Discovery { token: "env:BEDSIDE_NO_SUCH_VAR".into(), ..Default::default() });
        g.merge_found(vec![found("open", "192.0.2.50:7777", false), found("locked", "192.0.2.51:7777", true)]);
        assert_eq!((g.hosts[1].token.as_str(), g.hosts[2].token.as_str()), ("", "env:BEDSIDE_NO_SUCH_VAR"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fleet_found_hosts_are_capped() {
        let mut f = Fleet::new(&hosts(&[("local", "/x")]));
        f.set_browse(&crate::config::Discovery { browse: true, ..Default::default() });
        let list: Vec<_> = (0..100).map(|i| found(&format!("h{i}"), &format!("192.0.2.{i}:7777"), false)).collect();
        f.merge_found(list);
        assert_eq!(f.hosts.len(), 1 + crate::discovery::MAX_FOUND);
        let list: Vec<_> = (0..10).map(|i| found(&format!("k{i}"), &format!("198.51.100.{i}:7777"), false)).collect();
        assert!(!f.merge_found(list), "the cap holds across browses");
        // one found before, now at another address: moved, not added
        f.merge_found(vec![found("h3", "192.0.2.203:7788", false)]);
        assert_eq!(f.hosts.len(), 1 + crate::discovery::MAX_FOUND);
        assert_eq!(f.hosts[4].addr, "192.0.2.203:7788");
        assert_eq!(f.take_added().last().map(|(i, h, _)| (*i, h.addr.clone())), Some((4, "192.0.2.203:7788".into())));
    }

    /// The fleet's cards and table and its agents and jobs views: at
    /// privacy 1 and 2 no job, agent, repository, session or program path
    /// shows, and the same job or repository has one number on every host.
    #[cfg(all(feature = "agents", feature = "jobs"))]
    #[test]
    fn privacy_hides_work_in_the_fleet_views() {
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1"), ("nas", "127.0.0.1:2")]));
        let now = sys::now();
        let agents = br#"{"t":1796724000,"details":true,"live":[{"kind":"claude","state":"working","model":"claude-opus-5-5","session":"zqsess-1","cwd":"/home/u/zqrepo","repo":"/home/u/zqrepo","worktree":"zqagent-wt","title":"zqtitle one","start":1796720000,"last":1796723990,"cpu":12.5,"rss":3145728,"tok_min":4500,"tok":3070,"cost":1.25}],"today":[]}"#;
        let jobs = format!(
            r#"{{"live":[{{"lease":"L1","label":"zqjob-build","as":"zqagent-wt","agent_kind":"claude","agent_session":"zqsess-1","now":{{"w":40}}}}],"done":[{{"lease":"D1","label":"zqjob-test","end":{},"wall":60}}],"agent_coord":true}}"#,
            now - 60
        );
        for (i, kind) in [(0, b'g'), (1, b'n')] {
            fake_host(&mut f, i, kind);
            let h = &mut f.hosts[i];
            let info = format!("{}agents=claude\njobs=1\n", h.info.as_str());
            h.info.set(info.as_bytes());
            // Linux: the comm only; the command line was in a home directory
            h.on_top(b"sort=cpu\nkeys=cpu\n\n7\tu\t99.0\t1\t0\t0\t-\t-\t1\tzqtool\t/home/u/zqproj/zqtool --x\n");
            assert!(h.top_home && h.top_name == "zqtool", "{}", h.top_name);
            h.agents.ans = crate::tui::agentsview::parse_answer(agents);
            h.agents.at_ns = sys::mono_ns();
            h.jobs_feed.merge(jobs.as_bytes(), now);
            h.jobs.at_ns = sys::mono_ns();
        }
        let mut s = Screen::default();
        for lvl in 0..3 {
            let anon = crate::tui::anon::Anon::new();
            let cx = Ctx { privacy: lvl, anon: &anon, ..Ctx::DEFAULT };
            let mut frames = Vec::new();
            for (w, h) in [(260, 40), (60, 40)] {
                s.resize(w, h);
                s.clear();
                f.sub = Sub::Cards;
                f.layout = if w > 100 { table::Layout::Cards } else { table::Layout::Table };
                draw(&mut f, &cx, &mut s, "", None);
                frames.push(("cards", (0..s.h).map(|y| screen_line(&s, y) + "\n").collect::<String>()));
                for sub in [Sub::Agents, Sub::Jobs] {
                    s.clear();
                    f.sub = sub;
                    f.sub_dirty = true;
                    draw_sub(&mut f, &cx, &mut s);
                    frames.push((if sub == Sub::Agents { "agents" } else { "jobs" }, (0..s.h).map(|y| screen_line(&s, y) + "\n").collect::<String>()));
                }
            }
            // the cards name each host's busiest program
            assert!(frames[0].1.contains("top "), "{}", frames[0].1);
            for (what, all) in &frames {
                assert_eq!(all.contains("zq"), lvl == 0 && (*what != "cards" || all.contains("top ")), "{what} at privacy {lvl}:\n{all}");
                assert!(lvl == 0 || !all.contains("/home/u"), "{what} at privacy {lvl}:\n{all}");
            }
            if lvl > 0 {
                // one number per job, agent, repository and session, whichever host
                let jobs = &frames[2].1;
                assert_eq!(jobs.matches("job 1 ").count(), 2, "{jobs}");
                assert_eq!(jobs.matches("agent 1 L1").count(), 2, "{jobs}");
                let ag = &frames[1].1;
                assert_eq!(ag.matches("repo 1 (agent 1) · session 1").count(), 2, "{ag}");
                assert!(frames[0].1.contains("host 1") && !frames[0].1.contains("gpu-box"), "{}", frames[0].1);
            }
        }
    }

    #[cfg(feature = "agents")]
    #[test]
    fn corrupt_agents_answer_resets_at_ns_and_clears_table_cache() {
        use std::io::Write;
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1")]));
        fake_host(&mut f, 0, b'g');
        let (a, mut srv) = crate::sys::LocalStream::pair().unwrap();
        f.hosts[0].conn = Some(Conn::new(Stream::Local(a)));

        let send_agents = |srv: &mut crate::sys::LocalStream, body: &[u8]| {
            let mut fr = ((body.len() + 1) as u32).to_le_bytes().to_vec();
            fr.push(resp::AGENTS);
            fr.extend_from_slice(body);
            srv.write_all(&fr).unwrap();
        };

        let mut s = Screen::default();
        s.resize(120, 20);
        let valid = br#"{"t":1796724000,"live":[],"today":[{"kind":"claude","tok":500,"cost":1.25,"sessions":1}],"periods":[{"name":"today","kinds":[{"kind":"claude","tok":500,"cost":1.25,"sessions":1}]}]}"#;
        send_agents(&mut srv, valid);
        f.read_host(0, 1000);
        assert!(f.hosts[0].agents.ans.is_some());
        assert_ne!(f.hosts[0].agents.at_ns, 0);
        table::draw_period(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        assert_ne!(f.hosts[0].ag_at_ns, 0);
        assert!(!f.hosts[0].ag_periods.is_empty());

        f.sub_dirty = false;
        send_agents(&mut srv, b"not json");
        f.read_host(0, 1000);
        assert!(f.hosts[0].agents.ans.is_none());
        assert_eq!(f.hosts[0].agents.at_ns, 0);
        assert!(f.sub_dirty);
        table::draw_period(&mut f, &Ctx::DEFAULT, &mut s, "", None);
        assert_eq!(f.hosts[0].ag_at_ns, 0);
        assert!(f.hosts[0].ag_periods.is_empty());
    }
}
