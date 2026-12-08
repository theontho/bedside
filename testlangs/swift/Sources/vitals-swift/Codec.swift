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

let crcTable: [UInt32] = {
    var t = [UInt32](repeating: 0, count: 256)
    for i in 0..<256 {
        var c = UInt32(i)
        for _ in 0..<8 { c = (c & 1) != 0 ? 0xEDB8_8320 ^ (c >> 1) : c >> 1 }
        t[i] = c
    }
    return t
}()

/// IEEE CRC32 (zlib/PNG).
func crc32<C: Collection>(_ data: C) -> UInt32 where C.Element == UInt8 {
    var c: UInt32 = 0xFFFF_FFFF
    crcTable.withUnsafeBufferPointer { t in
        for b in data { c = t[Int((c ^ UInt32(b)) & 0xff)] ^ (c >> 8) }
    }
    return c ^ 0xFFFF_FFFF
}

func crc32(_ data: UnsafeRawBufferPointer) -> UInt32 {
    var c: UInt32 = 0xFFFF_FFFF
    crcTable.withUnsafeBufferPointer { t in
        for b in data { c = t[Int((c ^ UInt32(b)) & 0xff)] ^ (c >> 8) }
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

@inline(__always) func bitsNeeded(_ v: UInt64) -> UInt64 { UInt64(64 - v.leadingZeroBitCount) }

/// Append Simple-8b words for `vals` (each must be <= MAX_SIMPLE8B).
/// Returns the number of words written.
@discardableResult
func simple8bEncode(_ out: inout [UInt8], _ vals: [UInt64]) -> Int {
    var i = 0
    var words = 0
    let n = vals.count
    while i < n {
        let remaining = n - i
        var sel = 0
        while sel < 16 {
            // zero-run selectors only for full runs, so the decoder knows n
            if sel < 2 && remaining < selCount[sel] {
                sel += 1
                continue
            }
            let k = min(selCount[sel], remaining)
            let bits = selBits[sel]
            var fits = true
            for j in i..<(i + k) where bitsNeeded(vals[j]) > bits {
                fits = false
                break
            }
            if fits { break }
            sel += 1
        }
        precondition(sel < 16, "simple8b value exceeds 60 bits")
        let k = min(selCount[sel], remaining)
        var word = UInt64(sel) << 60
        if sel >= 2 {
            let bits = selBits[sel]
            for j in 0..<k { word |= vals[i + j] << (bits * UInt64(j)) }
        }
        out.u64le(word)
        words += 1
        i += k
    }
    return words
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
    var runs: [UInt8] = []
    var cand: [UInt8] = []
    var best: [UInt8] = []
    var words: [UInt8] = []
}

private func encodeMode(_ s: Scratch, _ out: inout [UInt8], _ mode: Mode) -> Bool {
    s.u.removeAll(keepingCapacity: true)
    let vals = s.vals
    switch mode {
    case .frame:
        let lo = vals.min()!
        out.svarint(lo)
        for v in vals { s.u.append(UInt64(bitPattern: v &- lo)) }
    case .delta:
        out.svarint(vals[0])
        if vals.count > 1 {
            for i in 1..<vals.count { s.u.append(zigzag(vals[i] &- vals[i - 1])) }
        }
    case .dod:
        out.svarint(vals[0])
        if vals.count >= 2 {
            var pd = vals[1] &- vals[0]
            out.svarint(pd)
            if vals.count > 2 {
                for i in 2..<vals.count {
                    let d = vals[i] &- vals[i - 1]
                    s.u.append(zigzag(d &- pd))
                    pd = d
                }
            }
        }
    default:
        fatalError("encodeMode")
    }
    for x in s.u where x > MAX_SIMPLE8B { return false }
    // the word count comes first, so encode into a side buffer
    s.words.removeAll(keepingCapacity: true)
    let n = simple8bEncode(&s.words, s.u)
    out.varint(n)
    out.append(contentsOf: s.words)
    return true
}

/// Encode one column (MISSING = absent) onto `out`.
func encodeColumn<C: Collection>(_ s: Scratch, _ out: inout [UInt8], _ slots: C) throws where C.Element == Int64 {
    s.vals.removeAll(keepingCapacity: true)
    s.runs.removeAll(keepingCapacity: true)
    var nruns: UInt64 = 0
    var present = true
    var run: UInt64 = 0
    for v in slots {
        let p = v != MISSING
        if p != present {
            s.runs.varint(run)
            nruns += 1
            run = 0
            present = p
        }
        run += 1
        if p { s.vals.append(v) }
    }
    s.runs.varint(run)
    nruns += 1
    out.varint(nruns)
    out.append(contentsOf: s.runs)

    if s.vals.isEmpty {
        out.append(Mode.empty.rawValue)
        return
    }
    let first = s.vals[0]
    if s.vals.allSatisfy({ $0 == first }) {
        out.append(Mode.constant.rawValue)
        out.svarint(first)
        return
    }
    var best: Mode? = nil
    for m in [Mode.frame, .delta, .dod] {
        s.cand.removeAll(keepingCapacity: true)
        if !encodeMode(s, &s.cand, m) { continue }
        if best == nil || s.cand.count < s.best.count {
            best = m
            swap(&s.cand, &s.best)
        }
    }
    guard let m = best else { throw Overflow() }
    out.append(m.rawValue)
    out.append(contentsOf: s.best)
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
