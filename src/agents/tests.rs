//! Tracker tests on a synthetic home directory: made-up sessions, paths and
//! ids with the structure of the real logs.
use super::*;
use crate::store::TmpDir;
use std::io::Write;

fn iso(t: i64) -> String {
    let days = t.div_euclid(86400);
    let s = t.rem_euclid(86400);
    // civil from days (inverse of parse::days_from_civil)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z", s / 3600, s % 3600 / 60, s % 60)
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

fn append(p: &Path, s: &str) {
    sys::mkdirp(p.parent().unwrap()).unwrap();
    std::fs::OpenOptions::new().append(true).create(true).open(p).unwrap().write_all(s.as_bytes()).unwrap();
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
    Opts { home: s.home.clone(), claude_dir: None, codex_dir: None, dir: s.data.join("agents"), retention: 30 * 86400, scan_secs: 5, read_per_pass: 1 << 20 }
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
    append(&cx, &(format!(r#"{{"timestamp":"{}","type":"session_meta","payload":{{"id":"th-1","cwd":"/nonexistent/u/other"}}}}"#, iso(now)) + "\n" + &codex_lines(now, 500, 50)));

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
    let st = parse_state("vitals-agents 1\nF\tclaude\tx\nD\t2026-12-08\tclaude\t\"m\"\t\"r\"\t1\t2\t3\t4\t5\t-\t1\t1\t1\nL\tnope\t\"5h\"\t1\t2\t3\ngarbage\n");
    assert!(st.files.is_empty());
    assert_eq!(st.days.len(), 1);
    assert!(st.limits.is_empty());
    assert!(parse_state("something else\n").days.is_empty());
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
    let live = tr.live(now);
    let pid_of = |s: &str| live.iter().find(|l| l.session == s).map(|l| l.pid);
    assert_eq!(pid_of("s-moved"), Some(11));
    assert_eq!(pid_of("s-x"), Some(12));
    assert_eq!(pid_of("s-y"), Some(10));
    assert!(live.iter().any(|l| l.pid == 13 && l.session.is_empty()), "a process without a log is listed");
    assert_eq!(live.len(), 4);
}
