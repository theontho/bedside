//! Marks (`m` and `w` → `M`, text): notes on times of a host's history,
//! such as a boot or a line the user wrote (docs/PROTOCOL.md, "Marks").
//!
//! The answer is a header (`t=<unix seconds>`, the daemon's clock; unknown
//! keys are ignored), an empty line, then one line per mark in the order of
//! their times: tab-separated `key=value` fields in any order. `t` (Unix
//! seconds) and `kind` are always there; `end` is for a mark of a span,
//! `text` for one that says something. Values hold no tabs or newlines.
//!
//! ```
//! use bedside_proto::marks::{self, Mark, MarkKind};
//!
//! let note = Mark::new(1_800_000_000, MarkKind::Note).with_text("new kernel\n");
//! let slept = Mark::new(1_800_000_100, MarkKind::Suspend).with_end(1_800_003_700);
//! let mut s = String::new();
//! marks::write(&mut s, 1_800_004_000, &[note.clone(), slept.clone()]);
//! let got = marks::parse(s.as_bytes()).unwrap();
//! assert_eq!((got.t, got.marks[0].text.as_str()), (1_800_004_000, "new kernel"));
//! assert_eq!(got.marks, [note, slept]);
//! ```
use crate::codec::{Corrupt, Put, Reader};
use crate::{begin, end, req};
use std::fmt::Write as _;

/// The most bytes of a mark's text; a longer one is cut on a character
/// boundary.
pub const MAX_TEXT: usize = 200;
/// The most marks a daemon keeps, and [`parse`] takes.
pub const MAX_MARKS: usize = 4096;
/// The most bytes of text a `w` request may carry (cut to [`MAX_TEXT`]).
const MAX_SENT: usize = 4096;

/// What a mark stands for. More kinds may come in later versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MarkKind {
    /// the host booted
    Boot,
    /// the daemon started (the text: its version)
    Start,
    /// the host was suspended from `t` to `end`
    Suspend,
    /// the user's own (`bedside mark TEXT`)
    Note,
    /// a kind this version does not know
    Other(String),
}

impl MarkKind {
    /// The name on the wire (`kind=`).
    pub fn name(&self) -> &str {
        match self {
            MarkKind::Boot => "boot",
            MarkKind::Start => "start",
            MarkKind::Suspend => "suspend",
            MarkKind::Note => "note",
            MarkKind::Other(n) => n,
        }
    }

    /// The kind of a name.
    pub fn from_name(n: &str) -> MarkKind {
        match n {
            "boot" => MarkKind::Boot,
            "start" => MarkKind::Start,
            "suspend" => MarkKind::Suspend,
            "note" => MarkKind::Note,
            _ => MarkKind::Other(clean_text(n)),
        }
    }
}

/// A note on a time. Later versions may add fields: build one with
/// [`Mark::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Mark {
    /// when, Unix seconds
    pub t: i64,
    /// the end of a mark that stands for a span
    pub end: Option<i64>,
    /// what it stands for
    pub kind: MarkKind,
    /// what it says ("" when nothing)
    pub text: String,
}

impl Mark {
    /// A mark at `t` without an end or a text.
    pub fn new(t: i64, kind: MarkKind) -> Mark {
        Mark { t, end: None, kind, text: String::new() }
    }

    /// This, up to `end`.
    #[must_use]
    pub fn with_end(mut self, end: i64) -> Mark {
        self.end = Some(end);
        self
    }

    /// This, with `text` as [`clean_text`] leaves it.
    #[must_use]
    pub fn with_text(mut self, text: &str) -> Mark {
        self.text = clean_text(text);
        self
    }

    /// Whether any of it is in `[start, stop)`.
    pub fn overlaps(&self, start: i64, stop: i64) -> bool {
        self.t < stop && self.end.unwrap_or(self.t).max(self.t) >= start
    }
}

/// Characters that do not belong in one line of text: controls, line and
/// paragraph separators, and those that turn the writing direction.
fn unwanted(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Append `s` with unwanted characters replaced by spaces, trimmed at both
/// ends and capped at `max_bytes` UTF-8 bytes (never ending in whitespace).
pub(crate) fn write_clean(out: &mut String, s: &str, max_bytes: usize) {
    let start = out.len();
    let mut started = false;
    let mut used = 0usize;
    for c in s.chars() {
        let c = if unwanted(c) { ' ' } else { c };
        if !started {
            if c.is_whitespace() {
                continue;
            }
            started = true;
        }
        let clen = c.len_utf8();
        if used + clen > max_bytes {
            break;
        }
        out.push(c);
        used += clen;
    }
    let trimmed = out[start..].trim_end().len();
    out.truncate(start + trimmed);
}

pub(crate) fn clean_text_max(s: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_bytes));
    write_clean(&mut out, s, max_bytes);
    out
}

/// `s` as a mark's text: unwanted characters (controls, line separators,
/// direction overrides) made spaces, none at the ends, and at most
/// [`MAX_TEXT`] bytes.
pub fn clean_text(s: &str) -> String {
    clean_text_max(s, MAX_TEXT)
}

/// The fields of `m`, starting with `t=...` (without a leading tab).
pub(crate) fn write_fields(out: &mut String, m: &Mark) {
    let _ = write!(out, "t={}\tkind=", m.t);
    write_clean(out, m.kind.name(), MAX_TEXT);
    if let Some(e) = m.end {
        let _ = write!(out, "\tend={e}");
    }
    if !m.text.is_empty() {
        out.push_str("\ttext=");
        write_clean(out, &m.text, MAX_TEXT);
    }
}

/// Append `m` as one line.
pub fn write_line(out: &mut String, m: &Mark) {
    write_fields(out, m);
    out.push('\n');
}

/// One line as a mark; None without a time or a kind, or with a number
/// that does not read. Unknown keys are ignored.
pub fn parse_line(line: &str) -> Option<Mark> {
    let (mut t, mut kind, mut end, mut text) = (None, None, None, "");
    for f in line.trim_end_matches(['\r', '\n']).split('\t') {
        let time = |v: &str| v.parse::<i64>().ok().filter(|&t| crate::sane_time(t));
        match f.split_once('=')? {
            ("t", v) => t = Some(time(v)?),
            ("end", v) => end = Some(time(v)?),
            ("kind", v) => kind = Some(MarkKind::from_name(v)).filter(|k| !k.name().is_empty()),
            ("text", v) => text = v,
            _ => {}
        }
    }
    let mut m = Mark::new(t?, kind?).with_text(text);
    m.end = end;
    Some(m)
}

/// A parsed `M` answer. Later versions may add fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Marks {
    /// the daemon's clock, Unix seconds
    pub t: i64,
    /// in the order of their times
    pub marks: Vec<Mark>,
}

/// Append an `M` answer's text.
pub fn write(out: &mut String, t: i64, marks: &[Mark]) {
    let _ = write!(out, "t={t}\n\n");
    for m in marks {
        write_line(out, m);
    }
}

/// Read an `M` payload. Lines that do not read are left out, and marks
/// past [`MAX_MARKS`]; Err without a header.
pub fn parse(payload: &[u8]) -> Result<Marks, Corrupt> {
    let text = String::from_utf8_lossy(payload);
    let mut lines = text.lines();
    let mut t = None;
    for l in lines.by_ref().take_while(|l| !l.is_empty()) {
        if let Some(("t", v)) = l.split_once('=') {
            t = v.parse().ok();
        }
    }
    Ok(Marks { t: t.ok_or(Corrupt)?, marks: lines.filter_map(parse_line).take(MAX_MARKS).collect() })
}

/// A request (`m`) for the marks in `[start, stop)` (Unix seconds).
pub fn request_frame(b: &mut Vec<u8>, start: i64, stop: i64) {
    let at = begin(b, req::MARKS);
    b.i64le(start);
    b.i64le(stop);
    end(b, at);
}

/// Read an `m` payload: (start, stop).
pub fn decode_request(payload: &[u8]) -> Result<(i64, i64), Corrupt> {
    let mut r = Reader::new(payload);
    let range = (r.i64le()?, r.i64le()?);
    if r.rest() == 0 { Ok(range) } else { Err(Corrupt) }
}

/// A request (`w`) to keep `text` as a note on now.
pub fn add_frame(b: &mut Vec<u8>, text: &str) {
    crate::frame(b, req::ADD_MARK, clean_text(text).as_bytes());
}

/// Read a `w` payload: the text, cleaned. Err when it is not UTF-8, longer
/// than 4096 bytes, or nothing is left of it.
pub fn decode_add(payload: &[u8]) -> Result<String, Corrupt> {
    if payload.len() > MAX_SENT {
        return Err(Corrupt);
    }
    let s = clean_text(std::str::from_utf8(payload).map_err(|_| Corrupt)?);
    if s.is_empty() { Err(Corrupt) } else { Ok(s) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{check_request, err, split_frame};

    #[test]
    fn text_is_one_clean_line() {
        assert_eq!(clean_text(" a\tb\u{1b}[31m\u{9b}\u{202e}c\n"), "a b [31m  c");
        let long = clean_text(&"é".repeat(300));
        assert_eq!((long.len(), long.chars().count()), (MAX_TEXT, MAX_TEXT / 2));
        // Prepend one ASCII byte so a 2-byte UTF-8 char straddles the even MAX_TEXT boundary.
        let odd = clean_text(&format!("a{}", "é".repeat(MAX_TEXT)));
        assert_eq!((odd.len(), odd.chars().count()), (MAX_TEXT - 1, 1 + (MAX_TEXT - 1) / 2));
        assert_eq!(odd, format!("a{}", "é".repeat((MAX_TEXT - 1) / 2)));
        // Trailing whitespace exposed by truncation at MAX_TEXT is trimmed.
        let spaced = clean_text(&format!("{}   tail", "x".repeat(MAX_TEXT - 2)));
        assert_eq!(spaced, "x".repeat(MAX_TEXT - 2));
        let ctrl_edge = clean_text(&format!("{}\t\ntail", "x".repeat(MAX_TEXT - 1)));
        assert_eq!(ctrl_edge, "x".repeat(MAX_TEXT - 1));
        assert_eq!(clean_text("\n\t"), "");
    }

    #[test]
    fn lines_round_trip_and_bad_ones_are_left_out() {
        let m = Mark::new(5, MarkKind::Note).with_text("x=1 \"y\"");
        let mut s = String::new();
        write_line(&mut s, &m);
        assert_eq!(s, "t=5\tkind=note\ttext=x=1 \"y\"\n");
        assert_eq!(parse_line(&s), Some(m.clone()));
        for bad in ["", "t=5", "kind=note", "t=x\tkind=note", "t=5\tkind=", "t=5\tkind=note\tend=z", "t=9223372036854775807\tkind=note", "t=5\tnote"] {
            assert_eq!(parse_line(bad), None, "{bad}");
        }
        let got = parse(b"t=9\nlater=1\n\nt=5\tkind=note\tnew=2\ttext=x=1 \"y\"\nrubbish\nt=6\tkind=moon\n").unwrap();
        assert_eq!((got.t, got.marks.len()), (9, 2));
        assert_eq!((&got.marks[0], got.marks[1].kind.clone()), (&m, MarkKind::Other("moon".into())));
        assert!(parse(b"\nt=5\tkind=note\n").is_err());
    }

    #[test]
    fn requests_round_trip() {
        let mut b = Vec::new();
        request_frame(&mut b, 1, 2);
        let (ty, p) = split_frame(&b).unwrap();
        assert_eq!((check_request(ty, p), decode_request(p)), (Ok(()), Ok((1, 2))));
        assert_eq!(check_request(req::MARKS, &p[..15]), Err(err::CORRUPT));
        b.clear();
        request_frame(&mut b, 2, 2);
        assert_eq!(check_request(b[4], &b[5..]), Err(err::BAD_RANGE));
        b.clear();
        add_frame(&mut b, "new\nkernel");
        let (ty, p) = split_frame(&b).unwrap();
        assert_eq!((check_request(ty, p), decode_add(p)), (Ok(()), Ok("new kernel".to_string())));
        for bad in [&b"\n"[..], b"\xff", &[b'a'; 4097]] {
            assert_eq!(check_request(req::ADD_MARK, bad), Err(err::CORRUPT));
        }
    }

    #[test]
    fn a_span_overlaps_where_any_of_it_is() {
        let s = Mark::new(100, MarkKind::Suspend).with_end(200);
        assert!(s.overlaps(150, 160) && s.overlaps(200, 300) && s.overlaps(0, 101));
        assert!(!s.overlaps(0, 100) && !s.overlaps(201, 300));
        let p = Mark::new(100, MarkKind::Note);
        assert!(p.overlaps(100, 101) && !p.overlaps(101, 200) && !p.overlaps(0, 100));
    }
}
