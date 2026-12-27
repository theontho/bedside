use super::*;

// ---------------------------------------------------------------- summary

pub(super) struct Stats {
    pub(super) name: String,
    pub(super) unit: &'static str,
    pub(super) avg: f64,
    pub(super) p5: f64,
    pub(super) p50: f64,
    pub(super) p95: f64,
    pub(super) max: f64,
    pub(super) thr: Option<f64>,
    /// % of time above thr, by the buckets' means
    pub(super) above: Option<f64>,
    /// % of time in buckets whose maximum is above thr: the time above is
    /// at most this
    pub(super) above_max: Option<f64>,
}

pub(super) struct SeriesAccum {
    pub(super) name: String,
    pub(super) scale: u32,
    pub(super) thr: Option<f64>,
    pub(super) sum: f64,
    pub(super) n: f64,
    pub(super) mx_raw: i32,
    pub(super) above: f64,
    pub(super) above_max: f64,
    pub(super) vals: Vec<(i32, f64)>,
}

impl SeriesAccum {
    pub(super) fn new(name: String, thresholds: &[Threshold]) -> Self {
        let thr = threshold_for(&name, thresholds);
        SeriesAccum { name, scale: 0, thr, sum: 0.0, n: 0.0, mx_raw: i32::MIN, above: 0.0, above_max: 0.0, vals: Vec::new() }
    }

    pub(super) fn feed(&mut self, s: &impl Buckets, interval: u32, step: u32) {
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

    pub(super) fn finish(mut self) -> Option<Stats> {
        if self.vals.is_empty() {
            return None;
        }
        let scale = self.scale.max(1) as f64;
        self.vals.sort_unstable_by_key(|&(v, _)| v);
        let p5 = weighted_percentile(&self.vals, self.n, 0.05);
        let p50 = weighted_percentile(&self.vals, self.n, 0.50);
        let p95 = weighted_percentile(&self.vals, self.n, 0.95);
        Some(Stats {
            unit: unit_suffix(&self.name),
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
pub(super) const HOURLY: [&str; 3] = ["cpu", "load1", "mem.used"];

/// Add a series slice to the sums of each local hour of the day (0..23),
/// weighted by the time they cover: bucket `i` covers `[start + i*step, +step)` and
/// counts for the hour its middle falls in. `hour_of` maps a Unix time to
/// its local hour, so DST changes are followed (the repeated hour of a
/// fall-back night gets both, a skipped spring-forward hour nothing).
pub(super) fn feed_by_hour(sum: &mut [(f64, f64); 24], s: &impl Buckets, start: i64, step: u32, interval: u32, hour_of: &dyn Fn(i64) -> u32) {
    let scale = s.scale() as f64;
    for (i, avg, _, w) in s.data(interval, step) {
        let mid = start + i as i64 * step as i64 + step as i64 / 2;
        let h = (hour_of(mid) % 24) as usize;
        sum[h].0 += (avg as f64 / scale) * w;
        sum[h].1 += w;
    }
}

/// The means of [`feed_by_hour`]'s sums (None: no data).
pub(super) fn hour_means(sum: [(f64, f64); 24]) -> [Option<f64>; 24] {
    sum.map(|(v, n)| (n > 0.0).then(|| v / n))
}

/// Cached hour-of-day lookup in a zone (`--tz`): reuses one conversion
/// across each 15-minute UTC block whenever the zone's offset is 15-minute
/// aligned (all modern IANA and POSIX zones), falling back to a direct
/// call otherwise.
pub(super) struct LocalHourCache(std::cell::Cell<(i64, u32, bool)>, Zone);

impl LocalHourCache {
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::new_in(Zone::Local)
    }
    pub(super) fn new_in(z: Zone) -> Self {
        Self(std::cell::Cell::new((i64::MIN, 0, false)), z)
    }
    pub(super) fn hour(&self, t: i64) -> u32 {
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
pub(super) fn local_hour(t: i64) -> u32 {
    sys::local_tm(t).hour
}

#[derive(Default)]
pub(super) struct EnergyStats {
    pub(super) kwh: f64,
    pub(super) covered_s: f64,
    pub(super) avg_w: f64,
    pub(super) idle_w: Option<f64>,
    pub(super) method: Option<energy::Method>,
}

/// Wall energy over a query's buckets, as `WallPlan` estimates it.
#[derive(Default)]
pub(super) struct EnergyAcc {
    pub(super) es: EnergyStats,
    pub(super) joules: f64,
    pub(super) ws: Vec<(f64, f64)>,
}

impl EnergyAcc {
    /// Add buckets `0..nb` of `series`; `inputs` are the plan's series (the
    /// time a bucket covers: that of its most-covered input).
    pub(super) fn feed<S: Buckets>(&mut self, plan: &energy::WallPlan, series: &[S], inputs: &[usize], nb: usize, interval: u32, step: u32) {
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

    pub(super) fn finish(mut self) -> EnergyStats {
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
pub(super) struct SummaryAcc<'a> {
    pub(super) accs: Vec<SeriesAccum>,
    pub(super) cpu_idx: Option<usize>,
    /// seconds `cpu` has samples for
    pub(super) cpu_s: f64,
    pub(super) nb_total: u64,
    pub(super) hourly_idxs: [Option<usize>; 3],
    pub(super) hour_sums: [[(f64, f64); 24]; 3],
    pub(super) wall_plan: Option<energy::WallPlan>,
    pub(super) energy_idxs: Vec<usize>,
    pub(super) energy: EnergyAcc,
    pub(super) interval: u32,
    pub(super) step: u32,
    pub(super) hour_of: &'a dyn Fn(i64) -> u32,
}

impl SummaryAcc<'_> {
    /// One slice: `series` in query order, `nb` buckets of `f_step` from `f_start`.
    pub(super) fn feed<S: Buckets>(&mut self, series: &[S], f_start: i64, f_step: u32, nb: usize) {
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
pub(super) struct Summary {
    pub(super) label: String,
    /// the range: `start` is aligned down to a bucket boundary
    pub(super) start: i64,
    pub(super) end: i64,
    pub(super) step: u32,
    /// a bucket is one sample, not a mean of several
    pub(super) fine: bool,
    pub(super) tier: String,
    /// % of the range's `cpu` samples recorded (0 without `cpu`)
    pub(super) coverage: f64,
    pub(super) stats: Vec<Stats>,
    pub(super) energy: EnergyStats,
    /// mean by local hour of day of the HOURLY series the host has
    pub(super) hours: Vec<(&'static str, [Option<f64>; 24])>,
    pub(super) price: Option<f64>,
    pub(super) currency: String,
    /// the zone its times and hours of day are in (`--tz`)
    pub(super) tz: Zone,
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
pub(super) fn compute_summary(src: &mut Source, thresholds: &[Threshold], names: Option<Vec<String>>, start_raw: i64, end: i64) -> io::Result<Summary> {
    let (start, step) = src.grid(start_raw, pick_step(src.interval, end - start_raw, MAX_BUCKETS))?;
    let wanted_names: Vec<String> = names.unwrap_or_else(|| src.names.iter().filter(|n| wanted(n)).cloned().collect());
    let energy_inputs = energy::inputs(&src.names);
    let mut query_names: Vec<&str> = wanted_names.iter().map(String::as_str).collect();
    // what the coverage and the energy are read from, also when not shown
    let has_cpu = src.names.iter().any(|n| n == "cpu");
    for inp in has_cpu.then_some("cpu").into_iter().chain(energy_inputs.iter().map(String::as_str)) {
        if !query_names.contains(&inp) {
            query_names.push(inp);
        }
    }
    let interval = src.interval;
    let hour_cache = LocalHourCache::new_in(src.zone());
    let hour_of = |t: i64| hour_cache.hour(t);
    let params = src.params();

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
    let wall_plan = (!energy_idxs.is_empty()).then(|| energy::WallPlan::new(&src.names, |nm| query_names.iter().position(|&q| q == nm), params));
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
        query_time_sliced_ref(src, &query_names, start, end, step, |f| {
            acc.feed(&f.series, f.start, f.step, f.nb as usize);
            tier.clone_from(&f.tier);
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
pub(super) fn summary_json(s: &Summary, thresholds: &[Threshold]) -> String {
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
pub(super) fn summary_text(s: &Summary) -> String {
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
pub(super) fn expand_metrics(list: &str, names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<&str, sys::FastBuildHasher> = std::collections::HashSet::default();
    for item in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if crate::series::is_glob(item) {
            for n in names.iter().filter(|n| crate::series::glob_match(item.as_bytes(), n.as_bytes())) {
                if seen.insert(n.as_str()) {
                    out.push(n.clone());
                }
            }
        } else if seen.insert(item) {
            out.push(item.to_string());
        }
    }
    out
}

/// "by hour of day (local), averages:" (or the zone's name, `--tz`) and a
/// row per hour with data.
pub(super) fn hour_table(o: &mut String, hours: &[(&str, [Option<f64>; 24])], zone: &str) {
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
