//! Sockets and WSAPoll for the daemon's and the TUI's event loops, and
//! loopback socket pairs (Windows has no socketpair). The local connection
//! to the daemon is a named pipe (crate::win::pipe), bridged to a socket so
//! these loops wait on sockets only.
use super::ffi::*;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::windows::io::{AsRawSocket, FromRawSocket};

/// A socket as the poll loops see it; -1 is "none" (WSAPoll skips it).
pub type RawFd = isize;

pub trait AsRawFd {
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

pub type PollFd = WSAPOLLFD;
pub const POLLIN: i16 = 0x0100 | 0x0200; // POLLRDNORM | POLLRDBAND
pub const POLLOUT: i16 = 0x0010;
pub const POLLERR: i16 = 0x0001;
pub const POLLHUP: i16 = 0x0002;
pub const POLLNVAL: i16 = 0x0004;

/// WSAPoll; entries with a negative fd are skipped. Sleeps for the timeout
/// when there is nothing to wait on (WSAPoll would fail at once).
pub fn poll(fds: &mut [PollFd], timeout_ms: i32) -> i32 {
    startup();
    if fds.iter().all(|p| p.fd < 0) {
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
        let mut data = [0u8; 512];
        // SAFETY: data is larger than WSADATA.
        unsafe { WSAStartup(0x0202, data.as_mut_ptr()) };
    });
}

fn last_err() -> io::Error {
    // SAFETY: no arguments.
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}

fn new_socket(af: i32) -> io::Result<SOCKET> {
    startup();
    // SAFETY: WSASocketW with no protocol info.
    let s = unsafe { WSASocketW(af, SOCK_STREAM, 0, std::ptr::null_mut(), 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT) };
    if s == INVALID_SOCKET { Err(last_err()) } else { Ok(s) }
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

fn set_nonblocking(s: SOCKET, nb: bool) -> io::Result<()> {
    let mut v = nb as u32;
    // SAFETY: FIONBIO takes a u32.
    if unsafe { ioctlsocket(s, FIONBIO, &mut v) } != 0 { Err(last_err()) } else { Ok(()) }
}

/// listen() again with a shorter queue (Windows takes the new length while
/// nothing is queued, as Linux and macOS do).
pub fn set_backlog(fd: RawFd, n: i32) -> io::Result<()> {
    // SAFETY: fd is a listening socket owned by the caller.
    if unsafe { listen(fd as SOCKET, n) } != 0 { Err(last_err()) } else { Ok(()) }
}

/// Start a non-blocking TCP connect: (socket, connected already).
pub fn connect_nonblocking(sa: &SocketAddr) -> io::Result<(TcpStream, bool)> {
    let s = new_socket(if sa.is_ipv4() { AF_INET } else { AF_INET6 })?;
    // SAFETY: s is a fresh socket we own.
    let st = unsafe { TcpStream::from_raw_socket(s as u64) };
    set_nonblocking(s, true)?;
    let r = match sa {
        SocketAddr::V4(a) => {
            let s4 = sockaddr_in { sin_family: AF_INET as u16, sin_port: a.port().to_be(), sin_addr: a.ip().octets(), sin_zero: [0; 8] };
            // SAFETY: s4 is a valid sockaddr_in.
            unsafe { connect(s, (&s4 as *const sockaddr_in).cast(), std::mem::size_of::<sockaddr_in>() as i32) }
        }
        SocketAddr::V6(a) => {
            let s6 = sockaddr_in6 {
                sin6_family: AF_INET6 as u16,
                sin6_port: a.port().to_be(),
                sin6_flowinfo: a.flowinfo(),
                sin6_addr: a.ip().octets(),
                sin6_scope_id: a.scope_id(),
            };
            // SAFETY: s6 is a valid sockaddr_in6.
            unsafe { connect(s, (&s6 as *const sockaddr_in6).cast(), std::mem::size_of::<sockaddr_in6>() as i32) }
        }
    };
    if r == 0 {
        set_nonblocking(s, false)?;
        return Ok((st, true));
    }
    let e = last_err();
    if matches!(e.raw_os_error(), Some(WSAEWOULDBLOCK) | Some(WSAEINPROGRESS)) {
        return Ok((st, false));
    }
    Err(e)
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
    }
}
