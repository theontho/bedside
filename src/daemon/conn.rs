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
/// Slots TCP clients may take; the rest are for local ones, so the network
/// cannot lock this machine's own clients out.
pub(super) const TCP_SLOTS: usize = MAX_CLIENTS - 8;
/// TCP connections one source may hold, authenticated or not.
pub(super) const MAX_PER_SOURCE: usize = 32;
/// TCP connections one token may hold: past it, the new one replaces the
/// token's oldest.
#[cfg(feature = "net")]
pub(super) const MAX_PER_TOKEN: usize = 16;
/// How long one client's requests are answered before the others (and the
/// sampling tick) get their turn; at least one request is.
const TURN_NS: u64 = 50_000_000;
/// Request intake pauses earlier for unprivileged system pipe readers.
const READER_MAX_OUT: usize = 1 << 20;
/// Last-resort bound beyond the request and subscription limits.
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
/// Refusals draining a hello after sending Full; never service their requests.
const MAX_REFUSALS: usize = 8;
/// The trusted local overflow connection gets a hello and one INFO only.
const DIAGNOSTIC_NS: u64 = 2_000_000_000;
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
    pub(super) read_only_pipe: bool,
    pub(super) dead: bool,
    /// last accept, complete request or successful write (monotonic ns)
    pub(super) active_ns: u64,
    /// First sweep with pending output since the last successful write.
    stalled_since: Option<u64>,
    /// Local peer at accept time. Diagnostics only, never authority.
    pid: Option<u32>,
    pub(super) gate: Gate,
    /// source address of a TCP client (rate limits, logs)
    pub(super) peer: Option<IpAddr>,
    /// the token name it authenticated with ("" = none), and the secret:
    /// the connection ends when the name gets another
    pub(super) user: String,
    pub(super) secret: Option<auth::Secret>,
    /// the requests in `inbuf` wait until then (monotonic ns; 0: nothing is
    /// held): its turn was over, or its source is past its handshakes a
    /// second. Nothing is read meanwhile.
    pub(super) held_ns: u64,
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
        #[cfg(windows)]
        let read_only_pipe = matches!(&stream, proto::Stream::Local(s) if s.read_only());
        #[cfg(unix)]
        let read_only_pipe = false;
        Client {
            read_only_pipe,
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
            stalled_since: None,
            pid: None,
            gate: Gate::Hello,
            peer: None,
            user: String::new(),
            secret: None,
            held_ns: 0,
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
        Session { local: !self.tcp && !self.read_only_pipe, authenticated, read_only_pipe: self.read_only_pipe }
    }

    /// The handshake is done: serve requests of every size.
    pub(super) fn open(&mut self) {
        self.gate = Gate::Open;
        self.limit = MAX_REQ;
    }

    /// End the connection once the queued output is sent.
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

    /// Backpressure, not an answer-size limit. One complete response can
    /// cross the threshold; no new request is served until it drains.
    pub(super) fn output_blocked(&self) -> bool {
        self.pending() > if self.read_only_pipe { READER_MAX_OUT } else { MAX_OUT }
    }

    /// A history answer can still be draining at the next sampling tick.
    /// Allow one full frame beyond the reader's smaller intake threshold.
    pub(super) fn subscriber_stalled(&self) -> bool {
        self.pending() > if self.read_only_pipe { READER_MAX_OUT + proto::MAX_FRAME as usize } else { MAX_OUT }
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
        let Client { sec, stream, out, out_pos, dead, active_ns, stalled_since, .. } = self;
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
                    *stalled_since = None;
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
                    self.stalled_since = None;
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
        while !self.eof && !self.output_blocked() && self.inbuf.len() < 4 + self.limit {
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
            if self.eof || self.output_blocked() || self.inbuf.len() >= 4 + self.limit {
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
        if self.dead || self.closing || self.output_blocked() {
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

/// Of the clients `among` takes, the one that has been idle longest and has
/// not subscribed; one that has not authenticated goes first.
fn oldest_idle(clients: &[Client], among: impl Fn(&Client) -> bool) -> Option<usize> {
    let idle = clients.iter().enumerate().filter(|(_, c)| !c.subscribed && among(c));
    idle.min_by_key(|(_, c)| (c.gate == Gate::Open && !c.closing, c.active_ns)).map(|(i, _)| i)
}

/// The connection to drop for a new one (None: the newcomer is refused): an
/// unauthenticated one ([`pending_victim`]), else the one idle longest. A
/// TCP client only displaces TCP clients while they hold all their slots; a
/// local one, with nobody idle, takes the oldest TCP subscriber's place.
fn victim(clients: &[Client], tcp: bool, new: Option<IpAddr>) -> Option<usize> {
    let only_tcp = tcp && tcp_count(clients) >= TCP_SLOTS;
    let among = |c: &Client| c.tcp || !only_tcp;
    pending_victim(clients, new, among).or_else(|| oldest_idle(clients, among)).or_else(|| {
        let subs = clients.iter().enumerate().filter(|(_, c)| c.tcp && !tcp);
        subs.min_by_key(|(_, c)| c.born_ns).map(|(i, _)| i)
    })
}

fn tcp_count(clients: &[Client]) -> usize {
    clients.iter().filter(|c| c.tcp).count()
}

/// The unauthenticated connection among those `among` takes to drop for a
/// newcomer from source `new`: the oldest of `new`'s own, else the oldest of
/// the source with the most (ties: the source whose oldest is older), so one
/// source's flood never displaces another's handshake while it holds more
/// of them.
fn pending_victim(clients: &[Client], new: Option<IpAddr>, among: impl Fn(&Client) -> bool) -> Option<usize> {
    let pending = |c: &Client| c.gate != Gate::Open && !c.subscribed && among(c);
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

/// Make room before adding a client. A refusal keeps its stream so the
/// daemon can send the reason before closing it.
fn make_room(clients: &mut Vec<Client>, incoming: &Client, mode: Mode) -> Result<(), &'static str> {
    clients.retain(|c| !c.dead);
    // Unprivileged local users cannot evict a fleet or admin connection.
    if incoming.read_only_pipe && clients.len() >= MAX_CLIENTS - 4 {
        return Err("Full");
    }
    let tcp = incoming.tcp;
    let key = incoming.peer.map(auth::source_key);
    if tcp && key.is_some() {
        let mine = |c: &Client| c.peer.map(auth::source_key) == key;
        let pending = || clients.iter().enumerate().filter(|(_, c)| mine(c) && c.gate != Gate::Open);
        if mode == Mode::Required
            && pending().count() >= MAX_PENDING_PER_SOURCE
            && let Some((i, _)) = pending().min_by_key(|(_, c)| c.born_ns)
        {
            clients.swap_remove(i);
        }
        if clients.iter().filter(|c| mine(c)).count() >= MAX_PER_SOURCE {
            let v = oldest_idle(clients, mine).ok_or("Full")?;
            clients.swap_remove(v);
        }
    }
    if clients.len() >= MAX_CLIENTS || tcp && tcp_count(clients) >= TCP_SLOTS {
        let v = victim(clients, tcp, key).ok_or("Full")?;
        clients.swap_remove(v);
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn add_peer(clients: &mut Vec<Client>, s: proto::Stream, tcp: bool, peer: Option<IpAddr>, mode: Mode, now: u64) -> Result<(), &'static str> {
    s.set_nonblocking(true).map_err(|_| "Sys")?;
    let mut c = Client::new(s, tcp, now);
    c.peer = peer;
    make_room(clients, &c, mode)?;
    clients.push(c);
    Ok(())
}

#[cfg(test)]
pub(super) fn add_client(clients: &mut Vec<Client>, s: proto::Stream, tcp: bool, peer: Option<IpAddr>, now: u64) -> Result<(), &'static str> {
    add_peer(clients, s, tcp, peer, Mode::Off, now)
}

/// Client `ci` has just authenticated: when its token now has more than
/// `MAX_PER_TOKEN` connections, the oldest of the others ends, one that has
/// not subscribed first.
#[cfg(feature = "net")]
pub(super) fn make_token_room(clients: &mut [Client], ci: usize) {
    let name = clients[ci].user.clone();
    let mine = |c: &Client| !c.dead && c.user == name;
    if clients.iter().filter(|c| mine(c)).count() > MAX_PER_TOKEN
        && let Some((i, _)) = clients.iter().enumerate().filter(|(i, c)| *i != ci && mine(c)).min_by_key(|(_, c)| (c.subscribed, c.active_ns))
    {
        clients[i].dead = true;
    }
}

/// Sweep idle clients, stalled subscribers and unfinished handshakes.
pub(super) fn sweep_idle(clients: &mut [Client], now: u64) {
    sweep_at(clients, now, sys::awake_ns());
}

fn sweep_at(clients: &mut [Client], now: u64, awake: u64) {
    for c in clients {
        // Requests are not evidence of output progress. A quiet subscriber
        // with nothing to send, however, can stay connected indefinitely.
        if c.subscribed && c.pending() > 0 && awake.saturating_sub(*c.stalled_since.get_or_insert(awake)) >= IDLE_NS {
            // The daemon itself may have been paused in poll. Give a reader
            // that caught up meanwhile a chance before expiring its slot.
            c.flush();
            if c.stalled_since.is_some() {
                c.dead = true;
            }
        }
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

#[cfg(windows)]
fn log_pipe_drop(reason: &str) {
    use std::time::{Duration, Instant};
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
        *last = Some(Instant::now());
        drop(last);
        elog!("system pipe: dropped connection ({reason}); suppressing further drops for one minute");
    }
}

/// The local socket (Unix) or named pipe (Windows) for the CLI and the TUI.
pub(super) fn listen_local(path: &str) -> io::Result<LocalListener> {
    // a stale socket from a crashed daemon (nobody answered); a pipe goes
    // away with its process and FILE_FLAG_FIRST_PIPE_INSTANCE rejects a second
    // listener on the exact pipe without hitting any client --system fallback
    #[cfg(unix)]
    {
        if proto::connect(path).is_ok() {
            return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning"));
        }
        // (only a socket: a mistyped path must not delete a file)
        use std::os::unix::fs::FileTypeExt;
        if let Ok(m) = std::fs::symlink_metadata(path) {
            if !m.file_type().is_socket() {
                return Err(io::Error::new(ErrorKind::AlreadyExists, "the path exists and is not a socket"));
            }
            std::fs::remove_file(path)?;
        }
        if let Some(parent) = std::path::Path::new(path).parent() {
            sys::mkdirp(parent)?;
        }
    }
    #[cfg(windows)]
    let listener = LocalListener::bind_daemon(path, log_pipe_drop);
    #[cfg(unix)]
    let listener = LocalListener::bind(path);
    let l = listener.map_err(|e| if e.kind() == ErrorKind::AddrInUse { io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning") } else { e })?;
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
    #[cfg(windows)]
    let l = crate::win::net::listen_tcp(&SocketAddr::new(ip, port), LISTEN_BACKLOG)?;
    // std sets SO_REUSEADDR on Unix
    #[cfg(unix)]
    let l = TcpListener::bind(SocketAddr::new(ip, port))?;
    #[cfg(unix)]
    set_backlog(l.as_raw_fd())?;
    l.set_nonblocking(true)?;
    Ok(l)
}

/// listen(2) again on a listening socket: Linux and macOS take the new
/// queue length.
#[cfg(unix)]
fn set_backlog(fd: RawFd) -> io::Result<()> {
    // SAFETY: fd is a valid listening socket owned by the caller.
    if unsafe { libc::listen(fd, LISTEN_BACKLOG) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The user id and (when available) PID at the other end of a Unix socket connection.
#[cfg(unix)]
fn peer_credentials(fd: RawFd) -> (Option<u32>, Option<u32>) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: fd is a socket we own; cred and len are valid out pointers.
        let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
        ((r == 0).then_some(cred.uid), (r == 0 && cred.pid > 0).then_some(cred.pid as u32))
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let (mut uid, mut gid) = (u32::MAX, u32::MAX);
        // SAFETY: fd is a socket we own; uid and gid are valid out pointers.
        let r = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        #[cfg(target_os = "macos")]
        let pid = {
            let mut pid: libc::pid_t = 0;
            let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
            // SAFETY: fd is our local socket; valid out-pointers.
            let rc = unsafe { libc::getsockopt(fd, libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&mut pid as *mut libc::pid_t).cast(), &mut len) };
            (rc == 0 && pid > 0).then_some(pid as u32)
        };
        #[cfg(not(target_os = "macos"))]
        let pid = None;
        ((r == 0).then_some(uid), pid)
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
        let tcp = matches!(self.listeners[li], Listener::Tcp(_));
        // A continuous stream of pipe opens must not starve the sampling loop.
        let limit = if cfg!(windows) && !tcp { MAX_CLIENTS } else { usize::MAX };
        for _ in 0..limit {
            let Ok((s, peer)) = self.listeners[li].accept() else { return };
            #[cfg(unix)]
            let pid = if !tcp {
                let (uid, pid) = peer_credentials(s.as_raw_fd());
                if !local_uid_allowed(uid) {
                    if !self.refused_local {
                        self.refused_local = true;
                        elog!("refusing local connections from other users (uid {}); further refusals are not logged", uid.map_or(-1, |u| u as i64));
                    }
                    continue;
                }
                pid
            } else {
                None
            };
            #[cfg(windows)]
            let pid = match &s {
                proto::Stream::Local(pipe) => pipe.client_pid(),
                _ => None,
            };
            if tcp && !self.adopt_tokens() || s.set_nonblocking(true).is_err() {
                continue;
            }
            let mut c = Client::new(s, tcp, sys::mono_ns());
            c.peer = peer;
            c.pid = pid;
            self.admit(c);
        }
    }

    fn admit(&mut self, mut c: Client) {
        if make_room(&mut self.clients, &c, self.mode).is_ok() {
            self.clients.push(c);
            return;
        }
        self.full_count = self.full_count.saturating_add(1);
        let now = c.born_ns;
        if now >= self.next_full_log {
            self.next_full_log = now.saturating_add(60_000_000_000);
            let transport = if c.tcp { "TCP" } else { "local" };
            elog!("{transport} connection refused (Full): {}; suppressing further refusals for one minute", self.client_counts());
        }
        if c.session().local && self.diagnostic.is_none() {
            self.diagnostic = Some(c);
            return;
        }
        proto::frame(&mut c.out, resp::ERR, proto::err::FULL.as_bytes());
        self.finish_refusal(c, now);
    }

    /// Never enter the regular request dispatcher or displace a subscriber.
    /// The deadline runs from accept, including time spent waiting for INFO.
    pub(super) fn serve_diagnostic(&mut self, revents: i16, now: u64) {
        use crate::sys::{POLLERR, POLLHUP, POLLIN, POLLNVAL};
        let Some(mut c) = self.diagnostic.take() else { return };
        if now.saturating_sub(c.born_ns) >= DIAGNOSTIC_NS || revents & (POLLERR | POLLNVAL) != 0 {
            return;
        }
        if revents & (POLLIN | POLLHUP) != 0 {
            c.read_input(&mut self.read_buf);
            while let Some(size) = c.next_frame() {
                let frame = &c.unanswered()[4..size];
                if c.gate == Gate::Hello && frame[0] == auth::req::HELLO && frame[1..] == proto::VERSION.to_le_bytes() {
                    c.open();
                    c.in_pos += size;
                    auth::challenge_frame(&mut c.out, Mode::Off, None);
                    continue;
                }
                if c.gate == Gate::Open && frame == [proto::req::INFO] {
                    self.info_frame(c.session(), true, &mut c.out);
                    c.in_pos += size;
                    // A pipelined subscribe must see Full, not silent EOF.
                    if c.unanswered().is_empty() {
                        self.finish_refusal(c, now);
                        return;
                    }
                }
                proto::frame(&mut c.out, resp::ERR, proto::err::FULL.as_bytes());
                self.finish_refusal(c, now);
                return;
            }
        }
        if !c.dead && !c.eof {
            c.flush();
            if !c.dead {
                self.diagnostic = Some(c);
            }
        }
    }

    fn finish_refusal(&mut self, mut c: Client, now: u64) {
        c.close(now);
        c.flush();
        // Closing a socket with an unread hello can reset it, losing Full.
        // Beyond this small extra budget the write is best effort only.
        if !c.dead && self.refusals.len() < MAX_REFUSALS {
            self.refusals.push(c);
        }
    }

    pub(super) fn drain_refusals(&mut self, polled: &[sys::PollFd], now: u64) {
        use crate::sys::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT};
        for (c, p) in self.refusals.iter_mut().zip(polled) {
            if now >= c.close_at_ns || p.revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
                c.dead = true;
                continue;
            }
            if p.revents & POLLOUT != 0 {
                c.flush();
            }
            if p.revents & POLLIN != 0 {
                // Closing: discard only, never parse or answer a request.
                c.read_input(&mut self.read_buf);
            }
        }
        self.refusals.retain(|c| !c.dead);
    }

    /// Local diagnostics only. Count the caller, not the refusal queue.
    pub(super) fn client_counts(&self) -> String {
        use std::fmt::Write;
        let mut holders = std::collections::BTreeMap::new();
        let (mut total, mut subscribed, mut stalled) = (0, 0, 0);
        for c in self.clients.iter().filter(|c| !c.dead) {
            total += 1;
            subscribed += usize::from(c.subscribed);
            stalled += usize::from(c.stalled_since.is_some());
            if let Some(pid) = c.pid {
                *holders.entry(pid).or_insert(0) += 1;
            }
        }
        let mut top: Vec<_> = holders.into_iter().collect();
        top.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
        let mut summary = format!("{total}/{MAX_CLIENTS} clients, {subscribed} subscribed, {stalled} backed up, {} refused", self.full_count);
        for (pid, count) in top.into_iter().take(3) {
            let _ = write!(summary, ", {count} from pid {pid}");
        }
        summary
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

    /// When to poll again for the requests held back, in ms from `now`
    /// (None: no client has any).
    pub(super) fn held_ms(&self, now: u64) -> Option<i32> {
        let next = self.clients.iter().filter(|c| c.held_ns != 0 && !c.dead).map(|c| c.held_ns).min()?;
        Some(if next <= now { 0 } else { ((next - now) / 1_000_000 + 1).min(1000) as i32 })
    }

    /// One round of the loop: what each client sent or can take now (`polled`,
    /// in the order of `clients`) and the requests held back, until the
    /// next sample is due at `tick_ns`. Whoever did not get its turn by then
    /// is first in the next round.
    pub(super) fn serve_clients(&mut self, polled: &[sys::PollFd], tick_ns: u64) {
        use crate::sys::{POLLERR, POLLHUP, POLLIN, POLLOUT};
        let n = polled.len();
        let from = self.turn_from;
        let mut served = false;
        for i in (0..n).map(|k| (from + k) % n) {
            let re = polled[i].revents;
            let now = sys::mono_ns();
            let c = &mut self.clients[i];
            let held = c.held_ns != 0;
            if re == 0 && !(held && c.held_ns <= now) {
                continue;
            }
            if served && now >= tick_ns {
                self.turn_from = i;
                break;
            }
            served = true;
            // gone with its handshake held back
            if held && c.gate != Gate::Open && re & (POLLHUP | POLLERR) != 0 {
                c.dead = true;
                continue;
            }
            self.turn_ends_ns = now.saturating_add(TURN_NS).min(tick_ns);
            if held || re & (POLLIN | POLLHUP | POLLERR) != 0 {
                self.read_client(i);
            }
            if !self.clients[i].dead && re & POLLOUT != 0 {
                self.clients[i].flush();
                // requests held back by the output cap
                if self.clients[i].held_ns == 0 {
                    self.answer(i);
                }
            }
            // the peer is gone while output is held back: nothing to read
            if re & (POLLHUP | POLLERR) != 0 && self.clients[i].output_blocked() {
                self.clients[i].dead = true;
            }
        }
        self.turn_ends_ns = u64::MAX;
        self.clients.retain(|c| !c.dead);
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
            // requests held back: answer those before reading more
            if self.clients[i].held_ns != 0 {
                self.answer(i);
                break;
            }
            let before = self.clients[i].unanswered().len();
            self.clients[i].read_input(&mut rbuf);
            self.answer(i);
            // stop when its turn is over, the socket had nothing new or
            // output is over the cap
            if self.clients[i].held_ns != 0 || self.clients[i].unanswered().len() == before || self.clients[i].output_blocked() {
                break;
            }
        }
        self.read_buf = rbuf;
    }

    /// Answer buffered requests while the client's unread output allows,
    /// until its turn ends (`turn_ends_ns`; one is always answered). A key
    /// exchange past its source's `auth::ATTEMPTS_PER_SEC` waits: refusing
    /// it would turn a client with the right key away.
    pub(super) fn answer(&mut self, i: usize) {
        self.clients[i].held_ns = 0;
        let mut first = true;
        while let Some(size) = self.clients[i].next_frame() {
            let now = sys::mono_ns();
            if !first && now >= self.turn_ends_ns {
                self.clients[i].held_ns = now;
                break;
            }
            first = false;
            #[cfg(feature = "net")]
            {
                let c = &mut self.clients[i];
                if matches!(c.gate, Gate::Challenged(_))
                    && c.unanswered()[4] == auth::req::KEY_EXCHANGE
                    && let Some(ip) = c.peer
                    && let Err(until) = self.limiter.attempt(ip, now)
                {
                    c.held_ns = until;
                    break;
                }
            }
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
    matches!(ty, req::QUERY | req::NAMES | req::PROCS | req::SENSORS | req::LISTENING | req::STORAGE)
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
        assert_eq!(peer_credentials(a.as_raw_fd()).0, Some(me));
        assert_eq!(peer_credentials(b.as_raw_fd()).0, Some(me));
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
        assert!(!d.clients[0].read_only_pipe);
        assert!(d.clients[0].session().local);
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        assert_eq!(d.clients[0].pid, Some(std::process::id()));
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
        // (an 18-core Snapdragon running the whole suite did)
        #[cfg(unix)]
        let cpu = || {
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: ts is a valid out-pointer for the call
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
            std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
        };
        #[cfg(windows)]
        let cpu = || std::time::Duration::from_nanos(crate::win::thread_cpu_ns());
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

    #[test]
    fn reader_backpressure_pauses_requests_but_keeps_a_large_answer() {
        let (_peer, stream) = pair_stream();
        let mut c = Client::new(stream, false, 0);
        c.open();
        proto::empty_frame(&mut c.inbuf, proto::req::INFO);
        c.out.resize(2 << 20, 0);
        assert_eq!(c.next_frame(), Some(5));
        c.read_only_pipe = true;
        assert_eq!(c.next_frame(), None);
        c.out.resize(proto::MAX_FRAME as usize + 4, 0);
        c.after_flush();
        assert!(!c.dead);
        assert_eq!(c.next_frame(), None);
        c.out_pos = c.out.len() - (1 << 20);
        assert_eq!(c.next_frame(), Some(5));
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

    #[test]
    fn subscribed_stall_counts_only_awake_time_without_output_progress() {
        for tcp in [false, true] {
            let (_peer, stream) = pair_stream();
            let mut clients = [Client::new(stream, tcp, 0)];
            clients[0].open();
            clients[0].subscribed = true;
            sweep_at(&mut clients, IDLE_NS, IDLE_NS);
            assert!(!clients[0].dead);
            clients[0].out.push(1);
            sweep_at(&mut clients, IDLE_NS, IDLE_NS);
            // A sleep does not use up the deadline.
            sweep_at(&mut clients, 100 * IDLE_NS, 2 * IDLE_NS - 1);
            assert!(!clients[0].dead);
            clients[0].flush();
            assert_eq!(clients[0].pending(), 0);
            clients[0].out.push(2);
            sweep_at(&mut clients, 101 * IDLE_NS, 3 * IDLE_NS);
            assert!(!clients[0].dead);
            // The daemon paused before seeing POLLOUT; the peer is ready.
            sweep_at(&mut clients, 102 * IDLE_NS, 4 * IDLE_NS);
            assert!(!clients[0].dead);
            assert_eq!(clients[0].pending(), 0);
            assert!(clients[0].stalled_since.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn no_output_progress_expires_even_a_subscriber_sending_requests() {
        let (_peer, stream) = pair_stream();
        stream.set_nonblocking(true).unwrap();
        let mut clients = [Client::new(stream, false, 0)];
        clients[0].open();
        clients[0].subscribed = true;
        clients[0].out.resize(4 << 20, 0);
        clients[0].flush();
        assert!(clients[0].pending() > 0);
        sweep_at(&mut clients, 0, 0);
        clients[0].active_ns = IDLE_NS;
        sweep_at(&mut clients, IDLE_NS, IDLE_NS);
        assert!(clients[0].dead);
    }

    #[test]
    fn full_refusals_are_bounded_drain_only_and_never_take_slots() {
        let (_root, cfg) = test_cfg("dfull");
        let mut d = test_daemon(&cfg);
        let mut peers = Vec::new();
        for _ in 0..MAX_CLIENTS {
            peers.push(attach(&mut d));
            let c = d.clients.last_mut().unwrap();
            c.subscribed = true;
            c.pid = Some(42);
        }
        let mut refused = Vec::new();
        for i in 0..64 {
            let (mut a, b) = pair_stream();
            b.set_nonblocking(true).unwrap();
            a.write_all(b"\x05\0\0\0a\x04\0\0\0\x01\0\0\0s").unwrap();
            let mut incoming = Client::new(b, i % 2 == 0, i);
            incoming.read_only_pipe = !incoming.tcp;
            d.admit(incoming);
            assert!(d.diagnostic.is_none());
            if i < MAX_REFUSALS as u64 {
                a.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
                let mut reply = Vec::new();
                a.read_to_end(&mut reply).unwrap();
                assert_eq!(reply, b"\x05\0\0\0EFull");
                refused.push(a);
            }
        }
        assert_eq!(d.clients.len(), MAX_CLIENTS);
        assert_eq!(d.refusals.len(), MAX_REFUSALS);
        assert_eq!(d.full_count, 64);
        assert_eq!(d.next_full_log, 60_000_000_000);
        assert!(d.client_counts().contains("64 from pid 42"));
        let ready = || vec![sys::PollFd { fd: 0, events: 0, revents: sys::POLLIN }; MAX_REFUSALS];
        d.drain_refusals(&ready(), 100);
        assert!(d.refusals.iter().all(|c| !c.subscribed && c.inbuf.is_empty()));
        drop(refused.pop());
        d.drain_refusals(&ready(), 200);
        assert!(d.refusals.len() < MAX_REFUSALS);
        d.drain_refusals(&ready(), LINGER_NS + 100);
        assert!(d.refusals.is_empty());
    }

    #[test]
    fn half_closing_a_refusal_does_not_hang_up_the_unread_hello() {
        let (_root, cfg) = test_cfg("dlinger");
        let mut d = test_daemon(&cfg);
        let (mut peer, stream) = pair_stream();
        stream.set_nonblocking(true).unwrap();
        let mut c = Client::new(stream, false, 0);
        proto::frame(&mut c.out, resp::ERR, b"Full");
        let mut polled = [sys::pollfd(c.stream.as_raw_fd(), sys::POLLIN)];
        d.finish_refusal(c, 0);
        peer.write_all(b"\x05\0\0\0a\x04\0\0\0").unwrap();
        assert_eq!(sys::poll(&mut polled, 2000), 1);
        assert_ne!(polled[0].revents & sys::POLLIN, 0);
        assert_eq!(polled[0].revents & (sys::POLLHUP | sys::POLLERR), 0);
        d.drain_refusals(&polled, 1);
        assert_eq!(d.refusals.len(), 1);
        peer.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        let mut frame = Vec::new();
        peer.read_to_end(&mut frame).unwrap();
        assert_eq!(frame, b"\x05\0\0\0EFull");
    }

    #[test]
    fn diagnostic_deadline_and_pipelined_subscribe() {
        let (_root, cfg) = test_cfg("ddiagnostic");
        let mut d = test_daemon(&cfg);
        let (mut a, b) = pair_stream();
        b.set_nonblocking(true).unwrap();
        d.diagnostic = Some(Client::new(b, false, 0));
        a.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        d.serve_diagnostic(0, DIAGNOSTIC_NS);
        assert!(d.diagnostic.is_none());
        assert_eq!(a.read(&mut [0]).unwrap(), 0);

        let (mut a, b) = pair_stream();
        b.set_nonblocking(true).unwrap();
        let mut c = Client::new(b, false, 0);
        proto::auth::hello_frame(&mut c.inbuf);
        proto::empty_frame(&mut c.inbuf, proto::req::INFO);
        proto::empty_frame(&mut c.inbuf, proto::req::SUBSCRIBE);
        d.diagnostic = Some(c);
        d.serve_diagnostic(sys::POLLIN, 1);
        assert!(d.diagnostic.is_none() && d.clients.is_empty());
        a.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        let mut reply = Vec::new();
        a.read_to_end(&mut reply).unwrap();
        for ty in [proto::auth::resp::CHALLENGE, resp::INFO, resp::ERR] {
            let n = proto::frame_size(&reply, proto::MAX_FRAME as usize).unwrap().unwrap();
            assert_eq!(reply[4], ty);
            if ty == resp::ERR {
                assert_eq!(&reply[5..n], b"Full");
            }
            reply.drain(..n);
        }
        assert!(reply.is_empty());
    }

    #[test]
    fn only_trusted_local_info_reports_client_holders() {
        let (_root, cfg) = test_cfg("dholders");
        let mut d = test_daemon(&cfg);
        let _peer = attach(&mut d);
        d.clients[0].pid = Some(42);
        for (tcp, reader) in [(false, false), (false, true), (true, false)] {
            d.clients[0].tcp = tcp;
            d.clients[0].read_only_pipe = reader;
            let mut out = Vec::new();
            d.handle(0, proto::req::INFO, &[], &mut out).unwrap();
            let info = String::from_utf8_lossy(&out[5..]);
            assert_eq!(info.contains("clients=1/64"), !tcp && !reader);
            assert_eq!(info.contains("1 from pid 42"), !tcp && !reader);
        }
    }

    /// Regression: 64 idle connections locked every other client out.
    #[test]
    fn idle_clients_are_closed_after_30s_and_evicted_when_all_slots_are_taken() {
        let mut clients: Vec<Client> = Vec::new();
        let mut peers = Vec::new();
        for i in 0..MAX_CLIENTS {
            let (a, b) = pair_stream();
            peers.push(a);
            add_client(&mut clients, b, false, None, 1000 + i as u64).unwrap();
            clients.last_mut().unwrap().open();
        }
        // the TUI keeps its subscription however long it is quiet
        clients[0].subscribed = true;
        let sub_fd = clients[0].stream.as_raw_fd();
        let oldest_idle_fd = clients[1].stream.as_raw_fd();
        let (a, b) = pair_stream();
        peers.push(a);
        add_client(&mut clients, b, false, None, 5000).unwrap();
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
        assert_eq!(add_client(&mut clients, b, false, None, 6000), Err("Full"));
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
            add_client(&mut clients, b, false, None, 0).unwrap();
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

    /// The network cannot take the local clients' slots, nor one source or
    /// one token everybody's; a local client always gets in while a TCP one
    /// can make room.
    #[test]
    fn tcp_clients_are_bounded_and_local_ones_get_in() {
        let mut clients: Vec<Client> = Vec::new();
        let mut peers = Vec::new();
        let mut now = 1000;
        let mut add = |clients: &mut Vec<Client>, ip: Option<[u8; 4]>, sub: bool| {
            let (a, b) = pair_stream();
            peers.push(a);
            now += 1;
            add_peer(clients, b, ip.is_some(), ip.map(Into::into), Mode::Off, now)?;
            let c = clients.last_mut().unwrap();
            c.open();
            c.subscribed = sub;
            Ok::<u64, &'static str>(now)
        };
        let tcp = |c: &[Client]| c.iter().filter(|c| c.tcp).count();
        // one source: subscribers up to its cap, then no more
        for _ in 0..MAX_PER_SOURCE - 1 {
            add(&mut clients, Some([100, 64, 0, 1]), true).unwrap();
        }
        let idle = add(&mut clients, Some([100, 64, 0, 1]), false).unwrap();
        add(&mut clients, Some([100, 64, 0, 1]), true).unwrap();
        assert!(clients.iter().all(|c| c.born_ns != idle), "its own idle connection made room");
        assert_eq!(add(&mut clients, Some([100, 64, 0, 1]), true), Err("Full"));
        // others fill what TCP may take
        for k in 0..TCP_SLOTS - MAX_PER_SOURCE {
            add(&mut clients, Some([100, 64, 1, k as u8]), true).unwrap();
        }
        assert_eq!((tcp(&clients), add(&mut clients, Some([100, 64, 2, 1]), true)), (TCP_SLOTS, Err("Full")));
        // the local slots are still there; past them a TCP subscriber goes
        for _ in 0..MAX_CLIENTS - TCP_SLOTS {
            add(&mut clients, None, true).unwrap();
        }
        assert_eq!((clients.len(), tcp(&clients)), (MAX_CLIENTS, TCP_SLOTS));
        add(&mut clients, None, true).unwrap();
        assert_eq!((clients.len(), tcp(&clients)), (MAX_CLIENTS, TCP_SLOTS - 1));
        assert!(clients.iter().all(|c| c.born_ns != 1001), "the oldest TCP subscriber");
        // a TCP newcomer never displaces a local client within its slots
        clients.iter_mut().filter(|c| !c.tcp).for_each(|c| c.subscribed = false);
        clients.retain(|c| c.tcp || c.born_ns % 2 == 0);
        let local = clients.len() - tcp(&clients);
        add(&mut clients, Some([100, 64, 2, 1]), true).unwrap();
        assert_eq!(add(&mut clients, Some([100, 64, 2, 2]), true), Err("Full"));
        assert_eq!(clients.len() - tcp(&clients), local);
    }

    /// One token holds `MAX_PER_TOKEN` connections: the next takes the place
    /// of its longest idle one, or of its oldest subscriber.
    #[cfg(feature = "net")]
    #[test]
    fn a_token_replaces_its_own_oldest_connection() {
        let mut clients: Vec<Client> = Vec::new();
        let mut peers = Vec::new();
        for k in 0..=MAX_PER_TOKEN + 1 {
            let (a, b) = pair_stream();
            peers.push(a);
            let mut c = Client::new(b, true, k as u64);
            c.user = if k == 0 { "phone" } else { "laptop" }.into();
            c.subscribed = k != 3;
            clients.push(c);
        }
        let last = clients.len() - 1;
        make_token_room(&mut clients, last);
        let dead = |c: &[Client]| c.iter().enumerate().filter(|(_, c)| c.dead).map(|(i, _)| i).collect::<Vec<_>>();
        assert_eq!(dead(&clients), [3], "the idle one first");
        make_token_room(&mut clients, last);
        assert_eq!(dead(&clients), [3], "within the cap again");
        clients[3].dead = false;
        clients[3].subscribed = true;
        make_token_room(&mut clients, last);
        assert_eq!(dead(&clients), [1], "then its oldest; never another token's");
    }

    /// Regression: requests sent back to back were all answered in one turn,
    /// however long that took, and a list of sockets takes tens of
    /// milliseconds: the samples due meanwhile were lost. A turn ends, the
    /// rest waits, every request is answered in the end, and the sockets are
    /// read once a second.
    #[test]
    fn pipelined_slow_requests_end_their_turn() {
        let (_root, cfg) = test_cfg("dslow");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        c.set_nonblocking(true).unwrap();
        let n = 40;
        let mut reqs = Vec::new();
        for _ in 0..n {
            proto::listening::request_frame(&mut reqs, &[] as &[&str]);
        }
        c.write_all(&reqs).unwrap();
        // the sample is due already: one request a round
        let polled = |re| [sys::PollFd { fd: 0, events: 0, revents: re }];
        d.serve_clients(&polled(sys::POLLIN), sys::mono_ns());
        assert!(d.clients[0].held_ns != 0, "the rest waits");
        assert_eq!(d.held_ms(sys::mono_ns()), Some(0), "and is served without new input");
        let (mut got, mut answers, mut rounds) = (Vec::new(), 0, 1);
        let mut buf = vec![0u8; 1 << 16];
        let t0 = std::time::Instant::now();
        while answers < n {
            while let Ok(k) = c.read(&mut buf) {
                got.extend_from_slice(&buf[..k]);
            }
            while let Ok(Some(size)) = proto::frame_size(&got, proto::MAX_FRAME as usize) {
                assert_eq!(got[4], resp::LISTENING);
                got.drain(..size);
                answers += 1;
            }
            assert!(answers <= rounds, "{answers} answers in {rounds} rounds");
            d.serve_clients(&polled(sys::POLLOUT), sys::mono_ns());
            rounds += 1;
            assert!(t0.elapsed().as_secs() < 60, "{answers} answers");
        }
        assert_eq!(d.clients[0].held_ns, 0);
        assert!(d.listening.reads <= t0.elapsed().as_secs() + 2, "{} looks at the sockets", d.listening.reads);
    }

    /// A client that uses up the time until the sample does not keep the
    /// next one from its turn.
    #[test]
    fn a_client_left_out_of_a_round_is_first_in_the_next() {
        let (_root, cfg) = test_cfg("dfair");
        let mut d = test_daemon(&cfg);
        let mut peers = [attach(&mut d), attach(&mut d), attach(&mut d)];
        let mut reqs = Vec::new();
        for _ in 0..10 {
            proto::empty_frame(&mut reqs, proto::req::INFO);
        }
        for c in &mut peers {
            c.write_all(&reqs).unwrap();
        }
        let polled = [0, 1, 2].map(|_| sys::PollFd { fd: 0, events: 0, revents: sys::POLLIN });
        let left = |d: &Daemon| d.clients.iter().map(|c| c.held_ns != 0).collect::<Vec<_>>();
        d.serve_clients(&polled, 1);
        assert_eq!(left(&d), [true, false, false]);
        d.serve_clients(&polled, 1);
        assert_eq!(left(&d), [true, true, false]);
        d.serve_clients(&polled, 1);
        assert_eq!(left(&d), [true, true, true]);
    }

    /// The daemon removes a stale socket, never another file.
    #[test]
    #[cfg(unix)]
    fn listen_local_replaces_only_a_socket() {
        let root = crate::store::TmpDir::new("dsockfile");
        let _ = std::fs::create_dir_all(&root.0);
        let path = root.0.join("s");
        std::fs::write(&path, "precious").unwrap();
        assert!(listen_local(path.to_str().unwrap()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "precious");
        std::fs::remove_file(&path).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists(), "a stale socket");
        listen_local(path.to_str().unwrap()).unwrap();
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
        add_client(&mut clients, b, false, None, 0).unwrap();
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
        cl.stalled_since = Some(1);
        cl.flush();
        assert!(cl.stalled_since.is_none(), "a sealed write is output progress");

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
