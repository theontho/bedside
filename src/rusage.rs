//! Per-process counters shared by the process list, the macOS helper, agent
//! and job tracking: the macOS process table (KERN_PROC_ALL) and
//! proc_pid_rusage. Elsewhere these read nothing.

/// One process of the system process table (macOS KERN_PROC_ALL).
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    pub start_us: u64,
}

/// Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and
/// of its reaped children), disk bytes, energy nJ, and its footprint now.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub u: u64,
    pub s: u64,
    pub cu: u64,
    pub cs: u64,
    pub rd: u64,
    pub wr: u64,
    pub e: u64,
    pub mem: u64,
    pub has_e: bool,
}

/// The process table (macOS): one KERN_PROC_ALL snapshot, sorted by ppid.
#[derive(Default)]
pub(crate) struct ProcTable {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // only the macOS load() fills it
    raw: Vec<u8>,
    pub(crate) procs: Vec<ProcEntry>,
}

impl ProcTable {
    pub(crate) fn has(&self, pid: i32) -> bool {
        self.procs.iter().any(|p| p.pid == pid)
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn load(&mut self) -> bool {
        false
    }

    /// struct kinfo_proc (LP64, arm64 and x86_64): 648 bytes;
    /// kp_proc.p_starttime (timeval) at 0, p_pid at 40, p_comm[17] at 243,
    /// kp_eproc.e_ppid at 560.
    #[cfg(target_os = "macos")]
    fn load_raw(&mut self) -> Option<usize> {
        const KP: usize = 648;
        let mut mib = [1 as libc::c_int, 14, 0]; // CTL_KERN, KERN_PROC, KERN_PROC_ALL
        let sysctl = |mib: &mut [libc::c_int; 3], buf: *mut libc::c_void, len: &mut usize| unsafe {
            libc::sysctl(mib.as_mut_ptr(), 3, buf, len, std::ptr::null_mut(), 0)
        };
        for _ in 0..4 {
            let mut need = 0usize;
            if self.raw.len() < 64 * KP {
                if sysctl(&mut mib, std::ptr::null_mut(), &mut need) != 0 {
                    return None;
                }
                self.raw.resize(need + need / 4 + 16 * KP, 0);
            }
            let mut len = self.raw.len();
            if sysctl(&mut mib, self.raw.as_mut_ptr() as *mut libc::c_void, &mut len) != 0 {
                // ENOMEM: the table grew past the buffer
                need = 0;
                if sysctl(&mut mib, std::ptr::null_mut(), &mut need) != 0 {
                    return None;
                }
                let n = (need + need / 4).max(self.raw.len() * 2);
                self.raw.resize(n, 0);
                continue;
            }
            return Some(len);
        }
        None
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn load(&mut self) -> bool {
        const KP: usize = 648;
        self.procs.clear();
        let Some(len) = self.load_raw() else { return false };
        let rd32 = |r: &[u8], o: usize| i32::from_le_bytes(r[o..o + 4].try_into().unwrap());
        for r in self.raw[..len].as_chunks::<KP>().0 {
            let sec = i64::from_le_bytes(r[0..8].try_into().unwrap());
            let usec = rd32(r, 8);
            self.procs.push(ProcEntry { pid: rd32(r, 40), ppid: rd32(r, 560), start_us: (sec.max(0) as u64) * 1_000_000 + usec.max(0) as u64 });
        }
        self.procs.sort_unstable_by_key(|p| (p.ppid, p.pid));
        true
    }

    /// Snapshot the macOS process table, passing `(pid, ppid, start_us, p_comm)`
    /// for each entry directly from `kinfo_proc` without per-pid `proc_name`
    /// syscalls.
    #[cfg(target_os = "macos")]
    pub(crate) fn visit_comm(&mut self, mut f: impl FnMut(i32, i32, u64, &[u8])) -> bool {
        const KP: usize = 648;
        const P_COMM: usize = 243;
        const MAXCOMLEN: usize = 16;
        let Some(len) = self.load_raw() else { return false };
        let rd32 = |r: &[u8], o: usize| i32::from_le_bytes(r[o..o + 4].try_into().unwrap());
        for r in self.raw[..len].as_chunks::<KP>().0 {
            let sec = i64::from_le_bytes(r[0..8].try_into().unwrap());
            let usec = rd32(r, 8);
            let comm_raw = &r[P_COMM..P_COMM + MAXCOMLEN];
            let end = comm_raw.iter().position(|&b| b == 0).unwrap_or(MAXCOMLEN);
            f(rd32(r, 40), rd32(r, 560), (sec.max(0) as u64) * 1_000_000 + usec.max(0) as u64, &comm_raw[..end]);
        }
        true
    }
}

/// proc_pid_rusage reader (macOS): v6 for energy, v4 before macOS 14.
pub(crate) struct RusageReader {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    tb_num: u64,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    tb_den: u64,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    v6_ok: bool,
}

impl RusageReader {
    pub(crate) fn new() -> Self {
        #[allow(unused_mut)]
        let mut r = RusageReader { tb_num: 1, tb_den: 1, v6_ok: false };
        #[cfg(target_os = "macos")]
        {
            use crate::collect::darwin as d;
            let mut tb = d::TimebaseInfo::default();
            if unsafe { d::mach_timebase_info(&mut tb) } == 0 && tb.denom > 0 {
                r.tb_num = tb.numer as u64;
                r.tb_den = tb.denom as u64;
            }
        }
        r
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn read(&mut self, _pid: i32) -> Option<Usage> {
        None
    }

    /// One process's rusage as a helper `P` row: user+system CPU in ns, and
    /// energy from ri_energy_nj (v6), else ri_billed_energy (None when
    /// neither is set). None: not readable.
    #[cfg(target_os = "macos")]
    pub(crate) fn proc_row(&mut self, pid: i32, ri: &mut crate::collect::darwin::RusageV6) -> Option<crate::macos_helper::ProcRow> {
        let v6 = self.raw(pid, ri)?;
        let f = &ri.f;
        let cpu_ns = (f[0].saturating_add(f[1]) as u128 * self.tb_num as u128 / self.tb_den as u128).min(u64::MAX as u128) as u64;
        let energy_nj = if v6 && f[40] > 0 {
            Some(f[40])
        } else if f[31] > 0 {
            Some(f[31])
        } else {
            None
        };
        Some(crate::macos_helper::ProcRow { pid, start: f[8], cpu_ns, mem: f[7], rd: f[16], wr: f[17], energy_nj })
    }

    /// proc_pid_rusage of `pid` into `ri`: v6 (Some(true)), else v4 (macOS
    /// before 14 has no v6; v4 lacks ri_energy_nj). Once v6 worked, a
    /// failure means no access: no second call. None: not readable.
    #[cfg(target_os = "macos")]
    fn raw(&mut self, pid: i32, ri: &mut crate::collect::darwin::RusageV6) -> Option<bool> {
        use crate::collect::darwin as d;
        // SAFETY: ri is larger than any SDK's rusage_info_v6.
        if unsafe { d::proc_pid_rusage(pid, 6, ri) } == 0 {
            self.v6_ok = true;
            return Some(true);
        }
        // SAFETY: as above.
        if self.v6_ok || unsafe { d::proc_pid_rusage(pid, 4, ri) } != 0 {
            return None;
        }
        Some(false)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn read(&mut self, pid: i32) -> Option<Usage> {
        let mut ri = crate::collect::darwin::RusageV6 { uuid: [0; 16], f: [0; 80] };
        let v6 = self.raw(pid, &mut ri)?;
        let f = &ri.f;
        let ns = |x: u64| x.saturating_mul(self.tb_num) / self.tb_den;
        Some(Usage { u: ns(f[0]), s: ns(f[1]), cu: ns(f[10]), cs: ns(f[11]), rd: f[16], wr: f[17], e: if v6 { f[40] } else { 0 }, mem: f[7], has_e: v6 })
    }
}
