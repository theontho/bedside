//! The Cargo features (docs/FEATURES.md) and the narrow calls that shared
//! code (config, the daemon) makes into the optional areas.

use crate::config::Config;

/// Every optional feature, and whether this build has it.
pub const ALL: [(&str, bool); 4] =
    [("tui", cfg!(feature = "tui")), ("net", cfg!(feature = "net")), ("storage", cfg!(feature = "storage")), ("collector", cfg!(feature = "collector"))];

/// The features this build leaves out, comma-separated ("" for none).
pub fn missing() -> String {
    ALL.iter().filter(|(_, on)| !on).map(|(n, _)| *n).collect::<Vec<_>>().join(", ")
}

/// `name` is not built in: the message for a command that needs it.
pub fn not_built(what: &str, name: &str) -> String {
    format!("{what}: this bedside was built without the {name} feature")
}

/// A connection to a TCP address without the `net` feature.
pub const NO_NET: &str = "this bedside was built without the net feature (no TCP connections or remote hosts)";

/// Switch off what `cfg` turns on that this build leaves out, each with a
/// warning in `cfg.warnings` (a config shared between builds is not an
/// error). Called at the end of `config::apply`.
pub fn fit_config(cfg: &mut Config) {
    if !cfg!(feature = "collector") && cfg.collector.on() {
        cfg.warnings.push("[collector]: built without the collector feature; no history is pulled".into());
        cfg.collector.enabled = Some(false);
    }
    if !cfg!(feature = "net") {
        if !cfg.listen.is_empty() {
            cfg.warnings.push(format!("[api] listen = {:?}: built without the net feature; no TCP listener", cfg.listen));
            cfg.listen.clear();
        }
        // Preserve `[hosts]` multi-boot `machine` and `disconnected` metadata
        // on matching `[collector.host.NAME]` overrides before dropping TCP hosts.
        for o in &mut cfg.collector.per_host {
            if let Some(h) = cfg.hosts.iter().find(|h| h.name == o.name) {
                o.host_machine = h.machine.clone();
                o.host_disconnected = h.disconnected;
            }
        }
        // a host at a socket path still works
        let before = cfg.hosts.len();
        cfg.hosts.retain(|h| h.addr.starts_with("unix:") || crate::sys::is_socket_path(&h.addr));
        if cfg.hosts.len() != before {
            cfg.warnings.push(format!("[hosts]: built without the net feature; {} TCP host(s) left out", before - cfg.hosts.len()));
        }
    }
}

// ---------------------------------------------------------------- tui

/// Whether `[btop] key` is an option the TUI reads (every key passes
/// without the tui feature, which does not read them).
pub fn btop_key(key: &str) -> bool {
    #[cfg(feature = "tui")]
    {
        crate::tui::btheme::is_opt_key(key)
    }
    #[cfg(not(feature = "tui"))]
    {
        let _ = key;
        true
    }
}

/// A `[btop]` value the TUI would misread: a boolean option takes only
/// true or false (btop.conf's own True and False are for btop.conf).
pub fn btop_check(key: &str, val: &str) -> Result<(), String> {
    #[cfg(feature = "tui")]
    {
        let bool_opt = crate::tui::btheme::BOOL_OPTS.contains(&key);
        if bool_opt && val != "true" && val != "false" {
            return Err(format!("{key} = {val}: want true or false"));
        }
        if key == "follow_btop" && !["true", "false", "auto"].contains(&val) {
            return Err(format!("{key} = {val}: want true, false or \"auto\""));
        }
    }
    let _ = (key, val);
    Ok(())
}

/// Whether `[theme] key` is a key the TUI reads (as [`btop_key`]).
pub fn theme_key(key: &str) -> bool {
    #[cfg(feature = "tui")]
    {
        crate::tui::btheme::is_theme_key(key)
    }
    #[cfg(not(feature = "tui"))]
    {
        let _ = key;
        true
    }
}

// ---------------------------------------------------------------- collector

/// Start the daemon's collector when `[collector]` turns it on.
pub fn collector_start(cfg: &Config) {
    #[cfg(feature = "collector")]
    crate::collector::start(cfg);
    #[cfg(not(feature = "collector"))]
    let _ = cfg;
}

#[cfg(test)]
mod tests {
    use crate::config::{Config, apply};

    /// A config that turns on a feature this build leaves out is not an
    /// error: the feature stays off, with a warning.
    #[test]
    fn a_config_turning_on_a_missing_feature_gets_a_warning() {
        let mut cfg = Config::default();
        apply(&mut cfg, "[api]\nlisten = [\"127.0.0.1:7777\"]\n[hosts]\nnas = \"nas:7777\"\nhere = \"unix:/tmp/s.sock\"\n").unwrap();
        assert_eq!(cfg.listen.len(), cfg!(feature = "net") as usize);
        // a host at a socket path needs no TCP
        assert_eq!(cfg.hosts.len(), 1 + cfg!(feature = "net") as usize);
        let want = [!cfg!(feature = "net"), !cfg!(feature = "net")].iter().filter(|x| **x).count();
        assert_eq!(cfg.warnings.len(), want, "{:?}", cfg.warnings);
        // the defaults are what is built in, without warnings
        let mut d = Config::default();
        apply(&mut d, "").unwrap();
        assert!(d.warnings.is_empty());
    }
}
