//! Tracker tests on a synthetic home directory: made-up sessions, paths and
//! ids with the structure of the real logs.
use super::*;
use crate::store::TmpDir;
use std::io::Write;

fn iso(t: i64) -> String {
    let (y, m, d) = parse::civil_from_days(t.div_euclid(86400));
    let s = t.rem_euclid(86400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z", s / 3600, s % 3600 / 60, s % 60)
}

/// Local `hh:mm` on the day `days` before today: a fixed time of day, so a
/// fixture placed around it does not move across midnight with the clock.
fn local_at(days: i64, hh: i64, mm: i64) -> i64 {
    let now = sys::now();
    let tm = sys::local_tm(now);
    let noon = now - (tm.hour * 3600 + tm.min * 60 + tm.sec) as i64 + 12 * 3600 - days * 86400;
    // (a DST change between noon and `hh:mm` moves the clock: once more)
    let t = noon + (hh - 12) * 3600 + mm * 60;
    let tm = sys::local_tm(t);
    t + ((hh - tm.hour as i64) * 60 + mm - tm.min as i64) * 60 - tm.sec as i64
}

fn claude_line(t: i64, id: &str, out: u64) -> String {
    format!(
        r#"{{"type":"assistant","sessionId":"sess-a","cwd":"/nonexistent/u/proj","gitBranch":"main","isSidechain":false,"timestamp":"{}","requestId":"req-{id}","message":{{"id":"msg-{id}","model":"claude-haiku-5-5","usage":{{"input_tokens":100,"output_tokens":{out},"cache_read_input_tokens":1000,"cache_creation_input_tokens":0}},"content":[]}}}}"#,
        iso(t)
    ) + "\n"
}

fn codex_lines(t: i64, total_in: u64, total_out: u64) -> String {
    format!(
        r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{total_in},"cached_input_tokens":0,"output_tokens":{total_out},"reasoning_output_tokens":0}},"last_token_usage":{{"input_tokens":0,"output_tokens":0}}}},"rate_limits":{{"primary":{{"used_percent":20.0,"window_minutes":300,"resets_at":4102444800}}}}}}}}"#,
        iso(t)
    ) + "\n"
}

/// Append to a log, stamped with sys::now() as its mtime (the same as the
/// real clock, except when a test run moves the clock ahead).
fn append(p: &Path, s: &str) {
    sys::mkdirp(p.parent().unwrap()).unwrap();
    let mut f = std::fs::OpenOptions::new().append(true).create(true).open(p).unwrap();
    f.write_all(s.as_bytes()).unwrap();
    f.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos(sys::now_ns() as u64)).unwrap();
}

struct Setup {
    _home: TmpDir,
    _data: TmpDir,
    home: PathBuf,
    data: PathBuf,
}

fn setup() -> Setup {
    let home = TmpDir::new("agents-home");
    let data = TmpDir::new("agents-data");
    Setup { home: home.0.clone(), data: data.0.clone(), _home: home, _data: data }
}

fn opts(s: &Setup) -> Opts {
    Opts {
        home: s.home.clone(),
        claude_dir: None,
        codex_dir: None,
        opencode_dir: None,
        opencode_db: None,
        dir: s.data.join("agents"),
        retention: 30 * 86400,
        scan_secs: 5,
        read_per_pass: 1 << 20,
        watch: false,
    }
}

/// The state file's text and its journal's after it.
fn state_text(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(STATE_FILE)).unwrap() + &std::fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap_or_default()
}

fn value(reg: &Registry, s: &Sample, name: &str) -> Option<f64> {
    crate::collect::sval(reg, s, reg.find(name)?)
}

/// Usage turns into per-minute rates (tokens over the pass interval, held
/// until the next pass) and the per-day table; appends are read from the
/// offset; a restart from the state file counts nothing twice.
#[test]
fn series_rates_day_table_offsets_and_restart() {
    let st = setup();
    let now = sys::now();
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    // one response split over two lines, then another one
    append(&cl, &(claude_line(now, "1", 30) + &claude_line(now, "1", 30) + &claude_line(now, "2", 60)));
    let cx = st.home.join(".codex/sessions/2026/12/08/rollout-x.jsonl");
    append(
        &cx,
        &(format!(r#"{{"timestamp":"{}","type":"session_meta","payload":{{"id":"th-1","cwd":"/nonexistent/u/other"}}}}"#, iso(now))
            + "\n"
            + &codex_lines(now, 500, 50)),
    );

    let mut tr = Tracker::new(opts(&st));
    let mut reg = Registry::new();
    let mut s = Sample::new();
    s.reset(0, now);
    tr.tick(now, &mut reg, &mut s);
    assert_eq!(tr.file_count(), 2);
    // first pass: over scan_secs (5 s) -> x12 per minute
    assert_eq!(value(&reg, &s, "tok.claude.out"), Some(90.0 * 12.0));
    assert_eq!(value(&reg, &s, "tok.claude.in"), Some(200.0 * 12.0));
    assert_eq!(value(&reg, &s, "tok.codex.in"), Some(500.0 * 12.0));
    assert_eq!(value(&reg, &s, "tok.out"), Some(140.0 * 12.0));
    assert_eq!(value(&reg, &s, "ses.claude"), Some(1.0));
    assert_eq!(value(&reg, &s, "ses"), Some(2.0));
    assert_eq!(value(&reg, &s, "lim.codex.5h"), Some(20.0));
    // haiku 5.5 is in the price table; codex's model is not: no cost series
    assert!(value(&reg, &s, "tok.claude.cost").unwrap() > 0.0);
    assert_eq!(value(&reg, &s, "tok.codex.cost"), None);
    // a tick without a pass carries the same rates
    s.reset(reg.count(), now + 2);
    tr.tick(now + 2, &mut reg, &mut s);
    assert_eq!(value(&reg, &s, "tok.claude.out"), Some(90.0 * 12.0));

    let day = local_day(now);
    let row = tr.days.get(&(day.clone(), Kind::Claude, "claude-haiku-5-5".into(), "/nonexistent/u/proj".into())).cloned().unwrap();
    assert_eq!((row.reqs, row.sessions, row.u.out, row.u.cache_r), (2, 1, 90, 2000));

    // appended: only the new response counts, over the 10 s since
    append(&cl, &claude_line(now + 5, "3", 7));
    append(&cx, &codex_lines(now + 6, 600, 55));
    s.reset(reg.count(), now + 10);
    tr.tick(now + 10, &mut reg, &mut s);
    assert_eq!(value(&reg, &s, "tok.claude.out"), Some(7.0 * 6.0));
    assert_eq!(value(&reg, &s, "tok.codex.in"), Some(100.0 * 6.0));
    // nothing new: zero
    s.reset(reg.count(), now + 15);
    tr.tick(now + 15, &mut reg, &mut s);
    assert_eq!(value(&reg, &s, "tok.claude.out"), Some(0.0));

    // the stored minutes add up to the tokens: rate x seconds / 60
    let before = tr.days.clone();
    tr.save(now + 15);
    drop(tr);
    let mut tr = Tracker::new(opts(&st));
    assert_eq!(tr.days, before, "the day table survives a restart");
    tr.pass(now + 20);
    assert_eq!(tr.days, before, "a restart reads nothing twice");
    append(&cl, &claude_line(now + 21, "4", 1));
    tr.pass(now + 25);
    let row = tr.days.get(&(day, Kind::Claude, "claude-haiku-5-5".into(), "/nonexistent/u/proj".into())).unwrap();
    assert_eq!((row.reqs, row.u.out, row.sessions), (4, 98, 1));
}

/// A log first seen when it is older than the retention is not read back:
/// only what is appended later counts.
#[test]
fn old_logs_are_not_backfilled() {
    let st = setup();
    let now = sys::now();
    let cl = st.home.join(".claude/projects/-p/old.jsonl");
    append(&cl, &claude_line(now - 40 * 86400, "1", 30));
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs((now - 40 * 86400) as u64);
    std::fs::File::options().write(true).open(&cl).unwrap().set_modified(old).unwrap();
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    assert!(tr.days.is_empty());
    append(&cl, &claude_line(now, "2", 5));
    // a cold log is looked at about once a minute
    tr.pass(now + 5);
    assert!(tr.days.is_empty());
    tr.pass(now + 61);
    assert_eq!(tr.days.values().map(|r| r.u.out).sum::<u64>(), 5);
}

/// Responses copied into a fork's or a background session's log count once,
/// also after a restart. The cost a session logged at exit (`cost-state`,
/// subagents included) replaces a lower estimate, never a higher one; a
/// session moved to the background logs its parent's cost too, so its
/// figure is not used.
#[test]
fn claude_copies_count_once_and_logged_cost_is_preferred() {
    let st = setup();
    let now = sys::now();
    let dir = st.home.join(".claude/projects/-nonexistent-u-proj");
    let main = dir.join("sess-a.jsonl");
    let sub = dir.join("sess-a/subagents/agent-f.jsonl");
    append(&main, &(claude_line(now - 3, "1", 30) + &claude_line(now - 2, "2", 60)));
    // a fork starts with a copy of the parent's last response
    let side = |l: String| l.replace("\"isSidechain\":false", "\"isSidechain\":true");
    append(&sub, &(side(claude_line(now - 2, "2", 60)) + &side(claude_line(now - 1, "3", 10))));
    let cost_state = |sess: &str, usd: f64| {
        format!(
            r#"{{"type":"cost-state","sessionId":"{sess}","totalCostUSD":{usd},"modelUsage":{{"claude-haiku-5-5":{{"inputTokens":1,"outputTokens":1,"costUSD":{usd}}}}},"hasUnknownModelCost":false}}"#
        ) + "\n"
    };
    let claude = |tr: &Tracker| {
        let rows = tr.days.iter().filter(|((_, k, ..), _)| *k == Kind::Claude).map(|(_, r)| r);
        rows.fold((0, 0, 0.0), |(n, o, c), r| (n + r.reqs, o + r.u.out, c + r.u.cost.unwrap_or(0.0)))
    };
    // haiku 5.5: 100 in at $0.10, 1000 cache reads at $0.01, output at $0.50
    let resp = |out: f64| (100.0 * 0.10 + 1000.0 * 0.01 + out * 0.50) / 1e6;
    let est = resp(30.0) + resp(60.0) + resp(10.0);
    let near = |a: f64, b: f64| (a - b).abs() < 1e-12;

    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let (reqs, out, cost) = claude(&tr);
    assert_eq!((reqs, out), (3, 100), "the fork's copy is not counted");
    assert!(near(cost, est), "{cost} {est}");

    // logged at exit: more than the estimate (calls with no response line)
    append(&main, &(cost_state("sess-a", 0.5) + &cost_state("sess-a", 0.5)));
    tr.pass(now + 5);
    assert_eq!(claude(&tr).0, 3, "a logged cost is no request");
    assert!(near(claude(&tr).2, 0.5), "{}", claude(&tr).2);
    // a lower logged figure does not lower the estimate
    append(&main, &cost_state("sess-a", 1e-9));
    tr.pass(now + 10);
    assert!(near(claude(&tr).2, est));
    append(&main, &cost_state("sess-a", 0.5));
    tr.pass(now + 15);
    assert!(near(claude(&tr).2, 0.5));

    // after a restart, a session moved to the background copies the parent's
    // responses and logs the parent's cost with its own
    tr.save(now + 15);
    drop(tr);
    let mut tr = Tracker::new(opts(&st));
    let bg = |l: String| l.replace("sess-a", "sess-b");
    let derived = r#"{"type":"derived-from","v":1,"sessionId":"sess-b","sessions":[{"type":"claude_code_session","id":"sess-a","via":"background"}]}"#;
    let b = dir.join("sess-b.jsonl");
    append(&b, &(derived.to_string() + "\n" + &bg(claude_line(now - 3, "1", 30)) + &bg(claude_line(now - 2, "2", 60))));
    append(&b, &(bg(claude_line(now + 16, "4", 4)) + &cost_state("sess-b", 0.7)));
    tr.pass(now + 20);
    let (reqs, out, cost) = claude(&tr);
    assert_eq!((reqs, out), (4, 104));
    assert!(near(cost, 0.5 + resp(4.0)), "{cost}");
}

/// The live list: sessions with a recent log; details (ids, paths, titles)
/// only when asked for.
#[test]
fn live_list_details_and_privacy() {
    let st = setup();
    let now = sys::now();
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &(claude_line(now, "1", 30) + r#"{"type":"ai-title","aiTitle":"Secret plan","sessionId":"sess-a"}"# + "\n"));
    let sub = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a/subagents/agent-x.jsonl");
    append(&sub, &claude_line(now, "9", 11).replace("\"isSidechain\":false", "\"isSidechain\":true"));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let mut o = String::new();
    tr.write_json(&mut o, now, now - 86400, true);
    let v = json::parse(&o).unwrap();
    let live = v.get("live").and_then(json::Value::as_arr).unwrap();
    let mine: Vec<&json::Value> = live.iter().filter(|l| l.str_of("session") == "sess-a").collect();
    assert_eq!(mine.len(), 1, "the subagent log joins its session: {o}");
    assert_eq!(mine[0].num_of("out"), Some(41.0));
    assert_eq!(mine[0].num_of("subagents"), Some(1.0));
    assert_eq!(mine[0].str_of("title"), "Secret plan");
    assert_eq!(mine[0].str_of("cwd"), "/nonexistent/u/proj");
    assert!(v.get("days").and_then(json::Value::as_arr).is_some_and(|d| !d.is_empty() && d[0].get("repo").is_some()));
    let mut o = String::new();
    tr.write_json(&mut o, now, now - 86400, false);
    for secret in ["Secret plan", "/nonexistent", "sess-a", "\"repo\""] {
        assert!(!o.contains(secret), "{secret} leaked: {o}");
    }
}

#[test]
fn state_file_lines_that_do_not_parse_are_skipped() {
    let st = parse_state("bedside-agents 1\nF\tclaude\tx\nD\t2026-12-08\tclaude\t\"m\"\t\"r\"\t1\t2\t3\t4\t5\t-\t1\t1\t1\nL\tnope\t\"5h\"\t1\t2\t3\ngarbage\n");
    assert!(st.files.is_empty());
    assert_eq!(st.days.len(), 1);
    assert!(st.limits.is_empty());
    assert!(parse_state("something else\n").days.is_empty());
}

#[test]
fn periods_sum_calendar_days_per_kind() {
    let st = setup();
    let now = sys::now();
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-p.jsonl");
    // (noon: `now - 86400` is today or two days back near midnight after a
    // DST change)
    append(&cl, &(claude_line(local_at(3, 12, 0), "1", 30) + &claude_line(local_at(1, 12, 0), "2", 20) + &claude_line(now, "3", 10)));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let mut o = String::new();
    tr.write_json_with_jobs(&mut o, now, 0, false, &[], crate::proto::AGENTS_PERIODS, 0);
    let v = json::parse(&o).unwrap();
    let ps = v.get("periods").and_then(json::Value::as_arr).unwrap();
    let names: Vec<&str> = ps.iter().map(|p| p.str_of("name")).collect();
    assert_eq!(names, ["today", "yesterday", "7d", "30d"]);
    let out = |i: usize| ps[i].get("kinds").and_then(json::Value::as_arr).unwrap().first().and_then(|k| k.num_of("out"));
    // claude_line(.., out) answers: 30 three days ago, 20 yesterday, 10 now
    assert_eq!((out(0), out(1), out(2), out(3)), (Some(10.0), Some(20.0), Some(60.0), Some(60.0)), "{o}");
    assert_eq!(v.get("today").and_then(json::Value::as_arr).unwrap()[0].num_of("out"), Some(10.0));
    let mut plain = String::new();
    tr.write_json(&mut plain, now, 0, false);
    assert!(!plain.contains("\"periods\""), "only when asked");
}

#[test]
fn grok_sessions_count_each_turn_once_with_state_and_cwd() {
    let st = setup();
    let now = sys::now();
    let dir = st.home.join(".grok/sessions/%2Fnonexistent%2Fgrokproj/01-sess");
    sys::mkdirp(&dir).unwrap();
    let turn = |n: i64, t: i64| {
        format!(
            r#"{{"turnNumber":{n},"endedAt":"{}","inputTokens":1000,"outputTokens":50,"cachedReadTokens":800,"cacheCreationTokens":0,"reasoningTokens":20,"costUsdTicks":20000000000,"primaryModelId":"grok-4.7-build"}}"#,
            iso(t)
        )
    };
    let usage = |turns: &[String]| format!(r#"{{"sessionId":"01-sess","session":{{}},"turns":[{}]}}"#, turns.join(","));
    std::fs::write(dir.join("usage.json"), usage(&[turn(1, now - 60)])).unwrap();
    std::fs::write(dir.join("summary.json"), r#"{"generated_title":"Made-up grok task"}"#).unwrap();
    let ev = dir.join("events.jsonl");
    append(&ev, &format!("{{\"ts\":\"{}\",\"type\":\"turn_started\",\"session_id\":\"01-sess\",\"model_id\":\"grok-4.7\"}}\n", iso(now - 70)));
    append(&ev, &format!("{{\"ts\":\"{}\",\"type\":\"turn_ended\"}}\n", iso(now - 60)));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let f = tr.files.iter().find(|f| f.kind == Some(Kind::Grok)).expect("found");
    assert_eq!((f.ctx.sum.inp, f.ctx.sum.cache_r, f.ctx.sum.out), (200, 800, 50));
    assert_eq!(f.ctx.sum.cost, Some(2.0), "ticks of 1e-10 USD");
    assert_eq!((f.ctx.cwd.as_str(), f.ctx.title.as_str(), f.ctx.turn_open), ("/nonexistent/grokproj", "Made-up grok task", false));
    // the next turn starts, then ends with usage.json rewritten: only turn 2 is new
    append(&ev, &format!("{{\"ts\":\"{}\",\"type\":\"turn_started\"}}\n", iso(now - 5)));
    tr.pass(now + 5);
    assert!(tr.files.iter().find(|f| f.kind == Some(Kind::Grok)).unwrap().ctx.turn_open);
    std::fs::write(dir.join("usage.json"), usage(&[turn(1, now - 60), turn(2, now)])).unwrap();
    append(&ev, &format!("{{\"ts\":\"{}\",\"type\":\"turn_ended\"}}\n", iso(now)));
    tr.pass(now + 10);
    let f = tr.files.iter().find(|f| f.kind == Some(Kind::Grok)).unwrap();
    assert_eq!((f.ctx.sum.inp, f.ctx.seq), (400, 2));
    assert!(super::procs::classify("grok-1.0.104", &[]) == Some(Kind::Grok));
    assert_eq!(super::percent_decode("%2Fa%20b%zz"), "/a b%zz");
}

/// With change notification (inotify, FSEvents), a quiet log is not
/// stat'ed pass after pass; an append is read once its event comes, and a
/// new log in a new directory is found at the next pass, not at the next
/// 30 s discovery. Without it (Windows) this test has nothing to check.
#[test]
fn watched_logs_are_looked_at_on_events_only() {
    if watch::Watch::new().is_none() {
        return;
    }
    let st = setup();
    let mut t = sys::now();
    let proj = st.home.join(".claude/projects/-nonexistent-u-proj");
    let cl = proj.join("sess-a.jsonl");
    append(&cl, &claude_line(t - 30, "1", 10));
    for i in 0..50 {
        append(&st.home.join(format!(".codex/sessions/2026/12/0{}/rollout-q{i}.jsonl", i % 9 + 1)), &codex_lines(t - 3 * 86400, 10, 1));
    }
    let mut tr = Tracker::new(Opts { watch: true, ..opts(&st) });
    let out = |tr: &Tracker| tr.days.values().map(|r| r.u.out).sum::<u64>();
    // settle: the first passes stat everything (and FSEvents' start asks
    // for a full look)
    let mut last = u64::MAX;
    for _ in 0..40 {
        tr.pass(t);
        if tr.fs_ops == last {
            break;
        }
        last = tr.fs_ops;
        std::thread::sleep(std::time::Duration::from_millis(100));
        t += 1;
    }
    assert!(tr.files.iter().all(|f| f.watched), "every log's directory is watched");
    assert_eq!(out(&tr), 10 + 50);
    let ops = tr.fs_ops;
    for _ in 0..5 {
        t += 1;
        tr.pass(t);
    }
    assert_eq!(tr.fs_ops, ops, "nothing changed: nothing stat'ed or listed");

    let wait = |tr: &mut Tracker, t: &mut i64, want: u64| {
        for _ in 0..200 {
            *t += 1;
            tr.pass(*t);
            if out(tr) == want {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("not read: {} of {want}", out(tr));
    };
    append(&cl, &claude_line(t, "2", 7));
    wait(&mut tr, &mut t, 67);
    let ops = tr.fs_ops;
    assert!(ops - last < 25, "only what the events name, not the 50 others: {} ops", ops - last);
    // a new session in a new project folder
    let other = st.home.join(".claude/projects/-nonexistent-u-other");
    append(&other.join("sess-b.jsonl"), &claude_line(t, "3", 5));
    wait(&mut tr, &mut t, 72);
    // that folder removed and made again (inotify drops its watch): its
    // new log is found, and what is appended to it later is read too
    std::fs::remove_dir_all(&other).unwrap();
    append(&other.join("sess-c.jsonl"), &claude_line(t, "4", 3));
    wait(&mut tr, &mut t, 75);
    for _ in 0..3 {
        t += 1;
        tr.pass(t);
    }
    append(&other.join("sess-c.jsonl"), &claude_line(t, "5", 2));
    wait(&mut tr, &mut t, 77);
}

/// macOS: a log that may be written but gets no kqueue watch of its own
/// (out of descriptors) is polled, as FSEvents would only report its
/// writes when the writer closes it.
#[cfg(target_os = "macos")]
#[test]
fn logs_without_their_own_watch_are_polled() {
    let st = setup();
    let mut t = sys::now();
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &claude_line(t - 30, "1", 10));
    let mut tr = Tracker::new(Opts { watch: true, ..opts(&st) });
    tr.pass(t);
    let w = tr.watch.as_mut().expect("FSEvents");
    w.limit_files(0);
    for f in &mut tr.files {
        w.forget_file(&f.path);
        f.poke = true;
    }
    for _ in 0..3 {
        t += 1;
        tr.pass(t);
    }
    assert!(tr.files.iter().all(|f| f.watched && f.unreported));
    let ops = tr.fs_ops;
    for _ in 0..5 {
        t += 1;
        tr.pass(t);
    }
    assert!(tr.fs_ops - ops >= 5, "stat'ed every pass: {} ops", tr.fs_ops - ops);
}

/// A Copilot session's background subagents (in its own log) count as
/// working subagents of the session until they finish.
#[test]
fn copilot_background_subagents_are_listed_as_working() {
    let st = setup();
    let now = sys::now();
    let ev = st.home.join(".copilot/session-state/c-sess/events.jsonl");
    append(
        &ev,
        &format!(
            "{{\"type\":\"session.start\",\"data\":{{\"sessionId\":\"c-sess\",\"context\":{{\"cwd\":\"/nonexistent/cp\"}}}},\"timestamp\":\"{}\"}}\n",
            iso(now - 60)
        ),
    );
    append(&ev, "{\"type\":\"subagent.started\",\"data\":{\"toolCallId\":\"call_1\"},\"agentId\":\"a1\"}\n");
    append(&ev, "{\"type\":\"subagent.started\",\"data\":{\"toolCallId\":\"call_2\"},\"agentId\":\"a2\"}\n");
    append(&ev, "{\"type\":\"subagent.completed\",\"data\":{\"toolCallId\":\"call_1\"},\"agentId\":\"a1\"}\n");
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let row = |tr: &mut Tracker| {
        let mut o = String::new();
        tr.write_json(&mut o, now, now - 86400, true);
        let v = json::parse(&o).unwrap();
        let l = v.get("live").and_then(json::Value::as_arr).unwrap().iter().find(|l| l.str_of("kind") == "copilot").cloned().unwrap();
        (l.num_of("subagents"), l.num_of("subs_active"))
    };
    assert_eq!(row(&mut tr), (Some(1.0), Some(1.0)));
    // the log replaced by a shorter one (read from its start again): its
    // starts are not counted on top of the ones counted before
    let start: String = std::fs::read_to_string(&ev).unwrap().lines().take(3).map(|l| format!("{l}\n")).collect();
    let tmp = ev.with_extension("tmp");
    std::fs::write(&tmp, &start).unwrap();
    std::fs::rename(&tmp, &ev).unwrap();
    tr.pass(now + 5);
    assert_eq!(row(&mut tr), (Some(2.0), Some(2.0)));
    append(&ev, "{\"type\":\"subagent.completed\",\"data\":{\"toolCallId\":\"call_1\"},\"agentId\":\"a1\"}\n");
    append(&ev, "{\"type\":\"subagent.failed\",\"data\":{\"toolCallId\":\"call_2\"},\"agentId\":\"a2\"}\n");
    tr.pass(now + 10);
    assert_eq!(row(&mut tr), (Some(0.0), Some(0.0)));
}

/// The rates count the token kinds the request asks for; an older
/// client's request (no skip bits) counts them all.
#[test]
fn rates_leave_out_the_kinds_asked() {
    let st = setup();
    let now = sys::now();
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    // 100 input, 30 output, 1000 cache reads
    append(&cl, &claude_line(now, "1", 30));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let tok_min = |tr: &mut Tracker, flags: u8| {
        let mut o = String::new();
        tr.write_json_with_jobs(&mut o, now, 0, false, &[], flags, 0);
        let v = json::parse(&o).unwrap();
        let live = v.get("live").and_then(json::Value::as_arr).unwrap()[0].num_of("tok_min").unwrap();
        let spark: f64 = v.get("spark").and_then(json::Value::as_arr).unwrap().iter().filter_map(json::Value::as_f64).sum();
        (live, spark)
    };
    use crate::proto::{AGENTS_SKIP_CACHED, AGENTS_SKIP_INPUT};
    assert_eq!(tok_min(&mut tr, 0), (1130.0, 1130.0));
    assert_eq!(tok_min(&mut tr, AGENTS_SKIP_CACHED), (130.0, 130.0));
    assert_eq!(tok_min(&mut tr, AGENTS_SKIP_CACHED | AGENTS_SKIP_INPUT), (30.0, 30.0));
}

/// Days older than the last three go to the days file, written only when
/// they change; a restart reads both; a custom period comes with the
/// usual ones, and `oldest` says how far back the rows go.
#[test]
fn old_days_have_their_own_file_and_custom_periods_reach_them() {
    let st = setup();
    let now = sys::now();
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &(claude_line(now - 60 * 86400, "1", 30) + &claude_line(now - 10 * 86400, "2", 20) + &claude_line(now, "3", 10)));
    let mut tr = Tracker::new(opts(&st));
    tr.o.retention = 365 * 86400;
    tr.pass(now);
    tr.save(now);
    let dir = st.data.join("agents");
    let state = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
    let days = std::fs::read_to_string(dir.join(DAYS_FILE)).unwrap();
    assert_eq!((state.matches("\nD\t").count(), days.matches("\nD\t").count()), (1, 2), "{state}\n{days}");
    // unchanged old days: not written again
    let t0 = std::fs::metadata(dir.join(DAYS_FILE)).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    tr.save(now + 1);
    assert_eq!(std::fs::metadata(dir.join(DAYS_FILE)).unwrap().modified().unwrap(), t0);
    // a restart has all three days
    let mut tr2 = Tracker::new(opts(&st));
    tr2.o.retention = 365 * 86400;
    tr2.load();
    assert_eq!(tr2.days.len(), 3);
    let mut o = String::new();
    tr2.write_json_with_jobs(&mut o, now, 0, false, &[], crate::proto::AGENTS_PERIODS, 90);
    let v = json::parse(&o).unwrap();
    let ps = v.get("periods").and_then(json::Value::as_arr).unwrap();
    let p90 = ps.iter().find(|p| p.str_of("name") == "90d").expect("the custom period");
    let out = p90.get("kinds").and_then(json::Value::as_arr).unwrap()[0].num_of("out");
    assert_eq!(out, Some(60.0));
    assert_eq!(v.str_of("oldest"), local_day(now - 60 * 86400));
    // 7 and 30 are among the usual ones: not twice
    let mut o = String::new();
    tr2.write_json_with_jobs(&mut o, now, 0, false, &[], crate::proto::AGENTS_PERIODS, 30);
    assert_eq!(o.matches("\"30d\"").count(), 1);
}

#[test]
fn seen_keys_live_in_their_own_appended_file() {
    let st = setup();
    let now = sys::now();
    let dir = st.data.join("agents");
    sys::mkdirp(&dir).unwrap();
    // an older version's state file, with its K line
    std::fs::write(dir.join(STATE_FILE), format!("bedside-agents 1\nK\t{}\tabc\n", now.div_euclid(86400) * 86400)).unwrap();
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &claude_line(now, "1", 30));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.save(now);
    let state = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
    let seen = std::fs::read_to_string(dir.join(SEEN_FILE)).unwrap();
    assert!(!state.contains("\nK\t"), "moved out: {state}");
    assert!(seen.contains("abc") && seen.matches("\nK\t").count() == 1, "{seen}");
    assert!(state.matches("msg-").count() <= 1, "one id per log: {state}");
    // a new response goes into the journal with its offsets, then is
    // appended at the next compaction, not the whole file rewritten
    append(&cl, &claude_line(now + 1, "2", 30));
    tr.pass(now + 5);
    tr.save(now + 5);
    assert_eq!(std::fs::read_to_string(dir.join(SEEN_FILE)).unwrap(), seen);
    assert!(std::fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap().contains("\nK\t"));
    tr.compact_now().unwrap();
    let seen2 = std::fs::read_to_string(dir.join(SEEN_FILE)).unwrap();
    assert!(seen2.starts_with(&seen) && seen2.matches("\nK\t").count() == 2, "{seen2}");
    // a restart knows all three keys: the same response in another log is not counted again
    let mut tr2 = Tracker::new(opts(&st));
    tr2.load();
    assert_eq!(tr2.seen.keys.len(), 3);
    assert!(!tr2.seen.first("msg-2/req-2", now));
}

#[test]
fn state_file_keeps_minutes_and_start_hashes() {
    // input/cached/output per minute; an older version's "minute:total" is dropped
    let st = parse_state("bedside-agents 1\nS\t\"/l/a.jsonl\"\tff\t29000:1/8/1,29001:20\nP\t29001:3/20/7\nS\tbroken\n");
    assert_eq!(st.minutes, vec![(PathBuf::from("/l/a.jsonl"), 0xff, vec![(29000, [1, 8, 1])])]);
    assert_eq!(st.spark, vec![(29001, [3, 20, 7])]);
}

#[test]
fn omp_remote_mirrors_are_not_this_machines_sessions() {
    let base = Path::new("/h/.omp/agent/sessions");
    assert!(super::is_remote_mirror(base, &base.join("remote-nas/--home-x--/s.jsonl")));
    assert!(!super::is_remote_mirror(base, &base.join("--Users-x--/s.jsonl")));
    assert!(!super::is_remote_mirror(Path::new("/h/.pi/agent/sessions"), Path::new("/h/.pi/agent/sessions/remote-x/s.jsonl")));
}

#[test]
fn git_roots_and_worktrees() {
    let d = TmpDir::new("agents-git");
    let repo = d.0.join("repo");
    sys::mkdirp(repo.join(".git/worktrees/wt1")).unwrap();
    sys::mkdirp(repo.join("src/deep")).unwrap();
    let wt = d.0.join("wts/wt1");
    sys::mkdirp(wt.join("sub")).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}/.git/worktrees/wt1\n", repo.display())).unwrap();
    let r = repo.to_string_lossy().into_owned();
    assert_eq!(git_root(&repo.join("src/deep").to_string_lossy()), (r.clone(), String::new()));
    assert_eq!(git_root(&wt.join("sub").to_string_lossy()), (r, "wt1".to_string()));
    assert_eq!(base("/a/b/c/"), "c");
}

/// A process takes the newest log of its working directory; one whose
/// agent changed directory is found by its Claude project folder; a log
/// below the process's directory goes to a process left without one.
#[test]
fn processes_are_matched_to_their_logs() {
    let st = setup();
    let now = sys::now();
    let line = |cwd: &str, sess: &str, id: &str| claude_line(now, id, 5).replace("/nonexistent/u/proj", cwd).replace("sess-a", sess);
    // launched in /nonexistent/w, now working in /nonexistent/w/repo
    append(&st.home.join(".claude/projects/-nonexistent-w/s-moved.jsonl"), &line("/nonexistent/w/repo", "s-moved", "1"));
    append(&st.home.join(".claude/projects/-nonexistent-x/s-x.jsonl"), &line("/nonexistent/x", "s-x", "2"));
    append(&st.home.join(".claude/projects/-nonexistent-y-sub/s-y.jsonl"), &line("/nonexistent/y/sub", "s-y", "3"));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let agent = |pid: i32, cwd: &str| procs::Agent { kind: Some(Kind::Claude), pid, cwd: cwd.into(), rss: 1, nprocs: 1, ..procs::Agent::default() };
    tr.procs = vec![agent(10, "/nonexistent/y"), agent(11, "/nonexistent/w"), agent(12, "/nonexistent/x"), agent(13, "/nonexistent/z")];
    let live = tr.live(now, 0);
    let pid_of = |s: &str| live.iter().find(|l| l.session == s).map(|l| l.pid);
    assert_eq!(pid_of("s-moved"), Some(11));
    assert_eq!(pid_of("s-x"), Some(12));
    assert_eq!(pid_of("s-y"), Some(10));
    assert!(live.iter().any(|l| l.pid == 13 && l.session.is_empty()), "a process without a log is listed");
    assert_eq!(live.len(), 4);
}

/// A session whose own turn ended works while a subagent does (a
/// background one in a long tool run writes nothing for minutes); the
/// count of working subagents is reported apart from the total.
#[test]
fn a_session_works_while_its_subagents_do() {
    let st = setup();
    let now = sys::now();
    let stop = |t: i64, id: &str, why: &str| claude_line(t, id, 5).replace(r#""content":[]"#, &format!(r#""stop_reason":"{why}","content":[]"#));
    let dir = st.home.join(".claude/projects/-nonexistent-u-proj");
    append(&dir.join("sess-a.jsonl"), &stop(now, "1", "end_turn"));
    let sub = |n: &str| dir.join("sess-a/subagents").join(format!("agent-{n}.jsonl"));
    let side = |l: String| l.replace(r#""isSidechain":false"#, r#""isSidechain":true"#);
    append(&sub("bg"), &side(stop(now, "2", "tool_use")));
    append(&sub("done"), &side(stop(now, "3", "end_turn")));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.procs = vec![procs::Agent { kind: Some(Kind::Claude), pid: 10, cwd: "/nonexistent/u/proj".into(), rss: 1, nprocs: 1, ..procs::Agent::default() }];
    // five minutes later: nothing written since
    let l = tr.live(now + 300, 0).into_iter().find(|l| l.session == "sess-a").unwrap();
    assert_eq!((l.state, l.subs, l.subs_active), ("working", 2, 1));
    // the background subagent finishes: the session is idle
    append(&sub("bg"), &side(stop(now, "4", "end_turn")));
    tr.pass(now + 300);
    tr.procs = vec![procs::Agent { kind: Some(Kind::Claude), pid: 10, cwd: "/nonexistent/u/proj".into(), rss: 1, nprocs: 1, ..procs::Agent::default() }];
    let l = tr.live(now + 600, 0).into_iter().find(|l| l.session == "sess-a").unwrap();
    assert_eq!((l.state, l.subs_active), ("idle", 0));
    // so it waits for input (alert rules), since its log's last write
    let w = tr.waiting_of_procs(now + 600);
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!((w[0].kind, w[0].session.as_str(), w[0].place.as_str()), ("claude", "sess-a", "proj"));
    assert!((now - 5..=now + 5).contains(&w[0].since), "{} vs {now}", w[0].since);
    // not while it works, nor once its process is gone
    assert!(tr.waiting_of_procs(now).is_empty());
    tr.procs.clear();
    assert!(tr.waiting_of_procs(now + 600).is_empty());
}

// ---------------------------------------------------------------- OpenCode

/// OpenCode fixtures: small SQLite files built with the `sqlite3` shell
/// (the same one the tracker reads them with), with the tables and columns
/// of OpenCode 2.x (`session_v2`, `session_message`) or 1.x (`session`,
/// `message`), made-up ids, paths and text. Without `sqlite3` these tests
/// say so and pass.
mod oc {
    use super::*;
    use std::process::{Child, Command, Stdio};

    pub const V2: &str = "PRAGMA journal_mode=WAL;
        CREATE TABLE project (id text PRIMARY KEY, worktree text NOT NULL);
        CREATE TABLE session_v2 (id text PRIMARY KEY, project_id text NOT NULL, parent_id text, slug text NOT NULL, directory text NOT NULL, title text,
            version text NOT NULL, cost real DEFAULT 0 NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL, future_col text);
        CREATE TABLE session_message (id text PRIMARY KEY, session_id text NOT NULL, type text NOT NULL, seq integer NOT NULL,
            time_created integer NOT NULL, time_updated integer NOT NULL, data text NOT NULL, future_col blob);
        CREATE INDEX session_message_time_created_idx ON session_message (time_created);\n";

    pub fn sqlite3() -> Option<PathBuf> {
        let b = opencode::sqlite3();
        if b.is_none() {
            eprintln!("sqlite3 not found: OpenCode fixture test skipped");
        }
        b
    }

    /// Run a script on `db` (created when missing).
    pub fn run(db: &Path, script: &str) {
        let mut c = Command::new(sqlite3().unwrap())
            .args(["-init", "/dev/null", "-batch", "-bail"])
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
        assert!(c.wait().unwrap().success(), "fixture script failed");
    }

    /// A process holding `db` with a script run and not finished (its
    /// stdin stays open until `release`). It waits for the lock: the
    /// test's own probes hold a shared lock for a moment.
    pub fn hold(db: &Path, script: &str) -> Child {
        let mut c = Command::new(sqlite3().unwrap())
            .args(["-init", "/dev/null", "-batch", "-cmd", ".timeout 10000"])
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        c.stdin.as_mut().unwrap().write_all(script.as_bytes()).unwrap();
        c.stdin.as_mut().unwrap().flush().unwrap();
        c
    }

    pub fn release(mut c: Child, script: &str) {
        let mut i = c.stdin.take().unwrap();
        i.write_all(script.as_bytes()).unwrap();
        drop(i);
        assert!(c.wait().unwrap().success());
    }

    /// Whether a reader that does not wait gets "database is locked".
    pub fn locked(db: &Path) -> bool {
        let o = Command::new(sqlite3().unwrap())
            .args(["-init", "/dev/null", "-readonly", "-batch", "-bail", "-cmd", ".timeout 0"])
            .arg(db)
            .arg("SELECT count(*) FROM sqlite_master;")
            .output()
            .unwrap();
        !o.status.success()
    }

    pub fn session(id: &str, parent: Option<&str>, dir: &str, t_ms: i64) -> String {
        let p = parent.map_or("NULL".to_string(), |p| format!("'{p}'"));
        format!(
            "INSERT INTO session_v2 (id, project_id, parent_id, slug, directory, title, version, time_created, time_updated) VALUES ('{id}', 'prj', {p}, 'slug', '{dir}', 'Made-up title', '2.0.0', {t_ms}, {t_ms});\n"
        )
    }

    /// An assistant message; `done` None: still streaming (no tokens yet).
    pub fn message(id: &str, ses: &str, t_ms: i64, done: Option<i64>, tok: [u64; 5], cost: f64) -> String {
        let data = match done {
            Some(c) => format!(
                r#"{{"agent":"build","model":{{"id":"made-up-model","providerID":"made-up","variant":"x"}},"content":[{{"type":"text","text":"made-up reply"}}],"time":{{"created":{t_ms},"completed":{c}}},"tokens":{{"input":{},"output":{},"reasoning":{},"cache":{{"read":{},"write":{}}}}},"cost":{cost},"finish":"stop","future":{{"x":1}}}}"#,
                tok[0], tok[1], tok[2], tok[3], tok[4]
            ),
            None => format!(r#"{{"agent":"build","model":{{"id":"made-up-model"}},"content":[],"time":{{"created":{t_ms}}}}}"#),
        };
        format!(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES ('{id}', '{ses}', 'assistant', 0, {t_ms}, {}, '{data}');\n",
            done.unwrap_or(t_ms)
        )
    }

    pub fn db_path(st: &Setup) -> PathBuf {
        let d = st.home.join(".local/share/opencode");
        sys::mkdirp(&d).unwrap();
        d.join("opencode.db")
    }

    pub fn day_rows(tr: &Tracker) -> Vec<DayRow> {
        tr.days.iter().filter(|((_, k, _, _), _)| *k == Kind::OpenCode).map(|(_, r)| r.clone()).collect()
    }

    pub fn total(tr: &Tracker) -> DayRow {
        let mut t = DayRow::default();
        for r in day_rows(tr) {
            t.u.add(&r.u);
            t.reqs += r.reqs;
        }
        t
    }
}

/// Completed assistant messages are counted once (tokens, the cost OpenCode
/// recorded); streaming, invalid, user and old ones are not; a subagent's
/// session joins its parent's; a WAL database nobody has open is read as
/// immutable (no -wal or -shm is created); new messages are read after a
/// change, and a restart counts nothing twice.
#[test]
fn opencode_messages_sessions_and_restart() {
    if oc::sqlite3().is_none() {
        return;
    }
    let st = setup();
    let db = oc::db_path(&st);
    let now = sys::now();
    let ms = now * 1000;
    let mut script = String::from(oc::V2);
    script += &oc::session("ses-a", None, "/nonexistent/oc/proj", ms - 60_000);
    script += &oc::session("ses-b", Some("ses-a"), "/nonexistent/oc/proj", ms - 50_000);
    script += &oc::message("msg-1", "ses-a", ms - 40_000, Some(ms - 30_000), [100, 20, 5, 1000, 50], 0.01);
    script += &oc::message("msg-2", "ses-b", ms - 25_000, Some(ms - 20_000), [10, 2, 0, 0, 0], 0.002);
    script += &oc::message("msg-3", "ses-a", ms - 10_000, None, [0; 5], 0.0);
    script += &oc::message("msg-old", "ses-a", ms - 40 * 86_400_000, Some(ms - 40 * 86_400_000 + 1000), [7, 7, 0, 0, 0], 0.5);
    script += &format!("INSERT INTO session_message VALUES ('msg-bad', 'ses-a', 'assistant', 1, {ms}, {ms}, 'not json', NULL);\n");
    script += &format!(
        "INSERT INTO session_message VALUES ('msg-user', 'ses-a', 'user', 2, {ms}, {ms}, '{{\"time\":{{\"completed\":{ms}}},\"tokens\":{{\"input\":9}}}}', NULL);\n"
    );
    oc::run(&db, &script);
    // closed: SQLite removes the -wal and -shm files (macOS's keeps an
    // empty -wal and the -shm, which mean the same once nobody has it open)
    let side = || ["opencode.db-wal", "opencode.db-shm"].map(|n| db.with_file_name(n).exists());
    if side()[0] {
        assert_eq!(sys::file_size(db.with_file_name("opencode.db-wal")), Some(0));
        for n in ["opencode.db-wal", "opencode.db-shm"] {
            let _ = std::fs::remove_file(db.with_file_name(n));
        }
    }
    let before = side();
    assert_eq!(before, [false, false]);

    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.settle(now);
    assert_eq!(side(), before, "a database nobody has open is read without creating files next to it");
    let t = oc::total(&tr);
    assert_eq!((t.reqs, t.u.inp, t.u.out, t.u.reason, t.u.cache_r, t.u.cache_w), (2, 110, 27, 5, 1000, 50));
    assert!((t.u.cost.unwrap() - 0.012).abs() < 1e-9, "{:?}", t.u.cost);
    assert_eq!(oc::day_rows(&tr).len(), 1);
    assert_eq!(tr.kinds_present(), [Kind::OpenCode]);
    let open = |tr: &Tracker, s: &str| tr.files.iter().find(|f| f.path.to_string_lossy().ends_with(&format!("#{s}"))).unwrap().ctx.turn_open;
    // ses-a's newest message is the user's (and a response streams): its
    // turn is open; the subagent's last response ended
    assert_eq!((open(&tr, "ses-a"), open(&tr, "ses-b")), (true, false));

    let mut reg = Registry::new();
    let mut s = Sample::new();
    s.reset(0, now);
    tr.tick(now, &mut reg, &mut s);
    assert_eq!(value(&reg, &s, "tok.opencode.out"), Some(0.0), "completed before the tracker started: the day table only");
    assert_eq!(value(&reg, &s, "ses.opencode"), Some(1.0), "the subagent session is not counted on its own");

    let mut o = String::new();
    tr.write_json(&mut o, now, now - 86400, true);
    let v = json::parse(&o).unwrap();
    let live = v.get("live").and_then(json::Value::as_arr).unwrap();
    let a: Vec<&json::Value> = live.iter().filter(|l| l.str_of("kind") == "opencode").collect();
    assert_eq!(a.len(), 1, "{o}");
    assert_eq!((a[0].str_of("session"), a[0].str_of("cwd"), a[0].str_of("title")), ("ses-a", "/nonexistent/oc/proj", "Made-up title"));
    assert_eq!((a[0].num_of("subagents"), a[0].num_of("out")), (Some(1.0), Some(27.0)));
    assert!(!o.contains("made-up reply"), "message text never leaves SQLite");

    // the streaming message completes, and a new one: only those count
    let q0 = tr.oc[0].queries;
    let tokens = r#"{"input":1,"output":1,"reasoning":0,"cache":{"read":0,"write":0}}"#;
    oc::run(
        &db,
        &(format!(
            "UPDATE session_message SET time_updated = {}, data = json_set(data, '$.time.completed', {}, '$.tokens', json('{tokens}'), '$.cost', 0) WHERE id = 'msg-3';\n",
            ms + 1000,
            ms + 1000
        ) + &oc::message("msg-4", "ses-a", ms + 2000, Some(ms + 3000), [3, 3, 0, 0, 0], 0.001)),
    );
    tr.pass(now + 5);
    tr.settle(now + 5);
    let t = oc::total(&tr);
    assert_eq!((t.reqs, t.u.inp, t.u.out), (4, 114, 31));
    assert!(!open(&tr, "ses-a"), "the newest message is a completed response that called no tool");
    s.reset(reg.count(), now + 5);
    tr.tick(now + 5, &mut reg, &mut s);
    assert!(value(&reg, &s, "tok.opencode.out").unwrap() > 0.0);
    assert!(value(&reg, &s, "tok.opencode.cost").unwrap() > 0.0);
    // unchanged: no query
    let q1 = tr.oc[0].queries;
    assert!(q1 > q0);
    tr.pass(now + 10);
    tr.settle(now + 10);
    assert_eq!(tr.oc[0].queries, q1);

    let before = tr.days.clone();
    tr.save(now + 10);
    drop(tr);
    let mut tr = Tracker::new(opts(&st));
    // a change that adds no message
    oc::run(&db, "INSERT INTO project VALUES ('prj', '/nonexistent/oc');\n");
    tr.pass(now + 15);
    tr.settle(now + 15);
    assert!(tr.oc[0].queries > 0);
    assert_eq!(tr.days, before, "a restart counts nothing twice");
    assert_eq!(tr.oc[0].errors, 0, "{}", tr.oc[0].last_err);
}

/// No database, a database that appears empty (zero bytes, as OpenCode
/// creates it) or with its tables but no rows, and one that goes away.
#[test]
fn opencode_missing_and_empty_databases() {
    if oc::sqlite3().is_none() {
        return;
    }
    let st = setup();
    let now = sys::now();
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.settle(now);
    assert!(tr.oc.is_empty() && tr.kinds_present().is_empty());

    let db = oc::db_path(&st);
    std::fs::write(&db, b"").unwrap();
    tr.pass(now + 31);
    tr.settle(now + 31);
    assert_eq!(tr.oc.len(), 1);
    assert_eq!((tr.oc[0].queries, tr.oc[0].errors), (1, 0), "a probe finds no tables: {}", tr.oc[0].last_err);
    tr.pass(now + 36);
    tr.settle(now + 36);
    assert_eq!(tr.oc[0].queries, 1, "an unchanged database is not queried again");

    oc::run(&db, oc::V2);
    tr.pass(now + 41);
    tr.settle(now + 41);
    assert_eq!((tr.oc[0].queries, tr.oc[0].errors), (3, 0), "probe and query: {}", tr.oc[0].last_err);
    assert!(oc::day_rows(&tr).is_empty());

    std::fs::remove_file(&db).unwrap();
    tr.pass(now + 72);
    tr.settle(now + 72);
    assert!(tr.oc.is_empty());
    assert!(tr.days.is_empty());
}

/// Schema drift: unknown columns and JSON keys are ignored, optional
/// session columns that are missing read as empty, OpenCode 1.x's tables
/// are read, and a database with neither is left alone without errors.
#[test]
fn opencode_schema_drift() {
    if oc::sqlite3().is_none() {
        return;
    }
    let now = sys::now();
    let ms = now * 1000;
    let case = |script: &str| -> (Setup, Tracker) {
        let st = setup();
        oc::run(&oc::db_path(&st), script);
        let mut tr = Tracker::new(opts(&st));
        tr.pass(now);
        tr.settle(now);
        assert_eq!(tr.oc[0].errors, 0, "{}", tr.oc[0].last_err);
        (st, tr)
    };
    // 2.x without parent_id and title, with columns it does not know
    let v2_lean = "PRAGMA journal_mode=WAL;
        CREATE TABLE session_v2 (id text PRIMARY KEY, directory text NOT NULL, shiny_new text, time_created integer);
        CREATE TABLE session_message (id text PRIMARY KEY, extra_first integer, session_id text NOT NULL, type text NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL, data text NOT NULL, extra_last text);\n"
        .to_string()
        + &format!("INSERT INTO session_v2 VALUES ('s1', '/nonexistent/lean', 'x', {ms});\n")
        + &format!(
            "INSERT INTO session_message VALUES ('m1', 7, 's1', 'assistant', {ms}, {ms}, '{{\"time\":{{\"completed\":{ms}}},\"tokens\":{{\"input\":4,\"output\":6,\"reasoning\":1,\"cache\":{{\"read\":2,\"write\":0}},\"newKind\":5}},\"model\":{{\"id\":\"m\"}},\"cost\":0.25}}', 'y');\n"
        );
    let (_st, tr) = case(&v2_lean);
    let t = oc::total(&tr);
    assert_eq!((t.reqs, t.u.inp, t.u.out, t.u.cache_r, t.u.cost), (1, 4, 7, 2, Some(0.25)));
    assert!(tr.files.iter().any(|f| f.kind == Some(Kind::OpenCode) && f.ctx.cwd == "/nonexistent/lean" && f.ctx.title.is_empty()));

    // 1.x: `message` (role, modelID, path.cwd in the JSON) and `session`
    let v1 = "CREATE TABLE session (id text PRIMARY KEY, project_id text, parent_id text, directory text NOT NULL, title text NOT NULL, time_created integer, time_updated integer);
        CREATE TABLE message (id text PRIMARY KEY, session_id text NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL, data text NOT NULL);\n"
        .to_string()
        + &format!("INSERT INTO session VALUES ('s1', 'p', NULL, '/nonexistent/v1', 'Made-up', {ms}, {ms});\n")
        + &format!("INSERT INTO message VALUES ('m1', 's1', {ms}, {ms}, '{{\"role\":\"assistant\",\"modelID\":\"m1\",\"providerID\":\"p\",\"path\":{{\"cwd\":\"/nonexistent/v1/sub\",\"root\":\"/nonexistent/v1\"}},\"time\":{{\"created\":{ms},\"completed\":{ms}}},\"tokens\":{{\"input\":8,\"output\":1,\"reasoning\":0,\"cache\":{{\"read\":0,\"write\":3}}}},\"cost\":0}}');\n")
        + &format!("INSERT INTO message VALUES ('m2', 's1', {ms}, {ms}, '{{\"role\":\"user\",\"time\":{{\"created\":{ms},\"completed\":{ms}}},\"tokens\":{{\"input\":100}}}}');\n");
    let (_st, tr) = case(&v1);
    let t = oc::total(&tr);
    assert_eq!((t.reqs, t.u.inp, t.u.out, t.u.cache_w, t.u.cost), (1, 8, 1, 3, Some(0.0)));
    assert!(tr.files.iter().any(|f| f.kind == Some(Kind::OpenCode) && f.ctx.cwd == "/nonexistent/v1/sub"));

    // tables it does not know
    let (_st, tr) = case("CREATE TABLE conversation (id text, body text);\nINSERT INTO conversation VALUES ('x', 'made-up');\n");
    assert_eq!(oc::total(&tr).reqs, 0);
    assert_eq!(tr.oc[0].queries, 1);
}

/// A session's turn is open while its newest message is a prompt not
/// answered yet, a response still running or one that called tools; a
/// response that ended (or failed) and 2.x's `idle` close it. Message
/// shapes from OpenCode 2.x and 1.x databases, with made-up ids and text.
#[test]
fn opencode_turns() {
    if oc::sqlite3().is_none() {
        return;
    }
    let now = sys::now();
    let ms = now * 1000;
    for v2 in [true, false] {
        let st = setup();
        let db = oc::db_path(&st);
        let mut tr = Tracker::new(opts(&st));
        if v2 {
            oc::run(&db, &(oc::V2.to_string() + &oc::session("ses-t", None, "/nonexistent/oc/turns", ms - 60_000)));
        } else {
            oc::run(
                &db,
                &format!(
                    "CREATE TABLE session (id text PRIMARY KEY, project_id text, parent_id text, directory text NOT NULL, title text NOT NULL, time_created integer, time_updated integer);
                     CREATE TABLE message (id text PRIMARY KEY, session_id text NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL, data text NOT NULL);
                     INSERT INTO session VALUES ('ses-t', 'p', NULL, '/nonexistent/oc/turns', 'Made-up', {ms}, {ms});\n"
                ),
            );
        }
        let steps: &[(&str, &str, bool)] = &[
            ("user", r#"{"time":{"created":T}}"#, true),
            ("assistant", r#"{"agent":"build","content":[{"type":"tool"}],"finish":"tool-calls","time":{"created":T,"completed":T}}"#, true),
            // its tools run (OpenCode completes the message after them)
            ("assistant", r#"{"agent":"build","content":[{"type":"tool"}],"time":{"created":T}}"#, true),
            ("assistant", r#"{"agent":"build","content":[{"type":"text"}],"finish":"stop","time":{"created":T,"completed":T}}"#, false),
            ("idle", r#"{"time":{"created":T},"outcome":"succeeded"}"#, false),
            ("synthetic", r#"{"text":"made-up","time":{"created":T}}"#, true),
            ("system", r#"{"time":{"created":T}}"#, true),
            ("assistant", r#"{"agent":"build","content":[],"error":{"name":"MessageAbortedError"},"time":{"created":T,"completed":T}}"#, false),
        ];
        let mut n = 0;
        for (i, (ty, data, open)) in steps.iter().enumerate() {
            if !v2 && !matches!(*ty, "user" | "assistant") {
                continue;
            }
            n += 1;
            let t = ms - 50_000 + i as i64 * 1000;
            let data = data.replace('T', &t.to_string());
            let sql = if v2 {
                format!(
                    "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES ('m{i}', 'ses-t', '{ty}', {i}, {t}, {t}, '{data}');\n"
                )
            } else {
                let data = data.replacen('{', &format!("{{\"role\":\"{ty}\","), 1);
                format!("INSERT INTO message VALUES ('m{i}', 'ses-t', {t}, {t}, '{data}');\n")
            };
            oc::run(&db, &sql);
            tr.pass(now + n * 5);
            tr.settle(now + n * 5);
            assert_eq!(tr.oc[0].errors, 0, "{}", tr.oc[0].last_err);
            // a session is listed from its first prompt
            let f = tr.files.iter().find(|f| f.kind == Some(Kind::OpenCode)).expect("listed");
            assert_eq!(f.ctx.turn_open, *open, "v2 {v2}, after {ty} {data}");
        }
    }
}

/// A fresh start finds the turns opened up to `OPEN_SECS` ago (a tool run
/// or a prompt waiting 20 minutes), and an idle marker or a response
/// arriving after a quiet spell closes them.
#[test]
fn opencode_quiet_turns() {
    if oc::sqlite3().is_none() {
        return;
    }
    let now = sys::now();
    let ms = now * 1000;
    let t = ms - 20 * 60_000;
    for v2 in [true, false] {
        let st = setup();
        let db = oc::db_path(&st);
        let ins = |id: &str, ses: &str, ty: &str, t: i64, data: &str| {
            let data = data.replace('T', &t.to_string());
            if v2 {
                format!(
                    "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES ('{id}', '{ses}', '{ty}', 0, {t}, {t}, '{data}');\n"
                )
            } else {
                let data = data.replacen('{', &format!("{{\"role\":\"{ty}\","), 1);
                format!("INSERT INTO message VALUES ('{id}', '{ses}', {t}, {t}, '{data}');\n")
            }
        };
        let schema = if v2 {
            oc::V2.to_string() + &oc::session("s-tool", None, "/nonexistent/oc/q", ms) + &oc::session("s-ask", None, "/nonexistent/oc/q", ms)
        } else {
            "CREATE TABLE session (id text PRIMARY KEY, project_id text, parent_id text, directory text NOT NULL, title text NOT NULL, time_created integer, time_updated integer);
             CREATE TABLE message (id text PRIMARY KEY, session_id text NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL, data text NOT NULL);
             INSERT INTO session VALUES ('s-tool', 'p', NULL, '/nonexistent/oc/q', 'Made-up', 0, 0);
             INSERT INTO session VALUES ('s-ask', 'p', NULL, '/nonexistent/oc/q', 'Made-up', 0, 0);\n"
                .to_string()
        };
        oc::run(
            &db,
            &(schema
                + &ins("m1", "s-tool", "user", t - 1000, r#"{"time":{"created":T}}"#)
                + &ins("m2", "s-tool", "assistant", t, r#"{"finish":"tool-calls","time":{"created":T,"completed":T}}"#)
                + &ins("m3", "s-ask", "user", t, r#"{"time":{"created":T}}"#)),
        );
        let mut tr = Tracker::new(opts(&st));
        tr.pass(now);
        tr.settle(now);
        assert_eq!(tr.oc[0].errors, 0, "{}", tr.oc[0].last_err);
        let open = |tr: &Tracker, ses: &str| tr.files.iter().find(|f| f.kind == Some(Kind::OpenCode) && f.ctx.session == ses).map(|f| f.ctx.turn_open);
        assert_eq!((open(&tr, "s-tool"), open(&tr, "s-ask")), (Some(true), Some(true)), "v2 {v2}");
        let (close, ty, data) = if v2 {
            ("idle", "idle", r#"{"time":{"created":T},"outcome":"succeeded"}"#)
        } else {
            ("m5", "assistant", r#"{"finish":"stop","time":{"created":T,"completed":T}}"#)
        };
        oc::run(
            &db,
            &(ins("m4", "s-ask", "assistant", ms - 1000, r#"{"finish":"stop","time":{"created":T,"completed":T}}"#)
                + &ins(close, "s-tool", ty, ms - 1000, data)),
        );
        tr.pass(now + 5);
        tr.settle(now + 5);
        assert_eq!((open(&tr, "s-tool"), open(&tr, "s-ask")), (Some(false), Some(false)), "v2 {v2}");
    }
}

/// A locked database (a writer holding an exclusive lock in rollback-journal
/// mode) fails the query without blocking or counting anything, and is read
/// on a later try. In WAL mode a writer's open transaction is not seen until
/// it commits, and does not block the read.
#[test]
fn opencode_locked_and_busy_databases() {
    if oc::sqlite3().is_none() {
        return;
    }
    let st = setup();
    let db = oc::db_path(&st);
    let now = sys::now();
    let ms = now * 1000;
    let base = oc::V2.replace("PRAGMA journal_mode=WAL;", "PRAGMA journal_mode=DELETE;")
        + &oc::session("s1", None, "/nonexistent/l", ms)
        + &oc::message("m1", "s1", ms - 5000, Some(ms - 4000), [1, 1, 0, 0, 0], 0.0);
    oc::run(&db, &base);
    let holder = oc::hold(&db, &format!("BEGIN EXCLUSIVE;\n{}", oc::message("m2", "s1", ms - 3000, Some(ms - 2000), [2, 2, 0, 0, 0], 0.0)));
    let t0 = sys::mono_ns();
    while !oc::locked(&db) {
        assert!(sys::mono_ns() - t0 < 10_000_000_000, "the holder did not take the lock");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut tr = Tracker::new(opts(&st));
    let w0 = sys::mono_ns();
    tr.pass(now);
    tr.settle(now);
    assert!(sys::mono_ns() - w0 < 5_000_000_000, "a locked database fails within the busy timeout");
    assert_eq!(tr.oc[0].errors, 1);
    assert!(tr.oc[0].last_err.contains("locked"), "{}", tr.oc[0].last_err);
    assert_eq!(oc::total(&tr).reqs, 0);
    oc::release(holder, "COMMIT;\n");
    // tried again after the back-off
    tr.pass(now + 5);
    tr.settle(now + 5);
    assert_eq!(oc::total(&tr).reqs, 0);
    tr.pass(now + 16);
    tr.settle(now + 16);
    assert_eq!(oc::total(&tr).reqs, 2, "{}", tr.oc[0].last_err);
    // watched (see `watch`): an event names the database, the query fails,
    // and the retry is not taken for the answer before it
    tr.oc[0].watched = true;
    // (discovery would set it from the directory's watch again)
    tr.next_discover = i64::MAX;
    oc::run(&db, &oc::message("m3", "s1", ms - 1500, Some(ms - 1200), [3, 3, 0, 0, 0], 0.0));
    let holder = oc::hold(&db, &format!("BEGIN EXCLUSIVE;\n{}", oc::message("m4", "s1", ms - 1000, Some(ms - 500), [4, 4, 0, 0, 0], 0.0)));
    let t0 = sys::mono_ns();
    while !oc::locked(&db) {
        assert!(sys::mono_ns() - t0 < 10_000_000_000, "the holder did not take the lock");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    tr.oc[0].poke = true;
    tr.pass(now + 20);
    tr.settle(now + 20);
    assert_eq!(tr.oc[0].errors, 2);
    oc::release(holder, "COMMIT;\n");
    tr.pass(now + 40);
    tr.settle(now + 40);
    assert_eq!(oc::total(&tr).reqs, 4, "{}", tr.oc[0].last_err);

    // WAL: a transaction in progress is not seen, and does not block
    let st = setup();
    let db = oc::db_path(&st);
    oc::run(
        &db,
        &(oc::V2.to_string() + &oc::session("s1", None, "/nonexistent/w", ms) + &oc::message("m1", "s1", ms - 5000, Some(ms - 4000), [1, 1, 0, 0, 0], 0.0)),
    );
    let holder = oc::hold(&db, &format!("BEGIN IMMEDIATE;\n{}", oc::message("m2", "s1", ms - 3000, Some(ms - 2000), [2, 2, 0, 0, 0], 0.0)));
    std::thread::sleep(std::time::Duration::from_millis(300));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.settle(now);
    assert_eq!((oc::total(&tr).reqs, tr.oc[0].errors), (1, 0), "{}", tr.oc[0].last_err);
    oc::release(holder, "COMMIT;\n");
    tr.pass(now + 5);
    tr.settle(now + 5);
    assert_eq!(oc::total(&tr).reqs, 2, "{}", tr.oc[0].last_err);
}

/// More messages than a batch, all completed in the same millisecond, are
/// paged by (time, id) and each counted once; a message that has been
/// streaming for longer than the active window keeps its session active.
#[test]
fn opencode_paging_and_long_replies() {
    if oc::sqlite3().is_none() {
        return;
    }
    let st = setup();
    let db = oc::db_path(&st);
    let now = sys::now();
    let ms = now * 1000;
    let n = opencode::BATCH + 3;
    let data =
        format!(r#"{{"time":{{"created":{ms},"completed":{ms}}},"tokens":{{"input":1,"output":0,"reasoning":0,"cache":{{"read":0,"write":0}}}},"cost":0}}"#);
    let script = oc::V2.to_string()
        + &oc::session("s1", None, "/nonexistent/p", ms)
        + &oc::session("s2", None, "/nonexistent/q", ms - 3_600_000)
        + &format!("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n}) INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) SELECT printf('m%05d', i), 's1', 'assistant', i, {ms}, {ms}, '{data}' FROM n;\n")
        // created an hour ago, still streaming
        + &format!("INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES ('long', 's2', 'assistant', 0, {}, {ms}, '{{}}');\n", ms - 3_600_000);
    oc::run(&db, &script);
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.settle(now);
    assert_eq!(tr.oc[0].errors, 0, "{}", tr.oc[0].last_err);
    assert_eq!(oc::total(&tr).reqs, n as u64);
    assert!(tr.files.iter().any(|f| f.kind == Some(Kind::OpenCode) && f.ctx.session == "s2" && f.mtime >= now - 1), "the long reply's session is active");
}

/// A tracker that reads after every change (the query skips rows by
/// `time_updated`) counts the same as one that reads the final database at
/// once: a message updated in place while it streams counts once, with its
/// tokens at completion; an update after completion counts nothing; a
/// message another process commits late (completed before the cursor) and
/// a reply that ran for hours are counted.
#[test]
fn opencode_incremental_reads_match_a_full_read() {
    if oc::sqlite3().is_none() {
        return;
    }
    let st = setup();
    let db = oc::db_path(&st);
    let now = sys::now();
    let ms = now * 1000;
    let streaming = |id: &str, tok: u64, upd: i64| {
        format!(
            "UPDATE session_message SET time_updated = {upd}, data = json_set(data, '$.tokens', json('{{\"input\":{tok},\"output\":{tok},\"reasoning\":0,\"cache\":{{\"read\":0,\"write\":0}}}}')) WHERE id = '{id}';\n"
        )
    };
    let complete = |id: &str, tok: u64, at: i64| {
        format!(
            "UPDATE session_message SET time_updated = {at}, data = json_set(data, '$.time.completed', {at}, '$.tokens', json('{{\"input\":{tok},\"output\":{},\"reasoning\":1,\"cache\":{{\"read\":{},\"write\":2}}}}'), '$.cost', 0.001) WHERE id = '{id}';\n",
            tok * 2,
            tok * 10
        )
    };
    let steps: Vec<String> = vec![
        oc::V2.to_string()
            + &oc::session("s1", None, "/nonexistent/inc", ms - 7_200_000)
            + &oc::session("s2", Some("s1"), "/nonexistent/inc", ms - 7_200_000)
            + &oc::message("old", "s1", ms - 3_600_000, Some(ms - 3_500_000), [5, 5, 0, 0, 0], 0.01)
            // a reply that started two hours ago and still runs
            + &oc::message("long", "s1", ms - 7_200_000, None, [0; 5], 0.0)
            + &oc::message("m1", "s1", ms, None, [0; 5], 0.0),
        streaming("m1", 3, ms + 1000) + &streaming("long", 50, ms + 1000),
        streaming("m1", 7, ms + 2000) + &oc::message("m2", "s2", ms + 2000, None, [0; 5], 0.0),
        complete("m1", 9, ms + 3000) + &streaming("m2", 4, ms + 3000),
        // after completion: another write of the row (same tokens)
        format!("UPDATE session_message SET time_updated = {} WHERE id = 'm1';\n", ms + 4000) + &complete("m2", 6, ms + 4000),
        // another process commits late: completed three minutes before the
        // cursor
        oc::message("late", "s2", ms - 200_000, Some(ms + 4000 - 180_000), [11, 1, 0, 0, 0], 0.002) + &complete("long", 70, ms + 5000),
        oc::message("m3", "s1", ms + 6000, Some(ms + 6500), [1, 1, 0, 0, 0], 0.0),
    ];
    let mut tr = Tracker::new(opts(&st));
    for (i, s) in steps.iter().enumerate() {
        oc::run(&db, s);
        let t = now + 5 * i as i64;
        tr.pass(t);
        tr.settle(t);
        assert_eq!(tr.oc[0].errors, 0, "{}", tr.oc[0].last_err);
    }
    let inc = oc::total(&tr);
    assert_eq!(inc.reqs, 6, "old, m1, m2, late, long, m3");
    assert_eq!(inc.u.inp, 5 + 9 + 6 + 11 + 70 + 1);

    // the same database read once
    let st2 = setup();
    let db2 = oc::db_path(&st2);
    oc::run(&db, "PRAGMA wal_checkpoint(TRUNCATE);\n");
    std::fs::copy(&db, &db2).unwrap();
    let mut full = Tracker::new(opts(&st2));
    let t = now + 5 * steps.len() as i64;
    full.pass(t);
    full.settle(t);
    assert_eq!(full.oc[0].errors, 0, "{}", full.oc[0].last_err);
    // the same rows, costs added in another order
    let same = |a: &DayRow, b: &DayRow| {
        let tok = |r: &DayRow| (r.u.inp, r.u.out, r.u.cache_r, r.u.cache_w, r.u.reason, r.reqs);
        assert_eq!(tok(a), tok(b));
        assert!((a.u.cost.unwrap() - b.u.cost.unwrap()).abs() < 1e-12, "{a:?} {b:?}");
    };
    same(&oc::total(&full), &inc);
    let (a, b) = (oc::day_rows(&full), oc::day_rows(&tr));
    assert_eq!(a.len(), b.len());
    a.iter().zip(&b).for_each(|(a, b)| same(a, b));
}

/// The state file keeps each database's cursor and the ids counted near it.
#[test]
fn opencode_state_lines() {
    let st = parse_state("bedside-agents 1\nO\t\"/nonexistent/opencode.db\"\t1796724000000\t[[1796724000000,\"msg-1\"],[\"bad\"]]\nO\tbroken\n");
    assert_eq!(st.opencode.len(), 1);
    assert_eq!(st.opencode[0], (PathBuf::from("/nonexistent/opencode.db"), 1796724000000, vec![(1796724000000, "msg-1".to_string())]));
}

/// Live sessions emit per-minute sparklines and link to agent-coord jobs by
/// process tree descent, worktree/agent name, or repository.
#[test]
fn link_sessions_to_jobs_and_session_spark() {
    let st = setup();
    let now = sys::now();
    let ts = iso(now - 2);
    let claude = st.home.join(".claude/projects/-w-wt-a/s1.jsonl");
    append(
        &claude,
        &format!(
            r#"{{"type":"user","sessionId":"s1","cwd":"/w/wt-a","timestamp":"{ts}","message":{{"content":"build"}}}}
{{"type":"assistant","sessionId":"s1","cwd":"/w/wt-a","timestamp":"{ts}","message":{{"id":"m1","model":"claude-opus-5-5","usage":{{"input_tokens":500,"output_tokens":200}}}}}}
"#
        ),
    );
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.procs_at_ns = sys::mono_ns();
    tr.procs =
        vec![procs::Agent { kind: Some(Kind::Claude), pid: 500, start: 1, cwd: "/w/wt-a".into(), cpu_ns: 0, rss: 1024, nprocs: 2, pids: vec![500, 501] }];
    let jobs = vec![
        crate::links::JobLink { lease: "L10".into(), label: "build".into(), agent: "other".into(), repo: "".into(), pid: 501, cpu_h: 0.25, mem_peak: 2 << 30 },
        crate::links::JobLink { lease: "L11".into(), label: "test".into(), agent: "wt-a".into(), repo: "".into(), pid: 0, cpu_h: 0.5, mem_peak: 1 << 30 },
        crate::links::JobLink {
            lease: "L99".into(),
            label: "unrelated".into(),
            agent: "elsewhere".into(),
            repo: "/other/repo".into(),
            pid: 999,
            cpu_h: 1.0,
            mem_peak: 1 << 30,
        },
    ];
    let mut out = String::new();
    tr.write_json_with_jobs(&mut out, now, 0, true, &jobs, 0, 0);
    let v = json::parse(&out).unwrap();
    let row = &v.get("live").unwrap().as_arr().unwrap()[0];
    let sp = row.get("spark").unwrap().as_arr().unwrap();
    assert_eq!(sp.len(), 60);
    assert!(sp.iter().any(|x| x.as_f64() == Some(700.0)), "per-session spark missing 700: {out}");
    let linked: Vec<&str> = row.get("jobs").unwrap().as_arr().unwrap().iter().filter_map(|x| x.as_str()).collect();
    assert_eq!(linked, ["L10", "L11"]);
    assert!((row.num_of("jobs_cpu_h").unwrap() - 0.75).abs() < 0.01);
    assert_eq!(row.num_of("jobs_mem_peak").unwrap() as u64, 2 << 30);
    let matched = tr.match_jobs(now, &jobs, true);
    assert_eq!(matched.len(), 2);
    assert_eq!(matched[0].lease, "L10");
    assert_eq!(matched[0].kind, "claude");
    assert_eq!(matched[0].session, "s1");
    // without details, session id is omitted
    let nodet = tr.match_jobs(now, &jobs, false);
    assert_eq!(nodet[0].kind, "claude");
    assert!(nodet[0].session.is_empty());
}

fn set_mtime(p: &Path, t: i64) {
    let m = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(t as u64);
    std::fs::File::options().write(true).open(p).unwrap().set_modified(m).unwrap();
}

fn codex_meta(t: i64) -> String {
    format!(r#"{{"timestamp":"{}","type":"session_meta","payload":{{"id":"th-1","cwd":"/nonexistent/u/other"}}}}"#, iso(t)) + "\n"
}

fn out_total(tr: &Tracker) -> u64 {
    tr.days.values().map(|r| r.u.out).sum()
}

/// A log quiet for a week moves to the cold file at the first save; the
/// state file keeps only the others; a restart reads both and counts
/// nothing twice; an unchanged cold file is not written again.
#[test]
fn quiet_logs_move_to_the_cold_file_and_survive_a_restart() {
    let st = setup();
    let now = sys::now();
    let old = st.home.join(".claude/projects/-nonexistent-u-proj/sess-old.jsonl");
    append(&old, &claude_line(now - 10 * 86400, "1", 30).replace("sess-a", "sess-old"));
    set_mtime(&old, now - 10 * 86400);
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &claude_line(now, "2", 5));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    assert_eq!(out_total(&tr), 35);
    tr.save(now);
    let dir = st.data.join("agents");
    let state = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
    let cold = std::fs::read_to_string(dir.join(COLD_FILE)).unwrap();
    assert!(!state.contains("sess-old") && state.contains("sess-a.jsonl"), "{state}");
    assert_eq!(cold.matches("\nC\t").count(), 1, "{cold}");
    assert!(cold.contains("sess-old") && !cold.contains("sess-a.jsonl"), "{cold}");
    let t0 = std::fs::metadata(dir.join(COLD_FILE)).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    drop(tr);
    let mut tr = Tracker::new(opts(&st));
    assert_eq!(tr.file_count(), 2);
    let f = tr.files.iter().find(|f| f.path == old).unwrap();
    assert!(f.cold && f.head != 0 && f.off > 0 && f.ctx.session == "sess-old" && f.ctx.sum.out == 30);
    tr.pass(now + 5);
    tr.pass(now + 70);
    assert_eq!(out_total(&tr), 35, "a restart reads nothing twice");
    // the first save after a start chooses the cold logs again: the same
    // ones, so the file is left as it is
    tr.dirty = true;
    tr.save(now + 70);
    assert_eq!(std::fs::metadata(dir.join(COLD_FILE)).unwrap().modified().unwrap(), t0);
    assert!(!std::fs::read_to_string(dir.join(STATE_FILE)).unwrap().contains("sess-old"));
}

/// A cold log that grows again is read on from its offset (Codex's
/// cumulative totals kept: only the new tokens count), goes back to the
/// state file, whose line wins after a restart before the cold file is
/// written again; a deleted cold log leaves the cold file at its next write.
#[test]
fn a_cold_log_that_grows_resumes_from_its_offset() {
    let st = setup();
    let now = sys::now();
    let cx = st.home.join(".codex/sessions/2026/12/01/rollout-x.jsonl");
    append(&cx, &(codex_meta(now - 9 * 86400) + &codex_lines(now - 9 * 86400, 500, 50)));
    set_mtime(&cx, now - 9 * 86400);
    let gone = st.home.join(".codex/sessions/2026/12/01/rollout-y.jsonl");
    append(&gone, &(codex_meta(now - 9 * 86400) + &codex_lines(now - 9 * 86400, 100, 10)));
    set_mtime(&gone, now - 9 * 86400);
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    assert_eq!(out_total(&tr), 60);
    tr.save(now);
    let dir = st.data.join("agents");
    assert_eq!(std::fs::read_to_string(dir.join(COLD_FILE)).unwrap().matches("\nC\t").count(), 2);
    drop(tr);
    let mut tr = Tracker::new(opts(&st));
    // the first save after a start chooses the cold logs: the same two
    tr.pass(now + 5);
    tr.dirty = true;
    tr.save(now + 5);
    // resumed: the cumulative totals go on from the cold line's
    append(&cx, &codex_lines(now + 30, 700, 58));
    tr.pass(now + 30);
    tr.pass(now + 100);
    assert_eq!(out_total(&tr), 68, "only the new tokens");
    let f = tr.files.iter().find(|f| f.path == cx).unwrap();
    assert!(!f.cold);
    tr.save(now + 100);
    let state = state_text(&dir);
    assert!(state.contains("rollout-x"), "back in the state file (its journal): {state}");
    let cold = std::fs::read_to_string(dir.join(COLD_FILE)).unwrap();
    assert!(cold.contains("rollout-x"), "the cold file is not rewritten for it yet");
    // a restart now: the state file's newer line wins over the cold one
    drop(tr);
    let mut tr = Tracker::new(opts(&st));
    assert_eq!(tr.file_count(), 2);
    tr.pass(now + 105);
    tr.pass(now + 170);
    assert_eq!(out_total(&tr), 68, "nothing counted twice");
    append(&cx, &codex_lines(now + 171, 800, 60));
    tr.pass(now + 175);
    assert_eq!(out_total(&tr), 70);
    // a day later: the cold file is chosen again, without the deleted log
    // and the active one
    std::fs::remove_file(&gone).unwrap();
    tr.next_discover = 0;
    tr.pass(now + 86400 + 200);
    tr.dirty = true;
    tr.save(now + 86400 + 200);
    let cold = std::fs::read_to_string(dir.join(COLD_FILE)).unwrap();
    assert_eq!(cold.matches("\nC\t").count(), 0, "{cold}");
}

/// A state file from before the cold file (every log an `F` line) loads
/// as it is; the first save moves its quiet logs to the cold file.
#[test]
fn an_older_state_file_migrates_on_the_first_save() {
    let st = setup();
    let now = sys::now();
    let old = st.home.join(".claude/projects/-nonexistent-u-proj/sess-old.jsonl");
    let text = claude_line(now - 20 * 86400, "1", 30).replace("sess-a", "sess-old");
    append(&old, &text);
    set_mtime(&old, now - 20 * 86400);
    let (dev, ino) = sys::file_id(&old).unwrap();
    let dir = st.data.join("agents");
    sys::mkdirp(&dir).unwrap();
    let ctx = r#"{"session":"sess-old","cwd":"/nonexistent/u/proj","branch":"main","model":"claude-haiku-5-5","title":"","sub":false,"seq":0,"first":1,"last":1,"ids":[],"tot":[0,0,0,0,0],"sum":[100,30,1000,0,0],"cost":null}"#;
    let day = local_day(now - 20 * 86400);
    // the path as a JSON string, as a save writes it (Windows backslashes)
    let mut path = String::new();
    json::write_str(&mut path, &old.to_string_lossy());
    let state = format!(
        "bedside-agents 1\nF\tclaude\t{dev}\t{ino}\t{}\t{}\t\"{day}\"\t0\t{path}\t{ctx}\nS\t{path}\tab\t\nD\t{day}\tclaude\t\"claude-haiku-5-5\"\t\"\"\t100\t30\t1000\t0\t0\t-\t1\t1\t1\n",
        text.len(),
        now - 20 * 86400,
    );
    std::fs::write(dir.join(STATE_FILE), state).unwrap();
    let mut tr = Tracker::new(opts(&st));
    assert_eq!(tr.file_count(), 1);
    assert!(!tr.files[0].cold);
    tr.pass(now);
    tr.pass(now + 70);
    assert_eq!(out_total(&tr), 30, "the old line's offset holds");
    tr.dirty = true;
    tr.save(now + 70);
    let state = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
    let cold = std::fs::read_to_string(dir.join(COLD_FILE)).unwrap();
    assert!(!state.contains("\nF\t") && !state.contains("\nS\t"), "{state}");
    assert!(cold.contains("sess-old") && cold.contains("\tab\t"), "head kept: {cold}");
    drop(tr);
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now + 80);
    tr.pass(now + 150);
    assert_eq!(out_total(&tr), 30);
}

/// The live list leaves out sessions quiet for 15 minutes unless a running
/// process can take one; reconciling a session finds its subagent logs.
#[test]
fn live_list_skips_quiet_sessions_no_process_can_take() {
    let st = setup();
    let now = sys::now();
    let line = |cwd: &str, sess: &str, id: &str, t: i64| claude_line(t, id, 5).replace("/nonexistent/u/proj", cwd).replace("sess-a", sess);
    let a = st.home.join(".claude/projects/-nonexistent-a/s-a.jsonl");
    append(&a, &line("/nonexistent/a", "s-a", "1", now - 3600));
    set_mtime(&a, now - 3600);
    let b = st.home.join(".claude/projects/-nonexistent-b/s-b.jsonl");
    append(&b, &line("/nonexistent/b", "s-b", "2", now - 3600));
    set_mtime(&b, now - 3600);
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    assert!(tr.live(now, 0).is_empty());
    tr.procs = vec![procs::Agent { kind: Some(Kind::Claude), pid: 7, cwd: "/nonexistent/b/".into(), rss: 1, nprocs: 1, ..procs::Agent::default() }];
    let live = tr.live(now, 0);
    assert_eq!(live.len(), 1);
    assert_eq!((live[0].session.as_str(), live[0].pid, live[0].u.out), ("s-b", 7, 5));
}

/// Scaling with a year of logs (issue #55): 8000 synthetic Claude logs over
/// 365 days. Prints the bytes a steady-state save writes, the time of a live
/// request and of reconciling every pending log. Run with
/// `cargo test --release scaling_with_a_year_of_logs -- --ignored --nocapture`.
#[test]
#[ignore]
fn scaling_with_a_year_of_logs() {
    let st = setup();
    let now = sys::now();
    let n = 8000usize;
    let cost_state = |sess: &str| {
        format!(
            r#"{{"type":"cost-state","sessionId":"{sess}","totalCostUSD":0.5,"modelUsage":{{"claude-haiku-5-5":{{"inputTokens":1,"outputTokens":1,"costUSD":0.5}}}},"hasUnknownModelCost":false}}"#
        ) + "\n"
    };
    let mut hot = PathBuf::new();
    for i in 0..n {
        let age = (i as i64) * 365 * 86400 / n as i64;
        let t = now - age;
        let proj = format!("-nonexistent-u-proj{}", i % 400);
        let cwd = format!("/nonexistent/u/proj{}", i % 400);
        let sess = format!("{:08x}-0000-4000-8000-{:012x}", i, i);
        let dir = st.home.join(".claude/projects").join(&proj);
        let (p, side) = if i % 4 == 3 {
            let parent = format!("{:08x}-0000-4000-8000-{:012x}", i - 1, i - 1);
            (dir.join(&parent).join("subagents").join(format!("agent-{i}.jsonl")), true)
        } else {
            (dir.join(format!("{sess}.jsonl")), false)
        };
        let mut s = String::new();
        for r in 0..3 {
            let mut l =
                claude_line(t - 10 + r, &format!("{i}-{r}-0123456789abcdef0123456789abcdef"), 40).replace("/nonexistent/u/proj", &cwd).replace("sess-a", &sess);
            if side {
                l = l.replace("\"isSidechain\":false", "\"isSidechain\":true");
            }
            s.push_str(&l);
        }
        if !side {
            s.push_str(&format!(r#"{{"type":"ai-title","aiTitle":"Synthetic session number {i} doing some work","sessionId":"{sess}"}}"#));
            s.push('\n');
            s.push_str(&cost_state(&sess));
        }
        append(&p, &s);
        let m = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(t as u64);
        std::fs::File::options().write(true).open(&p).unwrap().set_modified(m).unwrap();
        if i == 0 {
            hot = p;
        }
    }
    let mut o = opts(&st);
    o.retention = 365 * 86400 + 86400;
    o.read_per_pass = usize::MAX / 2;
    let mut tr = Tracker::new(o);
    let t0 = std::time::Instant::now();
    tr.pass(now);
    println!("first pass: {} logs, {:?}", tr.file_count(), t0.elapsed());
    tr.save(now);
    let dir = st.data.join("agents");
    let sizes = |d: &Path| -> BTreeMap<String, (u64, std::time::SystemTime)> {
        std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .map(|e| {
                let m = e.metadata().unwrap();
                (e.file_name().to_string_lossy().into_owned(), (m.len(), m.modified().unwrap()))
            })
            .collect()
    };
    let a = sizes(&dir);
    println!("after first save: {a:?}");
    std::thread::sleep(std::time::Duration::from_millis(20));
    // steady state: one session active
    append(&hot, &claude_line(now + 5, "hot-1", 7).replace("sess-a", "hot"));
    tr.pass(now + 5);
    tr.save(now + 300);
    let b = sizes(&dir);
    let written: u64 = b.iter().filter(|(k, v)| a.get(*k).is_none_or(|x| x.1 != v.1)).map(|(_, v)| v.0).sum();
    println!("steady-state save writes {written} bytes: {b:?}");
    // a live request, with a few agent processes running
    tr.procs = (0..8)
        .map(|j| procs::Agent {
            kind: Some(Kind::Claude),
            pid: 100 + j,
            cwd: format!("/nonexistent/u/proj{}", j * 7),
            rss: 1,
            nprocs: 1,
            ..procs::Agent::default()
        })
        .collect();
    let t1 = std::time::Instant::now();
    let reps = 50;
    let mut listed = 0;
    for _ in 0..reps {
        listed = tr.live(now + 300, 0).len();
    }
    println!("live(): {:?} per call, {listed} sessions", t1.elapsed() / reps);
    let procs = std::mem::take(&mut tr.procs);
    let t1 = std::time::Instant::now();
    for _ in 0..reps {
        listed = tr.live(now + 300, 0).len();
    }
    println!("live() without processes: {:?} per call, {listed} sessions", t1.elapsed() / reps);
    tr.procs = procs;
    // reconcile with every main log pending (first start)
    for f in &mut tr.files {
        if !f.ctx.sub {
            f.ctx.pending = true;
        }
    }
    let t2 = std::time::Instant::now();
    tr.reconcile(now + 300);
    println!("reconcile of {} pending logs: {:?}", n * 3 / 4, t2.elapsed());
}

// ---------------------------------------------------------------- mod.rs pieces
//
// Unit tests of single parts of the tracker (agents/mod.rs): the rules
// above are checked end to end, these pin down the edges of each one.

/// The last local midnight at or before `t`: found by walking back a
/// minute at a time (DST changes are whole minutes, of any size), not by
/// subtracting the wall-clock time alone.
fn local_midnight(t: i64) -> i64 {
    // the wall clock's estimate is off by at most the day's DST change
    // (at most 2 hours): walk back from 2 hours after it
    let tm = sys::local_tm(t);
    let est = t - (tm.hour * 3600 + tm.min * 60 + tm.sec) as i64;
    let mut c = (est + 7200).min(t - t.rem_euclid(60));
    while local_day(c - 1) == local_day(c) && t - c < 27 * 3600 {
        c -= 60;
    }
    c
}

/// "n days back" is n calendar days back at every hour of a year, DST
/// changes included (run with TZ set to a zone that has them, e.g.
/// America/New_York or Australia/Lord_Howe, whose change is 30 minutes).
#[test]
fn days_back_count_calendar_days_through_dst_changes() {
    let start = sys::now();
    for h in 0..366 * 24 + 1 {
        for t in [start + h * 3600, start + h * 3600 + 1800] {
            let today = local_day(t);
            assert_eq!(local_day_back(t, 0), today);
            let y = local_day_back(t, 1);
            assert!(y < today, "{t}: {y} !< {today}");
            // yesterday is the day just before local midnight
            assert_eq!(y, local_day(local_midnight(t) - 1), "{t}");
            // a week back is 7 distinct earlier days
            let mut seen: Vec<String> = (0..7).map(|n| local_day_back(t, n)).collect();
            seen.dedup();
            assert_eq!(seen.len(), 7, "{t}: {seen:?}");
        }
    }
}

/// A session that runs past local midnight is a session on both days;
/// each day counts its own requests and active minutes.
#[test]
fn day_rows_roll_over_at_local_midnight() {
    let st = setup();
    let now = sys::now();
    let m = local_midnight(now);
    let (before, after) = (local_day(m - 1), local_day(m));
    assert_ne!(before, after);
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    // two minutes before midnight, then two responses in its first minute
    append(&cl, &(claude_line(m - 90, "1", 1) + &claude_line(m - 30, "2", 2) + &claude_line(m + 10, "3", 4) + &claude_line(m + 20, "4", 8)));
    let other = st.home.join(".claude/projects/-nonexistent-u-proj/sess-b.jsonl");
    append(&other, &claude_line(m + 30, "5", 16).replace("sess-a", "sess-b"));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let row = |d: &str| tr.days.get(&(d.to_string(), Kind::Claude, "claude-haiku-5-5".into(), "/nonexistent/u/proj".into())).cloned().unwrap();
    let (y, t) = (row(&before), row(&after));
    assert_eq!((y.u.out, y.reqs, y.sessions, y.active_min), (3, 2, 1, 2));
    assert_eq!((t.u.out, t.reqs, t.sessions, t.active_min), (28, 3, 2, 2), "sess-a again, and sess-b");
    assert_eq!(tr.days.len(), 2);
    // a day row sum saturates
    let mut big = DayRow { reqs: u64::MAX - 1, ..DayRow::default() };
    big.add(&t);
    assert_eq!(big.reqs, u64::MAX);
}

/// The periods are calendar days back from today, both ends included;
/// a custom period is added unless it is one of the usual ones; `oldest`
/// is the first day row's day, and absent without rows; the `days` table
/// starts on the local day of `since`.
#[test]
fn period_totals_and_their_edges() {
    let st = setup();
    let now = sys::now();
    let mut tr = Tracker::new(opts(&st));
    let mut o = String::new();
    tr.write_json_with_jobs(&mut o, now, 0, false, &[], crate::proto::AGENTS_PERIODS, 0);
    assert!(!o.contains("\"oldest\""), "{o}");
    let row = |out: u64| DayRow { u: Usage { out, ..Usage::default() }, reqs: 1, sessions: 1, active_min: 1, unpriced: 0 };
    for (ago, out) in [(0, 1), (1, 2), (6, 4), (7, 8), (29, 16), (30, 32)] {
        tr.days.insert((local_day_back(now, ago), Kind::Claude, "m".into(), "/r".into()), row(out));
    }
    tr.days.insert((local_day(now), Kind::Codex, "m".into(), "/r".into()), row(100));
    let periods = |tr: &mut Tracker, days: u16, since: i64| {
        let mut o = String::new();
        tr.write_json_with_jobs(&mut o, now, since, false, &[], crate::proto::AGENTS_PERIODS, days);
        json::parse(&o).unwrap()
    };
    let v = periods(&mut tr, 1, 0);
    let ps = v.get("periods").and_then(json::Value::as_arr).unwrap();
    // (name, from, "kind:out ...")
    let got: Vec<(String, String, String)> = ps
        .iter()
        .map(|p| {
            let kinds = p.get("kinds").and_then(json::Value::as_arr).unwrap();
            let outs: Vec<String> = kinds.iter().map(|k| format!("{}:{}", k.str_of("kind"), k.num_of("out").unwrap())).collect();
            (p.str_of("name").to_string(), p.str_of("from").to_string(), outs.join(" "))
        })
        .collect();
    let day = |ago: i64| local_day_back(now, ago);
    let want = |name: &str, ago: i64, outs: &str| (name.to_string(), day(ago), outs.to_string());
    assert_eq!(
        got,
        [
            want("today", 0, "claude:1 codex:100"),
            want("yesterday", 1, "claude:2"),
            want("7d", 6, "claude:7 codex:100"),
            want("30d", 29, "claude:31 codex:100"),
            want("1d", 0, "claude:1 codex:100"),
        ]
    );
    assert_eq!(v.str_of("oldest"), day(30));
    assert_eq!(v.get("days").and_then(json::Value::as_arr).map(|d| d.len()), Some(0), "since 0: no table");
    // 7 is one of the usual periods; the table from yesterday's local day
    let v = periods(&mut tr, 7, local_midnight(now) - 12 * 3600);
    assert_eq!(v.get("periods").and_then(json::Value::as_arr).unwrap().len(), 4);
    let days = v.get("days").and_then(json::Value::as_arr).unwrap();
    let mut listed: Vec<(&str, &str)> = days.iter().map(|d| (d.str_of("day"), d.str_of("kind"))).collect();
    listed.sort();
    let (y, t) = (day(1), day(0));
    assert_eq!(listed, [(y.as_str(), "claude"), (t.as_str(), "claude"), (t.as_str(), "codex")]);
}

/// At a save, day rows past the retention are dropped; today and the two
/// days before stay in the state file; older ones go to the days file.
#[test]
fn saved_day_rows_split_between_state_and_days_files() {
    let st = setup();
    let now = sys::now();
    let mut tr = Tracker::new(opts(&st));
    for ago in [0, 2, 3, 29, 31] {
        tr.days.insert((local_day_back(now, ago), Kind::Pi, "m".into(), "/r".into()), DayRow { reqs: ago as u64 + 1, ..DayRow::default() });
    }
    tr.save(now);
    let dir = st.data.join("agents");
    let lines = |f: &str| -> Vec<String> {
        let text = std::fs::read_to_string(dir.join(f)).unwrap();
        text.lines().filter(|l| l.starts_with("D\t")).map(|l| l.split('\t').nth(1).unwrap().to_string()).collect()
    };
    let day = |ago: i64| local_day_back(now, ago);
    assert_eq!(lines(STATE_FILE), [day(2), day(0)]);
    assert_eq!(lines(DAYS_FILE), [day(29), day(3)]);
    assert_eq!(tr.days.len(), 4, "the row past the 30 days is gone");
}

/// The cold file takes the logs quiet for a week that are read to their
/// end, with nothing pending and no minutes of the last hour. It is chosen
/// again at most daily, or sooner once COLD_BATCH quiet logs wait.
#[test]
fn cold_file_rules_and_cadence() {
    let st = setup();
    let now = sys::now();
    let mut tr = Tracker::new(opts(&st));
    let quiet = now - COLD_SECS - 60;
    let add = |tr: &mut Tracker, name: &str, mtime: i64, edit: &dyn Fn(&mut tail::Tail)| {
        let mut f = tail::Tail::new(PathBuf::from(format!("/nonexistent/logs/{name}.jsonl")), Kind::Claude);
        (f.mtime, f.off, f.size) = (mtime, 10, 10);
        edit(&mut f);
        tr.index.insert(f.path.clone(), tr.files.len());
        tr.files.push(f);
    };
    add(&mut tr, "quiet", quiet, &|_| {});
    add(&mut tr, "recent", now - COLD_SECS + 60, &|_| {});
    add(&mut tr, "unread", quiet, &|f| f.off = 5);
    add(&mut tr, "skipping", quiet, &|f| f.skipping = true);
    add(&mut tr, "pending", quiet, &|f| f.ctx.pending = true);
    add(&mut tr, "minutes", quiet, &|f| f.spark.push((now / 60, [1, 0, 0])));
    let cold = |tr: &Tracker| tr.files.iter().filter(|f| f.cold).map(|f| f.path.file_stem().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();
    let cold_lines = || std::fs::read_to_string(st.data.join("agents").join(COLD_FILE)).unwrap().matches("\nC\t").count();
    tr.save_cold(now);
    assert_eq!(cold(&tr), ["quiet"]);
    assert_eq!(cold_lines(), 1);
    // within the day: not chosen again
    tr.files[1].mtime = quiet;
    tr.save_cold(now + 3600);
    assert_eq!(cold(&tr), ["quiet"]);
    // ... unless COLD_BATCH quiet logs wait in the state file
    for i in 0..COLD_BATCH - 2 {
        add(&mut tr, &format!("batch-{i:03}"), quiet, &|_| {});
    }
    tr.save_cold(now + 7200);
    assert_eq!(cold(&tr).len(), 1, "one short of the batch");
    add(&mut tr, "batch-last", quiet, &|_| {});
    tr.save_cold(now + 7200);
    assert_eq!(cold(&tr).len(), COLD_BATCH + 1);
    assert_eq!(cold_lines(), COLD_BATCH + 1);
    // a day later: chosen again, the unread log now read to its end
    tr.files[2].off = 10;
    tr.save_cold(now + 7200 + COLD_EVERY_SECS);
    assert_eq!(cold(&tr).len(), COLD_BATCH + 2);
}

/// Reconciling a session's logged cost: the estimate is the sum over its
/// log and the logs below `<session>/` (not a sibling session whose name
/// starts the same); it waits until each of them is read; a lower logged
/// figure takes back what an earlier one added; a session that continues
/// another one, or a subagent, is skipped; a day past the retention keeps
/// its row as it is.
#[test]
fn reconcile_finds_a_sessions_logs_and_adjusts_its_day() {
    let st = setup();
    let now = sys::now();
    let mut tr = Tracker::new(opts(&st));
    let add = |tr: &mut Tracker, path: &str, cost: f64, edit: &dyn Fn(&mut tail::Tail)| {
        let mut f = tail::Tail::new(PathBuf::from(path), Kind::Claude);
        (f.off, f.size, f.mtime) = (10, 10, now - 100);
        f.ctx.cwd = "/nonexistent/p".into();
        f.ctx.last_ts = now - 100;
        f.ctx.costs = vec![("m".into(), cost)];
        edit(&mut f);
        tr.index.insert(f.path.clone(), tr.files.len());
        tr.files.push(f);
        tr.files.len() - 1
    };
    let log = |f: &mut tail::Tail, usd: f64| {
        f.ctx.logged = vec![("m".into(), usd)];
        f.ctx.pending = true;
    };
    let a = add(&mut tr, "/nonexistent/p/sess-a.jsonl", 0.1, &|f| log(f, 0.5));
    add(&mut tr, "/nonexistent/p/sess-a/subagents/agent-1.jsonl", 0.15, &|f| f.ctx.sub = true);
    let unread = add(&mut tr, "/nonexistent/p/sess-a/subagents/agent-2.jsonl", 0.05, &|f| {
        f.ctx.sub = true;
        f.off = 0;
    });
    // another session, not read yet and expensive: not one of sess-a's logs
    add(&mut tr, "/nonexistent/p/sess-a-2.jsonl", 9.0, &|f| f.off = 0);
    let repo = tr.repo_of("/nonexistent/p").0;
    let key = (local_day(now - 100), Kind::Claude, "m".to_string(), repo.clone());
    let near = |a: f64, b: f64| (a - b).abs() < 1e-9;

    tr.reconcile(now);
    assert!(tr.files[a].ctx.pending && tr.days.is_empty(), "a subagent log is not read to its end");
    tr.files[unread].off = 10;
    tr.reconcile(now);
    let f = &tr.files[a];
    assert!(!f.ctx.pending);
    // logged 0.5 over an estimate of 0.1 + 0.15 + 0.05
    assert!(near(tr.days[&key].u.cost.unwrap(), 0.2) && near(f.ctx.sum.cost.unwrap(), 0.2) && near(parse::get_of(&f.ctx.adj, "m"), 0.2));
    // a lower figure: back to the estimate, not below
    log(&mut tr.files[a], 0.25);
    tr.reconcile(now);
    assert!(near(tr.days[&key].u.cost.unwrap(), 0.0) && near(parse::get_of(&tr.files[a].ctx.adj, "m"), 0.0));

    // continues another session / a subagent: cleared, nothing added
    let b = add(&mut tr, "/nonexistent/p/sess-b.jsonl", 0.0, &|f| {
        log(f, 3.0);
        f.ctx.foreign = true;
    });
    let sub = add(&mut tr, "/nonexistent/p/sess-c/subagents/agent-1.jsonl", 0.0, &|f| {
        log(f, 3.0);
        f.ctx.sub = true;
    });
    // its last response is past the retention
    let old = add(&mut tr, "/nonexistent/p/sess-d.jsonl", 0.0, &|f| {
        log(f, 1.0);
        f.ctx.last_ts = now - 40 * 86400;
    });
    let rows = tr.days.len();
    tr.reconcile(now);
    assert!(!tr.files[b].ctx.pending && !tr.files[sub].ctx.pending && !tr.files[old].ctx.pending);
    assert_eq!((tr.files[b].ctx.sum.cost, tr.files[sub].ctx.sum.cost), (None, None));
    assert_eq!(tr.files[old].ctx.sum.cost, Some(1.0));
    assert_eq!(tr.days.len(), rows, "no row for a day past the retention");
}

/// The live list's claiming: processes in one directory take its sessions
/// newest first, one each; a process of another kind takes none; a
/// process left without a log is listed on its own; a recent session no
/// process took is listed without one. Working rows come first, then the
/// newest write.
#[test]
fn live_processes_claim_sessions_newest_first() {
    let st = setup();
    let now = sys::now();
    let line = |sess: &str, id: &str, t: i64| claude_line(t, id, 5).replace("/nonexistent/u/proj", "/nonexistent/c").replace("sess-a", sess);
    for (sess, id, age) in [("s-old", "1", 600), ("s-new", "2", 100)] {
        let p = st.home.join(format!(".claude/projects/-nonexistent-c/{sess}.jsonl"));
        append(&p, &line(sess, id, now - age));
        set_mtime(&p, now - age);
    }
    let cx = st.home.join(".codex/sessions/2026/12/08/rollout-c.jsonl");
    append(
        &cx,
        &(format!(r#"{{"timestamp":"{}","type":"session_meta","payload":{{"id":"th-c","cwd":"/nonexistent/d"}}}}"#, iso(now))
            + "\n"
            + &codex_lines(now, 10, 1)),
    );
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let agent = |kind: Kind, pid: i32, cwd: &str| procs::Agent { kind: Some(kind), pid, cwd: cwd.into(), rss: 1, nprocs: 1, ..procs::Agent::default() };
    tr.procs = vec![
        agent(Kind::Claude, 1, "/nonexistent/c"),
        agent(Kind::Claude, 2, "/nonexistent/c/"),
        agent(Kind::Claude, 3, "/nonexistent/c"),
        agent(Kind::Codex, 4, "/nonexistent/c"),
    ];
    // pid 3 is busy: working without a log
    tr.cpu_pct.insert((3, 0), 50.0);
    let live = tr.live(now, 0);
    let rows: Vec<(i32, &str, &str)> = live.iter().map(|l| (l.pid, l.session.as_str(), l.state)).collect();
    // (a process without a log has no last write: last of its group)
    assert_eq!(rows, [(0, "th-c", "working"), (3, "", "working"), (1, "s-new", "idle"), (2, "s-old", "idle"), (4, "", "idle")]);
}

/// The logs of the order-independence fixture: (path below the home,
/// content, last write). Copies come after what they copy (in this list
/// too): a forked or resumed subagent's log and a session moved to the
/// background start with copies of earlier responses.
fn order_fixture(now: i64) -> Vec<(String, String, i64)> {
    // day `d` back, minute `m` of a two-hour window that ends an hour ago
    let at = |d: i64, m: i64| now - d * 86400 - 3 * 3600 + m * 60;
    let sess = |l: String, s: &str| l.replace("sess-a", s);
    let side = |l: String| l.replace("\"isSidechain\":false", "\"isSidechain\":true");
    let proj2 = |l: String| l.replace("/nonexistent/u/proj", "/nonexistent/u/proj2");
    let cost_state = |s: &str, usd: f64| {
        format!(
            r#"{{"type":"cost-state","sessionId":"{s}","modelUsage":{{"claude-haiku-5-5":{{"inputTokens":1,"outputTokens":1,"costUSD":{usd}}}}},"hasUnknownModelCost":false}}"#
        ) + "\n"
    };
    let p = ".claude/projects/-nonexistent-u-proj";
    let a = |id: &str, d: i64, m: i64, out: u64| claude_line(at(d, m), id, out);
    let e = |id: &str, d: i64, m: i64, out: u64| sess(a(id, d, m, out), "sess-e");
    let x = |id: &str, d: i64, m: i64, out: u64| proj2(sess(a(id, d, m, out), "sess-x"));
    let y = |l: String| l.replace("sess-x", "sess-y");
    let derived =
        r#"{"type":"derived-from","v":1,"sessionId":"sess-y","sessions":[{"type":"claude_code_session","id":"sess-x","via":"background"}]}"#.to_string() + "\n";
    let codex = |t: i64, i: u64, o: u64| codex_lines(t, i, o);
    let pi = |t: i64, id: &str, out: u64| {
        format!(
            r#"{{"type":"message","id":"{id}","timestamp":"{}","message":{{"role":"assistant","model":"pi-model","provider":"x","usage":{{"input":100,"output":{out},"cacheRead":300,"cacheWrite":0,"reasoning":5,"totalTokens":420,"cost":{{"total":0.0125}}}}}}}}"#,
            iso(t)
        ) + "\n"
    };
    let rec = |t: i64, seq: u32| {
        format!(
            r#"{{"type":"session.usage_record","timestamp":"{}","data":{{"usage":{{"model":"m-x","inputTokens":1000,"outputTokens":10,"cacheReadTokens":600,"cacheWriteTokens":300,"reasoningTokens":4,"copilotUsage":{{"totalNanoAiu":3854320000}},"accounting":{{"sequence":{seq}}}}}}}}}"#,
            iso(t)
        ) + "\n"
    };
    vec![
        // a session over two days whose last day's responses all reach a
        // fork (read first, the fork would take the day's session); a5 and
        // a4 share a minute
        (
            format!("{p}/sess-a.jsonl"),
            a("a1", 3, 0, 10)
                + &a("a2", 3, 1, 20)
                + &a("a3", 2, 0, 30)
                + &a("a4", 2, 5, 40)
                + &a("a4", 2, 5, 40)
                + &a("a5", 2, 5, 50)
                + &cost_state("sess-a", 0.5),
            at(2, 10),
        ),
        (
            format!("{p}/sess-a/subagents/agent-1.jsonl"),
            side(a("a3", 2, 0, 30) + &a("a4", 2, 5, 40) + &a("a5", 2, 5, 50) + &a("f1", 2, 20, 7) + &a("f2", 1, 0, 8)),
            at(1, 0),
        ),
        // a resumed subagent: a copy of the first one's log, then a
        // response in the minute of its last
        (
            format!("{p}/sess-a/subagents/agent-2.jsonl"),
            side(a("a3", 2, 0, 30) + &a("a4", 2, 5, 40) + &a("a5", 2, 5, 50) + &a("f1", 2, 20, 7) + &a("f2", 1, 0, 8) + &a("g1", 1, 0, 9)),
            at(1, 30),
        ),
        // a fork that copies one of two responses of a minute
        (format!("{p}/sess-e.jsonl"), e("e1", 1, 0, 11) + &e("e2", 1, 0, 12) + &e("e3", 1, 3, 13) + &cost_state("sess-e", 0.3), at(1, 5)),
        (format!("{p}/sess-e/subagents/agent-3.jsonl"), side(e("e2", 1, 0, 12) + &e("h1", 0, 0, 14)), at(0, 1)),
        // a session moved to the background: the new one copies the old
        // one's responses and logs its cost with its own
        (".claude/projects/-nonexistent-u-proj2/sess-x.jsonl".into(), x("x1", 1, 40, 15) + &x("x2", 1, 41, 16) + &cost_state("sess-x", 0.4), at(1, 45)),
        (
            ".claude/projects/-nonexistent-u-proj2/sess-y.jsonl".into(),
            derived + &y(x("x1", 1, 40, 15) + &x("x2", 1, 41, 16) + &x("y1", 0, 2, 17)) + &cost_state("sess-y", 0.9),
            at(0, 3),
        ),
        // Codex: cumulative totals, one repeated, over two days
        (
            ".codex/sessions/2026/12/01/rollout-1.jsonl".into(),
            codex_meta(at(2, 0)) + &codex(at(2, 1), 500, 50) + &codex(at(2, 2), 500, 50) + &codex(at(1, 0), 900, 70),
            at(1, 0),
        ),
        (".codex/sessions/2026/12/02/rollout-2.jsonl".into(), codex_meta(at(0, 0)) + &codex(at(0, 1), 300, 30) + &codex(at(0, 9), 700, 31), at(0, 9)),
        (
            ".pi/agent/sessions/x/p.jsonl".into(),
            format!(r#"{{"type":"session","version":3,"id":"p-1","timestamp":"{}","cwd":"/nonexistent/u/p"}}"#, iso(at(1, 0)))
                + "\n"
                + &pi(at(1, 1), "m1", 20)
                + &pi(at(0, 1), "m2", 21),
            at(0, 1),
        ),
        (
            ".copilot/session-state/c1/events.jsonl".into(),
            format!(r#"{{"type":"session.start","data":{{"sessionId":"c-1","context":{{"cwd":"/nonexistent/u/c"}}}},"timestamp":"{}"}}"#, iso(at(2, 0)))
                + "\n"
                + &rec(at(2, 1), 1)
                + &rec(at(2, 1), 1)
                + &rec(at(2, 2), 2),
            at(2, 2),
        ),
    ]
}

/// What a tracker counted: per-day rows, and each log's offset, totals,
/// estimates and logged-cost adjustment.
type Counted = (BTreeMap<DayKey, DayRow>, Vec<(String, u64, u64, f64, f64)>);

/// Read the fixture to its end, `budget` bytes per pass. `seed` 0: the
/// logs' real last writes (newest first); otherwise they are shuffled
/// among the logs, as is the order the logs are made in (a copy still
/// after what it copies). `now`: the time the fixture is read at.
fn read_fixture(now: i64, seed: u64, budget: usize) -> (Counted, u64) {
    let st = setup();
    let mut logs = order_fixture(now);
    let mut rng = seed;
    let mut next = |n: usize| {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (rng >> 33) as usize % n
    };
    if seed != 0 {
        for i in (1..logs.len()).rev() {
            let j = next(i + 1);
            let (ti, tj) = (logs[i].2, logs[j].2);
            (logs[i].2, logs[j].2) = (tj, ti);
        }
    }
    // made in a shuffled order, each copy after its original
    let copies = |p: &str| p.contains("subagents") || p.contains("sess-y");
    let mut order: Vec<usize> = (0..logs.len()).collect();
    if seed != 0 {
        for i in (1..order.len()).rev() {
            order.swap(i, next(i + 1));
        }
    }
    order.sort_by_key(|&i| (copies(&logs[i].0), logs[i].0.contains("agent-2")));
    for i in order {
        let (p, text, mtime) = &logs[i];
        let path = st.home.join(p);
        append(&path, text);
        set_mtime(&path, *mtime);
    }
    let mut o = opts(&st);
    o.read_per_pass = budget;
    let mut tr = Tracker::new(o);
    let mut passes = 0;
    loop {
        tr.pass(now + passes as i64 * 5);
        passes += 1;
        if !tr.files.iter().any(|f| f.off < f.size || f.skipping || f.ctx.pending) || passes > 10_000 {
            break;
        }
    }
    let mut files: Vec<(String, u64, u64, f64, f64)> = tr
        .files
        .iter()
        .map(|f| {
            let rel = f.path.strip_prefix(&st.home).unwrap().to_string_lossy().into_owned();
            (rel, f.off, f.ctx.sum.tokens(), f.ctx.costs.iter().map(|c| c.1).sum(), f.ctx.adj.iter().map(|c| c.1).sum())
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    ((tr.days.clone(), files), passes)
}

/// Day totals, per-day rows and costs come out the same whatever order the
/// logs are read in: newest first a few hundred bytes per pass, in one
/// pass, or with the logs' times shuffled. A session moved to the
/// background may move a copied response's session and active minute to
/// the other session's row, but not its tokens or cost.
///
/// Read at every half hour of a day (the fixture spans the three hours
/// before it): its sessions cross local midnight at some of them.
/// Regression: a session moved to the background whose responses were all
/// counted from the new session's log, read first, dated its logged cost
/// by its log's last write, a day other than its last response's.
#[test]
fn backlog_order_does_not_change_the_totals() {
    for half in 0..48 {
        backlog_order_at(local_at(2, half / 2, half % 2 * 30));
    }
}

fn backlog_order_at(now: i64) {
    let ((want, want_files), _) = read_fixture(now, 0, usize::MAX / 2);
    assert!(!want.is_empty());
    let claude_reqs: u64 = want.iter().filter(|((_, k, ..), _)| *k == Kind::Claude).map(|(_, r)| r.reqs).sum();
    // a1-a5, f1, f2, g1, e1-e3, h1, x1, x2, y1: each once
    assert_eq!(claude_reqs, 15);
    let near = |a: f64, b: f64| (a - b).abs() < 1e-12;
    // (a pass reads whole lines: a budget below the longest one stalls)
    let mut runs = vec![(0, 700)];
    runs.extend((1..=8).map(|s| (s, 700 + s as usize * 41)));
    for (seed, budget) in runs {
        let ((got, files), passes) = read_fixture(now, seed, budget);
        let seed = format!("{} seed {seed}", sys::fmt_local(now));
        assert!(passes > 10, "{seed}: {passes} passes: the budget interleaves the logs");
        assert_eq!(got.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>(), "{seed}");
        for (k, w) in &want {
            let g = &got[k];
            let background = k.3.ends_with("proj2");
            let what = format!(
                "seed {seed} budget {budget}: {k:?}: {:?} vs {:?}",
                (g.reqs, g.sessions, g.active_min, g.u.cost),
                (w.reqs, w.sessions, w.active_min, w.u.cost)
            );
            assert_eq!(
                (g.u.inp, g.u.out, g.u.cache_r, g.u.cache_w, g.u.reason, g.reqs),
                (w.u.inp, w.u.out, w.u.cache_r, w.u.cache_w, w.u.reason, w.reqs),
                "{what}"
            );
            assert!(g.u.cost.is_some() == w.u.cost.is_some() && near(g.u.cost.unwrap_or(0.0), w.u.cost.unwrap_or(0.0)), "{what}");
            if !background {
                assert_eq!((g.sessions, g.active_min), (w.sessions, w.active_min), "{what}");
            }
        }
        // every log read to its end; a session's totals, estimates and
        // logged-cost adjustment (its subagents' copies counted in one of
        // them or another)
        let per_session = |files: &[(String, u64, u64, f64, f64)]| {
            let mut m: BTreeMap<String, (u64, f64, f64)> = BTreeMap::new();
            for (p, _, tok, est, adj) in files {
                // Windows paths use `\`: group by the same session either way
                let p = p.replace('\\', "/");
                let s = p.split("/subagents/").next().unwrap().trim_end_matches(".jsonl").to_string();
                let e = m.entry(s).or_default();
                (e.0, e.1, e.2) = (e.0 + tok, e.1 + est, e.2 + adj);
            }
            m
        };
        let offsets = |files: &[(String, u64, u64, f64, f64)]| files.iter().map(|f| (f.0.clone(), f.1)).collect::<Vec<_>>();
        assert_eq!(offsets(&files), offsets(&want_files), "seed {seed}");
        for ((s, g), (_, w)) in per_session(&files).iter().zip(&per_session(&want_files)) {
            if !s.contains("proj2") {
                assert!(g.0 == w.0 && near(g.1, w.1) && near(g.2, w.2), "seed {seed}: {s}: {g:?} vs {w:?}");
            }
        }
    }
}

/// A backlog log is not stat'ed while it waits for its turn: what is
/// appended meanwhile is found when it is read.
#[test]
fn backlog_logs_wait_for_their_turn_unpolled() {
    let st = setup();
    let now = sys::now();
    let dir = st.home.join(".claude/projects/-nonexistent-u-proj");
    let (a, b) = (dir.join("sess-a.jsonl"), dir.join("sess-b.jsonl"));
    let lines = |s: &str, from: i64, n: i64| {
        (0..n).map(|i| claude_line(now - 7200 + from + i, &format!("{s}-{}", from + i), 1).replace("sess-a", s)).collect::<String>()
    };
    append(&a, &lines("sess-a", 0, 20));
    set_mtime(&a, now - 3600);
    append(&b, &lines("sess-b", 100, 20));
    set_mtime(&b, now - 7000);
    let mut o = opts(&st);
    o.read_per_pass = 1000;
    let mut tr = Tracker::new(o);
    tr.pass(now);
    let (ia, ib) = (tr.index[&a], tr.index[&b]);
    assert!(tr.files[ia].off > 0 && tr.files[ib].off == 0, "the newer log first");
    // more for the older log while it waits, its time still old
    let size_b = tr.files[ib].size;
    append(&b, &lines("sess-b", 200, 5));
    set_mtime(&b, now - 6900);
    tr.pass(now + 5);
    assert_eq!(tr.files[ib].size, size_b, "not stat'ed while it waits");
    let mut t = now + 10;
    while tr.files.iter().any(|f| f.off < f.size) {
        tr.pass(t);
        t += 5;
    }
    let reqs: u64 = tr.days.values().map(|r| r.reqs).sum();
    assert_eq!(reqs, 45, "the appended lines too");
}

/// Files of a newer format are neither read nor written: this run counts
/// from scratch in memory and says so in its answer. Files of this one
/// (`bedside-agents 1`, before the journal) load as before.
#[test]
fn a_newer_format_is_left_alone() {
    let st = setup();
    let now = sys::now();
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &(claude_line(now - 60, "1", 30) + &claude_line(now - 30, "2", 60)));
    let dir = st.data.join("agents");
    sys::mkdirp(&dir).unwrap();
    let day = local_day(now);
    let row = format!("D\t{day}\tclaude\t\"claude-haiku-5-5\"\t\"/nonexistent/u/proj\"\t1\t2\t3\t4\t5\t-\t1\t1\t1\n");
    let files = [
        (STATE_FILE, format!("bedside-agents 3\nF\tclaude\t1\t2\t3\t4\t\"\"\t0\t\"/x\"\t{{}}\n{row}")),
        (COLD_FILE, "bedside-agents 1\n".to_string()),
        (DAYS_FILE, format!("bedside-agents 1\n{row}")),
        (SEEN_FILE, "bedside-agents 1\nK\t0\tabc\n".to_string()),
    ];
    for (name, text) in &files {
        std::fs::write(dir.join(name), text).unwrap();
    }
    let mut tr = Tracker::new(opts(&st));
    assert!(tr.unsaved.as_deref().is_some_and(|w| w.contains("format 3")), "{:?}", tr.unsaved);
    assert!(tr.days.is_empty() && tr.seen.keys.is_empty(), "nothing read, the older days file neither");
    tr.pass(now);
    tr.save(now + 1);
    tr.shutdown();
    let row = &tr.days[&(day.clone(), Kind::Claude, "claude-haiku-5-5".into(), "/nonexistent/u/proj".into())];
    assert_eq!((row.reqs, row.u.out), (2, 90), "counted in memory");
    let mut js = String::new();
    tr.write_json(&mut js, now, now - 86400, false);
    let v = json::parse(&js).unwrap();
    assert!(v.str_of("unsaved").contains("newer than this build's 2"), "{js}");
    for (name, text) in &files {
        assert_eq!(&std::fs::read_to_string(dir.join(name)).unwrap(), text, "{name} untouched");
    }
    drop(tr);

    // the same files at format 1 (before the journal): loaded, and saved
    // at this build's format
    std::fs::write(dir.join(STATE_FILE), files[0].1.replace("bedside-agents 3", "bedside-agents 1")).unwrap();
    let mut tr = Tracker::new(opts(&st));
    assert!(tr.unsaved.is_none());
    assert_eq!(tr.days[&(day, Kind::Claude, "claude-haiku-5-5".into(), "/nonexistent/u/proj".into())].reqs, 1);
    assert_eq!(tr.seen.keys.len(), 1);
    let mut js = String::new();
    tr.write_json(&mut js, now, now - 86400, false);
    assert!(!js.contains("unsaved"));
    tr.pass(now);
    tr.save(now + 1);
    assert!(std::fs::read_to_string(dir.join(STATE_FILE)).unwrap().starts_with("bedside-agents 2\n"));
    assert_eq!(format_of("bedside-agents 1\n"), Some(1));
    assert_eq!(format_of("bedside-agents 12 more\n"), Some(12));
    assert_eq!(format_of("bedside-agents\n"), None);
    assert_eq!(format_of("something else\n"), None);
}

/// Regression (#103): the answer names the models whose tokens have no
/// cost and no price: the live sessions' at the top, each period's per kind
/// (absent when every model there has a price).
#[test]
fn answer_lists_models_without_a_price() {
    let st = setup();
    let now = sys::now();
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &(claude_line(now - 1, "1", 30) + &claude_line(now, "2", 20).replace("claude-haiku-5-5", "mystery-model-9")));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    // a priced model with tokens, and a row of a known model without cost
    tr.days.insert((local_day(now), Kind::Codex, "other-unknown".into(), "/r".into()), DayRow { u: Usage { out: 5, ..Usage::default() }, ..DayRow::default() });
    tr.days.insert((local_day(now), Kind::Codex, "empty-unknown".into(), "/r".into()), DayRow { reqs: 1, ..DayRow::default() });
    let mut o = String::new();
    tr.write_json_with_jobs(&mut o, now, 0, false, &[], crate::proto::AGENTS_PERIODS, 0);
    let v = json::parse(&o).unwrap();
    let names = |x: Option<&json::Value>| -> Vec<String> {
        x.and_then(json::Value::as_arr).map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_string)).collect()).unwrap_or_default()
    };
    // the session's model is its last one; its cost is known (haiku priced)
    // (agents running on this machine show up with no tokens)
    let live: Vec<&json::Value> = v.get("live").and_then(json::Value::as_arr).unwrap().iter().filter(|l| l.num_of("tok") > Some(0.0)).collect();
    assert_eq!(live.len(), 1, "{o}");
    assert!(live[0].num_of("cost").is_some(), "{o}");
    assert_eq!(names(v.get("unpriced")), Vec::<String>::new(), "{o}");
    let today = v.get("today").and_then(json::Value::as_arr).unwrap();
    let of = |k: &str| today.iter().find(|t| t.str_of("kind") == k).unwrap();
    assert_eq!(names(of("claude").get("unpriced")), ["mystery-model-9"], "{o}");
    assert_eq!(names(of("codex").get("unpriced")), ["other-unknown"], "no tokens, nothing to price: {o}");
    let p7 = &v.get("periods").and_then(json::Value::as_arr).unwrap()[2];
    let k7 = p7.get("kinds").and_then(json::Value::as_arr).unwrap();
    assert_eq!(names(k7[0].get("unpriced")), ["mystery-model-9"]);
    // only the unknown model's turn: no cost for the session at all
    let st2 = setup();
    let cl = st2.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &claude_line(now, "1", 30).replace("claude-haiku-5-5", "mystery-model-9"));
    let mut tr = Tracker::new(opts(&st2));
    tr.pass(now);
    let mut o = String::new();
    tr.write_json(&mut o, now, 0, false);
    let v = json::parse(&o).unwrap();
    assert_eq!(names(v.get("unpriced")), ["mystery-model-9"], "{o}");
    let today = v.get("today").and_then(json::Value::as_arr).unwrap();
    assert_eq!(names(today[0].get("unpriced")), ["mystery-model-9"]);
    // a priced kind has no field
    tr.days.clear();
    tr.days.insert(
        (local_day(now), Kind::Claude, "claude-haiku-5-5".into(), "/r".into()),
        DayRow { u: Usage { out: 5, cost: Some(0.1), ..Usage::default() }, ..DayRow::default() },
    );
    let mut o = String::new();
    tr.write_json(&mut o, now, 0, false);
    let v = json::parse(&o).unwrap();
    assert!(v.get("today").and_then(json::Value::as_arr).unwrap()[0].get("unpriced").is_none(), "{o}");
}

/// Regression (#103 review): a row partly priced by logged costs (two Pi
/// responses of a model without a price, one with a cost) still names its
/// model, after a save and a restart too; an older state file's `D` line
/// without a `U` line loads as before.
#[test]
fn partly_priced_rows_stay_unpriced_across_a_restart() {
    let st = setup();
    let now = sys::now();
    let msg = |id: &str, cost: &str| {
        format!(
            r#"{{"type":"message","id":"{id}","timestamp":"{}","message":{{"role":"assistant","model":"mystery-pi","provider":"x","usage":{{"input":100,"output":20,"cacheRead":0,"cacheWrite":0,"totalTokens":120{cost}}}}}}}"#,
            iso(now)
        ) + "\n"
    };
    let log = st.home.join(".pi/agent/sessions/x/p.jsonl");
    append(
        &log,
        &(format!(r#"{{"type":"session","version":3,"id":"p-1","timestamp":"{}","cwd":"/nonexistent/u/p"}}"#, iso(now - 5))
            + "\n"
            + &msg("m1", r#","cost":{"total":0.5}"#)
            + &msg("m2", "")),
    );
    let unpriced_of = |tr: &mut Tracker| -> (Option<f64>, Vec<String>) {
        let mut o = String::new();
        tr.write_json(&mut o, now, 0, false);
        let v = json::parse(&o).unwrap();
        let pi = v.get("today").and_then(json::Value::as_arr).unwrap().iter().find(|t| t.str_of("kind") == "pi").cloned().unwrap_or_else(|| panic!("{o}"));
        let names =
            pi.get("unpriced").and_then(json::Value::as_arr).map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_string)).collect()).unwrap_or_default();
        (pi.num_of("cost"), names)
    };
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    let row = tr.days.values().next().unwrap();
    assert_eq!((row.u.cost, row.unpriced), (Some(0.5), 120));
    assert_eq!(unpriced_of(&mut tr), (Some(0.5), vec!["mystery-pi".to_string()]));
    tr.save(now);
    let text = std::fs::read_to_string(st.data.join("agents").join(STATE_FILE)).unwrap();
    assert!(text.lines().any(|l| l.starts_with("U\t") && l.ends_with("\t120")), "{text}");
    drop(tr);
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now + 1);
    assert_eq!(unpriced_of(&mut tr), (Some(0.5), vec!["mystery-pi".to_string()]), "after a restart");
    // an older build's file: no U line; a U line without its D row is skipped
    let d = text.lines().find(|l| l.starts_with("D\t")).unwrap();
    let old = parse_state(&format!("{}{d}\nU\t2026-01-01\tpi\t\"x\"\t\"y\"\t5\n", header()));
    assert_eq!(old.days.len(), 1);
    assert_eq!(old.days.values().next().unwrap().unpriced, 0);
}

/// The state as a fresh start reads it: day rows and each log's offset.
fn loaded(st: &Setup) -> (BTreeMap<DayKey, DayRow>, Vec<(PathBuf, u64)>) {
    let tr = Tracker::new(opts(st));
    let mut offs: Vec<(PathBuf, u64)> = tr.files.iter().map(|f| (f.path.clone(), f.off)).collect();
    offs.sort();
    (tr.days.clone(), offs)
}

/// Saves after the first append what changed to the journal (a few lines,
/// not the state file); a start replays it. A crash at any byte of an
/// append (a torn batch), a damaged batch, or between a compaction's state
/// file and its new journal loads the state as of the last whole batch,
/// and reading the logs on from there counts every token once.
#[test]
fn the_journal_replays_and_survives_crashes() {
    let st = setup();
    let now = sys::now();
    let dir = st.data.join("agents");
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    // Codex without a model: unpriced tokens, `U` lines
    let cx = st.home.join(".codex/sessions/2026/12/01/rollout-j.jsonl");
    let quiet = st.home.join(".claude/projects/-nonexistent-u-proj/sess-quiet.jsonl");
    append(&quiet, &claude_line(now - 100, "q", 1));
    append(&cl, &claude_line(now - 60, "0", 10));
    append(&cx, &(codex_meta(now - 60) + &codex_lines(now - 60, 100, 5)));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.save(now);
    let state0 = std::fs::read(dir.join(STATE_FILE)).unwrap();
    let journal0 = std::fs::read(dir.join(JOURNAL_FILE)).unwrap();
    assert!(String::from_utf8_lossy(&state0).contains(&format!("\nG\t1\t{}\n", local_day(now))));
    // each round: one append to two logs, a pass, a save; the Claude
    // responses counted go into the journal with the offsets (`K` lines),
    // the seen file gets them at the next compaction
    let seen = || std::fs::read(dir.join(SEEN_FILE)).unwrap();
    let seen0 = seen();
    let mut snaps = vec![(journal0.len(), loaded(&st))];
    let mut t = now;
    for k in 1..=4u64 {
        t += 10;
        append(&cl, &claude_line(t, &format!("r{k}"), 10 * k));
        append(&cx, &codex_lines(t, 100 + 50 * k, 5 + k));
        tr.pass(t);
        let before = tr.state_bytes;
        tr.save(t);
        assert_eq!(std::fs::read(dir.join(STATE_FILE)).unwrap(), state0, "the state file is not written again");
        let wrote = tr.state_bytes - before;
        assert!(wrote > 0 && wrote < 3000, "a batch of the changed lines: {wrote} bytes");
        assert_eq!(seen(), seen0, "the seen file is not written between compactions");
        snaps.push((std::fs::metadata(dir.join(JOURNAL_FILE)).unwrap().len() as usize, loaded(&st)));
    }
    let journal = std::fs::read(dir.join(JOURNAL_FILE)).unwrap();
    let text = String::from_utf8(journal.clone()).unwrap();
    assert!(!text.contains("sess-quiet"), "an unchanged log is not journaled");
    assert!(text.contains("\nU\t") && text.contains("\nM\n") && text.matches("\nK\t").count() == 4 && text.matches("\nE\t").count() == 4, "{text}");
    let total = out_total(&tr);
    let last = snaps.last().unwrap().1.clone();
    assert_eq!(last.0, tr.days, "a start replays the journal");
    drop(tr);

    // the state as each prefix of the journal leaves it, then reading on
    // (the seen file as it is: the keys of a batch left out go with it)
    let check = |what: &str, journal: &[u8], k: usize| {
        let want = &snaps[k];
        std::fs::write(dir.join(JOURNAL_FILE), journal).unwrap();
        assert_eq!(seen(), seen0);
        assert_eq!(loaded(&st), want.1, "{what}");
        let mut tr = Tracker::new(opts(&st));
        tr.pass(t + 5);
        assert_eq!(out_total(&tr), total, "{what}: each token once");
    };
    for cut in journal0.len()..=journal.len() {
        let k = snaps.iter().rposition(|(len, ..)| *len <= cut).unwrap();
        check(&format!("cut at {cut}"), &journal[..cut], k);
    }
    // a damaged byte in the third batch: the first two count
    let mut bad = journal.clone();
    let at = snaps[2].0 + 3;
    bad[at] ^= 0x20;
    check("damaged", &bad, 2);
    // a torn batch with whole batches written after it (a later run): it
    // and what follows are left out
    let mut torn = journal[..snaps[3].0 - 5].to_vec();
    torn.extend_from_slice(&journal[snaps[1].0..snaps[2].0]);
    check("torn in the middle", &torn, 2);

    // a torn tail is cut off by the next save (a compaction)
    std::fs::write(dir.join(JOURNAL_FILE), &journal[..journal.len() - 3]).unwrap();
    let mut tr = Tracker::new(opts(&st));
    tr.pass(t + 5);
    tr.dirty = true;
    tr.save(t + 5);
    assert!(String::from_utf8_lossy(&std::fs::read(dir.join(STATE_FILE)).unwrap()).contains("\nG\t2\t"));
    assert_eq!(std::fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap(), format!("{}G\t2\n", header()));
    // the accepted batches' keys are in the seen file now
    assert!(seen().len() > seen0.len());
    let compacted = loaded(&st);
    assert_eq!(out_total(&tr), total);
    // a crash after a compaction's state file, before its new journal:
    // the old generation's journal is not read over the new state
    std::fs::write(dir.join(JOURNAL_FILE), &journal).unwrap();
    assert_eq!(loaded(&st), compacted);
    drop(tr);
    let mut tr = Tracker::new(opts(&st));
    tr.pass(t + 10);
    assert_eq!(out_total(&tr), total);
    tr.dirty = true;
    tr.save(t + 10);
    let generation = tr.generation;
    append(&cl, &claude_line(t + 20, "same-day", 1));
    tr.pass(t + 20);
    tr.save(t + 20);
    assert_eq!(tr.generation, generation, "journaled");

    // the next day: compacted again (the pass saves)
    append(&cl, &claude_line(t + 86400, "next", 1));
    tr.pass(t + 86400);
    assert_eq!(tr.generation, generation + 1);
    // the offline answer reads the journal too
    append(&cl, &claude_line(t + 86410, "late", 2));
    tr.pass(t + 86410);
    tr.save(t + 86410);
    let js = offline_json(&st.data, t + 86410, t - 86400);
    let days = json::parse(&js).unwrap();
    let out: f64 = days.get("days").and_then(json::Value::as_arr).unwrap().iter().filter_map(|d| d.num_of("out")).sum();
    // (the state file's days: the last three)
    let recent = local_day_back(t + 86410, RECENT_DAYS - 1);
    let want: u64 = tr.days.iter().filter(|((d, ..), _)| *d >= recent).map(|(_, r)| r.u.out).sum();
    assert!(want > 0 && out as u64 == want, "{want}: {js}");
}

/// A start on a later day than the state file's compaction compacts at the
/// first save (rows that left the recent days are only in the days file
/// from then on), and the day comes from the state file, not the start.
#[test]
fn a_restart_on_a_later_day_compacts() {
    let st = setup();
    let now = sys::now();
    let dir = st.data.join("agents");
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &claude_line(now - 60, "0", 10));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.save(now);
    append(&cl, &claude_line(now - 30, "1", 10));
    tr.pass(now + 1);
    tr.save(now + 1);
    let generation = tr.generation;
    drop(tr);
    // the same, started again later today: the journal goes on
    let mut tr = Tracker::new(opts(&st));
    append(&cl, &claude_line(now, "2", 10));
    tr.pass(now + 2);
    tr.save(now + 2);
    assert_eq!(tr.generation, generation, "journaled");
    drop(tr);
    // the state file as written yesterday
    let text = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
    let yesterday = local_day(now - 86400);
    std::fs::write(dir.join(STATE_FILE), text.replace(&format!("\t{}\n", local_day(now)), &format!("\t{yesterday}\n"))).unwrap();
    let mut tr = Tracker::new(opts(&st));
    append(&cl, &claude_line(now, "3", 10));
    tr.pass(now + 3);
    tr.save(now + 3);
    assert_eq!(tr.generation, generation + 1, "compacted");
}

/// `compact_now` (before `agents-backfill` edits the state file) fails
/// when a newer build's files are there (left as they are) or nothing can
/// be written; `logical_state` gives a dry run a compacted copy and leaves
/// the agents directory as it was.
#[test]
fn backfill_reads_the_journal_and_refuses_newer_files() {
    let st = setup();
    let now = sys::now();
    let dir = st.data.join("agents");
    let cl = st.home.join(".claude/projects/-nonexistent-u-proj/sess-a.jsonl");
    append(&cl, &claude_line(now - 60, "0", 10));
    let mut tr = Tracker::new(opts(&st));
    tr.pass(now);
    tr.save(now);
    append(&cl, &claude_line(now - 30, "1", 7));
    tr.pass(now + 1);
    tr.save(now + 1);
    let days = tr.days.clone();
    drop(tr);
    let snapshot = || STATE_FILES.map(|n| std::fs::read(dir.join(n)).ok());
    let before = snapshot();
    assert!(parse_state(&std::fs::read_to_string(dir.join(STATE_FILE)).unwrap()).days != days, "the state file alone is behind");
    let cfg = crate::config::Config { data_dir: st.data.clone(), ..Default::default() };
    // a dry run: a compacted copy, nothing written here
    let (sdir, copy) = backfill::logical_state(&cfg, &dir, false).unwrap();
    assert_ne!(sdir, dir);
    assert_eq!(parse_state(&std::fs::read_to_string(sdir.join(STATE_FILE)).unwrap()).days, days);
    drop(copy);
    assert!(!sdir.exists());
    assert_eq!(snapshot(), before);
    // --apply: compacted in place
    let (sdir, copy) = backfill::logical_state(&cfg, &dir, true).unwrap();
    assert!(sdir == dir && copy.is_none());
    assert_eq!(parse_state(&std::fs::read_to_string(dir.join(STATE_FILE)).unwrap()).days, days);
    // a newer build's journal: refused, nothing written
    std::fs::write(dir.join(JOURNAL_FILE), "bedside-agents 3\nG\t9\n").unwrap();
    let before = snapshot();
    for apply in [false, true] {
        let e = backfill::logical_state(&cfg, &dir, apply).err().expect("refused");
        assert!(e.to_string().contains("newer than this build's"), "{e}");
    }
    let mut tr = Tracker::new(Opts { dir: dir.clone(), ..opts(&st) });
    assert!(tr.compact_now().is_err());
    assert_eq!(snapshot(), before);
    // nowhere to write
    let file = st.data.join("a-file");
    std::fs::write(&file, "x").unwrap();
    let mut tr = Tracker::new(Opts { dir: file.join("agents"), ..opts(&st) });
    assert!(tr.compact_now().is_err());
}

/// Regression (cargo-fuzz, agents_state): a saved context's strings were
/// read at any length, and every id kept. A state line whose cwd held 400
/// bytes that are not UTF-8 (each read as a 3-byte U+FFFD) loaded a cwd of
/// 1200 bytes, past the 1024 a log's line can set. Now each string is cut
/// at 1024 bytes and the last 8 ids are kept, as reading a log does.
#[test]
fn saved_context_strings_and_ids_are_capped() {
    let mut text = b"bedside-agents 1\nF\tclaude\t1\t2\t300\t1796724000\t\"2026-12-08\"\t29945400\t\"/nl\"\t{\"session\":\"s\",\"cwd\":\"/a".to_vec();
    text.extend(std::iter::repeat_n(0xff, 400));
    text.extend_from_slice(b"\",\"title\":\"");
    text.extend(std::iter::repeat_n(b'x', 5000));
    text.extend_from_slice(b"\",\"ids\":[");
    let ids: Vec<String> = (0..20).map(|i| format!("\"msg_{i}/req_{i}\"")).collect();
    text.extend_from_slice(ids.join(",").as_bytes());
    text.extend_from_slice(b"]}\n");
    let st = parse_state(&String::from_utf8_lossy(&text));
    let c = &st.files[0].ctx;
    assert!(c.cwd.starts_with("/a\u{fffd}") && c.cwd.len() <= 1024, "cwd of {} bytes", c.cwd.len());
    assert_eq!(c.title.len(), 1024);
    assert_eq!(c.last_ids.len(), 8);
    assert_eq!(c.last_ids.last().map(String::as_str), Some("msg_19/req_19"));
}
