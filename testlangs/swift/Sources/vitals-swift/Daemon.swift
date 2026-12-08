// `vitals-swift daemon`: sample every interval, append to the store, serve the
// read-only API on a Unix socket and optional TCP listeners. One thread runs
// everything (poll loop); only the smart plug has its own thread.

let VERSION = "0.1.0"
let MAX_CLIENTS = 64
/// Requests are not answered while more than this much output is unread;
/// one answer (at most MAX_FRAME) may go beyond it.
let MAX_OUT = 8 << 20
/// A client whose unread output passes this is dropped (a stalled
/// subscriber is dropped at MAX_OUT).
let MAX_OUT_HARD = MAX_OUT + Int(MAX_FRAME) + (1 << 20)
/// A client that has not subscribed and has neither sent a request nor
/// taken output for this long is closed.
let IDLE_NS: UInt64 = 30_000_000_000
private let LISTEN_RETRY_NS: UInt64 = 30_000_000_000

/// Set from the signal handler; read by the main loop.
private var stopFlag: sig_atomic_t = 0

func installSignals() {
    signal(SIGTERM) { _ in stopFlag = 1 }
    signal(SIGINT) { _ in stopFlag = 1 }
    signal(SIGPIPE, SIG_IGN)
}

func stopping() -> Bool { stopFlag != 0 }

/// Exclusive lock on <data>/lock (held while the returned fd stays open).
func lockDataDir(_ cfg: Config) throws -> Int32 {
    try mkdirp(cfg.dataDir)
    let fd = open(joinPath(cfg.dataDir, "lock"), O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
    if fd < 0 { throw VError.last }
    if flock(fd, LOCK_EX | LOCK_NB) != 0 {
        close(fd)
        throw VError("AlreadyRunning")
    }
    return fd
}

final class Client {
    let fd: Int32
    let tcp: Bool
    var inbuf: [UInt8] = []
    var out: [UInt8] = []
    var outStart = 0
    var subscribed = false
    var dirGen = UInt32.max
    var dead = false
    /// last accept, complete request or successful write (monotonic ns)
    var activeNs: UInt64

    init(fd: Int32, tcp: Bool, now: UInt64) {
        self.fd = fd
        self.tcp = tcp
        activeNs = now
    }
    deinit { close(fd) }

    var pending: Int { out.count - outStart }

    /// Write as much buffered output as the socket takes.
    func flush() {
        while pending > 0 {
            let n = out.withUnsafeBytes { write(fd, $0.baseAddress! + outStart, pending) }
            if n > 0 {
                outStart += n
                activeNs = monoNs()
                continue
            }
            if n < 0 && (errno == EAGAIN || errno == EINTR) { break }
            dead = true
            return
        }
        if outStart == out.count {
            out.removeAll(keepingCapacity: true)
            outStart = 0
        } else if outStart >= 1 << 20 {
            out.removeSubrange(0..<outStart)
            outStart = 0
        }
        if pending > MAX_OUT_HARD { dead = true }
    }

    /// Read what the socket has, keeping at most one full request frame
    /// buffered beyond what has been answered. While the unread output is
    /// over MAX_OUT nothing is read (back-pressure).
    func readInput() {
        var buf = [UInt8](repeating: 0, count: 16384)
        let maxIn = 4 + Int(MAX_REQUEST)
        while pending <= MAX_OUT && inbuf.count < maxIn {
            let room = min(buf.count, maxIn - inbuf.count)
            let n = buf.withUnsafeMutableBytes { read(fd, $0.baseAddress!, room) }
            if n == 0 {
                dead = true
                return
            }
            if n < 0 {
                if errno == EAGAIN || errno == EINTR { break }
                dead = true
                return
            }
            inbuf.append(contentsOf: buf[0..<n])
            // whole frames are taken out by nextFrame between reads
            if inbuf.count >= 4 {
                let len = Int(le32(inbuf, 0))
                if len == 0 || len > Int(MAX_REQUEST) {
                    dead = true
                    return
                }
                if inbuf.count >= 4 + len { break }
            }
        }
    }

    /// The next complete request (type, payload, size), if the client may be
    /// answered now (its unread output is at most MAX_OUT).
    func nextFrame() -> (ty: UInt8, payload: [UInt8], size: Int)? {
        if dead || pending > MAX_OUT || inbuf.count < 4 { return nil }
        let len = Int(le32(inbuf, 0))
        if len == 0 || len > Int(MAX_REQUEST) {
            dead = true
            return nil
        }
        if inbuf.count < 4 + len { return nil }
        return (inbuf[4], Array(inbuf[5..<(4 + len)]), 4 + len)
    }

    func consume(_ size: Int) {
        inbuf.removeSubrange(0..<size)
        activeNs = monoNs()
    }
}

/// The connected clients: the 64-slot limit, idle sweep and eviction.
final class ClientSet {
    var clients: [Client] = []

    /// Serve a new connection. When all slots are taken, the client idle
    /// longest (not subscribed) makes room; if every client is subscribed,
    /// the new one is closed (returns false).
    @discardableResult
    func add(fd: Int32, tcp: Bool, now: UInt64) -> Bool {
        reap()
        if clients.count >= MAX_CLIENTS {
            var best: Int? = nil
            for (i, c) in clients.enumerated() where !c.subscribed {
                if best == nil || c.activeNs < clients[best!].activeNs { best = i }
            }
            guard let victim = best else {
                close(fd)
                return false
            }
            clients.remove(at: victim)
        }
        setCloexec(fd)
        setNonblocking(fd, true)
        clients.append(Client(fd: fd, tcp: tcp, now: now))
        return true
    }

    /// Close clients that have not subscribed and have been idle for
    /// IDLE_NS (no request, no output taken).
    func sweepIdle(_ now: UInt64) {
        for c in clients where !c.subscribed && (now >= c.activeNs ? now - c.activeNs : 0) >= IDLE_NS { c.dead = true }
    }

    func reap() { clients.removeAll { $0.dead } }
}

private func listenUnix(_ path: String) throws -> Int32 {
    // a stale socket from a crashed daemon: remove it if nobody answers
    if let fd = try? connectUnix(path) {
        close(fd)
        throw VError("AlreadyRunning")
    }
    unlink(path)
    try mkdirp(dirname(path))
    let fd = socket(AF_UNIX, SOCK_STREAM_, 0)
    if fd < 0 { throw VError.last }
    setCloexec(fd)
    var sa = sockaddr_un()
    sa.sun_family = sa_family_t(AF_UNIX)
    let p = Array(path.utf8)
    if p.count >= MemoryLayout.size(ofValue: sa.sun_path) {
        close(fd)
        throw VError("NameTooLong")
    }
    withUnsafeMutableBytes(of: &sa.sun_path) { raw in
        for (i, c) in p.enumerated() { raw[i] = c }
        raw[p.count] = 0
    }
    let r = withUnsafePointer(to: &sa) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
    }
    if r != 0 || chmod(path, 0o600) != 0 || listen(fd, 64) != 0 {
        let e = errno
        close(fd)
        throw VError.errno(e)
    }
    setNonblocking(fd, true)
    return fd
}

/// Bind a numeric "ip:port" (or "[v6]:port", port defaults to 7777).
func listenTcp(_ addr: String) throws -> Int32 {
    let (host, port) = splitHostPort(addr, PORT_DEFAULT)
    var hints = addrinfo()
    hints.ai_socktype = SOCK_STREAM_
    hints.ai_flags = AI_NUMERICHOST | AI_PASSIVE
    var res: UnsafeMutablePointer<addrinfo>? = nil
    if getaddrinfo(host, String(port), &hints, &res) != 0 || res == nil { throw VError("Resolve") }
    defer { freeaddrinfo(res) }
    let ai = res!
    let fd = socket(ai.pointee.ai_family, SOCK_STREAM_, 0)
    if fd < 0 { throw VError.last }
    setCloexec(fd)
    var one: Int32 = 1
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, socklen_t(MemoryLayout<Int32>.size))
    if bind(fd, ai.pointee.ai_addr, ai.pointee.ai_addrlen) != 0 || listen(fd, 64) != 0 {
        let e = errno
        close(fd)
        throw VError.errno(e)
    }
    setNonblocking(fd, true)
    return fd
}

final class Daemon {
    let cfg: Config
    let reg = Registry()
    let db: DB
    let col: Collector
    let sample = Sample()
    var jobs: JobTracker?
    var plug: Plug?
    private var listeners: [Int32] = []
    private var tcpListener: [Bool] = []
    private let server = ClientSet()
    private var clients: [Client] { server.clients }
    private var socketPath = ""
    private var info: [UInt8] = []
    let host = hostname()
    private let lockFd: Int32
    private var lastInfoNs: UInt64 = 0
    var ticks: UInt64 = 0
    var sampleNsTotal: UInt64 = 0
    /// TCP listen addresses that failed to bind (e.g. at boot before the
    /// tailnet address exists, or port in use); retried every 30 s.
    private var pendingListen: [String] = []
    private var lastListenTryNs: UInt64 = 0
    /// process panel: scanned every tick while a client asked within 10 s
    private let procs = ProcScanner()
    private var procsUntilNs: UInt64 = 0
    /// CPU package power over the current scan window (energy split)
    private var procsW = PowerMean()

    init(_ cfg: Config) throws {
        self.cfg = cfg
        lockFd = try lockDataDir(cfg)
        db = try DB(cfg.dataDir, cfg.tiers)
        db.syncEveryNs = UInt64(cfg.fsyncSeconds) * 1_000_000_000
        col = try Collector(reg)
        if !cfg.plug.url.isEmpty {
            do {
                plug = try Plug(cfg.plug, reg)
            } catch {
                elog("plug: \(error)")
            }
        }
        if isLinux && cfg.jobs { jobs = try JobTracker(cfg) }
    }

    deinit {
        db.close()
        jobs?.shutdown()
        if !socketPath.isEmpty { unlink(socketPath) }
        for l in listeners { close(l) }
        close(lockFd)
    }

    var seriesCount: Int { reg.count }

    private func buildInfo() {
        var s = "host=\(host)\nversion=\(VERSION)\nproto=\(PROTO_VERSION)\ninterval=\(cfg.interval)\nsource=daemon\nimpl=\(IMPL)\n"
        col.info(&s)
        if let p = cfg.pricePerKwh { s += "price_per_kwh=\(zf(p))\ncurrency=\(cfg.currency)\n" }
        s += "baseline_watts=\(zf(cfg.baselineWatts))\npsu_efficiency=\(zf(cfg.psuEfficiency))\n"
        if jobs != nil { s += "jobs=1\n" }
        s += "procs=\(procs.keysText)\n"
        info = Array(s.utf8)
    }

    func run() throws {
        let t0 = now()
        try db.recover(reg, t0)
        do {
            listeners.append(try listenUnix(cfg.socket))
            tcpListener.append(false)
            socketPath = cfg.socket
        } catch let e as VError {
            elog("cannot listen on \(cfg.socket): \(e)")
            if e.name == "AlreadyRunning" { throw e }
        }
        for addr in cfg.listen {
            do {
                listeners.append(try listenTcp(addr))
                tcpListener.append(true)
            } catch {
                elog("cannot listen on \(addr): \(error); retrying every 30 s")
                pendingListen.append(addr)
            }
        }
        lastListenTryNs = monoNs()
        // prime rate counters
        sample.reset(reg.count, t0)
        col.sample(reg, sample)
        buildInfo()
        lastInfoNs = monoNs()
        let iv = Int64(cfg.interval) * 1_000_000_000
        var nextNs = divFloor(nowNs(), iv) * iv + iv
        var pfds: [pollfd] = []
        while !stopping() {
            let waitNs = nextNs - nowNs()
            if waitNs <= 0 {
                let t = divFloor(nextNs, 1_000_000_000)
                do {
                    try tick(t)
                } catch {
                    elog("tick failed: \(error)")
                }
                nextNs += iv
                let behind = nowNs() - nextNs
                if behind > 0 { nextNs += divFloor(behind, iv) * iv + iv }
                continue
            }
            pfds.removeAll(keepingCapacity: true)
            for l in listeners { pfds.append(pollfd(fd: l, events: Int16(POLLIN), revents: 0)) }
            for c in clients {
                // over the output cap: only write until the client catches up
                var ev: Int16 = c.pending > MAX_OUT ? 0 : Int16(POLLIN)
                if c.pending > 0 { ev |= Int16(POLLOUT) }
                pfds.append(pollfd(fd: c.fd, events: ev, revents: 0))
            }
            let ms = Int32(min(waitNs / 1_000_000 + 1, 1000))
            let n = poll(&pfds, nfds_t(pfds.count), ms)
            server.sweepIdle(monoNs())
            if n <= 0 {
                server.reap()
                continue
            }
            let nl = listeners.count
            // clients first: accepting may evict one and reorder the list
            let ncl = pfds.count - nl
            let cls = clients
            for i in 0..<ncl {
                let re = pfds[nl + i].revents
                let c = cls[i]
                if re & Int16(POLLIN | POLLHUP | POLLERR) != 0 { readClient(c) }
                if re & Int16(POLLOUT) != 0 {
                    c.flush()
                    // requests held back by the output cap
                    answer(c)
                }
                // the peer is gone while output is held back: nothing to read
                if re & Int16(POLLHUP | POLLERR) != 0 && c.pending > MAX_OUT { c.dead = true }
            }
            server.reap()
            for i in 0..<nl where pfds[i].revents & Int16(POLLIN) != 0 { accept(i) }
        }
        db.sync()
    }

    private func accept(_ li: Int) {
        while true {
            let fd = Glibc_accept(listeners[li])
            if fd < 0 { return }
            if tcpListener[li] { setNoDelay(fd) }
            server.add(fd: fd, tcp: tcpListener[li], now: monoNs())
        }
    }

    private func retryListeners() {
        var still: [String] = []
        for addr in pendingListen {
            if let l = try? listenTcp(addr) {
                elog("now listening on \(addr)")
                listeners.append(l)
                tcpListener.append(true)
            } else {
                still.append(addr)
            }
        }
        pendingListen = still
    }

    private func tick(_ t: Int64) throws {
        let t0 = monoNs()
        sample.reset(reg.count, t)
        col.sample(reg, sample)
        plug?.sample(sample)
        jobs?.tick(t, col)
        // processes: while asked, every 2 s, or 4 s on hosts with many
        // processes (nextProcPeriod; a scan reads a file or two per process:
        // ~5 ms for 600 processes)
        if monoNs() < procsUntilNs {
            procsW.add(cpuWatts())
            let mn = monoNs()
            if procs.due(mn, 100_000_000) { procs.scan(mn, procsW.take(cpuWatts())) }
        }
        // nobody is asking any more: drop the kept /proc fds and old readings
        if monoNs() >= procsUntilNs && procs.lastNs != 0 {
            procs.reset()
            procsW = PowerMean()
        }
        // a series registered after reset() but never set must still get an id slot
        if sample.vals.count < reg.count {
            sample.vals.append(contentsOf: repeatElement(MISSING, count: reg.count - sample.vals.count))
        }
        try db.append(reg, t, sample.vals)
        sampleNsTotal += monoNs() - t0
        ticks += 1
        if !pendingListen.isEmpty && monoNs() - lastListenTryNs >= LISTEN_RETRY_NS {
            lastListenTryNs = monoNs()
            retryListeners()
        }
        if monoNs() - lastInfoNs > 60_000_000_000 {
            buildInfo()
            lastInfoNs = monoNs()
        }
        // live stream
        let generation = reg.generation
        var dir: [UInt8] = []
        var live: [UInt8] = []
        for c in clients where c.subscribed && !c.dead {
            // a subscriber that stopped reading
            if c.pending > MAX_OUT {
                c.dead = true
                continue
            }
            if c.dirGen != generation {
                if dir.isEmpty { writeDirectory(&dir) }
                c.out.append(contentsOf: dir)
                c.dirGen = generation
            }
            if live.isEmpty { writeLive(&live) }
            c.out.append(contentsOf: live)
            c.flush()
        }
        server.reap()
    }

    /// CPU package power for the Linux per-process energy estimate.
    private func cpuWatts() -> Double? {
        for name in ["p.pkg", "p.apu.cpu"] {
            guard let id = reg.find(name) else { continue }
            let v = sample.get(id)
            if v == MISSING { continue }
            return Double(v) / Double(reg.list[id].scale)
        }
        return nil
    }

    /// Answer a process request. A cold start (nobody asked in the last
    /// 10 s) scans once and answers without rates (window=0); clients ask
    /// again a second later. The daemon never sleeps for a client.
    private func answerProcs(_ c: Client, _ payload: [UInt8]) {
        var r = Reader(payload)
        let kraw = (try? r.byte()) ?? 0
        let n = (try? r.u16le()) ?? 20
        var key = ProcKey(rawValue: kraw) ?? .cpu
        if Int(kraw) >= PROC_KEY_NAMES.count || !procs.keys[Int(kraw)] { key = .cpu }
        let nowV = monoNs()
        if key == .net { procs.wantNet(nowV) }
        if nowV >= procsUntilNs || procs.lastNs == 0 {
            procs.reset()
            procsW = PowerMean()
            procs.scan(nowV, cpuWatts())
        } else if procs.due(nowV, 0) {
            // a request before the next tick: fresh rates
            procs.scan(nowV, procsW.take(cpuWatts()))
        }
        procsUntilNs = monoNs() + 10_000_000_000
        let args = cfg.procArgs == "all" ? true : cfg.procArgs == "none" ? false : !c.tcp
        let at = frameBegin(&c.out, Resp.procs)
        procs.write(&c.out, key: key, n: max(Int(n), 1), args: args)
        frameEnd(&c.out, at)
    }

    private func writeDirectory(_ b: inout [UInt8]) {
        let at = frameBegin(&b, Resp.directory)
        b.u32le(reg.generation)
        let n = min(reg.count, 65535)
        b.u16le(UInt16(n))
        for s in reg.list.prefix(n) {
            str16(&b, s.name)
            b.u32le(s.scale)
        }
        frameEnd(&b, at)
    }

    private func writeLive(_ b: inout [UInt8]) {
        let at = frameBegin(&b, Resp.live)
        b.i64le(sample.t)
        let n = min(sample.vals.count, 65535)
        b.u16le(UInt16(n))
        for v in sample.vals.prefix(n) { b.i32le(v == MISSING ? NONE32 : clamp32(v)) }
        frameEnd(&b, at)
    }

    private func readClient(_ c: Client) {
        while !c.dead {
            let before = c.inbuf.count
            c.readInput()
            answer(c)
            // stop when the socket had nothing new or output is over the cap
            if c.inbuf.count == before || c.pending > MAX_OUT { break }
        }
    }

    /// Answer buffered requests while the client's unread output allows.
    private func answer(_ c: Client) {
        while let f = c.nextFrame() {
            if let e = handle(c, f.ty, f.payload) {
                let at = frameBegin(&c.out, Resp.err)
                c.out.append(contentsOf: e.utf8)
                frameEnd(&c.out, at)
            }
            c.consume(f.size)
        }
        c.flush()
    }

    /// Answer one request into the client's output; an error name becomes an 'E' frame.
    private func handle(_ c: Client, _ ty: UInt8, _ payload: [UInt8]) -> String? {
        switch ty {
        case Req.info:
            let at = frameBegin(&c.out, Resp.info)
            c.out.append(contentsOf: info)
            frameEnd(&c.out, at)
        case Req.subscribe:
            c.subscribed = true
            writeDirectory(&c.out)
            c.dirGen = reg.generation
            if sample.t != 0 { writeLive(&c.out) }
        case Req.query:
            var r = Reader(payload)
            guard let start = try? r.i64le(), let stop = try? r.i64le(), let step0 = try? r.u32le(), let n = try? r.u16le() else {
                return "Corrupt"
            }
            // names first, then the range (as Zig main's checkQuery)
            var names: [String] = []
            for _ in 0..<n {
                guard let s = try? r.str16() else { return "Corrupt" }
                names.append(s)
            }
            if let e = checkQuery(start, stop, step0, names) { return e }
            let step = max(step0, 1)
            let res = db.query(reg, names, start, stop, step)
            encodeResult(&c.out, res)
        case Req.jobs:
            var r = Reader(payload)
            let since = (try? r.i64le()) ?? 0
            let at = frameBegin(&c.out, Resp.jobs)
            var s = ""
            if let j = jobs {
                j.writeJSON(&s, since)
            } else {
                s = "{\"live\":[],\"done\":[]}"
            }
            c.out.append(contentsOf: s.utf8)
            frameEnd(&c.out, at)
        case Req.jobSeries:
            var r = Reader(payload)
            guard let key = try? r.str16() else { return "Corrupt" }
            guard let j = jobs else { return "NoJobs" }
            encodeResult(&c.out, j.series(key))
        case Req.procs:
            answerProcs(c, payload)
        case Req.sensors:
            let at = frameBegin(&c.out, Resp.sensors)
            c.out.append(contentsOf: "t=\(sample.t)\n\n".utf8)
            col.sensorList(reg, sample, &c.out)
            frameEnd(&c.out, at)
        default:
            return "UnknownRequest"
        }
        return nil
    }
}

@inline(__always) private func Glibc_accept(_ fd: Int32) -> Int32 {
    accept(fd, nil, nil)
}

func daemonMain(_ cfg: Config) -> Int32 {
    installSignals()
    let d: Daemon
    do {
        d = try Daemon(cfg)
    } catch let e as VError where e.name == "AlreadyRunning" {
        elog("another daemon already uses \(cfg.dataDir)")
        return 1
    } catch {
        elog("\(error)")
        return 1
    }
    elog("daemon on \(d.host): \(d.seriesCount) series, data in \(cfg.dataDir), socket \(cfg.socket)")
    do {
        try d.run()
    } catch {
        return 1
    }
    elog("stopping after \(d.ticks) samples (avg \(d.ticks == 0 ? 0 : d.sampleNsTotal / d.ticks / 1000) us/sample)")
    return 0
}
