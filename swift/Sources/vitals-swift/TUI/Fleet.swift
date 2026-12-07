// Fleet view: every host in the hosts table at once, one btop-style box
// each. The view keeps its own connections (one per host, opened while it
// is shown) with the same reconnect backoff as the main view, and a short
// in-memory history per host from live frames.

let MAX_HOSTS = 16
private let MAX_GPU_ROWS = 2
private let PREFILL_SAMPLES: Int64 = 300
private let PREFILL_NAMES = ["cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"]

enum HostState { case idle, connecting, live, down }

final class FHost {
    let name: String
    let addr: String
    let idx: Int
    var conn: Conn? = nil
    /// non-blocking connect in progress
    var pend: Int32 = -1
    var pendUntilNs: UInt64 = 0
    var state = HostState.idle
    var dir = Dir()
    var info = Info()
    var have = false
    var lastT: Int64 = 0
    var lastFrameNs: UInt64 = 0
    var reconnectAtNs: UInt64 = 0
    var backoffMs: UInt64 = 0
    var intervalS: UInt32 = 1
    var dup = false
    var prefilled = false
    var filled = false
    var hCpu = Hist()
    var hGpu = [Hist](repeating: Hist(), count: MAX_GPU_ROWS)
    var hRam = Hist()
    var hWatts = Hist()

    init(_ name: String, _ addr: String, _ idx: Int) {
        self.name = name
        self.addr = addr
        self.idx = idx
    }

    deinit { dropPend() }

    func dropPend() {
        if pend >= 0 { closeFd(pend) }
        pend = -1
    }

    var label: String { masked(1, "host ", idx + 1, info.get("host") ?? name) }

    func schedule() {
        backoffMs = backoffMs == 0 ? 1000 : Swift.min(backoffMs * 2, 10_000)
        reconnectAtNs = monoNs() + backoffMs * 1_000_000
        state = .down
    }

    func failed() {
        dropPend()
        schedule()
    }

    func lost() {
        conn = nil
        schedule()
    }

    func established(_ fd: Int32) {
        let cn = Conn(fd: fd)
        var b: [UInt8] = []
        frameSimple(&b, Req.info)
        frameSimple(&b, Req.subscribe)
        if (try? cn.send(b)) == nil { return lost() }
        conn = cn
        state = .live
        prefilled = false
        filled = false
        backoffMs = 0
        reconnectAtNs = 0
        lastFrameNs = monoNs()
    }

    func startConnect() {
        state = .connecting
        let path = addr.hasPrefix("unix:") ? String(addr.dropFirst(5)) : addr
        if path.hasPrefix("/") || path.hasPrefix(".") {
            if let fd = try? connectAddr(addr) { established(fd) } else { failed() }
            return
        }
        switch connectNonblocking(addr) {
        case .connected(let fd): established(fd)
        case .pending(let fd):
            pend = fd
            pendUntilNs = monoNs() + 3_000_000_000
        case .failed: failed()
        }
    }
}

private enum NBConnect {
    case connected(Int32)
    case pending(Int32)
    case failed
}

/// Start a non-blocking TCP connect to the first address of "host[:port]".
private func connectNonblocking(_ addr: String) -> NBConnect {
    let (host, port) = splitHostPort(addr, PORT_DEFAULT)
    var hints = addrinfo()
    hints.ai_socktype = SOCK_STREAM_
    hints.ai_family = AF_UNSPEC
    var res: UnsafeMutablePointer<addrinfo>? = nil
    if getaddrinfo(host, String(port), &hints, &res) != 0 || res == nil { return .failed }
    defer { freeaddrinfo(res) }
    let ai = res!.pointee
    let fd = socket(ai.ai_family, SOCK_STREAM_, 0)
    if fd < 0 { return .failed }
    setCloexec(fd)
    setNonblocking(fd, true)
    if connect(fd, ai.ai_addr, ai.ai_addrlen) == 0 {
        setNonblocking(fd, false)
        setNoDelay(fd)
        return .connected(fd)
    }
    if errno == EINPROGRESS { return .pending(fd) }
    closeFd(fd)
    return .failed
}

final class Fleet {
    var hosts: [FHost] = []
    /// pollfd index (from the first fleet fd) -> host index, as filled by fds()
    var fdHost: [Int] = []
    var isOpen = false

    init(_ list: [Host]) {
        for (i, h) in list.prefix(MAX_HOSTS).enumerated() { hosts.append(FHost(h.name, h.addr, i)) }
    }

    func open() {
        isOpen = true
        for h in hosts {
            h.backoffMs = 0
            h.reconnectAtNs = 0
            if h.conn == nil && h.pend < 0 && !h.dup { h.startConnect() }
        }
    }

    func close() {
        isOpen = false
        for h in hosts {
            h.conn = nil
            h.dropPend()
            h.reconnectAtNs = 0
            h.state = .idle
        }
    }

    func fds(_ out: inout [pollfd]) {
        fdHost = []
        if !isOpen { return }
        for (i, h) in hosts.enumerated() {
            if let cn = h.conn {
                out.append(pollfd(fd: cn.fd, events: Int16(POLLIN), revents: 0))
            } else if h.pend >= 0 {
                out.append(pollfd(fd: h.pend, events: Int16(POLLOUT), revents: 0))
            } else {
                continue
            }
            fdHost.append(i)
        }
    }

    /// Handle poll results for the fds() set; true when something changed.
    func handle(_ pfds: ArraySlice<pollfd>) -> Bool {
        var changed = false
        for (k, p) in pfds.enumerated() where k < fdHost.count {
            if p.revents == 0 { continue }
            let h = hosts[fdHost[k]]
            changed = true
            if h.pend >= 0 && h.pend == p.fd {
                var err: Int32 = 0
                var elen = socklen_t(MemoryLayout<Int32>.size)
                getsockopt(h.pend, SOL_SOCKET, SO_ERROR, &err, &elen)
                if err != 0 || Int32(p.revents) & Int32(POLLERR | POLLHUP | POLLNVAL) != 0 {
                    h.failed()
                    continue
                }
                let fd = h.pend
                h.pend = -1
                setNonblocking(fd, false)
                setNoDelay(fd)
                h.established(fd)
                continue
            }
            if let cn = h.conn {
                do {
                    if try cn.fill(0) {
                        h.lastFrameNs = monoNs()
                        drain(h)
                        markDups()
                    } else {
                        h.lost()
                    }
                } catch ConnError.timeout {
                } catch {
                    h.lost()
                }
            }
        }
        return changed
    }

    /// Timers: slow connects, silent connections, due reconnects.
    func tick() -> Bool {
        if !isOpen { return false }
        let nowNs = monoNs()
        var changed = false
        for h in hosts where !h.dup {
            if h.pend >= 0 && nowNs >= h.pendUntilNs {
                h.failed()
                changed = true
            }
            if h.conn != nil {
                let quiet = Swift.max(3 * UInt64(h.intervalS) * 1_000_000_000, 10_000_000_000)
                if nowNs > h.lastFrameNs && nowNs - h.lastFrameNs > quiet {
                    h.lost()
                    changed = true
                }
            }
            if h.conn == nil && h.pend < 0 && h.reconnectAtNs != 0 && nowNs >= h.reconnectAtNs {
                h.reconnectAtNs = 0
                h.startConnect()
                changed = true
            }
        }
        return changed
    }

    /// Milliseconds until the next timer (capped at 1000).
    func timeoutMs() -> Int32 {
        if !isOpen { return 1000 }
        let nowNs = monoNs()
        var t: UInt64 = 1_000_000_000
        for h in hosts {
            if h.reconnectAtNs != 0 { t = Swift.min(t, h.reconnectAtNs > nowNs ? h.reconnectAtNs - nowNs : 0) }
            if h.pend >= 0 { t = Swift.min(t, h.pendUntilNs > nowNs ? h.pendUntilNs - nowNs : 0) }
        }
        return Int32(t / 1_000_000 + 1)
    }

    /// Headless: wait until every visible host has a live frame (or failed).
    func gather(_ ms: UInt64) {
        let until = monoNs() + ms * 1_000_000
        var pfds: [pollfd] = []
        while monoNs() < until {
            if hosts.allSatisfy({ $0.dup || ($0.have && $0.filled) || $0.state == .down }) { break }
            pfds = []
            fds(&pfds)
            if pfds.isEmpty { break }
            _ = poll(&pfds, nfds_t(pfds.count), 100)
            _ = handle(pfds[...])
            let nowNs = monoNs()
            for h in hosts where h.pend >= 0 && nowNs >= h.pendUntilNs { h.failed() }
        }
    }

    /// Hide a host that reports the same name as an earlier, visible one.
    func markDups() {
        for i in hosts.indices where !hosts[i].dup {
            guard let name = hosts[i].info.get("host") else { continue }
            if hosts[0..<i].contains(where: { !$0.dup && $0.info.get("host") == name }) {
                let h = hosts[i]
                h.dup = true
                h.conn = nil
                h.state = .idle
            }
        }
    }
}

// ---------------------------------------------------------------- frames

private func drain(_ h: FHost) {
    while let cn = h.conn, let fr = try? cn.pollFrame() {
        let (ty, p) = fr
        switch ty {
        case Resp.directory:
            try? h.dir.onDirectory(p)
            if !h.prefilled { prefill(h) }
        case Resp.live:
            if let t = try? h.dir.onLive(p) {
                h.lastT = t
                h.have = true
                pushHistF(h)
            }
        case Resp.result:
            onResultF(h, p)
        case Resp.info:
            h.info.set(p)
            if let iv = h.info.num("interval") { h.intervalS = UInt32(clampInt(iv, 1, 3600)) }
        default:
            break
        }
    }
}

private func prefill(_ h: FHost) {
    h.prefilled = true
    var names = PREFILL_NAMES
    for g in gpusOf(h.info) {
        names.append("\(g.prefix).u")
        names.append("\(g.prefix).pw")
    }
    let step = h.intervalS
    let end = now()
    var b: [UInt8] = []
    encodeQuery(&b, end - PREFILL_SAMPLES * Int64(step), end, step, names)
    try? h.conn?.send(b)
}

private func onResultF(_ h: FHost, _ payload: [UInt8]) {
    guard let r = try? decodeResult(payload) else { return }
    let gpuU = gpusOf(h.info).map { "\($0.prefix).u" }
    h.hCpu.clear()
    h.hRam.clear()
    h.hWatts.clear()
    for i in h.hGpu.indices { h.hGpu[i].clear() }
    let idx = seriesIndex(r)
    for i in 0..<Int(r.nb) {
        let lk: Look = { n in idx[n].flatMap { r.series[$0].avg(i) } }
        h.hCpu.push(lk("cpu"))
        for gi in h.hGpu.indices { h.hGpu[gi].push(gi < gpuU.count ? lk(gpuU[gi]) : nil) }
        h.hRam.push(ramPct(lk))
        h.hWatts.push(powerOf(h.info, lk).total)
    }
    if h.have { pushHistF(h) }
    h.filled = true
}

private func pushHistF(_ h: FHost) {
    let d = h.dir
    let lk: Look = { d.get($0) }
    h.hCpu.push(d.get("cpu"))
    let gpuU = gpusOf(h.info).map { d.get("\($0.prefix).u") }
    for i in h.hGpu.indices { h.hGpu[i].push(i < gpuU.count ? gpuU[i] : nil) }
    h.hRam.push(ramPct(lk))
    h.hWatts.push(powerOf(h.info, lk).total)
}

private func ramPct(_ look: Look) -> Double? {
    guard let u = look("mem.used"), let t = look("mem.total"), t > 0 else { return nil }
    return 100 * u / t
}

// ---------------------------------------------------------------- drawing

private func boxInk(_ i: Int) -> Ink {
    switch i % 4 {
    case 0: return gTheme.cpuBox
    case 1: return gTheme.memBox
    case 2: return gTheme.netBox
    default: return gTheme.procBox
    }
}

private let SUPERSCRIPT = ["¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"]

extension Fleet {
    /// The whole fleet view: boxes in a grid, then the footer (or `status`).
    func draw(_ s: Screen, _ status: String) {
        gBare = false
        let vis = hosts.filter { !$0.dup }
        let nv = vis.count
        let footer = s.h >= 12
        let availH = footer ? Swift.max(0, s.h - 1) : s.h
        var shown = nv
        let cols: Int
        if nv == 0 {
            cols = 1
        } else if s.h < 24 {
            cols = Swift.min(Swift.max(s.w / 32, 1), nv)
        } else if nv >= 2 && (s.w >= 160 || (s.w >= 100 && availH / nv < 6)) {
            cols = 2
        } else {
            cols = 1
        }
        var rows = (shown + cols - 1) / Swift.max(cols, 1)
        while rows > 0 && availH / rows < 3 {
            shown -= Swift.min(shown, cols)
            rows = (shown + cols - 1) / cols
        }
        var y = 0
        for ri in 0..<rows {
            let bh = availH / rows + (ri < availH % rows ? 1 : 0)
            let first = ri * cols
            let inRow = Swift.min(cols, shown - first)
            var x = 0
            for ci in 0..<inRow {
                let bw = s.w / inRow + (ci < s.w % inRow ? 1 : 0)
                hostBox(s, Rect(x: x, y: y, w: bw, h: bh), vis[first + ci], first + ci)
                x += bw
            }
            y += bh
        }
        if footer {
            let fy = s.h - 1
            if !status.isEmpty {
                s.text(0, fy, status, warnSt(), s.w)
            } else {
                let more = shown < nv ? " · +\(nv - shown) not shown" : ""
                let txt = "q quits · f host view · 1-\(Swift.min(Swift.max(hosts.count, 1), 9)) open a host · \(nv) hosts\(more)"
                s.text(0, fy, txt, .dim_, s.w)
            }
        }
        paintTheme(s)
    }
}

private func stateLabel(_ h: FHost) -> (String, Bool) {
    let nowNs = monoNs()
    switch h.state {
    case .live:
        if !h.have { return ("loading…", false) }
        let age = nowNs > h.lastFrameNs ? (nowNs - h.lastFrameNs) / 1_000_000_000 : 0
        return age > 2 * UInt64(h.intervalS) ? ("\(age)s ago", true) : ("live", false)
    case .connecting: return ("connecting…", false)
    case .idle: return (h.have ? "paused" : "", false)
    case .down:
        let rem = h.reconnectAtNs > nowNs ? h.reconnectAtNs - nowNs : 0
        let secs = Swift.max((rem + 999_999_999) / 1_000_000_000, 1)
        return (h.have ? "lost · retrying in \(secs)s" : "unreachable, retrying in \(secs)s", true)
    }
}

private func hostBox(_ s: Screen, _ r: Rect, _ h: FHost, _ i: Int) {
    if r.w < 4 || r.h < 2 { return }
    let col = boxInk(i)
    frame(s, r, col)
    let num = h.idx < SUPERSCRIPT.count ? SUPERSCRIPT[h.idx] : ""
    let name = cut(h.label, Swift.max(0, r.w - 6))
    var x = 2
    x += tag(s, r, x, 0, col, [(num, hiSt()), (name, titleSt())], false)
    let (sl, warn) = stateLabel(h)
    let d = h.dir
    let pw = h.have ? powerOf(h.info, { d.get($0) }).total : nil
    var end = r.w - 1
    if let w = pw {
        let txt = "↯" + wattsStr(w)
        if end > x + ulen(txt) + 4 { end = Swift.max(0, end - tagR(s, r, end, 0, col, [(txt, warnSt())], false)) }
    }
    if h.have, let bp = d.get("batt") {
        let charging = (d.get("ac") ?? 0) > 0
        let sym = bp >= 99.5 && charging ? "■" : charging ? "▲" : "▼"
        let bt = "BAT\(sym) \(zf(bp, 0))%"
        let bst = bp < 20 && !charging ? warnSt() : titleSt()
        let mw = 8
        if end > x + ulen(bt) + mw + 3 + 12 {
            let w = ulen(bt) + 1 + mw + 2
            let bx = end - w
            tag(s, r, bx, 0, col, [(bt, bst)], false)
            let mx = bx + 1 + ulen(bt)
            s.put(r.x + mx, r.y, " ", .plain)
            drawMeter(s, r.x + mx + 1, r.y, mw, bp, MeterOpts(grad: gTheme.cpu, empty: gTheme.meterBg, reverse: true))
            s.put(r.x + mx + 1 + mw, r.y, "┌", .ink(col))
            end = bx
        } else if end > x + ulen(bt) + 4 + 12 {
            end = Swift.max(0, end - tagR(s, r, end, 0, col, [(bt, bst)], false))
        }
    }
    if !sl.isEmpty && end > x + ulen(sl) + 3 { tagR(s, r, end, 0, col, [(sl, warn ? warnSt() : gtext())], false) }
    if let model = h.info.get("cpu"), r.h > 2, gPrivacy < 2 {
        let mc = cut(model, r.w - 8)
        if ulen(mc) > 4 { tag(s, r, 2, r.h - 1, col, [(mc, gtext())], true) }
    }
    let inr = Reg(r: r).sub(1, 1, r.w - 2, r.h - 2)
    if inr.r.w == 0 || inr.r.h == 0 { return }
    if !h.have {
        let msg = sl.isEmpty ? "waiting…" : sl
        let m = cut(msg, inr.r.w)
        inr.text(s, Swift.max(0, inr.r.w - ulen(m)) / 2, inr.r.h / 2, m, warn ? warnSt() : gtext())
        return
    }
    body(s, inr, h)
}

private func body(_ s: Screen, _ inr: Reg, _ h: FHost) {
    let d = h.dir
    let gpus = gpusOf(h.info)
    let ngAll = gpus.count
    let hasRam = d.has("mem.total")
    var left = Swift.max(0, inr.r.h - 1)
    let ramOn = hasRam && left > 0
    if ramOn { left -= 1 }
    let infoOn = left > 0
    if infoOn { left -= 1 }
    let wantGpu = Swift.min(Swift.min(ngAll, MAX_GPU_ROWS), left)
    left -= wantGpu
    var y = 0
    if left >= 2 {
        let gh = left
        let w = inr.r.w
        let mirror = wantGpu > 0 && gh >= 4
        let upH = mirror ? gh - gh / 2 : gh
        let o = GOpts(grad: gTheme.cpu)
        inr.graphAt(s, 0, 0, w, upH, h.hCpu, o)
        if mirror {
            var o2 = o
            o2.dir = .down
            inr.graphAt(s, 0, upH, w, gh - upH, h.hGpu[0], o2)
        }
        inr.text(s, 0, 0, "cpu", gtext())
        if mirror { inr.text(s, 0, gh - 1, "gpu", gtext()) }
        y = gh
    }
    do {
        let right = d.get("t.cpu").map { zf($0, 0) + "°C" } ?? ""
        meterRow(s, inr.sub(0, y, inr.r.w, 1), "CPU", d.get("cpu"), h.hCpu, right, gTheme.cpu)
        y += 1
    }
    for (gi, g) in gpus.prefix(wantGpu).enumerated() {
        let pre = g.prefix
        let amd = g.kind == .amd
        let used = d.get("\(pre).\(amd ? "vram" : "mem")")
        let total = d.get("\(pre).\(amd ? "vramt" : "memt")")
        var right = ""
        if let u = used, let tt = total, tt > 0 { right = "\(human(u * 1048576, ""))/\(human(tt * 1048576, ""))" }
        let label = ngAll > 1 ? "GPU\(gi)" : "GPU"
        meterRow(s, inr.sub(0, y, inr.r.w, 1), label, d.get("\(pre).u"), h.hGpu[gi], right, gTheme.cpu)
        y += 1
    }
    if ramOn {
        ramRow(s, inr.sub(0, y, inr.r.w, 1), d)
        y += 1
    }
    if infoOn { infoRow(s, inr.sub(0, y, inr.r.w, 1), h) }
}

private func meterRow(_ s: Screen, _ g: Reg, _ label: String, _ pct: Double?, _ hist: Hist, _ rightIn: String, _ grad: Grad) {
    let w = g.r.w
    let lw = Swift.max(ulen(label), 3) + 1
    let pt = pct.map { zf($0, 0) + "%" } ?? "n/a"
    if w < lw + 5 {
        g.text(s, 0, 0, label, .bold_)
        g.textR(s, w, 0, pt, pctStyle(pct))
        return
    }
    let right = w < lw + 5 + 4 + ulen(rightIn) + 1 ? "" : rightIn
    let rw = right.isEmpty ? 0 : ulen(right) + 1
    let room = w - lw - 5 - rw
    let spark = room >= 24 ? room / 3 : 0
    let mw = Swift.max(0, room - (spark > 0 ? spark + 1 : 0))
    g.text(s, 0, 0, label, .bold_)
    if mw > 0 { g.meterG(s, lw, 0, mw, pct, grad) }
    g.textR(s, lw + mw + 5, 0, pt, pctStyle(pct))
    if spark > 0 {
        g.graphAt(s, lw + mw + 6, 0, spark, 1, hist, GOpts(top: 100, color: .value, grad: grad, baseline: gTheme.inactiveFg))
    }
    if !right.isEmpty { g.textR(s, w, 0, right, .plain) }
}

private func ramRow(_ s: Screen, _ g: Reg, _ d: Dir) {
    guard let total = d.get("mem.total") else { return }
    let compName: String? = d.has("mem.comp") ? "mem.comp" : d.has("zram.mem") ? "zram.mem" : nil
    var v: [Double] = [d.get("mem.app") ?? 0, d.get("mem.wired") ?? 0, compName.flatMap { d.get($0) } ?? 0, 0]
    if v[0] == 0 && v[1] == 0 { v[0] = d.get("mem.used") ?? 0 }
    let free = d.get("mem.free") ?? 0
    let rest = Swift.max(total - v[0] - v[1] - v[2] - free, 0)
    v[3] = Swift.min(d.get("mem.cache") ?? rest, rest)
    let used = v[0] + v[1] + v[2]
    let pct = 100 * used / Swift.max(total, 1)
    let w = g.r.w
    var right = "\(human(used * 1048576, ""))/\(human(total * 1048576, ""))"
    if w < 4 + 5 + 4 + ulen(right) + 1 { right = "" }
    let rw = right.isEmpty ? 0 : ulen(right) + 1
    g.text(s, 0, 0, "RAM", .bold_)
    let bw = Swift.max(0, w - (4 + 5 + rw))
    let inks = memInks()
    if bw > 0 {
        var acc = 0.0, drawn = 0
        for k in 0..<4 {
            acc += v[k]
            let f = acc / total
            let upto = f.isNaN ? 0 : satInt((Swift.min(Swift.max(f, 0), 1) * Double(bw)).rounded())
            while drawn < upto {
                g.put(s, 4 + drawn, 0, "■", .ink(inks[k]))
                drawn += 1
            }
        }
        while drawn < bw {
            g.put(s, 4 + drawn, 0, "■", .ink(gTheme.meterBg))
            drawn += 1
        }
    }
    if w >= 4 + bw + 5 { g.textR(s, 4 + bw + 5, 0, zf(pct, 0) + "%", pctStyle(pct)) }
    if !right.isEmpty { g.textR(s, w, 0, right, .plain) }
}

/// "▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8".
private func infoRow(_ s: Screen, _ g: Reg, _ h: FHost) {
    let d = h.dir
    var parts: [String] = []
    var rx = 0.0, tx = 0.0, anyNet = false
    var disk: Double? = nil
    var tmax: Double? = nil
    for name in d.names {
        let b = Array(name.utf8)
        if name.hasPrefix("n.") {
            let isRx = name.hasSuffix(".rx")
            if !isRx && !name.hasSuffix(".tx") { continue }
            if b.count < 5 { continue }
            let kind = h.info.get2("if.", String(decoding: b[2..<(b.count - 3)], as: UTF8.self)) ?? ""
            if kind != "ether" && kind != "wifi" { continue }
            guard let v = d.get(name) else { continue }
            anyNet = true
            if isRx { rx += v * 1024 } else { tx += v * 1024 }
        } else if name.hasPrefix("d.") && name.hasSuffix(".u") {
            if let u = d.get(name) { disk = Swift.max(disk ?? 0, u) }
        } else if name.hasPrefix("t.") || (b.count > 3 && b[1] >= 48 && b[1] <= 57 && name.hasSuffix(".t")) {
            if let c = d.get(name), c > 0 && c < 150 { tmax = Swift.max(tmax ?? 0, c) }
        }
    }
    if anyNet { parts.append("▼\(human(rx, "/s")) ▲\(human(tx, "/s"))") }
    if let u = disk { parts.append("disk \(zf(u, 0))%") }
    if let c = tmax { parts.append("max \(zf(c, 0))°C") }
    if let l = d.get("load1") { parts.append("load \(zf(l, 1))") }
    var x = 0
    for (i, p) in parts.enumerated() {
        let sep = i > 0 ? 3 : 0
        if x + sep + ulen(p) > g.r.w { continue }
        if i > 0 && x > 0 { x += g.text(s, x, 0, " · ", gtext()) }
        x += g.text(s, x, 0, p, .plain)
    }
}
