package vitals

// The TUI's terminal (term.zig's Term.enter/leave/size and tui.zig's
// signal handlers). Native: the state and the handlers are C in
// src/cinterop/vsys.h, because handlers must not run Kotlin code. JVM:
// termios and ioctl through FFM; signals are the JVM's (a shutdown hook
// restores the terminal on SIGTERM/SIGINT/SIGHUP; a resize is noticed by
// asking for the size on each loop; ^Z stops without giving the terminal
// back, see docs/COMPARISON.md).

expect object Tty {
    /** Term.enter: save fd 0's mode if it is a terminal, then raw mode (no ICANON/ECHO, VMIN 1), the alternate screen, hidden cursor and, when `mouse` and fd 1 is a terminal, mouse reporting. */
    fun enter(mouse: Boolean)
    /** Term.leave: mouse off, main screen, cursor, saved mode. Nothing if not entered. */
    fun leave()
    fun isActive(): Boolean
    fun mouseActive(): Boolean
    /** [columns, rows] of fd 1, or null when it is not a terminal (callers use 80x24). */
    fun size(): IntArray?
    /** The TUI's handlers: WINCH/TERM/INT/HUP/QUIT write to `wake` (all but WINCH also set quit), TSTP gives the terminal back and retakes it on fg, CONT retakes it, crashes restore it first. */
    fun installSignals(wake: Sock?)
    fun uninstallSignals()
    fun quitRequested(): Boolean
    /** True once after a SIGCONT (repaint every cell). */
    fun takeRedraw(): Boolean
}

// ---- threads (the fleet's name lookups, the JVM's stdin reader)

expect fun startThread(name: String, block: () -> Unit)

expect class VLock() {
    fun lock()
    fun unlock()
}

inline fun <T> VLock.locked(f: () -> T): T {
    lock()
    try { return f() } finally { unlock() }
}
