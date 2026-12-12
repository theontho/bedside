//! Reading a host's copy in the collector's store: `summary`/`export
//! --host` and the fleet view use it when the host does not answer.
//!
//! `<collector dir>/<host>/` holds `1m/` and `15m/` rollup chunks in the
//! store's own format (docs/FORMAT.md), the host's info as of the last
//! pull (`info`) and the pull's progress (`state`); docs/COLLECTOR.md.
use crate::store::{self, QueryResult, Tier, Tiers};
use std::path::{Path, PathBuf};

/// The tiers a copy keeps (retention is the reader's business: a copy is
/// read as far back as it goes).
pub const M1: Tier = Tier { name: "1m", interval: 60, chunk_secs: 86400, retention: i64::MAX / 4 };
pub const M15: Tier = Tier { name: "15m", interval: 900, chunk_secs: 7 * 86400, retention: i64::MAX / 4 };

/// The directory name of a host's copy: its config name with anything but
/// letters, digits, `.`, `_` and `-` as `_` (and no leading dot).
pub fn dir_name(name: &str) -> String {
    let mut s: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    if s.is_empty() || s.starts_with('.') {
        s.insert(0, '_');
    }
    s
}

pub use crate::sys::ago;

/// `key=value` lines: the value of `key`.
pub fn kv<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
}

/// One host's copy.
pub struct Copy {
    pub dir: PathBuf,
    /// the host's info text at the last pull
    pub info: String,
    /// the pull's state file (`key=value` lines)
    pub state: String,
}

/// The copy of host `name` under the collector directory `root`, if the
/// collector has stored any of its history.
pub fn open(root: &Path, name: &str) -> Option<Copy> {
    let dir = root.join(dir_name(name));
    let has = [M1, M15].iter().any(|t| !store::list_chunks(&store::tier_dir(&dir, t.name)).is_empty());
    if !has {
        return None;
    }
    let read = |f: &str| crate::sys::read_file(dir.join(f), 1 << 20).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    Some(Copy { info: read("info"), state: read("state"), dir })
}

impl Copy {
    /// When the host last answered a pull (Unix seconds; 0: unknown).
    pub fn pulled_at(&self) -> i64 {
        kv(&self.state, "ok").and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    /// The end of the history copied: where the next 1-minute pull starts.
    pub fn until(&self) -> i64 {
        ["next.1m", "next.15m"].iter().filter_map(|k| kv(&self.state, k)?.parse::<i64>().ok()).max().unwrap_or(0)
    }

    /// The host's sampling interval, from its info.
    pub fn interval(&self) -> u32 {
        kv(&self.info, "interval").and_then(|v| v.parse::<f64>().ok()).map_or(1, |v| v.clamp(1.0, 86400.0) as u32)
    }

    /// "collector copy, pulled 12m ago".
    pub fn label(&self, now: i64) -> String {
        match self.pulled_at() {
            0 => "collector copy".to_string(),
            t => format!("collector copy, pulled {} ago", ago(now - t)),
        }
    }

    /// The oldest chunk start of a tier (None: no chunk).
    fn oldest(&self, t: &Tier) -> Option<i64> {
        store::list_chunks(&store::tier_dir(&self.dir, t.name)).first().copied()
    }

    /// Tiers for `store::pick_tier` over this copy at time `now`: no raw
    /// tier, and each rollup tier as far back as its oldest chunk (not at
    /// all without one: a host kept without its 15-minute tier is read
    /// from the 1-minute one at any step).
    pub fn tiers(&self, now: i64) -> Tiers {
        let ret = |t: &Tier| self.oldest(t).map_or(0, |o| now.saturating_sub(o).max(0));
        Tiers {
            raw: Tier { name: "raw", interval: 60, chunk_secs: 3600, retention: 0 },
            m1: Tier { retention: ret(&M1), ..M1 },
            m15: Tier { retention: ret(&M15), ..M15 },
        }
    }

    /// History of `names` over `[start, end)` in buckets of `step` seconds.
    pub fn query(&self, names: &[&str], start: i64, end: i64, step: u32, now: i64) -> QueryResult {
        let tier = store::pick_tier(&self.tiers(now), start, step, now);
        let mut res = QueryResult::new(names, start, end, step, tier.name);
        store::query_files(&self.dir, &tier, &mut res);
        res
    }

    /// The series the copy holds: those of the newest chunks of each tier.
    pub fn names(&self) -> Vec<String> {
        let mut list: Vec<String> = Vec::new();
        for (t, n) in [(M1, 2), (M15, 1)] {
            let dir = store::tier_dir(&self.dir, t.name);
            for &start in store::list_chunks(&dir).iter().rev().take(n) {
                let Ok(data) = store::read_chunk(&dir, start) else { continue };
                let Ok(mut cr) = store::ChunkReader::open(&data) else { continue };
                while let Ok(Some(e)) = cr.next_entry() {
                    if !list.iter().any(|x| *x == e.name) {
                        list.push(e.name.to_string());
                    }
                }
            }
        }
        list
    }
}
