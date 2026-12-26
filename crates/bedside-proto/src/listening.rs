//! The listening sockets of a host (`t` → `T`, docs/PROTOCOL.md,
//! "Listening sockets"): for each TCP socket in the listen state and each
//! unconnected UDP socket, its local address and port and the process that
//! holds it, so a client learns "what is listening here" without running
//! `lsof` or `ss` on the host.
//!
//! `T` is text: `key=value` header lines up to an empty line (unknown keys
//! are ignored), then one row per socket and process holding it,
//! tab-separated (columns after the last known one are ignored):
//!
//! ```text
//! proto  addr  port  pid  ppid  uid  name  args  env
//! ```
//!
//! `-` is a value that is not known (or, for `args`, withheld). `env` is
//! there only when the request named environment variables
//! ([`request_frame`]): the ones the process has, as `NAME=value`
//! separated by spaces, each value with `%`, spaces and control characters
//! percent-encoded; `-` when its environment was not read.
//!
//! ```
//! use bedside_proto::listening::{self, Listener, Listening, Proto};
//!
//! let mut l = Listener::new(Proto::Tcp, "127.0.0.1".parse().unwrap(), 7777);
//! l.pid = Some(42);
//! l.name = "bedside".into();
//! let mut ls = Listening::default();
//! ls.time = 1_800_000_000;
//! ls.listeners.push(l);
//! let mut text = String::new();
//! listening::write(&mut text, &ls);
//! let back = listening::parse(text.as_bytes()).unwrap();
//! assert_eq!(back.listeners[0].port, 7777);
//! assert_eq!(back.listeners[0].pid, Some(42));
//! assert!(back.complete);
//! ```
use crate::codec::Corrupt;
use std::fmt::Write as _;
use std::net::IpAddr;

/// Most rows a daemon sends; the rest are counted in [`Listening::more`].
pub const MAX_ROWS: usize = 16_384;

/// Longest command line sent, in bytes.
pub const MAX_ARGS: usize = 512;

/// Most environment variable names a request may name; a daemon ignores
/// the rest.
pub const MAX_ENV_NAMES: usize = 32;

/// Longest environment variable name a request may name, in bytes.
pub const MAX_ENV_NAME: usize = 128;

/// Longest environment variable value sent, in bytes (a longer one is cut
/// on a character boundary).
pub const MAX_ENV_VALUE: usize = 1024;

/// Whether `name` can be asked for: 1 to [`MAX_ENV_NAME`] bytes of
/// printable ASCII other than `=` (no spaces).
pub fn valid_env_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_ENV_NAME && name.bytes().all(|b| b.is_ascii_graphic() && b != b'=')
}

/// A `t` request frame: u16 n, n × str16 name. With `env` names, clients
/// the daemon's `[api] proc_env` allows (by default local ones) also get
/// those environment variables of each process ([`Listener::env`]).
/// Names that are not [`valid_env_name`]s are left out, and names past
/// [`MAX_ENV_NAMES`].
///
/// ```
/// use bedside_proto::listening;
///
/// let mut b = Vec::new();
/// listening::request_frame(&mut b, &["HC_TERMINAL_ID", "no=good"]);
/// assert_eq!(listening::decode_request(&b[5..]).unwrap(), vec!["HC_TERMINAL_ID".to_string()]);
/// ```
pub fn request_frame(b: &mut Vec<u8>, env: &[impl AsRef<str>]) {
    use crate::codec::Put as _;
    let at = crate::begin(b, crate::req::LISTENING);
    let names: Vec<&str> = env.iter().map(AsRef::as_ref).filter(|n| valid_env_name(n)).take(MAX_ENV_NAMES).collect();
    b.u16le(names.len() as u16);
    for n in names {
        crate::str16(b, n);
    }
    crate::end(b, at);
}

/// The environment variable names of a `t` payload (empty: none asked).
/// Names that are not [`valid_env_name`]s and repeats are dropped; a
/// payload that does not decode, has bytes after the names or more than
/// [`MAX_ENV_NAMES`] of them is Corrupt.
pub fn decode_request(payload: &[u8]) -> Result<Vec<String>, Corrupt> {
    let mut r = crate::codec::Reader::new(payload);
    let n = r.u16le()? as usize;
    if n > MAX_ENV_NAMES {
        return Err(Corrupt);
    }
    let mut names: Vec<String> = Vec::new();
    for _ in 0..n {
        let s = crate::read_str16(&mut r)?;
        if valid_env_name(s) && !names.iter().any(|x| x == s) {
            names.push(s.to_string());
        }
    }
    if r.rest() != 0 {
        return Err(Corrupt);
    }
    Ok(names)
}

/// What became of the environment variables a request named (the `env`
/// header of a `T` answer).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EnvStatus {
    /// none were asked for (no `env` header)
    #[default]
    NotAsked,
    /// read where the daemon could (`env=sent`): [`Listener::env`] is None
    /// for a process whose environment it could not read
    Sent,
    /// withheld from this client (`env=withheld`): the daemon's `[api]
    /// proc_env` keeps them from it (by default: a TCP client that did not
    /// authenticate over an encrypted session)
    Withheld,
    /// the daemon's OS gives no other process's environment
    /// (`env=unsupported`: Windows), or a value this crate does not know
    Unsupported,
}

impl EnvStatus {
    /// The header's value (`""` for [`EnvStatus::NotAsked`]).
    pub fn name(self) -> &'static str {
        match self {
            EnvStatus::NotAsked => "",
            EnvStatus::Sent => "sent",
            EnvStatus::Withheld => "withheld",
            EnvStatus::Unsupported => "unsupported",
        }
    }

    fn from_name(s: &str) -> EnvStatus {
        match s {
            "sent" => EnvStatus::Sent,
            "withheld" => EnvStatus::Withheld,
            _ => EnvStatus::Unsupported,
        }
    }
}

/// Append one `env` value, percent-encoding `%`, spaces, tabs, line breaks
/// and other ASCII control characters.
fn env_value(out: &mut String, v: &str) {
    for c in v.chars() {
        if c == '%' || c == ' ' || c.is_ascii_control() {
            let _ = write!(out, "%{:02X}", c as u32);
        } else {
            out.push(c);
        }
    }
}

/// Undo [`env_value`]; a `%` not followed by two hex digits stays as it is.
fn env_unescape(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = b
                .get(i + 1..i + 3)
                .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The transport of a listening socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Proto {
    /// a TCP socket in the listen state
    Tcp,
    /// a UDP socket bound to a local address and not connected
    Udp,
}

impl Proto {
    /// The name on the wire: `tcp`, `udp`.
    pub fn name(self) -> &'static str {
        match self {
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
        }
    }

    /// The variant for a name on the wire.
    pub fn from_name(s: &str) -> Option<Proto> {
        match s {
            "tcp" => Some(Proto::Tcp),
            "udp" => Some(Proto::Udp),
            _ => None,
        }
    }
}

/// One listening socket and one process that holds it. A socket that
/// several processes share (a server's workers, inherited across `fork`)
/// is one row per process.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Listener {
    /// TCP or UDP
    pub proto: Proto,
    /// the local address (`0.0.0.0` or `::` for every address)
    pub addr: IpAddr,
    /// the local port
    pub port: u16,
    /// the process holding the socket; None when it could not be found
    /// (another user's process the daemon cannot look into, or a socket
    /// the kernel holds)
    pub pid: Option<u32>,
    /// the parent of that process
    pub ppid: Option<u32>,
    /// the user that owns the socket (Linux, macOS)
    pub uid: Option<u32>,
    /// the process's name (empty: not known)
    pub name: String,
    /// its command line, arguments joined by spaces (at most
    /// [`MAX_ARGS`] bytes); None when the daemon withholds it (`[api]
    /// proc_args`; by default from TCP clients that did not authenticate
    /// over an encrypted session), or could not read it
    pub args: Option<String>,
    /// the environment variables the request named that the process has,
    /// as (name, value) in the order asked, each value at most
    /// [`MAX_ENV_VALUE`] bytes. None when none were asked for, they were
    /// withheld ([`Listening::env`]), or the process's environment could
    /// not be read (another user's without root; on macOS any process but
    /// the daemon's own without the root helper)
    pub env: Option<Vec<(String, String)>>,
}

impl Listener {
    /// A socket with no process known yet.
    pub fn new(proto: Proto, addr: IpAddr, port: u16) -> Listener {
        Listener { proto, addr, port, pid: None, ppid: None, uid: None, name: String::new(), args: None, env: None }
    }
}

/// An answer to `t`: the listening sockets and how complete the list is.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Listening {
    /// when the daemon made the list, Unix seconds (`t`)
    pub time: i64,
    /// the sockets, by protocol, port, address and pid
    pub listeners: Vec<Listener>,
    /// whether every process could be looked into (`complete=1`). False
    /// on a daemon without the privilege to read other users' processes:
    /// their sockets are then missing (macOS) or listed without a process
    /// (Linux)
    pub complete: bool,
    /// processes whose sockets could not be listed (`unreadable`)
    pub unreadable: u32,
    /// rows left out past [`MAX_ROWS`] (`more`)
    pub more: u32,
    /// where the list came from (`source`): `procfs` (Linux), `libproc`
    /// (macOS, the daemon's own user), `helper` (macOS, every user,
    /// through the root helper), `iphlpapi` (Windows)
    pub source: String,
    /// what became of the environment variables the request named (`env`)
    pub env: EnvStatus,
}

with_fields!(Listener {
    with_proto => proto = Proto,
    with_addr => addr = IpAddr,
    with_port => port = u16,
    with_name => name: String,
} opt {
    with_pid => pid = u32,
    with_ppid => ppid = u32,
    with_uid => uid = u32,
    with_args => args: String,
    with_env => env: Vec<(String, String)>,
});
with_fields!(Listening {
    with_time => time = i64,
    with_listeners => listeners: Vec<Listener>,
    with_complete => complete = bool,
    with_unreadable => unreadable = u32,
    with_more => more = u32,
    with_source => source: String,
    with_env => env = EnvStatus,
});

impl Default for Listening {
    fn default() -> Listening {
        Listening { time: 0, listeners: Vec::new(), complete: true, unreadable: 0, more: 0, source: String::new(), env: EnvStatus::NotAsked }
    }
}

use crate::write_tsv_field as field;

fn opt(out: &mut String, v: Option<u32>) {
    match v {
        Some(v) => {
            let _ = write!(out, "{v}");
        }
        None => out.push('-'),
    }
}

/// The header of a `T` answer.
pub fn write_header(out: &mut String, l: &Listening) {
    let _ = write!(out, "t={}\ncomplete={}\nunreadable={}\n", l.time, u8::from(l.complete), l.unreadable);
    if l.more > 0 {
        let _ = writeln!(out, "more={}", l.more);
    }
    if !l.source.is_empty() {
        out.push_str("source=");
        field(out, &l.source);
        out.push('\n');
    }
    if l.env != EnvStatus::NotAsked {
        let _ = writeln!(out, "env={}", l.env.name());
    }
    out.push('\n');
}

/// One row of a `T` answer.
pub fn write_row(out: &mut String, r: &Listener) {
    let _ = write!(out, "{}\t{}\t{}\t", r.proto.name(), r.addr, r.port);
    opt(out, r.pid);
    out.push('\t');
    opt(out, r.ppid);
    out.push('\t');
    opt(out, r.uid);
    out.push('\t');
    if r.name.is_empty() {
        out.push('-');
    } else {
        field(out, &r.name);
    }
    out.push('\t');
    match &r.args {
        Some(a) => field(out, a),
        None => out.push('-'),
    }
    if let Some(env) = &r.env {
        out.push('\t');
        write_env(out, env);
    }
    out.push('\n');
}

/// An `env` column: `NAME=value` separated by spaces, each value with `%`,
/// spaces and ASCII control characters percent-encoded. Names that are not
/// [`valid_env_name`]s are left out (they could not be parsed back).
pub fn write_env(out: &mut String, env: &[(String, String)]) {
    let mut first = true;
    for (k, v) in env {
        if !valid_env_name(k) {
            continue;
        }
        if !first {
            out.push(' ');
        }
        first = false;
        out.push_str(k);
        out.push('=');
        env_value(out, v);
    }
}

/// Parse an `env` column ([`write_env`]).
pub fn parse_env(s: &str) -> Vec<(String, String)> {
    s.split(' ').filter_map(|kv| kv.split_once('=')).filter(|(k, _)| !k.is_empty()).map(|(k, v)| (k.to_string(), env_unescape(v))).collect()
}

/// A whole `T` answer: the header, then the rows.
pub fn write(out: &mut String, l: &Listening) {
    write_header(out, l);
    for r in &l.listeners {
        write_row(out, r);
    }
}

/// Parse a `T` payload. Unknown header keys and extra columns are
/// ignored; a row whose protocol, address or port does not parse is
/// Corrupt, as is a payload that is not UTF-8.
pub fn parse(payload: &[u8]) -> Result<Listening, Corrupt> {
    let text = std::str::from_utf8(payload).map_err(|_| Corrupt)?;
    let mut l = Listening::default();
    let mut lines = text.split('\n');
    for line in lines.by_ref() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "t" => l.time = v.parse().map_err(|_| Corrupt)?,
            "complete" => l.complete = v != "0",
            "unreadable" => l.unreadable = v.parse().unwrap_or(0),
            "more" => l.more = v.parse().unwrap_or(0),
            "source" => l.source = v.to_string(),
            "env" => l.env = EnvStatus::from_name(v),
            _ => {}
        }
    }
    let num = |s: Option<&str>| -> Option<u32> { s.filter(|s| *s != "-").and_then(|s| s.parse().ok()) };
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let mut f = line.split('\t');
        let proto = f.next().and_then(Proto::from_name).ok_or(Corrupt)?;
        let addr: IpAddr = f.next().and_then(|s| s.parse().ok()).ok_or(Corrupt)?;
        let port: u16 = f.next().and_then(|s| s.parse().ok()).ok_or(Corrupt)?;
        let mut r = Listener::new(proto, addr, port);
        r.pid = num(f.next());
        r.ppid = num(f.next());
        r.uid = num(f.next());
        r.name = f.next().filter(|s| *s != "-").unwrap_or("").to_string();
        r.args = f.next().filter(|s| *s != "-").map(str::to_string);
        r.env = f.next().filter(|s| *s != "-").map(parse_env);
        l.listeners.push(r);
    }
    Ok(l)
}

/// Sort rows as a daemon sends them: by protocol, port, address, pid.
pub fn sort(rows: &mut [Listener]) {
    rows.sort_by_key(|a| (a.proto, a.port, a.addr, a.pid));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const ANY_V4: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

    #[test]
    fn round_trip_and_unknowns() {
        let mut a = Listener::new(Proto::Udp, "::".parse().unwrap(), 53);
        a.pid = Some(7);
        a.ppid = Some(1);
        a.uid = Some(0);
        a.name = "dns\tserver".into();
        a.args = Some("dnsd --x\n--y".into());
        let b = Listener::new(Proto::Tcp, ANY_V4, 22);
        let l =
            Listening { time: 5, listeners: vec![b.clone(), a], complete: false, unreadable: 3, more: 2, source: "procfs".into(), env: EnvStatus::NotAsked };
        let mut s = String::new();
        write(&mut s, &l);
        assert!(s.starts_with("t=5\ncomplete=0\nunreadable=3\nmore=2\nsource=procfs\n\n"), "{s}");
        assert!(s.contains("tcp\t0.0.0.0\t22\t-\t-\t-\t-\t-\n"), "{s}");
        let back = parse(s.as_bytes()).unwrap();
        assert_eq!((back.time, back.complete, back.unreadable, back.more, back.source.as_str()), (5, false, 3, 2, "procfs"));
        assert_eq!(back.listeners[0], b);
        let r = &back.listeners[1];
        assert_eq!((r.proto, r.port, r.pid, r.ppid, r.uid), (Proto::Udp, 53, Some(7), Some(1), Some(0)));
        assert_eq!((r.name.as_str(), r.args.as_deref()), ("dns server", Some("dnsd --x --y")));
        // a newer daemon's keys and extra columns (past column 9: env) are ignored
        let p = parse(b"t=1\nfuture=x\n\ntcp\t::1\t80\t9\t1\t501\tweb\t-\tK=V\textra\n").unwrap();
        assert_eq!(
            (p.listeners.len(), p.listeners[0].args.as_deref(), p.listeners[0].name.as_str(), p.listeners[0].env.as_deref()),
            (1, None, "web", Some(&[("K".to_string(), "V".to_string())][..]))
        );
        assert!(p.complete, "complete unless it says otherwise");
        // rows that do not decode
        assert_eq!(parse(b"t=1\n\nsctp\t::1\t80\n"), Err(Corrupt));
        assert_eq!(parse(b"t=1\n\ntcp\tnope\t80\n"), Err(Corrupt));
        assert_eq!(parse(b"t=1\n\ntcp\t::1\t70000\n"), Err(Corrupt));
        assert_eq!(parse(b"\xff"), Err(Corrupt));
        assert_eq!(parse(b"").unwrap(), Listening::default());
    }

    #[test]
    fn environment_round_trip() {
        let mut a = Listener::new(Proto::Tcp, ANY_V4, 80);
        a.pid = Some(9);
        a.env = Some(vec![("HC_TERMINAL_ID".into(), "a b\tc%d=e\n".into()), ("EMPTY".into(), String::new()), ("U".into(), "é√".into())]);
        let mut b = Listener::new(Proto::Tcp, ANY_V4, 81);
        b.env = Some(Vec::new());
        let c = Listener::new(Proto::Tcp, ANY_V4, 82);
        let mut l = Listening { time: 5, listeners: vec![a, b, c], ..Listening::default() };
        l.env = EnvStatus::Sent;
        let mut s = String::new();
        write(&mut s, &l);
        assert!(s.contains("\nenv=sent\n\n"), "{s}");
        assert!(s.contains("\t-\tHC_TERMINAL_ID=a%20b%09c%25d=e%0A EMPTY= U=é√\n"), "{s}");
        assert!(s.contains("\t-\t\n"), "read, none set: an empty column: {s}");
        let back = parse(s.as_bytes()).unwrap();
        assert_eq!(back, l);
        // none asked for: no header, no column
        let old = parse(b"t=1\n\ntcp\t::1\t80\t9\t1\t501\tweb\t-\n").unwrap();
        assert_eq!((old.env, old.listeners[0].env.as_ref()), (EnvStatus::NotAsked, None));
        for (v, want) in [("withheld", EnvStatus::Withheld), ("unsupported", EnvStatus::Unsupported), ("later", EnvStatus::Unsupported)] {
            assert_eq!(parse(format!("t=1\nenv={v}\n\n").as_bytes()).unwrap().env, want);
        }
        // a stray `%` (or `%+X` with non-hex `+`) stays
        assert_eq!(env_unescape("50%%zz%4%+A%+0"), "50%%zz%4%+A%+0");
    }

    #[test]
    fn environment_requests() {
        assert!(valid_env_name("HERDR_WORKSPACE_ID") && valid_env_name("a.b-c"));
        for bad in ["", "A=B", "A B", "A\tB", "é", &"x".repeat(MAX_ENV_NAME + 1)] {
            assert!(!valid_env_name(bad), "{bad:?}");
        }
        let mut b = Vec::new();
        request_frame(&mut b, &[] as &[&str]);
        assert_eq!(b, [3, 0, 0, 0, b't', 0, 0], "no names: a count of 0");
        let many: Vec<String> = (0..40).map(|i| format!("V{i}")).collect();
        let mut b = Vec::new();
        request_frame(&mut b, &many);
        let got = decode_request(&b[5..]).unwrap();
        assert_eq!(got.len(), MAX_ENV_NAMES);
        assert_eq!(got[0], "V0");
        // repeats and bad names dropped by the daemon too
        let mut p = Vec::new();
        {
            use crate::codec::Put as _;
            p.u16le(3);
        }
        for n in ["A", "A", "B=C"] {
            crate::str16(&mut p, n);
        }
        assert_eq!(decode_request(&p).unwrap(), vec!["A".to_string()]);
        assert_eq!(decode_request(&[0, 0]).unwrap(), Vec::<String>::new());
        for bad in [&[][..], &[0], &[2, 0, 1], &[0, 0, 0], &[33, 0]] {
            assert_eq!(decode_request(bad), Err(Corrupt), "{bad:?}");
        }
    }

    #[test]
    fn sorted_by_proto_port_addr_pid() {
        let mk = |p, port, pid| {
            let mut l = Listener::new(p, ANY_V4, port);
            l.pid = Some(pid);
            l
        };
        let mut v = vec![mk(Proto::Udp, 1, 1), mk(Proto::Tcp, 80, 2), mk(Proto::Tcp, 22, 3), mk(Proto::Tcp, 22, 1)];
        sort(&mut v);
        let got: Vec<_> = v.iter().map(|l| (l.proto, l.port, l.pid.unwrap())).collect();
        assert_eq!(got, [(Proto::Tcp, 22, 1), (Proto::Tcp, 22, 3), (Proto::Tcp, 80, 2), (Proto::Udp, 1, 1)]);
    }
}
