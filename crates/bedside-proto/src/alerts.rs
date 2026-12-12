//! The alerts answer (`w` → `W`, text): the daemon's active alerts and its
//! recent ones that have cleared (docs/PROTOCOL.md, "Alerts").
//!
//! The first line is `t=<unix seconds>`, the daemon's time. Every other
//! line is one alert: tab-separated `key=value` fields in any order.
//! Unknown keys are ignored, so a newer daemon's answer reads fine; values
//! hold no tabs or newlines.
//!
//! | key | meaning |
//! |-----|---------|
//! | `state` | `active`, or `cleared` |
//! | `rule` | the rule's name in the daemon's config (`[alerts.rules]`) |
//! | `subject` | what it fired on: a series (`cpu`, `t.cpu`), a derived figure (`fs.root.free%`), `host.<name>.up`, `agents.cost.today` |
//! | `since` | when it fired, Unix seconds |
//! | `until` | when it cleared (cleared alerts only) |
//! | `value` | the value that fired it (absent when unknown) |
//! | `peak` | the furthest past the limit it went while active |
//! | `limit` | the rule's limit |
//! | `op` | the rule's comparison: `>`, `>=`, `<`, `<=` |
//! | `msg` | a one-line description |
//! | `notified` | `1` when its firing was notified (absent: not) |
//!
//! Active alerts come first, then cleared ones, newest first.
//!
//! ```
//! use bedside_proto::alerts::{self, Alert, State};
//!
//! let a = Alert { state: State::Active, rule: "hot".into(), subject: "t.cpu".into(), since: 1_800_000_000,
//!                 value: Some(91.0), limit: Some(90.0), op: ">".into(), msg: "t.cpu 91 > 90 for 5m".into(), ..Alert::default() };
//! let mut text = String::from("t=1800000300\n");
//! alerts::write_line(&mut text, &a);
//! let got = alerts::parse(text.as_bytes());
//! assert_eq!(got.t, 1_800_000_300);
//! assert_eq!(got.list, [a]);
//! assert_eq!(got.active().count(), 1);
//! ```

use std::fmt::Write as _;

/// Whether an alert holds now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// its condition holds (or has not yet held its clear condition long enough)
    #[default]
    Active,
    /// it has cleared
    Cleared,
}

impl State {
    /// The name on the wire.
    pub fn name(self) -> &'static str {
        match self {
            State::Active => "active",
            State::Cleared => "cleared",
        }
    }
}

/// One alert.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Alert {
    /// active or cleared
    pub state: State,
    /// the rule's name
    pub rule: String,
    /// what it fired on (a series or derived figure)
    pub subject: String,
    /// when it fired, Unix seconds
    pub since: i64,
    /// when it cleared (None while active)
    pub until: Option<i64>,
    /// the value that fired it
    pub value: Option<f64>,
    /// the furthest past the limit it went while active
    pub peak: Option<f64>,
    /// the rule's limit
    pub limit: Option<f64>,
    /// the comparison: `>`, `>=`, `<` or `<=`
    pub op: String,
    /// a one-line description
    pub msg: String,
    /// its firing was notified (desktop or command)
    pub notified: bool,
}

/// A parsed `W` answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Alerts {
    /// the daemon's time when it answered (0 when not sent)
    pub t: i64,
    /// active alerts first, then cleared ones, newest first
    pub list: Vec<Alert>,
}

impl Alerts {
    /// The alerts that hold now.
    pub fn active(&self) -> impl Iterator<Item = &Alert> {
        self.list.iter().filter(|a| a.state == State::Active)
    }
}

/// `s` with tabs, newlines and other control characters made spaces.
fn clean(s: &str, out: &mut String) {
    out.extend(s.chars().map(|c| if c.is_control() { ' ' } else { c }));
}

/// Append `a` as one line of a `W` answer (or of the daemon's history file).
pub fn write_line(out: &mut String, a: &Alert) {
    out.push_str("state=");
    out.push_str(a.state.name());
    out.push_str("\trule=");
    clean(&a.rule, out);
    out.push_str("\tsubject=");
    clean(&a.subject, out);
    let _ = write!(out, "\tsince={}", a.since);
    if let Some(u) = a.until {
        let _ = write!(out, "\tuntil={u}");
    }
    for (k, v) in [("value", a.value), ("peak", a.peak), ("limit", a.limit)] {
        if let Some(v) = v.filter(|v| v.is_finite()) {
            let _ = write!(out, "\t{k}={v}");
        }
    }
    if !a.op.is_empty() {
        out.push_str("\top=");
        clean(&a.op, out);
    }
    if a.notified {
        out.push_str("\tnotified=1");
    }
    out.push_str("\tmsg=");
    clean(&a.msg, out);
    out.push('\n');
}

/// Parse one alert line; None for a line that is not one (no `state`).
pub fn parse_line(line: &str) -> Option<Alert> {
    let mut a = Alert::default();
    let mut state = None;
    let num = |v: &str| v.parse::<f64>().ok().filter(|x| x.is_finite());
    for field in line.trim_end_matches(['\r', '\n']).split('\t') {
        let Some((k, v)) = field.split_once('=') else { continue };
        match k {
            "state" => {
                state = match v {
                    "active" => Some(State::Active),
                    "cleared" => Some(State::Cleared),
                    _ => None,
                }
            }
            "rule" => a.rule = v.to_string(),
            "subject" => a.subject = v.to_string(),
            "since" => a.since = v.parse().unwrap_or(0),
            "until" => a.until = v.parse().ok(),
            "value" => a.value = num(v),
            "peak" => a.peak = num(v),
            "limit" => a.limit = num(v),
            "op" => a.op = v.to_string(),
            "msg" => a.msg = v.to_string(),
            "notified" => a.notified = v == "1",
            _ => {}
        }
    }
    a.state = state?;
    Some(a)
}

/// Parse a `W` payload. Lines that are not alerts are skipped; bytes that
/// are not UTF-8 are replaced.
pub fn parse(payload: &[u8]) -> Alerts {
    let text = String::from_utf8_lossy(payload);
    let mut out = Alerts::default();
    for line in text.lines() {
        if let Some(t) = line.strip_prefix("t=") {
            out.t = t.trim().parse().unwrap_or(0);
        } else if let Some(a) = parse_line(line) {
            out.list.push(a);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_tolerance() {
        let a = Alert {
            state: State::Cleared,
            rule: "disk\tfull".into(),
            subject: "fs.root.free%".into(),
            since: 10,
            until: Some(20),
            value: Some(9.5),
            peak: Some(4.25),
            limit: Some(10.0),
            op: "<".into(),
            msg: "line\nbreak".into(),
            notified: true,
        };
        let mut s = String::new();
        write_line(&mut s, &a);
        assert_eq!(
            s,
            "state=cleared\trule=disk full\tsubject=fs.root.free%\tsince=10\tuntil=20\tvalue=9.5\tpeak=4.25\tlimit=10\top=<\tnotified=1\tmsg=line break\n"
        );
        let b = parse_line(&s).unwrap();
        assert_eq!((b.rule.as_str(), b.msg.as_str(), b.until, b.peak), ("disk full", "line break", Some(20), Some(4.25)));
        // unknown keys and junk lines are skipped, the order is free
        let p = parse(b"t=99\nnoise\nnew=1\tmsg=m\tstate=active\tsince=5\tvalue=nan\r\nstate=bogus\n");
        assert_eq!(p.t, 99);
        assert_eq!(p.list.len(), 1);
        assert_eq!((p.list[0].state, p.list[0].since, p.list[0].value, p.list[0].msg.as_str()), (State::Active, 5, None, "m"));
        assert_eq!(parse(b""), Alerts::default());
    }
}
