//! The daemon's wire protocol (docs/PROTOCOL.md) under one name: the
//! codecs and constants of the bedside-proto crate, and the client side's
//! streams and buffered connection from bedside-client, which the daemon
//! shares (its clients are `Stream`s, its input is cut by `frame_size`).
pub use bedside_client::conn::{Conn, Fill, frame_size};
pub use bedside_client::transport::Stream;
pub use bedside_client::{Addr, ConnError};
pub use bedside_proto::*;

use crate::sys::LocalStream;
use std::io::{self, Read, Write};
use std::time::Duration;

/// A timeout of `n` milliseconds, as the client calls take it.
pub fn ms(n: u64) -> Option<Duration> {
    Some(Duration::from_millis(n))
}

/// An error and its causes, as one line: "auth failed: token rejected
/// (...)". bedside-client's errors display their own text only and carry
/// the cause as their `source()`.
pub fn why(e: &(dyn std::error::Error + 'static)) -> String {
    let mut s = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cause = c.source();
    }
    s
}

/// [`why`] for a connection error, with an I/O error as itself (no
/// "connection to the daemon failed" in front: the messages that show it
/// say which daemon was not reached).
pub fn conn_why(e: &ConnError) -> String {
    match e {
        ConnError::Io(e) => why(e),
        e => why(e),
    }
}

/// Parse an address as `--host`, `[hosts]` and `--socket` give it
/// (bedside_client::Addr's rules).
pub fn addr(s: &str) -> io::Result<Addr> {
    s.parse().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

/// Connect to `addr` (the local socket, `unix:PATH`, or `host[:port]`).
pub fn connect(addr: &str) -> io::Result<Stream> {
    connect_timeout(addr, None)
}

/// Connect to `addr` with an optional timeout covering DNS lookup and TCP connect.
pub fn connect_timeout(addr: &str, timeout: Option<Duration>) -> io::Result<Stream> {
    let a = self::addr(addr)?;
    // this build's own words for a missing `net` feature
    if !cfg!(feature = "net") && !a.is_local() {
        return Err(io::Error::new(io::ErrorKind::Unsupported, crate::features::NO_NET));
    }
    bedside_client::transport::connect_timeout(&a, timeout)
}

/// A connection to `addr` ([`connect`]), before the handshake.
pub fn open_raw(addr: &str) -> io::Result<Conn> {
    connect(addr).map(Conn::new)
}

/// A connection to `addr` ([`connect`]) after the hello every connection
/// starts with, without a token (the local socket needs none): ready for
/// requests. A daemon of another protocol version is an error that says
/// which side to upgrade.
pub fn open(addr: &str) -> io::Result<Conn> {
    let cn = open_raw(addr)?;
    bedside_client::auth::run(cn, bedside_client::auth::Handshake::with_key(None), ms(5000)).map_err(io::Error::from)
}

/// Administrative operations, including their planning reads, must stay
/// on the configured daemon even if its pipe is missing or its hello fails.
pub fn open_exact(addr: &str) -> io::Result<Conn> {
    #[cfg(windows)]
    if let Addr::Local(path) = self::addr(addr)? {
        let cn = Conn::new(Stream::Local(LocalStream::connect_exact(path)?));
        return bedside_client::auth::handshake(cn, None, ms(5000)).map_err(io::Error::from);
    }
    open(addr)
}

#[cfg(all(windows, any(feature = "storage", feature = "tui")))]
pub fn system_pipe(addr: &str) -> bool {
    matches!(self::addr(addr), Ok(Addr::Local(p)) if LocalStream::is_system_address(&p))
}

/// A full daemon answered the hello but refused a slot.
pub fn is_full_error(e: &io::Error) -> bool {
    matches!(e.get_ref().and_then(|e| e.downcast_ref::<ConnError>()), Some(ConnError::Server(bedside_client::ServerError::Full)))
}

/// The reserved connection ends after this INFO; it cannot serve requests.
#[cfg(any(feature = "storage", feature = "tui"))]
pub fn diagnostic_info(payload: &[u8]) -> bool {
    payload.split(|&b| b == b'\n').any(|line| line == b"clients.full=1")
}

/// An error of [`open`] that says a daemon answered in another protocol
/// version: one runs there, so this is not "no daemon".
pub fn is_version_error(e: &io::Error) -> bool {
    e.get_ref().and_then(|e| e.downcast_ref::<bedside_client::ConnError>()).is_some_and(|e| matches!(e, bedside_client::ConnError::Version { .. }))
}

#[cfg(test)]
#[test]
fn version_errors_are_told_from_absence() {
    assert!(is_version_error(&io::Error::from(bedside_client::ConnError::Version { daemon: 3 })));
    assert!(!is_version_error(&io::Error::from(bedside_client::ConnError::Closed)));
    assert!(!is_version_error(&io::Error::from(io::ErrorKind::NotFound)));
}

/// `bedside connect --stdio`: carry the protocol between stdin/stdout and the
/// daemon's local socket, so a client can reach a host's daemon over a
/// transport it already has (`ssh HOST bedside connect --stdio`) with no TCP
/// port or token; the transport authenticates and encrypts. Returns when the
/// daemon closes the connection; the end of stdin half-closes it.
///
/// On Windows, switches CRT stdin/stdout to `_O_BINARY` and reads/writes raw
/// Win32 handles directly (`ReadFile`/`WriteFile`) so binary frames containing
/// `\n`, `\r`, or Ctrl-Z (`0x1a`) are never corrupted by text-mode translation.
///
/// With no daemon there (no socket or pipe, or nothing listening on it), it
/// says so on stderr and exits with [`NO_DAEMON_EXIT`] (69), which clients
/// tell from other failures (1); it sends nothing, so a client sees the
/// end of the stream as before.
pub fn stdio_bridge(socket: &str) -> io::Result<()> {
    let path = socket.strip_prefix("unix:").unwrap_or(socket);
    let daemon = match LocalStream::connect(path) {
        Ok(d) => d,
        Err(e) if no_daemon(&e) => {
            crate::elog!("no daemon at {path}: {e}");
            std::process::exit(NO_DAEMON_EXIT);
        }
        Err(e) => return Err(io::Error::new(e.kind(), format!("cannot connect to the daemon at {path}: {e}"))),
    };
    let daemon = Stream::Local(daemon);
    #[cfg(windows)]
    {
        let (stdin, stdout) = crate::win::raw_stdio()?;
        bridge_streams(daemon, stdin, stdout)
    }
    #[cfg(not(windows))]
    {
        bridge_streams(daemon, io::stdin(), io::stdout().lock())
    }
}

/// Carry raw protocol bytes both ways between `input`/`output` and `daemon`:
/// EOF on `input` half-closes `daemon`; returns when `daemon` closes its side
/// (propagating any non-`Interrupted` read error on `input` instead of
/// reporting success).
fn bridge_streams<R, W>(mut daemon: Stream, mut input: R, mut output: W) -> io::Result<()>
where
    R: Read + Send + 'static,
    W: Write,
{
    let mut up = daemon.try_clone()?;
    let stdin_err = std::sync::Arc::new(std::sync::Mutex::new(None::<io::Error>));
    let stdin_err_tx = stdin_err.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 << 10];
        loop {
            match input.read(&mut buf) {
                Ok(0) => break,
                // a signal is no end of input: ending here closed the
                // client's connection before its answers came (#225)
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    crate::elog!("connect --stdio: reading stdin: {e}");
                    *stdin_err_tx.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
                    break;
                }
                Ok(n) => {
                    if let Err(e) = up.write_all(&buf[..n]) {
                        crate::elog!("connect --stdio: writing to the daemon: {e}");
                        break;
                    }
                }
            }
        }
        let _ = up.shutdown_write();
    });
    // stdout may be line-buffered (Unix): flush each read, or frames would wait for a newline
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = match daemon.read(&mut buf) {
            Ok(0) => {
                if let Some(e) = stdin_err.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    return Err(e);
                }
                return Ok(());
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        output.write_all(&buf[..n])?;
        output.flush()?;
    }
}

/// Whether connecting to the local socket failed because no daemon runs:
/// the socket or pipe is not there, or nothing listens on it.
fn no_daemon(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bedside_client::{AuthError, ServerError};

    /// bedside prints a client error with its causes, as it did before
    /// the client crate moved them to `source()`.
    #[test]
    fn errors_print_with_their_causes() {
        let refused = || io::Error::new(io::ErrorKind::ConnectionRefused, "refused");
        assert_eq!(conn_why(&ConnError::Io(refused())), "refused");
        assert_eq!(why(&ConnError::Io(refused())), "connection to the daemon failed: refused");
        assert_eq!(conn_why(&ConnError::Server(ServerError::ReloadFailed)), "server error: ReloadFailed");
        assert_eq!(why(&AuthError::Rejected), "token rejected (unknown name, wrong or revoked secret)");
        assert_eq!(conn_why(&ConnError::Timeout), "timed out waiting for the daemon");
        // through an io::Error, as `bedside summary --host` returns it
        let e: io::Error = ConnError::Auth(AuthError::Rejected).into();
        assert_eq!(why(&e), "auth failed: token rejected (unknown name, wrong or revoked secret)");
    }

    /// `bridge_streams` preserves binary frames containing LF, CR, CRLF,
    /// Ctrl-Z (`0x1a`), NUL, and all byte values `0x00..=0xff` untouched in
    /// both directions.
    #[test]
    fn bridge_streams_preserves_binary_frames_both_ways() {
        let (a, mut b) = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| {
                let addr = l.local_addr()?;
                let c = std::net::TcpStream::connect(addr)?;
                let (s, _) = l.accept()?;
                Ok((c, s))
            })
            .unwrap();
        let mut payload = Vec::with_capacity(300);
        payload.extend_from_slice(b"\n\r\r\n\x1a\0\xff");
        payload.extend(0u8..=255u8);
        let mut req_frame = Vec::new();
        let at = begin(&mut req_frame, req::INFO);
        req_frame.extend_from_slice(&payload);
        end(&mut req_frame, at);

        let mut resp_frame = Vec::new();
        let at = begin(&mut resp_frame, resp::INFO);
        resp_frame.extend_from_slice(&payload);
        end(&mut resp_frame, at);

        let expected_req = req_frame.clone();
        let expected_resp = resp_frame.clone();
        let server = std::thread::spawn(move || {
            let mut got = Vec::new();
            b.read_to_end(&mut got).unwrap();
            assert_eq!(got, expected_req, "stdin -> daemon bytes corrupted");
            b.write_all(&expected_resp).unwrap();
        });

        let mut out = Vec::new();
        bridge_streams(Stream::Tcp(a), io::Cursor::new(req_frame), &mut out).unwrap();
        server.join().unwrap();
        assert_eq!(out, resp_frame, "daemon -> stdout bytes corrupted");
    }

    /// `bridge_streams` retries `Interrupted` on stdin and propagates any
    /// other stdin read error instead of returning `Ok(())` when the daemon
    /// closes after the half-close.
    #[test]
    fn bridge_streams_retries_interrupted_and_propagates_stdin_error() {
        struct FlakyReader {
            step: usize,
        }
        impl Read for FlakyReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.step += 1;
                match self.step {
                    1 => Err(io::Error::from(io::ErrorKind::Interrupted)),
                    2 => {
                        buf[..2].copy_from_slice(b"hi");
                        Ok(2)
                    }
                    _ => Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdin broke")),
                }
            }
        }
        let (a, mut b) = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| {
                let addr = l.local_addr()?;
                let c = std::net::TcpStream::connect(addr)?;
                let (s, _) = l.accept()?;
                Ok((c, s))
            })
            .unwrap();
        let server = std::thread::spawn(move || {
            let mut got = Vec::new();
            b.read_to_end(&mut got).unwrap();
            assert_eq!(got, b"hi");
        });
        let mut out = Vec::new();
        let e = bridge_streams(Stream::Tcp(a), FlakyReader { step: 0 }, &mut out).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
        server.join().unwrap();
    }
}
