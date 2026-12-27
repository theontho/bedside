//! The report commands and `status` as programs, against a daemon of this
//! build on a store of its own: exit codes, the JSON forms, and `tail`
//! across a daemon restart.
use crate::common::{Daemon as Kill, Scratch, command as bedside, start_daemon, start_daemon_interval, wait_for, wait_history_samples, wait_sample_after_ms};
use bedside_client::Client;
use bedside_client::proto::json::{self, Value};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn run(dir: &Path, args: &[&str]) -> Output {
    bedside(dir, args).output().unwrap()
}

fn parsed(text: &str) -> Value {
    json::parse(text).unwrap_or_else(|e| panic!("{e:?}: {text}"))
}

fn unix(v: &Value) -> i64 {
    v.get("unix").and_then(Value::as_f64).unwrap() as i64
}

/// `status` says by its exit status whether a daemon answered.
#[test]
fn status_is_scriptable() {
    let dir = Scratch::short("status");
    let out = run(&dir.0, &["status"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.starts_with("daemon     not running (no answer on "), "{text}");
    let out = run(&dir.0, &["status", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let v = parsed(&String::from_utf8_lossy(&out.stdout));
    assert_eq!((v.get("running"), v.get("answered"), v.get("info")), (Some(&Value::Bool(false)), Some(&Value::Bool(false)), Some(&Value::Null)));

    let _d = start_daemon(&dir.0);
    let out = run(&dir.0, &["status"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.starts_with("daemon     running (") && text.contains("\n  host="), "{text}");
    let out = run(&dir.0, &["status", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let v = parsed(&String::from_utf8_lossy(&out.stdout));
    assert_eq!((v.get("answered"), v.get("error")), (Some(&Value::Bool(true)), Some(&Value::Null)));
    assert!(v.get("info").and_then(|i| i.get("host")).and_then(Value::as_str).is_some());
    let tiers = v.get("storage").and_then(|s| s.get("tiers")).and_then(Value::as_arr).unwrap();
    let names: Vec<&str> = tiers.iter().filter_map(|t| t.get("tier")?.as_str()).collect();
    assert_eq!(names, ["raw", "1m", "15m"]);
}

/// `tail` goes on with the samples of a daemon that was restarted under it.
/// (It used to read the files once and then show nothing more.)
#[test]
fn tail_follows_a_restarted_daemon() {
    let dir = Scratch::short("tail");
    let d = start_daemon_interval(&dir.0, "0.1");
    wait_sample_after_ms(&dir.0, 0, 15);
    let mut tail = Kill(bedside(&dir.0, &["tail", "-n", "1", "--ndjson"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
    let (tx, rx) = mpsc::channel();
    let so = tail.0.stdout.take().unwrap();
    std::thread::spawn(move || BufReader::new(so).lines().map_while(Result::ok).all(|l| tx.send(unix(&parsed(&l))).is_ok()));
    let (wait_tx, wait_rx) = mpsc::channel();
    let se = tail.0.stderr.take().unwrap();
    let err_thread = std::thread::spawn(move || {
        let mut all = String::new();
        let mut notified = false;
        for line in BufReader::new(se).lines().map_while(Result::ok) {
            if !notified && line.contains("waiting for it") {
                let _ = wait_tx.send(());
                notified = true;
            }
            all.push_str(&line);
            all.push('\n');
        }
        all
    });
    let next = || rx.recv_timeout(Duration::from_secs(30)).expect("a sample");
    let (a, b) = (next(), next());
    assert!(b > a);
    drop(d);
    // wait until tail notices the daemon is gone and starts waiting for it
    wait_rx.recv_timeout(Duration::from_secs(15)).expect("tail did not report waiting for it");
    while rx.try_recv().is_ok() {}
    let back = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let _d = start_daemon_interval(&dir.0, "0.1");
    let mut last = 0;
    for _ in 0..3 {
        let t = next();
        assert!(t > last, "each sample once, in order");
        last = t;
    }
    assert!(last >= back, "samples of the new daemon: {last} < {back}");
    let _ = tail.0.kill();
    let _ = tail.0.wait();
    let err = err_thread.join().unwrap();
    assert_eq!(err.matches("waiting for it").count(), 1, "{err}");
}

/// `[custom] dir`: the numbers in its files become series with history, and
/// are still found by glob once their file is gone.
#[test]
fn files_of_numbers_are_recorded() {
    let dir = Scratch::short("custom");
    let m = dir.0.join("metrics");
    std::fs::create_dir_all(&m).unwrap();
    std::fs::write(m.join("queue"), "queue.depth 12.5\n../evil 1\n").unwrap();
    std::fs::write(dir.0.join("config.toml"), format!("fsync_seconds = 1\n[custom]\ndir = \"{}\"\n", m.display())).unwrap();
    let d = start_daemon(&dir.0);
    let sock = dir.0.join("sock").to_str().unwrap().to_string();
    let mut c = Client::open(&sock, None).unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    let mut delay = Duration::from_millis(10);
    let found = |r: &bedside_client::proto::sensors::Reading| r.label == "x.queue.depth" && r.number() == Some(12.5);
    while !c.sensors().unwrap().readings.iter().any(found) {
        assert!(Instant::now() < until, "{}", std::fs::read_to_string(dir.0.join("daemon.log")).unwrap_or_default());
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(50));
    }
    assert!(c.info().unwrap().serves_sensors());
    let log = std::fs::read_to_string(dir.0.join("daemon.log")).unwrap();
    assert_eq!(log.matches("queue line 2: not a name").count(), 1, "{log}");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let x: Vec<String> = c.recorded_names(now - 60, now + 60).unwrap().into_iter().filter(|n| n.starts_with("x.")).collect();
    assert_eq!(x, ["x.queue.depth"]);
    let summary = || {
        let out = run(&dir.0, &["summary", "--since", "1h", "--metrics", "x.*", "--json"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let v = parsed(&String::from_utf8_lossy(&out.stdout));
        let s = v.get("series").and_then(Value::as_arr).unwrap().first().cloned().unwrap();
        (s.get("name").and_then(Value::as_str).unwrap().to_string(), s.get("max").and_then(Value::as_f64).unwrap())
    };
    // wait until the sample is strictly before `now` (included in summary)
    wait_history_samples(&dir.0, &["x.queue.depth"], 1, 15);
    assert_eq!(summary(), ("x.queue.depth".to_string(), 12.5));
    std::fs::remove_file(m.join("queue")).unwrap();
    // wait until the WAL has flushed the custom series before killing the daemon
    let wal = dir.0.join("data/wal");
    wait_for("wal flush of x.queue.depth", &dir.0, || std::fs::read(&wal).is_ok_and(|b| b.windows(b"x.queue.depth".len()).any(|w| w == b"x.queue.depth")), 15);
    drop((c, d));
    assert_eq!(summary().1, 12.5, "from the files");
    let _d = start_daemon(&dir.0);
    assert_eq!(summary().1, 12.5);
}

/// `bedside mark` and `bedside marks`, with the daemon and without; its
/// start and the machine's boot are marks of their own, once.
#[test]
fn marks_of_a_daemon() {
    let dir = Scratch::short("marks");
    std::fs::write(dir.0.join("config.toml"), "").unwrap();
    let marks = || {
        let out = run(&dir.0, &["marks", "--since", "20y", "--json"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let v = parsed(&String::from_utf8_lossy(&out.stdout));
        let text = |m: &Value, k: &str| m.get(k).and_then(Value::as_str).unwrap().to_string();
        v.get("marks").and_then(Value::as_arr).unwrap().iter().map(|m| (text(m, "kind"), text(m, "text"))).collect::<Vec<_>>()
    };
    let out = run(&dir.0, &["mark", "lost"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("no daemon"));
    let d = start_daemon(&dir.0);
    let out = run(&dir.0, &["mark", "new kernel"]);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success() && said.ends_with("  note     new kernel\n"), "{said}");
    assert!(!run(&dir.0, &["mark", " "]).status.success());
    let with = marks();
    let note = ("note".to_string(), "new kernel".to_string());
    assert!(with.contains(&note) && with.iter().filter(|m| m.0 == "start").count() == 1, "{with:?}");
    assert!(with.iter().filter(|m| m.0 == "boot").count() <= 1, "{with:?}");
    drop(d);
    assert_eq!(marks(), with, "from the file");
    // started again at once: no other mark
    let _d = start_daemon(&dir.0);
    assert_eq!(marks(), with);
}

/// The reports of a live daemon, through its socket: more samples than one
/// answer holds, the JSON forms, and bad command lines.
#[test]
fn reports_through_the_daemon() {
    let dir = Scratch::short("reports");
    let _d = start_daemon(&dir.0);
    wait_history_samples(&dir.0, &["cpu", "load1"], 2, 15);
    let ok = |args: &[&str]| {
        let out = run(&dir.0, args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    // (used to be "server error: TooLarge")
    assert!(ok(&["show", "-n", "100000"]).lines().count() >= 3);
    let v = parsed(&ok(&["show", "-n", "2", "--json"]));
    assert_eq!(v.get("samples").and_then(Value::as_arr).map(|a| a.len()), Some(2));
    let v = parsed(&ok(&["summary", "--since", "1h", "--metrics", "cpu,load1", "--json"]));
    assert_eq!(v.get("series").and_then(Value::as_arr).map(|a| a.len()), Some(2));
    assert!(ok(&["export", "--since", "1m", "--metrics", "cpu"]).starts_with("time,unix,cpu\n"));
    let nd = ok(&["export", "--since", "1m", "--metrics", "cpu", "--ndjson"]);
    assert!(nd.lines().count() >= 2, "{nd}");
    for l in nd.lines() {
        assert!(parsed(l).get("unix").and_then(Value::as_f64).is_some(), "{l}");
    }
    let v = parsed(&ok(&["export", "--since", "1m", "--json"]));
    assert!(v.get("series").and_then(Value::as_arr).is_some_and(|a| !a.is_empty()), "{v:?}");
    assert!(v.get("rows").and_then(Value::as_arr).is_some_and(|a| a.len() >= 2), "{v:?}");
    assert!(ok(&["export", "--prom", "--metrics", "cpu"]).contains("series=\"cpu\",unit=\"%\"} "));
    for (args, want) in [
        (&["export", "--metrics", "cpuu,cpu"][..], "has no series 'cpuu'"),
        (&["export", "--since", "3d", "--step", "1s"], "use --step 2s or more"),
        (&["summary", "--since", "2026-12-16 8:00"], "bad --since"),
        (&["summary", "--since", "1h", "--until", "2h"], "--until must be later"),
        (&["show", "--since", "1h"], "does not apply"),
    ] {
        let out = run(&dir.0, args);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && err.contains(want), "{args:?}: {err}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}
