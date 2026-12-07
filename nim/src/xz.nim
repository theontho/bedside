## A small .xz decoder (LZMA2 filter only, which is what Python's lzma module
## writes by default) for `import-host-telemetry`. Zig uses std.compress.xz;
## this port is stdlib only, so it follows the xz file format and LZMA
## specifications (as the TypeScript and Swift ports' decoders do). Whole
## buffer only: the output doubles as the LZMA dictionary. Every read is
## bounds-checked, corrupt input raises XzError, and nothing loops forever.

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
  if result.code == 0xffffffff'u32: fail()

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
  var lz: Lzma
  var dictStart = o.len
  var needProps = true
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
      needProps = false
    elif needProps:
      fail()
    if mode >= 1: lz.resetState()
    if stop - pos < packed: fail()
    var rc = initRange(d, pos, pos + packed)
    lz.decodeChunk(rc, d, o, unpacked, dictStart)
    pos += packed

proc readVarint(d: openArray[char], pos: var int, stop: int): int =
  var v = 0
  for i in 0 ..< 9:
    if pos >= stop: fail()
    let b = ord(d[pos])
    inc pos
    if i == 8 and b > 0x7f: fail()
    if i >= 8 and (b and 0x7f) > 0: fail()   # past 2^56: not a size this decoder can hold
    v = v or ((b and 0x7f) shl (7 * i))
    if (b and 0x80) == 0: return v
  fail()

proc le32(d: openArray[char], p: int): uint32 =
  uint32(ord(d[p])) or uint32(ord(d[p + 1])) shl 8 or uint32(ord(d[p + 2])) shl 16 or uint32(ord(d[p + 3])) shl 24

proc decodeStream(d: openArray[char], o: var Output) =
  ## The blocks, index and footer of the stream whose 12-byte header was
  ## checked; trailing bytes after the footer are ignored (as Zig does).
  let check = ord(d[7]) and 0x0f
  let checkSize = case check
    of 0: 0
    of 1: 4
    of 4: 8
    of 10: 32
    else: -1
  if checkSize < 0: fail("Unsupported")
  var pos = 12
  var blocks = 0
  while true:
    if pos >= d.len: fail()
    if d[pos] == '\0': break
    let hsize = (ord(d[pos]) + 1) * 4
    if d.len - pos < hsize: fail()
    if crc32(d.toOpenArray(pos, pos + hsize - 5)) != le32(d, pos + hsize - 4): fail("WrongChecksum")
    let flags = ord(d[pos + 1])
    var hp = pos + 2
    let hend = pos + hsize - 4
    if (flags and 0x3c) != 0: fail()
    let nfilters = (flags and 3) + 1
    if (flags and 0x40) != 0: discard readVarint(d, hp, hend)
    if (flags and 0x80) != 0: discard readVarint(d, hp, hend)
    for f in 0 ..< nfilters:
      let id = readVarint(d, hp, hend)
      let psize = readVarint(d, hp, hend)
      if hend - hp < psize: fail()
      if f != nfilters - 1 or id != 0x21 or psize != 1: fail("Unsupported")
      hp += psize
    pos += hsize
    let blockStart = o.len
    var p = lzma2(d, pos, d.len, o)
    while (p - pos) mod 4 != 0:
      if p >= d.len or d[p] != '\0': fail()
      inc p
    if d.len - p < checkSize: fail()
    # Zig does not check these (its decoder has them as TODO); a block whose
    # check fails is rejected here rather than imported
    if check == 1 and crc32(o.buf.toOpenArray(blockStart, o.len - 1)) != le32(d, p): fail("WrongChecksum")
    if check == 4:
      var want = 0'u64
      for k in 0 ..< 8: want = want or (uint64(ord(d[p + k])) shl (8 * k))
      if crc64(o.buf.toOpenArray(blockStart, o.len - 1)) != want: fail("WrongChecksum")
    pos = p + checkSize
    inc blocks
  let indexStart = pos
  var ip = pos + 1
  let nrec = readVarint(d, ip, d.len)
  if nrec != blocks: fail()
  for _ in 0 ..< nrec:
    discard readVarint(d, ip, d.len)
    discard readVarint(d, ip, d.len)
  pos = ip
  while (pos - indexStart) mod 4 != 0:
    if pos >= d.len or d[pos] != '\0': fail()
    inc pos
  if d.len - pos < 4 or crc32(d.toOpenArray(indexStart, pos - 1)) != le32(d, pos): fail("WrongChecksum")
  pos += 4
  if d.len - pos < 12 or d[pos + 10] != 'Y' or d[pos + 11] != 'Z': fail()
  if crc32(d.toOpenArray(pos + 4, pos + 9)) != le32(d, pos): fail("WrongChecksum")
  if (int(le32(d, pos + 4)) + 1) * 4 != pos - indexStart: fail()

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
