package vitals

import vitals.Btop.Rect
import vitals.Btop.Reg
import vitals.Btop.Seg
import vitals.Tui.privacy
import vitals.Tui.ucut
import vitals.Tui.ulen

// panels.zig: the btop view's process and sensors boxes: request state
// (answers from the daemon's `p` / `n` requests, or the local collector), key
// handling and drawing. Requests are sent only while a box is on screen and
// only to daemons that advertise them (`procs=` / `sensors=1` info keys).

object Panels {
    const val MAX_ROWS = 500
    const val MAX_SENSORS = 1024

    /** Hotkeys of the sort keys, in Procs.Key order. */
    val SORT_KEYS = charArrayOf('c', 'm', 'd', 'n', 'e')

    class State {
        var key = Procs.Key.cpu
        var scroll = 0
        val hdr = Procs.Header()
        val rows = Array(MAX_ROWS) { Procs.Row() }
        var nrows = 0
        var haveProcs = false
        val ents = arrayOfNulls<Sensors.Entry>(MAX_SENSORS)
        var nents = 0
        var haveSensors = false
        var pReqNs = 0L
        var sReqNs = 0L
        /** set while drawing: the boxes are on screen (requests are made only then) */
        var wantProcs = false
        var wantSensors = false
        /** process rows that fit in the box (scroll paging, request size) */
        var visible = 20

        fun row(i: Int): Procs.Row = rows[i]
        fun ent(i: Int): Sensors.Entry = ents[i]!!

        /** Another host: nothing of the previous one stays. */
        fun reset() {
            nrows = 0
            nents = 0
            haveProcs = false
            haveSensors = false
            pReqNs = 0
            sReqNs = 0
            scroll = 0
            hdr.reset()
        }

        fun onProcs(payload: ByteArray) {
            nrows = Procs.parse(bs(payload), hdr, rows)
            haveProcs = true
        }

        fun onSensors(payload: ByteArray) {
            val l = Sensors.parse(bs(payload), MAX_SENSORS)
            for (k in l.indices) ents[k] = l[k]
            nents = l.size
            haveSensors = true
        }

        fun wantRows(): Int = minOf(MAX_ROWS, maxOf(40, scroll + visible + 20))

        /** Ask the daemon for what the visible boxes show: processes every sampling interval (at least 2 s and the daemon's scan interval), sensors every 5 s. Old daemons are never asked. */
        fun maybeRequest(cn: Proto.Conn, info: Tui.Info, intervalS: Int) {
            val now = Os.monoNs()
            val scanS = if (hdr.interval >= 1 && hdr.interval <= 60) hdr.interval.toLong() else 0L
            val every = if (haveProcs && hdr.window == 0.0) NS else maxOf(intervalS.toLong(), 2L, scanS) * NS
            if (wantProcs && supportsProcs(info) && (pReqNs == 0L || usatSub(now, pReqNs) >= every)) {
                pReqNs = now
                val b = ByteArray(8)
                b[0] = 4
                b[4] = 'p'.code.toByte()
                b[5] = key.ordinal.toByte()
                val n = wantRows()
                b[6] = n.toByte()
                b[7] = (n shr 8).toByte()
                try { cn.send(b, 0, 8) } catch (e: VErr) {}
            }
            if (wantSensors && supportsSensors(info) && (sReqNs == 0L || usatSub(now, sReqNs) >= 5 * NS)) {
                sReqNs = now
                val b = ByteArray(5)
                b[0] = 1
                b[4] = 'n'.code.toByte()
                try { cn.send(b, 0, 5) } catch (e: VErr) {}
            }
        }

        /** Standalone TUI: the same answers from an in-process scanner and collector. */
        fun localRefresh(sc: Procs.Scanner, pw: Procs.PowerMean, col: Collector, sample: Sample, cpuW: Double?) {
            val b = Buf()
            if (wantProcs) {
                if (key == Procs.Key.net) sc.wantNet(Os.monoNs())
                val now0 = Os.monoNs()
                val scan = sc.periodNs <= Procs.PERIOD_SMALL_NS || sc.windowS == 0.0 || sc.due(now0, 100_000_000L)
                if (scan) sc.scan(now0, pw.take(cpuW))
                if (scan || pReqNs == 0L) {
                    pReqNs = now0
                    try { sc.write(b, Procs.Opts(key = key, n = wantRows())) } catch (e: VErr) { return }
                    onProcs(b.items())
                }
            }
            val now = Os.monoNs()
            if (wantSensors && (sReqNs == 0L || usatSub(now, sReqNs) >= 5 * NS)) {
                sReqNs = now
                b.clear()
                b.str("t=0\n\n")
                try { col.sensorList(b, sample) } catch (e: VErr) { return }
                onSensors(b.items())
            }
        }

        /** A key for the boxes; true when handled. Sort keys the host does not offer do nothing. */
        fun onKey(k: Int, info: Tui.Info): Boolean {
            for (i in SORT_KEYS.indices) if (k == SORT_KEYS[i].code) {
                if (!hasKey(info, Procs.Key.entries[i])) return false
                key = Procs.Key.entries[i]
                scroll = 0
                pReqNs = 0
                return true
            }
            return false
        }

        /** Scroll the process list by `n` rows (negative: up). */
        fun scrollBy(n: Int) {
            val max = maxScroll()
            scroll = (scroll.toLong() + n).coerceIn(0L, max.toLong()).toInt()
            pReqNs = 0
        }

        fun maxScroll(): Int {
            val total = maxOf(usatSub(hdr.procs, hdr.unreadable), nrows.toLong())
            return maxOf(0L, minOf(total, MAX_ROWS.toLong()) - visible).toInt()
        }
    }

    private const val NS = 1_000_000_000L

    fun supportsProcs(info: Tui.Info): Boolean {
        val v = info.get("procs") ?: return false
        return v.isNotEmpty()
    }

    fun supportsSensors(info: Tui.Info): Boolean = info.get("sensors") != null

    fun hasKey(info: Tui.Info, k: Procs.Key): Boolean {
        val v = info.get("procs") ?: ""
        val want = Procs.keyName(k)
        var pos = 0
        while (true) {
            val c = v.indexOf(',', pos)
            val e = if (c < 0) v.length else c
            if (e - pos == want.length && v.regionMatches(pos, want, 0, want.length)) return true
            if (c < 0) return false
            pos = c + 1
        }
    }

    // ------------------------------------------------------------ drawing

    /** A byte rate for a column headed "/s": "1.2M", "0". */
    private fun rate(x: Double): String {
        if (x < 0.5) return "0"
        return Tui.human(x, "", 24)
    }

    private fun trimStartSp(s: String): String {
        var i = 0
        while (i < s.length && s[i] == ' ') i++
        return if (i == 0) s else s.substring(i)
    }

    /** The command line without what the name already says. */
    fun argsTail(name: String, args: String): String {
        // a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
        if (args.isNotEmpty() && args[0] == '/' && name.isNotEmpty()) {
            var pos = 0
            while (true) {
                val at = args.indexOf(name, pos)
                if (at < 0) break
                val end = at + name.length
                if (at > 0 && args[at - 1] == '/' && (end == args.length || args[end] == ' ')) {
                    val head = args.substring(0, at)
                    if (head.indexOf(' ') < 0 || head.indexOf(".app/") >= 0) return trimStartSp(args.substring(end))
                }
                pos = at + 1
            }
        }
        val spi = args.indexOf(' ')
        val sp = if (spi < 0) args.length else spi
        val argv0 = args.substring(0, sp)
        val slash = argv0.lastIndexOf('/')
        if (slash < 0) return args
        val base = argv0.substring(slash + 1)
        val rest = trimStartSp(args.substring(sp))
        // macOS truncates p_comm to 16 bytes
        if (base == name || (name.length >= 15 && base.startsWith(name))) return rest
        return args.substring(argv0.length - base.length)
    }

    private enum class Col { pid, pname, user, cpu, mem, disk, net, energy }

    private val WANT_C = arrayOf(Col.pid, Col.user, Col.cpu, Col.mem, Col.disk, Col.net, Col.energy)
    private val WANT_W = intArrayOf(8, 9, 6, 7, 8, 8, 7)
    private val DROP_ORDER = arrayOf(Col.user, Col.net, Col.disk, Col.energy, Col.pid, Col.mem)
    private val S_DN = u8("▼")
    private val S_ARROWS = u8("↑↓ ")
    private val S_LOADING = u8("loading…")
    private val S_DEG = u8("°C")

    /** The process box: a header row and one row per process, sorted by the chosen key; the sort keys the host offers are tags in the top border, the scroll position in the bottom one. */
    fun procBox(app: App, r: Rect) {
        val s = app.scr
        val pv = app.pv
        pv.wantProcs = true
        // the wheel over the box scrolls the list
        app.procsOnScreen = app.hits.add(r.x, r.y, r.w, r.h, Act.PROCS)
        val col = Btop.T().procBox
        val inr = Btop.box(s, r, col, "", "proc")
        // sort keys, right-aligned in the top border
        run {
            var fullW = 0
            var shortW = 0
            for (i in SORT_KEYS.indices) {
                val k = Procs.Key.entries[i]
                if (!hasKey(app.info, k)) continue
                fullW += 2 + 2 + Procs.keyNames[i].length + (if (pv.key == k) 1 else 0)
                shortW += 2 + 1 + (if (pv.key == k) 1 else 0)
            }
            val titleW = 9
            val mode = if (fullW + titleW <= r.w) 2 else if (shortW + titleW <= r.w) 1 else 0
            var end = maxOf(0, r.w - 1)
            var i = SORT_KEYS.size
            while (i > 0) {
                i -= 1
                val k = Procs.Key.entries[i]
                if (!hasKey(app.info, k)) continue
                val active = pv.key == k
                if (mode == 0 && !active) continue
                val t = if (mode == 2) fit(" " + Procs.keyNames[i] + (if (active) S_DN else ""), 16) else if (active) S_DN else ""
                val segs = arrayOf(Seg(SORT_KEYS[i].toString(), Btop.hiSt()), Seg(t, if (active) Btop.titleSt() else Btop.inactive()))
                if (end < titleW + Btop.tagWidth(segs)) break
                val w = Btop.tagR(s, r, end, 0, col, segs, false)
                if (w == 0) break
                // a click on the tag sorts as its key does
                app.hits.add(r.x + end - w, r.y, w, 1, Act.key(SORT_KEYS[i]))
                end -= w
            }
        }
        if (inr.r.w < 14 || inr.r.h < 2) return
        if (!pv.haveProcs) {
            val m = app.loadingMsg() ?: S_LOADING
            inr.text(maxOf(0, inr.r.w - ulen(m)) / 2, inr.r.h / 2, ucut(m, inr.r.w), Btop.plain)
            return
        }
        val W = inr.r.w
        val H = inr.r.h
        pv.visible = H - 1
        if (pv.scroll > pv.maxScroll()) pv.scroll = pv.maxScroll()
        val hdr = pv.hdr
        // command lines come only over the Unix socket
        var anyArgs = false
        var netData = false
        for (ri in 0 until pv.nrows) {
            val row = pv.row(ri)
            if (row.args.isNotEmpty()) anyArgs = true
            if (row.rx != null || row.tx != null) netData = true
        }
        val on = booleanArrayOf(
            true,
            privacy == 0 && W >= 66,
            true,
            true,
            hdr.keys[Procs.Key.disk.ordinal],
            hdr.keys[Procs.Key.net.ordinal] && (netData || pv.key == Procs.Key.net),
            hdr.keys[Procs.Key.energy.ordinal],
        )
        val nameMin = 14
        while (true) {
            var used = 0
            for (i in WANT_C.indices) if (on[i]) used += WANT_W[i]
            if (used + nameMin <= W) break
            var dropped = false
            for (dc in DROP_ORDER) {
                for (i in WANT_C.indices) if (WANT_C[i] == dc && on[i] && !isSortCol(dc, pv.key)) {
                    on[i] = false
                    dropped = true
                    break
                }
                if (dropped) break
            }
            if (!dropped) break
        }
        var fixed = 0
        for (i in WANT_C.indices) if (on[i]) fixed += WANT_W[i]
        val nameW = maxOf(0, W - fixed)
        // header row, laid out as the rows are: without the pid column the name comes first
        run {
            var x = 0
            val hs = Btop.titleSt()
            val prog = if (privacy == 0 && anyArgs && nameW >= 18) "Program  Command" else "Program"
            if (!on[0]) {
                inr.text(0, 0, prog, hs)
                x = nameW
            }
            for (i in WANT_C.indices) {
                if (!on[i]) continue
                val c = WANT_C[i]
                val cw = WANT_W[i]
                if (c == Col.pid) {
                    inr.textR(x + cw - 1, 0, "Pid", hs)
                    x += cw
                    inr.text(x, 0, prog, hs)
                    x += nameW
                    continue
                }
                val label = when (c) {
                    Col.user -> "User"
                    Col.cpu -> "Cpu%"
                    Col.mem -> "Mem"
                    Col.disk -> "Disk/s"
                    Col.net -> "Net/s"
                    Col.energy -> if (hdr.energyEst) "W est" else "Watts"
                    else -> ""
                }
                val sortMark = isSortCol(c, pv.key)
                if (c == Col.user) inr.text(x, 0, label, hs) else inr.textR(x + cw, 0, label, if (sortMark) Btop.hiSt() else hs)
                x += cw
            }
        }
        // rows
        var y = 1
        var ri = pv.scroll
        while (y < H && ri < pv.nrows) {
            val row = pv.row(ri)
            var x = 0
            if (!on[0]) {
                procName(inr, 0, y, nameW, row, ri)
                x = nameW
            }
            for (i in WANT_C.indices) {
                if (!on[i]) continue
                val c = WANT_C[i]
                val cw = WANT_W[i]
                when (c) {
                    Col.pid -> {
                        inr.textR(x + cw - 1, y, fit(row.pid.toString(), 24), Btop.gtext())
                        x += cw
                        procName(inr, x, y, nameW, row, ri)
                        x += nameW
                        continue
                    }
                    Col.user -> inr.text(x, y, ucut(row.user, cw - 1), Btop.inactive())
                    Col.cpu -> {
                        val v = row.cpu
                        inr.textR(x + cw, y, if (v != null) fit(zfmt(v, if (v >= 100) 0 else 1), 24) else "-", Btop.pctStyle(if (v != null) minOf(v, 100.0) else null))
                    }
                    Col.mem -> inr.textR(x + cw, y, row.mem?.let { Tui.human(it, "", 24) } ?: "-", Btop.plain)
                    Col.disk -> inr.textR(x + cw, y, if (row.rd == null && row.wr == null) "-" else rate((row.rd ?: 0.0) + (row.wr ?: 0.0)), Btop.plain)
                    Col.net -> inr.textR(x + cw, y, if (row.rx == null && row.tx == null) "-" else rate((row.rx ?: 0.0) + (row.tx ?: 0.0)), Btop.plain)
                    Col.energy -> {
                        val v = row.watts
                        inr.textR(x + cw, y, if (v != null) fit(zfmt(v, if (v >= 10) 1 else 2), 24) else "-", Btop.plain)
                    }
                    else -> {}
                }
                x += cw
            }
            y += 1
            ri += 1
        }
        if (pv.nrows == 0) inr.text(0, 1, "no readable processes", Btop.inactive())
        // bottom border: position and what was not readable
        if (!Btop.bare && r.h >= 3) {
            val total = maxOf(usatSub(hdr.procs, hdr.unreadable), pv.nrows.toLong())
            val first = minOf(pv.scroll + 1, pv.nrows)
            val last = minOf(pv.scroll + H - 1, pv.nrows)
            val scrollable = total > H - 1
            val pos = if (scrollable) fit("$S_ARROWS$first-$last/$total", 48) else fit("$total processes", 48)
            val w1 = Btop.tag(s, r, 2, r.h - 1, col, arrayOf(Seg(pos, Btop.gtext())), true)
            if (hdr.unreadable > 0) {
                val t = fit("${hdr.unreadable} other users' not readable", 48)
                if (2 + w1 + ulen(t) + 6 <= r.w) Btop.tagR(s, r, maxOf(0, r.w - 1), r.h - 1, col, arrayOf(Seg(t, Btop.inactive())), true)
            }
        }
    }

    private fun isSortCol(c: Col, k: Procs.Key): Boolean = when (k) {
        Procs.Key.cpu -> c == Col.cpu
        Procs.Key.mem -> c == Col.mem
        Procs.Key.disk -> c == Col.disk
        Procs.Key.net -> c == Col.net
        Procs.Key.energy -> c == Col.energy
    }

    /** Program name, then (privacy off, room left) its command line dimmed. */
    private fun procName(inr: Reg, x: Int, y: Int, w: Int, row: Procs.Row, i: Int) {
        if (w < 2) return
        val name = if (privacy >= 2) fit("process ${i + 1}", 32) else if (row.name.isNotEmpty()) row.name else "?"
        val nw = minOf(ulen(name), w - 1)
        inr.text(x, y, ucut(name, nw), Btop.plain)
        if (privacy > 0 || row.args.isEmpty()) return
        val room = maxOf(0, w - (nw + 2))
        if (room < 6) return
        val tail = argsTail(row.name, row.args)
        if (tail.isNotEmpty()) inr.text(x + nw + 1, y, ucut(tail, room), Btop.inactive())
    }

    // ------------------------------------------------------------ sensors

    private fun unitText(e: Sensors.Entry): String {
        val v = e.value ?: return if (e.text.isNotEmpty()) e.text else "-"
        val c = 24
        return when (e.unit) {
            "C" -> fit(zfmt(v, 0) + S_DEG, c)
            "rpm" -> fit(zfmt(v, 0) + "rpm", c)
            "V" -> fit(zfmt(v, 2) + "V", c)
            "A" -> fit(zfmt(v, 2) + "A", c)
            "W" -> if (kotlin.math.abs(v) < 10) fit(zfmt(v, 2) + "W", c) else fit(zfmt(v, 1) + "W", c)
            "%" -> fit(zfmt(v, 0) + "%", c)
            "min" -> {
                val m = clampUsize(maxOf(v, 0.0), Long.MAX_VALUE)
                val mm = m % 60
                fit("${m / 60}h${if (mm < 10) "0" else ""}${mm}m", c)
            }
            "mAh" -> fit(zfmt(v, 0) + "mAh", c)
            "Wh" -> fit(zfmt(v, 1) + "Wh", c)
            else -> fit(zfmt(v, 0), c)
        }
    }

    private fun valueStyle(e: Sensors.Entry): Style {
        val v = e.value ?: return Btop.inactive()
        if (e.unit == "C") return Btop.tempStyle(v)
        val m = e.max
        if (m != null && m > 0) return Btop.pctStyle(100 * v / m)
        return Btop.plain
    }

    private class GroupSpan(val name: String, val first: Int) {
        var n = 0
        var shown = 0
        var max: Double? = null
        var temps = false
    }

    /** The sensors box: groups flowing down columns; when not every reading fits, each group shows its hottest (largest) readings and how many more it has. */
    fun sensorsBox(app: App, r: Rect) {
        val s = app.scr
        val pv = app.pv
        pv.wantSensors = true
        val col = Btop.T().cpuBox
        val inr = Btop.box(s, r, col, "", "sensors")
        if (inr.r.w < 12 || inr.r.h < 1) return
        if (!pv.haveSensors) {
            val m = app.loadingMsg() ?: S_LOADING
            inr.text(maxOf(0, inr.r.w - ulen(m)) / 2, inr.r.h / 2, ucut(m, inr.r.w), Btop.plain)
            return
        }
        if (pv.nents == 0) {
            inr.text(0, 0, "no sensors readable on this host", Btop.inactive())
            return
        }
        val n = pv.nents
        val idx = Array(n) { it }
        idx.sortWith { a, b ->
            val ga = Sensors.groupRank(pv.ent(a).group)
            val gb = Sensors.groupRank(pv.ent(b).group)
            if (ga != gb) ga.compareTo(gb)
            else {
                val o = if (ga == Sensors.groups.size) cmpBytes(pv.ent(a).group, pv.ent(b).group) else 0
                if (o != 0) o else a.compareTo(b)
            }
        }
        val spans = ArrayList<GroupSpan>(32)
        for (i in 0 until n) {
            val e = idx[i]
            val g = pv.ent(e).group
            if (spans.isEmpty() || spans[spans.size - 1].name != g) {
                if (spans.size == 32) break
                spans.add(GroupSpan(g, i))
            }
            val sp = spans[spans.size - 1]
            sp.n += 1
            val v = pv.ent(e).value
            if (v != null && pv.ent(e).unit == "C") {
                sp.temps = true
                sp.max = sp.max?.let { maxOf(it, v) } ?: v
            }
        }
        val ns = spans.size
        val cwMin = 24
        val ncols = maxOf(1, minOf(inr.r.w / cwMin, 6))
        val cw = inr.r.w / ncols
        val budget = ncols * inr.r.h
        // too little room for a header and a reading per group: one summary line per group
        if (budget < 2 * ns) {
            for (gi in 0 until ns) {
                val sp = spans[gi]
                val cx = gi / inr.r.h
                if (cx >= ncols) break
                val g = inr.sub(cx * cw, 0, cw - 1, inr.r.h)
                val y = gi % inr.r.h
                var best = -1
                for (j in sp.first until sp.first + sp.n) {
                    val e = idx[j]
                    val v = pv.ent(e).value ?: continue
                    if (sp.temps && pv.ent(e).unit != "C") continue
                    if (best < 0 || v > pv.ent(best).value!!) best = e
                }
                g.text(0, y, sp.name, Btop.titleSt())
                val cnt = " ${sp.n}"
                if (ulen(sp.name) + ulen(cnt) + 10 <= g.r.w) g.text(ulen(sp.name), y, cnt, Btop.inactive())
                if (best >= 0) g.textR(g.r.w, y, unitText(pv.ent(best)), valueStyle(pv.ent(best)))
            }
            return
        }
        // one header line per group, then entries round-robin across groups
        var left = maxOf(0, budget - ns)
        var progress = true
        while (left > 0 && progress) {
            progress = false
            for (sp in spans) {
                if (left == 0) break
                if (sp.shown < sp.n) {
                    sp.shown += 1
                    left -= 1
                    progress = true
                }
            }
        }
        // a group whose header alone would end a column moves to the next one
        var cx = 0
        var cy = 0
        for (sp in spans) {
            if (cx >= ncols) break
            if (cy + 1 >= inr.r.h && sp.shown > 0 && cy > 0) {
                cx += 1
                cy = 0
                if (cx >= ncols) break
            }
            val g = inr.sub(cx * cw, 0, cw - 1, inr.r.h)
            g.text(0, cy, sp.name, Btop.titleSt())
            if (sp.shown < sp.n) {
                val mx = sp.max
                val more = if (sp.temps && mx != null) fit("+${sp.n - sp.shown} max " + zfmt(mx, 0) + S_DEG, 32) else fit("+${sp.n - sp.shown}", 32)
                if (ulen(sp.name) + 1 + ulen(more) <= g.r.w) g.textR(g.r.w, cy, more, Btop.inactive())
            }
            cy += 1
            // the shown entries: all in order, or the largest values first
            val pick = Array(sp.n) { idx[sp.first + it] }
            if (sp.shown < sp.n) pick.sortWith { a, b -> (pv.ent(b).value ?: -1e9).compareTo(pv.ent(a).value ?: -1e9) }
            var shown = 0
            for (k in 0 until sp.n) {
                if (shown == sp.shown) break
                if (cy >= inr.r.h) {
                    cx += 1
                    cy = 0
                    if (cx >= ncols) break
                }
                val gg = inr.sub(cx * cw, 0, cw - 1, inr.r.h)
                val ent = pv.ent(pick[k])
                val v = unitText(ent)
                val label = if (privacy >= 2) fmtCut(32, sp.name + " " + (k + 1)) else ent.label
                val room = maxOf(0, gg.r.w - (ulen(v) + 1))
                gg.text(0, cy, ucut(label, room), Btop.plain)
                gg.textR(gg.r.w, cy, v, valueStyle(ent))
                cy += 1
                shown += 1
            }
        }
    }

    /** std.mem.order on byte strings. */
    private fun cmpBytes(a: String, b: String): Int {
        val n = minOf(a.length, b.length)
        for (i in 0 until n) {
            val d = a[i].code - b[i].code
            if (d != 0) return d
        }
        return a.length - b.length
    }
}
