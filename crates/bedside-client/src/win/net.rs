//! WSAPoll, and loopback socket pairs (Windows has no socketpair). The
//! local connection to the daemon is a named pipe (`super::pipe`), bridged
//! to a socket so event loops wait on sockets only.
use super::ffi::*;
use std::io;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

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
}
