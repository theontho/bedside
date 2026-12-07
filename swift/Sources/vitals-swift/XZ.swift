// A small .xz decoder (LZMA2 filter only, which is what Python's lzma module
// writes by default) for `import-host-telemetry`. Zig gets this from
// std.compress.xz; Swift's standard library has no compression, and the port
// takes no third-party packages, so this is written from the xz file format
// and LZMA specifications. Whole-buffer only: the output array doubles as the
// LZMA dictionary. Every read is bounds-checked and every corrupt input
// throws VError.corrupt; nothing traps.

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

/// Range decoder over a byte range of the input.
private struct RangeDecoder {
    let data: [UInt8]
    var pos: Int
    let end: Int
    var range: UInt32 = 0xFFFF_FFFF
    var code: UInt32 = 0

    init(_ data: [UInt8], _ pos: Int, _ end: Int) throws {
        self.data = data
        self.pos = pos
        self.end = end
        if end - pos < 5 || data[pos] != 0 { throw VError.corrupt }
        for i in 1..<5 { code = code << 8 | UInt32(data[pos + i]) }
        self.pos += 5
        if code == 0xFFFF_FFFF { throw VError.corrupt }
    }

    @inline(__always) mutating func normalize() throws {
        if range < 1 << 24 {
            guard pos < end else { throw VError.corrupt }
            range <<= 8
            code = code << 8 | UInt32(data[pos])
            pos += 1
        }
    }

    @inline(__always) mutating func bit(_ p: inout UInt16) throws -> UInt32 {
        try normalize()
        let bound = (range >> 11) &* UInt32(p)
        if code < bound {
            range = bound
            p &+= (2048 - p) >> 5
            return 0
        }
        range &-= bound
        code &-= bound
        p &-= p >> 5
        return 1
    }

    mutating func direct(_ count: Int) throws -> UInt32 {
        var r: UInt32 = 0
        for _ in 0..<count {
            try normalize()
            range >>= 1
            if code >= range {
                code &-= range
                r = r << 1 | 1
            } else {
                r <<= 1
            }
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

/// Decode an LZMA2 stream at data[pos..<end], appending to `out`. Returns the
/// position after the end marker.
private func lzma2(_ data: [UInt8], _ start: Int, _ end: Int, _ out: inout [UInt8]) throws -> Int {
    var pos = start
    var lz = LZMA()
    var dictStart = out.count
    var needProps = true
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
            needProps = false
        } else if needProps {
            throw VError.corrupt
        }
        if mode >= 1 { lz.resetState() }
        guard end - pos >= packed else { throw VError.corrupt }
        var rc = try RangeDecoder(data, pos, pos + packed)
        out.reserveCapacity(out.count + unpacked)
        try lz.decodeChunk(&rc, &out, unpacked, dictStart)
        pos += packed
    }
}

private func readVarint(_ d: [UInt8], _ pos: inout Int, _ end: Int) throws -> UInt64 {
    var v: UInt64 = 0
    for i in 0..<9 {
        guard pos < end else { throw VError.corrupt }
        let b = d[pos]
        pos += 1
        v |= UInt64(b & 0x7f) << UInt64(7 * i)
        if b & 0x80 == 0 { return v }
    }
    throw VError.corrupt
}

/// Decompress a whole .xz file (one or more streams, LZMA2 blocks).
func xzDecode(_ d: [UInt8], maxOut: Int = 1 << 30) throws -> [UInt8] {
    let magic: [UInt8] = [0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00]
    var out: [UInt8] = []
    var pos = 0
    while pos < d.count {
        // stream padding between streams: zero bytes in groups of four
        if d[pos] == 0 {
            pos += 1
            continue
        }
        guard d.count - pos >= 12, Array(d[pos..<(pos + 6)]) == magic else { throw VError("BadHeader") }
        guard crc32(d[(pos + 6)..<(pos + 8)]) == le32(d, pos + 8) else { throw VError("WrongChecksum") }
        guard d[pos + 6] == 0 else { throw VError("Unsupported") }
        let check = Int(d[pos + 7] & 0x0F)
        let checkSize = check == 0 ? 0 : check == 1 ? 4 : check == 4 ? 8 : check == 10 ? 32 : -1
        if checkSize < 0 { throw VError("UnsupportedCheck") }
        pos += 12
        // blocks until the index
        while true {
            guard pos < d.count else { throw VError.corrupt }
            if d[pos] == 0 { break } // index indicator
            let hsize = (Int(d[pos]) + 1) * 4
            guard d.count - pos >= hsize else { throw VError("EndOfStream") }
            guard crc32(d[pos..<(pos + hsize - 4)]) == le32(d, pos + hsize - 4) else { throw VError("WrongChecksum") }
            let flags = d[pos + 1]
            var hp = pos + 2
            let hend = pos + hsize - 4
            if flags & 0x3C != 0 { throw VError.corrupt }
            let nfilters = Int(flags & 3) + 1
            if flags & 0x40 != 0 { _ = try readVarint(d, &hp, hend) }
            if flags & 0x80 != 0 { _ = try readVarint(d, &hp, hend) }
            for f in 0..<nfilters {
                let id = try readVarint(d, &hp, hend)
                let psize = Int(try readVarint(d, &hp, hend))
                guard hend - hp >= psize else { throw VError.corrupt }
                if f != nfilters - 1 || id != 0x21 || psize != 1 { throw VError("UnsupportedFilter") }
                hp += psize
            }
            pos += hsize
            let blockStart = out.count
            let after = try lzma2(d, pos, d.count, &out)
            if out.count > maxOut { throw VError.tooLarge }
            // block padding to a multiple of four, then the check
            var p = after
            while (p - pos) % 4 != 0 {
                guard p < d.count, d[p] == 0 else { throw VError.corrupt }
                p += 1
            }
            guard d.count - p >= checkSize else { throw VError.corrupt }
            let block = out[blockStart...]
            if check == 1 && crc32(block) != le32(d, p) { throw VError("WrongChecksum") }
            if check == 4 {
                var want: UInt64 = 0
                for k in 0..<8 { want |= UInt64(d[p + k]) << UInt64(8 * k) }
                if crc64(block) != want { throw VError("WrongChecksum") }
            }
            pos = p + checkSize
        }
        // index: skip it (records are only sizes), then the 12-byte footer
        let indexStart = pos
        pos += 1
        let nrec = try readVarint(d, &pos, d.count)
        if nrec > UInt64(d.count) { throw VError.corrupt }
        for _ in 0..<nrec {
            _ = try readVarint(d, &pos, d.count)
            _ = try readVarint(d, &pos, d.count)
        }
        while (pos - indexStart) % 4 != 0 {
            guard pos < d.count else { throw VError.corrupt }
            pos += 1
        }
        pos += 4 // index CRC32
        guard d.count - pos >= 12, d[pos + 10] == 0x59, d[pos + 11] == 0x5A else { throw VError.corrupt }
        pos += 12
    }
    return out
}
