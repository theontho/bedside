//! The daemon's wire protocol (docs/PROTOCOL.md) under one name: the
//! codecs and constants of the bedside-proto crate, and the client side's
//! streams and buffered connection from bedside-client, which the daemon
//! shares (its clients are `Stream`s, its input is cut by `frame_size`).
pub use bedside_client::conn::{Conn, ConnError, frame_size};
pub use bedside_client::transport::{Stream, connect};
pub use bedside_proto::*;

use crate::sys::LocalStream;
use std::io::{self, Read, Write};

/// `bedside connect --stdio`: carry the protocol between stdin/stdout and the
/// daemon's local socket, so a client can reach a host's daemon over a
/// transport it already has (`ssh HOST bedside connect --stdio`) with no TCP
/// port or token; the transport authenticates and encrypts. Returns when the
/// daemon closes the connection; the end of stdin half-closes it.
pub fn stdio_bridge(socket: &str) -> io::Result<()> {
    let path = socket.strip_prefix("unix:").unwrap_or(socket);
    let daemon = LocalStream::connect(path).map_err(|e| io::Error::new(e.kind(), format!("cannot connect to the daemon at {path}: {e}")))?;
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
