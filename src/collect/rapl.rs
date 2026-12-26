//! RAPL energy counters (multi-socket packages, core/DRAM children, psys,
//! and AMD `amd_energy`/`zenergy` hwmon fallback): read directly when
//! permitted, else through the Tier-1 `bedside-read` helper (docs/PROTOCOL.md,
//! "bedside-read helper protocol"), installed with cap_dac_read_search.
//!
//! While the helper is missing or lacks its capability, `retry` looks again
//! about once a minute: one stat of each candidate file, and a new spawn only
//! when a file changed (installed, replaced, or `setcap` changed its ctime).
//! A helper that dies is restarted with a doubling backoff.
use super::helper::{HelperRetry, LineHelper, helper_paths};
use super::parse::{
    RaplDomain, RaplDomains, RaplWatts, RaplZonePath, discover_amd_energy_zones, discover_powercap_zones, parse_rapl_helper_v2_into, parse_u64_trimmed,
    rapl_watts_from_deltas,
};
use std::fs::File;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    None,
    Direct,
    Helper,
}

const HELPER_TIMEOUT_MS: u64 = 500;
const HELPER_MAX_LINE: usize = 65536;
const NO_HELPER: &str = "RAPL is root-only; install bedside-read with cap_dac_read_search (see INSTALL.md)";

pub struct Rapl {
    pub mode: Mode,
    pub problem: &'static str,
    domains: Vec<RaplDomain>,
    files: Vec<File>,
    max: Vec<u64>,
    helper: Option<LineHelper>,
    prev: Vec<Option<u64>>,
    /// reusable scratch buffer swapped with `prev` each tick (zero per-tick allocs)
    cur: Vec<Option<u64>>,
    /// reusable parse buffer for v2 helper replies
    v2_scratch: Vec<(RaplDomain, Option<u64>, u64)>,
    prev_ns: u64,
    retry: HelperRetry,
}

fn read_counter(f: &File) -> Option<u64> {
    let mut b = [0u8; 32];
    parse_u64_trimmed(crate::sys::pread_one(f, &mut b)?)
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
            prev: Vec::new(),
            cur: Vec::new(),
            v2_scratch: Vec::new(),
            prev_ns: 0,
            retry: HelperRetry::new(),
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
        Self::new_at(Path::new("/sys/class/powercap"), Path::new("/sys/class/hwmon"), helper_paths("bedside-read"), now_ns)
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
    fn use_helpers(&mut self, paths: Vec<PathBuf>, now_ns: u64) {
        if let Some(h) = self.retry.init(paths, now_ns, |p| Self::probe_helper(p, &mut self.v2_scratch)) {
            self.install_helper(h);
        } else {
            self.problem = NO_HELPER;
        }
    }

    /// While the helper is wanted but not running, look again at most once
    /// per RETRY_NS (`now_ns` must be the caller's minute-gate timestamp, so
    /// the two gates agree): spawn when a candidate file changed since the last
    /// failed try, or when a helper that died is due for a restart. True
    /// when CPU power has just become available.
    pub fn retry(&mut self, now_ns: u64) -> bool {
        let running = self.mode != Mode::None;
        if let Some(h) = self.retry.retry(now_ns, running, "CPU power", |p| Self::probe_helper(p, &mut self.v2_scratch)) {
            self.install_helper(h);
            return true;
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
        self.retry.on_died(now_ns, "CPU power", "bedside-read");
    }

    fn probe_helper(path: &Path, v2_scratch: &mut Vec<(RaplDomain, Option<u64>, u64)>) -> Option<LineHelper> {
        let mut h = LineHelper::spawn(path, HELPER_TIMEOUT_MS, HELPER_MAX_LINE, "rapl-reap")?;
        let Some(resp) = h.request(b"m\n") else {
            h.stop();
            return None;
        };
        if !parse_rapl_helper_v2_into(resp, v2_scratch) || !v2_scratch.iter().any(|(_, v, _)| v.is_some()) {
            h.stop();
            return None;
        }
        Some(h)
    }

    fn install_helper(&mut self, h: LineHelper) {
        self.domains = self.v2_scratch.iter().map(|(d, _, _)| *d).collect();
        self.max = self.v2_scratch.iter().map(|(_, _, m)| *m).collect();
        self.prev = vec![None; self.v2_scratch.len()];
        self.cur = vec![None; self.v2_scratch.len()];
        self.helper = Some(h);
        self.mode = Mode::Helper;
        self.problem = "";
    }

    #[cfg(test)]
    fn try_helper(&mut self, path: &Path) -> bool {
        let Some(h) = Self::probe_helper(path, &mut self.v2_scratch) else {
            return false;
        };
        self.install_helper(h);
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
                let Some(resp) = self.helper.as_mut().and_then(|h| h.request(b"m\n")) else {
                    self.helper_died(now_ns);
                    return;
                };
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

#[cfg(test)]
mod tests {
    use super::super::helper::{RETRY_NS, write_test_script};
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A helper stuck past SIGTERM does not hold up the daemon.
    #[test]
    fn a_helper_that_ignores_the_signal_is_not_waited_for() {
        let tmp = crate::store::TmpDir::new("rapl-stuck");
        let p = write_test_script(&tmp.0, "stuck", "#!/bin/sh\ntrap '' TERM\necho ready\nwhile :; do sleep 1; done\n");
        let mut h = LineHelper::spawn(&p, HELPER_TIMEOUT_MS, HELPER_MAX_LINE, "rapl-reap").unwrap();
        assert_eq!(h.read_line(), Some("ready")); // the trap is set
        let t0 = std::time::Instant::now();
        h.stop();
        assert!(t0.elapsed().as_millis() < 900, "{:?}", t0.elapsed());
    }

    #[test]
    fn helper_protocol_and_clean_shutdown() {
        let dir = std::env::temp_dir().join(format!("bedside-rapl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = write_test_script(&dir, "fake-rapl", "#!/bin/sh\nwhile read -r line; do\n  echo \"v2 pkg:2000000:10000000 core:500000:10000000\"\ndone\n");

        let mut r = Rapl::new_inactive();
        assert!(r.try_helper(&script));
        assert_eq!(r.mode, Mode::Helper);
        let pid = r.helper.as_ref().unwrap().pid() as libc::pid_t;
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
        let script = write_test_script(
            &dir,
            "fake-rapl-v2",
            &format!(
                "#!/bin/sh\nn=0\nwhile read -r line; do\n  n=$((n+1))\n  if [ \"$n\" -le 2 ]; then\n    echo \"v2 pkg:9000000:10000000 core:1000000:10000000 dram:500000:10000000 pkg:4000000:10000000 psys:20000000:100000000\"\n  else\n    echo \"v2 pkg:1000000:10000000 core:2500000:10000000 dram:1500000:10000000 pkg:7000000:10000000 psys:28000000:100000000\"\n  fi\ndone\n# {d}\n"
            ),
        );
        let mut r = Rapl::new_inactive();
        assert!(r.try_helper(&script));
        assert_eq!(r.mode, Mode::Helper);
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

    /// A helper without its capability answers "v2 -"; once it gets it (here a
    /// flag file plus a chmod, which like setcap changes only the ctime) the
    /// next retry picks it up, and retries spawn at most once a minute.
    #[test]
    fn missing_helper_is_picked_up_without_restart() {
        let dir = scratch("retry");
        let d = dir.display();
        let script = write_test_script(
            &dir,
            "fake-rapl",
            &format!(
                "#!/bin/sh\necho x >> {d}/count\nwhile read -r line; do\n  if [ -f {d}/cap ]; then echo \"v2 pkg:2000000:10000000 core:500000:10000000\"; else echo \"v2 -\"; fi\ndone\n"
            ),
        );
        let missing = dir.join("absent-rapl");

        let mut r = Rapl::new_inactive();
        r.use_helpers(vec![missing.clone(), script.clone()], 0);
        assert_eq!(r.mode, Mode::None);
        assert_eq!(r.problem, NO_HELPER);
        // This helper answers "v2 -", so a busy runner may kill it at the 500 ms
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
        // (#157). The link is the inode write_test_script already ran, which no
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
        let script = write_test_script(
            &dir,
            "fake-rapl",
            &format!(
                "#!/bin/sh\necho x >> {d}/count\nread -r line; echo \"v2 pkg:2000000:10000000 core:500000:10000000\"\nread -r line; echo \"v2 pkg:2000000:10000000 core:500000:10000000\"\n"
            ),
        );
        // a second candidate that is never probed, and a duplicate path (the
        // binary itself in /usr/local/bin): neither may look "changed"
        let other = write_test_script(&dir, "other-rapl", "#!/bin/sh\nexit 1\n");
        let mut r = Rapl::new_inactive();
        r.use_helpers(vec![script.clone(), script, other], 0);
        assert_eq!(r.retry.paths_len(), 2);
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
        r.use_helpers(vec![file], t0);
        assert_eq!(r.mode, Mode::None);
        assert!(r.retry.sig_is_some(0));
        // as Linux::sample does: rescan when now - last >= 60 s, with that now
        let mut last = t0;
        for (k, late_ns) in [100_000_000u64, 10_000_000, 0, 1, 250_000_000, 0].into_iter().enumerate() {
            // the file "changes" before every rescan: forget its signature,
            // which every check notes again
            r.retry.clear_sig(0);
            assert!(!r.retry(last + RETRY_NS - 1));
            assert!(!r.retry.sig_is_some(0), "rescan {k}: checked before the minute was up");
            let now = last + RETRY_NS + late_ns;
            assert!(!r.retry(now));
            assert!(r.retry.sig_is_some(0), "rescan {k} at +{late_ns} ns did not check");
            last = now;
        }
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
