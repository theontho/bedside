//! `bedside daemon`: sample every interval, append to the store, serve the
//! read-only API on a Unix socket and optional TCP listeners.
use crate::agents;
use crate::auth::{self, Mode};
use crate::budget;
use crate::codec::{MISSING, Put, Reader};
use crate::collect::Collector;
use crate::config::Config;
use crate::db::Db;
use crate::jobs::Tracker;
use crate::plug::Plug;
use crate::procs;
use crate::proto::{self, check_query, req, resp};
use crate::series::{Registry, Sample};
use crate::sys::{AsRawFd, LocalListener, RawFd};
use crate::{elog, sys};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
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
/// Largest request frame from a TCP client that has not authenticated yet
/// (auth = required): `a` and `h` are tiny.
const PREAUTH_REQ: usize = 1024;
/// A TCP client must finish the handshake this soon after connecting.
const AUTH_DEADLINE_NS: u64 = 10_000_000_000;
/// A client being closed after an error frame: its remaining input is read
/// and dropped (so the close does not reset the connection and lose the
/// frame) for at most this long.
const LINGER_NS: u64 = 2_000_000_000;
/// How often the tokens file is checked for revocations while
/// authenticated clients are connected.
const TOKENS_CHECK_NS: u64 = 60_000_000_000;
/// how often the info's `store.*` disk-use lines are measured again
const STORE_INFO_NS: u64 = 300_000_000_000;
/// Pending-connection queue of each listener. std listens with 128; a
/// short queue matters when the daemon stalls (a
/// SIGSTOP, a starved process): once it is full, connects are refused at
/// once, so a TUI falls back to sampling locally instead of waiting on a
/// connection the daemon will not answer, and few dead connections pile
/// up for the daemon to wade through when it resumes.
const LISTEN_BACKLOG: i32 = 16;

static STOP: AtomicBool = AtomicBool::new(false);
/// SIGHUP: re-read `[retention]` and `[budget]` (Daemon::reload)
static RELOAD: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

#[cfg(unix)]
extern "C" fn on_hup(_: libc::c_int) {
    RELOAD.store(true, Ordering::Release);
}

/// ^C, ^Break, closing the console, logoff and shutdown stop the daemon
/// cleanly (the store is synced) on Windows.
#[cfg(windows)]
pub fn install_signals() {
    crate::win::console::on_ctrl_event(|| {
        STOP.store(true, Ordering::Release);
        // the handler thread returns at once, which would end the process:
        // give the loop (it polls at least every second) time to finish
        std::thread::sleep(std::time::Duration::from_secs(5));
    });
}

#[cfg(unix)]
pub fn install_signals() {
    // SAFETY: the handler only stores to an atomic (async-signal-safe).
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_hup as *const () as libc::sighandler_t);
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
    // Windows: no other handle may open the file while it is held (share
    // mode 0); a second daemon fails with a sharing violation
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 0);
    // A daemon that was just ended (`service enable` over a running task)
    // holds the file until Windows has torn its process down: wait a
    // moment before calling it another daemon.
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
    // A process forked while the lock was held (by a thread of a process that
    // has just let it go) shares the lock until it execs or exits: retry for
    // a moment before calling the holder another daemon.
    #[cfg(unix)]
    for tries in 0.. {
        // SAFETY: valid fd owned by f.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break;
        }
        if tries == 10 {
            return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning"));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(f)
}

enum Listener {
    Local(LocalListener),
    Tcp(TcpListener),
}

impl Listener {
    fn fd(&self) -> RawFd {
        match self {
            Listener::Local(l) => l.as_raw_fd(),
            Listener::Tcp(l) => l.as_raw_fd(),
        }
    }
    fn accept(&self) -> io::Result<(proto::Stream, Option<IpAddr>)> {
        match self {
            Listener::Local(l) => l.accept().map(|(s, _)| (proto::Stream::Local(s), None)),
            Listener::Tcp(l) => l.accept().map(|(s, a)| {
                let _ = s.set_nodelay(true);
                (proto::Stream::Tcp(s), Some(a.ip()))
            }),
        }
    }
}

/// Where a client stands with authentication.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Gate {
    /// served: the Unix socket, auth off, or authenticated
    Open,
    /// a TCP client that has not authenticated
    Pending,
    /// ... and was sent this nonce (one per connection)
    Challenged(auth::Nonce),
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
    gate: Gate,
    /// source address of a TCP client (rate limits, logs)
    peer: Option<IpAddr>,
    /// the token name it authenticated with ("" = none)
    user: String,
    /// largest request frame accepted now
    limit: usize,
    born_ns: u64,
    /// an error frame was queued and the connection ends: send it, read
    /// and drop the rest of the input, close at EOF or `close_at_ns`
    closing: bool,
    close_at_ns: u64,
    shut: bool,
    /// the client closed its side (`connect --stdio` at the end of its
    /// stdin): the requests it sent are still answered and the answers
    /// sent, then the connection ends
    eof: bool,
}

impl Client {
    fn new(stream: proto::Stream, tcp: bool, now: u64) -> Client {
        Client {
            stream,
            inbuf: Vec::new(),
            out: Vec::new(),
            out_pos: 0,
            subscribed: false,
            dir_gen: u32::MAX,
            tcp,
            dead: false,
            active_ns: now,
            gate: Gate::Open,
            peer: None,
            user: String::new(),
            limit: MAX_REQ,
            born_ns: now,
            closing: false,
            close_at_ns: 0,
            shut: false,
            eof: false,
        }
    }

    /// A TCP client must authenticate first unless auth is off; only the
    /// tiny handshake frames are read until it has.
    fn admit(&mut self, mode: Mode) {
        if self.tcp && mode == Mode::Required {
            self.gate = Gate::Pending;
            self.limit = PREAUTH_REQ;
        }
    }

    /// End the connection once the queued output (an `E` frame) is sent.
    fn close(&mut self, now: u64) {
        self.closing = true;
        self.close_at_ns = now + LINGER_NS;
        self.inbuf.clear();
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
        } else if self.out_pos >= 1 << 20 && self.out_pos >= self.pending() {
            // only once at least as much was sent as is left: each compaction
            // moves no more than was written since the last one (a 16 MB
            // answer drained at every MB moved ~130 MB)
            self.out.drain(..self.out_pos);
            self.out_pos = 0;
        }
        if self.pending() > MAX_OUT_HARD {
            self.dead = true;
        }
        if self.closing && self.pending() == 0 && !self.shut {
            self.shut = true;
            let _ = self.stream.shutdown_write();
        }
    }

    /// Read what the socket has, keeping at most one full request frame
    /// buffered beyond what has been answered. While the unread output is
    /// over `MAX_OUT` nothing is read (back-pressure).
    fn read_input(&mut self, buf: &mut [u8]) {
        if self.closing {
            // drop whatever else it sent; EOF ends it
            loop {
                match self.stream.read(buf) {
                    Ok(0) => {
                        self.dead = true;
                        return;
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                    Err(_) => {
                        self.dead = true;
                        return;
                    }
                }
            }
        }
        while !self.eof && self.pending() <= MAX_OUT && self.inbuf.len() < 4 + self.limit {
            let room = buf.len().min(4 + self.limit - self.inbuf.len());
            match self.stream.read(&mut buf[..room]) {
                Ok(0) => {
                    // answer what it sent before ending (see `answer`)
                    self.eof = true;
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
            match proto::frame_size(&self.inbuf, self.limit) {
                Ok(None) => {}
                Ok(Some(_)) => break,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
    }

    /// Size of the next complete request, if the client may be answered
    /// now (its unread output is at most `MAX_OUT`).
    fn next_frame(&mut self) -> Option<usize> {
        if self.dead || self.closing || self.pending() > MAX_OUT {
            return None;
        }
        let size = proto::frame_size(&self.inbuf, self.limit);
        self.dead = size.is_err();
        size.ok().flatten()
    }
}

/// The client that has been idle longest and has not subscribed; one that
/// has not authenticated goes first.
fn oldest_idle(clients: &[Client]) -> Option<usize> {
    let key = |c: &Client| (c.gate == Gate::Open && !c.closing, c.active_ns);
    let mut best: Option<usize> = None;
    for (i, c) in clients.iter().enumerate() {
        if c.subscribed {
            continue;
        }
        if best.is_none_or(|b| key(c) < key(&clients[b])) {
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
        // a handshake that does not finish, a close that lingers
        if c.gate != Gate::Open && now.saturating_sub(c.born_ns) >= AUTH_DEADLINE_NS {
            c.dead = true;
        }
        if c.closing && now >= c.close_at_ns {
            c.dead = true;
        }
    }
}

/// The local socket (Unix) or named pipe (Windows) for the CLI and the TUI.
fn listen_local(path: &str) -> io::Result<LocalListener> {
    if proto::connect(path).is_ok() {
        return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning"));
    }
    // a stale socket from a crashed daemon (nobody answered); a pipe goes
    // away with its process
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
    // SAFETY: fd is a valid listening socket owned by the caller.
    #[cfg(unix)]
    if unsafe { libc::listen(fd, LISTEN_BACKLOG) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(unix)]
    Ok(())
}

pub struct Daemon<'a> {
    cfg: &'a Config,
    reg: Registry,
    db: Db,
    col: Collector,
    sample: Sample,
    jobs: Option<Tracker>,
    agents: Option<agents::Tracker>,
    plug: Option<Plug>,
    listeners: Vec<Listener>,
    clients: Vec<Client>,
    socket_path: String,
    info: Vec<u8>,
    /// the `store.*` info lines (crate::budget::info_lines), refreshed
    /// every few minutes, after a seal and after a reload
    store_info: String,
    store_info_ns: u64,
    store_sealed: u64,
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
    /// TCP authentication ([api] auth) and the tokens it checks
    mode: Mode,
    tokens: Option<auth::Tokens>,
    limiter: auth::Limiter,
    tokens_check_ns: u64,
    /// reusable scratch buffers (avoids per-tick / per-request allocations)
    dir_buf: Vec<u8>,
    live_buf: Vec<u8>,
    text_buf: String,
    read_buf: Vec<u8>,
}

/// A `[api] proc_args` / `agent_details` setting: "all", "none", or
/// "local" (the default: the Unix socket only, not TCP clients).
fn disclose(setting: &str, tcp: bool) -> bool {
    match setting {
        "all" => true,
        "none" => false,
        _ => !tcp,
    }
}

/// A frame of type `ty` whose payload is the text `f` writes, through the
/// reused buffer `buf`.
fn text_frame(buf: &mut String, out: &mut Vec<u8>, ty: u8, f: impl FnOnce(&mut String)) {
    buf.clear();
    f(buf);
    let at = proto::begin(out, ty);
    out.extend_from_slice(buf.as_bytes());
    proto::end(out, at);
}

/// The auth mode and tokens for `cfg`: `[api] auth` if set, else required
/// when the tokens file exists and off (with a warning when TCP listeners
/// are configured) when it does not. Err: the daemon must not start.
pub fn auth_setup(cfg: &Config) -> Result<(Mode, Option<auth::Tokens>), String> {
    let path = &cfg.tokens;
    let exists = !path.as_os_str().is_empty() && std::fs::symlink_metadata(path).is_ok();
    let mode = match cfg.auth.as_str() {
        "" if exists => Mode::Required,
        "" => {
            if !cfg.listen.is_empty() {
                elog!(
                    "warning: the TCP API has no authentication (no tokens file at {}); add client tokens with `bedside token add NAME` and restart, or set [api] auth",
                    path.display()
                );
            }
            Mode::Off
        }
        m => Mode::parse(m).ok_or_else(|| format!("[api] auth = \"{m}\": use \"required\" or \"off\""))?,
    };
    if mode == Mode::Off {
        return Ok((mode, None));
    }
    if mode == Mode::Required && !exists {
        return Err(format!("[api] auth = \"required\" but there is no tokens file at {}; create one with `bedside token add NAME`", path.display()));
    }
    let t = auth::Tokens::load(path)?;
    if t.len() == 0 && !cfg.listen.is_empty() {
        elog!("warning: no tokens in {}: no TCP client can authenticate", path.display());
    }
    Ok((mode, Some(t)))
}

/// Process scans while asked: every tick, but at most every 2 s (a scan
/// reads a few files per process: ~5 ms for 600 processes).
impl<'a> Daemon<'a> {
    pub fn new(cfg: &'a Config) -> io::Result<Daemon<'a>> {
        let lock = lock_data_dir(cfg)?;
        let mut db = Db::new(&cfg.data_dir, cfg.tiers)?;
        db.sync_every_ns = cfg.fsync_seconds as u64 * 1_000_000_000;
        db.budgets = cfg.budgets;
        db.jobs_retention = cfg.jobs_retention;
        let mut reg = Registry::new();
        let col = Collector::new(&mut reg)?;
        let plug = if cfg.plug.url.is_empty() { None } else { Plug::new(&cfg.plug, &mut reg).map_err(|e| elog!("plug: {e}")).ok() };
        let jobs = if cfg.jobs { Some(Tracker::new(cfg)?) } else { None };
        agents::prices::install(cfg);
        let agents = cfg.agents.then(|| agents::Tracker::new(agents::Opts::from_config(cfg)));
        let (mode, tokens) = auth_setup(cfg).map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
        Ok(Daemon {
            cfg,
            reg,
            db,
            col,
            sample: Sample::new(),
            jobs,
            agents,
            plug,
            listeners: Vec::new(),
            clients: Vec::new(),
            socket_path: String::new(),
            info: Vec::new(),
            store_info: String::new(),
            store_info_ns: 0,
            store_sealed: 0,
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
            mode,
            tokens,
            limiter: auth::Limiter::default(),
            tokens_check_ns: 0,
            dir_buf: Vec::new(),
            live_buf: Vec::new(),
            text_buf: String::new(),
            read_buf: vec![0u8; 16384],
        })
    }

    pub fn auth_mode(&self) -> Mode {
        self.mode
    }

    pub fn series_count(&self) -> usize {
        self.reg.count()
    }

    fn build_info(&mut self) {
        let c = self.cfg;
        let mut s = format!("host={}\nversion={VERSION}\nproto={}\ninterval={}\nsource=daemon\nimpl=bedside\n", self.host, proto::VERSION, c.interval);
        self.col.info(&mut s);
        if let Some(p) = c.price_per_kwh {
            s += &format!("price_per_kwh={p}\ncurrency={}\n", c.currency);
        }
        s += &format!("baseline_watts={}\npsu_efficiency={}\n", c.baseline_watts, c.psu_efficiency);
        s += if self.jobs.is_some() { "jobs=1\njob_groups=1\n" } else { "jobs=0\n" };
        s += &format!("procs={}\n", self.procs.keys_text());
        if let Some(a) = &self.agents {
            // the daemon answers `g`; the kinds whose logs exist here
            let k: Vec<&str> = a.kinds_present().iter().map(|k| k.name()).collect();
            s += &format!("agents={}\n", if k.is_empty() { "none".to_string() } else { k.join(",") });
        }
        s += &format!("auth={}\n", self.mode.name());
        let now_ns = sys::mono_ns();
        if self.store_info.is_empty() || self.db.sealed != self.store_sealed || now_ns.saturating_sub(self.store_info_ns) >= STORE_INFO_NS {
            self.store_info.clear();
            let u = budget::usage(&self.db.root, &self.db.tiers, self.db.jobs_retention, &self.db.budgets, sys::now());
            budget::info_lines(&u, &mut self.store_info);
            self.store_info_ns = now_ns;
            self.store_sealed = self.db.sealed;
        }
        s += &self.store_info;
        self.info = s.into_bytes();
    }

    /// Re-read `[retention]` and `[budget]` from the config file (SIGHUP or
    /// a local `l` request). The tiers and budgets apply from the next
    /// retention pass (the hourly seal), jobs' from its next daily pass.
    /// Every other setting needs a restart.
    pub fn reload(&mut self) -> Result<String, String> {
        let path = &self.cfg.config_path;
        let c = if path.as_os_str().is_empty() {
            Config::default()
        } else {
            match crate::config::load(Some(&path.to_string_lossy())) {
                Ok(c) => c,
                // a removed config file means the defaults
                Err(e) if e.kind() == ErrorKind::NotFound => Config::default(),
                Err(e) => return Err(e.to_string()),
            }
        };
        for (t, n) in [(&mut self.db.tiers.raw, c.tiers.raw), (&mut self.db.tiers.m1, c.tiers.m1), (&mut self.db.tiers.m15, c.tiers.m15)] {
            t.retention = n.retention;
        }
        self.db.budgets = c.budgets;
        self.db.jobs_retention = c.jobs_retention;
        if let Some(j) = &mut self.jobs {
            j.set_retention(c.jobs_retention);
        }
        if let Some(a) = &mut self.agents {
            a.set_retention(c.agents_retention);
        }
        self.store_info.clear();
        self.build_info();
        let d = |s: i64| s.div_euclid(86400);
        let b = |x: Option<u64>| x.map_or("off".to_string(), budget::fmt_size);
        let msg = format!(
            "reloaded {}: retention raw {} d, 1m {} d, 15m {} d, jobs {} d; budget raw {}, 1m {}, 15m {}, jobs {}, total {}",
            path.display(),
            d(c.tiers.raw.retention),
            d(c.tiers.m1.retention),
            d(c.tiers.m15.retention),
            d(c.jobs_retention),
            b(c.budgets.cat[0]),
            b(c.budgets.cat[1]),
            b(c.budgets.cat[2]),
            b(c.budgets.cat[3]),
            b(c.budgets.total)
        );
        Ok(msg)
    }

    pub fn run(&mut self) -> io::Result<()> {
        let now = sys::now();
        self.db.recover(&mut self.reg, now)?;
        // retention and budgets as configured now, not only from the next seal
        self.db.retention(now);
        match listen_local(&self.cfg.socket) {
            Ok(l) => {
                self.listeners.push(Listener::Local(l));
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
        let mut pfds: Vec<crate::sys::PollFd> = Vec::new();
        while !stopping() {
            if RELOAD.swap(false, Ordering::AcqRel) {
                match self.reload() {
                    Ok(m) => elog!("{m}"),
                    Err(e) => elog!("reload failed, settings unchanged: {e}"),
                }
            }
            let wait_ns = next_ns - sys::now_ns();
            if wait_ns > iv {
                // the clock was set back: sample from now on rather than
                // waiting for the old time to come round (Db::append then
                // seals and reopens the earlier hour)
                next_ns = sys::now_ns().div_euclid(iv) * iv + iv;
                continue;
            }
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
            pfds.extend(self.listeners.iter().map(|l| crate::sys::PollFd { fd: l.fd(), events: crate::sys::POLLIN, revents: 0 }));
            pfds.extend(self.clients.iter().map(|c| crate::sys::PollFd {
                fd: c.stream.as_raw_fd(),
                // over the output cap: only write until the client catches up;
                // after its EOF there is nothing more to read
                events: if c.pending() > MAX_OUT || c.eof { 0 } else { crate::sys::POLLIN } | if c.pending() > 0 { crate::sys::POLLOUT } else { 0 },
                revents: 0,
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
                if re & (crate::sys::POLLIN | crate::sys::POLLHUP | crate::sys::POLLERR) != 0 {
                    self.read_client(i);
                }
                if re & crate::sys::POLLOUT != 0 {
                    self.clients[i].flush();
                    // requests held back by the output cap
                    self.answer(i);
                }
                // the peer is gone while output is held back: nothing to read
                if re & (crate::sys::POLLHUP | crate::sys::POLLERR) != 0 && self.clients[i].pending() > MAX_OUT {
                    self.clients[i].dead = true;
                }
            }
            self.clients.retain(|c| !c.dead);
            for (i, p) in pfds[..nl].iter().enumerate() {
                if p.revents & crate::sys::POLLIN != 0 {
                    self.accept(i);
                }
            }
        }
        self.db.sync();
        Ok(())
    }

    fn accept(&mut self, li: usize) {
        loop {
            let Ok((s, peer)) = self.listeners[li].accept() else { return };
            let tcp = matches!(self.listeners[li], Listener::Tcp(_));
            // refused: dropping the stream closes the connection
            if add_client(&mut self.clients, s, tcp, sys::mono_ns()).is_ok() {
                let c = self.clients.last_mut().expect("just added");
                c.peer = peer;
                c.admit(self.mode);
            }
        }
    }

    /// Re-read the tokens file if it changed, and drop the connections of
    /// tokens no longer in it.
    fn refresh_tokens(&mut self) {
        let Some(t) = self.tokens.as_mut() else { return };
        match t.refresh() {
            Ok(false) => return,
            Ok(true) => {}
            Err(e) => elog!("auth: {e}; no client can authenticate until it is fixed"),
        }
        for c in &mut self.clients {
            if !c.user.is_empty() && t.find(&c.user).is_none() {
                elog!("auth: closing a connection of {} (token revoked)", c.user);
                c.dead = true;
            }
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
        if let Some(a) = &mut self.agents {
            a.tick(t, &mut self.reg, &mut self.sample);
        }
        let now = sys::mono_ns();
        // the 12-hour per-app energy ledger (macOS; once a minute)
        self.procs.tick_ledger(now);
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
        // revocations reach open connections within a minute; nothing is
        // checked while no authenticated client is connected
        if self.tokens.is_some() && sys::mono_ns().saturating_sub(self.tokens_check_ns) >= TOKENS_CHECK_NS && self.clients.iter().any(|c| !c.user.is_empty()) {
            self.tokens_check_ns = sys::mono_ns();
            self.refresh_tokens();
        }
        // live stream
        let generation = self.reg.generation;
        let mut dir = std::mem::take(&mut self.dir_buf);
        let mut live = std::mem::take(&mut self.live_buf);
        dir.clear();
        live.clear();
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
        self.dir_buf = dir;
        self.live_buf = live;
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
        let mut rbuf = std::mem::take(&mut self.read_buf);
        while !self.clients[i].dead {
            let before = self.clients[i].inbuf.len();
            self.clients[i].read_input(&mut rbuf);
            self.answer(i);
            // stop when the socket had nothing new or output is over the cap
            if self.clients[i].inbuf.len() == before || self.clients[i].pending() > MAX_OUT {
                break;
            }
        }
        self.read_buf = rbuf;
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
            if size == c.inbuf.len() {
                c.inbuf.clear();
            } else {
                c.inbuf.drain(..size);
            }
            c.active_ns = sys::mono_ns();
        }
        let c = &mut self.clients[i];
        c.flush();
        // its input ended: done once every request is answered and sent (a
        // request held back by the output cap is answered after a flush)
        if c.eof && c.pending() == 0 && c.next_frame().is_none() {
            c.dead = true;
        }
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
        let args = disclose(&self.cfg.proc_args, tcp);
        text_frame(&mut self.text_buf, out, resp::PROCS, |s| self.procs.write(s, procs::Opts { key, n: (n as usize).max(1), args }));
    }

    /// The authentication requests (`a`, `h`), and the gate in front of
    /// every other request from a TCP client that has not authenticated.
    /// Ok(true): `ty` was handled here.
    fn gate(&mut self, ci: usize, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<bool, &'static str> {
        let now = sys::mono_ns();
        let mode = self.mode;
        let c = &mut self.clients[ci];
        let ip = c.peer.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        match ty {
            auth::req::HELLO => match c.gate {
                // the Unix socket and auth = off: no token needed
                Gate::Open if !c.tcp || mode == Mode::Off => {
                    auth::encode_challenge(out, Mode::Off, None);
                    Ok(true)
                }
                Gate::Pending => {
                    if !self.limiter.allowed(ip, now) {
                        c.close(now);
                        return Err(auth::err::RATE);
                    }
                    let mut n = [0u8; auth::NONCE_LEN];
                    if auth::random(&mut n).is_err() {
                        c.close(now);
                        return Err("Sys");
                    }
                    c.gate = Gate::Challenged(n);
                    auth::encode_challenge(out, mode, Some(&n));
                    Ok(true)
                }
                // a second challenge, or one after authenticating
                _ => {
                    c.close(now);
                    Err(auth::err::STATE)
                }
            },
            auth::req::RESPONSE => {
                let Gate::Challenged(nonce) = c.gate else {
                    c.close(now);
                    return Err(auth::err::STATE);
                };
                // one response per nonce
                c.gate = Gate::Pending;
                if !self.limiter.allowed(ip, now) {
                    c.close(now);
                    return Err(auth::err::RATE);
                }
                let parsed = auth::parse_response(payload).ok().map(|(n, t)| (n.to_string(), t.to_vec()));
                self.refresh_tokens();
                let ok = match (&parsed, &self.tokens) {
                    (Some((name, tag)), Some(t)) => t.check(name, &nonce, tag),
                    _ => false,
                };
                let c = &mut self.clients[ci];
                if ok {
                    let name = parsed.map(|p| p.0).unwrap_or_default();
                    self.limiter.success(ip);
                    c.gate = Gate::Open;
                    c.limit = MAX_REQ;
                    let at = proto::begin(out, auth::resp::OK);
                    out.extend_from_slice(name.as_bytes());
                    proto::end(out, at);
                    c.user = name;
                    return Ok(true);
                }
                c.close(now);
                let who = parsed.as_ref().map_or("(malformed response)".to_string(), |p| format!("as \"{}\"", auth::log_name(&p.0)));
                match self.limiter.fail(ip, now) {
                    auth::Fail::Log(n) => elog!("auth: failed attempt from {ip} {who} ({n} in the last 10 min)"),
                    auth::Fail::Blocked => elog!("auth: blocking {ip} for {} min after {} failed attempts", auth::BLOCK_NS / 60_000_000_000, auth::MAX_FAILS),
                    auth::Fail::Quiet => {}
                }
                Err(if parsed.is_none() { auth::err::CORRUPT } else { auth::err::FAILED })
            }
            _ if c.gate == Gate::Open => Ok(false),
            // any other request before authenticating
            _ => {
                c.close(now);
                Err(auth::err::REQUIRED)
            }
        }
    }

    fn handle(&mut self, ci: usize, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        if self.gate(ci, ty, payload, out)? {
            return Ok(());
        }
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
                // names are bytes on the wire: one that is not UTF-8 (or
                // holds a NUL) matches no series and is echoed back
                let mut raw = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let len = r.u16le().map_err(|_| "Corrupt")? as usize;
                    raw.push(r.take(len).map_err(|_| "Corrupt")?);
                }
                check_query(start, stop, step, &raw)?;
                let names: Vec<&str> = raw.iter().map(|b| std::str::from_utf8(b).unwrap_or("\0")).collect();
                let res = self.db.query(&self.reg, &names, start, stop, step);
                proto::encode_result_compact(out, &res, Some(&raw));
            }
            req::JOBS => {
                let mut r = Reader::new(payload);
                let since = r.i64le().unwrap_or(0);
                let groups = r.byte().unwrap_or(0) & proto::JOBS_GROUPS != 0;
                let details = disclose(&self.cfg.agent_details, self.clients[ci].tcp);
                text_frame(&mut self.text_buf, out, resp::JOBS, |s| match &mut self.jobs {
                    Some(j) => {
                        let links = match self.agents.as_mut() {
                            Some(a) => a.match_jobs(sys::now(), &j.live_links(), details),
                            None => Vec::new(),
                        };
                        if groups {
                            j.write_groups_json(s, since, &links);
                        } else {
                            j.write_json_with_agents(s, since, &links);
                        }
                    }
                    None => s.push_str("{\"live\":[],\"done\":[]}"),
                });
            }
            req::JOB_SERIES => {
                let key = proto::read_str16(&mut Reader::new(payload)).map_err(|_| "Corrupt")?;
                let j = self.jobs.as_ref().ok_or("NoJobs")?;
                proto::encode_result_compact(out, &j.series(key), None);
            }
            req::PROCS => {
                let tcp = self.clients[ci].tcp;
                self.answer_procs(tcp, payload, out);
            }
            req::AGENTS => {
                let mut r = Reader::new(payload);
                let since = r.i64le().unwrap_or(0);
                let flags = r.byte().unwrap_or(0);
                let days = r.u16le().unwrap_or(0);
                let details = flags & proto::AGENTS_NO_DETAILS == 0 && disclose(&self.cfg.agent_details, self.clients[ci].tcp);
                let jlinks = self.jobs.as_ref().map(|j| j.live_links()).unwrap_or_default();
                let a = self.agents.as_mut().ok_or("NoAgents")?;
                text_frame(&mut self.text_buf, out, resp::AGENTS, |s| a.write_json_with_jobs(s, sys::now(), since, details, &jlinks, flags, days));
            }
            req::SENSORS => {
                use std::fmt::Write as _;
                text_frame(&mut self.text_buf, out, resp::SENSORS, |s| {
                    let _ = write!(s, "t={}\n\n", self.sample.t);
                    self.col.sensor_list(&self.reg, &self.sample, s);
                });
            }
            req::RELOAD => {
                // changes what the daemon deletes: never from the network
                if self.clients[ci].tcp {
                    return Err("LocalOnly");
                }
                let m = self.reload().map_err(|e| {
                    elog!("reload failed, settings unchanged: {e}");
                    "ReloadFailed"
                })?;
                elog!("{m}");
                text_frame(&mut self.text_buf, out, resp::RELOADED, |s| s.push_str(&m));
            }
            _ => return Err("UnknownRequest"),
        }
        Ok(())
    }
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        self.db.close();
        if let Some(j) = &mut self.jobs {
            j.shutdown();
        }
        if let Some(a) = &mut self.agents {
            a.shutdown();
        }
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
        "daemon on {}: {} series, data in {}, {} {}",
        d.host,
        d.series_count(),
        cfg.data_dir.display(),
        if sys::IS_WINDOWS { "pipe" } else { "socket" },
        cfg.socket
    );
    if !cfg.listen.is_empty() {
        elog!("TCP API auth: {}", d.auth_mode().name());
    }
    d.run()?;
    elog!("stopping after {} samples (avg {} us/sample)", d.ticks, d.sample_ns_total.checked_div(d.ticks).unwrap_or(0) / 1000);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::LocalStream;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// A stalled daemon (nobody accepting) must refuse new connections
    /// after a short queue, so a TUI's connect fails
    /// and it samples locally instead of waiting on a dead connection.
    #[test]
    #[cfg(unix)]
    fn stalled_listener_refuses_after_a_short_queue() {
        let dir = std::env::temp_dir().join(format!("bedside-backlog-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sock");
        let path = path.to_str().unwrap();
        let l = listen_local(path).unwrap();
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
            // SAFETY: fd is ours; LocalStream closes it on drop
            held.push(unsafe { <LocalStream as std::os::fd::FromRawFd>::from_raw_fd(fd) });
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
        let cfg = Config { data_dir: root.0.clone(), interval: 1, jobs: false, agents: false, ..Config::default() };
        (root, cfg)
    }

    fn query_frame(start: i64, stop: i64, step: u32, names: &[&str]) -> Vec<u8> {
        let mut b = Vec::new();
        proto::encode_query(&mut b, start, stop, step, names);
        b
    }

    fn attach(d: &mut Daemon) -> LocalStream {
        let (a, b) = LocalStream::pair().unwrap();
        b.set_nonblocking(true).unwrap();
        d.clients.push(Client::new(proto::Stream::Local(b), false, sys::mono_ns()));
        a
    }

    /// One answer frame to client `i`, flushing the daemon's side while it
    /// is larger than the socket buffer.
    fn read_answer_of(d: &mut Daemon, i: usize, c: &mut LocalStream) -> (u8, Vec<u8>) {
        c.set_read_timeout(Some(std::time::Duration::from_millis(20))).unwrap();
        let mut got = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        for _ in 0..500 {
            d.clients[i].flush();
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

    fn read_answer(d: &mut Daemon, c: &mut LocalStream) -> (u8, Vec<u8>) {
        read_answer_of(d, 0, c)
    }

    /// `l` re-reads [retention] and [budget] from the config file for a
    /// local client, and is refused over TCP; the info advertises the new
    /// figures at once.
    #[test]
    fn reload_is_local_only_and_takes_new_retention_and_budgets() {
        let (root, mut cfg) = test_cfg("dreload");
        let file = root.0.join("config.toml");
        std::fs::write(&file, "# mine\n[retention]\nraw = 30\n").unwrap();
        cfg.config_path = file.clone();
        let mut d = test_daemon(&cfg);
        d.build_info();
        let info = String::from_utf8_lossy(&d.info).into_owned();
        assert!(info.contains("\nstore.raw=0,,2592000,,0\n") && info.contains("\nstore.total=0,,,,0\n"), "{info}");
        std::fs::write(&file, "# mine\n[retention]\nraw = 7\njobs = 20\n[budget]\nraw = \"1M\"\ntotal = 2G\n").unwrap();
        let mut reload = Vec::new();
        proto::simple(&mut reload, req::RELOAD);
        let mut c = attach(&mut d);
        d.clients[0].tcp = true;
        c.write_all(&reload).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        assert_eq!((ty, String::from_utf8_lossy(&body).as_ref()), (resp::ERR, "LocalOnly"));
        assert_eq!(d.db.tiers.raw.retention, 30 * 86400, "unchanged");
        d.clients[0].tcp = false;
        c.write_all(&reload).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        let body = String::from_utf8_lossy(&body);
        assert_eq!(ty, resp::RELOADED, "{body}");
        assert!(body.contains("retention raw 7 d") && body.contains("budget raw 1M") && body.contains("total 2G"), "{body}");
        assert_eq!(
            (d.db.tiers.raw.retention, d.db.jobs_retention, d.db.budgets.cat[0], d.db.budgets.total),
            (7 * 86400, 20 * 86400, Some(1 << 20), Some(2 << 30))
        );
        assert_eq!(d.db.tiers.m1.retention, Config::default().tiers.m1.retention);
        let info = String::from_utf8_lossy(&d.info).into_owned();
        assert!(info.contains("\nstore.raw=0,,604800,1048576,0\n") && info.contains("\nstore.total=0,,,2147483648,0\n"), "{info}");
        // a broken file leaves the settings as they were
        std::fs::write(&file, "[budget]\nraw = lots\n").unwrap();
        assert!(d.reload().is_err());
        assert_eq!(d.db.budgets.cat[0], Some(1 << 20));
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

    /// Regression: a name that is not UTF-8 got `E:Corrupt` for the whole
    /// query instead of an empty series for that name.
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
        assert_eq!(buf[4], b'C', "{:?}", String::from_utf8_lossy(&buf[4..n.min(40)]));
        let body = &buf[5..n];
        let win = |pat: &[u8]| body.windows(pat.len()).any(|w| w == pat);
        assert!(win(b"\x02\x00\xff\xfe"), "raw name echoed");
        assert!(win(b"\x05\x00cpu\0x"));
    }

    /// A query is answered with `C`, holding the buckets an `R` of the same
    /// result would; the old query `q` is refused.
    #[test]
    fn query_answers_compact_and_q_is_gone() {
        let (_root, cfg) = test_cfg("dqc");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        let now = sys::now();
        let ask = |d: &mut Daemon, c: &mut LocalStream, b: &[u8]| {
            c.write_all(b).unwrap();
            d.read_client(0);
            let mut buf = vec![0u8; 1 << 16];
            let n = c.read(&mut buf).unwrap();
            buf.truncate(n);
            buf
        };
        let mut b = Vec::new();
        proto::encode_query(&mut b, now - 600, now, 10, &["cpu", "nope"]);
        let got = ask(&mut d, &mut c, &b);
        assert_eq!(got[4], resp::COMPACT);
        let k = proto::decode_any(got[4], &got[5..]).unwrap();
        let mut rb = Vec::new();
        proto::encode_result(&mut rb, &d.db.query(&d.reg, &["cpu", "nope"], now - 600, now, 10));
        let r = proto::decode_result(&rb[5..]).unwrap();
        assert!(got.len() < rb.len());
        assert_eq!((r.nb, r.series.len()), (k.nb, k.series.len()));
        for (a, b) in r.series.iter().zip(&k.series) {
            assert_eq!((&a.name, a.scale), (&b.name, b.scale));
            assert!(a.b.iter().zip(&b.b).all(|(x, y)| (x.n, x.min, x.avg, x.max) == (y.n, y.min, y.avg, y.max)));
        }
        b[4] = b'q';
        let got = ask(&mut d, &mut c, &b);
        assert_eq!((got[4], &got[5..]), (resp::ERR, &b"UnknownRequest"[..]));
    }

    /// Regression: a query with start = i64::MIN, end = i64::MAX overflowed
    /// `stop - start` and killed the daemon.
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

    /// Regression: a client pipelining large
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

    fn pair_stream() -> (LocalStream, proto::Stream) {
        let (a, b) = LocalStream::pair().unwrap();
        (a, proto::Stream::Local(b))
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
            let mut rbuf = [0u8; 16384];
            while !cl.dead && got.is_none() {
                if sent < frame.len()
                    && let Ok(n) = a.write(&frame[sent..])
                {
                    sent += n;
                }
                cl.read_input(&mut rbuf);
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
        let mut rbuf = [0u8; 16384];
        cl.read_input(&mut rbuf);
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
        cl.read_input(&mut rbuf);
        assert_eq!(cl.next_frame(), Some(5));
        // past the hard cap (a client that never reads) it is dropped
        let n = cl.out.len() + MAX_OUT_HARD + (4 << 20);
        cl.out.resize(n, b'L');
        cl.flush();
        assert!(cl.dead);
    }

    /// Regression: a client that ends its input (`connect --stdio` at the
    /// end of stdin) while an answer is backed up was dropped with the
    /// answer unsent. Its pending output and the requests it sent are still
    /// delivered; then the connection ends.
    #[test]
    #[cfg(unix)]
    fn eof_with_output_backed_up_still_delivers_every_answer() {
        let (_root, cfg) = test_cfg("deof");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        // a large answer the socket cannot take at once, then a request held
        // back by the output cap, then the end of the input
        let answer_len = 11 << 20;
        d.clients[0].out.resize(answer_len, b'R');
        c.write_all(b"\x01\x00\x00\x00i").unwrap();
        c.shutdown(std::net::Shutdown::Write).unwrap();
        d.read_client(0);
        assert!(!d.clients[0].dead);
        c.set_nonblocking(true).unwrap();
        let mut got = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            match c.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
            if !d.clients.is_empty() {
                // what the poll loop does on POLLIN and POLLOUT
                d.read_client(0);
                d.clients[0].flush();
                d.answer(0);
                d.clients.retain(|c| !c.dead);
            }
        }
        assert!(d.clients.is_empty(), "the connection ends once all is sent");
        assert!(got[..answer_len].iter().all(|&b| b == b'R'));
        assert_eq!(got[answer_len + 4], resp::INFO, "the held-back request was answered");
        let n = u32::from_le_bytes(got[answer_len..answer_len + 4].try_into().unwrap()) as usize;
        assert_eq!(got.len(), answer_len + 4 + n);
    }

    // ------------------------------------------------------------ auth

    const SECRET: auth::Secret = [0x5a; 32];

    /// A daemon with auth = `mode` and one token, "laptop".
    fn auth_daemon(tag: &str, mode: &str) -> (crate::store::TmpDir, Config) {
        let (root, mut cfg) = test_cfg(tag);
        cfg.tokens = root.0.join("tokens");
        cfg.auth = mode.into();
        auth::write_tokens(&cfg.tokens, &[auth::Token { name: "laptop".into(), secret: SECRET, extra: String::new() }]).unwrap();
        (root, cfg)
    }

    /// A client that came in over TCP from `ip` (a socket pair stands in).
    fn attach_tcp(d: &mut Daemon, ip: &str) -> (LocalStream, usize) {
        let (a, b) = LocalStream::pair().unwrap();
        b.set_nonblocking(true).unwrap();
        let mut c = Client::new(proto::Stream::Local(b), true, sys::mono_ns());
        c.peer = Some(ip.parse().unwrap());
        c.admit(d.mode);
        d.clients.push(c);
        (a, d.clients.len() - 1)
    }

    /// Send `data` as client `i`, let the daemon answer, read one frame.
    fn roundtrip(d: &mut Daemon, i: usize, c: &mut LocalStream, data: &[u8]) -> (u8, Vec<u8>) {
        c.write_all(data).unwrap();
        d.read_client(i);
        read_answer_of(d, i, c)
    }

    fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        let at = proto::begin(&mut b, ty);
        b.extend_from_slice(payload);
        proto::end(&mut b, at);
        b
    }

    fn hello(d: &mut Daemon, i: usize, c: &mut LocalStream) -> (Mode, Option<auth::Nonce>) {
        let (ty, p) = roundtrip(d, i, c, &frame(auth::req::HELLO, b""));
        assert_eq!(ty, auth::resp::CHALLENGE, "{:?}", String::from_utf8_lossy(&p));
        auth::parse_challenge(&p).unwrap()
    }

    fn response(name: &str, tag: &[u8; 32]) -> Vec<u8> {
        let mut b = Vec::new();
        auth::encode_response(&mut b, name, tag);
        b
    }

    /// The client was told and is being closed: after its output it sees EOF.
    fn assert_closed(d: &mut Daemon, i: usize, c: &mut LocalStream) {
        assert!(d.clients[i].closing);
        d.clients[i].flush();
        c.set_read_timeout(Some(std::time::Duration::from_millis(200))).unwrap();
        let mut buf = [0u8; 256];
        assert_eq!(c.read(&mut buf).unwrap(), 0, "EOF after the error frame");
    }

    #[test]
    fn auth_handshake_serves_a_good_token_and_refuses_a_wrong_one() {
        let (_root, cfg) = auth_daemon("dauth", "required");
        let mut d = test_daemon(&cfg);
        assert_eq!(d.mode, Mode::Required);
        d.build_info();
        let info = String::from_utf8_lossy(&d.info).into_owned();
        assert!(info.contains("\nproto=3\n") && info.contains("\nauth=required\n"), "{info}");
        // the good secret
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.5");
        let (mode, nonce) = hello(&mut d, i, &mut c);
        assert_eq!(mode, Mode::Required);
        let nonce = nonce.unwrap();
        let good = auth::mac(&SECRET, &nonce);
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &good));
        assert_eq!((ty, p.as_slice()), (auth::resp::OK, &b"laptop"[..]));
        assert_eq!(d.clients[i].gate, Gate::Open);
        assert_eq!(d.clients[i].limit, MAX_REQ);
        let (ty, _) = roundtrip(&mut d, i, &mut c, &frame(req::INFO, b""));
        assert_eq!(ty, resp::INFO);
        // a second challenge on the same connection is refused
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, b""));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::STATE.as_bytes()));
        assert_closed(&mut d, i, &mut c);

        // a wrong secret (another address, so no rate limit from before)
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.6");
        let (_, nonce) = hello(&mut d, i, &mut c);
        let mut wrong = SECRET;
        wrong[0] ^= 1;
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&wrong, &nonce.unwrap())));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
        assert_closed(&mut d, i, &mut c);
        // an unknown name, the right secret
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.7");
        let (_, nonce) = hello(&mut d, i, &mut c);
        let (ty, _) = roundtrip(&mut d, i, &mut c, &response("nobody", &auth::mac(&SECRET, &nonce.unwrap())));
        assert_eq!(ty, resp::ERR);

        // replay: the response that worked above, on a new connection
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.8");
        let (_, nonce2) = hello(&mut d, i, &mut c);
        assert_ne!(nonce2, nonce, "a fresh nonce per connection");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &good));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
        // ... and a response without a challenge, or a malformed one
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.9");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &good));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::STATE.as_bytes()));
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.10");
        hello(&mut d, i, &mut c);
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::RESPONSE, b"\x05\x00ab"));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::CORRUPT.as_bytes()));
    }

    #[test]
    fn auth_failures_are_rate_limited_per_address() {
        let (_root, cfg) = auth_daemon("dauthrl", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.20");
        let (_, n) = hello(&mut d, i, &mut c);
        roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&[1; 32], &n.unwrap())));
        // at once again from the same address: refused before any challenge
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.20");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, b""));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::RATE.as_bytes()));
        assert_closed(&mut d, i, &mut c);
        // another address is not affected
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.21");
        let (_, n) = hello(&mut d, i, &mut c);
        let (ty, _) = roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&SECRET, &n.unwrap())));
        assert_eq!(ty, auth::resp::OK);
        // five failures block the address even for the right secret
        let ip: IpAddr = "100.64.0.22".parse().unwrap();
        let now = sys::mono_ns();
        for k in 0..auth::MAX_FAILS as u64 {
            d.limiter.fail(ip, now - (10 - k) * auth::RETRY_NS);
        }
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.22");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, b""));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::RATE.as_bytes()));
    }

    /// A TCP client that sends `i` before authenticating gets
    /// `E AuthRequired` and the connection closes (no hang). `a` on the
    /// Unix socket or with auth off says no token is needed.
    #[test]
    fn auth_unauthenticated_requests_and_modes() {
        let (_root, cfg) = auth_daemon("dauthold", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.30");
        // info and subscribe pipelined without a handshake
        let mut b = frame(req::INFO, b"");
        b.extend(frame(req::SUBSCRIBE, b""));
        let (ty, p) = roundtrip(&mut d, i, &mut c, &b);
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::REQUIRED.as_bytes()));
        assert!(!d.clients[i].subscribed);
        assert_closed(&mut d, i, &mut c);
        // before authenticating, a large frame drops the client (1 KiB cap)
        let (c2, i) = attach_tcp(&mut d, "100.64.0.31");
        (&c2).write_all(&((PREAUTH_REQ + 1) as u32).to_le_bytes()).unwrap();
        d.read_client(i);
        assert!(d.clients[i].dead);
        // the Unix socket needs no token
        let mut u = attach(&mut d);
        let ui = d.clients.len() - 1;
        assert_eq!(hello(&mut d, ui, &mut u), (Mode::Off, None));
        let (ty, _) = roundtrip(&mut d, ui, &mut u, &frame(req::INFO, b""));
        assert_eq!(ty, resp::INFO);

        let (_root3, cfg) = auth_daemon("dauthoff", "off");
        let mut d = test_daemon(&cfg);
        assert!(d.tokens.is_none());
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.34");
        assert_eq!(hello(&mut d, i, &mut c), (Mode::Off, None));
    }

    #[test]
    fn auth_revoked_tokens_lose_their_connections() {
        let (_root, cfg) = auth_daemon("dauthrev", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.40");
        let (_, n) = hello(&mut d, i, &mut c);
        assert_eq!(roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&SECRET, &n.unwrap()))).0, auth::resp::OK);
        assert_eq!(d.clients[i].user, "laptop");
        auth::token_cmd(&cfg.tokens, &["revoke".into(), "laptop".into()]).unwrap();
        d.refresh_tokens();
        assert!(d.clients[i].dead, "the open connection is closed");
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.41");
        let (_, n) = hello(&mut d, i, &mut c);
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&SECRET, &n.unwrap())));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
    }

    #[test]
    #[cfg(unix)]
    fn auth_setup_defaults_and_refusals() {
        let (root, mut cfg) = test_cfg("dauthset");
        cfg.tokens = root.0.join("tokens");
        cfg.listen = vec!["127.0.0.1:0".into()];
        // no tokens file: off (with a warning)
        assert_eq!(auth_setup(&cfg).unwrap().0, Mode::Off);
        cfg.auth = "required".into();
        assert!(auth_setup(&cfg).unwrap_err().contains("no tokens file"));
        cfg.auth = "optional".into();
        assert!(auth_setup(&cfg).unwrap_err().contains("\"required\" or \"off\""));
        // a tokens file makes required the default
        auth::write_tokens(&cfg.tokens, &[auth::Token { name: "a".into(), secret: SECRET, extra: String::new() }]).unwrap();
        cfg.auth = String::new();
        assert_eq!(auth_setup(&cfg).unwrap().0, Mode::Required);
        // one that others can read stops the daemon from starting
        std::fs::set_permissions(&cfg.tokens, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(auth_setup(&cfg).unwrap_err().contains("readable by others"));
        assert!(Daemon::new(&cfg).is_err());
        cfg.auth = "off".into();
        assert_eq!(auth_setup(&cfg).unwrap().0, Mode::Off);
    }

    /// A handshake that never finishes does not hold a slot.
    #[test]
    fn auth_pending_clients_time_out_and_are_evicted_first() {
        let (_root, cfg) = auth_daemon("dauthto", "required");
        let mut d = test_daemon(&cfg);
        let (_c, i) = attach_tcp(&mut d, "100.64.0.50");
        let born = d.clients[i].born_ns;
        sweep_idle(&mut d.clients, born + AUTH_DEADLINE_NS - 1);
        assert!(!d.clients[i].dead);
        sweep_idle(&mut d.clients, born + AUTH_DEADLINE_NS);
        assert!(d.clients[i].dead);
        // eviction prefers a pending client over an older authenticated one
        let mut clients = Vec::new();
        let mut peers = Vec::new();
        for k in 0..MAX_CLIENTS {
            let (a, b) = pair_stream();
            peers.push(a);
            add_client(&mut clients, b, true, 1000 + k as u64).unwrap();
        }
        clients[MAX_CLIENTS - 1].gate = Gate::Pending;
        let pend_fd = clients[MAX_CLIENTS - 1].stream.as_raw_fd();
        let (a, b) = pair_stream();
        peers.push(a);
        add_client(&mut clients, b, true, 9000).unwrap();
        assert!(clients.iter().all(|c| c.stream.as_raw_fd() != pend_fd || c.active_ns == 9000));
    }
}
