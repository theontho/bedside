## `vitals status`, `vitals fsck` and `chunk-stats`.

import std/strutils
import sys, codec, store, proto, config

proc o(s: string) {.inline.} = outWrite(s)

type TierUse = object
  files: int
  bytes: uint64
  oldest, newest: int64
  fullBytes: uint64
  fullFiles: int

proc tierUse(root: string, tier: Tier, now: int64): TierUse =
  let dir = tierDir(root, tier.name)
  let starts = listChunks(dir)
  result.files = starts.len
  for i, s in starts:
    let size = max(fileSize(dir & "/" & $s & ".vch"), 0)
    result.bytes += uint64(size)
    if i == 0: result.oldest = s
    result.newest = s
    # only complete, fully covered chunks count toward the per-day rate
    if satAdd(s, int64(tier.chunkSecs)) <= now and i > 0:
      result.fullBytes += uint64(size)
      inc result.fullFiles

proc status*(cfg: Config) =
  let now = nowS()
  let fd = protoConnect(cfg.socket)
  if fd >= 0:
    var cn = initConn(fd)
    var b: string
    let at = frameBegin(b, reqInfo)
    frameEnd(b, at)
    var info = ""
    if cn.send(b):
      try: info = cn.await(respInfo, 3000)
      except CatchableError: info = ""
    cn.close()
    o("daemon     running (" & cfg.socket & ")\n")
    for line in info.split('\n'):
      if line.len > 0: o("  " & line & "\n")
  else:
    o("daemon     not running (no answer on " & cfg.socket & ")\n")
  o("data       " & cfg.dataDir & "\n")
  let w = fileSize(cfg.dataDir & "/wal")
  if w >= 0: o("wal        " & humanBytes(float64(w)) & "\n")
  var projected = 0.0
  o(padL("tier", 6) & " " & padR("files", 6) & " " & padR("size", 11) & " " & padR("per day", 12) & " " &
    padR("oldest", 17) & "  retention\n")
  for t in [cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15]:
    let u = tierUse(cfg.dataDir, t, now)
    let perDay = if u.fullFiles > 0: float64(u.fullBytes) / float64(u.fullFiles) * 86400.0 / float64(t.chunkSecs) else: 0.0
    let days = floorDiv64(t.retention, 86400)
    projected += perDay * float64(days)
    o(padL(t.name, 6) & " " & padR($u.files, 6) & " " & padR(humanBytes(float64(u.bytes)), 11) & " " &
      padR((if u.fullFiles > 0: humanBytes(perDay) else: "-"), 12) & " " &
      padR((if u.files > 0: fmtLocal(u.oldest) else: "-"), 17) & "  " & $days & "d\n")
  o("full-retention projection: " & humanBytes(projected) & " (from complete chunks so far)\n")
  let jdir = cfg.dataDir & "/jobs"
  var jbytes = 0'u64
  var jfiles = 0
  for name in listDir(jdir):
    jbytes += uint64(max(fileSize(jdir & "/" & name), 0))
    inc jfiles
  if jfiles > 0: o("jobs       " & $jfiles & " files, " & humanBytes(float64(jbytes)) & "\n")
  outFlush()

proc fsck*(cfg: Config): int =
  ## Verify every chunk file: CRC, header and every column decodes. Returns bad count.
  var bad = 0
  var total = 0
  var u: seq[uint64]
  var outs: array[4, seq[int64]]
  var data: string
  for t in [cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15]:
    let dir = tierDir(cfg.dataDir, t.name)
    let starts = listChunks(dir)
    var nseries = 0
    for s in starts:
      inc total
      if not readChunk(dir, s, data):
        o(dir & "/" & $s & ".vch: unreadable\n")
        inc bad
        continue
      var ok = true
      try:
        var cr = openChunk(data)
        if cr.start != s or cr.interval != t.interval or cr.slots != t.slots:
          o(dir & "/" & $s & ".vch: header does not match tier (interval " & $cr.interval & ", slots " & $cr.slots & ")\n")
        var e: Entry
        var seen = 0'u32
        while cr.next(e):
          inc seen
          decodeEntry(e, outs, int(cr.slots), u)
          inc nseries
        ok = seen == cr.nseries
      except CorruptError:
        ok = false
      if not ok:
        o(dir & "/" & $s & ".vch: CORRUPT\n")
        inc bad
    o(padL(t.name, 4) & " " & $starts.len & " chunks, " & $nseries & " series columns checked\n")
  o($(total - bad) & " of " & $total & " chunk files OK\n")
  outFlush()
  bad

proc chunkStats*(path: string): bool =
  ## Development: per-series encoded size of one chunk file.
  var data: string
  if not readFileMax(path, 256 shl 20, data):
    eprint("vitals: " & errnoStr() & "\n")
    return false
  try:
    var cr = openChunk(data)
    var u: seq[uint64]
    var outs: array[4, seq[int64]]
    var total = 0
    var e: Entry
    while cr.next(e):
      decodeEntry(e, outs, int(cr.slots), u)
      var present = 0
      var runs = 0
      var prev = MISSING
      for v in outs[0]:
        if v != MISSING: inc present
        if v != prev: inc runs
        prev = v
      let blen = e.body.len
      let mode = if blen > 0: int(e.body.p[0]) else: 0
      o(padL(e.name, 20) & " " & padR($blen, 6) & " B  " & padR($present, 5) & " present  " & padR($runs, 5) &
        " changes  " & zfmt(float64(blen * 8) / float64(max(present, 1)), 2) & " bits/value  mode " & $mode & "\n")
      total += blen
    o("total " & $total & " B of " & $data.len & " (header+names " & $(data.len - total) & ")\n")
  except CorruptError:
    outFlush()
    eprint("vitals: Corrupt\n")
    return false
  outFlush()
  true
