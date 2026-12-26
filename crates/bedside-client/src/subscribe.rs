//! Live subscriptions, event draining, and sample views.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bedside_proto::{self as proto, Directory, LiveTime, resp};

use crate::conn::{CancelHandle, Conn, Fill};
use crate::error::ConnError;
#[cfg(doc)]
use crate::pending::MAX_HELD;
use crate::pending::{MAX_EVENTS, MAX_MALFORMED, Pending, deadline};
use crate::{Client, Event, EventKind, Malformed};

/// A subscribe that failed ([`Client::subscribe`],
/// [`Client::subscribe_events`], [`Client::subscribe_with`]): the error,
/// and the client when the connection is still usable.
///
/// A subscribe takes the [`Client`] (the [`Subscription`] owns its
/// connection from then on). When the daemon refuses it with an `E`
/// answer ([`ConnError::Server`], such as `Corrupt` from a daemon without
/// events), the connection is as it was before the subscribe, and
/// [`SubscribeError::into_client`] gives the client back to use, or to
/// subscribe again another way, without connecting again (over SSH, a new
/// session). Any other failure (I/O, a timeout, the connection closing, a
/// malformed directory) leaves no usable connection, and no client.
///
/// It converts into its [`ConnError`] (`?` in a function that returns
/// `Result<_, ConnError>`), and displays as that error.
///
/// ```
/// # #[cfg(feature = "testing")] {
/// use bedside_client::testing::FakeDaemon;
/// use bedside_client::{ConnError, ServerError};
///
/// let (client, mut daemon) = FakeDaemon::pair().unwrap();
/// // a daemon from before events refuses the flag; then subscribes plainly
/// daemon.error(bedside_client::proto::err::CORRUPT).unwrap();
/// daemon.directory(&[("cpu", 10)]).unwrap();
/// let Err(refused) = client.subscribe_events() else { panic!("subscribed") };
/// assert!(matches!(refused.error(), ConnError::Server(ServerError::Corrupt)));
/// let live = refused.into_client().unwrap().subscribe().unwrap();
/// assert_eq!(live.directory().series.len(), 1);
/// # }
/// ```
pub struct SubscribeError {
    pub(crate) error: ConnError,
    pub(crate) client: Option<Box<Client>>,
}

impl SubscribeError {
    /// A failure that took the connection with it.
    pub(crate) fn lost(error: ConnError) -> SubscribeError {
        SubscribeError { error, client: None }
    }

    /// Why the subscribe failed.
    pub fn error(&self) -> &ConnError {
        &self.error
    }

    /// Whether the client comes back ([`SubscribeError::into_client`]):
    /// the daemon refused the subscribe, and the connection is usable.
    pub fn has_client(&self) -> bool {
        self.client.is_some()
    }

    /// The client, when the daemon refused the subscribe; None when the
    /// connection was lost.
    pub fn into_client(self) -> Option<Client> {
        self.client.map(|c| *c)
    }

    /// The error and the client (as [`SubscribeError::into_client`]).
    pub fn into_parts(self) -> (ConnError, Option<Client>) {
        (self.error, self.client.map(|c| *c))
    }
}

impl From<SubscribeError> for ConnError {
    fn from(e: SubscribeError) -> ConnError {
        e.error
    }
}

impl std::fmt::Debug for SubscribeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscribeError").field("error", &self.error).field("client", &self.client.is_some()).finish()
    }
}

impl std::fmt::Display for SubscribeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, f)
    }
}

impl std::error::Error for SubscribeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

/// How long a sample may take: two sampling intervals and a second.
pub(crate) fn two_intervals(i: Duration) -> Duration {
    i.saturating_mul(2).saturating_add(Duration::from_secs(1))
}

/// A directory and its names' positions, shared by a subscription and the
/// samples it hands out.
#[derive(Debug, Default)]
pub(crate) struct Series {
    dir: Directory,
    index: HashMap<String, usize>,
}

impl Series {
    fn value(&self, values: &[i32], i: usize) -> Option<f64> {
        let v = *values.get(i)?;
        let scale = self.dir.series.get(i)?.1.max(1);
        (v != proto::NONE).then(|| v as f64 / scale as f64)
    }

    fn get(&self, values: &[i32], name: &str) -> Option<f64> {
        self.value(values, *self.index.get(name)?)
    }

    fn iter<'a>(&'a self, values: &'a [i32]) -> impl Iterator<Item = (&'a str, Option<f64>)> + 'a {
        self.dir.series.iter().enumerate().map(move |(i, (n, _))| (n.as_str(), self.value(values, i)))
    }
}

/// Live samples from a daemon ([`Client::subscribe`]).
pub struct Subscription {
    pub(crate) conn: Conn,
    pub(crate) timeout: Option<Duration>,
    pub(crate) series: Arc<Series>,
    pub(crate) values: Vec<i32>,
    pub(crate) time: LiveTime,
    /// the frame being read
    pub(crate) buf: Vec<u8>,
    /// samples held while a request waited, late answers to skip
    pub(crate) pend: Pending,
    /// the sampling interval, from the last info read
    pub(crate) interval: Option<Duration>,
    /// events not yet taken, oldest first (at most [`MAX_EVENTS`])
    pub(crate) events: VecDeque<Event>,
    /// event lines that did not read, oldest first (at most
    /// [`MAX_MALFORMED`])
    pub(crate) malformed: VecDeque<Malformed>,
    /// malformed lines dropped since the last drain
    pub(crate) malformed_dropped: u64,
}

/// What [`Subscription::drain_events`] took: the events and the event
/// lines that did not read since the last drain.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Drained {
    /// the events, oldest first; an [`EventKind::Resync`] stands where
    /// events were lost
    pub events: Vec<Event>,
    /// the event lines that did not read, oldest first (at most
    /// [`MAX_MALFORMED`]), for the client to log
    pub malformed: Vec<Malformed>,
    /// the events lost: the sum of the [`EventKind::Resync`]s among
    /// `events` (0: none; else ask for the state again)
    pub dropped: u64,
    /// the malformed lines lost past [`MAX_MALFORMED`]
    pub malformed_dropped: u64,
}

impl Drained {
    /// Nothing arrived.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.malformed.is_empty() && self.malformed_dropped == 0
    }
}

impl Subscription {
    /// Take in the directory in `buf`.
    pub(crate) fn set_directory(&mut self) -> Result<(), ConnError> {
        let dir = proto::decode_directory(&self.buf).map_err(|_| ConnError::corrupt("directory"))?;
        let index = dir.series.iter().enumerate().map(|(i, (n, _))| (n.clone(), i)).collect();
        self.series = Arc::new(Series { dir, index });
        Ok(())
    }

    /// Read the frames already buffered: directories are taken in, an `E`
    /// is an error, other frames are skipped. True when a sample was
    /// decoded: with `all` the last of them, else the first (and the
    /// frames after it stay buffered).
    fn take_buffered(&mut self, all: bool) -> Result<bool, ConnError> {
        let mut got = false;
        while let Some(ty) = self.next_frame()? {
            match ty {
                resp::DIRECTORY => self.set_directory()?,
                resp::LIVE => {
                    self.time = proto::decode_live(&self.buf, &mut self.values).map_err(|_| ConnError::corrupt("live sample"))?;
                    got = true;
                    if !all {
                        break;
                    }
                }
                resp::EVENTS => {
                    let p = std::mem::take(&mut self.buf);
                    self.keep_events(&p);
                    self.buf = p;
                }
                // the late answer of a request that timed out
                _ if self.pend.stale > 0 => self.pend.stale -= 1,
                resp::ERR => return Err(ConnError::from_err_frame(&self.buf)),
                _ => {}
            }
        }
        Ok(got)
    }

    /// Keep the events of a `H` payload; past [`MAX_EVENTS`] those waiting
    /// are dropped for one [`EventKind::Resync`].
    pub(crate) fn keep_events(&mut self, payload: &[u8]) {
        // (what is past the bounds is counted, not held)
        let (t_ms, mut new, bad, past, bad_past) = match proto::events::parse_bounded(payload, MAX_EVENTS, MAX_MALFORMED) {
            Ok(f) => (f.t_ms, f.events, f.malformed, f.dropped, f.malformed_dropped),
            Err(_) => {
                let first = String::from_utf8_lossy(payload.split(|&b| b == b'\n').next().unwrap_or_default()).into_owned();
                (0, Vec::new(), vec![Malformed::new(&first, "an events frame without its t= header, or not UTF-8")], 0, 0)
            }
        };
        let bad_past = bad_past.saturating_add(std::mem::take(&mut self.pend.malformed_lost));
        self.malformed_dropped = self.malformed_dropped.saturating_add(bad_past);
        for m in bad {
            if self.malformed.len() == MAX_MALFORMED {
                self.malformed.pop_front();
                self.malformed_dropped = self.malformed_dropped.saturating_add(1);
            }
            self.malformed.push_back(m);
        }
        let mut lost = std::mem::take(&mut self.pend.events_lost).saturating_add(past);
        if self.events.len() + new.len() + usize::from(lost > 0) > MAX_EVENTS {
            for e in self.events.drain(..).chain(new.drain(..)) {
                lost = lost.saturating_add(match e.kind {
                    EventKind::Resync { dropped } => dropped,
                    _ => 1,
                });
            }
        }
        if lost > 0 {
            self.events.push_back(Event::new(t_ms, EventKind::Resync { dropped: lost }));
        }
        self.events.extend(new);
    }

    /// Flush any event/malformed drop counts recorded by [`Pending::hold`] when
    /// older `H` frames were evicted and no newer `H` frame has arrived to carry
    /// them.
    fn flush_lost_events(&mut self) {
        let bad = std::mem::take(&mut self.pend.malformed_lost);
        self.malformed_dropped = self.malformed_dropped.saturating_add(bad);
        let mut lost = std::mem::take(&mut self.pend.events_lost);
        if lost == 0 {
            return;
        }
        if self.events.len() + 1 > MAX_EVENTS {
            for e in self.events.drain(..) {
                lost = lost.saturating_add(match e.kind {
                    EventKind::Resync { dropped } => dropped,
                    _ => 1,
                });
            }
        }
        self.events.push_back(Event::new(0, EventKind::Resync { dropped: lost }));
    }

    /// Read what has arrived without waiting: events are kept, samples
    /// held for [`Subscription::next`] and the others. Ok(false): the
    /// connection ended.
    fn pull_events(&mut self) -> Result<bool, ConnError> {
        for f in self.pend.take_events() {
            self.keep_events(&f);
        }
        loop {
            while let Some((ty, p)) = self.conn.poll_frame()? {
                match ty {
                    resp::EVENTS => self.keep_events(&p),
                    resp::LIVE | resp::DIRECTORY => self.pend.hold(ty, p),
                    _ if self.pend.stale > 0 => self.pend.stale -= 1,
                    resp::ERR => return Err(ConnError::from_err_frame(&p)),
                    _ => {}
                }
            }
            match self.conn.fill(Some(Duration::ZERO))? {
                Fill::Ready => {}
                Fill::WouldBlock => {
                    self.flush_lost_events();
                    return Ok(true);
                }
                Fill::Eof => {
                    self.flush_lost_events();
                    return Ok(false);
                }
            }
        }
    }

    /// Take what has arrived of events ([`Client::subscribe_events`]),
    /// without waiting: the events, oldest first, and the event lines
    /// that did not read, with how many of each were lost
    /// ([`Drained`]). Samples that arrived with them stay for
    /// [`Subscription::next`] and the others. Empty when nothing has (and
    /// always on a subscription without events). A connection that ended
    /// gives what it sent first, then [`ConnError::Closed`].
    ///
    /// The daemon keeps at most 1024 events for a subscriber that does not
    /// read them; past that, and past [`MAX_EVENTS`] here, they are
    /// dropped for one [`EventKind::Resync`], in its place among the
    /// events ([`Drained::dropped`] adds them up): ask for the state again.
    ///
    /// The lines that did not read ([`Drained::malformed`], at most
    /// [`MAX_MALFORMED`]; past it the oldest are dropped) are what a daemon
    /// never sends, kept for the client to log. They are not events: an
    /// event of a name this version does not know is not one of them but
    /// an [`EventKind::Unknown`].
    pub fn drain_events(&mut self) -> Result<Drained, ConnError> {
        let open = self.pull_events()?;
        // (a count of lost lines is news too, even with nothing else left)
        if !open && self.events.is_empty() && self.malformed.is_empty() && self.malformed_dropped == 0 {
            return Err(self.conn.eof_error());
        }
        let events: Vec<Event> = self.events.drain(..).collect();
        let dropped = events
            .iter()
            .map(|e| match e.kind {
                EventKind::Resync { dropped } => dropped,
                _ => 0,
            })
            .fold(0u64, u64::saturating_add);
        Ok(Drained { events, malformed: self.malformed.drain(..).collect(), dropped, malformed_dropped: std::mem::take(&mut self.malformed_dropped) })
    }

    /// The next event ([`Client::subscribe_events`]), waiting up to
    /// `timeout` for it (None: no limit; a deadline for the whole wait):
    /// [`ConnError::Timeout`] if none comes. Samples that arrive meanwhile
    /// are held, as during a request.
    pub fn next_event(&mut self, timeout: Option<Duration>) -> Result<Event, ConnError> {
        let until = deadline(timeout);
        loop {
            let open = self.pull_events()?;
            if let Some(e) = self.events.pop_front() {
                return Ok(e);
            }
            if !open {
                return Err(self.conn.eof_error());
            }
            let wait = match until {
                Some(u) => {
                    let left = u.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(ConnError::Timeout);
                    }
                    Some(left)
                }
                None => None,
            };
            match self.conn.fill(wait)? {
                Fill::Ready => {}
                Fill::Eof => {}
                Fill::WouldBlock => return Err(ConnError::Timeout),
            }
        }
    }

    /// The next frame into `buf`: a held one first, else one the
    /// connection has buffered.
    fn next_frame(&mut self) -> Result<Option<u8>, ConnError> {
        if let Some((ty, p)) = self.pend.pop() {
            self.buf = p;
            return Ok(Some(ty));
        }
        self.conn.poll_frame_into(&mut self.buf)
    }

    /// Send a request frame (built with [`proto`]: exactly one request,
    /// not a subscribe) on the subscribed connection and wait for its
    /// answer, of type `want`: its payload. Live samples that arrive
    /// meanwhile are held (at most [`MAX_HELD`]; past that the oldest are
    /// dropped) and taken by the next [`Subscription::next`],
    /// [`Subscription::latest`] or [`Subscription::latest_or_wait`], in
    /// the order they came.
    ///
    /// The daemon answers requests in the order sent, between its samples.
    /// An answer of another type than `want` is [`ConnError::Corrupt`]; an
    /// `E` answer is the error it names ([`ConnError::Server`]), and the
    /// subscription goes on.
    ///
    /// The timeout ([`Subscription::set_timeout`]) is how long the answer
    /// may take to start arriving or stall once it has (samples arriving
    /// meanwhile do not extend it). A request that times out gets
    /// [`ConnError::Timeout`] and the subscription stays usable: its
    /// answer, when it comes, is skipped. A call cancelled from another
    /// thread ([`Subscription::cancel_handle`]) returns
    /// [`ConnError::Closed`], and the connection is gone, as for
    /// [`CancelHandle::cancel`].
    ///
    /// The samples held do not show on the connection's descriptor: a
    /// program that polls it ([`Subscription::conn`]) calls
    /// [`Subscription::latest`] or [`Subscription::try_next`] after a
    /// request.
    pub fn request(&mut self, frame: &[u8], want: u8) -> Result<Vec<u8>, ConnError> {
        let t = self.timeout;
        self.with_timeout(t).request(frame, want)
    }

    /// The daemon's sampling interval, as its info said
    /// ([`Client::info`] before subscribing, or [`Subscription::info`]),
    /// or as set with [`Subscription::set_interval`].
    pub fn interval(&self) -> Option<Duration> {
        self.interval
    }

    /// Say what the daemon's sampling interval is, for
    /// [`Subscription::sample_wait`] (the timeout stays as it is).
    pub fn set_interval(&mut self, interval: Option<Duration>) {
        self.interval = interval;
    }

    /// How long to wait for a sample before a host counts as silent: two
    /// sampling intervals and a second, when the interval is known
    /// ([`Subscription::interval`]); else the subscription's timeout. For
    /// [`Subscription::latest_or_wait`]:
    ///
    /// ```no_run
    /// # fn main() -> Result<(), bedside_client::ConnError> {
    /// # let mut live = bedside_client::Client::open("/run/user/1000/bedside.sock", None)?.subscribe()?;
    /// let wait = live.sample_wait();
    /// let s = live.latest_or_wait(wait)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn sample_wait(&self) -> Option<Duration> {
        self.interval.map(two_intervals).or(self.timeout)
    }

    fn sample(&self) -> Sample<'_> {
        Sample { time: self.time, sub: self }
    }

    /// Take the buffered samples and what has arrived, without waiting;
    /// true when a sample was decoded (the newest of them is current).
    fn take_latest(&mut self) -> Result<bool, ConnError> {
        let mut got = false;
        loop {
            got |= self.take_buffered(true)?;
            match self.conn.fill(Some(Duration::ZERO))? {
                Fill::Ready => {}
                Fill::WouldBlock => return Ok(got),
                Fill::Eof if got => return Ok(true),
                Fill::Eof => return Err(self.conn.eof_error()),
            }
        }
    }

    /// Wait for one more sample, until `until` (None: no limit).
    fn wait_one(&mut self, until: Option<Instant>) -> Result<(), ConnError> {
        loop {
            if self.take_buffered(false)? {
                return Ok(());
            }
            let wait = match until {
                Some(u) => {
                    // checked here: a peer that keeps sending other frames
                    // would keep fill(0) Ready past the deadline
                    let left = u.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(ConnError::Timeout);
                    }
                    Some(left)
                }
                None => None,
            };
            match self.conn.fill(wait)? {
                Fill::Ready => {}
                Fill::Eof => return Err(self.conn.eof_error()),
                Fill::WouldBlock => return Err(ConnError::Timeout),
            }
        }
    }

    /// Wait for the next sample, up to the timeout ([`Subscription::set_timeout`];
    /// it starts as the client's), whatever else arrives meanwhile. A sample comes every sampling interval,
    /// the info's `interval`: set the timeout above it for a daemon that
    /// samples less often than every few seconds. A new directory on the
    /// way is taken in.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Sample<'_>, ConnError> {
        self.wait_one(deadline(self.timeout))?;
        Ok(self.sample())
    }

    /// The next sample if one has arrived, without waiting: Ok(None) when
    /// none has. Samples after it stay for the next call.
    pub fn try_next(&mut self) -> Result<Option<Sample<'_>>, ConnError> {
        loop {
            if self.take_buffered(false)? {
                return Ok(Some(self.sample()));
            }
            match self.conn.fill(Some(Duration::ZERO))? {
                Fill::Ready => {}
                Fill::Eof => return Err(self.conn.eof_error()),
                Fill::WouldBlock => return Ok(None),
            }
        }
    }

    /// Take every sample that has arrived since the last call, without
    /// waiting, and return the newest: Ok(None) when none has. For a
    /// program that looks on its own schedule: it never falls behind, as
    /// older samples are dropped. A connection that ended after a sample
    /// gives that sample, and [`ConnError::Closed`] on the next call.
    ///
    /// Events that arrived with the samples are not dropped: they wait for
    /// [`Subscription::drain_events`], which a program with events calls each
    /// tick too (crate docs, "Events").
    pub fn latest(&mut self) -> Result<Option<Sample<'_>>, ConnError> {
        let got = self.take_latest()?;
        Ok(got.then(|| self.sample()))
    }

    /// The newest sample that has arrived since the last call, as
    /// [`Subscription::latest`]; when none has, wait up to `timeout` for
    /// the next one (None: no limit), and [`ConnError::Timeout`] if it does
    /// not come. For a program on its own schedule that must show
    /// something each tick. (`timeout` is a deadline for the whole wait,
    /// not the subscription's timeout.) It returns a sample only: events
    /// that arrive meanwhile wait for [`Subscription::drain_events`].
    ///
    /// ```no_run
    /// # fn main() -> Result<(), bedside_client::ConnError> {
    /// # let mut live = bedside_client::Client::open("/run/user/1000/bedside.sock", None)?.subscribe()?;
    /// use std::time::Duration;
    /// loop {
    ///     let s = live.latest_or_wait(Some(Duration::from_secs(5)))?;
    ///     println!("{}: cpu {:?} %", s.time(), s.get("cpu"));
    ///     std::thread::sleep(Duration::from_secs(1));
    /// }
    /// # }
    /// ```
    pub fn latest_or_wait(&mut self, timeout: Option<Duration>) -> Result<Sample<'_>, ConnError> {
        if !self.take_latest()? {
            self.wait_one(deadline(timeout))?;
        }
        Ok(self.sample())
    }

    /// How long [`Subscription::next`] waits, and a request its answer
    /// (None: no limit).
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    /// The timeout of [`Subscription::next`].
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// A handle that cancels a [`Subscription::next`] blocked in another
    /// thread ([`CancelHandle::cancel`]).
    pub fn cancel_handle(&self) -> std::io::Result<CancelHandle> {
        self.conn.cancel_handle()
    }

    /// The series the samples carry.
    pub fn directory(&self) -> &Directory {
        &self.series.dir
    }

    /// The connection (its descriptor can be polled for the next sample).
    pub fn conn(&mut self) -> &mut Conn {
        &mut self.conn
    }
}

/// One live sample: a value per series of the directory. It borrows the
/// [`Subscription`]; [`Sample::to_owned`] keeps it.
pub struct Sample<'a> {
    time: LiveTime,
    sub: &'a Subscription,
}

impl Sample<'_> {
    /// When it was taken, Unix seconds (rounded down).
    pub fn time(&self) -> i64 {
        self.time.secs
    }

    /// When it was taken, Unix milliseconds.
    pub fn time_ms(&self) -> i64 {
        self.time.unix_ms()
    }

    /// Milliseconds past [`Sample::time`] (0 to 999). Samples of a daemon
    /// whose `interval` is under a second share a second, and differ here.
    pub fn subsec_millis(&self) -> u16 {
        self.time.millis
    }

    /// The sample's time as the daemon sent it.
    pub fn live_time(&self) -> LiveTime {
        self.time
    }

    /// The real value of series `name` (e.g. `cpu` in %, `mem.used` in
    /// MiB), if the host has it and it was measured this time.
    pub fn get(&self, name: &str) -> Option<f64> {
        self.sub.series.get(&self.sub.values, name)
    }

    /// Every series and its real value, in directory order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Option<f64>)> + '_ {
        self.sub.series.iter(&self.sub.values)
    }

    /// The series of the sample.
    pub fn directory(&self) -> &Directory {
        &self.sub.series.dir
    }

    /// A copy that does not borrow the subscription (it shares the
    /// directory), to keep or send to another thread.
    pub fn to_owned(&self) -> OwnedSample {
        OwnedSample { time: self.time, series: self.sub.series.clone(), values: self.sub.values.clone() }
    }
}

/// A live sample of its own ([`Sample::to_owned`]): `Send + 'static`.
#[derive(Debug, Clone)]
pub struct OwnedSample {
    time: LiveTime,
    series: Arc<Series>,
    values: Vec<i32>,
}

impl OwnedSample {
    /// When it was taken, Unix seconds, as [`Sample::time`].
    pub fn time(&self) -> i64 {
        self.time.secs
    }

    /// When it was taken, Unix milliseconds, as [`Sample::time_ms`].
    pub fn time_ms(&self) -> i64 {
        self.time.unix_ms()
    }

    /// Milliseconds past [`OwnedSample::time`], as [`Sample::subsec_millis`].
    pub fn subsec_millis(&self) -> u16 {
        self.time.millis
    }

    /// The sample's time as the daemon sent it.
    pub fn live_time(&self) -> LiveTime {
        self.time
    }

    /// The real value of series `name`, as [`Sample::get`].
    pub fn get(&self, name: &str) -> Option<f64> {
        self.series.get(&self.values, name)
    }

    /// Every series and its real value, in directory order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Option<f64>)> + '_ {
        self.series.iter(&self.values)
    }

    /// The series of the sample.
    pub fn directory(&self) -> &Directory {
        &self.series.dir
    }
}

impl From<Sample<'_>> for OwnedSample {
    fn from(s: Sample<'_>) -> OwnedSample {
        s.to_owned()
    }
}
