//! Finding daemons on the local network (#132): DNS-SD over multicast DNS
//! (RFC 6762 and 6763), the least of both that works with the system's own
//! responders (mDNSResponder, Avahi, Windows' DNS client) and with
//! `dns-sd -B _bedside._tcp` / `avahi-browse _bedside._tcp`.
//!
//! - A daemon with `[discovery] advertise = true` and a TCP listener
//!   reachable from the network answers queries for `_bedside._tcp.local`
//!   on UDP port 5353 (shared with the system's responder). It only
//!   answers: it never announces itself, probes or sends anything
//!   unasked. An answer holds four records: the PTR to its instance
//!   (`NAME._bedside._tcp.local`), the SRV with its TCP port and target
//!   (`NAME-bedside.local`), the TXT `proto=N`, `auth=1|0`, and the A
//!   record of the target, the address facing the asker (or the
//!   listener's own when it is bound to one). Nothing else: no tokens, no
//!   version, no metrics.
//! - The browser (`[discovery] browse = true` in the TUI's fleet view,
//!   `bedside tui --discover`, `bedside discover`) sends one query from an
//!   ephemeral port on every IPv4 interface ("legacy unicast": the
//!   responders answer it straight back to that port), again after a
//!   second, and reads the answers for a couple of seconds. It opens no
//!   connection: the fleet view decides which found hosts to connect to.
//!
//! IPv4 only. Names are not probed for conflicts: two daemons advertising
//! the same name both answer, and the browser keeps the first.
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The DNS-SD service type.
pub const SERVICE: &str = "_bedside._tcp.local";
const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
/// The most hosts one browse returns.
pub const MAX_FOUND: usize = 64;
/// How long a browse listens for answers.
pub const BROWSE_MS: u64 = 2000;

const T_A: u16 = 1;
const T_PTR: u16 = 12;
const T_TXT: u16 = 16;
const T_SRV: u16 = 33;
const T_ANY: u16 = 255;
const C_IN: u16 = 1;
/// the class's top bit: "cache flush" in an answer, "unicast reply
/// wanted" (QU) in a question
const C_TOP: u16 = 0x8000;
/// TTLs: the PTR is shared, the others are this host's only; answers to a
/// legacy unicast query carry at most 10 s (RFC 6762, 6.7)
const TTL_SHARED: u32 = 4500;
const TTL_UNIQUE: u32 = 120;
const TTL_LEGACY: u32 = 10;
/// at most this many answers a second (a spoofed query cannot turn the
/// daemon into a flood)
const REPLIES_PER_S: u32 = 20;

/// What a daemon advertises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ad {
    /// the instance name: the host name, or `[discovery] name`
    pub name: String,
    /// the TCP API's port
    pub port: u16,
    /// the protocol version (`bedside_proto::VERSION`)
    pub proto: u32,
    /// the TCP API wants a token (`auth = required`)
    pub auth: bool,
    /// the listener's address when it is bound to one (not a wildcard):
    /// the A record then names it rather than the address facing the asker
    pub ip: Option<Ipv4Addr>,
}

/// A daemon a browse found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    pub addr: SocketAddrV4,
    pub proto: u32,
    /// it wants a token (true when it does not say)
    pub auth: bool,
}

/// The target host label of an instance: letters, digits and '-' only.
fn target_label(name: &str) -> String {
    let mut t: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).take(48).collect();
    t = t.trim_matches('-').to_string();
    if t.is_empty() {
        t = "host".into();
    }
    t + "-bedside"
}

/// `name` cut to a DNS label (63 bytes, on a character boundary).
fn label(name: &str) -> &str {
    let mut n = name.len().min(63);
    while !name.is_char_boundary(n) {
        n -= 1;
    }
    &name[..n]
}

/// The names an advertisement answers for: (instance, target) as labels.
struct Names {
    instance: Vec<Vec<u8>>,
    target: Vec<Vec<u8>>,
    service: Vec<Vec<u8>>,
}

/// A domain name as its labels.
type Name = Vec<Vec<u8>>;

fn labels(parts: &[&str]) -> Vec<Vec<u8>> {
    parts.iter().map(|p| p.as_bytes().to_vec()).collect()
}

fn service_labels() -> Vec<Vec<u8>> {
    labels(&SERVICE.split('.').collect::<Vec<_>>())
}

impl Names {
    fn of(ad: &Ad) -> Names {
        let service = service_labels();
        let mut instance = vec![label(&ad.name).as_bytes().to_vec()];
        instance.extend(service.iter().cloned());
        let t = target_label(&ad.name);
        Names { instance, target: labels(&[&t, "local"]), service }
    }
}

// ---------------------------------------------------------------- encoding

fn put16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_name(out: &mut Vec<u8>, name: &[Vec<u8>]) {
    for l in name {
        out.push(l.len() as u8);
        out.extend_from_slice(l);
    }
    out.push(0);
}

/// A resource record with its data written by `rdata`.
#[cfg(test)]
fn put_rr(out: &mut Vec<u8>, name: &[Vec<u8>], ty: u16, class: u16, ttl: u32, rdata: impl FnOnce(&mut Vec<u8>)) {
    rr(out, |o| put_name(o, name), ty, class, ttl, rdata)
}

/// A resource record whose owner name `owner` writes.
fn rr(out: &mut Vec<u8>, owner: impl FnOnce(&mut Vec<u8>), ty: u16, class: u16, ttl: u32, rdata: impl FnOnce(&mut Vec<u8>)) {
    owner(out);
    put16(out, ty);
    put16(out, class);
    out.extend_from_slice(&ttl.to_be_bytes());
    let at = out.len();
    put16(out, 0);
    rdata(out);
    let n = (out.len() - at - 2) as u16;
    out[at..at + 2].copy_from_slice(&n.to_be_bytes());
}

/// A compression pointer to the name at `at`.
fn put_ptr(out: &mut Vec<u8>, at: usize) {
    put16(out, 0xc000 | at as u16);
}

/// A label, then a pointer to the rest of the name at `at`.
fn put_label_ptr(out: &mut Vec<u8>, label: &[u8], at: usize) {
    out.push(label.len() as u8);
    out.extend_from_slice(label);
    put_ptr(out, at);
}

/// The query a browser sends: PTR `_bedside._tcp.local`.
pub fn query(id: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    put16(&mut out, id);
    out.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    put_name(&mut out, &service_labels());
    put16(&mut out, T_PTR);
    put16(&mut out, C_IN);
    out
}

/// The answer to a query: PTR, SRV, TXT and A. `legacy`: the query's id
/// and question section, for an answer to a legacy unicast query (which
/// repeats them, with short TTLs and no cache-flush bits).
fn answer(ad: &Ad, names: &Names, ip: Ipv4Addr, legacy: Option<(u16, u16, &[u8])>) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    let (id, qd, qs) = legacy.unwrap_or((0, 0, &[]));
    put16(&mut out, id);
    // a response, authoritative
    put16(&mut out, 0x8400);
    put16(&mut out, qd);
    put16(&mut out, 4);
    put16(&mut out, 0);
    put16(&mut out, 0);
    out.extend_from_slice(qs);
    let (ttl_s, ttl_u, flush) = if legacy.is_some() { (TTL_LEGACY, TTL_LEGACY, 0) } else { (TTL_SHARED, TTL_UNIQUE, C_TOP) };
    // names are written once and pointed to after (RFC 1035, 4.1.4):
    // the service in the PTR, the instance in its data, the target in the
    // SRV's ("local" is the service's last label)
    let svc_at = out.len();
    let local_at = svc_at + names.service[..2].iter().map(|l| l.len() + 1).sum::<usize>();
    let mut inst_at = 0;
    rr(
        &mut out,
        |o| put_name(o, &names.service),
        T_PTR,
        C_IN,
        ttl_s,
        |o| {
            inst_at = o.len();
            put_label_ptr(o, &names.instance[0], svc_at);
        },
    );
    let mut target_at = 0;
    rr(
        &mut out,
        |o| put_ptr(o, inst_at),
        T_SRV,
        C_IN | flush,
        ttl_u,
        |o| {
            put16(o, 0); // priority
            put16(o, 0); // weight
            put16(o, ad.port);
            target_at = o.len();
            put_label_ptr(o, &names.target[0], local_at);
        },
    );
    rr(
        &mut out,
        |o| put_ptr(o, inst_at),
        T_TXT,
        C_IN | flush,
        ttl_s,
        |o| {
            for kv in [format!("proto={}", ad.proto), format!("auth={}", u8::from(ad.auth))] {
                o.push(kv.len() as u8);
                o.extend_from_slice(kv.as_bytes());
            }
        },
    );
    rr(&mut out, |o| put_ptr(o, target_at), T_A, C_IN | flush, ttl_u, |o| o.extend_from_slice(&ip.octets()));
    out
}

// ---------------------------------------------------------------- decoding

/// A message being read; every read is bounds-checked.
struct Rd<'a> {
    b: &'a [u8],
    at: usize,
}

impl Rd<'_> {
    fn u16(&mut self) -> Option<u16> {
        let v = self.b.get(self.at..self.at + 2)?;
        self.at += 2;
        Some(u16::from_be_bytes([v[0], v[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(((self.u16()? as u32) << 16) | self.u16()? as u32)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        (self.at + n <= self.b.len()).then(|| self.at += n)
    }
    /// A name (following compression pointers) as its labels.
    fn name(&mut self) -> Option<Vec<Vec<u8>>> {
        let (end, name) = read_name(self.b, self.at)?;
        self.at = end;
        Some(name)
    }
}

/// The name at `at`: (the offset after it where it starts, its labels).
/// Pointers may only go back, at most 32 of them; at most 255 bytes.
fn read_name(b: &[u8], mut at: usize) -> Option<(usize, Vec<Vec<u8>>)> {
    let mut out = Vec::new();
    let mut end = None;
    let (mut jumps, mut len) = (0, 0usize);
    loop {
        let n = *b.get(at)? as usize;
        if n == 0 {
            return Some((end.unwrap_or(at + 1), out));
        }
        if n & 0xc0 == 0xc0 {
            let to = ((n & 0x3f) << 8) | *b.get(at + 1)? as usize;
            if to >= at || jumps >= 32 {
                return None;
            }
            end.get_or_insert(at + 2);
            jumps += 1;
            at = to;
            continue;
        }
        if n & 0xc0 != 0 {
            return None;
        }
        len += n + 1;
        if len > 255 {
            return None;
        }
        out.push(b.get(at + 1..at + 1 + n)?.to_vec());
        at += 1 + n;
    }
}

fn same(a: &[Vec<u8>], b: &[Vec<u8>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// A record of a message: (name, type, class, ttl, rdata start, rdata length).
struct Rr {
    name: Vec<Vec<u8>>,
    ty: u16,
    ttl: u32,
    at: usize,
    len: usize,
}

fn read_rr(r: &mut Rd) -> Option<Rr> {
    let name = r.name()?;
    let ty = r.u16()?;
    let _class = r.u16()?;
    let ttl = r.u32()?;
    let len = r.u16()? as usize;
    let at = r.at;
    r.skip(len)?;
    Some(Rr { name, ty, ttl, at, len })
}

/// What a query asks of an advertisement.
#[derive(Debug, PartialEq, Eq)]
struct Asks {
    id: u16,
    /// questions: their count and bytes (for a legacy unicast answer)
    qd: u16,
    q_end: usize,
    /// a question has the QU bit (answer by unicast)
    unicast: bool,
}

/// A query this advertisement answers: one of its questions names the
/// service (PTR), its instance (SRV, TXT) or its target (A), and the
/// query does not already list our PTR among its known answers.
fn asks(msg: &[u8], names: &Names) -> Option<Asks> {
    let mut r = Rd { b: msg, at: 0 };
    let id = r.u16()?;
    let flags = r.u16()?;
    // a query, standard opcode
    if flags & 0xf800 != 0 {
        return None;
    }
    let (qd, an) = (r.u16()?, r.u16()?);
    r.skip(4)?;
    let (mut hit, mut unicast) = (false, false);
    for _ in 0..qd {
        let name = r.name()?;
        let (ty, class) = (r.u16()?, r.u16()?);
        let any = ty == T_ANY;
        if (same(&name, &names.service) && (ty == T_PTR || any))
            || (same(&name, &names.instance) && (ty == T_SRV || ty == T_TXT || any))
            || (same(&name, &names.target) && (ty == T_A || any))
        {
            hit = true;
            unicast |= class & C_TOP != 0;
        }
    }
    let q_end = r.at;
    // known-answer suppression: the asker has our PTR with over half its TTL
    for _ in 0..an {
        let rr = read_rr(&mut r)?;
        if rr.ty == T_PTR && same(&rr.name, &names.service) && rr.ttl >= TTL_SHARED / 2 {
            let (_, target) = read_name(msg, rr.at)?;
            if same(&target, &names.instance) {
                return None;
            }
        }
    }
    hit.then_some(Asks { id, qd, q_end, unicast })
}

/// The daemons in an answer from `src`. A host named only by its PTR (no
/// SRV in the same message) is skipped.
pub fn parse_answer(msg: &[u8], src: SocketAddrV4) -> Vec<Found> {
    parse_answer_opt(msg, src).unwrap_or_default()
}

fn parse_answer_opt(msg: &[u8], src: SocketAddrV4) -> Option<Vec<Found>> {
    let mut r = Rd { b: msg, at: 0 };
    r.skip(2)?;
    let flags = r.u16()?;
    if flags & 0x8000 == 0 {
        return None;
    }
    let qd = r.u16()?;
    let n = r.u16()? as usize + r.u16()? as usize + r.u16()? as usize;
    for _ in 0..qd {
        r.name()?;
        r.skip(4)?;
    }
    let service = service_labels();
    let mut ptrs: Vec<Vec<Vec<u8>>> = Vec::new();
    let mut srv: Vec<(Name, u16, Name)> = Vec::new();
    let mut txt: Vec<(Vec<Vec<u8>>, Vec<u8>)> = Vec::new();
    let mut a: Vec<(Vec<Vec<u8>>, Ipv4Addr)> = Vec::new();
    for _ in 0..n.min(64) {
        let Some(rr) = read_rr(&mut r) else { break };
        let data = &msg[rr.at..rr.at + rr.len];
        match rr.ty {
            T_PTR if same(&rr.name, &service) => {
                if let Some((_, inst)) = read_name(msg, rr.at) {
                    ptrs.push(inst);
                }
            }
            T_SRV if rr.len >= 7 => {
                if let Some((_, target)) = read_name(msg, rr.at + 6) {
                    srv.push((rr.name, u16::from_be_bytes([data[4], data[5]]), target));
                }
            }
            T_TXT => txt.push((rr.name, data.to_vec())),
            T_A if rr.len == 4 => a.push((rr.name, Ipv4Addr::new(data[0], data[1], data[2], data[3]))),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for inst in ptrs {
        // NAME._bedside._tcp.local
        if inst.len() != service.len() + 1 || !same(&inst[1..], &service) {
            continue;
        }
        let Some((_, port, target)) = srv.iter().find(|(n, ..)| same(n, &inst)) else { continue };
        let ip = a.iter().find(|(n, _)| same(n, target)).map_or(*src.ip(), |(_, ip)| *ip);
        let (mut proto, mut auth) = (0, true);
        if let Some((_, t)) = txt.iter().find(|(n, _)| same(n, &inst)) {
            let mut i = 0;
            while i < t.len() {
                let l = t[i] as usize;
                let kv = t.get(i + 1..i + 1 + l).unwrap_or(&[]);
                i += 1 + l;
                match kv.split(|&c| c == b'=').collect::<Vec<_>>().as_slice() {
                    [b"proto", v] => proto = std::str::from_utf8(v).ok().and_then(|v| v.parse().ok()).unwrap_or(0),
                    [b"auth", v] => auth = *v != b"0",
                    _ => {}
                }
            }
        }
        let name: String = String::from_utf8_lossy(&inst[0]).chars().filter(|c| !c.is_control()).collect();
        if name.is_empty() || *port == 0 {
            continue;
        }
        out.push(Found { name, addr: SocketAddrV4::new(ip, *port), proto, auth });
    }
    Some(out)
}

// ---------------------------------------------------------------- sockets

/// The IPv4 addresses of this machine's interfaces (loopback last).
fn interfaces() -> Vec<Ipv4Addr> {
    let mut v: Vec<Ipv4Addr> = crate::sys::ipv4_addrs().iter().filter_map(|(_, a)| a.parse().ok()).collect();
    v.sort_by_key(|a: &Ipv4Addr| a.is_loopback());
    v.dedup();
    v
}

/// The address of this machine that reaches `dst` (no packet is sent).
fn local_ip_toward(dst: Ipv4Addr) -> Option<Ipv4Addr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((dst, 9)).ok()?;
    match s.local_addr().ok()? {
        SocketAddr::V4(a) if !a.ip().is_unspecified() => Some(*a.ip()),
        _ => None,
    }
}

/// A UDP socket on port 5353 shared with the system's responder
/// (SO_REUSEADDR, and SO_REUSEPORT where it exists).
#[cfg(unix)]
fn shared_socket(port: u16) -> io::Result<UdpSocket> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain socket calls on a descriptor we own; on error it is
    // closed by the UdpSocket we wrap it in first.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let sock = UdpSocket::from_raw_fd(fd);
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let one: libc::c_int = 1;
        let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        for opt in [libc::SO_REUSEADDR, libc::SO_REUSEPORT] {
            if libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&one as *const libc::c_int).cast(), len) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let mut sa: libc::sockaddr_in = std::mem::zeroed();
        sa.sin_family = libc::AF_INET as libc::sa_family_t;
        sa.sin_port = port.to_be();
        #[cfg(target_os = "macos")]
        {
            sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
        }
        if libc::bind(fd, (&sa as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(sock)
    }
}

#[cfg(windows)]
use crate::win::net::shared_udp as shared_socket;

/// Send multicast from `sock` out of the interface with address `ip`.
#[cfg(unix)]
fn set_multicast_if(sock: &UdpSocket, ip: Ipv4Addr) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let a = libc::in_addr { s_addr: u32::from_ne_bytes(ip.octets()) };
    // SAFETY: IP_MULTICAST_IF takes a struct in_addr.
    let r = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&a as *const libc::in_addr).cast(),
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        )
    };
    if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(windows)]
use crate::win::net::set_multicast_if;

// ---------------------------------------------------------------- browse

/// Ask the local network for daemons: a query out of every IPv4
/// interface, again after a second, answers read for `wait_ms`. At most
/// `max` daemons, the first answer for each name kept.
pub fn browse(wait_ms: u64, max: usize) -> io::Result<Vec<Found>> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    let _ = sock.set_multicast_ttl_v4(255);
    let _ = sock.set_multicast_loop_v4(true);
    let ifs = interfaces();
    // the id only has to differ from other queries now and then
    let q = query((crate::sys::mono_ns() >> 10) as u16);
    let send = |sock: &UdpSocket| {
        let mut sent = false;
        for ip in &ifs {
            if set_multicast_if(sock, *ip).is_ok() {
                sent |= sock.send_to(&q, (GROUP, PORT)).is_ok();
            }
        }
        // no interface took it: the default route's
        if !sent {
            let _ = sock.send_to(&q, (GROUP, PORT));
        }
    };
    send(&sock);
    let t0 = crate::sys::mono_ns();
    let until = t0 + wait_ms * 1_000_000;
    let mut resent = wait_ms < 1500;
    let mut out: Vec<Found> = Vec::new();
    let mut buf = [0u8; 9000];
    loop {
        let now = crate::sys::mono_ns();
        if now >= until || out.len() >= max {
            break;
        }
        if !resent && now >= t0 + 1_000_000_000 {
            resent = true;
            send(&sock);
        }
        let left = (until - now).min(if resent { u64::MAX } else { t0 + 1_000_000_000 - now }).max(1_000_000);
        sock.set_read_timeout(Some(Duration::from_nanos(left)))?;
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
            // Windows: an ICMP error from an earlier send; anything else: go on
            Err(_) => continue,
        };
        let SocketAddr::V4(src) = src else { continue };
        for f in parse_answer(&buf[..n], src) {
            if out.len() < max && !out.iter().any(|o| o.name.eq_ignore_ascii_case(&f.name)) {
                out.push(f);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- advertise

/// A running advertisement: answering until dropped.
pub struct Responder {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// How often the responder looks for new interfaces to join the group on
/// (a laptop changing networks), and wakes to see whether it should stop.
const REJOIN_NS: u64 = 30_000_000_000;
const WAKE: Duration = Duration::from_secs(5);

/// Start answering queries for `ad` on a thread of its own. Err: the
/// socket could not be bound (the daemon goes on without it).
pub fn advertise(ad: Ad) -> io::Result<Responder> {
    advertise_on(ad, PORT, WAKE)
}

fn advertise_on(ad: Ad, port: u16, wake: Duration) -> io::Result<Responder> {
    let sock = shared_socket(port)?;
    sock.set_read_timeout(Some(wake))?;
    let _ = sock.set_multicast_ttl_v4(255);
    let _ = sock.set_multicast_loop_v4(true);
    let stop = Arc::new(AtomicBool::new(false));
    let st = stop.clone();
    let thread = std::thread::Builder::new().name("discovery".into()).stack_size(128 * 1024).spawn(move || respond(sock, ad, &st))?;
    Ok(Responder { stop, thread: Some(thread) })
}

fn respond(sock: UdpSocket, ad: Ad, stop: &AtomicBool) {
    let names = Names::of(&ad);
    let mut joined: Vec<Ipv4Addr> = Vec::new();
    let mut nets: Vec<(Ipv4Addr, Ipv4Addr)> = Vec::new();
    let mut next_join = 0u64;
    let (mut sec, mut sent_in_sec, mut last_mcast_ns) = (0u64, 0u32, 0u64);
    let mut buf = [0u8; 9000];
    while !stop.load(Ordering::Relaxed) {
        let now = crate::sys::mono_ns();
        if now >= next_join {
            next_join = now + REJOIN_NS;
            let ifs = interfaces();
            for ip in &ifs {
                if !joined.contains(ip) && sock.join_multicast_v4(&GROUP, ip).is_ok_or_in_use() {
                    joined.push(*ip);
                }
            }
            // gone: its membership went with it
            joined.retain(|ip| ifs.contains(ip));
            nets = crate::sys::ipv4_nets();
        }
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => continue,
            Err(_) => {
                // e.g. Windows' ICMP reports: not worth a busy loop
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let SocketAddr::V4(src) = src else { continue };
        // only the local link: a query sent to port 5353 from another
        // subnet (the socket takes unicast too) is not answered
        if !on_link(*src.ip(), &nets) {
            continue;
        }
        let Some(q) = asks(&buf[..n], &names) else { continue };
        let now = crate::sys::mono_ns();
        if now / 1_000_000_000 != sec {
            sec = now / 1_000_000_000;
            sent_in_sec = 0;
        }
        if sent_in_sec >= REPLIES_PER_S {
            continue;
        }
        // a legacy unicast query (not from port 5353) is answered to its
        // port with its id and questions; a QU question by unicast; else
        // to the group, at most once a second
        let legacy = src.port() != PORT;
        let to = if legacy || q.unicast { SocketAddrV4::new(*src.ip(), src.port()) } else { SocketAddrV4::new(GROUP, PORT) };
        if to.ip().is_multicast() {
            if now.saturating_sub(last_mcast_ns) < 1_000_000_000 {
                continue;
            }
            last_mcast_ns = now;
        }
        // the interface facing the asker sends the answer; the A record
        // names the listener's own address when it is bound to one
        let face = local_ip_toward(*src.ip());
        let Some(ip) = ad.ip.or(face) else { continue };
        let qs = &buf[12..q.q_end];
        let pkt = answer(&ad, &names, ip, legacy.then_some((q.id, q.qd, qs)));
        if to.ip().is_multicast() {
            let _ = set_multicast_if(&sock, face.unwrap_or(ip));
        }
        if sock.send_to(&pkt, to).is_ok() {
            sent_in_sec += 1;
        }
    }
}

/// `ip` is this machine or on the subnet of one of its interfaces.
fn on_link(ip: Ipv4Addr, nets: &[(Ipv4Addr, Ipv4Addr)]) -> bool {
    let i = u32::from(ip);
    ip.is_loopback() || nets.iter().any(|&(a, m)| u32::from(a) & u32::from(m) == i & u32::from(m))
}

/// Joining a group the socket already joined (on that interface) is fine.
trait JoinOk {
    fn is_ok_or_in_use(&self) -> bool;
}

impl JoinOk for io::Result<()> {
    fn is_ok_or_in_use(&self) -> bool {
        match self {
            Ok(()) => true,
            Err(e) => e.kind() == io::ErrorKind::AddrInUse,
        }
    }
}

/// The advertisement for a daemon whose TCP listeners are bound to
/// `bound` (their real addresses, so a port 0 is the one assigned): the
/// first IPv4 one that is not loopback. An IPv6 wildcard is passed over:
/// whether it takes IPv4 too depends on the system (IPV6_V6ONLY). Err (the
/// reason) when there is none.
pub fn ad_for(d: &crate::config::Discovery, bound: &[SocketAddr], auth: bool) -> Result<Ad, String> {
    let pick = bound.iter().find_map(|a| match a.ip() {
        std::net::IpAddr::V4(ip) if ip.is_loopback() || a.port() == 0 => None,
        std::net::IpAddr::V4(ip) => Some((a.port(), (!ip.is_unspecified()).then_some(ip))),
        std::net::IpAddr::V6(_) => None,
    });
    let Some((port, ip)) = pick else {
        return Err("[discovery] advertise = true, but no TCP listener has an IPv4 address beyond loopback (discovery is IPv4 only; listen on 0.0.0.0 or an IPv4 address): not advertised".into());
    };
    let name = if d.name.is_empty() { crate::sys::hostname() } else { d.name.clone() };
    Ok(Ad { name, port, proto: crate::proto::VERSION, auth, ip })
}

// ---------------------------------------------------------------- the config

/// How a found daemon relates to this machine and its config.
#[derive(Debug, PartialEq, Eq)]
pub enum Known {
    /// this machine (the local socket already shows it)
    Local,
    /// the `[hosts]` entry of this name (same name, case ignored, or the
    /// same address)
    Configured(String),
    /// not in the config: the token spec it would be read with ("" = none)
    New(String),
}

/// What `f` is to the config: this machine, a `[hosts]` entry, or new
/// (with the token it would use: its key file `[discovery] keys/NAME` when
/// that exists, else `[discovery] token`).
pub fn known(cfg: &crate::config::Config, f: &Found, local: &[Ipv4Addr]) -> Known {
    if f.addr.ip().is_loopback() || local.contains(f.addr.ip()) {
        return Known::Local;
    }
    let addr = f.addr.to_string();
    let alias = safe_name(&f.name);
    if let Some(h) = cfg.hosts.iter().find(|h| h.name.eq_ignore_ascii_case(&f.name) || h.name.eq_ignore_ascii_case(&alias) || h.addr == addr) {
        return Known::Configured(h.name.clone());
    }
    // a daemon with auth off is read without one (a token that does not
    // load would stop the connection before it learns that)
    Known::New(if f.auth { token_for(&cfg.discovery, &f.name) } else { String::new() })
}

/// An advertised name as a file name and a `[hosts]` key: letters, digits,
/// '.', '_' and '-' kept, anything else '_', at most 63 bytes, and never
/// starting with '.' (so never "." or "..").
pub fn safe_name(name: &str) -> String {
    let mut s: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).take(63).collect();
    if s.is_empty() || s.starts_with('.') {
        s.insert(0, '_');
    }
    s
}

/// The key file a found host's token is read from: `keys/NAME` (NAME as
/// `safe_name` writes it).
pub fn key_path(d: &crate::config::Discovery, name: &str) -> std::path::PathBuf {
    d.keys.join(safe_name(name))
}

/// The token spec for a found host named `name`.
pub fn token_for(d: &crate::config::Discovery, name: &str) -> String {
    let p = key_path(d, name);
    if p.is_file() { format!("file:{}", p.display()) } else { d.token.clone() }
}

/// This machine's IPv4 addresses (to tell itself apart).
pub fn local_ips() -> Vec<Ipv4Addr> {
    interfaces()
}

/// `p` with the home directory written `~`.
pub fn tilde(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    let home = crate::sys::home();
    match s.strip_prefix(&home) {
        // "~/" (what config::expand reads back), also on Windows
        Some(rest) if !home.is_empty() && rest.starts_with(['/', '\\']) => format!("~/{}", &rest[1..]),
        _ => s,
    }
}

/// The name to give this machine's token on a found host (`bedside token
/// add NAME`): its host name when that is a valid token name.
pub fn client_name() -> String {
    let me = crate::sys::hostname();
    if crate::auth::valid_name(&me) { me } else { "this-client".into() }
}

/// How to give a found host a token: on it, `bedside token add CLIENT`,
/// and the line it prints saved as its key file here.
pub fn token_hint(d: &crate::config::Discovery, name: &str) -> [String; 2] {
    let path = tilde(&key_path(d, name));
    [format!("on it: bedside token add {}", client_name()), format!("save the line it prints in {path}")]
}

/// `bedside discover`: the daemons that answer on the local network, what
/// each is to the config, and how to add the new ones.
pub fn report(cfg: &crate::config::Config, as_json: bool) -> io::Result<()> {
    let found = browse(BROWSE_MS, MAX_FOUND)?;
    let local = local_ips();
    let rows: Vec<(&Found, Known)> = found.iter().map(|f| (f, known(cfg, f, &local))).collect();
    let mut o = String::new();
    if as_json {
        o.push('[');
        for (i, (f, k)) in rows.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            o += "{\"name\":";
            crate::json::write_str(&mut o, &f.name);
            o += &format!(",\"addr\":\"{}\",\"proto\":{},\"auth\":{}", f.addr, f.proto, f.auth);
            match k {
                Known::Local => o += ",\"local\":true",
                Known::Configured(n) => {
                    o += ",\"configured\":";
                    crate::json::write_str(&mut o, n);
                }
                Known::New(t) => o += &format!(",\"token\":{}", !t.is_empty()),
            }
            o.push('}');
        }
        o += "]\n";
        return crate::report::write_out(&o);
    }
    if rows.is_empty() {
        crate::elog!(
            "no daemon answered within {} s (a daemon answers with [discovery] advertise = true and a TCP listener on the network; multicast must reach this machine)",
            BROWSE_MS / 1000
        );
        return Ok(());
    }
    let nw = rows.iter().map(|(f, _)| f.name.chars().count()).max().unwrap_or(4).max(4);
    o += &format!("{:<nw$}  {:<21}  {:>5}  {:<5}  HERE\n", "NAME", "ADDRESS", "PROTO", "AUTH");
    for (f, k) in &rows {
        let here = match k {
            Known::Local => "this machine".to_string(),
            Known::Configured(n) => format!("[hosts] {n}"),
            Known::New(t) if !t.is_empty() => format!("new, token {}", t.strip_prefix("file:").map_or(t.clone(), |p| tilde(std::path::Path::new(p)))),
            Known::New(_) if !f.auth => "new, no token needed".into(),
            Known::New(_) => "new, no token".into(),
        };
        o += &format!("{:<nw$}  {:<21}  {:>5}  {:<5}  {here}\n", f.name, f.addr.to_string(), f.proto, if f.auth { "token" } else { "off" });
    }
    let me = client_name();
    for (f, k) in &rows {
        let Known::New(t) = k else { continue };
        // the key: the name as a file name has it, which the config reads
        // back whatever the name holds ('#', '=', quotes)
        let key = safe_name(&f.name);
        let line = |tok: &str| {
            if tok.is_empty() { format!("{key} = \"{}\"", f.addr) } else { format!("{key} = {{ addr = \"{}\", token = \"{tok}\" }}", f.addr) }
        };
        o.push('\n');
        if t.is_empty() && f.auth {
            let path = tilde(&key_path(&cfg.discovery, &f.name));
            o += &format!("{}: on it, run `bedside token add {me}`; save the line it prints in {path} (mode 0600),\n", f.name);
            o += &format!("  and the fleet view (with [discovery] browse) reads it; or add it to [hosts]:\n  {}\n", line(&format!("file:{path}")));
        } else {
            let tok = t.strip_prefix("file:").map_or(t.clone(), |p| format!("file:{}", tilde(std::path::Path::new(p))));
            o += &format!("{}: to keep it in the fleet without discovery, add to [hosts]:\n  {}\n", f.name, line(&tok));
        }
    }
    crate::report::write_out(&o)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ad() -> Ad {
        Ad { name: "gpu-box".into(), port: 7777, proto: 3, auth: true, ip: None }
    }
    const SRC: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 20), 5353);

    #[test]
    fn an_answer_decodes_to_what_was_advertised() {
        let a = ad();
        let n = Names::of(&a);
        let pkt = answer(&a, &n, Ipv4Addr::new(10, 0, 0, 5), None);
        let f = parse_answer(&pkt, SRC);
        assert_eq!(f, vec![Found { name: "gpu-box".into(), addr: "10.0.0.5:7777".parse().unwrap(), proto: 3, auth: true }]);
        // auth off, a legacy answer repeats the question
        let a = Ad { auth: false, name: "nás box".into(), ..ad() };
        let n = Names::of(&a);
        let q = query(0x1234);
        let asked = asks(&q, &n).unwrap();
        assert_eq!((asked.id, asked.qd, asked.unicast), (0x1234, 1, false));
        let pkt = answer(&a, &n, Ipv4Addr::new(10, 0, 0, 6), Some((asked.id, asked.qd, &q[12..asked.q_end])));
        assert_eq!(&pkt[..2], &[0x12, 0x34]);
        let f = parse_answer(&pkt, SRC);
        assert_eq!(f, vec![Found { name: "nás box".into(), addr: "10.0.0.6:7777".parse().unwrap(), proto: 3, auth: false }]);
        // the target is a plain host label
        assert_eq!(target_label("nás box"), "n-s-box-bedside");
    }

    #[test]
    fn the_answer_holds_nothing_but_name_port_version_and_auth() {
        let a = ad();
        let pkt = answer(&a, &Names::of(&a), Ipv4Addr::new(10, 0, 0, 5), None);
        let txt = String::from_utf8_lossy(&pkt);
        assert!(txt.contains("proto=3") && txt.contains("auth=1") && txt.contains("gpu-box"));
        // 4 records, nothing more
        assert_eq!(&pkt[4..12], &[0, 0, 0, 4, 0, 0, 0, 0]);
        assert!(pkt.len() < 160, "{}", pkt.len());
    }

    #[test]
    fn queries_for_other_services_and_answers_are_ignored() {
        let a = ad();
        let n = Names::of(&a);
        // another service
        let mut q = Vec::new();
        q.extend_from_slice(&[0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        put_name(&mut q, &labels(&["_http", "_tcp", "local"]));
        put16(&mut q, T_PTR);
        put16(&mut q, C_IN);
        assert!(asks(&q, &n).is_none());
        // an answer is not a query
        let pkt = answer(&a, &n, Ipv4Addr::LOCALHOST, None);
        assert!(asks(&pkt, &n).is_none());
        // a query for the instance's SRV with the QU bit
        let mut q = Vec::new();
        q.extend_from_slice(&[0, 2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        put_name(&mut q, &n.instance);
        put16(&mut q, T_SRV);
        put16(&mut q, C_IN | C_TOP);
        assert_eq!(asks(&q, &n).map(|a| a.unicast), Some(true));
        // a query is not an answer
        assert!(parse_answer(&q, SRC).is_empty());
    }

    #[test]
    fn a_query_that_knows_the_answer_is_not_answered() {
        let a = ad();
        let n = Names::of(&a);
        let mut q = query(7);
        q[7] = 1; // one known answer
        put_rr(&mut q, &n.service, T_PTR, C_IN, TTL_SHARED, |o| put_name(o, &n.instance));
        assert!(asks(&q, &n).is_none());
        // with little TTL left it is answered again
        let mut q = query(7);
        q[7] = 1;
        put_rr(&mut q, &n.service, T_PTR, C_IN, 10, |o| put_name(o, &n.instance));
        assert!(asks(&q, &n).is_some());
    }

    #[test]
    fn compressed_names_are_followed_and_loops_refused() {
        // an answer as mDNSResponder writes it: the instance and target
        // point back into the PTR's name
        let mut m = vec![0, 0, 0x84, 0, 0, 0, 0, 3, 0, 0, 0, 0];
        let svc_at = m.len();
        put_name(&mut m, &labels(&["_bedside", "_tcp", "local"]));
        put16(&mut m, T_PTR);
        put16(&mut m, C_IN);
        m.extend_from_slice(&4500u32.to_be_bytes());
        put16(&mut m, 6);
        let inst_at = m.len();
        m.extend_from_slice(&[3, b'n', b'a', b's', 0xc0, svc_at as u8]);
        m.extend_from_slice(&[0xc0, inst_at as u8]);
        put16(&mut m, T_SRV);
        put16(&mut m, C_IN | C_TOP);
        m.extend_from_slice(&120u32.to_be_bytes());
        put16(&mut m, 6 + 6);
        m.extend_from_slice(&[0, 0, 0, 0, 0x1e, 0x61]);
        let tgt_at = m.len();
        // "nas" then "local" (the service name's last label)
        m.extend_from_slice(&[3, b'n', b'a', b's', 0xc0, (svc_at + 1 + 8 + 1 + 4) as u8]);
        m.extend_from_slice(&[0xc0, tgt_at as u8]);
        put16(&mut m, T_A);
        put16(&mut m, C_IN);
        m.extend_from_slice(&120u32.to_be_bytes());
        put16(&mut m, 4);
        m.extend_from_slice(&[192, 168, 1, 30]);
        let f = parse_answer(&m, SRC);
        // no TXT: auth assumed, version unknown
        assert_eq!(f, vec![Found { name: "nas".into(), addr: "192.168.1.30:7777".parse().unwrap(), proto: 0, auth: true }]);
        // a pointer to itself, or forward
        assert!(read_name(&[0xc0, 0], 0).is_none());
        assert!(read_name(&[0xc0, 2, 0], 0).is_none());
        // without an A record the sender's address is used
        let a = ad();
        let mut pkt = answer(&a, &Names::of(&a), Ipv4Addr::new(10, 0, 0, 5), None);
        pkt[7] = 3; // drop the A record from the count
        assert_eq!(parse_answer(&pkt, SRC)[0].addr, "192.168.1.20:7777".parse().unwrap());
    }

    #[test]
    fn garbage_never_panics() {
        let a = ad();
        let n = Names::of(&a);
        let good = answer(&a, &n, Ipv4Addr::LOCALHOST, None);
        let mut x = 0x2545_f491_u32;
        for len in 0..good.len() {
            let _ = parse_answer(&good[..len], SRC);
            let _ = asks(&good[..len], &n);
        }
        for _ in 0..2000 {
            let mut m = good.clone();
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let i = x as usize % m.len();
                m[i] = (x >> 8) as u8;
            }
            let _ = parse_answer(&m, SRC);
            let _ = asks(&m, &n);
        }
    }

    #[test]
    fn the_advertisement_follows_the_listener() {
        let mut d = crate::config::Discovery::default();
        let sa = |v: &[&str]| v.iter().map(|a| a.parse::<SocketAddr>().unwrap()).collect::<Vec<_>>();
        assert!(ad_for(&d, &[], true).is_err());
        assert!(ad_for(&d, &sa(&["127.0.0.1:7777"]), true).is_err(), "loopback only");
        let a = ad_for(&d, &sa(&["127.0.0.1:7777", "0.0.0.0:7788"]), false).unwrap();
        assert_eq!((a.port, a.ip, a.auth, a.proto), (7788, None, false, crate::proto::VERSION));
        d.name = "box".into();
        let a = ad_for(&d, &sa(&["192.168.1.5:7777"]), true).unwrap();
        assert_eq!((a.name.as_str(), a.ip), ("box", Some(Ipv4Addr::new(192, 168, 1, 5))));
        assert!(ad_for(&d, &sa(&["[fd00::1]:7777"]), true).is_err(), "IPv6 only");
        // a later IPv4 listener is found past IPv6 ones; a v6 wildcard is
        // passed over (it may be IPv6 only)
        assert_eq!(ad_for(&d, &sa(&["[fd00::1]:7777", "[::]:7799", "0.0.0.0:7788"]), true).unwrap().port, 7788);
        assert!(ad_for(&d, &sa(&["[::]:7799"]), true).is_err());
    }

    #[test]
    fn only_the_local_link_is_answered() {
        let nets = [(Ipv4Addr::new(192, 168, 1, 20), Ipv4Addr::new(255, 255, 255, 0)), (Ipv4Addr::new(100, 86, 204, 19), Ipv4Addr::BROADCAST)];
        assert!(on_link(Ipv4Addr::new(192, 168, 1, 96), &nets));
        assert!(on_link(Ipv4Addr::LOCALHOST, &nets));
        assert!(on_link(Ipv4Addr::new(100, 86, 204, 19), &nets));
        assert!(!on_link(Ipv4Addr::new(192, 168, 2, 96), &nets));
        assert!(!on_link(Ipv4Addr::new(100, 86, 204, 20), &nets), "a /32 (a tailnet) is no link");
        assert!(!on_link(Ipv4Addr::new(8, 8, 8, 8), &[]));
    }

    #[test]
    fn names_become_safe_file_names_and_config_keys() {
        assert_eq!(safe_name("gpu-box"), "gpu-box");
        assert_eq!(safe_name("nás box"), "n_s_box");
        assert_eq!(safe_name("rack#1=\"x\""), "rack_1__x_");
        assert_eq!(safe_name(".."), "_..");
        assert_eq!(safe_name(""), "_");
        assert_eq!(safe_name(&"x".repeat(100)).len(), 63);
        // the [hosts] line it makes reads back (TCP hosts need the net feature)
        let mut c = crate::config::Config::default();
        crate::config::apply(&mut c, &format!("[hosts]\n{} = \"192.0.2.1:7777\"\n", safe_name("rack#1 = \"a\""))).unwrap();
        if cfg!(feature = "net") {
            assert_eq!((c.hosts[0].name.as_str(), c.hosts[0].addr.as_str()), ("rack_1____a_", "192.0.2.1:7777"));
        }
        // a key file for an odd name, and none for a daemon with auth off
        let d = crate::config::Discovery { keys: "/k".into(), token: "env:T".into(), ..Default::default() };
        assert!(key_path(&d, "nás box").ends_with("n_s_box"));
        let cfg = crate::config::Config { discovery: d, ..Default::default() };
        let f = Found { name: "open".into(), addr: "192.0.2.9:7777".parse().unwrap(), proto: 3, auth: false };
        assert_eq!(known(&cfg, &f, &[]), Known::New(String::new()));
        assert_eq!(known(&cfg, &Found { auth: true, ..f }, &[]), Known::New("env:T".into()));
    }

    /// A responder and a browser on this machine, over multicast on the
    /// group's real port when the platform lets both share it; skipped
    /// (with a note) where it does not (no multicast route, a firewall,
    /// an exclusive mDNS socket).
    #[test]
    fn a_browse_finds_a_responder_on_this_machine() {
        let name = format!("bedside-test-{}-{}", std::process::id(), crate::sys::mono_ns() % 100_000);
        let ad = Ad { name: name.clone(), port: 47999, proto: 3, auth: true, ip: None };
        let r = match advertise_on(ad, PORT, Duration::from_millis(200)) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("skipped: cannot share UDP port {PORT}: {e}");
                return;
            }
        };
        // the responder joins the group as its thread starts
        std::thread::sleep(Duration::from_millis(300));
        let found = browse(1500, MAX_FOUND).unwrap_or_default();
        drop(r);
        match found.iter().find(|f| f.name == name) {
            Some(f) => assert_eq!((f.addr.port(), f.proto, f.auth), (47999, 3, true)),
            None => eprintln!("skipped: no multicast loopback here ({} other daemons answered)", found.len()),
        }
    }
}
