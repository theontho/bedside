package vitals

import vitals.Tui.Mode
import vitals.Tui.Nav
import vitals.Tui.UiStyle

// tui.zig, part 4: keys, mouse, the main loop, --dump and main.

const val KEY_PEND_MAX = 32
/** bytes per read of the terminal */
const val READ_MAX = 1024
/** lines a wheel step scrolls the host view */
const val WHEEL_LINES = 3
/** a lone ESC and the read after it are one sequence within this time */
const val ESC_JOIN_NS = 50_000_000L

enum class MouseEv { press, release, drag, move, wheel_up, wheel_down, other }

/** A mouse report; 0-based cell coordinates. */
data class Mouse(val ev: MouseEv, val button: Int = 0, val x: Int, val y: Int) {
    companion object {
        /** From the button byte, 1-based coordinates and, for SGR, whether the final was 'm'. */
        fun decode(cb: Long, x1: Long, y1: Long, released: Boolean): Mouse {
            val x = clampI(x1 - 1)
            val y = clampI(y1 - 1)
            val btn = (cb and 3).toInt()
            if (cb and 64 != 0L && cb and 128 == 0L) {
                val ev = when (btn) {
                    0 -> MouseEv.wheel_up
                    1 -> MouseEv.wheel_down
                    else -> MouseEv.other
                }
                return Mouse(ev, 0, x, y)
            }
            if (cb and 128 != 0L) return Mouse(MouseEv.other, 0, x, y)
            if (cb and 32 != 0L) return Mouse(if (btn == 3) MouseEv.move else MouseEv.drag, btn, x, y)
            if (released) return Mouse(MouseEv.release, btn, x, y)
            if (btn == 3) return Mouse(MouseEv.release, 0, x, y)
            return Mouse(MouseEv.press, btn, x, y)
        }

        private fun clampI(v: Long): Int = if (v < 0) 0 else if (v > Int.MAX_VALUE) Int.MAX_VALUE else v.toInt()
    }
}

enum class KeyKind { byte, csi, ss3, mouse, ignored, incomplete }

/** A parsed key: kind and length; byte (byte), params/final (csi), final (ss3), mouse. */
class PKey(val kind: KeyKind, val len: Int, val byte: Int = 0, val params: String = "", val final: Int = 0, val mouse: Mouse? = null)

object Keys {
    /** "<b;x;y" with final M or m. */
    fun parseSgrMouse(params: String, final: Int): Mouse? {
        if (params.length < 2 || params[0] != '<') return null
        val parts = params.substring(1).split(';')
        if (parts.size != 3) return null
        val v = LongArray(3)
        for (i in 0 until 3) v[i] = parseU32(parts[i]) ?: return null
        return Mouse.decode(v[0], v[1], v[2], final == 'm'.code)
    }

    /** The next key in b[from..] (non-empty) and its length. */
    fun parseKey(b: String, from: Int = 0): PKey {
        val n = b.length - from
        fun at(i: Int) = b[from + i].code and 0xff
        if (at(0) != 0x1b) return PKey(KeyKind.byte, 1, byte = at(0))
        if (n == 1) return PKey(KeyKind.ignored, 1)
        when (at(1)) {
            '['.code -> {
                if (n >= 3 && at(2) == 'M'.code) {
                    if (n < 6) return PKey(KeyKind.incomplete, n)
                    if (at(3) < 32 || at(4) <= 32 || at(5) <= 32) return PKey(KeyKind.ignored, 6)
                    return PKey(KeyKind.mouse, 6, mouse = Mouse.decode((at(3) - 32).toLong(), (at(4) - 32).toLong(), (at(5) - 32).toLong(), false))
                }
                var i = 2
                while (i < n && at(i) >= 0x30 && at(i) <= 0x3f) i++
                val pend = i
                while (i < n && at(i) >= 0x20 && at(i) <= 0x2f) i++
                if (i == n) return PKey(KeyKind.incomplete, n)
                if (at(i) >= 0x40 && at(i) <= 0x7e) {
                    val params = b.substring(from + 2, from + pend)
                    if (params.isNotEmpty() && params[0] == '<' && (at(i) == 'M'.code || at(i) == 'm'.code)) {
                        val m = parseSgrMouse(params, at(i)) ?: return PKey(KeyKind.ignored, i + 1)
                        return PKey(KeyKind.mouse, i + 1, mouse = m)
                    }
                    return PKey(KeyKind.csi, i + 1, params = params, final = at(i))
                }
                return PKey(KeyKind.ignored, i)
            }
            'O'.code -> {
                var i = 2
                while (i < n && (at(i) in '0'.code..'9'.code || at(i) == ';'.code)) i++
                if (i == n) return PKey(KeyKind.incomplete, n)
                if (at(i) >= 0x40 && at(i) <= 0x7e) return PKey(KeyKind.ss3, i + 1, final = if (i == 2) at(i) else 0)
                return PKey(KeyKind.ignored, i)
            }
            0x1b -> return PKey(KeyKind.ignored, 1)
            else -> return PKey(KeyKind.ignored, 2)
        }
    }

    /** Set by q / ^C (and checked with Tty.quitRequested for signals). */
    var quitFlag = false
}

/** Returns true when the screen needs a redraw. */
fun App.onKeys(keysIn: String): Boolean {
    var keys = keysIn
    if (keyPend.length == 1 && satSub(Os.monoNs(), keyPendNs) > ESC_JOIN_NS) keyPend = ""
    if (keyPend.isNotEmpty()) {
        val n = minOf(keysIn.length, KEY_PEND_MAX + READ_MAX - keyPend.length)
        keys = keyPend + keysIn.substring(0, n)
        keyPend = ""
    }
    var i = 0
    var changed = false
    while (i < keys.length) {
        if (keys[i].code == 0x1b && i + 1 == keys.length) {
            keyPend = "\u001b"
            keyPendNs = Os.monoNs()
            break
        }
        val pk = Keys.parseKey(keys, i)
        when (pk.kind) {
            KeyKind.mouse -> {
                i += pk.len
                if (onMouse(pk.mouse!!)) changed = true
                continue
            }
            KeyKind.incomplete -> {
                if (pk.len <= KEY_PEND_MAX) keyPend = keys.substring(i, i + pk.len)
                break
            }
            KeyKind.ignored -> {
                i += pk.len
                continue
            }
            KeyKind.csi, KeyKind.ss3 -> {
                i += pk.len
                if (onSequence(pk)) changed = true
                continue
            }
            KeyKind.byte -> {}
        }
        val k = pk.byte
        i += pk.len
        if (pv.wantProcs && !showJobs && !showFleet && pv.onKey(k, info)) {
            changed = true
            continue
        }
        when (k) {
            'q'.code, 'Q'.code, 3 -> Keys.quitFlag = true
            '\t'.code -> nextHost()
            '+'.code, '='.code, 'z'.code -> zoom(-1)
            '-'.code, '_'.code, 'Z'.code -> zoom(1)
            'h'.code -> scroll(1)
            'l'.code -> scroll(-1)
            'L'.code, 'g'.code -> {
                mode = Mode.live
                offset = 0
            }
            'j'.code, 'J'.code -> {
                showJobs = !showJobs
                jobs.lastReqNs = 0
            }
            'r'.code -> {
                backoffMs = 0
                reconnectAtNs = 0
                connectHost()
            }
            'b'.code, 'B'.code -> {
                style = if (style == UiStyle.classic) UiStyle.btop else UiStyle.classic
                layout.valid = false
                if (mode != Mode.live) zDirty = true
            }
            's'.code, 'S'.code -> netSync = !netSync
            'o'.code, 'O'.code -> {
                if (style != UiStyle.btop || !panelsAvail()) continue
                panelsFlip = !panelsFlip
                pv.scroll = 0
            }
            'f'.code, 'F'.code -> toggleFleet()
            'p'.code, 'P'.code -> {
                Tui.privacy = (Tui.privacy + 1) % 3
                layout.valid = false
            }
            in '1'.code..'9'.code -> {
                val idx = k - '1'.code
                if (showFleet && idx < hosts.size) toggleFleet()
                if (idx < hosts.size && idx != hostI) {
                    hostI = idx
                    connectHost()
                }
            }
            else -> continue
        }
        changed = true
    }
    return changed
}

/** Arrows, shift-tab, page keys and Home/End; other sequences are ignored. */
fun App.onSequence(key: PKey): Boolean {
    val a = key.final
    val params = if (key.kind == KeyKind.csi) key.params else ""
    if (params.isEmpty()) {
        when (a) {
            'D'.code -> scroll(1)
            'C'.code -> scroll(-1)
            'Z'.code -> if (key.kind == KeyKind.csi) prevHost() else return false
            'A'.code -> return nav(Nav.up, false)
            'B'.code -> return nav(Nav.down, false)
            'H'.code -> return nav(Nav.home, true)
            'F'.code -> return nav(Nav.end, true)
            else -> return false
        }
        return true
    }
    if (key.kind != KeyKind.csi) return false
    if (params == "1;2" && (a == 'A'.code || a == 'B'.code)) return nav(if (a == 'A'.code) Nav.up else Nav.down, true)
    if (a != '~'.code) return false
    return when (params) {
        "5" -> nav(Nav.page_up, false)
        "6" -> nav(Nav.page_down, false)
        "5;2" -> nav(Nav.page_up, true)
        "6;2" -> nav(Nav.page_down, true)
        "1", "7" -> nav(Nav.home, true)
        "4", "8" -> nav(Nav.end, true)
        else -> false
    }
}

/** Wheel, clicks (on release where pressed) and drags. */
fun App.onMouse(m: Mouse): Boolean {
    when (m.ev) {
        MouseEv.wheel_up, MouseEv.wheel_down -> {
            val up = m.ev == MouseEv.wheel_up
            if (showFleet) return nav(if (up) Nav.up else Nav.down, false)
            val over = hits.at(m.x, m.y)
            val onProcs = over == Act.PROCS
            var moved = false
            for (k in 0 until WHEEL_LINES) if (nav(if (up) Nav.up else Nav.down, !onProcs)) moved = true
            return moved
        }
        MouseEv.press -> {
            if (m.button != 0) return false
            press = Press(m.x, m.y, m.y, false, 0, hits.at(m.x, m.y))
            return false
        }
        MouseEv.drag -> {
            val p = press ?: return false
            if (m.button != 0 || m.y == p.lastY) return false
            val d = p.lastY - m.y
            p.lastY = m.y
            p.moved = true
            return dragBy(d, p)
        }
        MouseEv.release -> {
            val p = press ?: return false
            press = null
            if (p.moved) return false
            val t = p.target
            if (t == Act.NONE) return false
            val r = hits.at(m.x, m.y)
            if (r == Act.NONE) return false
            if (t != r) return false
            return act(t)
        }
        else -> return false
    }
}

fun App.dragBy(d: Int, p: Press): Boolean {
    if (showFleet) {
        val f = fleet ?: return false
        p.acc += d
        val rh = maxOf(f.grid.rowH(0), 1)
        var moved = false
        while (p.acc >= rh) { moved = nav(Nav.down, false) || moved; p.acc -= rh }
        while (p.acc <= -rh) { moved = nav(Nav.up, false) || moved; p.acc += rh }
        return moved
    }
    val onProcs = p.target == Act.PROCS
    var moved = false
    for (k in 0 until kotlin.math.abs(d)) moved = nav(if (d > 0) Nav.down else Nav.up, !onProcs) || moved
    return moved
}

/** A click on a target: the key it stands for, the host, or scrolling. */
fun App.act(a: Int): Boolean {
    if (a == Act.PROCS) return false
    if (Act.isKey(a)) return onKeys(Act.value(a).toChar().toString())
    if (Act.isHost(a)) {
        val idx = Act.value(a)
        if (idx >= hosts.size) return false
        if (showFleet) toggleFleet()
        if (idx != hostI) {
            hostI = idx
            connectHost()
        }
        return true
    }
    if (Act.isNav(a)) return nav(Nav.entries[Act.value(a)], true)
    return false
}

// ---------------------------------------------------------------- main loop

fun App.run() {
    Tty.enter(mouse)
    tty = true
    try {
        val pipe = try { Net.pipe() } catch (e: Throwable) { null }
        if (pipe != null) {
            pipe[1].setNonblocking(true)
            pipe[0].setNonblocking(true)
            wake = pipe
        }
        Tty.installSignals(pipe?.get(1))
        val stdin = Net.stdin()
        connectHost()
        var nextLocalNs = Os.monoNs() + 300_000_000L
        var dirty = true
        var lastAgeS = 0L
        val reqs = ArrayList<PollReq>(8)
        val rIn = PollReq(stdin, Ev.IN)
        val rWake = if (pipe != null) PollReq(pipe[0], Ev.IN) else null
        val kb = ByteArray(READ_MAX)
        val wb = ByteArray(64)
        while (!Keys.quitFlag && !Tty.quitRequested()) {
            val sz = Tty.size() ?: intArrayOf(80, 24)
            if (sz[0] != scr.w || sz[1] != scr.h) {
                scr.resize(sz[0], sz[1])
                dirty = true
                if (mode != Mode.live) zDirty = true
            }
            if (mode != Mode.live && (zDirty || Os.monoNs() - zLastNs > 30_000_000_000L)) refreshZoom(graphWidth())
            if (!haveData && conn != null && !slowPainted && satSub(Os.monoNs(), connectNs) > 10_000_000_000L) {
                slowPainted = true
                dirty = true
            }
            if ((cachedAt != 0L || jobs.cachedAt != 0L || showFleet) && Os.now() != lastAgeS) {
                lastAgeS = Os.now()
                dirty = true
            }
            if (Tty.takeRedraw()) {
                scr.full = true
                dirty = true
            }
            if (dirty) {
                draw()
                bytesOut += scr.flush()
                frames++
                dirty = false
            }
            conn?.let { if (showJobs) jobs.maybeRequest(it) }
            conn?.let { if (!showJobs && !showFleet) pv.maybeRequest(it, info, intervalS) }
            reqs.clear()
            rIn.revents = 0
            reqs.add(rIn)
            if (rWake != null) { rWake.revents = 0; reqs.add(rWake) }
            val cn0 = conn
            var rConn: PollReq? = null
            if (cn0 != null) { rConn = PollReq(cn0.sock, Ev.IN); reqs.add(rConn) }
            val fleetFrom = reqs.size
            fleet?.fds(reqs)
            val fleetTo = reqs.size
            var timeout = 1000
            fleet?.let { timeout = minOf(timeout, it.timeoutMs()) }
            if (local != null) {
                val now = Os.monoNs()
                timeout = if (nextLocalNs > now) ((nextLocalNs - now) / 1_000_000 + 1).toInt() else 0
            }
            if (reconnectAtNs != 0L) {
                val now = Os.monoNs()
                val until = if (reconnectAtNs > now) ((reconnectAtNs - now) / 1_000_000 + 1).toInt() else 0
                timeout = minOf(timeout, until)
            }
            Net.poll(reqs, timeout)
            if (rIn.revents and (Ev.HUP or Ev.ERR) != 0 && rIn.revents and Ev.IN == 0) break
            if (rIn.revents and Ev.IN != 0) {
                val n = stdin.read(kb, 0, kb.size)
                if (n == AGAIN) continue
                if (n <= 0) break
                if (onKeys(bs(kb, 0, n))) dirty = true
            }
            if (rWake != null && rWake.revents and Ev.IN != 0) {
                pipe!![0].read(wb, 0, wb.size)
                dirty = true
            }
            fleet?.let {
                if (it.handle(reqs, fleetFrom, fleetTo) && showFleet) dirty = true
                if (it.tick() && showFleet) dirty = true
            }
            if (conn != null && conn!!.broken) {
                connLost("closed")
                dirty = true
            }
            val cn = conn
            if (cn != null && rConn != null && cn === cn0 && rConn.revents and (Ev.IN or Ev.HUP) != 0) {
                try {
                    if (!cn.fill(0)) connLost("closed")
                    else {
                        lastFrameNs = Os.monoNs()
                        drainFrames()
                    }
                } catch (e: VErr) {}
                dirty = true
            }
            if (conn != null) {
                val quiet = maxOf(3L * intervalS * 1_000_000_000L, 10_000_000_000L)
                if (satSub(Os.monoNs(), lastFrameNs) > quiet) {
                    connLost("went silent")
                    dirty = true
                }
            }
            if (reconnectAtNs != 0L && Os.monoNs() >= reconnectAtNs) {
                reconnectAtNs = 0
                connectHost()
                dirty = true
            }
            if (local != null && Os.monoNs() >= nextLocalNs) {
                localSample()
                nextLocalNs = Os.monoNs() + intervalS.toLong() * 1_000_000_000L
                dirty = true
            }
        }
    } finally {
        Tty.uninstallSignals()
        Tty.leave()
    }
}

/** Render frames as plain text (testing/screenshots): `vitals --dump 120x40`. */
fun App.dump(spec: String, frames: Int) {
    val sz = Tui.parseDumpSize(spec) ?: verr("BadSize")
    val w = sz[0]
    val h = sz[1]
    scr.resize(w, h)
    if (!showFleet) connectHost()
    val out = Out()
    try {
        for (fr in 0 until frames) {
            if (showFleet) fleet?.gather(3000)
            val until = Os.monoNs() + 2_500_000_000L
            while (!showFleet && Os.monoNs() < until) {
                val cn = conn
                if (local != null) {
                    localSample()
                    Os.sleepMs(intervalS * 1000L)
                } else if (cn != null) {
                    if (showJobs) jobs.maybeRequest(cn)
                    try { cn.fill(200) } catch (e: VErr) {}
                    drainFrames()
                } else Os.sleepMs(50)
            }
            if (mode != Mode.live) {
                refreshZoom(graphWidth())
                val cn = conn
                if (cn != null) {
                    val tEnd = Os.monoNs() + 3_000_000_000L
                    while (z.n == 0 && Os.monoNs() < tEnd) {
                        try { cn.fill(200) } catch (e: VErr) {}
                        drainFrames()
                    }
                }
            }
            draw()
            if (Tui.dumpScroll > 0) {
                val ds = minOf(Tui.dumpScroll, Int.MAX_VALUE.toLong()).toInt()
                if (showFleet) fleet?.scroll = ds else vscroll = ds
                draw()
            }
            val ks = Tui.dumpKeys
            if (ks != null) {
                var i = 0
                while (i < ks.length) {
                    val n = Keys.parseKey(ks, i).len
                    onKeys(ks.substring(i, i + n))
                    draw()
                    i += n
                }
            }
            if (!showFleet && !showJobs && (pv.wantProcs || pv.wantSensors)) {
                val cn = conn
                if (local != null) {
                    localPanels()
                    if (pv.wantProcs) {
                        Os.sleepMs(1000)
                        localPanels()
                    }
                } else if (cn != null) {
                    pv.maybeRequest(cn, info, intervalS)
                    val tEnd = Os.monoNs() + 4_000_000_000L
                    while (Os.monoNs() < tEnd && ((pv.wantProcs && Panels.supportsProcs(info) && (!pv.haveProcs || pv.hdr.window == 0.0)) ||
                            (pv.wantSensors && Panels.supportsSensors(info) && !pv.haveSensors))) {
                        val alive = try { cn.fill(200) } catch (e: VErr) { true }
                        if (!alive) break
                        drainFrames()
                        pv.maybeRequest(cn, info, intervalS)
                    }
                }
                draw()
            }
            val line = ByteArray(w * 70 + 16)
            for (y in 0 until h) {
                var n = 0
                var cur = 0L
                var have = false
                for (xx in 0 until w) {
                    val i = y * w + xx
                    val st = scr.st[i]
                    if (Tui.dumpAnsi && (!have || cur != st)) {
                        n = Screen.sgr(line, n, Style(st))
                        cur = st
                        have = true
                    }
                    val cp = scr.ch[i]
                    // utf8Encode catch 0: an unencodable code point writes nothing
                    if (cp in 0xD800..0xDFFF || cp < 0 || cp > 0x10FFFF) continue
                    n += utf8Encode(cp, line, n)
                }
                if (Tui.dumpAnsi) {
                    n = Screen.putAscii(line, n, "\u001b[0m")
                } else {
                    while (n > 0 && line[n - 1] == ' '.code.toByte()) n--
                }
                out.bytes(line.copyOf(n))
                out.write("\n")
            }
            out.write("----\n")
        }
    } finally {
        out.flush()
    }
}

object TuiMain {
    fun main(cfg: Config, hostArg: String?) {
        Term.colorMode = if (Tui.dumpAnsi) ColorMode.truecolor else Term.detectColorMode()
        val app = App(cfg)
        app.style = if (cfg.style == "classic") UiStyle.classic else UiStyle.btop
        app.mouse = cfg.mouse && !Tui.noMouse
        app.memSplit = cfg.memGraphs == "split"
        app.cacheTtl = cfg.cacheTtl
        Btheme.load(cfg.btopTheme)
        app.netSync = Btheme.opts.netSync
        Tui.styleOverride?.let { app.style = if (it == "classic") UiStyle.classic else UiStyle.btop }
        try {
            app.hosts.add(Host("local", cfg.socket))
            var selfName: String? = null
            for (h in cfg.hosts) {
                if (isLocalAddr(h.addr)) {
                    selfName = h.name
                    continue
                }
                app.hosts.add(h)
            }
            if (hostArg != null) {
                var found = selfName != null && selfName == hostArg
                for (i in app.hosts.indices) if (app.hosts[i].name == hostArg) {
                    app.hostI = i
                    found = true
                }
                if (!found) {
                    app.hosts.add(Host(hostArg, hostArg))
                    app.hostI = app.hosts.size - 1
                }
            }
            if (Tui.fleetStart) app.toggleFleet()
            val spec = Tui.dumpSpec
            if (spec != null) {
                if (Tui.dumpZoom > 0) app.mode = Tui.zoomMode(Tui.dumpZoom) ?: Mode.mo1
                if (Tui.dumpJobs) app.showJobs = true
                app.dump(spec, 1)
                return
            }
            val t0 = Os.monoNs()
            app.run()
            if (Os.getenv("VITALS_STATS") != null) {
                val ru = Os.rusage()
                val cpuUs = ru.userUs + ru.sysUs
                val wallS = (Os.monoNs() - t0).toDouble() / 1e9
                val rssKib = ru.maxRssBytes / 1024
                eprint("tui: ${zfmt(wallS, 1)}s wall, ${cpuUs / 1000} ms CPU (${zfmt(cpuUs.toDouble() / 1e4 / wallS, 3)}% of a core), max RSS $rssKib KiB, ${app.frames} frames, ${app.bytesOut} bytes out\n")
            }
        } finally {
            app.stopLocal()
            app.conn?.close()
            app.fleet?.deinit()
        }
    }
}
