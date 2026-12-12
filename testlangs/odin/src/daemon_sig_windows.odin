#+build windows
// Native Windows console control handler for the daemon.
package vitals

import "base:intrinsics"
import win "core:sys/windows"

@(private = "file")
daemon_stop_flag: bool

@(private = "file")
on_ctrl_event :: proc "system" (ctrl_type: win.DWORD) -> win.BOOL {
	_ = ctrl_type
	intrinsics.atomic_store(&daemon_stop_flag, true)
	return true
}

install_signals :: proc() {
	win.SetConsoleCtrlHandler(on_ctrl_event, true)
}

stopping :: proc() -> bool {
	return intrinsics.atomic_load(&daemon_stop_flag)
}
