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

    #[cfg(test)]
    pub(crate) fn pid(&self) -> u32 {
        self.child.as_ref().map_or(0, Child::id)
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
        for _ in 0..STOP_MS / 2 {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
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

    #[cfg(test)]
    pub(crate) fn paths_len(&self) -> usize {
        self.paths.len()
    }

    #[cfg(test)]
    pub(crate) fn sig_is_some(&self, idx: usize) -> bool {
        self.sigs.get(idx).is_some_and(Option::is_some)
    }

    #[cfg(test)]
    pub(crate) fn clear_sig(&mut self, idx: usize) {
        if let Some(s) = self.sigs.get_mut(idx) {
            *s = None;
        }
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

    #[test]
    fn helper_paths_includes_usr_local_and_usr_bin() {
        let paths = helper_paths("bedside-vcio");
        assert!(paths.contains(&PathBuf::from("/usr/local/bin/bedside-vcio")), "{paths:?}");
        assert!(paths.contains(&PathBuf::from("/usr/bin/bedside-vcio")), "{paths:?}");
    }
}
