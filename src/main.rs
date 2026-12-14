//! bedside: compact system stats daemon, columnar store and TUI.
//!
//! Optional parts are Cargo features (all on by default; docs/FEATURES.md):
//! `agents`, `jobs`, `tui`, `net`, `storage`, `alerts` and `collector`. A
//! build without some of them keeps shared code it no longer calls, which
//! is not worth a warning.
#![cfg_attr(
    not(all(feature = "agents", feature = "jobs", feature = "tui", feature = "net", feature = "storage", feature = "alerts", feature = "collector")),
    allow(dead_code, unused_imports)
)]
// fuzz/ builds this source as a library for its targets (`--cfg fuzzing`),
// which reach only the `fuzzing` module's entry points
#![cfg_attr(fuzzing, allow(dead_code, unused_imports))]
#[cfg(feature = "agents")]
mod agents;
mod agentzone;
#[cfg(feature = "alerts")]
mod alerts;
mod appenergy;
mod auth;
mod budget;
#[cfg(test)]
mod buildinfo;
mod changes;
mod codec;
mod collect;
#[cfg(feature = "collector")]
mod collector;
mod config;
mod daemon;
#[cfg(feature = "storage")]
mod db;
mod diag;
mod discovery;
mod energy;
mod features;
/// The fuzz targets' entry points (fuzz/, docs/FUZZING.md).
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
#[cfg(feature = "jobs")]
mod jobgpu;
// the job tracker measures on Linux (cgroup v2) and macOS (process trees); elsewhere it is compiled for tests
#[cfg(feature = "jobs")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod jobs;
mod json;
mod links;
mod listening;
#[cfg(not(feature = "storage"))]
mod live;
mod machineid;
mod macos_helper;
mod plug;
mod procgpu;
mod procs;
mod proto;
mod report;
mod rusage;
mod sensors;
mod series;
mod service;
mod show;
mod status;
mod storageplan;
mod store;
mod sys;
mod textfmt;
mod timeutil;
mod toml;
#[cfg(feature = "tui")]
mod tui;
mod tz;
#[cfg(windows)]
mod win;
mod zonelog;

use std::process::exit;

const USAGE: &str = "bedside: compact system stats daemon and TUI

usage: bedside [--host NAME|ADDR] [--token file:PATH|env:VAR]   TUI (default); --token: for --host
              [--fleet]                                every host at once (f toggles it)
              [--discover]                             the fleet view also shows daemons found on
                                                       the local network ([discovery] browse)
              [--privacy 1|2]                          for screenshots: 1 hides host names, IPs,
                                                       jobs, repos and sessions (job 3), 2 also
                                                       CPU/GPU, disk, NIC and program names (p)
              [--no-mouse]                             no clicks/wheel; the terminal keeps its
                                                       own selection (config: mouse = false)
              [--interval SECONDS]                     sampling period when no daemon runs
              [--dump WxH | --dump-ansi WxH]           one frame as text (with colours), then exit;
              [--zoom N] [--jobs | --agents | --ports] with the zoom level (0 live .. 6 1y), the
              [--keys STR] [--scroll ROWS]             jobs, agents or ports view, keys pressed
                                                       first and the page scrolled
              [--tz local|host|UTC|ZONE]               the zone of days and times (config: tz)
       bedside --version | --help
       bedside daemon [--interval SECONDS]                collector + read-only API
              [--log FILE] [--windows-service]         messages to FILE; SCM mode on Windows
       bedside status                                     daemon and storage status
       bedside reload                                     the daemon re-reads [retention], [budget]
                                                       and [alerts] (or SIGHUP)
       bedside storage [--target SIZE|auto|off] [--dry-run]
                                                       one total size for this machine's history:
                                                       the plan per store and the recommended
                                                       total; --target sets it ([budget])
       bedside show [-n 30]                               the latest samples, one line each
       bedside tail [-n 10]                               the same, then follow new samples
       bedside summary --since 7d [--json] [--tz ZONE]    metric statistics, power and cost
       bedside jobs [--since 7d] [--by label|as|repo] [--json]
                                                       agent-coord job efficiency
       bedside agents [--since 7d] [--by kind|repo|model|day] [--json] [--privacy 1] [--tz ZONE]
                                                       coding-agent tokens, cost and sessions
       bedside agents --live [--json] [--privacy 1]       running agent sessions
       bedside agents-backfill [--since 30d] [--apply] [--days-only]
                                                       rebuild the token series and per-day
                                                       totals from the agents' logs
       bedside prices [--defaults]                        the agent price table in use (prices.toml)
       bedside alerts [--json]                            active and recent alerts ([alerts.rules])
       bedside ports [--json] [--env A,B]                 listening TCP and UDP sockets and their
                                                       processes (no daemon: read here); --env:
                                                       those environment variables (local only)
       bedside export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] [--tz ZONE] --csv
       bedside fsck                                       verify stored chunks
       bedside connect --stdio                            the local daemon's protocol on stdin/stdout,
                                                       for clients over SSH (ssh HOST bedside connect --stdio)
       bedside token add NAME | list | revoke NAME        API client tokens ([api] tokens)
       bedside discover [--json]                          daemons on the local network that advertise
                                                       themselves ([discovery] advertise)
       bedside import-btop [--from PATH] [--theme NAME] [--dry-run]
                                                       import btop.conf + theme into config.toml
       bedside service enable | disable | status | helper-plist [--system] [--dry-run]
                                                       run the daemon as a user service (or --system
                                                       headless Windows Service)
       bedside macos-helper [--socket PATH] [--uid UID] [--gid GID]
                                                       optional read-only root helper (macOS)
       bedside report-issue [--output PATH] [--json] [--logs N] [--no-redact]
                                                       collect a redacted diagnostic bundle (metrics,
                                                       hardware probes, status, logs) for GitHub issues

Every command but import-btop and macos-helper takes --config PATH, --data DIR
and --socket PATH; the TUI, show, tail, summary, jobs, agents, alerts, ports,
export and report-issue also take --host NAME|ADDR and --token. --since and
--until take 30m, 12h, 7d, 2w, 3mo, 1y or a local time (2026-12-01, \"2026-12-01 08:00\"). --tz
takes local (this machine's zone, the default), host (the host's), UTC, an IANA
name (Asia/Kolkata) or an offset (+05:30).
";

/// The parsed command line: the options (`--name value`, `--name=value` or
/// a flag, anywhere) and the positional words (the command, then its
/// arguments).
#[derive(Debug)]
pub struct Args {
    pub opts: Vec<(String, Option<String>)>,
    pub pos: Vec<String>,
}

impl Args {
    /// The value of the first `name` given.
    pub fn opt(&self, name: &str) -> Option<&str> {
        self.opts.iter().find(|(n, _)| n == name).and_then(|(_, v)| v.as_deref())
    }
    pub fn flag(&self, name: &str) -> bool {
        self.opts.iter().any(|(n, _)| n == name)
    }
    /// `--privacy 0|1|2` (0 without it; the parser checked the range).
    pub fn privacy(&self) -> u8 {
        self.opt("--privacy").and_then(|v| v.parse().ok()).unwrap_or(0)
    }
}

/// What an option takes.
#[derive(Clone, Copy)]
enum Val {
    Flag,
    Text(&'static str),
    /// a whole number in lo..=hi
    Num(&'static str, u64, u64),
    /// a sampling interval (config::parse_interval)
    Interval(&'static str),
}

const U32: u64 = u32::MAX as u64;
#[cfg(feature = "tui")]
const ZOOM_MAX: u64 = tui::ZOOM_LEVELS as u64 - 1;
// the same range, so command lines parse alike in every build
#[cfg(not(feature = "tui"))]
const ZOOM_MAX: u64 = 6;

/// The Cargo feature each command needs, besides the always-built core.
const NEEDS: &[(&str, &[&str])] = &[
    ("tui", &["tui"]),
    ("import-btop", &["tui"]),
    ("agents", &["agents"]),
    ("bench-agents", &["agents"]),
    ("agents-backfill", &["agents", "storage"]),
    ("prices", &["agents"]),
    ("alerts", &["alerts"]),
    ("jobs", &["jobs"]),
    ("bench-jobs", &["jobs"]),
    ("token", &["net"]),
    ("discover", &["net"]),
    ("fsck", &["storage"]),
    ("storage", &["storage"]),
    ("chunk-stats", &["storage"]),
];

/// Exit with a message when `cmd` needs a feature this build leaves out.
fn check_built(cmd: &str) {
    let Some((_, needs)) = NEEDS.iter().find(|(c, _)| *c == cmd) else { return };
    for f in needs.iter() {
        if features::ALL.iter().any(|(n, on)| n == f && !on) {
            if cmd == "tui" {
                eprintln!("bedside: this bedside was built without the tui feature, so it has no terminal UI\n(bedside --help for its commands)");
            } else {
                eprintln!("{}", features::not_built(&format!("bedside {cmd}"), f));
            }
            exit(2);
        }
    }
}

/// Every option of every command, and what it takes. A name takes the same
/// kind of value in every command, so the command can be found before its
/// table is known (`bedside --data D daemon`).
const OPTIONS: &[(&str, Val)] = &[
    ("--config", Val::Text("PATH")),
    ("--data", Val::Text("DIR")),
    ("--socket", Val::Text("PATH")),
    ("--host", Val::Text("NAME|ADDR")),
    ("--token", Val::Text("file:PATH|env:VAR")),
    ("--interval", Val::Interval("SECONDS")),
    ("--privacy", Val::Num("0|1|2", 0, 2)),
    ("--fleet", Val::Flag),
    ("--discover", Val::Flag),
    ("--no-mouse", Val::Flag),
    ("--dump", Val::Text("WxH")),
    ("--dump-ansi", Val::Text("WxH")),
    ("--zoom", Val::Num("N", 0, ZOOM_MAX)),
    ("--jobs", Val::Flag),
    ("--agents", Val::Flag),
    ("--ports", Val::Flag),
    ("--keys", Val::Text("STR")),
    ("--scroll", Val::Num("ROWS", 0, U32)),
    ("--tz", Val::Text("ZONE")),
    ("--log", Val::Text("FILE")),
    ("-n", Val::Num("N", 1, U32)),
    ("--since", Val::Text("T")),
    ("--until", Val::Text("T")),
    ("--step", Val::Text("S")),
    ("--metrics", Val::Text("a,b")),
    ("--env", Val::Text("A,B")),
    ("--by", Val::Text("KEY")),
    ("--json", Val::Flag),
    ("--csv", Val::Flag),
    ("--wall", Val::Flag),
    ("--live", Val::Flag),
    ("--apply", Val::Flag),
    ("--days-only", Val::Flag),
    ("--defaults", Val::Flag),
    ("--stdio", Val::Flag),
    ("--dry-run", Val::Flag),
    ("--system", Val::Flag),
    ("--windows-service", Val::Flag),
    ("--target", Val::Text("SIZE|auto|off")),
    ("--from", Val::Text("PATH")),
    ("--theme", Val::Text("NAME")),
    ("--sleep-ms", Val::Num("MS", 0, 3_600_000)),
    ("--uid", Val::Num("UID", 0, U32)),
    ("--gid", Val::Num("GID", 0, U32)),
    ("--output", Val::Text("PATH")),
    ("--logs", Val::Num("N", 0, 10_000)),
    ("--no-redact", Val::Flag),
];

/// A command's table: its own options, whether it also takes the common
/// `--config`, `--data`, `--socket` (every command that loads the config)
/// and `--host`, `--token` (those that can ask another machine), and how
/// many positional arguments follow it.
struct Cmd {
    name: &'static str,
    common: bool,
    host: bool,
    own: &'static [&'static str],
    args: usize,
}

const fn cmd(name: &'static str, host: bool, own: &'static [&'static str], args: usize) -> Cmd {
    Cmd { name, common: true, host, own, args }
}

const COMMON: [&str; 3] = ["--config", "--data", "--socket"];
const HOST: [&str; 2] = ["--host", "--token"];

const COMMANDS: &[Cmd] = &[
    cmd(
        "tui",
        true,
        &[
            "--interval", "--privacy", "--fleet", "--discover", "--no-mouse", "--dump", "--dump-ansi", "--zoom", "--jobs", "--agents", "--ports", "--keys",
            "--scroll", "--tz",
        ],
        0,
    ),
    cmd("daemon", false, &["--interval", "--log", "--windows-service"], 0),
    cmd("status", false, &[], 0),
    cmd("reload", false, &[], 0),
    cmd("storage", false, &["--target", "--dry-run"], 0),
    cmd("show", true, &["--interval", "-n"], 0),
    cmd("tail", true, &["--interval", "-n"], 0),
    cmd("summary", true, &["--interval", "--since", "--json", "--tz"], 0),
    cmd("jobs", true, &["--since", "--by", "--json"], 0),
    cmd("agents", true, &["--since", "--by", "--json", "--live", "--privacy", "--tz"], 0),
    cmd("alerts", true, &["--json"], 0),
    cmd("ports", true, &["--json", "--env"], 0),
    cmd("export", true, &["--interval", "--since", "--until", "--step", "--metrics", "--wall", "--csv", "--tz"], 0),
    cmd("agents-backfill", false, &["--since", "--apply", "--days-only"], 0),
    cmd("prices", false, &["--defaults"], 0),
    cmd("fsck", false, &[], 0),
    cmd("connect", false, &["--stdio"], 0),
    cmd("token", false, &[], 2),
    cmd("discover", false, &["--json"], 0),
    cmd("service", false, &["--dry-run", "--system"], 1),
    cmd("report-issue", true, &["--output", "--json", "--logs", "--no-redact"], 0),
    Cmd { name: "import-btop", common: false, host: false, own: &["--config", "--from", "--theme", "--dry-run"], args: 0 },
    Cmd { name: "macos-helper", common: false, host: false, own: &["--socket", "--uid", "--gid"], args: 0 },
    // development
    cmd("bench-agents", false, &["-n"], 0),
    cmd("bench-sample", false, &["-n", "--sleep-ms"], 0),
    cmd("bench-jobs", false, &["-n"], 0),
    cmd("chunk-stats", false, &[], 1),
];

impl Cmd {
    fn takes(&self, name: &str) -> bool {
        self.own.contains(&name) || self.common && COMMON.contains(&name) || self.host && HOST.contains(&name)
    }
    /// "-n N, --host NAME|ADDR, ..." for error messages.
    fn options(&self) -> String {
        let mut out = Vec::new();
        for (name, val) in OPTIONS {
            if !self.takes(name) {
                continue;
            }
            out.push(match val {
                Val::Flag => name.to_string(),
                Val::Text(m) | Val::Num(m, ..) | Val::Interval(m) => format!("{name} {m}"),
            });
        }
        if out.is_empty() { "none".into() } else { out.join(", ") }
    }
    /// How the command is named in messages.
    fn label(&self) -> String {
        if self.name == "tui" { "bedside (the TUI)".into() } else { format!("bedside {}", self.name) }
    }
}

fn val_of(name: &str) -> Option<Val> {
    OPTIONS.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
}

/// Is `x` an option word (so not a value for the option before it)?
fn is_option(x: &str) -> bool {
    let name = x.split_once('=').map_or(x, |(n, _)| n);
    val_of(name).is_some() || matches!(x, "-h" | "--help" | "-V" | "--version")
}

/// Check one value against what its option takes.
fn check_value(name: &str, val: Val, v: &str) -> Result<(), String> {
    match val {
        Val::Flag => Err(format!("{name} takes no value")),
        Val::Text(_) => Ok(()),
        Val::Num(_, lo, hi) => match v.parse::<u64>() {
            Ok(n) if (lo..=hi).contains(&n) => Ok(()),
            _ if hi == u64::MAX => Err(format!("{name} takes a whole number from {lo}, not '{v}'")),
            _ => Err(format!("{name} takes a whole number from {lo} to {hi}, not '{v}'")),
        },
        Val::Interval(_) if config::parse_interval(v).is_some() => Ok(()),
        Val::Interval(_) => Err(format!("{name} takes {}, not '{v}'", config::INTERVAL_TAKES)),
    }
}

/// Parse the command line (without the program name) against the command
/// tables: every option must be one its command takes, with a valid value,
/// and the command at most as many arguments as it takes. Err is the
/// message for the usage error (exit code 2), starting with "bedside".
pub(crate) fn parse_args(list: &[String]) -> Result<Args, String> {
    let mut a = Args { opts: Vec::new(), pos: Vec::new() };
    let mut i = 0;
    while i < list.len() {
        let x = &list[i];
        i += 1;
        if x.len() < 2 || !x.starts_with('-') {
            a.pos.push(x.clone());
            continue;
        }
        let (name, inline) = match x.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (x.as_str(), None),
        };
        let Some(val) = val_of(name) else {
            return Err(format!("bedside: unknown option {x}"));
        };
        let v = match (val, inline) {
            (Val::Flag, None) => None,
            (Val::Flag, Some(_)) => return Err(format!("bedside: {name} takes no value")),
            (_, Some(v)) => Some(v),
            (_, None) => match list.get(i) {
                Some(v) if !is_option(v) => {
                    i += 1;
                    Some(v.clone())
                }
                _ => return Err(format!("bedside: {name} needs a value")),
            },
        };
        a.opts.push((name.to_string(), v));
    }
    let name = a.pos.first().map_or("tui", String::as_str);
    let Some(cmd) = COMMANDS.iter().find(|c| c.name == name) else {
        return Err(format!("bedside: unknown command '{name}'"));
    };
    for (n, v) in &a.opts {
        if !cmd.takes(n) {
            return Err(format!("{}: {n} does not apply here\n  it takes: {}", cmd.label(), cmd.options()));
        }
        if let (Some(v), Some(val)) = (v, val_of(n)) {
            check_value(n, val, v).map_err(|e| format!("{}: {e}", cmd.label()))?;
        }
    }
    let given = a.pos.len().saturating_sub(1);
    if given > cmd.args {
        return Err(format!("{}: unexpected argument '{}'", cmd.label(), a.pos[1 + cmd.args]));
    }
    Ok(a)
}

fn fail(e: std::io::Error) -> ! {
    if e.kind() != std::io::ErrorKind::InvalidInput {
        elog!("{}", proto::why(&e));
    }
    exit(1);
}

fn main() {
    // ANSI colours in CLI output (the TUI sets its own console modes)
    #[cfg(windows)]
    win::console::enable_vt_output();
    let argv: Vec<String> = std::env::args().collect();
    let list = &argv[1..];
    let missing = features::missing();
    if list.iter().any(|x| x == "-h" || x == "--help") {
        print!("{USAGE}");
        if !missing.is_empty() {
            println!("\nbuilt without the Cargo features: {missing}");
        }
        return;
    }
    if list.iter().any(|x| x == "-V" || x == "--version") {
        use std::io::IsTerminal;
        let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
        print!("{}", sys::BUILD.version_lines(&missing, color));
        return;
    }
    // each command takes only its own options, with valid values (an
    // unknown flag used to fall through to the TUI, and a bad value to a
    // default); the command and its arguments are the words that are not
    // options or option values, wherever they are (`bedside --data D daemon`)
    let args = match parse_args(list) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}\n(bedside --help for usage)");
            exit(2);
        }
    };
    let pos = &args.pos;
    let cmd = pos.first().map_or("tui", |c| c.as_str());
    check_built(cmd);
    #[cfg(feature = "tui")]
    if cmd == "import-btop" {
        if let Err(e) = tui::btheme::import_btop(args.opt("--from"), args.opt("--theme"), args.opt("--config"), args.flag("--dry-run")) {
            fail(e);
        }
        return;
    }
    if cmd == "macos-helper" {
        let uid = args.opt("--uid").and_then(|v| v.parse::<u32>().ok());
        let gid = args.opt("--gid").and_then(|v| v.parse::<u32>().ok());
        if let Err(e) = macos_helper::run(args.opt("--socket"), uid, gid) {
            fail(e);
        }
        return;
    }
    let mut cfg = match config::load(args.opt("--config")) {
        Ok(c) => c,
        Err(e) => {
            elog!("config {e}");
            exit(2);
        }
    };
    for w in &cfg.warnings {
        elog!("warning: config {w}");
    }
    if let Some(d) = args.opt("--data") {
        cfg.data_dir = d.into();
    }
    if let Some(s) = args.opt("--socket") {
        cfg.socket = s.into();
    }
    // Windows: the local address is a named pipe; a path (from a config or
    // a script written for Unix) names one, shown as the pipe it opens
    #[cfg(windows)]
    if sys::is_socket_path(&cfg.socket) {
        cfg.socket = bedside_client::transport::pipe_name(&cfg.socket);
    }
    if let Some(s) = args.opt("--interval") {
        // the parser checked it, as in config.toml (0 would divide by
        // zero: slots per chunk)
        (cfg.interval, cfg.subsec_ms) = config::parse_interval(s).unwrap_or((cfg.interval, cfg.subsec_ms));
        cfg.tiers.raw.interval = cfg.interval;
    }
    let host = args.opt("--host");
    // --token: for the --host given (a [hosts] name or an address)
    if let Some(t) = args.opt("--token") {
        let Some(h) = host else {
            elog!("--token needs --host");
            exit(2);
        };
        match cfg.hosts.iter_mut().find(|x| x.name == h) {
            Some(x) => x.token = t.to_string(),
            None => cfg.hosts.push(config::Host { name: h.into(), addr: h.into(), token: t.into() }),
        }
    }
    // the zone days and times are shown in (`--tz`, else the config's `tz`)
    if matches!(cmd, "tui" | "summary" | "agents" | "export") {
        let spec = args.opt("--tz").unwrap_or(&cfg.tz);
        match agentzone::View::parse(spec) {
            Ok(v) => agentzone::set_view(v),
            Err(e) => {
                elog!("--tz {spec}: {e}");
                exit(2);
            }
        }
    }
    let res = match cmd {
        #[cfg(feature = "tui")]
        "tui" => {
            let ansi = args.opt("--dump-ansi");
            let spec = args.opt("--dump").or(ansi);
            // SAFETY: isatty only inspects the descriptors.
            if spec.is_none() && unsafe { libc::isatty(0) == 0 || libc::isatty(1) == 0 } {
                elog!("the TUI needs a terminal (use --dump WxH for text output)");
                exit(2);
            }
            // reported before anything is drawn, with the usage exit code
            if let Some(sp) = spec
                && tui::dump_size(sp).is_none()
            {
                elog!("bad --dump size '{sp}' (want WxH)");
                exit(2);
            }
            // the parser checked both ranges
            let zoom: u8 = args.opt("--zoom").and_then(|z| z.parse().ok()).unwrap_or(0);
            let scroll: usize = args.opt("--scroll").and_then(|sc| sc.parse().ok()).unwrap_or(0);
            let dump = spec.map(|spec| tui::Dump {
                spec: spec.to_string(),
                zoom,
                jobs: args.flag("--jobs"),
                agents: args.flag("--agents"),
                ports: args.flag("--ports"),
                ansi: ansi.is_some(),
                keys: args.opt("--keys").map(|k| k.as_bytes().to_vec()),
                scroll,
            });
            let opts = tui::Opts { fleet: args.flag("--fleet"), discover: args.flag("--discover"), privacy: args.privacy(), no_mouse: args.flag("--no-mouse") };
            tui::main(&cfg, host, dump, opts)
        }
        "daemon" => {
            if let Some(p) = args.opt("--log")
                && let Err(e) = sys::log_to(std::path::Path::new(p))
            {
                elog!("cannot log to {p}: {e}");
            }
            if args.flag("--windows-service") {
                #[cfg(windows)]
                {
                    if let Err(e) = win::service::run_service(&cfg) {
                        elog!("{e}");
                        exit(1);
                    }
                }
                #[cfg(not(windows))]
                {
                    eprintln!("bedside daemon: --windows-service is only supported on Windows");
                    exit(2);
                }
            } else {
                #[cfg(windows)]
                win::console::detach_if_alone();
                if daemon::main(&cfg).is_err() {
                    exit(1);
                }
            }
            Ok(())
        }
        "show" => show::run(&cfg, host, args.opt("-n"), false),
        "tail" => show::run(&cfg, host, args.opt("-n"), true),
        "service" => service::run(
            &cfg,
            pos.get(1).map(String::as_str),
            service::Opts {
                dry_run: args.flag("--dry-run"),
                system: args.flag("--system"),
                config: args.opt("--config").map(str::to_string),
                data: args.opt("--data").map(str::to_string),
                socket: args.opt("--socket").map(str::to_string),
            },
        ),
        "summary" => report::summary(&cfg, host, args.opt("--since"), args.flag("--json")),
        #[cfg(feature = "jobs")]
        "jobs" => report::jobs(&cfg, host, args.opt("--since"), args.opt("--by"), args.flag("--json")),
        #[cfg(feature = "agents")]
        "agents" => agents::report::run(&cfg, host, args.opt("--since"), args.opt("--by"), args.flag("--live"), args.flag("--json"), args.privacy()),
        #[cfg(feature = "agents")]
        "bench-agents" => agents::bench(&cfg, &args),
        #[cfg(all(feature = "agents", feature = "storage"))]
        "agents-backfill" => agents::backfill::run(&cfg, &args),
        #[cfg(feature = "agents")]
        "prices" => agents::prices::print(&cfg, args.flag("--defaults")),
        #[cfg(feature = "alerts")]
        "alerts" => alerts::report(&cfg, host, args.flag("--json")),
        "ports" => report::ports(&cfg, host, args.flag("--json"), args.opt("--env")),
        "export" => report::export_csv(&cfg, host, args.opt("--since"), args.opt("--until"), args.opt("--step"), args.opt("--metrics"), args.flag("--wall")),
        #[cfg(feature = "storage")]
        "chunk-stats" => status::chunk_stats(pos.get(1).map(String::as_str).unwrap_or("")),
        "bench-sample" => status::bench_sample(&args),
        #[cfg(feature = "jobs")]
        "bench-jobs" => jobs::bench(&cfg, &args),
        "status" => status::status(&cfg),
        "reload" => status::reload(&cfg),
        "report-issue" => {
            let logs_n = args.opt("--logs").and_then(|v| v.parse::<usize>().ok()).unwrap_or(diag::DEFAULT_LOG_LINES);
            diag::run(&cfg, host, args.opt("--output"), args.flag("--json"), logs_n, args.flag("--no-redact"))
        }
        #[cfg(feature = "storage")]
        "storage" => status::storage_cmd(&cfg, args.opt("--target"), args.flag("--dry-run")),
        "connect" if args.flag("--stdio") => proto::stdio_bridge(&cfg.socket),
        "connect" => {
            eprintln!("bedside: connect needs --stdio (the only transport so far)");
            exit(2);
        }
        #[cfg(feature = "net")]
        "token" => auth::token_cmd(&cfg.tokens, &pos[1..]),
        #[cfg(feature = "net")]
        "discover" => discovery::report(&cfg, args.flag("--json")),
        #[cfg(feature = "storage")]
        "fsck" => match status::fsck(&cfg) {
            Ok(0) => Ok(()),
            Ok(_) => exit(1),
            Err(e) => Err(e),
        },
        _ => {
            eprint!("bedside: unknown command '{cmd}'\n\n{USAGE}");
            exit(2);
        }
    };
    if let Err(e) = res {
        fail(e);
    }
}

#[cfg(test)]
mod tests {
    use super::{COMMANDS, OPTIONS, parse_args};

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn parse(line: &str) -> Result<super::Args, String> {
        parse_args(&v(&line.split_whitespace().collect::<Vec<_>>()))
    }

    #[test]
    fn version_output_marks_dev_builds() {
        use crate::sys::Build;
        let release = Build { version: "0.3.0", dev: false, label: "", bar: "" };
        assert_eq!(release.version_lines("", true), "bedside 0.3.0\n");
        assert_eq!(release.version_lines("agents, jobs", false), "bedside 0.3.0 (without agents, jobs)\n");
        assert_eq!((release.version_text().as_str(), release.info_value()), ("0.3.0", None));
        let dev = Build { version: "0.3.0", dev: true, label: "main", bar: "" };
        assert_eq!(dev.version_lines("", false), "bedside 0.3.0dev\nmain\n");
        assert_eq!(dev.version_lines("tui", true), "bedside 0.3.0\x1b[1;35mdev\x1b[0m (without tui)\nmain\n");
        assert_eq!((dev.version_text().as_str(), dev.info_value().as_deref()), ("0.3.0dev", Some("dev main")));
        let bare = Build { label: "", ..dev };
        assert_eq!((bare.version_lines("", false).as_str(), bare.info_value().as_deref()), ("bedside 0.3.0dev\n", Some("dev")));
    }

    /// Regression: `bedside --data D daemon` started the TUI.
    #[test]
    fn the_command_is_found_after_options() {
        let pos = |line: &str| parse(line).unwrap().pos;
        assert_eq!(pos("--data D daemon"), v(&["daemon"]));
        assert_eq!(pos("--config=X status"), v(&["status"]));
        assert_eq!(pos("token --data D add nas"), v(&["token", "add", "nas"]));
        assert_eq!(pos("--data D chunk-stats F"), v(&["chunk-stats", "F"]));
        assert!(pos("--dump 80x24 --host h").is_empty());
        let a = parse("--host=h --dump 80x24 --fleet").unwrap();
        assert_eq!((a.opt("--host"), a.opt("--dump"), a.flag("--fleet"), a.flag("--jobs")), (Some("h"), Some("80x24"), true, false));
    }

    /// `--help` names every command (but the development ones) and every
    /// option a command takes.
    #[test]
    fn usage_names_every_command_and_option() {
        const DEV: [&str; 4] = ["bench-agents", "bench-sample", "bench-jobs", "chunk-stats"];
        for c in COMMANDS.iter().filter(|c| !DEV.contains(&c.name)) {
            if c.name != "tui" {
                assert!(super::USAGE.contains(&format!("bedside {}", c.name)), "--help lacks the command {}", c.name);
            }
            for o in c.own.iter().chain(super::COMMON.iter()).chain(if c.host { super::HOST.as_slice() } else { &[] }) {
                if c.takes(o) {
                    assert!(super::USAGE.contains(o), "--help lacks {o} (bedside {})", c.name);
                }
            }
        }
    }

    /// Every command line the docs, CI, tools, tests and the service files
    /// use still parses.
    #[test]
    fn documented_command_lines_parse() {
        let ok = [
            "",
            "--host gpu-box",
            "--host box --token file:/k --config C",
            "--privacy 2 --fleet --no-mouse",
            "--privacy 0",
            "--config C --data D --socket S --dump 100x30",
            "--dump 120x40 --zoom 4 --jobs --keys oo --scroll 3",
            "--dump-ansi 80x24 --agents --interval 2",
            "tui --fleet",
            "daemon",
            "daemon --config C --data D --socket S",
            "daemon --interval 1 --config C --data D --socket S",
            "daemon --log /tmp/bedside.log",
            "status",
            "reload",
            "show",
            "show -n 30",
            "show -n 3 --config C --data D --socket S",
            "tail -n 10 --host nas",
            "summary --since 7d",
            "summary --since 24h --json",
            "summary --host box --token env:K --since 5m",
            "jobs --since 7d --by label --json",
            "jobs --by as --json",
            "agents --since 7d --by repo",
            "agents --live --json --privacy 1",
            "alerts",
            "alerts --json --host nas",
            "agents-backfill --since 30d --apply",
            "agents-backfill --since 400d --days-only",
            "export --since 2h --metrics cpu,cpu.max,stall.* --csv",
            "export --since 2h --until 2026-12-08T13:40 --step 1m --metrics a,b --wall --csv",
            "export --host box --token file:/k --metrics cpu --csv --since 5m",
            "export --socket S --metrics cpu --csv --since 5m",
            "fsck",
            "connect --stdio",
            "token add laptop",
            "token list",
            "token revoke laptop --config C --data D",
            "import-btop",
            "import-btop --from /b.conf --theme light --dry-run",
            "import-btop --config C",
            "service enable",
            "service enable --dry-run",
            "service enable --system",
            "service enable --system --dry-run",
            "service disable --system",
            "service status --system",
            "service helper-plist",
            "service",
            "daemon --windows-service",
            "macos-helper --socket /var/run/bedside-helper.sock --gid 20",
            "macos-helper --uid 501 --gid 20",
            "report-issue",
            "report-issue --output /tmp/diag.md --logs 50 --no-redact",
            "report-issue --json --host nas --token file:/k",
            "report-issue --logs 0",
            "prices",
            "prices --defaults",
            "bench-sample -n 3",
            "bench-sample -n 20 --sleep-ms 100",
            "bench-agents -n 5",
            "bench-jobs -n 5",
            "chunk-stats F",
        ];
        for line in ok {
            if let Err(e) = parse(line) {
                panic!("'{line}': {e}");
            }
        }
    }

    #[test]
    fn options_a_command_does_not_take_are_rejected() {
        // (command line, part of the message)
        let bad = [
            ("--bogus", "unknown option --bogus"),
            ("status --nope", "unknown option --nope"),
            ("status --json", "bedside status: --json does not apply here"),
            ("status --host h", "--host does not apply"),
            ("daemon --host h", "--host does not apply"),
            ("daemon --dump 80x24", "--dump does not apply"),
            ("show --json", "--json does not apply"),
            ("summary -n 3", "-n does not apply"),
            ("--json", "bedside (the TUI): --json does not apply"),
            ("--since 7d", "--since does not apply"),
            ("jobs --live", "--live does not apply"),
            ("export --by repo", "--by does not apply"),
            ("service enable --apply", "--apply does not apply"),
            ("service enable --windows-service", "--windows-service does not apply"),
            ("status --system", "--system does not apply"),
            ("token list --host h", "--host does not apply"),
            ("import-btop --data D", "--data does not apply"),
            ("macos-helper --config C", "--config does not apply"),
            ("connect --stdio --json", "--json does not apply"),
            ("report-issue --since 7d", "--since does not apply"),
            ("report-issue extra", "unexpected argument 'extra'"),
            ("report-issue --no-redact=1", "--no-redact takes no value"),
            ("bogus-cmd", "unknown command 'bogus-cmd'"),
            ("status extra", "bedside status: unexpected argument 'extra'"),
            ("service enable now", "unexpected argument 'now'"),
            ("chunk-stats A B", "unexpected argument 'B'"),
            ("--fleet=1", "--fleet takes no value"),
        ];
        for (line, want) in bad {
            match parse(line) {
                Ok(_) => panic!("'{line}' was accepted"),
                Err(e) => assert!(e.contains(want), "'{line}': {e}"),
            }
        }
        // the message lists what the command does take
        let e = parse("show --json").unwrap_err();
        assert!(e.contains("it takes: --config PATH, --data DIR, --socket PATH, --host NAME|ADDR, --token file:PATH|env:VAR, --interval SECONDS, -n N"), "{e}");
        assert!(parse("status --json").unwrap_err().contains("it takes: --config PATH, --data DIR, --socket PATH"));
    }

    #[test]
    fn bad_values_are_rejected() {
        let bad = [
            ("daemon --interval abc", "--interval takes a whole number from 1 to 3600, or 0.1, 0.125, 0.2, 0.25 or 0.5, not 'abc'"),
            ("daemon --interval 0.3", "--interval takes a whole number from 1 to 3600, or 0.1, 0.125, 0.2, 0.25 or 0.5, not '0.3'"),
            ("daemon --interval 0", "0.25 or 0.5, not '0'"),
            ("daemon --interval 3601", "not '3601'"),
            ("daemon --interval=-5", "not '-5'"),
            ("show -n x", "-n takes a whole number from 1"),
            ("show -n 0", "not '0'"),
            ("--privacy z", "--privacy takes a whole number from 0 to 2, not 'z'"),
            ("--privacy 3", "not '3'"),
            ("--privacy -1", "not '-1'"),
            ("agents --live --privacy 9", "--privacy takes"),
            ("--dump 80x24 --style btop", "unknown option --style"),
            ("--dump 80x24 --zoom 10", "--zoom takes a whole number from 0 to"),
            ("--dump 80x24 --zoom x", "--zoom takes"),
            ("--dump 80x24 --scroll -1", "--scroll takes"),
            ("macos-helper --gid staff", "--gid takes"),
            ("macos-helper --uid 99999999999", "--uid takes"),
            ("bench-sample --sleep-ms soon", "--sleep-ms takes"),
            ("report-issue --logs abc", "--logs takes a whole number from 0 to 10000"),
            ("report-issue --logs 99999", "--logs takes a whole number from 0 to 10000"),
            ("fuzz-chunks", "unknown command 'fuzz-chunks'"),
            ("recode A B", "unknown command 'recode'"),
        ];
        for (line, want) in bad {
            match parse(line) {
                Ok(_) => panic!("'{line}' was accepted"),
                Err(e) => assert!(e.contains(want), "'{line}': {e}"),
            }
        }
    }

    /// A trailing option without its value used to be dropped; one followed
    /// by another option used to take that option as its value.
    #[test]
    fn an_option_without_its_value_is_an_error() {
        for (line, want) in [
            ("show -n", "-n needs a value"),
            ("daemon --interval", "--interval needs a value"),
            ("--host", "--host needs a value"),
            ("summary --since", "--since needs a value"),
            ("--host --dump 80x24", "--host needs a value"),
            ("export --metrics --csv --since 5m", "--metrics needs a value"),
            ("daemon --log --data D", "--log needs a value"),
        ] {
            match parse(line) {
                Ok(_) => panic!("'{line}' was accepted"),
                Err(e) => assert!(e.contains(want), "'{line}': {e}"),
            }
        }
        // a value that only starts with a dash is still a value
        assert_eq!(parse("--dump 80x24 --keys -").unwrap().opt("--keys"), Some("-"));
    }

    /// Every command that needs a feature is a command, and every feature
    /// it names is one.
    #[test]
    fn the_feature_table_names_commands_and_features() {
        for (c, needs) in super::NEEDS {
            assert!(COMMANDS.iter().any(|x| x.name == *c), "{c}");
            for f in needs.iter() {
                assert!(crate::features::ALL.iter().any(|(n, _)| n == f), "{c}: {f}");
            }
        }
    }

    /// Every option in a command table is a known option, and every known
    /// option belongs to some command.
    #[test]
    fn the_tables_agree() {
        for c in COMMANDS {
            for o in c.own {
                assert!(OPTIONS.iter().any(|(n, _)| n == o), "{}: {o}", c.name);
            }
        }
        for (n, _) in OPTIONS {
            assert!(COMMANDS.iter().any(|c| c.takes(n)), "{n} belongs to no command");
        }
    }
}
