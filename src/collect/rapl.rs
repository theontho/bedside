//! RAPL energy counters (CPU package and cores): read directly from powercap
//! when readable, else through the `bedside-rapl` helper (docs/PROTOCOL.md,
//! "RAPL helper"), which is installed separately with cap_dac_read_search.
//!
//! While the helper is missing or lacks its capability, `retry` looks again
//! about once a minute: one stat of each candidate file, and a new spawn only
//! when a file changed (installed, replaced, or `setcap` changed its ctime).
//! A helper that dies is restarted with a doubling backoff.
use super::parse::{fields, parse_u64};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    None,
    Direct,
    Helper,
}

struct Helper {
    child: Child,
    to: ChildStdin,
    from: ChildStdout,
    pending: Vec<u8>,
}

pub struct Rapl {
    pub mode: Mode,
    pub problem: &'static str,
    files: [Option<File>; 2],
    max: [u64; 2],
    helper: Option<Helper>,
    helper_path: Option<PathBuf>,
    prev: [Option<u64>; 2],
    prev_ns: u64,
    /// keep looking for the helper (powercap is there but root-only)
    want_helper: bool,
    /// helper candidates, and each file's signature at the last failed try
    paths: Vec<PathBuf>,
    sigs: Vec<Option<Sig>>,
    next_check_ns: u64,
    /// after the helper died: when to restart it, and the next backoff
    restart_at_ns: Option<u64>,
    backoff_ns: u64,
    started_ns: u64,
}

/// What `setcap`, a reinstall or a chmod changes about a file.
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

/// How often to look for a missing helper.
const RETRY_NS: u64 = 60_000_000_000;
/// Longest wait before restarting a helper that keeps dying.
const RESTART_MAX_NS: u64 = 3_600_000_000_000;
/// A helper that ran this long before dying restarts after RETRY_NS again.
const STABLE_NS: u64 = 600_000_000_000;
const NO_HELPER: &str = "RAPL is root-only; install bedside-rapl with cap_dac_read_search (see INSTALL.md)";

fn helper_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::fs::read_link("/proc/self/exe")
        && let Some(dir) = exe.parent()
    {
        paths.push(dir.join("bedside-rapl"));
    }
    paths.push(PathBuf::from("/usr/local/bin/bedside-rapl"));
    paths
}

const ZONE_E: [&str; 2] = ["/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj"];
const ZONE_M: [&str; 2] = ["/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"];

fn read_counter(f: &File) -> Option<u64> {
    let mut b = [0u8; 32];
    let n = f.read_at(&mut b, 0).ok()?;
    parse_u64(std::str::from_utf8(&b[..n]).ok()?.trim_matches([' ', '\n']))
}

impl Helper {
    fn spawn(path: &Path) -> Option<Helper> {
        let mut child = Command::new(path).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let to = child.stdin.take()?;
        let from = child.stdout.take()?;
        Some(Helper { child, to, from, pending: Vec::new() })
    }

    /// One line (trimmed), waiting at most 500 ms for each read.
    fn read_line(&mut self) -> Option<String> {
        let deadline = crate::sys::mono_ns() + 500_000_000;
        loop {
            if let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=nl).collect();
                let s = String::from_utf8_lossy(&line[..nl]);
                return Some(s.trim_matches([' ', '\r']).to_string());
            }
            if self.pending.len() >= 128 {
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
            let mut b = [0u8; 128];
            match self.from.read(&mut b) {
                Ok(0) => return None,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
                Ok(k) => self.pending.extend_from_slice(&b[..k]),
            }
        }
    }

    fn request(&mut self) -> Option<String> {
        self.to.write_all(b"z\n").ok()?;
        self.read_line()
    }

    fn stop(mut self) {
        drop(self.to);
        drop(self.from);
        // SAFETY: the pid is our own unreaped child.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.child.wait();
    }
}

impl Rapl {
    /// Not probed yet (mode None, no problem note).
    pub fn new_inactive() -> Rapl {
        Rapl {
            mode: Mode::None,
            problem: "",
            files: [None, None],
            max: [0, 0],
            helper: None,
            helper_path: None,
            prev: [None, None],
            prev_ns: 0,
            want_helper: false,
            paths: Vec::new(),
            sigs: Vec::new(),
            next_check_ns: 0,
            restart_at_ns: None,
            backoff_ns: RETRY_NS,
            started_ns: 0,
        }
    }

    /// Probe powercap, then the helper.
    pub fn new(now_ns: u64) -> Rapl {
        let mut r = Rapl::new_inactive();
        if !Path::new(ZONE_E[0]).exists() {
            r.problem = "no RAPL powercap zone";
            return r;
        }
        for (m, path) in r.max.iter_mut().zip(ZONE_M) {
            if let Some(s) = crate::sys::read_small(path) {
                *m = parse_u64(&s).unwrap_or(0);
            }
        }
        if let Ok(f) = File::open(ZONE_E[0]) {
            let mut tmp = [0u8; 32];
            if f.read_at(&mut tmp, 0).is_ok() {
                r.files = [Some(f), File::open(ZONE_E[1]).ok()];
                r.mode = Mode::Direct;
                return r;
            }
        }
        r.use_helpers(helper_paths(), now_ns);
        r
    }

    /// Read through the helper found among `paths`, now or by `retry` later.
    fn use_helpers(&mut self, mut paths: Vec<PathBuf>, now_ns: u64) {
        self.want_helper = true;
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
        if !self.spawn_helper(now_ns) {
            self.problem = NO_HELPER;
        }
    }

    /// Start the first candidate that answers. Every candidate's signature
    /// is noted first, so a later one left unprobed does not look changed.
    fn spawn_helper(&mut self, now_ns: u64) -> bool {
        use std::os::unix::fs::PermissionsExt;
        self.sigs = self.paths.iter().map(|p| sig(p)).collect();
        for i in 0..self.paths.len() {
            let p = self.paths[i].clone();
            let executable = std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            if executable && self.try_helper(&p) {
                self.started_ns = now_ns;
                self.problem = "";
                return true;
            }
        }
        false
    }

    /// While the helper is wanted but not running, look again at most once
    /// per RETRY_NS (`now_ns` must be the caller's minute-gate timestamp, so
    /// the two gates agree): spawn when a candidate file changed since the last
    /// failed try, or when a helper that died is due for a restart. True
    /// when CPU power has just become available.
    pub fn retry(&mut self, now_ns: u64) -> bool {
        if !self.want_helper || self.mode != Mode::None || now_ns < self.next_check_ns {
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
                crate::elog!("CPU power: using {}", p.display());
            }
            return true;
        }
        if restart_due {
            self.plan_restart(now_ns);
            self.backoff_ns = (self.backoff_ns * 2).min(RESTART_MAX_NS);
        }
        false
    }

    /// The helper stopped answering: stop it and plan a restart.
    fn helper_died(&mut self, now_ns: u64) {
        if let Some(h) = self.helper.take() {
            h.stop();
        }
        self.mode = Mode::None;
        self.problem = "bedside-rapl helper stopped answering";
        if now_ns.saturating_sub(self.started_ns) >= STABLE_NS {
            self.backoff_ns = RETRY_NS;
        }
        crate::elog!("CPU power: bedside-rapl stopped answering; restarting it within {} s", self.backoff_ns / 1_000_000_000);
        self.plan_restart(now_ns);
        self.backoff_ns = (self.backoff_ns * 2).min(RESTART_MAX_NS);
    }

    /// Restart within the backoff: checks come once per RETRY_NS, so the
    /// first one at least (backoff - RETRY_NS) from now.
    fn plan_restart(&mut self, now_ns: u64) {
        self.restart_at_ns = Some(now_ns + self.backoff_ns - RETRY_NS);
    }

    fn try_helper(&mut self, path: &Path) -> bool {
        let Some(mut h) = Helper::spawn(path) else { return false };
        // it answers with four fields, the package counter readable
        let ok = h.request().is_some_and(|r| fields(&r).count() == 4 && fields(&r).next().and_then(parse_u64).is_some());
        if !ok {
            h.stop();
            return false;
        }
        self.helper = Some(h);
        self.helper_path = Some(path.to_path_buf());
        self.mode = Mode::Helper;
        true
    }

    /// Current (pkg, core) energy counters in microjoules.
    fn read(&mut self, now_ns: u64) -> [Option<u64>; 2] {
        let mut out = [None, None];
        match self.mode {
            Mode::None => {}
            Mode::Direct => {
                for (o, f) in out.iter_mut().zip(&self.files) {
                    *o = f.as_ref().and_then(read_counter);
                }
            }
            Mode::Helper => {
                let Some(resp) = self.helper.as_mut().and_then(Helper::request) else {
                    self.helper_died(now_ns);
                    return out;
                };
                let mut f = fields(&resp);
                let mut next = || f.next().and_then(parse_u64);
                out = [next(), next()];
                for m in &mut self.max {
                    let v = next();
                    if *m == 0 {
                        *m = v.unwrap_or(0);
                    }
                }
            }
        }
        out
    }

    /// Watts for (pkg, core) since the previous call.
    pub fn watts(&mut self, now_ns: u64) -> [Option<f64>; 2] {
        let e = self.read(now_ns);
        let mut out = [None, None];
        let dt = now_ns.wrapping_sub(self.prev_ns) as f64 / 1e9;
        for i in 0..2 {
            if let (Some(cur), Some(p)) = (e[i], self.prev[i])
                && dt > 0.05
            {
                let d = super::parse::wrap_delta(cur, p, self.max[i]);
                out[i] = Some(d as f64 / 1e6 / dt);
            }
            self.prev[i] = e[i];
        }
        self.prev_ns = now_ns;
        out
    }
}

impl Drop for Rapl {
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

    /// Write an executable fake helper. Another test thread that forks while
    /// the file is open for writing leaves the child holding that descriptor
    /// until it execs, and exec of the script then fails with ETXTBSY: the
    /// spawn under test would silently find no helper. Wait until a probe
    /// run (which the script answers before doing anything else) succeeds.
    /// Writing elsewhere and renaming into place would not help: the child
    /// holds the inode, not the name. Put the script at a second path with
    /// `hard_link`, never `copy`, which writes a new inode.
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
    fn helper_protocol_and_clean_shutdown() {
        let dir = std::env::temp_dir().join(format!("bedside-rapl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = write_script(&dir, "fake-rapl", "#!/bin/sh\nwhile read -r line; do\n  echo \"2000000 500000 10000000 10000000\"\ndone\n");

        let mut r = Rapl::new_inactive();
        assert!(r.try_helper(&script));
        assert_eq!(r.mode, Mode::Helper);
        let pid = r.helper.as_ref().unwrap().child.id() as libc::pid_t;
        let _ = r.watts(1_000_000_000);
        let w = r.watts(2_000_000_000);
        assert_eq!(w[0], Some(0.0));
        drop(r);
        // Helper must be reaped and gone after Drop.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How many times the fake helper has started. The helper counts itself
    /// from its own process, which may not have run yet when the spawn
    /// returns, so wait (up to 5 s) for at least `want` before reading: a
    /// count above `want` still shows at once.
    fn spawns_at_least(dir: &Path, want: usize) -> usize {
        let read = || std::fs::read_to_string(dir.join("count")).map_or(0, |s| s.lines().count());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut n = read();
        while n < want && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(5));
            n = read();
        }
        n
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bedside-rapl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const S: u64 = 1_000_000_000;

    /// A helper without its capability answers "-"; once it gets it (here a
    /// flag file plus a chmod, which like setcap changes only the ctime) the
    /// next retry picks it up, and retries spawn at most once a minute.
    #[test]
    fn missing_helper_is_picked_up_without_restart() {
        let dir = scratch("retry");
        let d = dir.display();
        let script = write_script(
            &dir,
            "fake-rapl",
            &format!(
                "#!/bin/sh\necho x >> {d}/count\nwhile read -r line; do\n  if [ -f {d}/cap ]; then echo \"2000000 500000 10000000 10000000\"; else echo \"- - - -\"; fi\ndone\n"
            ),
        );
        let missing = dir.join("absent-rapl");

        let mut r = Rapl::new_inactive();
        r.use_helpers(vec![missing.clone(), script.clone()], 0);
        assert_eq!(r.mode, Mode::None);
        assert_eq!(r.problem, NO_HELPER);
        assert_eq!(spawns_at_least(&dir, 1), 1);

        // nothing changed: no spawn, whenever asked
        for t in [1, 30, 59, 60, 61, 120, 180] {
            assert!(!r.retry(t * S));
        }
        assert_eq!(spawns_at_least(&dir, 1), 1);

        // "setcap": the file's ctime changes, content does not
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join("cap"), "").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!r.retry(200 * S), "checked at 180 s, next look at 240 s");
        assert_eq!(spawns_at_least(&dir, 1), 1);
        assert!(r.retry(240 * S));
        assert_eq!(spawns_at_least(&dir, 2), 2);
        assert_eq!(r.mode, Mode::Helper);
        assert_eq!(r.problem, "");
        let _ = r.watts(241 * S);
        assert_eq!(r.watts(242 * S)[0], Some(0.0));
        // working: retry does nothing at all
        assert!(!r.retry(400 * S));
        assert_eq!(spawns_at_least(&dir, 2), 2);

        // a helper appearing at another candidate path is noticed too
        let mut r2 = Rapl::new_inactive();
        std::fs::remove_file(dir.join("cap")).unwrap();
        r2.use_helpers(vec![missing.clone()], 0);
        assert!(!r2.retry(60 * S));
        // A hard link, not a copy: a copy is a new file open for writing,
        // and a test thread forking meanwhile would leave a child holding
        // that descriptor, so exec of `missing` could fail with ETXTBSY
        // (#157). The link is the inode write_script already ran, which no
        // one holds open for writing any more.
        std::fs::hard_link(&script, &missing).unwrap();
        std::fs::write(dir.join("cap"), "").unwrap();
        assert!(r2.retry(120 * S));
        assert_eq!(r2.mode, Mode::Helper);

        drop((r, r2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A helper that dies is restarted at the next check (within 1 min), then
    /// within 2 min, 4 min, ... while it keeps dying soon after starting.
    #[test]
    fn dead_helper_restarts_with_backoff() {
        let dir = scratch("backoff");
        let d = dir.display();
        // answers the probe and one read, then exits
        let script = write_script(
            &dir,
            "fake-rapl",
            &format!(
                "#!/bin/sh\necho x >> {d}/count\nread -r line; echo \"2000000 500000 10000000 10000000\"\nread -r line; echo \"2000000 500000 10000000 10000000\"\n"
            ),
        );
        // a second candidate that is never probed, and a duplicate path (the
        // binary itself in /usr/local/bin): neither may look "changed"
        let other = write_script(&dir, "other-rapl", "#!/bin/sh\nexit 1\n");
        let mut r = Rapl::new_inactive();
        r.use_helpers(vec![script.clone(), script, other], 0);
        assert_eq!(r.paths.len(), 2);
        assert_eq!(r.mode, Mode::Helper);
        let _ = r.watts(S);
        let _ = r.watts(2 * S); // dies here
        assert_eq!(r.mode, Mode::None);
        assert_eq!(r.problem, "bedside-rapl helper stopped answering");
        assert!(!r.retry(59 * S), "next check at 60 s");
        assert_eq!(spawns_at_least(&dir, 1), 1);
        assert!(r.retry(60 * S));
        assert_eq!(spawns_at_least(&dir, 2), 2);
        let _ = r.watts(61 * S);
        let _ = r.watts(62 * S); // dies again soon after starting: restart due at 122 s
        assert_eq!(r.mode, Mode::None);
        assert!(!r.retry(120 * S));
        assert_eq!(spawns_at_least(&dir, 2), 2);
        assert!(!r.retry(180 * S - 1), "next check at 180 s");
        assert!(r.retry(180 * S));
        assert_eq!(spawns_at_least(&dir, 3), 3);
        let _ = r.watts(181 * S);
        let _ = r.watts(182 * S); // and again: due at 182 + 240 - 60 = 362 s
        assert!(!r.retry(240 * S));
        assert!(!r.retry(300 * S));
        assert!(!r.retry(360 * S));
        assert_eq!(spawns_at_least(&dir, 3), 3);
        assert!(r.retry(420 * S));
        assert_eq!(spawns_at_least(&dir, 4), 4);

        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The collector's minute gate and retry's own share one timestamp, so a
    /// rescan that comes exactly 60 s (or a little more) after the previous
    /// one is always a check, however its timing jitters.
    #[test]
    fn retry_checks_at_every_minute_rescan() {
        let dir = scratch("gate");
        let d = dir.display();
        let script = write_script(&dir, "fake-rapl", &format!("#!/bin/sh\necho x >> {d}/count\nwhile read -r line; do echo \"- - - -\"; done\n"));
        let mut r = Rapl::new_inactive();
        let t0 = 5 * S + 37_000_000;
        r.use_helpers(vec![script.clone()], t0);
        assert_eq!(spawns_at_least(&dir, 1), 1);
        // as Linux::sample does: rescan when now - last >= 60 s, with that now
        let mut last = t0;
        for (k, late_ns) in [100_000_000u64, 10_000_000, 0, 1, 250_000_000, 0].into_iter().enumerate() {
            let now = last + RETRY_NS + late_ns;
            // the file changes before every rescan (chmod: new ctime)
            std::thread::sleep(std::time::Duration::from_millis(15));
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(!r.retry(now));
            assert_eq!(spawns_at_least(&dir, k + 2), k + 2, "rescan {k} at +{late_ns} ns did not check");
            last = now;
        }
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
