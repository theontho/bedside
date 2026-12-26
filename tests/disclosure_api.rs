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
mod common;
use bedside_client::auth::TokenSpec;
use bedside_client::{Addr, Client, ConnError, EnvStatus, ListeningRequest, SortKey, proto};
use common::{Daemon, Scratch, bin, chmod, command, command_of, free_port, listening, start_daemon_on_port};
use std::path::{Path, PathBuf};

/// An environment variable of the daemon a client may ask for.
const VAR: &str = "BEDSIDE_IT_DISCLOSE";
const VAL: &str = "not-for-the-network";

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
    let s = Scratch::new(&format!("disclose-{tag}"));
    let dir = s.0.clone();
    let tokens = dir.join("tokens");
    let cfg = |port: u16| format!("[api]\nlisten = [\"127.0.0.1:{port}\"]\ntokens = \"{}\"\n{api}\n", tokens.display().to_string().replace('\\', "/"));
    std::fs::write(dir.join("config.toml"), cfg(free_port())).unwrap();
    if api.contains("auth = \"required\"") {
        let o = command(&dir, &["token", "add", "laptop"]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        std::fs::write(dir.join("key"), &o.stdout).unwrap();
        chmod(&dir.join("key"), 0o600);
    }
    let (port, d) = start_daemon_on_port(
        &dir,
        |p| std::fs::write(dir.join("config.toml"), cfg(p)).unwrap(),
        |d| {
            let mut cmd = command(d, &["daemon", "--interval", "1"]);
            cmd.env(VAR, VAL);
            cmd
        },
        |sock| Client::open(sock, None).is_ok(),
        |d, _| listening(d),
    );
    let pid = d.0.id();
    Setup { _s: s, dir, addr: format!("127.0.0.1:{port}"), pid, _d: d }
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
    let s = Scratch::new("disclose-enc");
    let dir = &s.0;
    for text in ["[api]\nencrypt = \"on\"\n", "[hosts]\nbox = { addr = \"box:7777\", encrypt = \"off\" }\n"] {
        std::fs::write(dir.join("config.toml"), text).unwrap();
        let o = command(dir, &["status"]).output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && err.contains("encrypt was removed in bedside 0.4.0"), "{text}: {err}");
    }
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
        let s = Scratch::new(&format!("disclose-{tag}"));
        let dir = &s.0;
        let tokens = dir.join("tokens").display().to_string().replace('\\', "/");
        // `jobs` is a 0.3 key: its daemon is not to track this machine's jobs
        let cfg = |port: u16| format!("jobs = false\n[api]\nlisten = [\"127.0.0.1:{port}\"]\nauth = \"{auth}\"\ntokens = \"{tokens}\"\n");
        std::fs::write(dir.join("config.toml"), cfg(free_port())).unwrap();
        let o = command_of(&old, dir, &["token", "add", "laptop"]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        std::fs::write(dir.join("key"), &o.stdout).unwrap();
        chmod(&dir.join("key"), 0o600);
        let (port, _d) = start_daemon_on_port(
            dir,
            |p| std::fs::write(dir.join("config.toml"), cfg(p)).unwrap(),
            |d| command_of(&old, d, &["daemon", "--interval", "1"]),
            // its local socket answers (refusing this client): its TCP ports are tried
            |sock| !matches!(Client::open(sock, None), Err(ConnError::Io(_))),
            |d, _| listening(d),
        );
        let addr = format!("127.0.0.1:{port}");
        let tcp: Addr = addr.parse().unwrap();
        let token = (auth == "required").then(|| TokenSpec::File(dir.join("key")));
        let e = Client::connect_with_token(&tcp, token.as_ref()).err().expect("an old daemon refused");
        assert!(matches!(e, ConnError::Version { daemon: 3 }), "{tag}: {e:?}");
        assert!(e.to_string().contains("upgrade bedside on the daemon's host"), "{e}");
        let e = Client::open(dir.join("sock").to_str().unwrap(), None).err().expect("an old daemon refused");
        assert!(matches!(e, ConnError::Version { daemon: 3 }), "{tag}, local socket: {e:?}");
        if auth == "required" {
            add_host(dir, &addr);
            let e = export_fails(&bin(), dir);
            assert!(e.contains("upgrade bedside on the daemon's host"), "{tag}: new client, old daemon: {e}");
        }
    }
}
