//! ~/.config/vitals/config.toml: a small TOML subset (see README "Configuration").
//! `[section]`, `key = value` with numbers, "strings", true/false and
//! ["string", ...] arrays, and # comments.
use crate::store::Tiers;
use crate::sys;
use std::io;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Host {
    pub name: String,
    pub addr: String,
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
    /// btop view memory box: "merged" (stacked bar + stacked graph) or "split".
    pub mem_graphs: String,
    /// btop view theme: a btop theme name or path ("" = what btop.conf says).
    pub btop_theme: String,
    /// TUI: how long a host switched away from keeps its state ([cache] ttl).
    pub cache_ttl: i64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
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
            mem_graphs: "merged".into(),
            btop_theme: String::new(),
            cache_ttl: 900,
        }
    }
}

/// Name used for the default config, state and socket paths.
pub const APP: &str = "vitals-rs";

fn expand(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", sys::home()),
        None => p.to_string(),
    }
}

pub fn default_socket(data_dir: &std::path::Path) -> String {
    #[cfg(windows)]
    {
        let _ = data_dir;
        crate::win::pipe::default_name()
    }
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
        None => match sys::getenv("XDG_CONFIG_HOME") {
            Some(x) => format!("{x}/{APP}/config.toml"),
            None => format!("{}/.config/{APP}/config.toml", sys::home()),
        },
    };
    // errors carry the name Zig prints ("vitals: config: NotFound")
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
        let uid = sys::uid();
        cfg.cgroup_root = PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"));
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
                _ => {}
            },
            "hosts" => cfg.hosts.push(Host { name: key.to_string(), addr: val.to_string() }),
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
            r#"# vitals config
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
        assert_eq!(cfg.hosts.len(), 2);
        assert_eq!(cfg.hosts[1].name, "nas");
        assert_eq!(cfg.plug.kind, "shelly");
        assert!(apply(&mut cfg, "nonsense").is_err());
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
        let e = load(Some("/nonexistent/vitals/config.toml")).err().unwrap();
        assert_eq!(e.to_string(), "NotFound");
        #[cfg(unix)]
        {
            let e = load(Some("/")).err().unwrap();
            assert_eq!(e.to_string(), "Sys");
        }
        #[cfg(windows)]
        {
            let big = std::env::temp_dir().join(format!("vitals-rs-big-cfg-{}.toml", std::process::id()));
            std::fs::write(&big, vec![b'#'; (1 << 20) + 1]).unwrap();
            let e = load(Some(&big.to_string_lossy())).err().unwrap();
            let _ = std::fs::remove_file(&big);
            assert_eq!(e.to_string(), "Sys");
        }
    }
}
