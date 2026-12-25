use super::*;

// ---------------------------------------------------------------- Linux parsers

#[derive(Debug, PartialEq)]
pub struct StatFields<'a> {
    pub comm: &'a [u8],
    pub state: u8,
    pub ppid: i32,
    /// process group
    pub pgrp: i32,
    /// foreground process group of the controlling terminal, if any
    pub tpgid: Option<i32>,
    /// utime + stime
    pub ticks: u64,
    pub threads: u32,
    /// starttime, clock ticks after boot
    pub start: u64,
    pub rss_pages: u64,
}

#[inline]
pub(super) fn parse_u64_bytes(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(v)
}

#[inline]
pub(crate) fn parse_i32_bytes(s: &[u8]) -> Option<i32> {
    let (neg, d) = match s.first() {
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    };
    let u = parse_u64_bytes(d)?;
    if neg {
        if u > (i32::MAX as u64) + 1 {
            return None;
        }
        Some((u as i64).wrapping_neg() as i32)
    } else {
        i32::try_from(u).ok()
    }
}

/// Parse /proc/<pid>/stat. The command name may hold spaces and parentheses,
/// so the fields start after the last ')'. Allocation-free.
pub fn parse_stat(text: &[u8]) -> Option<StatFields<'_>> {
    let open = text.iter().position(|&b| b == b'(')?;
    let close = text.iter().rposition(|&b| b == b')')?;
    if close < open || close + 2 > text.len() {
        return None;
    }
    let mut f: [&[u8]; 22] = [&[]; 22];
    let mut count = 0usize;
    let rest = &text[close + 1..];
    let mut i = 0;
    while i < rest.len() && count < 22 {
        while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\n') {
            i += 1;
        }
        let start = i;
        while i < rest.len() && rest[i] != b' ' && rest[i] != b'\n' {
            i += 1;
        }
        if i > start {
            f[count] = &rest[start..i];
            count += 1;
        }
    }
    if count < 22 {
        return None;
    }
    let u = |s: &[u8]| parse_u64_bytes(s).unwrap_or(0);
    Some(StatFields {
        comm: &text[open + 1..close],
        state: f[0].first().copied().unwrap_or(b'?'),
        ppid: parse_i32_bytes(f[1]).unwrap_or(0),
        pgrp: parse_i32_bytes(f[2]).unwrap_or(0),
        tpgid: parse_i32_bytes(f[5]).filter(|&g| g > 0),
        ticks: u(f[11]).saturating_add(u(f[12])),
        threads: u(f[17]).min(u32::MAX as u64) as u32,
        start: u(f[19]),
        rss_pages: u(f[21]),
    })
}

#[inline]
pub(super) fn trim_space_tab(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b == b' ' || b == b'\t' {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b == b' ' || b == b'\t' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

/// read_bytes and write_bytes from /proc/<pid>/io (storage I/O, not cache).
pub fn parse_io(text: &[u8]) -> Option<[u64; 2]> {
    let mut out = [None, None];
    for line in text.split(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"read_bytes:") {
            out[0] = parse_u64_bytes(trim_space_tab(rest));
        } else if let Some(rest) = line.strip_prefix(b"write_bytes:") {
            out[1] = parse_u64_bytes(trim_space_tab(rest));
        }
    }
    Some([out[0]?, out[1]?])
}

/// Real uid from /proc/<pid>/status ("Uid:\treal\teffective...").
pub fn parse_status_uid(text: &[u8]) -> Option<u32> {
    for line in text.split(|&b| b == b'\n') {
        let Some(rest) = line.strip_prefix(b"Uid:") else { continue };
        let first = rest.split(|&b| b == b' ' || b == b'\t').find(|x| !x.is_empty())?;
        return parse_u64_bytes(first).and_then(|v| u32::try_from(v).ok());
    }
    None
}

/// /proc/<pid>/cmdline (NUL-separated) as one line, tabs and controls
/// replaced, at most `max` bytes.
pub fn cmdline(raw: &[u8], max: usize) -> String {
    let mut s = raw;
    while let [rest @ .., 0] = s {
        s = rest;
    }
    let n = s.len().min(max);
    let b: Vec<u8> = s[..n].iter().map(|&ch| if ch < 0x20 || ch == 0x7f { b' ' } else { ch }).collect();
    no_controls(String::from_utf8_lossy(sys::utf8_prefix(&b, n)).into_owned(), ' ')
}

#[inline]
pub(super) fn is_control(c: char) -> bool {
    c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c)
}

/// `s` with C0, DEL and C1 control characters replaced by `with` (C1 ones
/// arrive UTF-8 encoded, so a byte filter alone misses them; some terminals
/// act on them like ESC sequences).
pub(crate) fn no_controls(s: String, with: char) -> String {
    if !s.contains(is_control) {
        return s;
    }
    s.chars().map(|c| if is_control(c) { with } else { c }).collect()
}

/// macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
/// Returns the NUL-terminated kernel executable path (before `argv[]`), if valid UTF-8.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn proc_exec_path2(raw: &[u8]) -> Option<&str> {
    if raw.len() < 5 {
        return None;
    }
    let tail = &raw[4..];
    let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    (end > 0).then(|| std::str::from_utf8(&tail[..end]).ok()).flatten()
}

/// Extract the outermost macOS `.app` bundle name (e.g. `"Brave Browser.app"`,
/// `"Visual Studio Code - Insiders.app"`) from a process's kernel executable
/// path (never from space-joined CLI arguments).
///
/// Nested helper bundles (e.g. `.../Brave Browser.app/Contents/Frameworks/Brave Browser Helper.app/...`)
/// roll up to the outer `.app` bundle.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn mac_app_bundle_from_exec(exec_path: &str) -> Option<&str> {
    if !exec_path.starts_with('/') {
        return None;
    }
    const MARKER: &str = ".app/Contents/";
    let at = exec_path.find(MARKER)?;
    let rest = &exec_path[at + MARKER.len()..];
    if !["MacOS/", "Frameworks/", "Helpers/", "XPCServices/", "Library/", "PlugIns/", "Resources/", "SharedSupport/"].iter().any(|sub| rest.starts_with(sub)) {
        return None;
    }
    let slash = exec_path[..at].rfind('/')?;
    let name = &exec_path[slash + 1..at + 4];
    (!name.starts_with('.') && name.len() > 4).then_some(name)
}

/// macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
/// Returns argc and the bytes from the first argument on.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn procargs2_split(raw: &[u8]) -> Option<(i32, &[u8])> {
    if raw.len() < 4 {
        return None;
    }
    let argc = i32::from_le_bytes(raw[..4].try_into().unwrap());
    let mut i = 4;
    while i < raw.len() && raw[i] != 0 {
        i += 1; // exec path
    }
    while i < raw.len() && raw[i] == 0 {
        i += 1; // padding
    }
    Some((argc, &raw[i..]))
}

/// The environment block of a KERN_PROCARGS2 buffer: the `NAME=value`
/// strings after the arguments (empty when the kernel left them out, as
/// current macOS does for any process but the caller's own unless root).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn procargs2_env(raw: &[u8]) -> &[u8] {
    let Some((argc, mut rest)) = procargs2_split(raw) else { return &[] };
    for _ in 0..argc.max(0) {
        match rest.iter().position(|&b| b == 0) {
            Some(i) => rest = &rest[i + 1..],
            None => return &[],
        }
    }
    rest
}

/// The variables `names` of `pid`'s environment (macOS, KERN_PROCARGS2),
/// in `buf`; None when the kernel gives no environment for it (another
/// process than this one, without root).
#[cfg(target_os = "macos")]
pub(crate) fn mac_env(pid: i32, buf: &mut Vec<u8>, names: &[String]) -> Option<Vec<(String, String)>> {
    if buf.is_empty() {
        *buf = vec![0u8; 256 * 1024];
    }
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
    // SAFETY: buf holds len bytes; mib has 3 entries.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    let block = procargs2_env(&buf[..len]);
    // an empty block: left out, not a process without an environment
    if block.first().is_none_or(|&b| b == 0) {
        return None;
    }
    Some(crate::listening::pick_env(block, names))
}

/// All `NAME=value` environment entries of `pid` from `KERN_PROCARGS2`
/// (macOS; used by `macos-helper`'s `EA` query for own-UID processes).
#[cfg(target_os = "macos")]
pub(crate) fn mac_env_all(pid: i32, buf: &mut Vec<u8>) -> Option<Vec<String>> {
    if buf.len() < 1 << 20 {
        *buf = vec![0u8; 1 << 20];
    }
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
    // SAFETY: buf holds len bytes; mib has 3 entries.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    let block = procargs2_env(&buf[..len]);
    let mut out = Vec::new();
    for entry in block.split(|&b| b == 0) {
        if entry.is_empty() {
            break;
        }
        out.push(String::from_utf8_lossy(entry).into_owned());
        if out.len() >= 8192 {
            break;
        }
    }
    Some(out)
}

/// The arguments of a KERN_PROCARGS2 buffer joined by spaces, at most
/// `max` bytes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn proc_args2(raw: &[u8], max: usize) -> String {
    let Some((argc, raw)) = procargs2_split(raw) else { return String::new() };
    let mut i = 0;
    let mut o: Vec<u8> = Vec::new();
    let mut k = 0;
    while k < argc && i < raw.len() && o.len() < max {
        if k > 0 {
            o.push(b' ');
        }
        while i < raw.len() && raw[i] != 0 && o.len() < max {
            let ch = raw[i];
            o.push(if ch < 0x20 || ch == 0x7f { b' ' } else { ch });
            i += 1;
        }
        i += 1;
        k += 1;
    }
    o.truncate(max);
    let n = o.len();
    no_controls(String::from_utf8_lossy(sys::utf8_prefix(&o, n)).into_owned(), ' ')
}

/// A process's metadata from libproc (macOS), as the helper's `M` query
/// and the unprivileged scan both read it.
#[cfg(target_os = "macos")]
pub(crate) struct MacMeta {
    /// proc_name, else the 16-byte comm (empty: neither readable)
    pub name: String,
    /// (uid, ppid, state) when proc_bsdshortinfo is readable
    pub ids: Option<(u32, i32, char)>,
    /// joined arguments, at most 512 bytes (empty unless asked for)
    pub args: String,
    /// outermost `.app` bundle name from `KERN_PROCARGS2` exec path (empty if none)
    pub bundle: String,
}

/// `pid`'s name, ids and, given a buffer for KERN_PROCARGS2, arguments.
#[cfg(target_os = "macos")]
pub(crate) fn mac_meta(pid: i32, args_buf: Option<&mut Vec<u8>>) -> MacMeta {
    use crate::collect::darwin as d;
    let mut name = crate::appenergy::proc_name(pid);
    let mut si = d::BsdShortInfo::default();
    let sz = std::mem::size_of::<d::BsdShortInfo>() as i32;
    // SAFETY: si is a proc_bsdshortinfo-sized buffer.
    let ids = (unsafe { d::proc_pidinfo(pid, 13, 0, &mut si as *mut _ as *mut libc::c_void, sz) } == sz).then(|| {
        if name.is_empty() {
            let end = si.comm.iter().position(|&b| b == 0).unwrap_or(16);
            name = String::from_utf8_lossy(sys::utf8_prefix(&si.comm[..end], 32)).into_owned();
        }
        let state = match si.status {
            1 => 'I',
            2 => 'R',
            3 => 'S',
            4 => 'T',
            5 => 'Z',
            _ => '\0',
        };
        (si.uid, si.ppid as i32, state)
    });
    let mut args = String::new();
    let mut bundle = String::new();
    if let Some(buf) = args_buf {
        // the argument area includes the environment: it can be far over a
        // page, and a short buffer fails the call
        if buf.is_empty() {
            *buf = vec![0u8; 256 * 1024];
        }
        let mut len = buf.len();
        let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
        // SAFETY: buf holds len bytes; mib has 3 entries.
        if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } == 0 {
            let raw = &buf[..len];
            args = proc_args2(raw, 512);
            if let Some(b) = proc_exec_path2(raw).and_then(mac_app_bundle_from_exec) {
                bundle = no_controls(sys::str_prefix(b, crate::collect::cgroup::MAX_CGROUP_LABEL_LEN).to_string(), ' ');
            }
        }
    }
    MacMeta { name, ids, args, bundle }
}

/// One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,".
pub fn parse_nettop_line(line: &str) -> Option<(i32, u64, u64)> {
    let mut it = line.split(',');
    let who = it.next()?;
    let dot = who.rfind('.')?;
    let pid = who[dot + 1..].parse().ok()?;
    let rx = it.next()?.parse().ok()?;
    let tx = it.next()?.parse().ok()?;
    Some((pid, rx, tx))
}

/// Per-process GPU busy % over a scan window `dt_s` from cumulative GPU
/// nanoseconds (`IOAccelerator` / `AGXDeviceUserClient` `AppUsage`
/// `accumulatedGPUTime`). A reused PID resets its baseline to 0; a decreased
/// counter (closed user client) yields 0%.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn gpu_busy_pct(prev_ns: Option<u64>, now_ns: Option<u64>, pid_reused: bool, dt_s: f64) -> Option<f32> {
    if !dt_s.is_finite() || dt_s <= 0.0 {
        return None;
    }
    let now = now_ns.unwrap_or(0);
    let was = if pid_reused { 0 } else { prev_ns.unwrap_or(0) };
    let delta = now.saturating_sub(was);
    Some((delta as f64 / 1e9 / dt_s * 100.0).clamp(0.0, 100.0) as f32)
}

// ---------------------------------------------------------------- wire format

/// Options for an answer.
#[derive(Clone, Copy)]
pub struct Opts {
    pub key: Key,
    pub n: usize,
    /// send command lines (`[api] proc_args` allows them to this client)
    pub args: bool,
}

/// Header fields of a `P` answer.
#[derive(Clone, Copy, Default, Debug)]
pub struct Header {
    pub sort: Key,
    pub keys: [bool; KEY_COUNT],
    pub energy_est: bool,
    pub procs: usize,
    pub unreadable: usize,
    pub window: f64,
    /// seconds between the daemon's scans (0: no answer yet)
    pub interval: f64,
    /// seconds the 12-hour energy column covers (0: not offered)
    pub e12span: f64,
    /// the answer to a request for single pids, not the top rows
    pub by_pid: bool,
    /// the answer to a request for a name: how many processes match it
    pub matches: Option<usize>,
}

#[derive(Clone, Default, Debug)]
pub struct Row {
    pub pid: i32,
    pub ppid: i32,
    pub state: char,
    pub threads: u32,
    pub user: String,
    pub cpu: Option<f64>,
    pub mem: Option<f64>,
    pub rd: Option<f64>,
    pub wr: Option<f64>,
    pub rx: Option<f64>,
    pub tx: Option<f64>,
    pub watts: Option<f64>,
    pub name: String,
    pub args: String,
    /// cumulative CPU seconds; disk and network byte totals (None: not
    /// readable)
    pub time: Option<f64>,
    pub rdtot: Option<f64>,
    pub wrtot: Option<f64>,
    pub rxtot: Option<f64>,
    pub txtot: Option<f64>,
    /// GPU % (NVIDIA NVML, Linux DRM fdinfo, macOS Apple GPU)
    pub gpu: Option<f64>,
    /// resident GPU VRAM, bytes (NVIDIA NVML, Linux DRM fdinfo)
    pub gpu_mem: Option<u64>,
    /// joules over the host's 12-hour ledger (macOS)
    pub e12: Option<f64>,
    /// power assertion codes, comma-joined: sys disp bg net (macOS)
    pub sleep: String,
    /// start time, Unix ms (None: unknown or omitted)
    pub start_ms: Option<i64>,
    /// normalized cgroup v2 container or systemd unit label (Linux; empty when absent)
    pub cgroup: String,
    /// outermost `.app` bundle name from the kernel executable path (macOS; empty when absent)
    pub bundle: String,
}

pub(super) fn opt_num(s: &str) -> Option<f64> {
    if s.is_empty() || s == "-" {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

pub(super) fn opt_u64(s: &str) -> Option<u64> {
    if s.is_empty() || s == "-" {
        return None;
    }
    s.parse::<u64>().ok().or_else(|| opt_num(s).filter(|v| *v >= 0.0 && *v < 1.8e19).map(|v| v as u64))
}

/// Parse a `P` payload: header lines (key=value) up to an empty line, then
/// one tab-separated row per process, at most `max` rows. Unknown header
/// keys and extra columns are ignored.
pub fn parse(payload: &[u8], max: usize) -> (Header, Vec<Row>) {
    let text = String::from_utf8_lossy(payload);
    let mut hdr = Header::default();
    let mut it = text.split('\n');
    for line in it.by_ref() {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "sort" => hdr.sort = Key::from_name(v).unwrap_or(Key::Cpu),
            "keys" => {
                for name in v.split(',') {
                    if let Some(kk) = Key::from_name(name) {
                        hdr.keys[kk as usize] = true;
                    }
                }
            }
            "energy" => hdr.energy_est = v == "est",
            "procs" => hdr.procs = v.parse().unwrap_or(0),
            "unreadable" => hdr.unreadable = v.parse().unwrap_or(0),
            "window" => hdr.window = opt_num(v).unwrap_or(0.0),
            "interval" => hdr.interval = opt_num(v).unwrap_or(0.0),
            "e12span" => hdr.e12span = opt_num(v).unwrap_or(0.0),
            "pids" => hdr.by_pid = true,
            "matches" => hdr.matches = v.parse().ok(),
            _ => {}
        }
    }
    let mut rows = Vec::new();
    for line in it {
        if rows.len() == max {
            break;
        }
        if line.is_empty() {
            continue;
        }
        let mut f = line.split('\t');
        let Some(Ok(pid)) = f.next().map(str::parse::<i32>) else { continue };
        let mut next = || f.next().unwrap_or("");
        let user = next().to_string();
        let cpu = opt_num(next());
        let mem = opt_num(next());
        let rd = opt_num(next());
        let wr = opt_num(next());
        let rx = opt_num(next());
        let tx = opt_num(next());
        let watts = opt_num(next());
        let name = next().to_string();
        let args = next().to_string();
        let ppid = next().parse::<i32>().unwrap_or(0);
        let state = next().chars().next().filter(|&c| c != '-').unwrap_or('\0');
        let threads = next().parse::<u32>().unwrap_or(0);
        let time = opt_num(next());
        let rdtot = opt_num(next());
        let wrtot = opt_num(next());
        let rxtot = opt_num(next());
        let txtot = opt_num(next());
        let gpu = opt_num(next());
        let e12 = opt_num(next());
        let sleep = next();
        let sleep = if sleep == "-" { String::new() } else { sleep.to_string() };
        let start_ms = next().parse::<i64>().ok().filter(|&v| v > 0);
        let _pgid = next();
        let _tpgid = next();
        let gpu_mem = opt_u64(next());
        let cg = next();
        let cgroup = if cg == "-" { String::new() } else { cg.to_string() };
        let bnd = next();
        let bundle = if bnd == "-" { String::new() } else { bnd.to_string() };
        rows.push(Row {
            pid,
            ppid,
            state,
            threads,
            user,
            cpu,
            mem,
            rd,
            wr,
            rx,
            tx,
            watts,
            name,
            args,
            time,
            rdtot,
            wrtot,
            rxtot,
            txtot,
            gpu,
            gpu_mem,
            e12,
            sleep,
            start_ms,
            cgroup,
            bundle,
        });
    }
    (hdr, rows)
}

pub(super) fn num(out: &mut String, v: Option<f64>, prec: usize) {
    match v {
        Some(x) if x.is_finite() => {
            let _ = write!(out, "{:.*}", prec, x);
        }
        _ => out.push('-'),
    }
}

/// Write one row (see parse for the column order).
pub fn write_row(out: &mut String, p: &Proc, user: &str, args: &str, cgroup: Option<&str>, bundle: Option<&str>) {
    let _ = write!(out, "{}\t", p.pid);
    field(out, user);
    out.push('\t');
    num(out, p.cpu.map(f64::from), 1);
    out.push('\t');
    num(out, p.mem.map(|m| m as f64), 0);
    out.push('\t');
    num(out, p.rd, 0);
    out.push('\t');
    num(out, p.wr, 0);
    out.push('\t');
    num(out, p.rx, 0);
    out.push('\t');
    num(out, p.tx, 0);
    out.push('\t');
    num(out, p.watts.map(f64::from), 3);
    out.push('\t');
    field(out, &p.name);
    out.push('\t');
    field(out, args);
    out.push('\t');
    let _ = write!(out, "{}\t", p.ppid);
    if p.state != '\0' {
        out.push(p.state);
    } else {
        out.push('-');
    }
    let _ = write!(out, "\t{}\t", p.threads);
    num(out, p.time_s, 2);
    for v in [p.rdtot, p.wrtot, p.rxtot, p.txtot] {
        out.push('\t');
        num(out, v.map(|x| x as f64), 0);
    }
    out.push('\t');
    num(out, p.gpu.map(f64::from), 1);
    out.push('\t');
    num(out, p.e12, 0);
    out.push('\t');
    if p.sleep.is_empty() {
        out.push('-');
    } else {
        field(out, &p.sleep);
    }
    for v in [p.start_ms.filter(|&v| v > 0), p.pgid.map(i64::from).filter(|&v| v > 0), p.tpgid.map(i64::from)] {
        out.push('\t');
        match v {
            Some(v) => {
                let _ = write!(out, "{v}");
            }
            None => out.push('-'),
        }
    }
    out.push('\t');
    match p.gpu_mem {
        Some(v) => {
            let _ = write!(out, "{v}");
        }
        None => out.push('-'),
    }
    out.push('\t');
    match cgroup.map(|s| sys::str_prefix(s, crate::collect::cgroup::MAX_CGROUP_LABEL_LEN)).filter(|s| !s.is_empty() && *s != "-") {
        Some(cg) => field(out, cg),
        None => out.push('-'),
    }
    if let Some(b) = bundle.map(|s| sys::str_prefix(s, crate::collect::cgroup::MAX_CGROUP_LABEL_LEN)).filter(|s| !s.is_empty() && *s != "-") {
        out.push('\t');
        field(out, b);
    }
    out.push('\n');
}
