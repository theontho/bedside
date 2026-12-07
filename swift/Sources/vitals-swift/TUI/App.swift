// The TUI's event loop, the text dump (--dump WxH) and the entry point.

final class TApp {
    let scr = Screen()
    let st: TState
    var frames: UInt64 = 0
    var bytesOut: UInt64 = 0
    let term = Term()

    init(_ st: TState) { self.st = st }

    /// Draw and flush now (connect progress, before the event loop runs).
    func paintNow() {
        if !st.tty { return }
        let (w, h) = term.size()
        if w != scr.w || h != scr.h { scr.resize(w, h) }
        st.draw(scr)
        bytesOut += UInt64(scr.flush(1))
    }

    func run() {
        term.enter()
        st.tty = true
        st.paintNow = { [unowned self] in self.paintNow() }
        runLoop()
        st.paintNow = nil
        term.leave()
    }

    private func runLoop() {
        var p: [Int32] = [-1, -1]
        if pipe(&p) != 0 { return }
        for fd in p {
            setNonblocking(fd, true)
            setCloexec(fd)
        }
        let wakeR = p[0], wakeW = p[1]
        installSignals(wakeW)
        defer {
            gSig[1] = -1
            closeFd(wakeR)
            closeFd(wakeW)
        }
        st.connectHost()
        var nextLocalNs = monoNs() + 300_000_000
        var dirty = true
        var lastAgeS: Int64 = 0
        var kb = [UInt8](repeating: 0, count: 64)
        var pfds: [pollfd] = []
        pfds.reserveCapacity(3 + MAX_HOSTS)
        while !st.quit && gSig[0] == 0 {
            let (w, h) = term.size()
            if w != scr.w || h != scr.h {
                scr.resize(w, h)
                dirty = true
                if st.mode != .live { st.zDirty = true }
            }
            if st.mode != .live && (st.zDirty || monoNs() &- st.zLastNs > 30_000_000_000) {
                st.refreshZoom(graphWidth(scr.w), scr.w)
            }
            if !st.haveData && st.conn != nil && !st.slowPainted && monoNs() > st.connectNs && monoNs() - st.connectNs > 10_000_000_000 {
                st.slowPainted = true
                dirty = true
            }
            if (st.cachedAt != 0 || st.jobs.cachedAt != 0 || st.showFleet) && now() != lastAgeS {
                lastAgeS = now()
                dirty = true
            }
            if dirty {
                st.draw(scr)
                bytesOut += UInt64(scr.flush(1))
                frames += 1
                dirty = false
            }
            pfds.removeAll(keepingCapacity: true)
            pfds.append(pollfd(fd: 0, events: Int16(POLLIN), revents: 0))
            pfds.append(pollfd(fd: wakeR, events: Int16(POLLIN), revents: 0))
            pfds.append(pollfd(fd: st.conn?.fd ?? -1, events: Int16(POLLIN), revents: 0))
            var timeout: Int32 = 1000
            if let f = st.fleet {
                f.fds(&pfds)
                timeout = Swift.min(timeout, f.timeoutMs())
            }
            if st.local != nil {
                let n = monoNs()
                timeout = nextLocalNs > n ? Int32(clamping: (nextLocalNs - n) / 1_000_000 + 1) : 0
            }
            if st.reconnectAtNs != 0 {
                let n = monoNs()
                let until: Int32 = st.reconnectAtNs > n ? Int32(clamping: (st.reconnectAtNs - n) / 1_000_000 + 1) : 0
                timeout = Swift.min(timeout, until)
            }
            _ = poll(&pfds, nfds_t(pfds.count), timeout)
            let r0 = Int32(pfds[0].revents)
            if r0 & Int32(POLLHUP | POLLERR | POLLNVAL) != 0 && r0 & Int32(POLLIN) == 0 { break }
            if r0 & Int32(POLLIN) != 0 {
                let n = kb.withUnsafeMutableBytes { read(0, $0.baseAddress, 64) }
                if n <= 0 { break }
                if st.onKeys(kb[0..<n]) { dirty = true }
                if st.wantConnect {
                    st.wantConnect = false
                    st.connectHost()
                }
            }
            if Int32(pfds[1].revents) & Int32(POLLIN) != 0 {
                _ = kb.withUnsafeMutableBytes { read(wakeR, $0.baseAddress, 64) }
                dirty = true
            }
            let net = Int32(pfds[2].revents)
            let showFleet = st.showFleet
            if let f = st.fleet {
                if f.handle(pfds[3...]) && showFleet { dirty = true }
                if f.tick() && showFleet { dirty = true }
            }
            if let cn = st.conn, cn.broken {
                st.connLost("closed")
                dirty = true
            }
            if net & Int32(POLLIN | POLLHUP) != 0, let cn = st.conn {
                do {
                    if try cn.fill(0) {
                        st.lastFrameNs = monoNs()
                        st.drainFrames()
                    } else {
                        st.connLost("closed")
                    }
                } catch ConnError.timeout {
                } catch {
                    st.connLost("closed")
                }
                dirty = true
            }
            if st.conn != nil {
                let quiet = Swift.max(3 * UInt64(st.intervalS) * 1_000_000_000, 10_000_000_000)
                let n = monoNs()
                if n > st.lastFrameNs && n - st.lastFrameNs > quiet {
                    st.connLost("went silent")
                    dirty = true
                }
            }
            if st.reconnectAtNs != 0 && monoNs() >= st.reconnectAtNs {
                st.reconnectAtNs = 0
                st.connectHost()
                dirty = true
            }
            if st.local != nil && monoNs() >= nextLocalNs {
                st.localSample()
                nextLocalNs = monoNs() + UInt64(st.intervalS) * 1_000_000_000
                dirty = true
            }
            if st.showJobs, let cn = st.conn { st.jobs.maybeRequest(cn) }
        }
    }

    /// Render one frame as text (tests and screenshots).
    func dump(_ spec: String, _ ansi: Bool) -> Int32 {
        // errors as the Zig build reports them (an error name, exit 1)
        let parts = spec.split(separator: "x", maxSplits: 1, omittingEmptySubsequences: false)
        if parts.count != 2 { return dumpErr("BadSize") }
        guard let w = parseUsize(parts[0]), let h = parseUsize(parts[1]) else {
            return dumpErr(parts.allSatisfy({ $0.utf8.allSatisfy { $0 >= 48 && $0 <= 57 || $0 == 45 || $0 == 43 } && !$0.isEmpty }) ? "Overflow" : "InvalidCharacter")
        }
        // a row must fit the Zig build's line buffer
        if w > 900 || h > 1000 { return dumpErr("BadSize") }
        scr.resize(w, h)
        if st.showFleet {
            st.fleet?.gather(3000)
        } else {
            st.connectHost()
            let until = monoNs() + 2_500_000_000
            while monoNs() < until {
                if st.local != nil {
                    st.localSample()
                    sleepMs(Int(st.intervalS) * 1000)
                } else if let cn = st.conn {
                    if st.showJobs { st.jobs.maybeRequest(cn) }
                    _ = try? cn.fill(200)
                    st.drainFrames()
                } else {
                    sleepMs(100)
                }
            }
        }
        if st.mode != .live {
            st.refreshZoom(graphWidth(w), w)
            let tEnd = monoNs() + 3_000_000_000
            while st.z.n == 0 && monoNs() < tEnd {
                guard let cn = st.conn else { break }
                _ = try? cn.fill(200)
                st.drainFrames()
            }
        }
        st.draw(scr)
        var out: [UInt8] = []
        out.reserveCapacity(w * h * 4 + 64)
        for y in 0..<h {
            var cur: Style? = nil
            let start = out.count
            for x in 0..<w {
                let c = scr.back[y * w + x]
                if ansi && cur != c.st {
                    Screen.sgr(&out, c.st)
                    cur = c.st
                }
                appendScalar(&out, c.ch)
            }
            if ansi {
                out.append(contentsOf: [27, 91, 48, 109])
            } else {
                while out.count > start && out.last == 32 { out.removeLast() }
            }
            out.append(10)
            if out.count > 1 << 20 {
                _ = writeAll(1, out)
                out.removeAll(keepingCapacity: true)
            }
        }
        out.append(contentsOf: Array("----\n".utf8))
        _ = writeAll(1, out)
        return 0
    }
}

private func dumpErr(_ name: String) -> Int32 {
    eprint("error: \(name)\n")
    return 1
}

/// Zig's parseInt(usize): digits with an optional '+'; '-' or too many digits overflow.
private func parseUsize(_ s: Substring) -> Int? {
    var t = s
    if t.hasPrefix("+") { t = t.dropFirst() }
    if t.isEmpty || !t.utf8.allSatisfy({ $0 >= 48 && $0 <= 57 }) { return nil }
    return Int(t)
}

func tuiMain(_ cfg: Config, _ host: String?, _ opts: TUIOptions) -> Int32 {
    gTruecolor = opts.dumpAnsi || detectTruecolor()
    loadBtopTheme(cfg.btopTheme)
    let st = TState(cfg)
    st.netSync = gBOpts.netSync
    gPrivacy = Swift.min(opts.privacy, 2)
    if let s = opts.style { st.style = s == "classic" ? .classic : .btop }
    st.hosts.append(Host(name: "local", addr: cfg.socket))
    var selfName: String? = nil
    for h in cfg.hosts {
        if isLocalAddr(h.addr) {
            selfName = h.name
            continue
        }
        st.hosts.append(h)
    }
    if let h = host {
        var found = selfName == h
        for (i, x) in st.hosts.enumerated() where x.name == h {
            st.hostI = i
            found = true
        }
        if !found {
            st.hosts.append(Host(name: h, addr: h))
            st.hostI = st.hosts.count - 1
        }
    }
    if opts.fleet { st.toggleFleet() }
    if opts.dumpZoom > 4 {
        eprint("\(PROG): --zoom takes 0 to 4\n")
        return 2
    }
    let app = TApp(st)
    if let spec = opts.dumpSpec {
        if opts.dumpZoom > 0 { st.mode = ZMode(rawValue: Int(opts.dumpZoom))! }
        st.showJobs = opts.dumpJobs
        return app.dump(spec, opts.dumpAnsi)
    }
    let t0 = monoNs()
    app.run()
    if getenvStr("VITALS_STATS") != nil {
        let (cpuUs, rss) = rusageSelf()
        let wallS = Double(monoNs() - t0) / 1e9
        eprint("tui: \(zf(wallS, 1))s wall, \(cpuUs / 1000) ms CPU (\(zf(Double(cpuUs) / 1e4 / wallS, 3))% of a core), max RSS \(rss) KiB, \(app.frames) frames, \(app.bytesOut) bytes out\n")
    }
    return 0
}
