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

/// The directory name of a host's copy: its config name with every byte
/// but letters, digits, `_` and `-` (and `.` past the first) as `%XX`, so
/// that two names share a directory only if they differ in letter case
/// alone and the volume ignores case (`super::targets` takes one of them).
pub fn dir_name(name: &str) -> String {
    let mut s = String::with_capacity(name.len());
    for (i, b) in name.bytes().enumerate() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || (b == b'.' && i > 0) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    if s.is_empty() {
        s.push('%');
    }
    s
}

use crate::textfmt::span as ago;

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
        kv(&self.info, "interval").and_then(|v| v.parse::<f64>().ok()).filter(|v| !v.is_nan()).map_or(1, |v| v.clamp(1.0, 86400.0) as u32)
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
        let ret = |t: &Tier| self.oldest(t).map(|o| now.saturating_sub(o).max(0));
        let (r1, r15) = (ret(&M1), ret(&M15));
        // a tier the copy lacks stands in for by the other one, so that
        // `pick_tier`'s fallback (the 15-minute tier) is one with data
        let m1 = match (r1, r15) {
            (Some(r), _) => Tier { retention: r, ..M1 },
            (None, Some(r)) => Tier { retention: r, ..M15 },
            (None, None) => Tier { retention: 0, ..M1 },
        };
        let m15 = match r15 {
            Some(r) => Tier { retention: r, ..M15 },
            None => Tier { retention: i64::MAX / 4, ..m1 },
        };
        Tiers { raw: m1, m1, m15 }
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
        names_in_dir(&self.dir)
    }
}

/// The series a collector copy directory holds: those of the newest chunks of
/// each tier, deduplicated in first-seen order.
pub fn names_in_dir(root: &Path) -> Vec<String> {
    let mut list: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String, crate::sys::FastBuildHasher> = std::collections::HashSet::default();
    for (t, n) in [(M1, 2), (M15, 1)] {
        let dir = store::tier_dir(root, t.name);
        for &start in store::list_chunks(&dir).iter().rev().take(n) {
            let Ok(data) = store::read_chunk(&dir, start) else { continue };
            let Ok(mut cr) = store::ChunkReader::open(&data) else { continue };
            while let Ok(Some(e)) = cr.next_entry() {
                if !seen.contains(e.name.as_ref()) {
                    let name = e.name.into_owned();
                    seen.insert(name.clone());
                    list.push(name);
                }
            }
        }
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nan_interval_defaults_to_one_and_tiers_never_pick_raw() {
        let dir = store::TmpDir::new("copy-bugs");
        let c = Copy { dir: dir.0.clone(), info: "interval=NaN\n".into(), state: String::new() };
        assert_eq!(c.interval(), 1);
        let now = 1_800_000_000;
        let m15_dir = store::tier_dir(&dir.0, "15m");
        crate::sys::mkdirp(&m15_dir).unwrap();
        std::fs::write(m15_dir.join(store::chunk_name(now - 900)), b"x").unwrap();
        let tiers = c.tiers(now);
        assert_eq!(store::pick_tier(&tiers, now + 60, 1, now).name, "15m");
        assert_eq!(store::pick_tier(&tiers, now + 60, 60, now).name, "15m");
    }

    #[test]
    fn names_deduplicates_across_chunks_preserving_order() {
        let td = store::TmpDir::new("copy-names-dedup");
        let now = 1_800_000_000i64;
        let b = [crate::proto::Bucket { n: 60, min: 10, avg: 20, max: 30 }];
        let mut scratch = crate::codec::Scratch::new();
        let d0 = M1.chunk_start(now - 86400);
        let d1 = M1.chunk_start(now);
        let p0 = [store::Pulled { name: "cpu", scale: 10, first: 0, b: &b, secs: &[] }, store::Pulled { name: "p.sys", scale: 10, first: 0, b: &b, secs: &[] }];
        let p1 =
            [store::Pulled { name: "p.sys", scale: 10, first: 0, b: &b, secs: &[] }, store::Pulled { name: "g0.pw", scale: 10, first: 0, b: &b, secs: &[] }];
        store::merge_pulled(&mut scratch, &td.0, &M1, d0, &p0).unwrap();
        store::merge_pulled(&mut scratch, &td.0, &M1, d1, &p1).unwrap();
        let w0 = M15.chunk_start(now);
        let p2 =
            [store::Pulled { name: "cpu", scale: 10, first: 0, b: &b, secs: &[] }, store::Pulled { name: "batt.w", scale: 10, first: 0, b: &b, secs: &[] }];
        store::merge_pulled(&mut scratch, &td.0, &M15, w0, &p2).unwrap();
        let c = Copy { dir: td.0.clone(), info: String::new(), state: String::new() };
        assert_eq!(c.names(), vec!["p.sys", "g0.pw", "cpu", "batt.w"]);
    }

    #[test]
    fn names_dedup_preserves_first_seen_order_at_scale() {
        let dir = store::TmpDir::new("copy-names-scale");
        let mut scratch = crate::codec::Scratch::new();
        let day = 1_800_000_000 - (1_800_000_000 % 86400);
        let week = day - (day % (7 * 86400));

        let m1_dir = store::tier_dir(&dir.0, M1.name);
        let m15_dir = store::tier_dir(&dir.0, M15.name);
        crate::sys::mkdirp(&m1_dir).unwrap();
        crate::sys::mkdirp(&m15_dir).unwrap();

        let write_chunk = |tier_dir: &Path, start: i64, interval: u32, names: &[String], scratch: &mut crate::codec::Scratch| {
            let hour =
                store::Hour { start, interval, series: names.iter().map(|n| store::OwnedSeries { name: n.clone(), scale: 10, vals: vec![42] }).collect() };
            std::fs::write(tier_dir.join(store::chunk_name(start)), hour.encode(scratch).unwrap()).unwrap();
        };

        let shared: Vec<String> = (0..5_000).map(|i| format!("s.{i:04}")).collect();
        let mut newest_m1 = vec!["only.new_m1".to_string()];
        newest_m1.extend(shared.iter().cloned());
        let mut older_m1 = shared.clone();
        older_m1.push("only.old_m1".into());
        let mut oldest_m1 = vec!["ignored.third_m1".to_string()];
        oldest_m1.extend(shared.iter().take(10).cloned());
        let mut newest_m15 = shared.clone();
        newest_m15.push("only.m15".into());

        write_chunk(&m1_dir, day - 2 * 86400, 60, &oldest_m1, &mut scratch);
        write_chunk(&m1_dir, day - 86400, 60, &older_m1, &mut scratch);
        write_chunk(&m1_dir, day, 60, &newest_m1, &mut scratch);
        write_chunk(&m15_dir, week, 900, &newest_m15, &mut scratch);

        let c = Copy { dir: dir.0.clone(), info: String::new(), state: String::new() };
        let got = c.names();
        let mut expected = Vec::with_capacity(5_003);
        expected.push("only.new_m1".to_string());
        expected.extend(shared);
        expected.push("only.old_m1".to_string());
        expected.push("only.m15".to_string());
        assert_eq!(got, expected);
    }
}
