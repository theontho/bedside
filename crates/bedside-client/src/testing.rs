//! A fake daemon for testing code that uses this crate, without a bedside
//! daemon (feature `testing`): a [`Client`] connected to a [`FakeDaemon`]
//! that the test drives frame by frame.
//!
//! The two ends are a socket pair (on Windows a loopback TCP pair) in this
//! process. What the fake daemon sends waits in the socket until the
//! client reads it, so a test can send the answers first and then make
//! the calls, as long as they fit in the socket's buffer (some hundreds of
//! KiB); for more, send from another thread, or answer as requests come
//! with [`FakeDaemon::serve`].
//!
//! The requests the client sends are checked as a daemon checks them
//! ([`FakeDaemon::request`]): one a daemon would refuse fails the test
//! here, with the `E` a daemon answers it with sent to the client.
//!
//! ```
//! use bedside_client::testing::FakeDaemon;
//!
//! let (client, mut daemon) = FakeDaemon::pair().unwrap();
//! daemon.info("host=box\nproto=4\ninterval=1\ngpu.g0=RTX\ngpu_series.g0=nvidia,g0.u,g0.mem,g0.memt,,\n").unwrap();
//! daemon.directory(&[("cpu", 10), ("g0.u", 1), ("g0.mem", 1), ("g0.memt", 1)]).unwrap();
//! daemon.sample(1_800_000_000, &[Some(12.5), Some(80.0), Some(2048.0), Some(24576.0)]).unwrap();
//!
//! let mut client = client;
//! let info = client.info().unwrap();
//! let mut live = client.subscribe().unwrap();
//! let s = live.next().unwrap();
//! assert_eq!(s.cpu(), Some(12.5));
//! assert_eq!(s.gpus(&info)[0].1.mem_total, Some(24576.0));
//! // the requests the client sent, in order
//! assert_eq!(daemon.request().unwrap().0, bedside_client::proto::req::INFO);
//! assert_eq!(daemon.request().unwrap().0, bedside_client::proto::req::SUBSCRIBE);
//! ```
use crate::Client;
use crate::conn::{Conn, Fill};
use crate::transport::Stream;
use bedside_proto::codec::Put;
use bedside_proto::{self as proto, QueryResult, resp};
use std::io;
use std::time::Duration;

/// The daemon end of a test connection ([`FakeDaemon::pair`]).
pub struct FakeDaemon {
    conn: Option<Conn>,
    /// the scales of the last directory sent, for [`FakeDaemon::sample`]
    scales: Vec<u32>,
    generation: u32,
}

impl FakeDaemon {
    /// A client and the fake daemon it is connected to. The client has
    /// the default timeout ([`crate::DEFAULT_TIMEOUT`]).
    pub fn pair() -> io::Result<(Client, FakeDaemon)> {
        #[cfg(unix)]
        let (a, b) = {
            let (a, b) = crate::transport::LocalStream::pair()?;
            (Stream::Local(a), Stream::Local(b))
        };
        #[cfg(windows)]
        let (a, b) = {
            let (a, b) = crate::transport::tcp_pair()?;
            (Stream::Tcp(a), Stream::Tcp(b))
        };
        Ok((Client::from_conn(Conn::new(b)), FakeDaemon { conn: Some(Conn::new(a)), scales: Vec::new(), generation: 0 }))
    }

    /// Send one frame of type `ty` with `payload`.
    pub fn frame(&mut self, ty: u8, payload: &[u8]) -> io::Result<()> {
        let mut b = Vec::with_capacity(payload.len() + 5);
        let at = proto::begin(&mut b, ty);
        b.extend_from_slice(payload);
        proto::end(&mut b, at);
        self.raw(&b)
    }

    /// Send bytes as they are (whole frames, or a part of one).
    pub fn raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        let Some(conn) = &mut self.conn else {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        };
        conn.send(bytes)
    }

    /// Send an info answer (`I`): `key=value` lines.
    pub fn info(&mut self, text: &str) -> io::Result<()> {
        self.frame(resp::INFO, text.as_bytes())
    }

    /// Send a directory (`D`): the series of the samples that follow, with
    /// their scales. Each directory gets the next generation number.
    pub fn directory(&mut self, series: &[(&str, u32)]) -> io::Result<()> {
        self.generation = self.generation.wrapping_add(1);
        let mut b = Vec::new();
        b.u32le(self.generation);
        b.u16le(series.len() as u16);
        for (n, sc) in series {
            proto::str16(&mut b, n);
            b.u32le(*sc);
        }
        self.scales = series.iter().map(|(_, s)| *s).collect();
        self.frame(resp::DIRECTORY, &b)
    }

    /// Send a live sample (`L`) taken at `t` (Unix seconds) of stored
    /// integers ([`proto::NONE`] for a missing value), in the order of the
    /// directory.
    pub fn live(&mut self, t: i64, values: &[i32]) -> io::Result<()> {
        self.live_ms(t.saturating_mul(1000), values)
    }

    /// [`FakeDaemon::live`] at `ms` Unix milliseconds.
    pub fn live_ms(&mut self, ms: i64, values: &[i32]) -> io::Result<()> {
        let mut b = Vec::with_capacity(10 + 4 * values.len());
        b.i64le(ms);
        b.u16le(values.len() as u16);
        for v in values {
            b.i32le(*v);
        }
        self.frame(resp::LIVE, &b)
    }

    /// Send a live sample of real values (None: missing), scaled by the
    /// last directory sent.
    pub fn sample(&mut self, t: i64, values: &[Option<f64>]) -> io::Result<()> {
        let v: Vec<i32> = values
            .iter()
            .enumerate()
            .map(|(i, v)| v.map_or(proto::NONE, |v| proto::clamp32((v * self.scales.get(i).copied().unwrap_or(1).max(1) as f64).round() as i64)))
            .collect();
        self.live(t, &v)
    }

    /// Send a history answer (`C`) for `res` ([`QueryResult::new`] and its
    /// `aggs` to fill in).
    pub fn history(&mut self, res: &QueryResult) -> io::Result<()> {
        let mut b = Vec::new();
        proto::history_frame(&mut b, res, None).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "history answer over the frame limit"))?;
        self.raw(&b)
    }

    /// Send an events frame (`H`) of `events`, seen at `t_ms` (Unix
    /// milliseconds), as a daemon puts them between the samples of a
    /// subscription with events ([`Client::subscribe_events`]). An empty
    /// list sends the header alone.
    ///
    /// ```
    /// use bedside_client::testing::FakeDaemon;
    /// use bedside_client::{EventKind, Job};
    ///
    /// let (client, mut daemon) = FakeDaemon::pair().unwrap();
    /// daemon.directory(&[("cpu", 10)]).unwrap();
    /// let mut job = Job::default();
    /// job.lease = Some("L7".into());
    /// daemon.events(1_800_000_000_250, &[EventKind::JobStarted(job), EventKind::Resync { dropped: 2 }]).unwrap();
    ///
    /// let mut live = client.subscribe_events().unwrap();
    /// let e = live.next_event(None).unwrap();
    /// assert!(matches!(&e.kind, EventKind::JobStarted(j) if j.lease.as_deref() == Some("L7")));
    /// assert_eq!(e.t_ms, 1_800_000_000_250);
    /// assert_eq!(live.next_event(None).unwrap().kind, EventKind::Resync { dropped: 2 });
    /// ```
    pub fn events(&mut self, t_ms: i64, events: &[proto::events::EventKind]) -> io::Result<()> {
        let mut text = String::new();
        proto::events::write_header(&mut text, t_ms);
        for e in events {
            proto::events::write_line(&mut text, e);
        }
        self.frame(resp::EVENTS, text.as_bytes())
    }

    /// Send a changes answer (`Y`) of `c`, as for a `y` request
    /// ([`Client::changes`]). A test of a malformed answer sends its own
    /// text with [`FakeDaemon::frame`] (type [`resp::CHANGES`]).
    ///
    /// ```
    /// use bedside_client::testing::FakeDaemon;
    /// use bedside_client::{Changes, Cursor};
    ///
    /// let (mut client, mut daemon) = FakeDaemon::pair().unwrap();
    /// let mut ch = Changes::default();
    /// ch.t = 1_800_000_000;
    /// ch.full = true;
    /// ch.history_from = Some(1_799_000_000);
    /// daemon.changes(&ch).unwrap();
    ///
    /// let got = client.changes(&Cursor::NONE).unwrap();
    /// assert!(got.full && got.history_start(0) == Some(1_799_000_000));
    /// assert_eq!(daemon.request().unwrap().0, bedside_client::proto::req::CHANGES);
    /// ```
    pub fn changes(&mut self, c: &proto::changes::Changes) -> io::Result<()> {
        let mut text = String::new();
        proto::changes::write(&mut text, c);
        self.frame(resp::CHANGES, text.as_bytes())
    }

    /// Send a sensors answer (`N`) of `s`, as for an `n` request
    /// ([`Client::sensors`]).
    pub fn sensors(&mut self, s: &proto::sensors::Sensors) -> io::Result<()> {
        let mut text = String::new();
        proto::sensors::write(&mut text, s);
        self.frame(resp::SENSORS, text.as_bytes())
    }

    /// Send a listening-sockets answer (`T`) of `l`, as for a `t` request
    /// ([`Client::listening`]).
    pub fn listening(&mut self, l: &proto::listening::Listening) -> io::Result<()> {
        let mut text = String::new();
        proto::listening::write(&mut text, l);
        self.frame(resp::LISTENING, text.as_bytes())
    }

    /// Send an alerts answer (`W`) of `a`, as for a `w` request
    /// ([`Client::alerts`]).
    ///
    /// ```
    /// use bedside_client::testing::FakeDaemon;
    /// use bedside_client::{Alert, Alerts, proto::alerts::State};
    ///
    /// let (mut client, mut daemon) = FakeDaemon::pair().unwrap();
    /// let hot = Alert::default().with_state(State::Active).with_rule("hot").with_subject("cpu").with_since(1_800_000_000).with_value(97.5);
    /// daemon.alerts(&Alerts::default().with_t(1_800_000_060).with_list([hot])).unwrap();
    /// let got = client.alerts().unwrap();
    /// assert_eq!(got.active().next().map(|a| a.value), Some(Some(97.5)));
    /// ```
    pub fn alerts(&mut self, a: &proto::alerts::Alerts) -> io::Result<()> {
        let mut text = format!("t={}\n", a.t);
        for x in &a.list {
            proto::alerts::write_line(&mut text, x);
        }
        self.frame(resp::ALERTS, text.as_bytes())
    }

    /// Send a processes answer (`P`) of `p`, as for a `p` request
    /// ([`Client::processes`], [`Client::processes_report`]).
    ///
    /// ```
    /// use bedside_client::testing::FakeDaemon;
    /// use bedside_client::{Process, Processes, SortKey};
    ///
    /// let (mut client, mut daemon) = FakeDaemon::pair().unwrap();
    /// let sh = Process::default().with_pid(42).with_name("sh").with_cpu(12.5).with_mem(4096);
    /// daemon.processes(&Processes::default().with_sort(SortKey::Cpu).with_procs(1).with_processes([sh])).unwrap();
    /// let got = client.processes(SortKey::Cpu, 10).unwrap();
    /// assert_eq!((got[0].pid, got[0].cpu, got[0].mem), (42, Some(12.5), Some(4096)));
    /// ```
    pub fn processes(&mut self, p: &proto::procs::Processes) -> io::Result<()> {
        let mut text = String::new();
        proto::procs::write(&mut text, p);
        self.frame(resp::PROCS, text.as_bytes())
    }

    /// Send a coding-agents answer (`G`) of `a`, as for a `g` request
    /// ([`Client::agents`]). A test of a malformed answer sends its own
    /// text with [`FakeDaemon::frame`] (type [`resp::AGENTS`]).
    ///
    /// ```
    /// use bedside_client::testing::FakeDaemon;
    /// use bedside_client::proto::agents::{Agents, Session, SessionState, Usage};
    /// use bedside_client::AgentsRequest;
    ///
    /// let (mut client, mut daemon) = FakeDaemon::pair().unwrap();
    /// let s = Session::new("claude", SessionState::Working).with_tok_min(900.0).with_cost(0.5);
    /// daemon.agents(&Agents::default().with_t(1_800_000_000).with_live([s]).with_today([Usage::new("claude").with_cost(2.5)])).unwrap();
    /// let got = client.agents(&AgentsRequest::new()).unwrap();
    /// assert_eq!((got.working().count(), got.today[0].cost), (1, Some(2.5)));
    /// ```
    pub fn agents(&mut self, a: &proto::agents::Agents) -> io::Result<()> {
        let mut text = String::new();
        proto::agents::write(&mut text, a);
        self.frame(resp::AGENTS, text.as_bytes())
    }

    /// Send a jobs answer (`J`) of `j`, as for a `j` request
    /// ([`Client::jobs`]).
    ///
    /// ```
    /// use bedside_client::testing::FakeDaemon;
    /// use bedside_client::proto::jobs::{Job, Jobs};
    /// use bedside_client::JobsRequest;
    ///
    /// let (mut client, mut daemon) = FakeDaemon::pair().unwrap();
    /// let build = Job::new("L7").with_label("build").with_now([("cpu".to_string(), 3.5)]);
    /// daemon.jobs(&Jobs::default().with_live([build])).unwrap();
    /// let got = client.jobs(&JobsRequest::new()).unwrap();
    /// assert_eq!((got.live[0].label.as_str(), got.live[0].now("cpu")), ("build", Some(3.5)));
    /// ```
    pub fn jobs(&mut self, j: &proto::jobs::Jobs) -> io::Result<()> {
        let mut text = String::new();
        proto::jobs::write(&mut text, j);
        self.frame(resp::JOBS, text.as_bytes())
    }

    /// Send an error answer (`E`): one of [`proto::err`], or any name.
    pub fn error(&mut self, name: &str) -> io::Result<()> {
        self.frame(resp::ERR, name.as_bytes())
    }

    /// The next request the client sent (type, payload), waiting up to
    /// [`crate::DEFAULT_TIMEOUT`]. `UnexpectedEof` when the client is gone,
    /// `TimedOut` when it sent nothing.
    ///
    /// The payload is checked as a daemon checks it, with the same
    /// decoders ([`proto::check_request`]): a request a daemon would refuse
    /// (a payload that is not the request's fields, a query out of range,
    /// a type no daemon knows) is answered with the `E` a daemon sends (one
    /// over [`proto::MAX_REQUEST`] by closing the connection as soon as its
    /// length is in, unread, as a daemon does), and
    /// returned as an `InvalidData` error whose inner error is a
    /// [`RejectedRequest`], so a test of a client that sends a malformed
    /// request fails here rather than against a real daemon.
    /// [`FakeDaemon::raw_request`] takes a request as it is.
    ///
    /// ```
    /// use bedside_client::testing::{FakeDaemon, RejectedRequest};
    /// use bedside_client::proto;
    ///
    /// let (mut client, mut daemon) = FakeDaemon::pair().unwrap();
    /// // a jobs request one byte short
    /// let mut b = Vec::new();
    /// proto::frame(&mut b, proto::req::JOBS, &[0; 8]);
    /// client.conn().send(&b).unwrap();
    /// let e = daemon.request().unwrap_err();
    /// let r = e.get_ref().and_then(|e| e.downcast_ref::<RejectedRequest>()).unwrap();
    /// assert_eq!((r.ty, r.error), (proto::req::JOBS, proto::err::CORRUPT));
    /// ```
    pub fn request(&mut self) -> io::Result<(u8, Vec<u8>)> {
        self.request_timeout(Some(crate::DEFAULT_TIMEOUT))
    }

    /// [`FakeDaemon::request`], waiting up to `timeout` (None: no limit).
    pub fn request_timeout(&mut self, timeout: Option<Duration>) -> io::Result<(u8, Vec<u8>)> {
        let (ty, payload) = self.read_request(timeout, Some(proto::MAX_REQUEST as usize))?;
        if let Err(error) = proto::check_request(ty, &payload) {
            self.error(error)?;
            return Err(io::Error::new(io::ErrorKind::InvalidData, RejectedRequest { ty, payload, error }));
        }
        Ok((ty, payload))
    }

    /// The next request as the client sent it, unchecked, waiting up to
    /// [`crate::DEFAULT_TIMEOUT`]: for a test that sends a malformed
    /// request on purpose.
    pub fn raw_request(&mut self) -> io::Result<(u8, Vec<u8>)> {
        self.raw_request_timeout(Some(crate::DEFAULT_TIMEOUT))
    }

    /// [`FakeDaemon::raw_request`], waiting up to `timeout` (None: no
    /// limit).
    pub fn raw_request_timeout(&mut self, timeout: Option<Duration>) -> io::Result<(u8, Vec<u8>)> {
        self.read_request(timeout, None)
    }

    /// The next request; one whose length is over `limit` is not read: as
    /// a daemon does, the connection is closed as soon as the length is in
    /// (dropping the socket, so a client still sending it fails rather than
    /// blocks).
    fn read_request(&mut self, timeout: Option<Duration>, limit: Option<usize>) -> io::Result<(u8, Vec<u8>)> {
        loop {
            self.refuse_oversized(limit)?;
            let Some(conn) = &mut self.conn else {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            };
            if let Some(f) = conn.poll_frame().map_err(io::Error::from)? {
                return Ok(f);
            }
            // (a length over the frame limit fails `fill` itself: it is
            // refused as one over `limit`, not passed on as that error)
            let filled = conn.fill(timeout);
            self.refuse_oversized(limit)?;
            match filled.map_err(io::Error::from)? {
                Fill::Ready => {}
                Fill::Eof => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                Fill::WouldBlock => return Err(io::Error::from(io::ErrorKind::TimedOut)),
            }
        }
    }

    /// Close the connection when the request arriving claims a length over
    /// `limit`, and say why.
    fn refuse_oversized(&mut self, limit: Option<usize>) -> io::Result<()> {
        let Some(conn) = &self.conn else { return Ok(()) };
        if let (Some(n), Some(max)) = (conn.head_len(), limit)
            && n > max
        {
            let ty = conn.partial_type().unwrap_or(0);
            // Close the underlying socket instead of only calling
            // shutdown(SHUT_RDWR): on macOS an AF_UNIX socketpair peer already
            // blocked in write(2) on a full buffer is not woken by
            // shutdown(SHUT_RDWR) alone, only by closing the descriptor
            // (unp_disconnect), and on Windows TCP closing with unread data
            // sends RST to abort a blocked send() — matching what a real
            // daemon does when it drops the client.
            self.conn = None;
            let error = proto::err::TOO_LARGE;
            return Err(io::Error::new(io::ErrorKind::InvalidData, RejectedRequest { ty, payload: Vec::new(), error }));
        }
        Ok(())
    }

    /// Answer requests in a thread of its own until the client is gone:
    /// `answer` gets each request (type, payload) and this daemon, to send
    /// what it likes (nothing, one answer, samples as well). The thread
    /// returns the daemon when the client has closed the connection, or
    /// the first error: a request a daemon would refuse
    /// ([`FakeDaemon::request`]) is answered with its `E` and ends the
    /// thread with that error.
    pub fn serve<F>(mut self, mut answer: F) -> std::thread::JoinHandle<io::Result<FakeDaemon>>
    where
        F: FnMut(u8, &[u8], &mut FakeDaemon) -> io::Result<()> + Send + 'static,
    {
        std::thread::spawn(move || {
            loop {
                match self.request_timeout(None) {
                    Ok((ty, p)) => answer(ty, &p, &mut self)?,
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(self),
                    Err(e) => return Err(e),
                }
            }
        })
    }

    /// Close the connection's sending half: the client reads the end of
    /// the stream ([`crate::ConnError::Closed`]) after what was sent.
    pub fn close(&mut self) -> io::Result<()> {
        match &self.conn {
            Some(conn) => conn.stream().shutdown_write(),
            None => Ok(()),
        }
    }
}

/// A request [`FakeDaemon::request`] refused as a daemon would: the
/// inner error of its `InvalidData` [`io::Error`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RejectedRequest {
    /// the request's type ([`proto::req`])
    pub ty: u8,
    /// its payload
    pub payload: Vec<u8>,
    /// the error a daemon answers it with ([`proto::err`]), which the fake
    /// daemon sent; [`proto::err::TOO_LARGE`] for a request over
    /// [`proto::MAX_REQUEST`], which a daemon answers by closing the
    /// connection once it has read the length (and so did the fake daemon:
    /// then `payload` is empty, as it was not read, and `ty` is 0 if the
    /// type byte had not arrived)
    pub error: &'static str,
}

impl std::fmt::Display for RejectedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ty = if self.ty.is_ascii_graphic() { format!("`{}`", self.ty as char) } else { format!("type {}", self.ty) };
        write!(f, "a daemon refuses this {ty} request ({} payload bytes): {}", self.payload.len(), self.error)
    }
}

impl std::error::Error for RejectedRequest {}

impl std::fmt::Debug for FakeDaemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeDaemon").field("generation", &self.generation).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConnError;
    use proto::req;

    #[test]
    fn serve_answers_requests() {
        let (mut c, d) = FakeDaemon::pair().unwrap();
        let h = d.serve(|ty, _, d| match ty {
            req::INFO => d.info("host=served\n"),
            req::QUERY => {
                let mut r = QueryResult::new(&["cpu"], 0, 60, 30, "raw");
                r.series[0].scale = 10;
                r.series[0].aggs[0].add_raw(125);
                d.history(&r)
            }
            _ => d.error(proto::err::UNKNOWN_REQUEST),
        });
        assert_eq!(c.info().unwrap().host(), Some("served"));
        assert_eq!(c.history(0, 60, 30, &["cpu"]).unwrap().find("cpu").unwrap().avg(0), Some(12.5));
        assert!(matches!(c.listening(), Err(ConnError::Server(crate::ServerError::UnknownRequest))));
        drop(c);
        h.join().unwrap().unwrap();
    }

    /// events and changes answers, and a daemon without them
    #[test]
    fn events_and_changes() {
        use proto::changes::{Changes, Cursor, Span};
        use proto::events::EventKind;
        let (c, mut d) = FakeDaemon::pair().unwrap();
        d.info("proto=4\ncaps=changes,events\n").unwrap();
        d.directory(&[("cpu", 10)]).unwrap();
        d.events(5_000, &[]).unwrap();
        d.events(6_000, &[EventKind::Resync { dropped: 1 }]).unwrap();
        d.sample(7, &[Some(1.5)]).unwrap();
        let mut ch = Changes::default();
        ch.t = 9;
        ch.cursor = Cursor::from_bytes([3; proto::changes::CURSOR_LEN]);
        ch.agents = Some(Span::new(Some(4), Some(2)));
        let mut c = c;
        assert!(c.info().unwrap().serves_events());
        let mut s = c.subscribe_events().unwrap();
        let e = s.next_event(None).unwrap();
        assert_eq!((e.t_ms, e.kind), (6_000, EventKind::Resync { dropped: 1 }));
        assert_eq!(s.next().unwrap().cpu(), Some(1.5));
        // (sent once the samples before it are taken: `next` skips other
        // frames)
        d.changes(&ch).unwrap();
        assert_eq!(s.changes(&Cursor::NONE).unwrap(), ch);
        assert_eq!(d.request().unwrap().0, req::INFO);
        assert_eq!(d.request().unwrap(), (req::SUBSCRIBE, vec![proto::SUBSCRIBE_EVENTS]));
        assert_eq!(d.request().unwrap(), (req::CHANGES, vec![0; proto::changes::CURSOR_LEN]));
        // a malformed answer, and a daemon from before `y`
        d.frame(resp::CHANGES, b"t=9\n").unwrap();
        assert!(matches!(s.changes(&Cursor::NONE), Err(ConnError::Corrupt { what: "changes answer" })));
        d.error(proto::err::CORRUPT).unwrap();
        assert!(matches!(s.changes(&Cursor::NONE), Err(ConnError::Server(crate::ServerError::Corrupt))));
    }

    /// A request a daemon refuses is refused here too, with the daemon's
    /// error: a payload a byte short, a frame wrapped in another frame.
    #[test]
    fn malformed_requests_are_refused() {
        let (mut c, mut d) = FakeDaemon::pair().unwrap();
        let mut b = Vec::new();
        proto::frame(&mut b, req::JOBS, &[0; 8]);
        c.conn().send(&b).unwrap();
        let e = d.request().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let r = e.get_ref().and_then(|e| e.downcast_ref::<RejectedRequest>()).unwrap();
        assert_eq!((r.ty, r.payload.len(), r.error), (req::JOBS, 8, proto::err::CORRUPT));
        assert!(e.to_string().contains("`j`"), "{e}");
        assert!(matches!(c.listening(), Err(ConnError::Server(crate::ServerError::Corrupt))), "the daemon's E reached the client");
        // a whole frame wrapped in another as its payload
        let (mut c, d) = FakeDaemon::pair().unwrap();
        let h = d.serve(|_, _, _| Ok(()));
        let mut f = Vec::new();
        proto::jobs_frame(&mut f, 0, 0);
        let mut twice = Vec::new();
        proto::frame(&mut twice, req::JOBS, &f);
        assert!(matches!(c.request(&twice, resp::JOBS), Err(ConnError::Server(crate::ServerError::Corrupt))));
        let e = h.join().unwrap().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        // over MAX_REQUEST: the connection is closed as soon as the length
        // is in, unread, as a daemon does: the client's send ends (fails or
        // is discarded, by platform) rather than blocks on a daemon that no
        // longer reads — including when the sender is already blocked on a
        // full socket buffer before the daemon reads the length
        for pause in [Duration::ZERO, Duration::from_millis(20)] {
            let (mut c, mut d) = FakeDaemon::pair().unwrap();
            let mut big = Vec::new();
            proto::frame(&mut big, req::INFO, &vec![0; 4 * proto::MAX_REQUEST as usize]);
            let h = std::thread::spawn(move || {
                let sent = c.conn().send(&big);
                (sent, c)
            });
            if !pause.is_zero() {
                std::thread::sleep(pause);
            }
            let e = d.request().unwrap_err();
            let r = e.get_ref().and_then(|e| e.downcast_ref::<RejectedRequest>()).unwrap();
            assert_eq!((r.error, r.payload.len()), (proto::err::TOO_LARGE, 0));
            let (_, mut c) = h.join().unwrap();
            assert!(c.info().is_err());
            assert_eq!(d.request().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            assert_eq!(d.info("host=x\n").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
            assert!(d.close().is_ok());
        }
        // the length alone is enough
        let (mut c, mut d) = FakeDaemon::pair().unwrap();
        c.conn().send(&(proto::MAX_REQUEST + 1).to_le_bytes()).unwrap();
        let e = d.request().unwrap_err();
        let r = e.get_ref().and_then(|e| e.downcast_ref::<RejectedRequest>()).unwrap();
        assert_eq!((r.ty, r.error), (0, proto::err::TOO_LARGE));
        assert!(c.info().is_err());
        // a length over the frame limit too, which the connection itself
        // refuses to buffer
        let (mut c, mut d) = FakeDaemon::pair().unwrap();
        c.conn().send(&(proto::MAX_FRAME + 1).to_le_bytes()).unwrap();
        let e = d.request().unwrap_err();
        let r = e.get_ref().and_then(|e| e.downcast_ref::<RejectedRequest>()).unwrap();
        assert_eq!(r.error, proto::err::TOO_LARGE);
        assert!(c.info().is_err());
        // raw_request takes it as it is
        let (mut c, mut d) = FakeDaemon::pair().unwrap();
        c.conn().send(&b).unwrap();
        assert_eq!(d.raw_request().unwrap(), (req::JOBS, vec![0; 8]));
    }

    /// A refused subscribe gives the client back on the same connection;
    /// a lost connection gives none.
    #[test]
    fn refused_subscribe_returns_the_client() {
        let (c, mut d) = FakeDaemon::pair().unwrap();
        d.error(proto::err::CORRUPT).unwrap();
        d.info("host=back\n").unwrap();
        d.directory(&[("cpu", 10)]).unwrap();
        d.sample(5, &[Some(2.5)]).unwrap();
        let Err(e) = c.subscribe_events() else { panic!("subscribed") };
        assert!(e.has_client() && matches!(e.error(), ConnError::Server(crate::ServerError::Corrupt)), "{e:?}");
        assert_eq!(e.to_string(), ConnError::Server(crate::ServerError::Corrupt).to_string());
        let mut c = e.into_client().unwrap();
        assert_eq!(c.info().unwrap().host(), Some("back"));
        assert_eq!(c.subscribe().unwrap().next().unwrap().cpu(), Some(2.5));
        assert_eq!(d.request().unwrap(), (req::SUBSCRIBE, vec![proto::SUBSCRIBE_EVENTS]));
        assert_eq!(d.request().unwrap().0, req::INFO);
        assert_eq!(d.request().unwrap(), (req::SUBSCRIBE, vec![]));
        // the daemon hangs up: nothing to give back
        let (c, mut d) = FakeDaemon::pair().unwrap();
        d.close().unwrap();
        let Err(e) = c.subscribe() else { panic!("subscribed") };
        let (e, client) = e.into_parts();
        assert!(e.is_closed() && client.is_none(), "{e:?}");
    }

    /// Unknown events come as Unknown, malformed lines apart for logging,
    /// and a frame without its header as one malformed line.
    #[test]
    fn unknown_and_malformed_events() {
        use proto::events::EventKind;
        let (c, mut d) = FakeDaemon::pair().unwrap();
        d.directory(&[("cpu", 10)]).unwrap();
        d.events(7_000, &[EventKind::Unknown("disk.full".into())]).unwrap();
        d.frame(resp::EVENTS, b"t=8000\nev=resync\tdropped=x\nev=resync\tdropped=2\n").unwrap();
        d.frame(resp::EVENTS, b"ev=resync\tdropped=1\n").unwrap();
        d.sample(9, &[Some(1.0)]).unwrap();
        let Ok(mut s) = c.subscribe_events() else { panic!("subscribed") };
        assert_eq!(s.next().unwrap().cpu(), Some(1.0));
        let got = s.drain_events().unwrap();
        assert_eq!((got.dropped, got.malformed_dropped), (2, 0));
        let bad = got.malformed;
        let got: Vec<EventKind> = got.events.into_iter().map(|e| e.kind).collect();
        assert_eq!(got, [EventKind::Unknown("disk.full".into()), EventKind::Resync { dropped: 2 }]);
        assert_eq!(bad.iter().map(|m| m.why).collect::<Vec<_>>(), ["bad dropped", "an events frame without its t= header, or not UTF-8"]);
        assert_eq!(bad[0].line, "ev=resync\tdropped=x");
        assert!(s.drain_events().unwrap().is_empty());
        // past MAX_MALFORMED, in a frame and across frames: counted
        let many: String = (0..crate::MAX_MALFORMED + 6).map(|i| format!("ev=resync\tdropped=x{i}\n")).collect();
        d.frame(resp::EVENTS, format!("t=9000\n{many}").as_bytes()).unwrap();
        d.frame(resp::EVENTS, b"t=9001\nev=resync\tdropped=y\n").unwrap();
        d.events(9_002, &[EventKind::Resync { dropped: 3 }, EventKind::Resync { dropped: 4 }]).unwrap();
        d.sample(10, &[Some(2.0)]).unwrap();
        assert_eq!(s.next().unwrap().cpu(), Some(2.0));
        let got = s.drain_events().unwrap();
        assert_eq!((got.events.len(), got.dropped, got.malformed.len(), got.malformed_dropped), (2, 7, crate::MAX_MALFORMED, 7));
        assert_eq!(got.malformed.last().unwrap().line, "ev=resync\tdropped=y");
    }

    #[test]
    fn close_is_closed() {
        let (mut c, mut d) = FakeDaemon::pair().unwrap();
        d.close().unwrap();
        let e = c.info().unwrap_err();
        assert!(matches!(e, ConnError::Closed), "{e:?}");
    }
}
