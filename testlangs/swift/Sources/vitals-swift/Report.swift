// `summary`, `jobs` and `export`.
//
// Data comes from the daemon (local socket, or `--host` name/address), which
// includes the open hour; without a daemon the local chunk files are read
// directly (the last, unsealed hour is then missing).

/// Max buckets per series fetched for statistics.
private let MAX_BUCKETS = 50_000

final class Source {
    let cfg: Config
    var conn: Conn?
    var infoText = ""
    var names: [String] = []
    var interval: UInt32 = 1
    var label = ""

    init(_ cfg: Config, _ hostArg: String?) throws {
        self.cfg = cfg
        var addr = cfg.socket
        if let h = hostArg {
            addr = h
            for ho in cfg.hosts where ho.name == h { addr = ho.addr }
        }
        if let fd = try? connectAddr(addr) {
            let c = Conn(fd: fd)
            var b: [UInt8] = []
            frameSimple(&b, Req.info)
            frameSimple(&b, Req.subscribe)
            try c.send(b)
            infoText = String(decoding: try c.awaitFrame(Resp.info, 5000), as: UTF8.self)
            let dir = try c.awaitFrame(Resp.directory, 5000)
            // reconnect without the live subscription
            conn = Conn(fd: try connectAddr(addr))
            var r = Reader(dir)
            _ = try r.u32le()
            let n = try r.u16le()
            for _ in 0..<n {
                names.append(try r.str16())
                _ = try r.u32le()
            }
            interval = UInt32(max(1, clampUsize(num("interval") ?? 1, 86400)))
            label = get("host") ?? addr
        } else {
            if hostArg != nil {
                eprint("\(PROG): cannot connect to \(addr)\n")
                throw VError("Connect")
            }
            names = localNames(cfg.dataDir)
            interval = cfg.interval
            label = "\(hostname()) (files; open hour not included)"
            infoText = "baseline_watts=\(zf(cfg.baselineWatts))\npsu_efficiency=\(zf(cfg.psuEfficiency))\ncurrency=\(cfg.currency)\n"
            if let p = cfg.pricePerKwh { infoText += "price_per_kwh=\(zf(p))\n" }
        }
    }

    func get(_ key: String) -> String? {
        for line in infoText.split(separator: "\n", omittingEmptySubsequences: false) {
            guard let eq = line.firstIndex(of: "=") else { continue }
            if line[..<eq] == key { return String(line[line.index(after: eq)...]) }
        }
        return nil
    }

    func num(_ key: String) -> Double? { get(key).flatMap { Double($0) } }

    var params: PowerParams {
        PowerParams(baselineWatts: num("baseline_watts") ?? 30, psuEfficiency: num("psu_efficiency") ?? 0.9)
    }

    func query(_ names: [String], _ start: Int64, _ end: Int64, _ step: UInt32) throws -> RFrame {
        if let c = conn {
            var b: [UInt8] = []
            encodeQuery(&b, start, end, step, names)
            try c.send(b)
            let f = try decodeResult(try c.awaitFrame(Resp.result, 60_000))
            if f.series.count != names.count { throw VError.corrupt }
            return f
        }
        // the daemon's limits: a huge --since must not allocate gigabytes
        if let e = checkQuery(start, end, step, names) { throw VError(e) }
        let tier = pickTier(cfg.tiers, start, step, now())
        var res = QueryResult(names, start, end, step, tier.name)
        queryFiles(cfg.dataDir, tier, &res)
        return RFrame.from(res)
    }

    func jobsJson(_ since: Int64) throws -> [UInt8] {
        if let c = conn {
            var b: [UInt8] = []
            encodeJobs(&b, since)
            try c.send(b)
            return try c.awaitFrame(Resp.jobs, 30_000)
        }
        var out = "{\"live\":[],\"done\":["
        appendSummaries(joinPath(cfg.dataDir, "jobs"), since, &out)
        out += "]}"
        return Array(out.utf8)
    }
}

func clampUsize(_ v: Double, _ maxV: Int) -> Int {
    if v.isNaN || v <= 0 { return 0 }
    if v >= Double(maxV) { return maxV }
    return Int(v)
}

/// Series names from the newest raw chunks (no daemon running).
private func localNames(_ root: String) -> [String] {
    let dir = tierDir(root, "raw")
    var list: [String] = []
    var seen = Set<String>()
    for s in listChunks(dir).reversed().prefix(3) {
        guard let data = try? readChunk(dir, s), var cr = try? ChunkReader(data) else { continue }
        while let e = try? cr.next() {
            if seen.contains(e.name) { continue }
            seen.insert(e.name)
            list.append(e.name)
        }
    }
    return list
}

private func real(_ v: Int32, _ scale: UInt32) -> Double { Double(v) / Double(max(scale, 1)) }

func pickStep(_ interval: UInt32, _ span: Int64, _ cap: Int) -> UInt32 {
    let per = divFloor(span &+ Int64(cap) - 1, Int64(cap))
    var step = UInt32(clamping: min(max(per, Int64(interval)), 365 * 86400))
    // round to a whole multiple of the interval (and of a minute past an hour)
    if step > 60 {
        step = UInt32(clamping: (UInt64(step) + 59) / 60 * 60)
    } else {
        step = (step + interval - 1) / interval * interval
    }
    return step
}

private func fmtTime(_ t: Int64) -> String { fmtLocal(t) }

private func parseSince(_ arg: String?, _ def: String) throws -> Int64 {
    let txt = arg ?? def
    if let t = parseTime(txt, now()) { return t }
    eprint("\(PROG): bad --since '\(txt)' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n")
    throw VError.badArgs
}

private func jsonNum(_ v: Double?) -> String {
    guard let x = v, x.isFinite else { return "null" }
    return zf(x, 3)
}

/// JSON string as Zig's jobs.jsonStr writes it (byte-wise escapes).
func zigJsonStr(_ s: String) -> String {
    var bytes: [UInt8] = [0x22]
    for ch in s.utf8 {
        switch ch {
        case 0x22: bytes += Array("\\\"".utf8)
        case 0x5c: bytes += Array("\\\\".utf8)
        case 0x0a: bytes += Array("\\n".utf8)
        case 0x0d: bytes += Array("\\r".utf8)
        case 0x09: bytes += Array("\\t".utf8)
        case 0..<0x20:
            let h = String(ch, radix: 16)
            bytes += Array(("\\u" + String(repeating: "0", count: 4 - h.count) + h).utf8)
        default: bytes.append(ch)
        }
    }
    bytes.append(0x22)
    return String(decoding: bytes, as: UTF8.self)
}

// ---------------------------------------------------------------- summary

private struct Stats {
    var name: String
    var unit: String
    var avg, p5, p50, p95, max: Double
    var thr: Double?
    var above: Double?
}

private func quantile(_ v: [Double], _ p: Double) -> Double {
    v[Int((p * Double(v.count - 1)).rounded())]
}

private func computeStats(_ s: RSeries) -> Stats? {
    var vals: [Double] = []
    var sum: Double = 0, n: Double = 0
    var mx = -Double.infinity
    let thr = defaultThreshold(s.name)
    var above: Double = 0
    for bk in s.b where bk.n > 0 {
        let v = real(bk.avg, s.scale)
        let w = Double(bk.n)
        vals.append(v)
        sum += v * w
        n += w
        mx = Swift.max(mx, real(bk.max, s.scale))
        if let t = thr, v > t { above += w }
    }
    if vals.isEmpty { return nil }
    vals.sort()
    return Stats(name: s.name, unit: unitSuffix(unitOf(s.name)), avg: sum / n, p5: quantile(vals, 0.05), p50: quantile(vals, 0.5),
                 p95: quantile(vals, 0.95), max: mx, thr: thr, above: thr != nil ? 100 * above / n : nil)
}

private func summaryWanted(_ name: String) -> Bool { !name.hasPrefix("c.") } // per-core: see cpu

private struct EnergyStats {
    var kwh: Double = 0
    var coveredS: Double = 0
    var avgW: Double = 0
    var idleW: Double? = nil
    var method: PowerMethod? = nil
}

/// Real value of series `name` at bucket i of frame f.
private func look(_ f: RFrame, _ i: Int) -> (String) -> Double? {
    { name in
        guard let s = f.find(name), i < s.b.count else { return nil }
        let bk = s.b[i]
        return bk.n <= 0 ? nil : real(bk.avg, s.scale)
    }
}

private func computeEnergy(_ src: Source, _ start: Int64, _ end: Int64, _ step: UInt32) throws -> EnergyStats {
    let inputs = powerInputs(src.names)
    var es = EnergyStats()
    if inputs.isEmpty { return es }
    let f = try src.query(inputs, start, end, step)
    var ws: [Double] = []
    let p = src.params
    var j: Double = 0
    for i in 0..<Int(f.nb) {
        // samples in this bucket: the most-covered input
        var n: Int32 = 0
        for s in f.series where i < s.b.count { n = max(n, s.b[i].n) }
        if n <= 0 { continue }
        guard let wl = wallPower(look(f, i), src.names, p) else { continue }
        es.method = wl.method
        let secs = Double(n) * Double(src.interval)
        // rollup buckets count samples of the underlying interval
        let covered = min(secs, Double(step))
        j += wl.w * covered
        es.coveredS += covered
        ws.append(wl.w)
    }
    es.kwh = j / 3.6e6
    if es.coveredS > 0 { es.avgW = j / es.coveredS }
    if !ws.isEmpty {
        ws.sort()
        es.idleW = quantile(ws, 0.05)
    }
    return es
}

func summary(_ cfg: Config, _ host: String?, _ sinceArg: String?, _ asJson: Bool) throws {
    let src = try Source(cfg, host)
    let now = now()
    let startRaw = try parseSince(sinceArg, "7d")
    let span = now &- startRaw
    let step = pickStep(src.interval, span, MAX_BUCKETS)
    let start = startRaw - modFloor(startRaw, Int64(step))
    var stats: [Stats] = []
    var tier = ""
    var coverage: Double = 0
    for name in src.names where summaryWanted(name) {
        let f = try src.query([name], start, now, step)
        tier = f.tier
        guard let s0 = f.series.first else { continue }
        if name == "cpu" {
            var n: Double = 0
            for bk in s0.b where bk.n > 0 { n += Double(bk.n) }
            let perBucket = Double(step) / Double(src.interval)
            coverage = 100 * n / (perBucket * Double(f.nb))
        }
        if let st = computeStats(s0) { stats.append(st) }
    }
    let es = try computeEnergy(src, start, now, step)
    let price = src.num("price_per_kwh")
    let cur = src.get("currency") ?? "$"
    var out = Out()
    defer { out.flush() }
    if asJson {
        out.put("{\"host\":\(zigJsonStr(src.label)),\"start\":\(start),\"end\":\(now),\"step\":\(step),\"tier\":\(zigJsonStr(tier))")
        out.put(",\"coverage_pct\":\(jsonNum(coverage)),\"series\":[")
        for (i, s) in stats.enumerated() {
            if i > 0 { out.put(",") }
            out.put("{\"name\":\(zigJsonStr(s.name)),\"unit\":\(zigJsonStr(s.unit))")
            out.put(",\"avg\":\(jsonNum(s.avg)),\"p5\":\(jsonNum(s.p5)),\"p50\":\(jsonNum(s.p50)),\"p95\":\(jsonNum(s.p95)),\"max\":\(jsonNum(s.max))")
            out.put(",\"threshold\":\(jsonNum(s.thr)),\"above_pct\":\(jsonNum(s.above))}")
        }
        out.put("],\"energy\":{\"kwh\":\(jsonNum(es.kwh)),\"avg_w\":\(jsonNum(es.avgW)),\"covered_s\":\(jsonNum(es.coveredS))")
        out.put(",\"cost\":\(jsonNum(price.map { es.kwh * $0 })),\"currency\":\(zigJsonStr(cur))")
        out.put(",\"idle_w\":\(jsonNum(es.idleW)),\"idle_kwh_year\":\(jsonNum(es.idleW.map { $0 * 8.766 }))")
        var idleCost: Double? = nil
        if let w = es.idleW, let p = price { idleCost = w * 8.766 * p }
        out.put(",\"idle_cost_year\":\(jsonNum(idleCost)),\"method\":\(zigJsonStr(es.method?.tag ?? "none"))}}\n")
        return
    }
    out.put("\(src.label)  ·  \(fmtTime(start)) → \(fmtTime(now))  ·  coverage \(zf(coverage, 1))%  ·  \(tier) tier, \(step)s buckets\n\n")
    out.put("\(rpad("series", 18)) \(lpad("unit", 6)) \(lpad("avg", 9)) \(lpad("p5", 9)) \(lpad("p50", 9)) \(lpad("p95", 9)) \(lpad("max", 9))  time above\n")
    for s in stats {
        var above = ""
        if let p = s.above { above = "\(lpad(zf(p, 1), 5))% >\(zf(s.thr!))" }
        out.put("\(rpad(s.name, 18)) \(lpad(s.unit, 6)) \(lpad(zf(s.avg, 1), 9)) \(lpad(zf(s.p5, 1), 9)) \(lpad(zf(s.p50, 1), 9)) "
            + "\(lpad(zf(s.p95, 1), 9)) \(lpad(zf(s.max, 1), 9))  \(above)\n")
    }
    out.put("\n")
    if let m = es.method {
        out.put("energy   \(zf(es.kwh, 2)) kWh over \(zf(es.coveredS / 3600, 1)) h  ·  avg \(zf(es.avgW, 0)) W  ·  \(m.text)\n")
        if let p = price { out.put("cost     \(cur)\(zf(es.kwh * p, 2)) at \(cur)\(zf(p))/kWh\n") }
        if let w = es.idleW {
            out.put("idle     floor (p5) \(zf(w, 0)) W  ·  \(zf(w * 8.766, 0)) kWh/year")
            if let p = price { out.put("  ·  \(cur)\(zf(w * 8.766 * p, 0))/year") }
            out.put("\n")
        }
    } else {
        out.put("energy   no power series recorded\n")
    }
}

// ---------------------------------------------------------------- jobs

private struct JobRow {
    var key: String
    var count = 0
    var live = 0
    var wall: Double = 0
    var resCoreS: Double = 0
    var usedCoreS: Double = 0
    var p95Max: Double = 0
    var memPeak: Double = 0
    var resMem: Double = 0
    var vramPeak: Double = 0
    var gpuS: Double = 0
    var wh: Double = 0
    var lastEnd: Double = 0
}

private func jnum(_ v: JSON?) -> Double { v?.number ?? 0 }
private func jstr(_ v: JSON?) -> String { v?.string ?? "" }

func jobsReport(_ cfg: Config, _ host: String?, _ sinceArg: String?, _ by: String?, _ asJson: Bool) throws {
    let src = try Source(cfg, host)
    let since = try parseSince(sinceArg, "7d")
    let text = try src.jobsJson(since)
    var out = Out()
    defer { out.flush() }
    if asJson && by == nil {
        out.buf.append(contentsOf: text)
        out.put("\n")
        return
    }
    // the reply comes from the socket or the network: anything but an
    // object is Corrupt
    guard let v = try? JSON.parse(text), case .obj = v else { throw VError.corrupt }
    var keyField: String? = nil
    if let b = by {
        if b == "label" || b == "as" || b == "repo" {
            keyField = b
        } else if b == "agent" || b == "requester" {
            keyField = "as"
        } else {
            eprint("\(PROG): --by takes label, as (requester) or repo\n")
            throw VError.badArgs
        }
    }
    var rows: [JobRow] = []
    for part in ["live", "done"] {
        guard let arr = v[part]?.array else { continue }
        for o in arr {
            guard case .obj = o else { continue }
            let key = keyField.map { jstr(o[$0]) } ?? jstr(o["lease"])
            var ri: Int? = nil
            if keyField != nil { ri = rows.firstIndex { $0.key == key } }
            if ri == nil {
                let label = jstr(o["label"])
                rows.append(JobRow(key: keyField == nil && !label.isEmpty ? label : key))
                ri = rows.count - 1
            }
            let i = ri!
            let wall = jnum(o["wall"])
            rows[i].count += 1
            if part == "live" { rows[i].live += 1 }
            rows[i].wall += wall
            rows[i].resCoreS += jnum(o["res_cores"]) * wall
            rows[i].usedCoreS += jnum(o["cores_avg"]) * wall
            rows[i].p95Max = max(rows[i].p95Max, jnum(o["cores_p95"]))
            rows[i].memPeak = max(rows[i].memPeak, jnum(o["mem_peak"]))
            rows[i].resMem = max(rows[i].resMem, jnum(o["res_mem"]))
            rows[i].vramPeak = max(rows[i].vramPeak, jnum(o["vram_peak"]))
            rows[i].gpuS += jnum(o["gpu_active_s"])
            rows[i].wh += jnum(o["e_wh"])
            rows[i].lastEnd = max(rows[i].lastEnd, o["end"] != nil ? jnum(o["end"]) : Double(now()))
        }
    }
    // stable sort by energy, descending (Zig's std.mem.sort is stable)
    rows = rows.enumerated().sorted { a, b in a.element.wh != b.element.wh ? a.element.wh > b.element.wh : a.offset < b.offset }.map { $0.element }
    let price = src.num("price_per_kwh")
    let cur = src.get("currency") ?? "$"
    if asJson {
        out.put("[")
        for (i, r) in rows.enumerated() {
            if i > 0 { out.put(",") }
            out.put("{\"key\":\(zigJsonStr(r.key)),\"jobs\":\(r.count),\"live\":\(r.live),\"wall_s\":\(zf(r.wall, 0)),\"reserved_core_h\":\(zf(r.resCoreS / 3600, 2))")
            out.put(",\"used_core_h\":\(zf(r.usedCoreS / 3600, 2)),\"cores_p95_max\":\(zf(r.p95Max, 2)),\"mem_peak\":\(zf(r.memPeak, 0)),\"res_mem\":\(zf(r.resMem, 0))")
            out.put(",\"vram_peak\":\(zf(r.vramPeak, 0)),\"gpu_active_s\":\(zf(r.gpuS, 0)),\"wh\":\(zf(r.wh, 2)),\"cost\":\(jsonNum(price.map { r.wh / 1000 * $0 }))}")
        }
        out.put("]\n")
        return
    }
    out.put("\(src.label)  ·  jobs since \(fmtTime(since))\(src.conn == nil ? " (finished jobs only)" : "")\n\n")
    out.put("\(rpad(keyField ?? "job", 30)) \(lpad("n", 4)) \(lpad("wall", 8)) \(lpad("core-h used/res", 13)) \(lpad("p95", 5)) \(lpad("mem peak/res", 15)) "
        + "\(lpad("vram", 7)) \(lpad("gpu-h", 6)) \(lpad("energy", 9)) \(lpad("cost", 8))\n")
    for r in rows {
        let kb = Array(r.key.utf8)
        let key = kb.isEmpty ? "(none)" : utf8Prefix(kb, 30)
        let core = "\(zf(r.usedCoreS / 3600, 1))/\(zf(r.resCoreS / 3600, 1))"
        let mem = "\(bytesStr(r.memPeak))/\(r.resMem > 0 ? bytesStr(r.resMem) : "-")"
        let cost = price.map { "\(cur)\(zf(r.wh / 1000 * $0, 2))" } ?? "-"
        out.put("\(rpad(key, 30)) \(lpad(String(r.count), 4)) \(lpad(dur(r.wall), 8)) \(lpad(core, 13)) \(lpad(zf(r.p95Max, 1), 5)) \(lpad(mem, 15)) "
            + "\(lpad(r.vramPeak > 0 ? bytesStr(r.vramPeak) : "-", 7)) \(lpad(zf(r.gpuS / 3600, 1), 6)) \(lpad(zf(r.wh, 1) + "Wh", 9)) \(lpad(cost, 8))"
            + "\(r.live > 0 ? "  (running)" : "")\n")
    }
    if rows.isEmpty {
        // why nothing is listed: tracking off (info jobs=0), agent-coord not
        // installed (the answer's agent_coord is false), or no jobs
        let note = src.get("jobs") == "0" ? jobsMsgOff
            : v["agent_coord"] == .bool(false) ? jobsMsgNoAgentCoord : "no agent-coord jobs in this period"
        out.put(note + "\n")
    }
}

private func dur(_ sIn: Double) -> String {
    let s = UInt64(clamping: sat64(max(sIn, 0)))
    if s < 3600 { return "\(s / 60)m\(pad0(Int(s % 60), 2))s" }
    if s < 86400 * 2 { return "\(s / 3600)h\(pad0(Int(s % 3600 / 60), 2))m" }
    return "\(s / 86400)d\(pad0(Int(s % 86400 / 3600), 2))h"
}

private func bytesStr(_ n: Double) -> String { humanBytes(max(n, 0)) }

// ---------------------------------------------------------------- export

func exportCsv(_ cfg: Config, _ host: String?, _ sinceArg: String?, _ untilArg: String?, _ stepArg: String?, _ seriesArg: String?, _ withWall: Bool) throws {
    let src = try Source(cfg, host)
    let startRaw = try parseSince(sinceArg, "1d")
    var end = now()
    if let u = untilArg {
        guard let t = parseTime(u, now()) else { throw VError.badArgs }
        end = t
    }
    if startRaw <= -SANE_TIME || startRaw >= SANE_TIME || end <= -SANE_TIME || end >= SANE_TIME { throw VError.badArgs }
    if end <= startRaw { throw VError.badArgs }
    let (span, o) = end.subtractingReportingOverflow(startRaw)
    if o { throw VError.badArgs }
    var step: UInt32
    if let s = stepArg {
        guard let d = parseDuration(s), d <= Int64(UInt32.max) else { throw VError.badArgs }
        step = UInt32(d)
    } else {
        step = pickStep(src.interval, span, 200_000)
    }
    step = max(step, src.interval)
    if span / Int64(step) > 200_000 { step = pickStep(src.interval, span, 200_000) }
    let start = startRaw - modFloor(startRaw, Int64(step))
    // before the columns are allocated (daemon or not)
    if let e = checkQuery(start, end, step, []) { throw VError(e) }
    var names: [String] = []
    if let list = seriesArg {
        names = list.split(separator: ",").map(String.init)
    } else {
        names = src.names.filter(summaryWanted)
    }
    // one column at a time keeps frames small
    let nb = Int(divFloor(end - start + Int64(step) - 1, Int64(step)))
    var cols: [[Double]] = []
    for n in names {
        var col = [Double](repeating: .nan, count: nb)
        let f = try src.query([n], start, end, step)
        if let s = f.series.first {
            for (i, bk) in s.b.enumerated() where bk.n > 0 && i < nb { col[i] = real(bk.avg, s.scale) }
        }
        cols.append(col)
    }
    var wallCol: [Double]? = nil
    if withWall {
        let inputs = powerInputs(src.names)
        if !inputs.isEmpty {
            let f = try src.query(inputs, start, end, step)
            var wc = [Double](repeating: .nan, count: nb)
            for i in 0..<min(nb, Int(f.nb)) {
                if let w = wallPower(look(f, i), src.names, src.params) { wc[i] = w.w }
            }
            wallCol = wc
        }
    }
    var out = Out()
    defer { out.flush() }
    out.put("time,unix")
    for n in names { out.put(",\(n)") }
    if wallCol != nil { out.put(",wall_w") }
    out.put("\n")
    for i in 0..<nb {
        if !cols.contains(where: { !$0[i].isNaN }) { continue }
        let t = start + Int64(i) * Int64(step)
        let tm = localTm(t)
        // straight into the output buffer: no String per cell
        appendPad0(&out.buf, tm.year, 4)
        out.buf.append(UInt8(ascii: "-"))
        appendPad0(&out.buf, tm.mon, 2)
        out.buf.append(UInt8(ascii: "-"))
        appendPad0(&out.buf, tm.mday, 2)
        out.buf.append(UInt8(ascii: "T"))
        appendPad0(&out.buf, tm.hour, 2)
        out.buf.append(UInt8(ascii: ":"))
        appendPad0(&out.buf, tm.min, 2)
        out.buf.append(UInt8(ascii: ":"))
        appendPad0(&out.buf, tm.sec, 2)
        out.buf.append(UInt8(ascii: ","))
        if t < 0 { out.buf.append(UInt8(ascii: "-")) }
        appendDecimal(&out.buf, t.magnitude)
        for col in cols {
            out.buf.append(UInt8(ascii: ","))
            let x = col[i]
            if !x.isNaN { zfAppend(&out.buf, x) }
        }
        if let wc = wallCol {
            out.buf.append(UInt8(ascii: ","))
            if !wc[i].isNaN { zfAppend(&out.buf, wc[i], 1) }
        }
        out.buf.append(10)
        out.maybeFlush()
    }
}
