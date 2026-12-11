package vitals

// graph.zig: braille graphs and gradient meters. A braille cell holds 2x4
// dots, so a graph of w x h cells shows 2w samples at 4h levels.

/** A graph source: the i-th of the last n samples (0 = oldest); NaN = missing (Zig's null). */
fun interface GSrc {
    fun at(n: Int, i: Int): Float
}

/** 10^e as Zig's std.math.pow(f64, 10, e) computes it for an integral e (repeated squaring of frexp(10) = 0.625 * 2^4, then scalbn). */
fun pow10(e: Int): Double {
    var a1 = 1.0
    var ae = 0
    var xe = 4
    var x1 = 0.625
    var i = if (e < 0) -e.toLong() else e.toLong()
    while (i != 0L) {
        if (xe < -(1 shl 12) || (1 shl 12) < xe) {
            ae += xe
            break
        }
        if (i and 1L == 1L) {
            a1 *= x1
            ae += xe
        }
        x1 *= x1
        xe = xe shl 1
        if (x1 < 0.5) {
            x1 += x1
            xe -= 1
        }
        i = i shr 1
    }
    if (e < 0) {
        a1 = 1.0 / a1
        ae = -ae
    }
    return scalbn(a1, ae)
}

/** x * 2^n (exact unless the result is subnormal or overflows). */
fun scalbn(x: Double, n: Int): Double {
    var v = x
    var k = n
    while (k > 1000) { v *= 2.0.let { var p = 1.0; repeat(1000) { p *= it }; p }; k -= 1000 }
    while (k < -1000) { v *= 0.5.let { var p = 1.0; repeat(1000) { p *= it }; p }; k += 1000 }
    if (k >= 0) {
        return v * Double.fromBits((1023L + k) shl 52)
    }
    if (k >= -1022) return v * Double.fromBits((1023L + k) shl 52)
    return v * Double.fromBits(1L shl 52) * Double.fromBits((1023L + k + 52) shl 52)
}

object Graph {
    enum class Dir { up, down }
    enum class ColorBy { height, value }

    /** A three-stop colour gradient (start -> mid -> end), as in btop themes. */
    class Grad(val s: Ink, val m: Ink, val e: Ink) {
        /** Colour at frac (0..1), quantized to 1/200 steps. */
        fun at(fracIn: Double): Ink {
            val f = zround(fracIn.coerceIn(0.0, 1.0) * 200) / 200
            val a = if (f < 0.5) s else m
            val b = if (f < 0.5) m else e
            val k = if (f < 0.5) f * 2 else (f - 0.5) * 2
            return Ink.rgb(mix(a.r8(), b.r8(), k), mix(a.g8(), b.g8(), k), mix(a.b8(), b.b8(), k))
        }

        private fun mix(a: Int, b: Int, k: Double): Int {
            val v = a.toDouble() + (b.toDouble() - a.toDouble()) * k
            return zround(v.coerceIn(0.0, 255.0)).toInt()
        }
    }

    /** btop's default cpu gradient: green -> yellow -> red. */
    val defaultGrad = Grad(Ink.rgb(0x77, 0xca, 0x9b), Ink.rgb(0xcb, 0xc0, 0x6c), Ink.rgb(0xdc, 0x4c, 0x4c))

    fun gradient(frac: Double): Ink = defaultGrad.at(frac)

    /** Background of graph areas (opt-in): a dim grey. */
    val bg = Ink.rgb(0x24, 0x26, 0x2b)
    /** Unfilled meter cells (btop's default meter_bg). */
    val meterBg = Ink.rgb(0x40, 0x40, 0x40)

    private val upLeft = intArrayOf(6, 2, 1, 0)
    private val upRight = intArrayOf(7, 5, 4, 3)

    /** Braille cell with the bottom `l` dots of the left column and `r` of the right one filled (up), or the top ones (down). */
    fun cell(l: Int, r: Int, dir: Dir): Int {
        var bits = 0
        for (k in 0 until minOf(l, 4)) bits = bits or (1 shl (if (dir == Dir.up) upLeft[k] else upLeft[3 - k]))
        for (k in 0 until minOf(r, 4)) bits = bits or (1 shl (if (dir == Dir.up) upRight[k] else upRight[3 - k]))
        return 0x2800 + bits
    }

    /** Dots (0 .. 4h) for value v on a scale of `top`; any positive value shows. NaN = missing. */
    fun level(x: Float, top: Double, h: Int): Int {
        if (!(top > 0) || !(x > 0)) return 0
        val dots = (h * 4).toDouble()
        val lv = zround((x.toDouble() / top).coerceIn(0.0, 1.0) * dots).toInt()
        return maxOf(lv, 1)
    }

    class Opts(
        val top: Double = 100.0,
        val dir: Dir = Dir.up,
        /** height: each row takes the gradient at its height; value: each column at its value. */
        val color: ColorBy = ColorBy.height,
        val grad: Grad = defaultGrad,
        /** Fill empty cells with the dim background. */
        val background: Boolean = false,
        /** Draw empty columns of a one-row graph as a dim baseline. */
        val baseline: Ink? = null,
    )

    val defaultOpts = Opts()

    /** Draw the last 2w samples of `src` into the w x h cells at (x, y). */
    fun draw(s: Screen, x: Int, y: Int, w: Int, h: Int, src: GSrc, o: Opts) {
        if (w == 0 || h == 0) return
        val n = 2 * w
        val bgSt = Style.of(bg = if (o.background) bg else Ink.none)
        for (cx in 0 until w) {
            val vl = src.at(n, 2 * cx)
            val vr = src.at(n, 2 * cx + 1)
            val ll = level(vl, o.top, h)
            val lr = level(vr, o.top, h)
            val vmax = maxOf(if (vl.isNaN()) 0.0 else vl.toDouble(), if (vr.isNaN()) 0.0 else vr.toDouble())
            for (r in 0 until h) {
                val base = if (o.dir == Dir.up) (h - 1 - r) * 4 else r * 4
                val fl = minOf(4, maxOf(0, ll - base))
                val fr = minOf(4, maxOf(0, lr - base))
                if (fl == 0 && fr == 0) {
                    val baseRow = if (o.dir == Dir.up) r == h - 1 else r == 0
                    val bl = o.baseline
                    if (bl != null && baseRow) {
                        s.put(x + cx, y + r, cell(1, 1, o.dir), Style.of(fg = bl))
                        continue
                    }
                    s.put(x + cx, y + r, ' '.code, bgSt)
                    continue
                }
                val frac = when (o.color) {
                    ColorBy.height -> (if (o.dir == Dir.up) h - r else r + 1).toDouble() / h.toDouble()
                    ColorBy.value -> if (o.top > 0) vmax / o.top else 0.0
                }
                s.put(x + cx, y + r, cell(fl, fr, o.dir), bgSt.withFg(o.grad.at(frac)))
            }
        }
    }

    class MeterOpts(
        val grad: Grad = defaultGrad,
        val empty: Ink = meterBg,
        /** Colour along the length end -> start (battery: full is the good end). */
        val reverse: Boolean = false,
    )

    val defaultMeter = MeterOpts()

    /** A one-row gradient meter of w cells for pct (0..100). */
    fun meter(s: Screen, x: Int, y: Int, w: Int, pct: Double?, o: MeterOpts) {
        if (pct == null) {
            s.repeat(x, y, 0x25A0, w, Style.of(fg = o.empty))
            return
        }
        val fw = w.toDouble()
        val n = zround(pct.coerceIn(0.0, 100.0) / 100 * fw).toInt()
        for (i in 0 until w) {
            val pos = (i.toDouble() + 1) / fw
            if (i < n) {
                s.put(x + i, y, 0x25A0, Style.of(fg = o.grad.at(if (o.reverse) 1 - pos + 1 / fw else pos)))
            } else s.put(x + i, y, 0x25A0, Style.of(fg = o.empty))
        }
    }

    /** Round a positive maximum up to 1, 2 or 5 x 10^k. */
    fun niceTop(max: Double): Double {
        if (!(max > 0)) return 1.0
        val e = kotlin.math.floor(kotlin.math.log10(max))
        val p = pow10(e.toInt())
        for (m in doubleArrayOf(1.0, 2.0, 5.0, 10.0)) if (m * p >= max * (1 - 1e-12)) return m * p
        return 10 * p
    }

    /** A slice of samples as a graph source (NaN = missing). */
    class Slice(val v: FloatArray, val len: Int = v.size) : GSrc {
        override fun at(n: Int, i: Int): Float {
            if (n > len) {
                if (i < n - len) return Float.NaN
                return at(len, i - (n - len))
            }
            return v[len - n + i]
        }
    }
}
