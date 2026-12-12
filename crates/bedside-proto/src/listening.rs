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
//! proto  addr  port  pid  ppid  uid  name  args
//! ```
//!
//! `-` is a value that is not known (or, for `args`, withheld).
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
    /// [`MAX_ARGS`] bytes); None when the daemon withholds it, as it does
    /// from TCP clients unless `[api] proc_args = "all"`, or could not read
    /// it
    pub args: Option<String>,
}

impl Listener {
    /// A socket with no process known yet.
    pub fn new(proto: Proto, addr: IpAddr, port: u16) -> Listener {
        Listener { proto, addr, port, pid: None, ppid: None, uid: None, name: String::new(), args: None }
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
}

impl Default for Listening {
    fn default() -> Listening {
        Listening { time: 0, listeners: Vec::new(), complete: true, unreadable: 0, more: 0, source: String::new() }
    }
}

/// Append `s` with tabs and line breaks turned into spaces.
fn field(out: &mut String, s: &str) {
    out.extend(s.chars().map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c }));
}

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
    out.push('\n');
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
        let l = Listening { time: 5, listeners: vec![b.clone(), a], complete: false, unreadable: 3, more: 2, source: "procfs".into() };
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
        // a newer daemon's keys and columns are ignored
        let p = parse(b"t=1\nfuture=x\n\ntcp\t::1\t80\t9\t1\t501\tweb\t-\tnew\n").unwrap();
        assert_eq!((p.listeners.len(), p.listeners[0].args.as_deref(), p.listeners[0].name.as_str()), (1, None, "web"));
        assert!(p.complete, "complete unless it says otherwise");
        // rows that do not decode
        assert_eq!(parse(b"t=1\n\nsctp\t::1\t80\n"), Err(Corrupt));
        assert_eq!(parse(b"t=1\n\ntcp\tnope\t80\n"), Err(Corrupt));
        assert_eq!(parse(b"t=1\n\ntcp\t::1\t70000\n"), Err(Corrupt));
        assert_eq!(parse(b"\xff"), Err(Corrupt));
        assert_eq!(parse(b"").unwrap(), Listening::default());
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
