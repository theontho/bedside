// Braille graphs and gradient meters for the TUI. A braille cell holds 2x4
// dots, so a graph of w x h cells shows 2w samples at 4h levels. Graphs fill
// the area under the curve (up) or above it (down, for mirrored graphs) and
// colour each cell from a three-stop gradient, either by its height in the
// graph or by the value in its column.

/// A source of graph values: `at(n, i)` is sample i of the last n (0 oldest).
protocol Src {
    func at(_ n: Int, _ i: Int) -> Float?
    func max(_ n: Int) -> Float
}

extension Src {
    func max(_ n: Int) -> Float {
        var m: Float = 0
        for i in 0..<Swift.max(0, n) { if let v = at(n, i) { m = Swift.max(m, v) } }
        return m
    }
}

enum GDir { case up, down }
enum ColorBy { case height, value }

/// A three-stop colour gradient (start -> mid -> end), as in btop themes.
struct Grad: Equatable {
    var s: Ink
    var m: Ink
    var e: Ink

    /// Colour at frac (0..1), quantized to 1/200 steps.
    func at(_ frac: Double) -> Ink {
        let c = frac.isNaN ? 0 : Swift.min(Swift.max(frac, 0), 1)
        let f = (c * 200).rounded() / 200
        let (a, b, k) = f < 0.5 ? (s, m, f * 2) : (m, e, (f - 0.5) * 2)
        let (ar, ag, ab) = a.rgb8
        let (br, bg, bb) = b.rgb8
        return .rgb(mix(ar, br, k), mix(ag, bg, k), mix(ab, bb, k))
    }
}

private func mix(_ a: UInt8, _ b: UInt8, _ k: Double) -> UInt8 {
    let v = Double(a) + (Double(b) - Double(a)) * k
    return UInt8(Swift.min(Swift.max(v, 0), 255).rounded())
}

let DEFAULT_GRAD = Grad(s: .hex(0x77ca9b), m: .hex(0xcbc06c), e: .hex(0xdc4c4c))
let GRAPH_BG = Ink.hex(0x24262b)
let METER_BG = Ink.hex(0x404040)

private let UP_LEFT: [UInt32] = [6, 2, 1, 0]
private let UP_RIGHT: [UInt32] = [7, 5, 4, 3]

/// Braille cell with the bottom `l` dots of the left column and `r` of the
/// right one filled (up), or the top ones (down). l, r in 0..4.
func brailleCell(_ l: Int, _ r: Int, _ dir: GDir) -> Unicode.Scalar {
    var bits: UInt32 = 0
    for k in 0..<Swift.min(Swift.max(l, 0), 4) { bits |= 1 << (dir == .up ? UP_LEFT[k] : UP_LEFT[3 - k]) }
    for k in 0..<Swift.min(Swift.max(r, 0), 4) { bits |= 1 << (dir == .up ? UP_RIGHT[k] : UP_RIGHT[3 - k]) }
    return Unicode.Scalar(0x2800 + bits) ?? " "
}

/// Dots (0 .. 4h) for value v on a scale of `top`; any positive value shows.
func gLevel(_ v: Float?, _ top: Double, _ h: Int) -> Int {
    guard let x = v else { return 0 }
    if !(top > 0) || !(Double(x) > 0) { return 0 }
    let dots = Double(h * 4)
    let lv = satInt((Swift.min(Swift.max(Double(x) / top, 0), 1) * dots).rounded())
    return Swift.max(lv, 1)
}

struct GOpts {
    var top: Double = 100
    var dir: GDir = .up
    var color: ColorBy = .height
    var grad: Grad = DEFAULT_GRAD
    var background = false
    var baseline: Ink? = nil
}

/// Draw the last 2w samples of `src` (i = 0 oldest) into the w x h cells at (x, y).
func drawGraph(_ s: Screen, _ x: Int, _ y: Int, _ w: Int, _ h: Int, _ src: Src, _ o: GOpts) {
    if w <= 0 || h <= 0 { return }
    let n = 2 * w
    for cx in 0..<w {
        let vl = src.at(n, 2 * cx)
        let vr = src.at(n, 2 * cx + 1)
        let ll = gLevel(vl, o.top, h)
        let lr = gLevel(vr, o.top, h)
        let vmax = Swift.max(Double(vl ?? 0), Double(vr ?? 0))
        for r in 0..<h {
            let base = o.dir == .up ? (h - 1 - r) * 4 : r * 4
            let fl = Swift.min(Swift.max(ll - base, 0), 4)
            let fr = Swift.min(Swift.max(lr - base, 0), 4)
            var st = Style(bg: o.background ? GRAPH_BG : .none)
            if fl == 0 && fr == 0 {
                let baseRow = o.dir == .up ? r == h - 1 : r == 0
                if let bl = o.baseline, baseRow {
                    s.put(x + cx, y + r, brailleCell(1, 1, o.dir), .ink(bl))
                    continue
                }
                s.put(x + cx, y + r, " ", st)
                continue
            }
            let frac: Double
            switch o.color {
            case .height: frac = Double(o.dir == .up ? h - r : r + 1) / Double(h)
            case .value: frac = o.top > 0 ? vmax / o.top : 0
            }
            st.fg = o.grad.at(frac)
            s.put(x + cx, y + r, brailleCell(fl, fr, o.dir), st)
        }
    }
}

struct MeterOpts {
    var grad: Grad = DEFAULT_GRAD
    var empty: Ink = METER_BG
    var reverse = false
}

/// A one-row gradient meter of w cells for pct (0..100).
func drawMeter(_ s: Screen, _ x: Int, _ y: Int, _ w: Int, _ pct: Double?, _ o: MeterOpts) {
    guard let v = pct else {
        s.repeat(x, y, "■", w, .ink(o.empty))
        return
    }
    if w <= 0 { return }
    let fw = Double(w)
    let cv = v.isNaN ? 0 : Swift.min(Swift.max(v, 0), 100)
    let n = satInt((cv / 100 * fw).rounded())
    for i in 0..<w {
        let pos = (Double(i) + 1) / fw
        if i < n {
            s.put(x + i, y, "■", .ink(o.grad.at(o.reverse ? 1 - pos + 1 / fw : pos)))
        } else {
            s.put(x + i, y, "■", .ink(o.empty))
        }
    }
}

/// Round a positive maximum up to 1, 2 or 5 x 10^k.
func niceTop(_ mx: Double) -> Double {
    if !(mx > 0) { return 1 }
    if mx.isInfinite { return mx }
    let p = pow(10, log10(mx).rounded(.down))
    for m in [1.0, 2.0, 5.0, 10.0] where m * p >= mx * (1 - 1e-12) { return m * p }
    return 10 * p
}
