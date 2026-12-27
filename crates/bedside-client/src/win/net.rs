//! WSAPoll, and loopback socket pairs (Windows has no socketpair). The
//! local connection to the daemon is a named pipe (`super::pipe`), bridged
//! to a socket so event loops wait on sockets only.
use super::ffi::*;
use std::io::{self, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// A socket as the poll loops see it; -1 is "none" (WSAPoll skips it).
pub type RawFd = isize;

/// The socket under a stream or listener, for [`crate::transport::poll`].
pub trait AsRawFd {
    /// The socket.
    fn as_raw_fd(&self) -> RawFd;
}

impl AsRawFd for TcpStream {
    fn as_raw_fd(&self) -> RawFd {
        self.as_raw_socket() as RawFd
    }
}

impl AsRawFd for std::net::TcpListener {
    fn as_raw_fd(&self) -> RawFd {
        self.as_raw_socket() as RawFd
    }
}

/// One entry for [`crate::transport::poll`]: a socket, the events to wait
/// for, the events that happened.
pub use super::ffi::PollFd;
/// readable (POLLRDNORM | POLLRDBAND)
pub const POLLIN: i16 = 0x0100 | 0x0200;
/// writable
pub const POLLOUT: i16 = 0x0010;
/// an error
pub const POLLERR: i16 = 0x0001;
/// hung up
pub const POLLHUP: i16 = 0x0002;
/// not a socket
pub const POLLNVAL: i16 = 0x0004;

/// WSAPoll; entries with a negative fd are skipped. Sleeps for the timeout
/// when there is nothing to wait on (WSAPoll would fail at once).
pub fn poll(fds: &mut [PollFd], timeout_ms: i32) -> i32 {
    startup();
    if fds.iter().all(|p| p.fd < 0) {
        for p in fds.iter_mut() {
            p.revents = 0;
        }
        if timeout_ms < 0 {
            return -1;
        }
        if timeout_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms as u64));
        }
        return 0;
    }
    // SAFETY: fds is a valid, initialized slice.
    unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as u32, timeout_ms) }
}

fn startup() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut data = [0u64; 64];
        // SAFETY: data is 8-byte aligned and larger than WSADATA.
        unsafe { WSAStartup(0x0202, data.as_mut_ptr().cast()) };
    });
}

/// A connected pair of loopback TCP sockets, as socketpair() would give:
/// the listener lives only until its own connection is accepted, and a
/// connection from anyone else meanwhile is dropped.
pub fn tcp_pair() -> io::Result<(TcpStream, TcpStream)> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let a = TcpStream::connect(l.local_addr()?)?;
    let me = a.local_addr()?;
    loop {
        let (b, peer) = l.accept()?;
        if peer == me {
            a.set_nodelay(true)?;
            b.set_nodelay(true)?;
            return Ok((a, b));
        }
    }
}

/// Result of waiting for a socket to become readable with a [`CancelWake`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitReady {
    /// The socket is readable (or closed/errored; the caller should `read`).
    Ready,
    /// The timeout expired with nothing ready.
    TimedOut,
    /// Cancelled from another thread via [`CancelWake::cancel`].
    Canceled,
}

/// Thread-safe wakeup signal that unblocks `WSAPoll` when a [`Conn`](crate::Conn)
/// is cancelled from another thread.
///
/// On Winsock, `shutdown(SD_BOTH)` from another thread does not wake a
/// concurrent `WSAPoll` on the same socket until the peer sends or closes.
/// Polling the read half of a loopback socket pair alongside the connection
/// socket wakes `WSAPoll` immediately and level-triggered without modifying
/// the connection socket's blocking mode.
pub(crate) struct CancelWake {
    canceled: AtomicBool,
    /// Read half polled alongside the connection socket in `WSAPoll`.
    /// Never drained, so once `cancel()` writes and closes `tx`, it remains
    /// readable for every subsequent poll.
    rx: TcpStream,
    /// Write half taken once on `cancel()` so repeated calls are idempotent
    /// and the handle is closed promptly.
    tx: Mutex<Option<TcpStream>>,
}

impl CancelWake {
    pub(crate) fn new() -> io::Result<Self> {
        let (rx, tx) = tcp_pair()?;
        tx.set_nonblocking(true)?;
        Ok(Self { canceled: AtomicBool::new(false), rx, tx: Mutex::new(Some(tx)) })
    }

    pub(crate) fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::Acquire)
    }

    pub(crate) fn fd(&self) -> RawFd {
        self.rx.as_raw_fd()
    }

    pub(crate) fn cancel(&self) {
        self.canceled.store(true, Ordering::Release);
        if let Some(mut tx) = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.write(&[1]);
            let _ = tx.shutdown(Shutdown::Write);
        }
    }
}

/// Wait until `fd` is readable, `wake` is cancelled, or `timeout` elapses
/// (`None`: wait indefinitely).
pub(crate) fn wait_readable_with_cancel(fd: RawFd, wake: &CancelWake, timeout: Option<Duration>) -> io::Result<WaitReady> {
    if wake.is_canceled() {
        return Ok(WaitReady::Canceled);
    }
    let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
    let wake_fd = wake.fd();
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let mut pfds = [PollFd { fd, events: POLLIN, revents: 0 }, PollFd { fd: wake_fd, events: POLLIN, revents: 0 }];
        let r = poll(&mut pfds, crate::transport::poll_ms(left));
        if r >= 0 {
            if wake.is_canceled() || pfds[1].revents != 0 {
                return Ok(WaitReady::Canceled);
            }
            return Ok(if r > 0 { WaitReady::Ready } else { WaitReady::TimedOut });
        }
        let e = io::Error::last_os_error();
        if wake.is_canceled() {
            return Ok(WaitReady::Canceled);
        }
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(WaitReady::TimedOut);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::Arc;

    #[test]
    fn pair_and_poll() {
        let (mut a, mut b) = tcp_pair().unwrap();
        a.write_all(b"hi").unwrap();
        let mut p = [PollFd { fd: b.as_raw_fd(), events: POLLIN, revents: 0 }, PollFd { fd: -1, events: POLLIN, revents: 0 }];
        assert_eq!(poll(&mut p, 1000), 1);
        assert!(p[0].revents & POLLIN != 0);
        let mut buf = [0u8; 4];
        assert_eq!(b.read(&mut buf).unwrap(), 2);
        drop(a);
        assert_eq!(b.read(&mut buf).unwrap(), 0);
        // CRT-020: all-negative fd slice zeroes stale revents and returns -1 on infinite timeout
        let mut neg = [PollFd { fd: -1, events: POLLIN, revents: POLLIN | POLLERR }];
        assert_eq!(poll(&mut neg, 0), 0);
        assert_eq!(neg[0].revents, 0);
        neg[0].revents = POLLHUP;
        assert_eq!(poll(&mut neg, -1), -1);
        assert_eq!(neg[0].revents, 0);
    }

    #[test]
    fn cancel_wake_unblocks_infinite_and_finite_waits() {
        // Infinite wait woken promptly from another thread.
        let (_peer, sock) = tcp_pair().unwrap();
        let wake = Arc::new(CancelWake::new().unwrap());
        let wake2 = Arc::clone(&wake);
        let t = std::thread::spawn(move || {
            let t0 = Instant::now();
            let res = wait_readable_with_cancel(sock.as_raw_fd(), &wake2, None).unwrap();
            (res, t0.elapsed())
        });
        std::thread::sleep(Duration::from_millis(50));
        wake.cancel();
        let (res, elapsed) = t.join().unwrap();
        assert_eq!(res, WaitReady::Canceled);
        assert!(elapsed < Duration::from_secs(5), "infinite wait took {elapsed:?}");

        // Finite wait woken promptly from another thread.
        let (_peer, sock) = tcp_pair().unwrap();
        let wake = Arc::new(CancelWake::new().unwrap());
        let wake2 = Arc::clone(&wake);
        let t = std::thread::spawn(move || {
            let t0 = Instant::now();
            let res = wait_readable_with_cancel(sock.as_raw_fd(), &wake2, Some(Duration::from_secs(60))).unwrap();
            (res, t0.elapsed())
        });
        std::thread::sleep(Duration::from_millis(50));
        wake.cancel();
        let (res, elapsed) = t.join().unwrap();
        assert_eq!(res, WaitReady::Canceled);
        assert!(elapsed < Duration::from_secs(5), "finite wait took {elapsed:?}");

        // Already-cancelled wake returns immediately (and repeated cancel is idempotent).
        wake.cancel();
        let (_peer, sock) = tcp_pair().unwrap();
        let t0 = Instant::now();
        assert_eq!(wait_readable_with_cancel(sock.as_raw_fd(), &wake, None).unwrap(), WaitReady::Canceled);
        assert_eq!(wait_readable_with_cancel(sock.as_raw_fd(), &wake, Some(Duration::ZERO)).unwrap(), WaitReady::Canceled);
        assert!(t0.elapsed() < Duration::from_secs(1), "pre-cancelled wait took {:?}", t0.elapsed());

        // Normal timeout and ready paths work when not cancelled.
        let (mut peer, sock) = tcp_pair().unwrap();
        let wake = CancelWake::new().unwrap();
        assert_eq!(wait_readable_with_cancel(sock.as_raw_fd(), &wake, Some(Duration::from_millis(20))).unwrap(), WaitReady::TimedOut);
        peer.write_all(b"x").unwrap();
        assert_eq!(wait_readable_with_cancel(sock.as_raw_fd(), &wake, Some(Duration::from_secs(1))).unwrap(), WaitReady::Ready);
    }
}
