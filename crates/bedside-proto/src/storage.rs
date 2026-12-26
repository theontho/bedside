//! The storage settings requests (daemons built with storage, which say
//! `storage_cfg=1` in their info; docs/PROTOCOL.md, "Storage settings"):
//!
//! - `v` (no payload) reads what a planner of `[retention]` and `[budget]`
//!   needs: the data directory, the filesystem it is on, each category's
//!   use, growth, retention and budget, and every file a budget could
//!   delete. The answer `V` is text: `key=value` lines ([`write()`],
//!   [`parse()`]).
//! - `u` sets `[retention]` and `[budget]` keys ([`Settings`]): the daemon
//!   writes them into its own config file (nothing else in it changes) and
//!   reloads, as `l` does; the answer is `O`.
//!
//! Both change or reveal the host's files, so they are served on the local
//! socket or pipe only (`bedside connect --stdio` over ssh counts as local):
//! a TCP client gets `E` "LocalOnly".
//!
//! `V` lines (unknown keys are ignored, later versions may append fields):
//!
//! | key | example | meaning |
//! |-----|---------|---------|
//! | `now` | `1800000000` | the daemon's time |
//! | `data` | `/home/u/.local/state/bedside` | the data directory |
//! | `config` | `/home/u/.config/bedside/config.toml` | the config file `u` writes |
//! | `fs.mount` | `/` | mount point of the filesystem holding the data directory |
//! | `fs.size`, `fs.free` | `1999…`, `1200…` | its size and the bytes free to the daemon's user |
//! | `store.<c>` | `store.raw=9646899,2306867,2592000,52428800,102` | as in the info: bytes, bytes per day, retention seconds, budget bytes (empty: none), files |
//! | `store.total` | `store.total=12416613,2563787,,1073741824,144` | the three together; the budget is `[budget] total` |
//! | `auto` | `auto=raw,1m` | the budgets marked `# auto` in the config file (set by a planner, not by hand) |
//! | `auto.retention` | `auto.retention=raw,1m,15m` | the retentions that are the planner's (no line, or marked `# auto`) |
//! | `auto.total` | `auto.total=1` | `[budget] total` is `"auto"` (or absent): the `store.total` budget is the daemon's recommendation |
//! | `file` | `file=raw,1800000000,1800003600,123456,0` | one file: category, start and end (Unix seconds), bytes, 1 when no budget deletes it (the newest of its kind, or the current one) |
//!
//! ```
//! use bedside_proto::storage::{self, Facts, Settings};
//!
//! let mut f = Facts::default();
//! f.now = 1_800_000_000;
//! f.fs_size = Some(2 << 40);
//! f.categories[0].bytes = 9_646_899;
//! f.categories[0].retention = 30 * 86400;
//! let mut text = String::new();
//! storage::write(&mut text, &f);
//! assert_eq!(storage::parse(text.as_bytes()), f);
//!
//! let mut s = Settings::default();
//! s.total = Some(Some(1 << 30));
//! s.budget[0] = Some(Some(120 << 20));
//! s.auto[0] = true;
//! let mut frame = Vec::new();
//! storage::set_frame(&mut frame, &s);
//! assert_eq!(storage::decode_set(&frame[5..]).unwrap(), s);
//! ```

use crate::codec::Corrupt;
use std::fmt::Write as _;

/// The categories a budget trims, in the order of every array here.
pub const CATEGORIES: [&str; 3] = ["raw", "1m", "15m"];

/// One category's use and settings (a `store.<c>` line), or the total.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Category {
    /// bytes on disk
    pub bytes: u64,
    /// bytes per day at the recent growth (None until known)
    pub per_day: Option<u64>,
    /// retention, seconds (0 for the total)
    pub retention: i64,
    /// the budget in bytes (None: no limit)
    pub budget: Option<u64>,
    /// files
    pub files: u64,
}

/// One file a budget may delete.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct File {
    /// index into [`CATEGORIES`]
    pub category: usize,
    /// the span it covers, Unix seconds `[start, end)`
    pub start: i64,
    /// end of the span
    pub end: i64,
    /// bytes
    pub size: u64,
    /// no budget deletes it (the newest of its kind, or the current one)
    pub keep: bool,
}

/// The `V` answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Facts {
    /// the daemon's time, Unix seconds
    pub now: i64,
    /// the data directory
    pub data_dir: String,
    /// the config file `u` writes
    pub config: String,
    /// mount point of the data directory's filesystem ("" unknown)
    pub mount: String,
    /// that filesystem's size in bytes
    pub fs_size: Option<u64>,
    /// its bytes free to the daemon's user
    pub fs_free: Option<u64>,
    /// raw, 1m, 15m
    pub categories: [Category; 3],
    /// the three together; `budget` is `[budget] total`
    pub total: Category,
    /// which budgets the config file marks `# auto`
    pub auto: [bool; 3],
    /// which retentions are the planner's (no line, or marked `# auto`)
    pub retention_auto: [bool; 3],
    /// `[budget] total` is "auto": `total.budget` is the daemon's
    /// recommendation for this machine
    pub total_auto: bool,
    /// milliseconds between raw samples (`interval_ms`; None from older daemons)
    pub interval_ms: Option<u64>,
    /// the files, oldest first within each category
    pub files: Vec<File>,
}

fn cat_index(name: &str) -> Option<usize> {
    CATEGORIES.iter().position(|c| *c == name)
}

fn opt_u64(v: Option<u64>) -> String {
    v.map(|v| v.to_string()).unwrap_or_default()
}

/// The `store.<c>` value of a category: "bytes,per_day,retention,budget,files"
/// (per_day and budget empty when None, retention empty for the total).
pub fn write_category(out: &mut String, name: &str, c: &Category) {
    let ret = if name == "total" { String::new() } else { c.retention.to_string() };
    let _ = writeln!(out, "store.{name}={},{},{ret},{},{}", c.bytes, opt_u64(c.per_day), opt_u64(c.budget), c.files);
}

/// A `store.<c>` value back into a [`Category`]; None when the bytes do not parse.
pub fn parse_category(v: &str) -> Option<Category> {
    let mut f = v.split(',');
    let bytes = f.next()?.trim().parse().ok()?;
    let mut opt = || f.next().map(str::trim).filter(|s| !s.is_empty()).and_then(|s| s.parse::<u64>().ok());
    let per_day = opt();
    let retention = opt().unwrap_or(0).min(i64::MAX as u64) as i64;
    let budget = opt();
    let files = opt().unwrap_or(0);
    Some(Category { bytes, per_day, retention, budget, files })
}

/// The `V` text of `f`.
pub fn write(out: &mut String, f: &Facts) {
    let _ = writeln!(out, "now={}", f.now);
    // paths hold no newlines on any system bedside runs on; one that does is cut
    fn line(s: &str) -> &str {
        s.split(['\n', '\r']).next().unwrap_or("")
    }
    let _ = writeln!(out, "data={}", line(&f.data_dir));
    let _ = writeln!(out, "config={}", line(&f.config));
    if !f.mount.is_empty() {
        let _ = writeln!(out, "fs.mount={}", line(&f.mount));
    }
    if let Some(s) = f.fs_size {
        let _ = writeln!(out, "fs.size={s}");
    }
    if let Some(s) = f.fs_free {
        let _ = writeln!(out, "fs.free={s}");
    }
    for (i, c) in f.categories.iter().enumerate() {
        write_category(out, CATEGORIES[i], c);
    }
    write_category(out, "total", &f.total);
    let auto: Vec<&str> = (0..3).filter(|&i| f.auto[i]).map(|i| CATEGORIES[i]).collect();
    let _ = writeln!(out, "auto={}", auto.join(","));
    let ret: Vec<&str> = (0..3).filter(|&i| f.retention_auto[i]).map(|i| CATEGORIES[i]).collect();
    let _ = writeln!(out, "auto.retention={}", ret.join(","));
    let _ = writeln!(out, "auto.total={}", u8::from(f.total_auto));
    if let Some(i) = f.interval_ms {
        let _ = writeln!(out, "interval_ms={i}");
    }
    for x in &f.files {
        let Some(name) = CATEGORIES.get(x.category) else { continue };
        let _ = writeln!(out, "file={name},{},{},{},{}", x.start, x.end, x.size, u8::from(x.keep));
    }
}

/// A `V` answer. Lines that do not parse are skipped.
pub fn parse(text: &[u8]) -> Facts {
    let text = String::from_utf8_lossy(text);
    let mut f = Facts::default();
    for l in text.lines() {
        let Some((k, v)) = l.split_once('=') else { continue };
        match k {
            "now" => f.now = v.trim().parse().unwrap_or(0),
            "data" => f.data_dir = v.to_string(),
            "config" => f.config = v.to_string(),
            "fs.mount" => f.mount = v.to_string(),
            "fs.size" => f.fs_size = v.trim().parse().ok(),
            "fs.free" => f.fs_free = v.trim().parse().ok(),
            "store.total" => f.total = parse_category(v).unwrap_or_default(),
            "auto" | "auto.retention" => {
                for n in v.split(',') {
                    if let Some(i) = cat_index(n.trim()) {
                        if k == "auto" {
                            f.auto[i] = true;
                        } else {
                            f.retention_auto[i] = true;
                        }
                    }
                }
            }
            "auto.total" => f.total_auto = v.trim() == "1",
            "interval_ms" => f.interval_ms = v.trim().parse().ok().filter(|&i| i > 0),
            "file" => {
                let mut p = v.split(',');
                let (Some(cat), Some(start), Some(end), Some(size), Some(keep)) = (p.next(), p.next(), p.next(), p.next(), p.next()) else {
                    continue;
                };
                let (Some(category), Ok(start), Ok(end), Ok(size)) = (cat_index(cat), start.parse(), end.parse(), size.parse()) else {
                    continue;
                };
                if !crate::sane_time(start) || !crate::sane_time(end) {
                    continue;
                }
                f.files.push(File { category, start, end, size, keep: keep == "1" });
            }
            _ => {
                if let Some(i) = k.strip_prefix("store.").and_then(cat_index) {
                    f.categories[i] = parse_category(v).unwrap_or_default();
                }
            }
        }
    }
    f
}

/// What a `u` request sets; None leaves a key as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Settings {
    /// `[retention]` raw, 1m, 15m, in seconds
    pub retention: [Option<i64>; 3],
    /// `[budget]` raw, 1m, 15m: Some(None) removes the budget
    pub budget: [Option<Option<u64>>; 3],
    /// `[budget] total`: Some(None) is no limit ("off"); ignored when
    /// `total_auto`
    pub total: Option<Option<u64>>,
    /// set `[budget] total` to "auto": the daemon's recommendation for its
    /// machine, re-evaluated as the disk and the growth change
    pub total_auto: bool,
    /// mark these budgets `# auto` in the config file (a planner chose
    /// them); applies to the budgets set here
    pub auto: [bool; 3],
    /// mark these retentions `# auto` (the planner's: the daemon replans
    /// them); applies to the retentions set here
    pub retention_auto: [bool; 3],
}

/// Longest `u` payload a daemon reads.
pub const MAX_SET: usize = 4096;

/// A `u` frame for `s`: text lines `retention.<c>=<seconds>`,
/// `budget.<c>=<bytes>|off`, `budget.total=<bytes>|off|auto`,
/// `auto=<c>,<c>` and `auto.retention=<c>,<c>`.
pub fn set_frame(b: &mut Vec<u8>, s: &Settings) {
    let mut t = String::new();
    for (name, r) in CATEGORIES.iter().zip(s.retention) {
        if let Some(r) = r {
            let _ = writeln!(t, "retention.{name}={r}");
        }
    }
    let size = |v: Option<u64>| v.map_or_else(|| "off".to_string(), |v| v.to_string());
    for (name, v) in CATEGORIES.iter().zip(s.budget) {
        if let Some(v) = v {
            let _ = writeln!(t, "budget.{name}={}", size(v));
        }
    }
    if s.total_auto {
        let _ = writeln!(t, "budget.total=auto");
    } else if let Some(v) = s.total {
        let _ = writeln!(t, "budget.total={}", size(v));
    }
    for (key, marks) in [("auto", s.auto), ("auto.retention", s.retention_auto)] {
        let names: Vec<&str> = (0..3).filter(|&i| marks[i]).map(|i| CATEGORIES[i]).collect();
        if !names.is_empty() {
            let _ = writeln!(t, "{key}={}", names.join(","));
        }
    }
    let at = crate::begin(b, crate::req::SET_STORAGE);
    b.extend_from_slice(t.as_bytes());
    crate::end(b, at);
}

/// A `u` payload. Err for anything that is not a known key with a valid
/// value (a retention must not be negative; a size at most 2^60 bytes), or a
/// payload over [`MAX_SET`].
pub fn decode_set(payload: &[u8]) -> Result<Settings, Corrupt> {
    if payload.len() > MAX_SET {
        return Err(Corrupt);
    }
    let text = std::str::from_utf8(payload).map_err(|_| Corrupt)?;
    let mut s = Settings::default();
    let size = |v: &str| -> Result<Option<u64>, Corrupt> {
        if v == "off" {
            return Ok(None);
        }
        let n: u64 = v.parse().map_err(|_| Corrupt)?;
        if n > 1 << 60 { Err(Corrupt) } else { Ok(Some(n)) }
    };
    for l in text.lines().filter(|l| !l.trim().is_empty()) {
        let (k, v) = l.split_once('=').ok_or(Corrupt)?;
        let v = v.trim();
        if k == "auto" || k == "auto.retention" {
            for n in v.split(',').filter(|n| !n.is_empty()) {
                let i = cat_index(n).ok_or(Corrupt)?;
                if k == "auto" {
                    s.auto[i] = true;
                } else {
                    s.retention_auto[i] = true;
                }
            }
        } else if k == "budget.total" && v == "auto" {
            s.total_auto = true;
            s.total = None;
        } else if k == "budget.total" {
            s.total_auto = false;
            s.total = Some(size(v)?);
        } else if let Some(c) = k.strip_prefix("budget.") {
            s.budget[cat_index(c).ok_or(Corrupt)?] = Some(size(v)?);
        } else if let Some(c) = k.strip_prefix("retention.") {
            let r: i64 = v.parse().map_err(|_| Corrupt)?;
            if r < 0 || !crate::sane_time(r) {
                return Err(Corrupt);
            }
            s.retention[cat_index(c).ok_or(Corrupt)?] = Some(r);
        } else {
            return Err(Corrupt);
        }
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_round_trip_and_skip_what_they_do_not_know() {
        let mut f = Facts {
            now: 1_800_000_000,
            data_dir: "/d".into(),
            config: "/c.toml".into(),
            mount: "/".into(),
            fs_size: Some(1 << 40),
            fs_free: Some(1 << 39),
            ..Facts::default()
        };
        f.categories[0] = Category { bytes: 10, per_day: Some(3), retention: 2_592_000, budget: Some(1 << 20), files: 2 };
        f.categories[2] = Category { bytes: 5, per_day: None, retention: 315_360_000, budget: None, files: 1 };
        f.total = Category { bytes: 15, per_day: Some(3), retention: 0, budget: Some(1 << 30), files: 3 };
        f.auto = [true, false, true];
        f.retention_auto = [false, true, true];
        f.total_auto = true;
        f.interval_ms = Some(2000);
        f.files = vec![File { category: 0, start: 1, end: 3601, size: 4, keep: false }, File { category: 2, start: 7, end: 9, size: 5, keep: true }];
        let mut t = String::new();
        write(&mut t, &f);
        assert!(
            t.contains("\nstore.raw=10,3,2592000,1048576,2\n")
                && t.contains("\nstore.total=15,3,,1073741824,3\n")
                && t.contains("\nauto=raw,15m\n")
                && t.contains("\nauto.retention=1m,15m\nauto.total=1\ninterval_ms=2000\n"),
            "{t}"
        );
        assert_eq!(parse(t.as_bytes()), f);
        let extra = format!("{t}future=1\nfile=raw,x,1,2,0\nfile=nope,1,2,3,0\nfile=raw,1\nstore.extra=1,2,3,4,5\n");
        assert_eq!(parse(extra.as_bytes()), f);
        assert_eq!(parse(b"").now, 0);
    }

    #[test]
    fn settings_round_trip_and_reject_nonsense() {
        let mut s = Settings { retention: [Some(86400), None, Some(7 * 86400)], ..Settings::default() };
        s.budget = [Some(Some(5 << 20)), Some(None), None];
        s.total = Some(None);
        s.auto = [true, false, false];
        let mut b = Vec::new();
        set_frame(&mut b, &s);
        assert_eq!(b[4], crate::req::SET_STORAGE);
        let text = std::str::from_utf8(&b[5..]).unwrap();
        assert_eq!(text, "retention.raw=86400\nretention.15m=604800\nbudget.raw=5242880\nbudget.1m=off\nbudget.total=off\nauto=raw\n");
        assert_eq!(decode_set(&b[5..]).unwrap(), s);
        assert_eq!(decode_set(b"").unwrap(), Settings::default());
        // 0 is a retention the config file takes
        assert_eq!(decode_set(b"retention.raw=0").unwrap().retention[0], Some(0));
        for bad in
            [&b"retention.raw=-5"[..], b"retention.other=5", b"budget.raw=lots", b"budget.raw=2000000000000000000", b"what=1", b"x", b"auto=wal", b"\xff"]
        {
            assert!(decode_set(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        assert!(decode_set(&vec![b'\n'; MAX_SET + 1]).is_err());
        // "auto" total and retention marks
        let mut a = Settings { total_auto: true, retention: [Some(400 * 86400), None, None], ..Settings::default() };
        a.retention_auto[0] = true;
        let mut b = Vec::new();
        set_frame(&mut b, &a);
        assert_eq!(std::str::from_utf8(&b[5..]).unwrap(), "retention.raw=34560000\nbudget.total=auto\nauto.retention=raw\n");
        assert_eq!(decode_set(&b[5..]).unwrap(), a);
        // last-write-wins for budget.total between auto and explicit/off
        let overridden = decode_set(b"budget.total=auto\nbudget.total=1073741824\n").unwrap();
        assert_eq!((overridden.total_auto, overridden.total), (false, Some(Some(1073741824))));
        let off = decode_set(b"budget.total=auto\nbudget.total=off\n").unwrap();
        assert_eq!((off.total_auto, off.total), (false, Some(None)));
        let back_auto = decode_set(b"budget.total=1073741824\nbudget.total=auto\n").unwrap();
        assert_eq!((back_auto.total_auto, back_auto.total), (true, None));
        assert!(decode_set(b"auto.retention=wal").is_err());
    }
}
