//! Daemon wire protocol (read-only). See docs/PROTOCOL.md.
//!
//! Frame: u32 LE length N, then N bytes: u8 type, payload. All integers LE.
//! Strings (str16): u16 LE length + bytes.
use crate::codec::{Corrupt, Put, Reader};
use crate::store::{Agg, QueryResult};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use crate::sys::{AsRawFd, RawFd, LocalStream};
use std::time::Duration;

pub const MAX_FRAME: u32 = 16 << 20;
pub const MAX_REQUEST: u32 = 1 << 20;
/// 2: TCP authentication (`a`/`A`, `h`/`K`; see crate::auth)
pub const VERSION: u32 = 2;
/// Default TCP port of bedside.
pub const PORT_DEFAULT: u16 = 7777;
pub const NONE: i32 = i32::MIN;

pub mod req {
    pub const INFO: u8 = b'i';
    pub const SUBSCRIBE: u8 = b's';
    pub const QUERY: u8 = b'q';
    pub const JOBS: u8 = b'j';
    pub const JOB_SERIES: u8 = b'k';
    /// u8 sort key, u16 rows: top processes (answer `P`, text)
    pub const PROCS: u8 = b'p';
    /// no payload: sensor list (answer `N`, text)
    pub const SENSORS: u8 = b'n';
    /// i64 since, u8 flags: coding agents (answer `G`, JSON)
    pub const AGENTS: u8 = b'g';
}

/// `g` flags: leave out session ids, paths, branches and titles.
pub const AGENTS_NO_DETAILS: u8 = 1;

pub mod resp {
    pub const INFO: u8 = b'I';
    pub const DIRECTORY: u8 = b'D';
    pub const LIVE: u8 = b'L';
    pub const RESULT: u8 = b'R';
    pub const JOBS: u8 = b'J';
    pub const ERR: u8 = b'E';
    pub const PROCS: u8 = b'P';
    pub const SENSORS: u8 = b'N';
    pub const AGENTS: u8 = b'G';
}

/// Start a frame of `ty` in `b`; returns the offset to pass to `end`.
pub fn begin(b: &mut Vec<u8>, ty: u8) -> usize {
    let at = b.len();
    b.u32le(0);
    b.push(ty);
    at
}

pub fn end(b: &mut [u8], at: usize) {
    let n = (b.len() - at - 4) as u32;
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
}

/// A complete frame with an empty payload.
pub fn simple(b: &mut Vec<u8>, ty: u8) {
    let at = begin(b, ty);
    end(b, at);
}

pub fn str16(b: &mut Vec<u8>, s: &str) {
    bytes16(b, s.as_bytes())
}

/// str16 of raw bytes (cut at 65535).
fn bytes16(b: &mut Vec<u8>, s: &[u8]) {
    let n = s.len().min(65535);
    b.u16le(n as u16);
    b.extend_from_slice(&s[..n]);
}

pub fn read_str16<'a>(r: &mut Reader<'a>) -> Result<&'a str, Corrupt> {
    let n = r.u16le()? as usize;
    std::str::from_utf8(r.take(n)?).map_err(|_| Corrupt)
}

pub fn clamp32(v: i64) -> i32 {
    v.clamp(i32::MIN as i64 + 1, i32::MAX as i64) as i32
}

/// Encode a query result ('R').
pub fn encode_result(b: &mut Vec<u8>, res: &QueryResult) {
    encode_result_raw(b, res, None)
}

/// As `encode_result`, with each series named by the request's raw bytes.
pub fn encode_result_raw(b: &mut Vec<u8>, res: &QueryResult, raw: Option<&[&[u8]]>) {
    let at = begin(b, resp::RESULT);
    b.i64le(res.start);
    b.u32le(res.step);
    b.u32le(res.nb as u32);
    str16(b, &res.tier);
    b.u16le(res.series.len() as u16);
    for (i, s) in res.series.iter().enumerate() {
        bytes16(b, raw.and_then(|r| r.get(i)).copied().unwrap_or(s.name.as_bytes()));
        b.u32le(if s.scale == 0 { 1 } else { s.scale });
        for a in &s.aggs {
            let bk = Bucket::of(a);
            b.i32le(bk.n);
            b.i32le(bk.min);
            b.i32le(bk.avg);
            b.i32le(bk.max);
        }
    }
    end(b, at);
}

/// Decoded 'R' frame. Values are scaled integers; NONE where n == 0.
#[derive(Clone, Copy, Debug)]
pub struct Bucket {
    pub n: i32,
    /// decoded for completeness; no current client displays bucket minimums
    #[allow(dead_code)]
    pub min: i32,
    pub avg: i32,
    pub max: i32,
}

impl Bucket {
    /// A query bucket as the wire carries it.
    pub fn of(a: &Agg) -> Bucket {
        match a.avg() {
            None => Bucket { n: 0, min: NONE, avg: NONE, max: NONE },
            Some(avg) => Bucket { n: a.n.min(i32::MAX as i64) as i32, min: clamp32(a.min), avg: clamp32(avg.round() as i64), max: clamp32(a.max) },
        }
    }
}

#[derive(Debug)]
pub struct RSeries {
    pub name: String,
    pub scale: u32,
    pub b: Vec<Bucket>,
}

impl RSeries {
    /// Real value of bucket i's average, if it has data.
    pub fn avg(&self, i: usize) -> Option<f64> {
        let bk = self.b.get(i)?;
        if bk.n <= 0 { None } else { Some(bk.avg as f64 / self.scale.max(1) as f64) }
    }
}

#[derive(Debug)]
pub struct RFrame {
    pub start: i64,
    pub step: u32,
    pub nb: u32,
    pub tier: String,
    pub series: Vec<RSeries>,
}

impl RFrame {
    pub fn find(&self, name: &str) -> Option<&RSeries> {
        self.series.iter().find(|s| s.name == name)
    }
    /// Lookup closure over bucket i (real values).
    pub fn at(&self, i: usize) -> impl Fn(&str) -> Option<f64> + '_ {
        move |name| self.find(name).and_then(|s| s.avg(i))
    }

    /// Convert an in-process query result (the file fallback of the CLI).
    pub fn from_result(res: &QueryResult) -> RFrame {
        let series = res
            .series
            .iter()
            .map(|s| RSeries { name: s.name.clone(), scale: if s.scale == 0 { 1 } else { s.scale }, b: s.aggs.iter().map(Bucket::of).collect() })
            .collect();
        RFrame { start: res.start, step: res.step, nb: res.nb as u32, tier: res.tier.clone(), series }
    }
}

/// Decode an 'R' payload (after the type byte).
pub fn decode_result(payload: &[u8]) -> Result<RFrame, Corrupt> {
    let mut r = Reader::new(payload);
    let start = r.i64le()?;
    let step = r.u32le()?;
    let nb = r.u32le()?;
    let tier = read_str16(&mut r)?.to_string();
    let ns = r.u16le()?;
    let mut series = Vec::with_capacity(ns as usize);
    for _ in 0..ns {
        let name = read_str16(&mut r)?.to_string();
        let scale = r.u32le()?;
        if nb as u64 * 16 > r.rest() as u64 {
            return Err(Corrupt);
        }
        let mut b = Vec::with_capacity(nb as usize);
        for _ in 0..nb {
            b.push(Bucket { n: r.i32le()?, min: r.i32le()?, avg: r.i32le()?, max: r.i32le()? });
        }
        series.push(RSeries { name, scale, b });
    }
    Ok(RFrame { start, step, nb, tier, series })
}

pub fn encode_query(b: &mut Vec<u8>, start: i64, stop: i64, step: u32, names: &[&str]) {
    let at = begin(b, req::QUERY);
    b.i64le(start);
    b.i64le(stop);
    b.u32le(step);
    b.u16le(names.len() as u16);
    for n in names {
        str16(b, n);
    }
    end(b, at);
}

pub fn encode_agents(b: &mut Vec<u8>, since: i64, flags: u8) {
    let at = begin(b, req::AGENTS);
    b.i64le(since);
    b.push(flags);
    end(b, at);
}

pub fn encode_jobs(b: &mut Vec<u8>, since: i64) {
    let at = begin(b, req::JOBS);
    b.i64le(since);
    end(b, at);
}

// ---------------------------------------------------------------- streams

/// A connected Unix or TCP stream.
pub enum Stream {
    Local(LocalStream),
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

    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        match self {
            Stream::Local(s) => s.set_nonblocking(nb),
            Stream::Tcp(s) => s.set_nonblocking(nb),
        }
    }

    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(match self {
            Stream::Local(s) => Stream::Local(s.try_clone()?),
            Stream::Tcp(s) => Stream::Tcp(s.try_clone()?),
        })
    }
}

/// `bedside connect --stdio`: carry the protocol between stdin/stdout and the
/// daemon's local socket, so a client can reach a host's daemon over a
/// transport it already has (`ssh HOST bedside connect --stdio`) with no TCP
/// port or token; the transport authenticates and encrypts. Returns when the
/// daemon closes the connection; the end of stdin half-closes it.
pub fn stdio_bridge(socket: &str) -> io::Result<()> {
    let path = socket.strip_prefix("unix:").unwrap_or(socket);
    let daemon = LocalStream::connect(path)
        .map_err(|e| io::Error::new(e.kind(), format!("cannot connect to the daemon at {path}: {e}")))?;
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

/// Split "host:port" (IPv6 in brackets); the port defaults to `default_port`.
pub fn split_host_port(addr: &str, default_port: u16) -> (String, u16) {
    if let Some(rest) = addr.strip_prefix('[')
        && let Some(close) = rest.find(']') {
            let host = &rest[..close];
            let port = rest[close + 1..].strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default_port);
            return (host.to_string(), port);
        }
    match addr.rfind(':') {
        // a bare IPv6 address has several colons and no port
        Some(i) if addr[..i].contains(':') => (addr.to_string(), default_port),
        Some(i) => (addr[..i].to_string(), addr[i + 1..].parse().unwrap_or(default_port)),
        None => (addr.to_string(), default_port),
    }
}

/// Validate a client's query before any arithmetic on it. Every field comes
/// from the socket or the TCP port, so extreme times must not overflow, and
/// the answer must fit in one frame rather than allocate without bound.
/// The CLI applies the same rule when it reads the data files itself.
pub fn check_query<N: AsRef<[u8]>>(start: i64, stop: i64, step: u32, names: &[N]) -> Result<(), &'static str> {
    if !crate::sys::sane_time(start) || !crate::sys::sane_time(stop) || stop <= start {
        return Err("BadRange");
    }
    let span = (stop - start) as u64;
    let step = step.max(1) as u64;
    if span / step > 200_000 {
        return Err("BadRange");
    }
    let nb = span.div_ceil(step);
    // 'R' frame: type, start, step, nb, tier, count, then per series its
    // name, scale and 16 bytes per bucket
    let mut size: u64 = 1 + 8 + 4 + 4 + 2 + 3 + 2;
    for nm in names {
        size += 2 + nm.as_ref().len() as u64 + 4 + nb * 16;
    }
    if size > MAX_FRAME as u64 {
        return Err("TooLarge");
    }
    Ok(())
}


/// Connect to "unix:/path", "/path", "./path" or "host[:port]" (default port 7777).
pub fn connect(addr: &str) -> io::Result<Stream> {
    let path = addr.strip_prefix("unix:").unwrap_or(addr);
    if crate::sys::is_socket_path(path) {
        return LocalStream::connect(path).map(Stream::Local);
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

/// Wait until `fd` is readable or `timeout_ms` passes (-1 = forever).
/// Returns Ok(false) on timeout.
pub fn wait_readable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = [crate::sys::pollfd(fd, crate::sys::POLLIN)];
    let r = crate::sys::poll(&mut pfd, timeout_ms);
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(r > 0)
}

#[derive(Debug)]
pub enum ConnError {
    Io(io::Error),
    Timeout,
    Closed,
    Corrupt,
    Server(String),
    /// the daemon refused our credentials, or we have none it accepts
    Auth(String),
}

impl std::fmt::Display for ConnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnError::Io(e) => write!(f, "{e}"),
            ConnError::Timeout => f.write_str("Timeout"),
            ConnError::Closed => f.write_str("Closed"),
            ConnError::Corrupt => f.write_str("Corrupt"),
            ConnError::Server(s) => write!(f, "server error: {s}"),
            ConnError::Auth(s) => write!(f, "auth failed: {s}"),
        }
    }
}
impl std::error::Error for ConnError {}
impl From<io::Error> for ConnError {
    fn from(e: io::Error) -> Self {
        ConnError::Io(e)
    }
}
impl From<Corrupt> for ConnError {
    fn from(_: Corrupt) -> Self {
        ConnError::Corrupt
    }
}
impl From<ConnError> for io::Error {
    fn from(e: ConnError) -> Self {
        match e {
            ConnError::Io(e) => e,
            ConnError::Auth(s) => io::Error::new(io::ErrorKind::PermissionDenied, format!("auth failed: {s}")),
            other => io::Error::other(other.to_string()),
        }
    }
}

/// Size of the frame at the start of `buf`, its 4-byte length included:
/// None until all of it is buffered; Corrupt when its length is 0 or over
/// `max`.
pub fn frame_size(buf: &[u8], max: usize) -> Result<Option<usize>, ConnError> {
    let Some(h) = buf.first_chunk::<4>() else { return Ok(None) };
    let n = u32::from_le_bytes(*h) as usize;
    if n == 0 || n > max {
        return Err(ConnError::Corrupt);
    }
    Ok((buf.len() >= 4 + n).then_some(4 + n))
}

/// Buffered client connection with frame parsing.
pub struct Conn {
    pub stream: Stream,
    inbuf: Vec<u8>,
    start: usize,
    read_buf: Box<[u8; 65536]>,
}

impl Conn {
    pub fn new(stream: Stream) -> Conn {
        Conn { stream, inbuf: Vec::with_capacity(64 * 1024), start: 0, read_buf: Box::new([0u8; 65536]) }
    }

    pub fn open(addr: &str) -> io::Result<Conn> {
        connect(addr).map(Conn::new)
    }

    pub fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    pub fn send(&mut self, data: &[u8]) -> io::Result<()> {
        self.stream.write_all(data)
    }

    /// The next complete buffered frame (type, payload slice), if any, without allocating.
    pub fn poll_frame_ref(&mut self) -> Result<Option<(u8, &[u8])>, ConnError> {
        let Some(total) = frame_size(&self.inbuf[self.start..], MAX_FRAME as usize)? else { return Ok(None) };
        let s = self.start;
        self.start += total;
        let ty = self.inbuf[s + 4];
        Ok(Some((ty, &self.inbuf[s + 5..s + total])))
    }

    /// Copy the next complete buffered frame's payload into `out`, returning its
    /// type byte (zero allocations once `out` has capacity).
    pub fn poll_frame_into(&mut self, out: &mut Vec<u8>) -> Result<Option<u8>, ConnError> {
        let Some((ty, p)) = self.poll_frame_ref()? else { return Ok(None) };
        out.clear();
        out.extend_from_slice(p);
        Ok(Some(ty))
    }

    /// The next complete buffered frame (type, payload), if any.
    pub fn poll_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>, ConnError> {
        Ok(self.poll_frame_ref()?.map(|(ty, p)| (ty, p.to_vec())))
    }

    /// Read more bytes (wait up to timeout_ms). Ok(false) at EOF.
    pub fn fill(&mut self, timeout_ms: i32) -> Result<bool, ConnError> {
        if self.start > 0 {
            if self.start == self.inbuf.len() {
                self.inbuf.clear();
            } else {
                self.inbuf.drain(..self.start);
            }
            self.start = 0;
        }
        if !wait_readable(self.fd(), timeout_ms)? {
            return Err(ConnError::Timeout);
        }
        match self.stream.read(&mut self.read_buf[..]) {
            Ok(0) => Ok(false),
            Ok(k) => {
                self.inbuf.extend_from_slice(&self.read_buf[..k]);
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted || e.kind() == io::ErrorKind::WouldBlock => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    /// Wait for a frame of type `want` (skipping live frames); returns its payload.
    pub fn await_frame(&mut self, want: u8, timeout_ms: i32) -> Result<Vec<u8>, ConnError> {
        loop {
            while let Some((ty, p)) = self.poll_frame()? {
                if ty == want {
                    return Ok(p);
                }
                if ty == resp::ERR {
                    return Err(ConnError::Server(String::from_utf8_lossy(&p).into()));
                }
            }
            if !self.fill(timeout_ms)? {
                return Err(ConnError::Closed);
            }
        }
    }

    /// Send a request and wait for its response payload.
    pub fn request(&mut self, frame: &[u8], want: u8, timeout_ms: i32) -> Result<Vec<u8>, ConnError> {
        self.send(frame)?;
        self.await_frame(want, timeout_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_frame_round_trip() {
        let mut res = QueryResult::new(&["cpu", "mem.used"], 1000, 1060, 10, "raw");
        res.series[0].scale = 10;
        res.series[0].aggs[0].add_raw(55);
        res.series[0].aggs[0].add_raw(65);
        let mut b = Vec::new();
        encode_result(&mut b, &res);
        let n = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
        assert_eq!(n + 4, b.len());
        assert_eq!(b[4], b'R');
        let f = decode_result(&b[5..]).unwrap();
        assert_eq!(f.nb, 6);
        assert_eq!(f.tier, "raw");
        let cpu = f.find("cpu").unwrap();
        assert_eq!(cpu.scale, 10);
        assert_eq!(cpu.b[0].n, 2);
        assert_eq!(cpu.b[0].avg, 60);
        assert_eq!(cpu.b[1].avg, NONE);
    }

    #[test]
    fn frame_sizes() {
        assert!(matches!(frame_size(&[3, 0, 0], 9), Ok(None)));
        assert!(matches!(frame_size(&[3, 0, 0, 0, 1, 2], 9), Ok(None)));
        assert!(matches!(frame_size(&[3, 0, 0, 0, 1, 2, 3, 4], 9), Ok(Some(7))));
        assert!(matches!(frame_size(&[0, 0, 0, 0], 9), Err(ConnError::Corrupt)));
        assert!(matches!(frame_size(&[10, 0, 0, 0], 9), Err(ConnError::Corrupt)));
    }

    #[test]
    fn host_port() {
        assert_eq!(split_host_port("100.1.2.3:7788", 7777), ("100.1.2.3".into(), 7788));
        assert_eq!(split_host_port("nas.example", 7777), ("nas.example".into(), 7777));
        assert_eq!(split_host_port("[::1]:9", 7777), ("::1".into(), 9));
        assert_eq!(split_host_port("::1", 7777), ("::1".into(), 7777));
    }
}
