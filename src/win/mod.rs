//! Windows support: what libc gives the Unix builds (sockets, polling,
//! console modes, clocks), from the Win32 API.
pub mod console;
pub mod ffi;
pub mod net;
pub mod procs;
pub mod service;

use ffi::*;
use std::os::windows::ffi::OsStrExt;

/// NUL-terminated UTF-16 for a Win32 `W` function.
pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// UTF-16 (up to the first NUL) as a String.
pub fn from_wide(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

/// QueryPerformanceCounter in nanoseconds (time since boot).
pub fn mono_ns() -> u64 {
    static FREQ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let f = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid out-pointer.
        unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1)
    });
    let mut c = 0i64;
    // SAFETY: valid out-pointer.
    unsafe { QueryPerformanceCounter(&mut c) };
    (c as u128 * 1_000_000_000 / f as u128) as u64
}

pub fn awake_ns() -> u64 {
    let mut awake = 0;
    // SAFETY: a valid out-pointer. Unbiased interrupt time excludes sleep.
    if unsafe { QueryUnbiasedInterruptTime(&mut awake) } != 0 { awake.saturating_mul(100) } else { mono_ns() }
}

/// Time suspended since boot, in nanoseconds: GetTickCount64 goes on in
/// suspend, the unbiased interrupt time (100 ns units) does not.
pub fn asleep_ns() -> u64 {
    let mut awake = 0u64;
    // SAFETY: valid out-pointer.
    let (all, ok) = unsafe { (GetTickCount64(), QueryUnbiasedInterruptTime(&mut awake)) };
    if ok == 0 { 0 } else { all.saturating_mul(1_000_000).saturating_sub(awake.saturating_mul(100)) }
}

/// CPU time (user + kernel) of the calling thread in ns. Windows charges thread times a whole clock
/// tick (15.6 ms) at a time, so short spans read 0: count CPU cycles
/// instead, in the time-stamp counter's units, and convert.
#[cfg(test)]
pub fn thread_cpu_ns() -> u64 {
    let mut c = 0u64;
    // SAFETY: the pseudo-handle and an out-pointer.
    if unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut c) } == 0 {
        let (mut a, mut b, mut k, mut u) = Default::default();
        // SAFETY: the pseudo-handle and four valid out-pointers.
        unsafe { GetThreadTimes(GetCurrentThread(), &mut a, &mut b, &mut k, &mut u) };
        return (k.u64() + u.u64()) * 100;
    }
    cycles_to_ns(c)
}

/// CPU time of this process, in cycles converted as for `thread_cpu_ns`.
/// Falls back to `GetProcessTimes` (15.6 ms ticks) only if `QueryProcessCycleTime` fails.
pub fn process_cpu_ns() -> u64 {
    let mut c = 0u64;
    // SAFETY: the pseudo-handle and an out-pointer.
    if unsafe { QueryProcessCycleTime(GetCurrentProcess(), &mut c) } == 0 {
        return (rusage().0 as u64).saturating_mul(1000);
    }
    cycles_to_ns(c)
}

/// Cycle counts tick with the time-stamp counter; its rate, measured once
/// against the monotonic clock over 20 ms (a sleep: the counter runs on).
fn cycles_to_ns(c: u64) -> u64 {
    static PER_NS: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    let per_ns = *PER_NS.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: rdtsc has no preconditions on x86_64.
            let (t0, c0) = (mono_ns(), unsafe { std::arch::x86_64::_rdtsc() });
            std::thread::sleep(std::time::Duration::from_millis(20));
            // SAFETY: as above.
            let (t1, c1) = (mono_ns(), unsafe { std::arch::x86_64::_rdtsc() });
            ((c1 - c0) as f64 / (t1 - t0).max(1) as f64).max(0.1)
        }
        // elsewhere (ARM64) the thread's own cycle count against the clock
        // while it spins: QueryThreadCycleTime counts the core's cycles,
        // about 4 per ns on a Snapdragon X, not 1
        #[cfg(not(target_arch = "x86_64"))]
        {
            let cycles = || {
                let mut c = 0u64;
                // SAFETY: the pseudo-handle and an out-pointer.
                unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut c) };
                c
            };
            let mut best = 0f64;
            // the fastest of a few spins: a preempted one counts fewer cycles
            for _ in 0..3 {
                let (t0, c0) = (mono_ns(), cycles());
                while mono_ns() - t0 < 5_000_000 {
                    std::hint::spin_loop();
                }
                let (t1, c1) = (mono_ns(), cycles());
                best = best.max(c1.saturating_sub(c0) as f64 / (t1 - t0).max(1) as f64);
            }
            best.max(0.1)
        }
    });
    (c as f64 / per_ns) as u64
}

/// (user+kernel CPU microseconds, peak working set KiB) of this process.
pub fn rusage() -> (i64, i64) {
    let (mut a, mut b, mut k, mut u) = Default::default();
    let mut m = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    // SAFETY: the pseudo-handle and valid out-pointers of the right sizes.
    unsafe {
        GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u);
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut m, m.cb);
    }
    (((k.u64() + u.u64()) / 10) as i64, (m.PeakWorkingSetSize / 1024) as i64)
}

pub fn hostname() -> String {
    let mut buf = [0u16; 256];
    let mut n = buf.len() as u32;
    // SAFETY: buf holds n UTF-16 units.
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut n) } == 0 {
        return std::env::var("COMPUTERNAME").map(|s| s.to_lowercase()).unwrap_or_else(|_| "localhost".into());
    }
    from_wide(&buf[..n as usize])
}

/// Query `GetIpAddrTable` using a 1 KiB stack buffer first (1 syscall, 0 heap
/// allocations on typical hosts), falling back to a heap buffer only on
/// `ERROR_INSUFFICIENT_BUFFER`.
fn with_ip_addr_table<T>(f: impl FnOnce(&[MIB_IPADDRROW]) -> T) -> Option<T> {
    let mut stack = [0u64; 128];
    let mut n = (stack.len() * std::mem::size_of::<u64>()) as u32;
    // SAFETY: stack holds `n` bytes, 8-aligned.
    let rc = unsafe { GetIpAddrTable(stack.as_mut_ptr().cast(), &mut n, 0) };
    let mut heap: Vec<u64> = Vec::new();
    let (ptr, cap) = if rc == 0 {
        (stack.as_ptr() as *const u8, stack.len() * std::mem::size_of::<u64>())
    } else if rc == ERROR_INSUFFICIENT_BUFFER && n > 4 {
        let words = (n as usize).div_ceil(std::mem::size_of::<u64>()) + 8;
        heap.resize(words, 0u64);
        let heap_bytes = heap.len() * std::mem::size_of::<u64>();
        let mut cap_u32 = heap_bytes as u32;
        // SAFETY: heap holds `cap_u32` bytes, 8-aligned.
        if unsafe { GetIpAddrTable(heap.as_mut_ptr().cast(), &mut cap_u32, 0) } != 0 {
            return None;
        }
        (heap.as_ptr() as *const u8, heap_bytes)
    } else {
        return None;
    };
    // SAFETY: MIB_IPADDRTABLE starts with a u32 count, followed by rows.
    let count = unsafe { *(ptr as *const u32) } as usize;
    let max_rows = cap.saturating_sub(4) / std::mem::size_of::<MIB_IPADDRROW>();
    let rows = unsafe { std::slice::from_raw_parts(ptr.add(4) as *const MIB_IPADDRROW, count.min(max_rows)) };
    Some(f(rows))
}

/// Every IPv4 address of this machine as (interface index, dotted text).
pub fn ipv4_addrs() -> Vec<(String, String)> {
    with_ip_addr_table(|rows| {
        rows.iter()
            .map(|r| {
                let a = r.dwAddr.to_ne_bytes();
                (r.dwIndex.to_string(), format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]))
            })
            .collect()
    })
    .unwrap_or_default()
}

/// A string value under HKEY_LOCAL_MACHINE.
pub fn reg_string(key: &str, value: &str) -> Option<String> {
    let (k, v) = (wide(key), wide(value));
    let mut buf = [0u16; 512];
    let mut n = (buf.len() * 2) as u32;
    // SAFETY: buf holds n bytes; the key and value names are NUL-terminated.
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut n) };
    if r != 0 {
        return None;
    }
    Some(from_wide(&buf).trim().to_string())
}

/// Read ACPI DSDT and SSDT binary firmware tables from
/// `HKLM\HARDWARE\ACPI\{DSDT,SSDT}` (readable without administrator rights).
/// Bounded by depth, table count, and per-table size.
pub fn read_acpi_tables() -> Vec<Vec<u8>> {
    struct RegKey(HKEY);
    impl Drop for RegKey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: owned HKEY from RegOpenKeyExW.
                unsafe { RegCloseKey(self.0) };
            }
        }
    }
    const MAX_TABLES: usize = 16;
    const MAX_TABLE_BYTES: usize = 4 * 1024 * 1024;
    fn walk(key: HKEY, depth: usize, out: &mut Vec<Vec<u8>>) {
        if depth > 4 || out.len() >= MAX_TABLES {
            return;
        }
        // Check REG_BINARY values at this leaf key.
        let mut vname = [0u16; 128];
        for idx in 0..16u32 {
            if out.len() >= MAX_TABLES {
                return;
            }
            let mut vlen = vname.len() as u32;
            let mut ty = 0u32;
            let mut dlen = 0u32;
            // SAFETY: valid HKEY and out-pointers; null data queries size.
            let rc = unsafe { RegEnumValueW(key, idx, vname.as_mut_ptr(), &mut vlen, std::ptr::null_mut(), &mut ty, std::ptr::null_mut(), &mut dlen) };
            if rc != 0 {
                break;
            }
            if ty == REG_BINARY && (36..=MAX_TABLE_BYTES).contains(&(dlen as usize)) {
                let mut buf = vec![0u8; dlen as usize];
                let mut vlen2 = vname.len() as u32;
                let mut dlen2 = dlen;
                // SAFETY: buf holds dlen2 writable bytes.
                let rc2 = unsafe { RegEnumValueW(key, idx, vname.as_mut_ptr(), &mut vlen2, std::ptr::null_mut(), &mut ty, buf.as_mut_ptr(), &mut dlen2) };
                if rc2 == 0 {
                    buf.truncate((dlen2 as usize).min(buf.len()));
                    out.push(buf);
                }
            }
        }
        // Recurse into subkeys (OEM / TableId / Revision).
        let mut sname = [0u16; 128];
        for idx in 0..32u32 {
            if out.len() >= MAX_TABLES {
                return;
            }
            let mut slen = sname.len() as u32;
            // SAFETY: valid HKEY and writable subkey name buffer.
            let rc = unsafe {
                RegEnumKeyExW(key, idx, sname.as_mut_ptr(), &mut slen, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
            };
            if rc != 0 {
                break;
            }
            let n = (slen as usize).min(sname.len().saturating_sub(1));
            sname[n] = 0;
            let mut sub: HKEY = std::ptr::null_mut();
            // SAFETY: sname is NUL-terminated.
            if unsafe { RegOpenKeyExW(key, sname.as_ptr(), 0, KEY_READ, &mut sub) } == 0 && !sub.is_null() {
                let sub = RegKey(sub);
                walk(sub.0, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    for root in [r"HARDWARE\ACPI\DSDT", r"HARDWARE\ACPI\SSDT"] {
        let w = wide(root);
        let mut h: HKEY = std::ptr::null_mut();
        // SAFETY: w is NUL-terminated.
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, w.as_ptr(), 0, KEY_READ, &mut h) } == 0 && !h.is_null() {
            let h = RegKey(h);
            walk(h.0, 0, &mut out);
        }
    }
    out
}

/// Opt this background process into Windows 11 Efficiency Mode (EcoQoS) so
/// hybrid x86 and ARM64 (Snapdragon X / X2) schedulers keep periodic 1 Hz
/// ticks on efficiency cores instead of waking Prime/Performance cores.
/// Silently ignored on older Windows builds that lack `SetProcessInformation`
/// or `ProcessPowerThrottling`.
pub fn enable_efficiency_mode() {
    type FnSetProcessInformation = unsafe extern "system" fn(HANDLE, u32, *mut std::ffi::c_void, u32) -> BOOL;
    let k32 = wide("kernel32.dll");
    // SAFETY: kernel32 is permanently loaded in every Win32 process.
    let m = unsafe { GetModuleHandleW(k32.as_ptr()) };
    if m.is_null() {
        return;
    }
    // SAFETY: SetProcessInformation matches processthreadsapi.h.
    let Some(f) = (unsafe { crate::sys::dlsym::<FnSetProcessInformation>(m, c"SetProcessInformation") }) else {
        return;
    };
    let mut state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    };
    // SAFETY: pseudo-handle and valid PROCESS_POWER_THROTTLING_STATE struct.
    unsafe {
        let _ = f(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&mut state as *mut PROCESS_POWER_THROTTLING_STATE).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

/// An owned kernel handle (a process, token, file, event or pipe), closed on Drop.
pub struct Handle(pub HANDLE);

// SAFETY: kernel handles may be used from any thread.
unsafe impl Send for Handle {}
// SAFETY: as above; the calls made on a shared handle are thread-safe.
unsafe impl Sync for Handle {}

impl Handle {
    /// Open process `pid` with `access`.
    pub fn process(pid: u32, access: u32) -> Option<Handle> {
        // SAFETY: OpenProcess has no memory arguments.
        let h = unsafe { OpenProcess(access, 0, pid) };
        (!h.is_null()).then_some(Handle(h))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned.
        unsafe { CloseHandle(self.0) };
    }
}

/// A process's command line (Windows 8.1 and later; needs only limited
/// query access, so it works for most processes of other users too).
pub fn command_line(pid: u32, scratch: &mut Vec<u64>) -> Option<String> {
    let p = Handle::process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    scratch.clear();
    if scratch.capacity() < 512 {
        scratch.reserve_exact(512);
    }
    for _ in 0..3 {
        let mut ret = 0u32;
        let bytes = (scratch.capacity().saturating_mul(8)).min(u32::MAX as usize) as u32;
        // SAFETY: scratch holds `bytes` writable bytes, 8-aligned.
        let st = unsafe { NtQueryInformationProcess(p.0, ProcessCommandLineInformation, scratch.as_mut_ptr().cast(), bytes, &mut ret) };
        if st == STATUS_INFO_LENGTH_MISMATCH || (st as u32 == 0x8000_0005) || (st as u32 == 0xC000_0023) {
            let need = (ret as usize).div_ceil(8).saturating_add(8).max(scratch.capacity().saturating_mul(2));
            if need > 64 * 1024 {
                return None;
            }
            scratch.reserve_exact(need);
            continue;
        }
        if st != 0 || (ret as usize) < std::mem::size_of::<UNICODE_STRING>() {
            return None;
        }
        let valid = (ret as usize).min(scratch.capacity().saturating_mul(8));
        // SAFETY: the kernel wrote `valid` bytes starting with a UNICODE_STRING.
        let us = unsafe { &*(scratch.as_ptr() as *const UNICODE_STRING) };
        if us.Buffer.is_null() || us.Length < 2 {
            return Some(String::new());
        }
        let base = scratch.as_ptr() as usize;
        let ptr = us.Buffer as usize;
        let len = us.Length as usize;
        if (ptr & 1) != 0 || ptr < base || ptr.saturating_add(len) > base.saturating_add(valid) {
            return None;
        }
        let s = unsafe { std::slice::from_raw_parts(us.Buffer, len / 2) };
        return Some(String::from_utf16_lossy(s));
    }
    None
}

/// Windows FILETIME (100 ns since 1601) to Unix seconds.
pub fn filetime_unix(ft: u64) -> i64 {
    (ft / 10_000_000) as i64 - 11_644_473_600
}

/// Non-owning wrapper around a Win32 standard handle (`STD_INPUT_HANDLE` or
/// `STD_OUTPUT_HANDLE`) using raw `ReadFile` / `WriteFile` so binary wire
/// frames pass through without CRT CRLF/Ctrl-Z translation or console UTF-8
/// decoding.
pub struct RawStdHandle(HANDLE);

// SAFETY: Win32 kernel handles are process-wide and may be used from another
// thread; `RawStdHandle` is used exclusively by one reader or writer thread.
unsafe impl Send for RawStdHandle {}

impl std::io::Read for RawStdHandle {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut n = 0u32;
        let len = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: `self.0` is a valid standard handle and `buf` holds `len` bytes.
        if unsafe { ReadFile(self.0, buf.as_mut_ptr(), len, &mut n, std::ptr::null_mut()) } == 0 {
            let e = std::io::Error::last_os_error();
            if matches!(e.raw_os_error(), Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)) {
                return Ok(0);
            }
            return Err(e);
        }
        Ok(n as usize)
    }
}

impl std::io::Write for RawStdHandle {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut n = 0u32;
        let len = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: `self.0` is a valid standard handle and `buf` holds `len` bytes.
        if unsafe { WriteFile(self.0, buf.as_ptr(), len, &mut n, std::ptr::null_mut()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Switch CRT stdin/stdout (fds 0 and 1) to `_O_BINARY` and return raw Win32
/// handles for `bedside connect --stdio`.
pub fn raw_stdio() -> std::io::Result<(RawStdHandle, RawStdHandle)> {
    // SAFETY: `_setmode` on fds 0 and 1 with `_O_BINARY` is always memory-safe
    // (returns -1 if a descriptor is invalid, which is harmless because reads
    // and writes below use raw Win32 handles directly).
    unsafe {
        let _ = _setmode(0, _O_BINARY);
        let _ = _setmode(1, _O_BINARY);
    }
    let get = |which: u32, name: &str| -> std::io::Result<RawStdHandle> {
        // SAFETY: `GetStdHandle` has no memory arguments.
        let h = unsafe { GetStdHandle(which) };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, format!("no {name} handle")));
        }
        Ok(RawStdHandle(h))
    };
    Ok((get(STD_INPUT_HANDLE, "stdin")?, get(STD_OUTPUT_HANDLE, "stdout")?))
}
