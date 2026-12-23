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
    /// Optional physical-machine group name for multi-boot siblings (2, 3, or
    /// more OS profiles sharing hardware, e.g. `machine = "gpu-box"`). Siblings
    /// are clustered visually in the TUI; while one is live in the fleet view,
    /// offline siblings stay in quiet paused standby and fold away until the
    /// active sibling goes down.
    pub machine: String,
    /// Manually disconnected in settings (`disconnected = true`): bedside
    /// does not connect or auto-reconnect until manually reconnected.
    pub disconnected: bool,
}

impl Host {
    pub fn new(name: &str, addr: &str) -> Host {
        Host { name: name.into(), addr: addr.into(), token: String::new(), machine: String::new(), disconnected: false }
    }
}

impl Default for Host {
    fn default() -> Host {
        Host::new("", "")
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

/// `[cgroups]` (Linux only, F-6): opt-in historical series for selected
/// systemd units or cgroup v2 paths (`cg.<label>.*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cgroups {
    /// `units`: systemd unit names (`"postgresql"`, `"postgresql.service"`)
    pub units: Vec<String>,
    /// `paths`: explicit cgroup v2 paths relative to `/sys/fs/cgroup`
    pub paths: Vec<String>,
    /// `auto_top`: discover up to N busiest slices/units automatically (0 = off)
    pub auto_top: u32,
    /// `every`: sampling period in seconds (2..=300, default 10)
    pub every: u32,
}

impl Default for Cgroups {
    fn default() -> Self {
        Self { units: Vec::new(), paths: Vec::new(), auto_top: 0, every: 10 }
    }
}

impl Cgroups {
    /// Whether any per-cgroup historical tracking is enabled.
    pub fn enabled(&self) -> bool {
        !self.units.is_empty() || !self.paths.is_empty() || self.auto_top > 0
    }
}

/// `[top_procs]` (F-1): periodic lightweight recorded top-process snapshots (`bedside top`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopProcs {
    /// `enabled`: record periodic top-process snapshots (default `true`)
    pub enabled: bool,
    /// `every`: sampling interval in seconds (`10s`..`1h`, default `60`)
    pub every: u32,
    /// `top_n`: max rows per snapshot (`1`..`32`, default `8`)
    pub top_n: u16,
    /// `retention`: seconds to retain daily TSV files (`0` disables recording, default `7d`)
    pub retention: i64,
    /// `budget`: max total size of `top_procs/` in bytes (None: unlimited, default `32MiB`)
    pub budget: Option<u64>,
}

impl Default for TopProcs {
    fn default() -> Self {
        Self { enabled: true, every: 60, top_n: 8, retention: 7 * 86400, budget: Some(32 << 20) }
    }
}

impl TopProcs {
    /// Whether periodic top-process snapshot recording should run.
    pub fn active(&self) -> bool {
        self.enabled && self.retention > 0 && self.top_n > 0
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
    /// Inherited from a matching `[hosts]` entry before feature filtering so
    /// `--no-default-features --features collector` keeps multi-boot `machine`
    /// and `disconnected` metadata for SSH/socket collector targets when TCP
    /// `[hosts]` entries are dropped.
    pub host_machine: String,
    pub host_disconnected: bool,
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
    /// [budget]: size limits on top of the retention (crate::budget), as
    /// written; `total` is None for "auto" too ([`StorageAuto`])
    pub budgets: crate::budget::Budgets,
    /// which `[retention]` and `[budget]` settings are the storage
    /// planner's, to be replanned by the daemon (crate::storageplan)
    pub storage_auto: StorageAuto,
    pub listen: Vec<String>,
    pub hosts: Vec<Host>,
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
    /// [collector], [collector.host.NAME]
    pub collector: Collector,
    /// [custom] dir: a directory of `name value` files the daemon records
    /// (crate::custom; empty: off)
    pub custom_dir: PathBuf,
    /// [custom] max_age: seconds after its last write that a file is ignored
    pub custom_max_age: i64,
    /// [cgroups]: Linux per-cgroup / systemd unit historical series (empty: off)
    pub cgroups: Cgroups,
    /// [top_procs]: periodic recorded top-process snapshots (`bedside top`)
    pub top_procs: TopProcs,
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
            fsync_seconds: 30,
            price_per_kwh: None,
            currency: "$".into(),
            tz: "local".into(),
            baseline_watts: 30.0,
            psu_efficiency: 0.9,
            tiers: Tiers::default(),
            budgets: crate::budget::Budgets::default(),
            storage_auto: StorageAuto::default(),
            listen: Vec::new(),
            hosts: Vec::new(),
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
            collector: Collector::default(),
            custom_dir: PathBuf::new(),
            custom_max_age: 300,
            cgroups: Cgroups::default(),
            top_procs: TopProcs::default(),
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

/// The values of `[api] proc_args` and `proc_env`.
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
    if cfg.tokens.as_os_str().is_empty() {
        cfg.tokens = PathBuf::from(format!("{}/tokens", config_dir()));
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
    for (k, raw_val) in items {
        let val = toml::string(raw_val);
        match k {
            "addr" => h.addr = val.into_owned(),
            "encrypt" => return Err(format!("host {name}: {ENCRYPT_REMOVED}")),
            "token" => h.token = token(&val),
            "machine" => h.machine = val.trim().to_string(),
            "disconnected" => h.disconnected = flag(&format!("host {name}: disconnected"), raw_val.trim())?,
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
/// 1 to 3600 that divides an hour (an hour of the store is a whole number
/// of samples), or a fraction of a second that divides it (0.1, 0.125, 0.2,
/// 0.25, 0.5). Returns (seconds, sub-second milliseconds): (1, ms) for a
/// fraction, (s, 0) otherwise.
pub fn parse_interval(v: &str) -> Option<(u32, u32)> {
    let x: f64 = v.trim().parse().ok()?;
    if !x.is_finite() {
        return None;
    }
    if x.fract() == 0.0 && (1.0..=3600.0).contains(&x) && 3600 % x as u32 == 0 {
        return Some((x as u32, 0));
    }
    let ms = x * 1000.0;
    SUBSEC_MS.iter().find(|&&m| (m as f64 - ms).abs() < 1e-6).map(|&m| (1, m))
}

/// What `interval` takes, for messages.
pub const INTERVAL_TAKES: &str = "a whole number of seconds that divides 3600 (such as 1, 2, 5, 10, 30, 60), or 0.1, 0.125, 0.2, 0.25 or 0.5";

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
const SECTIONS: [&str; 13] = ["", "retention", "budget", "cache", "api", "thresholds", "btop", "theme", "hosts", "collector", "custom", "cgroups", "top_procs"];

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
                crate::tz::View::parse(val).map_err(|e| format!("tz = {val}: {e}"))?;
                cfg.tz = val.to_string();
            }
            "baseline_watts" => cfg.baseline_watts = num(key, val, 0.0, 1e6)?,
            // estimated wall power divides by it
            "psu_efficiency" => cfg.psu_efficiency = num(key, val, 0.1, 1.0)?,
            "mouse" => cfg.mouse = flag(key, val)?,
            "mem_graphs" => {
                if !matches!(val, "merged" | "split") {
                    return Err(format!("mem_graphs = \"{val}\": must be \"merged\" or \"split\""));
                }
                cfg.mem_graphs = val.to_string();
            }
            _ if key == "dir" => return Err("dir was removed: write data_dir".into()),
            _ if key == "style" => return Ok(Known::Removed("style was removed (the TUI has one look), ignored")),
            _ => return Ok(Known::No(key.into())),
        },
        "retention" => {
            let slot = match key {
                "raw" => &mut cfg.tiers.raw.retention,
                "1m" => &mut cfg.tiers.m1.retention,
                "15m" => &mut cfg.tiers.m15.retention,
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
            _ => return Ok(Known::No(key.into())),
        },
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
        "custom" => match key {
            "dir" => {
                let dir = PathBuf::from(expand(val));
                if !val.is_empty() && !dir.is_absolute() {
                    return Err(format!("[custom] dir = \"{val}\": want an absolute path, or one in ~/"));
                }
                cfg.custom_dir = dir;
            }
            "max_age" => {
                cfg.custom_max_age = sys::parse_duration(val)
                    .filter(|d| (20..=366 * 86400).contains(d))
                    .ok_or_else(|| format!("[custom] max_age: want 20s to 1y, not '{val}'"))?
            }
            _ => return Ok(Known::No(key.into())),
        },
        "cgroups" => match key {
            "units" => {
                let items = toml::array(val_raw);
                for u in &items {
                    if u.len() > 128 || u.contains('/') || u.contains('\\') || u.contains('\0') || u.contains("..") {
                        return Err(format!("[cgroups] units: invalid unit name '{u}'"));
                    }
                }
                cfg.cgroups.units = items;
            }
            "paths" => {
                let mut out = Vec::new();
                for p in toml::array(val_raw) {
                    let norm = crate::collect::cgroup::validate_cgroup_relpath(&p).ok_or_else(|| format!("[cgroups] paths: invalid cgroup path '{p}'"))?;
                    out.push(norm);
                }
                cfg.cgroups.paths = out;
            }
            "auto_top" => cfg.cgroups.auto_top = whole(key, val, 0, 32)?,
            "every" => {
                cfg.cgroups.every =
                    sys::parse_duration(val).filter(|d| (2..=300).contains(d)).ok_or_else(|| format!("[cgroups] every: want 2s to 5m, not '{val}'"))? as u32;
            }
            _ => return Ok(Known::No(key.into())),
        },
        "top_procs" => match key {
            "enabled" => cfg.top_procs.enabled = flag(key, val)?,
            "every" => {
                cfg.top_procs.every = sys::parse_duration(val)
                    .filter(|d| (10..=3600).contains(d))
                    .ok_or_else(|| format!("[top_procs] every: want 10s to 1h, not '{val}'"))? as u32;
            }
            "top_n" => cfg.top_procs.top_n = whole(key, val, 1, 32)? as u16,
            "retention" => cfg.top_procs.retention = duration(val).map_err(|e| format!("[top_procs] {key}: {e}"))?,
            "budget" => cfg.top_procs.budget = crate::budget::parse_size(val)?,
            _ => return Ok(Known::No(key.into())),
        },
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

/// Rewrite the config file at `path` (created when missing) with `edit`:
/// the one way bedside changes it (the TUI, `bedside storage`,
/// `import-btop`, the daemon's `u`). A file that is not UTF-8, and an edit
/// whose result would not load, are refused; a symlink, the file's mode and
/// its owner stay (`sys::replace_file`). An edit that changes nothing does
/// not touch the file.
pub fn edit_file(path: &std::path::Path, edit: impl FnOnce(&str) -> String) -> io::Result<()> {
    let bad = |e: String| io::Error::new(io::ErrorKind::InvalidData, e);
    let old = match sys::read_file(path, 1 << 20) {
        Ok(b) => Some(String::from_utf8(b).map_err(|_| bad(format!("{} is not UTF-8 text", path.display())))?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let new = edit(old.as_deref().unwrap_or(""));
    if old.as_ref() == Some(&new) {
        return Ok(());
    }
    // a mistake here must not leave a config the daemon refuses
    apply(&mut Config::default(), &new).map_err(bad)?;
    sys::replace_file(path, new.as_bytes())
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
    /// raw, 1m, 15m (seconds)
    pub retention: [i64; 3],
    pub budgets: crate::budget::Budgets,
}

impl Storage {
    pub fn of(cfg: &Config) -> Storage {
        Storage { retention: [cfg.tiers.raw.retention, cfg.tiers.m1.retention, cfg.tiers.m15.retention], budgets: cfg.budgets }
    }
}

/// Which storage settings are the planner's (docs/STORAGE.md, "One disk
/// limit per machine"): the daemon replans them from the disk and the growth
/// it measures. Set by hand: `[budget] total` with a size or "off", and a
/// raw, 1m or 15m line of `[retention]` or `[budget]` without the
/// [`AUTO_MARK`] comment. A missing line is the planner's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageAuto {
    /// `[budget] total = "auto"` (or no `total` line)
    pub total: bool,
    pub budget: [bool; 3],
    pub retention: [bool; 3],
}

impl Default for StorageAuto {
    fn default() -> StorageAuto {
        StorageAuto { total: true, budget: [true; 3], retention: [true; 3] }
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

/// Which of the raw, 1m and 15m budgets in `text` are a planner's:
/// those whose `[budget]` line ends its comment with [`AUTO_MARK`], and
/// those without a line. A line without the mark (`"off"` included) was
/// set by hand.
#[cfg(test)]
pub fn budget_auto_marks(text: &str) -> [bool; 3] {
    let mut out = [true; 3];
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

/// Calls `f(category, code, comment)` for each raw, 1m or 15m line
/// under `[section]` (any of its sections).
fn each_line(text: &str, section: &str, mut f: impl FnMut(usize, &str, &str)) {
    for l in toml::lines(text) {
        if let Some(c) = category(&l, section) {
            f(c, l.code, &l.text[l.code.len()..]);
        }
    }
}

/// The category (raw, 1m, 15m) a `[section]` line sets.
fn category(l: &toml::Line, section: &str) -> Option<usize> {
    match l.kind {
        toml::Kind::Pair(k, _) if l.section == section => crate::budget::NAMES.iter().position(|n| *n == k),
        _ => None,
    }
}

/// `text` with [`AUTO_MARK`] on the `[section]` lines of the categories in
/// `auto` (after a comment already there) and taken off the others; other
/// comments stay.
fn mark_auto(text: &str, section: &str, auto: [bool; 3]) -> String {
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
    edit_file(path, |text| storage_text(text, old, st, auto))
}

/// Config text `text` with the settings of [`save_storage_marked`].
fn storage_text(text: &str, old: &Storage, st: &Storage, auto: Option<StorageAuto>) -> String {
    let names = crate::budget::NAMES;
    let old_auto = storage_auto_marks(text);
    let mut line = [[false; 3]; 2];
    for (k, section) in ["budget", "retention"].into_iter().enumerate() {
        each_line(text, section, |c, _, _| line[k][c] = true);
    }
    let (bline, rline) = (line[0], line[1]);
    let def = Storage::of(&Config::default());
    let mut ret: Vec<(&str, Option<String>)> = Vec::new();
    for i in 0..3 {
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
        (0..3).filter(|&i| st.budgets.cat[i] != old.budgets.cat[i]).map(|i| (names[i], size(st.budgets.cat[i]))).collect();
    if let Some(a) = auto {
        // no budget: no line when it is the planner's, `"off"` when set by
        // hand (a missing line reads as the planner's)
        for i in (0..3).filter(|&i| st.budgets.cat[i].is_none()) {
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
    let text = if ret.is_empty() { text.to_string() } else { set_keys(text, "retention", &ret) };
    let text = if bud.is_empty() { text } else { set_keys(&text, "budget", &bud) };
    match auto {
        Some(a) => mark_auto(&mark_auto(&text, "budget", a.budget), "retention", a.retention),
        None => text,
    }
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

/// Rewrite one `[hosts]` entry in `text` to set or clear `disconnected = true`,
/// keeping every other key, comment and section as written. Returns the new
/// text and whether a matching `[hosts]` entry was found.
pub fn set_host_disconnected_text(text: &str, host: &str, disconnected: bool) -> (String, bool) {
    let mut out: Vec<String> = Vec::new();
    let mut found = false;
    let body = text.strip_suffix('\n').unwrap_or(text);
    for l in toml::lines(body).filter(|_| !text.is_empty()) {
        if l.section == "hosts"
            && let toml::Kind::Pair(k, v) = l.kind
            && k == host
        {
            found = true;
            let comment = &l.text[l.code.len()..];
            let eq = l.code.find('=').unwrap_or(l.code.len());
            let lhs = l.code[..eq].trim_end();
            let new_val = if let Some(Ok(items)) = toml::inline_table_raw(v) {
                let mut pairs: Vec<String> = Vec::new();
                let mut had_disc = false;
                for it in items {
                    if it.key == "disconnected" {
                        had_disc = true;
                        if disconnected {
                            pairs.push(format!("{} = true", it.raw_key));
                        }
                    } else {
                        pairs.push(format!("{} = {}", it.raw_key, it.val));
                    }
                }
                if disconnected && !had_disc {
                    pairs.push("disconnected = true".into());
                }
                format!("{{ {} }}", pairs.join(", "))
            } else if disconnected {
                format!("{{ addr = {}, disconnected = true }}", v.trim())
            } else {
                v.trim().to_string()
            };
            let mut new_line = format!("{lhs} = {new_val}");
            if !comment.is_empty() {
                let pad = l.code.len().max(new_line.len() + 1);
                while new_line.len() < pad {
                    new_line.push(' ');
                }
                new_line.push_str(comment);
            }
            out.push(new_line);
            continue;
        }
        out.push(l.text.to_string());
    }
    let mut result = out.join("\n");
    if !result.is_empty() {
        result.push('\n');
    }
    (result, found)
}

/// Persist `disconnected` for `[hosts]` entry `host` in `path`, keeping
/// comments, formatting and all other host keys intact. Returns `Ok(true)` if
/// a matching `[hosts]` entry was found in `path`, or `Ok(false)` when the
/// host is ad-hoc (not listed in `[hosts]`, so the change is session-only).
pub fn save_host_disconnected(path: &std::path::Path, host: &str, disconnected: bool) -> io::Result<bool> {
    let mut found = false;
    edit_file(path, |text| {
        let (new, hit) = set_host_disconnected_text(text, host, disconnected);
        found = hit;
        new
    })?;
    Ok(found)
}

/// Maximum length (in Unicode scalar values) of a `[hosts]` `machine` group
/// name edited via the TUI or persisted via [`save_host_machine`].
pub const MACHINE_MAX_LEN: usize = 48;

/// Validate and trim a `[hosts]` `machine` group name before persisting it to
/// `config.toml`. An empty (or whitespace-only) value is valid and clears the
/// host's `machine` grouping. Quotes, backslashes, TOML delimiters, `#`, `=`,
/// `,`, and control characters are rejected to prevent TOML injection.
pub fn validate_machine(machine: &str) -> Result<String, String> {
    let clean = machine.trim();
    if clean.is_empty() {
        return Ok(String::new());
    }
    if clean.chars().count() > MACHINE_MAX_LEN {
        return Err(format!("machine group name too long (max {MACHINE_MAX_LEN} chars)"));
    }
    if clean.chars().any(|c| c.is_control() || matches!(c, '"' | '\'' | '\\' | '{' | '}' | '[' | ']' | '#' | '=' | ',')) {
        return Err("machine group cannot contain quotes, \\, braces, brackets, #, =, commas, or control chars".into());
    }
    Ok(clean.to_string())
}

/// Rewrite one `[hosts]` entry in `raw` to set or clear `machine = "..."`,
/// keeping every other key, token, comment and section as written. Converts a
/// bare string entry (`foo = "1.2.3.4:7777"`) to an inline table when setting
/// a non-empty `machine`, and cleanly removes `machine = "..."` when cleared
/// to empty. Returns `Ok((new_text, found))`, or `Err` if `machine` is invalid.
pub fn set_host_machine_text(raw: &str, host_name: &str, machine: &str) -> Result<(String, bool), String> {
    let clean = validate_machine(machine)?;
    let mut out: Vec<String> = Vec::new();
    let mut found = false;
    let body = raw.strip_suffix('\n').unwrap_or(raw);
    for l in toml::lines(body).filter(|_| !raw.is_empty()) {
        if l.section == "hosts"
            && let toml::Kind::Pair(k, v) = l.kind
            && k == host_name
        {
            found = true;
            let comment = &l.text[l.code.len()..];
            let eq = l.code.find('=').unwrap_or(l.code.len());
            let lhs = l.code[..eq].trim_end();
            let new_val = if let Some(Ok(items)) = toml::inline_table_raw(v) {
                let mut pairs: Vec<String> = Vec::new();
                let mut had_machine = false;
                let mut disc_pos: Option<usize> = None;
                for it in items {
                    if it.key == "machine" {
                        had_machine = true;
                        if !clean.is_empty() {
                            pairs.push(format!("{} = \"{clean}\"", it.raw_key));
                        }
                    } else {
                        if it.key == "disconnected" && disc_pos.is_none() {
                            disc_pos = Some(pairs.len());
                        }
                        pairs.push(format!("{} = {}", it.raw_key, it.val));
                    }
                }
                if !clean.is_empty() && !had_machine {
                    let entry = format!("machine = \"{clean}\"");
                    match disc_pos {
                        Some(pos) => pairs.insert(pos, entry),
                        None => pairs.push(entry),
                    }
                }
                format!("{{ {} }}", pairs.join(", "))
            } else if !clean.is_empty() {
                format!("{{ addr = {}, machine = \"{clean}\" }}", v.trim())
            } else {
                v.trim().to_string()
            };
            let mut new_line = format!("{lhs} = {new_val}");
            if !comment.is_empty() {
                let pad = l.code.len().max(new_line.len() + 1);
                while new_line.len() < pad {
                    new_line.push(' ');
                }
                new_line.push_str(comment);
            }
            out.push(new_line);
            continue;
        }
        out.push(l.text.to_string());
    }
    let mut result = out.join("\n");
    if !result.is_empty() {
        result.push('\n');
    }
    Ok((result, found))
}

/// Persist `machine` for `[hosts]` entry `host_name` in `path`, keeping
/// comments, tokens, formatting and all other host keys intact. Returns
/// `Ok(true)` if a matching `[hosts]` entry was found in `path`, or
/// `Ok(false)` when the host is ad-hoc (session-only).
pub fn save_host_machine(path: &std::path::Path, host_name: &str, machine: &str) -> io::Result<bool> {
    let clean = validate_machine(machine).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut found = false;
    edit_file(path, |text| {
        let (new, hit) = set_host_machine_text(text, host_name, &clean).expect("validated machine");
        found = hit;
        new
    })?;
    Ok(found)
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
    #[test]
    fn mem_graphs_is_merged_or_split() {
        for (v, ok) in [("merged", true), ("split", true), ("splt", false), ("", false)] {
            let r = apply(&mut Config::default(), &format!("mem_graphs = \"{v}\"\n"));
            assert_eq!(r.is_ok(), ok, "{v}: {r:?}");
        }
    }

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
        let d = Config::default();
        assert_eq!((d.proc_args.as_str(), d.proc_env.as_str()), ("auto", "auto"));
        for key in ["proc_args", "proc_env"] {
            let e = apply(&mut cfg, &format!("[api]\n{key} = \"some\"")).unwrap_err();
            assert!(e.contains(key) && e.contains("\"auto\""), "{e}");
            for v in DISCLOSURES {
                apply(&mut cfg, &format!("[api]\n{key} = \"{v}\"")).unwrap();
            }
        }
        apply(&mut cfg, "[api]\nproc_args = \"local\"\nproc_env = \"all\"").unwrap();
        assert_eq!((cfg.proc_args.as_str(), cfg.proc_env.as_str()), ("local", "all"));
        assert_eq!((cfg.auth.as_str(), cfg.tokens.to_str().unwrap()), ("off", "/etc/t"));
    }

    /// Out-of-range, non-finite and (for counts) fractional numbers are
    /// rejected, naming the key and line.
    #[test]
    fn config_numbers_must_be_finite_and_in_range() {
        assert_eq!(Config::default().fsync_seconds, 30);
        let keys = [
            ("", "interval", "1", "3600"),
            ("", "fsync_seconds", "1", "86400"),
            ("", "price_per_kwh", "0", "1000000000"),
            ("", "baseline_watts", "0", "1000000"),
            ("", "psu_efficiency", "0.1", "1"),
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
            "line 1: interval = 2.5: want a whole number of seconds that divides 3600 (such as 1, 2, 5, 10, 30, 60), or 0.1, 0.125, 0.2, 0.25 or 0.5"
        );
        // fractions of a second that divide it
        for (v, ms) in [("0.25", 250), ("0.1", 100), (".125", 125), ("0.2", 200), ("0.5", 500), ("0.500", 500)] {
            let mut c = Config::default();
            apply(&mut c, &format!("interval = {v}")).unwrap();
            assert_eq!((c.interval, c.subsec_ms), (1, ms), "{v}");
            apply(&mut c, "interval = 3").unwrap();
            assert_eq!((c.interval, c.subsec_ms), (3, 0));
        }
        for v in ["0.3", "0.05", "0", "0.75", "1.5", "nan", "7", "3599", "7200"] {
            assert!(parse_interval(v).is_none(), "{v}");
        }
        for v in ["1", "45", "48", "1800", "3600"] {
            assert!(parse_interval(v).is_some(), "{v} divides an hour");
        }
        assert_eq!(apply(&mut cfg, "psu_efficiency = 90").unwrap_err(), "line 1: psu_efficiency = 90: out of range (0.1 to 1)");
        apply(&mut cfg, "interval = 2\nfsync_seconds = 60\npsu_efficiency = 0.85\n").unwrap();
        assert_eq!((cfg.interval, cfg.fsync_seconds, cfg.psu_efficiency), (2, 60, 0.85));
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
        assert!(apply(&mut cfg, "[retention]\n15m = nan").is_err());
        assert!(apply(&mut cfg, "[cache]\nttl = inf").unwrap_err().starts_with("line 2: [cache] ttl: bad duration"));
    }

    /// Removed keys that would change what bedside does are errors, the
    /// others and unknown keys warnings; booleans are true or false.
    #[test]
    fn removed_and_unknown_keys() {
        let err = |text: &str| apply(&mut Config::default(), text).unwrap_err();
        assert_eq!(err("dir = \"/srv/b\""), "line 1: dir was removed: write data_dir");
        assert_eq!(err("interval = 2\n[power]\nprice_per_kwh = 0.3"), "line 2: [power] was removed: its keys go at the top level");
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
        for line in ["mouse = False", "[collector]\nenabled = no"] {
            let e = err(line);
            assert!(e.ends_with("want true or false"), "{line}: {e}");
        }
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
        apply(&mut cfg, "[budget]\nraw = \"500MB\"\n1m = 2G\n15m = 800k\ntotal = \"off\"\n").unwrap();
        assert_eq!(cfg.budgets.cat, [Some(500 << 20), Some(2 << 30), Some(800 << 10)]);
        assert_eq!(cfg.budgets.total, None);
        apply(&mut cfg, "[budget]\ntotal = 1.5G").unwrap();
        assert_eq!(cfg.budgets.total, Some(3 << 29));
        let e = apply(&mut cfg, "[budget]\nraw = lots").unwrap_err();
        assert!(e.starts_with("line 2: bad size 'lots'"), "{e}");
        assert!(apply(&mut cfg, "[budget]\nraw = -1G").is_err());
        assert!(apply(&mut cfg, "[budget]\nraw = 99999999999999T").is_err(), "overflow");
        apply(&mut cfg, "[budget]\nother = 1G\nraww = nonsense").unwrap();
        assert_eq!(cfg.warnings[cfg.warnings.len() - 2..], ["line 2: unknown key other in [budget], ignored", "line 3: unknown key raww in [budget], ignored"]);
    }

    /// Saving the storage page's settings changes only those keys: comments,
    /// other sections and key spellings stay; a removed budget loses its line.
    #[test]
    fn storage_settings_rewrite_only_their_keys() {
        let text = "# my bedside\nprice_per_kwh = 0.3   # cheap\n\n[retention]   # days\nraw = 30      # a month\n\"1m\" = 730\n\n[budget]\n15m = \"100M\" # tiny\n\n[hosts]\nnas = \"nas:7777\"\n";
        let dir = crate::store::TmpDir::new("cfg-storage");
        let p = dir.0.join("config.toml");
        std::fs::write(&p, text).unwrap();
        let before = load(Some(p.to_str().unwrap())).unwrap();
        let mut st = Storage::of(&before);
        assert_eq!(st.retention, [30 * 86400, 730 * 86400, 3650 * 86400]);
        st.retention[0] = 7 * 86400;
        st.retention[2] = 90 * 60; // not whole days
        st.budgets.cat[0] = Some(250 << 20);
        st.budgets.cat[2] = None;
        st.budgets.total = Some(2 << 30);
        save_storage(&p, &Storage::of(&before), &st).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(
            out,
            "# my bedside\nprice_per_kwh = 0.3   # cheap\n\n[retention]   # days\nraw = 7       # a month\n\"1m\" = 730\n15m = \"90m\"\n\n[budget]\nraw = \"250M\"\ntotal = \"2G\"\n\n[hosts]\nnas = \"nas:7777\"\n"
        );
        let after = load(Some(p.to_str().unwrap())).unwrap();
        assert_eq!(Storage::of(&after), st);
        // a TCP host needs the net feature
        assert_eq!((after.price_per_kwh, after.hosts.len()), (Some(0.3), cfg!(feature = "net") as usize));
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
            set_keys("[budget]\nraw = 1\n[x]\n[budget]\ntotal = 2\n", "budget", &[("total", Some("3".into())), ("15m", Some("4".into()))]),
            "[budget]\nraw = 1\n15m = 4\n[x]\n[budget]\ntotal = 3\n"
        );
    }

    /// Every rewrite goes through `edit_file`: it writes a symlink's
    /// target, and leaves a file alone that is not UTF-8 or would not load.
    #[test]
    fn config_rewrites_refuse_what_they_would_damage() {
        let dir = crate::store::TmpDir::new("cfg-edit");
        let p = dir.0.join("config.toml");
        let (d, mut st) = (Storage::of(&Config::default()), Storage::of(&Config::default()));
        st.budgets.total = Some(1 << 30);
        for bad in [&b"currency = \"\xe9\"\n"[..], b"interval = nonsense\n"] {
            std::fs::write(&p, bad).unwrap();
            assert_eq!(save_storage(&p, &d, &st).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(std::fs::read(&p).unwrap(), bad);
        }
        #[cfg(unix)]
        {
            let l = dir.0.join("link.toml");
            std::fs::write(&p, "interval = 2\n").unwrap();
            std::os::unix::fs::symlink("config.toml", &l).unwrap();
            save_storage(&l, &d, &st).unwrap();
            assert!(std::fs::symlink_metadata(&l).unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "interval = 2\n\n[budget]\ntotal = \"1G\"\n");
        }
    }

    /// The planner's budgets carry `# auto`; a budget set by hand loses
    /// it, other comments stay, and the marks read back.
    #[test]
    fn planner_budgets_are_marked_auto() {
        let dir = crate::store::TmpDir::new("cfg-auto");
        let p = dir.0.join("config.toml");
        std::fs::write(&p, "[budget]\nraw = \"5M\"   # auto\n15m = \"9M\"  # mine\n[x]\nraw = 1\n").unwrap();
        // 1m has no line: the planner's
        assert_eq!(budget_auto_marks(&std::fs::read_to_string(&p).unwrap()), [true, true, false]);
        let old = load_storage(&p).unwrap().0;
        let m = |b: [bool; 3]| Some(StorageAuto { total: false, budget: b, retention: [true; 3] });
        let mut st = old;
        st.budgets.cat[1] = Some(3 << 20);
        st.budgets.total = Some(1 << 30);
        save_storage_marked(&p, &old, &st, m([false, true, true])).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        // a comment of the user's stays, the mark goes after it
        assert_eq!(out, "[budget]\nraw = \"5M\"\n15m = \"9M\"  # mine # auto\n1m = \"3M\"   # auto\ntotal = \"1G\"\n[x]\nraw = 1\n");
        assert_eq!(budget_auto_marks(&out), [false, true, true]);
        // only the marks change: still written; nothing changes: untouched
        save_storage_marked(&p, &st, &st, m([true, true, false])).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert!(out.starts_with("[budget]\nraw = \"5M\"   # auto\n15m = \"9M\"  # mine\n"), "{out}");
        let before = std::fs::metadata(&p).unwrap().modified().unwrap();
        save_storage_marked(&p, &st, &st, m([true, true, false])).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), before);
        // no budget set by hand stays "off"; the planner's has no line
        let mut off = st;
        off.budgets.cat = [None, None, Some(9 << 20)];
        save_storage_marked(&p, &st, &off, m([false, true, false])).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(out, "[budget]\nraw = \"off\"\n15m = \"9M\"  # mine\ntotal = \"1G\"\n[x]\nraw = 1\n");
        assert_eq!(budget_auto_marks(&out), [false, true, false]);
        assert_eq!(load_storage(&p).unwrap().0.budgets.cat, off.budgets.cat);
        save_storage_marked(&p, &off, &off, m([true, true, false])).unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().starts_with("[budget]\n15m = \"9M\"  # mine\ntotal"));
        // retention in seconds survives
        let mut sec = off;
        sec.retention = [61, 120, 0];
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
        assert_eq!(cfg.storage_auto, StorageAuto { total: false, budget: [true; 3], retention: [false, true, true] });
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
        hand.retention[2] = 5 * 365 * 86400;
        let marks = StorageAuto { total: false, budget: [true; 3], retention: [true, false, true] };
        save_storage_marked(&p, &new, &hand, Some(marks)).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(out, "[retention]\nraw = 400   # auto\n1m = 365\n15m = 1825   # auto\n\n[budget]\ntotal = \"off\"\n");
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
        assert!(names.len() > 80, "{names:?}");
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
        assert!(n >= 10, "{n} examples");
    }

    #[test]
    fn cgroups_config_parses_and_validates() {
        let mut c = Config::default();
        assert!(!c.cgroups.enabled());
        apply(&mut c, "[cgroups]\nunits = [\"postgresql\", \"caddy.service\"]\npaths = [\"/docker/abc/\"]\nauto_top = 4\nevery = \"15s\"\n").unwrap();
        assert!(c.cgroups.enabled());
        assert_eq!(c.cgroups.units, vec!["postgresql", "caddy.service"]);
        assert_eq!(c.cgroups.paths, vec!["/docker/abc"]);
        assert_eq!(c.cgroups.auto_top, 4);
        assert_eq!(c.cgroups.every, 15);

        for bad in ["[cgroups]\npaths = [\"/../etc\"]\n", "[cgroups]\nunits = [\"foo/bar\"]\n", "[cgroups]\nauto_top = 33\n", "[cgroups]\nevery = \"1s\"\n"] {
            let mut tmp = Config::default();
            assert!(apply(&mut tmp, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn top_procs_config_parses_and_validates() {
        let mut c = Config::default();
        assert!(c.top_procs.active());
        apply(&mut c, "[top_procs]\nenabled = true\nevery = \"2m\"\ntop_n = 12\nretention = \"14d\"\nbudget = \"64MiB\"\n").unwrap();
        assert_eq!(c.top_procs, TopProcs { enabled: true, every: 120, top_n: 12, retention: 14 * 86400, budget: Some(64 << 20) });

        apply(&mut c, "[top_procs]\nenabled = false\nretention = \"0\"\nbudget = \"off\"\n").unwrap();
        assert!(!c.top_procs.active());
        assert_eq!(c.top_procs.budget, None);

        for bad in ["[top_procs]\nevery = \"5s\"\n", "[top_procs]\ntop_n = 33\n", "[top_procs]\ntop_n = 0\n"] {
            let mut tmp = Config::default();
            assert!(apply(&mut tmp, bad).is_err(), "{bad}");
        }
    }

    #[cfg(feature = "net")]
    #[test]
    fn hosts_machine_and_disconnected_parse_and_round_trip() {
        let raw = r#"# fleet config
[hosts]
minipc = { addr = "100.77.201.81:7777", token = "file:~/.config/bedside/keys/fleet", machine = "gpu-box" }  # win
lin-big = { addr = "100.86.204.19:7777", token = "file:~/.config/bedside/keys/fleet", machine = "gpu-box", disconnected = true }
nas = "100.64.0.2:7777"  # simple
"#;
        let mut c = Config::default();
        apply(&mut c, raw).unwrap();
        assert_eq!(c.hosts.len(), 3);
        assert_eq!((c.hosts[0].machine.as_str(), c.hosts[0].disconnected), ("gpu-box", false));
        assert_eq!((c.hosts[1].machine.as_str(), c.hosts[1].disconnected), ("gpu-box", true));
        assert_eq!((c.hosts[2].machine.as_str(), c.hosts[2].disconnected), ("", false));

        // non-boolean disconnected values are rejected
        assert!(apply(&mut Config::default(), "[hosts]\nx = { addr = \"1.2.3.4:7777\", disconnected = \"true\" }\n").is_err());
        assert!(apply(&mut Config::default(), "[hosts]\nx = { addr = \"1.2.3.4:7777\", disconnected = yes }\n").is_err());

        // set_host_disconnected_text toggles both inline-table and string hosts without losing comments/keys
        let (t1, found1) = set_host_disconnected_text(raw, "minipc", true);
        assert!(found1 && t1.contains("machine = \"gpu-box\", disconnected = true }") && t1.contains("# win"), "{t1}");
        let (t2, found2) = set_host_disconnected_text(&t1, "lin-big", false);
        assert!(
            found2 && t2.contains("lin-big = { addr = \"100.86.204.19:7777\", token = \"file:~/.config/bedside/keys/fleet\", machine = \"gpu-box\" }"),
            "{t2}"
        );
        let (t3, found3) = set_host_disconnected_text(&t2, "nas", true);
        assert!(found3 && t3.contains("nas = { addr = \"100.64.0.2:7777\", disconnected = true }") && t3.contains("# simple"), "{t3}");
        let (_, found_missing) = set_host_disconnected_text(&t3, "ad-hoc:7777", true);
        assert!(!found_missing);

        // save_host_disconnected persists atomically to disk and re-parses cleanly
        let td = crate::store::TmpDir::new("host-disc");
        let path = td.0.join("config.toml");
        std::fs::write(&path, raw).unwrap();
        assert!(save_host_disconnected(&path, "nas", true).unwrap());
        let loaded = load(Some(path.to_str().unwrap())).unwrap();
        assert!(loaded.hosts.iter().find(|h| h.name == "nas").unwrap().disconnected);
        assert!(save_host_disconnected(&path, "nas", false).unwrap());
        let loaded2 = load(Some(path.to_str().unwrap())).unwrap();
        assert!(!loaded2.hosts.iter().find(|h| h.name == "nas").unwrap().disconnected);
        assert!(!save_host_disconnected(&path, "ad-hoc:7777", true).unwrap());
    }

    #[cfg(feature = "net")]
    #[test]
    fn host_machine_text_round_trips_sanitizes_and_persists() {
        let raw = r#"# fleet config
[hosts]
minipc = { addr = "100.77.201.81:7777", token = "file:~/.config/bedside/keys/fleet", machine = "gpu-box" }  # win
lin-big = { addr = "100.86.204.19:7777", token = "file:~/.config/bedside/keys/fleet", disconnected = true }  # lin
nas = "100.64.0.2:7777"  # simple
"odd-host" = "100.64.0.9:7777"
"#;

        // 1. Bare string -> inline table when setting non-empty machine (comments + quoted keys preserved).
        let (t1, found1) = set_host_machine_text(raw, "nas", "  homelab-1  ").unwrap();
        assert!(found1 && t1.contains("nas = { addr = \"100.64.0.2:7777\", machine = \"homelab-1\" }") && t1.contains("# simple"), "{t1}");
        let (t1b, found1b) = set_host_machine_text(&t1, "odd-host", "rack_a").unwrap();
        assert!(found1b && t1b.contains("\"odd-host\" = { addr = \"100.64.0.9:7777\", machine = \"rack_a\" }"), "{t1b}");

        // 2. Bare string stays unchanged when cleared to empty.
        let (t_noop, found_noop) = set_host_machine_text(raw, "nas", "   ").unwrap();
        assert!(found_noop && t_noop.contains("nas = \"100.64.0.2:7777\"  # simple"), "{t_noop}");

        // 3. Inline table without machine inserts machine before disconnected, keeping token + comment.
        let (t2, found2) = set_host_machine_text(&t1b, "lin-big", "gpu-box").unwrap();
        assert!(
            found2
                && t2.contains(
                    "lin-big = { addr = \"100.86.204.19:7777\", token = \"file:~/.config/bedside/keys/fleet\", machine = \"gpu-box\", disconnected = true }"
                )
                && t2.contains("# lin"),
            "{t2}"
        );

        // 4. Inline table with existing machine updates in place, then removes machine cleanly when cleared.
        let (t3, found3) = set_host_machine_text(&t2, "minipc", "workstation.2").unwrap();
        assert!(
            found3
                && t3.contains("minipc = { addr = \"100.77.201.81:7777\", token = \"file:~/.config/bedside/keys/fleet\", machine = \"workstation.2\" }")
                && t3.contains("# win"),
            "{t3}"
        );
        let (t4, found4) = set_host_machine_text(&t3, "minipc", "").unwrap();
        assert!(
            found4
                && t4.contains("minipc = { addr = \"100.77.201.81:7777\", token = \"file:~/.config/bedside/keys/fleet\" }")
                && !t4.contains("workstation.2")
                && t4.contains("# win"),
            "{t4}"
        );

        // 5. Missing/ad-hoc host returns found = false without mutating text.
        let (t5, found5) = set_host_machine_text(&t4, "adhoc:7777", "box").unwrap();
        assert!(!found5 && t5 == t4);

        // 6. Sanitization rejects quotes, newlines, braces, brackets, TOML delimiters, and overlong names.
        for bad in [
            "bad\"quote",
            "bad'single",
            "bad\\slash",
            "bad\nnewline",
            "bad\rreturn",
            "bad\ttab",
            "bad{brace}",
            "bad[bracket]",
            "bad#comment",
            "bad=assign",
            "bad,comma",
            &"x".repeat(MACHINE_MAX_LEN + 1),
        ] {
            assert!(set_host_machine_text(raw, "nas", bad).is_err(), "expected rejection for {bad:?}");
        }

        // 7. save_host_machine persists atomically and re-parses cleanly across set, update, clear, ad-hoc, and invalid.
        let td = crate::store::TmpDir::new("host-machine");
        let path = td.0.join("config.toml");
        std::fs::write(&path, raw).unwrap();
        assert!(save_host_machine(&path, "nas", "storage-box").unwrap());
        let c1 = load(Some(path.to_str().unwrap())).unwrap();
        assert_eq!(c1.hosts.iter().find(|h| h.name == "nas").unwrap().machine, "storage-box");
        assert_eq!(c1.hosts.iter().find(|h| h.name == "minipc").unwrap().machine, "gpu-box");

        assert!(save_host_machine(&path, "minipc", "").unwrap());
        let c2 = load(Some(path.to_str().unwrap())).unwrap();
        assert_eq!(c2.hosts.iter().find(|h| h.name == "minipc").unwrap().machine, "");
        assert_eq!(c2.hosts.iter().find(|h| h.name == "minipc").unwrap().token, token("file:~/.config/bedside/keys/fleet"));

        assert!(!save_host_machine(&path, "adhoc:7777", "box").unwrap());
        assert_eq!(save_host_machine(&path, "nas", "bad\"toml").unwrap_err().kind(), io::ErrorKind::InvalidInput);

        // 8. Quoted inline-table keys containing `#` or quotes stay quoted across rewrites
        //    so comments/braces/tokens are never corrupted (regression for both machine & disconnected).
        let quoted_raw = "[hosts]\nlab = { addr = \"100.64.0.3:7777\", \"owner#tag\" = \"keep\", 'token' = \"file:/keys/lab\" }  # note\n";
        let (q1, qhit1) = set_host_machine_text(quoted_raw, "lab", "rack-1").unwrap();
        assert!(
            qhit1
                && q1.contains("\"owner#tag\" = \"keep\"")
                && q1.contains("'token' = \"file:/keys/lab\"")
                && q1.contains("machine = \"rack-1\"")
                && q1.contains("# note"),
            "{q1}"
        );
        let mut qcfg = Config::default();
        apply(&mut qcfg, &q1).unwrap();
        assert_eq!(qcfg.hosts.len(), 1);
        assert_eq!((qcfg.hosts[0].machine.as_str(), qcfg.hosts[0].token.as_str()), ("rack-1", "file:/keys/lab"));

        let (q2, qhit2) = set_host_disconnected_text(&q1, "lab", true);
        assert!(qhit2 && q2.contains("\"owner#tag\" = \"keep\"") && q2.contains("'token' = \"file:/keys/lab\"") && q2.contains("disconnected = true"), "{q2}");
        let mut qcfg2 = Config::default();
        apply(&mut qcfg2, &q2).unwrap();
        assert!(qcfg2.hosts[0].disconnected && qcfg2.hosts[0].machine == "rack-1" && qcfg2.hosts[0].token == "file:/keys/lab");
    }
}
