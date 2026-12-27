//! RAPL energy counters (multi-socket packages, core/DRAM children, psys,
//! and AMD `amd_energy`/`zenergy` hwmon fallback): read directly when
//! permitted, else through the Tier-1 `bedside-read` helper (docs/PROTOCOL.md,
//! "bedside-read helper protocol"), installed with cap_dac_read_search.
//!
//! While the helper is missing or lacks its capability, `retry` looks again
//! about once a minute: one stat of each candidate file, and a new spawn only
//! when a file changed (installed, replaced, or `setcap` changed its ctime).
//! A helper that dies is restarted with a doubling backoff.
use super::helper::{HelperRetry, LineHelper, has_elevated_privs, helper_paths};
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
    check_privs: bool,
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
            check_privs: false,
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
        Self::new_at_checked(Path::new("/sys/class/powercap"), Path::new("/sys/class/hwmon"), helper_paths("bedside-read"), now_ns, true)
    }

    #[cfg(test)]
    pub(crate) fn new_at(powercap_root: &Path, hwmon_root: &Path, helper_candidates: Vec<PathBuf>, now_ns: u64) -> Rapl {
        Self::new_at_checked(powercap_root, hwmon_root, helper_candidates, now_ns, false)
    }

    fn new_at_checked(powercap_root: &Path, hwmon_root: &Path, helper_candidates: Vec<PathBuf>, now_ns: u64, check_privs: bool) -> Rapl {
        let mut r = Rapl::new_inactive();
        r.check_privs = check_privs;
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
        let check_privs = self.check_privs;
        if let Some(h) = self.retry.init(paths, now_ns, |p| {
            if check_privs && !has_elevated_privs(p) {
                return None;
            }
            Self::probe_helper(p, &mut self.v2_scratch)
        }) {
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
        let check_privs = self.check_privs;
        if let Some(h) = self.retry.retry(now_ns, running, "CPU power", |p| {
            if check_privs && !has_elevated_privs(p) {
                return None;
            }
            Self::probe_helper(p, &mut self.v2_scratch)
        }) {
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
    use super::super::helper::write_test_script;
    use super::*;

    const S: u64 = 1_000_000_000;

    #[test]
    fn helper_v2_multi_socket_and_children() {
        let tmp = crate::store::TmpDir::new("rapl-v2");
        let script = write_test_script(
            &tmp.0,
            "fake-rapl-v2",
            "#!/bin/sh\nn=0\nwhile read -r line; do\n  n=$((n+1))\n  if [ \"$n\" -le 2 ]; then\n    echo \"v2 pkg:9000000:10000000 core:1000000:10000000 dram:500000:10000000 pkg:4000000:10000000 psys:20000000:100000000\"\n  else\n    echo \"v2 pkg:1000000:10000000 core:2500000:10000000 dram:1500000:10000000 pkg:7000000:10000000 psys:28000000:100000000\"\n  fi\ndone\n",
        );
        let mut r = Rapl::new_inactive();
        assert!(r.try_helper(&script));
        assert_eq!(r.mode, Mode::Helper);
        assert_eq!(r.domains(), RaplDomains { pkg: true, core: true, dram: true, psys: true });
        let _ = r.watts(S);
        let w = r.watts(2 * S);
        // pkg0 wrapped (9M -> 1M mod 10M = 2M) + pkg1 (4M -> 7M = 3M) = 5 W
        assert_eq!(w.pkg, Some(5.0));
        assert_eq!(w.core, Some(1.5));
        assert_eq!(w.dram, Some(1.0));
        assert_eq!(w.psys, Some(8.0));
    }

    #[test]
    fn direct_powercap_and_amd_energy_fixtures() {
        let tmp = crate::store::TmpDir::new("rapl-direct");
        let pc = tmp.0.join("powercap");
        let hw = tmp.0.join("hwmon");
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
        let empty_pc = tmp.0.join("empty-pc");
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
    }

    #[test]
    fn priv_check_skips_spawning_unprivileged_helper() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let tmp = crate::store::TmpDir::new("rapl-priv");
        let pc = tmp.0.join("powercap");
        let hw = tmp.0.join("hwmon");
        std::fs::create_dir_all(pc.join("intel-rapl:0")).unwrap();
        std::fs::write(pc.join("intel-rapl:0/name"), "package-0\n").unwrap();
        // Missing energy_uj forces fallback from direct mode to helper probing.
        let marker = tmp.0.join("was-spawned");
        let script = write_test_script(&tmp.0, "unpriv-read", &format!("#!/bin/sh\ntouch {}\necho \"v2 pkg:1000:10000\"\n", marker.display()));
        let r = Rapl::new_at_checked(&pc, &hw, vec![script], 0, true);
        assert_eq!(r.mode, Mode::None);
        assert!(!marker.exists(), "unprivileged helper must not be spawned when check_privs is enabled");
    }
}
