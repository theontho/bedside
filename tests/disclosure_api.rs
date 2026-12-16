//! End to end: who gets process command lines and the environment variables a
//! listening request names (`[api] proc_args`, `proc_env`), from scratch
//! daemons (their own config, data directory, socket, tokens and home
//! directory: nothing of this user's is read). By default ("auto") local
//! clients and TCP clients that authenticated with a token (an encrypted
//! session) get them; auth = "off" gets the safe view. And the version check
//! against bedside 0.3.
//!
//! Needs the TCP API (the `net` feature).
#![cfg(feature = "net")]
use bedside_client::auth::TokenSpec;
use bedside_client::{Addr, Client, ConnError, EnvStatus, ListeningRequest, SortKey, proto};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The binary under test; BEDSIDE_BIN overrides it.
fn bin() -> String {
    std::env::var("BEDSIDE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_bedside").to_string())
}

/// An environment variable of the daemon a client may ask for.
const VAR: &str = "BEDSIDE_IT_DISCLOSE";
const VAL: &str = "not-for-the-network";

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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

/// `bedside ARGS` on the scratch directory `dir`, in its own home.
fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .args(["--socket", dir.join("sock").to_str().unwrap()])
        .env("HOME", dir.join("home"))
        .env("USERPROFILE", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("XDG_DATA_HOME", dir.join("xdg-data"))
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null());
    cmd
}

/// A daemon with these `[api]` lines on a TCP port, and a token `laptop`
/// in `key` when auth is required.
struct Setup {
    _s: Scratch,
    dir: PathBuf,
    addr: String,
    pid: u32,
    _d: Daemon,
}

fn setup(tag: &str, api: &str) -> Setup {
    let dir = std::env::temp_dir().join(format!("bedside-disclose-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    setup_with(&dir, "", api)
}

/// The daemon of `setup` in `dir`, with `top` before the `[api]` lines.
fn setup_with(dir: &Path, top: &str, api: &str) -> Setup {
    let dir = dir.to_path_buf();
    let s = Scratch(dir.clone());
    let tokens = dir.join("tokens");
    let cfg = |addr: &str| format!("{top}\n[api]\nlisten = [\"{addr}\"]\ntokens = \"{}\"\n{api}\n", tokens.display().to_string().replace('\\', "/"));
    let mut addr = format!("127.0.0.1:{}", free_port());
    std::fs::write(dir.join("config.toml"), cfg(&addr)).unwrap();
    if api.contains("auth = \"required\"") {
        let o = command(&dir, &["token", "add", "laptop"]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        std::fs::write(dir.join("key"), &o.stdout).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    let sock = dir.join("sock").to_str().unwrap().to_string();
    // a port the daemon could not take (see free_port): another
    for _ in 0..10 {
        let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
        let mut cmd = command(&dir, &["daemon", "--interval", "1"]);
        cmd.env(VAR, VAL).stdout(log.try_clone().unwrap()).stderr(log);
        let d = Daemon(cmd.spawn().unwrap());
        let pid = d.0.id();
        let until = Instant::now() + Duration::from_secs(20);
        while Client::open(&sock, None).is_err() {
            assert!(Instant::now() < until, "no daemon after 20 s: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
            std::thread::sleep(Duration::from_millis(100));
        }
        if listening(&dir) {
            return Setup { _s: s, dir, addr, pid, _d: d };
        }
        drop(d);
        addr = format!("127.0.0.1:{}", free_port());
        std::fs::write(dir.join("config.toml"), cfg(&addr)).unwrap();
    }
    panic!("no free port in 10 tries: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
}

/// How a test client connects.
#[derive(Clone, Copy, Debug)]
enum Via {
    Socket,
    Stdio,
    /// TCP, no token (auth = "off")
    Open,
    /// TCP, the token (an encrypted session)
    Token,
}

impl Setup {
    fn client(&self, via: Via) -> Client {
        let tcp: Addr = self.addr.parse().unwrap();
        let token = || TokenSpec::File(self.dir.join("key"));
        match via {
            Via::Socket => Client::open(self.dir.join("sock").to_str().unwrap(), None).unwrap(),
            Via::Stdio => {
                let mut cmd = command(&self.dir, &["connect", "--stdio"]);
                let log = std::fs::File::create(self.dir.join("stdio.log")).unwrap();
                cmd.stderr(log);
                Client::over_command(cmd).unwrap()
            }
            Via::Open => Client::connect(&tcp).unwrap(),
            Via::Token => Client::connect_with_token(&tcp, Some(&token())).unwrap(),
        }
    }

    /// What `via` gets: (command line, environment). The environment counts as
    /// given where Windows says it cannot read one (it would have been sent).
    fn sees(&self, via: Via) -> (bool, bool) {
        let mut c = self.client(via);
        assert_eq!(c.conn().is_encrypted(), matches!(via, Via::Token), "{via:?}: encrypted");
        // a failed request shows the daemon's log (and connect --stdio's stderr)
        let log = || {
            let mut out = std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default();
            let stdio = std::fs::read_to_string(self.dir.join("stdio.log")).unwrap_or_default();
            if !stdio.is_empty() {
                out.push_str("\n--- stdio.log ---\n");
                out.push_str(&stdio);
            }
            out
        };
        let l = c.listening_with(&ListeningRequest::new().env([VAR])).unwrap_or_else(|e| panic!("{via:?}: listening: {e:?}\n{}", log()));
        let me = l.listeners.iter().find(|r| r.pid == Some(self.pid)).unwrap_or_else(|| panic!("{via:?}: the daemon's listener in {l:?}"));
        let args = me.args.as_ref().is_some_and(|a| a.contains("daemon"));
        let env = match l.env {
            EnvStatus::Sent => {
                let v = me.env.as_ref().expect("env sent");
                assert!(v.iter().any(|(k, v)| k == VAR && v == VAL), "{via:?}: {v:?}");
                true
            }
            // Windows reads no process's environment
            EnvStatus::Unsupported => cfg!(windows),
            EnvStatus::Withheld => false,
            other => panic!("{via:?}: env={other:?}"),
        };
        // the process list: command lines in it or not (this test's own
        // processes have some, so a list with details has one)
        let ps = c.processes(SortKey::Mem, proto::procs::MAX_ROWS).unwrap_or_else(|e| panic!("{via:?}: processes: {e:?}\n{}", log()));
        let p_args = ps.iter().any(|p| p.args.as_ref().is_some_and(|a| !a.is_empty()));
        assert_eq!(p_args, args, "{via:?}: `p` and `t` agree");
        (args, env)
    }

    fn expect(&self, via: Via, want: bool) {
        let (args, env) = self.sees(via);
        assert_eq!((args, env), (want, want), "{via:?}: (args, env)");
    }
}

/// The default ("auto") with auth required: local clients and clients
/// with a token (encrypted) see everything, with no warning in the log.
#[test]
fn auto_gives_details_to_local_and_token_clients() {
    let s = setup("auto", "auth = \"required\"");
    s.expect(Via::Socket, true);
    s.expect(Via::Stdio, true);
    s.expect(Via::Token, true);
    let log = std::fs::read_to_string(s.dir.join("daemon.log")).unwrap();
    assert!(!log.contains("warning"), "no warning for the defaults: {log}");
}

/// auth = "off": no TCP client is known, so none gets details by default,
/// nor environments even with proc_env = "all".
#[test]
fn auth_off_gets_the_safe_view() {
    let s = setup("off", "auth = \"off\"");
    s.expect(Via::Socket, true);
    s.expect(Via::Open, false);
    let s = setup("offall", "auth = \"off\"\nproc_args = \"all\"\nproc_env = \"all\"");
    let (args, env) = s.sees(Via::Open);
    assert_eq!((args, env), (true, false), "all: command lines, never environments");
}

/// The explicit settings keep their meaning: "local" withholds from a
/// client with a token, "none" withholds from local clients as well.
#[test]
fn explicit_settings() {
    let s = setup("local", "auth = \"required\"\nproc_args = \"local\"\nproc_env = \"local\"");
    s.expect(Via::Socket, true);
    s.expect(Via::Token, false);
    let s = setup("none", "auth = \"required\"\nproc_args = \"none\"\nproc_env = \"none\"");
    s.expect(Via::Socket, false);
    // each on its own: command lines yes, environments no
    let s = setup("mixed", "auth = \"required\"\nproc_args = \"all\"\nproc_env = \"none\"");
    let (args, env) = s.sees(Via::Token);
    assert_eq!((args, env), (true, false));
}

/// `[api] encrypt` and a host's `encrypt` were removed in 0.4.0: a config
/// that still has one does not load, and says why.
#[test]
fn an_encrypt_setting_is_refused() {
    let dir = std::env::temp_dir().join(format!("bedside-disclose-enc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let _s = Scratch(dir.clone());
    for text in ["[api]\nencrypt = \"on\"\n", "[hosts]\nbox = { addr = \"box:7777\", encrypt = \"off\" }\n"] {
        std::fs::write(dir.join("config.toml"), text).unwrap();
        let o = command(&dir, &["status"]).output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && err.contains("encrypt was removed in bedside 0.4.0"), "{text}: {err}");
    }
}

/// `command`, run with the binary `b` instead.
fn command_of(b: &str, dir: &Path, args: &[&str]) -> Command {
    let cmd = command(dir, args);
    let mut c = Command::new(b);
    c.args(cmd.get_args()).stdin(Stdio::null());
    // the variables `command` sets, and those it removes
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    c
}

/// A `[hosts]` entry `box` for `addr` with the scratch key.
fn add_host(dir: &Path, addr: &str) {
    let cfg = dir.join("config.toml");
    let mut t = std::fs::read_to_string(&cfg).unwrap();
    t.push_str(&format!("[hosts]\nbox = {{ addr = \"{addr}\", token = \"file:{}\" }}\n", dir.join("key").display().to_string().replace('\\', "/")));
    std::fs::write(&cfg, t).unwrap();
}

/// `export --host box` with the binary `b`: its stderr, after it failed.
fn export_fails(b: &str, dir: &Path) -> String {
    let o = command_of(b, dir, &["export", "--host", "box", "--metrics", "cpu", "--csv", "--since", "5m"]).output().unwrap();
    assert!(!o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// bedside 0.3 (protocol 3) and this one, both ways, over TCP with a
/// token, over TCP without one, and on the local socket: each side says
/// which to upgrade. Needs a 0.3.0 binary in BEDSIDE_OLD_BIN, so it runs
/// only when asked for (`-- --ignored`), as ci.yml does.
#[test]
#[ignore = "needs a bedside 0.3.0 binary in BEDSIDE_OLD_BIN"]
fn protocol_3_peers_are_told_to_upgrade() {
    let old = std::env::var("BEDSIDE_OLD_BIN").expect("BEDSIDE_OLD_BIN: the path of a bedside 0.3.0 binary");
    let upgrade_client = "upgrade bedside on the client";
    // a new daemon, an old client: TCP with a token, and the local socket
    let s = setup("newd", "auth = \"required\"");
    add_host(&s.dir, &s.addr);
    let e = export_fails(&old, &s.dir);
    assert!(e.contains(upgrade_client), "old client, new daemon, TCP: {e}");
    let o = command_of(&old, &s.dir, &["summary", "--since", "5m"]).output().unwrap();
    let out = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(out.contains(upgrade_client), "old client, new daemon, local socket: {out}");
    let s = setup("newdoff", "auth = \"off\"");
    let cfg = s.dir.join("config.toml");
    let t = std::fs::read_to_string(&cfg).unwrap() + &format!("[hosts]\nbox = \"{}\"\n", s.addr);
    std::fs::write(&cfg, t).unwrap();
    let e = export_fails(&old, &s.dir);
    assert!(e.contains(upgrade_client), "old client, new daemon, TCP without auth: {e}");

    // an old daemon, new clients: the CLI and bedside-client
    for (tag, auth) in [("olddreq", "required"), ("olddoff", "off")] {
        let dir = std::env::temp_dir().join(format!("bedside-disclose-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let _s = Scratch(dir.clone());
        let mut addr = format!("127.0.0.1:{}", free_port());
        let tokens = dir.join("tokens").display().to_string().replace('\\', "/");
        // `jobs` is a 0.3 key: its daemon is not to track this machine's jobs
        let cfg = |addr: &str| format!("jobs = false\n[api]\nlisten = [\"{addr}\"]\nauth = \"{auth}\"\ntokens = \"{tokens}\"\n");
        std::fs::write(dir.join("config.toml"), cfg(&addr)).unwrap();
        let o = command_of(&old, &dir, &["token", "add", "laptop"]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        std::fs::write(dir.join("key"), &o.stdout).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        // a port the daemon could not take (see free_port): another
        let mut tries = 0;
        let _d = loop {
            let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
            let d = Daemon(command_of(&old, &dir, &["daemon", "--interval", "1"]).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap());
            // its local socket answers (refusing this client): its TCP ports are tried
            let until = Instant::now() + Duration::from_secs(20);
            while matches!(Client::open(dir.join("sock").to_str().unwrap(), None), Err(ConnError::Io(_))) {
                assert!(Instant::now() < until, "no old daemon after 20 s");
                std::thread::sleep(Duration::from_millis(100));
            }
            if listening(&dir) {
                break d;
            }
            tries += 1;
            assert!(tries < 10, "no free port in 10 tries");
            drop(d);
            addr = format!("127.0.0.1:{}", free_port());
            std::fs::write(dir.join("config.toml"), cfg(&addr)).unwrap();
        };
        let tcp: Addr = addr.parse().unwrap();
        let token = (auth == "required").then(|| TokenSpec::File(dir.join("key")));
        let e = Client::connect_with_token(&tcp, token.as_ref()).err().expect("an old daemon refused");
        assert!(matches!(e, ConnError::Version { daemon: 3 }), "{tag}: {e:?}");
        assert!(e.to_string().contains("upgrade bedside on the daemon's host"), "{e}");
        let e = Client::open(dir.join("sock").to_str().unwrap(), None).err().expect("an old daemon refused");
        assert!(matches!(e, ConnError::Version { daemon: 3 }), "{tag}, local socket: {e:?}");
        if auth == "required" {
            add_host(&dir, &addr);
            let e = export_fails(&bin(), &dir);
            assert!(e.contains("upgrade bedside on the daemon's host"), "{tag}: new client, old daemon: {e}");
        }
    }
}
