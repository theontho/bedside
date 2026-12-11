package vitals

// term.zig: a cell grid with front/back buffers; each frame writes only
// changed cells (cursor moves + SGR + UTF-8) in one write. Buffers are sized
// on resize only, so steady-state rendering does not allocate.
//
// Kotlin representation: an Ink is an Int (Zig's packed u26: v in bits
// 0..23, kind in 24..25) and a Style a Long (Zig's packed u64: fg bits
// 0..25, bg 26..51, bold 52, dim 53), both as inline value classes, so a
// cell is an Int code point plus a Long style in two parallel arrays.

enum class Color { default, red, green, yellow, blue, magenta, cyan, white }

@kotlin.jvm.JvmInline
value class Ink(val bits: Int) {
    val v: Int get() = bits and 0xffffff
    val kind: Int get() = (bits ushr 24) and 3
    fun r8(): Int = (bits ushr 16) and 0xff
    fun g8(): Int = (bits ushr 8) and 0xff
    fun b8(): Int = bits and 0xff

    companion object {
        const val DEFAULT = 0
        const val ANSI = 1
        const val X256 = 2
        const val RGB = 3
        val none = Ink(0)
        fun ansi(col: Color): Ink = if (col == Color.default) none else Ink((ANSI shl 24) or col.ordinal)
        fun idx(i: Int): Ink = Ink((X256 shl 24) or (i and 0xff))
        fun rgb(r: Int, g: Int, b: Int): Ink = Ink((RGB shl 24) or ((r and 0xff) shl 16) or ((g and 0xff) shl 8) or (b and 0xff))
    }
}

@kotlin.jvm.JvmInline
value class Style(val bits: Long) {
    val fg: Ink get() = Ink((bits and 0x3ffffffL).toInt())
    val bg: Ink get() = Ink(((bits ushr 26) and 0x3ffffffL).toInt())
    val bold: Boolean get() = (bits ushr 52) and 1L != 0L
    val dim: Boolean get() = (bits ushr 53) and 1L != 0L
    fun withFg(k: Ink): Style = Style((bits and 0x3ffffffL.inv()) or (k.bits.toLong() and 0x3ffffffL))
    fun withBg(k: Ink): Style = Style((bits and (0x3ffffffL shl 26).inv()) or ((k.bits.toLong() and 0x3ffffffL) shl 26))
    fun withBold(b: Boolean): Style = Style(if (b) bits or (1L shl 52) else bits and (1L shl 52).inv())
    fun withDim(b: Boolean): Style = Style(if (b) bits or (1L shl 53) else bits and (1L shl 53).inv())

    companion object {
        val plain = Style(0)
        val dim_ = Style(1L shl 53)
        val bold_ = Style(1L shl 52)
        fun of(fg: Ink = Ink.none, bg: Ink = Ink.none, bold: Boolean = false, dim: Boolean = false): Style =
            Style((fg.bits.toLong() and 0x3ffffffL) or ((bg.bits.toLong() and 0x3ffffffL) shl 26) or
                (if (bold) 1L shl 52 else 0L) or (if (dim) 1L shl 53 else 0L))
        fun fgc(col: Color): Style = of(fg = Ink.ansi(col))
        fun ink(k: Ink): Style = of(fg = k)
    }
}

/** How RGB inks are written: 24-bit SGR when COLORTERM says so, else the 256-colour cube. */
enum class ColorMode { truecolor, x256 }

object Term {
    var colorMode = ColorMode.x256

    fun detectColorMode(): ColorMode {
        val ct = Os.getenv("COLORTERM") ?: return ColorMode.x256
        if (ct == "truecolor" || ct == "24bit") return ColorMode.truecolor
        return ColorMode.x256
    }

    private fun qf(x: Int): Int = if (x < 48) 0 else if (x < 115) 1 else (x - 35) / 40
    private fun qlvl(i: Int): Int = if (i == 0) 0 else 55 + i * 40
    private fun d3(ar: Int, ag: Int, ab: Int, br: Int, bg: Int, bb: Int): Int =
        (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb)

    /** Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp). */
    fun to256(r: Int, g: Int, b: Int): Int {
        val qr = qf(r)
        val qg = qf(g)
        val qb = qf(b)
        val cube = 16 + 36 * qr + 6 * qg + qb
        val avg = floorDiv((r + g + b).toLong(), 3L).toInt()
        val gi = if (avg > 238) 23 else maxOf(0, floorDiv((avg - 3).toLong(), 10L).toInt())
        val gv = 8 + gi * 10
        val dc = d3(r, g, b, qlvl(qr), qlvl(qg), qlvl(qb))
        val dg = d3(r, g, b, gv, gv, gv)
        return if (dg < dc) 232 + gi else cube
    }

    /** Mouse reporting: presses and releases (1000), drags (1002), SGR coordinates (1006). */
    const val mouseOn = "\u001b[?1000h\u001b[?1002h\u001b[?1006h"
    const val mouseOff = "\u001b[?1006l\u001b[?1002l\u001b[?1000l"
    const val screenOn = "\u001b[?1049h\u001b[?25l"
    const val screenOff = "\u001b[0m\u001b[?25h\u001b[?1049l"
}

/** std.unicode.utf8ByteSequenceLength (0 = error). */
fun utf8SeqLen(b: Int): Int = when {
    b < 0x80 -> 1
    b and 0xE0 == 0xC0 -> 2
    b and 0xF0 == 0xE0 -> 3
    b and 0xF8 == 0xF0 -> 4
    else -> 0
}

/** std.unicode.utf8Decode of s[i until i+n] (n from utf8SeqLen): the code point, or -1 when invalid (bad continuation, overlong, surrogate, > 0x10FFFF). */
fun utf8DecodeAt(s: String, i: Int, n: Int): Int {
    val b0 = s.byteAt(i)
    when (n) {
        1 -> return b0
        2 -> {
            val b1 = s.byteAt(i + 1)
            if (b1 and 0xC0 != 0x80) return -1
            val cp = ((b0 and 0x1F) shl 6) or (b1 and 0x3F)
            if (cp < 0x80) return -1
            return cp
        }
        3 -> {
            val b1 = s.byteAt(i + 1)
            val b2 = s.byteAt(i + 2)
            if (b1 and 0xC0 != 0x80 || b2 and 0xC0 != 0x80) return -1
            val cp = ((b0 and 0x0F) shl 12) or ((b1 and 0x3F) shl 6) or (b2 and 0x3F)
            if (cp < 0x800) return -1
            if (cp in 0xD800..0xDFFF) return -1
            return cp
        }
        4 -> {
            val b1 = s.byteAt(i + 1)
            val b2 = s.byteAt(i + 2)
            val b3 = s.byteAt(i + 3)
            if (b1 and 0xC0 != 0x80 || b2 and 0xC0 != 0x80 || b3 and 0xC0 != 0x80) return -1
            val cp = ((b0 and 0x07) shl 18) or ((b1 and 0x3F) shl 12) or ((b2 and 0x3F) shl 6) or (b3 and 0x3F)
            if (cp < 0x10000 || cp > 0x10FFFF) return -1
            return cp
        }
    }
    return -1
}

/** UTF-8 byte string of one code point (std.unicode.utf8Encode; surrogates and > 0x10FFFF give "?"). */
fun cpStr(cp: Int): String {
    val b = ByteArray(4)
    val n = utf8Encode(cp, b, 0)
    return bs(b, 0, n)
}

/** utf8Encode into b at p; returns bytes written (a surrogate or out-of-range code point writes '?'). */
fun utf8Encode(cp: Int, b: ByteArray, p: Int): Int {
    if (cp < 0x80 && cp >= 0) { b[p] = cp.toByte(); return 1 }
    if (cp < 0x800 && cp >= 0) {
        b[p] = (0xC0 or (cp shr 6)).toByte()
        b[p + 1] = (0x80 or (cp and 0x3F)).toByte()
        return 2
    }
    if (cp < 0x10000 && cp >= 0) {
        if (cp in 0xD800..0xDFFF) { b[p] = '?'.code.toByte(); return 1 }
        b[p] = (0xE0 or (cp shr 12)).toByte()
        b[p + 1] = (0x80 or ((cp shr 6) and 0x3F)).toByte()
        b[p + 2] = (0x80 or (cp and 0x3F)).toByte()
        return 3
    }
    if (cp < 0x110000 && cp >= 0) {
        b[p] = (0xF0 or (cp shr 18)).toByte()
        b[p + 1] = (0x80 or ((cp shr 12) and 0x3F)).toByte()
        b[p + 2] = (0x80 or ((cp shr 6) and 0x3F)).toByte()
        b[p + 3] = (0x80 or (cp and 0x3F)).toByte()
        return 4
    }
    b[p] = '?'.code.toByte()
    return 1
}

class Screen {
    var w = 0
    var h = 0
    /** back buffer: code points and styles (Style.bits) */
    var ch = IntArray(0)
    var st = LongArray(0)
    private var fch = IntArray(0)
    private var fst = LongArray(0)
    var out = ByteArray(0)
    var full = true
    /** Writes that fell outside the screen (clipped); layout tests expect 0. */
    var clipped = 0
    /** Where flush writes (fd 1; tests replace it). */
    var sink: (ByteArray, Int) -> Unit = { b, n -> Os.writeFd(1, b, 0, n) }

    fun resize(w: Int, h: Int) {
        if (w == this.w && h == this.h) return
        ch = IntArray(w * h)
        st = LongArray(w * h)
        fch = IntArray(w * h)
        fst = LongArray(w * h)
        out = ByteArray(w * h * (12 + MAX_SGR + 4) + 64)
        this.w = w
        this.h = h
        full = true
    }

    /** A grid that is drawn into but never flushed (the host view's tall page). */
    fun resizeGrid(w: Int, h: Int) {
        if (w == this.w && h == this.h) return
        ch = IntArray(w * h)
        st = LongArray(w * h)
        this.w = w
        this.h = h
    }

    fun clear() {
        ch.fill(' '.code)
        st.fill(0L)
    }

    fun put(x: Int, y: Int, c: Int, s: Style) {
        if (x < 0 || y < 0 || x >= w || y >= h) {
            clipped++
            return
        }
        val i = y * w + x
        ch[i] = c
        st[i] = s.bits
    }

    /** Write text at (x, y), clipped at `maxw` cells; returns cells used. Invalid UTF-8: each bad byte is U+FFFD. */
    fun text(x: Int, y: Int, str: String, s: Style, maxw: Int): Int {
        var n = 0
        var i = 0
        val len = str.length
        while (i < len) {
            if (n >= maxw) break
            var cp = 0xFFFD
            var l = 1
            val sl = utf8SeqLen(str.byteAt(i))
            if (sl > 0 && i + sl <= len) {
                val d = utf8DecodeAt(str, i, sl)
                if (d >= 0) { cp = d; l = sl }
            }
            put(x + n, y, cp, s)
            n++
            i += l
        }
        return n
    }

    fun repeat(x: Int, y: Int, c: Int, n: Int, s: Style) {
        for (i in 0 until n) put(x + i, y, c, s)
    }

    /** Emit changed cells and swap. Returns bytes written. */
    fun flush(): Int {
        var p = 0
        val o = out
        if (full) p = putAscii(o, p, "\u001b[0m\u001b[2J")
        var curSt = 0L
        var haveSt = false
        var cx = -1
        var cy = -1
        for (y in 0 until h) {
            for (x in 0 until w) {
                val i = y * w + x
                val bc = ch[i]
                val bst = st[i]
                if (!full && bc == fch[i] && bst == fst[i]) continue
                if (cy != y || cx != x) {
                    o[p++] = 0x1b
                    o[p++] = '['.code.toByte()
                    p = putInt(o, p, y + 1)
                    o[p++] = ';'.code.toByte()
                    p = putInt(o, p, x + 1)
                    o[p++] = 'H'.code.toByte()
                }
                if (!haveSt || curSt != bst) {
                    p = sgr(o, p, Style(bst))
                    curSt = bst
                    haveSt = true
                }
                p += utf8Encode(bc, o, p)
                cx = x + 1
                cy = y
            }
        }
        if (p > 0) {
            p = putAscii(o, p, "\u001b[0m")
            sink(o, p)
        }
        ch.copyInto(fch)
        st.copyInto(fst)
        full = false
        return p
    }

    companion object {
        /** Longest SGR sequence: "\x1b[0;1;2;38;2;255;255;255;48;2;255;255;255m". */
        const val MAX_SGR = 48

        fun putAscii(o: ByteArray, p0: Int, s: String): Int {
            var p = p0
            for (c in s) o[p++] = c.code.toByte()
            return p
        }

        fun putInt(o: ByteArray, p0: Int, v: Int): Int {
            var p = p0
            if (v >= 100000) return putAscii(o, p, v.toString())
            if (v >= 10000) o[p++] = ('0'.code + v / 10000).toByte()
            if (v >= 1000) o[p++] = ('0'.code + v / 1000 % 10).toByte()
            if (v >= 100) o[p++] = ('0'.code + v / 100 % 10).toByte()
            if (v >= 10) o[p++] = ('0'.code + v / 10 % 10).toByte()
            o[p++] = ('0'.code + v % 10).toByte()
            return p
        }

        private val fgs = arrayOf("", ";31", ";32", ";33", ";34", ";35", ";36", ";37")
        private val bgs = arrayOf("", ";41", ";42", ";43", ";44", ";45", ";46", ";47")

        private fun inkSgr(o: ByteArray, p0: Int, ink: Ink, bg: Boolean): Int {
            var p = p0
            when (ink.kind) {
                Ink.ANSI -> p = putAscii(o, p, (if (bg) bgs else fgs)[ink.v and 7])
                Ink.X256 -> {
                    p = putAscii(o, p, if (bg) ";48;5;" else ";38;5;")
                    p = putInt(o, p, ink.v and 0xff)
                }
                Ink.RGB -> {
                    if (Term.colorMode == ColorMode.truecolor) {
                        p = putAscii(o, p, if (bg) ";48;2;" else ";38;2;")
                        p = putInt(o, p, ink.r8())
                        o[p++] = ';'.code.toByte()
                        p = putInt(o, p, ink.g8())
                        o[p++] = ';'.code.toByte()
                        p = putInt(o, p, ink.b8())
                    } else {
                        p = putAscii(o, p, if (bg) ";48;5;" else ";38;5;")
                        p = putInt(o, p, Term.to256(ink.r8(), ink.g8(), ink.b8()))
                    }
                }
            }
            return p
        }

        fun sgr(o: ByteArray, p0: Int, st: Style): Int {
            var p = putAscii(o, p0, "\u001b[0")
            if (st.bold) p = putAscii(o, p, ";1")
            if (st.dim) p = putAscii(o, p, ";2")
            p = inkSgr(o, p, st.fg, false)
            p = inkSgr(o, p, st.bg, true)
            o[p++] = 'm'.code.toByte()
            return p
        }

        fun sgrStr(st: Style): String {
            val b = ByteArray(64)
            return bs(b, 0, sgr(b, 0, st))
        }
    }
}
