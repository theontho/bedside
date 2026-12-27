//! `bedside show [-n N]` and `bedside tail`: the latest samples as readable
//! text, one line per sample, for a quick look when diagnosing.
//!
//! Samples come through the daemon (the local socket, or `--host`), which
//! includes the open hour; without a daemon from the chunk files and the
//! WAL, so the seconds before a crash are there right after the reboot.
//! `tail` prints the last few, then polls for new ones every interval,
//! waiting for the daemon while it is away.
use crate::config::Config;
use crate::proto::RFrame;
use crate::report::{self, Source};
use crate::store::QueryResult;
use crate::tz::{MinuteClock, Zone};
use crate::{json, proto, sys};
use std::fmt::Write as _;
use std::io::{self, Write};
use std::ops::Range;

/// The longest window `show` searches back for samples at full resolution.
const MAX_WINDOW: i64 = 6 * 3600;
/// How far back `show` looks for the newest sample (a stopped daemon).
const LOOK_BACK: i64 = 7 * 86400;

/// The columns of a host, chosen from the series it records.
pub struct Cols {
    /// every series a row reads, in query order
    pub query: Vec<String>,
    /// whole-machine, module or CPU package power
    power: Option<String>,
    press: Press,
    // Precomputed indices into `query` for O(1) lookup in `Printer::print`.
    idx_stall: Option<(usize, usize)>,
    idx_disk_r: Range<usize>,
    idx_disk_w: Range<usize>,
    idx_net_rx: Range<usize>,
    idx_net_tx: Range<usize>,
    idx_gpu: Option<[usize; 3]>,
    idx_power: Option<usize>,
    /// True when power comes from a software power model (`power_method=model`).
    power_est: bool,
    /// Optional battery-calibrated 2D AC power model `(base_w, cpu_slope_w, gpu_slope_w)`
    /// from `INFO` `power_est` / `power_est.gpu`, used when `power == "batt.w"` on AC.
    batt_model: Option<(f64, f64, f64)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Press {
    /// Linux PSI: stalled ms/s of memory and I/O
    Stall,
    /// macOS memory-pressure level
    Level,
    None,
}

const FIXED: [&str; 12] =
    ["cpu", "cpu.max", "cpu.nbusy", "cpu.usr", "cpu.sys", "cpu.iow", "load1", "mem.avail", "swap.used", "t.cpu", "mem.press", "mem.press.pct"];

impl Cols {
    /// `kind_of(if)` is the interface kind from the daemon's info
    /// (`if.<name>=`): Tailscale and VPN tunnels are not counted in the
    /// network column, since their traffic also crosses a physical NIC.
    pub fn new(names: &[String], kind_of: &dyn Fn(&str) -> Option<String>) -> Cols {
        let has = |n: &str| names.iter().any(|x| x == n);
        let pick = |suffix: &str| -> Vec<String> {
            let mut v: Vec<String> = names.iter().filter(|n| n.starts_with("d.") && n.ends_with(suffix)).cloned().collect();
            v.sort_unstable();
            v
        };
        let net = |suffix: &str| -> Vec<String> {
            let mut v: Vec<String> = names
                .iter()
                .filter(|n| n.starts_with("n.") && n.ends_with(suffix))
                .filter(|n| {
                    let ifc = &n[2..n.len() - suffix.len()];
                    !matches!(kind_of(ifc).as_deref(), Some("tailscale" | "vpn" | "virtual"))
                })
                .cloned()
                .collect();
            v.sort_unstable();
            v
        };
        let gpu = [
            ("g0.pw", "g0.t", "g0.u"),
            ("a0.pw", "t.agpu", "a0.u"),
            ("i0.pw", "i0.t", "i0.u"),
            ("p.gpu", "m0.t", "m0.u"),
            ("q0.pw", "q0.t", "q0.u"),
            ("v0.pw", "v0.t", "v0.u"),
        ]
        .into_iter()
        .find(|(_, _, u)| has(u))
        .map(|(w, t, u)| {
            let w = if u == "g0.u" && !has(w) && has("p.gpu") { "p.gpu" } else { w };
            let t = if u == "a0.u" && !has(t) && has("a0.t") { "a0.t" } else { t };
            [w.to_string(), t.to_string(), u.to_string()]
        });
        let power = ["p.sys", "p.module", "p.pkg", "p.apu", "p.cpu", "batt.w"].into_iter().find(|p| has(p)).map(str::to_string);
        let press = if has("stall.mem") {
            Press::Stall
        } else if has("mem.press.pct") || has("mem.press") {
            Press::Level
        } else {
            Press::None
        };
        let mut c = Cols {
            query: Vec::new(),
            power,
            press,
            idx_stall: None,
            idx_disk_r: 0..0,
            idx_disk_w: 0..0,
            idx_net_rx: 0..0,
            idx_net_tx: 0..0,
            idx_gpu: None,
            idx_power: None,
            power_est: false,
            batt_model: None,
        };
        let mut q: Vec<String> = FIXED.iter().map(|s| s.to_string()).collect();
        if press == Press::Stall {
            let s = q.len();
            q.extend(["stall.mem".to_string(), "stall.io".to_string()]);
            c.idx_stall = Some((s, s + 1));
        }
        let mut push_range = |list: Vec<String>| -> Range<usize> {
            let s = q.len();
            q.extend(list);
            s..q.len()
        };
        c.idx_disk_r = push_range(pick(".r"));
        c.idx_disk_w = push_range(pick(".w"));
        c.idx_net_rx = push_range(net(".rx"));
        c.idx_net_tx = push_range(net(".tx"));
        if let Some(g) = gpu {
            let s = q.len();
            q.extend(g);
            c.idx_gpu = Some([s, s + 1, s + 2]);
        }
        if let Some(p) = &c.power {
            c.idx_power = Some(q.len());
            q.push(p.clone());
        }
        c.query = q;
        c
    }

    #[cfg(test)]
    pub fn with_power_est(mut self, est: bool) -> Self {
        self.power_est = est;
        self
    }

    #[cfg(test)]
    pub fn with_batt_model(mut self, model: Option<(f64, f64)>, gpu_slope: f64) -> Self {
        self.batt_model = model.map(|(base, slope)| (base, slope, gpu_slope));
        self
    }

    fn apply_power_info(&mut self, src: &Source) {
        self.power_est = src.get("power_method") == Some("model");
        let gpu = src.get("power_est.gpu").and_then(crate::energy::PowerEst::parse_gpu_info).unwrap_or(0.0);
        self.batt_model = src.get("power_est").and_then(crate::energy::PowerEst::parse_info).map(|(b, s)| (b, s, gpu));
    }

    pub fn header(&self) -> String {
        let press = match self.press {
            Press::Stall => "stall m/io",
            Press::Level => "mem press",
            Press::None => "",
        };
        format!(
            "{:<8} {:>5} {:>5} {:>4} {:>11} {:>5} {:>6} {:>5} {:>10} {:>13} {:>14} {:>5} {:>6} {:>12}",
            "time", "cpu%", "core%", "busy", "u/s/io%", "load", "availG", "swapG", press, "disk r/w MB/s", "net rx/tx MB/s", "tCPU", "W", "gpu W/°C/%"
        )
    }

    /// One line for the sample at `t`; `get` reads a series' real value.
    #[cfg(test)]
    pub fn row(&self, t: i64, get: &dyn Fn(&str) -> Option<f64>) -> String {
        let vals: Vec<Option<f64>> = self.query.iter().map(|n| get(n)).collect();
        let mut out = String::with_capacity(140);
        self.row_vals_into(&sys::local_tm(t), &vals, &mut String::with_capacity(24), &mut out);
        out
    }

    /// One line for a sample: `vals` holds each `query` series' value (by
    /// the precomputed indices, so no per-cell allocation or name lookup).
    fn row_vals_into(&self, tm: &sys::Tm, vals: &[Option<f64>], cell: &mut String, out: &mut String) {
        let at = |i: usize| vals.get(i).copied().flatten();
        let sum_range = |r: &Range<usize>| -> Option<f64> {
            let mut acc = 0.0;
            let mut any = false;
            for v in vals.get(r.clone()).into_iter().flatten().flatten() {
                acc += *v;
                any = true;
            }
            any.then_some(acc)
        };
        let fixed: [Option<f64>; 12] = std::array::from_fn(at);
        let stall = self.idx_stall.map(|(m, i)| (at(m), at(i)));
        let disk_r = sum_range(&self.idx_disk_r);
        let disk_w = sum_range(&self.idx_disk_w);
        let net_rx = sum_range(&self.idx_net_rx);
        let net_tx = sum_range(&self.idx_net_tx);
        let gpu = self.idx_gpu.map(|[w, tc, u]| [at(w), at(tc), at(u)]);
        let (power, power_is_est) = if self.power.as_deref() == Some("batt.w") {
            match self.idx_power.and_then(at) {
                Some(w) if w < -0.05 => (Some(-w), false),
                Some(_) => match (self.batt_model, fixed[0]) {
                    (Some((base, slope, gpu_slope)), Some(cpu)) => {
                        let gpu_u = gpu.and_then(|[_, _, u]| u).unwrap_or(0.0);
                        (Some(crate::energy::PowerEst::eval_with_gpu(base, slope, gpu_slope, cpu, gpu_u)), true)
                    }
                    _ => (None, false),
                },
                None => (None, false),
            }
        } else {
            (self.idx_power.and_then(at), self.power_est)
        };
        fn push_num(buf: &mut String, v: Option<f64>, d: usize) {
            match v {
                Some(x) => {
                    let _ = write!(buf, "{:.d$}", x);
                }
                None => buf.push('-'),
            }
        }
        fn push_col(out: &mut String, width: usize, s: &str) {
            out.push(' ');
            for _ in s.chars().count()..width {
                out.push(' ');
            }
            out.push_str(s);
        }
        let _ = write!(out, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec);
        // cpu%, core%, busy
        for (v, w) in [(fixed[0], 5), (fixed[1], 5), (fixed[2], 4)] {
            cell.clear();
            push_num(cell, v, 0);
            push_col(out, w, cell);
        }
        // u/s/io%
        cell.clear();
        push_num(cell, fixed[3], 0);
        cell.push('/');
        push_num(cell, fixed[4], 0);
        cell.push('/');
        push_num(cell, fixed[5], 0);
        push_col(out, 11, cell);
        // load, availG, swapG
        for (v, w) in [(fixed[6], 5), (fixed[7].map(|m| m / 1024.0), 6), (fixed[8].map(|m| m / 1024.0), 5)] {
            cell.clear();
            push_num(cell, v, 1);
            push_col(out, w, cell);
        }
        // press
        cell.clear();
        match self.press {
            Press::Stall => {
                let (sm, si) = stall.unwrap_or((None, None));
                push_num(cell, sm, 0);
                cell.push('/');
                push_num(cell, si, 0);
            }
            Press::Level => {
                if let Some(pct) = fixed[11] {
                    push_num(cell, Some(pct), 0);
                    cell.push('%');
                } else {
                    match fixed[10].map(|v| v as i64) {
                        Some(1) => cell.push_str("normal"),
                        Some(2) => cell.push_str("warn"),
                        Some(4) => cell.push_str("critical"),
                        Some(v) => {
                            let _ = write!(cell, "{v}");
                        }
                        None => cell.push('-'),
                    }
                }
            }
            Press::None => {}
        }
        push_col(out, 10, cell);
        // disk r/w MB/s
        cell.clear();
        push_num(cell, disk_r.map(|k| k / 1024.0), 1);
        cell.push('/');
        push_num(cell, disk_w.map(|k| k / 1024.0), 1);
        push_col(out, 13, cell);
        // net rx/tx MB/s
        cell.clear();
        push_num(cell, net_rx.map(|k| k / 1024.0), 1);
        cell.push('/');
        push_num(cell, net_tx.map(|k| k / 1024.0), 1);
        push_col(out, 14, cell);
        // tCPU, W
        cell.clear();
        push_num(cell, fixed[9], 0);
        push_col(out, 5, cell);
        cell.clear();
        if let Some(w) = power {
            if power_is_est {
                cell.push('≈');
                push_num(cell, Some(w), usize::from(w < 10.0));
            } else {
                push_num(cell, Some(w), 0);
            }
        } else {
            cell.push('-');
        }
        push_col(out, 6, cell);
        // gpu W/°C/%
        cell.clear();
        match gpu {
            Some([w, tc, u]) => {
                push_num(cell, w, 0);
                cell.push('/');
                push_num(cell, tc, 0);
                cell.push('/');
                push_num(cell, u, 0);
            }
            None => cell.push('-'),
        }
        push_col(out, 12, cell);
    }
}

/// One slice's non-empty samples in a compact flat slab: `times.len()` rows ×
/// `scales.len()` columns, row-major (`vals[r * ncols + c]`, `proto::NONE`
/// when missing). Keeping one flat slab per slice avoids 100k per-row heap
/// `Vec` allocations and avoids `Vec` doubling copies on large `-n` queries.
struct SliceRows {
    times: Vec<i64>,
    scales: Vec<u32>,
    vals: Vec<i32>,
}

/// Compact row store across all slices of a `show` / `tail` fetch.
#[derive(Default)]
struct Rows {
    slices: Vec<SliceRows>,
    total: usize,
    skip: usize,
}

impl Rows {
    fn push_frame(&mut self, f: &RFrame) {
        let nb = f.nb as usize;
        let ncols = f.series.len();
        if nb == 0 || ncols == 0 {
            return;
        }
        let mut has = vec![0u8; nb];
        let mut count = 0usize;
        for s in &f.series {
            for (h, b) in has.iter_mut().zip(&s.buckets) {
                if b.n > 0 && *h == 0 {
                    *h = 1;
                    count += 1;
                }
            }
            if count == nb {
                break;
            }
        }
        if count == 0 {
            return;
        }
        let scales: Vec<u32> = f.series.iter().map(|s| s.scale.max(1)).collect();
        let mut times = Vec::with_capacity(count);
        let mut vals = Vec::with_capacity(count * ncols);
        let step = f.step as i64;
        if count == nb {
            for i in 0..nb {
                times.push(f.start + i as i64 * step);
                for s in &f.series {
                    let v = match s.buckets.get(i) {
                        Some(b) if b.n > 0 => b.avg,
                        _ => proto::NONE,
                    };
                    vals.push(v);
                }
            }
        } else {
            for (i, &h) in has.iter().enumerate() {
                if h == 0 {
                    continue;
                }
                times.push(f.start + i as i64 * step);
                for s in &f.series {
                    let v = match s.buckets.get(i) {
                        Some(b) if b.n > 0 => b.avg,
                        _ => proto::NONE,
                    };
                    vals.push(v);
                }
            }
        }
        self.total += count;
        self.slices.push(SliceRows { times, scales, vals });
    }

    fn push_result(&mut self, res: &QueryResult, has: &mut Vec<u8>) {
        let nb = res.nb;
        let ncols = res.series.len();
        if nb == 0 || ncols == 0 {
            return;
        }
        has.clear();
        has.resize(nb, 0);
        let mut count = 0usize;
        for s in &res.series {
            for (h, a) in has.iter_mut().zip(&s.aggs) {
                if a.n > 0 && *h == 0 {
                    *h = 1;
                    count += 1;
                }
            }
            if count == nb {
                break;
            }
        }
        if count == 0 {
            return;
        }
        let scales: Vec<u32> = res.series.iter().map(|s| s.scale.max(1)).collect();
        let mut times = Vec::with_capacity(count);
        let mut vals = Vec::with_capacity(count * ncols);
        let step = res.step as i64;
        if count == nb {
            for i in 0..nb {
                times.push(res.start + i as i64 * step);
                for s in &res.series {
                    let v = match s.aggs.get(i) {
                        Some(a) if a.n > 0 => report::agg_avg_i32(a),
                        _ => proto::NONE,
                    };
                    vals.push(v);
                }
            }
        } else {
            for (i, &h) in has.iter().enumerate() {
                if h == 0 {
                    continue;
                }
                times.push(res.start + i as i64 * step);
                for s in &res.series {
                    let v = match s.aggs.get(i) {
                        Some(a) if a.n > 0 => report::agg_avg_i32(a),
                        _ => proto::NONE,
                    };
                    vals.push(v);
                }
            }
        }
        self.total += count;
        self.slices.push(SliceRows { times, scales, vals });
    }

    /// Prepend an earlier contiguous `Rows` before `self`.
    fn prepend(&mut self, mut prefix: Rows) {
        if prefix.is_empty() {
            return;
        }
        if self.is_empty() {
            *self = prefix;
            return;
        }
        if self.skip > 0 {
            let skip = self.skip;
            if let Some(first) = self.slices.first_mut() {
                let ncols = first.scales.len();
                first.times.drain(..skip);
                first.vals.drain(..skip * ncols);
                self.total -= skip;
            }
            self.skip = 0;
        }
        prefix.slices.append(&mut self.slices);
        self.slices = prefix.slices;
        self.total += prefix.total;
        self.skip = prefix.skip;
    }

    fn len(&self) -> usize {
        self.total.saturating_sub(self.skip)
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn last_time(&self) -> Option<i64> {
        if self.is_empty() { None } else { self.slices.last().and_then(|s| s.times.last().copied()) }
    }

    fn advance_skip(&mut self, mut rem: usize) {
        let mut drop_slices = 0;
        for sl in &self.slices {
            if rem >= sl.times.len() {
                rem -= sl.times.len();
                drop_slices += 1;
            } else {
                break;
            }
        }
        if drop_slices > 0 {
            self.slices.drain(..drop_slices);
        }
        self.skip = rem;
        self.total = self.slices.iter().map(|s| s.times.len()).sum();
    }

    fn keep_last(&mut self, n: usize) {
        let drop_n = self.len().saturating_sub(n);
        if drop_n > 0 {
            self.advance_skip(self.skip + drop_n);
        }
    }

    /// Drop leading rows with timestamp `<= last` (slices arrive in ascending
    /// time order).
    fn drop_le(&mut self, last: i64) {
        let mut skip_more = 0usize;
        let mut offset = self.skip;
        for sl in &self.slices {
            if offset >= sl.times.len() {
                offset -= sl.times.len();
                continue;
            }
            let pos = sl.times[offset..].partition_point(|&t| t <= last);
            skip_more += pos;
            if offset + pos < sl.times.len() {
                break;
            }
            offset = 0;
        }
        if skip_more > 0 {
            self.advance_skip(self.skip + skip_more);
        }
    }

    fn for_each(&self, mut f: impl FnMut(usize, i64, &[i32], &[u32]) -> io::Result<()>) -> io::Result<()> {
        let mut idx = 0usize;
        let mut offset = self.skip;
        for sl in &self.slices {
            if offset >= sl.times.len() {
                offset -= sl.times.len();
                continue;
            }
            let ncols = sl.scales.len();
            for (r, &t) in sl.times.iter().enumerate().skip(offset) {
                f(idx, t, &sl.vals[r * ncols..(r + 1) * ncols], &sl.scales)?;
                idx += 1;
            }
            offset = 0;
        }
        Ok(())
    }
}

fn fetch(src: &mut Source, cols: &Cols, start: i64, end: i64) -> io::Result<Rows> {
    let names: Vec<&str> = cols.query.iter().map(String::as_str).collect();
    let base_step = src.interval.max(1);
    let orig_start = start - start.rem_euclid(base_step as i64);
    if end <= orig_start {
        return Ok(Rows::default());
    }
    let mut rows = Rows::default();
    if !src.is_remote() {
        let (start, step) = src.local_fetch_grid(orig_start, base_step);
        let max_slice = (327_680 / names.len().max(1)).clamp(1440, 3600);
        let mut has = Vec::new();
        report::query_local_sliced(src, &names, start, end, step, max_slice, |res| {
            rows.push_result(res, &mut has);
            Ok(())
        })?;
        if start < orig_start {
            rows.drop_le(orig_start - 1);
        }
    } else {
        report::query_time_sliced_ref(src, &names, orig_start, end, base_step, |f| {
            rows.push_frame(f);
            Ok(())
        })?;
    }
    Ok(rows)
}

/// The newest `n` samples up to `now`: the last `n` intervals (clamped to the
/// store's earliest timestamp so a large `-n` on a fresh daemon never queries
/// hours of empty buckets), else (a daemon that was stopped, a host just
/// rebooted) found back from the newest minute with data in the last week.
fn latest(src: &mut Source, cols: &Cols, n: usize, now: i64) -> io::Result<Rows> {
    let iv = src.interval.max(1) as i64;
    let end = now - now.rem_euclid(iv) + iv;
    let want = (n as i64 + 2) * iv;
    let mut floor: Option<report::HistoryFloor> = None;
    let mut fetch_start = end - want;
    // For large lookbacks (> 1 slice), ask the source's earliest stored
    // timestamp up front so e.g. `show -n 100000` on a fresh daemon clamps
    // directly to available history instead of scanning 27.8h of empty space.
    if want > report::MAX_SLICE_BUCKETS as i64 * iv {
        let fl = src.history_floor()?;
        floor = Some(fl);
        match fl {
            report::HistoryFloor::Empty => return Ok(Rows::default()),
            report::HistoryFloor::At(t) => {
                if t >= end {
                    return Ok(Rows::default());
                }
                fetch_start = fetch_start.max(t);
            }
            report::HistoryFloor::Unknown => {}
        }
    }
    // For large offline lookbacks, start at the raw chunk boundary so the
    // boundary chunk is decoded once even if a tail gap triggers the fallback.
    if want >= 3600 {
        let aligned = src.align_local_raw_chunk_start(fetch_start, iv as u32);
        fetch_start = match floor {
            Some(report::HistoryFloor::At(t)) => aligned.max(t),
            _ => aligned,
        };
    }
    let fetched_start = fetch_start - fetch_start.rem_euclid(iv);
    let mut rows = fetch(src, cols, fetched_start, end)?;
    if rows.len() < n {
        let fl = match floor {
            Some(fl) => fl,
            None => src.history_floor()?,
        };
        let earliest = match fl {
            report::HistoryFloor::Empty => return Ok(rows),
            report::HistoryFloor::At(t) => {
                // If the initial fetch already reached back to (or before) the
                // earliest timestamp across all tiers, no older samples exist.
                if fetched_start <= t || t >= end {
                    rows.keep_last(n);
                    return Ok(rows);
                }
                Some(t)
            }
            report::HistoryFloor::Unknown => None,
        };
        let mut from = end - LOOK_BACK;
        if let Some(t) = earliest {
            from = from.max(t);
        }
        if from < end {
            let bounds = if !src.is_remote() {
                src.local_last_cpu_minute(from, end)?
            } else {
                let f = src.query(&["cpu"], from - from.rem_euclid(60), end, 60)?;
                let has = |i: usize| f.series[0].buckets[i].n > 0;
                (0..f.nb as usize).rev().find(|&i| has(i)).map(|i| {
                    let last = f.start + (i as i64 + 1) * 60;
                    // no point looking back past the first minute with data
                    let first = f.start + (0..f.nb as usize).find(|&i| has(i)).unwrap_or(0) as i64 * 60;
                    (first, last)
                })
            };
            if let Some((first, last)) = bounds {
                let slot = if !src.is_remote() { src.local_slot((last - want.max(120)).max(first), src.interval.max(1)) as i64 } else { iv };
                let tier_want = (n as i64 + 2).saturating_mul(slot).min(MAX_WINDOW);
                let mut w = want.max(tier_want).max(120);
                let target_end = last.min(end);
                // Reuse already-fetched slices when the window overlaps [fetched_start, end),
                // fetching only the earlier prefix that has not been read yet.
                let mut covered_start = if target_end >= fetched_start {
                    fetched_start
                } else {
                    rows = Rows::default();
                    target_end
                };
                loop {
                    let start = (last - w).max(first);
                    let aligned_start = start - start.rem_euclid(iv);
                    if aligned_start < covered_start {
                        let prefix = fetch(src, cols, aligned_start, covered_start)?;
                        rows.prepend(prefix);
                        covered_start = aligned_start;
                    }
                    if rows.len() >= n || w >= MAX_WINDOW || start <= first {
                        break;
                    }
                    w = (w * 4).min(MAX_WINDOW);
                }
            }
        }
    }
    rows.keep_last(n);
    Ok(rows)
}

/// How rows are printed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Table,
    /// one JSON object a line
    Ndjson,
    /// one document (`show` only: it has an end)
    Json,
}

fn json_keys_for(cols: &Cols, style: Style) -> (Vec<String>, usize) {
    if style == Style::Table {
        return (Vec::new(), 0);
    }
    let keys: Vec<String> = cols.query.iter().map(|n| format!(",{}:", json::quote(n))).collect();
    let cap = 64 + keys.iter().map(|k| k.len() + 10).sum::<usize>();
    (keys, cap)
}

/// Prints rows: as a table with a date line whenever the local date
/// changes, or as JSON.
struct Printer {
    cols: Cols,
    style: Style,
    day: Option<(i32, u32, u32)>,
    clock: MinuteClock,
    /// Precomputed `,"<escaped-name>":` key prefixes for JSON/NDJSON rows.
    json_keys: Vec<String>,
    /// Estimated byte size of one JSON row for upfront buffer reservation.
    json_row_cap: usize,
}

impl Printer {
    fn new(cols: Cols, style: Style) -> Printer {
        let (json_keys, json_row_cap) = json_keys_for(&cols, style);
        Printer { cols, style, day: None, clock: MinuteClock::new(Zone::Local), json_keys, json_row_cap }
    }

    fn set_cols(&mut self, cols: Cols) -> bool {
        let changed = cols.query != self.cols.query;
        self.cols = cols;
        if changed {
            let (json_keys, json_row_cap) = json_keys_for(&self.cols, self.style);
            self.json_keys = json_keys;
            self.json_row_cap = json_row_cap;
        }
        changed
    }

    /// `{"time":"...","unix":N,"cpu":12.5,...}`: the series read for the
    /// table, by name (null: no value).
    fn json_row(&mut self, out: &mut Vec<u8>, t: i64, raw: &[i32], scales: &[u32]) {
        out.reserve(self.json_row_cap);
        let tm = self.clock.at(t);
        out.extend_from_slice(b"{\"time\":\"");
        report::push_4d(out, tm.year);
        out.push(b'-');
        report::push_2d(out, tm.mon);
        out.push(b'-');
        report::push_2d(out, tm.mday);
        out.push(b'T');
        report::push_2d(out, tm.hour);
        out.push(b':');
        report::push_2d(out, tm.min);
        out.push(b':');
        report::push_2d(out, tm.sec);
        out.extend_from_slice(self.clock.offset().as_bytes());
        out.extend_from_slice(b"\",\"unix\":");
        report::push_i64(out, t);
        for ((key, &v), &sc) in self.json_keys.iter().zip(raw).zip(scales) {
            out.extend_from_slice(key.as_bytes());
            if v != proto::NONE {
                report::push_scaled(out, v, sc);
            } else {
                out.extend_from_slice(b"null");
            }
        }
        out.push(b'}');
    }

    fn print(&mut self, out: &mut dyn Write, rows: &Rows) -> io::Result<()> {
        let total = rows.len();
        if total == 0 {
            return out.flush();
        }
        if self.style == Style::Table {
            let mut s = String::with_capacity(total.min(512) * 140);
            let mut cell = String::with_capacity(24);
            let mut vals: Vec<Option<f64>> = Vec::with_capacity(self.cols.query.len());
            rows.for_each(|_, t, raw, scales| {
                vals.clear();
                vals.extend(raw.iter().zip(scales).map(|(&v, &sc)| (v != proto::NONE).then(|| v as f64 / sc as f64)));
                let tm = self.clock.at(t);
                if self.day != Some((tm.year, tm.mon, tm.mday)) {
                    self.day = Some((tm.year, tm.mon, tm.mday));
                    let _ = writeln!(s, "-- {:04}-{:02}-{:02}", tm.year, tm.mon, tm.mday);
                }
                self.cols.row_vals_into(&tm, &vals, &mut cell, &mut s);
                s.push('\n');
                if s.len() >= 65536 {
                    out.write_all(s.as_bytes())?;
                    s.clear();
                }
                Ok(())
            })?;
            if !s.is_empty() {
                out.write_all(s.as_bytes())?;
            }
            return out.flush();
        }
        let mut buf = Vec::with_capacity(total.saturating_mul(self.json_row_cap).min(128 * 1024));
        let trailing_comma = self.style == Style::Json;
        rows.for_each(|i, t, raw, scales| {
            self.json_row(&mut buf, t, raw, scales);
            if trailing_comma && i + 1 < total {
                buf.push(b',');
            }
            buf.push(b'\n');
            if buf.len() >= 65536 {
                out.write_all(&buf)?;
                buf.clear();
            }
            Ok(())
        })?;
        if !buf.is_empty() {
            out.write_all(&buf)?;
        }
        out.flush()
    }
}

/// The samples `-n` takes at most (the parser checks it).
pub const MAX_SAMPLES: u64 = 100_000;

/// The options of `bedside show` and `bedside tail`.
#[derive(Clone, Copy, Debug)]
pub struct Opts<'a> {
    pub n: usize,
    /// `tail`: then follow new samples
    pub follow: bool,
    /// `show --until`: the samples up to then, not to now
    pub until: Option<&'a str>,
    pub style: Style,
}

/// `bedside show` and `bedside tail`.
pub fn run(cfg: &Config, host: Option<&str>, opts: Opts) -> io::Result<()> {
    let mut so = io::stdout().lock();
    match show_to(&mut so, cfg, host, opts) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

/// How often `bedside tail` refreshes `INFO` to pick up live `power_est` updates.
const INFO_REFRESH_S: i64 = 60;

fn cols_of(src: &Source) -> Cols {
    let mut c = Cols::new(&src.names, &|i| src.get(&format!("if.{i}")).map(str::to_string));
    c.apply_power_info(src);
    c
}

pub fn show_to(out: &mut dyn Write, cfg: &Config, host: Option<&str>, opts: Opts) -> io::Result<()> {
    let mut src = if opts.follow { Source::open_unsubscribed(cfg, host)? } else { Source::open(cfg, host)? };
    let now = report::parse_until_in(opts.until, &Zone::Local)?;
    let mut p = Printer::new(cols_of(&src), opts.style);
    let rows = latest(&mut src, &p.cols, opts.n, now)?;
    if rows.is_empty() && !opts.follow {
        crate::elog!("no samples {} (is the daemon running? see bedside status)", if opts.until.is_some() { "in the week before that" } else { "yet" });
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NoSamples"));
    }
    match opts.style {
        Style::Table => writeln!(out, "{}", p.cols.header())?,
        Style::Ndjson => {}
        Style::Json => writeln!(out, "{{\"host\":{},\"interval\":{},\"samples\":[", json::quote(&src.label), src.interval)?,
    }
    p.print(out, &rows)?;
    if opts.style == Style::Json {
        writeln!(out, "]}}")?;
    }
    if opts.follow {
        let last = rows.last_time().unwrap_or_else(|| sys::now() - src.interval.max(1) as i64);
        follow(out, cfg, host, src, p, last)?;
    }
    Ok(())
}

/// Initial and maximum delay between `bedside tail` reconnect attempts while
/// the daemon is away (ramps 100 -> 200 -> 400 -> 800 -> 1000 ms).
const RECONNECT_MIN_MS: u64 = 100;
const RECONNECT_MAX_MS: u64 = 1000;

fn next_reconnect_ms(cur_ms: u64) -> u64 {
    cur_ms.saturating_mul(2).clamp(RECONNECT_MIN_MS, RECONNECT_MAX_MS)
}

/// Wait for `wait_ms` while watching `cn` for peer EOF/error so `tail` notices
/// a stopped daemon immediately instead of sleeping through the rest of the
/// sample interval.
fn wait_live_conn(cn: &mut proto::Conn, wait_ms: u64) -> io::Result<()> {
    let until = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    loop {
        let rem = until.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            return Ok(());
        }
        match cn.fill(Some(rem)) {
            Ok(proto::Fill::WouldBlock) => return Ok(()),
            Ok(proto::Fill::Eof) => return Err(cn.eof_error().into()),
            Ok(proto::Fill::Ready) => {
                if cn.poll_frame_ref().map_err(io::Error::from)?.is_some() {
                    return Ok(());
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn wait_live(src: &mut Source<'_>, wait_ms: u64) -> io::Result<()> {
    let Some(cn) = &mut src.conn else {
        std::thread::sleep(std::time::Duration::from_millis(wait_ms));
        return Ok(());
    };
    wait_live_conn(cn, wait_ms)
}

/// `tail`: print each sample after `last` as it comes. While the daemon is
/// away (it restarts, or never ran) nothing new is recorded, so this waits
/// for it, then goes on from the last sample printed.
fn follow<'a>(out: &mut dyn Write, cfg: &'a Config, host: Option<&'a str>, src: Source<'a>, mut p: Printer, mut last: i64) -> io::Result<()> {
    let mut iv = src.interval.max(1) as i64;
    let at = host.unwrap_or(&cfg.socket);
    let mut live = Some(src).filter(Source::is_remote);
    let mut last_info = sys::now();
    let mut reconnect_ms = RECONNECT_MIN_MS;
    if live.is_none() {
        crate::elog!("no daemon at {at}: waiting for it");
    }
    loop {
        if let Some(s) = &mut live {
            if let Err(e) = wait_live(s, 1000 * iv as u64) {
                live = None;
                reconnect_ms = RECONNECT_MIN_MS;
                crate::elog!("lost the daemon at {at} ({}): waiting for it", crate::procs::no_controls(proto::why(&e), ' '));
                continue;
            }
        } else {
            std::thread::sleep(std::time::Duration::from_millis(reconnect_ms));
            reconnect_ms = next_reconnect_ms(reconnect_ms);
        }
        let now = sys::now();
        let src = match &mut live {
            Some(s) => {
                if now.saturating_sub(last_info) >= INFO_REFRESH_S {
                    last_info = now;
                    if s.refresh_info().is_ok() {
                        p.cols.apply_power_info(s);
                    }
                }
                s
            }
            None => match Source::reconnect(cfg, host) {
                Ok(s) => {
                    iv = s.interval.max(1) as i64;
                    last_info = now;
                    reconnect_ms = RECONNECT_MIN_MS;
                    // Refresh columns and power model even when query names are unchanged.
                    let changed = p.set_cols(cols_of(&s));
                    if changed && p.style == Style::Table {
                        writeln!(out, "{}", p.cols.header())?;
                    }
                    live.insert(s)
                }
                // waiting does not help with these
                Err(e @ (proto::ConnError::Auth(_) | proto::ConnError::Version { .. })) => return Err(e.into()),
                Err(_) => continue,
            },
        };
        // what a query reaches at full resolution, after a long absence
        let from = (last + 1).max(now - MAX_SAMPLES as i64 * iv);
        match fetch(src, &p.cols, from, now - now.rem_euclid(iv) + iv) {
            Ok(mut rows) => {
                rows.drop_le(last);
                if let Some(t) = rows.last_time() {
                    last = t;
                }
                p.print(out, &rows)?;
            }
            Err(e) => {
                live = None;
                reconnect_ms = RECONNECT_MIN_MS;
                crate::elog!("lost the daemon at {at} ({}): waiting for it", crate::procs::no_controls(proto::why(&e), ' '));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "storage")]
    use crate::db::Db;
    use crate::series::Registry;
    use crate::store::{Tiers, TmpDir};

    #[cfg(feature = "storage")]
    fn opts(n: usize) -> Opts<'static> {
        Opts { n, follow: false, until: None, style: Style::Table }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn hms(t: i64) -> String {
        let tm = sys::local_tm(t);
        format!("{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec)
    }

    #[test]
    fn tail_reconnect_delay_ramps_to_one_second() {
        let mut d = RECONNECT_MIN_MS;
        let mut seq = vec![d];
        for _ in 0..5 {
            d = next_reconnect_ms(d);
            seq.push(d);
        }
        assert_eq!(seq, [100, 200, 400, 800, 1000, 1000]);
    }

    #[cfg(unix)]
    #[test]
    fn wait_live_wakes_immediately_on_peer_eof() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut cn = proto::Conn::new(proto::Stream::Local(a));
        drop(b);
        let t0 = std::time::Instant::now();
        assert!(wait_live_conn(&mut cn, 5_000).is_err());
        assert!(t0.elapsed() < std::time::Duration::from_secs(1), "woke slowly: {:?}", t0.elapsed());
    }

    #[test]
    fn module_watts_in_show() {
        let cols = Cols::new(&names(&["cpu", "p.module", "p.module.5v"]), &|_| None);
        let row = cols.row(0, &|n| (n == "p.module").then_some(12.0));
        assert_eq!(row.split_whitespace().rev().nth(1), Some("12"));

        let est = Cols::new(&names(&["cpu", "p.sys"]), &|_| None).with_power_est(true);
        let row_est = est.row(0, &|n| (n == "p.sys").then_some(3.2));
        assert_eq!(row_est.split_whitespace().rev().nth(1), Some("≈3.2"), "{row_est}");
    }

    #[test]
    fn battery_discharge_watts_in_show() {
        let cols = Cols::new(&names(&["cpu", "batt.w"]), &|_| None);
        let dis = cols.row(0, &|n| (n == "batt.w").then_some(-6.8));
        assert_eq!(dis.split_whitespace().rev().nth(1), Some("7"), "{dis}");
        let chg = cols.row(0, &|n| (n == "batt.w").then_some(22.0));
        assert_eq!(chg.split_whitespace().rev().nth(1), Some("-"), "{chg}");

        // With a calibrated 2D battery model, AC samples show ≈W (including GPU),
        // while discharging samples still show exact battery watts without ≈.
        let modeled = Cols::new(&names(&["cpu", "batt.w", "q0.u", "q0.t"]), &|_| None).with_batt_model(Some((4.0, 20.0)), 10.0);
        let ac_idle = modeled.row(0, &|n| match n {
            "cpu" => Some(10.0),
            "batt.w" => Some(0.0),
            "q0.u" => Some(20.0),
            _ => None,
        });
        // 4.0 + 20.0 * 0.10 + 10.0 * 0.20 = 8.0 W
        assert_eq!(ac_idle.split_whitespace().rev().nth(1), Some("≈8.0"), "{ac_idle}");
        let ac_load = modeled.row(0, &|n| match n {
            "cpu" => Some(50.0),
            "batt.w" => Some(0.0),
            "q0.u" => Some(50.0),
            _ => None,
        });
        // 4.0 + 20.0 * 0.50 + 10.0 * 0.50 = 19.0 W (>=10 -> integer)
        assert_eq!(ac_load.split_whitespace().rev().nth(1), Some("≈19"), "{ac_load}");
        let dis_modeled = modeled.row(0, &|n| match n {
            "cpu" => Some(50.0),
            "batt.w" => Some(-11.4),
            "q0.u" => Some(50.0),
            _ => None,
        });
        assert_eq!(dis_modeled.split_whitespace().rev().nth(1), Some("11"), "{dis_modeled}");
    }

    #[test]
    fn qualcomm_gpu_in_show() {
        let cols = Cols::new(&names(&["cpu", "t.cpu", "q0.u", "q0.t", "q0.sm"]), &|_| None);
        let row = cols.row(0, &|n| match n {
            "t.cpu" => Some(34.0),
            "q0.t" => Some(29.0),
            "q0.u" => Some(12.0),
            _ => None,
        });
        assert!(row.ends_with("    34      -      -/29/12"), "{row}");
    }

    #[test]
    fn linux_columns_and_row() {
        let all = names(&[
            "cpu", "cpu.usr", "cpu.sys", "cpu.iow", "cpu.max", "cpu.nbusy", "c.0", "load1", "mem.avail", "swap.used", "psi.mem", "stall.mem", "stall.io",
            "d.sda.r", "d.sda.w", "d.sda.u", "d.nvme0n1.r", "d.nvme0n1.w", "n.eth0.rx", "n.eth0.tx", "n.eth0.rxtot", "n.tailscale0.rx", "n.tailscale0.tx",
            "t.cpu", "g0.pw", "g0.t", "g0.u", "p.pkg",
        ]);
        let kind = |i: &str| (i == "tailscale0").then(|| "tailscale".to_string());
        let c = Cols::new(&all, &kind);
        assert_eq!(c.press, Press::Stall);
        assert_eq!(&c.query[c.idx_disk_r.clone()], names(&["d.nvme0n1.r", "d.sda.r"]).as_slice());
        assert_eq!(&c.query[c.idx_net_rx.clone()], names(&["n.eth0.rx"]).as_slice(), "tunnels and totals are not counted");
        // COR-074: AMD GPU falls back from legacy t.agpu to a0.t.
        let amd = Cols::new(&names(&["cpu", "a0.pw", "a0.t", "a0.u"]), &|_| None);
        let [iw, it, iu] = amd.idx_gpu.expect("amd gpu columns");
        assert_eq!((amd.query[iw].as_str(), amd.query[it].as_str(), amd.query[iu].as_str()), ("a0.pw", "a0.t", "a0.u"));
        assert!(c.query.contains(&"g0.u".to_string()) && c.query.contains(&"p.pkg".to_string()));
        assert_eq!(c.header(), "time      cpu% core% busy     u/s/io%  load availG swapG stall m/io disk r/w MB/s net rx/tx MB/s  tCPU      W   gpu W/°C/%");
        let vals = [
            ("cpu", 45.7),
            ("cpu.max", 99.6),
            ("cpu.nbusy", 3.0),
            ("cpu.usr", 30.0),
            ("cpu.sys", 12.0),
            ("cpu.iow", 3.0),
            ("load1", 7.25),
            ("mem.avail", 20480.0),
            ("swap.used", 512.0),
            ("stall.mem", 12.0),
            ("stall.io", 240.0),
            ("d.sda.r", 1024.0),
            ("d.nvme0n1.r", 512.0),
            ("d.sda.w", 2048.0),
            ("n.eth0.rx", 3072.0),
            ("n.eth0.tx", 100.0),
            ("n.tailscale0.rx", 99999.0),
            ("t.cpu", 71.0),
            ("g0.pw", 312.4),
            ("g0.t", 66.0),
            ("g0.u", 98.0),
            ("p.pkg", 88.1),
        ];
        let get = |n: &str| vals.iter().find(|v| v.0 == n).map(|v| v.1);
        let t = 1_796_594_405;
        assert_eq!(
            c.row(t, &get),
            format!("{}    46   100    3     30/12/3   7.2   20.0   0.5     12/240       1.5/2.0        3.0/0.1    71     88    312/66/98", hms(t))
        );
        // a sample where nothing but cpu was measured
        let only = |n: &str| (n == "cpu").then_some(1.0);
        assert_eq!(
            c.row(t, &only),
            format!("{}     1     -    -       -/-/-     -      -     -        -/-           -/-            -/-     -      -        -/-/-", hms(t))
        );
    }

    #[test]
    fn macos_columns() {
        let all = names(&[
            "cpu", "cpu.max", "mem.press", "d.disk0.r", "d.disk0.w", "d.disk4.r", "d.disk4.w", "n.en0.rx", "n.en0.tx", "p.sys", "p.gpu", "m0.t", "m0.u",
        ]);
        let c = Cols::new(&all, &|_| None);
        assert_eq!(c.press, Press::Level);
        assert!(c.header().contains(" mem press "));
        let vals = [("mem.press", 2.0), ("d.disk0.r", 1024.0), ("d.disk4.r", 1024.0), ("p.sys", 14.2), ("p.gpu", 1.4), ("m0.u", 12.0)];
        let get = |n: &str| vals.iter().find(|v| v.0 == n).map(|v| v.1);
        let row = c.row(0, &get);
        assert!(row.contains("       warn         2.0/-  "), "{row}");
        assert!(row.ends_with("     14       1/-/12"), "{row}");
        // when mem.press.pct is present, show prints the 0-100 percentage
        let all_pct = names(&["cpu", "mem.press", "mem.press.pct"]);
        let cp = Cols::new(&all_pct, &|_| None);
        assert_eq!(cp.press, Press::Level);
        let row_pct = cp.row(0, &|n| match n {
            "mem.press" => Some(1.0),
            "mem.press.pct" => Some(25.0),
            _ => None,
        });
        assert!(row_pct.contains("        25% "), "{row_pct}");
    }

    #[test]
    fn windows_columns_pair_igpu_with_p_gpu_and_fallback_to_p_cpu() {
        let all = names(&["cpu", "cpu.max", "g0.u", "p.gpu", "p.cpu"]);
        let c = Cols::new(&all, &|_| None);
        let vals = [("cpu", 12.0), ("cpu.max", 40.0), ("g0.u", 18.0), ("p.gpu", 2.4), ("p.cpu", 4.6)];
        let get = |n: &str| vals.iter().find(|v| v.0 == n).map(|v| v.1);
        let row = c.row(0, &get);
        assert!(row.ends_with("      5       2/-/18"), "{row}");
    }

    #[test]
    fn rows_skip_empty_buckets() {
        let mut res = QueryResult::new(&["cpu", "load1"], 1000, 1004, 1, "raw");
        res.series[0].scale = 10;
        res.series[1].scale = 100;
        res.series[0].aggs[0].add_raw(55);
        res.series[1].aggs[2].add_raw(150);
        let mut rows = Rows::default();
        rows.push_frame(&RFrame::from_result(&res));
        let mut got = Vec::new();
        rows.for_each(|_, t, raw, scales| {
            let vals: Vec<Option<f64>> = raw.iter().zip(scales).map(|(&v, &sc)| (v != proto::NONE).then(|| v as f64 / sc as f64)).collect();
            got.push((t, vals));
            Ok(())
        })
        .unwrap();
        assert_eq!(got, vec![(1000, vec![Some(5.5), None]), (1002, vec![None, Some(1.5)])]);
    }

    /// Without a daemon `show` reads the chunk files and the WAL: the last
    /// samples before a crash are there before the daemon starts again.
    #[cfg(feature = "storage")]
    #[test]
    fn show_reads_the_wal_when_no_daemon_runs() {
        let dir = TmpDir::new("show");
        let now = sys::now();
        let mut cfg = Config { data_dir: dir.0.join("data"), socket: dir.0.join("no.sock").to_string_lossy().into_owned(), ..Config::default() };
        cfg.interval = 1;
        cfg.tiers = Tiers::default();
        cfg.tiers.raw.interval = 1;
        let first = now - 40;
        {
            let mut reg = Registry::new();
            let mut db = Db::new(&cfg.data_dir, cfg.tiers).unwrap();
            db.quiet = true;
            db.recover(&mut reg, first).unwrap();
            reg.add("cpu", 10);
            reg.add("cpu.max", 10);
            reg.add("mem.avail", 1);
            // (an hour boundary on the way seals a chunk file, as in the daemon)
            for t in first..first + 30 {
                db.append(&mut reg, t, &[(t - first) * 10, 990, 4096]).unwrap();
            }
            db.sync();
        }
        let mut out = Vec::new();
        show_to(&mut out, &cfg, None, opts(5)).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("time      cpu% core%"), "{text}");
        assert!(lines[1].starts_with("-- "), "{text}");
        let rows = &lines[lines.len() - 5..];
        assert_eq!(rows.len(), 5);
        let last = first + 29;
        assert!(rows[4].starts_with(&format!("{}    29    99", hms(last))), "{text}");
        assert!(rows[0].starts_with(&format!("{}    25", hms(last - 4))), "{text}");
        assert!(rows[4].contains("   4.0 "), "{text}");
        // nothing recorded: an error, not an empty table
        let empty = Config { data_dir: dir.0.join("empty"), ..cfg.clone() };
        assert!(show_to(&mut Vec::new(), &empty, None, opts(5)).is_err());
    }

    #[test]
    fn rows_compact_store_keep_last_and_drop_le() {
        let mut r1 = QueryResult::new(&["cpu", "load1"], 1000, 1004, 1, "raw");
        r1.series[0].scale = 10;
        r1.series[1].scale = 100;
        r1.series[0].aggs[0].add_raw(100);
        r1.series[0].aggs[2].add_raw(200);
        r1.series[1].aggs[2].add_raw(50);
        let empty = QueryResult::new(&["cpu", "load1"], 1004, 1008, 1, "raw");
        let mut r2 = QueryResult::new(&["cpu", "load1"], 1008, 1011, 1, "raw");
        r2.series[0].scale = 1; // different scale in a later slice
        r2.series[1].scale = 100;
        r2.series[0].aggs[0].add_raw(30);
        r2.series[0].aggs[2].add_raw(40);
        r2.series[1].aggs[2].add_raw(75);

        let mut rows = Rows::default();
        rows.push_frame(&RFrame::from_result(&r1));
        rows.push_frame(&RFrame::from_result(&empty));
        rows.push_frame(&RFrame::from_result(&r2));
        assert_eq!(rows.slices.len(), 2, "empty slice is not stored");
        assert_eq!((rows.len(), rows.last_time()), (4, Some(1010)));

        rows.keep_last(3);
        assert_eq!(rows.len(), 3);
        rows.drop_le(1008);
        assert_eq!((rows.len(), rows.last_time()), (1, Some(1010)));

        let mut got = Vec::new();
        rows.for_each(|i, t, raw, scales| {
            let vals: Vec<Option<f64>> = raw.iter().zip(scales).map(|(&v, &sc)| (v != proto::NONE).then(|| v as f64 / sc as f64)).collect();
            got.push((i, t, vals));
            Ok(())
        })
        .unwrap();
        assert_eq!(got, vec![(0, 1010, vec![Some(40.0), Some(0.75)])]);
    }

    /// Lookback clamping via `CHANGES`: a huge `-n` on a fresh daemon clamps
    /// to `history.oldest` (never querying 27.8h of empty buckets), while a
    /// daemon with older history behind a gap still returns the real samples.
    #[cfg(unix)]
    #[test]
    fn show_clamps_huge_n_on_short_history_and_preserves_older_history() {
        use std::io::Read;
        let dir = TmpDir::new("show-clamp");
        let now: i64 = 1_800_000_000;

        let run_case = |tag: &str, oldest: i64, sample_times: Vec<i64>| -> (Vec<(i64, i64, u32)>, Vec<i64>) {
            let sock = std::path::PathBuf::from(format!("/tmp/bs-show-{}-{tag}.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock);
            let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let samples = sample_times;
            let serve = std::thread::spawn(move || {
                let mut queries: Vec<(i64, i64, u32)> = Vec::new();
                // Source::open pipelines INFO+SUBSCRIBE over a single connection
                let (mut c, _) = listener.accept().unwrap();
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
                        proto::req::INFO => proto::frame(&mut b, proto::resp::INFO, b"host=mock\nproto=4\ninterval=1\ncaps=changes\n"),
                        proto::req::SUBSCRIBE => proto::frame(&mut b, proto::resp::DIRECTORY, b"\x01\0\0\0\x01\0\x03\0cpu\x0a\0\0\0"),
                        proto::req::CHANGES => {
                            let mut ch = proto::changes::Changes::default();
                            ch.t = now;
                            ch.full = true;
                            ch.history_from = Some(oldest);
                            ch.history_oldest = [Some(oldest), Some(oldest), Some(oldest)];
                            let mut txt = String::new();
                            proto::changes::write(&mut txt, &ch);
                            proto::frame(&mut b, proto::resp::CHANGES, txt.as_bytes());
                        }
                        proto::req::QUERY => {
                            let q = proto::decode_query(&p).unwrap();
                            queries.push((q.start, q.stop, q.step));
                            let names: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                            let mut res = QueryResult::new(&names, q.start, q.stop, q.step.max(1), "raw");
                            res.series[0].scale = 10;
                            for &st in &samples {
                                if st >= q.start && st < q.stop {
                                    let idx = ((st - q.start) / q.step.max(1) as i64) as usize;
                                    if let Some(a) = res.series[0].aggs.get_mut(idx) {
                                        a.add_raw(420);
                                        a.add_secs(1);
                                    }
                                }
                            }
                            proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                        }
                        other => panic!("unexpected request {other}"),
                    }
                    c.write_all(&b).unwrap();
                }
                queries
            });

            let cfg = Config { data_dir: dir.0.clone(), socket: sock.to_string_lossy().into_owned(), interval: 1, ..Config::default() };
            let mut src = Source::open(&cfg, None).unwrap();
            let cols = cols_of(&src);
            let rows = latest(&mut src, &cols, 100_000, now).unwrap();
            drop(src);
            let _ = std::fs::remove_file(&sock);
            let mut times = Vec::new();
            rows.for_each(|_, t, _, _| {
                times.push(t);
                Ok(())
            })
            .unwrap();
            (serve.join().unwrap(), times)
        };

        // Case 1: fresh 30-second-old daemon — `show -n 100000` clamps to `oldest`
        // (1 query covering <= 32s, no 27.8h scan and no 7-day LOOK_BACK fallback).
        let short_samples = vec![now - 3, now - 2, now - 1];
        let (queries, got_times) = run_case("short", now - 30, short_samples.clone());
        assert_eq!(got_times, short_samples);
        assert_eq!(queries.len(), 1, "expected 1 clamped query, got {queries:?}");
        assert!(queries[0].0 >= now - 30, "query start {} not clamped to {}", queries[0].0, now - 30);

        // Case 2: daemon with older history behind a 3-day gap — real samples
        // are NOT truncated and are recovered via the clamped lookback.
        let old_t = now - 3 * 86400;
        let old_samples = vec![old_t, old_t + 1, old_t + 2];
        let (queries, got_times) = run_case("old", old_t - 60, old_samples.clone());
        assert_eq!(got_times, old_samples);
        assert!(queries.iter().all(|&(s, _, _)| s >= old_t - 120), "queries went before oldest: {queries:?}");

        // Case 3: 30-second tail gap — fallback reuses the initial fetch and
        // queries only the non-overlapping earlier prefix.
        let (queries, got_times) = {
            let sock = std::path::PathBuf::from(format!("/tmp/bs-show-{}-tailgap.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock);
            let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let samples: Vec<i64> = (now - 180..now - 30).collect();
            let oldest = now - 3600;
            let serve = std::thread::spawn(move || {
                let mut queries: Vec<(i64, i64, u32)> = Vec::new();
                let (mut c, _) = listener.accept().unwrap();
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
                        proto::req::INFO => proto::frame(&mut b, proto::resp::INFO, b"host=mock\nproto=4\ninterval=1\ncaps=changes\n"),
                        proto::req::SUBSCRIBE => proto::frame(&mut b, proto::resp::DIRECTORY, b"\x01\0\0\0\x01\0\x03\0cpu\x0a\0\0\0"),
                        proto::req::CHANGES => {
                            let mut ch = proto::changes::Changes::default();
                            ch.t = now;
                            ch.full = true;
                            ch.history_from = Some(oldest);
                            ch.history_oldest = [Some(oldest), Some(oldest), Some(oldest)];
                            let mut txt = String::new();
                            proto::changes::write(&mut txt, &ch);
                            proto::frame(&mut b, proto::resp::CHANGES, txt.as_bytes());
                        }
                        proto::req::QUERY => {
                            let q = proto::decode_query(&p).unwrap();
                            queries.push((q.start, q.stop, q.step));
                            let names: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                            let mut res = QueryResult::new(&names, q.start, q.stop, q.step.max(1), "raw");
                            res.series[0].scale = 10;
                            for &st in &samples {
                                if st >= q.start && st < q.stop {
                                    let idx = ((st - q.start) / q.step.max(1) as i64) as usize;
                                    if let Some(a) = res.series[0].aggs.get_mut(idx) {
                                        a.add_raw(420);
                                        a.add_secs(1);
                                    }
                                }
                            }
                            proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                        }
                        other => panic!("unexpected request {other}"),
                    }
                    c.write_all(&b).unwrap();
                }
                queries
            });

            let cfg = Config { data_dir: dir.0.clone(), socket: sock.to_string_lossy().into_owned(), interval: 1, ..Config::default() };
            let mut src = Source::open(&cfg, None).unwrap();
            let cols = cols_of(&src);
            let rows = latest(&mut src, &cols, 100, now).unwrap();
            drop(src);
            let _ = std::fs::remove_file(&sock);
            let mut times = Vec::new();
            rows.for_each(|_, t, _, _| {
                times.push(t);
                Ok(())
            })
            .unwrap();
            (serve.join().unwrap(), times)
        };
        assert_eq!(got_times, (now - 130..now - 30).collect::<Vec<_>>());
        let raw_queries: Vec<(i64, i64)> = queries.iter().filter(|q| q.2 == 1).map(|q| (q.0, q.1)).collect();
        assert_eq!(raw_queries.len(), 3, "expected initial + two non-overlapping prefix queries, got {queries:?}");
        for pair in raw_queries.windows(2) {
            assert_eq!(pair[1].1, pair[0].0, "prefix query must end where previous query started: {raw_queries:?}");
        }
    }

    /// Reference JSON row formatter matching the original `Zone::Local.iso` +
    /// `json::quote` + `f64` `Display` behavior byte-for-byte.
    fn ref_json_row(cols: &Cols, t: i64, raw: &[i32], scales: &[u32]) -> String {
        let mut s = format!("{{\"time\":{},\"unix\":{t}", json::quote(&Zone::Local.iso(t)));
        for ((n, &v), &sc) in cols.query.iter().zip(raw).zip(scales) {
            if v != proto::NONE {
                let f = v as f64 / sc.max(1) as f64;
                let _ = write!(s, ",{}:{f}", json::quote(n));
            } else {
                let _ = write!(s, ",{}:null", json::quote(n));
            }
        }
        s.push('}');
        s
    }

    #[test]
    fn json_and_ndjson_formatting_parity() {
        // Include special characters in disk/net series names to verify JSON escaping.
        let cols = Cols::new(&names(&["cpu", "load1", "mem.avail", "t.cpu", "d.a\"b\\c.r", "n.eth\t0.rx", "p.pkg"]), &|_| None);
        let ncols = cols.query.len();
        // Cover scales 1, 10, 100, 1000, and non-power-of-10 fallback (4).
        let scales: Vec<u32> = (0..ncols).map(|i| [1, 10, 100, 1000, 4][i % 5]).collect();
        // Timestamps spanning same-minute, minute boundary, and US/EU DST transition windows.
        let timestamps: Vec<i64> = [
            1_772_953_195..=1_772_953_205, // 2026-03-08 06:59:55..07:00:05 UTC
            1_772_963_995..=1_772_964_005, // 2026-03-08 09:59:55..10:00:05 UTC (US Pacific spring forward)
            1_774_745_995..=1_774_746_005, // 2026-03-29 00:59:55..01:00:05 UTC (Europe/London spring forward)
            1_793_523_595..=1_793_523_605, // 2026-11-01 08:59:55..09:00:05 UTC (US Pacific fall back)
        ]
        .into_iter()
        .flatten()
        .collect();
        let sample_vals: [i32; 14] = [0, 1, -1, 9, 10, -10, 105, -105, 1000, 1050, -1005, i32::MAX, i32::MIN + 1, proto::NONE];
        let mut vals = Vec::with_capacity(timestamps.len() * ncols);
        for (r, _) in timestamps.iter().enumerate() {
            for c in 0..ncols {
                vals.push(sample_vals[(r + c * 3) % sample_vals.len()]);
            }
        }
        let rows = Rows { slices: vec![SliceRows { times: timestamps.clone(), scales: scales.clone(), vals: vals.clone() }], total: timestamps.len(), skip: 0 };

        for style in [Style::Json, Style::Ndjson] {
            let mut p = Printer::new(Cols::new(&names(&["cpu", "load1", "mem.avail", "t.cpu", "d.a\"b\\c.r", "n.eth\t0.rx", "p.pkg"]), &|_| None), style);
            let mut out = Vec::new();
            p.print(&mut out, &rows).unwrap();
            let got = String::from_utf8(out).unwrap();
            let mut expected = String::new();
            for (r, &t) in timestamps.iter().enumerate() {
                expected.push_str(&ref_json_row(&cols, t, &vals[r * ncols..(r + 1) * ncols], &scales));
                if style == Style::Json && r + 1 < timestamps.len() {
                    expected.push(',');
                }
                expected.push('\n');
            }
            assert_eq!(got, expected, "parity mismatch for {style:?}");
        }

        // Empty rows produce no bytes.
        let mut empty_out = Vec::new();
        Printer::new(cols, Style::Ndjson).print(&mut empty_out, &Rows::default()).unwrap();
        assert!(empty_out.is_empty());

        // `set_cols` refreshes precomputed JSON keys when columns change (e.g. tail reconnect).
        let cols1 = Cols::new(&names(&["cpu", "d.sda.r"]), &|_| None);
        let cols2 = Cols::new(&names(&["cpu", "d.nvme0.r", "p.pkg"]), &|_| None);
        let mut p = Printer::new(cols1, Style::Ndjson);
        assert!(p.set_cols(Cols::new(&names(&["cpu", "d.nvme0.r", "p.pkg"]), &|_| None)));
        assert!(!p.set_cols(Cols::new(&names(&["cpu", "d.nvme0.r", "p.pkg"]), &|_| None)));
        let r2_scales = vec![10u32; cols2.query.len()];
        let r2_vals: Vec<i32> = (0..cols2.query.len()).map(|i| if i % 2 == 0 { (i as i32) * 15 - 5 } else { proto::NONE }).collect();
        let r2 = Rows { slices: vec![SliceRows { times: vec![1_796_594_405], scales: r2_scales.clone(), vals: r2_vals.clone() }], total: 1, skip: 0 };
        let mut out2 = Vec::new();
        p.print(&mut out2, &r2).unwrap();
        assert_eq!(String::from_utf8(out2).unwrap(), format!("{}\n", ref_json_row(&cols2, 1_796_594_405, &r2_vals, &r2_scales)));
    }

    #[test]
    fn rows_push_result_matches_push_frame_and_prepend() {
        let mut has = Vec::new();
        let make_dense = |start: i64| {
            let mut r = QueryResult::new(&["cpu", "load1", "empty"], start, start + 4, 1, "raw");
            r.series[0].scale = 10;
            r.series[1].scale = 100;
            r.series[2].scale = 0; // normalized to 1
            for i in 0..4 {
                r.series[0].aggs[i].add_raw((i as i64 + 1) * 25);
                if i % 2 == 0 {
                    // Multi-sample average with rounding + negative values.
                    r.series[1].aggs[i].add_raw(-101);
                    r.series[1].aggs[i].add_raw(-102);
                }
            }
            r
        };
        let make_sparse = |start: i64| {
            let mut r = QueryResult::new(&["cpu", "load1", "empty"], start, start + 5, 1, "raw");
            r.series[0].scale = 10;
            r.series[1].scale = 100;
            r.series[0].aggs[1].add_raw(420);
            r.series[1].aggs[3].add_raw(75);
            r
        };

        let d = make_dense(1000);
        let empty = QueryResult::new(&["cpu", "load1", "empty"], 1004, 1008, 1, "raw");
        let sp = make_sparse(1008);

        let mut via_result = Rows::default();
        via_result.push_result(&d, &mut has);
        via_result.push_result(&empty, &mut has);
        via_result.push_result(&sp, &mut has);

        let mut via_frame = Rows::default();
        via_frame.push_frame(&RFrame::from_result(&d));
        via_frame.push_frame(&RFrame::from_result(&empty));
        via_frame.push_frame(&RFrame::from_result(&sp));

        let collect_rows = |rows: &Rows| {
            let mut out = Vec::new();
            rows.for_each(|i, t, raw, scales| {
                out.push((i, t, raw.to_vec(), scales.to_vec()));
                Ok(())
            })
            .unwrap();
            out
        };
        assert_eq!(collect_rows(&via_result), collect_rows(&via_frame));
        assert_eq!(via_result.len(), 6);

        // Prepend earlier slice onto a non-empty Rows (including after keep_last sets skip > 0).
        let mut tail = Rows::default();
        tail.push_result(&sp, &mut has);
        tail.keep_last(1); // skips first row (t=1009), keeping t=1011
        let mut prefix = Rows::default();
        prefix.push_result(&d, &mut has);
        tail.prepend(prefix);
        let got: Vec<i64> = collect_rows(&tail).into_iter().map(|(_, t, _, _)| t).collect();
        assert_eq!(got, vec![1000, 1001, 1002, 1003, 1011]);
    }

    /// Offline `fetch` (via `query_local_sliced`) matches `RFrame` query output
    /// bit-for-bit across multi-chunk raw spans, `1m` and `15m` rollups, open
    /// WAL data, and `latest()` tail-gap fallbacks.
    #[cfg(feature = "storage")]
    #[test]
    fn offline_fetch_and_latest_match_frame_path_across_tiers_gaps_and_wal() {
        let dir = TmpDir::new("show-local-sliced");
        let now = sys::now();
        // Align to an hour boundary so we seal 3 full raw chunks + leave an open WAL hour.
        let h0 = (now - 4 * 3600) - (now - 4 * 3600).rem_euclid(3600);
        let mut cfg = Config { data_dir: dir.0.join("data"), socket: dir.0.join("no.sock").to_string_lossy().into_owned(), ..Config::default() };
        cfg.interval = 1;
        cfg.tiers = Tiers::default();
        cfg.tiers.raw.interval = 1;

        {
            let mut reg = Registry::new();
            let mut db = Db::new(&cfg.data_dir, cfg.tiers).unwrap();
            db.quiet = true;
            db.recover(&mut reg, h0).unwrap();
            reg.add("cpu", 10);
            reg.add("load1", 100);
            reg.add("mem.avail", 1);
            reg.add("d.nvme0.r", 1);
            // 3 sealed raw chunks (h0..h0+3*3600) with a small internal hole in chunk 1,
            // plus 120s of open WAL in hour 3 (h0+3*3600..h0+3*3600+120).
            for hour in 0..3i64 {
                for s in (0..3600i64).step_by(30) {
                    if hour == 1 && (600..1200).contains(&s) {
                        continue;
                    }
                    let t = h0 + hour * 3600 + s;
                    db.append(&mut reg, t, &[((t - h0) % 1000) * 10, 125 + hour * 10, 8192, 512]).unwrap();
                }
            }
            for s in 0..120i64 {
                let t = h0 + 3 * 3600 + s;
                db.append(&mut reg, t, &[333, 250, 4096, 1024]).unwrap();
            }
            db.sync();
        }

        let collect = |rows: &Rows| {
            let mut out = Vec::new();
            rows.for_each(|_, t, raw, scales| {
                out.push((t, raw.to_vec(), scales.to_vec()));
                Ok(())
            })
            .unwrap();
            out
        };

        let compare_fetch = |cfg: &Config, start: i64, end: i64| {
            let mut src = Source::open(cfg, None).unwrap();
            let cols = cols_of(&src);
            let fast = fetch(&mut src, &cols, start, end).unwrap();
            let names: Vec<&str> = cols.query.iter().map(String::as_str).collect();
            let step = src.interval.max(1);
            let astart = start - start.rem_euclid(step as i64);
            let mut slow = Rows::default();
            report::query_time_sliced_ref(&mut src, &names, astart, end, step, |f| {
                slow.push_frame(f);
                Ok(())
            })
            .unwrap();
            let got = collect(&fast);
            assert_eq!(got, collect(&slow), "fetch mismatch for [{start}, {end})");
            got
        };

        // 1. Multi-chunk raw span + open WAL (mid-chunk start to mid-WAL end).
        let wal_end = h0 + 3 * 3600 + 120;
        let raw_span = compare_fetch(&cfg, h0 + 1234, wal_end + 10);
        assert!(raw_span.iter().any(|(t, _, _)| *t < h0 + 3600), "expected samples from chunk 0");
        assert!(raw_span.iter().any(|(t, _, _)| *t >= h0 + 3 * 3600), "expected samples from open WAL");

        // 2. 1m tier span (set raw retention shorter than h0 so pick_tier selects 1m).
        let mut cfg_1m = cfg.clone();
        cfg_1m.tiers.raw.retention = 60;
        let m1_span = compare_fetch(&cfg_1m, h0, h0 + 2 * 3600);
        assert!(!m1_span.is_empty(), "expected 1m rollup rows");

        // 3. 15m tier span (set raw and 1m retention shorter than h0 so pick_tier selects 15m).
        let mut cfg_15m = cfg.clone();
        cfg_15m.tiers.raw.retention = 60;
        cfg_15m.tiers.m1.retention = 60;
        let m15_span = compare_fetch(&cfg_15m, h0, h0 + 2 * 3600);
        assert!(!m15_span.is_empty(), "expected 15m rollup rows");

        // 4. `latest()` across a 1-hour tail gap (triggers prefix-only fallback + WAL + chunks).
        let mut src = Source::open(&cfg, None).unwrap();
        let cols = cols_of(&src);
        let rows_gap = latest(&mut src, &cols, 200, wal_end + 3600).unwrap();
        let rows_exact = latest(&mut src, &cols, 200, wal_end).unwrap();
        assert_eq!(rows_gap.len(), 200);
        assert_eq!(collect(&rows_gap), collect(&rows_exact));

        // 5. `show_to` JSON & NDJSON output on the multi-chunk + WAL store parses cleanly.
        for style in [Style::Json, Style::Ndjson] {
            let mut out = Vec::new();
            let until_str = wal_end.to_string();
            show_to(&mut out, &cfg, None, Opts { n: 20, follow: false, until: Some(&until_str), style }).unwrap();
            let text = String::from_utf8(out).unwrap();
            if style == Style::Json {
                assert!(text.starts_with("{\"host\":") && text.trim_end().ends_with("]}"));
            } else {
                assert_eq!(text.lines().count(), 20);
            }
        }
    }

    /// Regression: a recent gap (e.g. 102 recent samples before `now`, a 5-minute
    /// gap, and 200 earlier samples) must NOT truncate `latest(..., 200, now)` at
    /// 102 samples even when `last` rounds up to minute-end `>= end`.
    #[cfg(feature = "storage")]
    #[test]
    fn latest_expands_across_recent_gap_without_truncating() {
        let dir = TmpDir::new("show-recent-gap");
        let now = sys::now();
        let hour = now - now.rem_euclid(3600);
        let raw_dir = crate::store::tier_dir(&dir.0, "raw");
        sys::mkdirp(&raw_dir).unwrap();
        let mut scratch = crate::codec::Scratch::new();

        // Write two hours of raw data covering `[now - 900, now]` with a
        // 5-minute gap `[now - 402, now - 102)` so only 102 samples sit in
        // `[now - 202, now]` while 200+ samples exist before the gap.
        let gap_start = now - 402;
        let gap_end = now - 102;
        let data_start = now - 900;
        for h in [hour - 3600, hour] {
            let mut vals = vec![crate::codec::MISSING; 3600];
            for (i, v) in vals.iter_mut().enumerate() {
                let t = h + i as i64;
                if t >= data_start && t <= now && !(gap_start..gap_end).contains(&t) {
                    *v = 250;
                }
            }
            let hr =
                crate::store::Hour { start: h, interval: 1, series: vec![crate::store::OwnedSeries { name: "cpu".into(), scale: 10, vals: vals.clone() }] };
            std::fs::write(raw_dir.join(crate::store::chunk_name(h)), hr.encode(&mut scratch).unwrap()).unwrap();
            let raw = [crate::store::RawSeries { name: "cpu", scale: 10, vals: &vals }];
            crate::store::rollup_into(&mut scratch, &dir.0, &Tiers::default().m1, h, 1, &raw).unwrap();
        }

        let cfg = Config { data_dir: dir.0.clone(), socket: dir.0.join("no.sock").to_string_lossy().into_owned(), interval: 1, ..Config::default() };
        let mut src = Source::open(&cfg, None).unwrap();
        let cols = cols_of(&src);
        let rows = latest(&mut src, &cols, 200, now).unwrap();
        let mut times = Vec::new();
        rows.for_each(|_, t, _, _| {
            times.push(t);
            Ok(())
        })
        .unwrap();
        assert_eq!(times.len(), 200, "must expand across recent gap to reach -n 200, got {}", times.len());
        assert!(times.windows(2).all(|w| w[0] < w[1]), "timestamps must remain strictly ascending");
        assert!(times.first().copied().unwrap() < gap_start, "must include pre-gap samples");
        assert_eq!(times.last().copied(), Some(now));
    }

    /// Regression: `local_fetch_grid` must NOT align `orig_start` down across a
    /// tier retention boundary (which would silently downgrade `1m` -> `15m`).
    #[cfg(feature = "storage")]
    #[test]
    fn fetch_does_not_downgrade_tier_across_retention_boundary() {
        let dir = TmpDir::new("show-tier-boundary");
        let now = sys::now();
        let mut cfg = Config { data_dir: dir.0.clone(), socket: dir.0.join("no.sock").to_string_lossy().into_owned(), interval: 1, ..Config::default() };
        cfg.tiers.raw.retention = 3600;
        cfg.tiers.m1.retention = 86_400;
        let boundary = now - cfg.tiers.m1.retention;
        let mut scratch = crate::codec::Scratch::new();
        let day = (boundary - 86_400) - (boundary - 86_400).rem_euclid(86_400);
        let week = day - day.rem_euclid(7 * 86_400);
        let m1_dir = crate::store::tier_dir(&dir.0, "1m");
        let m15_dir = crate::store::tier_dir(&dir.0, "15m");
        sys::mkdirp(&m1_dir).unwrap();
        sys::mkdirp(&m15_dir).unwrap();
        let mut mk = |start: i64, iv: u32| {
            crate::store::Hour { start, interval: iv, series: vec![crate::store::OwnedSeries { name: "cpu".into(), scale: 10, vals: vec![100] }] }
                .encode(&mut scratch)
                .unwrap()
        };
        std::fs::write(m1_dir.join(crate::store::chunk_name(day)), mk(day, 60)).unwrap();
        std::fs::write(m15_dir.join(crate::store::chunk_name(week)), mk(week, 900)).unwrap();

        let src = Source::open(&cfg, None).unwrap();
        // Pick an unaligned timestamp just inside the 1m retention window whose
        // 60 s floor falls strictly before the 1m retention cutoff (every `now`).
        let orig = if (boundary + 1).rem_euclid(60) == 0 { boundary + 2 } else { boundary + 1 };
        assert_eq!(crate::store::pick_tier(&cfg.tiers, orig, 1, now).name, "1m");
        assert_eq!(crate::store::pick_tier(&cfg.tiers, orig - orig.rem_euclid(60), 60, now).name, "15m");
        let (start, step) = src.local_fetch_grid(orig, 1);
        assert_eq!(crate::store::pick_tier(&cfg.tiers, start, step, now).name, "1m");
        assert_eq!((start, step), (orig, 1));
    }

    /// Offline collector copies (`1m` with/without tail lag, and `15m`-only):
    /// chunk-aligned `fetch`/`latest` produces the exact same rows as a
    /// direct `step = 1` query, including unaligned `start` boundaries.
    #[cfg(feature = "collector")]
    #[test]
    fn show_offline_copy_1m_and_15m_matches_step_1_parity() {
        use crate::store::{RawSeries, rollup_into};

        let dir = TmpDir::new("show-copy-parity");
        let now = sys::now();
        let day = now - now.rem_euclid(86400);
        let copy_root = dir.0.join("collector");
        let mut scratch = crate::codec::Scratch::new();

        // Build a 1m copy with 4 hours of data ending 10 minutes before `now` (tail lag).
        let h_m1 = copy_root.join("box1m");
        let lag_end = ((now - 600) / 3600) * 3600;
        for h in 0..4 {
            let start = lag_end - (4 - h) * 3600;
            let cpu: Vec<i64> = (0..3600).map(|i| 100 + ((h * 37 + i / 60) % 500)).collect();
            let load: Vec<i64> = (0..3600).map(|i| 50 + ((h * 13 + i / 60) % 200)).collect();
            let raw = [RawSeries { name: "cpu", scale: 10, vals: &cpu }, RawSeries { name: "load1", scale: 100, vals: &load }];
            rollup_into(&mut scratch, &h_m1, &crate::collector::copy::M1, start, 1, &raw).unwrap();
        }
        std::fs::write(h_m1.join("info"), "host=box1m\ninterval=1\n").unwrap();
        std::fs::write(h_m1.join("state"), format!("next.1m={lag_end}\nok={lag_end}\n")).unwrap();

        // Build a 15m-only copy covering 3 hours in the past day.
        let h_m15 = copy_root.join("box15m");
        let start15 = (day - 86400).max(now - 3 * 86400);
        for h in 0..3 {
            let start = start15 + h * 3600;
            let cpu: Vec<i64> = (0..3600).map(|i| 200 + ((h * 29 + i / 900) % 400)).collect();
            let raw = [RawSeries { name: "cpu", scale: 10, vals: &cpu }];
            rollup_into(&mut scratch, &h_m15, &crate::collector::copy::M15, start, 1, &raw).unwrap();
        }
        std::fs::write(h_m15.join("info"), "host=box15m\ninterval=1\n").unwrap();
        std::fs::write(h_m15.join("state"), format!("next.15m={}\nok={}\n", start15 + 3 * 3600, start15 + 3 * 3600)).unwrap();

        let mut cfg = Config { data_dir: dir.0.join("data"), socket: dir.0.join("no.sock").to_string_lossy().into_owned(), ..Config::default() };
        cfg.collector.enabled = Some(true);
        cfg.collector.dir = copy_root;
        for name in ["box1m", "box15m"] {
            cfg.hosts.push(crate::config::Host {
                name: name.into(),
                addr: dir.0.join(format!("{name}-down.sock")).to_string_lossy().into_owned(),
                token: String::new(),
                machine: String::new(),
                disconnected: false,
            });
        }

        let dump = |rows: &Rows| {
            let mut out = Vec::new();
            rows.for_each(|_, t, v, sc| {
                out.push((t, v.to_vec(), sc.to_vec()));
                Ok(())
            })
            .unwrap();
            out
        };

        // 1m copy: verify unaligned fetch boundary + latest(-n 30 / -n 1000 / -n 100000)
        let mut src1 = Source::open(&cfg, Some("box1m")).unwrap();
        let cols1 = cols_of(&src1);
        let qnames1: Vec<&str> = cols1.query.iter().map(String::as_str).collect();
        // Unaligned start (+23s inside a minute) must drop the earlier minute slot
        let unaligned_start = lag_end - 1800 + 23;
        let got_unaligned = dump(&fetch(&mut src1, &cols1, unaligned_start, lag_end).unwrap());
        let mut ref_unaligned = Rows::default();
        ref_unaligned.push_frame(&src1.query(&qnames1, unaligned_start, lag_end, 1).unwrap());
        assert_eq!(got_unaligned, dump(&ref_unaligned));
        assert!(got_unaligned.iter().all(|(t, _, _)| *t >= unaligned_start));

        for n in [5usize, 30, 1000, 100_000] {
            let got = dump(&latest(&mut src1, &cols1, n, now).unwrap());
            let want_len = n.min(240); // 4 hours = 240 1-minute samples
            assert_eq!(got.len(), want_len, "box1m n={n}");
            assert_eq!(got.last().unwrap().0, lag_end - 60);
        }

        // Verify mid-minute `now` boundary trimming (e.g. now at :40 inside the latest minute).
        let mid_min_now = lag_end - 60 + 40;
        let got_mid = dump(&latest(&mut src1, &cols1, 100_000, mid_min_now).unwrap());
        let expected_start = (lag_end - (100_000 + 2)).max(lag_end - 4 * 3600);
        assert!(got_mid.iter().all(|(t, _, _)| *t >= expected_start && *t <= mid_min_now));
        assert_eq!(got_mid.last().unwrap().0, lag_end - 60);

        // 15m-only copy: 3 hours = 12 15-minute samples
        let mut src15 = Source::open(&cfg, Some("box15m")).unwrap();
        let cols15 = cols_of(&src15);
        let got15 = dump(&latest(&mut src15, &cols15, 30, now).unwrap());
        assert_eq!(got15.len(), 12);
        assert_eq!(got15.first().unwrap().0, start15);
        assert_eq!(got15.last().unwrap().0, start15 + 3 * 3600 - 900);
    }
}
