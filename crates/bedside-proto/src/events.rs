//! Events (`H`, text): what changed on the host, pushed on a subscription
//! that asked for them ([`crate::Subscribe`] with
//! [`crate::SUBSCRIBE_EVENTS`]; docs/PROTOCOL.md, "Events").
//!
//! The first line is `t=<unix milliseconds>`, when the daemon saw the
//! changes. Every other line is one event: tab-separated `key=value` fields
//! in any order, the first `ev=<name>`; values hold no tabs or newlines.
//! A field that is not known or withheld is left out, and reads as None
//! (a listener without a `name` as one with an empty name).
//!
//! [`parse`] tells three kinds of line apart: an event it knows, a
//! well-formed event of a name it does not know ([`EventKind::Unknown`],
//! from a newer daemon: ignore it), and a line that does not read
//! ([`Malformed`], in [`Frame::malformed`]: log it). Unknown keys are
//! ignored.
//!
//! | `ev` | fields |
//! |------|--------|
//! | `listener.opened`, `listener.closed` | `proto`, `addr`, `port` (always sent); `pid`, `ppid`, `uid` (each left out when not known), `name`; `args` where `[api] proc_args` allows |
//! | `mark` | `t`, `kind`, and `end` and `text` where it has them: the mark as in [`crate::marks`]; a suspend that goes on is sent again with the same `t` |
//! | `resync` | `dropped`: events this subscriber lost (its queue overflowed): ask for the state again |
//!
//! ```
//! use bedside_proto::events::{self, EventKind};
//! use bedside_proto::listening::{Listener, Proto};
//!
//! let mut text = String::new();
//! events::write_header(&mut text, 1_800_000_000_250);
//! let listener = Listener::new(Proto::Tcp, "127.0.0.1".parse().unwrap(), 8080).with_name("srv");
//! events::write_line(&mut text, &EventKind::ListenerOpened(listener.clone()));
//! text.push_str("ev=disk.full\tfs=root\n"); // a newer daemon's event
//! text.push_str("ev=listener.closed\tproto=tcp\taddr=::\tport=soon\n"); // not one of a daemon
//! let got = events::parse(text.as_bytes()).unwrap();
//! assert_eq!(got.t_ms, 1_800_000_000_250);
//! assert_eq!(got.events[0].kind, EventKind::ListenerOpened(listener));
//! assert_eq!(got.events[1].kind, EventKind::Unknown("disk.full".into()));
//! assert_eq!(got.malformed[0].why, "bad port");
//! ```

use crate::codec::Corrupt;
use crate::listening::{Listener, Proto};
use std::fmt::Write as _;

/// The most bytes of one free-text value (a process name or command line);
/// longer ones are cut on a character boundary, when written and when read.
pub const MAX_VALUE: usize = 1024;

/// One event: when the daemon saw it, and what happened. Later versions
/// may add fields: build one with [`Event::new`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Event {
    /// when the daemon saw the change, Unix milliseconds (the frame's `t`)
    pub t_ms: i64,
    /// what changed
    pub kind: EventKind,
}

/// What changed. More kinds may come in later versions of this crate.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum EventKind {
    /// a socket started listening (one row per process, as in `T`)
    ListenerOpened(Listener),
    /// a socket stopped listening
    ListenerClosed(Listener),
    /// a mark was added, or the last suspend's got a later end
    Mark(crate::marks::Mark),
    /// this subscriber's event queue overflowed and `dropped` events were
    /// lost: what the client knows may be stale, so it asks for the state
    /// again (`t`)
    Resync {
        /// events lost
        dropped: u64,
    },
    /// a well-formed line of an event this version does not know (a newer
    /// daemon's): its `ev` name. Ignore it, or log it; it is not an error.
    Unknown(String),
}

impl Event {
    /// An event seen at `t_ms` (Unix milliseconds).
    pub fn new(t_ms: i64, kind: EventKind) -> Event {
        Event { t_ms, kind }
    }
}

impl EventKind {
    /// The name on the wire (`ev=`).
    pub fn name(&self) -> &str {
        match self {
            EventKind::ListenerOpened(_) => "listener.opened",
            EventKind::ListenerClosed(_) => "listener.closed",
            EventKind::Mark(_) => "mark",
            EventKind::Resync { .. } => "resync",
            EventKind::Unknown(name) => name,
        }
    }
}

/// `s` with control characters (tabs, newlines) made spaces, at most
/// [`MAX_VALUE`] bytes.
fn clean(s: &str, out: &mut String) {
    out.extend(crate::utf8_prefix(s, MAX_VALUE).chars().map(|c| if c.is_control() { ' ' } else { c }));
}

/// A value as read: no longer than [`MAX_VALUE`] and without control
/// characters, whatever the peer sent.
fn cleaned(v: &str) -> String {
    let mut s = String::new();
    clean(v, &mut s);
    s
}

fn field(out: &mut String, k: &str, v: &str) {
    out.push('\t');
    out.push_str(k);
    out.push('=');
    clean(v, out);
}

fn opt_num(out: &mut String, k: &str, v: Option<impl std::fmt::Display>) {
    if let Some(v) = v {
        let _ = write!(out, "\t{k}={v}");
    }
}

/// Start an events frame's text: `t=<unix ms>`.
pub fn write_header(out: &mut String, t_ms: i64) {
    let _ = writeln!(out, "t={t_ms}");
}

/// Append `e` as one line. Fields that are None are left out; a
/// listener's `name` is always written, and an empty text value is written
/// as it is (`args=`, which reads back as `Some("")`).
pub fn write_line(out: &mut String, e: &EventKind) {
    out.push_str("ev=");
    clean(e.name(), out);
    match e {
        EventKind::ListenerOpened(l) | EventKind::ListenerClosed(l) => {
            let _ = write!(out, "\tproto={}\taddr={}\tport={}", l.proto.name(), l.addr, l.port);
            for (k, v) in [("pid", l.pid), ("ppid", l.ppid), ("uid", l.uid)] {
                opt_num(out, k, v);
            }
            field(out, "name", &l.name);
            if let Some(a) = &l.args {
                field(out, "args", a);
            }
        }
        EventKind::Mark(m) => {
            out.push('\t');
            crate::marks::write_fields(out, m);
        }
        EventKind::Resync { dropped } => {
            let _ = write!(out, "\tdropped={dropped}");
        }
        EventKind::Unknown(_) => {}
    }
    out.push('\n');
}

/// A line of an events frame that does not read: what it was and why.
/// A daemon never sends one; a client logs it and goes on. Later versions
/// may add fields.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Malformed {
    /// the line as it came (at most [`MAX_VALUE`] bytes of it)
    pub line: String,
    /// what is wrong with it, such as `"no ev"` or `"bad pid"`
    pub why: &'static str,
}

impl Malformed {
    /// `line` (cut to [`MAX_VALUE`] bytes) and why it does not read.
    pub fn new(line: &str, why: &'static str) -> Malformed {
        Malformed { line: crate::utf8_prefix(line, MAX_VALUE).to_string(), why }
    }
}

impl std::fmt::Display for Malformed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "malformed event line ({}): {:?}", self.why, self.line)
    }
}

impl std::error::Error for Malformed {}

/// A line's fields, by key.
struct Fields<'a>(Vec<(&'a str, &'a str)>);

impl<'a> Fields<'a> {
    /// The last of a key's values.
    fn get(&self, key: &str) -> Option<&'a str> {
        self.0.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }

    /// A field that must be there (it may be empty).
    fn need(&self, key: &str, why: &'static str) -> Result<&'a str, &'static str> {
        self.get(key).ok_or(why)
    }

    /// A number that may be left out, but reads when it is there.
    fn num<T: std::str::FromStr>(&self, key: &str, why: &'static str) -> Result<Option<T>, &'static str> {
        self.get(key).map(|v| v.parse().map_err(|_| why)).transpose()
    }
}

/// Parse one event line. Err for a line that does not read
/// ([`Malformed`]): no `ev` first, a field without `=`, a field the event
/// must have missing (a listener's `proto`, `addr` and `port`; a resync's
/// `dropped`), or a number that does not read. A well-formed line of an
/// event this version does not know is [`EventKind::Unknown`]; unknown keys
/// are ignored.
pub fn parse_line(line: &str) -> Result<EventKind, Malformed> {
    let line = line.trim_end_matches(['\r', '\n']);
    parse_fields(line).map_err(|why| Malformed::new(line, why))
}

fn parse_fields(line: &str) -> Result<EventKind, &'static str> {
    let mut fields = Vec::new();
    for f in line.split('\t') {
        fields.push(f.split_once('=').ok_or("a field without =")?);
    }
    let f = Fields(fields);
    let name = match f.0.first() {
        Some(("ev", n)) if !n.is_empty() => *n,
        _ => return Err("no ev"),
    };
    let listener = || -> Result<Listener, &'static str> {
        let proto = Proto::from_name(f.need("proto", "no proto")?).ok_or("bad proto")?;
        let addr = f.need("addr", "no addr")?.parse().map_err(|_| "bad addr")?;
        let port = f.need("port", "no port")?.parse().map_err(|_| "bad port")?;
        let mut l = Listener::new(proto, addr, port);
        l.pid = f.num("pid", "bad pid")?;
        l.ppid = f.num("ppid", "bad ppid")?;
        l.uid = f.num("uid", "bad uid")?;
        l.name = cleaned(f.get("name").unwrap_or(""));
        l.args = f.get("args").map(cleaned);
        Ok(l)
    };
    Ok(match name {
        "listener.opened" => EventKind::ListenerOpened(listener()?),
        "listener.closed" => EventKind::ListenerClosed(listener()?),
        "mark" => EventKind::Mark(line.split_once('\t').and_then(|(_, m)| crate::marks::parse_line(m)).ok_or("bad mark")?),
        "resync" => EventKind::Resync { dropped: f.need("dropped", "no dropped")?.parse().map_err(|_| "bad dropped")? },
        other => EventKind::Unknown(cleaned(other)),
    })
}

/// A parsed `H` payload ([`parse`]). Later versions may add fields.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Frame {
    /// when the daemon looked, Unix milliseconds (the `t` header)
    pub t_ms: i64,
    /// the events, in order, each with the frame's time; unknown ones as
    /// [`EventKind::Unknown`]
    pub events: Vec<Event>,
    /// the lines that did not read, in order: for the client to log
    pub malformed: Vec<Malformed>,
    /// what [`parse_bounded`] did not keep: the events past its bound
    /// (each counted as one, a [`EventKind::Resync`] as the events it
    /// stood for), so that a client owes them as one resync
    pub dropped: u64,
    /// the malformed lines past [`parse_bounded`]'s bound
    pub malformed_dropped: u64,
}

/// Parse a `H` payload: the header `t=<unix ms>`, then one event a line
/// (empty lines are skipped). Err ([`Corrupt`]) for a payload that is not
/// UTF-8 or does not start with the header; a line that does not read is
/// kept in [`Frame::malformed`], and the others still count.
pub fn parse(payload: &[u8]) -> Result<Frame, Corrupt> {
    parse_bounded(payload, usize::MAX, usize::MAX)
}

/// [`parse`], keeping at most `max_events` events and `max_malformed`
/// malformed lines: the rest are counted ([`Frame::dropped`],
/// [`Frame::malformed_dropped`]) but not held, so a large frame costs a
/// client no more memory than the bounds.
pub fn parse_bounded(payload: &[u8], max_events: usize, max_malformed: usize) -> Result<Frame, Corrupt> {
    let text = std::str::from_utf8(payload).map_err(|_| Corrupt)?;
    let mut lines = text.lines();
    let t_ms = lines.next().and_then(|l| l.strip_prefix("t=")).and_then(|t| t.trim().parse().ok()).ok_or(Corrupt)?;
    let mut out = Frame { t_ms, ..Frame::default() };
    for line in lines.filter(|l| !l.is_empty()) {
        let line = line.trim_end_matches('\r');
        match parse_fields(line) {
            Ok(EventKind::Resync { dropped }) if out.events.len() >= max_events => out.dropped = out.dropped.saturating_add(dropped),
            Ok(_) if out.events.len() >= max_events => out.dropped = out.dropped.saturating_add(1),
            Ok(kind) => out.events.push(Event { t_ms, kind }),
            Err(_) if out.malformed.len() >= max_malformed => out.malformed_dropped += 1,
            Err(why) => out.malformed.push(Malformed::new(line, why)),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_round_trips() {
        let mut l = Listener::new(Proto::Tcp, "::".parse().unwrap(), 8080);
        l.pid = Some(7);
        l.uid = Some(501);
        l.name = "srv".into();
        l.args = Some("srv\t--port\n8080".into());
        let mut quiet = l.clone();
        quiet.args = None;
        quiet.pid = None;
        let note = crate::marks::Mark::new(1_800_000_000, crate::marks::MarkKind::Note).with_text("new kernel");
        let suspend = crate::marks::Mark::new(1_800_000_100, crate::marks::MarkKind::Suspend).with_end(1_800_003_700);
        let kinds = vec![
            EventKind::ListenerOpened(l),
            EventKind::ListenerClosed(quiet),
            EventKind::Mark(note),
            EventKind::Mark(suspend),
            EventKind::Resync { dropped: 12 },
            EventKind::Unknown("disk.full".into()),
        ];
        let mut text = String::new();
        write_header(&mut text, 1234);
        for k in &kinds {
            write_line(&mut text, k);
        }
        assert_eq!(text.lines().count(), 1 + kinds.len(), "{text}");
        let got = parse(text.as_bytes()).unwrap();
        assert!(got.malformed.is_empty(), "{:?}", got.malformed);
        let want: Vec<Event> = kinds
            .into_iter()
            .map(|mut kind| {
                if let EventKind::ListenerOpened(l) = &mut kind {
                    l.args = Some("srv --port 8080".into());
                }
                Event { t_ms: 1234, kind }
            })
            .collect();
        assert_eq!((got.t_ms, got.events), (1234, want));
        // what is not known is not sent
        assert!(!text.contains("pid=0") && !text.contains("ppid="), "{text}");
    }

    #[test]
    fn unknown_names_and_malformed_lines_are_told_apart() {
        let got = parse(b"t=5\nev=disk.full\tx=1\nnoise\nev=listener.opened\tproto=tcp\taddr=::\tport=80\tnew=1\nev=listener.opened\tproto=sctp\taddr=::\tport=1\nev=resync\n\n")
            .unwrap();
        assert_eq!(got.events.len(), 2, "{got:?}");
        assert_eq!(got.events[0].kind, EventKind::Unknown("disk.full".into()));
        assert!(matches!(&got.events[1].kind, EventKind::ListenerOpened(l) if l.port == 80 && l.pid.is_none()));
        let why: Vec<&str> = got.malformed.iter().map(|m| m.why).collect();
        assert_eq!(why, ["a field without =", "bad proto", "no dropped"]);
        assert_eq!(got.malformed[0].line, "noise");
        // the header is the frame's: without it, or not UTF-8, it is Corrupt
        assert_eq!(parse(b""), Err(Corrupt));
        assert_eq!(parse(b"ev=resync\tdropped=1\n"), Err(Corrupt));
        assert_eq!(parse(b"t=1\nev=resync\tdropped=\xff\n"), Err(Corrupt));
        assert_eq!(parse(b"t=1\n").unwrap().events, []);
        // a listener is known by its protocol, address and port; the
        // process is optional
        let l = parse(b"t=1\nev=listener.closed\tproto=udp\taddr=::1\tport=53\tname=\n").unwrap();
        assert!(matches!(&l.events[0].kind, EventKind::ListenerClosed(l) if l.port == 53 && l.pid.is_none() && l.uid.is_none()), "{l:?}");
        for (bad, why) in [
            ("ev=listener.opened\tport=53", "no proto"),
            ("ev=listener.opened\tproto=tcp\tport=53", "no addr"),
            ("ev=listener.opened\tproto=tcp\taddr=x\tport=53", "bad addr"),
            ("ev=listener.opened\tproto=tcp\taddr=::\tport=53\tpid=x", "bad pid"),
            ("proto=tcp\tev=listener.opened", "no ev"),
            ("ev=\tport=1", "no ev"),
            ("ev=resync\tdropped=-1", "bad dropped"),
            ("ev=mark\tkind=note", "bad mark"),
        ] {
            assert_eq!(parse_line(bad).map_err(|m| m.why), Err(why), "{bad}");
        }
    }

    #[test]
    fn bounded_parse_counts_what_it_does_not_keep() {
        let mut text = String::from("t=1\n");
        for _ in 0..5 {
            text.push_str("x\nev=listener.opened\tproto=tcp\taddr=::\tport=80\n");
        }
        text.push_str("ev=resync\tdropped=7\n");
        let f = parse_bounded(text.as_bytes(), 2, 1).unwrap();
        assert_eq!((f.events.len(), f.dropped, f.malformed.len(), f.malformed_dropped), (2, 3 + 7, 1, 4));
        let all = parse(text.as_bytes()).unwrap();
        assert_eq!((all.events.len(), all.dropped, all.malformed.len()), (6, 0, 5));
    }

    #[test]
    fn long_values_are_cut_on_a_character_boundary() {
        let mut s = String::new();
        // Prepend one ASCII byte so a 2-byte UTF-8 char straddles the even MAX_VALUE boundary.
        let name = format!("a{}", "é".repeat(MAX_VALUE));
        let expected = format!("a{}", "é".repeat((MAX_VALUE - 1) / 2));
        let mut l = Listener::new(Proto::Tcp, "::".parse().unwrap(), 80);
        l.name = name.clone();
        write_line(&mut s, &EventKind::ListenerOpened(l));
        let Ok(EventKind::ListenerOpened(l)) = parse_line(&s) else { panic!("{s}") };
        assert_eq!(l.name.len(), MAX_VALUE - 1);
        assert_eq!(l.name, expected);
        // Also check cutting on read when a peer sends an uncut straddling value.
        let raw_line = format!("ev=listener.opened\tproto=tcp\taddr=::\tport=80\tname={name}");
        let Ok(EventKind::ListenerOpened(l)) = parse_line(&raw_line) else { panic!("{raw_line}") };
        assert_eq!(l.name.len(), MAX_VALUE - 1);
        assert_eq!(l.name, expected);
        let m = Malformed::new(&name, "x");
        assert_eq!(m.line.len(), MAX_VALUE - 1);
        assert_eq!(m.line, expected);
    }

    /// A peer that does not cut or clean its values does not make the
    /// reader hold them whole.
    #[test]
    fn values_are_cut_and_cleaned_when_read() {
        let long = "x".repeat(10 * MAX_VALUE);
        let line = format!("ev=listener.opened\tproto=tcp\taddr=::\tport=80\tname=a\x1b[2J{long}\targs={long}");
        let Ok(EventKind::ListenerOpened(l)) = parse_line(&line) else { panic!() };
        assert_eq!((l.name.len(), l.args.as_ref().map(String::len)), (MAX_VALUE, Some(MAX_VALUE)));
        assert!(l.name.starts_with("a [2J"), "{:?}", &l.name[..8]);
        assert!(matches!(parse_line(&format!("ev={long}")), Ok(EventKind::Unknown(n)) if n.len() == MAX_VALUE));
        // an empty value is written, and reads back as it was
        let mut l = Listener::new(Proto::Tcp, "::".parse().unwrap(), 80);
        l.args = Some(String::new());
        let mut s = String::new();
        write_line(&mut s, &EventKind::ListenerOpened(l.clone()));
        assert_eq!(parse_line(&s), Ok(EventKind::ListenerOpened(l)), "{s}");
    }
}
