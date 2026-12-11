package vitals

// jobsview.zig: the jobs view (j) — agent-coord jobs running and ended in
// the last 24 h, from the daemon's `J` answer (JSON).
object Jobsview {
    const val MAX_ROWS = 48

    /** jobs.zig's messages (agent L owns jobs.zig; the TUI needs these texts). */
    const val MSG_OFF = "job tracking is off on this host (jobs = false in its vitals config)"
    const val MSG_OLD = "this host's vitals daemon does not track agent-coord jobs (an older version)"
    const val MSG_NO_AGENT_COORD = "agent-coord not found on this host (no state.json): no jobs to track"

    class Row {
        var lease = ""
        var label = ""
        var asWho = ""
        var locks = ""
        var wall = 0.0
        var resCores = 0.0
        /** bytes (agent-coord "mem") */
        var resMem = 0.0
        var coresNow: Double? = null
        var coresAvg = 0.0
        var coresP95 = 0.0
        /** MiB */
        var memNow: Double? = null
        /** bytes */
        var memPeak = 0.0
        /** MiB */
        var vram: Double? = null
        var vramPeak = 0.0
        var sm: Double? = null
        var smAvg = 0.0
        var watts: Double? = null
        var eWh = 0.0
        var end = 0.0
        /** NaN = no sample */
        val spark = FloatArray(60) { Float.NaN }
    }

    private val BLOCKS = intArrayOf(' '.code, 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588)
    private val TITLE = u8(" · jobs")
    private val CACHED = u8(" · cached ")
    private val LOADING = u8("loading…")
    private val FOOT_MAC = u8("j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a")
    private val FOOT = u8("j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM")
    private const val U64_MAX_F = 1.8446744073709552E19

    class View {
        var lastReqNs = 0L
        val live = ArrayList<Row>(MAX_ROWS)
        val done = ArrayList<Row>(MAX_ROWS)
        val nLive: Int get() = live.size
        val nDone: Int get() = done.size
        var have = false
        /** Last jobs answer as received (empty: none). */
        var raw = ByteArray(0)
        /** When the shown list was cached (restored), or 0 when fresh. */
        var cachedAt = 0L
        var price: Double? = null
        var currency = "$"
        /** The host is macOS: jobs are process trees. */
        var macos = false
        /** The daemon's config turns job tracking off (info `jobs=0`). */
        var off = false
        /** agent-coord's state.json exists on the host. */
        var agentCoord = true

        fun maybeRequest(cn: Proto.Conn) {
            val now = Os.monoNs()
            if (now - lastReqNs < 2_000_000_000L && lastReqNs != 0L) return
            lastReqNs = now
            val b = ByteArray(13)
            b[0] = 9
            b[4] = 'j'.code.toByte()
            val since = Os.now() - 86400
            for (k in 0 until 8) b[5 + k] = (since shr (8 * k)).toByte()
            try { cn.send(b) } catch (e: VErr) {}
        }

        /** A jobs answer from the daemon: fresh. */
        fun onJobs(payload: ByteArray) {
            raw = payload.copyOf()
            cachedAt = 0
            parse(bs(payload))
        }

        /** Show a cached answer saved at `saved` (marked with its age). */
        fun restore(payload: ByteArray, saved: Long) {
            raw = payload.copyOf()
            parse(bs(payload))
            cachedAt = if (have) saved else 0
        }

        /** Forget the shown list (host switch): loading until an answer comes. */
        fun reset() {
            have = false
            live.clear()
            done.clear()
            cachedAt = 0
            raw = ByteArray(0)
            lastReqNs = 0
        }

        fun parse(payload: String) {
            val v = Json.parseOrNull(payload) as? JVal.Obj ?: return
            agentCoord = v.get("agent_coord")?.let { !(it is JVal.Bool && !it.b) } ?: true
            fill(live, v.get("live"))
            fill(done, v.get("done"))
            // most recent first (stable, as std.mem.sort)
            done.sortWith { x, y -> if (x.end > y.end) -1 else if (y.end > x.end) 1 else 0 }
            live.sortWith { x, y -> val a = x.watts ?: 0.0; val b = y.watts ?: 0.0; if (a > b) -1 else if (b > a) 1 else 0 }
            have = true
        }

        private fun fill(rows: ArrayList<Row>, arr: JVal?) {
            rows.clear()
            val x = arr as? JVal.Arr ?: return
            for (o in x.items) {
                if (o !is JVal.Obj || rows.size == MAX_ROWS) continue
                val r = Row()
                r.lease = jstr(o.get("lease"))
                r.label = jstr(o.get("label"))
                r.asWho = jstr(o.get("as"))
                r.locks = jstr(o.get("locks"))
                r.wall = jnumOrNull(o.get("wall")) ?: 0.0
                r.resCores = jnumOrNull(o.get("res_cores")) ?: 0.0
                r.resMem = jnumOrNull(o.get("res_mem")) ?: 0.0
                r.coresAvg = jnumOrNull(o.get("cores_avg")) ?: 0.0
                r.coresP95 = jnumOrNull(o.get("cores_p95")) ?: 0.0
                r.memPeak = jnumOrNull(o.get("mem_peak")) ?: 0.0
                r.vramPeak = jnumOrNull(o.get("vram_peak")) ?: 0.0
                r.smAvg = jnumOrNull(o.get("sm_avg")) ?: 0.0
                r.eWh = jnumOrNull(o.get("e_wh")) ?: 0.0
                r.end = jnumOrNull(o.get("end")) ?: 0.0
                val nw = o.get("now")
                if (nw is JVal.Obj) {
                    r.coresNow = jnumOrNull(nw.get("cpu"))
                    r.memNow = jnumOrNull(nw.get("mem"))
                    r.vram = jnumOrNull(nw.get("vram"))
                    r.sm = jnumOrNull(nw.get("sm"))
                    r.watts = jnumOrNull(nw.get("w"))
                }
                val sp = o.get("spark")
                if (sp is JVal.Arr) {
                    for (i in sp.items.indices) {
                        if (i >= r.spark.size) break
                        r.spark[i] = jnumOrNull(sp.items[i])?.toFloat() ?: Float.NaN
                    }
                }
                rows.add(r)
            }
        }

        private fun name(r: Row): String = if (r.label.isNotEmpty()) r.label else r.lease

        private fun costStr(wh: Double): String {
            val p = price ?: return ""
            return fit(" $currency${zfmt(wh / 1000 * p, 2)}", 32)
        }

        /** `tracked`: null while the host's info is unknown, false when its daemon does not track jobs. */
        fun draw(s: Screen, host: String, connected: Boolean, tracked: Boolean?) {
            var y = 0
            s.text(0, y, host, Style.bold_, s.w)
            val hw = Tui.ulen(host)
            val tx = hw + s.text(hw, y, TITLE, Style.dim_, maxOf(0, s.w - hw))
            if (cachedAt != 0L && have) {
                val age = maxOf(0L, Os.now() - cachedAt)
                s.text(tx, y, fit(CACHED + age + "s ago", 48), Style.dim_, maxOf(0, s.w - tx))
            }
            y += 1
            if (!connected) {
                s.text(0, y + 1, "jobs need a daemon (vitals daemon)", Style.dim_, s.w)
                return
            }
            if (tracked == null) {
                s.text(0, y + 1, LOADING, Style.dim_, s.w)
                return
            }
            if (!tracked) {
                s.text(0, y + 1, if (off) MSG_OFF else MSG_OLD, Style.dim_, s.w)
                return
            }
            if (!have) {
                s.text(0, y + 1, LOADING, Style.dim_, s.w)
                return
            }
            val w = s.w
            s.repeat(0, y, 0x2500, w, Style.dim_)
            s.text(2, y, " running $nLive ", Style.bold_, w)
            y += 1
            if (nLive == 0) {
                s.text(0, y, if (agentCoord) "no agent-coord jobs running" else MSG_NO_AGENT_COORD, Style.dim_, w)
                y += 1
            }
            val nameW = minOf(28, w / 4)
            for (r in live) {
                if (y + 2 >= s.h) break
                s.text(0, y, name(r), Style.bold_, nameW)
                var x = nameW + 1
                val who = fmtCut(256, r.asWho + " " + r.lease)
                s.text(x, y, who, Style.dim_, maxOf(0, w - x))
                val wall = dur(r.wall)
                if (w > wall.length) s.text(w - wall.length, y, wall, Style.dim_, wall.length)
                y += 1
                val cn = r.coresNow ?: 0.0
                val pct: Double? = if (r.resCores > 0) cn / r.resCores * 100 else null
                val head = fit("CPU " + zfmt(cn, 2).padStart(5) + "/" + zfmt(r.resCores, 1).padEnd(4), 256)
                x = s.text(0, y, head, Tui.pctColor(pct), w)
                x += 1
                val sw = minOf(30, w / 4)
                var top = maxOf(r.resCores, 1.0).toFloat()
                for (q in r.spark) if (!q.isNaN()) top = maxOf(top, q)
                for (i in 0 until sw) {
                    val idx = r.spark.size - sw + i
                    val v = r.spark[idx]
                    if (v.isNaN()) continue
                    val lvl = clampU(zround((v / top * 8f).toDouble()), 8).toInt()
                    val sty = if (r.resCores > 0 && v.toDouble() > r.resCores * 1.05) Style.fgc(Color.red) else Style.fgc(Color.cyan)
                    s.put(x + i, y, BLOCKS[lvl], sty)
                }
                x += sw + 2
                val mem = fit("mem " + Tui.human((r.memNow ?: 0.0) * 1024 * 1024, "") + " pk " + Tui.human(r.memPeak, "") + "/" +
                    (if (r.resMem > 0) Tui.human(r.resMem, "") else "-"), 256)
                x += s.text(x, y, mem, Style.plain, maxOf(0, w - x)) + 2
                if (r.vram != null || r.vramPeak > 0) {
                    val g = fit("GPU ${zfmt(r.sm ?: 0.0, 0)}% " + Tui.human((r.vram ?: 0.0) * 1024 * 1024, ""), 256)
                    x += s.text(x, y, g, Tui.pctColor(r.sm), maxOf(0, w - x)) + 2
                }
                val pw = fit((r.watts?.let { Tui.wattsStr(it) } ?: "n/a") + " ${zfmt(r.eWh, 1)}Wh" + costStr(r.eWh), 256)
                if (w > x + pw.length) s.text(w - pw.length, y, pw, Style.fgc(Color.yellow), pw.length)
                else s.text(x, y, pw, Style.fgc(Color.yellow), maxOf(0, w - x))
                y += 1
            }
            if (y + 2 < s.h) {
                s.repeat(0, y, 0x2500, w, Style.dim_)
                s.text(2, y, " ended in 24h: $nDone ", Style.bold_, w)
                y += 1
            }
            for (r in done) {
                if (y + 1 >= s.h) break
                s.text(0, y, name(r), Style.plain, nameW)
                val tm = localTm(satI64(r.end))
                val line = fit(tm.hour.toString().padStart(2, '0') + ":" + tm.min.toString().padStart(2, '0') + " " + dur(r.wall).padStart(7) +
                    " cores ${zfmt(r.coresAvg, 1)}/${zfmt(r.resCores, 1)} p95 ${zfmt(r.coresP95, 1)}  pk " + Tui.human(r.memPeak, "") +
                    "  ${zfmt(r.eWh, 1)}Wh" + costStr(r.eWh), 256)
                val over = r.resCores > 0 && r.coresP95 > r.resCores * 1.1
                s.text(nameW + 1, y, line, if (over) Style.fgc(Color.yellow) else Style.dim_, maxOf(0, w - (nameW + 1)))
                y += 1
            }
            s.text(0, s.h - 1, if (macos) FOOT_MAC else FOOT, Style.dim_, w)
        }
    }

    /** sys.clampUsize for a u64 target: 0 for NaN/negative, else at most max (a u64 bit pattern when max is -1). */
    private fun clampU(v: Double, max: Long): Long {
        if (v.isNaN() || v <= 0) return 0
        if (max == -1L) return if (v >= U64_MAX_F) -1L else v.toULong().toLong()
        if (v >= max.toDouble()) return max
        return v.toLong()
    }

    /** "12m05s", "3h07m", "2d04h" (u64 seconds). */
    fun dur(sIn: Double): String {
        val s = clampU(sIn, -1L).toULong()
        val r = if (s < 3600UL) "${s / 60UL}m" + (s % 60UL).toString().padStart(2, '0') + "s"
        else if (s < 86400UL) "${s / 3600UL}h" + (s % 3600UL / 60UL).toString().padStart(2, '0') + "m"
        else "${s / 86400UL}d" + (s % 86400UL / 3600UL).toString().padStart(2, '0') + "h"
        return fit(r, 32, "?")
    }
}
