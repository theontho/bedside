package vitals

import vitals.Graph.Grad
import vitals.Tui.GpuKind
import vitals.Tui.Hist
import vitals.Tui.Power
import vitals.Tui.human
import vitals.Tui.privacy
import vitals.Tui.ucut
import vitals.Tui.ulen
import vitals.Tui.wattsStr

// btop.zig: the btop-style view (`b` toggles it, `--style btop`): rounded
// boxes with titles in the border, a large braille CPU graph beside per-core
// rows, memory parts with their own graphs, disks with I/O sparklines and
// used bars, and a mirrored network graph.
//
// Layout depends on the terminal size only (never on content), so boxes do
// not move between frames. Zig's fixed buffers (bufPrint catch "") are
// replicated with fit(s, cap), so overlong values vanish as they do there.

object Btop {
    class Rect(val x: Int = 0, val y: Int = 0, val w: Int = 0, val h: Int = 0) {
        fun inner(): Rect = if (w < 2 || h < 2) Rect(x, y) else Rect(x + 1, y + 1, w - 2, h - 2)
    }

    /** wide/medium: cpu on top, boxes below. narrow: stacked (also the thin sidebar, down to 16 columns). strip: short and wide, the boxes side by side in one row. ticker: under 6 rows, unboxed lines. */
    enum class Kind { wide, medium, narrow, strip, ticker }

    class Plan(
        val kind: Kind,
        var cpu: Rect = Rect(),
        var mem: Rect = Rect(),
        var disks: Rect = Rect(),
        var net: Rect = Rect(),
        /** h = 0 when absent */
        var gpu: Rect = Rect(),
        var power: Rect = Rect(),
        var procs: Rect = Rect(),
        var sensors: Rect = Rect(),
        val footerY: Int,
    )

    /** Which boxes exist. `flip` is the `o` key. */
    data class Opts(val hasGpu: Boolean = false, val hasPower: Boolean = false, val procs: Boolean = false, val sensors: Boolean = false, val flip: Boolean = false)

    private val NO_OPTS = Opts()

    /** Smallest terminal the btop view draws on; smaller ones use classic. */
    fun fits(w: Int, h: Int): Boolean = w >= 16 && h >= 2

    fun plan(w: Int, h: Int, hasGpu: Boolean, hasPower: Boolean): Plan = planWith(w, h, Opts(hasGpu = hasGpu, hasPower = hasPower))

    /** The kind of layout a size gets (the `o` key's meaning depends on it). */
    fun kindOf(w: Int, h: Int): Kind {
        if (h < 6) return Kind.ticker
        if (h < 24 && w >= 48) return Kind.strip
        if (w >= 150) return Kind.wide
        if (w >= 100) return Kind.medium
        if (h < 12) return Kind.strip
        return Kind.narrow
    }

    private val N_ORDER = intArrayOf(0, 1, 3, 4, 5, 2, 6, 7)
    private val N_MINS = intArrayOf(8, 4, 4, 5, 5, 5, 6, 5)
    private val N_WEIGHTS = intArrayOf(30, 14, 12, 14, 15, 15, 24, 14)

    fun planWith(w: Int, h: Int, o: Opts): Plan {
        val hasGpu = o.hasGpu
        val hasPower = o.hasPower
        val panels = (o.procs || o.sensors) && !hasGpu
        if (h < 6) return Plan(Kind.ticker, footerY = h)
        // short panes give the footer row to the boxes
        val avail = if (h >= 12) h - 1 else h
        if (h < 24 && w >= 48) return stripPlan(w, avail, hasPower, if (panels && !o.flip) o else NO_OPTS)
        if (w >= 150 && panels && !o.flip) return widePanels(w, avail, o)
        val bottom = hasGpu || hasPower
        if (w >= 100) {
            val wide = w >= 150
            val ch = if (bottom) maxOf(10, avail * (if (wide) 34 else 32) / 100) else (avail * 45 / 100).coerceIn(10, avail - 10)
            val rest = avail - ch
            val mh = if (bottom) rest * 52 / 100 else rest
            val bh = rest - mh
            val p = Plan(if (wide) Kind.wide else Kind.medium, cpu = Rect(w = w, h = ch), footerY = avail)
            if (wide) {
                val mw = w * 27 / 100
                val dw = w * 30 / 100
                p.mem = Rect(y = ch, w = mw, h = mh)
                p.disks = Rect(x = mw, y = ch, w = dw, h = mh)
                p.net = Rect(x = mw + dw, y = ch, w = w - mw - dw, h = mh)
            } else {
                val lw = w * 45 / 100
                val dh = mh / 2
                p.mem = Rect(y = ch, w = lw, h = mh - dh)
                p.disks = Rect(y = ch + mh - dh, w = lw, h = dh)
                p.net = Rect(x = lw, y = ch, w = w - lw, h = mh)
            }
            val by = ch + mh
            if (hasGpu && hasPower) {
                val gw = w * 55 / 100
                p.gpu = Rect(y = by, w = gw, h = bh)
                p.power = Rect(x = gw, y = by, w = w - gw, h = bh)
            } else if (hasGpu) {
                p.gpu = Rect(y = by, w = w, h = bh)
            } else if (hasPower) {
                p.power = Rect(y = by, w = w, h = bh)
            }
            // medium with `o`: processes in the net area, sensors in the disks one
            if (!wide && panels && o.flip) {
                if (o.procs) {
                    p.procs = p.net
                    p.net = Rect()
                    if (o.sensors) {
                        p.sensors = p.disks
                        p.disks = Rect()
                    }
                } else {
                    p.sensors = p.net
                    p.net = Rect()
                }
            }
            return p
        }
        if (h < 12) return stripPlan(w, avail, hasPower, if (panels && !o.flip) o else NO_OPTS)
        // narrow: stacked; boxes join in priority order while their minimum
        // heights fit, then the rest is shared by weight
        val onP = panels && !o.flip
        val present = booleanArrayOf(true, true, true, true, hasGpu, hasPower, onP && o.procs, onP && o.sensors)
        val on = BooleanArray(8)
        var used = 0
        for (i in N_ORDER) {
            if (!present[i] || used + N_MINS[i] > avail) continue
            on[i] = true
            used += N_MINS[i]
        }
        var wsum = 0
        for (i in 0 until 8) if (on[i]) wsum += N_WEIGHTS[i]
        val hs = IntArray(8)
        var left = avail - used
        for (i in 0 until 8) if (on[i]) {
            hs[i] = N_MINS[i] + (avail - used) * N_WEIGHTS[i] / wsum
            left -= hs[i] - N_MINS[i]
        }
        hs[0] += left // rounding goes to the CPU box
        val rects = arrayOfNulls<Rect>(8)
        var y = 0
        for (i in 0 until 8) {
            rects[i] = Rect(y = y, w = if (on[i]) w else 0, h = hs[i])
            y += hs[i]
        }
        return Plan(Kind.narrow, rects[0]!!, rects[1]!!, rects[2]!!, rects[3]!!, rects[4]!!, rects[5]!!, rects[6]!!, rects[7]!!, avail)
    }

    /** Wide with the process and sensors boxes: cpu on top; on the left a row of mem | disks | net and a row of power | sensors; processes take the right 36% at full height. */
    private fun widePanels(w: Int, avail: Int, o: Opts): Plan {
        val ch = maxOf(10, avail * 34 / 100)
        val rest = avail - ch
        val pw = if (o.procs) w * 36 / 100 else 0
        val lw = w - pw
        val row2 = o.hasPower || o.sensors
        val mh = if (row2) rest * 48 / 100 else rest
        val bh = rest - mh
        val p = Plan(Kind.wide, cpu = Rect(w = w, h = ch), footerY = avail)
        val mw = lw * 32 / 100
        val dw = lw * 32 / 100
        p.mem = Rect(y = ch, w = mw, h = mh)
        p.disks = Rect(x = mw, y = ch, w = dw, h = mh)
        p.net = Rect(x = mw + dw, y = ch, w = lw - mw - dw, h = mh)
        val by = ch + mh
        if (o.hasPower && o.sensors) {
            val ww = lw * 38 / 100
            p.power = Rect(y = by, w = ww, h = bh)
            p.sensors = Rect(x = ww, y = by, w = lw - ww, h = bh)
        } else if (o.hasPower) {
            p.power = Rect(y = by, w = lw, h = bh)
        } else if (o.sensors) {
            p.sensors = Rect(y = by, w = lw, h = bh)
        }
        if (o.procs) p.procs = Rect(x = lw, y = ch, w = pw, h = rest)
        return p
    }

    private val S_MINS = intArrayOf(30, 22, 22, 22, 24, 44, 28) // cpu mem disks net power procs sensors
    private val S_WEIGHTS = intArrayOf(60, 16, 12, 14, 14, 40, 18)
    private val S_ORDER = intArrayOf(0, 1, 3, 4, 2, 5, 6)

    /** One row of boxes, full height: cpu, mem, disks, net, power from the left. */
    private fun stripPlan(w: Int, avail: Int, hasPower: Boolean, o: Opts): Plan {
        val present = booleanArrayOf(true, true, true, true, hasPower, o.procs, o.sensors)
        val on = BooleanArray(7)
        var used = 0
        for (i in S_ORDER) {
            if (!present[i] || (i != 0 && used + S_MINS[i] > w)) continue
            on[i] = true
            used += minOf(S_MINS[i], w)
        }
        var wsum = 0
        for (i in 0 until 7) if (on[i]) wsum += S_WEIGHTS[i]
        val spare = maxOf(0, w - used)
        val ws = IntArray(7)
        var left = spare
        for (i in 0 until 7) if (on[i]) {
            val extra = spare * S_WEIGHTS[i] / wsum
            ws[i] = minOf(S_MINS[i], w) + extra
            left -= extra
        }
        ws[0] += left
        val rects = arrayOfNulls<Rect>(7)
        var x = 0
        for (i in 0 until 7) {
            rects[i] = Rect(x = x, w = ws[i], h = if (on[i]) avail else 0)
            x += ws[i]
        }
        return Plan(Kind.strip, cpu = rects[0]!!, mem = rects[1]!!, disks = rects[2]!!, net = rects[3]!!, power = rects[4]!!, procs = rects[5]!!, sensors = rects[6]!!, footerY = avail)
    }

    // ------------------------------------------------------------ strings

    private val S_DN = u8("▼")
    private val S_UP = u8("▲")
    private val S_DEG = u8("°C")
    private val S_BOLT = u8("↯")
    private val S_SQ = u8("■")
    private val S_DOT = u8(" · ")
    private val S_LOADING = u8("loading…")
    private val S_TOTAL_GPU = u8("total ▲▼ gpu-totals")
    private val S_GE90 = u8(" ≥90%")
    private val S_ARROW = u8(" → ")
    private val S_APPROX = u8("≈")
    private val S_BOLT_SP = u8("↯ ")
    private val S_DN_SP = u8("▼ ")
    private val S_UP_SP = u8("▲ ")

    /** Under 6 rows: no boxes, one line each for CPU, GPUs, RAM and net/power, as many as fit. */
    private fun drawTicker(app: App) {
        val s = app.scr
        val g = Reg(s, Rect(w = s.w, h = s.h))
        var y: Int
        val dv = app.derive(app.dir)
        // line 0: host (cache age) and the totals the other lines may not reach
        run {
            val cl = app.cachedLabel()
            var x = g.text(0, 0, app.hostName(), titleSt())
            if (cl.isNotEmpty()) x += g.text(x, 0, cl, gtext())
            val pw = app.power(app.dir)
            val t = pw.total
            val right = fit(
                (if (t != null) fit(S_BOLT + wattsStr(t) + " ", 48) else "") + S_DN + (dv.rx?.let { mbps(it, 24) } ?: "-") +
                    " " + S_UP + (dv.tx?.let { mbps(it, 24) } ?: "-"), 64,
            )
            if (x + 2 + ulen(right) <= s.w) g.textR(s.w, 0, right, plain)
            y = 1
        }
        if (y < s.h) {
            cpuLine(app, g.sub(0, y, s.w, 1))
            y += 1
        }
        val gr = gpuRows(app)
        val ram = dv.ram
        if (y < s.h && ram != null) {
            val tot = app.dir.get("mem.total") ?: 0.0
            val right = fit(mib(tot * ram / 100) + "/" + mib(tot), 40)
            meterLine(g.sub(0, y, s.w, 1), "RAM", ram, NONE, 100.0, right)
            y += 1
        }
        for (r in gr) {
            if (y >= s.h) break
            gpuLine(app, g.sub(0, y, s.w, 1), r)
            y += 1
        }
        if (y < s.h && app.statusLen > 0) g.text(0, y, app.statusMsg, warnSt())
        paintTheme(s)
    }

    // ------------------------------------------------------------ colours

    /** The theme in use (Btheme.load reads the user's btop.conf and theme). */
    fun T(): Btheme.Theme = Btheme.cur
    fun st(k: Ink): Style = Style.of(fg = k)
    /** Default fg/bg are painted with main_fg/main_bg after the frame is drawn, so `plain` is the theme's main text colour. */
    val plain = Style.plain
    val bold = Style.bold_
    fun titleSt(): Style = Style.of(fg = T().title, bold = true)
    fun hiSt(): Style = Style.of(fg = T().hiFg, bold = true)
    fun gtext(): Style = st(T().graphText)
    fun divSt(): Style = st(T().divLine)
    fun inactive(): Style = st(T().inactiveFg)
    fun warnSt(): Style = st(T().available.e)
    /** Number coloured by value on the cpu gradient. */
    fun pctStyle(p: Double?): Style {
        val v = p ?: return inactive()
        return st(T().cpu.at(v / 100))
    }
    fun tempStyle(t: Double): Style = st(T().temp.at(t / 100))
    private fun gpuBoxInk(): Ink = T().procBox
    private fun pwrBoxInk(): Ink {
        val a = T().memBox
        val b = T().procBox
        return Ink.rgb((a.r8() + b.r8()) / 2, (a.g8() + b.g8()) / 2, (a.b8() + b.b8()) / 2)
    }

    private const val INK_MASK = 0x3ffffffL

    /** Fill default colours with the theme's: main_fg for text, main_bg for the background when theme_background is on. */
    fun paintTheme(s: Screen) {
        val fg = T().mainFg.bits.toLong() and INK_MASK
        val bgk = (T().mainBg.bits.toLong() and INK_MASK) shl 26
        val paintBg = Btheme.opts.background
        val a = s.st
        val n = s.w * s.h
        for (i in 0 until n) {
            var b = a[i]
            if ((b ushr 24) and 3L == 0L) b = (b and INK_MASK.inv()) or fg
            if (paintBg && (b ushr 50) and 3L == 0L) b = (b and (INK_MASK shl 26).inv()) or bgk
            a[i] = b
        }
    }

    // ------------------------------------------------------------ region writer

    /** Writes clipped to a rectangle; a write that starts outside it counts in Screen.clipped (layout tests require none). */
    class Reg(val s: Screen, val r: Rect) {
        fun put(x: Int, y: Int, ch: Int, sty: Style) {
            if (x < 0 || y < 0 || x >= r.w || y >= r.h) {
                s.clipped++
                return
            }
            s.put(r.x + x, r.y + y, ch, sty)
        }

        /** Text at (x, y), cut at the region's right edge; returns cells used. */
        fun text(x: Int, y: Int, str: String, sty: Style): Int {
            if (str.isEmpty()) return 0
            if (x < 0 || y < 0 || x >= r.w || y >= r.h) {
                s.clipped++
                return 0
            }
            return s.text(r.x + x, r.y + y, str, sty, r.w - x)
        }

        /** Right-aligned text ending at column `end` (exclusive). */
        fun textR(end: Int, y: Int, str: String, sty: Style) {
            val n = ulen(str)
            if (n > end) return
            text(end - n, y, str, sty)
        }

        fun sub(x: Int, y: Int, w: Int, h: Int): Reg {
            val cx = minOf(x, r.w)
            val cy = minOf(y, r.h)
            return Reg(s, Rect(r.x + cx, r.y + cy, minOf(w, r.w - cx), minOf(h, r.h - cy)))
        }

        fun graphAt(x: Int, y: Int, w: Int, h: Int, src: GSrc, o: Graph.Opts) {
            if (w <= 0 || h <= 0) return
            if (x + w > r.w || y + h > r.h) {
                s.clipped++
                return
            }
            Graph.draw(s, r.x + x, r.y + y, w, h, src, o)
        }

        fun meterAt(x: Int, y: Int, w: Int, pct: Double?) = meterG(x, y, w, pct, T().cpu)

        fun meterG(x: Int, y: Int, w: Int, pct: Double?, grad: Grad) {
            if (w <= 0) return
            if (x + w > r.w || y >= r.h) {
                s.clipped++
                return
            }
            Graph.meter(s, r.x + x, r.y + y, w, pct, Graph.MeterOpts(grad = grad, empty = T().meterBg))
        }
    }

    /** Skinny terminals (under 40 columns): boxes keep only their top rule with its tags; no sides or bottom. */
    var bare = false
    const val BARE_BELOW = 40

    fun frame(s: Screen, r: Rect, col: Ink) {
        val g = Reg(s, r)
        if (r.w < 2 || r.h < 2) return
        if (bare) {
            for (x in 0 until r.w) g.put(x, 0, 0x2500, st(col))
            return
        }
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

    /** btop's box: frame plus "─┐cpu┌─"; returns the inner region. */
    fun box(s: Screen, r: Rect, col: Ink, num: String, title: String): Reg {
        val g = Reg(s, r)
        if (r.w < 4 || r.h < 2) return g.sub(0, 0, 0, 0)
        frame(s, r, col)
        tag(s, r, 2, 0, col, arrayOf(Seg(num, hiSt()), Seg(title, titleSt())), false)
        if (bare) return g.sub(0, 1, r.w, r.h - 1)
        return g.sub(1, 1, r.w - 2, r.h - 2)
    }

    /** A piece of a border tag: text and its style. */
    class Seg(val t: String, val st: Style)

    fun tagWidth(segs: Array<Seg>): Int {
        var n = 2
        for (sg in segs) n += ulen(sg.t)
        return n
    }

    /** "┐text┌" set into the top border (or "┘text└" into the bottom one) of r at column x; skipped when it does not fit. Returns its width (0 if not). */
    fun tag(s: Screen, r: Rect, x: Int, y: Int, col: Ink, segs: Array<Seg>, bottom: Boolean): Int {
        val w = tagWidth(segs)
        if (x < 1 || x + w + 1 > r.w || w == 2) return 0
        val g = Reg(s, r)
        g.put(x, y, if (bottom) 0x2518 else 0x2510, st(col))
        var cx = x + 1
        for (sg in segs) cx += g.text(cx, y, sg.t, sg.st)
        g.put(cx, y, if (bottom) 0x2514 else 0x250C, st(col))
        return w
    }

    /** A tag right-aligned to end before column `end`. */
    fun tagR(s: Screen, r: Rect, end: Int, y: Int, col: Ink, segs: Array<Seg>, bottom: Boolean): Int {
        val w = tagWidth(segs)
        if (end < w + 1) return 0
        return tag(s, r, end - w, y, col, segs, bottom)
    }

    private fun tag1(s: Screen, r: Rect, x: Int, y: Int, col: Ink, t: String, sty: Style, bottom: Boolean): Int =
        tag(s, r, x, y, col, arrayOf(Seg(t, sty)), bottom)

    private fun tagR1(s: Screen, r: Rect, end: Int, y: Int, col: Ink, t: String, sty: Style, bottom: Boolean): Int =
        tagR(s, r, end, y, col, arrayOf(Seg(t, sty)), bottom)

    /** Text set into a border row of `r` at column x (skipped if it won't fit). */
    fun borderText(s: Screen, r: Rect, x: Int, y: Int, str: String, sty: Style) {
        val n = ulen(str)
        if (x < 1 || x + n + 1 > r.w) return
        Reg(s, r).text(x, y, str, sty)
    }

    // ------------------------------------------------------------ sources

    /** A graph source: the live ring, or zoom buckets resampled to the graph width so every graph spans the whole zoom window. NaN = missing. */
    class Src(val hist: Hist?, val zoom: FloatArray?, val zn: Int) : GSrc {
        val none: Boolean get() = hist == null && zoom == null

        override fun at(n: Int, i: Int): Float {
            if (hist != null) return hist.at(n, i)
            val z = zoom ?: return Float.NaN
            if (zn == 0 || n == 0) return Float.NaN
            val lo = (i.toLong() * zn / n).toInt()
            val hi = maxOf(lo + 1, ((i + 1).toLong() * zn / n).toInt())
            var m = Float.NaN
            for (k in lo until minOf(hi, zn)) {
                val x = z[k]
                if (!x.isNaN()) m = if (m.isNaN()) x else maxOf(x, m)
            }
            return m
        }

        fun max(n: Int): Double {
            var m = 0.0
            for (i in 0 until n) {
                val x = at(n, i)
                if (!x.isNaN()) m = maxOf(m, x.toDouble())
            }
            return m
        }

        companion object {
            fun zoomOf(z: FloatArray) = Src(null, z, z.size)
        }
    }

    val NONE = Src(null, null, 0)

    /** Max over several sources (a filesystem on several disks). */
    class MaxSrc : GSrc {
        val srcs = arrayOfNulls<Src>(8)
        var n = 0
        override fun at(n: Int, i: Int): Float {
            var out = Float.NaN
            for (k in 0 until this.n) {
                val x = srcs[k]!!.at(n, i)
                if (!x.isNaN()) out = if (out.isNaN()) x else maxOf(x, out)
            }
            return out
        }
    }

    private fun pick(app: App, h: Hist, z: FloatArray): Src = if (app.zoomed()) Src(null, z, app.z.n) else Src(h, null, 0)

    private fun track(app: App, name: String): Src {
        val i = app.tracks.find(name) ?: return NONE
        if (app.zoomed()) return Src.zoomOf(app.tracks.z[i])
        return Src(app.tracks.hist[i], null, 0)
    }

    // ------------------------------------------------------------ formatting

    private val RATE_UNITS = arrayOf("B/s", "KiB/s", "MiB/s", "GiB/s")

    /** Byte rate with binary units: "1.21 MiB/s". */
    fun rateStr(bps: Double, cap: Int = 24): String {
        var v = bps
        var i = 0
        while (v >= 1024 && i < RATE_UNITS.size - 1) {
            v /= 1024
            i++
        }
        if (i == 0) return fit(zfmt(v, 0) + " " + RATE_UNITS[0], cap)
        if (v < 10) return fit(zfmt(v, 2) + " " + RATE_UNITS[i], cap)
        if (v < 100) return fit(zfmt(v, 1) + " " + RATE_UNITS[i], cap)
        return fit(zfmt(v, 0) + " " + RATE_UNITS[i], cap)
    }

    /** Graph scale for a byte rate: 1, 2 or 5 × 10^k of the unit it is shown in. */
    fun niceRate(max: Double): Double {
        var unit = 1024.0
        while (max >= unit * 512 && unit < (1L shl 40).toDouble()) unit *= 1024
        return Graph.niceTop(maxOf(max, 1024.0) / unit) * unit
    }

    fun mbps(bps: Double, cap: Int = 24): String {
        val m = bps * 8 / 1e6
        if (m < 10) return fit(zfmt(m, 2) + " Mbps", cap)
        if (m < 1000) return fit(zfmt(m, 1) + " Mbps", cap)
        return fit(zfmt(m / 1000, 2) + " Gbps", cap)
    }

    fun mib(v: Double, cap: Int = 16): String = human(v * 1048576, "", cap)

    private fun p2(v: Long): String = if (v < 10) "0$v" else v.toString()

    fun uptimeStr(secs: Long, cap: Int = 32): String {
        if (secs < 0) return ""
        val d = floorDiv(secs, 86400L)
        val h = floorDiv(floorMod(secs, 86400L), 3600L)
        val m = floorDiv(floorMod(secs, 3600L), 60L)
        if (d > 0) return fit("up ${d}d ${p2(h)}:${p2(m)}", cap)
        return fit("up ${p2(h)}:${p2(m)}", cap)
    }

    private fun pct0(v: Double, cap: Int = 8): String = fit(zfmt(v, 0) + "%", cap)
    private fun deg0(v: Double, cap: Int = 16): String = fit(zfmt(v, 0) + S_DEG, cap)

    // ------------------------------------------------------------ frame

    fun draw(app: App) {
        val s = app.scr
        // a page taller than the window only where drawPaged says so
        app.vmax = 0
        app.vpage = 0
        val lm = app.loadingMsg()
        if (lm != null) return drawLoading(app, lm)
        val pw = app.power(app.dir)
        // presence from the series directory, not from this sample's values
        var hasPower = false
        for (name in app.dir.names) {
            if (name.startsWith("p.") || (name.length > 3 && name[1] in '0'..'9' && name.endsWith(".pw"))) hasPower = true
        }
        val o = app.boxOpts(hasPower)
        val p = planWith(s.w, s.h, o)
        app.pv.wantProcs = false
        app.pv.wantSensors = false
        bare = s.w < BARE_BELOW && p.kind == Kind.narrow
        if (p.kind == Kind.ticker) return drawTicker(app)
        if (p.kind == Kind.narrow) {
            val tp = tallPlan(s.w, p.footerY, o)
            if (tp != null && drawPaged(app, tp, p.footerY, pw)) return
        }
        app.vscroll = 0
        drawBoxes(app, p, pw)
        app.footer(p.footerY, s.w)
        paintTheme(s)
    }

    private fun drawBoxes(app: App, p: Plan, pw: Power) {
        cpuBox(app, p.cpu, p.kind == Kind.narrow || (p.kind == Kind.strip && p.cpu.w < 90))
        if (p.mem.h > 0) memBox(app, p.mem)
        if (p.disks.h > 0) diskBox(app, p.disks)
        if (p.net.h > 0) netBox(app, p.net)
        if (p.power.h > 0) powerBox(app, p.power, pw)
        if (p.procs.h > 0) Panels.procBox(app, p.procs)
        if (p.sensors.h > 0) Panels.sensorsBox(app, p.sensors)
    }

    /** Heights a stacked box needs to be readable (cpu mem disks net gpu power procs sensors). */
    private val TALL_H = intArrayOf(14, 8, 7, 8, 9, 9, 14, 9)

    /** The narrow plan as a page taller than `avail` rows, or null when the boxes fit. */
    fun tallPlan(w: Int, avail: Int, o: Opts): Plan? {
        val panels = (o.procs || o.sensors) && !o.hasGpu && !o.flip
        val present = booleanArrayOf(true, true, true, true, o.hasGpu, o.hasPower, panels && o.procs, panels && o.sensors)
        var total = 0
        for (i in 0 until 8) total += if (present[i]) TALL_H[i] else 0
        if (total <= avail) return null
        val rects = arrayOfNulls<Rect>(8)
        var y = 0
        for (i in 0 until 8) {
            val hh = if (present[i]) TALL_H[i] else 0
            rects[i] = Rect(y = y, w = if (present[i]) w else 0, h = hh)
            y += hh
        }
        return Plan(Kind.narrow, rects[0]!!, rects[1]!!, rects[2]!!, rects[3]!!, rects[4]!!, rects[5]!!, rects[6]!!, rects[7]!!, total)
    }

    /** Draw the tall page off screen, then show its rows from app.vscroll. */
    private fun drawPaged(app: App, tp: Plan, avail: Int, pw: Power): Boolean {
        val w = app.scr.w
        val total = tp.footerY
        app.vscr.resizeGrid(w, total)
        app.vmax = total - avail
        app.vpage = avail
        app.vscroll = minOf(app.vscroll, app.vmax)
        app.vscr.clear()
        app.vscr.clipped = 0
        swapScreens(app)
        app.hits.dy = app.vscroll
        app.hits.clipH = avail
        drawBoxes(app, tp, pw)
        paintTheme(app.scr)
        swapScreens(app)
        app.hits.dy = 0
        app.hits.clipH = Int.MAX_VALUE
        val s = app.scr
        s.clipped += app.vscr.clipped
        app.vscr.ch.copyInto(s.ch, 0, app.vscroll * w, app.vscroll * w + avail * w)
        app.vscr.st.copyInto(s.st, 0, app.vscroll * w, app.vscroll * w + avail * w)
        app.footer(avail, w)
        paintTheme(s)
        return true
    }

    private fun swapScreens(app: App) {
        val t = app.scr
        app.scr = app.vscr
        app.vscr = t
    }

    /** Box frames with the message in each body until the host's data arrives. */
    private fun drawLoading(app: App, msg: String) {
        val s = app.scr
        val p = plan(s.w, s.h, false, false)
        bare = s.w < BARE_BELOW && p.kind == Kind.narrow
        if (p.kind == Kind.ticker) {
            s.text(0, 0, app.hostName(), titleSt(), s.w)
            if (s.h > 1) s.text(0, 1, msg, plain, s.w)
            return paintTheme(s)
        }
        val rs = arrayOf(p.cpu, p.mem, p.disks, p.net)
        val cols = arrayOf(T().cpuBox, T().memBox, T().memBox, T().netBox)
        val ts = arrayOf("cpu", "mem", "disks", "net")
        for (i in 0 until 4) {
            if (rs[i].h == 0) continue
            val inr = box(s, rs[i], cols[i], "", ts[i])
            if (inr.r.w == 0 || inr.r.h == 0) continue
            val m = ucut(msg, inr.r.w)
            inr.text(maxOf(0, inr.r.w - ulen(m)) / 2, inr.r.h / 2, m, plain)
        }
        val host = app.hostName()
        tag1(s, p.cpu, 8, 0, T().cpuBox, host, titleSt(), false)
        app.footer(p.footerY, s.w)
        paintTheme(s)
    }

    /** "LBL ■■■■■■ 31% ⣀⣤⣶ right": meter, % and an optional history (top = `top`). */
    private fun meterLine(g: Reg, label: String, pct: Double?, hist: Src, top: Double, right: String) {
        val w = g.r.w
        g.text(0, 0, label, bold)
        val lw = ulen(label) + 1
        val rw = ulen(right)
        val room = maxOf(0, w - (lw + 5 + 1 + rw))
        val spark = if (!hist.none && room >= 20) room / 3 else 0
        val mw = maxOf(0, room - (if (spark > 0) spark + 1 else 0))
        if (mw > 0) g.meterG(lw, 0, mw, pct, T().used)
        g.textR(lw + mw + 5, 0, if (pct != null) pct0(pct) else "n/a", pctStyle(pct))
        if (spark > 0) g.graphAt(lw + mw + 6, 0, spark, 1, hist, Graph.Opts(top = top, color = Graph.ColorBy.value, grad = T().used, baseline = T().inactiveFg))
        g.textR(w, 0, right, plain)
    }

    // ------------------------------------------------------------ power

    /** Total watts and its source, battery, a braille history, the per-part bars, the cost line and any note. */
    private fun powerBox(app: App, r: Rect, pw: Power) {
        val s = app.scr
        val inr = box(s, r, pwrBoxInk(), "", "power")
        if (inr.r.w < 12 || inr.r.h < 1) return
        val d = app.dir
        var x = inr.text(0, 0, S_BOLT_SP, warnSt())
        val tot = pw.total
        if (tot != null) {
            x += inr.text(x, 0, wattsStr(tot), bold)
            x += inr.text(x, 0, fit(u8(" total · ") + pw.label, 96), plain)
        } else x += inr.text(x, 0, "total n/a", plain)
        val bt = d.get("batt")
        if (bt != null) {
            val e = fit("batt " + zfmt(bt, 0) + "%" + (if ((d.get("ac") ?: 0.0) > 0) " AC" else ""), 32)
            if (x + 2 + ulen(e) <= inr.r.w) inr.textR(inr.r.w, 0, e, plain)
        }
        // bottom-up: note, cost, parts; the graph takes what is left
        val price = app.info.num("price_per_kwh")
        val hasCost = price != null && (app.zoomed() || tot != null)
        val hasNote = pw.note.isNotEmpty()
        val tail = (if (hasCost) 1 else 0) + (if (hasNote) 1 else 0)
        val partsRows = minOf(pw.n, maxOf(0, inr.r.h - (1 + tail)))
        val gh = maxOf(0, inr.r.h - (1 + partsRows + tail))
        var y = 1
        if (gh > 0) {
            val src = pick(app, app.hWatts, app.z.watts)
            var limits = 0.0
            for (pt in pw.parts) limits += pt.limit ?: 0.0
            val top = Graph.niceTop(maxOf(maxOf(src.max(2 * inr.r.w), limits), 1.0))
            inr.graphAt(0, y, inr.r.w, gh, src, Graph.Opts(top = top, grad = T().cpu))
            if (inr.r.w > 10) inr.text(0, y, wattsStr(top), plain)
            y += gh
        }
        var ref = tot ?: 1.0
        var lw = 4
        for (pt in pw.parts) {
            ref = maxOf(ref, pt.w ?: 0.0)
            lw = maxOf(lw, pt.label.length)
        }
        for (pi in 0 until partsRows) {
            val pt = pw.parts[pi]
            val g = inr.sub(0, y, inr.r.w, 1)
            y += 1
            g.text(0, 0, pt.label, bold)
            val w = pt.w
            if (w == null) {
                g.textR(g.r.w, 0, "n/a", plain)
                continue
            }
            val lim = pt.limit
            val share = if (lim != null) fit(wattsStr(w) + " of " + zfmt(lim, 0) + "W", 40)
            else if (tot != null) fit(wattsStr(w) + " " + zfmt(100 * w / ref, 0).padStart(3) + "%", 40)
            else wattsStr(w)
            val rw = ulen(share)
            if (g.r.w > lw + 1 + rw + 2) g.meterAt(lw + 1, 0, g.r.w - lw - 1 - rw - 1, 100 * w / (lim ?: ref))
            g.textR(g.r.w, 0, share, plain)
        }
        if (hasCost && y < inr.r.h) {
            val cur = app.info.get("currency") ?: "$"
            val pr = price!!
            val line = if (app.zoomed()) {
                fit(Tui.modeName[app.mode.ordinal] + " window: " + zfmt(app.z.kwh, 2) + " kWh = " + cur + zfmt(app.z.kwh * pr, 2) + " (" + cur + zfmt(pr, 2) + "/kWh)", 128)
            } else {
                val t = tot!!
                val wallKnown = pw.label == "whole Mac"
                val base = app.info.num("baseline_watts") ?: 30.0
                val eff = app.info.num("psu_efficiency") ?: 0.9
                val plug = d.get("p.wall")
                val wall = plug ?: if (wallKnown) t else (t + base) / eff
                fit(
                    cur + zfmt(wall / 1000 * pr, 3) + "/h" + S_DOT + cur + zfmt(wall * 24 / 1000 * pr, 2) + "/day at " +
                        (if (plug != null || wallKnown) "" else S_APPROX) + zfmt(wall, 0) + "W" +
                        (if (plug != null) " wall" else if (wallKnown) "" else " wall est."), 128,
                )
            }
            inr.text(0, y, line, plain)
            y += 1
        }
        if (hasNote && y < inr.r.h) inr.text(0, y, pw.note, plain)
    }

    /** "E 36% P 27% · max c2 57% · 3 of 12 ≥90%" (the classic CPU detail line). */
    private fun coreSummary(app: App, nc: Int): String {
        if (nc == 0) return ""
        val d = app.dir
        var top = 0
        var topv = -1.0
        var hot = 0
        for (i in 0 until nc) {
            val v = d.get("c.$i") ?: 0.0
            if (v > topv) {
                topv = v
                top = i
            }
            if (v >= 90) hot += 1
        }
        val e = d.get("cpu.e")
        val pp = d.get("cpu.p")
        val ep = if (e != null && pp != null) fit("E " + zfmt(e, 0) + "% P " + zfmt(pp, 0) + "%" + S_DOT, 40) else ""
        val hots = if (hot > 0) fit(S_DOT + hot + " of " + nc + S_GE90, 32) else ""
        return fit(ep + "max c" + top + " " + zfmt(topv, 0) + "%" + hots, 128)
    }

    private fun countCores(app: App): Int {
        var n = 0
        while (n < 512) {
            if (!app.dir.map.containsKey("c.$n")) break
            n++
        }
        return n
    }

    private fun cpuWatts(app: App): Double? {
        val d = app.dir
        return d.get("p.pkg") ?: d.get("p.apu.cpu") ?: (if (d.get("p.sys") != null || d.get("p.gpu") != null) d.get("p.cpu") else null)
    }

    private class GpuRow(
        val label: String,
        /** the GPU's series prefix, at most 8 bytes (Zig's pfx buffer) */
        val prefix: String,
        val util: Double?,
        val used: Double?,
        val total: Double?,
        val temp: Double?,
        val watts: Double?,
        val gi: Int,
        val kind: GpuKind,
    )

    private fun gpuRows(app: App): List<GpuRow> {
        val gd = app.gpus()
        val d = app.dir
        val out = ArrayList<GpuRow>(gd.size)
        for (gi in gd.indices) {
            if (out.size == Tui.MAX_GPUS) break
            val g = gd[gi]
            val pre = g.prefix
            fun k(sfx: String) = fit(pre + sfx, 32)
            val label = if (gd.size > 1) fit("GPU$gi", 8) else "GPU"
            val util = d.get(k(".u"))
            var used: Double? = null
            var total: Double? = null
            var temp: Double? = null
            var watts: Double? = null
            when (g.kind) {
                GpuKind.nvidia -> {
                    used = d.get(k(".mem"))
                    total = d.get(k(".memt"))
                    temp = d.get(k(".t"))
                    watts = d.get(k(".pw"))
                }
                GpuKind.amd -> {
                    used = d.get(k(".vram"))
                    total = d.get(k(".vramt"))
                    temp = d.get("t.agpu") ?: d.get(k(".t"))
                    watts = d.get("p.apu.gfx") ?: d.get(k(".pw"))
                }
                GpuKind.apple -> {
                    used = d.get(k(".mem"))
                    total = d.get(k(".memt"))
                    temp = d.get(k(".t"))
                    watts = d.get("p.gpu")
                }
            }
            out.add(GpuRow(label, if (pre.length > 8) pre.substring(0, 8) else pre, util, used, total, temp, watts, gi, g.kind))
        }
        return out
    }

    private fun cpuBox(app: App, r: Rect, narrow: Boolean) {
        val s = app.scr
        val d = app.dir
        val col = T().cpuBox
        val inr = box(s, r, col, "", "cpu")
        if (inr.r.w == 0 || inr.r.h == 0) return
        // top border: host (and cache age), clock, then from the right the
        // interval/zoom control, battery and total power
        run {
            val hx = 9
            val cl = app.cachedLabel()
            val host = app.hostName()
            val hostW = tagWidth(arrayOf(Seg(host, plain), Seg(cl, plain)))
            // the right-hand tags may squeeze the host name down to 6 columns
            var x = hx + minOf(hostW, 6)
            val zl = if (app.zoomed()) fit("zoom " + Tui.modeName[app.mode.ordinal], 24) else fit("${app.intervalS}s", 24)
            var end = r.w - 1
            end = maxOf(0, end - tagR1(s, r, end, 0, col, zl, titleSt(), false))
            val b = if (Btheme.opts.battery) d.get("batt") else null
            if (b != null) {
                val charging = (d.get("ac") ?: 0.0) > 0
                val sym = if (b >= 99.5 && charging) S_SQ else if (charging) S_UP else S_DN
                val bt = fit("BAT" + sym + " " + zfmt(b, 0) + "% ", 24)
                val btShort = bt.substring(0, maxOf(0, bt.length - 1))
                val mw = 10
                val full = tagWidth(arrayOf(Seg(bt, plain))) + mw
                val short = tagWidth(arrayOf(Seg(btShort, plain)))
                if (end > x + full + 1) {
                    val bx = end - full
                    tag1(s, r, bx, 0, col, bt, titleSt(), false)
                    // the meter sits inside the tag, before its closing corner
                    val g = Reg(s, r)
                    val mx = bx + 1 + ulen(bt)
                    g.put(mx + mw, 0, 0x250C, st(col))
                    Graph.meter(s, r.x + mx, r.y, mw, b, Graph.MeterOpts(grad = T().cpu, empty = T().meterBg, reverse = true))
                    end = bx
                } else if (end > x + short + 1) {
                    end = maxOf(0, end - tagR1(s, r, end, 0, col, btShort, titleSt(), false))
                } else {
                    // skinny: "■100%"
                    val tiny = fit(sym + zfmt(b, 0) + "%", 16)
                    if (end > x + ulen(tiny) + 3) end = maxOf(0, end - tagR1(s, r, end, 0, col, tiny, titleSt(), false))
                }
            }
            val pwt = app.power(app.dir).total
            if (pwt != null) {
                val t = fit(S_BOLT + wattsStr(pwt), 24)
                // power does not squeeze the host name (only the battery may)
                if (end > hx + hostW + ulen(t) + 3) end = maxOf(0, end - tagR1(s, r, end, 0, col, t, warnSt(), false))
            }
            // host, truncated to the room the right-hand tags left
            run {
                val room = maxOf(0, end - (hx + 1))
                x = hx
                if (hostW <= room) {
                    x += tag(s, r, hx, 0, col, arrayOf(Seg(host, titleSt()), Seg(cl, gtext())), false)
                } else if (room >= 5) {
                    x += tag1(s, r, hx, 0, col, ucut(host, room - 2), titleSt(), false)
                }
            }
            val tm = localTm(if (app.lastT > 0) app.lastT else Os.now())
            val clock = fit(p2(tm.hour.toLong()) + ":" + p2(tm.min.toLong()) + ":" + p2(tm.sec.toLong()), 16)
            val cw = ulen(clock) + 2
            val cx = maxOf(0, r.w - cw) / 2
            if (cx > x + 1 && cx + cw + 1 < end) tag1(s, r, cx, 0, col, clock, titleSt(), false)
        }
        if (app.zoomed()) {
            val a = fit(fmtLocal(app.z.start), 24)
            val b = fit(fmtLocal(app.z.end), 24)
            val zl = fit(a.substring(minOf(5, a.length)) + S_ARROW + b.substring(minOf(5, b.length)) + " (" + app.z.tier + ")", 80)
            if (!bare) tag1(s, r, 2, r.h - 1, col, zl, warnSt(), true)
        }
        val nc = countCores(app)
        val gr = gpuRows(app)
        val ng = gr.size
        val hasLoad = d.map.containsKey("load1")

        if (narrow) {
            // graph on top, then the CPU line, compact per-core numbers, GPUs, load
            val w = inr.r.w
            val numRows = coreNumberRows(app, nc, w)
            var nd = 0
            for (g in gr) if (hasDetail(app, g)) nd += 1
            val ndet = if (nd > 0 && inr.r.h >= 1 + numRows + ng + nd + (if (hasLoad) 1 else 0) + 4) 1 else 0
            var lines = 1 + numRows + ng + ndet * nd + (if (hasLoad) 1 else 0)
            val summaryOn = nc > 0 && inr.r.h >= lines + 4
            if (summaryOn) lines += 1
            val gh = if (inr.r.h > lines + 1) inr.r.h - lines else 1
            cpuGraph(app, inr.sub(0, 0, w, gh), ng)
            var y = gh
            if (y < inr.r.h) {
                cpuLine(app, inr.sub(0, y, w, 1))
                y += 1
            }
            if (y < inr.r.h) y += coreNumbers(app, inr.sub(0, y, w, inr.r.h - y), nc)
            if (summaryOn && y < inr.r.h) {
                inr.text(0, y, coreSummary(app, nc), gtext())
                y += 1
            }
            for (g in gr) {
                if (y >= inr.r.h) break
                gpuLine(app, inr.sub(0, y, w, 1), g)
                y += 1
                if (ndet == 1 && y < inr.r.h && gpuDetail(app, inr.sub(0, y, w, 1), g)) y += 1
            }
            if (hasLoad && y < inr.r.h) loadLine(app, inr.sub(0, y, w, 1), false)
            return
        }

        // inner info box on the right, sized to its content and centred
        val lw = maxOf(3, ulen("C" + maxOf(0, nc - 1)))
        // the GPU detail line is optional: only when the cores still fit in two columns with it
        val baseRows = 1 + ng + (if (hasLoad) 1 else 0)
        var ndetRows = 0
        for (g in gr) if (hasDetail(app, g)) ndetRows += 1
        val det = if (ndetRows > 0 && inr.r.h >= 2 + baseRows + ndetRows + (nc + 1) / 2) 1 else 0
        val fixedRows = baseRows + det * ndetRows
        val availRows = maxOf(0, inr.r.h - (2 + fixedRows))
        var cols = if (nc >= 4) 2 else 1
        while (availRows > 0 && cols * availRows < nc) cols += 1
        val coreRows = if (nc == 0) 0 else minOf(availRows, (nc + cols - 1) / cols)
        // per-core temperatures only where the host reports them
        val tempOn = Btheme.opts.coretemp && d.map.containsKey("t.c.0")
        val maxPanel = inr.r.w * 48 / 100
        // entry: "C0  ⣀⣀⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣀⣤  56°C"
        val tempW = if (tempOn) 1 + 5 + 6 else 0
        var gw = if (tempOn) 10 else 16
        var ew: Int
        var panelW: Int
        while (true) {
            ew = lw + 1 + gw + 5 + tempW
            panelW = cols * ew + (cols - 1) + 2
            if (panelW <= maxPanel || gw == 0) break
            gw -= 1
        }
        panelW = minOf(maxPanel, maxOf(panelW, 44))
        ew = (panelW - 2 - (cols - 1)) / cols
        gw = maxOf(0, ew - (lw + 1 + 5 + tempW))
        val panelH = minOf(inr.r.h, 2 + coreRows + fixedRows)
        val graphW = inr.r.w - panelW
        cpuGraph(app, inr.sub(0, 0, graphW, inr.r.h), ng)
        val pr = Rect(inr.r.x + graphW, inr.r.y + (inr.r.h - panelH) / 2, panelW, panelH)
        frame(s, pr, T().divLine)
        val pin = Reg(s, pr).sub(1, 1, maxOf(0, pr.w - 2), maxOf(0, pr.h - 2))
        run {
            val model = app.cpuModel()
            val m = d.get("cpu.mhz")
            val freq = if (!Btheme.opts.cpuFreq) "" else if (m != null) (if (m >= 1000) fit(zfmt(m / 1000, 1) + " GHz", 24) else fit(zfmt(m, 0) + " MHz", 24)) else ""
            val fw = if (freq.isNotEmpty()) ulen(freq) + 3 else 0
            tag1(s, pr, 2, 0, T().divLine, ucut(model, maxOf(0, pr.w - (fw + 6))), titleSt(), false)
            if (freq.isNotEmpty()) tagR1(s, pr, pr.w - 1, 0, T().divLine, freq, titleSt(), false)
            val sum = coreSummary(app, nc)
            if (sum.isNotEmpty() && pr.h > 2) tag1(s, pr, 2, pr.h - 1, T().divLine, sum, gtext(), true)
        }
        if (pin.r.w == 0 || pin.r.h == 0) return
        var y = 0
        cpuLine(app, pin.sub(0, y, pin.r.w, 1))
        y += 1
        if (coreRows > 0) {
            for (i in 0 until nc) {
                val c = i / coreRows
                val row = i % coreRows
                if (c >= cols || y + row >= pin.r.h) continue
                val x0 = c * (ew + 1)
                if (c > 0) pin.put(x0 - 1, y + row, 0x2502, divSt())
                coreEntry(app, pin.sub(x0, y + row, ew, 1), i, lw, gw, tempOn)
            }
            y += coreRows
        }
        if (hasLoad && y < pin.r.h) {
            loadLine(app, pin.sub(0, y, pin.r.w, 1), true)
            y += 1
        }
        for (g in gr) {
            if (y >= pin.r.h) break
            gpuLine(app, pin.sub(0, y, pin.r.w, 1), g)
            y += 1
            if (det == 1 && y < pin.r.h && gpuDetail(app, pin.sub(0, y, pin.r.w, 1), g)) y += 1
        }
    }

    /** The GPU details as one dim line under the GPU row; false when there is nothing. */
    private fun hasDetail(app: App, row: GpuRow): Boolean {
        val m = app.dir.map
        val pre = row.prefix
        return when (row.kind) {
            GpuKind.nvidia -> m.containsKey("$pre.sm") || m.containsKey("$pre.pl")
            GpuKind.amd -> m.containsKey("$pre.gttt") || m.containsKey("$pre.pl")
            GpuKind.apple -> m.containsKey("$pre.pl")
        }
    }

    private fun gpuDetail(app: App, g: Reg, row: GpuRow): Boolean {
        val d = app.dir
        val pre = row.prefix
        val parts = arrayOfNulls<String>(4)
        var np = 0
        var warn = false
        if (row.kind == GpuKind.nvidia) {
            val clk = d.get("$pre.sm")
            if (clk != null) {
                val tv = d.get("$pre.thr")
                val thr = if (tv != null) clampUsize(tv, 0xffffffffL) else 0L
                val why = if (thr and 0x20L != 0L || thr and 0x40L != 0L) u8(" · thermal throttle") else if (thr and 0x4L != 0L) u8(" · power cap") else ""
                if (why.isNotEmpty()) warn = true
                parts[np++] = fit(zfmt(clk, 0) + " MHz" + why, 48)
            }
        }
        val rw = row.watts
        if (rw != null) {
            val l = d.get("$pre.pl")
            if (l != null && l > 0) parts[np++] = fit(wattsStr(rw) + " of " + zfmt(l, 0) + "W (" + zfmt(100 * rw / l, 0) + "%)", 40)
        }
        if (row.kind == GpuKind.amd) {
            val u = d.get("$pre.gtt")
            val t = d.get("$pre.gttt")
            if (u != null && t != null && t > 0) parts[np++] = fit("shared " + mib(u) + "/" + mib(t), 40)
        }
        if (np == 0) return false
        var x = 4
        for (i in 0 until np) {
            val t = parts[i]!!
            val sep = if (i > 0) 3 else 0
            if (x + sep + ulen(t) > g.r.w) break
            if (i > 0) x += g.text(x, 0, S_DOT, gtext())
            x += g.text(x, 0, t, if (warn && i == 0) warnSt() else gtext())
        }
        return true
    }

    /** btop's CPU graph: total CPU upward; the lower half shows the GPU total downward on GPU hosts, or the CPU again inverted, or nothing with cpu_single_graph. */
    private fun cpuGraph(app: App, g: Reg, ng: Int) {
        val w = g.r.w
        val h = g.r.h
        if (w == 0 || h == 0) return
        cpuGraphs(app, g, ng, w, h)
        if (Btheme.opts.uptime) {
            val boot = app.info.num("boot")
            if (boot != null) {
                val now = if (app.lastT > 0) app.lastT else Os.now()
                val u = fit(" " + uptimeStr(satSub(now, satI64(boot))), 40)
                if (h >= 3 && w > ulen(u) + 2) g.text(0, h - 1, u, gtext())
            }
        }
    }

    private fun cpuGraphs(app: App, g: Reg, ng: Int, w: Int, h: Int) {
        val cpuSrc = pick(app, app.hCpu, app.z.cpu)
        val grad = T().cpu
        if (Btheme.opts.singleGraph || h < 4) {
            g.graphAt(0, 0, w, h, cpuSrc, Graph.Opts(grad = grad))
            return
        }
        // GPU totals below whenever the host has any GPU; the CPU is mirrored only on hosts without one
        val ms = MaxSrc()
        val n = minOf(ng, app.gpus().size)
        for (gi in 0 until n) {
            if (ms.n == ms.srcs.size) continue
            ms.srcs[ms.n] = pick(app, app.hGpu[gi], app.z.gpu[gi])
            ms.n += 1
        }
        val lower = if (Btheme.opts.invertLower) Graph.Dir.down else Graph.Dir.up
        if (ms.n > 0) {
            val up = (h - 1) / 2
            val dn = h - 1 - up
            g.graphAt(0, 0, w, up, cpuSrc, Graph.Opts(grad = grad))
            // separator: "────total─▲▼─gpu-totals────"
            for (x in 0 until w) g.put(x, up, 0x2500, divSt())
            val lbl = S_TOTAL_GPU
            val lx = maxOf(0, w - ulen(lbl)) / 2
            if (w > ulen(lbl) + 2) g.text(lx, up, lbl, gtext())
            g.graphAt(0, up + 1, w, dn, ms, Graph.Opts(grad = grad, dir = lower))
            return
        }
        val up = (h + 1) / 2
        g.graphAt(0, 0, w, up, cpuSrc, Graph.Opts(grad = grad))
        g.graphAt(0, up, w, h - up, cpuSrc, Graph.Opts(grad = grad, dir = lower))
    }

    private fun spark(grad: Grad) = Graph.Opts(grad = grad, color = Graph.ColorBy.value, baseline = T().inactiveFg)

    /** "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W": meter, %, temperature history and temperature, package power. */
    private fun cpuLine(app: App, g: Reg) {
        val d = app.dir
        val w = g.r.w
        val cpu = d.get("cpu")
        val temp = d.get("t.cpu")
        val ttxt = if (temp != null) deg0(temp) else ""
        val cw = cpuWatts(app)
        val watts = if (cw != null) wattsStr(cw) else ""
        var right = 5 // " 100%"
        if (ttxt.isNotEmpty()) right += 1 + ulen(ttxt)
        if (watts.isNotEmpty()) right += 1 + ulen(watts)
        val spark = if (temp != null && w >= 4 + right + 16) 5 else 0
        val mw = maxOf(0, w - (4 + right + (if (spark > 0) spark + 1 else 0)))
        g.text(0, 0, "CPU", bold)
        if (mw > 0) g.meterAt(4, 0, mw, cpu)
        var x = 4 + mw
        g.textR(x + 5, 0, if (cpu != null) pct0(cpu) else "", pctStyle(cpu))
        x += 5
        if (spark > 0) {
            g.graphAt(x + 1, 0, spark, 1, track(app, "t.cpu"), spark(T().temp))
            x += spark + 1
        }
        if (ttxt.isNotEmpty()) {
            x += 1
            x += g.text(x, 0, ttxt, tempStyle(temp!!))
        }
        if (watts.isNotEmpty() && x + 1 + ulen(watts) <= w) g.text(x + 1, 0, watts, plain)
    }

    /** "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C" */
    private fun coreEntry(app: App, g: Reg, i: Int, lw: Int, gw: Int, tempOn: Boolean) {
        g.text(0, 0, "C$i", bold)
        var x = lw + 1
        val name = "c.$i"
        if (gw > 0) {
            g.graphAt(x, 0, gw, 1, track(app, name), spark(T().cpu))
            x += gw
        }
        val v = app.dir.get(name)
        g.textR(x + 5, 0, if (v != null) pct0(v) else "", pctStyle(v))
        x += 5
        if (tempOn) {
            val tname = "t.c.$i"
            if (x + 6 <= g.r.w) g.graphAt(x + 1, 0, 5, 1, track(app, tname), spark(T().temp))
            x += 6
            val t = app.dir.get(tname)
            if (t != null) g.textR(minOf(g.r.w, x + 6), 0, deg0(t), tempStyle(t))
        }
    }

    /** Per-core percentages as compact numbers ("51 50 │ 72 53 ..."), wrapping. */
    private fun coreNumberRows(app: App, nc: Int, w: Int): Int {
        var rows = 1
        var x = 0
        val e = app.info.num("cores.e")
        val brk = if (e != null) clampUsize(e, nc.toLong()).toInt() else -1
        for (i in 0 until nc) {
            val v = app.dir.get("c.$i") ?: 0.0
            val len = if (v >= 99.5) 3 else if (v >= 9.5) 2 else 1
            val need = (if (x > 0) 1 else 0) + (if (brk == i && i > 0) 2 else 0) + len
            if (x > 0 && x + need > w) {
                rows += 1
                x = 0
            }
            x += need
        }
        return if (nc == 0) 0 else rows
    }

    private fun coreNumbers(app: App, g: Reg, nc: Int): Int {
        if (nc == 0) return 0
        var x = 0
        var y = 0
        val e = app.info.num("cores.e")
        val brk = if (e != null) clampUsize(e, nc.toLong()).toInt() else -1
        for (i in 0 until nc) {
            val v = app.dir.get("c.$i")
            val t = fit(zfmt(zclamp(v ?: 0.0, 0.0, 100.0), 0), 8)
            val sep = brk == i && i > 0
            val need = (if (x > 0) 1 else 0) + (if (sep) 2 else 0) + t.length
            if (x > 0 && x + need > g.r.w) {
                y += 1
                x = 0
            }
            if (y >= g.r.h) return y
            if (x > 0) x += 1
            if (sep) {
                g.put(x, y, 0x2502, plain)
                x += 2
            }
            x += g.text(x, y, t, pctStyle(v))
        }
        return y + 1
    }

    /** "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W"; fields go from the right when narrow. */
    private fun gpuLine(app: App, g: Reg, row: GpuRow) {
        val w = g.r.w
        val mem = if (row.used != null && row.total != null) fit(mib(row.used) + "/" + mib(row.total), 32) else ""
        val temp = if (row.temp != null) deg0(row.temp) else ""
        val watts = if (row.watts != null) wattsStr(row.watts) else ""
        val lw = maxOf(4, ulen(row.label) + 1)
        // optional parts, dropped from the right: watts, temp, temp history, memory, util history
        val lens = intArrayOf(6, ulen(mem), 6, ulen(temp), ulen(watts))
        if (mem.isEmpty()) lens[1] = 0
        if (row.temp == null) lens[2] = 0
        var right = 5
        for (l in lens) if (l > 0) right += 1 + l
        var k = lens.size
        while (k > 0 && lw + 8 + right > w) {
            k -= 1
            if (lens[k] > 0) right -= 1 + lens[k]
            lens[k] = 0
        }
        val mw = maxOf(0, w - (lw + right))
        g.text(0, 0, row.label, bold)
        if (mw > 0) g.meterAt(lw, 0, mw, row.util)
        var x = lw + mw
        g.textR(x + 5, 0, if (row.util != null) pct0(row.util) else "", pctStyle(row.util))
        x += 5
        if (lens[0] > 0) {
            g.graphAt(x + 1, 0, 5, 1, pick(app, app.hGpu[row.gi], app.z.gpu[row.gi]), spark(T().cpu))
            x += 6
        }
        if (lens[1] > 0) {
            x += 1
            x += g.text(x, 0, mem, plain)
        }
        if (lens[2] > 0) {
            g.graphAt(x + 1, 0, 5, 1, track(app, fit(row.prefix + ".t", 32)), spark(T().temp))
            x += 6
        }
        if (lens[3] > 0) {
            x += 1
            x += g.text(x, 0, temp, tempStyle(row.temp!!))
        }
        if (lens[4] > 0) {
            x += 1
            x += g.text(x, 0, watts, plain)
        }
    }

    /** "Load avg: 9.32 9.42 9.36", right-aligned in the info box. */
    private fun loadLine(app: App, g: Reg, right: Boolean) {
        val d = app.dir
        val l1 = d.get("load1") ?: return
        val l5 = d.get("load5")
        val t = if (l5 != null) fit(zfmt(l1, 2) + " " + zfmt(l5, 2) + " " + zfmt(d.get("load15") ?: 0.0, 2), 64) else fit(zfmt(l1, 2), 64)
        val nc = app.info.num("cores") ?: 1.0
        val x0 = if (right) maxOf(0, g.r.w - (10 + ulen(t))) else 0
        val x = x0 + g.text(x0, 0, "Load avg: ", plain)
        g.text(x, 0, t, pctStyle(100 * l1 / maxOf(nc, 1.0)))
    }

    // ------------------------------------------------------------ memory

    /** vitals' four memory kinds in the theme's hues: app = used, wired = available, comp = a blend of used and cached, cache = cached. */
    private fun memInks(): Array<Ink> {
        val t = T()
        val u = t.used.e
        val c = t.cached.e
        val comp = Ink.rgb((u.r8() + c.r8()) / 2, (u.g8() + c.g8()) / 2, (u.b8() + c.b8()) / 2)
        return arrayOf(u, t.available.e, comp, t.cached.m)
    }

    private val MEM_NAMES_MAC = arrayOf("app", "wired", "comp", "cache")
    private val MEM_NAMES_LINUX = arrayOf("used", "kernel", "zram", "cache")
    private fun memNames(app: App): Array<String> = if ((app.info.get("os") ?: "") == "linux") MEM_NAMES_LINUX else MEM_NAMES_MAC

    private fun memBox(app: App, r: Rect) {
        val s = app.scr
        val d = app.dir
        val inr = box(s, r, T().memBox, "", "mem")
        if (inr.r.w < 8 || inr.r.h == 0) return
        val pm = d.get("psi.mem")
        if (pm != null && pm >= 1) {
            if (!bare) borderText(s, r, 2, r.h - 1, fit(" memory pressure " + zfmt(pm, 0) + "% stalled" + S_DOT + "io " + zfmt(d.get("psi.io") ?: 0.0, 0) + "% ", 64), warnSt())
        }
        val total = d.get("mem.total")
        if (total == null) {
            inr.text(0, 0, "no memory data", plain)
            return
        }
        if (app.memSplit) return memSplit(app, inr, total)
        val memInks = memInks()
        // segment values: app, wired, comp (mem.comp or zram), cache (capped)
        val compName = if (d.map.containsKey("mem.comp")) "mem.comp" else if (d.map.containsKey("zram.mem")) "zram.mem" else null
        val v = doubleArrayOf(d.get("mem.app") ?: 0.0, d.get("mem.wired") ?: 0.0, if (compName != null) d.get(compName) ?: 0.0 else 0.0, 0.0)
        val free = d.get("mem.free") ?: 0.0
        val rest = maxOf(0.0, total - v[0] - v[1] - v[2] - free)
        v[3] = minOf(d.get("mem.cache") ?: rest, rest)
        val used = v[0] + v[1] + v[2]
        val pct = 100 * used / maxOf(total, 1.0)
        // row 0: RAM ■■■■■■■■■■ 38% 23.5G/62.7G (narrow boxes: used only)
        val full = fit(mib(used) + "/" + mib(total), 40)
        val right = if (inr.r.w >= 4 + 6 + 5 + ulen(full) + 1) full else mib(used)
        inr.text(0, 0, "RAM", bold)
        val bw = maxOf(0, inr.r.w - (4 + 5 + ulen(right) + 1))
        if (bw > 0) {
            var acc = 0.0
            var drawn = 0
            for (k in 0 until 4) {
                if (k == 2 && compName == null) continue
                acc += v[k]
                val upto = zround(zclamp(acc / total, 0.0, 1.0) * bw).toInt()
                while (drawn < upto) {
                    inr.put(4 + drawn, 0, 0x25A0, st(memInks[k]))
                    drawn++
                }
            }
            while (drawn < bw) {
                inr.put(4 + drawn, 0, 0x25A0, st(T().meterBg))
                drawn++
            }
        }
        inr.textR(4 + bw + 5, 0, pct0(pct), pctStyle(pct))
        inr.textR(inr.r.w, 0, right, plain)
        if (inr.r.h < 2) return
        // legend, wrapped onto a second row when the box is narrow
        var x = 0
        var ly = 1
        val names = memNames(app)
        val avail = d.get("mem.avail")
        val linux = names === MEM_NAMES_LINUX
        for (k in 0 until 6) {
            if (k == 2 && compName == null) continue
            if (k == 5 && (!linux || avail == null)) continue
            val t = if (k < 4) fit(names[k] + " " + mib(v[k]), 32) else if (k == 4) fit("free " + mib(free), 32) else fit("avail " + mib(avail!!), 32)
            val tst = if (k < 4) plain else st(T().free.m)
            val need = ulen(t) + (if (k < 4) 1 else 0)
            if (x > 0 && x + need > inr.r.w) {
                if (ly + 1 >= maxOf(0, inr.r.h - 1)) break
                ly += 1
                x = 0
            }
            if (k < 4) x += inr.text(x, ly, S_SQ, st(memInks[k]))
            x += inr.text(x, ly, t, tst) + 1
        }
        if (inr.r.h < ly + 2) return
        // the rest: the same stack over time, as a braille area chart
        val srcs = arrayOf(track(app, "mem.app"), track(app, "mem.wired"), if (compName != null) track(app, compName) else NONE, track(app, "mem.cache"))
        stackedGraph(inr.sub(0, ly + 1, inr.r.w, inr.r.h - ly - 1), srcs, memInks, total)
    }

    /** Braille stacked area chart: each sample stacks srcs[0..] from the bottom; a cell takes the colour of the segment covering most of its dots. */
    fun stackedGraph(g: Reg, srcs: Array<Src>, inks: Array<Ink>, top: Double) {
        val w = g.r.w
        val h = g.r.h
        if (w == 0 || h == 0 || !(top > 0)) return
        val n = 2 * w
        val dots = h * 4
        val ns = srcs.size
        val cum0 = IntArray(ns + 1)
        val cum1 = IntArray(ns + 1)
        for (cx in 0 until w) {
            for (sub in 0 until 2) {
                val cum = if (sub == 0) cum0 else cum1
                var acc = 0.0
                cum[0] = 0
                for (k in 0 until ns) {
                    val x = srcs[k].at(n, 2 * cx + sub)
                    acc += if (x.isNaN()) 0.0 else x.toDouble()
                    cum[k + 1] = zround(zclamp(acc / top, 0.0, 1.0) * dots).toInt()
                }
            }
            for (row in 0 until h) {
                val base = (h - 1 - row) * 4 // dots below this row
                val fl = minOf(4, maxOf(0, cum0[ns] - base))
                val fr = minOf(4, maxOf(0, cum1[ns] - base))
                if (fl == 0 && fr == 0) {
                    g.put(cx, row, ' '.code, Style.plain)
                    continue
                }
                var best = 0
                var bestN = 0
                for (k in 0 until ns) {
                    var cnt = 0
                    for (sub in 0 until 2) {
                        val cum = if (sub == 0) cum0 else cum1
                        val lo = maxOf(cum[k], base)
                        val hi = minOf(cum[k + 1], base + 4)
                        cnt += maxOf(0, hi - lo)
                    }
                    if (cnt > bestN) {
                        bestN = cnt
                        best = k
                    }
                }
                g.put(cx, row, Graph.cell(fl, fr, Graph.Dir.up), st(inks[best]))
            }
        }
    }

    /** btop's gradient for a memory kind (split view). */
    private fun memGrad(series: String): Grad {
        if (series.endsWith(".avail")) return T().available
        if (series.endsWith(".cache")) return T().cached
        if (series.endsWith(".free")) return T().free
        return T().used
    }

    private val SPLIT_MAC = arrayOf("App", "mem.app", "Wired", "mem.wired", "Compressed", "mem.comp", "Cached", "mem.cache", "Free", "mem.free")
    private val SPLIT_LINUX = arrayOf("Used", "mem.app", "Kernel", "mem.wired", "Zram", "zram.mem", "Cached", "mem.cache", "Free", "mem.free", "Available", "mem.avail")

    /** mem_graphs = "split": one labelled history per kind. */
    private fun memSplit(app: App, inr: Reg, total: Double) {
        val d = app.dir
        val mac = (app.info.get("os") ?: "") == "macos"
        val items = if (mac) SPLIT_MAC else SPLIT_LINUX
        inr.text(0, 0, "Total:", bold)
        inr.textR(inr.r.w, 0, mib(total), bold)
        val rows = inr.r.h - 1
        val k = items.size / 2
        val per = rows / k
        for (i in 0 until k) {
            val label = items[2 * i]
            val series = items[2 * i + 1]
            val v = d.get(series)
            val pct = if (v != null) 100 * v / maxOf(total, 1.0) else null
            val vs = if (v != null) mib(v) else "-"
            val ptxt = if (pct != null) pct0(pct) else ""
            val src = track(app, series)
            if (per >= 2) {
                // "Used:      42%      13.3G" then its history below
                val y = 1 + i * per
                val x = inr.text(0, y, fit("$label:", 16), plain)
                inr.textR(maxOf(x + 5, 16), y, ptxt, pctStyle(pct))
                inr.textR(inr.r.w, y, vs, plain)
                inr.graphAt(0, y + 1, inr.r.w, per - 1, src, Graph.Opts(top = total, grad = memGrad(series)))
            } else {
                val y = 1 + i
                if (y >= inr.r.h) break
                val lw = if (inr.r.w >= 30) 12 else 6
                inr.text(0, y, fit(ucut(label, lw - 1) + ":", 16), plain)
                inr.textR(lw + 4, y, ptxt, pctStyle(pct))
                val vw = ulen(vs)
                val gx = lw + 5
                if (inr.r.w > gx + vw + 2) inr.graphAt(gx, y, inr.r.w - gx - vw - 1, 1, src, Graph.Opts(top = total, color = Graph.ColorBy.value, grad = memGrad(series)))
                inr.textR(inr.r.w, y, vs, plain)
            }
        }
    }

    // ------------------------------------------------------------ disks

    private const val FS = 0
    private const val SWAP = 1
    private const val BARE = 2

    private class DiskEnt(val label: String, val kind: Int) {
        var size = 0.0
        var used = 0.0
        val ms = MaxSrc()
        var hasIo = false
        var rd = 0.0
        var wr = 0.0
        var util: Double? = null

        /** Rows this entry takes in layout mode m (4: name, IO, Used, Free; 3: no Free; 2: name with rates, Used; 1: one line). */
        fun rows(m: Int): Int = when (kind) {
            FS -> m
            SWAP -> if (m == 4) 3 else if (m >= 2) 2 else 1
            else -> if (m >= 2) 2 else 1
        }
    }

    private fun splitComma(s: String): List<String> = s.split(',')

    private fun diskBox(app: App, r: Rect) {
        val s = app.scr
        val d = app.dir
        val inr = box(s, r, T().memBox, "", "disks")
        if (inr.r.w < 12 || inr.r.h == 0) return
        val cap = 24
        val ents = ArrayList<DiskEnt>(cap)
        // the only disk, when filesystems do not name theirs (macOS)
        var onlyDisk: String? = null
        var ndisk = 0
        for (name in d.names) if (name.startsWith("d.") && name.endsWith(".u") && name.length >= 4) {
            ndisk += 1
            onlyDisk = name.substring(2, name.length - 2)
        }
        if (ndisk != 1) onlyDisk = null
        for (name in d.names) {
            if (ents.size + 2 >= cap) break
            if (!name.startsWith("fs.") || !name.endsWith(".size") || name.length < 8) continue
            val label = name.substring(3, name.length - 5)
            val e = DiskEnt(label, FS)
            e.size = d.get(name) ?: 0.0
            e.used = d.get(fit("fs.$label.used", 96)) ?: 0.0
            for (dev in splitComma(app.info.get(fit("fs.$label.dev", 96)) ?: (onlyDisk ?: ""))) {
                if (dev.isEmpty()) continue
                val src = track(app, fit("d.$dev.u", 96))
                if (src.none) continue
                if (e.ms.n < e.ms.srcs.size) {
                    e.ms.srcs[e.ms.n] = src
                    e.ms.n += 1
                }
                e.hasIo = true
                e.rd += d.get(fit("d.$dev.r", 96)) ?: 0.0
                e.wr += d.get(fit("d.$dev.w", 96)) ?: 0.0
            }
            ents.add(e)
        }
        val swapTotal = d.get("swap.total") ?: 0.0
        if (Btheme.opts.swapDisk && swapTotal > 0) {
            val e = DiskEnt("swap", SWAP)
            e.size = swapTotal
            e.used = d.get("swap.used") ?: 0.0
            ents.add(e)
        }
        // disks under no listed filesystem get an I/O entry (as classic shows)
        if (onlyDisk == null) for (name in d.names) {
            if (ents.size == cap) break
            if (!name.startsWith("d.") || !name.endsWith(".u") || name.length < 4) continue
            val dev = name.substring(2, name.length - 2)
            var claimed = false
            for (e in ents) {
                if (e.kind != FS) continue
                for (xx in splitComma(app.info.get(fit("fs.${e.label}.dev", 96)) ?: "")) if (xx == dev) claimed = true
            }
            if (claimed) continue
            val e = DiskEnt(dev, BARE)
            e.hasIo = true
            e.ms.srcs[0] = track(app, name)
            e.ms.n = 1
            e.rd = d.get(fit("d.$dev.r", 96)) ?: 0.0
            e.wr = d.get(fit("d.$dev.w", 96)) ?: 0.0
            e.util = d.get(name)
            ents.add(e)
        }
        if (ents.isEmpty()) {
            inr.text(0, 0, "no filesystems", plain)
            return
        }
        // the most detailed mode that fits every entry
        var mode = 4
        while (mode > 1) {
            var need = 0
            for (e in ents) need += e.rows(mode)
            if (need <= inr.r.h) break
            mode -= 1
        }
        var y = 0
        for (ei in ents.indices) {
            val e = ents[ei]
            if (y >= inr.r.h) break
            val g = inr.sub(0, y, inr.r.w, e.rows(mode))
            y += e.rows(mode)
            val label = if (e.kind != SWAP) Tui.masked(16, 2, "disk", ei + 1, e.label) else e.label
            diskEntry(g, e, label, mode)
        }
    }

    private fun diskEntry(g: Reg, e: DiskEnt, label: String, mode: Int) {
        val w = g.r.w
        val lw = minOf(maxOf(ulen(label), 4), 12)
        val pct = if (e.size > 0) 100 * e.used / e.size else null
        if (mode == 1) {
            // name ■■■■ 45% 420G/1.9T   (or: name IO ⣀⣤ ▼1M ▲2M 12%)
            g.text(0, 0, ucut(label, lw), titleSt())
            if (e.kind == BARE) return ioLine(g, lw + 1, e, true)
            val tail = fit(mib(e.used) + "/" + mib(e.size), 40)
            val mx = lw + 1
            val room = maxOf(0, w - (mx + 5 + ulen(tail) + 1))
            if (room > 0) g.meterG(mx, 0, room, pct, T().used)
            g.textR(mx + room + 5, 0, if (pct != null) pct0(pct) else "", pctStyle(pct))
            g.textR(w, 0, tail, plain)
            return
        }
        // header: "name ───── ▼1.2M ▲300K ── 1.81T"
        g.text(0, 0, ucut(label, lw), titleSt())
        val sizeS = if (e.kind == BARE) "" else mib(e.size)
        var x = minOf(label.length, lw)
        val end = maxOf(0, w - (ulen(sizeS) + 1))
        val rates = if (e.hasIo && Btheme.opts.ioStat) fit(" " + S_DN + human(e.rd * 1024, "") + " " + S_UP + human(e.wr * 1024, "") + " ", 48) else ""
        val rx = maxOf(0, end - ulen(rates))
        val stop = maxOf(0, w - ulen(sizeS))
        while (x < stop) {
            g.put(x, 0, 0x2500, divSt())
            x += 1
        }
        if (rates.isNotEmpty() && rx > lw + 2) g.text(rx, 0, rates, plain)
        if (sizeS.isNotEmpty()) g.textR(w, 0, sizeS, plain)
        var y = 1
        // IO row (modes 3 and 4)
        if (mode >= 3 || e.kind == BARE) if (e.hasIo && y < g.r.h) {
            ioLine(g.sub(0, y, w, 1), 0, e, false)
            y += 1
        }
        if (e.kind == BARE) return
        // Used / Free
        val rowsLeft = maxOf(0, g.r.h - y)
        for (fi in 0 until minOf(rowsLeft, 2)) {
            val fv = if (fi == 0) e.used else maxOf(0.0, e.size - e.used)
            val grad = if (fi == 0) T().used else T().free
            val fp = if (e.size > 0) 100 * fv / e.size else null
            val vs = mib(fv)
            g.text(1, y, if (fi == 0) "Used:" else "Free:", plain)
            g.textR(11, y, if (fp != null) pct0(fp) else "", pctStyle(fp))
            val mx = 12
            if (w > mx + ulen(vs) + 2) g.meterG(mx, y, w - mx - ulen(vs) - 1, fp, grad)
            g.textR(w, y, vs, plain)
            y += 1
        }
    }

    /** " IO% ⣀⣀⣤⣶" (and with `rates`: "▼1M ▲2M 12%" at the end). */
    private fun ioLine(g: Reg, x0: Int, e: DiskEnt, rates: Boolean) {
        val w = g.r.w
        val u = e.util
        val tail = if (rates) fit(S_DN + human(e.rd * 1024, "") + " " + S_UP + human(e.wr * 1024, "") + " " + (if (u != null) fit(zfmt(u, 0).padStart(3) + "%", 8) else ""), 48) else ""
        val tx = maxOf(0, w - ulen(tail))
        if (tail.isNotEmpty() && tx > x0 + 1) g.textR(w, 0, tail, plain)
        g.text(x0 + 1, 0, "IO%", plain)
        val gx = x0 + 5
        val gend = if (tail.isNotEmpty()) maxOf(0, tx - 1) else maxOf(0, w - 1)
        if (gend > gx + 2) g.graphAt(gx, 0, gend - gx, 1, e.ms, spark(T().cpu))
    }

    // ------------------------------------------------------------ network

    private fun netBox(app: App, r: Rect) {
        val s = app.scr
        val d = app.dir
        val col = T().netBox
        val inr = box(s, r, col, "", "net")
        if (inr.r.w < 10 || inr.r.h < 2) return
        // physical interfaces: the busiest names the box, totals are summed
        var best = ""
        var bestTot = -1.0
        var rxTot: Double? = null
        var txTot: Double? = null
        for (name in d.names) {
            if (!name.startsWith("n.") || !name.endsWith(".rxtot") || name.length < 8) continue
            val ifn = name.substring(2, name.length - 6)
            val kind = app.ifaceKind(ifn)
            if (kind != "ether" && kind != "wifi") continue
            val rt = d.get(name) ?: 0.0
            val tt = d.get(fit("n.$ifn.txtot", 96)) ?: 0.0
            rxTot = (rxTot ?: 0.0) + rt
            txTot = (txTot ?: 0.0) + tt
            if (rt + tt > bestTot) {
                bestTot = rt + tt
                best = ifn
            }
        }
        if (best.isEmpty()) {
            // no totals yet (older daemon): first physical interface with a rate
            for (name in d.names) if (name.startsWith("n.") && name.endsWith(".rx") && name.length >= 5) {
                val ifn = name.substring(2, name.length - 3)
                val kind = app.ifaceKind(ifn)
                if (kind == "ether" || kind == "wifi") {
                    best = ifn
                    break
                }
            }
        }
        // title: "┐192.168.1.5┌" after the name; right: "┐sync┌┐en0┌"
        run {
            var x = 2 + tagWidth(arrayOf(Seg("net", plain)))
            val ip = if (best.isNotEmpty() && privacy == 0) app.info.get(fit("addr.$best", 64)) ?: "" else ""
            x += tag1(s, r, x, 0, col, ip, titleSt(), false)
            var end = r.w - 1
            if (privacy < 2) end = maxOf(0, end - tagR1(s, r, end, 0, col, best, titleSt(), false))
            val syncSt = if (app.netSync) titleSt() else inactive()
            if (end > x + 8) tagR(s, r, end, 0, col, arrayOf(Seg("s", hiSt()), Seg("ync", syncSt)), false)
        }
        run {
            var tsRx: Double? = null
            var tsTx: Double? = null
            for (name in d.names) {
                if (!name.startsWith("n.") || name.length < 6) continue
                val isRx = name.endsWith(".rx")
                if (!isRx && !name.endsWith(".tx")) continue
                if (app.ifaceKind(name.substring(2, name.length - 3)) != "tailscale") continue
                val v = (d.get(name) ?: 0.0) * 1024
                if (isRx) tsRx = (tsRx ?: 0.0) + v else tsTx = (tsTx ?: 0.0) + v
            }
            if (tsRx != null || tsTx != null) {
                val t = fit(Tui.vpnLabel() + " " + S_DN + rateStr(tsRx ?: 0.0) + " " + S_UP + rateStr(tsTx ?: 0.0), 80)
                if (!bare) tagR1(s, r, r.w - 1, r.h - 1, col, t, gtext(), true)
            }
        }
        val der = app.derive(app.dir)
        val zoomed = app.zoomed()
        val rxSrc = pick(app, app.hRx, app.z.rx)
        val txSrc = pick(app, app.hTx, app.z.tx)
        // rates box on the right when there is room, else two lines below
        val ibW = 27
        val side = inr.r.w >= ibW + 20 && inr.r.h >= 6
        val infoRows = if (side) 0 else minOf(2, maxOf(0, inr.r.h - 2))
        val gw = if (side) inr.r.w - ibW else inr.r.w
        val ghTotal = inr.r.h - infoRows
        val upH = (ghTotal + 1) / 2
        val dnH = ghTotal - upH
        val n = 2 * gw
        val rxMax = rxSrc.max(n)
        val txMax = txSrc.max(n)
        var rtop = niceRate(rxMax)
        var ttop = niceRate(txMax)
        if (app.netSync) {
            rtop = maxOf(rtop, ttop)
            ttop = rtop
        }
        inr.graphAt(0, 0, gw, upH, rxSrc, Graph.Opts(top = rtop, dir = Graph.Dir.up, grad = T().download))
        inr.graphAt(0, upH, gw, dnH, txSrc, Graph.Opts(top = ttop, dir = Graph.Dir.down, grad = T().upload))
        // scale labels: top-left and bottom-left
        if (gw > 8) {
            inr.text(0, 0, human(rtop, "", 24), gtext())
            if (dnH > 0) inr.text(0, ghTotal - 1, human(ttop, "", 24), gtext())
        }
        val rx = der.rx ?: 0.0
        val tx = der.tx ?: 0.0
        if (side) {
            val per = if (inr.r.h >= 10) 3 else if (inr.r.h >= 8) 2 else 1
            val gap = if (inr.r.h >= 2 * per + 3) 1 else 0
            val bh = 2 * per + gap + 2
            val br = Rect(inr.r.x + gw, inr.r.y + maxOf(0, inr.r.h - bh) / 2, ibW, minOf(bh, inr.r.h))
            frame(s, br, T().divLine)
            tag1(s, br, 2, 0, T().divLine, "download", titleSt(), false)
            tag1(s, br, 2, br.h - 1, T().divLine, "upload", titleSt(), true)
            val g = Reg(s, br).sub(1, 1, br.w - 2, maxOf(0, br.h - 2))
            netInfo(g, 0, per, S_DN, T().download.e, rx, rxMax, rxTot, zoomed)
            netInfo(g, per + gap, per, S_UP, T().upload.e, tx, txMax, txTot, zoomed)
        } else if (infoRows > 0) {
            val y0 = ghTotal
            inr.text(0, y0, fit(S_DN_SP + rateStr(rx) + "  " + S_UP_SP + rateStr(tx), 96), plain)
            if (infoRows > 1) {
                val t2 = if (rxTot != null) fit("Total " + S_DN_SP + mib(rxTot, 24) + " " + S_UP_SP + mib(txTot ?: 0.0, 24), 96)
                else fit("Top " + S_DN_SP + rateStr(rxMax) + " " + S_UP_SP + rateStr(txMax), 96)
                inr.text(0, y0 + 1, t2, plain)
            }
        }
    }

    private fun netInfo(g: Reg, y: Int, rows: Int, arrow: String, col: Ink, now: Double, top: Double, total: Double?, zoomed: Boolean) {
        if (rows == 0 || y >= g.r.h) return
        g.text(0, y, arrow, st(col))
        g.text(2, y, fit(rateStr(now) + " (" + mbps(now) + ")", 64), plain)
        if (rows > 1 && y + 1 < g.r.h) {
            g.text(0, y + 1, arrow, st(col))
            g.text(2, y + 1, if (zoomed) "Peak:" else "Top:", plain)
            g.textR(g.r.w, y + 1, rateStr(top), plain)
        }
        if (rows > 2 && y + 2 < g.r.h && total != null) {
            g.text(0, y + 2, arrow, st(col))
            g.text(2, y + 2, "Total:", plain)
            g.textR(g.r.w, y + 2, mib(total, 24), plain)
        }
    }
}

/** std.math.clamp: NaN gives `hi` (Zig's @min returns the non-NaN operand). */
fun zclamp(v: Double, lo: Double, hi: Double): Double = if (v.isNaN()) maxOf(lo, hi) else maxOf(lo, minOf(v, hi))
