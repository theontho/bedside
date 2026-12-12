//! Sockets for the daemon's and the TUI's event loops: listen backlogs and
//! non-blocking connects. WSAPoll, loopback socket pairs and the named pipe
//! to the daemon (bridged to a socket, so the loops wait on sockets only)
//! are bedside-client's (`bedside_client::transport`).
use super::ffi::*;
use crate::sys::RawFd;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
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

/// A UDP socket on `port` of every IPv4 address, shared with other sockets
/// that set SO_REUSEADDR (the system's multicast DNS responder).
pub fn shared_udp(port: u16) -> io::Result<UdpSocket> {
    startup();
    // SAFETY: WSASocketW with no protocol info.
    let s = unsafe { WSASocketW(AF_INET, SOCK_DGRAM, 0, std::ptr::null_mut(), 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT) };
    if s == INVALID_SOCKET {
        return Err(last_err());
    }
    // SAFETY: s is a fresh socket we own.
    let sock = unsafe { UdpSocket::from_raw_socket(s as u64) };
    let one: i32 = 1;
    // SAFETY: SO_REUSEADDR takes a BOOL (i32).
    if unsafe { setsockopt(s, SOL_SOCKET, SO_REUSEADDR, (&one as *const i32).cast(), 4) } != 0 {
        return Err(last_err());
    }
    let sa = sockaddr_in { sin_family: AF_INET as u16, sin_port: port.to_be(), sin_addr: [0; 4], sin_zero: [0; 8] };
    // SAFETY: sa is a valid sockaddr_in.
    if unsafe { bind(s, (&sa as *const sockaddr_in).cast(), std::mem::size_of::<sockaddr_in>() as i32) } != 0 {
        return Err(last_err());
    }
    Ok(sock)
}

/// Send multicast from `sock` out of the interface with address `ip`.
pub fn set_multicast_if(sock: &UdpSocket, ip: Ipv4Addr) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    let a = ip.octets();
    // SAFETY: IP_MULTICAST_IF takes an IN_ADDR (4 bytes, network order).
    if unsafe { setsockopt(sock.as_raw_socket() as SOCKET, IPPROTO_IP, IP_MULTICAST_IF, a.as_ptr().cast(), 4) } != 0 { Err(last_err()) } else { Ok(()) }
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

/// The listening TCP sockets and the bound UDP sockets (UDP has no listen
/// state: every socket in the table), each with its owning pid
/// (`crate::listening`).
pub fn listening() -> io::Result<Vec<crate::listening::Sock>> {
    use bedside_proto::listening::Proto;
    use std::net::IpAddr;
    let mut out = Vec::new();
    let mut buf: Vec<u32> = Vec::new();
    let u32_at = |b: &[u32], i: usize| b.get(i).copied().unwrap_or(0);
    // network-order port in the low 16 bits of a DWORD
    let port = |v: u32| u16::from_be(v as u16);
    let v6 = |b: &[u32], i: usize| {
        let mut a = [0u8; 16];
        for k in 0..4 {
            a[k * 4..k * 4 + 4].copy_from_slice(&u32_at(b, i + k).to_ne_bytes());
        }
        IpAddr::from(a)
    };
    for (proto, af) in [(Proto::Tcp, AF_INET), (Proto::Tcp, AF_INET6), (Proto::Udp, AF_INET), (Proto::Udp, AF_INET6)] {
        let ok = table(&mut buf, |p, n| {
            // SAFETY: p holds n bytes.
            unsafe {
                match proto {
                    Proto::Tcp => GetExtendedTcpTable(p, n, 0, af as u32, TCP_TABLE_OWNER_PID_LISTENER, 0),
                    _ => GetExtendedUdpTable(p, n, 0, af as u32, UDP_TABLE_OWNER_PID, 0),
                }
            }
        });
        if let Err(e) = ok {
            // a host without IPv6 has no IPv6 tables
            if af == AF_INET6 {
                continue;
            }
            return Err(e);
        }
        let n = u32_at(&buf, 0) as usize;
        // rows of DWORDs after dwNumEntries: MIB_TCPROW_OWNER_PID (6),
        // MIB_TCP6ROW_OWNER_PID (14), MIB_UDPROW_OWNER_PID (3),
        // MIB_UDP6ROW_OWNER_PID (7)
        let (width, addr_at, port_at, pid_at) = match (proto, af) {
            (Proto::Tcp, AF_INET) => (6, 1, 2, 5),
            (Proto::Tcp, _) => (14, 0, 5, 13),
            (_, AF_INET) => (3, 0, 1, 2),
            _ => (7, 0, 5, 6),
        };
        for r in 0..n {
            let i = 1 + r * width;
            if i + width > buf.len() {
                break;
            }
            let addr = if af == AF_INET { IpAddr::from(u32_at(&buf, i + addr_at).to_ne_bytes()) } else { v6(&buf, i + addr_at) };
            let pid = u32_at(&buf, i + pid_at);
            out.push(crate::listening::Sock { proto, addr, port: port(u32_at(&buf, i + port_at)), uid: None, inode: 0, pid: (pid > 0).then_some(pid) });
        }
    }
    Ok(out)
}

/// Fill `buf` with a table `call` writes, growing it until it fits.
fn table(buf: &mut Vec<u32>, mut call: impl FnMut(*mut std::ffi::c_void, *mut u32) -> u32) -> io::Result<()> {
    if buf.is_empty() {
        buf.resize(4096, 0);
    }
    for _ in 0..8 {
        let mut n = (buf.len() * 4) as u32;
        match call(buf.as_mut_ptr().cast(), &mut n) {
            0 => return Ok(()),
            ERROR_INSUFFICIENT_BUFFER => buf.resize((n as usize).div_ceil(4) + 1024, 0),
            e => return Err(io::Error::from_raw_os_error(e as i32)),
        }
    }
    Err(io::Error::other("the socket table kept growing"))
}
