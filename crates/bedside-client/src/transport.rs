//! The byte streams under a [`Conn`](crate::Conn): the daemon's local
//! socket (Unix) or named pipe (Windows), TCP, and a child process's
//! standard input and output; and waiting for them to turn readable.
//!
//! On Unix the local connection is a Unix socket ([`LocalStream`] is
//! `std::os::unix::net::UnixStream`) and [`poll`] is poll(2). On Windows it
//! is a named pipe, `\\.\pipe\bedside-<user SID>`, that only this user can
//! open; it is bridged to a loopback socket so that [`poll`] (WSAPoll)
//! waits on sockets only, and a client checks that the pipe belongs to its
//! own user (or to Administrators or SYSTEM) before it sends anything.
//! [`LocalListener`] is the daemon's end, for servers and tests.
use crate::addr::Addr;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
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

pub use crate::addr::is_socket_path;

/// The local socket a daemon started with default settings listens on:
/// `$XDG_RUNTIME_DIR/bedside.sock`, else `bedside/sock` under
/// `$XDG_STATE_HOME`, else `~/.local/state/bedside/sock` (with `/tmp` for
/// `~` when `HOME` is not set, as the daemon does). A daemon started
/// with `--socket`, `--data` or a `data_dir` in its config listens
/// elsewhere: `bedside status` shows where. (Windows: `default_name()`.)
#[cfg(unix)]
pub fn default_path() -> std::path::PathBuf {
    let env = |k| std::env::var(k).ok().filter(|s: &String| !s.is_empty());
    if let Some(x) = env("XDG_RUNTIME_DIR") {
        return format!("{x}/bedside.sock").into();
    }
    let state = env("XDG_STATE_HOME").unwrap_or_else(|| format!("{}/.local/state", crate::auth::home()));
    format!("{state}/bedside/sock").into()
}

/// A timeout as poll(2) takes it: -1 for None (forever), else milliseconds,
/// rounded up so that a wait under a millisecond still waits.
pub(crate) fn poll_ms(timeout: Option<Duration>) -> i32 {
    match timeout {
        None => -1,
        Some(d) if d.is_zero() => 0,
        Some(d) => {
            let ms = d.as_millis() + u128::from(d.subsec_nanos() % 1_000_000 != 0);
            ms.clamp(1, i32::MAX as u128) as i32
        }
    }
}

/// A pollfd waiting for `events` on `fd` (a negative fd is skipped).
pub fn pollfd(fd: RawFd, events: i16) -> PollFd {
    PollFd { fd, events, revents: 0 }
}

/// poll(2) / WSAPoll over `fds`, for up to `timeout` (None: until one is
/// ready); the number ready, or < 0 on error.
pub fn poll(fds: &mut [PollFd], timeout: Option<Duration>) -> i32 {
    let ms = poll_ms(timeout);
    #[cfg(unix)]
    // SAFETY: fds is a valid, initialized pollfd slice.
    return unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
    #[cfg(windows)]
    return crate::win::net::poll(fds, ms);
}

/// Wait until `fd` is readable or `timeout` passes (None: no limit).
/// Returns Ok(false) on timeout.
pub fn wait_readable(fd: RawFd, timeout: Option<Duration>) -> io::Result<bool> {
    let mut pfd = [pollfd(fd, POLLIN)];
    let r = poll(&mut pfd, timeout);
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(r > 0)
}

/// A connected stream to a daemon (or, in the daemon, from a client).
#[non_exhaustive]
pub enum Stream {
    /// the daemon's local socket or pipe: no token needed
    Local(LocalStream),
    /// TCP: the daemon may require a token ([`crate::auth`])
    Tcp(TcpStream),
    /// a child process's standard input and output, such as
    /// `ssh HOST bedside connect --stdio` ([`ChildStream::spawn`])
    Child(ChildStream),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Local(s) => s.read(buf),
            Stream::Tcp(s) => s.read(buf),
            Stream::Child(s) => s.sock.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Local(s) => s.write(buf),
            Stream::Tcp(s) => s.write(buf),
            Stream::Child(s) => s.sock.write(buf),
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
            Stream::Child(s) => s.sock.as_raw_fd(),
        }
    }
}

impl Stream {
    /// Whether it is TCP (the only transport that may need a token).
    pub fn is_tcp(&self) -> bool {
        matches!(self, Stream::Tcp(_))
    }

    fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        match self {
            Stream::Local(s) => s.shutdown(how),
            Stream::Tcp(s) => s.shutdown(how),
            Stream::Child(s) => s.sock.shutdown(how),
        }
    }

    /// Half-close: no more output (the peer reads EOF after what was sent).
    pub fn shutdown_write(&self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Write)
    }

    /// Close both directions: a read blocked on it, in any thread, returns
    /// (end of stream), and so does a poll on it.
    pub fn shutdown_both(&self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Both)
    }

    /// Switch non-blocking mode on or off.
    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        match self {
            Stream::Local(s) => s.set_nonblocking(nb),
            Stream::Tcp(s) => s.set_nonblocking(nb),
            Stream::Child(s) => s.sock.set_nonblocking(nb),
        }
    }

    /// A second handle on the same connection (for a reader and a writer).
    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(match self {
            Stream::Local(s) => Stream::Local(s.try_clone()?),
            Stream::Tcp(s) => Stream::Tcp(s.try_clone()?),
            Stream::Child(s) => Stream::Child(ChildStream { sock: s.sock.try_clone()?, child: s.child.clone() }),
        })
    }
}

/// The socket a [`ChildStream`] reads and writes: a Unix socket pair whose
/// other end is the child's stdin and stdout, or on Windows a loopback
/// socket pair bridged to the child's pipes.
#[cfg(unix)]
type ChildSock = LocalStream;
#[cfg(windows)]
type ChildSock = TcpStream;

/// A child process that carries the protocol on its standard input and
/// output, such as `ssh HOST bedside connect --stdio`: what is written to
/// the stream goes to its stdin, what it prints to stdout is read.
///
/// The stream is a socket, so [`poll`] waits on it as on any other. On
/// Unix the child's stdin and stdout are one end of a socket pair; on
/// Windows they are pipes, copied to and from a loopback socket by two
/// threads. Its stderr is left as the [`Command`] has it (by default the
/// parent's, where ssh asks for passwords and reports errors).
///
/// When the last handle on it ([`Stream::try_clone`] makes more) is
/// dropped, the child is killed if it is still running, and reaped.
pub struct ChildStream {
    sock: ChildSock,
    child: Arc<ChildGuard>,
}

struct ChildGuard(Mutex<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let c = self.0.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Ok(None) = c.try_wait() {
            let _ = c.kill();
        }
        let _ = c.wait();
    }
}

impl ChildStream {
    /// Start `cmd` with its stdin and stdout connected to the stream.
    #[cfg(unix)]
    pub fn spawn(mut cmd: Command) -> io::Result<ChildStream> {
        use std::os::fd::OwnedFd;
        let (sock, theirs) = LocalStream::pair()?;
        let theirs2 = theirs.try_clone()?;
        cmd.stdin(Stdio::from(OwnedFd::from(theirs))).stdout(Stdio::from(OwnedFd::from(theirs2)));
        let child = cmd.spawn()?;
        // the Command holds our copies of the child's end: close them, or
        // the child would never see the end of its input
        drop(cmd);
        Ok(ChildStream { sock, child: Arc::new(ChildGuard(Mutex::new(child))) })
    }

    /// Start `cmd` with its stdin and stdout connected to the stream.
    #[cfg(windows)]
    pub fn spawn(mut cmd: Command) -> io::Result<ChildStream> {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = cmd.spawn()?;
        let pipes = (child.stdin.take(), child.stdout.take());
        // from here on an error kills and reaps the child
        let child = Arc::new(ChildGuard(Mutex::new(child)));
        let (Some(mut stdin), Some(mut stdout)) = pipes else { return Err(io::Error::other("no pipes to the child")) };
        let (sock, theirs) = tcp_pair()?;
        let (mut up, down) = (theirs.try_clone()?, theirs);
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| std::thread::Builder::new().name(name.into()).stack_size(64 << 10).spawn(f).map(|_| ());
        // child -> us
        spawn(
            "bedside child out",
            Box::new(move || {
                let _ = io::copy(&mut stdout, &mut up);
                let _ = up.shutdown(std::net::Shutdown::Write);
            }),
        )?;
        // us -> child; the end of our output closes its stdin
        spawn(
            "bedside child in",
            Box::new(move || {
                let _ = io::copy(&mut &down, &mut stdin);
                drop(stdin);
                let _ = down.shutdown(std::net::Shutdown::Read);
            }),
        )?;
        Ok(ChildStream { sock, child })
    }

    /// The child's process id.
    pub fn id(&self) -> u32 {
        self.child.0.lock().unwrap_or_else(|e| e.into_inner()).id()
    }

    /// The child's exit status, if it has ended.
    pub fn try_wait(&self) -> io::Result<Option<std::process::ExitStatus>> {
        self.child.0.lock().unwrap_or_else(|e| e.into_inner()).try_wait()
    }
}

/// Connect to `addr`: the local socket or pipe, or TCP (needs the `remote`
/// feature; each resolved address gets 3 s to connect).
pub fn connect(addr: &Addr) -> io::Result<Stream> {
    match addr {
        Addr::Local(p) => LocalStream::connect(p).map(Stream::Local),
        Addr::Tcp(host, port) => {
            if !cfg!(feature = "remote") {
                return Err(io::Error::new(io::ErrorKind::Unsupported, crate::NO_NET));
            }
            let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
            for sa in (host.as_str(), *port).to_socket_addrs()? {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `unix:` selects the local socket even for a bare relative path.
    #[cfg(unix)]
    #[test]
    fn unix_prefix_is_local() {
        let e = connect(&"unix:no-such-bedside-socket".parse().unwrap()).err().unwrap();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn timeouts_in_poll_terms() {
        assert_eq!(poll_ms(None), -1);
        assert_eq!(poll_ms(Some(Duration::ZERO)), 0);
        assert_eq!(poll_ms(Some(Duration::from_micros(10))), 1);
        assert_eq!(poll_ms(Some(Duration::from_millis(200))), 200);
        assert_eq!(poll_ms(Some(Duration::from_micros(200_500))), 201);
        assert_eq!(poll_ms(Some(Duration::from_secs(u64::MAX))), i32::MAX);
    }

    #[cfg(unix)]
    #[test]
    fn default_path_follows_xdg() {
        // read only: the variables of this process decide
        let p = default_path();
        assert!(p.ends_with("bedside.sock") || p.ends_with("bedside/sock"), "{}", p.display());
    }

    /// A child process as the transport: `cat` echoes what we send, and
    /// the end of our output ends it.
    #[cfg(unix)]
    #[test]
    fn child_stream_carries_bytes_both_ways() {
        let mut s = Stream::Child(ChildStream::spawn(Command::new("cat")).unwrap());
        s.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        s.shutdown_write().unwrap();
        assert_eq!(s.read(&mut buf).unwrap(), 0, "cat ends at the end of its input");
        let Stream::Child(c) = &s else { unreachable!() };
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while c.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < until, "cat still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
