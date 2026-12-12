//! `vitals daemon`: sample every interval, append to the store, serve the
//! read-only API on a Unix socket and optional TCP listeners.
use crate::codec::{MISSING, Put, Reader};
use crate::collect::Collector;
use crate::config::Config;
use crate::db::Db;
use crate::jobs::Tracker;
use crate::plug::Plug;
use crate::procs;
use crate::proto::{self, req, resp};
use crate::series::{Registry, Sample};
use crate::sys::{self, AsRawFd, LocalListener, POLLERR, POLLHUP, POLLIN, POLLOUT, PollFd, RawFd};
use crate::elog;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_CLIENTS: usize = 64;
/// Requests are not answered while more than this much output is unread;
/// one answer (at most `proto::MAX_FRAME`) may go beyond it.
const MAX_OUT: usize = 8 << 20;
/// A client whose unread output passes this is dropped (cannot happen to a
/// client that sends requests: see `MAX_OUT`; a stalled subscriber is
/// dropped at `MAX_OUT`).
const MAX_OUT_HARD: usize = MAX_OUT + proto::MAX_FRAME as usize + (1 << 20);
/// Largest request frame (type + payload), as in docs/PROTOCOL.md.
const MAX_REQ: usize = proto::MAX_REQUEST as usize;
/// A client that has not subscribed and has neither sent a request nor
/// taken output for this long is closed.
const IDLE_NS: u64 = 30_000_000_000;
const LISTEN_RETRY_NS: u64 = 30_000_000_000;
/// Pending-connection queue of each listener, as in the Zig daemon. std
/// listens with 128; a short queue matters when the daemon stalls (a
/// SIGSTOP, a starved process): once it is full, connects are refused at
/// once, so a TUI falls back to sampling locally instead of waiting on a
/// connection the daemon will not answer, and few dead connections pile
/// up for the daemon to wade through when it resumes.
const LISTEN_BACKLOG: i32 = 16;

static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

#[cfg(windows)]
pub fn install_signals() {
    crate::win::console::on_ctrl_event(|| {
        STOP.store(true, Ordering::Release);
        std::thread::sleep(std::time::Duration::from_secs(5));
    });
}

#[cfg(unix)]
pub fn install_signals() {
    // SAFETY: the handler only stores to an atomic (async-signal-safe).
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

pub fn stopping() -> bool {
    STOP.load(Ordering::Acquire)
}

/// Exclusive lock on <data>/lock (held for the life of the returned file).
pub fn lock_data_dir(cfg: &Config) -> io::Result<File> {
    sys::mkdirp(&cfg.data_dir)?;
    let mut o = OpenOptions::new();
    sys::private(o.read(true).write(true).create(true).truncate(false));
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 0);
    #[cfg(windows)]
    let f = {
        let mut tries = 0;
        loop {
            match o.open(cfg.data_dir.join("lock")) {
                Err(e) if e.raw_os_error() == Some(32) && tries < 20 => tries += 1,
                Err(e) if e.raw_os_error() == Some(32) => return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning")),
                r => break r?,
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    #[cfg(unix)]
    let f = o.open(cfg.data_dir.join("lock"))?;
    #[cfg(unix)]
    // SAFETY: valid fd owned by f.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning"));
    }
    Ok(f)
}

enum Listener {
    Unix(LocalListener),
    Tcp(TcpListener),
}

impl Listener {
    fn fd(&self) -> RawFd {
        match self {
            Listener::Unix(l) => l.as_raw_fd(),
            Listener::Tcp(l) => l.as_raw_fd(),
        }
    }
    fn accept(&self) -> io::Result<proto::Stream> {
        match self {
            Listener::Unix(l) => l.accept().map(|(s, _)| proto::Stream::Unix(s)),
            Listener::Tcp(l) => l.accept().map(|(s, _)| {
                let _ = s.set_nodelay(true);
                proto::Stream::Tcp(s)
            }),
        }
    }
}

struct Client {
    stream: proto::Stream,
    inbuf: Vec<u8>,
    out: Vec<u8>,
    /// bytes of `out` already written to the socket
    out_pos: usize,
    subscribed: bool,
    dir_gen: u32,
    tcp: bool,
    dead: bool,
    /// last accept, complete request or successful write (monotonic ns)
    active_ns: u64,
}

impl Client {
    fn new(stream: proto::Stream, tcp: bool, now: u64) -> Client {
        Client { stream, inbuf: Vec::new(), out: Vec::new(), out_pos: 0, subscribed: false, dir_gen: u32::MAX, tcp, dead: false, active_ns: now }
    }

    /// Unread output.
    fn pending(&self) -> usize {
        self.out.len() - self.out_pos
    }

    /// Write as much buffered output as the socket takes.
    fn flush(&mut self) {
        while self.pending() > 0 {
            match self.stream.write(&self.out[self.out_pos..]) {
                Ok(0) => {
                    self.dead = true;
                    return;
                }
                Ok(n) => {
                    self.active_ns = sys::mono_ns();
                    self.out_pos += n;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => break,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
        if self.out_pos == self.out.len() {
            self.out.clear();
            self.out_pos = 0;
        } else if self.out_pos >= 1 << 20 {
            self.out.drain(..self.out_pos);
            self.out_pos = 0;
        }
        if self.pending() > MAX_OUT_HARD {
            self.dead = true;
        }
    }

    /// Read what the socket has, keeping at most one full request frame
    /// buffered beyond what has been answered. While the unread output is
    /// over `MAX_OUT` nothing is read (back-pressure).
    fn read_input(&mut self) {
        let mut buf = [0u8; 16384];
        while self.pending() <= MAX_OUT && self.inbuf.len() < 4 + MAX_REQ {
            let room = buf.len().min(4 + MAX_REQ - self.inbuf.len());
            match self.stream.read(&mut buf[..room]) {
                Ok(0) => {
                    self.dead = true;
                    return;
                }
                Ok(n) => self.inbuf.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => break,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
            // whole frames are taken out by next_frame between reads
            if self.inbuf.len() >= 4 {
                let len = u32::from_le_bytes(self.inbuf[..4].try_into().unwrap()) as usize;
                if len == 0 || len > MAX_REQ {
                    self.dead = true;
                    return;
                }
                if self.inbuf.len() >= 4 + len {
                    break;
                }
            }
        }
    }

    /// Size of the next complete request, if the client may be answered
    /// now (its unread output is at most `MAX_OUT`).
    fn next_frame(&mut self) -> Option<usize> {
        if self.dead || self.pending() > MAX_OUT || self.inbuf.len() < 4 {
            return None;
        }
        let len = u32::from_le_bytes(self.inbuf[..4].try_into().unwrap()) as usize;
        if len == 0 || len > MAX_REQ {
            self.dead = true;
            return None;
        }
        if self.inbuf.len() < 4 + len {
            return None;
        }
        Some(4 + len)
    }
}

/// The client that has been idle longest and has not subscribed.
fn oldest_idle(clients: &[Client]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, c) in clients.iter().enumerate() {
        if c.subscribed {
            continue;
        }
        if best.is_none_or(|b| c.active_ns < clients[b].active_ns) {
            best = Some(i);
        }
    }
    best
}

/// Serve a new connection. When all slots are taken, the client that has
/// been idle longest (not subscribed) makes room; if every client is
/// subscribed, the new one is closed (dropped).
fn add_client(clients: &mut Vec<Client>, s: proto::Stream, tcp: bool, now: u64) -> Result<(), &'static str> {
    clients.retain(|c| !c.dead);
    if clients.len() >= MAX_CLIENTS {
        let victim = oldest_idle(clients).ok_or("Full")?;
        clients.swap_remove(victim);
    }
    s.set_nonblocking(true).map_err(|_| "Sys")?;
    clients.push(Client::new(s, tcp, now));
    Ok(())
}

/// Close clients that have not subscribed and have been idle for `IDLE_NS`
/// (no request, no output taken): idle or half-open connections must not
/// hold the 64 slots.
fn sweep_idle(clients: &mut [Client], now: u64) {
    for c in clients {
        if !c.subscribed && now.saturating_sub(c.active_ns) >= IDLE_NS {
            c.dead = true;
        }
    }
}

fn listen_unix(path: &str) -> io::Result<LocalListener> {
    // a stale socket from a crashed daemon: remove it if nobody answers
    if proto::connect(path).is_ok() {
        return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning"));
    }
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(path);
        if let Some(parent) = std::path::Path::new(path).parent() {
            sys::mkdirp(parent)?;
        }
    }
    let l = LocalListener::bind(path)?;
    #[cfg(unix)]
    {
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        set_backlog(l.as_raw_fd())?;
    }
    l.set_nonblocking(true)?;
    Ok(l)
}

/// Bind a numeric "ip:port" (or "[v6]:port", port defaults to 7777).
fn listen_tcp(addr: &str) -> io::Result<TcpListener> {
    let (host, port) = proto::split_host_port(addr, proto::PORT_DEFAULT);
    let ip: std::net::IpAddr = host.parse().map_err(|_| io::Error::new(ErrorKind::InvalidInput, "Resolve"))?;
    // std sets SO_REUSEADDR on Unix
    let l = TcpListener::bind(SocketAddr::new(ip, port))?;
    set_backlog(l.as_raw_fd())?;
    l.set_nonblocking(true)?;
    Ok(l)
}

/// listen(2) again on a listening socket: Linux and macOS take the new
/// queue length.
fn set_backlog(fd: RawFd) -> io::Result<()> {
    #[cfg(windows)]
    return crate::win::net::set_backlog(fd, LISTEN_BACKLOG);
    #[cfg(unix)]
    {
        // SAFETY: fd is a valid listening socket owned by the caller.
        if unsafe { libc::listen(fd, LISTEN_BACKLOG) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub struct Daemon<'a> {
    cfg: &'a Config,
    reg: Registry,
    db: Db,
    col: Collector,
    sample: Sample,
    jobs: Option<Tracker>,
    plug: Option<Plug>,
    listeners: Vec<Listener>,
    clients: Vec<Client>,
    socket_path: String,
    info: Vec<u8>,
    host: String,
    _lock: File,
    last_info_ns: u64,
    pub ticks: u64,
    pub sample_ns_total: u64,
    /// TCP listen addresses that failed to bind (e.g. at boot before the
    /// tailnet address exists, or port in use); retried every 30 s.
    pending_listen: Vec<String>,
    last_listen_try_ns: u64,
    /// per-process statistics, scanned only while a client asks (`p`)
    procs: procs::Scanner,
    procs_until_ns: u64,
    /// CPU package power over the current scan window (energy split)
    procs_w: procs::PowerMean,
}

/// Process scans while asked: every tick, but at most every 2 s (a scan
/// reads a few files per process: ~5 ms for 600 processes).
impl<'a> Daemon<'a> {
    pub fn new(cfg: &'a Config) -> io::Result<Daemon<'a>> {
        let lock = lock_data_dir(cfg)?;
        let mut db = Db::new(&cfg.data_dir, cfg.tiers)?;
        db.sync_every_ns = cfg.fsync_seconds as u64 * 1_000_000_000;
        let mut reg = Registry::new();
        let col = Collector::new(&mut reg)?;
        let plug = if cfg.plug.url.is_empty() {
            None
        } else {
            Plug::new(&cfg.plug, &mut reg).map_err(|e| elog!("plug: {e}")).ok()
        };
        let jobs = if cfg.jobs { Some(Tracker::new(cfg)?) } else { None };
        Ok(Daemon {
            cfg,
            reg,
            db,
            col,
            sample: Sample::new(),
            jobs,
            plug,
            listeners: Vec::new(),
            clients: Vec::new(),
            socket_path: String::new(),
            info: Vec::new(),
            host: sys::hostname(),
            _lock: lock,
            last_info_ns: 0,
            ticks: 0,
            sample_ns_total: 0,
            pending_listen: Vec::new(),
            last_listen_try_ns: 0,
            procs: procs::Scanner::new(),
            procs_until_ns: 0,
            procs_w: procs::PowerMean::default(),
        })
    }

    pub fn series_count(&self) -> usize {
        self.reg.count()
    }

    fn build_info(&mut self) {
        let c = self.cfg;
        let mut s = format!(
            "host={}\nversion={VERSION}\nproto={}\ninterval={}\nsource=daemon\nimpl=vitals\n",
            self.host,
            proto::VERSION,
            c.interval
        );
        self.col.info(&mut s);
        if let Some(p) = c.price_per_kwh {
            s += &format!("price_per_kwh={p}\ncurrency={}\n", c.currency);
        }
        s += &format!("baseline_watts={}\npsu_efficiency={}\n", c.baseline_watts, c.psu_efficiency);
        s += if self.jobs.is_some() { "jobs=1\n" } else { "jobs=0\n" };
        s += &format!("procs={}\n", self.procs.keys_text());
        self.info = s.into_bytes();
    }

    pub fn run(&mut self) -> io::Result<()> {
        let now = sys::now();
        self.db.recover(&mut self.reg, now)?;
        match listen_unix(&self.cfg.socket) {
            Ok(l) => {
                self.listeners.push(Listener::Unix(l));
                self.socket_path = self.cfg.socket.clone();
            }
            Err(e) => {
                elog!("cannot listen on {}: {e}", self.cfg.socket);
                if e.kind() == ErrorKind::AddrInUse {
                    return Err(e);
                }
            }
        }
        for addr in &self.cfg.listen {
            match listen_tcp(addr) {
                Ok(l) => self.listeners.push(Listener::Tcp(l)),
                Err(e) => {
                    elog!("cannot listen on {addr}: {e}; retrying every 30 s");
                    self.pending_listen.push(addr.clone());
                }
            }
        }
        self.last_listen_try_ns = sys::mono_ns();
        // prime rate counters
        self.sample.reset(self.reg.count(), now);
        self.col.sample(&mut self.reg, &mut self.sample);
        self.build_info();
        self.last_info_ns = sys::mono_ns();
        let iv = self.cfg.interval as i128 * 1_000_000_000;
        let mut next_ns = sys::now_ns().div_euclid(iv) * iv + iv;
        let mut pfds: Vec<PollFd> = Vec::new();
        while !stopping() {
            let wait_ns = next_ns - sys::now_ns();
            if wait_ns <= 0 {
                let t = next_ns.div_euclid(1_000_000_000) as i64;
                if let Err(e) = self.tick(t) {
                    elog!("tick failed: {e}");
                }
                next_ns += iv;
                let behind = sys::now_ns() - next_ns;
                if behind > 0 {
                    next_ns += behind.div_euclid(iv) * iv + iv;
                }
                continue;
            }
            pfds.clear();
            pfds.extend(self.listeners.iter().map(|l| sys::pollfd(l.fd(), POLLIN)));
            pfds.extend(self.clients.iter().map(|c| {
                sys::pollfd(
                    c.stream.as_raw_fd(),
                    // over the output cap: only write until the client catches up
                    if c.pending() > MAX_OUT { 0 } else { POLLIN } | if c.pending() > 0 { POLLOUT } else { 0 },
                )
            }));
            let ms = (wait_ns / 1_000_000 + 1).min(1000) as i32;
            let n = sys::poll(&mut pfds, ms);
            sweep_idle(&mut self.clients, sys::mono_ns());
            if n <= 0 {
                self.clients.retain(|c| !c.dead);
                continue;
            }
            let nl = self.listeners.len();
            // clients first: accepting may evict one and reorder the list
            let ncl = pfds.len() - nl;
            for i in 0..ncl {
                let re = pfds[nl + i].revents;
                if re & (POLLIN | POLLHUP | POLLERR) != 0 {
                    self.read_client(i);
                }
                if re & POLLOUT != 0 {
                    self.clients[i].flush();
                    // requests held back by the output cap
                    self.answer(i);
                }
                // the peer is gone while output is held back: nothing to read
                if re & (POLLHUP | POLLERR) != 0 && self.clients[i].pending() > MAX_OUT {
                    self.clients[i].dead = true;
                }
            }
            self.clients.retain(|c| !c.dead);
            for (i, p) in pfds[..nl].iter().enumerate() {
                if p.revents & POLLIN != 0 {
                    self.accept(i);
                }
            }
        }
        self.db.sync();
        Ok(())
    }

    fn accept(&mut self, li: usize) {
        loop {
            let Ok(s) = self.listeners[li].accept() else { return };
            let tcp = matches!(self.listeners[li], Listener::Tcp(_));
            // refused: dropping the stream closes the connection
            let _ = add_client(&mut self.clients, s, tcp, sys::mono_ns());
        }
    }

    fn retry_listeners(&mut self) {
        let mut still = Vec::new();
        for addr in std::mem::take(&mut self.pending_listen) {
            match listen_tcp(&addr) {
                Ok(l) => {
                    elog!("now listening on {addr}");
                    self.listeners.push(Listener::Tcp(l));
                }
                Err(_) => still.push(addr),
            }
        }
        self.pending_listen = still;
    }

    fn tick(&mut self, t: i64) -> io::Result<()> {
        let t0 = sys::mono_ns();
        self.sample.reset(self.reg.count(), t);
        self.col.sample(&mut self.reg, &mut self.sample);
        if let Some(p) = &mut self.plug {
            p.sample(&mut self.sample);
        }
        if let Some(j) = &mut self.jobs {
            j.tick(t, &mut self.col);
        }
        let now = sys::mono_ns();
        // processes: while asked, every 2 s, or 4 s on hosts with many
        // processes (procs::next_period)
        if now < self.procs_until_ns {
            let w = self.cpu_watts();
            self.procs_w.add(w);
            if self.procs.due(now, 100_000_000) {
                let mean = self.procs_w.take(w);
                self.procs.scan(now, mean);
            }
        }
        // nobody is asking any more: drop the kept /proc fds and old readings
        if now >= self.procs_until_ns && self.procs.last_ns != 0 {
            self.procs.reset();
            self.procs_w = procs::PowerMean::default();
        }
        // a series registered after reset() but never set must still get an id slot
        if self.sample.vals.len() < self.reg.count() {
            self.sample.vals.resize(self.reg.count(), MISSING);
        }
        self.db.append(&mut self.reg, t, &self.sample.vals)?;
        self.sample_ns_total += sys::mono_ns() - t0;
        self.ticks += 1;
        if !self.pending_listen.is_empty() && sys::mono_ns() - self.last_listen_try_ns >= LISTEN_RETRY_NS {
            self.last_listen_try_ns = sys::mono_ns();
            self.retry_listeners();
        }
        if sys::mono_ns() - self.last_info_ns > 60_000_000_000 {
            self.build_info();
            self.last_info_ns = sys::mono_ns();
        }
        // live stream
        let generation = self.reg.generation;
        let mut dir = Vec::new();
        let mut live = Vec::new();
        for i in 0..self.clients.len() {
            if !self.clients[i].subscribed || self.clients[i].dead {
                continue;
            }
            // a subscriber that stopped reading
            if self.clients[i].pending() > MAX_OUT {
                self.clients[i].dead = true;
                continue;
            }
            if self.clients[i].dir_gen != generation {
                if dir.is_empty() {
                    self.write_directory(&mut dir);
                }
                self.clients[i].out.extend_from_slice(&dir);
                self.clients[i].dir_gen = generation;
            }
            if live.is_empty() {
                self.write_live(&mut live);
            }
            let c = &mut self.clients[i];
            c.out.extend_from_slice(&live);
            c.flush();
        }
        self.clients.retain(|c| !c.dead);
        Ok(())
    }

    fn write_directory(&self, b: &mut Vec<u8>) {
        let at = proto::begin(b, resp::DIRECTORY);
        b.u32le(self.reg.generation);
        b.u16le(self.reg.count() as u16);
        for s in &self.reg.list {
            proto::str16(b, &s.name);
            b.u32le(s.scale);
        }
        proto::end(b, at);
    }

    fn write_live(&self, b: &mut Vec<u8>) {
        let at = proto::begin(b, resp::LIVE);
        b.i64le(self.sample.t);
        b.u16le(self.sample.vals.len() as u16);
        for &v in &self.sample.vals {
            b.i32le(if v == MISSING { proto::NONE } else { proto::clamp32(v) });
        }
        proto::end(b, at);
    }

    fn read_client(&mut self, i: usize) {
        while !self.clients[i].dead {
            let before = self.clients[i].inbuf.len();
            self.clients[i].read_input();
            self.answer(i);
            // stop when the socket had nothing new or output is over the cap
            if self.clients[i].inbuf.len() == before || self.clients[i].pending() > MAX_OUT {
                break;
            }
        }
    }

    /// Answer buffered requests while the client's unread output allows.
    fn answer(&mut self, i: usize) {
        while let Some(size) = self.clients[i].next_frame() {
            let inbuf = std::mem::take(&mut self.clients[i].inbuf);
            let mut out = std::mem::take(&mut self.clients[i].out);
            if let Err(e) = self.handle(i, inbuf[4], &inbuf[5..size], &mut out) {
                let at = proto::begin(&mut out, resp::ERR);
                out.extend_from_slice(e.as_bytes());
                proto::end(&mut out, at);
            }
            let c = &mut self.clients[i];
            c.out = out;
            c.inbuf = inbuf;
            c.inbuf.drain(..size);
            c.active_ns = sys::mono_ns();
        }
        self.clients[i].flush();
    }

    /// Answer one request into `out`; Err(name) becomes an 'E' frame.
    /// CPU package power for the Linux per-process energy estimate.
    fn cpu_watts(&self) -> Option<f64> {
        ["p.pkg", "p.apu.cpu"].iter().find_map(|n| crate::collect::sval(&self.reg, &self.sample, self.reg.find(n)?))
    }

    /// Answer a process request. A cold start (nobody asked in the last
    /// 10 s) scans once and answers without rates (window=0); clients ask
    /// again a second later. The daemon never sleeps for a client.
    fn answer_procs(&mut self, tcp: bool, payload: &[u8], out: &mut Vec<u8>) {
        let mut r = Reader::new(payload);
        let kraw = r.byte().unwrap_or(0);
        let n = r.u16le().unwrap_or(20);
        let key = match procs::Key::from_u8(kraw) {
            Some(k) if self.procs.keys()[k as usize] => k,
            _ => procs::Key::Cpu,
        };
        let now = sys::mono_ns();
        if key == procs::Key::Net {
            self.procs.want_net(now);
        }
        if now >= self.procs_until_ns || self.procs.last_ns == 0 {
            self.procs.reset();
            self.procs_w = procs::PowerMean::default();
            self.procs.scan(now, self.cpu_watts());
        } else if self.procs.due(now, 0) {
            // a request before the next tick: fresh rates
            let mean = self.procs_w.take(self.cpu_watts());
            self.procs.scan(now, mean);
        }
        self.procs_until_ns = sys::mono_ns() + 10_000_000_000;
        let args = match self.cfg.proc_args.as_str() {
            "all" => true,
            "none" => false,
            _ => !tcp,
        };
        let at = proto::begin(out, resp::PROCS);
        let mut s = String::new();
        self.procs.write(&mut s, procs::Opts { key, n: (n as usize).max(1), args });
        out.extend_from_slice(s.as_bytes());
        proto::end(out, at);
    }

    fn handle(&mut self, ci: usize, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        match ty {
            req::INFO => {
                let at = proto::begin(out, resp::INFO);
                out.extend_from_slice(&self.info);
                proto::end(out, at);
            }
            req::SUBSCRIBE => {
                self.clients[ci].subscribed = true;
                self.write_directory(out);
                self.clients[ci].dir_gen = self.reg.generation;
                if self.sample.t != 0 {
                    self.write_live(out);
                }
            }
            req::QUERY => {
                let mut r = Reader::new(payload);
                let (start, stop) = (r.i64le().map_err(|_| "Corrupt")?, r.i64le().map_err(|_| "Corrupt")?);
                let step = r.u32le().map_err(|_| "Corrupt")?.max(1);
                let n = r.u16le().map_err(|_| "Corrupt")?;
                // names are bytes on the wire, as in Zig: one that is not
                // UTF-8 (or holds a NUL) matches no series and is echoed back
                let mut raw = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let len = r.u16le().map_err(|_| "Corrupt")? as usize;
                    raw.push(r.take(len).map_err(|_| "Corrupt")?);
                }
                check_query(start, stop, step, &raw)?;
                let names: Vec<&str> = raw.iter().map(|b| std::str::from_utf8(b).unwrap_or("\0")).collect();
                let res = self.db.query(&self.reg, &names, start, stop, step);
                proto::encode_result_raw(out, &res, Some(&raw));
            }
            req::JOBS => {
                let since = Reader::new(payload).i64le().unwrap_or(0);
                let at = proto::begin(out, resp::JOBS);
                let mut s = String::new();
                match &self.jobs {
                    Some(j) => j.write_json(&mut s, since),
                    None => s.push_str("{\"live\":[],\"done\":[]}"),
                }
                out.extend_from_slice(s.as_bytes());
                proto::end(out, at);
            }
            req::JOB_SERIES => {
                let key = proto::read_str16(&mut Reader::new(payload)).map_err(|_| "Corrupt")?;
                let j = self.jobs.as_ref().ok_or("NoJobs")?;
                proto::encode_result(out, &j.series(key));
            }
            req::PROCS => {
                let tcp = self.clients[ci].tcp;
                self.answer_procs(tcp, payload, out);
            }
            req::SENSORS => {
                let at = proto::begin(out, resp::SENSORS);
                let mut s = format!("t={}\n\n", self.sample.t);
                self.col.sensor_list(&self.reg, &self.sample, &mut s);
                out.extend_from_slice(s.as_bytes());
                proto::end(out, at);
            }
            _ => return Err("UnknownRequest"),
        }
        Ok(())
    }
}

pub use proto::check_query;

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        self.db.close();
        if let Some(j) = &mut self.jobs {
            j.shutdown();
        }
        #[cfg(unix)]
        if !self.socket_path.is_empty() {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

pub fn main(cfg: &Config) -> io::Result<()> {
    install_signals();
    let mut d = Daemon::new(cfg).inspect_err(|e| {
        if e.kind() == ErrorKind::AddrInUse {
            elog!("another daemon already uses {}", cfg.data_dir.display());
        } else {
            elog!("{e}");
        }
    })?;
    elog!(
        "daemon on {}: {} series, data in {}, socket {}",
        d.host,
        d.series_count(),
        cfg.data_dir.display(),
        cfg.socket
    );
    d.run()?;
    elog!(
        "stopping after {} samples (avg {} us/sample)",
        d.ticks,
        d.sample_ns_total.checked_div(d.ticks).unwrap_or(0) / 1000
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::LocalStream as UnixStream;

    /// A stalled daemon (nobody accepting) must refuse new connections
    /// after a short queue, as the Zig daemon does, so a TUI's connect fails
    /// and it samples locally instead of waiting on a dead connection.
    #[test]
    #[cfg(unix)]
    fn stalled_listener_refuses_after_a_short_queue() {
        let dir = std::env::temp_dir().join(format!("vitals-backlog-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sock");
        let path = path.to_str().unwrap();
        let l = listen_unix(path).unwrap();
        let mut held = Vec::new();
        let mut refused = false;
        for _ in 0..64 {
            // non-blocking connect: Linux would block on a full queue
            let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
            assert!(fd >= 0);
            unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK) };
            let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (d, s) in sa.sun_path.iter_mut().zip(path.bytes()) {
                *d = s as libc::c_char;
            }
            let r = unsafe { libc::connect(fd, (&sa as *const libc::sockaddr_un).cast(), std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t) };
            // SAFETY: fd is ours; UnixStream closes it on drop
            held.push(unsafe { <UnixStream as std::os::fd::FromRawFd>::from_raw_fd(fd) });
            if r != 0 {
                refused = true;
                break;
            }
        }
        assert!(refused, "64 connects queued on a listener nobody accepts");
        assert!(held.len() <= LISTEN_BACKLOG as usize + 2, "{} connects queued", held.len());
        drop(l);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_daemon(cfg: &Config) -> Daemon<'_> {
        Daemon::new(cfg).unwrap()
    }

    fn test_cfg(tag: &str) -> (crate::store::TmpDir, Config) {
        let root = crate::store::TmpDir::new(tag);
        let cfg = Config { data_dir: root.0.clone(), interval: 1, jobs: false, ..Config::default() };
        (root, cfg)
    }

    fn query_frame(start: i64, stop: i64, step: u32, names: &[&str]) -> Vec<u8> {
        let mut b = Vec::new();
        let at = proto::begin(&mut b, req::QUERY);
        b.i64le(start);
        b.i64le(stop);
        b.u32le(step);
        b.u16le(names.len() as u16);
        for n in names {
            proto::str16(&mut b, n);
        }
        proto::end(&mut b, at);
        b
    }

    fn attach(d: &mut Daemon) -> UnixStream {
        let (a, b) = UnixStream::pair().unwrap();
        b.set_nonblocking(true).unwrap();
        d.clients.push(Client::new(proto::Stream::Unix(b), false, sys::mono_ns()));
        a
    }

    /// One answer frame, flushing the daemon's side while it is larger
    /// than the socket buffer.
    fn read_answer(d: &mut Daemon, c: &mut UnixStream) -> (u8, Vec<u8>) {
        c.set_read_timeout(Some(std::time::Duration::from_millis(20))).unwrap();
        let mut got = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        for _ in 0..500 {
            d.clients[0].flush();
            if let Ok(n) = c.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
            }
            if got.len() >= 4 {
                let len = u32::from_le_bytes(got[..4].try_into().unwrap()) as usize;
                if got.len() >= 4 + len {
                    return (got[4], got[5..4 + len].to_vec());
                }
            }
        }
        panic!("no answer");
    }

    /// `p` scans on demand (rates on a later request), falls back to cpu for
    /// an unknown key, sends command lines only where proc_args allows; `n`
    /// answers the sensor list with a sample-time header.
    #[test]
    fn process_and_sensor_requests() {
        let (_root, mut cfg) = test_cfg("dpn");
        for (proc_args, tcp, want_args) in [("local", false, true), ("local", true, false), ("all", true, true), ("none", false, false)] {
            cfg.proc_args = proc_args.into();
            let mut d = test_daemon(&cfg);
            d.build_info();
            assert!(String::from_utf8_lossy(&d.info).contains("\nprocs=cpu,mem,disk,"));
            let mut c = attach(&mut d);
            d.clients[0].tcp = tcp;
            let mut b = Vec::new();
            let at = proto::begin(&mut b, req::PROCS);
            b.push(99); // unknown key
            b.u16le(0); // at least one row
            proto::end(&mut b, at);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(&mut d, &mut c);
            assert_eq!(ty, resp::PROCS);
            let (hdr, rows) = procs::parse(&body, 50);
            assert_eq!(hdr.sort, procs::Key::Cpu);
            assert_eq!(rows.len(), 1);
            assert_eq!(hdr.window, 0.0, "a cold start has no rates");
            assert!(hdr.interval == 2.0 || hdr.interval == 4.0, "interval= is sent");
            assert!(d.procs_until_ns > sys::mono_ns());
            // the own process (by memory, 500 rows) carries args or not
            let mut b = Vec::new();
            let at = proto::begin(&mut b, req::PROCS);
            b.push(procs::Key::Mem as u8);
            b.u16le(500);
            proto::end(&mut b, at);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (_, body) = read_answer(&mut d, &mut c);
            let (hdr, rows) = procs::parse(&body, 500);
            assert_eq!(hdr.sort, procs::Key::Mem);
            let me = rows.iter().find(|r| r.pid == std::process::id() as i32).expect("own process");
            assert_eq!(!me.args.is_empty(), want_args, "{proc_args} tcp={tcp}");
        }
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        let mut b = Vec::new();
        let at = proto::begin(&mut b, req::SENSORS);
        proto::end(&mut b, at);
        c.write_all(&b).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        assert_eq!(ty, resp::SENSORS);
        assert!(body.starts_with(b"t=0\n\n"), "{:?}", String::from_utf8_lossy(&body));
        crate::sensors::parse(&body, 1000); // well-formed or empty
    }

    /// Regression (hostile-client q-bad-names): a name that is not UTF-8
    /// got `E:Corrupt` for the whole query; Zig answers with empty series.
    #[test]
    fn query_names_that_are_not_utf8_get_empty_series() {
        let (_root, cfg) = test_cfg("dqn");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        let now = sys::now();
        let mut b = Vec::new();
        let at = proto::begin(&mut b, req::QUERY);
        b.i64le(now - 600);
        b.i64le(now);
        b.u32le(60);
        b.u16le(2);
        for nm in [&b"\xff\xfe"[..], &b"cpu\0x"[..]] {
            b.u16le(nm.len() as u16);
            b.extend_from_slice(nm);
        }
        proto::end(&mut b, at);
        c.write_all(&b).unwrap();
        d.read_client(0);
        assert!(!d.clients[0].dead);
        let mut buf = vec![0u8; 1 << 16];
        let n = c.read(&mut buf).unwrap();
        assert_eq!(buf[4], b'R', "{:?}", String::from_utf8_lossy(&buf[4..n.min(40)]));
        let body = &buf[5..n];
        let win = |pat: &[u8]| body.windows(pat.len()).any(|w| w == pat);
        assert!(win(b"\x02\x00\xff\xfe"), "raw name echoed");
        assert!(win(b"\x05\x00cpu\0x"));
    }

    /// Regression: `q` with start = i64::MIN, end = i64::MAX overflowed
    /// `stop - start` and killed the daemon (hostile-client q-i64-full,
    /// q-near-i64min).
    #[test]
    fn extreme_query_times_get_bad_range_not_a_panic() {
        let (_root, cfg) = test_cfg("dq");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        for (a, b, step) in [(i64::MIN, i64::MAX, 1), (i64::MIN, i64::MAX, u32::MAX), (i64::MIN, i64::MIN + 60, 1), (i64::MAX - 60, i64::MAX, 1)] {
            c.write_all(&query_frame(a, b, step, &["cpu"])).unwrap();
            d.read_client(0);
            assert!(!d.clients[0].dead);
            let mut buf = [0u8; 64];
            let n = c.read(&mut buf).unwrap();
            assert_eq!(&buf[4..n], b"EBadRange", "{a} {b} {step}");
        }
    }

    #[test]
    fn check_query_rejects_extreme_or_oversized_ranges() {
        let names = ["cpu", "mem.used"];
        assert!(check_query(1_800_000_000, 1_800_003_600, 1, &names).is_ok());
        assert_eq!(check_query(i64::MIN, i64::MAX, 1, &names), Err("BadRange"));
        assert_eq!(check_query(i64::MIN, 0, u32::MAX, &names), Err("BadRange"));
        assert_eq!(check_query(0, i64::MAX, u32::MAX, &names), Err("BadRange"));
        assert_eq!(check_query(5, 5, 1, &names), Err("BadRange"));
        assert_eq!(check_query(0, 200_001, 1, &names), Err("BadRange"));
        assert!(check_query(0, 200_000, 1, &names[..1]).is_ok());
        let many = ["x"; 80];
        assert_eq!(check_query(0, 200_000, 1, &many), Err("TooLarge"));
        assert!(check_query(0, 3600, 1, &many).is_ok());
    }

    /// Regression (hostile-client q-big-answer): a client pipelining large
    /// queries without reading had every answer buffered (Rust 333 MB).
    /// Now its further requests wait (back-pressure) instead of dropping it.
    #[test]
    fn unread_output_is_capped_while_answering() {
        let (_root, cfg) = test_cfg("dcap");
        let mut d = test_daemon(&cfg);
        let c = attach(&mut d);
        let now = sys::now();
        let mut reqs = Vec::new();
        for _ in 0..20 {
            reqs.extend(query_frame(now - 200_000, now, 1, &["cpu"]));
        }
        (&c).write_all(&reqs).unwrap();
        d.read_client(0);
        assert!(!d.clients[0].dead);
        assert!(d.clients[0].pending() <= MAX_OUT + proto::MAX_FRAME as usize, "{} bytes buffered", d.clients[0].pending());
    }

    fn pair_stream() -> (UnixStream, proto::Stream) {
        let (a, b) = UnixStream::pair().unwrap();
        (a, proto::Stream::Unix(b))
    }

    /// Regression: 64 idle connections locked every other client out.
    #[test]
    fn idle_clients_are_closed_after_30s_and_evicted_when_all_slots_are_taken() {
        let mut clients: Vec<Client> = Vec::new();
        let mut peers = Vec::new();
        for i in 0..MAX_CLIENTS {
            let (a, b) = pair_stream();
            peers.push(a);
            add_client(&mut clients, b, true, 1000 + i as u64).unwrap();
        }
        // the TUI keeps its subscription however long it is quiet
        clients[0].subscribed = true;
        let sub_fd = clients[0].stream.as_raw_fd();
        let oldest_idle_fd = clients[1].stream.as_raw_fd();
        let (a, b) = pair_stream();
        peers.push(a);
        add_client(&mut clients, b, true, 5000).unwrap();
        assert_eq!(clients.len(), MAX_CLIENTS);
        assert!(clients.iter().all(|c| c.stream.as_raw_fd() != oldest_idle_fd || c.active_ns == 5000));
        assert!(clients.iter().any(|c| c.stream.as_raw_fd() == sub_fd && c.subscribed));
        // every slot subscribed: the newcomer is refused, nobody is evicted
        for c in clients.iter_mut() {
            c.subscribed = true;
        }
        let (a, b) = pair_stream();
        peers.push(a);
        assert_eq!(add_client(&mut clients, b, true, 6000), Err("Full"));
        assert_eq!(clients.len(), MAX_CLIENTS);
        // idle sweep: only clients without a subscription
        let sub = clients.iter().position(|c| c.stream.as_raw_fd() == sub_fd && c.active_ns == 1000).unwrap();
        for (i, c) in clients.iter_mut().enumerate() {
            c.subscribed = i == sub;
        }
        sweep_idle(&mut clients, 5000 + IDLE_NS - 1);
        clients.retain(|c| !c.dead);
        // left: the subscriber and the newest client (active at 5000)
        assert_eq!(clients.len(), 2);
        sweep_idle(&mut clients, 5000 + IDLE_NS);
        clients.retain(|c| !c.dead);
        assert_eq!(clients.len(), 1);
        assert!(clients[0].subscribed);
        sweep_idle(&mut clients, u64::MAX);
        clients.retain(|c| !c.dead);
        assert_eq!(clients.len(), 1);
    }

    /// Regression: the buffered frame, header included, was compared to 1 MiB.
    #[test]
    fn a_request_of_exactly_1mib_is_served_a_larger_one_drops_the_client() {
        for len in [MAX_REQ, MAX_REQ + 1] {
            let (mut a, b) = pair_stream();
            a.set_nonblocking(true).unwrap();
            let mut clients = Vec::new();
            add_client(&mut clients, b, false, 0).unwrap();
            let cl = &mut clients[0];
            let mut frame = vec![0u8; 4 + len];
            frame[..4].copy_from_slice(&(len as u32).to_le_bytes());
            frame[4] = b'i';
            let mut sent = 0;
            let mut got = None;
            while !cl.dead && got.is_none() {
                if sent < frame.len() {
                    if let Ok(n) = a.write(&frame[sent..]) {
                        sent += n;
                    }
                }
                cl.read_input();
                got = cl.next_frame();
            }
            if len == MAX_REQ {
                assert!(!cl.dead);
                assert_eq!(got, Some(4 + MAX_REQ));
                assert_eq!(cl.inbuf[4], b'i');
            } else {
                assert!(cl.dead);
            }
        }
    }

    /// Regression: an 8-16 MiB answer the socket could not take at once
    /// dropped the client without an R or E frame.
    // Windows' loopback sockets (the pipe bridge's) take the whole answer
    // into the kernel at once, so the back-pressure this checks never
    // starts there
    #[test]
    #[cfg(unix)]
    fn an_answer_over_the_8mib_backlog_is_delivered_requests_wait_until_it_drains() {
        let (mut a, b) = pair_stream();
        let mut clients = Vec::new();
        add_client(&mut clients, b, false, 0).unwrap();
        let cl = &mut clients[0];
        // an 11 MB answer (65 535 one-letter names over 10 buckets) passes check_query
        let names = vec!["x"; 65535];
        assert!(check_query(0, 10, 1, &names).is_ok());
        let answer_len = 11 << 20;
        cl.out.resize(answer_len, b'R');
        // a second request is already buffered
        a.write_all(b"\x01\x00\x00\x00i").unwrap();
        cl.read_input();
        cl.flush();
        assert!(!cl.dead);
        assert!(cl.pending() > MAX_OUT);
        assert_eq!(cl.next_frame(), None);
        // the client reads its answer; then the next request is answered
        a.set_nonblocking(true).unwrap();
        let mut buf = vec![0u8; 65536];
        let mut got = 0;
        while got < answer_len {
            if let Ok(n) = a.read(&mut buf) {
                got += n;
            }
            cl.flush();
            assert!(!cl.dead);
        }
        cl.read_input();
        assert_eq!(cl.next_frame(), Some(5));
        // past the hard cap (a client that never reads) it is dropped
        let n = cl.out.len() + MAX_OUT_HARD + (4 << 20);
        cl.out.resize(n, b'L');
        cl.flush();
        assert!(cl.dead);
    }
}
