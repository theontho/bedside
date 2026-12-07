//! `vitals-rs daemon`: sample every interval, append to the store, serve the
//! read-only API on a Unix socket and optional TCP listeners.
use crate::codec::{MISSING, Put, Reader};
use crate::collect::Collector;
use crate::config::Config;
use crate::db::Db;
use crate::jobs::Tracker;
use crate::plug::Plug;
use crate::proto::{self, req, resp};
use crate::series::{Registry, Sample};
use crate::{elog, sys};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, Ordering};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_CLIENTS: usize = 64;
const MAX_OUT: usize = 8 << 20;
const LISTEN_RETRY_NS: u64 = 30_000_000_000;
/// Pending-connection queue of each listener, as in the Zig daemon. std
/// listens with 128; a short queue matters when the daemon stalls (a
/// SIGSTOP, a starved process): once it is full, connects are refused at
/// once, so a TUI falls back to sampling locally instead of waiting on a
/// connection the daemon will not answer, and few dead connections pile
/// up for the daemon to wade through when it resumes.
const LISTEN_BACKLOG: libc::c_int = 16;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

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
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(cfg.data_dir.join("lock"))?;
    // SAFETY: valid fd owned by f.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning"));
    }
    Ok(f)
}

enum Listener {
    Unix(UnixListener),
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
    subscribed: bool,
    dir_gen: u32,
    dead: bool,
}

impl Client {
    /// Write as much buffered output as the socket takes.
    fn flush(&mut self) {
        while !self.out.is_empty() {
            match self.stream.write(&self.out) {
                Ok(0) => {
                    self.dead = true;
                    return;
                }
                Ok(n) => {
                    self.out.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => break,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
        if self.out.len() > MAX_OUT {
            self.dead = true;
        }
    }
}

fn listen_unix(path: &str) -> io::Result<UnixListener> {
    // a stale socket from a crashed daemon: remove it if nobody answers
    if proto::connect(path).is_ok() {
        return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning"));
    }
    let _ = std::fs::remove_file(path);
    if let Some(parent) = std::path::Path::new(path).parent() {
        sys::mkdirp(parent)?;
    }
    let l = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    set_backlog(l.as_raw_fd())?;
    l.set_nonblocking(true)?;
    Ok(l)
}

/// Bind a numeric "ip:port" (or "[v6]:port", port defaults to 7778).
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
    // SAFETY: fd is a valid listening socket owned by the caller.
    if unsafe { libc::listen(fd, LISTEN_BACKLOG) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
}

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
        let jobs = if sys::IS_LINUX && cfg.jobs { Some(Tracker::new(cfg)?) } else { None };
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
        })
    }

    pub fn series_count(&self) -> usize {
        self.reg.count()
    }

    fn build_info(&mut self) {
        let c = self.cfg;
        let mut s = format!(
            "host={}\nversion={VERSION}\nproto={}\ninterval={}\nsource=daemon\nimpl=vitals-rs\n",
            self.host,
            proto::VERSION,
            c.interval
        );
        self.col.info(&mut s);
        if let Some(p) = c.price_per_kwh {
            s += &format!("price_per_kwh={p}\ncurrency={}\n", c.currency);
        }
        s += &format!("baseline_watts={}\npsu_efficiency={}\n", c.baseline_watts, c.psu_efficiency);
        if self.jobs.is_some() {
            s += "jobs=1\n";
        }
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
        let mut pfds: Vec<libc::pollfd> = Vec::new();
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
            pfds.extend(self.listeners.iter().map(|l| libc::pollfd { fd: l.fd(), events: libc::POLLIN, revents: 0 }));
            pfds.extend(self.clients.iter().map(|c| libc::pollfd {
                fd: c.stream.as_raw_fd(),
                events: libc::POLLIN | if c.out.is_empty() { 0 } else { libc::POLLOUT },
                revents: 0,
            }));
            let ms = (wait_ns / 1_000_000 + 1).min(1000) as libc::c_int;
            // SAFETY: pfds is a valid array of pfds.len() pollfds.
            let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, ms) };
            if n <= 0 {
                continue;
            }
            let nl = self.listeners.len();
            for (i, p) in pfds[..nl].iter().enumerate() {
                if p.revents & libc::POLLIN != 0 {
                    self.accept(i);
                }
            }
            let ncl = pfds.len() - nl;
            for i in 0..ncl {
                let re = pfds[nl + i].revents;
                if re & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    self.read_client(i);
                }
                if re & libc::POLLOUT != 0 {
                    self.clients[i].flush();
                }
            }
            self.clients.retain(|c| !c.dead);
        }
        self.db.sync();
        Ok(())
    }

    fn accept(&mut self, li: usize) {
        loop {
            let Ok(s) = self.listeners[li].accept() else { return };
            if self.clients.len() >= MAX_CLIENTS {
                continue; // dropped: closes the connection
            }
            if s.set_nonblocking(true).is_err() {
                continue;
            }
            self.clients.push(Client { stream: s, inbuf: Vec::new(), out: Vec::new(), subscribed: false, dir_gen: u32::MAX, dead: false });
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
        let mut buf = [0u8; 16384];
        {
            let c = &mut self.clients[i];
            loop {
                match c.stream.read(&mut buf) {
                    Ok(0) => {
                        c.dead = true;
                        return;
                    }
                    Ok(n) => {
                        c.inbuf.extend_from_slice(&buf[..n]);
                        if c.inbuf.len() > proto::MAX_REQUEST as usize {
                            c.dead = true;
                            return;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => break,
                    Err(_) => {
                        c.dead = true;
                        return;
                    }
                }
            }
        }
        let inbuf = std::mem::take(&mut self.clients[i].inbuf);
        let mut start = 0;
        while inbuf.len() - start >= 4 {
            let len = u32::from_le_bytes(inbuf[start..start + 4].try_into().unwrap()) as usize;
            if len == 0 || len > proto::MAX_REQUEST as usize {
                self.clients[i].dead = true;
                return;
            }
            if inbuf.len() - start < 4 + len {
                break;
            }
            let ty = inbuf[start + 4];
            let payload = &inbuf[start + 5..start + 4 + len];
            let mut out = std::mem::take(&mut self.clients[i].out);
            if let Err(e) = self.handle(i, ty, payload, &mut out) {
                let at = proto::begin(&mut out, resp::ERR);
                out.extend_from_slice(e.as_bytes());
                proto::end(&mut out, at);
            }
            self.clients[i].out = out;
            start += 4 + len;
            // A client that sends requests without reading the answers must
            // not grow the daemon's memory: once its unread output is over
            // the cap, stop answering its further requests and drop it.
            if self.clients[i].out.len() > MAX_OUT {
                self.clients[i].flush();
                if self.clients[i].out.len() > MAX_OUT || self.clients[i].dead {
                    self.clients[i].dead = true;
                    return;
                }
            }
        }
        let c = &mut self.clients[i];
        c.inbuf = inbuf;
        c.inbuf.drain(..start);
        c.flush();
    }

    /// Answer one request into `out`; Err(name) becomes an 'E' frame.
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
            _ => return Err("UnknownRequest"),
        }
        Ok(())
    }
}

/// Validate a client's query before any arithmetic on it. Every field comes
/// from the socket or the TCP port, so extreme times must not overflow, and
/// the answer must fit in one frame rather than allocate without bound.
pub fn check_query<N: AsRef<[u8]>>(start: i64, stop: i64, step: u32, names: &[N]) -> Result<(), &'static str> {
    if !sys::sane_time(start) || !sys::sane_time(stop) || stop <= start {
        return Err("BadRange");
    }
    let span = (stop - start) as u64;
    let step = step.max(1) as u64;
    if span / step > 200_000 {
        return Err("BadRange");
    }
    let nb = span.div_ceil(step);
    // 'R' frame: type, start, step, nb, tier, count, then per series its
    // name, scale and 16 bytes per bucket
    let mut size: u64 = 1 + 8 + 4 + 4 + 2 + 3 + 2;
    for nm in names {
        size += 2 + nm.as_ref().len() as u64 + 4 + nb * 16;
    }
    if size > proto::MAX_FRAME as u64 {
        return Err("TooLarge");
    }
    Ok(())
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        self.db.close();
        if let Some(j) = &mut self.jobs {
            j.shutdown();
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
    use std::os::unix::net::UnixStream;

    /// A stalled daemon (nobody accepting) must refuse new connections
    /// after a short queue, as the Zig daemon does, so a TUI's connect fails
    /// and it samples locally instead of waiting on a dead connection.
    #[test]
    fn stalled_listener_refuses_after_a_short_queue() {
        let dir = std::env::temp_dir().join(format!("vitals-rs-backlog-{}", std::process::id()));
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
        d.clients.push(Client { stream: proto::Stream::Unix(b), inbuf: Vec::new(), out: Vec::new(), subscribed: false, dir_gen: u32::MAX, dead: false });
        a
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
        assert!(d.clients[0].dead);
        assert!(d.clients[0].out.len() <= MAX_OUT + proto::MAX_FRAME as usize, "{} bytes buffered", d.clients[0].out.len());
    }
}
