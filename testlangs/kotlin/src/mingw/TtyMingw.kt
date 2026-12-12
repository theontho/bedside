package vitals

actual object Tty {
    actual fun enter(mouse: Boolean) = vsys_win.vsys_win_term_enter(if (mouse) 1 else 0)
    actual fun leave() = vsys_win.vsys_win_term_leave()
    actual fun isActive(): Boolean = vsys_win.vsys_win_term_active() != 0
    actual fun mouseActive(): Boolean = vsys_win.vsys_win_term_mouse_active() != 0
    actual fun size(): IntArray? {
        val v = vsys_win.vsys_win_term_size()
        if (v == 0) return null
        return intArrayOf(v ushr 16, v and 0xffff)
    }
    actual fun installSignals(wake: Sock?) = vsys_win.vsys_win_tui_install()
    actual fun uninstallSignals() = vsys_win.vsys_win_tui_uninstall()
    actual fun quitRequested(): Boolean = vsys_win.vsys_win_tui_quit() != 0
    actual fun takeRedraw(): Boolean = false
}
