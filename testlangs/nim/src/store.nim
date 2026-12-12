## Chunk files, rollup tiers, retention and range queries (docs/FORMAT.md).

import std/[algorithm, strutils, math]
import sys, codec
when not isWindows:
  import std/posix

const
  chunkMagic* = "VTLC"
  chunkVersion* = 1'u16
  headerLen* = 28
  colN* = 0
  colMin* = 1
  colAvg* = 2
  colMax* = 3

type
  Kind* = enum
    kRaw = 0, kRollup = 1

  Tier* = object
    name*: string
    interval*: uint32     ## seconds per slot (raw tier: sampling interval)
    chunkSecs*: uint32
    retention*: int64     ## seconds

  Tiers* = object
    raw*, m1*, m15*: Tier

proc slots*(t: Tier): uint32 {.inline.} = t.chunkSecs div t.interval
proc chunkStart*(t: Tier, ts: int64): int64 {.inline.} = ts - floorMod64(ts, int64(t.chunkSecs))

proc defaultTiers*(): Tiers =
  Tiers(raw: Tier(name: "raw", interval: 1, chunkSecs: 3600, retention: 30 * 86400),
        m1: Tier(name: "1m", interval: 60, chunkSecs: 86400, retention: 2 * 365 * 86400),
        m15: Tier(name: "15m", interval: 900, chunkSecs: 7 * 86400, retention: 10 * 365 * 86400))

# ---------------------------------------------------------------- writer

type
  ChunkWriter* = object
    data*: string
    body: string
    nseries*: uint32
    ncols*: int

proc initChunkWriter*(kind: Kind, start: int64, interval, slots: uint32): ChunkWriter =
  result.ncols = if kind == kRaw: 1 else: 4
  result.data = chunkMagic
  result.data.addU16(chunkVersion)
  result.data.addByte(uint8(kind))
  result.data.addByte(0)
  result.data.addI64(start)
  result.data.addU32(interval)
  result.data.addU32(slots)
  result.data.addU32(0)   # nseries, patched in finish

proc addSeries*(w: var ChunkWriter, s: var Scratch, name: string, scale: uint32,
                cols: openArray[seq[int64]]): bool =
  ## cols: ncols columns of `slots` values. False when not encodable.
  w.body.setLen(0)
  for k in 0 ..< w.ncols:
    if not encodeColumn(s, w.body, cols[k]): return false
  w.data.addStrV(name)
  w.data.addVarint(uint64(scale))
  w.data.addByte(uint8(w.ncols))
  w.data.addVarint(uint64(w.body.len))
  w.data.add w.body
  inc w.nseries
  true

proc finish*(w: var ChunkWriter) =
  ## Patch the series count, append the CRC; the file is w.data.
  w.data.wrLe32(24, w.nseries)
  w.data.addU32(crc32(w.data))

# ---------------------------------------------------------------- reader

type
  Entry* = object
    name*: string
    scale*: uint32
    ncols*: int
    body*: Reader

  ChunkReader* = object
    kind*: Kind
    start*: int64
    interval*, slots*, nseries*: uint32
    r: Reader
    seen: uint32

proc openChunk*(data: openArray[char]): ChunkReader =
  ## Raises CorruptError. `data` must outlive the reader.
  if data.len < headerLen + 4: corrupt()
  if data.toOpenArray(0, 3) != chunkMagic.toOpenArray(0, 3): corrupt()
  if crc32(data.toOpenArray(0, data.len - 5)) != rdLe32(data, data.len - 4): corrupt()
  var r = initReader(data.toOpenArray(0, data.len - 5))
  r.skip(4)
  if r.u16() != chunkVersion: corrupt()
  let kind = r.readByte()
  if kind > 1: corrupt()
  discard r.readByte()
  result.kind = Kind(kind)
  result.start = r.i64()
  result.interval = r.u32()
  result.slots = r.u32()
  result.nseries = r.u32()
  if result.interval == 0 or result.slots == 0 or result.slots > (1'u32 shl 20): corrupt()
  result.r = r

proc next*(cr: var ChunkReader, e: var Entry): bool =
  ## True with the next entry, false at the end; raises CorruptError.
  if cr.seen >= cr.nseries: return false
  e.name = cr.r.strV()
  let scale = cr.r.varint()
  let ncols = int(cr.r.readByte())
  let blen = cr.r.varint()
  if blen > uint64(cr.r.rest): corrupt()
  e.body = cr.r.sub(int(blen))
  inc cr.seen
  if ncols != (if cr.kind == kRaw: 1 else: 4): corrupt()
  e.scale = uint32(min(scale, uint64(high(uint32))))
  e.ncols = ncols
  true

proc tryNext*(cr: var ChunkReader, e: var Entry): bool =
  ## Like next, but a corrupt entry ends the iteration.
  try: cr.next(e) except CorruptError: false

proc chunkEnd*(cr: ChunkReader): int64 = cr.start + int64(cr.slots) * int64(cr.interval)

proc decodeEntry*(e: Entry, outs: var openArray[seq[int64]], slots: int, u: var seq[uint64]) =
  ## Decode all ncols columns of e (each `slots` long). Raises CorruptError.
  var r = e.body
  for k in 0 ..< e.ncols:
    if outs[k].len != slots: outs[k].setLen(slots)
    decodeColumn(r, outs[k], u)

# ---------------------------------------------------------------- paths

proc tierDir*(root, tier: string): string = root & "/" & tier

proc parseChunkName*(name: string, start: var int64): bool =
  ## "<start>.vch" (Zig parseInt: optional sign, decimal digits).
  if not name.endsWith(".vch"): return false
  let s = name[0 ..< name.len - 4]
  if s.len == 0: return false
  var i = 0
  var neg = false
  if s[0] == '+' or s[0] == '-':
    neg = s[0] == '-'
    i = 1
  if i >= s.len: return false
  var v = 0'u64
  while i < s.len:
    let c = s[i]
    if c == '_':
      inc i
      continue
    if c notin {'0'..'9'}: return false
    let d = uint64(ord(c) - ord('0'))
    if v > (high(uint64) - d) div 10: return false
    v = v * 10 + d
    inc i
  if neg:
    if v > uint64(high(int64)) + 1: return false
    start = if v == uint64(high(int64)) + 1: low(int64) else: -int64(v)
  else:
    if v > uint64(high(int64)): return false
    start = int64(v)
  true

proc listChunks*(dir: string): seq[int64] =
  ## Sorted chunk start times in a tier directory.
  for name in listDir(dir):
    var s: int64
    if parseChunkName(name, s): result.add s
  result.sort()

proc readChunk*(dir: string, start: int64, outp: var string): bool =
  readFileMax(dir & "/" & $start & ".vch", 256 shl 20, outp)

# ---------------------------------------------------------------- batch

type
  Batch* = ref object
    ## Deferred durable writes, for import-host-telemetry (docs/FORMAT.md,
    ## "Durability of import-host-telemetry"; store.zig Batch). A chunk
    ## written through a batch goes to its temp file .tmp-<name> with no sync
    ## and is not renamed; reads of it through the batch (`path`) see the
    ## temp file. `flush` full-syncs every pending temp file once, then
    ## renames the rollup-tier files and full-syncs their directories, then
    ## renames the raw chunks and full-syncs the raw directory. `discardAll`
    ## (without a flush) deletes the pending temp files.
    root: string
    pending*: seq[(string, string)]

const BatchLimit* = 256
  ## Import flushes, at a whole raw hour or a whole source file, once this
  ## many files are pending: about ten days of raw hours with their rollups.

proc newBatch*(root: string): Batch = Batch(root: root)

proc batchTmp(dir, name: string): string = dir & "/.tmp-" & name

proc path*(b: Batch, dir, name: string): string =
  ## The file to read for dir/name: its pending temp file, or itself.
  if (dir, name) in b.pending: batchTmp(dir, name) else: dir & "/" & name

proc write*(b: Batch, dir, name: string, data: openArray[char]): bool =
  if (dir, name) notin b.pending: b.pending.add (dir, name)
  var fd = openWriteTrunc(batchTmp(dir, name))
  if not fileValid(fd): return false
  result = writeAllFile(fd, data)
  when isWindows:
    if result: result = fsyncFile(fd)
  closeFile(fd)

proc flush*(b: Batch): bool =
  if b.pending.len == 0: return true
  let rawDir = tierDir(b.root, "raw")
  when not isWindows:
    for (d, n) in b.pending:
      let fd = posix.open(batchTmp(d, n).cstring, O_RDONLY or O_CLOEXEC)
      if fd < 0: return false
      let ok = fsyncFull(fd) == 0
      discard posix.close(fd)
      if not ok: return false
  fsyncDir(b.root)   # tier directories this import created
  for raw in [false, true]:
    for (d, n) in b.pending:
      if (d == rawDir) != raw: continue
      if not posixRename(batchTmp(d, n), d & "/" & n): return false
    for i, (d, n) in b.pending:
      if (d == rawDir) != raw: continue
      var seen = false
      for k in 0 ..< i: seen = seen or b.pending[k][0] == d
      if not seen: fsyncDir(d)
  b.pending.setLen 0
  true

proc discardAll*(b: Batch) =
  for (d, n) in b.pending: discard posixUnlink(batchTmp(d, n))
  b.pending.setLen 0

proc writeChunk(batch: Batch, dir, name: string, data: openArray[char]): bool =
  if batch != nil: batch.write(dir, name, data) else: writeAtomic(dir, name, data)

proc readChunkIn(batch: Batch, dir: string, start: int64, outp: var string): bool =
  if batch == nil: readChunk(dir, start, outp)
  else: readFileMax(batch.path(dir, $start & ".vch"), 256 shl 20, outp)

proc preserveCorrupt*(dir: string, start: int64) =
  ## Move an unreadable chunk aside (name.bad) instead of overwriting it.
  discard posixRename(dir & "/" & $start & ".vch", dir & "/" & $start & ".vch.bad")

proc applyRetention*(root: string, tier: Tier, now: int64): int =
  ## Delete chunks whose whole span is older than now - retention.
  let dir = tierDir(root, tier.name)
  for s in listChunks(dir):
    if satAdd(s, int64(tier.chunkSecs)) <= satSub(now, tier.retention):
      discard posixUnlink(dir & "/" & $s & ".vch")
      inc result

# ---------------------------------------------------------------- rollups

type
  RawSeries* = object
    name*: string
    scale*: uint32
    vals*: ptr seq[int64]   ## slots at the raw interval (borrowed)

proc rescale*(v: int64, frm, to: uint32): int64 =
  if frm == to: return v
  f2i(float64(v) * float64(to) / float64(frm))

proc bucketize(cols: var array[4, seq[int64]], cstart: int64, interval: uint32, vals: openArray[int64],
               rawStart: int64, rawInterval: uint32, toScale, fromScale: uint32) =
  ## Overwrite the buckets covered by the raw window with n/min/avg/max.
  let slots = cols[0].len
  let iv = int64(interval)
  var i = 0
  while i < vals.len:
    let t = rawStart + int64(i) * int64(rawInterval)
    let bi = floorDiv64(t - cstart, iv)
    let bend = cstart + (bi + 1) * iv
    var n = 0'i64
    var lo = high(int64)
    var hi = low(int64)
    var sum = 0'i64
    var fsum = 0.0
    var ovf = false
    while i < vals.len and rawStart + int64(i) * int64(rawInterval) < bend:
      let v = vals[i]
      inc i
      if v == MISSING: continue
      inc n
      lo = min(lo, v)
      hi = max(hi, v)
      fsum += float64(v)
      if not ovf:
        let s2 = satAdd(sum, v)
        if s2 == high(int64) or s2 == low(int64): ovf = true
        else: sum = s2
    if bi < 0 or bi >= slots: continue
    if n == 0: continue   # keep whatever an earlier merge stored
    var avg: int64
    if not ovf and abs(sum) < (1'i64 shl 61):
      avg = floorDiv64(sum * 2 + n, 2 * n)
    else:
      # only reachable with hostile chunk data (Zig uses i128 here)
      avg = f2i(floor((2.0 * fsum + float64(n)) / (2.0 * float64(n))))
    let b = int(bi)
    cols[colN][b] = n
    cols[colMin][b] = rescale(lo, fromScale, toScale)
    cols[colAvg][b] = rescale(avg, fromScale, toScale)
    cols[colMax][b] = rescale(hi, fromScale, toScale)

proc rollupInto*(s: var Scratch, root: string, tier: Tier, rawStart: int64, rawInterval: uint32,
                 raw: openArray[RawSeries], batch: Batch = nil): bool =
  ## Merge buckets of a raw window into the rollup chunk of `tier`; rewrites
  ## the tier chunk atomically.
  let dir = tierDir(root, tier.name)
  discard mkdirp(dir)
  let cstart = tier.chunkStart(rawStart)
  let slots = tier.slots
  var oldData: string
  var old: ChunkReader
  var haveOld = false
  if readChunkIn(batch, dir, cstart, oldData):
    try:
      old = openChunk(oldData)
      if old.slots != slots or old.interval != tier.interval or old.start != cstart or old.kind != kRollup:
        preserveCorrupt(dir, cstart)
      else:
        haveOld = true
    except CorruptError:
      preserveCorrupt(dir, cstart)
  var w = initChunkWriter(kRollup, cstart, tier.interval, slots)
  var cols: array[4, seq[int64]]
  for c in cols.mitems: c = newSeq[int64](slots)
  var u: seq[uint64]
  var used = newSeq[bool](raw.len)
  var ok = true
  if haveOld:
    var e: Entry
    while old.tryNext(e):
      try: decodeEntry(e, cols, int(slots), u)
      except CorruptError: continue
      for i, rs in raw:
        if not used[i] and rs.name == e.name:
          used[i] = true
          bucketize(cols, cstart, tier.interval, rs.vals[], rawStart, rawInterval, e.scale, rs.scale)
          break
      if not w.addSeries(s, e.name, e.scale, cols): ok = false
  for i, rs in raw:
    if used[i]: continue
    var any = false
    for v in rs.vals[]:
      if v != MISSING:
        any = true
        break
    if not any: continue
    for c in cols.mitems:
      for v in c.mitems: v = MISSING
    bucketize(cols, cstart, tier.interval, rs.vals[], rawStart, rawInterval, rs.scale, rs.scale)
    if not w.addSeries(s, rs.name, rs.scale, cols): ok = false
  w.finish()
  if ok: ok = writeChunk(batch, dir, $cstart & ".vch", w.data)
  ok

type
  BucketSeries* = object
    ## Pre-aggregated buckets for one series (e.g. imported rollups): n, min,
    ## avg, max at `interval` seconds per bucket from `start`; buckets with
    ## n <= 0 are absent.
    name*: string
    scale*: uint32
    start*: int64
    interval*: uint32
    n*, min*, avg*, max*: seq[int64]

proc combine(cols: var array[4, seq[int64]], sums: var seq[float64], hit: var seq[bool], cstart: int64,
             interval: uint32, bs: BucketSeries, toScale: uint32): bool =
  ## Fold `bs` into the rollup columns of the chunk at `cstart`, replacing
  ## every bucket it has data for; whether any bucket received data.
  let slots = cols[0].len
  let cend = cstart + int64(slots) * int64(interval)
  for x in sums.mitems: x = 0
  for x in hit.mitems: x = false
  if not saneTime(bs.start): return false
  for i, n in bs.n:
    if n <= 0: continue
    let t = bs.start + int64(i) * int64(bs.interval)
    if t < cstart or t >= cend: continue
    let b = int(floorDiv64(t - cstart, int64(interval)))
    if not hit[b]:
      hit[b] = true
      cols[colN][b] = 0
      cols[colMin][b] = high(int64)
      cols[colMax][b] = low(int64)
    cols[colN][b] = satAdd(cols[colN][b], n)
    cols[colMin][b] = min(cols[colMin][b], rescale(bs.min[i], bs.scale, toScale))
    cols[colMax][b] = max(cols[colMax][b], rescale(bs.max[i], bs.scale, toScale))
    sums[b] += float64(rescale(bs.avg[i], bs.scale, toScale)) * float64(n)
    result = true
  for b in 0 ..< slots:
    if hit[b]: cols[colAvg][b] = satI64(round(sums[b] / float64(cols[colN][b])))

proc mergeBuckets*(s: var Scratch, root: string, tier: Tier, inp: openArray[BucketSeries],
                   batch: Batch = nil): bool =
  ## Merge pre-aggregated buckets into the `tier` chunk(s) they fall in:
  ## n summed, n-weighted avg, min of mins, max of maxes; tier buckets that
  ## receive input are replaced, others kept. `inp.interval` must divide
  ## `tier.interval`. False when a chunk could not be written.
  result = true
  if inp.len == 0: return
  let dir = tierDir(root, tier.name)
  discard mkdirp(dir)
  var lo = high(int64)
  var hi = low(int64)
  for bs in inp:
    if bs.n.len == 0 or not saneTime(bs.start): continue
    lo = min(lo, tier.chunkStart(bs.start))
    hi = max(hi, tier.chunkStart(satAdd(bs.start, satMul(int64(bs.n.len - 1), int64(bs.interval)))))
  if lo > hi: return
  let slots = int(tier.slots)
  var cols: array[4, seq[int64]]
  for c in cols.mitems: c = newSeq[int64](slots)
  var sums = newSeq[float64](slots)
  var hit = newSeq[bool](slots)
  var u: seq[uint64]
  var used = newSeq[bool](inp.len)
  var cstart = lo
  while cstart <= hi:
    var oldData: string
    var old: ChunkReader
    var haveOld = false
    if readChunkIn(batch, dir, cstart, oldData):
      try:
        old = openChunk(oldData)
        if old.slots != tier.slots or old.interval != tier.interval or old.start != cstart or old.kind != kRollup:
          preserveCorrupt(dir, cstart)
        else:
          haveOld = true
      except CorruptError:
        preserveCorrupt(dir, cstart)
    var w = initChunkWriter(kRollup, cstart, tier.interval, tier.slots)
    for x in used.mitems: x = false
    var any = false
    var ok = true
    if haveOld:
      var e: Entry
      while old.tryNext(e):
        try: decodeEntry(e, cols, slots, u)
        except CorruptError: continue
        for i, bs in inp:
          if not used[i] and bs.name == e.name:
            used[i] = true
            discard combine(cols, sums, hit, cstart, tier.interval, bs, e.scale)
        if not w.addSeries(s, e.name, e.scale, cols): ok = false
        any = true
    for i, bs in inp:
      if used[i]: continue
      for c in cols.mitems:
        for v in c.mitems: v = MISSING
      if not combine(cols, sums, hit, cstart, tier.interval, bs, bs.scale): continue
      if not w.addSeries(s, bs.name, bs.scale, cols): ok = false
      any = true
    if any:
      w.finish()
      if not ok or not writeChunk(batch, dir, $cstart & ".vch", w.data): result = false
    cstart += int64(tier.chunkSecs)

# ---------------------------------------------------------------- queries

type
  Agg* = object
    n*, min*, max*: int64
    sum*: float64

  SeriesResult* = object
    name*: string
    scale*: uint32
    aggs*: seq[Agg]

  QResult* = object
    start*: int64
    step*: uint32
    nb*: int
    series*: seq[SeriesResult]
    tier*: string

proc initAgg*(): Agg {.inline.} = Agg(n: 0, min: high(int64), max: low(int64), sum: 0)

proc addRaw*(a: var Agg, v: int64) {.inline.} =
  inc a.n
  a.min = min(a.min, v)
  a.max = max(a.max, v)
  a.sum += float64(v)

proc addRollup*(a: var Agg, n, lo, mean, hi: int64) {.inline.} =
  a.n = satAdd(a.n, n)   # n comes from disk
  a.min = min(a.min, lo)
  a.max = max(a.max, hi)
  a.sum += float64(mean) * float64(n)

proc avg*(a: Agg, ok: var bool): float64 =
  ok = a.n != 0
  if ok: a.sum / float64(a.n) else: 0

proc newResult*(names: openArray[string], start, stop: int64, step0: uint32, tier: string): QResult =
  ## The caller guarantees stop - start does not overflow and nb is bounded.
  let step = max(step0, 1'u32)
  let span = max(satSub(stop, start), 0)
  result.start = start
  result.step = step
  result.nb = int(span div int64(step) + (if span mod int64(step) != 0: 1 else: 0))
  result.tier = tier
  for n in names:
    result.series.add SeriesResult(name: n, scale: 0, aggs: newSeq[Agg](result.nb))
    for a in result.series[^1].aggs.mitems: a = initAgg()

proc find*(r: QResult, name: string): int =
  for i, s in r.series:
    if s.name == name: return i
  -1

proc addRawSlots*[T: int32 | int64](r: var QResult, si: int, start: int64, interval: uint32,
                                   vals: openArray[T], scale: uint32) =
  ## Add raw slots (MISSING or NONE32 = absent) into the buckets of series si.
  if r.series[si].scale == 0: r.series[si].scale = scale
  for i, v0 in vals:
    let v = int64(v0)
    if v == MISSING or v == int64(NONE32): continue
    let t = start + int64(i) * int64(interval)
    if t < r.start: continue
    let b = floorDiv64(t - r.start, int64(r.step))
    if b >= r.nb: continue
    r.series[si].aggs[b].addRaw(rescale(v, scale, r.series[si].scale))

proc pickTier*(tiers: Tiers, start: int64, step: uint32, now: int64): Tier =
  ## The coarsest tier with slot interval <= step that still retains start.
  let all = [tiers.raw, tiers.m1, tiers.m15]
  for i in countdown(2, 0):
    if all[i].interval <= step and start >= satSub(now, all[i].retention): return all[i]
  for t in all:
    if start >= satSub(now, t.retention): return t
  tiers.m15

proc queryFiles*(root: string, tier: Tier, res: var QResult) =
  ## Fill res from chunk files of `tier` under root.
  let dir = tierDir(root, tier.name)
  let stop = satAdd(res.start, satMul(int64(res.nb), int64(res.step)))
  var data: string
  var outs: array[4, seq[int64]]
  var u: seq[uint64]
  for s in listChunks(dir):
    if s >= stop or satAdd(s, int64(tier.chunkSecs)) <= res.start: continue
    if not readChunk(dir, s, data): continue
    var cr: ChunkReader
    try: cr = openChunk(data)
    except CorruptError: continue
    # a header start far from the file name would overflow slot times
    if not saneTime(cr.start): continue
    var e: Entry
    while cr.tryNext(e):
      let si = res.find(e.name)
      if si < 0: continue
      let slots = int(cr.slots)
      try: decodeEntry(e, outs, slots, u)
      except CorruptError: continue
      if res.series[si].scale == 0: res.series[si].scale = e.scale
      let sc = res.series[si].scale
      for i in 0 ..< slots:
        let t = cr.start + int64(i) * int64(cr.interval)
        if t < res.start or t >= stop: continue
        if t - res.start < 0: continue
        let b = int(floorDiv64(t - res.start, int64(res.step)))
        if b >= res.nb: continue
        if cr.kind == kRaw:
          let v = outs[0][i]
          if v == MISSING: continue
          res.series[si].aggs[b].addRaw(rescale(v, e.scale, sc))
        else:
          let n = outs[colN][i]
          if n == MISSING or n <= 0: continue
          res.series[si].aggs[b].addRollup(n, rescale(outs[colMin][i], e.scale, sc),
            rescale(outs[colAvg][i], e.scale, sc), rescale(outs[colMax][i], e.scale, sc))
