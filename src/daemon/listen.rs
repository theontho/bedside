//! Listeners (Unix socket / named pipe / TCP) and the daemon's accept/serve/flush loops.

use super::Daemon;
use super::conn::*;
use crate::auth::{self, Mode};
use crate::proto::{self, resp};
use crate::sys::LocalListener;
#[cfg(unix)]
use crate::sys::{AsRawFd, RawFd};
use crate::{elog, sys};
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpListener};

#[cfg(windows)]
pub(super) fn log_pipe_drop(reason: &str) {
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
pub(super) fn set_backlog(fd: RawFd) -> io::Result<()> {
    // SAFETY: fd is a valid listening socket owned by the caller.
    if unsafe { libc::listen(fd, LISTEN_BACKLOG) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The user id and (when available) PID at the other end of a Unix socket connection.
#[cfg(unix)]
pub(super) fn peer_credentials(fd: RawFd) -> (Option<u32>, Option<u32>) {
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

    pub(super) fn admit(&mut self, mut c: Client) {
        if let Ok(freed) = make_room(&mut self.clients, &c, self.mode) {
            if freed >= super::OUT_TRIM_MIN_BYTES {
                self.out_freed = 0;
                sys::release_heap();
            } else {
                self.out_freed = self.out_freed.saturating_add(freed);
            }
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

    pub(super) fn finish_refusal(&mut self, mut c: Client, now: u64) {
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

    /// Aggregate unread output across live clients: `(total, tcp, trusted_local)`.
    pub(super) fn pending_totals(&self) -> (usize, usize, usize) {
        let (mut total, mut tcp, mut local) = (0usize, 0usize, 0usize);
        for c in &self.clients {
            if c.dead {
                continue;
            }
            let p = c.pending();
            total += p;
            if c.tcp {
                tcp += p;
            } else if !c.read_only_pipe {
                local += p;
            }
        }
        (total, tcp, local)
    }

    /// Drop dead clients and return large freed output buffers to the OS.
    pub(super) fn retain_clients(&mut self) {
        let mut dropped_bytes = 0usize;
        self.clients.retain_mut(|c| {
            let freed = std::mem::take(&mut c.freed_bytes);
            if c.dead {
                dropped_bytes = dropped_bytes.saturating_add(freed).saturating_add(c.out_capacity());
                false
            } else {
                self.out_freed = self.out_freed.saturating_add(freed);
                true
            }
        });
        if dropped_bytes >= super::OUT_TRIM_MIN_BYTES {
            self.out_freed = 0;
            sys::release_heap();
        } else {
            self.out_freed = self.out_freed.saturating_add(dropped_bytes);
        }
    }

    /// Wake clients paused by the global output budget once headroom returns.
    pub(super) fn resume_out_paused(&mut self) {
        let (total, tcp, local) = self.pending_totals();
        let now = sys::mono_ns();
        for c in &mut self.clients {
            if c.dead || !c.out_paused {
                continue;
            }
            if !global_out_full(c, total, tcp, local) {
                c.out_paused = false;
                c.active_ns = now;
                if !c.unanswered().is_empty() && c.held_ns == 0 {
                    c.held_ns = 1;
                }
            }
        }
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
            // gone with its handshake held back, or socket error while paused
            if (re & (POLLHUP | POLLERR) != 0 && held && c.gate != Gate::Open) || (re & POLLERR != 0 && (c.output_blocked() || c.out_paused)) {
                c.dead = true;
                c.release_buffers();
                continue;
            }
            // Paused by the global output budget: do not kill on POLLHUP alone
            // (macOS/BSD report POLLHUP on half-closed `connect --stdio` sockets
            // whose read half is still open). Flush any pending output so truly
            // disconnected peers fail immediately on EPIPE/ECONNRESET and drop
            // their buffers while half-closed clients stay alive.
            if c.out_paused {
                if c.pending() > 0 && re & (POLLOUT | POLLHUP) != 0 {
                    c.flush();
                }
                if c.dead {
                    c.release_buffers();
                }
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
            if self.clients[i].dead {
                self.clients[i].release_buffers();
            }
        }
        self.turn_ends_ns = u64::MAX;
        self.retain_clients();
        self.resume_out_paused();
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
            if self.clients[i].held_ns != 0 || self.clients[i].out_paused || self.clients[i].unanswered().len() == before || self.clients[i].output_blocked() {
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
        self.clients[i].out_paused = false;
        let mut first = true;
        while let Some(size) = self.clients[i].next_frame() {
            let ty = self.clients[i].unanswered()[4];
            let (mut total_out, mut tcp_out, mut local_out) = self.pending_totals();
            // Send the answers so far before a slow request or before pausing
            // on the global budget: a healthy pipelined client drains here so
            // it keeps moving at full speed, while a stalled peer stays backed
            // up and pauses cleanly.
            if self.clients[i].pending() > 0 && (slow_request(ty) || global_frame_blocked(&self.clients[i], ty, total_out, tcp_out, local_out)) {
                self.clients[i].flush();
                if self.clients[i].dead {
                    break;
                }
                (total_out, tcp_out, local_out) = self.pending_totals();
            }
            if global_frame_blocked(&self.clients[i], ty, total_out, tcp_out, local_out) {
                self.clients[i].out_paused = true;
                break;
            }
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
                    && ty == auth::req::KEY_EXCHANGE
                    && let Some(ip) = c.peer
                    && let Err(until) = self.limiter.attempt(ip, now)
                {
                    c.held_ns = until;
                    break;
                }
            }
            let inbuf = std::mem::take(&mut self.clients[i].inbuf);
            let pos = self.clients[i].in_pos;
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
        if c.eof && c.pending() == 0 && !c.out_paused && c.held_ns == 0 && c.next_frame().is_none() {
            c.dead = true;
        }
    }
}

/// Requests whose answer can take a while to make (reading files, a
/// process scan): the answers before them are sent first.
pub(super) fn slow_request(ty: u8) -> bool {
    use proto::req;
    matches!(ty, req::QUERY | req::NAMES | req::PROCS | req::SENSORS | req::LISTENING | req::STORAGE)
}
