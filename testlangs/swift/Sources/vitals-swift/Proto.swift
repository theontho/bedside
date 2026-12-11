// Daemon wire protocol (read-only). See docs/PROTOCOL.md.
//
// Frame: u32 LE length N, then N bytes: u8 type, payload. All integers LE.
// Strings (str16): u16 LE length + bytes.

let MAX_FRAME: UInt32 = 16 << 20
let MAX_REQUEST: UInt32 = 1 << 20
let PROTO_VERSION: UInt32 = 1
/// Default TCP port for addresses without one (the same as vitals).
let PORT_DEFAULT: UInt16 = 7777
let NONE32 = Int32.min

enum Req {
    static let info = UInt8(ascii: "i")
    static let subscribe = UInt8(ascii: "s")
    static let query = UInt8(ascii: "q")
    static let jobs = UInt8(ascii: "j")
    static let jobSeries = UInt8(ascii: "k")
    static let procs = UInt8(ascii: "p")
    static let sensors = UInt8(ascii: "n")
}

enum Resp {
    static let info = UInt8(ascii: "I")
    static let directory = UInt8(ascii: "D")
    static let live = UInt8(ascii: "L")
    static let result = UInt8(ascii: "R")
    static let jobs = UInt8(ascii: "J")
    static let procs = UInt8(ascii: "P")
    static let sensors = UInt8(ascii: "N")
    static let err = UInt8(ascii: "E")
}

#if canImport(Glibc)
let SOCK_STREAM_: Int32 = Int32(SOCK_STREAM.rawValue)
#else
let SOCK_STREAM_: Int32 = SOCK_STREAM
#endif

/// Start a frame of `ty` in `b`; returns the offset to pass to `frameEnd`.
func frameBegin(_ b: inout [UInt8], _ ty: UInt8) -> Int {
    let at = b.count
    b.u32le(0)
    b.append(ty)
    return at
}

func frameEnd(_ b: inout [UInt8], _ at: Int) {
    b.patchU32(at, UInt32(b.count - at - 4))
}

/// A complete frame with an empty payload.
func frameSimple(_ b: inout [UInt8], _ ty: UInt8) {
    let at = frameBegin(&b, ty)
    frameEnd(&b, at)
}

func str16(_ b: inout [UInt8], _ s: String) {
    let u = Array(s.utf8)
    let n = min(u.count, 65535)
    b.u16le(UInt16(n))
    b.append(contentsOf: u[0..<n])
}

extension Reader {
    mutating func str16() throws -> String {
        let n = Int(try u16le())
        return String(decoding: data[try take(n)], as: UTF8.self)
    }
}

func clamp32(_ v: Int64) -> Int32 {
    Int32(min(max(v, Int64(Int32.min) + 1), Int64(Int32.max)))
}

/// Encode a query result ('R').
func encodeResult(_ b: inout [UInt8], _ res: QueryResult) {
    let at = frameBegin(&b, Resp.result)
    b.i64le(res.start)
    b.u32le(res.step)
    b.u32le(UInt32(res.nb))
    str16(&b, res.tier)
    b.u16le(UInt16(min(res.series.count, 65535)))
    for s in res.series.prefix(65535) {
        str16(&b, s.name)
        b.u32le(s.scale == 0 ? 1 : s.scale)
        // the buckets in one pass over the bytes (not four appends each)
        let base = b.count
        b.append(contentsOf: repeatElement(0, count: s.aggs.count * 16))
        b.withUnsafeMutableBytes { raw in
            for (k, a) in s.aggs.enumerated() {
                var q: (Int32, Int32, Int32, Int32) = (0, NONE32, NONE32, NONE32)
                if let avg = a.avg {
                    q = (Int32(min(a.n, Int64(Int32.max))), clamp32(a.min), clamp32(sat64(avg.rounded())), clamp32(a.max))
                }
                let o = base + 16 * k
                raw.storeBytes(of: q.0.littleEndian, toByteOffset: o, as: Int32.self)
                raw.storeBytes(of: q.1.littleEndian, toByteOffset: o + 4, as: Int32.self)
                raw.storeBytes(of: q.2.littleEndian, toByteOffset: o + 8, as: Int32.self)
                raw.storeBytes(of: q.3.littleEndian, toByteOffset: o + 12, as: Int32.self)
            }
        }
    }
    frameEnd(&b, at)
}

/// Decoded 'R' bucket. Values are scaled integers; NONE where n == 0.
struct Bucket {
    var n: Int32
    var min: Int32
    var avg: Int32
    var max: Int32
}

struct RSeries {
    var name: String
    var scale: UInt32
    var b: [Bucket]

    /// Real value of bucket i's average, if it has data.
    func avg(_ i: Int) -> Double? {
        guard i >= 0 && i < b.count, b[i].n > 0 else { return nil }
        return Double(b[i].avg) / Double(max(scale, 1))
    }
}

struct RFrame {
    var start: Int64
    var step: UInt32
    var nb: UInt32
    var tier: String
    var series: [RSeries]

    func find(_ name: String) -> RSeries? { series.first { $0.name == name } }

    /// Convert an in-process query result (the file fallback of the CLI).
    static func from(_ res: QueryResult) -> RFrame {
        var b: [UInt8] = []
        encodeResult(&b, res)
        return try! decodeResult(Array(b[5...]))
    }
}

/// Decode an 'R' payload (after the type byte).
func decodeResult(_ payload: [UInt8]) throws -> RFrame {
    var r = Reader(payload)
    let start = try r.i64le()
    let step = try r.u32le()
    let nb = try r.u32le()
    let tier = try r.str16()
    let ns = try r.u16le()
    var series: [RSeries] = []
    series.reserveCapacity(Int(ns))
    for _ in 0..<ns {
        let name = try r.str16()
        let scale = try r.u32le()
        if UInt64(nb) * 16 > UInt64(r.rest) { throw VError.corrupt }
        // bounds checked above: read the buckets in one pass
        let at = r.pos
        let b = payload.withUnsafeBytes { raw in
            [Bucket](unsafeUninitializedCapacity: Int(nb)) { buf, n in
                for k in 0..<Int(nb) {
                    let o = at + 16 * k
                    buf[k] = Bucket(n: Int32(littleEndian: raw.loadUnaligned(fromByteOffset: o, as: Int32.self)),
                                    min: Int32(littleEndian: raw.loadUnaligned(fromByteOffset: o + 4, as: Int32.self)),
                                    avg: Int32(littleEndian: raw.loadUnaligned(fromByteOffset: o + 8, as: Int32.self)),
                                    max: Int32(littleEndian: raw.loadUnaligned(fromByteOffset: o + 12, as: Int32.self)))
                }
                n = Int(nb)
            }
        }
        r.pos += 16 * Int(nb)
        series.append(RSeries(name: name, scale: scale, b: b))
    }
    return RFrame(start: start, step: step, nb: nb, tier: tier, series: series)
}

func encodeQuery(_ b: inout [UInt8], _ start: Int64, _ stop: Int64, _ step: UInt32, _ names: [String]) {
    let at = frameBegin(&b, Req.query)
    b.i64le(start)
    b.i64le(stop)
    b.u32le(step)
    b.u16le(UInt16(min(names.count, 65535)))
    for n in names.prefix(65535) { str16(&b, n) }
    frameEnd(&b, at)
}

func encodeJobs(_ b: inout [UInt8], _ since: Int64) {
    let at = frameBegin(&b, Req.jobs)
    b.i64le(since)
    frameEnd(&b, at)
}

// ---------------------------------------------------------------- sockets

/// Split "host:port" (IPv6 in brackets); the port defaults to `defaultPort`.
func splitHostPort(_ addr: String, _ defaultPort: UInt16) -> (String, UInt16) {
    if addr.hasPrefix("["), let close = addr.firstIndex(of: "]") {
        let host = String(addr[addr.index(after: addr.startIndex)..<close])
        let rest = addr[addr.index(after: close)...]
        let port = rest.hasPrefix(":") ? UInt16(rest.dropFirst()) ?? defaultPort : defaultPort
        return (host, port)
    }
    guard let i = addr.lastIndex(of: ":") else { return (addr, defaultPort) }
    let host = addr[..<i]
    // a bare IPv6 address has several colons and no port
    if host.contains(":") { return (addr, defaultPort) }
    return (String(host), UInt16(addr[addr.index(after: i)...]) ?? defaultPort)
}

func setNonblocking(_ fd: Int32, _ on: Bool) {
    let fl = fcntl(fd, F_GETFL)
    _ = fcntl(fd, F_SETFL, on ? (fl | O_NONBLOCK) : (fl & ~O_NONBLOCK))
}

func setNoDelay(_ fd: Int32) {
    var one: Int32 = 1
    setsockopt(fd, Int32(IPPROTO_TCP), TCP_NODELAY, &one, socklen_t(MemoryLayout<Int32>.size))
}

func setCloexec(_ fd: Int32) {
    _ = fcntl(fd, F_SETFD, FD_CLOEXEC)
}

/// Wait until `fd` is readable or `timeoutMs` passes (-1 = forever).
/// Returns false on timeout.
func waitReadable(_ fd: Int32, _ timeoutMs: Int32) throws -> Bool {
    var pfd = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
    while true {
        let r = poll(&pfd, 1, timeoutMs)
        if r < 0 {
            if errno == EINTR { continue }
            throw VError.last
        }
        return r > 0
    }
}

/// Connect a Unix socket at `path`.
func connectUnix(_ path: String) throws -> Int32 {
    let fd = socket(AF_UNIX, SOCK_STREAM_, 0)
    if fd < 0 { throw VError.last }
    setCloexec(fd)
    var sa = sockaddr_un()
    sa.sun_family = sa_family_t(AF_UNIX)
    let p = Array(path.utf8)
    let cap = MemoryLayout.size(ofValue: sa.sun_path)
    if p.count >= cap {
        close(fd)
        throw VError("NameTooLong")
    }
    withUnsafeMutableBytes(of: &sa.sun_path) { raw in
        for (i, c) in p.enumerated() { raw[i] = c }
        raw[p.count] = 0
    }
    let r = withUnsafePointer(to: &sa) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Glibc_connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    if r != 0 {
        let e = errno
        close(fd)
        throw VError.errno(e)
    }
    return fd
}

@inline(__always) func Glibc_connect(_ fd: Int32, _ sa: UnsafePointer<sockaddr>, _ len: socklen_t) -> Int32 {
    connect(fd, sa, len)
}

/// Connect a TCP socket with a timeout (non-blocking connect + poll).
func connectTimeout(_ ai: UnsafeMutablePointer<addrinfo>, _ timeoutMs: Int32) throws -> Int32 {
    let fd = socket(ai.pointee.ai_family, SOCK_STREAM_, 0)
    if fd < 0 { throw VError.last }
    setCloexec(fd)
    setNonblocking(fd, true)
    if connect(fd, ai.pointee.ai_addr, ai.pointee.ai_addrlen) != 0 {
        if errno != EINPROGRESS {
            let e = errno
            close(fd)
            throw VError.errno(e)
        }
        var pfd = pollfd(fd: fd, events: Int16(POLLOUT), revents: 0)
        var r: Int32
        repeat { r = poll(&pfd, 1, timeoutMs) } while r < 0 && errno == EINTR
        if r <= 0 {
            close(fd)
            throw VError("ConnectionTimedOut")
        }
        var err: Int32 = 0
        var len = socklen_t(MemoryLayout<Int32>.size)
        getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &len)
        if err != 0 {
            close(fd)
            throw VError.errno(err)
        }
    }
    setNonblocking(fd, false)
    setNoDelay(fd)
    return fd
}

/// Resolve and connect "host[:port]" (default port 7777), trying each address.
func connectTcp(_ addr: String, timeoutMs: Int32 = 3000) throws -> Int32 {
    let (host, port) = splitHostPort(addr, PORT_DEFAULT)
    var hints = addrinfo()
    hints.ai_socktype = SOCK_STREAM_
    hints.ai_family = AF_UNSPEC
    var res: UnsafeMutablePointer<addrinfo>? = nil
    let rc = getaddrinfo(host, String(port), &hints, &res)
    if rc != 0 || res == nil { throw VError("UnknownHostName") }
    defer { freeaddrinfo(res) }
    var last = VError("ConnectionRefused")
    var it = res
    while let ai = it {
        it = ai.pointee.ai_next
        do {
            return try connectTimeout(ai, timeoutMs)
        } catch let e as VError {
            last = e
        }
    }
    throw last
}

/// Connect to "unix:/path", "/path", "./path" or "host[:port]".
func connectAddr(_ addr: String) throws -> Int32 {
    let path = addr.hasPrefix("unix:") ? String(addr.dropFirst(5)) : addr
    if path.hasPrefix("/") || path.hasPrefix(".") { return try connectUnix(path) }
    return try connectTcp(addr)
}

enum ConnError: Error, CustomStringConvertible {
    case io(VError)
    case timeout
    case closed
    case corrupt
    case server(String)

    var description: String {
        switch self {
        case .io(let e): return e.name
        case .timeout: return "Timeout"
        case .closed: return "Closed"
        case .corrupt: return "Corrupt"
        case .server(let s): return "server error: \(s)"
        }
    }
}

/// Buffered client connection with frame parsing.
final class Conn {
    let fd: Int32
    /// Receive buffer: bytes [start, len) are unread; capacity `cap`. Grown
    /// geometrically with realloc, never zeroed (Zig's ArrayList).
    private var inbuf: UnsafeMutablePointer<UInt8>
    private var cap = 64 * 1024
    private var len = 0
    private var start = 0
    /// A write failed (EPIPE: the daemon closed first): the connection is lost.
    private(set) var broken = false

    init(fd: Int32) {
        self.fd = fd
        inbuf = UnsafeMutablePointer<UInt8>.allocate(capacity: cap)
    }

    deinit {
        close(fd)
        inbuf.deallocate()
    }

    static func open(_ addr: String) throws -> Conn { Conn(fd: try connectAddr(addr)) }

    func send(_ data: [UInt8]) throws {
        if !writeAll(fd, data) {
            broken = true
            throw ConnError.io(VError.last)
        }
    }

    /// The next complete buffered frame (type, payload), if any.
    func pollFrame() throws -> (UInt8, [UInt8])? {
        let avail = len - start
        if avail < 4 { return nil }
        let p = inbuf + start
        let n = UInt32(p[0]) | UInt32(p[1]) << 8 | UInt32(p[2]) << 16 | UInt32(p[3]) << 24
        if n == 0 || n > MAX_FRAME { throw ConnError.corrupt }
        if avail < 4 + Int(n) { return nil }
        let ty = p[4]
        let payload = Array(UnsafeBufferPointer(start: p + 5, count: Int(n) - 1))
        start += 4 + Int(n)
        return (ty, payload)
    }

    /// Read more bytes (wait up to timeoutMs). false at EOF.
    func fill(_ timeoutMs: Int32) throws -> Bool {
        if start > 0 {
            let rest = len - start
            if rest > 0 { memmove(inbuf, inbuf + start, rest) }
            len = rest
            start = 0
        }
        do {
            if !(try waitReadable(fd, timeoutMs)) { throw ConnError.timeout }
        } catch let e as VError {
            throw ConnError.io(e)
        }
        if cap - len < 65536 {
            // geometric growth, uninitialised (no zeroing of the spare space)
            var ncap = cap
            while ncap - len < 65536 { ncap *= 2 }
            let nb = UnsafeMutablePointer<UInt8>.allocate(capacity: ncap)
            nb.update(from: inbuf, count: len)
            inbuf.deallocate()
            inbuf = nb
            cap = ncap
        }
        let r = read(fd, inbuf + len, cap - len)
        if r > 0 {
            len += r
            return true
        }
        if r == 0 { return false }
        if errno == EINTR || errno == EAGAIN { return true }
        throw ConnError.io(VError.last)
    }

    /// Wait for a frame of type `want` (skipping others); returns its payload.
    func awaitFrame(_ want: UInt8, _ timeoutMs: Int32) throws -> [UInt8] {
        while true {
            while let (ty, p) = try pollFrame() {
                if ty == want { return p }
                if ty == Resp.err { throw ConnError.server(String(decoding: p, as: UTF8.self)) }
            }
            if !(try fill(timeoutMs)) { throw ConnError.closed }
        }
    }

    /// Send a request and wait for its response payload.
    func request(_ frame: [UInt8], _ want: UInt8, _ timeoutMs: Int32) throws -> [UInt8] {
        try send(frame)
        return try awaitFrame(want, timeoutMs)
    }
}

/// Validate a query before any arithmetic on it (the daemon's limits; the
/// CLI applies them when it reads the data files itself). Every field may
/// come from the network: extreme times must not overflow, and the answer
/// must fit in one frame. Returns the error name, or nil when acceptable.
func checkQuery(_ start: Int64, _ stop: Int64, _ step0: UInt32, _ names: [String]) -> String? {
    let step = max(step0, 1)
    if start >= SANE_TIME || start <= -SANE_TIME || stop >= SANE_TIME || stop <= -SANE_TIME || stop <= start { return "BadRange" }
    let span = stop - start
    if span / Int64(step) > 200_000 { return "BadRange" }
    // the 'R' frame: header, then per series name, scale and 16 bytes a bucket
    let nb = Int((span + Int64(step) - 1) / Int64(step))
    var size = 1 + 8 + 4 + 4 + 2 + 3 + 2
    for nm in names { size += 2 + nm.utf8.count + 4 + nb * 16 }
    if size > Int(MAX_FRAME) { return "TooLarge" }
    return nil
}
