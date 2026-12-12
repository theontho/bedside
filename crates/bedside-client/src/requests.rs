//! Typed forms of requests that [`Client::request`] can also send by hand:
//! coding agents ([`AgentsRequest`], [`Client::agents`]), history over a
//! range of [`SystemTime`]s ([`Client::history_range`]), processes
//! ([`Client::processes`]) and listening sockets with environment
//! variables ([`ListeningRequest`], [`Client::listening_with`]).
use crate::{Client, ConnError, Listening, Process, Processes, RFrame, ServerError, SortKey, Subscription};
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

/// A listening-sockets request (`t`; docs/PROTOCOL.md, "Listening
/// sockets"), for [`Client::listening_with`]: the default is the plain
/// request of [`Client::listening_report`]; [`ListeningRequest::env`] adds
/// environment variables of each listener's process.
///
/// ```
/// use bedside_client::ListeningRequest;
///
/// let r = ListeningRequest::new().env(["HERDR_WORKSPACE_ID", "HC_TERMINAL_ID"]);
/// assert_eq!(r.env_names(), ["HERDR_WORKSPACE_ID", "HC_TERMINAL_ID"]);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListeningRequest {
    env: Vec<String>,
}

impl ListeningRequest {
    /// The plain request: no environment variables.
    pub fn new() -> ListeningRequest {
        ListeningRequest::default()
    }

    /// Ask for these environment variables of each listener's process too
    /// ([`proto::listening::Listener::env`], in this order; at most
    /// [`proto::listening::MAX_ENV_NAMES`] names of at most
    /// [`proto::listening::MAX_ENV_NAME`] bytes, printable ASCII without
    /// `=`). Local clients only, under the same rule as command lines: a
    /// TCP client gets [`proto::listening::EnvStatus::Withheld`]. Adds to
    /// names given before; a repeat is asked once.
    pub fn env<I, S>(mut self, names: I) -> ListeningRequest
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for n in names {
            let n = n.into();
            if !self.env.contains(&n) {
                self.env.push(n);
            }
        }
        self
    }

    /// The environment variable names asked for.
    pub fn env_names(&self) -> &[String] {
        &self.env
    }

    /// The request frame; Err for a name the protocol cannot carry, or
    /// more than [`proto::listening::MAX_ENV_NAMES`] (an
    /// [`std::io::ErrorKind::InvalidInput`] [`ConnError::Io`]).
    pub fn frame(&self) -> Result<Vec<u8>, ConnError> {
        let invalid = |m: String| ConnError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, m));
        if let Some(bad) = self.env.iter().find(|n| !proto::listening::valid_env_name(n)) {
            return Err(invalid(format!("not an environment variable name the protocol carries: {bad:?}")));
        }
        if self.env.len() > proto::listening::MAX_ENV_NAMES {
            return Err(invalid(format!("{} environment variables asked for; at most {}", self.env.len(), proto::listening::MAX_ENV_NAMES)));
        }
        let mut b = Vec::with_capacity(8 + self.env.iter().map(|n| n.len() + 2).sum::<usize>());
        proto::listening::encode_request(&mut b, &self.env);
        Ok(b)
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

/// A `P` payload as [`Processes`].
fn decode_procs(p: &[u8]) -> Result<Processes, ConnError> {
    proto::procs::parse(p).map_err(|_| ConnError::corrupt("processes"))
}

/// A `p` request frame.
fn procs_frame(key: SortKey, n: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(8);
    proto::procs::encode_request(&mut b, key, n);
    b
}

impl Client {
    /// The host's top `n` processes by `key` (`p`; docs/PROTOCOL.md,
    /// "Processes"): at most [`proto::procs::MAX_ROWS`]. Command lines
    /// come to local clients only unless the daemon's `[api] proc_args` is
    /// `all`. The daemon reads processes only while asked: the first
    /// answer after a pause has no rates ([`Processes::window`] is zero);
    /// [`Client::processes_report`] says so. A daemon that serves no
    /// processes answers [`ServerError::UnknownRequest`];
    /// [`crate::Info::serves_procs`] tells beforehand.
    pub fn processes(&mut self, key: SortKey, n: u16) -> Result<Vec<Process>, ConnError> {
        Ok(self.processes_report(key, n)?.processes)
    }

    /// [`Client::processes`] with the answer's header: the key used, the
    /// keys the host supports, how many processes there are and how long
    /// the rates are averaged over.
    pub fn processes_report(&mut self, key: SortKey, n: u16) -> Result<Processes, ConnError> {
        decode_procs(&self.request(&procs_frame(key, n), resp::PROCS)?)
    }

    /// [`Client::listening_report`] for a [`ListeningRequest`]: with
    /// environment variables of each listener's process.
    pub fn listening_with(&mut self, req: &ListeningRequest) -> Result<Listening, ConnError> {
        let t = self.timeout();
        self.listening_with_timeout(req, t)
    }

    /// [`Client::listening_with`] waiting `timeout` for this answer (None:
    /// no limit) instead of the client's timeout.
    pub fn listening_with_timeout(&mut self, req: &ListeningRequest, timeout: Option<Duration>) -> Result<Listening, ConnError> {
        crate::decode_listening(&self.request_with_timeout(&req.frame()?, resp::LISTENING, timeout)?)
    }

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
    /// The top processes, as [`Client::processes`], on the subscribed
    /// connection.
    pub fn processes(&mut self, key: SortKey, n: u16) -> Result<Vec<Process>, ConnError> {
        Ok(self.processes_report(key, n)?.processes)
    }

    /// [`Client::processes_report`] on the subscribed connection.
    pub fn processes_report(&mut self, key: SortKey, n: u16) -> Result<Processes, ConnError> {
        decode_procs(&self.request(&procs_frame(key, n), resp::PROCS)?)
    }

    /// [`Client::listening_with`] on the subscribed connection.
    pub fn listening_with(&mut self, req: &ListeningRequest) -> Result<Listening, ConnError> {
        let t = self.timeout();
        self.listening_with_timeout(req, t)
    }

    /// [`Client::listening_with_timeout`] on the subscribed connection.
    pub fn listening_with_timeout(&mut self, req: &ListeningRequest, timeout: Option<Duration>) -> Result<Listening, ConnError> {
        crate::decode_listening(&self.request_with_timeout(&req.frame()?, resp::LISTENING, timeout)?)
    }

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

    /// The typed process and listening requests: the frames they send and
    /// the answers they read, on a client and a subscription.
    #[test]
    fn processes_and_listening_with_env() {
        use crate::testing::FakeDaemon;
        let (mut c, mut d) = FakeDaemon::pair().unwrap();
        d.frame(resp::PROCS, b"sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\ninterval=2\n\n42\tme\t1.0\t4096\t-\t-\t-\t-\t-\tsh\tsh -l\t1\tS\t1\t0.50\t-\t-\t-\t-\t-\t-\t-\t1797000000000\t42\t42\n").unwrap();
        d.frame(resp::LISTENING, b"t=5\nenv=sent\n\ntcp\t127.0.0.1\t80\t42\t1\t501\tsh\t-\tA=x%20y\n").unwrap();
        d.frame(resp::LISTENING, b"t=6\n\n").unwrap();
        let p = c.processes_report(SortKey::Mem, 10).unwrap();
        assert_eq!((p.sort, p.procs, p.window), (SortKey::Mem, 2, Duration::from_secs(2)));
        let r = &p.processes[0];
        assert_eq!((r.pid, r.mem, r.args.as_deref(), r.in_foreground()), (42, Some(4096), Some("sh -l"), Some(true)));
        assert_eq!(r.start, Some(std::time::UNIX_EPOCH + Duration::from_secs(1_797_000_000)));
        let l = c.listening_with(&ListeningRequest::new().env(["A", "B", "A"])).unwrap();
        assert_eq!((l.env, l.listeners[0].env.clone()), (proto::listening::EnvStatus::Sent, Some(vec![("A".to_string(), "x y".to_string())])));
        let l = c.listening_report_with_timeout(Some(Duration::from_secs(1))).unwrap();
        assert_eq!((l.time, l.env), (6, proto::listening::EnvStatus::NotAsked));
        let (ty, body) = d.request().unwrap();
        assert_eq!((ty, body.as_slice()), (proto::req::PROCS, &[1u8, 10, 0][..]));
        let (ty, body) = d.request().unwrap();
        assert_eq!((ty, proto::listening::decode_request(&body).unwrap()), (proto::req::LISTENING, vec!["A".to_string(), "B".to_string()]));
        assert_eq!(d.request().unwrap(), (proto::req::LISTENING, Vec::new()));
        // names the protocol cannot carry fail before anything is sent
        let e = c.listening_with(&ListeningRequest::new().env(["A=B"])).unwrap_err();
        assert!(matches!(&e, ConnError::Io(io) if io.kind() == std::io::ErrorKind::InvalidInput), "{e:?}");
        let many: Vec<String> = (0..=proto::listening::MAX_ENV_NAMES).map(|i| format!("V{i}")).collect();
        assert!(ListeningRequest::new().env(many).frame().is_err());
        // on a subscription
        d.directory(&[("cpu", 10)]).unwrap();
        let mut s = c.subscribe().unwrap();
        assert_eq!(d.request().unwrap().0, proto::req::SUBSCRIBE);
        d.frame(resp::PROCS, b"sort=cpu\n\n1\troot\n").unwrap();
        d.frame(resp::LISTENING, b"t=7\nenv=withheld\n\n").unwrap();
        assert_eq!(s.processes(SortKey::Cpu, 1).unwrap()[0].pid, 1);
        assert_eq!(s.listening_with(&ListeningRequest::new().env(["A"])).unwrap().env, proto::listening::EnvStatus::Withheld);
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
