// Keyboard and mouse input for the TUI: escape sequences parsed whole (so
// F2 is not ESC, O, Q and a mouse report's coordinates are never typed),
// SGR and legacy mouse reports, and the clickable areas of a frame.

// ---------------------------------------------------------------- clicks

/// Scrolling that keys, the wheel, swipes and the "more" counts share.
enum Nav: Equatable { case up, down, pageUp, pageDown, home, end }

/// What a click does. Every target is something on screen with a key
/// equivalent: a key, a host (its number key or tab), or scrolling.
enum Act: Equatable {
    case key(UInt8)
    case host(Int)
    case nav(Nav)
    /// the process list: the wheel scrolls it; a click does nothing
    case procs
}

struct Hit {
    var x: Int, y: Int, w: Int, h: Int
    var act: Act
}

/// The clickable areas of the last frame, in screen cells. A page taller
/// than the window is drawn with `dy` rows scrolled away and `clipH` rows
/// shown: areas are moved and cut to what is on screen.
struct Hits {
    static let MAX = 320
    var items: [Hit] = []
    var dy = 0
    var clipH = Int.max

    mutating func clear() {
        items.removeAll(keepingCapacity: true)
        dy = 0
        clipH = Int.max
    }

    /// Returns whether any of it is on screen.
    @discardableResult
    mutating func add(_ x: Int, _ y: Int, _ w: Int, _ hh: Int, _ act: Act) -> Bool {
        if w <= 0 || hh <= 0 || items.count == Hits.MAX { return false }
        let top = Swift.max(y, dy)
        let (lim, o) = dy.addingReportingOverflow(clipH)
        let bot = Swift.min(y + hh, o ? Int.max : lim)
        if bot <= top { return false }
        items.append(Hit(x: x, y: top - dy, w: w, h: bot - top, act: act))
        return true
    }

    /// The topmost area at (x, y): later areas (tags in a border) are on
    /// top of earlier ones (the box).
    func at(_ x: Int, _ y: Int) -> Act? {
        for t in items.reversed() where x >= t.x && x < t.x + t.w && y >= t.y && y < t.y + t.h { return t.act }
        return nil
    }

    func has(_ a: Act) -> Bool { items.contains { $0.act == a } }
}

/// A footer hint ("b classic"); with an action it is clickable. `join`: no
/// " · " before it ("+/- zoom" is "+", "/", "-", " zoom").
struct Hint {
    var t: String
    var act: Act? = nil
    var join = false
    var st = Style.dim_
}

/// Hints joined by " · " on row y. Hints from `pin` on (scroll counts) are
/// kept in view: when the line is too long they are right-aligned and the
/// others are cut before them.
func hintLine(_ s: Screen, _ y: Int, _ w: Int, _ segs: [Hint], _ pin: Int, _ hits: inout Hits) {
    hintLineH(s, y, w, segs, pin) { x, n, a in hits.add(x, y, n, 1, a) }
}

func hintLine(_ s: Screen, _ y: Int, _ w: Int, _ segs: [Hint], _ pin: Int) {
    hintLineH(s, y, w, segs, pin) { _, _, _ in }
}

private func hintLineH(_ s: Screen, _ y: Int, _ w: Int, _ segs: [Hint], _ pin: Int, _ hit: (Int, Int, Act) -> Void) {
    if y >= s.h || y < 0 || w <= 0 { return }
    let sep = " · "
    var total = 0, pinned = 0
    var any = false
    for (i, sg) in segs.enumerated() where !sg.t.isEmpty {
        total += ulen(sg.t) + (any && !sg.join ? 3 : 0)
        if i >= pin { pinned += ulen(sg.t) + 3 }
        any = true
    }
    let split = total > w && pinned > 0 && pinned < w
    var x = 0
    var first = true
    // out of room: nothing more before the pinned part (no hint after a
    // gap, no "→" without its "←")
    var full = false
    for (i, sg) in segs.enumerated() where !sg.t.isEmpty {
        if split && i >= pin && x < w - pinned + 3 {
            // the pinned part starts at its right-aligned place
            x = w - pinned + 3
            first = true
            full = false
        }
        if full { continue }
        let lim = split && i < pin ? w - pinned : w
        if !first && !sg.join {
            // no separator without some of the hint after it
            if x + 3 >= lim {
                full = true
                continue
            }
            x += s.text(x, y, sep, .dim_, lim - x)
        }
        first = false
        if x >= lim {
            full = true
            continue
        }
        let n = s.text(x, y, sg.t, sg.st, lim - x)
        if let a = sg.act, n == ulen(sg.t) { hit(x, n, a) }
        x += n
        if n < ulen(sg.t) { full = true }
    }
}

// ---------------------------------------------------------------- keys

let KEY_PEND_MAX = 32
/// bytes per read of the terminal (a burst of wheel reports is ~16 each)
let READ_MAX = 1024
/// lines a wheel step (or a phone swipe's step) scrolls the host view
let WHEEL_LINES = 3
/// a lone ESC and the read after it are one sequence within this time
let ESC_JOIN_NS: UInt64 = 50_000_000

/// A mouse report. Coordinates are 0-based cells; wheel events (and the
/// swipes of phone terminals, which arrive as wheel events) have no release.
struct Mouse: Equatable {
    enum Ev: Equatable { case press, release, drag, move, wheelUp, wheelDown, other }
    var ev: Ev
    /// 0 left, 1 middle, 2 right (press, release, drag)
    var button: UInt8 = 0
    var x: Int
    var y: Int

    /// From the button byte (`cb`, already minus 32 in legacy reports),
    /// 1-based coordinates and, for SGR, whether the final was 'm'.
    static func decode(_ cb: UInt32, _ x1: Int, _ y1: Int, _ released: Bool) -> Mouse {
        let x = Swift.max(x1 - 1, 0)
        let y = Swift.max(y1 - 1, 0)
        let btn = UInt8(cb & 3)
        if cb & 64 != 0 && cb & 128 == 0 {
            let ev: Ev = btn == 0 ? .wheelUp : btn == 1 ? .wheelDown : .other // horizontal wheel
            return Mouse(ev: ev, x: x, y: y)
        }
        if cb & 128 != 0 { return Mouse(ev: .other, x: x, y: y) } // buttons 8-11
        if cb & 32 != 0 { return Mouse(ev: btn == 3 ? .move : .drag, button: btn, x: x, y: y) }
        if released { return Mouse(ev: .release, button: btn, x: x, y: y) }
        // legacy reports say "released" with button 3, not which one
        if btn == 3 { return Mouse(ev: .release, button: 0, x: x, y: y) }
        return Mouse(ev: .press, button: btn, x: x, y: y)
    }
}

enum Key: Equatable {
    case byte(UInt8)
    /// ESC [ params final
    case csi([UInt8], UInt8)
    /// ESC O final (F1-F4, application-mode arrows)
    case ss3(UInt8)
    /// a mouse report (SGR ESC [ < b ; x ; y M/m, or legacy ESC [ M b x y)
    case mouse(Mouse)
    /// alt+key, a lone ESC, a malformed sequence: skipped
    case ignored
    /// ESC [ or ESC O whose end is not in this read
    case incomplete
}

/// "<b;x;y" with final M (press, drag, wheel) or m (release).
private func parseSgrMouse(_ params: ArraySlice<UInt8>, _ final: UInt8) -> Mouse? {
    if params.count < 2 || params.first != UInt8(ascii: "<") { return nil }
    let parts = params.dropFirst().split(separator: UInt8(ascii: ";"), omittingEmptySubsequences: false)
    if parts.count != 3 { return nil }
    var v = [UInt32](repeating: 0, count: 3)
    for (i, p) in parts.enumerated() {
        if p.isEmpty { return nil }
        var n: UInt64 = 0
        for c in p {
            guard c >= 48 && c <= 57 else { return nil }
            n = n * 10 + UInt64(c - 48)
            if n > UInt64(UInt32.max) { return nil }
        }
        v[i] = UInt32(n)
    }
    return Mouse.decode(v[0], Int(v[1]), Int(v[2]), final == UInt8(ascii: "m"))
}

/// The next key in `b` (non-empty) and its length in bytes. Complete CSI
/// and SS3 sequences are one key, so F2 (ESC O Q) is not ESC, O, Q; mouse
/// reports are one key, so their coordinates are never read as keys.
func parseKey(_ b: ArraySlice<UInt8>) -> (key: Key, len: Int) {
    let s = b.startIndex
    let n = b.count
    @inline(__always) func at(_ i: Int) -> UInt8 { b[s + i] }
    if at(0) != 0x1b { return (.byte(at(0)), 1) }
    if n == 1 { return (.ignored, 1) }
    switch at(1) {
    case UInt8(ascii: "["):
        // legacy (X10) mouse: ESC [ M and three bytes, each value + 32
        if n >= 3 && at(2) == UInt8(ascii: "M") {
            if n < 6 { return (.incomplete, n) }
            if at(3) < 32 || at(4) <= 32 || at(5) <= 32 { return (.ignored, 6) }
            return (.mouse(Mouse.decode(UInt32(at(3) - 32), Int(at(4) - 32), Int(at(5) - 32), false)), 6)
        }
        var i = 2
        while i < n && at(i) >= 0x30 && at(i) <= 0x3f { i += 1 } // parameters
        let pend = i
        while i < n && at(i) >= 0x20 && at(i) <= 0x2f { i += 1 } // intermediates
        if i == n { return (.incomplete, n) }
        let f = at(i)
        if f >= 0x40 && f <= 0x7e {
            let params = b[(s + 2)..<(s + pend)]
            if !params.isEmpty && params.first == UInt8(ascii: "<") && (f == UInt8(ascii: "M") || f == UInt8(ascii: "m")) {
                // a malformed report is dropped whole, never typed
                if let m = parseSgrMouse(params, f) { return (.mouse(m), i + 1) }
                return (.ignored, i + 1)
            }
            return (.csi(Array(params), f), i + 1)
        }
        return (.ignored, i) // broken: drop what was read
    case UInt8(ascii: "O"):
        var i = 2
        while i < n && ((at(i) >= 48 && at(i) <= 57) || at(i) == UInt8(ascii: ";")) { i += 1 } // modifiers
        if i == n { return (.incomplete, n) }
        if at(i) >= 0x40 && at(i) <= 0x7e { return (.ss3(i == 2 ? at(i) : 0), i + 1) }
        return (.ignored, i)
    case 0x1b:
        // ESC ESC [ C (alt+arrow): the second ESC starts the sequence
        return (.ignored, 1)
    default:
        return (.ignored, 2) // alt+key
    }
}
