//! End-to-end CLI integration tests for `bedside report-issue`:
//! - Offline / no-daemon fallback (Markdown, `--json`, `--output`, `--logs`)
//! - Redaction defaults and `--no-redact` (always scrubbing tokens/secrets)
//! - Live daemon collection (`INFO`, series, sample snapshot, sensors)
//! - Remote `--host` diagnostics (reachable and unreachable)

use bedside_client::Client;
use bedside_proto::json::{self, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn scratch_dir(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("bedside-report-issue-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    Scratch(dir)
}

fn cmd_in(dir: &Path, sock: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .args(["--socket", sock.to_str().unwrap()])
        .env("HOME", dir.join("home"))
        .env("USERPROFILE", dir.join("home"))
        .env("LOCALAPPDATA", dir.join("localappdata"))
        .env("XDG_CONFIG_HOME", dir.join("xdg-config"))
        .env("XDG_DATA_HOME", dir.join("xdg-data"))
        .env("XDG_STATE_HOME", dir.join("xdg-state"))
        .env("USER", "zoe_tester")
        .env("LOGNAME", "zoe_tester")
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null());
    cmd
}

#[test]
fn offline_markdown_json_output_and_redaction() {
    let s = scratch_dir("offline");
    let dir = &s.0;
    let sock = dir.join("nonexistent.sock");

    // Write a config containing secrets, private IPs, hostnames, webhook URL, and custom paths.
    let cfg = r#"
interval = 2
data_dir = "/home/zoe_tester/custom-bedside-data"

[api]
listen = ["100.64.9.9:7777"]
tokens = "/home/zoe_tester/.config/bedside/secret-tokens.txt"
auth = "required"

[hosts]
secret-nas = { addr = "192.168.77.88:7777", token = "file:/home/zoe_tester/.config/bedside/nas-token.key" }

[plug]
kind = "shelly"
url = "http://admin:SuperPlugPass99@192.168.77.90/rpc/Switch.GetStatus?id=0"

[alerts]
command = "curl -H 'Authorization: Bearer xoxb-98765432109876' https://hooks.slack.com/services/T11/B22/SECRETWEBHOOK"
"#;
    std::fs::write(dir.join("config.toml"), cfg).unwrap();

    // Seed a platform-appropriate daemon log file with sensitive values.
    let log_path = if cfg!(target_os = "macos") {
        dir.join("home/Library/Logs/bedside.log")
    } else if cfg!(windows) {
        dir.join("localappdata/bedside/bedside.log")
    } else {
        dir.join("xdg-state/bedside/bedside.log")
    };
    std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    let mut log_body = String::new();
    for i in 1..=12 {
        log_body.push_str(&format!(
            "2026-12-13T12:00:{i:02}Z secret-nas bedside[555]: tick {i} peer=192.168.77.88 token=ghp_1234567890abcdef123456 repo=topsecret-repo\n"
        ));
    }
    std::fs::write(&log_path, log_body).unwrap();

    // 1. Default Markdown to stdout
    let out = cmd_in(dir, &sock, &["report-issue", "--logs", "4"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let md = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(md.contains("# bedside Diagnostic Report"), "{md}");
    assert!(md.contains("<details>"), "{md}");
    assert!(md.contains("https://github.com/theontho/bedside/issues/new"), "{md}");
    assert!(md.contains("local-fallback"), "{md}");
    assert!(err.contains("https://github.com/theontho/bedside/issues/new"), "{err}");

    for forbidden in [
        "zoe_tester", "custom-bedside-data", "100.64.9.9", "secret-tokens.txt", "secret-nas", "192.168.77.88", "nas-token.key", "SuperPlugPass99",
        "192.168.77.90", "xoxb-98765432109876", "SECRETWEBHOOK", "hooks.slack.com", "ghp_1234567890abcdef123456", "topsecret-repo",
    ] {
        assert!(!md.contains(forbidden), "default Markdown leaked {forbidden:?}:\n{md}");
    }

    // 2. JSON to --output PATH
    let out_file = dir.join("out/diag.json");
    let out_json = cmd_in(dir, &sock, &["report-issue", "--json", "--logs", "4", "--output", out_file.to_str().unwrap()]).output().unwrap();
    assert!(out_json.status.success(), "stderr: {}", String::from_utf8_lossy(&out_json.stderr));
    let stdout_summary = String::from_utf8_lossy(&out_json.stdout);
    assert!(stdout_summary.contains("Wrote diagnostic bundle to"), "{stdout_summary}");
    assert!(stdout_summary.contains("https://github.com/theontho/bedside/issues/new"), "{stdout_summary}");
    let json_text = std::fs::read_to_string(&out_file).unwrap();
    let v = json::parse(&json_text).expect("valid JSON");
    assert_eq!(v.get("redacted").and_then(Value::as_bool), Some(true));
    assert_eq!(v.get("daemon").unwrap().str_of("state"), "unreachable");
    assert_eq!(v.get("metrics").unwrap().str_of("source"), "local-fallback");
    assert!(!v.get("metrics").unwrap().get("series").unwrap().as_arr().unwrap().is_empty());
    for forbidden in ["zoe_tester", "secret-nas", "192.168.77.88", "SuperPlugPass99", "SECRETWEBHOOK", "ghp_1234567890abcdef123456"] {
        assert!(!json_text.contains(forbidden), "default JSON leaked {forbidden:?}");
    }

    // 3. --no-redact emits clear warning and still redacts secrets!
    let out_nr = cmd_in(dir, &sock, &["report-issue", "--json", "--no-redact", "--logs", "4"]).output().unwrap();
    assert!(out_nr.status.success(), "stderr: {}", String::from_utf8_lossy(&out_nr.stderr));
    let nr_json = String::from_utf8_lossy(&out_nr.stdout);
    let nr_err = String::from_utf8_lossy(&out_nr.stderr);
    assert!(nr_err.contains("WARNING: --no-redact"), "{nr_err}");
    let v_nr = json::parse(&nr_json).expect("valid JSON in --no-redact mode");
    assert_eq!(v_nr.get("redacted").and_then(Value::as_bool), Some(false));
    assert!(v_nr.str_of("warning").contains("--no-redact"));
    // IPs/hostnames allowed in --no-redact:
    assert!(nr_json.contains("192.168.77.88"), "{nr_json}");
    // Secrets MUST STILL be scrubbed:
    for secret in
        ["SuperPlugPass99", "xoxb-98765432109876", "SECRETWEBHOOK", "hooks.slack.com", "ghp_1234567890abcdef123456", "nas-token.key", "secret-tokens.txt"]
    {
        assert!(!nr_json.contains(secret), "--no-redact leaked secret {secret:?}");
    }

    // 4. --logs 0 disables log collection cleanly
    let out_nolog = cmd_in(dir, &sock, &["report-issue", "--json", "--logs", "0"]).output().unwrap();
    assert!(out_nolog.status.success());
    let v_nl = json::parse(&String::from_utf8_lossy(&out_nolog.stdout)).unwrap();
    assert_eq!(v_nl.get("logs").unwrap().num_of("requested_lines"), Some(0.0));
    assert!(v_nl.get("logs").unwrap().get("lines").unwrap().as_arr().unwrap().is_empty());
}

#[test]
fn live_daemon_and_remote_host_diagnostics() {
    let s = scratch_dir("live");
    let dir = &s.0;
    let sock = dir.join("bedside.sock");
    std::fs::write(dir.join("config.toml"), "interval = 1\njobs = false\nagents = false\n").unwrap();

    // Start a scratch daemon on our isolated socket.
    let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
    let child = cmd_in(dir, &sock, &["daemon", "--interval", "1"]).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap();
    let _daemon = Daemon(child);

    let sock_str = sock.to_str().unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    while Client::open(sock_str, None).is_err() {
        assert!(Instant::now() < until, "scratch daemon did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Give the daemon a brief moment to record at least one sample.
    std::thread::sleep(Duration::from_millis(200));

    // 1. Local report-issue talks to the live daemon.
    let out = cmd_in(dir, &sock, &["report-issue", "--json", "--logs", "0"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v = json::parse(&String::from_utf8_lossy(&out.stdout)).expect("valid JSON");
    assert_eq!(v.get("daemon").unwrap().str_of("state"), "running");
    assert_eq!(v.get("target").unwrap().get("remote").and_then(Value::as_bool), Some(false));
    assert_eq!(v.get("metrics").unwrap().str_of("source"), "daemon");
    assert!(!v.get("metrics").unwrap().get("series").unwrap().as_arr().unwrap().is_empty());
    assert!(v.get("hardware").unwrap().get("skipped_reason") == Some(&Value::Null));

    // 2. Remote --host against the scratch socket (works with or without `net` feature via unix:).
    #[cfg(unix)]
    {
        let remote_arg = format!("unix:{sock_str}");
        let out_remote = cmd_in(dir, &dir.join("other.sock"), &["report-issue", "--host", &remote_arg, "--json", "--logs", "0"]).output().unwrap();
        assert!(out_remote.status.success(), "stderr: {}", String::from_utf8_lossy(&out_remote.stderr));
        let vr = json::parse(&String::from_utf8_lossy(&out_remote.stdout)).expect("valid JSON");
        assert_eq!(vr.get("target").unwrap().get("remote").and_then(Value::as_bool), Some(true));
        assert_eq!(vr.get("daemon").unwrap().str_of("state"), "running");
        assert_eq!(vr.get("metrics").unwrap().str_of("source"), "remote-daemon");
        assert!(vr.get("hardware").unwrap().str_of("skipped_reason").contains("--host"));

        // 3. Unreachable --host produces a clean diagnostic bundle with `daemon_unreachable`.
        let bad_remote = format!("unix:{}", dir.join("missing-remote.sock").display());
        let out_bad = cmd_in(dir, &dir.join("other.sock"), &["report-issue", "--host", &bad_remote, "--json", "--logs", "0"]).output().unwrap();
        assert!(out_bad.status.success(), "stderr: {}", String::from_utf8_lossy(&out_bad.stderr));
        let vb = json::parse(&String::from_utf8_lossy(&out_bad.stdout)).expect("valid JSON");
        assert_eq!(vb.get("daemon").unwrap().str_of("state"), "unreachable");
        let findings = vb.get("findings").unwrap().as_arr().unwrap();
        assert!(findings.iter().any(|f| f.str_of("code") == "daemon_unreachable" && f.str_of("severity") == "error"), "{findings:?}");
    }
}
