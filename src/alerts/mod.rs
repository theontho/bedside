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
use crate::features::AlertFeeds;
use crate::links::{AgentWaiting, JobEnd};
use crate::proto::alerts::{self as wire, Alert, State};
use crate::series::{MISSING, Registry, Sample, glob_match};
use crate::sys;
use notify::{Event, Notifier};
use rule::{Rule, Source};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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
/// How often the sessions waiting for input are looked up (a process
/// scan; only with `agents.waiting` rules).
const WAITING_EVERY_S: i64 = 15;
/// Longest session title kept in a message.
const TITLE_MAX: usize = 60;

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
    /// a session waiting for input, by subject (`agents.KIND.SESSION`)
    Waiting,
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

fn fire_msg(r: &Rule, subject: &str, v: f64, about: Option<&str>) -> String {
    let dur = if r.for_s > 0 { format!(" for {}", fmt_dur(r.for_s)) } else { String::new() };
    match &r.source {
        Source::AgentWaiting(_) => format!("{} waiting for input for {}", about.unwrap_or(subject), fmt_dur(v.max(0.0) as i64)),
        Source::Host(_) => format!("{} is not answering{dur}", subject.trim_start_matches("host.").trim_end_matches(".up")),
        Source::AgentCost(_) => format!("{subject} ${} {} ${}", fmt_num(v), r.op.name(), fmt_num(r.limit)),
        _ => format!("{subject} {} {} {}{dur}", fmt_num(v), r.op.name(), fmt_num(r.limit)),
    }
}

fn clear_msg(r: &Rule, subject: &str, v: f64, a: &Active, t: i64) -> String {
    let after = fmt_dur((t - a.since).max(0));
    match &r.source {
        Source::Host(_) => format!("{} is answering again after {after}", subject.trim_start_matches("host.").trim_end_matches(".up")),
        Source::AgentWaiting(_) => format!("{subject} no longer waiting after {after}"),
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
    /// what it checks: the `[hosts]` (name, address, token, encryption)
    /// and how often
    hosts: Vec<(String, String, String, &'static str)>,
    every_s: i64,
    /// set when dropped (a reload that changed the hosts): the thread ends
    stop: Arc<AtomicBool>,
}

impl HostChecker {
    fn start(hosts: Vec<Host>, every_s: i64) -> io::Result<HostChecker> {
        let up = Arc::new(Mutex::new(vec![None; hosts.len()]));
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, stop2) = (up.clone(), stop.clone());
        let what = hosts_key(&hosts);
        let done = move || crate::daemon::stopping() || stop2.load(Ordering::Relaxed);
        std::thread::Builder::new().name("alerts-hosts".into()).spawn(move || {
            let mut auth_logged = vec![false; hosts.len()];
            while !done() {
                for (i, h) in hosts.iter().enumerate() {
                    let ok = check_host(h, &mut auth_logged[i]);
                    if let Ok(mut v) = shared.lock() {
                        v[i] = Some(ok);
                    }
                }
                for _ in 0..every_s {
                    if done() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            }
        })?;
        Ok(HostChecker { up, hosts: what, every_s, stop })
    }
}

impl Drop for HostChecker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn hosts_key(hosts: &[Host]) -> Vec<(String, String, String, &'static str)> {
    hosts.iter().map(|h| (h.name.clone(), h.addr.clone(), h.token.clone(), h.encrypt.name())).collect()
}

/// The host answers; one that refuses our token answers too (said once).
fn check_host(h: &Host, auth_logged: &mut bool) -> bool {
    match crate::auth::open(&h.addr, &h.token, h.encrypt, 3000) {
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
    /// the sessions waiting for input, by subject (None: agents off), and
    /// when they were looked up
    waiting: Option<Vec<(String, AgentWaiting)>>,
    waiting_t: i64,
    /// cleared alerts, newest first
    history: VecDeque<Alert>,
    /// active alerts from the file (or of a rule a reload changed) not yet
    /// matched to a rule's subject, with what their clear says if they
    /// are not matched in time
    restored: Vec<(Alert, &'static str)>,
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
        let rules = parse_rules(cfg);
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
            waiting: None,
            waiting_t: i64::MIN,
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
        e.setup_hosts(cfg);
        e.add_fixed_targets();
        elog!("alerts: {} rule(s); notifications: {}", e.rules.len(), e.notifications());
        Some(e)
    }

    fn notifications(&self) -> &'static str {
        match (self.opts.desktop && self.notifier.sends(), self.opts.command.is_empty()) {
            (true, true) => "desktop",
            (true, false) => "desktop and command",
            (false, false) => "command",
            (false, true) => "none (log only)",
        }
    }

    /// The host checks `host.NAME.up` rules need, for `cfg`'s `[hosts]`
    /// (started again when they changed, stopped when no rule needs them).
    fn setup_hosts(&mut self, cfg: &Config) {
        if !self.rules.iter().any(|r| r.rule.uses_hosts()) || cfg.hosts.is_empty() {
            self.hosts = None;
            self.host_up.clear();
            return;
        }
        if self.hosts.as_ref().is_some_and(|h| h.hosts == hosts_key(&cfg.hosts) && h.every_s == cfg.alerts.host_check) {
            return;
        }
        // a new list: unknown until checked
        self.hosts = None;
        self.host_up = vec![None; cfg.hosts.len()];
        match HostChecker::start(cfg.hosts.clone(), cfg.alerts.host_check) {
            Ok(h) => self.hosts = Some(h),
            Err(err) => elog!("alerts: cannot start the host checks: {err}"),
        }
    }

    /// The targets known without a sample: `[hosts]` and all agents' cost.
    fn add_fixed_targets(&mut self) {
        if self.hosts.is_some() {
            for ri in 0..self.rules.len() {
                let Source::Host(pat) = &self.rules[ri].rule.source else { continue };
                let pat = pat.clone();
                for (hi, name) in self.host_names.clone().iter().enumerate() {
                    if glob_match(pat.as_bytes(), name.as_bytes()) {
                        self.add_target(ri, format!("host.{name}.up"), Src::Host(hi));
                    }
                }
            }
        }
        for ri in 0..self.rules.len() {
            if matches!(self.rules[ri].rule.source, Source::AgentCost(None)) {
                self.add_target(ri, "agents.cost.today".into(), Src::Agent(None));
            }
        }
    }

    /// Take the rules and settings of `cfg` (`bedside reload`). A rule
    /// whose name and text are unchanged goes on as it was; a changed one
    /// keeps its active alerts (matched again by subject); the active
    /// alerts of a removed one are cleared, without a notification, as at
    /// a restart. The history stays. What changed, for the log.
    pub fn reload(&mut self, cfg: &Config) -> String {
        let now = sys::now();
        // the new settings first: the clears below go by the new history cap
        if (&self.opts.command, self.opts.desktop) != (&cfg.alerts.command, cfg.alerts.desktop) {
            self.notifier.reconfigure(&cfg.alerts.command, cfg.alerts.desktop);
        }
        self.opts = cfg.alerts.clone();
        self.history.truncate(self.opts.history);
        let new = parse_rules(cfg);
        let mut old = std::mem::take(&mut self.rules);
        let (mut kept, mut changed, mut added) = (0, 0, 0);
        let hosts_changed = self.host_names != cfg.hosts.iter().map(|h| h.name.clone()).collect::<Vec<_>>();
        for mut rs in new {
            match old.iter().position(|o| o.rule.name == rs.rule.name) {
                Some(k) => {
                    let o = old.swap_remove(k);
                    if o.rule == rs.rule {
                        kept += 1;
                        rs.targets = o.targets;
                    } else {
                        changed += 1;
                        self.carry(o);
                    }
                }
                None => added += 1,
            }
            self.rules.push(rs);
        }
        let removed = old.len();
        for o in old {
            for (ti, tg) in o.targets.iter().enumerate() {
                if let Some(a) = &tg.inst.active {
                    let mut al = alert_of(&o, ti, a);
                    al.state = State::Cleared;
                    al.until = Some(now);
                    al.msg.push_str(" (its rule was removed)");
                    self.push_history(al);
                }
            }
        }
        // alerts read from the file whose rule is gone
        let names: Vec<String> = self.rules.iter().map(|r| r.rule.name.clone()).collect();
        for (mut a, note) in std::mem::take(&mut self.restored) {
            if names.contains(&a.rule) {
                self.restored.push((a, note));
            } else {
                a.state = State::Cleared;
                a.until = Some(now);
                a.msg.push_str(" (its rule was removed)");
                self.push_history(a);
            }
        }
        // host targets go by index into [hosts]: those of hosts still listed
        // follow their host to its new index, with their state; those of
        // hosts that went wait to be matched, as for a changed rule
        let names_now: Vec<String> = cfg.hosts.iter().map(|h| h.name.clone()).collect();
        let mut old_up = Vec::new();
        if hosts_changed {
            let new_index = |hi: usize| self.host_names.get(hi).and_then(|n| names_now.iter().position(|m| m == n));
            let moved: Vec<Option<usize>> = (0..self.host_names.len()).map(new_index).collect();
            for ri in 0..self.rules.len() {
                let targets = std::mem::take(&mut self.rules[ri].targets);
                let (mut keep, mut gone) = (Vec::new(), Vec::new());
                for mut tg in targets {
                    match tg.src {
                        Src::Host(hi) => match moved.get(hi).copied().flatten() {
                            Some(nhi) => {
                                tg.src = Src::Host(nhi);
                                keep.push(tg);
                            }
                            None => gone.push(tg),
                        },
                        _ => keep.push(tg),
                    }
                }
                self.rules[ri].targets = keep;
                let rs = RuleState { rule: self.rules[ri].rule.clone(), targets: gone };
                self.carry(rs);
            }
            old_up = std::mem::take(&mut self.host_up).into_iter().zip(std::mem::take(&mut self.host_names)).collect();
            self.host_names = names_now;
        }
        self.setup_hosts(cfg);
        // the last readings of hosts still listed, until checked again
        for (up, name) in old_up {
            if let Some(hi) = self.host_names.iter().position(|n| *n == name)
                && let Some(slot) = self.host_up.get_mut(hi)
                && slot.is_none()
            {
                *slot = up;
            }
        }
        self.add_fixed_targets();
        // series targets again at the next sample; spend and waiting now
        self.generation = None;
        self.agent_costs_t = i64::MIN;
        self.waiting_t = i64::MIN;
        self.restored_until = now + RESTORE_GRACE_S;
        self.dirty = true;
        self.save();
        format!(
            "alerts: {} rule(s) ({kept} unchanged, {changed} changed, {added} added, {removed} removed); notifications: {}",
            self.rules.len(),
            self.notifications()
        )
    }

    /// The active alerts of `rs` (a rule a reload changed) wait to be
    /// matched to the new rule's subjects, as alerts read at a start do.
    fn carry(&mut self, rs: RuleState) {
        for (ti, tg) in rs.targets.iter().enumerate() {
            if let Some(a) = &tg.inst.active {
                self.restored.push((alert_of(&rs, ti, a), " (no data since the reload)"));
            }
        }
    }

    /// A target for `subject` of rule `ri`, unless it has one; an active
    /// alert read from the file continues on it.
    fn add_target(&mut self, ri: usize, subject: String, src: Src) {
        if self.rules[ri].targets.iter().any(|t| t.subject == subject) {
            return;
        }
        let mut inst = Inst::default();
        let name = &self.rules[ri].rule.name;
        if let Some(k) = self.restored.iter().position(|(a, _)| a.rule == *name && a.subject == subject) {
            let (a, _) = self.restored.remove(k);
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

    fn refresh_agents(&mut self, t: i64, agents: Option<&crate::features::AgentsTracker>) {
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

    /// The sessions waiting for input, looked up every WAITING_EVERY_S
    /// while an `agents.waiting` rule exists: a target for each that a
    /// rule matches.
    fn refresh_waiting(&mut self, t: i64, agents: Option<&mut crate::features::AgentsTracker>) {
        if !self.rules.iter().any(|r| r.rule.uses_waiting()) || t.saturating_sub(self.waiting_t) < WAITING_EVERY_S {
            return;
        }
        self.waiting_t = t;
        self.set_waiting(agents.map(|a| a.waiting(t)));
    }

    /// The sessions waiting now (None: agents off), and their targets.
    fn set_waiting(&mut self, list: Option<Vec<AgentWaiting>>) {
        self.waiting = list.map(|l| l.into_iter().filter(|w| !w.session.is_empty()).map(|w| (waiting_subject(&w), w)).collect());
        let subjects: Vec<(String, &'static str)> = self.waiting.iter().flatten().map(|(s, w)| (s.clone(), w.kind)).collect();
        for ri in 0..self.rules.len() {
            let Source::AgentWaiting(pat) = &self.rules[ri].rule.source else { continue };
            let pat = pat.clone();
            for (subject, kind) in &subjects {
                if pat.as_ref().is_none_or(|p| glob_match(p.as_bytes(), kind.as_bytes())) {
                    self.add_target(ri, subject.clone(), Src::Waiting);
                }
            }
        }
    }

    /// `jobs.done` rules: an alert for each job that ended, notified and
    /// put straight into the history.
    fn job_events(&mut self, jobs: Option<&mut crate::features::JobsTracker>) {
        let Some(j) = jobs else { return };
        if !self.rules.iter().any(|r| r.rule.uses_jobs()) {
            j.stop_ended();
            return;
        }
        self.jobs_ended(&j.take_ended());
    }

    fn jobs_ended(&mut self, ended: &[JobEnd]) {
        for e in ended {
            for ri in 0..self.rules.len() {
                if let Source::JobDone { gpu } = self.rules[ri].rule.source
                    && (!gpu || e.gpu)
                {
                    self.job_done(ri, e);
                }
            }
        }
    }

    fn job_done(&mut self, ri: usize, e: &JobEnd) {
        let name = self.rules[ri].rule.name.clone();
        let ran = (e.end - e.start).max(0);
        let label = if e.label.is_empty() { e.lease.as_str() } else { e.label.as_str() };
        let mut msg = format!("job {label} finished after {}", fmt_dur(ran));
        let by = [(!e.label.is_empty()).then_some(e.lease.as_str()), (!e.agent.is_empty()).then_some(e.agent.as_str())];
        let by: Vec<&str> = by.into_iter().flatten().collect();
        if !by.is_empty() {
            let _ = write!(msg, " ({})", by.join(", "));
        }
        if e.gpu {
            msg.push_str("; it used the GPU");
        }
        elog!("alert {name}: {msg}");
        let subject = format!("jobs.{}", e.lease);
        let notify = self.may_notify(e.end);
        let a = Alert {
            state: State::Cleared,
            rule: name,
            subject,
            since: e.start,
            until: Some(e.end),
            value: Some(ran as f64),
            peak: None,
            limit: None,
            op: String::new(),
            msg,
            notified: notify,
        };
        if notify {
            self.sent.push_back(e.end);
            let ev = Event {
                state: "fired",
                host: self.host.clone(),
                rule: a.rule.clone(),
                subject: a.subject.clone(),
                value: a.value,
                limit: 0.0,
                op: "",
                since: e.start,
                t: e.end,
                msg: a.msg.clone(),
            };
            self.notifier.send(&ev);
        }
        self.push_history(a);
    }

    /// Evaluate every rule on the sample at `t`.
    pub fn tick(&mut self, t: i64, reg: &Registry, sample: &Sample, feeds: AlertFeeds<'_>) {
        self.notifier.reap();
        if self.generation != Some(reg.generation) {
            self.generation = Some(reg.generation);
            self.add_series_targets(reg);
        }
        let AlertFeeds { agents, jobs } = feeds;
        self.refresh_agents(t, agents.as_deref());
        self.refresh_waiting(t, agents);
        self.job_events(jobs);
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
                let tg = &self.rules[ri].targets[ti];
                let v = match tg.src {
                    Src::Waiting => waiting_value(self.waiting.as_deref(), &tg.subject, t),
                    _ => value(&tg.src, reg, sample, &self.host_up, self.agent_costs.as_deref()),
                };
                let rs = &mut self.rules[ri];
                match step(&rs.rule, &mut rs.targets[ti].inst, v, t) {
                    Change::None => {}
                    Change::Fired(v) => self.fire(ri, ti, v, t),
                    Change::Cleared(v) => self.clear(ri, ti, v, t),
                }
            }
        }
        // sessions that no longer wait and have no alert: forgotten, once
        // their notification gap is over (one that waits again soon after
        // is not notified again before it)
        if let Some(w) = &self.waiting {
            let gap = self.opts.min_gap;
            for r in &mut self.rules {
                r.targets.retain(|tg| {
                    !matches!(tg.src, Src::Waiting)
                        || tg.inst.active.is_some()
                        || tg.inst.last_notified.is_some_and(|l| t - l < gap)
                        || w.iter().any(|(s, _)| *s == tg.subject)
                });
            }
        }
        if !self.restored.is_empty() && sys::now() >= self.restored_until {
            for (mut a, note) in std::mem::take(&mut self.restored) {
                a.state = State::Cleared;
                a.until = Some(t);
                a.msg.push_str(note);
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
        let subject = &self.rules[ri].targets[ti].subject;
        let about = self.waiting.iter().flatten().find(|(s, _)| s == subject).map(|(_, w)| waiting_about(w));
        let msg = fire_msg(&self.rules[ri].rule, subject, v, about.as_deref());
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
        alert_of(&self.rules[ri], ti, a)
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
        v.extend(self.restored.iter().map(|(a, _)| a.clone()));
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
                State::Active if self.rules.iter().any(|r| r.rule.name == a.rule) => self.restored.push((a, " (no data since the restart)")),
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

    /// Shut down while the daemon runs on (a reload turned alerts off):
    /// hooks still running after the wait are ended, not left behind.
    pub fn stop(&mut self) {
        self.shutdown();
        self.notifier.kill_all();
    }
}

fn alert_of(rs: &RuleState, ti: usize, a: &Active) -> Alert {
    let r = &rs.rule;
    Alert {
        state: State::Active,
        rule: r.name.clone(),
        subject: rs.targets[ti].subject.clone(),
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

fn parse_rules(cfg: &Config) -> Vec<RuleState> {
    cfg.alerts.rules.iter().filter_map(|(n, t)| rule::parse(n, t).map_err(|e| elog!("{e}")).ok()).map(|rule| RuleState { rule, targets: Vec::new() }).collect()
}

/// `agents.KIND.SESSION` (the session id's first 8 characters).
fn waiting_subject(w: &AgentWaiting) -> String {
    format!("agents.{}.{}", w.kind, sys::str_prefix(&w.session, 8))
}

/// "claude session in bedside/wt1 (fix the flake)".
fn waiting_about(w: &AgentWaiting) -> String {
    let mut s = format!("{} session", w.kind);
    if !w.place.is_empty() {
        let _ = write!(s, " in {}", w.place);
    }
    let title = w.title.trim();
    if !title.is_empty() {
        let t = sys::str_prefix(title, TITLE_MAX);
        let _ = write!(s, " ({t}{})", if t.len() < title.len() { "…" } else { "" });
    }
    s
}

/// Seconds the session `subject` has waited for input; -1 while it does
/// not wait (it works, or has ended); None without agent tracking.
fn waiting_value(waiting: Option<&[(String, AgentWaiting)]>, subject: &str, t: i64) -> Option<f64> {
    let w = waiting?;
    Some(w.iter().find(|(s, _)| s == subject).map_or(-1.0, |(_, w)| (t - w.since).max(0) as f64))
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
        // looked up by the caller (waiting_value)
        Src::Waiting => None,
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

/// The `alerts` fuzz target (src/fuzzing.rs): `data` is rule lines, a NUL,
/// then a history file, written to `dir` (empty). Each rule line parses or
/// is refused, and a rule that parses is sound; an engine with the rules
/// that parse reads the file, evaluates a sample and writes its file and
/// `W` answer, which read back to as many alerts; every alert line reads
/// back the same once written.
#[cfg(any(test, fuzzing))]
pub fn fuzz_input(data: &[u8], dir: &std::path::Path) {
    let (rules, file) = match data.iter().position(|&b| b == 0) {
        Some(i) => (&data[..i], &data[i + 1..]),
        None => (data, &[][..]),
    };
    let rules = String::from_utf8_lossy(rules);
    let mut cfg = Config { data_dir: dir.to_path_buf(), ..Config::default() };
    cfg.alerts.desktop = false;
    for (i, line) in rules.lines().take(32).enumerate() {
        let name = format!("r{i}");
        let Ok(r) = rule::parse(&name, line) else { continue };
        assert!(r.limit.is_finite() && (0..=30 * 86400).contains(&r.for_s) && (0..=30 * 86400).contains(&r.clear_for), "{line:?}: {r:?}");
        if let Some(c) = r.clear {
            assert!(c.is_finite() && if r.op.upward() { c <= r.limit } else { c >= r.limit }, "{line:?}: {r:?}");
        }
        assert!(!r.clear_ok(r.limit) || !r.fires(r.limit), "{line:?}");
        assert_eq!(rule::parse(&name, &format!("  {line}\t")).as_ref(), Ok(&r), "{line:?}");
        cfg.alerts.rules.push((name, line.to_string()));
    }
    if cfg.alerts.rules.is_empty() {
        cfg.alerts.rules.push(("busy".into(), "cpu > 90".into()));
    }
    // the client's side: a `W` answer
    for a in wire::parse(file).list {
        let mut once = String::new();
        wire::write_line(&mut once, &a);
        let b = wire::parse_line(once.trim_end_matches('\n')).expect("a written alert line reads");
        let mut twice = String::new();
        wire::write_line(&mut twice, &b);
        assert_eq!(once, twice);
    }
    // the daemon's side: its history file
    std::fs::write(dir.join(FILE), file).expect("history file");
    let Some(mut e) = Engine::new(&cfg) else { return };
    let mut reg = Registry::new();
    reg.add("cpu", 10);
    let mut s = Sample::new();
    let t = sys::now();
    s.reset(reg.count(), t);
    s.set_f(0, 10, 95.0);
    e.tick(t, &reg, &s, AlertFeeds::default());
    let mut ans = String::new();
    e.write_answer(&mut ans, t);
    let n = e.active().len() + e.history.len();
    assert_eq!(wire::parse(ans.as_bytes()).list.len(), n, "{ans}");
    e.shutdown();
    let back = std::fs::read_to_string(dir.join(FILE)).expect("written");
    assert_eq!(read_alerts(&back).len(), n, "{back}");
}

#[cfg(test)]
mod tests;
