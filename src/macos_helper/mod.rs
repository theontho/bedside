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
mod client;
#[cfg(target_os = "macos")]
mod server;

#[cfg(target_os = "macos")]
pub use client::{Client, PowerPoller, WifiPoller, inspect_pid, pid_env_all, pid_threads, probe_default, probe_path};
#[cfg(target_os = "macos")]
pub use server::run;
#[cfg(all(target_os = "macos", test))]
pub use server::serve;
#[cfg(all(target_os = "macos", test))]
pub(crate) use tests::{FakeHelper, FakeReply};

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
        let mut p = PowerInfo::default();
        for line in sample.lines() {
            apply_powermetrics_line(&mut p, line);
        }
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

        let mut cl = Client::new(sock);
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
        use server::env_allowed;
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
        for _ in 0..3 * server::MAX_CLIENTS {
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

    /// Reusable mock Unix-socket server for macOS helper poller tests.
    /// Automatically answers `V` with `ok {HELPER_VERSION}\n\n` and dispatches
    /// every other command line to `handler(conn_idx, cmd)`.
    #[cfg(target_os = "macos")]
    pub(crate) enum FakeReply {
        Send(String),
        SendAndClose(String),
        Close,
    }

    #[cfg(target_os = "macos")]
    pub(crate) struct FakeHelper {
        sock: String,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
        _dir: Option<crate::store::TmpDir>,
    }

    #[cfg(target_os = "macos")]
    impl FakeHelper {
        pub(crate) fn new(tag: &str, handler: impl FnMut(usize, &str) -> FakeReply + Send + 'static) -> Self {
            let dir = crate::store::TmpDir::new(tag);
            let sock = dir.0.join("h.sock");
            let mut h = Self::at_path(&sock, handler);
            h._dir = Some(dir);
            h
        }

        pub(crate) fn at_path(sock: &std::path::Path, mut handler: impl FnMut(usize, &str) -> FakeReply + Send + 'static) -> Self {
            use std::io::{BufRead as _, BufReader, Write as _};
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};

            let l = std::os::unix::net::UnixListener::bind(sock).unwrap();
            let _ = l.set_nonblocking(true);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = stop.clone();
            let thread = std::thread::spawn(move || {
                let mut conn_idx = 0usize;
                while !stop_bg.load(Ordering::Relaxed) {
                    let Ok((mut c, _)) = l.accept() else {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    };
                    let idx = conn_idx;
                    conn_idx += 1;
                    let _ = c.set_nonblocking(false);
                    let _ = c.set_read_timeout(Some(std::time::Duration::from_millis(50)));
                    let Ok(rc) = c.try_clone() else { continue };
                    let mut r = BufReader::new(rc);
                    let mut line = String::new();
                    while !stop_bg.load(Ordering::Relaxed) {
                        line.clear();
                        match r.read_line(&mut line) {
                            Ok(0) => break,
                            Ok(_) => {
                                let cmd = line.trim();
                                if cmd == "V" {
                                    if c.write_all(format!("ok {HELPER_VERSION}\n\n").as_bytes()).is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                match handler(idx, cmd) {
                                    FakeReply::Send(body) => {
                                        if c.write_all(body.as_bytes()).is_err() {
                                            break;
                                        }
                                    }
                                    FakeReply::SendAndClose(body) => {
                                        let _ = c.write_all(body.as_bytes());
                                        break;
                                    }
                                    FakeReply::Close => break,
                                }
                            }
                            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                            Err(_) => break,
                        }
                    }
                }
            });
            FakeHelper { sock: sock.to_string_lossy().into_owned(), stop, thread: Some(thread), _dir: None }
        }

        pub(crate) fn hung(tag: &str) -> Self {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};

            let dir = crate::store::TmpDir::new(tag);
            let sock = dir.0.join("s");
            let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let _ = l.set_nonblocking(true);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = stop.clone();
            let thread = std::thread::spawn(move || {
                let mut held = Vec::new();
                while !stop_bg.load(Ordering::Relaxed) {
                    if let Ok((c, _)) = l.accept() {
                        held.push(c);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                drop(held);
            });
            FakeHelper { sock: sock.to_string_lossy().into_owned(), stop, thread: Some(thread), _dir: Some(dir) }
        }

        pub(crate) fn sock(&self) -> String {
            self.sock.clone()
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for FakeHelper {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.thread.take() {
                let _ = h.join();
            }
        }
    }

    /// A helper slow to answer `W` (it runs `wdutil`) never holds up the
    /// sampling thread: the poller asks on its own thread and `latest`
    /// returns at once.
    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_never_waits_for_the_helper() {
        let helper = FakeHelper::new("hlpw", |_, cmd| match cmd {
            "W" => {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                FakeReply::Send("rssi=-60\nnoise=-90\ntx_rate=866.0\n\n".into())
            }
            "C" => FakeReply::Send(format!("{HELPER_CAPS}\n\n")),
            "T" => FakeReply::Send("estab=1\nretrans=0\nactive=0\npassive=0\n\n".into()),
            _ => FakeReply::Close,
        });
        let mut p = WifiPoller::new(helper.sock());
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
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn power_poller_reads_r_and_handles_err_unknown() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Case 1: Helper supporting `R` populates PowerInfo.
        let helper = FakeHelper::new("hlpp", |_, cmd| match cmd {
            "R" => FakeReply::Send("cpu_w=0.320\ngpu_w=0.100\nane_w=1.450\n\n".into()),
            _ => FakeReply::Close,
        });
        let mut p = PowerPoller::new(helper.sock());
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
        drop(helper);

        // Case 2: Older helper answering `err unknown` to `R` leaves latest() None
        // and parks instead of spin-polling `R`.
        let r_calls = Arc::new(AtomicUsize::new(0));
        let r_srv = r_calls.clone();
        let old = FakeHelper::new("hlpp-old", move |_, cmd| match cmd {
            "R" => {
                r_srv.fetch_add(1, Ordering::Relaxed);
                FakeReply::Send("err unknown\n\n".into())
            }
            _ => FakeReply::Close,
        });
        let mut p2 = PowerPoller::new(old.sock());
        let _ = p2.latest();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !p2.is_active() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(p2.is_active());
        assert_eq!(p2.latest(), None);
        assert_eq!(r_calls.load(Ordering::Relaxed), 1);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(r_calls.load(Ordering::Relaxed), 1, "must back off after err unknown");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_rechecks_caps_after_internal_reconnect_and_tags_cca_by_channel() {
        let helper = FakeHelper::new("hlpc", |conn, cmd| match (conn, cmd) {
            // Connection 0: stale helper (does not know `C`), then closes after `T`
            // so the next `W` forces an internal reconnect inside `Client::call`.
            (0, "W") => FakeReply::Send("rssi=-61\nnoise=-90\ncca=5\n\n".into()),
            (0, "C") => FakeReply::Send("err unknown\n\n".into()),
            (0, "T") => FakeReply::SendAndClose("estab=1\nretrans=0\nactive=1\npassive=0\n\n".into()),
            // Connection 1+: upgraded helper answering `C` with full capabilities.
            (_, "W") => FakeReply::Send("rssi=-55\nnoise=-90\ncca=5\n\n".into()),
            (_, "C") => FakeReply::Send(format!("{HELPER_CAPS}\n\n")),
            (_, "T") => FakeReply::Send("estab=2\nretrans=0\nactive=2\npassive=0\n\n".into()),
            _ => FakeReply::Close,
        });

        let mut p = WifiPoller::new(helper.sock());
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
        // which also drives the immediate internal reconnect to connection 1!
        p.set_cca_channel(153);
        assert_eq!(p.latest_cca(36), None);

        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while p.is_stale() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(p.is_active());
        assert!(!p.is_stale(), "stale flag must clear after internal reconnect to upgraded helper");
        assert_eq!(p.latest().and_then(|w| w.rssi), Some(-55));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_skips_w_until_needed() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let w_calls = Arc::new(AtomicUsize::new(0));
        let w_srv = w_calls.clone();

        let helper = FakeHelper::new("hlpw0", move |_, cmd| match cmd {
            "C" => FakeReply::Send(format!("{HELPER_CAPS}\n\n")),
            "T" => FakeReply::Send("estab=4\nretrans=0\nactive=2\npassive=1\n\n".into()),
            "W" => {
                w_srv.fetch_add(1, Ordering::Relaxed);
                FakeReply::Send("rssi=-58\nnoise=-90\ncca=9\n\n".into())
            }
            _ => FakeReply::Close,
        });

        let mut p = WifiPoller::new(helper.sock());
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
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_hung_helper_sets_probed_without_blocking() {
        let helper = FakeHelper::hung("hlph");
        let mut p = WifiPoller::new(helper.sock());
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
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wifi_poller_detects_helper_starting_after_first_probe() {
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
        let _helper = FakeHelper::at_path(&sock, |_, cmd| match cmd {
            "C" => FakeReply::Send(format!("{HELPER_CAPS}\n\n")),
            "T" => FakeReply::Send("estab=1\nretrans=0\nactive=0\npassive=0\n\n".into()),
            _ => FakeReply::Close,
        });

        let until = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !p.is_active() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(p.is_active(), "poller should pick up late-starting helper via startup retry");
        assert!(!p.is_stale());
        drop(p);
    }
}
