//! Daemon wire protocol (read-only). See docs/PROTOCOL.md.
//!
//! Frame: u32 LE length N, then N bytes: u8 type, payload. All integers LE.
//! Strings (str16): u16 LE length + bytes.
pub mod query;

use bedside_core::codec::{Corrupt, Put, Reader};
use bedside_core::sys::{AsRawFd, LocalStream, RawFd};
pub use query::{Agg, QueryResult, SeriesResult};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub const MAX_FRAME: u32 = 16 << 20;
pub const MAX_REQUEST: u32 = 1 << 20;
/// 2: TCP authentication (`a`/`A`, `h`/`K`; see bedside::auth)
/// 3: the history query is `c`, answered by `C` (packed buckets), or by
/// `R` when that is no larger; `q` is gone
pub const VERSION: u32 = 3;
/// Most buckets one query may ask for.
pub const MAX_BUCKETS: u64 = 200_000;
/// Default TCP port of bedside.
pub const PORT_DEFAULT: u16 = 7777;
pub const NONE: i32 = i32::MIN;

/// A connection to a TCP address without the `net` feature.
pub const NO_NET: &str = "this bedside was built without the net feature (no TCP connections or remote hosts)";

pub mod req {
    pub const INFO: u8 = b'i';
    pub const SUBSCRIBE: u8 = b's';
    /// history: the answer is `C`, or `R` when that is no larger
    pub const QUERY: u8 = b'c';
    pub const JOBS: u8 = b'j';
    pub const JOB_SERIES: u8 = b'k';
    /// u8 sort key, u16 rows: top processes (answer `P`, text)
    pub const PROCS: u8 = b'p';
    /// no payload: sensor list (answer `N`, text)
    pub const SENSORS: u8 = b'n';
    /// i64 since, u8 flags: coding agents (answer `G`, JSON)
    pub const AGENTS: u8 = b'g';
    /// no payload: re-read `[retention]` and `[budget]` from the daemon's
    /// config file (answer `O`, text). Local socket or pipe only: a TCP
    /// client gets `E` "LocalOnly".
    pub const RELOAD: u8 = b'l';
}

/// `g` flags: leave out session ids, paths, branches and titles.
pub const AGENTS_NO_DETAILS: u8 = 1;
/// `g` flag: add `periods` (per-kind totals for today, yesterday, the last
/// 7 and 30 days); daemons without it answer as before
pub const AGENTS_PERIODS: u8 = 2;
/// `g` flags: leave a kind of token out of the rates (tokens per minute
/// and the graphs). An older daemon ignores them and counts every kind.
pub const AGENTS_SKIP_INPUT: u8 = 0x10;
pub const AGENTS_SKIP_CACHED: u8 = 0x20;
pub const AGENTS_SKIP_OUTPUT: u8 = 0x40;
pub const AGENTS_SKIP: u8 = AGENTS_SKIP_INPUT | AGENTS_SKIP_CACHED | AGENTS_SKIP_OUTPUT;

pub mod resp {
    pub const INFO: u8 = b'I';
    pub const DIRECTORY: u8 = b'D';
    pub const LIVE: u8 = b'L';
    pub const RESULT: u8 = b'R';
    pub const COMPACT: u8 = b'C';
    pub const JOBS: u8 = b'J';
    pub const ERR: u8 = b'E';
    pub const PROCS: u8 = b'P';
    pub const SENSORS: u8 = b'N';
    pub const AGENTS: u8 = b'G';
    pub const RELOADED: u8 = b'O';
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
#[cfg(any(test, feature = "test-util"))]
pub fn encode_result(b: &mut Vec<u8>, res: &QueryResult) {
    encode_result_raw(b, res, None)
}

/// The header `R` and `C` share: start, step, bucket count, tier, number
/// of series.
fn write_result_head(b: &mut Vec<u8>, res: &QueryResult) {
    b.i64le(res.start);
    b.u32le(res.step);
    b.u32le(res.nb as u32);
    str16(b, &res.tier);
    b.u16le(res.series.len() as u16);
}

/// What starts each series in `R` and `C`: its name (the request's raw
/// bytes when given, so a name that is not UTF-8 is echoed back) and its
/// scale (0 goes out as 1).
fn write_series_head(b: &mut Vec<u8>, s: &SeriesResult, raw: Option<&[u8]>) {
    bytes16(b, raw.unwrap_or(s.name.as_bytes()));
    b.u32le(if s.scale == 0 { 1 } else { s.scale });
}

/// As `encode_result`, with each series named by the request's raw bytes.
pub fn encode_result_raw(b: &mut Vec<u8>, res: &QueryResult, raw: Option<&[&[u8]]>) {
    let at = begin(b, resp::RESULT);
    write_result_head(b, res);
    for (i, s) in res.series.iter().enumerate() {
        write_series_head(b, s, raw.and_then(|r| r.get(i)).copied());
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

/// The size of the `R` frame for `res` (type and payload, no length).
fn result_len(res: &QueryResult, raw: Option<&[&[u8]]>) -> usize {
    let names: usize = res.series.iter().enumerate().map(|(i, s)| raw.and_then(|r| r.get(i)).map_or(s.name.len(), |r| r.len())).sum();
    1 + 8 + 4 + 4 + 2 + res.tier.len() + 2 + names + res.series.len() * (2 + 4 + res.nb * 16)
}

/// Answer a query (`c`, `k`): a `C` frame, or the `R` frame when that is
/// not larger (so no answer exceeds the size `check_query` allows for `R`).
///
/// `C` has the header of `R`; each series is str16 name, u32 scale, u32 len,
/// then `len` bytes: for each bucket with data, varint count of empty
/// buckets before it, varint n, svarint avg minus the previous such
/// bucket's avg (0 before the first), svarint avg - min, svarint max - avg;
/// then the varint count of trailing empty buckets, if any.
pub fn encode_result_compact(b: &mut Vec<u8>, res: &QueryResult, raw: Option<&[&[u8]]>) {
    let at = begin(b, resp::COMPACT);
    write_result_head(b, res);
    for (i, s) in res.series.iter().enumerate() {
        write_series_head(b, s, raw.and_then(|r| r.get(i)).copied());
        let len_at = b.len();
        b.u32le(0);
        let mut empty = 0u64;
        let mut prev = 0i64;
        for a in &s.aggs {
            let bk = Bucket::of(a);
            if bk.n <= 0 {
                empty += 1;
                continue;
            }
            b.varint(empty);
            empty = 0;
            b.varint(bk.n as u64);
            let avg = bk.avg as i64;
            b.svarint(avg - prev);
            b.svarint(avg - bk.min as i64);
            b.svarint(bk.max as i64 - avg);
            prev = avg;
        }
        if empty > 0 {
            b.varint(empty);
        }
        let len = (b.len() - len_at - 4) as u32;
        b[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
    }
    if b.len() - at - 4 > result_len(res, raw) {
        b.truncate(at);
        encode_result_raw(b, res, raw);
        return;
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
    // no series means no bytes to check `nb` against, and clients loop over
    // 0..nb: a daemon never sends more than a query may ask for
    if nb as u64 > MAX_BUCKETS {
        return Err(Corrupt);
    }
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

/// Decode a `C` frame (see `encode_result_compact`).
pub fn decode_compact(payload: &[u8]) -> Result<RFrame, Corrupt> {
    let mut r = Reader::new(payload);
    let start = r.i64le()?;
    let step = r.u32le()?;
    let nb = r.u32le()?;
    if nb as u64 > MAX_BUCKETS {
        return Err(Corrupt);
    }
    let nb_us = nb as usize;
    let tier = read_str16(&mut r)?.to_string();
    let ns = r.u16le()?;
    // gaps expand to empty buckets without costing wire bytes, so bound the
    // total the way check_query bounds the answer on the server: the 'R'
    // form of the same result (16 bytes a bucket) must fit in one frame
    if ns as u64 * nb as u64 > MAX_FRAME as u64 / 16 {
        return Err(Corrupt);
    }
    let mut series = Vec::with_capacity(ns as usize);
    let empty = Bucket { n: 0, min: NONE, avg: NONE, max: NONE };
    let i32_of = |v: Option<i64>| v.and_then(|v| i32::try_from(v).ok()).ok_or(Corrupt);
    for _ in 0..ns {
        let name = read_str16(&mut r)?.to_string();
        let scale = r.u32le()?;
        let len = r.u32le()? as usize;
        let mut br = Reader::new(r.take(len)?);
        let mut b = Vec::with_capacity(nb_us);
        let mut prev = 0i64;
        while b.len() < nb_us {
            let gap = br.varint()?;
            if gap > (nb_us - b.len()) as u64 {
                return Err(Corrupt);
            }
            b.resize(b.len() + gap as usize, empty);
            if b.len() == nb_us {
                break;
            }
            let n = br.varint()?;
            if n == 0 || n > i32::MAX as u64 {
                return Err(Corrupt);
            }
            let avg = i32_of(prev.checked_add(br.svarint()?))?;
            let min = i32_of((avg as i64).checked_sub(br.svarint()?))?;
            let max = i32_of((avg as i64).checked_add(br.svarint()?))?;
            prev = avg as i64;
            b.push(Bucket { n: n as i32, min, avg, max });
        }
        if br.rest() != 0 {
            return Err(Corrupt);
        }
        series.push(RSeries { name, scale, b });
    }
    Ok(RFrame { start, step, nb, tier, series })
}

/// Decode the answer to a query: `R` or `C`.
pub fn decode_any(ty: u8, payload: &[u8]) -> Result<RFrame, Corrupt> {
    match ty {
        resp::RESULT => decode_result(payload),
        resp::COMPACT => decode_compact(payload),
        _ => Err(Corrupt),
    }
}

/// A history query frame (`c`).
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
    encode_agents_days(b, since, flags, 0);
}

/// With `AGENTS_PERIODS`, `days` > 0 adds the period of the last `days`
/// days (named "<days>d"); an older daemon ignores it.
pub fn encode_agents_days(b: &mut Vec<u8>, since: i64, flags: u8, days: u16) {
    let at = begin(b, req::AGENTS);
    b.i64le(since);
    b.push(flags);
    if days > 0 {
        b.u16le(days);
    }
    end(b, at);
}

pub fn encode_jobs(b: &mut Vec<u8>, since: i64) {
    encode_jobs_flags(b, since, 0);
}

/// `j` flags: with `JOBS_GROUPS`, the finished jobs since `since` come
/// summed by label (`groups`) instead of one by one; a daemon that
/// advertises `job_groups=1` in its info understands it.
pub const JOBS_GROUPS: u8 = 1;

pub fn encode_jobs_flags(b: &mut Vec<u8>, since: i64, flags: u8) {
    let at = begin(b, req::JOBS);
    b.i64le(since);
    if flags != 0 {
        b.push(flags);
    }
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

/// Split "host:port" (IPv6 in brackets); the port defaults to `default_port`.
pub fn split_host_port(addr: &str, default_port: u16) -> (String, u16) {
    if let Some(rest) = addr.strip_prefix('[')
        && let Some(close) = rest.find(']')
    {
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
    if !bedside_core::sys::sane_time(start) || !bedside_core::sys::sane_time(stop) || stop <= start {
        return Err("BadRange");
    }
    let span = (stop - start) as u64;
    let step = step.max(1) as u64;
    // the answer holds the rounded-up count (QueryResult::new), and clients
    // refuse an answer of more than MAX_BUCKETS
    let nb = span.div_ceil(step);
    if nb > MAX_BUCKETS {
        return Err("BadRange");
    }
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
    if bedside_core::sys::is_socket_path(path) {
        return LocalStream::connect(path).map(Stream::Local);
    }
    if !cfg!(feature = "net") {
        return Err(io::Error::new(io::ErrorKind::Unsupported, NO_NET));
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
    let mut pfd = [bedside_core::sys::pollfd(fd, bedside_core::sys::POLLIN)];
    let r = bedside_core::sys::poll(&mut pfd, timeout_ms);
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

    /// Read more bytes (wait up to timeout_ms). Ok(false) at EOF; Corrupt
    /// when the next frame claims a length over `MAX_FRAME` (the callers'
    /// drain loops stop at the first frame they cannot take, so without this
    /// a peer could make the buffer grow for as long as it keeps sending).
    pub fn fill(&mut self, timeout_ms: i32) -> Result<bool, ConnError> {
        if self.start > 0 {
            if self.start == self.inbuf.len() {
                self.inbuf.clear();
            } else {
                self.inbuf.drain(..self.start);
            }
            self.start = 0;
        }
        frame_size(&self.inbuf, MAX_FRAME as usize)?;
        if !wait_readable(self.fd(), timeout_ms)? {
            return Err(ConnError::Timeout);
        }
        match self.stream.read(&mut self.read_buf[..]) {
            Ok(0) => Ok(false),
            Ok(k) => {
                self.inbuf.extend_from_slice(&self.read_buf[..k]);
                frame_size(&self.inbuf, MAX_FRAME as usize)?;
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted || e.kind() == io::ErrorKind::WouldBlock => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    /// Wait for a frame of type `want` (skipping live frames); returns its payload.
    pub fn await_frame(&mut self, want: u8, timeout_ms: i32) -> Result<Vec<u8>, ConnError> {
        self.await_any(&[want], timeout_ms).map(|(_, p)| p)
    }

    /// Wait for a frame of any type in `want`; returns its type and payload.
    pub fn await_any(&mut self, want: &[u8], timeout_ms: i32) -> Result<(u8, Vec<u8>), ConnError> {
        loop {
            while let Some((ty, p)) = self.poll_frame()? {
                if want.contains(&ty) {
                    return Ok((ty, p));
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

    type Plain = Vec<(String, u32, Vec<(i32, i32, i32, i32)>)>;

    fn buckets(f: &RFrame) -> Plain {
        f.series.iter().map(|s| (s.name.clone(), s.scale, s.b.iter().map(|b| (b.n, b.min, b.avg, b.max)).collect())).collect()
    }

    /// `C` decodes to the same buckets as `R`: leading, inner and trailing
    /// empty buckets, negative and extreme values, an unknown series.
    #[test]
    fn compact_frame_matches_result_frame() {
        let mut res = QueryResult::new(&["cpu", "t", "gone"], 1000, 1200, 10, "raw");
        res.series[0].scale = 10;
        for (i, v) in [(2, 5), (2, 9), (3, 7), (7, -40), (12, 1000), (13, 1000), (19, 3)] {
            res.series[0].aggs[i].add_raw(v);
        }
        res.series[1].scale = 1;
        for (i, a) in res.series[1].aggs.iter_mut().enumerate() {
            a.add_raw(if i % 2 == 0 { i32::MAX as i64 } else { NONE as i64 + 1 });
        }
        let (mut r, mut c) = (Vec::new(), Vec::new());
        encode_result(&mut r, &res);
        encode_result_compact(&mut c, &res, None);
        assert_eq!(c[4], b'C');
        let n = u32::from_le_bytes(c[..4].try_into().unwrap()) as usize;
        assert_eq!(n + 4, c.len());
        let (fr, fc) = (decode_result(&r[5..]).unwrap(), decode_any(c[4], &c[5..]).unwrap());
        assert_eq!((fc.start, fc.step, fc.nb, fc.tier.as_str()), (fr.start, fr.step, fr.nb, fr.tier.as_str()));
        assert_eq!(buckets(&fc), buckets(&fr));
    }

    /// A dense series of far-apart values packs worse than `R`: the answer
    /// is then `R`, so it is never larger than `check_query` allows.
    #[test]
    fn compact_falls_back_to_result_when_larger() {
        let mut res = QueryResult::new(&["x"], 0, 40, 1, "raw");
        res.series[0].scale = 1;
        // 17 bytes a bucket: gap, n, avg step, avg - min, max - avg
        let hi = i32::MAX as i64;
        for (i, a) in res.series[0].aggs.iter_mut().enumerate() {
            *a = Agg { n: hi, min: -hi, max: hi, sum: if i % 2 == 0 { hi } else { -hi } as f64 * hi as f64 };
        }
        let mut c = Vec::new();
        encode_result_compact(&mut c, &res, None);
        assert_eq!(c[4], b'R');
        let mut r = Vec::new();
        encode_result(&mut r, &res);
        assert_eq!(c, r);
    }

    #[test]
    fn compact_frame_rejects_corrupt_input() {
        let mut res = QueryResult::new(&["cpu"], 1000, 1100, 10, "raw");
        res.series[0].aggs[3].add_raw(5);
        let mut c = Vec::new();
        encode_result_compact(&mut c, &res, None);
        let p = &c[5..];
        for cut in 0..p.len() {
            assert!(decode_compact(&p[..cut]).is_err(), "cut at {cut}");
        }
        // too many buckets claimed
        let mut big = p.to_vec();
        big[12..16].copy_from_slice(&(MAX_BUCKETS as u32 + 1).to_le_bytes());
        assert!(decode_compact(&big).is_err());
        // a gap past the end, then trailing bytes
        // header 23 bytes, then "cpu" str16, scale, len: the body is
        // gap 3, n, avg, avg - min, max - avg, trailing gap 6
        let body = 23 + 5 + 4 + 4;
        assert_eq!(&p[body..], [3, 1, 10, 0, 0, 6]);
        let mut gap = p.to_vec();
        gap[body] = 11;
        assert!(decode_compact(&gap).is_err());
        // a series body with a byte after its last bucket
        let mut extra = p.to_vec();
        extra[body - 4..body].copy_from_slice(&7u32.to_le_bytes());
        extra.push(0);
        assert!(decode_compact(&extra).is_err());
    }

    /// A hostile daemon: 65535 series of one gap of 200k buckets each is about
    /// 13 bytes a series on the wire but 210 GB decoded. It must be refused
    /// before any bucket is allocated, while the largest answer check_query
    /// lets the server send still decodes.
    #[test]
    fn compact_frame_rejects_bucket_bomb() {
        fn frame(ns: u16, nb: u32) -> Vec<u8> {
            let mut b = Vec::new();
            b.i64le(0);
            b.u32le(1);
            b.u32le(nb);
            str16(&mut b, "raw");
            b.u16le(ns);
            for _ in 0..ns {
                str16(&mut b, "x");
                b.u32le(1);
                let mut body = Vec::new();
                body.varint(nb as u64);
                b.u32le(body.len() as u32);
                b.extend_from_slice(&body);
            }
            b
        }
        let bomb = frame(u16::MAX, MAX_BUCKETS as u32);
        assert!(bomb.len() < 1 << 20);
        assert!(decode_compact(&bomb).is_err());
        // the most check_query allows for 5 one-letter series still decodes
        let names = ["a"; 5];
        let nb = ((MAX_FRAME as u64 - 24) / 5 / (2 + 1 + 4 + 16)).min(MAX_BUCKETS) as u32;
        assert!(check_query(0, nb as i64, 1, &names).is_ok());
        let ok = decode_compact(&frame(5, nb)).unwrap();
        assert_eq!(ok.series.len(), 5);
        assert!(ok.series.iter().all(|s| s.b.len() == nb as usize && s.b.iter().all(|b| b.n == 0)));
    }

    /// Regression: an `R` frame with no series and a bucket count of 4e9 (23
    /// bytes from a hostile daemon) decoded, and the TUI's history fill and
    /// the fleet's `on_result` then looped 4e9 times.
    #[test]
    fn result_frame_refuses_more_buckets_than_a_query_may_ask_for() {
        let mut b = Vec::new();
        b.i64le(0);
        b.u32le(1);
        b.u32le(u32::MAX);
        str16(&mut b, "raw");
        b.u16le(0);
        assert!(decode_result(&b).is_err());
        b[12..16].copy_from_slice(&(MAX_BUCKETS as u32 + 1).to_le_bytes());
        assert!(decode_result(&b).is_err());
        b[12..16].copy_from_slice(&(MAX_BUCKETS as u32).to_le_bytes());
        assert_eq!(decode_result(&b).unwrap().nb as u64, MAX_BUCKETS);
    }

    /// Fuzz the answer decoders as the chunk fuzzers do: random and mutated
    /// `R` and `C` payloads never panic, and whatever decodes is consistent
    /// (every series holds `nb` buckets, `nb` within the query limit), so
    /// clients may index and loop over it.
    #[test]
    fn fuzz_result_decoders() {
        let mut res = QueryResult::new(&["cpu", "mem.used", "g"], 1000, 1300, 10, "raw");
        for (i, v) in [(0, 5), (3, -9), (4, 1 << 20), (29, 7)] {
            res.series[0].aggs[i].add_raw(v);
            res.series[1].aggs[29 - i].add_raw(v);
        }
        let (mut r, mut c) = (Vec::new(), Vec::new());
        encode_result(&mut r, &res);
        encode_result_compact(&mut c, &res, None);
        assert_eq!((r[4], c[4]), (resp::RESULT, resp::COMPACT));
        let seeds = [r[5..].to_vec(), c[5..].to_vec()];
        let mut rng = bedside_core::codec::Rng(0xF1EE7);
        let mut decoded = 0;
        for i in 0..100_000u32 {
            let base = &seeds[(i % 2) as usize];
            let mut p = base.clone();
            if rng.below(8) == 0 {
                p = (0..rng.below(64)).map(|_| rng.next() as u8).collect();
            } else {
                for _ in 0..1 + rng.below(4) {
                    let k = rng.below(p.len().max(1) as u64) as usize;
                    match rng.below(5) {
                        0 if k < p.len() => p[k] = rng.next() as u8,
                        // bucket count and series count, the fields that size allocations
                        1 if p.len() >= 16 => p[12 + rng.below(4) as usize] = rng.next() as u8,
                        2 if p.len() >= 23 => p[21 + rng.below(2) as usize] = rng.next() as u8,
                        3 => p.truncate(k),
                        _ => p.insert(k.min(p.len()), rng.next() as u8),
                    }
                }
            }
            for ty in [resp::RESULT, resp::COMPACT] {
                if let Ok(f) = decode_any(ty, &p) {
                    decoded += 1;
                    assert!(f.nb as u64 <= MAX_BUCKETS);
                    assert!(f.series.iter().all(|s| s.b.len() == f.nb as usize));
                    assert!(f.series.len() as u64 * f.nb as u64 <= MAX_FRAME as u64 / 16);
                }
            }
        }
        assert!(decoded > 1000, "the mutations should still decode sometimes ({decoded})");
    }

    #[test]
    fn frame_sizes() {
        assert!(matches!(frame_size(&[3, 0, 0], 9), Ok(None)));
        assert!(matches!(frame_size(&[3, 0, 0, 0, 1, 2], 9), Ok(None)));
        assert!(matches!(frame_size(&[3, 0, 0, 0, 1, 2, 3, 4], 9), Ok(Some(7))));
        assert!(matches!(frame_size(&[0, 0, 0, 0], 9), Err(ConnError::Corrupt)));
        assert!(matches!(frame_size(&[10, 0, 0, 0], 9), Err(ConnError::Corrupt)));
    }

    /// Regression: a peer that announced a frame over `MAX_FRAME` and kept
    /// sending made the TUI and fleet buffers grow without end (their drain
    /// loops stop quietly at a frame they cannot take, and `fill` kept
    /// appending). `fill` now reports Corrupt, which every caller treats as
    /// a lost connection.
    #[test]
    fn fill_refuses_an_oversized_frame_instead_of_buffering_it() {
        let (a, b) = LocalStream::pair().unwrap();
        let mut cn = Conn::new(Stream::Local(b));
        let mut peer = Stream::Local(a);
        // good frames first, then a length past the limit and junk after it
        let mut data = Vec::new();
        simple(&mut data, resp::INFO);
        simple(&mut data, resp::LIVE);
        data.extend_from_slice(&(MAX_FRAME + 1).to_le_bytes());
        data.extend_from_slice(&[0x55; 1000]);
        peer.write_all(&data).unwrap();
        // the good frames are delivered ...
        let mut got = Vec::new();
        loop {
            match cn.fill(1000) {
                Ok(true) => {}
                Err(ConnError::Corrupt) => break,
                other => panic!("{other:?}"),
            }
            while let Ok(Some((ty, _))) = cn.poll_frame() {
                got.push(ty);
            }
        }
        assert_eq!(got, [resp::INFO, resp::LIVE]);
        // ... and every later fill refuses, without buffering what follows
        peer.write_all(&[0x55; 2000]).unwrap();
        for _ in 0..3 {
            assert!(matches!(cn.fill(1000), Err(ConnError::Corrupt)));
        }
        assert!(cn.inbuf.len() < 4 + 1000 + 2000, "{} bytes buffered", cn.inbuf.len());
        // a zero length too
        let (a, b) = LocalStream::pair().unwrap();
        let mut cn = Conn::new(Stream::Local(b));
        Stream::Local(a).write_all(&[0, 0, 0, 0, 9]).unwrap();
        assert!(matches!(cn.fill(1000), Err(ConnError::Corrupt)));
    }

    #[test]
    fn host_port() {
        assert_eq!(split_host_port("100.1.2.3:7788", 7777), ("100.1.2.3".into(), 7788));
        assert_eq!(split_host_port("nas.example", 7777), ("nas.example".into(), 7777));
        assert_eq!(split_host_port("[::1]:9", 7777), ("::1".into(), 9));
        assert_eq!(split_host_port("::1", 7777), ("::1".into(), 7777));
    }

    /// The exact bytes of an `R` and a `C` frame (raw names, a scale of 0,
    /// empty and trailing empty buckets), so a refactor of the encoders
    /// cannot change what goes on the wire.
    #[test]
    fn result_frames_are_byte_for_byte_stable() {
        let mut res = QueryResult::new(&["cpu", "mem.used", "x"], 1000, 1080, 10, "1m");
        res.series[0].scale = 10;
        for v in [55, 65, -3] {
            res.series[0].aggs[1].add_raw(v);
        }
        res.series[0].aggs[5].add_raw(1 << 40);
        res.series[1].scale = 1;
        res.series[1].aggs[0].add_raw(7);
        let raw: [&[u8]; 3] = [b"cpu", b"\xff\xfe", b"x"];
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let mut r = Vec::new();
        encode_result_raw(&mut r, &res, Some(&raw));
        let mut c = Vec::new();
        encode_result_compact(&mut c, &res, Some(&raw));
        let mut c2 = Vec::new();
        encode_result_compact(&mut c2, &res, None);
        assert_eq!(
            hex(&r),
            "af01000052e8030000000000000a000000080000000200316d030003006370750a0000000000000000000080000000800000008003000000fdffffff270000004100000000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008001000000ffffff7fffffff7fffffff7f00000000000000800000008000000080000000000000008000000080000000800200fffe010000000100000007000000070000000700000000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008000000000000000800000008000000080010078010000000000000000000080000000800000008000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008000000000000000800000008000000080000000000000008000000080000000800000000000000080000000800000008000000000000000800000008000000080"
        );
        assert_eq!(
            hex(&c),
            "5100000043e8030000000000000a000000080000000200316d030003006370750a0000000f00000001034e54340301b0ffffff0f0000020200fffe010000000600000000010e000007010078010000000100000008"
        );
        assert_eq!(
            hex(&c2),
            "5700000043e8030000000000000a000000080000000200316d030003006370750a0000000f00000001034e54340301b0ffffff0f00000208006d656d2e75736564010000000600000000010e000007010078010000000100000008"
        );
    }
}
