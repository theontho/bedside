//! Processes on Windows: one NtQuerySystemInformation call lists every
//! process with its CPU times, memory, I/O and threads (no per-process
//! handle needed, so other users' processes are readable too); names of
//! users and command lines are looked up only for the rows sent.
use super::ffi::*;
use super::{Handle, from_wide};
use crate::collect::winsensors::{AccountNames, PROC_BUF_INIT_WORDS, next_proc_buf_words};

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
    pub state: char,
}

/// Walk every process without allocating owned names: passes numeric fields
/// by value and the UTF-16 image name borrowed directly from `buf`.
/// Returning `false` from `f` stops walking early.
pub fn scan_raw(buf: &mut Vec<u64>, mut f: impl FnMut(WinProcRaw, &[u16]) -> bool) -> bool {
    walk::<true>(buf, |e, name, state, _, _, _| {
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
                state,
            },
            name,
        )
    })
}

/// Inspector snapshot for a single Windows process from `SystemProcessInformation`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinPidInspect {
    pub handles: u32,
    pub working_set: u64,
    pub private_ws: u64,
    pub pagefile: u64,
    pub ctx_switches: u64,
}

/// One thread of a Windows process for the `O` inspector page.
#[derive(Clone, Debug)]
pub struct WinThreadInfo {
    pub tid: u64,
    pub state: &'static str,
    pub cpu_s: f64,
    pub name: String,
}

/// Optional thread name via dynamically loaded `GetThreadDescription` (Win10 1607+).
fn thread_description(tid: u32) -> String {
    type FnGetThreadDescription = unsafe extern "system" fn(HANDLE, *mut *mut u16) -> i32;
    static FN: std::sync::OnceLock<Option<FnGetThreadDescription>> = std::sync::OnceLock::new();
    let Some(f) = *FN.get_or_init(|| {
        let k32 = super::wide("kernel32.dll");
        // SAFETY: kernel32 is permanently loaded.
        let m = unsafe { GetModuleHandleW(k32.as_ptr()) };
        if m.is_null() { None } else { unsafe { crate::sys::dlsym::<FnGetThreadDescription>(m, c"GetThreadDescription") } }
    }) else {
        return String::new();
    };
    // SAFETY: OpenThread takes a thread id and access mask.
    let h = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid) };
    if h.is_null() {
        return String::new();
    }
    let h = Handle(h);
    let mut ptr: *mut u16 = std::ptr::null_mut();
    // SAFETY: valid thread handle and out-pointer.
    let hr = unsafe { f(h.0, &mut ptr) };
    if hr < 0 || ptr.is_null() {
        return String::new();
    }
    // SAFETY: GetThreadDescription returns a LocalAlloc'd NUL-terminated UTF-16 string.
    let name = unsafe {
        let len = (0..256).take_while(|&i| *ptr.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    };
    // SAFETY: allocated by LocalAlloc per GetThreadDescription docs.
    unsafe { LocalFree(ptr.cast()) };
    name
}

/// List every thread of `pid` (up to `max_lines`) from `SystemProcessInformation`.
/// Returns `None` if `pid` is not found in the process table.
pub fn threads_of(pid: u32, max_lines: usize) -> Option<Vec<WinThreadInfo>> {
    let mut buf: Vec<u64> = Vec::new();
    buf.reserve_exact(PROC_BUF_INIT_WORDS);
    let mut ok = false;
    let mut ret = 0u32;
    for _ in 0..5 {
        let cap_bytes = (buf.capacity().saturating_mul(8)).min(u32::MAX as usize) as u32;
        ret = 0;
        // SAFETY: buf has capacity for cap_bytes bytes, 8-aligned.
        let st = unsafe { NtQuerySystemInformation(SystemProcessInformation, buf.as_mut_ptr().cast(), cap_bytes, &mut ret) };
        if st == STATUS_INFO_LENGTH_MISMATCH {
            let next_words = next_proc_buf_words(buf.capacity(), ret)?;
            buf.reserve_exact(next_words);
            continue;
        }
        ok = st == 0;
        break;
    }
    if !ok {
        return None;
    }
    let total = (ret as usize).min(buf.capacity().saturating_mul(8));
    let base = buf.as_ptr() as *const u8;
    let mut off = 0usize;
    loop {
        if off.saturating_add(std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>()) > total {
            break;
        }
        // SAFETY: entry is within the kernel buffer.
        let e = unsafe { &*(base.add(off) as *const SYSTEM_PROCESS_INFORMATION) };
        if e.UniqueProcessId as u32 == pid {
            let n = (e.NumberOfThreads as usize).min(max_lines);
            let tsz = std::mem::size_of::<SYSTEM_THREAD_INFORMATION>();
            let t0 = off + std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>();
            let mut out = Vec::with_capacity(n);
            for k in 0..n {
                if t0 + (k + 1) * tsz > total {
                    break;
                }
                // SAFETY: thread entry is in bounds.
                let t = unsafe { &*(base.add(t0 + k * tsz) as *const SYSTEM_THREAD_INFORMATION) };
                let tid = t.UniqueThread as u64;
                let state = match t.ThreadState {
                    0 => "init",
                    1 | 7 => "ready",
                    2 => "running",
                    3 => "standby",
                    4 => "ended",
                    5 if t.WaitReason == WAIT_SUSPENDED => "stopped",
                    5 if matches!(t.WaitReason, WAIT_FREE_PAGE | WAIT_PAGE_IN | WAIT_WR_FREE_PAGE | WAIT_WR_PAGE_IN | WAIT_WR_PAGE_OUT) => "disk wait",
                    5 => "waiting",
                    6 => "transition",
                    _ => "-",
                };
                let cpu_s = (t.UserTime as u64).saturating_add(t.KernelTime as u64) as f64 / 1e7;
                let name = thread_description(tid as u32);
                out.push(WinThreadInfo { tid, state, cpu_s, name });
            }
            out.sort_by_key(|t| t.tid);
            return Some(out);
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
    None
}

/// Split a double-NUL-terminated UTF-16 environment block into sorted `NAME=value` lines.
pub fn env_lines_utf16(block: &[u16], max_lines: usize) -> Vec<String> {
    let mut v: Vec<String> = block.split(|&c| c == 0).take_while(|s| !s.is_empty()).take(max_lines).map(String::from_utf16_lossy).collect();
    v.sort();
    v
}

/// Read the environment variables (`NAME=value`, sorted) of an accessible
/// Windows process (`pid`), using `std::env::vars_os()` (lossy UTF-8) for self
/// and reading the 64-bit PEB `RTL_USER_PROCESS_PARAMETERS.Environment` block
/// otherwise.
pub fn env_of(pid: u32, max_lines: usize) -> Option<Vec<String>> {
    if pid == std::process::id() {
        let mut v: Vec<String> = std::env::vars_os().take(max_lines).map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy())).collect();
        v.sort();
        return Some(v);
    }
    let proc_h = Handle::process(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
    let mut pbi = PROCESS_BASIC_INFORMATION::default();
    let mut ret = 0u32;
    // SAFETY: pbi is writable for its full size.
    if unsafe {
        NtQueryInformationProcess(
            proc_h.0,
            ProcessBasicInformation,
            (&mut pbi as *mut PROCESS_BASIC_INFORMATION).cast(),
            std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut ret,
        )
    } != 0
        || pbi.PebBaseAddress == 0
    {
        return None;
    }
    let read_usize = |addr: usize| -> Option<usize> {
        let mut val = 0usize;
        let mut got = 0usize;
        // SAFETY: val is writable for size_of::<usize>() bytes.
        let ok =
            unsafe { ReadProcessMemory(proc_h.0, addr as *const std::ffi::c_void, (&mut val as *mut usize).cast(), std::mem::size_of::<usize>(), &mut got) };
        (ok != 0 && got == std::mem::size_of::<usize>()).then_some(val)
    };
    // 64-bit PEB.ProcessParameters is at offset 0x20; RTL_USER_PROCESS_PARAMETERS.Environment at 0x80, EnvironmentSize at 0x3F0.
    let peb = pbi.PebBaseAddress;
    let params = read_usize(peb.checked_add(0x20)?)?;
    if params == 0 {
        return None;
    }
    let env_ptr = read_usize(params.checked_add(0x80)?)?;
    let env_sz = read_usize(params.checked_add(0x3F0)?).unwrap_or(0);
    if env_ptr == 0 || env_sz < 2 {
        return None;
    }
    let bytes_to_read = env_sz.min(1 << 20);
    let mut raw = vec![0u16; bytes_to_read / 2];
    let mut got = 0usize;
    // SAFETY: raw holds raw.len() * 2 writable bytes.
    let ok = unsafe { ReadProcessMemory(proc_h.0, env_ptr as *const std::ffi::c_void, raw.as_mut_ptr().cast(), raw.len() * 2, &mut got) };
    if ok == 0 || got < 2 {
        return None;
    }
    raw.truncate(got / 2);
    Some(env_lines_utf16(&raw, max_lines))
}

/// Find inspector counters for a single `pid` without allocating any process
/// names and stopping as soon as the entry is visited.
pub fn find_pid(pid: u32) -> Option<WinPidInspect> {
    let mut buf = Vec::new();
    let mut found = None;
    walk::<false>(&mut buf, |e, _, _, _, _, ctx| {
        if e.UniqueProcessId as u32 == pid {
            found = Some(WinPidInspect {
                handles: e.HandleCount,
                working_set: e.WorkingSetSize as u64,
                private_ws: e.WorkingSetPrivateSize as u64,
                pagefile: e.PagefileUsage as u64,
                ctx_switches: ctx,
            });
            return false;
        }
        true
    });
    found
}

/// Enumerate active Win32 services and map each hosting `dwProcessId` to a
/// compact `"svc:..."` label (e.g. `svchost.exe` attribution). Returns
/// `Err(win32_error)` when `OpenSCManagerW` or `EnumServicesStatusExW` fails
/// (for example `ERROR_ACCESS_DENIED` = 5 in a non-interactive S4U session).
pub fn service_pids() -> Result<std::collections::HashMap<u32, String>, u32> {
    struct ScmHandle(HANDLE);
    impl Drop for ScmHandle {
        fn drop(&mut self) {
            // SAFETY: non-null SCM handle from OpenSCManagerW.
            unsafe { CloseServiceHandle(self.0) };
        }
    }
    // SAFETY: local machine, active database, read-only enumerate access.
    let raw_scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ENUMERATE_SERVICE) };
    if raw_scm.is_null() {
        // SAFETY: no arguments.
        return Err(unsafe { GetLastError() });
    }
    let scm = ScmHandle(raw_scm);
    let mut buf = vec![0u8; 64 * 1024];
    let mut resume = 0u32;
    let mut by_pid: std::collections::HashMap<u32, Vec<String>> = std::collections::HashMap::new();
    for _ in 0..8 {
        let mut needed = 0u32;
        let mut count = 0u32;
        // SAFETY: buf is writable for buf.len() bytes; valid out-pointers.
        let ok = unsafe {
            EnumServicesStatusExW(
                scm.0,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_ACTIVE,
                buf.as_mut_ptr(),
                buf.len().min(u32::MAX as usize) as u32,
                &mut needed,
                &mut count,
                &mut resume,
                std::ptr::null(),
            )
        };
        let err = if ok != 0 { 0 } else { unsafe { GetLastError() } };
        if ok != 0 || err == ERROR_MORE_DATA {
            let entry_sz = std::mem::size_of::<ENUM_SERVICE_STATUS_PROCESSW>();
            let n = (count as usize).min(buf.len() / entry_sz);
            let base = buf.as_ptr() as usize;
            let end = base.saturating_add(buf.len());
            for k in 0..n {
                // SAFETY: k < n guarantees entry is within buf; aligned to 8 via Vec<u8>? No,
                // read_unaligned avoids any alignment assumption on Vec<u8>.
                let ent = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(k * entry_sz).cast::<ENUM_SERVICE_STATUS_PROCESSW>()) };
                let pid = ent.ServiceStatusProcess.dwProcessId;
                if pid == 0 || ent.lpServiceName.is_null() {
                    continue;
                }
                let sp = ent.lpServiceName as usize;
                if sp >= base && sp + 2 <= end && (sp & 1) == 0 {
                    let max_units = (end - sp) / 2;
                    // SAFETY: lpServiceName points to a NUL-terminated UTF-16 string inside buf.
                    let slice = unsafe { std::slice::from_raw_parts(ent.lpServiceName, max_units) };
                    let name = from_wide(slice);
                    if !name.is_empty() {
                        by_pid.entry(pid).or_default().push(name);
                    }
                }
            }
            if ok != 0 {
                break;
            }
            if needed > 0 && (needed as usize) <= 4 * 1024 * 1024 && (needed as usize) > buf.len() {
                buf.resize(needed as usize, 0);
            }
            continue;
        }
        return Err(err);
    }
    let mut out = std::collections::HashMap::with_capacity(by_pid.len());
    for (pid, names) in by_pid {
        if let Some(lbl) = crate::collect::winsensors::format_win_services(names) {
            out.insert(pid, lbl);
        }
    }
    Ok(out)
}

/// Like `scan` with only the image name (UTF-16, borrowed from `buf`), the
/// threads running or ready to run (for the load average), the threads
/// blocked on paging/memory I/O (`procs.blk`), and the process's working set
/// in bytes (used to read the `"Memory Compression"` process with zero extra
/// syscalls). The calling thread, always running here, is not counted.
pub fn scan_brief(buf: &mut Vec<u64>, mut f: impl FnMut(&[u16], u32, u32, u64)) -> bool {
    walk::<false>(buf, |e, name, _, runnable, blocked, _| {
        f(name, runnable, blocked, e.WorkingSetSize as u64);
        true
    })
}

/// Architecture / Prism emulation label for `pid` via `IsWow64Process2`
/// (`"ARM64"`, `"x64 (Prism)"`, `"x86 (Prism)"`, `"x64"`, `"x86"`).
/// Returns `None` if the process cannot be opened or the API is absent.
pub fn arch_of(pid: u32) -> Option<&'static str> {
    type FnIsWow64Process2 = unsafe extern "system" fn(HANDLE, *mut u16, *mut u16) -> BOOL;
    static FN: std::sync::OnceLock<Option<FnIsWow64Process2>> = std::sync::OnceLock::new();
    let f = (*FN.get_or_init(|| {
        let k32 = super::wide("kernel32.dll");
        // SAFETY: NUL-terminated kernel32 module name; kernel32 is permanently loaded.
        let m = unsafe { GetModuleHandleW(k32.as_ptr()) };
        if m.is_null() {
            return None;
        }
        // SAFETY: IsWow64Process2 signature matches wow64apiset.h.
        unsafe { crate::sys::dlsym::<FnIsWow64Process2>(m, c"IsWow64Process2") }
    }))?;
    let p = Handle::process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let (mut proc_m, mut native_m) = (0u16, 0u16);
    // SAFETY: valid process handle and writable u16 out-pointers.
    if unsafe { f(p.0, &mut proc_m, &mut native_m) } == 0 {
        return None;
    }
    crate::collect::winsensors::win_arch_label(proc_m, native_m)
}

/// Every process entry with its image name, state (when `NEED_STATE`),
/// runnable threads, and paging-blocked threads. Reuses `buf`'s capacity
/// without zero-filling and bounds the walk strictly by the kernel's `ret`.
fn walk<const NEED_STATE: bool>(buf: &mut Vec<u64>, mut f: impl FnMut(&SYSTEM_PROCESS_INFORMATION, &[u16], char, u32, u32, u64) -> bool) -> bool {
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
    // SAFETY: no arguments.
    let this_thread = unsafe { GetCurrentThreadId() } as usize;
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
            let mut ctx_switches = 0u64;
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
                    ctx_switches = ctx_switches.saturating_add(u64::from(t.ContextSwitches));
                    match t.ThreadState {
                        // ready, running, deferred ready (standby threads sit
                        // there steadily on an idle machine: not counted)
                        1 | 2 | 7 => {
                            if NEED_STATE {
                                state = 'R';
                            }
                            runnable += u32::from(t.UniqueThread as usize != this_thread);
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
            if !f(e, name, state, runnable, blocked, ctx_switches) {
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
    static NAMES: std::sync::Mutex<AccountNames> = std::sync::Mutex::new(AccountNames::new());
    // SAFETY: sid is a valid SID inside buf.
    let len = (unsafe { GetLengthSid(sid) } as usize).min(512);
    // SAFETY: the SID is len bytes long, inside buf.
    let key = unsafe { std::slice::from_raw_parts(sid as *const u8, len) };
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    names.get(key, super::mono_ns(), || {
        let mut name = [0u16; 128];
        let mut dom = [0u16; 128];
        let (mut nn, mut dn, mut use_) = (128u32, 128u32, 0u32);
        // SAFETY: sid points into buf; name and dom hold nn and dn units.
        if unsafe { LookupAccountSidW(std::ptr::null(), sid, name.as_mut_ptr(), &mut nn, dom.as_mut_ptr(), &mut dn, &mut use_) } == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&name[..(nn as usize).min(name.len())]))
    })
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

/// The user SID string (`"S-1-5-21-..."`) of process `pid`.
pub fn sid_of(pid: u32) -> Option<String> {
    let p = Handle::process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut buf = [0u64; 64];
    sid_string(token_user(p.0, &mut buf)?)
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

/// When process `pid` started (None: gone or unreadable).
pub fn start_of(pid: u32) -> Option<u64> {
    let p = Handle::process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let (mut c, mut e, mut k, mut u) = Default::default();
    // SAFETY: a valid process handle and valid out-pointers.
    (unsafe { GetProcessTimes(p.0, &mut c, &mut e, &mut k, &mut u) } != 0).then(|| c.u64())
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
