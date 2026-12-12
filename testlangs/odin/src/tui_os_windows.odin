#+build windows
// Windows console signal handling, event polling, and process stats for the TUI.
package vitals

import "core:c"
import win "core:sys/windows"

foreign import win_tui_kernel32 "system:kernel32.lib"

@(default_calling_convention = "stdcall")
foreign win_tui_kernel32 {
	@(link_name = "SetConsoleCtrlHandler")
	win_tui_SetConsoleCtrlHandler :: proc(handler: proc "stdcall" (ctrl_type: win.DWORD) -> win.BOOL, add: win.BOOL) -> win.BOOL ---
	@(link_name = "GetNumberOfConsoleInputEvents")
	win_tui_GetNumberOfConsoleInputEvents :: proc(hConsoleInput: win.HANDLE, lpcNumberOfEvents: ^win.DWORD) -> win.BOOL ---
	@(link_name = "GetProcessTimes")
	win_tui_GetProcessTimes :: proc(
		hProcess: win.HANDLE,
		lpCreationTime: ^win.FILETIME,
		lpExitTime: ^win.FILETIME,
		lpKernelTime: ^win.FILETIME,
		lpUserTime: ^win.FILETIME,
	) -> win.BOOL ---
}

@(private = "file")
win_tui_ctrl_handler :: proc "stdcall" (ctrl_type: win.DWORD) -> win.BOOL {
	if ctrl_type == 0 || ctrl_type == 1 || ctrl_type == 2 { // CTRL_C, CTRL_BREAK, CTRL_CLOSE
		tui_quit = true
		return true
	}
	return false
}

tui_os_init :: proc(app: ^App) {
	_ = app
	win_tui_SetConsoleCtrlHandler(win_tui_ctrl_handler, true)
}

tui_wait_events :: proc(app: ^App, timeout: c.int, kb: []u8) -> (n_keys: int, woken: bool, conn_ready: bool, fleet_dirty: bool, quit: bool) {
	pfds: [1 + FLEET_MAX_HOSTS]Poll_Fd
	np := 0
	has_conn := app.conn != nil && app.conn.fd != INVALID_SOCK
	conn_idx := -1
	if has_conn {
		conn_idx = np
		pfds[np] = pollfd_make(app.conn.fd, true, false)
		np += 1
	}
	fleet_start := np
	if app.fleet != nil do np += fleet_fds(app.fleet, pfds[fleet_start:])

	hin := win.GetStdHandle(win.STD_INPUT_HANDLE)
	deadline := mono_ns() + u64(max(timeout, 0)) * 1_000_000
	for {
		if tui_quit do return 0, false, false, false, true
		// Check console input without blocking
		if hin != nil && hin != win.INVALID_HANDLE_VALUE {
			nev: win.DWORD
			if win_tui_GetNumberOfConsoleInputEvents(hin, &nev) && nev > 0 {
				got: win.DWORD
				if win.ReadFile(hin, raw_data(kb), win.DWORD(len(kb)), &got, nil) && got > 0 {
					n_keys = int(got)
					break
				}
			}
		}
		now := mono_ns()
		rem_ms := now < deadline ? c.int((deadline - now) / 1_000_000) : 0
		slice_ms := min(rem_ms, c.int(25))
		if np > 0 {
			n := sock_poll(pfds[:np], slice_ms)
			if n > 0 {
				if conn_idx >= 0 && (pollfd_has_in(pfds[conn_idx]) || pollfd_has_err(pfds[conn_idx])) {
					conn_ready = true
				}
				if app.fleet != nil {
					if fleet_handle(app.fleet, pfds[fleet_start:np]) do fleet_dirty = true
				}
				break
			}
		} else if slice_ms > 0 {
			if hin != nil && hin != win.INVALID_HANDLE_VALUE {
				r := win.WaitForSingleObject(hin, win.DWORD(slice_ms))
				if r == win.WAIT_OBJECT_0 do continue
			} else {
				win.Sleep(win.DWORD(slice_ms))
			}
		}
		if mono_ns() >= deadline do break
	}
	if app.fleet != nil {
		if fleet_tick(app.fleet) do fleet_dirty = true
	}
	return
}

tui_print_stats :: proc(t0: u64, frames: u64, bytes_out: u64) {
	cr, ex, kr, us: win.FILETIME
	cpu_us: i64 = 0
	if win_tui_GetProcessTimes(win.GetCurrentProcess(), &cr, &ex, &kr, &us) {
		kt := (u64(kr.dwHighDateTime) << 32) | u64(kr.dwLowDateTime)
		ut := (u64(us.dwHighDateTime) << 32) | u64(us.dwLowDateTime)
		cpu_us = i64((kt + ut) / 10)
	}
	wall_s := max(f64(mono_ns() - t0) / 1e9, 0.001)
	eprintf("tui: %ss wall, %d ms CPU (%s%% of a core), %d frames, %d bytes out\n", ff(wall_s, 1), cpu_us / 1000, ff(f64(cpu_us) / 1e4 / wall_s, 3), frames, bytes_out)
}
