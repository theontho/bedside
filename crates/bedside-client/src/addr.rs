//! Where a daemon listens: [`Addr`].
use bedside_proto::{PORT_DEFAULT, split_host_port};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

/// A daemon's address: its local socket or pipe, or a TCP listener.
///
/// Parsed from text ([`FromStr`]) as bedside's `--host`, `[hosts]` and
/// `--socket` take it:
///
/// - `unix:PATH`: the local socket at PATH, whatever PATH looks like
/// - `/path`, `./path`, `../path` (anything starting with `/` or `.`): the
///   local socket; on Windows also `\\.\pipe\NAME`, `C:\path` and `C:/path`
/// - anything else, `host[:port]`: TCP, port 7777 unless given
///   ([`PORT_DEFAULT`]); IPv6 in brackets (`[::1]:7777`), or bare without
///   a port. A port that is not a number is ignored (the default is used).
///
/// ```
/// use bedside_client::Addr;
///
/// assert_eq!("nas".parse::<Addr>().unwrap(), Addr::Tcp("nas".into(), 7777));
/// assert_eq!("[::1]:9000".parse::<Addr>().unwrap(), Addr::Tcp("::1".into(), 9000));
/// assert_eq!("unix:bedside.sock".parse::<Addr>().unwrap(), Addr::Local("bedside.sock".into()));
/// # #[cfg(unix)]
/// assert_eq!("/run/user/1000/bedside.sock".parse::<Addr>().unwrap(), Addr::Local("/run/user/1000/bedside.sock".into()));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Addr {
    /// the daemon's local socket (Unix) or named pipe (Windows): no token
    /// needed
    Local(PathBuf),
    /// a TCP listener, `(host, port)`: the daemon may require a token
    /// ([`crate::auth`]); needs the `remote` feature
    Tcp(String, u16),
}

/// An address that does not parse: the empty string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddrError;

impl fmt::Display for AddrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("empty address")
    }
}

impl std::error::Error for AddrError {}

/// True when `addr` names a local socket path rather than `host[:port]`:
/// absolute or ./relative, and on Windows a pipe, drive or UNC path too.
pub fn is_socket_path(addr: &str) -> bool {
    let b = addr.as_bytes();
    addr.starts_with('/')
        || addr.starts_with('.')
        || (cfg!(windows) && (addr.starts_with('\\') || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))))
}

impl Addr {
    /// The local socket or pipe at `path`.
    pub fn local(path: impl Into<PathBuf>) -> Addr {
        Addr::Local(path.into())
    }

    /// TCP `host:port`.
    pub fn tcp(host: impl Into<String>, port: u16) -> Addr {
        Addr::Tcp(host.into(), port)
    }

    /// Whether it is the local socket or pipe.
    pub fn is_local(&self) -> bool {
        matches!(self, Addr::Local(_))
    }
}

impl FromStr for Addr {
    type Err = AddrError;
    fn from_str(s: &str) -> Result<Addr, AddrError> {
        if s.is_empty() {
            return Err(AddrError);
        }
        if let Some(p) = s.strip_prefix("unix:") {
            return Ok(Addr::Local(PathBuf::from(p)));
        }
        if is_socket_path(s) {
            return Ok(Addr::Local(PathBuf::from(s)));
        }
        let (host, port) = split_host_port(s, PORT_DEFAULT);
        Ok(Addr::Tcp(host, port))
    }
}

/// As it parses back: a local path that would not read as one gets
/// `unix:`; a host that would not read as one (IPv6, `unix`, one that
/// looks like a path) gets brackets.
impl fmt::Display for Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Addr::Local(p) => {
                let s = p.to_string_lossy();
                if is_socket_path(&s) { f.write_str(&s) } else { write!(f, "unix:{s}") }
            }
            Addr::Tcp(h, port) if h.contains(':') || h == "unix" || is_socket_path(h) => write!(f, "[{h}]:{port}"),
            Addr::Tcp(h, port) => write!(f, "{h}:{port}"),
        }
    }
}

impl From<PathBuf> for Addr {
    fn from(p: PathBuf) -> Addr {
        Addr::Local(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_as_before_and_round_trips() {
        let p = |s: &str| s.parse::<Addr>().unwrap();
        assert_eq!(p("nas"), Addr::Tcp("nas".into(), 7777));
        assert_eq!(p("nas:9000"), Addr::Tcp("nas".into(), 9000));
        assert_eq!(p("nas:x"), Addr::Tcp("nas".into(), 7777));
        assert_eq!(p("100.64.0.2:7778"), Addr::Tcp("100.64.0.2".into(), 7778));
        assert_eq!(p("[::1]:9000"), Addr::Tcp("::1".into(), 9000));
        assert_eq!(p("::1"), Addr::Tcp("::1".into(), 7777));
        assert_eq!(p("/tmp/s"), Addr::Local("/tmp/s".into()));
        assert_eq!(p("./s"), Addr::Local("./s".into()));
        assert_eq!(p("unix:s"), Addr::Local("s".into()));
        assert_eq!("".parse::<Addr>(), Err(AddrError));
        for s in ["nas:7777", "[::1]:9000", "/tmp/s", "./s", "unix:s", "10.0.0.1:1", "unix", "[.x]:1"] {
            assert_eq!(p(&p(s).to_string()), p(s), "{s}");
        }
        assert_eq!(p("unix"), Addr::Tcp("unix".into(), 7777));
        assert_eq!(p("unix").to_string(), "[unix]:7777");
        assert_eq!(p("unix:s").to_string(), "unix:s");
        assert_eq!(p("::1").to_string(), "[::1]:7777");
    }
}
