//! End to end: who gets process command lines, the environment variables a
//! listening request names, and coding-agent details (`[api] proc_args`,
//! `proc_env`, `agent_details`), from scratch daemons (their own config,
//! data directory, socket, tokens and home directory: nothing of this
//! user's is read). By default ("auto") local clients and TCP clients that
//! authenticated with a token (an encrypted session) get them; auth =
//! "off" gets the safe view. And the version check against bedside 0.3.
//!
//! Needs the TCP API (the `net` feature).
#![cfg(feature = "net")]
use bedside_client::auth::TokenSpec;
use bedside_client::{Addr, AgentsRequest, Client, ConnError, EnvStatus, ListeningRequest, SortKey, proto};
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
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("OPENCODE_DB")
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
    setup_with(&dir, "jobs = false", api)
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

    /// What `via` gets: (command line, environment, agent details). The
    /// environment counts as given where Windows says it cannot read one
    /// (it would have been sent).
    fn sees(&self, via: Via) -> (bool, bool, Option<bool>) {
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
        // `details` in the answer to `g` (no sessions in this home)
        let agents = cfg!(feature = "agents").then(|| {
            let g = c.agents(&AgentsRequest::new()).unwrap_or_else(|e| panic!("{via:?}: agents: {e:?}\n{}", log()));
            g.details
        });
        (args, env, agents)
    }

    fn expect(&self, via: Via, want: bool) {
        let (args, env, agents) = self.sees(via);
        assert_eq!((args, env, agents.unwrap_or(want)), (want, want, want), "{via:?}: (args, env, agent details)");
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
    let s = setup("offall", "auth = \"off\"\nproc_args = \"all\"\nproc_env = \"all\"\nagent_details = \"all\"");
    let (args, env, agents) = s.sees(Via::Open);
    assert_eq!((args, env, agents.unwrap_or(true)), (true, false, true), "all: command lines and agent details, never environments");
}

/// The explicit settings keep their meaning: "local" withholds from a
/// client with a token, "none" withholds from local clients as well.
#[test]
fn explicit_settings() {
    let s = setup("local", "auth = \"required\"\nproc_args = \"local\"\nproc_env = \"local\"\nagent_details = \"local\"");
    s.expect(Via::Socket, true);
    s.expect(Via::Token, false);
    let s = setup("none", "auth = \"required\"\nproc_args = \"none\"\nproc_env = \"none\"\nagent_details = \"none\"");
    s.expect(Via::Socket, false);
    // each on its own: command lines yes, environments no, agent details
    // by the default
    let s = setup("mixed", "auth = \"required\"\nproc_args = \"all\"\nproc_env = \"none\"");
    let (args, env, agents) = s.sees(Via::Token);
    assert_eq!((args, env, agents.unwrap_or(true)), (true, false, true));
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
/// which to upgrade. Needs a 0.3.0 binary in BEDSIDE_OLD_BIN (skipped
/// without one).
#[test]
fn protocol_3_peers_are_told_to_upgrade() {
    let Some(old) = std::env::var_os("BEDSIDE_OLD_BIN") else {
        eprintln!("BEDSIDE_OLD_BIN not set: skipped");
        return;
    };
    let old = old.to_str().unwrap().to_string();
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

/// A daemon that tracks jobs from a scratch agent-coord directory, with
/// finished jobs in its files whose labels, units, agents and repositories
/// are secrets, and a `jobs.done` alert rule.
#[cfg(feature = "jobs")]
fn setup_jobs(tag: &str, api: &str) -> Setup {
    let dir = std::env::temp_dir().join(format!("bedside-disclose-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::create_dir_all(dir.join("ac")).unwrap();
    std::fs::write(dir.join("ac/state.json"), "{\"leases\": []}").unwrap();
    std::fs::create_dir_all(dir.join("data/jobs")).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let summary = |lease: &str, unit: &str, end: i64| {
        format!(
            "{{\"v\":1,\"lease\":\"{lease}\",\"unit\":\"{unit}\",\"label\":\"secret-label {lease}\",\"as\":\"secret-agent\",\"repo\":\"/home/me/secret-repo\",\"locks\":\"\",\"start\":{},\"wall\":600,\"res_cores\":4.00,\"res_mem\":8000000000,\"cpu_user_s\":812.4,\"cpu_sys_s\":61.2,\"cpu_seen_s\":870.1,\"cores_avg\":2.71,\"cores_p95\":3.90,\"cores_max\":4.00,\"mem_peak\":3221225472,\"mem_avg\":1610612736,\"io_r\":0,\"io_w\":0,\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null,\"e_cpu_wh\":3.200,\"e_gpu_wh\":0.000,\"e_wh\":3.900,\"end\":{end}}}\n",
            end - 600
        )
    };
    // a month file per end (the two may fall in different months)
    for (lease, unit, end) in [("L1", "secret-unit.service", now - 300), ("L2", "agent-coord-L2-4242.scope", now - 200)] {
        let t = time_month(end);
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("data/jobs").join(format!("{t}.jsonl"))).unwrap();
        std::io::Write::write_all(&mut f, summary(lease, unit, end).as_bytes()).unwrap();
    }
    let ac = dir.join("ac").display().to_string().replace('\\', "/");
    // an empty cgroup tree: on Linux the real one holds this user's own
    // agent-coord scopes
    std::fs::create_dir_all(dir.join("cg")).unwrap();
    let cg = dir.join("cg").display().to_string().replace('\\', "/");
    setup_with(
        &dir,
        &format!("jobs = true\nagent_coord_dir = \"{ac}\"\ncgroup_root = \"{cg}\""),
        &format!("{api}\n[alerts]\n# never a real desktop notification from a test\ndesktop = false\n[alerts.rules]\ndone = \"jobs.done\"\n"),
    )
}

/// "YYYY-MM" of the Unix time `t` (UTC), as the month files are named.
#[cfg(feature = "jobs")]
fn time_month(t: i64) -> String {
    // days to civil (Howard Hinnant's algorithm)
    let z = t.div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}")
}

/// (lease, unit, label) of each job object in a `j` answer.
#[cfg(feature = "jobs")]
fn job_names(text: &str) -> Vec<(String, String, String)> {
    let field = |s: &str, k: &str| -> Option<String> {
        let pat = format!("\"{k}\":\"");
        let at = s.find(&pat)? + pat.len();
        Some(s[at..].split('"').next()?.to_string())
    };
    text.split("{\"v\":1,")
        .skip(1)
        .map(|o| (field(o, "lease").unwrap_or_default(), field(o, "unit").unwrap_or_default(), field(o, "label").unwrap_or_default()))
        .collect()
}

/// Generic job labels in the safe view (`agent_details` withheld): "job
/// N" for each job, the same for the same lease in `j` (both forms), the
/// events and the `jobs.done` alert; nothing of the label, unit name,
/// agent or repository; the numbers as they are. The local socket (and,
/// with "auto", a token's session) gets the real ones. Three sessions:
/// local, TCP with a token (agent_details = "local"), TCP with auth off.
#[cfg(feature = "jobs")]
#[test]
fn the_safe_view_names_jobs_generically() {
    let secrets = ["secret-label", "secret-unit", "secret-agent", "secret-repo", "secret-live"];
    let jobs_of = |c: &mut Client, flags: u8| {
        let mut b = Vec::new();
        proto::jobs_frame(&mut b, 1, flags);
        String::from_utf8(c.request(&b, proto::resp::JOBS).unwrap()).unwrap()
    };
    for (tag, api, safe_via) in [("jtok", "auth = \"required\"\nagent_details = \"local\"", Via::Token), ("joff", "auth = \"off\"", Via::Open)] {
        let s = setup_jobs(tag, api);
        let mut full = s.client(Via::Socket);
        let mut safe = s.client(safe_via);
        let open = jobs_of(&mut full, 0);
        for k in ["secret-label L1", "secret-unit.service", "secret-agent", "secret-repo"] {
            assert!(open.contains(k), "{tag}: the local socket gets {k}: {open}");
        }
        let a = jobs_of(&mut safe, 0);
        let b = jobs_of(&mut safe, 0);
        for x in [&a, &b] {
            for k in secrets {
                assert!(!x.contains(k), "{tag}: {k} withheld: {x}");
            }
            assert!(x.contains("\"cpu_user_s\":812.4") && x.contains("\"e_wh\":3.900") && x.contains("\"mem_peak\":3221225472"), "{tag}: numbers stay: {x}");
        }
        let names = job_names(&a);
        assert_eq!(names, job_names(&b), "{tag}: the same names in every answer");
        assert_eq!(names.len(), 2, "{a}");
        let (l1, l2) = (&names[0], &names[1]);
        assert_eq!(
            (l1.0.as_str(), l1.1.as_str(), l2.0.as_str(), l2.1.as_str()),
            ("L1", "", "L2", "agent-coord-L2-4242.scope"),
            "{tag}: a service's name withheld, a scope's kept"
        );
        for n in [&l1.2, &l2.2] {
            assert!(n.strip_prefix("job ").is_some_and(|d| d.parse::<u32>().is_ok_and(|d| d > 0)), "{tag}: {n}");
        }
        assert_ne!(l1.2, l2.2);
        // the groups: one, of every finished job
        let g = jobs_of(&mut safe, proto::JOBS_GROUPS);
        assert!(g.contains("\"groups\":[{\"label\":\"all jobs\",\"jobs\":2,") && !g.contains("secret"), "{tag}: {g}");
        let g = jobs_of(&mut full, proto::JOBS_GROUPS);
        assert!(g.contains("\"label\":\"secret-label L1\""), "{tag}: {g}");
        // a live job (macOS follows a lease's process tree; Linux needs a
        // cgroup): its events, its end, its alert
        #[cfg(target_os = "macos")]
        {
            let mut events_full = s.client(Via::Socket).subscribe_events().unwrap();
            let mut events_safe = s.client(safe_via).subscribe_events().unwrap();
            let mut child = Command::new("sleep").arg("600").spawn().unwrap();
            std::fs::write(
                s.dir.join("ac/state.json"),
                format!("{{\"leases\": [{{\"id\": \"L3\", \"pid\": {}, \"label\": \"secret-live\", \"agent\": \"secret-agent\", \"repo\": \"secret-repo\", \"cores\": 2}}]}}", child.id()),
            )
            .unwrap();
            let next_job = |sub: &mut bedside_client::Subscription, ended: bool| loop {
                let e = sub.next_event(Some(Duration::from_secs(30))).expect("a job event");
                match e.kind {
                    proto::events::EventKind::JobStarted(j) if !ended => return j,
                    proto::events::EventKind::JobEnded(j) if ended => return j,
                    _ => {}
                }
            };
            let started = (next_job(&mut events_full, false), next_job(&mut events_safe, false));
            assert_eq!((started.0.label.as_str(), started.0.agent.as_deref()), ("secret-live", Some("secret-agent")), "{tag}");
            assert_eq!((started.1.lease.as_deref(), started.1.agent.as_deref(), started.1.repo.as_deref()), (Some("L3"), None, None), "{tag}");
            let n3 = started.1.label.clone();
            assert!(n3.starts_with("job ") && n3 != l1.2 && n3 != l2.2, "{tag}: {n3}");
            // the live job in `j`: the same name
            let live = jobs_of(&mut safe, 0);
            assert!(job_names(&live).iter().any(|(l, _, n)| l == "L3" && *n == n3), "{tag}: {live}");
            child.kill().unwrap();
            child.wait().unwrap();
            let ended = next_job(&mut events_safe, true);
            assert_eq!((ended.lease.as_deref(), ended.label.as_str()), (Some("L3"), n3.as_str()), "{tag}: the same name at the end");
            // its summary is written once the tracker lets it go (about
            // 10 s after its process ended)
            let wait = Instant::now() + Duration::from_secs(30);
            let done = loop {
                let done = jobs_of(&mut safe, 0);
                if done.contains("\"done\":[") && done.split("\"done\":[").nth(1).is_some_and(|d| d.contains("\"lease\":\"L3\"")) || Instant::now() > wait {
                    break done;
                }
                std::thread::sleep(Duration::from_millis(200));
            };
            assert!(job_names(&done).iter().any(|(l, _, n)| l == "L3" && *n == n3) && !done.contains("secret"), "{tag}: {done}");
            if cfg!(feature = "alerts") {
                let wait = Instant::now() + Duration::from_secs(10);
                let msg = loop {
                    let al = safe.alerts().unwrap();
                    if let Some(a) = al.list.iter().find(|a| a.subject == "jobs.L3") {
                        break a.msg.clone();
                    }
                    assert!(Instant::now() < wait, "{tag}: no jobs.done alert: {:?}", al.list);
                    std::thread::sleep(Duration::from_millis(200));
                };
                assert!(msg.starts_with(&format!("{n3} finished after ")) && msg.ends_with(" (L3)") && !msg.contains("secret"), "{tag}: {msg}");
                let open = full
                    .alerts()
                    .unwrap_or_else(|e| panic!("{tag}: full alerts: {e:?}\n{}", std::fs::read_to_string(s.dir.join("daemon.log")).unwrap_or_default()));
                assert!(open.list.iter().any(|a| a.subject == "jobs.L3" && a.msg.contains("secret-live")), "{tag}: {:?}", open.list);
            }
        }
    }
}
