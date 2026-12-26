//! Native Windows Service Control Manager (SCM) entrypoint for
//! `bedside daemon --windows-service`.
//!
//! Connects to SCM via `StartServiceCtrlDispatcherW`, reports
//! `SERVICE_START_PENDING` -> `SERVICE_RUNNING` once `Daemon::new` has
//! locked the data directory and bound its listeners, translates
//! `SERVICE_CONTROL_STOP` / `SERVICE_CONTROL_SHUTDOWN` into a clean
//! daemon shutdown (`daemon::request_stop`), and reports `SERVICE_STOPPED`
//! when `daemon::run_with_ready` returns.
use super::ffi::*;
use crate::config::Config;
use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

type ServiceEntry = Box<dyn FnOnce(&dyn Fn()) -> io::Result<()> + Send>;

static SERVICE_ENTRY: std::sync::Mutex<Option<ServiceEntry>> = std::sync::Mutex::new(None);
static SERVICE_STOP: OnceLock<fn()> = OnceLock::new();
static SERVICE_NAME: OnceLock<String> = OnceLock::new();
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
static CURRENT_STATE: AtomicU32 = AtomicU32::new(SERVICE_STOPPED);

fn report_status(state: u32, win32_exit: u32, service_exit: u32, checkpoint: u32, wait_hint: u32) {
    CURRENT_STATE.store(state, Ordering::Release);
    let h = STATUS_HANDLE.load(Ordering::Acquire) as SERVICE_STATUS_HANDLE;
    if h.is_null() {
        return;
    }
    let accepted = if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: win32_exit,
        dwServiceSpecificExitCode: service_exit,
        dwCheckPoint: checkpoint,
        dwWaitHint: wait_hint,
    };
    // SAFETY: `h` was returned by RegisterServiceCtrlHandlerExW and `status` is valid.
    unsafe {
        SetServiceStatus(h, &status);
    }
}

unsafe extern "system" fn control_handler(control: u32, _event_type: u32, _event_data: *mut c_void, _context: *mut c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report_status(SERVICE_STOP_PENDING, 0, 0, 1, 10_000);
            if let Some(stop) = SERVICE_STOP.get() {
                stop();
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => {
            let st = CURRENT_STATE.load(Ordering::Acquire);
            report_status(st, 0, 0, 0, 0);
            0
        }
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let svc_name = SERVICE_NAME.get().map_or(crate::service::WIN_SERVICE, String::as_str);
    let name = super::wide(svc_name);
    // SAFETY: `name` is NUL-terminated UTF-16 and `control_handler` matches LPHANDLER_FUNCTION_EX.
    let h = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), control_handler, null_mut()) };
    if h.is_null() {
        return;
    }
    STATUS_HANDLE.store(h as usize, Ordering::Release);
    report_status(SERVICE_START_PENDING, 0, 0, 1, 10_000);

    let entry = SERVICE_ENTRY.lock().ok().and_then(|mut slot| slot.take());
    let res = match entry {
        Some(f) => f(&|| report_status(SERVICE_RUNNING, 0, 0, 0, 0)),
        None => Err(io::Error::other("missing service entry")),
    };

    match res {
        Ok(()) => report_status(SERVICE_STOPPED, 0, 0, 0, 0),
        Err(_) => report_status(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR, 1, 0, 0),
    }
}

/// Hand control to the Windows Service Control Manager for `service_name`.
/// Blocks until the service stops.
pub fn run_named_service(service_name: &str, stop: fn(), run: impl FnOnce(&dyn Fn()) -> io::Result<()> + Send + 'static) -> io::Result<()> {
    let _ = SERVICE_NAME.set(service_name.to_string());
    let _ = SERVICE_STOP.set(stop);
    if let Ok(mut slot) = SERVICE_ENTRY.lock() {
        *slot = Some(Box::new(run));
    }
    let mut name = super::wide(service_name);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
    ];
    // SAFETY: `table` is terminated by a null entry and `name` outlives the call.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        // SAFETY: GetLastError has no preconditions.
        let code = unsafe { GetLastError() };
        if code == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT {
            let flag = if service_name == crate::service::WIN_HELPER_SERVICE { "--helper" } else { "--system" };
            return Err(io::Error::other(format!(
                "--windows-service must be started by the Windows Service Control Manager (use 'bedside service enable {flag}')"
            )));
        }
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    Ok(())
}

/// Hand control to the Windows Service Control Manager for the `bedside`
/// daemon. Blocks until the service stops.
pub fn run_service(cfg: &Config) -> io::Result<()> {
    let cfg = cfg.clone();
    run_named_service(crate::service::WIN_SERVICE, crate::daemon::request_stop, move |ready| crate::daemon::run_with_ready(&cfg, ready))
}

/// Call [`crate::daemon::request_stop`] when somebody (`bedside service`)
/// sets the event `name`. The scheduled task's daemon has no console and no
/// service manager to tell it, and ending the task ends the process.
pub fn stop_on_event(name: &str) {
    let w = super::wide(name);
    // SAFETY: w is NUL-terminated; default access (this user, the system).
    let h = unsafe { CreateEventW(null_mut(), 1, 0, w.as_ptr()) };
    if h.is_null() {
        return;
    }
    // SAFETY: no arguments.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // somebody else's event is not one to obey; close our handle so we do not pin it
        // SAFETY: h is a live handle returned by CreateEventW above.
        unsafe { CloseHandle(h) };
        return;
    }
    let h_raw = h as usize;
    if std::thread::Builder::new()
        .name("stop-event".into())
        .spawn(move || {
            // SAFETY: h stays open for the life of the process.
            if unsafe { WaitForSingleObject(h_raw as HANDLE, INFINITE) } == 0 {
                crate::daemon::request_stop();
            }
        })
        .is_err()
    {
        // SAFETY: thread did not start; close handle so stop_daemon does not stall on an unlistened event.
        unsafe { CloseHandle(h) };
    }
}

/// Ask the daemon that waits for the event `name` to stop, then wait up to
/// 10 s until it lets go of its `lock` file. Without one (none runs, or an
/// older bedside does), returns at once.
pub fn stop_daemon(name: &str, lock: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    let w = super::wide(name);
    // SAFETY: w is NUL-terminated.
    let h = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, w.as_ptr()) };
    if h.is_null() {
        return;
    }
    // SAFETY: h is an event we opened; not used after.
    unsafe {
        SetEvent(h);
        CloseHandle(h);
    }
    for _ in 0..50 {
        // (32: a sharing violation, it is still held)
        if std::fs::OpenOptions::new().read(true).share_mode(0).open(lock).err().and_then(|e| e.raw_os_error()) != Some(32) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Fails when `p` exists and is a link, or belongs to anyone but the
/// administrators or the system: its owner could give itself access to a
/// service's files again whatever access is set on them.
pub fn check_owner(p: &Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let refuse = |why: String| {
        crate::elog!("{}: {why}", p.display());
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "UnsafeSystemDataPath"))
    };
    let m = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return refuse("is a link; remove it and run this again".into());
    }
    let w = super::wide(p.as_os_str());
    let (mut owner, mut sd) = (null_mut(), null_mut());
    // SAFETY: w is NUL-terminated; owner and sd are valid out-pointers.
    let r = unsafe { GetNamedSecurityInfoW(w.as_ptr(), SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, null_mut(), null_mut(), null_mut(), &mut sd) };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(r as i32));
    }
    let sid = super::procs::sid_string(owner);
    // SAFETY: allocated by GetNamedSecurityInfoW.
    unsafe { LocalFree(sd) };
    match sid.as_deref() {
        Some("S-1-5-32-544" | "S-1-5-18") => Ok(()),
        s => refuse(format!(
            "belongs to {}, not to the administrators; if you made it, look at what is in it, then: icacls \"{}\" /setowner *S-1-5-32-544",
            s.unwrap_or("an unknown user"),
            p.display()
        )),
    }
}
