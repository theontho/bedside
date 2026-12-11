## Column codec: integer series -> compact bytes (docs/FORMAT.md, "Column
## encoding"). A column is a fixed number of slots; each slot holds a scaled
## integer or MISSING.
##
##   presence   varint run count, then run lengths (present, missing, ...)
##   mode       u8: 0 empty, 1 const, 2 frame-of-reference, 3 delta, 4 delta-of-delta
##   payload    mode-specific header varints + Simple-8b words

import sys

type
  Mode* = enum
    mEmpty = 0, mConst = 1, mFrame = 2, mDelta = 3, mDod = 4

  Scratch* = object
    ## Reused across columns so steady-state encoding doesn't allocate.
    vals: seq[int64]
    u: seq[uint64]
    tmp: array[4, string]

  OverflowErr = object of CatchableError

const
  selCount = [240'u8, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1]
  selBits = [0'u8, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60]
  maxSimple8b* = (1'u64 shl 60) - 1

proc simple8bEncode*(outp: var string, vals: openArray[uint64]): int =
  ## Append Simple-8b words for vals (each <= maxSimple8b); returns word count.
  ## The inner loops walk a checked sub-range (one bounds check per word, not
  ## one per value) and compare with the largest value that fits in `bits`
  ## (v needs more than `bits` bits exactly when v > 2^bits - 1).
  var i = 0
  while i < vals.len:
    let remaining = vals.len - i
    var sel = 0
    while sel < 16:
      let n = min(int(selCount[sel]), remaining)
      # zero-run selectors only for full runs, so the decoder knows n
      if sel < 2 and remaining < int(selCount[sel]):
        inc sel
        continue
      let limit = (1'u64 shl selBits[sel]) - 1
      var ok = true
      for v in vals.toOpenArray(i, i + n - 1):
        if v > limit:
          ok = false
          break
      if ok: break
      inc sel
    assert sel < 16
    let n = min(int(selCount[sel]), remaining)
    var word = uint64(sel) shl 60
    if sel >= 2:
      let bits = int(selBits[sel])
      var sh = 0
      for v in vals.toOpenArray(i, i + n - 1):
        word = word or (v shl sh)
        sh += bits
    outp.addU64(word)
    inc result
    i += n

proc simple8bDecode*(r: var Reader, nwords: int, outp: var openArray[uint64]) =
  ## Decode exactly outp.len values from nwords words.
  var i = 0
  for w in 0 ..< nwords:
    let word = r.u64()
    let sel = int(word shr 60)
    let n = int(selCount[sel])
    let bits = int(selBits[sel])
    let take = min(n, outp.len - i)
    if take == 0: corrupt()
    if sel < 2:
      if n > outp.len - i: corrupt()
      for k in i ..< i + n: outp[k] = 0
    else:
      let mask = (1'u64 shl bits) - 1
      for k in 0 ..< take:
        outp[i + k] = (word shr (bits * k)) and mask
    i += take
  if i != outp.len: corrupt()

proc encodeMode(s: var Scratch, outp: var string, mode: Mode, vals: openArray[int64]) =
  s.u.setLen(0)
  case mode
  of mEmpty: discard
  of mConst: outp.addSvarint(vals[0])
  of mFrame:
    var lo = vals[0]
    for v in vals: lo = min(lo, v)
    outp.addSvarint(lo)
    for v in vals: s.u.add cast[uint64](wrapSub(v, lo))
  of mDelta:
    outp.addSvarint(vals[0])
    var prev = vals[0]
    for k in 1 ..< vals.len:
      s.u.add zigzag(wrapSub(vals[k], prev))
      prev = vals[k]
  of mDod:
    outp.addSvarint(vals[0])
    if vals.len >= 2:
      var pd = wrapSub(vals[1], vals[0])
      outp.addSvarint(pd)
      var prev = vals[1]
      for k in 2 ..< vals.len:
        let d = wrapSub(vals[k], prev)
        s.u.add zigzag(wrapSub(d, pd))
        pd = d
        prev = vals[k]
  if mode == mEmpty or mode == mConst: return
  for x in s.u:
    if x > maxSimple8b: raise newException(OverflowErr, "Overflow")
  # the word count comes first, so encode into a sub-buffer
  s.tmp[3].setLen(0)
  let n = simple8bEncode(s.tmp[3], s.u)
  outp.addVarint(uint64(n))
  outp.add s.tmp[3]

proc encodeColumn*(s: var Scratch, outp: var string, slots: openArray[int64]): bool =
  ## Encode one column (MISSING = absent). False when the present values span
  ## more than 2^60 (never produced by vitals).
  s.vals.setLen(0)
  s.tmp[0].setLen(0)
  var nruns = 0
  var present = true
  var run = 0
  for v in slots:
    let p = v != MISSING
    if p != present:
      s.tmp[0].addVarint(uint64(run))
      inc nruns
      run = 0
      present = p
    inc run
    if p: s.vals.add v
  s.tmp[0].addVarint(uint64(run))
  inc nruns
  outp.addVarint(uint64(nruns))
  outp.add s.tmp[0]
  if s.vals.len == 0:
    outp.addByte(uint8(mEmpty))
    return true
  var allSame = true
  for v in s.vals:
    if v != s.vals[0]:
      allSame = false
      break
  if allSame:
    outp.addByte(uint8(mConst))
    outp.addSvarint(s.vals[0])
    return true
  var best = -1
  var bestLen = high(int)
  var vals: seq[int64]
  swap(vals, s.vals)
  defer: swap(vals, s.vals)
  for m in [mFrame, mDelta, mDod]:
    s.tmp[1].setLen(0)
    try:
      encodeMode(s, s.tmp[1], m, vals)
    except OverflowErr:
      continue
    if s.tmp[1].len < bestLen:
      bestLen = s.tmp[1].len
      best = ord(m)
      swap(s.tmp[1], s.tmp[2])
  if best < 0: return false
  outp.addByte(uint8(best))
  outp.add s.tmp[2]
  true

proc readWords(r: var Reader, outp: var openArray[uint64]) =
  let nw = r.varint()
  if nw > uint64(r.rest div 8): corrupt()
  simple8bDecode(r, int(nw), outp)

proc decodeColumn*(r: var Reader, outp: var openArray[int64], u: var seq[uint64]) =
  ## Decode a column into outp (whose length is the slot count). `u` is scratch.
  let nruns = r.varint()
  if nruns == 0 or nruns > uint64(outp.len + 1): corrupt()
  var pos = 0
  var present = true
  var npresent = 0
  for k in 0 ..< int(nruns):
    let run = r.varint()
    if run > uint64(outp.len - pos): corrupt()
    let n = int(run)
    let fill = if present: 0'i64 else: MISSING
    for j in pos ..< pos + n: outp[j] = fill
    if present: npresent += n
    pos += n
    present = not present
  if pos != outp.len: corrupt()
  let mb = r.readByte()
  if mb > 4: corrupt()
  let mode = Mode(mb)
  if mode == mEmpty:
    if npresent != 0: corrupt()
    return
  if npresent == 0: corrupt()
  u.setLen(npresent)
  case mode
  of mEmpty: discard
  of mConst:
    let c = cast[uint64](r.svarint())
    for v in u.mitems: v = c
  of mFrame:
    let lo = r.svarint()
    readWords(r, u)
    for v in u.mitems: v = cast[uint64](wrapAdd(lo, cast[int64](v)))
  of mDelta:
    var prev = r.svarint()
    readWords(r, u.toOpenArray(1, u.len - 1))
    u[0] = cast[uint64](prev)
    for k in 1 ..< u.len:
      prev = wrapAdd(prev, unzigzag(u[k]))
      u[k] = cast[uint64](prev)
  of mDod:
    var prev = r.svarint()
    u[0] = cast[uint64](prev)
    if u.len >= 2:
      var d = r.svarint()
      prev = wrapAdd(prev, d)
      u[1] = cast[uint64](prev)
      readWords(r, u.toOpenArray(2, u.len - 1))
      for k in 2 ..< u.len:
        d = wrapAdd(d, unzigzag(u[k]))
        prev = wrapAdd(prev, d)
        u[k] = cast[uint64](prev)
    else:
      readWords(r, u.toOpenArray(1, 0))
  var j = 0
  for o in outp.mitems:
    if o != MISSING:
      o = cast[int64](u[j])
      inc j
