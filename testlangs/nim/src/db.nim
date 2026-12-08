## Live time-series database: the open raw chunk in memory, an append-only
## WAL for crash safety, hourly sealing into chunk files, rollups, retention.

import std/posix
import sys, codec, series, store

type
  Db* = ref object
    root*: string
    tiers*: Tiers
    reg*: Registry
    interval*, slots*: uint32
    openStart*: int64
    cols*: seq[seq[int32]]   ## per registry id: open-chunk column (empty = none)
    scratch: Scratch
    walFd: cint
    walBuf: string
    walDefined: int
    walPrev: seq[int64]
    lastSyncNs: uint64
    syncEveryNs*: uint64
    walBytes*: uint64
    lastT*: int64            ## unix time of the last sample appended
    sealed*: uint64          ## stats for status
    quiet*: bool

proc log(db: Db, msg: string) =
  if not db.quiet: eprint("vitals: " & msg & "\n")

proc newDb*(root: string, tiers: Tiers, reg: Registry): Db =
  discard mkdirp(root)
  discard mkdirp(tierDir(root, "raw"))
  Db(root: root, tiers: tiers, reg: reg, interval: tiers.raw.interval, slots: tiers.raw.slots,
     walFd: -1, syncEveryNs: 5_000_000_000'u64)

proc walPath(db: Db): string = db.root & "/wal"

# ---------------------------------------------------------------- open chunk

proc hasCol(db: Db, id: int): bool {.inline.} = id < db.cols.len and db.cols[id].len > 0

proc put(db: Db, id: int, slot: int, v: int64) =
  while db.cols.len <= id: db.cols.add newSeq[int32]()
  if db.cols[id].len == 0:
    db.cols[id] = newSeq[int32](db.slots)
    for x in db.cols[id].mitems: x = NONE32
  db.cols[id][slot] = clamp32(v)

proc clearOpen(db: Db) =
  for c in db.cols.mitems: c = @[]

proc valueAt*(db: Db, id: int, t: int64): int64 =
  ## Value of series id at the slot for time t, or MISSING.
  if not db.hasCol(id) or t < db.openStart: return MISSING
  let slot = floorDiv64(satSub(t, db.openStart), int64(db.interval))
  if slot >= int64(db.slots): return MISSING
  let v = db.cols[id][slot]
  if v == NONE32: MISSING else: int64(v)

# ---------------------------------------------------------------- WAL

proc walRecord(db: Db, payload: string) =
  db.walBuf.addU32(uint32(payload.len))
  db.walBuf.addU32(crc32(payload))
  db.walBuf.add payload

proc walHeader(db: Db) =
  var p = "H"
  p.addI64(db.openStart)
  p.addU32(db.interval)
  db.walRecord(p)
  db.walDefined = 0
  db.walPrev.setLen(0)

proc walSample(db: Db, slot: int, vals: openArray[int64]) =
  var p: string
  # definitions for new series first
  while db.walDefined < vals.len:
    let id = db.walDefined
    let s = db.reg.get(id)
    p.setLen(0)
    p.add 'D'
    p.addVarint(uint64(id))
    p.addVarint(uint64(s.scale))
    p.addStrV(s.name)
    db.walRecord(p)
    inc db.walDefined
    db.walPrev.add 0
  p.setLen(0)
  p.add 'S'
  p.addVarint(uint64(slot))
  p.addVarint(uint64(vals.len))
  for i, v in vals:
    if v == MISSING:
      p.addVarint(0)
    else:
      let cv = int64(clamp32(v))
      p.addVarint(zigzag(cv - db.walPrev[i]) + 1)
      db.walPrev[i] = cv
  db.walRecord(p)

proc sync*(db: Db) =
  ## Write buffered WAL records and fsync.
  if db.walBuf.len == 0 or db.walFd < 0: return
  if not writeAllFd(db.walFd, db.walBuf):
    eprint("vitals: WAL write failed: " & errnoStr() & "\n")
    return
  db.walBytes += uint64(db.walBuf.len)
  discard fsyncFull(db.walFd)
  db.walBuf.setLen(0)

proc walReset(db: Db) =
  if db.walFd >= 0: discard close(db.walFd)
  db.walFd = posix.open(db.walPath.cstring, O_WRONLY or O_CREAT or O_TRUNC or O_APPEND or O_CLOEXEC, 0o600)
  if db.walFd < 0: raise newException(SysError, "WAL: " & errnoStr())
  db.walBuf.setLen(0)
  db.walBytes = 0
  db.walHeader()

type ReplayResult = object
  ok, torn: bool
  samples: int

proc replay(db: Db, data: string): ReplayResult =
  var r = initReader(data)
  var map: seq[int]      # wal id -> registry id
  var prev: seq[int64]
  var haveHeader = false
  var samples = 0
  while r.rest > 0:
    if r.rest < 8: return ReplayResult(ok: haveHeader, torn: true, samples: samples)
    let len = r.u32()
    let crc = r.u32()
    if uint64(len) > uint64(r.rest): return ReplayResult(ok: haveHeader, torn: true, samples: samples)
    let pstart = r.pos
    r.skip(int(len))
    if len == 0 or crc32(data.toOpenArray(pstart, pstart + int(len) - 1)) != crc:
      return ReplayResult(ok: haveHeader, torn: true, samples: samples)
    var pr = initReader(data.toOpenArray(pstart, pstart + int(len) - 1))
    let ty = char(pr.readByte())
    try:
      case ty
      of 'H':
        var start, iv: int64
        try:
          start = pr.i64()
          iv = int64(pr.u32())
        except CorruptError:
          return ReplayResult(ok: false, torn: true, samples: 0)
        # an absurd start would overflow slot times later (Zig panics there)
        if iv != int64(db.interval) or not saneTime(start):
          return ReplayResult(ok: false, torn: false, samples: 0)
        db.openStart = start
        haveHeader = true
      of 'D':
        let id = pr.varint()
        let scale = pr.varint()
        let name = pr.strV()
        if id != uint64(map.len): break
        map.add db.reg.add(name, uint32(clamp(scale, 1'u64, 1'u64 shl 30)))
        prev.add 0
      of 'S':
        if not haveHeader: break
        let slot = pr.varint()
        let n = pr.varint()
        if slot >= uint64(db.slots) or n > uint64(map.len): break
        for i in 0 ..< int(n):
          let x = pr.varint()
          if x == 0: continue
          # wrapping: a CRC-valid record with wild deltas must not stop the
          # daemon from starting (the WAL is input)
          prev[i] = wrapAdd(prev[i], unzigzag(x - 1))
          db.put(map[i], int(slot), prev[i])
        inc samples
        db.lastT = db.openStart + int64(slot) * int64(db.interval)
      else: break
    except CorruptError:
      break   # Zig: `catch break` on a malformed record body
  ReplayResult(ok: haveHeader, torn: false, samples: samples)

proc rewriteWal(db: Db) =
  let nreg = db.reg.count
  var vals = newSeq[int64](nreg)
  for slot in 0 ..< int(db.slots):
    var any = false
    for id in 0 ..< nreg:
      vals[id] = MISSING
      if db.hasCol(id) and db.cols[id][slot] != NONE32:
        vals[id] = int64(db.cols[id][slot])
        any = true
    if any: db.walSample(slot, vals)

proc sealOpen*(db: Db)

proc recover*(db: Db, now: int64) =
  ## Recover the open chunk from the WAL (tolerating a torn tail), then start
  ## a fresh WAL. A stale chunk (not the current hour) is sealed right away.
  var data: string
  if not readFileMax(db.walPath, 1 shl 30, data):
    if errno != ENOENT: raise newException(SysError, "WAL: " & errnoStr())
    db.openStart = db.tiers.raw.chunkStart(now)
    db.walReset()
    return
  let res = db.replay(data)
  if res.ok:
    let already = pathExists(tierDir(db.root, "raw") & "/" & $db.openStart & ".vch")
    if already:
      # sealed but not truncated before a crash: the chunk file is complete
      db.clearOpen()
      db.openStart = db.tiers.raw.chunkStart(now)
    elif db.openStart + int64(db.tiers.raw.chunkSecs) <= now:
      db.sealOpen()
      db.openStart = db.tiers.raw.chunkStart(now)
    if res.torn:
      db.log("WAL: dropped torn tail after " & $res.samples & " samples")
  else:
    db.clearOpen()
    db.openStart = db.tiers.raw.chunkStart(now)
  # rewrite the WAL with the recovered open chunk under current ids
  db.walReset()
  db.rewriteWal()
  db.sync()

# ---------------------------------------------------------------- append / seal

proc retention*(db: Db, now: int64) =
  for t in [db.tiers.raw, db.tiers.m1, db.tiers.m15]:
    discard applyRetention(db.root, t, now)

proc sealOpen*(db: Db) =
  ## Encode the open chunk to raw/<start>.vch, update rollups, apply retention.
  var any = false
  for c in db.cols:
    if c.len > 0:
      any = true
      break
  if not any: return
  var w = initChunkWriter(kRaw, db.openStart, db.interval, db.slots)
  var v64s: seq[seq[int64]]
  var names: seq[(string, uint32)]
  for id, c in db.cols:
    if c.len == 0: continue
    var v = newSeq[int64](db.slots)
    for i, x in c: v[i] = if x == NONE32: MISSING else: int64(x)
    let s = db.reg.get(id)
    discard w.addSeries(db.scratch, s.name, s.scale, [v])
    v64s.add move(v)
    names.add (s.name, s.scale)
  w.finish()
  if not writeAtomic(tierDir(db.root, "raw"), $db.openStart & ".vch", w.data):
    raise newException(SysError, "seal: " & errnoStr())
  var raws: seq[RawSeries]
  for i in 0 ..< v64s.len:
    raws.add RawSeries(name: names[i][0], scale: names[i][1], vals: addr v64s[i])
  for tier in [db.tiers.m1, db.tiers.m15]:
    if not rollupInto(db.scratch, db.root, tier, db.openStart, db.interval, raws):
      eprint("vitals: rollup " & tier.name & " failed\n")
  db.clearOpen()
  inc db.sealed
  db.retention(nowS())

proc append*(db: Db, t: int64, vals: openArray[int64]) =
  ## Append a sample (values indexed by registry id) at unix time t.
  if db.walFd < 0: db.recover(t)
  if t < db.openStart: return   # clock went backwards; drop
  if t >= db.openStart + int64(db.tiers.raw.chunkSecs):
    db.sealOpen()
    db.openStart = db.tiers.raw.chunkStart(t)
    db.walReset()
  let slot = int(floorDiv64(t - db.openStart, int64(db.interval)))
  for id, v in vals:
    if v != MISSING: db.put(id, slot, v)
  db.walSample(slot, vals)
  db.lastT = t
  let mono = monoNs()
  if mono - db.lastSyncNs >= db.syncEveryNs:
    db.sync()
    db.lastSyncNs = mono

proc close*(db: Db) =
  ## Flush and close (the open chunk stays in the WAL for the next start).
  db.sync()
  if db.walFd >= 0:
    discard posix.close(db.walFd)
    db.walFd = -1

proc query*(db: Db, names: openArray[string], start, stop: int64, step: uint32): QResult =
  ## Range query across files of the chosen tier plus the open chunk.
  let tier = pickTier(db.tiers, start, step, nowS())
  result = newResult(names, start, stop, step, tier.name)
  queryFiles(db.root, tier, result)
  # rollup tiers lack the open hour; raw tier files lack it too
  for si in 0 ..< result.series.len:
    let id = db.reg.find(result.series[si].name)
    if id < 0 or not db.hasCol(id): continue
    result.addRawSlots(si, db.openStart, db.interval, db.cols[id], db.reg.get(id).scale)
