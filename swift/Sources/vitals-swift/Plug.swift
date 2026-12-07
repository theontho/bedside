// Optional smart plug: whole-machine power at the wall, recorded as `p.wall`.
//
// A background pthread polls the plug's local HTTP API every `interval`
// seconds and hands the last reading over under a mutex; readings older than
// 3 intervals are dropped. Endpoints: Shelly Gen2+ `GET /rpc/Switch.GetStatus?id=N`
// ("apower"), Shelly Gen1 `GET /meter/N` ("power"), Tasmota
// `GET /cm?cmnd=Status%208` ("Power").

enum PlugKind: Int { case shelly = 0, shelly1 = 1, tasmota = 2 }

/// State shared between the daemon thread and the poller (all access to the
/// mutable fields under `mu`).
private final class PlugState {
    let host: String
    let port: UInt16
    let channel: UInt32
    let intervalS: UInt32
    let mu = UnsafeMutablePointer<pthread_mutex_t>.allocate(capacity: 1)
    var kind: PlugKind
    var watts = 0.0
    var stampNs: UInt64 = 0
    var stop = false

    init(host: String, port: UInt16, kind: PlugKind, channel: UInt32, intervalS: UInt32) {
        self.host = host
        self.port = port
        self.kind = kind
        self.channel = channel
        self.intervalS = intervalS
        pthread_mutex_init(mu, nil)
    }

    deinit {
        pthread_mutex_destroy(mu)
        mu.deallocate()
    }

    @inline(__always) func locked<T>(_ body: () -> T) -> T {
        pthread_mutex_lock(mu)
        defer { pthread_mutex_unlock(mu) }
        return body()
    }
}

#if os(Linux)
private typealias PlugThread = pthread_t
#else
private typealias PlugThread = pthread_t?
#endif

final class Plug {
    private let st: PlugState
    let id: Int
    private var thread: PlugThread? = nil

    init(_ cfg: PlugConfig, _ reg: Registry) throws {
        var url = Substring(cfg.url)
        if url.hasPrefix("https://") { throw VError("HttpsUnsupported") }
        if url.hasPrefix("http://") { url = url.dropFirst(7) }
        if let i = url.firstIndex(of: "/") { url = url[..<i] }
        if url.isEmpty || url.utf8.count > 200 { throw VError("BadUrl") }
        let (host, port) = splitHostPort(String(url), 80)
        let kind: PlugKind = cfg.kind == "tasmota" ? .tasmota : cfg.kind == "shelly1" ? .shelly1 : .shelly
        st = PlugState(host: host, port: port, kind: kind, channel: cfg.channel, intervalS: max(cfg.interval, 1))
        id = reg.add("p.wall", 10)
    }

    deinit {
        st.locked { st.stop = true }
        #if os(Linux)
        if let t = thread { pthread_join(t, nil) }
        #else
        if let t = thread, let tt = t { pthread_join(tt, nil) }
        #endif
    }

    func sample(_ s: Sample) {
        if thread == nil { start() }
        let (w, stamp) = st.locked { (st.watts, st.stampNs) }
        if stamp == 0 || monoNs() &- stamp > 3 * UInt64(st.intervalS) * 1_000_000_000 { return }
        s.setF(id, 10, w)
    }

    private func start() {
        var attr = pthread_attr_t()
        pthread_attr_init(&attr)
        pthread_attr_setstacksize(&attr, 256 * 1024)
        defer { pthread_attr_destroy(&attr) }
        let arg = Unmanaged.passRetained(st).toOpaque()
        #if canImport(Musl)
        var t: pthread_t? = nil
        let rc = pthread_create(&t, &attr, { p in
            let st = Unmanaged<PlugState>.fromOpaque(p!).takeRetainedValue()
            plugPoll(st)
            return nil
        }, arg)
        #elseif os(Linux)
        var t = pthread_t()
        let rc = pthread_create(&t, &attr, { p in
            let st = Unmanaged<PlugState>.fromOpaque(p!).takeRetainedValue()
            plugPoll(st)
            return nil
        }, arg)
        #else
        var t: pthread_t? = nil
        let rc = pthread_create(&t, &attr, { p in
            let st = Unmanaged<PlugState>.fromOpaque(p).takeRetainedValue()
            plugPoll(st)
            return nil
        }, arg)
        #endif
        if rc != 0 {
            Unmanaged<PlugState>.fromOpaque(arg).release()
            return
        }
        thread = t
    }
}

private func plugPoll(_ st: PlugState) {
    var fails: UInt64 = 0
    while !st.locked({ st.stop }) {
        let t0 = monoNs()
        let kind = st.locked { st.kind }
        if let w = plugReadOnce(st, kind) {
            st.locked {
                st.watts = w
                st.stampNs = monoNs()
            }
            fails = 0
        } else {
            fails += 1
            // Shelly Gen1 has no RPC endpoint: switch after a few failures
            if kind == .shelly && fails >= 3 { st.locked { st.kind = .shelly1 } }
        }
        // sleep in small steps so shutdown is quick; back off when failing
        let periodMs = UInt64(st.intervalS) * 1000 * min(fails + 1, 15)
        while !st.locked({ st.stop }) && (monoNs() &- t0) / 1_000_000 < periodMs { sleepMs(100) }
    }
}

private func plugReadOnce(_ st: PlugState, _ kind: PlugKind) -> Double? {
    let path: String
    switch kind {
    case .shelly: path = "/rpc/Switch.GetStatus?id=\(st.channel)"
    case .shelly1: path = "/meter/\(st.channel)"
    case .tasmota: path = "/cm?cmnd=Status%208"
    }
    guard let body = httpGet(st.host, st.port, path) else { return nil }
    return parsePower(kind, body)
}

/// Minimal HTTP/1.0 GET with 3 s timeouts; returns the body (at most 16 KiB read).
func httpGet(_ host: String, _ port: UInt16, _ path: String) -> String? {
    let addr = host.contains(":") ? "[\(host)]:\(port)" : "\(host):\(port)"
    guard let fd = try? connectTcp(addr, timeoutMs: 3000) else { return nil }
    defer { closeFd(fd) }
    var tv = timeval(tv_sec: 3, tv_usec: 0)
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
    // one write: the request goes out as a single segment
    let req = "GET \(path) HTTP/1.0\r\nHost: \(host)\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n"
    if !writeAll(fd, req) { return nil }
    var resp: [UInt8] = []
    var b = [UInt8](repeating: 0, count: 4096)
    let deadline = monoNs() &+ 3_000_000_000
    while resp.count < 16 * 1024 {
        let left = deadline > monoNs() ? Int32((deadline - monoNs()) / 1_000_000) : 0
        guard left > 0, (try? waitReadable(fd, left)) == true else { break }
        let want = min(b.count, 16 * 1024 - resp.count)
        let n = b.withUnsafeMutableBytes { read(fd, $0.baseAddress!, want) }
        if n <= 0 { break }
        resp.append(contentsOf: b[0..<n])
    }
    if resp.count < 12 || !resp.starts(with: Array("HTTP/1.".utf8)) || resp[9] != UInt8(ascii: "2") { return nil }
    let sep: [UInt8] = [13, 10, 13, 10]
    var i = 0
    while i + 4 <= resp.count {
        if resp[i] == 13 && Array(resp[i..<(i + 4)]) == sep { return String(decoding: resp[(i + 4)...], as: UTF8.self) }
        i += 1
    }
    return nil
}

/// Power in watts from the plug's JSON (the number after the kind's key).
func parsePower(_ kind: PlugKind, _ body: String) -> Double? {
    let key: String
    switch kind {
    case .shelly: key = "\"apower\""
    case .shelly1: key = "\"power\""
    case .tasmota: key = "\"Power\""
    }
    let b = Array(body.utf8), k = Array(key.utf8)
    if b.count < k.count { return nil }
    var at: Int? = nil
    for i in 0...(b.count - k.count) where b[i] == k[0] && Array(b[i..<(i + k.count)]) == k {
        at = i + k.count
        break
    }
    guard var p = at else { return nil }
    while p < b.count && (b[p] == 32 || b[p] == UInt8(ascii: ":")) { p += 1 }
    var e = p
    while e < b.count {
        let c = b[e]
        let ok = (c >= 48 && c <= 57) || c == UInt8(ascii: ".") || c == UInt8(ascii: "-") || c == UInt8(ascii: "e")
            || c == UInt8(ascii: "E") || c == UInt8(ascii: "+")
        if !ok { break }
        e += 1
    }
    guard e > p, e - p <= 64, let v = Double(String(decoding: b[p..<e], as: UTF8.self)) else { return nil }
    return v.isFinite && v >= 0 && v <= 100_000 ? v : nil
}
