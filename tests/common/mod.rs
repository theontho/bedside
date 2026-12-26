//! Shared harness for end-to-end integration tests: scratch directories,
//! isolated daemon/CLI commands, loopback port probing with `#209` retry,
//! and raw wire frame helpers.
#![allow(dead_code)]

use bedside_client::Client;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The binary under test; `BEDSIDE_BIN` overrides it (a cross-compiled test
/// run on another machine, where cargo's build path does not exist).
pub fn bin() -> String {
    std::env::var("BEDSIDE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_bedside").to_string())
}

/// A scratch directory removed when dropped.
pub struct Scratch(pub PathBuf);

impl Scratch {
    /// Fresh directory under `std::env::temp_dir()` with an empty `config.toml`
    /// and a `home/` subdirectory.
    pub fn new(tag: &str) -> Scratch {
        Self::at(std::env::temp_dir().join(format!("bedside-it-{tag}-{}", std::process::id())))
    }

    /// Fresh directory under `/tmp` on Unix (keeping Unix socket paths well
    /// below the 104-byte macOS `sun_path` limit).
    #[cfg(unix)]
    pub fn short(tag: &str) -> Scratch {
        Self::at(PathBuf::from(format!("/tmp/bsr-{tag}-{}", std::process::id())))
    }

    fn at(dir: PathBuf) -> Scratch {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::write(dir.join("config.toml"), "").unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A child process killed and reaped when dropped (including on panic).
pub struct Daemon(pub Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Owner-only (or as given) permissions; Windows keeps the inherited ACL.
pub fn chmod(p: &Path, mode: u32) {
    #[cfg(unix)]
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    #[cfg(windows)]
    let _ = (p, mode);
}

/// The path of the scratch directory's default local socket.
pub fn sock(dir: &Path) -> String {
    dir.join("sock").to_str().unwrap().to_string()
}

/// Attach `--config`, `--data`, `--socket` and isolated XDG/helper env vars
/// for `dir` to `cmd`.
pub fn scratch_args(cmd: &mut Command, dir: &Path) {
    cmd.args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .args(["--socket", dir.join("sock").to_str().unwrap()])
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_DATA_HOME", dir.join("xdg-data"))
        .env("BEDSIDE_HELPER_SOCK", dir.join("no-helper"))
        .env_remove("XDG_RUNTIME_DIR");
}

/// `binary ARGS` bound to the scratch directory `dir` (including isolated
/// `HOME` / `USERPROFILE` and null stdin).
pub fn command_of(binary: &str, dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(binary);
    cmd.args(args).env("HOME", dir.join("home")).env("USERPROFILE", dir.join("home")).stdin(Stdio::null());
    scratch_args(&mut cmd, dir);
    cmd
}

/// `bedside ARGS` bound to the scratch directory `dir`.
pub fn command(dir: &Path, args: &[&str]) -> Command {
    command_of(&bin(), dir, args)
}

/// A port that was free a moment ago, for a daemon's `[api] listen`. The
/// probe's socket can outlive this call: macOS has no `SOCK_CLOEXEC`, so a
/// child another test thread spawns between the probe's `socket()` and its
/// close-on-exec flag inherits the socket and holds the port while it runs
/// (#209). Use [`start_daemon_on_port`] to retry when the daemon could not
/// take it.
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Whether the daemon in `dir`, already answering on its local socket (so
/// past binding its TCP ports), took every port it was given.
pub fn listening(dir: &Path) -> bool {
    !std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default().contains("cannot listen on")
}

/// Whether the daemon in `dir` did not fail to bind `addr` specifically.
pub fn listening_on(dir: &Path, addr: &str) -> bool {
    !std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default().contains(&format!("cannot listen on {addr}"))
}

/// Poll `f` until it returns `true`, panicking with `daemon.log` after `secs`.
pub fn wait_for(what: &str, dir: &Path, mut f: impl FnMut() -> bool, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
}

/// Spawn a scratch daemon (`--interval 1`) logging to `dir/daemon.log`,
/// without waiting for readiness.
pub fn spawn_daemon(dir: &Path) -> Daemon {
    let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
    let mut cmd = Command::new(bin());
    cmd.args(["daemon", "--interval", "1"]).stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log);
    scratch_args(&mut cmd, dir);
    Daemon(cmd.spawn().unwrap())
}

/// Start a scratch daemon and return it together with the first connected
/// `Client` once the local socket answers.
pub fn start_daemon_ready(dir: &Path) -> (Daemon, Client) {
    let d = spawn_daemon(dir);
    let s = sock(dir);
    let until = Instant::now() + Duration::from_secs(20);
    let first = loop {
        match Client::open(&s, None) {
            Ok(c) => break c,
            Err(_) => {
                assert!(Instant::now() < until, "no daemon after 20 s: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    (d, first)
}

/// Start a scratch daemon and wait until its local socket answers.
pub fn start_daemon(dir: &Path) -> Daemon {
    start_daemon_ready(dir).0
}

/// Start a daemon on a freshly probed loopback port, retrying up to 10 times
/// when the probe socket was inherited by another thread's child (#209).
pub fn start_daemon_on_port(
    dir: &Path,
    mut write_cfg: impl FnMut(u16),
    mut daemon_cmd: impl FnMut(&Path) -> Command,
    mut ready: impl FnMut(&str) -> bool,
    mut port_ok: impl FnMut(&Path, u16) -> bool,
) -> (u16, Daemon) {
    let s = sock(dir);
    for _ in 0..10 {
        let port = free_port();
        write_cfg(port);
        let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
        let mut cmd = daemon_cmd(dir);
        cmd.stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log);
        let d = Daemon(cmd.spawn().unwrap());
        wait_for("daemon socket", dir, || ready(&s), 20);
        if port_ok(dir, port) {
            return (port, d);
        }
        drop(d);
    }
    panic!("no free port in 10 tries: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
}

/// Build a raw wire frame: 4-byte LE length + type byte + payload.
pub fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = ((payload.len() + 1) as u32).to_le_bytes().to_vec();
    b.push(ty);
    b.extend_from_slice(payload);
    b
}

/// Read one raw wire frame from `s`, returning `None` on EOF/short read.
pub fn read_frame(s: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut h = [0u8; 4];
    s.read_exact(&mut h).ok()?;
    let n = u32::from_le_bytes(h) as usize;
    let mut b = vec![0u8; n];
    s.read_exact(&mut b).ok()?;
    Some((b[0], b[1..].to_vec()))
}
