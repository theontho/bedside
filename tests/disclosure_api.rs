//! Protocol 3 version-upgrade check against a bedside 0.3.0 binary.
//!
//! Kept as a standalone test target so `ci.yml` can continue invoking
//! `cargo test --locked --test disclosure_api -- --ignored --exact protocol_3_peers_are_told_to_upgrade`.
//! Active disclosure API tests live in `tests/integration/disclosure_api.rs`.
//!
//! Needs the TCP API (the `net` feature).
#![cfg(feature = "net")]
mod common;
use bedside_client::auth::TokenSpec;
use bedside_client::{Addr, Client, ConnError};
use common::{Daemon, Scratch, bin, chmod, command, command_of, free_port, listening, start_daemon_on_port};
use std::path::{Path, PathBuf};

/// A daemon with these `[api]` lines on a TCP port, and a token `laptop`
/// in `key` when auth is required.
struct Setup {
    _s: Scratch,
    dir: PathBuf,
    addr: String,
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
        |d| command(d, &["daemon", "--interval", "1"]),
        |sock| Client::open(sock, None).is_ok(),
        |d, _| listening(d),
    );
    Setup { _s: s, dir, addr: format!("127.0.0.1:{port}"), _d: d }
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
