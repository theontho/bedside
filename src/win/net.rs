//! Sockets for the daemon's and the TUI's event loops: listen backlogs and
//! non-blocking connects. WSAPoll, loopback socket pairs and the named pipe
//! to the daemon (bridged to a socket, so the loops wait on sockets only)
//! are bedside-client's (`bedside_client::transport`).
use super::ffi::*;
use crate::sys::RawFd;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::windows::io::FromRawSocket;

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
