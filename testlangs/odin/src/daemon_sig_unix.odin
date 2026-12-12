#+build linux, darwin
// Unix signal handling for the daemon.
package vitals

import "base:intrinsics"
import "core:sys/posix"

@(private = "file")
daemon_stop_flag: bool

@(private = "file")
on_daemon_signal :: proc "c" (_: posix.Signal) {
	intrinsics.atomic_store(&daemon_stop_flag, true)
}

install_signals :: proc() {
	act: posix.sigaction_t
	act.sa_handler = on_daemon_signal
	posix.sigaction(.SIGTERM, &act, nil)
	posix.sigaction(.SIGINT, &act, nil)
	posix.signal(.SIGPIPE, auto_cast posix.SIG_IGN)
}

stopping :: proc() -> bool {
	return intrinsics.atomic_load(&daemon_stop_flag)
}
