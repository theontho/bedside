//! Links between agent sessions and agent-coord jobs: the one place where
//! agent tracking and job tracking meet. The link types are plain data; the
//! functions below are the only code that needs both trackers: a build
//! without one of them gets its stand-in (`crate::features`), never present,
//! so the links are empty. Also the plain data the trackers hand to alert
//! rules (`jobs.done`, `agents.waiting`), so neither tracker depends on the
//! alerts feature.

/// Lightweight summary of a live job for linking with live agent sessions.
#[derive(Clone, Debug, Default)]
pub struct JobLink {
    pub lease: String,
    pub label: String,
    pub agent: String,
    pub repo: String,
    pub pid: i32,
    pub cpu_h: f64,
    pub mem_peak: u64,
}

/// Agent session matched to a live job lease (for `req::JOBS` JSON).
#[derive(Clone, Debug, Default)]
pub struct AgentLink {
    pub lease: String,
    pub kind: String,
    pub session: String,
}

/// A job that ended, for `jobs.done` alert rules
/// (`JobsTracker::take_ended`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JobEnd {
    pub lease: String,
    pub label: String,
    pub agent: String,
    pub start: i64,
    pub end: i64,
    /// it held the GPU lock or used the GPU (time or memory measured)
    pub gpu: bool,
}

/// A coding-agent session waiting for input, for `agents.waiting` alert
/// rules (`AgentsTracker::waiting`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentWaiting {
    pub kind: &'static str,
    pub session: String,
    /// waiting since (its log's last write)
    pub since: i64,
    /// where it runs: the repository (and worktree), or the directory
    pub place: String,
    pub title: String,
}

/// Agent sessions matched to the live jobs of `jobs`, for the jobs answer:
/// none without agent tracking.
pub fn agents_for_jobs(agents: Option<&mut crate::features::AgentsTracker>, jobs: &crate::features::JobsTracker, now: i64, details: bool) -> Vec<AgentLink> {
    match agents {
        Some(a) => a.match_jobs(now, &jobs.live_links(), details),
        None => Vec::new(),
    }
}

/// The live jobs to link onto agent sessions, for the agents answer: none
/// without job tracking.
pub fn jobs_for_agents(jobs: Option<&crate::features::JobsTracker>) -> Vec<JobLink> {
    jobs.map(|j| j.live_links()).unwrap_or_default()
}
