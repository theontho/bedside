//! Alerts (the `alerts` feature; README "Alerts"): rules from
//! `[alerts.rules]` evaluated by the daemon on every sample, with a
//! duration the condition must hold and a clear level (hysteresis). An
//! alert that fires or clears is logged, kept in a bounded history file
//! under the data directory (`alerts`, which survives restarts), offered to
//! clients (`w` → `W`, info `alerts=1`) and notified: a desktop
//! notification and the `[alerts] command` hook, rate limited per alert and
//! per hour, and not at all in quiet hours.
//!
//! Nothing here runs unless rules are configured: the daemon builds no
//! engine then (`features::alerts_engine`).
pub mod notify;
pub mod rule;

use crate::config::{self, Config, Host};
use crate::elog;
use crate::features::AgentsTracker;
use crate::proto::alerts::{self as wire, Alert, State};
use crate::series::{MISSING, Registry, Sample, glob_match};
use crate::sys;
use notify::{Event, Notifier};
use rule::{Rule, Source};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The history file under the data directory.
pub const FILE: &str = "alerts";
const HEADER: &str = "# bedside alerts: active, then cleared (newest first)\n";
/// A gap between samples longer than this, or three sampling intervals
/// when that is longer (a suspend), restarts every rule's `for` timer.
const GAP_S: i64 = 120;
/// Longest rule name, subject and message kept (the history file and the
/// `W` answer stay far below a frame's 16 MiB: at most 1000 cleared
/// alerts of at most about 1.5 KiB each).
const MAX_TEXT: usize = 512;
/// Active alerts read from the file whose series has not come back within
/// this long after the start are cleared.
const RESTORE_GRACE_S: i64 = 600;
/// How often today's agent spend is summed again.
const AGENTS_EVERY_S: i64 = 30;

struct Active {
    since: i64,
    value: f64,
    peak: f64,
    msg: String,
    notified: bool,
}

#[derive(Default)]
struct Inst {
    /// the condition has held since
    pending: Option<i64>,
    /// the clear condition has held since
    clearing: Option<i64>,
    active: Option<Active>,
    /// the last fire that was notified (rate limit)
    last_notified: Option<i64>,
}

enum Src {
    Series(u32),
    Ratio {
        num: u32,
        den: u32,
        invert: bool,
    },
    Host(usize),
    /// None: all kinds
    Agent(Option<&'static str>),
}

struct Target {
    subject: String,
    src: Src,
    inst: Inst,
}

struct RuleState {
    rule: Rule,
    targets: Vec<Target>,
}

enum Change {
    None,
    Fired(f64),
    Cleared(f64),
}

/// One step of an instance at sample time `t` with value `v`.
fn step(r: &Rule, i: &mut Inst, v: Option<f64>, t: i64) -> Change {
    let Some(v) = v else {
        // no data: nothing moves, an active alert stays
        i.pending = None;
        i.clearing = None;
        return Change::None;
    };
    match &mut i.active {
        None => {
            if !r.fires(v) {
                i.pending = None;
                return Change::None;
            }
            let since = *i.pending.get_or_insert(t);
            if t - since >= r.for_s {
                i.pending = None;
                return Change::Fired(v);
            }
        }
        Some(a) => {
            if r.fires(v) && r.worse(v, a.peak) {
                a.peak = v;
            }
            if !r.clear_ok(v) {
                i.clearing = None;
                return Change::None;
            }
            let since = *i.clearing.get_or_insert(t);
            if t - since >= r.clear_for {
                i.clearing = None;
                return Change::Cleared(v);
            }
        }
    }
    Change::None
}

/// A number for messages: at most two decimals, no trailing zeros.
pub fn fmt_num(v: f64) -> String {
    let s = if v.abs() >= 100.0 { format!("{v:.0}") } else { format!("{v:.2}") };
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

/// "5m", "90s", "2h", "1h30m".
pub fn fmt_dur(s: i64) -> String {
    match s {
        s if s < 60 || (s < 600 && s % 60 != 0) => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s % 3600 == 0 || s >= 86400 => format!("{}h", s / 3600),
        s => format!("{}h{}m", s / 3600, s % 3600 / 60),
    }
}

fn fire_msg(r: &Rule, subject: &str, v: f64) -> String {
    let dur = if r.for_s > 0 { format!(" for {}", fmt_dur(r.for_s)) } else { String::new() };
    match &r.source {
        Source::Host(_) => format!("{} is not answering{dur}", subject.trim_start_matches("host.").trim_end_matches(".up")),
        Source::AgentCost(_) => format!("{subject} ${} {} ${}", fmt_num(v), r.op.name(), fmt_num(r.limit)),
        _ => format!("{subject} {} {} {}{dur}", fmt_num(v), r.op.name(), fmt_num(r.limit)),
    }
}

fn clear_msg(r: &Rule, subject: &str, v: f64, a: &Active, t: i64) -> String {
    let after = fmt_dur((t - a.since).max(0));
    match &r.source {
        Source::Host(_) => format!("{} is answering again after {after}", subject.trim_start_matches("host.").trim_end_matches(".up")),
        _ => format!("{subject} back to {} after {after} (worst {})", fmt_num(v), fmt_num(a.peak)),
    }
}

/// `t` is in the quiet hours `q` (minutes of the local day, from-to).
pub fn in_quiet(q: Option<(u32, u32)>, t: i64) -> bool {
    let Some((a, b)) = q else { return false };
    let tm = sys::local_tm(t);
    let m = tm.hour * 60 + tm.min;
    if a <= b { (a..b).contains(&m) } else { m >= a || m < b }
}

/// Reachability of the `[hosts]`, checked on a thread of its own: connect,
/// authenticate, ask for the info. None until first checked.
struct HostChecker {
    up: Arc<Mutex<Vec<Option<bool>>>>,
}

impl HostChecker {
    fn start(hosts: Vec<Host>, every_s: i64) -> io::Result<HostChecker> {
        let up = Arc::new(Mutex::new(vec![None; hosts.len()]));
        let shared = up.clone();
        std::thread::Builder::new().name("alerts-hosts".into()).spawn(move || {
            let mut auth_logged = vec![false; hosts.len()];
            while !crate::daemon::stopping() {
                for (i, h) in hosts.iter().enumerate() {
                    let ok = check_host(h, &mut auth_logged[i]);
                    if let Ok(mut v) = shared.lock() {
                        v[i] = Some(ok);
                    }
                }
                for _ in 0..every_s {
                    if crate::daemon::stopping() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            }
        })?;
        Ok(HostChecker { up })
    }
}

/// The host answers; one that refuses our token answers too (said once).
fn check_host(h: &Host, auth_logged: &mut bool) -> bool {
    match crate::auth::open(&h.addr, &h.token, 3000) {
        Ok(mut cn) => {
            let mut b = Vec::new();
            crate::proto::simple(&mut b, crate::proto::req::INFO);
            cn.request(&b, crate::proto::resp::INFO, crate::proto::ms(5000)).is_ok()
        }
        Err(crate::proto::ConnError::Auth(e)) => {
            if !*auth_logged {
                elog!("alerts: host {} refused our token ({}); counted as up", h.name, crate::proto::why(&e));
                *auth_logged = true;
            }
            true
        }
        Err(_) => false,
    }
}

pub struct Engine {
    rules: Vec<RuleState>,
    opts: config::Alerts,
    host: String,
    dir: PathBuf,
    notifier: Notifier,
    /// registry generation the series targets were made for
    generation: Option<u32>,
    host_names: Vec<String>,
    hosts: Option<HostChecker>,
    host_up: Vec<Option<bool>>,
    /// today's agent spend per kind, and when it was summed (None: agents off)
    agent_costs: Option<Vec<(&'static str, f64)>>,
    agent_costs_t: i64,
    /// cleared alerts, newest first
    history: VecDeque<Alert>,
    /// active alerts from the file not yet matched to a rule's subject
    restored: Vec<Alert>,
    restored_until: i64,
    /// notification times in the last hour
    sent: VecDeque<i64>,
    capped_logged: bool,
    dirty: bool,
    last_t: i64,
    /// a gap over this restarts the timers
    gap_s: i64,
}

impl Engine {
    /// The engine for `cfg`'s rules (None when none parse, which config
    /// loading has already refused).
    pub fn new(cfg: &Config) -> Option<Engine> {
        let rules: Vec<RuleState> = cfg
            .alerts
            .rules
            .iter()
            .filter_map(|(n, t)| rule::parse(n, t).map_err(|e| elog!("{e}")).ok())
            .map(|rule| RuleState { rule, targets: Vec::new() })
            .collect();
        if rules.is_empty() {
            return None;
        }
        let mut e = Engine {
            rules,
            opts: cfg.alerts.clone(),
            host: sys::hostname(),
            dir: cfg.data_dir.clone(),
            notifier: Notifier::new(&cfg.alerts.command, cfg.alerts.desktop),
            generation: None,
            host_names: cfg.hosts.iter().map(|h| h.name.clone()).collect(),
            hosts: None,
            host_up: Vec::new(),
            agent_costs: None,
            agent_costs_t: i64::MIN,
            history: VecDeque::new(),
            restored: Vec::new(),
            restored_until: sys::now() + RESTORE_GRACE_S,
            sent: VecDeque::new(),
            capped_logged: false,
            dirty: false,
            last_t: 0,
            gap_s: GAP_S.max(3 * cfg.interval as i64),
        };
        e.load(sys::now());
        if e.rules.iter().any(|r| r.rule.uses_hosts()) && !cfg.hosts.is_empty() {
            e.host_up = vec![None; cfg.hosts.len()];
            match HostChecker::start(cfg.hosts.clone(), cfg.alerts.host_check) {
                Ok(h) => e.hosts = Some(h),
                Err(err) => elog!("alerts: cannot start the host checks: {err}"),
            }
            for ri in 0..e.rules.len() {
                let Source::Host(pat) = &e.rules[ri].rule.source else { continue };
                let pat = pat.clone();
                for (hi, name) in e.host_names.clone().iter().enumerate() {
                    if glob_match(pat.as_bytes(), name.as_bytes()) {
                        e.add_target(ri, format!("host.{name}.up"), Src::Host(hi));
                    }
                }
            }
        }
        for ri in 0..e.rules.len() {
            if matches!(e.rules[ri].rule.source, Source::AgentCost(None)) {
                e.add_target(ri, "agents.cost.today".into(), Src::Agent(None));
            }
        }
        elog!(
            "alerts: {} rule(s); notifications: {}",
            e.rules.len(),
            match (e.opts.desktop && e.notifier.sends(), e.opts.command.is_empty()) {
                (true, true) => "desktop",
                (true, false) => "desktop and command",
                (false, false) => "command",
                (false, true) => "none (log only)",
            }
        );
        Some(e)
    }

    /// A target for `subject` of rule `ri`, unless it has one; an active
    /// alert read from the file continues on it.
    fn add_target(&mut self, ri: usize, subject: String, src: Src) {
        if self.rules[ri].targets.iter().any(|t| t.subject == subject) {
            return;
        }
        let mut inst = Inst::default();
        let name = &self.rules[ri].rule.name;
        if let Some(k) = self.restored.iter().position(|a| a.rule == *name && a.subject == subject) {
            let a = self.restored.remove(k);
            let v = a.value.unwrap_or(f64::NAN);
            // its firing is not notified again; its clear only if the firing was
            inst.active = Some(Active { since: a.since, value: v, peak: a.peak.unwrap_or(v), msg: a.msg, notified: a.notified });
            inst.last_notified = Some(a.since);
        }
        self.rules[ri].targets.push(Target { subject, src, inst });
    }

    /// Targets for series that match, made again when series are added.
    fn add_series_targets(&mut self, reg: &Registry) {
        for ri in 0..self.rules.len() {
            match self.rules[ri].rule.source.clone() {
                Source::Series(pat) => {
                    for (id, s) in reg.list.iter().enumerate() {
                        if glob_match(pat.as_bytes(), s.name.as_bytes()) {
                            self.add_target(ri, s.name.clone(), Src::Series(id as u32));
                        }
                    }
                }
                Source::Ratio { num, part, den, invert } => {
                    for (id, s) in reg.list.iter().enumerate() {
                        if !glob_match(num.as_bytes(), s.name.as_bytes()) {
                            continue;
                        }
                        let Some(pre) = s.name.strip_suffix(part).and_then(|p| p.strip_suffix('.')) else { continue };
                        let Some(d) = den.iter().find_map(|d| reg.find(&format!("{pre}.{d}"))) else { continue };
                        let subject = format!("{pre}.{}%", self.rules[ri].rule.metric.rsplit_once('.').map_or("", |m| m.1).trim_end_matches('%'));
                        self.add_target(ri, subject, Src::Ratio { num: id as u32, den: d, invert });
                    }
                }
                _ => {}
            }
        }
    }

    fn refresh_agents(&mut self, t: i64, agents: Option<&AgentsTracker>) {
        if !self.rules.iter().any(|r| r.rule.uses_agents()) || t.saturating_sub(self.agent_costs_t) < AGENTS_EVERY_S {
            return;
        }
        self.agent_costs_t = t;
        self.agent_costs = agents.map(|a| a.cost_today(t));
        let kinds: Vec<&'static str> = self.agent_costs.iter().flatten().map(|(k, _)| *k).collect();
        for ri in 0..self.rules.len() {
            let Source::AgentCost(Some(pat)) = &self.rules[ri].rule.source else { continue };
            let pat = pat.clone();
            for k in &kinds {
                if glob_match(pat.as_bytes(), k.as_bytes()) {
                    self.add_target(ri, format!("agents.{k}.cost.today"), Src::Agent(Some(k)));
                }
            }
        }
    }

    /// Evaluate every rule on the sample at `t`.
    pub fn tick(&mut self, t: i64, reg: &Registry, sample: &Sample, agents: Option<&AgentsTracker>) {
        self.notifier.reap();
        if self.generation != Some(reg.generation) {
            self.generation = Some(reg.generation);
            self.add_series_targets(reg);
        }
        self.refresh_agents(t, agents);
        if let Some(h) = &self.hosts
            && let Ok(v) = h.up.lock()
        {
            self.host_up.clone_from(&v);
        }
        if self.last_t != 0 && (t - self.last_t > self.gap_s || t < self.last_t) {
            for r in &mut self.rules {
                for tg in &mut r.targets {
                    tg.inst.pending = None;
                    tg.inst.clearing = None;
                }
            }
        }
        self.last_t = t;
        for ri in 0..self.rules.len() {
            for ti in 0..self.rules[ri].targets.len() {
                let v = value(&self.rules[ri].targets[ti].src, reg, sample, &self.host_up, self.agent_costs.as_deref());
                let rs = &mut self.rules[ri];
                match step(&rs.rule, &mut rs.targets[ti].inst, v, t) {
                    Change::None => {}
                    Change::Fired(v) => self.fire(ri, ti, v, t),
                    Change::Cleared(v) => self.clear(ri, ti, v, t),
                }
            }
        }
        if !self.restored.is_empty() && sys::now() >= self.restored_until {
            for mut a in std::mem::take(&mut self.restored) {
                a.state = State::Cleared;
                a.until = Some(t);
                a.msg.push_str(" (no data since the restart)");
                self.push_history(a);
            }
        }
        if self.dirty {
            self.save();
        }
    }

    /// A notification may go out at `t`: not in quiet hours, and under the
    /// hourly cap.
    fn may_notify(&mut self, t: i64) -> bool {
        if !self.notifier.sends() || in_quiet(self.opts.quiet, t) {
            return false;
        }
        while self.sent.front().is_some_and(|&s| s <= t - 3600) {
            self.sent.pop_front();
        }
        if self.sent.len() >= self.opts.max_per_hour as usize {
            if !self.capped_logged {
                elog!("alerts: {} notifications in the last hour; holding the rest back", self.sent.len());
                self.capped_logged = true;
            }
            return false;
        }
        self.capped_logged = false;
        true
    }

    /// The notification of target `ti` of rule `ri`, `state` at `t`.
    fn event(&self, ri: usize, ti: usize, state: &'static str, t: i64) -> Event {
        let r = &self.rules[ri].rule;
        Event {
            state,
            host: self.host.clone(),
            rule: r.name.clone(),
            subject: self.rules[ri].targets[ti].subject.clone(),
            value: None,
            limit: r.limit,
            op: r.op.name(),
            since: t,
            t,
            msg: String::new(),
        }
    }

    fn fire(&mut self, ri: usize, ti: usize, v: f64, t: i64) {
        let msg = fire_msg(&self.rules[ri].rule, &self.rules[ri].targets[ti].subject, v);
        elog!("alert {}: {msg}", self.rules[ri].rule.name);
        let gap_ok = self.rules[ri].targets[ti].inst.last_notified.is_none_or(|l| t - l >= self.opts.min_gap);
        let notify = gap_ok && self.may_notify(t);
        if notify {
            self.sent.push_back(t);
            let ev = Event { value: Some(v), msg: msg.clone(), ..self.event(ri, ti, "fired", t) };
            self.notifier.send(&ev);
            self.rules[ri].targets[ti].inst.last_notified = Some(t);
        }
        self.rules[ri].targets[ti].inst.active = Some(Active { since: t, value: v, peak: v, msg, notified: notify });
        self.dirty = true;
    }

    fn clear(&mut self, ri: usize, ti: usize, v: f64, t: i64) {
        let Some(a) = self.rules[ri].targets[ti].inst.active.take() else { return };
        let r = &self.rules[ri].rule;
        let msg = clear_msg(r, &self.rules[ri].targets[ti].subject, v, &a, t);
        elog!("alert {} cleared: {msg}", r.name);
        if a.notified && self.opts.notify_clear && self.may_notify(t) {
            self.sent.push_back(t);
            let ev = Event { value: Some(v), since: a.since, msg: msg.clone(), ..self.event(ri, ti, "cleared", t) };
            self.notifier.send(&ev);
        }
        let mut al = self.alert_of(ri, ti, &a);
        al.state = State::Cleared;
        al.until = Some(t);
        al.msg = format!("{}; {msg}", a.msg);
        self.push_history(al);
        self.dirty = true;
    }

    fn alert_of(&self, ri: usize, ti: usize, a: &Active) -> Alert {
        let r = &self.rules[ri].rule;
        Alert {
            state: State::Active,
            rule: r.name.clone(),
            subject: self.rules[ri].targets[ti].subject.clone(),
            since: a.since,
            until: None,
            value: Some(a.value).filter(|v| v.is_finite()),
            peak: Some(a.peak).filter(|v| v.is_finite()),
            limit: Some(r.limit),
            op: r.op.name().to_string(),
            msg: a.msg.clone(),
            notified: a.notified,
        }
    }

    fn push_history(&mut self, a: Alert) {
        self.history.push_front(a);
        self.history.truncate(self.opts.history);
        self.dirty = true;
    }

    /// The active alerts, newest first.
    fn active(&self) -> Vec<Alert> {
        let mut v: Vec<Alert> = Vec::new();
        for (ri, r) in self.rules.iter().enumerate() {
            for (ti, tg) in r.targets.iter().enumerate() {
                if let Some(a) = &tg.inst.active {
                    v.push(self.alert_of(ri, ti, a));
                }
            }
        }
        v.extend(self.restored.iter().cloned());
        v.sort_by_key(|a| std::cmp::Reverse(a.since));
        v
    }

    /// The `W` answer: the time, the active alerts, the cleared ones.
    pub fn write_answer(&self, out: &mut String, now: i64) {
        let _ = writeln!(out, "t={now}");
        self.write_list(out);
    }

    fn write_list(&self, out: &mut String) {
        for a in self.active().iter().chain(self.history.iter()) {
            if a.rule.len() + a.subject.len() + a.msg.len() > 3 * MAX_TEXT {
                let mut b = a.clone();
                for s in [&mut b.rule, &mut b.subject, &mut b.msg] {
                    let n = sys::str_prefix(s, MAX_TEXT).len();
                    s.truncate(n);
                }
                wire::write_line(out, &b);
            } else {
                wire::write_line(out, a);
            }
        }
    }

    fn save(&mut self) {
        let mut s = String::from(HEADER);
        self.write_list(&mut s);
        match sys::write_atomic(&self.dir, FILE, s.as_bytes()) {
            Ok(()) => self.dirty = false,
            Err(e) => {
                elog!("alerts: cannot write {}: {e}", self.dir.join(FILE).display());
                // not again every tick
                self.dirty = false;
            }
        }
    }

    /// Read the history file: cleared alerts into the history, active ones
    /// to continue (their rule is gone: cleared now).
    fn load(&mut self, now: i64) {
        let Ok(b) = sys::read_file(self.dir.join(FILE), 16 << 20) else { return };
        let mut removed = Vec::new();
        for a in read_alerts(&String::from_utf8_lossy(&b)) {
            match a.state {
                State::Active if self.rules.iter().any(|r| r.rule.name == a.rule) => self.restored.push(a),
                State::Active => {
                    let mut a = a;
                    a.state = State::Cleared;
                    a.until = Some(now);
                    a.msg.push_str(" (its rule was removed)");
                    removed.push(a);
                    self.dirty = true;
                }
                State::Cleared => self.history.push_back(a),
            }
        }
        // newest first, as written; those cleared now before them
        self.history.make_contiguous().sort_by_key(|a| std::cmp::Reverse(a.until));
        for a in removed {
            self.history.push_front(a);
        }
        self.history.truncate(self.opts.history);
    }

    pub fn shutdown(&mut self) {
        // peaks moved since the last write
        self.save();
        self.notifier.shutdown();
    }
}

fn value(src: &Src, reg: &Registry, s: &Sample, host_up: &[Option<bool>], agent_costs: Option<&[(&'static str, f64)]>) -> Option<f64> {
    let real = |id: u32| {
        let v = s.get(id);
        (v != MISSING && (id as usize) < reg.count()).then(|| v as f64 / reg.get(id).scale.max(1) as f64)
    };
    match *src {
        Src::Series(id) => real(id),
        Src::Ratio { num, den, invert } => {
            let (n, d) = (real(num)?, real(den)?);
            if d <= 0.0 {
                return None;
            }
            let p = 100.0 * n / d;
            Some(if invert { 100.0 - p } else { p })
        }
        Src::Host(i) => host_up.get(i).copied().flatten().map(|up| if up { 1.0 } else { 0.0 }),
        Src::Agent(k) => {
            let c = agent_costs?;
            Some(c.iter().filter(|(n, _)| k.is_none_or(|k| k == *n)).map(|(_, v)| v).sum())
        }
    }
}

/// The alerts of a history file (or `W` answer) text.
pub fn read_alerts(text: &str) -> Vec<Alert> {
    text.lines().filter(|l| !l.starts_with('#')).filter_map(wire::parse_line).collect()
}

// ---------------------------------------------------------------- `bedside alerts`

/// `bedside alerts [--host H] [--json]`: the daemon's active and recent
/// alerts; without a daemon, the history file.
pub fn report(cfg: &Config, host: Option<&str>, json: bool) -> io::Result<()> {
    let mut src = crate::report::Source::open(cfg, host)?;
    // a host's collector copy has no alerts: not this machine's file
    src.not_copy("alerts")?;
    let label = src.get("host").unwrap_or("?").to_string();
    let serves = src.get("alerts") == Some("1");
    let (alerts, label, offline) = match src.conn.as_mut() {
        Some(cn) => {
            if !serves {
                let what = if cfg!(feature = "alerts") { "has no alert rules ([alerts.rules] in its config.toml)" } else { "has no alerts" };
                return crate::report::write_out(&if json { "{\"alerts\":[],\"rules\":false}\n".to_string() } else { format!("{label} {what}\n") });
            }
            let mut b = Vec::new();
            crate::proto::simple(&mut b, crate::proto::req::ALERTS);
            let p = cn.request(&b, crate::proto::resp::ALERTS, crate::proto::ms(30_000))?;
            (wire::parse(&p).list, label, false)
        }
        None => {
            let p = cfg.data_dir.join(FILE);
            let list = match sys::read_file(&p, 16 << 20) {
                Ok(b) => read_alerts(&String::from_utf8_lossy(&b)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", p.display()))),
            };
            (list, format!("{} (history file, no daemon)", sys::hostname()), true)
        }
    };
    let out = if json { to_json(&alerts, offline) } else { to_text(&alerts, &label, sys::now()) };
    crate::report::write_out(&out)
}

pub fn to_json(list: &[Alert], offline: bool) -> String {
    let q = crate::json::quote;
    let num = |v: Option<f64>| v.filter(|v| v.is_finite()).map_or("null".to_string(), |v| v.to_string());
    let mut s = String::from("{\"alerts\":[");
    for (i, a) in list.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(
            s,
            "{{\"state\":{},\"rule\":{},\"subject\":{},\"since\":{},\"until\":{},\"value\":{},\"peak\":{},\"op\":{},\"limit\":{},\"message\":{}}}",
            q(a.state.name()),
            q(&a.rule),
            q(&a.subject),
            a.since,
            a.until.map_or("null".to_string(), |u| u.to_string()),
            num(a.value),
            num(a.peak),
            q(&a.op),
            num(a.limit),
            q(&a.msg)
        );
    }
    let _ = writeln!(s, "]{}}}", if offline { ",\"offline\":true" } else { "" });
    s
}

pub fn to_text(list: &[Alert], label: &str, now: i64) -> String {
    let mut s = String::new();
    let n = list.iter().filter(|a| a.state == State::Active).count();
    let _ = writeln!(s, "{label}: {n} active, {} cleared", list.len() - n);
    if list.is_empty() {
        return s;
    }
    let w = list.iter().map(|a| a.rule.chars().count()).max().unwrap_or(4).max(4);
    for a in list {
        let when = match a.until {
            Some(u) => format!("{} – {}", sys::fmt_local(a.since), sys::fmt_local(u).get(11..).unwrap_or("")),
            None => format!("{} ({} ago)", sys::fmt_local(a.since), fmt_dur((now - a.since).max(0))),
        };
        let _ = writeln!(s, "{:<7}  {:<w$}  {when}  {}", if a.state == State::Active { "ACTIVE" } else { "cleared" }, a.rule, a.msg);
    }
    s
}

#[cfg(test)]
mod tests;
