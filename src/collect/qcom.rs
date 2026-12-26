//! Optional Linux Qualcomm debugfs collector: Hexagon NPU CDSP sleep residency
//! (`npu.u`) and authoritative global Adreno/msm GEM resident memory (`q0.mem`),
//! read directly when permitted, else through the Tier-1 `bedside-read` helper
//! installed with `cap_dac_read_search=ep` (open-and-drop read-only helper).
//!
//! When the helper is absent or lacks its capability, `retry()` checks once a
//! minute by stat signature and spawns only when a candidate binary appears or
//! changes (e.g. `setcap`). A helper that dies restarts with doubling backoff.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Qualcomm Always-On XO timer frequency (19.2 MHz) used by `qcom_stats`.
pub const XO_HZ: f64 = 19_200_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    None,
    Direct,
    Helper,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QcomReading {
    /// Hexagon NPU active utilization % (derived from 19.2 MHz CDSP sleep residency).
    pub npu_busy_pct: Option<f64>,
    /// Authoritative kernel-wide Adreno/msm GEM resident memory in bytes (held between medium ticks).
    pub gem_res_bytes: Option<u64>,
}

struct Helper {
    child: Child,
    to: ChildStdin,
    from: ChildStdout,
    pending: Vec<u8>,
    line: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sig {
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

fn sig(p: &Path) -> Option<Sig> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    Some(Sig { dev: m.dev(), ino: m.ino(), mode: m.mode(), size: m.size(), mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()) })
}

const RETRY_NS: u64 = 60_000_000_000;
const RESTART_MAX_NS: u64 = 3_600_000_000_000;
const STABLE_NS: u64 = 600_000_000_000;
const STOP_MS: u64 = 50;
const NO_HELPER: &str = "Qualcomm debugfs is root-only; install bedside-read with cap_dac_read_search (see INSTALL.md)";

fn helper_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::fs::read_link("/proc/self/exe")
        && let Some(dir) = exe.parent()
    {
        paths.push(dir.join("bedside-read"));
    }
    paths.push(PathBuf::from("/usr/local/bin/bedside-read"));
    paths.push(PathBuf::from("/usr/bin/bedside-read"));
    paths
}

impl Helper {
    fn spawn(path: &Path) -> Option<Helper> {
        let mut child = Command::new(path).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let to = child.stdin.take()?;
        let from = child.stdout.take()?;
        Some(Helper { child, to, from, pending: Vec::with_capacity(128), line: Vec::with_capacity(128) })
    }

    fn read_line(&mut self) -> Option<&str> {
        let deadline = crate::sys::mono_ns() + 500_000_000;
        loop {
            if let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
                self.line.clear();
                self.line.extend_from_slice(&self.pending[..nl]);
                let rem = self.pending.len() - (nl + 1);
                self.pending.copy_within(nl + 1.., 0);
                self.pending.truncate(rem);
                let s = std::str::from_utf8(&self.line).ok()?;
                return Some(s.trim_matches([' ', '\r']));
            }
            if self.pending.len() >= 65536 {
                return None;
            }
            let rem_ns = deadline.saturating_sub(crate::sys::mono_ns());
            if rem_ns == 0 {
                return None;
            }
            let timeout_ms = rem_ns.div_ceil(1_000_000).min(500) as libc::c_int;
            let mut pfd = libc::pollfd { fd: self.from.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: pfd is one valid pollfd.
            let pr = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if pr < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            if pr == 0 {
                return None;
            }
            let mut b = [0u8; 512];
            match self.from.read(&mut b) {
                Ok(0) => return None,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
                Ok(k) => self.pending.extend_from_slice(&b[..k]),
            }
        }
    }

    fn request(&mut self, cmd: &[u8]) -> Option<&str> {
        self.to.write_all(cmd).ok()?;
        self.read_line()
    }

    fn stop(mut self) {
        drop(self.to);
        drop(self.from);
        // SAFETY: child is our own unreaped child process.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        for _ in 0..STOP_MS / 2 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let _ = self.child.kill();
        let _ = std::thread::Builder::new().name("qcom-reap".into()).spawn(move || self.child.wait());
    }
}

/// Parse `v1 cdsp:<ticks> gem_res:<bytes>` or `v1 -` from `bedside-read`.
/// Returns `None` if the line is malformed (not `v1 ...`).
pub fn parse_v1(line: &str) -> Option<(Option<u64>, Option<u64>)> {
    let rest = line.strip_prefix("v1 ")?;
    if rest.trim() == "-" {
        return Some((None, None));
    }
    let (mut cdsp, mut gem_res) = (None, None);
    for tok in rest.split_ascii_whitespace() {
        let (k, v) = tok.split_once(':')?;
        let n = v.parse::<u64>().ok()?;
        match k {
            "cdsp" => cdsp = Some(n),
            "gem_res" => gem_res = Some(n),
            _ => {}
        }
    }
    Some((cdsp, gem_res))
}

/// Extract `Accumulated Duration: <ticks>` from `qcom_stats/cdsp`.
pub fn parse_cdsp_accumulated(text: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("Accumulated Duration:") {
            return rest.trim().parse::<u64>().ok();
        }
    }
    None
}

/// Extract `Resident: <N> objects, <bytes> bytes` from `dri/<msm>/gem`.
pub fn parse_gem_resident_bytes(text: &str) -> Option<u64> {
    for line in text.rsplit('\n') {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("Resident:") else { continue };
        let Some((_, after_comma)) = rest.split_once(',') else { continue };
        let bytes_tok = after_comma.split_ascii_whitespace().next()?;
        return bytes_tok.parse::<u64>().ok();
    }
    None
}

/// Convert two consecutive CDSP sleep-residency `Accumulated Duration` readings
/// (19.2 MHz XO ticks) over `dt_s` seconds into active NPU utilization %.
pub fn cdsp_busy_pct(prev_ticks: u64, cur_ticks: u64, dt_s: f64) -> Option<f64> {
    if !dt_s.is_finite() || dt_s <= 0.0 || cur_ticks < prev_ticks {
        return None;
    }
    let sleep_s = (cur_ticks - prev_ticks) as f64 / XO_HZ;
    Some(((1.0 - sleep_s / dt_s) * 100.0).clamp(0.0, 100.0))
}

fn discover_msm_gem(dri_root: &Path) -> Option<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dri_root) else { return None };
    let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    for name in names {
        if name.starts_with("client-") {
            continue;
        }
        let dir = dri_root.join(&name);
        let Ok(drv) = std::fs::read_to_string(dir.join("name")) else { continue };
        let drv = drv.trim();
        if drv == "msm" || drv.starts_with("msm ") {
            let gem = dir.join("gem");
            if gem.exists() {
                return Some(gem);
            }
        }
    }
    None
}

fn read_direct_cdsp(f: &File) -> Option<u64> {
    let mut b = [0u8; 512];
    let raw = crate::sys::pread_one(f, &mut b)?;
    parse_cdsp_accumulated(std::str::from_utf8(raw).ok()?)
}

fn read_direct_gem(f: &mut File) -> Option<u64> {
    f.seek(SeekFrom::Start(0)).ok()?;
    let mut chunk = [0u8; 16384];
    let mut tail = Vec::with_capacity(2048);
    let mut total = 0usize;
    loop {
        let n = f.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n);
        if n >= 2048 {
            tail.clear();
            tail.extend_from_slice(&chunk[n - 2048..n]);
        } else {
            let overflow = (tail.len() + n).saturating_sub(2048);
            if overflow > 0 {
                tail.drain(..overflow);
            }
            tail.extend_from_slice(&chunk[..n]);
        }
        if total >= 64 * 1024 * 1024 {
            break;
        }
    }
    parse_gem_resident_bytes(&String::from_utf8_lossy(&tail))
}

pub struct QcomDebug {
    pub mode: Mode,
    pub problem: &'static str,
    pub has_cdsp: bool,
    pub has_gem: bool,
    cdsp_file: Option<File>,
    gem_file: Option<File>,
    helper: Option<Helper>,
    helper_cdsp: bool,
    helper_gem: bool,
    helper_path: Option<PathBuf>,
    prev_cdsp: Option<(u64, u64)>,
    gem_res_bytes: Option<u64>,
    want_helper: bool,
    paths: Vec<PathBuf>,
    sigs: Vec<Option<Sig>>,
    next_check_ns: u64,
    restart_at_ns: Option<u64>,
    backoff_ns: u64,
    started_ns: u64,
}

impl QcomDebug {
    pub fn new_inactive() -> Self {
        Self {
            mode: Mode::None,
            problem: "",
            has_cdsp: false,
            has_gem: false,
            cdsp_file: None,
            gem_file: None,
            helper: None,
            helper_cdsp: false,
            helper_gem: false,
            helper_path: None,
            prev_cdsp: None,
            gem_res_bytes: None,
            want_helper: false,
            paths: Vec::new(),
            sigs: Vec::new(),
            next_check_ns: 0,
            restart_at_ns: None,
            backoff_ns: RETRY_NS,
            started_ns: 0,
        }
    }

    /// Probe direct debugfs access, then `bedside-read` helper if this host
    /// has Qualcomm hardware (`has_qcom`: Adreno GPU or Hexagon CDSP detected).
    pub fn new(has_qcom: bool, now_ns: u64) -> Self {
        if !has_qcom {
            return Self::new_inactive();
        }
        Self::new_at(Path::new("/sys/kernel/debug/qcom_stats/cdsp"), Path::new("/sys/kernel/debug/dri"), helper_paths(), now_ns)
    }

    pub(crate) fn new_at(cdsp_path: &Path, dri_root: &Path, helper_candidates: Vec<PathBuf>, now_ns: u64) -> Self {
        let mut q = Self::new_inactive();
        let cdsp_file = File::open(cdsp_path).ok().filter(|f| read_direct_cdsp(f).is_some());
        let gem_file = discover_msm_gem(dri_root).and_then(|p| File::open(p).ok()).filter(|f| {
            let mut cloned = f.try_clone().ok();
            cloned.as_mut().and_then(read_direct_gem).is_some()
        });
        q.has_cdsp = cdsp_file.is_some();
        q.has_gem = gem_file.is_some();
        q.cdsp_file = cdsp_file;
        q.gem_file = gem_file;
        if q.has_cdsp && q.has_gem {
            q.mode = Mode::Direct;
            return q;
        }
        if q.has_cdsp || q.has_gem {
            q.mode = Mode::Direct;
        }
        // Probe `bedside-read` for whichever source(s) were not directly readable.
        q.use_helpers(helper_candidates, now_ns);
        q
    }

    fn use_helpers(&mut self, mut paths: Vec<PathBuf>, now_ns: u64) {
        self.want_helper = true;
        let mut seen = Vec::new();
        paths.retain(|p| {
            let new = !seen.contains(p);
            seen.push(p.clone());
            new
        });
        self.sigs = vec![None; paths.len()];
        self.paths = paths;
        self.next_check_ns = now_ns + RETRY_NS;
        if !self.spawn_helper(now_ns) && self.mode == Mode::None {
            self.problem = NO_HELPER;
        }
    }

    fn spawn_helper(&mut self, now_ns: u64) -> bool {
        use std::os::unix::fs::PermissionsExt;
        self.sigs = self.paths.iter().map(|p| sig(p)).collect();
        for i in 0..self.paths.len() {
            let p = self.paths[i].clone();
            let executable = std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            if executable && self.try_helper(&p, now_ns) {
                self.started_ns = now_ns;
                self.problem = "";
                return true;
            }
        }
        false
    }

    fn try_helper(&mut self, path: &Path, now_ns: u64) -> bool {
        let Some(mut h) = Helper::spawn(path) else { return false };
        let Some(resp) = h.request(b"q\n") else {
            h.stop();
            return false;
        };
        let Some((cdsp, gem)) = parse_v1(resp) else {
            h.stop();
            return false;
        };
        let need_cdsp = self.cdsp_file.is_none() && cdsp.is_some();
        let need_gem = self.gem_file.is_none() && gem.is_some();
        if !need_cdsp && !need_gem {
            h.stop();
            return false;
        }
        self.helper_cdsp = need_cdsp;
        self.helper_gem = need_gem;
        self.has_cdsp = self.cdsp_file.is_some() || need_cdsp;
        self.has_gem = self.gem_file.is_some() || need_gem;
        if need_cdsp {
            self.prev_cdsp = cdsp.map(|t| (t, now_ns));
        }
        if need_gem {
            self.gem_res_bytes = gem;
        }
        self.helper = Some(h);
        self.helper_path = Some(path.to_path_buf());
        self.mode = Mode::Helper;
        true
    }

    /// Re-check for a newly installed or `setcap`'d `bedside-read` at most once
    /// per minute, or restart a dead helper with exponential backoff.
    pub fn retry(&mut self, now_ns: u64) -> bool {
        if !self.want_helper || self.helper.is_some() || now_ns < self.next_check_ns {
            return false;
        }
        self.next_check_ns = now_ns + RETRY_NS;
        let restart_due = self.restart_at_ns.is_some_and(|t| now_ns >= t);
        let changed = self.paths.iter().zip(&self.sigs).any(|(p, s)| sig(p) != *s);
        if !restart_due && !changed {
            return false;
        }
        if self.spawn_helper(now_ns) {
            self.restart_at_ns = None;
            if let Some(p) = &self.helper_path {
                crate::elog!("Qualcomm debugfs: using {}", p.display());
            }
            return true;
        }
        if restart_due {
            self.plan_restart(now_ns);
            self.backoff_ns = (self.backoff_ns * 2).min(RESTART_MAX_NS);
        }
        false
    }

    fn helper_died(&mut self, now_ns: u64) {
        if let Some(h) = self.helper.take() {
            h.stop();
        }
        if self.helper_cdsp {
            self.prev_cdsp = None;
        }
        if self.helper_gem {
            self.gem_res_bytes = None;
        }
        self.helper_cdsp = false;
        self.helper_gem = false;
        self.has_cdsp = self.cdsp_file.is_some();
        self.has_gem = self.gem_file.is_some();
        self.mode = if self.has_cdsp || self.has_gem { Mode::Direct } else { Mode::None };
        self.problem = "bedside-read helper stopped answering";
        if now_ns.saturating_sub(self.started_ns) >= STABLE_NS {
            self.backoff_ns = RETRY_NS;
        }
        crate::elog!("Qualcomm debugfs: bedside-read stopped answering; restarting it within {} s", self.backoff_ns / 1_000_000_000);
        self.plan_restart(now_ns);
        self.backoff_ns = (self.backoff_ns * 2).min(RESTART_MAX_NS);
    }

    fn plan_restart(&mut self, now_ns: u64) {
        self.restart_at_ns = Some(now_ns + self.backoff_ns - RETRY_NS);
    }

    /// Sample CDSP sleep residency every tick (~0.04 ms) and global GEM resident
    /// memory on `medium_tick` (every 5 s, ~2 ms, held in between).
    pub fn sample(&mut self, now_ns: u64, medium_tick: bool) -> QcomReading {
        if self.mode == Mode::None {
            return QcomReading::default();
        }
        let mut cdsp_cur = self.cdsp_file.as_ref().and_then(read_direct_cdsp);
        if medium_tick && let Some(f) = &mut self.gem_file {
            self.gem_res_bytes = read_direct_gem(f);
        }
        if self.helper.is_some() {
            let cmd = match (self.helper_cdsp, self.helper_gem && medium_tick) {
                (true, true) => Some(&b"q\n"[..]),
                (true, false) => Some(&b"qn\n"[..]),
                (false, true) => Some(&b"qg\n"[..]),
                (false, false) => None,
            };
            if let Some(cmd) = cmd {
                let Some(resp) = self.helper.as_mut().and_then(|h| h.request(cmd)) else {
                    self.helper_died(now_ns);
                    // Preserve any direct reading captured above even if the helper died.
                    let npu_busy_pct = cdsp_cur.and_then(|cur| {
                        let pct = self.prev_cdsp.and_then(|(prev_t, prev_ns)| {
                            let dt_s = now_ns.saturating_sub(prev_ns) as f64 / 1e9;
                            cdsp_busy_pct(prev_t, cur, dt_s)
                        });
                        self.prev_cdsp = Some((cur, now_ns));
                        pct
                    });
                    return QcomReading { npu_busy_pct, gem_res_bytes: self.gem_res_bytes };
                };
                if let Some((c, g)) = parse_v1(resp) {
                    if self.helper_cdsp {
                        cdsp_cur = c;
                    }
                    if medium_tick && self.helper_gem {
                        self.gem_res_bytes = g;
                    }
                }
            }
        }
        let npu_busy_pct = if let Some(cur) = cdsp_cur {
            let pct = self.prev_cdsp.and_then(|(prev_t, prev_ns)| {
                let dt_s = now_ns.saturating_sub(prev_ns) as f64 / 1e9;
                cdsp_busy_pct(prev_t, cur, dt_s)
            });
            self.prev_cdsp = Some((cur, now_ns));
            pct
        } else {
            self.prev_cdsp = None;
            None
        };
        QcomReading { npu_busy_pct, gem_res_bytes: self.gem_res_bytes }
    }
}

impl Drop for QcomDebug {
    fn drop(&mut self) {
        if let Some(h) = self.helper.take() {
            h.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        let body = body.replacen('\n', "\n[ \"$1\" = probe ] && exit 0\n", 1);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match std::process::Command::new(&p).arg("probe").status() {
                Ok(st) if st.success() => break,
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && std::time::Instant::now() < until => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                other => panic!("fake helper {} does not run: {other:?}", p.display()),
            }
        }
        p
    }

    #[test]
    fn cdsp_busy_math_handles_idle_partial_busy_and_reset() {
        // Full 19.2M sleep ticks in 1.0s -> 0% busy
        assert_eq!(cdsp_busy_pct(1000, 1000 + 19_200_000, 1.0), Some(0.0));
        // Slight XO overshoot / post-suspend sleep -> clamped to 0%
        assert_eq!(cdsp_busy_pct(1000, 1000 + 19_300_000, 1.0), Some(0.0));
        // 60% sleeping (11.52M ticks in 1.0s) -> 40% active
        let p = cdsp_busy_pct(0, 11_520_000, 1.0).unwrap();
        assert!((p - 40.0).abs() < 0.01, "{p}");
        // 0 sleep ticks in 1.0s -> 100% busy
        assert_eq!(cdsp_busy_pct(5000, 5000, 1.0), Some(100.0));
        // Counter reset / wrap -> None
        assert_eq!(cdsp_busy_pct(5000, 4000, 1.0), None);
        assert_eq!(cdsp_busy_pct(5000, 5000, 0.0), None);
    }

    #[test]
    fn parse_v1_lines() {
        assert_eq!(parse_v1("v1 -"), Some((None, None)));
        assert_eq!(parse_v1("v1 cdsp:12345"), Some((Some(12345), None)));
        assert_eq!(parse_v1("v1 gem_res:622157824"), Some((None, Some(622_157_824))));
        assert_eq!(parse_v1("v1 cdsp:100 gem_res:200"), Some((Some(100), Some(200))));
        assert_eq!(parse_v1("bad"), None);
    }

    #[test]
    fn direct_mode_reads_cdsp_and_gem_fixtures() {
        let tmp = crate::store::TmpDir::new("qcom-direct");
        let cdsp = tmp.0.join("cdsp");
        let dri = tmp.0.join("dri");
        std::fs::create_dir_all(dri.join("1")).unwrap();
        std::fs::write(&cdsp, "Count: 1\nAccumulated Duration: 100000000\n").unwrap();
        std::fs::write(dri.join("1/name"), "msm dev=ae01000\n").unwrap();
        std::fs::write(dri.join("1/gem"), "Total: 10 objects, 100 bytes\nResident: 8 objects, 524288000 bytes\n").unwrap();

        let mut q = QcomDebug::new_at(&cdsp, &dri, Vec::new(), 1_000_000_000);
        assert_eq!(q.mode, Mode::Direct);
        assert!(q.has_cdsp && q.has_gem);
        let r1 = q.sample(1_000_000_000, true);
        assert_eq!(r1.npu_busy_pct, None); // baseline
        assert_eq!(r1.gem_res_bytes, Some(524_288_000));

        // 1s later: 9.6M sleep ticks -> 50% NPU active; gem held on non-medium tick
        std::fs::write(&cdsp, "Count: 2\nAccumulated Duration: 109600000\n").unwrap();
        std::fs::write(dri.join("1/gem"), "Resident: 9 objects, 600000000 bytes\n").unwrap();
        let r2 = q.sample(2_000_000_000, false);
        assert!((r2.npu_busy_pct.unwrap() - 50.0).abs() < 0.01, "{:?}", r2.npu_busy_pct);
        assert_eq!(r2.gem_res_bytes, Some(524_288_000));

        // Next medium tick refreshes gem
        let r3 = q.sample(3_000_000_000, true);
        assert_eq!(r3.gem_res_bytes, Some(600_000_000));
    }

    #[test]
    fn helper_protocol_and_clean_shutdown() {
        let tmp = crate::store::TmpDir::new("qcom-helper");
        let script = write_script(
            &tmp.0,
            "fake-read",
            "#!/bin/sh\nn=0\nwhile read -r cmd; do\n  n=$((n+1))\n  if [ \"$cmd\" = \"q\" ]; then\n    echo \"v1 cdsp:$((100000000 + n * 9600000)) gem_res:622157824\"\n  elif [ \"$cmd\" = \"qn\" ]; then\n    echo \"v1 cdsp:$((100000000 + n * 9600000))\"\n  else\n    echo \"v1 gem_res:700000000\"\n  fi\ndone\n",
        );
        let mut q = QcomDebug::new_at(&tmp.0.join("missing"), &tmp.0.join("nodri"), vec![script], 1_000_000_000);
        assert_eq!(q.mode, Mode::Helper);
        assert!(q.has_cdsp && q.has_gem);
        let pid = q.helper.as_ref().unwrap().child.id() as libc::pid_t;
        // Probe initialized baseline at t=1s (n=1 -> 109.6M); next sample at t=2s (n=2 -> 119.2M, delta 9.6M -> 50%)
        let r = q.sample(2_000_000_000, false);
        assert!((r.npu_busy_pct.unwrap() - 50.0).abs() < 0.01, "{:?}", r.npu_busy_pct);
        assert_eq!(r.gem_res_bytes, Some(622_157_824));
        drop(q);
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    }

    #[test]
    fn partial_direct_access_still_uses_helper_for_missing_source() {
        let tmp = crate::store::TmpDir::new("qcom-hybrid");
        let cdsp = tmp.0.join("cdsp");
        std::fs::write(&cdsp, "Count: 1\nAccumulated Duration: 100000000\n").unwrap();
        let script = write_script(&tmp.0, "fake-gem-helper", "#!/bin/sh\nwhile read -r cmd; do\n  echo \"v1 gem_res:512000000\"\ndone\n");
        // Direct CDSP readable, GEM missing directly -> helper supplies GEM while CDSP stays direct.
        let mut q = QcomDebug::new_at(&cdsp, &tmp.0.join("nodri"), vec![script], 1_000_000_000);
        assert_eq!(q.mode, Mode::Helper);
        assert!(q.has_cdsp && q.has_gem);
        assert!(q.cdsp_file.is_some() && !q.helper_cdsp && q.helper_gem);
        let r1 = q.sample(1_000_000_000, true);
        assert_eq!(r1.gem_res_bytes, Some(512_000_000));
        std::fs::write(&cdsp, "Count: 2\nAccumulated Duration: 109600000\n").unwrap();
        let r2 = q.sample(2_000_000_000, false);
        assert!((r2.npu_busy_pct.unwrap() - 50.0).abs() < 0.01, "{:?}", r2.npu_busy_pct);
        assert_eq!(r2.gem_res_bytes, Some(512_000_000));
    }
}
