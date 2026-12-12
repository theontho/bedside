//! End to end: bedside-client against a scratch daemon (its own config,
//! data directory and socket): info, history, the daemon's errors as typed
//! errors, live samples taken with next(), latest() and try_next(), and
//! the child-process transport through the real `bedside connect --stdio`.
use bedside_client::proto::{self, req, resp};
use bedside_client::{Client, ConnError, ServerError};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The binary under test; BEDSIDE_BIN overrides it.
fn bin() -> String {
    std::env::var("BEDSIDE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_bedside").to_string())
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("bedside-client-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    // no agent or job tracking: nothing of this user's is read, and `g`
    // and `k` get their errors
    std::fs::write(d.join("config.toml"), "agents = false\njobs = false\n").unwrap();
    Scratch(d)
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `--config`, `--data` and `--socket` of the scratch directory.
fn scratch_args(cmd: &mut Command, dir: &Path) {
    cmd.args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .args(["--socket", dir.join("sock").to_str().unwrap()])
        .env("XDG_CONFIG_HOME", dir.join("xdg"));
}

fn start_daemon(dir: &Path) -> Daemon {
    let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
    let mut cmd = Command::new(bin());
    cmd.args(["daemon", "--interval", "1"]).stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log);
    scratch_args(&mut cmd, dir);
    let d = Daemon(cmd.spawn().unwrap());
    let sock = sock(dir);
    let until = Instant::now() + Duration::from_secs(20);
    while Client::open(&sock, None).is_err() {
        assert!(Instant::now() < until, "no daemon after 20 s: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(100));
    }
    d
}

fn sock(dir: &Path) -> String {
    dir.join("sock").to_str().unwrap().to_string()
}

/// `bedside connect --stdio` on the scratch daemon, as a Command.
fn stdio_command(dir: &Path) -> Command {
    let mut cmd = Command::new(bin());
    cmd.args(["connect", "--stdio"]).stderr(Stdio::null());
    scratch_args(&mut cmd, dir);
    cmd
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

/// Requests, errors and live samples over one client.
fn exercise(mut c: Client) {
    let info = c.info().unwrap();
    assert!(info.host().is_some(), "{info:?}");
    assert_eq!(info.proto(), Some(proto::VERSION));

    // the daemon's errors, typed
    let mut b = Vec::new();
    proto::encode_agents(&mut b, 0, 0);
    assert!(matches!(c.request(&b, resp::AGENTS), Err(ConnError::Server(ServerError::NoAgents))));
    let mut b = Vec::new();
    let at = proto::begin(&mut b, req::JOB_SERIES);
    proto::str16(&mut b, "nope");
    proto::end(&mut b, at);
    assert!(matches!(c.request(&b, resp::COMPACT), Err(ConnError::Server(ServerError::NoJobs))));
    let mut b = Vec::new();
    proto::simple(&mut b, b'~');
    assert!(matches!(c.request(&b, resp::INFO), Err(ConnError::Server(ServerError::UnknownRequest))));
    // refused before it is sent
    assert!(matches!(c.history(10, 5, 1, &["cpu"]), Err(ConnError::Server(ServerError::BadRange))));
    // the connection is still good
    let t = now();
    let h = c.history(t - 60, t + 1, 1, &["cpu"]).unwrap();
    assert_eq!(h.series.len(), 1);

    let mut live = c.subscribe().unwrap();
    live.set_timeout(Some(Duration::from_secs(10)));
    let first = live.next().unwrap().to_owned();
    assert!(first.get("cpu").is_some() || first.iter().count() > 0, "{first:?}");
    // each filesystem of the info has its series, avail too; the home
    // directory's is one of them
    for f in info.filesystems() {
        assert!(live.directory().series.iter().any(|(n, _)| *n == f.avail()), "{} in {:?}", f.avail(), live.directory());
    }
    if let Some(h) = info.home_fs() {
        assert!(info.filesystems().iter().any(|f| f.label == h), "{h} in {info:?}");
    }

    // latest() and try_next() never wait
    let t0 = Instant::now();
    let _ = live.latest().unwrap();
    assert!(live.latest().unwrap().is_none(), "nothing new right after draining");
    assert!(live.try_next().unwrap().is_none());
    assert!(t0.elapsed() < Duration::from_millis(500), "{:?}", t0.elapsed());

    // on a 2.5 s tick: the newest of the samples that came meanwhile
    std::thread::sleep(Duration::from_millis(2500));
    let newest = live.latest().unwrap().expect("samples arrived").to_owned();
    assert!(newest.time() > first.time(), "{} after {}", newest.time(), first.time());
    assert!(live.latest().unwrap().is_none(), "all taken");

    // a short timeout runs out between samples (one a second)
    live.set_timeout(Some(Duration::from_millis(50)));
    let timed_out = (0..10).any(|_| matches!(live.next(), Err(ConnError::Timeout)));
    assert!(timed_out);

    // an owned sample goes to another thread
    let t = std::thread::spawn(move || newest.time()).join().unwrap();
    assert!(t > 0);
}

#[test]
fn client_on_the_local_socket() {
    let s = scratch("local");
    let _d = start_daemon(&s.0);
    exercise(Client::open(&sock(&s.0), None).unwrap());
}

/// The child-process transport: what `ssh HOST bedside connect --stdio`
/// does, without ssh. The daemon sees a client of its local socket.
#[test]
fn client_over_connect_stdio() {
    let s = scratch("stdio");
    let _d = start_daemon(&s.0);
    exercise(Client::over_command(stdio_command(&s.0)).unwrap());

    // a command that ends at once (no daemon on that socket): Exited,
    // with the status that says so
    let mut cmd = Command::new(bin());
    cmd.args(["connect", "--stdio", "--socket", s.0.join("nothing-here").to_str().unwrap()]).stderr(Stdio::null());
    let mut c = Client::over_command(cmd).unwrap();
    let e = c.info().err().unwrap();
    assert!(matches!(&e, ConnError::Exited(st) if st.code() == Some(proto::NO_DAEMON_EXIT)), "{e:?}");
    assert_eq!(e.failure(), bedside_client::Failure::NoDaemon);
    // bedside not on the PATH (a shell's 127)
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec no-such-bedside-here connect --stdio"]).stderr(Stdio::null());
        let e = Client::over_command(cmd).unwrap().info().err().unwrap();
        assert_eq!(e.failure(), bedside_client::Failure::NotInstalled, "{e:?}");
    }

    // a command that does not exist: the spawn fails
    let e = Client::over_command(Command::new(s.0.join("no-such-program"))).err().unwrap();
    assert!(matches!(e, ConnError::Io(_)), "{e:?}");
}

/// Alerts: a daemon without rules refuses `w` (and does not say `alerts=1`);
/// one with a rule that always holds answers it with the active alert, and
/// `bedside alerts` lists it.
#[test]
fn client_alerts() {
    let s = scratch("alerts");
    let d = start_daemon(&s.0);
    let mut c = Client::open(&sock(&s.0), None).unwrap();
    assert!(!c.info().unwrap().serves_alerts());
    assert!(matches!(c.alerts(), Err(ConnError::Server(ServerError::NoAlerts))));
    drop((c, d));
    if !cfg!(feature = "alerts") {
        return;
    }
    std::fs::write(s.0.join("config.toml"), "agents = false\njobs = false\n[alerts]\ndesktop = false\n[alerts.rules]\nalways = \"cpu >= 0\"\n").unwrap();
    let _d = start_daemon(&s.0);
    let mut c = Client::open(&sock(&s.0), None).unwrap();
    assert!(c.info().unwrap().serves_alerts());
    let until = Instant::now() + Duration::from_secs(10);
    let a = loop {
        let a = c.alerts().unwrap();
        if a.active().count() > 0 || Instant::now() > until {
            break a;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(a.t > 0);
    let first = a.active().next().expect("the rule fired");
    assert_eq!((first.rule.as_str(), first.subject.as_str(), first.op.as_str()), ("always", "cpu", ">="));
    let mut cmd = Command::new(bin());
    cmd.arg("alerts");
    scratch_args(&mut cmd, &s.0);
    let out = cmd.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains(": 1 active, 0 cleared\nACTIVE   always  "), "{text}");
}

/// Requests on a subscribed connection, against a real daemon: history
/// and the newest sample interleaved, info, an error answer, the
/// listening sockets, and no sample lost or reordered around them.
#[test]
fn requests_while_subscribed() {
    let s = scratch("subreq");
    let _d = start_daemon(&s.0);
    // a listener of ours, which the daemon (same user) must find
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let mut c = Client::open(&sock(&s.0), None).unwrap();
    // requests abandoned on a timeout (an answer and an E still to come)
    // neither answer the next request nor fail the subscribe
    let t = now();
    let zero = Some(Duration::ZERO);
    assert!(matches!(c.history_with_timeout(t - 86400, t, 1, &["cpu", "mem.used"], zero), Err(ConnError::Timeout)));
    let mut b = Vec::new();
    proto::encode_agents(&mut b, 0, 0);
    assert!(matches!(c.request_with_timeout(&b, resp::AGENTS, zero), Err(ConnError::Timeout)));
    assert!(c.info().unwrap().serves_listening());
    assert!(matches!(c.request_with_timeout(&b, resp::AGENTS, zero), Err(ConnError::Timeout)));
    let mut live = c.subscribe().unwrap();
    live.set_timeout(Some(Duration::from_secs(10)));
    let mut times = vec![live.next().unwrap().time()];
    // let samples pile up unread, then ask: they come after the answer
    std::thread::sleep(Duration::from_millis(2500));
    for round in 0..3 {
        let t = now();
        let h = live.history(t - 60, t + 1, 1, &["cpu", "mem.used"]).unwrap();
        assert_eq!(h.series.len(), 2, "round {round}");
        let info = live.info().unwrap();
        assert!(info.serves_listening(), "{info:?}");
        let mut b = Vec::new();
        proto::encode_agents(&mut b, 0, 0);
        assert!(matches!(live.request(&b, resp::AGENTS), Err(ConnError::Server(ServerError::NoAgents))));
        let ls = live.listening_report().unwrap();
        let me = ls.listeners.iter().find(|r| r.port == port && r.pid == Some(std::process::id()));
        let me = me.unwrap_or_else(|| panic!("port {port} not in {:?}", ls.listeners));
        assert!(me.args.is_some(), "the local socket gets command lines");
        while let Some(x) = live.try_next().unwrap() {
            times.push(x.time());
        }
        times.push(live.latest_or_wait(Some(Duration::from_secs(10))).unwrap().time());
    }
    assert!(times.len() >= 5, "{times:?}");
    assert!(times.windows(2).all(|w| w[0] < w[1]), "samples in order, none repeated: {times:?}");

    // a request blocked in another thread is cancelled with the connection
    live.set_timeout(None);
    let h = live.cancel_handle().unwrap();
    let t = std::thread::spawn(move || {
        // a big history answer keeps the request busy for a moment
        let t = now();
        (0..1000).find_map(|_| live.history(t - 86400, t, 1, &["cpu"]).err())
    });
    std::thread::sleep(Duration::from_millis(50));
    h.cancel().unwrap();
    let e = t.join().unwrap();
    assert!(matches!(e, Some(ConnError::Closed) | Some(ConnError::Io(_))), "{e:?}");

    // a plain client asks too
    let mut c = Client::open(&sock(&s.0), None).unwrap();
    assert!(c.listening().unwrap().iter().any(|r| r.port == port && r.proto == bedside_client::Proto::Tcp));
}
