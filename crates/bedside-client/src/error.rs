//! The errors of a connection: [`ConnError`], and what it carries when the
//! daemon refused a request ([`ServerError`]) or our credentials
//! ([`AuthError`]).
//!
//! The errors follow the convention of `std` and `thiserror`: an error
//! that wraps another displays only its own text and returns the inner
//! one from [`source`](std::error::Error::source), so a reporter that
//! walks the chain (`anyhow`'s `{:#}`, say) prints each part once. Print
//! the whole chain to show a user why: [`ConnError`]'s own text alone
//! says what failed, not why. [`ServerError`] is a leaf: a
//! [`ConnError::Server`] shows its name inline and has no source.
use crate::auth::KeyError;
use bedside_proto::auth::err as auth_err;
use bedside_proto::err;
use std::fmt;
use std::io;

/// Why a request or a connection failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConnError {
    /// the connection or the system failed (connecting, reading, writing);
    /// displays as "connection to the daemon failed", the error is its
    /// source
    Io(io::Error),
    /// no answer in time: "timed out waiting for the daemon"
    Timeout,
    /// the daemon closed the connection, or the connection was cancelled
    /// ([`CancelHandle`](crate::CancelHandle)): "the daemon closed the
    /// connection"
    Closed,
    /// the child process of
    /// [`Client::over_command`](crate::Client::over_command) ended: the
    /// connection reached its end and the child had exited (within 200 ms
    /// of it). Its status tells why: 127 (Unix shell / ssh) or 9009
    /// (Windows `cmd.exe`) is command not found (bedside not installed on
    /// that host), 255 from ssh is ssh's own failure. A child still running
    /// then is [`ConnError::Closed`].
    Exited(std::process::ExitStatus),
    /// a malformed frame or payload from the daemon
    Corrupt {
        /// what was being decoded: `"frame length"`, `"directory"`,
        /// `"live sample"`, `"history answer"`, `"payload"`
        what: &'static str,
    },
    /// the daemon answered `E`: it refused the request; displays as
    /// "server error: NAME", with no source
    Server(ServerError),
    /// the daemon refused our credentials, or we have none it accepts;
    /// displays as "auth failed", the [`AuthError`] is its source
    Auth(AuthError),
    /// the daemon speaks another protocol version
    /// ([`bedside_proto::VERSION`]): its own, or 0 when it did not say.
    /// Displays which side to upgrade: the daemon's host for an older
    /// daemon, this client for a newer one.
    Version {
        /// the daemon's protocol version
        daemon: u32,
    },
}

impl ConnError {
    /// Why a connection could not be made or used, in the terms a user
    /// acts on ([`Failure`]): bedside not installed on the host, its
    /// daemon not running, the transport failing (ssh, the network), the
    /// credentials, or the protocol. For an error from connecting or from
    /// the first request.
    ///
    /// ```
    /// use bedside_client::{ConnError, error::Failure};
    /// use std::io::{Error, ErrorKind};
    ///
    /// let e = ConnError::Io(Error::from(ErrorKind::ConnectionRefused));
    /// assert_eq!(e.failure(), Failure::NoDaemon);
    /// ```
    pub fn failure(&self) -> Failure {
        use io::ErrorKind as K;
        match self {
            ConnError::Exited(st) => match st.code() {
                Some(127 | 9009) => Failure::NotInstalled,
                Some(255) => Failure::Transport,
                Some(bedside_proto::NO_DAEMON_EXIT) => Failure::NoDaemon,
                _ => Failure::Other,
            },
            ConnError::Server(ServerError::UnknownRequest | ServerError::Corrupt) | ConnError::Corrupt { .. } | ConnError::Version { .. } => Failure::Protocol,
            ConnError::Server(_) => Failure::Other,
            ConnError::Auth(_) => Failure::Auth,
            ConnError::Timeout => Failure::Timeout,
            ConnError::Closed => Failure::Transport,
            // the command (ssh) could not be started here: the way there
            ConnError::Io(e) if e.get_ref().is_some_and(|i| i.is::<SpawnFailed>()) => Failure::Transport,
            ConnError::Io(e) => match e.kind() {
                // the local socket's file is not there, or nothing listens
                // on it or on the TCP port
                K::NotFound | K::ConnectionRefused => Failure::NoDaemon,
                K::TimedOut | K::WouldBlock => Failure::Timeout,
                K::ConnectionReset
                | K::ConnectionAborted
                | K::BrokenPipe
                | K::UnexpectedEof
                | K::NotConnected
                | K::AddrNotAvailable
                | K::HostUnreachable
                | K::NetworkUnreachable
                | K::NetworkDown => Failure::Transport,
                K::PermissionDenied => Failure::Auth,
                K::InvalidData => Failure::Protocol,
                // the name did not resolve: not a kind of its own in std (on
                // Windows, GetAddrInfoW surfaces WinSock codes 11001..=11004)
                _ if (e.raw_os_error().is_none() && e.to_string().contains("lookup")) || (cfg!(windows) && matches!(e.raw_os_error(), Some(11001..=11004))) => {
                    Failure::Transport
                }
                _ => Failure::Other,
            },
        }
    }

    /// Whether the other end hung up: [`ConnError::Closed`], or an I/O
    /// error that says the connection was reset or aborted or its pipe
    /// broke (a peer that closed with our request unread in its socket
    /// resets it, on TCP and on Linux Unix sockets, instead of closing it
    /// cleanly). Such an error stays [`ConnError::Io`], as it was in 0.3.
    pub fn is_closed(&self) -> bool {
        match self {
            ConnError::Closed => true,
            ConnError::Io(e) => matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::BrokenPipe),
            _ => false,
        }
    }

    /// A [`ConnError::Corrupt`] for `what`.
    pub fn corrupt(what: &'static str) -> ConnError {
        ConnError::Corrupt { what }
    }

    /// The error for an `E` frame's text: [`ConnError::Auth`] for the
    /// handshake's names, else [`ConnError::Server`].
    pub fn from_err_frame(payload: &[u8]) -> ConnError {
        let name = err_text(payload);
        match AuthError::from_name(&name) {
            Some(a) => ConnError::Auth(a),
            None => ConnError::Server(ServerError::from_name(&name)),
        }
    }
}

/// The most characters of an error text this crate does not know that it
/// hands on.
const MAX_ERR_TEXT: usize = 200;

/// `s` as a message may show it: at most [`MAX_ERR_TEXT`] characters, and
/// no control characters (a terminal would act on them) or marks that turn
/// the direction of the text round. A peer's error text can come before
/// either side has proved who it is.
fn clean(s: &str) -> String {
    let odd = |c: char| c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    s.chars().take(MAX_ERR_TEXT).map(|c| if odd(c) { ' ' } else { c }).collect()
}

/// An `E` frame's text, cleaned (the payload may be megabytes: only its
/// start is looked at).
pub(crate) fn err_text(payload: &[u8]) -> String {
    clean(&String::from_utf8_lossy(&payload[..payload.len().min(4 * MAX_ERR_TEXT)]))
}

impl fmt::Display for ConnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnError::Io(_) => f.write_str("connection to the daemon failed"),
            ConnError::Timeout => f.write_str("timed out waiting for the daemon"),
            ConnError::Closed => f.write_str("the daemon closed the connection"),
            ConnError::Exited(st) => write!(f, "the connection command ended ({st})"),
            ConnError::Corrupt { what } => write!(f, "Corrupt ({what})"),
            ConnError::Server(ServerError::Full) => f.write_str("daemon is full"),
            ConnError::Server(s) => write!(f, "server error: {s}"),
            ConnError::Auth(_) => f.write_str("auth failed"),
            ConnError::Version { daemon } if *daemon < bedside_proto::VERSION => write!(
                f,
                "the daemon speaks bedside protocol {daemon}, older than this client's {}: upgrade bedside on the daemon's host",
                bedside_proto::VERSION
            ),
            ConnError::Version { daemon } if *daemon > bedside_proto::VERSION => {
                write!(f, "the daemon speaks bedside protocol {daemon}, newer than this client's {}: upgrade bedside here", bedside_proto::VERSION)
            }
            ConnError::Version { daemon } => {
                write!(f, "protocol version {daemon} handshake rejected by the daemon")
            }
        }
    }
}

impl std::error::Error for ConnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConnError::Io(e) => Some(e),
            ConnError::Auth(a) => Some(a),
            _ => None,
        }
    }
}

impl From<io::Error> for ConnError {
    fn from(e: io::Error) -> Self {
        ConnError::Io(e)
    }
}

/// A payload that did not decode, with no more context than that.
impl From<bedside_proto::codec::Corrupt> for ConnError {
    fn from(_: bedside_proto::codec::Corrupt) -> Self {
        ConnError::Corrupt { what: "payload" }
    }
}

impl From<ServerError> for ConnError {
    fn from(e: ServerError) -> Self {
        ConnError::Server(e)
    }
}

impl From<AuthError> for ConnError {
    fn from(e: AuthError) -> Self {
        ConnError::Auth(e)
    }
}

impl From<ConnError> for io::Error {
    fn from(e: ConnError) -> Self {
        let kind = match &e {
            ConnError::Timeout => io::ErrorKind::TimedOut,
            ConnError::Closed | ConnError::Exited(_) => io::ErrorKind::UnexpectedEof,
            ConnError::Corrupt { .. } | ConnError::Version { .. } => io::ErrorKind::InvalidData,
            ConnError::Auth(_) => io::ErrorKind::PermissionDenied,
            ConnError::Io(_) | ConnError::Server(_) => io::ErrorKind::Other,
        };
        match e {
            ConnError::Io(e) => e,
            other => io::Error::new(kind, other),
        }
    }
}

/// A command of [`Client::over_command`](crate::Client::over_command)
/// that could not be started (ssh not installed here, say): the system's
/// error, of the same kind and text, marked so that
/// [`ConnError::failure`] does not take a missing program for a missing
/// daemon socket.
#[derive(Debug)]
struct SpawnFailed(io::Error);

impl fmt::Display for SpawnFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for SpawnFailed {}

/// The error for a command that could not be started.
pub(crate) fn spawn_failed(e: io::Error) -> ConnError {
    ConnError::Io(io::Error::new(e.kind(), SpawnFailed(e)))
}

/// What kind of failure a [`ConnError`] is, for telling a user what to do
/// ([`ConnError::failure`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Failure {
    /// bedside is not installed on the host, or not on the `PATH` the
    /// command runs with: a command of [`Client::over_command`] exited
    /// with 127 (Unix shell / ssh) or 9009 (Windows `cmd.exe`: command
    /// not found)
    ///
    /// [`Client::over_command`]: crate::Client::over_command
    NotInstalled,
    /// no daemon runs there: the local socket is missing or refuses, the
    /// TCP port refuses, or `bedside connect --stdio` exited with
    /// [`bedside_proto::NO_DAEMON_EXIT`]
    NoDaemon,
    /// the way there failed: ssh itself (exit 255), the network, a name
    /// that did not resolve, a connection reset or closed
    Transport,
    /// no answer in time
    Timeout,
    /// the daemon refused our credentials, or we have none it accepts; or
    /// the system refused access (a socket of another user)
    Auth,
    /// the other end does not speak this protocol: another version
    /// ([`ConnError::Version`]), a malformed answer, or a request it does
    /// not know
    Protocol,
    /// anything else (the error itself says what)
    Other,
}

/// What a daemon's `E` frame said (docs/PROTOCOL.md, "Error names"; the
/// names are [`bedside_proto::err`]). It displays as the name.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServerError {
    /// `BadRange`: a history range with `end <= start`, absurd times, or
    /// over [`MAX_BUCKETS`](bedside_proto::MAX_BUCKETS) buckets
    BadRange,
    /// `TooLarge`: the answer (or the request) would not fit in a frame
    TooLarge,
    /// `Corrupt`: the daemon could not decode the request
    Corrupt,
    /// `UnknownRequest`: the daemon does not know the request type
    UnknownRequest,
    /// `LocalOnly`: the request is served on the local socket only
    LocalOnly,
    /// `ReloadFailed`: the daemon could not apply its config file
    ReloadFailed,
    /// `Sys`: the daemon's system failed it
    Sys,
    /// `SaveFailed`: the daemon could not write its config file (`u`);
    /// nothing changed
    SaveFailed,
    /// `Full`: no client slot available at hello
    Full,
    /// a name not listed above: at most 200 characters of it, without
    /// control characters
    Other(String),
}

impl ServerError {
    /// The variant for an error name.
    pub fn from_name(name: &str) -> ServerError {
        match name {
            err::BAD_RANGE => ServerError::BadRange,
            err::TOO_LARGE => ServerError::TooLarge,
            err::CORRUPT => ServerError::Corrupt,
            err::UNKNOWN_REQUEST => ServerError::UnknownRequest,
            err::LOCAL_ONLY => ServerError::LocalOnly,
            err::RELOAD_FAILED => ServerError::ReloadFailed,
            err::SYS => ServerError::Sys,
            err::FULL => ServerError::Full,
            err::SAVE_FAILED => ServerError::SaveFailed,
            other => ServerError::Other(clean(other)),
        }
    }

    /// The name as the daemon sends it.
    pub fn name(&self) -> &str {
        match self {
            ServerError::BadRange => err::BAD_RANGE,
            ServerError::TooLarge => err::TOO_LARGE,
            ServerError::Corrupt => err::CORRUPT,
            ServerError::UnknownRequest => err::UNKNOWN_REQUEST,
            ServerError::LocalOnly => err::LOCAL_ONLY,
            ServerError::ReloadFailed => err::RELOAD_FAILED,
            ServerError::Sys => err::SYS,
            ServerError::Full => err::FULL,
            ServerError::SaveFailed => err::SAVE_FAILED,
            ServerError::Other(s) => s,
        }
    }
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for ServerError {}

impl From<bedside_proto::QueryError> for ServerError {
    /// The error a daemon would answer the query with.
    fn from(e: bedside_proto::QueryError) -> ServerError {
        ServerError::from_name(e.name())
    }
}

/// Why authentication failed. It displays as a message for the user;
/// [`AuthError::Key`] says the token could not be used, and the
/// [`KeyError`], its source, says why.
#[derive(Debug)]
#[non_exhaustive]
pub enum AuthError {
    /// `AuthFailed`: unknown name, wrong or revoked secret
    Rejected,
    /// `RateLimited`: too many failed attempts from this address. It says
    /// nothing about the token: the same one may be taken later, so a
    /// client that reconnects by itself may go on, after a longer pause.
    RateLimited,
    /// `AuthRequired`: a request before authenticating on a daemon that
    /// requires a token
    Required,
    /// the daemon requires a token and none was given for it
    NoToken,
    /// `AuthState`: a handshake message out of order
    State,
    /// `AuthCorrupt`: the daemon could not decode our response
    Corrupt,
    /// the daemon's challenge did not decode
    BadChallenge,
    /// the daemon wants a token and this build cannot compute one (no
    /// `remote` feature)
    NoRemote,
    /// the token could not be read
    Key(KeyError),
    /// another error during the handshake: its name, at most 200
    /// characters of it, without control characters
    Other(String),
    /// a token was given for this host, and the daemon asks for none
    /// (`[api] auth = "off"`): the client does not go on in the clear, as
    /// whoever answered in the daemon's place could read the session
    NotEncrypted,
    /// the daemon's half of the encrypted handshake did not verify: it does
    /// not hold the token's secret (not the host it claims to be), or the
    /// connection was tampered with
    ServerProof,
}

impl AuthError {
    /// The variant for one of the handshake's error names
    /// ([`bedside_proto::auth::err`]); None for other names.
    pub fn from_name(name: &str) -> Option<AuthError> {
        Some(match name {
            auth_err::FAILED => AuthError::Rejected,
            auth_err::RATE => AuthError::RateLimited,
            auth_err::REQUIRED => AuthError::Required,
            auth_err::STATE => AuthError::State,
            auth_err::CORRUPT => AuthError::Corrupt,
            _ => return None,
        })
    }

    /// The variant for an `E` frame during the handshake: any name is an
    /// authentication failure there.
    pub(crate) fn from_handshake(name: &str) -> AuthError {
        AuthError::from_name(name).unwrap_or_else(|| AuthError::Other(clean(name)))
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthError::Rejected => f.write_str("token rejected (unknown name, wrong or revoked secret)"),
            AuthError::RateLimited => f.write_str("too many failed attempts from this address; retry in a few minutes"),
            AuthError::Required => f.write_str("the daemon requires a token"),
            AuthError::NoToken => f.write_str("the daemon requires a token: set token = \"file:…\" for this host"),
            AuthError::State => f.write_str(auth_err::STATE),
            AuthError::Corrupt => f.write_str(auth_err::CORRUPT),
            AuthError::BadChallenge => f.write_str("malformed challenge from the daemon"),
            AuthError::NoRemote => f.write_str(crate::NO_NET),
            AuthError::Key(_) => f.write_str("cannot use the token"),
            AuthError::Other(s) => f.write_str(s),
            AuthError::NotEncrypted => f.write_str("a token is set for this host, but the daemon asks for none ([api] auth = \"off\"): not connecting in the clear; remove the token, or turn auth on there"),
            AuthError::ServerProof => f.write_str("the daemon did not prove it holds the token's secret: not the host it claims to be, or the connection was tampered with"),
        }
    }
}

impl std::error::Error for AuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AuthError::Key(k) => Some(k),
            _ => None,
        }
    }
}

impl From<KeyError> for AuthError {
    fn from(e: KeyError) -> Self {
        AuthError::Key(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn names_round_trip_and_display() {
        for n in ["BadRange", "TooLarge", "Corrupt", "UnknownRequest", "LocalOnly", "ReloadFailed", "Sys", "SaveFailed", "Whatever"] {
            assert_eq!(ServerError::from_name(n).name(), n);
            assert_eq!(ConnError::Server(ServerError::from_name(n)).to_string(), format!("server error: {n}"));
        }
        assert_eq!(ServerError::from_name("LocalOnly"), ServerError::LocalOnly);
        assert_eq!(ServerError::from_name("Nope"), ServerError::Other("Nope".into()));
        assert!(matches!(ConnError::from_err_frame(b"AuthFailed"), ConnError::Auth(AuthError::Rejected)));
        assert!(matches!(ConnError::from_err_frame(b"RateLimited"), ConnError::Auth(AuthError::RateLimited)));
        assert!(matches!(ConnError::from_err_frame(b"BadRange"), ConnError::Server(ServerError::BadRange)));
        assert_eq!(ConnError::Auth(AuthError::Rejected).to_string(), "auth failed");
        assert_eq!(chain(&ConnError::Auth(AuthError::Rejected)), "auth failed: token rejected (unknown name, wrong or revoked secret)");
        assert_eq!(ConnError::corrupt("live sample").to_string(), "Corrupt (live sample)");
    }

    /// What a peer sends as an error does not reach the terminal as it is,
    /// nor whole.
    #[test]
    fn peer_error_texts_are_bounded_and_cleaned() {
        let mut raw = "\x1b]0;x\x07é:\\Users\\a\r\n\u{9b}\u{202e}".as_bytes().to_vec();
        raw.extend(std::iter::repeat_n("é".as_bytes(), 1 << 20).flatten());
        let ok = |s: &str| s.chars().count() <= 200 && !s.chars().any(|c| c.is_control() || c == '\u{202e}') && s.contains("é:\\Users\\a");
        let ConnError::Server(ServerError::Other(s)) = ConnError::from_err_frame(&raw) else { panic!() };
        assert!(ok(&s), "{s:?}");
        let mut hs = crate::auth::Handshake::with_key(None);
        let Err(ConnError::Auth(AuthError::Other(s))) = hs.on_frame(bedside_proto::resp::ERR, &raw, &mut Vec::new()) else { panic!() };
        assert!(ok(&s), "{s:?}");
        let ServerError::Other(s) = ServerError::from_name("a\tb") else { panic!() };
        assert_eq!(s, "a b");
        assert!(matches!(ConnError::from_err_frame(b"\xff\xfe"), ConnError::Server(ServerError::Other(s)) if s == "\u{fffd}\u{fffd}"));
    }

    #[cfg(unix)]
    #[test]
    fn failures_classify() {
        use std::os::unix::process::ExitStatusExt;
        let exit = |c: i32| ConnError::Exited(std::process::ExitStatus::from_raw(c << 8));
        assert_eq!(exit(127).failure(), Failure::NotInstalled);
        assert_eq!(exit(255).failure(), Failure::Transport);
        assert_eq!(exit(69).failure(), Failure::NoDaemon);
        assert_eq!(exit(1).failure(), Failure::Other);
        let io = |k| ConnError::Io(io::Error::from(k));
        assert_eq!(io(io::ErrorKind::NotFound).failure(), Failure::NoDaemon);
        let spawn = spawn_failed(io::Error::from(io::ErrorKind::NotFound));
        assert!(matches!(&spawn, ConnError::Io(e) if e.kind() == io::ErrorKind::NotFound));
        assert_eq!(spawn.failure(), Failure::Transport);
        assert_eq!(io(io::ErrorKind::ConnectionReset).failure(), Failure::Transport);
        assert_eq!(io(io::ErrorKind::TimedOut).failure(), Failure::Timeout);
        assert_eq!(ConnError::from_err_frame(b"AuthFailed").failure(), Failure::Auth);
        assert_eq!(ConnError::from_err_frame(b"UnknownRequest").failure(), Failure::Protocol);
        assert_eq!(ConnError::corrupt("x").failure(), Failure::Protocol);
        assert_eq!(ConnError::Timeout.failure(), Failure::Timeout);
        assert!(ConnError::Closed.is_closed() && io(io::ErrorKind::ConnectionReset).is_closed() && !ConnError::Timeout.is_closed());
        // Version Display must distinguish older, equal, and newer daemon versions
        assert!(ConnError::Version { daemon: bedside_proto::VERSION - 1 }.to_string().contains("older"));
        assert!(ConnError::Version { daemon: bedside_proto::VERSION + 1 }.to_string().contains("newer"));
        let same = ConnError::Version { daemon: bedside_proto::VERSION }.to_string();
        assert!(!same.contains("newer") && !same.contains("older"), "{same}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_dns_errors_classify_as_transport() {
        for code in [11001, 11002, 11003, 11004] {
            assert_eq!(ConnError::Io(io::Error::from_raw_os_error(code)).failure(), Failure::Transport, "code={code}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_cmd_not_found_exit_classifies() {
        use std::os::windows::process::ExitStatusExt;
        let exit = |c: u32| ConnError::Exited(std::process::ExitStatus::from_raw(c));
        assert_eq!(exit(127).failure(), Failure::NotInstalled);
        assert_eq!(exit(9009).failure(), Failure::NotInstalled);
        assert_eq!(exit(69).failure(), Failure::NoDaemon);
        assert_eq!(exit(255).failure(), Failure::Transport);
    }

    /// Each link of the chain, joined as `anyhow`'s `{:#}` would.
    fn chain(e: &(dyn Error + 'static)) -> String {
        let mut s = e.to_string();
        let mut cur = e.source();
        while let Some(c) = cur {
            s = format!("{s}: {c}");
            cur = c.source();
        }
        s
    }

    #[test]
    fn sources_and_io_conversion() {
        let e = ConnError::from(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"));
        assert_eq!(e.source().unwrap().to_string(), "refused");
        assert_eq!(chain(&e), "connection to the daemon failed: refused");
        assert!(ConnError::Timeout.source().is_none());
        let io: io::Error = ConnError::Timeout.into();
        assert_eq!((io.kind(), io.to_string()), (io::ErrorKind::TimedOut, "timed out waiting for the daemon".to_string()));
        assert_eq!(ConnError::Closed.to_string(), "the daemon closed the connection");
        let io: io::Error = ConnError::Auth(AuthError::Rejected).into();
        assert_eq!(io.kind(), io::ErrorKind::PermissionDenied);
        let k = ConnError::Auth(AuthError::Key(KeyError::EnvNotSet("X".into())));
        assert_eq!(k.source().unwrap().to_string(), "cannot use the token");
        assert_eq!(chain(&k), "auth failed: cannot use the token: $X is not set");
    }

    /// No error repeats its source's text: each link of every chain adds
    /// something of its own.
    #[test]
    fn no_link_repeats_its_source() {
        let io = || io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let key_io = || KeyError::Io { path: "/k".into(), source: io() };
        let all: Vec<Box<dyn Error>> = vec![
            Box::new(ConnError::Io(io())),
            Box::new(ConnError::Timeout),
            Box::new(ConnError::Closed),
            Box::new(ConnError::corrupt("payload")),
            Box::new(ConnError::Server(ServerError::BadRange)),
            Box::new(ConnError::Auth(AuthError::Rejected)),
            Box::new(ConnError::Auth(AuthError::Key(key_io()))),
            Box::new(AuthError::Key(key_io())),
            Box::new(key_io()),
        ];
        for e in &all {
            let mut cur: &dyn Error = e.as_ref();
            while let Some(src) = cur.source() {
                let (outer, inner) = (cur.to_string(), src.to_string());
                assert!(!outer.contains(&inner), "{outer:?} repeats its source {inner:?}");
                cur = src;
            }
        }
        assert_eq!(chain(&ConnError::Auth(AuthError::Key(key_io()))), "auth failed: cannot use the token: cannot read /k: denied");
    }
}
