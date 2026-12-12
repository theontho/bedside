use super::*;
use crate::links::{AgentWaiting, JobEnd};
use std::path::Path;

fn cfg_with(dir: &Path, rules: &[(&str, &str)], extra: &str) -> Config {
    let mut c = Config { data_dir: dir.to_path_buf(), ..Config::default() };
    let mut text = format!("[alerts]\ndesktop = false\n{extra}\n[alerts.rules]\n");
    for (n, r) in rules {
        text += &format!("{n} = \"{r}\"\n");
    }
    config::apply(&mut c, &text).unwrap();
    c
}

struct Feed {
    reg: Registry,
    s: Sample,
}

impl Feed {
    fn new(names: &[(&str, u32)]) -> Feed {
        let mut reg = Registry::new();
        for (n, sc) in names {
            reg.add(n, *sc);
        }
        Feed { reg, s: Sample::new() }
    }
    fn at(&mut self, t: i64, vals: &[(&str, f64)]) -> &Sample {
        self.s.reset(self.reg.count(), t);
        for (n, v) in vals {
            let id = self.reg.find(n).unwrap();
            let sc = self.reg.get(id).scale;
            self.s.set_f(id, sc, *v);
        }
        &self.s
    }
}

fn run(e: &mut Engine, f: &mut Feed, t: i64, vals: &[(&str, f64)]) {
    f.at(t, vals);
    e.tick(t, &f.reg, &f.s, AlertFeeds::default());
}

fn active(e: &Engine) -> Vec<(String, String)> {
    e.active().into_iter().map(|a| (a.rule, a.subject)).collect()
}

#[test]
fn fires_after_its_duration_and_clears_with_hysteresis() {
    let dir = crate::store::TmpDir::new("alerts-basic");
    let cfg = cfg_with(&dir.0, &[("busy", "cpu > 90 for 5s clear 80 for 2s")], "");
    let mut e = Engine::new(&cfg).unwrap();
    let mut f = Feed::new(&[("cpu", 10)]);
    let t0 = 1_800_000_000;
    // 5 s above: not yet; a dip restarts the timer
    for i in 0..5 {
        run(&mut e, &mut f, t0 + i, &[("cpu", 95.0)]);
    }
    run(&mut e, &mut f, t0 + 5, &[("cpu", 50.0)]);
    for i in 6..11 {
        run(&mut e, &mut f, t0 + i, &[("cpu", 95.0)]);
    }
    assert!(active(&e).is_empty());
    run(&mut e, &mut f, t0 + 11, &[("cpu", 97.5)]);
    assert_eq!(active(&e), [("busy".to_string(), "cpu".to_string())]);
    // between the clear level and the limit: stays; missing data: stays
    for i in 12..20 {
        run(&mut e, &mut f, t0 + i, &[("cpu", 85.0)]);
    }
    run(&mut e, &mut f, t0 + 20, &[("cpu", 99.0)]);
    run(&mut e, &mut f, t0 + 21, &[]);
    run(&mut e, &mut f, t0 + 22, &[("cpu", 70.0)]);
    run(&mut e, &mut f, t0 + 23, &[("cpu", 70.0)]);
    assert_eq!(active(&e).len(), 1);
    run(&mut e, &mut f, t0 + 24, &[("cpu", 70.0)]);
    assert!(active(&e).is_empty());
    let h = &e.history[0];
    assert_eq!((h.state, h.since, h.until, h.peak), (State::Cleared, t0 + 11, Some(t0 + 24), Some(99.0)));
    assert!(h.msg.starts_with("cpu 97.5 > 90 for 5s; cpu back to 70 after 13s (worst 99)"), "{}", h.msg);
    // the answer: time, then the cleared alert
    let mut s = String::new();
    e.write_answer(&mut s, t0 + 30);
    let w = wire::parse(s.as_bytes());
    assert_eq!((w.t, w.list.len(), w.list[0].state), (t0 + 30, 1, State::Cleared));
}

#[test]
fn globs_and_percentages_make_one_alert_per_subject() {
    let dir = crate::store::TmpDir::new("alerts-glob");
    let cfg = cfg_with(&dir.0, &[("full", "fs.*.free% < 10"), ("hot", "t.* >= 80"), ("vram", "g0.mem% > 90")], "");
    let mut e = Engine::new(&cfg).unwrap();
    let mut f = Feed::new(&[
        ("fs.root.used", 1),
        ("fs.root.size", 1),
        ("fs.nas.used", 1),
        ("fs.nas.size", 1),
        ("t.cpu", 1),
        ("t.ssd", 1),
        ("g0.mem", 1),
        ("g0.memt", 1),
    ]);
    let t0 = 1_800_000_000;
    let vals = [
        ("fs.root.used", 95.0),
        ("fs.root.size", 100.0),
        ("fs.nas.used", 50.0),
        ("fs.nas.size", 100.0),
        ("t.cpu", 85.0),
        ("t.ssd", 40.0),
        ("g0.mem", 950.0),
        ("g0.memt", 1000.0),
    ];
    run(&mut e, &mut f, t0, &vals);
    let mut a = active(&e);
    a.sort();
    let want: Vec<(String, String)> =
        [("full", "fs.root.free%"), ("hot", "t.cpu"), ("vram", "g0.mem%")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    assert_eq!(a, want);
    // a series that appears later is picked up
    f.reg.add("t.nvme0", 1);
    run(&mut e, &mut f, t0 + 1, &[("t.nvme0", 90.0), ("t.cpu", 85.0)]);
    assert!(active(&e).iter().any(|(_, s)| s == "t.nvme0"));
}

#[test]
fn history_survives_a_restart_and_active_alerts_continue() {
    let dir = crate::store::TmpDir::new("alerts-persist");
    let cfg = cfg_with(&dir.0, &[("busy", "cpu > 90"), ("gone", "load1 > 1")], "history = 2");
    let t0 = 1_800_000_000;
    {
        let mut e = Engine::new(&cfg).unwrap();
        let mut f = Feed::new(&[("cpu", 10), ("load1", 100)]);
        // three fire/clear cycles: the history keeps two
        for k in 0..3 {
            run(&mut e, &mut f, t0 + 10 * k, &[("cpu", 95.0)]);
            run(&mut e, &mut f, t0 + 10 * k + 1, &[("cpu", 5.0)]);
        }
        run(&mut e, &mut f, t0 + 40, &[("cpu", 99.0), ("load1", 3.0)]);
        assert_eq!(active(&e).len(), 2);
        e.shutdown();
    }
    let text = std::fs::read_to_string(dir.0.join(FILE)).unwrap();
    assert!(text.starts_with(HEADER));
    assert_eq!(read_alerts(&text).len(), 4, "{text}");
    // the second rule is removed: its alert is cleared at the start
    let cfg2 = cfg_with(&dir.0, &[("busy", "cpu > 90")], "history = 2");
    let mut e = Engine::new(&cfg2).unwrap();
    assert_eq!(e.restored.len(), 1);
    assert!(e.history.iter().any(|a| a.rule == "gone" && a.msg.ends_with("(its rule was removed)")));
    let mut f = Feed::new(&[("cpu", 10)]);
    run(&mut e, &mut f, t0 + 100, &[("cpu", 99.0)]);
    let a = e.active();
    assert_eq!((a.len(), a[0].since), (1, t0 + 40), "the restored alert continues, not a new one");
    // not notified again (the gap counts from its firing); nothing sends
    // here, so its firing was not notified and neither is its clear
    let i = &e.rules[0].targets[0].inst;
    assert_eq!((i.last_notified, i.active.as_ref().unwrap().notified), (Some(t0 + 40), false));
    run(&mut e, &mut f, t0 + 101, &[("cpu", 1.0)]);
    assert!(e.active().is_empty());
}

#[test]
fn notifications_are_rate_limited() {
    let dir = crate::store::TmpDir::new("alerts-rate");
    let out = dir.0.join("hook.out");
    let cmd = format!("cat >> '{}'", out.display());
    let cfg = cfg_with(&dir.0, &[("busy", "cpu > 90")], &format!("command = \"{cmd}\"\nmin_gap = \"10m\"\nmax_per_hour = 3"));
    let mut e = Engine::new(&cfg).unwrap();
    let mut f = Feed::new(&[("cpu", 10)]);
    let t0 = 1_800_000_000;
    // flapping every second for a minute: one fire and its clear notified
    for i in 0..60 {
        run(&mut e, &mut f, t0 + i, &[("cpu", if i % 2 == 0 { 95.0 } else { 5.0 })]);
    }
    assert_eq!(e.sent.len(), 2);
    // after the gap: notified again, until the hourly cap
    run(&mut e, &mut f, t0 + 700, &[("cpu", 95.0)]);
    run(&mut e, &mut f, t0 + 701, &[("cpu", 5.0)]);
    assert_eq!(e.sent.len(), 3, "the cap holds the clear back");
    e.notifier.shutdown();
    if cfg!(unix) {
        let got = std::fs::read_to_string(&out).unwrap();
        // the hooks run side by side: in any order
        let lines: Vec<&str> = got.lines().collect();
        assert_eq!(lines.len(), 3, "{got}");
        let fired = lines.iter().filter(|l| l.starts_with("{\"state\":\"fired\",")).count();
        let cleared = lines.iter().filter(|l| l.starts_with("{\"state\":\"cleared\",")).count();
        assert_eq!((fired, cleared), (2, 1), "{got}");
        assert!(lines.iter().all(|l| l.contains("\"rule\":\"busy\",\"subject\":\"cpu\",")), "{got}");
    }
}

#[cfg(unix)]
#[test]
fn the_hook_gets_the_alert_in_its_environment() {
    let dir = crate::store::TmpDir::new("alerts-env");
    let out = dir.0.join("env.out");
    let mut n =
        Notifier::with_command(&format!("echo \"$BEDSIDE_ALERT_STATE|$BEDSIDE_ALERT_RULE|$BEDSIDE_ALERT_VALUE|$BEDSIDE_ALERT_MESSAGE\" > '{}'", out.display()));
    n.send(&Event {
        state: "fired",
        host: "h".into(),
        rule: "r".into(),
        subject: "cpu".into(),
        value: Some(91.5),
        limit: 90.0,
        op: ">",
        since: 1,
        t: 1,
        msg: "it's \"hot\"".into(),
    });
    n.shutdown();
    assert_eq!(n.running(), 0);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "fired|r|91.5|it's \"hot\"\n");
}

#[test]
fn quiet_hours_wrap_midnight() {
    // local time: find the minute of the day of a fixed instant
    let t = 1_800_000_000;
    let tm = sys::local_tm(t);
    let m = tm.hour * 60 + tm.min;
    assert!(in_quiet(Some((m, (m + 1) % 1440)), t));
    assert!(!in_quiet(Some(((m + 1) % 1440, (m + 2) % 1440)), t));
    // windows across midnight: all day but the next minute, all day but this one
    assert!(in_quiet(Some(((m + 2) % 1440, (m + 1) % 1440)), t));
    assert!(!in_quiet(Some(((m + 1) % 1440, m)), t));
    assert!(!in_quiet(None, t));
}

#[test]
fn no_rules_no_engine_and_bad_rules_are_config_errors() {
    let mut c = Config::default();
    assert!(!c.alerts.on());
    assert!(crate::features::alerts_engine(&c).is_none());
    config::apply(&mut c, "[alerts.rules]\nbusy = \"cpu > 90 for 5m\"\n").unwrap();
    assert!(c.alerts.on());
    config::apply(&mut c, "[alerts]\nenabled = false\n").unwrap();
    assert!(!c.alerts.on());
    let e = config::apply(&mut Config::default(), "[alerts.rules]\nbusy = \"cpu >> 90\"\n").unwrap_err();
    assert!(e.starts_with("line 2: alert rule busy: "), "{e}");
    assert!(config::apply(&mut Config::default(), "[alerts]\nquiet = \"25:00-07:00\"\n").is_err());
    let mut c = Config::default();
    config::apply(&mut c, "[alerts]\nquiet = \"22:30-07:00\"\nmin_gap = \"1h\"\nmax_per_hour = 5\nhistory = 50\ncommand = \"notify\"\n").unwrap();
    assert_eq!(
        (c.alerts.quiet, c.alerts.min_gap, c.alerts.max_per_hour, c.alerts.history, c.alerts.command.as_str()),
        (Some((1350, 420)), 3600, 5, 50, "notify")
    );
}

#[test]
fn messages_and_text() {
    assert_eq!((fmt_num(97.5), fmt_num(1234.56), fmt_num(3.0), fmt_num(0.126)), ("97.5".into(), "1235".into(), "3".into(), "0.13".into()));
    assert_eq!((fmt_dur(5), fmt_dur(300), fmt_dur(90), fmt_dur(7200), fmt_dur(5400)), ("5s".into(), "5m".into(), "90s".into(), "2h".into(), "1h30m".into()));
    let r = rule::parse("nas", "host.nas.up < 1 for 2m").unwrap();
    assert_eq!(fire_msg(&r, "host.nas.up", 0.0, None), "nas is not answering for 2m");
    let r = rule::parse("spend", "agents.cost.today > 20").unwrap();
    assert_eq!(fire_msg(&r, "agents.cost.today", 23.4, None), "agents.cost.today $23.4 > $20");
    let a = Alert { state: State::Active, rule: "busy".into(), subject: "cpu".into(), since: 100, msg: "cpu 95 > 90".into(), ..Alert::default() };
    let s = to_text(std::slice::from_ref(&a), "box", 400);
    assert!(s.starts_with("box: 1 active, 0 cleared\nACTIVE   busy  ") && s.contains("(5m ago)  cpu 95 > 90"), "{s}");
    let j = to_json(&[a], true);
    assert!(j.starts_with("{\"alerts\":[{\"state\":\"active\",\"rule\":\"busy\"") && j.ends_with("],\"offline\":true}\n"), "{j}");
}

/// Regression (review): with `interval = 300` every sample looked like a
/// gap and restarted the `for` timer, so `for 10m` never fired.
#[test]
fn long_intervals_are_not_gaps() {
    let dir = crate::store::TmpDir::new("alerts-interval");
    let mut cfg = cfg_with(&dir.0, &[("busy", "cpu > 90 for 10m")], "");
    cfg.interval = 300;
    let mut e = Engine::new(&cfg).unwrap();
    let mut f = Feed::new(&[("cpu", 10)]);
    let t0 = 1_800_000_000;
    for k in 0..3 {
        run(&mut e, &mut f, t0 + 300 * k, &[("cpu", 95.0)]);
    }
    assert_eq!(active(&e).len(), 1);
    // a real gap (a suspend of an hour) still restarts it
    let mut e = Engine::new(&cfg_with(&dir.0, &[("other", "cpu > 90 for 10m")], "")).unwrap();
    run(&mut e, &mut f, t0, &[("cpu", 95.0)]);
    run(&mut e, &mut f, t0 + 3600, &[("cpu", 95.0)]);
    assert!(active(&e).is_empty());
}

/// `bedside reload`: unchanged rules go on as they were (timers too), a
/// changed rule keeps its active alert, a removed rule's alert is cleared
/// without a notification, a new rule starts; the settings are new.
#[test]
fn reload_keeps_what_still_applies() {
    let dir = crate::store::TmpDir::new("alerts-reload");
    let out = dir.0.join("hook.out");
    let extra = format!("command = \"cat >> '{}'\"", out.display());
    let rules = [("busy", "cpu > 90"), ("hot", "t.cpu > 80"), ("gone", "load1 > 1"), ("slow", "cpu > 50 for 10s")];
    let mut e = Engine::new(&cfg_with(&dir.0, &rules, &extra)).unwrap();
    let mut f = Feed::new(&[("cpu", 10), ("t.cpu", 1), ("load1", 100)]);
    let t0 = 1_800_000_000;
    let vals = [("cpu", 95.0), ("t.cpu", 85.0), ("load1", 3.0)];
    for i in 0..5 {
        run(&mut e, &mut f, t0 + i, &vals);
    }
    let mut a = active(&e);
    a.sort();
    assert_eq!(a.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(), ["busy", "gone", "hot"]);
    assert_eq!(e.sent.len(), 3);
    let rules = [("busy", "cpu > 90"), ("hot", "t.cpu > 70"), ("slow", "cpu > 50 for 10s"), ("new", "cpu > 99")];
    let msg = e.reload(&cfg_with(&dir.0, &rules, &format!("{extra}\nmin_gap = \"1h\"\nhistory = 5")));
    assert!(msg.starts_with("alerts: 4 rule(s) (2 unchanged, 1 changed, 1 added, 1 removed)"), "{msg}");
    assert_eq!((e.opts.min_gap, e.opts.history), (3600, 5));
    let h = &e.history[0];
    assert_eq!((h.rule.as_str(), h.state, h.notified), ("gone", State::Cleared, true));
    assert!(h.msg.ends_with("(its rule was removed)"), "{}", h.msg);
    // the next samples: the changed rule's alert continues (same since,
    // not notified again), the unchanged one's `for` timer kept running
    for i in 5..10 {
        run(&mut e, &mut f, t0 + i, &vals);
    }
    let since = |e: &Engine, r: &str| e.active().into_iter().find(|a| a.rule == r).map(|a| a.since);
    assert_eq!((since(&e, "busy"), since(&e, "hot"), since(&e, "slow"), since(&e, "new")), (Some(t0), Some(t0), None, None));
    run(&mut e, &mut f, t0 + 10, &vals);
    assert_eq!(since(&e, "slow"), Some(t0 + 10), "fired 10 s after the condition began, before the reload");
    assert_eq!(e.sent.len(), 4, "only the slow rule's firing was notified since");
    assert!(e.restored.is_empty());
    // the file has it all
    let text = std::fs::read_to_string(dir.0.join(FILE)).unwrap();
    assert!(read_alerts(&text).iter().any(|a| a.rule == "gone" && a.state == State::Cleared), "{text}");
    // no rules left: the engine goes, its alerts cleared in the file
    let mut eng = Some(e);
    assert_eq!(crate::features::alerts_reload(&mut eng, &cfg_with(&dir.0, &[], "")), "alerts off");
    assert!(eng.is_none());
    let text = std::fs::read_to_string(dir.0.join(FILE)).unwrap();
    let list = read_alerts(&text);
    assert!(!list.is_empty() && list.iter().all(|a| a.state == State::Cleared), "{text}");
    // and back
    assert_eq!(crate::features::alerts_reload(&mut eng, &cfg_with(&dir.0, &[("busy", "cpu > 90")], "")), "alerts on, 1 rule(s)");
    assert!(eng.is_some());
}

/// A changed rule whose subjects no longer match clears its alert once
/// the grace time is over, saying why.
#[test]
fn reload_clears_what_a_changed_rule_no_longer_matches() {
    let dir = crate::store::TmpDir::new("alerts-reload-glob");
    let mut e = Engine::new(&cfg_with(&dir.0, &[("hot", "t.* > 80")], "")).unwrap();
    let mut f = Feed::new(&[("t.cpu", 1), ("t.ssd", 1)]);
    let t0 = 1_800_000_000;
    run(&mut e, &mut f, t0, &[("t.cpu", 85.0), ("t.ssd", 90.0)]);
    assert_eq!(active(&e).len(), 2);
    e.reload(&cfg_with(&dir.0, &[("hot", "t.cpu > 80")], ""));
    run(&mut e, &mut f, t0 + 1, &[("t.cpu", 85.0), ("t.ssd", 90.0)]);
    assert_eq!(active(&e).len(), 2, "t.ssd waits for the grace time");
    e.restored_until = 0;
    run(&mut e, &mut f, t0 + 2, &[("t.cpu", 85.0), ("t.ssd", 90.0)]);
    assert_eq!(active(&e), [("hot".to_string(), "t.cpu".to_string())]);
    assert!(e.history[0].subject == "t.ssd" && e.history[0].msg.ends_with("(no data since the reload)"), "{:?}", e.history[0]);
}

fn waiting(session: &str, since: i64) -> AgentWaiting {
    AgentWaiting { kind: "claude", session: session.into(), since, place: "bedside/wt1".into(), title: "fix the flaky test".into() }
}

/// `agents.waiting for 2m`: one alert per waiting session, after it has
/// waited two minutes; cleared once it no longer waits.
#[test]
fn agents_waiting_for_input() {
    let dir = crate::store::TmpDir::new("alerts-waiting");
    let mut e = Engine::new(&cfg_with(&dir.0, &[("waiting", "agents.waiting for 2m"), ("codex", "agents.codex.waiting")], "")).unwrap();
    let mut f = Feed::new(&[("cpu", 10)]);
    let t0 = 1_800_000_000;
    // the tracker is not asked here: the list is given
    e.waiting_t = i64::MAX;
    e.set_waiting(Some(vec![waiting("0123456789abcdef", t0)]));
    assert_eq!((e.rules[0].targets.len(), e.rules[1].targets.len()), (1, 0), "another kind's rule takes none");
    run(&mut e, &mut f, t0 + 60, &[]);
    assert!(active(&e).is_empty());
    run(&mut e, &mut f, t0 + 120, &[]);
    assert_eq!(active(&e), [("waiting".to_string(), "agents.claude.01234567".to_string())]);
    assert_eq!(e.active()[0].msg, "claude session in bedside/wt1 (fix the flaky test) waiting for input for 2m");
    // it works again: cleared, and the session forgotten
    e.set_waiting(Some(Vec::new()));
    run(&mut e, &mut f, t0 + 200, &[]);
    assert!(active(&e).is_empty());
    assert_eq!(
        e.history[0].msg,
        "claude session in bedside/wt1 (fix the flaky test) waiting for input for 2m; agents.claude.01234567 no longer waiting after 80s"
    );
    assert!(e.rules[0].targets.is_empty());
    // without agent tracking: nothing
    e.set_waiting(None);
    run(&mut e, &mut f, t0 + 300, &[]);
    assert!(active(&e).is_empty() && e.rules[0].targets.is_empty());
}

/// `jobs.done` and `jobs.gpu.done`: each ended job is notified once and
/// goes straight to the history.
#[test]
fn jobs_done_events() {
    let dir = crate::store::TmpDir::new("alerts-jobs");
    let out = dir.0.join("hook.out");
    let extra = format!("command = \"cat >> '{}'\"", out.display());
    let mut e = Engine::new(&cfg_with(&dir.0, &[("done", "jobs.done"), ("gpu", "jobs.gpu.done")], &extra)).unwrap();
    let t0 = 1_800_000_000;
    let job = |lease: &str, label: &str, gpu: bool| JobEnd { lease: lease.into(), label: label.into(), agent: "a1".into(), start: t0, end: t0 + 3600, gpu };
    e.jobs_ended(&[job("L1", "train", true), job("L2", "", false)]);
    assert!(active(&e).is_empty());
    let got: Vec<(&str, &str, &str)> = e.history.iter().map(|a| (a.rule.as_str(), a.subject.as_str(), a.msg.as_str())).collect();
    assert_eq!(
        got,
        [
            ("done", "jobs.L2", "job L2 finished after 1h (a1)"),
            ("gpu", "jobs.L1", "job train finished after 1h (L1, a1); it used the GPU"),
            ("done", "jobs.L1", "job train finished after 1h (L1, a1); it used the GPU"),
        ]
    );
    let h = &e.history[0];
    assert_eq!((h.state, h.since, h.until, h.value, h.notified), (State::Cleared, t0, Some(t0 + 3600), Some(3600.0), true));
    assert_eq!(e.sent.len(), 3);
    e.notifier.shutdown();
    if cfg!(unix) {
        let got = std::fs::read_to_string(&out).unwrap();
        assert_eq!(got.lines().filter(|l| l.starts_with("{\"state\":\"fired\",")).count(), 3, "{got}");
    }
    // without job tracking, or before the tracker was asked: nothing
    let mut f = Feed::new(&[("cpu", 10)]);
    run(&mut e, &mut f, t0 + 4000, &[]);
    assert_eq!(e.history.len(), 3);
}

/// A reload clears a removed rule's alert into the history under the new
/// settings: raising `history` from 0 keeps it.
#[test]
fn reload_clears_by_the_new_history_cap() {
    let dir = crate::store::TmpDir::new("alerts-reload-cap");
    let mut e = Engine::new(&cfg_with(&dir.0, &[("busy", "cpu > 90"), ("gone", "cpu > 80")], "history = 0")).unwrap();
    let mut f = Feed::new(&[("cpu", 10)]);
    run(&mut e, &mut f, 1_800_000_000, &[("cpu", 95.0)]);
    assert_eq!(active(&e).len(), 2);
    e.reload(&cfg_with(&dir.0, &[("busy", "cpu > 90")], "history = 200"));
    assert_eq!(e.history.iter().map(|a| a.rule.as_str()).collect::<Vec<_>>(), ["gone"]);
}

/// Hosts added or moved in `[hosts]` keep the state of the hosts still
/// listed; a host that went waits to be matched, as for a changed rule.
#[cfg(feature = "net")]
#[test]
fn reload_follows_hosts_to_their_new_place() {
    let dir = crate::store::TmpDir::new("alerts-reload-hosts");
    let hosts = |names: &[&str]| {
        let mut s = String::from("\n[hosts]\n");
        for n in names {
            s += &format!("{n} = \"127.0.0.1:1\"\n");
        }
        s
    };
    let rules = [("down", "host.*.up < 1 for 1h")];
    let cfg = |names: &[&str]| {
        let mut c = cfg_with(&dir.0, &rules, "");
        config::apply(&mut c, &hosts(names)).unwrap();
        c
    };
    let mut e = Engine::new(&cfg(&["a", "b", "gone"])).unwrap();
    let t0 = 1_800_000_000;
    for (k, tg) in e.rules[0].targets.iter_mut().enumerate() {
        tg.inst.pending = Some(t0 + k as i64);
    }
    e.rules[0].targets[2].inst.active = Some(Active { since: t0, value: 0.0, peak: 0.0, msg: "gone is not answering".into(), notified: false });
    e.reload(&cfg(&["new", "b", "a"]));
    let names = e.host_names.clone();
    let got: Vec<(String, String, Option<i64>)> = e.rules[0]
        .targets
        .iter()
        .map(|tg| {
            let Src::Host(hi) = tg.src else { panic!("not a host target") };
            (tg.subject.clone(), names[hi].clone(), tg.inst.pending)
        })
        .collect();
    let s = |x: &str| x.to_string();
    assert_eq!(got, [(s("host.a.up"), s("a"), Some(t0)), (s("host.b.up"), s("b"), Some(t0 + 1)), (s("host.new.up"), s("new"), None)]);
    assert_eq!(e.restored.iter().map(|(a, _)| a.subject.as_str()).collect::<Vec<_>>(), ["host.gone.up"]);
}

/// A session that waits again soon after its alert cleared is not
/// notified again within `min_gap`.
#[test]
fn waiting_again_soon_is_not_notified_again() {
    let dir = crate::store::TmpDir::new("alerts-waiting-gap");
    let out = dir.0.join("hook.out");
    let extra = format!("command = \"cat >> '{}'\"\nmin_gap = \"1h\"", out.display());
    let mut e = Engine::new(&cfg_with(&dir.0, &[("waiting", "agents.waiting")], &extra)).unwrap();
    let mut f = Feed::new(&[("cpu", 10)]);
    let t0 = 1_800_000_000;
    e.waiting_t = i64::MAX;
    e.set_waiting(Some(vec![waiting("0123456789abcdef", t0)]));
    run(&mut e, &mut f, t0, &[]);
    assert_eq!((active(&e).len(), e.sent.len()), (1, 1));
    e.set_waiting(Some(Vec::new()));
    run(&mut e, &mut f, t0 + 60, &[]);
    assert!(active(&e).is_empty());
    assert_eq!(e.sent.len(), 2, "the clear of a notified firing is notified");
    assert_eq!(e.rules[0].targets.len(), 1, "kept while its notification gap runs");
    e.set_waiting(Some(vec![waiting("0123456789abcdef", t0 + 120)]));
    run(&mut e, &mut f, t0 + 120, &[]);
    assert_eq!((active(&e).len(), e.sent.len()), (1, 2), "fired again, not notified");
    e.set_waiting(Some(Vec::new()));
    run(&mut e, &mut f, t0 + 180, &[]);
    run(&mut e, &mut f, t0 + 3700, &[]);
    assert!(e.rules[0].targets.is_empty(), "forgotten after the gap");
    e.notifier.shutdown();
}

/// Turning alerts off by a reload ends hooks still running.
#[cfg(unix)]
#[test]
fn alerts_off_ends_running_hooks() {
    let dir = crate::store::TmpDir::new("alerts-off-hooks");
    let extra = "command = \"sleep 30\"";
    let mut e = Engine::new(&cfg_with(&dir.0, &[("busy", "cpu > 90")], extra)).unwrap();
    let mut f = Feed::new(&[("cpu", 10)]);
    run(&mut e, &mut f, 1_800_000_000, &[("cpu", 95.0)]);
    assert_eq!(e.notifier.running(), 1);
    let t = std::time::Instant::now();
    e.stop();
    assert_eq!(e.notifier.running(), 0);
    assert!(t.elapsed() < std::time::Duration::from_secs(10), "{:?}", t.elapsed());
}
