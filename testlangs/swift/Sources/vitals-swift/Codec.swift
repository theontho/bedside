// Column codec: integer series -> compact bytes (docs/FORMAT.md, "Column encoding").
//
//   presence   varint run count, then run lengths (present, missing, present, ...)
//   mode       u8: 0 empty, 1 const, 2 frame-of-reference, 3 delta, 4 delta-of-delta
//   payload    mode-specific header varints + Simple-8b words
//
// The encoder tries modes 2, 3 and 4 on the present values and keeps the
// shortest (ties: the earlier mode), so its output is byte-identical to Zig's.
// All arithmetic on decoded values wraps (&+, &-): Swift traps on overflow
// otherwise, which is what we want everywhere else.

/// Missing value marker inside Int64 columns.
let MISSING = Int64.min

@inline(__always) func zigzag(_ v: Int64) -> UInt64 {
    UInt64(bitPattern: (v << 1) ^ (v >> 63))
}

@inline(__always) func unzigzag(_ u: UInt64) -> Int64 {
    Int64(bitPattern: u >> 1) ^ (0 &- Int64(bitPattern: u & 1))
}

// ---------------------------------------------------------------- CRC32

/// CRC-32 (ISO-HDLC, as zlib), slicing-by-8: eight 256-entry tables, eight
/// bytes per step (the algorithm every port without a stdlib CRC uses; Zig
/// sys.crc32). Table k at [k * 256 ..< (k + 1) * 256].
let crcTables: [UInt32] = {
    var t = [UInt32](repeating: 0, count: 8 * 256)
    for i in 0..<256 {
        var c = UInt32(i)
        for _ in 0..<8 { c = (c & 1) != 0 ? 0xEDB8_8320 ^ (c >> 1) : c >> 1 }
        t[i] = c
    }
    for i in 0..<256 {
        for k in 1..<8 { t[k * 256 + i] = (t[(k - 1) * 256 + i] >> 8) ^ t[Int(t[(k - 1) * 256 + i] & 0xff)] }
    }
    return t
}()

/// IEEE CRC32 (zlib/PNG).
func crc32<C: Collection>(_ data: C) -> UInt32 where C.Element == UInt8 {
    // arrays and slices: over their bytes in place (the daemon checks every
    // chunk it reads for a query)
    if let r = data.withContiguousStorageIfAvailable({ crc32(UnsafeRawBufferPointer($0)) }) { return r }
    return Array(data).withUnsafeBytes { crc32($0) }
}

func crc32(_ data: UnsafeRawBufferPointer) -> UInt32 {
    var c: UInt32 = 0xFFFF_FFFF
    crcTables.withUnsafeBufferPointer { tb in
        let t = tb.baseAddress!
        var i = 0
        let n = data.count
        while n - i >= 8 {
            let one = data.loadUnaligned(fromByteOffset: i, as: UInt32.self).littleEndian ^ c
            let two = data.loadUnaligned(fromByteOffset: i + 4, as: UInt32.self).littleEndian
            c = t[7 * 256 + Int(one & 0xff)] ^ t[6 * 256 + Int((one >> 8) & 0xff)] ^
                t[5 * 256 + Int((one >> 16) & 0xff)] ^ t[4 * 256 + Int(one >> 24)] ^
                t[3 * 256 + Int(two & 0xff)] ^ t[2 * 256 + Int((two >> 8) & 0xff)] ^
                t[1 * 256 + Int((two >> 16) & 0xff)] ^ t[Int(two >> 24)]
            i += 8
        }
        while i < n {
            c = t[Int((c ^ UInt32(data[i])) & 0xff)] ^ (c >> 8)
            i += 1
        }
    }
    return c ^ 0xFFFF_FFFF
}

// ---------------------------------------------------------------- writing

extension Array where Element == UInt8 {
    mutating func varint(_ v: UInt64) {
        var v = v
        while v >= 0x80 {
            append(UInt8(truncatingIfNeeded: v) | 0x80)
            v >>= 7
        }
        append(UInt8(v))
    }
    mutating func varint(_ v: Int) { varint(UInt64(v)) }
    mutating func svarint(_ v: Int64) { varint(zigzag(v)) }
    mutating func u16le(_ v: UInt16) {
        append(UInt8(truncatingIfNeeded: v))
        append(UInt8(truncatingIfNeeded: v >> 8))
    }
    mutating func u32le(_ v: UInt32) {
        append(UInt8(truncatingIfNeeded: v))
        append(UInt8(truncatingIfNeeded: v >> 8))
        append(UInt8(truncatingIfNeeded: v >> 16))
        append(UInt8(truncatingIfNeeded: v >> 24))
    }
    mutating func i32le(_ v: Int32) { u32le(UInt32(bitPattern: v)) }
    mutating func u64le(_ v: UInt64) {
        u32le(UInt32(truncatingIfNeeded: v))
        u32le(UInt32(truncatingIfNeeded: v >> 32))
    }
    mutating func i64le(_ v: Int64) { u64le(UInt64(bitPattern: v)) }
    /// varint length + bytes
    mutating func vstr(_ s: String) {
        varint(s.utf8.count)
        append(contentsOf: s.utf8)
    }
    mutating func vstr(_ s: [UInt8]) {
        varint(s.count)
        append(contentsOf: s)
    }
    /// Overwrite 4 bytes at `at` with a little-endian u32.
    mutating func patchU32(_ at: Int, _ v: UInt32) {
        self[at] = UInt8(truncatingIfNeeded: v)
        self[at + 1] = UInt8(truncatingIfNeeded: v >> 8)
        self[at + 2] = UInt8(truncatingIfNeeded: v >> 16)
        self[at + 3] = UInt8(truncatingIfNeeded: v >> 24)
    }
}

// ---------------------------------------------------------------- reading

/// Little-endian u32 at offset `i` of a byte array (caller checks bounds).
@inline(__always) func le32(_ b: [UInt8], _ i: Int) -> UInt32 {
    UInt32(b[i]) | UInt32(b[i + 1]) << 8 | UInt32(b[i + 2]) << 16 | UInt32(b[i + 3]) << 24
}

/// Bounds-checked reader over a byte array; every primitive throws
/// `VError.corrupt` instead of reading past the end.
struct Reader {
    let data: [UInt8]
    var pos: Int
    let end: Int

    init(_ data: [UInt8], from: Int = 0, to: Int? = nil) {
        self.data = data
        pos = from
        end = to ?? data.count
    }

    var rest: Int { end - pos }

    mutating func byte() throws -> UInt8 {
        guard pos < end else { throw VError.corrupt }
        pos += 1
        return data[pos - 1]
    }

    /// Skip `n` bytes; returns the range skipped.
    mutating func take(_ n: Int) throws -> Range<Int> {
        guard n >= 0, n <= rest else { throw VError.corrupt }
        pos += n
        return (pos - n)..<pos
    }

    mutating func bytes(_ n: Int) throws -> [UInt8] {
        Array(data[try take(n)])
    }

    mutating func u16le() throws -> UInt16 {
        guard rest >= 2 else { throw VError.corrupt }
        let v = UInt16(data[pos]) | UInt16(data[pos + 1]) << 8
        pos += 2
        return v
    }

    mutating func u32le() throws -> UInt32 {
        guard rest >= 4 else { throw VError.corrupt }
        let v = le32(data, pos)
        pos += 4
        return v
    }

    mutating func i32le() throws -> Int32 { Int32(bitPattern: try u32le()) }

    mutating func u64le() throws -> UInt64 {
        let lo = UInt64(try u32le())
        let hi = UInt64(try u32le())
        return lo | hi << 32
    }

    mutating func i64le() throws -> Int64 { Int64(bitPattern: try u64le()) }

    mutating func varint() throws -> UInt64 {
        var v: UInt64 = 0
        var shift: UInt64 = 0
        while true {
            let b = try byte()
            if shift == 63 && b > 1 { throw VError.corrupt }
            v |= UInt64(b & 0x7f) << shift
            if b & 0x80 == 0 { return v }
            shift += 7
            if shift > 63 { throw VError.corrupt }
        }
    }

    mutating func svarint() throws -> Int64 { unzigzag(try varint()) }

    /// varint length + bytes (as a range into `data`)
    mutating func vstr() throws -> Range<Int> {
        let n = try varint()
        guard n <= UInt64(rest) else { throw VError.corrupt }
        return try take(Int(n))
    }

    /// varint length + bytes, decoded as (lossy) UTF-8
    mutating func vstring() throws -> String {
        String(decoding: data[try vstr()], as: UTF8.self)
    }
}

// ---------------------------------------------------------------- Simple-8b

let selCount: [Int] = [240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1]
let selBits: [UInt64] = [0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60]
let MAX_SIMPLE8B: UInt64 = (1 << 60) - 1

/// Append Simple-8b words for `vals` (each must be <= MAX_SIMPLE8B).
/// Returns the number of words written.
@discardableResult
func simple8bEncode(_ out: inout [UInt8], _ vals: [UInt64]) -> Int {
    var w = [UInt64](repeating: 0, count: vals.count)
    let n = vals.withUnsafeBufferPointer { v in w.withUnsafeMutableBufferPointer { simple8bWords(v, $0) } }
    for k in 0..<n { out.u64le(w[k]) }
    return n
}

/// The Simple-8b words for `v` into `w` (room for v.count words: each word
/// holds at least one value); returns the word count. Greedy as Zig: the
/// first selector, in order, whose values all fit.
@inline(__always)
private func simple8bWords(_ v: UnsafeBufferPointer<UInt64>, _ w: UnsafeMutableBufferPointer<UInt64>) -> Int {
    selCount.withUnsafeBufferPointer { sc in
        selBits.withUnsafeBufferPointer { sb in
            var i = 0
            var words = 0
            let n = v.count
            while i < n {
                let remaining = n - i
                var sel = 0
                while sel < 16 {
                    // zero-run selectors only for full runs, so the decoder knows n
                    if sel < 2 && remaining < sc[sel] {
                        sel += 1
                        continue
                    }
                    let e = i + min(sc[sel], remaining)
                    let bits = sb[sel]
                    var j = i
                    // x needs more than `bits` bits <=> x >> bits != 0 (bits <= 60)
                    while j < e && v[j] >> bits == 0 { j += 1 }
                    if j == e { break }
                    sel += 1
                }
                precondition(sel < 16, "simple8b value exceeds 60 bits")
                let k = min(sc[sel], remaining)
                var word = UInt64(sel) << 60
                if sel >= 2 {
                    let bits = sb[sel]
                    for j in 0..<k { word |= v[i + j] << (bits * UInt64(j)) }
                }
                w[words] = word
                words += 1
                i += k
            }
            return words
        }
    }
}

/// Decode exactly `count` values from `nwords` words into out[at..<at+count].
func simple8bDecode(_ r: inout Reader, _ nwords: Int, _ out: inout [UInt64], at: Int, count: Int) throws {
    var i = 0
    for _ in 0..<nwords {
        let word = try r.u64le()
        let sel = Int(word >> 60)
        let n = selCount[sel]
        let bits = selBits[sel]
        let take = min(n, count - i)
        if take == 0 { throw VError.corrupt }
        if sel < 2 {
            if n > count - i { throw VError.corrupt }
            for k in 0..<n { out[at + i + k] = 0 }
        } else {
            let mask: UInt64 = (1 << bits) - 1
            for k in 0..<take { out[at + i + k] = (word >> (bits * UInt64(k))) & mask }
        }
        i += take
    }
    if i != count { throw VError.corrupt }
}

// ---------------------------------------------------------------- columns

enum Mode: UInt8 {
    case empty = 0, constant = 1, frame = 2, delta = 3, dod = 4
}

/// A value span of more than 2^60 cannot be expressed (never produced).
struct Overflow: Error {}

/// Scratch space reused across columns so steady-state encoding doesn't allocate.
final class Scratch {
    var vals: [Int64] = []
    var u: [UInt64] = []
    var w: [UInt64] = []
    var runs: [UInt8] = []
    var cand: [UInt8] = []
    var best: [UInt8] = []
}

/// One mode's header and Simple-8b payload for `vals` (2 or more values)
/// onto `out`; false if a value does not fit 60 bits. `u` and `w` are
/// scratch with room for vals.count values.
private func encodeMode(_ vals: UnsafeBufferPointer<Int64>, _ u: UnsafeMutableBufferPointer<UInt64>, _ w: UnsafeMutableBufferPointer<UInt64>,
                        _ out: inout [UInt8], _ mode: Mode) -> Bool {
    let n = vals.count
    var m = 0
    switch mode {
    case .frame:
        var lo = vals[0]
        for v in vals where v < lo { lo = v }
        out.svarint(lo)
        for v in vals {
            u[m] = UInt64(bitPattern: v &- lo)
            m += 1
        }
    case .delta:
        out.svarint(vals[0])
        if n > 1 {
            for i in 1..<n {
                u[m] = zigzag(vals[i] &- vals[i - 1])
                m += 1
            }
        }
    case .dod:
        out.svarint(vals[0])
        if n >= 2 {
            var pd = vals[1] &- vals[0]
            out.svarint(pd)
            if n > 2 {
                for i in 2..<n {
                    let d = vals[i] &- vals[i - 1]
                    u[m] = zigzag(d &- pd)
                    m += 1
                    pd = d
                }
            }
        }
    default:
        fatalError("encodeMode")
    }
    let uv = UnsafeBufferPointer(rebasing: u[0..<m])
    for x in uv where x > MAX_SIMPLE8B { return false }
    // the word count comes first
    let nw = simple8bWords(uv, w)
    out.varint(nw)
    for k in 0..<nw { w[k] = w[k].littleEndian }
    out.append(contentsOf: UnsafeRawBufferPointer(UnsafeBufferPointer(rebasing: w[0..<nw])))
    return true
}

/// Encode one column (MISSING = absent) onto `out`.
func encodeColumn<C: Collection>(_ s: Scratch, _ out: inout [UInt8], _ slots: C) throws where C.Element == Int64 {
    // the scratch buffers are moved out of the class for the loops (no
    // exclusivity checks or copies on each access) and back at the end
    var vals: [Int64] = [], runs: [UInt8] = [], u: [UInt64] = [], w: [UInt64] = [], cand: [UInt8] = [], best: [UInt8] = []
    swap(&vals, &s.vals)
    swap(&runs, &s.runs)
    swap(&u, &s.u)
    swap(&w, &s.w)
    swap(&cand, &s.cand)
    swap(&best, &s.best)
    defer {
        swap(&vals, &s.vals)
        swap(&runs, &s.runs)
        swap(&u, &s.u)
        swap(&w, &s.w)
        swap(&cand, &s.cand)
        swap(&best, &s.best)
    }
    vals.removeAll(keepingCapacity: true)
    runs.removeAll(keepingCapacity: true)
    var nruns: UInt64 = 0
    var present = true
    var run: UInt64 = 0
    for v in slots {
        let p = v != MISSING
        if p != present {
            runs.varint(run)
            nruns += 1
            run = 0
            present = p
        }
        run += 1
        if p { vals.append(v) }
    }
    runs.varint(run)
    nruns += 1
    out.varint(nruns)
    out.append(contentsOf: runs)

    if vals.isEmpty {
        out.append(Mode.empty.rawValue)
        return
    }
    let first = vals[0]
    if vals.allSatisfy({ $0 == first }) {
        out.append(Mode.constant.rawValue)
        out.svarint(first)
        return
    }
    if u.count < vals.count { u = [UInt64](repeating: 0, count: vals.count) }
    if w.count < vals.count { w = [UInt64](repeating: 0, count: vals.count) }
    var best_: Mode? = nil
    vals.withUnsafeBufferPointer { vb in
        u.withUnsafeMutableBufferPointer { ub in
            w.withUnsafeMutableBufferPointer { wb in
                for m in [Mode.frame, .delta, .dod] {
                    cand.removeAll(keepingCapacity: true)
                    if !encodeMode(vb, ub, wb, &cand, m) { continue }
                    if best_ == nil || cand.count < best.count {
                        best_ = m
                        swap(&cand, &best)
                    }
                }
            }
        }
    }
    guard let m = best_ else { throw Overflow() }
    out.append(m.rawValue)
    out.append(contentsOf: best)
}

private func readWords(_ r: inout Reader, _ u: inout [UInt64], at: Int, count: Int) throws {
    let nw = try r.varint()
    if nw > UInt64(r.rest / 8) { throw VError.corrupt }
    try simple8bDecode(&r, Int(nw), &u, at: at, count: count)
}

/// Decode a column into out[at..<at+n]. `u` is scratch.
func decodeColumn(_ r: inout Reader, _ out: inout [Int64], at: Int, n: Int, _ u: inout [UInt64]) throws {
    let nruns = try r.varint()
    if nruns == 0 || nruns > UInt64(n) + 1 { throw VError.corrupt }
    var pos = 0
    var present = true
    var npresent = 0
    for _ in 0..<Int(nruns) {
        let run = try r.varint()
        if run > UInt64(n - pos) { throw VError.corrupt }
        let k = Int(run)
        let fill: Int64 = present ? 0 : MISSING
        for j in 0..<k { out[at + pos + j] = fill }
        if present { npresent += k }
        pos += k
        present.toggle()
    }
    if pos != n { throw VError.corrupt }
    let mode = try r.byte()
    if mode == Mode.empty.rawValue {
        if npresent == 0 { return }
        throw VError.corrupt
    }
    if npresent == 0 { throw VError.corrupt }
    if u.count < npresent { u = [UInt64](repeating: 0, count: npresent) }
    switch mode {
    case 1:
        let c = UInt64(bitPattern: try r.svarint())
        for j in 0..<npresent { u[j] = c }
    case 2:
        let lo = try r.svarint()
        try readWords(&r, &u, at: 0, count: npresent)
        for j in 0..<npresent { u[j] = UInt64(bitPattern: lo &+ Int64(bitPattern: u[j])) }
    case 3:
        var prev = try r.svarint()
        try readWords(&r, &u, at: 1, count: npresent - 1)
        u[0] = UInt64(bitPattern: prev)
        if npresent > 1 {
            for j in 1..<npresent {
                prev = prev &+ unzigzag(u[j])
                u[j] = UInt64(bitPattern: prev)
            }
        }
    case 4:
        var prev = try r.svarint()
        u[0] = UInt64(bitPattern: prev)
        if npresent >= 2 {
            var d = try r.svarint()
            prev = prev &+ d
            u[1] = UInt64(bitPattern: prev)
            try readWords(&r, &u, at: 2, count: npresent - 2)
            if npresent > 2 {
                for j in 2..<npresent {
                    d = d &+ unzigzag(u[j])
                    prev = prev &+ d
                    u[j] = UInt64(bitPattern: prev)
                }
            }
        } else {
            try readWords(&r, &u, at: 0, count: 0)
        }
    default:
        throw VError.corrupt
    }
    var j = 0
    for i in at..<(at + n) where out[i] != MISSING {
        out[i] = Int64(bitPattern: u[j])
        j += 1
    }
}
