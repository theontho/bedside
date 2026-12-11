package vitals

// tui.zig, part 1: helpers and the data model (the App is in TuiApp.kt,
// keys and the main loop in TuiMain.kt).

/** A value lookup by series name (Zig's `look: anytype` with get). */
fun interface Look {
    fun get(name: String): Double?
}

/** The action of a click target, packed in an Int (Zig's Act union); NO_ACT = none. */
object Act {
    const val NONE = -1
    private const val KEY = 0
    private const val HOST = 1
    private const val NAV = 2
    const val PROCS = 3 shl 24
    fun key(c: Int): Int = (KEY shl 24) or (c and 0xff)
    fun key(c: Char): Int = key(c.code)
    fun host(i: Int): Int = (HOST shl 24) or (i and 0xffffff)
    fun nav(n: Tui.Nav): Int = (NAV shl 24) or n.ordinal
    fun kind(a: Int): Int = a ushr 24
    fun value(a: Int): Int = a and 0xffffff
    fun isKey(a: Int) = a >= 0 && kind(a) == KEY
    fun isHost(a: Int) = a >= 0 && kind(a) == HOST
    fun isNav(a: Int) = a >= 0 && kind(a) == NAV
}

/** `s` if it fits Zig's fixed buffer of `cap` bytes, else `fallback` (bufPrint ... catch fallback). */
fun fit(s: String, cap: Int, fallback: String = ""): String = if (s.length <= cap) s else fallback

object Tui {
    const val HIST = 600
    val blocks = intArrayOf(' '.code, 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588)

    fun pctColor(p: Double?): Style {
        val v = p ?: return Style.dim_
        if (v >= 85) return Style.fgc(Color.red)
        if (v >= 60) return Style.fgc(Color.yellow)
        return Style.fgc(Color.green)
    }

    private val units = arrayOf("B", "K", "M", "G", "T")

    /** Compact binary size: 7.1G, 512M, 660B. (Zig's buffers are always large enough here except for absurd values; `cap` is the caller's buffer.) */
    fun human(nIn: Double, suffix: String, cap: Int = 16): String {
        var n = nIn
        for (i in units.indices) {
            if (kotlin.math.abs(n) < 1000 || i == units.size - 1) {
                val s = if (i == 0) zfmt(n, 0) + "B" + suffix
                else if (kotlin.math.abs(n) < 100) zfmt(n, 1) + units[i] + suffix
                else zfmt(n, 0) + units[i] + suffix
                return fit(s, cap, "?")
            }
            n /= 1024
        }
        return "?"
    }

    fun wattsStr(w: Double, cap: Int = 16): String =
        fit(if (w < 10) zfmt(w, 1) + "W" else zfmt(w, 0) + "W", cap, "?")

    /** std.unicode.utf8CountCodepoints, or the byte length for invalid UTF-8. */
    fun ulen(s: String): Int {
        var n = 0
        var i = 0
        val len = s.length
        while (i < len) {
            val b = s[i].code
            if (b < 0x80) { i++; n++; continue }
            val sl = utf8SeqLen(b)
            if (sl == 0 || i + sl > len || utf8DecodeAt(s, i, sl) < 0) return len
            i += sl
            n++
        }
        return n
    }

    /** Bytes kept of a status line message. */
    const val STATUS_MAX = 512

    /** The first `n` code points of `s` (never splitting a sequence; invalid bytes count as one). */
    fun ucut(s: String, n: Int): String {
        var k = 0
        var i = 0
        while (i < s.length && k < n) {
            var l = utf8SeqLen(s.byteAt(i))
            if (l == 0) l = 1
            if (i + l > s.length) break
            i += l
            k++
        }
        return if (i == s.length) s else s.substring(0, i)
    }

    /** Per-series history for the btop view (cores, memory parts, disk busy, temps, GPU memory). */
    class Tracks {
        val names = ArrayList<String>()
        val hist = ArrayList<Hist>()
        val z = ArrayList<FloatArray>()
        val map = HashMap<String, Int>()

        fun clear() {
            names.clear()
            hist.clear()
            z.clear()
            map.clear()
        }

        /** Add tracks for wanted names new in the directory. */
        fun sync(list: Array<String>) {
            for (name in list) {
                if (!wanted(name) || map.containsKey(name)) continue
                names.add(name)
                hist.add(Hist())
                z.add(EMPTY_F)
                map[name] = names.size - 1
            }
        }

        fun push(look: Look) {
            for (i in names.indices) hist[i].push(look.get(names[i]))
        }

        fun find(name: String): Int? = map[name]

        companion object {
            private fun isDigit(c: Char) = c in '0'..'9'
            fun wanted(name: String): Boolean {
                if (name.startsWith("c.") && name.length > 2 && isDigit(name[2])) return true
                if (name.startsWith("d.") && name.endsWith(".u")) return true
                if (name.startsWith("t.c.") || name == "t.cpu") return true
                if (name.length > 2 && (name[0] == 'g' || name[0] == 'm') && isDigit(name[1]) && name.endsWith(".t")) return true
                if (name.length > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && isDigit(name[1]) &&
                    (name.endsWith(".mem") || name.endsWith(".vram") || name.endsWith(".gtt"))) return true
                return name in fixedTracks
            }
            private val fixedTracks = setOf("mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "zram.mem", "swap.used")
        }
    }

    val EMPTY_F = FloatArray(0)

    /** A live ring of HIST samples (NaN = missing). */
    class Hist : GSrc {
        var v = FloatArray(HIST)
        var head = 0
        var len = 0

        fun push(x: Double?) {
            v[head] = x?.toFloat() ?: Float.NaN
            head = (head + 1) % HIST
            len = minOf(len + 1, HIST)
        }

        fun clear() {
            len = 0
            head = 0
        }

        fun copy(): Hist {
            val h = Hist()
            v.copyInto(h.v)
            h.head = head
            h.len = len
            return h
        }

        /** i-th of the last n values (0 = oldest); NaN if missing. */
        override fun at(n: Int, i: Int): Float {
            if (n > len) {
                val pad = n - len
                if (i < pad) return Float.NaN
                return at(len, i - pad)
            }
            val idx = (head + HIST - n + i) % HIST
            return v[idx]
        }

        fun max(n: Int): Float {
            var m = 0f
            val k = minOf(n, len)
            for (i in 0 until k) {
                val x = at(k, i)
                if (!x.isNaN()) m = maxOf(m, x)
            }
            return m
        }
    }

    const val MAX_GPUS = 4

    /** Name -> index for the current series directory. */
    class Dir : Look {
        var names: Array<String> = emptyArray()
        var scales = LongArray(0)
        var vals = LongArray(0)
        var map = HashMap<String, Int>()

        fun reset(n: Int) {
            names = Array(n) { "" }
            scales = LongArray(n)
            vals = LongArray(n) { MISSING }
            map = HashMap(n * 2 + 1)
        }

        /** Keep only the first `n` entries (a directory frame cut short). */
        fun keep(n: Int) {
            names = names.copyOf(n).requireNoNulls()
            scales = scales.copyOf(n)
            vals = vals.copyOf(n)
        }

        fun set(i: Int, name: String, scale: Long) {
            names[i] = name
            scales[i] = if (scale == 0L) 1 else scale
            map[name] = i
        }

        override fun get(name: String): Double? {
            val i = map[name] ?: return null
            val v = vals[i]
            if (v == MISSING) return null
            return v.toDouble() / scales[i].toDouble()
        }
    }

    /** Info text from the daemon or local collector (key=value lines), at most 8192 bytes. */
    class Info {
        var text = ""
        val len: Int get() = text.length

        fun set(t: String) {
            text = if (t.length > 8192) t.substring(0, 8192) else t
        }

        fun get(key: String): String? {
            val t = text
            var pos = 0
            val n = t.length
            while (pos <= n) {
                var e = t.indexOf('\n', pos)
                if (e < 0) e = n
                val eq = t.indexOf('=', pos)
                if (eq in pos until e && eq - pos == key.length && t.regionMatches(pos, key, 0, key.length)) return t.substring(eq + 1, e)
                pos = e + 1
            }
            return null
        }

        fun num(key: String): Double? {
            val v = parseF64(get(key) ?: return null) ?: return null
            return if (v.isFinite()) v else null
        }

        /** The lines (std.mem.splitScalar over the text). */
        fun lines(): List<String> = text.split('\n')

        fun copyFrom(o: Info) { text = o.text }
    }

    /** Derived values used by panels and graphs. */
    class Derived {
        var cpu: Double? = null
        val gpu = arrayOfNulls<Double>(MAX_GPUS)
        var watts: Double? = null
        var ram: Double? = null
        var rx: Double? = null
        var tx: Double? = null
    }

    class PowerPart(val label: String, val w: Double?, val limit: Double? = null)

    class Power {
        var total: Double? = null
        var label = ""
        val parts = ArrayList<PowerPart>(8)
        val n: Int get() = parts.size
        var note = ""
        fun add(label: String, w: Double?, limit: Double?) {
            if (parts.size < 8) parts.add(PowerPart(label, w, limit))
        }
    }

    enum class GpuKind { nvidia, amd, apple }

    /** prefix: at most 8 bytes (Zig's [8]u8). */
    class GpuDesc(val prefix: String, val kind: GpuKind, val name: String)

    enum class UiStyle { classic, btop }
    enum class Mode { live, h1, d1, w1, mo1 }

    val MODE_SPAN = longArrayOf(0, 3600, 86400, 7 * 86400L, 30 * 86400L)
    val modeName = arrayOf("live", "1h", "1d", "1w", "1mo")

    /** `--zoom N` as a mode; null when N names none. */
    fun zoomMode(n: Int): Mode? = if (n in 0 until Mode.entries.size) Mode.entries[n] else null

    data class LayoutKey(val w: Int = 0, val h: Int = 0, val host: Int = 0, val np: Int = 0, val ng: Int = 0, val style: Int = 0)

    fun sum(h: IntArray, n: Int): Int {
        var t = 0
        for (i in 0 until n) t += h[i]
        return t
    }

    fun twoColHeight(h: IntArray, n: Int): Int {
        var hl = 0
        var hr = 0
        for (i in 0 until n) if (hl <= hr) hl += h[i] else hr += h[i]
        return maxOf(hl, hr)
    }

    /** Sticky panel layout (see tui.zig Layout). measure(gh, heights) fills heights and returns the panel count. */
    class Layout {
        var valid = false
        var key = LayoutKey()
        var gh = 0
        val side = IntArray(16)

        fun plan(key: LayoutKey, rows: Int, ncol: Int, measure: (Int, IntArray) -> Int, heights: IntArray): Int {
            if (valid && this.key == key) {
                var gh = this.gh
                while (true) {
                    val np = measure(gh, heights)
                    if (np != key.np) break
                    if (body(heights, np, ncol) + 2 <= rows) {
                        this.gh = gh
                        return np
                    }
                    if (gh == 0) break
                    gh -= 1
                }
            }
            var gh = (rows / 3).coerceIn(8, 30)
            var np: Int
            while (true) {
                np = measure(gh, heights)
                val b = if (ncol == 1) sum(heights, np) else twoColHeight(heights, np)
                if (b + 2 <= rows || gh == 0) break
                gh -= 1
            }
            var hl = 0
            var hr = 0
            for (i in 0 until np) {
                val x = heights[i]
                if (ncol == 1 || hl <= hr) {
                    side[i] = 0
                    hl += x
                } else {
                    side[i] = 1
                    hr += x
                }
            }
            this.gh = gh
            this.key = key
            valid = true
            return np
        }

        private fun body(h: IntArray, n: Int, ncol: Int): Int {
            var t0 = 0
            var t1 = 0
            for (i in 0 until n) if (ncol == 1 || side[i] == 0) t0 += h[i] else t1 += h[i]
            return maxOf(t0, t1)
        }
    }

    /** Scrolling that keys, the wheel, swipes and the "more" counts share. */
    enum class Nav { up, down, page_up, page_down, home, end }

    class Hit(var x: Int, var y: Int, var w: Int, var h: Int, var act: Int)

    /** The clickable areas of the last frame, in screen cells. */
    class Hits {
        val items = Array(MAX) { Hit(0, 0, 0, 0, 0) }
        var n = 0
        var dy = 0
        var clipH = Int.MAX_VALUE

        fun clear() {
            n = 0
            dy = 0
            clipH = Int.MAX_VALUE
        }

        /** Returns whether any of it is on screen. */
        fun add(x: Int, y: Int, w: Int, hh: Int, act: Int): Boolean {
            if (w == 0 || hh == 0 || n == MAX) return false
            val top = maxOf(y, dy)
            val bot = minOf(y + hh, satAddI(dy, clipH))
            if (bot <= top) return false
            val t = items[n]
            t.x = x; t.y = top - dy; t.w = w; t.h = bot - top; t.act = act
            n++
            return true
        }

        /** The topmost area at (x, y), or Act.NONE. */
        fun at(x: Int, y: Int): Int {
            var i = n
            while (i > 0) {
                i--
                val t = items[i]
                if (x >= t.x && x < t.x + t.w && y >= t.y && y < t.y + t.h) return t.act
            }
            return Act.NONE
        }

        fun has(act: Int): Boolean {
            for (i in 0 until n) if (items[i].act == act) return true
            return false
        }

        companion object {
            const val MAX = 320
        }
    }

    fun satAddI(a: Int, b: Int): Int {
        val r = a.toLong() + b
        return if (r > Int.MAX_VALUE) Int.MAX_VALUE else r.toInt()
    }

    /** A footer hint; with an action it is clickable. `join`: no " · " before it. */
    class Hint(val t: String, val act: Int = Act.NONE, val join: Boolean = false, val st: Style = Style.dim_)

    private val SEP = u8(" · ")

    /** Hints joined by " · " on row y; hints from `pin` on are kept in view. */
    fun hintLine(s: Screen, y: Int, w: Int, segs: List<Hint>, pin: Int, hits: Hits?) {
        if (y >= s.h || w == 0) return
        var total = 0
        var pinned = 0
        var any = false
        for (i in segs.indices) {
            val sg = segs[i]
            if (sg.t.isEmpty()) continue
            val n = ulen(sg.t) + (if (any && !sg.join) 3 else 0)
            total += n
            if (i >= pin) pinned += ulen(sg.t) + 3
            any = true
        }
        val split = total > w && pinned > 0 && pinned < w
        var x = 0
        var first = true
        var full = false
        for (i in segs.indices) {
            val sg = segs[i]
            if (sg.t.isEmpty()) continue
            if (split && i >= pin && x < w - pinned + 3) {
                x = w - pinned + 3
                first = true
                full = false
            }
            if (full) continue
            val lim = if (split && i < pin) w - pinned else w
            if (!first && !sg.join) {
                if (x + 3 >= lim) {
                    full = true
                    continue
                }
                x += s.text(x, y, SEP, Style.dim_, lim - x)
            }
            first = false
            if (x >= lim) {
                full = true
                continue
            }
            val n = s.text(x, y, sg.t, sg.st, lim - x)
            if (sg.act != Act.NONE && hits != null && n == ulen(sg.t)) hits.add(x, y, n, 1, sg.act)
            x += n
            if (n < ulen(sg.t)) full = true
        }
    }

    fun main(cfg: Config, hostArg: String?) = TuiMain.main(cfg, hostArg)

    // ---- the dump and option globals (set by main.zig's argument handling)

    var dumpSpec: String? = null
    var dumpZoom: Int = 0
    var dumpJobs = false
    /** --keys STR: keys applied before a --dump screenshot */
    var dumpKeys: String? = null
    /** --scroll N */
    var dumpScroll: Long = 0
    var noMouse = false
    var dumpAnsi = false
    var styleOverride: String? = null
    /** Screenshot privacy: 0 off; 1 hides host names and IPs; 2 also hardware identity. */
    var privacy: Int = 0
    var fleetStart = false

    /** "vpn" at privacy 2, else "tailscale". */
    fun vpnLabel(): String = if (privacy >= 2) "vpn" else "tailscale"

    /** `real`, or "prefix N" when privacy is at least `level` (cap: Zig's buffer). */
    fun masked(cap: Int, level: Int, prefix: String, n: Int, real: String): String {
        if (privacy < level) return real
        return fit(prefix + n, cap, prefix)
    }

    /** `WxH` for --dump: at most 900x1000. */
    fun parseDumpSize(spec: String): IntArray? {
        val x = spec.indexOf('x')
        if (x < 0) return null
        val w = parseUsize(spec.substring(0, x)) ?: return null
        val h = parseUsize(spec.substring(x + 1)) ?: return null
        if (w > 900 || h > 1000) return null
        return intArrayOf(w.toInt(), h.toInt())
    }
}
