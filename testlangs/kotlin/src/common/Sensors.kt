package vitals

// sensors.zig: the sensors panel's list (every temperature, fan, voltage,
// current and power reading), its 'N' text format, battery details, Linux
// hwmon and the macOS SMC key groups.

object Sensors {
    /** Group order for display. Unknown groups sort last. */
    val groups = listOf("cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage", "current")

    fun groupRank(g: String): Int {
        val i = groups.indexOf(g)
        return if (i < 0) groups.size else i
    }

    class Entry(
        val group: String = "",
        val label: String = "",
        /** C rpm V A W % mAh min cycles, or "" (count or text) */
        val unit: String = "",
        val value: Double? = null,
        /** upper bound for a meter: fan max rpm, critical temperature, design capacity */
        val max: Double? = null,
        /** non-numeric value (battery state) */
        val text: String = "",
    )

    private fun field(out: Buf, s: String) {
        for (ch in s) out.byte(if (ch == '\t' || ch == '\n' || ch == '\r') ' '.code else ch.code)
    }

    private fun fmtVal(unit: String, v: Double): String = when (unit) {
        "V", "A" -> zfmt(v, 3)
        "W", "C" -> zfmt(v, 2)
        else -> zfmt(v, 0)
    }

    /** group TAB label TAB unit TAB value [TAB max] */
    fun writeRow(out: Buf, group: String, label: String, unit: String, value: Double?, max: Double?) {
        val v = value ?: return
        if (!v.isFinite()) return
        field(out, group)
        out.byte('\t'.code)
        field(out, label)
        out.byte('\t'.code)
        field(out, unit)
        out.byte('\t'.code)
        out.str(fmtVal(unit, v))
        if (max != null && max.isFinite() && max > 0) {
            out.byte('\t'.code)
            out.str(fmtVal(unit, max))
        }
        out.byte('\n'.code)
    }

    /** A text value (unit empty): "battery TAB State TAB TAB charging". */
    fun writeText(out: Buf, group: String, label: String, text: String) {
        field(out, group)
        out.byte('\t'.code)
        field(out, label)
        out.str("\t\t")
        field(out, text)
        out.byte('\n'.code)
    }

    /** Parse an `N` payload: `key=value` header lines up to an empty line, then rows (at most `max`). */
    fun parse(text: String, max: Int = Int.MAX_VALUE): List<Entry> {
        val rows = ArrayList<Entry>()
        val lines = text.split('\n')
        var i = 0
        while (i < lines.size) { if (lines[i].isEmpty()) { i++; break }; i++ }
        while (i < lines.size) {
            val line = lines[i++]
            if (rows.size == max) break
            if (line.isEmpty()) continue
            val f = line.split('\t')
            if (f.size < 4) continue
            val v = f[3]
            val x = parseF64(v)
            val value = if (x != null && x.isFinite()) x else null
            val mx = if (f.size > 4) parseF64(f[4]) else null
            rows.add(Entry(f[0], f[1], f[2], value, mx, if (value == null) v else ""))
        }
        return rows
    }

    // ------------------------------------------------------------ battery

    /** Battery details (macOS AppleSmartBattery, Linux power_supply). */
    class Battery {
        var pct: Double? = null
        /** charging, discharging, full, not charging, on AC */
        var state: String = ""
        var cycles: Double? = null
        var designCycles: Double? = null
        /** % of design capacity */
        var health: Double? = null
        var fullMah: Double? = null
        var designMah: Double? = null
        var fullWh: Double? = null
        var designWh: Double? = null
        /** + charging, - discharging */
        var watts: Double? = null
        var volts: Double? = null
        var amps: Double? = null
        var temp: Double? = null
        /** to empty (discharging) or to full (charging) */
        var minutes: Double? = null
        var adapterW: Double? = null

        fun write(out: Buf) {
            val g = "battery"
            writeRow(out, g, "Charge", "%", pct, 100.0)
            if (state.isNotEmpty()) writeText(out, g, "State", state)
            writeRow(out, g, "Health", "%", health, 100.0)
            writeRow(out, g, "Cycles", "cycles", cycles, designCycles)
            writeRow(out, g, "Full charge", "mAh", fullMah, designMah)
            writeRow(out, g, "Full charge", "Wh", fullWh, designWh)
            writeRow(out, g, "Power", "W", watts, null)
            writeRow(out, g, "Voltage", "V", volts, null)
            writeRow(out, g, "Current", "A", amps, null)
            writeRow(out, g, "Temperature", "C", temp, null)
            val w = watts
            writeRow(out, g, if (w != null && w > 0) "Time to full" else "Time left", "min", minutes, null)
            writeRow(out, g, "Adapter", "W", adapterW, null)
        }
    }

    /** Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines). */
    fun parseUevent(text: String): Battery {
        val b = Battery()
        var st = ""
        var enNow: Double? = null
        var chNow: Double? = null
        var cur: Double? = null
        var pw: Double? = null
        for (line in text.split('\n')) {
            val eq = line.indexOf('=')
            if (eq < 0) continue
            if (!line.startsWith("POWER_SUPPLY_")) continue
            if (eq < 13) continue
            val k = line.substring(13, eq)
            val v = line.substring(eq + 1)
            val x = parseF64(v)
            when (k) {
                "STATUS" -> st = v
                "CAPACITY" -> b.pct = x
                "CYCLE_COUNT" -> b.cycles = x
                "ENERGY_FULL" -> b.fullWh = x?.let { it / 1e6 }
                "ENERGY_FULL_DESIGN" -> b.designWh = x?.let { it / 1e6 }
                "ENERGY_NOW" -> enNow = x?.let { it / 1e6 }
                "CHARGE_FULL" -> b.fullMah = x?.let { it / 1e3 }
                "CHARGE_FULL_DESIGN" -> b.designMah = x?.let { it / 1e3 }
                "CHARGE_NOW" -> chNow = x?.let { it / 1e3 }
                "POWER_NOW" -> pw = x?.let { it / 1e6 }
                "CURRENT_NOW" -> cur = x?.let { it / 1e6 }
                "VOLTAGE_NOW" -> b.volts = x?.let { it / 1e6 }
                "TEMP" -> b.temp = x?.let { it / 10 }
            }
        }
        b.state = when (st) {
            "Charging" -> "charging"
            "Discharging" -> "discharging"
            "Full" -> "full"
            "Not charging" -> "not charging"
            else -> ""
        }
        val sign = if (b.state == "discharging") -1.0 else 1.0
        if (pw == null) { val a = cur; val v = b.volts; if (a != null && v != null) pw = a * v }
        pw?.let { b.watts = sign * kotlin.math.abs(it) }
        cur?.let { b.amps = sign * kotlin.math.abs(it) }
        val fw = b.fullWh; val dw = b.designWh; val fm = b.fullMah; val dm = b.designMah
        if (fw != null && dw != null && dw > 0) b.health = 100 * fw / dw
        else if (fm != null && dm != null && dm > 0) b.health = 100 * fm / dm
        // time left from energy (or charge) and the current draw
        val w = b.watts
        if (w != null && kotlin.math.abs(w) > 0.05) {
            val e = enNow
            val q = chNow
            val a = b.amps
            if (e != null) {
                val full = b.fullWh ?: e
                b.minutes = 60 * (if (w < 0) e else maxOf(full - e, 0.0)) / kotlin.math.abs(w)
            } else if (q != null && a != null && kotlin.math.abs(a) > 0.001) {
                val full = b.fullMah ?: q
                b.minutes = 60 * (if (a < 0) q else maxOf(full - q, 0.0)) / 1000 / kotlin.math.abs(a)
            }
        }
        if (b.state.isEmpty() && b.pct == null) return Battery()
        return b
    }

    // ------------------------------------------------------------ Linux hwmon

    /** Group of an hwmon chip by its driver name. */
    fun chipGroup(name: String): String {
        fun sw(p: String) = name.startsWith(p)
        when (name) {
            "k10temp", "zenpower", "coretemp", "cpu_thermal" -> return "cpu"
        }
        if (sw("x86_pkg")) return "cpu"
        when (name) {
            "amdgpu", "radeon", "nouveau", "i915", "xe" -> return "gpu"
            "nvme", "drivetemp" -> return "drives"
            "spd5118", "jc42" -> return "memory"
        }
        if (sw("BAT") || name == "battery") return "battery"
        if (sw("nct") || sw("it8") || sw("w83") || sw("f71") || sw("asus") ||
            name == "gigabyte_wmi" || name == "dell_smm" || name == "thinkpad" || sw("applesmc")) return "board"
        return "other"
    }

    /** Motherboard (Super I/O, WMI, EC) temperatures make up `t.board`. */
    fun isBoardChip(name: String): Boolean = chipGroup(name) == "board"

    enum class Kind { temp, fan, `in`, curr, power }
    private val kindPrefix = arrayOf("temp", "fan", "in", "curr", "power")
    private val kindUnit = arrayOf("C", "rpm", "V", "A", "W")
    private val kindDiv = doubleArrayOf(1000.0, 1.0, 1000.0, 1000.0, 1e6)

    class HwFile(val kind: Kind, val n: Long)

    /** "temp3_input" -> (temp, 3); also power1_average. */
    fun hwmonFile(name: String): HwFile? {
        val us = name.indexOf('_')
        if (us < 0) return null
        val suffix = name.substring(us + 1)
        if (suffix != "input" && suffix != "average") return null
        for (k in kindPrefix.indices) {
            val p = kindPrefix[k]
            if (!name.startsWith(p)) continue
            if (us < p.length) continue
            val digits = name.substring(p.length, us)
            if (digits.isEmpty()) continue
            val n = parseU32(digits) ?: continue
            val kind = Kind.entries[k]
            // power: prefer *_input, *_average only when no input exists (checked by the caller)
            if (suffix != "input" && kind != Kind.power) return null
            return HwFile(kind, n)
        }
        return null
    }

    /** A plausible reading (absent sensors report 0, -273 or huge values). */
    fun plausible(kind: Kind, v: Double): Boolean = when (kind) {
        Kind.temp -> v > -40 && v < 200 && v != 0.0
        Kind.fan -> v >= 0 && v < 30000
        Kind.`in` -> v > -100 && v < 1000
        Kind.curr -> v > -1000 && v < 1000
        Kind.power -> v >= 0 && v < 5000
    }

    class Item(val fd: VFile, val kind: Kind, val group: String) {
        var label: String = ""
        var max: Double? = null
        /** nvme / drivetemp: device commands, every 10 s */
        var slow = false
        var board = false
        /** read periodically by the collector (t.board, fan.N) */
        var stored = false
        var value: Double? = null
        fun labelStr(): String = label
    }

    /** Every hwmon reading (Linux), re-scanned every 60 s, read on demand at most every 2 s (drive sensors every 10 s). */
    class Hwmon {
        var root: String = "/sys/class/hwmon"
        val items = ArrayList<Item>()
        var scanNs: Long = 0
        var readNs: Long = 0
        var slowNs: Long = 0
        private val rb = ByteArray(32)

        fun deinit() = closeAll()

        private fun closeAll() {
            for (it in items) it.fd.close()
            items.clear()
        }

        fun scan() {
            closeAll()
            val list = Os.listDir(root) ?: return
            val names = ArrayList<String>()
            for (hw in list) {
                if (names.size == 64) break
                names.add(if (hw.length > 15) hw.substring(0, 15) else hw)
            }
            // hwmonN in numeric order, so the list order is stable
            names.sortWith { a, b -> if (a.length != b.length) a.length - b.length else a.compareTo(b) }
            for (n in names) scanChip(n)
        }

        private fun scanChip(hw: String) {
            if (root.length + hw.length + 6 > 511) return
            val chipRaw = readSmall("$root/$hw/name", 64) ?: return
            var chip = chipRaw
            val group = chipGroup(chip)
            // a drive's sensors are named after the drive (nvme0, sda)
            if (chip == "nvme") {
                val l = Os.readlink("$root/$hw/device")
                if (l != null && l.isNotEmpty()) {
                    val t = if (l.length > 256) l.substring(0, 256) else l
                    val base = t.substring(t.lastIndexOf('/') + 1)
                    if (base.startsWith("nvme")) chip = if (base.length > 64) base.substring(0, 64) else base
                }
            } else if (chip == "drivetemp") {
                val bl = Os.listDir("$root/$hw/device/block")
                if (bl != null && bl.isNotEmpty()) {
                    val disk = bl[0]
                    chip = if (disk.length > 64) disk.substring(0, 64) else disk
                }
            }
            val dir = "$root/$hw"
            val files = ArrayList<String>()
            Os.listDir(dir)?.let { di ->
                for (f in di) {
                    if (files.size == 128 || f.length >= 24 || hwmonFile(f) == null) continue
                    files.add(f)
                }
            }
            files.sortWith { a, b ->
                val fa = hwmonFile(a)!!
                val fb = hwmonFile(b)!!
                if (fa.kind != fb.kind) fa.kind.ordinal - fb.kind.ordinal
                else if (fa.n != fb.n) fa.n.compareTo(fb.n)
                else {
                    val ai = a.endsWith("_input")
                    val bi = b.endsWith("_input")
                    if (ai && !bi) -1 else if (bi && !ai) 1 else 0
                }
            }
            for (fi in files.indices) {
                val f = files[fi]
                val hf = hwmonFile(f)!!
                // power: skip *_average when *_input of the same sensor exists
                if (hf.kind == Kind.power && f.endsWith("_average") && fi > 0) {
                    val pf = hwmonFile(files[fi - 1])
                    if (pf != null && pf.kind == Kind.power && pf.n == hf.n) continue
                }
                val fd = try { Os.open("$dir/$f", O.RDONLY) } catch (e: VErr) { continue }
                val grp = if (hf.kind == Kind.fan && group != "gpu") "fans" else when (hf.kind) {
                    Kind.`in` -> if (group == "gpu") group else "voltage"
                    Kind.curr -> if (group == "gpu") group else "current"
                    else -> group
                }
                val item = Item(fd, hf.kind, grp)
                item.board = group == "board" && hf.kind == Kind.temp
                item.slow = group == "drives"
                item.stored = item.board || (hf.kind == Kind.fan && item.group == "fans")
                val pre = kindPrefix[hf.kind.ordinal]
                val lab = readSmall("$dir/$pre${hf.n}_label", 64)
                val text = if (lab != null) {
                    if (lab.isNotEmpty()) (if (chip.length + 1 + lab.length > 64) chip else "$chip $lab") else chip
                } else {
                    val t = "$chip $pre${hf.n}"
                    if (t.length > 64) chip else t
                }
                item.label = utf8Prefix(text, 64)
                val div = kindDiv[hf.kind.ordinal]
                val maxName = when (hf.kind) {
                    Kind.temp -> "crit"
                    Kind.fan, Kind.`in`, Kind.curr -> "max"
                    Kind.power -> "cap"
                }
                readSmall("$dir/$pre${hf.n}_$maxName", 32)?.let { ms ->
                    val m = parseF64(ms)
                    if (m != null && m > 0) item.max = m / div
                }
                items.add(item)
            }
        }

        /** Read every item for the panel (scan first if needed), at most every 2 s; drive sensors at most every 10 s. */
        fun refreshAll(nowNs: Long) {
            if (scanNs == 0L) {
                scan()
                scanNs = nowNs
            }
            if (readNs != 0L && nowNs - readNs < 2_000_000_000L) return
            readNs = nowNs
            val slow = slowNs == 0L || nowNs - slowNs >= 10_000_000_000L
            if (slow) slowNs = nowNs
            for (it in items) {
                if (it.slow && !slow && it.value != null) continue
                readItem(it)
            }
        }

        /** Read only the items kept as series (board temperatures, fans). */
        fun refreshStored(@Suppress("UNUSED_PARAMETER") nowNs: Long) {
            for (it in items) if (it.stored) readItem(it)
        }

        fun valueAt(i: Int): Double? = if (i < items.size) items[i].value else null

        private fun readItem(it: Item) {
            // a sysfs attribute is one show(): a single read gets all of it
            val n = try { it.fd.pread(rb, 0, rb.size, 0) } catch (e: VErr) { it.value = null; return }
            val x = parseF64(bs(rb, 0, n).trimSet(" \n"))
            if (x == null) { it.value = null; return }
            val v = x / kindDiv[it.kind.ordinal]
            it.value = if (plausible(it.kind, v)) v else null
        }

        fun write(out: Buf) {
            for (it in items) writeRow(out, it.group, it.labelStr(), kindUnit[it.kind.ordinal], it.value, it.max)
        }

        /** Hottest motherboard temperature (t.board), from the last refresh. */
        fun boardMax(): Double? {
            var m: Double? = null
            for (it in items) if (it.board) it.value?.let { v -> m = m?.let { x -> maxOf(x, v) } ?: v }
            return m
        }
    }

    /** Linux batteries: the first power_supply of type Battery (uevent); `buf` bounds the read. */
    fun linuxBattery(buf: ByteArray): Battery? {
        val list = Os.listDir("/sys/class/power_supply") ?: return null
        for (name in list) {
            val ty = readSmall("/sys/class/power_supply/$name/type", 32) ?: continue
            if (ty != "Battery") continue
            val f = try { Os.open("/sys/class/power_supply/$name/uevent", O.RDONLY) } catch (e: VErr) { continue }
            val n = try { preadFill(f, buf) } catch (e: VErr) { f.close(); continue }
            f.close()
            val b = parseUevent(bs(buf, 0, n))
            if (b.pct != null || b.state.isNotEmpty()) return b
        }
        return null
    }

    // ------------------------------------------------------------ macOS SMC keys

    class SmcGroup(val group: String, val what: String)

    /**
     * Group and descriptive label prefix of an Apple Silicon SMC key. Key
     * meanings beyond these prefixes are model-specific and undocumented, so
     * labels keep the raw key ("P-core Tp01").
     */
    fun smcGroup(key: String): SmcGroup? {
        if (key.length != 4) return null
        val k1 = key[1]
        return when (key[0]) {
            'T' -> {
                if (key.substring(2) == "0P" && k1 == 's') return SmcGroup("other", "Palm rest")
                when (k1) {
                    'p' -> SmcGroup("cpu", "P-core")
                    'e' -> SmcGroup("cpu", "E-core")
                    'C' -> SmcGroup("cpu", "CPU")
                    'g', 'G' -> SmcGroup("gpu", "GPU")
                    'm' -> SmcGroup("memory", "Memory")
                    's', 'S' -> SmcGroup("soc", "SoC")
                    'B' -> SmcGroup("battery", "Battery")
                    'H' -> SmcGroup("drives", "SSD")
                    'a' -> SmcGroup("other", "Airflow")
                    'W' -> SmcGroup("other", "Wi-Fi")
                    else -> SmcGroup("other", "")
                }
            }
            'P' -> SmcGroup("power", smcPowerName(key))
            'V' -> SmcGroup("voltage", if (key == "VD0R") "DC in" else "")
            'I' -> SmcGroup("current", if (key == "ID0R") "DC in" else "")
            else -> null
        }
    }

    private fun smcPowerName(key: String): String = when (key) {
        "PSTR" -> "System total"
        "PDTR" -> "DC in"
        "PPBR" -> "Battery"
        "PDBR", "PBwo" -> "Display"
        else -> ""
    }
}

/** sys.preadAll: fill `buf` from offset 0 until it is full or the file ends; the byte count. */
fun preadFill(f: VFile, buf: ByteArray, len: Int = buf.size): Int {
    var n = 0
    while (n < len) {
        val r = f.pread(buf, n, len - n, n.toLong())
        if (r == 0) break
        n += r
    }
    return n
}
