package vitals

// Development commands, not in the usage text: recode, rebuild-rollups,
// fuzz-chunks, fuzz-wal (as the C and Go ports have them) and Zig's
// bench-sample, bench-jobs, bench-procs.

object Dev {
    /** strtoull-like: the leading digits, or the default when there are none. */
    fun num(s: String?, def: Long): Long {
        if (s == null) return def
        var i = 0
        while (i < s.length && s[i] in '0'..'9') i++
        if (i == 0) return 0
        return parseUsize(s.substring(0, i)) ?: -1L
    }

    private fun intOpt(args: Cli.Args, name: String, def: Long): Long = args.opt(name)?.let { parseUsize(it) } ?: def

    /** Decode IN and re-encode it to OUT; report whether the bytes are identical. */
    fun recode(inp: String, outPath: String): Int {
        val data = try { Os.readFile(inp, 256L shl 20) } catch (e: VErr) {
            eprint("vitals: cannot read $inp\n")
            return 1
        }
        val cr = try { Store.ChunkReader.open(data) } catch (e: VErr) {
            eprint("vitals: $inp: Corrupt\n")
            return 1
        }
        val s = Codec.Scratch()
        val w = Store.ChunkWriter(s, cr.kind, cr.start, cr.interval, cr.slots)
        val n = cr.slots.toInt()
        val cols = Array(4) { LongArray(n) }
        try {
            while (true) {
                val e = cr.next() ?: break
                Store.decodeEntry(e, cols, n, s)
                w.addSeries(e.name, e.scale, if (e.ncols == 1) arrayOf(cols[0]) else cols, n)
            }
        } catch (e: VErr) {
            eprint("vitals: $inp: Corrupt\n")
            return 1
        }
        val f = w.finish()
        val slash = outPath.lastIndexOf('/')
        val dir = if (slash >= 0) outPath.substring(0, slash) else "."
        val name = if (slash >= 0) outPath.substring(slash + 1) else outPath
        val bytes = f.a.copyOf(f.len)
        writeAtomic(dir, name, bytes)
        val same = bytes.contentEquals(data)
        writeOutLine("$inp: ${data.size} -> ${f.len} bytes, ${if (same) "identical" else "DIFFERENT"}\n")
        return if (same) 0 else 3
    }

    private fun writeOutLine(s: String) {
        val o = Out()
        o.write(s)
        o.flush()
    }

    /** Re-derive the 1m and 15m tiers of SRC from its raw chunks into DST. */
    fun rebuildRollups(cfg: Config, src: String, dst: String): Int {
        val rdir = Store.tierDir(src, "raw")
        val s = Codec.Scratch()
        var done = 0
        for (st in Store.listChunks(rdir)) {
            val data = try { Store.readChunk(rdir, st) } catch (e: VErr) { continue }
            val cr = try { Store.ChunkReader.open(data) } catch (e: VErr) { continue }
            if (cr.kind != Store.Kind.raw) continue
            val raws = ArrayList<Store.RawSeries>()
            val n = cr.slots.toInt()
            while (true) {
                val e = cr.nextOrNull() ?: break
                val v = LongArray(n)
                try { Store.decodeEntry(e, arrayOf(v), n, s) } catch (x: VErr) { continue }
                raws.add(Store.RawSeries(e.name, e.scale, v))
            }
            for (t in arrayOf(cfg.tiers.m1, cfg.tiers.m15)) {
                try { Store.rollupInto(s, dst, t, cr.start, cr.interval, raws, null) } catch (e: VErr) {}
            }
            done++
        }
        writeOutLine("rolled up $done raw chunks into $dst\n")
        return 0
    }

    // ------------------------------------------------------------ fuzzing

    private var rng = 0L

    private fun rnd(): Long {
        rng += -0x61c8864680b583ebL // 0x9E3779B97F4A7C15
        var z = rng
        z = (z xor (z ushr 30)) * -0x40a7b892e31b1a47L // 0xBF58476D1CE4E5B9
        z = (z xor (z ushr 27)) * -0x6b2fb644ecceee15L // 0x94D049BB133111EB
        return z xor (z ushr 31)
    }

    private fun rndBelow(n: Int): Int = if (n == 0) 0 else java_urem(rnd(), n.toLong()).toInt()

    private fun java_urem(a: Long, b: Long): Long = (a.toULong() % b.toULong()).toLong()

    private val edge = intArrayOf(0, 1, 0x7f, 0x80, 0xff, 0xfe)

    /** 1..8 random edits (the C port's mutate). */
    private fun mutate(b: Buf, keepPrefix: Int) {
        val edits = 1 + rndBelow(8)
        for (k in 0 until edits) {
            if (b.len <= keepPrefix + 1) break
            val pos = keepPrefix + rndBelow(b.len - keepPrefix)
            when (rndBelow(6)) {
                0 -> b.a[pos] = (b.a[pos].toInt() xor (1 shl rndBelow(8))).toByte()
                1 -> b.a[pos] = rnd().toByte()
                2 -> b.a[pos] = edge[rndBelow(edge.size)].toByte()
                3 -> {
                    val n = 1 + rndBelow(8)
                    b.ensure(n)
                    b.a.copyInto(b.a, pos + n, pos, b.len)
                    for (i in 0 until n) b.a[pos + i] = rnd().toByte()
                    b.len += n
                }
                4 -> {
                    var n = 1 + rndBelow(8)
                    if (pos + n > b.len) n = b.len - pos
                    b.a.copyInto(b.a, pos, pos + n, b.len)
                    b.len -= n
                }
                else -> {
                    val n = 1 + rndBelow(10)
                    var i = 0
                    while (i < n && pos + i < b.len) {
                        b.a[pos + i] = (0x80 or rnd().toInt()).toByte()
                        i++
                    }
                }
            }
        }
    }

    fun fuzzChunks(from: String?, out: String?, iters: Long, seed: Long): Int {
        if (from == null) {
            eprint("usage: vitals fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]\n")
            return 2
        }
        rng = seed
        val tiers = arrayOf("raw", "1m", "15m")
        val seeds = ArrayList<Pair<ByteArray, String>>()
        for (t in tiers) {
            val dir = Store.tierDir(from, t)
            val starts = Store.listChunks(dir)
            var i = if (starts.size > 4) starts.size - 4 else 0
            while (i < starts.size && seeds.size < 64) {
                try { seeds.add(Pair(Store.readChunk(dir, starts[i]), t)) } catch (e: VErr) {}
                i++
            }
        }
        if (seeds.isEmpty()) {
            eprint("vitals: no chunks under $from\n")
            return 1
        }
        if (out != null) for (t in tiers) mkdirp(Store.tierDir(out, t))
        var decoded = 0L
        var rejected = 0L
        val b = Buf(1 shl 16)
        val s = Codec.Scratch()
        var cols = Array(4) { LongArray(0) }
        var it = 0L
        while (ult(it, iters)) {
            val sd = seeds[rndBelow(seeds.size)]
            b.clear()
            b.bytes(sd.first)
            if (b.len < 8) { it++; continue }
            b.len -= 4
            mutate(b, if (rndBelow(4) == 0) 0 else 4)
            b.u32(Crc.crc32(b.a, 0, b.len))
            var ok = false
            try {
                val cr = Store.ChunkReader.open(b.a, b.len)
                ok = true
                while (true) {
                    val e = cr.next() ?: break
                    val n = cr.slots.toInt()
                    if (cols[0].size < n) cols = Array(4) { LongArray(n) }
                    Store.decodeEntry(e, cols, n, s)
                }
            } catch (e: VErr) { ok = false }
            if (ok) decoded++ else rejected++
            if (out != null) {
                val name = "${1796000000L + it * 60}.vch"
                writeAtomic(Store.tierDir(out, sd.second), name, b.a.copyOf(b.len))
            }
            it++
        }
        val o = Out()
        o.write("${iters.toULong()} mutations: $decoded decoded, $rejected rejected, 0 crashes\n")
        if (out != null) {
            val tt = Tiers()
            for (t in arrayOf(tt.raw, tt.m1, tt.m15)) {
                val res = newResult(listOf("cpu", "mem.used", "load1"), 1796000000L, 1796000000L + iters * 60 + 30 * 86400L, 600, t.name)
                Store.queryFiles(out, t, res)
            }
            o.write("queried the corpus: ok\n")
        }
        o.flush()
        return 0
    }

    private fun walRec(w: Buf, p: Buf) {
        w.u32(p.len.toLong())
        w.u32(Crc.crc32(p.a, 0, p.len))
        w.bytes(p.a, 0, p.len)
    }

    /** WAL replay with CRC-valid mutated records (wild deltas, bad ids, huge counts). */
    fun fuzzWal(iters: Long, seed: Long): Int {
        rng = seed
        val root = "${Os.getenv("TMPDIR") ?: "/tmp"}/$IMPL_NAME-fuzzwal-${Os.getpid()}"
        var recovered = 0L
        var it = 0L
        while (ult(it, iters)) {
            mkdirp(root)
            val w = Buf(1024)
            val p = Buf(256)
            val hour = 1796594400L
            p.byte('H'.code)
            p.i64(hour)
            p.u32(1)
            walRec(w, p)
            val nser = 1 + rndBelow(6)
            for (i in 0 until nser) {
                p.clear()
                p.byte('D'.code)
                p.varint(i.toLong())
                p.varint(1L + rndBelow(100))
                p.lstr("s$i")
                walRec(w, p)
            }
            val nsamp = 1 + rndBelow(20)
            for (k in 0 until nsamp) {
                p.clear()
                p.byte('S'.code)
                p.varint(rndBelow(4000).toLong())
                p.varint(nser.toLong())
                for (i in 0 until nser) {
                    when (rndBelow(4)) {
                        0 -> p.varint(0)
                        1 -> p.varint(1L + rndBelow(100))
                        else -> p.varint(rnd())
                    }
                }
                if (rndBelow(3) == 0) mutate(p, 1)
                walRec(w, p)
            }
            if (rndBelow(4) == 0) {
                w.u32(50)
                w.byte(1)
            }
            writeAtomic(root, "wal", w.items())
            val reg = Registry()
            val db = Db.Db(root, Tiers(), reg)
            db.log = {}
            try {
                db.recover(hour + 4 * 3600)
                recovered++
            } catch (e: VErr) {}
            db.deinit()
            Store.rmTree(root)
            it++
        }
        val o = Out()
        o.write("${iters.toULong()} WAL replays: $recovered recovered, 0 crashes\n")
        o.flush()
        return 0
    }

    // ------------------------------------------------------------ benchmarks

    /** CPU per process scan and per `p` answer (main.zig benchProcs). */
    fun benchProcs(args: Cli.Args) {
        val n = intOpt(args, "-n", 10)
        val pause = args.opt("--sleep-ms")?.let { parseU32(it) } ?: 2000L
        val s = Procs.Scanner()
        s.scan(Os.monoNs(), 50.0)
        var scanNs = 0L
        var writeNs = 0L
        val b = Buf(1 shl 16)
        for (i in 0 until n) {
            Os.sleepMs(pause)
            val t0 = Os.threadCpuNs()
            s.scan(Os.monoNs(), 50.0)
            val t1 = Os.threadCpuNs()
            b.clear()
            s.write(b, Procs.Opts(Procs.Key.cpu, 70, false))
            scanNs += t1 - t0
            writeNs += Os.threadCpuNs() - t1
        }
        val o = Out()
        o.write("${s.list.size} processes (${s.unreadable} unreadable): scan ${scanNs / n / 1000} us CPU, answer (70 rows) ${writeNs / n / 1000} us CPU\n")
        o.flush()
    }

    /** CPU per job-tracker tick, by phase (main.zig benchJobs). */
    fun benchJobs(cfg: Config, args: Cli.Args) {
        val n = intOpt(args, "-n", 20)
        val reg = Registry()
        val col = newCollector(reg)
        val s = Sample()
        val tr = Jobs.Tracker(cfg, col)
        var t = Os.now()
        t -= floorMod(t, 2)
        for (k in 0 until 2) {
            s.reset(reg.count(), Os.now())
            col.sample(s)
            tr.tick(t, col)
            t += 2
            Os.sleepMs(1000)
        }
        Jobs.profNs.fill(0)
        for (k in 0 until n) {
            Os.sleepMs(2000)
            s.reset(reg.count(), Os.now())
            col.sample(s)
            tr.tick(t, col)
            t += 2
        }
        val o = Out()
        var total = 0L
        for (i in Jobs.profNs.indices) {
            o.write("${Jobs.profNames[i]}: ${Jobs.profNs[i] / n / 1000} us/tick\n")
            total += Jobs.profNs[i]
        }
        o.write("total: ${total / n / 1000} us/tick (${tr.jobs.size} jobs)\n")
        o.flush()
        tr.close()
        col.close()
    }

    /** Collector cost per sample (main.zig benchSample, without the per-collector profile). */
    fun benchSample(args: Cli.Args) {
        val n = intOpt(args, "-n", 20)
        val pause = args.opt("--sleep-ms")?.let { parseU32(it) } ?: 100L
        val reg = Registry()
        val col = newCollector(reg)
        val s = Sample()
        s.reset(reg.count(), Os.now())
        col.sample(s)
        val t0 = Os.monoNs()
        val r0 = Os.rusage()
        for (i in 0 until n) {
            Os.sleepMs(pause)
            s.reset(reg.count(), Os.now())
            col.sample(s)
        }
        val el = Os.monoNs() - t0 - n * pause * 1_000_000L
        val r1 = Os.rusage()
        val cpuUs = (r1.userUs - r0.userUs) + (r1.sysUs - r0.sysUs)
        val o = Out()
        o.write("${reg.count()} series, $n samples, avg ${el / n / 1000} us/sample wall, ${floorDiv(cpuUs, n)} us/sample CPU\n")
        for ((i, sr) in reg.list.withIndex()) {
            val v = s.get(i)
            if (v == MISSING) o.write("${sr.name}=-  ") else o.write("${sr.name}=$v/${sr.scale}  ")
        }
        o.write("\n")
        o.flush()
        col.close()
    }
}
