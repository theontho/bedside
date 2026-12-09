//! `bedside summary`, `bedside jobs` and `bedside export`.
//!
//! Data comes from the daemon (local socket, or `--host` name/address), which
//! includes the open hour; without a daemon the local chunk files and the
//! WAL (the open hour) are read directly.
use crate::config::Config;
use crate::energy::{self, Params};
use crate::proto::{self, Conn, RFrame, RSeries, resp};
use crate::series::{Threshold, threshold_for, unit_of, unit_suffix};
use crate::store::{self, ChunkReader, QueryResult};
use crate::{elog, json, jobs, sys};
use std::fmt::Write as _;
use std::io::{self, Write};

/// Max buckets per series fetched for statistics (percentiles use bucket
/// averages, so they are exact while one bucket holds one sample).
const MAX_BUCKETS: i64 = 50_000;

fn bad_args(msg: String) -> io::Error {
    elog!("{msg}");
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn silent_bad_args() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "BadArgs")
}

pub struct Source<'a> {
    cfg: &'a Config,
    conn: Option<Conn>,
    wal: Option<(crate::db::Db, crate::series::Registry)>,
    info: String,
    pub names: Vec<String>,
    pub interval: u32,
    pub label: String,
}

impl<'a> Source<'a> {
    pub fn open(cfg: &'a Config, host: Option<&str>) -> io::Result<Source<'a>> {
        let (addr, token) = match host {
            Some(h) => cfg.hosts.iter().find(|x| x.name == h).map_or((h, ""), |x| (x.addr.as_str(), x.token.as_str())),
            None => (cfg.socket.as_str(), ""),
        };
        match crate::auth::open(addr, token, 5000) {
            Ok(mut cn) => {
                let mut b = Vec::new();
                proto::simple(&mut b, proto::req::INFO);
                proto::simple(&mut b, proto::req::SUBSCRIBE);
                cn.send(&b)?;
                let info = String::from_utf8_lossy(&cn.await_frame(resp::INFO, 5000)?).into_owned();
                let dir = cn.await_frame(resp::DIRECTORY, 5000)?;
                // reconnect without the live subscription
                drop(cn);
                let cn = crate::auth::open(addr, token, 5000)?;
                let mut r = crate::codec::Reader::new(&dir);
                let corrupt = |_| io::Error::from(crate::codec::Corrupt);
                r.u32le().map_err(corrupt)?;
                let n = r.u16le().map_err(corrupt)?;
                let mut names = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    names.push(proto::read_str16(&mut r).map_err(corrupt)?.to_string());
                    r.u32le().map_err(corrupt)?;
                }
                let mut s = Source { cfg, conn: Some(cn), wal: None, info, names, interval: 1, label: String::new() };
                s.interval = remote_interval(s.num("interval"));
                s.label = s.get("host").unwrap_or(addr).to_string();
                Ok(s)
            }
            Err(e) => {
                if let proto::ConnError::Auth(m) = &e {
                    elog!("{addr}: auth failed: {m}");
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "AuthFailed"));
                }
                if host.is_some() {
                    elog!("cannot connect to {addr}");
                    return Err(e.into());
                }
                let mut info = format!(
                    "baseline_watts={}\npsu_efficiency={}\ncurrency={}\n",
                    cfg.baseline_watts, cfg.psu_efficiency, cfg.currency
                );
                if let Some(p) = cfg.price_per_kwh {
                    let _ = writeln!(info, "price_per_kwh={p}");
                }
                let wal = crate::db::Db::read_wal(&cfg.data_dir, cfg.tiers);
                let names = local_names(&cfg.data_dir, wal.as_ref().map(|(_, r)| r));
                Ok(Source {
                    cfg,
                    conn: None,
                    wal,
                    info,
                    names,
                    interval: cfg.interval,
                    label: format!("{} (files, no daemon)", sys::hostname()),
                })
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.info.lines().find_map(|l| l.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
    }

    pub fn num(&self, key: &str) -> Option<f64> {
        self.get(key)?.parse().ok()
    }

    pub fn params(&self) -> Params {
        Params {
            baseline_watts: self.num("baseline_watts").unwrap_or(30.0),
            psu_efficiency: self.num("psu_efficiency").unwrap_or(0.9),
        }
    }

    pub fn query(&mut self, names: &[&str], start: i64, end: i64, step: u32) -> io::Result<RFrame> {
        if let Some(cn) = &mut self.conn {
            let mut b = Vec::new();
            proto::encode_query(&mut b, start, end, step, names);
            let payload = cn.request(&b, resp::RESULT, 60_000)?;
            let f = proto::decode_result(&payload)?;
            // callers index series by position: a daemon must answer every name
            if f.series.len() != names.len() {
                return Err(crate::codec::Corrupt.into());
            }
            return Ok(f);
        }
        let tier = store::pick_tier(&self.cfg.tiers, start, step, sys::now());
        self.query_local_tier(names, start, end, step, &tier)
    }

    fn query_local_tier(&self, names: &[&str], start: i64, end: i64, step: u32, tier: &store::Tier) -> io::Result<RFrame> {
        // the daemon's limits: a huge --since must not allocate gigabytes
        proto::check_query(start, end, step, names).map_err(io::Error::other)?;
        let mut res = QueryResult::new(names, start, end, step, tier.name);
        store::query_files(&self.cfg.data_dir, tier, &mut res);
        // the open hour, from the WAL cached when Source was opened
        if let Some((db, reg)) = &self.wal {
            db.add_open_to_result(reg, &mut res);
        }
        Ok(RFrame::from_result(&res))
    }

    pub fn jobs_json(&mut self, since: i64) -> io::Result<String> {
        if let Some(cn) = &mut self.conn {
            let mut b = Vec::new();
            proto::encode_jobs(&mut b, since);
            return Ok(String::from_utf8_lossy(&cn.request(&b, resp::JOBS, 30_000)?).into_owned());
        }
        let mut out = String::from("{\"live\":[],\"done\":[");
        jobs::append_summaries(&self.cfg.data_dir.join("jobs"), since, &mut out);
        out.push_str("]}");
        Ok(out)
    }

    /// The `g` answer (JSON); without a daemon, the per-day table from the
    /// state file.
    pub fn agents_json(&mut self, since: i64, flags: u8) -> io::Result<String> {
        let supported = self.get("agents").is_some();
        if let Some(cn) = &mut self.conn {
            if !supported {
                elog!("this daemon does not track coding agents (an older version, or agents = false)");
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "NoAgents"));
            }
            let mut b = Vec::new();
            proto::encode_agents(&mut b, since, flags);
            return Ok(String::from_utf8_lossy(&cn.request(&b, resp::AGENTS, 30_000)?).into_owned());
        }
        Ok(crate::agents::offline_json(&self.cfg.data_dir, sys::now(), since))
    }

    fn is_remote(&self) -> bool {
        self.conn.is_some()
    }
}

/// Series names from the WAL and the newest raw chunks (no daemon running).
fn local_names(root: &std::path::Path, wal_reg: Option<&crate::series::Registry>) -> Vec<String> {
    let dir = store::tier_dir(root, "raw");
    let mut list: Vec<String> = Vec::new();
    if let Some(reg) = wal_reg {
        list.extend(reg.list.iter().map(|s| s.name.clone()));
    }
    for &start in store::list_chunks(&dir).iter().rev().take(3) {
        let Ok(data) = store::read_chunk(&dir, start) else { continue };
        let Ok(mut cr) = ChunkReader::open(&data) else { continue };
        while let Ok(Some(e)) = cr.next_entry() {
            if !list.iter().any(|n| *n == e.name) {
                list.push(e.name.to_string());
            }
        }
    }
    list
}

fn bucket_avg(s: &RSeries, i: usize) -> Option<f64> {
    s.avg(i)
}

/// The daemon's sampling interval, clamped to 1 s .. 1 day: 0 divided by
/// zero in `summary`, and a huge value is not an interval.
fn remote_interval(v: Option<f64>) -> u32 {
    // f64::max/min ignore NaN
    v.unwrap_or(1.0).max(1.0).min(86400.0) as u32
}

pub fn pick_step(interval: u32, span: i64, cap: i64) -> u32 {
    let interval = interval.max(1);
    let per = span.saturating_add(cap - 1).div_euclid(cap);
    // at most a year per bucket (a span of thousands of years is not data)
    let step = per.clamp(interval as i64, (365 * 86400).max(interval as i64)) as u32;
    // round to a whole multiple of the interval (and of a minute past a minute)
    if step > 60 { step.div_ceil(60) * 60 } else { step.div_ceil(interval) * interval }
}

pub(crate) fn parse_since(arg: Option<&str>, default: &str) -> io::Result<i64> {
    let txt = arg.unwrap_or(default);
    if let Some(t) = sys::parse_time(txt, sys::now()) {
        return Ok(t);
    }
    Err(bad_args(format!("bad --since '{txt}' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])")))
}

fn json_num(out: &mut String, v: Option<f64>) {
    match v {
        Some(x) if x.is_finite() => {
            let _ = write!(out, "{x:.3}", x = crate::sys::zf(x));
        }
        _ => out.push_str("null"),
    }
}

fn wanted(name: &str) -> bool {
    !name.starts_with("c.") // per-core: see cpu
}

fn percentile_idx(len: usize, p: f64) -> usize {
    (p * (len - 1) as f64).round() as usize
}

/// Select (p5, p50, p95) on scaled `i32` values in O(n) via partial integer
/// selection (half the memory and no `f64::total_cmp` bit-mangling).
fn percentiles_5_50_95_i32(vals: &mut [i32]) -> (i32, i32, i32) {
    let len = vals.len();
    if len <= 16 {
        vals.sort_unstable();
        return (
            vals[percentile_idx(len, 0.05)],
            vals[percentile_idx(len, 0.50)],
            vals[percentile_idx(len, 0.95)],
        );
    }
    let i5 = percentile_idx(len, 0.05);
    let i50 = percentile_idx(len, 0.50);
    let i95 = percentile_idx(len, 0.95);
    let (lo, mid, hi) = vals.select_nth_unstable(i50);
    let p50 = *mid;
    let p5 = if i5 < i50 {
        *lo.select_nth_unstable(i5).1
    } else {
        p50
    };
    let p95 = if i95 > i50 {
        *hi.select_nth_unstable(i95 - i50 - 1).1
    } else {
        p50
    };
    (p5, p50, p95)
}

/// Query `names` in batches sized to fit within `proto::MAX_FRAME`, reducing
/// chunk reads and RPC round-trips by 10-60x compared to one series per query.
fn query_batched(
    src: &mut Source,
    names: &[&str],
    start: i64,
    end: i64,
    step: u32,
    mut on_frame: impl FnMut(RFrame),
) -> io::Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let span = end.saturating_sub(start).max(0) as u64;
    let nb = span.div_ceil(step.max(1) as u64);
    let budget = (proto::MAX_FRAME as u64).saturating_sub(4096);
    let mut i = 0;
    while i < names.len() {
        let mut size: u64 = 24;
        let mut j = i;
        while j < names.len() {
            let add = 6 + names[j].len() as u64 + nb * 16;
            if j > i && size + add > budget {
                break;
            }
            size += add;
            j += 1;
        }
        let f = src.query(&names[i..j], start, end, step)?;
        on_frame(f);
        i = j;
    }
    Ok(())
}

/// Convert an `Agg` with `n > 0` to its wire-compatible rounded `i32` average,
/// skipping float division and rounding on the common single-sample bucket.
#[inline]
fn agg_avg_i32(a: &store::Agg) -> i32 {
    if a.n == 1 && a.min == a.max {
        proto::clamp32(a.min)
    } else {
        proto::clamp32((a.sum / a.n as f64).round() as i64)
    }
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
    let tier = store::pick_tier(&src.cfg.tiers, start, step, sys::now());
    let tier_name = tier.name.to_string();
    if names.is_empty() || end <= start {
        return Ok(tier_name);
    }
    let step64 = step.max(1) as i64;
    let nb = (end - start + step64 - 1).div_euclid(step64) as usize;
    let chunk_secs = tier.chunk_secs as i64;
    let mut slice_nb = max_slice_nb.max(1).min(nb);
    if slice_nb < nb && chunk_secs >= step64 && chunk_secs % step64 == 0 {
        let chunk_b = (chunk_secs / step64) as usize;
        if slice_nb >= chunk_b {
            slice_nb = (slice_nb / chunk_b) * chunk_b;
        }
    }
    let mut session = store::FileQuerySession::new(&src.cfg.data_dir, tier, names);
    let mut res = QueryResult::new(names, start, start, step, tier.name);
    let mut i0 = 0usize;
    while i0 < nb {
        let s0 = start + i0 as i64 * step64;
        let mut cnt = slice_nb.min(nb - i0);
        if i0 == 0 && cnt < nb && chunk_secs >= step64 && chunk_secs % step64 == 0 {
            let rem_s = s0.rem_euclid(chunk_secs);
            if rem_s != 0 {
                let to_boundary = ((chunk_secs - rem_s) / step64) as usize;
                let chunk_b = (chunk_secs / step64) as usize;
                if to_boundary > 0 && to_boundary < cnt {
                    cnt = to_boundary + ((cnt - to_boundary) / chunk_b) * chunk_b;
                }
            }
        }
        let s1 = (s0 + cnt as i64 * step64).min(end);
        res.reset(s0, s1);
        session.fill(&mut res);
        if let Some((db, reg)) = &src.wal {
            db.add_open_to_result(reg, &mut res);
        }
        on_slice(&res)?;
        i0 += cnt;
    }
    Ok(tier_name)
}

/// Query all `names` together in time slices that fit within `proto::MAX_FRAME`,
/// aligned to chunk boundaries when possible so every chunk file on disk is read
/// once instead of once per series batch.
///
/// Returns `Ok(true)` if all slices were delivered to `on_slice`, or `Ok(false)`
/// (before calling `on_slice`) if the caller should fall back to `query_batched`.
fn query_time_sliced(
    src: &mut Source,
    names: &[&str],
    start: i64,
    end: i64,
    step: u32,
    mut on_slice: impl FnMut(RFrame) -> io::Result<()>,
) -> io::Result<bool> {
    if names.is_empty() || end <= start {
        return Ok(true);
    }
    let step64 = step.max(1) as i64;
    let nb = (end - start + step64 - 1).div_euclid(step64) as usize;
    let hdr: u64 = 24 + names.iter().map(|n| 6 + n.len() as u64).sum::<u64>();
    let per_bucket = names.len() as u64 * 16;
    let budget = (proto::MAX_FRAME as u64).saturating_sub(4096);
    if hdr + per_bucket > budget {
        return Ok(false);
    }
    let mut slice_nb = ((budget - hdr) / per_bucket) as usize;
    let chunk_secs: i64 = if step < 60 {
        3600
    } else if step < 900 {
        86400
    } else {
        7 * 86400
    };
    if slice_nb < nb && chunk_secs >= step64 && chunk_secs % step64 == 0 {
        let chunk_b = (chunk_secs / step64) as usize;
        if slice_nb >= chunk_b {
            slice_nb = (slice_nb / chunk_b) * chunk_b;
        }
    }
    let mut i0 = 0usize;
    while i0 < nb {
        let s0 = start + i0 as i64 * step64;
        let mut cnt = slice_nb.min(nb - i0);
        if i0 == 0 && cnt < nb && chunk_secs >= step64 && chunk_secs % step64 == 0 {
            let rem_s = s0.rem_euclid(chunk_secs);
            if rem_s != 0 {
                let to_boundary = ((chunk_secs - rem_s) / step64) as usize;
                let chunk_b = (chunk_secs / step64) as usize;
                if to_boundary > 0 && to_boundary < cnt {
                    cnt = to_boundary + ((cnt - to_boundary) / chunk_b) * chunk_b;
                }
            }
        }
        let s1 = (s0 + cnt as i64 * step64).min(end);
        let f = src.query(names, s0, s1, step)?;
        if i0 == 0 && i0 + cnt < nb {
            let safe = f.tier == "raw" || (f.tier == "1m" && step >= 60) || (f.tier == "15m" && step >= 900);
            if !safe {
                return Ok(false);
            }
        }
        on_slice(f)?;
        i0 += cnt;
    }
    Ok(true)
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
    /// % of time above thr
    above: Option<f64>,
}

struct SeriesAccum {
    name: String,
    scale: u32,
    thr: Option<f64>,
    sum: f64,
    n: f64,
    mx_raw: i32,
    above: f64,
    vals: Vec<i32>,
}

impl SeriesAccum {
    fn new(name: String, thresholds: &[Threshold]) -> Self {
        let thr = threshold_for(&name, thresholds);
        SeriesAccum { name, scale: 0, thr, sum: 0.0, n: 0.0, mx_raw: i32::MIN, above: 0.0, vals: Vec::new() }
    }

    fn feed(&mut self, s: &RSeries) {
        let s_scale = s.scale.max(1);
        for bk in &s.b {
            if bk.n <= 0 {
                continue;
            }
            if self.scale == 0 {
                self.scale = s_scale;
            }
            let (avg_raw, max_raw) = if s_scale == self.scale {
                (bk.avg, bk.max)
            } else {
                (
                    store::rescale(bk.avg as i64, s_scale, self.scale) as i32,
                    store::rescale(bk.max as i64, s_scale, self.scale) as i32,
                )
            };
            let scale = self.scale as f64;
            let v = avg_raw as f64 / scale;
            let w = bk.n as f64;
            self.vals.push(avg_raw);
            self.sum += v * w;
            self.n += w;
            if max_raw > self.mx_raw {
                self.mx_raw = max_raw;
            }
            if let Some(t) = self.thr
                && v > t
            {
                self.above += w;
            }
        }
    }

    fn feed_aggs(&mut self, sr: &store::SeriesResult) {
        let s_scale = sr.scale.max(1);
        for a in &sr.aggs {
            if a.n <= 0 {
                continue;
            }
            if self.scale == 0 {
                self.scale = s_scale;
            }
            let raw_avg = agg_avg_i32(a);
            let raw_max = proto::clamp32(a.max);
            let (avg_raw, max_raw) = if s_scale == self.scale {
                (raw_avg, raw_max)
            } else {
                (
                    store::rescale(raw_avg as i64, s_scale, self.scale) as i32,
                    store::rescale(raw_max as i64, s_scale, self.scale) as i32,
                )
            };
            let scale = self.scale as f64;
            let v = avg_raw as f64 / scale;
            let w = a.n.min(i32::MAX as i64) as f64;
            self.vals.push(avg_raw);
            self.sum += v * w;
            self.n += w;
            if max_raw > self.mx_raw {
                self.mx_raw = max_raw;
            }
            if let Some(t) = self.thr
                && v > t
            {
                self.above += w;
            }
        }
    }

    fn finish(mut self) -> Option<Stats> {
        if self.vals.is_empty() {
            return None;
        }
        let scale = self.scale.max(1) as f64;
        let (p5, p50, p95) = percentiles_5_50_95_i32(&mut self.vals);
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
        })
    }
}

fn compute_stats(s: &RSeries, thresholds: &[Threshold]) -> Option<Stats> {
    let mut acc = SeriesAccum::new(s.name.clone(), thresholds);
    acc.vals.reserve(s.b.len());
    acc.feed(s);
    acc.finish()
}

/// Series used for coding-agent totals (tokens per minute, cost per hour):
/// in, out, cache read, cache write, reasoning, USD.
const AGENT_SERIES: [&str; 6] = ["tok.in", "tok.out", "tok.cache_r", "tok.cache_w", "tok.reason", "tok.cost"];

/// Accumulate one coding-agent rate series into its total over the range.
fn agent_series_total(s: &RSeries, k: usize, interval: u32) -> f64 {
    let iv = interval.max(1) as f64;
    let per = if k == 5 { 3600.0 } else { 60.0 };
    let scale = s.scale.max(1) as f64;
    s.b.iter().filter(|b| b.n > 0).map(|b| (b.avg as f64 / scale) * b.n as f64 * iv / per).sum()
}

fn agent_aggs_total(sr: &store::SeriesResult, k: usize, interval: u32) -> f64 {
    let iv = interval.max(1) as f64;
    let per = if k == 5 { 3600.0 } else { 60.0 };
    let scale = sr.scale.max(1) as f64;
    sr.aggs
        .iter()
        .filter(|a| a.n > 0)
        .map(|a| (agg_avg_i32(a) as f64 / scale) * a.n.min(i32::MAX as i64) as f64 * iv / per)
        .sum()
}

/// Series of the hour-of-day breakdown (host-telemetry's, minus GPU and PSI).
const HOURLY: [&str; 3] = ["cpu", "load1", "mem.used"];

/// Feed a series slice into an hour-of-day `(weighted_sum, weight)` accumulator.
fn feed_by_hour(sum: &mut [(f64, f64); 24], s: &RSeries, start: i64, step: u32, hour_of: &dyn Fn(i64) -> u32) {
    let scale = s.scale.max(1) as f64;
    for (i, bk) in s.b.iter().enumerate() {
        if bk.n <= 0 {
            continue;
        }
        let mid = start + i as i64 * step as i64 + step as i64 / 2;
        let h = (hour_of(mid) % 24) as usize;
        let w = bk.n as f64;
        sum[h].0 += (bk.avg as f64 / scale) * w;
        sum[h].1 += w;
    }
}

fn feed_by_hour_aggs(sum: &mut [(f64, f64); 24], sr: &store::SeriesResult, start: i64, step: u32, hour_of: &dyn Fn(i64) -> u32) {
    let scale = sr.scale.max(1) as f64;
    for (i, a) in sr.aggs.iter().enumerate() {
        if a.n <= 0 {
            continue;
        }
        let mid = start + i as i64 * step as i64 + step as i64 / 2;
        let h = (hour_of(mid) % 24) as usize;
        let w = a.n.min(i32::MAX as i64) as f64;
        sum[h].0 += (agg_avg_i32(a) as f64 / scale) * w;
        sum[h].1 += w;
    }
}

/// Mean of each local hour of the day (0..23), weighted by samples: bucket
/// `i` covers `[start + i*step, +step)` and counts for the hour its middle
/// falls in. `hour_of` maps a Unix time to its local hour, so DST changes
/// are followed (the repeated hour of a fall-back night gets both, a
/// skipped spring-forward hour nothing). None for buckets over an hour.
fn by_hour(s: &RSeries, start: i64, step: u32, hour_of: &dyn Fn(i64) -> u32) -> Option<[Option<f64>; 24]> {
    if step == 0 || step > 3600 {
        return None;
    }
    let mut sum = [(0.0f64, 0.0f64); 24];
    feed_by_hour(&mut sum, s, start, step, hour_of);
    Some(sum.map(|(v, n)| (n > 0.0).then(|| v / n)))
}

/// Cached local-hour lookup: reuses `localtime_r` across each 15-minute UTC
/// block whenever the local offset is 15-minute aligned (all modern IANA and
/// POSIX zones), falling back to a direct call otherwise.
struct LocalHourCache(std::cell::Cell<(i64, u32, bool)>);

impl LocalHourCache {
    fn new() -> Self {
        Self(std::cell::Cell::new((i64::MIN, 0, false)))
    }
    fn hour(&self, t: i64) -> u32 {
        let q = t.div_euclid(900);
        let (prev_q, prev_h, ok) = self.0.get();
        if ok && q == prev_q {
            return prev_h;
        }
        let tm = sys::local_tm(t);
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

fn compute_energy_from(f: &RFrame, all_names: &[String], params: Params, interval: u32, step: u32) -> EnergyStats {
    let mut es = EnergyStats::default();
    if f.series.is_empty() {
        return es;
    }
    let plan = energy::WallPlan::new(all_names, |nm| f.series.iter().position(|s| s.name == nm), params);
    let mut ws = Vec::with_capacity(f.nb as usize);
    let mut joules = 0.0;
    for i in 0..f.nb as usize {
        let Some(wl) = plan.eval(|idx| bucket_avg(&f.series[idx], i)) else { continue };
        // samples in this bucket: the most-covered input
        let n = f.series.iter().map(|s| s.b[i].n).max().unwrap_or(0);
        if n <= 0 {
            continue;
        }
        es.method = Some(wl.method);
        // rollup buckets count samples of the underlying interval
        let covered = (n as f64 * interval as f64).min(step as f64);
        joules += wl.w * covered;
        es.covered_s += covered;
        ws.push(wl.w);
    }
    es.kwh = joules / 3.6e6;
    if es.covered_s > 0.0 {
        es.avg_w = joules / es.covered_s;
    }
    if !ws.is_empty() {
        let idx5 = percentile_idx(ws.len(), 0.05);
        es.idle_w = Some(*ws.select_nth_unstable_by(idx5, f64::total_cmp).1);
    }
    es
}

pub fn summary(cfg: &Config, host: Option<&str>, since: Option<&str>, as_json: bool) -> io::Result<()> {
    let mut src = Source::open(cfg, host)?;
    let now = sys::now();
    let start_raw = parse_since(since, "7d")?;
    let step = pick_step(src.interval, now - start_raw, MAX_BUCKETS);
    let start = start_raw - start_raw.rem_euclid(step as i64);
    let wanted_names: Vec<String> = src.names.iter().filter(|n| wanted(n)).cloned().collect();
    let energy_inputs = energy::inputs(&src.names);
    let has_agents = src.names.iter().any(|n| n == "tok.in");
    let mut query_names: Vec<&str> = wanted_names.iter().map(String::as_str).collect();
    for inp in &energy_inputs {
        if !query_names.contains(&inp.as_str()) {
            query_names.push(inp.as_str());
        }
    }
    if has_agents {
        for &a in &AGENT_SERIES {
            if !query_names.contains(&a) {
                query_names.push(a);
            }
        }
    }
    let interval = src.interval;
    let wanted_count = wanted_names.len();
    let hour_cache = LocalHourCache::new();
    let hour_of = |t: i64| hour_cache.hour(t);
    let params = src.params();
    let all_names = src.names.clone();

    let est_nb = (now.saturating_sub(start).max(0) as u64).div_ceil(step.max(1) as u64).min(MAX_BUCKETS as u64) as usize;
    let mut accs: Vec<SeriesAccum> = wanted_names
        .iter()
        .map(|n| {
            let mut a = SeriesAccum::new(n.clone(), &cfg.thresholds);
            a.vals.reserve(est_nb);
            a
        })
        .collect();
    let cpu_idx = wanted_names.iter().position(|n| n == "cpu");
    let hourly_idxs: [Option<usize>; 3] = std::array::from_fn(|k| wanted_names.iter().position(|n| n == HOURLY[k]));
    let agent_idxs: [Option<usize>; 6] = std::array::from_fn(|k| query_names.iter().position(|&n| n == AGENT_SERIES[k]));
    let energy_idxs: Vec<usize> = energy_inputs.iter().filter_map(|e| query_names.iter().position(|&n| n == e)).collect();
    let wall_plan = (!energy_idxs.is_empty()).then(|| energy::WallPlan::new(&all_names, |nm| query_names.iter().position(|&q| q == nm), params));

    let mut tier = String::new();
    let mut nb_total = 0u64;
    let mut cpu_n = 0.0f64;
    let mut hour_sums = [[(0.0f64, 0.0f64); 24]; 3];
    let mut ag_totals = [0.0f64; 6];
    let mut es = EnergyStats::default();
    let mut joules = 0.0f64;
    let mut ws: Vec<f64> = Vec::with_capacity(if wall_plan.is_some() { est_nb } else { 0 });

    let sliced = if !src.is_remote() {
        // Keep the reusable QueryResult L3-resident (~4-10 MB) and skip RFrame/Bucket conversion.
        let max_slice = (327_680 / query_names.len().max(1)).clamp(256, 4096);
        tier = query_local_sliced(&src, &query_names, start, now, step, max_slice, |res| {
            nb_total += res.nb as u64;
            let f_start = res.start;
            let f_step = res.step;
            for (si, acc) in accs.iter_mut().enumerate() {
                acc.feed_aggs(&res.series[si]);
            }
            if let Some(ci) = cpu_idx {
                cpu_n += res.series[ci]
                    .aggs
                    .iter()
                    .filter(|a| a.n > 0)
                    .fold(0.0, |acc, a| acc + a.n.min(i32::MAX as i64) as f64);
            }
            if f_step > 0 && f_step <= 3600 {
                for (k, idx) in hourly_idxs.iter().enumerate() {
                    if let Some(si) = idx {
                        feed_by_hour_aggs(&mut hour_sums[k], &res.series[*si], f_start, f_step, &hour_of);
                    }
                }
            }
            if has_agents {
                for (k, idx) in agent_idxs.iter().enumerate() {
                    if let Some(si) = idx {
                        ag_totals[k] += agent_aggs_total(&res.series[*si], k, interval);
                    }
                }
            }
            if let Some(plan) = &wall_plan {
                for i in 0..res.nb {
                    let Some(wl) = plan.eval(|idx| {
                        let sr = &res.series[idx];
                        let a = &sr.aggs[i];
                        (a.n > 0).then(|| agg_avg_i32(a) as f64 / sr.scale.max(1) as f64)
                    }) else {
                        continue;
                    };
                    let n = energy_idxs.iter().map(|&idx| res.series[idx].aggs[i].n.min(i32::MAX as i64) as i32).max().unwrap_or(0);
                    if n <= 0 {
                        continue;
                    }
                    es.method = Some(wl.method);
                    let covered = (n as f64 * interval as f64).min(step as f64);
                    joules += wl.w * covered;
                    es.covered_s += covered;
                    ws.push(wl.w);
                }
            }
            Ok(())
        })?;
        true
    } else {
        query_time_sliced(&mut src, &query_names, start, now, step, |f| {
            tier = f.tier;
            nb_total += f.nb as u64;
            let f_start = f.start;
            let f_step = f.step;
            for (si, acc) in accs.iter_mut().enumerate() {
                acc.feed(&f.series[si]);
            }
            if let Some(ci) = cpu_idx {
                cpu_n += f.series[ci].b.iter().filter(|b| b.n > 0).fold(0.0, |acc, b| acc + b.n as f64);
            }
            if f_step > 0 && f_step <= 3600 {
                for (k, idx) in hourly_idxs.iter().enumerate() {
                    if let Some(si) = idx {
                        feed_by_hour(&mut hour_sums[k], &f.series[*si], f_start, f_step, &hour_of);
                    }
                }
            }
            if has_agents {
                for (k, idx) in agent_idxs.iter().enumerate() {
                    if let Some(si) = idx {
                        ag_totals[k] += agent_series_total(&f.series[*si], k, interval);
                    }
                }
            }
            if let Some(plan) = &wall_plan {
                for i in 0..f.nb as usize {
                    let Some(wl) = plan.eval(|idx| bucket_avg(&f.series[idx], i)) else { continue };
                    let n = energy_idxs.iter().map(|&idx| f.series[idx].b[i].n).max().unwrap_or(0);
                    if n <= 0 {
                        continue;
                    }
                    es.method = Some(wl.method);
                    let covered = (n as f64 * interval as f64).min(step as f64);
                    joules += wl.w * covered;
                    es.covered_s += covered;
                    ws.push(wl.w);
                }
            }
            Ok(())
        })?
    };

    let (stats, coverage, hours, es) = if sliced {
        let stats: Vec<Stats> = accs.into_iter().filter_map(SeriesAccum::finish).collect();
        let coverage = if cpu_idx.is_some() {
            let per_bucket = step as f64 / interval.max(1) as f64;
            100.0 * cpu_n / (per_bucket * nb_total as f64)
        } else {
            0.0
        };
        let mut hours = Vec::new();
        if step > 0 && step <= 3600 {
            for (k, idx) in hourly_idxs.iter().enumerate() {
                if idx.is_some() {
                    hours.push((HOURLY[k], hour_sums[k].map(|(v, n)| (n > 0.0).then(|| v / n))));
                }
            }
        }
        es.kwh = joules / 3.6e6;
        if es.covered_s > 0.0 {
            es.avg_w = joules / es.covered_s;
        }
        if !ws.is_empty() {
            let idx5 = percentile_idx(ws.len(), 0.05);
            es.idle_w = Some(*ws.select_nth_unstable_by(idx5, f64::total_cmp).1);
        }
        (stats, coverage, hours, es)
    } else {
        // Rare fallback: remote daemon query spanning across a retention boundary.
        let mut stats = Vec::with_capacity(wanted_count);
        let mut coverage = 0.0;
        let mut hours: Vec<(&str, [Option<f64>; 24])> = Vec::new();
        let mut nb_fb = 0u32;
        let mut energy_series: Vec<Option<RSeries>> = (0..energy_inputs.len()).map(|_| None).collect();
        let mut seen = 0usize;
        query_batched(&mut src, &query_names, start, now, step, |f| {
            tier = f.tier;
            nb_fb = f.nb;
            let f_start = f.start;
            let f_step = f.step;
            for s in f.series {
                let is_wanted = seen < wanted_count;
                seen += 1;
                if is_wanted {
                    if s.name == "cpu" {
                        let n = s.b.iter().filter(|b| b.n > 0).fold(0.0, |acc, b| acc + b.n as f64);
                        let per_bucket = step as f64 / interval.max(1) as f64;
                        coverage = 100.0 * n / (per_bucket * nb_fb as f64);
                    }
                    if let Some(st) = compute_stats(&s, &cfg.thresholds) {
                        stats.push(st);
                    }
                    if let Some(k) = HOURLY.iter().position(|h| *h == s.name)
                        && let Some(hs) = by_hour(&s, f_start, f_step, &hour_of)
                    {
                        hours.push((HOURLY[k], hs));
                    }
                }
                if has_agents
                    && let Some(k) = AGENT_SERIES.iter().position(|a| *a == s.name)
                {
                    ag_totals[k] = agent_series_total(&s, k, interval);
                }
                if let Some(pos) = energy_inputs.iter().position(|e| e == &s.name) {
                    energy_series[pos] = Some(s);
                }
            }
        })?;
        hours.sort_by_key(|(n, _)| HOURLY.iter().position(|h| h == n));
        let ef = RFrame {
            start,
            step,
            nb: nb_fb,
            tier: tier.clone(),
            series: energy_series.into_iter().flatten().collect(),
        };
        let es = compute_energy_from(&ef, &all_names, params, interval, step);
        (stats, coverage, hours, es)
    };
    let ag = has_agents.then_some(ag_totals);
    let price = src.num("price_per_kwh");
    let cur = src.get("currency").unwrap_or("$").to_string();
    let mut o = String::new();
    if as_json {
        let _ = write!(o, "{{\"host\":{},\"start\":{start},\"end\":{now},\"step\":{step},\"tier\":{},\"coverage_pct\":", json::quote(&src.label), json::quote(&tier));
        json_num(&mut o, Some(coverage));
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
        let _ = write!(o, ",\"currency\":{},\"idle_w\":", json::quote(&cur));
        json_num(&mut o, es.idle_w);
        o.push_str(",\"idle_kwh_year\":");
        json_num(&mut o, es.idle_w.map(|w| w * 8.766));
        o.push_str(",\"idle_cost_year\":");
        json_num(&mut o, es.idle_w.zip(price).map(|(w, p)| w * 8.766 * p));
        let _ = write!(o, ",\"method\":{}}}", json::quote(es.method.map_or("none", |m| m.tag())));
        // coding-agent tokens from the per-minute series (null: none recorded)
        o.push_str(",\"agents\":");
        match &ag {
            Some(a) => {
                let z = crate::sys::zf;
                let _ = write!(
                    o,
                    "{{\"tokens\":{:.0},\"in\":{:.0},\"out\":{:.0},\"cache_r\":{:.0},\"cache_w\":{:.0},\"reason\":{:.0},\"cost_usd\":",
                    z(a[0] + a[1] + a[2] + a[3]),
                    z(a[0]),
                    z(a[1]),
                    z(a[2]),
                    z(a[3]),
                    z(a[4])
                );
                json_num(&mut o, Some(a[5]));
                o.push('}');
            }
            None => o.push_str("null"),
        }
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
        for (k, t) in cfg.thresholds.iter().enumerate() {
            if k > 0 {
                o.push(',');
            }
            let _ = write!(o, "{{\"pattern\":{},\"limit\":", json::quote(&t.pattern));
            json_num(&mut o, t.limit);
            o.push('}');
        }
        o.push_str("]}\n");
        return write_out(&o);
    }
    let _ = writeln!(
        o,
        "{}  ·  {} → {}  ·  coverage {coverage:.1}%  ·  {tier} tier, {step}s buckets\n",
        src.label,
        sys::fmt_local(start),
        sys::fmt_local(now)
    , coverage = crate::sys::zf(coverage));
    let _ = writeln!(o, "{:<18} {:>6} {:>9} {:>9} {:>9} {:>9} {:>9}  time above", "series", "unit", "avg", "p5", "p50", "p95", "max");
    for s in &stats {
        let above = match (s.above, s.thr) {
            (Some(p), Some(t)) => format!("{p:>5.1}% >{t}", p = crate::sys::zf(p)),
            _ => String::new(),
        };
        let _ = writeln!(
            o,
            "{:<18} {:>6} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>9.1}  {above}",
            s.name, s.unit, crate::sys::zf(s.avg), crate::sys::zf(s.p5), crate::sys::zf(s.p50), crate::sys::zf(s.p95), crate::sys::zf(s.max));
    }
    o.push('\n');
    match es.method {
        Some(m) => {
            let _ = writeln!(o, "energy   {:.2} kWh over {:.1} h  ·  avg {:.0} W  ·  {}", crate::sys::zf(es.kwh), crate::sys::zf(es.covered_s / 3600.0), crate::sys::zf(es.avg_w), m.text());
            if let Some(p) = price {
                let _ = writeln!(o, "cost     {cur}{:.2} at {cur}{p}/kWh", crate::sys::zf(es.kwh * p));
            }
            if let Some(w) = es.idle_w {
                let _ = write!(o, "idle     floor (p5) {w:.0} W  ·  {:.0} kWh/year", crate::sys::zf(w * 8.766), w = crate::sys::zf(w));
                if let Some(p) = price {
                    let _ = write!(o, "  ·  {cur}{:.0}/year", crate::sys::zf(w * 8.766 * p));
                }
                o.push('\n');
            }
        }
        None => o.push_str("energy   no power series recorded\n"),
    }
    if let Some(a) = &ag {
        use crate::agents::report::count;
        let _ = writeln!(
            o,
            "agents   {} tokens (in {} · out {} · cache read {} · cache write {})  ·  est. ${:.2}",
            count(a[0] + a[1] + a[2] + a[3]),
            count(a[0]),
            count(a[1]),
            count(a[2]),
            count(a[3]),
            crate::sys::zf(a[5])
        );
    }
    hour_table(&mut o, &hours);
    write_out(&o)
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

/// "by hour of day (local), averages:" and a row per hour with data.
fn hour_table(o: &mut String, hours: &[(&str, [Option<f64>; 24])]) {
    if hours.is_empty() {
        return;
    }
    o.push_str("\nby hour of day (local), averages:\nhour");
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
                    let _ = write!(o, " {:>10.1}", crate::sys::zf(v / 1024.0));
                }
                Some(v) if *name == "load1" => {
                    let _ = write!(o, " {:>10.2}", crate::sys::zf(v));
                }
                Some(v) => {
                    let _ = write!(o, " {:>10.1}", crate::sys::zf(v));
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

// ---------------------------------------------------------------- jobs

#[derive(Default)]
struct JobRow {
    key: String,
    count: usize,
    live: usize,
    wall: f64,
    res_core_s: f64,
    used_core_s: f64,
    p95_max: f64,
    mem_peak: f64,
    res_mem: f64,
    vram_peak: f64,
    gpu_s: f64,
    wh: f64,
    last_end: f64,
}

fn dur(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else if s < 86400 * 2 {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    } else {
        format!("{}d{:02}h", s / 86400, s % 86400 / 3600)
    }
}

pub fn jobs(cfg: &Config, host: Option<&str>, since: Option<&str>, by: Option<&str>, as_json: bool) -> io::Result<()> {
    let mut src = Source::open(cfg, host)?;
    let since = parse_since(since, "7d")?;
    let text = src.jobs_json(since)?;
    if as_json && by.is_none() {
        return write_out(&format!("{text}\n"));
    }
    let key_field = match by {
        None => None,
        Some(b @ ("label" | "as" | "repo")) => Some(b),
        Some("agent" | "requester") => Some("as"),
        Some(_) => return Err(bad_args("--by takes label, as (requester) or repo".into())),
    };
    // the reply comes from the socket or the network: anything but an
    // object is Corrupt
    let v = json::parse(&text).map_err(|_| io::Error::from(crate::codec::Corrupt))?;
    if !matches!(v, json::Value::Obj(_)) {
        return Err(crate::codec::Corrupt.into());
    }
    let mut rows: Vec<JobRow> = Vec::new();
    let now = sys::now() as f64;
    for part in ["live", "done"] {
        let Some(arr) = v.get(part).and_then(json::Value::as_arr) else { continue };
        for m in arr.iter().filter(|o| matches!(o, json::Value::Obj(_))) {
            let num = |k: &str| m.num_of(k).unwrap_or(0.0);
            let key = m.str_of(key_field.unwrap_or("lease"));
            let idx = match key_field.and_then(|_| rows.iter().position(|r| r.key == key)) {
                Some(i) => i,
                None => {
                    let label = m.str_of("label");
                    let k = if key_field.is_none() && !label.is_empty() { label } else { key };
                    rows.push(JobRow { key: k.to_string(), ..Default::default() });
                    rows.len() - 1
                }
            };
            let r = &mut rows[idx];
            let wall = num("wall");
            r.count += 1;
            if part == "live" {
                r.live += 1;
            }
            r.wall += wall;
            r.res_core_s += num("res_cores") * wall;
            r.used_core_s += num("cores_avg") * wall;
            r.p95_max = r.p95_max.max(num("cores_p95"));
            r.mem_peak = r.mem_peak.max(num("mem_peak"));
            r.res_mem = r.res_mem.max(num("res_mem"));
            r.vram_peak = r.vram_peak.max(num("vram_peak"));
            r.gpu_s += num("gpu_active_s");
            r.wh += num("e_wh");
            r.last_end = r.last_end.max(if m.get("end").is_some() { num("end") } else { now });
        }
    }
    rows.sort_by(|x, y| y.wh.total_cmp(&x.wh));
    let price = src.num("price_per_kwh");
    let cur = src.get("currency").unwrap_or("$").to_string();
    let mut o = String::new();
    if as_json {
        o.push('[');
        for (i, r) in rows.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            let _ = write!(
                o,
                "{{\"key\":{},\"jobs\":{},\"live\":{},\"wall_s\":{:.0},\"reserved_core_h\":{:.2},\"used_core_h\":{:.2},\"cores_p95_max\":{:.2},\"mem_peak\":{:.0},\"res_mem\":{:.0},\"vram_peak\":{:.0},\"gpu_active_s\":{:.0},\"wh\":{:.2},\"cost\":",
                json::quote(&r.key),
                r.count,
                r.live,
                crate::sys::zf(r.wall),
                crate::sys::zf(r.res_core_s / 3600.0),
                crate::sys::zf(r.used_core_s / 3600.0),
                crate::sys::zf(r.p95_max),
                crate::sys::zf(r.mem_peak),
                crate::sys::zf(r.res_mem),
                crate::sys::zf(r.vram_peak),
                crate::sys::zf(r.gpu_s),
                crate::sys::zf(r.wh));
            json_num(&mut o, price.map(|p| r.wh / 1000.0 * p));
            o.push('}');
        }
        o.push_str("]\n");
        return write_out(&o);
    }
    let _ = writeln!(
        o,
        "{}  ·  jobs since {}{}\n",
        src.label,
        sys::fmt_local(since),
        if src.is_remote() { "" } else { " (finished jobs only)" }
    );
    let _ = writeln!(
        o,
        "{:<30} {:>4} {:>8} {:>13} {:>5} {:>15} {:>7} {:>6} {:>9} {:>8}",
        key_field.unwrap_or("job"),
        "n",
        "wall",
        "core-h used/res",
        "p95",
        "mem peak/res",
        "vram",
        "gpu-h",
        "energy",
        "cost"
    );
    for r in &rows {
        job_row(&mut o, r, price, &cur);
    }
    if rows.is_empty() {
        o.push_str(jobs::no_jobs_note(&v, src.get("jobs")));
        o.push('\n');
    }
    write_out(&o)
}

/// One line of the `jobs` table; numbers round as Zig's `{d:.1}` (ties away
/// from zero on the shortest decimal), not as Rust's `{:.1}`.
fn job_row(o: &mut String, r: &JobRow, price: Option<f64>, cur: &str) {
    let key = if r.key.is_empty() { "(none)" } else { truncate(&r.key, 30) };
    let mem = format!(
        "{}/{}",
        sys::human_bytes(r.mem_peak.max(0.0)),
        if r.res_mem > 0.0 { sys::human_bytes(r.res_mem) } else { "-".into() }
    );
    let _ = writeln!(
        o,
        "{key:<30} {:>4} {:>8} {:>13} {:>5.1} {mem:>15} {:>7} {:>6.1} {:>9} {:>8}{}",
        r.count,
        dur(r.wall),
        format!("{:.1}/{:.1}", crate::sys::zf(r.used_core_s / 3600.0), crate::sys::zf(r.res_core_s / 3600.0)),
        crate::sys::zf(r.p95_max),
        if r.vram_peak > 0.0 { sys::human_bytes(r.vram_peak) } else { "-".into() },
        crate::sys::zf(r.gpu_s / 3600.0),
        format!("{:.1}Wh", crate::sys::zf(r.wh)),
        price.map_or("-".into(), |p| format!("{cur}{:.2}", crate::sys::zf(r.wh / 1000.0 * p))),
        if r.live > 0 { "  (running)" } else { "" }
    );
}

/// At most `n` bytes, cut at a char boundary.
fn truncate(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut i = n;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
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

pub fn export_csv(
    cfg: &Config,
    host: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    step_arg: Option<&str>,
    metrics: Option<&str>,
    with_wall: bool,
) -> io::Result<()> {
    let mut src = Source::open(cfg, host)?;
    let start_raw = parse_since(since, "1d")?;
    let end = match until {
        Some(u) => sys::parse_time(u, sys::now()).ok_or_else(silent_bad_args)?,
        None => sys::now(),
    };
    // as Zig: BadArgs without a message (exit 1)
    if end <= start_raw {
        return Err(silent_bad_args());
    }
    // the store cannot hold times outside ±2^62 s; refusing them here keeps
    // the bucket arithmetic below from overflowing
    if !sys::sane_time(start_raw) || !sys::sane_time(end) {
        return Err(silent_bad_args());
    }
    let span = end - start_raw;
    let mut step = match step_arg {
        Some(s) => {
            let v = sys::parse_duration(s).ok_or_else(silent_bad_args)?;
            u32::try_from(v).map_err(|_| silent_bad_args())?.max(1)
        }
        None => pick_step(src.interval, span, 200_000),
    };
    step = step.max(src.interval);
    if span / step as i64 > 200_000 {
        step = pick_step(src.interval, span, 200_000);
    }
    let start = start_raw - start_raw.rem_euclid(step as i64);
    // before the columns are allocated (daemon or not)
    proto::check_query::<&str>(start, end, step, &[]).map_err(io::Error::other)?;
    let names: Vec<String> = match metrics {
        // names, or globs (`g0.*`, `stall.*`) over the series the host has
        Some(list) => expand_metrics(list, &src.names),
        None => src.names.iter().filter(|n| wanted(n)).cloned().collect(),
    };
    let nb = (end - start + step as i64 - 1).div_euclid(step as i64) as usize;
    let energy_inputs = if with_wall { energy::inputs(&src.names) } else { Vec::new() };
    let has_wall = with_wall && !energy_inputs.is_empty();
    let mut query_names: Vec<&str> = names.iter().map(String::as_str).collect();
    for inp in &energy_inputs {
        if !query_names.contains(&inp.as_str()) {
            query_names.push(inp.as_str());
        }
    }
    let n_export = names.len();
    let params = src.params();
    let all_names = src.names.clone();
    let wall_plan = has_wall.then(|| energy::WallPlan::new(&all_names, |nm| query_names.iter().position(|&q| q == nm), params));

    let mut so = io::stdout().lock();
    let mut out: Vec<u8> = Vec::with_capacity(128 * 1024);
    let mut cached_min: i64 = i64::MIN;
    let mut min_prefix = Vec::with_capacity(20);
    let mut min_ok = false;

    let mut write_ts = |out: &mut Vec<u8>, t: i64| {
        let min_key = t.div_euclid(60);
        let sec = (t - min_key * 60) as u32;
        if min_key != cached_min || !min_ok {
            let tm = sys::local_tm(t);
            min_prefix.clear();
            push_4d(&mut min_prefix, tm.year);
            min_prefix.push(b'-');
            push_2d(&mut min_prefix, tm.mon);
            min_prefix.push(b'-');
            push_2d(&mut min_prefix, tm.mday);
            min_prefix.push(b'T');
            push_2d(&mut min_prefix, tm.hour);
            min_prefix.push(b':');
            push_2d(&mut min_prefix, tm.min);
            min_prefix.push(b':');
            cached_min = min_key;
            min_ok = tm.sec == sec;
            out.extend_from_slice(&min_prefix);
            push_2d(out, tm.sec);
        } else {
            out.extend_from_slice(&min_prefix);
            push_2d(out, sec);
        }
        out.push(b',');
        push_i64(out, t);
    };

    let mut body = || -> io::Result<()> {
        out.extend_from_slice(b"time,unix");
        for n in &names {
            out.push(b',');
            out.extend_from_slice(n.as_bytes());
        }
        if has_wall {
            out.extend_from_slice(b",wall_w");
        }
        out.push(b'\n');

        // Compact L3-resident 4-byte i32 slab (n_query x slice_nb) + per-row presence
        // bitmap so the CSV row loop avoids 16-byte Bucket/32-byte Agg cache strides.
        let mut slab: Vec<i32> = Vec::new();
        let mut scales: Vec<u32> = vec![1; query_names.len()];
        let mut has_row: Vec<u8> = Vec::new();

        let emit_slab = |so: &mut io::StdoutLock<'_>,
                         out: &mut Vec<u8>,
                         write_ts: &mut dyn FnMut(&mut Vec<u8>, i64),
                         slab: &[i32],
                         scales: &[u32],
                         has_row: &[u8],
                         slice_start: i64,
                         slice_step: i64,
                         snb: usize|
         -> io::Result<()> {
            for (i, &present) in has_row.iter().enumerate().take(snb) {
                if present == 0 {
                    continue;
                }
                out.reserve(n_export * 12 + 64);
                write_ts(out, slice_start + i as i64 * slice_step);
                for si in 0..n_export {
                    out.push(b',');
                    let v = slab[si * snb + i];
                    if v != proto::NONE {
                        push_scaled(out, v, scales[si]);
                    }
                }
                if let Some(plan) = &wall_plan {
                    out.push(b',');
                    if let Some(w) = plan.eval(|idx| {
                        let v = slab[idx * snb + i];
                        (v != proto::NONE).then(|| v as f64 / scales[idx] as f64)
                    }) {
                        let _ = write!(out, "{:.1}", crate::sys::zf(w.w));
                    }
                }
                out.push(b'\n');
                if out.len() >= 65536 {
                    so.write_all(out)?;
                    out.clear();
                }
            }
            Ok(())
        };

        let sliced = if !src.is_remote() {
            // 1 chunk (3600 buckets = ~10 MB QueryResult + 1.3 MB i32 slab) stays L3-resident.
            let max_slice = (327_680 / query_names.len().max(1)).clamp(256, 3600);
            query_local_sliced(&src, &query_names, start, end, step, max_slice, |res| {
                let snb = res.nb;
                if snb == 0 || n_export == 0 {
                    return Ok(());
                }
                slab.resize(res.series.len() * snb, proto::NONE);
                has_row.clear();
                has_row.resize(snb, 0);
                for (si, sr) in res.series.iter().enumerate() {
                    scales[si] = sr.scale.max(1);
                    let dst = &mut slab[si * snb..(si + 1) * snb];
                    if si < n_export {
                        for (i, (d, a)) in dst.iter_mut().zip(&sr.aggs).enumerate() {
                            if a.n > 0 {
                                *d = agg_avg_i32(a);
                                has_row[i] = 1;
                            } else {
                                *d = proto::NONE;
                            }
                        }
                    } else {
                        for (d, a) in dst.iter_mut().zip(&sr.aggs) {
                            *d = if a.n > 0 { agg_avg_i32(a) } else { proto::NONE };
                        }
                    }
                }
                emit_slab(&mut so, &mut out, &mut write_ts, &slab, &scales, &has_row, res.start, res.step as i64, snb)
            })?;
            true
        } else {
            query_time_sliced(&mut src, &query_names, start, end, step, |f| {
                let snb = f.nb as usize;
                if snb == 0 || n_export == 0 {
                    return Ok(());
                }
                slab.resize(f.series.len() * snb, proto::NONE);
                has_row.clear();
                has_row.resize(snb, 0);
                for (si, s) in f.series.iter().enumerate() {
                    scales[si] = s.scale.max(1);
                    let dst = &mut slab[si * snb..(si + 1) * snb];
                    if si < n_export {
                        for (i, (d, bk)) in dst.iter_mut().zip(&s.b).enumerate() {
                            if bk.n > 0 {
                                *d = bk.avg;
                                has_row[i] = 1;
                            } else {
                                *d = proto::NONE;
                            }
                        }
                    } else {
                        for (d, bk) in dst.iter_mut().zip(&s.b) {
                            *d = if bk.n > 0 { bk.avg } else { proto::NONE };
                        }
                    }
                }
                emit_slab(&mut so, &mut out, &mut write_ts, &slab, &scales, &has_row, f.start, f.step as i64, snb)
            })?
        };

        if !sliced {
            // Rare fallback: remote daemon query spanning across a retention boundary.
            let mut cols: Vec<(u32, Vec<i32>)> = Vec::with_capacity(n_export);
            let mut wall_series_cols: Vec<Option<(u32, Vec<i32>)>> = (0..energy_inputs.len()).map(|_| None).collect();
            let mut seen = 0usize;
            query_batched(&mut src, &query_names, start, end, step, |f| {
                for s in f.series {
                    let scale = s.scale.max(1);
                    let mut col = vec![proto::NONE; nb];
                    for (dst, bk) in col.iter_mut().zip(&s.b) {
                        if bk.n > 0 {
                            *dst = bk.avg;
                        }
                    }
                    if let Some(pos) = energy_inputs.iter().position(|e| e == &s.name) {
                        if seen < n_export {
                            wall_series_cols[pos] = Some((scale, col.clone()));
                        } else {
                            wall_series_cols[pos] = Some((scale, col));
                            seen += 1;
                            continue;
                        }
                    }
                    if seen < n_export {
                        cols.push((scale, col));
                    }
                    seen += 1;
                }
            })?;
            let fb_wall = has_wall.then(|| energy::WallPlan::new(&all_names, |nm| energy_inputs.iter().position(|e| e == nm), params));
            for i in 0..nb {
                if cols.iter().all(|(_, c)| c[i] == proto::NONE) {
                    continue;
                }
                let t = start + i as i64 * step as i64;
                write_ts(&mut out, t);
                for (scale, c) in &cols {
                    out.push(b',');
                    let v = c[i];
                    if v != proto::NONE {
                        push_scaled(&mut out, v, *scale);
                    }
                }
                if let Some(plan) = &fb_wall {
                    out.push(b',');
                    if let Some(w) = plan.eval(|idx| {
                        let (sc, v) = wall_series_cols[idx].as_ref()?;
                        let x = v[i];
                        (x != proto::NONE).then(|| x as f64 / *sc as f64)
                    }) {
                        let _ = write!(out, "{:.1}", crate::sys::zf(w.w));
                    }
                }
                out.push(b'\n');
                if out.len() >= 65536 {
                    so.write_all(&out)?;
                    out.clear();
                }
            }
        }
        if !out.is_empty() {
            so.write_all(&out)?;
        }
        so.flush()
    };
    match body() {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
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
    fn durations_and_truncate() {
        assert_eq!(dur(65.0), "1m05s");
        assert_eq!(dur(7200.0), "2h00m");
        assert_eq!(dur(3.0 * 86400.0), "3d00h");
        assert_eq!(truncate("héllo", 2), "h");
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
        assert_eq!(dur(-1e300), "0m00s");
        assert_eq!(dur(f64::NAN), "0m00s");
    }
    #[test]
    fn jobs_table_rounds_ties_as_zig() {
        // regression: Rust's {:.1} rounds 0.25 to 0.2; Zig prints 0.3
        let r = JobRow { key: "steer-collect".into(), count: 1, used_core_s: 0.1 * 3600.0, res_core_s: 0.25 * 3600.0, p95_max: 0.25, wh: 0.25, ..Default::default() };
        let mut o = String::new();
        job_row(&mut o, &r, Some(0.125), "$");
        assert!(o.contains(" 0.1/0.3 "), "{o}");
        assert!(o.contains("  0.3 "), "{o}");
        assert!(o.contains("0.3Wh"), "{o}");
    }

    fn series_of(name: &str, scale: u32, vals: &[Option<i32>]) -> RSeries {
        let b = vals
            .iter()
            .map(|v| match v {
                Some(x) => proto::Bucket { n: 1, min: *x, avg: *x, max: *x },
                None => proto::Bucket { n: 0, min: proto::NONE, avg: proto::NONE, max: proto::NONE },
            })
            .collect();
        RSeries { name: name.into(), scale, b }
    }

    /// America/New_York in 2026 without a tz database: EST (UTC-5), EDT
    /// (UTC-4) from 2026-03-08 07:00 UTC to 2026-11-01 06:00 UTC.
    const SPRING: i64 = 1_772_953_200;
    const FALL: i64 = 1_793_512_800;
    fn ny_hour(t: i64) -> u32 {
        let off = if (SPRING..FALL).contains(&t) { -4 * 3600 } else { -5 * 3600 };
        ((t + off).rem_euclid(86400) / 3600) as u32
    }

    #[test]
    fn hour_of_day_means_are_weighted_and_follow_dst() {
        // 15-minute buckets from 2026-03-08 00:00 EST across spring forward:
        // local 00, 01, then 03 (02:00 does not exist that night)
        let start = SPRING - 2 * 3600;
        let vals: Vec<Option<i32>> = (0..12).map(|i| Some(i / 4 * 100 + 10)).collect();
        let hs = by_hour(&series_of("cpu", 10, &vals), start, 900, &ny_hour).unwrap();
        assert_eq!((hs[0], hs[1], hs[2], hs[3]), (Some(1.0), Some(11.0), None, Some(21.0)));
        // fall back: 01:00-02:00 local happens twice and both count for 01
        let start = FALL - 2 * 3600; // 00:00 EDT
        let vals: Vec<Option<i32>> = (0..3).map(|i| Some((i + 1) * 10)).collect();
        let hs = by_hour(&series_of("load1", 100, &vals), start, 3600, &ny_hour).unwrap();
        assert_eq!(hs[0], Some(0.1));
        assert_eq!(hs[1], Some(0.25), "01 EDT (0.2) and 01 EST (0.3)");
        assert_eq!(hs[2], None);
        // weights: n samples per bucket; missing buckets are skipped
        let mut s = series_of("mem.used", 1, &[Some(1000), Some(4000), None]);
        s.b[1].n = 3;
        let hs = by_hour(&s, SPRING + 3600 * 5, 60, &ny_hour).unwrap();
        assert_eq!(hs[ny_hour(SPRING + 3600 * 5) as usize], Some(3250.0));
        // buckets wider than an hour cannot be split by hour
        assert!(by_hour(&s, 0, 7200, &ny_hour).is_none());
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
        hour_table(&mut o, &[("cpu", cpu), ("mem.used", mem)]);
        assert_eq!(
            o,
            "\nby hour of day (local), averages:\nhour        cpu mem.used G\n03         41.3        2.0\n17            -        1.0\n"
        );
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
}
