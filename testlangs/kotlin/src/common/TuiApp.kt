package vitals

import vitals.Tui.Derived
import vitals.Tui.Dir
import vitals.Tui.GpuDesc
import vitals.Tui.GpuKind
import vitals.Tui.HIST
import vitals.Tui.Hist
import vitals.Tui.Info
import vitals.Tui.MAX_GPUS
import vitals.Tui.MODE_SPAN
import vitals.Tui.Mode
import vitals.Tui.Nav
import vitals.Tui.Power
import vitals.Tui.Tracks
import vitals.Tui.UiStyle
import vitals.Tui.privacy

// tui.zig, part 2: the App (state, connection, data, zoom, input actions).
// Classic drawing is in TuiClassic.kt, keys and the main loop in TuiMain.kt.

/** Standalone mode without a daemon: an in-process collector. */
class Local(val reg: Registry, val col: Collector, val sample: Sample, val procs: Procs.Scanner) {
    /** CPU package power since the last process scan (energy split) */
    val procsW = Procs.PowerMean()
}

/** Zoom data (bucketed). */
class ZData {
    var n = 0
    val cpu = FloatArray(2048)
    val gpu = Array(MAX_GPUS) { FloatArray(2048) }
    val watts = FloatArray(2048)
    val ram = FloatArray(2048)
    val rx = FloatArray(2048)
    val tx = FloatArray(2048)
    var kwh = 0.0
    var start = 0L
    var end = 0L
    var tier = ""
}

class Press(val x: Int, val y: Int, var lastY: Int, var moved: Boolean, var acc: Int, val target: Int)

class HostCache(
    val saved: Long, val lastT: Long, val intervalS: Int, val dir: Dir, val info: Info, val tracks: Tracks,
    val hCpu: Hist, val hGpu: Array<Hist>, val hWatts: Hist, val hRam: Hist, val hRx: Hist, val hTx: Hist, val jobs: ByteArray,
)

/** A lookup into one bucket of a query result. */
class RLook(val f: Proto.RFrame) : Look {
    var i = 0
    override fun get(name: String): Double? {
        val s = f.find(name) ?: return null
        if (s.n[i] == 0) return null
        return s.avg[i].toDouble() / s.scale.toDouble()
    }
}

class App(val cfg: Config) {
    var scr = Screen()
    var dir = Dir()
    var info = Info()
    var local: Local? = null
    var conn: Proto.Conn? = null
    val hosts = ArrayList<Host>()
    var hostI = 0
    var hCpu = Hist()
    var hGpu = Array(MAX_GPUS) { Hist() }
    var hWatts = Hist()
    var hRam = Hist()
    var hRx = Hist()
    var hTx = Hist()
    var mode = Mode.live
    /** seconds back from now (scrollback) */
    var offset = 0L
    val z = ZData()
    var zDirty = true
    var zLastNs = 0L
    var zWidth = 0
    var lastT = 0L
    var statusMsg = ""
    val statusLen: Int get() = statusMsg.length
    var showJobs = false
    /** btop memory box: one graph per kind instead of the stacked one */
    var memSplit = false
    val jobs = Jobsview.View()
    var intervalS = 1
    var wake: Array<Sock>? = null
    var frames = 0L
    var bytesOut = 0L
    val layout = Tui.Layout()
    var style = UiStyle.btop
    var tracks = Tracks()
    var netSync = false
    var narrow = false
    val cache = arrayOfNulls<HostCache>(MAX_CACHED)
    var loaded: Int? = null
    var cacheTtl = 900L
    var haveData = false
    var keyPend = ""
    var awaitLive = false
    var cachedAt = 0L
    var connecting = false
    var connectNs = 0L
    var reconnectAtNs = 0L
    var backoffMs = 0L
    var lastFrameNs = 0L
    /** The terminal is set up (connect progress can be painted). */
    var tty = false
    var slowPainted = false
    /** Live frame received while waiting for the prefill result. */
    var pendLive: ByteArray? = null
    var fleet: Fleet.Fleet? = null
    var showFleet = false
    val pv = Panels.State()
    var panelsFlip = false
    val hits = Tui.Hits()
    var vscroll = 0
    var vmax = 0
    var vpage = 0
    var vscr = Screen()
    var procsOnScreen = false
    var press: Press? = null
    var keyPendNs = 0L
    /** mouse reporting wanted (Term.mouse) */
    var mouse = false

    companion object {
        const val MAX_CACHED = 10
    }

    fun freeCached(i: Int) {
        cache[i] = null
    }

    /** Move the loaded host's state into the cache, leaving the app empty. */
    fun saveHost() {
        val i = loaded ?: return
        loaded = null
        if (i >= MAX_CACHED || dir.names.isEmpty()) return
        freeCached(i)
        cache[i] = HostCache(Os.now(), lastT, intervalS, dir, Info().also { it.copyFrom(info) }, tracks,
            hCpu, hGpu, hWatts, hRam, hRx, hTx, jobs.raw)
        hCpu = Hist(); hGpu = Array(MAX_GPUS) { Hist() }; hWatts = Hist(); hRam = Hist(); hRx = Hist(); hTx = Hist()
        jobs.raw = ByteArray(0)
        dir = Dir()
        tracks = Tracks()
    }

    /** Restore host `i` from the cache if younger than the TTL; returns when it was saved. */
    fun restoreHost(i: Int): Long? {
        if (i >= MAX_CACHED) return null
        val hc = cache[i] ?: return null
        if (Os.now() - hc.saved > cacheTtl) {
            freeCached(i)
            return null
        }
        dir = hc.dir
        tracks = hc.tracks
        info.copyFrom(hc.info)
        lastT = hc.lastT
        intervalS = hc.intervalS
        hCpu = hc.hCpu; hGpu = hc.hGpu; hWatts = hc.hWatts; hRam = hc.hRam; hRx = hc.hRx; hTx = hc.hTx
        val saved = hc.saved
        if (hc.jobs.isNotEmpty()) jobs.restore(hc.jobs, saved)
        cache[i] = null
        return saved
    }

    fun setStatus(s: String) {
        statusMsg = fmtCut(Tui.STATUS_MAX, s)
    }

    // ------------------------------------------------------------ connection

    /** Swap the shown state to hostI (see tui.zig switchState). */
    fun switchState(): Long? {
        saveHost()
        jobs.reset()
        pv.reset()
        val since = restoreHost(hostI)
        cachedAt = since ?: 0
        if (since == null) {
            hCpu.clear()
            for (h in hGpu) h.clear()
            hWatts.clear()
            hRx.clear()
            hTx.clear()
            hRam.clear()
            tracks.clear()
            dir.reset(0)
            info.set("")
            lastT = 0
        }
        loaded = hostI
        zDirty = true
        haveData = since != null
        connectNs = Os.monoNs()
        slowPainted = false
        statusMsg = ""
        return since
    }

    fun connectHost() {
        conn?.close()
        conn = null
        val retry = statusLen > 0 && loaded != null && loaded == hostI
        val since = switchState()
        connecting = true
        try {
            paintNow()
            val h = hosts[hostI]
            val sock = try { Proto.connect(h.addr) } catch (e: VErr) {
                val wait = scheduleReconnect()
                if (hostI == 0) {
                    try { startLocal() } catch (e2: VErr) {}
                    setStatus("no daemon on ${if (privacy >= 1) "this host" else h.addr}: sampling locally, retrying in ${wait}s")
                } else {
                    if (privacy >= 1) setStatus("cannot connect to ${hostName()}; retrying in ${wait}s (r now)")
                    else setStatus("cannot connect to ${h.name} (${h.addr}); retrying in ${wait}s (r now)")
                    if (!haveData) {
                        info.set("")
                        dir.reset(0)
                    }
                }
                return
            }
            reconnectAtNs = 0
            backoffMs = 0
            lastFrameNs = Os.monoNs()
            stopLocal()
            val cn = Proto.Conn(sock)
            conn = cn
            val b = Buf()
            var at = Proto.begin(b, 'i'.code)
            Proto.end(b, at)
            at = Proto.begin(b, 's'.code)
            Proto.end(b, at)
            try { cn.send(b) } catch (e: VErr) {}
            statusMsg = ""
            awaitLive = retry
            if (retry) setStatus("reconnected; waiting for data from ${hostName()}" + ELLIPSIS)
            pendLive = null
            connecting = false
            paintNow()
            prefill(since)
            val pl = pendLive
            if (pl != null) {
                try { onLive(pl) } catch (e: VErr) {}
                pendLive = null
            }
        } finally {
            connecting = false
        }
    }

    /** Arm the next reconnection attempt; returns the wait in seconds. */
    fun scheduleReconnect(): Long {
        backoffMs = if (backoffMs == 0L) 1000 else minOf(backoffMs * 2, 10_000)
        reconnectAtNs = Os.monoNs() + backoffMs * 1_000_000
        return backoffMs / 1000
    }

    fun connLost(why: String) {
        conn?.close()
        conn = null
        val wait = scheduleReconnect()
        setStatus("daemon connection $why; reconnecting in ${wait}s (r now)")
    }

    fun startLocal() {
        if (local != null) return
        val reg = Registry()
        val col = newCollector(reg)
        val l = Local(reg, col, Sample(), Procs.Scanner())
        local = l
        intervalS = cfg.interval.toInt()
        val ib = Buf()
        ib.str("host=${hostname()}\nsource=local\n")
        l.sample.reset(l.reg.count(), Os.now())
        col.sample(l.sample)
        col.info(ib)
        ib.str("procs=${l.procs.keysText()}\n")
        cfg.pricePerKwh?.let { ib.str("price_per_kwh=${zfmt(it)}\ncurrency=${cfg.currency}\n") }
        ib.str("baseline_watts=${zfmt(cfg.baselineWatts)}\npsu_efficiency=${zfmt(cfg.psuEfficiency)}\n")
        info.set(ib.toBstr())
    }

    fun stopLocal() {
        val l = local ?: return
        l.col.close()
        local = null
    }

    fun localSample() {
        val l = local ?: return
        l.sample.reset(l.reg.count(), Os.now())
        try { l.col.sample(l.sample) } catch (e: VErr) { return }
        if (dir.names.size != l.reg.count()) {
            dir.reset(l.reg.count())
            for (i in 0 until l.reg.count()) {
                val s = l.reg.get(i)
                dir.set(i, s.name, s.scale)
            }
            tracks.sync(dir.names)
        }
        for (i in 0 until l.sample.n) if (i < dir.vals.size) dir.vals[i] = l.sample.vals[i]
        haveData = true
        lastT = l.sample.t
        pushHist()
        localPanels()
    }

    /** Standalone mode: the process and sensors boxes from in-process readers. */
    fun localPanels() {
        val l = local ?: return
        if (!pv.wantProcs && !pv.wantSensors) return
        val cpuW = dir.get("p.pkg") ?: dir.get("p.apu.cpu")
        if (pv.wantProcs) l.procsW.add(cpuW)
        pv.localRefresh(l.procs, l.procsW, l.col, l.sample, cpuW)
    }

    /** Which boxes the btop layout has for this host. */
    fun boxOpts(hasPower: Boolean): Btop.Opts =
        Btop.Opts(hasPower = hasPower, procs = Panels.supportsProcs(info), sensors = Panels.supportsSensors(info), flip = panelsFlip)

    /** Load history for every graphed series, then seed values still missing from the newest bucket. */
    fun prefill(since: Long?) {
        val cn = conn ?: return
        val inf = try { awaitFrame('I'.code, 3000) } catch (e: VErr) { return }
        info.set(bs(inf))
        intervalS = clampUsize(info.num("interval") ?: 1.0, 3600).toInt()
        if (intervalS == 0) intervalS = 1
        if (dir.names.isEmpty()) {
            val d = try { awaitFrame('D'.code, 3000) } catch (e: VErr) { return }
            try { onDirectory(d) } catch (e: VErr) { return }
        }
        val names = graphNames()
        val now = Os.now()
        val iv = intervalS.toLong()
        var start = now - HIST * iv
        if (since != null) {
            if (now - since < iv) return
            start = maxOf(start, since)
        }
        val b = Buf()
        try {
            Proto.encodeQuery(b, start, now, iv, names)
            cn.send(b)
        } catch (e: VErr) { return }
        val payload = try { awaitFrame('R'.code, 5000) } catch (e: VErr) { return }
        val f = try { Proto.decodeResult(payload) } catch (e: VErr) { return }
        val look = RLook(f)
        for (i in 0 until f.nb.toInt()) {
            look.i = i
            pushDerived(derive(look))
            tracks.push(look)
        }
        for (di in dir.names.indices) {
            if (dir.vals[di] != MISSING) continue
            val sr = f.find(dir.names[di]) ?: continue
            var k = f.nb.toInt()
            while (k > 0) {
                k--
                if (sr.n[k] == 0) continue
                val v = sr.avg[k].toDouble() / sr.scale.toDouble()
                dir.vals[di] = satI64(zround(v * dir.scales[di].toDouble()))
                haveData = true
                break
            }
        }
    }

    /** Wait for one frame of type `want` and return a copy of its payload; D, I, J applied meanwhile. */
    fun awaitFrame(want: Int, timeoutMs: Int): ByteArray {
        val cn = conn ?: verr("Closed")
        while (true) {
            while (true) {
                val fr = cn.poll() ?: break
                if (fr.ty == want) return fr.payload()
                when (fr.ty) {
                    'D'.code -> try { onDirectory(fr.payload()) } catch (e: VErr) {}
                    'I'.code -> info.set(bs(fr.buf, fr.off, fr.len))
                    'J'.code -> jobs.onJobs(fr.payload())
                    'L'.code -> pendLive = fr.payload()
                    'E'.code -> verr("ServerError")
                }
            }
            if (!cn.fill(timeoutMs)) verr("Closed")
        }
    }

    /** Process every buffered frame from the daemon. */
    fun drainFrames() {
        val cn = conn ?: return
        while (true) {
            val fr = try { cn.poll() } catch (e: VErr) { null } ?: break
            when (fr.ty) {
                'D'.code -> try { onDirectory(fr.payload()) } catch (e: VErr) {}
                'L'.code -> try { onLive(fr.payload()) } catch (e: VErr) {}
                'I'.code -> info.set(bs(fr.buf, fr.off, fr.len))
                'J'.code -> jobs.onJobs(fr.payload())
                'R'.code -> onResult(fr.payload())
                'P'.code -> pv.onProcs(fr.payload())
                'N'.code -> pv.onSensors(fr.payload())
            }
        }
    }

    fun onDirectory(p: ByteArray) {
        val r = Reader(p)
        r.u32()
        val n = r.u16()
        if (n == dir.names.size && n > 0) {
            val r2 = Reader(p, r.pos)
            var same = true
            try {
                for (i in 0 until n) {
                    val name = r2.str16()
                    val scale = r2.u32()
                    if (name != dir.names[i] || (if (scale == 0L) 1L else scale) != dir.scales[i]) { same = false; break }
                }
            } catch (e: VErr) { same = false }
            if (same) {
                tracks.sync(dir.names)
                return
            }
        }
        dir.reset(n)
        for (i in 0 until n) {
            try {
                val name = r.str16()
                val scale = r.u32()
                dir.set(i, name, scale)
            } catch (e: VErr) {
                dir.keep(i)
                throw e
            }
        }
        tracks.sync(dir.names)
    }

    fun onLive(p: ByteArray) {
        val r = Reader(p)
        val t = r.i64()
        val n = r.u16()
        for (i in 0 until n) {
            val v = r.i32()
            if (i < dir.vals.size) dir.vals[i] = if (v == Proto.NONE) MISSING else v.toLong()
        }
        lastT = t
        haveData = true
        cachedAt = 0
        if (awaitLive) {
            awaitLive = false
            statusMsg = ""
        }
        pushHist()
    }

    fun pushHist() {
        pushDerived(derive(dir))
        tracks.push(dir)
    }

    fun pushDerived(d: Derived) {
        hCpu.push(d.cpu)
        for (i in 0 until MAX_GPUS) hGpu[i].push(d.gpu[i])
        hWatts.push(d.watts)
        hRam.push(d.ram)
        hRx.push(d.rx)
        hTx.push(d.tx)
    }

    // ------------------------------------------------------------ derivations

    fun gpus(): List<GpuDesc> = gpusOf(info)

    fun ifaceKind(name: String): String {
        val key = fit("if.$name", 64)
        if (key.isEmpty()) return ""
        return info.get(key) ?: ""
    }

    /** Names of the underlying series needed for graphs (for history queries); at most 512. */
    fun graphNames(): List<String> {
        val buf = ArrayList<String>(64)
        buf.addAll(fixedGraphNames)
        for (name in dir.names) {
            if (buf.size + 1 >= 512) break
            val isGpu = name.length > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && name[1] in '0'..'9' &&
                (name.endsWith(".u") || name.endsWith(".pw"))
            val isNet = name.startsWith("n.") && (name.endsWith(".rx") || name.endsWith(".tx"))
            if (isGpu || isNet) buf.add(name)
        }
        for (name in tracks.names) {
            if (buf.size >= 512) break
            buf.add(name)
        }
        return buf
    }

    /** Compute Derived from a lookup (current values or one history bucket). */
    fun derive(look: Look): Derived {
        val d = Derived()
        d.cpu = look.get("cpu")
        val u = look.get("mem.used")
        if (u != null) {
            val t = look.get("mem.total")
            if (t != null && t > 0) d.ram = 100 * u / t
        }
        val gd = gpus()
        for (i in gd.indices) d.gpu[i] = look.get(gd[i].prefix + ".u")
        d.watts = power(look).total
        var rx = 0.0
        var tx = 0.0
        var any = false
        for (name in dir.names) {
            if (!name.startsWith("n.")) continue
            val isRx = name.endsWith(".rx")
            if ((!isRx && !name.endsWith(".tx")) || name.length < 5) continue
            val kind = ifaceKind(name.substring(2, name.length - 3))
            if (kind != "ether" && kind != "wifi") continue
            val v = look.get(name) ?: continue
            any = true
            if (isRx) rx += v * 1024 else tx += v * 1024
        }
        if (any) {
            d.rx = rx
            d.tx = tx
        }
        return d
    }

    fun power(look: Look): Power = powerOf(info, look)

    // ------------------------------------------------------------ zoom queries

    fun refreshZoom(width: Int) {
        zDirty = false
        zLastNs = Os.monoNs()
        zWidth = width
        val cn = conn
        if (cn == null) {
            z.n = 0
            setStatus("history needs the daemon (vitals daemon)")
            return
        }
        val span = MODE_SPAN[mode.ordinal]
        val end = Os.now() - offset
        val start = end - span
        val want = if (style == UiStyle.btop) 2 * scr.w else width
        val nb = maxOf(minOf(want, z.cpu.size), 8)
        val step = maxOf(floorDiv(span, nb.toLong()), 1L)
        val names = graphNames()
        val b = Buf()
        try {
            Proto.encodeQuery(b, start, end, step, names)
            cn.send(b)
        } catch (e: VErr) {}
    }

    fun onResult(payload: ByteArray) {
        val f = try { Proto.decodeResult(payload) } catch (e: VErr) { return }
        val n = minOf(f.nb, z.cpu.size.toLong()).toInt()
        z.n = n
        z.start = f.start
        z.end = satAdd(f.start, satMul(f.nb, f.step))
        z.tier = if (f.tier.length > 8) f.tier.substring(0, 8) else f.tier
        var kwh = 0.0
        val look = RLook(f)
        val nan = Float.NaN
        for (i in 0 until n) {
            look.i = i
            val d = derive(look)
            z.cpu[i] = d.cpu?.toFloat() ?: nan
            for (g in 0 until MAX_GPUS) z.gpu[g][i] = d.gpu[g]?.toFloat() ?: nan
            z.watts[i] = d.watts?.toFloat() ?: nan
            z.rx[i] = d.rx?.toFloat() ?: nan
            z.tx[i] = d.tx?.toFloat() ?: nan
            z.ram[i] = d.ram?.toFloat() ?: nan
            d.watts?.let { kwh += it * f.step.toDouble() / 3.6e6 }
        }
        z.kwh = kwh
        for (ti in tracks.names.indices) {
            tracks.z[ti] = Tui.EMPTY_F
            val sr = f.find(tracks.names[ti]) ?: continue
            val out = FloatArray(n)
            val sc = (if (sr.scale == 0L) 1L else sr.scale).toDouble()
            for (i in 0 until n) out[i] = if (sr.n[i] == 0) Float.NaN else (sr.avg[i].toDouble() / sc).toFloat()
            tracks.z[ti] = out
        }
    }

    // ------------------------------------------------------------ drawing helpers

    /** Draw and flush now (connect progress, before the event loop runs). */
    fun paintNow() {
        if (!tty) return
        val sz = Tty.size() ?: intArrayOf(80, 24)
        if (sz[0] != scr.w || sz[1] != scr.h) scr.resize(sz[0], sz[1])
        draw()
        bytesOut += scr.flush()
    }

    /** What panels show while the loaded host has no data yet, or null. */
    fun loadingMsg(): String? {
        if (haveData || local != null) return null
        val host = Tui.masked(24, 1, "host ", hostI + 1, hosts[hostI].name)
        if (connecting) return fit(u8("connecting to $host…"), 96, u8("connecting…"))
        if (conn == null) return null
        if (satSub(Os.monoNs(), connectNs) > 10_000_000_000L) return fit(u8("still waiting for data from ") + host + ELLIPSIS, 96, u8("still waiting…"))
        return u8("loading…")
    }

    fun zoomed(): Boolean = mode != Mode.live && z.n > 0

    /** " · cached 12s ago" while the shown values come from the host cache. */
    fun cachedLabel(): String {
        if (cachedAt == 0L) return ""
        return u8(" · cached ") + maxOf(0L, Os.now() - cachedAt) + "s ago"
    }

    fun hostName(): String = Tui.masked(24, 1, "host ", hostI + 1, info.get("host") ?: hosts[hostI].name)

    /** The CPU model, or "CPU" at privacy 2. */
    fun cpuModel(): String = if (privacy >= 2) "CPU" else info.get("cpu") ?: "CPU"

    fun graphWidth(): Int {
        val cols = scr.w
        if (cols < 84) return minOf(cols, 72)
        return (cols - 3) / 2
    }

    // ------------------------------------------------------------ navigation

    /** Scrolling by keys, wheel, swipe or a "more" count (tui.zig nav). */
    fun nav(n: Nav, page: Boolean): Boolean {
        if (showJobs) return false
        if (showFleet) {
            val f = fleet ?: return false
            val g = f.grid
            if (!g.scrolls()) return false
            val step = when (n) {
                Nav.up, Nav.down -> 1
                Nav.page_up, Nav.page_down -> maxOf(g.vis, 2) - 1
                Nav.home, Nav.end -> g.rows
            }
            val old = f.scroll
            f.scroll = when (n) {
                Nav.up, Nav.page_up, Nav.home -> maxOf(0, f.scroll - step)
                else -> minOf(f.scroll + step, g.maxFirst())
            }
            return f.scroll != old
        }
        if (!page && pv.wantProcs && procsOnScreen && n != Nav.home && n != Nav.end) {
            val before = pv.scroll
            val pstep = when (n) {
                Nav.up, Nav.down -> 1
                else -> maxOf(pv.visible, 2) - 1
            }
            pv.scrollBy(if (n == Nav.up || n == Nav.page_up) -pstep else pstep)
            if (pv.scroll != before || vmax == 0) return true
        }
        if (vmax == 0) return false
        val step = when (n) {
            Nav.up, Nav.down -> 1
            Nav.page_up, Nav.page_down -> maxOf(vpage, 2) - 1
            Nav.home, Nav.end -> vmax
        }
        val old = vscroll
        vscroll = when (n) {
            Nav.up, Nav.page_up, Nav.home -> maxOf(0, vscroll - step)
            else -> minOf(vscroll + step, vmax)
        }
        return vscroll != old
    }

    /** Show or leave the fleet view. */
    fun toggleFleet() {
        if (showFleet) {
            showFleet = false
            fleet?.close()
            layout.valid = false
            return
        }
        if (fleet == null) fleet = try { Fleet.Fleet(hosts) } catch (e: VErr) { return }
        fleet!!.open()
        showFleet = true
    }

    /** The host offers process or sensor lists and the btop layout at this size can show them. */
    fun panelsAvail(): Boolean {
        if (!Panels.supportsProcs(info) && !Panels.supportsSensors(info)) return false
        return Btop.kindOf(scr.w, scr.h) != Btop.Kind.ticker
    }

    fun nextHost() {
        if (hosts.size < 2) return
        hostI = (hostI + 1) % hosts.size
        connectHost()
    }

    fun prevHost() {
        if (hosts.size < 2) return
        hostI = (hostI + hosts.size - 1) % hosts.size
        connectHost()
    }

    fun zoom(d: Int) {
        val nm = (mode.ordinal + d).coerceIn(0, MODE_SPAN.size - 1)
        mode = Mode.entries[nm]
        if (mode == Mode.live) offset = 0
        zDirty = true
    }

    fun scroll(d: Int) {
        if (mode == Mode.live) {
            if (d > 0) {
                mode = Mode.h1
                offset = 0
                zDirty = true
            }
            return
        }
        val span = MODE_SPAN[mode.ordinal]
        val oldest = maxOf(cfg.tiers.m15.retention, cfg.tiers.m1.retention, cfg.tiers.raw.retention)
        offset = satAdd(offset, floorDiv(span, 2L) * d).coerceIn(0L, maxOf(oldest, 0L))
        zDirty = true
    }
}

private val fixedGraphNames = listOf("cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall")

/** GPUs from info lines "gpu.<prefix>=<name>" (at most MAX_GPUS). */
fun gpusOf(info: Info): List<GpuDesc> {
    val out = ArrayList<GpuDesc>(MAX_GPUS)
    val t = info.text
    if (!t.contains("gpu.")) return out
    for (line in info.lines()) {
        if (!line.startsWith("gpu.")) continue
        val eq = line.indexOf('=')
        if (eq < 0) continue
        if (out.size == MAX_GPUS) break
        if (eq <= 4) continue
        val pre = line.substring(4, eq)
        val kind = if (pre[0] == 'g') GpuKind.nvidia else if (pre[0] == 'a') GpuKind.amd else GpuKind.apple
        out.add(GpuDesc(if (pre.length > 8) pre.substring(0, 8) else pre, kind, line.substring(eq + 1)))
    }
    return out
}

/** Power breakdown from a host's info and a value lookup. */
fun powerOf(info: Info, look: Look): Power {
    val p = Power()
    val sysw = look.get("p.sys")
    if (sysw != null) {
        p.add("CPU", look.get("p.cpu"), null)
        p.add("GPU", look.get("p.gpu"), null)
        look.get("p.ane")?.let { if (it > 0.05) p.add("ANE", it, null) }
        look.get("p.dram")?.let { p.add("DRAM", it, null) }
        look.get("p.display")?.let { if (it > 0.05) p.add("Display", it, null) }
        var known = 0.0
        for (pt in p.parts) known += pt.w ?: 0.0
        if (sysw - known > 0.05) p.add("Other", sysw - known, null)
        p.total = sysw
        p.label = "whole Mac"
        return p
    }
    val apu = look.get("p.apu")
    if (apu != null) {
        val gfx = look.get("p.apu.gfx")
        p.add("CPU", look.get("p.apu.cpu"), null)
        if (gfx != null) {
            p.add("GPU", gfx, null)
            p.add("SoC", look.get("p.apu.soc"), null)
        } else p.add("GPU+SoC", look.get("p.apu.soc"), null)
        p.total = apu
        p.label = "chip"
        return p
    }
    val cpuw = look.get("p.cpu")
    if (cpuw != null) {
        p.add("CPU", cpuw, null)
        p.add("GPU", look.get("p.gpu"), null)
        p.total = cpuw + (look.get("p.gpu") ?: 0.0) + (look.get("p.ane") ?: 0.0)
        p.label = "chip"
        return p
    }
    val pkg = look.get("p.pkg")
    p.add("CPU", pkg, null)
    var gsum = 0.0
    var ng = 0
    for (g in gpusOf(info)) {
        val w = look.get(g.prefix + ".pw")
        val lim = look.get(g.prefix + ".pl")
        p.add("GPU", w, lim)
        if (w != null) {
            gsum += w
            ng++
        }
    }
    if (pkg != null && ng > 0) {
        p.total = pkg + gsum
        p.label = "CPU+GPU"
    } else if (ng > 0) {
        p.total = gsum
        p.label = "GPU only"
        p.note = info.get("note.rapl") ?: "CPU power: RAPL is root-only (install vitals-rapl)"
    } else if (pkg != null) {
        p.total = pkg
        p.label = "CPU"
    }
    return p
}
