package vitals

// parse.zig: allocation-free parsers for /proc and /sys text. u64 values are
// Long bit patterns (see Bytes.kt); `ufloat` converts them like @floatFromInt.

/** u64 bit pattern to f64 (Zig's @floatFromInt on a u64). */
fun ufloat(v: Long): Double = if (v >= 0) v.toDouble() else v.toULong().toDouble()

/** Saturating u64 addition on bit patterns (Zig's +| on u64). */
fun usatAdd(a: Long, b: Long): Long {
    val r = a + b
    return if (ult(r, a)) -1L else r
}

/** Saturating u64 multiplication on bit patterns (Zig's *| on u64). */
fun usatMul(a: Long, b: Long): Long {
    if (a == 0L || b == 0L) return 0
    val ua = a.toULong()
    val ub = b.toULong()
    if (ua > ULong.MAX_VALUE / ub) return -1L
    return (ua * ub).toLong()
}

/** u64 to i64 as @intCast(@min(v, maxInt(i64))). */
fun toI64(v: Long): Long = if (v < 0) Long.MAX_VALUE else v

/** Unsigned max / min of u64 bit patterns. */
fun umax(a: Long, b: Long): Long = if (ult(a, b)) b else a
fun umin(a: Long, b: Long): Long = if (ult(a, b)) a else b

/** u64 bit pattern as decimal text. */
fun ustr(v: Long): String = if (v >= 0) v.toString() else v.toULong().toString()

object Parse {
    /** std.fmt.parseInt(u64, s, 10): '+' allowed, '_' between digits; null otherwise. Bit pattern. */
    fun parseU64(s: String): Long? {
        if (s.isEmpty()) return null
        var i = 0
        if (s[0] == '+') { i = 1; if (s.length == 1) return null }
        val start = i
        var v = 0UL
        val lim = ULong.MAX_VALUE / 10UL
        while (i < s.length) {
            val d = s[i] - '0'
            if (d < 0 || d > 9) {
                if (s[i] == '_' && i > start) { i++; continue }
                return null
            }
            if (v > lim) return null
            val nv = v * 10UL + d.toULong()
            if (nv < v * 10UL) return null
            v = nv
            i++
        }
        return v.toLong()
    }

    fun parseI64(s: String): Long? = vitals.parseI64(s.trimSet(" \n\t"))

    /** Round to `digits` significant figures (rates rarely need more; it compresses). */
    fun sig(v: Double, digits: Int): Double {
        if (!(v > 0)) return 0.0
        val mag = kotlin.math.floor(kotlin.math.log10(v)) + 1
        val p = pow10(mag - digits.toDouble())
        if (p <= 1) return zround(v)
        return zround(v / p) * p
    }

    /** Lines split on '\n' (Zig's splitScalar: a trailing "" after the last newline). */
    fun lines(text: String): List<String> = text.split('\n')

    /** Fields separated by spaces and tabs (tokenizeAny " \t"). */
    fun fields(line: String): List<String> {
        val out = ArrayList<String>()
        var i = 0
        val n = line.length
        while (i < n) {
            while (i < n && (line[i] == ' ' || line[i] == '\t')) i++
            if (i >= n) break
            val st = i
            while (i < n && line[i] != ' ' && line[i] != '\t') i++
            out.add(line.substring(st, i))
        }
        return out
    }

    /** A cursor over the fields of a line (allocation-light, as tokenizeAny). */
    class Fields(val s: String, var i: Int = 0, val end: Int = s.length) {
        fun next(): String? {
            while (i < end && (s[i] == ' ' || s[i] == '\t')) i++
            if (i >= end) return null
            val st = i
            while (i < end && s[i] != ' ' && s[i] != '\t') i++
            return s.substring(st, i)
        }
    }

    /** Calls f(line start, line end) for each '\n'-separated line of text (as splitScalar). */
    inline fun eachLine(text: String, f: (Int, Int) -> Unit) {
        var st = 0
        while (true) {
            val nl = text.indexOf('\n', st)
            if (nl < 0) { f(st, text.length); return }
            f(st, nl)
            st = nl + 1
        }
    }

    private fun startsAt(s: String, at: Int, end: Int, p: String): Boolean =
        end - at >= p.length && s.regionMatches(at, p, 0, p.length)

    // ------------------------------------------------------------ /proc/stat

    /** user nice system idle iowait irq softirq steal */
    class Stat {
        val total = LongArray(8)
        var ncores = 0
        var procsRunning = 0L
        var procsBlocked = 0L
        var forks = 0L
    }

    /** Parse /proc/stat; per-core ticks go into `cores` (up to its length). */
    fun parseStat(text: String, cores: Array<LongArray>): Stat {
        val st = Stat()
        eachLine(text) { a, b ->
            if (startsAt(text, a, b, "cpu")) {
                val f = Fields(text, a, b)
                val name = f.next() ?: return@eachLine
                val ticks = if (name.length == 3) st.total else if (st.ncores < cores.size) cores[st.ncores] else return@eachLine
                for (k in 0 until 8) ticks[k] = parseU64(f.next() ?: "0") ?: 0
                if (name.length != 3) st.ncores++
            } else if (startsAt(text, a, b, "procs_running ")) {
                st.procsRunning = parseU64(text.substring(a + 14, b)) ?: 0
            } else if (startsAt(text, a, b, "procs_blocked ")) {
                st.procsBlocked = parseU64(text.substring(a + 14, b)) ?: 0
            } else if (startsAt(text, a, b, "processes ")) {
                st.forks = parseU64(text.substring(a + 10, b)) ?: 0
            }
        }
        return st
    }

    class CpuSplit(val busy: Double, val usr: Double, val sys: Double, val iow: Double, val nice: Double, val steal: Double)

    fun cpuSplit(prev: LongArray, cur: LongArray): CpuSplit? {
        val d = DoubleArray(8)
        var total = 0.0
        for (i in 0 until 8) {
            d[i] = if (!ult(cur[i], prev[i])) ufloat(cur[i] - prev[i]) else 0.0
            total += d[i]
        }
        if (total <= 0) return null
        val k = 100 / total
        return CpuSplit(
            busy = (total - d[3] - d[4]) * k,
            usr = d[0] * k,
            sys = (d[2] + d[5] + d[6]) * k,
            iow = d[4] * k,
            nice = d[1] * k,
            steal = d[7] * k,
        )
    }

    // ------------------------------------------------------------ meminfo

    class MemInfo {
        var total = 0L
        var free = 0L
        var available = 0L
        var buffers = 0L
        var cached = 0L
        var sreclaimable = 0L
        var swapTotal = 0L
        var swapFree = 0L
        var sunreclaim = 0L
        var kernelStack = 0L
        var pageTables = 0L
        var percpu = 0L

        /** Kernel memory that cannot be reclaimed (kB): the Linux "wired". */
        fun wired(): Long = usatAdd(usatAdd(usatAdd(sunreclaim, kernelStack), pageTables), percpu)
    }

    /** Values in kB. */
    fun parseMeminfo(text: String): MemInfo {
        val m = MemInfo()
        eachLine(text) { a, b ->
            val colon = text.indexOf(':', a)
            if (colon < 0 || colon >= b) return@eachLine
            val key = text.substring(a, colon)
            val f = Fields(text, colon + 1, b)
            val v = parseU64(f.next() ?: return@eachLine) ?: return@eachLine
            when (key) {
                "MemTotal" -> m.total = v
                "MemFree" -> m.free = v
                "MemAvailable" -> m.available = v
                "Buffers" -> m.buffers = v
                "Cached" -> m.cached = v
                "SReclaimable" -> m.sreclaimable = v
                "SwapTotal" -> m.swapTotal = v
                "SwapFree" -> m.swapFree = v
                "SUnreclaim" -> m.sunreclaim = v
                "KernelStack" -> m.kernelStack = v
                "PageTables" -> m.pageTables = v
                "Percpu" -> m.percpu = v
            }
        }
        return m
    }

    // ------------------------------------------------------------ vmstat

    class VmStat(var pswpin: Long = 0, var pswpout: Long = 0, var pgmajfault: Long = 0)

    fun parseVmstat(text: String): VmStat {
        val v = VmStat()
        eachLine(text) { a, b ->
            val f = Fields(text, a, b)
            val k = f.next() ?: return@eachLine
            val n = parseU64(f.next() ?: return@eachLine) ?: return@eachLine
            when (k) {
                "pswpin" -> v.pswpin = n
                "pswpout" -> v.pswpout = n
                "pgmajfault" -> v.pgmajfault = n
            }
        }
        return v
    }

    // ------------------------------------------------------------ pressure

    class Pressure(var someUs: Long? = null, var fullUs: Long? = null, var someAvg10: Double? = null)

    /** /proc/pressure files or a cgroup's *.pressure. */
    fun parsePressure(text: String): Pressure {
        val p = Pressure()
        eachLine(text) { a, b ->
            val f = Fields(text, a, b)
            val kind = f.next() ?: return@eachLine
            var total: Long? = null
            var avg10: Double? = null
            while (true) {
                val kv = f.next() ?: break
                if (kv.startsWith("total=")) total = parseU64(kv.substring(6))
                if (kv.startsWith("avg10=")) avg10 = parseF64(kv.substring(6))
            }
            if (kind == "some") {
                p.someUs = total
                p.someAvg10 = avg10
            } else if (kind == "full") p.fullUs = total
        }
        return p
    }

    // ------------------------------------------------------------ diskstats / net

    class Disk(val name: String, val rdSectors: Long, val wrSectors: Long, val ioMs: Long)

    /** Calls f for each /proc/diskstats line with at least 14 fields. */
    inline fun diskstats(text: String, f: (Disk) -> Unit) {
        val cols = arrayOfNulls<String>(14)
        eachLine(text) { a, b ->
            val it = Fields(text, a, b)
            var n = 0
            while (n < 14) { cols[n] = it.next() ?: break; n++ }
            if (n < 14) return@eachLine
            f(Disk(cols[2]!!, parseU64(cols[5]!!) ?: 0, parseU64(cols[9]!!) ?: 0, parseU64(cols[12]!!) ?: 0))
        }
    }

    class NetDev(val name: String, val rx: Long, val tx: Long)

    /** Calls f for each /proc/net/dev interface line. */
    inline fun netdev(text: String, f: (NetDev) -> Unit) {
        val cols = LongArray(9)
        eachLine(text) { a, b ->
            val colon = text.indexOf(':', a)
            if (colon < 0 || colon >= b) return@eachLine
            val name = text.substring(a, colon).trimSet(" ")
            val it = Fields(text, colon + 1, b)
            var n = 0
            while (n < 9) { cols[n] = parseU64(it.next() ?: break) ?: 0; n++ }
            if (n < 9) return@eachLine
            f(NetDev(name, cols[0], cols[8]))
        }
    }

    fun diskList(text: String): List<Disk> { val l = ArrayList<Disk>(); diskstats(text) { l.add(it) }; return l }
    fun netList(text: String): List<NetDev> { val l = ArrayList<NetDev>(); netdev(text) { l.add(it) }; return l }

    // ------------------------------------------------------------ zfs / zram / misc

    class Arc(var size: Long = 0, var hits: Long = 0, var misses: Long = 0)

    fun parseArcstats(text: String): Arc {
        val a = Arc()
        eachLine(text) { x, y ->
            val f = Fields(text, x, y)
            val k = f.next() ?: return@eachLine
            f.next() ?: return@eachLine
            val v = parseU64(f.next() ?: return@eachLine) ?: return@eachLine
            when (k) {
                "size" -> a.size = v
                "hits" -> a.hits = v
                "misses" -> a.misses = v
            }
        }
        return a
    }

    /** zram mm_stat: (orig_data_size, compr_data_size, mem_used_total) bytes. */
    fun parseMmStat(text: String): LongArray? {
        val f = Fields(text)
        val out = LongArray(3)
        for (k in 0 until 3) out[k] = parseU64(f.next() ?: return null) ?: return null
        return out
    }

    fun parseLoad1(text: String): Double? = parseLoad(text)?.get(0)

    /** 1, 5 and 15-minute load averages from /proc/loadavg. */
    fun parseLoad(text: String): DoubleArray? {
        val f = Fields(text)
        val out = DoubleArray(3)
        for (k in 0 until 3) out[k] = parseF64(f.next() ?: return null) ?: return null
        return out
    }

    /** "btime N" from /proc/stat: boot time in Unix seconds. */
    fun parseBtime(text: String): Long? {
        for (line in lines(text)) if (line.startsWith("btime ")) return parseI64(line.substring(6))
        return null
    }

    /** Average "cpu MHz" over the processors listed in /proc/cpuinfo. */
    fun parseCpuinfoMhz(text: String): Double? {
        var sum = 0.0
        var n = 0
        for (line in lines(text)) {
            if (!line.startsWith("cpu MHz")) continue
            val colon = line.indexOf(':')
            if (colon < 0) continue
            sum += parseF64(line.substring(colon + 1).trimSet(" \t")) ?: continue
            n++
        }
        return if (n > 0) sum / n else null
    }

    /** coretemp label "Core 7" -> 7. */
    fun coreLabel(label: String): Long? {
        val l = label.trimSet(" \n")
        if (!l.startsWith("Core ")) return null
        return parseU32(l.substring(5))
    }

    /** APU power split from an amdgpu gpu_metrics v2.x table (watts). */
    class ApuSplit(val socket: Double?, val cpu: Double, val soc: Double, val gfx: Double?)

    fun parseGpuMetricsV2(b: ByteArray, len: Int = b.size): ApuSplit? {
        if (len < 64 || b[2].toInt() != 2) return null
        val sock = rdU16(b, 40)
        val cpu = rdU16(b, 42)
        val soc = rdU16(b, 44)
        val gfx = rdU16(b, 46)
        if (cpu == 0xFFFF || soc == 0xFFFF) return null
        val socket: Double? = if (sock > 0 && sock < 1000) sock.toDouble() else null
        val cpuW = cpu.toDouble() / 1000
        val socW = soc.toDouble() / 1000
        if (socket != null && cpuW > socket * 1.5 + 5) return null
        return ApuSplit(socket, cpuW, socW, if (gfx == 0xFFFF) null else gfx.toDouble() / 1000)
    }

    /** cgroup cpu.stat: usage/user/system usec. */
    class CpuStat(var usageUs: Long = 0, var userUs: Long = 0, var systemUs: Long = 0) {
        fun copy() = CpuStat(usageUs, userUs, systemUs)
    }

    fun parseCpuStat(text: String): CpuStat {
        val c = CpuStat()
        eachLine(text) { a, b ->
            val f = Fields(text, a, b)
            val k = f.next() ?: return@eachLine
            val v = parseU64(f.next() ?: return@eachLine) ?: return@eachLine
            when (k) {
                "usage_usec" -> c.usageUs = v
                "user_usec" -> c.userUs = v
                "system_usec" -> c.systemUs = v
            }
        }
        return c
    }

    /** cgroup io.stat summed over devices: rbytes, wbytes. */
    fun parseIoStat(text: String): LongArray {
        val out = longArrayOf(0, 0)
        eachLine(text) { a, b ->
            val f = Fields(text, a, b)
            f.next() ?: return@eachLine
            while (true) {
                val kv = f.next() ?: break
                if (kv.startsWith("rbytes=")) out[0] = usatAdd(out[0], parseU64(kv.substring(7)) ?: 0)
                if (kv.startsWith("wbytes=")) out[1] = usatAdd(out[1], parseU64(kv.substring(7)) ?: 0)
            }
        }
        return out
    }

    /** The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path"). */
    fun cgroupV2Path(text: String): String? {
        for (line in lines(text)) if (line.startsWith("0::")) return line.substring(3)
        return null
    }

    /**
     * Increase of a counter that wraps at `max` (RAPL energy_uj): a counter
     * that went down wrapped once, unless the range is unknown or the previous
     * value lies above the stated maximum (then the delta is unknown: 0).
     */
    fun wrapDelta(cur: Long, prev: Long, max: Long): Long {
        if (!ult(cur, prev)) return cur - prev
        if (max == 0L || ult(max, prev)) return 0
        return usatAdd(cur, max - prev)
    }

    /** Topology of logical CPU `cpu` under `root`: core_id and physical_package_id. */
    class Topo(val core: Long, val pkg: Long)

    fun readCpuTopo(root: String, cpu: Int): Topo? {
        val p1 = "$root/cpu$cpu/topology/core_id"
        if (p1.length > 510) return null
        val cid = readSmall(p1, 16) ?: return null
        val pid = readSmall("$root/cpu$cpu/topology/physical_package_id", 16) ?: "0"
        return Topo(parseU64(cid) ?: 999999, parseU64(pid) ?: 0)
    }
}

/**
 * std.math.pow(f64, 10, e) for a whole e: Zig squares the significand (exact
 * for 10^0..10^22) and takes one reciprocal for negative e; this does the same.
 */
fun pow10(e: Double): Double {
    val n = kotlin.math.abs(e)
    if (n > 22 || n != kotlin.math.floor(n)) return kotlin.math.exp(e * kotlin.math.ln(10.0))
    var p = 1.0
    repeat(n.toInt()) { p *= 10.0 }
    return if (e < 0) 1.0 / p else p
}
