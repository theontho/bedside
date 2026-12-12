package vitals

// procs.zig: per-process statistics for the process panel (live only, never
// stored). Linux: /proc/<pid>/stat (+ io for our own processes), with stat
// and io files kept open between scans within an fd budget. macOS:
// proc_pid_rusage (+ nettop for network, on demand). See docs/PROTOCOL.md
// (`p` / `P`) for the text format.

object Procs {
    enum class Key { cpu, mem, disk, net, energy }

    val keyNames = arrayOf("cpu", "mem", "disk", "net", "energy")

    fun keyName(k: Key): String = keyNames[k.ordinal]

    fun keyFromName(s: String): Key? {
        for ((i, n) in keyNames.withIndex()) if (n == s) return Key.entries[i]
        return null
    }

    /** One process in a scan; rates are null when unknown. cpu and watts are f32 as in Zig. */
    class Proc(val pid: Int) {
        var cpu: Float? = null // % of one core
        var mem: Long? = null // bytes (u64)
        var rd: Double? = null
        var wr: Double? = null
        var rx: Double? = null
        var tx: Double? = null
        var watts: Float? = null
        var name: String = ""
            private set

        fun nameStr(): String = name
        @kotlin.jvm.JvmName("assignName") fun setName(s: String) { name = utf8Prefix(s, 32) }

        /** The value a sort key ranks by (higher first); -1 when unknown. */
        fun rank(k: Key): Double = when (k) {
            Key.mem -> mem?.toULong()?.toDouble() ?: -1.0
            Key.disk -> if (rd == null && wr == null) -1.0 else (rd ?: 0.0) + (wr ?: 0.0)
            Key.net -> if (rx == null && tx == null) -1.0 else (rx ?: 0.0) + (tx ?: 0.0)
            Key.energy -> watts?.toDouble() ?: -1.0
            else -> cpu?.toDouble() ?: -1.0
        }
    }

    /** Indices of the `n` highest-ranked processes for `k` (ties: lower pid); stable sort as Zig's std.mem.sort. */
    fun topN(list: List<Proc>, k: Key, n: Int): IntArray {
        val ranks = DoubleArray(list.size) { list[it].rank(k) }
        val idx = (0 until list.size).sortedWith { a, b ->
            val ra = ranks[a]
            val rb = ranks[b]
            if (ra != rb) { if (ra > rb) -1 else if (rb > ra) 1 else 0 } // NaN: neither is less
            else list[a].pid.compareTo(list[b].pid)
        }
        return IntArray(minOf(n, idx.size)) { idx[it] }
    }

    // ---------------------------------------------------------------- Linux parsers

    /** /proc/<pid>/stat fields. comm is text[commFrom until commTo] (as a String only through the String parseStat). */
    class StatFields {
        var commFrom = 0
        var commTo = 0
        var comm = ""
        var state = '?'
        var ppid = 0
        var ticks = 0L
        var threads = 0L
        var start = 0L
        var rssPages = 0L
    }

    /** Parse /proc/<pid>/stat (a String; tests and callers off the scan path). */
    fun parseStat(text: String): StatFields? {
        val b = text.toBytes()
        val st = StatFields()
        if (!parseStat(b, b.size, st)) return null
        st.comm = text.substring(st.commFrom, st.commTo)
        return st
    }

    /**
     * Parse b[0 until len] as /proc/<pid>/stat in place into `out` (no allocation); the
     * fields start after the last ')'. False when it is not one.
     */
    fun parseStat(b: ByteArray, len: Int, out: StatFields): Boolean {
        var open = -1
        for (k in 0 until len) if (b[k] == '('.code.toByte()) { open = k; break }
        if (open < 0) return false
        var close = -1
        for (k in len - 1 downTo 0) if (b[k] == ')'.code.toByte()) { close = k; break }
        if (close < 0) return false
        if (close < open || close + 2 > len) return false
        // the first 22 fields after the name, split on spaces and newlines (runs count as one);
        // only the ones used are kept, as (from, to) offsets
        var n = 0
        var i = close + 1
        var stateB = -1
        var ppidF = 0; var ppidT = 0
        var ut = 0L; var stt = 0L; var th = 0L; var startV = 0L; var rss = 0L
        while (n < 22) {
            while (i < len && (b[i] == SP || b[i] == NL)) i++
            if (i == len) break
            val f = i
            while (i < len && b[i] != SP && b[i] != NL) i++
            when (n) {
                0 -> stateB = if (i > f) b[f].toInt() and 0xff else -1
                1 -> { ppidF = f; ppidT = i }
                11 -> ut = statU64(b, f, i)
                12 -> stt = statU64(b, f, i)
                17 -> th = statU64(b, f, i)
                19 -> startV = statU64(b, f, i)
                21 -> rss = statU64(b, f, i)
            }
            n++
        }
        if (n < 22) return false
        out.commFrom = open + 1
        out.commTo = close
        out.state = if (stateB >= 0) stateB.toChar() else '?'
        val pp = parseI64(b, ppidF, ppidT)
        out.ppid = if (pp != null && pp >= Int.MIN_VALUE && pp <= Int.MAX_VALUE) pp.toInt() else 0
        out.ticks = usatAdd(ut, stt)
        out.threads = if (ult(th, 0xffffffffL)) th else 0xffffffffL
        out.start = startV
        out.rssPages = rss
        return true
    }

    private const val SP: Byte = 32
    private const val NL: Byte = 10

    private fun usatAdd(a: Long, b: Long): Long { val r = a + b; return if (ult(r, a)) -1L else r }

    /** A decimal u64 field; 0 when not a number or on overflow. */
    fun statU64(s: String): Long = s.toBytes().let { statU64(it, 0, it.size) }

    /** statU64 over b[from until to]. */
    fun statU64(b: ByteArray, from: Int, to: Int): Long {
        if (from >= to) return 0
        var v = 0uL
        for (k in from until to) {
            val ch = b[k].toInt()
            if (ch < '0'.code || ch > '9'.code) return parseU64Or(b, from, to, 0L)
            val d = (ch - '0'.code).toULong()
            if (v > (ULong.MAX_VALUE - d) / 10uL) return 0
            v = v * 10uL + d
        }
        return v.toLong()
    }

    /** std.fmt.parseInt(u64, s, 10) as a bit pattern (a '+' sign and '_' separators allowed). */
    fun parseUnsignedU64(s0: String): Long? {
        val b = s0.toBytes()
        return if (parseU64Ok(b, 0, b.size)) parseU64Or(b, 0, b.size, 0L) else null
    }

    /** std.fmt.parseInt(u64) of b[from until to] as a bit pattern, or `bad` when it is not one. */
    private fun parseU64Or(b: ByteArray, from: Int, to: Int, bad: Long): Long {
        if (!parseU64Ok(b, from, to)) return bad
        var p = from
        if (b[p] == '+'.code.toByte()) p++
        var v = 0uL
        while (p < to) {
            val ch = b[p++].toInt()
            if (ch == '_'.code) continue
            v = v * 10uL + (ch - '0'.code).toULong()
        }
        return v.toLong()
    }

    /** True when b[from until to] is a valid u64 for std.fmt.parseInt (digits, '+' sign, inner '_', no overflow). */
    private fun parseU64Ok(b: ByteArray, from: Int, to: Int): Boolean {
        var p = from
        if (p < to && b[p] == '+'.code.toByte()) p++
        if (p >= to || b[p] == '_'.code.toByte() || b[to - 1] == '_'.code.toByte()) return false
        var v = 0uL
        while (p < to) {
            val ch = b[p++].toInt()
            if (ch == '_'.code) continue
            if (ch < '0'.code || ch > '9'.code) return false
            val d = (ch - '0'.code).toULong()
            if (v > (ULong.MAX_VALUE - d) / 10uL) return false
            v = v * 10uL + d
        }
        return true
    }

    /** parseI64 (std.fmt.parseInt(i64)) over b[from until to]; null when not a number. */
    fun parseI64(b: ByteArray, from: Int, to: Int): Long? {
        if (from >= to) return null
        var i = from
        var neg = false
        if (b[i] == '-'.code.toByte() || b[i] == '+'.code.toByte()) {
            neg = b[i] == '-'.code.toByte()
            i++
            if (to - from == 1) return null
        }
        val start = i
        if (b[to - 1] == '_'.code.toByte()) return null
        var v = 0L
        while (i < to) {
            val d = b[i] - '0'.code.toByte()
            if (d < 0 || d > 9) {
                if (b[i] == '_'.code.toByte() && i > start) { i++; continue }
                return null
            }
            if (v < (Long.MIN_VALUE + d) / 10) return null
            v = v * 10 - d
            i++
        }
        if (!neg) {
            if (v == Long.MIN_VALUE) return null
            return -v
        }
        return v
    }

    /** read_bytes and write_bytes from /proc/<pid>/io. */
    fun parseIo(text: String): LongArray? {
        val b = text.toBytes()
        val out = LongArray(2)
        return if (parseIo(b, b.size, out)) out else null
    }

    private val RB = "read_bytes:".encodeToByteArray()
    private val WB = "write_bytes:".encodeToByteArray()

    private fun startsAt(b: ByteArray, at: Int, end: Int, k: ByteArray): Boolean {
        if (end - at < k.size) return false
        for (j in k.indices) if (b[at + j] != k[j]) return false
        return true
    }

    /** parseIo over b[0 until len] in place: read_bytes and write_bytes into out[0], out[1]; false when either is missing or bad. */
    fun parseIo(b: ByteArray, len: Int, out: LongArray): Boolean {
        var have0 = false
        var have1 = false
        var ls = 0
        while (ls <= len) {
            var le = ls
            while (le < len && b[le] != NL) le++
            for (k in 0 until 2) {
                val key = if (k == 0) RB else WB
                if (!startsAt(b, ls, le, key)) continue
                var f = ls + key.size
                var t = le
                while (f < t && (b[f] == SP || b[f] == TAB)) f++
                while (t > f && (b[t - 1] == SP || b[t - 1] == TAB)) t--
                val ok = parseU64Ok(b, f, t)
                if (ok) out[k] = parseU64Or(b, f, t, 0L)
                if (k == 0) have0 = ok else have1 = ok
            }
            ls = le + 1
        }
        return have0 && have1
    }

    private const val TAB: Byte = 9

    /** Real uid from /proc/<pid>/status. */
    fun parseStatusUid(text: String): Long? = text.toBytes().let { parseStatusUid(it, it.size) }

    /** Real uid from /proc/<pid>/status in b[0 until len], in place. */
    fun parseStatusUid(b: ByteArray, len: Int): Long? {
        var ls = 0
        while (ls <= len) {
            var le = ls
            while (le < len && b[le] != NL) le++
            if (startsAt(b, ls, le, UID)) {
                var f = ls + UID.size
                while (f < le && (b[f] == SP || b[f] == TAB)) f++
                if (f == le) return null
                var t = f
                while (t < le && b[t] != SP && b[t] != TAB) t++
                val v = parseUnsigned(b, f, t, 0xffffffffL)
                return if (v < 0) null else v
            }
            ls = le + 1
        }
        return null
    }

    private val UID = "Uid:".encodeToByteArray()

    /** parseUnsigned (std.fmt.parseInt for an unsigned type up to `max`) over b[from until to]; -1 when not one. */
    private fun parseUnsigned(b: ByteArray, from: Int, to: Int, max: Long): Long {
        if (from >= to) return -1
        var i = from
        var neg = false
        if (b[i] == '+'.code.toByte() || b[i] == '-'.code.toByte()) { neg = b[i] == '-'.code.toByte(); i++; if (to - from == 1) return -1 }
        val start = i
        if (b[to - 1] == '_'.code.toByte()) return -1
        var v = 0L
        while (i < to) {
            val d = b[i] - '0'.code.toByte()
            if (d < 0 || d > 9) {
                if (b[i] == '_'.code.toByte() && i > start) { i++; continue }
                return -1
            }
            if (neg && d != 0) return -1
            if (v > (max - d) / 10) return -1
            v = v * 10 + d
            i++
        }
        return v
    }

    private fun clean(ch: Char): Char = if (ch.code < 0x20 || ch.code == 0x7f) ' ' else ch

    /** /proc/<pid>/cmdline as one line, controls replaced, at most `cap` bytes. */
    fun cmdline(raw: String, cap: Int): String {
        var e = raw.length
        while (e > 0 && raw[e - 1].code == 0) e--
        val n = minOf(e, cap)
        val sb = StringBuilder(n)
        for (i in 0 until n) sb.append(clean(raw[i]))
        return utf8Prefix(sb.toString(), n)
    }

    /** macOS KERN_PROCARGS2 buffer: the arguments joined by spaces, at most `cap` bytes. */
    fun procArgs2(raw: ByteArray, len: Int, cap: Int): String {
        if (len < 4) return ""
        val argc = rdI32(raw, 0)
        var i = 4
        while (i < len && raw[i].toInt() != 0) i++
        while (i < len && raw[i].toInt() == 0) i++
        val sb = StringBuilder()
        var k = 0
        while (k < argc && i < len && sb.length < cap) {
            if (k > 0) sb.append(' ')
            while (i < len && raw[i].toInt() != 0 && sb.length < cap) {
                sb.append(clean((raw[i].toInt() and 0xff).toChar()))
                i++
            }
            i++
            k++
        }
        return utf8Prefix(sb.toString(), sb.length)
    }

    class NettopLine(val pid: Int, val rx: Long, val tx: Long)

    /** One line of nettop -P -L 1 -x -J bytes_in,bytes_out: "name.pid,in,out,". */
    fun parseNettopLine(line: String): NettopLine? {
        val it = line.split(',')
        val who = it[0]
        val dot = who.lastIndexOf('.')
        if (dot < 0) return null
        val pid = parseI64(who.substring(dot + 1))?.takeIf { it >= Int.MIN_VALUE && it <= Int.MAX_VALUE } ?: return null
        if (it.size < 3) return null
        val rx = parseUnsignedU64(it[1]) ?: return null
        val tx = parseUnsignedU64(it[2]) ?: return null
        return NettopLine(pid.toInt(), rx, tx)
    }

    // ---------------------------------------------------------------- wire format

    class Opts(val key: Key = Key.cpu, val n: Int = 20, val args: Boolean = true)

    /** Header fields of a `P` answer. */
    class Header {
        var sort = Key.cpu
        val keys = BooleanArray(keyNames.size)
        var energyEst = false
        var procs = 0L
        var unreadable = 0L
        var window = 0.0
        var interval = 0.0

        fun reset() {
            sort = Key.cpu; keys.fill(false); energyEst = false; procs = 0; unreadable = 0; window = 0.0; interval = 0.0
        }
    }

    class Row {
        var pid = 0
        var user = ""
        var cpu: Double? = null
        var mem: Double? = null
        var rd: Double? = null
        var wr: Double? = null
        var rx: Double? = null
        var tx: Double? = null
        var watts: Double? = null
        var name = ""
        var args = ""

        fun rank(k: Key): Double = when (k) {
            Key.mem -> mem ?: -1.0
            Key.disk -> if (rd == null && wr == null) -1.0 else (rd ?: 0.0) + (wr ?: 0.0)
            Key.net -> if (rx == null && tx == null) -1.0 else (rx ?: 0.0) + (tx ?: 0.0)
            Key.energy -> watts ?: -1.0
            else -> cpu ?: -1.0
        }
    }

    private fun optNum(s: String): Double? {
        if (s.isEmpty() || s == "-") return null
        val v = parseF64(s) ?: return null
        return if (v.isFinite()) v else null
    }

    /** Parse a `P` payload into `hdr` and `rows` (filled from 0); the row count. */
    fun parse(text: String, hdr: Header, rows: Array<Row>): Int {
        hdr.reset()
        val lines = text.split('\n')
        var li = 0
        while (li < lines.size) {
            val line = lines[li++]
            if (line.isEmpty()) break
            val eq = line.indexOf('=')
            if (eq < 0) continue
            val k = line.substring(0, eq)
            val v = line.substring(eq + 1)
            when (k) {
                "sort" -> hdr.sort = keyFromName(v) ?: Key.cpu
                "keys" -> for (nm in v.split(',')) keyFromName(nm)?.let { hdr.keys[it.ordinal] = true }
                "energy" -> hdr.energyEst = v == "est"
                "procs" -> hdr.procs = parseUsize(v) ?: 0
                "unreadable" -> hdr.unreadable = parseUsize(v) ?: 0
                "window" -> hdr.window = optNum(v) ?: 0.0
                "interval" -> hdr.interval = optNum(v) ?: 0.0
            }
        }
        var n = 0
        while (li < lines.size) {
            val line = lines[li++]
            if (n == rows.size) break
            if (line.isEmpty()) continue
            val f = line.split('\t')
            fun at(i: Int): String? = if (i < f.size) f[i] else null
            val r = Row()
            r.pid = parseI64(f[0])?.takeIf { it >= Int.MIN_VALUE && it <= Int.MAX_VALUE }?.toInt() ?: continue
            r.user = at(1) ?: ""
            r.cpu = optNum(at(2) ?: "")
            r.mem = optNum(at(3) ?: "")
            r.rd = optNum(at(4) ?: "")
            r.wr = optNum(at(5) ?: "")
            r.rx = optNum(at(6) ?: "")
            r.tx = optNum(at(7) ?: "")
            r.watts = optNum(at(8) ?: "")
            r.name = at(9) ?: ""
            r.args = at(10) ?: ""
            rows[n++] = r
        }
        return n
    }

    private fun field(out: Buf, s: String) {
        for (ch in s) out.byte(if (ch == '\t' || ch == '\n' || ch == '\r') ' '.code else ch.code)
    }

    private fun num(out: Buf, v: Double?, digits: Int) {
        if (v == null || !v.isFinite()) { out.str("-"); return }
        out.str(zfmt(v, digits))
    }

    /** Write one row (see parse for the column order). */
    fun writeRow(out: Buf, p: Proc, user: String, args: String) {
        out.str("${p.pid}\t")
        field(out, user); out.byte('\t'.code)
        num(out, p.cpu?.toDouble(), 1); out.byte('\t'.code)
        num(out, p.mem?.toULong()?.toDouble(), 0); out.byte('\t'.code)
        num(out, p.rd, 0); out.byte('\t'.code)
        num(out, p.wr, 0); out.byte('\t'.code)
        num(out, p.rx, 0); out.byte('\t'.code)
        num(out, p.tx, 0); out.byte('\t'.code)
        num(out, p.watts?.toDouble(), 3); out.byte('\t'.code)
        field(out, p.nameStr()); out.byte('\t'.code)
        field(out, args); out.byte('\n'.code)
    }

    // ---------------------------------------------------------------- users

    /** uid -> user name, cached (getpwuid once per uid). */
    class Users {
        private val map = HashMap<Long, String>()
        fun name(uid: Long): String = map.getOrPut(uid) {
            val pw = Os.userName(uid.toInt())
            if (pw != null) utf8Prefix(pw, 23) else uid.toString()
        }
    }

    // ---------------------------------------------------------------- scan period

    const val PERIOD_SMALL_NS: Long = 2_000_000_000L
    const val PERIOD_LARGE_NS: Long = 4_000_000_000L
    const val LARGE_ABOVE: Long = 1100
    const val SMALL_BELOW: Long = 900

    fun nextPeriod(cur: Long, procs: Long): Long {
        if (cur == PERIOD_LARGE_NS) return if (procs < SMALL_BELOW) PERIOD_SMALL_NS else PERIOD_LARGE_NS
        return if (procs > LARGE_ABOVE) PERIOD_LARGE_NS else PERIOD_SMALL_NS
    }

    /** Mean CPU package power over a scan window (the Linux energy split). */
    class PowerMean {
        var sum = 0.0
        var n = 0L
        fun add(w: Double?) {
            val x = w ?: return
            if (!x.isFinite()) return
            sum += x
            n++
        }
        fun take(fallback: Double?): Double? {
            val r = if (n > 0) sum / n.toDouble() else fallback
            sum = 0.0
            n = 0
            return r
        }
    }

    // ---------------------------------------------------------------- scanner

    class Prev(val start: Long, val cpu: Long) {
        var rd: Long? = null
        var wr: Long? = null
        var energy: Long? = null
        var ioDenied = false
        var statFd: VFile? = null
        var ioFd: VFile? = null
    }

    private const val NO_DTICKS = -1L

    /** A scanner of `root` (another proc root in tests; Linux only). */
    class Scanner(val root: String = "/proc") {
        val list = ArrayList<Proc>()
        val dticks = ArrayList<Long>()
        var prev = HashMap<Int, Prev>()
        var next = HashMap<Int, Prev>()
        var lastNs = 0L
        var windowS = 0.0
        var unreadable = 0L
        var periodNs = PERIOD_SMALL_NS
        val users = Users()
        var energyEst = Os.isLinux
        // Linux
        var procOk = false
        /** The proc root opened once; every per-process file is opened relative to it (openat). */
        private var procFd = -1
        var page = 4096L
        var openFds = 0L
        var fdBudget = 0L
        // macOS
        var tbNum = 1L
        var tbDen = 1L
        var netUntilNs = 0L
        var netLastNs = 0L
        var netPrev = HashMap<Int, LongArray>()
        val netRates = HashMap<Int, DoubleArray>()
        var netOk = false
        private var argsBuf: ByteArray? = null
        /** proc_pid_rusage v6 works on this kernel */
        var v6Ok = false
        private val ri = LongArray(80)
        private val buf = ByteArray(1024)
        private val ib = ByteArray(512)
        private val st = StatFields()
        private val io2 = LongArray(2)
        private val sb2 = ByteArray(2048)
        private val cb = ByteArray(512)

        init {
            if (Os.isLinux) {
                procFd = Os.openDirFd(root)
                procOk = procFd >= 0
                val ps = Os.pageSize()
                if (ps > 0) page = ps
                // room for a stat fd per process, leaving 512 for clients and collectors
                val lim = Os.raiseNofile(16384)
                if (lim >= 0) fdBudget = maxOf(minOf(lim, 16384L) - 512, 0)
            }
            if (Os.isMacos) {
                val tb = Darwin.machTimebase()
                if (tb != null && tb[1] > 0) {
                    tbNum = tb[0]
                    tbDen = tb[1]
                }
                netOk = Os.isExecutable("/usr/bin/nettop")
            }
        }

        private fun closeFds(m: HashMap<Int, Prev>) {
            for (v in m.values) {
                v.statFd = dropFd(v.statFd)
                v.ioFd = dropFd(v.ioFd)
            }
        }

        private fun dropFd(f: VFile?): VFile? {
            if (f == null) return null
            try { f.close() } catch (_: Throwable) {}
            if (openFds > 0) openFds--
            return null
        }

        /** Close every kept file (Zig's deinit). */
        fun close() {
            closeFds(prev)
            closeFds(next)
            Os.closeFd(procFd)
            procFd = -1
            procOk = false
        }

        /** Forget previous readings; the period is kept. */
        fun reset() {
            closeFds(prev)
            prev.clear()
            lastNs = 0
            windowS = 0.0
        }

        fun periodNow(): Long = if (windowS == 0.0) PERIOD_SMALL_NS else periodNs

        fun due(nowNs: Long, slackNs: Long): Boolean = lastNs == 0L || usatSub(nowNs, lastNs) + slackNs >= periodNow()

        fun keys(): BooleanArray {
            val k = BooleanArray(keyNames.size) { true }
            k[Key.net.ordinal] = Os.isMacos && netOk
            return k
        }

        fun keysText(): String {
            val sb = StringBuilder()
            for ((i, on) in keys().withIndex()) if (on) {
                if (sb.isNotEmpty()) sb.append(',')
                sb.append(keyNames[i])
            }
            return sb.toString()
        }

        /** Read every process; rates are against the previous scan. */
        fun scan(nowNs: Long, cpuW: Double?) {
            val dt = if (lastNs > 0 && nowNs > lastNs) (nowNs - lastNs).toDouble() / 1e9 else 0.0
            list.clear()
            next.clear()
            unreadable = 0
            if (Os.isLinux) scanLinux(dt, cpuW)
            else if (Os.isMacos) scanMac(dt)
            else if (Os.isWindows) scanWindows(dt)
            closeFds(prev) // processes that are gone
            val t = prev; prev = next; next = t
            windowS = dt
            lastNs = nowNs
            periodNs = nextPeriod(periodNs, list.size + unreadable)
            if (Os.isMacos && nowNs < netUntilNs && usatSub(nowNs, netLastNs) >= 4900L * 1_000_000L) sampleNet(nowNs)
            if (Os.isMacos && netRates.isNotEmpty() && nowNs < netUntilNs) {
                for (p in list) netRates[p.pid]?.let { r -> p.rx = r[0]; p.tx = r[1] }
            }
        }

        /** One pread from offset 0 into b: the byte count, or -1 on error. */
        private fun preadOnce(f: VFile, b: ByteArray): Int = try { f.pread(b, 0, b.size, 0) } catch (e: VErr) { -1 }

        private fun scanLinux(dt: Double, cpuW: Double?) {
            if (!procOk) return
            val names = Os.listDir(root) ?: return
            dticks.clear()
            var totalDticks = 0L
            for (name in names) {
                if (name.isEmpty() || name[0] !in '0'..'9') continue
                val pid = parseI64(name)?.takeIf { it <= Int.MAX_VALUE }?.toInt() ?: continue
                val oldp = prev[pid]
                // the stat fd kept from the last scan (a read fails once its process is gone), else open it
                var fd: VFile? = null
                var n = -1
                if (oldp != null && oldp.statFd != null) {
                    fd = oldp.statFd
                    oldp.statFd = null
                    n = preadOnce(fd!!, buf)
                    if (n < 0) {
                        try { fd.close() } catch (_: Throwable) {}
                        if (openFds > 0) openFds--
                        fd = null
                    }
                }
                if (n < 0) {
                    fd = Os.openAtRd(procFd, "$name/stat") ?: continue
                    n = preadOnce(fd, buf)
                    if (n < 0 || openFds >= fdBudget) {
                        fd.close()
                        fd = null
                    } else openFds++
                }
                if (n < 0) continue
                if (!parseStat(buf, n, st)) {
                    if (fd != null) {
                        fd.close()
                        if (openFds > 0) openFds--
                    }
                    continue
                }
                val p = Proc(pid)
                p.mem = st.rssPages * page
                p.setName(bs(buf, st.commFrom, minOf(st.commTo - st.commFrom, 33))) // utf8Prefix(name, 32) looks at byte 32
                val same = oldp != null && oldp.start == st.start
                val old = if (same) oldp!! else Prev(0, 0)
                val np = Prev(st.start, st.ticks)
                np.statFd = fd
                var dtk = NO_DTICKS
                if (same) {
                    dtk = usatSub(st.ticks, old.cpu)
                    if (dt > 0) {
                        totalDticks += dtk
                        p.cpu = (dtk.toULong().toDouble() / 100.0 / dt * 100).toFloat()
                    }
                }
                val idle = same && st.ticks == old.cpu && !old.ioDenied
                if (idle) {
                    np.rd = old.rd
                    np.wr = old.wr
                    np.ioDenied = old.ioDenied
                    np.ioFd = old.ioFd
                    oldp!!.ioFd = null
                    if (dt > 0 && np.rd != null) {
                        p.rd = 0.0
                        p.wr = 0.0
                    }
                } else if (!(same && old.ioDenied)) {
                    val ioN = readIo(if (same) oldp else null, name, np)
                    if (ioN >= 0) {
                        if (parseIo(ib, ioN, io2)) {
                            np.rd = io2[0]
                            np.wr = io2[1]
                            val r0 = old.rd
                            val w0 = old.wr
                            if (same && dt > 0 && r0 != null && w0 != null) {
                                p.rd = usatSub(io2[0], r0).toULong().toDouble() / dt
                                p.wr = usatSub(io2[1], w0).toULong().toDouble() / dt
                            }
                        }
                    } else np.ioDenied = true
                } else np.ioDenied = true
                next[pid] = np
                list.add(p)
                dticks.add(dtk)
            }
            // energy estimate: package power split by each process's CPU time
            if (cpuW != null && totalDticks != 0L && dt > 0) {
                for (i in list.indices) {
                    val dtk = dticks[i]
                    if (dtk == NO_DTICKS) continue
                    val share = dtk.toULong().toDouble() / totalDticks.toULong().toDouble()
                    list[i].watts = (share * cpuW).toFloat()
                }
            }
        }

        /**
         * /proc/<pid>/io into `ib` through the kept fd of the same process, else a fresh open (kept
         * within the budget only for a process seen before): the byte count, or -1.
         */
        private fun readIo(old: Prev?, name: String, keep: Prev): Int {
            if (old != null && old.ioFd != null) {
                val f = old.ioFd!!
                old.ioFd = null
                val n = preadOnce(f, ib)
                if (n >= 0) {
                    keep.ioFd = f
                    return n
                }
                try { f.close() } catch (_: Throwable) {}
                if (openFds > 0) openFds--
            }
            val f = Os.openAtRd(procFd, "$name/io") ?: return -1
            val n = preadOnce(f, ib)
            if (n < 0) {
                f.close()
                return -1
            }
            if (old != null && openFds < fdBudget) {
                keep.ioFd = f
                openFds++
            } else f.close()
            return n
        }

        private fun scanMac(dt: Double) {
            val pids = Darwin.listAllPids()
            for (pid in pids) {
                if (pid <= 0) continue
                var energyOk = true
                if (!MacApi.procPidRusage(pid, 6, ri)) {
                    energyOk = false
                    // macOS before 14 has no v6; once v6 worked, a failure means no access
                    if (v6Ok || !MacApi.procPidRusage(pid, 4, ri)) {
                        unreadable++
                        continue
                    }
                }
                if (energyOk) v6Ok = true
                val cpuNs = (usatAdd(ri[0], ri[1]).toULong() * tbNum.toULong() / tbDen.toULong()).toLong()
                val energy: Long? = if (energyOk && ri[40] != 0L) ri[40] else if (ri[31] != 0L) ri[31] else null
                val p = Proc(pid)
                p.mem = ri[7]
                val np = Prev(ri[8], cpuNs)
                np.rd = ri[16]
                np.wr = ri[17]
                np.energy = energy
                val old = prev[pid]
                if (old != null && old.start == np.start && dt > 0) {
                    p.cpu = (usatSub(cpuNs, old.cpu).toULong().toDouble() / 1e9 / dt * 100).toFloat()
                    p.rd = usatSub(ri[16], old.rd ?: 0).toULong().toDouble() / dt
                    p.wr = usatSub(ri[17], old.wr ?: 0).toULong().toDouble() / dt
                    val e0 = old.energy
                    if (energy != null && e0 != null) p.watts = (usatSub(energy, e0).toULong().toDouble() / 1e9 / dt).toFloat()
                }
                next[pid] = np
                list.add(p)
            }
        }

        private fun scanWindows(dt: Double) {
            val procs = WinApi.scanProcs() ?: return
            for (wp in procs) {
                if (wp.pid <= 0) continue
                val p = Proc(wp.pid)
                p.setName(wp.name)
                p.mem = wp.workingSet
                val cpuNs = wp.cpuTicks100ns * 100L
                val np = Prev(0L, cpuNs)
                np.rd = wp.readBytes
                np.wr = wp.writeBytes
                val old = prev[wp.pid]
                if (old != null && dt > 0) {
                    p.cpu = (usatSub(cpuNs, old.cpu).toULong().toDouble() / 1e9 / dt * 100).toFloat()
                    p.rd = usatSub(wp.readBytes, old.rd ?: 0).toULong().toDouble() / dt
                    p.wr = usatSub(wp.writeBytes, old.wr ?: 0).toULong().toDouble() / dt
                }
                next[wp.pid] = np
                list.add(p)
            }
        }

        /** Per-process network bytes from one run of nettop (macOS). */
        private fun sampleNet(nowNs: Long) {
            if (!Os.isMacos || !netOk) return
            val dt = if (netLastNs > 0) (nowNs - netLastNs).toDouble() / 1e9 else 0.0
            netLastNs = nowNs
            val out = runCapture(listOf("/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"), 1500) ?: return
            val cur = HashMap<Int, LongArray>()
            netRates.clear()
            for (line in out.split('\n')) {
                val e = parseNettopLine(line) ?: continue
                cur[e.pid] = longArrayOf(e.rx, e.tx)
                if (dt > 0) netPrev[e.pid]?.let { p ->
                    netRates[e.pid] = doubleArrayOf(usatSub(e.rx, p[0]).toULong().toDouble() / dt, usatSub(e.tx, p[1]).toULong().toDouble() / dt)
                }
            }
            netPrev = cur
        }

        /** Keep network sampling on while a client sorts by network. */
        fun wantNet(nowNs: Long) {
            if (!Os.isMacos || !netOk) return
            val was = nowNs < netUntilNs
            netUntilNs = nowNs + 10 * 1_000_000_000L
            if (!was) {
                netLastNs = 0
                sampleNet(nowNs)
            }
        }

        /** Answer: header, then the top `o.n` rows for `o.key`. */
        fun write(out: Buf, o: Opts) {
            out.str("sort=${keyName(o.key)}\nkeys=${keysText()}\nenergy=${if (energyEst) "est" else "measured"}\nprocs=${list.size + unreadable}\nunreadable=$unreadable\nwindow=${zfmt(windowS, 2)}\ninterval=${periodNs / 1_000_000_000L}\n\n")
            val top = topN(list, o.key, minOf(o.n, 500))
            for (i in top) {
                val p = list[i]
                var user = ""
                var args = ""
                if (Os.isLinux) {
                    val sn = readAt("${p.pid}/status", sb2, false)
                    if (sn >= 0) parseStatusUid(sb2, sn)?.let { uid -> user = users.name(uid) }
                    if (o.args) {
                        val cn = readAt("${p.pid}/cmdline", cb, true)
                        if (cn >= 0) args = cmdline(bs(cb, 0, cn), 512)
                    }
                } else if (Os.isMacos) {
                    MacApi.procName64(p.pid)?.let { nm -> p.setName(nm) }
                    val si = Darwin.procPidinfo(p.pid, 13, 0, 64)
                    if (si != null) {
                        user = users.name(rdU32(si, 36))
                        if (p.name.isEmpty()) {
                            var n = 0
                            while (n < 16 && si[16 + n].toInt() != 0) n++
                            p.setName(bs(si, 16, n))
                        }
                    }
                    if (o.args) {
                        // the argument area includes the environment: it can be far over a page
                        val ab = argsBuf ?: ByteArray(256 * 1024).also { argsBuf = it }
                        val len = MacApi.sysctlInto(intArrayOf(1, 49, p.pid), ab, ab.size)
                        if (len >= 0) args = procArgs2(ab, len.toInt(), 512)
                    }
                } else if (Os.isWindows) {
                    user = Os.userName(0) ?: "SYSTEM"
                }
                writeRow(out, p, user, args)
            }
        }

        /** A file under the proc root (openat on its fd) into b: one pread (`all` false) or read until full or EOF; the byte count, or -1. */
        private fun readAt(rel: String, b: ByteArray, all: Boolean): Int {
            if (!procOk) return -1
            val f = Os.openAtRd(procFd, rel) ?: return -1
            try {
                if (!all) return preadOnce(f, b)
                var n = 0
                while (n < b.size) {
                    val r = try { f.pread(b, n, b.size - n, n.toLong()) } catch (e: VErr) { return -1 }
                    if (r == 0) break
                    n += r
                }
                return n
            } finally { f.close() }
        }
    }

    /** Run a program (no shell, empty environment) and collect its stdout, waiting at most `ms`. */
    fun runCapture(argv: List<String>, ms: Long): String? {
        val ch = Os.spawn(argv, emptyList()) ?: return null
        val out = Buf(8192)
        try {
            val deadline = Os.monoNs() + ms * 1_000_000L
            val b = ByteArray(8192)
            while (true) {
                val now = Os.monoNs()
                if (now >= deadline) break
                val n = ch.readTimeout(b, 0, b.size, ((deadline - now) / 1_000_000L + 1).toInt())
                if (n <= 0) break
                out.bytes(b, 0, n)
                if (out.len > 4 shl 20) break
            }
        } finally {
            ch.closePipes()
            if (ch.tryWait() == null) {
                ch.kill(SIGKILL)
                ch.waitFor()
            }
        }
        return out.toBstr()
    }
}
