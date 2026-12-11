package vitals

// status.zig: `vitals status`, `vitals fsck` and the dev command chunk-stats.

object Status {
    private class TierUse {
        var files = 0
        var bytes = 0L
        var oldest = 0L
        var newest = 0L
        var fullBytes = 0L
        var fullFiles = 0
    }

    private fun path(p: String): String {
        if (p.length >= 1024) verr("NameTooLong")
        return p
    }

    private fun tierUse(root: String, tier: Tier, now: Long): TierUse {
        val dir = Store.tierDir(root, tier.name)
        val starts = Store.listChunks(dir)
        val u = TierUse()
        u.files = starts.size
        for ((i, s) in starts.withIndex()) {
            val size = Os.fileSize(path("$dir/$s.vch")) ?: 0
            u.bytes += size
            if (i == 0) u.oldest = s
            u.newest = s
            if (satAdd(s, tier.chunkSecs) <= now && i > 0) {
                u.fullBytes += size
                u.fullFiles++
            }
        }
        return u
    }

    private fun hb(v: Double): String = Report.humanBytesCap(v, 32)

    fun status(cfg: Config, args: Any?) {
        val out = Out()
        try {
            val now = Os.now()
            val sock = try { Proto.connect(cfg.socket) } catch (e: VErr) { null }
            if (sock != null) {
                val cn = Proto.Conn(sock)
                try {
                    val b = Buf(16)
                    val at = Proto.begin(b, Proto.REQ_INFO)
                    Proto.end(b, at)
                    cn.send(b)
                    val info = try { bs(cn.await(Proto.RESP_INFO, 3000)) } catch (e: VErr) { "" }
                    out.write("daemon     running (${cfg.socket})\n")
                    for (line in info.split('\n')) if (line.isNotEmpty()) out.write("  $line\n")
                } finally { cn.close() }
            } else out.write("daemon     not running (no answer on ${cfg.socket})\n")
            out.write("data       ${cfg.dataDir}\n")
            Os.fileSize(path("${cfg.dataDir}/wal"))?.let { out.write("wal        ${hb(it.toDouble())}\n") }
            val tiers = arrayOf(cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15)
            var projected = 0.0
            out.write("${"tier".padEnd(6)} ${"files".padStart(6)} ${"size".padStart(11)} ${"per day".padStart(12)} ${"oldest".padStart(17)}  retention\n")
            for (t in tiers) {
                val u = tierUse(cfg.dataDir, t, now)
                val perDay = if (u.fullFiles > 0) u.fullBytes.toDouble() / u.fullFiles.toDouble() * 86400.0 / t.chunkSecs.toDouble() else 0.0
                projected += perDay * floorDiv(t.retention, 86400).toDouble()
                out.write("${t.name.padEnd(6)} ${u.files.toString().padStart(6)} ${hb(u.bytes.toDouble()).padStart(11)} ${(if (u.fullFiles > 0) hb(perDay) else "-").padStart(12)} ${(if (u.files > 0) fmtLocal(u.oldest) else "-").padStart(17)}  ${floorDiv(t.retention, 86400)}d\n")
            }
            out.write("full-retention projection: ${hb(projected)} (from complete chunks so far)\n")
            val jdir = "${cfg.dataDir}/jobs"
            var jbytes = 0L
            var jfiles = 0
            Os.listDir(jdir)?.let { names ->
                for (n in names) {
                    jbytes += Os.fileSize(path("$jdir/$n")) ?: 0
                    jfiles++
                }
            }
            if (jfiles > 0) out.write("jobs       $jfiles files, ${hb(jbytes.toDouble())}\n")
        } finally { out.flush() }
    }

    /** Verify every chunk file: CRC, header and every column decodes. Returns the bad count. */
    fun fsck(cfg: Config): Int {
        val out = Out()
        try {
            val tiers = arrayOf(cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15)
            var bad = 0
            var total = 0
            val s = Codec.Scratch()
            var cols = Array(4) { LongArray(0) }
            for (t in tiers) {
                val dir = Store.tierDir(cfg.dataDir, t.name)
                val starts = Store.listChunks(dir)
                var nseries = 0L
                for (st in starts) {
                    total++
                    val data = try { Store.readChunk(dir, st) } catch (e: VErr) {
                        out.write("$dir/$st.vch: unreadable\n")
                        bad++
                        continue
                    }
                    val ok = run blk@{
                        val cr = try { Store.ChunkReader.open(data) } catch (e: VErr) { return@blk false }
                        if (cr.start != st || cr.interval != t.interval || cr.slots != t.slots()) {
                            out.write("$dir/$st.vch: header does not match tier (interval ${cr.interval}, slots ${cr.slots})\n")
                        }
                        while (true) {
                            val e = try { cr.next() } catch (x: VErr) { return@blk false } ?: break
                            val n = cr.slots.toInt()
                            if (cols[0].size < n) cols = Array(4) { LongArray(n) }
                            try { Store.decodeEntry(e, cols, n, s) } catch (x: VErr) { return@blk false }
                            nseries++
                        }
                        cr.seen == cr.nseries
                    }
                    if (!ok) {
                        out.write("$dir/$st.vch: CORRUPT\n")
                        bad++
                    }
                }
                out.write("${t.name.padEnd(4)} ${starts.size} chunks, $nseries series columns checked\n")
            }
            out.write("${total - bad} of $total chunk files OK\n")
            return bad
        } finally { out.flush() }
    }

    /** Development: per-series encoded size of one chunk file. */
    fun chunkStats(p: String) {
        val data = Os.readFile(path(p), 256L shl 20)
        val cr = Store.ChunkReader.open(data)
        val out = Out()
        try {
            val s = Codec.Scratch()
            val n = cr.slots.toInt()
            val cols = Array(4) { LongArray(n) }
            var total = 0L
            while (true) {
                val e = cr.next() ?: break
                Store.decodeEntry(e, cols, n, s)
                var present = 0
                var runs = 0
                var prev = MISSING
                for (i in 0 until n) {
                    val v = cols[0][i]
                    if (v != MISSING) present++
                    if (v != prev) runs++
                    prev = v
                }
                val mode = if (e.bodyLen > 0) e.data[e.bodyOff].toInt() and 0xff else 0
                out.write("${e.name.padEnd(20)} ${e.bodyLen.toString().padStart(6)} B  ${present.toString().padStart(5)} present  ${runs.toString().padStart(5)} changes  ${zfmt((e.bodyLen * 8).toDouble() / maxOf(present, 1).toDouble(), 2)} bits/value  mode $mode\n")
                total += e.bodyLen
            }
            out.write("total $total B of ${data.size} (header+names ${data.size - total})\n")
        } finally { out.flush() }
    }
}
