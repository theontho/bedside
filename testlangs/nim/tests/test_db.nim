## Database tests: append, crash recovery with a torn tail, sealing, WAL fuzz.

import std/[unittest, os, random, posix]
import ../src/[sys, series, store, db]

proc tmpRoot(tag: string): string =
  result = getTempDir() & "vitals-nim-" & tag & "-" & $getCurrentProcessId() & "-" & $monoNs()
  discard mkdirp(result)

suite "db":
  test "append, recover after crash with torn tail, seal":
    let root = tmpRoot("db")
    defer: rmTree(root)
    let hour = 1_796_594_400'i64
    block:
      let reg = newRegistry()
      let d = newDb(root, defaultTiers(), reg)
      d.recover(hour + 10)
      discard reg.add("cpu", 10)
      discard reg.add("mem.used", 1)
      var t = hour + 10
      while t < hour + 110:
        d.append(t, [(t mod 7) * 10, 1000 + t mod 3])
        inc t
      d.sync()
      let fd = posix.open(cstring(root & "/wal"), O_WRONLY or O_APPEND)
      discard writeAllFd(fd, "\x32\x00\x00\x00\x01\x02")
      discard posix.close(fd)
    block:
      let reg = newRegistry()
      discard reg.add("mem.used", 1)
      let d = newDb(root, defaultTiers(), reg)
      d.quiet = true
      d.recover(hour + 200)
      let cpu = reg.find("cpu")
      let mem = reg.find("mem.used")
      check d.valueAt(cpu, hour + 50) == ((hour + 50) mod 7) * 10
      check d.valueAt(mem, hour + 109) == 1000 + (hour + 109) mod 3
      check d.valueAt(mem, hour + 110) == MISSING
      var vals = [5'i64, MISSING]
      vals[mem] = 7
      vals[cpu] = 3
      d.append(hour + 200, vals)
      d.append(hour + 3600 + 5, vals)
      let q = d.query(["cpu", "mem.used"], hour, hour + 7200, 60)
      check q.tier == "1m"
      check q.series[q.find("cpu")].aggs[1].n == 50
      check q.series[q.find("cpu")].aggs[60].n == 1
      let r = d.query(["cpu"], hour, hour + 7200, 1)
      check r.tier == "raw"
      check r.series[0].aggs[200].min == 3
      d.close()
    block:
      let reg = newRegistry()
      let d = newDb(root, defaultTiers(), reg)
      d.recover(hour + 3700)
      check d.valueAt(reg.find("cpu"), hour + 3605) == 3
      d.sync()
    block:
      let reg = newRegistry()
      let d = newDb(root, defaultTiers(), reg)
      d.recover(hour + 4 * 3600)
      check listChunks(tierDir(root, "raw")) == @[hour, hour + 3600]

  test "WAL garbage is tolerated":
    let root = tmpRoot("walfuzz")
    defer: rmTree(root)
    var rng = initRand(99)
    for iter in 0 ..< 50:
      let reg = newRegistry()
      let d = newDb(root, defaultTiers(), reg)
      d.quiet = true
      var junk = newString(rng.rand(299))
      for c in junk.mitems: c = char(rng.rand(255))
      check writeAtomic(root, "wal", junk)
      d.recover(1_796_594_400 + 5)
      d.close()

  test "WAL replay survives CRC-valid records with overflowing deltas":
    let root = tmpRoot("walovf")
    defer: rmTree(root)
    let reg = newRegistry()
    let d = newDb(root, defaultTiers(), reg)
    d.quiet = true
    let now = 1_796_594_400'i64 + 5
    var wal: string
    proc rec(w: var string, p: string) =
      w.addU32(uint32(p.len)); w.addU32(crc32(p)); w.add p
    var p = "H"
    p.addI64(d.tiers.raw.chunkStart(now))
    p.addU32(d.interval)
    wal.rec(p)
    p = "D"
    p.addVarint(0); p.addVarint(1); p.addStrV("x")
    wal.rec(p)
    for slot in 0 ..< 3:
      p = "S"
      p.addVarint(uint64(slot)); p.addVarint(1); p.addVarint(high(uint64) - 1)
      wal.rec(p)
    # an absurd header start must not crash sealing either
    check writeAtomic(root, "wal", wal)
    d.recover(now)
    d.close()
    var w2: string
    p = "H"
    p.addI64(high(int64) - 100)
    p.addU32(d.interval)
    w2.rec(p)
    check writeAtomic(root, "wal", w2)
    let d2 = newDb(root, defaultTiers(), newRegistry())
    d2.quiet = true
    d2.recover(now)
    d2.close()
