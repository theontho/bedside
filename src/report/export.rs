use super::*;

// ---------------------------------------------------------------- export

pub(super) const DIGITS2: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

#[inline]
pub(super) fn push_u64(out: &mut Vec<u8>, mut v: u64) {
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
pub(crate) fn push_i64(out: &mut Vec<u8>, v: i64) {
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
pub(crate) fn push_scaled(out: &mut Vec<u8>, v: i32, scale: u32) {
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
pub(crate) fn push_2d(out: &mut Vec<u8>, v: u32) {
    out.push(b'0' + ((v / 10) % 10) as u8);
    out.push(b'0' + (v % 10) as u8);
}

#[inline]
pub(crate) fn push_4d(out: &mut Vec<u8>, v: i32) {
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
pub(super) fn fill_slab<S: Buckets>(series: &[S], snb: usize, n_export: usize, slab: &mut Vec<i32>, scales: &mut [u32], has_row: &mut Vec<u8>) {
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
    if a.format == Format::Prom {
        let mut src = Source::open_live_sample(cfg, host)?;
        let text = prometheus(&mut src, a.metrics, a.wall, sys::now())?;
        return write_out(&text);
    }
    let mut src = Source::open_unlisted(cfg, host)?;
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
pub(super) const MAX_ROWS: i64 = proto::MAX_BUCKETS as i64;

/// The first bucket and the step of an export: the finest the range allows
/// without `--step`; a `--step` as given, or what is stored when that is
/// coarser (said on stderr), and refused when it makes too many rows.
pub(super) fn export_grid(src: &mut Source, start_raw: i64, end: i64, step_arg: Option<&str>) -> io::Result<(i64, u32)> {
    let span = end - start_raw;
    let Some(arg) = step_arg else {
        return src.grid(start_raw, pick_step(src.interval, span, MAX_ROWS - 1));
    };
    let asked = parse_step(arg).map_err(bad_args)?;
    // an answer to buckets finer than the slots has the same rows; no tier
    // has slots coarser than 15m (900 s) or the daemon's own interval
    let slot = if asked >= 900.max(src.interval) { src.interval } else { src.slot(start_raw - start_raw.rem_euclid(asked as i64), asked)? };
    let step = asked.max(src.interval).max(slot);
    check_rows(arg, step, src.interval, span).map_err(bad_args)?;
    if step > asked {
        elog!("--step {arg}: the history from {} on has one value every {step} s, so the rows are that far apart", fmt_in(&src.zone(), start_raw));
    }
    Ok((start_raw - start_raw.rem_euclid(step as i64), step))
}

/// `--step`: a duration of a second or more.
pub(super) fn parse_step(s: &str) -> Result<u32, String> {
    let v = sys::parse_duration(s).and_then(|v| u32::try_from(v).ok()).filter(|&v| v > 0);
    v.ok_or_else(|| format!("bad --step '{s}' (use a duration such as 10s, 1m or 1h)"))
}

/// Refuse a step that makes more than [`MAX_ROWS`] rows of `span` seconds,
/// naming the smallest one that does not.
pub(super) fn check_rows(arg: &str, step: u32, interval: u32, span: i64) -> Result<(), String> {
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
pub(super) struct ExportPlan {
    /// the first bucket (aligned down to `step`), and the end of the range
    pub(super) start: i64,
    pub(super) end: i64,
    pub(super) step: u32,
    /// the exported columns
    pub(super) names: Vec<String>,
    /// `names`, then the series only the wall estimate reads (`--wall`)
    pub(super) query_names: Vec<String>,
    /// a `wall_w` column: `--wall` and the host has power inputs
    pub(super) has_wall: bool,
}

/// The export of `names` over `[start, end)` in buckets of `step` from a
/// host with series `all_names`.
pub(super) fn export_plan(all_names: &[String], names: Vec<String>, start: i64, end: i64, step: u32, with_wall: bool) -> io::Result<ExportPlan> {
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
pub(super) fn csv_field(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")).into() } else { s.into() }
}

/// The rows of `plan` as `format` (not `Prom`), handed to `sink` in pieces
/// of about 64 KiB.
pub(super) fn export_rows(
    src: &mut Source,
    plan: &ExportPlan,
    format: Format,
    params: Params,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let ExportPlan { start, end, step, ref names, ref query_names, has_wall } = *plan;
    let query_names: Vec<&str> = query_names.iter().map(String::as_str).collect();
    let n_export = names.len();
    let wall_plan = has_wall.then(|| energy::WallPlan::new(&src.names, |nm| query_names.iter().position(|&q| q == nm), params));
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
                let _ = write!(out, "{sep}{{\"name\":{},\"unit\":{}}}", json::quote(n), json::quote(unit_suffix(n)));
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
                push_i64(out, t);
                for (si, &sc) in scales[..n_export].iter().enumerate() {
                    out.push(b',');
                    let v = slab[si * snb + i];
                    if v != proto::NONE {
                        push_scaled(out, v, sc);
                    }
                }
            } else {
                if format == Format::Json {
                    out.extend_from_slice(if first { b"\n" } else { b",\n" });
                }
                out.extend_from_slice(b"{\"time\":\"");
                write_iso(out, t);
                out.extend_from_slice(b"\",\"unix\":");
                push_i64(out, t);
                for (si, (key, &sc)) in keys.iter().zip(&scales[..n_export]).enumerate() {
                    out.extend_from_slice(key.as_bytes());
                    let v = slab[si * snb + i];
                    if v != proto::NONE {
                        push_scaled(out, v, sc);
                    } else {
                        out.extend_from_slice(none);
                    }
                }
            }
            first = false;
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
        query_time_sliced_ref(src, &query_names, start, end, step, |f| {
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
pub(super) const PROM_WINDOW: i64 = 120;

/// The newest value of each series in Prometheus' text format, for
/// node_exporter's textfile collector (which takes no timestamps).
pub(super) fn prometheus(src: &mut Source, metrics: Option<&str>, with_wall: bool, now: i64) -> io::Result<String> {
    let step = src.interval.max(1);
    let end = now - now.rem_euclid(step as i64) + step as i64;
    let start = end - PROM_WINDOW.max(3 * step as i64).div_euclid(step as i64) * step as i64;
    let names = match metrics {
        Some(m) => src.metrics(m, start, end)?,
        None => src.names.iter().filter(|n| wanted(n)).cloned().collect(),
    };
    let plan = export_plan(&src.names, names, start, end, step, with_wall)?;
    let query_names: Vec<&str> = plan.query_names.iter().map(String::as_str).collect();
    // (bucket, value, scale) of each series' newest sample
    let mut last: Vec<Option<(i64, i32, u32)>> = vec![None; query_names.len()];
    if src.num("interval").is_none_or(|iv| iv >= 1.0)
        && let Some(live) = &src.live_sample
    {
        let bucket = live.t - live.t.rem_euclid(step as i64);
        if bucket >= start && bucket < end {
            for (l, &nm) in last.iter_mut().zip(&query_names) {
                if let Some(&(v, scale)) = live.vals.get(nm) {
                    *l = Some((bucket, v, scale));
                }
            }
        }
    }
    let missing_idx: Vec<usize> = last.iter().enumerate().filter_map(|(i, l)| l.is_none().then_some(i)).collect();
    if !missing_idx.is_empty() {
        let missing_names: Vec<&str> = missing_idx.iter().map(|&i| query_names[i]).collect();
        query_time_sliced_ref(src, &missing_names, start, end, step, |f| {
            for (&mi, s) in missing_idx.iter().zip(&f.series) {
                if let Some((i, b)) = s.buckets.iter().enumerate().rev().find(|(_, b)| b.n > 0) {
                    last[mi] = Some((f.start + i as i64 * f.step as i64, b.avg, s.scale.max(1)));
                }
            }
            Ok(())
        })?;
    }
    let Some(newest) = last[..plan.names.len()].iter().flatten().map(|l| l.0).max() else {
        return Err(bad_args(format!("{}: no samples in the last {} s (is the daemon running? see bedside status)", src.label, end - start)));
    };
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    let host = esc(&src.get("host").map_or_else(sys::hostname, str::to_string));
    let mut o: Vec<u8> = Vec::new();
    o.extend_from_slice(b"# HELP bedside_series The newest value of a series bedside records (docs/PROTOCOL.md lists them).\n# TYPE bedside_series gauge\n");
    for (n, l) in plan.names.iter().zip(&last) {
        let Some((_, v, scale)) = *l else { continue };
        let _ = write!(o, "bedside_series{{host=\"{host}\",series=\"{}\",unit=\"{}\"}} ", esc(n), esc(unit_suffix(n)));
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
