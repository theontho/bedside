//! The Cargo features (docs/FEATURES.md) and the narrow calls that shared
//! code (config, reports, the daemon, the TUI) makes into the optional
//! areas: agent tracking and job tracking. Builds without an area swap
//! these for stubs here, so their callers need little gating of their own.
//!
//! A build without a feature behaves like a daemon with it switched off in
//! its config: the daemon leaves its info key out (`agents=`, `jobs=1`) and
//! clients hide its views.

use crate::config::{Config, Encrypt};
use std::io;
use std::path::Path;

/// Every optional feature, and whether this build has it.
pub const ALL: [(&str, bool); 8] = [
    ("agents", cfg!(feature = "agents")),
    ("jobs", cfg!(feature = "jobs")),
    ("tui", cfg!(feature = "tui")),
    ("net", cfg!(feature = "net")),
    ("storage", cfg!(feature = "storage")),
    ("alerts", cfg!(feature = "alerts")),
    ("collector", cfg!(feature = "collector")),
    ("encrypt", cfg!(feature = "encrypt")),
];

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
    // the defaults are off for a feature that is not built in, so an "on"
    // here was set by the file
    if !cfg!(feature = "agents") && cfg.agents {
        cfg.agents = false;
        cfg.warnings.push("agents = true: built without the agents feature; agent tracking stays off".into());
    }
    if !cfg!(feature = "jobs") && cfg.jobs {
        cfg.jobs = false;
        cfg.warnings.push("jobs = true: built without the jobs feature; job tracking stays off".into());
    }
    if !cfg!(feature = "alerts") && cfg.alerts.on() {
        cfg.warnings.push(format!("[alerts.rules]: built without the alerts feature; {} rule(s) not evaluated", cfg.alerts.rules.len()));
        cfg.alerts.rules.clear();
    }
    if !cfg!(feature = "collector") && cfg.collector.on() {
        cfg.warnings.push("[collector]: built without the collector feature; no history is pulled".into());
        cfg.collector.enabled = Some(false);
    }
    // "required" stays: the daemon refuses to start rather than serve in
    // the clear (daemon::api::encrypt_setup), and a host's connections fail
    if !cfg!(feature = "encrypt") {
        if cfg.encrypt == Encrypt::On {
            cfg.warnings.push("[api] encrypt = \"on\": built without the encrypt feature; TCP connections are not encrypted".into());
            cfg.encrypt = Encrypt::Off;
        }
        for h in cfg.hosts.iter_mut().filter(|h| h.encrypt == Encrypt::On) {
            cfg.warnings.push(format!("[hosts] {}: encrypt = \"on\": built without the encrypt feature; its connections are not encrypted", h.name));
            h.encrypt = Encrypt::Off;
        }
    }
    if !cfg!(feature = "net") {
        if !cfg.listen.is_empty() {
            cfg.warnings.push(format!("[api] listen = {:?}: built without the net feature; no TCP listener", cfg.listen));
            cfg.listen.clear();
        }
        let d = &mut cfg.discovery;
        if d.advertise || d.browse {
            cfg.warnings.push("[discovery]: built without the net feature; hosts are neither advertised nor looked for".into());
            d.advertise = false;
            d.browse = false;
        }
        // a host at a socket path still works
        let before = cfg.hosts.len();
        cfg.hosts.retain(|h| h.addr.starts_with("unix:") || crate::sys::is_socket_path(&h.addr));
        if cfg.hosts.len() != before {
            cfg.warnings.push(format!("[hosts]: built without the net feature; {} TCP host(s) left out", before - cfg.hosts.len()));
        }
    }
}

/// Info keys (`key=value` lines of a daemon's info) that a client built
/// without the matching feature drops, so that it hides those views as it
/// does for a daemon that has them switched off.
pub fn hidden_info_key(key: &[u8]) -> bool {
    match key {
        b"agents" => !cfg!(feature = "agents"),
        b"jobs" | b"job_groups" => !cfg!(feature = "jobs"),
        _ => false,
    }
}

// ---------------------------------------------------------------- agents

#[cfg(feature = "agents")]
pub use crate::agents::Tracker as AgentsTracker;
#[cfg(not(feature = "agents"))]
pub use off::AgentsTracker;

/// The daemon's agent tracker: None when `agents = false` (nothing is
/// loaded, allocated or scanned) or not built in.
pub fn agents_tracker(cfg: &Config) -> Option<AgentsTracker> {
    #[cfg(feature = "agents")]
    if cfg.agents {
        crate::agents::prices::install(cfg);
        return Some(AgentsTracker::new(crate::agents::Opts::from_config(cfg)));
    }
    let _ = cfg;
    None
}

/// The daemon does not track agents (no `agents=` info key).
pub fn agents_off_msg() -> &'static str {
    #[cfg(feature = "agents")]
    {
        crate::agents::MSG_OFF
    }
    #[cfg(not(feature = "agents"))]
    {
        "this bedside was built without agent tracking (the agents feature)"
    }
}

/// The agents answer without a daemon: the per-day table and limits from
/// the state file under `data_dir`.
pub fn agents_offline_json(data_dir: &Path, now: i64, since: i64) -> String {
    #[cfg(feature = "agents")]
    {
        crate::agents::offline_json(data_dir, now, since)
    }
    #[cfg(not(feature = "agents"))]
    {
        let _ = (data_dir, since);
        format!("{{\"t\":{now},\"offline\":true,\"kinds\":[],\"live\":[],\"today\":[],\"spark\":[],\"days\":[]}}")
    }
}

/// One `[agent_prices]` entry of the config into `list` (ignored without
/// agent tracking).
pub fn agent_price_entry(list: &mut Vec<(String, [f64; 5])>, key: &str, val: &str) -> Result<(), String> {
    #[cfg(feature = "agents")]
    {
        crate::agents::prices::config_entry(list, key, val)
    }
    #[cfg(not(feature = "agents"))]
    {
        let _ = (list, key, val);
        Ok(())
    }
}

// ---------------------------------------------------------------- alerts

/// An `[alerts.rules]` entry: Err when it does not parse (not checked
/// without the alerts feature, which ignores the rules).
pub fn alert_rule_check(name: &str, text: &str) -> Result<(), String> {
    #[cfg(feature = "alerts")]
    {
        crate::alerts::rule::parse(name, text).map(|_| ())
    }
    #[cfg(not(feature = "alerts"))]
    {
        let _ = (name, text);
        Ok(())
    }
}

#[cfg(feature = "alerts")]
pub use crate::alerts::Engine as AlertsEngine;
#[cfg(not(feature = "alerts"))]
pub use alerts_off::AlertsEngine;

/// What alert rules read besides the sample: the trackers that are on.
#[derive(Default)]
pub struct AlertFeeds<'a> {
    pub agents: Option<&'a mut AgentsTracker>,
    pub jobs: Option<&'a mut JobsTracker>,
}

/// Take the alert rules and settings of `cfg` (`bedside reload`): the
/// engine is made, changed or dropped. What changed, for the log (empty:
/// nothing to say).
pub fn alerts_reload(engine: &mut Option<AlertsEngine>, cfg: &Config) -> String {
    #[cfg(feature = "alerts")]
    {
        match engine {
            Some(e) if cfg.alerts.on() => e.reload(cfg),
            Some(e) => {
                // its active alerts clear, as for removed rules
                let mut off = cfg.clone();
                off.alerts.rules.clear();
                e.reload(&off);
                e.stop();
                *engine = None;
                "alerts off".to_string()
            }
            None => {
                *engine = alerts_engine(cfg);
                match engine {
                    Some(_) => format!("alerts on, {} rule(s)", cfg.alerts.rules.len()),
                    None => String::new(),
                }
            }
        }
    }
    #[cfg(not(feature = "alerts"))]
    {
        let _ = (engine, cfg);
        String::new()
    }
}

/// The daemon's alert engine: None without rules, with `enabled = false`,
/// or not built in.
pub fn alerts_engine(cfg: &Config) -> Option<AlertsEngine> {
    #[cfg(feature = "alerts")]
    if cfg.alerts.on() {
        return crate::alerts::Engine::new(cfg);
    }
    let _ = cfg;
    None
}

#[cfg(not(feature = "alerts"))]
mod alerts_off {
    pub enum AlertsEngine {}

    impl AlertsEngine {
        pub fn tick(&mut self, _t: i64, _reg: &crate::series::Registry, _s: &crate::series::Sample, _feeds: super::AlertFeeds<'_>) {
            match *self {}
        }
        pub fn write_answer(&self, _out: &mut String, _now: i64) {
            match *self {}
        }
        pub fn shutdown(&mut self) {
            match *self {}
        }
    }
}

// ---------------------------------------------------------------- jobs

#[cfg(feature = "jobs")]
pub use crate::jobs::Tracker as JobsTracker;
#[cfg(not(feature = "jobs"))]
pub use off::JobsTracker;

/// The daemon's job tracker: None when `jobs = false` or not built in.
pub fn jobs_tracker(cfg: &Config) -> io::Result<Option<JobsTracker>> {
    #[cfg(feature = "jobs")]
    if cfg.jobs {
        return JobsTracker::new(cfg).map(Some);
    }
    let _ = cfg;
    Ok(None)
}

/// Job tracking is off in the daemon's config.
pub fn jobs_off_msg() -> &'static str {
    #[cfg(feature = "jobs")]
    {
        crate::jobs::MSG_OFF
    }
    #[cfg(not(feature = "jobs"))]
    {
        "this bedside was built without job tracking (the jobs feature)"
    }
}

/// No agent-coord state on the daemon's host.
pub fn jobs_no_agent_coord_msg() -> &'static str {
    #[cfg(feature = "jobs")]
    {
        crate::jobs::MSG_NO_AGENT_COORD
    }
    #[cfg(not(feature = "jobs"))]
    {
        jobs_off_msg()
    }
}

/// Why `bedside jobs` lists nothing (`jobs::no_jobs_note`).
pub fn jobs_empty_note(v: &crate::json::Value, jobs_info: Option<&str>) -> &'static str {
    #[cfg(feature = "jobs")]
    {
        crate::jobs::no_jobs_note(v, jobs_info)
    }
    #[cfg(not(feature = "jobs"))]
    {
        let _ = (v, jobs_info);
        jobs_off_msg()
    }
}

/// Finished jobs since `since` from the job files under `dir`, appended to
/// `out` as JSON objects (the jobs answer without a daemon).
pub fn jobs_offline_summaries(dir: &Path, since: i64, out: &mut String) {
    #[cfg(feature = "jobs")]
    crate::jobs::append_summaries(dir, since, out);
    #[cfg(not(feature = "jobs"))]
    let _ = (dir, since, out);
}

/// Stand-ins for the trackers of a feature that is not built in: types
/// with no values, so `Option<Tracker>` is always None and the daemon's
/// calls on it compile to nothing.
#[cfg(not(all(feature = "agents", feature = "jobs")))]
mod off {
    #[cfg(not(feature = "agents"))]
    pub enum AgentsTracker {}

    #[cfg(not(feature = "agents"))]
    impl AgentsTracker {
        pub fn info_value(&self) -> String {
            match *self {}
        }
        pub fn tick(&mut self, _t: i64, _reg: &mut crate::series::Registry, _s: &mut crate::series::Sample) {
            match *self {}
        }
        pub fn set_retention(&mut self, _secs: i64) {
            match *self {}
        }
        pub fn shutdown(&mut self) {
            match *self {}
        }
        pub fn cost_today(&self, _now: i64) -> Vec<(&'static str, f64)> {
            match *self {}
        }
        pub fn waiting(&mut self, _now: i64) -> Vec<crate::links::AgentWaiting> {
            match *self {}
        }
        pub fn match_jobs(&mut self, _now: i64, _jobs: &[crate::links::JobLink], _details: bool) -> Vec<crate::links::AgentLink> {
            match *self {}
        }
        #[allow(clippy::too_many_arguments)]
        pub fn write_json_with_jobs(
            &mut self,
            _out: &mut String,
            _now: i64,
            _since: i64,
            _details: bool,
            _jobs: &[crate::links::JobLink],
            _flags: u8,
            _days: u16,
        ) {
            match *self {}
        }
    }

    #[cfg(not(feature = "jobs"))]
    pub enum JobsTracker {}

    #[cfg(not(feature = "jobs"))]
    impl JobsTracker {
        pub fn tick(&mut self, _now: i64, _col: &mut crate::collect::Collector) {
            match *self {}
        }
        pub fn live_links(&self) -> Vec<crate::links::JobLink> {
            match *self {}
        }
        pub fn take_ended(&mut self) -> Vec<crate::links::JobEnd> {
            match *self {}
        }
        pub fn stop_ended(&mut self) {
            match *self {}
        }
        pub fn write_json_with_agents(&self, _out: &mut String, _since: i64, _agents: &[crate::links::AgentLink]) {
            match *self {}
        }
        pub fn write_groups_json(&mut self, _out: &mut String, _since: i64, _agents: &[crate::links::AgentLink]) {
            match *self {}
        }
        pub fn series(&self, _key: &str) -> crate::store::QueryResult {
            match *self {}
        }
        pub fn set_retention(&mut self, _secs: i64) {
            match *self {}
        }
        pub fn shutdown(&mut self) {
            match *self {}
        }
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
        apply(&mut cfg, "agents = true\njobs = true\n[api]\nlisten = [\"127.0.0.1:7777\"]\n[hosts]\nnas = \"nas:7777\"\nhere = \"unix:/tmp/s.sock\"\n")
            .unwrap();
        assert_eq!(cfg.agents, cfg!(feature = "agents"));
        assert_eq!(cfg.jobs, cfg!(feature = "jobs"));
        assert_eq!(cfg.listen.len(), cfg!(feature = "net") as usize);
        // a host at a socket path needs no TCP
        assert_eq!(cfg.hosts.len(), 1 + cfg!(feature = "net") as usize);
        let want = [!cfg!(feature = "agents"), !cfg!(feature = "jobs"), !cfg!(feature = "net"), !cfg!(feature = "net")].iter().filter(|x| **x).count();
        assert_eq!(cfg.warnings.len(), want, "{:?}", cfg.warnings);
        // the defaults are what is built in, without warnings
        let mut d = Config::default();
        apply(&mut d, "").unwrap();
        assert!(d.warnings.is_empty());
        assert_eq!((d.agents, d.jobs), (cfg!(feature = "agents"), cfg!(feature = "jobs")));
    }

    #[test]
    fn a_client_hides_the_views_it_leaves_out() {
        assert_eq!(super::hidden_info_key(b"agents"), !cfg!(feature = "agents"));
        assert_eq!(super::hidden_info_key(b"job_groups"), !cfg!(feature = "jobs"));
        assert!(!super::hidden_info_key(b"host"));
    }
}
