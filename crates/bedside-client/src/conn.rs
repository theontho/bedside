//! A buffered connection that reads and writes frames: the building block
//! under [`Client`](crate::Client), for programs that drive their own event
//! loop (poll [`Conn::fd`], then [`Conn::fill`] and [`Conn::poll_frame`]).
use crate::addr::Addr;
use crate::error::ConnError;
use crate::transport::{AsRawFd, RawFd, Stream, connect, wait_readable};
use bedside_proto::{MAX_FRAME, resp};
use std::io::{self, Read, Write};
use std::time::Duration;

/// Size of the frame at the start of `buf`, its 4-byte length included:
/// None until all of it is buffered; Corrupt when its length is 0 or over
/// `max`. (For bedside itself, no stable API.)
#[doc(hidden)]
pub fn frame_size(buf: &[u8], max: usize) -> Result<Option<usize>, ConnError> {
    let Some(h) = buf.first_chunk::<4>() else { return Ok(None) };
    let n = u32::from_le_bytes(*h) as usize;
    if n == 0 || n > max {
        return Err(ConnError::corrupt("frame length"));
    }
    Ok((buf.len() >= 4 + n).then_some(4 + n))
}

/// What [`Conn::fill`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fill {
    /// bytes arrived (or may have: look with [`Conn::poll_frame`])
    Ready,
    /// the daemon closed the connection
    Eof,
    /// nothing arrived within the timeout
    WouldBlock,
}

/// A handle that cancels a [`Conn`]'s blocking calls from another thread
/// ([`Conn::cancel_handle`]).
pub struct CancelHandle {
    stream: Stream,
    #[cfg(windows)]
    wake: std::sync::Arc<crate::win::net::CancelWake>,
}

impl CancelHandle {
    /// Shut the connection down in both directions: a call blocked on it
    /// (in [`Conn::fill`], a [`Client`](crate::Client) request,
    /// [`Subscription::next`](crate::Subscription::next)) returns at once
    /// with [`ConnError::Closed`] (or an I/O error; over a child process,
    /// [`ConnError::Exited`] if the child ends within 200 ms), and so does
    /// every later one. The connection cannot be used again; open a new one.
    pub fn cancel(&self) -> io::Result<()> {
        let res = self.stream.shutdown_both();
        #[cfg(windows)]
        self.wake.cancel();
        res
    }
}

/// Shrink `inbuf` back down once completely drained if it grew past this
/// threshold (e.g. after a multi-MiB `COMPACT` history reply).
const INBUF_SHRINK_CAP: usize = 64 * 1024;
/// Capacity retained after shrinking an oversized drained `inbuf`.
const INBUF_RETAIN_CAP: usize = 4 * 1024;
/// Stack scratch buffer size used by [`Conn::fill`] (avoids keeping a
/// permanent 64 KiB heap `read_buf` per idle connection).
const READ_BUF_LEN: usize = 16 * 1024;

/// Buffered client connection with frame parsing.
///
/// After an encrypted handshake ([`crate::auth`], with a token)
/// it seals what it sends and opens what it reads: write and read through
/// it ([`Conn::send`], [`Conn::fill`]), not through its stream.
pub struct Conn {
    stream: Stream,
    inbuf: Vec<u8>,
    start: usize,
    /// the encrypted session, once the handshake set one up
    #[cfg(feature = "remote")]
    sec: Option<Box<crate::secure::Channel>>,
    /// how long [`Conn::send`] may wait for room
    write_timeout: Option<Duration>,
    /// what the stream's own write timeout was last set to
    write_set: Option<Option<Duration>>,
    /// Lazily created on the first [`Conn::cancel_handle`] call so Windows
    /// `WSAPoll` wakes immediately on cancel without overhead for connections
    /// that never create a [`CancelHandle`].
    #[cfg(windows)]
    cancel: std::sync::Mutex<Option<std::sync::Arc<crate::win::net::CancelWake>>>,
}

impl Conn {
    /// Frames over `stream`.
    pub fn new(stream: Stream) -> Conn {
        Conn {
            stream,
            inbuf: Vec::new(),
            start: 0,
            #[cfg(feature = "remote")]
            sec: None,
            write_timeout: Some(crate::DEFAULT_TIMEOUT),
            write_set: None,
            #[cfg(windows)]
            cancel: std::sync::Mutex::new(None),
        }
    }

    /// Release `inbuf`'s heap allocation when completely drained (used when
    /// handing a freshly authenticated connection across threads so the
    /// opener worker's allocator arena retains no long-lived buffer).
    #[doc(hidden)]
    pub fn trim_empty_buf(&mut self) {
        if self.start == self.inbuf.len() {
            self.inbuf = Vec::new();
            self.start = 0;
        }
    }

    fn compact_inbuf(&mut self) {
        if self.start == self.inbuf.len() {
            if self.start > 0 {
                self.inbuf.clear();
                self.start = 0;
            }
            if self.inbuf.capacity() > INBUF_SHRINK_CAP {
                self.inbuf.shrink_to(INBUF_RETAIN_CAP);
            }
        } else if self.start > 0 {
            self.inbuf.drain(..self.start);
            self.start = 0;
        }
    }

    /// Whether the connection is encrypted (an encrypted handshake ran on it).
    pub fn is_encrypted(&self) -> bool {
        #[cfg(feature = "remote")]
        return self.sec.is_some();
        #[cfg(not(feature = "remote"))]
        false
    }

    /// From here on, seal what is sent and open what is read with `ch`
    /// (the session [`auth::Handshake::finish`](crate::auth::Handshake::finish)
    /// set up; called for you there). Bytes already read past the
    /// handshake's last frame are the first records.
    #[cfg(feature = "remote")]
    #[doc(hidden)]
    pub fn start_encryption(&mut self, mut ch: crate::secure::Channel) -> Result<(), ConnError> {
        ch.push(&self.inbuf[self.start..]);
        self.inbuf.clear();
        self.start = 0;
        ch.open(&mut self.inbuf, usize::MAX).map_err(|_| ConnError::corrupt("encrypted record"))?;
        self.sec = Some(Box::new(ch));
        frame_size(&self.inbuf, MAX_FRAME as usize)?;
        Ok(())
    }

    /// Connect to `addr` ([`connect`]); no handshake (see [`crate::auth::open`]).
    pub fn open(addr: &Addr) -> io::Result<Conn> {
        connect(addr).map(Conn::new)
    }

    /// [`Conn::open`] with `timeout` bounding the lookup of a TCP host's
    /// name and each connect ([`crate::transport::connect_timeout`]).
    pub fn open_timeout(addr: &Addr, timeout: Option<Duration>) -> io::Result<Conn> {
        crate::transport::connect_timeout(addr, timeout).map(Conn::new)
    }

    /// The stream under it.
    pub fn stream(&self) -> &Stream {
        &self.stream
    }

    /// The stream, for a program that takes it from here (frames already
    /// buffered are dropped; an encrypted connection cannot be used
    /// without its session, which is dropped too).
    pub fn into_stream(self) -> Stream {
        self.stream
    }

    /// A handle that cancels this connection's blocking calls from another
    /// thread; see [`CancelHandle::cancel`].
    pub fn cancel_handle(&self) -> io::Result<CancelHandle> {
        let stream = self.stream.try_clone()?;
        #[cfg(windows)]
        let wake = {
            let mut slot = self.cancel.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(w) = slot.as_ref() {
                std::sync::Arc::clone(w)
            } else {
                let w = std::sync::Arc::new(crate::win::net::CancelWake::new()?);
                *slot = Some(std::sync::Arc::clone(&w));
                w
            }
        };
        Ok(CancelHandle {
            stream,
            #[cfg(windows)]
            wake,
        })
    }

    /// The descriptor to poll for input.
    pub fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// The error for the end of the connection ([`Fill::Eof`]): over a
    /// child process ([`Client::over_command`](crate::Client::over_command))
    /// that has exited, or exits within 200 ms, [`ConnError::Exited`] with
    /// its status; otherwise [`ConnError::Closed`].
    pub fn eof_error(&self) -> ConnError {
        #[cfg(not(test))]
        const CHILD_EOF_WAIT: Duration = Duration::from_millis(200);
        #[cfg(test)]
        const CHILD_EOF_WAIT: Duration = Duration::from_millis(20);
        #[cfg(not(test))]
        const CHILD_EOF_POLL: Duration = Duration::from_millis(5);
        #[cfg(test)]
        const CHILD_EOF_POLL: Duration = Duration::from_millis(2);

        if let Stream::Child(c) = &self.stream {
            let until = std::time::Instant::now() + CHILD_EOF_WAIT;
            loop {
                match c.try_wait() {
                    Ok(Some(st)) => return ConnError::Exited(st),
                    Ok(None) if std::time::Instant::now() < until => std::thread::sleep(CHILD_EOF_POLL),
                    _ => break,
                }
            }
        }
        ConnError::Closed
    }

    /// Write `data` (whole frames) to the connection. A daemon that does
    /// not read for the write timeout ([`Conn::set_write_timeout`]) fails
    /// it with `TimedOut`; part of `data` may be on its way then, so the
    /// connection is shut down and cannot be used again.
    pub fn send(&mut self, data: &[u8]) -> io::Result<()> {
        self.write(data, self.write_timeout)
    }

    /// How long [`Conn::send`] may wait for a daemon that does not read
    /// (default [`DEFAULT_TIMEOUT`](crate::DEFAULT_TIMEOUT); None: no
    /// limit). A request of a [`Client`](crate::Client) waits as long as
    /// for its answer instead.
    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.write_timeout = timeout;
    }

    fn write(&mut self, data: &[u8], timeout: Option<Duration>) -> io::Result<()> {
        // (it fails on a socket that is already closed: so does the write)
        if self.write_set != Some(timeout) && self.stream.set_write_timeout(timeout).is_ok() {
            self.write_set = Some(timeout);
        }
        #[cfg(feature = "remote")]
        let r = match self.sec.as_mut() {
            Some(ch) => {
                let mut wire = Vec::new();
                ch.seal(data, &mut wire)?;
                self.stream.write_all(&wire)
            }
            None => self.stream.write_all(data),
        };
        #[cfg(not(feature = "remote"))]
        let r = self.stream.write_all(data);
        match r {
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                let _ = self.stream.shutdown_both();
                #[cfg(windows)]
                if let Some(wake) = self.cancel.get_mut().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    wake.cancel();
                }
                Err(io::Error::new(io::ErrorKind::TimedOut, "the daemon does not read what is sent to it"))
            }
            r => r,
        }
    }

    /// [`Conn::send`] for a request, waiting at most `timeout` for room: a
    /// write that fails because the other end is gone is
    /// [`ConnError::Exited`] when a child process transport has exited, as
    /// the read would have found; one that finds no room in time is
    /// [`ConnError::Timeout`].
    pub(crate) fn send_req(&mut self, data: &[u8], timeout: Option<Duration>) -> Result<(), ConnError> {
        self.write(data, timeout).map_err(|e| if e.kind() == io::ErrorKind::TimedOut { ConnError::Timeout } else { self.io_error(e) })
    }

    /// The error for a failed read or write: one that says the other end
    /// is gone (a broken pipe, or a reset: a Unix socket closed with unread
    /// data in it resets on Linux) is [`ConnError::Exited`] over a child
    /// that has exited; any other is [`ConnError::Io`].
    fn io_error(&self, e: io::Error) -> ConnError {
        if matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted)
            && let exited @ ConnError::Exited(_) = self.eof_error()
        {
            return exited;
        }
        e.into()
    }

    /// Bytes read but not yet taken as frames (a frame still arriving).
    pub(crate) fn buffered(&self) -> usize {
        self.inbuf.len() - self.start
    }

    /// The length the frame at the head of the buffer claims (type and
    /// payload), once its 4-byte length is in.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn head_len(&self) -> Option<usize> {
        self.inbuf.get(self.start..)?.first_chunk::<4>().map(|h| u32::from_le_bytes(*h) as usize)
    }

    /// The type of the frame still arriving at the head of the buffer, once
    /// its type byte is in.
    pub(crate) fn partial_type(&self) -> Option<u8> {
        self.inbuf.get(self.start + 4).copied()
    }

    /// The type byte of the next complete buffered frame, if one is already in
    /// `inbuf`.
    pub(crate) fn peek_complete_type(&self) -> Result<Option<u8>, ConnError> {
        let Some(_total) = frame_size(&self.inbuf[self.start..], MAX_FRAME as usize)? else {
            return Ok(None);
        };
        Ok(Some(self.inbuf[self.start + 4]))
    }

    /// The next complete buffered frame (type, payload slice), if any, without allocating.
    pub fn poll_frame_ref(&mut self) -> Result<Option<(u8, &[u8])>, ConnError> {
        if self.start == self.inbuf.len() {
            self.compact_inbuf();
            return Ok(None);
        }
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

    /// Read more bytes, waiting up to `timeout` for them (None: until some
    /// come; zero: only what is there). Corrupt when the next frame claims
    /// a length over `MAX_FRAME` (the callers' drain loops stop at the first
    /// frame they cannot take, so without this a peer could make the buffer
    /// grow for as long as it keeps sending).
    pub fn fill(&mut self, timeout: Option<Duration>) -> Result<Fill, ConnError> {
        self.compact_inbuf();
        frame_size(&self.inbuf, MAX_FRAME as usize)?;
        let fd = self.fd();
        #[cfg(windows)]
        if let Some(wake) = self.cancel.get_mut().unwrap_or_else(|e| e.into_inner()).as_ref() {
            match crate::win::net::wait_readable_with_cancel(fd, wake, timeout)? {
                crate::win::net::WaitReady::Ready => {}
                crate::win::net::WaitReady::TimedOut => return Ok(Fill::WouldBlock),
                crate::win::net::WaitReady::Canceled => return Ok(Fill::Eof),
            }
        } else if !wait_readable(fd, timeout)? {
            return Ok(Fill::WouldBlock);
        }
        #[cfg(not(windows))]
        if !wait_readable(fd, timeout)? {
            return Ok(Fill::WouldBlock);
        }
        let mut read_buf = [0u8; READ_BUF_LEN];
        match self.stream.read(&mut read_buf[..]) {
            Ok(0) => Ok(Fill::Eof),
            Ok(k) => {
                #[cfg(feature = "remote")]
                if let Some(ch) = self.sec.as_mut() {
                    // every complete record is opened at once: what stays
                    // sealed is less than one record, which waits for more
                    // bytes (the socket turns readable again)
                    ch.push(&read_buf[..k]);
                    ch.open(&mut self.inbuf, usize::MAX).map_err(|_| ConnError::corrupt("encrypted record"))?;
                    frame_size(&self.inbuf, MAX_FRAME as usize)?;
                    return Ok(Fill::Ready);
                }
                self.inbuf.extend_from_slice(&read_buf[..k]);
                frame_size(&self.inbuf, MAX_FRAME as usize)?;
                Ok(Fill::Ready)
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted || e.kind() == io::ErrorKind::WouldBlock => Ok(Fill::Ready),
            Err(e) => {
                #[cfg(windows)]
                if self.cancel.get_mut().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.is_canceled()) {
                    return Ok(Fill::Eof);
                }
                Err(self.io_error(e))
            }
        }
    }

    /// Wait for a frame of type `want` (skipping live frames); returns its
    /// payload. `timeout` is how long the connection may stay silent (None:
    /// no limit); an answer that keeps arriving is not cut off.
    pub fn await_frame(&mut self, want: u8, timeout: Option<Duration>) -> Result<Vec<u8>, ConnError> {
        self.await_any(&[want], timeout).map(|(_, p)| p)
    }

    /// Wait for a frame of any type in `want` and pass its borrowed payload
    /// slice directly to `f` (zero extra copies or allocations for either
    /// skipped or matched frames). See [`Conn::await_any`].
    pub fn await_any_with<T>(&mut self, want: &[u8], timeout: Option<Duration>, f: impl FnOnce(u8, &[u8]) -> T) -> Result<T, ConnError> {
        loop {
            while let Some((ty, p)) = self.poll_frame_ref()? {
                if want.contains(&ty) {
                    return Ok(f(ty, p));
                }
                if ty == resp::ERR {
                    return Err(ConnError::from_err_frame(p));
                }
            }
            match self.fill(timeout)? {
                Fill::Ready => {}
                Fill::Eof => return Err(self.eof_error()),
                Fill::WouldBlock => return Err(ConnError::Timeout),
            }
        }
    }

    /// Wait for a frame of any type in `want`; returns its type and
    /// payload. An `E` frame is the error it names ([`ConnError::Server`],
    /// or [`ConnError::Auth`] for the handshake's names); the end of the
    /// connection is [`Conn::eof_error`]. Timeout as for
    /// [`Conn::await_frame`].
    ///
    /// Frames of other types are dropped, and an `E` is taken as the
    /// answer whichever request it answers: after a timeout, the late
    /// answer of the abandoned request can be mistaken for the next one's.
    /// [`Client`](crate::Client) and [`Subscription`](crate::Subscription)
    /// keep count of abandoned requests and skip their answers.
    pub fn await_any(&mut self, want: &[u8], timeout: Option<Duration>) -> Result<(u8, Vec<u8>), ConnError> {
        self.await_any_with(want, timeout, |ty, p| (ty, p.to_vec()))
    }

    /// Send a request and wait for its response payload.
    pub fn request(&mut self, frame: &[u8], want: u8, timeout: Option<Duration>) -> Result<Vec<u8>, ConnError> {
        self.send_req(frame, timeout)?;
        self.await_frame(want, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::LocalStream;
    use bedside_proto::empty_frame;

    const SEC: Option<Duration> = Some(Duration::from_secs(1));

    #[test]
    fn frame_sizes() {
        assert!(matches!(frame_size(&[3, 0, 0], 9), Ok(None)));
        assert!(matches!(frame_size(&[3, 0, 0, 0, 1, 2], 9), Ok(None)));
        assert!(matches!(frame_size(&[3, 0, 0, 0, 1, 2, 3, 4], 9), Ok(Some(7))));
        assert!(matches!(frame_size(&[0, 0, 0, 0], 9), Err(ConnError::Corrupt { .. })));
        assert!(matches!(frame_size(&[10, 0, 0, 0], 9), Err(ConnError::Corrupt { .. })));
    }

    /// A connected pair whose write buffer is already full, so the next
    /// write blocks until the peer reads or the write timeout fires.
    fn full_pair() -> (LocalStream, Stream) {
        let (a, b) = LocalStream::pair().unwrap();
        let mut s = Stream::Local(b);
        let chunk = vec![0u8; 65536];
        s.set_nonblocking(true).unwrap();
        let mut filled = false;
        for _ in 0..4096 {
            match s.write(&chunk) {
                Ok(0) => panic!("peer closed"),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    filled = true;
                    break;
                }
                Err(e) => panic!("unexpected error filling socket buffer: {e}"),
            }
        }
        assert!(filled, "peer socket buffer never filled");
        s.set_nonblocking(false).unwrap();
        (a, s)
    }

    /// A peer that stops reading does not hold a writer for ever, and the
    /// connection is over after it (half a frame may have been sent).
    #[test]
    fn a_peer_that_does_not_read_times_the_write_out() {
        let chunk = vec![0u8; 65536];
        let (_a, s) = full_pair();
        let mut cn = Conn::new(s);
        let t0 = std::time::Instant::now();
        assert!(matches!(cn.request(&chunk, resp::INFO, Some(Duration::from_millis(100))), Err(ConnError::Timeout)));
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        let t1 = std::time::Instant::now();
        assert!(cn.send(&[1, 0, 0, 0, b'i']).is_err(), "not usable again");
        assert!(t1.elapsed() < Duration::from_secs(2), "failed immediately after shutdown: {:?}", t1.elapsed());
        let (_a, s) = full_pair();
        let mut cn = Conn::new(s);
        cn.set_write_timeout(Some(Duration::ZERO));
        assert_eq!(cn.send(&chunk).unwrap_err().kind(), io::ErrorKind::TimedOut);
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
        empty_frame(&mut data, resp::INFO);
        empty_frame(&mut data, resp::LIVE);
        data.extend_from_slice(&(MAX_FRAME + 1).to_le_bytes());
        data.extend_from_slice(&[0x55; 1000]);
        peer.write_all(&data).unwrap();
        // the good frames are delivered ...
        let mut got = Vec::new();
        loop {
            match cn.fill(SEC) {
                Ok(Fill::Ready) => {}
                Err(ConnError::Corrupt { .. }) => break,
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
            assert!(matches!(cn.fill(SEC), Err(ConnError::Corrupt { .. })));
        }
        assert!(cn.inbuf.len() < 4 + 1000 + 2000, "{} bytes buffered", cn.inbuf.len());
        // a zero length too
        let (a, b) = LocalStream::pair().unwrap();
        let mut cn = Conn::new(Stream::Local(b));
        Stream::Local(a).write_all(&[0, 0, 0, 0, 9]).unwrap();
        assert!(matches!(cn.fill(SEC), Err(ConnError::Corrupt { .. })));
    }

    #[test]
    fn cancel_handle_wakes_fill_and_survives_conn_drop() {
        fn assert_send_sync_static<T: Send + Sync + 'static>() {}
        assert_send_sync_static::<Conn>();
        assert_send_sync_static::<CancelHandle>();

        // Blocking infinite fill(None) wakes promptly when cancelled.
        let (_peer, b) = LocalStream::pair().unwrap();
        let mut cn = Conn::new(Stream::Local(b));
        let h = cn.cancel_handle().unwrap();
        let h2 = cn.cancel_handle().unwrap();
        let t = std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            let res = cn.fill(None);
            (res, t0.elapsed())
        });
        std::thread::sleep(Duration::from_millis(50));
        h.cancel().unwrap();
        let (res, elapsed) = t.join().unwrap();
        assert!(matches!(res, Ok(Fill::Eof) | Err(ConnError::Io(_))), "{res:?}");
        assert!(elapsed < Duration::from_secs(5), "cancel of fill(None) took {elapsed:?}");
        // Repeated cancel through a second handle is safe.
        let _ = h2.cancel();

        // Finite timeout fill(Some(60s)) also wakes promptly.
        let (_peer, b) = LocalStream::pair().unwrap();
        let mut cn = Conn::new(Stream::Local(b));
        let h = cn.cancel_handle().unwrap();
        let t = std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            let res = cn.fill(Some(Duration::from_secs(60)));
            (res, t0.elapsed())
        });
        std::thread::sleep(Duration::from_millis(50));
        h.cancel().unwrap();
        let (res, elapsed) = t.join().unwrap();
        assert!(matches!(res, Ok(Fill::Eof) | Err(ConnError::Io(_))), "{res:?}");
        assert!(elapsed < Duration::from_secs(5), "cancel of fill(Some) took {elapsed:?}");

        // Pre-cancel before fill() returns immediately.
        let (_peer, b) = LocalStream::pair().unwrap();
        let mut cn = Conn::new(Stream::Local(b));
        let h = cn.cancel_handle().unwrap();
        h.cancel().unwrap();
        let t0 = std::time::Instant::now();
        let res = cn.fill(None);
        assert!(matches!(res, Ok(Fill::Eof) | Err(ConnError::Io(_))), "{res:?}");
        assert!(t0.elapsed() < Duration::from_secs(2), "pre-cancelled fill took {:?}", t0.elapsed());

        // Cancelling after Conn is dropped is race- and leak-free.
        let (_peer, b) = LocalStream::pair().unwrap();
        let cn = Conn::new(Stream::Local(b));
        let h = cn.cancel_handle().unwrap();
        drop(cn);
        let _ = h.cancel();
    }

    #[test]
    fn inbuf_starts_empty_and_shrinks_after_draining_oversized_frame() {
        let (a, b) = LocalStream::pair().unwrap();
        let mut cn = Conn::new(Stream::Local(b));
        assert_eq!(cn.inbuf.capacity(), 0, "Conn::new should not eagerly allocate inbuf");

        let payload = vec![0xABu8; 192 * 1024];
        let mut wire = Vec::with_capacity(5 + payload.len());
        wire.extend_from_slice(&((1 + payload.len()) as u32).to_le_bytes());
        wire.push(resp::COMPACT);
        wire.extend_from_slice(&payload);

        let writer = std::thread::spawn(move || {
            let mut peer = Stream::Local(a);
            peer.write_all(&wire).unwrap();
        });

        let mut out = Vec::new();
        let mut got_ty = None;
        while got_ty.is_none() {
            assert_eq!(cn.fill(SEC).unwrap(), Fill::Ready);
            got_ty = cn.poll_frame_into(&mut out).unwrap();
        }
        writer.join().unwrap();
        assert_eq!(got_ty, Some(resp::COMPACT));
        assert_eq!(out, payload);
        assert!(cn.inbuf.capacity() > INBUF_SHRINK_CAP, "inbuf should have grown for 192 KiB frame");

        // Next poll_frame_into observes the drained buffer and shrinks inbuf back down.
        assert_eq!(cn.poll_frame_into(&mut out).unwrap(), None);
        assert!(cn.inbuf.capacity() <= INBUF_SHRINK_CAP, "inbuf did not shrink: cap={}", cn.inbuf.capacity());

        // trim_empty_buf releases the remaining idle allocation completely.
        cn.trim_empty_buf();
        assert_eq!(cn.inbuf.capacity(), 0);
    }
}
