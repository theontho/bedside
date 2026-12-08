// The classic view: panels in one column on a narrow terminal, two on a wide
// one, with block graphs that grow with the space. Also the top-level draw.

/// A panel being laid out: a column of the screen starting at row `y`.
/// In a dry run nothing is drawn; only `lines` is counted.
final class P {
    let scr: Screen
    let x: Int
    let w: Int
    let y: Int
    let dry: Bool
    var lines = 0

    init(_ scr: Screen, x: Int, w: Int, y: Int, dry: Bool) {
        self.scr = scr
        self.x = x
        self.w = w
        self.y = y
        self.dry = dry
    }

    var row: Int { y + lines }
    func nl() { lines += 1 }

    @discardableResult
    func txt(_ col: Int, _ s: String, _ st: Style) -> Int {
        if dry || col >= w { return ulen(s) }
        return scr.text(x + col, row, s, st, w - col)
    }

    func rep(_ col: Int, _ ch: Unicode.Scalar, _ n: Int, _ st: Style) {
        if dry { return }
        let r = row
        var i = 0
        while i < Swift.min(n, Swift.max(0, w - col)) {
            scr.put(x + col + i, r, ch, st)
            i += 1
        }
    }

    func put(_ col: Int, _ ch: Unicode.Scalar, _ st: Style) {
        if !dry && col < w { scr.put(x + col, row, ch, st) }
    }

    func section(_ title: String) {
        var x = txt(0, "─ ", .dim_)
        x += txt(x, title, .bold_)
        x += txt(x, " ", .plain)
        if x < w { rep(x, "─", w - x, .dim_) }
        nl()
    }

    func bar(_ col: Int, _ pct: Double?, _ bw: Int) {
        guard let v = pct else {
            rep(col, "·", bw, .dim_)
            return
        }
        let n = v.isNaN ? 0 : satInt((Swift.min(Swift.max(v, 0), 100) / 100 * Double(bw)).rounded())
        rep(col, "█", n, pctColor(pct))
        rep(col + n, "░", bw - n, .dim_)
    }

    /// `LABEL ████░░░ 42% right` (the bar takes the width left over).
    func barLine(_ label: String, _ pct: Double?, _ right: String, _ rw: Int, _ value: String?, _ lw: Int) {
        let vb = pct.map { zfw($0, 3, 0) + "%" } ?? " n/a"
        let value = value ?? vb
        let vw = Swift.max(ulen(value), 4)
        let need = lw + 1 + 1 + vw + 1 + rw
        let bw = w > need + 4 ? w - need : 4
        txt(0, label, .bold_)
        var x = lw + 1
        bar(x, pct, bw)
        x += bw + 1
        x += vw - ulen(value)
        x += txt(x, value, pctColor(pct))
        x += 1
        x += Swift.max(0, rw - ulen(right))
        txt(x, right, .plain)
        nl()
    }

    /// Block graph of the last `w` values, `h` rows tall.
    func graph(_ src: Src, _ h: Int, _ top: Double, _ tint: Style?) {
        var r = h - 1
        while r >= 0 {
            if !dry {
                for i in 0..<w {
                    let v = src.at(w, i)
                    var lv = 0
                    if let x = v {
                        let frac = top > 0 ? Swift.max(Double(x), 0) / top : 0
                        lv = satInt((Swift.min(frac, 1) * Double(h * 8)).rounded())
                        if x > 0 && lv == 0 { lv = 1 }
                    }
                    let cell = lv > r * 8 ? Swift.min(lv - r * 8, 8) : 0
                    if cell > 0 {
                        let st = tint ?? (top == 100 ? pctColor(v.map { Double($0) }) : .dim_)
                        put(i, BLOCKS[cell], st)
                    } else if r == 0 {
                        put(i, "▁", .dim_)
                    }
                }
            }
            nl()
            r -= 1
        }
    }

    /// RAM split as Activity Monitor shows it, as one stacked bar plus a legend.
    func ramStacked(_ d: Dir, _ mt: Double, _ right: String, _ rw: Int, _ linux: Bool) {
        let app = d.get("mem.app") ?? 0
        let wired = d.get("mem.wired") ?? 0
        let compV = d.get("mem.comp") ?? d.get("zram.mem")
        let comp = compV ?? 0
        let free = d.get("mem.free") ?? 0
        let rest = Swift.max(mt - app - wired - comp - free, 0)
        let cache = Swift.min(d.get("mem.cache") ?? rest, rest)
        let all: [(String, Double, Style)] = [
            (linux ? "used" : "app", app, .fg(.yellow)),
            (linux ? "kernel" : "wired", wired, .fg(.red)),
            (linux ? "zram" : "comp", comp, .fg(.magenta)),
            ("cache", cache, .fg(.cyan)),
        ]
        var segs: [(String, Double, Style)] = []
        for (i, s) in all.enumerated() where i != 2 || compV != nil { segs.append(s) }
        let used = app + wired + comp
        let pct = 100 * used / mt
        let value = zfw(pct, 3, 0) + "%"
        let vw = Swift.max(ulen(value), 4)
        let need = 4 + 1 + 1 + vw + 1 + rw
        let bw = w > need + 4 ? w - need : 4
        txt(0, "RAM", .bold_)
        var x = 5
        var acc = 0.0, drawn = 0
        for (_, v, st) in segs {
            acc += v
            let f = acc / mt
            let upto = f.isNaN ? 0 : satInt((Swift.min(Swift.max(f, 0), 1) * Double(bw)).rounded())
            if upto > drawn {
                rep(x + drawn, "█", upto - drawn, st)
                drawn = upto
            }
        }
        if bw > drawn { rep(x + drawn, "░", bw - drawn, .dim_) }
        x += bw + 1
        x += vw - ulen(value)
        x += txt(x, value, pctColor(pct))
        x += 1
        x += Swift.max(0, rw - ulen(right))
        txt(x, right, .plain)
        nl()
        var lx = 4
        var allFit = true
        for (name, v, st) in segs {
            let t = "\(name) \(human(v * 1048576, ""))"
            if lx > 5 { lx += 1 }
            if lx + 1 + ulen(t) > w {
                allFit = false
                break
            }
            lx += txt(lx, "■", st)
            lx += txt(lx, t, .dim_)
            lx += 1
        }
        if allFit {
            let t = "free \(human(free * 1048576, ""))"
            if lx > 5 { lx += 1 }
            if lx + ulen(t) <= w { txt(lx, t, .dim_) }
        }
        nl()
    }

    /// Narrow layouts: per-core percentages as compact numbers that wrap.
    func coreNumbers(_ cores: [Double], _ brk: Int?) {
        var x = 0
        for (i, v) in cores.enumerated() {
            let t = "\(clampInt(v.isNaN ? 0 : Swift.min(Swift.max(v, 0), 100).rounded(), 0, 100))"
            let sep = brk == i && i > 0
            let need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + t.utf8.count
            if x > 0 && x + need > w {
                nl()
                x = 0
            }
            if x > 0 { x += 1 }
            if sep {
                put(x, "│", .dim_)
                x += 2
            }
            x += txt(x, t, pctColor(v))
        }
        nl()
    }

    /// Per-core bars `h` rows tall with a percentage row under them.
    func coreStrip(_ cores: [Double], _ h: Int, _ eCores: Int?) {
        let n = cores.count
        if n == 0 { return }
        let gap = 2 * n - 1 <= w ? 1 : 0
        let room = Swift.max(0, w - (eCores != nil ? 1 : 0))
        let cw = Swift.min(Swift.max(Swift.max((room + gap) / n - gap, 0), 1), 5)
        let perLine = Swift.max((w + gap) / (cw + gap), 1)
        let brk: Int? = (gap == 1 && n * (cw + gap) < w) ? eCores : nil
        var start = 0
        while start < n {
            let chunk = Array(cores[start..<Swift.min(start + perLine, n)])
            func cols(_ f: (Int, Double) -> Void) {
                var x = 0
                for (i, v) in chunk.enumerated() {
                    if brk == start + i { x += 1 }
                    f(x, v)
                    x += cw
                    if gap == 1 && i + 1 < chunk.count { x += 1 }
                }
            }
            var divider: Int? = nil
            if let b = brk, b >= start && b < start + chunk.count {
                var x = 0
                for i in 0..<(b - start) { x += cw + (gap == 1 && i + 1 < chunk.count ? 1 : 0) }
                divider = x
            }
            var r = h - 1
            while r >= 0 {
                if let dx = divider { put(dx, "│", .dim_) }
                cols { x, v in
                    let c = v.isNaN ? 0 : Swift.min(Swift.max(v, 0), 100)
                    var lv = satInt((c / 100 * Double(h * 8)).rounded())
                    if v >= 1 && lv == 0 { lv = 1 }
                    let cell = lv > r * 8 ? Swift.min(lv - r * 8, 8) : 0
                    if cell > 0 {
                        rep(x, BLOCKS[cell], cw, pctColor(v))
                    } else if r == 0 {
                        rep(x, "▁", cw, .dim_)
                    }
                }
                nl()
                r -= 1
            }
            if cw >= 2 {
                if let dx = divider { put(dx, "│", .dim_) }
                cols { x, v in
                    let pct = clampInt((v.isNaN ? 0 : Swift.min(Swift.max(v, 0), 100)).rounded(), 0, 100)
                    let t = cw >= 4 ? "\(pct)%" : "\(Swift.min(pct, cw >= 3 ? 100 : 99))"
                    txt(x + Swift.max(0, cw - t.utf8.count), t, pctColor(v))
                }
                nl()
            }
            start += perLine
        }
    }
}

extension TState {
    func draw(_ s: Screen) {
        s.clear()
        hits.clear()
        scrW = s.w
        scrH = s.h
        // only the btop host view has a page taller than the window
        vmax = 0
        vpage = 0
        procsOnScreen = false
        // the boxes drawn below ask again: none shown (classic, jobs, fleet,
        // `o`, too small) means no process or sensor requests
        pv.wantProcs = false
        pv.wantSensors = false
        let tiny = style == .btop && !showJobs ? (s.w < 16 || s.h < 2) : (s.w < 20 || s.h < 5)
        if tiny {
            s.text(0, 0, "vitals: too small", .dim_, s.w)
            return
        }
        if showFleet, let f = fleet {
            f.draw(s, status, &hits)
            return
        }
        if showJobs {
            let cur = info.get("currency") ?? "$"
            if connecting, let lm = loadingMsg() {
                s.text(0, 0, hostName(), .bold_, s.w)
                s.text(0, 2, lm, .dim_, s.w)
                return
            }
            // jobs=1: tracked; jobs=0: off in its config
            let jv = info.get("jobs")
            jobs.off = jv == "0"
            let tracked: Bool? = info.get("host").map { _ in jv == "1" }
            jobs.macos = info.get("os") == "macos"
            jobs.draw(s, hostName(), conn != nil, tracked, info.num("price_per_kwh"), cur)
            // its footer, when drawn, starts with "j back"
            if s.w >= 6 {
                let row = s.back[((s.h - 1) * s.w)..<((s.h - 1) * s.w + 6)].map { $0.ch }
                if row == Array("j back".unicodeScalars) { hits.add(0, s.h - 1, 6, 1, .key(UInt8(ascii: "j"))) }
            }
            return
        }
        if style == .btop && btopFits(s.w, s.h) {
            btopDraw(self, s)
            return
        }
        if let lm = loadingMsg() {
            s.text(0, 0, hostName(), .bold_, s.w)
            s.text(Swift.max(0, s.w - ulen(lm)) / 2, s.h / 2, lm, .dim_, s.w)
            footer(s, s.h - 1, s.w)
            return
        }
        let cols = s.w, rows = s.h
        let two = cols >= 84
        let colw = graphWidth(cols)
        narrow = !two
        var heights = [Int](repeating: 0, count: 16)
        let measure: (Int, inout [Int]) -> Int = { gh, out in
            var np = 0
            while np < out.count {
                guard let h = self.panel(np, P(s, x: 0, w: colw, y: 0, dry: true), gh) else { break }
                out[np] = h
                np += 1
            }
            return np
        }
        let key = LayoutKey(w: cols, h: rows, host: hostI, np: measure(0, &heights), ng: gpus().count, style: 0)
        let np = layout.plan(key, rows, two ? 2 : 1, measure, &heights)
        let gh = layout.gh
        let side = layout.side
        let d = derive(look)
        header(s, d, two ? cols : colw)
        if !two {
            var y = 1
            for pi in 0..<np {
                _ = panel(pi, P(s, x: 0, w: colw, y: y, dry: false), gh)
                y += heights[pi]
            }
            footer(s, y, colw)
        } else {
            var yl = 1, yr = 1
            for pi in 0..<np {
                if side[pi] == 0 {
                    _ = panel(pi, P(s, x: 0, w: colw, y: yl, dry: false), gh)
                    yl += heights[pi]
                } else {
                    _ = panel(pi, P(s, x: colw + 3, w: colw, y: yr, dry: false), gh)
                    yr += heights[pi]
                }
            }
            let bottom = Swift.max(yl, yr)
            var y = 1
            while y < Swift.min(bottom, rows) {
                s.put(colw + 1, y, "│", .dim_)
                y += 1
            }
            footer(s, bottom, cols)
        }
    }

    func clock() -> String {
        let tm = localTm(lastT > 0 ? lastT : now())
        return "\(pad0(tm.hour, 2)):\(pad0(tm.min, 2)):\(pad0(tm.sec, 2))"
    }

    func header(_ s: Screen, _ d: Derived, _ w: Int) {
        let host = hostName()
        let clk = clock()
        let pw = d.watts.map { "↯" + wattsStr($0) } ?? ""
        let used = ulen(host) + clk.utf8.count + ulen(pw)
        let gap = w > used ? w - used : 1
        var x = s.text(0, 0, host, .bold_, w)
        let cl = cachedLabel()
        if !cl.isEmpty && x + ulen(cl) + 2 < gap / 2 + x { x += s.text(x, 0, cl, .dim_, w - x) }
        x += gap / 2
        x += s.text(x, 0, pw, .fg(.yellow), Swift.max(0, w - x))
        x += gap - gap / 2
        s.text(x, 0, clk, .dim_, Swift.max(0, w - x))
    }

    func footer(_ s: Screen, _ y: Int, _ w: Int) {
        if y >= s.h || y < 0 { return }
        // a page taller than the window: rows above and below, kept in view
        let up = vscroll > 0 ? "▲ \(vscroll) rows" : ""
        let down = vscroll < vmax ? "▼ \(vmax - vscroll) rows" : ""
        if !status.isEmpty {
            let segs = [Hint(t: status, st: .fg(.yellow)), Hint(t: up, act: .nav(.pageUp)), Hint(t: down, act: .nav(.pageDown))]
            hintLine(s, y, w, segs, 1, &hits)
            return
        }
        let m = offset > 0 ? "\(mode.name) -\(offset / 3600)h" : mode.name
        let btop = style == .btop
        let o = !(btop && panelsAvail()) ? "" : pv.wantProcs || pv.wantSensors ? "o hide procs" : "o procs"
        let segs = [
            Hint(t: "q quits"),
            Hint(t: m),
            Hint(t: "+", act: .key(UInt8(ascii: "+"))),
            Hint(t: "/", join: true),
            Hint(t: "-", act: .key(UInt8(ascii: "-")), join: true),
            Hint(t: " zoom", join: true),
            Hint(t: "←", act: .key(UInt8(ascii: "h"))),
            Hint(t: "→", act: .key(UInt8(ascii: "l")), join: true),
            Hint(t: " scroll", join: true),
            Hint(t: btop ? "b classic" : "b btop", act: .key(UInt8(ascii: "b"))),
            Hint(t: !btop ? "" : netSync ? "s unsync" : "s sync", act: .key(UInt8(ascii: "s"))),
            Hint(t: o, act: .key(UInt8(ascii: "o"))),
            Hint(t: hosts.count > 1 ? "tab host" : "", act: .key(UInt8(ascii: "\t"))),
            Hint(t: "j jobs", act: .key(UInt8(ascii: "j"))),
            Hint(t: gPrivacy == 0 ? "p privacy" : gPrivacy == 1 ? "p privacy:names" : "p privacy:all", act: .key(UInt8(ascii: "p"))),
            Hint(t: "\(intervalS)s"),
            Hint(t: up, act: .nav(.pageUp)),
            Hint(t: down, act: .nav(.pageDown)),
        ]
        hintLine(s, y, w, segs, segs.count - 2, &hits)
    }

    /// Lay out the k-th panel (cpu, each gpu, power, network, disk); nil past the end.
    func panel(_ k: Int, _ p: P, _ gh: Int) -> Int? {
        let gs = gpus()
        let ng = gs.count
        if k == 0 {
            cpuPanel(p, gh)
        } else if k <= ng {
            gpuPanel(p, gh, gs[k - 1], k - 1)
        } else if k == ng + 1 {
            powerPanel(p, gh)
        } else if k == ng + 2 {
            netPanel(p, gh)
        } else if k == ng + 3 {
            if !diskPanel(p) { return nil }
        } else {
            return nil
        }
        return p.lines
    }

    func cpuPanel(_ p: P, _ gh: Int) {
        let d = dir
        p.section(cpuModel())
        let rw = rightWidth(p.w)
        let temp = d.get("t.cpu").map { zf($0, 0) + "°C" } ?? ""
        let cpu = zoomed ? lastZ(z.cpu, z.n) : d.get("cpu")
        p.barLine("CPU", cpu, temp, rw, nil, 4)
        if gh > 0 {
            if zoomed { p.graph(ZSrc(a: z.cpu, n: z.n), gh, 100, nil) } else { p.graph(hCpu, gh, 100, nil) }
        }
        var cores: [Double] = []
        while cores.count < 256 {
            let key = "c.\(cores.count)"
            if let v = d.get(key) {
                cores.append(v)
            } else if d.has(key) {
                cores.append(0)
            } else {
                break
            }
        }
        let nc = cores.count
        if nc > 0 {
            let ch = gh == 0 ? 1 : gh <= 4 ? 2 : 3
            let eCores = info.num("cores.e").map { Swift.min(satInt(Swift.max($0, 0)), nc) }
            if narrow { p.coreNumbers(cores, eCores) } else { p.coreStrip(cores, ch, eCores) }
            var top = 0
            for (i, v) in cores.enumerated() where v > cores[top] { top = i }
            let hot = cores.filter { $0 >= 90 }.count
            var detail = ""
            if let e = d.get("cpu.e"), let pp = d.get("cpu.p") { detail = "E \(zf(e, 0))%  P \(zf(pp, 0))%  ·  " }
            let line = hot > 0 ? "\(detail)max c\(top) \(zf(cores[top], 0))%  ·  \(hot) of \(nc) ≥90%"
                : "\(detail)max c\(top) \(zf(cores[top], 0))%  ·  \(nc) cores"
            p.txt(0, line, .dim_)
            p.nl()
        }
        if let mt = d.get("mem.total") {
            let mu = d.get("mem.used") ?? 0
            let right = "\(human(mu * 1048576, ""))/\(human(mt * 1048576, ""))"
            if d.get("mem.app") != nil && mt > 0 {
                p.ramStacked(d, mt, right, rw, info.isLinux)
            } else {
                p.barLine("RAM", mt > 0 ? 100 * mu / mt : nil, right, rw, nil, 4)
            }
            if gh > 0 {
                let rh = Swift.max(gh / 2, 1)
                if zoomed { p.graph(ZSrc(a: z.ram, n: z.n), rh, 100, nil) } else { p.graph(hRam, rh, 100, nil) }
            }
        }
        if let st = d.get("swap.total"), st > 0 {
            let su = d.get("swap.used") ?? 0
            let right = "\(human(su * 1048576, ""))/\(human(st * 1048576, ""))"
            p.barLine("SWAP", 100 * su / st, right, rw, nil, 4)
        }
        if let pm = d.get("psi.mem"), pm >= 1 {
            p.txt(0, "memory pressure \(zf(pm, 0))% stalled  io \(zf(d.get("psi.io") ?? 0, 0))%", .fg(.yellow))
            p.nl()
        }
    }

    func gpuPanel(_ p: P, _ gh: Int, _ g: Gpu, _ gi: Int) {
        let d = dir
        let pre = g.prefix
        p.section(gPrivacy >= 2 ? "GPU" : g.name)
        let rw = rightWidth(p.w)
        let tkey = g.kind == .amd ? "t.agpu" : "\(pre).t"
        let temp = d.get(tkey).map { zf($0, 0) + "°C" } ?? ""
        let util = zoomed ? lastZ(z.gpu[gi], z.n) : d.get("\(pre).u")
        p.barLine("GPU", util, temp, rw, nil, 4)
        if gh > 0 {
            if zoomed { p.graph(ZSrc(a: z.gpu[gi], n: z.n), gh, 100, nil) } else { p.graph(hGpu[gi], gh, 100, nil) }
        }
        let mems: [(String, String, String)]
        switch g.kind {
        case .nvidia: mems = [("VRAM", "mem", "memt")]
        case .amd: mems = [("VRAM", "vram", "vramt"), ("SHRD", "gtt", "gttt")]
        case .apple: mems = [("GMEM", "mem", "memt")]
        }
        for (label, uk, tk) in mems {
            guard let used = d.get("\(pre).\(uk)"), let total = d.get("\(pre).\(tk)") else { continue }
            if total <= 0 { continue }
            let right = "\(human(used * 1048576, ""))/\(human(total * 1048576, ""))"
            p.barLine(label, 100 * used / total, right, rw, nil, 4)
        }
        if g.kind == .nvidia, let clk = d.get("\(pre).sm") {
            let t = d.get("\(pre).thr").map { UInt32(truncatingIfNeeded: sat64(Swift.max($0, 0)) & 0xFFFF_FFFF) } ?? 0
            let why = t & 0x60 != 0 ? "  thermal throttle" : t & 0x4 != 0 ? "  power cap" : ""
            p.txt(0, "\(zf(clk, 0)) MHz\(why)", why.isEmpty ? .dim_ : .fg(.yellow))
            p.nl()
        }
    }

    func powerPanel(_ p: P, _ gh: Int) {
        let pw = power(look)
        p.section("Power")
        var x = p.txt(0, "↯ ", .fg(.yellow))
        if let t = pw.total {
            x += p.txt(x, wattsStr(t), .bold_)
            x += p.txt(x, " total · \(pw.label)", .dim_)
        } else {
            x += p.txt(x, "total n/a", .dim_)
        }
        if let b = dir.get("batt") {
            let ac = (dir.get("ac") ?? 0) > 0 ? " AC" : ""
            let extra = "batt \(zf(b, 0))%\(ac)"
            let el = ulen(extra)
            if x + 2 + el <= p.w { p.txt(p.w - el, extra, .dim_) }
        }
        p.nl()
        let yellow = Style.fg(.yellow)
        if gh > 0 {
            if zoomed {
                let zs = ZSrc(a: z.watts, n: z.n)
                let top = Swift.max(Double(zs.max(p.w)), 1)
                p.graph(zs, Swift.max(gh / 2, 1), top, yellow)
            } else if hWatts.max(p.w) > 0 {
                var limits = 0.0
                for x in pw.parts { if let l = x.limit { limits += l } }
                let top = Swift.max(Swift.max(Double(hWatts.max(p.w)), limits), 1)
                p.graph(hWatts, Swift.max(gh / 2, 1), top, yellow)
            }
        }
        var reference = pw.total ?? 1
        for x in pw.parts { if let w = x.w { reference = Swift.max(reference, w) } }
        var lw = 4
        for x in pw.parts { lw = Swift.max(lw, x.label.utf8.count) }
        let rw = rightWidth(p.w)
        for pt in pw.parts {
            guard let w = pt.w else {
                p.barLine(pt.label, nil, "", rw, "n/a", lw)
                continue
            }
            var right = ""
            if let l = pt.limit {
                right = "of \(zf(l, 0))W"
            } else if pw.total != nil {
                right = "\(zf(100 * w / reference, 0))% of total"
            }
            p.barLine(pt.label, 100 * w / (pt.limit ?? reference), right, rw, wattsStr(w), lw)
        }
        if let price = info.num("price_per_kwh") {
            let cur = info.get("currency") ?? "$"
            if zoomed {
                let kwh = z.kwh
                p.txt(0, "\(mode.name) window: \(zf(kwh, 2)) kWh = \(cur)\(zf(kwh * price, 2)) (\(cur)\(zf(price, 2))/kWh)", .dim_)
                p.nl()
            } else if let t = pw.total {
                p.txt(0, costLine(pw, t, price, cur), .dim_)
                p.nl()
            }
        }
        if !pw.note.isEmpty {
            p.txt(0, pw.note, .dim_)
            p.nl()
        }
    }

    /// "$0.012/h · $0.29/day at ≈120W wall est."
    func costLine(_ pw: Power, _ t: Double, _ price: Double, _ cur: String) -> String {
        let plug = dir.get("p.wall")
        let whole = pw.label == "whole Mac"
        let base = info.num("baseline_watts") ?? 30
        let eff = info.num("psu_efficiency") ?? 0.9
        let wall = plug ?? (whole ? t : (t + base) / eff)
        let approx = plug != nil || whole ? "" : "≈"
        let tag = plug != nil ? " wall" : whole ? "" : " wall est."
        return "\(cur)\(zf(wall / 1000 * price, 3))/h · \(cur)\(zf(wall * 24 / 1000 * price, 2))/day at \(approx)\(zf(wall, 0))W\(tag)"
    }

    /// Disks: rates and busy % per physical disk, then space per filesystem.
    func diskPanel(_ p: P) -> Bool {
        let d = dir
        if !d.names.contains(where: { $0.hasPrefix("d.") || $0.hasPrefix("fs.") }) { return false }
        p.section("Disk")
        let rw = rightWidth(p.w)
        let busy = d.names.filter { $0.hasPrefix("d.") && $0.hasSuffix(".u") && $0.utf8.count >= 4 }
        var lw = 4
        for n in busy { lw = Swift.max(lw, Swift.min(Swift.max(ulen(n) - 4, 0), 10)) }
        for (di, name) in busy.enumerated() {
            let raw = String(decoding: Array(name.utf8)[2..<(name.utf8.count - 2)], as: UTF8.self)
            let dn = masked(2, "disk", di + 1, raw)
            let r = d.get("d.\(raw).r") ?? 0
            let w = d.get("d.\(raw).w") ?? 0
            let right = "▼\(human(r * 1024, "")) ▲\(human(w * 1024, ""))"
            p.barLine(cut(dn, lw), d.get(name), right, Swift.max(rw, ulen(right)), nil, lw)
        }
        var volI = 0
        for name in d.names where name.hasPrefix("fs.") && name.hasSuffix(".size") && name.utf8.count >= 8 {
            let lblRaw = String(decoding: Array(name.utf8)[3..<(name.utf8.count - 5)], as: UTF8.self)
            guard let size = d.get(name), let used = d.get("fs.\(lblRaw).used") else { continue }
            volI += 1
            let lbl = masked(2, "vol", volI, lblRaw)
            let right = "\(human(used * 1048576, ""))/\(human(size * 1048576, ""))"
            p.barLine(cut(lbl, lw), size > 0 ? 100 * used / size : nil, right, Swift.max(rw, ulen(right)), nil, lw)
        }
        return true
    }

    func netPanel(_ p: P, _ gh: Int) {
        p.section("Network")
        let d = derive(look)
        let half = p.w / 2
        var x = p.txt(0, "▼ ", .fg(.cyan))
        p.txt(x, human(d.rx ?? 0, "/s"), .bold_)
        x = half + p.txt(half, "▲ ", .fg(.magenta))
        p.txt(x, human(d.tx ?? 0, "/s"), .bold_)
        p.nl()
        let nh = gh > 0 ? Swift.max(gh / 2, 1) : 1
        let top: Double
        if zoomed {
            let zr = ZSrc(a: z.rx, n: z.n), zt = ZSrc(a: z.tx, n: z.n)
            top = Swift.max(Double(Swift.max(zr.max(p.w), zt.max(p.w))), 1)
            p.graph(zr, nh, top, .fg(.cyan))
            p.graph(zt, nh, top, .fg(.magenta))
        } else {
            top = Swift.max(Double(Swift.max(hRx.max(p.w), hTx.max(p.w))), 1)
            p.graph(hRx, nh, top, .fg(.cyan))
            p.graph(hTx, nh, top, .fg(.magenta))
        }
        var line = "peak \(human(top, "/s"))"
        var tsRx: Double? = nil, tsTx: Double? = nil
        for name in dir.names where name.hasPrefix("n.") && name.utf8.count >= 6 {
            let u = Array(name.utf8)
            let ifn = String(decoding: u[2..<(u.count - 3)], as: UTF8.self)
            if ifaceKind(Substring(ifn)) != "tailscale" { continue }
            let v = (dir.get(name) ?? 0) * 1024
            if name.hasSuffix(".rx") { tsRx = (tsRx ?? 0) + v }
            if name.hasSuffix(".tx") { tsTx = (tsTx ?? 0) + v }
        }
        if tsRx != nil || tsTx != nil {
            line += "  ·  \(vpnLabel()) ▼\(human(tsRx ?? 0, "/s")) ▲\(human(tsTx ?? 0, "/s"))"
        }
        if zoomed {
            line += "  ·  \(fmtLocal(z.start).dropFirst(5)) → \(fmtLocal(z.end).dropFirst(5)) (\(z.tier))"
        }
        p.txt(0, line, .dim_)
        p.nl()
    }
}
