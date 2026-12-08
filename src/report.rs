//! `vitals summary`, `vitals jobs` and `vitals export`.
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
                let mut s = Source { cfg, conn: Some(cn), info, names, interval: 1, label: String::new() };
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
                Ok(Source {
                    cfg,
                    conn: None,
                    info,
                    names: local_names(&cfg.data_dir, cfg.tiers),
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
        // the daemon's limits: a huge --since must not allocate gigabytes
        proto::check_query(start, end, step, names).map_err(io::Error::other)?;
        let tier = store::pick_tier(&self.cfg.tiers, start, step, sys::now());
        let mut res = QueryResult::new(names, start, end, step, tier.name);
        store::query_files(&self.cfg.data_dir, &tier, &mut res);
        // the open hour, from the WAL the daemon left
        crate::db::Db::add_wal_readonly(&self.cfg.data_dir, self.cfg.tiers, &mut res);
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
fn local_names(root: &std::path::Path, tiers: store::Tiers) -> Vec<String> {
    let dir = store::tier_dir(root, "raw");
    let mut list: Vec<String> = Vec::new();
    if let Some((_, reg)) = crate::db::Db::read_wal(root, tiers) {
        list.extend(reg.list.into_iter().map(|s| s.name));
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

fn real(v: i32, scale: u32) -> f64 {
    v as f64 / scale.max(1) as f64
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

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted[(p * (sorted.len() - 1) as f64).round() as usize]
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

fn compute_stats(s: &RSeries, thresholds: &[Threshold]) -> Option<Stats> {
    let thr = threshold_for(&s.name, thresholds);
    let (mut sum, mut n, mut mx, mut above) = (0.0, 0.0, f64::NEG_INFINITY, 0.0);
    let mut vals = Vec::new();
    for bk in s.b.iter().filter(|b| b.n > 0) {
        let v = real(bk.avg, s.scale);
        let w = bk.n as f64;
        vals.push(v);
        sum += v * w;
        n += w;
        mx = mx.max(real(bk.max, s.scale));
        if thr.is_some_and(|t| v > t) {
            above += w;
        }
    }
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(f64::total_cmp);
    Some(Stats {
        name: s.name.clone(),
        unit: unit_suffix(unit_of(&s.name)),
        avg: sum / n,
        p5: percentile(&vals, 0.05),
        p50: percentile(&vals, 0.5),
        p95: percentile(&vals, 0.95),
        max: mx,
        thr,
        above: thr.map(|_| 100.0 * above / n),
    })
}

/// Coding-agent totals over the range from the host series `tok.*`
/// (tokens per minute, cost per hour): in, out, cache read, cache write,
/// reasoning, USD. None when the host has no such series.
fn agent_totals(src: &mut Source, start: i64, end: i64, step: u32) -> io::Result<Option<[f64; 6]>> {
    if !src.names.iter().any(|n| n == "tok.in") {
        return Ok(None);
    }
    let names = ["tok.in", "tok.out", "tok.cache_r", "tok.cache_w", "tok.reason", "tok.cost"];
    let f = src.query(&names, start, end, step)?;
    let iv = src.interval.max(1) as f64;
    let mut out = [0.0; 6];
    for (k, s) in f.series.iter().enumerate() {
        // per bucket: the mean rate times the time its samples cover
        let per = if k == 5 { 3600.0 } else { 60.0 };
        out[k] = s.b.iter().filter(|b| b.n > 0).map(|b| real(b.avg, s.scale) * b.n as f64 * iv / per).sum();
    }
    Ok(Some(out))
}

/// Series of the hour-of-day breakdown (host-telemetry's, minus GPU and PSI).
const HOURLY: [&str; 3] = ["cpu", "load1", "mem.used"];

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
    for (i, bk) in s.b.iter().enumerate().filter(|(_, b)| b.n > 0) {
        let mid = start + i as i64 * step as i64 + step as i64 / 2;
        let h = (hour_of(mid) % 24) as usize;
        let w = bk.n as f64;
        sum[h].0 += real(bk.avg, s.scale) * w;
        sum[h].1 += w;
    }
    Some(sum.map(|(v, n)| (n > 0.0).then(|| v / n)))
}

/// The local hour of a Unix time (on the machine running vitals).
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

/// Wall power per bucket of a frame of energy inputs.
fn wall_series<'a>(f: &'a RFrame, names: &'a [String], p: Params) -> impl Iterator<Item = (usize, energy::Wall)> + 'a {
    (0..f.nb as usize).filter_map(move |i| {
        let look = |n: &str| f.find(n).and_then(|s| bucket_avg(s, i));
        energy::wall(&look, names, p).map(|w| (i, w))
    })
}

fn compute_energy(src: &mut Source, start: i64, end: i64, step: u32) -> io::Result<EnergyStats> {
    let inputs = energy::inputs(&src.names);
    let mut es = EnergyStats::default();
    if inputs.is_empty() {
        return Ok(es);
    }
    let refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
    let f = src.query(&refs, start, end, step)?;
    let mut ws = Vec::new();
    let mut joules = 0.0;
    for (i, wl) in wall_series(&f, &src.names, src.params()) {
        // samples in this bucket: the most-covered input
        let n = f.series.iter().map(|s| s.b[i].n).max().unwrap_or(0);
        if n <= 0 {
            continue;
        }
        es.method = Some(wl.method);
        // rollup buckets count samples of the underlying interval
        let covered = (n as f64 * src.interval as f64).min(step as f64);
        joules += wl.w * covered;
        es.covered_s += covered;
        ws.push(wl.w);
    }
    es.kwh = joules / 3.6e6;
    if es.covered_s > 0.0 {
        es.avg_w = joules / es.covered_s;
    }
    if !ws.is_empty() {
        ws.sort_by(f64::total_cmp);
        es.idle_w = Some(percentile(&ws, 0.05));
    }
    Ok(es)
}

pub fn summary(cfg: &Config, host: Option<&str>, since: Option<&str>, as_json: bool) -> io::Result<()> {
    let mut src = Source::open(cfg, host)?;
    let now = sys::now();
    let start_raw = parse_since(since, "7d")?;
    let step = pick_step(src.interval, now - start_raw, MAX_BUCKETS);
    let start = start_raw - start_raw.rem_euclid(step as i64);
    let mut stats = Vec::new();
    let mut tier = String::new();
    let mut coverage = 0.0;
    let mut hours: Vec<(&str, [Option<f64>; 24])> = Vec::new();
    for name in src.names.clone() {
        if !wanted(&name) {
            continue;
        }
        let f = src.query(&[&name], start, now, step)?;
        tier = f.tier.clone();
        if name == "cpu" {
            // fold from +0.0: an empty f64 `sum()` is -0.0 and would print "-0.0%"
            let n = f.series[0].b.iter().filter(|b| b.n > 0).fold(0.0, |acc, b| acc + b.n as f64);
            let per_bucket = step as f64 / src.interval.max(1) as f64;
            coverage = 100.0 * n / (per_bucket * f.nb as f64);
        }
        if let Some(st) = compute_stats(&f.series[0], &cfg.thresholds) {
            stats.push(st);
        }
        if let Some(k) = HOURLY.iter().position(|h| *h == name)
            && let Some(hs) = by_hour(&f.series[0], f.start, f.step, &local_hour)
        {
            hours.push((HOURLY[k], hs));
        }
    }
    hours.sort_by_key(|(n, _)| HOURLY.iter().position(|h| h == n));
    let es = compute_energy(&mut src, start, now, step)?;
    let ag = agent_totals(&mut src, start, now, step)?;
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
    // one column at a time keeps frames small
    let mut cols: Vec<Vec<f64>> = Vec::with_capacity(names.len());
    for n in &names {
        let f = src.query(&[n], start, end, step)?;
        let s = &f.series[0];
        cols.push((0..nb).map(|i| bucket_avg(s, i).unwrap_or(f64::NAN)).collect());
    }
    let mut wall_col: Option<Vec<f64>> = None;
    if with_wall {
        let inputs = energy::inputs(&src.names);
        if !inputs.is_empty() {
            let refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
            let f = src.query(&refs, start, end, step)?;
            let mut wc = vec![f64::NAN; nb];
            for (i, w) in wall_series(&f, &src.names, src.params()) {
                if i < nb {
                    wc[i] = w.w;
                }
            }
            wall_col = Some(wc);
        }
    }
    let mut so = io::BufWriter::with_capacity(1 << 16, io::stdout().lock());
    let mut body = || -> io::Result<()> {
        write!(so, "time,unix")?;
        for n in &names {
            write!(so, ",{n}")?;
        }
        if wall_col.is_some() {
            write!(so, ",wall_w")?;
        }
        writeln!(so)?;
        for i in 0..nb {
            if cols.iter().all(|c| c[i].is_nan()) {
                continue;
            }
            let t = start + i as i64 * step as i64;
            let tm = sys::local_tm(t);
            write!(so, "{:04}-{:02}-{:02}T{:02}:{:02}:{:02},{t}", tm.year, tm.mon, tm.mday, tm.hour, tm.min, tm.sec)?;
            for c in &cols {
                if c[i].is_nan() { write!(so, ",")? } else { write!(so, ",{}", c[i])? }
            }
            if let Some(wc) = &wall_col {
                if wc[i].is_nan() { write!(so, ",")? } else { write!(so, ",{:.1}", crate::sys::zf(wc[i]))? }
            }
            writeln!(so)?;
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
        if std::env::var_os("VITALS_TZ_CHILD").is_some() {
            for t in (SPRING - 6 * 3600..SPRING + 6 * 3600).chain(FALL - 6 * 3600..FALL + 6 * 3600).step_by(300) {
                assert_eq!(local_hour(t), ny_hour(t), "t={t}");
            }
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "report::tests::local_hour_follows_the_tz_rules", "--test-threads=1"])
            .env("VITALS_TZ_CHILD", "1")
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
}
