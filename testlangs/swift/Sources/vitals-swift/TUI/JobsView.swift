// TUI jobs view: live agent-coord jobs (reserved vs used cores, memory, GPU,
// power, energy) plus jobs that ended in the last 24 h. Data comes from the
// daemon's 'j' request every 2 s.

private let MAX_ROWS = 48

private struct JRow {
    var lease = "", label = "", who = ""
    var wall = 0.0, resCores = 0.0, resMem = 0.0
    var coresNow: Double? = nil
    var coresAvg = 0.0, coresP95 = 0.0
    var memNow: Double? = nil
    var memPeak = 0.0
    var vram: Double? = nil
    var vramPeak = 0.0
    var sm: Double? = nil
    var watts: Double? = nil
    var eWh = 0.0, end = 0.0
    var spark = [Float?](repeating: nil, count: 60)

    init(_ o: JSON) {
        func n(_ k: String) -> Double { o.num(k) ?? 0 }
        lease = o.str("lease"); label = o.str("label"); who = o.str("as")
        wall = n("wall"); resCores = n("res_cores"); resMem = n("res_mem")
        coresAvg = n("cores_avg"); coresP95 = n("cores_p95"); memPeak = n("mem_peak")
        vramPeak = n("vram_peak"); eWh = n("e_wh"); end = n("end")
        if let now = o["now"], case .obj = now {
            coresNow = now.num("cpu"); memNow = now.num("mem"); vram = now.num("vram")
            sm = now.num("sm"); watts = now.num("w")
        }
        if let sp = o["spark"]?.array {
            for (i, e) in sp.prefix(60).enumerated() { spark[i] = e.number.map { Float($0) } }
        }
    }

    var name: String { label.isEmpty ? lease : label }
}

private func rows(_ v: JSON?) -> [JRow] {
    guard let a = v?.array else { return [] }
    var out: [JRow] = []
    for o in a {
        if case .obj = o {
            if out.count >= MAX_ROWS { break }
            out.append(JRow(o))
        }
    }
    return out
}

private func dur(_ s: Double) -> String {
    let v = sat64(Swift.max(0, s.isNaN ? 0 : s))
    if v < 3600 { return "\(v / 60)m\(pad0(Int(v % 60), 2))s" }
    if v < 86400 { return "\(v / 3600)h\(pad0(Int(v % 3600 / 60), 2))m" }
    return "\(v / 86400)d\(pad0(Int(v % 86400 / 3600), 2))h"
}

/// Stable sort by key, descending.
private func sortDesc(_ a: inout [JRow], _ key: (JRow) -> Double) {
    let idx = a.indices.sorted { i, j in
        let (x, y) = (key(a[i]), key(a[j]))
        if x != y { return x > y }
        return i < j
    }
    a = idx.map { a[$0] }
}

final class JobsView {
    var lastReqNs: UInt64 = 0
    private var live: [JRow] = []
    private var done: [JRow] = []
    private(set) var have = false
    /// Last jobs answer as received (the per-host cache keeps a copy).
    var raw: [UInt8] = []
    /// When the shown list was cached, or 0 when fresh from the daemon.
    var cachedAt: Int64 = 0
    /// Jobs are process trees: measured energy, no pressure or per-process GPU.
    var macos = false
    /// The daemon's config turns job tracking off (info jobs=0).
    var off = false
    /// The answer says agent-coord's state.json is missing (agent_coord
    /// false; an older daemon does not say, and counts as found).
    private(set) var noAgentCoord = false

    /// Ask for the jobs list at most every 2 s.
    func maybeRequest(_ cn: Conn) {
        let n = monoNs()
        if lastReqNs != 0 && n &- lastReqNs < 2_000_000_000 { return }
        lastReqNs = n
        var b: [UInt8] = []
        encodeJobs(&b, now() - 86400)
        try? cn.send(b)
    }

    func onJobs(_ payload: [UInt8]) {
        raw = payload
        cachedAt = 0
        parse(payload)
    }

    func restore(_ payload: [UInt8], _ saved: Int64) {
        raw = payload
        parse(payload)
        cachedAt = have ? saved : 0
    }

    func reset() {
        have = false
        live = []
        done = []
        cachedAt = 0
        raw = []
        lastReqNs = 0
    }

    private func parse(_ payload: [UInt8]) {
        guard let v = try? JSON.parse(payload), case .obj = v else { return }
        noAgentCoord = v["agent_coord"] == .bool(false)
        live = rows(v["live"])
        done = rows(v["done"])
        sortDesc(&done) { $0.end }
        sortDesc(&live) { $0.watts ?? 0 }
        have = true
    }

    /// `tracked`: nil while the host's info is unknown, false when its
    /// daemon does not track agent-coord jobs.
    func draw(_ s: Screen, _ host: String, _ connected: Bool, _ tracked: Bool?, _ price: Double?, _ cur: String) {
        func cost(_ wh: Double) -> String {
            guard let p = price else { return "" }
            return " \(cur)\(zf(wh / 1000 * p, 2))"
        }
        var y = 0
        let w = s.w
        let hl = s.text(0, y, host, .bold_, w)
        let tx = hl + s.text(hl, y, " · jobs", .dim_, Swift.max(0, w - hl))
        if cachedAt != 0 && have {
            let age = Swift.max(0, now() - cachedAt)
            s.text(tx, y, " · cached \(age)s ago", .dim_, Swift.max(0, w - tx))
        }
        y += 1
        if !connected {
            s.text(0, y + 1, "jobs need a daemon (vitals daemon)", .dim_, w)
            return
        }
        guard let tr = tracked else {
            s.text(0, y + 1, "loading…", .dim_, w)
            return
        }
        if !tr {
            s.text(0, y + 1, off ? jobsMsgOff : jobsMsgOld, .dim_, w)
            return
        }
        if !have {
            s.text(0, y + 1, "loading…", .dim_, w)
            return
        }
        s.repeat(0, y, "─", w, .dim_)
        s.text(2, y, " running \(live.count) ", .bold_, w)
        y += 1
        if live.isEmpty {
            s.text(0, y, noAgentCoord ? jobsMsgNoAgentCoord : "no agent-coord jobs running", .dim_, w)
            y += 1
        }
        let nameW = Swift.min(w / 4, 28)
        for r in live {
            if y + 2 >= s.h { break }
            s.text(0, y, r.name, .bold_, nameW)
            var x = nameW + 1
            s.text(x, y, fmtCut("\(r.who) \(r.lease)", 256), .dim_, Swift.max(0, w - x))
            let wall = dur(r.wall)
            if w > wall.utf8.count { s.text(w - wall.utf8.count, y, wall, .dim_, wall.utf8.count) }
            y += 1
            let cn = r.coresNow ?? 0
            let pct: Double? = r.resCores > 0 ? cn / r.resCores * 100 : nil
            x = s.text(0, y, "CPU \(lpad(zf(cn, 2), 5))/\(rpad(zf(r.resCores, 1), 4))", pctColor(pct), w) + 1
            let sw = Swift.min(Swift.min(w / 4, 30), r.spark.count)
            var top = Float(Swift.max(r.resCores, 1))
            for q in r.spark { if let q = q { top = Swift.max(top, q) } }
            for i in 0..<Swift.max(0, sw) {
                guard let val = r.spark[r.spark.count - sw + i] else { continue }
                let lf = (val / top * 8).rounded()
                let lvl = lf.isNaN ? 0 : Int(Swift.min(Swift.max(lf, 0), 8))
                let red = r.resCores > 0 && Double(val) > r.resCores * 1.05
                s.put(x + i, y, BLOCKS[lvl], .fg(red ? .red : .cyan))
            }
            x += Swift.max(0, sw) + 2
            let res = r.resMem > 0 ? human(r.resMem, "") : "-"
            let mem = "mem \(human((r.memNow ?? 0) * 1048576, "")) pk \(human(r.memPeak, ""))/\(res)"
            x += s.text(x, y, mem, .plain, Swift.max(0, w - x)) + 2
            if r.vram != nil || r.vramPeak > 0 {
                let g = "GPU \(zf(r.sm ?? 0, 0))% \(human((r.vram ?? 0) * 1048576, ""))"
                x += s.text(x, y, g, pctColor(r.sm), Swift.max(0, w - x)) + 2
            }
            let pw = "\(r.watts.map(wattsStr) ?? "n/a") \(zf(r.eWh, 1))Wh\(cost(r.eWh))"
            let pl = ulen(pw)
            if w > x + pl {
                s.text(w - pl, y, pw, .fg(.yellow), pl)
            } else {
                s.text(x, y, pw, .fg(.yellow), Swift.max(0, w - x))
            }
            y += 1
        }
        if y + 2 < s.h {
            s.repeat(0, y, "─", w, .dim_)
            s.text(2, y, " ended in 24h: \(done.count) ", .bold_, w)
            y += 1
        }
        for r in done {
            if y + 1 >= s.h { break }
            s.text(0, y, r.name, .plain, nameW)
            let tm = localTm(sat64(r.end))
            let line = "\(pad0(tm.hour, 2)):\(pad0(tm.min, 2)) \(lpad(dur(r.wall), 7)) cores \(zf(r.coresAvg, 1))/\(zf(r.resCores, 1)) p95 \(zf(r.coresP95, 1))  pk \(human(r.memPeak, ""))  \(zf(r.eWh, 1))Wh\(cost(r.eWh))"
            let over = r.resCores > 0 && r.coresP95 > r.resCores * 1.1
            s.text(nameW + 1, y, line, over ? .fg(.yellow) : .dim_, Swift.max(0, w - nameW - 1))
            y += 1
        }
        s.text(0, s.h - 1, macos ? "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a"
            : "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM", .dim_, w)
    }
}
