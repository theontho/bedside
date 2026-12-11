package vitals

actual object Tty {
    actual fun enter(mouse: Boolean) = vsys.vsys_term_enter(if (mouse) 1 else 0)
    actual fun leave() = vsys.vsys_term_leave()
    actual fun isActive(): Boolean = vsys.vsys_term_active() != 0
    actual fun mouseActive(): Boolean = vsys.vsys_term_mouse_active() != 0
    actual fun size(): IntArray? {
        val v = vsys.vsys_term_size()
        if (v == 0) return null
        return intArrayOf(v ushr 16, v and 0xffff)
    }
    actual fun installSignals(wake: Sock?) = vsys.vsys_tui_install((wake as NSock?)?.fd ?: -1)
    actual fun uninstallSignals() = vsys.vsys_tui_uninstall()
    actual fun quitRequested(): Boolean = vsys.vsys_tui_quit() != 0
    actual fun takeRedraw(): Boolean = vsys.vsys_tui_take_redraw() != 0
}
