//! The byte streams under a [`Conn`](crate::Conn): the daemon's local
//! socket (Unix) or named pipe (Windows), and TCP; and waiting for them to
//! turn readable.
//!
//! On Unix the local connection is a Unix socket ([`LocalStream`] is
//! `std::os::unix::net::UnixStream`) and [`poll`] is poll(2). On Windows it
//! is a named pipe, `\\.\pipe\bedside-<user SID>`, that only this user can
//! open; it is bridged to a loopback socket so that [`poll`] (WSAPoll)
//! waits on sockets only, and a client checks that the pipe belongs to its
//! own user (or to Administrators or SYSTEM) before it sends anything.
//! [`LocalListener`] is the daemon's end, for servers and tests.
use bedside_proto::{PORT_DEFAULT, split_host_port};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

#[cfg(unix)]
pub use libc::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT};
#[cfg(unix)]
pub use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
pub use std::os::unix::net::{UnixListener as LocalListener, UnixStream as LocalStream};
/// One entry for [`poll`]: a descriptor, the events to wait for, the
/// events that happened.
#[cfg(unix)]
pub type PollFd = libc::pollfd;

#[cfg(windows)]
pub use crate::win::net::{AsRawFd, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, PollFd, RawFd, tcp_pair};
#[cfg(windows)]
pub use crate::win::pipe::{LocalListener, LocalStream, default_name, pipe_name};

/// A pollfd waiting for `events` on `fd` (a negative fd is skipped).
pub fn pollfd(fd: RawFd, events: i16) -> PollFd {
    PollFd { fd, events, revents: 0 }
}

/// poll(2) / WSAPoll over `fds`; the number ready, or < 0 on error.
pub fn poll(fds: &mut [PollFd], timeout_ms: i32) -> i32 {
    #[cfg(unix)]
    // SAFETY: fds is a valid, initialized pollfd slice.
    return unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    #[cfg(windows)]
    return crate::win::net::poll(fds, timeout_ms);
}

/// Wait until `fd` is readable or `timeout_ms` passes (-1 = forever).
/// Returns Ok(false) on timeout.
pub fn wait_readable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = [pollfd(fd, POLLIN)];
    let r = poll(&mut pfd, timeout_ms);
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(r > 0)
}

/// True when `addr` names a Unix socket path rather than `host[:port]`:
/// absolute or ./relative, and on Windows a drive or UNC path too.
pub fn is_socket_path(addr: &str) -> bool {
    let b = addr.as_bytes();
    addr.starts_with('/')
        || addr.starts_with('.')
        || (cfg!(windows) && (addr.starts_with('\\') || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))))
}

/// A connected local or TCP stream.
pub enum Stream {
    /// the daemon's local socket or pipe: no token needed
    Local(LocalStream),
    /// TCP: the daemon may require a token ([`crate::auth`])
    Tcp(TcpStream),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Local(s) => s.read(buf),
            Stream::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Local(s) => s.write(buf),
            Stream::Tcp(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsRawFd for Stream {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Stream::Local(s) => s.as_raw_fd(),
            Stream::Tcp(s) => s.as_raw_fd(),
        }
    }
}

impl Stream {
    /// Half-close: no more output (the peer reads EOF after what was sent).
    pub fn shutdown_write(&self) -> io::Result<()> {
        match self {
            Stream::Local(s) => s.shutdown(std::net::Shutdown::Write),
            Stream::Tcp(s) => s.shutdown(std::net::Shutdown::Write),
        }
    }

    /// Switch non-blocking mode on or off.
    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        match self {
            Stream::Local(s) => s.set_nonblocking(nb),
            Stream::Tcp(s) => s.set_nonblocking(nb),
        }
    }

    /// A second handle on the same connection (for a reader and a writer).
    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(match self {
            Stream::Local(s) => Stream::Local(s.try_clone()?),
            Stream::Tcp(s) => Stream::Tcp(s.try_clone()?),
        })
    }
}

/// Connect to `unix:PATH` (any path), `/path`, `./path` (the local socket; on
/// Windows also a pipe name or a drive path) or `host[:port]` (TCP, default
/// port 7777; needs the `remote` feature). TCP connects time out after 3 s
/// per address.
pub fn connect(addr: &str) -> io::Result<Stream> {
    // `unix:` names the local transport whatever the path looks like
    let (path, local) = match addr.strip_prefix("unix:") {
        Some(p) => (p, true),
        None => (addr, false),
    };
    if local || is_socket_path(path) {
        return LocalStream::connect(path).map(Stream::Local);
    }
    if !cfg!(feature = "remote") {
        return Err(io::Error::new(io::ErrorKind::Unsupported, crate::NO_NET));
    }
    let (host, port) = split_host_port(addr, PORT_DEFAULT);
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
    for sa in (host.as_str(), port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&sa, Duration::from_secs(3)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(Stream::Tcp(s));
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(all(test, unix))]
mod tests {
    /// `unix:` selects the local socket even for a bare relative path.
    #[test]
    fn unix_prefix_is_local() {
        let e = super::connect("unix:no-such-bedside-socket").err().unwrap();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
    }
}
