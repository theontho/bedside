//! Links between agent sessions and agent-coord jobs: the one place where
//! agent tracking and job tracking meet. The link types are plain data; the
//! functions below are the only code that needs both trackers, so they are
//! what a build without one of them leaves out (empty links).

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
pub fn agents_for_jobs(agents: Option<&mut crate::agents::Tracker>, jobs: &crate::jobs::Tracker, now: i64, details: bool) -> Vec<AgentLink> {
    match agents {
        Some(a) => a.match_jobs(now, &jobs.live_links(), details),
        None => Vec::new(),
    }
}

/// The live jobs to link onto agent sessions, for the agents answer: none
/// without job tracking.
pub fn jobs_for_agents(jobs: Option<&crate::jobs::Tracker>) -> Vec<JobLink> {
    jobs.map(|j| j.live_links()).unwrap_or_default()
}
