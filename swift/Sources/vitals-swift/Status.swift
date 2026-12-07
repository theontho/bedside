// `status`, `fsck` and the development commands that read chunk files
// (`chunk-stats`, `recode`, `rebuild-rollups`, `fuzz-chunks`, `fuzz-wal`).

private struct TierUse {
    var files = 0
    var bytes: Int64 = 0
    var oldest: Int64 = 0
    var newest: Int64 = 0
    var fullBytes: Int64 = 0
    var fullFiles = 0
}

private func tierUse(_ root: String, _ tier: Tier, _ now: Int64) -> TierUse {
    let dir = tierDir(root, tier.name)
    let starts = listChunks(dir)
    var u = TierUse(files: starts.count)
    for (i, s) in starts.enumerated() {
        let size = fileSize(joinPath(dir, chunkName(s))) ?? 0
        u.bytes += size
        if i == 0 { u.oldest = s }
        u.newest = s
        // only complete, fully covered chunks count toward the per-day rate
        if s &+ Int64(tier.chunkSecs) <= now && i > 0 {
            u.fullBytes += size
            u.fullFiles += 1
        }
    }
    return u
}

func status(_ cfg: Config) throws {
    var out = Out()
    defer { out.flush() }
    let now = now()
    // daemon
    if let fd = try? connectAddr(cfg.socket) {
        let cn = Conn(fd: fd)
        var b: [UInt8] = []
        frameSimple(&b, Req.info)
        try? cn.send(b)
        let info = (try? cn.awaitFrame(Resp.info, 3000)) ?? []
        out.put("daemon     running (\(cfg.socket))\n")
        for line in String(decoding: info, as: UTF8.self).split(separator: "\n", omittingEmptySubsequences: true) {
            out.put("  \(line)\n")
        }
    } else {
        out.put("daemon     not running (no answer on \(cfg.socket))\n")
    }
    out.put("data       \(cfg.dataDir)\n")
    if let w = fileSize(joinPath(cfg.dataDir, "wal")) { out.put("wal        \(humanBytes(Double(w)))\n") }
    var projected: Double = 0
    out.put("\(rpad("tier", 6)) \(lpad("files", 6)) \(lpad("size", 11)) \(lpad("per day", 12)) \(lpad("oldest", 17))  retention\n")
    for t in cfg.tiers.all {
        let u = tierUse(cfg.dataDir, t, now)
        let perDay = u.fullFiles > 0 ? Double(u.fullBytes) / Double(u.fullFiles) * 86400.0 / Double(t.chunkSecs) : 0
        let days = divFloor(t.retention, 86400)
        projected += perDay * Double(days)
        out.put("\(rpad(t.name, 6)) \(lpad(String(u.files), 6)) \(lpad(humanBytes(Double(u.bytes)), 11)) "
            + "\(lpad(u.fullFiles > 0 ? humanBytes(perDay) : "-", 12)) \(lpad(u.files > 0 ? fmtLocal(u.oldest) : "-", 17))  \(days)d\n")
    }
    out.put("full-retention projection: \(humanBytes(projected)) (from complete chunks so far)\n")
    let jdir = joinPath(cfg.dataDir, "jobs")
    var jbytes: Int64 = 0
    var jfiles = 0
    for name in listDir(jdir) {
        jbytes += fileSize(joinPath(jdir, name)) ?? 0
        jfiles += 1
    }
    if jfiles > 0 { out.put("jobs       \(jfiles) files, \(humanBytes(Double(jbytes)))\n") }
}

/// Decode every entry of a chunk. Returns the reader (for the header) and
/// whether every entry decoded; nil when even the header is unreadable.
private func checkChunk(_ data: [UInt8], _ cols: inout [Int64], _ u: inout [UInt64], _ nseries: inout Int) -> (ChunkReader, Bool)? {
    guard var cr = try? ChunkReader(data) else { return nil }
    let header = cr
    while true {
        let e: Entry?
        do {
            e = try cr.next()
        } catch {
            return (header, false)
        }
        guard let e = e else { break }
        if (try? cr.decode(e, &cols, &u)) == nil { return (header, false) }
        nseries += 1
    }
    return (header, cr.seen == cr.nseries)
}

/// Verify every chunk file: CRC, header and every column decodes. Returns bad count.
func fsck(_ cfg: Config) throws -> Int {
    var out = Out()
    defer { out.flush() }
    var bad = 0, total = 0
    var cols: [Int64] = []
    var u: [UInt64] = []
    for t in cfg.tiers.all {
        let dir = tierDir(cfg.dataDir, t.name)
        let starts = listChunks(dir)
        var nseries = 0
        for s in starts {
            total += 1
            guard let data = try? readChunk(dir, s) else {
                out.put("\(dir)/\(s).vch: unreadable\n")
                bad += 1
                continue
            }
            let res = checkChunk(data, &cols, &u, &nseries)
            if let (h, _) = res, h.start != s || h.interval != t.interval || h.slots != t.slots {
                out.put("\(dir)/\(s).vch: header does not match tier (interval \(h.interval), slots \(h.slots))\n")
            }
            if res == nil || res!.1 == false {
                out.put("\(dir)/\(s).vch: CORRUPT\n")
                bad += 1
            }
        }
        out.put("\(rpad(t.name, 4)) \(starts.count) chunks, \(nseries) series columns checked\n")
    }
    out.put("\(total - bad) of \(total) chunk files OK\n")
    return bad
}

/// Development: per-series encoded size of one chunk file.
func chunkStats(_ path: String) throws {
    let data = try readFile(path, max: 256 << 20)
    var cr = try ChunkReader(data)
    let slots = Int(cr.slots)
    var col = [Int64](repeating: 0, count: slots * 4)
    var u: [UInt64] = []
    var total = 0
    var out = Out()
    defer { out.flush() }
    while let e = try cr.next() {
        try cr.decode(e, &col, &u)
        var present = 0, runs = 0
        var prev = MISSING
        for i in 0..<slots {
            let v = col[i]
            if v != MISSING { present += 1 }
            if v != prev { runs += 1 }
            prev = v
        }
        // mode byte of the first column (see FORMAT.md)
        let blen = e.body.count
        let mode = blen > 0 ? data[e.body.lowerBound] : 0
        out.put("\(rpad(e.name, 20)) \(lpad(String(blen), 6)) B  \(lpad(String(present), 5)) present  \(lpad(String(runs), 5)) changes  "
            + "\(zf(Double(blen * 8) / Double(max(present, 1)), 2)) bits/value  mode \(mode)\n")
        total += blen
    }
    out.put("total \(total) B of \(data.count) (header+names \(data.count - total))\n")
}

/// Development: decode a chunk file and encode it again (`recode IN OUT`);
/// the output is byte-identical when the encoder matches the writer of IN.
func recode(_ input: String, _ output: String) -> Int32 {
    do {
        let data = try readFile(input, max: 256 << 20)
        var cr = try ChunkReader(data)
        let slots = Int(cr.slots)
        var w = ChunkWriter(cr.kind, start: cr.start, interval: cr.interval, slots: cr.slots)
        let scratch = Scratch()
        var cols = [Int64](repeating: 0, count: slots * 4)
        var u: [UInt64] = []
        while let e = try cr.next() {
            try cr.decode(e, &cols, &u)
            try w.addSeries(scratch, e.name, e.scale, Array(cols[0..<(e.ncols * slots)]), slots: slots)
        }
        let out = w.finish()
        try writeAtomic(dirname(output), basename(output), out)
        say("\(data.count) -> \(out.count) bytes (\(out == data ? "identical" : "DIFFERENT"))\n")
        return out == data ? 0 : 1
    } catch {
        fail(error)
    }
}

/// Development: rebuild the 1m and 15m tiers of DST from the raw chunks of
/// SRC (`rebuild-rollups SRC DST`), the way the daemon builds them at seal time.
func rebuildRollups(_ src: String, _ dst: String, _ cfg: Config) -> Int32 {
    if src.isEmpty || dst.isEmpty {
        eprint("usage: vitals rebuild-rollups SRC DST\n")
        return 2
    }
    let scratch = Scratch()
    var cols: [Int64] = []
    var u: [UInt64] = []
    let rawDir = tierDir(src, "raw")
    var n = 0
    for s in listChunks(rawDir) {
        guard let data = try? readChunk(rawDir, s), var cr = try? ChunkReader(data), cr.kind == .raw else { continue }
        let slots = Int(cr.slots)
        var raws: [RawSeries] = []
        while let e = try? cr.next() {
            if (try? cr.decode(e, &cols, &u)) == nil { continue }
            raws.append(RawSeries(name: e.name, scale: e.scale, vals: Array(cols[0..<slots])))
        }
        for t in cfg.tiers.rollups {
            do {
                try rollupInto(scratch, dst, t, cr.start, cr.interval, raws)
            } catch {
                elog("rollup \(t.name) of \(s) failed: \(error)")
            }
        }
        n += 1
    }
    say("\(n) raw chunks rolled up into \(dst)\n")
    return 0
}

// ---------------------------------------------------------------- fuzzing

/// Mutate `data` in place (1-8 edits), then fix the trailing CRC so the
/// decoder gets past the checksum.
func mutate(_ rng: inout Rng, _ data: inout [UInt8]) {
    let edits = 1 + rng.below(8)
    for _ in 0..<edits {
        if data.count < 8 { break }
        // keep the magic, aim at header fields and bodies
        let at = 4 + Int(rng.below(UInt64(data.count - 8)))
        switch rng.below(6) {
        case 0: data[at] ^= UInt8(1) << UInt8(rng.below(8))
        case 1: data[at] = UInt8(truncatingIfNeeded: rng.next())
        case 2: data[at] = [0, 0xff, 0x7f, 0x80, 1][Int(rng.below(5))]
        case 3: data.remove(at: at)
        case 4: data.insert(UInt8(truncatingIfNeeded: rng.next()), at: at)
        default:
            // overwrite a run with a repeated byte (long varints, big counts)
            let len = min(1 + Int(rng.below(12)), data.count - 4 - at)
            let b = UInt8(truncatingIfNeeded: rng.next()) | 0x80
            for k in 0..<max(len, 0) { data[at + k] = b }
        }
    }
    let n = data.count - 4
    data.patchU32(n, crc32(data[0..<n]))
}

private func argNum(_ args: Args, _ name: String, _ def: UInt64) -> UInt64 {
    args.opt(name).flatMap { UInt64($0) } ?? def
}

/// `fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`: N mutated copies
/// of DATA's chunks (valid CRCs), decoded and queried in process, and
/// optionally written into DIR/{raw,1m,15m}/ for any implementation's fsck.
func fuzzChunks(_ args: Args) -> Int32 {
    let from = args.opt("--from") ?? "."
    let outDir = args.opt("--out")
    let n = argNum(args, "-n", 1000)
    var rng = Rng(max(argNum(args, "--seed", 1), 1))
    let tiers = Tiers()
    var corpus: [(Tier, [UInt8])] = []
    for t in tiers.all {
        let dir = tierDir(from, t.name)
        for s in listChunks(dir).reversed().prefix(4) {
            if let d = try? readChunk(dir, s) { corpus.append((t, d)) }
        }
    }
    if corpus.isEmpty {
        elog("no chunks under --from")
        return 1
    }
    var ok = 0, corrupt = 0, ns = 0
    var cols: [Int64] = []
    var u: [UInt64] = []
    for i in 0..<n {
        let (tier, src) = corpus[Int(rng.below(UInt64(corpus.count)))]
        var d = src
        mutate(&rng, &d)
        if let r = checkChunk(d, &cols, &u, &ns), r.1 { ok += 1 } else { corrupt += 1 }
        if let out = outDir {
            let dir = tierDir(out, tier.name)
            do {
                try mkdirp(dir)
                // one file per mutation, at its own chunk slot after the source chunk
                let srcStart = (try? ChunkReader(src))?.start ?? 1_000_000_000
                let start = srcStart + (Int64(i) + 1) * Int64(tier.chunkSecs)
                try writeAtomic(dir, chunkName(start), d)
            } catch {
                fail(error)
            }
        }
    }
    if let out = outDir {
        // the query path (what summary/export/TUI history use) over the whole corpus
        for t in tiers.all {
            for s in listChunks(tierDir(out, t.name)) {
                var res = QueryResult(["cpu", "mem.used", "p.sys", "c.0"], s, s + Int64(t.chunkSecs), t.interval, t.name)
                queryFiles(out, t, &res)
            }
        }
    }
    say("\(n) mutated chunks: \(ok) decoded, \(corrupt) rejected as corrupt, 0 panics\n")
    return 0
}

/// `fuzz-wal [-n N] [--seed S]`: replay N mutated WALs whose records all
/// carry valid CRCs (built from a synthetic hour), in a scratch directory.
func fuzzWal(_ args: Args) -> Int32 {
    let n = argNum(args, "-n", 2000)
    var rng = Rng(max(argNum(args, "--seed", 1), 1))
    let base = getenvStr("TMPDIR") ?? "/tmp"
    let dir = joinPath(base, "vitals-swift-fuzz-wal-\(getpid())")
    let hour: Int64 = 1_796_594_400
    // a clean WAL to mutate: a few series over 300 samples
    var tiers = Tiers()
    tiers.raw.interval = 1
    var survived = 0
    do {
        try mkdirp(dir)
        let reg = Registry()
        let db = try DB(dir, tiers)
        db.quiet = true
        try db.recover(reg, hour)
        let ids = [reg.add("cpu", 10), reg.add("mem.used", 1), reg.add("n.en0.rx", 1), reg.add("t.cpu", 1)]
        var vals = [Int64](repeating: MISSING, count: reg.count)
        for t in 0..<300 {
            for (k, id) in ids.enumerated() { vals[id] = (k == 2 && t % 7 == 0) ? MISSING : Int64(Int(rng.below(1000)) - 200) }
            try db.append(reg, hour + Int64(t), vals)
        }
        db.sync()
        let clean = try readFile(joinPath(dir, "wal"), max: 1 << 30)
        // split into records so the mutation keeps every CRC valid
        var recs: [[UInt8]] = []
        var r = Reader(clean)
        while r.rest >= 8 {
            let len = Int(try r.u32le())
            _ = try r.u32le()
            recs.append(try r.bytes(len))
        }
        for _ in 0..<n {
            var w: [UInt8] = []
            for var p in recs {
                if rng.below(10) == 0 && p.count > 1 {
                    let at = 1 + Int(rng.below(UInt64(p.count - 1)))
                    switch rng.below(4) {
                    case 0: p[at] = UInt8(truncatingIfNeeded: rng.next())
                    case 1: p[at] = 0xff
                    case 2: p.insert(contentsOf: [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01], at: at)
                    default: p.removeSubrange(at...)
                    }
                }
                if rng.below(50) == 0 { continue } // drop a record
                w.u32le(UInt32(p.count))
                w.u32le(crc32(p))
                w.append(contentsOf: p)
            }
            if rng.below(4) == 0 && !w.isEmpty { w.removeSubrange((w.count - Int(rng.below(UInt64(min(w.count, 20)))))...) }
            try writeAtomic(dir, "wal", w)
            let reg2 = Registry()
            let db2 = try DB(dir, tiers)
            db2.quiet = true
            try db2.recover(reg2, hour + 400)
            _ = db2.query(reg2, ["cpu", "mem.used"], hour, hour + 3600, 60)
            survived += 1
        }
    } catch {
        elog("fuzz-wal: \(error)")
        return 1
    }
    removeTree(dir)
    say("\(n) mutated WALs replayed: \(survived) recovered, 0 panics\n")
    return 0
}

/// rm -r of a scratch directory this process created (depth 2: tier dirs).
func removeTree(_ dir: String) {
    for name in listDir(dir) {
        let p = joinPath(dir, name)
        if isDir(p) {
            for sub in listDir(p) { _ = removeFile(joinPath(p, sub)) }
            rmdir(p)
        } else {
            _ = removeFile(p)
        }
    }
    rmdir(dir)
}
