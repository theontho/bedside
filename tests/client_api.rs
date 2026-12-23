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
    std::fs::write(d.join("config.toml"), "").unwrap();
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

fn start_daemon_ready(dir: &Path) -> (Daemon, Client) {
    let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
    let mut cmd = Command::new(bin());
    cmd.args(["daemon", "--interval", "1"]).stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log);
    scratch_args(&mut cmd, dir);
    let d = Daemon(cmd.spawn().unwrap());
    let sock = sock(dir);
    let until = Instant::now() + Duration::from_secs(20);
    let first = loop {
        match Client::open(&sock, None) {
            Ok(c) => break c,
            Err(_) => {
                assert!(Instant::now() < until, "no daemon after 20 s: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    (d, first)
}

fn start_daemon(dir: &Path) -> Daemon {
    start_daemon_ready(dir).0
}

/// A port that was free a moment ago, for a daemon's `[api] listen`. The
/// probe's socket can outlive this call: macOS has no SOCK_CLOEXEC, so a
/// child another test thread spawns between the probe's socket() and its
/// close-on-exec flag inherits the socket and holds the port while it runs
/// (#209). [`listening`] says whether the daemon got it.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Whether the daemon in `dir`, already answering on its local socket (so
/// past binding its TCP ports), took every port it was given.
fn listening(dir: &Path) -> bool {
    !std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default().contains("cannot listen on")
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
    // the machine's id, as Sheprd names it, on the local socket; every Mac
    // and Windows machine has one (Linux containers may lack machine-id)
    if let Some(id) = info.machine_id() {
        assert!(id.len() == 36 && id.as_bytes()[14] == b'5', "{id}");
    }
    #[cfg(any(target_os = "macos", windows))]
    assert!(info.machine_id().is_some(), "{info:?}");

    // processes by pid: this test's own process (the daemon sees it: same
    // user), with its command line on the local socket; a pid nobody has
    // has no row
    let me = std::process::id();
    let p = c.processes_by_pid_report(&[me, u32::MAX - 1]).unwrap();
    assert!(p.by_pid);
    assert_eq!(p.processes.iter().map(|r| r.pid).collect::<Vec<_>>(), [me], "{p:?}");
    assert!(p.processes[0].args.is_some() && p.processes[0].mem.is_some(), "{p:?}");

    // the daemon's errors, typed
    let mut b = Vec::new();
    proto::empty_frame(&mut b, b'~');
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
fn mark_without_a_daemon_explains_where_marks_are_kept() {
    let s = scratch("missing-mark");
    let mut cmd = Command::new(bin());
    cmd.args(["mark", "test"]);
    scratch_args(&mut cmd, &s.0);
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    let addr = sock(&s.0);
    #[cfg(windows)]
    let addr = bedside_client::transport::pipe_name(&addr);
    assert!(stderr.contains(&format!("no daemon at {addr}: it keeps the marks")), "{stderr}");
}

#[test]
fn client_on_the_local_socket() {
    let s = scratch("local");
    let _d = start_daemon(&s.0);
    exercise(Client::open(&sock(&s.0), None).unwrap());
}

/// A full daemon still answers status on its trusted local address. Other
/// commands must not mistake either kind of refusal for a missing daemon.
#[test]
fn status_names_holders_without_displacing_any_of_64_subscriptions() {
    let s = scratch("full");
    // Reuse the readiness-probe client as the first subscriber so its close
    // through the Windows named-pipe bridge cannot still hold a slot when the
    // 64th subscription opens (#323).
    let (_d, first) = start_daemon_ready(&s.0);
    let open = || Client::open(&sock(&s.0), None).unwrap();
    let mut held: Vec<_> = std::iter::once(first).chain((1..64).map(|_| open())).map(|c| c.subscribe().unwrap()).collect();
    // The daemon sees the last diagnostic client leave a moment after it did
    // (through the pipe's bridge on Windows): until then Full is the right
    // answer, which status and the TUI retry.
    let open_diagnostic = || {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            match Client::open(&sock(&s.0), None) {
                Err(ConnError::Server(ServerError::Full)) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
                c => return c.unwrap(),
            }
        }
    };
    let command = |args: &[&str]| {
        let mut cmd = Command::new(bin());
        cmd.args(args);
        scratch_args(&mut cmd, &s.0);
        cmd.output().unwrap()
    };
    let assert_full = |args: &[&str]| {
        let out = command(args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("daemon is full") && !err.contains("no daemon"), "{args:?}: {err}");
    };
    // Once through the diagnostic hello, once refused at hello itself.
    for busy in [false, true] {
        let _busy = busy.then(open_diagnostic);
        assert_full(&["reload"]);
        #[cfg(feature = "storage")]
        assert_full(&["storage", "--target", "1G"]);
        assert_eq!(std::fs::read(s.0.join("config.toml")).unwrap(), b"");
    }
    assert!(matches!(open_diagnostic().subscribe().err().unwrap().error(), ConnError::Server(ServerError::Full)));
    // Another client has completed hello and not requested INFO yet.
    let busy = open_diagnostic();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(350));
        drop(busy);
    });
    let out = command(&["status"]);
    release.join().unwrap();
    let status = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && status.contains("clients=64/64 clients, 64 subscribed") && status.contains("clients.full=1"), "{status}");
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    assert!(status.contains(&format!("64 from pid {}", std::process::id())), "{status}");
    assert_eq!(held[0].info().unwrap().get("clients.full"), None);
}

/// The child-process transport: what `ssh HOST bedside connect --stdio`
/// does, without ssh. The daemon sees a client of its local socket.
#[test]
fn client_over_connect_stdio() {
    let s = scratch("stdio");
    let _d = start_daemon(&s.0);
    exercise(Client::over_command(stdio_command(&s.0)).unwrap());
    // the hello's answer is read before the first answer, whichever
    // request comes first
    let mut c = Client::over_command(stdio_command(&s.0)).unwrap();
    let mut b = Vec::new();
    proto::empty_frame(&mut b, b'~');
    assert!(matches!(c.request(&b, resp::INFO), Err(ConnError::Server(ServerError::UnknownRequest))));
    assert!(c.info().unwrap().host().is_some());
    // binary-mode framing: `start` encodes `[0x00, 0x1a, 0x0d, 0x0a]` (NUL,
    // Ctrl-Z, CR, LF) and `nb = 10` (`0x0a`, bare LF) in both request and
    // response wire frames; any text-mode CRLF/Ctrl-Z translation corrupts it
    let tricky_start: i64 = 0x0a0d_1a00;
    let h = c.history(tricky_start, tricky_start + 10, 1, &["cpu"]).unwrap();
    assert_eq!((h.start, h.nb, h.step), (tricky_start, 10, 1));

    // a command that ends at once (no daemon on that socket): Exited,
    // with the status that says so, from the first request; over_command
    // succeeds even when the command ended before the hello (#197)
    let mut cmd = Command::new(bin());
    cmd.args(["connect", "--stdio", "--config", s.0.join("config.toml").to_str().unwrap(), "--socket", s.0.join("nothing-here").to_str().unwrap()])
        .env("HOME", &s.0)
        .env("USERPROFILE", &s.0)
        .env("XDG_CONFIG_HOME", s.0.join("xdg"))
        .stderr(Stdio::null());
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
    assert!(matches!(c.with_timeout(zero).history(t - 86400, t, 1, &["cpu", "mem.used"]), Err(ConnError::Timeout)));
    let mut b = Vec::new();
    proto::empty_frame(&mut b, b'~');
    assert!(matches!(c.with_timeout(zero).request(&b, resp::INFO), Err(ConnError::Timeout)));
    assert!(c.info().unwrap().host().is_some());
    assert!(matches!(c.with_timeout(zero).request(&b, resp::INFO), Err(ConnError::Timeout)));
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
        assert!(info.host().is_some(), "{info:?}");
        let mut b = Vec::new();
        proto::empty_frame(&mut b, b'~');
        assert!(matches!(live.request(&b, resp::INFO), Err(ConnError::Server(ServerError::UnknownRequest))));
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

    // a request blocked in another thread is cancelled with the connection.
    // The thread asks until a request fails (no fixed count: a fast daemon
    // could answer them all before the cancel lands), and says when the
    // first answer came, so the cancel finds the loop running: in a
    // request or between two, every call after it fails. The deadline
    // only keeps a lost cancel from hanging the test.
    live.set_timeout(None);
    let h = live.cancel_handle().unwrap();
    let (running, started) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        // a big history answer keeps the request busy for a moment
        let t = now();
        let until = Instant::now() + Duration::from_secs(60);
        while Instant::now() < until {
            let r = live.history(t - 86400, t, 1, &["cpu"]);
            let _ = running.send(());
            if let Err(e) = r {
                return Some(e);
            }
        }
        None
    });
    started.recv().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    h.cancel().unwrap();
    let e = t.join().unwrap();
    assert!(matches!(e, Some(ConnError::Closed) | Some(ConnError::Io(_))), "{e:?}");

    // a plain client asks too
    let mut c = Client::open(&sock(&s.0), None).unwrap();
    assert!(c.listening().unwrap().iter().any(|r| r.port == port && r.proto == bedside_client::Proto::Tcp));
}

/// The storage settings requests against a scratch daemon: the planner's
/// figures and a change over the local socket (the daemon writes its own
/// config file and reloads), `bedside storage` planning and setting the
/// total, and both requests refused over TCP.
#[test]
fn storage_settings_over_the_socket_not_tcp() {
    use std::io::{Read, Write};
    let s = scratch("storage");
    let file = s.0.join("config.toml");
    // a port the daemon could not take (see free_port): another
    let mut tries = 0;
    let (port, before, _d) = loop {
        let port = free_port();
        if cfg!(feature = "net") {
            std::fs::write(&file, format!("# scratch\n[api]\nlisten = [\"127.0.0.1:{port}\"]\nauth = \"off\"\n")).unwrap();
        }
        let before = std::fs::read_to_string(&file).unwrap();
        let d = start_daemon(&s.0);
        if listening(&s.0) {
            break (port, before, d);
        }
        tries += 1;
        assert!(tries < 10, "no free port in 10 tries: {}", std::fs::read_to_string(s.0.join("daemon.log")).unwrap_or_default());
    };
    let mut c = Client::open(&sock(&s.0), None).unwrap();
    let info = c.info().unwrap();
    if !cfg!(feature = "storage") {
        assert!(!info.serves_storage_cfg());
        assert!(matches!(c.storage(), Err(ConnError::Server(ServerError::UnknownRequest))));
        return;
    }
    assert!(info.serves_storage_cfg(), "{info:?}");
    let f = c.storage().unwrap();
    assert_eq!(f.config, file.to_str().unwrap());
    // no [budget]: the auto total (a recommended notch, at most 256M) and
    // the planner's retention, at least the default
    assert!(f.fs_size.is_some_and(|n| n > 0) && f.categories[0].retention >= 30 * 86400, "{f:?}");
    assert!(f.total_auto && f.total.budget.is_some_and(|b| (8 << 20..=256 << 20).contains(&b)) && f.retention_auto == [true; 3], "{f:?}");
    assert_eq!(info.get("store.limit"), Some("auto"));
    // bedside storage: the plan, a dry run, then the total set
    let run = |args: &[&str]| {
        let mut cmd = Command::new(bin());
        cmd.arg("storage").args(args);
        scratch_args(&mut cmd, &s.0);
        let o = cmd.output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let o = run(&[]);
    assert!(
        o.contains("\ndisk limit   ")
            && o.contains(" ★auto, levels off at ~")
            && o.contains("(a limit, not reserved)")
            && o.contains("\nevery 1 s ")
            && o.contains("--target auto|SIZE|off")
            && o.contains("auto is the recommendation capped at 256M (here "),
        "{o}"
    );
    // 4G: every row scaled up to its ceiling, where the limit stops
    let o = run(&["--target", "4G", "--dry-run"]);
    assert!(o.contains(" ★auto → ") && o.contains("→ 1 year") && o.contains("→ 50 years") && o.contains("every row at its ceiling"), "{o}");
    assert!(o.ends_with("\ndry run: nothing written\n") && std::fs::read_to_string(&file).unwrap() == before, "{o}");
    let mut set = proto::storage::Settings::default();
    set.retention[0] = Some(7 * 86400);
    set.total = Some(Some(1 << 30));
    let m = c.set_storage(&set).unwrap();
    assert!(m.contains("retention raw 7 d") && m.contains("total 1G"), "{m}");
    let sep = if before.is_empty() { "" } else { "\n" };
    assert_eq!(std::fs::read_to_string(&file).unwrap(), format!("{before}{sep}[retention]\nraw = 7\n\n[budget]\ntotal = \"1G\"\n"));
    let info = c.info().unwrap();
    assert!(info.get("store.raw").is_some_and(|v| v.contains(",604800,")), "{info:?}");
    // a size: every row as written (raw 7 d by hand, the others their default)
    let o = run(&[]);
    assert!(o.contains("\nrecommended  data on ") && o.contains("\ndisk limit   1G, levels off at ~") && o.contains("bedside storage --target "), "{o}");
    assert!(o.contains("7 days ") && o.contains("2 years ") && o.contains(" set"), "{o}");
    // 16M is below every row's minimum (~56M): the limit stops there
    let o = run(&["--target", "16M", "--dry-run"]);
    assert!(o.contains("\ndisk limit   1G → ") && o.contains("disk limit can't go below ") && o.contains("every row at its minimum"), "{o}");
    let o = run(&["--target", "256M", "--dry-run"]);
    assert!(o.contains("\ndisk limit   1G → 256M") && o.ends_with("\ndry run: nothing written\n"), "{o}");
    assert!(std::fs::read_to_string(&file).unwrap().contains("total = \"1G\""));
    let o = run(&["--target", "256M"]);
    assert!(o.contains("\nset disk limit 256M: reloaded "), "{o}");
    assert!(std::fs::read_to_string(&file).unwrap().contains("total = \"256M\""));
    let o = run(&["--target", "256M"]);
    assert!(o.ends_with("\nnothing to change\n"), "{o}");
    // a --dump of the page through this daemon writes nothing, even asked to
    if cfg!(feature = "tui") {
        let applied = std::fs::read_to_string(&file).unwrap();
        let mut cmd = Command::new(bin());
        cmd.args(["--dump", "100x24", "--keys", "?Sh\ry"]);
        scratch_args(&mut cmd, &s.0);
        let o = cmd.output().unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && out.contains("nothing written (--dump)"), "{out}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), applied);
    }
    // over TCP: refused, whatever the request
    if !cfg!(feature = "net") {
        return;
    }
    let mut t = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    t.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    // the hello (auth off: nothing more is needed)
    let mut hello = Vec::new();
    proto::auth::hello_frame(&mut hello);
    t.write_all(&hello).unwrap();
    let mut ch = [0u8; 10];
    t.read_exact(&mut ch).unwrap();
    assert_eq!(ch, [6, 0, 0, 0, b'A', 4, 0, 0, 0, 0]);
    let mut put = Vec::new();
    proto::storage::set_frame(&mut put, &set);
    for frame in [vec![1, 0, 0, 0, req::STORAGE], put] {
        t.write_all(&frame).unwrap();
        let mut len = [0u8; 4];
        t.read_exact(&mut len).unwrap();
        let mut b = vec![0u8; u32::from_le_bytes(len) as usize];
        t.read_exact(&mut b).unwrap();
        assert_eq!((b[0], &b[1..]), (resp::ERR, &b"LocalOnly"[..]));
    }
    assert!(std::fs::read_to_string(&file).unwrap().contains("total = \"256M\""), "unchanged");
}

/// `y` end to end: a first sync is full, a later one starts at the last
/// sample the client could have seen, a restart keeps the cursor good
/// (the journal is a file), and a lost journal makes it a full sync again.
#[test]
fn changes_follow_a_cursor_across_restarts() {
    use bedside_client::{Changes, Cursor};
    let s = scratch("changes");
    let ask = |cursor: &Cursor| -> Changes {
        let mut c = Client::open(&sock(&s.0), None).unwrap();
        c.changes(cursor).unwrap()
    };
    let d = start_daemon(&s.0);
    // wait for a sample in the store
    let until = Instant::now() + Duration::from_secs(10);
    let first = loop {
        let ch = ask(&Cursor::NONE);
        if ch.history_from.is_some() {
            break ch;
        }
        assert!(Instant::now() < until, "no history: {ch:?}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(first.full, "{first:?}");
    assert!(first.history_from <= Some(first.t) && first.history_from == first.history_oldest.iter().flatten().min().copied(), "{first:?}");
    std::thread::sleep(Duration::from_millis(2200));
    let second = ask(&first.cursor);
    assert!(!second.full, "{second:?}");
    let from = second.history_from.unwrap();
    // the newest sample when the cursor was handed out
    assert!(from <= first.t && from >= first.t - 3, "{from} vs {}", first.t);
    assert_ne!(second.cursor, first.cursor);
    let third = ask(&second.cursor);
    assert!(!third.full && third.history_from >= Some(first.t), "{third:?}");
    // a payload of another length is Corrupt
    let mut c = Client::open(&sock(&s.0), None).unwrap();
    let mut b = Vec::new();
    let at = proto::begin(&mut b, req::CHANGES);
    b.extend_from_slice(&[0; 39]);
    proto::end(&mut b, at);
    assert!(matches!(c.request(&b, resp::CHANGES), Err(ConnError::Server(ServerError::Corrupt))));
    // a restart: the cursor still holds (without storage nothing is kept:
    // a full sync)
    drop(d);
    let d = start_daemon(&s.0);
    let after = ask(&second.cursor);
    if !cfg!(feature = "storage") {
        assert!(after.full, "{after:?}");
        return;
    }
    assert!(!after.full && after.history_from <= third.history_from && after.history_from >= Some(first.t), "{after:?}");
    // a cursor from somewhere else, or a lost journal: a full sync
    let mut alien = *second.cursor.as_bytes();
    alien[0] ^= 0xff;
    let alien = bedside_client::Cursor::from_bytes(alien);
    assert!(ask(&alien).full);
    drop(d);
    std::fs::remove_file(s.0.join("data").join("changes")).unwrap();
    let _d = start_daemon(&s.0);
    let lost = ask(&second.cursor);
    assert!(lost.full, "{lost:?}");
}
