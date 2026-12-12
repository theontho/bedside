package vitals

import vitals.Graph.Grad

// btheme.zig: colours and options for the btop-style view, read from the
// user's btop setup (btop.conf names a theme; theme files hold
// theme[key]="#rrggbb" lines). "Default" is btop's built-in palette.

object Btheme {
    class Theme(
        var mainBg: Ink, var mainFg: Ink, var title: Ink, var hiFg: Ink, var inactiveFg: Ink, var graphText: Ink,
        var meterBg: Ink, var divLine: Ink, var cpuBox: Ink, var memBox: Ink, var netBox: Ink, var procBox: Ink,
        var temp: Grad, var cpu: Grad, var free: Grad, var cached: Grad, var available: Grad, var used: Grad,
        var download: Grad, var upload: Grad, var process: Grad,
    ) {
        fun copy(): Theme = Theme(mainBg, mainFg, title, hiFg, inactiveFg, graphText, meterBg, divLine, cpuBox, memBox, netBox, procBox,
            temp, cpu, free, cached, available, used, download, upload, process)
    }

    private fun hex(s: String): Ink {
        val v = s.toInt(16)
        return Ink.rgb(v shr 16, (v shr 8) and 0xff, v and 0xff)
    }

    private fun g3(a: String, b: String, c: String) = Grad(hex(a), hex(b), hex(c))

    /** btop's built-in "Default" theme. */
    val defaultTheme: Theme = Theme(
        mainBg = hex("000000"), mainFg = hex("cccccc"), title = hex("eeeeee"), hiFg = hex("b54040"),
        inactiveFg = hex("404040"), graphText = hex("606060"), meterBg = hex("404040"), divLine = hex("303030"),
        cpuBox = hex("556d59"), memBox = hex("6c6c4b"), netBox = hex("5c588d"), procBox = hex("805252"),
        temp = g3("4897d4", "5474e8", "ff40b6"), cpu = g3("77ca9b", "cbc06c", "dc4c4c"),
        free = g3("384f21", "b5e685", "dcff85"), cached = g3("163350", "74e6fc", "26c5ff"),
        available = g3("4e3f0e", "ffd77a", "ffb814"), used = g3("592b26", "d9626d", "ff4769"),
        download = g3("291f75", "4f43a3", "b0a9de"), upload = g3("620665", "7d4180", "dcafde"),
        process = g3("80d0a3", "dcd179", "d45454"),
    )

    /** btop.conf options this view follows. */
    class Opts {
        var background = true
        var rounded = true
        var singleGraph = false
        var invertLower = true
        var coretemp = true
        var cpuFreq = true
        var battery = true
        var batteryWatts = true
        var netSync = true
        var swapDisk = true
        var ioStat = true
        var uptime = true
        var updateMs = 2000L
    }

    var cur: Theme = defaultTheme.copy()
    var opts = Opts()
    /** Where the theme came from ("Default", a theme file path). */
    var source = "Default"

    private fun hexVal(s: String, max: Long): Long? {
        if (s.isEmpty()) return null
        var i = 0
        if (s[0] == '+') { i = 1; if (s.length == 1) return null }
        var v = 0L
        val start = i
        while (i < s.length) {
            val c = s[i]
            val d = when (c) {
                in '0'..'9' -> c - '0'
                in 'a'..'f' -> c - 'a' + 10
                in 'A'..'F' -> c - 'A' + 10
                '_' -> if (i > start) { i++; continue } else return null
                else -> return null
            }
            v = v * 16 + d
            if (v > max) return null
            i++
        }
        return v
    }

    /** "#rrggbb", "#gg" (grey) or "r g b" (decimal). Null for anything else, including "". */
    fun parseColor(v: String): Ink? {
        val t = v.trimSet(" \t")
        if (t.length == 7 && t[0] == '#') {
            val x = hexVal(t.substring(1), 0xffffff) ?: return null
            return Ink.rgb((x shr 16).toInt(), ((x shr 8) and 0xff).toInt(), (x and 0xff).toInt())
        }
        if (t.length == 3 && t[0] == '#') {
            val x = hexVal(t.substring(1), 0xff)?.toInt() ?: return null
            return Ink.rgb(x, x, x)
        }
        val toks = t.split(' ', '\t').filter { it.isNotEmpty() }
        if (toks.size != 3) return null
        val c = IntArray(3)
        for (i in 0 until 3) c[i] = parseU8(toks[i]) ?: return null
        return Ink.rgb(c[0], c[1], c[2])
    }

    private val gradNames = arrayOf("temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process")

    private fun setInk(t: Theme, key: String, c: Ink) {
        when (key) {
            "main_bg" -> t.mainBg = c
            "main_fg" -> t.mainFg = c
            "title" -> t.title = c
            "hi_fg" -> t.hiFg = c
            "inactive_fg" -> t.inactiveFg = c
            "graph_text" -> t.graphText = c
            "meter_bg" -> t.meterBg = c
            "div_line" -> t.divLine = c
            "cpu_box" -> t.cpuBox = c
            "mem_box" -> t.memBox = c
            "net_box" -> t.netBox = c
            "proc_box" -> t.procBox = c
        }
    }

    private fun setGrad(t: Theme, gi: Int, g: Grad) {
        when (gi) {
            0 -> t.temp = g
            1 -> t.cpu = g
            2 -> t.free = g
            3 -> t.cached = g
            4 -> t.available = g
            5 -> t.used = g
            6 -> t.download = g
            7 -> t.upload = g
            8 -> t.process = g
        }
    }

    private fun avg(a: Int, b: Int): Int = (a + b + 1) / 2

    /** Apply a theme file over `t`. An unset mid makes a two-stop gradient, an unset end a flat colour. */
    fun parseTheme(t: Theme, text: String) {
        val stops = Array(gradNames.size) { arrayOfNulls<Ink>(3) }
        val seen = BooleanArray(gradNames.size)
        for (raw in text.split('\n')) {
            val line = raw.trimSet(" \t\r")
            if (!line.startsWith("theme[")) continue
            val close = line.indexOf(']')
            if (close < 0) continue
            if (close < 6) continue
            val key = line.substring(6, close)
            val eq = line.indexOf('=', close)
            if (eq < 0) continue
            val v = line.substring(eq + 1).trimSet(" \t\"'")
            val col = parseColor(v)
            if (col != null) setInk(t, key, col)
            for (gi in gradNames.indices) {
                val g = gradNames[gi]
                if (!key.startsWith(g) || key.length <= g.length || key[g.length] != '_') continue
                val k = when (key.substring(g.length + 1)) { "start" -> 0; "mid" -> 1; "end" -> 2; else -> continue }
                stops[gi][k] = col
                seen[gi] = true
            }
        }
        for (gi in gradNames.indices) {
            if (!seen[gi]) continue
            val s0 = stops[gi][0] ?: continue
            val e = stops[gi][2] ?: s0
            val m = stops[gi][1] ?: Ink.rgb(avg(s0.r8(), e.r8()), avg(s0.g8(), e.g8()), avg(s0.b8(), e.b8()))
            setGrad(t, gi, Grad(s0, m, e))
        }
    }

    /** Read btop.conf: returns color_theme and fills the options. */
    fun parseConf(o: Opts, text: String): String? {
        var theme: String? = null
        for (raw in text.split('\n')) {
            val line = raw.trimSet(" \t\r")
            if (line.isEmpty() || line[0] == '#') continue
            val eq = line.indexOf('=')
            if (eq < 0) continue
            val key = line.substring(0, eq).trimSet(" \t")
            val v = line.substring(eq + 1).trimSet(" \t\"")
            val yes = v == "true" || v == "True"
            when (key) {
                "color_theme" -> theme = v
                "theme_background" -> o.background = yes
                "rounded_corners" -> o.rounded = yes
                "cpu_single_graph" -> o.singleGraph = yes
                "cpu_invert_lower" -> o.invertLower = yes
                "show_coretemp" -> o.coretemp = yes
                "show_cpu_freq" -> o.cpuFreq = yes
                "show_battery" -> o.battery = yes
                "show_battery_watts" -> o.batteryWatts = yes
                "net_sync" -> o.netSync = yes
                "swap_disk" -> o.swapDisk = yes
                "show_io_stat" -> o.ioStat = yes
                "show_uptime" -> o.uptime = yes
                "update_ms" -> o.updateMs = parseU32(v) ?: o.updateMs
            }
        }
        return theme
    }

    /** Up to `max` bytes of a file (no trimming), or null. */
    private fun readRaw(path: String, max: Int): String? {
        if (path.length >= 1023) return null
        val f = try { Os.open(path, O.RDONLY) } catch (e: VErr) { return null }
        try {
            val buf = ByteArray(max)
            var n = 0
            while (n < max) {
                val r = try { f.read(buf, n, max - n) } catch (e: VErr) { break }
                if (r <= 0) break
                n += r
            }
            return bs(buf, 0, n)
        } catch (e: Throwable) {
            return null
        } finally { f.close() }
    }

    private fun configDir(): String? {
        val x = Os.getenv("XDG_CONFIG_HOME")
        if (x != null && x.isNotEmpty()) return fit("$x/btop", 512).ifEmpty { null }
        val home = (if (Os.isWindows) Os.getenv("USERPROFILE") ?: Os.getenv("HOME") else Os.getenv("HOME")) ?: return null
        return fit("${home.trimEndSet("/\\")}/.config/btop", 512).ifEmpty { null }
    }

    /** Load options from btop.conf and the theme it names; `override` (config btop_theme) wins. */
    fun load(override: String) {
        cur = defaultTheme.copy()
        opts = Opts()
        source = "Default"
        val dir = configDir() ?: ""
        var name = "Default"
        if (dir.isNotEmpty()) {
            val p = fit("$dir/btop.conf", 600)
            val text = readRaw(p, 64 * 1024)
            if (text != null) {
                val n = parseConf(opts, text)
                if (n != null) name = if (n.length > 512) n.substring(0, 512) else n
            }
        }
        if (override.isNotEmpty()) name = override
        if (name.isEmpty() || name.equals("Default", ignoreCase = true) || name.equals("TTY", ignoreCase = true)) return
        var text: String? = null
        if (name.indexOf('/') >= 0) {
            text = readRaw(name, 64 * 1024) ?: return
            source = fit(name, 512)
        } else {
            for (d in arrayOf(dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop")) {
                if (d.isEmpty()) continue
                val p = fit("$d/themes/$name.theme", 600)
                if (p.isEmpty()) continue
                val t = readRaw(p, 64 * 1024)
                if (t != null) {
                    source = fit(p, 512)
                    text = t
                    break
                }
            }
            if (text == null) return
        }
        parseTheme(cur, text)
    }
}
