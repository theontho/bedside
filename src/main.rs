//! bedside: compact system stats daemon, columnar store and TUI.
mod agents;
mod appenergy;
mod auth;
mod budget;
mod codec;
mod collect;
mod config;
mod daemon;
mod db;
mod energy;
mod jobgpu;
// the job tracker runs on Linux only (cgroup v2); elsewhere it is compiled for tests
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod jobs;
mod json;
mod macos_helper;
mod plug;
mod procs;
mod proto;
mod report;
mod sensors;
mod series;
mod service;
mod show;
mod status;
mod store;
mod sys;
mod tui;
#[cfg(windows)]
mod win;

use std::process::exit;

const USAGE: &str = "bedside: compact system stats daemon and TUI

usage: bedside [--host NAME|ADDR] [--config PATH]         TUI (default)
              [--token file:PATH|env:VAR]              token for --host (else its [hosts] entry's)
       bedside --version | --help
              [--style btop|classic]                   TUI look (b toggles it; config: style)
              [--privacy 1|2]                          for screenshots: 1 hides host names and
                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)
              [--fleet]                                every host at once (f toggles it)
              [--no-mouse]                             no clicks/wheel; the terminal keeps its
                                                       own selection (config: mouse = false)
       bedside daemon [--data DIR] [--socket PATH]        collector + read-only API
              [--log FILE]                             messages to FILE, not stderr (the service's)
       bedside status                                     daemon and storage status
       bedside reload                                     the daemon re-reads [retention] and [budget]
       bedside show [-n 30]                               the latest samples, one line each
       bedside tail [-n 10]                               the same, then follow new samples
       bedside summary --since 7d [--json]                metric statistics, power and cost
       bedside jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency
       bedside agents [--since 7d] [--by kind|repo|model|day] [--json]
                                                       coding-agent tokens, cost and sessions
       bedside agents --live [--privacy 1]              running agent sessions
       bedside export --since 2h [--until T] [--step S] [--metrics a,b] --csv
       bedside fsck                                       verify stored chunks
       bedside connect --stdio                            the local daemon's protocol on stdin/stdout,
                                                       for clients over SSH (ssh HOST bedside connect --stdio)
       bedside token add NAME | list | revoke NAME        API client tokens ([api] tokens)
       bedside import-btop [--from PATH] [--theme NAME]   import btop.conf + theme into config.toml
       bedside service enable | disable | status | helper-plist [--dry-run]
                                                       run the daemon as a user service (opt-in)
       bedside macos-helper [--socket PATH] [--gid GID] optional read-only root helper (macOS)
";

/// Command-line options: `--name value` or `--name=value` anywhere.
pub struct Args {
    pub list: Vec<String>,
}

impl Args {
    pub fn opt(&self, name: &str) -> Option<&str> {
        for (i, x) in self.list.iter().enumerate() {
            if x == name && i + 1 < self.list.len() {
                return Some(&self.list[i + 1]);
            }
            if let Some(v) = x.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
                return Some(v);
            }
        }
        None
    }
    pub fn flag(&self, name: &str) -> bool {
        self.list.iter().any(|x| x == name)
    }
    /// `--privacy 1|2` (0 without it; anything else is 1).
    pub fn privacy(&self) -> u8 {
        self.opt("--privacy").map_or(0, |v| v.parse::<u8>().unwrap_or(1).min(2))
    }
}

const WITH_VALUE: [&str; 25] = [
    "--by", "--config", "--data", "--dump", "--dump-ansi", "--from", "--gid", "--host", "--interval", "--keys", "--log", "--metrics", "--since", "--sleep-ms",
    "--socket", "--step", "--style", "--theme", "--privacy", "--scroll", "--uid", "--until", "--zoom", "-n", "--token",
];
const FLAGS: [&str; 13] =
    ["--jobs", "--agents", "--json", "--wall", "--csv", "--fleet", "--no-mouse", "--dry-run", "--live", "--stdio", "--apply", "--defaults", "--days-only"];

/// The positional words of `list` (command, then its arguments), skipping
/// options and their values; Err(index) for an option that is not known.
fn split_args(list: &[String]) -> Result<Vec<String>, usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < list.len() {
        let x = &list[i];
        if x.len() < 2 || !x.starts_with('-') {
            if out.len() < 8 {
                out.push(x.clone());
            }
            i += 1;
            continue;
        }
        let name = x.split_once('=').map_or(x.as_str(), |(n, _)| n);
        if WITH_VALUE.contains(&name) {
            if name.len() == x.len() {
                i += 1; // skip its value
            }
        } else if !FLAGS.contains(&x.as_str()) {
            return Err(i);
        }
        i += 1;
    }
    Ok(out)
}

fn fail(e: std::io::Error) -> ! {
    if e.kind() != std::io::ErrorKind::InvalidInput {
        elog!("{e}");
    }
    exit(1);
}

fn main() {
    // ANSI colours in CLI output (the TUI sets its own console modes)
    #[cfg(windows)]
    win::console::enable_vt_output();
    let argv: Vec<String> = std::env::args().collect();
    let args = Args { list: argv[1..].to_vec() };
    if args.flag("-h") || args.flag("--help") {
        print!("{USAGE}");
        return;
    }
    if args.flag("-V") || args.flag("--version") {
        println!("bedside {}", daemon::VERSION);
        return;
    }
    // reject unknown options rather than ignoring them (an unknown flag used
    // to fall through to the TUI, which then ran without a terminal); the
    // command and its arguments are the words that are not options or
    // option values, wherever they are (`bedside --data D daemon`)
    let pos = match split_args(&args.list) {
        Ok(p) => p,
        Err(bad) => {
            eprint!("bedside: unknown option {}\n\n{USAGE}", args.list[bad]);
            exit(2);
        }
    };
    let cmd = pos.first().map_or("tui", |c| c.as_str());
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
        cfg.socket = win::pipe::pipe_name(&cfg.socket);
    }
    if let Some(s) = args.opt("--interval") {
        // 0 would divide by zero (slots per chunk); as in config.toml, 1..3600
        cfg.interval = s.parse().unwrap_or(cfg.interval).clamp(1, 3600);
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
    let res = match cmd {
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
            let zoom: u8 = args.opt("--zoom").and_then(|z| z.parse().ok()).unwrap_or(0);
            if args.opt("--zoom").is_some() && zoom as usize >= tui::ZOOM_LEVELS {
                elog!("--zoom takes 0 to {}", tui::ZOOM_LEVELS - 1);
                exit(2);
            }
            let scroll = match args.opt("--scroll") {
                None => 0,
                Some(sc) => sc.parse::<usize>().unwrap_or_else(|_| {
                    elog!("--scroll takes a number of rows");
                    exit(2);
                }),
            };
            let dump = spec.map(|spec| tui::Dump {
                spec: spec.to_string(),
                zoom,
                jobs: args.flag("--jobs"),
                agents: args.flag("--agents"),
                ansi: ansi.is_some(),
                keys: args.opt("--keys").map(|k| k.as_bytes().to_vec()),
                scroll,
            });
            let opts = tui::Opts {
                style: args.opt("--style").map(str::to_string),
                fleet: args.flag("--fleet"),
                privacy: args.privacy(),
                no_mouse: args.flag("--no-mouse"),
            };
            tui::main(&cfg, host, dump, opts)
        }
        "daemon" => {
            if let Some(p) = args.opt("--log")
                && let Err(e) = sys::log_to(std::path::Path::new(p))
            {
                elog!("cannot log to {p}: {e}");
            }
            #[cfg(windows)]
            win::console::detach_if_alone();
            if daemon::main(&cfg).is_err() {
                exit(1);
            }
            Ok(())
        }
        "show" => show::run(&cfg, host, args.opt("-n"), false),
        "tail" => show::run(&cfg, host, args.opt("-n"), true),
        "service" => service::run(&cfg, pos.get(1).map(String::as_str), args.flag("--dry-run")),
        "summary" => report::summary(&cfg, host, args.opt("--since"), args.flag("--json")),
        "jobs" => report::jobs(&cfg, host, args.opt("--since"), args.opt("--by"), args.flag("--json")),
        "agents" => agents::report::run(&cfg, host, args.opt("--since"), args.opt("--by"), args.flag("--live"), args.flag("--json"), args.privacy()),
        "bench-agents" => agents::bench(&cfg, &args),
        "agents-backfill" => agents::backfill::run(&cfg, &args),
        "prices" => agents::prices::print(&cfg, args.flag("--defaults")),
        "export" => report::export_csv(&cfg, host, args.opt("--since"), args.opt("--until"), args.opt("--step"), args.opt("--metrics"), args.flag("--wall")),
        "chunk-stats" => status::chunk_stats(pos.get(1).map(String::as_str).unwrap_or("")),
        "bench-sample" => status::bench_sample(&args),
        "bench-jobs" => status::bench_jobs(&cfg, &args),
        "fuzz-chunks" => status::fuzz_chunks(&args),
        "recode" => status::recode(pos.get(1).map(String::as_str).unwrap_or(""), pos.get(2).map(String::as_str).unwrap_or("")),
        "status" => status::status(&cfg),
        "reload" => status::reload(&cfg),
        "connect" if args.flag("--stdio") => proto::stdio_bridge(&cfg.socket),
        "connect" => {
            eprintln!("bedside: connect needs --stdio (the only transport so far)");
            exit(2);
        }
        "token" => auth::token_cmd(&cfg.tokens, &pos[1..]),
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
    use super::split_args;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// Regression: `bedside --data D daemon` started the TUI.
    #[test]
    fn the_command_is_found_after_options() {
        assert_eq!(split_args(&v(&["--data", "D", "daemon"])).unwrap(), v(&["daemon"]));
        assert_eq!(split_args(&v(&["--config=X", "status"])).unwrap(), v(&["status"]));
        assert_eq!(split_args(&v(&["recode", "--data", "D", "IN", "OUT"])).unwrap(), v(&["recode", "IN", "OUT"]));
        assert_eq!(split_args(&v(&["--data", "D", "chunk-stats", "F"])).unwrap(), v(&["chunk-stats", "F"]));
        assert!(split_args(&v(&["--dump", "80x24", "--host", "h"])).unwrap().is_empty());
        assert_eq!(split_args(&v(&["status", "--nope"])), Err(1));
    }
}
