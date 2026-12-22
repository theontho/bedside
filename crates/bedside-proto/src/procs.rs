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
//! start_ms  pgid  tpgid  gpu_mem  cgroup  app_bundle
//! ```
//!
//! (one line per process on the wire; `gpu_mem`, `cgroup`, and `app_bundle`
//! are optional trailing columns for compatibility with older daemons that
//! send 25–27 columns). `-` is a value that is not known; a row with fewer than
//! [`COLUMNS`] columns is malformed and skipped.
//!
//! ```
//! use bedside_proto::procs::{self, SortKey};
//!
//! let mut b = Vec::new();
//! procs::request_frame(&mut b, SortKey::Mem, 20);
//! assert_eq!(&b[4..], &[b'p', 1, 20, 0, 0, 0]);
//! let row = "42\tme\t1.5\t1024\t-\t-\t-\t-\t-\tsh\t\t1\tS\t1\t0.25\t-\t-\t-\t-\t-\t-\t-\t1800000000000\t42\t-";
//! let p = procs::parse(format!("sort=mem\nprocs=2\n\n{row}\n").as_bytes()).unwrap();
//! assert_eq!(p.sort, SortKey::Mem);
//! assert_eq!((p.processes[0].pid, p.processes[0].mem, p.processes[0].ppid), (42, Some(1024), Some(1)));
//! ```
use crate::codec::Corrupt;
use std::time::{Duration, SystemTime};

/// Most rows a daemon sends, whatever the request asks.
pub const MAX_ROWS: u16 = 500;

/// Maximum UTF-8 byte length of a `cgroup` field on the wire.
pub const MAX_CGROUP_LEN: usize = 64;

fn utf8_prefix(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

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
/// says so in [`Processes::sort`]), with an empty pid list.
pub fn request_frame(b: &mut Vec<u8>, key: SortKey, n: u16) {
    let _ = request_pids_frame(b, key, n, &[]);
}

/// Most pids a `p` request may list ([`request_pids_frame`]); a daemon
/// answers a longer list `E` `Corrupt`.
pub const MAX_PIDS: usize = 256;

/// A `p` request frame: u8 key, u16 n, u16 count, count × u32 pid. With
/// pids, the answer has a row for each of them the daemon sees (a pid
/// that has exited, or whose counters it cannot read, has none), sorted by
/// `key`, at most `n`, and says `pids=` in its header
/// ([`Processes::by_pid`]); with none, the top `n` processes. None: more
/// than [`MAX_PIDS`] pids (nothing is written).
///
/// ```
/// use bedside_proto::procs::{self, SortKey};
///
/// let mut b = Vec::new();
/// procs::request_pids_frame(&mut b, SortKey::Cpu, 2, &[7, 300]).unwrap();
/// assert_eq!(&b[4..], &[b'p', 0, 2, 0, 2, 0, 7, 0, 0, 0, 0x2c, 1, 0, 0]);
/// assert_eq!(procs::decode_request(&b[5..]).unwrap().pids, [7, 300]);
/// ```
pub fn request_pids_frame(b: &mut Vec<u8>, key: SortKey, n: u16, pids: &[u32]) -> Option<()> {
    use crate::codec::Put as _;
    if pids.len() > MAX_PIDS {
        return None;
    }
    let at = crate::begin(b, crate::req::PROCS);
    b.push(key.as_u8());
    b.u16le(n);
    b.u16le(pids.len() as u16);
    for &p in pids {
        b.u32le(p);
    }
    crate::end(b, at);
    Some(())
}

/// Longest text a `p` request may look for, in bytes ([`request_named_frame`]).
pub const MAX_NAME: usize = 64;

/// A `p` request frame for the top `n` processes by `key` whose name or pid
/// holds `name` (upper and lower case alike): the request without pids, then
/// the text. Only for a daemon with [`crate::info::CAP_PROC_NAME`] in its
/// `caps`. None: an empty text, or one over [`MAX_NAME`] (nothing is
/// written).
pub fn request_named_frame(b: &mut Vec<u8>, key: SortKey, n: u16, name: &str) -> Option<()> {
    use crate::codec::Put as _;
    if name.is_empty() || name.len() > MAX_NAME {
        return None;
    }
    let at = crate::begin(b, crate::req::PROCS);
    b.push(key.as_u8());
    b.u16le(n);
    b.u16le(0);
    b.extend_from_slice(name.as_bytes());
    crate::end(b, at);
    Some(())
}

/// A `p` request, decoded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Request {
    /// the sort key as sent; it may be one this version does not know
    pub key: u8,
    /// at most this many rows
    pub n: u16,
    /// only these processes (empty: every process)
    pub pids: Vec<u32>,
    /// only those whose name or pid holds this (empty: every process)
    pub name: String,
}

/// A `p` request's payload. Corrupt: one that is not exactly those fields,
/// a list longer than [`MAX_PIDS`], a text longer than [`MAX_NAME`] or not
/// UTF-8, or both a list and a text.
pub fn decode_request(payload: &[u8]) -> Result<Request, Corrupt> {
    let mut r = crate::codec::Reader::new(payload);
    let key = r.byte()?;
    let n = r.u16le()?;
    let count = r.u16le()? as usize;
    let name = if count == 0 { &payload[payload.len() - r.rest()..] } else { &[] };
    if count > MAX_PIDS || name.len() > MAX_NAME || r.rest() != count * 4 + name.len() {
        return Err(Corrupt);
    }
    let pids = (0..count).map(|_| r.u32le()).collect::<Result<_, _>>()?;
    let name = std::str::from_utf8(name).map_err(|_| Corrupt)?.to_string();
    Ok(Request { key, n, pids, name })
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
    /// None when withheld (`[api] proc_args`; by default from TCP clients
    /// that did not authenticate over an encrypted session) or not readable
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
    /// GPU, % of one GPU (NVIDIA NVML, Linux DRM fdinfo, macOS Apple GPU;
    /// can exceed 100 across multiple GPUs)
    pub gpu: Option<f64>,
    /// resident GPU memory (VRAM), bytes (NVIDIA NVML, Linux DRM fdinfo;
    /// None when unavailable or on unified memory / macOS)
    pub gpu_mem: Option<u64>,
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
    /// normalized cgroup v2 container or systemd unit label (Linux, e.g.
    /// `docker:a1b2c3d4e5f6`, `postgres.service`, `session-2.scope`);
    /// None for the root cgroup, unsupported platforms, or older daemons
    pub cgroup: Option<String>,
    /// outermost `.app` bundle name derived from the kernel executable path
    /// (macOS, e.g. `Brave Browser.app`, `Visual Studio Code - Insiders.app`);
    /// None for non-bundle processes, other platforms, or older daemons
    pub app_bundle: Option<String>,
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
    /// the answer holds only the pids the request listed (`pids=` in the
    /// header; [`request_pids_frame`])
    pub by_pid: bool,
    /// the request looked for a name ([`request_named_frame`]): how many
    /// processes it matches (`matches=`), of which at most n are here
    pub matches: Option<u32>,
    /// the processes, by the sort key, highest first
    pub processes: Vec<Process>,
}

with_fields!(Process {
    with_pid => pid = u32,
    with_user => user: String,
    with_name => name: String,
    with_sleep => sleep: Vec<String>,
} opt {
    with_ppid => ppid = u32,
    with_args => args: String,
    with_state => state = char,
    with_threads => threads = u32,
    with_cpu => cpu = f64,
    with_mem => mem = u64,
    with_read_rate => read_rate = f64,
    with_write_rate => write_rate = f64,
    with_rx_rate => rx_rate = f64,
    with_tx_rate => tx_rate = f64,
    with_watts => watts = f64,
    with_cpu_time => cpu_time = Duration,
    with_read_total => read_total = u64,
    with_write_total => write_total = u64,
    with_rx_total => rx_total = u64,
    with_tx_total => tx_total = u64,
    with_gpu => gpu = f64,
    with_gpu_mem => gpu_mem = u64,
    with_energy_12h => energy_12h = f64,
    with_start => start = SystemTime,
    with_pgid => pgid = u32,
    with_tpgid => tpgid = u32,
    with_cgroup => cgroup: String,
});
with_fields!(Processes {
    with_sort => sort = SortKey,
    with_keys => keys: Vec<SortKey>,
    with_energy_estimated => energy_estimated = bool,
    with_procs => procs = u32,
    with_unreadable => unreadable = u32,
    with_window => window = Duration,
    with_interval => interval = Duration,
    with_energy_span => energy_span = Duration,
    with_by_pid => by_pid = bool,
    with_processes => processes: Vec<Process>,
} opt {
    with_matches => matches = u32,
});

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

/// Columns of a `P` row; a row with fewer is skipped.
pub const COLUMNS: usize = 25;

/// Parse a `P` payload. Unknown header keys and extra columns are
/// ignored; rows without a pid or with fewer than [`COLUMNS`] columns are
/// skipped; a payload that is not UTF-8 is Corrupt.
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
            "pids" => p.by_pid = true,
            "matches" => p.matches = v.parse().ok(),
            _ => {}
        }
    }
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.split('\t').count() < COLUMNS {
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
        r.gpu_mem = uint(f.next());
        r.cgroup = f.next().filter(|s| !s.is_empty() && *s != "-").map(str::to_string);
        r.app_bundle = f.next().filter(|s| !s.is_empty() && *s != "-").map(str::to_string);
        p.processes.push(r);
    }
    Ok(p)
}

/// Write `p` as a `P` answer, as a daemon writes it (for a test double of
/// a daemon): the header, a blank line, one row per process. Tabs and
/// line breaks in texts become spaces; a rate's fraction is kept to the
/// daemon's precision (CPU and GPU 0.1, watts 0.001, CPU time 0.01 s,
/// bytes whole).
pub fn write(out: &mut String, p: &Processes) {
    use std::fmt::Write as _;
    let keys: Vec<&str> = p.keys.iter().map(|k| k.name()).collect();
    let _ = write!(
        out,
        "sort={}\nkeys={}\nenergy={}\nprocs={}\nunreadable={}\nwindow={:.2}\ninterval={}\n",
        p.sort.name(),
        keys.join(","),
        if p.energy_estimated { "est" } else { "measured" },
        p.procs,
        p.unreadable,
        p.window.as_secs_f64(),
        p.interval.as_secs()
    );
    if !p.energy_span.is_zero() {
        let _ = writeln!(out, "e12span={}", p.energy_span.as_secs());
    }
    if p.by_pid {
        let _ = writeln!(out, "pids={}", p.processes.len());
    }
    if let Some(n) = p.matches {
        let _ = writeln!(out, "matches={n}");
    }
    out.push('\n');
    let text = |out: &mut String, s: &str| out.extend(s.chars().map(|c| if matches!(c, '\t' | '\n' | '\r') { ' ' } else { c }));
    let num = |out: &mut String, v: Option<f64>, prec: usize| match v {
        Some(x) if x.is_finite() => {
            let _ = write!(out, "{x:.prec$}");
        }
        _ => out.push('-'),
    };
    let int = |out: &mut String, v: Option<u64>| match v {
        Some(x) => {
            let _ = write!(out, "{x}");
        }
        None => out.push('-'),
    };
    for r in &p.processes {
        let _ = write!(out, "{}\t", r.pid);
        if r.user.is_empty() {
            out.push('-');
        } else {
            text(out, &r.user);
        }
        out.push('\t');
        num(out, r.cpu, 1);
        out.push('\t');
        int(out, r.mem);
        for v in [r.read_rate, r.write_rate, r.rx_rate, r.tx_rate] {
            out.push('\t');
            num(out, v, 0);
        }
        out.push('\t');
        num(out, r.watts, 3);
        out.push('\t');
        text(out, &r.name);
        out.push('\t');
        text(out, r.args.as_deref().unwrap_or(""));
        let _ = write!(out, "\t{}\t{}\t{}\t", r.ppid.unwrap_or(0), r.state.unwrap_or('-'), r.threads.unwrap_or(0));
        num(out, r.cpu_time.map(|d| d.as_secs_f64()), 2);
        for v in [r.read_total, r.write_total, r.rx_total, r.tx_total] {
            out.push('\t');
            int(out, v);
        }
        out.push('\t');
        num(out, r.gpu, 1);
        out.push('\t');
        num(out, r.energy_12h, 0);
        out.push('\t');
        if r.sleep.is_empty() {
            out.push('-');
        } else {
            text(out, &r.sleep.join(","));
        }
        out.push('\t');
        int(out, r.start.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).filter(|&ms| ms > 0));
        out.push('\t');
        int(out, r.pgid.map(u64::from));
        out.push('\t');
        int(out, r.tpgid.map(u64::from));
        out.push('\t');
        int(out, r.gpu_mem);
        out.push('\t');
        match r.cgroup.as_deref().map(|s| utf8_prefix(s, MAX_CGROUP_LEN)).filter(|s| !s.is_empty() && *s != "-") {
            Some(cg) => text(out, cg),
            None => out.push('-'),
        }
        if let Some(bundle) = r.app_bundle.as_deref().map(|s| utf8_prefix(s, MAX_CGROUP_LEN)).filter(|s| !s.is_empty() && *s != "-") {
            out.push('\t');
            text(out, bundle);
        }
        out.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_what_it_reads() {
        let a = Process::default()
            .with_pid(7)
            .with_user("root")
            .with_name("srv")
            .with_args("srv -p 80")
            .with_ppid(1)
            .with_state('R')
            .with_threads(4)
            .with_cpu(12.5)
            .with_mem(2048)
            .with_read_rate(10.0)
            .with_watts(1.25)
            .with_cpu_time(Duration::from_millis(3500))
            .with_read_total(100)
            .with_gpu(5.5)
            .with_gpu_mem(4_294_967_296)
            .with_energy_12h(60.0)
            .with_sleep(["sys".to_string(), "disp".to_string()])
            .with_start(SystemTime::UNIX_EPOCH + Duration::from_millis(1_797_000_000_123))
            .with_pgid(7)
            .with_tpgid(9)
            .with_cgroup("docker:a1b2c3d4e5f6");
        let p = Processes::default()
            .with_sort(SortKey::Mem)
            .with_keys([SortKey::Cpu, SortKey::Mem])
            .with_energy_estimated(true)
            .with_procs(400)
            .with_unreadable(2)
            .with_window(Duration::from_secs(2))
            .with_interval(Duration::from_secs(4))
            .with_energy_span(Duration::from_secs(3600))
            .with_by_pid(true)
            .with_matches(3)
            .with_processes([a, Process::default().with_pid(8).with_name("tab\there").with_cgroup("unit\tname\n2")]);
        let mut text = String::new();
        write(&mut text, &p);
        let mut got = parse(text.as_bytes()).unwrap();
        assert_eq!(got.processes[1].name, "tab here");
        assert_eq!(got.processes[1].cgroup.as_deref(), Some("unit name 2"));
        got.processes[1].name = "tab\there".into();
        got.processes[1].cgroup = Some("unit\tname\n2".into());
        assert_eq!(got, p, "{text}");
    }

    #[test]
    fn keys_round_trip() {
        for (i, k) in SortKey::ALL.into_iter().enumerate() {
            assert_eq!(k.as_u8() as usize, i);
            assert_eq!(SortKey::from_name(k.name()), Some(k));
        }
        assert_eq!(SortKey::from_name("nope"), None);
        let mut b = Vec::new();
        request_frame(&mut b, SortKey::Time, 500);
        assert_eq!(b, [6, 0, 0, 0, b'p', 5, 0xf4, 1, 0, 0]);
    }

    #[test]
    fn pid_lists() {
        let mut b = Vec::new();
        request_pids_frame(&mut b, SortKey::Mem, 5, &[]).unwrap();
        let mut plain = Vec::new();
        request_frame(&mut plain, SortKey::Mem, 5);
        assert_eq!(b, plain, "no pids: the plain request");
        assert_eq!(decode_request(&b[5..]).unwrap(), Request { key: 1, n: 5, ..Default::default() });
        let many: Vec<u32> = (1..=MAX_PIDS as u32).collect();
        let mut b = Vec::new();
        request_pids_frame(&mut b, SortKey::Cpu, 9, &many).unwrap();
        assert_eq!(decode_request(&b[5..]).unwrap(), Request { n: 9, pids: many.clone(), ..Default::default() });
        assert_eq!(request_pids_frame(&mut Vec::new(), SortKey::Cpu, 9, &[many, vec![1]].concat()), None);
        // every field is there: a short payload, a list cut short or too
        // long, or bytes after the list are corrupt
        for bad in [&b""[..], &[3, 7], &[0, 1, 0], &[0, 1, 0, 2, 0, 1, 0, 0, 0], &[0, 1, 0, 1], &[0, 1, 0, 1, 0, 9, 0, 0, 0, 0xff], &[0, 1, 0, 0, 0, 0xff]] {
            assert_eq!(decode_request(bad), Err(Corrupt), "{bad:?}");
        }
        assert_eq!(decode_request(&[&[0u8, 1, 0][..], &257u16.to_le_bytes(), &[0; 257 * 4]].concat()), Err(Corrupt));
        assert_eq!(decode_request(&[0, 1, 0, 1, 0, 9, 0, 0, 0]).unwrap().pids, [9]);
        assert!(parse(b"sort=cpu\npids=2\n\n").unwrap().by_pid);
        assert!(!parse(b"sort=cpu\n\n").unwrap().by_pid);
        // a name in place of the pids
        let mut b = Vec::new();
        request_named_frame(&mut b, SortKey::Mem, 7, "Änd").unwrap();
        assert_eq!(decode_request(&b[5..]).unwrap(), Request { key: 1, n: 7, name: "Änd".into(), ..Default::default() });
        assert_eq!(request_named_frame(&mut b, SortKey::Cpu, 1, ""), None);
        assert_eq!(request_named_frame(&mut b, SortKey::Cpu, 1, &"x".repeat(MAX_NAME + 1)), None);
        assert_eq!(decode_request(&[&[0u8, 1, 0, 0, 0][..], &[b'x'; MAX_NAME + 1]].concat()), Err(Corrupt));
        assert_eq!(parse(b"sort=cpu\nmatches=12\n\n").unwrap().matches, Some(12));
    }

    #[test]
    fn parses_every_column_and_skips_short_rows() {
        let text = "sort=disk\nkeys=cpu,mem,disk,energy,time,later\nenergy=est\nprocs=412\nunreadable=3\nwindow=2.00\ninterval=4\ne12span=3600\nfuture=1\n\n\
            7\troot\t12.5\t2048\t10\t20\t30\t40\t1.250\tsrv\tsrv -p 80\t1\tR\t4\t3.50\t100\t200\t300\t400\t5.5\t60\tsys,disp\t1797000000123\t7\t9\tnext\n\
            8\t-\t-\t-\t-\t-\t-\t-\t-\tz\t\t0\t-\t0\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n\
            9\tme\t0.0\t1\n\
            x\tbad row\n";
        let p = parse(text.as_bytes()).unwrap();
        assert_eq!((p.sort, p.energy_estimated, p.procs, p.unreadable), (SortKey::Disk, true, 412, 3));
        assert_eq!(p.keys, [SortKey::Cpu, SortKey::Mem, SortKey::Disk, SortKey::Energy, SortKey::Time]);
        assert_eq!((p.window, p.interval, p.energy_span), (Duration::from_secs(2), Duration::from_secs(4), Duration::from_secs(3600)));
        assert_eq!(p.processes.len(), 2);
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
        assert_eq!(parse(b"\xff"), Err(Corrupt));
        assert_eq!(parse(b"").unwrap(), Processes::default());
        // a start no SystemTime holds (Windows' is the narrowest) does not panic
        let far = "\n1\t-\t-\t-\t-\t-\t-\t-\t-\tx\t\t0\t-\t0\t-\t-\t-\t-\t-\t-\t-\t-\t18446744073709551615\t-\t-\n";
        let p = parse(far.as_bytes()).unwrap();
        assert_eq!(p.processes[0].start, SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(u64::MAX)));
        assert_eq!(parse(b"\n1\t-\t-\t-\t-\t-\t-\t-\t-\tx\t\t0\t-\t0\t-\t-\t-\t-\t-\t-\t-\t-\t9223372036854775807\t-\t-\n").unwrap().processes.len(), 1);
    }

    #[test]
    fn parses_25_26_27_and_28_column_rows() {
        // 25 columns (older daemon without gpu_mem or cgroup) -> both None
        let row25 = "10\tu\t1.0\t1024\t-\t-\t-\t-\t-\tapp\t\t1\tS\t1\t0.50\t-\t-\t-\t-\t12.5\t-\t-\t1797000000000\t10\t10";
        // 26 columns with explicit VRAM bytes, no cgroup -> cgroup is None
        let row26 = "11\tu\t2.0\t2048\t-\t-\t-\t-\t-\ttrain\tpython train.py\t1\tR\t4\t9.00\t-\t-\t-\t-\t85.0\t-\t-\t1797000000000\t11\t-\t2147483648";
        // 26 columns with unknown VRAM ('-')
        let row26_dash = "12\tu\t0.0\t512\t-\t-\t-\t-\t-\tsh\t\t1\tS\t1\t0.01\t-\t-\t-\t-\t-\t-\t-\t1797000000000\t12\t12\t-";
        // 27 columns with explicit cgroup label
        let row27 = "13\tu\t0.5\t4096\t-\t-\t-\t-\t-\tcuda\t\t1\tS\t2\t1.00\t-\t-\t-\t-\t40.0\t-\t-\t1797000000000\t13\t-\t536870912\tdocker:a1b2c3d4e5f6";
        // 27 columns with '-' cgroup -> None
        let row27_dash = "14\tu\t0.1\t1024\t-\t-\t-\t-\t-\tinit\t\t0\tS\t1\t0.10\t-\t-\t-\t-\t-\t-\t-\t1797000000000\t14\t-\t-\t-";
        // 28 columns (extra trailing column ignored)
        let row28 = "15\tu\t1.2\t8192\t-\t-\t-\t-\t-\tpostgres\t\t1\tS\t3\t2.50\t-\t-\t-\t-\t-\t-\t-\t1797000000000\t15\t-\t-\tpostgresql.service\tfuture";
        let payload = format!("sort=cpu\n\n{row25}\n{row26}\n{row26_dash}\n{row27}\n{row27_dash}\n{row28}\n");
        let p = parse(payload.as_bytes()).unwrap();
        assert_eq!(p.processes.len(), 6);
        assert_eq!((p.processes[0].pid, p.processes[0].gpu, p.processes[0].gpu_mem, p.processes[0].cgroup.as_deref()), (10, Some(12.5), None, None));
        assert_eq!(
            (p.processes[1].pid, p.processes[1].gpu, p.processes[1].gpu_mem, p.processes[1].cgroup.as_deref()),
            (11, Some(85.0), Some(2_147_483_648), None)
        );
        assert_eq!((p.processes[2].pid, p.processes[2].gpu, p.processes[2].gpu_mem, p.processes[2].cgroup.as_deref()), (12, None, None, None));
        assert_eq!(
            (p.processes[3].pid, p.processes[3].gpu, p.processes[3].gpu_mem, p.processes[3].cgroup.as_deref()),
            (13, Some(40.0), Some(536_870_912), Some("docker:a1b2c3d4e5f6"))
        );
        assert_eq!((p.processes[4].pid, p.processes[4].gpu_mem, p.processes[4].cgroup.as_deref()), (14, None, None));
        assert_eq!((p.processes[5].pid, p.processes[5].gpu_mem, p.processes[5].cgroup.as_deref()), (15, None, Some("postgresql.service")));
    }

    #[test]
    fn write_caps_cgroup_at_utf8_boundary() {
        // 63 ASCII bytes + a 2-byte UTF-8 char 'é' + trailing bytes -> capped cleanly at 63 bytes
        let long = format!("{}éxyz", "a".repeat(63));
        let p = Processes::default().with_processes([Process::default().with_pid(1).with_name("x").with_cgroup(long)]);
        let mut out = String::new();
        write(&mut out, &p);
        let got = parse(out.as_bytes()).unwrap();
        let cg = got.processes[0].cgroup.as_deref().unwrap();
        assert_eq!(cg.len(), 63);
        assert_eq!(cg, "a".repeat(63));
    }
}
