//! Buffering of interleaved live frames and stale replies on a client connection.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bedside_proto::{self as proto, req, resp};

use crate::auth;
use crate::conn::{Conn, Fill};
use crate::error::ConnError;
#[cfg(doc)]
use crate::{Client, Drained, EventKind, Subscription};

/// Most live frames a [`Subscription`] holds while it waits for the answer
/// to a request; past it the oldest samples are dropped (a directory is
/// kept while samples after it need it). At one sample a second that is 17
/// minutes of samples. Frames of 32 MiB together are the other limit.
pub const MAX_HELD: usize = 1024;

/// Most bytes of live frames held: a few of the largest frames, or
/// [`MAX_HELD`] samples of a host with thousands of series.
pub(crate) const MAX_HELD_BYTES: usize = 2 * proto::MAX_FRAME as usize;

/// Most events a [`Subscription`] keeps until
/// [`Subscription::drain_events`] or [`Subscription::next_event`] takes
/// them; past it they are dropped for one [`EventKind::Resync`], as the
/// daemon does with its own queue.
pub const MAX_EVENTS: usize = 4096;

/// The event lines of a `H` payload (as [`proto::events::parse`] may take
/// them: an upper bound).
pub(crate) fn event_lines(p: &[u8]) -> usize {
    p.split(|&b| b == b'\n').filter(|l| l.starts_with(b"ev=")).count()
}

/// What a dropped `H` payload stood for: its events (one each, and what
/// each resync in it counted), and its lines that do not read (a frame
/// without its header is one, as [`Subscription`] keeps it).
pub(crate) fn lost_in(p: &[u8]) -> (u64, u64) {
    match proto::events::parse_bounded(p, 0, 0) {
        Ok(f) => (f.dropped, f.malformed_dropped),
        Err(_) => (event_lines(p) as u64, 1),
    }
}

/// Most malformed event lines a [`Subscription`] keeps until
/// [`Subscription::drain_events`] takes them; past it the oldest are
/// dropped ([`Drained::malformed_dropped`]).
pub const MAX_MALFORMED: usize = 64;

/// When `timeout` from now is over (None: no limit, or one past what
/// [`Instant`] holds).
pub(crate) fn deadline(timeout: Option<Duration>) -> Option<Instant> {
    timeout.and_then(|t| Instant::now().checked_add(t))
}

/// The shorter of two limits (None: no limit).
pub(crate) fn shorter(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    [a, b].into_iter().flatten().min()
}

/// What a connection holds between requests: live frames that arrived
/// while a request waited for its answer, and how many answers are still
/// to come for requests that timed out (each request but `s` gets exactly
/// one answer, in order, so a late one is recognised by its place).
#[derive(Default)]
pub(crate) struct Pending {
    /// live frames (`L`, `D`, `H`), oldest first; read before the connection's
    pub(crate) held: VecDeque<(u8, Vec<u8>)>,
    /// the payload bytes in `held`
    pub(crate) held_bytes: usize,
    /// the `L` frames in `held`
    pub(crate) held_live: usize,
    /// the `H` frames in `held`, and the events in them
    pub(crate) held_events: usize,
    pub(crate) held_event_count: usize,
    /// events in `H` frames dropped from `held` ([`Pending::hold`]): owed
    /// as one [`EventKind::Resync`]
    pub(crate) events_lost: u64,
    /// malformed event lines in those frames
    pub(crate) malformed_lost: u64,
    /// answers still to come for requests that timed out: skipped
    pub(crate) stale: usize,
    /// a hello was sent and the daemon's challenge is still to come (a
    /// connection of [`Client::over_command`]): it comes before any answer
    pub(crate) hello: bool,
    /// Optional per-instance byte cap for unit tests (avoids multi-MiB test allocations).
    #[cfg(test)]
    max_held_bytes: Option<usize>,
}

impl Pending {
    #[cfg(test)]
    pub(crate) fn with_max_bytes(max_bytes: usize) -> Self {
        Self { max_held_bytes: Some(max_bytes), ..Self::default() }
    }

    fn max_held_bytes(&self) -> usize {
        #[cfg(test)]
        if let Some(n) = self.max_held_bytes {
            return n;
        }
        MAX_HELD_BYTES
    }
    /// Keep a live frame for later. Past [`MAX_HELD`] samples or event
    /// frames, [`MAX_EVENTS`] events or [`MAX_HELD_BYTES`] in all the
    /// oldest go (events are counted as lost), and so does a directory with
    /// no sample between it and the next.
    pub(crate) fn hold(&mut self, ty: u8, p: Vec<u8>) {
        self.held_bytes += p.len();
        match ty {
            resp::LIVE => self.held_live += 1,
            resp::EVENTS => {
                self.held_events += 1;
                self.held_event_count += event_lines(&p);
            }
            _ => {}
        }
        self.held.push_back((ty, p));
        let last = self.held.len() - 1;
        self.drop_superseded(last);
        let max_bytes = self.max_held_bytes();
        loop {
            let live = self.held_live > MAX_HELD || self.held_bytes > max_bytes;
            let events = self.held_events > MAX_HELD || self.held_event_count > MAX_EVENTS || self.held_bytes > max_bytes;
            if !live && !events {
                break;
            }
            // the frame just held stays
            let old = self.held.len() - 1;
            let Some(i) = self.held.range(..old).position(|(t, _)| *t == resp::LIVE && live || *t == resp::EVENTS && events) else { break };
            let Some((t, f)) = self.held.remove(i) else { break };
            self.released(t, &f);
            if t == resp::EVENTS {
                let (events, malformed) = lost_in(&f);
                self.events_lost = self.events_lost.saturating_add(events);
                self.malformed_lost = self.malformed_lost.saturating_add(malformed);
            }
            self.drop_superseded(i);
        }
    }

    /// Drop the directory before position `i` if the next frame from there
    /// on that is not events is a directory too: no sample needs it.
    pub(crate) fn drop_superseded(&mut self, i: usize) {
        let i = i.min(self.held.len());
        let not_events = |(t, _): &(u8, Vec<u8>)| *t != resp::EVENTS;
        let Some(before) = self.held.range(..i).rposition(not_events) else { return };
        let after = self.held.range(i..).find(|f| not_events(f));
        if self.held[before].0 == resp::DIRECTORY
            && after.is_some_and(|f| f.0 == resp::DIRECTORY)
            && let Some((t, f)) = self.held.remove(before)
        {
            self.released(t, &f);
        }
    }

    /// Count a frame that is no longer held.
    pub(crate) fn released(&mut self, ty: u8, p: &[u8]) {
        self.held_bytes -= p.len();
        match ty {
            resp::LIVE => self.held_live -= 1,
            resp::EVENTS => {
                self.held_events -= 1;
                self.held_event_count -= event_lines(p);
            }
            _ => {}
        }
    }

    /// The oldest held frame.
    pub(crate) fn pop(&mut self) -> Option<(u8, Vec<u8>)> {
        let f = self.held.pop_front()?;
        self.released(f.0, &f.1);
        Some(f)
    }

    /// Take the held `H` frames, oldest first; the samples stay held.
    pub(crate) fn take_events(&mut self) -> Vec<Vec<u8>> {
        if self.held_events == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.held_events);
        let mut rest = VecDeque::with_capacity(self.held.len());
        for (ty, p) in std::mem::take(&mut self.held) {
            if ty == resp::EVENTS {
                self.released(ty, &p);
                out.push(p);
            } else {
                rest.push_back((ty, p));
            }
        }
        self.held = rest;
        out
    }

    /// Wait for the answer to the request just sent: the first frame that
    /// is not a live one (`L`, `D`; those are held) and not the late answer
    /// of a request that timed out (skipped). Its type must be in `want`;
    /// an `E` is the error it names. With `directory`, the answer is the
    /// `D` of a subscribe instead. `timeout` is how long the answer may
    /// take to start arriving, or stall once it has: live samples do not
    /// count as progress. `end` is when the whole answer must be there,
    /// progress or not. A timeout leaves the answer to be skipped when it
    /// comes.
    pub(crate) fn await_answer(
        &mut self,
        conn: &mut Conn,
        want: &[u8],
        timeout: Option<Duration>,
        end: Option<Instant>,
        directory: bool,
    ) -> Result<(u8, Vec<u8>), ConnError> {
        let deadline = |t: Option<Duration>| [deadline(t), end].into_iter().flatten().min();
        let mut until = deadline(timeout);
        // bytes of the answer seen so far, to renew the deadline on progress
        let mut seen = 0;
        loop {
            while let Some((ty, p)) = conn.poll_frame()? {
                seen = 0;
                if self.hello {
                    self.hello = false;
                    auth::check_open(ty, &p)?;
                    continue;
                }
                match ty {
                    resp::DIRECTORY if directory => return Ok((ty, p)),
                    resp::LIVE | resp::DIRECTORY | resp::EVENTS => self.hold(ty, p),
                    _ if self.stale > 0 => self.stale -= 1,
                    resp::ERR => return Err(ConnError::from_err_frame(&p)),
                    _ if want.contains(&ty) => return Ok((ty, p)),
                    _ => return Err(ConnError::corrupt("answer of another type")),
                }
            }
            // this request's answer is arriving: more of it renews the
            // deadline (a sample or an abandoned answer arriving does not)
            let answer = |t: u8| {
                !self.hello && if directory { t == resp::DIRECTORY } else { t != resp::LIVE && t != resp::DIRECTORY && t != resp::EVENTS && self.stale == 0 }
            };
            if conn.partial_type().is_some_and(answer) && conn.buffered() > seen {
                seen = conn.buffered();
                until = deadline(timeout);
            }
            let wait = match until {
                Some(u) => {
                    let left = u.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        self.stale += usize::from(!directory);
                        return Err(ConnError::Timeout);
                    }
                    Some(left)
                }
                None => None,
            };
            match conn.fill(wait)? {
                Fill::Ready => {}
                Fill::Eof => return Err(conn.eof_error()),
                Fill::WouldBlock => {
                    self.stale += usize::from(!directory);
                    return Err(ConnError::Timeout);
                }
            }
        }
    }

    /// Send one request (`frame`: exactly one, not a subscribe) and wait
    /// for its answer, one of the types in `want`, at most `within` in all.
    pub(crate) fn request(
        &mut self,
        conn: &mut Conn,
        frame: &[u8],
        want: &[u8],
        timeout: Option<Duration>,
        within: Option<Duration>,
    ) -> Result<(u8, Vec<u8>), ConnError> {
        // the answer must be the one frame after it that is not a live one
        let one = frame.first_chunk::<4>().is_some_and(|h| u32::from_le_bytes(*h) as usize == frame.len() - 4 && frame.len() > 4);
        if !one || frame[4] == req::SUBSCRIBE {
            let e = "a request must be one frame, and not a subscribe (Client::subscribe)";
            return Err(ConnError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e)));
        }
        let end = deadline(within);
        conn.send_req(frame, shorter(timeout, within))?;
        self.await_answer(conn, want, timeout, end, false)
    }

    /// Wait up to `wait` for a non-live answer frame (or EOF) to become
    /// buffered, holding interleaved live frames. Never marks a request stale.
    pub(crate) fn wait_answer_ready(&mut self, conn: &mut Conn, wait: Duration) -> Result<bool, ConnError> {
        let until = deadline(Some(wait));
        loop {
            while let Some(ty) = conn.peek_complete_type()? {
                if self.hello {
                    if let Some((ty, p)) = conn.poll_frame()? {
                        self.hello = false;
                        auth::check_open(ty, &p)?;
                    }
                    continue;
                }
                if matches!(ty, resp::LIVE | resp::DIRECTORY | resp::EVENTS) {
                    if let Some((ty, p)) = conn.poll_frame()? {
                        self.hold(ty, p);
                    }
                    continue;
                }
                if self.stale > 0 {
                    let _ = conn.poll_frame_ref()?;
                    self.stale -= 1;
                    continue;
                }
                return Ok(true);
            }
            let left = match until {
                Some(u) => {
                    let rem = u.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Ok(false);
                    }
                    Some(rem)
                }
                None => None,
            };
            match conn.fill(left)? {
                Fill::Ready => {}
                Fill::Eof => return Ok(true),
                Fill::WouldBlock => return Ok(false),
            }
        }
    }
}
