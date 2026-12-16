//! Connections: the listeners, each client's buffered input and output,
//! and the limits that keep one client from holding up the rest.
use super::api::Session;
use super::{Daemon, MAX_OUT, MAX_REQ};
use crate::auth::{self, Mode};
use crate::proto::{self, resp};
use crate::sys::{AsRawFd, LocalListener, RawFd};
use crate::{elog, sys};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener};

pub(super) const MAX_CLIENTS: usize = 64;
/// Unauthenticated TCP connections one source (an IPv4 address, an IPv6
/// /64) may hold at once; another from it replaces its own oldest. Without
/// this, one host connecting in a loop pushed everyone else's handshake out
/// of the slots (the oldest pending connection makes room) before it could
/// finish, so no new client could authenticate.
pub(super) const MAX_PENDING_PER_SOURCE: usize = 8;
/// A client whose unread output passes this is dropped (cannot happen to a
/// client that sends requests: see `MAX_OUT`; a stalled subscriber is
/// dropped at `MAX_OUT`).
const MAX_OUT_HARD: usize = MAX_OUT + proto::MAX_FRAME as usize + (1 << 20);
/// A client that has not subscribed and has neither sent a request nor
/// taken output for this long is closed.
const IDLE_NS: u64 = 30_000_000_000;
/// Largest request frame from a TCP client that has not authenticated yet
/// (auth = required): `a` and `x` are tiny.
pub(super) const PREAUTH_REQ: usize = 1024;
/// A TCP client must finish the handshake this soon after connecting.
pub(super) const AUTH_DEADLINE_NS: u64 = 10_000_000_000;
/// A client being closed after an error frame: its remaining input is read
/// and dropped (so the close does not reset the connection and lose the
/// frame) for at most this long.
const LINGER_NS: u64 = 2_000_000_000;
/// Reads of one client per poll round (each at most 16 KiB, or the rest of
/// one request). A client that sent small requests as fast as it read the
/// answers kept the loop to itself (it stops only when a read leaves the
/// same partial frame as before, and 16 KiB reads of 5-byte requests never
/// do): other clients waited 0.4-2 s and the sampling tick ran late.
const READS_PER_TURN: usize = 64;
/// Pending-connection queue of each listener. std listens with 128; a
/// short queue matters when the daemon stalls (a
/// SIGSTOP, a starved process): once it is full, connects are refused at
/// once, so a TUI falls back to sampling locally instead of waiting on a
/// connection the daemon will not answer, and few dead connections pile
/// up for the daemon to wade through when it resumes.
const LISTEN_BACKLOG: i32 = 16;
/// An encrypted client's output is sealed this far ahead of what the
/// socket has taken (a 16 MiB answer is not copied whole).
#[cfg(feature = "net")]
const SEAL_AHEAD: usize = 256 << 10;
const OUT_BUF_KEEP: usize = 64 * 1024;
const IN_BUF_KEEP: usize = 16 * 1024;

fn clear_and_shrink(buf: &mut Vec<u8>, keep: usize) {
    buf.clear();
    if buf.capacity() > keep {
        buf.shrink_to(keep);
    }
}

/// An encrypted client's session: its records, and the sealed output not
/// yet written (the plaintext waits in `Client::out`).
#[cfg(feature = "net")]
pub(super) struct Sealed {
    ch: bedside_client::secure::Channel,
    wire: Vec<u8>,
    wire_pos: usize,
}

pub(super) enum Listener {
    Local(LocalListener),
    Tcp(TcpListener),
}

impl Listener {
    pub(super) fn fd(&self) -> RawFd {
        match self {
            Listener::Local(l) => l.as_raw_fd(),
            Listener::Tcp(l) => l.as_raw_fd(),
        }
    }
    pub(super) fn accept(&self) -> io::Result<(proto::Stream, Option<IpAddr>)> {
        match self {
            Listener::Local(l) => l.accept().map(|(s, _)| (proto::Stream::Local(s), None)),
            Listener::Tcp(l) => l.accept().map(|(s, a)| {
                let _ = s.set_nodelay(true);
                (proto::Stream::Tcp(s), Some(a.ip()))
            }),
        }
    }
}

/// Where a client stands with the handshake.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Gate {
    /// served: after the hello on the local socket or with auth off, or
    /// authenticated
    Open,
    /// waiting for the hello (`a`) every connection starts with
    Hello,
    /// a TCP client that must authenticate, sent this nonce (one per
    /// connection)
    Challenged(auth::Nonce),
}

pub(super) struct Client {
    pub(super) stream: proto::Stream,
    pub(super) inbuf: Vec<u8>,
    /// bytes of `inbuf` already answered: a read of many small requests
    /// takes them out by moving this, and the buffer is compacted once
    /// before the next read instead of after every frame
    pub(super) in_pos: usize,
    pub(super) out: Vec<u8>,
    /// bytes of `out` already written to the socket
    pub(super) out_pos: usize,
    pub(super) subscribed: bool,
    /// it asked for events: those not yet in `out`
    pub(super) events: Option<Box<super::events::Queue>>,
    pub(super) dir_gen: u32,
    pub(super) tcp: bool,
    pub(super) dead: bool,
    /// last accept, complete request or successful write (monotonic ns)
    pub(super) active_ns: u64,
    pub(super) gate: Gate,
    /// source address of a TCP client (rate limits, logs)
    pub(super) peer: Option<IpAddr>,
    /// the token name it authenticated with ("" = none)
    pub(super) user: String,
    /// largest request frame accepted now
    pub(super) limit: usize,
    pub(super) born_ns: u64,
    /// an error frame was queued and the connection ends: send it, read
    /// and drop the rest of the input, close at EOF or `close_at_ns`
    pub(super) closing: bool,
    pub(super) close_at_ns: u64,
    pub(super) shut: bool,
    /// the client closed its side (`connect --stdio` at the end of its
    /// stdin): the requests it sent are still answered and the answers
    /// sent, then the connection ends
    pub(super) eof: bool,
    /// the encrypted session, after an `x`
    #[cfg(feature = "net")]
    pub(super) sec: Option<Box<Sealed>>,
    /// a session set up by the request being answered: it starts after
    /// that request's answer (`X`, which goes out in the clear)
    #[cfg(feature = "net")]
    pub(super) sec_next: Option<bedside_client::secure::Channel>,
}

impl Client {
    pub(super) fn new(stream: proto::Stream, tcp: bool, now: u64) -> Client {
        Client {
            stream,
            inbuf: Vec::new(),
            in_pos: 0,
            out: Vec::new(),
            out_pos: 0,
            subscribed: false,
            events: None,
            dir_gen: u32::MAX,
            tcp,
            dead: false,
            active_ns: now,
            gate: Gate::Hello,
            peer: None,
            user: String::new(),
            limit: PREAUTH_REQ,
            born_ns: now,
            closing: false,
            close_at_ns: 0,
            shut: false,
            eof: false,
            #[cfg(feature = "net")]
            sec: None,
            #[cfg(feature = "net")]
            sec_next: None,
        }
    }

    /// What the `[api]` disclosure settings know of this client: from the
    /// session it negotiated.
    pub(super) fn session(&self) -> Session {
        // a token name is set only by a successful handshake (`X`), which
        // sets up the encrypted session
        let authenticated = self.tcp && !self.user.is_empty() && self.gate == Gate::Open;
        Session { local: !self.tcp, authenticated }
    }

    /// The handshake is done: serve requests of every size.
    pub(super) fn open(&mut self) {
        self.gate = Gate::Open;
        self.limit = MAX_REQ;
    }

    /// End the connection once the queued output (an `E` frame) is sent.
    pub(super) fn close(&mut self, now: u64) {
        self.closing = true;
        self.close_at_ns = now + LINGER_NS;
        clear_and_shrink(&mut self.inbuf, IN_BUF_KEEP);
        self.in_pos = 0;
    }

    /// Buffered input not answered yet.
    pub(super) fn unanswered(&self) -> &[u8] {
        &self.inbuf[self.in_pos..]
    }

    /// Unread output.
    pub(super) fn pending(&self) -> usize {
        #[cfg(feature = "net")]
        if let Some(s) = &self.sec {
            return self.out.len() - self.out_pos + s.wire.len() - s.wire_pos;
        }
        self.out.len() - self.out_pos
    }

    /// Whether the connection is encrypted.
    #[cfg(all(test, feature = "net"))]
    pub(super) fn encrypted(&self) -> bool {
        self.sec.is_some()
    }

    /// Encrypt from here on: what is queued (the `X` that set the session
    /// up) goes out as it is, the input after the request that asked for
    /// it is the first records.
    #[cfg(feature = "net")]
    pub(super) fn start_sealed(&mut self, ch: bedside_client::secure::Channel) {
        let mut s = Sealed { ch, wire: self.out[self.out_pos..].to_vec(), wire_pos: 0 };
        clear_and_shrink(&mut self.out, OUT_BUF_KEEP);
        self.out_pos = 0;
        s.ch.push(&self.inbuf[self.in_pos..]);
        clear_and_shrink(&mut self.inbuf, IN_BUF_KEEP);
        self.in_pos = 0;
        self.sec = Some(Box::new(s));
    }

    /// Received bytes of an encrypted client, as if read from its socket
    /// (the fuzz target of the record layer).
    #[cfg(all(any(test, fuzzing), feature = "net"))]
    pub(super) fn feed_sealed(&mut self, data: &[u8]) {
        if let Some(s) = self.sec.as_mut() {
            s.ch.push(data);
        }
    }

    /// [`Client::flush`] of an encrypted client: seal the output a piece at
    /// a time ahead of the socket and write the records.
    #[cfg(feature = "net")]
    fn flush_sealed(&mut self) {
        let Client { sec, stream, out, out_pos, dead, active_ns, .. } = self;
        let Some(s) = sec.as_mut() else { return };
        loop {
            if s.wire_pos == s.wire.len() {
                s.wire.clear();
                s.wire_pos = 0;
            }
            if s.wire.len() - s.wire_pos < SEAL_AHEAD && *out_pos < out.len() {
                let n = (out.len() - *out_pos).min(SEAL_AHEAD);
                if s.ch.seal(&out[*out_pos..*out_pos + n], &mut s.wire).is_err() {
                    *dead = true;
                    return;
                }
                *out_pos += n;
            }
            if s.wire_pos == s.wire.len() {
                break;
            }
            match stream.write(&s.wire[s.wire_pos..]) {
                Ok(0) => {
                    *dead = true;
                    return;
                }
                Ok(n) => {
                    *active_ns = sys::mono_ns();
                    s.wire_pos += n;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => break,
                Err(_) => {
                    *dead = true;
                    return;
                }
            }
        }
        if s.wire.is_empty() && s.wire.capacity() > OUT_BUF_KEEP {
            s.wire.shrink_to(OUT_BUF_KEEP);
        } else if s.wire_pos >= 1 << 20 && s.wire_pos >= s.wire.len() - s.wire_pos {
            s.wire.drain(..s.wire_pos);
            s.wire_pos = 0;
        }
        self.after_flush();
    }

    /// Write as much buffered output as the socket takes.
    pub(super) fn flush(&mut self) {
        #[cfg(feature = "net")]
        if self.sec.is_some() {
            return self.flush_sealed();
        }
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
        self.after_flush();
    }

    /// The end of a flush: compact the output, apply the hard cap, and shut
    /// a closing connection down once all is sent.
    fn after_flush(&mut self) {
        if self.out_pos == self.out.len() {
            clear_and_shrink(&mut self.out, OUT_BUF_KEEP);
            self.out_pos = 0;
        } else if self.out_pos >= 1 << 20 && self.out_pos >= self.out.len() - self.out_pos {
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
    pub(super) fn read_input(&mut self, buf: &mut [u8]) {
        if self.closing {
            // drop whatever else it sent; EOF ends it. Bounded like other
            // reads: a client that keeps streaming is drained a turn at a
            // time until the linger deadline closes it.
            for _ in 0..READS_PER_TURN {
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
            return;
        }
        if self.in_pos > 0 {
            if self.in_pos == self.inbuf.len() {
                clear_and_shrink(&mut self.inbuf, IN_BUF_KEEP);
            } else {
                self.inbuf.drain(..self.in_pos);
            }
            self.in_pos = 0;
        }
        #[cfg(feature = "net")]
        if self.sec.is_some() {
            return self.read_sealed(buf);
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
            match proto::frame_size(self.unanswered(), self.limit) {
                Ok(None) => {}
                Ok(Some(_)) => break,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
    }

    /// [`Client::read_input`] of an encrypted client: the records read are
    /// opened into `inbuf`, under the same bounds.
    #[cfg(feature = "net")]
    fn read_sealed(&mut self, buf: &mut [u8]) {
        loop {
            if !self.unseal() {
                return;
            }
            if self.eof || self.pending() > MAX_OUT || self.inbuf.len() >= 4 + self.limit {
                return;
            }
            match proto::frame_size(self.unanswered(), self.limit) {
                Ok(None) => {}
                Ok(Some(_)) => return,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
            let Some(s) = self.sec.as_mut() else { return };
            match self.stream.read(buf) {
                Ok(0) => {
                    self.eof = true;
                    return;
                }
                Ok(n) => s.ch.push(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => return,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
    }

    /// Open the records received into `inbuf` while its unanswered part is
    /// under one request; false (and the client dead) when one does not
    /// verify.
    #[cfg(feature = "net")]
    fn unseal(&mut self) -> bool {
        let Client { sec, inbuf, in_pos, limit, dead, .. } = self;
        let Some(s) = sec.as_mut() else { return true };
        if s.ch.open(inbuf, *in_pos + 4 + *limit).is_err() {
            *dead = true;
            return false;
        }
        true
    }

    /// Size of the next complete request, if the client may be answered
    /// now (its unread output is at most `MAX_OUT`).
    pub(super) fn next_frame(&mut self) -> Option<usize> {
        if self.dead || self.closing || self.pending() > MAX_OUT {
            return None;
        }
        // requests whose records came in with earlier ones
        #[cfg(feature = "net")]
        if !self.unseal() {
            return None;
        }
        let size = proto::frame_size(self.unanswered(), self.limit);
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
pub(super) fn add_client(clients: &mut Vec<Client>, s: proto::Stream, tcp: bool, now: u64) -> Result<(), &'static str> {
    clients.retain(|c| !c.dead);
    if clients.len() >= MAX_CLIENTS {
        let victim = oldest_idle(clients).ok_or("Full")?;
        clients.swap_remove(victim);
    }
    s.set_nonblocking(true).map_err(|_| "Sys")?;
    clients.push(Client::new(s, tcp, now));
    Ok(())
}

/// The unauthenticated TCP connection to drop for a newcomer from source
/// `new`: the oldest of `new`'s own, else the oldest of the source with
/// the most (ties: the source whose oldest is older).
fn pending_victim(clients: &[Client], new: Option<IpAddr>) -> Option<usize> {
    let pending = |c: &Client| c.gate != Gate::Open && !c.subscribed;
    let src = |c: &Client| c.peer.map(auth::source_key);
    let oldest_of = |k: Option<IpAddr>| clients.iter().enumerate().filter(|(_, c)| pending(c) && src(c) == k).min_by_key(|(_, c)| c.born_ns).map(|(i, _)| i);
    if new.is_some()
        && let Some(i) = oldest_of(new)
    {
        return Some(i);
    }
    let count = |k: Option<IpAddr>| clients.iter().filter(|c| pending(c) && src(c) == k).count();
    let (_, i) = clients
        .iter()
        .enumerate()
        .filter(|(_, c)| pending(c))
        .map(|(i, c)| (count(src(c)), i))
        .max_by(|(na, ia), (nb, ib)| na.cmp(nb).then(clients[*ib].born_ns.cmp(&clients[*ia].born_ns)))?;
    oldest_of(src(&clients[i]))
}

/// Serve a new connection from `peer` (TCP) and put it behind the auth
/// gate. A source at its `MAX_PENDING_PER_SOURCE` loses its oldest
/// unauthenticated connection first.
pub(super) fn add_peer(clients: &mut Vec<Client>, s: proto::Stream, tcp: bool, peer: Option<IpAddr>, mode: Mode, now: u64) -> Result<(), &'static str> {
    if tcp
        && mode == Mode::Required
        && let Some(ip) = peer
    {
        let key = auth::source_key(ip);
        let mine = || clients.iter().enumerate().filter(|(_, c)| !c.dead && c.gate != Gate::Open && c.peer.map(auth::source_key) == Some(key));
        if mine().count() >= MAX_PENDING_PER_SOURCE
            && let Some((i, _)) = mine().min_by_key(|(_, c)| c.born_ns)
        {
            clients[i].dead = true;
        }
    }
    // all slots taken: an unauthenticated connection makes room, taken from
    // the newcomer's own source if it has any, else from the source holding
    // the most, so one source's flood never displaces another's handshake
    // while it holds more of them
    clients.retain(|c| !c.dead);
    if clients.len() >= MAX_CLIENTS
        && let Some(i) = pending_victim(clients, peer.map(auth::source_key))
    {
        clients.swap_remove(i);
    }
    add_client(clients, s, tcp, now)?;
    let c = clients.last_mut().expect("just added");
    c.peer = peer;
    Ok(())
}

/// Close clients that have not subscribed and have been idle for `IDLE_NS`
/// (no request, no output taken): idle or half-open connections must not
/// hold the 64 slots.
pub(super) fn sweep_idle(clients: &mut [Client], now: u64) {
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
pub(super) fn listen_local(path: &str) -> io::Result<LocalListener> {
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
pub(super) fn listen_tcp(addr: &str) -> io::Result<TcpListener> {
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

/// The user id at the other end of a Unix socket connection.
#[cfg(unix)]
pub(super) fn peer_uid(fd: RawFd) -> Option<u32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: fd is a socket we own; cred and len are valid out pointers.
        let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
        (r == 0).then_some(cred.uid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let (mut uid, mut gid) = (u32::MAX, u32::MAX);
        // SAFETY: fd is a socket we own; uid and gid are valid out pointers.
        let r = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        (r == 0).then_some(uid)
    }
}

/// Whether a local client running as `uid` is served: the daemon's own
/// user, or root. The socket's mode 0600 is meant to ensure this already,
/// but the mode is set just after bind, a configured socket path can sit
/// in a shared directory, and some systems ignore a socket's mode.
#[cfg(unix)]
pub(super) fn local_uid_allowed(uid: Option<u32>) -> bool {
    // SAFETY: geteuid cannot fail.
    uid.is_some_and(|u| u == 0 || u == unsafe { libc::geteuid() })
}

impl Daemon<'_> {
    pub(super) fn accept(&mut self, li: usize) {
        loop {
            let Ok((s, peer)) = self.listeners[li].accept() else { return };
            let tcp = matches!(self.listeners[li], Listener::Tcp(_));
            #[cfg(unix)]
            if !tcp {
                let uid = peer_uid(s.as_raw_fd());
                if !local_uid_allowed(uid) {
                    if !self.refused_local {
                        self.refused_local = true;
                        elog!("refusing local connections from other users (uid {}); further refusals are not logged", uid.map_or(-1, |u| u as i64));
                    }
                    continue;
                }
            }
            // refused: dropping the stream closes the connection
            let _ = add_peer(&mut self.clients, s, tcp, peer, self.mode, sys::mono_ns());
        }
    }

    pub(super) fn retry_listeners(&mut self) {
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

    /// Read and answer what client `i` sent, for at most `READS_PER_TURN`
    /// reads: a client that keeps sending is served again at the next poll
    /// round, after the other clients and the sampling tick.
    pub(super) fn read_client(&mut self, i: usize) {
        let mut rbuf = std::mem::take(&mut self.read_buf);
        for _ in 0..READS_PER_TURN {
            if self.clients[i].dead {
                break;
            }
            let before = self.clients[i].unanswered().len();
            self.clients[i].read_input(&mut rbuf);
            self.answer(i);
            // stop when the socket had nothing new or output is over the cap
            if self.clients[i].unanswered().len() == before || self.clients[i].pending() > MAX_OUT {
                break;
            }
        }
        self.read_buf = rbuf;
    }

    /// Answer buffered requests while the client's unread output allows.
    pub(super) fn answer(&mut self, i: usize) {
        while let Some(size) = self.clients[i].next_frame() {
            let inbuf = std::mem::take(&mut self.clients[i].inbuf);
            let pos = self.clients[i].in_pos;
            // send the answers so far before a request that can take a
            // while (a cold process scan, a long query): it must not hold
            // back the info, directory and live sample a client that just
            // connected asked for first
            if self.clients[i].pending() > 0 && slow_request(inbuf[pos + 4]) {
                self.clients[i].flush();
            }
            let mut out = std::mem::take(&mut self.clients[i].out);
            if let Err(e) = self.handle(i, inbuf[pos + 4], &inbuf[pos + 5..pos + size], &mut out) {
                let at = proto::begin(&mut out, resp::ERR);
                out.extend_from_slice(e.as_bytes());
                proto::end(&mut out, at);
            }
            let c = &mut self.clients[i];
            c.out = out;
            c.inbuf = inbuf;
            c.in_pos = pos + size;
            if c.in_pos == c.inbuf.len() {
                clear_and_shrink(&mut c.inbuf, IN_BUF_KEEP);
                c.in_pos = 0;
            }
            c.active_ns = sys::mono_ns();
            #[cfg(feature = "net")]
            if let Some(ch) = c.sec_next.take() {
                c.start_sealed(ch);
            }
        }
        let c = &mut self.clients[i];
        c.flush();
        // its input ended: done once every request is answered and sent (a
        // request held back by the output cap is answered after a flush)
        if c.eof && c.pending() == 0 && c.next_frame().is_none() {
            c.dead = true;
        }
    }
}

/// Requests whose answer can take a while to make (reading files, a
/// process scan): the answers before them are sent first.
fn slow_request(ty: u8) -> bool {
    use proto::req;
    matches!(ty, req::QUERY | req::PROCS | req::SENSORS | req::LISTENING | req::STORAGE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::tests::*;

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

    /// The local socket serves its own user (and root) only, whatever the
    /// socket file's mode: the peer's uid is checked at accept.
    #[test]
    #[cfg(unix)]
    fn local_connections_from_other_users_are_refused() {
        let me = unsafe { libc::geteuid() };
        let (a, b) = LocalStream::pair().unwrap();
        assert_eq!(peer_uid(a.as_raw_fd()), Some(me));
        assert_eq!(peer_uid(b.as_raw_fd()), Some(me));
        assert!(local_uid_allowed(Some(me)));
        assert!(local_uid_allowed(Some(0)));
        assert!(!local_uid_allowed(Some(me.wrapping_add(1).max(1))));
        assert!(!local_uid_allowed(None), "unknown peer");
        // our own connection through the listener is served
        let (root, cfg) = test_cfg("dpeer");
        let mut d = test_daemon(&cfg);
        let path = root.0.join("s");
        let path = path.to_str().unwrap();
        d.listeners.push(Listener::Local(listen_local(path).unwrap()));
        let _c = LocalStream::connect(path).unwrap();
        d.accept(0);
        assert_eq!(d.clients.len(), 1);
        assert!(!d.refused_local);
    }

    /// Many small requests sent back to back, cut across reads at odd
    /// places, are each answered once and in order (the input is consumed
    /// through a read offset, not by moving the buffer after every frame).
    #[test]
    fn pipelined_small_requests_are_answered_in_order() {
        let (_root, cfg) = test_cfg("dpipe");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        c.set_nonblocking(true).unwrap();
        let n = 20_000;
        let mut reqs = Vec::new();
        let mut want = Vec::new();
        for k in 0..n {
            let at = proto::begin(&mut reqs, if k % 3 == 2 { b'z' } else { proto::req::INFO });
            // odd sizes: payloads on the unknown requests (an `i` takes none)
            if k % 3 == 2 {
                reqs.extend(std::iter::repeat_n(b'.', k % 7));
            }
            proto::end(&mut reqs, at);
            want.push(if k % 3 == 2 { resp::ERR } else { resp::INFO });
        }
        let (mut sent, mut got, mut types) = (0, Vec::new(), Vec::new());
        let mut buf = vec![0u8; 1 << 16];
        let t0 = std::time::Instant::now();
        while types.len() < n {
            if sent < reqs.len()
                && let Ok(k) = c.write(&reqs[sent..reqs.len().min(sent + 7777)])
            {
                sent += k;
            }
            d.read_client(0);
            d.clients[0].flush();
            assert!(!d.clients[0].dead);
            while let Ok(k) = c.read(&mut buf) {
                got.extend_from_slice(&buf[..k]);
            }
            let mut at = 0;
            while let Ok(Some(size)) = proto::frame_size(&got[at..], proto::MAX_FRAME as usize) {
                types.push(got[at + 4]);
                at += size;
            }
            got.drain(..at);
            assert!(t0.elapsed().as_secs() < 60, "{} of {n} answers", types.len());
        }
        assert_eq!(types, want);
        assert!(got.is_empty());
    }

    /// Regression: a client that keeps sending small requests and reading
    /// the answers held `read_client` for as long as it kept sending (see
    /// `READS_PER_TURN`). Over TCP, so reads take 16 KiB at a time.
    #[test]
    fn a_client_that_keeps_sending_yields_after_a_turn() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let (_root, cfg) = test_cfg("dturn");
        let mut d = test_daemon(&cfg);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (srv, _) = l.accept().unwrap();
        srv.set_nonblocking(true).unwrap();
        d.clients.push(Client::new(proto::Stream::Tcp(srv), true, sys::mono_ns()));
        d.clients[0].open();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (w, r) = (c.try_clone().unwrap(), c);
        let (s1, s2) = (stop.clone(), stop.clone());
        let writer = std::thread::spawn(move || {
            let mut b = Vec::new();
            for _ in 0..4000 {
                proto::empty_frame(&mut b, b'z');
            }
            // bounded, so the old code (which looped until the input
            // stopped) fails rather than hangs
            let t = std::time::Instant::now();
            while !s1.load(Relaxed) && t.elapsed().as_secs() < 3 {
                if (&w).write_all(&b).is_err() {
                    break;
                }
            }
        });
        let reader = std::thread::spawn(move || {
            r.set_read_timeout(Some(std::time::Duration::from_millis(50))).unwrap();
            let mut buf = vec![0u8; 1 << 16];
            while !s2.load(Relaxed) {
                let _ = (&r).read(&mut buf);
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        let t0 = std::time::Instant::now();
        // CPU time of this thread, not wall time: on a loaded machine a turn
        // can be preempted for longer than the bound without doing more work
        // (Windows: wall time)
        #[cfg(unix)]
        let cpu = || {
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: ts is a valid out-pointer for the call
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
            std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
        };
        #[cfg(not(unix))]
        let cpu = || t0.elapsed();
        let mut longest = std::time::Duration::ZERO;
        let mut turns = 0;
        // at least 500 ms and 20 turns: a busy machine may give the loop
        // fewer turns in 500 ms (bounded by the writer's 3 s)
        while (t0.elapsed().as_millis() < 500 || turns < 20) && t0.elapsed().as_secs() < 3 {
            let t = cpu();
            d.read_client(0);
            longest = longest.max(cpu().saturating_sub(t));
            turns += 1;
        }
        stop.store(true, Relaxed);
        d.clients.clear();
        writer.join().unwrap();
        reader.join().unwrap();
        assert!(turns > 10 && longest.as_millis() < 200, "{turns} turns, the longest {longest:?}");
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
            reqs.extend(query_bytes(now - 200_000, now, 1, &["cpu"]));
        }
        (&c).write_all(&reqs).unwrap();
        d.read_client(0);
        assert!(!d.clients[0].dead);
        assert!(d.clients[0].pending() <= MAX_OUT + proto::MAX_FRAME as usize, "{} bytes buffered", d.clients[0].pending());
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
            clients.last_mut().unwrap().open();
        }
        // the TUI keeps its subscription however long it is quiet
        clients[0].subscribed = true;
        let sub_fd = clients[0].stream.as_raw_fd();
        let oldest_idle_fd = clients[1].stream.as_raw_fd();
        let (a, b) = pair_stream();
        peers.push(a);
        add_client(&mut clients, b, true, 5000).unwrap();
        clients.last_mut().unwrap().open();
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
            cl.open();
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
        cl.open();
        // an 11 MB answer (65 535 one-letter names over 10 buckets) passes check_query
        let names = vec!["x"; 65535];
        assert!(proto::check_query(0, 10, 1, &names).is_ok());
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

    #[test]
    fn drained_client_and_text_buffers_shrink() {
        // 1. Plaintext Client::out shrinks after draining a >64 KiB reply.
        let (mut peer, stream) = pair_stream();
        peer.set_nonblocking(true).unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut cl = Client::new(stream, false, 0);
        cl.open();
        cl.out.resize(256 * 1024, b'R');
        assert!(cl.out.capacity() > OUT_BUF_KEEP);
        let mut tmp = [0u8; 65536];
        let mut read_all = 0;
        while read_all < 256 * 1024 {
            cl.flush();
            if let Ok(n) = peer.read(&mut tmp) {
                read_all += n;
            }
            assert!(!cl.dead);
        }
        cl.flush();
        assert!(cl.out.is_empty());
        assert!(cl.out.capacity() <= OUT_BUF_KEEP, "out cap={}", cl.out.capacity());

        // 2. Client::inbuf shrinks after Daemon::answer drains a >16 KiB frame.
        let (_root, cfg) = test_cfg("dshrink");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        c.set_nonblocking(true).unwrap();
        let mut req = Vec::new();
        let at = proto::begin(&mut req, b'z');
        req.extend(std::iter::repeat_n(b'x', 64 * 1024));
        proto::end(&mut req, at);
        let mut sent = 0;
        while sent < req.len() {
            if let Ok(n) = c.write(&req[sent..]) {
                sent += n;
            }
            d.read_client(0);
        }
        while d.clients[0].in_pos < d.clients[0].inbuf.len() || !d.clients[0].inbuf.is_empty() {
            d.read_client(0);
            let _ = c.read(&mut tmp);
        }
        assert!(d.clients[0].inbuf.is_empty());
        assert!(d.clients[0].inbuf.capacity() <= IN_BUF_KEEP, "inbuf cap={}", d.clients[0].inbuf.capacity());

        // 3. Daemon::text_buf shrinks after sending a >16 KiB text reply.
        d.text_buf.reserve(128 * 1024);
        assert!(d.text_buf.capacity() > super::super::TEXT_BUF_KEEP);
        super::super::clear_text_buf(&mut d.text_buf);
        assert!(d.text_buf.is_empty());
        assert!(d.text_buf.capacity() <= super::super::TEXT_BUF_KEEP, "text_buf cap={}", d.text_buf.capacity());
    }

    #[cfg(feature = "net")]
    #[test]
    fn drained_sealed_wire_and_out_shrink() {
        let (mut peer, stream) = pair_stream();
        peer.set_nonblocking(true).unwrap();
        stream.set_nonblocking(true).unwrap();
        let key = [0x42u8; 32];
        let (init, m1) = bedside_client::secure::Initiator::start(&key, b"shrink-test").unwrap();
        let (m2, server_ch) = bedside_client::secure::respond(&key, b"shrink-test", &m1).unwrap();
        let mut client_ch = init.finish(&m2).unwrap();

        let mut cl = Client::new(stream, true, 0);
        cl.open();
        cl.start_sealed(server_ch);
        let payload_len = 512 * 1024;
        cl.out.resize(payload_len, b'Q');
        assert!(cl.out.capacity() > OUT_BUF_KEEP);

        let mut buf = [0u8; 65536];
        let mut plain = Vec::new();
        while plain.len() < payload_len {
            cl.flush();
            assert!(!cl.dead);
            if let Ok(n) = peer.read(&mut buf) {
                client_ch.push(&buf[..n]);
                client_ch.open(&mut plain, usize::MAX).unwrap();
            }
        }
        cl.flush();
        assert!(cl.out.is_empty());
        assert!(cl.out.capacity() <= OUT_BUF_KEEP, "out cap={}", cl.out.capacity());
        let wire = &cl.sec.as_ref().unwrap().wire;
        assert!(wire.is_empty());
        assert!(wire.capacity() <= OUT_BUF_KEEP, "wire cap={}", wire.capacity());
    }
}
