## Unit tests: codec, chunk store, rollups, queries, float formatting.

import std/[random, unittest, os]
import ../src/[sys, codec, store]

proc roundTrip(slots: seq[int64]): int =
  var s: Scratch
  var outp: string
  check encodeColumn(s, outp, slots)
  var back = newSeq[int64](slots.len)
  var u: seq[uint64]
  var r = initReader(outp)
  decodeColumn(r, back, u)
  check r.pos == outp.len
  check back == slots
  outp.len

suite "codec":
  test "zigzag":
    for c in [0'i64, 1, -1, 2, -2, high(int64), low(int64) + 1, low(int64)]:
      check unzigzag(zigzag(c)) == c
    check zigzag(-1) == 1
    check zigzag(1) == 2

  test "varint":
    var b: string
    let cases = [0'u64, 1, 127, 128, 300, 1'u64 shl 35, high(uint64)]
    for c in cases: b.addVarint(c)
    var r = initReader(b)
    for c in cases: check r.varint() == c
    expect CorruptError: discard r.varint()

  test "simple8b round trip":
    var rng = initRand(1)
    var vals = newSeq[uint64](1000)
    for i in 0 ..< 1000:
      vals[i] = if i mod 97 < 50: 0'u64 else: rng.next() shr (4 + rng.rand(59))
    var b: string
    let n = simple8bEncode(b, vals)
    var outp = newSeq[uint64](1000)
    var r = initReader(b)
    simple8bDecode(r, n, outp)
    check outp == vals

  test "column modes":
    var c = newSeq[int64](3600)
    for v in c.mitems: v = 42
    check roundTrip(c) < 10
    for v in c.mitems: v = MISSING
    check roundTrip(c) < 6
    for i in 0 ..< 3600: c[i] = int64(i) * 7 + 1000
    check roundTrip(c) < 150
    for i in 0 ..< 3600: c[i] = (if i mod 600 < 30: MISSING else: int64(i mod 17))
    discard roundTrip(c)
    discard roundTrip(@[5'i64])
    discard roundTrip(@[5'i64, -9])
    discard roundTrip(@[MISSING, 3])
    discard roundTrip(@[int64(high(int32)), int64(low(int32)), 0, int64(high(int32))])

  test "column fuzz":
    var rng = initRand(0xC0FFEE)
    for iter in 0 ..< 400:
      let n = 1 + rng.rand(3999)
      var slots = newSeq[int64](n)
      let style = rng.rand(4)
      let amp = 1'i64 shl rng.rand(39)
      var x = rng.rand(-amp .. amp)
      for v in slots.mitems:
        case style
        of 0: x = rng.rand(-amp .. amp)
        of 1: x = wrapAdd(x, rng.rand(-3'i64 .. 3'i64))
        of 2: x = wrapAdd(x, 5)
        of 3: x = (if rng.rand(1) == 0: 0'i64 else: amp)
        else: x = rng.rand(int64(low(int32)) .. int64(high(int32)))
        v = if rng.rand(99) < 3: MISSING else: x
      discard roundTrip(slots)

  test "decode garbage never crashes":
    var rng = initRand(7)
    var outp = newSeq[int64](500)
    var u: seq[uint64]
    for iter in 0 ..< 5000:
      var bytes = newString(rng.rand(255))
      for c in bytes.mitems: c = char(rng.rand(255))
      let m = 1 + rng.rand(499)
      var r = initReader(bytes)
      try: decodeColumn(r, outp.toOpenArray(0, m - 1), u)
      except CorruptError: discard

suite "store":
  test "chunk round trip and crc":
    var s: Scratch
    var w = initChunkWriter(kRaw, 3600, 1, 3600)
    var a = newSeq[int64](3600)
    for i in 0 ..< 3600: a[i] = int64(i mod 100)
    var b = newSeq[int64](3600)
    for v in b.mitems: v = MISSING
    b[5] = -7
    check w.addSeries(s, "cpu", 10, [a])
    check w.addSeries(s, "n.eth0.rx", 1, [b])
    w.finish()
    var cr = openChunk(w.data)
    check cr.nseries == 2
    var e: Entry
    var outs: array[1, seq[int64]]
    var u: seq[uint64]
    check cr.next(e)
    check e.name == "cpu"
    check e.scale == 10
    decodeEntry(e, outs, 3600, u)
    check outs[0] == a
    check cr.next(e)
    decodeEntry(e, outs, 3600, u)
    check outs[0] == b
    check not cr.next(e)
    var copy = w.data
    copy[40] = char(ord(copy[40]) xor 0x10)
    expect CorruptError: discard openChunk(copy)

  test "a batch changes nothing until flush, then renames everything":
    let root = getTempDir() & "vitals-nim-batch-" & $getCurrentProcessId()
    let refd = getTempDir() & "vitals-nim-batchref-" & $getCurrentProcessId()
    discard mkdirp(root)
    discard mkdirp(refd)
    defer: rmTree(root)
    defer: rmTree(refd)
    var s: Scratch
    let tiers = defaultTiers()
    let day = 1_796_515_200'i64
    var vals = newSeq[int64](3600)
    for i in 0 ..< 3600: vals[i] = int64(i)
    let raw = [RawSeries(name: "x", scale: 1, vals: addr vals)]
    for k in 0'i64 .. 1:
      check rollupInto(s, refd, tiers.m1, day + k * 3600, 1, raw)
      check rollupInto(s, refd, tiers.m15, day + k * 3600, 1, raw)
    let final = root & "/1m/" & $day & ".vch"
    let tmp = root & "/1m/.tmp-" & $day & ".vch"
    # dropped without a flush: no chunk, no temp file left
    var b = newBatch(root)
    check rollupInto(s, root, tiers.m1, day, 1, raw, b)
    check not pathExists(final)
    check pathExists(tmp)
    b.discardAll()
    check not pathExists(tmp)
    b = newBatch(root)
    for k in 0'i64 .. 1:
      check rollupInto(s, root, tiers.m1, day + k * 3600, 1, raw, b)
      check rollupInto(s, root, tiers.m15, day + k * 3600, 1, raw, b)
    check b.pending.len == 2   # one file per tier, rewritten
    check not pathExists(final)
    check b.flush()
    check b.pending.len == 0
    for tier in [tiers.m1, tiers.m15]:
      var got, want: string
      check readChunk(tierDir(root, tier.name), tier.chunkStart(day), got)
      check readChunk(tierDir(refd, tier.name), tier.chunkStart(day), want)
      check got == want

  test "rollups merge hours and queries read them":
    let root = getTempDir() & "vitals-nim-test-" & $getCurrentProcessId()
    discard mkdirp(root)
    defer: rmTree(root)
    var s: Scratch
    let tiers = defaultTiers()
    let day = 1_796_515_200'i64
    var vals = newSeq[int64](3600)
    for i in 0 ..< 3600: vals[i] = int64(i)
    check rollupInto(s, root, tiers.m1, day, 1, [RawSeries(name: "x", scale: 1, vals: addr vals)])
    check rollupInto(s, root, tiers.m15, day, 1, [RawSeries(name: "x", scale: 1, vals: addr vals)])
    for i in 0 ..< 3600: vals[i] = (if i < 600: MISSING else: 50)
    check rollupInto(s, root, tiers.m1, day + 3600, 1, [RawSeries(name: "x", scale: 1, vals: addr vals),
                                                         RawSeries(name: "y", scale: 10, vals: addr vals)])
    var res = newResult(["x", "y", "z"], day, day + 7200, 60, "1m")
    queryFiles(root, tiers.m1, res)
    let x = res.series[res.find("x")]
    check x.aggs[0].n == 60
    check x.aggs[0].min == 0
    check x.aggs[0].max == 59
    var ok: bool
    check abs(x.aggs[0].avg(ok) - 29.5) < 0.51
    check x.aggs[60].n == 0
    check x.aggs[70].min == 50
    let y = res.series[res.find("y")]
    check y.scale == 10
    check y.aggs[0].n == 0
    check y.aggs[100].n == 60
    check res.series[res.find("z")].aggs[0].n == 0
    var r2 = newResult(["x"], day, day + 3600, 3600, "15m")
    queryFiles(root, tiers.m15, r2)
    check r2.series[0].aggs[0].n == 3600
    check r2.series[0].aggs[0].max == 3599
    var t2 = tiers.m1
    t2.retention = 86400
    check applyRetention(root, t2, day + 86400 + 100) == 0
    check applyRetention(root, t2, day + 2 * 86400 + 100) == 1

  test "pickTier":
    let t = defaultTiers()
    let now = 1_800_000_000'i64
    check pickTier(t, now - 3600, 1, now).name == "raw"
    check pickTier(t, now - 86400, 120, now).name == "1m"
    check pickTier(t, now - 40 * 86400, 1, now).name == "1m"
    check pickTier(t, now - 30 * 86400, 3600, now).name == "15m"

suite "sys":
  test "zfmt":
    check zfmt(0.1) == "0.1"
    check zfmt(12.0) == "12"
    check zfmt(1e22) == "10000000000000000000000"
    check zfmt(1.25, 1) == "1.3"
    check zfmt(0.95, 1) == "1.0"
    check zfmt(2.0, 2) == "2.00"
    check zfmt(-0.5, 0) == "-1"
    check zfmt(123.456, 0) == "123"
    check zfmt(0.004, 1) == "0.0"
    check humanBytes(1536) == "1.5 KiB"
  test "parseDuration":
    check parseDuration("7d") == 7 * 86400
    check parseDuration("90") == 90
    check parseDuration("30m") == 1800
    check parseDuration("x") == -1
    check parseDuration("999999999999999999y") == -1   # overflowed

  test "utf8Prefix":
    check utf8Prefix("ab", 5) == "ab"
    check utf8Prefix("aé", 2) == "a"
    check utf8Prefix("aéb", 3) == "aé"
    check utf8Prefix("€", 2) == ""
    check utf8Prefix("abc", 0) == ""

  test "localTm stays within printable years":
    for t in [low(int64), -1_000_000_000_000_000'i64, 0, high(int64)]:
      let tm = localTm(t)
      check tm.tm_year + 1900 >= 0 and tm.tm_year + 1900 <= 9999
    discard fmtLocal(low(int64))

suite "store hardening (Zig main 8b786d5)":
  test "rescale saturates":
    check rescale(5, 0, 10) == high(int64)
    check rescale(-5, 0, 10) == low(int64)
    check rescale(0, 0, 10) == 0
    check rescale(high(int64), 1, 1000) == high(int64)

  test "newResult saturates extreme ranges":
    check newResult(["x"], high(int64) - 10, low(int64), 1, "raw").nb == 0
    check newResult(["x"], high(int64) - 10, high(int64), high(uint32), "raw").nb == 1
