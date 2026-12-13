//! Print a host's CPU, memory, GPUs, home filesystem and power once a
//! second, with bedside-client's typed readings.
//!
//! ```text
//! cargo run --example remote_viewer -p bedside-client -- HOST[:PORT] [--token file:PATH|env:VAR] [-n COUNT]
//! cargo run --example remote_viewer -p bedside-client -- /run/user/1000/bedside.sock
//! cargo run --example remote_viewer -p bedside-client -- --ssh HOST [--ssh-shell auto|posix|cmd|powershell] [--ssh-bin PATH]
//! ```
//!
//! HOST is a daemon's TCP listener (`[api] listen`), or the path of the
//! local daemon's socket. A daemon with `[api] auth = "required"` needs a
//! token: the `NAME SECRET` line `bedside token add NAME` printed on that
//! host, in a file of mode 0600 (`--token file:PATH`) or a variable
//! (`--token env:VAR`). `--ssh HOST` runs `bedside connect --stdio` on
//! HOST over ssh instead (`transport::ssh_command`) and needs neither a
//! listener nor a token. A failure says what to do about it
//! (`ConnError::failure`): bedside not installed there, its daemon not
//! running, ssh failing.
//!
//! It looks once a second on its own clock, as a UI would, and shows the
//! newest sample that arrived meanwhile, or waits for the next one
//! (`Subscription::latest_or_wait`).
use bedside_client::{Client, ConnError, Failure, Info, Sample, series, transport};
use std::process::exit;
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut addr, mut token, mut count, mut ssh) = (None, None, u64::MAX, false);
    let mut ssh_opts = transport::SshOptions::default();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--token" => token = args.next(),
            "--ssh" => ssh = true,
            "--ssh-shell" => {
                let v = args.next().unwrap_or_else(|| usage(2));
                ssh_opts.shell = if v.eq_ignore_ascii_case("auto") {
                    None
                } else {
                    Some(v.parse().unwrap_or_else(|e| {
                        eprintln!("{e}");
                        exit(2)
                    }))
                };
            }
            "--ssh-bin" => ssh_opts.binary = Some(args.next().unwrap_or_else(|| usage(2))),
            "-n" => count = args.next().and_then(|n| n.parse().ok()).unwrap_or(u64::MAX),
            "-h" | "--help" => usage(0),
            _ if addr.is_none() => addr = Some(a),
            _ => usage(2),
        }
    }
    let Some(addr) = addr else { usage(2) };

    let client = if ssh { Client::over_ssh_with(&addr, &ssh_opts) } else { Client::open(&addr, token.as_deref()) };
    let mut client = client.unwrap_or_else(|e| fail(&addr, e));
    let info = client.info().unwrap_or_else(|e| fail(&addr, e));
    let every = info.interval_duration().unwrap_or(Duration::from_secs(1));
    println!(
        "{} ({} {} cores, {:?}, bedside {}, sampling every {every:?})",
        info.host().unwrap_or(&addr),
        info.cpu_model().unwrap_or("CPU"),
        info.cores().map_or("?".into(), |c| c.logical.to_string()),
        info.os(),
        info.get("version").unwrap_or("?"),
    );
    for g in info.gpus() {
        println!("  GPU {}: {} ({:?})", g.prefix, g.name, g.vendor);
    }
    let home = info.home_filesystem();

    // a sample comes every interval: a host silent for two intervals and a
    // second (Subscription::sample_wait) is gone
    let mut live = client.subscribe().unwrap_or_else(|e| fail(&addr, e.into()));
    let silent = live.sample_wait();
    let mut shown = 0;
    let tick = Duration::from_secs(1);
    let mut next_tick = Instant::now();
    while shown < count {
        match live.latest_or_wait(silent) {
            Ok(s) => {
                let home = home.as_ref().and_then(|h| s.fs(&h.label)).map_or("-".into(), |f| format!("{:.1} GiB free", f.avail / 1024.0));
                println!("{}  cpu {}  mem {}  home {home}  power {}{}", clock(s.time()), pct(s.cpu()), mem(&s), watts(power(&s, &info)), gpus(&s, &info));
                shown += 1;
            }
            Err(e) => fail(&addr, e),
        }
        // the program's own schedule: whatever else it does, once a second
        next_tick += tick;
        std::thread::sleep(next_tick.saturating_duration_since(Instant::now()));
    }
}

/// Whole-machine power as bedside's cost figures take it: a smart plug,
/// else the Mac's own reading, else the parts it measures.
fn power(s: &Sample, info: &Info) -> Option<f64> {
    if let Some(w) = s.get(series::P_WALL).or_else(|| s.get(series::P_SYS)) {
        return Some(w);
    }
    if let Some(w) = s.get(series::P_APU) {
        return Some(w);
    }
    let apple: Vec<f64> = [series::P_CPU, series::P_GPU, series::P_ANE, series::P_DRAM].iter().filter_map(|n| s.get(n)).collect();
    if !apple.is_empty() {
        return Some(apple.iter().sum());
    }
    // RAPL package plus the GPUs' own power, whatever their vendor
    let gpus: f64 = s.gpus(info).iter().filter_map(|(_, r)| r.power).sum();
    let pkg = s.get(series::P_PKG);
    if pkg.is_none() && gpus == 0.0 { None } else { Some(pkg.unwrap_or(0.0) + gpus) }
}

fn mem(s: &Sample) -> String {
    match s.memory() {
        Some(m) if m.total > 0.0 => format!("{:.1}/{:.1} GiB ({:>3.0}%)", m.used / 1024.0, m.total / 1024.0, 100.0 * m.used / m.total),
        Some(m) => format!("{:.1} GiB", m.used / 1024.0),
        None => "-".into(),
    }
}

/// Each GPU's use and memory, the same for every vendor.
fn gpus(s: &Sample, info: &Info) -> String {
    let mut out = String::new();
    for (g, r) in s.gpus(info) {
        out += &format!("  {} {}", g.prefix, pct(r.usage));
        if let (Some(u), Some(t)) = (r.mem_used, r.mem_total) {
            out += &format!(" {:.1}/{:.1} GiB", u / 1024.0, t / 1024.0);
        }
    }
    out
}

fn pct(v: Option<f64>) -> String {
    v.map_or("   -  ".into(), |v| format!("{v:5.1}%"))
}

fn watts(v: Option<f64>) -> String {
    v.map_or("-".into(), |v| format!("{v:.1} W"))
}

/// HH:MM:SS UTC.
fn clock(t: i64) -> String {
    let d = t.rem_euclid(86400);
    format!("{:02}:{:02}:{:02}Z", d / 3600, d / 60 % 60, d % 60)
}

/// Print the error and its causes ("auth failed: token rejected (...)").
fn fail(addr: &str, e: ConnError) -> ! {
    let mut msg = e.to_string();
    let mut cause = std::error::Error::source(&e);
    while let Some(c) = cause {
        msg = format!("{msg}: {c}");
        cause = c.source();
    }
    let hint = match e.failure() {
        Failure::NotInstalled => " (is bedside installed there?)",
        Failure::NoDaemon => " (no bedside daemon runs there: `bedside service enable`)",
        Failure::Transport => " (the connection failed: check ssh or the network)",
        Failure::Auth => " (check the token)",
        _ => "",
    };
    eprintln!("{addr}: {msg}{hint}");
    exit(1)
}

fn usage(code: i32) -> ! {
    eprintln!("usage: remote_viewer HOST[:PORT]|SOCKET [--token file:PATH|env:VAR] [-n COUNT]");
    eprintln!("       remote_viewer --ssh HOST [--ssh-shell auto|posix|cmd|powershell] [--ssh-bin PATH] [-n COUNT]");
    exit(code)
}
