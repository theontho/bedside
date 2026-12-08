// `import-host-telemetry DIR`: import the archives of the older Python
// host-telemetry collector (DIR = its state directory with raw/, 1m/ and 15m/
// holding YYYY-MM-DD.htz (xz) and .csv files).
//
// - raw rows become raw chunks (when within raw retention) and are rolled up
//   into the 1m and 15m tiers exactly as live data would be;
// - for days without raw files, 1m archives are merged into the 1m and 15m
//   tiers, and 15m archives into the 15m tier (min is unknown there and is
//   stored as the average);
// - hours that vitals already has a raw chunk for, and the current hour, are
//   skipped, so existing data always wins. The daemon must not be running.
//
// Metric names are mapped to vitals names (see `mapName`); unknown metrics
// are kept under an `ht.` prefix.

struct HTSegment {
    var specs: [String]
    var cols: [[Int64]]
    var rows: Int { cols.first?.count ?? 0 }
}

struct HTTable {
    var host = ""
    var segments: [HTSegment] = []
}

private func specName(_ spec: String) -> String {
    spec.firstIndex(of: "/").map { String(spec[..<$0]) } ?? spec
}

private func specScale(_ spec: String) -> UInt32 {
    guard let i = spec.firstIndex(of: "/") else { return 1 }
    // "x/0" would write chunks with scale 0
    return max(1, UInt32(spec[spec.index(after: i)...]) ?? 1)
}

/// An integer as Zig's std.fmt.parseInt(T, s, 10) reads it, with its error
/// names (shown by `import-host-telemetry`): an optional sign, digits, and
/// underscores between digits; the first digit out of [lo, hi] is an
/// Overflow, before any later invalid character.
func zigInt(_ s: Substring.UTF8View, _ lo: Int64, _ hi: Int64) throws -> Int64 {
    var d = s[...]
    var neg = false
    if let c = d.first, c == UInt8(ascii: "-") || c == UInt8(ascii: "+") {
        neg = c == UInt8(ascii: "-")
        d = d.dropFirst()
    }
    guard let f = d.first, let l = d.last, f != UInt8(ascii: "_"), l != UInt8(ascii: "_") else { throw VError("InvalidCharacter") }
    var v: Int64 = 0
    for c in d {
        if c == UInt8(ascii: "_") { continue }
        guard c >= 48 && c <= 57 else { throw VError("InvalidCharacter") }
        let k = Int64(c - 48)
        let (m, o1) = v.multipliedReportingOverflow(by: 10)
        let (r, o2) = neg ? m.subtractingReportingOverflow(k) : m.addingReportingOverflow(k)
        if o1 || o2 || r < lo || r > hi { throw VError("Overflow") }
        v = r
    }
    return v
}

private func parseI64(_ s: Substring) -> Int64? { try? zigInt(s.utf8, Int64.min, Int64.max) }

@inline(__always) private func hasBytePrefix(_ s: Substring, _ p: String) -> Bool { s.utf8.starts(with: p.utf8) }

/// Parse decompressed .htz text or live .csv text.
func parseTable(_ text: String, _ archive: Bool) throws -> HTTable {
    var t = HTTable()
    // split on bytes, as Zig: "\r\n" is one Character in Swift
    let lines = text.utf8.split(separator: 10, omittingEmptySubsequences: false).map { Substring($0) }
    var li = 0
    var cur: Int? = nil
    func next() -> Substring? {
        guard li < lines.count else { return nil }
        li += 1
        return lines[li - 1]
    }
    while let line = next() {
        if line.isEmpty { continue }
        if line.utf8.first == UInt8(ascii: "#") {
            if hasBytePrefix(line, "#ht1") {
                for word in line.utf8.split(separator: 32) where word.starts(with: "host=".utf8) { t.host = String(Substring(word.dropFirst(5))) }
            } else if hasBytePrefix(line, "#cols ") {
                let specs = line.utf8.dropFirst(6).split(separator: 44, omittingEmptySubsequences: false).map { String(Substring($0)) }
                t.segments.append(HTSegment(specs: specs, cols: Array(repeating: [], count: specs.count)))
                cur = t.segments.count - 1
                if archive {
                    guard let rl = next(), hasBytePrefix(rl, "#rows ") else { throw VError.corrupt }
                    var rv = rl.utf8.dropFirst(6)
                    while let c = rv.first, c == 32 || c == 13 { rv = rv.dropFirst() }
                    while let c = rv.last, c == 32 || c == 13 { rv = rv.dropLast() }
                    let nrows = Int(try zigInt(Substring(rv).utf8, 0, Int64.max))
                    // Zig allocates the column; this many rows cannot fit
                    if nrows >= 1 << 28 { throw VError.corrupt }
                    for c in 0..<specs.count {
                        guard let cl = next() else { throw VError.corrupt }
                        var col = [Int64](repeating: 0, count: nrows)
                        var prev: Int64 = 0
                        var k = 0
                        if nrows > 0 {
                            for field in cl.utf8.split(separator: 44, omittingEmptySubsequences: false) {
                                if k >= nrows { throw VError.corrupt }
                                if field.isEmpty {
                                    col[k] = MISSING
                                } else {
                                    let delta = try zigInt(field, Int64.min, Int64.max)
                                    // checked: a corrupt archive must not trap (Zig panicked here once)
                                    let (s, o) = prev.addingReportingOverflow(delta)
                                    if o { throw VError.corrupt }
                                    prev = s
                                    col[k] = prev
                                }
                                k += 1
                            }
                        }
                        if k != nrows { throw VError.corrupt }
                        t.segments[cur!].cols[c] = col
                    }
                }
            }
            continue
        }
        if archive { continue }
        // live CSV row; a torn last line has the wrong field count
        guard let si = cur else { continue }
        var vals: [Int64] = []
        var ok = true
        for field in line.utf8.split(separator: 44, omittingEmptySubsequences: false).map({ Substring($0) }) {
            if vals.count >= 512 {
                ok = false
                break
            }
            if field.isEmpty {
                vals.append(MISSING)
            } else if let v = parseI64(field) {
                vals.append(v)
            } else {
                ok = false
                break
            }
        }
        if !ok || vals.count != t.segments[si].specs.count || vals[0] == MISSING { continue }
        for i in 0..<vals.count { t.segments[si].cols[i].append(vals[i]) }
    }
    // 1970 to about 2514; others cannot be real (as Zig main 8b786d5)
    for sg in t.segments where !sg.cols.isEmpty {
        for ts in sg.cols[0] where ts < 0 || ts >= 1 << 34 { throw VError.corrupt }
    }
    return t
}

struct HTTarget {
    var name: String
    var scale: UInt32
    var mul: Double = 1
}

/// host-telemetry metric -> vitals series (nil = drop).
func mapName(_ name: String) -> HTTarget? {
    let fixed: [(String, String, UInt32)] = [
        ("cpu", "cpu", 10), ("usr", "cpu.usr", 1), ("sys", "cpu.sys", 1), ("iow", "cpu.iow", 1), ("nic", "cpu.nice", 1),
        ("load1", "load1", 100), ("run", "procs.run", 1), ("blk", "procs.blk", 1), ("forks", "forks", 1),
        ("mused", "mem.used", 1), ("mavail", "mem.avail", 1), ("mcache", "mem.cache", 1), ("swap", "swap.used", 1),
        ("zorig", "zram.orig", 1), ("zmem", "zram.mem", 1), ("arc", "arc.size", 1), ("therm", "thermal", 1),
        ("batt", "batt", 1), ("ac", "ac", 1), ("procs", "procs", 1),
    ]
    for f in fixed where f.0 == name { return HTTarget(name: f.1, scale: f.2) }
    // exact stall time (ms per s) -> % of time stalled
    if name.hasPrefix("st.") {
        let rest = name.dropFirst(3)
        let full = rest.hasSuffix("f")
        let base = full ? rest.dropLast() : rest
        return HTTarget(name: "psi.\(base)\(full ? ".f" : "")", scale: 1, mul: 0.1)
    }
    if name.hasPrefix("psi.") { return nil } // avg10 windows: vitals keeps exact totals
    if name.hasPrefix("ag.") || name.hasPrefix("t.") { return HTTarget(name: name, scale: 1) }
    if (name.hasPrefix("d.") && !name.hasSuffix(".io")) || name.hasPrefix("n.") { return HTTarget(name: name, scale: 1) }
    if name == "p.in" || name == "p.batt" { return HTTarget(name: "ht.\(name)", scale: 10) }
    if name.hasPrefix("p.") { return HTTarget(name: name, scale: 10) }
    let b = Array(name.utf8)
    if b.count > 3 && b[0] == UInt8(ascii: "g") && b[1] >= 48 && b[1] <= 57 {
        return HTTarget(name: name, scale: name.hasSuffix(".pw") ? 10 : 1)
    }
    return HTTarget(name: "ht.\(name)", scale: 0) // 0 = keep source scale
}

/// Convert a stored value between scales, saturating (Zig's @intFromFloat
/// panics on a value that does not fit; see COMPARISON.md).
func htConvert(_ v: Int64, _ fromScale: UInt32, _ tgt: HTTarget) -> Int64 {
    let scale = tgt.scale == 0 ? fromScale : tgt.scale
    if scale == fromScale && tgt.mul == 1 { return v }
    let real = Double(v) / Double(max(fromScale, 1)) * tgt.mul
    return sat64((real * Double(scale)).rounded())
}

private struct ImportStats {
    var hours = 0, skipped = 0, rawChunks = 0, bucketsFiles = 0, rows = 0
}

private struct Mapped {
    var tgt: HTTarget
    var fromScale: UInt32
}

private func mapSegment(_ sg: HTSegment) -> [Mapped?] {
    sg.specs.enumerated().map { i, sp in
        let name = specName(sp)
        if i == 0 || name == "n" || name.hasSuffix("~max") { return nil }
        guard let tgt = mapName(name) else { return nil }
        return Mapped(tgt: tgt, fromScale: specScale(sp))
    }
}

func importHostTelemetry(_ cfg: Config, _ srcDir: String) throws {
    try mkdirp(cfg.dataDir)
    let lockFd = open(joinPath(cfg.dataDir, "lock"), O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
    if lockFd < 0 { throw VError.last }
    defer { close(lockFd) }
    if flock(lockFd, LOCK_EX | LOCK_NB) != 0 {
        eprint("\(PROG): the daemon is using \(cfg.dataDir); stop it first (or import into another --data directory)\n")
        throw VError.badArgs
    }
    let scratch = Scratch()
    // Files are written without syncs and made durable together (see
    // Batch); on an error the unflushed ones are dropped.
    let batch = Batch(cfg.dataDir)
    defer { batch.discard() }
    var st = ImportStats()
    var out = Out()
    defer { out.flush() }
    var rawDays: [String] = []
    var m1Days: [String] = []
    let now = now()
    let me = hostname()
    for tierName in ["raw", "1m", "15m"] {
        let dir = joinPath(srcDir, tierName)
        let files = listDir(dir).filter { $0.utf8.count == 14 && ($0.hasSuffix(".htz") || $0.hasSuffix(".csv")) }.sorted { Array($0.utf8).lexicographicallyPrecedes(Array($1.utf8)) }
        for name in files {
            let day = String(name.prefix(10))
            if tierName != "raw" {
                var covered = rawDays.contains(day)
                if tierName == "15m" { covered = covered || m1Days.contains(day) }
                if covered { continue }
            }
            let path = joinPath(dir, name)
            let blob: [UInt8]
            do {
                blob = try readFile(path, max: 1 << 30)
            } catch {
                out.put("\(path): \(error)\n")
                continue
            }
            let archive = name.hasSuffix(".htz")
            var text: String
            do {
                text = String(decoding: archive ? try xzDecode(blob) : blob, as: UTF8.self)
            } catch {
                out.put("\(path): \(error)\n")
                continue
            }
            let table: HTTable
            do {
                table = try parseTable(text, archive)
            } catch {
                out.put("\(path): \(error)\n")
                continue
            }
            text = ""
            if !table.host.isEmpty && table.host != me {
                out.put("note: \(name) was recorded on host '\(table.host)', importing into this host's data\n")
            }
            let nrows = table.segments.reduce(0) { $0 + $1.rows }
            st.rows += nrows
            if tierName == "raw" {
                rawDays.append(day)
                try importRaw(cfg, scratch, table, now, &st, batch)
            } else {
                if tierName == "1m" { m1Days.append(day) }
                let targets = tierName == "1m" ? [cfg.tiers.m1, cfg.tiers.m15] : [cfg.tiers.m15]
                try importBuckets(cfg, scratch, table, targets, now, &st, batch)
            }
            if batch.pending.count >= Batch.limit { try batch.flush() }
            out.put("\(tierName)/\(name): \(nrows) rows\n")
        }
    }
    try batch.flush()
    out.put("imported \(st.rows) rows: \(st.hours) raw hours (\(st.rawChunks) raw chunks written, \(st.skipped) hours skipped because vitals already has them), \(st.bucketsFiles) rollup-only files\n")
}

private func importRaw(_ cfg: Config, _ scratch: Scratch, _ t: HTTable, _ now: Int64, _ st: inout ImportStats, _ batch: Batch) throws {
    let iv = Int64(cfg.tiers.raw.interval)
    let slots = Int(cfg.tiers.raw.slots)
    var lo = Int64.max, hi = Int64.min
    for sg in t.segments where sg.rows > 0 {
        lo = min(lo, sg.cols[0][0])
        hi = max(hi, sg.cols[0][sg.rows - 1])
    }
    if lo > hi { return }
    // timestamps from a corrupt file must not overflow the hour arithmetic
    if lo < -SANE_TIME || hi > SANE_TIME { throw VError.corrupt }
    let maps = t.segments.map(mapSegment)
    var cursor = [Int](repeating: 0, count: t.segments.count)
    let rawDir = tierDir(cfg.dataDir, "raw")
    try mkdirp(rawDir)
    var h = lo - modFloor(lo, 3600)
    while h <= hi {
        defer { h += 3600 }
        if h + 3600 > now - modFloor(now, 3600) { break } // never the current hour
        let exists = fileExists(batch.path(rawDir, chunkName(h)))
        var raws: [RawSeries] = []
        var any = false
        for (si, sg) in t.segments.enumerated() {
            let times = sg.cols[0]
            var r = cursor[si]
            while r < times.count && times[r] < h { r += 1 }
            let first = r
            while r < times.count && times[r] < h + 3600 { r += 1 }
            cursor[si] = r
            if r == first || exists { continue }
            for (ci, mm) in maps[si].enumerated() {
                guard let mp = mm else { continue }
                let scale = mp.tgt.scale == 0 ? mp.fromScale : mp.tgt.scale
                var idx = raws.firstIndex { $0.name == mp.tgt.name }
                if idx == nil {
                    raws.append(RawSeries(name: mp.tgt.name, scale: scale, vals: [Int64](repeating: MISSING, count: slots)))
                    idx = raws.count - 1
                }
                for row in first..<r {
                    let v = sg.cols[ci][row]
                    if v == MISSING { continue }
                    let slot = divFloor(times[row] - h, iv)
                    if slot < 0 || slot >= Int64(slots) { continue }
                    raws[idx!].vals[Int(slot)] = htConvert(v, mp.fromScale, mp.tgt)
                    any = true
                }
            }
        }
        if exists {
            st.skipped += 1
            continue
        }
        if !any { continue }
        st.hours += 1
        if h + 3600 > now - cfg.tiers.raw.retention {
            var w = ChunkWriter(.raw, start: h, interval: UInt32(iv), slots: UInt32(slots))
            for rs in raws { try w.addSeries(scratch, rs.name, rs.scale, rs.vals, slots: slots) }
            try batch.write(rawDir, chunkName(h), w.finish())
            st.rawChunks += 1
        }
        for tier in cfg.tiers.rollups {
            if h + 3600 <= now - tier.retention { continue }
            try rollupInto(scratch, cfg.dataDir, tier, h, UInt32(iv), raws, batch)
        }
        if batch.pending.count >= Batch.limit { try batch.flush() }
    }
}

private func importBuckets(_ cfg: Config, _ scratch: Scratch, _ t: HTTable, _ targets: [Tier], _ now: Int64, _ st: inout ImportStats, _ batch: Batch) throws {
    var list: [BucketSeries] = []
    for sg in t.segments {
        let rows = sg.rows
        if rows == 0 { continue }
        let times = sg.cols[0]
        if times.contains(where: { $0 == MISSING || $0 < -SANE_TIME || $0 > SANE_TIME }) { throw VError.corrupt }
        // bucket width from the timestamps (60 or 900)
        var width: Int64 = 0
        for r in 1..<max(rows, 1) where r < rows {
            let d = times[r] - times[r - 1]
            if d > 0 && (width == 0 || d < width) { width = d }
        }
        if width <= 0 { width = modFloor(times[0], 900) == 0 ? 900 : 60 }
        // buckets wider than the 15m tier's chunk cannot be merged anywhere
        if width > 7 * 86400 { continue }
        let start = times[0]
        let spanL = divFloor(times[rows - 1] - start, width) + 1
        // rows out of time order: those before the first row are skipped,
        // and a segment whose last row is before its first has no span
        if spanL <= 0 { continue }
        if spanL > 1 << 24 { throw VError.corrupt }
        let span = Int(spanL)
        let nCol = sg.specs.firstIndex { specName($0) == "n" }.map { sg.cols[$0] }
        let m = mapSegment(sg)
        for (ci, mm) in m.enumerated() {
            guard let mp = mm else { continue }
            // matching ~max column
            var maxCol: [Int64]? = nil
            let base = specName(sg.specs[ci])
            for (k, sp) in sg.specs.enumerated() {
                let nm = specName(sp)
                if nm.utf8.count == base.utf8.count + 4 && nm.hasPrefix(base) && nm.hasSuffix("~max") { maxCol = sg.cols[k] }
            }
            var n = [Int64](repeating: 0, count: span)
            var avg = [Int64](repeating: 0, count: span)
            var mx = [Int64](repeating: 0, count: span)
            var any = false
            for r in 0..<rows {
                let v = sg.cols[ci][r]
                if v == MISSING { continue }
                let b = divFloor(times[r] - start, width)
                if b < 0 || b >= spanL { continue }
                let cnt = nCol.map { $0[r] == MISSING ? 1 : $0[r] } ?? 1
                n[Int(b)] = max(cnt, 1)
                avg[Int(b)] = htConvert(v, mp.fromScale, mp.tgt)
                let mv = maxCol.map { $0[r] == MISSING ? v : $0[r] } ?? v
                mx[Int(b)] = htConvert(mv, mp.fromScale, mp.tgt)
                any = true
            }
            if !any { continue }
            let scale = mp.tgt.scale == 0 ? mp.fromScale : mp.tgt.scale
            list.append(BucketSeries(name: mp.tgt.name, scale: scale, start: start, interval: UInt32(clamping: width), n: n, min: avg, avg: avg, max: mx))
        }
    }
    for tier in targets {
        // skip data past this tier's retention
        if list.isEmpty { break }
        if list[0].start + 86400 <= now - tier.retention { continue }
        if Int64(tier.interval) % Int64(list[0].interval) != 0 { continue }
        try mergeBuckets(scratch, cfg.dataDir, tier, list, batch)
    }
    st.bucketsFiles += 1
}
