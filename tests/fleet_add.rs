//! End-to-end integration tests for `bedside fleet add`:
//! - Fake Protocol 4 (and mismatched Protocol 3) daemon over local Unix socket
//! - Live SSH `connect --stdio` verification via a test `ssh` shim
//! - Encrypted TCP + token (`--token-file`, `--token file:...`, `--token env:...`,
//!   inline `--token "NAME SECRET"`), permission checks, `--no-auth`, `--dry-run`,
//!   `--force`, `--collector`, and atomic comment-preserving config writes.

#[cfg(unix)]
use bedside_proto::{auth as proto_auth, req, resp};
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
#[cfg(feature = "net")]
use std::process::Child;
use std::process::{Command, Output, Stdio};
#[cfg(feature = "net")]
use std::time::{Duration, Instant};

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
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("bedside-fleet-add-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    Scratch(dir)
}

fn bedside_cmd(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .env("HOME", dir.join("home"))
        .env("USERPROFILE", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null());
    cmd
}

fn text(o: &Output) -> String {
    format!("rc={:?}\nstdout:\n{}\nstderr:\n{}", o.status.code(), String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[cfg(unix)]
fn read_frame(s: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut h = [0u8; 4];
    s.read_exact(&mut h).ok()?;
    let n = u32::from_le_bytes(h) as usize;
    if n == 0 {
        return None;
    }
    let mut b = vec![0u8; n];
    s.read_exact(&mut b).ok()?;
    Some((b[0], b[1..].to_vec()))
}

#[cfg(unix)]
fn write_frame(s: &mut impl Write, ty: u8, payload: &[u8]) {
    let mut f = Vec::new();
    let at = bedside_proto::begin(&mut f, ty);
    f.extend_from_slice(payload);
    bedside_proto::end(&mut f, at);
    let _ = s.write_all(&f);
}

/// Spawn a minimal fake Protocol 4 (or wrong-version) daemon on a Unix socket.
#[cfg(unix)]
fn spawn_fake_unix_daemon(sock: &Path, info_payload: &'static str, proto_version: u32, max_conns: usize) -> std::thread::JoinHandle<()> {
    let _ = std::fs::remove_file(sock);
    let listener = std::os::unix::net::UnixListener::bind(sock).unwrap();
    std::thread::spawn(move || {
        for _ in 0..max_conns {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let Some((ty, _)) = read_frame(&mut stream) else { continue };
            if ty != proto_auth::req::HELLO {
                continue;
            }
            if proto_version != bedside_proto::VERSION {
                // Send a protocol-mismatch challenge (a v3 challenge is 1 byte: mode=0).
                write_frame(&mut stream, proto_auth::resp::CHALLENGE, &[0]);
                continue;
            }
            let mut ch = Vec::new();
            proto_auth::challenge_frame(&mut ch, proto_auth::Mode::Off, None);
            let _ = stream.write_all(&ch);
            while let Some((ty, _)) = read_frame(&mut stream) {
                if ty == req::INFO {
                    write_frame(&mut stream, resp::INFO, info_payload.as_bytes());
                }
            }
        }
    })
}

#[cfg(unix)]
#[test]
fn fake_unix_daemon_protocol4_and_protocol3_rejection() {
    let s = scratch("unix-proto");
    let dir = &s.0;
    let initial = "# custom header\ninterval = 2   # keep comment\n\n[budget]\ntotal = \"1G\"\n";
    std::fs::write(dir.join("config.toml"), initial).unwrap();

    // 1. Protocol 4 fake daemon succeeds and writes [hosts] while preserving comments.
    let sock4 = dir.join("fake4.sock");
    let h4 = spawn_fake_unix_daemon(&sock4, "host=edge-pi\nos=linux\ncores=4\nversion=0.4.0\nproto=4\n", 4, 1);
    let addr4 = format!("unix:{}", sock4.display());
    let o = bedside_cmd(dir, &["fleet", "add", "--name", "edge", "--addr", &addr4, "--yes"]).output().unwrap();
    h4.join().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("edge-pi") && out.contains("linux") && out.contains("4 cores") && out.contains("proto 4"), "{out}");

    let cfg_text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(cfg_text.contains("# custom header"), "{cfg_text}");
    assert!(cfg_text.contains("interval = 2   # keep comment"), "{cfg_text}");
    assert!(cfg_text.contains("[budget]\ntotal = \"1G\""), "{cfg_text}");
    assert!(cfg_text.contains(&format!("edge = \"{addr4}\"")), "{cfg_text}");

    // 2. Protocol 3 daemon is rejected and config.toml is untouched.
    let sock3 = dir.join("fake3.sock");
    let h3 = spawn_fake_unix_daemon(&sock3, "host=old\nproto=3\n", 3, 1);
    let addr3 = format!("unix:{}", sock3.display());
    let o3 = bedside_cmd(dir, &["fleet", "add", "--name", "oldbox", "--addr", &addr3, "--yes"]).output().unwrap();
    h3.join().unwrap();
    assert!(!o3.status.success(), "protocol 3 daemon should fail: {}", text(&o3));
    assert_eq!(std::fs::read_to_string(dir.join("config.toml")).unwrap(), cfg_text);
}

#[cfg(unix)]
#[test]
fn ssh_transport_end_to_end_via_stdio_bridge() {
    let s = scratch("ssh-e2e");
    let dir = &s.0;
    let sock = dir.join("remote.sock");
    let handle = spawn_fake_unix_daemon(&sock, "host=pi-lab\nos=linux\ncores=8\nversion=0.4.0\nproto=4\n", 4, 2);

    // Build a tiny `ssh` shim that bridges stdio to our fake daemon via `bedside connect --stdio`.
    let fake_bin = dir.join("fake-bin");
    std::fs::create_dir_all(&fake_bin).unwrap();
    let ssh_shim = fake_bin.join("ssh");
    let script = format!("#!/bin/sh\nexec \"{}\" connect --stdio --socket \"{}\"\n", bin(), sock.display());
    std::fs::write(&ssh_shim, script).unwrap();
    std::fs::set_permissions(&ssh_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap_or_default());

    // 1. `--ssh ssh://alice@pi.lan` with `--collector`
    let o = bedside_cmd(dir, &["fleet", "add", "--name", "pi", "--ssh", "ssh://alice@pi.lan", "--collector", "--yes"]).env("PATH", &path_env).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("pi-lab") && out.contains("SSH (connect --stdio)"), "{out}");

    // 2. `--addr ssh:pi2.lan` (auto-detected as SSH, inferred name from Info `pi-lab` when omitted)
    let o2 = bedside_cmd(dir, &["fleet", "add", "--addr", "ssh:pi2.lan", "--yes"]).env("PATH", &path_env).output().unwrap();
    handle.join().unwrap();
    assert!(o2.status.success(), "{}", text(&o2));

    let cfg_text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(cfg_text.contains("[collector.host.pi]"), "{cfg_text}");
    assert!(cfg_text.contains("ssh = \"alice@pi.lan\""), "{cfg_text}");
    assert!(cfg_text.contains("[collector.host.pi-lab]"), "{cfg_text}");
    assert!(cfg_text.contains("ssh = \"pi2.lan\""), "{cfg_text}");
}

#[test]
fn invalid_flag_combinations_and_inputs_rejected() {
    let s = scratch("invalid");
    let dir = &s.0;
    let cases: &[&[&str]] = &[
        &["fleet"],
        &["fleet", "unknown"],
        &["fleet", "add", "a", "--name", "b", "--ssh", "pi"],
        &["fleet", "add", "--addr", "nas:7777", "--ssh", "nas"],
        &["fleet", "add", "--ssh", "nas", "--no-auth"],
        &["fleet", "add", "--ssh", "nas", "--token", "env:X"],
        &["fleet", "add", "--addr", "nas:7777", "--ssh-shell", "posix", "--no-auth"],
        &["fleet", "add", "--name", ".bad", "--ssh", "nas"],
        &["fleet", "add", "--name", "bad/name", "--ssh", "nas"],
        &["fleet", "add", "--addr", "nas:abc", "--no-auth"],
        &["fleet", "add", "--ssh", "nas", "--ssh-shell", "fish"],
        &["fleet", "add", "--yes"],
    ];
    for args in cases {
        let o = bedside_cmd(dir, args).output().unwrap();
        assert!(!o.status.success(), "expected failure for {args:?}: {}", text(&o));
    }
    assert!(!dir.join("config.toml").exists());
}

#[cfg(feature = "net")]
struct Daemon(Child);

#[cfg(feature = "net")]
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(feature = "net")]
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[cfg(feature = "net")]
fn start_tcp_daemon(dir: &Path, auth_mode: &str, tokens_path: Option<&Path>) -> (Daemon, u16) {
    let sock = dir.join("daemon.sock");
    let mut port = free_port();
    for _ in 0..10 {
        let mut cfg = format!("interval = 1\n[api]\nlisten = [\"127.0.0.1:{port}\"]\nauth = \"{auth_mode}\"\n");
        if let Some(tp) = tokens_path {
            cfg.push_str(&format!("tokens = \"{}\"\n", tp.to_string_lossy().replace('\\', "\\\\")));
        }
        std::fs::write(dir.join("daemon.toml"), &cfg).unwrap();
        let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
        let child = Command::new(bin())
            .args(["daemon", "--interval", "1"])
            .args(["--config", dir.join("daemon.toml").to_str().unwrap(), "--data", dir.join("daemon-data").to_str().unwrap()])
            .args(["--socket", sock.to_str().unwrap()])
            .env("HOME", dir.join("home"))
            .env("USERPROFILE", dir.join("home"))
            .env("XDG_CONFIG_HOME", dir.join("xdg"))
            .env_remove("XDG_RUNTIME_DIR")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let d = Daemon(child);
        let until = Instant::now() + Duration::from_secs(15);
        while bedside_client::Client::open(sock.to_str().unwrap(), None).is_err() {
            assert!(Instant::now() < until, "daemon did not start: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
            std::thread::sleep(Duration::from_millis(50));
        }
        if !std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default().contains(&format!("cannot listen on 127.0.0.1:{port}")) {
            return (d, port);
        }
        drop(d);
        port = free_port();
    }
    panic!("could not bind test TCP daemon");
}

#[cfg(feature = "net")]
#[test]
fn encrypted_tcp_token_flows_and_unauthenticated_rejection() {
    let s = scratch("tcp-auth");
    let dir = &s.0;
    let tokens_path = dir.join("daemon-tokens");

    // Generate a real client token via `bedside token add`.
    std::fs::write(dir.join("token-gen.toml"), format!("[api]\ntokens = \"{}\"\n", tokens_path.to_string_lossy().replace('\\', "\\\\"))).unwrap();
    let tok_out = Command::new(bin())
        .args(["token", "add", "laptop", "--config", dir.join("token-gen.toml").to_str().unwrap(), "--data", dir.join("daemon-data").to_str().unwrap()])
        .env("HOME", dir.join("home"))
        .env("USERPROFILE", dir.join("home"))
        .output()
        .unwrap();
    assert!(tok_out.status.success(), "{}", text(&tok_out));
    let key_line = String::from_utf8(tok_out.stdout).unwrap().trim().to_string();
    let (_d, port) = start_tcp_daemon(dir, "required", Some(&tokens_path));
    let addr = format!("127.0.0.1:{port}");

    // Save token file with 0644 first to verify permission rejection on Unix.
    let key_file = dir.join("nas.key");
    std::fs::write(&key_file, format!("# copied from bedside token add\n{key_line} added=2026-12-13\n")).unwrap();
    #[cfg(unix)]
    {
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let bad_perm =
            bedside_cmd(dir, &["fleet", "add", "--name", "nas", "--addr", &addr, "--token-file", key_file.to_str().unwrap(), "--yes"]).output().unwrap();
        assert!(!bad_perm.status.success(), "world-readable key should be rejected: {}", text(&bad_perm));
        assert!(String::from_utf8_lossy(&bad_perm.stderr).contains("chmod 600"), "{}", text(&bad_perm));
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // 1. `--no-auth` against an auth-required daemon fails cleanly without touching config.
    let no_auth = bedside_cmd(dir, &["fleet", "add", "--name", "nas", "--addr", &addr, "--no-auth", "--yes"]).output().unwrap();
    assert!(!no_auth.status.success(), "{}", text(&no_auth));
    assert!(String::from_utf8_lossy(&no_auth.stderr).contains("requires a token"), "{}", text(&no_auth));
    assert!(!dir.join("config.toml").exists());

    // 2. `--dry-run` with `--token-file` verifies live Noise handshake without writing.
    let dry = bedside_cmd(dir, &["fleet", "add", "--name", "nas", "--addr", &addr, "--token-file", key_file.to_str().unwrap(), "--dry-run", "--yes"])
        .output()
        .unwrap();
    assert!(dry.status.success(), "{}", text(&dry));
    assert!(String::from_utf8_lossy(&dry.stdout).contains("dry run: nothing written"), "{}", text(&dry));
    assert!(!dir.join("config.toml").exists());

    // 4. Real run with `--token-file` succeeds and writes `[hosts]` + `[collector]`.
    let ok_file = bedside_cmd(dir, &["fleet", "add", "--name", "nas", "--addr", &addr, "--token-file", key_file.to_str().unwrap(), "--collector", "--yes"])
        .output()
        .unwrap();
    assert!(ok_file.status.success(), "{}", text(&ok_file));
    let out = String::from_utf8_lossy(&ok_file.stdout);
    assert!(out.contains("encrypted TCP (token 'laptop')") && out.contains("proto 4"), "{out}");

    // Duplicate without `--force` fails.
    let dup = bedside_cmd(dir, &["fleet", "add", "--name", "nas", "--addr", &addr, "--token-file", key_file.to_str().unwrap(), "--yes"]).output().unwrap();
    assert!(!dup.status.success(), "duplicate should fail: {}", text(&dup));

    // 5. Inline `--token "NAME SECRET"` writes a private mode-0600 key file under keys/inline-box.
    let ok_inline = bedside_cmd(dir, &["fleet", "add", "--name", "inline-box", "--addr", &addr, "--token", &key_line, "--yes"]).output().unwrap();
    assert!(ok_inline.status.success(), "{}", text(&ok_inline));
    let saved_key = dir.join("keys").join("inline-box");
    assert!(saved_key.exists());
    #[cfg(unix)]
    assert_eq!(std::fs::metadata(&saved_key).unwrap().permissions().mode() & 0o777, 0o600);
    // The secret must never be echoed to stdout/stderr.
    let secret_hex = key_line.split_whitespace().nth(1).unwrap();
    assert!(!String::from_utf8_lossy(&ok_inline.stdout).contains(secret_hex));
    assert!(!String::from_utf8_lossy(&ok_inline.stderr).contains(secret_hex));

    // 6. `--token env:VAR` succeeds and writes `env:VAR`.
    let ok_env = bedside_cmd(dir, &["fleet", "add", "--name", "env-box", "--addr", &addr, "--token", "env:BEDSIDE_FLEET_TEST_KEY", "--yes"])
        .env("BEDSIDE_FLEET_TEST_KEY", &key_line)
        .output()
        .unwrap();
    assert!(ok_env.status.success(), "{}", text(&ok_env));
    let cfg_text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(cfg_text.contains("token = \"env:BEDSIDE_FLEET_TEST_KEY\""), "{cfg_text}");

    // 7. End-to-end check: `bedside ports --host inline-box --json` connects cleanly using the generated config!
    let ports = bedside_cmd(dir, &["ports", "--host", "inline-box", "--json"]).output().unwrap();
    assert!(ports.status.success(), "generated config failed with bedside ports: {}", text(&ports));
    assert!(String::from_utf8_lossy(&ports.stdout).trim_start().starts_with('{'), "{}", text(&ports));

    // 8. Wrong secret is rejected without modifying config.toml (run last so the daemon's
    // per-IP failed-auth cooldown does not throttle the subsequent test cases).
    let cfg_before = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    let wrong_tok = format!("laptop {}", "00".repeat(32));
    let wrong = bedside_cmd(dir, &["fleet", "add", "--name", "bad-secret", "--addr", &addr, "--token", &wrong_tok, "--yes"]).output().unwrap();
    assert!(!wrong.status.success(), "{}", text(&wrong));
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("rejected"), "{}", text(&wrong));
    assert_eq!(std::fs::read_to_string(dir.join("config.toml")).unwrap(), cfg_before);
}

#[cfg(feature = "net")]
#[test]
fn unauthenticated_tcp_requires_explicit_no_auth_and_rejects_tokens() {
    let s = scratch("tcp-noauth");
    let dir = &s.0;
    let (_d, port) = start_tcp_daemon(dir, "off", None);
    let addr = format!("127.0.0.1:{port}");

    // 1. Omitting auth flags fails (never silently chooses plaintext).
    let missing = bedside_cmd(dir, &["fleet", "add", "--name", "lan", "--addr", &addr, "--yes"]).output().unwrap();
    assert!(!missing.status.success(), "{}", text(&missing));

    // 2. Passing a token to an `auth = "off"` daemon fails (refuses plaintext downgrade).
    let fake_tok = format!("laptop {}", "ab".repeat(32));
    let downgrade = bedside_cmd(dir, &["fleet", "add", "--name", "lan", "--addr", &addr, "--token", &fake_tok, "--yes"]).output().unwrap();
    assert!(!downgrade.status.success(), "{}", text(&downgrade));
    assert!(String::from_utf8_lossy(&downgrade.stderr).contains("auth = \"off\""), "{}", text(&downgrade));

    // 3. Explicit `--no-auth` succeeds and writes simple string entry.
    let ok = bedside_cmd(dir, &["fleet", "add", "--name", "lan", "--addr", &addr, "--no-auth", "--yes"]).output().unwrap();
    assert!(ok.status.success(), "{}", text(&ok));
    let cfg_text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(cfg_text.contains(&format!("lan = \"{addr}\"")), "{cfg_text}");
}
