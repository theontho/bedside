//! Print a host's CPU, memory and power once a second.
//!
//! ```text
//! cargo run --example remote_viewer -p bedside-client -- HOST[:PORT] [--token file:PATH|env:VAR] [-n COUNT]
//! cargo run --example remote_viewer -p bedside-client -- /run/user/1000/bedside.sock
//! cargo run --example remote_viewer -p bedside-client -- --ssh HOST
//! ```
//!
//! HOST is a daemon's TCP listener (`[api] listen`), or the path of the
//! local daemon's socket. A daemon with `[api] auth = "required"` needs a
//! token: the `NAME SECRET` line `bedside token add NAME` printed on that
//! host, in a file of mode 0600 (`--token file:PATH`) or a variable
//! (`--token env:VAR`). `--ssh HOST` runs `ssh HOST bedside connect
//! --stdio` instead and needs neither a listener nor a token.
//!
//! It looks once a second on its own clock, as a UI would, and shows the
//! newest sample that arrived meanwhile, or waits for the next one
//! (`Subscription::latest_or_wait`).
use bedside_client::{Client, ConnError, Sample};
use std::process::{Command, exit};
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut addr, mut token, mut count, mut ssh) = (None, None, u64::MAX, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--token" => token = args.next(),
            "--ssh" => ssh = true,
            "-n" => count = args.next().and_then(|n| n.parse().ok()).unwrap_or(u64::MAX),
            "-h" | "--help" => usage(0),
            _ if addr.is_none() => addr = Some(a),
            _ => usage(2),
        }
    }
    let Some(addr) = addr else { usage(2) };

    let client = if ssh {
        let mut cmd = Command::new("ssh");
        cmd.args([addr.as_str(), "bedside", "connect", "--stdio"]);
        Client::over_command(cmd)
    } else {
        Client::open(&addr, token.as_deref())
    };
    let mut client = client.unwrap_or_else(|e| fail(&addr, e));
    let info = client.info().unwrap_or_else(|e| fail(&addr, e));
    println!(
        "{} ({} {} cores, bedside {}, sampling every {} s)",
        info.host().unwrap_or(&addr),
        info.get("cpu").unwrap_or("CPU"),
        info.get("cores").unwrap_or("?"),
        info.get("version").unwrap_or("?"),
        info.interval().unwrap_or(1.0),
    );

    // a sample comes every interval: a host silent for much longer than
    // that is gone
    let every = info.interval().unwrap_or(1.0).clamp(1.0, 3600.0);
    let silent = Duration::from_secs_f64(every * 2.0 + 5.0);
    let mut live = client.subscribe().unwrap_or_else(|e| fail(&addr, e));
    let mut shown = 0;
    let tick = Duration::from_secs(1);
    let mut next_tick = Instant::now();
    while shown < count {
        match live.latest_or_wait(Some(silent)) {
            Ok(s) => {
                println!("{}  cpu {}  mem {}  power {}", clock(s.time()), pct(s.get("cpu")), mem(&s), watts(power(&s)));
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
fn power(s: &Sample) -> Option<f64> {
    if let Some(w) = s.get("p.wall").or_else(|| s.get("p.sys")) {
        return Some(w);
    }
    if let Some(w) = s.get("p.apu") {
        return Some(w);
    }
    let apple: Vec<f64> = ["p.cpu", "p.gpu", "p.ane", "p.dram"].iter().filter_map(|n| s.get(n)).collect();
    if !apple.is_empty() {
        return Some(apple.iter().sum());
    }
    // RAPL package plus discrete GPUs (NVIDIA gN.pw, AMD aN.pw)
    let gpus: f64 = s.iter().filter(|(n, _)| n.ends_with(".pw") && (n.starts_with('g') || n.starts_with('a'))).filter_map(|(_, v)| v).sum();
    let pkg = s.get("p.pkg");
    if pkg.is_none() && gpus == 0.0 { None } else { Some(pkg.unwrap_or(0.0) + gpus) }
}

fn mem(s: &Sample) -> String {
    match (s.get("mem.used"), s.get("mem.total")) {
        (Some(u), Some(t)) if t > 0.0 => format!("{:.1}/{:.1} GiB ({:>3.0}%)", u / 1024.0, t / 1024.0, 100.0 * u / t),
        (Some(u), _) => format!("{:.1} GiB", u / 1024.0),
        _ => "-".into(),
    }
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
    eprintln!("{addr}: {msg}");
    exit(1)
}

fn usage(code: i32) -> ! {
    eprintln!("usage: remote_viewer HOST[:PORT]|SOCKET [--token file:PATH|env:VAR] [-n COUNT]");
    eprintln!("       remote_viewer --ssh HOST [-n COUNT]");
    exit(code)
}
