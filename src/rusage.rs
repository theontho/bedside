//! Per-process counters shared by the process list and the macOS helper:
//! the macOS process table (KERN_PROC_ALL) and proc_pid_rusage. Elsewhere
//! these read nothing.

/// One process of the system process table (macOS KERN_PROC_ALL).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    pub start_us: u64,
    pub pgid: i32,
    /// Controlling terminal's foreground process group, if any.
    pub tpgid: Option<i32>,
}

/// `sizeof(struct kinfo_proc)` on macOS LP64 (arm64 and x86_64).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const KINFO_PROC_SIZE: usize = 648;

/// Parse one 648-byte `kinfo_proc` record (macOS LP64, arm64 and x86_64):
/// - `kp_proc.p_starttime` (`struct timeval`) at 0 (`tv_sec`: i64, `tv_usec`: i32 at 8)
/// - `kp_proc.p_pid` at 40
/// - `kp_eproc.e_ppid` at 560
/// - `kp_eproc.e_pgid` at 564
/// - `kp_eproc.e_tpgid` at 576
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_kinfo_proc(r: &[u8; KINFO_PROC_SIZE]) -> ProcEntry {
    let rd32 = |o: usize| i32::from_le_bytes(r[o..o + 4].try_into().unwrap());
    let sec = i64::from_le_bytes(r[0..8].try_into().unwrap());
    let usec = rd32(8);
    ProcEntry {
        pid: rd32(40),
        ppid: rd32(560),
        start_us: (sec.max(0) as u64).saturating_mul(1_000_000).saturating_add(usec.max(0) as u64),
        pgid: rd32(564),
        tpgid: Some(rd32(576)).filter(|&g| g > 0),
    }
}

/// The process table (macOS): one KERN_PROC_ALL snapshot.
#[derive(Default)]
pub(crate) struct ProcTable {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // only the macOS load() fills it
    raw: Vec<u8>,
    pub(crate) procs: Vec<ProcEntry>,
}

impl ProcTable {
    /// Release the `KERN_PROC_ALL` raw buffer and parsed entries when idle.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn release(&mut self) {
        self.raw = Vec::new();
        self.procs = Vec::new();
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn raw_capacity(&self) -> usize {
        self.raw.capacity()
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn load(&mut self) -> bool {
        false
    }

    /// struct kinfo_proc (LP64, arm64 and x86_64): 648 bytes;
    /// kp_proc.p_starttime (timeval) at 0, p_pid at 40, p_comm[17] at 243,
    /// kp_eproc.e_ppid at 560, e_pgid at 564, e_tpgid at 576.
    #[cfg(target_os = "macos")]
    fn load_raw(&mut self) -> Option<usize> {
        const KP: usize = KINFO_PROC_SIZE;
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
        self.procs.clear();
        let Some(len) = self.load_raw() else { return false };
        for r in self.raw[..len].as_chunks::<KINFO_PROC_SIZE>().0 {
            self.procs.push(parse_kinfo_proc(r));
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
        Some(crate::macos_helper::ProcRow { pid, start: f[8], cpu_ns, mem: f[7], rd: f[16], wr: f[17], energy_nj, threads: 0 })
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kinfo_proc_reads_start_pid_ppid_pgid_and_tpgid_offsets() {
        let mut raw = [0u8; KINFO_PROC_SIZE];
        let sec: i64 = 1_700_000_123;
        let usec: i32 = 456_789;
        raw[0..8].copy_from_slice(&sec.to_le_bytes());
        raw[8..12].copy_from_slice(&usec.to_le_bytes());
        raw[40..44].copy_from_slice(&4242i32.to_le_bytes());
        raw[560..564].copy_from_slice(&1001i32.to_le_bytes());
        raw[564..568].copy_from_slice(&4200i32.to_le_bytes());
        raw[576..580].copy_from_slice(&4201i32.to_le_bytes());

        assert_eq!(parse_kinfo_proc(&raw), ProcEntry { pid: 4242, ppid: 1001, start_us: 1_700_000_123_456_789, pgid: 4200, tpgid: Some(4201) });

        // No controlling terminal (e_tpgid <= 0) yields None.
        raw[576..580].copy_from_slice(&(-1i32).to_le_bytes());
        assert_eq!(parse_kinfo_proc(&raw).tpgid, None);
        raw[576..580].copy_from_slice(&0i32.to_le_bytes());
        assert_eq!(parse_kinfo_proc(&raw).tpgid, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn live_proc_table_matches_kinfo_and_releases_buffers() {
        let me = std::process::id() as i32;
        let mut table = ProcTable::default();
        assert!(table.load());
        assert!(table.raw.capacity() > 0);
        let entry = table.procs.iter().copied().find(|e| e.pid == me).expect("own process in KERN_PROC_ALL");
        let k = crate::procs::kinfo(me).expect("kinfo for own process");
        assert_eq!(entry.pid, k.pid);
        assert_eq!((entry.start_us / 1000) as i64, k.start_ms);
        assert_eq!(entry.pgid, k.pgid);
        assert_eq!(entry.tpgid, k.tpgid);

        table.release();
        assert_eq!(table.raw.capacity(), 0);
        assert_eq!(table.procs.capacity(), 0);
    }
}
