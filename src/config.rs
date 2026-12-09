//! ~/.config/bedside/config.toml: a small TOML subset (see README "Configuration").
//! `[section]`, `key = value` with numbers, "strings", true/false and
//! ["string", ...] arrays, and # comments.
use crate::store::Tiers;
use crate::sys;
use std::io;
use std::path::PathBuf;

#[derive(Clone, Debug, Default)]
pub struct Host {
    pub name: String,
    pub addr: String,
    /// the client token to authenticate with: "file:PATH" or "env:VAR"
    /// ("" = none); see crate::auth::load_key
    pub token: String,
}

impl Host {
    pub fn new(name: &str, addr: &str) -> Host {
        Host { name: name.into(), addr: addr.into(), token: String::new() }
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

#[derive(Clone, Debug)]
pub struct Config {
    /// Path this config was loaded from (empty for in-memory `Config::default()`).
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub socket: String,
    pub interval: u32,
    pub fsync_seconds: u32,
    pub price_per_kwh: Option<f64>,
    pub currency: String,
    pub baseline_watts: f64,
    pub psu_efficiency: f64,
    pub tiers: Tiers,
    pub jobs_retention: i64,
    pub listen: Vec<String>,
    pub hosts: Vec<Host>,
    pub plug: Plug,
    pub agent_coord_dir: PathBuf,
    pub cgroup_root: PathBuf,
    pub jobs: bool,
    /// TUI look: "classic" or "btop".
    pub style: String,
    /// TUI: mouse reporting (clicks, wheel, swipes). Off keeps the
    /// terminal's own text selection without holding Shift.
    pub mouse: bool,
    /// [api] proc_args: who gets process command lines: "local" (the Unix
    /// socket only; TCP clients get names), "all" or "none"
    pub proc_args: String,
    /// [api] auth: "required", "optional", "off", or "" (unset: required
    /// when the tokens file exists, else off)
    pub auth: String,
    /// [api] tokens: the daemon's tokens file
    pub tokens: PathBuf,
    /// btop view memory box: "merged" (stacked bar + stacked graph) or "split".
    pub mem_graphs: String,
    /// Legacy key (kept parsed for backwards compatibility; use `[theme]` via `bedside import-btop`).
    pub btop_theme: String,
    /// `[btop]` view options stored directly in bedside' config.toml.
    pub btop_opts: crate::tui::btheme::Opts,
    /// String-valued `[btop]` options (`net_iface`, `disks_filter`, `custom_cpu_name`).
    pub btop_text: crate::tui::btheme::TextOpts,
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
    /// [api] agent_details: who gets session ids, paths and titles:
    /// "local" (the Unix socket), "all" or "none"
    pub agent_details: String,
    /// [agent_prices] model = "in, out, cache_read[, write_5m, write_1h]" (USD/Mtok)
    pub agent_prices: Vec<(String, [f64; 5])>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            config_path: PathBuf::new(),
            data_dir: PathBuf::new(),
            socket: String::new(),
            interval: if sys::IS_MACOS { 2 } else { 1 },
            fsync_seconds: 5,
            price_per_kwh: None,
            currency: "$".into(),
            baseline_watts: 30.0,
            psu_efficiency: 0.9,
            tiers: Tiers::default(),
            jobs_retention: 180 * 86400,
            listen: Vec::new(),
            hosts: Vec::new(),
            plug: Plug::default(),
            agent_coord_dir: PathBuf::new(),
            cgroup_root: PathBuf::new(),
            jobs: true,
            style: "btop".into(),
            mouse: true,
            proc_args: "local".into(),
            auth: String::new(),
            tokens: PathBuf::new(),
            mem_graphs: "merged".into(),
            btop_theme: String::new(),
            btop_opts: crate::tui::btheme::Opts::default(),
            btop_text: crate::tui::btheme::TextOpts::default(),
            theme_entries: Vec::new(),
            cache_ttl: 900,
            thresholds: Vec::new(),
            agents: true,
            agents_retention: 30 * 86400,
            agents_scan: 5,
            agents_read_kib: 4096,
            agent_details: "local".into(),
            agent_prices: Vec::new(),
        }
    }
}

/// Name used for the default config, state and socket paths.
pub const APP: &str = "bedside";
/// The name bedside had before: its folders are moved on first use.
pub const LEGACY_APP: &str = "vitals";

/// Move a folder of the old name to the new one and leave a link at the old
/// path (configs refer to files such as `~/.config/vitals/keys/nas`). Nothing
/// happens when the new folder exists, the old one is a link or missing, or
/// (`lock`) a daemon still holds the old folder's `lock`. Returns true when
/// it moved.
pub fn migrate_dir(old: &std::path::Path, new: &std::path::Path, lock: bool) -> bool {
    if new.symlink_metadata().is_ok() {
        return false;
    }
    match old.symlink_metadata() {
        Ok(m) if m.is_dir() => {}
        _ => return false,
    }
    if lock && let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(old.join("lock")) {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on an fd we own; LOCK_NB never blocks. The lock
        // goes with the file when it closes.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return false; // an old daemon is running on it
        }
    }
    if let Some(p) = new.parent() {
        let _ = sys::mkdirp(p);
    }
    if std::fs::rename(old, new).is_err() {
        return false;
    }
    let _ = std::os::unix::fs::symlink(new, old);
    crate::elog!("moved {} to {} (a link stays at the old path)", old.display(), new.display());
    true
}

/// Move the default config and state folders of the old name (`vitals`) to
/// bedside's, once. Only the defaults: `--config`/`--data` paths are the
/// caller's. The state folder waits until no old daemon holds it.
pub fn migrate_legacy(config_default: bool, data_default: bool) {
    let dirs = |base: Option<String>, fallback: &str| -> (PathBuf, PathBuf) {
        let b = base.unwrap_or_else(|| format!("{}/{fallback}", sys::home()));
        (PathBuf::from(format!("{b}/{LEGACY_APP}")), PathBuf::from(format!("{b}/{APP}")))
    };
    if config_default {
        let (old, new) = dirs(sys::getenv("XDG_CONFIG_HOME"), ".config");
        migrate_dir(&old, &new, false);
    }
    if data_default {
        let (old, new) = dirs(sys::getenv("XDG_STATE_HOME"), ".local/state");
        migrate_dir(&old, &new, true);
    }
}

fn expand(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", sys::home()),
        None => p.to_string(),
    }
}

fn config_dir() -> String {
    match sys::getenv("XDG_CONFIG_HOME") {
        Some(x) => format!("{x}/{APP}"),
        None => format!("{}/.config/{APP}", sys::home()),
    }
}

pub fn default_path() -> PathBuf {
    PathBuf::from(format!("{}/config.toml", config_dir()))
}

pub fn default_socket(data_dir: &std::path::Path) -> String {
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
    // errors carry the name Zig prints ("bedside: config: NotFound")
    let text = match sys::read_file(&p, 1 << 20) {
        Ok(t) => String::from_utf8_lossy(&t).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound && path.is_none() => String::new(),
        Err(e) => return Err(io::Error::new(e.kind(), zig_error_name(&e))),
    };
    if let Err(m) = apply(&mut cfg, &text) {
        if m.starts_with("config line") {
            crate::elog!("{m}");
        }
        return Err(io::Error::new(io::ErrorKind::InvalidData, "BadConfig"));
    }
    finish(&mut cfg);
    cfg.config_path = PathBuf::from(&p);
    Ok(cfg)
}

/// The name of Zig's sys.Error for a failed read (testlangs/zig/src/sys.zig): NotFound,
/// Access, or Sys for anything else (a directory, a file over the limit).
fn zig_error_name(e: &io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::NotFound => "NotFound",
        io::ErrorKind::PermissionDenied => "Access",
        _ => "Sys",
    }
}

/// Fill in path defaults that depend on the environment.
pub fn finish(cfg: &mut Config) {
    if cfg.data_dir.as_os_str().is_empty() {
        cfg.data_dir = match sys::getenv("XDG_STATE_HOME") {
            Some(x) => PathBuf::from(format!("{x}/{APP}")),
            None => PathBuf::from(format!("{}/.local/state/{APP}", sys::home())),
        };
    }
    if cfg.socket.is_empty() {
        cfg.socket = default_socket(&cfg.data_dir);
    }
    if cfg.agent_coord_dir.as_os_str().is_empty() {
        cfg.agent_coord_dir = PathBuf::from(format!("{}/.local/state/agent-coord", sys::home()));
    }
    if cfg.cgroup_root.as_os_str().is_empty() {
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        cfg.cgroup_root = PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"));
    }
    if cfg.tokens.as_os_str().is_empty() {
        cfg.tokens = PathBuf::from(format!("{}/tokens", config_dir()));
    }
    cfg.tiers.raw.interval = cfg.interval;
}

fn unquote(v: &str) -> &str {
    let b = v.as_bytes();
    if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
        &v[1..v.len() - 1]
    } else {
        v
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_str = 0u8;
    for (i, ch) in line.bytes().enumerate() {
        if in_str != 0 {
            if ch == in_str {
                in_str = 0;
            }
        } else if ch == b'"' || ch == b'\'' {
            in_str = ch;
        } else if ch == b'#' {
            return &line[..i];
        }
    }
    line
}

/// Split `a = "x", b = 'y, z'` at the commas outside quotes.
fn split_top(v: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut q, mut from) = (0u8, 0);
    for (i, c) in v.bytes().enumerate() {
        if q != 0 {
            if c == q {
                q = 0;
            }
        } else if c == b'"' || c == b'\'' {
            q = c;
        } else if c == b',' {
            out.push(&v[from..i]);
            from = i + 1;
        }
    }
    out.push(&v[from..]);
    out
}

/// A `[hosts]` value: "addr", or an inline table
/// `{ addr = "nas.example:7777", token = "file:~/.config/bedside/keys/nas" }`.
fn parse_host(name: &str, val_raw: &str) -> Result<Host, String> {
    let v = val_raw.trim();
    let Some(inner) = v.strip_prefix('{').and_then(|r| r.strip_suffix('}')) else {
        return Ok(Host::new(name, unquote(v)));
    };
    let mut h = Host::new(name, "");
    for item in split_top(inner) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (k, val) = item.split_once('=').ok_or_else(|| format!("host {name}: expected key = value in {{ }}"))?;
        let val = unquote(val.trim());
        match unquote(k.trim()) {
            "addr" => h.addr = val.to_string(),
            "token" => h.token = match val.strip_prefix("file:") {
                Some(p) => format!("file:{}", expand(p)),
                None => val.to_string(),
            },
            _ => {}
        }
    }
    if h.addr.is_empty() {
        return Err(format!("host {name}: no addr"));
    }
    Ok(h)
}

fn parse_array(v: &str) -> Vec<String> {
    v.trim_matches(|c| c == ' ' || c == '[' || c == ']')
        .split(',')
        .map(|item| unquote(item.trim_matches(' ')).to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

/// A bare number in the retention section means days.
fn duration(v: &str) -> Result<i64, String> {
    let d = match v.parse::<i64>() {
        Ok(n) => n.checked_mul(86400).ok_or_else(|| format!("bad duration '{v}'"))?,
        Err(_) => sys::parse_duration(v).ok_or_else(|| format!("bad duration '{v}'"))?,
    };
    // `now - retention` must not overflow
    Ok(d.clamp(0, sys::SANE_TIME))
}

fn num(v: &str) -> Result<f64, String> {
    v.parse::<f64>().map_err(|_| format!("bad number '{v}'"))
}

pub fn apply(cfg: &mut Config, text: &str) -> Result<(), String> {
    let mut section = String::new();
    for (lineno, raw) in text.split('\n').enumerate() {
        let line = strip_comment(raw).trim_matches(|c| c == ' ' || c == '\t' || c == '\r');
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            section = line.trim_matches(|c| c == ' ' || c == '[' || c == ']').to_string();
            continue;
        }
        let Some(eq) = line.find('=') else {
            return Err(format!("config line {}: expected key = value", lineno + 1));
        };
        let key = unquote(line[..eq].trim_matches(|c| c == ' ' || c == '\t'));
        let val_raw = line[eq + 1..].trim_matches(|c| c == ' ' || c == '\t');
        let val = unquote(val_raw);
        match section.as_str() {
            "" | "power" => match key {
                "data_dir" | "dir" => cfg.data_dir = PathBuf::from(expand(val)),
                "interval" => cfg.interval = num(val)?.max(1.0).min(3600.0) as u32,
                "fsync_seconds" => cfg.fsync_seconds = num(val)?.max(1.0) as u32,
                "price_per_kwh" => cfg.price_per_kwh = Some(num(val)?),
                "currency" => cfg.currency = val.to_string(),
                "baseline_watts" => cfg.baseline_watts = num(val)?,
                "psu_efficiency" => cfg.psu_efficiency = num(val)?,
                "agent_coord_dir" => cfg.agent_coord_dir = PathBuf::from(expand(val)),
                "cgroup_root" => cfg.cgroup_root = PathBuf::from(val),
                "jobs" => cfg.jobs = val != "false",
                "agents" => cfg.agents = val != "false",
                "style" => cfg.style = val.to_string(),
                "mouse" => cfg.mouse = val != "false",
                "mem_graphs" => cfg.mem_graphs = val.to_string(),
                "btop_theme" => cfg.btop_theme = expand(val),
                _ => {}
            },
            "retention" => {
                let d = duration(val)?;
                match key {
                    "raw" => cfg.tiers.raw.retention = d,
                    "1m" => cfg.tiers.m1.retention = d,
                    "15m" => cfg.tiers.m15.retention = d,
                    "jobs" => cfg.jobs_retention = d,
                    "agents" => cfg.agents_retention = d,
                    _ => {}
                }
            }
            "cache" => {
                if key == "ttl" {
                    cfg.cache_ttl = sys::parse_duration(val).ok_or_else(|| format!("bad duration '{val}'"))?;
                }
            }
            "api" => match key {
                "socket" => cfg.socket = expand(val),
                "listen" => cfg.listen = parse_array(val_raw),
                "proc_args" => cfg.proc_args = val.to_string(),
                "auth" => {
                    if crate::auth::Mode::parse(val).is_none() {
                        return Err(format!("config line {}: auth must be \"required\", \"optional\" or \"off\"", lineno + 1));
                    }
                    cfg.auth = val.to_string()
                }
                "tokens" => cfg.tokens = PathBuf::from(expand(val)),
                "agent_details" => {
                    if !matches!(val, "local" | "all" | "none") {
                        return Err(format!("config line {}: agent_details must be \"local\", \"all\" or \"none\"", lineno + 1));
                    }
                    cfg.agent_details = val.to_string()
                }
                _ => {}
            },
            "agents" => match key {
                "enabled" => cfg.agents = val != "false",
                "scan_seconds" => cfg.agents_scan = num(val)?.clamp(1.0, 3600.0) as i64,
                "read_kib" => cfg.agents_read_kib = num(val)?.clamp(64.0, 1048576.0) as usize,
                _ => {}
            },
            "agent_prices" => {
                let p = crate::agents::prices::parse_entry(val).ok_or_else(|| format!("config line {}: want \"input, output, cache_read[, write_5m, write_1h]\" in USD per million tokens", lineno + 1))?;
                cfg.agent_prices.retain(|(m, _)| m != key);
                cfg.agent_prices.push((key.to_string(), p));
            }
            "thresholds" => {
                // a number, or false / "off" to turn a built-in default off
                let limit = match val {
                    "false" | "off" => None,
                    v => Some(num(v).map_err(|e| format!("config line {}: {e}", lineno + 1))?),
                };
                cfg.thresholds.retain(|t| t.pattern != key);
                cfg.thresholds.push(crate::series::Threshold { pattern: key.to_string(), limit });
            }
            "btop" => {
                crate::tui::btheme::apply_opt_text(&mut cfg.btop_opts, &mut cfg.btop_text, key, val);
            }
            "theme" => {
                cfg.theme_entries.retain(|(k, _)| k != key);
                cfg.theme_entries.push((key.to_string(), val.to_string()));
            }
            "hosts" => cfg.hosts.push(parse_host(key, val_raw).map_err(|e| format!("config line {}: {e}", lineno + 1))?),
            "plug" | "power.plug" => match key {
                "type" => cfg.plug.kind = val.to_string(),
                "url" => cfg.plug.url = val.to_string(),
                "channel" => cfg.plug.channel = num(val)? as u32,
                "interval" => cfg.plug.interval = num(val)?.max(1.0) as u32,
                _ => {}
            },
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_parse() {
        let mut cfg = Config::default();
        apply(
            &mut cfg,
            r#"# bedside config
price_per_kwh = 0.55   # USD
baseline_watts = 25
style = "btop"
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
        assert_eq!(cfg.style, "btop");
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
        assert!(cfg.thresholds.is_empty());
        apply(&mut cfg, "[thresholds]\ncpu = 80  # busy\n\"t.cpu\" = 85\n\"g*.t\" = 80\n'd.*.u' = off\nmem.press = false\n").unwrap();
        let th: Vec<(&str, Option<f64>)> = cfg.thresholds.iter().map(|t| (t.pattern.as_str(), t.limit)).collect();
        assert_eq!(th, [("cpu", Some(80.0)), ("t.cpu", Some(85.0)), ("g*.t", Some(80.0)), ("d.*.u", None), ("mem.press", None)]);
        assert!(apply(&mut cfg, "[thresholds]\ncpu = lots").is_err());
        assert!(apply(&mut cfg, "nonsense").is_err());
        assert!(apply(&mut cfg, "[hosts]\nx = { token = \"file:/k\" }").is_err(), "no addr");
        assert!(apply(&mut cfg, "[api]\nauth = \"maybe\"").is_err());
        apply(&mut cfg, "[api]\nauth = \"optional\"\ntokens = \"/etc/t\"").unwrap();
        assert!(apply(&mut cfg, "[api]\nagent_details = \"some\"").is_err());
        apply(&mut cfg, "agents = false\n[api]\nagent_details = \"none\"\n[retention]\nagents = 7\n[agents]\nscan_seconds = 10\n[agent_prices]\n\"gpt-x\" = \"1, 8, 0.1\"\n").unwrap();
        assert!(!cfg.agents);
        assert_eq!((cfg.agent_details.as_str(), cfg.agents_retention, cfg.agents_scan), ("none", 7 * 86400, 10));
        assert_eq!(cfg.agent_prices, [("gpt-x".to_string(), [1.0, 8.0, 0.1, 1.25, 2.0])]);
        assert!(apply(&mut cfg, "[agent_prices]\nm = \"cheap\"").is_err());
        assert_eq!((cfg.auth.as_str(), cfg.tokens.to_str().unwrap()), ("optional", "/etc/t"));
    }

    #[test]
    fn config_numbers_out_of_range_saturate() {
        let mut cfg = Config::default();
        apply(&mut cfg, "interval = 1e30\nfsync_seconds = nan\n[retention]\nraw = 999999999y\n1m = -106751991167300\n[plug]\nchannel = -3\ninterval = inf\n").unwrap();
        assert_eq!(cfg.interval, 3600);
        assert_eq!(cfg.fsync_seconds, 1);
        assert_eq!(cfg.plug.channel, 0);
        assert_eq!(cfg.plug.interval, u32::MAX);
        assert_eq!(cfg.tiers.m1.retention, 0);
        assert!(apply(&mut cfg, "[retention]\nraw = 999999999999999999").is_err());
        apply(&mut cfg, "interval = 2.5\nfsync_seconds = 1e10").unwrap();
        assert_eq!(cfg.interval, 2);
        assert_eq!(cfg.fsync_seconds, u32::MAX);
    }

    /// Regression (flags config-missing): Rust printed the OS error text;
    /// Zig prints NotFound, Access or Sys.
    #[test]
    fn config_read_errors_use_zig_names() {
        let e = load(Some("/nonexistent/bedside/config.toml")).err().unwrap();
        assert_eq!(e.to_string(), "NotFound");
        let e = load(Some("/")).err().unwrap();
        assert_eq!(e.to_string(), "Sys");
    }
    #[test]
    fn legacy_folders_move_once_and_leave_a_link() {
        let tmp = crate::store::TmpDir::new("migrate");
        let (old, new) = (tmp.0.join("vitals"), tmp.0.join("bedside"));
        std::fs::create_dir_all(old.join("keys")).unwrap();
        std::fs::write(old.join("keys/nas"), "secret").unwrap();
        assert!(migrate_dir(&old, &new, false));
        assert!(new.join("keys/nas").is_file());
        assert!(old.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(old.join("keys/nas")).unwrap(), "secret", "old paths still work");
        assert!(!migrate_dir(&old, &new, false), "once");
        // a state folder whose lock a daemon holds stays put
        let (old2, new2) = (tmp.0.join("state-vitals"), tmp.0.join("state-bedside"));
        std::fs::create_dir_all(&old2).unwrap();
        let held = std::fs::File::create(old2.join("lock")).unwrap();
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a file we own.
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        assert!(!migrate_dir(&old2, &new2, true));
        drop(held);
        assert!(migrate_dir(&old2, &new2, true));
    }

}
