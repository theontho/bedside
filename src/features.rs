//! The narrow calls that shared code (config, reports, the TUI) makes into
//! the optional areas: agent tracking and job tracking. Builds without an
//! area swap these for stubs here, so their callers need no gating of their
//! own.

use std::path::Path;

// ---------------------------------------------------------------- agents

/// The daemon does not track agents (no `agents=` info key).
pub fn agents_off_msg() -> &'static str {
    crate::agents::MSG_OFF
}

/// The agents answer without a daemon: the per-day table and limits from
/// the state file under `data_dir`.
pub fn agents_offline_json(data_dir: &Path, now: i64, since: i64) -> String {
    crate::agents::offline_json(data_dir, now, since)
}

/// One `[agent_prices]` entry of the config into `list`.
pub fn agent_price_entry(list: &mut Vec<(String, [f64; 5])>, key: &str, val: &str) -> Result<(), String> {
    crate::agents::prices::config_entry(list, key, val)
}

// ---------------------------------------------------------------- jobs

/// Job tracking is off in the daemon's config.
pub fn jobs_off_msg() -> &'static str {
    crate::jobs::MSG_OFF
}

/// No agent-coord state on the daemon's host.
pub fn jobs_no_agent_coord_msg() -> &'static str {
    crate::jobs::MSG_NO_AGENT_COORD
}

/// Why `bedside jobs` lists nothing (`jobs::no_jobs_note`).
pub fn jobs_empty_note(v: &crate::json::Value, jobs_info: Option<&str>) -> &'static str {
    crate::jobs::no_jobs_note(v, jobs_info)
}

/// Finished jobs since `since` from the job files under `dir`, appended to
/// `out` as JSON objects (the jobs answer without a daemon).
pub fn jobs_offline_summaries(dir: &Path, since: i64, out: &mut String) {
    crate::jobs::append_summaries(dir, since, out)
}
