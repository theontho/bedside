//! Optional macOS privileged read-only helper (`bedside macos-helper`),
//! designed to run as an opt-in root LaunchDaemon alongside the unprivileged
//! `bedside daemon` (same narrow pattern as Linux's `bedside-read`).
//!
//! When running, the helper listens on `/var/run/bedside-helper.sock` (mode
//! `0600`, the peer's user verified via `getpeereid`) and serves only these
//! read-only queries:
//! - `V\n` -> version/health check (`ok 2\n\n`, [`HELPER_VERSION`]); the
//!   client asks once per connection and treats a helper of another
//!   version as absent
//! - `C\n` -> capabilities list (`P,M,W,R,T,S,E,I,H,EA,bundle,threads\n\n`,
//!   [`HELPER_CAPS`]); older v2 helpers answer `err unknown\n\n` so the
//!   daemon can surface a stale-helper warning without breaking compatibility
//! - `P\n` -> all-UID process rusage snapshot (`proc_pid_rusage` v6/v4,
//!   plus optional 8th column `threads` from `PROC_PIDTASKINFO`)
//! - `M <0|1> <pid1,pid2,...>\n` -> metadata (`proc_name`, `BsdShortInfo`,
//!   optional `KERN_PROCARGS2`) for up to 500 PIDs
//! - `I <pid>\n` -> numeric process detail card (`idle_wakeups`, `resident`,
//!   `footprint`, `threads`, `csw`, `fds`/`files`/`sockets`/`pipes`) for any PID
//! - `H <pid>\n` -> thread list (`tid`, `state`, `cpu_ns`, `name`) for any PID
//! - `W\n` -> rate-limited Wi-Fi PHY snapshot from `/usr/bin/wdutil info`
//! - `R\n` -> rate-limited Apple Silicon power rails from `/usr/bin/powermetrics`
//!   (CPU/GPU/ANE/DRAM watts; lazily started, stops when idle)
//! - `T\n` -> kernel TCP statistics (`net.inet.tcp.stats` + `pcblist`:
//!   established connections, retransmits, active/passive opens)
//! - `S\n` -> listening TCP and unconnected UDP sockets of every process
//!   (libproc `PROC_PIDFDSOCKETINFO`; `crate::listening`)
//! - `E <pid1,pid2,...> NAME...\n` -> the named environment variables
//!   (`KERN_PROCARGS2`) of up to 200 PIDs, only of processes of the
//!   client's own user (any for a root client): the kernel no longer shows
//!   a user its own processes' environments unprivileged, and another
//!   user's could hold secrets their `ps` never showed
//! - `EA <pid>\n` -> full environment of one own-UID process (`--allow-env`
//!   only, same peer-UID and PID-reuse check as `E`)
//!
//! When the helper is not installed or unreachable, `bedside` falls back
//! silently to its unprivileged macOS collectors.
// the protocol's parsers and constants are built everywhere (and tested
// everywhere), but only macOS uses them
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
use std::collections::HashMap;
use std::fmt::Write as _;

pub const DEFAULT_SOCK: &str = "/var/run/bedside-helper.sock";
/// The helper's protocol version, in its `V` answer: 2 since bedside
/// 0.4.0 (every query above).
pub const HELPER_VERSION: u32 = 2;
/// Capabilities advertised by the helper's `C\n` query so the daemon can detect
/// an older v2 helper missing newer queries or columns (`T`, `R`, `bundle`, `threads`).
pub const HELPER_CAPS: &str = "P,M,W,R,T,S,E,I,H,EA,bundle,threads";
pub const MAX_META_PIDS: usize = 500;
/// Longest answer the client reads.
const MAX_RESP: usize = 2 << 20;

/// Whether nobody but root can change the program at `bin` or put another in
/// its place: the file, every directory above it, and the same of what the
/// path resolves to belong to root and are not writable by a group or
/// everyone. Err says which is not. (What root runs from anywhere else, any
/// process of the user who can write there can replace.)
#[cfg(unix)]
pub fn check_root_owned(bin: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let real = std::fs::canonicalize(bin).map_err(|e| format!("{}: {e}", bin.display()))?;
    for p in bin.ancestors().chain(real.ancestors()).filter(|p| !p.as_os_str().is_empty()) {
        let m = std::fs::symlink_metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
        if m.uid() != 0 {
            return Err(format!("{} belongs to uid {}, not root", p.display(), m.uid()));
        }
        // (a symbolic link's own mode means nothing)
        if m.mode() & 0o022 != 0 && !m.is_symlink() {
            return Err(format!("{} can be written by others than root (mode {:o})", p.display(), m.mode() & 0o7777));
        }
    }
    Ok(())
}

/// Resolve the helper socket path (`BEDSIDE_HELPER_SOCK` or `DEFAULT_SOCK`).
pub fn socket_path() -> String {
    crate::sys::getenv("BEDSIDE_HELPER_SOCK").filter(|s| !s.is_empty()).unwrap_or_else(|| DEFAULT_SOCK.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcRow {
    pub pid: i32,
    pub start: u64,
    pub cpu_ns: u64,
    pub mem: u64,
    pub rd: u64,
    pub wr: u64,
    pub energy_nj: Option<u64>,
    /// Live thread count from `PROC_PIDTASKINFO` (`0` when absent/older helper).
    pub threads: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaRow {
    pub pid: i32,
    pub uid: u32,
    pub ppid: i32,
    pub state: char,
    pub name: String,
    pub args: String,
    pub bundle: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WifiInfo {
    pub rssi: Option<i32>,
    pub noise: Option<i32>,
    pub tx_rate: Option<f64>,
    pub cca: Option<i32>,
    pub channel: String,
}

/// Privileged Apple Silicon power readings from `/usr/bin/powermetrics`
/// (`com.apple.private.pmgr.nrg.reporting`): watts for CPU, GPU, ANE, and
/// DRAM when reported.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PowerInfo {
    pub cpu_w: Option<f64>,
    pub gpu_w: Option<f64>,
    pub ane_w: Option<f64>,
    pub dram_w: Option<f64>,
}

impl PowerInfo {
    pub fn is_empty(&self) -> bool {
        self.cpu_w.is_none() && self.gpu_w.is_none() && self.ane_w.is_none() && self.dram_w.is_none()
    }
}

/// Kernel TCP statistics vended by the helper's `T` query (cumulative counters
/// plus live established socket count).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpInfo {
    pub estab: u64,
    pub retrans: u64,
    pub active: u64,
    pub passive: u64,
}

/// Numeric detail-card counters for one PID from the helper's `I <pid>` query
/// (no file paths or secrets).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InspectInfo {
    pub idle_wakeups: Option<u64>,
    pub resident: Option<u64>,
    pub footprint: Option<u64>,
    pub threads: Option<u32>,
    pub csw: Option<u64>,
    pub fds: Option<usize>,
    pub files: usize,
    pub sockets: usize,
    pub pipes: usize,
}

/// One thread row from the helper's `H <pid>` query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadRow {
    pub tid: u64,
    pub state: String,
    pub cpu_ns: u64,
    pub name: String,
}

// ---------------------------------------------------------------- wire format

pub use crate::sensors::field as sanitize_field;

pub fn format_proc_row(out: &mut String, r: &ProcRow) {
    if r.threads > 0 {
        let _ = writeln!(out, "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}", r.pid, r.start, r.cpu_ns, r.mem, r.rd, r.wr, r.energy_nj.unwrap_or(0), r.threads);
    } else {
        let _ = writeln!(out, "{}\t{}\t{}\t{}\t{}\t{}\t{}", r.pid, r.start, r.cpu_ns, r.mem, r.rd, r.wr, r.energy_nj.unwrap_or(0));
    }
}

pub fn parse_procs_response(text: &str) -> (Vec<ProcRow>, usize) {
    let mut rows = Vec::new();
    let mut unreadable = 0usize;
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        if let Some(rest) = line.strip_prefix("unreadable\t") {
            unreadable = rest.trim().parse().unwrap_or(0);
            continue;
        }
        let mut f = line.split('\t');
        let (Some(pid), Some(start), Some(cpu_ns), Some(mem), Some(rd), Some(wr), Some(en)) = (
            f.next().and_then(|s| s.parse::<i32>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
            f.next().and_then(|s| s.parse::<u64>().ok()),
        ) else {
            continue;
        };
        let threads = f.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        rows.push(ProcRow { pid, start, cpu_ns, mem, rd, wr, energy_nj: (en > 0).then_some(en), threads });
    }
    (rows, unreadable)
}

/// Parse a `C\n` helper capability answer; returns `None` when the helper is an
/// older v2 binary that answers `err unknown` or empty.
pub fn parse_caps_response(text: &str) -> Option<Vec<&str>> {
    let line = text.lines().next()?.trim();
    if line.is_empty() || line.starts_with("err ") {
        return None;
    }
    let caps: Vec<&str> = line.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    (!caps.is_empty()).then_some(caps)
}

/// True when the helper's `C\n` answer is missing any capability of [`HELPER_CAPS`].
pub fn caps_are_stale(text: &str) -> bool {
    let Some(got) = parse_caps_response(text) else { return true };
    HELPER_CAPS.split(',').any(|want| !got.contains(&want))
}

pub fn format_meta_row(out: &mut String, r: &MetaRow) {
    let st = if r.state == '\0' { '-' } else { r.state };
    let _ = write!(out, "{}\t{}\t{}\t{st}\t", r.pid, r.uid, r.ppid);
    sanitize_field(out, &r.name);
    out.push('\t');
    sanitize_field(out, &r.args);
    if !r.bundle.is_empty() {
        out.push('\t');
        sanitize_field(out, &r.bundle);
    }
    out.push('\n');
}

/// Most pids in one `E` query: with the most names the protocol allows it
/// stays under the helper's 8 KiB request line.
pub const MAX_ENV_PIDS: usize = 200;

/// One row of the `E` answer: `pid`, a tab, the `env` column of a `T` row.
pub fn format_env_row(out: &mut String, pid: i32, env: &[(String, String)]) {
    let _ = write!(out, "{pid}\t");
    bedside_proto::listening::write_env(out, env);
    out.push('\n');
}

/// The pids of a request's comma-separated list: at most `max`, none that
/// is not a process.
fn parse_pids(list: &str, max: usize) -> Vec<i32> {
    list.split(',').take(max).filter_map(|t| t.trim().parse().ok()).filter(|&p| p > 0).collect()
}

/// An `M` request after its letter: whether command lines are wanted, the
/// pids.
pub fn parse_meta_request(rest: &str) -> (bool, Vec<i32>) {
    let (args, pids) = rest.split_once(' ').unwrap_or((rest, ""));
    (args == "1", parse_pids(pids, MAX_META_PIDS))
}

/// An `E` request after its letter: the pids, the variables' names.
pub fn parse_env_request(rest: &str) -> (Vec<i32>, Vec<String>) {
    use bedside_proto::listening::{MAX_ENV_NAMES, valid_env_name};
    let mut parts = rest.split(' ');
    let pids = parse_pids(parts.next().unwrap_or(""), MAX_ENV_PIDS);
    (pids, parts.filter(|n| valid_env_name(n)).take(MAX_ENV_NAMES).map(str::to_string).collect())
}

/// Environment variables by pid (the `E` answer).
pub type Envs = HashMap<i32, Vec<(String, String)>>;

/// The `E` answer: pid → the variables it has; None when it is not one
/// (an error). A pid the helper could not
/// read, or would not, has no row.
pub fn parse_env_response(text: &str) -> Option<Envs> {
    if text.starts_with("err ") {
        return None;
    }
    let mut m = HashMap::new();
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        let Some((pid, env)) = line.split_once('\t') else { continue };
        let Ok(pid) = pid.parse::<i32>() else { continue };
        m.insert(pid, bedside_proto::listening::parse_env(env));
    }
    Some(m)
}

/// Pids per `E` query such that the answer, at its largest (every name
/// set, every value at its longest and every byte percent-encoded), stays
/// under the client's limit on an answer.
pub fn env_chunk(names: &[String]) -> usize {
    let per_pid: usize =
        16 + names.iter().take(bedside_proto::listening::MAX_ENV_NAMES).map(|n| n.len() + 2 + 3 * bedside_proto::listening::MAX_ENV_VALUE).sum::<usize>();
    ((MAX_RESP - 4096) / per_pid).clamp(1, MAX_ENV_PIDS)
}

/// The `E` request line: `E <pid,pid,...> <NAME> <NAME> ...`.
pub fn env_request(pids: &[i32], names: &[String]) -> String {
    let mut req = String::from("E ");
    for (i, pid) in pids.iter().take(MAX_ENV_PIDS).enumerate() {
        if i > 0 {
            req.push(',');
        }
        let _ = write!(req, "{pid}");
    }
    for n in names.iter().filter(|n| bedside_proto::listening::valid_env_name(n)).take(bedside_proto::listening::MAX_ENV_NAMES) {
        req.push(' ');
        req.push_str(n);
    }
    req.push('\n');
    req
}

pub fn parse_meta_response(text: &str) -> Vec<MetaRow> {
    let mut rows = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        let mut f = line.split('\t');
        let (Some(pid), Some(uid), Some(ppid)) =
            (f.next().and_then(|s| s.parse::<i32>().ok()), f.next().and_then(|s| s.parse::<u32>().ok()), f.next().and_then(|s| s.parse::<i32>().ok()))
        else {
            continue;
        };
        let state = f.next().and_then(|s| s.chars().next()).filter(|&c| c != '-').unwrap_or('\0');
        let name = f.next().unwrap_or("").to_string();
        let args = f.next().unwrap_or("").to_string();
        let bundle = f.next().unwrap_or("").to_string();
        rows.push(MetaRow { pid, uid, ppid, state, name, args, bundle });
    }
    rows
}

/// Parse `/usr/bin/wdutil info` stdout (WIFI section) for PHY metrics.
pub fn parse_wdutil_info(text: &str) -> WifiInfo {
    let mut w = WifiInfo::default();
    let mut phy_mode = "";
    let mut in_wifi = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("----") {
            continue;
        }
        if line == "WIFI" {
            in_wifi = true;
            continue;
        }
        if in_wifi && !raw.starts_with(' ') && !raw.starts_with('\t') && line.chars().all(|c| c.is_ascii_uppercase() || c == ' ' || c == '/') {
            break;
        }
        if !in_wifi {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let k = k.trim();
        let v = v.trim();
        let first_num = |s: &str| s.split_whitespace().next().and_then(|t| t.parse::<f64>().ok()).filter(|x| x.is_finite());
        match k {
            "RSSI" => w.rssi = first_num(v).map(|x| x.round() as i32),
            "Noise" => w.noise = first_num(v).map(|x| x.round() as i32),
            "Tx Rate" => w.tx_rate = first_num(v),
            "CCA" => {
                w.cca =
                    v.split_whitespace().next().and_then(|t| t.trim_end_matches('%').parse::<f64>().ok()).filter(|x| x.is_finite()).map(|x| x.round() as i32);
            }
            "Channel" => w.channel = v.to_string(),
            "PHY Mode" => {
                phy_mode = match v.to_ascii_lowercase().as_str() {
                    "11be" | "802.11be" => "be",
                    "11ax" | "802.11ax" => "ax",
                    "11ac" | "802.11ac" => "ac",
                    "11n" | "802.11n" => "n",
                    "11g" | "802.11g" => "g",
                    "11a" | "802.11a" => "a",
                    "11b" | "802.11b" => "b",
                    _ => "",
                };
            }
            _ => {}
        }
    }
    if !w.channel.is_empty() && !phy_mode.is_empty() && !w.channel.contains(' ') {
        w.channel.push(' ');
        w.channel.push_str(phy_mode);
    }
    w
}

pub fn format_wifi(out: &mut String, w: &WifiInfo) {
    if let Some(v) = w.rssi {
        let _ = writeln!(out, "rssi={v}");
    }
    if let Some(v) = w.noise {
        let _ = writeln!(out, "noise={v}");
    }
    if let Some(v) = w.tx_rate {
        let _ = writeln!(out, "tx_rate={v:.1}");
    }
    if let Some(v) = w.cca {
        let _ = writeln!(out, "cca={v}");
    }
    if !w.channel.is_empty() {
        out.push_str("channel=");
        sanitize_field(out, &w.channel);
        out.push('\n');
    }
}

pub fn parse_wifi_response(text: &str) -> WifiInfo {
    let mut w = WifiInfo::default();
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "rssi" => w.rssi = v.parse().ok(),
            "noise" => w.noise = v.parse().ok(),
            "tx_rate" => w.tx_rate = v.parse::<f64>().ok().filter(|x| x.is_finite()),
            "cca" => w.cca = v.parse().ok(),
            "channel" => w.channel = v.to_string(),
            _ => {}
        }
    }
    w
}

/// Parse one power line such as `"CPU Power: 174 mW"` or `"ANE Power: 1.2 W"`
/// into watts. Returns `None` for non-numeric, negative, or implausible values.
fn parse_pm_watts(val: &str) -> Option<f64> {
    let mut parts = val.split_whitespace();
    let num: f64 = parts.next()?.parse().ok()?;
    let unit = parts.next().unwrap_or("mW");
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    let w = match unit {
        "mW" => num / 1000.0,
        "W" => num,
        "uW" => num / 1_000_000.0,
        _ => return None,
    };
    (w < 500.0).then_some(w)
}

/// Update `p` with a single line of `/usr/bin/powermetrics` text output.
/// Returns `true` when the line closes a sample block (`Combined Power ...`).
pub fn apply_powermetrics_line(p: &mut PowerInfo, raw: &str) -> bool {
    let line = raw.trim();
    if let Some(v) = line.strip_prefix("CPU Power:") {
        p.cpu_w = parse_pm_watts(v);
    } else if let Some(v) = line.strip_prefix("GPU Power:") {
        p.gpu_w = parse_pm_watts(v);
    } else if let Some(v) = line.strip_prefix("ANE Power:") {
        p.ane_w = parse_pm_watts(v);
    } else if let Some(v) = line.strip_prefix("DRAM Power:") {
        p.dram_w = parse_pm_watts(v);
    } else if line.starts_with("Combined Power") {
        return true;
    }
    false
}

/// Parse a complete `/usr/bin/powermetrics` text sample into [`PowerInfo`].
#[cfg(test)]
pub fn parse_powermetrics_sample(text: &str) -> PowerInfo {
    let mut p = PowerInfo::default();
    for line in text.lines() {
        apply_powermetrics_line(&mut p, line);
    }
    p
}

pub fn format_power(out: &mut String, p: &PowerInfo) {
    if let Some(v) = p.cpu_w {
        let _ = writeln!(out, "cpu_w={v:.3}");
    }
    if let Some(v) = p.gpu_w {
        let _ = writeln!(out, "gpu_w={v:.3}");
    }
    if let Some(v) = p.ane_w {
        let _ = writeln!(out, "ane_w={v:.3}");
    }
    if let Some(v) = p.dram_w {
        let _ = writeln!(out, "dram_w={v:.3}");
    }
}

/// Parse an `R` helper answer; returns `None` if the helper rejected the query
/// (for example an older v2 helper answering `err unknown`).
pub fn parse_power_response(text: &str) -> Option<PowerInfo> {
    if text.starts_with("err ") {
        return None;
    }
    let mut p = PowerInfo::default();
    let ok_w = |v: &str| v.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0 && *x < 500.0);
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "cpu_w" => p.cpu_w = ok_w(v),
            "gpu_w" => p.gpu_w = ok_w(v),
            "ane_w" => p.ane_w = ok_w(v),
            "dram_w" => p.dram_w = ok_w(v),
            _ => {}
        }
    }
    Some(p)
}

pub fn format_tcp(out: &mut String, t: &TcpInfo) {
    let _ = writeln!(out, "estab={}\nretrans={}\nactive={}\npassive={}", t.estab, t.retrans, t.active, t.passive);
}

/// Parse a `T` helper answer; returns `None` if rejected (`err ...`) or empty.
pub fn parse_tcp_response(text: &str) -> Option<TcpInfo> {
    if text.starts_with("err ") {
        return None;
    }
    let mut t = TcpInfo::default();
    let mut any = false;
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let Ok(n) = v.parse::<u64>() else { continue };
        match k {
            "estab" => {
                t.estab = n;
                any = true;
            }
            "retrans" => {
                t.retrans = n;
                any = true;
            }
            "active" => {
                t.active = n;
                any = true;
            }
            "passive" => {
                t.passive = n;
                any = true;
            }
            _ => {}
        }
    }
    any.then_some(t)
}

pub fn format_inspect(out: &mut String, d: &InspectInfo) {
    if let Some(v) = d.idle_wakeups {
        let _ = writeln!(out, "idle_wakeups={v}");
    }
    if let Some(v) = d.resident {
        let _ = writeln!(out, "resident={v}");
    }
    if let Some(v) = d.footprint {
        let _ = writeln!(out, "footprint={v}");
    }
    if let Some(v) = d.threads {
        let _ = writeln!(out, "threads={v}");
    }
    if let Some(v) = d.csw {
        let _ = writeln!(out, "csw={v}");
    }
    if let Some(v) = d.fds {
        let _ = writeln!(out, "fds={v}");
        let _ = writeln!(out, "files={}", d.files);
        let _ = writeln!(out, "sockets={}", d.sockets);
        let _ = writeln!(out, "pipes={}", d.pipes);
    }
}

pub fn parse_inspect_response(text: &str) -> Option<InspectInfo> {
    if text.starts_with("err ") {
        return None;
    }
    let mut d = InspectInfo::default();
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "idle_wakeups" => d.idle_wakeups = v.parse().ok(),
            "resident" => d.resident = v.parse().ok(),
            "footprint" => d.footprint = v.parse().ok(),
            "threads" => d.threads = v.parse().ok(),
            "csw" => d.csw = v.parse().ok(),
            "fds" => d.fds = v.parse().ok(),
            "files" => d.files = v.parse().unwrap_or(0),
            "sockets" => d.sockets = v.parse().unwrap_or(0),
            "pipes" => d.pipes = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    let has_any = d.idle_wakeups.is_some() || d.resident.is_some() || d.footprint.is_some() || d.threads.is_some() || d.csw.is_some() || d.fds.is_some();
    has_any.then_some(d)
}

pub fn format_thread_row(out: &mut String, r: &ThreadRow) {
    let _ = write!(out, "{}\t", r.tid);
    sanitize_field(out, &r.state);
    let _ = write!(out, "\t{}\t", r.cpu_ns);
    sanitize_field(out, &r.name);
    out.push('\n');
}

pub fn parse_threads_response(text: &str) -> Option<Vec<ThreadRow>> {
    if text.starts_with("err ") {
        return None;
    }
    let mut rows = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        let mut f = line.split('\t');
        let (Some(tid), Some(state), Some(cpu_ns)) =
            (f.next().and_then(|s| s.parse::<u64>().ok()), f.next().map(str::to_string), f.next().and_then(|s| s.parse::<u64>().ok()))
        else {
            continue;
        };
        let name = f.next().unwrap_or("").to_string();
        rows.push(ThreadRow { tid, state, cpu_ns, name });
    }
    Some(rows)
}

/// Parse an `EA <pid>` full-environment answer:
/// - `Ok(lines)` on success (possibly empty)
/// - `Err(None)` when the helper rejected the command (`err unknown`, older helper)
/// - `Err(Some(msg))` for an actionable policy/access error (`--allow-env`, not own, gone)
pub fn parse_env_all_response(text: &str) -> Result<Vec<String>, Option<String>> {
    if let Some(rest) = text.strip_prefix("err ") {
        let msg = rest.lines().next().unwrap_or("").trim();
        return match msg {
            "unknown" => Err(None),
            "not own" => Err(Some("only for your own processes".into())),
            "gone" => Err(Some("the process has exited".into())),
            m if m.contains("--allow-env") => Err(Some("start macos-helper with --allow-env to inspect own-process environments".into())),
            m => Err(Some(m.to_string())),
        };
    }
    let lines: Vec<String> = text.split('\n').take_while(|l| !l.is_empty()).map(str::to_string).collect();
    Ok(lines)
}

// ---------------------------------------------------------------- macOS client & server

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::collect::darwin as d;
    use crate::sys;
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    static STOP: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_sig(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }

    const RECONNECT_NS: u64 = 4_000_000_000;
    /// The longest wait before a helper that does not answer is asked again.
    const HUNG_MAX_NS: u64 = 600_000_000_000;

    /// Persistent reconnecting client for the optional macOS helper.
    pub struct Client {
        path: String,
        stream: Option<UnixStream>,
        /// Incremented on every freshly established helper connection so
        /// callers can invalidate cached helper capabilities across reconnects.
        conn_gen: u64,
        last_try_ns: u64,
        /// how long after `last_try_ns` to connect again
        wait_ns: u64,
        active: bool,
        buf: Vec<u8>,
        /// a helper of another version was logged (once)
        version_logged: bool,
    }

    impl Client {
        pub fn new(path: String) -> Self {
            Client {
                path,
                stream: None,
                conn_gen: 0,
                last_try_ns: 0,
                wait_ns: RECONNECT_NS,
                active: false,
                buf: Vec::with_capacity(64 * 1024),
                version_logged: false,
            }
        }

        pub fn default_path() -> Self {
            Self::new(socket_path())
        }

        pub fn is_active(&self) -> bool {
            self.active
        }

        pub fn conn_gen(&self) -> u64 {
            self.conn_gen
        }

        fn ensure_conn(&mut self, timeout_ms: u64) -> bool {
            if self.stream.is_none() {
                let now = sys::mono_ns();
                if self.last_try_ns != 0 && now.saturating_sub(self.last_try_ns) < self.wait_ns {
                    return false;
                }
                self.last_try_ns = now;
                let Ok(mut s) = UnixStream::connect(&self.path) else {
                    return false;
                };
                // one version check a connection: a helper of another
                // version (installed by another bedside) is not used
                match helper_version(&mut s, timeout_ms) {
                    // no answer in time: try again later
                    Err(()) => {
                        self.hung();
                        return false;
                    }
                    Ok(Some(HELPER_VERSION)) => {}
                    Ok(v) => {
                        if !self.version_logged {
                            self.version_logged = true;
                            let v = v.map_or("no".to_string(), |v| v.to_string());
                            crate::elog!(
                                "macOS helper at {}: {v} version, not {HELPER_VERSION}; not used (copy this bedside over {}, then: sudo launchctl kickstart -k system/{})",
                                self.path,
                                crate::service::HELPER_BIN,
                                crate::service::HELPER_LABEL
                            );
                        }
                        return false;
                    }
                }
                self.stream = Some(s);
                self.conn_gen = self.conn_gen.wrapping_add(1).max(1);
            }
            if let Some(s) = self.stream.as_mut() {
                let _ = s.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
                let _ = s.set_write_timeout(Some(Duration::from_millis(timeout_ms)));
                true
            } else {
                false
            }
        }

        /// The helper did not answer in time: each time this happens it is
        /// left alone for twice as long, as the caller waits on the sampling
        /// thread.
        fn hung(&mut self) {
            self.stream = None;
            self.active = false;
            self.last_try_ns = sys::mono_ns();
            self.wait_ns = (self.wait_ns * 2).min(HUNG_MAX_NS);
        }

        /// Send one request line and read response lines up to the empty line `\n\n`
        /// (or a single `\n` for an empty body). `timeout_ms` bounds each
        /// wait for more of the answer, twice that the whole of it: one that
        /// trickles in must not hold up the caller (the sampling thread).
        fn call(&mut self, req: &[u8], timeout_ms: u64) -> Option<String> {
            for attempt in 0..2 {
                if !self.ensure_conn(timeout_ms) {
                    self.active = false;
                    return None;
                }
                let Some(s) = self.stream.as_mut() else {
                    self.active = false;
                    return None;
                };
                if s.write_all(req).is_err() {
                    self.stream = None;
                    if attempt == 0 {
                        self.last_try_ns = 0; // immediate one-shot reconnect on broken pipe
                        continue;
                    }
                    self.active = false;
                    return None;
                }
                self.buf.clear();
                let mut tmp = [0u8; 8192];
                let until = sys::mono_ns() + 2 * timeout_ms * 1_000_000;
                let ok = loop {
                    if sys::mono_ns() >= until {
                        self.hung();
                        return None;
                    }
                    match s.read(&mut tmp) {
                        Ok(0) => break false,
                        Ok(n) => {
                            self.buf.extend_from_slice(&tmp[..n]);
                            if self.buf == b"\n" || self.buf.ends_with(b"\n\n") {
                                break true;
                            }
                            if self.buf.len() > MAX_RESP {
                                break false;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        // silence: asking again would only double the wait
                        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                            self.hung();
                            return None;
                        }
                        Err(_) => break false,
                    }
                };
                if ok {
                    self.active = true;
                    self.wait_ns = RECONNECT_NS;
                    return Some(String::from_utf8_lossy(&self.buf).into_owned());
                }
                self.stream = None;
                if attempt == 0 {
                    self.last_try_ns = 0;
                    continue;
                }
            }
            self.active = false;
            None
        }

        pub fn ping(&mut self) -> bool {
            self.call(b"V\n", 250).is_some_and(|r| r.starts_with("ok "))
        }

        pub fn procs(&mut self) -> Option<(Vec<ProcRow>, usize)> {
            let text = self.call(b"P\n", 400)?;
            Some(parse_procs_response(&text))
        }

        pub fn meta(&mut self, pids: &[i32], want_args: bool) -> Option<Vec<MetaRow>> {
            if pids.is_empty() {
                return Some(Vec::new());
            }
            let mut req = String::with_capacity(pids.len() * 8 + 8);
            let _ = write!(req, "M {} ", usize::from(want_args));
            for (i, &pid) in pids.iter().take(MAX_META_PIDS).enumerate() {
                if i > 0 {
                    req.push(',');
                }
                let _ = write!(req, "{pid}");
            }
            req.push('\n');
            let text = self.call(req.as_bytes(), 400)?;
            Some(parse_meta_response(&text))
        }

        /// The variables `names` of each of `pids` that the helper would
        /// read: None without a helper (or from one that failed).
        pub fn env(&mut self, pids: &[i32], names: &[String]) -> Option<Envs> {
            let mut all = HashMap::new();
            for c in pids.chunks(env_chunk(names)) {
                let text = self.call(env_request(c, names).as_bytes(), 1000)?;
                all.extend(parse_env_response(&text)?);
            }
            Some(all)
        }

        /// Every process's listening sockets and the processes the helper
        /// could not read: None without a helper (or from one that failed).
        pub fn listening(&mut self) -> Option<(Vec<crate::listening::Sock>, u32)> {
            let text = self.call(b"S\n", 1000)?;
            crate::listening::parse_helper(&text)
        }

        pub fn wifi(&mut self) -> Option<WifiInfo> {
            let text = self.call(b"W\n", 1800)?;
            Some(parse_wifi_response(&text))
        }

        pub fn inspect(&mut self, pid: i32) -> Option<InspectInfo> {
            if pid <= 0 {
                return None;
            }
            let text = self.call(format!("I {pid}\n").as_bytes(), 400)?;
            parse_inspect_response(&text)
        }

        pub fn threads(&mut self, pid: i32) -> Option<Vec<ThreadRow>> {
            if pid <= 0 {
                return None;
            }
            let text = self.call(format!("H {pid}\n").as_bytes(), 800)?;
            parse_threads_response(&text)
        }

        pub fn env_all(&mut self, pid: i32) -> Option<Result<Vec<String>, String>> {
            if pid <= 0 {
                return None;
            }
            let text = self.call(format!("EA {pid}\n").as_bytes(), 800)?;
            match parse_env_all_response(&text) {
                Ok(v) => Some(Ok(v)),
                Err(Some(e)) => Some(Err(e)),
                Err(None) => None,
            }
        }
    }

    fn with_shared_client<T>(f: impl FnOnce(&mut Client) -> Option<T>) -> Option<T> {
        static SHARED: std::sync::OnceLock<std::sync::Mutex<Client>> = std::sync::OnceLock::new();
        let m = SHARED.get_or_init(|| {
            let mut c = Client::default_path();
            c.version_logged = true;
            std::sync::Mutex::new(c)
        });
        let mut guard = m.lock().ok()?;
        f(&mut guard)
    }

    /// Query numeric detail-card counters for `pid` from the optional helper.
    pub fn inspect_pid(pid: i32) -> Option<InspectInfo> {
        with_shared_client(|c| c.inspect(pid))
    }

    /// Query thread list for `pid` from the optional helper.
    pub fn pid_threads(pid: i32) -> Option<Vec<ThreadRow>> {
        with_shared_client(|c| c.threads(pid))
    }

    /// Query full environment of an own-UID `pid` from the optional helper
    /// (`--allow-env` only). Returns `None` when no helper supports `EA`.
    pub fn pid_env_all(pid: i32) -> Option<Result<Vec<String>, String>> {
        with_shared_client(|c| c.env_all(pid))
    }

    /// The version in the `V` answer on a fresh connection to the helper
    /// (Ok(None): an answer without one, as from a helper that closes the
    /// connection on `V`; Err: no answer in time).
    fn helper_version(s: &mut UnixStream, timeout_ms: u64) -> Result<Option<u32>, ()> {
        let _ = s.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
        let _ = s.set_write_timeout(Some(Duration::from_millis(timeout_ms)));
        s.write_all(b"V\n").map_err(|_| ())?;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 64];
        let until = sys::mono_ns() + 2 * timeout_ms * 1_000_000;
        while !buf.ends_with(b"\n\n") && buf != b"\n" && buf.len() < 256 {
            if sys::mono_ns() >= until {
                return Err(());
            }
            match s.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(()),
            }
        }
        Ok(std::str::from_utf8(&buf).ok().and_then(|t| t.trim_end().strip_prefix("ok ")?.parse().ok()))
    }

    /// The helper's Wi-Fi PHY readings, asked for on a thread of its own:
    /// the helper runs `wdutil info` for them, which takes half a second or
    /// more, and the sampling thread (the daemon's event loop, which also
    /// answers clients) must never wait for it. `latest` returns at once
    /// with what the thread last read; the thread starts at the first call
    /// and ends when the poller is dropped.
    pub struct WifiPoller {
        path: String,
        /// Initial value for `WifiShared::need_wifi` when the thread starts.
        /// Defaults to `true` so callers using `WifiPoller::new` directly poll
        /// `W\n`; `Mac::read_wifi_slow` disables `W\n` when unprivileged
        /// CoreWLAN + IOReport already supply complete Wi-Fi telemetry.
        need_wifi_init: bool,
        shared: Option<std::sync::Arc<WifiShared>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[derive(Default)]
    struct WifiShared {
        last: std::sync::Mutex<Option<WifiInfo>>,
        /// `(captured_mono_ns, stats)` of the latest successful `T` query.
        last_tcp: std::sync::Mutex<Option<(u64, TcpInfo)>>,
        /// IEEE 802.11 channel number from CoreWLAN (`<= 0` when unassociated),
        /// used by the unprivileged IOReport CCA fallback when helper lacks `cca`.
        cca_channel: std::sync::atomic::AtomicI32,
        /// Latest unprivileged IOReport `(sampled_channel, cca_pct)` pair.
        last_cca: std::sync::Mutex<Option<(i32, i32)>>,
        /// True once unprivileged `WifiCcaReader::open()` was attempted and returned `None`.
        cca_unavailable: AtomicBool,
        /// Whether the collector needs helper `W\n` (`wdutil info`) polling.
        /// When `false`, the poller skips `W\n` (avoiding 360 root `wdutil`
        /// spawns/hour) and uses cheap `V\n` pings for connection health.
        need_wifi: AtomicBool,
        active: AtomicBool,
        probed: AtomicBool,
        stale: AtomicBool,
        stop: AtomicBool,
    }

    /// How often the poller thread asks the helper (which caches `wdutil`
    /// for as long).
    const WIFI_EVERY: Duration = Duration::from_secs(10);
    /// Shorter first retry when the helper socket wasn't bound yet at boot or
    /// service restart (must exceed `RECONNECT_NS`, and is skipped on a hang).
    const WIFI_STARTUP_RETRY: Duration = Duration::from_secs(5);

    impl WifiPoller {
        pub fn new(path: String) -> Self {
            WifiPoller { path, need_wifi_init: true, shared: None, thread: None }
        }

        pub fn default_path() -> Self {
            Self::new(socket_path())
        }

        fn ensure_started(&mut self) -> Option<&std::sync::Arc<WifiShared>> {
            if self.shared.is_none() {
                let sh = std::sync::Arc::new(WifiShared { need_wifi: AtomicBool::new(self.need_wifi_init), ..Default::default() });
                let (t, path) = (sh.clone(), self.path.clone());
                let spawned = std::thread::Builder::new().name("helper-wifi".into()).spawn(move || {
                    let mut c = Client::new(path);
                    let mut tick = 0u64;
                    let mut cca_tried = false;
                    let mut cca_reader: Option<d::WifiCcaReader> = None;
                    let mut stale_logged = false;
                    let mut caps_checked_gen: u64 = 0;
                    while !t.stop.load(Ordering::Relaxed) {
                        let w = if t.need_wifi.load(Ordering::Relaxed) {
                            c.wifi()
                        } else {
                            let _ = c.ping();
                            None
                        };
                        let active = c.is_active();
                        t.active.store(active, Ordering::Relaxed);
                        if active && c.conn_gen() != caps_checked_gen {
                            match c.call(b"C\n", 250) {
                                Some(txt) => {
                                    caps_checked_gen = c.conn_gen();
                                    let stale = caps_are_stale(&txt);
                                    t.stale.store(stale, Ordering::Relaxed);
                                    if !stale {
                                        stale_logged = false;
                                    } else if !stale_logged {
                                        stale_logged = true;
                                        if !io::IsTerminal::is_terminal(&io::stderr()) {
                                            crate::elog!(
                                                "macOS helper at {} is older than this bedside (missing newer capabilities such as TCP stats, .app bundles, or thread counts); update {} and run: sudo launchctl kickstart -k system/{}",
                                                c.path,
                                                crate::service::HELPER_BIN,
                                                crate::service::HELPER_LABEL
                                            );
                                        }
                                    }
                                }
                                None => {
                                    caps_checked_gen = 0;
                                    t.stale.store(false, Ordering::Relaxed);
                                }
                            }
                        } else if !active {
                            caps_checked_gen = 0;
                            t.stale.store(false, Ordering::Relaxed);
                        }
                        t.probed.store(true, Ordering::Release);
                        let helper_has_cca = w.as_ref().is_some_and(|x| x.cca.is_some());
                        if let Ok(mut l) = t.last.lock() {
                            *l = w;
                        }
                        let ch = t.cca_channel.load(Ordering::Relaxed);
                        if helper_has_cca || ch <= 0 {
                            if let Ok(mut lc) = t.last_cca.lock() {
                                *lc = None;
                            }
                            if ch <= 0 {
                                t.cca_unavailable.store(false, Ordering::Relaxed);
                            }
                        } else {
                            if !cca_tried {
                                cca_tried = true;
                                cca_reader = d::WifiCcaReader::open();
                            }
                            let val = cca_reader.as_mut().and_then(|r| r.read_cca(ch)).filter(|v| (0..=100).contains(v)).map(|v| (ch, v));
                            if t.cca_channel.load(Ordering::Relaxed) == ch {
                                t.cca_unavailable.store(val.is_none(), Ordering::Relaxed);
                                if let Ok(mut lc) = t.last_cca.lock() {
                                    *lc = val;
                                }
                            } else if let Ok(mut lc) = t.last_cca.lock() {
                                *lc = None;
                            }
                        }
                        // Also poll kernel TCP stats (`T`) every 30 s on the same helper connection.
                        if tick.is_multiple_of(3) {
                            let tcp = c.call(b"T\n", 400).and_then(|txt| parse_tcp_response(&txt)).map(|info| (crate::sys::mono_ns(), info));
                            if let Ok(mut lt) = t.last_tcp.lock() {
                                *lt = tcp;
                            }
                        }
                        let wait = if tick == 0 && !active && c.wait_ns == RECONNECT_NS { WIFI_STARTUP_RETRY } else { WIFI_EVERY };
                        tick = tick.wrapping_add(1);
                        std::thread::park_timeout(wait);
                    }
                });
                match spawned {
                    Ok(h) => {
                        self.shared = Some(sh);
                        self.thread = Some(h);
                    }
                    Err(_) => return None,
                }
            }
            self.shared.as_ref()
        }

        /// Control whether the poller asks the helper for `W\n` (`wdutil info`).
        /// Set to `false` when unprivileged CoreWLAN + IOReport already supply
        /// complete Wi-Fi metrics so `macos-helper` does not spawn `wdutil`.
        pub fn set_need_wifi(&mut self, need: bool) {
            self.need_wifi_init = need;
            if let Some(sh) = &self.shared {
                let prev = sh.need_wifi.swap(need, Ordering::Relaxed);
                if !prev && need {
                    if let Some(h) = &self.thread {
                        h.thread().unpark();
                    }
                } else if prev
                    && !need
                    && let Ok(mut l) = sh.last.lock()
                {
                    *l = None;
                }
            }
        }

        /// True after unprivileged IOReport CCA failed to open on this host.
        pub fn cca_unavailable(&self) -> bool {
            self.shared.as_ref().is_some_and(|sh| sh.cca_unavailable.load(Ordering::Relaxed))
        }

        /// The last reading (None before the first answer or without a
        /// helper); starts the thread on the first call.
        pub fn latest(&mut self) -> Option<WifiInfo> {
            let sh = self.ensure_started()?;
            sh.last.lock().ok()?.clone()
        }

        /// Update the active Wi-Fi channel number (from unprivileged CoreWLAN)
        /// for the background IOReport CCA fallback. Invalidates any CCA cached
        /// for a different channel and unparks the poller when changing to a
        /// positive channel number.
        pub fn set_cca_channel(&mut self, ch: i32) {
            let Some(sh) = self.ensure_started() else { return };
            let prev = sh.cca_channel.swap(ch, Ordering::Relaxed);
            if prev != ch {
                sh.cca_unavailable.store(false, Ordering::Relaxed);
                if let Ok(mut lc) = sh.last_cca.lock()
                    && lc.is_some_and(|(sampled_ch, _)| sampled_ch != ch)
                {
                    *lc = None;
                }
                if ch > 0
                    && let Some(h) = &self.thread
                {
                    h.thread().unpark();
                }
            }
        }

        /// Latest unprivileged IOReport CCA % (`0..=100`) sampled for `ch`.
        pub fn latest_cca(&self, ch: i32) -> Option<i32> {
            if ch <= 0 {
                return None;
            }
            let (sampled_ch, pct) = (*self.shared.as_ref()?.last_cca.lock().ok()?)?;
            (sampled_ch == ch && (0..=100).contains(&pct)).then_some(pct)
        }

        #[cfg(test)]
        pub(super) fn seed_cca_for_test(&self, ch: i32, pct: i32) {
            if let Some(sh) = self.shared.as_ref()
                && let Ok(mut lc) = sh.last_cca.lock()
            {
                *lc = Some((ch, pct));
            }
        }

        /// The last TCP statistics reading from `T` with its monotonic capture
        /// timestamp (`None` before first answer, on poll failure, or without a
        /// helper supporting `T`).
        pub fn latest_tcp(&mut self) -> Option<(u64, TcpInfo)> {
            let sh = self.ensure_started()?;
            sh.last_tcp.lock().ok().and_then(|l| *l)
        }

        /// The helper answered the thread's last request.
        pub fn is_active(&self) -> bool {
            self.shared.as_ref().is_some_and(|sh| sh.active.load(Ordering::Relaxed))
        }

        /// The background thread has completed at least one helper probe attempt.
        pub fn has_probed(&self) -> bool {
            self.shared.as_ref().is_some_and(|sh| sh.probed.load(Ordering::Acquire))
        }

        /// The active helper is missing capabilities added after its build.
        pub fn is_stale(&self) -> bool {
            self.shared.as_ref().is_some_and(|sh| sh.active.load(Ordering::Relaxed) && sh.stale.load(Ordering::Relaxed))
        }
    }

    impl Drop for WifiPoller {
        fn drop(&mut self) {
            if let Some(sh) = &self.shared {
                sh.stop.store(true, Ordering::Relaxed);
            }
            if let Some(h) = self.thread.take() {
                h.thread().unpark();
            }
        }
    }

    /// Background poller for privileged Apple Silicon power rails (`R`),
    /// matching [`WifiPoller`]: never blocks the sampling thread.
    pub struct PowerPoller {
        path: String,
        shared: Option<std::sync::Arc<PowerShared>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[derive(Default)]
    struct PowerShared {
        last: std::sync::Mutex<Option<PowerInfo>>,
        active: AtomicBool,
        stop: AtomicBool,
    }

    /// How often the poller thread asks the helper (matching `IOR_EVERY_NS` and
    /// powermetrics' 4 s sample window).
    const POWER_EVERY: Duration = Duration::from_secs(4);
    /// Wait longer if an older v2 helper rejects `R` with `err unknown`.
    const POWER_UNSUPPORTED_WAIT: Duration = Duration::from_secs(60);

    impl PowerPoller {
        pub fn new(path: String) -> Self {
            PowerPoller { path, shared: None, thread: None }
        }

        pub fn default_path() -> Self {
            Self::new(socket_path())
        }

        /// The last privileged power reading (`None` before the first sample or
        /// without a helper); starts the polling thread on the first call.
        pub fn latest(&mut self) -> Option<PowerInfo> {
            let sh = match &self.shared {
                Some(sh) => sh,
                None => {
                    let sh = std::sync::Arc::new(PowerShared::default());
                    let (t, path) = (sh.clone(), self.path.clone());
                    let spawned = std::thread::Builder::new().name("helper-power".into()).spawn(move || {
                        let mut c = Client::new(path);
                        while !t.stop.load(Ordering::Relaxed) {
                            let wait = match c.call(b"R\n", 400) {
                                Some(text) => {
                                    t.active.store(c.is_active(), Ordering::Relaxed);
                                    match parse_power_response(&text) {
                                        Some(p) => {
                                            if let Ok(mut l) = t.last.lock() {
                                                *l = (!p.is_empty()).then_some(p);
                                            }
                                            POWER_EVERY
                                        }
                                        // Older v2 helper answered `err unknown`
                                        None => {
                                            if let Ok(mut l) = t.last.lock() {
                                                *l = None;
                                            }
                                            POWER_UNSUPPORTED_WAIT
                                        }
                                    }
                                }
                                None => {
                                    t.active.store(false, Ordering::Relaxed);
                                    if let Ok(mut l) = t.last.lock() {
                                        *l = None;
                                    }
                                    POWER_EVERY
                                }
                            };
                            std::thread::park_timeout(wait);
                        }
                    });
                    match spawned {
                        Ok(h) => {
                            self.shared = Some(sh);
                            self.thread = Some(h);
                        }
                        Err(_) => return None,
                    }
                    self.shared.as_ref()?
                }
            };
            sh.last.lock().ok().and_then(|l| *l)
        }

        pub fn is_active(&self) -> bool {
            self.shared.as_ref().is_some_and(|sh| sh.active.load(Ordering::Relaxed))
        }
    }

    impl Drop for PowerPoller {
        fn drop(&mut self) {
            if let Some(sh) = &self.shared {
                sh.stop.store(true, Ordering::Relaxed);
            }
            if let Some(h) = self.thread.take() {
                h.thread().unpark();
            }
        }
    }

    /// Quick one-shot check whether a helper responds on the configured socket.
    pub fn probe_path(path: &str) -> bool {
        // a one-shot client: a helper of another version is logged by the
        // daemon's own client, not at every probe
        let mut c = Client::new(path.to_string());
        c.version_logged = true;
        c.ping()
    }

    pub fn probe_default() -> bool {
        probe_path(&socket_path())
    }

    // ------------------------------------------------------------ server

    use std::sync::atomic::AtomicU64;

    /// Idle shutdown timeout for the lazy `powermetrics` child (ns).
    const PM_IDLE_NS: u64 = 60_000_000_000;
    /// Maximum age of a cached `powermetrics` sample before returning empty (ns).
    const PM_FRESH_NS: u64 = 15_000_000_000;

    #[derive(Default)]
    struct PowerRunner {
        cache: std::sync::Mutex<(u64, PowerInfo)>,
        last_req_ns: AtomicU64,
        running: AtomicBool,
        stop: AtomicBool,
    }

    struct HelperState {
        rusage: crate::rusage::RusageReader,
        pids: Vec<i32>,
        args_buf: Vec<u8>,
        wifi_last_ns: u64,
        /// the last `wdutil` reading, written by the thread that runs it
        wifi_cache: std::sync::Arc<std::sync::Mutex<WifiInfo>>,
        /// a `wdutil` run is in progress
        wifi_running: std::sync::Arc<AtomicBool>,
        /// lazy background `powermetrics` sampler for `R`
        power: std::sync::Arc<PowerRunner>,
        /// `E` is answered (`--allow-env`)
        env: bool,
    }

    impl Drop for HelperState {
        fn drop(&mut self) {
            self.power.stop.store(true, Ordering::Release);
        }
    }

    /// The effective, real and saved user of `pid`.
    fn uids(pid: i32) -> Option<[u32; 3]> {
        let mut si = d::BsdShortInfo::default();
        let sz = std::mem::size_of::<d::BsdShortInfo>() as i32;
        // SAFETY: si is a proc_bsdshortinfo-sized buffer.
        let n = unsafe { d::proc_pidinfo(pid, 13, 0, (&mut si as *mut d::BsdShortInfo).cast(), sz) };
        (n == sz).then_some([si.uid, si.ruid, si.svuid])
    }

    /// Whether `peer` may read the environment of a process of these users:
    /// all of them are the peer (a set-uid program run by another user, or
    /// one that has put its privileges aside, is not only the peer's), or
    /// the peer is root.
    pub(super) fn env_allowed(uids: [u32; 3], peer: u32) -> bool {
        peer == 0 || uids == [peer; 3]
    }

    impl HelperState {
        fn new(env: bool) -> Self {
            HelperState {
                env,
                rusage: crate::rusage::RusageReader::new(),
                pids: Vec::with_capacity(1024),
                args_buf: Vec::new(),
                wifi_last_ns: 0,
                wifi_cache: Default::default(),
                wifi_running: Default::default(),
                power: Default::default(),
            }
        }

        /// Answer one request line from a client whose effective uid is
        /// `peer`.
        fn handle(&mut self, line: &str, peer: u32, out: &mut String) {
            out.clear();
            let line = line.trim_end_matches(['\r', '\n']);
            if line == "V" {
                let _ = write!(out, "ok {HELPER_VERSION}\n\n");
                return;
            }
            if line == "C" {
                let _ = write!(out, "{HELPER_CAPS}\n\n");
                return;
            }
            if line == "P" {
                self.handle_procs(out);
                out.push('\n');
                return;
            }
            if let Some(rest) = line.strip_prefix("M ") {
                self.handle_meta(rest, out);
                out.push('\n');
                return;
            }
            if let Some(rest) = line.strip_prefix("I ") {
                self.handle_inspect(rest, out);
                out.push('\n');
                return;
            }
            if let Some(rest) = line.strip_prefix("H ") {
                self.handle_threads(rest, out);
                out.push('\n');
                return;
            }
            if let Some(rest) = line.strip_prefix("EA ") {
                self.handle_env_all(rest, peer, out);
                out.push('\n');
                return;
            }
            if let Some(rest) = line.strip_prefix("E ") {
                self.handle_env(rest, peer, out);
                out.push('\n');
                return;
            }
            if line == "W" {
                self.handle_wifi(out);
                out.push('\n');
                return;
            }
            if line == "R" {
                self.handle_power(out);
                out.push('\n');
                return;
            }
            if line == "T" {
                if let Some(t) = d::read_tcp_stats() {
                    format_tcp(out, &TcpInfo { estab: t.estab, retrans: t.retrans, active: t.active, passive: t.passive });
                }
                out.push('\n');
                return;
            }
            if line == "S" {
                let mut socks = Vec::new();
                let unreadable = crate::listening::mac_scan(&mut socks);
                crate::listening::format_helper(out, &socks, unreadable);
                out.push('\n');
                return;
            }
            out.push_str("err unknown\n\n");
        }

        fn handle_procs(&mut self, out: &mut String) {
            let mut pids = std::mem::take(&mut self.pids);
            // SAFETY: RusageV6 is plain old data.
            let mut ri: d::RusageV6 = unsafe { std::mem::zeroed() };
            let mut unreadable = 0usize;
            for &pid in d::list_all_pids(&mut pids) {
                if pid <= 0 {
                    continue;
                }
                match self.rusage.proc_row(pid, &mut ri) {
                    Some(mut r) => {
                        r.threads = d::read_task_info(pid).map_or(0, |(t, _)| t);
                        format_proc_row(out, &r);
                    }
                    None => unreadable += 1,
                }
            }
            self.pids = pids;
            let _ = writeln!(out, "unreadable\t{unreadable}");
        }

        fn handle_meta(&mut self, rest: &str, out: &mut String) {
            let (want_args, pids) = parse_meta_request(rest);
            for pid in pids {
                let m = crate::procs::mac_meta(pid, want_args.then_some(&mut self.args_buf));
                if m.ids.is_none() && m.name.is_empty() {
                    continue;
                }
                let (uid, ppid, state) = m.ids.unwrap_or((0, 0, '\0'));
                format_meta_row(out, &MetaRow { pid, uid, ppid, state, name: m.name, args: m.args, bundle: m.bundle });
            }
        }

        /// `I <pid>`: numeric detail-card counters for any process (`Enter` inspect).
        fn handle_inspect(&mut self, rest: &str, out: &mut String) {
            let Ok(pid) = rest.trim().parse::<i32>() else { return };
            if pid <= 0 {
                return;
            }
            let mut info = InspectInfo::default();
            // SAFETY: RusageV6 is plain old data.
            let mut ri: d::RusageV6 = unsafe { std::mem::zeroed() };
            // SAFETY: ri is larger than rusage_info_v4.
            if unsafe { d::proc_pid_rusage(pid, 4, &mut ri) } == 0 {
                info.idle_wakeups = Some(ri.f[2]);
                info.resident = Some(ri.f[6]);
                info.footprint = Some(ri.f[7]);
            }
            if let Some((threads, csw)) = d::read_task_info(pid) {
                info.threads = Some(threads);
                info.csw = Some(csw);
            }
            const MAX_FDS: usize = 65536;
            let mut cap = 1024usize;
            let mut fds = vec![0u32; cap * 2];
            loop {
                let bytes = (cap * 8) as i32;
                // SAFETY: fds holds `bytes` bytes.
                let n = unsafe { d::proc_pidinfo(pid, 1, 0, fds.as_mut_ptr().cast(), bytes) };
                if n <= 0 {
                    break;
                }
                let cnt = n as usize / 8;
                if cnt >= cap && cap < MAX_FDS {
                    cap = (cap * 4).min(MAX_FDS);
                    fds.resize(cap * 2, 0);
                    continue;
                }
                for i in 0..cnt {
                    match fds[2 * i + 1] {
                        1 => info.files += 1,
                        2 => info.sockets += 1,
                        6 => info.pipes += 1,
                        _ => {}
                    }
                }
                info.fds = Some(cnt);
                break;
            }
            format_inspect(out, &info);
        }

        /// `H <pid>`: thread list (`tid`, `state`, `cpu_ns`, `name`) for any process.
        fn handle_threads(&mut self, rest: &str, out: &mut String) {
            let Ok(pid) = rest.trim().parse::<i32>() else { return };
            if pid <= 0 {
                return;
            }
            const MAX_THREADS: usize = 8192;
            const THREAD_BY_ID: i32 = 15;
            const LIST_THREAD_IDS: i32 = 28;
            let mut ids = vec![0u64; MAX_THREADS];
            let sz = (ids.len() * 8) as i32;
            // SAFETY: ids is writable for `sz` bytes.
            let n = unsafe { d::proc_pidinfo(pid, LIST_THREAD_IDS, 0, ids.as_mut_ptr().cast(), sz) }.max(0) as usize / 8;
            for &id in &ids[..n.min(MAX_THREADS)] {
                let mut t = [0u8; 112];
                // SAFETY: t is a 112-byte proc_threadinfo buffer.
                if unsafe { d::proc_pidinfo(pid, THREAD_BY_ID, id, t.as_mut_ptr().cast(), t.len() as i32) } != t.len() as i32 {
                    continue;
                }
                let ns = |at: usize| u64::from_ne_bytes(t[at..at + 8].try_into().unwrap_or_default());
                let state = match t[24] {
                    1 => "running",
                    2 => "stopped",
                    3 => "waiting",
                    4 => "blocked",
                    5 => "halted",
                    _ => "-",
                };
                let name = t[48..].split(|&b| b == 0).next().unwrap_or_default();
                format_thread_row(
                    out,
                    &ThreadRow { tid: id, state: state.into(), cpu_ns: ns(0).saturating_add(ns(8)), name: String::from_utf8_lossy(name).into_owned() },
                );
            }
        }

        /// `EA <pid>`: full environment of one process belonging to `peer`
        /// (strictly gated on `--allow-env` and before/after PID-reuse check).
        fn handle_env_all(&mut self, rest: &str, peer: u32, out: &mut String) {
            if !self.env {
                out.push_str("err environments are off (--allow-env)\n");
                return;
            }
            let Ok(pid) = rest.trim().parse::<i32>() else {
                out.push_str("err gone\n");
                return;
            };
            if pid <= 0 {
                out.push_str("err gone\n");
                return;
            }
            let who = |pid: i32| -> Option<([u32; 3], i64)> {
                let k = crate::procs::kinfo(pid).filter(|k| k.pid == pid)?;
                Some((uids(pid)?, k.start_ms))
            };
            let Some(before) = who(pid) else {
                out.push_str("err gone\n");
                return;
            };
            if !env_allowed(before.0, peer) {
                out.push_str("err not own\n");
                return;
            }
            let mut lines = match crate::procs::mac_env_all(pid, &mut self.args_buf) {
                Some(v) => v,
                None => {
                    out.push_str("err gone\n");
                    return;
                }
            };
            if who(pid) != Some(before) {
                out.push_str("err gone\n");
                return;
            }
            lines.sort();
            for entry in lines.into_iter().take(8192) {
                if out.len() + entry.len() + 2 > MAX_RESP - 4096 {
                    break;
                }
                sanitize_field(out, &entry);
                out.push('\n');
            }
        }

        /// `E pids NAME...`: the named variables of each process the peer
        /// may see: its own user's (which the kernel no longer shows it
        /// unprivileged), every process's for root. Another user's
        /// environment can hold secrets that user's `ps` never showed, and
        /// the user's own are kept from its other programs by the system,
        /// so only a helper started with `--allow-env` answers.
        fn handle_env(&mut self, rest: &str, peer: u32, out: &mut String) {
            if !self.env {
                out.push_str("err environments are off (--allow-env)\n");
                return;
            }
            let (pids, names) = parse_env_request(rest);
            if names.is_empty() {
                return;
            }
            for pid in pids {
                // who owns which incarnation of the pid, before and after
                // the read: a pid reused (or a process that changed its
                // user) in between gets nothing
                let who = |pid: i32| -> Option<([u32; 3], i64)> {
                    let k = crate::procs::kinfo(pid).filter(|k| k.pid == pid)?;
                    Some((uids(pid)?, k.start_ms))
                };
                let Some(before) = who(pid) else { continue };
                if !env_allowed(before.0, peer) {
                    continue;
                }
                let env = crate::procs::mac_env(pid, &mut self.args_buf, &names);
                if let Some(env) = env
                    && who(pid) == Some(before)
                {
                    format_env_row(out, pid, &env);
                }
            }
        }

        /// The last `wdutil` reading, at once: a stale one starts a run on a
        /// thread of its own (it takes half a second or more), so the
        /// requests of other clients (processes, metadata) never wait
        /// behind it. The first request after starting answers empty.
        fn handle_wifi(&mut self, out: &mut String) {
            let now = sys::mono_ns();
            if (self.wifi_last_ns == 0 || now.saturating_sub(self.wifi_last_ns) >= 10_000_000_000) && !self.wifi_running.swap(true, Ordering::AcqRel) {
                self.wifi_last_ns = now;
                let (cache, running) = (self.wifi_cache.clone(), self.wifi_running.clone());
                let spawned = std::thread::Builder::new().name("wdutil".into()).spawn(move || {
                    let w = match run_wdutil(1500) {
                        Some(raw) => parse_wdutil_info(&String::from_utf8_lossy(&raw)),
                        None => WifiInfo::default(),
                    };
                    if let Ok(mut c) = cache.lock() {
                        *c = w;
                    }
                    running.store(false, Ordering::Release);
                });
                if spawned.is_err() {
                    self.wifi_running.store(false, Ordering::Release);
                }
            }
            if let Ok(w) = self.wifi_cache.lock() {
                format_wifi(out, &w);
            }
        }

        /// Return the freshest cached `powermetrics` reading immediately.
        /// Spawns a single long-lived `/usr/bin/powermetrics` reader on first
        /// request when running as root; it exits automatically after 60 s
        /// without requests or when the helper stops.
        fn handle_power(&mut self, out: &mut String) {
            let now = sys::mono_ns();
            self.power.last_req_ns.store(now, Ordering::Relaxed);
            // SAFETY: geteuid cannot fail.
            if unsafe { libc::geteuid() } == 0 && !self.power.running.swap(true, Ordering::AcqRel) {
                let runner = self.power.clone();
                let spawned = std::thread::Builder::new().name("powermetrics".into()).spawn(move || {
                    run_powermetrics(&runner);
                    runner.running.store(false, Ordering::Release);
                });
                if spawned.is_err() {
                    self.power.running.store(false, Ordering::Release);
                }
            }
            if let Ok(c) = self.power.cache.lock()
                && c.0 != 0
                && now.saturating_sub(c.0) <= PM_FRESH_NS
            {
                format_power(out, &c.1);
            }
        }
    }

    fn run_powermetrics(runner: &PowerRunner) {
        use std::process::{Command, Stdio};
        let Ok(mut child) = Command::new("/usr/bin/powermetrics")
            .args(["--samplers", "cpu_power,gpu_power,ane_power", "-b", "1", "-i", "4000"])
            .env_clear()
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
        else {
            return;
        };
        let Some(mut so) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };
        let mut line_buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        let mut cur = PowerInfo::default();
        loop {
            if runner.stop.load(Ordering::Acquire) {
                break;
            }
            let now = sys::mono_ns();
            let last_req = runner.last_req_ns.load(Ordering::Relaxed);
            if last_req != 0 && now.saturating_sub(last_req) > PM_IDLE_NS {
                break;
            }
            let mut pfd = libc::pollfd { fd: so.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let pr = unsafe { libc::poll(&mut pfd, 1, 500) };
            if pr < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if pr == 0 {
                continue;
            }
            match so.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    line_buf.extend_from_slice(&chunk[..n]);
                    while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
                        let line = String::from_utf8_lossy(&line_buf[..nl]).into_owned();
                        line_buf.drain(..=nl);
                        let trimmed = line.trim();
                        if trimmed.starts_with("*** Sampled system activity") {
                            if !cur.is_empty()
                                && let Ok(mut c) = runner.cache.lock()
                            {
                                *c = (sys::mono_ns(), cur);
                            }
                            cur = PowerInfo::default();
                        } else if apply_powermetrics_line(&mut cur, trimmed)
                            && !cur.is_empty()
                            && let Ok(mut c) = runner.cache.lock()
                        {
                            *c = (sys::mono_ns(), cur);
                        }
                    }
                    if line_buf.len() > 64 * 1024 {
                        line_buf.clear();
                    }
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    fn run_wdutil(ms: u64) -> Option<Vec<u8>> {
        use std::process::{Command, Stdio};
        let mut child =
            Command::new("/usr/bin/wdutil").arg("info").env_clear().stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped()).spawn().ok()?;
        let mut so = child.stdout.take()?;
        let deadline = sys::mono_ns() + ms * 1_000_000;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let now = sys::mono_ns();
            if now >= deadline {
                break;
            }
            let mut pfd = libc::pollfd { fd: so.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            if unsafe { libc::poll(&mut pfd, 1, ((deadline - now) / 1_000_000 + 1) as libc::c_int) } <= 0 {
                break;
            }
            match so.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
            if out.len() > 256 * 1024 {
                break;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        (!out.is_empty()).then_some(out)
    }

    /// The peer's effective uid when it may use the helper.
    fn peer_allowed(fd: i32, allow_uid: Option<u32>, allow_gid: Option<u32>) -> Option<u32> {
        let mut euid: libc::uid_t = u32::MAX;
        let mut egid: libc::gid_t = u32::MAX;
        // SAFETY: valid out pointers.
        if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } != 0 {
            return None;
        }
        let ok = euid == 0
            || allow_uid == Some(euid)
            || allow_gid == Some(egid)
            // SAFETY: geteuid cannot fail.
            || (allow_uid.is_none() && allow_gid.is_none() && euid == unsafe { libc::geteuid() });
        ok.then_some(euid)
    }

    fn remove_stale_socket(path: &Path) -> io::Result<()> {
        let cpath = std::ffi::CString::new(path.to_string_lossy().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad socket path"))?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: cpath is NUL-terminated; st is a valid out-pointer.
        if unsafe { libc::lstat(cpath.as_ptr(), &mut st) } == 0 {
            if (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{}: exists and is not a socket", path.display())));
            }
            // SAFETY: verified S_IFSOCK above.
            unsafe { libc::unlink(cpath.as_ptr()) };
        }
        Ok(())
    }

    struct ClientSlot {
        stream: UnixStream,
        buf: Vec<u8>,
        last_ns: u64,
        /// the client's effective uid
        uid: u32,
        /// what the last poll said of it (0 for one accepted since)
        revents: libc::c_short,
    }

    impl ClientSlot {
        /// A whole request waits in `buf`.
        fn has_line(&self) -> bool {
            self.buf.contains(&b'\n')
        }
    }

    /// Most clients at once.
    pub(super) const MAX_CLIENTS: usize = 8;

    /// Run the read-only helper loop until SIGTERM/SIGINT (or `stop` flag in tests).
    pub fn serve(sock_path: &str, allow_uid: Option<u32>, allow_gid: Option<u32>, env: bool, stop: Option<&AtomicBool>) -> io::Result<()> {
        let path = Path::new(sock_path);
        remove_stale_socket(path)?;
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        // Set permissions (0660 when allow_gid is set, else 0600) and optional ownership
        if let Ok(cpath) = std::ffi::CString::new(sock_path) {
            let mode: libc::mode_t = if allow_gid.is_some() { 0o660 } else { 0o600 };
            // SAFETY: cpath is NUL-terminated.
            unsafe {
                libc::chmod(cpath.as_ptr(), mode);
                if libc::geteuid() == 0 && (allow_uid.is_some() || allow_gid.is_some()) {
                    let uid = allow_uid.unwrap_or(u32::MAX);
                    let gid = allow_gid.unwrap_or(u32::MAX);
                    libc::chown(cpath.as_ptr(), uid, gid);
                }
            }
        }
        if stop.is_none() {
            STOP.store(false, Ordering::Relaxed);
            // SAFETY: simple atomic flag signal handler.
            unsafe {
                libc::signal(libc::SIGTERM, on_sig as *const () as libc::sighandler_t);
                libc::signal(libc::SIGINT, on_sig as *const () as libc::sighandler_t);
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            }
        }
        let mut state = HelperState::new(env);
        let mut clients: Vec<ClientSlot> = Vec::with_capacity(8);
        let mut out = String::with_capacity(64 * 1024);
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(10);
        let mut tmp = [0u8; 4096];

        loop {
            if stop.map_or_else(|| STOP.load(Ordering::Relaxed), |f| f.load(Ordering::Relaxed)) {
                break;
            }
            pfds.clear();
            pfds.push(libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            for c in &clients {
                pfds.push(libc::pollfd { fd: c.stream.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            }
            // SAFETY: pfds is a contiguous array of valid pollfds.
            let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, if clients.iter().any(ClientSlot::has_line) { 0 } else { 250 }) };
            if r < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let now = sys::mono_ns();
            // each client keeps its own poll result: accepting, evicting
            // and dropping below move clients, never their results
            for (c, p) in clients.iter_mut().zip(&pfds[1..]) {
                c.revents = p.revents;
            }
            if (pfds[0].revents & libc::POLLIN) != 0 {
                while let Ok((s, _)) = listener.accept() {
                    let Some(uid) = peer_allowed(s.as_raw_fd(), allow_uid, allow_gid) else {
                        drop(s);
                        continue;
                    };
                    let _ = s.set_nonblocking(true);
                    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
                    // the one quiet for longest makes room
                    if clients.len() >= MAX_CLIENTS
                        && let Some((i, _)) = clients.iter().enumerate().min_by_key(|(_, c)| c.last_ns)
                    {
                        clients.remove(i);
                    }
                    clients.push(ClientSlot { stream: s, buf: Vec::with_capacity(256), last_ns: now, uid, revents: 0 });
                }
            }
            let mut i = 0;
            while i < clients.len() {
                let rev = clients[i].revents;
                let mut drop_it = (rev & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 || now.saturating_sub(clients[i].last_ns) > 60_000_000_000;
                let c = &mut clients[i];
                if !drop_it && (rev & libc::POLLIN) != 0 && !c.has_line() {
                    match c.stream.read(&mut tmp) {
                        Ok(0) => drop_it = true,
                        Ok(n) => {
                            c.last_ns = now;
                            c.buf.extend_from_slice(&tmp[..n]);
                            drop_it = c.buf.len() > 8192 && !c.has_line();
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => drop_it = true,
                    }
                }
                // one request a round, so a client that sends many at once
                // takes turns with the others
                if !drop_it && let Some(nl) = c.buf.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&c.buf[..=nl]).into_owned();
                    c.buf.drain(..=nl);
                    c.last_ns = now;
                    state.handle(&line, c.uid, &mut out);
                    let _ = c.stream.set_nonblocking(false);
                    drop_it = c.stream.write_all(out.as_bytes()).is_err();
                    let _ = c.stream.set_nonblocking(true);
                }
                if drop_it {
                    clients.swap_remove(i);
                } else {
                    i += 1;
                }
            }
        }
        let _ = remove_stale_socket(path);
        Ok(())
    }

    pub fn run(sock_path: Option<&str>, allow_uid: Option<u32>, allow_gid: Option<u32>, env: bool) -> io::Result<()> {
        // SAFETY: geteuid cannot fail.
        if unsafe { libc::geteuid() } == 0
            && let Err(e) = std::env::current_exe().map_err(|e| e.to_string()).and_then(|p| check_root_owned(&p))
        {
            let e = format!("not serving as root from a program others can replace: {e}; see `bedside service helper-plist`");
            if !io::IsTerminal::is_terminal(&io::stderr()) {
                // launchd starts it again at once: say so once an hour, not
                // every ten seconds
                crate::elog!("macos-helper: {e}");
                std::thread::sleep(Duration::from_secs(3600));
            }
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, e));
        }
        serve(sock_path.unwrap_or(DEFAULT_SOCK), allow_uid, allow_gid, env, None)
    }
}

#[cfg(all(target_os = "macos", test))]
pub use imp::serve;
#[cfg(target_os = "macos")]
pub use imp::{Client, PowerPoller, WifiPoller, inspect_pid, pid_env_all, pid_threads, probe_default, probe_path, run};

#[cfg(not(target_os = "macos"))]
pub fn run(_sock_path: Option<&str>, _allow_uid: Option<u32>, _allow_gid: Option<u32>, _env: bool) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "macos-helper is only supported on macOS"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procs_and_meta_wire_round_trip() {
        let mut s = String::new();
        format_proc_row(&mut s, &ProcRow { pid: 42, start: 999, cpu_ns: 12345, mem: 65536, rd: 100, wr: 200, energy_nj: Some(777), threads: 6 });
        format_proc_row(&mut s, &ProcRow { pid: 99, start: 1000, cpu_ns: 0, mem: 4096, rd: 0, wr: 0, energy_nj: None, threads: 0 });
        s.push_str("unreadable\t3\n\n");
        let (rows, unreadable) = parse_procs_response(&s);
        assert_eq!(unreadable, 3);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pid, 42);
        assert_eq!(rows[0].energy_nj, Some(777));
        assert_eq!(rows[0].threads, 6);
        assert_eq!(rows[1].energy_nj, None);
        assert_eq!(rows[1].threads, 0);

        // Capability negotiation: current caps are fresh; missing caps or err unknown are stale.
        assert!(!caps_are_stale(&format!("{HELPER_CAPS}\n\n")));
        assert!(caps_are_stale("err unknown\n\n"));
        assert!(caps_are_stale("P,M,W,S,E\n\n"));

        let mut ms = String::new();
        format_meta_row(
            &mut ms,
            &MetaRow {
                pid: 42,
                uid: 0,
                ppid: 1,
                state: 'R',
                name: "Window\tServer".into(),
                args: "/System/bin\n--flag".into(),
                bundle: "Visual Studio Code - Insiders.app".into(),
            },
        );
        ms.push('\n');
        let mrows = parse_meta_response(&ms);
        assert_eq!(mrows.len(), 1);
        assert_eq!(mrows[0].bundle, "Visual Studio Code - Insiders.app");
        assert_eq!(mrows[0].uid, 0);
        assert_eq!(mrows[0].ppid, 1);
        assert_eq!(mrows[0].state, 'R');
        assert_eq!(mrows[0].name, "Window Server");
        assert_eq!(mrows[0].args, "/System/bin --flag");
    }

    #[test]
    fn wdutil_and_wifi_wire_parse() {
        let sample = "\
————————————————————————————————————————————————————————————————————
WIFI
————————————————————————————————————————————————————————————————————
    MAC Address          : aa:bb:cc:dd:ee:ff
    Interface Name       : en0
    RSSI                 : -54 dBm
    Noise                : -91 dBm
    Tx Rate              : 866.7 Mbps
    CCA                  : 12 %
    Channel              : 5g149/80
————————————————————————————————————————————————————————————————————
BLUETOOTH
    Power                : On
";
        let w = parse_wdutil_info(sample);
        assert_eq!(w.rssi, Some(-54));
        assert_eq!(w.noise, Some(-91));
        assert_eq!(w.tx_rate, Some(866.7));
        assert_eq!(w.cca, Some(12));
        assert_eq!(w.channel, "5g149/80");
        let mut wire = String::new();
        format_wifi(&mut wire, &w);
        wire.push('\n');
        assert_eq!(parse_wifi_response(&wire), w);

        // PHY Mode enriches the channel tag when present.
        let with_phy = "\
WIFI
    RSSI                 : -58 dBm
    Noise                : -90 dBm
    Tx Rate              : 1200 Mbps
    CCA                  : 15 %
    Channel              : 5g153/80
    PHY Mode             : 11ax
";
        assert_eq!(parse_wdutil_info(with_phy).channel, "5g153/80 ax");
    }

    #[test]
    fn inspect_threads_and_env_all_wire_round_trip() {
        let orig = InspectInfo {
            idle_wakeups: Some(42),
            resident: Some(1024),
            footprint: Some(2048),
            threads: Some(7),
            csw: Some(9001),
            fds: Some(15),
            files: 8,
            sockets: 3,
            pipes: 2,
        };
        let mut s = String::new();
        format_inspect(&mut s, &orig);
        s.push('\n');
        assert_eq!(parse_inspect_response(&s), Some(orig));
        assert_eq!(parse_inspect_response("err unknown\n\n"), None);
        assert_eq!(parse_inspect_response("\n"), None);
        // Malformed duplicate clearing the only populated counter must return None.
        assert_eq!(parse_inspect_response("threads=1\nthreads=x\n\n"), None);
        assert_eq!(parse_inspect_response("rssw=1i=i6.0\ncsw=0\ncsw=bps\n\n"), None);
        // If another counter stays populated, the response remains valid and round-trips.
        let partial = parse_inspect_response("threads=2\ncsw=0\ncsw=bps\n\n").expect("threads still populated");
        assert_eq!(partial.threads, Some(2));
        assert_eq!(partial.csw, None);
        let mut ps = String::new();
        format_inspect(&mut ps, &partial);
        ps.push('\n');
        assert_eq!(parse_inspect_response(&ps), Some(partial));

        let mut ts = String::new();
        format_thread_row(&mut ts, &ThreadRow { tid: 123, state: "running".into(), cpu_ns: 5_000_000_000, name: "worker\t1".into() });
        ts.push('\n');
        let got = parse_threads_response(&ts).unwrap();
        assert_eq!(got, vec![ThreadRow { tid: 123, state: "running".into(), cpu_ns: 5_000_000_000, name: "worker 1".into() }]);
        assert_eq!(parse_threads_response("err unknown\n\n"), None);

        assert_eq!(parse_env_all_response("A=1\nB=two\n\n"), Ok(vec!["A=1".into(), "B=two".into()]));
        assert_eq!(parse_env_all_response("err unknown\n\n"), Err(None));
        assert_eq!(parse_env_all_response("err not own\n\n"), Err(Some("only for your own processes".into())));
        assert!(parse_env_all_response("err environments are off (--allow-env)\n\n").unwrap_err().unwrap().contains("--allow-env"));
    }

    #[test]
    fn powermetrics_and_power_wire_parse() {
        let sample = "\
*** Sampled system activity (Mon Dec 21 21:02:40 2026 -0800) (4003.07ms elapsed) ***

CPU Power: 174 mW
GPU Power: 42 mW
ANE Power: 1250 mW
DRAM Power: 512 mW
Combined Power (CPU + GPU + ANE): 1466 mW
";
        let p = parse_powermetrics_sample(sample);
        assert_eq!(p.cpu_w, Some(0.174));
        assert_eq!(p.gpu_w, Some(0.042));
        assert_eq!(p.ane_w, Some(1.25));
        assert_eq!(p.dram_w, Some(0.512));
        let mut wire = String::new();
        format_power(&mut wire, &p);
        wire.push('\n');
        assert_eq!(parse_power_response(&wire), Some(p));
        assert_eq!(parse_power_response("err unknown\n\n"), None);
        assert_eq!(parse_power_response("\n"), Some(PowerInfo::default()));

        let tcp = TcpInfo { estab: 14, retrans: 613, active: 939, passive: 827 };
        let mut tw = String::new();
        format_tcp(&mut tw, &tcp);
        tw.push('\n');
        assert_eq!(parse_tcp_response(&tw), Some(tcp));
        assert_eq!(parse_tcp_response("err unknown\n\n"), None);
        assert_eq!(parse_tcp_response("\n"), None);
    }

    #[test]
    fn env_wire_round_trip() {
        assert_eq!(env_request(&[42, 7], &["A".into(), "B=C".into(), "D".into()]), "E 42,7 A D\n");
        let mut t = String::new();
        format_env_row(&mut t, 42, &[("A".into(), "x y\tz".into())]);
        format_env_row(&mut t, 7, &[]);
        t.push('\n');
        let m = parse_env_response(&t).unwrap();
        assert_eq!(m[&42], [("A".to_string(), "x y\tz".to_string())]);
        assert!(m[&7].is_empty());
        assert_eq!(parse_env_response("err unknown\n\n"), None);
        // answers stay under the client's limit at their largest
        let names: Vec<String> = (0..32).map(|i| format!("{i:0>128}")).collect();
        let n = env_chunk(&names);
        assert!(n >= 1 && n * 32 * (128 + 2 + 3 * 1024) < MAX_RESP, "{n}");
        assert_eq!(env_chunk(&["A".into()]), MAX_ENV_PIDS);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_helper_server_and_client_end_to_end() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = crate::store::TmpDir::new("hlp");
        let sock = dir.0.join("h.sock").to_string_lossy().into_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock.clone();
        // SAFETY: getuid cannot fail.
        let my_uid = unsafe { libc::getuid() };
        let h = std::thread::spawn(move || {
            let _ = serve(&sock_bg, Some(my_uid), None, true, Some(&stop_bg));
        });
        // Wait briefly for socket bind
        let mut ok = false;
        for _ in 0..40 {
            if probe_path(&sock) {
                ok = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(ok, "helper socket did not become ready");

        let mut cl = Client::new(sock.clone());
        assert!(cl.ping());
        let (rows, _unreadable) = cl.procs().expect("P response");
        let me = std::process::id() as i32;
        let my_row = rows.iter().find(|r| r.pid == me).expect("current pid must appear in P snapshot");
        assert!(my_row.threads >= 1, "P row should include thread count");
        let meta = cl.meta(&[me], true).expect("M response");
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].pid, me);
        assert_eq!(meta[0].uid, my_uid);
        assert!(!meta[0].name.is_empty());
        let insp = cl.inspect(me).expect("I response");
        assert!(insp.threads.is_some_and(|t| t >= 1) && insp.fds.is_some_and(|f| f >= 1), "{insp:?}");
        let thrs = cl.threads(me).expect("H response");
        assert!(!thrs.is_empty(), "H should return current process threads");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (socks, _unreadable) = cl.listening().expect("S response");
        assert!(socks.iter().any(|s| s.port == port && s.pid == Some(me as u32)), "{socks:?}");
        // environments: the peer's own processes only (launchd is root's)
        let names = vec!["PATH".to_string(), "BEDSIDE_NOT_SET_ANYWHERE".to_string()];
        let env = cl.env(&[me, 1], &names).expect("E response");
        assert_eq!(env.keys().copied().collect::<Vec<_>>(), [me], "{env:?}");
        assert_eq!(env[&me].iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["PATH"]);
        // as it was at exec, at most MAX_ENV_VALUE bytes of it
        let path = std::env::var("PATH").unwrap_or_default();
        assert_eq!(env[&me][0].1, crate::sys::str_prefix(&path, bedside_proto::listening::MAX_ENV_VALUE));
        // EA returns full own-UID environment and refuses root PID 1 (when unprivileged)
        let ea = cl.env_all(me).expect("EA response").expect("EA own pid ok");
        assert!(ea.iter().any(|l| l.starts_with("PATH=")), "{ea:?}");
        if my_uid != 0 {
            assert_eq!(cl.env_all(1).expect("EA pid 1 response"), Err("only for your own processes".into()));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = h.join();
    }

    /// A helper on a scratch socket, stopped when dropped.
    #[cfg(target_os = "macos")]
    struct Scratch {
        sock: String,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
        _dir: crate::store::TmpDir,
    }

    #[cfg(target_os = "macos")]
    impl Scratch {
        fn new(tag: &str, env: bool) -> Scratch {
            let dir = crate::store::TmpDir::new(tag);
            let sock = dir.0.join("h.sock").to_string_lossy().into_owned();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (path, flag) = (sock.clone(), stop.clone());
            // SAFETY: getuid cannot fail.
            let uid = unsafe { libc::getuid() };
            let thread = std::thread::spawn(move || serve(&path, Some(uid), None, env, Some(&flag)).unwrap());
            for _ in 0..200 {
                if probe_path(&sock) {
                    return Scratch { sock, stop, thread: Some(thread), _dir: dir };
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            panic!("no helper");
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for Scratch {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = self.thread.take().unwrap().join();
        }
    }

    /// Environments only when the helper was started with them on, and only
    /// of processes that are the peer's in every way.
    #[cfg(target_os = "macos")]
    #[test]
    fn environments_are_opt_in_and_for_the_same_user_only() {
        let h = Scratch::new("hlpe", false);
        let mut cl = Client::new(h.sock.clone());
        assert_eq!(cl.env(&[std::process::id() as i32], &["PATH".to_string()]), None);
        let ea_off = cl.env_all(std::process::id() as i32).expect("EA response");
        assert!(ea_off.as_ref().is_err_and(|e| e.contains("--allow-env")), "{ea_off:?}");
        assert!(cl.ping(), "the other queries are answered");
        use imp::env_allowed;
        assert!(env_allowed([501; 3], 501));
        for uids in [[0, 501, 0], [501, 501, 0], [501, 502, 501], [502; 3], [0; 3]] {
            assert!(!env_allowed(uids, 501), "{uids:?}");
            assert!(env_allowed(uids, 0));
        }
    }

    /// Regression: a ninth client pushed out the first one, usually the
    /// daemon, however busy it was. And a client that sends many requests at
    /// once gets every answer, taking turns with the others.
    #[cfg(target_os = "macos")]
    #[test]
    fn busy_clients_stay_and_take_turns() {
        use std::io::{Read as _, Write as _};
        use std::os::unix::net::UnixStream;
        let h = Scratch::new("hlpb", false);
        let answer = format!("ok {HELPER_VERSION}\n\n").into_bytes();
        let ask = |s: &mut UnixStream, n: usize| -> bool {
            // (fails on a socket the helper has closed)
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(20)));
            let mut got = vec![0u8; answer.len() * n];
            s.write_all(&b"V\n".repeat(n)).is_ok() && s.read_exact(&mut got).is_ok() && got == answer.repeat(n)
        };
        let mut first = UnixStream::connect(&h.sock).unwrap();
        assert!(ask(&mut first, 1));
        let mut others = Vec::new();
        for _ in 0..3 * imp::MAX_CLIENTS {
            let mut s = UnixStream::connect(&h.sock).unwrap();
            assert!(ask(&mut s, 1));
            others.push(s);
            assert!(ask(&mut first, 1), "the busy client was dropped for a new one");
        }
        assert!(!ask(&mut others[0], 1), "the quiet ones make room");
        assert!(ask(&mut first, 500));
    }

    /// Regression: each read had its own timeout, so an answer that trickled
    /// in held up the daemon's sampling thread for as long as it went on.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_answer_that_trickles_in_is_given_up() {
        use std::io::{Read as _, Write as _};
        let dir = crate::store::TmpDir::new("hlpt");
        let sock = dir.0.join("h.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 16];
            let _ = c.read(&mut b);
            let _ = c.write_all(format!("ok {HELPER_VERSION}\n\n").as_bytes());
            let _ = c.read(&mut b);
            for _ in 0..60 {
                if c.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
        let mut cl = Client::new(sock.to_string_lossy().into_owned());
        let t = std::time::Instant::now();
        assert_eq!(cl.procs(), None);
        assert!(!cl.is_active());
        assert!(t.elapsed() < std::time::Duration::from_secs(4), "{:?}", t.elapsed());
        let _ = h.join();
    }

    /// A helper that stops answering costs one timeout, not two, and is then
    /// asked again after longer and longer waits.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_silent_helper_is_left_alone() {
        use std::io::{Read as _, Write as _};
        let dir = crate::store::TmpDir::new("hlps");
        let sock = dir.0.join("h.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 16];
            let _ = c.read(&mut b);
            let _ = c.write_all(format!("ok {HELPER_VERSION}\n\n").as_bytes());
            // the request, then nothing until the client hangs up
            while c.read(&mut b).is_ok_and(|n| n > 0) {}
            l
        });
        let mut cl = Client::new(sock.to_string_lossy().into_owned());
        let t = std::time::Instant::now();
        assert_eq!(cl.procs(), None);
        assert!(t.elapsed() < std::time::Duration::from_millis(750), "{:?}", t.elapsed());
        let _l = h.join().unwrap();
        // the listener is still there and would take the connection
        let t = std::time::Instant::now();
        for _ in 0..50 {
            assert_eq!(cl.procs(), None);
        }
        assert!(t.elapsed() < std::time::Duration::from_millis(300), "{:?}", t.elapsed());
    }

    /// Root runs the helper only from where nobody else can put another
    /// program.
    #[cfg(unix)]
    #[test]
    fn only_a_root_owned_program_is_trusted() {
        use std::path::Path;
        assert_eq!(check_root_owned(Path::new("/bin/ls")), Ok(()));
        let dir = crate::store::TmpDir::new("hlpo");
        std::fs::create_dir_all(&dir.0).unwrap();
        let bin = dir.0.join("bedside");
        std::fs::write(&bin, "").unwrap();
        // (run as root, the directory above is one that everyone can write)
        assert!(check_root_owned(&bin).is_err());
        assert!(check_root_owned(&dir.0.join("missing")).is_err());
        // a root-owned program reached through a link somebody else owns
        let link = dir.0.join("link");
        std::os::unix::fs::symlink("/bin/ls", &link).unwrap();
        assert!(check_root_owned(&link).is_err());
    }

    /// A helper slow to answer `W` (it runs `wdutil`) never holds up the
    /// sampling thread: the poller asks on its own thread and `latest`
    /// returns at once.
    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_never_waits_for_the_helper() {
        use std::io::Read as _;
        let dir = crate::store::TmpDir::new("hlpw");
        let sock = dir.0.join("h.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        // accepts, answers the version check, reads the request and
        // answers after 1.5 s
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 16];
            let _ = c.read(&mut b);
            let _ = std::io::Write::write_all(&mut c, format!("ok {HELPER_VERSION}\n\n").as_bytes());
            let _ = c.read(&mut b);
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let _ = std::io::Write::write_all(&mut c, b"rssi=-60\nnoise=-90\ntx_rate=866.0\n\n");
            std::thread::sleep(std::time::Duration::from_millis(500));
        });
        let mut p = WifiPoller::new(sock.to_string_lossy().into_owned());
        let t0 = std::time::Instant::now();
        assert_eq!(p.latest(), None);
        assert_eq!(p.latest(), None);
        assert!(t0.elapsed() < std::time::Duration::from_millis(200), "{:?}", t0.elapsed());
        // the answer arrives in the background
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while p.latest().is_none() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(p.latest().and_then(|w| w.rssi), Some(-60));
        assert!(p.is_active());
        drop(p);
        let _ = h.join();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn power_poller_reads_r_and_handles_err_unknown() {
        use std::io::{Read as _, Write as _};
        let dir = crate::store::TmpDir::new("hlpp");
        let sock = dir.0.join("h.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 16];
            let _ = c.read(&mut b);
            let _ = c.write_all(format!("ok {HELPER_VERSION}\n\n").as_bytes());
            let _ = c.read(&mut b);
            let _ = c.write_all(b"cpu_w=0.320\ngpu_w=0.100\nane_w=1.450\n\n");
            std::thread::sleep(std::time::Duration::from_millis(500));
        });
        let mut p = PowerPoller::new(sock.to_string_lossy().into_owned());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while p.latest().is_none() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let got = p.latest().expect("power reading from helper");
        assert_eq!(got.cpu_w, Some(0.32));
        assert_eq!(got.gpu_w, Some(0.1));
        assert_eq!(got.ane_w, Some(1.45));
        assert_eq!(got.dram_w, None);
        assert!(p.is_active());
        drop(p);
        let _ = h.join();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_rechecks_caps_after_internal_reconnect_and_tags_cca_by_channel() {
        use std::io::{BufRead as _, BufReader, Write as _};
        let dir = crate::store::TmpDir::new("hlpc");
        let sock = dir.0.join("h.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();

        let h = std::thread::spawn(move || {
            // Connection 1: stale helper (does not know `C`), then closes after `T`
            // so the next `W` forces an internal reconnect inside `Client::call`.
            let (mut c1, _) = l.accept().unwrap();
            let mut r1 = BufReader::new(c1.try_clone().unwrap());
            let mut line = String::new();
            for _ in 0..4 {
                line.clear();
                if r1.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                match line.trim() {
                    "V" => {
                        let _ = c1.write_all(format!("ok {HELPER_VERSION}\n\n").as_bytes());
                    }
                    "W" => {
                        let _ = c1.write_all(b"rssi=-61\nnoise=-90\ncca=5\n\n");
                    }
                    "C" => {
                        let _ = c1.write_all(b"err unknown\n\n");
                    }
                    "T" => {
                        let _ = c1.write_all(b"estab=1\nretrans=0\nactive=1\npassive=0\n\n");
                        break;
                    }
                    _ => break,
                }
            }
            drop(r1);
            drop(c1);

            // Connection 2: upgraded helper answering `C` with full capabilities.
            let (mut c2, _) = l.accept().unwrap();
            let mut r2 = BufReader::new(c2.try_clone().unwrap());
            loop {
                line.clear();
                if r2.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                match line.trim() {
                    "V" => {
                        let _ = c2.write_all(format!("ok {HELPER_VERSION}\n\n").as_bytes());
                    }
                    "W" => {
                        let _ = c2.write_all(b"rssi=-55\nnoise=-90\ncca=5\n\n");
                    }
                    "C" => {
                        let _ = c2.write_all(format!("{HELPER_CAPS}\n\n").as_bytes());
                    }
                    "T" => {
                        let _ = c2.write_all(b"estab=2\nretrans=0\nactive=2\npassive=0\n\n");
                    }
                    _ => break,
                }
            }
        });

        let mut p = WifiPoller::new(sock.to_string_lossy().into_owned());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !p.is_stale() && std::time::Instant::now() < until {
            let _ = p.latest();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(p.is_active());
        assert!(p.is_stale(), "first connection should be detected as stale");

        // Verify channel-tagged CCA lookup and invalidation on channel change.
        p.seed_cca_for_test(36, 18);
        assert_eq!(p.latest_cca(36), Some(18));
        assert_eq!(p.latest_cca(153), None);
        assert_eq!(p.latest_cca(0), None);
        // Changing channel clears the cached channel-36 CCA and unparks the poller,
        // which also drives the immediate internal reconnect to connection 2!
        p.set_cca_channel(153);
        assert_eq!(p.latest_cca(36), None);

        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while p.is_stale() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(p.is_active());
        assert!(!p.is_stale(), "stale flag must clear after internal reconnect to upgraded helper");
        assert_eq!(p.latest().and_then(|w| w.rssi), Some(-55));

        drop(p);
        let _ = h.join();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_skips_w_until_needed() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = crate::store::TmpDir::new("hlpw0");
        let sock = dir.0.join("h.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let w_calls = Arc::new(AtomicUsize::new(0));
        let w_srv = w_calls.clone();

        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                match line.trim() {
                    "V" => {
                        let _ = c.write_all(format!("ok {HELPER_VERSION}\n\n").as_bytes());
                    }
                    "C" => {
                        let _ = c.write_all(format!("{HELPER_CAPS}\n\n").as_bytes());
                    }
                    "T" => {
                        let _ = c.write_all(b"estab=4\nretrans=0\nactive=2\npassive=1\n\n");
                    }
                    "W" => {
                        w_srv.fetch_add(1, Ordering::Relaxed);
                        let _ = c.write_all(b"rssi=-58\nnoise=-90\ncca=9\n\n");
                    }
                    _ => break,
                }
            }
        });

        let mut p = WifiPoller::new(sock.to_string_lossy().into_owned());
        p.set_need_wifi(false);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while p.latest_tcp().is_none() && std::time::Instant::now() < until {
            let _ = p.latest();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(p.is_active());
        assert!(!p.is_stale());
        assert_eq!(w_calls.load(Ordering::Relaxed), 0, "must not send W while need_wifi is false");
        assert_eq!(p.latest(), None);

        // Enabling need_wifi unparks the poller and fetches W on demand.
        p.set_need_wifi(true);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while p.latest().is_none() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(w_calls.load(Ordering::Relaxed) >= 1);
        assert_eq!(p.latest().and_then(|w| w.rssi), Some(-58));

        drop(p);
        let _ = h.join();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_hung_helper_sets_probed_without_blocking() {
        let dir = crate::store::TmpDir::new("hlph");
        let sock = dir.0.join("s");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        // Accept connections and never answer the version handshake.
        let h = std::thread::spawn(move || {
            let _ = l.set_nonblocking(true);
            let mut held = Vec::new();
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok((c, _)) = l.accept() {
                    held.push(c);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            drop(held);
        });

        let mut p = WifiPoller::new(sock.to_string_lossy().into_owned());
        p.set_need_wifi(false);
        assert!(!p.has_probed());
        let _ = p.latest();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !p.has_probed() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(p.has_probed(), "poller should finish its first probe attempt even when helper hangs");
        assert!(!p.is_active());
        assert!(!p.is_stale());

        let t0 = std::time::Instant::now();
        for _ in 0..1000 {
            assert!(p.has_probed());
            assert!(!p.is_active());
            assert!(!p.is_stale());
        }
        assert!(t0.elapsed() < std::time::Duration::from_millis(50), "{:?}", t0.elapsed());

        drop(p);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = h.join();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_detects_helper_starting_after_first_probe() {
        use std::io::{BufRead as _, BufReader, Write as _};
        let dir = crate::store::TmpDir::new("hlpl");
        let sock = dir.0.join("s");

        let mut p = WifiPoller::new(sock.to_string_lossy().into_owned());
        p.set_need_wifi(false);
        let _ = p.latest();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !p.has_probed() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(p.has_probed());
        assert!(!p.is_active());

        // Helper binds its socket right after the daemon's initial probe.
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                match line.trim() {
                    "V" => {
                        let _ = c.write_all(format!("ok {HELPER_VERSION}\n\n").as_bytes());
                    }
                    "C" => {
                        let _ = c.write_all(format!("{HELPER_CAPS}\n\n").as_bytes());
                    }
                    "T" => {
                        let _ = c.write_all(b"estab=1\nretrans=0\nactive=0\npassive=0\n\n");
                    }
                    _ => break,
                }
            }
        });

        let until = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !p.is_active() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(p.is_active(), "poller should pick up late-starting helper via startup retry");
        assert!(!p.is_stale());

        drop(p);
        let _ = h.join();
    }
}
