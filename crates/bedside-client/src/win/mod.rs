//! Windows: the named pipe to the daemon and WSAPoll, from the Win32 API.
//! Everything here is crate-private except the safe types and functions
//! `transport` re-exports; raw handles and pointers never leave the crate.
pub(crate) mod ffi;
pub(crate) mod net;
pub(crate) mod pipe;

use ffi::*;
use std::os::windows::ffi::OsStrExt;

/// NUL-terminated UTF-16 for a Win32 `W` function.
pub(crate) fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// An owned kernel handle (a token, event or pipe), closed on Drop.
pub(crate) struct Handle(pub(crate) HANDLE);

// SAFETY: kernel handles may be used from any thread.
unsafe impl Send for Handle {}
// SAFETY: as above; the calls made on a shared handle are thread-safe.
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned.
        unsafe { CloseHandle(self.0) };
    }
}

/// The user SID of a process token.
fn process_sid(process: HANDLE) -> Option<String> {
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: process is a process handle; tok is an
    // out-pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut tok) } == 0 {
        return None;
    }
    token_sid(&Handle(tok))
}

fn token_sid(tok: &Handle) -> Option<String> {
    let mut buf = [0u64; 64];
    let mut n = 0u32;
    // SAFETY: buf holds 512 bytes, 8-aligned.
    if unsafe { GetTokenInformation(tok.0, TokenUser, buf.as_mut_ptr().cast(), 512, &mut n) } == 0 {
        return None;
    }
    // TOKEN_USER starts with SID_AND_ATTRIBUTES { PSID Sid; DWORD Attributes }
    // SAFETY: the SID points into buf, which still holds TOKEN_USER.
    unsafe { sid_string(buf[0] as usize as *mut std::ffi::c_void) }
}

/// This program's user as a SID string ("S-1-5-21-...").
pub(crate) fn my_sid() -> Option<String> {
    static SID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    // SAFETY: pseudo-handle of this process, no arguments.
    SID.get_or_init(|| process_sid(unsafe { GetCurrentProcess() })).clone()
}

/// A SID as text ("S-1-5-21-...").
///
/// # Safety
///
/// `sid` must point to a valid SID.
pub(crate) unsafe fn sid_string(sid: *mut std::ffi::c_void) -> Option<String> {
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: sid is valid (the caller's promise); s receives a LocalAlloc'd
    // NUL-terminated string.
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

/// Monotonic nanoseconds (the tests' clock).
#[cfg(test)]
pub(crate) fn mono_ns() -> u64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

/// CPU time of this process, kernel and user (the tests' cost figures).
#[cfg(test)]
pub(crate) fn process_cpu_ns() -> u64 {
    let (mut c, mut e, mut k, mut u) = ([0u32; 2], [0u32; 2], [0u32; 2], [0u32; 2]);
    // SAFETY: the pseudo-handle and four FILETIME out-pointers.
    unsafe { GetProcessTimes(GetCurrentProcess(), c.as_mut_ptr(), e.as_mut_ptr(), k.as_mut_ptr(), u.as_mut_ptr()) };
    let t = |f: [u32; 2]| (f[1] as u64) << 32 | f[0] as u64;
    (t(k) + t(u)) * 100
}
