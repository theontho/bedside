//! Per-job tracking for agent-coord leases (stub; Linux cgroup v2).
use crate::collect::Collector;
use crate::config::Config;
use crate::store::QueryResult;
use std::io;
use std::path::Path;

pub const SERIES_NAMES: [&str; 11] = ["cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"];
pub const SERIES_SCALES: [u32; 11] = [100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10];

pub struct Tracker {}

impl Tracker {
    pub fn new(_cfg: &Config) -> io::Result<Tracker> {
        Ok(Tracker {})
    }
    /// Called every daemon tick; samples jobs every 2 s.
    pub fn tick(&mut self, _now: i64, _col: &mut Collector) {}
    /// JSON for the 'j' request: `{"live":[...],"done":[...]}`.
    pub fn write_json(&self, out: &mut String, _since: i64) {
        out.push_str("{\"live\":[],\"done\":[]}");
    }
    /// Series of one job (lease id or unit) as a query result (tier "job").
    pub fn series(&self, key: &str) -> QueryResult {
        let _ = key;
        QueryResult::new(&SERIES_NAMES, 0, 2, 2, "job")
    }
    /// Flush blocks and persist live accumulators (also done on Drop).
    pub fn shutdown(&mut self) {}
}

/// Append summary objects (comma-separated) of jobs that ended at or after `since`.
pub fn append_summaries(_dir: &Path, _since: i64, _out: &mut String) {}
