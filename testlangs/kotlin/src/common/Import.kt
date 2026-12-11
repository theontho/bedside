package vitals

// import.zig: `vitals import-host-telemetry DIR`: import the archives of the
// older Python host-telemetry collector (DIR/raw, 1m, 15m holding
// YYYY-MM-DD.htz (xz) and .csv files). See import.zig for the rules.

object Import {
    class Segment(val specs: List<String>, var cols: Array<LongArray>) {
        fun rows(): Int = if (cols.isNotEmpty()) cols[0].size else 0
    }

    class Table {
        var host = ""
        val segments = ArrayList<Segment>()
    }

    fun specName(spec: String): String {
        val i = spec.indexOf('/')
        return if (i >= 0) spec.substring(0, i) else spec
    }

    fun specScale(spec: String): Long {
        val i = spec.indexOf('/')
        if (i < 0) return 1
        return maxOf(1, parseU32(spec.substring(i + 1)) ?: 1)
    }

    /** Timestamps an archive may hold: 1970 to about 2514. */
    const val MAX_IMPORT_TIME: Long = 1L shl 34

    /** std.fmt.parseInt(i64 or u64, s, 10) with Zig's error names (InvalidCharacter, Overflow). */
    fun zParseInt(s: String, unsigned: Boolean = false): Long = zParseInt(s, 0, s.length, unsigned)

    /** zParseInt over s[from until to], in place. */
    fun zParseInt(s: String, from: Int, to: Int, unsigned: Boolean = false): Long {
        if (from >= to) verr("InvalidCharacter")
        var neg = false
        var p = from
        if (s[p] == '+' || s[p] == '-') {
            neg = s[p] == '-'
            p++
        }
        if (p == to) verr("InvalidCharacter")
        if (s[p] == '_' || s[to - 1] == '_') verr("InvalidCharacter")
        var acc = 0L
        while (p < to) {
            val c = s[p++]
            if (c == '_') continue
            val d = c - '0'
            if (d < 0 || d > 9) verr("InvalidCharacter")
            if (acc != 0L) {
                if (unsigned) {
                    if (acc.toULong() > ULong.MAX_VALUE / 10UL) verr("Overflow")
                    acc *= 10
                } else {
                    if (acc > Long.MAX_VALUE / 10 || acc < Long.MIN_VALUE / 10) verr("Overflow")
                    acc *= 10
                }
            } else if (neg) {
                if (unsigned && d != 0) verr("Overflow")
                acc = -d.toLong()
                continue
            }
            if (unsigned) {
                val r = acc + d
                if (ult(r, acc)) verr("Overflow")
                acc = r
            } else if (neg) {
                if (acc < Long.MIN_VALUE + d) verr("Overflow")
                acc -= d
            } else {
                if (acc > Long.MAX_VALUE - d) verr("Overflow")
                acc += d
            }
        }
        return acc
    }

    private class LongList {
        var a = LongArray(16)
        var n = 0
        fun add(v: Long) {
            if (n == a.size) a = a.copyOf(a.size * 2)
            a[n++] = v
        }
        fun toArray(): LongArray = a.copyOf(n)
    }

    /** Lines of a text as index ranges (std.mem.splitScalar(text, '\n')): [ls, le) after next(). */
    private class Lines(val text: String) {
        var pos = 0
        var ls = 0
        var le = 0
        fun next(): Boolean {
            if (pos > text.length) return false
            ls = pos
            val nl = text.indexOf('\n', pos)
            le = if (nl < 0) text.length else nl
            pos = le + 1
            return true
        }
        fun str(): String = text.substring(ls, le)
        fun startsWith(p: String): Boolean = text.startsWith(p, ls) && le - ls >= p.length
    }

    /** Parse decompressed .htz text or live .csv text. Fields are parsed over index ranges, in place. */
    fun parseTable(text: String, archive: Boolean): Table {
        val t = Table()
        val ln = Lines(text)
        var cur: Segment? = null
        var grow: Array<LongList> = emptyArray()
        val grows = ArrayList<Array<LongList>>()
        val vals = LongArray(512)
        while (ln.next()) {
            if (ln.le == ln.ls) continue
            if (text[ln.ls] == '#') {
                if (ln.startsWith("#ht1")) {
                    for (word in ln.str().split(' ')) if (word.startsWith("host=")) t.host = word.substring(5)
                } else if (ln.startsWith("#cols ")) {
                    val specs = text.substring(ln.ls + 6, ln.le).split(',')
                    val seg = Segment(specs, Array(specs.size) { LongArray(0) })
                    grow = if (archive) emptyArray() else Array(specs.size) { LongList() }
                    grows.add(grow)
                    t.segments.add(seg)
                    cur = seg
                    if (archive) {
                        if (!ln.next()) verr("Corrupt")
                        if (!ln.startsWith("#rows ")) verr("Corrupt")
                        var rb = ln.ls + 6
                        var re = ln.le
                        while (rb < re && (text[rb] == ' ' || text[rb] == '\r')) rb++
                        while (re > rb && (text[re - 1] == ' ' || text[re - 1] == '\r')) re--
                        val nrows = zParseInt(text, rb, re, unsigned = true)
                        if (nrows < 0 || nrows > Int.MAX_VALUE - 16) verr("OutOfMemory")
                        for (ci in seg.cols.indices) {
                            if (!ln.next()) verr("Corrupt")
                            // A line holds at most len+1 fields; more rows than that ends Corrupt below.
                            val col = LongArray(minOf(nrows, (ln.le - ln.ls + 1).toLong()).toInt())
                            var prev = 0L
                            var k = 0L
                            if (nrows > 0) {
                                var fs = ln.ls
                                while (true) {
                                    var fe = text.indexOf(',', fs)
                                    if (fe < 0 || fe > ln.le) fe = ln.le
                                    if (k >= nrows) verr("Corrupt")
                                    if (fe == fs) {
                                        col[k.toInt()] = MISSING
                                    } else {
                                        val delta = zParseInt(text, fs, fe)
                                        val r = prev + delta
                                        if (((prev xor r) and (delta xor r)) < 0) verr("Corrupt")
                                        prev = r
                                        col[k.toInt()] = prev
                                    }
                                    k++
                                    if (fe == ln.le) break
                                    fs = fe + 1
                                }
                            }
                            if (k != nrows) verr("Corrupt")
                            seg.cols[ci] = col
                        }
                    }
                }
                continue
            }
            if (archive) continue
            val seg = cur ?: continue
            var n = 0
            var ok = true
            var fs = ln.ls
            while (true) {
                var fe = text.indexOf(',', fs)
                if (fe < 0 || fe > ln.le) fe = ln.le
                if (n >= vals.size) { ok = false; break }
                if (fe == fs) vals[n] = MISSING
                else {
                    vals[n] = try { zParseInt(text, fs, fe) } catch (e: VErr) { ok = false; break }
                }
                n++
                if (fe == ln.le) break
                fs = fe + 1
            }
            if (!ok || n != seg.specs.size || vals[0] == MISSING) continue
            for (i in grow.indices) grow[i].add(vals[i])
        }
        for ((si, sg) in t.segments.withIndex()) {
            val g = grows[si]
            if (g.isNotEmpty() || !archive) for (i in g.indices) sg.cols[i] = g[i].toArray()
        }
        for (sg in t.segments) if (sg.cols.isNotEmpty()) for (ts in sg.cols[0]) {
            if (ts < 0 || ts >= MAX_IMPORT_TIME) verr("Corrupt")
        }
        return t
    }

    class Target(val name: String, val scale: Long, val mul: Double = 1.0)

    private val fixed = arrayOf(
        arrayOf("cpu", "cpu", "10"), arrayOf("usr", "cpu.usr", "1"), arrayOf("sys", "cpu.sys", "1"),
        arrayOf("iow", "cpu.iow", "1"), arrayOf("nic", "cpu.nice", "1"), arrayOf("load1", "load1", "100"),
        arrayOf("run", "procs.run", "1"), arrayOf("blk", "procs.blk", "1"), arrayOf("forks", "forks", "1"),
        arrayOf("mused", "mem.used", "1"), arrayOf("mavail", "mem.avail", "1"), arrayOf("mcache", "mem.cache", "1"),
        arrayOf("swap", "swap.used", "1"), arrayOf("zorig", "zram.orig", "1"), arrayOf("zmem", "zram.mem", "1"),
        arrayOf("arc", "arc.size", "1"), arrayOf("therm", "thermal", "1"), arrayOf("batt", "batt", "1"),
        arrayOf("ac", "ac", "1"), arrayOf("procs", "procs", "1"),
    )

    /** host-telemetry metric -> vitals series (null = drop). */
    fun mapName(name: String): Target? {
        for (f in fixed) if (name == f[0]) return Target(f[1], f[2].toLong())
        if (name.startsWith("st.")) {
            val rest = name.substring(3)
            val full = rest.endsWith("f")
            val base = if (full) rest.substring(0, rest.length - 1) else rest
            return Target("psi.$base${if (full) ".f" else ""}", 1, 0.1)
        }
        if (name.startsWith("psi.")) return null
        if (name.startsWith("ag.")) return Target(name, 1)
        if (name.startsWith("t.")) return Target(name, 1)
        if ((name.startsWith("d.") && !name.endsWith(".io")) || name.startsWith("n.")) return Target(name, 1)
        if (name == "p.in" || name == "p.batt") return Target("ht.$name", 10)
        if (name.startsWith("p.")) return Target(name, 10)
        if (name.length > 3 && name[0] == 'g' && name[1] in '0'..'9') return Target(name, if (name.endsWith(".pw")) 10 else 1)
        return Target("ht.$name", 0)
    }

    fun convert(v: Long, fromScale: Long, tgt: Target): Long {
        val scale = if (tgt.scale == 0L) fromScale else tgt.scale
        if (scale == fromScale && tgt.mul == 1.0) return v
        val real = v.toDouble() / maxOf(fromScale, 1).toDouble() * tgt.mul
        return satI64(zround(real * scale.toDouble()))
    }

    class Stats {
        var hours = 0L
        var skipped = 0L
        var rawChunks = 0L
        var bucketsFiles = 0L
        var rows = 0L
    }

    private fun checkLen(p: String, err: String = "NameTooLong"): String {
        if (p.length >= 1024) verr(err)
        return p
    }

    fun run(cfg: Config, srcDir: String) {
        mkdirp(cfg.dataDir)
        val lock = Os.lockFile(checkLen("${cfg.dataDir}/lock"))
        if (lock == null) {
            eprint("vitals: the daemon is using ${cfg.dataDir}; stop it first (or import into another --data directory)\n")
            verr("BadArgs")
        }
        val scratch = Codec.Scratch()
        val batch = Store.Batch(cfg.dataDir)
        val st = Stats()
        val out = Out()
        try {
            val rawDays = ArrayList<String>()
            val m1Days = ArrayList<String>()
            val now = Os.now()
            val me = hostname()
            for (tierName in arrayOf("raw", "1m", "15m")) {
                val dir = "$srcDir/$tierName"
                if (dir.length > 1024) verr("NoSpaceLeft")
                val files = (Os.listDir(dir) ?: emptyList()).filter { it.length == 14 && (it.endsWith(".htz") || it.endsWith(".csv")) }.sorted()
                for (name in files) {
                    val day = name.substring(0, 10)
                    if (tierName != "raw") {
                        var covered = day in rawDays
                        if (tierName == "15m") covered = covered || day in m1Days
                        if (covered) continue
                    }
                    val path = checkLen("$dir/$name")
                    val blob = try { Os.readFile(path, 1L shl 30) } catch (e: VErr) {
                        out.write("$path: ${e.name}\n")
                        continue
                    }
                    val archive = name.endsWith(".htz")
                    val text = if (archive) {
                        try { Xz.text(blob) } catch (e: VErr) {
                            out.write("$path: ${e.name}\n")
                            continue
                        }
                    } else bs(blob)
                    val table = try { parseTable(text, archive) } catch (e: VErr) {
                        out.write("$path: ${e.name}\n")
                        continue
                    }
                    if (table.host.isNotEmpty() && table.host != me) {
                        out.write("note: $name was recorded on host '${table.host}', importing into this host's data\n")
                    }
                    var nrows = 0L
                    for (sg in table.segments) nrows += sg.rows()
                    st.rows += nrows
                    if (tierName == "raw") {
                        rawDays.add(day)
                        importRaw(cfg, scratch, table, now, st, batch)
                    } else {
                        if (tierName == "1m") m1Days.add(day)
                        val targets = if (tierName == "1m") listOf(cfg.tiers.m1, cfg.tiers.m15) else listOf(cfg.tiers.m15)
                        importBuckets(cfg, scratch, table, targets, now, st, batch)
                    }
                    if (batch.pending.size >= Store.Batch.LIMIT) batch.flush()
                    out.write("$tierName/$name: $nrows rows\n")
                }
            }
            batch.flush()
            out.write("imported ${st.rows} rows: ${st.hours} raw hours (${st.rawChunks} raw chunks written, ${st.skipped} hours skipped because vitals already has them), ${st.bucketsFiles} rollup-only files\n")
        } finally {
            batch.deinit()
            out.flush()
        }
    }

    private class Mapped(val tgt: Target, val fromScale: Long)

    private fun mapSegment(sg: Segment): Array<Mapped?> = Array(sg.specs.size) { i ->
        val sp = sg.specs[i]
        val name = specName(sp)
        if (i == 0 || name == "n" || name.endsWith("~max")) null
        else mapName(name)?.let { Mapped(it, specScale(sp)) }
    }

    fun importRaw(cfg: Config, scratch: Codec.Scratch, t: Table, now: Long, st: Stats, batch: Store.Batch) {
        val iv = cfg.tiers.raw.interval
        val slots = cfg.tiers.raw.slots().toInt()
        var lo = Long.MAX_VALUE
        var hi = Long.MIN_VALUE
        for (sg in t.segments) if (sg.rows() > 0) {
            lo = minOf(lo, sg.cols[0][0])
            hi = maxOf(hi, sg.cols[0][sg.rows() - 1])
        }
        if (lo > hi) return
        val maps = t.segments.map { mapSegment(it) }
        val cursor = IntArray(t.segments.size)
        val rawDir = Store.tierDir(cfg.dataDir, "raw")
        mkdirp(rawDir)
        var h = lo - floorMod(lo, 3600)
        while (h <= hi) {
            if (h + 3600 > now - floorMod(now, 3600)) break
            val exists = Os.exists(batch.path(rawDir, Store.chunkName(h)))
            val raws = ArrayList<Store.RawSeries>()
            var any = false
            for ((si, sg) in t.segments.withIndex()) {
                val m = maps[si]
                val times = sg.cols[0]
                var r = cursor[si]
                while (r < times.size && times[r] < h) r++
                val first = r
                while (r < times.size && times[r] < h + 3600) r++
                cursor[si] = r
                if (r == first || exists) continue
                for (ci in m.indices) {
                    val mp = m[ci] ?: continue
                    val scale = if (mp.tgt.scale == 0L) mp.fromScale else mp.tgt.scale
                    var slotVals: LongArray? = null
                    for (rs in raws) if (rs.name == mp.tgt.name) slotVals = rs.vals
                    if (slotVals == null) {
                        val v = LongArray(slots) { MISSING }
                        raws.add(Store.RawSeries(mp.tgt.name, scale, v))
                        slotVals = v
                    }
                    for (row in first until r) {
                        val v = sg.cols[ci][row]
                        if (v == MISSING) continue
                        val slotI = floorDiv(times[row] - h, iv)
                        if (slotI < 0 || slotI >= slots) continue
                        slotVals[slotI.toInt()] = convert(v, mp.fromScale, mp.tgt)
                        any = true
                    }
                }
            }
            if (exists) {
                st.skipped++
                h += 3600
                continue
            }
            if (!any) { h += 3600; continue }
            st.hours++
            if (h + 3600 > now - cfg.tiers.raw.retention) {
                val w = Store.ChunkWriter(scratch, Store.Kind.raw, h, iv, slots.toLong())
                for (rs in raws) w.addSeries(rs.name, rs.scale, arrayOf(rs.vals))
                val f = w.finish()
                batch.write(rawDir, Store.chunkName(h), f.a, f.len)
                st.rawChunks++
            }
            for (tier in cfg.tiers.rollups()) {
                if (h + 3600 <= now - tier.retention) continue
                Store.rollupInto(scratch, cfg.dataDir, tier, h, iv, raws, batch)
            }
            if (batch.pending.size >= Store.Batch.LIMIT) batch.flush()
            h += 3600
        }
    }

    fun importBuckets(cfg: Config, scratch: Codec.Scratch, t: Table, targets: List<Tier>, now: Long, st: Stats, batch: Store.Batch) {
        val list = ArrayList<Store.BucketSeries>()
        for (sg in t.segments) {
            val rows = sg.rows()
            if (rows == 0) continue
            val times = sg.cols[0]
            var width = 0L
            for (r in 1 until rows) {
                val d = times[r] - times[r - 1]
                if (d > 0 && (width == 0L || d < width)) width = d
            }
            if (width <= 0) width = if (floorMod(times[0], 900) == 0L) 900 else 60
            if (width > 7 * 86400) continue
            val start = times[0]
            val spanI = floorDiv(times[rows - 1] - start, width) + 1
            if (spanI <= 0) continue
            if (spanI > (1L shl 28)) verr("OutOfMemory")
            val span = spanI.toInt()
            var nCol: LongArray? = null
            for ((i, sp) in sg.specs.withIndex()) if (specName(sp) == "n") nCol = sg.cols[i]
            val m = mapSegment(sg)
            for (ci in m.indices) {
                val mp = m[ci] ?: continue
                var maxCol: LongArray? = null
                val base = specName(sg.specs[ci])
                for ((k, sp) in sg.specs.withIndex()) {
                    val nm = specName(sp)
                    if (nm.length == base.length + 4 && nm.startsWith(base) && nm.endsWith("~max")) maxCol = sg.cols[k]
                }
                val n = LongArray(span)
                val avg = LongArray(span)
                val mx = LongArray(span)
                var any = false
                for (r in 0 until rows) {
                    val v = sg.cols[ci][r]
                    if (v == MISSING) continue
                    val bi = floorDiv(times[r] - start, width)
                    if (bi < 0 || bi >= span) continue
                    val b = bi.toInt()
                    val cnt = if (nCol != null) (if (nCol[r] == MISSING) 1 else nCol[r]) else 1
                    n[b] = maxOf(cnt, 1)
                    avg[b] = convert(v, mp.fromScale, mp.tgt)
                    val mv = if (maxCol != null) (if (maxCol[r] == MISSING) v else maxCol[r]) else v
                    mx[b] = convert(mv, mp.fromScale, mp.tgt)
                    any = true
                }
                if (!any) continue
                val scale = if (mp.tgt.scale == 0L) mp.fromScale else mp.tgt.scale
                list.add(Store.BucketSeries(mp.tgt.name, scale, start, width, n, avg, avg, mx))
            }
        }
        for (tier in targets) {
            if (list.isEmpty()) break
            if (list[0].start + 86400 <= now - tier.retention) continue
            if (floorMod(tier.interval, list[0].interval) != 0L) continue
            Store.mergeBuckets(scratch, cfg.dataDir, tier, list, batch)
        }
        st.bucketsFiles++
    }
}
