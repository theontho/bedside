import XCTest
@testable import vitals_swift

/// A TUI state with data, as Zig's btop.fakeApp: no connection, values set.
func fakeState(_ panels: Bool) -> TState {
    let st = TState(Config())
    st.hosts = [Host(name: "local", addr: "/nonexistent-1")]
    var ib = "host=box\nos=linux\ncpu=Ryzen 9\ncores=4\ninterval=2\nif.eno1=ether\n"
    if panels { ib += "procs=cpu,mem,disk,energy\nsensors=1\n" }
    st.info.setText(ib)
    var names: [(String, UInt32)] = [("cpu", 10), ("mem.used", 1), ("mem.total", 1), ("n.eno1.rx", 1), ("n.eno1.tx", 1), ("p.pkg", 10), ("load1", 100)]
    for c in 0..<4 { names.append(("c.\(c)", 10)) }
    st.dir.setAll(names)
    for i in st.dir.vals.indices { st.dir.vals[i] = 500 }
    st.tracks.sync(st.dir.names)
    st.haveData = true
    if panels {
        var p = "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n"
        for i in 0..<60 {
            p += "\(1000 + i)\tsecretuser\t\(99 - i).5\t\((60 - i) * 1048576)\t\(i * 4096)\t\(i * 512)\t-\t-\t\(i % 7).25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n"
        }
        st.pv.onProcs(Array(p.utf8))
        st.pv.onSensors(Array("t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\nfans\tnct6798 fan2\trpm\t1203\t2400\nbattery\tState\t\tcharging\n".utf8))
    }
    return st
}

/// libc bind: inside an XCTestCase `bind` is NSObject's method
func cBind(_ fd: Int32, _ sa: UnsafePointer<sockaddr>, _ len: socklen_t) -> Int32 { bind(fd, sa, len) }

func screenText(_ s: Screen) -> String {
    var out = ""
    for y in 0..<s.h {
        out += String(String.UnicodeScalarView(s.back[(y * s.w)..<((y + 1) * s.w)].map { $0.ch })) + "\n"
    }
    return out
}

func row(_ s: Screen, _ y: Int) -> String { String(String.UnicodeScalarView(s.back[(y * s.w)..<((y + 1) * s.w)].map { $0.ch })) }

func keys(_ st: TState, _ s: String) -> Bool { st.onKeys(Array(s.utf8)[...]) }

func click(_ st: TState, _ scr: Screen, _ x: Int, _ y: Int) -> Bool {
    var ch = keys(st, "\u{1b}[<0;\(x + 1);\(y + 1)M")
    ch = keys(st, "\u{1b}[<0;\(x + 1);\(y + 1)m") || ch
    st.draw(scr)
    return ch
}

final class InputTests: XCTestCase {
    func testEscapeSequencesParsedWhole() {
        func pk(_ s: String) -> (key: Key, len: Int) { parseKey(Array(s.utf8)[...]) }
        XCTAssertEqual(pk("\u{1b}OQ").key, .ss3(UInt8(ascii: "Q")))
        XCTAssertEqual(pk("\u{1b}OQq").len, 3)
        let sr = pk("\u{1b}[1;2Cx")
        XCTAssertEqual(sr.len, 6)
        XCTAssertEqual(sr.key, .csi(Array("1;2".utf8), UInt8(ascii: "C")))
        XCTAssertEqual(pk("\u{1b}[15~").len, 5)
        XCTAssertEqual(pk("\u{1b}[1;").key, .incomplete)
        XCTAssertEqual(pk("\u{1b}O").key, .incomplete)
        XCTAssertEqual(pk("\u{1b}q").len, 2)
        XCTAssertEqual(pk("\u{1b}\u{1b}[C").len, 1)
        XCTAssertEqual(pk("q").key, .byte(UInt8(ascii: "q")))
    }

    func testMouseReports() {
        func pk(_ b: [UInt8]) -> (key: Key, len: Int) { parseKey(b[...]) }
        func s(_ x: String) -> [UInt8] { Array(x.utf8) }
        let p = pk(s("\u{1b}[<0;12;5Mq"))
        XCTAssertEqual(p.len, 10)
        XCTAssertEqual(p.key, .mouse(Mouse(ev: .press, button: 0, x: 11, y: 4)))
        XCTAssertEqual(pk(s("\u{1b}[<0;12;5m")).key, .mouse(Mouse(ev: .release, button: 0, x: 11, y: 4)))
        XCTAssertEqual(pk(s("\u{1b}[<64;1;1M")).key, .mouse(Mouse(ev: .wheelUp, x: 0, y: 0)))
        XCTAssertEqual(pk(s("\u{1b}[<69;1;1M")).key, .mouse(Mouse(ev: .wheelDown, x: 0, y: 0)))
        XCTAssertEqual(pk(s("\u{1b}[<32;3;8M")).key, .mouse(Mouse(ev: .drag, button: 0, x: 2, y: 7)))
        XCTAssertEqual(pk(s("\u{1b}[<0;300;250M")).key, .mouse(Mouse(ev: .press, x: 299, y: 249)))
        for b in ["\u{1b}[<0;1M", "\u{1b}[<0;1;2;3M", "\u{1b}[<;1;1M", "\u{1b}[<99999999999;1;1M"] {
            let r = pk(s(b))
            XCTAssertEqual(r.key, .ignored)
            XCTAssertEqual(r.len, b.utf8.count)
        }
        XCTAssertEqual(pk(s("\u{1b}[<0;12")).key, .incomplete)
        let x = pk([0x1b, 0x5b, 0x4d, 32, 42, 37, 122])
        XCTAssertEqual(x.len, 6)
        XCTAssertEqual(x.key, .mouse(Mouse(ev: .press, x: 9, y: 4)))
        if case .mouse(let m) = pk([0x1b, 0x5b, 0x4d, 35, 33, 33]).key { XCTAssertEqual(m.ev, .release) } else { XCTFail() }
        if case .mouse(let m) = pk([0x1b, 0x5b, 0x4d, 97, 33, 33]).key { XCTAssertEqual(m.ev, .wheelDown) } else { XCTFail() }
        XCTAssertEqual(pk([0x1b, 0x5b, 0x4d, 32]).key, .incomplete)
    }

    func testFunctionKeysAndModifiedArrowsDoNothing() {
        let st = fakeState(false)
        st.hosts += [Host(name: "two", addr: "/nonexistent-2"), Host(name: "five", addr: "/nonexistent-5")]
        let p0 = gPrivacy
        defer { gPrivacy = p0 }
        for seq in ["\u{1b}OP", "\u{1b}OQ", "\u{1b}OS", "\u{1b}[1;2C", "\u{1b}[1;5C", "\u{1b}[15~", "\u{1b}[2~", "\u{1b}[1;2D"] {
            _ = keys(st, seq)
            XCTAssertEqual(gPrivacy, p0)
            XCTAssertFalse(st.quit)
            XCTAssertFalse(st.wantConnect)
            XCTAssertEqual(st.mode, .live)
            XCTAssertFalse(st.netSync)
        }
        _ = keys(st, "\u{1b}[1;")
        _ = keys(st, "2Q")
        XCTAssertFalse(st.quit)
        _ = keys(st, "\u{1b}[D")
        XCTAssertEqual(st.mode, .h1)
        st.mode = .live
        _ = keys(st, "\u{1b}OD")
        XCTAssertEqual(st.mode, .h1)
        _ = keys(st, "q")
        XCTAssertTrue(st.quit)
    }

    func testMouseReportsNeverTypeKeys() {
        let st = fakeState(false)
        st.hosts.append(Host(name: "two", addr: "/nonexistent-2"))
        let p0 = gPrivacy
        defer { gPrivacy = p0 }
        let scr = Screen()
        scr.resize(120, 40)
        st.draw(scr)
        let rep = Array("\u{1b}[<65;21;13M".utf8)
        for cut in 1..<rep.count {
            _ = st.onKeys(rep[0..<cut])
            _ = st.onKeys(rep[cut...])
            XCTAssertTrue(st.keyPend.isEmpty)
        }
        let leg: [UInt8] = [0x1b, 0x5b, 0x4d, UInt8(ascii: "q"), UInt8(ascii: "2"), UInt8(ascii: "p")]
        for cut in 1..<leg.count {
            _ = st.onKeys(leg[0..<cut])
            _ = st.onKeys(leg[cut...])
        }
        var burst: [UInt8] = []
        while burst.count + rep.count <= READ_MAX { burst += rep }
        while burst.count < READ_MAX { burst.append(UInt8(ascii: "x")) }
        burst[READ_MAX - 1] = 0x1b
        _ = st.onKeys(burst[...])
        XCTAssertEqual(st.keyPend.count, 1)
        _ = st.onKeys(rep[1...])
        XCTAssertTrue(st.keyPend.isEmpty)
        XCTAssertFalse(st.quit)
        XCTAssertEqual(gPrivacy, p0)
        XCTAssertFalse(st.wantConnect)
        // a typed ESC is dropped when the next key comes later
        _ = keys(st, "\u{1b}")
        XCTAssertEqual(st.keyPend.count, 1)
        st.keyPendNs -= 2 * ESC_JOIN_NS
        _ = keys(st, "p")
        XCTAssertEqual(gPrivacy, (p0 + 1) % 3)
    }

    func testHintLine() {
        let s = Screen()
        s.resize(30, 1)
        var hits = Hits()
        let segs = [Hint(t: "q quits"), Hint(t: "b classic", act: .key(UInt8(ascii: "b"))), Hint(t: "p privacy", act: .key(UInt8(ascii: "p"))),
                    Hint(t: "▼ 5 more", act: .nav(.pageDown))]
        hintLine(s, 0, 30, segs, 3, &hits)
        let line = row(s, 0)
        XCTAssertTrue(line.hasSuffix("▼ 5 more"))
        XCTAssertTrue(line.hasPrefix("q quits · b classic   ▼"))
        XCTAssertFalse(hits.has(.key(UInt8(ascii: "p"))))
        XCTAssertEqual(hits.at(10, 0), .key(UInt8(ascii: "b")))
        XCTAssertEqual(hits.at(29, 0), .nav(.pageDown))
        XCTAssertNil(hits.at(0, 0))
        var h2 = Hits()
        h2.dy = 10
        h2.clipH = 5
        XCTAssertTrue(h2.add(0, 8, 10, 4, .procs))
        XCTAssertFalse(h2.add(0, 20, 10, 4, .key(UInt8(ascii: "c"))))
        XCTAssertEqual(h2.items.count, 1)
        XCTAssertEqual(h2.at(3, 1), .procs)
        XCTAssertNil(h2.at(3, 2))
    }

    func testTerminalModes() {
        var fds: [Int32] = [0, 0]
        XCTAssertEqual(pipe(&fds), 0)
        defer {
            close(fds[0])
            close(fds[1])
        }
        func readAll() -> String {
            var b = [UInt8](repeating: 0, count: 256)
            let n = read(fds[0], &b, 256)
            return String(decoding: b[0..<max(n, 0)], as: UTF8.self)
        }
        let tm = Term(fdIn: -1, fdOut: fds[1], mouse: true)
        tm.enterTty(true)
        XCTAssertEqual(readAll(), SCREEN_ON + MOUSE_ON)
        tm.leave()
        XCTAssertEqual(readAll(), MOUSE_OFF + SCREEN_OFF)
        tm.leave() // a second leave writes nothing
        tm.enterTty(true)
        XCTAssertEqual(readAll(), SCREEN_ON + MOUSE_ON)
        tm.leave()
        XCTAssertEqual(readAll(), MOUSE_OFF + SCREEN_OFF)
        tm.enterTty(false)
        tm.leave()
        XCTAssertEqual(readAll(), SCREEN_ON + SCREEN_OFF)
        tm.mouse = false
        tm.enterTty(true)
        XCTAssertFalse(tm.mouseActive)
        tm.leave()
        XCTAssertEqual(readAll(), SCREEN_ON + SCREEN_OFF)
    }

    func testScrollBackStopsAtRetention() {
        let st = fakeState(false)
        st.mode = .mo1
        for _ in 0..<1000 { st.scroll(1) }
        XCTAssertEqual(st.offset, st.cfg.tiers.m15.retention)
        st.scroll(-1)
        XCTAssertLessThan(st.offset, st.cfg.tiers.m15.retention)
        for _ in 0..<1000 { st.scroll(-1) }
        XCTAssertEqual(st.offset, 0)
    }

    func testReconnectStatusUntilLiveFrame() {
        let st = fakeState(false)
        st.loaded = 0
        st.status = "daemon connection went silent; reconnecting in 1s (r now)"
        // a daemon that accepts and never answers
        let path = "/tmp/vitals-swift-stall-\(getpid()).sock"
        unlink(path)
        defer { unlink(path) }
        var sa = sockaddr_un()
        sa.sun_family = sa_family_t(AF_UNIX)
        withUnsafeMutableBytes(of: &sa.sun_path) { raw in
            for (i, c) in path.utf8.enumerated() { raw[i] = c }
        }
        let lfd = socket(AF_UNIX, SOCK_STREAM_, 0)
        defer { close(lfd) }
        let rc = withUnsafePointer(to: &sa) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { cBind(lfd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) } }
        XCTAssertEqual(rc, 0)
        XCTAssertEqual(listen(lfd, 4), 0)
        st.hosts[0] = Host(name: "local", addr: path)
        st.connectHost()
        XCTAssertNotNil(st.conn)
        XCTAssertTrue(st.status.contains("waiting for data"))
        var lb = [UInt8](repeating: 0, count: 10)
        lb[0] = 1
        st.onLive(lb)
        XCTAssertEqual(st.status, "")
        st.status = "x"
        st.loaded = 1
        st.connectHost()
        XCTAssertEqual(st.status, "")
    }
}

final class PanelTests: XCTestCase {
    func testArgsTail() {
        XCTAssertEqual(argsTail("bun", "/opt/bin/bun --x 1"), "--x 1")
        XCTAssertEqual(argsTail("corespotlightd", "/System/Library/corespotlightd"), "")
        XCTAssertEqual(argsTail("2.1.337", "claude --flag"), "claude --flag")
        XCTAssertEqual(argsTail("MainThread", "/usr/bin/node a.js"), "node a.js")
        XCTAssertEqual(argsTail("identityservice", "/System/x/identityservicesd -l"), "-l")
        XCTAssertEqual(argsTail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu"), "--type=gpu")
    }

    func testSortKeysOnlyOffered() {
        var info = Info()
        info.setText("host=x\nprocs=cpu,mem,disk,energy\n")
        let p = PanelState()
        XCTAssertTrue(p.onKey(UInt8(ascii: "m"), info))
        XCTAssertEqual(p.key, .mem)
        XCTAssertFalse(p.onKey(UInt8(ascii: "n"), info))
        XCTAssertFalse(p.onKey(UInt8(ascii: "x"), info))
        info.setText("host=x\n")
        XCTAssertFalse(p.onKey(UInt8(ascii: "c"), info))
        XCTAssertFalse(supportsProcs(info) || supportsSensors(info))
    }

    func testRequestsOnlyToNewDaemons() throws {
        var fds: [Int32] = [0, 0]
        XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM_, 0, &fds), 0)
        let cn = Conn(fd: fds[0])
        defer { close(fds[1]) }
        let p = PanelState()
        p.wantProcs = true
        p.wantSensors = true
        var info = Info()
        info.setText("host=x\nproto=1\n")
        p.maybeRequest(cn, info, 1)
        var pfd = pollfd(fd: fds[1], events: Int16(POLLIN), revents: 0)
        XCTAssertEqual(poll(&pfd, 1, 50), 0)
        info.setText("host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n")
        _ = p.onKey(UInt8(ascii: "m"), info)
        p.maybeRequest(cn, info, 1)
        var got: [UInt8] = []
        var b = [UInt8](repeating: 0, count: 64)
        while got.count < 13 && poll(&pfd, 1, 500) == 1 {
            let n = read(fds[1], &b, 64)
            if n <= 0 { break }
            got += b[0..<n]
        }
        XCTAssertEqual(got, [4, 0, 0, 0, UInt8(ascii: "p"), 1, 40, 0, 1, 0, 0, 0, UInt8(ascii: "n")])
        p.maybeRequest(cn, info, 2)
        XCTAssertEqual(poll(&pfd, 1, 50), 0)
    }

    func testPlansTileWithPanels() {
        let sizes = [(200, 55), (160, 50), (120, 40), (80, 30), (40, 60), (60, 40), (100, 24), (150, 24), (200, 10), (160, 12), (120, 16), (100, 8),
                     (60, 20), (48, 6), (24, 50), (34, 40), (16, 30), (30, 12)]
        for (w, h) in sizes {
            for o0 in [BoxOpts(hasPower: true, procs: true, sensors: true), BoxOpts(procs: true), BoxOpts(hasPower: true, sensors: true)] {
                for flip in [false, true] {
                    var o = o0
                    o.flip = flip
                    let p = btopPlanWith(w, h, o)
                    var cover = [UInt8](repeating: 0, count: 200 * 60)
                    for r in [p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors] where r.h > 0 && r.w > 0 {
                        XCTAssertTrue(r.w >= 4 && r.h >= 3, "\(w)x\(h) \(r)")
                        XCTAssertTrue(r.x + r.w <= w && r.y + r.h <= p.footerY)
                        for y in r.y..<(r.y + r.h) { for x in r.x..<(r.x + r.w) { cover[y * 200 + x] += 1 } }
                    }
                    for y in 0..<p.footerY { for x in 0..<w { XCTAssertEqual(cover[y * 200 + x], 1, "\(w)x\(h) at \(x),\(y)") } }
                    let on = p.procs.h > 0 || p.sensors.h > 0
                    switch p.kind {
                    case .wide: XCTAssertEqual(!flip, on)
                    case .medium: XCTAssertEqual(flip, on)
                    default: if flip { XCTAssertFalse(on) }
                    }
                }
            }
        }
        XCTAssertGreaterThanOrEqual(btopPlanWith(60, 40, BoxOpts(hasPower: true, procs: true, sensors: true)).procs.h, 6)
        let sp = btopPlanWith(200, 14, BoxOpts(hasPower: true, procs: true, sensors: true))
        XCTAssertTrue(sp.procs.h > 0 && sp.sensors.h > 0)
    }

    func testBoxesStayInsideAtEverySize() {
        let sizes = [(200, 55), (160, 50), (120, 40), (80, 30), (40, 60), (60, 40), (100, 24), (150, 24), (200, 10), (160, 12), (120, 16), (100, 8),
                     (60, 20), (48, 6), (24, 50), (34, 40), (16, 30), (30, 12), (120, 4), (80, 3), (20, 2)]
        let p0 = gPrivacy
        defer { gPrivacy = p0 }
        for pmode in 0..<3 {
            for priv: UInt8 in [0, 1, 2] {
                gPrivacy = priv
                let st = fakeState(pmode > 0)
                st.panelsFlip = pmode == 2
                let s = Screen()
                for (w, h) in sizes {
                    s.resize(w, h)
                    st.vscroll = 0
                    var seenProcs = false
                    while true {
                        s.clipped = 0
                        st.draw(s)
                        XCTAssertEqual(s.clipped, 0, "\(w)x\(h) panels=\(pmode) scroll=\(st.vscroll)")
                        let t = screenText(s)
                        seenProcs = seenProcs || t.contains(priv >= 2 ? "process 1" : "sshd-session")
                        if priv >= 1 {
                            XCTAssertFalse(t.contains("secretus"))
                            XCTAssertFalse(t.contains("--token"))
                        }
                        if priv >= 2 { XCTAssertFalse(t.contains("sshd")) }
                        if st.vscroll >= st.vmax { break }
                        st.vscroll = min(st.vscroll + 3, st.vmax)
                    }
                    let p = btopPlanWith(w, h, st.boxOpts(true))
                    if pmode > 0 && p.procs.h >= 4 && p.procs.w >= 30 { XCTAssertTrue(seenProcs, "\(w)x\(h) panels=\(pmode)") }
                }
            }
        }
    }

    func testProcessBoxKeysAndScrolling() {
        let st = fakeState(true)
        let s = Screen()
        s.resize(200, 55)
        st.draw(s)
        XCTAssertTrue(st.pv.wantProcs && st.pv.wantSensors)
        let t = screenText(s)
        XCTAssertTrue(t.contains("c cpu"))
        XCTAssertTrue(t.contains("e energy"))
        XCTAssertFalse(t.contains("n net"))
        XCTAssertTrue(t.contains("W est"))
        XCTAssertTrue(t.contains("37 other users"))
        XCTAssertTrue(t.contains("↑↓ 1-"))
        XCTAssertTrue(st.pv.onKey(UInt8(ascii: "m"), st.info))
        XCTAssertFalse(st.pv.onKey(UInt8(ascii: "n"), st.info))
        st.pv.scrollBy(5)
        XCTAssertEqual(st.pv.scroll, 5)
        st.pv.scrollBy(-100)
        XCTAssertEqual(st.pv.scroll, 0)
        st.pv.scrollBy(10_000)
        XCTAssertLessThanOrEqual(st.pv.scroll + st.pv.visible, 412)
        s.clipped = 0
        st.draw(s)
        XCTAssertEqual(s.clipped, 0)
        // classic does not ask
        st.style = .classic
        st.pv.wantProcs = false
        st.pv.wantSensors = false
        st.draw(s)
        XCTAssertFalse(st.pv.wantProcs || st.pv.wantSensors)
    }

    func testClicks() {
        let st = fakeState(true)
        let p0 = gPrivacy
        defer { gPrivacy = p0 }
        let s = Screen()
        s.resize(200, 55)
        st.draw(s)
        func hitOf(_ a: Act) -> Hit? { st.hits.items.first { $0.act == a } }
        guard let m = hitOf(.key(UInt8(ascii: "m"))) else { return XCTFail("no sort tag") }
        XCTAssertLessThan(m.y, s.h - 1)
        XCTAssertTrue(click(st, s, m.x + 1, m.y))
        XCTAssertEqual(st.pv.key, .mem)
        guard let ph = hitOf(.key(UInt8(ascii: "p"))) else { return XCTFail("no privacy hint") }
        XCTAssertEqual(ph.y, s.h - 1)
        XCTAssertTrue(click(st, s, ph.x, ph.y))
        XCTAssertEqual(gPrivacy, (p0 + 1) % 3)
        guard let bh = hitOf(.key(UInt8(ascii: "b"))) else { return XCTFail("no style hint") }
        _ = keys(st, "\u{1b}[<0;\(bh.x + 1);\(bh.y + 1)M\u{1b}[<32;\(bh.x + 1);\(bh.y)M\u{1b}[<0;\(bh.x + 1);\(bh.y + 1)m")
        XCTAssertEqual(st.style, .btop)
        _ = keys(st, "\u{1b}[<0;\(bh.x + 1);\(bh.y + 1)M\u{1b}[<0;\(ph.x + 1);\(ph.y + 1)m")
        XCTAssertEqual(st.style, .btop)
        XCTAssertTrue(click(st, s, bh.x, bh.y))
        XCTAssertEqual(st.style, .classic)
        XCTAssertFalse(click(st, s, 0, s.h - 1))
        XCTAssertFalse(st.quit)
        XCTAssertFalse(click(st, s, s.w / 2, s.h / 2))
    }

    func testTallPageScrolls() {
        let st = fakeState(true)
        let s = Screen()
        for (w, h) in [(40, 80), (50, 100), (200, 55), (120, 40), (100, 30)] {
            s.resize(w, h)
            st.draw(s)
            XCTAssertEqual(st.vmax, 0)
            XCTAssertFalse(keys(st, "\u{1b}[H"))
            XCTAssertFalse(keys(st, "\u{1b}[1;2B"))
        }
        s.resize(60, 40)
        st.vscroll = 0
        st.draw(s)
        XCTAssertGreaterThan(st.vmax, 0)
        XCTAssertEqual(st.vpage, 39)
        XCTAssertTrue(row(s, 39).contains("▼") && !row(s, 39).contains("▲"))
        XCTAssertTrue(keys(st, "\u{1b}[<65;5;3M"))
        XCTAssertEqual(st.vscroll, 3)
        XCTAssertTrue(keys(st, "\u{1b}[<64;5;3M"))
        XCTAssertEqual(st.vscroll, 0)
        XCTAssertFalse(keys(st, "\u{1b}[<64;5;3M"))
        _ = keys(st, "\u{1b}[F")
        XCTAssertEqual(st.vscroll, st.vmax)
        st.draw(s)
        XCTAssertTrue(row(s, 39).contains("▲") && !row(s, 39).contains("▼"))
        _ = keys(st, "\u{1b}[H")
        XCTAssertEqual(st.vscroll, 0)
        _ = keys(st, "\u{1b}[1;2B")
        XCTAssertEqual(st.vscroll, 1)
        _ = keys(st, "\u{1b}[6;2~")
        XCTAssertEqual(st.vscroll, min(1 + 38, st.vmax))
        _ = keys(st, "\u{1b}[H")
        st.draw(s)
        XCTAssertFalse(st.procsOnScreen)
        _ = keys(st, "\u{1b}[B")
        XCTAssertEqual(st.vscroll, 1)
        XCTAssertEqual(st.pv.scroll, 0)
        _ = keys(st, "\u{1b}[F")
        st.draw(s)
        XCTAssertTrue(st.procsOnScreen)
        guard let pr = st.hits.items.first(where: { $0.act == .procs }) else { return XCTFail("no procs") }
        XCTAssertTrue(keys(st, "\u{1b}[<65;\(pr.x + 3);\(pr.y + 2)M"))
        XCTAssertEqual(st.pv.scroll, 3)
        XCTAssertEqual(st.vscroll, st.vmax)
        _ = keys(st, "\u{1b}[B")
        XCTAssertEqual(st.pv.scroll, 4)
        _ = keys(st, "\u{1b}[A\u{1b}[A\u{1b}[A\u{1b}[A")
        XCTAssertEqual(st.pv.scroll, 0)
        XCTAssertEqual(st.vscroll, st.vmax)
        _ = keys(st, "\u{1b}[A")
        XCTAssertEqual(st.vscroll, st.vmax - 1)
        _ = keys(st, "\u{1b}[H")
        st.draw(s)
        XCTAssertNil(st.hits.items.first { $0.act == .key(UInt8(ascii: "m")) })
    }
}

final class FleetGridTests: XCTestCase {
    func testScrollMath() {
        let sizes = [(40, 80), (80, 24), (120, 40), (200, 60), (50, 100), (60, 40), (100, 10), (30, 5)]
        for n in [1, 16, 40, 100] {
            for (w, h) in sizes {
                let g0 = gridFor(w, h, n, 0)
                XCTAssertTrue(g0.vis >= 1 && g0.vis <= g0.rows)
                XCTAssertTrue(g0.rows * g0.cols >= n && (g0.rows - 1) * g0.cols < n)
                XCTAssertEqual((0..<g0.vis).map { g0.rowH($0) }.reduce(0, +), g0.avail)
                if g0.scrolls {
                    if g0.avail >= CARD_MIN { XCTAssertGreaterThanOrEqual(g0.rowH(g0.vis - 1), CARD_MIN) }
                    XCTAssertTrue(g0.footer)
                    XCTAssertEqual(g0.above, 0)
                    XCTAssertGreaterThan(g0.below(n), 0)
                    let ge = gridFor(w, h, n, 1 << 20)
                    XCTAssertEqual(ge.first, ge.rows - ge.vis)
                    XCTAssertEqual(ge.below(n), 0)
                    for sc in 0...ge.first {
                        let g = gridFor(w, h, n, sc)
                        let shown = min(n, (g.first + g.vis) * g.cols) - g.first * g.cols
                        XCTAssertEqual(n, g.above + shown + g.below(n))
                    }
                } else {
                    XCTAssertEqual(g0.below(n), 0)
                }
            }
        }
        XCTAssertFalse(gridFor(80, 24, 1, 0).scrolls)
        XCTAssertFalse(gridFor(200, 60, 16, 0).scrolls)
        let g = gridFor(80, 24, 100, 0)
        XCTAssertEqual(g.cols, 1)
        XCTAssertEqual(g.vis, 4)
        XCTAssertEqual(gridFor(80, 24, 100, 99).first, 96)
        XCTAssertEqual(gridFor(200, 60, 100, 0).cols, 2)
    }

    func testFleetFooterAndClicks() {
        let st = fakeState(false)
        for i in 1..<30 { st.hosts.append(Host(name: "h\(i)", addr: "/nonexistent-h")) }
        let f = Fleet(st.hosts)
        st.fleet = f
        st.showFleet = true
        let s = Screen()
        s.resize(80, 24)
        st.draw(s)
        XCTAssertTrue(f.grid.scrolls)
        _ = keys(st, "\u{1b}[<65;10;10M")
        XCTAssertEqual(f.scroll, 1)
        _ = keys(st, "\u{1b}[B")
        XCTAssertEqual(f.scroll, 2)
        _ = keys(st, "\u{1b}[6~")
        XCTAssertEqual(f.scroll, 2 + f.grid.vis - 1)
        _ = keys(st, "\u{1b}[F")
        XCTAssertEqual(f.scroll, f.grid.maxFirst)
        XCTAssertFalse(keys(st, "\u{1b}[<65;10;10M"))
        _ = keys(st, "\u{1b}[H")
        XCTAssertEqual(f.scroll, 0)
        let rh = f.grid.rowH(0)
        _ = keys(st, "\u{1b}[<0;5;\(rh + 2)M\u{1b}[<32;5;2M\u{1b}[<0;5;2m")
        XCTAssertEqual(f.scroll, 1)
        XCTAssertTrue(st.showFleet)
        st.draw(s)
        guard let more = st.hits.items.first(where: { $0.act == .nav(.pageDown) }) else { return XCTFail("no more count") }
        XCTAssertTrue(click(st, s, more.x, more.y))
        XCTAssertEqual(f.scroll, 1 + f.grid.vis - 1)
        _ = keys(st, "\u{1b}[F")
        st.draw(s)
        let last = st.hosts.count - 1
        guard let card = st.hits.items.first(where: { $0.act == .host(last) }) else { return XCTFail("no card") }
        XCTAssertTrue(click(st, s, card.x + 2, card.y + 1))
        XCTAssertFalse(st.showFleet)
        XCTAssertEqual(st.hostI, last)
        f.close()
    }

    func testFooterCountsHostsPastTheCap() {
        let hosts = (0..<(MAX_HOSTS + 4)).map { _ in Host(name: "h", addr: "/nonexistent") }
        let f = Fleet(hosts)
        XCTAssertEqual(f.extra, 4)
        let s = Screen()
        s.resize(200, 60)
        f.draw(s, "")
        XCTAssertTrue(row(s, 59).contains("+4 not shown"))
    }

    func testEveryAddressTried() {
        // a closed port on ::1 first, then a listener on 127.0.0.1
        let lfd = socket(AF_INET, SOCK_STREAM_, 0)
        defer { close(lfd) }
        var sa = sockaddr_in()
        sa.sin_family = sa_family_t(AF_INET)
        sa.sin_addr.s_addr = UInt32(0x7f000001).bigEndian
        var sl = socklen_t(MemoryLayout<sockaddr_in>.size)
        XCTAssertEqual(withUnsafePointer(to: &sa) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { cBind(lfd, $0, sl) } }, 0)
        XCTAssertEqual(listen(lfd, 4), 0)
        _ = withUnsafeMutablePointer(to: &sa) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { getsockname(lfd, $0, &sl) } }
        var sa6 = sockaddr_in6()
        sa6.sin6_family = sa_family_t(AF_INET6)
        sa6.sin6_port = sa.sin_port
        withUnsafeMutableBytes(of: &sa6.sin6_addr) { $0[15] = 1 }
        func store<T>(_ v: T) -> sockaddr_storage {
            var ss = sockaddr_storage()
            var vv = v
            withUnsafeMutableBytes(of: &ss) { d in withUnsafeBytes(of: &vv) { d.copyMemory(from: $0) } }
            return ss
        }
        let f = Fleet([Host(name: "x", addr: "localhost:1")])
        f.isOpen = true
        let h = f.hosts[0]
        h.addrs = [SockAddr(fam: AF_INET6, sa: store(sa6), len: socklen_t(MemoryLayout<sockaddr_in6>.size)),
                   SockAddr(fam: AF_INET, sa: store(sa), len: socklen_t(MemoryLayout<sockaddr_in>.size))]
        h.addrI = 0
        h.state = .connecting
        h.connectNext()
        let until = monoNs() + 3_000_000_000
        while h.conn == nil && h.state != .down && monoNs() < until {
            var pfds: [pollfd] = []
            f.fds(&pfds)
            if pfds.isEmpty { break }
            _ = poll(&pfds, nfds_t(pfds.count), 100)
            _ = f.handle(pfds[...])
        }
        XCTAssertNotNil(h.conn)
        XCTAssertEqual(h.state, .live)
        XCTAssertEqual(h.addrI, 1)
    }

    func testLookupsOffTheUIThread() {
        let f = Fleet([Host(name: "a", addr: "127.0.0.1:1"), Host(name: "b", addr: "127.0.0.1:2")])
        f.open()
        let until = monoNs() + 5_000_000_000
        while (f.hosts[0].state != .down || f.hosts[1].state != .down) && monoNs() < until {
            var pfds: [pollfd] = []
            f.fds(&pfds)
            _ = poll(&pfds, nfds_t(pfds.count), 20)
            _ = f.handle(pfds[...])
            _ = f.tick()
        }
        XCTAssertEqual(f.hosts[0].state, .down)
        XCTAssertNil(f.hosts[0].res)
        f.close()
    }

    func testReconnectedHostNotLiveBeforeData() {
        let f = Fleet([Host(name: "gpu-box", addr: "127.0.0.1:1")])
        let h = f.hosts[0]
        h.have = true
        h.liveSeen = true
        h.state = .live
        h.lastFrameNs = monoNs()
        let s = Screen()
        s.resize(80, 24)
        f.draw(s, "")
        XCTAssertTrue(screenText(s).contains("live"))
        var fds: [Int32] = [0, 0]
        XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM_, 0, &fds), 0)
        defer { close(fds[1]) }
        h.lost()
        h.established(fds[0])
        f.draw(s, "")
        XCTAssertTrue(screenText(s).contains("reconnected · waiting…"))
    }
}

final class FixupTests: XCTestCase {
    func testParseDumpSize() {
        XCTAssertTrue(parseDumpSize("120x40")! == (120, 40))
        XCTAssertTrue(parseDumpSize("0x0")! == (0, 0))
        for b in ["x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001"] { XCTAssertNil(parseDumpSize(b), b) }
    }

    func testCommandMayFollowOptions() {
        XCTAssertEqual(try splitArgs(["--config", "x.toml", "export", "--since", "1h", "cpu"]).get(), ["export", "cpu"])
        XCTAssertEqual(try splitArgs(["--no-mouse", "--dump=80x24"]).get(), [])
        if case .failure(let e) = splitArgs(["--bogus", "x"]) { XCTAssertEqual(e.index, 0) } else { XCTFail() }
    }

    func testCheckQuery() {
        XCTAssertNil(checkQuery(0, 3600, 1, ["cpu"]))
        XCTAssertEqual(checkQuery(10, 10, 1, []), "BadRange")
        XCTAssertEqual(checkQuery(0, 300_000, 1, []), "BadRange")
        XCTAssertEqual(checkQuery(0, 199_999, 1, (0..<10).map { "s\($0)" }), "TooLarge")
        XCTAssertEqual(checkQuery(Int64.min, 0, 1, []), "BadRange")
    }

    func testFsSuffixAlwaysFits() {
        let long = String(repeating: "a", count: 200)
        let l = fsSuffixed(long, 12)
        XCTAssertTrue(l.hasSuffix("-12"))
        XCTAssertLessThanOrEqual(l.utf8.count, 80)
        // a mount path over 1024 bytes is skipped, never cut
        let longPath = "/" + String(repeating: "p", count: 1100)
        let raw = Array("/dev/sda1 / ext4 rw 0 0\n/dev/sdb1 \(longPath) ext4 rw 0 0\n".utf8)
        let ms = fsParseMounts(raw) { _ in FsStat(bsize: 4096, blocks: 100, bfree: 50, bavail: 40) }
        XCTAssertEqual(ms.map { $0.mount }, ["/"])
    }
}
