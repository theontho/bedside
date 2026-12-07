// A small .xz decoder (LZMA2 filter only, which is what Python's lzma module
// writes by default) for `import-host-telemetry`. Zig walks the container
// itself (xzText, with std.compress.lzma2 for the data); Swift's standard
// library has no compression, and the port takes no third-party packages, so
// this is written from the xz file format and LZMA specifications and follows
// Zig's checks and error names. Whole-buffer only: the output array doubles
// as the LZMA dictionary. Every read is bounds-checked and every corrupt
// input throws; nothing traps.

private let crc64Table: [UInt64] = {
    var t = [UInt64](repeating: 0, count: 256)
    for i in 0..<256 {
        var c = UInt64(i)
        for _ in 0..<8 { c = (c & 1) != 0 ? 0xC96C_5795_D787_0F42 ^ (c >> 1) : c >> 1 }
        t[i] = c
    }
    return t
}()

func crc64(_ data: ArraySlice<UInt8>) -> UInt64 {
    var c: UInt64 = ~0
    for b in data { c = crc64Table[Int((c ^ UInt64(b)) & 0xff)] ^ (c >> 8) }
    return ~c
}

/// Range decoder over the input from `pos`, normalized after each bit as
/// Zig's (so a chunk's bytes are counted as Zig counts them: a chunk must
/// use exactly its packed size).
private struct RangeDecoder {
    let data: [UInt8]
    var pos: Int
    var range: UInt32 = 0xFFFF_FFFF
    var code: UInt32 = 0

    init(_ data: [UInt8], _ pos: Int) throws {
        self.data = data
        self.pos = pos
        guard data.count - pos >= 5 else { throw VError.corrupt }
        if data[pos] != 0 { throw VError.corrupt } // Zig: InvalidRangeCode
        for i in 1..<5 { code = code << 8 | UInt32(data[pos + i]) }
        self.pos += 5
    }

    @inline(__always) mutating func normalize() throws {
        if range < 1 << 24 {
            guard pos < data.count else { throw VError.corrupt }
            range <<= 8
            code = code << 8 | UInt32(data[pos])
            pos += 1
        }
    }

    @inline(__always) mutating func bit(_ p: inout UInt16) throws -> UInt32 {
        let bound = (range >> 11) &* UInt32(p)
        if code < bound {
            range = bound
            p &+= (2048 - p) >> 5
            try normalize()
            return 0
        }
        range &-= bound
        code &-= bound
        p &-= p >> 5
        try normalize()
        return 1
    }

    mutating func direct(_ count: Int) throws -> UInt32 {
        var r: UInt32 = 0
        for _ in 0..<count {
            range >>= 1
            if code >= range {
                code &-= range
                r = r << 1 | 1
            } else {
                r <<= 1
            }
            try normalize()
        }
        return r
    }

    /// Bit tree of `bits` levels over probs[base...]
    mutating func tree(_ probs: inout [UInt16], _ base: Int, _ bits: Int) throws -> UInt32 {
        var m: UInt32 = 1
        for _ in 0..<bits { m = m << 1 | (try bit(&probs[base + Int(m)])) }
        return m - (1 << UInt32(bits))
    }

    mutating func reverseTree(_ probs: inout [UInt16], _ base: Int, _ bits: Int) throws -> UInt32 {
        var m: UInt32 = 1
        var r: UInt32 = 0
        for i in 0..<bits {
            let b = try bit(&probs[base + Int(m)])
            m = m << 1 | b
            r |= b << UInt32(i)
        }
        return r
    }
}

private let PROB_INIT: UInt16 = 1024

/// Length decoder probabilities: choice, choice2, low[16][8], mid[16][8], high[256].
private struct LenDecoder {
    var p = [UInt16](repeating: PROB_INIT, count: 2 + 16 * 8 + 16 * 8 + 256)

    mutating func reset() { for i in p.indices { p[i] = PROB_INIT } }

    mutating func decode(_ rc: inout RangeDecoder, _ posState: Int) throws -> Int {
        if try rc.bit(&p[0]) == 0 { return Int(try rc.tree(&p, 2 + posState * 8, 3)) }
        if try rc.bit(&p[1]) == 0 { return 8 + Int(try rc.tree(&p, 2 + 128 + posState * 8, 3)) }
        return 16 + Int(try rc.tree(&p, 2 + 256, 8))
    }
}

/// LZMA decoder state that persists across LZMA2 chunks.
private struct LZMA {
    var lc = 0, lp = 0, pb = 0
    var state = 0
    var reps = [0, 0, 0, 0]
    var literal: [UInt16] = []
    var isMatch = [UInt16](repeating: PROB_INIT, count: 12 * 16)
    var isRep = [UInt16](repeating: PROB_INIT, count: 12)
    var isRepG0 = [UInt16](repeating: PROB_INIT, count: 12)
    var isRepG1 = [UInt16](repeating: PROB_INIT, count: 12)
    var isRepG2 = [UInt16](repeating: PROB_INIT, count: 12)
    var isRep0Long = [UInt16](repeating: PROB_INIT, count: 12 * 16)
    var posSlot = [UInt16](repeating: PROB_INIT, count: 4 * 64)
    var posSpecial = [UInt16](repeating: PROB_INIT, count: 115)
    var align = [UInt16](repeating: PROB_INIT, count: 16)
    var lenDec = LenDecoder()
    var repLenDec = LenDecoder()

    mutating func setProps(_ b: UInt8) throws {
        var d = Int(b)
        if d >= 9 * 5 * 5 { throw VError.corrupt }
        lc = d % 9
        d /= 9
        lp = d % 5
        pb = d / 5
        if lc + lp > 4 { throw VError.corrupt }
    }

    mutating func resetState() {
        state = 0
        reps = [0, 0, 0, 0]
        literal = [UInt16](repeating: PROB_INIT, count: 0x300 << (lc + lp))
        for arr in [\LZMA.isMatch, \LZMA.isRep, \LZMA.isRepG0, \LZMA.isRepG1, \LZMA.isRepG2, \LZMA.isRep0Long, \LZMA.posSlot, \LZMA.posSpecial, \LZMA.align] {
            for i in self[keyPath: arr].indices { self[keyPath: arr][i] = PROB_INIT }
        }
        lenDec.reset()
        repLenDec.reset()
    }

    /// Decode one LZMA2 chunk: exactly `unpacked` bytes appended to `out`.
    /// `dictStart` is where the current dictionary begins in `out`.
    mutating func decodeChunk(_ rc: inout RangeDecoder, _ out: inout [UInt8], _ unpacked: Int, _ dictStart: Int) throws {
        let target = out.count + unpacked
        let pbMask = (1 << pb) - 1
        let lpMask = (1 << lp) - 1
        while out.count < target {
            let pos = out.count
            let posState = pos & pbMask
            if try rc.bit(&isMatch[state * 16 + posState]) == 0 {
                // literal
                let prev = pos > dictStart ? Int(out[pos - 1]) : 0
                let base = 0x300 * (((pos & lpMask) << lc) + (prev >> (8 - lc)))
                var sym: UInt32 = 1
                if state >= 7 {
                    let d = pos - reps[0] - 1
                    guard d >= dictStart else { throw VError.corrupt }
                    var matchByte = UInt32(out[d])
                    while sym < 0x100 {
                        let matchBit = (matchByte >> 7) & 1
                        matchByte <<= 1
                        let b = try rc.bit(&literal[base + Int(((1 + matchBit) << 8) + sym)])
                        sym = sym << 1 | b
                        if matchBit != b { break }
                    }
                }
                while sym < 0x100 { sym = sym << 1 | (try rc.bit(&literal[base + Int(sym)])) }
                out.append(UInt8(truncatingIfNeeded: sym))
                state = state < 4 ? 0 : (state < 10 ? state - 3 : state - 6)
                continue
            }
            var len: Int
            if try rc.bit(&isRep[state]) == 1 {
                guard pos > dictStart else { throw VError.corrupt }
                if try rc.bit(&isRepG0[state]) == 0 {
                    if try rc.bit(&isRep0Long[state * 16 + posState]) == 0 {
                        // short rep: one byte at rep0
                        state = state < 7 ? 9 : 11
                        let d = pos - reps[0] - 1
                        guard d >= dictStart else { throw VError.corrupt }
                        out.append(out[d])
                        continue
                    }
                } else {
                    let dist: Int
                    if try rc.bit(&isRepG1[state]) == 0 {
                        dist = reps[1]
                    } else {
                        if try rc.bit(&isRepG2[state]) == 0 {
                            dist = reps[2]
                        } else {
                            dist = reps[3]
                            reps[3] = reps[2]
                        }
                        reps[2] = reps[1]
                    }
                    reps[1] = reps[0]
                    reps[0] = dist
                }
                len = try repLenDec.decode(&rc, posState)
                state = state < 7 ? 8 : 11
            } else {
                reps[3] = reps[2]
                reps[2] = reps[1]
                reps[1] = reps[0]
                len = try lenDec.decode(&rc, posState)
                state = state < 7 ? 7 : 10
                let lenState = min(len, 3)
                let slot = Int(try rc.tree(&posSlot, lenState * 64, 6))
                var dist: Int
                if slot < 4 {
                    dist = slot
                } else {
                    let nbits = (slot >> 1) - 1
                    dist = (2 | (slot & 1)) << nbits
                    if slot < 14 {
                        dist += Int(try rc.reverseTree(&posSpecial, dist - slot, nbits))
                    } else {
                        dist += Int(try rc.direct(nbits - 4)) << 4
                        dist += Int(try rc.reverseTree(&align, 0, 4))
                    }
                }
                reps[0] = dist
            }
            len += 2
            let d = pos - reps[0] - 1
            guard d >= dictStart, len <= target - pos else { throw VError.corrupt }
            // byte-by-byte: source and destination may overlap
            for k in 0..<len { out.append(out[d + k]) }
        }
    }
}

/// Decode an LZMA2 stream at data[start...], appending to `out`, as Zig's
/// std.compress.lzma2 does (default properties lc = lp = pb = 0 until a
/// chunk sets them). Returns the position after the end marker.
private func lzma2(_ data: [UInt8], _ start: Int, _ out: inout [UInt8], _ maxOut: Int) throws -> Int {
    let end = data.count
    var pos = start
    var lz = LZMA()
    lz.resetState()
    var dictStart = out.count
    while true {
        guard pos < end else { throw VError.corrupt }
        let ctl = data[pos]
        pos += 1
        if ctl == 0 { return pos }
        if ctl == 1 || ctl == 2 {
            guard end - pos >= 2 else { throw VError.corrupt }
            let size = Int(data[pos]) << 8 + Int(data[pos + 1]) + 1
            pos += 2
            guard end - pos >= size else { throw VError.corrupt }
            if ctl == 1 { dictStart = out.count }
            out.append(contentsOf: data[pos..<(pos + size)])
            pos += size
            continue
        }
        guard ctl >= 0x80, end - pos >= 4 else { throw VError.corrupt }
        let unpacked = (Int(ctl & 0x1F) << 16) + (Int(data[pos]) << 8) + Int(data[pos + 1]) + 1
        let packed = (Int(data[pos + 2]) << 8) + Int(data[pos + 3]) + 1
        pos += 4
        let mode = (ctl >> 5) & 3
        if mode == 3 { dictStart = out.count }
        if mode >= 2 {
            guard pos < end else { throw VError.corrupt }
            try lz.setProps(data[pos])
            pos += 1
        }
        if mode >= 1 { lz.resetState() }
        if out.count + unpacked > maxOut { throw VError.tooLarge }
        var rc = try RangeDecoder(data, pos)
        out.reserveCapacity(out.count + unpacked)
        try lz.decodeChunk(&rc, &out, unpacked, dictStart)
        // Zig: CompressedSizeMismatch
        guard rc.pos == pos + packed else { throw VError.corrupt }
        // the range coder must end at code 0 (liblzma's rc_is_finished, Zig
        // since zig-fixes3): damage in the chunk's last bytes that decodes
        // to the same bytes is still corrupt
        guard rc.code == 0 else { throw VError.corrupt }
        pos += packed
    }
}

/// An xz multibyte integer, read as Zig's takeLeb128(u64) (at most 64 bits).
private func readVarint(_ d: [UInt8], _ pos: inout Int, _ end: Int) throws -> UInt64 {
    var v: UInt64 = 0
    for i in 0..<10 {
        guard pos < end else { throw VError.corrupt }
        let b = d[pos]
        pos += 1
        if i == 9 && b & 0x7e != 0 { throw VError.corrupt }
        v |= UInt64(b & 0x7f) << UInt64(7 * i)
        if b & 0x80 == 0 { return v }
    }
    throw VError.corrupt
}

/// Decompress the first xz stream of a file, as Zig's xzText: verified are
/// each block header's CRC32, its reserved flag bits and the sizes it
/// declares; each block's check (CRC32, CRC64 or SHA-256 of its data); the
/// index (one record per block with the unpadded and uncompressed sizes
/// read, zero padding, CRC32); the footer (CRC32, backward size, the
/// header's stream flags, "YZ"). Bytes after the footer are ignored. Errors
/// are named as Zig's: EndOfStream, NotXzStream or WrongChecksum for the
/// 12-byte stream header, ReadFailed for anything after it.
func xzDecode(_ d: [UInt8], maxOut: Int = 1 << 30) throws -> [UInt8] {
    let magic: [UInt8] = [0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00]
    if d.count < 6 { throw VError("EndOfStream") }
    if Array(d[0..<6]) != magic { throw VError("NotXzStream") }
    if d.count < 12 { throw VError("EndOfStream") }
    if crc32(d[6..<8]) != le32(d, 8) { throw VError("WrongChecksum") }
    do {
        return try xzBody(d, maxOut)
    } catch let e as VError where e == VError.tooLarge {
        throw e
    } catch {
        throw VError("ReadFailed")
    }
}

private func xzBody(_ d: [UInt8], _ maxOut: Int) throws -> [UInt8] {
    // stream flags: a zero byte, then the check type in the low 4 bits
    if d[6] != 0 || d[7] & 0xF0 != 0 { throw VError.corrupt }
    let check = Int(d[7])
    let checkSize: Int
    switch check {
    case 0: checkSize = 0
    case 1: checkSize = 4
    case 4: checkSize = 8
    case 10: checkSize = 32
    default: throw VError.corrupt
    }
    var out: [UInt8] = []
    var pos = 12
    // per block: unpadded size (header + data + check), uncompressed size
    var records: [(UInt64, UInt64)] = []
    while true {
        guard pos < d.count else { throw VError.corrupt }
        if d[pos] == 0 { break } // the index
        let hsize = (Int(d[pos]) + 1) * 4
        guard d.count - pos >= hsize else { throw VError.corrupt }
        guard crc32(d[pos..<(pos + hsize - 4)]) == le32(d, pos + hsize - 4) else { throw VError.corrupt }
        let flags = d[pos + 1]
        var hp = pos + 2
        let hend = pos + hsize - 4
        if flags & 0x3C != 0 || flags & 0x03 != 0 { throw VError.corrupt } // reserved bits; one filter only
        let packedSize: UInt64? = flags & 0x40 != 0 ? try readVarint(d, &hp, hend) : nil
        let unpackedSize: UInt64? = flags & 0x80 != 0 ? try readVarint(d, &hp, hend) : nil
        if try readVarint(d, &hp, hend) != 0x21 { throw VError.corrupt } // LZMA2 only
        if try readVarint(d, &hp, hend) != 1 { throw VError.corrupt }
        guard hp < hend else { throw VError.corrupt }
        hp += 1 // dictionary size (the output grows as needed)
        if d[hp..<hend].contains(where: { $0 != 0 }) { throw VError.corrupt }
        let dataStart = pos + hsize
        let blockStart = out.count
        let after = try lzma2(d, dataStart, &out, maxOut)
        let packedN = after - dataStart
        let n = out.count - blockStart
        if let ps = packedSize, ps != UInt64(packedN) { throw VError.corrupt }
        if let us = unpackedSize, us != UInt64(n) { throw VError.corrupt }
        // block padding to a multiple of four, then the check
        var p = after
        while (hsize + p - dataStart) % 4 != 0 {
            guard p < d.count, d[p] == 0 else { throw VError.corrupt }
            p += 1
        }
        guard d.count - p >= checkSize else { throw VError.corrupt }
        let block = out[blockStart...]
        switch check {
        case 1: if crc32(block) != le32(d, p) { throw VError.corrupt }
        case 4:
            var want: UInt64 = 0
            for k in 0..<8 { want |= UInt64(d[p + k]) << UInt64(8 * k) }
            if crc64(block) != want { throw VError.corrupt }
        case 10: if sha256(block) != Array(d[p..<(p + 32)]) { throw VError.corrupt }
        default: break
        }
        records.append((UInt64(hsize + packedN + checkSize), UInt64(n)))
        pos = p + checkSize
    }
    // index
    let istart = pos
    pos += 1
    if try readVarint(d, &pos, d.count) != UInt64(records.count) { throw VError.corrupt }
    for r in records {
        if try readVarint(d, &pos, d.count) != r.0 { throw VError.corrupt }
        if try readVarint(d, &pos, d.count) != r.1 { throw VError.corrupt }
    }
    while (pos - istart) % 4 != 0 {
        guard pos < d.count, d[pos] == 0 else { throw VError.corrupt }
        pos += 1
    }
    let isize = pos - istart
    guard d.count - pos >= 4, crc32(d[istart..<pos]) == le32(d, pos) else { throw VError.corrupt }
    pos += 4
    // footer: CRC32 of (backward size, flags), backward size, flags, "YZ"
    guard d.count - pos >= 12 else { throw VError.corrupt }
    if crc32(d[(pos + 4)..<(pos + 10)]) != le32(d, pos) { throw VError.corrupt }
    if (UInt64(le32(d, pos + 4)) + 1) * 4 != UInt64(isize + 4) { throw VError.corrupt }
    if d[pos + 8] != d[6] || d[pos + 9] != d[7] || d[pos + 10] != 0x59 || d[pos + 11] != 0x5A { throw VError.corrupt }
    return out
}

/// SHA-256 (FIPS 180-4), the xz block check 0x0A.
func sha256(_ data: ArraySlice<UInt8>) -> [UInt8] {
    let k: [UInt32] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
        0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ]
    var h: [UInt32] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19]
    var msg = Array(data)
    let bits = UInt64(msg.count) &* 8
    msg.append(0x80)
    while msg.count % 64 != 56 { msg.append(0) }
    for i in (0..<8).reversed() { msg.append(UInt8(truncatingIfNeeded: bits >> UInt64(8 * i))) }
    var w = [UInt32](repeating: 0, count: 64)
    for blk in stride(from: 0, to: msg.count, by: 64) {
        for i in 0..<16 {
            let j = blk + i * 4
            w[i] = UInt32(msg[j]) << 24 | UInt32(msg[j + 1]) << 16 | UInt32(msg[j + 2]) << 8 | UInt32(msg[j + 3])
        }
        func rotr(_ x: UInt32, _ n: UInt32) -> UInt32 { x >> n | x << (32 - n) }
        for i in 16..<64 {
            let s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >> 3)
            let s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >> 10)
            w[i] = w[i - 16] &+ s0 &+ w[i - 7] &+ s1
        }
        var a = h[0], b = h[1], c = h[2], dd = h[3], e = h[4], f = h[5], g = h[6], hh = h[7]
        for i in 0..<64 {
            let s1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25)
            let ch = (e & f) ^ (~e & g)
            let t1 = hh &+ s1 &+ ch &+ k[i] &+ w[i]
            let s0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22)
            let maj = (a & b) ^ (a & c) ^ (b & c)
            let t2 = s0 &+ maj
            hh = g; g = f; f = e; e = dd &+ t1; dd = c; c = b; b = a; a = t1 &+ t2
        }
        h[0] &+= a; h[1] &+= b; h[2] &+= c; h[3] &+= dd; h[4] &+= e; h[5] &+= f; h[6] &+= g; h[7] &+= hh
    }
    var out: [UInt8] = []
    for x in h { for sh in [24, 16, 8, 0] as [UInt32] { out.append(UInt8(truncatingIfNeeded: x >> sh)) } }
    return out
}
