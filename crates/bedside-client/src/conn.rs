//! A buffered connection that reads and writes frames: the building block
//! under [`Client`](crate::Client), for programs that drive their own event
//! loop (poll [`Conn::fd`], then [`Conn::fill`] and [`Conn::poll_frame`]).
use crate::transport::{AsRawFd, RawFd, Stream, connect, wait_readable};
use bedside_proto::codec::Corrupt;
use bedside_proto::{MAX_FRAME, resp};
use std::io::{self, Read, Write};

/// Why a request or a connection failed.
#[derive(Debug)]
pub enum ConnError {
    /// the connection or the system failed
    Io(io::Error),
    /// no answer in time
    Timeout,
    /// the daemon closed the connection
    Closed,
    /// a malformed frame or payload
    Corrupt,
    /// the daemon answered `E` with this error name (e.g. `BadRange`)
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
    /// the connection
    pub stream: Stream,
    inbuf: Vec<u8>,
    start: usize,
    read_buf: Box<[u8; 65536]>,
}

impl Conn {
    /// Frames over `stream`.
    pub fn new(stream: Stream) -> Conn {
        Conn { stream, inbuf: Vec::with_capacity(64 * 1024), start: 0, read_buf: Box::new([0u8; 65536]) }
    }

    /// Connect to `addr` ([`connect`]); no handshake (see [`crate::auth::open`]).
    pub fn open(addr: &str) -> io::Result<Conn> {
        connect(addr).map(Conn::new)
    }

    /// The descriptor to poll for input.
    pub fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// Write `data` (whole frames) to the connection.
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
    use crate::transport::LocalStream;
    use bedside_proto::simple;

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
}
