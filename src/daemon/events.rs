//! Events on the live stream (`s` with `SUBSCRIBE_EVENTS`; docs/PROTOCOL.md,
//! "Events"): while a subscriber asks for them, the daemon keeps what it
//! last saw of the listening sockets, and after each sample says what
//! changed, one `H` frame per privacy view, through a bounded queue per
//! subscriber.
use crate::proto::events::{self, EventKind};
use crate::proto::listening::Listener;
use crate::proto::{self, resp};
use std::collections::{BTreeMap, VecDeque};
use std::net::IpAddr;
use std::rc::Rc;

/// How often the listening sockets are read for events (as for a `t`).
pub(super) const LISTENING_EVERY_NS: u64 = 5_000_000_000;
/// Most events of one pass; past it the pass is a `resync` for everyone.
pub(super) const MAX_PER_PASS: usize = 4096;
/// A subscriber's queue: at most this many events, or bytes of frames,
/// wait for it; past either, the queue is dropped for one `resync`.
pub(super) const QUEUE_EVENTS: usize = 1024;
pub(super) const QUEUE_BYTES: usize = 256 << 10;
/// Events go to a subscriber's output only while less than this of it is
/// unread (samples and answers do not wait for events).
pub(super) const HOLD_OUT: usize = 256 << 10;

/// What a connection may see of an event: the `[api]` disclosure settings
/// applied to its session (`api::disclose`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct View {
    /// `proc_args`: a listening process's command line
    pub(super) args: bool,
}

impl View {
    /// The views, as an index into a pass's frames.
    pub(super) fn index(self) -> usize {
        usize::from(self.args)
    }
}

/// One subscriber's events not yet in its output.
pub(super) struct Queue {
    pub(super) view: View,
    frames: VecDeque<(Rc<Vec<u8>>, usize)>,
    events: usize,
    bytes: usize,
    /// events lost since the last `resync` went out
    dropped: u64,
    /// timestamp (ms) of the latest drop, emitted with the `resync` frame
    dropped_t_ms: i64,
}

impl Queue {
    pub(super) fn new(view: View) -> Queue {
        Queue { view, frames: VecDeque::new(), events: 0, bytes: 0, dropped: 0, dropped_t_ms: 0 }
    }

    /// Queue a frame of `n` events (stamped `t_ms`); past the bounds, drop
    /// what waits and the frame, and owe a `resync`.
    pub(super) fn push(&mut self, frame: Rc<Vec<u8>>, n: usize, t_ms: i64) {
        if self.events + n > QUEUE_EVENTS || self.bytes + frame.len() > QUEUE_BYTES {
            self.dropped += (self.events + n) as u64;
            self.dropped_t_ms = t_ms;
            self.frames.clear();
            self.events = 0;
            self.bytes = 0;
            return;
        }
        self.events += n;
        self.bytes += frame.len();
        self.frames.push_back((frame, n));
    }

    /// Move what waits into `out` while less than `HOLD_OUT` of the
    /// output is unread (`pending`): the `resync` owed first, then the
    /// frames in order.
    pub(super) fn drain(&mut self, out: &mut Vec<u8>, mut pending: usize) {
        if self.dropped > 0 && pending < HOLD_OUT {
            let before = out.len();
            resync_frame(out, self.dropped_t_ms, self.dropped);
            pending += out.len() - before;
            self.dropped = 0;
        }
        while self.dropped == 0 && pending < HOLD_OUT {
            let Some((f, n)) = self.frames.pop_front() else { break };
            out.extend_from_slice(&f);
            pending += f.len();
            self.events -= n;
            self.bytes -= f.len();
        }
    }

    /// Lose `n` events (a pass too large to send): drop what waits, and
    /// owe a `resync`.
    pub(super) fn lose(&mut self, n: usize, t_ms: i64) {
        self.dropped += (self.events + n) as u64;
        self.dropped_t_ms = t_ms;
        self.frames.clear();
        self.events = 0;
        self.bytes = 0;
    }

    /// Events waiting (tests and the cost measurement).
    #[cfg(test)]
    pub(super) fn waiting(&self) -> (usize, usize, u64) {
        (self.events, self.bytes, self.dropped)
    }
}

/// A `H` frame of one `resync`.
fn resync_frame(out: &mut Vec<u8>, t_ms: i64, dropped: u64) {
    let mut s = String::new();
    events::write_header(&mut s, t_ms);
    events::write_line(&mut s, &EventKind::Resync { dropped });
    let at = proto::begin(out, resp::EVENTS);
    out.extend_from_slice(s.as_bytes());
    proto::end(out, at);
}

/// The listening socket rows are told apart by these.
type SockKey = (u8, IpAddr, u16, Option<u32>);

fn sock_key(l: &Listener) -> SockKey {
    (l.proto as u8, l.addr, l.port, l.pid)
}

/// What the daemon last saw of each source (None: not looked at yet; the
/// first look sets it without events).
#[derive(Default)]
pub(super) struct Feed {
    listeners: Option<BTreeMap<SockKey, Listener>>,
    pub(super) listening_ns: u64,
    /// the sockets could not be read (logged once while the feed runs)
    listening_failed: bool,
}

/// The events of a pass, with everything in them (command lines), to be
/// cut down per view.
pub(super) type Pass = Vec<EventKind>;

impl Feed {
    /// The listening sockets now (one row per socket and process, with
    /// command lines): opened, closed.
    pub(super) fn listeners(&mut self, now: Vec<Listener>, out: &mut Pass) {
        let first = self.listeners.is_none();
        let mut prev = self.listeners.take().unwrap_or_default();
        let mut next = BTreeMap::new();
        for l in now {
            let k = sock_key(&l);
            if prev.remove(&k).is_none() && !first {
                out.push(EventKind::ListenerOpened(l.clone()));
            }
            next.insert(k, l);
        }
        if !first {
            out.extend(prev.into_values().map(EventKind::ListenerClosed));
        }
        self.listeners = Some(next);
    }
}

impl super::Daemon<'_> {
    /// Whether a subscriber asked for events.
    pub(super) fn events_wanted(&self) -> bool {
        self.clients.iter().any(|c| c.events.is_some() && !c.dead)
    }

    /// Start keeping what the sources hold, if not yet: a first look,
    /// which sends nothing (a subscriber that asked for events is told
    /// what changes from now on).
    pub(super) fn start_feed(&mut self) {
        if self.feed.is_none() {
            let mut f = Feed::default();
            let mut p = Pass::new();
            self.look(&mut f, &mut p);
            self.feed = Some(f);
        }
    }

    /// Look at each source that is due and add what changed to `pass`.
    fn look(&mut self, f: &mut Feed, pass: &mut Pass) {
        let now_ns = crate::sys::mono_ns();
        if f.listening_ns == 0 || now_ns.saturating_sub(f.listening_ns) >= LISTENING_EVERY_NS {
            f.listening_ns = now_ns.max(1);
            // command lines only when a subscriber may have them
            let args = self.clients.iter().any(|c| c.events.as_ref().is_some_and(|q| q.view.args));
            match self.listening.collect_with(args, &[]) {
                Ok(l) => f.listeners(l.listeners, pass),
                Err(e) if !f.listening_failed => {
                    f.listening_failed = true;
                    crate::elog!("events: cannot read the listening sockets: {e}");
                }
                Err(_) => {}
            }
        }
    }

    /// After a sample: what changed since the last pass, as one frame per
    /// view, into each subscriber's queue, and from there into its output
    /// while it keeps up. Nothing is looked at while no subscriber asks.
    pub(super) fn event_pass(&mut self) {
        if !self.events_wanted() {
            self.feed = None;
            self.new_marks.clear();
            return;
        }
        self.start_feed();
        let mut f = self.feed.take().unwrap_or_default();
        let mut pass: Pass = std::mem::take(&mut self.new_marks);
        self.look(&mut f, &mut pass);
        self.feed = Some(f);
        self.deliver(&pass);
    }

    /// Queue `pass` for every subscriber that asked for events and move
    /// what it can take into its output.
    pub(super) fn deliver(&mut self, pass: &Pass) {
        let t_ms = self.sample.t.saturating_mul(1000).saturating_add(i64::from(self.sample_ms));
        let mut frames: [Option<Rc<Vec<u8>>>; 2] = Default::default();
        let mut text = std::mem::take(&mut self.text_buf);
        for c in &mut self.clients {
            if c.dead {
                continue;
            }
            let pending = c.pending();
            let Some(q) = c.events.as_mut() else { continue };
            if pass.len() > MAX_PER_PASS {
                q.lose(pass.len(), t_ms);
            } else if !pass.is_empty() {
                let f = frames[q.view.index()].get_or_insert_with(|| Rc::new(frame(pass, q.view, t_ms, &mut text)));
                q.push(f.clone(), pass.len(), t_ms);
            }
            q.drain(&mut c.out, pending);
        }
        super::clear_text_buf(&mut text);
        self.text_buf = text;
    }
}

/// `e` as a connection of `view` gets it.
fn for_view(e: &EventKind, view: View) -> std::borrow::Cow<'_, EventKind> {
    use std::borrow::Cow;
    match e {
        EventKind::ListenerOpened(l) | EventKind::ListenerClosed(l) if !view.args && l.args.is_some() => {
            let mut b = l.clone();
            b.args = None;
            Cow::Owned(if matches!(e, EventKind::ListenerOpened(_)) { EventKind::ListenerOpened(b) } else { EventKind::ListenerClosed(b) })
        }
        _ => Cow::Borrowed(e),
    }
}

/// The `H` frame of `pass` for `view`, taken at `t_ms`.
pub(super) fn frame(pass: &Pass, view: View, t_ms: i64, text: &mut String) -> Vec<u8> {
    text.clear();
    events::write_header(text, t_ms);
    for e in pass {
        events::write_line(text, &for_view(e, view));
    }
    let mut out = Vec::with_capacity(5 + text.len());
    let at = proto::begin(&mut out, resp::EVENTS);
    out.extend_from_slice(text.as_bytes());
    proto::end(&mut out, at);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(p: &Pass) -> Vec<&str> {
        p.iter().map(|e| e.name()).collect()
    }

    #[test]
    fn listeners_open_and_close() {
        let mut f = Feed::default();
        let mut p = Pass::new();
        let l = |port: u16, pid: u32| {
            let mut l = Listener::new(crate::proto::listening::Proto::Tcp, "127.0.0.1".parse().unwrap(), port);
            l.pid = Some(pid);
            l.args = Some("srv --token hunter2".into());
            l
        };
        f.listeners(vec![l(22, 1)], &mut p);
        assert!(p.is_empty());
        f.listeners(vec![l(22, 1), l(8080, 7), l(8080, 8)], &mut p);
        f.listeners(vec![l(22, 1), l(8080, 8)], &mut p);
        assert_eq!(names(&p), ["listener.opened", "listener.opened", "listener.closed"]);
        // command lines only to a view that gets them
        let mut s = String::new();
        let with = frame(&p, View { args: true }, 5, &mut s);
        let without = frame(&p, View { args: false }, 5, &mut s);
        assert!(String::from_utf8_lossy(&with).contains("hunter2"));
        assert!(!String::from_utf8_lossy(&without).contains("hunter2"));
        assert_eq!(events::parse(&without[5..]).unwrap().events.len(), 3);
    }

    #[test]
    fn a_queue_that_overflows_owes_one_resync() {
        let mut q = Queue::new(View { args: false });
        let f = Rc::new(vec![0u8; 100]);
        for _ in 0..QUEUE_EVENTS / 4 {
            q.push(f.clone(), 4, 5);
        }
        assert_eq!(q.waiting(), (QUEUE_EVENTS, QUEUE_EVENTS / 4 * 100, 0));
        q.push(f.clone(), 1, 7);
        assert_eq!(q.waiting(), (0, 0, QUEUE_EVENTS as u64 + 1));
        q.push(f.clone(), 2, 10);
        // nothing goes out while the client is behind
        let mut out = Vec::new();
        q.drain(&mut out, HOLD_OUT);
        assert!(out.is_empty());
        q.drain(&mut out, 0);
        let n = proto::frame_size(&out, usize::MAX).unwrap().unwrap();
        assert_eq!(out[4], resp::EVENTS);
        let batch = events::parse(&out[5..n]).unwrap();
        assert_eq!(batch.t_ms, 7, "resync carries the drop timestamp, not a later drain time");
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].kind, EventKind::Resync { dropped: QUEUE_EVENTS as u64 + 1 });
        // then the frame queued after the overflow
        assert_eq!(&out[n..], &f[..]);
        assert_eq!(q.waiting(), (0, 0, 0));
        // a pass too large to send is lost whole
        q.push(f, 3, 20);
        q.lose(MAX_PER_PASS + 1, 21);
        assert_eq!(q.waiting(), (0, 0, MAX_PER_PASS as u64 + 4));
    }
}
