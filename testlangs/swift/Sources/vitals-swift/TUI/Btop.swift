// btop-style view of the TUI (the default; `b` toggles it): rounded boxes
// with titles in the border, a large braille CPU graph beside per-core rows,
// memory parts with their own graphs, disks with I/O sparklines and used
// bars, and a mirrored network graph. Layout depends on the terminal size
// only (never on content), so boxes do not move between frames: wide,
// medium, narrow (stacked), strip (short and wide) and ticker (under 6 rows).

struct Rect: Equatable {
    var x = 0, y = 0, w = 0, h = 0
}

enum BKind { case wide, medium, narrow, strip, ticker }

struct Plan {
    var kind: BKind
    var cpu = Rect(), mem = Rect(), disks = Rect(), net = Rect(), gpu = Rect(), power = Rect()
    /// process and sensors boxes (h = 0 when absent or toggled off)
    var procs = Rect(), sensors = Rect()
    var footerY = 0
}

/// Which boxes exist. `flip` is the `o` key: it turns the process and
/// sensors boxes off where they are on by default (wide, narrow, strip) and
/// on where they are off (medium, where they take the net and disks areas).
struct BoxOpts {
    var hasGpu = false
    var hasPower = false
    var procs = false
    var sensors = false
    var flip = false
}

/// The kind of layout a size gets (the `o` key's meaning depends on it).
func btopKindOf(_ w: Int, _ h: Int) -> BKind {
    if h < 6 { return .ticker }
    if h < 24 && w >= 48 { return .strip }
    if w >= 150 { return .wide }
    if w >= 100 { return .medium }
    if h < 12 { return .strip }
    return .narrow
}

/// Smallest terminal the btop view draws on; smaller ones use classic.
func btopFits(_ w: Int, _ h: Int) -> Bool { w >= 16 && h >= 2 }

func btopPlan(_ w: Int, _ h: Int, _ hasGpu: Bool, _ hasPower: Bool) -> Plan {
    btopPlanWith(w, h, BoxOpts(hasGpu: hasGpu, hasPower: hasPower))
}

func btopPlanWith(_ w: Int, _ h: Int, _ o: BoxOpts) -> Plan {
    let hasGpu = o.hasGpu
    let hasPower = o.hasPower
    let panels = (o.procs || o.sensors) && !hasGpu
    if h < 6 { return Plan(kind: .ticker, footerY: h) }
    let avail = h >= 12 ? h - 1 : h
    if h < 24 && w >= 48 { return stripPlan(w, avail, hasPower, panels && !o.flip ? o : BoxOpts()) }
    if w >= 150 && panels && !o.flip { return widePanels(w, avail, o) }
    let bottom = hasGpu || hasPower
    if w >= 100 {
        let wide = w >= 150
        let ch = bottom ? Swift.max(avail * (wide ? 34 : 32) / 100, 10) : Swift.min(Swift.max(avail * 45 / 100, 10), avail - 10)
        let rest = avail - ch
        let mh = bottom ? rest * 52 / 100 : rest
        let bh = rest - mh
        var p = Plan(kind: wide ? .wide : .medium, cpu: Rect(x: 0, y: 0, w: w, h: ch), footerY: avail)
        if wide {
            let mw = w * 27 / 100, dw = w * 30 / 100
            p.mem = Rect(x: 0, y: ch, w: mw, h: mh)
            p.disks = Rect(x: mw, y: ch, w: dw, h: mh)
            p.net = Rect(x: mw + dw, y: ch, w: w - mw - dw, h: mh)
        } else {
            let lw = w * 45 / 100, dh = mh / 2
            p.mem = Rect(x: 0, y: ch, w: lw, h: mh - dh)
            p.disks = Rect(x: 0, y: ch + mh - dh, w: lw, h: dh)
            p.net = Rect(x: lw, y: ch, w: w - lw, h: mh)
        }
        let by = ch + mh
        if hasGpu && hasPower {
            let gw = w * 55 / 100
            p.gpu = Rect(x: 0, y: by, w: gw, h: bh)
            p.power = Rect(x: gw, y: by, w: w - gw, h: bh)
        } else if hasGpu {
            p.gpu = Rect(x: 0, y: by, w: w, h: bh)
        } else if hasPower {
            p.power = Rect(x: 0, y: by, w: w, h: bh)
        }
        // medium with `o`: processes in the net area, sensors in the disks one
        if !wide && panels && o.flip {
            if o.procs {
                p.procs = p.net
                p.net = Rect()
                if o.sensors {
                    p.sensors = p.disks
                    p.disks = Rect()
                }
            } else {
                p.sensors = p.net
                p.net = Rect()
            }
        }
        return p
    }
    if h < 12 { return stripPlan(w, avail, hasPower, panels && !o.flip ? o : BoxOpts()) }
    // narrow: stacked; boxes join in priority order while their minimum
    // heights fit, then the rest is shared by weight
    let order = [0, 1, 3, 4, 5, 2, 6, 7] // cpu mem net gpu power disks procs sensors
    let mins = [8, 4, 4, 5, 5, 5, 6, 5]
    let weights = [30, 14, 12, 14, 15, 15, 24, 14]
    let onP = panels && !o.flip
    let present = [true, true, true, true, hasGpu, hasPower, onP && o.procs, onP && o.sensors]
    var on = [Bool](repeating: false, count: 8)
    var used = 0
    for i in order where present[i] && used + mins[i] <= avail {
        on[i] = true
        used += mins[i]
    }
    var wsum = 0
    for i in 0..<8 where on[i] { wsum += weights[i] }
    var hs = [Int](repeating: 0, count: 8)
    var left = avail - used
    for i in 0..<8 where on[i] {
        hs[i] = mins[i] + (avail - used) * weights[i] / wsum
        left -= hs[i] - mins[i]
    }
    hs[0] += left
    var rects = [Rect](repeating: Rect(), count: 8)
    var y = 0
    for i in 0..<8 {
        rects[i] = Rect(x: 0, y: y, w: on[i] ? w : 0, h: hs[i])
        y += hs[i]
    }
    return Plan(kind: .narrow, cpu: rects[0], mem: rects[1], disks: rects[2], net: rects[3], gpu: rects[4], power: rects[5],
                procs: rects[6], sensors: rects[7], footerY: avail)
}

/// Wide with the process and sensors boxes: cpu on top; on the left a row
/// of mem | disks | net and a row of power | sensors; processes take the
/// right 36% at full height.
private func widePanels(_ w: Int, _ avail: Int, _ o: BoxOpts) -> Plan {
    let ch = Swift.max(10, avail * 34 / 100)
    let rest = avail - ch
    let pw = o.procs ? w * 36 / 100 : 0
    let lw = w - pw
    let row2 = o.hasPower || o.sensors
    let mh = row2 ? rest * 48 / 100 : rest
    let bh = rest - mh
    var p = Plan(kind: .wide, cpu: Rect(x: 0, y: 0, w: w, h: ch), footerY: avail)
    let mw = lw * 32 / 100
    let dw = lw * 32 / 100
    p.mem = Rect(x: 0, y: ch, w: mw, h: mh)
    p.disks = Rect(x: mw, y: ch, w: dw, h: mh)
    p.net = Rect(x: mw + dw, y: ch, w: lw - mw - dw, h: mh)
    let by = ch + mh
    if o.hasPower && o.sensors {
        let ww = lw * 38 / 100
        p.power = Rect(x: 0, y: by, w: ww, h: bh)
        p.sensors = Rect(x: ww, y: by, w: lw - ww, h: bh)
    } else if o.hasPower {
        p.power = Rect(x: 0, y: by, w: lw, h: bh)
    } else if o.sensors {
        p.sensors = Rect(x: 0, y: by, w: lw, h: bh)
    }
    if o.procs { p.procs = Rect(x: lw, y: ch, w: pw, h: rest) }
    return p
}

/// One row of boxes, full height: cpu, mem, disks, net, power, procs,
/// sensors from the left. Boxes join in priority order while their minimum
/// widths fit; the spare width is shared by weight.
private func stripPlan(_ w: Int, _ avail: Int, _ hasPower: Bool, _ o: BoxOpts) -> Plan {
    let mins = [30, 22, 22, 22, 24, 44, 28]
    let weights = [60, 16, 12, 14, 14, 40, 18]
    let order = [0, 1, 3, 4, 2, 5, 6]
    let present = [true, true, true, true, hasPower, o.procs, o.sensors]
    var on = [Bool](repeating: false, count: 7)
    var used = 0
    for i in order {
        if !present[i] || (i != 0 && used + mins[i] > w) { continue }
        on[i] = true
        used += Swift.min(mins[i], w)
    }
    var wsum = 0
    for i in 0..<7 where on[i] { wsum += weights[i] }
    let spare = Swift.max(0, w - used)
    var ws = [Int](repeating: 0, count: 7)
    var left = spare
    for i in 0..<7 where on[i] {
        let extra = spare * weights[i] / wsum
        ws[i] = Swift.min(mins[i], w) + extra
        left -= extra
    }
    ws[0] += left
    var rects = [Rect](repeating: Rect(), count: 7)
    var x = 0
    for i in 0..<7 {
        rects[i] = Rect(x: x, y: 0, w: ws[i], h: on[i] ? avail : 0)
        x += ws[i]
    }
    return Plan(kind: .strip, cpu: rects[0], mem: rects[1], disks: rects[2], net: rects[3], gpu: Rect(), power: rects[4],
                procs: rects[5], sensors: rects[6], footerY: avail)
}

// ---------------------------------------------------------------- colours

private var th: Theme { gTheme }
private func inkSt(_ k: Ink) -> Style { .ink(k) }
func titleSt() -> Style { Style(fg: gTheme.title, bold: true) }
func hiSt() -> Style { Style(fg: gTheme.hiFg, bold: true) }
func gtext() -> Style { .ink(gTheme.graphText) }
private func divSt() -> Style { .ink(gTheme.divLine) }
func inactive() -> Style { .ink(gTheme.inactiveFg) }
func warnSt() -> Style { .ink(gTheme.available.e) }
func pctStyle(_ p: Double?) -> Style {
    guard let v = p else { return inactive() }
    return .ink(gTheme.cpu.at(v / 100))
}
func tempStyle(_ c: Double) -> Style { .ink(gTheme.temp.at(c / 100)) }
private func blend(_ a: Ink, _ b: Ink) -> Ink {
    let (x, y) = (a.rgb8, b.rgb8)
    return .rgb(UInt8((UInt16(x.0) + UInt16(y.0)) / 2), UInt8((UInt16(x.1) + UInt16(y.1)) / 2), UInt8((UInt16(x.2) + UInt16(y.2)) / 2))
}
private func pwrBoxInk() -> Ink { blend(gTheme.memBox, gTheme.procBox) }

/// Fill default colours with the theme's.
func paintTheme(_ s: Screen) {
    let fg = gTheme.mainFg, bg = gTheme.mainBg
    let paintBg = gBOpts.background
    // one access to the grid, not four per cell
    s.back.withUnsafeMutableBufferPointer { b in
        for i in b.indices {
            if b[i].st.fg.isDefault { b[i].st.fg = fg }
            if paintBg && b[i].st.bg.isDefault { b[i].st.bg = bg }
        }
    }
}

// ---------------------------------------------------------------- region writer

/// Writes clipped to a rectangle; a write that starts outside counts in
/// Screen.clipped.
struct Reg {
    var r: Rect

    func put(_ s: Screen, _ x: Int, _ y: Int, _ ch: Unicode.Scalar, _ st: Style) {
        if x < 0 || y < 0 || x >= r.w || y >= r.h {
            s.clipped += 1
            return
        }
        s.put(r.x + x, r.y + y, ch, st)
    }

    @discardableResult
    func text(_ s: Screen, _ x: Int, _ y: Int, _ str: String, _ st: Style) -> Int {
        if str.isEmpty { return 0 }
        if x < 0 || y < 0 || x >= r.w || y >= r.h {
            s.clipped += 1
            return 0
        }
        return s.text(r.x + x, r.y + y, str, st, r.w - x)
    }

    func textR(_ s: Screen, _ end: Int, _ y: Int, _ str: String, _ st: Style) {
        let n = ulen(str)
        if n > end { return }
        text(s, end - n, y, str, st)
    }

    func sub(_ x: Int, _ y: Int, _ w: Int, _ h: Int) -> Reg {
        let cx = Swift.min(Swift.max(x, 0), r.w)
        let cy = Swift.min(Swift.max(y, 0), r.h)
        return Reg(r: Rect(x: r.x + cx, y: r.y + cy, w: Swift.max(0, Swift.min(w, r.w - cx)), h: Swift.max(0, Swift.min(h, r.h - cy))))
    }

    func graphAt(_ s: Screen, _ x: Int, _ y: Int, _ w: Int, _ h: Int, _ src: Src, _ o: GOpts) {
        if w <= 0 || h <= 0 { return }
        if x + w > r.w || y + h > r.h {
            s.clipped += 1
            return
        }
        drawGraph(s, r.x + x, r.y + y, w, h, src, o)
    }

    func meterAt(_ s: Screen, _ x: Int, _ y: Int, _ w: Int, _ pct: Double?) { meterG(s, x, y, w, pct, gTheme.cpu) }

    func meterG(_ s: Screen, _ x: Int, _ y: Int, _ w: Int, _ pct: Double?, _ grad: Grad) {
        if w <= 0 { return }
        if x + w > r.w || y >= r.h {
            s.clipped += 1
            return
        }
        drawMeter(s, r.x + x, r.y + y, w, pct, MeterOpts(grad: grad, empty: gTheme.meterBg, reverse: false))
    }
}

/// Skinny terminals (under 40 columns): boxes keep only their top rule.
var gBare = false
let BARE_BELOW = 40

/// Box frame in `col` (rounded corners unless btop.conf says otherwise).
func frame(_ s: Screen, _ r: Rect, _ col: Ink) {
    let g = Reg(r: r)
    if r.w < 2 || r.h < 2 { return }
    let b = inkSt(col)
    if gBare {
        for x in 0..<r.w { g.put(s, x, 0, "─", b) }
        return
    }
    let rd = gBOpts.rounded
    g.put(s, 0, 0, rd ? "╭" : "┌", b)
    g.put(s, r.w - 1, 0, rd ? "╮" : "┐", b)
    g.put(s, 0, r.h - 1, rd ? "╰" : "└", b)
    g.put(s, r.w - 1, r.h - 1, rd ? "╯" : "┘", b)
    for x in 1..<(r.w - 1) {
        g.put(s, x, 0, "─", b)
        g.put(s, x, r.h - 1, "─", b)
    }
    for y in 1..<(r.h - 1) {
        g.put(s, 0, y, "│", b)
        g.put(s, r.w - 1, y, "│", b)
    }
}

/// btop's box: frame plus "─┐cpu┌─"; returns the inner region.
func boxR(_ s: Screen, _ r: Rect, _ col: Ink, _ title: String) -> Reg {
    let g = Reg(r: r)
    if r.w < 4 || r.h < 2 { return g.sub(0, 0, 0, 0) }
    frame(s, r, col)
    tag(s, r, 2, 0, col, [(title, titleSt())], false)
    if gBare { return g.sub(0, 1, r.w, r.h - 1) }
    return g.sub(1, 1, r.w - 2, r.h - 2)
}

typealias Seg = (String, Style)

func tagWidth(_ segs: [Seg]) -> Int {
    var n = 2
    for (t, _) in segs { n += ulen(t) }
    return n
}

/// "┐text┌" set into the top border (or "┘text└" into the bottom one).
@discardableResult
func tag(_ s: Screen, _ r: Rect, _ x: Int, _ y: Int, _ col: Ink, _ segs: [Seg], _ bottom: Bool) -> Int {
    let w = tagWidth(segs)
    if x < 1 || x + w + 1 > r.w || w == 2 { return 0 }
    let g = Reg(r: r)
    g.put(s, x, y, bottom ? "┘" : "┐", inkSt(col))
    var cx = x + 1
    for (t, st) in segs { cx += g.text(s, cx, y, t, st) }
    g.put(s, cx, y, bottom ? "└" : "┌", inkSt(col))
    return w
}

@discardableResult
func tagR(_ s: Screen, _ r: Rect, _ end: Int, _ y: Int, _ col: Ink, _ segs: [Seg], _ bottom: Bool) -> Int {
    let w = tagWidth(segs)
    if end < w + 1 { return 0 }
    return tag(s, r, end - w, y, col, segs, bottom)
}

private func borderText(_ s: Screen, _ r: Rect, _ x: Int, _ y: Int, _ str: String, _ st: Style) {
    let n = ulen(str)
    if x < 1 || x + n + 1 > r.w { return }
    Reg(r: r).text(s, x, y, str, st)
}

// ---------------------------------------------------------------- sources

/// A graph source: the live ring, or zoom buckets resampled to the graph
/// width so every graph spans the whole zoom window.
enum BSrc: Src {
    case hist(Hist)
    case zoom([Float], Int)
    case none

    func at(_ n: Int, _ i: Int) -> Float? {
        switch self {
        case .hist(let h): return h.at(n, i)
        case .zoom(let z, let len):
            if len == 0 || n == 0 { return nil }
            let lo = i * len / n
            let hi = Swift.min(Swift.max(lo + 1, (i + 1) * len / n), len)
            var m: Float? = nil
            var k = lo
            while k < hi {
                let x = z[k]
                if !x.isNaN { m = m.map { Swift.max($0, x) } ?? x }
                k += 1
            }
            return m
        case .none: return nil
        }
    }

    var isNone: Bool { if case .none = self { return true }; return false }
}

/// Max over several sources (a filesystem on several disks).
struct MaxSrc: Src {
    var srcs: [BSrc] = []
    func at(_ n: Int, _ i: Int) -> Float? {
        var m: Float? = nil
        for s in srcs { if let x = s.at(n, i) { m = m.map { Swift.max($0, x) } ?? x } }
        return m
    }
}

private func pick(_ st: TState, _ h: Hist, _ z: [Float]) -> BSrc {
    st.zoomed ? .zoom(z, st.z.n) : .hist(h)
}

private func track(_ st: TState, _ name: String) -> BSrc {
    guard let i = st.tracks.find(name) else { return .none }
    if st.zoomed { return .zoom(st.tracks.z[i], st.tracks.z[i].count) }
    return .hist(st.tracks.hist[i])
}

// ---------------------------------------------------------------- formatting

/// Byte rate with binary units: "1.21 MiB/s".
func rateStr(_ bps: Double) -> String {
    let units = ["B/s", "KiB/s", "MiB/s", "GiB/s"]
    var v = bps
    var i = 0
    while v >= 1024 && i < units.count - 1 {
        v /= 1024
        i += 1
    }
    if i == 0 { return "\(zf(v, 0)) \(units[0])" }
    if v < 10 { return "\(zf(v, 2)) \(units[i])" }
    if v < 100 { return "\(zf(v, 1)) \(units[i])" }
    return "\(zf(v, 0)) \(units[i])"
}

/// Graph scale for a byte rate: 1, 2 or 5 x 10^k of the unit it is shown in.
func niceRate(_ mx: Double) -> Double {
    var unit = 1024.0
    while mx >= unit * 512 && unit < Double(UInt64(1) << 40) { unit *= 1024 }
    return niceTop(Swift.max(mx, 1024) / unit) * unit
}

private func mbps(_ bps: Double) -> String {
    let m = bps * 8 / 1e6
    if m < 10 { return "\(zf(m, 2)) Mbps" }
    if m < 1000 { return "\(zf(m, 1)) Mbps" }
    return "\(zf(m / 1000, 2)) Gbps"
}

private func mib(_ v: Double) -> String { human(v * 1048576, "") }

func uptimeStr(_ secs: Int64) -> String {
    if secs < 0 { return "" }
    let d = secs / 86400, h = secs % 86400 / 3600, m = secs % 3600 / 60
    return d > 0 ? "up \(d)d \(pad0(Int(h), 2)):\(pad0(Int(m), 2))" : "up \(pad0(Int(h), 2)):\(pad0(Int(m), 2))"
}

// ---------------------------------------------------------------- frame

func btopDraw(_ st: TState, _ s: Screen) {
    // a page taller than the window only where drawPaged says so
    st.vmax = 0
    st.vpage = 0
    if let lm = st.loadingMsg() { return drawLoading(st, s, lm) }
    let pw = st.power(st.look)
    let hasPower = st.dir.names.contains { n in
        let b = Array(n.utf8.prefix(2))
        return n.hasPrefix("p.") || (n.utf8.count > 3 && b[1] >= 48 && b[1] <= 57 && n.hasSuffix(".pw"))
    }
    let o = st.boxOpts(hasPower)
    let p = btopPlanWith(s.w, s.h, o)
    st.pv.wantProcs = false
    st.pv.wantSensors = false
    gBare = s.w < BARE_BELOW && p.kind == .narrow
    if p.kind == .ticker { return drawTicker(st, s) }
    if p.kind == .narrow, let tp = tallPlan(s.w, p.footerY, o) {
        drawPaged(st, s, tp, p.footerY, pw)
        return
    }
    st.vscroll = 0
    drawBoxes(st, s, p, pw)
    st.footer(s, p.footerY, s.w)
    paintTheme(s)
}

private func drawBoxes(_ st: TState, _ s: Screen, _ p: Plan, _ pw: Power) {
    cpuBox(st, s, p.cpu, p.kind == .narrow || (p.kind == .strip && p.cpu.w < 90))
    if p.mem.h > 0 { memBox(st, s, p.mem) }
    if p.disks.h > 0 { diskBox(st, s, p.disks) }
    if p.net.h > 0 { netBox(st, s, p.net) }
    if p.power.h > 0 { powerBox(st, s, p.power, pw) }
    if p.procs.h > 0 { procBox(st, s, p.procs) }
    if p.sensors.h > 0 { sensorsBox(st, s, p.sensors) }
}

/// Heights a stacked box needs to be readable (cpu mem disks net gpu power
/// procs sensors). A narrow window that cannot give every present box this
/// much (a phone in portrait, a short split) gets a page this tall that
/// scrolls, instead of dropping or squeezing boxes.
private let TALL_H = [14, 8, 7, 8, 9, 9, 14, 9]

/// The narrow plan as a page taller than `avail` rows, or nil when the
/// boxes fit (the normal narrow plan is used). Depends on the size and the
/// boxes present only, like every plan.
func tallPlan(_ w: Int, _ avail: Int, _ o: BoxOpts) -> Plan? {
    let panels = (o.procs || o.sensors) && !o.hasGpu && !o.flip
    let present = [true, true, true, true, o.hasGpu, o.hasPower, panels && o.procs, panels && o.sensors]
    var total = 0
    for i in 0..<8 where present[i] { total += TALL_H[i] }
    if total <= avail { return nil }
    var rects = [Rect](repeating: Rect(), count: 8)
    var y = 0
    for i in 0..<8 {
        let hh = present[i] ? TALL_H[i] : 0
        rects[i] = Rect(x: 0, y: y, w: present[i] ? w : 0, h: hh)
        y += hh
    }
    return Plan(kind: .narrow, cpu: rects[0], mem: rects[1], disks: rects[2], net: rects[3], gpu: rects[4], power: rects[5],
                procs: rects[6], sensors: rects[7], footerY: total)
}

/// Draw the tall page off screen, then show its rows from st.vscroll.
private func drawPaged(_ st: TState, _ s: Screen, _ tp: Plan, _ avail: Int, _ pw: Power) {
    let w = s.w
    let total = tp.footerY
    let v = st.vscr
    v.resizeGrid(w, total)
    st.vmax = total - avail
    st.vpage = avail
    st.vscroll = Swift.min(st.vscroll, st.vmax)
    v.clear()
    v.clipped = 0
    st.hits.dy = st.vscroll
    st.hits.clipH = avail
    drawBoxes(st, v, tp, pw)
    paintTheme(v)
    st.hits.dy = 0
    st.hits.clipH = Int.max
    s.clipped += v.clipped
    for y in 0..<avail {
        for x in 0..<w { s.back[y * w + x] = v.back[(st.vscroll + y) * w + x] }
    }
    st.footer(s, avail, w)
    paintTheme(s)
}

private func drawLoading(_ st: TState, _ s: Screen, _ msg: String) {
    let p = btopPlan(s.w, s.h, false, false)
    gBare = s.w < BARE_BELOW && p.kind == .narrow
    if p.kind == .ticker {
        s.text(0, 0, st.hostName(), titleSt(), s.w)
        if s.h > 1 { s.text(0, 1, msg, .plain, s.w) }
        return paintTheme(s)
    }
    for (r, col, title) in [(p.cpu, th.cpuBox, "cpu"), (p.mem, th.memBox, "mem"), (p.disks, th.memBox, "disks"), (p.net, th.netBox, "net")] {
        if r.h == 0 { continue }
        let inr = boxR(s, r, col, title)
        if inr.r.w == 0 || inr.r.h == 0 { continue }
        let m = cut(msg, inr.r.w)
        inr.text(s, Swift.max(0, inr.r.w - ulen(m)) / 2, inr.r.h / 2, m, .plain)
    }
    tag(s, p.cpu, 8, 0, th.cpuBox, [(st.hostName(), titleSt())], false)
    st.footer(s, p.footerY, s.w)
    paintTheme(s)
}

/// Under 6 rows: no boxes, one line each for CPU, GPUs, RAM, as many as fit.
private func drawTicker(_ st: TState, _ s: Screen) {
    let g = Reg(r: Rect(x: 0, y: 0, w: s.w, h: s.h))
    let dv = st.derive(st.look)
    do {
        let cl = st.cachedLabel()
        var x = g.text(s, 0, 0, st.hostName(), titleSt())
        if !cl.isEmpty { x += g.text(s, x, 0, cl, gtext()) }
        let pw = st.power(st.look)
        let pws = pw.total.map { "↯\(wattsStr($0)) " } ?? ""
        let right = "\(pws)▼\(dv.rx.map(mbps) ?? "-") ▲\(dv.tx.map(mbps) ?? "-")"
        if x + 2 + ulen(right) <= s.w { g.textR(s, s.w, 0, right, .plain) }
    }
    var y = 1
    if y < s.h {
        cpuLine(st, s, g.sub(0, y, s.w, 1))
        y += 1
    }
    let rows = gpuRows(st)
    if y < s.h, let ram = dv.ram {
        let tot = st.dir.get("mem.total") ?? 0
        let right = "\(mib(tot * ram / 100))/\(mib(tot))"
        meterLine(s, g.sub(0, y, s.w, 1), "RAM", dv.ram, .none, 100, right)
        y += 1
    }
    for r in rows {
        if y >= s.h { break }
        gpuLine(st, s, g.sub(0, y, s.w, 1), r)
        y += 1
    }
    if y < s.h && !st.status.isEmpty { g.text(s, 0, y, st.status, warnSt()) }
    paintTheme(s)
}

/// "LBL ■■■■■■ 31% ⣀⣤⣶ right": meter, % and an optional history.
private func meterLine(_ s: Screen, _ g: Reg, _ label: String, _ pct: Double?, _ hist: BSrc, _ top: Double, _ right: String) {
    let w = g.r.w
    g.text(s, 0, 0, label, .bold_)
    let lw = ulen(label) + 1
    let rw = ulen(right)
    let room = Swift.max(0, w - (lw + 5 + 1 + rw))
    let spark = !hist.isNone && room >= 20 ? room / 3 : 0
    let mw = Swift.max(0, room - (spark > 0 ? spark + 1 : 0))
    if mw > 0 { g.meterG(s, lw, 0, mw, pct, th.used) }
    let pt = pct.map { zf($0, 0) + "%" } ?? "n/a"
    g.textR(s, lw + mw + 5, 0, pt, pctStyle(pct))
    if spark > 0 {
        g.graphAt(s, lw + mw + 6, 0, spark, 1, hist, GOpts(top: top, color: .value, grad: th.used, baseline: th.inactiveFg))
    }
    g.textR(s, w, 0, right, .plain)
}

// ---------------------------------------------------------------- power

private func powerBox(_ st: TState, _ s: Screen, _ r: Rect, _ pw: Power) {
    let inr = boxR(s, r, pwrBoxInk(), "power")
    if inr.r.w < 12 || inr.r.h < 1 { return }
    let d = st.dir
    var x = inr.text(s, 0, 0, "↯ ", warnSt())
    if let tot = pw.total {
        x += inr.text(s, x, 0, wattsStr(tot), .bold_)
        x += inr.text(s, x, 0, " total · \(pw.label)", .plain)
    } else {
        x += inr.text(s, x, 0, "total n/a", .plain)
    }
    if let b = d.get("batt") {
        let e = "batt \(zf(b, 0))%\((d.get("ac") ?? 0) > 0 ? " AC" : "")"
        if x + 2 + ulen(e) <= inr.r.w { inr.textR(s, inr.r.w, 0, e, .plain) }
    }
    let price = st.info.num("price_per_kwh")
    let hasCost = price != nil && (st.zoomed || pw.total != nil)
    let hasNote = !pw.note.isEmpty
    let tail = (hasCost ? 1 : 0) + (hasNote ? 1 : 0)
    let partsRows = Swift.min(pw.parts.count, Swift.max(0, inr.r.h - (1 + tail)))
    let gh = Swift.max(0, inr.r.h - (1 + partsRows + tail))
    var y = 1
    if gh > 0 {
        let src = pick(st, st.hWatts, st.z.watts)
        var limits = 0.0
        for p in pw.parts { if let l = p.limit { limits += l } }
        let top = niceTop(Swift.max(Swift.max(Double(src.max(2 * inr.r.w)), limits), 1))
        inr.graphAt(s, 0, y, inr.r.w, gh, src, GOpts(top: top, grad: th.cpu))
        if inr.r.w > 10 { inr.text(s, 0, y, wattsStr(top), .plain) }
        y += gh
    }
    var reference = pw.total ?? 1
    var lw = 4
    for pt in pw.parts {
        reference = Swift.max(reference, pt.w ?? 0)
        lw = Swift.max(lw, pt.label.utf8.count)
    }
    for pt in pw.parts.prefix(partsRows) {
        let g = inr.sub(0, y, inr.r.w, 1)
        y += 1
        g.text(s, 0, 0, pt.label, .bold_)
        guard let w = pt.w else {
            g.textR(s, g.r.w, 0, "n/a", .plain)
            continue
        }
        let share: String
        if let l = pt.limit {
            share = "\(wattsStr(w)) of \(zf(l, 0))W"
        } else if pw.total != nil {
            share = "\(wattsStr(w)) \(zfw(100 * w / reference, 3, 0))%"
        } else {
            share = wattsStr(w)
        }
        let rw = ulen(share)
        if g.r.w > lw + 1 + rw + 2 { g.meterAt(s, lw + 1, 0, g.r.w - lw - 1 - rw - 1, 100 * w / (pt.limit ?? reference)) }
        g.textR(s, g.r.w, 0, share, .plain)
    }
    if hasCost && y < inr.r.h {
        let pr = price ?? 0
        let cur = st.info.get("currency") ?? "$"
        let line: String
        if st.zoomed {
            let kwh = st.z.kwh
            line = "\(st.mode.name) window: \(zf(kwh, 2)) kWh = \(cur)\(zf(kwh * pr, 2)) (\(cur)\(zf(pr, 2))/kWh)"
        } else {
            line = st.costLine(pw, pw.total ?? 0, pr, cur)
        }
        inr.text(s, 0, y, line, .plain)
        y += 1
    }
    if hasNote && y < inr.r.h { inr.text(s, 0, y, pw.note, .plain) }
}

/// "E 36% P 27% · max c2 57% · 3 of 12 ≥90%".
private func coreSummary(_ st: TState, _ nc: Int) -> String {
    if nc == 0 { return "" }
    let d = st.dir
    var top = 0, topv = -1.0, hot = 0
    for i in 0..<nc {
        let v = d.get("c.\(i)") ?? 0
        if v > topv {
            topv = v
            top = i
        }
        if v >= 90 { hot += 1 }
    }
    var ep = ""
    if let e = d.get("cpu.e"), let p = d.get("cpu.p") { ep = "E \(zf(e, 0))% P \(zf(p, 0))% · " }
    let hots = hot > 0 ? " · \(hot) of \(nc) ≥90%" : ""
    return "\(ep)max c\(top) \(zf(topv, 0))%\(hots)"
}

private func countCores(_ st: TState) -> Int {
    var n = 0
    while n < 512 && st.dir.has("c.\(n)") { n += 1 }
    return n
}

private func cpuWatts(_ st: TState) -> Double? {
    let d = st.dir
    if let x = d.get("p.pkg") { return x }
    if let x = d.get("p.apu.cpu") { return x }
    if d.get("p.sys") != nil || d.get("p.gpu") != nil { return d.get("p.cpu") }
    return nil
}

struct GpuRow {
    var label: String
    var prefix: String
    var util, used, total, temp, watts: Double?
    var gi: Int
    var kind: GpuKind
}

private func gpuRows(_ st: TState) -> [GpuRow] {
    let d = st.dir
    let gs = st.gpus()
    let ng = gs.count
    return gs.enumerated().map { gi, g in
        let pre = g.prefix
        func k(_ suf: String) -> Double? { d.get("\(pre).\(suf)") }
        var used, total, temp, watts: Double?
        switch g.kind {
        case .nvidia: (used, total, temp, watts) = (k("mem"), k("memt"), k("t"), k("pw"))
        case .amd: (used, total, temp, watts) = (k("vram"), k("vramt"), d.get("t.agpu") ?? k("t"), d.get("p.apu.gfx") ?? k("pw"))
        case .apple: (used, total, temp, watts) = (k("mem"), k("memt"), k("t"), d.get("p.gpu"))
        }
        return GpuRow(label: ng > 1 ? "GPU\(gi)" : "GPU", prefix: pre, util: k("u"), used: used, total: total, temp: temp, watts: watts, gi: gi, kind: g.kind)
    }
}

private func cpuBox(_ st: TState, _ s: Screen, _ r: Rect, _ narrow: Bool) {
    let d = st.dir
    let col = th.cpuBox
    let inr = boxR(s, r, col, "cpu")
    if inr.r.w == 0 || inr.r.h == 0 { return }
    do {
        let hx = 9
        let cl = st.cachedLabel()
        let host = st.hostName()
        let hostW = tagWidth([(host, .plain), (cl, .plain)])
        var x = hx + Swift.min(hostW, 6)
        let zl = st.zoomed ? "zoom \(st.mode.name)" : "\(st.intervalS)s"
        var end = r.w - 1
        end = Swift.max(0, end - tagR(s, r, end, 0, col, [(zl, titleSt())], false))
        if gBOpts.battery, let b = d.get("batt") {
            let charging = (d.get("ac") ?? 0) > 0
            let sym = b >= 99.5 && charging ? "■" : charging ? "▲" : "▼"
            let btShort = "BAT\(sym) \(zf(b, 0))%"
            let bt = btShort + " "
            let mw = 10
            let full = tagWidth([(bt, .plain)]) + mw
            let short = tagWidth([(btShort, .plain)])
            if end > x + full + 1 {
                let bx = end - full
                tag(s, r, bx, 0, col, [(bt, titleSt())], false)
                let mx = bx + 1 + ulen(bt)
                Reg(r: r).put(s, mx + mw, 0, "┌", inkSt(col))
                drawMeter(s, r.x + mx, r.y, mw, b, MeterOpts(grad: th.cpu, empty: th.meterBg, reverse: true))
                end = bx
            } else if end > x + short + 1 {
                end = Swift.max(0, end - tagR(s, r, end, 0, col, [(btShort, titleSt())], false))
            } else {
                let tiny = "\(sym)\(zf(b, 0))%"
                if end > x + ulen(tiny) + 3 { end = Swift.max(0, end - tagR(s, r, end, 0, col, [(tiny, titleSt())], false)) }
            }
        }
        if let w = st.power(st.look).total {
            let tx = "↯" + wattsStr(w)
            if end > hx + hostW + ulen(tx) + 3 { end = Swift.max(0, end - tagR(s, r, end, 0, col, [(tx, warnSt())], false)) }
        }
        do {
            let room = Swift.max(0, end - (hx + 1))
            x = hx
            if hostW <= room {
                x += tag(s, r, hx, 0, col, [(host, titleSt()), (cl, gtext())], false)
            } else if room >= 5 {
                x += tag(s, r, hx, 0, col, [(cut(host, room - 2), titleSt())], false)
            }
        }
        let clock = st.clock()
        let cw = ulen(clock) + 2
        let cx = Swift.max(0, r.w - cw) / 2
        if cx > x + 1 && cx + cw + 1 < end { tag(s, r, cx, 0, col, [(clock, titleSt())], false) }
    }
    if st.zoomed && !gBare {
        let zl = "\(fmtLocal(st.z.start).dropFirst(5)) → \(fmtLocal(st.z.end).dropFirst(5)) (\(st.z.tier))"
        tag(s, r, 2, r.h - 1, col, [(zl, warnSt())], true)
    }
    let nc = countCores(st)
    let gr = gpuRows(st)
    let ng = gr.count
    let hasLoad = d.has("load1")

    if narrow {
        let w = inr.r.w
        let numRows = coreNumberRows(st, nc, w)
        let nd = gr.filter { hasDetail(st, $0) }.count
        let ndet = nd > 0 && inr.r.h >= 1 + numRows + ng + nd + (hasLoad ? 1 : 0) + 4 ? 1 : 0
        var lines = 1 + numRows + ng + ndet * nd + (hasLoad ? 1 : 0)
        let summaryOn = nc > 0 && inr.r.h >= lines + 4
        if summaryOn { lines += 1 }
        let gh = inr.r.h > lines + 1 ? inr.r.h - lines : 1
        cpuGraph(st, s, inr.sub(0, 0, w, gh), ng)
        var y = gh
        if y < inr.r.h {
            cpuLine(st, s, inr.sub(0, y, w, 1))
            y += 1
        }
        if y < inr.r.h { y += coreNumbersB(st, s, inr.sub(0, y, w, inr.r.h - y), nc) }
        if summaryOn && y < inr.r.h {
            inr.text(s, 0, y, coreSummary(st, nc), gtext())
            y += 1
        }
        for g in gr {
            if y >= inr.r.h { break }
            gpuLine(st, s, inr.sub(0, y, w, 1), g)
            y += 1
            if ndet == 1 && y < inr.r.h && gpuDetail(st, s, inr.sub(0, y, w, 1), g) { y += 1 }
        }
        if hasLoad && y < inr.r.h { loadLine(st, s, inr.sub(0, y, w, 1), false) }
        return
    }

    let lw = Swift.max(ulen("C\(Swift.max(nc - 1, 0))"), 3)
    let baseRows = 1 + ng + (hasLoad ? 1 : 0)
    let ndetRows = gr.filter { hasDetail(st, $0) }.count
    let det = ndetRows > 0 && inr.r.h >= 2 + baseRows + ndetRows + (nc + 1) / 2 ? 1 : 0
    let fixedRows = baseRows + det * ndetRows
    let availRows = Swift.max(0, inr.r.h - (2 + fixedRows))
    var cols = nc >= 4 ? 2 : 1
    while availRows > 0 && cols * availRows < nc { cols += 1 }
    let coreRows = nc == 0 ? 0 : Swift.min(availRows, (nc + cols - 1) / cols)
    let tempOn = gBOpts.coretemp && d.has("t.c.0")
    let maxPanel = inr.r.w * 48 / 100
    let tempW = tempOn ? 1 + 5 + 6 : 0
    var gw0 = tempOn ? 10 : 16
    var panelW = 0
    while true {
        let ew = lw + 1 + gw0 + 5 + tempW
        panelW = cols * ew + (cols - 1) + 2
        if panelW <= maxPanel || gw0 == 0 { break }
        gw0 -= 1
    }
    panelW = Swift.min(maxPanel, Swift.max(panelW, 44))
    let ew = Swift.max(0, (panelW - 2 - (cols - 1)) / cols)
    let gw = Swift.max(0, ew - (lw + 1 + 5 + tempW))
    let panelH = Swift.min(inr.r.h, 2 + coreRows + fixedRows)
    let graphW = inr.r.w - panelW
    cpuGraph(st, s, inr.sub(0, 0, graphW, inr.r.h), ng)
    let pr = Rect(x: inr.r.x + graphW, y: inr.r.y + (inr.r.h - panelH) / 2, w: panelW, h: panelH)
    frame(s, pr, th.divLine)
    let pin = Reg(r: pr).sub(1, 1, Swift.max(0, pr.w - 2), Swift.max(0, pr.h - 2))
    do {
        let model = st.cpuModel()
        var freq = ""
        if gBOpts.cpuFreq, let m = d.get("cpu.mhz") { freq = m >= 1000 ? "\(zf(m / 1000, 1)) GHz" : "\(zf(m, 0)) MHz" }
        let fw = freq.isEmpty ? 0 : ulen(freq) + 3
        tag(s, pr, 2, 0, th.divLine, [(cut(model, pr.w - (fw + 6)), titleSt())], false)
        if !freq.isEmpty { tagR(s, pr, pr.w - 1, 0, th.divLine, [(freq, titleSt())], false) }
        let sum = coreSummary(st, nc)
        if !sum.isEmpty && pr.h > 2 { tag(s, pr, 2, pr.h - 1, th.divLine, [(sum, gtext())], true) }
    }
    if pin.r.w == 0 || pin.r.h == 0 { return }
    var y = 0
    cpuLine(st, s, pin.sub(0, y, pin.r.w, 1))
    y += 1
    if coreRows > 0 {
        for i in 0..<nc {
            let c = i / coreRows, row = i % coreRows
            if c >= cols || y + row >= pin.r.h { continue }
            let x0 = c * (ew + 1)
            if c > 0 { pin.put(s, x0 - 1, y + row, "│", divSt()) }
            coreEntry(st, s, pin.sub(x0, y + row, ew, 1), i, lw, gw, tempOn)
        }
    }
    y += coreRows
    if hasLoad && y < pin.r.h {
        loadLine(st, s, pin.sub(0, y, pin.r.w, 1), true)
        y += 1
    }
    for g in gr {
        if y >= pin.r.h { break }
        gpuLine(st, s, pin.sub(0, y, pin.r.w, 1), g)
        y += 1
        if det == 1 && y < pin.r.h && gpuDetail(st, s, pin.sub(0, y, pin.r.w, 1), g) { y += 1 }
    }
}

private func hasDetail(_ st: TState, _ row: GpuRow) -> Bool {
    let d = st.dir
    func has(_ suf: String) -> Bool { d.has("\(row.prefix).\(suf)") }
    switch row.kind {
    case .nvidia: return has("sm") || has("pl")
    case .amd: return has("gttt") || has("pl")
    case .apple: return has("pl")
    }
}

private func gpuDetail(_ st: TState, _ s: Screen, _ g: Reg, _ row: GpuRow) -> Bool {
    let d = st.dir
    func k(_ suf: String) -> Double? { d.get("\(row.prefix).\(suf)") }
    var parts: [String] = []
    var warn = false
    if row.kind == .nvidia, let clk = k("sm") {
        let thr = k("thr").map { UInt32(truncatingIfNeeded: Swift.min(sat64(Swift.max($0, 0)), Int64(UInt32.max))) } ?? 0
        let why = (thr & 0x20 != 0 || thr & 0x40 != 0) ? " · thermal throttle" : thr & 0x4 != 0 ? " · power cap" : ""
        if !why.isEmpty { warn = true }
        parts.append("\(zf(clk, 0)) MHz\(why)")
    }
    if let w = row.watts, let l = k("pl"), l > 0 {
        parts.append("\(wattsStr(w)) of \(zf(l, 0))W (\(zf(100 * w / l, 0))%)")
    }
    if row.kind == .amd, let u = k("gtt"), let tt = k("gttt"), tt > 0 {
        parts.append("shared \(mib(u))/\(mib(tt))")
    }
    if parts.isEmpty { return false }
    var x = 4
    for (i, p) in parts.enumerated() {
        let sep = i > 0 ? 3 : 0
        if x + sep + ulen(p) > g.r.w { break }
        if i > 0 { x += g.text(s, x, 0, " · ", gtext()) }
        x += g.text(s, x, 0, p, warn && i == 0 ? warnSt() : gtext())
    }
    return true
}

private func cpuGraph(_ st: TState, _ s: Screen, _ g: Reg, _ ng: Int) {
    let w = g.r.w, h = g.r.h
    if w == 0 || h == 0 { return }
    cpuGraphBody(st, s, g, ng)
    if gBOpts.uptime, let boot = st.info.num("boot") {
        let nowT = st.lastT > 0 ? st.lastT : now()
        let (dt, o) = nowT.subtractingReportingOverflow(sat64(boot))
        let u = " " + uptimeStr(o ? (sat64(boot) < 0 ? Int64.max : Int64.min) : dt)
        if h >= 3 && w > ulen(u) + 2 { g.text(s, 0, h - 1, u, gtext()) }
    }
}

private func cpuGraphBody(_ st: TState, _ s: Screen, _ g: Reg, _ ng: Int) {
    let w = g.r.w, h = g.r.h
    let cpuSrc = pick(st, st.hCpu, st.z.cpu)
    let o = GOpts(grad: th.cpu)
    let lowerDir: GDir = gBOpts.invertLower ? .down : .up
    if gBOpts.singleGraph || h < 4 {
        g.graphAt(s, 0, 0, w, h, cpuSrc, o)
        return
    }
    let ms = MaxSrc(srcs: (0..<Swift.min(ng, TMAX_GPUS)).map { pick(st, st.hGpu[$0], st.z.gpu[$0]) })
    if !ms.srcs.isEmpty {
        let up = (h - 1) / 2
        let dn = h - 1 - up
        g.graphAt(s, 0, 0, w, up, cpuSrc, o)
        for x in 0..<w { g.put(s, x, up, "─", divSt()) }
        let lbl = "total ▲▼ gpu-totals"
        let lx = Swift.max(0, w - ulen(lbl)) / 2
        if w > ulen(lbl) + 2 { g.text(s, lx, up, lbl, gtext()) }
        var o2 = o
        o2.dir = lowerDir
        g.graphAt(s, 0, up + 1, w, dn, ms, o2)
        return
    }
    let up = (h + 1) / 2
    g.graphAt(s, 0, 0, w, up, cpuSrc, o)
    var o2 = o
    o2.dir = lowerDir
    g.graphAt(s, 0, up, w, h - up, cpuSrc, o2)
}

private func sparkOpts(_ grad: Grad) -> GOpts { GOpts(color: .value, grad: grad, baseline: th.inactiveFg) }

/// "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W".
private func cpuLine(_ st: TState, _ s: Screen, _ g: Reg) {
    let d = st.dir
    let w = g.r.w
    let cpu = d.get("cpu")
    let temp = d.get("t.cpu")
    let ttxt = temp.map { zf($0, 0) + "°C" } ?? ""
    let watts = cpuWatts(st).map(wattsStr) ?? ""
    var right = 5
    if !ttxt.isEmpty { right += 1 + ulen(ttxt) }
    if !watts.isEmpty { right += 1 + ulen(watts) }
    let spark = temp != nil && w >= 4 + right + 16 ? 5 : 0
    let mw = Swift.max(0, w - (4 + right + (spark > 0 ? spark + 1 : 0)))
    g.text(s, 0, 0, "CPU", .bold_)
    if mw > 0 { g.meterAt(s, 4, 0, mw, cpu) }
    var x = 4 + mw
    g.textR(s, x + 5, 0, cpu.map { zf($0, 0) + "%" } ?? "", pctStyle(cpu))
    x += 5
    if spark > 0 {
        g.graphAt(s, x + 1, 0, spark, 1, track(st, "t.cpu"), sparkOpts(th.temp))
        x += spark + 1
    }
    if let c = temp {
        x += 1
        x += g.text(s, x, 0, ttxt, tempStyle(c))
    }
    if !watts.isEmpty && x + 1 + ulen(watts) <= w { g.text(s, x + 1, 0, watts, .plain) }
}

/// "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C"
private func coreEntry(_ st: TState, _ s: Screen, _ g: Reg, _ i: Int, _ lw: Int, _ gw: Int, _ tempOn: Bool) {
    g.text(s, 0, 0, "C\(i)", .bold_)
    var x = lw + 1
    let name = "c.\(i)"
    if gw > 0 {
        g.graphAt(s, x, 0, gw, 1, track(st, name), sparkOpts(th.cpu))
        x += gw
    }
    let v = st.dir.get(name)
    g.textR(s, x + 5, 0, v.map { zf($0, 0) + "%" } ?? "", pctStyle(v))
    x += 5
    if tempOn {
        let tname = "t.c.\(i)"
        if x + 6 <= g.r.w { g.graphAt(s, x + 1, 0, 5, 1, track(st, tname), sparkOpts(th.temp)) }
        x += 6
        if let c = st.dir.get(tname) { g.textR(s, Swift.min(g.r.w, x + 6), 0, zf(c, 0) + "°C", tempStyle(c)) }
    }
}

private func eBreak(_ st: TState) -> Int? { st.info.num("cores.e").map { satInt(Swift.max($0, 0)) } }

private func coreNumberRows(_ st: TState, _ nc: Int, _ w: Int) -> Int {
    if nc == 0 { return 0 }
    let brk = eBreak(st)
    var rows = 1, x = 0
    for i in 0..<nc {
        let v = st.dir.get("c.\(i)") ?? 0
        let len = v >= 99.5 ? 3 : v >= 9.5 ? 2 : 1
        let need = (x > 0 ? 1 : 0) + (brk == i && i > 0 ? 2 : 0) + len
        if x > 0 && x + need > w {
            rows += 1
            x = 0
        }
        x += need
    }
    return rows
}

private func coreNumbersB(_ st: TState, _ s: Screen, _ g: Reg, _ nc: Int) -> Int {
    if nc == 0 { return 0 }
    let brk = eBreak(st)
    var x = 0, y = 0
    for i in 0..<nc {
        let v = st.dir.get("c.\(i)")
        let c = v ?? 0
        let txt = zf(c.isNaN ? 0 : Swift.min(Swift.max(c, 0), 100), 0)
        let sep = brk == i && i > 0
        let need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + txt.utf8.count
        if x > 0 && x + need > g.r.w {
            y += 1
            x = 0
        }
        if y >= g.r.h { return y }
        if x > 0 { x += 1 }
        if sep {
            g.put(s, x, y, "│", .plain)
            x += 2
        }
        x += g.text(s, x, y, txt, pctStyle(v))
    }
    return y + 1
}

/// "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W".
private func gpuLine(_ st: TState, _ s: Screen, _ g: Reg, _ row: GpuRow) {
    let w = g.r.w
    var mem = ""
    if let u = row.used, let tt = row.total { mem = "\(mib(u))/\(mib(tt))" }
    let temp = row.temp.map { zf($0, 0) + "°C" } ?? ""
    let watts = row.watts.map(wattsStr) ?? ""
    let lw = Swift.max(ulen(row.label) + 1, 4)
    var lens = [6, ulen(mem), 6, ulen(temp), ulen(watts)]
    if mem.isEmpty { lens[1] = 0 }
    if row.temp == nil { lens[2] = 0 }
    var right = 5
    for l in lens where l > 0 { right += 1 + l }
    var k = lens.count
    while k > 0 && lw + 8 + right > w {
        k -= 1
        if lens[k] > 0 { right -= 1 + lens[k] }
        lens[k] = 0
    }
    let mw = Swift.max(0, w - (lw + right))
    g.text(s, 0, 0, row.label, .bold_)
    if mw > 0 { g.meterAt(s, lw, 0, mw, row.util) }
    var x = lw + mw
    g.textR(s, x + 5, 0, row.util.map { zf($0, 0) + "%" } ?? "", pctStyle(row.util))
    x += 5
    if lens[0] > 0 {
        g.graphAt(s, x + 1, 0, 5, 1, pick(st, st.hGpu[row.gi], st.z.gpu[row.gi]), sparkOpts(th.cpu))
        x += 6
    }
    if lens[1] > 0 {
        x += 1
        x += g.text(s, x, 0, mem, .plain)
    }
    if lens[2] > 0 {
        g.graphAt(s, x + 1, 0, 5, 1, track(st, "\(row.prefix).t"), sparkOpts(th.temp))
        x += 6
    }
    if lens[3] > 0 {
        x += 1
        x += g.text(s, x, 0, temp, tempStyle(row.temp ?? 0))
    }
    if lens[4] > 0 {
        x += 1
        g.text(s, x, 0, watts, .plain)
    }
}

/// "Load avg: 9.32 9.42 9.36".
private func loadLine(_ st: TState, _ s: Screen, _ g: Reg, _ right: Bool) {
    let d = st.dir
    guard let l1 = d.get("load1") else { return }
    let txt = d.get("load5").map { "\(zf(l1, 2)) \(zf($0, 2)) \(zf(d.get("load15") ?? 0, 2))" } ?? zf(l1, 2)
    let nc = st.info.num("cores") ?? 1
    let x0 = right ? Swift.max(0, g.r.w - (10 + ulen(txt))) : 0
    let x = x0 + g.text(s, x0, 0, "Load avg: ", .plain)
    g.text(s, x, 0, txt, pctStyle(100 * l1 / Swift.max(nc, 1)))
}

// ---------------------------------------------------------------- memory

func memInks() -> [Ink] {
    [th.used.e, th.available.e, blend(th.used.e, th.cached.e), th.cached.m]
}

private let MEM_NAMES_MAC = ["app", "wired", "comp", "cache"]
private let MEM_NAMES_LINUX = ["used", "kernel", "zram", "cache"]

private func memBox(_ st: TState, _ s: Screen, _ r: Rect) {
    let d = st.dir
    let inr = boxR(s, r, th.memBox, "mem")
    if inr.r.w < 8 || inr.r.h == 0 { return }
    if let pm = d.get("psi.mem"), pm >= 1, !gBare {
        borderText(s, r, 2, r.h - 1, " memory pressure \(zf(pm, 0))% stalled · io \(zf(d.get("psi.io") ?? 0, 0))% ", warnSt())
    }
    guard let total = d.get("mem.total") else {
        inr.text(s, 0, 0, "no memory data", .plain)
        return
    }
    if st.memSplit { return memSplitBox(st, s, inr, total) }
    let inks = memInks()
    let compName: String? = d.has("mem.comp") ? "mem.comp" : d.has("zram.mem") ? "zram.mem" : nil
    var v: [Double] = [d.get("mem.app") ?? 0, d.get("mem.wired") ?? 0, compName.flatMap { d.get($0) } ?? 0, 0]
    let free = d.get("mem.free") ?? 0
    let rest = Swift.max(total - v[0] - v[1] - v[2] - free, 0)
    v[3] = Swift.min(d.get("mem.cache") ?? rest, rest)
    let used = v[0] + v[1] + v[2]
    let pct = 100 * used / Swift.max(total, 1)
    let full = "\(mib(used))/\(mib(total))"
    let right = inr.r.w > 4 + 6 + 5 + ulen(full) ? full : mib(used)
    inr.text(s, 0, 0, "RAM", .bold_)
    let bw = Swift.max(0, inr.r.w - (4 + 5 + ulen(right) + 1))
    if bw > 0 {
        var acc = 0.0, drawn = 0
        for k in 0..<4 {
            if k == 2 && compName == nil { continue }
            acc += v[k]
            let f = acc / total
            let upto = f.isNaN ? 0 : satInt((Swift.min(Swift.max(f, 0), 1) * Double(bw)).rounded())
            while drawn < upto {
                inr.put(s, 4 + drawn, 0, "■", inkSt(inks[k]))
                drawn += 1
            }
        }
        while drawn < bw {
            inr.put(s, 4 + drawn, 0, "■", inkSt(th.meterBg))
            drawn += 1
        }
    }
    inr.textR(s, 4 + bw + 5, 0, zf(pct, 0) + "%", pctStyle(pct))
    inr.textR(s, inr.r.w, 0, right, .plain)
    if inr.r.h < 2 { return }
    var x = 0, ly = 1
    let linux = st.info.isLinux
    let names = linux ? MEM_NAMES_LINUX : MEM_NAMES_MAC
    let avail = d.get("mem.avail")
    for k in 0..<6 {
        if k == 2 && compName == nil { continue }
        if k == 5 && (!linux || avail == nil) { continue }
        let txt = k < 4 ? "\(names[k]) \(mib(v[k]))" : k == 4 ? "free \(mib(free))" : "avail \(mib(avail ?? 0))"
        let tst: Style = k < 4 ? .plain : inkSt(th.free.m)
        let need = ulen(txt) + (k < 4 ? 1 : 0)
        if x > 0 && x + need > inr.r.w {
            if ly + 1 >= Swift.max(0, inr.r.h - 1) { break }
            ly += 1
            x = 0
        }
        if k < 4 { x += inr.text(s, x, ly, "■", inkSt(inks[k])) }
        x += inr.text(s, x, ly, txt, tst) + 1
    }
    if inr.r.h < ly + 2 { return }
    let srcs = [track(st, "mem.app"), track(st, "mem.wired"), compName.map { track(st, $0) } ?? .none, track(st, "mem.cache")]
    stackedGraph(s, inr.sub(0, ly + 1, inr.r.w, inr.r.h - ly - 1), srcs, inks, total)
}

/// Braille stacked area chart; a cell takes the colour of the segment
/// covering most of its dots.
private func stackedGraph(_ s: Screen, _ g: Reg, _ srcs: [BSrc], _ inks: [Ink], _ top: Double) {
    let w = g.r.w, h = g.r.h
    if w == 0 || h == 0 || !(top > 0) { return }
    let n = 2 * w
    let dots = Double(h * 4)
    let ns = srcs.count
    var cum = [[Int]](repeating: [Int](repeating: 0, count: 5), count: 2)
    for cx in 0..<w {
        for sub in 0..<2 {
            var acc = 0.0
            cum[sub][0] = 0
            for (k, src) in srcs.enumerated() {
                acc += Double(src.at(n, 2 * cx + sub) ?? 0)
                let f = acc / top
                cum[sub][k + 1] = f.isNaN ? 0 : satInt((Swift.min(Swift.max(f, 0), 1) * dots).rounded())
            }
        }
        for row in 0..<h {
            let base = (h - 1 - row) * 4
            let fl = Swift.min(Swift.max(cum[0][ns] - base, 0), 4)
            let fr = Swift.min(Swift.max(cum[1][ns] - base, 0), 4)
            if fl == 0 && fr == 0 {
                g.put(s, cx, row, " ", .plain)
                continue
            }
            var best = 0, bestN = 0
            for k in 0..<ns {
                var cnt = 0
                for sub in 0..<2 {
                    let lo = Swift.max(cum[sub][k], base)
                    let hi = Swift.min(cum[sub][k + 1], base + 4)
                    cnt += Swift.max(0, hi - lo)
                }
                if cnt > bestN {
                    bestN = cnt
                    best = k
                }
            }
            g.put(s, cx, row, brailleCell(fl, fr, .up), inkSt(inks[best]))
        }
    }
}

private func memGrad(_ series: String) -> Grad {
    if series.hasSuffix(".avail") { return th.available }
    if series.hasSuffix(".cache") { return th.cached }
    if series.hasSuffix(".free") { return th.free }
    return th.used
}

/// mem_graphs = "split": one labelled history per kind.
private func memSplitBox(_ st: TState, _ s: Screen, _ inr: Reg, _ total: Double) {
    let d = st.dir
    let mac = st.info.get("os") == "macos"
    let items: [(String, String)] = mac
        ? [("App", "mem.app"), ("Wired", "mem.wired"), ("Compressed", "mem.comp"), ("Cached", "mem.cache"), ("Free", "mem.free")]
        : [("Used", "mem.app"), ("Kernel", "mem.wired"), ("Zram", "zram.mem"), ("Cached", "mem.cache"), ("Free", "mem.free"), ("Available", "mem.avail")]
    inr.text(s, 0, 0, "Total:", .bold_)
    inr.textR(s, inr.r.w, 0, mib(total), .bold_)
    let rows = inr.r.h - 1
    let per = rows / items.count
    for (i, (label, series)) in items.enumerated() {
        let v = d.get(series)
        let pct = v.map { 100 * $0 / Swift.max(total, 1) }
        let val = v.map(mib) ?? "-"
        let ptxt = pct.map { zf($0, 0) + "%" } ?? ""
        let src = track(st, series)
        if per >= 2 {
            let y = 1 + i * per
            let x = inr.text(s, 0, y, "\(label):", .plain)
            inr.textR(s, Swift.max(x + 5, 16), y, ptxt, pctStyle(pct))
            inr.textR(s, inr.r.w, y, val, .plain)
            inr.graphAt(s, 0, y + 1, inr.r.w, per - 1, src, GOpts(top: total, grad: memGrad(series)))
        } else {
            let y = 1 + i
            if y >= inr.r.h { break }
            let lw = inr.r.w >= 30 ? 12 : 6
            inr.text(s, 0, y, "\(cut(label, lw - 1)):", .plain)
            inr.textR(s, lw + 4, y, ptxt, pctStyle(pct))
            let vw = ulen(val)
            let gx = lw + 5
            if inr.r.w > gx + vw + 2 {
                inr.graphAt(s, gx, y, inr.r.w - gx - vw - 1, 1, src, GOpts(top: total, color: .value, grad: memGrad(series)))
            }
            inr.textR(s, inr.r.w, y, val, .plain)
        }
    }
}

// ---------------------------------------------------------------- disks

private enum DiskKind { case fs, swap, bare }

private struct DiskEnt {
    var label: String
    var kind: DiskKind
    var size = 0.0, used = 0.0
    var ms = MaxSrc()
    var hasIo = false
    var rd = 0.0, wr = 0.0
    var util: Double? = nil

    init(_ label: String, _ kind: DiskKind) {
        self.label = label
        self.kind = kind
    }

    func rows(_ m: Int) -> Int {
        switch kind {
        case .fs: return m
        case .swap: return m == 4 ? 3 : m >= 2 ? 2 : 1
        case .bare: return m >= 2 ? 2 : 1
        }
    }
}

private func devList(_ st: TState, _ label: String) -> String? { st.info.get2("fs.", "\(label).dev") }

/// The middle of `s` without `pre` and `suf` (bytes), or nil.
func strip(_ s: String, _ pre: String, _ suf: String) -> String? {
    let u = s.utf8
    guard s.hasPrefix(pre), s.hasSuffix(suf), u.count >= pre.utf8.count + suf.utf8.count else { return nil }
    return String(decoding: Array(u)[pre.utf8.count..<(u.count - suf.utf8.count)], as: UTF8.self)
}

private func diskBox(_ st: TState, _ s: Screen, _ r: Rect) {
    let d = st.dir
    let inr = boxR(s, r, th.memBox, "disks")
    if inr.r.w < 12 || inr.r.h == 0 { return }
    let maxEnts = 24
    var ents: [DiskEnt] = []
    let disks = d.names.compactMap { strip($0, "d.", ".u") }
    let onlyDisk: String? = disks.count == 1 ? disks[0] : nil
    for name in d.names {
        if ents.count + 2 >= maxEnts { break }
        guard let label = strip(name, "fs.", ".size") else { continue }
        var e = DiskEnt(label, .fs)
        e.size = d.get(name) ?? 0
        e.used = d.get("fs.\(label).used") ?? 0
        for dev in (devList(st, label) ?? onlyDisk ?? "").split(separator: ",", omittingEmptySubsequences: false) {
            if dev.isEmpty { continue }
            let src = track(st, "d.\(dev).u")
            if src.isNone { continue }
            if e.ms.srcs.count < 8 { e.ms.srcs.append(src) }
            e.hasIo = true
            e.rd += d.get("d.\(dev).r") ?? 0
            e.wr += d.get("d.\(dev).w") ?? 0
        }
        ents.append(e)
    }
    let swapTotal = d.get("swap.total") ?? 0
    if gBOpts.swapDisk && swapTotal > 0 {
        var e = DiskEnt("swap", .swap)
        e.size = swapTotal
        e.used = d.get("swap.used") ?? 0
        ents.append(e)
    }
    if onlyDisk == nil {
        for dev in disks {
            if ents.count == maxEnts { break }
            let claimed = ents.contains { e in
                e.kind == .fs && (devList(st, e.label) ?? "").split(separator: ",", omittingEmptySubsequences: false).contains { $0 == dev }
            }
            if claimed { continue }
            var e = DiskEnt(dev, .bare)
            e.hasIo = true
            e.ms.srcs.append(track(st, "d.\(dev).u"))
            e.rd = d.get("d.\(dev).r") ?? 0
            e.wr = d.get("d.\(dev).w") ?? 0
            e.util = d.get("d.\(dev).u")
            ents.append(e)
        }
    }
    if ents.isEmpty {
        inr.text(s, 0, 0, "no filesystems", .plain)
        return
    }
    var mode = 4
    while mode > 1 {
        if ents.reduce(0, { $0 + $1.rows(mode) }) <= inr.r.h { break }
        mode -= 1
    }
    var y = 0
    for ei in ents.indices {
        if y >= inr.r.h { break }
        if ents[ei].kind != .swap { ents[ei].label = masked(2, "disk", ei + 1, ents[ei].label) }
        let g = inr.sub(0, y, inr.r.w, ents[ei].rows(mode))
        y += ents[ei].rows(mode)
        diskEntry(s, g, ents[ei], mode)
    }
}

private func diskEntry(_ s: Screen, _ g: Reg, _ e: DiskEnt, _ mode: Int) {
    let w = g.r.w
    let lw = Swift.min(Swift.max(ulen(e.label), 4), 12)
    let pct: Double? = e.size > 0 ? 100 * e.used / e.size : nil
    let pt = pct.map { zf($0, 0) + "%" } ?? ""
    let label = cut(e.label, lw)
    if mode == 1 {
        g.text(s, 0, 0, label, titleSt())
        if e.kind == .bare { return ioLine(s, g, lw + 1, e, true) }
        let tail = "\(mib(e.used))/\(mib(e.size))"
        let mx = lw + 1
        let room = Swift.max(0, w - (mx + 5 + ulen(tail) + 1))
        if room > 0 { g.meterG(s, mx, 0, room, pct, th.used) }
        g.textR(s, mx + room + 5, 0, pt, pctStyle(pct))
        g.textR(s, w, 0, tail, .plain)
        return
    }
    g.text(s, 0, 0, label, titleSt())
    let sizeS = e.kind == .bare ? "" : mib(e.size)
    var x = Swift.min(e.label.utf8.count, lw)
    let end = Swift.max(0, w - (ulen(sizeS) + 1))
    let rates = e.hasIo && gBOpts.ioStat ? " ▼\(human(e.rd * 1024, "")) ▲\(human(e.wr * 1024, "")) " : ""
    let rx = Swift.max(0, end - ulen(rates))
    while x < Swift.max(0, w - ulen(sizeS)) {
        g.put(s, x, 0, "─", divSt())
        x += 1
    }
    if !rates.isEmpty && rx > lw + 2 { g.text(s, rx, 0, rates, .plain) }
    if !sizeS.isEmpty { g.textR(s, w, 0, sizeS, .plain) }
    var y = 1
    if (mode >= 3 || e.kind == .bare) && e.hasIo && y < g.r.h {
        ioLine(s, g.sub(0, y, w, 1), 0, e, false)
        y += 1
    }
    if e.kind == .bare { return }
    let rowsLeft = Swift.max(0, g.r.h - y)
    let fields: [(String, Double, Grad)] = [("Used:", e.used, th.used), ("Free:", Swift.max(e.size - e.used, 0), th.free)]
    for (l, v, grad) in fields.prefix(Swift.min(rowsLeft, 2)) {
        let fp: Double? = e.size > 0 ? 100 * v / e.size : nil
        let vs = mib(v)
        g.text(s, 1, y, l, .plain)
        g.textR(s, 11, y, fp.map { zf($0, 0) + "%" } ?? "", pctStyle(fp))
        let mx = 12
        if w > mx + ulen(vs) + 2 { g.meterG(s, mx, y, w - mx - ulen(vs) - 1, fp, grad) }
        g.textR(s, w, y, vs, .plain)
        y += 1
    }
}

private func ioLine(_ s: Screen, _ g: Reg, _ x0: Int, _ e: DiskEnt, _ rates: Bool) {
    let w = g.r.w
    var tail = ""
    if rates {
        let u = e.util.map { zfw($0, 3, 0) + "%" } ?? ""
        tail = "▼\(human(e.rd * 1024, "")) ▲\(human(e.wr * 1024, "")) \(u)"
    }
    let tx = Swift.max(0, w - ulen(tail))
    if !tail.isEmpty && tx > x0 + 1 { g.textR(s, w, 0, tail, .plain) }
    g.text(s, x0 + 1, 0, "IO%", .plain)
    let gx = x0 + 5
    let gend = tail.isEmpty ? Swift.max(0, w - 1) : Swift.max(0, tx - 1)
    if gend > gx + 2 { g.graphAt(s, gx, 0, gend - gx, 1, e.ms, sparkOpts(th.cpu)) }
}

// ---------------------------------------------------------------- network

private func netBox(_ st: TState, _ s: Screen, _ r: Rect) {
    let d = st.dir
    let col = th.netBox
    let inr = boxR(s, r, col, "net")
    if inr.r.w < 10 || inr.r.h < 2 { return }
    var best = ""
    var bestTot = -1.0
    var rxTot: Double? = nil, txTot: Double? = nil
    for name in d.names {
        guard let ifn = strip(name, "n.", ".rxtot") else { continue }
        let k = st.ifaceKind(Substring(ifn))
        if k != "ether" && k != "wifi" { continue }
        let rt = d.get(name) ?? 0
        let tt = d.get("n.\(ifn).txtot") ?? 0
        rxTot = (rxTot ?? 0) + rt
        txTot = (txTot ?? 0) + tt
        if rt + tt > bestTot {
            bestTot = rt + tt
            best = ifn
        }
    }
    if best.isEmpty {
        for n in d.names {
            if let ifn = strip(n, "n.", ".rx") {
                let k = st.ifaceKind(Substring(ifn))
                if k == "ether" || k == "wifi" {
                    best = ifn
                    break
                }
            }
        }
    }
    do {
        var x = 2 + tagWidth([("net", .plain)])
        let ip = best.isEmpty || gPrivacy > 0 ? "" : st.info.get2("addr.", best) ?? ""
        x += tag(s, r, x, 0, col, [(ip, titleSt())], false)
        var end = r.w - 1
        if gPrivacy < 2 { end = Swift.max(0, end - tagR(s, r, end, 0, col, [(best, titleSt())], false)) }
        let syncSt = st.netSync ? titleSt() : inactive()
        if end > x + 8 { tagR(s, r, end, 0, col, [("s", hiSt()), ("ync", syncSt)], false) }
    }
    do {
        var tsRx: Double? = nil, tsTx: Double? = nil
        for name in d.names where name.hasPrefix("n.") && name.utf8.count >= 6 {
            let isRx = name.hasSuffix(".rx")
            if !isRx && !name.hasSuffix(".tx") { continue }
            let u = Array(name.utf8)
            if st.ifaceKind(Substring(String(decoding: u[2..<(u.count - 3)], as: UTF8.self))) != "tailscale" { continue }
            let v = (d.get(name) ?? 0) * 1024
            if isRx { tsRx = (tsRx ?? 0) + v } else { tsTx = (tsTx ?? 0) + v }
        }
        if (tsRx != nil || tsTx != nil) && !gBare {
            let tl = "\(vpnLabel()) ▼\(rateStr(tsRx ?? 0)) ▲\(rateStr(tsTx ?? 0))"
            tagR(s, r, r.w - 1, r.h - 1, col, [(tl, gtext())], true)
        }
    }
    let der = st.derive(st.look)
    let zoomed = st.zoomed
    let rxSrc = pick(st, st.hRx, st.z.rx)
    let txSrc = pick(st, st.hTx, st.z.tx)
    let ibW = 27
    let side = inr.r.w >= ibW + 20 && inr.r.h >= 6
    let infoRows = side ? 0 : Swift.min(Swift.max(0, inr.r.h - 2), 2)
    let gw = side ? inr.r.w - ibW : inr.r.w
    let ghTotal = inr.r.h - infoRows
    let upH = (ghTotal + 1) / 2
    let dnH = ghTotal - upH
    let n = 2 * gw
    let rxMax = Double(rxSrc.max(n))
    let txMax = Double(txSrc.max(n))
    var rtop = niceRate(rxMax)
    var ttop = niceRate(txMax)
    if st.netSync {
        rtop = Swift.max(rtop, ttop)
        ttop = rtop
    }
    inr.graphAt(s, 0, 0, gw, upH, rxSrc, GOpts(top: rtop, dir: .up, grad: th.download))
    inr.graphAt(s, 0, upH, gw, dnH, txSrc, GOpts(top: ttop, dir: .down, grad: th.upload))
    if gw > 8 {
        inr.text(s, 0, 0, human(rtop, ""), gtext())
        if dnH > 0 { inr.text(s, 0, ghTotal - 1, human(ttop, ""), gtext()) }
    }
    let rx = der.rx ?? 0
    let tx = der.tx ?? 0
    if side {
        let per = inr.r.h >= 10 ? 3 : inr.r.h >= 8 ? 2 : 1
        let gap = inr.r.h >= 2 * per + 3 ? 1 : 0
        let bh = 2 * per + gap + 2
        let br = Rect(x: inr.r.x + gw, y: inr.r.y + Swift.max(0, inr.r.h - bh) / 2, w: ibW, h: Swift.min(bh, inr.r.h))
        frame(s, br, th.divLine)
        tag(s, br, 2, 0, th.divLine, [("download", titleSt())], false)
        tag(s, br, 2, br.h - 1, th.divLine, [("upload", titleSt())], true)
        let g = Reg(r: br).sub(1, 1, br.w - 2, Swift.max(0, br.h - 2))
        netInfo(s, g, 0, per, "▼", th.download.e, rx, rxMax, rxTot, zoomed)
        netInfo(s, g, per + gap, per, "▲", th.upload.e, tx, txMax, txTot, zoomed)
    } else if infoRows > 0 {
        let y0 = ghTotal
        inr.text(s, 0, y0, "▼ \(rateStr(rx))  ▲ \(rateStr(tx))", .plain)
        if infoRows > 1 {
            let t2 = rxTot.map { "Total ▼ \(mib($0)) ▲ \(mib(txTot ?? 0))" } ?? "Top ▼ \(rateStr(rxMax)) ▲ \(rateStr(txMax))"
            inr.text(s, 0, y0 + 1, t2, .plain)
        }
    }
}

private func netInfo(_ s: Screen, _ g: Reg, _ y: Int, _ rows: Int, _ arrow: String, _ col: Ink, _ nowV: Double, _ top: Double, _ total: Double?, _ zoomed: Bool) {
    if rows == 0 || y >= g.r.h { return }
    g.text(s, 0, y, arrow, inkSt(col))
    g.text(s, 2, y, "\(rateStr(nowV)) (\(mbps(nowV)))", .plain)
    if rows > 1 && y + 1 < g.r.h {
        g.text(s, 0, y + 1, arrow, inkSt(col))
        g.text(s, 2, y + 1, zoomed ? "Peak:" : "Top:", .plain)
        g.textR(s, g.r.w, y + 1, rateStr(top), .plain)
    }
    if rows > 2 && y + 2 < g.r.h, let tt = total {
        g.text(s, 0, y + 2, arrow, inkSt(col))
        g.text(s, 2, y + 2, "Total:", .plain)
        g.textR(s, g.r.w, y + 2, mib(tt), .plain)
    }
}
