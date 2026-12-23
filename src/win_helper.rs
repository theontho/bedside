//! Optional Windows privileged read-only PerfLib V2 helper
//! (`bedside win-helper`), designed to run as an opt-in `LocalSystem` Windows
//! Service (`bedside-helper`) alongside the unprivileged `bedside` user daemon
//! or standalone TUI (same narrow pattern as macOS's `bedside macos-helper`
//! and Linux's `bedside-rapl`).
//!
//! Windows denies `PerfLib V2` (`PerfAddCounters` -> `ERROR_ACCESS_DENIED`)
//! to non-interactive standard logons (such as the default per-user S4U
//! Scheduled Task, SSH, or Rex sessions) unless the account is in
//! `Performance Monitor Users` or elevated. When `bedside-helper` is running,
//! it listens on `\\.\pipe\bedside-win-helper` (`PIPE_REJECT_REMOTE_CLIENTS`,
//! local `Authenticated Users` read/write) and serves narrow
//! read-only queries:
//! - `V\n` -> version check (`[0, HELPER_VERSION]`)
//! - `C\n`, `H\n` -> optional CPU power capabilities and cached snapshot
//! - `R\n` -> raw PerfLib V2 `RATES` buffer (Energy Meter + Actual Frequency)
//! - `Z\n` -> raw PerfLib V2 `ZONES` buffer (ACPI Thermal Zones)
//! - `S\n` -> active Windows service PID map (`pid\tsvc:Name1,Name2\n`) for
//!   `svchost.exe` attribution in non-interactive S4U sessions
//! - `d\n`, `D\n` -> cached read-only SATA SMART health & temperatures for fixed
//!   ATA/SATA drives (`d\n`: SSDs only, 60 s cache; `D\n`: also rotational
//!   HDDs, 30 min cache)
//!
//! Returning the raw PerfLib V2 buffer keeps the helper stateless across
//! multiple concurrent clients (daemon, standalone TUI, `bench-sample`): each
//! client maintains its own delta baselines via [`crate::collect::winperf`].
//! The client verifies the pipe is owned by `SYSTEM` or `Administrators`
//! before sending anything, and falls back silently when the helper is absent.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::collect::smart_raw::SmartHealth;
#[cfg(any(windows, test))]
use crate::collect::winperf::Counter;
use std::io;

#[cfg(all(windows, target_arch = "x86_64"))]
mod pawnio;
pub(crate) mod power;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) use pawnio::check_install;

pub const DEFAULT_PIPE: &str = r"\\.\pipe\bedside-win-helper";
pub const HELPER_VERSION: u8 = 3;
pub const MAX_RESP: usize = 1024 * 1024;
pub const MAX_SMART_RESP: usize = 64 * 1024;
const MAX_SMART_DRIVES: usize = 64;
const MAX_ORDER: usize = 8;

/// Resolve the helper pipe path (`BEDSIDE_WIN_HELPER_PIPE` or [`DEFAULT_PIPE`]).
pub fn pipe_path() -> String {
    crate::sys::getenv("BEDSIDE_WIN_HELPER_PIPE").filter(|s| !s.is_empty()).unwrap_or_else(|| DEFAULT_PIPE.to_string())
}

#[cfg(any(windows, test))]
pub fn counter_to_u8(c: Counter) -> u8 {
    match c {
        Counter::Temperature => 0,
        Counter::Energy => 1,
        Counter::Time => 2,
        Counter::Frequency => 3,
        Counter::Base => 4,
        Counter::PassiveLimit => 5,
        Counter::ThrottleReason => 6,
        Counter::PowerMeter => 7,
    }
}

#[cfg(any(windows, test))]
pub fn u8_to_counter(b: u8) -> Option<Counter> {
    match b {
        0 => Some(Counter::Temperature),
        1 => Some(Counter::Energy),
        2 => Some(Counter::Time),
        3 => Some(Counter::Frequency),
        4 => Some(Counter::Base),
        5 => Some(Counter::PassiveLimit),
        6 => Some(Counter::ThrottleReason),
        7 => Some(Counter::PowerMeter),
        _ => None,
    }
}

/// Encode a `V` (version) reply: `[0, HELPER_VERSION]`.
#[cfg(any(windows, test))]
pub fn encode_version() -> [u8; 2] {
    [0, HELPER_VERSION]
}

/// True when `buf` is a matching version reply.
#[cfg(any(windows, test))]
pub fn decode_version(buf: [u8; 2]) -> bool {
    buf[0] == 0 && buf[1] == HELPER_VERSION
}

/// Encode an `R` or `Z` reply into `out`:
/// `status (u8)`, `order_len (u8)`, `order[order_len]`, `data_len (u32 LE)`, `data[data_len]`.
#[cfg(any(windows, test))]
pub fn encode_query(out: &mut Vec<u8>, order: &[Counter], data: &[u8]) {
    out.clear();
    if order.is_empty() || order.len() > MAX_ORDER || data.is_empty() || data.len() > MAX_RESP {
        out.extend_from_slice(&[1, 0, 0, 0, 0, 0]);
        return;
    }
    out.reserve(6 + order.len() + data.len());
    out.push(0);
    out.push(order.len() as u8);
    for &c in order {
        out.push(counter_to_u8(c));
    }
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

/// Decode the header prefix (`[status, order_len]`) and body of a query reply.
/// Returns `Ok(true)` when data was populated, `Ok(false)` when unavailable
/// (`status != 0`), or `Err` on malformed framing.
#[cfg(test)]
pub fn decode_query_slice(bytes: &[u8], order_out: &mut Vec<Counter>, data_out: &mut Vec<u8>) -> io::Result<bool> {
    order_out.clear();
    data_out.clear();
    if bytes.len() < 6 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short win-helper reply"));
    }
    let status = bytes[0];
    let olen = bytes[1] as usize;
    if olen > MAX_ORDER || bytes.len() < 2 + olen + 4 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad win-helper order"));
    }
    for &b in &bytes[2..2 + olen] {
        let Some(c) = u8_to_counter(b) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown win-helper counter"));
        };
        order_out.push(c);
    }
    let dlen = u32::from_le_bytes(bytes[2 + olen..6 + olen].try_into().unwrap()) as usize;
    if dlen > MAX_RESP || bytes.len() < 6 + olen + dlen {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad win-helper payload length"));
    }
    if status != 0 || olen == 0 || dlen == 0 {
        return Ok(false);
    }
    data_out.extend_from_slice(&bytes[6 + olen..6 + olen + dlen]);
    Ok(true)
}

/// Encode an `S` (service PID map) reply into `out`:
/// `status (u8)`, `len (u32 LE)`, `utf8 ("pid\tlabel\n"...)`.
#[cfg(any(windows, test))]
pub fn encode_services(out: &mut Vec<u8>, map: Option<&std::collections::HashMap<u32, String>>) {
    use std::fmt::Write as _;
    out.clear();
    let Some(map) = map else {
        out.extend_from_slice(&[1, 0, 0, 0, 0]);
        return;
    };
    let mut text = String::new();
    for (&pid, label) in map {
        if pid == 0 || label.is_empty() {
            continue;
        }
        let line_len = 12 + label.len();
        if text.len() + line_len > MAX_RESP {
            break;
        }
        let _ = writeln!(text, "{pid}\t{label}");
    }
    let bytes = text.as_bytes();
    out.reserve(5 + bytes.len());
    out.push(0);
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Parse the UTF-8 body of an `S` (service PID map) reply.
#[cfg(any(windows, test))]
pub fn decode_services_body(body: &[u8]) -> std::collections::HashMap<u32, String> {
    let mut out = std::collections::HashMap::new();
    let Ok(text) = std::str::from_utf8(body) else { return out };
    for line in text.lines() {
        let Some((pid_s, lbl)) = line.split_once('\t') else { continue };
        let Ok(pid) = pid_s.parse::<u32>() else { continue };
        if pid != 0 && !lbl.is_empty() {
            out.insert(pid, lbl.to_string());
        }
    }
    out
}

fn valid_smart_dev(dev: &str) -> bool {
    !dev.is_empty()
        && dev.len() <= 32
        && dev.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && !dev.contains("..")
        && dev.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Encode a `d`/`D` (SATA SMART) reply into `out`:
/// `status (u8)`, `len (u32 LE)`, `utf8 ("dev\thealthy\tcrit_hex\ttemp_c\twear\tspare\thours\terrors\trotational\n"...)`.
pub fn encode_smart(out: &mut Vec<u8>, items: Option<&[(SmartHealth, bool)]>) {
    use std::fmt::Write as _;
    out.clear();
    let Some(items) = items else {
        out.extend_from_slice(&[1, 0, 0, 0, 0]);
        return;
    };
    let mut text = String::new();
    let mut written = 0usize;
    for (sh, rot) in items {
        if written >= MAX_SMART_DRIVES || !valid_smart_dev(&sh.dev) {
            continue;
        }
        let start = text.len();
        let ok = u8::from(sh.healthy);
        let rot_b = u8::from(*rot);
        let _ = write!(text, "{}\t{ok}\t{:02x}", sh.dev, sh.critical_warning);
        match sh.temp_c.filter(|&t| t != 0 && (-40..=150).contains(&t)) {
            Some(t) => {
                let _ = write!(text, "\t{t}");
            }
            None => text.push_str("\t-"),
        }
        match sh.wear_pct {
            Some(v) => {
                let _ = write!(text, "\t{v}");
            }
            None => text.push_str("\t-"),
        }
        match sh.avail_spare.map(|v| v.min(100)) {
            Some(v) => {
                let _ = write!(text, "\t{v}");
            }
            None => text.push_str("\t-"),
        }
        match sh.power_on_hours {
            Some(v) => {
                let _ = write!(text, "\t{v}");
            }
            None => text.push_str("\t-"),
        }
        match sh.media_errors {
            Some(v) => {
                let _ = write!(text, "\t{v}");
            }
            None => text.push_str("\t-"),
        }
        let _ = writeln!(text, "\t{rot_b}");
        if text.len() > MAX_SMART_RESP {
            text.truncate(start);
            break;
        }
        written += 1;
    }
    let bytes = text.as_bytes();
    out.reserve(5 + bytes.len());
    out.push(0);
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Parse the UTF-8 body of a `d`/`D` (SATA SMART) reply.
/// Returns `None` on malformed UTF-8, invalid fields, or excess entries.
pub fn decode_smart_body(body: &[u8]) -> Option<Vec<(SmartHealth, bool)>> {
    if body.len() > MAX_SMART_RESP {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if out.len() >= MAX_SMART_DRIVES {
            return None;
        }
        let mut f = line.split('\t');
        let dev = f.next()?;
        if !valid_smart_dev(dev) {
            return None;
        }
        let healthy = match f.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let crit_s = f.next()?;
        if !(1..=2).contains(&crit_s.len()) || !crit_s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let critical_warning = u8::from_str_radix(crit_s, 16).ok()?;
        let temp_s = f.next()?;
        let temp_c = if temp_s == "-" {
            None
        } else {
            let t = temp_s.parse::<i32>().ok()?;
            if t == 0 || !(-40..=150).contains(&t) {
                return None;
            }
            Some(t)
        };
        let wear_s = f.next()?;
        let wear_pct = if wear_s == "-" { None } else { Some(wear_s.parse::<u8>().ok()?) };
        let spare_s = f.next()?;
        let avail_spare = if spare_s == "-" {
            None
        } else {
            let v = spare_s.parse::<u8>().ok()?;
            if v > 100 {
                return None;
            }
            Some(v)
        };
        let hours_s = f.next()?;
        let power_on_hours = if hours_s == "-" { None } else { Some(hours_s.parse::<u64>().ok()?) };
        let err_s = f.next()?;
        let media_errors = if err_s == "-" { None } else { Some(err_s.parse::<u64>().ok()?) };
        let rot = match f.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        if f.next().is_some() {
            return None;
        }
        out.push((SmartHealth { dev: dev.to_string(), healthy, critical_warning, temp_c, wear_pct, avail_spare, power_on_hours, media_errors }, rot));
    }
    Some(out)
}

/// Decode a complete `d`/`D` (SATA SMART) wire reply (`status + len + body`).
/// Returns `Ok(Some(items))` on success, `Ok(None)` when unavailable
/// (`status != 0`), or `Err` on malformed framing/payload.
#[cfg(any(test, fuzzing))]
pub fn decode_smart_slice(bytes: &[u8]) -> io::Result<Option<Vec<(SmartHealth, bool)>>> {
    if bytes.len() < 5 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short win-helper smart reply"));
    }
    let status = bytes[0];
    let dlen = u32::from_le_bytes(bytes[1..5].try_into().unwrap()) as usize;
    if dlen > MAX_SMART_RESP || bytes.len() != 5 + dlen {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad win-helper smart length"));
    }
    if status != 0 {
        return Ok(None);
    }
    decode_smart_body(&bytes[5..]).map(Some).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad win-helper smart body"))
}

#[cfg(not(windows))]
pub fn run(_pipe: Option<&str>, _windows_service: bool, _pawnio: bool) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "win-helper is only supported on Windows"))
}

// ---------------------------------------------------------------- Windows runtime

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::collect::winperf::native::{Query, RATES, ZONES};
    use crate::win::Handle;
    use crate::win::ffi::*;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const PIPE_ACCESS_DUPLEX: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const PIPE_TYPE_BYTE: u32 = 0;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
    const PIPE_UNLIMITED_INSTANCES: u32 = 255;
    // Explicit named-pipe client rights: read/write data, attributes, and owner
    // check, deliberately excluding FILE_CREATE_PIPE_INSTANCE (0x0004) so local
    // Authenticated Users cannot create extra server instances under this name.
    const FILE_READ_DATA: u32 = 0x0000_0001;
    const FILE_WRITE_DATA: u32 = 0x0000_0002;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const READ_CONTROL: u32 = 0x0002_0000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const CLIENT_PIPE_ACCESS: u32 = READ_CONTROL | SYNCHRONIZE | FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_PIPE_BUSY: u32 = 231;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const ERROR_IO_PENDING: u32 = 997;
    const SE_KERNEL_OBJECT: u32 = 6;
    const SDDL_REVISION_1: u32 = 1;
    const PIPE_BUF: u32 = 64 << 10;
    const MAX_CLIENTS: usize = 16;
    const MAX_PER_USER: usize = 6;
    const FIRST_REQ_TIMEOUT_MS: u32 = 5_000;
    const CLIENT_IDLE_MS: u32 = 30_000;
    const RESCAN_NS: u64 = 60_000_000_000;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: HANDLE,
    }

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: BOOL,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max: u32,
            out_n: u32,
            in_n: u32,
            timeout: u32,
            sa: *mut SecurityAttributes,
        ) -> HANDLE;
        fn ConnectNamedPipe(h: HANDLE, ov: *mut Overlapped) -> BOOL;
        fn WaitNamedPipeW(name: *const u16, ms: u32) -> BOOL;
        fn GetOverlappedResult(h: HANDLE, ov: *mut Overlapped, n: *mut u32, wait: BOOL) -> BOOL;
        fn WaitForMultipleObjects(n: u32, hs: *const HANDLE, all: BOOL, ms: u32) -> u32;
        fn CancelIoEx(h: HANDLE, ov: *mut Overlapped) -> BOOL;
        fn GetNamedPipeClientProcessId(pipe: HANDLE, pid: *mut u32) -> BOOL;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(s: *const u16, rev: u32, sd: *mut *mut c_void, len: *mut u32) -> BOOL;
        pub(super) fn GetSecurityInfo(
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

    fn last_error() -> u32 {
        // SAFETY: no arguments.
        unsafe { GetLastError() }
    }

    fn os_err(e: u32) -> io::Error {
        io::Error::from_raw_os_error(e as i32)
    }

    fn make_event() -> io::Result<Handle> {
        // SAFETY: unnamed manual-reset event, initially non-signalled.
        let h = unsafe { CreateEventW(null_mut(), 1, 0, std::ptr::null()) };
        if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Handle(h)) }
    }

    /// Global stop flag and wake event for SCM / Ctrl-C shutdown.
    static STOP: AtomicBool = AtomicBool::new(false);
    static STOP_EVENT: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn request_stop() {
        STOP.store(true, Ordering::Release);
        let h = STOP_EVENT.load(Ordering::Acquire) as HANDLE;
        if !h.is_null() {
            // SAFETY: h is a live manual-reset event stored for the helper's lifetime.
            unsafe { SetEvent(h) };
        }
    }

    unsafe extern "system" fn ctrl_handler(_: u32) -> BOOL {
        request_stop();
        1
    }

    pub(super) struct Sd(pub(super) *mut c_void);
    // SAFETY: LocalAlloc'd security descriptor, read-only after creation.
    unsafe impl Send for Sd {}
    unsafe impl Sync for Sd {}
    impl Drop for Sd {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { LocalFree(self.0) };
        }
    }

    fn helper_sddl(sid: &str, allow_local_users: bool) -> String {
        if allow_local_users && (sid == "S-1-5-18" || sid == "S-1-5-32-544") {
            // LocalSystem / Administrators: grant local Authenticated Users
            // explicit client data-access rights without FILE_CREATE_PIPE_INSTANCE
            // (PIPE_REJECT_REMOTE_CLIENTS blocks all network clients).
            format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x{CLIENT_PIPE_ACCESS:08x};;;AU)")
        } else {
            format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})")
        }
    }

    impl Sd {
        pub(super) fn from_sddl(sddl_str: &str) -> io::Result<Sd> {
            let sddl = crate::win::wide(sddl_str);
            let mut sd = null_mut();
            // SAFETY: NUL-terminated SDDL; sd receives a LocalAlloc'd block.
            if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Sd(sd))
        }

        fn for_helper(allow_local_users: bool) -> io::Result<Sd> {
            let sid = crate::win::procs::my_sid().ok_or_else(|| io::Error::other("cannot read this user's SID"))?;
            Self::from_sddl(&helper_sddl(&sid, allow_local_users))
        }
    }

    fn create_instance(name: &str, sd: &Sd, first: bool) -> io::Result<Handle> {
        let mut sa = SecurityAttributes { n_length: size_of::<SecurityAttributes>() as u32, lp_security_descriptor: sd.0, b_inherit_handle: 0 };
        let w = crate::win::wide(name);
        let open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        // SAFETY: NUL-terminated name and valid SECURITY_ATTRIBUTES.
        let h = unsafe {
            CreateNamedPipeW(w.as_ptr(), open, PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES, PIPE_BUF, PIPE_BUF, 0, &mut sa)
        };
        if h == INVALID_HANDLE_VALUE {
            let e = last_error();
            if first && e == ERROR_ACCESS_DENIED {
                return Err(io::Error::new(io::ErrorKind::AddrInUse, format!("{name} is taken by another program")));
            }
            return Err(os_err(e));
        }
        Ok(Handle(h))
    }

    fn pipe_read_exact(pipe: &Handle, ev: &Handle, stop: Option<&Handle>, buf: &mut [u8], timeout_ms: u32) -> io::Result<()> {
        let mut off = 0;
        while off < buf.len() {
            let n = pipe_io(pipe, ev, stop, true, buf[off..].as_mut_ptr(), buf.len() - off, timeout_ms)?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            off += n;
        }
        Ok(())
    }

    fn pipe_write_all(pipe: &Handle, ev: &Handle, stop: Option<&Handle>, buf: &[u8], timeout_ms: u32) -> io::Result<()> {
        let mut off = 0;
        while off < buf.len() {
            let n = pipe_io(pipe, ev, stop, false, buf[off..].as_ptr() as *mut u8, buf.len() - off, timeout_ms)?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            off += n;
        }
        Ok(())
    }

    fn pipe_io(pipe: &Handle, ev: &Handle, stop: Option<&Handle>, read: bool, buf: *mut u8, len: usize, timeout_ms: u32) -> io::Result<usize> {
        let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.0 };
        let len = len.min(u32::MAX as usize) as u32;
        let ovp = (&mut ov as *mut Overlapped).cast();
        // SAFETY: buf holds len bytes and outlives the overlapped I/O (waited below).
        let ok = unsafe { if read { ReadFile(pipe.0, buf, len, null_mut(), ovp) } else { WriteFile(pipe.0, buf, len, null_mut(), ovp) } };
        if ok == 0 {
            let e = last_error();
            if e != ERROR_IO_PENDING {
                return Err(os_err(e));
            }
            let done = if let Some(s) = stop {
                let hs = [ev.0, s.0];
                // SAFETY: two valid event handles.
                unsafe { WaitForMultipleObjects(2, hs.as_ptr(), 0, timeout_ms) == WAIT_OBJECT_0 }
            } else {
                // SAFETY: one valid event handle.
                unsafe { WaitForSingleObject(ev.0, timeout_ms) == WAIT_OBJECT_0 }
            };
            if !done {
                // SAFETY: cancels this overlapped operation only.
                unsafe { CancelIoEx(pipe.0, &mut ov) };
                let mut n = 0u32;
                // SAFETY: wait for cancellation completion before dropping ov.
                unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut n, 1) };
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
        }
        let mut n = 0u32;
        // SAFETY: waits for completed operation.
        if unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut n, 1) } == 0 {
            return Err(os_err(last_error()));
        }
        Ok(n as usize)
    }

    const RATES_CACHE_NS: u64 = 400_000_000;
    const ZONES_CACHE_NS: u64 = 2_000_000_000;
    const SVCS_CACHE_NS: u64 = 5_000_000_000;
    const SMART_SSD_CACHE_NS: u64 = 60_000_000_000;
    const SMART_ROT_CACHE_NS: u64 = 1_800_000_000_000;

    #[derive(Default)]
    struct SmartState {
        ssd: Vec<(SmartHealth, bool)>,
        ssd_ns: u64,
        rot: Vec<(SmartHealth, bool)>,
        rot_ns: u64,
    }

    impl SmartState {
        fn query(&mut self, include_rot: bool, out: &mut Vec<u8>) {
            use crate::collect::winsensors::{SataScanFilter, scan_sata_smart};
            let now = crate::sys::mono_ns();
            if self.ssd_ns == 0 || now.saturating_sub(self.ssd_ns) >= SMART_SSD_CACHE_NS {
                self.ssd_ns = now.max(1);
                self.ssd = scan_sata_smart(SataScanFilter::NonRotational);
            }
            if include_rot && (self.rot_ns == 0 || now.saturating_sub(self.rot_ns) >= SMART_ROT_CACHE_NS) {
                self.rot_ns = now.max(1);
                self.rot = scan_sata_smart(SataScanFilter::Rotational);
            }
            if !include_rot {
                encode_smart(out, Some(&self.ssd));
                return;
            }
            let mut combined = self.ssd.clone();
            for item in &self.rot {
                if !combined.iter().any(|(existing, _)| existing.dev == item.0.dev) {
                    combined.push(item.clone());
                }
            }
            encode_smart(out, Some(&combined));
        }
    }

    struct PerfState {
        rates: Option<Query>,
        zones: Option<Query>,
        last_rescan_ns: u64,
        rates_reply: Vec<u8>,
        rates_ns: u64,
        zones_reply: Vec<u8>,
        zones_ns: u64,
        svcs: Vec<u8>,
        svcs_ns: u64,
    }

    impl PerfState {
        fn new() -> Self {
            let mut st = Self {
                rates: None,
                zones: None,
                last_rescan_ns: 0,
                rates_reply: Vec::new(),
                rates_ns: 0,
                zones_reply: Vec::new(),
                zones_ns: 0,
                svcs: Vec::new(),
                svcs_ns: 0,
            };
            st.maybe_rescan();
            st
        }

        fn maybe_rescan(&mut self) {
            let now = crate::sys::mono_ns();
            if self.last_rescan_ns != 0 && now.saturating_sub(self.last_rescan_ns) < RESCAN_NS {
                return;
            }
            self.last_rescan_ns = now.max(1);
            Query::refresh(&mut self.rates, RATES);
            Query::refresh(&mut self.zones, ZONES);
        }

        fn query(&mut self, which: u8, out: &mut Vec<u8>) {
            self.maybe_rescan();
            let now = crate::sys::mono_ns();
            let (ttl, cache_ns, cache, q) = if which == b'Z' {
                (ZONES_CACHE_NS, &mut self.zones_ns, &mut self.zones_reply, &mut self.zones)
            } else {
                (RATES_CACHE_NS, &mut self.rates_ns, &mut self.rates_reply, &mut self.rates)
            };
            if *cache_ns == 0 || now.saturating_sub(*cache_ns) >= ttl {
                *cache_ns = now.max(1);
                if let Some(q) = q
                    && let Some((order, data)) = q.sample_raw()
                {
                    encode_query(cache, order, data);
                } else {
                    encode_query(cache, &[], &[]);
                }
            }
            out.clear();
            out.extend_from_slice(cache);
        }

        fn query_services(&mut self, out: &mut Vec<u8>) {
            let now = crate::sys::mono_ns();
            if self.svcs_ns == 0 || now.saturating_sub(self.svcs_ns) >= SVCS_CACHE_NS {
                self.svcs_ns = now.max(1);
                let map = crate::win::procs::service_pids().ok();
                encode_services(&mut self.svcs, map.as_ref());
            }
            out.clear();
            out.extend_from_slice(&self.svcs);
        }
    }

    #[derive(Default)]
    struct ClientSlots {
        total: usize,
        by_user: HashMap<String, usize>,
    }

    impl ClientSlots {
        fn try_acquire(&mut self, user: &str) -> bool {
            let cur = self.by_user.get(user).copied().unwrap_or(0);
            if self.total >= MAX_CLIENTS || cur >= MAX_PER_USER {
                return false;
            }
            self.total += 1;
            *self.by_user.entry(user.to_string()).or_insert(0) += 1;
            true
        }

        fn release(&mut self, user: &str) {
            self.total = self.total.saturating_sub(1);
            if let Some(n) = self.by_user.get_mut(user) {
                if *n <= 1 {
                    self.by_user.remove(user);
                } else {
                    *n -= 1;
                }
            }
        }
    }

    fn client_user_key(pipe: &Handle) -> String {
        let mut pid = 0u32;
        // SAFETY: valid server-side pipe handle and writable u32 out-pointer.
        if unsafe { GetNamedPipeClientProcessId(pipe.0, &mut pid) } != 0
            && pid != 0
            && let Some(sid) = crate::win::procs::sid_of(pid)
        {
            return sid;
        }
        "unknown".to_string()
    }

    struct HelperState {
        perf: Mutex<PerfState>,
        smart: Mutex<SmartState>,
        power: Arc<Mutex<power::Cache>>,
    }

    fn serve_client(
        pipe: Handle,
        stop: Arc<Handle>,
        state: Arc<HelperState>,
        slots: Arc<Mutex<ClientSlots>>,
        user: String,
        first_timeout_ms: u32,
        idle_timeout_ms: u32,
    ) {
        struct Guard {
            slots: Arc<Mutex<ClientSlots>>,
            user: String,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                self.slots.lock().unwrap_or_else(|e| e.into_inner()).release(&self.user);
            }
        }
        let _guard = Guard { slots, user };
        let Ok(ev) = make_event() else { return };
        let mut req = [0u8; 2];
        let mut reply = Vec::with_capacity(4096);
        let mut first = true;
        while !STOP.load(Ordering::Acquire) {
            let timeout = if first { first_timeout_ms } else { idle_timeout_ms };
            if pipe_read_exact(&pipe, &ev, Some(&stop), &mut req, timeout).is_err() {
                break;
            }
            if req[1] != b'\n' {
                break;
            }
            first = false;
            match req[0] {
                b'V' => {
                    let v = encode_version();
                    if pipe_write_all(&pipe, &ev, Some(&stop), &v, 5000).is_err() {
                        break;
                    }
                }
                b'C' | b'H' => {
                    // SAFETY: uptime shared with the capture worker. No driver
                    // calls, PerfLib query or pipe write under the cache lock.
                    let now = unsafe { GetTickCount64() };
                    state.power.lock().unwrap_or_else(|e| e.into_inner()).reply(req[0], now, &mut reply);
                    if pipe_write_all(&pipe, &ev, Some(&stop), &reply, 5000).is_err() {
                        break;
                    }
                }
                b'R' | b'Z' => {
                    {
                        let mut st = state.perf.lock().unwrap_or_else(|e| e.into_inner());
                        st.query(req[0], &mut reply);
                    }
                    if pipe_write_all(&pipe, &ev, Some(&stop), &reply, 5000).is_err() {
                        break;
                    }
                }
                b'S' => {
                    {
                        let mut st = state.perf.lock().unwrap_or_else(|e| e.into_inner());
                        st.query_services(&mut reply);
                    }
                    if pipe_write_all(&pipe, &ev, Some(&stop), &reply, 5000).is_err() {
                        break;
                    }
                }
                b'd' | b'D' => {
                    {
                        let mut st = state.smart.lock().unwrap_or_else(|e| e.into_inner());
                        st.query(req[0] == b'D', &mut reply);
                    }
                    if pipe_write_all(&pipe, &ev, Some(&stop), &reply, 5000).is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
    }

    fn run_loop(pipe_name: &str, allow_local_users: bool, pawnio: bool, on_ready: impl FnOnce()) -> io::Result<()> {
        crate::win::enable_efficiency_mode();
        STOP.store(false, Ordering::Release);
        let stop = Arc::new(make_event()?);
        STOP_EVENT.store(stop.0 as usize, Ordering::Release);
        struct ResetStop;
        impl Drop for ResetStop {
            fn drop(&mut self) {
                STOP_EVENT.store(0, Ordering::Release);
            }
        }
        let _reset = ResetStop;

        let sd = Sd::for_helper(allow_local_users)?;
        let mut cur = create_instance(pipe_name, &sd, true)?;
        let state = Arc::new(HelperState { perf: Mutex::new(PerfState::new()), smart: Mutex::new(SmartState::default()), power: Arc::default() });
        if pawnio {
            #[cfg(target_arch = "x86_64")]
            super::pawnio::start(state.power.clone(), stop.clone());
            #[cfg(not(target_arch = "x86_64"))]
            {
                state.power.lock().unwrap_or_else(|e| e.into_inner()).state = power::State::Unsupported;
            }
        }
        let slots = Arc::new(Mutex::new(ClientSlots::default()));
        let ev = make_event()?;
        on_ready();

        while !STOP.load(Ordering::Acquire) {
            let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.0 };
            // SAFETY: overlapped pipe instance; ov is waited or cancelled below.
            let connected = if unsafe { ConnectNamedPipe(cur.0, &mut ov) } != 0 {
                true
            } else {
                match last_error() {
                    ERROR_PIPE_CONNECTED => true,
                    ERROR_IO_PENDING => {
                        let hs = [ev.0, stop.0];
                        let mut n = 0u32;
                        // SAFETY: two valid events.
                        if unsafe { WaitForMultipleObjects(2, hs.as_ptr(), 0, INFINITE) } != WAIT_OBJECT_0 {
                            // SAFETY: cancel and wait before dropping ov.
                            unsafe {
                                CancelIoEx(cur.0, &mut ov);
                                GetOverlappedResult(cur.0, &mut ov, &mut n, 1);
                            }
                            break;
                        }
                        // SAFETY: completed.
                        unsafe { GetOverlappedResult(cur.0, &mut ov, &mut n, 1) != 0 }
                    }
                    _ => false,
                }
            };
            if STOP.load(Ordering::Acquire) {
                break;
            }
            let next = loop {
                if let Ok(h) = create_instance(pipe_name, &sd, false) {
                    break h;
                }
                let hs = [stop.0];
                // SAFETY: valid event; retry after 1 s unless stopping.
                if unsafe { WaitForMultipleObjects(1, hs.as_ptr(), 0, 1000) } == WAIT_OBJECT_0 {
                    return Ok(());
                }
            };
            let client = std::mem::replace(&mut cur, next);
            if !connected {
                continue;
            }
            let user = client_user_key(&client);
            if !slots.lock().unwrap_or_else(|e| e.into_inner()).try_acquire(&user) {
                continue;
            }
            let (st, stop_c, sl, u) = (state.clone(), stop.clone(), slots.clone(), user.clone());
            if std::thread::Builder::new()
                .name("bedside win-helper".into())
                .stack_size(64 << 10)
                .spawn(move || serve_client(client, stop_c, st, sl, u, FIRST_REQ_TIMEOUT_MS, CLIENT_IDLE_MS))
                .is_err()
            {
                slots.lock().unwrap_or_else(|e| e.into_inner()).release(&user);
            }
        }
        Ok(())
    }

    pub fn run(pipe: Option<&str>, windows_service: bool, pawnio: bool) -> io::Result<()> {
        if pawnio && !windows_service {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "--pawnio requires the LocalSystem helper service"));
        }
        let name = pipe.map(bedside_client::transport::pipe_name).unwrap_or_else(pipe_path);
        if windows_service {
            return crate::win::service::run_named_service(crate::service::WIN_HELPER_SERVICE, request_stop, move |ready| run_loop(&name, true, pawnio, ready));
        }
        // SAFETY: ctrl_handler matches CtrlHandler signature.
        unsafe { SetConsoleCtrlHandler(Some(ctrl_handler), 1) };
        crate::elog!("win-helper listening on {name}");
        run_loop(&name, true, false, || {})
    }

    /// Check that the helper pipe belongs to `SYSTEM` (`S-1-5-18`) or
    /// `Administrators` (`S-1-5-32-544`). When `allow_self` is set (custom
    /// `BEDSIDE_WIN_HELPER_PIPE` in tests), also accept the current user.
    fn check_helper_owner(h: &Handle, allow_self: bool) -> io::Result<()> {
        let mut owner: *mut c_void = null_mut();
        let mut sd: *mut c_void = null_mut();
        // SAFETY: valid out-pointers; sd freed below.
        let r = unsafe { GetSecurityInfo(h.0, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, null_mut(), null_mut(), null_mut(), &mut sd) };
        if r != 0 {
            return Err(os_err(r));
        }
        let who = crate::win::procs::sid_string(owner);
        // SAFETY: allocated by GetSecurityInfo.
        unsafe { LocalFree(sd) };
        let ok = match who.as_deref() {
            Some("S-1-5-18" | "S-1-5-32-544") => true,
            Some(s) if allow_self => crate::win::procs::my_sid().as_deref() == Some(s),
            _ => false,
        };
        if ok { Ok(()) } else { Err(io::Error::new(io::ErrorKind::PermissionDenied, "win-helper pipe is not owned by SYSTEM or Administrators")) }
    }

    fn connect_pipe(name: &str, allow_self: bool) -> io::Result<(Handle, Handle)> {
        let w = crate::win::wide(name);
        let mut tries = 0;
        let pipe = loop {
            // SAFETY: NUL-terminated path; SECURITY_IDENTIFICATION prevents impersonation.
            let h = unsafe {
                CreateFileW(
                    w.as_ptr(),
                    CLIENT_PIPE_ACCESS,
                    0,
                    null_mut(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                break Handle(h);
            }
            let e = last_error();
            if e == ERROR_PIPE_BUSY && tries < 3 {
                tries += 1;
                // SAFETY: NUL-terminated path.
                unsafe { WaitNamedPipeW(w.as_ptr(), 500) };
                continue;
            }
            return Err(os_err(e));
        };
        check_helper_owner(&pipe, allow_self)?;
        let ev = make_event()?;
        pipe_write_all(&pipe, &ev, None, b"V\n", 1000)?;
        let mut ver = [0u8; 2];
        pipe_read_exact(&pipe, &ev, None, &mut ver, 1000)?;
        if !decode_version(ver) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "incompatible win-helper version"));
        }
        Ok((pipe, ev))
    }

    /// Probe whether a compatible `win-helper` answers on `name`.
    pub fn probe_pipe(name: &str) -> bool {
        let allow_self = crate::sys::getenv("BEDSIDE_WIN_HELPER_PIPE").is_some_and(|v| !v.is_empty());
        connect_pipe(name, allow_self).is_ok()
    }

    fn capabilities(pipe: &Handle, ev: &Handle) -> Option<(power::State, u8)> {
        let mut caps = [0; 4];
        pipe_write_all(pipe, ev, None, b"C\n", 1000).ok()?;
        pipe_read_exact(pipe, ev, None, &mut caps, 1000).ok()?;
        power::State::parse(&caps)
    }

    pub fn power_status(name: &str) -> &'static str {
        if !cfg!(target_arch = "x86_64") {
            return "unsupported architecture";
        }
        let caps = connect_pipe(name, false).ok().and_then(|(pipe, ev)| capabilities(&pipe, &ev));
        caps.map_or("capability unknown (old helper or probe failed)", |(state, mask)| state.message(mask))
    }

    /// A separate connection: old helpers close the pipe on an unknown verb.
    /// Keep all I/O off the sampler, including reconnects and status probes.
    pub(crate) struct PowerPoller(Arc<Mutex<Option<power::Power>>>);

    impl PowerPoller {
        pub(crate) fn new() -> Self {
            let poller = Self(Arc::default());
            if cfg!(target_arch = "x86_64") {
                let shared = Arc::downgrade(&poller.0);
                let _ = std::thread::Builder::new().name("bedside helper power".into()).spawn(move || {
                    let mut conn = None;
                    while shared.strong_count() > 0 {
                        let result = poll_power(&mut conn);
                        let Some(cache) = shared.upgrade() else { break };
                        *cache.lock().unwrap_or_else(|e| e.into_inner()) = result.flatten();
                        drop(cache);
                        if result.is_none() {
                            conn = None;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(if conn.is_some() { 500 } else { 30000 }));
                    }
                });
            }
            poller
        }

        pub(crate) fn latest(&self) -> Option<power::Power> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).filter(|p| p.fresh(unsafe { GetTickCount64() }))
        }
    }

    fn poll_power(conn: &mut Option<(Handle, Handle)>) -> Option<Option<power::Power>> {
        if conn.is_none() {
            let (pipe, ev) = connect_pipe(&pipe_path(), false).ok()?;
            match capabilities(&pipe, &ev)?.0 {
                power::State::Warming | power::State::Active | power::State::Fault => *conn = Some((pipe, ev)),
                _ => return None,
            }
        }
        let (pipe, ev) = conn.as_ref()?;
        let mut buf = [0; power::MAX_REPLY];
        pipe_write_all(pipe, ev, None, b"H\n", 1000).ok()?;
        pipe_read_exact(pipe, ev, None, &mut buf[..5], 1000).ok()?;
        let len = u32::from_le_bytes(buf[1..5].try_into().ok()?) as usize;
        let bytes = buf.get_mut(..len.checked_add(5)?)?;
        pipe_read_exact(pipe, ev, None, &mut bytes[5..], 1000).ok()?;
        let sample = power::decode(bytes)?;
        // SAFETY: all local processes share the same uptime epoch. Reject
        // future samples here so they can never age into the cache.
        Some(sample.filter(|p| p.fresh(unsafe { GetTickCount64() })))
    }

    /// Persistent client connection to `bedside win-helper`.
    #[derive(Default)]
    pub(crate) struct Client {
        pipe: Option<(Handle, Handle)>,
    }

    impl Client {
        pub(crate) fn connected(&self) -> bool {
            self.pipe.is_some()
        }

        pub(crate) fn try_connect(&mut self) {
            if self.pipe.is_some() {
                return;
            }
            let env_pipe = crate::sys::getenv("BEDSIDE_WIN_HELPER_PIPE").filter(|s| !s.is_empty());
            let allow_self = env_pipe.is_some();
            let name = env_pipe.unwrap_or_else(|| DEFAULT_PIPE.to_string());
            if let Ok(conn) = connect_pipe(&name, allow_self) {
                self.pipe = Some(conn);
            }
        }

        pub(crate) fn query(&mut self, which: u8, order_out: &mut Vec<Counter>, data_out: &mut Vec<u8>) -> bool {
            order_out.clear();
            data_out.clear();
            let Some((pipe, ev)) = &self.pipe else {
                return false;
            };
            let req = [which, b'\n'];
            if pipe_write_all(pipe, ev, None, &req, 1000).is_err() {
                self.pipe = None;
                return false;
            }
            let mut head = [0u8; 2];
            if pipe_read_exact(pipe, ev, None, &mut head, 2000).is_err() {
                self.pipe = None;
                return false;
            }
            let status = head[0];
            let olen = head[1] as usize;
            if olen > MAX_ORDER {
                self.pipe = None;
                return false;
            }
            let mut meta = [0u8; MAX_ORDER + 4];
            if pipe_read_exact(pipe, ev, None, &mut meta[..olen + 4], 2000).is_err() {
                self.pipe = None;
                return false;
            }
            for &b in &meta[..olen] {
                let Some(c) = u8_to_counter(b) else {
                    self.pipe = None;
                    return false;
                };
                order_out.push(c);
            }
            let dlen = u32::from_le_bytes(meta[olen..olen + 4].try_into().unwrap()) as usize;
            if dlen > MAX_RESP {
                self.pipe = None;
                return false;
            }
            if dlen > 0 {
                data_out.resize(dlen, 0);
                if pipe_read_exact(pipe, ev, None, data_out, 2000).is_err() {
                    data_out.clear();
                    self.pipe = None;
                    return false;
                }
            }
            status == 0 && !order_out.is_empty() && !data_out.is_empty()
        }

        pub(crate) fn query_services(&mut self) -> Option<HashMap<u32, String>> {
            let (pipe, ev) = self.pipe.as_ref()?;
            if pipe_write_all(pipe, ev, None, b"S\n", 1000).is_err() {
                self.pipe = None;
                return None;
            }
            let mut head = [0u8; 5];
            if pipe_read_exact(pipe, ev, None, &mut head, 2000).is_err() {
                self.pipe = None;
                return None;
            }
            let status = head[0];
            let dlen = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
            if dlen > MAX_RESP {
                self.pipe = None;
                return None;
            }
            let mut body = vec![0u8; dlen];
            if dlen > 0 && pipe_read_exact(pipe, ev, None, &mut body, 2000).is_err() {
                self.pipe = None;
                return None;
            }
            (status == 0).then(|| decode_services_body(&body))
        }

        pub(crate) fn query_smart(&mut self, include_rotational: bool) -> Option<Vec<(SmartHealth, bool)>> {
            let (pipe, ev) = self.pipe.as_ref()?;
            let req = [if include_rotational { b'D' } else { b'd' }, b'\n'];
            if pipe_write_all(pipe, ev, None, &req, 1000).is_err() {
                self.pipe = None;
                return None;
            }
            let mut head = [0u8; 5];
            if pipe_read_exact(pipe, ev, None, &mut head, 5000).is_err() {
                self.pipe = None;
                return None;
            }
            let status = head[0];
            let dlen = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
            if dlen > MAX_SMART_RESP {
                self.pipe = None;
                return None;
            }
            let mut body = vec![0u8; dlen];
            if dlen > 0 && pipe_read_exact(pipe, ev, None, &mut body, 5000).is_err() {
                self.pipe = None;
                return None;
            }
            if status != 0 {
                return None;
            }
            let parsed = decode_smart_body(&body);
            if parsed.is_none() {
                self.pipe = None;
            }
            parsed
        }
    }

    #[cfg(test)]
    mod win_tests {
        use super::*;

        #[test]
        fn pipe_round_trip_with_version_and_queries() {
            let name = format!(r"\\.\pipe\bedside-win-helper-test-{}-{}", std::process::id(), crate::sys::mono_ns());
            let sd = Sd::for_helper(false).unwrap();
            let pipe = create_instance(&name, &sd, true).unwrap();
            let stop = Arc::new(make_event().unwrap());
            let stop_srv = stop.clone();
            let srv = std::thread::spawn(move || {
                let ev = make_event().unwrap();
                let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.0 };
                let ok = unsafe { ConnectNamedPipe(pipe.0, &mut ov) != 0 || last_error() == ERROR_PIPE_CONNECTED };
                if !ok && last_error() == ERROR_IO_PENDING {
                    let mut n = 0u32;
                    unsafe {
                        WaitForSingleObject(ev.0, 5000);
                        GetOverlappedResult(pipe.0, &mut ov, &mut n, 1);
                    }
                }
                let mut req = [0u8; 2];
                let mut out = Vec::new();
                while pipe_read_exact(&pipe, &ev, Some(&stop_srv), &mut req, 5000).is_ok() {
                    match req[0] {
                        b'V' => {
                            let v = encode_version();
                            pipe_write_all(&pipe, &ev, Some(&stop_srv), &v, 5000).unwrap();
                        }
                        b'C' | b'H' => {
                            let now = unsafe { GetTickCount64() };
                            let mut cache = power::Cache {
                                last_poll_ms: None,
                                state: power::State::Active,
                                power: Some(power::Power { ms: now, package: Some(123), cores: None }),
                            };
                            cache.reply(req[0], now, &mut out);
                            pipe_write_all(&pipe, &ev, Some(&stop_srv), &out, 5000).unwrap();
                        }
                        b'R' => {
                            encode_query(&mut out, &[Counter::Energy, Counter::Time], &[1, 2, 3, 4, 5, 6, 7, 8]);
                            pipe_write_all(&pipe, &ev, Some(&stop_srv), &out, 5000).unwrap();
                        }
                        b'Z' => {
                            encode_query(&mut out, &[], &[]);
                            pipe_write_all(&pipe, &ev, Some(&stop_srv), &out, 5000).unwrap();
                        }
                        b'd' => {
                            let items = [(
                                SmartHealth {
                                    dev: "disk1".into(),
                                    healthy: true,
                                    critical_warning: 0,
                                    temp_c: Some(36),
                                    wear_pct: Some(7),
                                    avail_spare: None,
                                    power_on_hours: Some(4321),
                                    media_errors: Some(0),
                                },
                                false,
                            )];
                            encode_smart(&mut out, Some(&items));
                            pipe_write_all(&pipe, &ev, Some(&stop_srv), &out, 5000).unwrap();
                        }
                        b'D' => {
                            let items = [
                                (
                                    SmartHealth {
                                        dev: "disk1".into(),
                                        healthy: true,
                                        critical_warning: 0,
                                        temp_c: Some(36),
                                        wear_pct: Some(7),
                                        avail_spare: None,
                                        power_on_hours: Some(4321),
                                        media_errors: Some(0),
                                    },
                                    false,
                                ),
                                (
                                    SmartHealth {
                                        dev: "disk2".into(),
                                        healthy: false,
                                        critical_warning: 1,
                                        temp_c: Some(42),
                                        wear_pct: None,
                                        avail_spare: None,
                                        power_on_hours: Some(20000),
                                        media_errors: Some(5),
                                    },
                                    true,
                                ),
                            ];
                            encode_smart(&mut out, Some(&items));
                            pipe_write_all(&pipe, &ev, Some(&stop_srv), &out, 5000).unwrap();
                        }
                        _ => break,
                    }
                }
            });

            let mut client = Client { pipe: Some(connect_pipe(&name, true).unwrap()) };
            let (mut order, mut data) = (Vec::new(), Vec::new());
            assert!(client.query(b'R', &mut order, &mut data));
            assert_eq!(order, [Counter::Energy, Counter::Time]);
            assert_eq!(data, [1, 2, 3, 4, 5, 6, 7, 8]);
            assert!(!client.query(b'Z', &mut order, &mut data));
            assert!(client.connected());
            let ssd = client.query_smart(false).unwrap();
            assert_eq!(ssd.len(), 1);
            assert_eq!(ssd[0].0.dev, "disk1");
            assert_eq!(ssd[0].0.temp_c, Some(36));
            assert!(!ssd[0].1);
            let all_sata = client.query_smart(true).unwrap();
            assert_eq!(all_sata.len(), 2);
            assert_eq!(all_sata[1].0.dev, "disk2");
            assert!(!all_sata[1].0.healthy);
            assert_eq!(all_sata[1].0.media_errors, Some(5));
            assert!(all_sata[1].1);
            let (p, ev) = client.pipe.as_ref().unwrap();
            assert_eq!(capabilities(p, ev), Some((power::State::Active, 8)));
            assert_eq!(poll_power(&mut client.pipe).flatten().unwrap().package, Some(123));
            drop(client);
            unsafe { SetEvent(stop.0) };
            srv.join().unwrap();
        }

        #[test]
        fn sddl_excludes_create_pipe_instance_and_parses() {
            const FILE_CREATE_PIPE_INSTANCE: u32 = 0x0000_0004;
            assert_eq!(CLIENT_PIPE_ACCESS, 0x0012_0083);
            assert_eq!(CLIENT_PIPE_ACCESS & FILE_CREATE_PIPE_INSTANCE, 0);
            let sddl = helper_sddl("S-1-5-18", true);
            assert!(!sddl.contains("GW"), "SDDL must not grant GENERIC_WRITE: {sddl}");
            assert!(sddl.contains("(A;;0x00120083;;;AU)"), "unexpected AU ACE: {sddl}");
            Sd::from_sddl(&sddl).expect("valid SDDL");
        }

        #[test]
        fn client_slots_cap_per_user_and_total() {
            let mut slots = ClientSlots::default();
            for _ in 0..MAX_PER_USER {
                assert!(slots.try_acquire("S-1-5-21-1"));
            }
            // Same user cannot exceed MAX_PER_USER
            assert!(!slots.try_acquire("S-1-5-21-1"));
            // Other users can still connect up to MAX_CLIENTS
            for _ in 0..MAX_PER_USER {
                assert!(slots.try_acquire("S-1-5-21-2"));
            }
            for _ in 0..(MAX_CLIENTS - 2 * MAX_PER_USER) {
                assert!(slots.try_acquire("S-1-5-21-3"));
            }
            assert!(!slots.try_acquire("S-1-5-21-4"));
            slots.release("S-1-5-21-1");
            assert!(slots.try_acquire("S-1-5-21-1"));
        }

        #[test]
        fn idle_client_times_out_and_releases_slot() {
            let name = format!(r"\\.\pipe\bedside-win-helper-idle-{}-{}", std::process::id(), crate::sys::mono_ns());
            let sd = Sd::for_helper(false).unwrap();
            let pipe = create_instance(&name, &sd, true).unwrap();
            let stop = Arc::new(make_event().unwrap());
            let state = Arc::new(HelperState {
                power: Arc::default(),
                smart: Mutex::new(SmartState::default()),
                perf: Mutex::new(PerfState {
                    rates: None,
                    zones: None,
                    last_rescan_ns: 1,
                    rates_reply: Vec::new(),
                    rates_ns: 0,
                    zones_reply: Vec::new(),
                    zones_ns: 0,
                    svcs: Vec::new(),
                    svcs_ns: 0,
                }),
            });
            let slots = Arc::new(Mutex::new(ClientSlots::default()));
            assert!(slots.lock().unwrap().try_acquire("idle-user"));
            let (st_srv, sl_srv, stop_srv) = (state.clone(), slots.clone(), stop.clone());
            let srv = std::thread::spawn(move || {
                let ev = make_event().unwrap();
                let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.0 };
                let ok = unsafe { ConnectNamedPipe(pipe.0, &mut ov) != 0 || last_error() == ERROR_PIPE_CONNECTED };
                if !ok && last_error() == ERROR_IO_PENDING {
                    let mut n = 0u32;
                    unsafe {
                        WaitForSingleObject(ev.0, 5000);
                        GetOverlappedResult(pipe.0, &mut ov, &mut n, 1);
                    }
                }
                serve_client(pipe, stop_srv, st_srv, sl_srv, "idle-user".into(), 120, 120);
            });

            // Open pipe without sending any bytes; server must evict it and release the slot.
            let w = crate::win::wide(&name);
            let h = unsafe {
                CreateFileW(
                    w.as_ptr(),
                    CLIENT_PIPE_ACCESS,
                    0,
                    null_mut(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    null_mut(),
                )
            };
            assert_ne!(h, INVALID_HANDLE_VALUE);
            let _client_hold = Handle(h);
            srv.join().unwrap();
            assert_eq!(slots.lock().unwrap().total, 0);
        }
    }
}

#[cfg(windows)]
pub(crate) use imp::Client;
#[cfg(windows)]
pub(crate) use imp::PowerPoller;
#[cfg(windows)]
pub use imp::{power_status, probe_pipe, run};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_codec_round_trip_and_bounds() {
        assert!(decode_version(encode_version()));
        assert!(!decode_version([1, HELPER_VERSION]));
        assert!(!decode_version([0, HELPER_VERSION + 1]));

        let mut buf = Vec::new();
        let order = [Counter::Frequency, Counter::Base, Counter::Energy, Counter::Time, Counter::PowerMeter, Counter::PassiveLimit, Counter::ThrottleReason];
        let payload = [0xAAu8; 64];
        encode_query(&mut buf, &order, &payload);
        let (mut got_order, mut got_data) = (Vec::new(), Vec::new());
        assert!(decode_query_slice(&buf, &mut got_order, &mut got_data).unwrap());
        assert_eq!(got_order, order);
        assert_eq!(got_data, payload);

        // Unavailable query
        encode_query(&mut buf, &[], &[]);
        assert!(!decode_query_slice(&buf, &mut got_order, &mut got_data).unwrap());
        assert!(got_order.is_empty() && got_data.is_empty());

        // Truncated or malformed frames rejected
        assert!(decode_query_slice(&[0, 1, 0], &mut got_order, &mut got_data).is_err());
        assert!(decode_query_slice(&[0, 99, 0, 0, 0, 0], &mut got_order, &mut got_data).is_err());
        assert!(decode_query_slice(&[0, 1, 99, 0, 0, 0, 0], &mut got_order, &mut got_data).is_err());

        // Service PID map codec round-trip
        let mut svcs = std::collections::HashMap::new();
        svcs.insert(1234u32, "svc:Audiosrv".to_string());
        svcs.insert(5678u32, "svc:Dhcp,EventLog".to_string());
        encode_services(&mut buf, Some(&svcs));
        assert_eq!(buf[0], 0);
        let dlen = u32::from_le_bytes(buf[1..5].try_into().unwrap()) as usize;
        assert_eq!(buf.len(), 5 + dlen);
        assert_eq!(decode_services_body(&buf[5..]), svcs);
        encode_services(&mut buf, None);
        assert_eq!(buf, [1, 0, 0, 0, 0]);

        // SATA SMART IPC codec round-trip and validation
        let smart_items = vec![
            (
                SmartHealth {
                    dev: "disk1".into(),
                    healthy: true,
                    critical_warning: 0,
                    temp_c: Some(36),
                    wear_pct: Some(8),
                    avail_spare: None,
                    power_on_hours: Some(12345),
                    media_errors: Some(0),
                },
                false,
            ),
            (
                SmartHealth {
                    dev: "disk2".into(),
                    healthy: false,
                    critical_warning: 1,
                    temp_c: Some(-3),
                    wear_pct: None,
                    avail_spare: Some(95),
                    power_on_hours: None,
                    media_errors: Some(7),
                },
                true,
            ),
        ];
        encode_smart(&mut buf, Some(&smart_items));
        assert_eq!(decode_smart_slice(&buf).unwrap(), Some(smart_items.clone()));

        // Empty list round-trips as Some(vec![])
        encode_smart(&mut buf, Some(&[]));
        assert_eq!(buf, [0, 0, 0, 0, 0]);
        assert_eq!(decode_smart_slice(&buf).unwrap(), Some(Vec::new()));

        // Unavailable reply round-trips as None
        encode_smart(&mut buf, None);
        assert_eq!(buf, [1, 0, 0, 0, 0]);
        assert_eq!(decode_smart_slice(&buf).unwrap(), None);

        // Reject truncated/malformed SMART frames and bodies
        assert!(decode_smart_slice(&[0, 1, 0]).is_err());
        assert!(decode_smart_slice(&[0, 10, 0, 0, 0, b'x']).is_err());
        assert!(decode_smart_body(b"../evil\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b".\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"..\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b".disk0\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"-disk0\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk..1\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t2\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t0\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t200\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t35\t-\t101\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t35\t-\t-\t-\t0\t2\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t35\t-\t-\t-\t0\t0\textra\n").is_none());
    }
}
