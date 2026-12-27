//! Shared Unix privileged-helper subprocess client and retry/backoff state machine.
//!
//! Used by `rapl`, `qcom`, `rpi_power`, and `storage_health` to talk over a
//! line-based stdin/stdout pipe to read-only capability helpers (`bedside-read`,
//! `bedside-smart`, `bedside-vcio`).

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// How often to look for a missing helper.
pub const RETRY_NS: u64 = 60_000_000_000;
/// Longest wait before restarting a helper that keeps dying.
const RESTART_MAX_NS: u64 = 3_600_000_000_000;
/// A helper that ran this long before dying restarts after RETRY_NS again.
const STABLE_NS: u64 = 600_000_000_000;
/// How long to wait for a helper told to stop.
const STOP_MS: u64 = 50;

/// What `setcap`, a reinstall or a chmod changes about a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileSig {
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

pub fn file_sig(p: &Path) -> Option<FileSig> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    Some(FileSig { dev: m.dev(), ino: m.ino(), mode: m.mode(), size: m.size(), mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()) })
}

/// True when running `path` can gain privileges beyond our current unprivileged
/// process: we are already root (`euid == 0`), the file has setuid/setgid bits,
/// or (on Linux) it carries a `security.capability` extended attribute.
///
/// Used to skip doomed `bedside-read` spawns when direct root-only sysfs/debugfs
/// opens already failed. Not used for `bedside-smart` or `bedside-vcio`, which
/// can also succeed via `disk`/`video` supplementary group membership.
pub fn has_elevated_privs(path: &Path) -> bool {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return true;
    }
    use std::os::unix::fs::MetadataExt;
    if std::fs::metadata(path).is_ok_and(|m| m.mode() & 0o6000 != 0) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: cpath and attr name are valid NUL-terminated C strings;
        // a null buffer with size 0 queries the attribute length.
        let n = unsafe { libc::getxattr(cpath.as_ptr(), c"security.capability".as_ptr(), std::ptr::null_mut(), 0) };
        n > 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Candidate install paths for a helper binary (`bin` beside our exe, then
/// `/usr/local/bin/<bin>`, then `/usr/bin/<bin>`).
pub fn helper_paths(bin: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(exe) = std::fs::read_link("/proc/self/exe")
        && let Some(dir) = exe.parent()
    {
        paths.push(dir.join(bin));
    }
    paths.push(PathBuf::from("/usr/local/bin").join(bin));
    paths.push(PathBuf::from("/usr/bin").join(bin));
    paths
}

/// A line-oriented stdin/stdout subprocess helper with bounded poll timeouts
/// and non-blocking SIGTERM -> SIGKILL + reap-thread shutdown.
pub struct LineHelper {
    child: Option<Child>,
    to: Option<ChildStdin>,
    from: Option<ChildStdout>,
    pending: Vec<u8>,
    /// reusable buffer holding the most recent trimmed response line
    line: Vec<u8>,
    timeout_ms: u64,
    max_line: usize,
    reap_name: &'static str,
}

impl LineHelper {
    pub fn spawn(path: &Path, timeout_ms: u64, max_line: usize, reap_name: &'static str) -> Option<Self> {
        let mut child = Command::new(path).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let to = child.stdin.take()?;
        let from = child.stdout.take()?;
        Some(LineHelper {
            child: Some(child),
            to: Some(to),
            from: Some(from),
            pending: Vec::with_capacity(256),
            line: Vec::with_capacity(256),
            timeout_ms,
            max_line,
            reap_name,
        })
    }

    /// One line (trimmed), stored in `self.line` with zero per-call heap
    /// allocations, waiting at most `self.timeout_ms` for the read.
    pub fn read_line(&mut self) -> Option<&str> {
        let deadline = crate::sys::mono_ns() + self.timeout_ms * 1_000_000;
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
            if self.pending.len() >= self.max_line {
                return None;
            }
            let rem_ns = deadline.saturating_sub(crate::sys::mono_ns());
            if rem_ns == 0 {
                return None;
            }
            let timeout_ms = rem_ns.div_ceil(1_000_000).min(self.timeout_ms) as libc::c_int;
            let from = self.from.as_mut()?;
            let mut pfd = libc::pollfd { fd: from.as_raw_fd(), events: libc::POLLIN, revents: 0 };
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
            match from.read(&mut b) {
                Ok(0) => return None,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
                Ok(k) => self.pending.extend_from_slice(&b[..k]),
            }
        }
    }

    pub fn request(&mut self, cmd: &[u8]) -> Option<&str> {
        self.to.as_mut()?.write_all(cmd).ok()?;
        self.read_line()
    }

    /// End the helper: it exits when its stdin closes or on SIGTERM. One
    /// that does not within STOP_MS is killed and left to a thread to reap,
    /// so a stuck one (in a kernel call) does not hold up the daemon.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.to = None;
        self.from = None;
        let Some(mut child) = self.child.take() else {
            return;
        };
        // SAFETY: the pid is our own unreaped child.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = crate::sys::mono_ns().saturating_add(STOP_MS * 1_000_000);
        let mut wait_us = 50u64;
        loop {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            let rem_ns = deadline.saturating_sub(crate::sys::mono_ns());
            if rem_ns == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_nanos((wait_us * 1_000).min(rem_ns)));
            wait_us = (wait_us * 2).min(2_000);
        }
        let _ = child.kill();
        let _ = std::thread::Builder::new().name(self.reap_name.into()).spawn(move || child.wait());
    }
}

impl Drop for LineHelper {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Minute-gated helper discovery (stat-signature change detection) plus
/// doubling-backoff restart scheduling after helper failure.
pub struct HelperRetry {
    want: bool,
    paths: Vec<PathBuf>,
    sigs: Vec<Option<FileSig>>,
    next_check_ns: u64,
    restart_at_ns: Option<u64>,
    backoff_ns: u64,
    started_ns: u64,
    active_path: Option<PathBuf>,
}

impl HelperRetry {
    pub fn new() -> Self {
        HelperRetry {
            want: false,
            paths: Vec::new(),
            sigs: Vec::new(),
            next_check_ns: 0,
            restart_at_ns: None,
            backoff_ns: RETRY_NS,
            started_ns: 0,
            active_path: None,
        }
    }

    /// Record deduplicated candidate paths, schedule the next minute check,
    /// and immediately attempt to start the first executable helper accepted by
    /// `try_spawn`.
    pub fn init<T>(&mut self, mut paths: Vec<PathBuf>, now_ns: u64, try_spawn: impl FnMut(&Path) -> Option<T>) -> Option<T> {
        self.want = true;
        // the binary may itself live in /usr/local/bin
        let mut seen = Vec::new();
        paths.retain(|p| {
            let new = !seen.contains(p);
            seen.push(p.clone());
            new
        });
        self.sigs = vec![None; paths.len()];
        self.paths = paths;
        self.next_check_ns = now_ns + RETRY_NS;
        self.try_candidates(now_ns, try_spawn)
    }

    /// Start the first candidate that answers. Every candidate's signature
    /// is noted first, so a later one left unprobed does not look changed.
    fn try_candidates<T>(&mut self, now_ns: u64, mut try_spawn: impl FnMut(&Path) -> Option<T>) -> Option<T> {
        use std::os::unix::fs::PermissionsExt;
        self.sigs = self.paths.iter().map(|p| file_sig(p)).collect();
        for p in &self.paths {
            let executable = std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            if executable && let Some(v) = try_spawn(p) {
                self.started_ns = now_ns;
                self.active_path = Some(p.clone());
                return Some(v);
            }
        }
        None
    }

    /// While the helper is wanted and not currently `running`, look again at
    /// most once per RETRY_NS (`now_ns` must be the caller's minute-gate
    /// timestamp, so the two gates agree): spawn when a candidate file changed
    /// since the last failed try, or when a helper that died is due for a
    /// restart.
    pub fn retry<T>(&mut self, now_ns: u64, running: bool, label: &str, try_spawn: impl FnMut(&Path) -> Option<T>) -> Option<T> {
        if !self.want || running || now_ns < self.next_check_ns {
            return None;
        }
        self.next_check_ns = now_ns + RETRY_NS;
        let restart_due = self.restart_at_ns.is_some_and(|t| now_ns >= t);
        let changed = self.paths.iter().zip(&self.sigs).any(|(p, s)| file_sig(p) != *s);
        if !restart_due && !changed {
            return None;
        }
        if let Some(v) = self.try_candidates(now_ns, try_spawn) {
            self.restart_at_ns = None;
            if let Some(p) = &self.active_path {
                crate::elog!("{label}: using {}", p.display());
            }
            return Some(v);
        }
        if restart_due {
            self.plan_restart(now_ns);
            self.backoff_ns = (self.backoff_ns * 2).min(RESTART_MAX_NS);
        }
        None
    }

    /// Record helper failure and schedule a restart with doubling backoff.
    pub fn on_died(&mut self, now_ns: u64, label: &str, helper_name: &str) {
        if now_ns.saturating_sub(self.started_ns) >= STABLE_NS {
            self.backoff_ns = RETRY_NS;
        }
        crate::elog!("{label}: {helper_name} stopped answering; restarting it within {} s", self.backoff_ns / 1_000_000_000);
        self.plan_restart(now_ns);
        self.backoff_ns = (self.backoff_ns * 2).min(RESTART_MAX_NS);
    }

    /// Restart within the backoff: checks come once per RETRY_NS, so the
    /// first one at least (backoff - RETRY_NS) from now.
    fn plan_restart(&mut self, now_ns: u64) {
        self.restart_at_ns = Some(now_ns + self.backoff_ns - RETRY_NS);
    }
}

/// Write an executable fake helper script for tests. Another test thread that
/// forks while the file is open for writing leaves the child holding that
/// descriptor until it execs, and exec of the script then fails with ETXTBSY:
/// the spawn under test would silently find no helper. Wait until a probe run
/// (which the script answers before doing anything else) succeeds. Writing
/// elsewhere and renaming into place would not help: the child holds the inode,
/// not the name. Put the script at a second path with `hard_link`, never
/// `copy`, which writes a new inode.
#[cfg(test)]
pub(crate) fn write_test_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    let body = body.replacen('\n', "\n[ \"$1\" = probe ] && exit 0\n", 1);
    std::fs::write(&p, body).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match std::process::Command::new(&p).arg("probe").status() {
            Ok(st) if st.success() => break,
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && std::time::Instant::now() < until => std::thread::sleep(std::time::Duration::from_millis(5)),
            other => panic!("fake helper {} does not run: {other:?}", p.display()),
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const S: u64 = 1_000_000_000;

    #[test]
    fn helper_paths_includes_usr_local_and_usr_bin() {
        let paths = helper_paths("bedside-vcio");
        assert!(paths.contains(&PathBuf::from("/usr/local/bin/bedside-vcio")), "{paths:?}");
        assert!(paths.contains(&PathBuf::from("/usr/bin/bedside-vcio")), "{paths:?}");
    }

    /// `LineHelper` reaps cleanly on `Drop`, does not block on a child ignoring
    /// SIGTERM, and enforces its read timeout and `max_line` cap.
    #[test]
    fn line_helper_drop_reaps_ignores_stuck_sigterm_and_bounds_reads() {
        let tmp = crate::store::TmpDir::new("helper-line");

        // Clean request/response and Drop reaping.
        let echo = write_test_script(&tmp.0, "echo-helper", "#!/bin/sh\nwhile read -r line; do\n  echo \"ok $line\"\ndone\n");
        let mut h = LineHelper::spawn(&echo, 500, 256, "test-reap").unwrap();
        let pid = h.child.as_ref().unwrap().id() as libc::pid_t;
        assert_eq!(h.request(b"ping\n"), Some("ok ping"));
        drop(h);
        // SAFETY: signal 0 only probes whether the child PID still exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);

        // Regular unprivileged executable has no elevated privileges when non-root.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(!has_elevated_privs(&echo));
        }

        // Stuck child ignoring SIGTERM is killed without holding up the caller.
        let stuck = write_test_script(&tmp.0, "stuck-helper", "#!/bin/sh\ntrap '' TERM\necho ready\nwhile :; do sleep 1; done\n");
        let mut h = LineHelper::spawn(&stuck, 500, 256, "test-reap").unwrap();
        assert_eq!(h.read_line(), Some("ready"));
        let t0 = std::time::Instant::now();
        h.stop();
        assert!(t0.elapsed().as_millis() < 900, "{:?}", t0.elapsed());

        // Timeout returns None when helper stays silent.
        let silent = write_test_script(&tmp.0, "silent-helper", "#!/bin/sh\nsleep 5\n");
        let mut h = LineHelper::spawn(&silent, 50, 256, "test-reap").unwrap();
        assert_eq!(h.read_line(), None);
        h.stop();

        // Line exceeding max_line without newline returns None.
        let long = write_test_script(&tmp.0, "long-helper", "#!/bin/sh\nprintf '0123456789abcdef0123456789abcdef'\nsleep 5\n");
        let mut h = LineHelper::spawn(&long, 500, 16, "test-reap").unwrap();
        assert_eq!(h.read_line(), None);
        h.stop();
    }

    /// A missing or failing candidate is re-tried at most once per minute and
    /// only when a candidate's stat signature changes (including ctime-only
    /// changes like `setcap` or a newly appearing candidate path).
    #[test]
    fn helper_retry_picks_up_ctime_and_new_path_changes() {
        let tmp = crate::store::TmpDir::new("helper-retry");
        let present = tmp.0.join("helper-a");
        let missing = tmp.0.join("helper-b");
        std::fs::write(&present, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&present, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut ready = false;
        let mut spawns = 0usize;
        let mut r = HelperRetry::new();
        let got = r.init(vec![missing.clone(), present.clone(), present.clone()], 0, |_| {
            spawns += 1;
            ready.then_some(spawns)
        });
        assert_eq!(got, None);
        assert_eq!(r.paths.len(), 2, "duplicate candidate paths must be deduplicated");
        assert_eq!(spawns, 1);

        // Nothing changed: no spawn at any timestamp.
        for t in [1, 30, 59, 60, 61, 120, 180] {
            assert_eq!(
                r.retry(t * S, false, "test", |_| {
                    spawns += 1;
                    Some(spawns)
                }),
                None
            );
        }
        assert_eq!(spawns, 1);

        // "setcap": only ctime changes, content and mode stay the same.
        std::thread::sleep(std::time::Duration::from_millis(20));
        ready = true;
        std::fs::set_permissions(&present, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            r.retry(200 * S, false, "test", |_| {
                spawns += 1;
                ready.then_some(spawns)
            }),
            None,
            "checked at 180 s, next look at 240 s"
        );
        assert_eq!(spawns, 1);
        assert_eq!(
            r.retry(240 * S, false, "test", |_| {
                spawns += 1;
                ready.then_some(spawns)
            }),
            Some(2)
        );
        assert_eq!(spawns, 2);
        // While running, retry does nothing.
        assert_eq!(
            r.retry(400 * S, true, "test", |_| {
                spawns += 1;
                Some(spawns)
            }),
            None
        );
        assert_eq!(spawns, 2);

        // A helper appearing later at a previously missing candidate path is picked up.
        let mut r2 = HelperRetry::new();
        assert_eq!(r2.init(vec![missing.clone()], 0, |_| Some(1usize)), None);
        assert_eq!(r2.retry(60 * S, false, "test", |_| Some(1usize)), None);
        std::fs::hard_link(&present, &missing).unwrap();
        assert_eq!(r2.retry(120 * S, false, "test", |_| Some(1usize)), Some(1));
    }

    /// A helper that dies restarts with doubling backoff (1m -> 2m -> 4m),
    /// doubles further if a restart fails, and resets to `RETRY_NS` after
    /// running for `STABLE_NS`.
    #[test]
    fn helper_retry_restarts_with_doubling_backoff_and_stable_reset() {
        let tmp = crate::store::TmpDir::new("helper-backoff");
        let bin = tmp.0.join("bin");
        let other = tmp.0.join("other");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::write(&other, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut spawns = 0usize;
        let mut r = HelperRetry::new();
        assert_eq!(
            r.init(vec![bin.clone(), bin, other], 0, |_| {
                spawns += 1;
                Some(spawns)
            }),
            Some(1)
        );
        assert_eq!(r.paths.len(), 2);

        // Dies at 2 s -> due at 2 + 60 - 60 = 2 s, next minute check is 60 s.
        r.on_died(2 * S, "test", "helper");
        assert_eq!(r.retry(59 * S, false, "test", |_| Some(0usize)), None);
        assert_eq!(
            r.retry(60 * S, false, "test", |_| {
                spawns += 1;
                Some(spawns)
            }),
            Some(2)
        );

        // Dies again quickly at 62 s -> 2 min backoff (due at 122 s -> next check at 180 s).
        r.on_died(62 * S, "test", "helper");
        assert_eq!(r.retry(120 * S, false, "test", |_| Some(0usize)), None);
        assert_eq!(r.retry(180 * S - 1, false, "test", |_| Some(0usize)), None);
        assert_eq!(
            r.retry(180 * S, false, "test", |_| {
                spawns += 1;
                Some(spawns)
            }),
            Some(3)
        );

        // Dies again at 182 s -> 4 min backoff (due at 182 + 240 - 60 = 362 s -> check at 420 s).
        r.on_died(182 * S, "test", "helper");
        for t in [240, 300, 360] {
            assert_eq!(r.retry(t * S, false, "test", |_| Some(0usize)), None, "t={t}");
        }
        assert_eq!(
            r.retry(420 * S, false, "test", |_| {
                spawns += 1;
                Some(spawns)
            }),
            Some(4)
        );
        assert_eq!(spawns, 4);

        // After surviving >= STABLE_NS, dying resets backoff back to RETRY_NS (60 s).
        let stable_die = 420 * S + STABLE_NS;
        r.on_died(stable_die, "test", "helper");
        assert_eq!(r.backoff_ns, RETRY_NS * 2);
        assert_eq!(
            r.retry(stable_die + RETRY_NS, false, "test", |_| {
                spawns += 1;
                Some(spawns)
            }),
            Some(5)
        );
    }

    /// The collector's minute gate and retry's own share one timestamp, so a
    /// rescan that comes >= 60 s after the previous one always checks the
    /// candidate signatures regardless of timing jitter.
    #[test]
    fn helper_retry_checks_at_every_minute_rescan() {
        let tmp = crate::store::TmpDir::new("helper-gate");
        let file = tmp.0.join("fake-helper");
        std::fs::write(&file, "").unwrap();
        let mut r = HelperRetry::new();
        let t0 = 5 * S + 37_000_000;
        assert_eq!(r.init(vec![file], t0, |_| Some(())), None);
        assert!(r.sigs[0].is_some());
        let mut last = t0;
        for (k, late_ns) in [100_000_000u64, 10_000_000, 0, 1, 250_000_000, 0].into_iter().enumerate() {
            r.sigs[0] = None;
            assert_eq!(r.retry(last + RETRY_NS - 1, false, "test", |_| Some(())), None);
            assert!(r.sigs[0].is_none(), "rescan {k}: checked before the minute was up");
            let now = last + RETRY_NS + late_ns;
            assert_eq!(r.retry(now, false, "test", |_| Some(())), None);
            assert!(r.sigs[0].is_some(), "rescan {k} at +{late_ns} ns did not check");
            last = now;
        }
    }
}
