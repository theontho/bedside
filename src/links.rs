//! Links between agent sessions and agent-coord jobs: the one place where
//! agent tracking and job tracking meet. The link types are plain data; the
//! functions below are the only code that needs both trackers: a build
//! without one of them gets its stand-in (`crate::features`), never present,
//! so the links are empty.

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
