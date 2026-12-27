//! `bedside summary` and `bedside export`.
//!
//! Data comes from the daemon (local socket, or `--host` name/address), which
//! includes the open hour; without a daemon the local chunk files and the
//! WAL (the open hour) are read directly.
use crate::config::Config;
use crate::energy::{self, Params};
use crate::proto::{self, Conn, RFrame, RSeries, resp};
use crate::series::{Threshold, threshold_for, unit_suffix};
use crate::store::{self, QueryResult};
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
pub(crate) fn agg_avg_i32(a: &store::Agg) -> i32 {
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
pub(crate) fn query_local_sliced(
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

/// Per-slice bucket cap for [`query_time_sliced_ref`]. For `step = 1` this
/// aligns cleanly to one 1-hour raw chunk (`3,600` buckets), keeping each
/// remote query slice compact in both the daemon (`QueryResult`) and client
/// (`RFrame`) while pipelining hides round-trip latency.
pub(crate) const MAX_SLICE_BUCKETS: usize = 4_096;
/// Per-slice `(series * buckets)` cap so wide multi-series queries stay under
/// ~4 MiB of `Agg`s in the daemon (matching its retained `query_res` cap) and
/// ~2 MiB of `Bucket`s in the client.
const MAX_SLICE_SLOTS: u64 = 102_400;

/// Max buckets per slice for [`query_time_sliced_ref`] given the requested
/// series names: bounded by the wire frame limit, the per-slice slot budget,
/// and [`MAX_SLICE_BUCKETS`].
pub(crate) fn query_slice_buckets(names: &[&str]) -> usize {
    let hdr: u64 = 24 + names.iter().map(|n| 6 + n.len() as u64).sum::<u64>();
    let n = names.len().max(1) as u64;
    let per_bucket = n * 16;
    let budget = (proto::MAX_FRAME as u64).saturating_sub(4096);
    let frame_cap = budget.saturating_sub(hdr) / per_bucket;
    let slot_cap = MAX_SLICE_SLOTS / n;
    // (a bucket of every name a daemon can list fits, unless their names
    // alone fill a frame: then the query says it is too large)
    frame_cap.min(slot_cap).min(MAX_SLICE_BUCKETS as u64).clamp(1, proto::MAX_BUCKETS) as usize
}

/// Byte budget for in-flight pipelined query requests over local IPC (Unix
/// sockets / Windows named pipes): stays under macOS's 8 KiB `AF_UNIX` buffer.
const LOCAL_PIPELINE_REQ_BYTES: usize = 4 * 1024;
/// Byte budget for in-flight pipelined query requests over TCP. Stays below
/// every OS's minimum TCP receive buffer (64 KiB Windows, 128 KiB Linux,
/// 131 KiB macOS) and under one Noise record (`MAX_RECORD_PLAIN = 65519`),
/// so blocking writes cannot deadlock even while the daemon pauses request
/// intake at `MAX_OUT`.
const TCP_PIPELINE_REQ_BYTES: usize = 48 * 1024;
/// Upper bound on concurrent in-flight query slices over TCP.
const MAX_PIPELINE_DEPTH: usize = 64;
/// Conservative response byte budget when the connection is subscribed to live
/// samples: keeps worst-case unread daemon output strictly below `MAX_OUT`
/// (8 MiB, leaving 2 MiB headroom for interleaved `LIVE` frames) so an
/// unmodified daemon's `subscriber_stalled` check cannot drop the link on a
/// slow network.
const SUBSCRIBED_OUT_BUDGET: usize = 6 * 1024 * 1024;
/// Worst-case wire bytes per `(series * bucket)` slot for `COMPACT` history
/// responses (`history_frame` documents up to 23 B/slot for far-apart values).
const SUBSCRIBED_BYTES_PER_SLOT: usize = 24;

fn subscribed_slice_wire_bound(names: &[&str], slice_nb: usize) -> usize {
    let hdr = 28 + names.iter().map(|n| 12 + n.len()).sum::<usize>();
    hdr.saturating_add(names.len().max(1).saturating_mul(slice_nb).saturating_mul(SUBSCRIBED_BYTES_PER_SLOT)).min(proto::MAX_FRAME as usize).max(1)
}

/// Bounded in-flight slice window for [`query_time_sliced_ref`].
fn query_pipeline_depth(is_tcp: bool, encrypted: bool, names: &[&str], slice_nb: usize, subscribed: bool) -> usize {
    // Exact wire size of one `req::QUERY` frame (4 len + 1 ty + 8 start +
    // 8 stop + 4 step + 2 count + sum(2 + name.len())), plus Noise record
    // framing (2 header + 16 Poly1305 tag) per write when encrypted.
    let plain_req_bytes: usize = 27 + names.iter().map(|n| 2 + n.len()).sum::<usize>();
    let wire_req_bytes = plain_req_bytes + if encrypted { 18 } else { 0 };
    let req_budget = if is_tcp { TCP_PIPELINE_REQ_BYTES } else { LOCAL_PIPELINE_REQ_BYTES };
    let max_depth = if is_tcp { MAX_PIPELINE_DEPTH } else { 2 };
    let mut depth = (req_budget / wire_req_bytes.max(1)).clamp(1, max_depth);
    if subscribed {
        let worst_slice_resp = subscribed_slice_wire_bound(names, slice_nb);
        let sub_cap = (SUBSCRIBED_OUT_BUDGET / worst_slice_resp).max(1);
        depth = depth.min(sub_cap);
    }
    depth
}

/// Like [`query_time_sliced`], reusing a single [`RFrame`] across slices to
/// avoid repeated multi-MiB bucket/secs allocations and page faults.
pub(crate) fn query_time_sliced_ref(
    src: &mut Source,
    names: &[&str],
    start: i64,
    end: i64,
    step: u32,
    mut on_slice: impl FnMut(&RFrame) -> io::Result<()>,
) -> io::Result<()> {
    if names.is_empty() || end <= start {
        return Ok(());
    }
    let slice_nb = query_slice_buckets(names);
    if src.conn.is_none() {
        query_local_sliced(src, names, start, end, step, slice_nb, |res| on_slice(&RFrame::from_result(res)))?;
        return Ok(());
    }
    let step64 = step.max(1) as i64;
    let nb = (end - start + step64 - 1).div_euclid(step64) as usize;
    let chunk_secs: i64 = if step < 60 {
        3600
    } else if step < 900 {
        86400
    } else {
        7 * 86400
    };
    let ranges: Vec<(i64, i64)> = slices(start, nb, step64, slice_nb, chunk_secs)
        .into_iter()
        .map(|(i0, cnt)| {
            let s0 = start + i0 as i64 * step64;
            (s0, (s0 + cnt as i64 * step64).min(end))
        })
        .collect();
    // Over a live daemon connection, keep a bounded sliding window of requests
    // in flight so WAN RTT is hidden while keeping queued request bytes under
    // TCP socket buffers and subscribed response bytes strictly below daemon
    // `MAX_OUT`.
    if let Some(cn) = &src.conn {
        let is_tcp = cn.stream().is_tcp();
        let encrypted = cn.is_encrypted();
        let subscribed = src.subscribed;
        let mut depth = query_pipeline_depth(is_tcp, encrypted, names, slice_nb, subscribed).min(ranges.len());
        let mut frame = RFrame::new(0, 1, 0, "", Vec::new());

        src.send_queries(names, &ranges[..depth], step)?;
        let mut next_send = depth;

        for (k, &(s0, s1)) in ranges.iter().enumerate() {
            let wire_bytes = src.recv_query_into(names, s0, s1, step, &mut frame)?;
            if subscribed && wire_bytes > 0 {
                // Only tighten if an observed reply exceeds the static bound;
                // never open depth past the worst-case subscribed cap after
                // seeing sparse slices, or dense follow-up slices could push
                // daemon `Client::out` past `MAX_OUT`.
                let cap = (SUBSCRIBED_OUT_BUDGET / wire_bytes).max(1);
                depth = depth.min(cap).min(ranges.len());
            }
            let want_send = (k + 1 + depth).min(ranges.len());
            if next_send < want_send {
                src.send_queries(names, &ranges[next_send..want_send], step)?;
                next_send = want_send;
            }
            on_slice(&frame)?;
        }
        return Ok(());
    }
    for (s0, s1) in ranges {
        let f = src.query(names, s0, s1, step)?;
        on_slice(&f)?;
    }
    Ok(())
}

mod export;
mod source;
mod summary;
mod val_store;
mod views;

pub use export::*;
pub(crate) use export::{push_2d, push_4d, push_i64, push_scaled};
pub(crate) use source::HistoryFloor;
pub use source::Source;
use source::host_of;
pub use summary::*;
pub use views::*;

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
        assert!(ports_table(&l).contains("withheld"));
    }
}

#[cfg(test)]
mod tests {
    use super::source::{check_answer, clean_info, clean_names, remote_interval, whole_slots};
    use super::*;
    #[test]
    fn pick_step_rules() {
        assert_eq!(pick_step(1, 3600, 50_000), 1);
        assert_eq!(pick_step(1, 7 * 86400, 50_000), 13);
        assert_eq!(pick_step(1, 60 * 86400, 50_000), 120);
        assert_eq!(pick_step(2, 3 * 86400, 100_000), 4);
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

    fn test_summary_acc(step: u32) -> SummaryAcc<'static> {
        let names: Vec<String> = ["cpu", "p.sys"].map(String::from).to_vec();
        SummaryAcc {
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
            step,
            hour_of: &|_| 0,
        }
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
        let mut acc = test_summary_acc(1);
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
        let mut acc = test_summary_acc(60);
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
            for info in ["host=new\nproto=4\ncaps=events,names\n", "host=old\nproto=4\n"] {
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
        assert_eq!(serve.join().unwrap(), ["air", "ais"]);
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
            for bad in ["2026-12-16 8:00", "2026-13-45", "2026-01-01xyz", "2026-02-30", "2026-12-16 08:00x", "", "x"] {
                assert_eq!(parse_time_in(bad, now, &z), None, "{bad}");
            }
            assert_eq!(parse_time_in("2026", now, &z), Some(now - 2026));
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

    #[test]
    fn query_slice_buckets_respects_caps() {
        assert_eq!(query_slice_buckets(&["cpu"]), MAX_SLICE_BUCKETS);
        let show_24: Vec<String> = (0..24).map(|i| format!("s{i}")).collect();
        let show_refs: Vec<&str> = show_24.iter().map(String::as_str).collect();
        let sb = query_slice_buckets(&show_refs);
        assert!((3_600..=MAX_SLICE_BUCKETS).contains(&sb), "show slice {sb} should align to 1h raw chunk");
        assert!(sb as u64 * show_refs.len() as u64 <= MAX_SLICE_SLOTS);
        let wide_100: Vec<String> = (0..100).map(|i| format!("series.{i}")).collect();
        let wide_refs: Vec<&str> = wide_100.iter().map(String::as_str).collect();
        let wb = query_slice_buckets(&wide_refs);
        assert!((1..=1_024).contains(&wb), "wide slice {wb}");
        assert!(wb as u64 * wide_refs.len() as u64 <= MAX_SLICE_SLOTS);
    }

    #[cfg(feature = "storage")]
    #[test]
    fn query_time_sliced_ref_respects_slice_cap_and_matches_single_query() {
        let data = crate::store::TmpDir::new("report-slice-cap");
        let cfg = local_cfg(&data.0);
        let now = sys::now();
        let t0 = now - now.rem_euclid(3600) - 4 * 3600;
        let mut scratch = crate::codec::Scratch::new();
        let dir = store::tier_dir(&data.0, "raw");
        sys::mkdirp(&dir).unwrap();
        for h in 0..3 {
            let cpu: Vec<i64> = (0..3600).map(|i| (h * 3600 + i) % 1000).collect();
            let load: Vec<i64> = (0..3600).map(|i| 100 + ((h * 17 + i) % 50)).collect();
            let hour = store::Hour {
                start: t0 + h * 3600,
                interval: 1,
                series: vec![
                    store::OwnedSeries { name: "cpu".into(), scale: 10, vals: cpu },
                    store::OwnedSeries { name: "load1".into(), scale: 100, vals: load },
                ],
            };
            std::fs::write(dir.join(store::chunk_name(hour.start)), hour.encode(&mut scratch).unwrap()).unwrap();
        }
        let mut src = Source::open(&cfg, None).unwrap();
        let names = ["cpu", "load1"];
        let full = src.query(&names, t0, t0 + 3 * 3600, 1).unwrap();
        let mut slice_lens = Vec::new();
        let mut sliced_cpu = Vec::new();
        let mut sliced_load = Vec::new();
        query_time_sliced_ref(&mut src, &names, t0, t0 + 3 * 3600, 1, |f| {
            slice_lens.push(f.nb as usize);
            assert!((f.nb as usize) <= MAX_SLICE_BUCKETS);
            sliced_cpu.extend_from_slice(&f.series[0].buckets);
            sliced_load.extend_from_slice(&f.series[1].buckets);
            Ok(())
        })
        .unwrap();
        assert_eq!(slice_lens, vec![3600, 3600, 3600]);
        assert_eq!(sliced_cpu, full.series[0].buckets);
        assert_eq!(sliced_load, full.series[1].buckets);
    }

    #[test]
    fn expand_metrics_and_source_metrics_high_series_order_and_dedup() {
        let mut names = vec!["cpu".to_string(), "mem.used".to_string()];
        for i in 0..5_000 {
            names.push(format!("cg.pod-{i:05}.cpu"));
        }
        let spec = "cg.pod-00010.cpu, cpu, cg.pod-0001*, *, cpu, cg.pod-00001.cpu, extra.series";
        let got = expand_metrics(spec, &names);
        assert_eq!(got.len(), names.len() + 1);
        // Exact first-seen order: literal cg.pod-00010.cpu, then cpu, then cg.pod-00011..00019, then mem.used, cg.pod-00000..
        assert_eq!(got[0], "cg.pod-00010.cpu");
        assert_eq!(got[1], "cpu");
        assert_eq!(got[2], "cg.pod-00011.cpu");
        assert_eq!(got[10], "cg.pod-00019.cpu");
        assert_eq!(got[11], "mem.used");
        assert_eq!(got[12], "cg.pod-00000.cpu");
        assert_eq!(got.last().map(String::as_str), Some("extra.series"));
        // Verify uniqueness
        let uniq: std::collections::HashSet<&str> = got.iter().map(String::as_str).collect();
        assert_eq!(uniq.len(), got.len());

        // Exercise Source::metrics across 5,000+ series (glob-only, literal+glob, and missing literal)
        let data = crate::store::TmpDir::new("report-metrics-5k");
        let cfg = local_cfg(&data.0);
        let mut src = Source::open_unlisted(&cfg, None).unwrap();
        src.names = names.clone();
        let all = src.metrics("*", 1000, 2000).unwrap();
        assert_eq!(all, names);
        let mixed = src.metrics("cg.pod-00042.cpu,cpu,*", 1000, 2000).unwrap();
        assert_eq!(mixed.len(), names.len());
        assert_eq!(mixed[0], "cg.pod-00042.cpu");
        assert_eq!(mixed[1], "cpu");
        assert_eq!(mixed[2], "mem.used");
        #[cfg(feature = "storage")]
        assert!(src.metrics("cpu,definitely.missing", 1000, 2000).is_err());
    }

    #[cfg(feature = "storage")]
    #[test]
    fn open_unlisted_defers_local_names_until_list_live() {
        let (data, hour) = hour_of_data();
        let cfg = local_cfg(&data.0);
        let mut src = Source::open_unlisted(&cfg, None).unwrap();
        assert!(src.names.is_empty(), "open_unlisted should not eagerly scan chunks");
        src.list_live().unwrap();
        assert_eq!(src.names, Source::open(&cfg, None).unwrap().names);

        // Empty range in list_recorded falls back to list_live and populates local names
        let mut src2 = Source::open_unlisted(&cfg, None).unwrap();
        src2.list_recorded(hour - 86400, hour - 80000).unwrap();
        assert_eq!(src2.names, src.names);
    }

    #[test]
    fn query_pipeline_depth_bounds_request_and_subscribed_budgets() {
        let one = ["cpu"];
        assert_eq!(query_pipeline_depth(false, false, &one, 3600, false), 2);
        assert_eq!(query_pipeline_depth(false, true, &one, 3600, true), 2);
        assert_eq!(query_pipeline_depth(true, false, &one, 3600, false), MAX_PIPELINE_DEPTH);
        assert_eq!(query_pipeline_depth(true, true, &one, 3600, false), MAX_PIPELINE_DEPTH);

        // Wide 150-series encrypted query stays within TCP_PIPELINE_REQ_BYTES.
        let wide150: Vec<String> = (0..150).map(|i| format!("series.{i:03}")).collect();
        let wide150_refs: Vec<&str> = wide150.iter().map(String::as_str).collect();
        let d150 = query_pipeline_depth(true, true, &wide150_refs, query_slice_buckets(&wide150_refs), false);
        let req150 = 27 + wide150_refs.iter().map(|n| 2 + n.len()).sum::<usize>() + 18;
        assert!((16..=MAX_PIPELINE_DEPTH).contains(&d150), "d150={d150}");
        assert!(d150 * req150 <= TCP_PIPELINE_REQ_BYTES, "in-flight {} > {}", d150 * req150, TCP_PIPELINE_REQ_BYTES);

        // Extreme request > TCP_PIPELINE_REQ_BYTES drops cleanly to depth 1.
        let huge: Vec<String> = (0..5000).map(|i| format!("metric.long.{i:05}")).collect();
        let huge_refs: Vec<&str> = huge.iter().map(String::as_str).collect();
        assert_eq!(query_pipeline_depth(true, true, &huge_refs, 1, false), 1);

        // Request in (24 KiB, 48 KiB] stays at depth 1 over TCP so total in-flight
        // bytes never exceed TCP_PIPELINE_REQ_BYTES (48 KiB) or one Noise record.
        let mid_tcp: Vec<String> = (0..1800).map(|i| format!("metric.long.{i:05}")).collect();
        let mid_tcp_refs: Vec<&str> = mid_tcp.iter().map(String::as_str).collect();
        let mid_req = 27 + mid_tcp_refs.iter().map(|n| 2 + n.len()).sum::<usize>() + 18;
        assert!(mid_req > TCP_PIPELINE_REQ_BYTES / 2 && mid_req <= TCP_PIPELINE_REQ_BYTES, "mid_req={mid_req}");
        assert_eq!(query_pipeline_depth(true, true, &mid_tcp_refs, 1, false), 1);

        // Wide local IPC request (> 2 KiB) drops to depth 1 for 8 KiB macOS AF_UNIX.
        let wide_local: Vec<String> = (0..200).map(|i| format!("series.local.{i:03}")).collect();
        let wide_local_refs: Vec<&str> = wide_local.iter().map(String::as_str).collect();
        assert_eq!(query_pipeline_depth(false, false, &wide_local_refs, 1, false), 1);

        // Subscribed local & TCP queries cap depth to 1 when one worst-case slice
        // exceeds half of SUBSCRIBED_OUT_BUDGET.
        let show24: Vec<String> = (0..24).map(|i| format!("s{i}")).collect();
        let show24_refs: Vec<&str> = show24.iter().map(String::as_str).collect();
        let d_sub = query_pipeline_depth(true, true, &show24_refs, 3600, true);
        assert!((2..=8).contains(&d_sub), "d_sub={d_sub}");
        assert_eq!(query_pipeline_depth(false, false, &show24_refs, 16_000, true), 1);
        assert_eq!(query_pipeline_depth(true, false, &show24_refs, 16_000, true), 1);
    }

    /// `Source::open` pipelines `INFO` + `SUBSCRIBE` over a single connection
    /// (never reconnecting), skips interleaved `LIVE` frames, and `slot()`
    /// avoids probe RPCs on live-only (`storage=memory`) daemons.
    #[cfg(unix)]
    #[test]
    fn source_open_uses_single_connection_and_skips_live_frames() {
        use std::io::Read;
        let dir = crate::store::TmpDir::new("report-single-conn");
        let sock = std::path::PathBuf::from(format!("/tmp/bs-sc-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let serve = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            loop {
                let mut head = [0u8; 5];
                if c.read_exact(&mut head).is_err() {
                    break;
                }
                let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize - 1;
                let mut p = vec![0u8; len];
                c.read_exact(&mut p).unwrap();
                seen.push(head[4]);
                let mut b = Vec::new();
                match head[4] {
                    proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                    proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=live-only\nproto=4\ninterval=2\nstorage=memory\n"),
                    proto::req::SUBSCRIBE => {
                        proto::frame(&mut b, resp::DIRECTORY, b"\x01\0\0\0\x01\0\x03\0cpu\x0a\0\0\0");
                        proto::live_frame(&mut b, 1_700_000_000_000, [123i32].into_iter());
                    }
                    proto::req::QUERY => {
                        // Inject another LIVE frame immediately before the COMPACT answer.
                        proto::live_frame(&mut b, 1_700_000_002_000, [456i32].into_iter());
                        let q = proto::decode_query(&p).unwrap();
                        let names: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                        let mut res = QueryResult::new(&names, q.start, q.stop, q.step.max(1), "raw");
                        res.series[0].scale = 10;
                        res.series[0].aggs[0].add_raw(350);
                        res.series[0].aggs[0].add_secs(2);
                        proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                    }
                    other => panic!("unexpected req {other}"),
                }
                c.write_all(&b).unwrap();
            }
            seen
        });

        let cfg = Config { socket: sock.to_string_lossy().into_owned(), ..local_cfg(&dir.0) };
        let mut src = Source::open(&cfg, None).unwrap();
        assert_eq!(src.label, "live-only");
        assert_eq!(src.interval, 2);
        assert_eq!(src.names, ["cpu"]);
        // Live-only (`storage=memory`) answers `slot()` without a probe RPC.
        assert_eq!(src.slot(1_700_000_000, 2).unwrap(), 2);
        let f = src.query(&["cpu"], 1_700_000_000, 1_700_000_002, 2).unwrap();
        assert_eq!(f.series[0].buckets[0].avg, 350);
        drop(src);
        let _ = std::fs::remove_file(&sock);
        assert_eq!(serve.join().unwrap(), [proto::auth::req::HELLO, proto::req::INFO, proto::req::SUBSCRIBE, proto::req::QUERY]);
    }

    /// Multi-slice `query_time_sliced_ref` pipelines >2 requests in flight over
    /// TCP, preserves exact slice order and values across 60 slices, and works
    /// on both unsubscribed and subscribed (interleaved `L` frames) connections.
    #[cfg(feature = "net")]
    #[test]
    fn query_time_sliced_ref_pipelines_over_tcp_and_preserves_order() {
        use std::io::Read;
        use std::net::TcpListener;
        use std::time::Duration;

        let t0: i64 = 1_790_000_000 - (1_790_000_000 % 3600);
        let n_slices: usize = 60;
        let t1 = t0 + n_slices as i64 * 3600;
        let names = ["cpu", "load1"];

        for subscribe in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let serve = std::thread::spawn(move || {
                let (mut c, _) = listener.accept().unwrap();
                let _ = c.set_nodelay(true);
                let mut pending = Vec::new();
                let mut rbuf = vec![0u8; 65536];
                let mut max_queued_queries = 0usize;
                let mut answered = 0usize;
                loop {
                    let n = match c.read(&mut rbuf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    pending.extend_from_slice(&rbuf[..n]);
                    // Wait briefly on the first query batch so pipelined frames
                    // arrive together before we answer slice 0.
                    if answered == 0 && pending.iter().filter(|&&b| b == proto::req::QUERY).count() >= 1 {
                        std::thread::sleep(Duration::from_millis(10));
                        let _ = c.set_nonblocking(true);
                        while let Ok(k) = c.read(&mut rbuf) {
                            if k == 0 {
                                break;
                            }
                            pending.extend_from_slice(&rbuf[..k]);
                        }
                        let _ = c.set_nonblocking(false);
                    }
                    // Count complete QUERY frames buffered right now.
                    let mut scan = 0usize;
                    let mut queued_q = 0usize;
                    while let Ok(Some(sz)) = proto::frame_size(&pending[scan..], proto::MAX_REQUEST as usize) {
                        if pending[scan + 4] == proto::req::QUERY {
                            queued_q += 1;
                        }
                        scan += sz;
                    }
                    max_queued_queries = max_queued_queries.max(queued_q);

                    let mut pos = 0usize;
                    let mut out = Vec::new();
                    while let Ok(Some(sz)) = proto::frame_size(&pending[pos..], proto::MAX_REQUEST as usize) {
                        let ty = pending[pos + 4];
                        let p = &pending[pos + 5..pos + sz];
                        pos += sz;
                        match ty {
                            proto::auth::req::HELLO => proto::auth::challenge_frame(&mut out, proto::auth::Mode::Off, None),
                            proto::req::INFO => proto::frame(&mut out, resp::INFO, b"host=pipe\nproto=4\ninterval=1\ncaps=names\n"),
                            proto::req::SUBSCRIBE => {
                                proto::frame(&mut out, resp::DIRECTORY, b"\x01\0\0\0\x02\0\x03\0cpu\x0a\0\0\0\x05\0load1\x64\0\0\0");
                                proto::live_frame(&mut out, t0 * 1000, [10i32, 20i32].into_iter());
                            }
                            proto::req::QUERY => {
                                if subscribe && answered.is_multiple_of(5) {
                                    proto::live_frame(&mut out, (t0 + answered as i64) * 1000, [99i32, 88i32].into_iter());
                                }
                                let q = proto::decode_query(p).unwrap();
                                let qnames: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                                let mut res = QueryResult::new(&qnames, q.start, q.stop, q.step.max(1), "raw");
                                res.series[0].scale = 10;
                                res.series[1].scale = 100;
                                let slice_id = ((q.start - t0) / 3600) as i64;
                                // Populate deterministic values at first and last bucket of each slice.
                                let last_i = res.nb - 1;
                                res.series[0].aggs[0].add_raw(slice_id * 10 + 1);
                                res.series[0].aggs[0].add_secs(1);
                                res.series[0].aggs[last_i].add_raw(slice_id * 10 + 9);
                                res.series[0].aggs[last_i].add_secs(1);
                                res.series[1].aggs[0].add_raw(slice_id * 100 + 7);
                                res.series[1].aggs[0].add_secs(1);
                                proto::history_frame(&mut out, &res, Some(&q.names)).unwrap();
                                answered += 1;
                            }
                            other => panic!("unexpected req {other}"),
                        }
                    }
                    if pos > 0 {
                        pending.drain(..pos);
                    }
                    if !out.is_empty() && c.write_all(&out).is_err() {
                        break;
                    }
                }
                (answered, max_queued_queries)
            });

            let dir = crate::store::TmpDir::new("report-pipe-tcp");
            let cfg = local_cfg(&dir.0);
            let mut src = if subscribe { Source::open(&cfg, Some(&addr)).unwrap() } else { Source::open_unlisted(&cfg, Some(&addr)).unwrap() };
            let mut got_slices = 0usize;
            query_time_sliced_ref(&mut src, &names, t0, t1, 1, |f| {
                let expect_start = t0 + got_slices as i64 * 3600;
                assert_eq!((f.start, f.nb), (expect_start, 3600));
                assert_eq!(f.series[0].buckets[0].avg, (got_slices as i32) * 10 + 1);
                assert_eq!(f.series[0].buckets[3599].avg, (got_slices as i32) * 10 + 9);
                assert_eq!(f.series[1].buckets[0].avg, (got_slices as i32) * 100 + 7);
                got_slices += 1;
                Ok(())
            })
            .unwrap();
            drop(src);
            let (answered, max_queued) = serve.join().unwrap();
            assert_eq!((got_slices, answered), (n_slices, n_slices));
            assert!(max_queued > 2, "expected pipeline depth > 2 (subscribe={subscribe}), saw max_queued={max_queued}");
        }
    }

    /// Pipelined TCP queries fail cleanly without hanging on mid-stream TCP
    /// drops, mid-stream daemon error frames, or early callback errors.
    #[cfg(feature = "net")]
    #[test]
    fn query_time_sliced_ref_errors_cleanly_on_mid_stream_drop_and_server_err() {
        use std::io::Read;
        use std::net::TcpListener;

        let t0: i64 = 1_790_000_000 - (1_790_000_000 % 3600);
        let t1 = t0 + 20 * 3600;
        let names = ["cpu"];

        #[derive(Clone, Copy)]
        enum Fault {
            DropAfter3,
            ErrAfter2,
            None,
        }

        let run = |fault: Fault, client_stop_at: Option<usize>| -> io::Result<usize> {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let serve = std::thread::spawn(move || {
                let (mut c, _) = listener.accept().unwrap();
                let mut qcount = 0usize;
                loop {
                    let mut head = [0u8; 5];
                    if c.read_exact(&mut head).is_err() {
                        break;
                    }
                    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize - 1;
                    let mut p = vec![0u8; len];
                    if c.read_exact(&mut p).is_err() {
                        break;
                    }
                    let mut b = Vec::new();
                    match head[4] {
                        proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                        proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=fault\nproto=4\ninterval=1\n"),
                        proto::req::QUERY => {
                            qcount += 1;
                            if matches!(fault, Fault::DropAfter3) && qcount == 4 {
                                // Abruptly drop TCP mid-stream.
                                drop(c);
                                return;
                            }
                            if matches!(fault, Fault::ErrAfter2) && qcount == 3 {
                                proto::frame(&mut b, resp::ERR, proto::err::TOO_LARGE.as_bytes());
                                let _ = c.write_all(&b);
                                return;
                            }
                            let q = proto::decode_query(&p).unwrap();
                            let qnames: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                            let res = QueryResult::new(&qnames, q.start, q.stop, q.step.max(1), "raw");
                            proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                        }
                        _ => {}
                    }
                    if c.write_all(&b).is_err() {
                        break;
                    }
                }
            });
            let dir = crate::store::TmpDir::new("report-pipe-fault");
            let cfg = local_cfg(&dir.0);
            let mut src = Source::open_unlisted(&cfg, Some(&addr)).unwrap();
            let mut got = 0usize;
            let res = query_time_sliced_ref(&mut src, &names, t0, t1, 1, |_| {
                got += 1;
                if client_stop_at == Some(got) {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stop"));
                }
                Ok(())
            });
            drop(src);
            serve.join().unwrap();
            res.map(|()| got)
        };

        assert!(run(Fault::DropAfter3, None).is_err());
        assert!(run(Fault::ErrAfter2, None).is_err());
        let e = run(Fault::None, Some(2)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
    }

    /// `Source::grid` avoids redundant tier probe RPCs when the step is already
    /// aligned to all tiers (`900 s`) or once the coarsest `15m` tier is hit.
    #[cfg(feature = "net")]
    #[test]
    fn source_grid_skips_redundant_tier_probes_over_tcp() {
        use std::io::Read;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let serve = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let mut queries = 0usize;
            loop {
                let mut head = [0u8; 5];
                if c.read_exact(&mut head).is_err() {
                    break;
                }
                let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize - 1;
                let mut p = vec![0u8; len];
                if c.read_exact(&mut p).is_err() {
                    break;
                }
                let mut b = Vec::new();
                match head[4] {
                    proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                    proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=grid\nproto=4\ninterval=1\n"),
                    proto::req::QUERY => {
                        queries += 1;
                        let q = proto::decode_query(&p).unwrap();
                        let qnames: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                        let res = QueryResult::new(&qnames, q.start, q.stop, q.step.max(1), "15m");
                        proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                    }
                    other => panic!("unexpected req {other}"),
                }
                c.write_all(&b).unwrap();
            }
            queries
        });

        let dir = crate::store::TmpDir::new("report-grid-tcp");
        let cfg = local_cfg(&dir.0);
        let mut src = Source::open_unlisted(&cfg, Some(&addr)).unwrap();
        // Already aligned to 900s: 0 probe RPCs.
        assert_eq!(src.grid(1_790_000_000, 900).unwrap().1, 900);
        assert_eq!(src.grid(1_790_000_000, 1800).unwrap().1, 1800);
        // Step 60s hits `15m` (900s): resolves in 1 probe RPC instead of 2.
        assert_eq!(src.grid(1_790_000_000, 60).unwrap().1, 900);
        drop(src);
        assert_eq!(serve.join().unwrap(), 1);
    }

    /// On a subscribed TCP connection, a sparse initial slice (e.g. a single
    /// sample) must NEVER widen pipeline depth past the worst-case `MAX_OUT`
    /// budget, otherwise subsequent dense slices would trigger daemon
    /// `subscriber_stalled` disconnect.
    #[cfg(feature = "net")]
    #[test]
    fn query_time_sliced_ref_subscribed_stays_bounded_after_sparse_slice() {
        use std::io::Read;
        use std::net::TcpListener;
        use std::time::Duration;

        let t0: i64 = 1_790_000_000 - (1_790_000_000 % 3600);
        let n_slices: usize = 16;
        let t1 = t0 + n_slices as i64 * 3600;
        let names_owned: Vec<String> = (0..24).map(|i| format!("s{i:02}")).collect();
        let names: Vec<&str> = names_owned.iter().map(String::as_str).collect();
        let slice_nb = query_slice_buckets(&names);
        let max_allowed = query_pipeline_depth(true, false, &names, slice_nb, true);
        let worst_slice = subscribed_slice_wire_bound(&names, slice_nb);
        assert!(max_allowed * worst_slice <= SUBSCRIBED_OUT_BUDGET, "max_allowed={max_allowed} worst_slice={worst_slice}");
        assert!(max_allowed <= 8, "expected tight cap for 24 series, got {max_allowed}");

        let mut dir_payload = Vec::new();
        dir_payload.extend_from_slice(&1u32.to_le_bytes());
        dir_payload.extend_from_slice(&(names.len() as u16).to_le_bytes());
        for nm in &names {
            dir_payload.extend_from_slice(&(nm.len() as u16).to_le_bytes());
            dir_payload.extend_from_slice(nm.as_bytes());
            dir_payload.extend_from_slice(&10u32.to_le_bytes());
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let serve = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let _ = c.set_nodelay(true);
            let mut pending = Vec::new();
            let mut rbuf = vec![0u8; 65536];
            let mut max_in_flight = 0usize;
            let mut answered = 0usize;
            loop {
                if proto::frame_size(&pending, proto::MAX_REQUEST as usize).ok().flatten().is_none() {
                    let n = match c.read(&mut rbuf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    pending.extend_from_slice(&rbuf[..n]);
                }
                // Give the client a chance to push any burst after slice 0 (sparse),
                // and drain any additional pipelined queries already on the socket.
                if answered == 1 {
                    std::thread::sleep(Duration::from_millis(15));
                }
                let _ = c.set_nonblocking(true);
                while let Ok(k) = c.read(&mut rbuf) {
                    if k == 0 {
                        break;
                    }
                    pending.extend_from_slice(&rbuf[..k]);
                }
                let _ = c.set_nonblocking(false);
                let mut scan = 0usize;
                let mut queued_q = 0usize;
                while let Ok(Some(sz)) = proto::frame_size(&pending[scan..], proto::MAX_REQUEST as usize) {
                    if pending[scan + 4] == proto::req::QUERY {
                        queued_q += 1;
                    }
                    scan += sz;
                }
                max_in_flight = max_in_flight.max(queued_q);

                // Answer at most one QUERY per loop iteration so in-flight bursts accumulate.
                let mut pos = 0usize;
                let mut out = Vec::new();
                while let Ok(Some(sz)) = proto::frame_size(&pending[pos..], proto::MAX_REQUEST as usize) {
                    let ty = pending[pos + 4];
                    let p = &pending[pos + 5..pos + sz];
                    pos += sz;
                    match ty {
                        proto::auth::req::HELLO => proto::auth::challenge_frame(&mut out, proto::auth::Mode::Off, None),
                        proto::req::INFO => proto::frame(&mut out, resp::INFO, b"host=sub\nproto=4\ninterval=1\n"),
                        proto::req::SUBSCRIBE => proto::frame(&mut out, resp::DIRECTORY, &dir_payload),
                        proto::req::QUERY => {
                            let q = proto::decode_query(p).unwrap();
                            let qnames: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                            let mut res = QueryResult::new(&qnames, q.start, q.stop, q.step.max(1), "raw");
                            for s in &mut res.series {
                                s.scale = 10;
                            }
                            if answered == 0 {
                                // Single sparse sample in slice 0 (used to flip saw_data=true and jump depth to 64).
                                res.series[0].aggs[0].add_raw(42);
                                res.series[0].aggs[0].add_secs(1);
                            } else {
                                // Subsequent slices are dense.
                                for (si, s) in res.series.iter_mut().enumerate() {
                                    for (bi, a) in s.aggs.iter_mut().enumerate() {
                                        a.add_raw(((si + bi) % 1000) as i64);
                                        a.add_secs(1);
                                    }
                                }
                            }
                            proto::history_frame(&mut out, &res, Some(&q.names)).unwrap();
                            answered += 1;
                            break;
                        }
                        other => panic!("unexpected req {other}"),
                    }
                }
                if pos > 0 {
                    pending.drain(..pos);
                }
                if !out.is_empty() && c.write_all(&out).is_err() {
                    break;
                }
            }
            (answered, max_in_flight)
        });

        let dir = crate::store::TmpDir::new("report-sub-bound");
        let cfg = local_cfg(&dir.0);
        let mut src = Source::open(&cfg, Some(&addr)).unwrap();
        assert!(src.subscribed);
        let mut got = 0usize;
        query_time_sliced_ref(&mut src, &names, t0, t1, 1, |_| {
            got += 1;
            Ok(())
        })
        .unwrap();
        drop(src);
        let (answered, max_in_flight) = serve.join().unwrap();
        assert_eq!((got, answered), (n_slices, n_slices));
        assert!(max_in_flight <= max_allowed, "subscribed pipeline burst {max_in_flight} exceeded cap {max_allowed}");
    }

    /// `Source::open_subscribed` and `Source::reconnect_subscribed` keep a
    /// single subscribed connection (`INFO` + `SUBSCRIBE`), populate `live_dir`,
    /// and buffer interleaved `LIVE` frames received during `QUERY` calls.
    #[cfg(unix)]
    #[test]
    fn source_open_subscribed_and_reconnect_preserve_live_frames() {
        use std::io::Read;
        let dir = crate::store::TmpDir::new("report-sub");
        let sock = std::path::PathBuf::from(format!("/tmp/bs-sub-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let serve = std::thread::spawn(move || {
            let mut per_conn = Vec::new();
            for _ in 0..2 {
                let (mut c, _) = listener.accept().unwrap();
                let mut seen = Vec::new();
                loop {
                    let mut head = [0u8; 5];
                    if c.read_exact(&mut head).is_err() {
                        break;
                    }
                    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize - 1;
                    let mut p = vec![0u8; len];
                    c.read_exact(&mut p).unwrap();
                    seen.push(head[4]);
                    let mut b = Vec::new();
                    match head[4] {
                        proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                        proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=sub\nproto=4\ninterval=1\n"),
                        proto::req::SUBSCRIBE => proto::frame(&mut b, resp::DIRECTORY, b"\x01\0\0\0\x01\0\x03\0cpu\x0a\0\0\0"),
                        proto::req::QUERY => {
                            let q = proto::decode_query(&p).unwrap();
                            let qnames: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                            let res = QueryResult::new(&qnames, q.start, q.stop, q.step.max(1), "raw");
                            proto::live_frame(&mut b, 1_700_000_000_000, [123].into_iter());
                            proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                        }
                        other => panic!("unexpected req {other}"),
                    }
                    c.write_all(&b).unwrap();
                }
                per_conn.push(seen);
            }
            per_conn
        });

        let cfg = Config { socket: sock.to_string_lossy().into_owned(), ..local_cfg(&dir.0) };
        let mut src = Source::open_subscribed(&cfg, None).unwrap();
        assert!(src.subscribed);
        assert_eq!(src.names, ["cpu"]);
        assert!(src.live_dir.is_some());
        let _ = src.query(&["cpu"], 1_700_000_000, 1_700_000_001, 1).unwrap();
        assert_eq!(src.pending_frames.len(), 1);
        assert_eq!(src.pending_frames[0].0, resp::LIVE);
        drop(src);

        let mut src2 = Source::reconnect_subscribed(&cfg, None).unwrap();
        assert!(src2.subscribed);
        assert_eq!(src2.names, ["cpu"]);
        assert!(src2.live_dir.is_some());
        let _ = src2.query(&["cpu"], 1_700_000_000, 1_700_000_001, 1).unwrap();
        assert_eq!(src2.pending_frames.len(), 1);
        assert_eq!(src2.pending_frames[0].0, resp::LIVE);
        drop(src2);

        let _ = std::fs::remove_file(&sock);
        let conns = serve.join().unwrap();
        assert_eq!(
            conns,
            vec![
                vec![proto::auth::req::HELLO, proto::req::INFO, proto::req::SUBSCRIBE, proto::req::QUERY],
                vec![proto::auth::req::HELLO, proto::req::INFO, proto::req::SUBSCRIBE, proto::req::QUERY],
            ]
        );
    }

    #[cfg(feature = "storage")]
    #[test]
    fn local_names_dedup_preserves_first_seen_order_at_scale() {
        let data = crate::store::TmpDir::new("report-local-names-scale");
        let dir = store::tier_dir(&data.0, "raw");
        sys::mkdirp(&dir).unwrap();
        let mut scratch = crate::codec::Scratch::new();
        let hour = 1_800_000_000;

        let write_raw = |start: i64, names: &[String], scratch: &mut crate::codec::Scratch| {
            let h =
                store::Hour { start, interval: 1, series: names.iter().map(|n| store::OwnedSeries { name: n.clone(), scale: 10, vals: vec![1] }).collect() };
            std::fs::write(dir.join(store::chunk_name(start)), h.encode(scratch).unwrap()).unwrap();
        };

        let shared: Vec<String> = (0..5_000).map(|i| format!("m.{i:04}")).collect();
        let mut h0 = vec!["first.newest".to_string(), "tok.cost".to_string()];
        h0.extend(shared.iter().cloned());
        let mut h1 = shared.clone();
        h1.push("second.chunk".into());
        let mut h2 = shared.clone();
        h2.push("third.chunk".into());
        let h3 = vec!["ignored.fourth".to_string()];

        write_raw(hour - 3 * 3600, &h3, &mut scratch);
        write_raw(hour - 2 * 3600, &h2, &mut scratch);
        write_raw(hour - 3600, &h1, &mut scratch);
        write_raw(hour, &h0, &mut scratch);

        let mut reg = crate::series::Registry::new();
        reg.add("m.0000", 10);
        reg.add("wal.only", 1);

        let got = source::local_names(&data.0, Some(&reg));
        let mut expected = Vec::with_capacity(5_004);
        expected.push("first.newest".to_string());
        expected.extend(shared);
        expected.push("second.chunk".to_string());
        expected.push("third.chunk".to_string());
        expected.push("wal.only".to_string());
        assert_eq!(got, expected);
    }

    #[cfg(feature = "collector")]
    #[test]
    fn open_unlisted_is_lazy_on_offline_sources() {
        let data = crate::store::TmpDir::new("report-lazy-open");
        let now = sys::now();
        let hour = now - now.rem_euclid(3600);
        let day = now - now.rem_euclid(86400);
        let mut scratch = crate::codec::Scratch::new();

        // 1. Local no-daemon store
        let raw_dir = store::tier_dir(&data.0, "raw");
        sys::mkdirp(&raw_dir).unwrap();
        let raw = store::Hour { start: hour, interval: 1, series: vec![store::OwnedSeries { name: "cpu".into(), scale: 10, vals: vec![100] }] };
        std::fs::write(raw_dir.join(store::chunk_name(hour)), raw.encode(&mut scratch).unwrap()).unwrap();

        // 2. Collector copy store
        let copy_root = data.0.join("collector");
        let host_dir = copy_root.join("box1");
        let m1_dir = store::tier_dir(&host_dir, "1m");
        sys::mkdirp(&m1_dir).unwrap();
        let m1 = store::Hour { start: day, interval: 60, series: vec![store::OwnedSeries { name: "cpu".into(), scale: 10, vals: vec![200] }] };
        std::fs::write(m1_dir.join(store::chunk_name(day)), m1.encode(&mut scratch).unwrap()).unwrap();
        std::fs::write(host_dir.join("info"), "host=box1\ninterval=1\n").unwrap();
        std::fs::write(host_dir.join("state"), format!("next.1m={now}\nok={now}\n")).unwrap();

        let mut cfg = local_cfg(&data.0);
        cfg.collector.enabled = Some(true);
        cfg.collector.dir = copy_root;
        cfg.hosts.push(crate::config::Host {
            name: "box1".into(),
            addr: data.0.join("down.sock").to_string_lossy().into_owned(),
            token: String::new(),
            machine: String::new(),
            disconnected: false,
        });

        let mut local_src = Source::open_unlisted(&cfg, None).unwrap();
        assert!(local_src.names.is_empty(), "open_unlisted should not eagerly scan local chunks");
        local_src.list_live().unwrap();
        assert_eq!(local_src.names, ["cpu"]);

        let mut copy_src = Source::open_unlisted(&cfg, Some("box1")).unwrap();
        assert!(copy_src.names.is_empty(), "open_unlisted should not eagerly scan collector copy chunks");
        copy_src.list_live().unwrap();
        assert_eq!(copy_src.names, ["cpu"]);
    }

    /// `export --prom` seeds dense series from the initial `L` frame on subscribe
    /// (zero `QUERY` RPCs when all series are present), queries ONLY missing
    /// sparse (`NONE`) series, handles control-character names without shifting
    /// indices, and falls back to full `QUERY` when no fresh `L` frame arrives.
    #[cfg(unix)]
    #[test]
    fn prometheus_seeds_dense_series_from_live_frame_with_fallback() {
        use std::io::Read;

        #[derive(Clone)]
        struct MockSpec {
            dir_entries: Vec<(&'static str, u32)>,
            live: Option<(i64, Vec<i32>)>,
            history: Vec<(&'static str, u32, i64, i32)>,
        }

        let dir = crate::store::TmpDir::new("report-prom-live");
        let now = 1_790_000_000i64;

        let run_mock = |tag: &str, spec: MockSpec, metrics: Option<&str>, with_wall: bool, eval_now: i64, pipelined: bool| -> (String, Vec<Vec<String>>) {
            let sock = std::path::PathBuf::from(format!("/tmp/bs-prom-{}-{tag}.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock);
            let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let serve = std::thread::spawn(move || {
                let (mut c, _) = listener.accept().unwrap();
                let mut queried: Vec<Vec<String>> = Vec::new();
                loop {
                    let mut head = [0u8; 5];
                    if c.read_exact(&mut head).is_err() {
                        break;
                    }
                    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize - 1;
                    let mut p = vec![0u8; len];
                    c.read_exact(&mut p).unwrap();
                    let mut b = Vec::new();
                    match head[4] {
                        proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                        proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=livebox\nproto=4\ninterval=1\n"),
                        proto::req::SUBSCRIBE => {
                            let mut dp = Vec::new();
                            dp.extend_from_slice(&1u32.to_le_bytes());
                            dp.extend_from_slice(&(spec.dir_entries.len() as u16).to_le_bytes());
                            for &(name, scale) in &spec.dir_entries {
                                dp.extend_from_slice(&(name.len() as u16).to_le_bytes());
                                dp.extend_from_slice(name.as_bytes());
                                dp.extend_from_slice(&scale.to_le_bytes());
                            }
                            proto::frame(&mut b, resp::DIRECTORY, &dp);
                            if let Some((t, ref vals)) = spec.live {
                                proto::live_frame(&mut b, t * 1000, vals.iter().copied());
                            }
                        }
                        proto::req::QUERY => {
                            let q = proto::decode_query(&p).unwrap();
                            let qnames: Vec<String> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap().to_string()).collect();
                            queried.push(qnames.clone());
                            let qrefs: Vec<&str> = qnames.iter().map(String::as_str).collect();
                            let mut res = QueryResult::new(&qrefs, q.start, q.stop, q.step.max(1), "raw");
                            for (si, &nm) in qrefs.iter().enumerate() {
                                for &(hn, sc, st, v) in &spec.history {
                                    if hn == nm {
                                        res.series[si].scale = sc;
                                        if st >= q.start && st < q.stop {
                                            let idx = ((st - q.start) / q.step.max(1) as i64) as usize;
                                            if let Some(a) = res.series[si].aggs.get_mut(idx) {
                                                a.add_raw(v as i64);
                                                a.add_secs(1);
                                            }
                                        }
                                    }
                                }
                            }
                            proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                        }
                        other => panic!("unexpected req {other}"),
                    }
                    c.write_all(&b).unwrap();
                }
                queried
            });

            let cfg = Config { socket: sock.to_string_lossy().into_owned(), ..local_cfg(&dir.0) };
            let mut src = if pipelined {
                Source::open_live_sample(&cfg, None).unwrap()
            } else {
                let mut s = Source::open_unlisted(&cfg, None).unwrap();
                s.list_live_sample().unwrap();
                s
            };
            let text = prometheus(&mut src, metrics, with_wall, eval_now).unwrap();
            drop(src);
            let _ = std::fs::remove_file(&sock);
            (text, serve.join().unwrap())
        };

        // 1. All dense series present in L -> 0 QUERY RPCs (both pipelined open_live_sample and list_live_sample)!
        let spec_all = MockSpec {
            dir_entries: vec![("cpu", 10), ("p.sys", 1), ("load1", 100)],
            live: Some((now, vec![345, 92, 125])),
            history: vec![("cpu", 10, now, 345), ("p.sys", 1, now, 92), ("load1", 100, now, 125)],
        };
        let (out_all, q_all) = run_mock("all", spec_all.clone(), None, true, now, true);
        assert!(q_all.is_empty(), "expected 0 QUERY RPCs, got {q_all:?}");
        assert!(out_all.contains("series=\"cpu\",unit=\"%\"} 34.5\n"), "{out_all}");
        assert!(out_all.contains("series=\"p.sys\",unit=\"W\"} 92\n"), "{out_all}");
        assert!(out_all.contains("series=\"load1\",unit=\"\"} 1.25\n"), "{out_all}");
        assert!(out_all.contains("bedside_wall_watts{host=\"livebox\"} 92.0\n"), "{out_all}");
        assert!(out_all.ends_with(&format!("}} {now}\n")), "{out_all}");

        // Compare byte-for-byte with fallback when daemon sends no L frame!
        let spec_no_l = MockSpec { live: None, ..spec_all };
        let (out_no_l, q_no_l) = run_mock("nolive", spec_no_l, None, true, now, false);
        assert_eq!(out_all, out_no_l, "live-seeded prom output must match full QUERY byte-for-byte");
        assert_eq!(q_no_l, vec![vec!["cpu", "p.sys", "load1"]]);

        // 2. Dense + sparse mix: ONLY missing (NONE) sparse series are queried!
        let spec_mix = MockSpec {
            dir_entries: vec![("cpu", 10), ("p.sys", 1), ("fs.root.used", 10), ("batt.pct", 10)],
            live: Some((now, vec![250, 80, proto::NONE, proto::NONE])),
            history: vec![("cpu", 10, now, 250), ("p.sys", 1, now, 80), ("fs.root.used", 10, now - 45, 612), ("batt.pct", 10, now - 30, 885)],
        };
        let (out_mix, q_mix) = run_mock("mix", spec_mix.clone(), None, true, now, true);
        assert_eq!(q_mix, vec![vec!["fs.root.used", "batt.pct"]], "should query ONLY missing sparse series");
        let (out_mix_nolive, _) = run_mock("mix-nolive", MockSpec { live: None, ..spec_mix.clone() }, None, true, now, true);
        assert_eq!(out_mix, out_mix_nolive);

        // 3. --metrics filtering to a dense series present in L -> 0 QUERY RPCs!
        let (out_filt, q_filt) = run_mock("filt", spec_mix, Some("cpu"), false, now, true);
        assert!(q_filt.is_empty(), "filtered dense series needs 0 QUERY RPCs, got {q_filt:?}");
        assert!(out_filt.contains("series=\"cpu\",unit=\"%\"} 25\n") && !out_filt.contains("fs.root.used"), "{out_filt}");

        // 4. Control-character name in DIRECTORY does not shift live value indices!
        let spec_ctrl =
            MockSpec { dir_entries: vec![("bad\x1bname", 1), ("cpu", 10), ("load1", 100)], live: Some((now, vec![999, 415, 225])), history: vec![] };
        let (out_ctrl, q_ctrl) = run_mock("ctrl", spec_ctrl, None, false, now, true);
        assert!(q_ctrl.is_empty());
        assert!(
            !out_ctrl.contains("bad") && out_ctrl.contains("series=\"cpu\",unit=\"%\"} 41.5\n") && out_ctrl.contains("series=\"load1\",unit=\"\"} 2.25\n"),
            "{out_ctrl}"
        );

        // 5. Stale L frame (older than PROM_WINDOW) is ignored and falls back to QUERY!
        let spec_stale = MockSpec { dir_entries: vec![("cpu", 10)], live: Some((now - 500, vec![111])), history: vec![("cpu", 10, now - 10, 777)] };
        let (out_stale, q_stale) = run_mock("stale", spec_stale, None, false, now, true);
        assert_eq!(q_stale, vec![vec!["cpu"]]);
        assert!(out_stale.contains("series=\"cpu\",unit=\"%\"} 77.7\n"), "{out_stale}");
    }
}
