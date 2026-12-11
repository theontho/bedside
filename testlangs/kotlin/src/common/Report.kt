package vitals

// report.zig: `vitals summary`, `vitals jobs` and `vitals export`.
//
// Data comes from the daemon (local socket, or `--host` name/address), which
// includes the open hour; without a daemon the local chunk files are read
// directly (the last, unsealed hour is then missing).

object Report {
    /** Max buckets per series fetched for statistics. */
    const val MAX_BUCKETS = 50_000L

    /** Zig's @max on floats: a NaN operand gives the other one. */
    internal fun zmax(a: Double, b: Double): Double = if (a.isNaN()) b else if (b.isNaN()) a else maxOf(a, b)

    class Source(val cfg: Config) {
        var conn: Proto.Conn? = null
        var infoText = ""
        var names: List<String> = emptyList()
        var interval: Long = 1
        var label = ""

        fun get(key: String): String? {
            for (line in infoText.split('\n')) {
                val eq = line.indexOf('=')
                if (eq < 0) continue
                if (line.substring(0, eq) == key) return line.substring(eq + 1)
            }
            return null
        }

        fun num(key: String): Double? = parseF64(get(key) ?: return null)

        fun params(): Energy.Params = Energy.Params(num("baseline_watts") ?: 30.0, num("psu_efficiency") ?: 0.9)

        fun close() {
            conn?.close()
            conn = null
        }

        fun query(names: List<String>, start: Long, end: Long, step: Long): Proto.RFrame {
            val cn = conn
            if (cn != null) {
                val b = Buf(256)
                Proto.encodeQuery(b, start, end, step, names)
                cn.send(b)
                val payload = cn.await(Proto.RESP_RESULT, 60_000)
                val f = Proto.decodeResult(payload)
                if (f.series.size != names.size) verr("Corrupt")
                return f
            }
            Proto.checkQuery(start, end, step, names)
            val tier = Store.pickTier(cfg.tiers, start, step, Os.now())
            val res = newResult(names, start, end, step, tier.name)
            Store.queryFiles(cfg.dataDir, tier, res)
            return toFrame(res)
        }

        fun jobsJson(since: Long): String {
            val cn = conn
            if (cn != null) {
                val b = Buf(16)
                b.u32(9)
                b.byte('j'.code)
                b.i64(since)
                cn.send(b)
                return bs(cn.await(Proto.RESP_JOBS, 30_000))
            }
            val out = Buf(256)
            out.str("{\"live\":[],\"done\":[")
            Jobs.appendSummaries("${cfg.dataDir}/jobs", since, out)
            out.str("]}")
            return out.toBstr()
        }

        companion object {
            fun open(cfg: Config, hostArg: String?): Source {
                val s = Source(cfg)
                var addr = cfg.socket
                if (hostArg != null) {
                    addr = hostArg
                    for (ho in cfg.hosts) if (ho.name == hostArg) addr = ho.addr
                }
                val sock = try { Proto.connect(addr) } catch (e: VErr) { null }
                if (sock != null) {
                    var cn = Proto.Conn(sock)
                    s.conn = cn
                    try {
                        val b = Buf(16)
                        var at = Proto.begin(b, Proto.REQ_INFO)
                        Proto.end(b, at)
                        at = Proto.begin(b, Proto.REQ_SUBSCRIBE)
                        Proto.end(b, at)
                        cn.send(b)
                        s.infoText = bs(cn.await(Proto.RESP_INFO, 5000))
                        val dir = cn.await(Proto.RESP_DIRECTORY, 5000)
                        cn.close()
                        s.conn = null
                        cn = Proto.Conn(Proto.connect(addr))
                        s.conn = cn
                        val r = Reader(dir)
                        r.u32()
                        val n = r.u16()
                        val names = ArrayList<String>(n)
                        for (i in 0 until n) {
                            names.add(r.str16())
                            r.u32()
                        }
                        s.names = names
                    } catch (e: VErr) {
                        s.close()
                        throw e
                    }
                    s.interval = remoteInterval(s.num("interval"))
                    s.label = s.get("host") ?: addr
                } else {
                    if (hostArg != null) {
                        eprint("vitals: cannot connect to $addr\n")
                        verr("Connect")
                    }
                    s.names = localNames(cfg.dataDir)
                    s.interval = cfg.interval
                    s.label = "${hostname()} (files; open hour not included)"
                    val sb = StringBuilder()
                    sb.append("baseline_watts=${zfmt(cfg.baselineWatts)}\npsu_efficiency=${zfmt(cfg.psuEfficiency)}\ncurrency=${cfg.currency}\n")
                    cfg.pricePerKwh?.let { sb.append("price_per_kwh=${zfmt(it)}\n") }
                    s.infoText = sb.toString()
                }
                return s
            }
        }
    }

    fun toFrame(res: QResult): Proto.RFrame {
        val list = Array(res.series.size) { si ->
            val sr = res.series[si]
            val fs = Proto.RSeries(sr.name, if (sr.scale == 0L) 1 else sr.scale, res.nb)
            for (i in 0 until res.nb) {
                if (sr.n[i] == 0L) {
                    fs.n[i] = 0; fs.min[i] = Proto.NONE; fs.avg[i] = Proto.NONE; fs.max[i] = Proto.NONE
                } else {
                    fs.n[i] = minOf(sr.n[i], Int.MAX_VALUE.toLong()).toInt()
                    fs.min[i] = Proto.clamp32(sr.min[i])
                    fs.avg[i] = Proto.clamp32(satI64(zround(sr.sum[i] / sr.n[i].toDouble())))
                    fs.max[i] = Proto.clamp32(sr.max[i])
                }
            }
            fs
        }
        return Proto.RFrame(res.start, res.step, res.nb.toLong(), res.tier, list)
    }

    /** Series names from the newest raw chunks (no daemon running). */
    fun localNames(root: String): List<String> {
        val dir = Store.tierDir(root, "raw")
        val starts = Store.listChunks(dir)
        val list = ArrayList<String>()
        var i = starts.size
        var seen = 0
        while (i > 0 && seen < 3) {
            seen++
            i--
            val data = try { Store.readChunk(dir, starts[i]) } catch (e: VErr) { continue }
            val cr = try { Store.ChunkReader.open(data) } catch (e: VErr) { continue }
            while (true) {
                val e = cr.nextOrNull() ?: break
                if (e.name !in list) list.add(e.name)
            }
        }
        return list
    }

    /** The daemon's sampling interval, clamped to 1 s .. 1 day. */
    fun remoteInterval(v: Double?): Long = maxOf(1, clampUsize(v ?: 1.0, 86400))

    private fun real(v: Int, scale: Long): Double = v.toDouble() / maxOf(scale, 1).toDouble()

    fun pickStep(interval: Long, span: Long, cap: Long): Long {
        val per = floorDiv(satAdd(span, cap) - 1, cap)
        var step = per.coerceIn(interval, 365 * 86400L)
        step = if (step > 60) (step + 59) / 60 * 60 else (step + interval - 1) / interval * interval
        return step
    }

    private fun p2(v: Int) = v.toString().padStart(2, '0')

    fun fmtTime(t: Long): String {
        val tm = localTm(t)
        return "${(tm.year + 1900).toString().padStart(4, '0')}-${p2(tm.mon + 1)}-${p2(tm.mday)} ${p2(tm.hour)}:${p2(tm.min)}"
    }

    fun parseSince(argsSince: String?, default: String): Long {
        val txt = argsSince ?: default
        parseTime(txt, Os.now())?.let { return it }
        val d = parseDuration(txt)
        if (d == null) {
            eprint("vitals: bad --since '$txt' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n")
            verr("BadArgs")
        }
        return Os.now() - d
    }

    private fun jsonNum(out: Out, v: Double?) {
        if (v != null && v.isFinite()) out.write(zfmt(v, 3)) else out.write("null")
    }

    /** jobs.zig jsonStr. */
    fun jsonStr(b: Buf, s: String) {
        b.byte('"'.code)
        for (ch in s) {
            val c = ch.code and 0xff
            when {
                c == '"'.code -> b.str("\\\"")
                c == '\\'.code -> b.str("\\\\")
                c == '\n'.code -> b.str("\\n")
                c == '\r'.code -> b.str("\\r")
                c == '\t'.code -> b.str("\\t")
                c < 0x20 -> b.str("\\u" + c.toString(16).padStart(4, '0'))
                else -> b.byte(c)
            }
        }
        b.byte('"'.code)
    }

    private fun jsonStr(out: Out, s: String) {
        val b = Buf(s.length + 8)
        jsonStr(b, s)
        out.write(b.toBstr())
    }

    // ------------------------------------------------------------ summary

    class Stats(val name: String, val unit: String, val avg: Double, val p5: Double, val p50: Double, val p95: Double, val max: Double, val thr: Double?, val above: Double?)

    fun computeStats(s: Proto.RSeries, nb: Int): Stats? {
        val vals = DoubleArray(nb)
        var nv = 0
        var sum = 0.0
        var n = 0.0
        var mx = Double.NEGATIVE_INFINITY
        val thr = defaultThreshold(s.name)
        var above = 0.0
        for (i in 0 until nb) {
            if (s.n[i] <= 0) continue
            val v = real(s.avg[i], s.scale)
            val w = s.n[i].toDouble()
            vals[nv++] = v
            sum += v * w
            n += w
            mx = zmax(mx, real(s.max[i], s.scale))
            if (thr != null && v > thr) above += w
        }
        if (nv == 0) return null
        vals.sort(0, nv)
        fun q(p: Double): Double = vals[zround(p * (nv - 1).toDouble()).toInt()]
        return Stats(s.name, unitSuffix(unitOf(s.name)), sum / n, q(0.05), q(0.5), q(0.95), mx, thr, if (thr != null) 100 * above / n else null)
    }

    fun summaryWanted(name: String): Boolean = !name.startsWith("c.")

    class EnergyStats {
        var kwh = 0.0
        var coveredS = 0.0
        var avgW = 0.0
        var idleW: Double? = null
        var method: Energy.Method? = null
    }

    private fun look(f: Proto.RFrame, i: Int): (String) -> Double? = { name ->
        val s = f.find(name)
        if (s == null || s.n[i] <= 0) null else real(s.avg[i], s.scale)
    }

    private fun computeEnergy(src: Source, start: Long, end: Long, step: Long): EnergyStats {
        val inputs = Energy.inputs(src.names)
        val es = EnergyStats()
        if (inputs.isEmpty()) return es
        val f = src.query(inputs, start, end, step)
        val ws = ArrayList<Double>()
        val p = src.params()
        var j = 0.0
        for (i in 0 until f.nb.toInt()) {
            var n = 0
            for (s in f.series) n = maxOf(n, s.n[i])
            if (n <= 0) continue
            val wl = Energy.wall(look(f, i), src.names, p) ?: continue
            es.method = wl.method
            val secs = n.toDouble() * src.interval.toDouble()
            val covered = minOf(secs, step.toDouble())
            j += wl.w * covered
            es.coveredS += covered
            ws.add(wl.w)
        }
        es.kwh = j / 3.6e6
        if (es.coveredS > 0) es.avgW = j / es.coveredS
        if (ws.isNotEmpty()) {
            val a = ws.toDoubleArray()
            a.sort()
            es.idleW = a[zround(0.05 * (a.size - 1).toDouble()).toInt()]
        }
        return es
    }

    private val DOT = u8(" · ")
    private val ARROW = u8(" → ")

    fun summary(cfg: Config, host: String?, sinceArg: String?, asJson: Boolean) {
        val src = Source.open(cfg, host)
        try {
            summaryWith(src, sinceArg, asJson)
        } finally { src.close() }
    }

    private fun summaryWith(src: Source, sinceArg: String?, asJson: Boolean) {
        val now = Os.now()
        val startRaw = parseSince(sinceArg, "7d")
        val span = now - startRaw
        val step = pickStep(src.interval, span, MAX_BUCKETS)
        val start = startRaw - floorMod(startRaw, step)
        val stats = ArrayList<Stats>()
        var tier = ""
        var coverage = 0.0
        for (name in src.names) {
            if (!summaryWanted(name)) continue
            val f = src.query(listOf(name), start, now, step)
            tier = f.tier
            val nb = f.nb.toInt()
            if (name == "cpu") {
                var n = 0.0
                val s0 = f.series[0]
                for (i in 0 until nb) if (s0.n[i] > 0) n += s0.n[i].toDouble()
                val perBucket = step.toDouble() / src.interval.toDouble()
                coverage = 100 * n / (perBucket * f.nb.toDouble())
            }
            val st = computeStats(f.series[0], nb) ?: continue
            stats.add(st)
        }
        val es = computeEnergy(src, start, now, step)
        val price = src.num("price_per_kwh")
        val cur = src.get("currency") ?: "$"
        val out = Out()
        try {
            if (asJson) {
                out.write("{\"host\":")
                jsonStr(out, src.label)
                out.write(",\"start\":$start,\"end\":$now,\"step\":$step,\"tier\":")
                jsonStr(out, tier)
                out.write(",\"coverage_pct\":")
                jsonNum(out, coverage)
                out.write(",\"series\":[")
                for ((i, s) in stats.withIndex()) {
                    if (i > 0) out.write(",")
                    out.write("{\"name\":")
                    jsonStr(out, s.name)
                    out.write(",\"unit\":")
                    jsonStr(out, s.unit)
                    out.write(",\"avg\":"); jsonNum(out, s.avg)
                    out.write(",\"p5\":"); jsonNum(out, s.p5)
                    out.write(",\"p50\":"); jsonNum(out, s.p50)
                    out.write(",\"p95\":"); jsonNum(out, s.p95)
                    out.write(",\"max\":"); jsonNum(out, s.max)
                    out.write(",\"threshold\":")
                    jsonNum(out, s.thr)
                    out.write(",\"above_pct\":")
                    jsonNum(out, s.above)
                    out.write("}")
                }
                out.write("],\"energy\":{\"kwh\":")
                jsonNum(out, es.kwh)
                out.write(",\"avg_w\":")
                jsonNum(out, es.avgW)
                out.write(",\"covered_s\":")
                jsonNum(out, es.coveredS)
                out.write(",\"cost\":")
                jsonNum(out, if (price != null) es.kwh * price else null)
                out.write(",\"currency\":")
                jsonStr(out, cur)
                out.write(",\"idle_w\":")
                jsonNum(out, es.idleW)
                out.write(",\"idle_kwh_year\":")
                jsonNum(out, es.idleW?.let { it * 8.766 })
                out.write(",\"idle_cost_year\":")
                jsonNum(out, if (es.idleW != null && price != null) es.idleW!! * 8.766 * price else null)
                out.write(",\"method\":")
                jsonStr(out, es.method?.name ?: "none")
                out.write("}}\n")
                return
            }
            out.write("${src.label} $DOT ${fmtTime(start)}$ARROW${fmtTime(now)} $DOT coverage ${zfmt(coverage, 1)}% $DOT $tier tier, ${step}s buckets\n\n")
            out.write("${"series".padEnd(18)} ${"unit".padStart(6)} ${"avg".padStart(9)} ${"p5".padStart(9)} ${"p50".padStart(9)} ${"p95".padStart(9)} ${"max".padStart(9)}  time above\n")
            for (s in stats) {
                val above = if (s.above != null) "${zfmt(s.above, 1).padStart(5)}% >${zfmt(s.thr!!)}" else ""
                out.write("${s.name.padEnd(18)} ${s.unit.padStart(6)} ${zfmtw(s.avg, 1, 9)} ${zfmtw(s.p5, 1, 9)} ${zfmtw(s.p50, 1, 9)} ${zfmtw(s.p95, 1, 9)} ${zfmtw(s.max, 1, 9)}  $above\n")
            }
            out.write("\n")
            val m = es.method
            if (m != null) {
                out.write("energy   ${zfmt(es.kwh, 2)} kWh over ${zfmt(es.coveredS / 3600, 1)} h $DOT avg ${zfmt(es.avgW, 0)} W $DOT ${Energy.methodText(m)}\n")
                if (price != null) out.write("cost     $cur${zfmt(es.kwh * price, 2)} at $cur${zfmt(price)}/kWh\n")
                val w = es.idleW
                if (w != null) {
                    out.write("idle     floor (p5) ${zfmt(w, 0)} W $DOT ${zfmt(w * 8.766, 0)} kWh/year")
                    if (price != null) out.write("  ${u8("·")}  $cur${zfmt(w * 8.766 * price, 0)}/year")
                    out.write("\n")
                }
            } else out.write("energy   no power series recorded\n")
        } finally { out.flush() }
    }

    // ------------------------------------------------------------ jobs

    class JobRow(val key: String) {
        var count = 0L
        var live = 0L
        var wall = 0.0
        var resCoreS = 0.0
        var usedCoreS = 0.0
        var p95Max = 0.0
        var memPeak = 0.0
        var resMem = 0.0
        var vramPeak = 0.0
        var gpuS = 0.0
        var wh = 0.0
    }

    /** Group the daemon's `J` reply into rows; anything but an object is Corrupt. */
    fun jobRows(text: String, keyField: String?): ArrayList<JobRow> {
        val v = try { Json.parse(text) } catch (e: VErr) { verr("Corrupt") }
        if (v !is JVal.Obj) verr("Corrupt")
        val rows = ArrayList<JobRow>()
        for (part in arrayOf("live", "done")) {
            val arr = v.get(part) ?: continue
            if (arr !is JVal.Arr) continue
            for (o in arr.items) {
                if (o !is JVal.Obj) continue
                val key = if (keyField != null) jstr(o.get(keyField)) else jstr(o.get("lease"))
                var row: JobRow? = null
                if (keyField != null) for (r in rows) if (r.key == key) row = r
                if (row == null) {
                    row = JobRow(if (keyField == null && jstr(o.get("label")).isNotEmpty()) jstr(o.get("label")) else key)
                    rows.add(row)
                }
                val r = row
                val wall = jnum(o.get("wall"))
                r.count++
                if (part == "live") r.live++
                r.wall += wall
                r.resCoreS += jnum(o.get("res_cores")) * wall
                r.usedCoreS += jnum(o.get("cores_avg")) * wall
                r.p95Max = zmax(r.p95Max, jnum(o.get("cores_p95")))
                r.memPeak = zmax(r.memPeak, jnum(o.get("mem_peak")))
                r.resMem = zmax(r.resMem, jnum(o.get("res_mem")))
                r.vramPeak = zmax(r.vramPeak, jnum(o.get("vram_peak")))
                r.gpuS += jnum(o.get("gpu_active_s"))
                r.wh += jnum(o.get("e_wh"))
            }
        }
        return rows
    }

    const val MSG_OFF = "job tracking is off on this host (jobs = false in its vitals config)"
    const val MSG_NO_AGENT_COORD = "agent-coord not found on this host (no state.json): no jobs to track"

    fun jobs(cfg: Config, host: String?, sinceArg: String?, by: String?, asJson: Boolean) {
        val src = Source.open(cfg, host)
        try { jobsWith(src, sinceArg, by, asJson) } finally { src.close() }
    }

    private fun jobsWith(src: Source, sinceArg: String?, by: String?, asJson: Boolean) {
        val since = parseSince(sinceArg, "7d")
        val text = src.jobsJson(since)
        val out = Out()
        try {
            if (asJson && by == null) {
                out.write(text)
                out.write("\n")
                return
            }
            val keyField: String? = if (by != null) {
                if (by == "label" || by == "as" || by == "repo") by
                else if (by == "agent" || by == "requester") "as"
                else {
                    eprint("vitals: --by takes label, as (requester) or repo\n")
                    verr("BadArgs")
                }
            } else null
            val rows = jobRows(text, keyField)
            rows.sortWith { x, y -> if (x.wh > y.wh) -1 else if (y.wh > x.wh) 1 else 0 }
            val price = src.num("price_per_kwh")
            val cur = src.get("currency") ?: "$"
            if (asJson) {
                out.write("[")
                for ((i, r) in rows.withIndex()) {
                    if (i > 0) out.write(",")
                    out.write("{\"key\":")
                    jsonStr(out, r.key)
                    out.write(",\"jobs\":${r.count},\"live\":${r.live},\"wall_s\":${zfmt(r.wall, 0)},\"reserved_core_h\":${zfmt(r.resCoreS / 3600, 2)},\"used_core_h\":${zfmt(r.usedCoreS / 3600, 2)},\"cores_p95_max\":${zfmt(r.p95Max, 2)},\"mem_peak\":${zfmt(r.memPeak, 0)},\"res_mem\":${zfmt(r.resMem, 0)},\"vram_peak\":${zfmt(r.vramPeak, 0)},\"gpu_active_s\":${zfmt(r.gpuS, 0)},\"wh\":${zfmt(r.wh, 2)},\"cost\":")
                    jsonNum(out, if (price != null) r.wh / 1000 * price else null)
                    out.write("}")
                }
                out.write("]\n")
                return
            }
            out.write("${src.label} $DOT jobs since ${fmtTime(since)}${if (src.conn == null) " (finished jobs only)" else ""}\n\n")
            out.write("${(keyField ?: "job").padEnd(30)} ${"n".padStart(4)} ${"wall".padStart(8)} ${"core-h used/res".padStart(13)} ${"p95".padStart(5)} ${"mem peak/res".padStart(15)} ${"vram".padStart(7)} ${"gpu-h".padStart(6)} ${"energy".padStart(9)} ${"cost".padStart(8)}\n")
            for (r in rows) {
                val key = if (r.key.isEmpty()) "(none)" else utf8Prefix(r.key, 30)
                val core = "${zfmt(r.usedCoreS / 3600, 1)}/${zfmt(r.resCoreS / 3600, 1)}"
                val mem = "${bytes(r.memPeak)}/${if (r.resMem > 0) bytes(r.resMem) else "-"}"
                val vram = if (r.vramPeak > 0) bytes(r.vramPeak) else "-"
                val energy = "${zfmt(r.wh, 1)}Wh"
                val cost = if (price != null) "$cur${zfmt(r.wh / 1000 * price, 2)}" else "-"
                out.write("${key.padEnd(30)} ${r.count.toString().padStart(4)} ${dur(r.wall).padStart(8)} ${cut(core, 24).padStart(13)} ${zfmtw(r.p95Max, 1, 5)} ${cut(mem, 24).padStart(15)} ${vram.padStart(7)} ${zfmtw(r.gpuS / 3600, 1, 6)} ${cut(energy, 16).padStart(9)} ${cut(cost, 16).padStart(8)}${if (r.live > 0) "  (running)" else ""}\n")
            }
            if (rows.isEmpty()) out.write("${noJobsNote(text, src.get("jobs"))}\n")
        } finally { out.flush() }
    }

    /** std.fmt.bufPrint into a buffer of `cap` bytes: "" when it does not fit (Zig's `catch ""`). */
    private fun cut(s: String, cap: Int): String = if (s.length > cap) "" else s

    fun noJobsNote(text: String, jobsInfo: String?): String {
        if (jobsInfo == "0") return MSG_OFF
        val v = Json.parseOrNull(text) ?: return "no agent-coord jobs in this period"
        if (v is JVal.Obj) {
            val x = v.get("agent_coord")
            if (x is JVal.Bool && !x.b) return MSG_NO_AGENT_COORD
        }
        return "no agent-coord jobs in this period"
    }

    fun dur(sIn: Double): String {
        val s = satI64(zmax(sIn, 0.0)).toULong()
        if (s < 3600UL) return "${s / 60UL}m${(s % 60UL).toString().padStart(2, '0')}s"
        if (s < 86400UL * 2UL) return "${s / 3600UL}h${(s % 3600UL / 60UL).toString().padStart(2, '0')}m"
        return "${s / 86400UL}d${(s % 86400UL / 3600UL).toString().padStart(2, '0')}h"
    }

    private fun bytes(n: Double): String = humanBytesCap(zmax(n, 0.0), 16)

    /** sys.humanBytes into a buffer of `cap` bytes ("?" when it does not fit). */
    fun humanBytesCap(n: Double, cap: Int): String {
        val s = humanBytes(n)
        return if (s.length > cap) "?" else s
    }

    // ------------------------------------------------------------ export

    fun exportCsv(cfg: Config, host: String?, sinceArg: String?, untilArg: String?, stepArg: String?, seriesArg: String?, withWall: Boolean) {
        val src = Source.open(cfg, host)
        try { exportWith(src, sinceArg, untilArg, stepArg, seriesArg, withWall) } finally { src.close() }
    }

    private fun exportWith(src: Source, sinceArg: String?, untilArg: String?, stepArg: String?, seriesArg: String?, withWall: Boolean) {
        val startRaw = parseSince(sinceArg, "1d")
        val end = if (untilArg != null) (parseTime(untilArg, Os.now()) ?: verr("BadArgs")) else Os.now()
        if (end <= startRaw) verr("BadArgs")
        val span = end - startRaw
        if (!saneTime(startRaw) || !saneTime(end)) verr("BadArgs")
        var step: Long = if (stepArg != null) {
            val d = parseDuration(stepArg) ?: verr("BadArgs")
            if (d < 0 || d > 0xffffffffL) verr("BadArgs")
            d
        } else pickStep(src.interval, span, 200_000)
        step = maxOf(step, src.interval)
        if (floorDiv(span, step) > 200_000) step = pickStep(src.interval, span, 200_000)
        val start = startRaw - floorMod(startRaw, step)
        Proto.checkQuery(start, end, step, emptyList())
        val names = ArrayList<String>()
        if (seriesArg != null) {
            for (n in seriesArg.split(',')) if (n.isNotEmpty()) names.add(n)
        } else {
            for (n in src.names) if (summaryWanted(n)) names.add(n)
        }
        val nb = floorDiv(end - start + step - 1, step).toInt()
        val cols = Array(names.size) { DoubleArray(0) }
        for ((ci, n) in names.withIndex()) {
            val col = DoubleArray(nb) { Double.NaN }
            cols[ci] = col
            val f = src.query(listOf(n), start, end, step)
            val s = f.series[0]
            for (i in 0 until f.nb.toInt()) if (s.n[i] > 0 && i < nb) col[i] = real(s.avg[i], s.scale)
        }
        var wallCol: DoubleArray? = null
        if (withWall) {
            val inputs = Energy.inputs(src.names)
            if (inputs.isNotEmpty()) {
                val f = src.query(inputs, start, end, step)
                val wc = DoubleArray(nb) { Double.NaN }
                val p = src.params()
                for (i in 0 until minOf(nb.toLong(), f.nb).toInt()) {
                    val w = Energy.wall(look(f, i), src.names, p) ?: continue
                    wc[i] = w.w
                }
                wallCol = wc
            }
        }
        val out = Out()
        try {
            out.write("time,unix")
            for (n in names) out.write(",$n")
            if (wallCol != null) out.write(",wall_w")
            out.write("\n")
            val zd = ZDec()
            for (i in 0 until nb) {
                var any = false
                for (col in cols) any = any || !col[i].isNaN()
                if (!any) continue
                val t = start + i.toLong() * step
                val tm = localTm(t)
                // Formatted straight into the output buffer (as Zig's writer), one row at a time.
                val b = out.room(64 + 32 * cols.size)
                b.pad0(tm.year + 1900, 4); b.byte('-'.code); b.pad0(tm.mon + 1, 2); b.byte('-'.code); b.pad0(tm.mday, 2)
                b.byte('T'.code); b.pad0(tm.hour, 2); b.byte(':'.code); b.pad0(tm.min, 2); b.byte(':'.code); b.pad0(tm.sec, 2)
                b.byte(','.code); b.dec(t)
                for (col in cols) {
                    b.byte(','.code)
                    if (!col[i].isNaN()) zfmtInto(b, col[i], -1, zd)
                }
                if (wallCol != null) {
                    b.byte(','.code)
                    if (!wallCol[i].isNaN()) zfmtInto(b, wallCol[i], 1, zd)
                }
                b.byte('\n'.code)
                out.done()
            }
        } finally { out.flush() }
    }
}
