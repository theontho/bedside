//! An alert rule (`[alerts.rules]` in config.toml): one line,
//!
//! ```text
//! METRIC OP LIMIT [for DURATION] [clear [LEVEL] [for DURATION]]
//! ```
//!
//! `METRIC` is a series name or glob (`cpu`, `t.cpu`, `g*.t`), a derived
//! percentage (`fs.root.free%`, `fs.*.used%`, `mem.avail%`, `g0.mem%`), a
//! fleet host's reachability (`host.nas.up`, `host.*.up`: 1 or 0), or
//! today's coding-agent spend in USD (`agents.cost.today`,
//! `agents.claude.cost.today`). `OP` is `>`, `>=`, `<` or `<=`; `LIMIT` a
//! number (a `%` after it or a `$` before it is allowed and ignored).
//!
//! The alert fires when the condition has held for `for` (default: at once)
//! and clears when the value is back past the clear level (default: the
//! limit) and has stayed there for the clear's `for` (default: the rule's).
//!
//! Two metrics are conditions of their own, with no comparison:
//!
//! ```text
//! jobs.done | jobs.gpu.done
//! agents.waiting [for DURATION] | agents.KIND.waiting [for DURATION]
//! ```
//!
//! `jobs.done` is an event: an agent-coord job ended (`jobs.gpu.done`: one
//! that held the GPU lock or used the GPU). Each is notified and goes
//! straight to the history; nothing stays active. `agents.waiting` holds
//! while a coding-agent session waits for input (its process runs and its
//! turn has ended), one alert per session; `for` is how long it has
//! waited, counted from its log's last write, and it clears when the
//! session works again or ends. Neither takes `clear`.

/// The comparison of a rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Gt,
    Ge,
    Lt,
    Le,
}

impl Op {
    pub fn name(self) -> &'static str {
        match self {
            Op::Gt => ">",
            Op::Ge => ">=",
            Op::Lt => "<",
            Op::Le => "<=",
        }
    }
    fn holds(self, v: f64, lim: f64) -> bool {
        match self {
            Op::Gt => v > lim,
            Op::Ge => v >= lim,
            Op::Lt => v < lim,
            Op::Le => v <= lim,
        }
    }
    /// Above the limit is the alarming side.
    pub fn upward(self) -> bool {
        matches!(self, Op::Gt | Op::Ge)
    }
}

/// Where a rule's values come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// series whose names match the glob
    Series(String),
    /// a percentage of two series: the numerator's glob, its last name
    /// part, the denominator's candidates, and whether it is `100 − x`
    Ratio { num: String, part: &'static str, den: &'static [&'static str], invert: bool },
    /// `host.<glob>.up`: the `[hosts]` entries whose names match
    Host(String),
    /// `agents.cost.today` (None) or `agents.<glob>.cost.today`
    AgentCost(Option<String>),
    /// `jobs.done`, or `jobs.gpu.done` (gpu: only jobs that used the GPU)
    JobDone { gpu: bool },
    /// `agents.waiting` (None) or `agents.<glob>.waiting`
    AgentWaiting(Option<String>),
}

impl Source {
    /// A condition of its own (`jobs.done`, `agents.waiting`): no
    /// comparison or `clear`.
    pub fn is_condition(&self) -> bool {
        matches!(self, Source::JobDone { .. } | Source::AgentWaiting(_))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub name: String,
    /// the metric as written
    pub metric: String,
    pub source: Source,
    pub op: Op,
    pub limit: f64,
    /// seconds the condition must hold before it fires
    pub for_s: i64,
    /// the level it must be back past to clear (None: the limit)
    pub clear: Option<f64>,
    /// seconds the clear condition must hold
    pub clear_for: i64,
}

impl Rule {
    pub fn fires(&self, v: f64) -> bool {
        self.op.holds(v, self.limit)
    }

    /// The value is back on the clear side.
    pub fn clear_ok(&self, v: f64) -> bool {
        match self.clear {
            None => !self.fires(v),
            // never while it still fires (`>= 90 clear 90` at 90)
            Some(c) if self.op.upward() => v <= c && !self.fires(v),
            Some(c) => v >= c && !self.fires(v),
        }
    }

    /// `v` is further past the limit than `w`.
    pub fn worse(&self, v: f64, w: f64) -> bool {
        if self.op.upward() { v > w } else { v < w }
    }

    pub fn uses_hosts(&self) -> bool {
        matches!(self.source, Source::Host(_))
    }

    pub fn uses_agents(&self) -> bool {
        matches!(self.source, Source::AgentCost(_))
    }

    pub fn uses_waiting(&self) -> bool {
        matches!(self.source, Source::AgentWaiting(_))
    }

    pub fn uses_jobs(&self) -> bool {
        matches!(self.source, Source::JobDone { .. })
    }
}

/// Derived percentages: the name part after the last `.` (before the `%`),
/// the numerator's part, the denominator's candidates, and whether the
/// figure is 100 minus the ratio.
const DERIVED: [(&str, &str, &[&str], bool); 6] = [
    ("used", "used", &["size", "total"], false),
    ("free", "used", &["size", "total"], true),
    ("avail", "avail", &["total"], false),
    ("mem", "mem", &["memt"], false),
    ("vram", "vram", &["vramt"], false),
    ("gtt", "gtt", &["gttt"], false),
];

fn source_of(metric: &str) -> Result<Source, String> {
    if let Some(h) = metric.strip_prefix("host.").and_then(|m| m.strip_suffix(".up")) {
        if h.is_empty() {
            return Err(format!("'{metric}': want host.NAME.up"));
        }
        return Ok(Source::Host(h.to_string()));
    }
    if metric == "agents.cost.today" {
        return Ok(Source::AgentCost(None));
    }
    if let Some(k) = metric.strip_prefix("agents.").and_then(|m| m.strip_suffix(".cost.today")) {
        return Ok(Source::AgentCost(Some(k.to_string())));
    }
    match metric {
        "jobs.done" => return Ok(Source::JobDone { gpu: false }),
        "jobs.gpu.done" => return Ok(Source::JobDone { gpu: true }),
        "agents.waiting" => return Ok(Source::AgentWaiting(None)),
        _ => {}
    }
    if let Some(k) = metric.strip_prefix("agents.").and_then(|m| m.strip_suffix(".waiting")) {
        return Ok(Source::AgentWaiting(Some(k.to_string())));
    }
    if let Some(base) = metric.strip_suffix('%') {
        let (pre, part) = base.rsplit_once('.').ok_or_else(|| format!("'{metric}': a percentage needs a series prefix, such as fs.root.free%"))?;
        let Some(&(_, num, den, invert)) = DERIVED.iter().find(|d| d.0 == part) else {
            return Err(format!("'{metric}': no such percentage (want .used%, .free%, .avail%, .mem%, .vram% or .gtt%)"));
        };
        return Ok(Source::Ratio { num: format!("{pre}.{num}"), part: num, den, invert });
    }
    Ok(Source::Series(metric.to_string()))
}

fn number(s: &str) -> Option<f64> {
    let s = s.strip_prefix('$').unwrap_or(s);
    let s = s.strip_suffix('%').unwrap_or(s);
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn duration(w: Option<&str>) -> Result<i64, String> {
    let w = w.ok_or("'for' needs a duration, such as 5m")?;
    crate::sys::parse_duration(w).filter(|d| (0..=30 * 86400).contains(d)).ok_or_else(|| format!("bad duration '{w}' (want 30s, 5m, 2h; at most 30d)"))
}

/// `jobs.done` and `agents.waiting [for DURATION]`, after the metric. As
/// a rule: `agents.waiting for 2m` is "seconds waited >= 120" (the value
/// is -1 while the session does not wait), fired and cleared at once;
/// `jobs.done` fires once per job (its value: the job's run time).
fn condition(name: &str, metric: &str, source: Source, rest: &str) -> Result<Rule, String> {
    let mut words = rest.split_whitespace();
    let mut wait = 0;
    match words.next() {
        None => {}
        Some("for") if matches!(source, Source::AgentWaiting(_)) => wait = duration(words.next())?,
        Some(w) if w.starts_with(['<', '>', '=']) => {
            let form = if matches!(source, Source::AgentWaiting(_)) { " [for DURATION]" } else { "" };
            return Err(format!("{metric} takes no comparison: want '{metric}{form}'"));
        }
        Some(w) => return Err(format!("unexpected '{w}' after {metric}")),
    }
    if let Some(w) = words.next() {
        return Err(format!("unexpected '{w}' after {metric}"));
    }
    let limit = if matches!(source, Source::JobDone { .. }) { 0.0 } else { wait as f64 };
    Ok(Rule { name: name.to_string(), metric: metric.to_string(), source, op: Op::Ge, limit, for_s: 0, clear: None, clear_for: 0 })
}

/// Parse one rule; errors say what is wrong with it.
pub fn parse(name: &str, text: &str) -> Result<Rule, String> {
    let err = |m: String| format!("alert rule {name}: {m}");
    let t = text.trim();
    let end = t.find(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '=').unwrap_or(t.len());
    let metric = &t[..end];
    if metric.is_empty() {
        return Err(err(format!("'{text}': want METRIC OP LIMIT [for DURATION] [clear [LEVEL] [for DURATION]]")));
    }
    let rest = t[end..].trim_start();
    let source = source_of(metric).map_err(err)?;
    if source.is_condition() {
        return condition(name, metric, source, rest).map_err(err);
    }
    let (op, rest) = if let Some(r) = rest.strip_prefix(">=") {
        (Op::Ge, r)
    } else if let Some(r) = rest.strip_prefix("<=") {
        (Op::Le, r)
    } else if let Some(r) = rest.strip_prefix('>') {
        (Op::Gt, r)
    } else if let Some(r) = rest.strip_prefix('<') {
        (Op::Lt, r)
    } else {
        return Err(err(format!("'{text}': want >, >=, < or <= after {metric}")));
    };
    let mut words = rest.split_whitespace().peekable();
    let limit = words.next().and_then(number).ok_or_else(|| err(format!("'{text}': want a number after {}", op.name())))?;
    let mut rule = Rule { name: name.to_string(), metric: metric.to_string(), source, op, limit, for_s: 0, clear: None, clear_for: -1 };
    while let Some(w) = words.next() {
        match w {
            "for" if rule.clear_for < 0 && rule.clear.is_none() => rule.for_s = duration(words.next()).map_err(err)?,
            "clear" => {
                if let Some(v) = words.peek().and_then(|w| number(w)) {
                    words.next();
                    let wrong = if op.upward() { v > limit } else { v < limit };
                    if wrong {
                        return Err(err(format!("clear {v} is on the firing side of {} {limit}", op.name())));
                    }
                    rule.clear = Some(v);
                }
                if words.peek() == Some(&"for") {
                    words.next();
                    rule.clear_for = duration(words.next()).map_err(err)?;
                }
            }
            w => return Err(err(format!("unexpected '{w}' in '{text}'"))),
        }
    }
    if rule.clear_for < 0 {
        rule.clear_for = rule.for_s;
    }
    Ok(rule)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_parse() {
        let r = parse("busy", "cpu > 90 for 5m clear 80").unwrap();
        assert_eq!((r.op, r.limit, r.for_s, r.clear, r.clear_for), (Op::Gt, 90.0, 300, Some(80.0), 300));
        assert_eq!(r.source, Source::Series("cpu".into()));
        assert!(r.fires(90.5) && !r.fires(90.0) && !r.clear_ok(85.0) && r.clear_ok(80.0));
        let r = parse("disk", "fs.*.free%<10% clear 15 for 1m").unwrap();
        assert_eq!(r.source, Source::Ratio { num: "fs.*.used".into(), part: "used", den: &["size", "total"], invert: true });
        assert_eq!((r.op, r.limit, r.for_s, r.clear, r.clear_for), (Op::Lt, 10.0, 0, Some(15.0), 60));
        assert!(r.worse(3.0, 5.0));
        let r = parse("x", "host.*.up < 1 for 2m").unwrap();
        assert_eq!((r.source.clone(), r.clear_for), (Source::Host("*".into()), 120));
        assert!(r.uses_hosts());
        assert_eq!(parse("x", "agents.cost.today >= $20").unwrap().source, Source::AgentCost(None));
        assert_eq!(parse("x", "agents.claude.cost.today > 5").unwrap().source, Source::AgentCost(Some("claude".into())));
        assert_eq!(parse("x", "g0.mem% >= 95").unwrap().source, Source::Ratio { num: "g0.mem".into(), part: "mem", den: &["memt"], invert: false });
        // the default clear is "no longer firing"
        let r = parse("b", "batt <= 10").unwrap();
        assert!(r.clear_ok(10.5) && !r.clear_ok(10.0));
        let r = parse("b", "cpu >= 90 clear 90").unwrap();
        assert!(r.fires(90.0) && !r.clear_ok(90.0) && r.clear_ok(89.9));
        // conditions of their own
        let r = parse("w", "agents.waiting for 2m").unwrap();
        assert_eq!((r.source.clone(), r.op, r.limit, r.for_s, r.clear), (Source::AgentWaiting(None), Op::Ge, 120.0, 0, None));
        assert!(r.uses_waiting() && !r.fires(-1.0) && !r.fires(119.0) && r.fires(120.0) && r.clear_ok(-1.0));
        let r = parse("w", " agents.claude.waiting ").unwrap();
        assert_eq!((r.source, r.limit), (Source::AgentWaiting(Some("claude".into())), 0.0));
        let r = parse("j", "jobs.done").unwrap();
        assert_eq!(r.source, Source::JobDone { gpu: false });
        assert!(r.uses_jobs());
        assert_eq!(parse("j", "jobs.gpu.done").unwrap().source, Source::JobDone { gpu: true });
        for (bad, want) in [
            ("jobs.done for 5m", "unexpected 'for'"),
            ("jobs.done > 1", "takes no comparison: want 'jobs.done'"),
            ("agents.waiting > 60", "want 'agents.waiting [for DURATION]'"),
            ("agents.waiting for", "needs a duration"),
            ("agents.waiting for 2m clear", "unexpected 'clear'"),
            ("agents.waiting soon", "unexpected 'soon'"),
        ] {
            let e = parse("r", bad).unwrap_err();
            assert!(e.starts_with("alert rule r: ") && e.contains(want), "{bad}: {e}");
        }
        for (bad, want) in [
            ("", "want METRIC"),
            ("cpu 90", "want >, >="),
            ("cpu > lots", "want a number"),
            ("cpu > 90 for", "needs a duration"),
            ("cpu > 90 for 5x", "bad duration"),
            ("cpu > 90 clear 95", "firing side"),
            ("cpu > 90 soon", "unexpected 'soon'"),
            ("mem.x% > 3", "no such percentage"),
            ("host..up < 1", "host.NAME.up"),
        ] {
            let e = parse("r", bad).unwrap_err();
            assert!(e.starts_with("alert rule r: ") && e.contains(want), "{bad}: {e}");
        }
    }
}
