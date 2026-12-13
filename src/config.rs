//! ~/.config/bedside/config.toml (docs/CONFIG.md lists every key), in
//! the TOML subset `crate::toml` reads. Unknown keys and sections are
//! warnings; removed keys that would change what bedside does if ignored
//! are errors.
use crate::store::Tiers;
use crate::sys;
use crate::toml;
use std::io;
use std::path::PathBuf;

/// The error for an `encrypt` setting, which bedside 0.4.0 removed: a
/// config that still has one was written for an older bedside, whose
/// meaning ("off": plain TCP with a token) no longer exists.
const ENCRYPT_REMOVED: &str =
    "encrypt was removed in bedside 0.4.0: TCP connections with a token are always encrypted, and those without one never are; delete the line";

#[derive(Clone, Debug)]
pub struct Host {
    pub name: String,
    pub addr: String,
    /// the client token to authenticate with: "file:PATH" or "env:VAR"
    /// ("" = none); see bedside_client::auth::TokenSpec
    pub token: String,
}

impl Host {
    pub fn new(name: &str, addr: &str) -> Host {
        Host { name: name.into(), addr: addr.into(), token: String::new() }
    }
}

impl Default for Host {
    fn default() -> Host {
        Host::new("", "")
    }
}

#[derive(Clone, Debug)]
pub struct Plug {
    pub kind: String,
    pub url: String,
    pub channel: u32,
    pub interval: u32,
}

impl Default for Plug {
    fn default() -> Self {
        Plug { kind: String::new(), url: String::new(), channel: 0, interval: 10 }
    }
}

/// `[alerts]` and `[alerts.rules]` (src/alerts, docs/ALERTS.md).
#[derive(Clone, Debug)]
pub struct Alerts {
    /// `enabled`: None = on when there are rules
    pub enabled: Option<bool>,
    /// `[alerts.rules]` name = "rule", in file order (checked when read,
    /// with the alerts feature built in)
    pub rules: Vec<(String, String)>,
    /// a program run (by the shell) for each notification
    pub command: String,
    /// a desktop notification (macOS osascript, Linux notify-send)
    pub desktop: bool,
    /// notify when an alert clears too
    pub notify_clear: bool,
    /// an alert that fires again within this many seconds of its last
    /// notification is not notified again
    pub min_gap: i64,
    /// at most this many notifications in any hour
    pub max_per_hour: u32,
    /// no notifications between these minutes of the local day (from, to)
    pub quiet: Option<(u32, u32)>,
    /// cleared alerts kept in the history file
    pub history: usize,
    /// seconds between checks of the `[hosts]` (`host.NAME.up` rules)
    pub host_check: i64,
}

impl Default for Alerts {
    fn default() -> Self {
        Alerts {
            enabled: None,
            rules: Vec::new(),
            command: String::new(),
            desktop: true,
            notify_clear: true,
            min_gap: 900,
            max_per_hour: 20,
            quiet: None,
            history: 200,
            host_check: 30,
        }
    }
}

impl Alerts {
    /// Rules are evaluated: some are configured and `enabled` is not false.
    pub fn on(&self) -> bool {
        !self.rules.is_empty() && self.enabled != Some(false)
    }
}

/// "22:00-07:30" as minutes of the day.
fn quiet_hours(v: &str) -> Result<(u32, u32), String> {
    let hm = |s: &str| -> Option<u32> {
        let (h, m) = s.trim().split_once(':')?;
        let (h, m) = (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?);
        (h < 24 && m < 60 && !s.trim().starts_with('+')).then_some(h * 60 + m)
    };
    let (a, b) = v.split_once('-').ok_or_else(|| format!("quiet = \"{v}\": want \"HH:MM-HH:MM\""))?;
    match (hm(a), hm(b)) {
        (Some(a), Some(b)) => Ok((a, b)),
        _ => Err(format!("quiet = \"{v}\": want \"HH:MM-HH:MM\"")),
    }
}

/// `[collector]` and `[collector.host.NAME]`: the daemon pulls other hosts'
/// history into its own store (src/collector, docs/COLLECTOR.md).
#[derive(Clone, Debug)]
pub struct Collector {
    /// `enabled`: None = on when hosts are named (`hosts` or a
    /// `[collector.host.NAME]` section)
    pub enabled: Option<bool>,
    /// `hosts`: the `[hosts]` names to pull (empty: every `[hosts]` entry)
    pub hosts: Vec<String>,
    /// `every`: seconds between rounds
    pub every: i64,
    /// `concurrency`: hosts pulled at once (one connection each)
    pub concurrency: u32,
    /// `budget`: bytes for every host's copy together (None: no limit)
    pub budget: Option<u64>,
    /// `retention_1m`, `retention_15m`: seconds kept of each tier (0: the
    /// tier is not pulled)
    pub m1_retention: i64,
    pub m15_retention: i64,
    /// `catchup`: the most 1-minute history pulled from one host in one
    /// round (the 15-minute tier: 15 times as much)
    pub catchup: i64,
    /// `pause_ms`: the pause between two requests to a host
    pub pause_ms: u32,
    /// `dir`: where the copies live (empty: `<data>/collector`, see
    /// `Config::collector_dir`)
    pub dir: PathBuf,
    /// `[collector.host.NAME]` sections, in file order
    pub per_host: Vec<CollectorHost>,
}

impl Default for Collector {
    fn default() -> Self {
        Collector {
            enabled: None,
            hosts: Vec::new(),
            every: 900,
            concurrency: 4,
            budget: Some(2 << 30),
            m1_retention: 90 * 86400,
            m15_retention: 5 * 365 * 86400,
            catchup: 7 * 86400,
            pause_ms: 50,
            dir: PathBuf::new(),
            per_host: Vec::new(),
        }
    }
}

impl Collector {
    /// The collector runs: enabled, or hosts named and not disabled.
    pub fn on(&self) -> bool {
        self.enabled.unwrap_or(!self.hosts.is_empty() || !self.per_host.is_empty())
    }

    fn host_mut(&mut self, name: &str) -> &mut CollectorHost {
        match self.per_host.iter().position(|h| h.name == name) {
            Some(i) => &mut self.per_host[i],
            None => {
                self.per_host.push(CollectorHost { name: name.to_string(), ..CollectorHost::default() });
                self.per_host.last_mut().expect("just pushed")
            }
        }
    }
}

/// `[collector.host.NAME]`: how to reach one host and what to keep of it.
#[derive(Clone, Debug, Default)]
pub struct CollectorHost {
    pub name: String,
    /// `addr`, `token`: as in `[hosts]` (default: the `[hosts]` entry's)
    pub addr: String,
    pub token: String,
    /// `ssh`: pull over `ssh HOST bedside connect --stdio` instead
    pub ssh: String,
    /// `ssh_shell`: remote login shell for `ssh`: `"auto"` (None: try POSIX,
    /// then Windows cmd, then PowerShell), `"posix"`, `"cmd"`, or `"powershell"`
    pub ssh_shell: Option<bedside_client::transport::SshShell>,
    /// `ssh_bin`: path or name of `bedside` / `bedside.exe` on the remote host
    /// (empty: search standard install locations and `PATH`)
    pub ssh_bin: String,
    /// `retention_1m`, `retention_15m` for this host
    pub m1_retention: Option<i64>,
    pub m15_retention: Option<i64>,
}

/// `[discovery]`: finding daemons on the local network (src/discovery.rs,
/// docs/FLEET.md, "Finding hosts on the network"). Everything is off by default.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    /// daemon: answer multicast DNS queries for `_bedside._tcp` (needs a
    /// TCP listener reachable from the network)
    pub advertise: bool,
    /// TUI: the fleet view looks for daemons on the local network
    pub browse: bool,
    /// the name advertised ("" = the host name)
    pub name: String,
    /// a token spec ("file:PATH" or "env:VAR") for found hosts that have no
    /// key file of their own in `keys`
    pub token: String,
    /// where a found host's key file is looked for: `keys/NAME`
    pub keys: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Path this config was loaded from (empty for in-memory `Config::default()`).
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub socket: String,
    /// Seconds between samples (1 when `subsec_ms` is set): the raw tier's
    /// slot.
    pub interval: u32,
    /// 0, or the daemon's sampling period in milliseconds when `interval`
    /// is under a second (100, 125, 200, 250 or 500; [`parse_interval`]).
    /// The store still keeps one sample a second.
    pub subsec_ms: u32,
    pub fsync_seconds: u32,
    pub price_per_kwh: Option<f64>,
    pub currency: String,
    /// the zone clients show days and times in (`tz`; `--tz` overrides it):
    /// `local`, `host`, `UTC`, an IANA name or an offset
    pub tz: String,
    pub baseline_watts: f64,
    pub psu_efficiency: f64,
    pub tiers: Tiers,
    pub jobs_retention: i64,
    /// [budget]: size limits on top of the retention (crate::budget), as
    /// written; `total` is None for "auto" too ([`StorageAuto`])
    pub budgets: crate::budget::Budgets,
    /// which `[retention]` and `[budget]` settings are the storage
    /// planner's, to be replanned by the daemon (crate::storageplan)
    pub storage_auto: StorageAuto,
    pub listen: Vec<String>,
    pub hosts: Vec<Host>,
    pub plug: Plug,
    pub agent_coord_dir: PathBuf,
    pub cgroup_root: PathBuf,
    pub jobs: bool,
    /// TUI: mouse reporting (clicks, wheel, swipes). Off keeps the
    /// terminal's own text selection without holding Shift.
    pub mouse: bool,
    /// [api] proc_args: who gets process command lines: "auto" (local
    /// clients, and TCP clients that authenticated with a token; other TCP
    /// clients get names), "local" (the local
    /// socket or pipe only), "all" or "none" (`crate::daemon` decides per
    /// connection).
    pub proc_args: String,
    /// [api] proc_env: who gets the environment variables a listening
    /// request names: "auto" (as proc_args), "local", "all" (every
    /// authenticated client; never one of auth = "off")
    /// or "none".
    pub proc_env: String,
    /// [api] auth: "required", "off", or "" (unset: required
    /// when the tokens file exists, else off)
    pub auth: String,
    /// [api] tokens: the daemon's tokens file
    pub tokens: PathBuf,
    /// btop view memory box: "merged" (stacked bar + stacked graph) or "split".
    pub mem_graphs: String,
    /// `[btop]` view option entries, in file order: the TUI reads them
    /// (`tui::btheme::opts_from_entries`).
    pub btop_entries: Vec<(String, String)>,
    /// `[theme]` colour entries (`main_bg`, `cpu_box`, `cpu_start`, ...).
    pub theme_entries: Vec<(String, String)>,
    /// TUI: how long a host switched away from keeps its state ([cache] ttl).
    pub cache_ttl: i64,
    /// `summary`'s "% time above" limits ([thresholds]; names or globs),
    /// in file order, consulted before the built-in defaults.
    pub thresholds: Vec<crate::series::Threshold>,
    /// coding-agent tracking (src/agents): on unless `agents = false`
    pub agents: bool,
    /// [retention] agents: the per-day table, and how far back logs are
    /// read on first start
    pub agents_retention: i64,
    /// [agents] scan_seconds, read_kib: pass period and bytes read per pass
    pub agents_scan: i64,
    pub agents_read_kib: usize,
    /// [agents] watch: learn of log changes from inotify/FSEvents (else poll)
    pub agents_watch: bool,
    /// [api] agent_details: who gets session ids, paths and titles:
    /// "auto" (as proc_args), "local" (the local socket or pipe), "all" or
    /// "none"
    pub agent_details: String,
    /// [agent_prices] model = "in, out, cache_read[, write_5m, write_1h]" (USD/Mtok)
    pub agent_prices: Vec<(String, [f64; 5])>,
    /// [alerts], [alerts.rules]
    pub alerts: Alerts,
    /// [collector], [collector.host.NAME]
    pub collector: Collector,
    /// [discovery]
    pub discovery: Discovery,
    /// Settings that turn on a feature this build leaves out, switched off
    /// (`crate::features::fit_config`): main prints them as warnings
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            config_path: PathBuf::new(),
            data_dir: PathBuf::new(),
            socket: String::new(),
            interval: if sys::IS_MACOS { 2 } else { 1 },
            subsec_ms: 0,
            fsync_seconds: 5,
            price_per_kwh: None,
            currency: "$".into(),
            tz: "local".into(),
            baseline_watts: 30.0,
            psu_efficiency: 0.9,
            tiers: Tiers::default(),
            jobs_retention: 180 * 86400,
            budgets: crate::budget::Budgets::default(),
            storage_auto: StorageAuto::default(),
            listen: Vec::new(),
            hosts: Vec::new(),
            plug: Plug::default(),
            agent_coord_dir: PathBuf::new(),
            cgroup_root: PathBuf::new(),
            jobs: cfg!(feature = "jobs"),
            mouse: true,
            proc_args: "auto".into(),
            proc_env: "auto".into(),
            auth: String::new(),
            tokens: PathBuf::new(),
            mem_graphs: "merged".into(),
            btop_entries: Vec::new(),
            theme_entries: Vec::new(),
            cache_ttl: 900,
            thresholds: Vec::new(),
            agents: cfg!(feature = "agents"),
            agents_retention: 365 * 86400,
            agents_scan: 5,
            agents_read_kib: 4096,
            agents_watch: true,
            agent_details: "auto".into(),
            agent_prices: Vec::new(),
            alerts: Alerts::default(),
            collector: Collector::default(),
            discovery: Discovery::default(),
            warnings: Vec::new(),
        }
    }
}

impl Config {
    /// Where the collector keeps its copies: `[collector] dir`, else
    /// `collector` in the data directory (as `--data` sets it).
    pub fn collector_dir(&self) -> PathBuf {
        if self.collector.dir.as_os_str().is_empty() { self.data_dir.join("collector") } else { self.collector.dir.clone() }
    }
}

/// The values of `[api] proc_args`, `proc_env` and `agent_details`.
pub const DISCLOSURES: [&str; 4] = ["auto", "local", "all", "none"];

/// A `[api]` disclosure setting, checked.
fn disclosure(key: &str, val: &str) -> Result<String, String> {
    if DISCLOSURES.contains(&val) { Ok(val.to_string()) } else { Err(format!("{key} = \"{val}\": must be \"auto\", \"local\", \"all\" or \"none\"")) }
}

/// Name used for the default config, state and socket paths.
pub const APP: &str = "bedside";

/// `~/x` under the home directory.
pub fn expand(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", sys::home()),
        None => p.to_string(),
    }
}

fn config_dir() -> String {
    match sys::getenv("XDG_CONFIG_HOME") {
        Some(x) => format!("{x}/{APP}"),
        // Windows: %APPDATA%\bedside
        None if sys::IS_WINDOWS && sys::getenv("APPDATA").is_some() => format!("{}\\{APP}", sys::getenv("APPDATA").unwrap_or_default()),
        None => format!("{}/.config/{APP}", sys::home()),
    }
}

/// Windows: %LOCALAPPDATA% (where state lives there, as agent-coord's).
fn local_appdata() -> Option<String> {
    if sys::IS_WINDOWS { sys::getenv("LOCALAPPDATA") } else { None }
}

/// Where state lives: $XDG_STATE_HOME, else %LOCALAPPDATA% on Windows and
/// ~/.local/state elsewhere.
pub fn state_home() -> PathBuf {
    match sys::getenv("XDG_STATE_HOME").or_else(local_appdata) {
        Some(x) => PathBuf::from(x),
        None => PathBuf::from(format!("{}/.local/state", sys::home())),
    }
}

pub fn default_path() -> PathBuf {
    PathBuf::from(format!("{}/config.toml", config_dir()))
}

/// The daemon's local address: a Unix socket, or on Windows a named pipe
/// per user (`\\.\pipe\bedside-<SID>`).
pub fn default_socket(data_dir: &std::path::Path) -> String {
    #[cfg(windows)]
    let _ = data_dir;
    #[cfg(windows)]
    return bedside_client::transport::default_name();
    #[cfg(unix)]
    match sys::getenv("XDG_RUNTIME_DIR") {
        Some(x) => format!("{x}/{APP}.sock"),
        None => data_dir.join("sock").to_string_lossy().into_owned(),
    }
}

/// Load the config from `path` (or the default location); a missing default file = defaults.
pub fn load(path: Option<&str>) -> io::Result<Config> {
    let mut cfg = Config::default();
    let p = match path {
        Some(p) => p.to_string(),
        None => format!("{}/config.toml", config_dir()),
    };
    // errors name the file: "PATH: No such file or directory", "PATH: line 3: ..."
    let text = match sys::read_file(&p, 1 << 20) {
        Ok(t) => String::from_utf8_lossy(&t).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound && path.is_none() => String::new(),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{p}: {e}"))),
    };
    if let Err(m) = apply(&mut cfg, &text) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{p}: {m}")));
    }
    for w in &mut cfg.warnings {
        *w = format!("{p}: {w}");
    }
    finish(&mut cfg);
    cfg.config_path = PathBuf::from(&p);
    Ok(cfg)
}

/// Fill in path defaults that depend on the environment.
pub fn finish(cfg: &mut Config) {
    if cfg.data_dir.as_os_str().is_empty() {
        cfg.data_dir = match sys::getenv("XDG_STATE_HOME") {
            Some(x) => PathBuf::from(format!("{x}/{APP}")),
            None => state_home().join(APP),
        };
    }
    if cfg.socket.is_empty() {
        cfg.socket = default_socket(&cfg.data_dir);
    }
    if cfg.agent_coord_dir.as_os_str().is_empty() {
        cfg.agent_coord_dir =
            if sys::IS_WINDOWS { state_home().join("agent-coord") } else { PathBuf::from(format!("{}/.local/state/agent-coord", sys::home())) };
    }
    if cfg.cgroup_root.as_os_str().is_empty() {
        let uid = sys::uid();
        cfg.cgroup_root = PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"));
    }
    if cfg.tokens.as_os_str().is_empty() {
        cfg.tokens = PathBuf::from(format!("{}/tokens", config_dir()));
    }
    if cfg.discovery.keys.as_os_str().is_empty() {
        cfg.discovery.keys = PathBuf::from(format!("{}/keys", config_dir()));
    }
    cfg.tiers.raw.interval = cfg.interval;
}

/// A `[hosts]` value: "addr", or an inline table
/// `{ addr = "nas.example:7777", token = "file:~/.config/bedside/keys/nas" }`.
/// With the keys of the table it does not know, if any.
fn parse_host(name: &str, val_raw: &str) -> Result<(Host, String), String> {
    let Some(items) = toml::inline_table(val_raw) else {
        return Ok((Host::new(name, &toml::string(val_raw)), String::new()));
    };
    let items = items.map_err(|_| format!("host {name}: expected key = value in {{ }}"))?;
    let (mut h, mut unknown) = (Host::new(name, ""), Vec::<&str>::new());
    for (k, val) in items {
        let val = toml::string(val);
        match k {
            "addr" => h.addr = val.into_owned(),
            "encrypt" => return Err(format!("host {name}: {ENCRYPT_REMOVED}")),
            "token" => h.token = token(&val),
            _ => unknown.push(k),
        }
    }
    if h.addr.is_empty() {
        return Err(format!("host {name}: no addr"));
    }
    Ok((h, unknown.join(", ")))
}

/// A token setting: `file:PATH` with `~/` expanded, else as written.
fn token(val: &str) -> String {
    match val.strip_prefix("file:") {
        Some(p) => format!("file:{}", expand(p)),
        None => val.to_string(),
    }
}

/// A boolean: `true` or `false`, nothing else.
fn flag(key: &str, v: &str) -> Result<bool, String> {
    match v {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("{key} = {v}: want true or false")),
    }
}

/// A bare number in the retention section means days.
fn duration(v: &str) -> Result<i64, String> {
    let d = match v.parse::<i64>() {
        Ok(n) if n < 0 => return Err(format!("bad duration '{v}' (negative)")),
        Ok(n) => n.checked_mul(86400).ok_or_else(|| format!("bad duration '{v}'"))?,
        Err(_) => sys::parse_duration(v).ok_or_else(|| format!("bad duration '{v}'"))?,
    };
    // `now - retention` must not overflow
    Ok(d.clamp(0, sys::SANE_TIME))
}

/// A finite number in lo..=hi; errors name the key.
fn num(key: &str, v: &str, lo: f64, hi: f64) -> Result<f64, String> {
    match v.parse::<f64>() {
        Ok(x) if x.is_finite() && (lo..=hi).contains(&x) => Ok(x),
        Ok(x) if x.is_finite() => Err(format!("{key} = {v}: out of range ({lo} to {hi})")),
        _ if lo == f64::MIN => Err(format!("{key} = {v}: want a finite number")),
        _ => Err(format!("{key} = {v}: want a number from {lo} to {hi}")),
    }
}

/// A whole number in lo..=hi; errors name the key.
/// The fractions of a second `interval` may be, in milliseconds: those that
/// divide a second, so that every second starts with a sample.
pub const SUBSEC_MS: [u32; 5] = [100, 125, 200, 250, 500];

/// `interval` (config file or `--interval`): a whole number of seconds from
/// 1 to 3600, or a fraction of a second that divides it (0.1, 0.125, 0.2,
/// 0.25, 0.5). Returns (seconds, sub-second milliseconds): (1, ms) for a
/// fraction, (s, 0) otherwise.
pub fn parse_interval(v: &str) -> Option<(u32, u32)> {
    let x: f64 = v.trim().parse().ok()?;
    if !x.is_finite() {
        return None;
    }
    if x.fract() == 0.0 && (1.0..=3600.0).contains(&x) {
        return Some((x as u32, 0));
    }
    let ms = x * 1000.0;
    SUBSEC_MS.iter().find(|&&m| (m as f64 - ms).abs() < 1e-6).map(|&m| (1, m))
}

/// What `interval` takes, for messages.
pub const INTERVAL_TAKES: &str = "a whole number from 1 to 3600, or 0.1, 0.125, 0.2, 0.25 or 0.5";

fn whole(key: &str, v: &str, lo: u32, hi: u32) -> Result<u32, String> {
    let x = num(key, v, lo as f64, hi as f64).map_err(|_| format!("{key} = {v}: want a whole number from {lo} to {hi}"))?;
    if x.fract() != 0.0 {
        return Err(format!("{key} = {v}: want a whole number from {lo} to {hi}"));
    }
    Ok(x as u32)
}

pub fn apply(cfg: &mut Config, text: &str) -> Result<(), String> {
    // a section the parser does not know: its keys are not reported again
    let mut skip = false;
    for line in toml::lines(text) {
        let at = |e: String| format!("line {}: {e}", line.no);
        match line.kind {
            toml::Kind::Blank => {}
            toml::Kind::Bad => return Err(at("expected key = value".into())),
            toml::Kind::Header => {
                let s = line.section;
                if s == "power" {
                    return Err(at("[power] was removed: its keys go at the top level".into()));
                }
                if s == "power.plug" {
                    return Err(at("[power.plug] was removed: call it [plug]".into()));
                }
                skip = !SECTIONS.contains(&s) && !s.starts_with("collector.host.");
                if skip {
                    cfg.warnings.push(at(format!("unknown section [{s}], ignored")));
                }
            }
            toml::Kind::Pair(key, val_raw) => {
                let val = toml::string(val_raw);
                match apply_kv(cfg, line.section, key, &val, val_raw).map_err(at)? {
                    Known::Yes => {}
                    Known::Removed(why) => cfg.warnings.push(at(why.into())),
                    Known::No(_) if skip => {}
                    Known::No(what) if line.section.is_empty() => cfg.warnings.push(at(format!("unknown key {what}, ignored"))),
                    Known::No(what) => cfg.warnings.push(at(format!("unknown key {what} in [{}], ignored", line.section))),
                }
            }
        }
    }
    // the lines there are say whose they are; a missing line stays as it was
    for (section, marks) in [("budget", &mut cfg.storage_auto.budget), ("retention", &mut cfg.storage_auto.retention)] {
        each_line(text, section, |c, _, comment| marks[c] = has_auto_mark(comment));
    }
    for h in &cfg.collector.per_host {
        if !h.ssh_bin.is_empty() {
            bedside_client::transport::validate_remote_binary(&h.ssh_bin, h.ssh_shell).map_err(|e| format!("[collector.host.{}] ssh_bin: {e}", h.name))?;
        }
    }
    crate::features::fit_config(cfg);
    Ok(())
}

/// The sections the config has ([collector.host.NAME] apart).
const SECTIONS: [&str; 16] = [
    "", "retention", "budget", "cache", "api", "agents", "agent_prices", "alerts", "alerts.rules", "thresholds", "btop", "theme", "hosts", "collector",
    "discovery", "plug",
];

/// Whether [`apply_kv`] knew a key.
enum Known {
    Yes,
    /// not a key of its section (or of its value's table): which
    No(String),
    /// a removed key that changes nothing, ignored (why)
    Removed(&'static str),
}

/// One `key = value` of `[section]`; `val` is the value as a string,
/// `val_raw` as written. Keys that were removed and would change what the
/// daemon does if ignored are errors.
fn apply_kv(cfg: &mut Config, section: &str, key: &str, val: &str, val_raw: &str) -> Result<Known, String> {
    match section {
        "" => match key {
            "data_dir" => cfg.data_dir = PathBuf::from(expand(val)),
            "interval" => {
                (cfg.interval, cfg.subsec_ms) = parse_interval(val).ok_or_else(|| format!("{key} = {val}: want {INTERVAL_TAKES}"))?;
            }
            "fsync_seconds" => cfg.fsync_seconds = whole(key, val, 1, 86400)?,
            "price_per_kwh" => cfg.price_per_kwh = Some(num(key, val, 0.0, 1e9)?),
            "currency" => cfg.currency = val.to_string(),
            "tz" => {
                crate::agentzone::View::parse(val).map_err(|e| format!("tz = {val}: {e}"))?;
                cfg.tz = val.to_string();
            }
            "baseline_watts" => cfg.baseline_watts = num(key, val, 0.0, 1e6)?,
            // estimated wall power divides by it
            "psu_efficiency" => cfg.psu_efficiency = num(key, val, 0.1, 1.0)?,
            "agent_coord_dir" => cfg.agent_coord_dir = PathBuf::from(expand(val)),
            "cgroup_root" => cfg.cgroup_root = PathBuf::from(val),
            "jobs" => cfg.jobs = flag(key, val)?,
            "agents" => cfg.agents = flag(key, val)?,
            "mouse" => cfg.mouse = flag(key, val)?,
            "mem_graphs" => cfg.mem_graphs = val.to_string(),
            _ if key == "dir" => return Err("dir was removed: write data_dir".into()),
            _ if key == "style" => return Ok(Known::Removed("style was removed (the TUI has one look), ignored")),
            _ => return Ok(Known::No(key.into())),
        },
        "retention" => {
            let slot = match key {
                "raw" => &mut cfg.tiers.raw.retention,
                "1m" => &mut cfg.tiers.m1.retention,
                "15m" => &mut cfg.tiers.m15.retention,
                "jobs" => &mut cfg.jobs_retention,
                "agents" => &mut cfg.agents_retention,
                _ => return Ok(Known::No(key.into())),
            };
            *slot = duration(val).map_err(|e| format!("[retention] {key}: {e}"))?;
        }
        "budget" => {
            if key == "total" {
                // "auto" (the default): the daemon's recommendation for this machine
                cfg.storage_auto.total = val.eq_ignore_ascii_case("auto");
                if cfg.storage_auto.total {
                    cfg.budgets.total = None;
                    return Ok(Known::Yes);
                }
            }
            if cfg.budgets.slot(key).is_none() {
                return Ok(Known::No(key.into()));
            }
            let b = crate::budget::parse_size(val)?;
            if let Some(slot) = cfg.budgets.slot(key) {
                *slot = b;
            }
        }
        "cache" => match key {
            "ttl" => cfg.cache_ttl = sys::parse_duration(val).ok_or_else(|| format!("[cache] ttl: bad duration '{val}'"))?,
            _ => return Ok(Known::No(key.into())),
        },
        "api" => match key {
            "socket" => cfg.socket = expand(val),
            "listen" => cfg.listen = toml::array(val_raw),
            "proc_args" => cfg.proc_args = disclosure(key, val)?,
            "proc_env" => cfg.proc_env = disclosure(key, val)?,
            "auth" => {
                if crate::auth::Mode::parse(val).is_none() {
                    return Err(format!("auth = \"{val}\": must be \"required\" or \"off\""));
                }
                cfg.auth = val.to_string()
            }
            "tokens" => cfg.tokens = PathBuf::from(expand(val)),
            "encrypt" => return Err(format!("[api] {ENCRYPT_REMOVED}")),
            "agent_details" => cfg.agent_details = disclosure(key, val)?,
            _ => return Ok(Known::No(key.into())),
        },
        "agents" => match key {
            "scan_seconds" => cfg.agents_scan = whole(key, val, 1, 3600)? as i64,
            "read_kib" => cfg.agents_read_kib = whole(key, val, 64, 1 << 20)? as usize,
            "watch" => cfg.agents_watch = flag(key, val)?,
            _ if key == "enabled" => return Err("[agents] enabled was removed: write agents = false at the top level".into()),
            _ => return Ok(Known::No(key.into())),
        },
        "agent_prices" => crate::features::agent_price_entry(&mut cfg.agent_prices, key, val)?,
        "alerts" => {
            let a = &mut cfg.alerts;
            match key {
                "enabled" => a.enabled = Some(flag(key, val)?),
                "command" => a.command = val.to_string(),
                "desktop" => a.desktop = flag(key, val)?,
                "notify_clear" => a.notify_clear = flag(key, val)?,
                "min_gap" => {
                    a.min_gap = sys::parse_duration(val).filter(|d| *d <= 7 * 86400).ok_or_else(|| format!("[alerts] min_gap: bad duration '{val}'"))?
                }
                "max_per_hour" => a.max_per_hour = whole(key, val, 1, 3600)?,
                "quiet" => a.quiet = if val.is_empty() || val == "off" { None } else { Some(quiet_hours(val)?) },
                "history" => a.history = whole(key, val, 0, 1000)? as usize,
                "host_check" => {
                    a.host_check =
                        sys::parse_duration(val).filter(|d| (5..=3600).contains(d)).ok_or_else(|| format!("[alerts] host_check: want 5s to 1h, not '{val}'"))?
                }
                _ => return Ok(Known::No(key.into())),
            }
        }
        "alerts.rules" => {
            crate::features::alert_rule_check(key, val)?;
            cfg.alerts.rules.retain(|(k, _)| k != key);
            cfg.alerts.rules.push((key.to_string(), val.to_string()));
        }
        "thresholds" => {
            // a number, or false / "off" to turn a built-in default off
            let limit = match val {
                "false" | "off" => None,
                v => Some(num(key, v, f64::MIN, f64::MAX)?),
            };
            cfg.thresholds.retain(|t| t.pattern != key);
            cfg.thresholds.push(crate::series::Threshold { pattern: key.to_string(), limit });
        }
        // every entry is kept: the TUI applies them in order
        "btop" => {
            crate::features::btop_check(key, val).map_err(|e| format!("[btop] {e}"))?;
            if !crate::features::btop_key(key) {
                return Ok(Known::No(key.into()));
            }
            cfg.btop_entries.push((key.to_string(), val.to_string()));
        }
        "theme" => {
            // an unknown key is left out: it would make the palette custom
            if !crate::features::theme_key(key) {
                return Ok(Known::No(key.into()));
            }
            cfg.theme_entries.retain(|(k, _)| k != key);
            cfg.theme_entries.push((key.to_string(), val.to_string()));
        }
        "hosts" => {
            let (h, unknown) = parse_host(key, val_raw)?;
            cfg.hosts.push(h);
            if !unknown.is_empty() {
                return Ok(Known::No(format!("{unknown} (host {key})")));
            }
        }
        "collector" => {
            let c = &mut cfg.collector;
            match key {
                "enabled" => c.enabled = Some(flag(key, val)?),
                "hosts" => c.hosts = toml::array(val_raw),
                "every" => {
                    c.every =
                        sys::parse_duration(val).filter(|d| (60..=86400).contains(d)).ok_or_else(|| format!("[collector] every: want 1m to 1d, not '{val}'"))?
                }
                "concurrency" => c.concurrency = whole(key, val, 1, 64)?,
                "budget" => c.budget = crate::budget::parse_size(val)?,
                "retention_1m" => c.m1_retention = duration(val).map_err(|e| format!("[collector] {key}: {e}"))?,
                "retention_15m" => c.m15_retention = duration(val).map_err(|e| format!("[collector] {key}: {e}"))?,
                "catchup" => {
                    c.catchup = sys::parse_duration(val)
                        .filter(|d| (3600..=366 * 86400).contains(d))
                        .ok_or_else(|| format!("[collector] catchup: want 1h to 1y, not '{val}'"))?
                }
                "pause_ms" => c.pause_ms = whole(key, val, 0, 60_000)?,
                "dir" => c.dir = PathBuf::from(expand(val)),
                _ => return Ok(Known::No(key.into())),
            }
        }
        s if s.starts_with("collector.host.") => {
            let name = &s["collector.host.".len()..];
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) || name.starts_with('.') {
                return Err(format!("[{s}]: a host name takes letters, digits, '.', '_' and '-'"));
            }
            let h = cfg.collector.host_mut(name);
            match key {
                "addr" => h.addr = val.to_string(),
                "token" => h.token = token(val),
                "ssh" => h.ssh = val.to_string(),
                "ssh_shell" => {
                    h.ssh_shell = if val.trim().is_empty() || val.trim().eq_ignore_ascii_case("auto") {
                        None
                    } else {
                        Some(
                            val.parse::<bedside_client::transport::SshShell>()
                                .map_err(|_| format!("[{s}] ssh_shell = \"{val}\": want \"auto\", \"posix\", \"cmd\" or \"powershell\""))?,
                        )
                    };
                }
                "ssh_bin" => h.ssh_bin = val.to_string(),
                "retention_1m" => h.m1_retention = Some(duration(val).map_err(|e| format!("[{s}] {key}: {e}"))?),
                "retention_15m" => h.m15_retention = Some(duration(val).map_err(|e| format!("[{s}] {key}: {e}"))?),
                _ => return Ok(Known::No(key.into())),
            }
        }
        "discovery" => {
            let d = &mut cfg.discovery;
            match key {
                "advertise" => d.advertise = flag(key, val).map_err(|e| format!("[discovery] {e}"))?,
                "browse" => d.browse = flag(key, val).map_err(|e| format!("[discovery] {e}"))?,
                "name" => {
                    // one DNS label: no dots, no control characters
                    if val.len() > 63 || val.contains('.') || val.chars().any(char::is_control) {
                        return Err(format!("[discovery] name = \"{val}\": at most 63 bytes, no '.'"));
                    }
                    d.name = val.to_string()
                }
                "token" => d.token = token(val),
                "keys" => d.keys = PathBuf::from(expand(val)),
                _ => return Ok(Known::No(key.into())),
            }
        }
        "plug" => match key {
            "type" => cfg.plug.kind = val.to_string(),
            "url" => cfg.plug.url = val.to_string(),
            "channel" => cfg.plug.channel = whole(key, val, 0, 255)?,
            "interval" => cfg.plug.interval = whole(key, val, 1, 3600)?,
            _ => return Ok(Known::No(key.into())),
        },
        _ => return Ok(Known::No(key.into())),
    }
    Ok(Known::Yes)
}

/// `text` with the keys of `[section]` set (Some) or removed (None), every
/// other line, comment and section kept as it is. A set key keeps its
/// line, spelling and trailing comment; a missing one is added after the
/// section's last line, or in a new section at the end.
pub fn set_keys(text: &str, section: &str, keys: &[(&str, Option<String>)]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut done = vec![false; keys.len()];
    // where the first [section] ends: after its last key line
    let mut insert_at: Option<usize> = None;
    let (mut seen, mut in_first) = (false, false);
    let body = text.strip_suffix('\n').unwrap_or(text);
    for l in toml::lines(body).filter(|_| !text.is_empty()) {
        if let toml::Kind::Header = l.kind {
            in_first = l.section == section && !seen;
            if in_first {
                seen = true;
                insert_at = Some(out.len() + 1);
            }
        } else if l.section == section && !matches!(l.kind, toml::Kind::Blank) {
            if in_first {
                insert_at = Some(out.len() + 1);
            }
            if let toml::Kind::Pair(k, _) = l.kind
                && let Some(ki) = keys.iter().position(|(name, _)| *name == k)
            {
                done[ki] = true;
                let Some(v) = &keys[ki].1 else {
                    // the line goes
                    if in_first {
                        insert_at = Some(out.len());
                    }
                    continue;
                };
                let comment = &l.text[l.code.len()..];
                let eq = l.code.find('=').unwrap_or(l.code.len());
                let mut new = format!("{} = {v}", l.code[..eq].trim_end());
                if !comment.is_empty() {
                    // the comment stays in its column when the value fits
                    let pad = l.code.len().max(new.len() + 1);
                    while new.len() < pad {
                        new.push(' ');
                    }
                    new.push_str(comment);
                }
                out.push(new);
                continue;
            }
        }
        out.push(l.text.to_string());
    }
    let missing: Vec<String> = keys.iter().zip(&done).filter(|(_, d)| !**d).filter_map(|((k, v), _)| v.as_ref().map(|v| format!("{k} = {v}"))).collect();
    if !missing.is_empty() {
        match insert_at {
            Some(at) => {
                for (n, l) in missing.into_iter().enumerate() {
                    out.insert(at + n, l);
                }
            }
            None => {
                if out.last().is_some_and(|l| !l.trim().is_empty()) {
                    out.push(String::new());
                }
                out.push(format!("[{section}]"));
                out.extend(missing);
            }
        }
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

/// A retention as written to the config: whole days bare ("30"), else "90m".
pub fn fmt_retention(secs: i64) -> String {
    match secs {
        _ if secs % 86400 == 0 => (secs / 86400).to_string(),
        _ if secs % 60 == 0 => format!("\"{}m\"", secs / 60),
        _ => format!("\"{secs}s\""),
    }
}

/// The `[retention]` and `[budget]` settings the TUI's storage page edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Storage {
    /// raw, 1m, 15m, jobs (seconds)
    pub retention: [i64; 4],
    pub budgets: crate::budget::Budgets,
}

impl Storage {
    pub fn of(cfg: &Config) -> Storage {
        Storage { retention: [cfg.tiers.raw.retention, cfg.tiers.m1.retention, cfg.tiers.m15.retention, cfg.jobs_retention], budgets: cfg.budgets }
    }
}

/// Which storage settings are the planner's (docs/STORAGE.md, "One total
/// per machine"): the daemon replans them from the disk and the growth
/// it measures. Set by hand: `[budget] total` with a size or "off", and a
/// raw, 1m, 15m or jobs line of `[retention]` or `[budget]` without the
/// [`AUTO_MARK`] comment. A missing line is the planner's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageAuto {
    /// `[budget] total = "auto"` (or no `total` line)
    pub total: bool,
    pub budget: [bool; 4],
    pub retention: [bool; 4],
}

impl Default for StorageAuto {
    fn default() -> StorageAuto {
        StorageAuto { total: true, budget: [true; 4], retention: [true; 4] }
    }
}

/// Write the settings of `st` that differ from `old` into the config file
/// at `path` (created when missing), changing only those `[retention]` and
/// `[budget]` keys. A budget set to unlimited loses its line.
#[cfg(test)]
pub fn save_storage(path: &std::path::Path, old: &Storage, st: &Storage) -> io::Result<()> {
    save_storage_marked(path, old, st, None)
}

/// The comment that marks a `[budget]` line a planner chose (the storage
/// page, `bedside storage`): the planner may change it when the total
/// moves; a budget without it was set by hand and stays.
pub const AUTO_MARK: &str = "# auto";

/// Which of the raw, 1m, 15m and jobs budgets in `text` are a planner's:
/// those whose `[budget]` line ends its comment with [`AUTO_MARK`], and
/// those without a line. A line without the mark (`"off"` included) was
/// set by hand.
#[cfg(test)]
pub fn budget_auto_marks(text: &str) -> [bool; 4] {
    let mut out = [true; 4];
    each_line(text, "budget", |c, _code, comment| out[c] = has_auto_mark(comment));
    out
}

/// The planner's settings in config text `text` ([`StorageAuto`]); a
/// text that does not parse gives the defaults (every setting the
/// planner's).
pub fn storage_auto_marks(text: &str) -> StorageAuto {
    let mut cfg = Config::default();
    match apply(&mut cfg, text) {
        Ok(()) => cfg.storage_auto,
        Err(_) => StorageAuto::default(),
    }
}

/// Whether a line's comment ends with [`AUTO_MARK`] (`# auto`, or a
/// comment of the user's followed by it: `# mine # auto`).
fn has_auto_mark(comment: &str) -> bool {
    let c = comment.trim();
    c == AUTO_MARK || c.strip_suffix(AUTO_MARK).is_some_and(|rest| rest.ends_with([' ', '\t']))
}

/// Calls `f(category, code, comment)` for each raw, 1m, 15m or jobs line
/// under `[section]` (any of its sections).
fn each_line(text: &str, section: &str, mut f: impl FnMut(usize, &str, &str)) {
    for l in toml::lines(text) {
        if let Some(c) = category(&l, section) {
            f(c, l.code, &l.text[l.code.len()..]);
        }
    }
}

/// The category (raw, 1m, 15m, jobs) a `[section]` line sets.
fn category(l: &toml::Line, section: &str) -> Option<usize> {
    match l.kind {
        toml::Kind::Pair(k, _) if l.section == section => crate::budget::NAMES.iter().position(|n| *n == k),
        _ => None,
    }
}

/// `text` with [`AUTO_MARK`] on the `[section]` lines of the categories in
/// `auto` (after a comment already there) and taken off the others; other
/// comments stay.
fn mark_auto(text: &str, section: &str, auto: [bool; 4]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for l in toml::lines(text) {
        let (line, code) = (l.text, l.code);
        let Some(c) = category(&l, section) else {
            lines.push(line.to_string());
            continue;
        };
        let comment = line[code.len()..].trim_end_matches('\r');
        let marked = has_auto_mark(comment);
        lines.push(if auto[c] && comment.trim().is_empty() {
            format!("{}   {AUTO_MARK}", code.trim_end())
        } else if auto[c] && !marked {
            format!("{} {AUTO_MARK}", line.trim_end())
        } else if !auto[c] && comment.trim() == AUTO_MARK {
            code.trim_end().to_string()
        } else if !auto[c] && marked {
            let l = line.trim_end();
            l[..l.len() - AUTO_MARK.len()].trim_end().to_string()
        } else {
            line.to_string()
        });
    }
    lines.join("\n")
}

/// [`save_storage`], and with `auto` whose each setting is: the
/// planner's lines carry [`AUTO_MARK`] (a retention or budget of the
/// planner's with no line keeps having none; `total` "auto" is written
/// only over a line already there), the others lose it.
pub fn save_storage_marked(path: &std::path::Path, old: &Storage, st: &Storage, auto: Option<StorageAuto>) -> io::Result<()> {
    let text = match sys::read_file(path, 1 << 20) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let names = crate::budget::NAMES;
    let old_auto = storage_auto_marks(&text);
    let mut line = [[false; 4]; 2];
    for (k, section) in ["budget", "retention"].into_iter().enumerate() {
        each_line(&text, section, |c, _, _| line[k][c] = true);
    }
    let (bline, rline) = (line[0], line[1]);
    let def = Storage::of(&Config::default());
    let mut ret: Vec<(&str, Option<String>)> = Vec::new();
    for i in 0..4 {
        let changed = st.retention[i] != old.retention[i];
        let write = match auto {
            // the planner's at the default with no line: still no line
            Some(a) if a.retention[i] => changed && (rline[i] || st.retention[i] != def.retention[i]) || rline[i] && !old_auto.retention[i],
            Some(_) => changed || !rline[i] || old_auto.retention[i],
            None => changed,
        };
        if write {
            ret.push((names[i], Some(fmt_retention(st.retention[i]))));
        }
    }
    let size = |b: Option<u64>| b.map(|b| format!("\"{}\"", crate::budget::fmt_size(b)));
    let mut bud: Vec<(&str, Option<String>)> =
        (0..4).filter(|&i| st.budgets.cat[i] != old.budgets.cat[i]).map(|i| (names[i], size(st.budgets.cat[i]))).collect();
    if let Some(a) = auto {
        // no budget: no line when it is the planner's, `"off"` when set by
        // hand (a missing line reads as the planner's)
        for i in (0..4).filter(|&i| st.budgets.cat[i].is_none()) {
            bud.retain(|(n, _)| *n != names[i]);
            if a.budget[i] && bline[i] {
                bud.push((names[i], None));
            } else if !a.budget[i] && (!bline[i] || old.budgets.cat[i].is_some()) {
                bud.push((names[i], Some("\"off\"".into())));
            }
        }
    }
    let total_auto = auto.map(|a| a.total);
    match total_auto {
        Some(true) if !old_auto.total => bud.push(("total", Some("\"auto\"".into()))),
        Some(true) => {}
        Some(false) if old_auto.total || st.budgets.total != old.budgets.total => {
            bud.push(("total", Some(size(st.budgets.total).unwrap_or_else(|| "\"off\"".into()))));
        }
        _ if st.budgets.total != old.budgets.total => bud.push(("total", size(st.budgets.total))),
        _ => {}
    }
    let before = text.clone();
    let text = if ret.is_empty() { text } else { set_keys(&text, "retention", &ret) };
    let text = if bud.is_empty() { text } else { set_keys(&text, "budget", &bud) };
    let text = match auto {
        Some(a) => mark_auto(&mark_auto(&text, "budget", a.budget), "retention", a.retention),
        None => text,
    };
    if text == before && path.exists() {
        return Ok(());
    }
    // a mistake here must not leave a config the daemon refuses
    let mut check = Config::default();
    apply(&mut check, &text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
    let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("config.toml");
    sys::mkdirp(dir)?;
    sys::write_atomic(dir, file, text.as_bytes())
}

/// Re-read only `[retention]` and `[budget]` from the config file at
/// `path`, with whose each setting is; a missing file is the defaults.
pub fn load_storage(path: &std::path::Path) -> io::Result<(Storage, StorageAuto)> {
    if !path.exists() {
        return Ok((Storage::of(&Config::default()), StorageAuto::default()));
    }
    let mut cfg = load(Some(&path.to_string_lossy()))?;
    finish(&mut cfg);
    Ok((Storage::of(&cfg), cfg.storage_auto))
}

#[cfg(test)]
mod tests {
    /// bedside-client finds the local daemon where `connect --stdio` and
    /// the other commands look (the same environment and config file).
    #[test]
    fn client_default_local_matches() {
        let Ok(cfg) = load(None) else { return };
        let path = cfg.socket.strip_prefix("unix:").unwrap_or(&cfg.socket);
        assert_eq!(bedside_client::Addr::default_local(), bedside_client::Addr::Local(path.into()));
    }

    use super::*;
    #[cfg(feature = "net")]
    #[test]
    fn config_parse() {
        let mut cfg = Config::default();
        apply(
            &mut cfg,
            r#"# bedside config
price_per_kwh = 0.55   # USD
baseline_watts = 25
mem_graphs = "split"
[retention]
raw = "14d"
1m = 365
[cache]
ttl = "10m"
[api]
listen = ["100.64.0.1:7777", "127.0.0.1:7778"]
[hosts]
gpu-box = "100.64.0.1:7777"
nas = "nas.example:7777"
lab = { addr = "100.64.0.3:7777", token = "file:/keys/lab" }  # comment, with = inside
"odd" = { token = 'env:BEDSIDE_KEY', addr = "[fd7a::1]:7777", other = "x, y" }
[plug]
type = "shelly"
url = "http://192.0.2.10"
"#,
        )
        .unwrap();
        assert_eq!(cfg.price_per_kwh, Some(0.55));
        assert_eq!(cfg.baseline_watts, 25.0);
        assert_eq!(cfg.mem_graphs, "split");
        assert_eq!(cfg.cache_ttl, 600);
        assert_eq!(cfg.tiers.raw.retention, 14 * 86400);
        assert_eq!(cfg.tiers.m1.retention, 365 * 86400);
        assert_eq!(cfg.listen, vec!["100.64.0.1:7777", "127.0.0.1:7778"]);
        assert_eq!(cfg.hosts.len(), 4);
        assert_eq!(cfg.hosts[1].name, "nas");
        assert_eq!(cfg.hosts[1].token, "");
        assert_eq!((cfg.hosts[2].addr.as_str(), cfg.hosts[2].token.as_str()), ("100.64.0.3:7777", "file:/keys/lab"));
        assert_eq!((cfg.hosts[3].name.as_str(), cfg.hosts[3].addr.as_str(), cfg.hosts[3].token.as_str()), ("odd", "[fd7a::1]:7777", "env:BEDSIDE_KEY"));
        assert_eq!(cfg.plug.kind, "shelly");
        assert_eq!(cfg.warnings, ["line 16: unknown key other (host odd) in [hosts], ignored"]);
        assert!(cfg.thresholds.is_empty());
        apply(&mut cfg, "[thresholds]\ncpu = 80  # busy\n\"t.cpu\" = 85\n\"g*.t\" = 80\n'd.*.u' = off\nmem.press = false\n").unwrap();
        let th: Vec<(&str, Option<f64>)> = cfg.thresholds.iter().map(|t| (t.pattern.as_str(), t.limit)).collect();
        assert_eq!(th, [("cpu", Some(80.0)), ("t.cpu", Some(85.0)), ("g*.t", Some(80.0)), ("d.*.u", None), ("mem.press", None)]);
        assert!(apply(&mut cfg, "[thresholds]\ncpu = lots").is_err());
        assert!(apply(&mut cfg, "nonsense").is_err());
        assert!(apply(&mut cfg, "[hosts]\nx = { token = \"file:/k\" }").is_err(), "no addr");
        assert!(apply(&mut cfg, "[api]\nauth = \"maybe\"").is_err());
        let e = apply(&mut cfg, "[api]\nauth = \"optional\"").unwrap_err();
        assert!(e.contains("\"optional\"") && e.contains("\"required\" or \"off\""), "{e}");
        apply(&mut cfg, "[api]\nauth = \"off\"\ntokens = \"/etc/t\"").unwrap();
        assert!(apply(&mut cfg, "[api]\nagent_details = \"some\"").is_err());
        let d = Config::default();
        assert_eq!((d.proc_args.as_str(), d.proc_env.as_str(), d.agent_details.as_str()), ("auto", "auto", "auto"));
        for key in ["proc_args", "proc_env", "agent_details"] {
            let e = apply(&mut cfg, &format!("[api]\n{key} = \"some\"")).unwrap_err();
            assert!(e.contains(key) && e.contains("\"auto\""), "{e}");
            for v in DISCLOSURES {
                apply(&mut cfg, &format!("[api]\n{key} = \"{v}\"")).unwrap();
            }
        }
        apply(&mut cfg, "[api]\nproc_args = \"local\"\nproc_env = \"all\"").unwrap();
        assert_eq!((cfg.proc_args.as_str(), cfg.proc_env.as_str()), ("local", "all"));
        apply(&mut cfg, "agents = false\n[api]\nagent_details = \"none\"\n[retention]\nagents = 7\n[agents]\nscan_seconds = 10\n[agent_prices]\n\"gpt-x\" = \"1, 8, 0.1\"\n").unwrap();
        assert!(!cfg.agents);
        assert_eq!((cfg.agent_details.as_str(), cfg.agents_retention, cfg.agents_scan), ("none", 7 * 86400, 10));
        // [agent_prices] is read only with agent tracking built in
        if cfg!(feature = "agents") {
            assert_eq!(cfg.agent_prices, [("gpt-x".to_string(), [1.0, 8.0, 0.1, 1.25, 2.0])]);
            assert!(apply(&mut cfg, "[agent_prices]\nm = \"cheap\"").is_err());
        }
        assert_eq!((cfg.auth.as_str(), cfg.tokens.to_str().unwrap()), ("off", "/etc/t"));
    }

    /// Regression: `scan_seconds = nan` clamped to NaN and became 0 (an
    /// agent pass every tick); out-of-range numbers were clamped silently.
    /// Every numeric key now rejects non-finite, out-of-range and (for
    /// counts) fractional values, naming the key and line.
    #[test]
    fn config_numbers_must_be_finite_and_in_range() {
        let keys = [
            ("", "interval", "1", "3600"),
            ("", "fsync_seconds", "1", "86400"),
            ("", "price_per_kwh", "0", "1000000000"),
            ("", "baseline_watts", "0", "1000000"),
            ("", "psu_efficiency", "0.1", "1"),
            ("[agents]", "scan_seconds", "1", "3600"),
            ("[agents]", "read_kib", "64", "1048576"),
            ("[plug]", "channel", "0", "255"),
            ("[plug]", "interval", "1", "3600"),
        ];
        for (sec, key, lo, hi) in keys {
            // the ends of the range are fine
            for v in [lo, hi] {
                let mut cfg = Config::default();
                if let Err(e) = apply(&mut cfg, &format!("{sec}\n{key} = {v}\n")) {
                    panic!("{sec} {key} = {v}: {e}");
                }
            }
            let mut bad = vec!["nan", "NaN", "inf", "-inf", "infinity", "1e400", "-1", "lots"];
            let below = format!("{}", lo.parse::<f64>().unwrap() - 0.05);
            let above = format!("{}", hi.parse::<f64>().unwrap() * 2.0 + 1.0);
            bad.extend([below.as_str(), above.as_str()]);
            for v in bad {
                let mut cfg = Config::default();
                let e = apply(&mut cfg, &format!("{sec}\n{key} = {v}\n")).err().unwrap_or_else(|| panic!("{sec} {key} = {v} accepted"));
                assert!(e.starts_with(&format!("line 2: {key} = {v}: want ")) || e.starts_with(&format!("line 2: {key} = {v}: out of range")), "{e}");
            }
        }
        // counts are whole numbers
        let mut cfg = Config::default();
        assert_eq!(
            apply(&mut cfg, "interval = 2.5").unwrap_err(),
            "line 1: interval = 2.5: want a whole number from 1 to 3600, or 0.1, 0.125, 0.2, 0.25 or 0.5"
        );
        // fractions of a second that divide it
        for (v, ms) in [("0.25", 250), ("0.1", 100), (".125", 125), ("0.2", 200), ("0.5", 500), ("0.500", 500)] {
            let mut c = Config::default();
            apply(&mut c, &format!("interval = {v}")).unwrap();
            assert_eq!((c.interval, c.subsec_ms), (1, ms), "{v}");
            apply(&mut c, "interval = 3").unwrap();
            assert_eq!((c.interval, c.subsec_ms), (3, 0));
        }
        for v in ["0.3", "0.05", "0", "0.75", "1.5", "nan"] {
            assert!(parse_interval(v).is_none(), "{v}");
        }
        assert_eq!(apply(&mut cfg, "[agents]\nscan_seconds = nan").unwrap_err(), "line 2: scan_seconds = nan: want a whole number from 1 to 3600");
        assert_eq!(apply(&mut cfg, "psu_efficiency = 90").unwrap_err(), "line 1: psu_efficiency = 90: out of range (0.1 to 1)");
        apply(
            &mut cfg,
            "interval = 2\nfsync_seconds = 60\npsu_efficiency = 0.85\n[agents]\nscan_seconds = 10\nread_kib = 8192\nwatch = false\n[plug]\nchannel = 1\ninterval = 5\n",
        )
        .unwrap();
        assert_eq!((cfg.interval, cfg.fsync_seconds, cfg.psu_efficiency, cfg.agents_scan, cfg.agents_read_kib), (2, 60, 0.85, 10, 8192));
        assert!(!cfg.agents_watch);
        assert_eq!((cfg.plug.channel, cfg.plug.interval), (1, 5));
        // thresholds take any finite number
        apply(&mut cfg, "[thresholds]\ncpu = -5\n").unwrap();
        for v in ["nan", "inf", "-inf"] {
            assert_eq!(apply(&mut cfg, &format!("[thresholds]\ncpu = {v}")).unwrap_err(), format!("line 2: cpu = {v}: want a finite number"));
        }
        // retention: a huge one is kept (and clamped to SANE_TIME), a negative one
        // or one that overflows is an error
        apply(&mut cfg, "[retention]\nraw = 999999999y\n").unwrap();
        assert_eq!(cfg.tiers.raw.retention, 999_999_999 * 365 * 86400);
        let e = apply(&mut cfg, "[retention]\n1m = -106751991167300").unwrap_err();
        assert!(e.starts_with("line 2: [retention] 1m: bad duration"), "{e}");
        assert!(apply(&mut cfg, "[retention]\nraw = 999999999999999999").is_err());
        assert!(apply(&mut cfg, "[retention]\njobs = nan").is_err());
        assert!(apply(&mut cfg, "[cache]\nttl = inf").unwrap_err().starts_with("line 2: [cache] ttl: bad duration"));
    }

    /// Removed keys that would change what bedside does are errors, the
    /// others and unknown keys warnings; booleans are true or false.
    #[test]
    fn removed_and_unknown_keys() {
        let err = |text: &str| apply(&mut Config::default(), text).unwrap_err();
        assert_eq!(err("dir = \"/srv/b\""), "line 1: dir was removed: write data_dir");
        assert_eq!(err("interval = 2\n[power]\nprice_per_kwh = 0.3"), "line 2: [power] was removed: its keys go at the top level");
        assert_eq!(err("[power.plug]\ntype = \"shelly\""), "line 1: [power.plug] was removed: call it [plug]");
        assert_eq!(err("[agents]\nenabled = false"), "line 2: [agents] enabled was removed: write agents = false at the top level");
        let mut cfg = Config::default();
        apply(&mut cfg, "style = \"btop\"\nintervall = 2\n[api]\nlisten_on = 1\n[colours]\na = 1\nb = 2\n[collector.host.nas]\nsh = \"x\"\n").unwrap();
        cfg.warnings.retain(|w| !w.contains("built without"));
        assert_eq!(
            cfg.warnings,
            [
                "line 1: style was removed (the TUI has one look), ignored",
                "line 2: unknown key intervall, ignored",
                "line 4: unknown key listen_on in [api], ignored",
                "line 5: unknown section [colours], ignored",
                "line 9: unknown key sh in [collector.host.nas], ignored",
            ]
        );
        for line in ["jobs = yes", "agents = 0", "mouse = False", "[agents]\nwatch = off", "[alerts]\ndesktop = 1", "[collector]\nenabled = no"] {
            let e = err(line);
            assert!(e.ends_with("want true or false"), "{line}: {e}");
        }
        let mut cfg = Config::default();
        apply(&mut cfg, "jobs = false\nagents = false\n[alerts]\nenabled = true\n").unwrap();
        assert!(!cfg.jobs && !cfg.agents && cfg.alerts.enabled == Some(true));
        // the TUI's own sections are checked by the TUI's readers
        let mut cfg = Config::default();
        apply(&mut cfg, "[btop]\nrounded_corners = true\nnet_iface = \"en0\"\nfancy = 1\n[theme]\npreset = \"auto\"\ncpu_mid = \"#123456\"\nmain_bg = \"#000000\"\nsparkle = \"#fff\"\n").unwrap();
        let want: &[&str] =
            if cfg!(feature = "tui") { &["line 4: unknown key fancy in [btop], ignored", "line 9: unknown key sparkle in [theme], ignored"] } else { &[] };
        assert_eq!(cfg.warnings, want);
        if cfg!(feature = "tui") {
            for line in ["rounded_corners = yes", "vim_keys = True", "follow_btop = maybe"] {
                assert!(err(&format!("[btop]\n{line}")).starts_with("line 2: [btop] "), "{line}");
            }
            apply(&mut Config::default(), "[btop]\nfollow_btop = \"auto\"\nvim_keys = true\n").unwrap();
        }
        // a basic string's escapes are read
        let mut cfg = Config::default();
        apply(&mut cfg, "currency = \"\\\"€\\\"\"   # quoted\ndata_dir = 'C:\\b'\n").unwrap();
        assert_eq!((cfg.currency.as_str(), cfg.data_dir.to_str().unwrap()), ("\"€\"", "C:\\b"));
    }

    #[test]
    fn budget_section() {
        let mut cfg = Config::default();
        assert!(!cfg.budgets.any(), "no budget by default");
        apply(&mut cfg, "[budget]\nraw = \"500MB\"\n1m = 2G\n15m = 800k\njobs = 50\ntotal = \"off\"\n").unwrap();
        assert_eq!(cfg.budgets.cat, [Some(500 << 20), Some(2 << 30), Some(800 << 10), Some(50 << 20)]);
        assert_eq!(cfg.budgets.total, None);
        apply(&mut cfg, "[budget]\ntotal = 1.5G").unwrap();
        assert_eq!(cfg.budgets.total, Some(3 << 29));
        let e = apply(&mut cfg, "[budget]\nraw = lots").unwrap_err();
        assert!(e.starts_with("line 2: bad size 'lots'"), "{e}");
        assert!(apply(&mut cfg, "[budget]\nraw = -1G").is_err());
        assert!(apply(&mut cfg, "[budget]\nraw = 99999999999999T").is_err(), "overflow");
        apply(&mut cfg, "[budget]\nagents = 1G\nraww = nonsense").unwrap();
        assert_eq!(
            cfg.warnings[cfg.warnings.len() - 2..],
            ["line 2: unknown key agents in [budget], ignored", "line 3: unknown key raww in [budget], ignored"]
        );
        apply(&mut cfg, "[retention]\njobs = 20").unwrap();
        assert_eq!(cfg.jobs_retention, 20 * 86400);
    }

    /// Saving the storage page's settings changes only those keys: comments,
    /// other sections and key spellings stay; a removed budget loses its line.
    #[test]
    fn storage_settings_rewrite_only_their_keys() {
        let text = "# my bedside\nprice_per_kwh = 0.3   # cheap\n\n[retention]   # days\nraw = 30      # a month\n\"1m\" = 730\n# keep agents short\nagents = 7\n\n[budget]\njobs = \"100M\" # tiny\n\n[hosts]\nnas = \"nas:7777\"\n";
        let dir = crate::store::TmpDir::new("cfg-storage");
        let p = dir.0.join("config.toml");
        std::fs::write(&p, text).unwrap();
        let before = load(Some(p.to_str().unwrap())).unwrap();
        let mut st = Storage::of(&before);
        assert_eq!(st.retention, [30 * 86400, 730 * 86400, 3650 * 86400, 180 * 86400]);
        st.retention[0] = 7 * 86400;
        st.retention[2] = 90 * 60; // not whole days
        st.budgets.cat[0] = Some(250 << 20);
        st.budgets.cat[3] = None;
        st.budgets.total = Some(2 << 30);
        save_storage(&p, &Storage::of(&before), &st).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(
            out,
            "# my bedside\nprice_per_kwh = 0.3   # cheap\n\n[retention]   # days\nraw = 7       # a month\n\"1m\" = 730\n# keep agents short\nagents = 7\n15m = \"90m\"\n\n[budget]\nraw = \"250M\"\ntotal = \"2G\"\n\n[hosts]\nnas = \"nas:7777\"\n"
        );
        let after = load(Some(p.to_str().unwrap())).unwrap();
        assert_eq!(Storage::of(&after), st);
        // a TCP host needs the net feature
        assert_eq!((after.price_per_kwh, after.agents_retention, after.hosts.len()), (Some(0.3), 7 * 86400, cfg!(feature = "net") as usize));
        // no file yet: sections are created; unchanged settings write nothing
        let q = dir.0.join("new.toml");
        let mut s2 = Storage::of(&Config::default());
        save_storage(&q, &s2, &s2).unwrap();
        assert_eq!(std::fs::read_to_string(&q).unwrap(), "");
        s2.budgets.cat[1] = Some(1 << 30);
        save_storage(&q, &Storage::of(&Config::default()), &s2).unwrap();
        assert_eq!(std::fs::read_to_string(&q).unwrap(), "[budget]\n1m = \"1G\"\n");
        // set_keys: a key in a repeated section is changed where it is
        assert_eq!(
            set_keys("[budget]\nraw = 1\n[x]\n[budget]\ntotal = 2\n", "budget", &[("total", Some("3".into())), ("jobs", Some("4".into()))]),
            "[budget]\nraw = 1\njobs = 4\n[x]\n[budget]\ntotal = 3\n"
        );
    }

    /// The planner's budgets carry `# auto`; a budget set by hand loses
    /// it, other comments stay, and the marks read back.
    #[test]
    fn planner_budgets_are_marked_auto() {
        let dir = crate::store::TmpDir::new("cfg-auto");
        let p = dir.0.join("config.toml");
        std::fs::write(&p, "[budget]\nraw = \"5M\"   # auto\n15m = \"9M\"  # mine\njobs = \"1M\"\n[x]\nraw = 1\n").unwrap();
        // 1m has no line: the planner's
        assert_eq!(budget_auto_marks(&std::fs::read_to_string(&p).unwrap()), [true, true, false, false]);
        let old = load_storage(&p).unwrap().0;
        let m = |b: [bool; 4]| Some(StorageAuto { total: false, budget: b, retention: [true; 4] });
        let mut st = old;
        st.budgets.cat[1] = Some(3 << 20);
        st.budgets.total = Some(1 << 30);
        save_storage_marked(&p, &old, &st, m([false, true, true, true])).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        // a comment of the user's stays, the mark goes after it
        assert_eq!(out, "[budget]\nraw = \"5M\"\n15m = \"9M\"  # mine # auto\njobs = \"1M\"   # auto\n1m = \"3M\"   # auto\ntotal = \"1G\"\n[x]\nraw = 1\n");
        assert_eq!(budget_auto_marks(&out), [false, true, true, true]);
        // only the marks change: still written; nothing changes: untouched
        save_storage_marked(&p, &st, &st, m([true, true, false, true])).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.starts_with("[budget]\nraw = \"5M\"   # auto\n15m = \"9M\"  # mine\n"), "{out}");
        let before = std::fs::metadata(&p).unwrap().modified().unwrap();
        save_storage_marked(&p, &st, &st, m([true, true, false, true])).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), before);
        // no budget set by hand stays "off"; the planner's has no line
        let mut off = st;
        off.budgets.cat = [None, None, Some(9 << 20), None];
        save_storage_marked(&p, &st, &off, m([false, true, false, false])).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(out, "[budget]\nraw = \"off\"\n15m = \"9M\"  # mine\njobs = \"off\"\ntotal = \"1G\"\n[x]\nraw = 1\n");
        assert_eq!(budget_auto_marks(&out), [false, true, false, false]);
        assert_eq!(load_storage(&p).unwrap().0.budgets.cat, off.budgets.cat);
        save_storage_marked(&p, &off, &off, m([true, true, false, true])).unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().starts_with("[budget]\n15m = \"9M\"  # mine\ntotal"));
        // retention in seconds survives
        let mut sec = off;
        sec.retention = [61, 120, 0, 86400];
        save_storage_marked(&p, &off, &sec, None).unwrap();
        assert_eq!(load_storage(&p).unwrap().0.retention, sec.retention);
    }

    /// `[budget] total`: absent or "auto" is the planner's, "off" no
    /// limit; `[retention]` lines carry `# auto` as budgets do. A config
    /// #171 wrote (a size total, marked budgets, unmarked retention) still
    /// loads, with its total and retention set by hand.
    #[test]
    fn total_auto_and_retention_marks() {
        let mut cfg = Config::default();
        assert_eq!(cfg.storage_auto, StorageAuto::default());
        apply(&mut cfg, "[budget]\ntotal = \"auto\"\n").unwrap();
        assert!(cfg.storage_auto.total && cfg.budgets.total.is_none());
        apply(&mut cfg, "[budget]\ntotal = \"off\"\n").unwrap();
        assert!(!cfg.storage_auto.total && cfg.budgets.total.is_none());
        let old = "[retention]\nraw = 7\n\n[budget]\nraw = \"20M\"   # auto\ntotal = \"250M\"\n";
        let mut cfg = Config::default();
        apply(&mut cfg, old).unwrap();
        assert_eq!(cfg.storage_auto, StorageAuto { total: false, budget: [true; 4], retention: [false, true, true, true] });
        assert_eq!((cfg.budgets.total, cfg.tiers.raw.retention), (Some(250 << 20), 7 * 86400));
        let dir = crate::store::TmpDir::new("cfg-total-auto");
        let p = dir.0.join("config.toml");
        std::fs::write(&p, old).unwrap();
        let (st, marks) = load_storage(&p).unwrap();
        assert_eq!(marks, cfg.storage_auto);
        // everything back to the planner's: total "auto", raw's retention
        // marked (it has a line), no line added for the others
        let mut new = st;
        new.retention[0] = 400 * 86400;
        new.budgets.cat[0] = None;
        new.budgets.total = None;
        save_storage_marked(&p, &st, &new, Some(StorageAuto::default())).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(out, "[retention]\nraw = 400   # auto\n\n[budget]\ntotal = \"auto\"\n");
        assert_eq!(storage_auto_marks(&out), StorageAuto::default());
        // an auto retention away from the default gets a marked line; one
        // set by hand loses the mark; "off" is written for no limit
        let mut hand = new;
        hand.retention[1] = 365 * 86400;
        hand.retention[3] = 5 * 365 * 86400;
        let marks = StorageAuto { total: false, budget: [true; 4], retention: [true, false, true, true] };
        save_storage_marked(&p, &new, &hand, Some(marks)).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(out, "[retention]\nraw = 400   # auto\n1m = 365\njobs = 1825   # auto\n\n[budget]\ntotal = \"off\"\n");
        assert_eq!(load_storage(&p).unwrap(), (hand, marks));
        // no file: the defaults, all the planner's
        assert_eq!(load_storage(&dir.0.join("none.toml")).unwrap(), (Storage::of(&Config::default()), StorageAuto::default()));
    }

    #[test]
    fn config_errors_name_the_file() {
        let p = "/nonexistent/bedside/config.toml";
        let e = load(Some(p)).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(e.to_string().starts_with(&format!("{p}: ")), "{e}");
        let d = std::env::temp_dir().join(format!("bedside-badcfg-{}", std::process::id()));
        std::fs::write(&d, "interval = 2\noops\n").unwrap();
        let e = load(Some(d.to_str().unwrap())).err().unwrap();
        assert_eq!(e.to_string(), format!("{}: line 2: expected key = value", d.display()));
        let _ = std::fs::remove_file(&d);
    }

    #[test]
    fn discovery_is_off_unless_turned_on() {
        let mut c = Config::default();
        apply(&mut c, "").unwrap();
        finish(&mut c);
        assert!(!c.discovery.advertise && !c.discovery.browse && c.discovery.name.is_empty() && c.discovery.token.is_empty());
        assert!(c.discovery.keys.ends_with("keys"));
        let mut c = Config::default();
        apply(&mut c, "[discovery]\nadvertise = true\nbrowse = true\nname = \"box\"\ntoken = \"file:~/k\"\nkeys = \"/etc/k\"\n").unwrap();
        let d = &c.discovery;
        // without the net feature both stay off (with a warning)
        assert_eq!((d.advertise, d.browse), (cfg!(feature = "net"), cfg!(feature = "net")));
        assert_eq!((d.name.as_str(), d.keys.to_str()), ("box", Some("/etc/k")));
        assert!(d.token.starts_with("file:") && d.token.ends_with("/k") && !d.token.contains('~'));
        assert_eq!(c.warnings.is_empty(), cfg!(feature = "net"));
        for bad in ["advertise = yes", "browse = 1", "name = \"a.b\""] {
            let mut c = Config::default();
            assert!(apply(&mut c, &format!("[discovery]\n{bad}\n")).is_err(), "{bad}");
        }
    }

    /// The match arms' string patterns (`"a" | "b" =>`) in `src` between
    /// `from` and `to`: the section and key names a parser reads.
    fn arm_names<'a>(src: &'a str, from: &str, to: &str) -> Vec<&'a str> {
        let start = src.find(from).expect(from);
        let end = start + src[start..].find(to).expect(to);
        let mut out = Vec::new();
        for line in src[start..end].lines() {
            let Some((pat, _)) = line.split_once("=>") else { continue };
            if !pat.trim_start().starts_with('"') {
                continue;
            }
            out.extend(pat.split('|').map(|p| p.trim().trim_matches('"')));
        }
        out
    }

    /// docs/CONFIG.md lists every section and key the config parser and the
    /// TUI's `[btop]` and `[theme]` readers take.
    #[test]
    fn every_config_key_is_documented() {
        let doc = include_str!("../docs/CONFIG.md");
        let listed = |k: &str| {
            doc.contains(&format!("`{k}`"))
                || doc.contains(&format!("[{k}]"))
                || doc.lines().any(|l| {
                    let l = l.trim_start_matches(['#', ' ']);
                    l.starts_with(&format!("{k} =")) || l.starts_with(&format!("\"{k}\" ="))
                })
        };
        let config = include_str!("config.rs");
        let btheme = include_str!("tui/btheme.rs");
        // values matched inside the arms, not names
        const VALUES: [&str; 6] = ["", "true", "false", "off", "auto", "Auto"];
        let mut names = arm_names(config, "fn parse_host(", "pub fn set_keys(");
        names.extend(arm_names(btheme, "pub fn apply_opt(", "pub fn opts_from_entries("));
        names.extend(arm_names(btheme, "pub fn apply_entries<", "let fields: [&mut Grad"));
        names.retain(|n| !VALUES.contains(n) && !["start", "mid", "end"].contains(n));
        names.extend(["preset", "dark", "light"]);
        assert!(names.len() > 100, "{names:?}");
        let missing: Vec<&str> = names.into_iter().filter(|n| !listed(n)).collect();
        assert!(missing.is_empty(), "docs/CONFIG.md does not list {missing:?}");
        for g in ["temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"] {
            assert!(btheme.contains(&format!("\"{g}\"")) && listed(g), "{g}");
        }
    }

    /// Every TOML example in the README and the docs is a config this
    /// parser takes (rules, durations, sizes and ranges included).
    #[test]
    fn documented_config_examples_parse() {
        let docs = [
            ("README.md", include_str!("../README.md")),
            ("docs/CONFIG.md", include_str!("../docs/CONFIG.md")),
            ("docs/ALERTS.md", include_str!("../docs/ALERTS.md")),
            ("docs/FLEET.md", include_str!("../docs/FLEET.md")),
            ("docs/COLLECTOR.md", include_str!("../docs/COLLECTOR.md")),
            ("docs/SECURITY.md", include_str!("../docs/SECURITY.md")),
        ];
        let mut n = 0;
        for (name, text) in docs {
            // a Windows checkout has CRLF line ends
            let text = text.replace("\r\n", "\n");
            for block in text.split("```toml\n").skip(1) {
                let block = block.split("```").next().unwrap_or("");
                let mut c = Config::default();
                if let Err(e) = apply(&mut c, block) {
                    panic!("{name}: {e}\n{block}");
                }
                let unknown: Vec<&String> = c.warnings.iter().filter(|w| !w.contains("built without")).collect();
                assert!(unknown.is_empty(), "{name}: {unknown:?}\n{block}");
                n += 1;
            }
        }
        assert!(n >= 15, "{n} examples");
    }
}
