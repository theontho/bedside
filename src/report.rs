//! `bedside summary` and `bedside export`.
//!
//! Data comes from the daemon (local socket, or `--host` name/address), which
//! includes the open hour; without a daemon the local chunk files and the
//! WAL (the open hour) are read directly.
use crate::config::Config;
use crate::energy::{self, Params};
use crate::proto::{self, Conn, RFrame, RSeries, resp};
use crate::series::{Threshold, threshold_for, unit_of, unit_suffix};
use crate::store::{self, ChunkReader, QueryResult};
use crate::tz::{MinuteClock, Zone};
use crate::{elog, json, sys};
use std::fmt::Write as _;
use std::io::{self, Write};

/// Max buckets per series fetched for statistics (percentiles use bucket
/// averages, so they are exact while one bucket holds one sample).
const MAX_BUCKETS: i64 = 50_000;

/// Why there is no history without a daemon in a build without storage.
pub const NO_FILES: &str = "this bedside was built without the storage feature, so it has no files to read without one";

fn bad_args(msg: String) -> io::Error {
    elog!("{msg}");
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

pub struct Source<'a> {
    cfg: &'a Config,
    pub(crate) conn: Option<Conn>,
    #[cfg(feature = "storage")]
    wal: Option<(crate::db::Db, crate::series::Registry)>,
    info: String,
    pub names: Vec<String>,
    pub interval: u32,
    pub label: String,
    /// where the files are read without a daemon: the data directory and
    /// its tiers, or a host's copy in the collector's store
    root: std::path::PathBuf,
    tiers: store::Tiers,
    /// the daemon's address and token ("" without one)
    at: (&'a str, &'a str),
}

/// A daemon's info text without control characters: its values reach the
/// terminal (the host's name, the currency).
fn clean_info(text: &str) -> String {
    text.split('\n').map(|l| crate::procs::no_controls(l.to_string(), ' ')).collect::<Vec<_>>().join("\n")
}

/// Series names as a daemon sent them, without those that hold a control
/// character (no bedside records one, and they reach the terminal).
fn clean_names(mut names: Vec<String>) -> Vec<String> {
    names.retain(|n| !n.contains(char::is_control));
    names
}

/// The address and token for `--host` (a `[hosts]` name, else an address
/// with none), or the local socket.
fn host_of<'a>(cfg: &'a Config, host: Option<&'a str>) -> (&'a str, &'a str) {
    match host {
        Some(h) => cfg.hosts.iter().find(|x| x.name == h).map_or((h, ""), |x| (x.addr.as_str(), x.token.as_str())),
        None => (cfg.socket.as_str(), ""),
    }
}

impl<'a> Source<'a> {
    /// The daemon at `at`, over the new connection `cn`: its info, and no
    /// names yet.
    fn from_daemon(cfg: &'a Config, at: (&'a str, &'a str), mut cn: Conn) -> io::Result<Source<'a>> {
        let mut b = Vec::new();
        proto::empty_frame(&mut b, proto::req::INFO);
        cn.send(&b)?;
        let info = clean_info(&String::from_utf8_lossy(&cn.await_frame(resp::INFO, proto::ms(5000))?));
        let mut s = Source {
            cfg,
            conn: Some(cn),
            #[cfg(feature = "storage")]
            wal: None,
            info,
            names: Vec::new(),
            interval: 1,
            label: String::new(),
            root: cfg.data_dir.clone(),
            tiers: cfg.tiers,
            at,
        };
        s.interval = remote_interval(s.num("interval"));
        s.label = s.get("host").unwrap_or(at.0).to_string();
        Ok(s)
    }

    /// Make `names` the series the daemon has now, its directory (without
    /// a daemon they are those of the newest files already).
    fn list_live(&mut self) -> io::Result<()> {
        let Some(mut cn) = self.conn.take() else { return Ok(()) };
        let mut b = Vec::new();
        proto::empty_frame(&mut b, proto::req::SUBSCRIBE);
        cn.send(&b)?;
        let dir = cn.await_frame(resp::DIRECTORY, proto::ms(5000))?;
        // reconnect without the live subscription
        drop(cn);
        self.conn = Some(crate::auth::open(self.at.0, self.at.1, 5000)?);
        let mut r = crate::codec::Reader::new(&dir);
        let corrupt = |_| io::Error::from(crate::codec::Corrupt);
        r.u32le().map_err(corrupt)?;
        let n = r.u16le().map_err(corrupt)?;
        let mut names = Vec::with_capacity(n as usize);
        for _ in 0..n {
            names.push(proto::read_str16(&mut r).map_err(corrupt)?.to_string());
            r.u32le().map_err(corrupt)?;
        }
        self.names = clean_names(names);
        Ok(())
    }

    /// Make `names` the series recorded in `[start, end)`, those of devices
    /// since removed included. Where nothing was recorded, and from a
    /// daemon that cannot tell, they are those there are now.
    fn list_recorded(&mut self, start: i64, end: i64) -> io::Result<()> {
        let can_tell = proto::info::Info::parse(self.info.as_bytes()).serves_names();
        let names = match &mut self.conn {
            Some(cn) if can_tell => {
                let mut b = Vec::new();
                proto::names_request_frame(&mut b, start, end);
                cn.send(&b)?;
                let p = cn.await_frame(resp::NAMES, proto::ms(60_000))?;
                proto::decode_names(&p).map_err(|_| io::Error::from(crate::codec::Corrupt))?
            }
            Some(_) => Vec::new(),
            None => self.recorded_in_files(start, end),
        };
        let names = clean_names(names);
        if names.is_empty() {
            return self.list_live();
        }
        self.names = names;
        Ok(())
    }

    fn recorded_in_files(&mut self, start: i64, end: i64) -> Vec<String> {
        #[cfg(feature = "storage")]
        if let Some((db, reg)) = &mut self.wal {
            return db.names_in(reg, start, end);
        }
        store::names_in(&self.root, &self.tiers, start, end, sys::now(), std::iter::empty())
    }

    /// The daemon of `open`, and only it: no fallback to files or a copy,
    /// and nothing said when it does not answer (`tail` waiting for one).
    pub fn reconnect(cfg: &'a Config, host: Option<&'a str>) -> Result<Source<'a>, proto::ConnError> {
        let (addr, token) = host_of(cfg, host);
        let cn = crate::auth::open(addr, token, 5000)?;
        let mut s = Self::from_daemon(cfg, (addr, token), cn)?;
        s.list_live()?;
        Ok(s)
    }

    /// The history of `host` (None: this machine), with the series it has
    /// now as `names`.
    pub fn open(cfg: &'a Config, host: Option<&'a str>) -> io::Result<Source<'a>> {
        let mut s = Self::open_unlisted(cfg, host)?;
        s.list_live()?;
        Ok(s)
    }

    /// [`Source::open`], leaving a daemon's `names` to
    /// [`Source::list_recorded`].
    fn open_unlisted(cfg: &'a Config, host: Option<&'a str>) -> io::Result<Source<'a>> {
        let (addr, token) = host_of(cfg, host);
        match crate::auth::open(addr, token, 5000) {
            Ok(cn) => Self::from_daemon(cfg, (addr, token), cn),
            Err(e) => {
                if let proto::ConnError::Auth(m) = &e {
                    elog!("{addr}: auth failed: {}", proto::why(m));
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "AuthFailed"));
                }
                if let Some(h) = host {
                    #[cfg(feature = "collector")]
                    if let Some(s) = Self::open_copy(cfg, h, &e) {
                        return Ok(s);
                    }
                    let _ = h;
                    elog!("cannot connect to {addr}");
                    return Err(e.into());
                }
                let mut info = format!("baseline_watts={}\npsu_efficiency={}\ncurrency={}\n", cfg.baseline_watts, cfg.psu_efficiency, cfg.currency);
                if let Some(p) = cfg.price_per_kwh {
                    let _ = writeln!(info, "price_per_kwh={p}");
                }
                #[cfg(feature = "storage")]
                let wal = crate::db::Db::read_wal(&cfg.data_dir, cfg.tiers);
                #[cfg(feature = "storage")]
                let names = local_names(&cfg.data_dir, wal.as_ref().map(|(_, r)| r));
                // no files to read
                #[cfg(not(feature = "storage"))]
                let names = Vec::new();
                Ok(Source {
                    cfg,
                    conn: None,
                    #[cfg(feature = "storage")]
                    wal,
                    info,
                    names,
                    interval: cfg.interval,
                    label: format!("{} (files, no daemon)", sys::hostname()),
                    root: cfg.data_dir.clone(),
                    tiers: store::held_tiers(&cfg.data_dir, &cfg.tiers, sys::now()),
                    at: ("", ""),
                })
            }
        }
    }

    /// Host `h` did not answer: its copy in the collector's store, when
    /// this machine runs a collector that has one (said on stderr, and in
    /// the label every report prints).
    #[cfg(feature = "collector")]
    fn open_copy(cfg: &'a Config, h: &str, e: &proto::ConnError) -> Option<Source<'a>> {
        if !cfg.collector.on() {
            return None;
        }
        let c = crate::collector::copy::open(&cfg.collector_dir(), h)?;
        let now = sys::now();
        let label = format!("{h} ({})", c.label(now));
        elog!("{h} does not answer ({}); reading the collector's copy (history until {})", proto::conn_why(e), sys::fmt_local(c.until()));
        let mut info = clean_info(&c.info);
        if !info.is_empty() && !info.ends_with('\n') {
            info.push('\n');
        }
        Some(Source {
            cfg,
            conn: None,
            #[cfg(feature = "storage")]
            wal: None,
            names: clean_names(c.names()),
            interval: c.interval(),
            label,
            tiers: c.tiers(now),
            root: c.dir,
            info,
            at: ("", ""),
        })
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.info.lines().find_map(|l| l.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
    }

    pub fn num(&self, key: &str) -> Option<f64> {
        self.get(key)?.parse().ok()
    }

    /// Re-read the daemon's `INFO` lines over the live connection so dynamic
    /// metadata (such as calibrated `power_est` / `power_est.gpu`) stays fresh
    /// during long-running `tail` sessions.
    pub fn refresh_info(&mut self) -> io::Result<()> {
        let Some(cn) = &mut self.conn else { return Ok(()) };
        let mut b = Vec::new();
        proto::empty_frame(&mut b, proto::req::INFO);
        cn.send(&b)?;
        self.info = clean_info(&String::from_utf8_lossy(&cn.await_frame(resp::INFO, proto::ms(5000))?));
        Ok(())
    }

    pub fn params(&self) -> Params {
        Params {
            baseline_watts: self.num("baseline_watts").unwrap_or(30.0),
            psu_efficiency: self.num("psu_efficiency").unwrap_or(0.9),
            model: self.get("power_method") == Some("model"),
            power_est: self.get("power_est").and_then(energy::PowerEst::parse_info),
            power_est_gpu: self.get("power_est.gpu").and_then(energy::PowerEst::parse_gpu_info).unwrap_or(0.0),
        }
    }

    pub fn query(&mut self, names: &[&str], start: i64, end: i64, step: u32) -> io::Result<RFrame> {
        if let Some(cn) = &mut self.conn {
            let mut b = Vec::new();
            proto::query_frame(&mut b, start, end, step, names);
            cn.send(&b)?;
            let (_, payload) = cn.await_any(&[resp::COMPACT], proto::ms(60_000))?;
            let f = proto::decode_history(&payload)?;
            check_answer(&f, names, start, end, step)?;
            return Ok(f);
        }
        self.files_readable()?;
        let tier = store::pick_tier(&self.tiers, start, step, sys::now());
        self.query_local_tier(names, start, end, step, &tier)
    }

    fn query_local_tier(&self, names: &[&str], start: i64, end: i64, step: u32, tier: &store::Tier) -> io::Result<RFrame> {
        // the daemon's limits: a huge --since must not allocate gigabytes
        proto::check_query(start, end, step, names).map_err(io::Error::other)?;
        let mut res = QueryResult::new(names, start, end, step, tier.name);
        store::query_files(&self.root, tier, &mut res);
        // the open hour, from the WAL cached when Source was opened
        #[cfg(feature = "storage")]
        if let Some((db, reg)) = &self.wal {
            db.add_open_to_result(reg, &mut res);
        }
        Ok(RFrame::from_result(&res))
    }

    /// The zone days and times are shown in (`--tz`): for `host`, the
    /// host's (its info's `tz`, else its offset; this machine's without a
    /// daemon or from a daemon that does not say).
    pub fn zone(&self) -> Zone {
        match crate::tz::view() {
            crate::tz::View::Zone(z) => z,
            crate::tz::View::Host if self.conn.is_some() => {
                Zone::of_host(self.get("tz"), self.get("tz_offset").and_then(|o| o.trim().parse().ok())).unwrap_or(Zone::Local)
            }
            crate::tz::View::Host => Zone::Local,
        }
    }

    /// Without a daemon the history is in the files, which a build without
    /// storage cannot read: Err (reported) for any metrics query then.
    fn files_readable(&self) -> io::Result<()> {
        if cfg!(feature = "storage") {
            return Ok(());
        }
        elog!("no daemon at {}, and {}", self.cfg.socket, NO_FILES);
        Err(io::Error::new(io::ErrorKind::InvalidInput, "NoDaemon"))
    }

    /// Seconds per stored slot of the tier that answers a query from
    /// `start` in buckets of `step` (a daemon says which tier that is).
    pub fn slot(&mut self, start: i64, step: u32) -> io::Result<u32> {
        // the tier as of half a minute later, so that the retention passing
        // `start` before the query is made cannot move it to a coarser one
        let start = start.saturating_sub(30);
        if self.conn.is_none() {
            return Ok(store::pick_tier(&self.tiers, start, step, sys::now()).interval.max(1));
        }
        let f = self.query(&["cpu"], start, start.saturating_add(step.max(1) as i64), step)?;
        Ok(match f.tier.as_str() {
            "1m" => 60,
            "15m" => 900,
            _ => self.interval,
        }
        .max(1))
    }

    /// The bucket grid of a report from `start_raw` in buckets of about
    /// `step` seconds: the start aligned down to a bucket, and the step
    /// rounded up to whole slots of the tier that answers. A slot lands
    /// whole in the bucket it starts in, so in finer (or uneven) buckets
    /// its samples would stand for more time than the bucket has, and the
    /// energy and the hours covered would come out short.
    pub fn grid(&mut self, start_raw: i64, step: u32) -> io::Result<(i64, u32)> {
        let mut step = step.max(1);
        loop {
            let start = start_raw - start_raw.rem_euclid(step as i64);
            let up = whole_slots(step, self.slot(start, step)?, self.interval);
            if up == step {
                return Ok((start, step));
            }
            // (only ever up, and a coarser step never picks a finer tier)
            step = up;
        }
    }

    /// `--metrics LIST`: the series it names ([`expand_metrics`]). A name
    /// that is not listed may have history (a device since removed, on a
    /// daemon that lists only those of now); one with no data in the range either is an error, and a
    /// glob that matches nothing is said on stderr.
    fn metrics(&mut self, list: &str, start: i64, end: i64) -> io::Result<Vec<String>> {
        for item in list.split(',').map(str::trim).filter(|n| crate::series::is_glob(n)) {
            if !self.names.iter().any(|n| crate::series::glob_match(item.as_bytes(), n.as_bytes())) {
                elog!("--metrics: no series of {} matches '{item}'", self.label);
            }
        }
        let names = expand_metrics(list, &self.names);
        if names.is_empty() {
            return Err(bad_args(format!("--metrics '{list}' names no series")));
        }
        let unknown: Vec<&str> = names.iter().filter(|n| !self.names.contains(n)).map(String::as_str).collect();
        if !unknown.is_empty() && start < end {
            let mut seen = vec![false; unknown.len()];
            let (from, step) = self.grid(start, pick_step(self.interval, end - start, 1000))?;
            query_time_sliced(self, &unknown, from, end, step, |f| {
                for (seen, s) in seen.iter_mut().zip(&f.series) {
                    *seen |= s.buckets.iter().any(|b| b.n > 0);
                }
                Ok(())
            })?;
            let none: Vec<&str> = unknown.iter().zip(&seen).filter(|(_, s)| !**s).map(|(n, _)| *n).collect();
            if !none.is_empty() {
                return Err(bad_args(format!("--metrics: {} has no series '{}' in that time", self.label, none.join("', '"))));
            }
        }
        Ok(names)
    }

    pub fn is_remote(&self) -> bool {
        self.conn.is_some()
    }
}

/// Series names from the WAL and the newest raw chunks (no daemon running).
fn local_names(root: &std::path::Path, wal_reg: Option<&crate::series::Registry>) -> Vec<String> {
    let dir = store::tier_dir(root, "raw");
    let mut list: Vec<String> = Vec::new();
    for &start in store::list_chunks(&dir).iter().rev().take(3) {
        let Ok(data) = store::read_chunk(&dir, start) else { continue };
        let Ok(mut cr) = ChunkReader::open(&data) else { continue };
        while let Ok(Some(e)) = cr.next_entry() {
            if !crate::series::removed(&e.name) && !list.iter().any(|n| *n == e.name) {
                list.push(e.name.to_string());
            }
        }
    }
    // after those of whole hours: the WAL lacks a series without a value yet
    for s in wal_reg.iter().flat_map(|r| &r.list) {
        if !list.contains(&s.name) {
            list.push(s.name.clone());
        }
    }
    list
}

/// Refuse a daemon's answer to another question than the one asked: the
/// callers index its series and buckets by position, and compute times
/// from its start and step.
fn check_answer(f: &RFrame, names: &[&str], start: i64, end: i64, step: u32) -> io::Result<()> {
    let step = step.max(1);
    let nb = end.saturating_sub(start).max(0) as u64;
    let same = f.start == start
        && f.step == step
        && f.nb as u64 == nb.div_ceil(step as u64)
        && f.series.len() == names.len()
        && f.series.iter().zip(names).all(|(s, n)| s.name == *n);
    if same { Ok(()) } else { Err(io::Error::new(io::ErrorKind::InvalidData, "the daemon's answer is not for the query sent")) }
}

/// `step` rounded up to whole slots of `slot` seconds, themselves of
/// samples `interval` seconds apart.
fn whole_slots(step: u32, slot: u32, interval: u32) -> u32 {
    let (slot, interval) = (slot.max(1) as u64, interval.max(1) as u64);
    // a rollup of samples further apart than its slots
    let unit = if interval > slot {
        let (mut a, mut b) = (interval, slot);
        while b > 0 {
            (a, b) = (b, a % b);
        }
        interval / a * slot
    } else {
        slot
    };
    u32::try_from((step.max(1) as u64).div_ceil(unit) * unit).unwrap_or(step)
}

/// The daemon's sampling interval, clamped to 1 s .. 1 day: 0 divided by
/// zero in `summary`, and a huge value is not an interval.
fn remote_interval(v: Option<f64>) -> u32 {
    v.filter(|v| !v.is_nan()).unwrap_or(1.0).clamp(1.0, 86400.0) as u32
}

pub fn pick_step(interval: u32, span: i64, cap: i64) -> u32 {
    let interval = interval.max(1);
    let per = span.saturating_add(cap - 1).div_euclid(cap);
    // at most a year per bucket (a span of thousands of years is not data)
    let step = per.clamp(interval as i64, (365 * 86400).max(interval as i64)) as u32;
    // round to a whole multiple of the interval (and of a minute past a minute)
    if step > 60 { step.div_ceil(60) * 60 } else { step.div_ceil(interval) * interval }
}

/// Parse `--since` with a date or time of day read in `z` (`--tz`).
pub(crate) fn parse_since_in(arg: Option<&str>, default: &str, z: &Zone) -> io::Result<i64> {
    since_at(arg.unwrap_or(default), sys::now(), z).map_err(bad_args)
}

/// A time as `--since` and `--until` take it: a duration back from `now`,
/// Unix seconds, or a date with or without a time of day, read as civil
/// time in `z`.
pub(crate) fn parse_time_in(s: &str, now: i64, z: &Zone) -> Option<i64> {
    sys::parse_time(s, now).or_else(|| z.parse_local(s))
}

/// What [`parse_time_in`] takes, for error messages.
pub(crate) const TIME_TAKES: &str = "30m, 12h, 7d, 2w, 3mo, 1y or YYYY-MM-DD[ HH:MM]";

/// The end `--until TXT` names (default: now).
pub(crate) fn parse_until_in(arg: Option<&str>, z: &Zone) -> io::Result<i64> {
    let now = sys::now();
    let Some(u) = arg else { return Ok(now) };
    parse_time_in(u, now, z).ok_or_else(|| bad_args(format!("bad --until '{u}' (use {TIME_TAKES})")))
}

/// `--since` and `--until` as a range that is not empty.
fn range_in(since: Option<&str>, default: &str, until: Option<&str>, z: &Zone) -> io::Result<(i64, i64)> {
    let start = parse_since_in(since, default, z)?;
    let end = parse_until_in(until, z)?;
    // the store cannot hold times outside ±2^62 s; refusing them here keeps
    // the bucket arithmetic from overflowing
    if !sys::sane_time(start) || !sys::sane_time(end) {
        return Err(bad_args("--since or --until is out of range".into()));
    }
    if end <= start {
        return Err(bad_args("--until must be later than --since".into()));
    }
    Ok((start, end))
}

/// "2026-12-06 14:05" in `z`.
pub(crate) fn fmt_in(z: &Zone, t: i64) -> String {
    let tm = z.civil(t);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.year, tm.mon, tm.mday, tm.hour, tm.min)
}

/// The start `--since TXT` names at `now`: a time in the past. A time at or
/// after `now` leaves nothing to report (and `summary` used to print its
/// coverage as NaN), so it is refused like a malformed one.
fn since_at(txt: &str, now: i64, z: &Zone) -> Result<i64, String> {
    match parse_time_in(txt, now, z) {
        Some(t) if t < now => Ok(t),
        Some(_) => Err(format!("--since '{txt}' is not in the past: nothing to report")),
        None => Err(format!("bad --since '{txt}' (use {TIME_TAKES})")),
    }
}

/// % of `nb` buckets of `step` s that `covered_s` seconds are, at most 100
/// (the last sample may reach past the end); 0 for no buckets.
fn coverage_pct(covered_s: f64, step: u32, nb: u64) -> f64 {
    let span = step as f64 * nb as f64;
    if span > 0.0 { (100.0 * covered_s / span).min(100.0) } else { 0.0 }
}

fn json_num(out: &mut String, v: Option<f64>) {
    match v {
        Some(x) if x.is_finite() => {
            let _ = write!(out, "{x:.3}");
        }
        _ => out.push_str("null"),
    }
}

fn wanted(name: &str) -> bool {
    !name.starts_with("c.") // per-core: see cpu
}

/// Weighted percentile over `(value, weight)` pairs sorted ascending by
/// `value` with positive weights summing to `total`. Returns the first value
/// whose cumulative weight reaches `p * total`.
fn weighted_percentile<T: Copy>(sorted: &[(T, f64)], total: f64, p: f64) -> T {
    let target = p * total;
    let mut cum = 0.0;
    for &(v, w) in sorted {
        cum += w;
        if cum >= target {
            return v;
        }
    }
    sorted.last().expect("non-empty").0
}

/// Convert an `Agg` with `n > 0` to its wire-compatible rounded `i32` average,
/// skipping float division and rounding on the common single-sample bucket.
#[inline]
fn agg_avg_i32(a: &store::Agg) -> i32 {
    if a.n == 1 && a.min == a.max { proto::clamp32(a.min) } else { proto::clamp32((a.sum / a.n as f64).round() as i64) }
}

/// A series' buckets as the reports read them: from a daemon's answer
/// (`RSeries`) or from a local query (`SeriesResult`), so both take the
/// same code.
trait Buckets {
    /// the scale of the raw values (at least 1)
    fn scale(&self) -> u32;
    fn nb(&self) -> usize;
    /// samples in bucket `i` (0 or less: no data)
    fn n(&self, i: usize) -> i32;
    /// seconds bucket `i`'s samples cover, if the answer says
    fn covered(&self, i: usize) -> Option<f64>;
    /// raw average and maximum of bucket `i` (one with samples)
    fn avg_max(&self, i: usize) -> (i32, i32);

    /// Real value of bucket `i`'s average, if it has data.
    fn avg(&self, i: usize) -> Option<f64> {
        (self.n(i) > 0).then(|| self.avg_max(i).0 as f64 / self.scale() as f64)
    }

    /// Seconds bucket `i` counts for ([`energy::bucket_secs`]).
    fn secs(&self, i: usize, interval: u32, step: u32) -> f64 {
        energy::bucket_secs(self.covered(i), self.n(i) as i64, interval, step)
    }

    /// (index, raw average, raw maximum, seconds) of each bucket with data.
    fn data(&self, interval: u32, step: u32) -> impl Iterator<Item = (usize, i32, i32, f64)> + '_ {
        (0..self.nb()).filter_map(move |i| {
            let n = self.n(i);
            (n > 0).then(|| {
                let (avg, max) = self.avg_max(i);
                (i, avg, max, self.secs(i, interval, step))
            })
        })
    }
}

impl Buckets for RSeries {
    fn scale(&self) -> u32 {
        self.scale.max(1)
    }
    fn nb(&self) -> usize {
        self.buckets.len()
    }
    fn n(&self, i: usize) -> i32 {
        self.buckets.get(i).map_or(0, |b| b.n)
    }
    fn covered(&self, i: usize) -> Option<f64> {
        RSeries::covered(self, i).map(f64::from)
    }
    fn avg_max(&self, i: usize) -> (i32, i32) {
        (self.buckets[i].avg, self.buckets[i].max)
    }
}

impl Buckets for store::SeriesResult {
    fn scale(&self) -> u32 {
        self.scale.max(1)
    }
    fn nb(&self) -> usize {
        self.aggs.len()
    }
    fn n(&self, i: usize) -> i32 {
        self.aggs.get(i).map_or(0, |a| a.n.min(i32::MAX as i64) as i32)
    }
    fn covered(&self, i: usize) -> Option<f64> {
        Some(self.aggs.get(i).map_or(0.0, |a| a.secs as f64))
    }
    fn avg_max(&self, i: usize) -> (i32, i32) {
        let a = &self.aggs[i];
        (agg_avg_i32(a), proto::clamp32(a.max))
    }
}

/// Slices of `nb` buckets from `start`, at most `slice_nb` each, as (first
/// bucket, count). When the step divides `chunk_secs`, slices are whole
/// chunks and the first one ends at a chunk boundary, so each chunk file on
/// disk is read once.
fn slices(start: i64, nb: usize, step64: i64, slice_nb: usize, chunk_secs: i64) -> Vec<(usize, usize)> {
    let aligned = chunk_secs >= step64 && chunk_secs % step64 == 0;
    let mut slice_nb = slice_nb.max(1).min(nb);
    if slice_nb < nb && aligned {
        let chunk_b = (chunk_secs / step64) as usize;
        if slice_nb >= chunk_b {
            slice_nb = (slice_nb / chunk_b) * chunk_b;
        }
    }
    let mut out = Vec::new();
    let mut i0 = 0usize;
    while i0 < nb {
        let mut cnt = slice_nb.min(nb - i0);
        if i0 == 0 && cnt < nb && aligned {
            let rem_s = start.rem_euclid(chunk_secs);
            if rem_s != 0 {
                let to_boundary = ((chunk_secs - rem_s) / step64) as usize;
                let chunk_b = (chunk_secs / step64) as usize;
                if to_boundary > 0 && to_boundary < cnt {
                    cnt = to_boundary + ((cnt - to_boundary) / chunk_b) * chunk_b;
                }
            }
        }
        out.push((i0, cnt));
        i0 += cnt;
    }
    out
}

/// Time-sliced local file query reusing a single L3-resident `QueryResult` and
/// `FileQuerySession` (zero `RFrame`/`Bucket` conversion, zero repeated chunk reads).
fn query_local_sliced(
    src: &Source,
    names: &[&str],
    start: i64,
    end: i64,
    step: u32,
    max_slice_nb: usize,
    mut on_slice: impl FnMut(&QueryResult) -> io::Result<()>,
) -> io::Result<String> {
    // before the early return below: an empty report is not an answer
    src.files_readable()?;
    let tier = store::pick_tier(&src.tiers, start, step, sys::now());
    let tier_name = tier.name.to_string();
    if names.is_empty() || end <= start {
        return Ok(tier_name);
    }
    let step64 = step.max(1) as i64;
    let nb = (end - start + step64 - 1).div_euclid(step64) as usize;
    let mut session = store::FileQuerySession::new(&src.root, tier, names);
    let mut res = QueryResult::new(names, start, start, step, tier.name);
    for (i0, cnt) in slices(start, nb, step64, max_slice_nb, tier.chunk_secs as i64) {
        let s0 = start + i0 as i64 * step64;
        let s1 = (s0 + cnt as i64 * step64).min(end);
        res.reset(s0, s1);
        session.fill(&mut res);
        #[cfg(feature = "storage")]
        if let Some((db, reg)) = &src.wal {
            db.add_open_to_result(reg, &mut res);
        }
        on_slice(&res)?;
    }
    Ok(tier_name)
}

/// Query all `names` together in time slices that fit within
/// `proto::MAX_FRAME`, aligned to chunk boundaries when possible so every
/// chunk file on disk is read once instead of once per series batch.
pub(crate) fn query_time_sliced(
    src: &mut Source,
    names: &[&str],
    start: i64,
    end: i64,
    step: u32,
    mut on_slice: impl FnMut(RFrame) -> io::Result<()>,
) -> io::Result<()> {
    if names.is_empty() || end <= start {
        return Ok(());
    }
    let step64 = step.max(1) as i64;
    let nb = (end - start + step64 - 1).div_euclid(step64) as usize;
    let hdr: u64 = 24 + names.iter().map(|n| 6 + n.len() as u64).sum::<u64>();
    let per_bucket = names.len() as u64 * 16;
    let budget = (proto::MAX_FRAME as u64).saturating_sub(4096);
    // (a bucket of every name a daemon can list fits, unless their names
    // alone fill a frame: then the query says it is too large)
    let slice_nb = (budget.saturating_sub(hdr) / per_bucket).clamp(1, proto::MAX_BUCKETS) as usize;
    let chunk_secs: i64 = if step < 60 {
        3600
    } else if step < 900 {
        86400
    } else {
        7 * 86400
    };
    for (i0, cnt) in slices(start, nb, step64, slice_nb, chunk_secs) {
        let s0 = start + i0 as i64 * step64;
        let s1 = (s0 + cnt as i64 * step64).min(end);
        on_slice(src.query(names, s0, s1, step)?)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- summary

struct Stats {
    name: String,
    unit: &'static str,
    avg: f64,
    p5: f64,
    p50: f64,
    p95: f64,
    max: f64,
    thr: Option<f64>,
    /// % of time above thr, by the buckets' means
    above: Option<f64>,
    /// % of time in buckets whose maximum is above thr: the time above is
    /// at most this
    above_max: Option<f64>,
}

struct SeriesAccum {
    name: String,
    scale: u32,
    thr: Option<f64>,
    sum: f64,
    n: f64,
    mx_raw: i32,
    above: f64,
    above_max: f64,
    vals: Vec<(i32, f64)>,
}

impl SeriesAccum {
    fn new(name: String, thresholds: &[Threshold]) -> Self {
        let thr = threshold_for(&name, thresholds);
        SeriesAccum { name, scale: 0, thr, sum: 0.0, n: 0.0, mx_raw: i32::MIN, above: 0.0, above_max: 0.0, vals: Vec::new() }
    }

    fn feed(&mut self, s: &impl Buckets, interval: u32, step: u32) {
        let s_scale = s.scale();
        for (_, raw_avg, raw_max, w) in s.data(interval, step) {
            if w <= 0.0 {
                continue;
            }
            if self.scale == 0 {
                self.scale = s_scale;
            }
            let (avg_raw, max_raw) = if s_scale == self.scale {
                (raw_avg, raw_max)
            } else {
                (store::rescale(raw_avg as i64, s_scale, self.scale) as i32, store::rescale(raw_max as i64, s_scale, self.scale) as i32)
            };
            let scale = self.scale as f64;
            let v = avg_raw as f64 / scale;
            self.vals.push((avg_raw, w));
            self.sum += v * w;
            self.n += w;
            if max_raw > self.mx_raw {
                self.mx_raw = max_raw;
            }
            if let Some(t) = self.thr {
                if v > t {
                    self.above += w;
                }
                if max_raw as f64 / scale > t {
                    self.above_max += w;
                }
            }
        }
    }

    fn finish(mut self) -> Option<Stats> {
        if self.vals.is_empty() {
            return None;
        }
        let scale = self.scale.max(1) as f64;
        self.vals.sort_unstable_by_key(|&(v, _)| v);
        let p5 = weighted_percentile(&self.vals, self.n, 0.05);
        let p50 = weighted_percentile(&self.vals, self.n, 0.50);
        let p95 = weighted_percentile(&self.vals, self.n, 0.95);
        Some(Stats {
            unit: unit_suffix(unit_of(&self.name)),
            name: self.name,
            avg: self.sum / self.n,
            p5: p5 as f64 / scale,
            p50: p50 as f64 / scale,
            p95: p95 as f64 / scale,
            max: self.mx_raw as f64 / scale,
            thr: self.thr,
            above: self.thr.map(|_| 100.0 * self.above / self.n),
            above_max: self.thr.map(|_| 100.0 * self.above_max / self.n),
        })
    }
}

/// Series of the hour-of-day breakdown.
const HOURLY: [&str; 3] = ["cpu", "load1", "mem.used"];

/// Add a series slice to the sums of each local hour of the day (0..23),
/// weighted by the time they cover: bucket `i` covers `[start + i*step, +step)` and
/// counts for the hour its middle falls in. `hour_of` maps a Unix time to
/// its local hour, so DST changes are followed (the repeated hour of a
/// fall-back night gets both, a skipped spring-forward hour nothing).
fn feed_by_hour(sum: &mut [(f64, f64); 24], s: &impl Buckets, start: i64, step: u32, interval: u32, hour_of: &dyn Fn(i64) -> u32) {
    let scale = s.scale() as f64;
    for (i, avg, _, w) in s.data(interval, step) {
        let mid = start + i as i64 * step as i64 + step as i64 / 2;
        let h = (hour_of(mid) % 24) as usize;
        sum[h].0 += (avg as f64 / scale) * w;
        sum[h].1 += w;
    }
}

/// The means of [`feed_by_hour`]'s sums (None: no data).
fn hour_means(sum: [(f64, f64); 24]) -> [Option<f64>; 24] {
    sum.map(|(v, n)| (n > 0.0).then(|| v / n))
}

/// Cached hour-of-day lookup in a zone (`--tz`): reuses one conversion
/// across each 15-minute UTC block whenever the zone's offset is 15-minute
/// aligned (all modern IANA and POSIX zones), falling back to a direct
/// call otherwise.
struct LocalHourCache(std::cell::Cell<(i64, u32, bool)>, Zone);

impl LocalHourCache {
    #[cfg(test)]
    fn new() -> Self {
        Self::new_in(Zone::Local)
    }
    fn new_in(z: Zone) -> Self {
        Self(std::cell::Cell::new((i64::MIN, 0, false)), z)
    }
    fn hour(&self, t: i64) -> u32 {
        let q = t.div_euclid(900);
        let (prev_q, prev_h, ok) = self.0.get();
        if ok && q == prev_q {
            return prev_h;
        }
        let tm = self.1.civil(t);
        let off = (t - q * 900) as u32;
        let aligned = (tm.min % 15) * 60 + tm.sec == off;
        self.0.set((q, tm.hour, aligned));
        tm.hour
    }
}

/// The local hour of a Unix time (on the machine running bedside).
#[cfg(test)]
fn local_hour(t: i64) -> u32 {
    sys::local_tm(t).hour
}

#[derive(Default)]
struct EnergyStats {
    kwh: f64,
    covered_s: f64,
    avg_w: f64,
    idle_w: Option<f64>,
    method: Option<energy::Method>,
}

/// Wall energy over a query's buckets, as `WallPlan` estimates it.
#[derive(Default)]
struct EnergyAcc {
    es: EnergyStats,
    joules: f64,
    ws: Vec<(f64, f64)>,
}

impl EnergyAcc {
    /// Add buckets `0..nb` of `series`; `inputs` are the plan's series (the
    /// time a bucket covers: that of its most-covered input).
    fn feed<S: Buckets>(&mut self, plan: &energy::WallPlan, series: &[S], inputs: &[usize], nb: usize, interval: u32, step: u32) {
        for i in 0..nb {
            let Some(wl) = plan.eval(|idx| series[idx].avg(i)) else { continue };
            let covered = inputs.iter().map(|&idx| series[idx].secs(i, interval, step)).fold(0.0, f64::max);
            if covered <= 0.0 {
                continue;
            }
            self.es.method = Some(match self.es.method {
                Some(energy::Method::BatteryModel) if wl.method == energy::Method::System => energy::Method::BatteryModel,
                _ => wl.method,
            });
            self.joules += wl.w * covered;
            self.es.covered_s += covered;
            self.ws.push((wl.w, covered));
        }
    }

    fn finish(mut self) -> EnergyStats {
        let mut es = self.es;
        es.kwh = self.joules / 3.6e6;
        if es.covered_s > 0.0 {
            es.avg_w = self.joules / es.covered_s;
        }
        if !self.ws.is_empty() {
            self.ws.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            es.idle_w = Some(weighted_percentile(&self.ws, es.covered_s, 0.05));
        }
        es
    }
}

/// What `summary` adds up while the slices of its query arrive.
struct SummaryAcc<'a> {
    accs: Vec<SeriesAccum>,
    cpu_idx: Option<usize>,
    /// seconds `cpu` has samples for
    cpu_s: f64,
    nb_total: u64,
    hourly_idxs: [Option<usize>; 3],
    hour_sums: [[(f64, f64); 24]; 3],
    wall_plan: Option<energy::WallPlan>,
    energy_idxs: Vec<usize>,
    energy: EnergyAcc,
    interval: u32,
    step: u32,
    hour_of: &'a dyn Fn(i64) -> u32,
}

impl SummaryAcc<'_> {
    /// One slice: `series` in query order, `nb` buckets of `f_step` from `f_start`.
    fn feed<S: Buckets>(&mut self, series: &[S], f_start: i64, f_step: u32, nb: usize) {
        self.nb_total += nb as u64;
        for (acc, s) in self.accs.iter_mut().zip(series) {
            acc.feed(s, self.interval, f_step);
        }
        if let Some(ci) = self.cpu_idx {
            let s = &series[ci];
            self.cpu_s += (0..s.nb()).map(|i| s.secs(i, self.interval, f_step)).sum::<f64>();
        }
        if f_step > 0 && f_step <= 3600 {
            for (k, idx) in self.hourly_idxs.iter().enumerate() {
                if let Some(si) = idx {
                    feed_by_hour(&mut self.hour_sums[k], &series[*si], f_start, f_step, self.interval, self.hour_of);
                }
            }
        }
        if let Some(plan) = &self.wall_plan {
            self.energy.feed(plan, series, &self.energy_idxs, nb, self.interval, self.step);
        }
    }
}

/// What `bedside summary` reports, before it is formatted.
struct Summary {
    label: String,
    /// the range: `start` is aligned down to a bucket boundary
    start: i64,
    end: i64,
    step: u32,
    /// a bucket is one sample, not a mean of several
    fine: bool,
    tier: String,
    /// % of the range's `cpu` samples recorded (0 without `cpu`)
    coverage: f64,
    stats: Vec<Stats>,
    energy: EnergyStats,
    /// mean by local hour of day of the HOURLY series the host has
    hours: Vec<(&'static str, [Option<f64>; 24])>,
    price: Option<f64>,
    currency: String,
    /// the zone its times and hours of day are in (`--tz`)
    tz: Zone,
}

pub fn summary(cfg: &Config, host: Option<&str>, since: Option<&str>, until: Option<&str>, metrics: Option<&str>, as_json: bool) -> io::Result<()> {
    let mut src = Source::open_unlisted(cfg, host)?;
    let (start, end) = range_in(since, "7d", until, &src.zone())?;
    src.list_recorded(start, end)?;
    let names = metrics.map(|m| src.metrics(m, start, end)).transpose()?;
    let s = compute_summary(&mut src, &cfg.thresholds, names, start, end)?;
    write_out(&if as_json { summary_json(&s, &cfg.thresholds) } else { summary_text(&s) })
}

/// Statistics of the series `names` (None: all but the per-core ones) from
/// `start_raw` to `end`.
fn compute_summary(src: &mut Source, thresholds: &[Threshold], names: Option<Vec<String>>, start_raw: i64, end: i64) -> io::Result<Summary> {
    let (start, step) = src.grid(start_raw, pick_step(src.interval, end - start_raw, MAX_BUCKETS))?;
    let wanted_names: Vec<String> = names.unwrap_or_else(|| src.names.iter().filter(|n| wanted(n)).cloned().collect());
    let energy_inputs = energy::inputs(&src.names);
    let mut query_names: Vec<&str> = wanted_names.iter().map(String::as_str).collect();
    // what the coverage and the energy are read from, also when not shown
    let cpu = src.names.iter().find(|n| *n == "cpu").cloned();
    for inp in cpu.iter().chain(&energy_inputs) {
        if !query_names.contains(&inp.as_str()) {
            query_names.push(inp.as_str());
        }
    }
    let interval = src.interval;
    let hour_cache = LocalHourCache::new_in(src.zone());
    let hour_of = |t: i64| hour_cache.hour(t);
    let params = src.params();
    let all_names = src.names.clone();

    let est_nb = (end.saturating_sub(start).max(0) as u64).div_ceil(step as u64).min(MAX_BUCKETS as u64) as usize;
    let accs: Vec<SeriesAccum> = wanted_names
        .iter()
        .map(|n| {
            let mut a = SeriesAccum::new(n.clone(), thresholds);
            a.vals.reserve(est_nb);
            a
        })
        .collect();
    let energy_idxs: Vec<usize> = energy_inputs.iter().filter_map(|e| query_names.iter().position(|&n| n == e)).collect();
    let wall_plan = (!energy_idxs.is_empty()).then(|| energy::WallPlan::new(&all_names, |nm| query_names.iter().position(|&q| q == nm), params));
    let mut acc = SummaryAcc {
        accs,
        cpu_idx: query_names.iter().position(|n| *n == "cpu"),
        cpu_s: 0.0,
        nb_total: 0,
        hourly_idxs: std::array::from_fn(|k| wanted_names.iter().position(|n| n == HOURLY[k])),
        hour_sums: [[(0.0, 0.0); 24]; 3],
        energy: EnergyAcc { ws: Vec::with_capacity(if wall_plan.is_some() { est_nb } else { 0 }), ..EnergyAcc::default() },
        wall_plan,
        energy_idxs,
        interval,
        step,
        hour_of: &hour_of,
    };

    let mut tier = String::new();
    if !src.is_remote() {
        // Keep the reusable QueryResult L3-resident (~4-10 MB) and skip RFrame/Bucket conversion.
        let max_slice = (327_680 / query_names.len().max(1)).clamp(256, 4096);
        tier = query_local_sliced(src, &query_names, start, end, step, max_slice, |res| {
            acc.feed(&res.series, res.start, res.step, res.nb);
            Ok(())
        })?;
    } else {
        query_time_sliced(src, &query_names, start, end, step, |f| {
            acc.feed(&f.series, f.start, f.step, f.nb as usize);
            tier = f.tier;
            Ok(())
        })?;
    }

    let stats: Vec<Stats> = std::mem::take(&mut acc.accs).into_iter().filter_map(SeriesAccum::finish).collect();
    let coverage = if acc.cpu_idx.is_some() { coverage_pct(acc.cpu_s, step, acc.nb_total) } else { 0.0 };
    let mut hours = Vec::new();
    // (buckets over an hour cannot be split by hour)
    if step <= 3600 {
        for (k, idx) in acc.hourly_idxs.iter().enumerate() {
            if idx.is_some() {
                hours.push((HOURLY[k], hour_means(acc.hour_sums[k])));
            }
        }
    }
    let es = std::mem::take(&mut acc.energy).finish();
    Ok(Summary {
        label: src.label.clone(),
        start,
        end,
        step,
        fine: step <= interval,
        tier,
        coverage,
        stats,
        energy: es,
        hours,
        price: src.num("price_per_kwh"),
        currency: src.get("currency").unwrap_or("$").to_string(),
        tz: src.zone(),
    })
}

/// `summary --json`: `thresholds` are the [thresholds] entries in effect.
fn summary_json(s: &Summary, thresholds: &[Threshold]) -> String {
    let Summary { label, start, end, step, fine: _, tier, coverage, stats, energy: es, hours, price, currency: cur, tz } = s;
    let price = *price;
    let mut o = String::new();
    let _ = write!(
        o,
        "{{\"host\":{},\"start\":{start},\"end\":{end},\"start_iso\":{},\"end_iso\":{},\"tz\":{},\"step\":{step},\"tier\":{},\"coverage_pct\":",
        json::quote(label),
        json::quote(&tz.iso(*start)),
        json::quote(&tz.iso(*end)),
        json::quote(&tz.label()),
        json::quote(tier)
    );
    json_num(&mut o, Some(*coverage));
    o.push_str(",\"series\":[");
    for (i, s) in stats.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        let _ = write!(o, "{{\"name\":{},\"unit\":{}", json::quote(&s.name), json::quote(s.unit));
        for (k, v) in [("avg", s.avg), ("p5", s.p5), ("p50", s.p50), ("p95", s.p95), ("max", s.max)] {
            let _ = write!(o, ",\"{k}\":");
            json_num(&mut o, Some(v));
        }
        o.push_str(",\"threshold\":");
        json_num(&mut o, s.thr);
        o.push_str(",\"above_pct\":");
        json_num(&mut o, s.above);
        o.push_str(",\"above_max_pct\":");
        json_num(&mut o, s.above_max);
        o.push('}');
    }
    o.push_str("],\"energy\":{\"kwh\":");
    json_num(&mut o, Some(es.kwh));
    o.push_str(",\"avg_w\":");
    json_num(&mut o, Some(es.avg_w));
    o.push_str(",\"covered_s\":");
    json_num(&mut o, Some(es.covered_s));
    o.push_str(",\"cost\":");
    json_num(&mut o, price.map(|p| es.kwh * p));
    let _ = write!(o, ",\"currency\":{},\"idle_w\":", json::quote(cur));
    json_num(&mut o, es.idle_w);
    o.push_str(",\"idle_kwh_year\":");
    json_num(&mut o, es.idle_w.map(|w| w * 8.766));
    o.push_str(",\"idle_cost_year\":");
    json_num(&mut o, es.idle_w.zip(price).map(|(w, p)| w * 8.766 * p));
    let _ = write!(o, ",\"method\":{}}}", json::quote(es.method.map_or("none", |m| m.tag())));
    // local hour of day -> mean, 24 entries each (null = no data)
    o.push_str(",\"by_hour\":{");
    for (k, (name, hs)) in hours.iter().enumerate() {
        if k > 0 {
            o.push(',');
        }
        let _ = write!(o, "{}:[", json::quote(name));
        for (h, v) in hs.iter().enumerate() {
            if h > 0 {
                o.push(',');
            }
            json_num(&mut o, *v);
        }
        o.push(']');
    }
    // the [thresholds] entries in effect (before the built-in defaults)
    o.push_str("},\"thresholds\":[");
    for (k, t) in thresholds.iter().enumerate() {
        if k > 0 {
            o.push(',');
        }
        let _ = write!(o, "{{\"pattern\":{},\"limit\":", json::quote(&t.pattern));
        json_num(&mut o, t.limit);
        o.push('}');
    }
    o.push_str("]}\n");
    o
}

/// `summary` as text.
fn summary_text(s: &Summary) -> String {
    let Summary { label, start, end, step, fine, tier, coverage, stats, energy: es, hours, price, currency: cur, tz } = s;
    let price = *price;
    let mut o = String::new();
    let zone = if matches!(tz, Zone::Local) { String::new() } else { format!(" ({})", tz.label()) };
    let _ = writeln!(o, "{}  ·  {} → {}{zone}  ·  coverage {coverage:.1}%  ·  {tier} tier, {step}s buckets\n", label, fmt_in(tz, *start), fmt_in(tz, *end));
    let _ = writeln!(o, "{:<18} {:>6} {:>9} {:>9} {:>9} {:>9} {:>9}  time above", "series", "unit", "avg", "p5", "p50", "p95", "max");
    for s in stats {
        let above = match (s.above, s.thr) {
            (Some(p), Some(t)) => match s.above_max {
                // its peaks were averaged away: how much it can be at most
                Some(m) if format!("{m:.1}") != format!("{p:.1}") => format!("{p:>5.1}% >{t}  (at most {m:.1}%)"),
                _ => format!("{p:>5.1}% >{t}"),
            },
            _ => String::new(),
        };
        let _ = writeln!(o, "{:<18} {:>6} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>9.1}  {above}", s.name, s.unit, s.avg, s.p5, s.p50, s.p95, s.max);
    }
    if !fine {
        let _ = writeln!(o, "(p5, p50, p95 and time above are of {step}-second means)");
    }
    o.push('\n');
    match es.method {
        Some(m) => {
            let approx = if m.is_model() { "≈" } else { "" };
            let avg_s = if es.avg_w < 10.0 && m.is_model() { format!("{:.1}", es.avg_w) } else { format!("{:.0}", es.avg_w) };
            let _ = writeln!(o, "energy   {approx}{:.2} kWh over {:.1} h  ·  avg {approx}{avg_s} W  ·  {}", es.kwh, es.covered_s / 3600.0, m.text());
            if let Some(p) = price {
                let _ = writeln!(o, "cost     {approx}{cur}{:.2} at {cur}{p}/kWh", es.kwh * p);
            }
            if let Some(w) = es.idle_w {
                let _ = write!(o, "idle     floor (p5) {w:.0} W  ·  {:.0} kWh/year", w * 8.766);
                if let Some(p) = price {
                    let _ = write!(o, "  ·  {cur}{:.0}/year", w * 8.766 * p);
                }
                o.push('\n');
            }
        }
        None => o.push_str("energy   no power series recorded\n"),
    }
    hour_table(&mut o, hours, &if matches!(tz, Zone::Local) { "local".to_string() } else { tz.label() });
    o
}

/// `--metrics a,b,g0.*`: names as given, globs expanded in the host's
/// series order; each series once.
fn expand_metrics(list: &str, names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if crate::series::is_glob(item) {
            for n in names.iter().filter(|n| crate::series::glob_match(item.as_bytes(), n.as_bytes())) {
                if !out.contains(n) {
                    out.push(n.clone());
                }
            }
        } else if !out.iter().any(|o| o == item) {
            out.push(item.to_string());
        }
    }
    out
}

/// "by hour of day (local), averages:" (or the zone's name, `--tz`) and a
/// row per hour with data.
fn hour_table(o: &mut String, hours: &[(&str, [Option<f64>; 24])], zone: &str) {
    if hours.is_empty() {
        return;
    }
    let _ = write!(o, "\nby hour of day ({zone}), averages:\nhour");
    for (name, _) in hours {
        let label = if *name == "mem.used" { "mem.used G" } else { name };
        let _ = write!(o, " {label:>10}");
    }
    o.push('\n');
    for h in 0..24 {
        if hours.iter().all(|(_, hs)| hs[h].is_none()) {
            continue;
        }
        let _ = write!(o, "{h:02}  ");
        for (name, hs) in hours {
            match hs[h] {
                Some(v) if *name == "mem.used" => {
                    let _ = write!(o, " {:>10.1}", v / 1024.0);
                }
                Some(v) if *name == "load1" => {
                    let _ = write!(o, " {:>10.2}", v);
                }
                Some(v) => {
                    let _ = write!(o, " {:>10.1}", v);
                }
                None => {
                    let _ = write!(o, " {:>10}", "-");
                }
            }
        }
        o.push('\n');
    }
}

pub(crate) fn write_out(s: &str) -> io::Result<()> {
    let mut so = io::stdout().lock();
    match so.write_all(s.as_bytes()).and_then(|_| so.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

// ---------------------------------------------------------------- export

const DIGITS2: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

#[inline]
fn push_u64(out: &mut Vec<u8>, mut v: u64) {
    if v < 100 {
        if v < 10 {
            out.push(b'0' + v as u8);
        } else {
            let d = (v as usize) * 2;
            out.extend_from_slice(&DIGITS2[d..d + 2]);
        }
        return;
    }
    if v < 10_000 {
        let hi = (v / 100) as usize;
        let lo = (v % 100) as usize;
        if hi < 10 {
            out.push(b'0' + hi as u8);
        } else {
            out.extend_from_slice(&DIGITS2[hi * 2..hi * 2 + 2]);
        }
        out.extend_from_slice(&DIGITS2[lo * 2..lo * 2 + 2]);
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = 20;
    while v >= 100 {
        let d = ((v % 100) as usize) * 2;
        v /= 100;
        i -= 2;
        buf[i] = DIGITS2[d];
        buf[i + 1] = DIGITS2[d + 1];
    }
    if v < 10 {
        i -= 1;
        buf[i] = b'0' + v as u8;
    } else {
        let d = (v as usize) * 2;
        i -= 2;
        buf[i] = DIGITS2[d];
        buf[i + 1] = DIGITS2[d + 1];
    }
    out.extend_from_slice(&buf[i..]);
}

#[inline]
fn push_i64(out: &mut Vec<u8>, v: i64) {
    if v < 0 {
        out.push(b'-');
        push_u64(out, v.unsigned_abs());
    } else {
        push_u64(out, v as u64);
    }
}

/// Format `(v as f64) / (scale as f64)` byte-identically to Rust's `f64`
/// `Display`, without invoking `std::fmt` for the standard power-of-10 scales.
#[inline]
fn push_scaled(out: &mut Vec<u8>, v: i32, scale: u32) {
    match scale {
        1 => push_i64(out, v as i64),
        10 => {
            if v == 0 {
                out.push(b'0');
                return;
            }
            if v < 0 {
                out.push(b'-');
            }
            let a = v.unsigned_abs() as u64;
            let int = a / 10;
            let frac = a % 10;
            push_u64(out, int);
            if frac != 0 {
                out.push(b'.');
                out.push(b'0' + frac as u8);
            }
        }
        100 | 1000 => {
            if v == 0 {
                out.push(b'0');
                return;
            }
            if v < 0 {
                out.push(b'-');
            }
            let a = v.unsigned_abs() as u64;
            let s = scale as u64;
            let int = a / s;
            let mut frac = a % s;
            push_u64(out, int);
            if frac == 0 {
                return;
            }
            out.push(b'.');
            let mut width = if scale == 100 { 2usize } else { 3usize };
            while frac.is_multiple_of(10) {
                frac /= 10;
                width -= 1;
            }
            let mut fb = [b'0'; 3];
            let mut f = frac;
            for k in (0..width).rev() {
                fb[k] = b'0' + (f % 10) as u8;
                f /= 10;
            }
            out.extend_from_slice(&fb[..width]);
        }
        _ => {
            let _ = write!(out, "{}", v as f64 / scale.max(1) as f64);
        }
    }
}

#[inline]
fn push_2d(out: &mut Vec<u8>, v: u32) {
    out.push(b'0' + ((v / 10) % 10) as u8);
    out.push(b'0' + (v % 10) as u8);
}

#[inline]
fn push_4d(out: &mut Vec<u8>, v: i32) {
    if !(0..=9999).contains(&v) {
        let _ = write!(out, "{v:04}");
        return;
    }
    let u = v as u32;
    out.push(b'0' + (u / 1000) as u8);
    out.push(b'0' + ((u / 100) % 10) as u8);
    out.push(b'0' + ((u / 10) % 10) as u8);
    out.push(b'0' + (u % 10) as u8);
}

/// Copy a slice's bucket averages into `slab` (series-major, `snb` per
/// series; `proto::NONE` without data) and their scales into `scales`;
/// `has_row[i]` is set when one of the first `n_export` series has data.
fn fill_slab<S: Buckets>(series: &[S], snb: usize, n_export: usize, slab: &mut Vec<i32>, scales: &mut [u32], has_row: &mut Vec<u8>) {
    slab.resize(series.len() * snb, proto::NONE);
    has_row.clear();
    has_row.resize(snb, 0);
    for (si, s) in series.iter().enumerate() {
        scales[si] = s.scale();
        let dst = &mut slab[si * snb..(si + 1) * snb];
        for (i, d) in dst.iter_mut().enumerate().take(s.nb()) {
            if s.n(i) > 0 {
                *d = s.avg_max(i).0;
                if si < n_export {
                    has_row[i] = 1;
                }
            } else {
                *d = proto::NONE;
            }
        }
    }
}

/// How `bedside export` writes its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    /// one document: the range, the series and the rows
    Json,
    /// one JSON object a line, as `Json`'s rows
    Ndjson,
    /// the newest value of each series, for node_exporter's textfile
    /// collector
    Prom,
}

/// The options of `bedside export`.
#[derive(Clone, Copy, Debug)]
pub struct ExportArgs<'a> {
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub step: Option<&'a str>,
    pub metrics: Option<&'a str>,
    pub wall: bool,
    pub format: Format,
}

pub fn export(cfg: &Config, host: Option<&str>, a: ExportArgs) -> io::Result<()> {
    if a.format == Format::Prom && (a.since.is_some() || a.until.is_some() || a.step.is_some()) {
        return Err(bad_args("--prom writes the newest values: --since, --until and --step do not apply".into()));
    }
    let mut src = Source::open_unlisted(cfg, host)?;
    if a.format == Format::Prom {
        src.list_live()?;
        let text = prometheus(&mut src, a.metrics, a.wall, sys::now())?;
        return write_out(&text);
    }
    let (start_raw, end) = range_in(a.since, "1d", a.until, &src.zone())?;
    src.list_recorded(start_raw, end)?;
    let names = match a.metrics {
        Some(m) => src.metrics(m, start_raw, end)?,
        None => src.names.iter().filter(|n| wanted(n)).cloned().collect(),
    };
    let (start, step) = export_grid(&mut src, start_raw, end, a.step)?;
    let plan = export_plan(&src.names, names, start, end, step, a.wall)?;
    let params = src.params();
    let mut so = io::stdout().lock();
    let r = export_rows(&mut src, &plan, a.format, params, &mut |b| so.write_all(b)).and_then(|_| so.flush());
    match r {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

/// Rows `export` writes at most: what one query may hold.
const MAX_ROWS: i64 = proto::MAX_BUCKETS as i64;

/// The first bucket and the step of an export: the finest the range allows
/// without `--step`; a `--step` as given, or what is stored when that is
/// coarser (said on stderr), and refused when it makes too many rows.
fn export_grid(src: &mut Source, start_raw: i64, end: i64, step_arg: Option<&str>) -> io::Result<(i64, u32)> {
    let span = end - start_raw;
    let Some(arg) = step_arg else {
        return src.grid(start_raw, pick_step(src.interval, span, MAX_ROWS - 1));
    };
    let asked = parse_step(arg).map_err(bad_args)?;
    // an answer to buckets finer than the slots has the same rows
    let step = asked.max(src.interval).max(src.slot(start_raw - start_raw.rem_euclid(asked as i64), asked)?);
    check_rows(arg, step, src.interval, span).map_err(bad_args)?;
    if step > asked {
        elog!("--step {arg}: the history from {} on has one value every {step} s, so the rows are that far apart", fmt_in(&src.zone(), start_raw));
    }
    Ok((start_raw - start_raw.rem_euclid(step as i64), step))
}

/// `--step`: a duration of a second or more.
fn parse_step(s: &str) -> Result<u32, String> {
    let v = sys::parse_duration(s).and_then(|v| u32::try_from(v).ok()).filter(|&v| v > 0);
    v.ok_or_else(|| format!("bad --step '{s}' (use a duration such as 10s, 1m or 1h)"))
}

/// Refuse a step that makes more than [`MAX_ROWS`] rows of `span` seconds,
/// naming the smallest one that does not.
fn check_rows(arg: &str, step: u32, interval: u32, span: i64) -> Result<(), String> {
    // (aligning the start down to a bucket adds up to one row)
    let rows = |step: i64| span / step + 2;
    if rows(step as i64) <= MAX_ROWS {
        return Ok(());
    }
    let least = (span as u64 / (MAX_ROWS as u64 - 1) + 1).next_multiple_of(interval.max(1) as u64);
    Err(format!("--step {arg} makes {} rows of that range, more than the {MAX_ROWS} one export writes: use --step {least}s or more", rows(step as i64) - 1))
}

/// What `bedside export` writes: the bucket grid and the columns.
#[derive(Debug, PartialEq)]
struct ExportPlan {
    /// the first bucket (aligned down to `step`), and the end of the range
    start: i64,
    end: i64,
    step: u32,
    /// the exported columns
    names: Vec<String>,
    /// `names`, then the series only the wall estimate reads (`--wall`)
    query_names: Vec<String>,
    /// a `wall_w` column: `--wall` and the host has power inputs
    has_wall: bool,
}

/// The export of `names` over `[start, end)` in buckets of `step` from a
/// host with series `all_names`.
fn export_plan(all_names: &[String], names: Vec<String>, start: i64, end: i64, step: u32, with_wall: bool) -> io::Result<ExportPlan> {
    // before the columns are allocated (daemon or not)
    proto::check_query::<&str>(start, end, step, &[]).map_err(io::Error::other)?;
    let energy_inputs = if with_wall { energy::inputs(all_names) } else { Vec::new() };
    let mut query_names = names.clone();
    for inp in &energy_inputs {
        if !query_names.contains(inp) {
            query_names.push(inp.clone());
        }
    }
    Ok(ExportPlan { start, end, step, names, query_names, has_wall: !energy_inputs.is_empty() })
}

/// A CSV field: quoted when it holds a comma, a quote or a line break (a
/// filesystem's label can).
fn csv_field(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")).into() } else { s.into() }
}

/// The rows of `plan` as `format` (not `Prom`), handed to `sink` in pieces
/// of about 64 KiB.
fn export_rows(src: &mut Source, plan: &ExportPlan, format: Format, params: Params, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
    let ExportPlan { start, end, step, ref names, ref query_names, has_wall } = *plan;
    let query_names: Vec<&str> = query_names.iter().map(String::as_str).collect();
    let n_export = names.len();
    let all_names = src.names.clone();
    let wall_plan = has_wall.then(|| energy::WallPlan::new(&all_names, |nm| query_names.iter().position(|&q| q == nm), params));
    let csv = format == Format::Csv;

    let mut out: Vec<u8> = Vec::with_capacity(128 * 1024);
    // ISO 8601 with the offset, in the zone shown (`--tz`)
    let zone = src.zone();
    let mut clock = MinuteClock::new(zone.clone());
    let mut write_iso = |out: &mut Vec<u8>, t: i64| {
        let tm = clock.at(t);
        push_4d(out, tm.year);
        out.push(b'-');
        push_2d(out, tm.mon);
        out.push(b'-');
        push_2d(out, tm.mday);
        out.push(b'T');
        push_2d(out, tm.hour);
        out.push(b':');
        push_2d(out, tm.min);
        out.push(b':');
        push_2d(out, tm.sec);
        // "+05:30" ("Z" never: the offset is always written)
        out.extend_from_slice(clock.offset().as_bytes());
    };

    match format {
        Format::Json => {
            let _ = write!(
                out,
                "{{\"host\":{},\"start\":{start},\"end\":{end},\"step\":{step},\"tz\":{},\"series\":[",
                json::quote(&src.label),
                json::quote(&zone.label())
            );
            for (i, n) in names.iter().enumerate() {
                let sep = if i > 0 { "," } else { "" };
                let _ = write!(out, "{sep}{{\"name\":{},\"unit\":{}}}", json::quote(n), json::quote(unit_suffix(unit_of(n))));
            }
            out.extend_from_slice(b"],\"rows\":[");
        }
        Format::Csv => {
            out.extend_from_slice(b"time,unix");
            for n in names {
                out.push(b',');
                out.extend_from_slice(csv_field(n).as_bytes());
            }
            if has_wall {
                out.extend_from_slice(b",wall_w");
            }
            out.push(b'\n');
        }
        Format::Ndjson | Format::Prom => {}
    }
    // what stands before each value: a comma, and in JSON the key
    let keys: Vec<String> = names.iter().map(|n| if csv { ",".into() } else { format!(",{}:", json::quote(n)) }).collect();
    let none: &[u8] = if csv { b"" } else { b"null" };

    // Compact L3-resident 4-byte i32 slab (n_query x slice_nb) + per-row presence
    // bitmap so the row loop avoids 16-byte Bucket/32-byte Agg cache strides.
    let mut slab: Vec<i32> = Vec::new();
    let mut scales: Vec<u32> = vec![1; query_names.len()];
    let mut has_row: Vec<u8> = Vec::new();
    let mut first = true;

    let mut emit_slab = |out: &mut Vec<u8>, slab: &[i32], scales: &[u32], has_row: &[u8], slice_start: i64, snb: usize| -> io::Result<()> {
        for (i, &present) in has_row.iter().enumerate().take(snb) {
            if present == 0 {
                continue;
            }
            out.reserve(n_export * 12 + 64);
            let t = slice_start + i as i64 * step as i64;
            if csv {
                write_iso(out, t);
                out.push(b',');
            } else {
                if format == Format::Json {
                    out.extend_from_slice(if first { b"\n" } else { b",\n" });
                }
                out.extend_from_slice(b"{\"time\":\"");
                write_iso(out, t);
                out.extend_from_slice(b"\",\"unix\":");
            }
            first = false;
            push_i64(out, t);
            for (si, key) in keys.iter().enumerate() {
                out.extend_from_slice(key.as_bytes());
                let v = slab[si * snb + i];
                if v != proto::NONE {
                    push_scaled(out, v, scales[si]);
                } else {
                    out.extend_from_slice(none);
                }
            }
            if let Some(plan) = &wall_plan {
                out.extend_from_slice(if csv { b"," } else { b",\"wall_w\":" });
                let w = plan.eval(|idx| {
                    let v = slab[idx * snb + i];
                    (v != proto::NONE).then(|| v as f64 / scales[idx] as f64)
                });
                match w {
                    Some(w) => {
                        let _ = write!(out, "{:.1}", w.w);
                    }
                    None => out.extend_from_slice(none),
                }
            }
            if !csv {
                out.push(b'}');
            }
            if format != Format::Json {
                out.push(b'\n');
            }
            if out.len() >= 65536 {
                sink(out)?;
                out.clear();
            }
        }
        Ok(())
    };

    if !src.is_remote() {
        // 1 chunk (3600 buckets = ~10 MB QueryResult + 1.3 MB i32 slab) stays L3-resident.
        let max_slice = (327_680 / query_names.len().max(1)).clamp(256, 3600);
        query_local_sliced(src, &query_names, start, end, step, max_slice, |res| {
            fill_slab(&res.series, res.nb, n_export, &mut slab, &mut scales, &mut has_row);
            emit_slab(&mut out, &slab, &scales, &has_row, res.start, res.nb)
        })?;
    } else {
        query_time_sliced(src, &query_names, start, end, step, |f| {
            let snb = f.nb as usize;
            fill_slab(&f.series, snb, n_export, &mut slab, &mut scales, &mut has_row);
            emit_slab(&mut out, &slab, &scales, &has_row, f.start, snb)
        })?;
    }
    if format == Format::Json {
        out.extend_from_slice(b"\n]}\n");
    }
    if !out.is_empty() {
        sink(&out)?;
    }
    Ok(())
}

/// How far back `--prom` looks for a series' newest value: past the
/// slowest series (30 s and 60 s apart), and short enough that a stopped
/// daemon's last values are not given as current.
const PROM_WINDOW: i64 = 120;

/// The newest value of each series in Prometheus' text format, for
/// node_exporter's textfile collector (which takes no timestamps).
fn prometheus(src: &mut Source, metrics: Option<&str>, with_wall: bool, now: i64) -> io::Result<String> {
    let step = src.interval.max(1);
    let end = now - now.rem_euclid(step as i64) + step as i64;
    let start = end - PROM_WINDOW.max(3 * step as i64).div_euclid(step as i64) * step as i64;
    let names = match metrics {
        Some(m) => src.metrics(m, start, end)?,
        None => src.names.iter().filter(|n| wanted(n)).cloned().collect(),
    };
    let plan = export_plan(&src.names, names, start, end, step, with_wall)?;
    let query_names: Vec<&str> = plan.query_names.iter().map(String::as_str).collect();
    // (bucket, value) of each series' newest sample
    let mut last: Vec<Option<(i64, i32, u32)>> = vec![None; query_names.len()];
    query_time_sliced(src, &query_names, start, end, step, |f| {
        for (l, s) in last.iter_mut().zip(&f.series) {
            if let Some((i, b)) = s.buckets.iter().enumerate().rev().find(|(_, b)| b.n > 0) {
                *l = Some((f.start + i as i64 * f.step as i64, b.avg, s.scale.max(1)));
            }
        }
        Ok(())
    })?;
    let Some(newest) = last[..plan.names.len()].iter().flatten().map(|l| l.0).max() else {
        return Err(bad_args(format!("{}: no samples in the last {} s (is the daemon running? see bedside status)", src.label, end - start)));
    };
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    let host = esc(&src.get("host").map_or_else(sys::hostname, str::to_string));
    let mut o: Vec<u8> = Vec::new();
    o.extend_from_slice(b"# HELP bedside_series The newest value of a series bedside records (docs/PROTOCOL.md lists them).\n# TYPE bedside_series gauge\n");
    for (n, l) in plan.names.iter().zip(&last) {
        let Some((_, v, scale)) = *l else { continue };
        let _ = write!(o, "bedside_series{{host=\"{host}\",series=\"{}\",unit=\"{}\"}} ", esc(n), esc(unit_suffix(unit_of(n))));
        push_scaled(&mut o, v, scale);
        o.push(b'\n');
    }
    if plan.has_wall {
        let wall = energy::WallPlan::new(&src.names, |nm| query_names.iter().position(|&q| q == nm), src.params());
        if let Some(w) = wall.eval(|i| last[i].map(|(_, v, scale)| v as f64 / scale as f64)) {
            let _ = write!(
                o,
                "# HELP bedside_wall_watts Power at the wall, estimated.\n# TYPE bedside_wall_watts gauge\nbedside_wall_watts{{host=\"{host}\"}} {:.1}\n",
                w.w
            );
        }
    }
    let _ = write!(
        o,
        "# HELP bedside_sample_time_seconds When the newest sample was taken (Unix time).\n# TYPE bedside_sample_time_seconds gauge\nbedside_sample_time_seconds{{host=\"{host}\"}} {newest}\n"
    );
    String::from_utf8(o).map_err(io::Error::other)
}

// ---------------------------------------------------------------- ports

/// Err, in words, for a daemon from before there were marks.
fn knows_marks(info: &str) -> io::Result<()> {
    if proto::info::Info::parse(info.as_bytes()).has_cap(proto::info::CAP_MARKS) {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::Unsupported, "the daemon is older than marks: update it, or restart it if it is updated"))
}

/// Err, in words, for a daemon from before there was top-process history.
fn knows_top_procs(info: &str) -> io::Result<()> {
    if proto::info::Info::parse(info.as_bytes()).serves_top_procs() {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::Unsupported, "the daemon does not serve recorded top processes (check [top_procs] or update it)"))
}

/// `bedside mark TEXT`: a note on now, kept by the local daemon (`w`).
pub fn add_mark(cfg: &Config, text: Option<&str>) -> io::Result<()> {
    let text = proto::marks::clean_text(text.unwrap_or(""));
    if text.is_empty() {
        return Err(bad_args("mark: say what to note (bedside mark \"new kernel\")".into()));
    }
    let no_daemon = || {
        elog!("no daemon at {}: it keeps the marks", cfg.socket);
        io::Error::new(io::ErrorKind::InvalidInput, "NoDaemon")
    };
    #[cfg(windows)]
    let mut src = match proto::open_exact(&cfg.socket) {
        Ok(cn) => Source::from_daemon(cfg, (&cfg.socket, ""), cn)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(no_daemon()),
        Err(e) => return Err(io::Error::new(e.kind(), format!("cannot add mark on {}: {e}", cfg.socket))),
    };
    #[cfg(unix)]
    let mut src = Source::open_unlisted(cfg, None)?;
    let cn = src.conn.as_mut().ok_or_else(no_daemon)?;
    knows_marks(&src.info)?;
    let mut b = Vec::new();
    proto::marks::add_frame(&mut b, &text);
    cn.send(&b)?;
    let got = proto::marks::parse(&cn.await_frame(resp::MARKS, proto::ms(5000))?)?;
    write_out(&marks_text(&got.marks, &src.zone()))
}

/// `bedside marks`: the marks of a time range, from the daemon (`m`) or,
/// when none runs here, from its file.
pub fn marks(cfg: &Config, host: Option<&str>, since: Option<&str>, until: Option<&str>, as_json: bool) -> io::Result<()> {
    let mut src = Source::open_unlisted(cfg, host)?;
    let zone = src.zone();
    let (start, mut end) = range_in(since, "7d", until, &zone)?;
    if until.is_none() {
        // one made this second, or by a clock a little ahead
        end = end.saturating_add(60);
    }
    let list = if let Some(cn) = &mut src.conn {
        knows_marks(&src.info)?;
        let mut b = Vec::new();
        proto::marks::request_frame(&mut b, start, end);
        cn.send(&b)?;
        proto::marks::parse(&cn.await_frame(resp::MARKS, proto::ms(5000))?)?.marks
    } else {
        src.files_readable()?;
        match crate::marks::read(&src.root.join(crate::marks::FILE)) {
            Ok((l, _)) => l.into_iter().filter(|m| m.overlaps(start, end)).collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        }
    };
    write_out(&if as_json { marks_json(&src.label, &list) } else { marks_text(&list, &zone) })
}

fn marks_text(list: &[proto::marks::Mark], z: &Zone) -> String {
    let mut o = String::new();
    for m in list {
        let span = m.end.map_or(String::new(), |e| format!("until {} ", fmt_in(z, e)));
        let _ = writeln!(o, "{}", format!("{}  {:<8} {span}{}", fmt_in(z, m.t), m.kind.name(), m.text).trim_end());
    }
    o
}

fn marks_json(host: &str, list: &[proto::marks::Mark]) -> String {
    let mut o = String::from("{\"host\":");
    json::write_str(&mut o, host);
    o.push_str(",\"marks\":[");
    for (i, m) in list.iter().enumerate() {
        let end = m.end.map_or("null".to_string(), |e| e.to_string());
        let _ = write!(o, "{}{{\"t\":{},\"end\":{end},\"kind\":", if i > 0 { "," } else { "" }, m.t);
        json::write_str(&mut o, m.kind.name());
        o.push_str(",\"text\":");
        json::write_str(&mut o, &m.text);
        o.push('}');
    }
    o.push_str("]}\n");
    o
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TopSort {
    Cpu,
    Mem,
    Disk,
    Gpu,
}

impl TopSort {
    fn parse(s: Option<&str>) -> io::Result<Self> {
        match s.unwrap_or("cpu") {
            "cpu" => Ok(Self::Cpu),
            "mem" => Ok(Self::Mem),
            "disk" => Ok(Self::Disk),
            "gpu" => Ok(Self::Gpu),
            other => Err(bad_args(format!("bad --sort '{other}' (use cpu, mem, disk, or gpu)"))),
        }
    }

    fn val(self, p: &proto::top_procs::TopProc) -> f64 {
        match self {
            Self::Cpu => f64::from(p.cpu.unwrap_or(0.0)),
            Self::Mem => p.mem.unwrap_or(0) as f64,
            Self::Disk => p.rd.unwrap_or(0).saturating_add(p.wr.unwrap_or(0)) as f64,
            Self::Gpu => f64::from(p.gpu.unwrap_or(0.0)) * 1e6 + p.gpu_mem.unwrap_or(0) as f64,
        }
    }
}

/// Parse `--at T`: full date/time/duration via [`parse_time_in`], or time of
/// day (`03:00` / `3:00`, resolved to the most recent occurrence at or before `now` in `z`).
pub(crate) fn parse_at_in(s: &str, now: i64, z: &Zone) -> Option<i64> {
    let s = s.trim();
    if let Some(t) = parse_time_in(s, now, z) {
        return Some(t);
    }
    if (4..=5).contains(&s.len()) && s.contains(':') {
        let today = z.civil(now);
        let t = z.parse_local(&format!("{:04}-{:02}-{:02} {s:0>5}", today.year, today.mon, today.mday))?;
        return Some(if t > now {
            let prev = z.civil(z.day_start_add(now, -1));
            z.parse_local(&format!("{:04}-{:02}-{:02} {s:0>5}", prev.year, prev.mon, prev.mday))?
        } else {
            t
        });
    }
    None
}

fn fetch_top_procs<'a>(cfg: &'a Config, host: Option<&'a str>, start: i64, end: i64) -> io::Result<(Source<'a>, Vec<proto::top_procs::TopSnapshot>)> {
    let mut src = Source::open_unlisted(cfg, host)?;
    let snaps = if let Some(cn) = &mut src.conn {
        knows_top_procs(&src.info)?;
        let mut b = Vec::with_capacity(21);
        proto::top_procs::request_frame(&mut b, start, end);
        cn.send(&b)?;
        proto::top_procs::parse(&cn.await_frame(resp::TOP_PROCS, proto::ms(10_000))?)?.snapshots
    } else {
        src.files_readable()?;
        crate::top_procs::query_dir(&src.root.join(crate::top_procs::DIR), start, end)?
    };
    Ok((src, snaps))
}

fn fmt_opt_pct(v: Option<f32>) -> String {
    v.map_or_else(|| "-".to_string(), |x| format!("{x:.1}%"))
}

fn fmt_opt_mib(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "-".to_string(), |b| format!("{}M", b.saturating_add(524_288) >> 20))
}

fn fmt_opt_disk_kib(rd: Option<u64>, wr: Option<u64>) -> String {
    match (rd, wr) {
        (None, None) => "-".to_string(),
        _ => format!("{}K", rd.unwrap_or(0).saturating_add(wr.unwrap_or(0)).saturating_add(512) >> 10),
    }
}

fn fmt_opt_gpu(gpu: Option<f32>, vram: Option<u64>) -> String {
    match (gpu, vram) {
        (None, None) => "-".to_string(),
        (Some(g), None) => format!("{g:.1}%"),
        (None, Some(v)) => fmt_opt_mib(Some(v)),
        (Some(g), Some(v)) => format!("{g:.1}%/{}M", v.saturating_add(524_288) >> 20),
    }
}

fn format_top_at(snap: &proto::top_procs::TopSnapshot, sort: TopSort, limit: usize, z: &Zone) -> String {
    let mut rows = snap.procs.clone();
    rows.sort_by(|a, b| sort.val(b).total_cmp(&sort.val(a)));
    rows.truncate(limit.max(1));

    let mut out = String::new();
    let _ = writeln!(out, "snapshot at {} (nearest recorded sample)\n", fmt_in(z, snap.t));
    let _ = writeln!(out, "{:<8} {:<12} {:<20} {:>7} {:>8} {:>9} {:>12}", "PID", "USER", "NAME", "CPU", "MEM", "DISK/s", "GPU/VRAM");
    for p in &rows {
        let user = if p.user.is_empty() { "-" } else { &p.user };
        let name = if p.name.is_empty() { "-" } else { &p.name };
        let _ = writeln!(
            out,
            "{:<8} {:<12} {:<20} {:>7} {:>8} {:>9} {:>12}",
            p.pid,
            sys::str_prefix(user, 12),
            sys::str_prefix(name, 20),
            fmt_opt_pct(p.cpu),
            fmt_opt_mib(p.mem),
            fmt_opt_disk_kib(p.rd, p.wr),
            fmt_opt_gpu(p.gpu, p.gpu_mem)
        );
    }
    out
}

fn format_top_range(snaps: &[proto::top_procs::TopSnapshot], start: i64, end: i64, sort: TopSort, limit: usize, z: &Zone) -> String {
    struct AggRow {
        user: String,
        name: String,
        seen: usize,
        cpu_sum: f64,
        cpu_n: usize,
        cpu_peak: Option<f32>,
        mem_peak: Option<u64>,
        disk_peak: Option<u64>,
        gpu_peak: Option<f32>,
        vram_peak: Option<u64>,
        peak_score: f64,
        peak_t: i64,
    }
    let mut map: std::collections::HashMap<(String, String), AggRow> = std::collections::HashMap::new();
    for snap in snaps {
        for p in &snap.procs {
            let key = (p.user.clone(), p.name.clone());
            let score = sort.val(p);
            let e = map.entry(key).or_insert_with(|| AggRow {
                user: p.user.clone(),
                name: p.name.clone(),
                seen: 0,
                cpu_sum: 0.0,
                cpu_n: 0,
                cpu_peak: None,
                mem_peak: None,
                disk_peak: None,
                gpu_peak: None,
                vram_peak: None,
                peak_score: -1.0,
                peak_t: snap.t,
            });
            e.seen += 1;
            if let Some(c) = p.cpu {
                e.cpu_sum += f64::from(c);
                e.cpu_n += 1;
                e.cpu_peak = Some(e.cpu_peak.map_or(c, |m| m.max(c)));
            }
            if let Some(m) = p.mem {
                e.mem_peak = Some(e.mem_peak.map_or(m, |cur| cur.max(m)));
            }
            if p.rd.is_some() || p.wr.is_some() {
                let d = p.rd.unwrap_or(0).saturating_add(p.wr.unwrap_or(0));
                e.disk_peak = Some(e.disk_peak.map_or(d, |cur| cur.max(d)));
            }
            if let Some(g) = p.gpu {
                e.gpu_peak = Some(e.gpu_peak.map_or(g, |cur| cur.max(g)));
            }
            if let Some(vm) = p.gpu_mem {
                e.vram_peak = Some(e.vram_peak.map_or(vm, |cur| cur.max(vm)));
            }
            if score > e.peak_score {
                e.peak_score = score;
                e.peak_t = snap.t;
            }
        }
    }
    let mut rows: Vec<AggRow> = map.into_values().collect();
    rows.sort_by(|a, b| b.peak_score.total_cmp(&a.peak_score).then_with(|| b.seen.cmp(&a.seen)));
    rows.truncate(limit.max(1));

    let mut out = String::new();
    let _ = writeln!(out, "{} snapshots from {} to {}\n", snaps.len(), fmt_in(z, start), fmt_in(z, end));
    let _ = writeln!(
        out,
        "{:<12} {:<20} {:>5} {:>8} {:>8} {:>8} {:>9} {:>12} {:<16}",
        "USER", "NAME", "SEEN", "AVG CPU", "PEAK CPU", "PEAK MEM", "PEAK DISK", "PEAK GPU", "PEAK AT"
    );
    for r in &rows {
        let user = if r.user.is_empty() { "-" } else { &r.user };
        let name = if r.name.is_empty() { "-" } else { &r.name };
        let avg_cpu = (r.cpu_n > 0).then(|| (r.cpu_sum / r.cpu_n as f64) as f32);
        let _ = writeln!(
            out,
            "{:<12} {:<20} {:>5} {:>8} {:>8} {:>8} {:>9} {:>12} {:<16}",
            sys::str_prefix(user, 12),
            sys::str_prefix(name, 20),
            r.seen,
            fmt_opt_pct(avg_cpu),
            fmt_opt_pct(r.cpu_peak),
            fmt_opt_mib(r.mem_peak),
            r.disk_peak.map_or_else(|| "-".to_string(), |b| format!("{}K", b.saturating_add(512) >> 10)),
            fmt_opt_gpu(r.gpu_peak, r.vram_peak),
            fmt_in(z, r.peak_t)
        );
    }
    out
}

fn format_top_json(host: &str, start: i64, end: i64, snaps: &[proto::top_procs::TopSnapshot]) -> String {
    let mut o = String::from("{\"host\":");
    json::write_str(&mut o, host);
    let _ = write!(o, ",\"start\":{start},\"end\":{end},\"snapshots\":[");
    for (si, snap) in snaps.iter().enumerate() {
        let _ = write!(o, "{}{{\"t\":{},\"procs\":[", if si > 0 { "," } else { "" }, snap.t);
        for (pi, p) in snap.procs.iter().enumerate() {
            let _ = write!(o, "{}{{\"pid\":{},\"user\":", if pi > 0 { "," } else { "" }, p.pid);
            json::write_str(&mut o, &p.user);
            o.push_str(",\"name\":");
            json::write_str(&mut o, &p.name);
            o.push_str(",\"cpu\":");
            match p.cpu {
                Some(v) => {
                    let _ = write!(o, "{v:.1}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"mem\":");
            match p.mem {
                Some(v) => {
                    let _ = write!(o, "{v}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"rd\":");
            match p.rd {
                Some(v) => {
                    let _ = write!(o, "{v}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"wr\":");
            match p.wr {
                Some(v) => {
                    let _ = write!(o, "{v}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"gpu\":");
            match p.gpu {
                Some(v) => {
                    let _ = write!(o, "{v:.1}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"gpu_mem\":");
            match p.gpu_mem {
                Some(v) => {
                    let _ = write!(o, "{v}");
                }
                None => o.push_str("null"),
            }
            o.push('}');
        }
        o.push_str("]}");
    }
    o.push_str("]}\n");
    o
}

/// `bedside top`: query recorded periodic top-process snapshots (`--at` for a
/// point in time, or `--since`/`--until` for peak/average summary over a range).
#[allow(clippy::too_many_arguments)]
pub fn top(
    cfg: &Config,
    host: Option<&str>,
    at: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    sort: Option<&str>,
    limit: usize,
    as_json: bool,
) -> io::Result<()> {
    let sort_key = TopSort::parse(sort)?;
    if at.is_some() && (since.is_some() || until.is_some()) {
        return Err(bad_args("top: cannot combine --at with --since or --until".into()));
    }
    let src_tmp = Source::open_unlisted(cfg, host)?;
    let z = src_tmp.zone();
    drop(src_tmp);
    if let Some(at_raw) = at {
        let now = sys::now();
        let target = parse_at_in(at_raw, now, &z).ok_or_else(|| bad_args(format!("bad --at '{at_raw}' (use HH:MM, {TIME_TAKES})")))?;
        let start = target.saturating_sub(3600);
        let end = target.saturating_add(3600);
        let (src, snaps) = fetch_top_procs(cfg, host, start, end)?;
        let nearest = snaps.iter().min_by_key(|s| s.t.abs_diff(target));
        let out = if as_json {
            let slice = nearest.map_or(&[][..], std::slice::from_ref);
            format_top_json(&src.label, start, end, slice)
        } else if let Some(snap) = nearest {
            format_top_at(snap, sort_key, limit, &z)
        } else {
            format!("no recorded process snapshots near {}\n", fmt_in(&z, target))
        };
        return write_out(&out);
    }

    let (start, end) = range_in(since, "1h", until, &z)?;
    let (src, snaps) = fetch_top_procs(cfg, host, start, end)?;
    let out = if as_json {
        format_top_json(&src.label, start, end, &snaps)
    } else if snaps.is_empty() {
        format!("no recorded process snapshots between {} and {}\n", fmt_in(&z, start), fmt_in(&z, end))
    } else {
        format_top_range(&snaps, start, end, sort_key, limit, &z)
    };
    write_out(&out)
}

/// `bedside ports`: the listening TCP and UDP sockets and their processes,
/// from the daemon (`t`), or read here when no daemon runs; with `env`
/// (comma-separated names), those environment variables of each process.
pub fn ports(cfg: &Config, host: Option<&str>, as_json: bool, env: Option<&str>) -> io::Result<()> {
    let names: Vec<String> = env.unwrap_or("").split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_string).collect();
    if let Some(bad) = names.iter().find(|n| !proto::listening::valid_env_name(n)) {
        elog!("--env: not an environment variable name: {bad:?}");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "BadEnvName"));
    }
    if names.len() > proto::listening::MAX_ENV_NAMES {
        elog!("--env: at most {} names", proto::listening::MAX_ENV_NAMES);
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "TooManyEnvNames"));
    }
    let l = listening(cfg, host, &names)?;
    let text = if as_json { ports_json(&l) } else { ports_table(&l) };
    write_out(&text)
}

fn listening(cfg: &Config, host: Option<&str>, env: &[String]) -> io::Result<proto::listening::Listening> {
    let (addr, token) = host_of(cfg, host);
    match crate::auth::open(addr, token, 5000) {
        Ok(mut cn) => {
            let mut b = Vec::new();
            proto::listening::request_frame(&mut b, env);
            match cn.request(&b, resp::LISTENING, proto::ms(30_000)) {
                Ok(p) => Ok(proto::listening::parse(&p)?),
                Err(e) => Err(e.into()),
            }
        }
        Err(proto::ConnError::Auth(m)) => {
            elog!("{addr}: auth failed: {}", proto::why(&m));
            Err(io::Error::new(io::ErrorKind::InvalidInput, "AuthFailed"))
        }
        Err(e) if host.is_some() => {
            elog!("cannot connect to {addr}");
            Err(e.into())
        }
        // no daemon here: read them ourselves
        Err(_) => crate::listening::Collector::new().collect_with(true, env).map_err(io::Error::other),
    }
}

fn ports_table(l: &proto::listening::Listening) -> String {
    use proto::listening::EnvStatus;
    let with_env = l.env != EnvStatus::NotAsked;
    let rows: Vec<[String; 7]> = l
        .listeners
        .iter()
        .map(|r| {
            let n = |v: Option<u32>| v.map_or("-".to_string(), |v| v.to_string());
            // from another host's daemon too: no terminal escapes
            let name = if r.name.is_empty() { "-".to_string() } else { crate::procs::no_controls(r.name.clone(), '?') };
            let args = crate::procs::no_controls(r.args.clone().unwrap_or_default(), ' ');
            let env = match &r.env {
                Some(e) => {
                    let mut s = String::new();
                    proto::listening::write_env(&mut s, e);
                    crate::procs::no_controls(s, ' ')
                }
                None => "-".to_string(),
            };
            [r.proto.name().to_string(), r.addr.to_string(), r.port.to_string(), n(r.pid), name, env, args]
        })
        .collect();
    let head = ["PROTO", "ADDRESS", "PORT", "PID", "PROCESS", "ENV", "COMMAND"];
    let mut w = head.map(str::len);
    for r in &rows {
        for (i, c) in r.iter().enumerate().take(6) {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let mut o = String::new();
    let line = |o: &mut String, cells: [&str; 7]| {
        for (i, c) in cells.iter().enumerate().take(6) {
            if i == 5 && !with_env {
                continue;
            }
            // numbers right-aligned
            if i == 2 || i == 3 {
                let _ = write!(o, "{c:>width$}  ", width = w[i]);
            } else {
                let _ = write!(o, "{c:<width$}  ", width = w[i]);
            }
        }
        o.push_str(cells[6]);
        let end = o.trim_end().len();
        o.truncate(end);
        o.push('\n');
    };
    line(&mut o, head);
    for r in &rows {
        line(&mut o, [&r[0], &r[1], &r[2], &r[3], &r[4], &r[5], &r[6]]);
    }
    match l.env {
        EnvStatus::Withheld => o.push_str("(environment variables are sent to local clients only)\n"),
        EnvStatus::Unsupported => o.push_str("(the host does not give other processes' environment variables)\n"),
        _ => {}
    }
    if l.more > 0 {
        let _ = writeln!(o, "({} more not shown)", l.more);
    }
    if !l.complete {
        // the host's OS, from where its list came, not this build's
        let mac = matches!(l.source.as_str(), "libproc" | "helper");
        let _ = writeln!(
            o,
            "({} processes of other users could not be read: their sockets {}; run the daemon as root{} to see them)",
            l.unreadable,
            if mac { "are missing" } else { "show no process" },
            if l.source == "libproc" { " or install the macOS helper" } else { "" }
        );
    }
    o
}

fn ports_json(l: &proto::listening::Listening) -> String {
    let mut o = format!("{{\"t\":{},\"complete\":{},\"unreadable\":{},\"more\":{},\"source\":", l.time, l.complete, l.unreadable, l.more);
    json::write_str(&mut o, &l.source);
    o.push_str(",\"listening\":[");
    let n = |v: Option<u32>| v.map_or("null".to_string(), |v| v.to_string());
    for (i, r) in l.listeners.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        let _ = write!(
            o,
            "{{\"proto\":\"{}\",\"addr\":\"{}\",\"port\":{},\"pid\":{},\"ppid\":{},\"uid\":{},\"name\":",
            r.proto.name(),
            r.addr,
            r.port,
            n(r.pid),
            n(r.ppid),
            n(r.uid)
        );
        json::write_str(&mut o, &r.name);
        o.push_str(",\"args\":");
        match &r.args {
            Some(a) => json::write_str(&mut o, a),
            None => o.push_str("null"),
        }
        if l.env != proto::listening::EnvStatus::NotAsked {
            o.push_str(",\"env\":");
            match &r.env {
                Some(e) => {
                    o.push('{');
                    for (j, (k, v)) in e.iter().enumerate() {
                        if j > 0 {
                            o.push(',');
                        }
                        json::write_str(&mut o, k);
                        o.push(':');
                        json::write_str(&mut o, v);
                    }
                    o.push('}');
                }
                None => o.push_str("null"),
            }
        }
        o.push('}');
    }
    o.push(']');
    if l.env != proto::listening::EnvStatus::NotAsked {
        o.push_str(",\"env\":");
        json::write_str(&mut o, l.env.name());
    }
    o.push_str("}\n");
    o
}

#[cfg(test)]
mod ports_tests {
    use super::*;

    /// Names and command lines lose their control characters; the note
    /// follows the host's OS (its source), not this build's.
    #[test]
    fn ports_table_is_safe_and_names_the_hosts_limits() {
        let mut l = proto::listening::Listening::default();
        let mut r = proto::listening::Listener::new(proto::listening::Proto::Tcp, "::1".parse().unwrap(), 80);
        r.name = "ev\u{1b}[2Jil".into();
        r.args = Some("x\u{9b}31m y".into());
        l.listeners.push(r);
        l.complete = false;
        l.unreadable = 3;
        l.source = "procfs".into();
        let t = ports_table(&l);
        assert!(!t.contains('\u{1b}') && !t.contains('\u{9b}'), "{t:?}");
        assert!(t.contains("show no process") && !t.contains("helper"), "{t}");
        l.source = "libproc".into();
        let t = ports_table(&l);
        assert!(t.contains("are missing") && t.contains("macOS helper"), "{t}");
        assert!(!t.contains("ENV"), "no column unless asked: {t}");
    }

    /// `--env`: a column before the command line, and a JSON object per
    /// process; a note when withheld.
    #[test]
    fn ports_with_environment_variables() {
        use proto::listening::{EnvStatus, Listener, Listening, Proto};
        let mut l = Listening::default();
        let mut r = Listener::new(Proto::Tcp, "::1".parse().unwrap(), 80);
        r.pid = Some(42);
        r.args = Some("srv -p 80".into());
        r.env = Some(vec![("A".into(), "x y".into()), ("B".into(), "\u{1b}[2J".into())]);
        l.listeners.push(r);
        l.listeners.push(Listener::new(Proto::Tcp, "::1".parse().unwrap(), 81));
        l.env = EnvStatus::Sent;
        let t = ports_table(&l);
        assert!(t.lines().next().unwrap().ends_with("PROCESS  ENV               COMMAND"), "{t}");
        assert!(t.contains("A=x%20y B=%1B[2J  srv -p 80") && !t.contains('\u{1b}'), "{t}");
        let j = ports_json(&l);
        assert!(j.contains(r#""env":{"A":"x y","B":"\u001b[2J"}}"#) && j.contains(r#""env":null}"#) && j.ends_with("],\"env\":\"sent\"}\n"), "{j}");
        crate::json::parse(&j).expect("valid JSON");
        l.env = EnvStatus::Withheld;
        assert!(ports_table(&l).contains("local clients only"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pick_step_rules() {
        assert_eq!(pick_step(1, 3600, 50_000), 1);
        assert_eq!(pick_step(1, 7 * 86400, 50_000), 13);
        assert_eq!(pick_step(1, 60 * 86400, 50_000), 120);
        assert_eq!(pick_step(2, 3 * 86400, 100_000), 4);
    }
    #[test]
    fn truncate_on_char_boundary() {
        assert_eq!(sys::str_prefix("héllo", 2), "h");
    }
    #[test]
    fn remote_interval_and_huge_spans_saturate() {
        assert_eq!(remote_interval(None), 1);
        assert_eq!(remote_interval(Some(0.0)), 1);
        assert_eq!(remote_interval(Some(-5.0)), 1);
        assert_eq!(remote_interval(Some(f64::NAN)), 1);
        assert_eq!(remote_interval(Some(1e30)), 86400);
        assert_eq!(remote_interval(Some(f64::INFINITY)), 86400);
        assert_eq!(remote_interval(Some(2.0)), 2);
        // regression: span + cap - 1 overflowed
        assert_eq!(pick_step(1, i64::MAX, 50_000), 365 * 86400);
    }

    fn series_of(name: &str, scale: u32, vals: &[Option<i32>]) -> RSeries {
        let b = vals
            .iter()
            .map(|v| match v {
                Some(x) => proto::Bucket { n: 1, min: *x, avg: *x, max: *x },
                None => proto::Bucket { n: 0, min: proto::NONE, avg: proto::NONE, max: proto::NONE },
            })
            .collect();
        RSeries::new(name, scale, b)
    }

    /// America/New_York in 2026 without a tz database: EST (UTC-5), EDT
    /// (UTC-4) from 2026-03-08 07:00 UTC to 2026-11-01 06:00 UTC.
    const SPRING: i64 = 1_772_953_200;
    const FALL: i64 = 1_793_512_800;
    fn ny_hour(t: i64) -> u32 {
        let off = if (SPRING..FALL).contains(&t) { -4 * 3600 } else { -5 * 3600 };
        ((t + off).rem_euclid(86400) / 3600) as u32
    }

    /// A series' means by hour of day.
    fn by_hour(s: &RSeries, start: i64, step: u32, hour_of: &dyn Fn(i64) -> u32) -> [Option<f64>; 24] {
        let mut sum = [(0.0, 0.0); 24];
        feed_by_hour(&mut sum, s, start, step, 1, hour_of);
        hour_means(sum)
    }

    #[test]
    fn hour_of_day_means_are_weighted_and_follow_dst() {
        // 15-minute buckets from 2026-03-08 00:00 EST across spring forward:
        // local 00, 01, then 03 (02:00 does not exist that night)
        let start = SPRING - 2 * 3600;
        let vals: Vec<Option<i32>> = (0..12).map(|i| Some(i / 4 * 100 + 10)).collect();
        let hs = by_hour(&series_of("cpu", 10, &vals), start, 900, &ny_hour);
        assert_eq!((hs[0], hs[1], hs[2], hs[3]), (Some(1.0), Some(11.0), None, Some(21.0)));
        // fall back: 01:00-02:00 local happens twice and both count for 01
        let start = FALL - 2 * 3600; // 00:00 EDT
        let vals: Vec<Option<i32>> = (0..3).map(|i| Some((i + 1) * 10)).collect();
        let hs = by_hour(&series_of("load1", 100, &vals), start, 3600, &ny_hour);
        assert_eq!(hs[0], Some(0.1));
        assert_eq!(hs[1], Some(0.25), "01 EDT (0.2) and 01 EST (0.3)");
        assert_eq!(hs[2], None);
        // weights: n samples per bucket; missing buckets are skipped
        let mut s = series_of("mem.used", 1, &[Some(1000), Some(4000), None]);
        s.buckets[1].n = 3;
        let hs = by_hour(&s, SPRING + 3600 * 5, 60, &ny_hour);
        assert_eq!(hs[ny_hour(SPRING + 3600 * 5) as usize], Some(3250.0));
    }

    /// The real conversion (localtime_r) across both 2026 New York changes,
    /// run in a child process with a POSIX TZ rule (no tz database needed,
    /// and this process's own TZ is left alone).
    #[test]
    fn local_hour_follows_the_tz_rules() {
        if std::env::var_os("BEDSIDE_TZ_CHILD").is_some() {
            let cache = LocalHourCache::new();
            for t in (SPRING - 6 * 3600..SPRING + 6 * 3600).chain(FALL - 6 * 3600..FALL + 6 * 3600).step_by(300) {
                assert_eq!(local_hour(t), ny_hour(t), "t={t}");
                assert_eq!(cache.hour(t), ny_hour(t), "cached t={t}");
            }
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "report::tests::local_hour_follows_the_tz_rules", "--test-threads=1"])
            .env("BEDSIDE_TZ_CHILD", "1")
            .env("TZ", "EST5EDT,M3.2.0,M11.1.0")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }

    #[test]
    fn export_metrics_expand_globs() {
        let names: Vec<String> = ["cpu", "stall.io", "g0.t", "stall.mem", "g0.pw"].iter().map(|s| s.to_string()).collect();
        assert_eq!(expand_metrics("cpu,stall.*", &names), ["cpu", "stall.io", "stall.mem"]);
        assert_eq!(expand_metrics("g0.*, g0.t,nope", &names), ["g0.t", "g0.pw", "nope"]);
        assert!(expand_metrics("x*", &names).is_empty());
    }

    #[test]
    fn hour_table_prints_hours_with_data() {
        let mut cpu = [None; 24];
        cpu[3] = Some(41.25);
        let mut mem = [None; 24];
        mem[3] = Some(2048.0);
        mem[17] = Some(1024.0);
        let mut o = String::new();
        hour_table(&mut o, &[("cpu", cpu), ("mem.used", mem)], "local");
        assert_eq!(o, "\nby hour of day (local), averages:\nhour        cpu mem.used G\n03         41.2        2.0\n17            -        1.0\n");
    }

    #[test]
    fn scaled_csv_matches_f64_display() {
        let mut buf = Vec::new();
        for scale in [1u32, 10, 100, 1000, 7] {
            for v in [0, 1, -1, 5, -5, 10, -10, 15, -15, 100, -100, 105, -105, 150, 999, 1000, -1000, 123456, -987654, i32::MAX, i32::MIN + 1] {
                buf.clear();
                push_scaled(&mut buf, v, scale);
                let got = std::str::from_utf8(&buf).unwrap();
                let want = format!("{}", v as f64 / scale as f64);
                assert_eq!(got, want, "v={v} scale={scale}");
            }
        }
    }

    /// An hour of 1 s samples, sealed into chunk files, read without a
    /// daemon: `cpu` 20 % for half an hour, then 60 % with its last six
    /// minutes missing; 100 W system power; load1; a per-core series.
    /// Returns the data dir and the hour.
    #[cfg(feature = "storage")]
    fn hour_of_data() -> (crate::store::TmpDir, i64) {
        use crate::codec::MISSING;
        use crate::db::Db;
        let data = crate::store::TmpDir::new("report");
        let hour = (sys::now() / 3600 - 3) * 3600;
        let mut reg = crate::series::Registry::new();
        let mut db = Db::new(&data.0, store::Tiers::default()).unwrap();
        db.quiet = true;
        db.recover(&mut reg, hour).unwrap();
        for (n, scale) in [("cpu", 10), ("c.0", 10), ("p.sys", 1), ("load1", 100)] {
            reg.add(n, scale);
        }
        // the append past the hour seals it
        for t in hour..hour + 3600 + 10 {
            let off = t - hour;
            let cpu = if off < 1800 {
                200
            } else if off < 3240 {
                600
            } else {
                MISSING
            };
            db.append(&mut reg, t, &[cpu, 5, 100, 200]).unwrap();
        }
        db.close();
        (data, hour)
    }

    fn local_cfg(data: &std::path::Path) -> Config {
        Config { data_dir: data.to_path_buf(), socket: data.join("no-daemon").to_string_lossy().into_owned(), interval: 1, ..Config::default() }
    }

    fn args(since: Option<&str>) -> ExportArgs<'_> {
        ExportArgs { since, until: None, step: None, metrics: None, wall: false, format: Format::Csv }
    }

    /// Without storage and without a daemon there is no history to read:
    /// `summary` and `export` fail (they used to print empty reports, and
    /// `--metrics` read the chunk files).
    #[cfg(not(feature = "storage"))]
    #[test]
    fn without_storage_offline_metrics_reports_fail() {
        let data = crate::store::TmpDir::new("report-nostore");
        let cfg = local_cfg(&data.0);
        assert!(summary(&cfg, None, Some("1h"), None, None, false).is_err());
        assert!(summary(&cfg, None, Some("1h"), None, None, true).is_err());
        for metrics in [None, Some("cpu"), Some("")] {
            assert!(export(&cfg, None, ExportArgs { metrics, ..args(Some("1h")) }).is_err(), "{metrics:?}");
        }
        let mut src = Source::open(&cfg, None).unwrap();
        assert!(src.query(&["cpu"], 0, 60, 1).is_err());
    }

    /// A `--since` at or after now names an empty range: refused, with a
    /// message saying so, rather than reported (summary printed "coverage
    /// NaN%").
    #[test]
    fn since_must_be_in_the_past() {
        let now = 1_800_000_000;
        assert_eq!(since_at("1h", now, &Zone::Local), Ok(now - 3600));
        assert_eq!(since_at("1700000000", now, &Zone::Local), Ok(1_700_000_000));
        for txt in ["0m", "1900000000", "2099-01-01"] {
            let e = since_at(txt, now, &Zone::Local).unwrap_err();
            assert!(e.contains("not in the past"), "{txt}: {e}");
        }
        assert!(since_at("soon", now, &Zone::Local).unwrap_err().starts_with("bad --since"));
    }

    /// RPT-8: a bucket covers the seconds its samples were taken for, not
    /// its samples times today's interval.
    #[test]
    fn coverage_follows_the_interval_of_the_samples() {
        // 60 samples of 1 s, read by a daemon that now samples every 5 s
        let mut res = store::QueryResult::new(&["cpu"], 0, 120, 120, "raw");
        res.add_raw_slots(0, 0, 1, std::iter::repeat_n(5, 60), 1);
        assert_eq!(res.series[0].secs(0, 5, 120), 60.0);
        let f = RFrame::from_result(&res);
        assert_eq!(f.series[0].secs(0, 5, 120), 60.0);
        // an older daemon does not say: its samples times its interval
        let mut old = f.series[0].clone();
        old.secs.clear();
        assert_eq!(old.secs(0, 1, 120), 60.0);
    }

    /// Two hours at 300 s, then two at 1 s, read in buckets of 1 s by a
    /// daemon that now samples every second: both halves count alike.
    #[test]
    fn a_shorter_interval_does_not_shrink_what_was_sampled_before() {
        let mut res = store::QueryResult::new(&["cpu", "p.sys"], 0, 4 * 3600, 1, "raw");
        for (si, (a, b)) in [(20, 90), (100, 200)].into_iter().enumerate() {
            res.add_raw_slots(si, 0, 300, std::iter::repeat_n(a, 24), 1);
            res.add_raw_slots(si, 7200, 1, std::iter::repeat_n(b, 7200), 1);
        }
        let names: Vec<String> = ["cpu", "p.sys"].map(String::from).to_vec();
        let mut acc = SummaryAcc {
            accs: names.iter().map(|n| SeriesAccum::new(n.clone(), &[])).collect(),
            cpu_idx: Some(0),
            cpu_s: 0.0,
            nb_total: 0,
            hourly_idxs: [None; 3],
            hour_sums: [[(0.0, 0.0); 24]; 3],
            wall_plan: Some(energy::WallPlan::new(&names, |nm| names.iter().position(|n| n == nm), energy::Params::default())),
            energy_idxs: vec![1],
            energy: EnergyAcc::default(),
            interval: 1,
            step: 1,
            hour_of: &|_| 0,
        };
        acc.feed(&res.series, 0, 1, res.nb);
        let es = std::mem::take(&mut acc.energy).finish();
        assert!((es.kwh - 0.6).abs() < 1e-9 && es.covered_s == 14400.0, "{} {}", es.kwh, es.covered_s);
        assert_eq!(es.idle_w, Some(100.0));
        assert_eq!(coverage_pct(acc.cpu_s, 1, acc.nb_total), 100.0);
        let cpu = acc.accs.remove(0).finish().unwrap();
        assert!((cpu.avg - 55.0).abs() < 1e-9, "{}", cpu.avg);
        assert_eq!((cpu.p5, cpu.p95), (20.0, 90.0));
    }

    /// Partial buckets count by their actual covered seconds in percentiles,
    /// not as full buckets.
    #[test]
    fn percentiles_weight_by_covered_seconds_not_whole_buckets() {
        let mut res = store::QueryResult::new(&["cpu", "p.sys"], 0, 120, 60, "raw");
        // bucket 0: 60 covered seconds at 0% / 100 W
        res.add_raw_slots(0, 0, 1, std::iter::repeat_n(0, 60), 1);
        res.add_raw_slots(1, 0, 1, std::iter::repeat_n(100, 60), 1);
        // bucket 1: 1 covered second at 100% / 10 W
        res.add_raw_slots(0, 60, 1, std::iter::once(100), 1);
        res.add_raw_slots(1, 60, 1, std::iter::once(10), 1);
        let names: Vec<String> = ["cpu", "p.sys"].map(String::from).to_vec();
        let mut acc = SummaryAcc {
            accs: names.iter().map(|n| SeriesAccum::new(n.clone(), &[])).collect(),
            cpu_idx: Some(0),
            cpu_s: 0.0,
            nb_total: 0,
            hourly_idxs: [None; 3],
            hour_sums: [[(0.0, 0.0); 24]; 3],
            wall_plan: Some(energy::WallPlan::new(&names, |nm| names.iter().position(|n| n == nm), energy::Params::default())),
            energy_idxs: vec![1],
            energy: EnergyAcc::default(),
            interval: 1,
            step: 60,
            hour_of: &|_| 0,
        };
        acc.feed(&res.series, 0, 60, res.nb);
        let es = std::mem::take(&mut acc.energy).finish();
        assert_eq!(es.idle_w, Some(100.0));
        let cpu = acc.accs.remove(0).finish().unwrap();
        assert_eq!((cpu.p5, cpu.p50, cpu.p95), (0.0, 0.0, 0.0));
    }

    #[test]
    fn coverage_of_no_buckets_is_zero_not_nan() {
        assert_eq!(coverage_pct(0.0, 60, 0), 0.0);
        assert_eq!(coverage_pct(5.0, 0, 10), 0.0);
        assert_eq!(coverage_pct(30.0, 60, 1), 50.0);
        assert_eq!(coverage_pct(120.0, 60, 2), 100.0);
    }

    /// Every report that takes `--since` refuses one in the future, before
    /// it reads anything.
    #[test]
    fn reports_refuse_a_future_since() {
        let data = crate::store::TmpDir::new("report-future");
        let cfg = local_cfg(&data.0);
        for since in ["2099-01-01", "0s"] {
            let s = Some(since);
            for e in [
                summary(&cfg, None, s, None, None, false).unwrap_err(),
                summary(&cfg, None, s, None, None, true).unwrap_err(),
                export(&cfg, None, args(s)).unwrap_err(),
                export(&cfg, None, ExportArgs { until: Some("2099-02-01"), ..args(s) }).unwrap_err(),
            ] {
                assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{since}: {e}");
                assert!(e.to_string().contains("not in the past"), "{since}: {e}");
            }
        }
    }

    /// A range that ends before it starts (a caller past the CLI's check)
    /// has no buckets: its coverage is 0, not NaN.
    #[cfg(feature = "storage")]
    #[test]
    fn summary_of_an_empty_range_has_finite_coverage() {
        let (data, hour) = hour_of_data();
        let cfg = local_cfg(&data.0);
        let mut src = Source::open(&cfg, None).unwrap();
        for (start, end) in [(hour + 7200, hour + 3600), (hour + 60, hour + 60)] {
            let s = compute_summary(&mut src, &[], None, start, end).unwrap();
            assert!(s.coverage.is_finite(), "{start}..{end}: {}", s.coverage);
            let text = summary_text(&s);
            assert!(!text.contains("NaN") && !text.contains("inf"), "{text}");
            assert!(!summary_json(&s, &[]).contains("NaN"));
        }
    }

    #[cfg(feature = "storage")]
    #[test]
    fn summary_computes_stats_energy_and_hours() {
        let (data, hour) = hour_of_data();
        let cfg = local_cfg(&data.0);
        let mut src = Source::open(&cfg, None).unwrap();
        let thr = [Threshold { pattern: "cpu".into(), limit: Some(50.0) }];
        let s = compute_summary(&mut src, &thr, None, hour + 7, hour + 3600).unwrap();
        // 1 s buckets: the start is not moved
        assert_eq!((s.start, s.end, s.step, s.tier.as_str()), (hour + 7, hour + 3600, 1, "raw"));
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        // 3593 buckets, 3233 with cpu samples
        assert!(close(s.coverage, 100.0 * 3233.0 / 3593.0), "{}", s.coverage);
        let names: Vec<&str> = s.stats.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["cpu", "p.sys", "load1"], "per-core series are left out");
        let cpu = &s.stats[0];
        assert_eq!(cpu.unit, "%");
        assert!(close(cpu.avg, (1793.0 * 20.0 + 1440.0 * 60.0) / 3233.0), "{}", cpu.avg);
        // 1793 buckets at 20 and 1440 at 60: the median is 20
        assert_eq!((cpu.p5, cpu.p50, cpu.p95, cpu.max), (20.0, 20.0, 60.0, 60.0));
        assert_eq!(cpu.thr, Some(50.0));
        assert!(close(cpu.above.unwrap(), 100.0 * 1440.0 / 3233.0));
        assert_eq!(s.stats[2].avg, 2.0);
        // system power: 100 W over 3593 s
        assert_eq!(s.energy.method, Some(energy::Method::System));
        assert!(close(s.energy.kwh, 100.0 * 3593.0 / 3.6e6) && close(s.energy.covered_s, 3593.0));
        assert_eq!((s.energy.avg_w, s.energy.idle_w), (100.0, Some(100.0)));
        // cpu and load1 of the hourly series, averaged by local hour
        assert_eq!(s.hours.len(), 2);
        assert_eq!(s.hours[0].0, "cpu");
        let mut want = [(0.0, 0.0); 24];
        for t in hour + 7..hour + 3240 {
            let h = local_hour(t) as usize;
            want[h].0 += if t - hour < 1800 { 20.0 } else { 60.0 };
            want[h].1 += 1.0;
        }
        for (h, (v, n)) in want.iter().enumerate() {
            match s.hours[0].1[h] {
                Some(got) => assert!(n > &0.0 && close(got, v / n), "hour {h}: {got}"),
                None => assert_eq!(*n, 0.0, "hour {h}"),
            }
        }
        // the computed data is what both outputs show
        assert_eq!((s.price, s.currency.as_str()), (None, "$"));
        let j = summary_json(&s, &thr);
        let v = json::parse(&j).unwrap();
        assert_eq!(v.get("series").and_then(json::Value::as_arr).map(|a| a.len()), Some(3));
        let t = summary_text(&s);
        assert!(t.contains("energy   0.10 kWh over 1.0 h  ·  avg 100 W"), "{t}");
    }

    #[test]
    fn export_plan_picks_the_columns() {
        let names: Vec<String> = ["cpu", "c.0", "p.sys", "g0.pw", "mem.used"].iter().map(|s| s.to_string()).collect();
        let pick = |l: &str| expand_metrics(l, &names);
        let p = export_plan(&names, pick("cpu"), 960, 4600, 60, false).unwrap();
        assert!(p.query_names == p.names && !p.has_wall);
        // --wall reads the power inputs, also when they are not exported
        let p = export_plan(&names, pick("cpu,g0.*"), 0, 600, 60, true).unwrap();
        assert_eq!(p.names, ["cpu", "g0.pw"]);
        assert_eq!(p.query_names, ["cpu", "g0.pw", "p.sys"]);
        assert!(p.has_wall);
        let no_power: Vec<String> = vec!["cpu".into()];
        assert!(!export_plan(&no_power, no_power.clone(), 0, 600, 1, true).unwrap().has_wall);
        for bad in ["1x", "-5s", "200000d", "0s", ""] {
            assert!(parse_step(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_step("1m"), Ok(60));
        assert_eq!((csv_field("fs.a,b.used"), csv_field("cpu"), csv_field("a\"b")), ("\"fs.a,b.used\"".into(), "cpu".into(), "\"a\"\"b\"".into()));
    }

    /// A --step that makes too many rows is refused, and the step it names
    /// is the smallest that is not.
    #[test]
    fn a_step_with_too_many_rows_is_refused() {
        for (span, interval) in [(3 * 86400, 1), (30 * 86400, 1), (30 * 86400, 2), (400_000, 2), (200_000, 1), (365 * 86400, 7)] {
            let e = check_rows("1s", interval, interval, span).unwrap_err();
            let least: u32 = e.split("use --step ").nth(1).unwrap().split('s').next().unwrap().parse().unwrap();
            assert!(check_rows("", least, interval, span).is_ok(), "{span}: {e}");
            assert!(check_rows("", least - interval, interval, span).is_err(), "{span}: {e}");
            // and the query it makes is one the daemon takes, wherever it starts
            let start = 1_790_000_000 + least as i64 - 1;
            let start = start - start.rem_euclid(least as i64);
            assert!(proto::check_query::<&str>(start, start + least as i64 - 1 + span, least, &[]).is_ok(), "{span}: {e}");
        }
        assert!(check_rows("1s", 1, 1, 86400).is_ok());
    }

    #[test]
    fn whole_slots_round_up() {
        assert_eq!([whole_slots(180, 900, 1), whole_slots(180, 60, 2), whole_slots(960, 900, 2), whole_slots(13, 2, 2)], [900, 180, 1800, 14]);
        // samples further apart than the slots
        assert_eq!([whole_slots(3660, 900, 3600), whole_slots(120, 60, 100)], [7200, 300]);
    }

    /// Three days of 2 s samples as only the rollups hold them, from
    /// `t0` on: 100 W, and a cpu at 10 % but for one minute in fifteen at
    /// 100 %. The config's tiers keep raw a day and 1m ten days.
    #[cfg(feature = "storage")]
    fn rolled_up(tag: &str, t0: i64) -> (crate::store::TmpDir, Config) {
        let data = crate::store::TmpDir::new(tag);
        let mut cfg = local_cfg(&data.0);
        (cfg.interval, cfg.tiers.raw.interval) = (2, 2);
        cfg.tiers.raw.retention = 86400;
        cfg.tiers.m1.retention = 10 * 86400;
        let mut scratch = crate::codec::Scratch::new();
        let watts = vec![100i64; 1800];
        let cpu: Vec<i64> = (0..1800).map(|i| if i % 450 < 30 { 1000 } else { 100 }).collect();
        for h in 0..72 {
            let raw = [store::RawSeries { name: "cpu", scale: 10, vals: &cpu }, store::RawSeries { name: "p.sys", scale: 1, vals: &watts }];
            for t in cfg.tiers.rollups() {
                store::rollup_into(&mut scratch, &data.0, &t, t0 + h * 3600, 2, &raw).unwrap();
            }
        }
        (data, cfg)
    }

    /// The same three days of 100 W, read from the 1-minute and from the
    /// 15-minute tier, are 7.2 kWh over 72 hours. (A 15-minute slot used to
    /// count for one 3-minute bucket: 0.78 kWh where there were 3.02.)
    #[cfg(feature = "storage")]
    #[test]
    fn energy_is_the_same_on_every_tier() {
        let now = sys::now();
        let t0 = now - now.rem_euclid(86400) - 6 * 86400;
        let (_data, cfg) = rolled_up("report-tiers", t0);
        let mut src = Source::open(&cfg, None).unwrap();
        src.names = vec!["cpu".into(), "p.sys".into()];
        let thr = [Threshold { pattern: "cpu".into(), limit: Some(90.0) }];
        for (days, tier, step) in [(8, "1m", 60), (9, "1m", 60), (20, "15m", 900), (91, "15m", 900), (800, "15m", 1800)] {
            let s = compute_summary(&mut src, &thr, None, now - days * 86400, now).unwrap();
            assert_eq!((s.tier.as_str(), s.step), (tier, step), "{days} days");
            assert!((s.energy.kwh - 7.2).abs() < 1e-6, "{days} days: {} kWh", s.energy.kwh);
            assert!((s.energy.covered_s - 72.0 * 3600.0).abs() < 1e-6, "{days} days: {} s", s.energy.covered_s);
            let want = 100.0 * 72.0 / 24.0 / days as f64;
            assert!((s.coverage - want).abs() < 0.02 * want, "{days} days: {} %", s.coverage);
            // the minute at 100 % is gone from the 15-minute means: the
            // report says how much it can be, and what the means are of
            let cpu = &s.stats[0];
            let (above, most) = (cpu.above.unwrap(), cpu.above_max.unwrap());
            if tier == "1m" {
                assert!((above - 100.0 / 15.0).abs() < 0.01 && most == above, "{above} {most}");
            } else {
                assert_eq!((above, most), (0.0, 100.0));
                assert!(summary_text(&s).contains("  0.0% >90  (at most 100.0%)"), "{}", summary_text(&s));
            }
            assert!(summary_text(&s).contains(&format!("are of {step}-second means)")));
        }
        // a range that ends in the past
        let s = compute_summary(&mut src, &[], None, t0, t0 + 86400).unwrap();
        assert!((s.energy.kwh - 2.4).abs() < 1e-6 && (s.coverage - 100.0).abs() < 1e-6, "{} {}", s.energy.kwh, s.coverage);
        // some of the series: the coverage and the energy stay
        let s = compute_summary(&mut src, &[], Some(vec!["p.sys".into()]), t0, t0 + 86400).unwrap();
        assert_eq!((s.stats.len(), s.hours.len()), (1, 0));
        assert!((s.energy.kwh - 2.4).abs() < 1e-6 && (s.coverage - 100.0).abs() < 1e-6);
    }

    /// Without --step an export's rows are whole slots; a finer --step than
    /// what is stored becomes what is.
    #[cfg(feature = "storage")]
    #[test]
    fn an_export_steps_by_what_is_stored() {
        let now = sys::now();
        let t0 = now - now.rem_euclid(86400) - 6 * 86400;
        let (_data, cfg) = rolled_up("report-grid", t0);
        let mut src = Source::open(&cfg, None).unwrap();
        let mut grid = |days: i64, step| export_grid(&mut src, now - days * 86400, now, step).map(|g| g.1);
        assert_eq!((grid(1, None).unwrap(), grid(5, None).unwrap(), grid(20, None).unwrap()), (60, 60, 900));
        assert_eq!(grid(5, Some("10s")).unwrap(), 60);
        assert_eq!(grid(5, Some("90s")).unwrap(), 90);
        assert_eq!(grid(20, Some("1m")).unwrap(), 900);
        assert!(grid(800, Some("1x")).is_err());
    }

    /// --metrics: a name with no series and no data is an error, one the
    /// host no longer lists but has history of is not.
    #[cfg(feature = "storage")]
    #[test]
    fn unknown_metrics_are_errors_unless_they_have_history() {
        let (data, hour) = hour_of_data();
        let cfg = local_cfg(&data.0);
        let mut src = Source::open(&cfg, None).unwrap();
        let (a, b) = (hour, hour + 3600);
        assert_eq!(src.metrics("cpu,load*,c.*", a, b).unwrap(), ["cpu", "load1", "c.0"]);
        let e = src.metrics("cpuu,cpu", a, b).unwrap_err().to_string();
        assert!(e.contains("has no series 'cpuu' in that time"), "{e}");
        assert!(src.metrics("", a, b).is_err() && src.metrics("nope.*", a, b).is_err());
        assert_eq!(src.metrics("nope.*,cpu", a, b).unwrap(), ["cpu"], "a glob may match nothing on this host");
        src.names.retain(|n| n != "load1");
        assert_eq!(src.metrics("load1", a, b).unwrap(), ["load1"], "a device since removed");
        assert!(src.metrics("load1", a - 7200, a - 3600).is_err());
    }

    /// A disk that was removed days ago is in no list of now, but in the
    /// reports of the time it was there, by glob and by default.
    #[cfg(feature = "storage")]
    #[test]
    fn a_removed_device_is_listed_for_its_time() {
        let data = crate::store::TmpDir::new("report-gone");
        let cfg = local_cfg(&data.0);
        let now = sys::now();
        let t0 = now - now.rem_euclid(3600) - 20 * 3600;
        let mut scratch = crate::codec::Scratch::new();
        let vals = vec![5i64; 3600];
        let dir = store::tier_dir(&data.0, "raw");
        sys::mkdirp(&dir).unwrap();
        for h in 0..20 {
            let names = if h < 10 { &["cpu", "d.old.u", "tok.cost"][..] } else { &["cpu"][..] };
            let series = names.iter().map(|n| store::OwnedSeries { name: n.to_string(), scale: 1, vals: vals.clone() }).collect();
            let hour = store::Hour { start: t0 + h * 3600, interval: 1, series };
            std::fs::write(dir.join(store::chunk_name(hour.start)), hour.encode(&mut scratch).unwrap()).unwrap();
        }
        assert_eq!(Source::open(&cfg, None).unwrap().names, ["cpu"]);
        let mut src = Source::open_unlisted(&cfg, None).unwrap();
        src.list_recorded(t0 + 3600, now).unwrap();
        assert_eq!(src.names, ["cpu", "d.old.u"]);
        assert_eq!(src.metrics("d.*", t0 + 3600, now).unwrap(), ["d.old.u"]);
        let s = compute_summary(&mut src, &[], None, t0 + 3600, now).unwrap();
        assert_eq!(s.stats.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["cpu", "d.old.u"]);
        // not for a time after it was gone
        src.list_recorded(t0 + 12 * 3600, now).unwrap();
        assert_eq!(src.names, ["cpu"]);
        // where nothing was recorded, the names there were stay
        src.list_recorded(t0 - 86400, t0 - 80000).unwrap();
        assert_eq!(src.names, ["cpu"]);
    }

    /// A daemon with `names` in its caps is asked for those of the range,
    /// on the one connection; another for its directory.
    #[cfg(unix)]
    #[test]
    fn a_daemon_names_the_series_of_the_range_if_it_can() {
        use std::io::Read;
        let dir = crate::store::TmpDir::new("report-names");
        let sock = std::path::PathBuf::from(format!("/tmp/bsn-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        // the requests of each connection
        let serve = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for info in ["host=new\nproto=4\ncaps=events,names\n", "host=old\nproto=4\n", "host=old\nproto=4\n"] {
                let (mut c, _) = l.accept().unwrap();
                let mut got = Vec::new();
                loop {
                    let mut head = [0u8; 5];
                    if c.read_exact(&mut head).is_err() {
                        break;
                    }
                    let mut p = vec![0u8; u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize - 1];
                    c.read_exact(&mut p).unwrap();
                    got.push(head[4] as char);
                    let mut b = Vec::new();
                    match head[4] {
                        proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                        proto::req::INFO => proto::frame(&mut b, resp::INFO, info.as_bytes()),
                        proto::req::NAMES => proto::names_frame(&mut b, &["cpu".into(), "d.old.u".into()]),
                        _ => proto::frame(&mut b, resp::DIRECTORY, b"\x01\0\0\0\x01\0\x03\0cpu\x0a\0\0\0"),
                    }
                    c.write_all(&b).unwrap();
                }
                asked.push(got.into_iter().collect::<String>());
            }
            asked
        });
        let cfg = Config { socket: sock.to_string_lossy().into_owned(), ..local_cfg(&dir.0) };
        for want in [&["cpu", "d.old.u"][..], &["cpu"][..]] {
            let mut src = Source::open_unlisted(&cfg, None).unwrap();
            src.list_recorded(1000, 2000).unwrap();
            assert_eq!(src.names, want);
        }
        let _ = std::fs::remove_file(&sock);
        assert_eq!(serve.join().unwrap(), ["air", "ais", "a"]);
    }

    #[cfg(feature = "storage")]
    fn rows(src: &mut Source, plan: &ExportPlan, format: Format) -> String {
        let mut out = Vec::new();
        export_rows(src, plan, format, Params::default(), &mut |b| {
            out.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    /// The JSON forms carry the CSV's rows.
    #[cfg(feature = "storage")]
    #[test]
    fn json_exports_are_json() {
        let (data, hour) = hour_of_data();
        let cfg = local_cfg(&data.0);
        let mut src = Source::open(&cfg, None).unwrap();
        let names = vec!["cpu".to_string(), "load1".into()];
        let plan = export_plan(&src.names, names, hour + 3180, hour + 3600, 60, true).unwrap();
        let lines = rows(&mut src, &plan, Format::Ndjson);
        assert_eq!(lines.lines().count(), 7);
        let first = json::parse(lines.lines().next().unwrap()).unwrap();
        assert_eq!(first.get("time").and_then(json::Value::as_str), Some(Zone::Local.iso(hour + 3180).as_str()));
        let num = |v: &json::Value, k: &str| v.get(k).and_then(json::Value::as_f64);
        assert_eq!((num(&first, "unix"), num(&first, "cpu"), num(&first, "wall_w")), (Some((hour + 3180) as f64), Some(60.0), Some(100.0)));
        assert!(lines.lines().nth(1).unwrap().contains("\"cpu\":null,\"load1\":2,"), "{lines}");
        let doc = rows(&mut src, &plan, Format::Json);
        let v = json::parse(&doc).unwrap();
        assert_eq!(num(&v, "step"), Some(60.0));
        assert_eq!(v.get("series").and_then(json::Value::as_arr).map(|a| a.len()), Some(2));
        let got = v.get("rows").and_then(json::Value::as_arr).unwrap();
        assert_eq!((got.len(), num(&got[0], "cpu")), (7, Some(60.0)));
        // no rows: still a document
        let empty = export_plan(&src.names, vec!["cpu".into()], hour - 7200, hour - 3600, 60, false).unwrap();
        assert!(json::parse(&rows(&mut src, &empty, Format::Json)).unwrap().get("rows").and_then(json::Value::as_arr).unwrap().is_empty());
    }

    /// `--prom`: each series' newest value, not one that is too old.
    #[cfg(feature = "storage")]
    #[test]
    fn prometheus_text_has_the_newest_values() {
        let (data, hour) = hour_of_data();
        let cfg = local_cfg(&data.0);
        let mut src = Source::open(&cfg, None).unwrap();
        src.info.push_str("host=a\"b\n");
        let t = prometheus(&mut src, None, true, hour + 3599).unwrap();
        assert!(t.contains("\nbedside_series{host=\"a\\\"b\",series=\"load1\",unit=\"\"} 2\n"), "{t}");
        assert!(t.contains("series=\"p.sys\",unit=\"W\"} 100\n") && t.contains("bedside_wall_watts{host=\"a\\\"b\"} 100.0\n"), "{t}");
        assert!(!t.contains("series=\"cpu\"") && !t.contains("c.0"), "cpu has had no value for 6 minutes: {t}");
        assert!(t.ends_with(&format!("}} {}\n", hour + 3599)), "{t}");
        assert!(prometheus(&mut src, None, false, hour + 8000).is_err(), "stale");
        assert!(export(&cfg, None, ExportArgs { format: Format::Prom, ..args(Some("1h")) }).is_err());
    }

    #[test]
    fn times_are_read_strictly_in_every_zone() {
        let now = 1_800_000_000;
        for z in [Zone::Local, Zone::Utc] {
            for bad in ["2026-12-16 8:00", "2026-13-45", "2026-01-01xyz", "2026-02-30", "2026-12-16 08:00x", "", "2026", "x"] {
                let r = parse_time_in(bad, now, &z);
                assert!(r.is_none() || bad == "2026", "{bad}: {r:?}");
            }
            assert_eq!(parse_time_in("2w", now, &z), Some(now - 14 * 86400));
        }
        assert_eq!(parse_time_in("2026-12-16 08:00", now, &Zone::Utc), Some(1_797_408_000));
        let t = parse_time_in("2026-12-16T08:00:05", now, &Zone::Local).unwrap();
        assert_eq!(&Zone::Local.iso(t)[..19], "2026-12-16T08:00:05");
        let e = since_at("2026-12-16 8:00", now, &Zone::Local).unwrap_err();
        assert!(e.contains("2w, 3mo, 1y"), "{e}");
    }

    #[test]
    fn text_from_a_daemon_loses_its_control_characters() {
        assert_eq!(clean_info("host=a\u{1b}[2Jb\r\ncurrency=\u{9b}$\n"), "host=a [2Jb \ncurrency= $\n");
        assert_eq!(clean_names(vec!["cpu".into(), "x\u{1b}]0;y".into()]), ["cpu"]);
    }

    #[test]
    fn an_answer_to_another_query_is_refused() {
        let frame = |start, step, nb: usize, name: &str| RFrame::new(start, step, nb as u32, "raw", vec![series_of(name, 1, &vec![None; nb])]);
        assert!(check_answer(&frame(100, 10, 3, "cpu"), &["cpu"], 100, 125, 10).is_ok());
        for f in [frame(i64::MAX, 10, 3, "cpu"), frame(100, u32::MAX, 3, "cpu"), frame(100, 10, 4, "cpu"), frame(100, 10, 3, "x")] {
            assert!(check_answer(&f, &["cpu"], 100, 125, 10).is_err(), "{f:?}");
        }
        assert!(check_answer(&frame(100, 10, 3, "cpu"), &["cpu", "load1"], 100, 125, 10).is_err());
    }

    #[cfg(feature = "storage")]
    #[test]
    fn export_rows_write_minute_averages_and_wall() {
        let (data, hour) = hour_of_data();
        let cfg = local_cfg(&data.0);
        let mut src = Source::open(&cfg, None).unwrap();
        // the last minutes of cpu data and the minutes without it
        let names = expand_metrics("cpu,load*,nope", &src.names);
        let plan = export_plan(&src.names, names, hour + 3180, hour + 3600, 60, true).unwrap();
        let text = rows(&mut src, &plan, Format::Csv);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "time,unix,cpu,load1,nope,wall_w");
        assert_eq!(lines.len(), 8, "{text}");
        for (i, l) in lines[1..].iter().enumerate() {
            let t = hour + 3180 + 60 * i as i64;
            let (stamp, rest) = l.split_once(',').unwrap();
            assert_eq!(stamp, Zone::Local.iso(t), "ISO 8601 with the offset");
            let cpu = if i == 0 { "60" } else { "" };
            assert_eq!(rest, format!("{t},{cpu},2,,100.0"), "row {i}");
        }
    }

    #[test]
    fn top_parses_at_and_formats_tables_and_json() {
        let z = Zone::Fixed(0);
        let now = z.parse_local("2026-12-16 08:00").unwrap();
        assert_eq!(parse_at_in("03:00", now, &z), z.parse_local("2026-12-16 03:00"));
        assert_eq!(parse_at_in("23:00", now, &z), z.parse_local("2026-12-15 23:00"));

        let s1 = proto::top_procs::TopSnapshot::new(
            now - 120,
            vec![
                proto::top_procs::TopProc::new(10, "alice", "train").with_cpu(95.2).with_mem(512 << 20).with_gpu(80.0),
                proto::top_procs::TopProc::new(20, "postgres", "postgres").with_cpu(5.0).with_mem(2 << 30).with_rd(4096),
            ],
        );
        let s2 = proto::top_procs::TopSnapshot::new(now - 60, vec![proto::top_procs::TopProc::new(10, "alice", "train").with_cpu(55.2).with_mem(512 << 20)]);
        let tbl = format_top_at(&s1, TopSort::Mem, 10, &z);
        assert!(tbl.contains("postgres") && tbl.find("postgres").unwrap() < tbl.find("train").unwrap(), "{tbl}");

        let rng = format_top_range(&[s1.clone(), s2], now - 300, now, TopSort::Cpu, 10, &z);
        assert!(rng.contains("2 snapshots") && rng.contains("train") && rng.contains("95.2%"), "{rng}");

        let js = format_top_json("host", now - 300, now, &[s1]);
        assert!(js.contains("\"snapshots\":[") && js.contains("\"name\":\"train\""), "{js}");

        // range_in uses the passed Zone (`Fixed(3600)`), not Zone::Local.
        let z_plus1 = Zone::Fixed(3600);
        let (rs, _) = range_in(Some("2026-12-16 08:00"), "1h", Some("2026-12-16 09:00"), &z_plus1).unwrap();
        assert_eq!(rs, z_plus1.parse_local("2026-12-16 08:00").unwrap());
    }
}
