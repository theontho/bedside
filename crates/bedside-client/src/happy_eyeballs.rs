//! RFC 8305 Happy Eyeballs TCP dialing with a single overall deadline
//! shared between DNS resolution and connection attempts.
use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

#[cfg(unix)]
use crate::transport::{POLLERR, POLLNVAL, POLLOUT, RawFd, poll, pollfd};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// How long the TCP connect phase gets in total across resolved addresses.
const TCP_CONNECT: Duration = Duration::from_secs(3);

/// RFC 8305 Section 5 Connection Attempt Delay between staggered attempts.
#[cfg(not(test))]
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);
#[cfg(test)]
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(25);

/// Maximum concurrent in-flight connect sockets on Unix to bound FD usage
/// when DNS returns many addresses.
#[cfg(unix)]
const MAX_IN_FLIGHT: usize = 16;

fn system_lookup(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    (host, port).to_socket_addrs().map(Iterator::collect)
}

/// Resolve `host:port` and connect over TCP within `timeout` (shared across
/// DNS and connect; connect itself is capped at [`TCP_CONNECT`]).
pub(crate) fn connect_tcp(host: &str, port: u16, timeout: Option<Duration>) -> io::Result<TcpStream> {
    connect_tcp_with(host, port, timeout, system_lookup)
}

fn connect_tcp_with<F>(host: &str, port: u16, timeout: Option<Duration>, lookup: F) -> io::Result<TcpStream>
where
    F: FnOnce(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + 'static,
{
    let overall_deadline = timeout.and_then(|t| Instant::now().checked_add(t));
    let addrs = resolve_with(host, port, timeout, lookup)?;
    let budget = match (timeout, overall_deadline) {
        (Some(t), _) if t.is_zero() => Duration::from_millis(1),
        (Some(_), Some(dl)) => {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "connection timed out"));
            }
            rem.min(TCP_CONNECT)
        }
        _ => TCP_CONNECT,
    };
    connect_addrs(addrs, budget)
}

/// Order resolved addresses per RFC 8305 Section 4: deduplicate while
/// preserving resolver preference order within each family, then alternate
/// between the first address's family and the other family so a blackholed
/// family does not block fallback.
fn interleave_addrs(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    if addrs.len() <= 1 {
        return addrs;
    }
    let first_v6 = addrs[0].is_ipv6();
    let mut primary = Vec::with_capacity(addrs.len());
    let mut secondary = Vec::new();
    for sa in addrs {
        let bucket = if sa.is_ipv6() == first_v6 { &mut primary } else { &mut secondary };
        if !bucket.contains(&sa) {
            bucket.push(sa);
        }
    }
    if secondary.is_empty() {
        return primary;
    }
    let mut out = Vec::with_capacity(primary.len() + secondary.len());
    let mut a = primary.into_iter();
    let mut b = secondary.into_iter();
    loop {
        match (a.next(), b.next()) {
            (Some(x), Some(y)) => {
                out.push(x);
                out.push(y);
            }
            (Some(x), None) => {
                out.push(x);
                out.extend(a);
                break;
            }
            (None, Some(y)) => {
                out.push(y);
                out.extend(b);
                break;
            }
            (None, None) => break,
        }
    }
    out
}

fn connect_addrs(addrs: Vec<SocketAddr>, budget: Duration) -> io::Result<TcpStream> {
    let addrs = interleave_addrs(addrs);
    match addrs.as_slice() {
        [] => Err(io::Error::new(io::ErrorKind::NotFound, "no address")),
        [only] => {
            let s = TcpStream::connect_timeout(only, budget.max(Duration::from_millis(1)))?;
            let _ = s.set_nodelay(true);
            Ok(s)
        }
        many => connect_addrs_many(many, budget),
    }
}

#[cfg(unix)]
enum ConnectStart {
    Connected(OwnedFd),
    InProgress(OwnedFd),
}

#[cfg(unix)]
fn build_sockaddr_v6(v6: std::net::SocketAddrV6) -> libc::sockaddr_in6 {
    // SAFETY: all-zero is a valid bit pattern for `sockaddr_in6`.
    let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    sa.sin6_port = v6.port().to_be();
    sa.sin6_flowinfo = v6.flowinfo().to_be();
    sa.sin6_addr = libc::in6_addr { s6_addr: v6.ip().octets() };
    sa.sin6_scope_id = v6.scope_id();
    #[cfg(any(target_vendor = "apple", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
    {
        sa.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
    }
    sa
}

#[cfg(unix)]
fn start_nonblocking_connect(addr: SocketAddr) -> io::Result<ConnectStart> {
    let domain = match addr {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
    let fd = {
        // SAFETY: creating a new TCP socket with standard flags; checked for < 0 below.
        let raw = unsafe { libc::socket(domain, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a freshly created owned file descriptor.
        unsafe { OwnedFd::from_raw_fd(raw) }
    };

    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly")))]
    let fd = {
        // SAFETY: creating a new TCP socket; checked for < 0 below.
        let raw = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a freshly created owned file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: `fd` is a valid open socket descriptor.
        let fd_flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        if fd_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a valid open socket descriptor.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a valid open socket descriptor.
        let fl_flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if fl_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a valid open socket descriptor.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fl_flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        fd
    };

    #[cfg(target_vendor = "apple")]
    {
        let one: libc::c_int = 1;
        // SAFETY: `fd` is a valid socket and `one` is an aligned `c_int`.
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const one).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }

    let rc = match addr {
        SocketAddr::V4(v4) => {
            // SAFETY: all-zero is a valid bit pattern for `sockaddr_in`.
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(v4.ip().octets()) };
            #[cfg(any(target_vendor = "apple", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
            {
                sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            // SAFETY: `fd` is valid and `sa` is initialized for `sizeof(sockaddr_in)` bytes.
            unsafe { libc::connect(fd.as_raw_fd(), (&raw const sa).cast::<libc::sockaddr>(), std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t) }
        }
        SocketAddr::V6(v6) => {
            let sa = build_sockaddr_v6(v6);
            // SAFETY: `fd` is valid and `sa` is initialized for `sizeof(sockaddr_in6)` bytes.
            unsafe { libc::connect(fd.as_raw_fd(), (&raw const sa).cast::<libc::sockaddr>(), std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t) }
        }
    };

    if rc == 0 {
        return Ok(ConnectStart::Connected(fd));
    }
    let err = io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(libc::EINPROGRESS | libc::EINTR)) {
        return Ok(ConnectStart::InProgress(fd));
    }
    Err(err)
}

#[cfg(unix)]
fn check_connect_result(fd: RawFd, revents: i16) -> io::Result<()> {
    if revents & POLLNVAL != 0 {
        return Err(io::Error::from_raw_os_error(libc::EBADF));
    }
    let mut err: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `fd` is a valid open socket owned by `in_flight`; `err` and `len`
    // are valid writable pointers matching `SO_ERROR`.
    let rc = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut err).cast::<libc::c_void>(), &raw mut len) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err));
    }
    if revents & POLLERR != 0 || revents & POLLOUT == 0 {
        return Err(io::Error::from(io::ErrorKind::ConnectionReset));
    }
    Ok(())
}

#[cfg(unix)]
fn finalize_unix_stream(fd: OwnedFd) -> io::Result<TcpStream> {
    let stream = TcpStream::from(fd);
    stream.set_nonblocking(false)?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

#[cfg(unix)]
fn connect_addrs_many(addrs: &[SocketAddr], budget: Duration) -> io::Result<TcpStream> {
    let budget = budget.max(Duration::from_millis(1));
    let stagger = HAPPY_EYEBALLS_DELAY.min(budget / 2).max(Duration::from_millis(1));
    connect_addrs_unix(addrs, budget, stagger)
}

#[cfg(unix)]
fn connect_addrs_unix(addrs: &[SocketAddr], budget: Duration, stagger: Duration) -> io::Result<TcpStream> {
    let deadline = Instant::now() + budget;
    let mut in_flight: Vec<OwnedFd> = Vec::with_capacity(addrs.len().min(MAX_IN_FLIGHT));
    let mut pfds = [pollfd(-1, POLLOUT); MAX_IN_FLIGHT];
    let mut next_idx = 0usize;
    let mut next_launch = Instant::now();
    let mut last_err: Option<io::Error> = None;

    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "connection timed out"));
        }

        while next_idx < addrs.len() && in_flight.len() < MAX_IN_FLIGHT && (in_flight.is_empty() || Instant::now() >= next_launch) {
            if Instant::now() >= deadline {
                break;
            }
            let addr = addrs[next_idx];
            next_idx += 1;
            match start_nonblocking_connect(addr) {
                Ok(ConnectStart::Connected(fd)) => return finalize_unix_stream(fd),
                Ok(ConnectStart::InProgress(fd)) => {
                    in_flight.push(fd);
                    next_launch = Instant::now() + stagger;
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }

        if in_flight.is_empty() {
            return Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address")));
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "connection timed out"));
        }

        let until_deadline = deadline.saturating_duration_since(now);
        let wait = if next_idx < addrs.len() && in_flight.len() < MAX_IN_FLIGHT {
            until_deadline.min(next_launch.saturating_duration_since(now))
        } else {
            until_deadline
        };

        let n = in_flight.len();
        for (slot, fd) in pfds[..n].iter_mut().zip(&in_flight) {
            *slot = pollfd(fd.as_raw_fd(), POLLOUT);
        }

        let r = poll(&mut pfds[..n], Some(wait));
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if r == 0 {
            continue;
        }

        let mut keep = [true; MAX_IN_FLIGHT];
        let mut any_failed = false;
        for (i, (pfd, keep_slot)) in pfds[..n].iter().zip(&mut keep[..n]).enumerate() {
            if pfd.revents == 0 {
                continue;
            }
            match check_connect_result(in_flight[i].as_raw_fd(), pfd.revents) {
                Ok(()) => {
                    let fd = in_flight.swap_remove(i);
                    return finalize_unix_stream(fd);
                }
                Err(e) => {
                    last_err = Some(e);
                    *keep_slot = false;
                    any_failed = true;
                }
            }
        }
        if any_failed {
            let mut idx = 0;
            in_flight.retain(|_| {
                let k = keep[idx];
                idx += 1;
                k
            });
            // RFC 8305 Section 5: on failure, start the next attempt immediately
            // rather than waiting out the rest of the stagger delay.
            next_launch = Instant::now();
        }
    }
}

#[cfg(not(unix))]
fn connect_addrs_many(addrs: &[SocketAddr], budget: Duration) -> io::Result<TcpStream> {
    let budget = budget.max(Duration::from_millis(1));
    let stagger = HAPPY_EYEBALLS_DELAY.min(budget / 2).max(Duration::from_millis(1));
    connect_addrs_threaded(addrs, budget, stagger)
}

/// Staggered RFC 8305 race for non-Unix platforms (Windows): each attempt gets
/// the full remaining deadline so multi-record DNS responses never starve a
/// reachable WAN address behind dead records, while racing fallback addresses
/// after `stagger`.
#[cfg(any(not(unix), test))]
fn connect_addrs_threaded(addrs: &[SocketAddr], budget: Duration, stagger: Duration) -> io::Result<TcpStream> {
    use std::sync::mpsc::{self, RecvTimeoutError};

    const MAX_THREADS: usize = 8;

    let deadline = Instant::now() + budget.max(Duration::from_millis(1));
    let (tx, rx) = mpsc::channel::<io::Result<TcpStream>>();
    let mut next_idx = 0usize;
    let mut in_flight = 0usize;
    let mut next_launch = Instant::now();
    let mut last_err: Option<io::Error> = None;

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "connection timed out"));
        }

        while next_idx < addrs.len() && in_flight < MAX_THREADS && (in_flight == 0 || Instant::now() >= next_launch) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let sa = addrs[next_idx];
            next_idx += 1;
            let tx_i = tx.clone();
            match std::thread::Builder::new().name("bedside-dial".into()).stack_size(128 << 10).spawn(move || {
                let res = TcpStream::connect_timeout(&sa, rem);
                // Dropping `SendError(Ok(stream))` closes any late losing socket immediately.
                let _ = tx_i.send(res);
            }) {
                Ok(_) => {
                    in_flight += 1;
                    next_launch = Instant::now() + stagger;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if in_flight == 0 {
                        let left = (addrs.len() - (next_idx - 1)).min(4) as u32;
                        let slice = (rem / left).max(Duration::from_millis(1));
                        match TcpStream::connect_timeout(&sa, slice) {
                            Ok(s) => {
                                let _ = s.set_nodelay(true);
                                return Ok(s);
                            }
                            Err(ce) => last_err = Some(ce),
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        if in_flight == 0 {
            return Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address")));
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "connection timed out"));
        }
        let until_deadline = deadline.saturating_duration_since(now);
        let wait =
            if next_idx < addrs.len() && in_flight < MAX_THREADS { until_deadline.min(next_launch.saturating_duration_since(now)) } else { until_deadline };

        match rx.recv_timeout(wait) {
            Ok(Ok(s)) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Ok(Err(e)) => {
                in_flight -= 1;
                last_err = Some(e);
                // RFC 8305 Section 5: on failure, launch the next attempt immediately.
                next_launch = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "connection timed out")));
            }
        }
    }
}

/// The addresses of `host`, waiting at most `timeout` for the resolver (an
/// IP address needs none).
#[cfg(test)]
fn resolve(host: &str, port: u16, timeout: Option<Duration>) -> io::Result<Vec<SocketAddr>> {
    resolve_with(host, port, timeout, system_lookup)
}

fn resolve_with<F>(host: &str, port: u16, timeout: Option<Duration>, lookup: F) -> io::Result<Vec<SocketAddr>>
where
    F: FnOnce(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + 'static,
{
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![(ip, port).into()]);
    }
    let Some(t) = timeout else { return lookup(host, port) };
    let (tx, rx) = std::sync::mpsc::channel();
    let h = host.to_string();
    std::thread::Builder::new().name("bedside resolve".into()).stack_size(256 << 10).spawn(move || {
        let _ = tx.send(lookup(&h, port));
    })?;
    match rx.recv_timeout(t) {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, format!("lookup of {host} took over {t:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn resolve_with_and_without_a_deadline() {
        let ip = SocketAddr::from(([127, 0, 0, 1], 9));
        // Literal IPs bypass the lookup closure completely.
        let a = resolve_with("127.0.0.1", 9, Some(Duration::ZERO), |_, _| panic!("IP must not invoke lookup")).unwrap();
        assert_eq!(a, [ip]);
        assert_eq!(resolve("::1", 9, None).unwrap().len(), 1);
        // A stalled lookup hits the deadline deterministically without DNS races.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let err = resolve_with("slow.example", 9, Some(Duration::from_millis(30)), move |_, _| {
            let _ = release_rx.recv();
            Ok(vec![ip])
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let _ = release_tx.send(());
        // A prompt lookup within the deadline returns its addresses.
        assert_eq!(resolve_with("fast.example", 9, Some(Duration::from_secs(1)), move |_, _| Ok(vec![ip])).unwrap(), [ip]);
        assert!(!resolve("localhost", 9, Some(Duration::from_secs(10))).unwrap().is_empty());
    }

    #[test]
    fn interleave_addrs_alternates_families_and_deduplicates() {
        let v6a: SocketAddr = "[2001:db8::1]:7777".parse().unwrap();
        let v6b: SocketAddr = "[2001:db8::2]:7777".parse().unwrap();
        let v6c: SocketAddr = "[2001:db8::3]:7777".parse().unwrap();
        let v4a: SocketAddr = "192.0.2.1:7777".parse().unwrap();
        let v4b: SocketAddr = "198.51.100.1:7777".parse().unwrap();

        assert_eq!(interleave_addrs(vec![v6a, v6b, v4a, v4b]), vec![v6a, v4a, v6b, v4b]);
        assert_eq!(interleave_addrs(vec![v6a, v6b, v6c, v4a]), vec![v6a, v4a, v6b, v6c]);
        assert_eq!(interleave_addrs(vec![v4a, v4b, v6a]), vec![v4a, v6a, v4b]);
        assert_eq!(interleave_addrs(vec![v6a, v6a, v4a, v6b, v4a]), vec![v6a, v4a, v6b]);
        assert_eq!(interleave_addrs(vec![v4a, v4b]), vec![v4a, v4b]);
        assert_eq!(interleave_addrs(vec![v4a]), vec![v4a]);
        assert!(interleave_addrs(Vec::new()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn ipv6_sockaddr_encodes_flowinfo_in_network_byte_order() {
        let v6 = std::net::SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 7777, 0x0001_2345, 7);
        let sa = build_sockaddr_v6(v6);
        assert_eq!(sa.sin6_port, 7777u16.to_be());
        assert_eq!(sa.sin6_flowinfo, 0x0001_2345u32.to_be());
        assert_eq!(sa.sin6_scope_id, 7);
    }

    /// Bind and immediately drop a loopback listener to obtain a closed port
    /// that refuses connections promptly.
    fn closed_loopback_v4() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    }

    #[test]
    fn connect_addrs_immediate_fallback_and_stream_flags() {
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = live.local_addr().unwrap();
        let dead1 = closed_loopback_v4();
        let dead2 = closed_loopback_v4();

        // Empty list returns NotFound.
        let err = connect_addrs(Vec::new(), Duration::from_secs(1)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // Single-address fast path connects and enables TCP_NODELAY.
        let mut s = connect_addrs(vec![live_addr], Duration::from_secs(2)).unwrap();
        let (mut peer, _) = live.accept().unwrap();
        assert!(s.nodelay().unwrap());
        s.write_all(b"hi").unwrap();
        let mut buf = [0u8; 2];
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hi");
        drop((s, peer));

        // Immediate ECONNREFUSED on addr 0 falls back to addr 1 promptly.
        let t0 = Instant::now();
        let mut s = connect_addrs(vec![dead1, live_addr], Duration::from_secs(2)).unwrap();
        let elapsed = t0.elapsed();
        #[cfg(unix)]
        assert!(elapsed < Duration::from_millis(150), "fallback stalled for {elapsed:?}");
        #[cfg(not(unix))]
        assert!(elapsed < Duration::from_millis(1000), "fallback exceeded budget: {elapsed:?}");
        let (mut peer, _) = live.accept().unwrap();
        assert!(s.nodelay().unwrap());

        #[cfg(unix)]
        {
            // Winning socket must be restored to blocking mode and have FD_CLOEXEC set.
            let fl = unsafe { libc::fcntl(s.as_raw_fd(), libc::F_GETFL) };
            assert!(fl >= 0 && fl & libc::O_NONBLOCK == 0, "expected blocking socket, flags={fl:#x}");
            let fd_fl = unsafe { libc::fcntl(s.as_raw_fd(), libc::F_GETFD) };
            assert!(fd_fl >= 0 && fd_fl & libc::FD_CLOEXEC != 0, "expected FD_CLOEXEC, flags={fd_fl:#x}");
        }

        s.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        drop((s, peer));

        // All-refused returns ConnectionRefused promptly on Unix without waiting the stagger delay.
        let t0 = Instant::now();
        let err = connect_addrs(vec![dead1, dead2], Duration::from_millis(250)).unwrap_err();
        #[cfg(unix)]
        {
            assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
            assert!(t0.elapsed() < Duration::from_millis(200), "all-refused took {:?}", t0.elapsed());
        }
        #[cfg(not(unix))]
        {
            assert!(matches!(err.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut), "unexpected error: {err:?}");
            assert!(t0.elapsed() < Duration::from_millis(1000), "all-refused exceeded budget: {:?}", t0.elapsed());
        }

        // IPv6 loopback path (when IPv6 loopback is available on the host).
        if let Ok(live_v6) = TcpListener::bind("[::1]:0") {
            let live_v6_addr = live_v6.local_addr().unwrap();
            let mut s = connect_addrs(vec![dead1, live_v6_addr], Duration::from_secs(2)).unwrap();
            let (mut peer, _) = live_v6.accept().unwrap();
            s.write_all(b"v6").unwrap();
            let mut b = [0u8; 2];
            peer.read_exact(&mut b).unwrap();
            assert_eq!(&b, b"v6");
        }
    }

    #[test]
    fn connect_addrs_races_blackhole_and_enforces_total_deadline() {
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = live.local_addr().unwrap();
        let bh_v6_a: SocketAddr = "[2001:db8::1]:81".parse().unwrap();
        let bh_v6_b: SocketAddr = "[2001:db8::2]:81".parse().unwrap();
        let bh_v4_a: SocketAddr = "192.0.2.1:81".parse().unwrap();
        let bh_v4_b: SocketAddr = "198.51.100.1:81".parse().unwrap();
        let bh_v4_c: SocketAddr = "203.0.113.1:81".parse().unwrap();

        let max_fallback = Duration::from_millis(400);

        // Interleaving puts live_addr second after bh_v6_a (ahead of bh_v6_b),
        // and Happy Eyeballs races it after HAPPY_EYEBALLS_DELAY instead of blocking.
        let t0 = Instant::now();
        let s = connect_addrs(vec![bh_v6_a, bh_v6_b, live_addr], Duration::from_secs(1)).unwrap();
        let elapsed = t0.elapsed();
        assert!(elapsed < max_fallback, "dual-stack fallback took {elapsed:?}");
        assert_eq!(s.peer_addr().unwrap(), live_addr);
        let _ = live.accept();
        drop(s);

        // IPv4 blackhole followed by live loopback also completes well under budget.
        let t0 = Instant::now();
        let s = connect_addrs(vec![bh_v4_a, live_addr], Duration::from_secs(1)).unwrap();
        let elapsed = t0.elapsed();
        assert!(elapsed < max_fallback, "ipv4 blackhole fallback took {elapsed:?}");
        assert_eq!(s.peer_addr().unwrap(), live_addr);
        let _ = live.accept();
        drop(s);

        // Total deadline across 3 blackholed addresses is strictly bounded by budget.
        let t0 = Instant::now();
        let err = connect_addrs(vec![bh_v4_a, bh_v4_b, bh_v4_c], Duration::from_millis(80)).unwrap_err();
        let elapsed = t0.elapsed();
        assert!(elapsed < Duration::from_millis(400), "all-blackhole exceeded total deadline: {elapsed:?}");
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable | io::ErrorKind::ConnectionRefused
            ),
            "unexpected error kind: {err:?}"
        );

        // DNS + connect share the single overall timeout budget.
        let t0 = Instant::now();
        let err = connect_tcp_with("slow-dns-blackhole.test", 81, Some(Duration::from_millis(100)), move |_, _| {
            std::thread::sleep(Duration::from_millis(30));
            Ok(vec![bh_v4_a, bh_v4_b])
        })
        .unwrap_err();
        let elapsed = t0.elapsed();
        assert!(elapsed < Duration::from_millis(400), "shared DNS+connect deadline exceeded: {elapsed:?}");
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable | io::ErrorKind::ConnectionRefused
            ),
            "unexpected error kind: {err:?}"
        );
    }

    #[test]
    fn connect_addrs_threaded_does_not_starve_many_records_and_enforces_deadline() {
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = live.local_addr().unwrap();
        let bh_a: SocketAddr = "192.0.2.1:81".parse().unwrap();
        let bh_b: SocketAddr = "198.51.100.1:81".parse().unwrap();

        // Many dead records ahead of a reachable address still succeed promptly
        // without dividing the connect budget by `left_addrs`.
        let mut addrs = vec![bh_a, bh_b];
        for _ in 0..8 {
            addrs.push(closed_loopback_v4());
        }
        addrs.insert(1, live_addr);
        let t0 = Instant::now();
        let s = connect_addrs_threaded(&addrs, Duration::from_millis(500), Duration::from_millis(20)).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(400), "threaded race took {:?}", t0.elapsed());
        assert_eq!(s.peer_addr().unwrap(), live_addr);
        let _ = live.accept();
        drop(s);

        // Total deadline holds when every address is blackholed.
        let t0 = Instant::now();
        let err = connect_addrs_threaded(&[bh_a, bh_b], Duration::from_millis(80), Duration::from_millis(20)).unwrap_err();
        assert!(t0.elapsed() < Duration::from_millis(400), "threaded blackhole took {:?}", t0.elapsed());
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable | io::ErrorKind::ConnectionRefused
            ),
            "unexpected error kind: {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn connect_addrs_unix_closes_losing_sockets_and_handles_more_than_max_in_flight() {
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = live.local_addr().unwrap();

        // More than MAX_IN_FLIGHT refused addresses before a live address still succeeds.
        let mut many: Vec<SocketAddr> = (0..MAX_IN_FLIGHT + 4).map(|_| closed_loopback_v4()).collect();
        many.push(live_addr);
        let s = connect_addrs_unix(&many, Duration::from_secs(1), Duration::from_millis(10)).unwrap();
        assert_eq!(s.peer_addr().unwrap(), live_addr);
        let _ = live.accept();
        drop(s);

        // Repeated races with losing blackhole sockets must not leak file descriptors.
        let bh_a: SocketAddr = "192.0.2.1:81".parse().unwrap();
        let bh_b: SocketAddr = "198.51.100.1:81".parse().unwrap();
        let bh_c: SocketAddr = "203.0.113.1:81".parse().unwrap();
        let race = [bh_a, bh_b, bh_c, live_addr];

        let mut first_fd = None;
        let mut last_fd = 0;
        for _ in 0..15 {
            let s = connect_addrs_unix(&race, Duration::from_millis(500), Duration::from_millis(2)).unwrap();
            let fd = s.as_raw_fd();
            first_fd.get_or_insert(fd);
            last_fd = fd;
            let (peer, _) = live.accept().unwrap();
            drop((s, peer));
        }
        // 15 iterations x 3 losing sockets = 45 sockets; without RAII cleanup
        // last_fd would grow by at least 45.
        assert!(last_fd < first_fd.unwrap() + 32, "possible FD leak: first_fd={}, last_fd={last_fd}", first_fd.unwrap());
    }
}
