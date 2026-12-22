//! Hand-declared Win32 functions and structures: only what the pipe and
//! WSAPoll need (the crate links no Windows bindings crate). Layouts are
//! the x86_64/aarch64 ones.
#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals, clippy::upper_case_acronyms, dead_code)]

use std::ffi::c_void;

pub type BOOL = i32;
pub type HANDLE = *mut c_void;
pub const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;

pub const WAIT_OBJECT_0: u32 = 0;
pub const GENERIC_READ: u32 = 0x8000_0000;
pub const OPEN_EXISTING: u32 = 3;
pub const TOKEN_QUERY: u32 = 0x0008;
pub const TokenUser: u32 = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn GetCurrentThread() -> HANDLE;
    pub fn GetNamedPipeClientProcessId(pipe: HANDLE, pid: *mut u32) -> BOOL;
    pub fn OpenProcess(access: u32, inherit: BOOL, pid: u32) -> HANDLE;
    pub fn GetLastError() -> u32;
    pub fn CloseHandle(h: HANDLE) -> BOOL;
    pub fn GetCurrentProcess() -> HANDLE;
    pub fn LocalFree(p: *mut c_void) -> *mut c_void;
    pub fn WaitForSingleObject(h: HANDLE, ms: u32) -> u32;
    pub fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut c_void, disp: u32, flags: u32, tmpl: HANDLE) -> HANDLE;
    pub fn ReadFile(h: HANDLE, buf: *mut u8, n: u32, read: *mut u32, ov: *mut c_void) -> BOOL;
    pub fn WriteFile(h: HANDLE, buf: *const u8, n: u32, written: *mut u32, ov: *mut c_void) -> BOOL;
    /// FILETIMEs as [lo, hi] pairs
    pub fn GetProcessTimes(h: HANDLE, c: *mut u32, e: *mut u32, k: *mut u32, u: *mut u32) -> BOOL;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    pub fn ImpersonateNamedPipeClient(pipe: HANDLE) -> BOOL;
    pub fn RevertToSelf() -> BOOL;
    pub fn OpenThreadToken(thread: HANDLE, access: u32, as_self: BOOL, token: *mut HANDLE) -> BOOL;
    pub fn CheckTokenMembership(token: HANDLE, sid: *mut c_void, member: *mut BOOL) -> BOOL;
    pub fn CreateWellKnownSid(kind: u32, domain: *mut c_void, sid: *mut c_void, len: *mut u32) -> BOOL;
    pub fn OpenProcessToken(h: HANDLE, access: u32, token: *mut HANDLE) -> BOOL;
    pub fn GetTokenInformation(t: HANDLE, class: u32, buf: *mut c_void, n: u32, ret: *mut u32) -> BOOL;
    pub fn ConvertSidToStringSidW(sid: *mut c_void, out: *mut *mut u16) -> BOOL;
}

// ---------------------------------------------------------------- sockets

/// WSAPOLLFD
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PollFd {
    /// the socket; negative: skipped
    pub fd: isize,
    /// the events to wait for
    pub events: i16,
    /// the events that happened
    pub revents: i16,
}

#[link(name = "ws2_32")]
unsafe extern "system" {
    pub fn WSAStartup(ver: u16, data: *mut u8) -> i32;
    pub fn WSAPoll(fds: *mut PollFd, n: u32, timeout: i32) -> i32;
}

// ---------------------------------------------------------------- named pipes

#[repr(C)]
pub struct OVERLAPPED {
    pub Internal: usize,
    pub InternalHigh: usize,
    pub Offset: u32,
    pub OffsetHigh: u32,
    pub hEvent: HANDLE,
}

#[repr(C)]
pub struct SECURITY_ATTRIBUTES {
    pub nLength: u32,
    pub lpSecurityDescriptor: *mut c_void,
    pub bInheritHandle: BOOL,
}

pub const GENERIC_WRITE: u32 = 0x4000_0000;
pub const PIPE_ACCESS_DUPLEX: u32 = 3;
pub const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
pub const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
pub const PIPE_TYPE_BYTE: u32 = 0;
pub const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
pub const PIPE_UNLIMITED_INSTANCES: u32 = 255;
pub const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
pub const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_BROKEN_PIPE: u32 = 109;
pub const ERROR_PIPE_BUSY: u32 = 231;
pub const ERROR_NO_DATA: u32 = 232;
pub const ERROR_PIPE_CONNECTED: u32 = 535;
pub const ERROR_OPERATION_ABORTED: u32 = 995;
pub const ERROR_IO_PENDING: u32 = 997;
pub const INFINITE: u32 = 0xFFFF_FFFF;
pub const SE_KERNEL_OBJECT: u32 = 6;
pub const OWNER_SECURITY_INFORMATION: u32 = 1;
pub const SDDL_REVISION_1: u32 = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max: u32,
        out_n: u32,
        in_n: u32,
        timeout: u32,
        sa: *mut SECURITY_ATTRIBUTES,
    ) -> HANDLE;
    pub fn ConnectNamedPipe(h: HANDLE, ov: *mut OVERLAPPED) -> BOOL;
    pub fn WaitNamedPipeW(name: *const u16, ms: u32) -> BOOL;
    pub fn GetOverlappedResult(h: HANDLE, ov: *mut OVERLAPPED, n: *mut u32, wait: BOOL) -> BOOL;
    pub fn CreateEventW(sa: *mut c_void, manual: BOOL, initial: BOOL, name: *const u16) -> HANDLE;
    pub fn SetEvent(h: HANDLE) -> BOOL;
    pub fn WaitForMultipleObjects(n: u32, hs: *const HANDLE, all: BOOL, ms: u32) -> u32;
    pub fn CancelIoEx(h: HANDLE, ov: *mut OVERLAPPED) -> BOOL;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    pub fn ConvertStringSecurityDescriptorToSecurityDescriptorW(s: *const u16, rev: u32, sd: *mut *mut c_void, len: *mut u32) -> BOOL;
    pub fn GetSecurityInfo(
        h: HANDLE,
        kind: u32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        sd: *mut *mut c_void,
    ) -> u32;
}
