// Terminal output: a cell grid with front/back buffers; each frame writes
// only changed cells (cursor moves + SGR + UTF-8) in one write(). Buffers are
// sized on resize only, so steady-state rendering does not allocate.

/// The 8 basic ANSI colors.
enum Color: UInt8 {
    case none = 0, red, green, yellow, blue, magenta, cyan, white
}

/// A colour: the terminal default, one of the 8 ANSI colours, a 256-colour
/// palette index or 24-bit RGB (packed: kind in the top byte).
struct Ink: Equatable {
    var v: UInt32
    static let none = Ink(v: 0)
    static func rgb(_ r: UInt8, _ g: UInt8, _ b: UInt8) -> Ink {
        Ink(v: 0x0300_0000 | UInt32(r) << 16 | UInt32(g) << 8 | UInt32(b))
    }
    static func hex(_ x: UInt32) -> Ink { Ink(v: 0x0300_0000 | (x & 0xFF_FFFF)) }
    static func ansi(_ c: Color) -> Ink { c == .none ? .none : Ink(v: 0x0100_0000 | UInt32(c.rawValue)) }
    static func x256(_ i: UInt8) -> Ink { Ink(v: 0x0200_0000 | UInt32(i)) }
    var kind: UInt32 { v >> 24 }
    var isRgb: Bool { kind == 3 }
    /// (r, g, b) of an RGB ink; other kinds give black.
    var rgb8: (UInt8, UInt8, UInt8) {
        isRgb ? (UInt8(truncatingIfNeeded: v >> 16), UInt8(truncatingIfNeeded: v >> 8), UInt8(truncatingIfNeeded: v)) : (0, 0, 0)
    }
    var isDefault: Bool { v == 0 }
}

struct Style: Equatable {
    var fg = Ink.none
    var bg = Ink.none
    var bold = false
    var dim = false
    static let plain = Style()
    static let dim_ = Style(dim: true)
    static let bold_ = Style(bold: true)
    static func fg(_ c: Color) -> Style { Style(fg: .ansi(c)) }
    static func ink(_ k: Ink) -> Style { Style(fg: k) }
}

/// How RGB inks are written: 24-bit SGR when the terminal says it can
/// (COLORTERM=truecolor or 24bit), else mapped to the 256-colour cube.
var gTruecolor = false

func detectTruecolor() -> Bool {
    let c = getenvStr("COLORTERM")
    return c == "truecolor" || c == "24bit"
}

/// Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp).
func to256(_ r8: UInt8, _ g8: UInt8, _ b8: UInt8) -> UInt8 {
    func q(_ x: UInt8) -> Int { x < 48 ? 0 : x < 115 ? 1 : (Int(x) - 35) / 40 }
    func lvl(_ i: Int) -> Int { i == 0 ? 0 : 55 + i * 40 }
    let (qr, qg, qb) = (q(r8), q(g8), q(b8))
    let cube = 16 + 36 * qr + 6 * qg + qb
    let (r, g, b) = (Int(r8), Int(g8), Int(b8))
    let avg = (r + g + b) / 3
    let gi = avg > 238 ? 23 : max(0, (avg - 3) >= 0 ? (avg - 3) / 10 : -1)
    let gv = 8 + gi * 10
    func d(_ ar: Int, _ ag: Int, _ ab: Int, _ br: Int, _ bg: Int, _ bb: Int) -> Int {
        (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb)
    }
    let dc = d(r, g, b, lvl(qr), lvl(qg), lvl(qb))
    let dg = d(r, g, b, gv, gv, gv)
    return dg < dc ? UInt8(232 + gi) : UInt8(cube)
}

struct Cell: Equatable {
    var ch: Unicode.Scalar = " "
    var st = Style.plain
}

@inline(__always) func appendInt(_ o: inout [UInt8], _ v: Int) {
    if v < 0 {
        o.append(UInt8(ascii: "-"))
        appendInt(&o, -v)
        return
    }
    if v >= 10 { appendInt(&o, v / 10) }
    o.append(UInt8(48 + v % 10))
}

@inline(__always) func appendScalar(_ o: inout [UInt8], _ c: Unicode.Scalar) {
    let v = c.value
    if v < 0x80 {
        o.append(UInt8(v))
    } else if v < 0x800 {
        o.append(UInt8(0xC0 | v >> 6)); o.append(UInt8(0x80 | v & 0x3F))
    } else if v < 0x10000 {
        o.append(UInt8(0xE0 | v >> 12)); o.append(UInt8(0x80 | v >> 6 & 0x3F)); o.append(UInt8(0x80 | v & 0x3F))
    } else {
        o.append(UInt8(0xF0 | v >> 18)); o.append(UInt8(0x80 | v >> 12 & 0x3F))
        o.append(UInt8(0x80 | v >> 6 & 0x3F)); o.append(UInt8(0x80 | v & 0x3F))
    }
}

final class Screen {
    var w = 0
    var h = 0
    var back: [Cell] = []
    var front: [Cell] = []
    var out: [UInt8] = []
    var full = false
    /// Writes that fell outside the screen (clipped); layout tests expect 0.
    var clipped = 0

    func resize(_ w: Int, _ h: Int) {
        if w == self.w && h == self.h && !back.isEmpty { return }
        let n = max(0, w) &* max(0, h)
        back = [Cell](repeating: Cell(), count: n)
        front = back
        out = []
        out.reserveCapacity(min(n * 32 + 64, 1 << 24))
        self.w = w
        self.h = h
        full = true
    }

    func clear() {
        for i in back.indices { back[i] = Cell() }
    }

    @inline(__always) func put(_ x: Int, _ y: Int, _ ch: Unicode.Scalar, _ st: Style) {
        if x < 0 || y < 0 || x >= w || y >= h {
            clipped += 1
            return
        }
        back[y * w + x] = Cell(ch: ch, st: st)
    }

    /// Write text at (x, y), clipped at `maxw` cells; returns cells used.
    @discardableResult
    func text(_ x: Int, _ y: Int, _ s: String, _ st: Style, _ maxw: Int) -> Int {
        var n = 0
        for ch in s.unicodeScalars {
            if n >= maxw { break }
            put(x + n, y, ch, st)
            n += 1
        }
        return n
    }

    func `repeat`(_ x: Int, _ y: Int, _ ch: Unicode.Scalar, _ n: Int, _ st: Style) {
        var i = 0
        while i < n {
            put(x + i, y, ch, st)
            i += 1
        }
    }

    static func inkSgr(_ o: inout [UInt8], _ ink: Ink, _ bg: Bool) {
        let base = bg ? 48 : 38
        switch ink.kind {
        case 1:
            let n = Int(ink.v & 0xFF)
            if n != 0 {
                o.append(UInt8(ascii: ";"))
                appendInt(&o, (bg ? 40 : 30) + n)
            }
        case 2:
            o.append(UInt8(ascii: ";")); appendInt(&o, base)
            o.append(contentsOf: [59, 53, 59]); appendInt(&o, Int(ink.v & 0xFF))
        case 3:
            let (r, g, b) = ink.rgb8
            o.append(UInt8(ascii: ";")); appendInt(&o, base)
            if gTruecolor {
                o.append(contentsOf: [59, 50, 59]); appendInt(&o, Int(r))
                o.append(59); appendInt(&o, Int(g))
                o.append(59); appendInt(&o, Int(b))
            } else {
                o.append(contentsOf: [59, 53, 59]); appendInt(&o, Int(to256(r, g, b)))
            }
        default:
            break
        }
    }

    static func sgr(_ o: inout [UInt8], _ st: Style) {
        o.append(contentsOf: [27, 91, 48]) // ESC [ 0
        if st.bold { o.append(contentsOf: [59, 49]) }
        if st.dim { o.append(contentsOf: [59, 50]) }
        inkSgr(&o, st.fg, false)
        inkSgr(&o, st.bg, true)
        o.append(UInt8(ascii: "m"))
    }

    /// Emit changed cells and swap. Returns bytes written.
    func flush(_ fd: Int32) -> Int {
        out.removeAll(keepingCapacity: true)
        if full { out.append(contentsOf: Array("\u{1b}[0m\u{1b}[2J".utf8)) }
        var cur: Style? = nil
        var cx = -1, cy = -1
        for y in 0..<h {
            for x in 0..<w {
                let i = y * w + x
                let b = back[i]
                if !full && b == front[i] { continue }
                if cy != y || cx != x {
                    out.append(27); out.append(91)
                    appendInt(&out, y + 1); out.append(59); appendInt(&out, x + 1)
                    out.append(UInt8(ascii: "H"))
                }
                if cur != b.st {
                    Screen.sgr(&out, b.st)
                    cur = b.st
                }
                appendScalar(&out, b.ch)
                cx = x + 1
                cy = y
            }
        }
        var n = 0
        if !out.isEmpty {
            out.append(contentsOf: [27, 91, 48, 109])
            _ = writeAll(fd, out)
            n = out.count
        }
        front = back
        full = false
        return n
    }
}

// ---------------------------------------------------------------- terminal mode

final class Term {
    var saved: termios? = nil

    func enter() {
        if isatty(0) != 0 {
            var tio = termios()
            if tcgetattr(0, &tio) == 0 {
                saved = tio
                tio.c_lflag &= ~tcflag_t(ICANON | ECHO)
                withUnsafeMutableBytes(of: &tio.c_cc) { p in
                    p[Int(VMIN)] = 1
                    p[Int(VTIME)] = 0
                }
                tcsetattr(0, TCSAFLUSH, &tio)
            }
        }
        _ = writeAll(1, "\u{1b}[?1049h\u{1b}[?25l")
    }

    func leave() {
        _ = writeAll(1, "\u{1b}[0m\u{1b}[?25h\u{1b}[?1049l")
        if var tio = saved {
            tcsetattr(0, TCSAFLUSH, &tio)
            saved = nil
        }
    }

    /// (columns, rows) of the terminal on stdout, 80x24 if unknown.
    func size() -> (Int, Int) {
        var ws = winsize()
        let r = ioctl(1, UInt(TIOCGWINSZ), &ws)
        if r == 0 && ws.ws_col > 0 && ws.ws_row > 0 { return (Int(ws.ws_col), Int(ws.ws_row)) }
        return (80, 24)
    }
}

// ---------------------------------------------------------------- signals

/// Set by SIGTERM; checked by the main loop. Plain C storage so the handler
/// touches no Swift runtime (globals are lazily initialized).
let gSig: UnsafeMutablePointer<Int32> = {
    let p = UnsafeMutablePointer<Int32>.allocate(capacity: 2)
    p[0] = 0 // quit
    p[1] = -1 // wake fd
    return p
}()

/// Route SIGWINCH and SIGTERM to a byte on `wakeFd` (non-blocking).
func installSignals(_ wakeFd: Int32) {
    gSig[1] = wakeFd
    let handler: @convention(c) (Int32) -> Void = { sig in
        if sig == SIGTERM { gSig[0] = 1 }
        let fd = gSig[1]
        if fd >= 0 {
            var b: UInt8 = 120
            _ = write(fd, &b, 1)
        }
    }
    var act = sigaction()
    #if canImport(Musl)
    act.__sa_handler.sa_handler = handler
    #elseif os(Linux)
    act.__sigaction_handler.sa_handler = handler
    #else
    act.__sigaction_u.__sa_handler = handler
    #endif
    sigaction(SIGWINCH, &act, nil)
    sigaction(SIGTERM, &act, nil)
}

/// (user+system CPU microseconds, max RSS KiB) of this process.
func rusageSelf() -> (Int64, Int64) {
    var ru = rusage()
    #if canImport(Glibc)
    getrusage(__rusage_who_t(RUSAGE_SELF.rawValue), &ru)
    #else
    getrusage(RUSAGE_SELF, &ru)
    #endif
    let us = Int64(ru.ru_utime.tv_sec + ru.ru_stime.tv_sec) * 1_000_000 + Int64(ru.ru_utime.tv_usec) + Int64(ru.ru_stime.tv_usec)
    let rss = isMacOS ? Int64(ru.ru_maxrss) / 1024 : Int64(ru.ru_maxrss)
    return (us, rss)
}
