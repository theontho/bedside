//! Processes on Windows: one NtQuerySystemInformation call lists every
//! process with its CPU times, memory, I/O and threads.
use super::ffi::*;
use super::{Handle, from_wide};

/// One process from the system process list.
#[allow(dead_code)]
pub struct WinProc {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    /// FILETIME of creation (a pid reused by another process differs)
    pub start: u64,
    /// user + kernel CPU, ns
    pub cpu_ns: u64,
    /// private working set, bytes
    pub mem: u64,
    pub rd: u64,
    pub wr: u64,
    pub threads: u32,
    pub handles: u32,
    /// 'R' a thread runs or is ready, 'T' every thread suspended, 'S' else
    pub state: char,
    /// threads running or ready to run (for the load average)
    pub runnable: u32,
}

/// Call `f` for every process; `buf` is kept between calls. False when the
/// list could not be read.
pub fn scan(buf: &mut Vec<u64>, mut f: impl FnMut(WinProc)) -> bool {
    if buf.is_empty() {
        buf.resize(64 * 1024, 0);
    }
    let mut ok = false;
    for _ in 0..5 {
        let mut ret = 0u32;
        // SAFETY: buf holds len*8 bytes, 8-aligned.
        let st = unsafe { NtQuerySystemInformation(SystemProcessInformation, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut ret) };
        if st == STATUS_INFO_LENGTH_MISMATCH {
            buf.resize(((ret as usize).max(buf.len() * 8) * 5 / 4).div_ceil(8), 0);
            continue;
        }
        ok = st == 0;
        break;
    }
    if !ok {
        return false;
    }
    let base = buf.as_ptr() as *const u8;
    let total = buf.len() * 8;
    let mut off = 0usize;
    loop {
        if off + std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>() > total {
            break;
        }
        // SAFETY: the kernel wrote a chain of entries inside buf; each is
        // 8-aligned and in bounds (checked above).
        let e = unsafe { &*(base.add(off) as *const SYSTEM_PROCESS_INFORMATION) };
        let pid = e.UniqueProcessId as u32;
        if pid != 0 {
            let name = if e.ImageName.Buffer.is_null() {
                String::new()
            } else {
                // SAFETY: ImageName points into buf, Length bytes long.
                let s = unsafe { std::slice::from_raw_parts(e.ImageName.Buffer, e.ImageName.Length as usize / 2) };
                String::from_utf16_lossy(s)
            };
            let mut state = 'S';
            let mut runnable = 0;
            let n = e.NumberOfThreads as usize;
            let tsz = std::mem::size_of::<SYSTEM_THREAD_INFORMATION>();
            let t0 = off + std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>();
            if t0 + n * tsz <= total && n > 0 {
                let mut suspended = 0;
                for k in 0..n {
                    // SAFETY: the thread array follows the entry, in bounds.
                    let t = unsafe { &*(base.add(t0 + k * tsz) as *const SYSTEM_THREAD_INFORMATION) };
                    match t.ThreadState {
                        1 | 2 | 7 => {
                            state = 'R';
                            runnable += 1;
                        }
                        5 if t.WaitReason == 5 => suspended += 1,
                        _ => {}
                    }
                }
                if state != 'R' && suspended == n {
                    state = 'T';
                }
            }
            f(WinProc {
                pid,
                ppid: e.InheritedFromUniqueProcessId as u32,
                name,
                start: e.CreateTime as u64,
                cpu_ns: (e.UserTime as u64 + e.KernelTime as u64) * 100,
                mem: e.WorkingSetPrivateSize as u64,
                rd: e.ReadTransferCount as u64,
                wr: e.WriteTransferCount as u64,
                threads: e.NumberOfThreads,
                handles: e.HandleCount,
                state,
                runnable,
            });
        }
        if e.NextEntryOffset == 0 {
            break;
        }
        off += e.NextEntryOffset as usize;
    }
    true
}

/// The account a process runs as ("dev", "SYSTEM"); None when its token
/// cannot be read.
pub fn user_of(pid: u32) -> Option<String> {
    let p = Handle::process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut buf = [0u64; 64];
    let sid = token_user(p.0, &mut buf)?;
    static NAMES: std::sync::Mutex<Vec<(Vec<u8>, String)>> = std::sync::Mutex::new(Vec::new());
    // SAFETY: sid is a valid SID inside buf.
    let len = (unsafe { GetLengthSid(sid) } as usize).min(512);
    // SAFETY: the SID is len bytes long, inside buf.
    let key = unsafe { std::slice::from_raw_parts(sid as *const u8, len) }.to_vec();
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, n)) = names.iter().find(|(k, _)| *k == key) {
        return Some(n.clone());
    }
    let mut name = [0u16; 128];
    let mut dom = [0u16; 128];
    let (mut nn, mut dn, mut use_) = (128u32, 128u32, 0u32);
    // SAFETY: sid points into buf; name and dom hold nn and dn units.
    if unsafe { LookupAccountSidW(std::ptr::null(), sid, name.as_mut_ptr(), &mut nn, dom.as_mut_ptr(), &mut dn, &mut use_) } == 0 {
        return None;
    }
    let n = from_wide(&name);
    if names.len() >= 64 {
        names.clear();
    }
    names.push((key, n.clone()));
    Some(n)
}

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
    Some(buf[0] as usize as *mut std::ffi::c_void)
}

/// This program's user as a SID string ("S-1-5-21-...").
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
