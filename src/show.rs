//! `bedside show [-n N]` and `bedside tail`: the latest samples as readable
//! text, one line per sample, for a quick look when diagnosing (the format
//! of host-telemetry's `show`, with bedside' series).
//!
//! Samples come through the daemon (the local socket, or `--host`), which
//! includes the open hour; without a daemon from the chunk files and the
//! WAL, so the seconds before a crash are there right after the reboot.
//! `tail` prints the last few, then polls for new ones every interval.
use crate::config::Config;
use crate::proto::RFrame;
use crate::report::Source;
use crate::sys;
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
    disk_r: Vec<String>,
    disk_w: Vec<String>,
    /// macOS disks imported from host-telemetry: reads and writes together
    disk_io: Vec<String>,
    net_rx: Vec<String>,
    net_tx: Vec<String>,
    /// W, °C, % of the first GPU
    gpu: Option<[String; 3]>,
    /// whole-machine (or CPU package) power
    power: Option<String>,
    press: Press,
    // Precomputed indices into `query` for O(1) lookup in `Printer::print`.
    idx_stall: Option<(usize, usize)>,
    idx_disk_r: Range<usize>,
    idx_disk_w: Range<usize>,
    idx_disk_io: Range<usize>,
    idx_net_rx: Range<usize>,
    idx_net_tx: Range<usize>,
    idx_gpu: Option<[usize; 3]>,
    idx_power: Option<usize>,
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
            v.sort();
            v
        };
        let net = |suffix: &str| -> Vec<String> {
            let mut v: Vec<String> = names
                .iter()
                .filter(|n| n.starts_with("n.") && n.ends_with(suffix))
                .filter(|n| {
                    let ifc = &n[2..n.len() - suffix.len()];
                    !matches!(kind_of(ifc).as_deref(), Some("tailscale") | Some("vpn"))
                })
                .cloned()
                .collect();
            v.sort();
            v
        };
        let gpu = [("g0.pw", "g0.t", "g0.u"), ("a0.pw", "t.agpu", "a0.u"), ("p.gpu", "m0.t", "m0.u"), ("v0.pw", "v0.t", "v0.u")]
            .into_iter()
            .find(|(_, _, u)| has(u))
            .map(|(w, t, u)| [w.to_string(), t.to_string(), u.to_string()]);
        let power = ["p.wall", "p.sys", "p.pkg", "p.apu"].into_iter().find(|p| has(p)).map(str::to_string);
        let press = if has("stall.mem") {
            Press::Stall
        } else if has("mem.press.pct") || has("mem.press") {
            Press::Level
        } else {
            Press::None
        };
        let mut c = Cols {
            query: Vec::new(),
            disk_r: pick(".r"),
            disk_w: pick(".w"),
            disk_io: pick(".io"),
            net_rx: net(".rx"),
            net_tx: net(".tx"),
            gpu,
            power,
            press,
            idx_stall: None,
            idx_disk_r: 0..0,
            idx_disk_w: 0..0,
            idx_disk_io: 0..0,
            idx_net_rx: 0..0,
            idx_net_tx: 0..0,
            idx_gpu: None,
            idx_power: None,
        };
        let mut q: Vec<String> = FIXED.iter().map(|s| s.to_string()).collect();
        if press == Press::Stall {
            let s = q.len();
            q.extend(["stall.mem".to_string(), "stall.io".to_string()]);
            c.idx_stall = Some((s, s + 1));
        }
        let mut push_range = |list: &[String]| -> Range<usize> {
            let s = q.len();
            q.extend(list.iter().cloned());
            s..q.len()
        };
        c.idx_disk_r = push_range(&c.disk_r);
        c.idx_disk_w = push_range(&c.disk_w);
        c.idx_disk_io = push_range(&c.disk_io);
        c.idx_net_rx = push_range(&c.net_rx);
        c.idx_net_tx = push_range(&c.net_tx);
        if let Some(g) = &c.gpu {
            let s = q.len();
            q.extend(g.iter().cloned());
            c.idx_gpu = Some([s, s + 1, s + 2]);
        }
        if let Some(p) = &c.power {
            c.idx_power = Some(q.len());
            q.push(p.clone());
        }
        c.query = q;
        c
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
        let tm = sys::local_tm(t);
        let mut out = String::with_capacity(140);
        let mut cell = String::with_capacity(24);
        let sum_names = |list: &[String]| -> Option<f64> {
            let mut acc = 0.0;
            let mut any = false;
            for n in list {
                if let Some(v) = get(n) {
                    acc += v;
                    any = true;
                }
            }
            any.then_some(acc)
        };
        let stall = match self.press {
            Press::Stall => Some((get("stall.mem"), get("stall.io"))),
            _ => None,
        };
        let gpu = self.gpu.as_ref().map(|[w, tc, u]| [get(w), get(tc), get(u)]);
        self.write_row(
            &tm,
            [
                get("cpu"),
                get("cpu.max"),
                get("cpu.nbusy"),
                get("cpu.usr"),
                get("cpu.sys"),
                get("cpu.iow"),
                get("load1"),
                get("mem.avail"),
                get("swap.used"),
                get("t.cpu"),
                get("mem.press"),
                get("mem.press.pct"),
            ],
            stall,
            sum_names(&self.disk_r),
            sum_names(&self.disk_w),
            if !self.disk_io.is_empty() { sum_names(&self.disk_io) } else { None },
            sum_names(&self.net_rx),
            sum_names(&self.net_tx),
            self.power.as_deref().and_then(get),
            gpu,
            &mut cell,
            &mut out,
        );
        out
    }

    /// Fast O(1)-indexed row formatter for `Printer::print` (avoids per-cell
    /// heap allocations and repeated string lookups across `Cols::query`).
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
        let fixed = [at(0), at(1), at(2), at(3), at(4), at(5), at(6), at(7), at(8), at(9), at(10), at(11)];
        let stall = self.idx_stall.map(|(m, i)| (at(m), at(i)));
        let gpu = self.idx_gpu.map(|[w, tc, u]| [at(w), at(tc), at(u)]);
        self.write_row(
            tm,
            fixed,
            stall,
            sum_range(&self.idx_disk_r),
            sum_range(&self.idx_disk_w),
            if !self.idx_disk_io.is_empty() { sum_range(&self.idx_disk_io) } else { None },
            sum_range(&self.idx_net_rx),
            sum_range(&self.idx_net_tx),
            self.idx_power.and_then(at),
            gpu,
            cell,
            out,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn write_row(
        &self,
        tm: &sys::Tm,
        fixed: [Option<f64>; 12],
        stall: Option<(Option<f64>, Option<f64>)>,
        disk_r: Option<f64>,
        disk_w: Option<f64>,
        disk_io: Option<f64>,
        net_rx: Option<f64>,
        net_tx: Option<f64>,
        power: Option<f64>,
        gpu: Option<[Option<f64>; 3]>,
        cell: &mut String,
        out: &mut String,
    ) {
        fn push_num(buf: &mut String, v: Option<f64>, d: usize) {
            match v {
                Some(x) => {
                    let _ = write!(buf, "{:.d$}", sys::zf(x));
                }
                None => buf.push('-'),
            }
        }
        fn push_col(out: &mut String, width: usize, s: &str) {
            out.push(' ');
            for _ in s.len()..width {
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
        if disk_r.is_none() && disk_w.is_none() && !self.disk_io.is_empty() {
            push_num(cell, disk_io.map(|k| k / 1024.0), 1);
            cell.push_str("/-");
        } else {
            push_num(cell, disk_r.map(|k| k / 1024.0), 1);
            cell.push('/');
            push_num(cell, disk_w.map(|k| k / 1024.0), 1);
        }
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
        push_num(cell, power, 0);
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

/// A sample: its time and the value of each `Cols::query` series.
pub type Row = (i64, Vec<Option<f64>>);

/// The buckets of a frame that hold any value (one sample each when the
/// step is the sampling interval).
pub fn rows_of(f: &RFrame) -> Vec<Row> {
    let mut out = Vec::new();
    for i in 0..f.nb as usize {
        if !f.series.iter().any(|s| s.b.get(i).is_some_and(|b| b.n > 0)) {
            continue;
        }
        let vals: Vec<Option<f64>> = f.series.iter().map(|s| s.avg(i)).collect();
        out.push((f.start + i as i64 * f.step as i64, vals));
    }
    out
}

fn fetch(src: &mut Source, cols: &Cols, start: i64, end: i64) -> io::Result<Vec<Row>> {
    let names: Vec<&str> = cols.query.iter().map(String::as_str).collect();
    let step = src.interval.max(1);
    let start = start - start.rem_euclid(step as i64);
    if end <= start {
        return Ok(Vec::new());
    }
    Ok(rows_of(&src.query(&names, start, end, step)?))
}

/// The newest `n` samples: the last `n` intervals, else (a daemon that was
/// stopped, a host just rebooted) found back from the newest minute with
/// data in the last week.
fn latest(src: &mut Source, cols: &Cols, n: usize, now: i64) -> io::Result<Vec<Row>> {
    let iv = src.interval.max(1) as i64;
    let end = now - now.rem_euclid(iv) + iv;
    let want = (n as i64 + 2) * iv;
    let mut rows = fetch(src, cols, end - want, end)?;
    if rows.len() < n {
        let from = end - LOOK_BACK;
        let f = src.query(&["cpu"], from - from.rem_euclid(60), end, 60)?;
        let has = |i: usize| f.series[0].b[i].n > 0;
        if let Some(i) = (0..f.nb as usize).rev().find(|&i| has(i)) {
            let last = f.start + (i as i64 + 1) * 60;
            // no point looking back past the first minute with data
            let first = f.start + (0..f.nb as usize).find(|&i| has(i)).unwrap_or(0) as i64 * 60;
            let mut w = want.max(120);
            loop {
                rows = fetch(src, cols, last - w, last.min(end))?;
                if rows.len() >= n || w >= MAX_WINDOW || last - w <= first {
                    break;
                }
                w = (w * 4).min(MAX_WINDOW);
            }
        }
    }
    let skip = rows.len().saturating_sub(n);
    rows.drain(..skip);
    Ok(rows)
}

/// Prints rows, with a date line whenever the local date changes.
struct Printer<'a> {
    cols: &'a Cols,
    day: Option<(i32, u32, u32)>,
}

impl Printer<'_> {
    fn print(&mut self, out: &mut dyn Write, rows: &[Row]) -> io::Result<()> {
        let mut s = String::with_capacity(rows.len().min(512) * 140);
        let mut cell = String::with_capacity(24);
        let mut cached_min = i64::MIN;
        let mut cached_tm = sys::Tm { year: 0, mon: 0, mday: 0, hour: 0, min: 0, sec: 0 };
        let mut min_ok = false;
        for (t, vals) in rows {
            let min_key = t.div_euclid(60);
            let sec = (t - min_key * 60) as u32;
            let tm = if min_ok && min_key == cached_min {
                sys::Tm { sec, ..cached_tm }
            } else {
                let tm = sys::local_tm(*t);
                cached_min = min_key;
                cached_tm = tm;
                min_ok = tm.sec == sec;
                tm
            };
            if self.day != Some((tm.year, tm.mon, tm.mday)) {
                self.day = Some((tm.year, tm.mon, tm.mday));
                let _ = writeln!(s, "-- {:04}-{:02}-{:02}", tm.year, tm.mon, tm.mday);
            }
            self.cols.row_vals_into(&tm, vals, &mut cell, &mut s);
            s.push('\n');
            if s.len() >= 65536 {
                out.write_all(s.as_bytes())?;
                s.clear();
            }
        }
        if !s.is_empty() {
            out.write_all(s.as_bytes())?;
        }
        out.flush()
    }
}

/// `bedside show [-n N]` (follow = false) and `bedside tail [-n N]`.
pub fn run(cfg: &Config, host: Option<&str>, n: Option<&str>, follow: bool) -> io::Result<()> {
    let n = match n {
        None => if follow { 10 } else { 30 },
        Some(v) => v.parse::<usize>().ok().filter(|&k| (1..=100_000).contains(&k)).ok_or_else(|| {
            crate::elog!("-n takes a number of samples (1 to 100000)");
            io::Error::new(io::ErrorKind::InvalidInput, "BadArgs")
        })?,
    };
    let mut so = io::stdout().lock();
    match show_to(&mut so, cfg, host, n, follow) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

pub fn show_to(out: &mut dyn Write, cfg: &Config, host: Option<&str>, n: usize, follow: bool) -> io::Result<()> {
    let mut src = Source::open(cfg, host)?;
    let cols = {
        let src = &src;
        Cols::new(&src.names, &|i| src.get(&format!("if.{i}")).map(str::to_string))
    };
    let rows = latest(&mut src, &cols, n, sys::now())?;
    if rows.is_empty() && !follow {
        crate::elog!("no samples yet (is the daemon running? see bedside status)");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NoSamples"));
    }
    writeln!(out, "{}", cols.header())?;
    let mut p = Printer { cols: &cols, day: None };
    p.print(out, &rows)?;
    if !follow {
        return Ok(());
    }
    let iv = src.interval.max(1) as i64;
    let mut last = rows.last().map_or(sys::now() - iv, |r| r.0);
    loop {
        std::thread::sleep(std::time::Duration::from_millis(1000 * iv as u64));
        let now = sys::now();
        let got = match fetch(&mut src, &cols, last + iv, now - now.rem_euclid(iv) + iv) {
            Ok(r) => r,
            Err(_) => {
                // the daemon restarted: reconnect (or fall back to the files)
                if let Ok(s) = Source::open(cfg, host) {
                    src = s;
                }
                continue;
            }
        };
        let fresh: Vec<Row> = got.into_iter().filter(|r| r.0 > last).collect();
        if let Some(r) = fresh.last() {
            last = r.0;
        }
        p.print(out, &fresh)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::series::Registry;
    use crate::store::{QueryResult, TmpDir, Tiers};

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn hms(t: i64) -> String {
        let tm = sys::local_tm(t);
        format!("{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec)
    }

    #[test]
    fn linux_columns_and_row() {
        let all = names(&[
            "cpu", "cpu.usr", "cpu.sys", "cpu.iow", "cpu.max", "cpu.nbusy", "c.0", "load1", "mem.avail", "swap.used", "psi.mem", "stall.mem",
            "stall.io", "d.sda.r", "d.sda.w", "d.sda.u", "d.nvme0n1.r", "d.nvme0n1.w", "n.eth0.rx", "n.eth0.tx", "n.eth0.rxtot",
            "n.tailscale0.rx", "n.tailscale0.tx", "t.cpu", "g0.pw", "g0.t", "g0.u", "p.pkg",
        ]);
        let kind = |i: &str| (i == "tailscale0").then(|| "tailscale".to_string());
        let c = Cols::new(&all, &kind);
        assert_eq!(c.press, Press::Stall);
        assert_eq!(c.disk_r, names(&["d.nvme0n1.r", "d.sda.r"]));
        assert_eq!(c.net_rx, names(&["n.eth0.rx"]), "tunnels and totals are not counted");
        assert!(c.query.contains(&"g0.u".to_string()) && c.query.contains(&"p.pkg".to_string()));
        assert_eq!(
            c.header(),
            "time      cpu% core% busy     u/s/io%  load availG swapG stall m/io disk r/w MB/s net rx/tx MB/s  tCPU      W   gpu W/°C/%"
        );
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
            format!("{}    46   100    3     30/12/3   7.3   20.0   0.5     12/240       1.5/2.0        3.0/0.1    71     88    312/66/98", hms(t))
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
        let all = names(&["cpu", "cpu.max", "mem.press", "d.disk0.r", "d.disk0.w", "d.disk4.r", "d.disk4.w", "n.en0.rx", "n.en0.tx", "p.sys", "p.gpu", "m0.t", "m0.u"]);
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
        // imported host-telemetry disks (reads and writes together)
        let c = Cols::new(&names(&["cpu", "d.disk8.io"]), &|_| None);
        let row = c.row(0, &|n| (n == "d.disk8.io").then_some(2048.0));
        assert!(row.contains("2.0/-"), "{row}");
    }

    #[test]
    fn rows_skip_empty_buckets() {
        let mut res = QueryResult::new(&["cpu", "load1"], 1000, 1004, 1, "raw");
        res.series[0].scale = 10;
        res.series[1].scale = 100;
        res.series[0].aggs[0].add_raw(55);
        res.series[1].aggs[2].add_raw(150);
        let rows = rows_of(&RFrame::from_result(&res));
        assert_eq!(rows, vec![(1000, vec![Some(5.5), None]), (1002, vec![None, Some(1.5)])]);
    }

    /// Without a daemon `show` reads the chunk files and the WAL: the last
    /// samples before a crash are there before the daemon starts again.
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
        show_to(&mut out, &cfg, None, 5, false).unwrap();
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
        assert!(show_to(&mut Vec::new(), &empty, None, 5, false).is_err());
    }
}
