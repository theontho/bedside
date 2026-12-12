//! The info a daemon answers `i` with (`I`): `key=value` lines describing
//! the host and what the daemon serves (docs/PROTOCOL.md, "Info keys").
//! Unknown keys must be ignored, so a newer daemon's info reads fine.
//!
//! ```
//! use bedside_proto::info::Info;
//!
//! let info = Info::parse(b"host=nas\nproto=3\ninterval=1\nprocs=cpu,mem\nsensors=1\n");
//! assert_eq!(info.get("host"), Some("nas"));
//! assert_eq!(info.proto(), Some(3));
//! assert!(info.serves_procs() && info.serves_sensors() && !info.serves_agents());
//! ```

/// A parsed info answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pairs: Vec<(String, String)>,
}

impl Info {
    /// Parse an `I` payload. Lines without `=` are skipped; a `\r` before
    /// the newline is dropped; bytes that are not UTF-8 are replaced.
    pub fn parse(payload: &[u8]) -> Info {
        let text = String::from_utf8_lossy(payload);
        let pairs = text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Info { pairs }
    }

    /// The value of `key`, if the daemon sent it.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// The value of `key` as a finite number.
    pub fn num(&self, key: &str) -> Option<f64> {
        self.get(key)?.trim().parse().ok().filter(|v: &f64| v.is_finite())
    }

    /// Every `(key, value)` pair, in the order sent.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.pairs.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// The host's name (`host`).
    pub fn host(&self) -> Option<&str> {
        self.get("host")
    }

    /// The protocol version the daemon speaks (`proto`).
    pub fn proto(&self) -> Option<u32> {
        self.get("proto")?.trim().parse().ok()
    }

    /// Raw sampling interval in seconds (`interval`).
    pub fn interval(&self) -> Option<f64> {
        self.num("interval")
    }

    /// The daemon answers `p` (top processes); the sort keys it supports
    /// are in `procs`.
    pub fn serves_procs(&self) -> bool {
        self.get("procs").is_some_and(|v| !v.is_empty())
    }

    /// The daemon answers `n` (sensors).
    pub fn serves_sensors(&self) -> bool {
        self.get("sensors") == Some("1")
    }

    /// The daemon answers `g` (coding agents).
    pub fn serves_agents(&self) -> bool {
        self.get("agents").is_some()
    }

    /// The daemon evaluates alert rules and answers `w` (`alerts=1`; see
    /// [`crate::alerts`]).
    pub fn serves_alerts(&self) -> bool {
        self.get("alerts") == Some("1")
    }

    /// The daemon answers `t` (listening sockets, [`crate::listening`];
    /// `listening=1`). An older daemon answers it `E` "UnknownRequest".
    pub fn serves_listening(&self) -> bool {
        self.get("listening") == Some("1")
    }

    /// The daemon tracks agent-coord jobs (`jobs=1`).
    pub fn tracks_jobs(&self) -> bool {
        self.get("jobs") == Some("1")
    }

    /// The daemon understands [`crate::JOBS_GROUPS`] (`job_groups=1`).
    pub fn job_groups(&self) -> bool {
        self.get("job_groups") == Some("1")
    }
}

#[cfg(test)]
mod tests {
    use super::Info;

    #[test]
    fn parse_and_capabilities() {
        let i = Info::parse(b"host=a=b\r\nnoise\nproto=3\nagents=none\njobs=1\njob_groups=1\ninterval=inf\nlistening=1\n");
        assert_eq!(i.host(), Some("a=b"));
        assert_eq!(i.proto(), Some(3));
        assert!(i.serves_agents() && i.tracks_jobs() && i.job_groups() && i.serves_listening());
        assert!(!i.serves_procs() && !i.serves_sensors());
        assert_eq!(i.interval(), None);
        assert_eq!(i.iter().count(), 7);
        assert!(!Info::parse(b"listening=0\n").serves_listening());
        assert_eq!(Info::parse(b""), Info::default());
        assert!(Info::parse(b"alerts=1\n").serves_alerts() && !i.serves_alerts());
    }
}
