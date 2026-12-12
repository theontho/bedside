//! A client for the daemon of [bedside](https://github.com/theontho/bedside),
//! a system monitor with history: connect to a host's daemon, read its
//! info, its live samples once a second, and history from its store.
//!
//! The daemon listens on a local socket (Unix) or named pipe (Windows),
//! which needs no token, and optionally on TCP, where it may require one
//! (`bedside token add NAME` on that host prints the `NAME SECRET` line
//! the client needs). TCP needs the `remote` feature, on by default;
//! without it the crate connects to the local daemon only and has no
//! dependency but `libc` (Unix). A third way in needs neither TCP nor a
//! token: a command that carries the protocol on its standard input and
//! output, such as `ssh HOST bedside connect --stdio`
//! ([`Client::over_command`]).
//!
//! # Example
//!
//! ```no_run
//! use bedside_client::{Addr, Client, auth::TokenSpec, series};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // "nas" or "100.64.0.2:7777" over TCP; "/run/user/1000/bedside.sock"
//! // or "unix:PATH" for the local daemon
//! let addr: Addr = "nas".parse()?;
//! let token: TokenSpec = "file:~/.config/bedside/nas.key".parse()?;
//! let mut c = Client::connect_with_token(&addr, Some(&token))?;
//! let info = c.info()?;
//! println!("{} runs bedside {} on {:?} CPUs", info.host().unwrap_or("?"), info.get("version").unwrap_or("?"), info.cores().map(|c| c.logical));
//!
//! // the last hour of CPU use, in 5-minute buckets
//! use std::time::{Duration, SystemTime};
//! let now = SystemTime::now();
//! let h = c.history_range(now - Duration::from_secs(3600)..now, Duration::from_secs(300), &[series::CPU])?;
//! for (t, b) in h.buckets(series::CPU) {
//!     println!("{t:?}: {:?} % (peak {:?})", b.map(|b| b.avg), b.map(|b| b.max));
//! }
//!
//! // live samples, one each sampling interval
//! let mut live = c.subscribe()?;
//! for _ in 0..3 {
//!     let s = live.next()?;
//!     println!("{}: cpu {:?} %, memory used {:?} MiB", s.time(), s.cpu(), s.memory().map(|m| m.used));
//!     for (gpu, r) in s.gpus(&info) {
//!         println!("  {} {:?} %, {:?} of {:?} MiB", gpu.name, r.usage, r.mem_used, r.mem_total);
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Series and typed readings
//!
//! A sample or a history answer holds series by name ([`series`] has the
//! names, and [`series::unit()`] their units; docs/PROTOCOL.md
//! [lists them](https://github.com/theontho/bedside/blob/main/docs/PROTOCOL.md#series)).
//! [`Sample::get`], [`RSeries::avg`] and [`RSeries::bucket`] return real
//! values (the stored integer divided by the series' scale). The typed
//! readings ([`view`]) read the common ones the same way on every
//! platform: [`Sample::cpu`], [`Sample::memory`], [`Sample::load`],
//! [`Sample::gpus`] (usage, memory, power and temperature, whatever the
//! vendor, with the series names from [`Info::gpus`]) and [`Sample::fs`]
//! (used, size and available space; [`Info::home_filesystem`] says which
//! filesystem holds the home directory). [`Info`] reads the host's
//! description the same way: [`Info::cores`], [`Info::boot`],
//! [`Info::os`], [`Info::filesystems`], [`Info::interval_duration`].
//!
//! Times are Unix seconds in the protocol; a live sample's also has its
//! milliseconds ([`Sample::time_ms`]) from a daemon after bedside 0.3.0,
//! which matters when it samples more than once a second.
//! [`Sample::system_time`],
//! [`RFrame::bucket_time`], [`RFrame::buckets`] and
//! [`Client::history_range`] take and give [`std::time::SystemTime`].
//! A history answer's buckets start at the range's start: widen the range
//! with [`proto::align`] for buckets on whole multiples of the step.
//!
//! # Live samples on your own schedule
//!
//! [`Subscription::next`] waits for the next sample. A program that looks
//! on its own tick (a UI refreshing once a second, say) calls
//! [`Subscription::latest`] instead: it takes everything that arrived
//! since the last call without blocking and returns the newest sample, or
//! None. [`Subscription::latest_or_wait`] does the same but waits for the
//! next sample when none has arrived. [`Subscription::try_next`] takes one
//! sample if one is there.
//! [`Sample::to_owned`] keeps a sample beyond the next call, or sends it to
//! another thread ([`OwnedSample`] is `Send + 'static`).
//!
//! # Requests while subscribed
//!
//! A subscription keeps its connection open for other requests too: one
//! connection per host is enough for live samples, history and the rest.
//! [`Subscription::info`], [`Subscription::history`],
//! [`Subscription::listening`] and [`Subscription::request`] send a request
//! and wait for its answer. Samples that arrive meanwhile are held in the
//! subscription, in order, and [`Subscription::next`],
//! [`Subscription::latest`] and the others take them as if they had
//! arrived after the answer.
//!
//! ```no_run
//! # fn main() -> Result<(), bedside_client::ConnError> {
//! let mut live = bedside_client::Client::open("/run/user/1000/bedside.sock", None)?.subscribe()?;
//! let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
//! // the last ten minutes, then live from there, on one connection
//! let h = live.history(now - 600, now, 10, &["cpu"])?;
//! let s = live.latest_or_wait(None)?;
//! println!("{} buckets, then cpu {:?} % at {}", h.nb, s.get("cpu"), s.time());
//! for l in live.listening()? {
//!     println!("{} {}:{} {:?} {}", l.proto.name(), l.addr, l.port, l.pid, l.name);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Timeouts and cancelling
//!
//! Timeouts are `Option<Duration>`; None waits for as long as it takes.
//! A [`Client`] waits [`DEFAULT_TIMEOUT`] for each answer unless told
//! otherwise ([`Client::set_timeout`], [`Subscription::set_timeout`]), or
//! as long as one call says ([`Client::request_with_timeout`],
//! [`Client::history_with_timeout`], and the same on a subscription). A
//! request that times out leaves the connection usable: its answer, when
//! it comes, is skipped, so it neither answers a later request nor fails
//! [`Client::subscribe`].
//! A call blocked in another thread is cancelled with a [`CancelHandle`]
//! ([`Client::cancel_handle`], [`Subscription::cancel_handle`],
//! [`Conn::cancel_handle`]): it shuts the connection down, and the blocked
//! call returns [`ConnError::Closed`].
//!
//! # Errors
//!
//! Every call fails with a [`ConnError`]: I/O, a timeout, the daemon
//! closing the connection (or the command of [`Client::over_command`]
//! exiting: [`ConnError::Exited`]), a malformed answer, the daemon
//! refusing the request ([`ServerError`], from its `E` frame) or our
//! credentials ([`AuthError`]). An error that wraps another displays its
//! own text only and returns the other from `source()`: print the chain
//! (as `anyhow`'s `{:#}` does) to show the whole reason, such as
//! `auth failed: cannot use the token: /home/me/nas.key: no such file`.
//!
//! [`ConnError::failure`] sorts an error into what a user acts on
//! ([`Failure`]): bedside not installed on the host (a command's exit
//! status 127), no daemon running (a missing or refusing socket, or
//! `bedside connect --stdio`'s status 69), the transport (ssh's 255, the
//! network), a timeout, credentials, or the protocol.
//! [`ConnError::is_closed`] tells a peer that hung up, whether the system
//! reported it as the end of the stream ([`ConnError::Closed`]) or as a
//! reset connection.
//!
//! # Finding the daemon
//!
//! [`Addr::default_local`] is where this user's daemon listens, found as
//! bedside's own commands find it (its config file, `XDG_RUNTIME_DIR`, the
//! data directory; the named pipe on Windows). Over SSH,
//! [`transport::ssh_command`] runs `bedside connect --stdio` with the
//! directories bedside is installed in on the `PATH`, which a
//! non-interactive shell does not have.
//!
//! # Tests
//!
//! The `testing` feature adds `testing::FakeDaemon`: a client connected
//! to a fake daemon that a test drives frame by frame.
//!
//! # Layers
//!
//! [`Client`] covers the common requests on a blocking connection. Under
//! it, [`Conn`] reads and writes frames and suits a program with its own
//! event loop; [`auth`] has the token handshake, also as a state machine
//! ([`auth::Handshake`]); [`transport`] has the streams; and
//! [`proto`] (the `bedside-proto` crate) encodes and decodes every
//! request and answer.
//!
//! # Versions
//!
//! This crate is released with each bedside version, with the same version
//! number; its API may change between minor versions until 1.0. Daemons
//! of other versions speak the same protocol as long as their `proto`
//! info key ([`Info::proto`]) is the same: within a protocol version a
//! daemon only adds (info keys, series, requests, fields), so check
//! [`Info::proto`] against [`proto::VERSION`] and refuse a daemon that
//! differs (see "Compatibility" in bedside-proto and docs/PROTOCOL.md).
#![warn(missing_docs)]

pub mod addr;
pub mod auth;
pub mod conn;
pub mod error;
mod requests;
#[cfg(feature = "encrypt")]
pub mod secure;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod transport;
pub mod view;
#[cfg(windows)]
mod win;

pub use addr::Addr;
pub use bedside_proto as proto;
pub use bedside_proto::info::{Filesystem, Gpu, GpuVendor, Info};
pub use bedside_proto::listening::{EnvStatus, Listener, Listening, Proto};
pub use bedside_proto::procs::{Process, Processes, SortKey};
pub use bedside_proto::series;
pub use bedside_proto::{BucketStats, Directory, LiveTime, RFrame, RSeries};
pub use conn::{CancelHandle, Conn, Fill};
pub use error::{AuthError, ConnError, Failure, ServerError};
pub use requests::{AgentsRequest, ListeningRequest};
pub use view::{FsReading, GpuReading, Load, Memory};

use bedside_proto::{req, resp};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The error for a TCP address in a build without the `remote` feature.
pub const NO_NET: &str = "bedside-client was built without its `remote` feature (no TCP connections or tokens)";

/// How long a [`Client`] waits for an answer unless told otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Most live frames a [`Subscription`] holds while it waits for the answer
/// to a request; past it the oldest samples are dropped (directories are
/// kept). At one sample a second that is 17 minutes of samples.
pub const MAX_HELD: usize = 1024;

/// The frame of a history request, checked as [`Client::history`] says.
fn history_frame(start: i64, end: i64, step: u32, names: &[&str]) -> Result<Vec<u8>, ConnError> {
    proto::check_query(start, end, step, names).map_err(ServerError::from_name)?;
    if names.len() > u16::MAX as usize || names.iter().any(|n| n.len() > u16::MAX as usize) {
        return Err(ServerError::TooLarge.into());
    }
    let mut b = Vec::new();
    proto::encode_query(&mut b, start, end, step, names);
    if b.len() - 4 > proto::MAX_REQUEST as usize {
        return Err(ServerError::TooLarge.into());
    }
    Ok(b)
}

/// A `T` payload as a [`Listening`].
pub(crate) fn decode_listening(p: &[u8]) -> Result<Listening, ConnError> {
    proto::listening::parse(p).map_err(|_| ConnError::corrupt("listening sockets"))
}

/// What a connection holds between requests: live frames that arrived
/// while a request waited for its answer, and how many answers are still
/// to come for requests that timed out (each request but `s` gets exactly
/// one answer, in order, so a late one is recognised by its place).
#[derive(Default)]
struct Pending {
    /// live frames (`L`, `D`), oldest first; read before the connection's
    held: VecDeque<(u8, Vec<u8>)>,
    /// the `L` frames in `held`
    held_live: usize,
    /// answers still to come for requests that timed out: skipped
    stale: usize,
}

impl Pending {
    /// Keep a live frame for later, dropping the oldest sample past
    /// [`MAX_HELD`].
    fn hold(&mut self, ty: u8, p: Vec<u8>) {
        if ty == resp::LIVE {
            if self.held_live >= MAX_HELD
                && let Some(i) = self.held.iter().position(|(t, _)| *t == resp::LIVE)
            {
                self.held.remove(i);
                self.held_live -= 1;
            }
            self.held_live += 1;
        }
        self.held.push_back((ty, p));
    }

    /// The oldest held frame.
    fn pop(&mut self) -> Option<(u8, Vec<u8>)> {
        let f = self.held.pop_front()?;
        if f.0 == resp::LIVE {
            self.held_live -= 1;
        }
        Some(f)
    }

    /// Wait for the answer to the request just sent: the first frame that
    /// is not a live one (`L`, `D`; those are held) and not the late answer
    /// of a request that timed out (skipped). Its type must be in `want`;
    /// an `E` is the error it names. With `directory`, the answer is the
    /// `D` of a subscribe instead. `timeout` is how long the answer may
    /// take to start arriving, or stall once it has: live samples do not
    /// count as progress. A timeout leaves the answer to be skipped when
    /// it comes.
    fn await_answer(&mut self, conn: &mut Conn, want: &[u8], timeout: Option<Duration>, directory: bool) -> Result<(u8, Vec<u8>), ConnError> {
        let deadline = |t: Option<Duration>| t.and_then(|t| Instant::now().checked_add(t));
        let mut until = deadline(timeout);
        // bytes of the answer seen so far, to renew the deadline on progress
        let mut seen = 0;
        loop {
            while let Some((ty, p)) = conn.poll_frame()? {
                seen = 0;
                match ty {
                    resp::DIRECTORY if directory => return Ok((ty, p)),
                    resp::LIVE | resp::DIRECTORY => self.hold(ty, p),
                    _ if self.stale > 0 => self.stale -= 1,
                    resp::ERR => return Err(ConnError::from_err_frame(&p)),
                    _ if want.contains(&ty) => return Ok((ty, p)),
                    _ => return Err(ConnError::corrupt("answer of another type")),
                }
            }
            // this request's answer is arriving: more of it renews the
            // deadline (a sample or an abandoned answer arriving does not)
            let answer = |t: u8| if directory { t == resp::DIRECTORY } else { t != resp::LIVE && t != resp::DIRECTORY && self.stale == 0 };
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
    /// for its answer, one of the types in `want`.
    fn request(&mut self, conn: &mut Conn, frame: &[u8], want: &[u8], timeout: Option<Duration>) -> Result<(u8, Vec<u8>), ConnError> {
        // the answer must be the one frame after it that is not a live one
        let one = frame.first_chunk::<4>().is_some_and(|h| u32::from_le_bytes(*h) as usize + 4 == frame.len() && frame.len() > 4);
        if !one || frame[4] == req::SUBSCRIBE {
            let e = "a request must be one frame, and not a subscribe (Client::subscribe)";
            return Err(ConnError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e)));
        }
        conn.send_req(frame)?;
        self.await_answer(conn, want, timeout, false)
    }
}

/// A blocking connection to a daemon, authenticated if it asked for a token.
///
/// Answers come in the order of the requests, so a request that times out
/// leaves its answer to be skipped when it arrives: the next request, or
/// [`Client::subscribe`], gets its own answer, not that one.
pub struct Client {
    conn: Conn,
    timeout: Option<Duration>,
    pend: Pending,
    /// the sampling interval of the last info read
    interval: Option<Duration>,
}

impl Client {
    /// Connect to `addr` without a token: the local socket or pipe, or a
    /// TCP daemon with `[api] auth = "off"`.
    pub fn connect(addr: &Addr) -> Result<Client, ConnError> {
        Client::connect_with_token(addr, None)
    }

    /// Connect to `addr` and, over TCP, authenticate with `token` (None:
    /// none). The local socket ignores it.
    pub fn connect_with_token(addr: &Addr, token: Option<&auth::TokenSpec>) -> Result<Client, ConnError> {
        let conn = auth::open(addr, token, Some(DEFAULT_TIMEOUT))?;
        Ok(Client::from_conn(conn))
    }

    /// [`Client::connect_with_token`] with an encryption setting: over TCP,
    /// ask for an encrypted session ([`auth::Encrypt::On`]: if the daemon
    /// offers one; [`auth::Encrypt::Required`]: fail if it does not).
    /// Encryption needs a token and the `encrypt` feature.
    pub fn connect_encrypted(addr: &Addr, token: Option<&auth::TokenSpec>, encrypt: auth::Encrypt) -> Result<Client, ConnError> {
        let conn = auth::open_with(addr, token, encrypt, Some(DEFAULT_TIMEOUT))?;
        Ok(Client::from_conn(conn))
    }

    /// Connect to `addr` and, over TCP, authenticate with `key`.
    pub fn connect_with_key(addr: &Addr, key: auth::Key) -> Result<Client, ConnError> {
        let conn = auth::handshake_with_key(Conn::open_timeout(addr, Some(DEFAULT_TIMEOUT))?, Some(key), Some(DEFAULT_TIMEOUT))?;
        Ok(Client::from_conn(conn))
    }

    /// [`Client::connect_with_token`] from text: an address as [`Addr`]
    /// parses it and a token spec as [`auth::TokenSpec`] does. An address
    /// that does not parse is an [`ConnError::Io`] of kind `InvalidInput`;
    /// over TCP, a token spec that does not, an [`AuthError::Key`]. The
    /// local socket or pipe takes no token, as the daemon asks none of
    /// its local clients: there `token` is ignored, not even parsed (as
    /// bedside does with a host's `token` setting).
    pub fn open(addr: &str, token: Option<&str>) -> Result<Client, ConnError> {
        let a: Addr = addr.parse().map_err(|e| ConnError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e)))?;
        let token = if matches!(a, Addr::Local(_)) { None } else { token };
        let t = token.map(str::parse::<auth::TokenSpec>).transpose().map_err(|e| ConnError::Auth(e.into()))?;
        Client::connect_with_token(&a, t.as_ref())
    }

    /// Run `cmd` and speak the protocol over its standard input and output:
    /// `ssh HOST bedside connect --stdio` reaches a host's daemon over SSH,
    /// with no TCP listener or token (SSH authenticates and encrypts; the
    /// daemon sees a client of its local socket). No handshake is run.
    /// The command's stderr is left as `cmd` has it (by default this
    /// process's, where ssh asks for passwords). The child is killed when
    /// the connection is dropped. A command that fails or exits shows on
    /// the first request as [`ConnError::Exited`] with its exit status (127
    /// from ssh or a shell: the command was not found, so bedside is not
    /// installed there or not on the `PATH`; 255: ssh itself failed), or
    /// as [`ConnError::Closed`] if it closed its output and still runs.
    ///
    /// Works on Unix and Windows (where the child's pipes are bridged to a
    /// loopback socket by two threads).
    ///
    /// ```no_run
    /// use bedside_client::Client;
    /// use std::process::Command;
    ///
    /// # fn main() -> Result<(), bedside_client::ConnError> {
    /// let mut cmd = Command::new("ssh");
    /// // BatchMode: fail rather than ask for a password on a terminal
    /// cmd.args(["-o", "BatchMode=yes", "nas", "bedside", "connect", "--stdio"]);
    /// let mut c = Client::over_command(cmd)?;
    /// println!("{:?}", c.info()?.host());
    /// # Ok(())
    /// # }
    /// ```
    pub fn over_command(cmd: std::process::Command) -> Result<Client, ConnError> {
        let s = transport::ChildStream::spawn(cmd).map_err(error::spawn_failed)?;
        Ok(Client::from_conn(Conn::new(transport::Stream::Child(s))))
    }

    /// A client on a connection that is ready (authenticated if needed).
    pub fn from_conn(conn: Conn) -> Client {
        Client { conn, timeout: Some(DEFAULT_TIMEOUT), pend: Pending::default(), interval: None }
    }

    /// How long to wait for each answer (default [`DEFAULT_TIMEOUT`]; None:
    /// no limit). It is how long the connection may stay silent: an answer
    /// that keeps arriving is not cut off. A [`Subscription`] starts with it.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    /// The timeout for each answer.
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// A handle that cancels this client's blocking calls from another
    /// thread ([`CancelHandle::cancel`]).
    pub fn cancel_handle(&self) -> std::io::Result<CancelHandle> {
        self.conn.cancel_handle()
    }

    /// The daemon's info: host, version, protocol, and what it serves.
    /// Its sampling interval is kept for [`Client::subscribe`].
    pub fn info(&mut self) -> Result<Info, ConnError> {
        let mut b = Vec::with_capacity(5);
        proto::simple(&mut b, req::INFO);
        let info = Info::parse(&self.request(&b, resp::INFO)?);
        self.interval = info.interval_duration().or(self.interval);
        Ok(info)
    }

    /// History of `names` over `[start, end)` (Unix seconds) in buckets of
    /// `step` seconds; the daemon answers from its finest tier that covers
    /// the range. A range the daemon would refuse fails here, without a
    /// round trip, with the error it would send ([`ServerError::BadRange`],
    /// [`ServerError::TooLarge`]); so does a request the protocol cannot
    /// carry (more than 65535 names, a name over 65535 bytes, a frame over
    /// [`proto::MAX_REQUEST`]), as [`ServerError::TooLarge`].
    ///
    /// `names` is any slice of strings: `&["cpu", "mem.used"]`, a
    /// `&[String]`, a `&Vec<&str>`.
    pub fn history(&mut self, start: i64, end: i64, step: u32, names: &[impl AsRef<str>]) -> Result<RFrame, ConnError> {
        self.history_with_timeout(start, end, step, names, self.timeout)
    }

    /// [`Client::history`] waiting `timeout` for this answer (None: no
    /// limit) instead of the client's timeout, which stays as it is.
    pub fn history_with_timeout(&mut self, start: i64, end: i64, step: u32, names: &[impl AsRef<str>], timeout: Option<Duration>) -> Result<RFrame, ConnError> {
        let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
        let b = history_frame(start, end, step, &names)?;
        let (ty, p) = self.pend.request(&mut self.conn, &b, &[resp::RESULT, resp::COMPACT], timeout)?;
        proto::decode_any(ty, &p).map_err(|_| ConnError::corrupt("history answer"))
    }

    /// The daemon's active alerts and its recent cleared ones
    /// ([`proto::alerts`]). A daemon without alert rules (no `alerts=1` in
    /// its info, [`Info::serves_alerts`]) fails it with
    /// [`ServerError::NoAlerts`], an older one with
    /// [`ServerError::UnknownRequest`].
    pub fn alerts(&mut self) -> Result<proto::alerts::Alerts, ConnError> {
        let mut b = Vec::with_capacity(5);
        proto::simple(&mut b, req::ALERTS);
        let p = self.conn.request(&b, resp::ALERTS, self.timeout)?;
        Ok(proto::alerts::parse(&p))
    }

    /// The host's listening sockets: each TCP socket in the listen state
    /// and each unconnected UDP socket, with the process holding it
    /// (docs/PROTOCOL.md, "Listening sockets"). Command lines
    /// ([`Listener::args`]) come over the local socket only, unless the
    /// daemon's `[api] proc_args` says otherwise.
    ///
    /// A daemon older than this request answers
    /// [`ServerError::UnknownRequest`]; [`Info::serves_listening`] tells
    /// beforehand. [`Client::listening_report`] also says whether the list
    /// is complete.
    pub fn listening(&mut self) -> Result<Vec<Listener>, ConnError> {
        Ok(self.listening_report()?.listeners)
    }

    /// [`Client::listening`] with what the daemon says of the list: whether
    /// it could look into every process ([`Listening::complete`]), and how
    /// many it could not.
    pub fn listening_report(&mut self) -> Result<Listening, ConnError> {
        self.listening_report_with_timeout(self.timeout)
    }

    /// [`Client::listening_report`] waiting `timeout` for this answer
    /// (None: no limit) instead of the client's timeout, which stays as it
    /// is. A host with many processes can take a while to list.
    pub fn listening_report_with_timeout(&mut self, timeout: Option<Duration>) -> Result<Listening, ConnError> {
        let mut b = Vec::with_capacity(5);
        proto::simple(&mut b, req::LISTENING);
        decode_listening(&self.request_with_timeout(&b, resp::LISTENING, timeout)?)
    }

    /// Send a request frame (built with [`proto`]) and wait for the answer
    /// of type `want`: its payload. For the requests this type has no
    /// method for (processes, sensors, jobs; agents have [`Client::agents`]).
    ///
    /// The answer is the next frame the daemon sends (answers come in
    /// request order): one of another type than `want` is
    /// [`ConnError::Corrupt`], an `E` the error it names. A frame of
    /// several requests is refused ([`ConnError::Io`], `InvalidInput`), as
    /// its answers could not be told apart; a subscribe frame is sent as
    /// before and its `D` waited for, but use [`Client::subscribe`].
    pub fn request(&mut self, frame: &[u8], want: u8) -> Result<Vec<u8>, ConnError> {
        self.request_with_timeout(frame, want, self.timeout)
    }

    /// [`Client::request`] waiting `timeout` for this answer (None: no
    /// limit) instead of the client's timeout, which stays as it is.
    pub fn request_with_timeout(&mut self, frame: &[u8], want: u8, timeout: Option<Duration>) -> Result<Vec<u8>, ConnError> {
        let one = frame.first_chunk::<4>().is_some_and(|h| u32::from_le_bytes(*h) as usize + 4 == frame.len());
        if one && frame.get(4) == Some(&req::SUBSCRIBE) && want == resp::DIRECTORY {
            self.conn.send_req(frame)?;
            return self.pend.await_answer(&mut self.conn, &[], timeout, true).map(|(_, p)| p);
        }
        self.pend.request(&mut self.conn, frame, &[want], timeout).map(|(_, p)| p)
    }

    /// Subscribe to live samples: the daemon sends one each sampling
    /// interval (normally a second) until the connection closes. The
    /// answers still to come of requests that timed out are skipped; the
    /// subscription skips any that come later.
    ///
    /// It asks for sample times to the millisecond
    /// ([`proto::SUBSCRIBE_MS`]): a daemon that samples more than once a
    /// second (an `interval` under 1) then tells its samples apart
    /// ([`Sample::time_ms`], [`Sample::system_time`]). A daemon of bedside
    /// 0.3.0 or older ignores the request and sends whole seconds
    /// ([`Sample::subsec_millis`] is None); [`Sample::time`] is whole
    /// seconds either way.
    ///
    /// The subscription's timeout starts as the client's; after
    /// [`Client::info`] it is at least two sampling intervals and a second
    /// ([`Subscription::sample_wait`]), so that [`Subscription::next`]
    /// waits long enough for a daemon that samples less often than the
    /// timeout. (With the usual interval of a second, that changes
    /// nothing.)
    pub fn subscribe(mut self) -> Result<Subscription, ConnError> {
        let mut b = Vec::with_capacity(6);
        proto::encode_subscribe(&mut b, proto::SUBSCRIBE_MS);
        self.conn.send_req(&b)?;
        // late answers of requests that timed out are skipped on the way
        let (_, p) = self.pend.await_answer(&mut self.conn, &[], self.timeout, true)?;
        let timeout = match (self.timeout, self.interval) {
            (Some(t), Some(i)) => Some(t.max(two_intervals(i))),
            (t, _) => t,
        };
        let mut s = Subscription {
            conn: self.conn,
            timeout,
            series: Arc::default(),
            values: Vec::new(),
            time: LiveTime { secs: 0, millis: None },
            buf: p,
            pend: self.pend,
            interval: self.interval,
        };
        s.set_directory()?;
        Ok(s)
    }

    /// The connection, for requests of your own.
    pub fn conn(&mut self) -> &mut Conn {
        &mut self.conn
    }

    /// The connection, for a program that takes it from here (the late
    /// answers of requests that timed out are no longer skipped).
    pub fn into_conn(self) -> Conn {
        self.conn
    }
}

/// How long a sample may take: two sampling intervals and a second.
fn two_intervals(i: Duration) -> Duration {
    i.saturating_mul(2).saturating_add(Duration::from_secs(1))
}

/// A directory and its names' positions, shared by a subscription and the
/// samples it hands out.
#[derive(Debug, Default)]
struct Series {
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
    conn: Conn,
    timeout: Option<Duration>,
    series: Arc<Series>,
    values: Vec<i32>,
    time: LiveTime,
    /// the frame being read
    buf: Vec<u8>,
    /// samples held while a request waited, late answers to skip
    pend: Pending,
    /// the sampling interval, from the last info read
    interval: Option<Duration>,
}

impl Subscription {
    /// Take in the directory in `buf`.
    fn set_directory(&mut self) -> Result<(), ConnError> {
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
                    self.time = proto::decode_live_time(&self.buf, &mut self.values).map_err(|_| ConnError::corrupt("live sample"))?;
                    got = true;
                    if !all {
                        break;
                    }
                }
                // the late answer of a request that timed out
                _ if self.pend.stale > 0 => self.pend.stale -= 1,
                resp::ERR => return Err(ConnError::from_err_frame(&self.buf)),
                _ => {}
            }
        }
        Ok(got)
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

    fn request_any(&mut self, frame: &[u8], want: &[u8], timeout: Option<Duration>) -> Result<(u8, Vec<u8>), ConnError> {
        self.pend.request(&mut self.conn, frame, want, timeout)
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
        self.request_with_timeout(frame, want, self.timeout)
    }

    /// [`Subscription::request`] waiting `timeout` for this answer (None:
    /// no limit) instead of the subscription's timeout, which stays as it
    /// is.
    pub fn request_with_timeout(&mut self, frame: &[u8], want: u8, timeout: Option<Duration>) -> Result<Vec<u8>, ConnError> {
        self.request_any(frame, &[want], timeout).map(|(_, p)| p)
    }

    /// The daemon's info, as [`Client::info`], on the subscribed
    /// connection ([`Subscription::request`]). Its sampling interval is
    /// kept ([`Subscription::interval`]).
    ///
    /// The info describes the host as the daemon sees it now: when the
    /// directory grows (a new [`Directory::generation`]: a GPU, disk,
    /// filesystem or interface appeared), ask for it again to learn the
    /// newcomers' names (`gpu.*`, `fs.*`, ...). A daemon after 0.3.0
    /// updates its info before it sends the new directory; an older one
    /// within a minute.
    pub fn info(&mut self) -> Result<Info, ConnError> {
        let mut b = Vec::with_capacity(5);
        proto::simple(&mut b, req::INFO);
        let info = Info::parse(&self.request(&b, resp::INFO)?);
        self.interval = info.interval_duration().or(self.interval);
        Ok(info)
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

    /// History, as [`Client::history`], on the subscribed connection
    /// ([`Subscription::request`]).
    pub fn history(&mut self, start: i64, end: i64, step: u32, names: &[impl AsRef<str>]) -> Result<RFrame, ConnError> {
        self.history_with_timeout(start, end, step, names, self.timeout)
    }

    /// [`Subscription::history`] waiting `timeout` for this answer (None:
    /// no limit) instead of the subscription's timeout.
    pub fn history_with_timeout(&mut self, start: i64, end: i64, step: u32, names: &[impl AsRef<str>], timeout: Option<Duration>) -> Result<RFrame, ConnError> {
        let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
        let b = history_frame(start, end, step, &names)?;
        let (ty, p) = self.request_any(&b, &[resp::RESULT, resp::COMPACT], timeout)?;
        proto::decode_any(ty, &p).map_err(|_| ConnError::corrupt("history answer"))
    }

    /// The listening sockets, as [`Client::listening`], on the subscribed
    /// connection ([`Subscription::request`]).
    pub fn listening(&mut self) -> Result<Vec<Listener>, ConnError> {
        Ok(self.listening_report()?.listeners)
    }

    /// [`Client::listening_report`] on the subscribed connection.
    pub fn listening_report(&mut self) -> Result<Listening, ConnError> {
        self.listening_report_with_timeout(self.timeout)
    }

    /// [`Client::listening_report_with_timeout`] on the subscribed
    /// connection.
    pub fn listening_report_with_timeout(&mut self, timeout: Option<Duration>) -> Result<Listening, ConnError> {
        let mut b = Vec::with_capacity(5);
        proto::simple(&mut b, req::LISTENING);
        decode_listening(&self.request_with_timeout(&b, resp::LISTENING, timeout)?)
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

    /// Wait for one more sample, `timeout` being how long the connection
    /// may stay silent, or with a deadline when `until` is given.
    fn wait_one(&mut self, timeout: Option<Duration>, until: Option<std::time::Instant>) -> Result<(), ConnError> {
        loop {
            if self.take_buffered(false)? {
                return Ok(());
            }
            let wait = match until {
                Some(u) => {
                    // checked here: a peer that keeps sending other frames
                    // would keep fill(0) Ready past the deadline
                    let left = u.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return Err(ConnError::Timeout);
                    }
                    Some(left)
                }
                None => timeout,
            };
            match self.conn.fill(wait)? {
                Fill::Ready => {}
                Fill::Eof => return Err(self.conn.eof_error()),
                Fill::WouldBlock => return Err(ConnError::Timeout),
            }
        }
    }

    /// Wait for the next sample, up to the timeout ([`Subscription::set_timeout`];
    /// it starts as the client's). A sample comes every sampling interval,
    /// the info's `interval`: set the timeout above it for a daemon that
    /// samples less often than every few seconds. A new directory on the
    /// way is taken in.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Sample<'_>, ConnError> {
        self.wait_one(self.timeout, None)?;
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
    pub fn latest(&mut self) -> Result<Option<Sample<'_>>, ConnError> {
        let got = self.take_latest()?;
        Ok(got.then(|| self.sample()))
    }

    /// The newest sample that has arrived since the last call, as
    /// [`Subscription::latest`]; when none has, wait up to `timeout` for
    /// the next one (None: no limit), and [`ConnError::Timeout`] if it does
    /// not come. For a program on its own schedule that must show
    /// something each tick. (`timeout` is a deadline for the whole wait,
    /// not the subscription's timeout.)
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
            // a deadline past what Instant holds is no deadline
            let until = timeout.and_then(|t| std::time::Instant::now().checked_add(t));
            self.wait_one(None, until)?;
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
    /// When it was taken, Unix seconds (rounded down when the daemon
    /// sent milliseconds too).
    pub fn time(&self) -> i64 {
        self.time.secs
    }

    /// When it was taken, Unix milliseconds: to the millisecond from a
    /// daemon that sends them (bedside after 0.3.0; [`Sample::subsec_millis`]),
    /// else [`Sample::time`] × 1000.
    pub fn time_ms(&self) -> i64 {
        self.time.unix_ms()
    }

    /// Milliseconds past [`Sample::time`] (0 to 999), or None from a daemon
    /// that sends whole seconds only (bedside 0.3.0 and older). Samples of a
    /// daemon whose `interval` is under a second share a second, and
    /// differ here.
    pub fn subsec_millis(&self) -> Option<u16> {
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
    pub fn subsec_millis(&self) -> Option<u16> {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::transport::{LocalStream, Stream};
    use proto::codec::Put;
    use std::io::Write;
    use std::time::Duration;

    /// A fake daemon on a socket pair: the client sees its info, a history
    /// answer and two live samples.
    #[test]
    fn client_over_a_socket_pair() {
        let (a, b) = LocalStream::pair().unwrap();
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut d = Stream::Local(a);
        let mut out = Vec::new();
        let at = proto::begin(&mut out, resp::INFO);
        out.extend_from_slice(b"host=box\nproto=3\n");
        proto::end(&mut out, at);
        let mut res = proto::QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        res.series[0].scale = 10;
        res.series[0].aggs[1].add_raw(255);
        proto::encode_result_compact(&mut out, &res, None);
        let at = proto::begin(&mut out, resp::DIRECTORY);
        out.u32le(1);
        out.u16le(2);
        proto::str16(&mut out, "cpu");
        out.u32le(10);
        proto::str16(&mut out, "mem.used");
        out.u32le(1);
        proto::end(&mut out, at);
        for (t, v) in [(1100i64, 125), (1101, proto::NONE)] {
            let at = proto::begin(&mut out, resp::LIVE);
            out.i64le(t);
            out.u16le(2);
            out.i32le(v);
            out.i32le(4096);
            proto::end(&mut out, at);
        }
        d.write_all(&out).unwrap();
        assert_eq!(c.info().unwrap().host(), Some("box"));
        let h = c.history(1000, 1060, 30, &["cpu"]).unwrap();
        assert_eq!((h.nb, h.find("cpu").unwrap().avg(0), h.find("cpu").unwrap().avg(1)), (2, None, Some(25.5)));
        assert!(matches!(c.history(10, 5, 30, &["cpu"]), Err(ConnError::Server(ServerError::BadRange))));
        let many = vec!["cpu"; 65536];
        assert!(matches!(c.history(1000, 1001, 1, &many), Err(ConnError::Server(ServerError::TooLarge))));
        let long = "x".repeat(65536);
        assert!(matches!(c.history(1000, 1001, 1, &[&long]), Err(ConnError::Server(ServerError::TooLarge))));
        let big = vec!["x".repeat(60000).leak() as &str; 20];
        assert!(matches!(c.history(1000, 1001, 1, &big), Err(ConnError::Server(ServerError::TooLarge))));
        let mut s = c.subscribe().unwrap();
        let x = s.next().unwrap();
        assert_eq!((x.time(), x.get("cpu"), x.get("mem.used"), x.get("gpu")), (1100, Some(12.5), Some(4096.0), None));
        assert_eq!(x.iter().count(), 2);
        let x = s.next().unwrap();
        assert_eq!((x.time(), x.get("cpu")), (1101, None));
    }

    fn directory(out: &mut Vec<u8>, names: &[(&str, u32)]) {
        let at = proto::begin(out, resp::DIRECTORY);
        out.u32le(1);
        out.u16le(names.len() as u16);
        for (n, s) in names {
            proto::str16(out, n);
            out.u32le(*s);
        }
        proto::end(out, at);
    }

    fn live(out: &mut Vec<u8>, t: i64, vals: &[i32]) {
        let at = proto::begin(out, resp::LIVE);
        out.i64le(t);
        out.u16le(vals.len() as u16);
        for v in vals {
            out.i32le(*v);
        }
        proto::end(out, at);
    }

    /// A subscription on a socket pair, its directory already sent.
    fn subscribed() -> (Subscription, Stream) {
        let (a, b) = LocalStream::pair().unwrap();
        let c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut d = Stream::Local(a);
        let mut out = Vec::new();
        directory(&mut out, &[("cpu", 10)]);
        d.write_all(&out).unwrap();
        (c.subscribe().unwrap(), d)
    }

    /// The subscription asks for milliseconds; a daemon that sends them
    /// gives samples of one second distinct times, one that does not
    /// (0.3.0) whole seconds as before.
    #[test]
    fn sample_times_to_the_millisecond() {
        let (mut s, mut d) = subscribed();
        let mut sent = [0u8; 6];
        std::io::Read::read_exact(&mut d, &mut sent).unwrap();
        assert_eq!(sent, [2, 0, 0, 0, req::SUBSCRIBE, proto::SUBSCRIBE_MS]);
        let mut out = Vec::new();
        for ms in [0, 250, 500, 750] {
            proto::encode_live(&mut out, 1_800_000_000, Some(ms), [ms as i32].into_iter());
        }
        // a daemon of 0.3.0: no milliseconds
        live(&mut out, 1_800_000_001, &[1]);
        d.write_all(&out).unwrap();
        let mut seen = Vec::new();
        for _ in 0..4 {
            let x = s.next().unwrap();
            assert_eq!(x.time(), 1_800_000_000);
            seen.push((x.time_ms(), x.subsec_millis(), x.system_time()));
        }
        let o = s.next().unwrap().to_owned();
        assert_eq!((o.time(), o.time_ms(), o.subsec_millis()), (1_800_000_001, 1_800_000_001_000, None));
        assert_eq!(o.system_time(), std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_001));
        assert_eq!(seen[1], (1_800_000_000_250, Some(250), std::time::UNIX_EPOCH + Duration::from_millis(1_800_000_000_250)));
        let ms: Vec<i64> = seen.iter().map(|x| x.0).collect();
        assert_eq!(ms, [1_800_000_000_000, 1_800_000_000_250, 1_800_000_000_500, 1_800_000_000_750]);
        // to_owned keeps them
        out.clear();
        proto::encode_live(&mut out, 1_800_000_002, Some(125), [9].into_iter());
        d.write_all(&out).unwrap();
        let o = s.next().unwrap().to_owned();
        assert_eq!((o.time(), o.time_ms(), o.subsec_millis(), o.live_time().millis), (1_800_000_002, 1_800_000_002_125, Some(125), Some(125)));
    }

    #[test]
    fn latest_takes_the_newest_without_blocking() {
        let (mut s, mut d) = subscribed();
        let t0 = std::time::Instant::now();
        assert!(s.latest().unwrap().is_none(), "nothing yet");
        assert!(s.try_next().unwrap().is_none());
        assert!(t0.elapsed() < Duration::from_secs(1), "no wait");
        // three samples and a grown directory: latest() gives the last
        let mut out = Vec::new();
        live(&mut out, 1, &[10]);
        live(&mut out, 2, &[20]);
        directory(&mut out, &[("cpu", 10), ("gpu", 1)]);
        live(&mut out, 3, &[30, 7]);
        d.write_all(&out).unwrap();
        let x = loop {
            if let Some(x) = s.latest().unwrap() {
                break x.to_owned();
            }
        };
        assert_eq!((x.time(), x.get("cpu"), x.get("gpu")), (3, Some(3.0), Some(7.0)));
        assert!(s.latest().unwrap().is_none(), "all taken");
        // try_next takes them one at a time
        let mut out = Vec::new();
        live(&mut out, 4, &[40, 1]);
        live(&mut out, 5, &[50, 2]);
        d.write_all(&out).unwrap();
        let mut seen = Vec::new();
        while seen.len() < 2 {
            if let Some(x) = s.try_next().unwrap() {
                seen.push(x.time());
            }
        }
        assert_eq!(seen, [4, 5]);
        // an owned sample outlives the next call and crosses threads
        assert_eq!(std::thread::spawn(move || x.iter().count()).join().unwrap(), 2);
        // the end: a last sample, then Closed
        let mut out = Vec::new();
        live(&mut out, 6, &[60, 3]);
        d.write_all(&out).unwrap();
        // a half-close, as the daemon ends a connection (closing a Unix
        // socket with our unread request in it would reset it on Linux)
        d.shutdown_write().unwrap();
        let mut last = None;
        let err = loop {
            match s.latest() {
                Ok(Some(x)) => last = Some(x.time()),
                Ok(None) => {}
                Err(e) => break e,
            }
        };
        assert_eq!(last, Some(6));
        assert!(matches!(err, ConnError::Closed), "{err:?}");
    }

    #[test]
    fn timeouts_and_errors() {
        let (mut s, mut d) = subscribed();
        s.set_timeout(Some(Duration::from_millis(50)));
        assert_eq!(s.timeout(), Some(Duration::from_millis(50)));
        let t0 = std::time::Instant::now();
        assert!(matches!(s.next(), Err(ConnError::Timeout)));
        assert!(t0.elapsed() >= Duration::from_millis(40));
        // an E frame is the error it names
        let mut out = Vec::new();
        let at = proto::begin(&mut out, resp::ERR);
        out.extend_from_slice(b"NoAgents");
        proto::end(&mut out, at);
        let at = proto::begin(&mut out, resp::ERR);
        out.extend_from_slice(b"SomethingNew");
        proto::end(&mut out, at);
        // a live frame that does not decode
        let at = proto::begin(&mut out, resp::LIVE);
        out.push(1);
        proto::end(&mut out, at);
        d.write_all(&out).unwrap();
        assert!(matches!(s.next(), Err(ConnError::Server(ServerError::NoAgents))));
        assert!(matches!(s.next(), Err(ConnError::Server(ServerError::Other(n))) if n == "SomethingNew"));
        assert!(matches!(s.next(), Err(ConnError::Corrupt { what: "live sample" })));
    }

    /// A call blocked in another thread returns when its connection is
    /// cancelled.
    #[test]
    fn cancel_from_another_thread() {
        let (mut s, _d) = subscribed();
        s.set_timeout(None);
        let h = s.cancel_handle().unwrap();
        let t = std::thread::spawn(move || s.next().err());
        std::thread::sleep(Duration::from_millis(100));
        h.cancel().unwrap();
        let e = t.join().unwrap();
        assert!(matches!(e, Some(ConnError::Closed) | Some(ConnError::Io(_))), "{e:?}");
    }

    #[test]
    fn latest_or_wait_takes_the_newest_or_waits() {
        let (mut s, mut d) = subscribed();
        // nothing there: it times out after its own timeout, not the
        // subscription's
        s.set_timeout(Some(Duration::from_secs(60)));
        let t0 = std::time::Instant::now();
        assert!(matches!(s.latest_or_wait(Some(Duration::from_millis(50))), Err(ConnError::Timeout)));
        assert!((Duration::from_millis(40)..Duration::from_secs(5)).contains(&t0.elapsed()));
        // two buffered: the newest, at once
        let mut out = Vec::new();
        live(&mut out, 1, &[10]);
        live(&mut out, 2, &[20]);
        d.write_all(&out).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(s.latest_or_wait(Some(Duration::from_secs(5))).unwrap().time(), 2);
        // none buffered: it waits for the next
        let mut d2 = d.try_clone().unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let mut out = Vec::new();
            live(&mut out, 3, &[30]);
            d2.write_all(&out).unwrap();
        });
        let x = s.latest_or_wait(None).unwrap();
        assert_eq!((x.time(), x.get("cpu")), (3, Some(3.0)));
        t.join().unwrap();
        // the end: Closed
        d.shutdown_write().unwrap();
        assert!(matches!(s.latest_or_wait(Some(Duration::from_secs(5))), Err(ConnError::Closed)));
    }

    /// A peer that keeps sending frames other than samples does not keep
    /// latest_or_wait past its deadline.
    #[test]
    fn latest_or_wait_keeps_its_deadline() {
        let (mut s, d) = subscribed();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stop2, mut d2) = (stop.clone(), d.try_clone().unwrap());
        let t = std::thread::spawn(move || {
            let mut out = Vec::new();
            proto::simple(&mut out, resp::INFO);
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                if d2.write_all(&out).is_err() {
                    break;
                }
            }
        });
        let t0 = std::time::Instant::now();
        let r = s.latest_or_wait(Some(Duration::from_millis(50))).err();
        let took = t0.elapsed();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(s);
        t.join().unwrap();
        assert!(matches!(r, Some(ConnError::Timeout)), "{r:?}");
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    /// history takes names as any strings.
    #[test]
    fn history_takes_any_string_slice() {
        let (a, b) = LocalStream::pair().unwrap();
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        let owned = vec![String::from("cpu")];
        assert!(matches!(c.history(10, 5, 30, &owned), Err(ConnError::Server(ServerError::BadRange))));
        let mut out = Vec::new();
        let res = proto::QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        proto::encode_result_compact(&mut out, &res, None);
        let mut d = Stream::Local(a);
        d.write_all(&out).unwrap();
        assert_eq!(c.history(1000, 1060, 30, &owned).unwrap().nb, 2);
    }

    /// A local socket takes no token: one that does not parse is not an
    /// error there, as the daemon asks none of its local clients.
    #[test]
    fn open_ignores_a_token_for_the_local_socket() {
        let dir = std::env::temp_dir().join(format!("bedside-client-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sock");
        let _ = std::fs::remove_file(&path);
        let l = transport::LocalListener::bind(&path).unwrap();
        let addr = format!("unix:{}", path.display());
        assert!(Client::open(&addr, Some("not a token spec")).is_ok());
        assert!(Client::open(&addr, None).is_ok());
        drop(l);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        // over TCP it is parsed (and refused) before connecting
        #[cfg(feature = "remote")]
        assert!(matches!(Client::open("127.0.0.1:1", Some("not a token spec")), Err(ConnError::Auth(AuthError::Key(_)))));
    }

    /// A child that exits shows as Exited with its status: 127 is the
    /// shell's "command not found".
    #[test]
    fn a_child_that_exits_shows_its_status() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exit 127"]);
        let mut c = Client::over_command(cmd).unwrap();
        let e = c.info().err().unwrap();
        assert!(matches!(&e, ConnError::Exited(st) if st.code() == Some(127)), "{e:?}");
        assert_eq!(e.to_string(), "the connection command ended (exit status: 127)");
        // also when the request is written after the child is gone
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exit 127"]);
        let mut c = Client::over_command(cmd).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let e = c.info().err().unwrap();
        assert!(matches!(&e, ConnError::Exited(st) if st.code() == Some(127)), "{e:?}");
        // a child still running is not Exited: it closed its output but
        // lives on (Closed; on Linux the socket closed with our request
        // unread in it may reset instead)
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exec >&- <&-; sleep 5"]);
        let mut c = Client::over_command(cmd).unwrap();
        let t0 = std::time::Instant::now();
        let e = c.info().err().unwrap();
        let reset = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe);
        assert!(matches!(&e, ConnError::Closed) || matches!(&e, ConnError::Io(io) if reset(io)), "{e:?}");
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    fn text_answer(out: &mut Vec<u8>, ty: u8, text: &[u8]) {
        let at = proto::begin(out, ty);
        out.extend_from_slice(text);
        proto::end(out, at);
    }

    /// A request on a busy subscription: the samples around the answer
    /// all come out of next() in order; an E answer is its error and the
    /// subscription goes on.
    #[test]
    fn requests_while_subscribed_keep_the_samples() {
        let (mut s, mut d) = subscribed();
        let mut out = Vec::new();
        for t in 1..=50 {
            live(&mut out, t, &[t as i32]);
        }
        directory(&mut out, &[("cpu", 10), ("gpu", 1)]);
        live(&mut out, 51, &[510, 5]);
        text_answer(&mut out, resp::INFO, b"host=box\nlistening=1\n");
        for t in 52..=60 {
            live(&mut out, t, &[t as i32 * 10, 6]);
        }
        text_answer(&mut out, resp::ERR, b"NoAgents");
        live(&mut out, 61, &[610, 7]);
        let mut ls = String::new();
        let mut row = Listener::new(Proto::Tcp, "127.0.0.1".parse().unwrap(), 7777);
        row.pid = Some(9);
        let mut l = Listening::default();
        l.listeners.push(row);
        proto::listening::write(&mut ls, &l);
        text_answer(&mut out, resp::LISTENING, ls.as_bytes());
        d.write_all(&out).unwrap();
        let info = s.info().unwrap();
        assert!(info.serves_listening());
        let mut b = Vec::new();
        proto::encode_agents(&mut b, 0, 0);
        assert!(matches!(s.request(&b, resp::AGENTS), Err(ConnError::Server(ServerError::NoAgents))));
        let l = s.listening().unwrap();
        assert_eq!((l[0].port, l[0].pid), (7777, Some(9)));
        let mut seen = Vec::new();
        while let Some(x) = s.try_next().unwrap() {
            seen.push((x.time(), x.get("gpu")));
        }
        assert_eq!(seen.len(), 61, "every sample, once");
        assert!(seen.windows(2).all(|w| w[0].0 + 1 == w[1].0), "in order");
        // the directory held between them applies from its place on
        assert_eq!((seen[49], seen[50], seen[60]), ((50, None), (51, Some(5.0)), (61, Some(7.0))));
    }

    /// The held samples are bounded: the oldest go first.
    #[test]
    fn held_samples_are_bounded() {
        let (mut s, mut d) = subscribed();
        let n = MAX_HELD as i64 + 100;
        let mut out = Vec::new();
        for t in 1..=n {
            live(&mut out, t, &[1]);
        }
        text_answer(&mut out, resp::INFO, b"host=box\n");
        let t = std::thread::spawn(move || d.write_all(&out).map(|_| d));
        s.info().unwrap();
        let _d = t.join().unwrap().unwrap();
        let first = s.try_next().unwrap().unwrap().time();
        assert_eq!(first, n - MAX_HELD as i64 + 1);
        assert_eq!(s.latest().unwrap().unwrap().time(), n);
    }

    /// A request that times out leaves the subscription usable: its late
    /// answer is skipped, and the next request gets its own.
    #[test]
    fn a_timed_out_request_skips_its_late_answer() {
        let (mut s, mut d) = subscribed();
        s.set_timeout(Some(Duration::from_millis(100)));
        // samples keep coming, the answer does not: still a timeout
        let mut d2 = d.try_clone().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let t = std::thread::spawn(move || {
            let mut t = 0;
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                t += 1;
                let mut out = Vec::new();
                live(&mut out, t, &[1]);
                d2.write_all(&out).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let t0 = std::time::Instant::now();
        assert!(matches!(s.info(), Err(ConnError::Timeout)));
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        t.join().unwrap();
        // the late answer, then the next request's
        let mut out = Vec::new();
        text_answer(&mut out, resp::INFO, b"host=late\n");
        text_answer(&mut out, resp::INFO, b"host=second\n");
        d.write_all(&out).unwrap();
        s.set_timeout(Some(Duration::from_secs(5)));
        assert_eq!(s.info().unwrap().host(), Some("second"));
        assert!(s.latest().unwrap().is_some(), "the samples are kept");
        // a late answer that comes while no request waits is skipped too
        s.set_timeout(Some(Duration::from_millis(50)));
        assert!(matches!(s.info(), Err(ConnError::Timeout)));
        let mut out = Vec::new();
        text_answer(&mut out, resp::ERR, b"NoAgents");
        live(&mut out, 1000, &[1]);
        d.write_all(&out).unwrap();
        s.set_timeout(Some(Duration::from_secs(5)));
        assert_eq!(s.next().unwrap().time(), 1000);
    }

    /// An answer of another type is Corrupt; a subscribe or two frames
    /// are refused before anything is sent.
    #[test]
    fn requests_that_cannot_be_matched() {
        let (mut s, mut d) = subscribed();
        let mut out = Vec::new();
        text_answer(&mut out, resp::SENSORS, b"t=1\n\n");
        d.write_all(&out).unwrap();
        assert!(matches!(s.info(), Err(ConnError::Corrupt { .. })));
        let mut b = Vec::new();
        proto::simple(&mut b, req::SUBSCRIBE);
        assert!(matches!(s.request(&b, resp::DIRECTORY), Err(ConnError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput));
        let mut b = Vec::new();
        proto::simple(&mut b, req::INFO);
        proto::simple(&mut b, req::INFO);
        assert!(matches!(s.request(&b, resp::INFO), Err(ConnError::Io(_))));
        assert!(matches!(s.request(&[], resp::INFO), Err(ConnError::Io(_))));
        assert!(matches!(s.history(10, 5, 1, &["cpu"]), Err(ConnError::Server(ServerError::BadRange))));
    }

    /// A request blocked in another thread returns when cancelled.
    #[test]
    fn cancel_a_request_while_subscribed() {
        let (mut s, _d) = subscribed();
        s.set_timeout(None);
        let h = s.cancel_handle().unwrap();
        let t = std::thread::spawn(move || s.info().err());
        std::thread::sleep(Duration::from_millis(100));
        h.cancel().unwrap();
        let e = t.join().unwrap();
        assert!(matches!(e, Some(ConnError::Closed) | Some(ConnError::Io(_))), "{e:?}");
    }

    /// The client's own listening request.
    #[test]
    fn client_listening() {
        let (a, b) = LocalStream::pair().unwrap();
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut d = Stream::Local(a);
        let mut out = Vec::new();
        text_answer(&mut out, resp::LISTENING, b"t=5\ncomplete=0\nunreadable=2\n\nudp\t::\t53\t-\t-\t0\t-\t-\n");
        text_answer(&mut out, resp::ERR, b"UnknownRequest");
        text_answer(&mut out, resp::LISTENING, b"t=5\n\ntcp\tnot an address\t1\n");
        d.write_all(&out).unwrap();
        let r = c.listening_report().unwrap();
        assert_eq!((r.complete, r.unreadable, r.listeners.len(), r.listeners[0].pid), (false, 2, 1, None));
        // an older daemon
        assert!(matches!(c.listening(), Err(ConnError::Server(ServerError::UnknownRequest))));
        assert!(matches!(c.listening(), Err(ConnError::Corrupt { what: "listening sockets" })));
    }

    /// A client whose request timed out: the late answer (even an `E`)
    /// does not answer the next request or fail subscribe, and a `D` is
    /// never taken for it; a per-call timeout leaves the client's alone.
    #[test]
    fn late_answers_of_a_plain_client_are_skipped() {
        let (a, b) = LocalStream::pair().unwrap();
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut d = Stream::Local(a);
        c.set_timeout(Some(Duration::from_secs(60)));
        let t0 = std::time::Instant::now();
        assert!(matches!(c.history_with_timeout(1000, 1060, 30, &["cpu"], Some(Duration::from_millis(50))), Err(ConnError::Timeout)));
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(c.timeout(), Some(Duration::from_secs(60)), "the client's timeout stays");
        let mut b = Vec::new();
        proto::simple(&mut b, req::INFO);
        assert!(matches!(c.request_with_timeout(&b, resp::INFO, Some(Duration::from_millis(50))), Err(ConnError::Timeout)));
        // both late answers come, then this request's own
        let mut out = Vec::new();
        let res = proto::QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        proto::encode_result_compact(&mut out, &res, None);
        text_answer(&mut out, resp::ERR, b"BadRange");
        text_answer(&mut out, resp::INFO, b"host=mine\n");
        d.write_all(&out).unwrap();
        assert_eq!(c.info().unwrap().host(), Some("mine"));
        // a request that times out, then subscribe: the D is the
        // subscription's even before the late answer came
        assert!(matches!(c.request_with_timeout(&b, resp::INFO, Some(Duration::from_millis(50))), Err(ConnError::Timeout)));
        let mut out = Vec::new();
        directory(&mut out, &[("cpu", 10)]);
        // ... and the late answer, an E, comes among the samples
        text_answer(&mut out, resp::ERR, b"NoAgents");
        live(&mut out, 7, &[70]);
        d.write_all(&out).unwrap();
        let mut sub = c.subscribe().unwrap();
        let x = sub.next().unwrap();
        assert_eq!((x.time(), x.get("cpu")), (7, Some(7.0)));
        // a late E before the D: skipped by subscribe
        let (a, b) = LocalStream::pair().unwrap();
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut d = Stream::Local(a);
        assert!(matches!(c.request_with_timeout(&b"\x01\x00\x00\x00i"[..], resp::INFO, Some(Duration::from_millis(50))), Err(ConnError::Timeout)));
        let mut out = Vec::new();
        text_answer(&mut out, resp::ERR, b"TooLarge");
        directory(&mut out, &[("cpu", 10)]);
        d.write_all(&out).unwrap();
        assert!(c.subscribe().is_ok());
    }

    /// Samples arriving in pieces do not keep a request from timing out;
    /// an answer arriving in pieces does.
    #[test]
    fn only_the_answer_renews_the_deadline() {
        let (mut s, d) = subscribed();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stop2, mut d2) = (stop.clone(), d.try_clone().unwrap());
        let t = std::thread::spawn(move || {
            let mut out = Vec::new();
            for t in 1..1000 {
                live(&mut out, t, &[1]);
            }
            // a byte every few ms: a sample is always half in
            for b in out {
                if stop2.load(std::sync::atomic::Ordering::Relaxed) || d2.write_all(&[b]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let t0 = std::time::Instant::now();
        let r = s.info_timeout_for_test(Duration::from_millis(200));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        t.join().unwrap();
        assert!(matches!(r, Err(ConnError::Timeout)), "{r:?}");
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        // a big answer trickling in past the timeout is not cut off. The
        // writer starts once the request has been sent and goes on until
        // well past the timeout by its own clock, not for a number of
        // chunks, so a slow machine cannot end the answer before the
        // timeout; the gaps it leaves (10 ms asleep) are a hundredth of the
        // timeout, so only a writer stalled a whole second could look like
        // a stall (#152: 20 ms gaps against 150 ms failed once on a busy
        // runner).
        let timeout = Duration::from_secs(1);
        let (mut s, d) = subscribed();
        let mut d2 = d.try_clone().unwrap();
        let t = std::thread::spawn(move || {
            // the subscribe with its flags byte (6 bytes), then the info
            // request (5)
            let mut sent = [0u8; 11];
            std::io::Read::read_exact(&mut d2, &mut sent).unwrap();
            assert_eq!((sent[4], sent[5], sent[10]), (req::SUBSCRIBE, proto::SUBSCRIBE_MS, req::INFO));
            let mut out = Vec::new();
            text_answer(&mut out, resp::INFO, &[b'x'; 4000]);
            let t0 = std::time::Instant::now();
            let mut rest = &out[..];
            while rest.len() > 1 && t0.elapsed() < timeout * 3 / 2 {
                d2.write_all(&rest[..1]).unwrap();
                rest = &rest[1..];
                std::thread::sleep(Duration::from_millis(10));
            }
            d2.write_all(rest).unwrap();
        });
        let t0 = std::time::Instant::now();
        assert_eq!(s.info_timeout_for_test(timeout).unwrap().len(), 4000);
        assert!(t0.elapsed() > timeout, "the answer came in {:?}, within the timeout: nothing tested", t0.elapsed());
        t.join().unwrap();
        // a subscribe frame with a second request in it is refused
        let (a, b) = LocalStream::pair().unwrap();
        let _keep = a;
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut f = Vec::new();
        proto::simple(&mut f, req::SUBSCRIBE);
        proto::simple(&mut f, req::INFO);
        assert!(matches!(c.request(&f, resp::DIRECTORY), Err(ConnError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput));
    }

    impl Subscription {
        fn info_timeout_for_test(&mut self, t: Duration) -> Result<Vec<u8>, ConnError> {
            let mut b = Vec::new();
            proto::simple(&mut b, req::INFO);
            self.request_with_timeout(&b, resp::INFO, Some(t))
        }
    }

    /// Per-call timeouts on a subscription.
    #[test]
    fn subscription_per_call_timeout() {
        let (mut s, mut d) = subscribed();
        s.set_timeout(Some(Duration::from_secs(60)));
        assert!(matches!(s.history_with_timeout(1000, 1060, 30, &["cpu"], Some(Duration::from_millis(50))), Err(ConnError::Timeout)));
        assert_eq!(s.timeout(), Some(Duration::from_secs(60)));
        let mut out = Vec::new();
        let res = proto::QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        proto::encode_result_compact(&mut out, &res, None);
        text_answer(&mut out, resp::INFO, b"host=x\n");
        d.write_all(&out).unwrap();
        let mut b = Vec::new();
        proto::simple(&mut b, req::INFO);
        let p = s.request_with_timeout(&b, resp::INFO, Some(Duration::from_secs(5))).unwrap();
        assert_eq!(p, b"host=x\n");
    }

    #[test]
    fn owned_samples_are_send_and_static() {
        fn check<T: Send + Sync + 'static>() {}
        check::<OwnedSample>();
        check::<Client>();
        check::<Subscription>();
    }
}
