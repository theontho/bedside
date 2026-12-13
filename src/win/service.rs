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
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

static SERVICE_CFG: OnceLock<Config> = OnceLock::new();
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
            crate::daemon::request_stop();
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
    let name = super::wide(crate::service::WIN_SERVICE);
    // SAFETY: `name` is NUL-terminated UTF-16 and `control_handler` matches LPHANDLER_FUNCTION_EX.
    let h = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), control_handler, null_mut()) };
    if h.is_null() {
        return;
    }
    STATUS_HANDLE.store(h as usize, Ordering::Release);
    report_status(SERVICE_START_PENDING, 0, 0, 1, 10_000);

    let res = match SERVICE_CFG.get() {
        Some(cfg) => crate::daemon::run_with_ready(cfg, || {
            report_status(SERVICE_RUNNING, 0, 0, 0, 0);
        }),
        None => Err(io::Error::other("missing service config")),
    };

    match res {
        Ok(()) => report_status(SERVICE_STOPPED, 0, 0, 0, 0),
        Err(_) => report_status(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR, 1, 0, 0),
    }
}

/// Hand control to the Windows Service Control Manager. Blocks until the
/// service stops.
pub fn run_service(cfg: &Config) -> io::Result<()> {
    let _ = SERVICE_CFG.set(cfg.clone());
    let mut name = super::wide(crate::service::WIN_SERVICE);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
    ];
    // SAFETY: `table` is terminated by a null entry and `name` outlives the call.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        // SAFETY: GetLastError has no preconditions.
        let code = unsafe { GetLastError() };
        if code == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT {
            return Err(io::Error::other("--windows-service must be started by the Windows Service Control Manager (use 'bedside service enable --system')"));
        }
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    Ok(())
}
