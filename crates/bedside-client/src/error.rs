//! The errors of a connection: [`ConnError`], and what it carries when the
//! daemon refused a request ([`ServerError`]) or our credentials
//! ([`AuthError`]).
use crate::auth::KeyError;
use bedside_proto::auth::err as auth_err;
use bedside_proto::err;
use std::fmt;
use std::io;

/// Why a request or a connection failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConnError {
    /// the connection or the system failed (connecting, reading, writing)
    Io(io::Error),
    /// no answer in time
    Timeout,
    /// the daemon closed the connection (or the child process of
    /// [`Client::over_command`](crate::Client::over_command) ended)
    Closed,
    /// a malformed frame or payload from the daemon
    Corrupt {
        /// what was being decoded: `"frame length"`, `"directory"`,
        /// `"live sample"`, `"history answer"`, `"payload"`
        what: &'static str,
    },
    /// the daemon answered `E`: it refused the request
    Server(ServerError),
    /// the daemon refused our credentials, or we have none it accepts
    Auth(AuthError),
}

impl ConnError {
    /// A [`ConnError::Corrupt`] for `what`.
    pub fn corrupt(what: &'static str) -> ConnError {
        ConnError::Corrupt { what }
    }

    /// The error for an `E` frame's text: [`ConnError::Auth`] for the
    /// handshake's names, else [`ConnError::Server`].
    pub fn from_err_frame(payload: &[u8]) -> ConnError {
        let name = String::from_utf8_lossy(payload);
        match AuthError::from_name(&name) {
            Some(a) => ConnError::Auth(a),
            None => ConnError::Server(ServerError::from_name(&name)),
        }
    }
}

impl fmt::Display for ConnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnError::Io(e) => write!(f, "{e}"),
            ConnError::Timeout => f.write_str("Timeout"),
            ConnError::Closed => f.write_str("Closed"),
            ConnError::Corrupt { what } => write!(f, "Corrupt ({what})"),
            ConnError::Server(s) => write!(f, "server error: {s}"),
            ConnError::Auth(s) => write!(f, "auth failed: {s}"),
        }
    }
}

impl std::error::Error for ConnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConnError::Io(e) => Some(e),
            ConnError::Auth(a) => std::error::Error::source(a),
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
            ConnError::Closed => io::ErrorKind::UnexpectedEof,
            ConnError::Corrupt { .. } => io::ErrorKind::InvalidData,
            ConnError::Auth(_) => io::ErrorKind::PermissionDenied,
            ConnError::Io(_) | ConnError::Server(_) => io::ErrorKind::Other,
        };
        match e {
            ConnError::Io(e) => e,
            other => io::Error::new(kind, other),
        }
    }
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
    /// `NoJobs`: job tracking is off on that host
    NoJobs,
    /// `NoAgents`: coding-agent tracking is off on that host
    NoAgents,
    /// `LocalOnly`: the request is served on the local socket only
    LocalOnly,
    /// `ReloadFailed`: the daemon could not apply its config file
    ReloadFailed,
    /// `Sys`: the daemon's system failed it
    Sys,
    /// a name not listed above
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
            err::NO_JOBS => ServerError::NoJobs,
            err::NO_AGENTS => ServerError::NoAgents,
            err::LOCAL_ONLY => ServerError::LocalOnly,
            err::RELOAD_FAILED => ServerError::ReloadFailed,
            err::SYS => ServerError::Sys,
            other => ServerError::Other(other.to_string()),
        }
    }

    /// The name as the daemon sends it.
    pub fn name(&self) -> &str {
        match self {
            ServerError::BadRange => err::BAD_RANGE,
            ServerError::TooLarge => err::TOO_LARGE,
            ServerError::Corrupt => err::CORRUPT,
            ServerError::UnknownRequest => err::UNKNOWN_REQUEST,
            ServerError::NoJobs => err::NO_JOBS,
            ServerError::NoAgents => err::NO_AGENTS,
            ServerError::LocalOnly => err::LOCAL_ONLY,
            ServerError::ReloadFailed => err::RELOAD_FAILED,
            ServerError::Sys => err::SYS,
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

/// Why authentication failed. It displays as a message for the user.
#[derive(Debug)]
#[non_exhaustive]
pub enum AuthError {
    /// `AuthFailed`: unknown name, wrong or revoked secret
    Rejected,
    /// `RateLimited`: too many failed attempts from this address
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
    /// another error during the handshake (its name)
    Other(String),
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
        AuthError::from_name(name).unwrap_or_else(|| AuthError::Other(name.to_string()))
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
            AuthError::Key(k) => write!(f, "{k}"),
            AuthError::Other(s) => f.write_str(s),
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
        for n in ["BadRange", "TooLarge", "Corrupt", "UnknownRequest", "NoJobs", "NoAgents", "LocalOnly", "ReloadFailed", "Sys", "Whatever"] {
            assert_eq!(ServerError::from_name(n).name(), n);
            assert_eq!(ConnError::Server(ServerError::from_name(n)).to_string(), format!("server error: {n}"));
        }
        assert_eq!(ServerError::from_name("NoAgents"), ServerError::NoAgents);
        assert_eq!(ServerError::from_name("Nope"), ServerError::Other("Nope".into()));
        assert!(matches!(ConnError::from_err_frame(b"AuthFailed"), ConnError::Auth(AuthError::Rejected)));
        assert!(matches!(ConnError::from_err_frame(b"RateLimited"), ConnError::Auth(AuthError::RateLimited)));
        assert!(matches!(ConnError::from_err_frame(b"BadRange"), ConnError::Server(ServerError::BadRange)));
        assert_eq!(ConnError::Auth(AuthError::Rejected).to_string(), "auth failed: token rejected (unknown name, wrong or revoked secret)");
        assert_eq!(ConnError::corrupt("live sample").to_string(), "Corrupt (live sample)");
    }

    #[test]
    fn sources_and_io_conversion() {
        let e = ConnError::from(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"));
        assert_eq!(e.source().unwrap().to_string(), "refused");
        assert!(ConnError::Timeout.source().is_none());
        let io: io::Error = ConnError::Timeout.into();
        assert_eq!((io.kind(), io.to_string()), (io::ErrorKind::TimedOut, "Timeout".to_string()));
        let io: io::Error = ConnError::Auth(AuthError::Rejected).into();
        assert_eq!(io.kind(), io::ErrorKind::PermissionDenied);
        let k = ConnError::Auth(AuthError::Key(KeyError::EnvNotSet("X".into())));
        assert_eq!(k.source().unwrap().to_string(), "$X is not set");
    }
}
