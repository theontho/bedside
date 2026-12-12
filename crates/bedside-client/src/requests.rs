//! Typed forms of requests that [`Client::request`] can also send by hand:
//! coding agents ([`AgentsRequest`], [`Client::agents`]) and history over
//! a range of [`SystemTime`]s ([`Client::history_range`]).
use crate::{Client, ConnError, RFrame, ServerError, Subscription};
use bedside_proto::{self as proto, resp};
use std::ops::Range;
use std::time::{Duration, SystemTime};

/// A coding-agents request (`g`; docs/PROTOCOL.md, "`G` object"), for
/// [`Client::agents`]. The default asks for the live agents and today's
/// totals, with details, no per-day rows and no periods.
///
/// ```
/// use bedside_client::AgentsRequest;
/// use std::time::{Duration, SystemTime};
///
/// let r = AgentsRequest::new().days_since(SystemTime::now() - Duration::from_secs(7 * 86400)).periods(Some(90)).without_details();
/// assert_eq!(r.flags(), bedside_client::proto::AGENTS_NO_DETAILS | bedside_client::proto::AGENTS_PERIODS);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentsRequest {
    since: i64,
    flags: u8,
    days: u16,
}

impl AgentsRequest {
    /// Live agents and today's totals, with details.
    pub fn new() -> AgentsRequest {
        AgentsRequest::default()
    }

    /// Add per-day rows (`days`) from the day of `t` on.
    pub fn days_since(mut self, t: SystemTime) -> AgentsRequest {
        self.since = proto::unix_secs(t).max(1);
        self
    }

    /// Leave out session ids, paths, branches and titles
    /// ([`proto::AGENTS_NO_DETAILS`]). A TCP client gets none unless the
    /// daemon's `[api] agent_details` is `all`.
    pub fn without_details(mut self) -> AgentsRequest {
        self.flags |= proto::AGENTS_NO_DETAILS;
        self
    }

    /// Add `periods`: per-kind totals for today, yesterday, the last 7 and
    /// 30 days ([`proto::AGENTS_PERIODS`]), and with `Some(days)` the last
    /// that many days too (named `<days>d`). An older daemon leaves them
    /// out.
    pub fn periods(mut self, days: Option<u16>) -> AgentsRequest {
        self.flags |= proto::AGENTS_PERIODS;
        self.days = days.unwrap_or(0);
        self
    }

    /// Leave uncached input tokens out of the rates (tokens per minute and
    /// the graphs; [`proto::AGENTS_SKIP_INPUT`]).
    pub fn skip_input(mut self) -> AgentsRequest {
        self.flags |= proto::AGENTS_SKIP_INPUT;
        self
    }

    /// Leave cached input tokens out of the rates
    /// ([`proto::AGENTS_SKIP_CACHED`]).
    pub fn skip_cached(mut self) -> AgentsRequest {
        self.flags |= proto::AGENTS_SKIP_CACHED;
        self
    }

    /// Leave output tokens out of the rates ([`proto::AGENTS_SKIP_OUTPUT`]).
    pub fn skip_output(mut self) -> AgentsRequest {
        self.flags |= proto::AGENTS_SKIP_OUTPUT;
        self
    }

    /// The `g` flags it sends.
    pub fn flags(&self) -> u8 {
        self.flags
    }

    /// The request frame.
    pub fn frame(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(16);
        let days = if self.flags & proto::AGENTS_PERIODS != 0 { self.days } else { 0 };
        proto::encode_agents_days(&mut b, self.since, self.flags, days);
        b
    }
}

/// The JSON text of a `G` answer.
fn agents_text(p: Vec<u8>) -> Result<String, ConnError> {
    String::from_utf8(p).map_err(|_| ConnError::corrupt("agents answer"))
}

/// A history request over SystemTimes as the protocol has it: whole
/// seconds, the start rounded down, the end up, the step up (at least 1 s);
/// a step over `u32::MAX` seconds is [`ServerError::BadRange`].
fn secs_of(range: &Range<SystemTime>, step: Duration) -> Result<(i64, i64, u32), ConnError> {
    // an empty or reversed range stays one when rounded outwards
    if range.end <= range.start {
        return Err(ServerError::BadRange.into());
    }
    let start = proto::unix_secs(range.start);
    let mut end = proto::unix_secs(range.end);
    if proto::system_time(end) < range.end {
        end = end.saturating_add(1);
    }
    let step = step.as_secs().saturating_add(u64::from(step.subsec_nanos() > 0));
    let step = u32::try_from(step.max(1)).map_err(|_| ServerError::BadRange)?;
    Ok((start, end, step))
}

impl Client {
    /// The host's coding agents (`g`): the `G` answer's JSON text
    /// (docs/PROTOCOL.md, "`G` object"). A daemon with agent tracking off
    /// answers [`ServerError::NoAgents`]; [`crate::Info::serves_agents`]
    /// tells beforehand.
    pub fn agents(&mut self, req: &AgentsRequest) -> Result<String, ConnError> {
        agents_text(self.request(&req.frame(), resp::AGENTS)?)
    }

    /// [`Client::history`] over a range of [`SystemTime`]s, in buckets of
    /// `step`: whole seconds, as the protocol has them (the start rounded
    /// down, the end and the step up). Buckets start at `range.start`;
    /// for buckets on whole multiples of the step, widen the range with
    /// [`proto::align`] first.
    pub fn history_range(&mut self, range: Range<SystemTime>, step: Duration, names: &[impl AsRef<str>]) -> Result<RFrame, ConnError> {
        let (s, e, st) = secs_of(&range, step)?;
        self.history(s, e, st, names)
    }
}

impl Subscription {
    /// The coding agents, as [`Client::agents`], on the subscribed
    /// connection ([`Subscription::request`]).
    pub fn agents(&mut self, req: &AgentsRequest) -> Result<String, ConnError> {
        agents_text(self.request(&req.frame(), resp::AGENTS)?)
    }

    /// History over a range of [`SystemTime`]s, as
    /// [`Client::history_range`], on the subscribed connection.
    pub fn history_range(&mut self, range: Range<SystemTime>, step: Duration, names: &[impl AsRef<str>]) -> Result<RFrame, ConnError> {
        let (s, e, st) = secs_of(&range, step)?;
        self.history(s, e, st, names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn agents_frames() {
        let mut b = Vec::new();
        proto::encode_agents(&mut b, 0, 0);
        assert_eq!(AgentsRequest::new().frame(), b);
        let t = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let r = AgentsRequest::new().days_since(t).without_details().periods(Some(90)).skip_cached();
        let mut b = Vec::new();
        proto::encode_agents_days(&mut b, 1_800_000_000, proto::AGENTS_NO_DETAILS | proto::AGENTS_PERIODS | proto::AGENTS_SKIP_CACHED, 90);
        assert_eq!(r.frame(), b);
        let r = AgentsRequest::new().skip_input().skip_output();
        assert_eq!(r.flags(), proto::AGENTS_SKIP_INPUT | proto::AGENTS_SKIP_OUTPUT);
    }

    #[test]
    fn ranges_in_whole_seconds() {
        let t = |ms: u64| UNIX_EPOCH + Duration::from_millis(ms);
        assert_eq!(secs_of(&(t(1_000_500)..t(1_060_000)), Duration::from_millis(1500)).unwrap(), (1000, 1060, 2));
        assert_eq!(secs_of(&(t(1_000_000)..t(1_060_001)), Duration::ZERO).unwrap(), (1000, 1061, 1));
        let bad = |r: Range<SystemTime>, st| matches!(secs_of(&r, st), Err(ConnError::Server(ServerError::BadRange)));
        assert!(bad(t(0)..t(1), Duration::from_secs(1 << 33)));
        assert!(bad(t(0)..t(1000), Duration::MAX));
        assert!(bad(t(1_000_900)..t(1_000_100), Duration::from_secs(1)), "reversed within a second");
        assert!(bad(t(1_000_500)..t(1_000_500), Duration::from_secs(1)), "empty");
    }
}
