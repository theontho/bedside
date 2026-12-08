//! `vitals show [-n N]` and `vitals tail`: the latest samples as readable
//! text, one line per sample, for a quick look when diagnosing (the format
//! of host-telemetry's `show`, with vitals' series).
//!
//! Samples come through the daemon (the local socket, or `--host`), which
//! includes the open hour; without a daemon from the chunk files and the
//! WAL, so the seconds before a crash are there right after the reboot.
//! `tail` prints the last few, then polls for new ones every interval.
use crate::config::Config;
use crate::proto::RFrame;
use crate::report::Source;
use crate::sys;
use std::io::{self, Write};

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
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Press {
    /// Linux PSI: stalled ms/s of memory and I/O
    Stall,
    /// macOS memory-pressure level
    Level,
    None,
}

const FIXED: [&str; 11] =
    ["cpu", "cpu.max", "cpu.nbusy", "cpu.usr", "cpu.sys", "cpu.iow", "load1", "mem.avail", "swap.used", "t.cpu", "mem.press"];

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
        let gpu = [("g0.pw", "g0.t", "g0.u"), ("a0.pw", "t.agpu", "a0.u"), ("p.gpu", "m0.t", "m0.u")]
            .into_iter()
            .find(|(_, _, u)| has(u))
            .map(|(w, t, u)| [w.to_string(), t.to_string(), u.to_string()]);
        let power = ["p.wall", "p.sys", "p.pkg", "p.apu"].into_iter().find(|p| has(p)).map(str::to_string);
        let press = if has("stall.mem") {
            Press::Stall
        } else if has("mem.press") {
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
        };
        let mut q: Vec<String> = FIXED.iter().map(|s| s.to_string()).collect();
        if press == Press::Stall {
            q.extend(["stall.mem".to_string(), "stall.io".to_string()]);
        }
        for list in [&c.disk_r, &c.disk_w, &c.disk_io, &c.net_rx, &c.net_tx] {
            q.extend(list.iter().cloned());
        }
        q.extend(c.gpu.iter().flatten().cloned());
        q.extend(c.power.iter().cloned());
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
    pub fn row(&self, t: i64, get: &dyn Fn(&str) -> Option<f64>) -> String {
        let num = |v: Option<f64>, d: usize| match v {
            Some(x) => format!("{:.d$}", sys::zf(x)),
            None => "-".to_string(),
        };
        let sum = |list: &[String]| -> Option<f64> {
            let found: Vec<f64> = list.iter().filter_map(|n| get(n)).collect();
            (!found.is_empty()).then(|| found.iter().sum())
        };
        let mb = |v: Option<f64>| num(v.map(|k| k / 1024.0), 1);
        let gib = |n: &str| num(get(n).map(|m| m / 1024.0), 1);
        let (mut dr, dw) = (sum(&self.disk_r), sum(&self.disk_w));
        let disk = if dr.is_none() && dw.is_none() && !self.disk_io.is_empty() {
            dr = sum(&self.disk_io);
            format!("{}/-", mb(dr))
        } else {
            format!("{}/{}", mb(dr), mb(dw))
        };
        let press = match self.press {
            Press::Stall => format!("{}/{}", num(get("stall.mem"), 0), num(get("stall.io"), 0)),
            Press::Level => match get("mem.press").map(|v| v as i64) {
                Some(1) => "normal".into(),
                Some(2) => "warn".into(),
                Some(4) => "critical".into(),
                Some(v) => v.to_string(),
                None => "-".into(),
            },
            Press::None => String::new(),
        };
        let gpu = match &self.gpu {
            Some([w, tc, u]) => format!("{}/{}/{}", num(get(w), 0), num(get(tc), 0), num(get(u), 0)),
            None => "-".into(),
        };
        let tm = sys::local_tm(t);
        format!(
            "{:02}:{:02}:{:02} {:>5} {:>5} {:>4} {:>11} {:>5} {:>6} {:>5} {:>10} {:>13} {:>14} {:>5} {:>6} {:>12}",
            tm.hour,
            tm.min,
            tm.sec,
            num(get("cpu"), 0),
            num(get("cpu.max"), 0),
            num(get("cpu.nbusy"), 0),
            format!("{}/{}/{}", num(get("cpu.usr"), 0), num(get("cpu.sys"), 0), num(get("cpu.iow"), 0)),
            num(get("load1"), 1),
            gib("mem.avail"),
            gib("swap.used"),
            press,
            disk,
            format!("{}/{}", mb(sum(&self.net_rx)), mb(sum(&self.net_tx))),
            num(get("t.cpu"), 0),
            num(self.power.as_deref().and_then(get), 0),
            gpu,
        )
    }
}

/// A sample: its time and the value of each `Cols::query` series.
pub type Row = (i64, Vec<Option<f64>>);

/// The buckets of a frame that hold any value (one sample each when the
/// step is the sampling interval).
pub fn rows_of(f: &RFrame) -> Vec<Row> {
    (0..f.nb as usize)
        .filter_map(|i| {
            let vals: Vec<Option<f64>> = f.series.iter().map(|s| s.avg(i)).collect();
            vals.iter().any(Option::is_some).then(|| (f.start + i as i64 * f.step as i64, vals))
        })
        .collect()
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
        let mut s = String::new();
        for (t, vals) in rows {
            let tm = sys::local_tm(*t);
            if self.day != Some((tm.year, tm.mon, tm.mday)) {
                self.day = Some((tm.year, tm.mon, tm.mday));
                s.push_str(&format!("-- {:04}-{:02}-{:02}\n", tm.year, tm.mon, tm.mday));
            }
            let get = |name: &str| self.cols.query.iter().position(|q| q == name).and_then(|k| vals[k]);
            s.push_str(&self.cols.row(*t, &get));
            s.push('\n');
        }
        out.write_all(s.as_bytes())?;
        out.flush()
    }
}

/// `vitals show [-n N]` (follow = false) and `vitals tail [-n N]`.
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
        crate::elog!("no samples yet (is the daemon running? see vitals status)");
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
