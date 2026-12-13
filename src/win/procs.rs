//! Processes on Windows: one NtQuerySystemInformation call lists every
//! process with its CPU times, memory, I/O and threads (no per-process
//! handle needed, so other users' processes are readable too); names of
//! users and command lines are looked up only for the rows sent.
use super::ffi::*;
use super::{Handle, from_wide};
use crate::collect::winsensors::{PROC_BUF_INIT_WORDS, next_proc_buf_words};

/// One process from the system process list (owned image name).
#[allow(dead_code)]
pub struct WinProc {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    /// FILETIME of creation (a pid reused by another process differs)
    pub start: u64,
    /// user + kernel CPU, ns
    pub cpu_ns: u64,
    /// private working set (Task Manager's "Memory"), bytes
    pub mem: u64,
    pub rd: u64,
    pub wr: u64,
    pub threads: u32,
    pub handles: u32,
    /// 'R' a thread runs or is ready, 'T' every thread suspended, 'S' else
    pub state: char,
}

/// One process from the system process list without allocating an owned `name`
/// `String`; the UTF-16 image name is passed as a borrowed `&[u16]` slice.
#[derive(Clone, Copy)]
pub struct WinProcRaw {
    pub pid: u32,
    pub ppid: u32,
    pub start: u64,
    pub cpu_ns: u64,
    pub mem: u64,
    pub rd: u64,
    pub wr: u64,
    pub threads: u32,
    pub handles: u32,
    pub state: char,
}

/// Call `f` for every process; `buf` is kept between calls (its capacity is
/// reused without zero-filling). False when the list could not be read.
pub fn scan(buf: &mut Vec<u64>, mut f: impl FnMut(WinProc)) -> bool {
    scan_raw(buf, |w, name| {
        f(WinProc {
            pid: w.pid,
            ppid: w.ppid,
            name: String::from_utf16_lossy(name),
            start: w.start,
            cpu_ns: w.cpu_ns,
            mem: w.mem,
            rd: w.rd,
            wr: w.wr,
            threads: w.threads,
            handles: w.handles,
            state: w.state,
        });
        true
    })
}

/// Zero-alloc variant of `scan`: passes numeric fields by value and the UTF-16
/// image name borrowed directly from `buf`. Returning `false` from `f` stops
/// walking early.
pub fn scan_raw(buf: &mut Vec<u64>, mut f: impl FnMut(WinProcRaw, &[u16]) -> bool) -> bool {
    walk::<true>(buf, |e, name, state, _, _| {
        f(
            WinProcRaw {
                pid: e.UniqueProcessId as u32,
                ppid: e.InheritedFromUniqueProcessId as u32,
                start: e.CreateTime as u64,
                // 100 ns ticks; saturating, as an overflow would abort the daemon
                cpu_ns: (e.UserTime as u64).saturating_add(e.KernelTime as u64).saturating_mul(100),
                mem: e.WorkingSetPrivateSize as u64,
                rd: e.ReadTransferCount as u64,
                wr: e.WriteTransferCount as u64,
                threads: e.NumberOfThreads,
                handles: e.HandleCount,
                state,
            },
            name,
        )
    })
}

/// Find `(handles, mem)` for a single `pid` without allocating any process
/// names and stopping as soon as the entry is visited.
pub fn find_pid(pid: u32) -> Option<(u32, u64)> {
    let mut buf = Vec::new();
    let mut found = None;
    walk::<false>(&mut buf, |e, _, _, _, _| {
        if e.UniqueProcessId as u32 == pid {
            found = Some((e.HandleCount, e.WorkingSetPrivateSize as u64));
            return false;
        }
        true
    });
    found
}

/// Like `scan` with only the image name (UTF-16, borrowed from `buf`), the
/// threads running or ready to run (for the load average), and the threads
/// blocked on paging/memory I/O (`procs.blk`): nothing is allocated per process
/// and per-thread suspended-state tracking is skipped.
pub fn scan_brief(buf: &mut Vec<u64>, mut f: impl FnMut(&[u16], u32, u32)) -> bool {
    walk::<false>(buf, |_, name, _, runnable, blocked| {
        f(name, runnable, blocked);
        true
    })
}

/// Every process entry with its image name, state (when `NEED_STATE`),
/// runnable threads, and paging-blocked threads. Reuses `buf`'s capacity
/// without zero-filling and bounds the walk strictly by the kernel's `ret`.
fn walk<const NEED_STATE: bool>(buf: &mut Vec<u64>, mut f: impl FnMut(&SYSTEM_PROCESS_INFORMATION, &[u16], char, u32, u32) -> bool) -> bool {
    buf.clear();
    if buf.capacity() < PROC_BUF_INIT_WORDS {
        buf.reserve_exact(PROC_BUF_INIT_WORDS);
    }
    let mut ok = false;
    let mut ret = 0u32;
    for _ in 0..5 {
        let cap_bytes = (buf.capacity().saturating_mul(8)).min(u32::MAX as usize) as u32;
        ret = 0;
        // SAFETY: buf.as_mut_ptr() has capacity for cap_bytes bytes, 8-aligned;
        // NtQuerySystemInformation writes `ret` bytes into it before we read.
        let st = unsafe { NtQuerySystemInformation(SystemProcessInformation, buf.as_mut_ptr().cast(), cap_bytes, &mut ret) };
        if st == STATUS_INFO_LENGTH_MISMATCH {
            let Some(next_words) = next_proc_buf_words(buf.capacity(), ret) else { return false };
            buf.reserve_exact(next_words);
            continue;
        }
        ok = st == 0;
        break;
    }
    if !ok {
        return false;
    }
    let cap_bytes = buf.capacity().saturating_mul(8);
    let total = (ret as usize).min(cap_bytes);
    let base = buf.as_ptr() as *const u8;
    let base_addr = base as usize;
    let mut off = 0usize;
    loop {
        if off.saturating_add(std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>()) > total {
            break;
        }
        // SAFETY: the kernel wrote a chain of entries inside `base..base+total`;
        // each is 8-aligned and in bounds (checked above).
        let e = unsafe { &*(base.add(off) as *const SYSTEM_PROCESS_INFORMATION) };
        let pid = e.UniqueProcessId as u32;
        if pid != 0 {
            let name_bytes = e.ImageName.Length as usize;
            let name: &[u16] = if e.ImageName.Buffer.is_null() || name_bytes < 2 {
                &[]
            } else {
                let p = e.ImageName.Buffer as usize;
                let end = p.saturating_add(name_bytes);
                if (p & 1) == 0 && p >= base_addr && end <= base_addr.saturating_add(total) {
                    // SAFETY: ImageName is 2-aligned and points inside the initialized kernel buffer.
                    unsafe { std::slice::from_raw_parts(e.ImageName.Buffer, name_bytes / 2) }
                } else {
                    &[]
                }
            };
            let mut state = 'S';
            let mut runnable = 0;
            let mut blocked = 0;
            let n = e.NumberOfThreads as usize;
            let tsz = std::mem::size_of::<SYSTEM_THREAD_INFORMATION>();
            let t0 = off + std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>();
            if let Some(tend) = n.checked_mul(tsz).and_then(|s| t0.checked_add(s))
                && tend <= total
                && n > 0
            {
                let mut suspended = 0;
                for k in 0..n {
                    // SAFETY: the thread array follows the entry, in bounds.
                    let t = unsafe { &*(base.add(t0 + k * tsz) as *const SYSTEM_THREAD_INFORMATION) };
                    match t.ThreadState {
                        // ready, running, deferred ready (standby threads sit
                        // there steadily on an idle machine: not counted)
                        1 | 2 | 7 => {
                            if NEED_STATE {
                                state = 'R';
                            }
                            runnable += 1;
                        }
                        5 if NEED_STATE && t.WaitReason == WAIT_SUSPENDED => suspended += 1,
                        5 if matches!(t.WaitReason, WAIT_FREE_PAGE | WAIT_PAGE_IN | WAIT_WR_FREE_PAGE | WAIT_WR_PAGE_IN | WAIT_WR_PAGE_OUT) => blocked += 1,
                        _ => {}
                    }
                }
                if NEED_STATE && state != 'R' && suspended == n {
                    state = 'T';
                }
            }
            if !f(e, name, state, runnable, blocked) {
                break;
            }
        }
        if e.NextEntryOffset == 0 {
            break;
        }
        let next = off.saturating_add(e.NextEntryOffset as usize);
        if next <= off {
            break;
        }
        off = next;
    }
    true
}

/// The account a process runs as ("dev", "SYSTEM"); None when its token
/// cannot be read (another user's process, without administrator rights).
pub fn user_of(pid: u32) -> Option<String> {
    let p = Handle::process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut buf = [0u64; 64];
    let sid = token_user(p.0, &mut buf)?;
    // the name lookup costs ~50 us (the token ~5 us): once per account
    static NAMES: std::sync::Mutex<Vec<(Vec<u8>, String)>> = std::sync::Mutex::new(Vec::new());
    // SAFETY: sid is a valid SID inside buf.
    let len = (unsafe { GetLengthSid(sid) } as usize).min(512);
    // SAFETY: the SID is len bytes long, inside buf.
    let key = unsafe { std::slice::from_raw_parts(sid as *const u8, len) };
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, n)) = names.iter().find(|(k, _)| k.as_slice() == key) {
        return Some(n.clone());
    }
    let mut name = [0u16; 128];
    let mut dom = [0u16; 128];
    let (mut nn, mut dn, mut use_) = (128u32, 128u32, 0u32);
    // SAFETY: sid points into buf; name and dom hold nn and dn units.
    if unsafe { LookupAccountSidW(std::ptr::null(), sid, name.as_mut_ptr(), &mut nn, dom.as_mut_ptr(), &mut dn, &mut use_) } == 0 {
        return None;
    }
    let n = String::from_utf16_lossy(&name[..(nn as usize).min(name.len())]);
    if names.len() >= 64 {
        names.clear();
    }
    names.push((key.to_vec(), n.clone()));
    Some(n)
}

/// The user SID of a process's token; it points into `buf`.
fn token_user(proc_: HANDLE, buf: &mut [u64; 64]) -> Option<*mut std::ffi::c_void> {
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: proc_ is a valid process handle; tok an out-pointer.
    if unsafe { OpenProcessToken(proc_, TOKEN_QUERY, &mut tok) } == 0 {
        return None;
    }
    let tok = Handle(tok);
    let mut n = 0u32;
    // SAFETY: buf holds 512 bytes, 8-aligned.
    if unsafe { GetTokenInformation(tok.0, TokenUser, buf.as_mut_ptr().cast(), 512, &mut n) } == 0 {
        return None;
    }
    // TOKEN_USER starts with SID_AND_ATTRIBUTES { PSID Sid; DWORD Attributes }
    Some(buf[0] as usize as *mut std::ffi::c_void)
}

/// This program's user as a SID string ("S-1-5-21-..."): what a scheduled
/// task names its account by without a name lookup (USERDOMAIN is
/// WORKGROUP, not the computer, in an SSH session).
pub fn my_sid() -> Option<String> {
    static SID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SID.get_or_init(|| {
        let mut buf = [0u64; 64];
        // SAFETY: the pseudo-handle of this process needs no closing.
        let sid = token_user(unsafe { GetCurrentProcess() }, &mut buf)?;
        sid_string(sid)
    })
    .clone()
}

/// A SID as text ("S-1-5-21-...").
pub fn sid_string(sid: *mut std::ffi::c_void) -> Option<String> {
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: sid is valid; s receives a LocalAlloc'd NUL-terminated string.
    if unsafe { ConvertSidToStringSidW(sid, &mut s) } == 0 || s.is_null() {
        return None;
    }
    // SAFETY: s is NUL-terminated.
    let out = unsafe {
        let n = (0..).take_while(|&i| *s.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(s, n))
    };
    // SAFETY: allocated by ConvertSidToStringSidW.
    unsafe { LocalFree(s.cast()) };
    Some(out)
}

/// The user running this program.
pub fn my_user() -> String {
    let mut buf = [0u16; 257];
    let mut n = buf.len() as u32;
    // SAFETY: buf holds n units.
    if unsafe { GetUserNameW(buf.as_mut_ptr(), &mut n) } == 0 {
        return std::env::var("USERNAME").unwrap_or_default();
    }
    from_wide(&buf)
}

/// Priority class as a Unix nice value (the process box shows nice).
pub fn nice_of(pid: u32) -> Option<i32> {
    let p = Handle::process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    // SAFETY: a valid process handle.
    Some(match unsafe { GetPriorityClass(p.0) } {
        0 => return None,
        IDLE_PRIORITY_CLASS => 19,
        BELOW_NORMAL_PRIORITY_CLASS => 10,
        ABOVE_NORMAL_PRIORITY_CLASS => -5,
        HIGH_PRIORITY_CLASS => -10,
        REALTIME_PRIORITY_CLASS => -20,
        _ => 0,
    })
}

/// Set the priority class closest to nice value `nice`.
pub fn set_nice(pid: u32, nice: i32) -> std::io::Result<()> {
    let class = match nice {
        15.. => IDLE_PRIORITY_CLASS,
        5..=14 => BELOW_NORMAL_PRIORITY_CLASS,
        -4..=4 => NORMAL_PRIORITY_CLASS,
        -9..=-5 => ABOVE_NORMAL_PRIORITY_CLASS,
        _ => HIGH_PRIORITY_CLASS, // never realtime
    };
    let p = Handle::process(pid, PROCESS_SET_INFORMATION).ok_or_else(std::io::Error::last_os_error)?;
    // SAFETY: a valid process handle.
    if unsafe { SetPriorityClass(p.0, class) } == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// The priority classes as nice values, from the highest bedside sets (high;
/// never realtime) to idle: `+`/`-` in the process menu move one step.
const LADDER: [i32; 5] = [-10, -5, 0, 10, 19];

/// One priority class lower (`lower`) or higher than `cur` (a nice value).
pub fn step_nice(cur: i32, lower: bool) -> i32 {
    let i = (0..LADDER.len()).min_by_key(|&i| (LADDER[i] - cur).abs()).unwrap_or(2);
    LADDER[if lower { (i + 1).min(LADDER.len() - 1) } else { i.saturating_sub(1) }]
}

/// The priority class a nice value stands for, as Task Manager names it.
pub fn priority_name(nice: i32) -> &'static str {
    match nice {
        15.. => "low",
        5..=14 => "below normal",
        -4..=4 => "normal",
        -9..=-5 => "above normal",
        -19..=-10 => "high",
        _ => "realtime",
    }
}

/// "ended", "suspended", "resumed" for the status line.
pub fn past_tense(action: &str) -> String {
    match action {
        "end" => "ended".into(),
        a => format!("{a}d"),
    }
}

/// What the signal menu does on Windows: TERM, KILL, HUP and INT end the
/// process (TerminateProcess: Windows has no polite request to send to an
/// arbitrary process), STOP and CONT suspend and resume it.
pub fn signal(pid: u32, sig: i32) -> std::io::Result<()> {
    use crate::procs::sig as s;
    let err = || std::io::Error::last_os_error();
    if sig == s::SIGSTOP || sig == s::SIGCONT {
        let p = Handle::process(pid, PROCESS_SUSPEND_RESUME).ok_or_else(err)?;
        // SAFETY: a valid process handle.
        let st = unsafe { if sig == s::SIGSTOP { NtSuspendProcess(p.0) } else { NtResumeProcess(p.0) } };
        return if st == 0 { Ok(()) } else { Err(std::io::Error::other(format!("NTSTATUS {st:#x}"))) };
    }
    let p = Handle::process(pid, PROCESS_TERMINATE).ok_or_else(err)?;
    // SAFETY: a valid process handle.
    if unsafe { TerminateProcess(p.0, 1) } == 0 { Err(err()) } else { Ok(()) }
}

/// Read `n` bytes at `addr` in process `h`.
fn read_mem(h: HANDLE, addr: usize, buf: &mut [u8]) -> bool {
    let mut got = 0usize;
    // SAFETY: buf is valid for buf.len() bytes; the address is in the other
    // process and checked by the kernel.
    unsafe { ReadProcessMemory(h, addr as *const _, buf.as_mut_ptr().cast(), buf.len(), &mut got) != 0 && got == buf.len() }
}

/// A process's current directory, from its PEB (64-bit layout:
/// PEB.ProcessParameters at 0x20, CurrentDirectory.DosPath at 0x38 of the
/// parameters). Readable for the user's own processes.
#[cfg(target_pointer_width = "64")]
pub fn cwd(pid: u32) -> Option<String> {
    let p = Handle::process(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ)?;
    let mut pbi = PROCESS_BASIC_INFORMATION::default();
    let mut ret = 0u32;
    // SAFETY: pbi is a PROCESS_BASIC_INFORMATION-sized out-buffer.
    let st = unsafe {
        NtQueryInformationProcess(
            p.0,
            ProcessBasicInformation,
            (&mut pbi as *mut PROCESS_BASIC_INFORMATION).cast(),
            std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut ret,
        )
    };
    if st != 0 || pbi.PebBaseAddress == 0 {
        return None;
    }
    let mut w = [0u8; 8];
    if !read_mem(p.0, pbi.PebBaseAddress + 0x20, &mut w) {
        return None;
    }
    // read from the process's own memory: any value, so no plain `+`
    let params = usize::from_ne_bytes(w);
    let mut us = [0u8; 16];
    if params == 0 || !read_mem(p.0, params.checked_add(0x38)?, &mut us) {
        return None;
    }
    let len = u16::from_ne_bytes([us[0], us[1]]) as usize;
    let buf = usize::from_ne_bytes(us[8..16].try_into().ok()?);
    let units = len / 2;
    if units == 0 || len > 4096 || buf == 0 {
        return None;
    }
    let mut wide = [0u16; 2048];
    // SAFETY: wide[..units] holds `units * 2` writable bytes.
    let raw = unsafe { std::slice::from_raw_parts_mut(wide.as_mut_ptr().cast::<u8>(), units * 2) };
    if !read_mem(p.0, buf, raw) {
        return None;
    }
    let mut slice = &wide[..units];
    // "C:\dev\repo\" -> "C:\dev\repo" (a drive root keeps its slash)
    if slice.len() > 3 {
        while slice.len() > 3 && slice.last() == Some(&(b'\\' as u16)) {
            slice = &slice[..slice.len() - 1];
        }
    }
    Some(String::from_utf16_lossy(slice))
}

#[cfg(not(target_pointer_width = "64"))]
pub fn cwd(_pid: u32) -> Option<String> {
    None
}
