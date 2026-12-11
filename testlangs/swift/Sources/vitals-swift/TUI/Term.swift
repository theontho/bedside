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

    /// A grid that is drawn into but never flushed (the host view's page
    /// taller than the window): no front buffer, no output buffer.
    func resizeGrid(_ w: Int, _ h: Int) {
        if w == self.w && h == self.h && back.count == w * h { return }
        back = [Cell](repeating: Cell(), count: Swift.max(0, w) &* Swift.max(0, h))
        self.w = w
        self.h = h
    }

    func clear() {
        back.withUnsafeMutableBufferPointer { b in
            for i in b.indices { b[i] = Cell() }
        }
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
        let w = self.w, h = self.h
        var clip = 0
        // one access to the grid for the whole string (not one per cell)
        back.withUnsafeMutableBufferPointer { b in
            for ch in s.unicodeScalars {
                if n >= maxw { break }
                let cx = x + n
                if cx < 0 || y < 0 || cx >= w || y >= h {
                    clip += 1
                } else {
                    b[y * w + cx] = Cell(ch: ch, st: st)
                }
                n += 1
            }
        }
        clipped += clip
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
        // the grids and the output buffer are taken out of the object for
        // the loop: no exclusivity check per cell
        var o: [UInt8] = []
        swap(&o, &out)
        defer { swap(&o, &out) }
        o.removeAll(keepingCapacity: true)
        let w = self.w, h = self.h, full = self.full
        if full { o.append(contentsOf: Array("\u{1b}[0m\u{1b}[2J".utf8)) }
        var cur: Style? = nil
        var cx = -1, cy = -1
        back.withUnsafeBufferPointer { back in
            front.withUnsafeBufferPointer { front in
                for y in 0..<h {
                    for x in 0..<w {
                        let i = y * w + x
                        let b = back[i]
                        if !full && b == front[i] { continue }
                        if cy != y || cx != x {
                            o.append(27); o.append(91)
                            appendInt(&o, y + 1); o.append(59); appendInt(&o, x + 1)
                            o.append(UInt8(ascii: "H"))
                        }
                        if cur != b.st {
                            Screen.sgr(&o, b.st)
                            cur = b.st
                        }
                        appendScalar(&o, b.ch)
                        cx = x + 1
                        cy = y
                    }
                }
            }
        }
        var n = 0
        if !o.isEmpty {
            o.append(contentsOf: [27, 91, 48, 109])
            _ = writeAll(fd, o)
            n = o.count
        }
        front = back
        self.full = false
        return n
    }
}

// ---------------------------------------------------------------- terminal mode

/// Mouse reporting: button presses and releases (1000), motion while a
/// button is held (1002, touch drags), SGR coordinates (1006: no 223-column
/// limit, releases say which button). Wheel and swipe arrive as buttons 64/65.
let MOUSE_ON = "\u{1b}[?1000h\u{1b}[?1002h\u{1b}[?1006h"
let MOUSE_OFF = "\u{1b}[?1006l\u{1b}[?1002l\u{1b}[?1000l"
let SCREEN_ON = "\u{1b}[?1049h\u{1b}[?25l"
let SCREEN_OFF = "\u{1b}[0m\u{1b}[?25h\u{1b}[?1049l"

/// A C copy of a sequence: written from signal handlers, which must not
/// touch Swift strings or arrays.
private func cbytes(_ s: String) -> UnsafeBufferPointer<UInt8> {
    let a = Array(s.utf8)
    let p = UnsafeMutablePointer<UInt8>.allocate(capacity: a.count)
    p.initialize(from: a, count: a.count)
    return UnsafeBufferPointer(start: p, count: a.count)
}

private let SEQ_ON = cbytes(SCREEN_ON)
private let SEQ_ON_MOUSE = cbytes(SCREEN_ON + MOUSE_ON)
private let SEQ_OFF = cbytes(SCREEN_OFF)
private let SEQ_OFF_MOUSE = cbytes(MOUSE_OFF + SCREEN_OFF)

/// Terminal state in C storage, so the signal paths (^Z, a crash) can
/// restore the terminal with write and tcsetattr only.
struct TermC {
    var fdIn: Int32 = 0
    var fdOut: Int32 = 1
    /// the terminal's mode before enter (restored by leave)
    var hasSaved = false
    var saved = termios()
    /// mouse reporting wanted (the TUI: on unless --no-mouse or `mouse = false`)
    var mouse = false
    /// mouse reporting is on now (leave turns it off)
    var mouseActive = false
    /// in the alternate screen with the raw mode set
    var active = false
}

/// The terminal set up by the TUI's run (restored by the signal paths).
let gActiveTerm: UnsafeMutablePointer<UnsafeMutablePointer<TermC>?> = {
    let p = UnsafeMutablePointer<UnsafeMutablePointer<TermC>?>.allocate(capacity: 1)
    p.initialize(to: nil)
    return p
}()

private func rawWrite(_ fd: Int32, _ b: UnsafeBufferPointer<UInt8>) {
    var off = 0
    while off < b.count {
        let n = write(fd, b.baseAddress! + off, b.count - off)
        if n < 0 && errno == EINTR { continue }
        if n <= 0 { return }
        off += n
    }
}

/// Raw mode, alternate screen, hidden cursor and (on a terminal, when
/// wanted) mouse reporting. Also used on SIGCONT: the saved mode stays the
/// one from before the first enter.
func termEnterTty(_ t: UnsafeMutablePointer<TermC>, _ outTty: Bool) {
    if t.pointee.hasSaved {
        var tio = t.pointee.saved
        tio.c_lflag &= ~tcflag_t(ICANON | ECHO)
        withUnsafeMutableBytes(of: &tio.c_cc) { p in
            p[Int(VMIN)] = 1
            p[Int(VTIME)] = 0
        }
        tcsetattr(t.pointee.fdIn, TCSAFLUSH, &tio)
    }
    t.pointee.mouseActive = t.pointee.mouse && outTty
    t.pointee.active = true
    rawWrite(t.pointee.fdOut, t.pointee.mouseActive ? SEQ_ON_MOUSE : SEQ_ON)
}

/// Undo enter: mouse reporting off first (so a terminal never stays in
/// mouse mode), then the main screen, the cursor and the saved mode.
/// Async-signal-safe; a second call does nothing.
func termLeave(_ t: UnsafeMutablePointer<TermC>) {
    if !t.pointee.active { return }
    rawWrite(t.pointee.fdOut, t.pointee.mouseActive ? SEQ_OFF_MOUSE : SEQ_OFF)
    t.pointee.mouseActive = false
    t.pointee.active = false
    if t.pointee.hasSaved { tcsetattr(t.pointee.fdIn, TCSAFLUSH, &t.pointee.saved) }
}

final class Term {
    let c: UnsafeMutablePointer<TermC>

    init(fdIn: Int32 = 0, fdOut: Int32 = 1, mouse: Bool = false) {
        c = UnsafeMutablePointer<TermC>.allocate(capacity: 1)
        c.initialize(to: TermC(fdIn: fdIn, fdOut: fdOut, mouse: mouse))
        // the sequences exist before any signal handler may want them
        _ = SEQ_ON.count + SEQ_ON_MOUSE.count + SEQ_OFF.count + SEQ_OFF_MOUSE.count
    }

    deinit {
        if gActiveTerm.pointee == c { gActiveTerm.pointee = nil }
        c.deinitialize(count: 1)
        c.deallocate()
    }

    var mouse: Bool {
        get { c.pointee.mouse }
        set { c.pointee.mouse = newValue }
    }
    var mouseActive: Bool { c.pointee.mouseActive }
    var active: Bool { c.pointee.active }

    func enter() {
        if isatty(c.pointee.fdIn) != 0 {
            var tio = termios()
            if tcgetattr(c.pointee.fdIn, &tio) == 0 {
                c.pointee.saved = tio
                c.pointee.hasSaved = true
            }
        }
        enterTty(isatty(c.pointee.fdOut) != 0)
    }

    func enterTty(_ outTty: Bool) { termEnterTty(c, outTty) }

    func leave() { termLeave(c) }

    /// (columns, rows) of the terminal on stdout, 80x24 if unknown.
    func size() -> (Int, Int) {
        var ws = winsize()
        let r = ioctl(1, UInt(TIOCGWINSZ), &ws)
        if r == 0 && ws.ws_col > 0 && ws.ws_row > 0 { return (Int(ws.ws_col), Int(ws.ws_row)) }
        return (80, 24)
    }
}

// ---------------------------------------------------------------- signals

/// Signal state in plain C storage so the handlers touch no Swift runtime
/// (globals are lazily initialized): [0] quit (TERM, INT, HUP, QUIT),
/// [1] the wake fd, [2] repaint every cell (back from ^Z).
let gSig: UnsafeMutablePointer<Int32> = {
    let p = UnsafeMutablePointer<Int32>.allocate(capacity: 3)
    p[0] = 0
    p[1] = -1
    p[2] = 0
    return p
}()

private func wake() {
    let fd = gSig[1]
    if fd >= 0 {
        var b: UInt8 = 120
        _ = write(fd, &b, 1)
    }
}

private func setHandler(_ sig: Int32, _ h: (@convention(c) (Int32) -> Void)?) {
    var act = sigaction()
    #if canImport(Musl)
    act.__sa_handler.sa_handler = h
    #elseif os(Linux)
    act.__sigaction_handler.sa_handler = h
    #else
    act.__sigaction_u.__sa_handler = h
    #endif
    sigaction(sig, &act, nil)
}

/// fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
/// terminal again if it was given back.
private func retake() {
    if let t = gActiveTerm.pointee, !t.pointee.active { termEnterTty(t, isatty(t.pointee.fdOut) != 0) }
    gSig[2] = 1
    wake()
}

/// Leave the TUI's terminal modes (mouse reporting first) from a signal
/// path; nothing when the TUI is not running.
func emergencyRestore() {
    if let t = gActiveTerm.pointee { termLeave(t) }
}

/// Route SIGWINCH to a byte on `wakeFd` (non-blocking); TERM, INT, HUP and
/// QUIT also quit. ^Z gives the terminal back and takes it again on fg; a
/// crash restores the terminal, then dies of the same signal.
func installSignals(_ wakeFd: Int32) {
    gSig[1] = wakeFd
    let onWinch: @convention(c) (Int32) -> Void = { sig in
        if sig != SIGWINCH { gSig[0] = 1 }
        let fd = gSig[1]
        if fd >= 0 {
            var b: UInt8 = 120
            _ = write(fd, &b, 1)
        }
    }
    for sg in [SIGWINCH, SIGTERM, SIGINT, SIGHUP, SIGQUIT] { setHandler(sg, onWinch) }
    setHandler(SIGTSTP, onTstp)
    setHandler(SIGCONT, { _ in retake() })
    // Swift's own traps (bounds, overflow, unwrap) are SIGTRAP or SIGILL
    let onCrash: @convention(c) (Int32) -> Void = { sig in
        emergencyRestore()
        setHandler(sig, nil)
        raise(sig)
    }
    for sg in [SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT, SIGTRAP] { setHandler(sg, onCrash) }
}

/// ^Z: give the terminal back (mouse reporting off, main screen, the saved
/// mode), stop as the default action would, and take it again on fg. When
/// the stop is discarded (an orphaned process group) the terminal is taken
/// back at once.
private func onTstp(_ sig: Int32) {
    emergencyRestore()
    setHandler(SIGTSTP, nil)
    var set = sigset_t()
    sigemptyset(&set)
    sigaddset(&set, SIGTSTP)
    sigprocmask(SIG_UNBLOCK, &set, nil)
    raise(SIGTSTP) // stops here until fg
    setHandler(SIGTSTP, onTstp)
    retake()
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
