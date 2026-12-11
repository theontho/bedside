package vitals

import java.lang.foreign.Arena
import java.lang.foreign.FunctionDescriptor
import java.lang.foreign.Linker
import java.lang.foreign.MemorySegment
import vitals.Ffm.I
import vitals.Ffm.J
import vitals.Ffm.P

// The TUI's terminal on the JVM: termios and TIOCGWINSZ through FFM.
// java.base has no signal API, so: the JVM's own SIGTERM/SIGINT/SIGHUP
// handling runs a shutdown hook that leaves the terminal; SIGWINCH is
// replaced by a thread that checks the size every 100 ms and wakes the
// loop on a change; ^Z (SIGTSTP) stops the JVM without giving the
// terminal back (the terminal is still in the TUI's mode after fg, so the
// next frame repaints it).

actual object Tty {
    private val tcgetattrH = Ffm.fn("tcgetattr", FunctionDescriptor.of(I, I, P))
    private val tcsetattrH = Ffm.fn("tcsetattr", FunctionDescriptor.of(I, I, I, P))
    private val ioctlH = Ffm.fn("ioctl", FunctionDescriptor.of(I, I, J, P), Linker.Option.firstVariadicArg(2))

    // termios layouts: macOS tcflag_t is 8 bytes, Linux 4
    private val termiosSize = if (Ffm.isMac) 72L else 60L
    private val lflagOff = if (Ffm.isMac) 24L else 12L
    private val ccOff = if (Ffm.isMac) 32L else 17L
    private val vmin = if (Ffm.isMac) 16 else 6
    private val vtime = if (Ffm.isMac) 17 else 5
    private val icanon = if (Ffm.isMac) 0x100L else 0x2L
    private val echo = 0x8L
    private const val TCSAFLUSH = 2
    private val tiocgwinsz = if (Ffm.isMac) 0x40087468L else 0x5413L

    private val arena = Arena.ofShared()
    private var saved: MemorySegment? = null
    @Volatile private var active = false
    private var mouse = false
    @Volatile private var mouseOn = false
    @Volatile private var quit = false
    @Volatile private var redraw = false
    private var hookInstalled = false
    private var watcher = false

    private val mouseOnSeq = "\u001b[?1000h\u001b[?1002h\u001b[?1006h".toBytes()
    private val mouseOffSeq = "\u001b[?1006l\u001b[?1002l\u001b[?1000l".toBytes()
    private val screenOn = "\u001b[?1049h\u001b[?25l".toBytes()
    private val screenOff = "\u001b[0m\u001b[?25h\u001b[?1049l".toBytes()

    private fun lflag(m: MemorySegment): Long = if (Ffm.isMac) m.get(J, lflagOff) else m.get(I, lflagOff).toLong()
    private fun setLflag(m: MemorySegment, v: Long) = if (Ffm.isMac) m.set(J, lflagOff, v) else m.set(I, lflagOff, v.toInt())

    private fun enterTty(outTty: Boolean) {
        saved?.let { s0 ->
            val tio = arena.allocate(termiosSize)
            MemorySegment.copy(s0, 0, tio, 0, termiosSize)
            setLflag(tio, lflag(tio) and (icanon or echo).inv())
            tio.set(Ffm.B, ccOff + vmin, 1)
            tio.set(Ffm.B, ccOff + vtime, 0)
            tcsetattrH!!.invokeExact(0, TCSAFLUSH, tio) as Int
        }
        var b = screenOn
        mouseOn = mouse && outTty
        if (mouseOn) b += mouseOnSeq
        active = true
        Os.writeFd(1, b)
    }

    private fun rawLost(): Boolean {
        if (saved == null) return false
        return Arena.ofConfined().use { a ->
            val tio = a.allocate(termiosSize)
            tcgetattrH!!.invokeExact(0, tio) as Int == 0 && (lflag(tio) and (icanon or echo)) != 0L
        }
    }

    private fun reraw(s0: MemorySegment) {
        val tio = arena.allocate(termiosSize)
        MemorySegment.copy(s0, 0, tio, 0, termiosSize)
        setLflag(tio, lflag(tio) and (icanon or echo).inv())
        tio.set(Ffm.B, ccOff + vmin, 1)
        tio.set(Ffm.B, ccOff + vtime, 0)
        tcsetattrH!!.invokeExact(0, TCSAFLUSH, tio) as Int
    }

    actual fun enter(mouse: Boolean) {
        this.mouse = mouse
        if (Os.isatty(0)) {
            val tio = arena.allocate(termiosSize)
            if (tcgetattrH!!.invokeExact(0, tio) as Int == 0) saved = tio
        }
        synchronized(this) {
            if (!hookInstalled) {
                hookInstalled = true
                Runtime.getRuntime().addShutdownHook(Thread { leave() })
            }
        }
        enterTty(Os.isatty(1))
    }

    @Synchronized
    actual fun leave() {
        if (!active) return
        var b = ByteArray(0)
        if (mouseOn) b += mouseOffSeq
        b += screenOff
        Os.writeFd(1, b)
        mouseOn = false
        active = false
        saved?.let { tcsetattrH!!.invokeExact(0, TCSAFLUSH, it) as Int }
    }

    actual fun isActive(): Boolean = active
    actual fun mouseActive(): Boolean = mouseOn

    actual fun size(): IntArray? = Arena.ofConfined().use { a ->
        val ws = a.allocate(8)
        val r = ioctlH!!.invokeExact(1, tiocgwinsz, ws) as Int
        val row = ws.get(Ffm.S, 0).toInt() and 0xffff
        val col = ws.get(Ffm.S, 2).toInt() and 0xffff
        if (r == 0 && col > 0 && row > 0) intArrayOf(col, row) else null
    }

    actual fun installSignals(wake: Sock?) {
        if (watcher) return
        watcher = true
        val x = byteArrayOf('x'.code.toByte())
        // SIGWINCH stand-in: wake the loop when the size changes
        startThread("winch") {
            var last = size()
            while (watcher) {
                Thread.sleep(100)
                val now = size()
                if (!(now contentEquals last)) {
                    last = now
                    wake?.write(x, 0, 1)
                }
                // ^Z stops the JVM without giving the terminal back, and the
                // shell puts its own (canonical, echoing) mode on the
                // terminal; after fg, take raw mode again and repaint
                // (native does this in its SIGCONT handler)
                if (active && rawLost()) {
                    synchronized(this) { if (active) saved?.let { reraw(it) } }
                    redraw = true
                    wake?.write(x, 0, 1)
                }
            }
        }
    }

    actual fun uninstallSignals() { watcher = false }
    actual fun quitRequested(): Boolean = quit
    actual fun takeRedraw(): Boolean {
        val r = redraw
        redraw = false
        return r
    }
}
