#+build linux, darwin
// Unix signal handling, wake pipe, poll loop, and rusage stats for the TUI.
package vitals

import "core:c"
import "core:sys/posix"

@(private = "file")
tui_wake_fd: posix.FD = -1

SIGWINCH :: posix.Signal(28)

@(private = "file")
wake :: proc "contextless" () {
	if tui_wake_fd >= 0 {
		x := u8('x')
		posix.write(tui_wake_fd, &x, 1)
	}
}

@(private = "file")
on_signal :: proc "c" (sig: posix.Signal) {
	if sig != SIGWINCH do tui_quit = true // TERM, INT, HUP, QUIT
	wake()
}

// ^Z: give the terminal back (mouse reporting off, main screen, the saved
// mode), stop as the default action would, and take it again on fg. When
// the stop is discarded (an orphaned process group) the terminal is taken
// back at once.
@(private = "file")
on_tstp :: proc "c" (sig: posix.Signal) {
	if tui_active_term != nil do term_leave(tui_active_term)
	act: posix.sigaction_t
	act.sa_handler = auto_cast posix.SIG_DFL
	posix.sigaction(.SIGTSTP, &act, nil)
	set: posix.sigset_t
	posix.sigemptyset(&set)
	posix.sigaddset(&set, .SIGTSTP)
	posix.sigprocmask(.UNBLOCK, &set, nil)
	posix.raise(.SIGTSTP) // stops here until fg
	act.sa_handler = on_tstp
	posix.sigaction(.SIGTSTP, &act, nil)
	retake()
}

// fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
// terminal again if it was given back.
@(private = "file")
on_cont :: proc "c" (sig: posix.Signal) {
	retake()
}

@(private = "file")
retake :: proc "contextless" () {
	if t := tui_active_term; t != nil && !t.active do term_enter_tty(t, bool(posix.isatty(t.fd_out)))
	tui_redraw_all = true
	wake()
}

// A crash (a failed bounds check traps): restore the terminal, then die of
// the same signal.
@(private = "file")
on_crash :: proc "c" (sig: posix.Signal) {
	tui_emergency_restore()
	dfl: posix.sigaction_t
	dfl.sa_handler = auto_cast posix.SIG_DFL
	posix.sigaction(sig, &dfl, nil)
	posix.raise(sig)
}

tui_os_init :: proc(app: ^App) {
	p: [2]posix.FD
	if posix.pipe(&p) == .OK {
		app.wake = {FD(p[0]), FD(p[1])}
		tui_wake_fd = p[1]
		sock_set_nonblock(app.wake[1], true)
		sock_set_nonblock(app.wake[0], true)
	}
	act: posix.sigaction_t
	act.sa_handler = on_signal
	for sg in ([?]posix.Signal{SIGWINCH, .SIGTERM, .SIGINT, .SIGHUP, .SIGQUIT}) do posix.sigaction(sg, &act, nil)
	act.sa_handler = on_tstp
	posix.sigaction(.SIGTSTP, &act, nil)
	act.sa_handler = on_cont
	posix.sigaction(.SIGCONT, &act, nil)
	act.sa_handler = on_crash
	for sg in ([?]posix.Signal{.SIGSEGV, .SIGBUS, .SIGILL, .SIGFPE, .SIGABRT, .SIGTRAP}) do posix.sigaction(sg, &act, nil)
}

tui_wait_events :: proc(app: ^App, timeout: c.int, kb: []u8) -> (n_keys: int, woken: bool, conn_ready: bool, fleet_dirty: bool, quit: bool) {
	pfds: [3 + FLEET_MAX_HOSTS]Poll_Fd
	np := 0
	pfds[np] = pollfd_make(Sock(0), true, false)
	np += 1
	pfds[np] = pollfd_make(Sock(app.wake[0]), true, false)
	np += 1
	pfds[np] = pollfd_make(app.conn != nil ? app.conn.fd : INVALID_SOCK, true, false)
	np += 1
	if app.fleet != nil do np += fleet_fds(app.fleet, pfds[3:])
	sock_poll(pfds[:np], timeout)
	// the terminal went away: leave instead of spinning
	if pollfd_has_err(pfds[0]) && !pollfd_has_in(pfds[0]) do return 0, false, false, false, true
	if pollfd_has_in(pfds[0]) {
		n := posix.read(0, raw_data(kb), len(kb))
		if n < 0 && posix.errno() == .EINTR do return 0, false, false, false, false
		if n <= 0 do return 0, false, false, false, true
		n_keys = int(n)
	}
	if pollfd_has_in(pfds[1]) {
		wb: [64]u8
		posix.read(posix.FD(app.wake[0]), &wb[0], len(wb))
		woken = true
	}
	if app.fleet != nil {
		if fleet_handle(app.fleet, pfds[3:np]) do fleet_dirty = true
		if fleet_tick(app.fleet) do fleet_dirty = true
	}
	if app.conn != nil && (pollfd_has_in(pfds[2]) || pollfd_has_err(pfds[2])) {
		conn_ready = true
	}
	return
}

tui_print_stats :: proc(t0: u64, frames: u64, bytes_out: u64) {
	ru: posix.rusage
	posix.getrusage(.SELF, &ru)
	cpu_us := (i64(ru.ru_utime.tv_sec) + i64(ru.ru_stime.tv_sec)) * 1_000_000 + i64(ru.ru_utime.tv_usec) + i64(ru.ru_stime.tv_usec)
	wall_s := f64(mono_ns() - t0) / 1e9
	rss_kib := IS_MACOS ? i64(ru.ru_maxrss) / 1024 : i64(ru.ru_maxrss)
	eprintf("tui: %ss wall, %d ms CPU (%s%% of a core), max RSS %d KiB, %d frames, %d bytes out\n", ff(wall_s, 1), cpu_us / 1000, ff(f64(cpu_us) / 1e4 / wall_s, 3), rss_kib, frames, bytes_out)
}
