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

    /// Where this user's daemon listens, found as `bedside connect
    /// --stdio` and the other bedside commands find it without
    /// `--config`, `--socket` or `--data`: `socket` under `[api]` in
    /// bedside's config file (`$XDG_CONFIG_HOME/bedside/config.toml`, on
    /// Windows `%APPDATA%\bedside\config.toml`, else
    /// `~/.config/bedside/config.toml`); else on Windows the user's named
    /// pipe (`transport::default_name()`); else
    /// `$XDG_RUNTIME_DIR/bedside.sock`; else `sock` in the data directory
    /// (`data_dir` in the config file, else `$XDG_STATE_HOME/bedside`,
    /// else `~/.local/state/bedside`). A config file that cannot be read
    /// counts as empty.
    pub fn default_local() -> Addr {
        let text = std::fs::read(config_path()).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        default_local_from(&text)
    }
}

/// bedside's config file, where its commands look without `--config`.
fn config_path() -> PathBuf {
    use crate::auth::{getenv, home};
    let dir = if let Some(x) = getenv("XDG_CONFIG_HOME") {
        format!("{x}/bedside")
    } else if cfg!(windows)
        && let Some(a) = getenv("APPDATA")
    {
        format!("{a}\\bedside")
    } else {
        format!("{}/.config/bedside", home())
    };
    PathBuf::from(format!("{dir}/config.toml"))
}

/// [`Addr::default_local`] for a config file's text.
fn default_local_from(config: &str) -> Addr {
    default_local_with(config, &crate::auth::home(), crate::auth::getenv)
}

fn default_local_with(config: &str, home: &str, env: impl Fn(&str) -> Option<String>) -> Addr {
    let expand = |p: &str| match p.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None => p.to_string(),
    };
    let (mut socket, mut data_dir) = (None, None);
    let mut section = String::new();
    for raw in config.split('\n') {
        let line = strip_comment(raw).trim_matches(|c| c == ' ' || c == '\t' || c == '\r');
        if line.starts_with('[') {
            section = line.trim_matches(|c| c == ' ' || c == '[' || c == ']').to_string();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (unquote(k.trim_matches(|c| c == ' ' || c == '\t')), unquote(v.trim_matches(|c| c == ' ' || c == '\t')));
        match (section.as_str(), k.as_ref()) {
            ("api", "socket") => socket = Some(expand(&v)),
            // only the current keys: a config with `dir` or `[power]`
            // (removed) does not start a daemon, so it names no socket
            ("", "data_dir") => data_dir = Some(expand(&v)),
            _ => {}
        }
    }
    if let Some(s) = socket.filter(|s| !s.is_empty()) {
        // as `connect --stdio` takes it: `unix:` is only a marker
        return Addr::Local(PathBuf::from(s.strip_prefix("unix:").unwrap_or(&s)));
    }
    #[cfg(windows)]
    {
        let _ = (data_dir, &env);
        Addr::Local(PathBuf::from(crate::transport::default_name()))
    }
    #[cfg(unix)]
    {
        let env = |k| env(k).filter(|s| !s.is_empty());
        if let Some(x) = env("XDG_RUNTIME_DIR") {
            return Addr::Local(PathBuf::from(format!("{x}/bedside.sock")));
        }
        let data = data_dir.filter(|d| !d.is_empty()).unwrap_or_else(|| match env("XDG_STATE_HOME") {
            Some(x) => format!("{x}/bedside"),
            None => format!("{home}/.local/state/bedside"),
        });
        Addr::Local(PathBuf::from(data).join("sock"))
    }
}

/// `v` without the quotes around it, unescaping `\\` and `\"` inside basic
/// double-quoted strings (matching the daemon's `config.toml` parser).
fn unquote(v: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let b = v.as_bytes();
    if b.len() < 2 || b[b.len() - 1] != b[0] {
        return Cow::Borrowed(v);
    }
    let inner = &v[1..v.len() - 1];
    match b[0] {
        b'\'' => Cow::Borrowed(inner),
        b'"' if !inner.contains('\\') => Cow::Borrowed(inner),
        b'"' => {
            let mut out = String::with_capacity(inner.len());
            let mut it = inner.chars();
            while let Some(c) = it.next() {
                if c != '\\' {
                    out.push(c);
                    continue;
                }
                match it.next() {
                    Some(e @ ('\\' | '"')) => out.push(e),
                    // anything else is kept as written: "C:\Users\me\sock"
                    Some(e) => {
                        out.push('\\');
                        out.push(e);
                    }
                    None => out.push('\\'),
                }
            }
            Cow::Owned(out)
        }
        _ => Cow::Borrowed(v),
    }
}

/// `line` up to a `#` outside quotes (respecting backslash escapes inside
/// double-quoted basic strings).
fn strip_comment(line: &str) -> &str {
    let (mut q, mut esc) = (0u8, false);
    for (i, ch) in line.bytes().enumerate() {
        if q == b'"' && esc {
            esc = false;
        } else if q == b'"' && ch == b'\\' {
            esc = true;
        } else if q != 0 {
            if ch == q {
                q = 0;
            }
        } else if ch == b'"' || ch == b'\'' {
            q = ch;
        } else if ch == b'#' {
            return &line[..i];
        }
    }
    line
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
        // TOML basic-string escapes and comments in default_local_from
        assert_eq!(default_local_from("[api]\nsocket = \"\\\\\\\\.\\\\pipe\\\\custom\" # win pipe\n"), Addr::Local(PathBuf::from(r"\\.\pipe\custom")));
        assert_eq!(default_local_from("[api]\nsocket = '\\\\.\\pipe\\custom'\n"), Addr::Local(PathBuf::from(r"\\.\pipe\custom")));
        assert_eq!(default_local_from("[api]\nsocket = \"/tmp/a\\\"#b.sock\" # real comment\n"), Addr::Local(PathBuf::from("/tmp/a\"#b.sock")));
        for s in ["nas:7777", "[::1]:9000", "/tmp/s", "./s", "unix:s", "10.0.0.1:1", "unix", "[.x]:1"] {
            assert_eq!(p(&p(s).to_string()), p(s), "{s}");
        }
        assert_eq!(p("unix"), Addr::Tcp("unix".into(), 7777));
        assert_eq!(p("unix").to_string(), "[unix]:7777");
        assert_eq!(p("unix:s").to_string(), "unix:s");
        assert_eq!(p("::1").to_string(), "[::1]:7777");
    }

    #[test]
    fn default_local_reads_the_config() {
        let no_env = |_: &str| None;
        let with_runtime = |k: &str| match k {
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".into()),
            "XDG_STATE_HOME" => Some("/st".into()),
            _ => None,
        };
        let with_state = |k: &str| (k == "XDG_STATE_HOME").then(|| "/st".into());
        let empty_env = |_: &str| Some(String::new());

        // [api] socket takes precedence over XDG_RUNTIME_DIR and expands ~/
        assert_eq!(default_local_with("# c\n[api]\nsocket = \"~/b.sock\" # here\n", "/home/u", with_runtime), Addr::Local("/home/u/b.sock".into()));
        assert_eq!(default_local_with("[api]\nsocket = 'unix:/x/s'\n", "/home/u", with_runtime), Addr::Local("/x/s".into()));

        #[cfg(unix)]
        {
            // XDG_RUNTIME_DIR takes precedence over data_dir and XDG_STATE_HOME
            assert_eq!(default_local_with("data_dir = \"/srv/bs\"\n", "/home/u", with_runtime), Addr::Local("/run/user/1000/bedside.sock".into()));
            // Without XDG_RUNTIME_DIR, data_dir wins (including ~/ expansion)
            assert_eq!(default_local_with("data_dir = \"/srv/bs\"\n[api]\nlisten = [\"x\"]\n", "/home/u", with_state), Addr::Local("/srv/bs/sock".into()));
            assert_eq!(default_local_with("data_dir = \"~/bs\"\n", "/home/u", no_env), Addr::Local("/home/u/bs/sock".into()));
            // Removed `dir` and `[power]` keys are ignored and fall back to XDG_STATE_HOME / HOME
            assert_eq!(default_local_with("dir = \"/srv/bs\"\n", "/home/u", no_env), Addr::Local("/home/u/.local/state/bedside/sock".into()));
            assert_eq!(default_local_with("[power]\ndata_dir = \"/srv/bs\"\n", "/home/u", no_env), Addr::Local("/home/u/.local/state/bedside/sock".into()));
            // XDG_STATE_HOME and HOME fallbacks (empty vars count as unset)
            assert_eq!(default_local_with("", "/home/u", with_state), Addr::Local("/st/bedside/sock".into()));
            assert_eq!(default_local_with("", "/home/u", empty_env), Addr::Local("/home/u/.local/state/bedside/sock".into()));
            assert_eq!(default_local_with("", "/home/u", no_env), Addr::Local("/home/u/.local/state/bedside/sock".into()));
        }
        #[cfg(windows)]
        {
            let _ = (with_state, empty_env);
            let want = Addr::Local(PathBuf::from(crate::transport::default_name()));
            assert_eq!(default_local_with("data_dir = \"C:\\\\bs\"\n", "C:\\Users\\u", no_env), want);
            assert_eq!(default_local_with("", "C:\\Users\\u", no_env), want);
        }
    }
}
