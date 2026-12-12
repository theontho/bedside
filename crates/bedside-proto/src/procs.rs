//! The processes of a host (`p` → `P`, docs/PROTOCOL.md, "Processes"):
//! the top processes by a sort key, with their rates, totals and
//! identity, read while someone asks (nothing is stored).
//!
//! `P` is text: `key=value` header lines up to an empty line (unknown keys
//! are ignored), then one row per process, tab-separated (columns after
//! the last known one are ignored):
//!
//! ```text
//! pid  user  cpu%  mem_bytes  read_B/s  write_B/s  rx_B/s  tx_B/s  watts  name  args
//! ppid  state  threads  time_s  read_total  write_total  rx_total  tx_total  gpu%  e12_J  sleep
//! start_ms  pgid  tpgid
//! ```
//!
//! (one line per process on the wire). `-` is a value that is not known.
//!
//! ```
//! use bedside_proto::procs::{self, SortKey};
//!
//! let mut b = Vec::new();
//! procs::encode_request(&mut b, SortKey::Mem, 20);
//! assert_eq!(&b[4..], &[b'p', 1, 20, 0]);
//! let p = procs::parse(b"sort=mem\nprocs=2\n\n42\tme\t1.5\t1024\t-\t-\t-\t-\t-\tsh\t\t1\tS\t1\t0.25\n").unwrap();
//! assert_eq!(p.sort, SortKey::Mem);
//! assert_eq!((p.processes[0].pid, p.processes[0].mem, p.processes[0].ppid), (42, Some(1024), Some(1)));
//! ```
use crate::codec::Corrupt;
use std::time::{Duration, SystemTime};

/// Most rows a daemon sends, whatever the request asks.
pub const MAX_ROWS: u16 = 500;

/// What a `p` request sorts by (descending).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SortKey {
    /// CPU, % of one core
    #[default]
    Cpu,
    /// resident memory
    Mem,
    /// disk bytes read and written per second
    Disk,
    /// network bytes per second (macOS with nettop only)
    Net,
    /// watts (measured on macOS, estimated on Linux)
    Energy,
    /// cumulative CPU time (TIME+)
    Time,
}

impl SortKey {
    /// Every key, in wire order.
    pub const ALL: [SortKey; 6] = [SortKey::Cpu, SortKey::Mem, SortKey::Disk, SortKey::Net, SortKey::Energy, SortKey::Time];

    /// The request's key byte.
    pub fn as_u8(self) -> u8 {
        match self {
            SortKey::Cpu => 0,
            SortKey::Mem => 1,
            SortKey::Disk => 2,
            SortKey::Net => 3,
            SortKey::Energy => 4,
            SortKey::Time => 5,
        }
    }

    /// The name in the answer (`sort=`, `keys=`): `cpu`, `mem`, `disk`,
    /// `net`, `energy`, `time`.
    pub fn name(self) -> &'static str {
        match self {
            SortKey::Cpu => "cpu",
            SortKey::Mem => "mem",
            SortKey::Disk => "disk",
            SortKey::Net => "net",
            SortKey::Energy => "energy",
            SortKey::Time => "time",
        }
    }

    /// The key of a name.
    pub fn from_name(s: &str) -> Option<SortKey> {
        SortKey::ALL.into_iter().find(|k| k.name() == s)
    }
}

/// A `p` request frame: the top `n` processes by `key` (a daemon sends at
/// most [`MAX_ROWS`]; one that does not support `key` sorts by CPU, and
/// says so in [`Processes::sort`]).
pub fn encode_request(b: &mut Vec<u8>, key: SortKey, n: u16) {
    use crate::codec::Put as _;
    let at = crate::begin(b, crate::req::PROCS);
    b.push(key.as_u8());
    b.u16le(n);
    crate::end(b, at);
}

/// One process of a `P` answer.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Process {
    /// its pid
    pub pid: u32,
    /// its parent (None: not known; macOS: another user's without the
    /// root helper)
    pub ppid: Option<u32>,
    /// its user's name (a uid where the name is not known; empty: not
    /// known)
    pub user: String,
    /// its name
    pub name: String,
    /// its command line, arguments joined by spaces (at most 512 bytes);
    /// None when withheld (from TCP clients unless `[api] proc_args =
    /// "all"`) or not readable
    pub args: Option<String>,
    /// one letter: `R` running, `S` sleeping, `D` disk wait, `Z` zombie,
    /// `T` stopped, `I` idle
    pub state: Option<char>,
    /// threads (None: not known)
    pub threads: Option<u32>,
    /// CPU, % of one core (can be over 100) over [`Processes::window`]
    pub cpu: Option<f64>,
    /// resident memory, bytes (Linux RSS; macOS phys_footprint; Windows
    /// private working set)
    pub mem: Option<u64>,
    /// disk bytes read per second
    pub read_rate: Option<f64>,
    /// disk bytes written per second
    pub write_rate: Option<f64>,
    /// network bytes received per second (macOS, sorting by network)
    pub rx_rate: Option<f64>,
    /// network bytes sent per second (macOS, sorting by network)
    pub tx_rate: Option<f64>,
    /// power, watts ([`Processes::energy_estimated`] says how it is had)
    pub watts: Option<f64>,
    /// CPU time used so far (user + system)
    pub cpu_time: Option<Duration>,
    /// disk bytes read so far
    pub read_total: Option<u64>,
    /// disk bytes written so far
    pub write_total: Option<u64>,
    /// network bytes received so far (macOS, sorting by network)
    pub rx_total: Option<u64>,
    /// network bytes sent so far (macOS, sorting by network)
    pub tx_total: Option<u64>,
    /// GPU, % of wall time (macOS)
    pub gpu: Option<f64>,
    /// joules used over the last 12 hours by processes of its name (macOS;
    /// [`Processes::energy_span`])
    pub energy_12h: Option<f64>,
    /// power assertions that keep the Mac awake: `sys`, `disp`, `bg`,
    /// `net` (macOS; empty: none)
    pub sleep: Vec<String>,
    /// when it started (Linux: to the clock tick; a clock step can move it
    /// by the same step). With the pid it names one process: a pid that
    /// was reused has another start
    pub start: Option<SystemTime>,
    /// its process group (Linux, macOS)
    pub pgid: Option<u32>,
    /// the foreground process group of its controlling terminal (Linux,
    /// macOS); None without a terminal
    pub tpgid: Option<u32>,
}

impl Process {
    /// Whether it is in its terminal's foreground process group (None:
    /// no terminal, or not known).
    pub fn in_foreground(&self) -> Option<bool> {
        Some(self.pgid? == self.tpgid?)
    }
}

/// An answer to `p`: the header and the rows.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Processes {
    /// the key the rows are sorted by (an unsupported one falls back to
    /// cpu)
    pub sort: SortKey,
    /// the keys this host supports
    pub keys: Vec<SortKey>,
    /// whether watts are estimated (Linux: CPU-time share of the CPU
    /// package power) rather than measured (macOS)
    pub energy_estimated: bool,
    /// processes seen
    pub procs: u32,
    /// processes whose counters could not be read
    pub unreadable: u32,
    /// what the rates are averaged over (zero: the first scan after a
    /// pause, no rates yet; ask again a second later)
    pub window: Duration,
    /// time between the daemon's scans now; asking more often returns the
    /// same scan
    pub interval: Duration,
    /// how long the 12-hour energy column covers so far (macOS; zero:
    /// not offered)
    pub energy_span: Duration,
    /// the processes, by the sort key, highest first
    pub processes: Vec<Process>,
}

fn secs(v: &str) -> Duration {
    v.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0 && *x < 1e12).map_or(Duration::ZERO, Duration::from_secs_f64)
}

fn float(s: Option<&str>) -> Option<f64> {
    s.filter(|s| *s != "-" && !s.is_empty()).and_then(|s| s.parse::<f64>().ok()).filter(|v| v.is_finite())
}

fn uint(s: Option<&str>) -> Option<u64> {
    // the daemon prints byte counts as whole numbers; accept a fraction
    float(s).filter(|v| *v >= 0.0 && *v < 1.8e19).map(|v| v as u64)
}

fn id(s: Option<&str>) -> Option<u32> {
    s.and_then(|s| s.parse::<i64>().ok()).filter(|v| *v > 0).and_then(|v| u32::try_from(v).ok())
}

/// Parse a `P` payload. Unknown header keys and extra columns are
/// ignored, as are rows without a pid; a payload that is not UTF-8 is
/// Corrupt.
pub fn parse(payload: &[u8]) -> Result<Processes, Corrupt> {
    let text = std::str::from_utf8(payload).map_err(|_| Corrupt)?;
    let mut p = Processes::default();
    let mut lines = text.split('\n');
    for line in lines.by_ref() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "sort" => p.sort = SortKey::from_name(v).unwrap_or_default(),
            "keys" => p.keys = v.split(',').filter_map(SortKey::from_name).collect(),
            "energy" => p.energy_estimated = v == "est",
            "procs" => p.procs = v.parse().unwrap_or(0),
            "unreadable" => p.unreadable = v.parse().unwrap_or(0),
            "window" => p.window = secs(v),
            "interval" => p.interval = secs(v),
            "e12span" => p.energy_span = secs(v),
            _ => {}
        }
    }
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let mut f = line.split('\t');
        let Some(pid) = f.next().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let mut r = Process { pid, ..Process::default() };
        let text = |s: Option<&str>| s.filter(|s| *s != "-").unwrap_or("").to_string();
        r.user = text(f.next());
        r.cpu = float(f.next());
        r.mem = uint(f.next());
        r.read_rate = float(f.next());
        r.write_rate = float(f.next());
        r.rx_rate = float(f.next());
        r.tx_rate = float(f.next());
        r.watts = float(f.next());
        r.name = text(f.next());
        r.args = f.next().filter(|s| !s.is_empty() && *s != "-").map(str::to_string);
        r.ppid = id(f.next());
        r.state = f.next().and_then(|s| s.chars().next()).filter(|&c| c != '-');
        r.threads = f.next().and_then(|s| s.parse::<u32>().ok()).filter(|&t| t > 0);
        r.cpu_time = float(f.next()).filter(|v| *v >= 0.0 && *v < 1e12).map(Duration::from_secs_f64);
        r.read_total = uint(f.next());
        r.write_total = uint(f.next());
        r.rx_total = uint(f.next());
        r.tx_total = uint(f.next());
        r.gpu = float(f.next());
        r.energy_12h = float(f.next());
        r.sleep = f.next().filter(|s| *s != "-" && !s.is_empty()).map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
        // a time past what SystemTime holds here: not known
        r.start =
            f.next().and_then(|s| s.parse::<u64>().ok()).filter(|&ms| ms > 0).and_then(|ms| SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(ms)));
        r.pgid = id(f.next());
        r.tpgid = id(f.next());
        p.processes.push(r);
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip() {
        for (i, k) in SortKey::ALL.into_iter().enumerate() {
            assert_eq!(k.as_u8() as usize, i);
            assert_eq!(SortKey::from_name(k.name()), Some(k));
        }
        assert_eq!(SortKey::from_name("nope"), None);
        let mut b = Vec::new();
        encode_request(&mut b, SortKey::Time, 500);
        assert_eq!(b, [4, 0, 0, 0, b'p', 5, 0xf4, 1]);
    }

    #[test]
    fn parses_every_column_and_tolerates_old_and_new() {
        let text = "sort=disk\nkeys=cpu,mem,disk,energy,time,later\nenergy=est\nprocs=412\nunreadable=3\nwindow=2.00\ninterval=4\ne12span=3600\nfuture=1\n\n\
            7\troot\t12.5\t2048\t10\t20\t30\t40\t1.250\tsrv\tsrv -p 80\t1\tR\t4\t3.50\t100\t200\t300\t400\t5.5\t60\tsys,disp\t1797000000123\t7\t9\tnext\n\
            8\t-\t-\t-\t-\t-\t-\t-\t-\tz\t\t0\t-\t0\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n\
            9\tme\t0.0\t1\n\
            x\tbad row\n";
        let p = parse(text.as_bytes()).unwrap();
        assert_eq!((p.sort, p.energy_estimated, p.procs, p.unreadable), (SortKey::Disk, true, 412, 3));
        assert_eq!(p.keys, [SortKey::Cpu, SortKey::Mem, SortKey::Disk, SortKey::Energy, SortKey::Time]);
        assert_eq!((p.window, p.interval, p.energy_span), (Duration::from_secs(2), Duration::from_secs(4), Duration::from_secs(3600)));
        assert_eq!(p.processes.len(), 3);
        let a = &p.processes[0];
        assert_eq!((a.pid, a.user.as_str(), a.cpu, a.mem), (7, "root", Some(12.5), Some(2048)));
        assert_eq!((a.read_rate, a.write_rate, a.rx_rate, a.tx_rate, a.watts), (Some(10.0), Some(20.0), Some(30.0), Some(40.0), Some(1.25)));
        assert_eq!((a.name.as_str(), a.args.as_deref(), a.ppid, a.state, a.threads), ("srv", Some("srv -p 80"), Some(1), Some('R'), Some(4)));
        assert_eq!(a.cpu_time, Some(Duration::from_millis(3500)));
        assert_eq!((a.read_total, a.write_total, a.rx_total, a.tx_total), (Some(100), Some(200), Some(300), Some(400)));
        assert_eq!((a.gpu, a.energy_12h, a.sleep.clone()), (Some(5.5), Some(60.0), vec!["sys".to_string(), "disp".to_string()]));
        assert_eq!(a.start, Some(SystemTime::UNIX_EPOCH + Duration::from_millis(1_797_000_000_123)));
        assert_eq!((a.pgid, a.tpgid, a.in_foreground()), (Some(7), Some(9), Some(false)));
        let b = &p.processes[1];
        assert_eq!((b.user.as_str(), b.cpu, b.args.as_ref(), b.ppid, b.state, b.threads), ("", None, None, None, None, None));
        assert_eq!((b.start, b.pgid, b.tpgid, b.in_foreground(), b.sleep.len()), (None, None, None, None, 0));
        // an older daemon's short row
        let c = &p.processes[2];
        assert_eq!((c.pid, c.mem, c.name.as_str(), c.start), (9, Some(1), "", None));
        assert_eq!(parse(b"\xff"), Err(Corrupt));
        assert_eq!(parse(b"").unwrap(), Processes::default());
        // a start no SystemTime holds (Windows' is the narrowest) does not panic
        let far = "\n1\t-\t-\t-\t-\t-\t-\t-\t-\tx\t\t0\t-\t0\t-\t-\t-\t-\t-\t-\t-\t-\t18446744073709551615\t-\t-\n";
        let p = parse(far.as_bytes()).unwrap();
        assert_eq!(p.processes[0].start, SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(u64::MAX)));
        let p = parse(b"\n1\t-\t-\t-\t-\t-\t-\t-\t-\tx\t\t0\t-\t0\t-\t-\t-\t-\t-\t-\t-\t-\t9223372036854775807\t-\t-\n").unwrap();
        assert_eq!(p.processes.len(), 1);
    }
}
