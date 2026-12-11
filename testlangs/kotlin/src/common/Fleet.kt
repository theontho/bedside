package vitals

import vitals.Tui.Hist
import vitals.Tui.ulen

// fleet.zig: every host in the hosts table at once, one btop-style box
// each. The view keeps its own connections (one per host, opened while it
// is shown) with the main view's reconnect backoff, and a short in-memory
// history per host from live frames.
object Fleet {
    /** Hosts the fleet view connects to and shows (more are counted in the footer). */
    const val MAX_HOSTS = 256
    private const val MAX_GPU_ROWS = 2

    enum class State { idle, connecting, live, down }

    private const val MAX_ADDRS = 8

    /** One lock for every lookup's hand-over (VLock is not freed on native). */
    private val resLock = VLock()

    /**
     * A name lookup on its own thread, so slow DNS never freezes the UI.
     * The fleet abandons a lookup it no longer wants (the thread's answer is
     * then dropped).
     */
    class Resolve(val host: String, val port: String) {
        /** RUNNING -> DONE or ABANDONED, under resLock */
        var state = RUNNING
        var addrs: List<SockAddr> = emptyList()

        fun lookup() {
            val r = Net.resolve(host, port) ?: emptyList()
            addrs = if (r.size > MAX_ADDRS) r.subList(0, MAX_ADDRS) else r
        }

        fun isDone(): Boolean = resLock.locked { state == DONE }

        fun abandon() {
            resLock.locked { if (state == RUNNING) state = ABANDONED }
        }

        companion object {
            const val RUNNING = 0
            const val DONE = 1
            const val ABANDONED = 2

            fun start(host: String, port: String): Resolve {
                val r = Resolve(host, port)
                try {
                    startThread("resolve") {
                        val res = Net.resolve(host, port) ?: emptyList()
                        resLock.locked {
                            if (r.state == RUNNING) {
                                r.addrs = if (res.size > MAX_ADDRS) res.subList(0, MAX_ADDRS) else res
                                r.state = DONE
                            }
                        }
                    }
                } catch (e: Throwable) {
                    // no thread: resolve here (blocking)
                    r.lookup()
                    r.state = DONE
                }
                return r
            }
        }
    }

    class Host(val name: String, val addr: String, /** App host index */ val idx: Int) {
        var conn: Proto.Conn? = null
        /** name lookup in progress (TCP hosts) */
        var res: Resolve? = null
        /** its addresses, tried in order until one connects */
        var addrs: List<SockAddr> = emptyList()
        var addrI = 0
        /** non-blocking connect in progress */
        var pend: Sock? = null
        var pendUntilNs = 0L
        var state = State.idle
        val dir = Tui.Dir()
        val info = Tui.Info()
        var have = false
        /** a live frame arrived on the current connection */
        var liveSeen = false
        var lastT = 0L
        var lastFrameNs = 0L
        var reconnectAtNs = 0L
        var backoffMs = 0L
        var intervalS = 1
        /** Same machine as an earlier entry: hidden and not reconnected. */
        var dup = false
        var prefilled = false
        var filled = false
        val hCpu = Hist()
        val hGpu = Array(MAX_GPU_ROWS) { Hist() }
        val hRam = Hist()
        val hWatts = Hist()
        /** busiest process (daemons with `procs=` in their info), every 5 s */
        var topName = ""
        var topCpu: Double? = null
        var topReqNs = 0L
        /** this host's poll request (reused) */
        internal val req = PollReq(DummyPollable, Ev.IN)

        fun label(): String = Tui.masked(24, 1, "host ", idx + 1, info.get("host") ?: name)
    }

    private object DummyPollable : Pollable

    private val prefillNames = listOf("cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg")
    private const val PREFILL_SAMPLES = 300

    class Fleet(hostsIn: List<vitals.Host>) {
        val hosts: List<Host>
        /** request index (from fds' start) -> host index */
        private val fdHost = IntArray(MAX_HOSTS)
        private var fdN = 0
        var open = false
        /** hosts in the table beyond MAX_HOSTS (named in the footer) */
        val extra: Int
        /** first card row shown */
        var scroll = 0
        /** the grid of the last frame */
        var grid = Grid()
        internal val visBuf = ArrayList<Host>()
        private val gatherReqs = ArrayList<PollReq>()

        init {
            val n = minOf(hostsIn.size, MAX_HOSTS)
            hosts = List(n) { Host(hostsIn[it].name, hostsIn[it].addr, it) }
            extra = hostsIn.size - n
        }

        fun deinit() = close()

        /** Start connecting to every host (non-blocking). */
        fun open() {
            open = true
            for (h in hosts) {
                h.backoffMs = 0
                h.reconnectAtNs = 0
                if (h.conn == null && h.pend == null && !h.dup) startConnect(h)
            }
        }

        /** Close every connection (values and history stay for the next open). */
        fun close() {
            open = false
            for (h in hosts) {
                h.conn?.close()
                h.conn = null
                h.pend?.close()
                h.pend = null
                h.res?.abandon()
                h.res = null
                h.reconnectAtNs = 0
                h.state = State.idle
            }
        }

        // ------------------------------------------------------------ connections

        internal fun startConnect(h: Host) {
            h.state = State.connecting
            val addr = h.addr
            var path = addr
            if (addr.startsWith("unix:")) path = addr.substring(5)
            if (path.isNotEmpty() && (path[0] == '/' || path[0] == '.')) {
                val s = try { Proto.connect(addr) } catch (e: VErr) { return failed(h) }
                return established(h, s)
            }
            var host = addr
            var port = "7788"
            val colon = addr.lastIndexOf(':')
            if (colon >= 0) {
                host = addr.substring(0, colon)
                port = addr.substring(colon + 1)
            }
            host = host.trimSet("[]")
            // sys.z into [256] and [16] buffers
            if (host.length + 1 > 256 || port.length + 1 > 16) return failed(h)
            h.res = Resolve.start(host, port)
            h.pendUntilNs = Os.monoNs() + 10_000_000_000L
            takeResolve(h)
        }

        /** A finished lookup: connect to its first address. */
        internal fun takeResolve(h: Host) {
            val r = h.res ?: return
            if (!r.isDone()) return
            h.res = null
            h.addrs = r.addrs
            h.addrI = 0
            connectNext(h)
        }

        /** Non-blocking connect to the next address; every address failed: down. */
        internal fun connectNext(h: Host) {
            while (h.addrI < h.addrs.size) {
                val s = Net.connectStart(h.addrs[h.addrI])
                if (s == null) {
                    h.addrI++
                    continue
                }
                if (!s.connecting) {
                    s.setNonblocking(false)
                    return established(h, s)
                }
                h.pend = s
                h.pendUntilNs = Os.monoNs() + 3_000_000_000L
                return
            }
            failed(h)
        }

        /** The pending connect failed or timed out: the next address, if any. */
        internal fun pendFailed(h: Host) {
            h.pend?.close()
            h.pend = null
            h.addrI++
            connectNext(h)
        }

        internal fun established(h: Host, s: Sock) {
            val cn = Proto.Conn(s)
            h.conn = cn
            val b = Buf()
            var at = Proto.begin(b, 'i'.code)
            Proto.end(b, at)
            at = Proto.begin(b, 's'.code)
            Proto.end(b, at)
            try { cn.send(b) } catch (e: VErr) { return lost(h) }
            h.state = State.live
            h.liveSeen = false
            h.prefilled = false
            h.filled = false
            h.backoffMs = 0
            h.reconnectAtNs = 0
            h.lastFrameNs = Os.monoNs()
        }

        private fun schedule(h: Host) {
            h.backoffMs = if (h.backoffMs == 0L) 1000 else minOf(h.backoffMs * 2, 10_000)
            h.reconnectAtNs = Os.monoNs() + h.backoffMs * 1_000_000
            h.state = State.down
        }

        internal fun failed(h: Host) {
            h.pend?.close()
            h.pend = null
            h.res?.abandon()
            h.res = null
            schedule(h)
        }

        internal fun lost(h: Host) {
            h.conn?.close()
            h.conn = null
            schedule(h)
        }

        /** Append the poll requests to wait on (connections and pending connects); returns how many. */
        fun fds(out: ArrayList<PollReq>): Int {
            fdN = 0
            if (!open) return 0
            for (i in hosts.indices) {
                if (fdN == MAX_HOSTS) break
                val h = hosts[i]
                val cn = h.conn
                val pd = h.pend
                if (cn != null) {
                    h.req.h = cn.sock
                    h.req.events = Ev.IN
                } else if (pd != null) {
                    h.req.h = pd
                    h.req.events = Ev.OUT
                } else continue
                h.req.revents = 0
                out.add(h.req)
                fdHost[fdN] = i
                fdN++
            }
            return fdN
        }

        /** Handle poll results for the fds() set (reqs[from until to]); true when something changed. */
        fun handle(reqs: List<PollReq>, from: Int, to: Int): Boolean {
            var changed = false
            val n = minOf(to - from, fdN)
            for (k in 0 until n) {
                val p = reqs[from + k]
                if (p.revents == 0) continue
                val h = hosts[fdHost[k]]
                changed = true
                val pd = h.pend
                if (pd != null && p.h === pd) {
                    val ok = pd.finishConnect()
                    if (!ok || p.revents and (Ev.ERR or Ev.HUP) != 0) {
                        pendFailed(h)
                        continue
                    }
                    h.pend = null
                    pd.setNonblocking(false)
                    established(h, pd)
                    continue
                }
                val cn = h.conn ?: continue
                try {
                    if (!cn.fill(0)) {
                        lost(h)
                        continue
                    }
                    h.lastFrameNs = Os.monoNs()
                    drain(h)
                } catch (e: VErr) {}
            }
            return changed
        }

        /** Timers: slow connects, silent connections, due reconnects. True when something changed. */
        fun tick(): Boolean {
            if (!open) return false
            val now = Os.monoNs()
            var changed = false
            for (h in hosts) {
                if (h.dup) continue
                if (h.res != null) {
                    takeResolve(h)
                    if (h.res == null) changed = true
                    else if (now >= h.pendUntilNs) {
                        failed(h)
                        changed = true
                    }
                }
                if (h.pend != null && now >= h.pendUntilNs) {
                    pendFailed(h)
                    changed = true
                }
                val cn = h.conn
                if (cn != null && h.have && (h.info.get("procs") ?: "").isNotEmpty() && satSub(now, h.topReqNs) >= 5_000_000_000L) {
                    h.topReqNs = now
                    try { cn.send(TOP_REQ) } catch (e: VErr) {}
                }
                if (h.conn != null) {
                    val quiet = maxOf(3L * h.intervalS * 1_000_000_000L, 10_000_000_000L)
                    if (satSub(now, h.lastFrameNs) > quiet) {
                        lost(h)
                        changed = true
                    }
                }
                if (h.conn == null && h.pend == null && h.reconnectAtNs != 0L && now >= h.reconnectAtNs) {
                    h.reconnectAtNs = 0
                    startConnect(h)
                    changed = true
                }
            }
            return changed
        }

        /** Milliseconds until the next timer (capped at 1000). */
        fun timeoutMs(): Int {
            if (!open) return 1000
            val now = Os.monoNs()
            var t = 1_000_000_000L
            for (h in hosts) {
                if (h.reconnectAtNs != 0L) t = minOf(t, usatSub(h.reconnectAtNs, now))
                if (h.pend != null) t = minOf(t, usatSub(h.pendUntilNs, now))
                if (h.res != null) t = minOf(t, 50_000_000L)
            }
            return (t / 1_000_000 + 1).toInt()
        }

        /** Headless: wait until every visible host has a live frame (or failed), at most `ms`. */
        fun gather(ms: Long) {
            val until = Os.monoNs() + ms * 1_000_000
            while (Os.monoNs() < until) {
                var done = true
                var resolving = false
                for (h in hosts) {
                    if (!h.dup && !(h.liveSeen && h.filled) && h.state != State.down) done = false
                    if (h.res != null) {
                        takeResolve(h)
                        resolving = resolving || h.res != null
                    }
                }
                if (done) break
                gatherReqs.clear()
                val n = fds(gatherReqs)
                if (n == 0 && !resolving) break
                if (n == 0) Os.sleepMs(20) else Net.poll(gatherReqs, if (resolving) 20 else 100)
                handle(gatherReqs, 0, n)
                val now = Os.monoNs()
                for (h in hosts) if (h.pend != null && now >= h.pendUntilNs) pendFailed(h)
            }
        }

        // ------------------------------------------------------------ frames

        internal fun drain(h: Host) {
            val cn = h.conn ?: return
            while (true) {
                val fr = try { cn.poll() } catch (e: VErr) { null } ?: break
                when (fr.ty) {
                    'D'.code -> {
                        try { onDirectory(h, fr.reader()) } catch (e: VErr) {}
                        if (!h.prefilled) prefill(h)
                    }
                    'L'.code -> try { onLive(h, fr.reader()) } catch (e: VErr) {}
                    'R'.code -> onResult(h, fr.payload())
                    'P'.code -> onTop(h, bs(fr.buf, fr.off, fr.len))
                    'I'.code -> {
                        h.info.set(bs(fr.buf, fr.off, fr.len))
                        h.info.num("interval")?.let { h.intervalS = maxOf(1L, clampUsize(it, 3600)).toInt() }
                        markDups()
                        // a duplicate's connection is closed
                        if (h.conn == null) return
                    }
                }
            }
        }

        /** Ask for the last few minutes so the histories start full. */
        private fun prefill(h: Host) {
            h.prefilled = true
            val cn = h.conn ?: return
            val names = ArrayList<String>(24)
            names.addAll(prefillNames)
            for (g in gpusOf(h.info)) {
                if (names.size + 2 > 24) break
                names.add(fit(g.prefix + ".u", 16))
                names.add(fit(g.prefix + ".pw", 16))
            }
            val step = h.intervalS.toLong()
            val end = Os.now()
            val b = Buf()
            try {
                Proto.encodeQuery(b, end - PREFILL_SAMPLES * step, end, step, names)
                cn.send(b)
            } catch (e: VErr) {}
        }

        private fun onResult(h: Host, payload: ByteArray) {
            val r = try { Proto.decodeResult(payload) } catch (e: VErr) { return }
            val lk = object : Look {
                var i = 0
                override fun get(name: String): Double? {
                    val s = r.find(name) ?: return null
                    if (s.n[i] == 0) return null
                    return s.avg[i].toDouble() / (if (s.scale == 0L) 1L else s.scale).toDouble()
                }
            }
            val gd = gpusOf(h.info)
            h.hCpu.clear()
            h.hRam.clear()
            h.hWatts.clear()
            for (g in h.hGpu) g.clear()
            val gkeys = Array(MAX_GPU_ROWS) { gi -> if (gi < gd.size) fit(gd[gi].prefix + ".u", 16) else "" }
            for (i in 0 until r.nb.toInt()) {
                lk.i = i
                h.hCpu.push(lk.get("cpu"))
                for (gi in 0 until MAX_GPU_ROWS) h.hGpu[gi].push(if (gi < gd.size) lk.get(gkeys[gi]) else null)
                h.hRam.push(ramPct(lk))
                h.hWatts.push(powerOf(h.info, lk).total)
            }
            if (h.have) pushHist(h)
            h.filled = true
        }

        /** Hide every host that reports the same name as an earlier, visible one. */
        internal fun markDups() {
            for (i in hosts.indices) {
                val h = hosts[i]
                if (h.dup) continue
                val name = h.info.get("host") ?: continue
                for (k in 0 until i) {
                    val o = hosts[k]
                    if (o.dup) continue
                    val on = o.info.get("host") ?: continue
                    if (on == name) {
                        h.dup = true
                        h.conn?.close()
                        h.conn = null
                        h.pend?.close()
                        h.pend = null
                        h.res?.abandon()
                        h.res = null
                        h.reconnectAtNs = 0
                        h.state = State.idle
                        break
                    }
                }
            }
        }
    }

    private val TOP_REQ = byteArrayOf(4, 0, 0, 0, 'p'.code.toByte(), 0, 1, 0) // cpu, n = 1
    private val topHdr = Procs.Header()
    private val topRows = Array(1) { Procs.Row() }

    internal fun onTop(h: Host, payload: String) {
        if (Procs.parse(payload, topHdr, topRows) == 0) {
            h.topName = ""
            return
        }
        val row = topRows[0]
        // 32 characters, then at most 32 bytes ending on a character boundary
        val n = utf8Prefix(Tui.ucut(row.name, 32), 32).length
        h.topName = row.name.substring(0, n)
        h.topCpu = row.cpu
    }

    internal fun onDirectory(h: Host, r: Reader) {
        r.u32()
        val n = r.u16()
        h.dir.reset(n)
        for (i in 0 until n) {
            try {
                val name = r.str16()
                val scale = r.u32()
                h.dir.set(i, name, scale)
            } catch (e: VErr) {
                h.dir.keep(i)
                throw e
            }
        }
    }

    internal fun onLive(h: Host, r: Reader) {
        val t = r.i64()
        val n = r.u16()
        for (i in 0 until n) {
            val v = r.i32()
            if (i < h.dir.vals.size) h.dir.vals[i] = if (v == Proto.NONE) MISSING else v.toLong()
        }
        h.lastT = t
        h.have = true
        h.liveSeen = true
        pushHist(h)
    }

    /** Append the current values to the host's history rings. */
    fun pushHist(h: Host) {
        val d = h.dir
        h.hCpu.push(d.get("cpu"))
        val gd = gpusOf(h.info)
        for (i in 0 until MAX_GPU_ROWS) h.hGpu[i].push(if (i < gd.size) d.get(fit(gd[i].prefix + ".u", 32)) else null)
        h.hRam.push(ramPct(d))
        h.hWatts.push(powerOf(h.info, d).total)
    }

    private fun ramPct(look: Look): Double? {
        val u = look.get("mem.used") ?: return null
        val t = look.get("mem.total") ?: return null
        return if (t > 0) 100 * u / t else null
    }

    // ---------------------------------------------------------------- drawing

    private fun T(): Btheme.Theme = Btheme.cur
    private fun st(k: Ink): Style = Style.of(fg = k)
    private fun titleSt(): Style = Style.of(fg = T().title, bold = true)
    private fun hiSt(): Style = Style.of(fg = T().hiFg, bold = true)
    private fun gtext(): Style = st(T().graphText)
    private fun warnSt(): Style = st(T().available.e)
    private fun pctStyle(p: Double?): Style {
        val v = p ?: return st(T().inactiveFg)
        return st(T().cpu.at(v / 100))
    }

    class Rect(val x: Int, val y: Int, val w: Int, val h: Int)

    /** Writes clipped to a rectangle; a write starting outside it counts in Screen.clipped. */
    class Reg(val s: Screen, val r: Rect) {
        fun put(x: Int, y: Int, ch: Int, sty: Style) {
            if (x >= r.w || y >= r.h) {
                s.clipped++
                return
            }
            s.put(r.x + x, r.y + y, ch, sty)
        }

        fun text(x: Int, y: Int, str: String, sty: Style): Int {
            if (str.isEmpty()) return 0
            if (x >= r.w || y >= r.h) {
                s.clipped++
                return 0
            }
            return s.text(r.x + x, r.y + y, str, sty, r.w - x)
        }

        fun textR(end: Int, y: Int, str: String, sty: Style) {
            val n = ulen(str)
            if (n == 0 || n > end) return
            text(end - n, y, str, sty)
        }

        fun sub(x: Int, y: Int, w: Int, h: Int): Reg {
            val cx = minOf(x, r.w)
            val cy = minOf(y, r.h)
            return Reg(s, Rect(r.x + cx, r.y + cy, minOf(w, r.w - cx), minOf(h, r.h - cy)))
        }

        fun graphAt(x: Int, y: Int, w: Int, h: Int, src: GSrc, o: Graph.Opts) {
            if (w == 0 || h == 0) return
            if (x + w > r.w || y + h > r.h) {
                s.clipped++
                return
            }
            Graph.draw(s, r.x + x, r.y + y, w, h, src, o)
        }

        fun meter(x: Int, w: Int, pct: Double?, grad: Graph.Grad) {
            if (w == 0) return
            if (x + w > r.w || r.h == 0) {
                s.clipped++
                return
            }
            Graph.meter(s, r.x + x, r.y, w, pct, Graph.MeterOpts(grad = grad, empty = T().meterBg))
        }
    }

    private fun frame(s: Screen, r: Rect, col: Ink) {
        val g = Reg(s, r)
        if (r.w < 2 || r.h < 2) return
        val b = st(col)
        val rd = Btheme.opts.rounded
        g.put(0, 0, if (rd) 0x256D else 0x250C, b)
        g.put(r.w - 1, 0, if (rd) 0x256E else 0x2510, b)
        g.put(0, r.h - 1, if (rd) 0x2570 else 0x2514, b)
        g.put(r.w - 1, r.h - 1, if (rd) 0x256F else 0x2518, b)
        for (x in 1 until r.w - 1) {
            g.put(x, 0, 0x2500, b)
            g.put(x, r.h - 1, 0x2500, b)
        }
        for (y in 1 until r.h - 1) {
            g.put(0, y, 0x2502, b)
            g.put(r.w - 1, y, 0x2502, b)
        }
    }

    class Seg(val t: String, val st: Style)

    private fun tagWidth(segs: Array<Seg>): Int {
        var n = 2
        for (sg in segs) n += ulen(sg.t)
        return n
    }

    /** "┐text┌" in row y of r at column x; skipped when it does not fit. */
    private fun tag(s: Screen, r: Rect, x: Int, y: Int, col: Ink, segs: Array<Seg>): Int {
        val w = tagWidth(segs)
        if (x < 1 || x + w + 1 > r.w || w == 2) return 0
        val g = Reg(s, r)
        val bottom = y > 0
        g.put(x, y, if (bottom) 0x2518 else 0x2510, st(col))
        var cx = x + 1
        for (sg in segs) cx += g.text(cx, y, sg.t, sg.st)
        g.put(cx, y, if (bottom) 0x2514 else 0x250C, st(col))
        return w
    }

    private fun tagR(s: Screen, r: Rect, end: Int, y: Int, col: Ink, segs: Array<Seg>): Int {
        val w = tagWidth(segs)
        if (end < w + 1) return 0
        return tag(s, r, end - w, y, col, segs)
    }

    private fun paintTheme(s: Screen) {
        val fg = T().mainFg
        val bgk = T().mainBg
        val bgOn = Btheme.opts.background
        val a = s.st
        for (i in a.indices) {
            var sty = Style(a[i])
            if (sty.fg.kind == Ink.DEFAULT) sty = sty.withFg(fg)
            if (bgOn && sty.bg.kind == Ink.DEFAULT) sty = sty.withBg(bgk)
            a[i] = sty.bits
        }
    }

    private fun boxInk(i: Int): Ink {
        val t = T()
        return when (i % 4) {
            0 -> t.cpuBox
            1 -> t.memBox
            2 -> t.netBox
            else -> t.procBox
        }
    }

    private val superscript = arrayOf("¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹").map { u8(it) }

    /** Smallest card that shows CPU, RAM and the info line (border included). */
    const val CARD_MIN = 5

    /** Cards in a grid (see fleet.zig Grid). */
    class Grid {
        var cols = 1
        var rows = 0
        var vis = 0
        var first = 0
        var avail = 0
        var footer = false

        fun scrolls(): Boolean = vis < rows
        fun maxFirst(): Int = rows - vis
        /** Height of visible row `ri`. */
        fun rowH(ri: Int): Int {
            if (vis == 0) return 0
            return avail / vis + (if (ri < avail % vis) 1 else 0)
        }
        fun above(): Int = first * cols
        fun below(n: Int): Int = maxOf(0, n - (first + vis) * cols)
    }

    fun gridFor(w: Int, h: Int, n: Int, scroll: Int): Grid {
        val g = Grid()
        g.footer = h >= 12
        g.avail = if (g.footer) h - 1 else h
        g.cols = if (n == 0) 1 else if (h < 24) (w / 32).coerceIn(1, n)
        else if (n >= 2 && (w >= 160 || (w >= 100 && g.avail / n < 6))) 2 else 1
        g.rows = (n + g.cols - 1) / g.cols
        g.vis = g.rows
        if (g.rows > 0 && g.avail / g.rows < CARD_MIN) {
            if (!g.footer && h >= 4) {
                g.footer = true
                g.avail = h - 1
            }
            g.vis = (g.avail / CARD_MIN).coerceIn(1, g.rows)
        }
        g.first = minOf(scroll, g.rows - g.vis)
        return g
    }

    private val MORE_UP = u8("▲ ")
    private val MORE_DN = u8("▼ ")

    /** The whole fleet view: boxes in a grid, then the footer (or `status`). */
    fun draw(f: Fleet, s: Screen, status: String, hits: Tui.Hits?) {
        val vis = f.visBuf
        vis.clear()
        for (h in f.hosts) if (!h.dup) vis.add(h)
        val nv = vis.size
        val g = gridFor(s.w, s.h, nv, f.scroll)
        f.grid = g
        f.scroll = g.first
        var y = 0
        for (vi in 0 until g.vis) {
            val ri = g.first + vi
            val bh = g.rowH(vi)
            val first = ri * g.cols
            val inRow = minOf(g.cols, nv - first)
            var x = 0
            for (ci in 0 until inRow) {
                val bw = s.w / inRow + (if (ci < s.w % inRow) 1 else 0)
                val h = vis[first + ci]
                hostBox(s, Rect(x, y, bw, bh), h, first + ci)
                hits?.add(x, y, bw, bh, Act.host(h.idx))
                x += bw
            }
            y += bh
        }
        if (g.footer) {
            val fy = s.h - 1
            val up = g.above()
            val down = g.below(nv)
            val moreUp = Tui.Hint(if (up > 0) MORE_UP + up + " more" else "", Act.nav(Tui.Nav.page_up))
            val moreDn = Tui.Hint(if (down > 0) MORE_DN + down + " more" else "", Act.nav(Tui.Nav.page_down))
            if (status.isNotEmpty()) {
                Tui.hintLine(s, fy, s.w, listOf(Tui.Hint(status, st = st(T().available.e)), moreUp, moreDn), 1, hits)
            } else {
                val segs = listOf(
                    Tui.Hint("q quits"),
                    Tui.Hint("f host view", Act.key('f')),
                    Tui.Hint("1-${maxOf(minOf(f.hosts.size, 9), 1)} open a host"),
                    Tui.Hint("$nv hosts"),
                    Tui.Hint(if (f.extra > 0) "+${f.extra} not shown" else ""),
                    moreUp, moreDn,
                )
                Tui.hintLine(s, fy, s.w, segs, segs.size - 2, hits)
            }
        }
        paintTheme(s)
    }

    private val LIVE = "live"
    private val RECONNECTED = u8("reconnected · waiting…")
    private val LOADING = u8("loading…")
    private val CONNECTING = u8("connecting…")
    private val LOST = u8("lost · retrying in ")
    private val WAITING = u8("waiting…")

    class StateLabel(val t: String, val warn: Boolean)

    internal fun stateLabel(h: Host): StateLabel {
        val now = Os.monoNs()
        return when (h.state) {
            State.live -> if (h.have && h.liveSeen) {
                val age = usatSub(now, h.lastFrameNs) / 1_000_000_000L
                if (age > 2L * h.intervalS) StateLabel("${age}s ago", true) else StateLabel(LIVE, false)
            } else if (h.have) StateLabel(RECONNECTED, true) else StateLabel(LOADING, false)
            State.connecting -> StateLabel(CONNECTING, false)
            State.idle -> StateLabel(if (h.have) "paused" else "", false)
            State.down -> {
                val secs = maxOf(1L, (usatSub(h.reconnectAtNs, now) + 1_000_000_000L - 1) / 1_000_000_000L)
                StateLabel(if (h.have) LOST + secs + "s" else "unreachable, retrying in ${secs}s", true)
            }
        }
    }

    private val BOLT = u8("↯")
    private val SYM_FULL = u8("■")
    private val SYM_UP = u8("▲")
    private val SYM_DN = u8("▼")

    private fun hostBox(s: Screen, r: Rect, h: Host, i: Int) {
        if (r.w < 4 || r.h < 2) return
        val col = boxInk(i)
        frame(s, r, col)
        val num = if (h.idx < superscript.size) superscript[h.idx] else ""
        val name = h.label()
        var x = 2
        x += tag(s, r, x, 0, col, arrayOf(Seg(num, hiSt()), Seg(Tui.ucut(name, maxOf(0, r.w - 6)), titleSt())))
        val sl = stateLabel(h)
        var pw: Double? = null
        if (h.have) pw = powerOf(h.info, h.dir).total
        var end = r.w - 1
        if (pw != null) {
            val t = fit(BOLT + Tui.wattsStr(pw), 24)
            if (end > x + ulen(t) + 4) end = maxOf(0, end - tagR(s, r, end, 0, col, arrayOf(Seg(t, st(T().available.e)))))
        }
        if (h.have) {
            val bp = h.dir.get("batt")
            if (bp != null) {
                val charging = (h.dir.get("ac") ?: 0.0) > 0
                val sym = if (bp >= 99.5 && charging) SYM_FULL else if (charging) SYM_UP else SYM_DN
                val bt = fit("BAT" + sym + " " + zfmt(bp, 0) + "%", 24)
                val bst = if (bp < 20 && !charging) warnSt() else titleSt()
                val mw = 8
                if (end > x + ulen(bt) + mw + 3 + 12) {
                    val w = ulen(bt) + 1 + mw + 2
                    val bx = end - w
                    tag(s, r, bx, 0, col, arrayOf(Seg(bt, bst)))
                    val mx = bx + 1 + ulen(bt)
                    s.put(r.x + mx, r.y, ' '.code, Style.plain)
                    Graph.meter(s, r.x + mx + 1, r.y, mw, bp, Graph.MeterOpts(grad = T().cpu, empty = T().meterBg, reverse = true))
                    s.put(r.x + mx + 1 + mw, r.y, 0x250C, st(col))
                    end = bx
                } else if (end > x + ulen(bt) + 4 + 12) end = maxOf(0, end - tagR(s, r, end, 0, col, arrayOf(Seg(bt, bst))))
            }
        }
        if (sl.t.isNotEmpty() && end > x + ulen(sl.t) + 3) tagR(s, r, end, 0, col, arrayOf(Seg(sl.t, if (sl.warn) warnSt() else gtext())))
        val model = h.info.get("cpu")
        if (model != null && r.h > 2 && Tui.privacy < 2) {
            val mc = Tui.ucut(model, maxOf(0, r.w - 8))
            if (ulen(mc) > 4) tag(s, r, 2, r.h - 1, col, arrayOf(Seg(mc, gtext())))
        }
        val inr = Reg(s, r).sub(1, 1, r.w - 2, r.h - 2)
        if (inr.r.w == 0 || inr.r.h == 0) return
        if (!h.have) {
            val msg = if (sl.t.isNotEmpty()) sl.t else WAITING
            val m = Tui.ucut(msg, inr.r.w)
            inr.text(maxOf(0, inr.r.w - ulen(m)) / 2, inr.r.h / 2, m, if (sl.warn) warnSt() else gtext())
            return
        }
        body(inr, h)
    }

    private val DEG_C = u8("°C")

    private fun body(inr: Reg, h: Host) {
        val d = h.dir
        val gd = gpusOf(h.info)
        val ngAll = gd.size
        val hh = inr.r.h
        val hasRam = d.map.containsKey("mem.total")
        var wantGpu = minOf(ngAll, MAX_GPU_ROWS)
        var left = hh
        left = maxOf(0, left - 1)
        val ramOn = hasRam && left > 0
        if (ramOn) left -= 1
        val infoOn = left > 0
        if (infoOn) left -= 1
        wantGpu = minOf(wantGpu, left)
        left -= wantGpu
        var y = 0
        if (left >= 2) {
            val gh = left
            val w = inr.r.w
            val mirror = wantGpu > 0 && gh >= 4
            val upH = if (mirror) gh - gh / 2 else gh
            inr.graphAt(0, 0, w, upH, h.hCpu, Graph.Opts(grad = T().cpu))
            if (mirror) inr.graphAt(0, upH, w, gh - upH, h.hGpu[0], Graph.Opts(grad = T().cpu, dir = Graph.Dir.down))
            inr.text(0, 0, "cpu", gtext())
            if (mirror) inr.text(0, gh - 1, "gpu", gtext())
            y = gh
        }
        run {
            val right = d.get("t.cpu")?.let { fit(zfmt(it, 0) + DEG_C, 16) } ?: ""
            meterRow(inr.sub(0, y, inr.r.w, 1), "CPU", d.get("cpu"), h.hCpu, right, T().cpu)
            y += 1
        }
        for (gi in 0 until wantGpu) {
            val g = gd[gi]
            val pre = g.prefix
            val amd = g.kind == Tui.GpuKind.amd
            val used = d.get(fit("$pre.${if (amd) "vram" else "mem"}", 32))
            val total = d.get(fit("$pre.${if (amd) "vramt" else "memt"}", 32))
            val right = if (used != null && total != null && total > 0) fit(Tui.human(used * 1048576, "") + "/" + Tui.human(total * 1048576, ""), 40) else ""
            val label = if (ngAll > 1) fit("GPU$gi", 8) else "GPU"
            meterRow(inr.sub(0, y, inr.r.w, 1), label, d.get(fit("$pre.u", 32)), h.hGpu[gi], right, T().cpu)
            y += 1
        }
        if (ramOn) {
            ramRow(inr.sub(0, y, inr.r.w, 1), d)
            y += 1
        }
        if (infoOn) infoRow(inr.sub(0, y, inr.r.w, 1), h)
    }

    /** "LBL ■■■■■■ 42% ⣀⣤⣶ right" (right dropped first when narrow). */
    private fun meterRow(g: Reg, label: String, pct: Double?, hist: Hist, rightIn: String, grad: Graph.Grad) {
        val w = g.r.w
        val lw = maxOf(ulen(label), 3) + 1
        if (w < lw + 5) {
            g.text(0, 0, label, Style.bold_)
            g.textR(w, 0, if (pct != null) fit(zfmt(pct, 0) + "%", 8) else "n/a", pctStyle(pct))
            return
        }
        var right = rightIn
        if (w < lw + 5 + 4 + ulen(right) + 1) right = ""
        val rw = if (right.isNotEmpty()) ulen(right) + 1 else 0
        val room = w - lw - 5 - rw
        val spark = if (room >= 24) room / 3 else 0
        val mw = maxOf(0, room - (if (spark > 0) spark + 1 else 0))
        g.text(0, 0, label, Style.bold_)
        if (mw > 0) g.meter(lw, mw, pct, grad)
        g.textR(lw + mw + 5, 0, if (pct != null) fit(zfmt(pct, 0) + "%", 8) else "n/a", pctStyle(pct))
        if (spark > 0) g.graphAt(lw + mw + 6, 0, spark, 1, hist, Graph.Opts(top = 100.0, color = Graph.ColorBy.value, grad = grad, baseline = T().inactiveFg))
        if (right.isNotEmpty()) g.textR(w, 0, right, Style.plain)
    }

    /** vitals' four memory kinds in the theme's hues (as the btop mem box). */
    private fun memInks(): Array<Ink> {
        val t = T()
        val u = t.used.e
        val cc = t.cached.e
        val comp = Ink.rgb((u.r8() + cc.r8()) / 2, (u.g8() + cc.g8()) / 2, (u.b8() + cc.b8()) / 2)
        return arrayOf(u, t.available.e, comp, t.cached.m)
    }

    private fun ramRow(g: Reg, d: Tui.Dir) {
        val total = d.get("mem.total") ?: return
        val compName = if (d.map.containsKey("mem.comp")) "mem.comp" else if (d.map.containsKey("zram.mem")) "zram.mem" else null
        val v = doubleArrayOf(d.get("mem.app") ?: 0.0, d.get("mem.wired") ?: 0.0, if (compName != null) d.get(compName) ?: 0.0 else 0.0, 0.0)
        if (v[0] == 0.0 && v[1] == 0.0) v[0] = d.get("mem.used") ?: 0.0
        val free = d.get("mem.free") ?: 0.0
        val rest = maxOf(0.0, total - v[0] - v[1] - v[2] - free)
        v[3] = minOf(d.get("mem.cache") ?: rest, rest)
        val used = v[0] + v[1] + v[2]
        val pct = 100 * used / maxOf(total, 1.0)
        val w = g.r.w
        var right = fit(Tui.human(used * 1048576, "") + "/" + Tui.human(total * 1048576, ""), 40)
        if (w < 4 + 5 + 4 + ulen(right) + 1) right = ""
        val rw = if (right.isNotEmpty()) ulen(right) + 1 else 0
        g.text(0, 0, "RAM", Style.bold_)
        val bw = maxOf(0, w - (4 + 5 + rw))
        val inks = memInks()
        if (bw > 0) {
            var acc = 0.0
            var drawn = 0
            for (k in 0 until 4) {
                acc += v[k]
                val upto = zround((acc / total).coerceIn(0.0, 1.0) * bw.toDouble()).toInt()
                while (drawn < upto) { g.put(4 + drawn, 0, 0x25A0, Style.of(fg = inks[k])); drawn++ }
            }
            while (drawn < bw) { g.put(4 + drawn, 0, 0x25A0, Style.of(fg = T().meterBg)); drawn++ }
        }
        if (w >= 4 + bw + 5) g.textR(4 + bw + 5, 0, fit(zfmt(pct, 0) + "%", 8), pctStyle(pct))
        if (right.isNotEmpty()) g.textR(w, 0, right, Style.plain)
    }

    private val NET_DN = u8("▼")
    private val NET_UP = u8("▲")
    private val SEP = u8(" · ")

    /** "▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8"; parts that do not fit are left out. */
    private fun infoRow(g: Reg, h: Host) {
        val d = h.dir
        val parts = ArrayList<String>(5)
        var rx = 0.0
        var tx = 0.0
        var anyNet = false
        var disk: Double? = null
        var tmax: Double? = null
        for (name in d.names) {
            if (name.startsWith("n.")) {
                val isRx = name.endsWith(".rx")
                if ((!isRx && !name.endsWith(".tx")) || name.length < 5) continue
                val key = fit("if." + name.substring(2, name.length - 3), 64)
                val kind = h.info.get(key) ?: ""
                if (kind != "ether" && kind != "wifi") continue
                val v = d.get(name) ?: continue
                anyNet = true
                if (isRx) rx += v * 1024 else tx += v * 1024
            } else if (name.startsWith("d.") && name.endsWith(".u")) {
                d.get(name)?.let { disk = maxOf(disk ?: 0.0, it) }
            } else if (name.startsWith("t.") || (name.length > 3 && name[1] in '0'..'9' && name.endsWith(".t"))) {
                d.get(name)?.let { t -> if (t > 0 && t < 150) tmax = maxOf(tmax ?: 0.0, t) }
            }
        }
        if (anyNet) parts.add(fit(NET_DN + Tui.human(rx, "/s") + " " + NET_UP + Tui.human(tx, "/s"), 48))
        disk?.let { parts.add(fit("disk ${zfmt(it, 0)}%", 48)) }
        tmax?.let { parts.add(fit("max ${zfmt(it, 0)}" + DEG_C, 48)) }
        d.get("load1")?.let { parts.add(fit("load ${zfmt(it, 1)}", 48)) }
        val tc = h.topCpu
        if (h.topName.isNotEmpty() && tc != null) {
            parts.add(if (Tui.privacy >= 2) fit("top ${zfmt(tc, 0)}%", 48) else fit("top ${h.topName} ${zfmt(tc, 0)}%", 48))
        }
        var x = 0
        for (i in parts.indices) {
            val t = parts[i]
            val sep = if (i > 0) 3 else 0
            if (x + sep + ulen(t) > g.r.w) continue
            if (i > 0 && x > 0) x += g.text(x, 0, SEP, gtext())
            x += g.text(x, 0, t, Style.plain)
        }
    }
}
