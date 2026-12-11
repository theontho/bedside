package vitals

import vitals.Tui.Derived
import vitals.Tui.Dir
import vitals.Tui.GpuDesc
import vitals.Tui.GpuKind
import vitals.Tui.Hint
import vitals.Tui.LayoutKey
import vitals.Tui.Nav
import vitals.Tui.UiStyle
import vitals.Tui.human
import vitals.Tui.pctColor
import vitals.Tui.privacy
import vitals.Tui.ulen
import vitals.Tui.wattsStr

// tui.zig, part 3: App.draw and the classic view.

/** A panel being measured (dry) or drawn. */
class P(val scr: Screen, val x: Int, val w: Int, val y: Int, val dry: Boolean) {
    var lines = 0
    fun row(): Int = y + lines
    fun nl() { lines++ }
    fun txt(col: Int, s: String, st: Style): Int {
        if (dry || col >= w) return ulen(s)
        return scr.text(x + col, row(), s, st, w - col)
    }
    fun rep(col: Int, ch: Int, n: Int, st: Style) {
        if (dry) return
        var i = 0
        while (i < n && col + i < w) {
            scr.put(x + col + i, row(), ch, st)
            i++
        }
    }
    fun put(col: Int, ch: Int, st: Style) {
        if (dry || col >= w) return
        scr.put(x + col, row(), ch, st)
    }
}

/** A slice of zoom buckets as a graph source (NaN = missing). */
class ZSrc(val v: FloatArray, val len: Int) : GSrc {
    override fun at(n: Int, i: Int): Float {
        if (n > len) {
            if (i < n - len) return Float.NaN
            return at(len, i - (n - len))
        }
        return v[len - n + i]
    }
    fun max(n: Int): Float {
        var m = 0f
        val k = minOf(n, len)
        for (i in len - k until len) { val x = v[i]; if (!x.isNaN()) m = maxOf(m, x) }
        return m
    }
}

fun lastZ(v: FloatArray, n: Int): Double? {
    var i = n
    while (i > 0) {
        i--
        if (!v[i].isNaN()) return v[i].toDouble()
    }
    return null
}

private val S_TOO_SMALL = "vitals: too small"
private val J_BACK = "j back"

fun App.draw() {
    val s = scr
    s.clear()
    hits.clear()
    vmax = 0
    vpage = 0
    procsOnScreen = false
    pv.wantProcs = false
    pv.wantSensors = false
    val tiny = if (style == UiStyle.btop && !showJobs) (s.w < 16 || s.h < 2) else (s.w < 20 || s.h < 5)
    if (tiny) {
        s.text(0, 0, S_TOO_SMALL, Style.dim_, s.w)
        return
    }
    if (showFleet) {
        val f = fleet
        if (f != null) return Fleet.draw(f, s, statusMsg, hits)
    }
    if (showJobs) {
        jobs.price = info.num("price_per_kwh")
        jobs.currency = info.get("currency") ?: "$"
        jobs.macos = (info.get("os") ?: "") == "macos"
        val lm = loadingMsg()
        if (lm != null && connecting) {
            s.text(0, 0, hostName(), Style.bold_, s.w)
            s.text(0, 2, lm, Style.dim_, s.w)
            return
        }
        val jv = info.get("jobs")
        jobs.off = jv != null && jv == "0"
        val tracked: Boolean? = if (info.get("host") == null) null else jv != null && jv == "1"
        jobs.draw(s, hostName(), conn != null, tracked)
        if (s.w >= 6) {
            val base = (s.h - 1) * s.w
            var ok = true
            for (i in 0 until 6) ok = ok && s.ch[base + i] == J_BACK[i].code
            if (ok) hits.add(0, s.h - 1, 6, 1, Act.key('j'))
        }
        return
    }
    if (style == UiStyle.btop && Btop.fits(s.w, s.h)) {
        Btop.draw(this)
        return
    }
    val lm = loadingMsg()
    if (lm != null) {
        s.text(0, 0, hostName(), Style.bold_, s.w)
        s.text(maxOf(0, s.w - ulen(lm)) / 2, s.h / 2, lm, Style.dim_, s.w)
        footer(s.h - 1, s.w)
        return
    }
    val cols = s.w
    val rows = s.h
    val ncol = if (cols < 84) 1 else 2
    val colw = if (ncol == 1) minOf(cols, 72) else (cols - 3) / 2
    narrow = ncol == 1
    val heights = IntArray(16)
    val measure = { gh: Int, out: IntArray -> panels(P(s, 0, colw, 0, true), gh, out) }
    val key = LayoutKey(cols, rows, hostI, measure(0, heights), gpus().size, 0)
    val np = layout.plan(key, rows, ncol, measure, heights)
    val gh = layout.gh
    val d = derive(dir)
    header(d, if (ncol == 1) colw else cols)
    if (ncol == 1) {
        var y = 1
        for (pi in 0 until np) {
            panel(pi, P(s, 0, colw, y, false), gh)
            y += heights[pi]
        }
        footer(y, colw)
    } else {
        var yl = 1
        var yr = 1
        for (pi in 0 until np) {
            if (layout.side[pi] == 0) {
                panel(pi, P(s, 0, colw, yl, false), gh)
                yl += heights[pi]
            } else {
                panel(pi, P(s, colw + 3, colw, yr, false), gh)
                yr += heights[pi]
            }
        }
        val bottom = maxOf(yl, yr)
        for (y in 1 until minOf(bottom, rows)) s.put(colw + 1, y, 0x2502, Style.dim_)
        footer(bottom, cols)
    }
}

private fun p2(v: Int) = v.toString().padStart(2, '0')

fun App.header(d: Derived, w: Int) {
    val s = scr
    val host = hostName()
    val tm = localTm(if (lastT > 0) lastT else Os.now())
    val clock = "${p2(tm.hour)}:${p2(tm.min)}:${p2(tm.sec)}"
    val pw = d.watts?.let { u8("↯") + wattsStr(it) } ?: ""
    val used = ulen(host) + clock.length + ulen(pw)
    val gap = if (w > used) w - used else 1
    var x = s.text(0, 0, host, Style.bold_, w)
    val cl = cachedLabel()
    if (cl.isNotEmpty() && x + ulen(cl) + 2 < gap / 2 + x) x += s.text(x, 0, cl, Style.dim_, w - x)
    x += gap / 2
    x += s.text(x, 0, pw, Style.fgc(Color.yellow), w - minOf(x, w))
    x += gap - gap / 2
    s.text(x, 0, clock, Style.dim_, w - minOf(x, w))
}

private val UP_ROWS = u8("▲ ")
private val DOWN_ROWS = u8("▼ ")
private val LEFT = u8("←")
private val RIGHT = u8("→")

fun App.footer(y: Int, w: Int) {
    val s = scr
    if (y >= s.h) return
    val up = if (vscroll > 0) UP_ROWS + vscroll + " rows" else ""
    val down = if (vscroll < vmax) DOWN_ROWS + (vmax - vscroll) + " rows" else ""
    if (statusLen > 0) {
        val segs = listOf(
            Hint(statusMsg, st = Style.fgc(Color.yellow)),
            Hint(up, Act.nav(Nav.page_up)),
            Hint(down, Act.nav(Nav.page_down)),
        )
        Tui.hintLine(s, y, w, segs, 1, hits)
        return
    }
    val m = Tui.modeName[mode.ordinal]
    val modeS = if (offset > 0) "$m -${floorDiv(offset, 3600L)}h" else m
    val btop = style == UiStyle.btop
    val segs = listOf(
        Hint("q quits"),
        Hint(modeS),
        Hint("+", Act.key('+')),
        Hint("/", join = true),
        Hint("-", Act.key('-'), join = true),
        Hint(" zoom", join = true),
        Hint(LEFT, Act.key('h')),
        Hint(RIGHT, Act.key('l'), join = true),
        Hint(" scroll", join = true),
        Hint(if (btop) "b classic" else "b btop", Act.key('b')),
        Hint(if (!btop) "" else if (netSync) "s unsync" else "s sync", Act.key('s')),
        Hint(if (!(btop && panelsAvail())) "" else if (pv.wantProcs || pv.wantSensors) "o hide procs" else "o procs", Act.key('o')),
        Hint(if (hosts.size > 1) "tab host" else "", Act.key('\t')),
        Hint("j jobs", Act.key('j')),
        Hint(when (privacy) { 0 -> "p privacy"; 1 -> "p privacy:names"; else -> "p privacy:all" }, Act.key('p')),
        Hint("${intervalS}s"),
        Hint(up, Act.nav(Nav.page_up)),
        Hint(down, Act.nav(Nav.page_down)),
    )
    Tui.hintLine(s, y, w, segs, segs.size - 2, hits)
}

private val SEC_A = u8("─ ")

fun section(p: P, title: String) {
    var x = p.txt(0, SEC_A, Style.dim_)
    x += p.txt(x, title, Style.bold_)
    x += p.txt(x, " ", Style.plain)
    if (x < p.w) p.rep(x, 0x2500, p.w - x, Style.dim_)
    p.nl()
}

fun bar(p: P, col: Int, pct: Double?, bw: Int) {
    if (pct == null) {
        p.rep(col, 0x00B7, bw, Style.dim_)
        return
    }
    val n = zround(pct.coerceIn(0.0, 100.0) / 100 * bw.toDouble()).toInt()
    p.rep(col, 0x2588, n, pctColor(pct))
    p.rep(col + n, 0x2591, bw - n, Style.dim_)
}

/** Zig's "{d:3.0}%" (width 3, right aligned). */
fun pct3(v: Double): String = zfmt(v, 0).padStart(3) + "%"

private val SQ = u8("■")

private class RSeg(val name: String, val v: Double, val st: Style)

fun ramStacked(p: P, d: Dir, mt: Double, right: String, rw: Int, linux: Boolean) {
    val app_ = d.get("mem.app") ?: 0.0
    val wired = d.get("mem.wired") ?: 0.0
    val compV = d.get("mem.comp") ?: d.get("zram.mem")
    val comp = compV ?: 0.0
    val free = d.get("mem.free") ?: 0.0
    val rest = maxOf(0.0, mt - app_ - wired - comp - free)
    val cache = minOf(d.get("mem.cache") ?: rest, rest)
    val all = listOf(
        RSeg(if (linux) "used" else "app", app_, Style.fgc(Color.yellow)),
        RSeg(if (linux) "kernel" else "wired", wired, Style.fgc(Color.red)),
        RSeg(if (linux) "zram" else "comp", comp, Style.fgc(Color.magenta)),
        RSeg("cache", cache, Style.fgc(Color.cyan)),
    )
    val segs = all.filterIndexed { i, _ -> !(i == 2 && compV == null) }
    val used = app_ + wired + comp
    val pct = 100 * used / mt
    val value = fit(pct3(pct), 16)
    val vw = maxOf(4, ulen(value))
    val need = 4 + 1 + 1 + vw + 1 + rw
    val bw = if (p.w > need + 4) p.w - need else 4
    p.txt(0, "RAM", Style.bold_)
    var x = 5
    var acc = 0.0
    var drawn = 0
    for (sg in segs) {
        acc += sg.v
        val upto = zround((acc / mt).coerceIn(0.0, 1.0) * bw.toDouble()).toInt()
        if (upto > drawn) {
            p.rep(x + drawn, 0x2588, upto - drawn, sg.st)
            drawn = upto
        }
    }
    if (bw > drawn) p.rep(x + drawn, 0x2591, bw - drawn, Style.dim_)
    x += bw + 1
    x += vw - ulen(value)
    x += p.txt(x, value, pctColor(pct))
    x += 1
    val rl = ulen(right)
    if (rw > rl) x += rw - rl
    p.txt(x, right, Style.plain)
    p.nl()
    var lx = 4
    var broke = false
    for (sg in segs) {
        val t = fit(sg.name + " " + human(sg.v * 1048576, ""), 32)
        if (t.isEmpty()) continue
        if (lx > 5) lx += 1
        if (lx + 1 + ulen(t) > p.w) { broke = true; break }
        lx += p.txt(lx, SQ, sg.st)
        lx += p.txt(lx, t, Style.dim_)
        lx += 1
    }
    if (!broke) {
        val t = fit("free " + human(free * 1048576, ""), 32)
        if (lx > 5) lx += 1
        if (lx + ulen(t) <= p.w) p.txt(lx, t, Style.dim_)
    }
    p.nl()
}

/** LABEL ████░░░ 42% right (bar fills the width left over). */
fun barLine(p: P, label: String, pct: Double?, right: String, rw: Int, valueIn: String?, lw: Int) {
    val value = valueIn ?: if (pct != null) fit(pct3(pct), 16) else " n/a"
    val vw = maxOf(4, ulen(value))
    val need = lw + 1 + 1 + vw + 1 + rw
    val bw = if (p.w > need + 4) p.w - need else 4
    p.txt(0, label, Style.bold_)
    var x = lw + 1
    bar(p, x, pct, bw)
    x += bw + 1
    x += vw - ulen(value)
    x += p.txt(x, value, pctColor(pct))
    x += 1
    val rl = ulen(right)
    if (rw > rl) x += rw - rl
    p.txt(x, right, Style.plain)
    p.nl()
}

/** Multi-row block graph of the last w values, h rows tall. */
fun graphBlocks(p: P, src: GSrc, h: Int, top: Double, tint: Style?) {
    val w = p.w
    var r = h
    while (r > 0) {
        r--
        if (!p.dry) {
            for (i in 0 until w) {
                val v = src.at(w, i)
                var lv = 0
                if (!v.isNaN()) {
                    val frac = if (top > 0) maxOf(0.0, v.toDouble()) / top else 0.0
                    lv = zround(minOf(1.0, frac) * (h * 8).toDouble()).toInt()
                    if (v > 0 && lv == 0) lv = 1
                }
                val cell = if (lv > r * 8) minOf(8, lv - r * 8) else 0
                if (cell > 0) {
                    val st = tint ?: (if (top == 100.0) pctColor(if (v.isNaN()) null else v.toDouble()) else Style.dim_)
                    p.put(i, Tui.blocks[cell], st)
                } else if (r == 0) {
                    p.put(i, 0x2581, Style.dim_)
                }
            }
        }
        p.nl()
    }
}

/** Narrow layouts: per-core percentages as compact numbers that wrap. */
fun coreNumbers(p: P, cores: DoubleArray, nc: Int, brk: Int?) {
    var x = 0
    for (i in 0 until nc) {
        val v = cores[i]
        val t = zround(v.coerceIn(0.0, 100.0)).toInt().toString()
        val sep = brk != null && brk == i && i > 0
        val need = (if (x > 0) 1 else 0) + (if (sep) 2 else 0) + t.length
        if (x > 0 && x + need > p.w) {
            p.nl()
            x = 0
        }
        if (x > 0) x += 1
        if (sep) {
            p.put(x, 0x2502, Style.dim_)
            x += 2
        }
        x += p.txt(x, t, pctColor(v))
    }
    p.nl()
}

fun coreStrip(p: P, cores: DoubleArray, n: Int, h: Int, groups: IntArray?) {
    if (n == 0) return
    val w = p.w
    val gap = if (2 * n - 1 <= w) 1 else 0
    val room = w - (if (groups != null) 1 else 0)
    val cw = maxOf(0, (room + gap) / n - gap).coerceIn(1, 5)
    val perLine = maxOf(1, (w + gap) / (cw + gap))
    var brk: Int? = null
    if (groups != null && gap == 1 && n * (cw + gap) + 1 <= w) brk = groups[0]
    var start = 0
    while (start < n) {
        val end = minOf(n, start + perLine)
        val clen = end - start
        var r = h
        while (r > 0) {
            r--
            var x = 0
            for (i in 0 until clen) {
                val v = cores[start + i]
                if (brk != null && start + i == brk) {
                    p.put(x, 0x2502, Style.dim_)
                    x += 1
                }
                var lv = zround(v.coerceIn(0.0, 100.0) / 100 * (h * 8).toDouble()).toInt()
                if (v >= 1 && lv == 0) lv = 1
                val cell = if (lv > r * 8) minOf(8, lv - r * 8) else 0
                if (cell > 0) p.rep(x, Tui.blocks[cell], cw, pctColor(v)) else if (r == 0) p.rep(x, 0x2581, cw, Style.dim_)
                x += cw
                if (gap == 1 && i < clen - 1) x += 1
            }
            p.nl()
        }
        if (cw >= 2) {
            var x = 0
            for (i in 0 until clen) {
                val v = cores[start + i]
                if (brk != null && start + i == brk) {
                    p.put(x, 0x2502, Style.dim_)
                    x += 1
                }
                val pct = zround(v.coerceIn(0.0, 100.0)).toInt()
                val txt = if (cw >= 4) "$pct%" else minOf(pct, if (cw >= 3) 100 else 99).toString()
                val pad = maxOf(0, cw - txt.length)
                p.txt(x + pad, txt, pctColor(v))
                x += cw
                if (gap == 1 && i < clen - 1) x += 1
            }
            p.nl()
        }
        start += perLine
    }
}

fun App.panels(p0: P, gh: Int, heights: IntArray): Int {
    var n = 0
    for (i in 0 until 2 + Tui.MAX_GPUS + 3) {
        val h = panel(i, p0, gh) ?: continue
        heights[n] = h
        n++
    }
    return n
}

/** Draw panel k (cpu, gpus, power, network, disk); null if absent. */
fun App.panel(k: Int, p0: P, gh: Int): Int? {
    val gd = gpus()
    val ng = gd.size
    val p = P(p0.scr, p0.x, p0.w, p0.y, p0.dry)
    if (k == 0) cpuPanel(p, gh)
    else if (k <= ng) gpuPanel(p, gh, gd[k - 1], k - 1)
    else if (k == ng + 1) powerPanel(p, gh)
    else if (k == ng + 2) netPanel(p, gh)
    else if (k == ng + 3) { if (!diskPanel(p)) return null }
    else return null
    return p.lines
}

fun rightWidth(w: Int): Int = (w / 3).coerceIn(6, 13)

private val DEG_C = u8("°C")
private val GE90 = u8("≥90%")
private val MID = u8("  ·  ")

fun App.cpuPanel(p: P, gh: Int) {
    val d = dir
    section(p, cpuModel())
    val rw = rightWidth(p.w)
    val temp = d.get("t.cpu")?.let { fit(zfmt(it, 0) + DEG_C, 16) } ?: ""
    val cpu = if (zoomed()) lastZ(z.cpu, z.n) else d.get("cpu")
    barLine(p, "CPU", cpu, temp, rw, null, 4)
    if (gh > 0) {
        if (zoomed()) graphBlocks(p, ZSrc(z.cpu, z.n), gh, 100.0, null) else graphBlocks(p, hCpu, gh, 100.0, null)
    }
    val cores = DoubleArray(256)
    var nc = 0
    while (nc < cores.size) {
        val name = "c.$nc"
        val v = d.get(name)
        if (v == null) {
            if (d.map[name] == null) break
            cores[nc] = 0.0
            nc++
            continue
        }
        cores[nc] = v
        nc++
    }
    if (nc > 0) {
        val ch = if (gh == 0) 1 else if (gh <= 4) 2 else 3
        var groups: IntArray? = null
        info.num("cores.e")?.let {
            val ne = clampUsize(it, nc.toLong()).toInt()
            groups = intArrayOf(ne, nc - ne)
        }
        if (narrow) coreNumbers(p, cores, nc, groups?.get(0)) else coreStrip(p, cores, nc, ch, groups)
        var top = 0
        var hot = 0
        for (i in 0 until nc) {
            val v = cores[i]
            if (v > cores[top]) top = i
            if (v >= 90) hot++
        }
        var detail = ""
        val e = d.get("cpu.e")
        val pp = d.get("cpu.p")
        if (e != null && pp != null) detail = fit("E ${zfmt(e, 0)}%  P ${zfmt(pp, 0)}%" + MID, 48)
        val line = if (hot > 0)
            fit("${detail}max c$top ${zfmt(cores[top], 0)}%" + MID + "$hot of $nc " + GE90, 160)
        else
            fit("${detail}max c$top ${zfmt(cores[top], 0)}%" + MID + "$nc cores", 160)
        p.txt(0, line, Style.dim_)
        p.nl()
    }
    val mt = d.get("mem.total")
    if (mt != null) {
        val mu = d.get("mem.used") ?: 0.0
        val right = fit(human(mu * 1048576, "") + "/" + human(mt * 1048576, ""), 40)
        if (d.get("mem.app") != null && mt > 0) {
            ramStacked(p, d, mt, right, rw, (info.get("os") ?: "") == "linux")
        } else barLine(p, "RAM", if (mt > 0) 100 * mu / mt else null, right, rw, null, 4)
        if (gh > 0) {
            val rh = maxOf(1, gh / 2)
            if (zoomed()) graphBlocks(p, ZSrc(z.ram, z.n), rh, 100.0, null) else graphBlocks(p, hRam, rh, 100.0, null)
        }
    }
    val st = d.get("swap.total")
    if (st != null && st > 0) {
        val su = d.get("swap.used") ?: 0.0
        val right = fit(human(su * 1048576, "") + "/" + human(st * 1048576, ""), 40)
        barLine(p, "SWAP", 100 * su / st, right, rw, null, 4)
    }
    val pm = d.get("psi.mem")
    if (pm != null && pm >= 1) {
        p.txt(0, fit("memory pressure ${zfmt(pm, 0)}% stalled  io ${zfmt(d.get("psi.io") ?: 0.0, 0)}%", 96), Style.fgc(Color.yellow))
        p.nl()
    }
}

private val GPU_MEMS = mapOf(
    GpuKind.nvidia to listOf(arrayOf("VRAM", "mem", "memt")),
    GpuKind.amd to listOf(arrayOf("VRAM", "vram", "vramt"), arrayOf("SHRD", "gtt", "gttt")),
    GpuKind.apple to listOf(arrayOf("GMEM", "mem", "memt")),
)

fun App.gpuPanel(p: P, gh: Int, g: GpuDesc, gi: Int) {
    val d = dir
    val pre = g.prefix
    section(p, if (privacy >= 2) "GPU" else g.name)
    val rw = rightWidth(p.w)
    val tkey = if (g.kind == GpuKind.amd) "t.agpu" else "$pre.t"
    val temp = d.get(tkey)?.let { fit(zfmt(it, 0) + DEG_C, 16) } ?: ""
    val util = if (zoomed()) lastZ(z.gpu[gi], z.n) else d.get("$pre.u")
    barLine(p, "GPU", util, temp, rw, null, 4)
    if (gh > 0) {
        if (zoomed()) graphBlocks(p, ZSrc(z.gpu[gi], z.n), gh, 100.0, null) else graphBlocks(p, hGpu[gi], gh, 100.0, null)
    }
    for (m in GPU_MEMS[g.kind]!!) {
        val used = d.get("$pre.${m[1]}") ?: continue
        val total = d.get("$pre.${m[2]}") ?: continue
        if (total <= 0) continue
        val right = fit(human(used * 1048576, "") + "/" + human(total * 1048576, ""), 40)
        barLine(p, m[0], 100 * used / total, right, rw, null, 4)
    }
    if (g.kind == GpuKind.nvidia) {
        val sm = d.get("$pre.sm")
        val thr = d.get("$pre.thr")
        if (sm != null) {
            val t = if (thr != null) clampUsize(thr, 0xffffffffL) else 0L
            val why = if (t and 0x20 != 0L || t and 0x40 != 0L) "  thermal throttle" else if (t and 0x4 != 0L) "  power cap" else ""
            p.txt(0, fit("${zfmt(sm, 0)} MHz$why", 96), if (why.isNotEmpty()) Style.fgc(Color.yellow) else Style.dim_)
            p.nl()
        }
    }
}

private val BOLT = u8("↯ ")
private val DOT = u8(" · ")
private val APPROX = u8("≈")

fun App.powerPanel(p: P, gh: Int) {
    val pw = power(dir)
    section(p, "Power")
    var x = p.txt(0, BOLT, Style.fgc(Color.yellow))
    val t0 = pw.total
    if (t0 != null) {
        x += p.txt(x, wattsStr(t0), Style.bold_)
        x += p.txt(x, fit(u8(" total · ") + pw.label, 96), Style.dim_)
    } else x += p.txt(x, "total n/a", Style.dim_)
    var extra = ""
    val b = dir.get("batt")
    if (b != null) {
        val ac = dir.get("ac") ?: 0.0
        extra = fit("batt ${zfmt(b, 0)}%" + (if (ac > 0) " AC" else ""), 96)
    }
    if (extra.isNotEmpty() && x + 2 + ulen(extra) <= p.w) p.txt(p.w - ulen(extra), extra, Style.dim_)
    p.nl()
    if (gh > 0) {
        if (zoomed()) {
            val zz = ZSrc(z.watts, z.n)
            graphBlocks(p, zz, maxOf(1, gh / 2), maxOf(zz.max(p.w).toDouble(), 1.0), Style.fgc(Color.yellow))
        } else if (hWatts.max(p.w) > 0) {
            var limits = 0.0
            for (pt in pw.parts) limits += pt.limit ?: 0.0
            graphBlocks(p, hWatts, maxOf(1, gh / 2), maxOf(maxOf(hWatts.max(p.w).toDouble(), limits), 1.0), Style.fgc(Color.yellow))
        }
    }
    var ref = pw.total ?: 1.0
    var lw = 4
    for (pt in pw.parts) {
        ref = maxOf(ref, pt.w ?: 0.0)
        lw = maxOf(lw, pt.label.length)
    }
    val rw = rightWidth(p.w)
    for (pt in pw.parts) {
        val w = pt.w
        if (w == null) {
            barLine(p, pt.label, null, "", rw, "n/a", lw)
            continue
        }
        val right = if (pt.limit != null) fit("of ${zfmt(pt.limit, 0)}W", 32) else if (pw.total != null) fit("${zfmt(100 * w / ref, 0)}% of total", 32) else ""
        barLine(p, pt.label, 100 * w / (pt.limit ?: ref), right, rw, wattsStr(w), lw)
    }
    val price = info.num("price_per_kwh")
    if (price != null) {
        val cur = info.get("currency") ?: "$"
        if (zoomed()) {
            val line = fit("${Tui.modeName[mode.ordinal]} window: ${zfmt(z.kwh, 2)} kWh = $cur${zfmt(z.kwh * price, 2)} ($cur${zfmt(price, 2)}/kWh)", 128)
            p.txt(0, line, Style.dim_)
            p.nl()
        } else if (t0 != null) {
            val wallKnown = pw.label == "whole Mac"
            val base = info.num("baseline_watts") ?: 30.0
            val eff = info.num("psu_efficiency") ?: 0.9
            val pl = dir.get("p.wall")
            val wall = pl ?: if (wallKnown) t0 else (t0 + base) / eff
            val line = fit("$cur${zfmt(wall / 1000 * price, 3)}/h" + DOT + "$cur${zfmt(wall * 24 / 1000 * price, 2)}/day at " +
                (if (pl != null || wallKnown) "" else APPROX) + "${zfmt(wall, 0)}W" +
                (if (pl != null) " wall" else if (wallKnown) "" else " wall est."), 128)
            p.txt(0, line, Style.dim_)
            p.nl()
        }
    }
    if (pw.note.isNotEmpty()) {
        p.txt(0, pw.note, Style.dim_)
        p.nl()
    }
}

private val DN = u8("▼")
private val UP = u8("▲")

fun App.diskPanel(p: P): Boolean {
    val d = dir
    var any = false
    for (name in d.names) if (name.startsWith("d.") || name.startsWith("fs.")) { any = true; break }
    if (!any) return false
    section(p, "Disk")
    val rw = rightWidth(p.w)
    var lw = 4
    for (name in d.names) if (name.startsWith("d.") && name.endsWith(".u")) lw = maxOf(lw, minOf(maxOf(0, ulen(name) - 4), 10))
    var diskI = 0
    for (name in d.names) {
        if (!name.startsWith("d.") || !name.endsWith(".u") || name.length < 4) continue
        val dn = name.substring(2, name.length - 2)
        val kr = fit("d.$dn.r", 64)
        if (kr.isEmpty()) continue
        val r = d.get(kr) ?: 0.0
        val w = d.get("d.$dn.w") ?: 0.0
        val u = d.get(name)
        val right = fit(DN + human(r * 1024, "") + " " + UP + human(w * 1024, ""), 48)
        diskI++
        val shown = Tui.masked(16, 2, "disk", diskI, dn)
        barLine(p, Tui.ucut(shown, lw), u, right, maxOf(rw, ulen(right)), null, lw)
    }
    var volI = 0
    for (name in d.names) {
        if (!name.startsWith("fs.") || !name.endsWith(".size") || name.length < 8) continue
        val lbl = name.substring(3, name.length - 5)
        val size = d.get(name) ?: continue
        val ku = fit("fs.$lbl.used", 64)
        if (ku.isEmpty()) continue
        val used = d.get(ku) ?: continue
        val right = fit(human(used * 1048576, "") + "/" + human(size * 1048576, ""), 40)
        volI++
        val vl = Tui.masked(16, 2, "vol", volI, lbl)
        barLine(p, Tui.ucut(vl, lw), if (size > 0) 100 * used / size else null, right, maxOf(rw, ulen(right)), null, lw)
    }
    return true
}

private val NET_DN = u8("▼ ")
private val NET_UP = u8("▲ ")
private val ARROW = u8(" → ")

fun App.netPanel(p: P, gh: Int) {
    section(p, "Network")
    val d = derive(dir)
    val half = p.w / 2
    var x = p.txt(0, NET_DN, Style.fgc(Color.cyan))
    p.txt(x, human(d.rx ?: 0.0, "/s", 24), Style.bold_)
    x = half
    x += p.txt(x, NET_UP, Style.fgc(Color.magenta))
    p.txt(x, human(d.tx ?: 0.0, "/s", 24), Style.bold_)
    p.nl()
    val nh = if (gh > 0) maxOf(1, gh / 2) else 1
    var top: Double
    if (zoomed()) {
        val zr = ZSrc(z.rx, z.n)
        val zt = ZSrc(z.tx, z.n)
        top = maxOf(1.0, maxOf(zr.max(p.w), zt.max(p.w)).toDouble())
        graphBlocks(p, zr, nh, top, Style.fgc(Color.cyan))
        graphBlocks(p, zt, nh, top, Style.fgc(Color.magenta))
    } else {
        top = maxOf(1.0, maxOf(hRx.max(p.w), hTx.max(p.w)).toDouble())
        graphBlocks(p, hRx, nh, top, Style.fgc(Color.cyan))
        graphBlocks(p, hTx, nh, top, Style.fgc(Color.magenta))
    }
    var line = fit("peak " + human(top, "/s", 24), 96)
    var tsRx: Double? = null
    var tsTx: Double? = null
    for (name in dir.names) {
        if (!name.startsWith("n.") || name.length < 6) continue
        if (ifaceKind(name.substring(2, name.length - 3)) != "tailscale") continue
        if (name.endsWith(".rx")) tsRx = (tsRx ?: 0.0) + (dir.get(name) ?: 0.0) * 1024
        if (name.endsWith(".tx")) tsTx = (tsTx ?: 0.0) + (dir.get(name) ?: 0.0) * 1024
    }
    if (tsRx != null || tsTx != null) {
        line = fit(line + MID + Tui.vpnLabel() + " " + DN + human(tsRx ?: 0.0, "/s", 24) + " " + UP + human(tsTx ?: 0.0, "/s", 24), 128, line)
    }
    if (zoomed()) {
        line = fit(line + MID + fmtLocal(z.start).substring(5) + ARROW + fmtLocal(z.end).substring(5) + " (" + z.tier + ")", 160, line)
    }
    p.txt(0, line, Style.dim_)
    p.nl()
}
