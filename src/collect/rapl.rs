//! RAPL energy counters (multi-socket packages, core/DRAM children, psys,
//! and AMD `amd_energy`/`zenergy` hwmon fallback): read directly when
//! permitted, else through the Tier-1 `bedside-read` helper (docs/PROTOCOL.md,
//! "bedside-read helper protocol"), installed with cap_dac_read_search.
//!
//! While the helper is missing or lacks its capability, `retry` looks again
//! about once a minute: one stat of each candidate file, and a new spawn only
//! when a file changed (installed, replaced, or `setcap` changed its ctime).
//! A helper that dies is restarted with a doubling backoff.
use super::parse::{
    RaplDomain, RaplDomains, RaplWatts, RaplZonePath, classify_powercap_domain, discover_amd_energy_zones, discover_powercap_zones, fields,
    parse_rapl_helper_v2_into, parse_u64, parse_u64_trimmed, rapl_watts_from_deltas,
};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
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
    /// reusable buffer holding the most recent trimmed response line
    line: Vec<u8>,
}

pub struct Rapl {
    pub mode: Mode,
    pub problem: &'static str,
    domains: Vec<RaplDomain>,
    files: Vec<File>,
    max: Vec<u64>,
    helper: Option<Helper>,
    helper_v2: bool,
    helper_path: Option<PathBuf>,
    prev: Vec<Option<u64>>,
    /// reusable scratch buffer swapped with `prev` each tick (zero per-tick allocs)
    cur: Vec<Option<u64>>,
    /// reusable parse buffer for v2 helper replies
    v2_scratch: Vec<(RaplDomain, Option<u64>, u64)>,
    prev_ns: u64,
    /// keep looking for the helper (powercap/amd_energy is there but root-only)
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
const NO_HELPER: &str = "RAPL is root-only; install bedside-read with cap_dac_read_search (see INSTALL.md)";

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

fn legacy_child_domain() -> Option<RaplDomain> {
    let name = crate::sys::read_small("/sys/class/powercap/intel-rapl:0:0/name")?;
    classify_powercap_domain(true, &name)
}

fn read_counter(f: &File) -> Option<u64> {
    let mut b = [0u8; 32];
    parse_u64_trimmed(crate::sys::pread_one(f, &mut b)?)
}

/// How long to wait for a helper told to stop.
const STOP_MS: u64 = 50;

impl Helper {
    fn spawn(path: &Path) -> Option<Helper> {
        let mut child = Command::new(path).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let to = child.stdin.take()?;
        let from = child.stdout.take()?;
        Some(Helper { child, to, from, pending: Vec::with_capacity(256), line: Vec::with_capacity(256) })
    }

    /// One line (trimmed), stored in `self.line` with zero per-call heap
    /// allocations, waiting at most 500 ms for each read.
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

    /// End the helper: it exits when its stdin closes or on SIGTERM. One
    /// that does not within STOP_MS is killed and left to a thread to reap,
    /// so a stuck one (in a kernel call) does not hold up the daemon.
    fn stop(mut self) {
        drop(self.to);
        drop(self.from);
        // SAFETY: the pid is our own unreaped child.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        for _ in 0..STOP_MS / 2 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let _ = self.child.kill();
        let _ = std::thread::Builder::new().name("rapl-reap".into()).spawn(move || self.child.wait());
    }
}

impl Rapl {
    /// Not probed yet (mode None, no problem note).
    pub fn new_inactive() -> Rapl {
        Rapl {
            mode: Mode::None,
            problem: "",
            domains: Vec::new(),
            files: Vec::new(),
            max: Vec::new(),
            helper: None,
            helper_v2: false,
            helper_path: None,
            prev: Vec::new(),
            cur: Vec::new(),
            v2_scratch: Vec::new(),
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

    /// Which power domains were discovered and are active.
    pub fn domains(&self) -> RaplDomains {
        RaplDomains::from_slice(&self.domains)
    }

    fn try_open_direct(&mut self, zones: &[RaplZonePath]) -> bool {
        let mut domains = Vec::new();
        let mut files = Vec::new();
        let mut max = Vec::new();
        // Require every discovered counter to be directly readable; if any
        // socket/channel is unreadable (e.g. root-only permissions), return
        // false so `new_at` falls back to `bedside-read` instead of emitting a
        // partial sum for an incomplete domain.
        for z in zones {
            let Ok(f) = File::open(&z.energy_path) else {
                return false;
            };
            if read_counter(&f).is_none() {
                return false;
            }
            domains.push(z.domain);
            files.push(f);
            max.push(z.max_uj);
        }
        if domains.is_empty() {
            return false;
        }
        self.prev = vec![None; domains.len()];
        self.cur = vec![None; domains.len()];
        self.domains = domains;
        self.files = files;
        self.max = max;
        self.mode = Mode::Direct;
        true
    }

    /// Probe powercap, `amd_energy`/`zenergy` hwmon, then the helper.
    pub fn new(now_ns: u64) -> Rapl {
        Self::new_at(Path::new("/sys/class/powercap"), Path::new("/sys/class/hwmon"), helper_paths(), now_ns)
    }

    pub(crate) fn new_at(powercap_root: &Path, hwmon_root: &Path, helper_candidates: Vec<PathBuf>, now_ns: u64) -> Rapl {
        let mut r = Rapl::new_inactive();
        let pc = discover_powercap_zones(powercap_root);
        if r.try_open_direct(&pc) {
            return r;
        }
        let amd = discover_amd_energy_zones(hwmon_root);
        if r.try_open_direct(&amd) {
            return r;
        }
        if pc.is_empty() && amd.is_empty() {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            {
                r.problem = "no RAPL powercap zone";
            }
            return r;
        }
        r.use_helpers(helper_candidates, now_ns);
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
        self.prev.fill(None);
        self.mode = Mode::None;
        self.problem = "bedside-read helper stopped answering";
        if now_ns.saturating_sub(self.started_ns) >= STABLE_NS {
            self.backoff_ns = RETRY_NS;
        }
        crate::elog!("CPU power: bedside-read stopped answering; restarting it within {} s", self.backoff_ns / 1_000_000_000);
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
        let Some(resp) = h.request(b"m\n") else {
            h.stop();
            return false;
        };
        if parse_rapl_helper_v2_into(resp, &mut self.v2_scratch) {
            if !self.v2_scratch.iter().any(|(_, v, _)| v.is_some()) {
                h.stop();
                return false;
            }
            self.domains = self.v2_scratch.iter().map(|(d, _, _)| *d).collect();
            self.max = self.v2_scratch.iter().map(|(_, _, m)| *m).collect();
            self.prev = vec![None; self.v2_scratch.len()];
            self.cur = vec![None; self.v2_scratch.len()];
            self.helper_v2 = true;
        } else {
            // Backward compatibility with legacy 4-field bedside-rapl helpers.
            let legacy = {
                let mut f = fields(resp);
                let cols = [f.next(), f.next(), f.next(), f.next()];
                if f.next().is_some() || cols[3].is_none() || cols[0].and_then(parse_u64).is_none() {
                    None
                } else {
                    Some((cols[1].and_then(parse_u64).is_some(), cols[2].and_then(parse_u64).unwrap_or(0), cols[3].and_then(parse_u64).unwrap_or(0)))
                }
            };
            let Some((has_child, m0, m1)) = legacy else {
                h.stop();
                return false;
            };
            self.domains = vec![RaplDomain::Pkg];
            self.max = vec![m0];
            if has_child && let Some(child) = legacy_child_domain() {
                self.domains.push(child);
                self.max.push(m1);
            }
            self.prev = vec![None; self.domains.len()];
            self.cur = vec![None; self.domains.len()];
            self.helper_v2 = false;
        }
        self.helper = Some(h);
        self.helper_path = Some(path.to_path_buf());
        self.mode = Mode::Helper;
        true
    }

    /// Populate `self.cur` with current energy counters in microjoules, one per
    /// slot in `self.domains`, reusing pre-allocated buffers.
    fn read_into(&mut self, now_ns: u64) {
        let n = self.domains.len();
        self.cur.resize(n, None);
        self.cur.fill(None);
        match self.mode {
            Mode::None => {}
            Mode::Direct => {
                for (dst, f) in self.cur.iter_mut().zip(&self.files) {
                    *dst = read_counter(f);
                }
            }
            Mode::Helper => {
                let cmd = if self.helper_v2 { &b"m\n"[..] } else { &b"z\n"[..] };
                let Some(resp) = self.helper.as_mut().and_then(|h| h.request(cmd)) else {
                    self.helper_died(now_ns);
                    return;
                };
                if self.helper_v2 {
                    if !parse_rapl_helper_v2_into(resp, &mut self.v2_scratch) {
                        return;
                    }
                    if self.v2_scratch.len() != n || self.v2_scratch.iter().zip(&self.domains).any(|((d, _, _), want)| d != want) {
                        return;
                    }
                    for ((dst, m), &(_, v, rm)) in self.cur.iter_mut().zip(&mut self.max).zip(&self.v2_scratch) {
                        if *m == 0 {
                            *m = rm;
                        }
                        *dst = v;
                    }
                } else {
                    let mut f = fields(resp);
                    let mut next = || f.next().and_then(parse_u64);
                    let (v0, v1, m0, m1) = (next(), next(), next(), next());
                    if let Some(m) = self.max.first_mut()
                        && *m == 0
                    {
                        *m = m0.unwrap_or(0);
                    }
                    if let Some(m) = self.max.get_mut(1)
                        && *m == 0
                    {
                        *m = m1.unwrap_or(0);
                    }
                    if let Some(dst) = self.cur.first_mut() {
                        *dst = v0;
                    }
                    if let Some(dst) = self.cur.get_mut(1) {
                        *dst = v1;
                    }
                }
            }
        }
    }

    /// Watts per domain since the previous call.
    pub fn watts(&mut self, now_ns: u64) -> RaplWatts {
        self.read_into(now_ns);
        let dt = now_ns.wrapping_sub(self.prev_ns) as f64 / 1e9;
        let out = rapl_watts_from_deltas(&self.domains, &self.prev, &self.cur, &self.max, dt);
        std::mem::swap(&mut self.prev, &mut self.cur);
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

    /// A helper stuck past SIGTERM does not hold up the daemon.
    #[test]
    fn a_helper_that_ignores_the_signal_is_not_waited_for() {
        let tmp = crate::store::TmpDir::new("rapl-stuck");
        let p = write_script(&tmp.0, "stuck", "#!/bin/sh\ntrap '' TERM\necho ready\nwhile :; do sleep 1; done\n");
        let mut h = Helper::spawn(&p).unwrap();
        assert_eq!(h.read_line(), Some("ready")); // the trap is set
        let t0 = std::time::Instant::now();
        h.stop();
        assert!(t0.elapsed().as_millis() < 900, "{:?}", t0.elapsed());
    }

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
        assert_eq!(w.pkg, Some(0.0));
        drop(r);
        // Helper must be reaped and gone after Drop.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn helper_v2_multi_socket_and_children() {
        let dir = scratch("v2");
        let d = dir.display();
        let script = write_script(
            &dir,
            "fake-rapl-v2",
            &format!(
                "#!/bin/sh\nn=0\nwhile read -r line; do\n  n=$((n+1))\n  if [ \"$n\" -le 2 ]; then\n    echo \"v2 pkg:9000000:10000000 core:1000000:10000000 dram:500000:10000000 pkg:4000000:10000000 psys:20000000:100000000\"\n  else\n    echo \"v2 pkg:1000000:10000000 core:2500000:10000000 dram:1500000:10000000 pkg:7000000:10000000 psys:28000000:100000000\"\n  fi\ndone\n# {d}\n"
            ),
        );
        let mut r = Rapl::new_inactive();
        assert!(r.try_helper(&script));
        assert_eq!(r.mode, Mode::Helper);
        assert!(r.helper_v2);
        assert_eq!(r.domains(), RaplDomains { pkg: true, core: true, dram: true, psys: true });
        let _ = r.watts(1_000_000_000);
        let w = r.watts(2_000_000_000);
        // pkg0 wrapped (9M -> 1M mod 10M = 2M) + pkg1 (4M -> 7M = 3M) = 5 W
        assert_eq!(w.pkg, Some(5.0));
        assert_eq!(w.core, Some(1.5));
        assert_eq!(w.dram, Some(1.0));
        assert_eq!(w.psys, Some(8.0));
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_powercap_and_amd_energy_fixtures() {
        let dir = scratch("direct");
        let pc = dir.join("powercap");
        let hw = dir.join("hwmon");
        let put = |p: PathBuf, body: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        put(pc.join("intel-rapl:0/name"), "package-0\n");
        put(pc.join("intel-rapl:0/energy_uj"), "1000000\n");
        put(pc.join("intel-rapl:0/max_energy_range_uj"), "10000000\n");
        put(pc.join("intel-rapl:0:0/name"), "core\n");
        put(pc.join("intel-rapl:0:0/energy_uj"), "400000\n");
        put(pc.join("intel-rapl:0:1/name"), "dram\n");
        put(pc.join("intel-rapl:0:1/energy_uj"), "100000\n");
        put(pc.join("intel-rapl:1/name"), "package-1\n");
        put(pc.join("intel-rapl:1/energy_uj"), "2000000\n");
        put(pc.join("intel-rapl:2/name"), "psys\n");
        put(pc.join("intel-rapl:2/energy_uj"), "5000000\n");

        let mut r = Rapl::new_at(&pc, &hw, Vec::new(), 0);
        assert_eq!(r.mode, Mode::Direct);
        assert_eq!(r.domains(), RaplDomains { pkg: true, core: true, dram: true, psys: true });
        let _ = r.watts(S);
        put(pc.join("intel-rapl:0/energy_uj"), "3000000\n");
        put(pc.join("intel-rapl:0:0/energy_uj"), "1400000\n");
        put(pc.join("intel-rapl:0:1/energy_uj"), "600000\n");
        put(pc.join("intel-rapl:1/energy_uj"), "5000000\n");
        put(pc.join("intel-rapl:2/energy_uj"), "11000000\n");
        let w = r.watts(2 * S);
        assert_eq!(w.pkg, Some(5.0));
        assert_eq!(w.core, Some(1.0));
        assert_eq!(w.dram, Some(0.5));
        assert_eq!(w.psys, Some(6.0));

        // amd_energy fallback when powercap is empty
        let empty_pc = dir.join("empty-pc");
        put(hw.join("hwmon1/name"), "amd_energy\n");
        put(hw.join("hwmon1/energy1_label"), "Esocket0\n");
        put(hw.join("hwmon1/energy1_input"), "1000000\n");
        put(hw.join("hwmon1/energy2_label"), "Ecore000\n");
        put(hw.join("hwmon1/energy2_input"), "300000\n");
        put(hw.join("hwmon1/energy3_label"), "Ecore001\n");
        put(hw.join("hwmon1/energy3_input"), "200000\n");
        let mut r2 = Rapl::new_at(&empty_pc, &hw, Vec::new(), 0);
        assert_eq!(r2.mode, Mode::Direct);
        assert_eq!(r2.domains(), RaplDomains { pkg: true, core: true, dram: false, psys: false });
        let _ = r2.watts(S);
        put(hw.join("hwmon1/energy1_input"), "4000000\n");
        put(hw.join("hwmon1/energy2_input"), "800000\n");
        put(hw.join("hwmon1/energy3_input"), "700000\n");
        let w2 = r2.watts(2 * S);
        assert_eq!(w2.pkg, Some(3.0));
        assert_eq!(w2.core, Some(1.0));
        assert_eq!(w2.dram, None);
        assert_eq!(w2.psys, None);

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
        // This helper answers "-", so a busy runner may kill it at the 500 ms
        // deadline before it counts itself (#191): it counts as 0 or 1 spawn.
        let n0 = spawns_at_least(&dir, 1);
        assert!(n0 <= 1, "{n0} spawns");

        // nothing changed: no spawn, whenever asked
        for t in [1, 30, 59, 60, 61, 120, 180] {
            assert!(!r.retry(t * S));
        }
        assert_eq!(spawns_at_least(&dir, n0), n0);

        // "setcap": the file's ctime changes, content does not
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join("cap"), "").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!r.retry(200 * S), "checked at 180 s, next look at 240 s");
        assert_eq!(spawns_at_least(&dir, n0), n0);
        assert!(r.retry(240 * S));
        assert_eq!(spawns_at_least(&dir, n0 + 1), n0 + 1);
        assert_eq!(r.mode, Mode::Helper);
        assert_eq!(r.problem, "");
        let _ = r.watts(241 * S);
        assert_eq!(r.watts(242 * S).pkg, Some(0.0));
        // working: retry does nothing at all
        assert!(!r.retry(400 * S));
        assert_eq!(spawns_at_least(&dir, n0 + 1), n0 + 1);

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
        assert_eq!(r.problem, "bedside-read helper stopped answering");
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
    /// one is always a check, however its timing jitters. A check is seen by
    /// its effect on the candidate's stored signature, not by a fake helper
    /// starting: a helper that misses the 500 ms answer deadline on a busy
    /// runner is killed before it can count itself (#191). The candidate is
    /// not executable, so nothing runs, and no ctime has to change.
    #[test]
    fn retry_checks_at_every_minute_rescan() {
        let dir = scratch("gate");
        let file = dir.join("fake-rapl");
        std::fs::write(&file, "").unwrap();
        let mut r = Rapl::new_inactive();
        let t0 = 5 * S + 37_000_000;
        r.use_helpers(vec![file.clone()], t0);
        assert_eq!(r.mode, Mode::None);
        assert!(r.sigs[0].is_some());
        // as Linux::sample does: rescan when now - last >= 60 s, with that now
        let mut last = t0;
        for (k, late_ns) in [100_000_000u64, 10_000_000, 0, 1, 250_000_000, 0].into_iter().enumerate() {
            // the file "changes" before every rescan: forget its signature,
            // which every check notes again
            r.sigs[0] = None;
            assert!(!r.retry(last + RETRY_NS - 1));
            assert!(r.sigs[0].is_none(), "rescan {k}: checked before the minute was up");
            let now = last + RETRY_NS + late_ns;
            assert!(!r.retry(now));
            assert!(r.sigs[0].is_some(), "rescan {k} at +{late_ns} ns did not check");
            last = now;
        }
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
