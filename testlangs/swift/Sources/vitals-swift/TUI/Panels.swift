// The btop view's process and sensors boxes: request state (answers from
// the daemon's `p` / `n` requests, or the local collector), key handling and
// drawing. Requests are sent only while a box is on screen and only to
// daemons that advertise them (`procs=` / `sensors=1` info keys), so older
// daemons never see an unknown request.

let PANEL_MAX_ROWS = 500
let PANEL_MAX_SENSORS = 1024

/// Hotkeys of the sort keys, in ProcKey order.
let SORT_KEYS: [UInt8] = [UInt8(ascii: "c"), UInt8(ascii: "m"), UInt8(ascii: "d"), UInt8(ascii: "n"), UInt8(ascii: "e")]

final class PanelState {
    var key = ProcKey.cpu
    var scroll = 0
    var hdr = ProcHeader()
    var rows: [ProcRow] = []
    var haveProcs = false
    var ents: [SensorEntry] = []
    var haveSensors = false
    var pReqNs: UInt64 = 0
    var sReqNs: UInt64 = 0
    /// set while drawing: the boxes are on screen (requests are made only then)
    var wantProcs = false
    var wantSensors = false
    /// process rows that fit in the box (scroll paging, request size)
    var visible = 20

    /// Another host: nothing of the previous one stays.
    func reset() {
        rows = []
        ents = []
        haveProcs = false
        haveSensors = false
        pReqNs = 0
        sReqNs = 0
        scroll = 0
        hdr = ProcHeader()
    }

    func onProcs(_ payload: [UInt8]) {
        (hdr, rows) = parseProcs(payload, PANEL_MAX_ROWS)
        haveProcs = true
    }

    func onSensors(_ payload: [UInt8]) {
        ents = parseSensors(payload, PANEL_MAX_SENSORS)
        haveSensors = true
    }

    var wantRows: Int { Swift.min(PANEL_MAX_ROWS, Swift.max(40, scroll + visible + 20)) }

    /// Ask the daemon for what the visible boxes show: processes every
    /// sampling interval, at least 2 s and at least the daemon's scan
    /// interval (`interval=` in the P header: 4 s on hosts with many
    /// processes), sensors every 5 s. Old daemons (no info key) are never
    /// asked.
    func maybeRequest(_ cn: Conn, _ info: Info, _ intervalS: UInt32) {
        let now = monoNs()
        // the first answer after a pause has no rates (window=0): ask again in 1 s
        // (the daemon rescans at most every `interval` s, so asking faster
        // gains nothing)
        let scanS: UInt64 = hdr.interval >= 1 && hdr.interval <= 60 ? UInt64(hdr.interval) : 0
        let every: UInt64 = haveProcs && hdr.window == 0 ? 1_000_000_000 : Swift.max(UInt64(intervalS), 2, scanS) * 1_000_000_000
        if wantProcs && supportsProcs(info) && (pReqNs == 0 || now &- pReqNs >= every && now > pReqNs) {
            pReqNs = now
            let n = UInt16(wantRows)
            try? cn.send([4, 0, 0, 0, UInt8(ascii: "p"), key.rawValue, UInt8(n & 0xFF), UInt8(n >> 8)])
        }
        if wantSensors && supportsSensors(info) && (sReqNs == 0 || now &- sReqNs >= 5_000_000_000 && now > sReqNs) {
            sReqNs = now
            try? cn.send([1, 0, 0, 0, UInt8(ascii: "n")])
        }
    }

    /// Standalone TUI: the same answers from an in-process scanner and collector.
    func localRefresh(_ l: inout LocalSampler, _ cpuW: Double?) {
        var b: [UInt8] = []
        if wantProcs {
            if key == .net { l.procs.wantNet(monoNs()) }
            // every refresh on small hosts (as before); at the long period
            // on hosts with many processes, re-sorting the last scan in
            // between when the key or the scroll position changed
            let now0 = monoNs()
            let scan = l.procs.periodNs <= PROC_PERIOD_SMALL_NS || l.procs.windowS == 0 || l.procs.due(now0, 100_000_000)
            if scan { l.procs.scan(now0, l.procsW.take(cpuW)) }
            if scan || pReqNs == 0 {
                pReqNs = now0
                l.procs.write(&b, key: key, n: wantRows, args: true)
                onProcs(b)
            }
        }
        let now = monoNs()
        if wantSensors && (sReqNs == 0 || now &- sReqNs >= 5_000_000_000 && now > sReqNs) {
            sReqNs = now
            b = Array("t=0\n\n".utf8)
            l.col.sensorList(l.reg, l.sample, &b)
            onSensors(b)
        }
    }

    /// A key for the boxes; true when handled. Sort keys the host does not
    /// offer do nothing (they are not shown either).
    func onKey(_ k: UInt8, _ info: Info) -> Bool {
        guard let i = SORT_KEYS.firstIndex(of: k), let pk = ProcKey(rawValue: UInt8(i)) else { return false }
        if !hasProcKey(info, pk) { return false }
        key = pk
        scroll = 0
        pReqNs = 0
        return true
    }

    /// Scroll the process list by `n` rows (negative: up).
    func scrollBy(_ n: Int) {
        scroll = Swift.min(Swift.max(scroll + n, 0), maxScroll)
        pReqNs = 0
    }

    var maxScroll: Int {
        let total = Swift.max(Swift.max(hdr.procs - hdr.unreadable, 0), rows.count)
        return Swift.max(Swift.min(total, PANEL_MAX_ROWS) - visible, 0)
    }
}

func supportsProcs(_ info: Info) -> Bool { !(info.get("procs") ?? "").isEmpty }
func supportsSensors(_ info: Info) -> Bool { info.get("sensors") != nil }

func hasProcKey(_ info: Info, _ k: ProcKey) -> Bool {
    let v = info.get("procs") ?? ""
    for name in v.split(separator: ",", omittingEmptySubsequences: false) where name == procKeyName(k) { return true }
    return false
}

// ---------------------------------------------------------------- drawing

/// A byte rate for a column headed "/s": "1.2M", "0".
private func rate(_ v: Double?) -> String {
    guard let x = v else { return "-" }
    if x < 0.5 { return "0" }
    return human(x, "")
}

/// The command line without what the name already says: arguments after
/// argv[0] when argv[0] is the program itself, else argv[0]'s base name
/// and the arguments.
func argsTail(_ name: String, _ args: String) -> String {
    let n = Array(name.utf8), a = Array(args.utf8)
    let sp8 = UInt8(ascii: " "), sl8 = UInt8(ascii: "/")
    func trimStart(_ s: ArraySlice<UInt8>) -> String {
        String(decoding: s.drop { $0 == sp8 }, as: UTF8.self)
    }
    // a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
    if !a.isEmpty && a[0] == sl8 && !n.isEmpty {
        let app = Array(".app/".utf8)
        var pos = 0
        while let at = indexOfBytes(a, n, pos) {
            let end = at + n.count
            if at > 0 && a[at - 1] == sl8 && (end == a.count || a[end] == sp8) {
                if !a[0..<at].contains(sp8) || indexOfBytes(Array(a[0..<at]), app, 0) != nil { return trimStart(a[end...]) }
            }
            pos = at + 1
        }
    }
    let sp = a.firstIndex(of: sp8) ?? a.count
    guard let slash = a[0..<sp].lastIndex(of: sl8) else { return args }
    let base = a[(slash + 1)..<sp]
    let rest = trimStart(a[sp...])
    // macOS truncates p_comm to 16 bytes
    if base.elementsEqual(n) || (n.count >= 15 && base.starts(with: n)) { return rest }
    return String(decoding: a[(slash + 1)...], as: UTF8.self)
}

private func indexOfBytes(_ h: [UInt8], _ n: [UInt8], _ from: Int) -> Int? {
    if n.isEmpty || h.count < n.count || from > h.count - n.count { return nil }
    var i = from
    while i + n.count <= h.count {
        if h[i] == n[0] && h[i..<(i + n.count)].elementsEqual(n) { return i }
        i += 1
    }
    return nil
}

private enum PCol { case pid, name, user, cpu, mem, disk, net, energy }

private func isSortCol(_ c: PCol, _ k: ProcKey) -> Bool {
    switch k {
    case .cpu: return c == .cpu
    case .mem: return c == .mem
    case .disk: return c == .disk
    case .net: return c == .net
    case .energy: return c == .energy
    }
}

/// The process box: a header row and one row per process, sorted by the
/// chosen key; the sort keys the host offers are tags in the top border,
/// the scroll position in the bottom one.
func procBox(_ st: TState, _ s: Screen, _ r: Rect) {
    let pv = st.pv
    pv.wantProcs = true
    // the wheel over the box scrolls the list
    st.procsOnScreen = st.hits.add(r.x, r.y, r.w, r.h, .procs)
    let col = gTheme.procBox
    let inr = boxR(s, r, col, "proc")
    // sort keys, right-aligned in the top border: "c cpu" with the hotkey
    // lit; narrower: "c▼ m d"; narrower still: only the active key. The
    // title ("proc", 8 columns with its corner) is never overwritten.
    do {
        var fullW = 0, shortW = 0
        for i in 0..<SORT_KEYS.count {
            let k = ProcKey(rawValue: UInt8(i))!
            if !hasProcKey(st.info, k) { continue }
            let act = pv.key == k ? 1 : 0
            fullW += 2 + 2 + PROC_KEY_NAMES[i].utf8.count + act
            shortW += 2 + 1 + act
        }
        let titleW = 9
        let mode = fullW + titleW <= r.w ? 2 : shortW + titleW <= r.w ? 1 : 0
        var end = Swift.max(r.w - 1, 0)
        var i = SORT_KEYS.count
        while i > 0 {
            i -= 1
            let k = ProcKey(rawValue: UInt8(i))!
            if !hasProcKey(st.info, k) { continue }
            let active = pv.key == k
            if mode == 0 && !active { continue }
            let kb = String(UnicodeScalar(SORT_KEYS[i]))
            let t2 = mode == 2 ? " \(PROC_KEY_NAMES[i])\(active ? "▼" : "")" : active ? "▼" : ""
            let segs: [Seg] = [(kb, hiSt()), (t2, active ? titleSt() : inactive())]
            if end < titleW + tagWidth(segs) { break }
            let w = tagR(s, r, end, 0, col, segs, false)
            if w == 0 { break }
            // a click on the tag sorts as its key does
            st.hits.add(r.x + end - w, r.y, w, 1, .key(SORT_KEYS[i]))
            end -= w
        }
    }
    if inr.r.w < 14 || inr.r.h < 2 { return }
    if !pv.haveProcs {
        let m = st.loadingMsg() ?? "loading…"
        inr.text(s, Swift.max(inr.r.w - ulen(m), 0) / 2, inr.r.h / 2, cut(m, inr.r.w), .plain)
        return
    }
    let W = inr.r.w
    let H = inr.r.h
    pv.visible = H - 1
    if pv.scroll > pv.maxScroll { pv.scroll = pv.maxScroll }
    let hdr = pv.hdr
    func has(_ k: ProcKey) -> Bool { hdr.keys[Int(k.rawValue)] }
    // command lines come only over the Unix socket (proc_args = "local")
    let anyArgs = pv.rows.contains { !$0.args.isEmpty }
    let netData = pv.rows.contains { $0.rx != nil || $0.tx != nil }
    // columns (right to left priority: what is dropped first when narrow)
    let want: [(c: PCol, w: Int, on: Bool)] = [
        (.pid, 8, true), // Linux pids reach 7 digits
        (.user, 9, gPrivacy == 0 && W >= 66),
        (.cpu, 6, true),
        (.mem, 7, true),
        (.disk, 8, has(.disk)),
        (.net, 8, has(.net) && (netData || pv.key == .net)),
        (.energy, 7, has(.energy)),
    ]
    var on = want.map { $0.on }
    let nameMin = 14
    let dropOrder: [PCol] = [.user, .net, .disk, .energy, .pid, .mem]
    while true {
        var used = 0
        for (i, x) in want.enumerated() where on[i] { used += x.w }
        if used + nameMin <= W { break }
        var dropped = false
        for dc in dropOrder {
            for (i, x) in want.enumerated() where x.c == dc && on[i] && !isSortCol(dc, pv.key) {
                on[i] = false
                dropped = true
                break
            }
            if dropped { break }
        }
        if !dropped { break }
    }
    var fixed = 0
    for (i, x) in want.enumerated() where on[i] { fixed += x.w }
    let nameW = Swift.max(W - fixed, 0)
    // header row, laid out as the rows are: without the pid column the
    // name comes first
    do {
        var x = 0
        let hs = titleSt()
        let prog = gPrivacy == 0 && anyArgs && nameW >= 18 ? "Program  Command" : "Program"
        if !on[0] {
            inr.text(s, 0, 0, prog, hs)
            x = nameW
        }
        for (i, c) in want.enumerated() where on[i] {
            if c.c == .pid {
                inr.textR(s, x + c.w - 1, 0, "Pid", hs)
                x += c.w
                inr.text(s, x, 0, prog, hs)
                x += nameW
                continue
            }
            let label: String
            switch c.c {
            case .user: label = "User"
            case .cpu: label = "Cpu%"
            case .mem: label = "Mem"
            case .disk: label = "Disk/s"
            case .net: label = "Net/s"
            case .energy: label = hdr.energyEst ? "W est" : "Watts"
            default: label = ""
            }
            if c.c == .user {
                inr.text(s, x, 0, label, hs)
            } else {
                inr.textR(s, x + c.w, 0, label, isSortCol(c.c, pv.key) ? hiSt() : hs)
            }
            x += c.w
        }
    }
    // rows
    var y = 1
    var ri = pv.scroll
    while y < H && ri < pv.rows.count {
        let row = pv.rows[ri]
        var x = 0
        if !on[0] {
            procName(s, inr, 0, y, nameW, row, ri)
            x = nameW
        }
        for (i, c) in want.enumerated() where on[i] {
            switch c.c {
            case .pid:
                inr.textR(s, x + c.w - 1, y, "\(row.pid)", gtext())
                x += c.w
                procName(s, inr, x, y, nameW, row, ri)
                x += nameW
                continue
            case .user: inr.text(s, x, y, cut(row.user, c.w - 1), inactive())
            case .cpu:
                let t = row.cpu.map { $0 >= 100 ? zf($0, 0) : zf($0, 1) } ?? "-"
                inr.textR(s, x + c.w, y, t, pctStyle(row.cpu.map { Swift.min($0, 100) }))
            case .mem: inr.textR(s, x + c.w, y, row.mem.map { human($0, "") } ?? "-", .plain)
            case .disk:
                inr.textR(s, x + c.w, y, row.rd == nil && row.wr == nil ? "-" : rate((row.rd ?? 0) + (row.wr ?? 0)), .plain)
            case .net:
                inr.textR(s, x + c.w, y, row.rx == nil && row.tx == nil ? "-" : rate((row.rx ?? 0) + (row.tx ?? 0)), .plain)
            case .energy:
                inr.textR(s, x + c.w, y, row.watts.map { $0 >= 10 ? zf($0, 1) : zf($0, 2) } ?? "-", .plain)
            default: break
            }
            x += c.w
        }
        y += 1
        ri += 1
    }
    if pv.rows.isEmpty { inr.text(s, 0, 1, "no readable processes", inactive()) }
    // bottom border: position and what was not readable
    if !gBare && r.h >= 3 {
        let total = Swift.max(Swift.max(hdr.procs - hdr.unreadable, 0), pv.rows.count)
        let first = Swift.min(pv.scroll + 1, pv.rows.count)
        let last = Swift.min(pv.scroll + H - 1, pv.rows.count)
        let pos = total > H - 1 ? "↑↓ \(first)-\(last)/\(total)" : "\(total) processes"
        let w1 = tag(s, r, 2, r.h - 1, col, [(pos, gtext())], true)
        if hdr.unreadable > 0 {
            let t = "\(hdr.unreadable) other users' not readable"
            if 2 + w1 + ulen(t) + 6 <= r.w { tagR(s, r, Swift.max(r.w - 1, 0), r.h - 1, col, [(t, inactive())], true) }
        }
    }
}

/// Program name, then (privacy off, room left) its command line dimmed.
/// Privacy 1 hides command lines and users, 2 also program names.
private func procName(_ s: Screen, _ inr: Reg, _ x: Int, _ y: Int, _ w: Int, _ row: ProcRow, _ i: Int) {
    if w < 2 { return }
    let name = gPrivacy >= 2 ? "process \(i + 1)" : row.name.isEmpty ? "?" : row.name
    let nw = Swift.min(ulen(name), w - 1)
    inr.text(s, x, y, cut(name, nw), .plain)
    if gPrivacy > 0 || row.args.isEmpty { return }
    let room = Swift.max(w - (nw + 2), 0)
    if room < 6 { return }
    let tail = argsTail(row.name, row.args)
    if !tail.isEmpty { inr.text(s, x + nw + 1, y, cut(tail, room), inactive()) }
}

// ---------------------------------------------------------------- sensors

private func unitText(_ e: SensorEntry) -> String {
    guard let v = e.value else { return e.text.isEmpty ? "-" : e.text }
    switch e.unit {
    case "C": return zf(v, 0) + "°C"
    case "rpm": return zf(v, 0) + "rpm"
    case "V": return zf(v, 2) + "V"
    case "A": return zf(v, 2) + "A"
    case "W": return v.magnitude < 10 ? zf(v, 2) + "W" : zf(v, 1) + "W"
    case "%": return zf(v, 0) + "%"
    case "min":
        let m = UInt64(Swift.min(Swift.max(v, 0), 1e15))
        return "\(m / 60)h\(pad0(Int(m % 60), 2))m"
    case "mAh": return zf(v, 0) + "mAh"
    case "Wh": return zf(v, 1) + "Wh"
    default: return zf(v, 0)
    }
}

private func valueStyle(_ e: SensorEntry) -> Style {
    guard let v = e.value else { return inactive() }
    if e.unit == "C" { return tempStyle(v) }
    if let m = e.max, m > 0 { return pctStyle(100 * v / m) }
    return .plain
}

private struct GroupSpan {
    var name: String
    var first: Int
    var n: Int
    var shown = 0
    var max: Double? = nil
    var temps = false
}

/// The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
/// board, power, other, voltage, current) flowing down columns. When not
/// every reading fits, each group shows its hottest (largest) readings and
/// how many more it has.
func sensorsBox(_ st: TState, _ s: Screen, _ r: Rect) {
    let pv = st.pv
    pv.wantSensors = true
    let col = gTheme.cpuBox
    let inr = boxR(s, r, col, "sensors")
    if inr.r.w < 12 || inr.r.h < 1 { return }
    if !pv.haveSensors {
        let m = st.loadingMsg() ?? "loading…"
        inr.text(s, Swift.max(inr.r.w - ulen(m), 0) / 2, inr.r.h / 2, cut(m, inr.r.w), .plain)
        return
    }
    let ents = pv.ents
    if ents.isEmpty {
        inr.text(s, 0, 0, "no sensors readable on this host", inactive())
        return
    }
    let ranks = ents.map { sensorGroupRank($0.group) }
    let NG = SENSOR_GROUPS.count
    let idx = ents.indices.sorted { a, b in
        if ranks[a] != ranks[b] { return ranks[a] < ranks[b] }
        if ranks[a] == NG && ents[a].group != ents[b].group { return ents[a].group.utf8.lexicographicallyPrecedes(ents[b].group.utf8) }
        return a < b
    }
    var spans: [GroupSpan] = []
    for (i, e) in idx.enumerated() {
        let g = ents[e].group
        if spans.isEmpty || spans[spans.count - 1].name != g {
            if spans.count == 32 { break }
            spans.append(GroupSpan(name: g, first: i, n: 0))
        }
        spans[spans.count - 1].n += 1
        if let v = ents[e].value, ents[e].unit == "C" {
            spans[spans.count - 1].temps = true
            spans[spans.count - 1].max = spans[spans.count - 1].max.map { Swift.max($0, v) } ?? v
        }
    }
    let ns = spans.count
    let cwMin = 24
    let ncols = Swift.max(1, Swift.min(inr.r.w / cwMin, 6))
    let cw = inr.r.w / ncols
    let budget = ncols * inr.r.h
    // too little room for a header and a reading per group: one summary
    // line per group (its hottest or largest reading)
    if budget < 2 * ns {
        for (gi, sp) in spans.enumerated() {
            let cx = gi / inr.r.h
            if cx >= ncols { break }
            let g = inr.sub(cx * cw, 0, cw - 1, inr.r.h)
            let y = gi % inr.r.h
            var best: Int? = nil
            for e in idx[sp.first..<(sp.first + sp.n)] {
                guard let v = ents[e].value else { continue }
                if sp.temps && ents[e].unit != "C" { continue }
                if best == nil || v > ents[best!].value! { best = e }
            }
            g.text(s, 0, y, sp.name, titleSt())
            let cnt = " \(sp.n)"
            if ulen(sp.name) + ulen(cnt) + 10 <= g.r.w { g.text(s, ulen(sp.name), y, cnt, inactive()) }
            if let e = best { g.textR(s, g.r.w, y, unitText(ents[e]), valueStyle(ents[e])) }
        }
        return
    }
    // one header line per group, then entries round-robin across groups
    var left = Swift.max(budget - ns, 0)
    var progress = true
    while left > 0 && progress {
        progress = false
        for k in spans.indices {
            if left == 0 { break }
            if spans[k].shown < spans[k].n {
                spans[k].shown += 1
                left -= 1
                progress = true
            }
        }
    }
    // a group whose header alone would end a column moves to the next one
    var cx = 0, cy = 0
    for sp in spans {
        if cx >= ncols { break }
        if cy + 1 >= inr.r.h && sp.shown > 0 && cy > 0 {
            cx += 1
            cy = 0
            if cx >= ncols { break }
        }
        let g = inr.sub(cx * cw, 0, cw - 1, inr.r.h)
        // header: name, and "+N" / max temperature when entries are hidden
        g.text(s, 0, cy, sp.name, titleSt())
        if sp.shown < sp.n {
            let more = sp.temps && sp.max != nil ? "+\(sp.n - sp.shown) max \(zf(sp.max!, 0))°C" : "+\(sp.n - sp.shown)"
            if ulen(sp.name) + 1 + ulen(more) <= g.r.w { g.textR(s, g.r.w, cy, more, inactive()) }
        }
        cy += 1
        // the shown entries: all in order, or the largest values first
        var pick = Array(idx[sp.first..<(sp.first + sp.n)])
        if sp.shown < sp.n {
            // (value, position, entry): the position breaks ties, so the
            // order is total and needs no lookups while sorting
            var keyed = pick.enumerated().map { (ents[$1].value ?? -1e9, $0, $1) }
            keyed.sort { a, b in
                if a.0 != b.0 { return a.0 > b.0 }
                return a.1 < b.1
            }
            pick = keyed.map { $0.2 }
        }
        var shown = 0
        for (k, e) in pick.enumerated() {
            if shown == sp.shown { break }
            if cy >= inr.r.h {
                cx += 1
                cy = 0
                if cx >= ncols { break }
            }
            let gg = inr.sub(cx * cw, 0, cw - 1, inr.r.h)
            let ent = ents[e]
            let val = unitText(ent)
            let label = gPrivacy >= 2 ? fmtCut("\(sp.name) \(k + 1)", 32) : ent.label
            let room = Swift.max(gg.r.w - (ulen(val) + 1), 0)
            gg.text(s, 0, cy, cut(label, room), .plain)
            gg.textR(s, gg.r.w, cy, val, valueStyle(ent))
            cy += 1
            shown += 1
        }
    }
}
