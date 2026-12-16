//! End to end: a daemon on a scratch socket and a TCP port on 127.0.0.1
//! with auth required, then the TUI dump, export and summary over TCP with
//! and without a token, the fleet view, the Unix socket without one, and a
//! tokens file that others can read.
//!
//! Needs the TCP API and the TUI (the `net` and `tui` features).
#![cfg(all(feature = "net", feature = "tui"))]
use std::io::{Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// The binary under test; BEDSIDE_BIN overrides it (a cross-compiled test
/// run on another machine, where cargo's build path does not exist).
fn bin() -> String {
    std::env::var("BEDSIDE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_bedside").to_string())
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        // SAFETY: signalling our own child.
        #[cfg(unix)]
        unsafe {
            libc_kill(self.0.id() as i32, 15)
        };
        #[cfg(windows)]
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Owner-only (or as given) permissions; Windows keeps the inherited ACL.
fn chmod(p: &Path, mode: u32) {
    #[cfg(unix)]
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    #[cfg(windows)]
    let _ = (p, mode);
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("bedside-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

/// A port that was free a moment ago, for a daemon's `[api] listen`. The
/// probe's socket can outlive this call: macOS has no SOCK_CLOEXEC, so a
/// child another test thread spawns between the probe's socket() and its
/// close-on-exec flag inherits the socket and holds the port while it runs
/// (#209). A daemon is started on one with [`start_daemon_listening`].
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// `bedside ARGS --config CFG --data D --socket S`, with a clean environment.
fn bedside(dir: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!("rc={:?}\nstdout:\n{}\nstderr:\n{}", o.status.code(), String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn start_daemon(dir: &Path, sock: &Path) -> Daemon {
    let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
    let child = Command::new(bin())
        .args(["daemon", "--interval", "1"])
        .args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .args(["--socket", sock.to_str().unwrap()])
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    Daemon(child)
}

/// A daemon with the config `cfg(port)`, answering on its local socket and
/// listening on 127.0.0.1:`port`: another free port while the one tried
/// was still held (see [`free_port`]). Only the IPv4 listener counts: the
/// `[::1]` one fails for good on a host without an IPv6 loopback, and the
/// tests skip their IPv6 checks there.
fn start_daemon_listening(dir: &Path, sock: &Path, port: &mut u16, cfg: impl Fn(u16) -> String) -> Daemon {
    for _ in 0..10 {
        std::fs::write(dir.join("config.toml"), cfg(*port)).unwrap();
        let d = start_daemon(dir, sock);
        // past its local socket's hello, it has tried its TCP ports
        wait_for("the daemon's local socket", || bedside_client::Client::open(sock.to_str().unwrap(), None).is_ok(), 20);
        if !std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default().contains(&format!("cannot listen on 127.0.0.1:{port}")) {
            return d;
        }
        *port = free_port();
    }
    panic!("no free port in 10 tries: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}");
}

fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = ((payload.len() + 1) as u32).to_le_bytes().to_vec();
    b.push(ty);
    b.extend_from_slice(payload);
    b
}

/// One frame from a raw connection.
fn read_frame(s: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut h = [0u8; 4];
    s.read_exact(&mut h).ok()?;
    let n = u32::from_le_bytes(h) as usize;
    let mut b = vec![0u8; n];
    s.read_exact(&mut b).ok()?;
    Some((b[0], b[1..].to_vec()))
}

#[test]
fn auth_required_daemon_over_tcp() {
    let s = scratch("auth");
    let dir = &s.0;
    let mut port = free_port();
    let sock = dir.join("sock");
    let tokens = dir.join("tokens");
    // the TUI treats [hosts] entries on 127.x as this machine's local
    // socket, so its checks use the IPv6 loopback
    let cfg = |port: u16| {
        let (addr, addr6) = (format!("127.0.0.1:{port}"), format!("[::1]:{port}"));
        format!(
            "[api]\nlisten = [\"{addr}\", \"{addr6}\"]\nauth = \"required\"\ntokens = \"{}\"\n[hosts]\nbox = {{ addr = \"{addr}\", token = \"file:{}\" }}\nbare = \"{addr}\"\nbox6 = {{ addr = \"{addr6}\", token = \"file:{}\" }}\nbare6 = \"{addr6}\"\n",
            tokens.display(),
            dir.join("key").display(),
            dir.join("key").display()
        )
    };
    std::fs::write(dir.join("config.toml"), cfg(port)).unwrap();

    // token add prints the client's key line once; it goes into a 0600 key file
    let o = bedside(dir, &["token", "add", "laptop"]);
    assert!(o.status.success(), "{}", text(&o));
    let key_line = String::from_utf8(o.stdout.clone()).unwrap();
    assert!(key_line.starts_with("laptop ") && key_line.trim().len() == 7 + 64, "{key_line}");
    #[cfg(unix)]
    assert_eq!(std::fs::metadata(&tokens).unwrap().permissions().mode() & 0o777, 0o600);
    std::fs::write(dir.join("key"), &key_line).unwrap();
    chmod(&dir.join("key"), 0o600);
    let o = bedside(dir, &["token", "add", "phone"]);
    assert!(o.status.success());
    let wrong = String::from_utf8(o.stdout).unwrap();
    std::fs::write(dir.join("wrong"), wrong.replacen("phone", "laptop", 1)).unwrap();
    chmod(&dir.join("wrong"), 0o600);
    let o = bedside(dir, &["token", "list"]);
    let l = String::from_utf8_lossy(&o.stdout);
    assert!(l.contains("laptop") && l.contains("phone") && !l.contains(key_line.split(' ').nth(1).unwrap().trim()), "list shows no secrets: {l}");

    let _d = start_daemon_listening(dir, &sock, &mut port, cfg);
    let (addr, addr6) = (format!("127.0.0.1:{port}"), format!("[::1]:{port}"));
    // export and summary need two samples; the daemon takes one a second, later
    // on a busy machine, so wait until an export shows them rather than sleeping
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let o = bedside(dir, &["export", "--host", "box", "--metrics", "cpu,mem.used", "--csv", "--since", "5m"]);
        if o.status.success() && String::from_utf8_lossy(&o.stdout).lines().count() >= 3 {
            break;
        }
        assert!(Instant::now() < until, "no two samples after 30 s: {}", text(&o));
        std::thread::sleep(Duration::from_millis(250));
    }

    // requests before the hello (a client of protocol 3): an E frame
    // that says to upgrade, straight away, then EOF
    let mut c = TcpStream::connect(&addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c.write_all(&[frame(b'i', b""), frame(b's', b"")].concat()).unwrap();
    let t0 = Instant::now();
    let (ty, p) = read_frame(&mut c).unwrap();
    assert!(ty == b'E' && String::from_utf8_lossy(&p).contains("upgrade bedside on the client"), "{:?}", String::from_utf8_lossy(&p));
    assert_eq!(read_frame(&mut c), None, "closed after the error");
    assert!(t0.elapsed() < Duration::from_secs(3), "no hang");
    // after the hello, before the key exchange: AuthRequired
    let mut c = TcpStream::connect(&addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c.write_all(&[frame(b'a', &4u32.to_le_bytes()), frame(b'i', b"")].concat()).unwrap();
    let (ty, p) = read_frame(&mut c).unwrap();
    assert_eq!((ty, p.len(), &p[..5]), (b'A', 37, &[4, 0, 0, 0, 2][..]), "the challenge: version 4, a token required, a nonce");
    assert_eq!(read_frame(&mut c), Some((b'E', b"AuthRequired".to_vec())));
    assert_eq!(read_frame(&mut c), None, "closed after the error");

    let since = ["--since", "5m"];
    // export, summary and the TUI with the token
    let o = bedside(dir, &["export", "--host", "box", "--metrics", "cpu,mem.used", "--csv", since[0], since[1]]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(String::from_utf8_lossy(&o.stdout).lines().count() >= 3, "{}", text(&o));
    let o = bedside(dir, &["summary", "--host", "box", since[0], since[1]]);
    assert!(o.status.success(), "{}", text(&o));
    let v6 = TcpStream::connect(&addr6).is_ok();
    if v6 {
        let o = bedside(dir, &["--host", "box6", "--dump", "100x30"]);
        assert!(o.status.success(), "{}", text(&o));
        let scr = String::from_utf8_lossy(&o.stdout);
        assert!(!scr.contains("auth failed") && !scr.contains("cannot connect") && !scr.contains("loading"), "{scr}");
    } else {
        eprintln!("no IPv6 loopback: TUI checks skipped");
    }
    // --token for a bare address
    let keyspec = format!("file:{}", dir.join("key").display());
    let o = bedside(dir, &["export", "--host", &addr, "--token", &keyspec, "--metrics", "cpu", "--csv", since[0], since[1]]);
    assert!(o.status.success(), "{}", text(&o));

    // without a token, or with the wrong one: a clear auth failure
    let wrong = format!("file:{}", dir.join("wrong").display());
    for host in [vec!["--host", "bare"], vec!["--host", "box", "--token", &wrong]] {
        let mut a = vec!["export"];
        a.extend(&host);
        a.extend(["--metrics", "cpu", "--csv", since[0], since[1]]);
        let o = bedside(dir, &a);
        assert!(!o.status.success(), "{}", text(&o));
        assert!(String::from_utf8_lossy(&o.stderr).contains("auth failed"), "{}", text(&o));
        let mut a = vec!["summary"];
        a.extend(&host);
        a.extend(since);
        let o = bedside(dir, &a);
        assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("auth failed"), "{}", text(&o));
    }
    if v6 {
        let o = bedside(dir, &["--host", "bare6", "--dump", "100x30"]);
        let scr = String::from_utf8_lossy(&o.stdout);
        assert!(scr.contains("auth failed"), "{}", text(&o));
        // the fleet view: the host with a token is live, the bare one says auth failed
        let o = bedside(dir, &["--fleet", "--dump", "160x50"]);
        let scr = String::from_utf8_lossy(&o.stdout);
        assert!(scr.contains("auth failed"), "{}", text(&o));
        assert!(scr.contains("live"), "{}", text(&o));
    }

    // the Unix socket needs no token
    let o = bedside(dir, &["export", "--socket", sock.to_str().unwrap(), "--metrics", "cpu", "--csv", since[0], since[1]]);
    assert!(o.status.success(), "{}", text(&o));
    let o = bedside(dir, &["--socket", sock.to_str().unwrap(), "--dump", "100x30"]);
    assert!(o.status.success() && !String::from_utf8_lossy(&o.stdout).contains("auth failed"), "{}", text(&o));

    // revocation: the token stops working for new connections
    let o = bedside(dir, &["token", "revoke", "laptop"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = bedside(dir, &["export", "--host", "box", "--metrics", "cpu", "--csv", since[0], since[1]]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("auth failed"), "{}", text(&o));

    let log = std::fs::read_to_string(dir.join("daemon.log")).unwrap();
    assert!(log.contains("TCP API auth: required"), "{log}");
    assert!(log.contains("failed attempt"), "{log}");
    assert_eq!(log.matches("auth: laptop from 127.0.0.1").count(), 1, "{log}");
    assert!(!log.contains(key_line.split(' ').nth(1).unwrap().trim()), "no secret in the log");
}

/// `auth = "optional"` (served clients without a token) is gone: the
/// daemon refuses to start and names the valid values.
#[test]
fn auth_optional_is_a_config_error() {
    let s = scratch("authopt");
    let dir = &s.0;
    std::fs::write(
        dir.join("config.toml"),
        format!("[api]\nlisten = [\"127.0.0.1:{}\"]\nauth = \"optional\"\ntokens = \"{}\"\n", free_port(), dir.join("tokens").display()),
    )
    .unwrap();
    // every command reads the config: `token add` fails the same way
    let o = bedside(dir, &["token", "add", "laptop"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("\"required\" or \"off\""), "{}", text(&o));
    let o = Command::new(bin())
        .args(["daemon", "--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .args(["--socket", dir.join("sock").to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", text(&o));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("\"optional\"") && err.contains("\"required\" or \"off\""), "{}", text(&o));
}

#[test]
#[cfg(unix)]
fn a_tokens_file_others_can_read_stops_the_daemon() {
    let s = scratch("authperm");
    let dir = &s.0;
    let tokens = dir.join("tokens");
    std::fs::write(dir.join("config.toml"), format!("[api]\nlisten = [\"127.0.0.1:{}\"]\ntokens = \"{}\"\n", free_port(), tokens.display())).unwrap();
    assert!(bedside(dir, &["token", "add", "laptop"]).status.success());
    chmod(&tokens, 0o644);
    let o = Command::new(bin())
        .args(["daemon", "--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .args(["--socket", dir.join("sock").to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("readable by others"), "{}", text(&o));
    // and `token` refuses to touch it
    assert!(!bedside(dir, &["token", "list"]).status.success());
}

/// `bedside connect --stdio` carries frames both ways between a pipe and the
/// daemon's local socket, with no token: what a client runs over SSH.
#[cfg(unix)]
#[test]
fn connect_stdio_bridges_to_the_local_daemon() {
    let s = scratch("stdio");
    let dir = &s.0;
    let sock = dir.join("sock");
    std::fs::write(dir.join("config.toml"), "").unwrap();
    let _d = start_daemon(dir, &sock);
    wait_for("the daemon's socket", || std::os::unix::net::UnixStream::connect(&sock).is_ok(), 20);

    let mut child = Command::new(bin())
        .args(["connect", "--stdio", "--socket", sock.to_str().unwrap()])
        .args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to = child.stdin.take().unwrap();
    let mut from = child.stdout.take().unwrap();
    // the hello, then two pipelined requests: the answers come back, in order
    to.write_all(&frame(b'a', &4u32.to_le_bytes())).unwrap();
    to.write_all(&frame(b'i', &[])).unwrap();
    to.write_all(&frame(b'n', &[])).unwrap();
    let read = |from: &mut std::process::ChildStdout| {
        let mut h = [0u8; 4];
        from.read_exact(&mut h).unwrap();
        let mut b = vec![0u8; u32::from_le_bytes(h) as usize];
        from.read_exact(&mut b).unwrap();
        b
    };
    assert_eq!(read(&mut from), [b'A', 4, 0, 0, 0, 0], "the challenge: version 4, no token");
    let info = read(&mut from);
    assert_eq!(info[0], b'I', "{:?}", String::from_utf8_lossy(&info));
    let text = String::from_utf8_lossy(&info);
    assert!(text.contains("\nproto=4\n") && !text.contains("impl="), "{text}");
    // the plain version always; `build` only from a development build
    // (build.rs sets these for the tests too)
    assert!(text.contains(&format!("\nversion={}\n", env!("CARGO_PKG_VERSION"))), "{text}");
    if env!("BEDSIDE_DEV") == "1" {
        assert!(text.contains(&format!("\nbuild=dev {}\n", env!("BEDSIDE_BUILD_LABEL"))), "{text}");
    } else {
        assert!(!text.contains("\nbuild="), "{text}");
    }
    let sensors = read(&mut from);
    assert_ne!(sensors[0], b'E', "{:?}", String::from_utf8_lossy(&sensors));
    // the end of stdin ends the session
    drop(to);
    let st = child.wait().unwrap();
    assert!(st.success(), "{st:?}");
}

/// TCP with a token end to end: export, summary, the TUI and the fleet
/// view over encrypted sessions (IPv4 and IPv6), and a host whose
/// token the daemon does not ask for (auth off) is refused rather than
/// served in the clear.
#[cfg(feature = "net")]
#[test]
fn encrypted_sessions_over_tcp() {
    let s = scratch("enc");
    let dir = &s.0;
    let mut port = free_port();
    let sock = dir.join("sock");
    let tokens = dir.join("tokens");
    let key = dir.join("key");
    let cfg = |port: u16| {
        let (addr, addr6) = (format!("127.0.0.1:{port}"), format!("[::1]:{port}"));
        format!(
            "[api]\nlisten = [\"{addr}\", \"{addr6}\"]\nauth = \"required\"\ntokens = \"{}\"\n[hosts]\nenc = {{ addr = \"{addr}\", token = \"file:{k}\" }}\nenc6 = {{ addr = \"{addr6}\", token = \"file:{k}\" }}\n",
            tokens.display(),
            k = key.display()
        )
    };
    std::fs::write(dir.join("config.toml"), cfg(port)).unwrap();
    let o = bedside(dir, &["token", "add", "laptop"]);
    assert!(o.status.success(), "{}", text(&o));
    std::fs::write(&key, &o.stdout).unwrap();
    chmod(&key, 0o600);
    let _d = start_daemon_listening(dir, &sock, &mut port, cfg);
    let addr6 = format!("[::1]:{port}");
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let o = bedside(dir, &["export", "--host", "enc", "--metrics", "cpu,mem.used", "--csv", "--since", "5m"]);
        if o.status.success() && String::from_utf8_lossy(&o.stdout).lines().count() >= 3 {
            break;
        }
        assert!(Instant::now() < until, "no two samples after 30 s: {}", text(&o));
        std::thread::sleep(Duration::from_millis(250));
    }
    let o = bedside(dir, &["summary", "--host", "enc", "--since", "5m"]);
    assert!(o.status.success(), "{}", text(&o));
    if TcpStream::connect(&addr6).is_ok() {
        let o = bedside(dir, &["--host", "enc6", "--dump", "100x30"]);
        let scr = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && !scr.contains("auth failed") && !scr.contains("loading"), "{}", text(&o));
        let o = bedside(dir, &["--fleet", "--dump", "160x50"]);
        let scr = String::from_utf8_lossy(&o.stdout);
        assert!(scr.contains("live"), "{}", text(&o));
    }

    // a daemon with auth off: a host with a token is not served in the clear
    let s2 = scratch("encoff");
    let dir2 = &s2.0;
    let mut port2 = free_port();
    let sock2 = dir2.join("sock");
    let _d2 = start_daemon_listening(dir2, &sock2, &mut port2, |p| {
        format!("[api]\nlisten = [\"127.0.0.1:{p}\"]\nauth = \"off\"\n[hosts]\nbox = {{ addr = \"127.0.0.1:{p}\", token = \"file:{}\" }}\n", key.display())
    });
    let o = bedside(dir2, &["export", "--host", "box", "--metrics", "cpu", "--csv", "--since", "5m"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("not connecting in the clear"), "{}", text(&o));
}
