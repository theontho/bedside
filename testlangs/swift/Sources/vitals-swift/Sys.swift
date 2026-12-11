// OS helpers: time, files, atomic writes, local time, durations, sizes and
// the number formatting that keeps output byte-identical with the Zig twin.
// Everything here sits directly on libc; Foundation is not used anywhere.

#if os(Linux)
let isLinux = true
let isMacOS = false
#else
let isLinux = false
let isMacOS = true
#endif

/// Prefix for messages on stderr (the same as Zig, so CLI output matches).
let PROG = "vitals"
/// Name of this implementation, for --version and the installed binary.
let IMPL = "vitals-swift"

// ---------------------------------------------------------------- errors

/// Errors carry the Zig error name, which is what vitals prints.
struct VError: Error, CustomStringConvertible, Equatable {
    let name: String
    init(_ name: String) { self.name = name }
    var description: String { name }

    static let corrupt = VError("Corrupt")
    static let notFound = VError("NotFound")
    static let badArgs = VError("BadArgs")
    static let tooLarge = VError("FileTooBig")

    /// The Zig error name for an errno value.
    static func errno(_ e: Int32) -> VError {
        switch e {
        // file errors as Zig's sys.Error (testlangs/zig/src/sys.zig)
        case ENOENT: return VError("NotFound")
        case EACCES, EPERM: return VError("Access")
        case EEXIST: return VError("Exists")
        case ENOTDIR: return VError("NotDir")
        case EISDIR: return VError("IsDir")
        case ENOSPC: return VError("NoSpaceLeft")
        case ECONNREFUSED: return VError("ConnectionRefused")
        case EADDRINUSE: return VError("AddressInUse")
        case EADDRNOTAVAIL: return VError("AddressNotAvailable")
        case ETIMEDOUT: return VError("ConnectionTimedOut")
        case ENETUNREACH: return VError("NetworkUnreachable")
        case EHOSTUNREACH: return VError("HostUnreachable")
        case ECONNRESET: return VError("ConnectionResetByPeer")
        case EPIPE: return VError("BrokenPipe")
        case EAGAIN: return VError("WouldBlock")
        case EINVAL: return VError("InvalidArgument")
        case ENAMETOOLONG: return VError("NameTooLong")
        case EMFILE, ENFILE: return VError("ProcessFdQuotaExceeded")
        case ENOMEM: return VError("SystemResources")
        default: return VError("Unexpected")
        }
    }
    static var last: VError { .errno(Glibc_errno()) }
}

@inline(__always) func Glibc_errno() -> Int32 { errno }

// ---------------------------------------------------------------- output

/// Write all bytes to a file descriptor (retrying on EINTR / short writes).
@discardableResult
func writeAll(_ fd: Int32, _ data: UnsafeRawBufferPointer) -> Bool {
    var off = 0
    while off < data.count {
        let n = write(fd, data.baseAddress! + off, data.count - off)
        if n < 0 {
            if errno == EINTR { continue }
            return false
        }
        if n == 0 { return false }
        off += n
    }
    return true
}

@discardableResult
func writeAll(_ fd: Int32, _ bytes: [UInt8]) -> Bool {
    bytes.withUnsafeBytes { writeAll(fd, $0) }
}

@discardableResult
func writeAll(_ fd: Int32, _ s: String) -> Bool {
    var s = s
    return s.withUTF8 { writeAll(fd, UnsafeRawBufferPointer($0)) }
}

/// A buffered writer for stdout (one write(2) per flush).
struct Out {
    var buf: [UInt8] = []
    let fd: Int32
    init(fd: Int32 = 1) {
        self.fd = fd
        buf.reserveCapacity(1 << 16)
    }
    mutating func put(_ s: String) {
        buf.append(contentsOf: s.utf8)
        if buf.count >= 1 << 16 { flush() }
    }
    mutating func line(_ s: String) {
        put(s)
        buf.append(10)
    }
    /// Flush once 64 KiB are buffered (for writers that append to `buf`).
    @inline(__always) mutating func maybeFlush() {
        if buf.count >= 1 << 16 { flush() }
    }
    mutating func flush() {
        if !buf.isEmpty { writeAll(fd, buf) }
        buf.removeAll(keepingCapacity: true)
    }
}

/// Print to stdout immediately.
func say(_ s: String) { writeAll(1, s) }

/// "vitals: msg\n" on stderr.
func elog(_ s: String) { writeAll(2, "\(PROG): \(s)\n") }

/// Raw message on stderr.
func eprint(_ s: String) { writeAll(2, s) }

// ---------------------------------------------------------------- time

/// Unix seconds (wall clock).
func now() -> Int64 {
    var ts = timespec()
    clock_gettime(CLOCK_REALTIME, &ts)
    return Int64(ts.tv_sec)
}

/// Unix nanoseconds (wall clock).
func nowNs() -> Int64 {
    var ts = timespec()
    clock_gettime(CLOCK_REALTIME, &ts)
    return Int64(ts.tv_sec) &* 1_000_000_000 &+ Int64(ts.tv_nsec)
}

/// CLOCK_MONOTONIC in ns (large from the first call, so "last run at 0"
/// means "due now" for periodic work).
func monoNs() -> UInt64 {
    var ts = timespec()
    clock_gettime(CLOCK_MONOTONIC, &ts)
    return UInt64(ts.tv_sec) &* 1_000_000_000 &+ UInt64(ts.tv_nsec)
}

/// CPU time of the calling thread in ns.
func threadCpuNs() -> UInt64 {
    var ts = timespec()
    clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts)
    return UInt64(ts.tv_sec) &* 1_000_000_000 &+ UInt64(ts.tv_nsec)
}

/// Process CPU time (user + system) in microseconds.
func processCpuUs() -> Int64 {
    var ru = rusage()
    #if canImport(Glibc)
    getrusage(__rusage_who_t(RUSAGE_SELF.rawValue), &ru)
    #else
    getrusage(RUSAGE_SELF, &ru)
    #endif
    let u = Int64(ru.ru_utime.tv_sec) * 1_000_000 + Int64(ru.ru_utime.tv_usec)
    let s = Int64(ru.ru_stime.tv_sec) * 1_000_000 + Int64(ru.ru_stime.tv_usec)
    return u + s
}

func sleepMs(_ ms: Int) {
    var ts = timespec(tv_sec: ms / 1000, tv_nsec: (ms % 1000) * 1_000_000)
    var rem = timespec()
    while nanosleep(&ts, &rem) != 0 && errno == EINTR { ts = rem }
}

// ---------------------------------------------------------------- files

/// Read a whole file, failing if it exceeds `max` bytes.
func readFile(_ path: String, max: Int) throws -> [UInt8] {
    let fd = open(path, O_RDONLY | O_CLOEXEC)
    if fd < 0 { throw VError.last }
    defer { close(fd) }
    var st = stat()
    var cap = 4096
    if fstat(fd, &st) == 0 && st.st_size > 0 {
        cap = Int(min(Int64(st.st_size), Int64(max))) + 1
    }
    var out = [UInt8](repeating: 0, count: cap)
    var n = 0
    while true {
        if n == out.count {
            if out.count > max { throw VError.tooLarge }
            out.append(contentsOf: repeatElement(0, count: out.count))
        }
        let r = out.withUnsafeMutableBytes { read(fd, $0.baseAddress! + n, $0.count - n) }
        if r < 0 {
            if errno == EINTR { continue }
            throw VError.last
        }
        if r == 0 { break }
        n += r
        if n > max { throw VError.tooLarge }
    }
    out.removeSubrange(n...)
    return out
}

/// Read a file as text (lossy UTF-8), or nil on any error.
func readText(_ path: String, max: Int = 1 << 20) -> String? {
    guard let b = try? readFile(path, max: max) else { return nil }
    return String(decoding: b, as: UTF8.self)
}

/// Read a small sysfs-style file into `buf` with one read(2); returns the
/// byte count, or -1. Avoids allocating on hot collector paths.
func readInto(_ path: String, _ buf: inout [UInt8]) -> Int {
    let fd = open(path, O_RDONLY | O_CLOEXEC)
    if fd < 0 { return -1 }
    defer { close(fd) }
    var total = 0
    while total < buf.count {
        let r = buf.withUnsafeMutableBytes { read(fd, $0.baseAddress! + total, $0.count - total) }
        if r < 0 {
            if errno == EINTR { continue }
            return -1
        }
        if r == 0 { break }
        total += r
    }
    return total
}

/// Read a small sysfs-style file, trimmed. nil on any error.
func readSmall(_ path: String) -> String? {
    var buf = [UInt8](repeating: 0, count: 256)
    let fd = open(path, O_RDONLY | O_CLOEXEC)
    if fd < 0 { return nil }
    defer { close(fd) }
    let n = buf.withUnsafeMutableBytes { read(fd, $0.baseAddress!, 256) }
    if n < 0 { return nil }
    return trimWS(String(decoding: buf[0..<n], as: UTF8.self))
}

func fileExists(_ path: String) -> Bool {
    var st = stat()
    return stat(path, &st) == 0
}

func isDir(_ path: String) -> Bool {
    var st = stat()
    return stat(path, &st) == 0 && (st.st_mode & S_IFMT) == S_IFDIR
}

func fileSize(_ path: String) -> Int64? {
    var st = stat()
    if stat(path, &st) != 0 { return nil }
    return Int64(st.st_size)
}

/// mkdir -p with mode 0700.
func mkdirp(_ path: String) throws {
    if path.isEmpty { return }
    if mkdir(path, 0o700) == 0 { return }
    let e = errno
    if e == EEXIST {
        if isDir(path) { return }
        throw VError.errno(ENOTDIR)
    }
    if e == ENOENT {
        let parent = dirname(path)
        if parent != path && !parent.isEmpty {
            try mkdirp(parent)
            if mkdir(path, 0o700) == 0 || errno == EEXIST { return }
        }
    }
    throw VError.errno(e)
}

func dirname(_ p: String) -> String {
    var b = Array(p.utf8)
    while b.count > 1 && b.last == UInt8(ascii: "/") { b.removeLast() }
    guard let i = b.lastIndex(of: UInt8(ascii: "/")) else { return "." }
    if i == 0 { return "/" }
    return String(decoding: b[0..<i], as: UTF8.self)
}

func basename(_ p: String) -> String {
    var b = Array(p.utf8)
    while b.count > 1 && b.last == UInt8(ascii: "/") { b.removeLast() }
    guard let i = b.lastIndex(of: UInt8(ascii: "/")) else { return p }
    return String(decoding: b[(i + 1)...], as: UTF8.self)
}

func joinPath(_ a: String, _ b: String) -> String {
    if a.isEmpty { return b }
    if a.hasSuffix("/") { return a + b }
    return a + "/" + b
}

/// Make a file's data and metadata durable, like fsync. On macOS fsync()
/// only hands the data to the drive, which may keep it in its write cache;
/// F_FULLFSYNC also flushes that cache. It falls back to fsync() where the
/// file system does not support it.
@discardableResult
func fsyncFull(_ fd: Int32) -> Int32 {
    #if os(macOS)
    if fcntl(fd, F_FULLFSYNC) == 0 { return 0 }
    #endif
    return fsync(fd)
}

func fsyncDir(_ dir: String) {
    let fd = open(dir, O_RDONLY | O_CLOEXEC)
    if fd >= 0 {
        fsyncFull(fd)
        close(fd)
    }
}

/// Write `data` to dir/name atomically: temp file, fsync, rename, fsync dir.
func writeAtomic(_ dir: String, _ name: String, _ data: [UInt8]) throws {
    let tmp = joinPath(dir, ".tmp-" + name)
    let fd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0o600)
    if fd < 0 { throw VError.last }
    let ok = writeAll(fd, data)
    let e = errno
    if !ok || fsyncFull(fd) != 0 {
        close(fd)
        unlink(tmp)
        throw VError.errno(ok ? errno : e)
    }
    close(fd)
    if rename(tmp, joinPath(dir, name)) != 0 {
        let e = errno
        unlink(tmp)
        throw VError.errno(e)
    }
    fsyncDir(dir)
}

/// Open for append (create, 0600). Returns the fd.
func openAppend(_ path: String) throws -> Int32 {
    let fd = open(path, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0o600)
    if fd < 0 { throw VError.last }
    return fd
}

/// Directory entry names (without . and ..); empty when missing.
func listDir(_ path: String) -> [String] {
    guard let d = opendir(path) else { return [] }
    defer { closedir(d) }
    var out: [String] = []
    while let ent = readdir(d) {
        let name = withUnsafeBytes(of: &ent.pointee.d_name) { raw -> String in
            let p = raw.bindMemory(to: UInt8.self)
            let n = p.firstIndex(of: 0) ?? p.count
            return String(decoding: UnsafeBufferPointer(rebasing: p[0..<n]), as: UTF8.self)
        }
        if name == "." || name == ".." { continue }
        out.append(name)
    }
    return out
}

func removeFile(_ path: String) -> Bool { unlink(path) == 0 }

func hostname() -> String {
    var buf = [CChar](repeating: 0, count: 256)
    if gethostname(&buf, 255) != 0 { return "localhost" }
    let s = cString(buf)
    if let i = s.firstIndex(of: ".") { return String(s[..<i]) }
    return s
}

/// String from a NUL-terminated C char buffer.
func cString(_ buf: [CChar]) -> String {
    buf.withUnsafeBufferPointer { p in
        let n = p.firstIndex(of: 0) ?? p.count
        return p.baseAddress!.withMemoryRebound(to: UInt8.self, capacity: n) {
            String(decoding: UnsafeBufferPointer(start: $0, count: n), as: UTF8.self)
        }
    }
}

/// Every IPv4 address of this machine as (interface, dotted text), in getifaddrs order.
func ipv4Addrs() -> [(String, String)] {
    var out: [(String, String)] = []
    var head: UnsafeMutablePointer<ifaddrs>? = nil
    if getifaddrs(&head) != 0 { return out }
    defer { freeifaddrs(head) }
    var it = head
    while let ifa = it {
        it = ifa.pointee.ifa_next
        guard let sa = ifa.pointee.ifa_addr, let nm = ifa.pointee.ifa_name else { continue }
        if Int32(sa.pointee.sa_family) != AF_INET { continue }
        let a = sa.withMemoryRebound(to: sockaddr_in.self, capacity: 1) { UInt32(bigEndian: $0.pointee.sin_addr.s_addr) }
        let name = String(cString: nm)
        out.append((name, "\(a >> 24).\((a >> 16) & 255).\((a >> 8) & 255).\(a & 255)"))
    }
    return out
}

/// First IPv4 address of interface `name` as dotted text.
func ipv4Of(_ name: String) -> String? {
    ipv4Addrs().first { $0.0 == name }?.1
}

/// True when `addr` ("host:port" or "host") names this machine: localhost,
/// 127.x, or an IPv4 address of one of its interfaces.
func isLocalAddr(_ addr: String) -> Bool {
    var host = addr
    if let i = addr.lastIndex(of: ":") { host = String(addr[..<i]) }
    if host == "localhost" || host.hasPrefix("127.") { return true }
    return ipv4Addrs().contains { $0.1 == host }
}

func getenvStr(_ name: String) -> String? {
    guard let p = getenv(name) else { return nil }
    let s = String(cString: p)
    return s.isEmpty ? nil : s
}

func home() -> String { getenvStr("HOME") ?? "/tmp" }

// ---------------------------------------------------------------- local time

struct Tm {
    var year: Int, mon: Int, mday: Int, hour: Int, min: Int, sec: Int, wday: Int
}

func localTm(_ t: Int64) -> Tm {
    // years 0..9999 only, as Zig main (times can come from another host or disk)
    var tt = time_t(clamping: min(max(t, -62_167_219_200 + 86400), 253_402_300_799 - 86400))
    var tm = tm()
    localtime_r(&tt, &tm)
    return Tm(year: Int(tm.tm_year) + 1900, mon: Int(tm.tm_mon) + 1, mday: Int(tm.tm_mday),
              hour: Int(tm.tm_hour), min: Int(tm.tm_min), sec: Int(tm.tm_sec), wday: Int(tm.tm_wday))
}

/// "2026-12-06 14:05" in local time.
func fmtLocal(_ t: Int64) -> String {
    let tm = localTm(t)
    return "\(pad0(tm.year, 4))-\(pad0(tm.mon, 2))-\(pad0(tm.mday, 2)) \(pad0(tm.hour, 2)):\(pad0(tm.min, 2))"
}

/// Parse a duration like 30s, 15m, 12h, 7d, 2w, 3mo, 1y -> seconds.
func parseDuration(_ s: String) -> Int64? {
    let b = Array(s.utf8)
    var digits = 0
    while digits < b.count && b[digits] >= 48 && b[digits] <= 57 { digits += 1 }
    if digits == 0 { return nil }
    guard let n = Int64(String(decoding: b[0..<digits], as: UTF8.self)) else { return nil }
    let mult: Int64
    switch String(decoding: b[digits...], as: UTF8.self) {
    case "", "s": mult = 1
    case "m", "min": mult = 60
    case "h": mult = 3600
    case "d": mult = 86400
    case "w": mult = 7 * 86400
    case "mo": mult = 30 * 86400
    case "y": mult = 365 * 86400
    default: return nil
    }
    let (r, o) = n.multipliedReportingOverflow(by: mult)
    return o ? nil : r
}

/// Parse an absolute or relative time: a duration back from now, epoch
/// seconds, "YYYY-MM-DD" or "YYYY-MM-DD[T ]HH:MM[:SS]" (local).
func parseTime(_ s: String, _ nowS: Int64) -> Int64? {
    if let d = parseDuration(s) {
        if !s.contains(where: { "smhdwy".contains($0) }) && d > 1_000_000_000 { return d }
        return nowS &- d
    }
    let b = Array(s.utf8)
    if b.count < 10 || b[4] != UInt8(ascii: "-") || b[7] != UInt8(ascii: "-") { return nil }
    func num(_ lo: Int, _ hi: Int) -> Int32? {
        guard hi <= b.count else { return nil }
        return Int32(String(decoding: b[lo..<hi], as: UTF8.self))
    }
    var t = tm()
    guard let y = num(0, 4), let m = num(5, 7), let d = num(8, 10) else { return nil }
    t.tm_year = y - 1900
    t.tm_mon = m - 1
    t.tm_mday = d
    t.tm_isdst = -1
    if b.count >= 16 && (b[10] == UInt8(ascii: "T") || b[10] == UInt8(ascii: " ")) {
        guard let h = num(11, 13), let mi = num(14, 16) else { return nil }
        t.tm_hour = h
        t.tm_min = mi
        if b.count >= 19 { t.tm_sec = num(17, 19) ?? 0 }
    }
    return Int64(mktime(&t))
}

/// "1.5 KiB" style sizes (binary units).
func humanBytes(_ n: Double) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"]
    var v = n
    var i = 0
    while abs(v) >= 1024 && i + 1 < units.count {
        v /= 1024
        i += 1
    }
    return i == 0 ? "\(zf(v, 0)) B" : "\(zf(v, 1)) \(units[i])"
}

// ---------------------------------------------------------------- text helpers

@inline(__always) func isSpaceByte(_ c: UInt8) -> Bool { c == 32 || c == 9 || c == 10 || c == 13 }

/// Trim spaces, tabs, CR and LF on both ends.
func trimWS(_ s: String) -> String {
    let u = s.utf8
    var lo = u.startIndex
    var hi = u.endIndex
    while lo < hi && isSpaceByte(u[lo]) { lo = u.index(after: lo) }
    while hi > lo && isSpaceByte(u[u.index(before: hi)]) { hi = u.index(before: hi) }
    return String(s[lo..<hi])
}

/// Trim any of the given ASCII characters on both ends.
func trimChars(_ s: String, _ chars: String) -> String {
    let set = Array(chars.utf8)
    let u = s.utf8
    var lo = u.startIndex
    var hi = u.endIndex
    while lo < hi && set.contains(u[lo]) { lo = u.index(after: lo) }
    while hi > lo && set.contains(u[u.index(before: hi)]) { hi = u.index(before: hi) }
    return String(s[lo..<hi])
}

/// Split on a single character, keeping empty pieces.
func splitAll(_ s: String, _ sep: Character) -> [String] {
    s.split(separator: sep, omittingEmptySubsequences: false).map(String.init)
}

/// Integer with zero padding to `w` digits.
/// pad0 onto a byte buffer.
func appendPad0(_ out: inout [UInt8], _ v: Int, _ w: Int) {
    if v < 0 { out.append(UInt8(ascii: "-")) }
    let m = v.magnitude
    var digits = 1
    var x = m
    while x >= 10 {
        x /= 10
        digits += 1
    }
    if digits < w {
        for _ in digits..<w { out.append(48) }
    }
    appendDecimal(&out, UInt64(m))
}

func pad0(_ v: Int, _ w: Int) -> String {
    var s = String(abs(v))
    while s.count < w { s = "0" + s }
    return v < 0 ? "-" + s : s
}

/// Right-align in `w` columns (counted in Unicode scalars, like Zig).
func lpad(_ s: String, _ w: Int, _ fill: Character = " ") -> String {
    let n = s.unicodeScalars.count
    return n >= w ? s : String(repeating: fill, count: w - n) + s
}

/// Left-align in `w` columns.
func rpad(_ s: String, _ w: Int, _ fill: Character = " ") -> String {
    let n = s.unicodeScalars.count
    return n >= w ? s : s + String(repeating: fill, count: w - n)
}

/// Center in `w` columns (extra space on the right, like Zig).
func cpad(_ s: String, _ w: Int, _ fill: Character = " ") -> String {
    let n = s.unicodeScalars.count
    if n >= w { return s }
    let l = (w - n) / 2
    return String(repeating: fill, count: l) + s + String(repeating: fill, count: w - n - l)
}

/// Saturating float -> Int64 (NaN -> 0). Swift's Int64(x) traps on out of
/// range values, exactly like Zig's @intFromFloat; every value that comes
/// from disk, the network or the config goes through here instead.
@inline(__always) func sat64(_ x: Double) -> Int64 {
    if x.isNaN { return 0 }
    if x >= 9.223372036854775e18 { return Int64.max }
    if x <= -9.223372036854775e18 { return Int64.min }
    return Int64(x)
}

@inline(__always) func satInt(_ x: Double) -> Int { Int(sat64(x)) }

@inline(__always) func sat32(_ x: Double) -> Int32 {
    if x.isNaN { return 0 }
    if x >= 2147483647 { return Int32.max }
    if x <= -2147483648 { return Int32.min }
    return Int32(x)
}

@inline(__always) func satU32(_ x: Double) -> UInt32 {
    if x.isNaN || x <= 0 { return 0 }
    if x >= 4294967295 { return UInt32.max }
    return UInt32(x)
}

// ---------------------------------------------------------------- Zig number formatting

/// Zig `{d}` / `{d:.N}` for f64: shortest round-trip decimal in plain
/// notation; with a precision, those shortest digits rounded half up.
func zf(_ v: Double, _ prec: Int? = nil) -> String {
    var b: [UInt8] = []
    b.reserveCapacity(24)
    zfAppend(&b, v, prec)
    return String(decoding: b, as: UTF8.self)
}

/// The same for f32 values (their own shortest digits).
func zf32(_ v: Float, _ prec: Int? = nil) -> String {
    var b: [UInt8] = []
    b.reserveCapacity(24)
    if v.isNaN || v.isInfinite {
        zfAppend(&b, Double(v), prec)
    } else if let i = wholeDigits(Double(v.magnitude), 16_777_216, prec) {
        zfWhole(&b, v.sign == .minus, i, prec)
    } else {
        var d = v.magnitude.description
        d.withUTF8 { zfDigits(&b, v.sign == .minus, $0, prec) }
    }
    return String(decoding: b, as: UTF8.self)
}

/// `zf` written straight onto a byte buffer (export writes every cell so).
func zfAppend(_ out: inout [UInt8], _ v: Double, _ prec: Int? = nil) {
    if v.isNaN {
        out.append(contentsOf: [110, 97, 110]) // nan
        return
    }
    if v.isInfinite {
        if v < 0 { out.append(UInt8(ascii: "-")) }
        out.append(contentsOf: [105, 110, 102]) // inf
        return
    }
    let neg = v.sign == .minus
    if let i = wholeDigits(v.magnitude, 9_007_199_254_740_992, prec) {
        zfWhole(&out, neg, i, prec)
        return
    }
    var d = v.magnitude.description
    d.withUTF8 { zfDigits(&out, neg, $0, prec) }
}

/// A whole number below `limit` (2^53 for f64, 2^24 for f32): its shortest
/// round-trip digits are its own (neighbouring values are at most 1 apart),
/// so they need no float-to-text conversion. Most stored values are whole.
@inline(__always) private func wholeDigits(_ m: Double, _ limit: Double, _ prec: Int?) -> UInt64? {
    if m >= limit || m != m.rounded(.towardZero) { return nil }
    if let p = prec, p < 0 { return nil }
    return UInt64(m)
}

@inline(__always) private func zfWhole(_ out: inout [UInt8], _ neg: Bool, _ i: UInt64, _ prec: Int?) {
    if neg { out.append(UInt8(ascii: "-")) }
    appendDecimal(&out, i)
    if let p = prec, p > 0 {
        out.append(UInt8(ascii: "."))
        for _ in 0..<p { out.append(UInt8(ascii: "0")) }
    }
}

/// Decimal digits of `v` onto `out`.
@inline(__always) func appendDecimal(_ out: inout [UInt8], _ v: UInt64) {
    if v < 10 {
        out.append(UInt8(truncatingIfNeeded: v) &+ 48)
        return
    }
    var tmp: (UInt64, UInt64, UInt64) = (0, 0, 0) // 24 bytes: room for 20 digits
    var n = 0
    withUnsafeMutableBytes(of: &tmp) { t in
        var x = v
        while x > 0 {
            t[23 - n] = UInt8(truncatingIfNeeded: x % 10) &+ 48
            x /= 10
            n += 1
        }
        out.append(contentsOf: UnsafeRawBufferPointer(rebasing: t[(24 - n)...]))
    }
}

/// Format a value from its shortest round-trip `description` (Swift's
/// stdlib, no Foundation; plain or exponent notation): its digits and the
/// position of the decimal point, then Zig's plain layout with the
/// precision's rounding. Works in a stack buffer and writes onto `out`.
private func zfDigits(_ out: inout [UInt8], _ neg: Bool, _ desc: UnsafeBufferPointer<UInt8>, _ prec: Int?) {
    withUnsafeTemporaryAllocation(of: UInt8.self, capacity: desc.count + 2) { buf in
        // digits at buf[start..<start+n]; value = 0.d1d2d3... * 10^point
        var start = 1
        var n = 0
        var point = -1
        var exp = 0
        var i = 0
        while i < desc.count {
            let c = desc[i]
            i += 1
            if c == UInt8(ascii: "e") || c == UInt8(ascii: "E") {
                var eneg = false
                if i < desc.count && (desc[i] == UInt8(ascii: "-") || desc[i] == UInt8(ascii: "+")) {
                    eneg = desc[i] == UInt8(ascii: "-")
                    i += 1
                }
                while i < desc.count {
                    exp = exp * 10 + Int(desc[i] &- 48)
                    i += 1
                }
                if eneg { exp = -exp }
                break
            }
            if c == UInt8(ascii: ".") {
                point = n
            } else if c >= 48 && c <= 57 {
                buf[1 + n] = c - 48
                n += 1
            }
        }
        if point < 0 { point = n }
        point += exp
        // strip leading and trailing zeros
        var lead = 0
        while lead < n && buf[start + lead] == 0 { lead += 1 }
        if lead == n {
            n = 0
            point = 0
        } else {
            start += lead
            n -= lead
            point -= lead
            while n > 0 && buf[start + n - 1] == 0 { n -= 1 }
        }
        if let prec = prec {
            let keep = point + prec
            if keep < 0 {
                n = 0
            } else if keep < n {
                let up = buf[start + keep] >= 5
                n = keep
                if up {
                    var k = keep
                    while true {
                        if k == 0 {
                            // all carried: a new leading 1 (start >= 1 here)
                            start -= 1
                            buf[start] = 1
                            n += 1
                            point += 1
                            break
                        }
                        k -= 1
                        if buf[start + k] == 9 {
                            buf[start + k] = 0
                        } else {
                            buf[start + k] += 1
                            break
                        }
                    }
                }
            }
        }
        @inline(__always) func at(_ k: Int) -> UInt8 { (k < 0 || k >= n) ? 48 : buf[start + k] + 48 }
        if neg { out.append(UInt8(ascii: "-")) }
        if point <= 0 {
            out.append(48)
        } else {
            for k in 0..<point { out.append(at(k)) }
        }
        let fracN = prec ?? max(0, n - point)
        if fracN > 0 {
            out.append(UInt8(ascii: "."))
            for k in 0..<fracN { out.append(at(point + k)) }
        }
    }
}

// ---------------------------------------------------------------- deterministic PRNG

/// xorshift64* for tests and the fuzz harness (same as the Rust port's).
struct Rng {
    var s: UInt64
    init(_ seed: UInt64) { s = seed == 0 ? 1 : seed }
    mutating func next() -> UInt64 {
        var x = s
        x ^= x >> 12
        x ^= x << 25
        x ^= x >> 27
        s = x
        return x &* 0x2545_F491_4F6C_DD1D
    }
    mutating func below(_ n: UInt64) -> UInt64 { n == 0 ? 0 : next() % n }
    mutating func range(_ lo: Int64, _ hi: Int64) -> Int64 {
        lo &+ Int64(bitPattern: below(UInt64(bitPattern: hi &- lo) &+ 1))
    }
}

/// close(2), callable from types that have their own `close` method.
@inline(__always) func closeFd(_ fd: Int32) { _ = close(fd) }
