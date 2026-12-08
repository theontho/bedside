## A small .xz decoder (LZMA2 filter only, which is what Python's lzma module
## and the xz tool write by default) for `import-host-telemetry`. This port is
## stdlib only, so it follows the xz file format and LZMA specifications; the
## container is checked as the Zig reference's own xzText (testlangs/zig/src/import.zig)
## does: block header CRC32, reserved bits and declared sizes; each block's
## CRC32, CRC64 or SHA-256; the index (record count, unpadded and
## uncompressed sizes, padding, CRC32); the footer (CRC32, backward size,
## stream flags, "YZ"). Whole buffer only: the output doubles as the LZMA
## dictionary. Every read is bounds-checked, corrupt input raises XzError,
## and nothing loops forever.

import sys

type XzError* = object of CatchableError

proc fail(msg = "Corrupt") {.noreturn.} = raise newException(XzError, msg)

var crc64Table: array[256, uint64]
var crc64Ready = false

proc crc64(d: openArray[char]): uint64 =
  if not crc64Ready:
    for i in 0 ..< 256:
      var c = uint64(i)
      for _ in 0 ..< 8: c = (if (c and 1) != 0: 0xc96c5795d7870f42'u64 xor (c shr 1) else: c shr 1)
      crc64Table[i] = c
    crc64Ready = true
  var c = high(uint64)
  for b in d: c = crc64Table[int((c xor uint64(ord(b))) and 0xff)] xor (c shr 8)
  c xor high(uint64)

const sha256K = [
  0x428a2f98'u32, 0x71374491'u32, 0xb5c0fbcf'u32, 0xe9b5dba5'u32, 0x3956c25b'u32, 0x59f111f1'u32, 0x923f82a4'u32, 0xab1c5ed5'u32,
  0xd807aa98'u32, 0x12835b01'u32, 0x243185be'u32, 0x550c7dc3'u32, 0x72be5d74'u32, 0x80deb1fe'u32, 0x9bdc06a7'u32, 0xc19bf174'u32,
  0xe49b69c1'u32, 0xefbe4786'u32, 0x0fc19dc6'u32, 0x240ca1cc'u32, 0x2de92c6f'u32, 0x4a7484aa'u32, 0x5cb0a9dc'u32, 0x76f988da'u32,
  0x983e5152'u32, 0xa831c66d'u32, 0xb00327c8'u32, 0xbf597fc7'u32, 0xc6e00bf3'u32, 0xd5a79147'u32, 0x06ca6351'u32, 0x14292967'u32,
  0x27b70a85'u32, 0x2e1b2138'u32, 0x4d2c6dfc'u32, 0x53380d13'u32, 0x650a7354'u32, 0x766a0abb'u32, 0x81c2c92e'u32, 0x92722c85'u32,
  0xa2bfe8a1'u32, 0xa81a664b'u32, 0xc24b8b70'u32, 0xc76c51a3'u32, 0xd192e819'u32, 0xd6990624'u32, 0xf40e3585'u32, 0x106aa070'u32,
  0x19a4c116'u32, 0x1e376c08'u32, 0x2748774c'u32, 0x34b0bcb5'u32, 0x391c0cb3'u32, 0x4ed8aa4a'u32, 0x5b9cca4f'u32, 0x682e6ff3'u32,
  0x748f82ee'u32, 0x78a5636f'u32, 0x84c87814'u32, 0x8cc70208'u32, 0x90befffa'u32, 0xa4506ceb'u32, 0xbef9a3f7'u32, 0xc67178f2'u32]

proc sha256*(d: openArray[char]): array[32, uint8] =
  ## SHA-256 (FIPS 180-4), the xz SHA-256 check.
  var h = [0x6a09e667'u32, 0xbb67ae85'u32, 0x3c6ef372'u32, 0xa54ff53a'u32,
           0x510e527f'u32, 0x9b05688c'u32, 0x1f83d9ab'u32, 0x5be0cd19'u32]
  proc rotr(x: uint32, n: int): uint32 {.inline.} = (x shr n) or (x shl (32 - n))
  proc blk(h: var array[8, uint32], p: openArray[uint8]) =
    var w: array[64, uint32]
    for i in 0 ..< 16:
      w[i] = (uint32(p[4*i]) shl 24) or (uint32(p[4*i+1]) shl 16) or (uint32(p[4*i+2]) shl 8) or uint32(p[4*i+3])
    for i in 16 ..< 64:
      let s0 = rotr(w[i-15], 7) xor rotr(w[i-15], 18) xor (w[i-15] shr 3)
      let s1 = rotr(w[i-2], 17) xor rotr(w[i-2], 19) xor (w[i-2] shr 10)
      w[i] = w[i-16] + s0 + w[i-7] + s1
    var a = h[0]
    var b = h[1]
    var c = h[2]
    var dd = h[3]
    var e = h[4]
    var f = h[5]
    var g = h[6]
    var hh = h[7]
    for i in 0 ..< 64:
      let t1 = hh + (rotr(e, 6) xor rotr(e, 11) xor rotr(e, 25)) + ((e and f) xor ((not e) and g)) + sha256K[i] + w[i]
      let t2 = (rotr(a, 2) xor rotr(a, 13) xor rotr(a, 22)) + ((a and b) xor (a and c) xor (b and c))
      hh = g
      g = f
      f = e
      e = dd + t1
      dd = c
      c = b
      b = a
      a = t1 + t2
    h[0] += a; h[1] += b; h[2] += c; h[3] += dd; h[4] += e; h[5] += f; h[6] += g; h[7] += hh
  var buf: array[128, uint8]
  var i = 0
  while d.len - i >= 64:
    for k in 0 ..< 64: buf[k] = uint8(ord(d[i + k]))
    blk(h, buf.toOpenArray(0, 63))
    i += 64
  let n = d.len - i
  for k in 0 ..< 128: buf[k] = 0
  for k in 0 ..< n: buf[k] = uint8(ord(d[i + k]))
  buf[n] = 0x80
  let tl = if n + 9 <= 64: 64 else: 128
  let bits = uint64(d.len) * 8
  for k in 0 ..< 8: buf[tl - 1 - k] = uint8((bits shr (8 * k)) and 0xff)
  blk(h, buf.toOpenArray(0, 63))
  if tl == 128: blk(h, buf.toOpenArray(64, 127))
  for k in 0 ..< 8:
    for j in 0 ..< 4: result[4 * k + j] = uint8((h[k] shr (24 - 8 * j)) and 0xff)

type
  Output = object
    buf: string
    len: int
    max: int

proc ensure(o: var Output, n: int) =
  if o.len + n <= o.buf.len: return
  if o.len + n > o.max: fail("TooLarge")
  var cap = max(o.buf.len, 1 shl 16)
  while cap < o.len + n: cap *= 2
  o.buf.setLen(min(cap, max(o.max, o.len + n)))

type
  RangeDec = object
    rng, code: uint32
    pos, stop: int

proc initRange(d: openArray[char], pos, stop: int): RangeDec =
  if stop - pos < 5 or d[pos] != '\0': fail()
  result = RangeDec(rng: 0xffffffff'u32, pos: pos + 5, stop: stop)
  for i in 1 ..< 5: result.code = (result.code shl 8) or uint32(ord(d[pos + i]))

template normalize(rc: var RangeDec, d: openArray[char]) =
  if rc.rng < (1'u32 shl 24):
    if rc.pos >= rc.stop: fail()
    rc.rng = rc.rng shl 8
    rc.code = (rc.code shl 8) or uint32(ord(d[rc.pos]))
    inc rc.pos

proc bit(rc: var RangeDec, d: openArray[char], p: var openArray[uint16], i: int): int =
  rc.normalize(d)
  let pr = p[i]
  let bound = (rc.rng shr 11) * uint32(pr)
  if rc.code < bound:
    rc.rng = bound
    p[i] = pr + ((2048'u16 - pr) shr 5)
    return 0
  rc.rng -= bound
  rc.code -= bound
  p[i] = pr - (pr shr 5)
  1

proc direct(rc: var RangeDec, d: openArray[char], count: int): int =
  for _ in 0 ..< count:
    rc.normalize(d)
    rc.rng = rc.rng shr 1
    if rc.code >= rc.rng:
      rc.code -= rc.rng
      result = result * 2 + 1
    else:
      result = result * 2

proc tree(rc: var RangeDec, d: openArray[char], p: var openArray[uint16], base, bits: int): int =
  var m = 1
  for _ in 0 ..< bits: m = (m shl 1) or rc.bit(d, p, base + m)
  m - (1 shl bits)

proc reverseTree(rc: var RangeDec, d: openArray[char], p: var openArray[uint16], base, bits: int): int =
  var m = 1
  for k in 0 ..< bits:
    let b = rc.bit(d, p, base + m)
    m = (m shl 1) or b
    result = result or (b shl k)

const probInit = 1024'u16

type
  LenDec = object
    p: array[2 + 16 * 8 + 16 * 8 + 256, uint16]

  Lzma = object
    lc, lp, pb, state: int
    reps: array[4, int]
    literal: seq[uint16]
    isMatch: array[12 * 16, uint16]
    isRep, isRepG0, isRepG1, isRepG2: array[12, uint16]
    isRep0Long: array[12 * 16, uint16]
    posSlot: array[4 * 64, uint16]
    posSpecial: array[115, uint16]
    align: array[16, uint16]
    lenDec, repLenDec: LenDec

proc reset(l: var LenDec) =
  for x in l.p.mitems: x = probInit

proc decode(l: var LenDec, rc: var RangeDec, d: openArray[char], posState: int): int =
  if rc.bit(d, l.p, 0) == 0: return rc.tree(d, l.p, 2 + posState * 8, 3)
  if rc.bit(d, l.p, 1) == 0: return 8 + rc.tree(d, l.p, 2 + 128 + posState * 8, 3)
  16 + rc.tree(d, l.p, 2 + 256, 8)

proc setProps(lz: var Lzma, b: int) =
  var v = b
  if v >= 9 * 5 * 5: fail()
  lz.lc = v mod 9
  v = v div 9
  lz.lp = v mod 5
  lz.pb = v div 5
  if lz.lc + lz.lp > 4: fail()

proc resetState(lz: var Lzma) =
  lz.state = 0
  lz.reps = [0, 0, 0, 0]
  lz.literal.setLen(0x300 shl (lz.lc + lz.lp))
  for x in lz.literal.mitems: x = probInit
  for x in lz.isMatch.mitems: x = probInit
  for x in lz.isRep.mitems: x = probInit
  for x in lz.isRepG0.mitems: x = probInit
  for x in lz.isRepG1.mitems: x = probInit
  for x in lz.isRepG2.mitems: x = probInit
  for x in lz.isRep0Long.mitems: x = probInit
  for x in lz.posSlot.mitems: x = probInit
  for x in lz.posSpecial.mitems: x = probInit
  for x in lz.align.mitems: x = probInit
  lz.lenDec.reset()
  lz.repLenDec.reset()

proc decodeChunk(lz: var Lzma, rc: var RangeDec, d: openArray[char], o: var Output, unpacked, dictStart: int) =
  let target = o.len + unpacked
  o.ensure(unpacked)
  let pbMask = (1 shl lz.pb) - 1
  let lpMask = (1 shl lz.lp) - 1
  while o.len < target:
    let pos = o.len
    let posState = pos and pbMask
    if rc.bit(d, lz.isMatch, lz.state * 16 + posState) == 0:
      let prev = if pos > dictStart: ord(o.buf[pos - 1]) else: 0
      let base = 0x300 * (((pos and lpMask) shl lz.lc) + (prev shr (8 - lz.lc)))
      var sym = 1
      if lz.state >= 7:
        let dd = pos - lz.reps[0] - 1
        if dd < dictStart: fail()
        var matchByte = ord(o.buf[dd])
        while sym < 0x100:
          let matchBit = (matchByte shr 7) and 1
          matchByte = (matchByte shl 1) and 0xff
          let b = rc.bit(d, lz.literal, base + ((1 + matchBit) shl 8) + sym)
          sym = (sym shl 1) or b
          if matchBit != b: break
      while sym < 0x100: sym = (sym shl 1) or rc.bit(d, lz.literal, base + sym)
      o.buf[o.len] = char(sym and 0xff)
      inc o.len
      lz.state = (if lz.state < 4: 0 elif lz.state < 10: lz.state - 3 else: lz.state - 6)
      continue
    var length: int
    if rc.bit(d, lz.isRep, lz.state) == 1:
      if pos <= dictStart: fail()
      if rc.bit(d, lz.isRepG0, lz.state) == 0:
        if rc.bit(d, lz.isRep0Long, lz.state * 16 + posState) == 0:
          lz.state = (if lz.state < 7: 9 else: 11)
          let dd = pos - lz.reps[0] - 1
          if dd < dictStart: fail()
          o.buf[o.len] = o.buf[dd]
          inc o.len
          continue
      else:
        var dist: int
        if rc.bit(d, lz.isRepG1, lz.state) == 0:
          dist = lz.reps[1]
        else:
          if rc.bit(d, lz.isRepG2, lz.state) == 0:
            dist = lz.reps[2]
          else:
            dist = lz.reps[3]
            lz.reps[3] = lz.reps[2]
          lz.reps[2] = lz.reps[1]
        lz.reps[1] = lz.reps[0]
        lz.reps[0] = dist
      length = lz.repLenDec.decode(rc, d, posState)
      lz.state = (if lz.state < 7: 8 else: 11)
    else:
      lz.reps[3] = lz.reps[2]
      lz.reps[2] = lz.reps[1]
      lz.reps[1] = lz.reps[0]
      length = lz.lenDec.decode(rc, d, posState)
      lz.state = (if lz.state < 7: 7 else: 10)
      let lenState = min(length, 3)
      let slot = rc.tree(d, lz.posSlot, lenState * 64, 6)
      var dist: int
      if slot < 4:
        dist = slot
      else:
        let nbits = (slot shr 1) - 1
        dist = (2 or (slot and 1)) shl nbits
        if slot < 14:
          dist += rc.reverseTree(d, lz.posSpecial, dist - slot, nbits)
        else:
          dist += rc.direct(d, nbits - 4) * 16
          dist += rc.reverseTree(d, lz.align, 0, 4)
      lz.reps[0] = dist
    length += 2
    let dd = pos - lz.reps[0] - 1
    if dd < dictStart or length > target - pos: fail()
    for k in 0 ..< length:
      o.buf[o.len] = o.buf[dd + k]
      inc o.len

proc lzma2(d: openArray[char], start, stop: int, o: var Output): int =
  ## Decode one LZMA2 stream; returns the position after its end marker.
  var pos = start
  # Zig's decoder starts with lc = lp = pb = 0 and fresh state, so a first
  # LZMA chunk without properties is decoded rather than refused
  var lz: Lzma
  lz.resetState()
  var dictStart = o.len
  while true:
    if pos >= stop: fail()
    let ctl = ord(d[pos])
    inc pos
    if ctl == 0: return pos
    if ctl == 1 or ctl == 2:
      if stop - pos < 2: fail()
      let size = (ord(d[pos]) shl 8) + ord(d[pos + 1]) + 1
      pos += 2
      if stop - pos < size: fail()
      if ctl == 1: dictStart = o.len
      o.ensure(size)
      for k in 0 ..< size: o.buf[o.len + k] = d[pos + k]
      o.len += size
      pos += size
      continue
    if ctl < 0x80 or stop - pos < 4: fail()
    let unpacked = ((ctl and 0x1f) shl 16) + (ord(d[pos]) shl 8) + ord(d[pos + 1]) + 1
    let packed = (ord(d[pos + 2]) shl 8) + ord(d[pos + 3]) + 1
    pos += 4
    let mode = (ctl shr 5) and 3
    if mode == 3: dictStart = o.len
    if mode >= 2:
      if pos >= stop: fail()
      lz.setProps(ord(d[pos]))
      inc pos
    if mode >= 1: lz.resetState()
    if stop - pos < packed: fail()
    var rc = initRange(d, pos, pos + packed)
    lz.decodeChunk(rc, d, o, unpacked, dictStart)
    # the range coder reads ahead after the last bit (as Zig's does): the
    # chunk must use exactly its packed size
    rc.normalize(d)
    if rc.pos != rc.stop: fail()
    # the range coder must end at code 0 (liblzma's rc_is_finished, Zig since
    # zig-fixes3): damage in the chunk's last bytes that decodes to the same
    # bytes is still corrupt
    if rc.code != 0: fail()
    pos += packed

proc leb128(d: openArray[char], pos: var int, stop: int): uint64 =
  ## Unsigned LEB128 into 64 bits, as Zig's takeLeb128(u64): an error when
  ## the value needs more bits; continuation bytes after the 10th must be 0.
  var v = 0'u64
  for i in 0 ..< 10:
    if pos >= stop: fail()
    let b = uint64(ord(d[pos]))
    inc pos
    let bits = b and 0x7f
    var more = (b and 0x80) != 0
    v = v or (bits shl (7 * i))
    if i == 9:
      var fits = (bits shr 1) == 0
      while more:
        if pos >= stop: fail()
        let nb = ord(d[pos])
        inc pos
        if (nb and 0x7f) != 0: fits = false
        more = (nb and 0x80) != 0
      if not fits: fail()
      return v
    if not more: return v
  v

proc le32(d: openArray[char], p: int): uint32 =
  uint32(ord(d[p])) or uint32(ord(d[p + 1])) shl 8 or uint32(ord(d[p + 2])) shl 16 or uint32(ord(d[p + 3])) shl 24

proc le64(d: openArray[char], p: int): uint64 =
  for k in 0 ..< 8: result = result or (uint64(ord(d[p + k])) shl (8 * k))

proc decodeStream(d: openArray[char], o: var Output) =
  ## The blocks, index and footer of the stream whose 12-byte header was
  ## checked; trailing bytes after the footer are ignored (as Zig does).
  # stream flags: a zero byte, then the check type in the low 4 bits
  if d[6] != '\0' or (ord(d[7]) and 0xf0) != 0: fail()
  let check = ord(d[7])
  let checkSize = case check
    of 0: 0
    of 1: 4
    of 4: 8
    of 10: 32
    else: -1
  if checkSize < 0: fail("Unsupported")
  var pos = 12
  # per block: unpadded size (header + data + check), uncompressed size
  var records: seq[(uint64, uint64)]
  while true:
    if pos >= d.len: fail()
    if d[pos] == '\0': break  # the index
    let hsize = (ord(d[pos]) + 1) * 4
    if d.len - pos < hsize: fail()
    let hend = pos + hsize - 4
    if crc32(d.toOpenArray(pos, hend - 1)) != le32(d, hend): fail("WrongChecksum")
    let flags = ord(d[pos + 1])
    if (flags and 0x3c) != 0: fail()            # reserved bits
    if (flags and 0x03) != 0: fail("Unsupported")  # more than one filter
    var hp = pos + 2
    var packedSize, unpackedSize = -1'i64
    if (flags and 0x40) != 0:
      let v = leb128(d, hp, hend)
      packedSize = (if v > uint64(high(int64)): high(int64) else: int64(v))
    if (flags and 0x80) != 0:
      let v = leb128(d, hp, hend)
      unpackedSize = (if v > uint64(high(int64)): high(int64) else: int64(v))
    if leb128(d, hp, hend) != 0x21: fail("Unsupported")  # LZMA2 only
    if leb128(d, hp, hend) != 1: fail()
    if hp >= hend: fail()
    inc hp  # dictionary size (the whole block is the window)
    for k in hp ..< hend:
      if d[k] != '\0': fail()
    pos += hsize
    let blockStart = o.len
    let p = lzma2(d, pos, d.len, o)
    let packedN = p - pos
    let size = o.len - blockStart
    if packedSize >= 0 and packedSize != packedN: fail()
    if unpackedSize >= 0 and unpackedSize != size: fail()
    var q = p
    for _ in 0 ..< (4 - (hsize + packedN) mod 4) mod 4:
      if q >= d.len or d[q] != '\0': fail()
      inc q
    if d.len - q < checkSize: fail()
    let ok = case check
      of 1: crc32(o.buf.toOpenArray(blockStart, o.len - 1)) == le32(d, q)
      of 4: crc64(o.buf.toOpenArray(blockStart, o.len - 1)) == le64(d, q)
      of 10:
        let h = sha256(o.buf.toOpenArray(blockStart, o.len - 1))
        var same = true
        for k in 0 ..< 32:
          if uint8(ord(d[q + k])) != h[k]: same = false
        same
      else: true
    if not ok: fail("WrongChecksum")
    pos = q + checkSize
    records.add((uint64(hsize + packedN + checkSize), uint64(size)))
  # index
  let indexStart = pos
  var ip = pos + 1
  if leb128(d, ip, d.len) != uint64(records.len): fail()
  for r in records:
    if leb128(d, ip, d.len) != r[0]: fail()
    if leb128(d, ip, d.len) != r[1]: fail()
  pos = ip
  while (pos - indexStart) mod 4 != 0:
    if pos >= d.len or d[pos] != '\0': fail()
    inc pos
  let indexSize = pos - indexStart
  if d.len - pos < 4 or crc32(d.toOpenArray(indexStart, pos - 1)) != le32(d, pos): fail("WrongChecksum")
  pos += 4
  # footer: CRC32 of (backward size, flags), backward size, flags, "YZ"
  if d.len - pos < 12: fail()
  if crc32(d.toOpenArray(pos + 4, pos + 9)) != le32(d, pos): fail("WrongChecksum")
  if (uint64(le32(d, pos + 4)) + 1) * 4 != uint64(indexSize + 4): fail()
  if d[pos + 8] != d[6] or d[pos + 9] != d[7] or d[pos + 10] != 'Y' or d[pos + 11] != 'Z': fail()

proc xzDecode*(d: openArray[char], maxOut = 1 shl 30): string =
  ## Decompress the first stream of an .xz file (LZMA2 blocks). Errors are
  ## named as Zig's std.compress.xz reports them: EndOfStream, NotXzStream or
  ## WrongChecksum for the stream header, ReadFailed for anything after it.
  const magic = "\xfd7zXZ\x00"
  if d.len < 6: fail("EndOfStream")
  for i in 0 ..< 6:
    if d[i] != magic[i]: fail("NotXzStream")
  if d.len < 12: fail("EndOfStream")
  if crc32(d.toOpenArray(6, 7)) != le32(d, 8): fail("WrongChecksum")
  var o = Output(max: maxOut)
  try:
    decodeStream(d, o)
  except XzError:
    fail("ReadFailed")
  o.buf.setLen(o.len)
  o.buf
