//! vitals-rs: compact system stats daemon, columnar store and TUI.
//! A Rust implementation of vitals (same on-disk format and wire protocol).
mod codec;
mod collect;
mod config;
mod daemon;
mod db;
mod energy;
mod import;
// the job tracker runs on Linux only (cgroup v2); elsewhere it is compiled for tests
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod jobs;
mod json;
mod plug;
mod proto;
mod report;
mod series;
mod status;
mod store;
mod sys;
mod tui;

use std::process::exit;

const USAGE: &str = "vitals: compact system stats daemon and TUI

usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)
       vitals --version | --help
              [--style btop|classic]                   TUI look (b toggles it; config: style)
              [--privacy 1|2]                          for screenshots: 1 hides host names and
                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)
              [--fleet]                                every host at once (f toggles it)
       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API
       vitals status                                     daemon and storage status
       vitals summary --since 7d [--json]                metric statistics, power and cost
       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency
       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv
       vitals fsck                                       verify stored chunks
       vitals import-host-telemetry DIR                  import host-telemetry archives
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
}

fn fail(e: std::io::Error) -> ! {
    if e.kind() != std::io::ErrorKind::InvalidInput {
        elog!("{e}");
    }
    exit(1);
}

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    let args = Args { list: argv[1..].to_vec() };
    if args.flag("-h") || args.flag("--help") {
        print!("{USAGE}");
        return;
    }
    if args.flag("-V") || args.flag("--version") {
        println!("vitals {} (vitals-rs)", daemon::VERSION);
        return;
    }
    // reject unknown options rather than ignoring them (an unknown flag used
    // to fall through to the TUI, which then ran without a terminal)
    {
        const WITH_VALUE: [&str; 17] = ["--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--metrics", "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--until", "--zoom", "-n"];
        const FLAGS: [&str; 5] = ["--jobs", "--json", "--wall", "--csv", "--fleet"];
        let mut i = 0;
        while i < args.list.len() {
            let x = &args.list[i];
            i += 1;
            if x.len() < 2 || !x.starts_with('-') {
                continue;
            }
            let name = x.split_once('=').map_or(x.as_str(), |(n, _)| n);
            if WITH_VALUE.contains(&name) {
                if name.len() == x.len() {
                    i += 1; // skip its value
                }
                continue;
            }
            if !FLAGS.contains(&x.as_str()) {
                eprint!("vitals: unknown option {x}\n\n{USAGE}");
                exit(2);
            }
        }
    }
    let mut cfg = match config::load(args.opt("--config")) {
        Ok(c) => c,
        Err(e) => {
            elog!("config: {e}");
            exit(2);
        }
    };
    if let Some(d) = args.opt("--data") {
        cfg.data_dir = d.into();
    }
    if let Some(s) = args.opt("--socket") {
        cfg.socket = s.into();
    }
    if let Some(s) = args.opt("--interval") {
        // 0 would divide by zero (slots per chunk); as in config.toml, 1..3600
        cfg.interval = s.parse().unwrap_or(cfg.interval).clamp(1, 3600);
        cfg.tiers.raw.interval = cfg.interval;
    }
    let cmd = match argv.get(1) {
        Some(c) if !c.starts_with('-') => c.as_str(),
        _ => "tui",
    };
    let host = args.opt("--host");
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
            // (as C, Nim and Odin; Zig prints a raw error name, Z7)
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
            let dump = spec.map(|spec| tui::Dump {
                spec: spec.to_string(),
                zoom,
                jobs: args.flag("--jobs"),
                ansi: ansi.is_some(),
            });
            let opts = tui::Opts { style: args.opt("--style").map(str::to_string), fleet: args.flag("--fleet"), privacy: args.opt("--privacy").map_or(0, |v| v.parse::<u8>().unwrap_or(1).min(2)) };
            tui::main(&cfg, host, dump, opts)
        }
        "daemon" => {
            if daemon::main(&cfg).is_err() {
                exit(1);
            }
            Ok(())
        }
        "summary" => report::summary(&cfg, host, args.opt("--since"), args.flag("--json")),
        "jobs" => report::jobs(&cfg, host, args.opt("--since"), args.opt("--by"), args.flag("--json")),
        "export" => report::export_csv(
            &cfg,
            host,
            args.opt("--since"),
            args.opt("--until"),
            args.opt("--step"),
            args.opt("--metrics"),
            args.flag("--wall"),
        ),
        "import-host-telemetry" => match argv.get(2) {
            Some(d) if !d.starts_with('-') => import::run(&cfg, d),
            _ => {
                elog!("usage: vitals-rs import-host-telemetry DIR [--data DIR]");
                exit(2);
            }
        },
        "chunk-stats" => status::chunk_stats(argv.get(2).map(String::as_str).unwrap_or("")),
        "bench-sample" => status::bench_sample(&args),
        "bench-jobs" => status::bench_jobs(&cfg, &args),
        "fuzz-chunks" => status::fuzz_chunks(&args),
        "recode" => status::recode(argv.get(2).map(String::as_str).unwrap_or(""), argv.get(3).map(String::as_str).unwrap_or("")),
        "status" => status::status(&cfg),
        "fsck" => match status::fsck(&cfg) {
            Ok(0) => Ok(()),
            Ok(_) => exit(1),
            Err(e) => Err(e),
        },
        _ => {
            eprint!("vitals: unknown command '{cmd}'\n\n{USAGE}");
            exit(2);
        }
    };
    if let Err(e) = res {
        fail(e);
    }
}
