//! bedside: compact system stats daemon, columnar store and TUI.
//!
//! Optional parts are Cargo features (all on by default; docs/FEATURES.md):
//! `tui`, `net`, `storage` and `collector`. A build without some of them
//! keeps shared code it no longer calls, which is not worth a warning.
#![cfg_attr(not(all(feature = "tui", feature = "net", feature = "storage", feature = "collector")), allow(dead_code, unused_imports))]
// fuzz/ builds this source as a library for its targets (`--cfg fuzzing`),
// which reach only the `fuzzing` module's entry points
#![cfg_attr(fuzzing, allow(dead_code, unused_imports))]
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
mod completions;
mod config;
mod custom;
mod daemon;
#[cfg(feature = "storage")]
mod db;
mod energy;
mod features;
mod fsck;
/// The fuzz targets' entry points (fuzz/, docs/FUZZING.md).
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
pub(crate) use bedside_proto::json;
mod listening;
#[cfg(not(feature = "storage"))]
mod live;
mod machineid;
mod macos_helper;
mod marks;
mod procgpu;
mod procs;
mod proto;
mod report;
#[cfg(target_os = "macos")]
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
mod top_procs;
#[cfg(feature = "tui")]
mod tui;
mod tz;
#[cfg(windows)]
mod win;
mod win_helper;

use std::process::exit;

const USAGE: &str = "bedside: compact system stats daemon and TUI

usage: bedside [--host NAME|ADDR] [--token file:PATH|env:VAR]   TUI (default); --token: for --host
              [--fleet]                                every host at once (f toggles it)
              [--privacy 1|2]                          for screenshots: 1 hides host names and
                                                       IPs, 2 also CPU/GPU, disk, NIC and program
                                                       names (p)
              [--at T] [--zoom N]                      the history around T (2026-12-01, \"2026-12-01
                                                       14:30\", 14:30, 3h), at a zoom level (0 live,
                                                       1 1h .. 6 1y)
              [--no-mouse]                             no clicks/wheel; the terminal keeps its
                                                       own selection (config: mouse = false)
              [--interval SECONDS]                     sampling period when no daemon runs
              [--dump WxH | --dump-ansi WxH]           one frame as text (with colours), then exit;
              [--ports] [--keys STR] [--scroll ROWS]   of the ports view, with keys pressed first
                                                       and the page scrolled
              [--tz local|host|UTC|ZONE]               the zone of days and times (config: tz)
       bedside --version | --help
       bedside daemon [--interval SECONDS]                collector + read-only API
              [--log FILE] [--windows-service]         messages to FILE; SCM mode on Windows
       bedside status [--json]                            daemon and storage status (exit status 1
                                                       when no daemon answers)
       bedside reload                                     the daemon re-reads [retention] and
                                                       [budget] (or SIGHUP)
       bedside storage [--target SIZE|auto|off] [--dry-run]
                                                       one total size for this machine's history:
                                                       the plan per store and the recommended
                                                       total; --target sets it ([budget])
       bedside show [-n 30] [--until T] [--json | --ndjson]
                                                       the latest samples (up to T), one line each
       bedside tail [-n 10] [--ndjson]                    the same, then follow new samples
       bedside summary --since 7d [--until T] [--metrics a,b] [--json] [--tz ZONE]
                                                       metric statistics, power and cost
       bedside ports [--json] [--env A,B]                 listening TCP and UDP sockets and their
                                                       processes (no daemon: read here); --env:
                                                       those environment variables (local only)
       bedside mark TEXT                                  keep TEXT as a note on now, with the history
       bedside marks [--since 7d] [--until T] [--json] [--tz ZONE]
                                                       those notes, and the boots, suspends and
                                                       daemon starts
       bedside top [--at T | --since 1h] [--until T] [--sort cpu|mem|disk|gpu] [-n 10]
              [--json] [--tz ZONE]                     recorded top processes at a past time or
                                                       over a range
       bedside export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] [--tz ZONE]
              [--csv | --json | --ndjson]              the recorded series (CSV unless asked)
       bedside export --prom [--metrics a,b] [--wall]     the newest values as Prometheus text
       bedside fsck [--repair]                            verify stored chunks; --repair: move damaged
                                                       ones aside and rebuild rollups (no daemon)
       bedside connect --stdio                            the local daemon's protocol on stdin/stdout,
                                                       for clients over SSH (ssh HOST bedside connect --stdio)
       bedside token add NAME | list | revoke NAME        API client tokens ([api] tokens)
       bedside import-btop [--from PATH] [--theme NAME] [--dry-run]
                                                       import btop.conf + theme into config.toml
       bedside service enable | disable | status | helper-plist [--system | --helper [--pawnio]] [--dry-run] [--allow-env]
                                                       run the daemon as a user service (or --system / --helper
                                                       headless Windows Service)
       bedside macos-helper [--socket PATH] [--uid UID] [--gid GID] [--allow-env]
                                                       optional read-only root helper (macOS)
       bedside win-helper [--socket PATH] [--windows-service [--pawnio]]
                                                       read-only PerfLib V2 helper; --pawnio opts into CPU power (Windows x64)
       bedside completions bash|zsh|fish|powershell       a completion script for the shell
       bedside man                                        this list as a man page (roff)

bedside COMMAND --help shows one command and its options; -- ends the options.
Every command but import-btop, macos-helper, win-helper, completions and man takes --config PATH, --data DIR
and --socket PATH; the TUI, show, tail, summary, ports, marks and
export also take --host NAME|ADDR and --token. --since and --until take 30m, 12h, 7d,
2w, 3mo, 1y or a local time (2026-12-01, \"2026-12-01 08:00\"). --tz takes
local (this machine's zone, the default), host (the host's), UTC, an IANA name
(Asia/Kolkata) or an offset (+05:30).
";

/// The parsed command line: the options (`--name value`, `--name=value` or
/// a flag, anywhere) and the positional words (the command, then its
/// arguments).
#[derive(Debug, Default)]
pub struct Args {
    pub opts: Vec<(String, Option<String>)>,
    pub pos: Vec<String>,
}

impl Args {
    /// The value of `name` (the parser refuses a second one).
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
const NEEDS: &[(&str, &[&str])] =
    &[("tui", &["tui"]), ("import-btop", &["tui"]), ("token", &["net"]), ("fsck", &["storage"]), ("storage", &["storage"]), ("chunk-stats", &["storage"])];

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
    ("--at", Val::Text("T")),
    ("--no-mouse", Val::Flag),
    ("--dump", Val::Text("WxH")),
    ("--dump-ansi", Val::Text("WxH")),
    ("--zoom", Val::Num("N", 0, ZOOM_MAX)),
    ("--ports", Val::Flag),
    ("--keys", Val::Text("STR")),
    ("--scroll", Val::Num("ROWS", 0, U32)),
    ("--tz", Val::Text("ZONE")),
    ("--log", Val::Text("FILE")),
    ("-n", Val::Num("N", 1, show::MAX_SAMPLES)),
    ("--since", Val::Text("T")),
    ("--until", Val::Text("T")),
    ("--step", Val::Text("S")),
    ("--metrics", Val::Text("a,b")),
    ("--env", Val::Text("A,B")),
    ("--json", Val::Flag),
    ("--csv", Val::Flag),
    ("--ndjson", Val::Flag),
    ("--prom", Val::Flag),
    ("--wall", Val::Flag),
    ("--stdio", Val::Flag),
    ("--dry-run", Val::Flag),
    ("--repair", Val::Flag),
    ("--system", Val::Flag),
    ("--helper", Val::Flag),
    ("--pawnio", Val::Flag),
    ("--windows-service", Val::Flag),
    ("--target", Val::Text("SIZE|auto|off")),
    ("--sort", Val::Text("KEY")),
    ("--from", Val::Text("PATH")),
    ("--theme", Val::Text("NAME")),
    ("--sleep-ms", Val::Num("MS", 0, 3_600_000)),
    ("--burst", Val::Flag),
    ("--uid", Val::Num("UID", 0, U32)),
    ("--gid", Val::Num("GID", 0, U32)),
    ("--allow-env", Val::Flag),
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
        &["--interval", "--privacy", "--fleet", "--at", "--no-mouse", "--dump", "--dump-ansi", "--zoom", "--ports", "--keys", "--scroll", "--tz"],
        0,
    ),
    cmd("daemon", false, &["--interval", "--log", "--windows-service"], 0),
    cmd("status", false, &["--json"], 0),
    cmd("reload", false, &[], 0),
    cmd("storage", false, &["--target", "--dry-run"], 0),
    cmd("show", true, &["--interval", "-n", "--until", "--json", "--ndjson"], 0),
    cmd("tail", true, &["--interval", "-n", "--ndjson"], 0),
    cmd("summary", true, &["--interval", "--since", "--until", "--metrics", "--json", "--tz"], 0),
    cmd("ports", true, &["--json", "--env"], 0),
    cmd("mark", false, &[], 1),
    cmd("marks", true, &["--since", "--until", "--json", "--tz"], 0),
    cmd("top", true, &["--at", "--since", "--until", "--sort", "-n", "--json", "--tz"], 0),
    cmd("export", true, &["--interval", "--since", "--until", "--step", "--metrics", "--wall", "--csv", "--json", "--ndjson", "--prom", "--tz"], 0),
    cmd("fsck", false, &["--repair"], 0),
    cmd("connect", false, &["--stdio"], 0),
    cmd("token", false, &[], 2),
    cmd("service", false, &["--dry-run", "--system", "--helper", "--pawnio", "--allow-env"], 1),
    Cmd { name: "import-btop", common: false, host: false, own: &["--config", "--from", "--theme", "--dry-run"], args: 0 },
    Cmd { name: "macos-helper", common: false, host: false, own: &["--socket", "--uid", "--gid", "--allow-env"], args: 0 },
    Cmd { name: "win-helper", common: false, host: false, own: &["--socket", "--windows-service", "--pawnio"], args: 0 },
    Cmd { name: "completions", common: false, host: false, own: &[], args: 1 },
    Cmd { name: "man", common: false, host: false, own: &[], args: 0 },
    // development
    cmd("bench-sample", false, &["-n", "--sleep-ms", "--burst"], 0),
    cmd("chunk-stats", false, &[], usize::MAX),
];

/// The commands left out of the help, the man page and the completions.
const DEV: [&str; 2] = ["bench-sample", "chunk-stats"];

/// The words a command's first argument can be, with how many more follow
/// each (empty: the command checks them).
const VERBS: &[(&str, &[(&str, usize)])] = &[
    ("token", &[("add", 1), ("list", 0), ("revoke", 1)]),
    ("service", &[("enable", 0), ("disable", 0), ("status", 0), ("helper-plist", 0)]),
    ("completions", &[("bash", 0), ("zsh", 0), ("fish", 0), ("powershell", 0)]),
];

/// Options that exclude each other: which output a report writes.
const FORMATS: [&str; 4] = ["--csv", "--json", "--ndjson", "--prom"];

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
    /// The command's entry in [`USAGE`] (its usage lines, and their
    /// continuations), without the indentation of the list.
    fn usage(&self) -> String {
        match self.name {
            "bench-sample" => {
                return "usage: bedside bench-sample [-n 20] [--sleep-ms 100 | --burst]\n       per-sample collection cost; --burst (shorthand for --sleep-ms 0)\n       skips inter-sample sleeps for hot-loop CPU profiling\n".into();
            }
            "chunk-stats" => {
                return "usage: bedside chunk-stats PATH...\n       per-series encoded size of one or more .vch chunk files or directories\n".into();
            }
            _ => {}
        }
        let start = if self.name == "tui" { "bedside [".to_string() } else { format!("bedside {}", self.name) };
        let mut out = String::new();
        let mut inside = false;
        for l in USAGE.lines().skip(2).take_while(|l| !l.is_empty()) {
            let (head, rest) = l.split_at_checked(7).unwrap_or((l, ""));
            if rest.starts_with("bedside ") {
                inside = rest.strip_prefix(&start).is_some_and(|r| self.name == "tui" || r.is_empty() || r.starts_with(' '));
            }
            if inside {
                out.push_str(if head.trim().is_empty() || head == "usage: " { "       " } else { head });
                out.push_str(rest);
                out.push('\n');
            }
        }
        out.replacen("       ", "usage: ", 1)
    }

    /// `bedside COMMAND --help`.
    fn help(&self) -> String {
        format!("{}\noptions: {}\n(bedside --help lists every command)\n", self.usage(), self.options())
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
            _ => Err(format!("{name} takes a whole number from {lo} to {hi}, not '{v}'")),
        },
        Val::Interval(_) if config::parse_interval(v).is_some() => Ok(()),
        Val::Interval(_) => Err(format!("{name} takes {}, not '{v}'", config::INTERVAL_TAKES)),
    }
}

/// The command a command line with `--help` in it asks about, if it names
/// one (the rest need not be valid).
fn help_for(list: &[String]) -> Option<&'static Cmd> {
    let mut i = 0;
    while let Some(x) = list.get(i) {
        i += 1;
        if x.len() < 2 || !x.starts_with('-') {
            return COMMANDS.iter().find(|c| c.name == x);
        }
        let takes_next = !x.contains('=') && val_of(x).is_some_and(|v| !matches!(v, Val::Flag));
        if takes_next && list.get(i).is_some_and(|v| !is_option(v)) {
            i += 1;
        }
    }
    None
}

/// Parse the command line (without the program name) against the command
/// tables: every option must be one its command takes, with a valid value,
/// and the command at most as many arguments as it takes. Err is the
/// message for the usage error (exit code 2), starting with "bedside".
pub(crate) fn parse_args(list: &[String]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut i = 0;
    while i < list.len() {
        let x = &list[i];
        i += 1;
        if x.len() < 2 || !x.starts_with('-') {
            a.pos.push(x.clone());
            continue;
        }
        if x == "--" {
            a.pos.extend_from_slice(&list[i..]);
            break;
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
        if a.flag(name) {
            return Err(format!("bedside: {name} is given twice"));
        }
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
    let formats: Vec<&str> = FORMATS.into_iter().filter(|f| a.flag(f)).collect();
    if let [one, two, ..] = formats[..] {
        return Err(format!("{}: {one} and {two} exclude each other", cmd.label()));
    }
    if a.flag("--burst") && a.flag("--sleep-ms") {
        return Err(format!("{}: --burst and --sleep-ms exclude each other", cmd.label()));
    }
    // (an unknown verb is the command's to report)
    let verb = VERBS.iter().find(|(c, _)| *c == name).and_then(|(_, v)| v.iter().find(|(v, _)| Some(*v) == a.pos.get(1).map(String::as_str)));
    let most = verb.map_or(cmd.args, |(_, more)| 1 + more);
    if let Some(extra) = a.pos.get(most.saturating_add(1)) {
        return Err(format!("{}: unexpected argument '{extra}'", cmd.label()));
    }
    Ok(a)
}

fn fail(e: std::io::Error) -> ! {
    if e.kind() != std::io::ErrorKind::InvalidInput {
        // (a server's error names come from the other end)
        elog!("{}", procs::no_controls(proto::why(&e), ' '));
    }
    exit(1);
}

/// Of the paths a daemon trusts, the first one under the home directory that
/// stands in for an unset `$HOME`: /tmp, where any user could have put it.
#[cfg(unix)]
fn in_stand_in_home(cfg: &config::Config) -> Option<&std::path::Path> {
    let tokens = (!cfg.listen.is_empty()).then_some(&cfg.tokens);
    let used = [Some(&cfg.config_path), Some(&cfg.data_dir), tokens];
    used.into_iter().flatten().map(|p| p.as_path()).find(|p| p.starts_with("/tmp/.config") || p.starts_with("/tmp/.local"))
}

/// Why other users can change what is in `dir` (None: they cannot, or it
/// does not exist).
#[cfg(unix)]
fn open_to_others(dir: &std::path::Path, me: u32) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(dir).ok()?;
    if m.uid() != me && m.uid() != 0 {
        return Some(format!("{} belongs to another user (uid {})", dir.display(), m.uid()));
    }
    (m.mode() & 0o002 != 0).then(|| format!("every user can write to {} (mode {:o})", dir.display(), m.mode() & 0o7777))
}

/// Before the daemon starts: without `$HOME`, no config, tokens or history
/// from /tmp; a warning when others can write where they are.
#[cfg(unix)]
fn check_dirs(cfg: &config::Config) {
    if sys::getenv("HOME").is_none()
        && let Some(p) = in_stand_in_home(cfg)
    {
        elog!("HOME is not set, and {} is a place any user can write to; set HOME, or give --config and --data", p.display());
        exit(1);
    }
    let conf = cfg.config_path.parent().unwrap_or(&cfg.config_path);
    for w in [conf, &cfg.data_dir].into_iter().filter_map(|d| open_to_others(d, sys::uid())) {
        elog!("warning: {w}");
    }
}

fn load_cli_config(cmd: &str, args: &Args) -> config::Config {
    let mut cfg = match config::load_with(args.opt("--config"), args.opt("--data"), args.opt("--socket")) {
        Ok(c) => c,
        Err(e) => {
            elog!("config {e}");
            exit(2);
        }
    };
    for w in &cfg.warnings {
        elog!("warning: config {w}");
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
            None => cfg.hosts.push(config::Host { name: h.into(), addr: h.into(), token: t.into(), ..Default::default() }),
        }
    }
    // the zone days and times are shown in (`--tz`, else the config's `tz`)
    if matches!(cmd, "tui" | "summary" | "export" | "marks" | "top") {
        let spec = args.opt("--tz").unwrap_or(&cfg.tz);
        match tz::View::parse(spec) {
            Ok(v) => tz::set_view(v),
            Err(e) => {
                elog!("--tz {spec}: {e}");
                exit(2);
            }
        }
    }
    cfg
}

#[cfg(feature = "tui")]
fn run_tui_cmd(cfg: &config::Config, host: Option<&str>, args: &Args) -> std::io::Result<()> {
    use std::io::IsTerminal;
    let ansi = args.opt("--dump-ansi");
    let spec = args.opt("--dump").or(ansi);
    if spec.is_none() && (!std::io::stdin().is_terminal() || !std::io::stdout().is_terminal()) {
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
        ports: args.flag("--ports"),
        ansi: ansi.is_some(),
        keys: args.opt("--keys").map(|k| k.as_bytes().to_vec()),
        scroll,
    });
    let fleet = args.flag("--fleet");
    let at = args.opt("--at").map(|t| if fleet { Err("shows one host, not --fleet".into()) } else { tui::parse_at(t) });
    let at = at.transpose().unwrap_or_else(|e: String| {
        elog!("--at: {e}");
        exit(2);
    });
    let opts = tui::Opts { fleet, at, zoom, privacy: args.privacy(), no_mouse: args.flag("--no-mouse") };
    tui::main(cfg, host, dump, opts)
}

fn run_daemon_cmd(cfg: &config::Config, args: &Args) -> std::io::Result<()> {
    if let Some(p) = args.opt("--log")
        && let Err(e) = sys::log_to(std::path::Path::new(p))
    {
        elog!("cannot log to {p}: {e}");
    }
    sys::stamp_logs();
    #[cfg(unix)]
    check_dirs(cfg);
    if args.flag("--windows-service") {
        #[cfg(windows)]
        {
            if let Err(e) = win::service::run_service(cfg) {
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
        if daemon::main(cfg).is_err() {
            exit(1);
        }
    }
    Ok(())
}

fn main() {
    // ANSI colours in CLI output (the TUI sets its own console modes)
    #[cfg(windows)]
    win::console::enable_vt_output();
    let argv: Vec<String> = std::env::args().collect();
    let list = &argv[1..];
    let missing = features::missing();
    // what follows `--` is no option
    let opts = list.split(|x| x == "--").next().unwrap_or_default();
    if opts.iter().any(|x| x == "-h" || x == "--help") {
        if let Some(c) = help_for(opts) {
            print!("{}", c.help());
            return;
        }
        print!("{USAGE}");
        if !missing.is_empty() {
            println!("\nbuilt without the Cargo features: {missing}");
        }
        return;
    }
    if opts.iter().any(|x| x == "-V" || x == "--version") {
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
        sys::stamp_logs();
        let uid = args.opt("--uid").and_then(|v| v.parse::<u32>().ok());
        let gid = args.opt("--gid").and_then(|v| v.parse::<u32>().ok());
        if let Err(e) = macos_helper::run(args.opt("--socket"), uid, gid, args.flag("--allow-env")) {
            fail(e);
        }
        return;
    }
    if cmd == "win-helper" {
        sys::stamp_logs();
        if let Err(e) = win_helper::run(args.opt("--socket"), args.flag("--windows-service"), args.flag("--pawnio")) {
            fail(e);
        }
        return;
    }
    if let "completions" | "man" = cmd {
        let shell = pos.get(1).map_or("", String::as_str);
        let Some(text) = (if cmd == "man" { Some(completions::man()) } else { completions::script(shell) }) else {
            eprintln!("bedside completions: want bash, zsh, fish or powershell, not '{shell}'");
            exit(2);
        };
        if let Err(e) = report::write_out(&text) {
            fail(e);
        }
        return;
    }
    let cfg = load_cli_config(cmd, &args);
    let host = args.opt("--host");
    let res = match cmd {
        #[cfg(feature = "tui")]
        "tui" => run_tui_cmd(&cfg, host, &args),
        "daemon" => run_daemon_cmd(&cfg, &args),
        "show" | "tail" => {
            let follow = cmd == "tail";
            // (the parser checked the range)
            let n = args.opt("-n").and_then(|n| n.parse().ok()).unwrap_or(if follow { 10 } else { 30 });
            let style = if args.flag("--json") {
                show::Style::Json
            } else if args.flag("--ndjson") {
                show::Style::Ndjson
            } else {
                show::Style::Table
            };
            show::run(&cfg, host, show::Opts { n, follow, until: args.opt("--until"), style })
        }
        "service" => service::run(
            &cfg,
            pos.get(1).map(String::as_str),
            service::Opts {
                dry_run: args.flag("--dry-run"),
                system: args.flag("--system"),
                helper: args.flag("--helper"),
                pawnio: args.flag("--pawnio"),
                allow_env: args.flag("--allow-env"),
                config: args.opt("--config").map(str::to_string),
                data: args.opt("--data").map(str::to_string),
                socket: args.opt("--socket").map(str::to_string),
            },
        ),
        "summary" => report::summary(&cfg, host, args.opt("--since"), args.opt("--until"), args.opt("--metrics"), args.flag("--json")),
        "ports" => report::ports(&cfg, host, args.flag("--json"), args.opt("--env")),
        "mark" => report::add_mark(&cfg, pos.get(1).map(String::as_str)),
        "marks" => report::marks(&cfg, host, args.opt("--since"), args.opt("--until"), args.flag("--json")),
        "top" => {
            let n = args.opt("-n").and_then(|v| v.parse::<usize>().ok()).unwrap_or(10);
            report::top(&cfg, host, args.opt("--at"), args.opt("--since"), args.opt("--until"), args.opt("--sort"), n, args.flag("--json"))
        }
        "export" => {
            let format = if args.flag("--json") {
                report::Format::Json
            } else if args.flag("--ndjson") {
                report::Format::Ndjson
            } else if args.flag("--prom") {
                report::Format::Prom
            } else {
                report::Format::Csv
            };
            let a = report::ExportArgs {
                since: args.opt("--since"),
                until: args.opt("--until"),
                step: args.opt("--step"),
                metrics: args.opt("--metrics"),
                wall: args.flag("--wall"),
                format,
            };
            report::export(&cfg, host, a)
        }
        #[cfg(feature = "storage")]
        "chunk-stats" => {
            if pos.len() < 2 {
                eprintln!("bedside chunk-stats: need one or more chunk file or directory paths\n(bedside chunk-stats --help for usage)");
                exit(2);
            }
            status::chunk_stats(&pos[1..])
        }
        "bench-sample" => status::bench_sample(&args),
        "status" => match status::status(&cfg, args.flag("--json")) {
            Ok(true) => Ok(()),
            Ok(false) => exit(1),
            Err(e) => Err(e),
        },
        "reload" => status::reload(&cfg),
        #[cfg(feature = "storage")]
        "storage" => status::storage_cmd(&cfg, args.opt("--target"), args.flag("--dry-run")),
        "connect" if args.flag("--stdio") => proto::stdio_bridge(&cfg.socket),
        "connect" => {
            eprintln!("bedside: connect needs --stdio (the only transport so far)");
            exit(2);
        }
        #[cfg(feature = "net")]
        "token" => auth::token_cmd(&cfg.tokens, &pos[1..]),
        #[cfg(feature = "storage")]
        "fsck" => match status::fsck(&cfg, args.flag("--repair")) {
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
        let release = Build { version: "0.3.0", dev: false, label: "", bar: "", time: None };
        assert_eq!(release.version_lines("", true), "bedside 0.3.0\n");
        assert_eq!(release.version_lines("net, storage", false), "bedside 0.3.0 (without net, storage)\n");
        assert_eq!((release.version_text().as_str(), release.info_value()), ("0.3.0", None));
        let dev = Build { version: "0.3.0", dev: true, label: "main", bar: "", time: None };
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
        assert_eq!((a.opt("--host"), a.opt("--dump"), a.flag("--fleet"), a.flag("--ports")), (Some("h"), Some("80x24"), true, false));
    }

    /// `--help` names every command (but the development ones) and every
    /// option a command takes.
    #[test]
    fn usage_names_every_command_and_option() {
        for c in COMMANDS.iter().filter(|c| !super::DEV.contains(&c.name)) {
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

    /// `bedside CMD --help` is that command's lines and options only.
    #[test]
    fn help_of_one_command() {
        let of = |l: &str| super::help_for(&v(&l.split_whitespace().collect::<Vec<_>>())).map(|c| c.name);
        assert_eq!(of("export --help"), Some("export"));
        assert_eq!(of("--data D --help show"), Some("show"));
        assert_eq!((of("--help"), of("--host h -h"), of("nope --help")), (None, None, None));
        let cmd = |n: &str| COMMANDS.iter().find(|c| c.name == n).unwrap();
        let h = cmd("show").help();
        assert!(h.starts_with("usage: bedside show [-n 30]") && h.contains("the latest samples"), "{h}");
        assert!(h.contains("options: --config PATH") && !h.contains("bedside tail"), "{h}");
        let h = cmd("export").help();
        assert!(h.contains("--csv | --json | --ndjson") && h.contains("bedside export --prom"), "{h}");
        assert!(cmd("tui").help().contains("--dump-ansi WxH") && !cmd("tui").help().contains("bedside daemon"));
        for c in COMMANDS {
            assert!(c.usage().starts_with("usage: bedside"), "{}: {}", c.name, c.usage());
        }
        let bh = cmd("bench-sample").help();
        assert!(bh.contains("--burst") && bh.contains("--sleep-ms 0"), "{bh}");
        let ch = cmd("chunk-stats").help();
        assert!(ch.contains("PATH...") && ch.contains(".vch"), "{ch}");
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
            "--dump 120x40 --zoom 4 --ports --keys oo --scroll 3",
            "--dump-ansi 80x24 --interval 2",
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
            "ports --json",
            "export --since 2h --metrics cpu,cpu.max,stall.* --csv",
            "export --since 2h --until 2026-12-08T13:40 --step 1m --metrics a,b --wall --csv",
            "export --host box --token file:/k --metrics cpu --csv --since 5m",
            "export --socket S --metrics cpu --csv --since 5m",
            "mark upgraded",
            "marks --since 24h --json --host nas",
            "top --at 03:00",
            "top --since 6h --sort gpu --json",
            "fsck",
            "fsck --repair",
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
            "service enable --helper",
            "service enable --helper --pawnio",
            "service enable --helper --dry-run",
            "service disable --helper",
            "service status --helper",
            "service helper-plist",
            "service",
            "daemon --windows-service",
            "macos-helper --socket /var/run/bedside-helper.sock --gid 20",
            "macos-helper --uid 501 --gid 20",
            "win-helper",
            "win-helper --windows-service",
            r"win-helper --socket \\.\pipe\bedside-win-helper",
            "status --json",
            "show -n 100000 --until 2026-12-08T13:40 --json",
            "tail --ndjson",
            "summary --since 7d --until 1d --metrics cpu,g0.* --json",
            "export --since 10m --metrics * --ndjson",
            "export --prom --metrics cpu --wall",
            "completions zsh",
            "man",
            "token -- add laptop",
            "macos-helper --uid 501 --allow-env",
            "service helper-plist --allow-env",
            "bench-sample -n 3",
            "bench-sample -n 20 --sleep-ms 100",
            "bench-sample -n 50 --burst",
            "bench-sample --burst",
            "chunk-stats F",
            "chunk-stats A B C",
        ];
        for line in ok {
            if let Err(e) = parse(line) {
                panic!("'{line}': {e}");
            }
        }
    }

    /// Without HOME the paths fall back to /tmp, where anybody could have
    /// left a config or tokens.
    #[cfg(unix)]
    #[test]
    fn paths_in_the_stand_in_home_are_found() {
        let mut c = crate::config::Config { config_path: "/etc/bedside.toml".into(), data_dir: "/var/lib/bedside".into(), ..Default::default() };
        c.tokens = "/tmp/.config/bedside/tokens".into();
        assert_eq!(crate::in_stand_in_home(&c), None, "no TCP listener: the tokens file is not read");
        c.listen = vec!["127.0.0.1:7777".into()];
        assert_eq!(crate::in_stand_in_home(&c), Some(std::path::Path::new("/tmp/.config/bedside/tokens")));
        c.data_dir = "/tmp/.local/state/bedside".into();
        assert_eq!(crate::in_stand_in_home(&c), Some(c.data_dir.as_path()));
        // a scratch directory somebody chose is fine
        c = crate::config::Config { config_path: "/tmp/x/config.toml".into(), data_dir: "/tmp/x/data".into(), ..Default::default() };
        assert_eq!(crate::in_stand_in_home(&c), None);
    }

    #[cfg(unix)]
    #[test]
    fn directories_open_to_others_are_named() {
        use std::os::unix::fs::PermissionsExt;
        let d = crate::store::TmpDir::new("dirs");
        let _ = std::fs::create_dir_all(&d.0);
        let mode = |m: u32| std::fs::set_permissions(&d.0, std::fs::Permissions::from_mode(m)).unwrap();
        let me = crate::sys::uid();
        for m in [0o700, 0o755, 0o775] {
            mode(m);
            assert_eq!(crate::open_to_others(&d.0, me), None, "{m:o}");
        }
        mode(0o777);
        assert!(crate::open_to_others(&d.0, me).unwrap().contains("every user can write"));
        mode(0o700);
        if me != 0 {
            assert!(crate::open_to_others(&d.0, me + 1).unwrap().contains("another user"));
        }
        assert_eq!(crate::open_to_others(&d.0.join("none"), me), None);
    }

    #[test]
    fn options_a_command_does_not_take_are_rejected() {
        // (command line, part of the message)
        let bad = [
            ("--bogus", "unknown option --bogus"),
            ("status --nope", "unknown option --nope"),
            ("status --csv", "bedside status: --csv does not apply here"),
            ("status --host h", "--host does not apply"),
            ("daemon --host h", "--host does not apply"),
            ("daemon --dump 80x24", "--dump does not apply"),
            ("show --csv", "--csv does not apply"),
            ("tail --json", "--json does not apply"),
            ("tail --until 1h", "--until does not apply"),
            ("summary -n 3", "-n does not apply"),
            ("--json", "bedside (the TUI): --json does not apply"),
            ("--since 7d", "--since does not apply"),
            ("export --json --ndjson", "bedside export: --json and --ndjson exclude each other"),
            ("show --json --ndjson", "exclude each other"),
            ("summary --since 1d --since 2d", "--since is given twice"),
            ("--fleet --fleet", "--fleet is given twice"),
            ("token list extra", "bedside token: unexpected argument 'extra'"),
            ("token add a b", "unexpected argument 'b'"),
            ("completions bash zsh", "unexpected argument 'zsh'"),
            ("-- --fleet", "unknown command '--fleet'"),
            ("status -- --json", "unexpected argument '--json'"),
            ("service enable --windows-service", "--windows-service does not apply"),
            ("status --system", "--system does not apply"),
            ("token list --host h", "--host does not apply"),
            ("import-btop --data D", "--data does not apply"),
            ("macos-helper --config C", "--config does not apply"),
            ("connect --stdio --json", "--json does not apply"),
            ("report-issue", "unknown command 'report-issue'"),
            ("bogus-cmd", "unknown command 'bogus-cmd'"),
            ("status extra", "bedside status: unexpected argument 'extra'"),
            ("service enable now", "unexpected argument 'now'"),
            ("bench-sample --burst --sleep-ms 100", "bedside bench-sample: --burst and --sleep-ms exclude each other"),
            ("bench-sample --burst=1", "--burst takes no value"),
            ("status --burst", "--burst does not apply"),
            ("--fleet=1", "--fleet takes no value"),
        ];
        for (line, want) in bad {
            match parse(line) {
                Ok(_) => panic!("'{line}' was accepted"),
                Err(e) => assert!(e.contains(want), "'{line}': {e}"),
            }
        }
        // the message lists what the command does take
        let e = parse("show --csv").unwrap_err();
        assert!(e.contains("it takes: --config PATH, --data DIR, --socket PATH, --host NAME|ADDR, --token file:PATH|env:VAR, --interval SECONDS, -n N, --until T, --json, --ndjson"), "{e}");
        assert!(parse("status --csv").unwrap_err().contains("it takes: --config PATH, --data DIR, --socket PATH, --json"));
    }

    #[test]
    fn bad_values_are_rejected() {
        let bad = [
            (
                "daemon --interval abc",
                "--interval takes a whole number of seconds that divides 3600 (such as 1, 2, 5, 10, 30, 60), or 0.1, 0.125, 0.2, 0.25 or 0.5, not 'abc'",
            ),
            (
                "daemon --interval 0.3",
                "--interval takes a whole number of seconds that divides 3600 (such as 1, 2, 5, 10, 30, 60), or 0.1, 0.125, 0.2, 0.25 or 0.5, not '0.3'",
            ),
            ("daemon --interval 0", "0.25 or 0.5, not '0'"),
            ("daemon --interval 3601", "not '3601'"),
            ("daemon --interval=-5", "not '-5'"),
            ("show -n x", "-n takes a whole number from 1"),
            ("show -n 0", "not '0'"),
            ("show -n 100001", "from 1 to 100000, not '100001'"),
            ("--privacy z", "--privacy takes a whole number from 0 to 2, not 'z'"),
            ("--privacy 3", "not '3'"),
            ("--privacy -1", "not '-1'"),
            ("--dump 80x24 --style btop", "unknown option --style"),
            ("--dump 80x24 --zoom 10", "--zoom takes a whole number from 0 to"),
            ("--dump 80x24 --zoom x", "--zoom takes"),
            ("--dump 80x24 --scroll -1", "--scroll takes"),
            ("macos-helper --gid staff", "--gid takes"),
            ("macos-helper --uid 99999999999", "--uid takes"),
            ("bench-sample --sleep-ms soon", "--sleep-ms takes"),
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
