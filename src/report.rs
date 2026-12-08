//! `vitals summary`, `vitals jobs` and `vitals export`.
//!
//! Data comes from the daemon (local socket, or `--host` name/address), which
//! includes the open hour; without a daemon the local chunk files are read
//! directly (the last, unsealed hour is then missing).
use crate::config::Config;
use crate::energy::{self, Params};
use crate::proto::{self, Conn, RFrame, RSeries, resp};
use crate::series::{default_threshold, unit_of, unit_suffix};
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
                    names: local_names(&cfg.data_dir),
                    interval: cfg.interval,
                    label: format!("{} (files; open hour not included)", sys::hostname()),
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

    fn is_remote(&self) -> bool {
        self.conn.is_some()
    }
}

/// Series names from the newest raw chunks (no daemon running).
fn local_names(root: &std::path::Path) -> Vec<String> {
    let dir = store::tier_dir(root, "raw");
    let mut list: Vec<String> = Vec::new();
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

fn parse_since(arg: Option<&str>, default: &str) -> io::Result<i64> {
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

fn compute_stats(s: &RSeries) -> Option<Stats> {
    let thr = default_threshold(&s.name);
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
        if let Some(st) = compute_stats(&f.series[0]) {
            stats.push(st);
        }
    }
    let es = compute_energy(&mut src, start, now, step)?;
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
        let _ = writeln!(o, ",\"method\":{}}}}}", json::quote(es.method.map_or("none", |m| m.tag())));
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
    write_out(&o)
}

fn write_out(s: &str) -> io::Result<()> {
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
        Some(list) => list.split(',').filter(|n| !n.is_empty()).map(String::from).collect(),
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
}
