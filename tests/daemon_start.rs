//! End to end: what a daemon refuses to start on, and its log file. Each
//! daemon is a scratch one, with its own config, data and socket.
#![cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("bedside-it-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("config.toml"), "").unwrap();
        Scratch(d)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `bedside daemon` with the scratch config and `args`; it never finds this
/// user's own files.
fn daemon(dir: &Path, args: &[&str]) -> Command {
    let bin = std::env::var("BEDSIDE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_bedside").to_string());
    let mut c = Command::new(bin);
    c.args(["daemon", "--config", dir.join("config.toml").to_str().unwrap(), "--socket", dir.join("s").to_str().unwrap()])
        .args(args)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("JOURNAL_STREAM")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    c
}

/// Wait for a daemon that is to give up by itself.
fn ends(c: &mut Command) -> Output {
    let mut child = c.stderr(Stdio::piped()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the daemon kept running");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

/// Regression: without HOME the daemon took /tmp for the home directory,
/// with whatever another user had put there.
#[test]
fn a_daemon_without_a_home_does_not_use_tmp() {
    let s = Scratch::new("nohome");
    let o = ends(daemon(&s.0, &[]).env_remove("HOME").env_remove("XDG_STATE_HOME"));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && err.contains("HOME is not set"), "{err}");
}

/// Regression: a daemon that could not make its local socket ran on, out of
/// reach of every local command, and a file at the socket's path was
/// deleted.
#[test]
fn a_daemon_without_its_socket_fails() {
    let s = Scratch::new("nosock");
    std::fs::write(s.0.join("s"), "precious").unwrap();
    let o = ends(&mut daemon(&s.0, &["--data", s.0.join("data").to_str().unwrap()]));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && err.contains("cannot listen on") && err.contains("not a socket"), "{err}");
    assert_eq!(std::fs::read_to_string(s.0.join("s")).unwrap(), "precious");
}

/// A log file is the user's only, and its messages say when.
#[test]
fn the_log_file_is_private_and_has_times() {
    let s = Scratch::new("log");
    let log = s.0.join("log/bedside.log");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "").unwrap();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut child = daemon(&s.0, &["--data", s.0.join("data").to_str().unwrap(), "--log", log.to_str().unwrap()]).stderr(Stdio::null()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    let mut text = String::new();
    while !text.contains("daemon on") && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
        text = std::fs::read_to_string(&log).unwrap();
    }
    let _ = child.kill();
    let _ = child.wait();
    let line = text.lines().find(|l| l.contains("daemon on")).unwrap_or_else(|| panic!("{text}"));
    // "2026-12-16 08:03:00 bedside: daemon on ..."
    let digits: String = line.chars().take(20).map(|c| if c.is_ascii_digit() { '0' } else { c }).collect();
    assert!(digits == "0000-00-00 00:00:00 " && line[20..].starts_with("bedside: "), "{line}");
    assert_eq!(std::fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600);
}
