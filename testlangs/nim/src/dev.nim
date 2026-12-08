## Development commands: recode, rebuild-rollups, fuzz-chunks, fuzz-wal,
## bench-sample. Not in the usage text.

import std/[posix, os, strutils]
import sys, codec, series, store, db, collect, config

proc o(s: string) {.inline.} = outWrite(s)

proc recode*(inp, outp: string): int =
  ## Decode IN and re-encode it to OUT; report whether the bytes are identical.
  var data: string
  if not readFileMax(inp, 256 shl 20, data):
    eprint("vitals: cannot read " & inp & "\n")
    return 1
  var s: Scratch
  try:
    var cr = openChunk(data)
    var w = initChunkWriter(cr.kind, cr.start, cr.interval, cr.slots)
    var outs: array[4, seq[int64]]
    var u: seq[uint64]
    var e: Entry
    while cr.next(e):
      decodeEntry(e, outs, int(cr.slots), u)
      if not w.addSeries(s, e.name, e.scale, outs.toOpenArray(0, e.ncols - 1)): corrupt()
    w.finish()
    let slash = outp.rfind('/')
    let (dir, name) = if slash >= 0: (outp[0 ..< slash], outp[slash + 1 .. ^1]) else: (".", outp)
    discard writeAtomic(dir, name, w.data)
    let same = w.data == data
    o(inp & ": " & $data.len & " -> " & $w.data.len & " bytes, " & (if same: "identical" else: "DIFFERENT") & "\n")
    outFlush()
    if not same: return 3
  except CorruptError:
    eprint("vitals: " & inp & ": Corrupt\n")
    return 1
  0

proc rebuildRollups*(cfg: Config, src, dst: string): int =
  ## Re-derive the 1m and 15m tiers of SRC from its raw chunks into DST.
  let rdir = tierDir(src, "raw")
  var s: Scratch
  var data: string
  var done = 0
  for start in listChunks(rdir):
    if not readChunk(rdir, start, data): continue
    var cr: ChunkReader
    try: cr = openChunk(data)
    except CorruptError: continue
    if cr.kind != kRaw: continue
    var vals: seq[seq[int64]]
    var meta: seq[(string, uint32)]
    var u: seq[uint64]
    var e: Entry
    while cr.tryNext(e):
      var outs: array[1, seq[int64]]
      try: decodeEntry(e, outs, int(cr.slots), u)
      except CorruptError: continue
      vals.add move(outs[0])
      meta.add (e.name, e.scale)
    var raws: seq[RawSeries]
    for i in 0 ..< vals.len: raws.add RawSeries(name: meta[i][0], scale: meta[i][1], vals: addr vals[i])
    discard rollupInto(s, dst, cfg.tiers.m1, cr.start, cr.interval, raws)
    discard rollupInto(s, dst, cfg.tiers.m15, cr.start, cr.interval, raws)
    inc done
  o("rolled up " & $done & " raw chunks into " & dst & "\n")
  outFlush()
  0

# ---------------------------------------------------------------- fuzzing

var rngState: uint64

proc rnd(): uint64 =
  rngState = rngState + 0x9E3779B97F4A7C15'u64
  var z = rngState
  z = (z xor (z shr 30)) * 0xBF58476D1CE4E5B9'u64
  z = (z xor (z shr 27)) * 0x94D049BB133111EB'u64
  z xor (z shr 31)

proc rndBelow(n: int): int = (if n > 0: int(rnd() mod uint64(n)) else: 0)

proc mutate*(b: var string, keepPrefix: int) =
  ## 1..8 random edits: bit flips, random/boundary bytes, insertions,
  ## deletions and runs of bytes >= 0x80 (long varints, huge counts).
  let edits = 1 + rndBelow(8)
  for k in 0 ..< edits:
    if b.len <= keepPrefix + 1: break
    let pos = keepPrefix + rndBelow(b.len - keepPrefix)
    case rndBelow(6)
    of 0: b[pos] = char(ord(b[pos]) xor (1 shl rndBelow(8)))
    of 1: b[pos] = char(rnd() and 0xff)
    of 2:
      const edge = [0, 1, 0x7f, 0x80, 0xff, 0xfe]
      b[pos] = char(edge[rndBelow(edge.len)])
    of 3:
      let n = 1 + rndBelow(8)
      var ins = newString(n)
      for c in ins.mitems: c = char(rnd() and 0xff)
      b.insert(ins, pos)
    of 4:
      let n = min(1 + rndBelow(8), b.len - pos)
      b.delete(pos .. pos + n - 1)
    else:
      let n = 1 + rndBelow(10)
      var i = 0
      while i < n and pos + i < b.len:
        b[pos + i] = char(0x80 or (rnd() and 0x7f))
        inc i

proc fuzzChunks*(frm, outDir: string, iters, seed: uint64): int =
  if frm.len == 0:
    eprint("usage: vitals fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]\n")
    return 2
  rngState = seed
  var seeds: seq[(string, string)]   # data, tier
  for t in ["raw", "1m", "15m"]:
    let dir = tierDir(frm, t)
    let starts = listChunks(dir)
    for i in max(starts.len - 4, 0) ..< starts.len:
      var d: string
      if readChunk(dir, starts[i], d): seeds.add (d, t)
  if seeds.len == 0:
    eprint("vitals: no chunks under " & frm & "\n")
    return 1
  if outDir.len > 0:
    for t in ["raw", "1m", "15m"]: discard mkdirp(tierDir(outDir, t))
  var decoded, rejected = 0
  var outs: array[4, seq[int64]]
  var u: seq[uint64]
  for it in 0'u64 ..< iters:
    let sd = seeds[rndBelow(seeds.len)]
    var b = sd[0]
    if b.len < 8: continue
    b.setLen(b.len - 4)
    mutate(b, if rndBelow(4) == 0: 0 else: 4)
    b.addU32(crc32(b))
    var ok = false
    try:
      var cr = openChunk(b)
      var e: Entry
      while cr.next(e): decodeEntry(e, outs, int(cr.slots), u)
      ok = true
    except CorruptError:
      ok = false
    if ok: inc decoded else: inc rejected
    if outDir.len > 0:
      # unique names near the seed data's time, so range queries that filter
      # by file name still reach the (header-timed) slots
      discard writeAtomic(tierDir(outDir, sd[1]), $(1796000000'u64 + it * 60) & ".vch", b)
  o($iters & " mutations: " & $decoded & " decoded, " & $rejected & " rejected, 0 crashes\n")
  if outDir.len > 0:
    let tt = defaultTiers()
    for t in [tt.raw, tt.m1, tt.m15]:
      var res = newResult(["cpu", "mem.used", "load1"], 1796000000,
                          1796000000 + int64(min(iters, 1_000_000'u64)) * 60 + 30 * 86400, 600, t.name)
      queryFiles(outDir, t, res)
    o("queried the corpus: ok\n")
  outFlush()
  0

proc walRec(w: var string, p: string) =
  w.addU32(uint32(p.len))
  w.addU32(crc32(p))
  w.add p

proc fuzzWal*(iters, seed: uint64): int =
  ## WAL replay with CRC-valid mutated records (wild deltas, bad ids, huge counts).
  rngState = seed
  let root = getenvOr("TMPDIR", "/tmp").strip(leading = false, chars = {'/'}) & "/vitals-nim-fuzzwal-" & $getpid()
  var recovered = 0
  for it in 0'u64 ..< iters:
    discard mkdirp(root)
    var w, p: string
    let hour = 1796594400'i64
    p = "H"
    p.addI64(hour)
    p.addU32(1)
    w.walRec(p)
    let nser = 1 + rndBelow(6)
    for i in 0 ..< nser:
      p = "D"
      p.addVarint(uint64(i))
      p.addVarint(uint64(1 + rndBelow(100)))
      p.addStrV("s" & $i)
      w.walRec(p)
    let nsamp = 1 + rndBelow(20)
    for k in 0 ..< nsamp:
      p = "S"
      p.addVarint(uint64(rndBelow(4000)))
      p.addVarint(uint64(nser))
      for i in 0 ..< nser:
        case rndBelow(4)
        of 0: p.addVarint(0)
        of 1: p.addVarint(uint64(1 + rndBelow(100)))
        else: p.addVarint(rnd())   # wild deltas
      if rndBelow(3) == 0: mutate(p, 1)
      w.walRec(p)
    if rndBelow(4) == 0:
      w.addU32(50)
      w.add '\x01'
    discard writeAtomic(root, "wal", w)
    let d = newDb(root, defaultTiers(), newRegistry())
    d.quiet = true
    try:
      d.recover(hour + 4 * 3600)
      inc recovered
    except CatchableError: discard
    d.close()
    rmTree(root)
  o($iters & " WAL replays: " & $recovered & " recovered, 0 crashes\n")
  outFlush()
  0

proc benchSample*(n: int, pauseMs: int): int =
  let reg = newRegistry()
  let col = newCollector(reg)
  var s: Sample
  s.reset(reg.count, nowS())
  col.sample(s)
  profileEnabled = true
  let t0 = monoNs()
  var r0, r1: RUsage
  discard getrusage(RUSAGE_SELF, addr r0)
  for i in 0 ..< n:
    sleepMs(uint64(pauseMs))
    s.reset(reg.count, nowS())
    col.sample(s)
  let el = monoNs() - t0 - uint64(n) * uint64(pauseMs) * 1_000_000'u64
  discard getrusage(RUSAGE_SELF, addr r1)
  let cpuUs = (int64(r1.ru_utime.tv_sec) - int64(r0.ru_utime.tv_sec) + int64(r1.ru_stime.tv_sec) -
               int64(r0.ru_stime.tv_sec)) * 1_000_000 + (int64(r1.ru_utime.tv_usec) - int64(r0.ru_utime.tv_usec)) +
               (int64(r1.ru_stime.tv_usec) - int64(r0.ru_stime.tv_usec))
  o($reg.count & " series, " & $n & " samples, avg " & $(if n > 0: el div uint64(n) div 1000 else: 0) &
    " us/sample wall, " & $(if n > 0: floorDiv64(cpuUs, int64(n)) else: 0) & " us/sample CPU\n")
  o(col.profileReport(n))
  for i in 0 ..< reg.count:
    let v = s.get(i)
    if v == MISSING: o(reg.list[i].name & "=-  ")
    else: o(reg.list[i].name & "=" & $v & "/" & $reg.list[i].scale & "  ")
  o("\n")
  outFlush()
  col.close()
  0
