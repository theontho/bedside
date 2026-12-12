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
    let a = self::addr(addr)?;
    // this build's own words for a missing `net` feature
    if !cfg!(feature = "net") && !a.is_local() {
        return Err(io::Error::new(io::ErrorKind::Unsupported, crate::features::NO_NET));
    }
    bedside_client::transport::connect(&a)
}

/// A connection to `addr` ([`connect`]), no handshake.
pub fn open(addr: &str) -> io::Result<Conn> {
    connect(addr).map(Conn::new)
}

/// `bedside connect --stdio`: carry the protocol between stdin/stdout and the
/// daemon's local socket, so a client can reach a host's daemon over a
/// transport it already has (`ssh HOST bedside connect --stdio`) with no TCP
/// port or token; the transport authenticates and encrypts. Returns when the
/// daemon closes the connection; the end of stdin half-closes it.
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
    let mut up = daemon.try_clone()?;
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = vec![0u8; 64 << 10];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if up.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = up.shutdown_write();
    });
    // stdout is line-buffered: flush each read, or frames would wait for a newline
    let mut down = daemon;
    let mut stdout = io::stdout().lock();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = match down.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        stdout.write_all(&buf[..n])?;
        stdout.flush()?;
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
}
