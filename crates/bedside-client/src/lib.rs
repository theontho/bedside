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
//! ([`Client::over_ssh`], [`Client::over_command`]).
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
//! [`Info::os`], [`Info::filesystems`], [`Info::interval_duration`], and
//! [`Info::machine_id`], one id for the machine whatever it is called.
//!
//! History times are Unix seconds in the protocol; a live sample's are
//! Unix milliseconds ([`Sample::time_ms`]), which matters when the daemon
//! samples more than once a second.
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
//! Every typed request of a [`Client`] is on a [`Subscription`] too
//! ([`Subscription::info`], [`Subscription::history`],
//! [`Subscription::sensors`], ...), and [`Subscription::request`] sends one
//! built by hand; each waits for its answer. Samples that arrive
//! meanwhile are held in the subscription, in order, and
//! [`Subscription::next`], [`Subscription::latest`] and the others take
//! them as if they had arrived after the answer.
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
//! # Events
//!
//! [`Client::subscribe_events`] subscribes with events: the daemon pushes
//! what changes on the host (sockets starting and stopping to listen)
//! between the samples.
//! [`Subscription::drain_events`] takes those that have arrived,
//! [`Subscription::next_event`] waits for the next; samples arriving
//! meanwhile are held for [`Subscription::next`]. A client that stops
//! reading loses events to one [`EventKind::Resync`], after which it asks
//! for the state again. [`Info::serves_events`] says whether the daemon
//! has events, before subscribing; a daemon that refuses them gives the
//! client back ([`SubscribeError`]).
//!
//! Events and samples are taken apart, and neither takes the other:
//!
//! - Events wait in the subscription (up to [`MAX_EVENTS`]) until
//!   [`Subscription::drain_events`] or [`Subscription::next_event`] takes
//!   them.
//!   [`Subscription::next`], [`Subscription::latest`] and
//!   [`Subscription::latest_or_wait`] read past them and keep them.
//! - [`Subscription::latest`] and [`Subscription::latest_or_wait`] return
//!   only the newest sample: the samples before it are dropped, the events
//!   that came with them are not.
//! - So a program on its own tick calls both each tick: the newest sample
//!   for the display, then [`Subscription::drain_events`] for what happened
//!   meanwhile. One that only waits on samples still drains events now and
//!   then, or they pile up to one [`EventKind::Resync`].
//!
//! ```no_run
//! # fn main() -> Result<(), bedside_client::ConnError> {
//! use std::time::Duration;
//! let mut live = bedside_client::Client::open("/run/user/1000/bedside.sock", None)?.subscribe_events()?;
//! loop {
//!     // the newest sample (waiting up to 2 s for one)...
//!     if let Ok(s) = live.latest_or_wait(Some(Duration::from_secs(2))) {
//!         println!("cpu {:?} %", s.cpu());
//!     }
//!     // ...then every event since the last tick, in order
//!     let d = live.drain_events()?;
//!     for e in &d.events {
//!         println!("{} at {}", e.kind.name(), e.t_ms);
//!     }
//!     if d.dropped > 0 {
//!         // events were lost: ask for the state again
//!     }
//!     // lines a daemon never sends: log them
//!     for m in &d.malformed {
//!         eprintln!("{m}");
//!     }
//! }
//! # }
//! ```
//!
//! An event of a name this version does not know (from a newer daemon) is
//! an [`EventKind::Unknown`] with its name; a line that does not read at
//! all is not an event, and [`Drained::malformed`] hands it out for
//! logging. Fields a daemon leaves out (not known, or withheld by
//! its `[api]` settings) are None.
//!
//! # Syncing after a reconnect
//!
//! A client that keeps its own copy of a host's history asks
//! [`Client::changes`] with the [`Cursor`] of its last sync and
//! fetches only what changed since ([`Info::serves_changes`] says whether
//! the daemon answers it); its documentation walks through the flow.
//!
//! # Timeouts and cancelling
//!
//! Timeouts are `Option<Duration>`; None waits for as long as it takes.
//! A [`Client`] waits [`DEFAULT_TIMEOUT`] for each answer unless told
//! otherwise ([`Client::set_timeout`], [`Subscription::set_timeout`]).
//! One call waits as long as it says through [`Client::with_timeout`] (or
//! [`Subscription::with_timeout`]): a [`Timed`] view with every typed
//! request, whose answers wait that long, leaving the client's own
//! timeout as it is. A timeout is how long the connection may stay
//! silent, so an answer that keeps arriving is not cut off;
//! [`Timed::within`] limits the whole request.
//!
//! ```no_run
//! # fn main() -> Result<(), bedside_client::ConnError> {
//! use bedside_client::SortKey;
//! use std::time::Duration;
//! let mut live = bedside_client::Client::open("/run/user/1000/bedside.sock", None)?.subscribe()?;
//! let quick = Some(Duration::from_millis(500));
//! let top = live.with_timeout(quick).processes(SortKey::Cpu, 10)?;
//! let sensors = live.with_timeout(quick).sensors_at_most(32)?;
//! let listening = live.with_timeout(Some(Duration::from_secs(30))).listening()?;
//! # let _ = (top, sensors, listening);
//! # Ok(())
//! # }
//! ```
//!
//! A request that times out leaves the connection usable: its answer, when
//! it comes, is skipped, so it neither answers a later request nor fails
//! [`Client::subscribe`]. (Only when the daemon stopped reading, so that
//! the request itself could not be written in time, is the connection
//! closed: half a frame may be on its way.)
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
//! number; its API may change between minor versions until 1.0. It speaks
//! protocol [`proto::VERSION`] (4 since bedside 0.4.0): every connection
//! starts with a hello that carries it, and a daemon of another protocol
//! version fails the connection with [`ConnError::Version`], which says
//! which side to upgrade. Within a protocol version a daemon only adds
//! (info keys, series, fields of text and JSON answers), and this crate
//! ignores what it does not know (docs/PROTOCOL.md, "Versions").
//!
//! # Features
//!
//! - `remote` (on by default): TCP connections to other hosts
//!   (`host[:port]`, [`Addr::Tcp`]) and tokens, with the encrypted session
//!   a token sets up (the `secure` module). Without it the crate reaches the local
//!   daemon and a command such as `ssh HOST bedside connect --stdio`
//!   only, and depends on `libc` (Unix) and `bedside-proto` alone.
//! - `testing`: `testing::FakeDaemon`, a fake daemon on a socket pair
//!   for the tests of programs that use this crate.
//!
//! # Compatibility of the types
//!
//! bedside's own daemon is built on this crate too. What only it needs (the
//! listener, the daemon's half of the handshake, the record layer's
//! functions, the checks of its tokens file) is public but left out of
//! these docs: it may change or go in any version.
//!
//! The answers' types (such as [`Event`], [`Listener`],
//! [`Process`], [`RFrame`]) and the error enums are `#[non_exhaustive]`:
//! a later version may add fields and variants without breaking a build.
//! Match them with a `_` arm, and build the few a program makes itself
//! with their constructors (`new`) or from `Default`, and set the rest
//! with their `with_<field>` methods (`proto` docs, "Compatibility of the
//! types"), which keeps a test's fakes short:
//! `Reading::new(Group::Fans, "F0", Unit::Rpm, Value::Number(1200.0)).with_max(5000.0)`.
//! Opaque values such as [`Cursor`] keep their bytes private; store one as
//! its text ([`Cursor::to_hex`], [`str::parse`]).
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod addr;
pub mod auth;
pub mod conn;
pub mod error;
mod pending;
mod requests;
#[cfg(feature = "remote")]
pub mod secure;
mod subscribe;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod transport;
pub mod view;
#[cfg(windows)]
mod win;

/// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

pub use addr::Addr;
pub use bedside_proto as proto;
pub use bedside_proto::changes::{Changes, Cursor};
pub use bedside_proto::events::{Event, EventKind, Malformed};
pub use bedside_proto::info::{Filesystem, Gpu, GpuVendor, Info};
pub use bedside_proto::listening::{EnvStatus, Listener, Listening, Proto};
pub use bedside_proto::marks::{Mark, MarkKind, Marks};
pub use bedside_proto::procs::{Process, Processes, SortKey};
pub use bedside_proto::series;
pub use bedside_proto::top_procs::{TopHistory, TopProc, TopSnapshot};
pub use bedside_proto::{BucketStats, Directory, LiveTime, RFrame, RSeries};
pub use conn::{CancelHandle, Conn, Fill};
pub use error::{AuthError, ConnError, Failure, ServerError};
pub use pending::{MAX_EVENTS, MAX_HELD, MAX_MALFORMED};
pub use requests::{ListeningRequest, Timed};
pub use subscribe::{Drained, OwnedSample, Sample, SubscribeError, Subscription};
pub use view::{FsReading, GpuReading, Load, Memory};

#[cfg(all(test, unix))]
use bedside_proto::{req, resp};
#[cfg(all(test, unix))]
use pending::MAX_HELD_BYTES;
use pending::{Pending, deadline, shorter};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
#[cfg(all(test, unix))]
use std::time::Instant;
use subscribe::two_intervals;

/// The error for a TCP address in a build without the `remote` feature.
pub const NO_NET: &str = "bedside-client was built without its `remote` feature (no TCP connections or tokens)";

/// How long a [`Client`] waits for an answer unless told otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default timeout for completing the initial SSH hello handshake in
/// [`Client::over_ssh`] / [`Client::over_ssh_with`] when `connect_timeout`
/// is not set.
const SSH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Try connecting over each shell in `shells` in order, falling back only
/// when the error indicates an incompatible remote shell rather than an SSH
/// transport, timeout, auth, protocol-version, or no-daemon failure.
fn ssh_try_shells<T, F>(shells: &[transport::SshShell], mut connect: F) -> Result<T, ConnError>
where
    F: FnMut(transport::SshShell) -> Result<T, ConnError>,
{
    debug_assert!(!shells.is_empty());
    let mut best_not_installed: Option<ConnError> = None;
    let last = shells.len() - 1;
    for (idx, &shell) in shells.iter().enumerate() {
        match connect(shell) {
            Ok(c) => return Ok(c),
            Err(e) => {
                if idx == last {
                    let shell_mismatch = matches!(e, ConnError::Corrupt { .. }) || (matches!(e, ConnError::Exited(_)) && e.failure() == Failure::Other);
                    if shell_mismatch && let Some(prev) = best_not_installed {
                        return Err(prev);
                    }
                    return Err(e);
                }
                match &e {
                    ConnError::Exited(st) => match st.code() {
                        Some(255 | proto::NO_DAEMON_EXIT) => return Err(e),
                        // `cmd.exe` explicitly runs `exit /b 127` only when cmd
                        // syntax succeeded and `bedside.exe` was missing.
                        Some(127) if shell == transport::SshShell::Cmd => return Err(e),
                        Some(127) if best_not_installed.is_none() => {
                            best_not_installed = Some(e);
                        }
                        _ => {}
                    },
                    // Non-protocol shell output on stdout (e.g. error text from
                    // an incompatible shell before exit): try the next shell.
                    ConnError::Corrupt { .. } => {}
                    _ => return Err(e),
                }
            }
        }
    }
    unreachable!("shells is non-empty")
}

/// Shells that accept `binary` (None: every shell). Fails with `InvalidInput`
/// only when `binary` is rejected by every shell.
fn ssh_shells_for_binary(binary: Option<&str>) -> Result<Vec<transport::SshShell>, ConnError> {
    let Some(bin) = binary else {
        return Ok(transport::SshShell::ALL.to_vec());
    };
    let valid: Vec<_> = transport::SshShell::ALL.into_iter().filter(|&sh| transport::validate_remote_binary(bin, Some(sh)).is_ok()).collect();
    if valid.is_empty() {
        transport::validate_remote_binary(bin, None)?;
    }
    Ok(valid)
}

/// The shells hosts were found to have ([`Client::over_ssh_with`] without
/// a shell), by host and extra ssh arguments.
#[derive(Default)]
struct KnownShells(std::sync::Mutex<HashMap<(String, Vec<String>), transport::SshShell>>);

static KNOWN_SHELLS: std::sync::LazyLock<KnownShells> = std::sync::LazyLock::new(KnownShells::default);

impl KnownShells {
    /// [`ssh_try_shells`] over every shell, or first the one this host was
    /// found to have: with that one, "bedside is not installed" is the
    /// answer, not a reason to log in again with the next.
    #[cfg(all(test, unix))]
    fn connect<T, F>(&self, host: &str, extra_args: &[String], connect: F) -> Result<T, ConnError>
    where
        F: FnMut(transport::SshShell) -> Result<T, ConnError>,
    {
        self.connect_in(host, extra_args, &transport::SshShell::ALL, connect)
    }

    fn connect_in<T, F>(&self, host: &str, extra_args: &[String], allowed: &[transport::SshShell], mut connect: F) -> Result<T, ConnError>
    where
        F: FnMut(transport::SshShell) -> Result<T, ConnError>,
    {
        debug_assert!(!allowed.is_empty());
        let key = (host.to_string(), extra_args.to_vec());
        let lock = || self.0.lock().unwrap_or_else(|e| e.into_inner());
        let known = lock().get(&key).copied().filter(|s| allowed.contains(s));
        let mut first = None;
        if let Some(shell) = known {
            match connect(shell) {
                // it did not read the command: the host's shell changed
                Err(e @ ConnError::Corrupt { .. }) => first = Some(e),
                Err(ConnError::Exited(st)) if !matches!(st.code(), Some(127 | 255 | proto::NO_DAEMON_EXIT)) => first = Some(ConnError::Exited(st)),
                r => return r,
            }
        }
        let shells: Vec<transport::SshShell> = allowed.iter().copied().filter(|s| Some(*s) != known).collect();
        if shells.is_empty() {
            return Err(first.expect("known shell failed when allowed had only it"));
        }
        // each shell tried, and whether it says "not found" for sure
        let mut tried: Vec<(transport::SshShell, bool)> = Vec::new();
        let r = ssh_try_shells(&shells, |shell| {
            let r = connect(shell);
            tried.push((shell, matches!(&r, Err(ConnError::Exited(st)) if st.code() == Some(127))));
            r
        });
        let found = match &r {
            Ok(_) => tried.last().map(|t| t.0),
            Err(e) if matches!(e, ConnError::Exited(_)) && e.failure() == Failure::NoDaemon => tried.last().map(|t| t.0),
            // the last shell said it is not there, or only an earlier one
            // did and the others did not read their command
            Err(ConnError::Exited(st)) if st.code() == Some(127) => tried.iter().rev().find(|t| t.1).map(|t| t.0),
            Err(_) => None,
        };
        if let Some(shell) = found {
            let mut m = lock();
            // a program that names hosts without end starts over
            if m.len() >= 4096 {
                m.clear();
            }
            m.insert(key, shell);
            return r;
        }
        // no other shell answers: what the known one said
        match (r, first) {
            (Err(_), Some(e)) => Err(e),
            (r, _) => r,
        }
    }
}

/// The frame of a history request, checked as [`Client::history`] says.
fn checked_query_frame(start: i64, end: i64, step: u32, names: &[&str]) -> Result<Vec<u8>, ConnError> {
    proto::check_query(start, end, step, names).map_err(ServerError::from)?;
    if names.len() > u16::MAX as usize || names.iter().any(|n| n.len() > u16::MAX as usize) {
        return Err(ServerError::TooLarge.into());
    }
    let mut b = Vec::new();
    proto::query_frame(&mut b, start, end, step, names);
    if b.len() - 4 > proto::MAX_REQUEST as usize {
        return Err(ServerError::TooLarge.into());
    }
    Ok(b)
}

/// A blocking connection to a daemon, authenticated if it asked for a token.
///
/// Answers come in the order of the requests, so a request that times out
/// leaves its answer to be skipped when it arrives: the next request, or
/// [`Client::subscribe`], gets its own answer, not that one.
pub struct Client {
    pub(crate) conn: Conn,
    pub(crate) timeout: Option<Duration>,
    pub(crate) pend: Pending,
    /// the sampling interval of the last info read
    pub(crate) interval: Option<Duration>,
}

impl Client {
    /// Connect to `addr` without a token: the local socket or pipe, or a
    /// TCP daemon with `[api] auth = "off"`.
    pub fn connect(addr: &Addr) -> Result<Client, ConnError> {
        Client::connect_with_token(addr, None)
    }

    /// Connect to `addr` and, over TCP, authenticate with `token` (None:
    /// none) over an encrypted session. The local socket ignores it.
    pub fn connect_with_token(addr: &Addr, token: Option<&auth::TokenSpec>) -> Result<Client, ConnError> {
        let conn = auth::open(addr, token, Some(DEFAULT_TIMEOUT))?;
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
    /// daemon sees a client of its local socket). The hello is sent at
    /// once and the daemon's answer to it read before the first answer, so
    /// that a command which takes its time (ssh asking for a password) does
    /// not hold up this call. The command's stderr is left as `cmd` has it (by default this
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
        Client::over_child(s)
    }

    /// Connect to `host`'s daemon over SSH (`bedside connect --stdio`),
    /// trying a Unix POSIX shell first and automatically falling back to
    /// Windows OpenSSH (`cmd.exe`, then PowerShell) if the remote rejects
    /// POSIX shell syntax.
    ///
    /// Unlike [`Client::over_command`], this completes the protocol hello
    /// handshake before returning so it can detect an incompatible remote
    /// shell and fall back cleanly. Each shell tried is one ssh login; the
    /// process remembers which one a host has, so the next connection to it
    /// takes one.
    ///
    /// ```no_run
    /// # fn main() -> Result<(), bedside_client::ConnError> {
    /// let mut c = bedside_client::Client::over_ssh("winbox")?;
    /// println!("{:?}", c.info()?.host());
    /// # Ok(())
    /// # }
    /// ```
    pub fn over_ssh(host: &str) -> Result<Client, ConnError> {
        Client::over_ssh_with(host, &transport::SshOptions::default())
    }

    /// [`Client::over_ssh`] with [`transport::SshOptions`] (explicit remote
    /// shell, custom binary path, connect timeout, extra ssh arguments, or
    /// suppressed stderr).
    pub fn over_ssh_with(host: &str, opts: &transport::SshOptions) -> Result<Client, ConnError> {
        let timeout = opts.connect_timeout.map(|s| Duration::from_secs(u64::from(s).max(1) + 5)).unwrap_or(SSH_HANDSHAKE_TIMEOUT);
        let connect = |shell| {
            let cmd = transport::ssh_command_with(host, shell, opts)?;
            let s = transport::ChildStream::spawn(cmd).map_err(error::spawn_failed)?;
            let conn = auth::handshake(Conn::new(transport::Stream::Child(s)), None, Some(timeout))?;
            Ok(Client::from_conn(conn))
        };
        match opts.shell {
            Some(sh) => ssh_try_shells(&[sh], connect),
            None => {
                let allowed = ssh_shells_for_binary(opts.binary.as_deref())?;
                KNOWN_SHELLS.connect_in(host, &opts.extra_args, &allowed, connect)
            }
        }
    }

    /// [`Client::over_command`] on a child started: send the hello.
    fn over_child(s: transport::ChildStream) -> Result<Client, ConnError> {
        let mut conn = Conn::new(transport::Stream::Child(s));
        let mut b = Vec::with_capacity(9);
        proto::auth::hello_frame(&mut b);
        // a command that ended (or closed its input) before the hello was
        // written shows on the first request, as when it ends a moment later:
        // its write fails the same way, and its read finds the end
        match conn.send_req(&b, Some(DEFAULT_TIMEOUT)) {
            Err(ConnError::Exited(_)) => {}
            Err(ConnError::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted) => {}
            r => r?,
        }
        let mut c = Client::from_conn(conn);
        c.pend.hello = true;
        Ok(c)
    }

    /// A client on a connection that is ready (authenticated if needed).
    pub fn from_conn(conn: Conn) -> Client {
        Client { conn, timeout: Some(DEFAULT_TIMEOUT), pend: Pending::default(), interval: None }
    }

    /// How long to wait for each answer (default [`DEFAULT_TIMEOUT`]; None:
    /// no limit). It is how long the connection may stay silent: an answer
    /// that keeps arriving is not cut off ([`Timed::within`] limits the
    /// whole of it). A daemon that does not read the request for as long is
    /// a [`ConnError::Timeout`] too, and the connection is over then. A
    /// [`Subscription`] starts with it.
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

    /// Send a request frame (built with [`proto`]) and wait for the answer
    /// of type `want`: its payload. Every request of the protocol has a
    /// typed method ([`Client::info`], [`Client::sensors`], ...): this is for
    /// a frame built by hand, such as a test's malformed one.
    ///
    /// `frame` is a whole frame: what a `proto` `*_frame` function writes
    /// (length, type, payload), sent as it is. Do not wrap it in another
    /// frame; [`proto::frame`] makes one of a payload built by hand. The
    /// answer is a payload, for the matching `decode*` or `parse*`.
    ///
    /// ```no_run
    /// # fn main() -> Result<(), bedside_client::ConnError> {
    /// use bedside_client::proto::{self, req, resp};
    /// let mut c = bedside_client::Client::open("/run/user/1000/bedside.sock", None)?;
    /// let mut f = Vec::new();
    /// proto::empty_frame(&mut f, req::SENSORS); // the whole `n` frame
    /// let text = c.request(&f, resp::SENSORS)?; // the `N` payload, as c.sensors() reads it
    /// # let _ = text;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// The answer is the next frame the daemon sends (answers come in
    /// request order): one of another type than `want` is
    /// [`ConnError::Corrupt`], an `E` the error it names. A frame of
    /// several requests is refused ([`ConnError::Io`], `InvalidInput`), as
    /// its answers could not be told apart; a subscribe frame is sent as
    /// before and its `D` waited for, but use [`Client::subscribe`].
    pub fn request(&mut self, frame: &[u8], want: u8) -> Result<Vec<u8>, ConnError> {
        let t = self.timeout;
        self.with_timeout(t).request(frame, want)
    }

    /// Subscribe to live samples: the daemon sends one each sampling
    /// interval (normally a second) until the connection closes. The
    /// answers still to come of requests that timed out are skipped; the
    /// subscription skips any that come later.
    ///
    /// Sample times are to the millisecond ([`Sample::time_ms`],
    /// [`Sample::system_time`]): a daemon that samples more than once a
    /// second (an `interval` under 1) tells its samples apart that way.
    ///
    /// The subscription's timeout starts as the client's; after
    /// [`Client::info`] it is at least two sampling intervals and a second
    /// ([`Subscription::sample_wait`]), so that [`Subscription::next`]
    /// waits long enough for a daemon that samples less often than the
    /// timeout. (With the usual interval of a second, that changes
    /// nothing.)
    ///
    /// The client is given back when the daemon refuses the subscribe:
    /// see [`SubscribeError`].
    pub fn subscribe(self) -> Result<Subscription, SubscribeError> {
        self.subscribe_with(proto::Subscribe::default())
    }

    /// [`Client::subscribe`], and events too: the daemon tells of sockets
    /// starting and stopping to listen as they happen
    /// ([`Subscription::drain_events`], [`Subscription::next_event`]). It
    /// says what changes from now on: ask for the state as it is
    /// ([`Subscription::listening`]) after subscribing, and apply the events
    /// to it. An event may repeat what an answer already showed. What a
    /// connection is told follows the daemon's `[api]` disclosure settings,
    /// as for the answers: without `proc_args` a listening process comes
    /// without its command line. Daemons whose info lists events
    /// ([`Info::serves_events`]) serve it; a daemon from before events
    /// (protocol 4 without them) refuses it: `Server` `Corrupt`, and a
    /// client polls instead. The refusal gives the client back
    /// ([`SubscribeError::into_client`]), on the same connection: over SSH
    /// no new session is needed to subscribe without events.
    ///
    /// ```no_run
    /// # fn main() -> Result<(), bedside_client::ConnError> {
    /// let c = bedside_client::Client::open("/run/user/1000/bedside.sock", None)?;
    /// let live = match c.subscribe_events() {
    ///     Ok(s) => s,
    ///     // refused: subscribe without events on the same connection,
    ///     // and poll for what changed
    ///     Err(e) => match e.into_parts() {
    ///         (_, Some(c)) => c.subscribe()?,
    ///         (e, None) => return Err(e),
    ///     },
    /// };
    /// # let _ = live;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// ```no_run
    /// # fn main() -> Result<(), bedside_client::ConnError> {
    /// use bedside_client::EventKind;
    /// let mut live = bedside_client::Client::open("/run/user/1000/bedside.sock", None)?.subscribe_events()?;
    /// loop {
    ///     let e = live.next_event(None)?;
    ///     match e.kind {
    ///         EventKind::ListenerOpened(l) => println!("{} {}:{} opened by {}", l.proto.name(), l.addr, l.port, l.name),
    ///         EventKind::ListenerClosed(l) => println!("{} {}:{} closed", l.proto.name(), l.addr, l.port),
    ///         EventKind::Resync { .. } => { /* ask for the state again */ }
    ///         _ => {}
    ///     }
    /// }
    /// # }
    /// ```
    pub fn subscribe_events(self) -> Result<Subscription, SubscribeError> {
        self.subscribe_with(proto::Subscribe::new(proto::SUBSCRIBE_EVENTS))
    }

    /// Subscribe with the request `sub` ([`Client::subscribe`],
    /// [`Client::subscribe_events`]). When the daemon refuses it (an `E`
    /// answer), the error gives the client back ([`SubscribeError`]).
    pub fn subscribe_with(mut self, sub: proto::Subscribe) -> Result<Subscription, SubscribeError> {
        let mut b = Vec::with_capacity(6);
        sub.frame(&mut b);
        if let Err(e) = self.conn.send_req(&b, self.timeout) {
            return Err(SubscribeError::lost(e));
        }
        // late answers of requests that timed out are skipped on the way
        let p = match self.pend.await_answer(&mut self.conn, &[], self.timeout, None, true) {
            Ok((_, p)) => p,
            // the daemon answered E: the connection stays as it was
            Err(e @ ConnError::Server(_)) => return Err(SubscribeError { error: e, client: Some(Box::new(self)) }),
            Err(e) => return Err(SubscribeError::lost(e)),
        };
        let timeout = match (self.timeout, self.interval) {
            (Some(t), Some(i)) => Some(t.max(two_intervals(i))),
            (t, _) => t,
        };
        let mut s = Subscription {
            conn: self.conn,
            timeout,
            series: Arc::default(),
            values: Vec::new(),
            time: LiveTime { secs: 0, millis: 0 },
            buf: p,
            pend: self.pend,
            interval: self.interval,
            events: VecDeque::new(),
            malformed: VecDeque::new(),
            malformed_dropped: 0,
        };
        s.set_directory().map_err(SubscribeError::lost)?;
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
        out.extend_from_slice(b"host=box\nproto=4\n");
        proto::end(&mut out, at);
        let mut res = proto::QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        res.series[0].scale = 10;
        res.series[0].aggs[1].add_raw(255);
        proto::history_frame(&mut out, &res, None).unwrap();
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
            out.i64le(t * 1000);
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
        out.i64le(t * 1000);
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

    /// A `H` frame of `kinds` at `t_ms`.
    fn events_frame(out: &mut Vec<u8>, t_ms: i64, kinds: &[EventKind]) {
        let mut text = String::new();
        proto::events::write_header(&mut text, t_ms);
        for k in kinds {
            proto::events::write_line(&mut text, k);
        }
        let at = proto::begin(out, resp::EVENTS);
        out.extend_from_slice(text.as_bytes());
        proto::end(out, at);
    }

    fn listener_ev(port: u16) -> EventKind {
        EventKind::ListenerOpened(Listener::new(Proto::Tcp, "127.0.0.1".parse().unwrap(), port))
    }

    /// `subscribe_events` asks for events; they come between the samples
    /// and are taken apart from them: `next` skips none of the samples and
    /// `events` none of the events, in whichever order they are called.
    #[test]
    fn events_come_between_the_samples() {
        let (a, b) = LocalStream::pair().unwrap();
        let c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut d = Stream::Local(a);
        let mut out = Vec::new();
        directory(&mut out, &[("cpu", 10)]);
        d.write_all(&out).unwrap();
        let mut s = c.subscribe_events().unwrap();
        let mut sent = [0u8; 6];
        std::io::Read::read_exact(&mut d, &mut sent).unwrap();
        assert_eq!(sent, [2, 0, 0, 0, req::SUBSCRIBE, proto::SUBSCRIBE_EVENTS]);
        assert!(s.drain_events().map(|d| d.events).unwrap().is_empty());
        let mut out = Vec::new();
        live(&mut out, 100, &[10]);
        events_frame(&mut out, 100_500, &[listener_ev(8001), listener_ev(8002)]);
        live(&mut out, 101, &[20]);
        events_frame(&mut out, 101_500, &[listener_ev(8003)]);
        d.write_all(&out).unwrap();
        // a sample first: the events after it are kept
        assert_eq!(s.next().unwrap().time(), 100);
        assert_eq!(s.next().unwrap().time(), 101);
        let got = s.drain_events().map(|d| d.events).unwrap();
        let ports: Vec<(i64, u16)> = got
            .iter()
            .map(|e| match &e.kind {
                EventKind::ListenerOpened(l) => (e.t_ms, l.port),
                _ => (0, 0),
            })
            .collect();
        assert_eq!(ports, [(100_500, 8001), (100_500, 8002), (101_500, 8003)]);
        // events first: the samples are held for next
        let mut out = Vec::new();
        live(&mut out, 102, &[30]);
        events_frame(&mut out, 102_500, &[listener_ev(8004)]);
        live(&mut out, 103, &[40]);
        d.write_all(&out).unwrap();
        let e = s.next_event(Some(Duration::from_secs(5))).unwrap();
        assert!(matches!(e.kind, EventKind::ListenerOpened(l) if l.port == 8004));
        assert_eq!(s.next().unwrap().time(), 102);
        assert_eq!(s.next().unwrap().time(), 103);
        assert!(matches!(s.next_event(Some(Duration::from_millis(20))), Err(ConnError::Timeout)));
        // events that come while a request waits are kept for later
        let mut out = Vec::new();
        events_frame(&mut out, 104_000, &[listener_ev(8005)]);
        text_answer(&mut out, resp::INFO, b"host=h\n");
        d.write_all(&out).unwrap();
        assert_eq!(s.info().unwrap().host(), Some("h"));
        assert_eq!(s.drain_events().map(|d| d.events).unwrap().len(), 1);
        // the info request read: a socket closed with unread input resets
        // the connection (Linux)
        let mut req = [0u8; 5];
        std::io::Read::read_exact(&mut d, &mut req).unwrap();
        assert_eq!(req[4], req::INFO);
        // the connection ends: the events it sent, then Closed
        let mut out = Vec::new();
        events_frame(&mut out, 105_000, &[listener_ev(8006)]);
        d.write_all(&out).unwrap();
        drop(d);
        let e = s.next_event(Some(Duration::from_secs(5))).unwrap();
        assert!(matches!(e.kind, EventKind::ListenerOpened(l) if l.port == 8006));
        // the end may take a moment to show
        assert!(s.next_event(Some(Duration::from_secs(5))).unwrap_err().is_closed());
        assert!(s.drain_events().map(|d| d.events).unwrap_err().is_closed());
    }

    /// Events that arrive while a request waits are bounded too: past
    /// MAX_EVENTS the oldest frames are dropped, and the resync counts
    /// their events and what a resync among them counted.
    #[test]
    fn events_held_during_a_request_are_bounded() {
        let (mut s, mut d) = subscribed();
        let per = 1000;
        let frames = MAX_EVENTS / per + 2;
        let kinds: Vec<EventKind> = (0..per).map(|i| listener_ev(1000 + i as u16)).collect();
        let mut out = Vec::new();
        events_frame(&mut out, 1, &[EventKind::Resync { dropped: 100 }]);
        for f in 0..frames {
            events_frame(&mut out, 2 + f as i64, &kinds);
        }
        text_answer(&mut out, resp::INFO, b"host=h\n");
        let w = std::thread::spawn(move || {
            d.write_all(&out).unwrap();
            d
        });
        s.set_timeout(Some(Duration::from_secs(10)));
        assert_eq!(s.info().unwrap().host(), Some("h"));
        assert!(s.pend.held_event_count <= MAX_EVENTS);
        let _d = w.join().unwrap();
        let got = s.drain_events().map(|d| d.events).unwrap();
        let EventKind::Resync { dropped } = got[0].kind else { panic!("{:?}", got[0]) };
        assert!(got.len() <= MAX_EVENTS);
        assert_eq!(dropped as usize + got.len() - 1, 100 + frames * per);
    }

    /// A count of lost malformed lines is handed out before the end of
    /// the connection, even with no event or line left to give.
    #[test]
    fn a_loss_count_comes_before_closed() {
        let (mut s, d) = subscribed();
        s.malformed_dropped = 3;
        // the end of the stream (dropping the socket with the subscribe
        // unread would reset it on Linux instead)
        d.shutdown_write().unwrap();
        let got = s.drain_events().unwrap();
        assert_eq!((got.events.len(), got.malformed.len(), got.malformed_dropped), (0, 0, 3));
        assert!(s.drain_events().unwrap_err().is_closed());
    }

    /// Malformed lines in frames dropped while a request waits are counted
    /// in `malformed_dropped` with the rest: every line is either handed
    /// out or counted.
    #[test]
    fn malformed_lines_dropped_during_a_request_are_counted() {
        let (mut s, mut d) = subscribed();
        let frames = MAX_HELD + 1;
        let per = MAX_MALFORMED;
        let bad: String = (0..per).map(|_| "ev=resync\tdropped=x\n").collect();
        let mut out = Vec::new();
        for f in 0..frames {
            text_answer(&mut out, resp::EVENTS, format!("t={f}\n{bad}").as_bytes());
        }
        text_answer(&mut out, resp::INFO, b"host=h\n");
        let w = std::thread::spawn(move || {
            d.write_all(&out).unwrap();
            d
        });
        s.set_timeout(Some(Duration::from_secs(10)));
        assert_eq!(s.info().unwrap().host(), Some("h"));
        let _d = w.join().unwrap();
        let got = s.drain_events().unwrap();
        assert_eq!(got.malformed.len(), MAX_MALFORMED);
        assert_eq!(got.malformed.len() as u64 + got.malformed_dropped, (frames * per) as u64);
    }

    /// Events nobody takes are kept up to MAX_EVENTS; past that they are
    /// dropped for one resync that counts them, and the newer ones follow.
    #[test]
    fn events_not_taken_end_in_one_resync() {
        let (mut s, mut d) = subscribed();
        let per = 100;
        let frames = MAX_EVENTS / per + 2;
        let kinds: Vec<EventKind> = (0..per).map(|i| listener_ev(1000 + i as u16)).collect();
        let mut out = Vec::new();
        for f in 0..frames {
            events_frame(&mut out, f as i64, &kinds);
        }
        // more than a socket buffer: written while the client reads
        let w = std::thread::spawn(move || {
            d.write_all(&out).unwrap();
            d
        });
        // reading for samples keeps the events, which nobody takes
        while !w.is_finished() {
            assert!(s.latest().unwrap().is_none());
            std::thread::sleep(Duration::from_millis(1));
        }
        let _d = w.join().unwrap();
        let got = s.drain_events().map(|d| d.events).unwrap();
        let EventKind::Resync { dropped } = got[0].kind else { panic!("{:?}", got[0]) };
        assert!(got.len() <= MAX_EVENTS);
        assert_eq!(dropped as usize + got.len() - 1, frames * per);
        assert!(got[1..].iter().all(|e| matches!(e.kind, EventKind::ListenerOpened(_))));
    }

    /// Samples of one second have distinct times, to the millisecond.
    #[test]
    fn sample_times_to_the_millisecond() {
        let (mut s, mut d) = subscribed();
        let mut sent = [0u8; 5];
        std::io::Read::read_exact(&mut d, &mut sent).unwrap();
        assert_eq!(sent, [1, 0, 0, 0, req::SUBSCRIBE]);
        let mut out = Vec::new();
        for ms in [0, 250, 500, 750] {
            proto::live_frame(&mut out, 1_800_000_000_000 + ms, [ms as i32].into_iter());
        }
        d.write_all(&out).unwrap();
        let mut seen = Vec::new();
        for _ in 0..4 {
            let x = s.next().unwrap();
            assert_eq!(x.time(), 1_800_000_000);
            seen.push((x.time_ms(), x.subsec_millis(), x.system_time()));
        }
        assert_eq!(seen[1], (1_800_000_000_250, 250, std::time::UNIX_EPOCH + Duration::from_millis(1_800_000_000_250)));
        let ms: Vec<i64> = seen.iter().map(|x| x.0).collect();
        assert_eq!(ms, [1_800_000_000_000, 1_800_000_000_250, 1_800_000_000_500, 1_800_000_000_750]);
        // to_owned keeps them
        out.clear();
        proto::live_frame(&mut out, 1_800_000_002_125, [9].into_iter());
        d.write_all(&out).unwrap();
        let o = s.next().unwrap().to_owned();
        assert_eq!((o.time(), o.time_ms(), o.subsec_millis(), o.live_time().millis), (1_800_000_002, 1_800_000_002_125, 125, 125));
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
        out.extend_from_slice(b"LocalOnly");
        proto::end(&mut out, at);
        let at = proto::begin(&mut out, resp::ERR);
        out.extend_from_slice(b"SomethingNew");
        proto::end(&mut out, at);
        // a live frame that does not decode
        let at = proto::begin(&mut out, resp::LIVE);
        out.push(1);
        proto::end(&mut out, at);
        d.write_all(&out).unwrap();
        assert!(matches!(s.next(), Err(ConnError::Server(ServerError::LocalOnly))));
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
        assert!(matches!(e, Some(ConnError::Closed | ConnError::Io(_))), "{e:?}");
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
            proto::empty_frame(&mut out, resp::INFO);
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
        proto::history_frame(&mut out, &res, None).unwrap();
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
        // the daemon's end: a challenge that asks for no token, to each hello
        let t = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = l.accept().unwrap();
                let mut hello = [0u8; 9];
                std::io::Read::read_exact(&mut s, &mut hello).unwrap();
                assert_eq!(hello, [5, 0, 0, 0, b'a', 4, 0, 0, 0]);
                let mut ch = Vec::new();
                proto::auth::challenge_frame(&mut ch, proto::auth::Mode::Off, None);
                s.write_all(&ch).unwrap();
            }
        });
        let addr = format!("unix:{}", path.display());
        assert!(Client::open(&addr, Some("not a token spec")).is_ok());
        assert!(Client::open(&addr, None).is_ok());
        t.join().unwrap();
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
        // also when it ended before the hello was written (the shell is
        // quick): over_command does not fail, the first request does (#197)
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exit 127"]);
        let child = transport::ChildStream::spawn(cmd).unwrap();
        while child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut c = Client::over_child(child).unwrap();
        let e = c.info().err().unwrap();
        assert!(matches!(&e, ConnError::Exited(st) if st.code() == Some(127)), "{e:?}");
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
        // and when it had closed them before the hello was written
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exec >&- <&-; sleep 5"]);
        let child = transport::ChildStream::spawn(cmd).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let mut c = Client::over_child(child).unwrap();
        let e = c.info().err().unwrap();
        assert!(matches!(&e, ConnError::Closed) || matches!(&e, ConnError::Io(io) if reset(io)), "{e:?}");
    }

    #[cfg(unix)]
    #[test]
    fn ssh_shell_fallback_matrix() {
        use std::os::unix::process::ExitStatusExt;
        use transport::SshShell;
        let exit = |c: i32| ConnError::Exited(std::process::ExitStatus::from_raw((c & 0xff) << 8));

        // 1. Unix POSIX succeeds on first attempt
        let mut tried = Vec::new();
        let r = ssh_try_shells(&SshShell::ALL, |sh| {
            tried.push(sh);
            Ok(sh)
        });
        assert_eq!(r.unwrap(), SshShell::Posix);
        assert_eq!(tried, [SshShell::Posix]);

        // 2. SSH transport failure (255) stops immediately without retrying
        let mut tried = Vec::new();
        let e = ssh_try_shells::<(), _>(&SshShell::ALL, |sh| {
            tried.push(sh);
            Err(exit(255))
        })
        .unwrap_err();
        assert_eq!(e.failure(), Failure::Transport);
        assert_eq!(tried, [SshShell::Posix]);

        // 3. Unix NoDaemon (69) stops immediately
        let mut tried = Vec::new();
        let e = ssh_try_shells::<(), _>(&SshShell::ALL, |sh| {
            tried.push(sh);
            Err(exit(proto::NO_DAEMON_EXIT))
        })
        .unwrap_err();
        assert_eq!(e.failure(), Failure::NoDaemon);
        assert_eq!(tried, [SshShell::Posix]);

        // 4. Timeout stops immediately
        let mut tried = Vec::new();
        let e = ssh_try_shells::<(), _>(&SshShell::ALL, |sh| {
            tried.push(sh);
            Err(ConnError::Timeout)
        })
        .unwrap_err();
        assert_eq!(e.failure(), Failure::Timeout);
        assert_eq!(tried, [SshShell::Posix]);

        // 5. Windows cmd.exe: Posix fails with 9009 (truncated to 49 on Unix), Cmd succeeds
        let mut tried = Vec::new();
        let r = ssh_try_shells(&SshShell::ALL, |sh| {
            tried.push(sh);
            match sh {
                SshShell::Posix => Err(exit(9009)),
                SshShell::Cmd => Ok("cmd-ok"),
                SshShell::PowerShell => unreachable!(),
            }
        });
        assert_eq!(r.unwrap(), "cmd-ok");
        assert_eq!(tried, [SshShell::Posix, SshShell::Cmd]);

        // 6. Windows cmd.exe with Git Bash `sh` on PATH (Posix exits 127) -> Cmd finds bedside.exe
        let mut tried = Vec::new();
        let r = ssh_try_shells(&SshShell::ALL, |sh| {
            tried.push(sh);
            match sh {
                SshShell::Posix => Err(exit(127)),
                SshShell::Cmd => Ok("cmd-found"),
                SshShell::PowerShell => unreachable!(),
            }
        });
        assert_eq!(r.unwrap(), "cmd-found");
        assert_eq!(tried, [SshShell::Posix, SshShell::Cmd]);

        // 7. Windows cmd.exe with bedside.exe not installed: Cmd exits 127 -> stops before PowerShell
        let mut tried = Vec::new();
        let e = ssh_try_shells::<(), _>(&SshShell::ALL, |sh| {
            tried.push(sh);
            match sh {
                SshShell::Posix => Err(exit(9009)),
                SshShell::Cmd => Err(exit(127)),
                SshShell::PowerShell => unreachable!(),
            }
        })
        .unwrap_err();
        assert_eq!(e.failure(), Failure::NotInstalled);
        assert_eq!(tried, [SshShell::Posix, SshShell::Cmd]);

        // 8. Windows PowerShell: Posix fails (1 or Corrupt), Cmd fails (1), PowerShell succeeds
        let mut tried = Vec::new();
        let r = ssh_try_shells(&SshShell::ALL, |sh| {
            tried.push(sh);
            match sh {
                SshShell::Posix => Err(ConnError::corrupt("frame length")),
                SshShell::Cmd => Err(exit(1)),
                SshShell::PowerShell => Ok("ps-ok"),
            }
        });
        assert_eq!(r.unwrap(), "ps-ok");
        assert_eq!(tried, [SshShell::Posix, SshShell::Cmd, SshShell::PowerShell]);

        // 9. Windows PowerShell NoDaemon (69) and NotInstalled (127)
        let e = ssh_try_shells::<(), _>(&SshShell::ALL, |sh| match sh {
            SshShell::PowerShell => Err(exit(proto::NO_DAEMON_EXIT)),
            _ => Err(exit(1)),
        })
        .unwrap_err();
        assert_eq!(e.failure(), Failure::NoDaemon);

        let e = ssh_try_shells::<(), _>(&SshShell::ALL, |sh| match sh {
            SshShell::PowerShell => Err(exit(127)),
            _ => Err(exit(1)),
        })
        .unwrap_err();
        assert_eq!(e.failure(), Failure::NotInstalled);

        // 10. Unix host without bedside: Posix exits 127, Cmd & PowerShell fail with sh syntax
        // error (exit 2) -> preserves the original NotInstalled (127) error!
        let mut tried = Vec::new();
        let e = ssh_try_shells::<(), _>(&SshShell::ALL, |sh| {
            tried.push(sh);
            match sh {
                SshShell::Posix => Err(exit(127)),
                SshShell::Cmd | SshShell::PowerShell => Err(exit(2)),
            }
        })
        .unwrap_err();
        assert_eq!(e.failure(), Failure::NotInstalled);
        assert_eq!(tried, [SshShell::Posix, SshShell::Cmd, SshShell::PowerShell]);

        // 11. Explicit single shell never falls back
        let mut tried = Vec::new();
        let e = ssh_try_shells::<(), _>(&[SshShell::PowerShell], |sh| {
            tried.push(sh);
            Err(exit(1))
        })
        .unwrap_err();
        assert_eq!(e.failure(), Failure::Other);
        assert_eq!(tried, [SshShell::PowerShell]);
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
        text_answer(&mut out, resp::INFO, b"host=box\n");
        for t in 52..=60 {
            live(&mut out, t, &[t as i32 * 10, 6]);
        }
        text_answer(&mut out, resp::ERR, b"LocalOnly");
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
        assert!(info.host().is_some());
        let mut b = Vec::new();
        proto::empty_frame(&mut b, req::RELOAD);
        assert!(matches!(s.request(&b, resp::RELOADED), Err(ConnError::Server(ServerError::LocalOnly))));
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

    /// The shell a host was found to have is asked alone from then on.
    #[test]
    fn a_hosts_shell_is_remembered() {
        use std::os::unix::process::ExitStatusExt;
        use transport::SshShell::{self, Cmd, Posix, PowerShell};
        let exit = |c: i32| Err(ConnError::Exited(std::process::ExitStatus::from_raw(c << 8)));
        let known = KnownShells::default();
        // what each shell answers on the host -> the shells tried, the result
        let go = |host: &str, answer: &dyn Fn(SshShell) -> Result<(), ConnError>| {
            let mut tried = Vec::new();
            let r = known.connect(host, &[], |sh| {
                tried.push(sh);
                answer(sh)
            });
            (tried, r.map_err(|e| e.failure()))
        };
        // a Unix host without bedside: three logins once, then one
        let bare = |sh| if sh == Posix { exit(127) } else { exit(2) };
        assert_eq!(go("bare", &bare), (vec![Posix, Cmd, PowerShell], Err(Failure::NotInstalled)));
        assert_eq!(go("bare", &bare), (vec![Posix], Err(Failure::NotInstalled)));
        // bedside was installed there
        assert_eq!(go("bare", &|_| Ok(())), (vec![Posix], Ok(())));
        // a Windows host
        let win = |sh| if sh == PowerShell { Ok(()) } else { exit(1) };
        assert_eq!(go("win", &win), (vec![Posix, Cmd, PowerShell], Ok(())));
        assert_eq!(go("win", &win), (vec![PowerShell], Ok(())));
        assert_eq!(go("win", &|_| exit(proto::NO_DAEMON_EXIT)), (vec![PowerShell], Err(Failure::NoDaemon)));
        // its shell changed: the others are tried, and the new one kept
        let cmd = |sh| if sh == Cmd { exit(127) } else { exit(1) };
        assert_eq!(go("win", &cmd), (vec![PowerShell, Posix, Cmd], Err(Failure::NotInstalled)));
        assert_eq!(go("win", &cmd), (vec![Cmd], Err(Failure::NotInstalled)));
        // a host that cannot be reached teaches nothing
        assert_eq!(go("off", &|_| exit(255)), (vec![Posix], Err(Failure::Transport)));
        assert_eq!(go("off", &win), (vec![Posix, Cmd, PowerShell], Ok(())));

        // CRT-011: auto shell selection skips shells whose binary validation fails
        // (e.g. `%` is valid on POSIX and PowerShell, rejected by cmd.exe)
        let allowed = ssh_shells_for_binary(Some(r"C:\Tools\100%\bedside.exe")).unwrap();
        assert_eq!(allowed, vec![Posix, PowerShell]);
        let mut tried = Vec::new();
        let r = known.connect_in("ps-pct", &[], &allowed, |sh| {
            tried.push(sh);
            if sh == PowerShell { Ok(()) } else { exit(1) }
        });
        assert_eq!((tried, r.is_ok()), (vec![Posix, PowerShell], true));
        // On Unix where binary is missing, POSIX NotInstalled (127) is preserved
        let mut tried = Vec::new();
        let r = known.connect_in("unix-pct", &[], &allowed, |sh| {
            tried.push(sh);
            if sh == Posix { exit(127) } else { exit(2) }
        });
        assert_eq!((tried, r.unwrap_err().failure()), (vec![Posix, PowerShell], Failure::NotInstalled));
        // Universally invalid binary fails immediately before any shell is tried
        assert!(ssh_shells_for_binary(Some("bedside\nid")).is_err());
    }

    /// The counts a daemon sends are added without overflow, in the queue
    /// of events and in the frames held during a request.
    #[test]
    fn absurd_loss_counts_do_not_overflow() {
        let (mut s, _d) = subscribed();
        let mut huge = Vec::new();
        events_frame(&mut huge, 1, &[EventKind::Resync { dropped: u64::MAX }, EventKind::Resync { dropped: u64::MAX }]);
        let mut many = Vec::new();
        let kinds: Vec<EventKind> = (0..MAX_EVENTS).map(|_| listener_ev(80)).collect();
        events_frame(&mut many, 2, &kinds);
        s.keep_events(&huge[5..]);
        s.keep_events(&many[5..]);
        assert!(matches!(s.events.front().unwrap().kind, EventKind::Resync { dropped: u64::MAX }));
        let mut p = Pending::default();
        for _ in 0..3 {
            p.hold(resp::EVENTS, huge[5..].to_vec());
            p.hold(resp::EVENTS, many[5..].to_vec());
        }
        assert_eq!(p.events_lost, u64::MAX);
    }

    /// Held frames are bounded in bytes, and a directory that no sample
    /// needs does not stay.
    #[test]
    fn held_frames_are_bounded_in_bytes() {
        let sum = |p: &Pending| p.held.iter().map(|f| f.1.len()).sum::<usize>();
        let big = proto::MAX_FRAME as usize / 2;
        let mut p = Pending::default();
        for k in 0..20u8 {
            p.hold(resp::DIRECTORY, vec![k; big]);
            p.hold(resp::EVENTS, b"t=1\nev=x\n".to_vec());
        }
        assert_eq!(p.held.iter().filter(|f| f.0 == resp::DIRECTORY).count(), 1);
        assert_eq!(p.held.iter().find(|f| f.0 == resp::DIRECTORY).unwrap().1[0], 19, "the newest");
        assert_eq!(p.held_events, 20);
        for k in 0..20u8 {
            p.hold(resp::LIVE, vec![k; big]);
            p.hold(resp::DIRECTORY, vec![k; big]);
            assert!(sum(&p) <= MAX_HELD_BYTES && p.held_bytes == sum(&p), "{}", sum(&p));
        }
        // the oldest went, the newest are there in order
        assert_eq!(p.events_lost, 20);
        let order: Vec<(u8, u8)> = p.held.iter().map(|f| (f.0, f.1[0])).collect();
        assert_eq!(order.last(), Some(&(resp::DIRECTORY, 19)));
        assert!(order.contains(&(resp::LIVE, 19)));
        while p.pop().is_some() {}
        assert_eq!((p.held_bytes, p.held_live, p.held_events, p.held_event_count), (0, 0, 0, 0));
    }

    /// A peer that keeps sending something else, or an answer a byte at a
    /// time, does not hold a call past its limit.
    #[test]
    fn other_traffic_does_not_extend_the_limits() {
        let (mut s, mut d) = subscribed();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let t = std::thread::spawn(move || {
            let mut ev = Vec::new();
            events_frame(&mut ev, 1, &[listener_ev(80)]);
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                d.write_all(&ev).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            d
        });
        s.set_timeout(Some(Duration::from_millis(100)));
        let t0 = Instant::now();
        assert!(matches!(s.next(), Err(ConnError::Timeout)));
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut d = t.join().unwrap();
        // an info answer that trickles in
        let t = std::thread::spawn(move || {
            let mut out = Vec::new();
            text_answer(&mut out, resp::INFO, &b"host=slow\n".repeat(8));
            for b in out {
                d.write_all(&[b]).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            d
        });
        let long = Some(Duration::from_secs(20));
        assert!(matches!(s.with_timeout(long).within(Duration::from_millis(100)).info(), Err(ConnError::Timeout)));
        assert!(!t.is_finished(), "before the answer was complete");
        let mut d = t.join().unwrap();
        // and the connection goes on: that answer is skipped
        let mut out = Vec::new();
        text_answer(&mut out, resp::INFO, b"host=next\n");
        d.write_all(&out).unwrap();
        assert_eq!(s.with_timeout(long).info().unwrap().host(), Some("next"));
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
        text_answer(&mut out, resp::ERR, b"LocalOnly");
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
        proto::subscribe_frame(&mut b);
        assert!(matches!(s.request(&b, resp::DIRECTORY), Err(ConnError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput));
        let mut b = Vec::new();
        proto::empty_frame(&mut b, req::INFO);
        proto::empty_frame(&mut b, req::INFO);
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
        assert!(matches!(e, Some(ConnError::Closed | ConnError::Io(_))), "{e:?}");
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
        // an error from the daemon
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
        assert!(matches!(c.with_timeout(Some(Duration::from_millis(50))).history(1000, 1060, 30, &["cpu"]), Err(ConnError::Timeout)));
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(c.timeout(), Some(Duration::from_secs(60)), "the client's timeout stays");
        let mut b = Vec::new();
        proto::empty_frame(&mut b, req::INFO);
        assert!(matches!(c.with_timeout(Some(Duration::from_millis(50))).request(&b, resp::INFO), Err(ConnError::Timeout)));
        // both late answers come, then this request's own
        let mut out = Vec::new();
        let res = proto::QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        proto::history_frame(&mut out, &res, None).unwrap();
        text_answer(&mut out, resp::ERR, b"BadRange");
        text_answer(&mut out, resp::INFO, b"host=mine\n");
        d.write_all(&out).unwrap();
        assert_eq!(c.info().unwrap().host(), Some("mine"));
        // a request that times out, then subscribe: the D is the
        // subscription's even before the late answer came
        assert!(matches!(c.with_timeout(Some(Duration::from_millis(50))).request(&b, resp::INFO), Err(ConnError::Timeout)));
        let mut out = Vec::new();
        directory(&mut out, &[("cpu", 10)]);
        // ... and the late answer, an E, comes among the samples
        text_answer(&mut out, resp::ERR, b"LocalOnly");
        live(&mut out, 7, &[70]);
        d.write_all(&out).unwrap();
        let mut sub = c.subscribe().unwrap();
        let x = sub.next().unwrap();
        assert_eq!((x.time(), x.get("cpu")), (7, Some(7.0)));
        // a late E before the D: skipped by subscribe
        let (a, b) = LocalStream::pair().unwrap();
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut d = Stream::Local(a);
        assert!(matches!(c.with_timeout(Some(Duration::from_millis(50))).request(&b"\x01\x00\x00\x00i"[..], resp::INFO), Err(ConnError::Timeout)));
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
            // the subscribe (5 bytes), then the info request (5)
            let mut sent = [0u8; 10];
            std::io::Read::read_exact(&mut d2, &mut sent).unwrap();
            assert_eq!((sent[4], sent[9]), (req::SUBSCRIBE, req::INFO));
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
        // CRT-012 / CRT-014: malformed frame header >= u32::MAX - 3 returns InvalidInput without overflow
        let (a, b) = LocalStream::pair().unwrap();
        let _keep = a;
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        assert!(matches!(c.request(&[0xff, 0xff, 0xff, 0xff, req::INFO], resp::INFO), Err(ConnError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput));
        // a subscribe frame with a second request in it is refused
        let (a, b) = LocalStream::pair().unwrap();
        let _keep = a;
        let mut c = Client::from_conn(Conn::new(Stream::Local(b)));
        let mut f = Vec::new();
        proto::subscribe_frame(&mut f);
        proto::empty_frame(&mut f, req::INFO);
        assert!(matches!(c.request(&f, resp::DIRECTORY), Err(ConnError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput));
    }

    impl Subscription {
        fn info_timeout_for_test(&mut self, t: Duration) -> Result<Vec<u8>, ConnError> {
            let mut b = Vec::new();
            proto::empty_frame(&mut b, req::INFO);
            self.with_timeout(Some(t)).request(&b, resp::INFO)
        }
    }

    /// Per-call timeouts on a subscription.
    #[test]
    fn subscription_per_call_timeout() {
        let (mut s, mut d) = subscribed();
        s.set_timeout(Some(Duration::from_secs(60)));
        assert!(matches!(s.with_timeout(Some(Duration::from_millis(50))).history(1000, 1060, 30, &["cpu"]), Err(ConnError::Timeout)));
        assert_eq!(s.timeout(), Some(Duration::from_secs(60)));
        let mut out = Vec::new();
        let res = proto::QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        proto::history_frame(&mut out, &res, None).unwrap();
        text_answer(&mut out, resp::INFO, b"host=x\n");
        d.write_all(&out).unwrap();
        let mut b = Vec::new();
        proto::empty_frame(&mut b, req::INFO);
        let p = s.with_timeout(Some(Duration::from_secs(5))).request(&b, resp::INFO).unwrap();
        assert_eq!(p, b"host=x\n");
    }

    #[test]
    fn owned_samples_are_send_and_static() {
        fn check<T: Send + Sync + 'static>() {}
        check::<OwnedSample>();
        check::<Client>();
        check::<Subscription>();
    }

    /// Regression (CRT-016): evicted event/malformed counts in Pending are
    /// surfaced by drain_events() and next_event() even when no newer H frame
    /// arrives (and before Closed on EOF).
    #[test]
    fn evicted_pending_events_surface_without_another_event_frame() {
        let (mut s, mut d) = subscribed();
        // Drain the client's subscribe frame so closing `d` yields a clean EOF
        // rather than ECONNRESET on Linux Unix sockets.
        let mut req_buf = [0u8; 5];
        std::io::Read::read_exact(&mut d, &mut req_buf).unwrap();
        s.pend.events_lost = 7;
        s.pend.malformed_lost = 3;
        drop(d);
        let drained = s.drain_events().unwrap();
        assert_eq!(drained.dropped, 7);
        assert_eq!(drained.malformed_dropped, 3);
        assert_eq!(drained.events.len(), 1);
        assert!(matches!(drained.events[0].kind, EventKind::Resync { dropped: 7 }));
        assert!(matches!(s.drain_events(), Err(ConnError::Closed)));

        let (mut s, _d) = subscribed();
        s.pend.events_lost = 4;
        let ev = s.next_event(Some(Duration::from_millis(50))).unwrap();
        assert!(matches!(ev.kind, EventKind::Resync { dropped: 4 }));
    }
}
