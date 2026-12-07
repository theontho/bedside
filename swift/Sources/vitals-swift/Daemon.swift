// `vitals-swift daemon`: sample every interval, append to the store, serve the
// read-only API on a Unix socket and optional TCP listeners. One thread runs
// everything (poll loop); only the smart plug has its own thread.

let VERSION = "0.1.0"
private let MAX_CLIENTS = 64
private let MAX_OUT = 8 << 20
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

private final class Client {
    let fd: Int32
    var inbuf: [UInt8] = []
    var out: [UInt8] = []
    var outStart = 0
    var subscribed = false
    var dirGen = UInt32.max
    var dead = false

    init(fd: Int32) { self.fd = fd }
    deinit { close(fd) }

    var pending: Int { out.count - outStart }

    /// Write as much buffered output as the socket takes.
    func flush() {
        while pending > 0 {
            let n = out.withUnsafeBytes { write(fd, $0.baseAddress! + outStart, pending) }
            if n > 0 {
                outStart += n
                continue
            }
            if n < 0 && (errno == EAGAIN || errno == EINTR) { break }
            dead = true
            return
        }
        if outStart > 0 && (outStart == out.count || outStart > 1 << 16) {
            out.removeSubrange(0..<outStart)
            outStart = 0
        }
        if pending > MAX_OUT { dead = true }
    }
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
    private var clients: [Client] = []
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
        info = Array(s.utf8)
    }

    func run() throws {
        let t0 = now()
        try db.recover(reg, t0)
        do {
            listeners.append(try listenUnix(cfg.socket))
            socketPath = cfg.socket
        } catch let e as VError {
            elog("cannot listen on \(cfg.socket): \(e)")
            if e.name == "AlreadyRunning" { throw e }
        }
        for addr in cfg.listen {
            do {
                listeners.append(try listenTcp(addr))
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
                pfds.append(pollfd(fd: c.fd, events: Int16(POLLIN) | (c.pending > 0 ? Int16(POLLOUT) : 0), revents: 0))
            }
            let ms = Int32(min(waitNs / 1_000_000 + 1, 1000))
            let n = poll(&pfds, nfds_t(pfds.count), ms)
            if n <= 0 { continue }
            let nl = listeners.count
            for i in 0..<nl where pfds[i].revents & Int16(POLLIN) != 0 { accept(i) }
            let ncl = pfds.count - nl
            for i in 0..<ncl {
                let re = pfds[nl + i].revents
                if re & Int16(POLLIN | POLLHUP | POLLERR) != 0 { readClient(i) }
                if re & Int16(POLLOUT) != 0 { clients[i].flush() }
            }
            clients.removeAll { $0.dead }
        }
        db.sync()
    }

    private func accept(_ li: Int) {
        while true {
            let fd = Glibc_accept(listeners[li])
            if fd < 0 { return }
            if clients.count >= MAX_CLIENTS {
                close(fd) // dropped
                continue
            }
            setCloexec(fd)
            setNonblocking(fd, true)
            setNoDelay(fd)
            clients.append(Client(fd: fd))
        }
    }

    private func retryListeners() {
        var still: [String] = []
        for addr in pendingListen {
            if let l = try? listenTcp(addr) {
                elog("now listening on \(addr)")
                listeners.append(l)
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
            if c.dirGen != generation {
                if dir.isEmpty { writeDirectory(&dir) }
                c.out.append(contentsOf: dir)
                c.dirGen = generation
            }
            if live.isEmpty { writeLive(&live) }
            c.out.append(contentsOf: live)
            c.flush()
        }
        clients.removeAll { $0.dead }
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

    private func readClient(_ i: Int) {
        let c = clients[i]
        var buf = [UInt8](repeating: 0, count: 16384)
        while true {
            let n = buf.withUnsafeMutableBytes { read(c.fd, $0.baseAddress!, $0.count) }
            if n > 0 {
                c.inbuf.append(contentsOf: buf[0..<n])
                if c.inbuf.count > Int(MAX_REQUEST) + 4 {
                    c.dead = true
                    return
                }
                continue
            }
            if n < 0 && (errno == EAGAIN || errno == EINTR) { break }
            c.dead = true
            return
        }
        var start = 0
        let inbuf = c.inbuf
        while inbuf.count - start >= 4 {
            let len = Int(le32(inbuf, start))
            if len == 0 || len > Int(MAX_REQUEST) {
                c.dead = true
                return
            }
            if inbuf.count - start < 4 + len { break }
            let ty = inbuf[start + 4]
            let payload = Array(inbuf[(start + 5)..<(start + 4 + len)])
            if let e = handle(c, ty, payload) {
                let at = frameBegin(&c.out, Resp.err)
                c.out.append(contentsOf: e.utf8)
                frameEnd(&c.out, at)
            }
            start += 4 + len
        }
        c.inbuf.removeSubrange(0..<start)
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
            let step = max(step0, 1)
            // checked: a hostile range must not overflow (Zig panics here)
            let (span, o) = stop.subtractingReportingOverflow(start)
            if stop <= start || o || span / Int64(step) > 200_000 { return "BadRange" }
            if start >= SANE_TIME || start <= -SANE_TIME || stop >= SANE_TIME || stop <= -SANE_TIME { return "BadRange" }
            var names: [String] = []
            for _ in 0..<n {
                guard let s = try? r.str16() else { return "Corrupt" }
                names.append(s)
            }
            // the 'R' frame must fit: header, then per series name, scale and 16 bytes a bucket
            let nb = Int((span + Int64(step) - 1) / Int64(step))
            var size = 1 + 8 + 4 + 4 + 2 + 3 + 2
            for nm in names { size += 2 + nm.utf8.count + 4 + nb * 16 }
            if size > Int(MAX_FRAME) { return "TooLarge" }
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
