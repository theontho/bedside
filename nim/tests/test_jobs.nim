## Tests for jobs.nim (ports of the Zig inline tests) plus fuzzing of the job
## files: .vjs blocks mutated and re-framed with a valid CRC, random state.json
## text for the lease parser, and random .jsonl lines. Any Defect fails.
##   FUZZ_ITERS=N overrides the iteration count (default 3000).

import std/[unittest, options, random, os, strutils, tempfiles]
import ../src/[sys, store, codec, jobs]

proc iters(): int =
  let e = getEnv("FUZZ_ITERS")
  if e.len > 0: parseInt(e) else: 3000

proc makeBlock(): array[11, array[int(blockSlots), int32]] =
  for col in result.mitems:
    for x in col.mitems: x = low(int32)
  for i in 0 ..< int(blockSlots): result[0][i] = int32(i * 10)
  result[2][3] = 512

suite "jobs":
  test "leasesSlice extracts the array":
    let s = """{"leases": [{"id": "L1", "label": "a ] b", "locks": ["gpu"], "cores": 4.0}, {"id": "L2", "x": {"y": [1]}}], "queue": [], "messages": [{"text": "x"}]}"""
    let sl = leasesSlice(s).get
    let t = s[sl[0] ..< sl[1]]
    check t.startsWith("[{\"id\": \"L1\"")
    check t.endsWith("}]")
    var ls: seq[Lease]
    check parseLeases(s, ls)
    check ls.len == 2
    check ls[0].label == "a ] b" and ls[0].gpuLock and ls[0].locks == "gpu" and ls[0].cores == 4.0
    check ls[1].id == "L2" and not ls[1].gpuLock

  test "lease fields and bad input":
    var ls: seq[Lease]
    check parseLeases("""{"leases":[{"id":"L9","agent":"a","repo":"r","run_unit":"x.service","unit":"","mem":17179869184,"granted":1796600000.5,"locks":["nas","gpu",3]},{"label":"no id"},7]}""", ls)
    check ls.len == 1
    check ls[0].agent == "a" and ls[0].runUnit == "x.service" and ls[0].locks == "nas,gpu"
    check ls[0].mem == 17179869184.0 and ls[0].granted == 1796600000.5
    check not parseLeases("{}", ls)
    check not parseLeases("""{"leases": x[]}""", ls)
    check not parseLeases("""{"leases": [1, 2""", ls)
    check not parseLeases("""{"leases": [""" & repeat("[", 100000) & repeat("]", 100000) & "]}", ls)

  test "job block encode and read back":
    let dir = createTempDir("vitals-nim-jobs", "")
    defer: removeDir(dir)
    var scratch: Scratch
    var p = ""
    let start = 1_796_600_000'i64
    check encodeBlock(p, scratch, "L42", "agent-coord-L42-1.scope", start, makeBlock())
    var f = vjsFrame(p)
    f.add "\x09\x00\x00"   # torn tail
    check writeAtomic(dir, $(start - floorMod64(start, 86400)) & ".vjs", f)
    var res: QResult
    check readJobSeries(dir, "L42", 0, res)
    let cpu = res.find("cpu")
    check res.series[cpu].scale == 100
    check res.series[cpu].aggs[0].n == 1
    check res.series[cpu].aggs[1].max == 10
    check res.series[res.find("mem")].aggs[3].min == 512
    # by unit too; another key finds nothing
    var r2: QResult
    check readJobSeries(dir, "agent-coord-L42-1.scope", 0, r2)
    check r2.series[cpu].aggs[1].max == 10
    var r3: QResult
    check readJobSeries(dir, "L43", 0, r3)
    check r3.nb >= 1 and r3.series[cpu].aggs[0].n == 0

  test "monthName and monthStart":
    check monthName(1_796_600_000) == "2026-12"
    check monthStart(2026, 12) == 1_796_083_200
    check monthName(0) == "1970-01"
    check monthName(-5) == "1970-01"
    check monthName(951_782_400) == "2000-02"   # 2000-02-29
    check monthName(high(int64)) == "9999-12"
    check monthName(low(int64)) == "1970-01"

  test "summaries":
    let dir = createTempDir("vitals-nim-jobs", "")
    defer: removeDir(dir)
    check writeAtomic(dir, "2026-11.jsonl", "{\"v\":1,\"end\":1794000000}\nnot json\n{\"v\":1,\"end\":-}\n")
    check writeAtomic(dir, "2026-12.jsonl", "{\"v\":1,\"end\":1796600000}\n{\"v\":1,\"end\":1796600100}\n")
    check writeAtomic(dir, "junk.jsonl", "{\"end\":1796600000}\n")
    var o = ""
    appendSummaries(dir, 1_796_600_050, o)
    check o == "{\"v\":1,\"end\":1796600100}"
    o = ""
    appendSummaries(dir, 1, o)
    check o.count("\"end\"") == 3
    o = ""
    appendSummaries(dir, high(int64), o)   # Zig panics computing this month
    check o == ""

  test "f32 spark formatting and JSON strings":
    check f32fmt(0.1'f32, 2) == "0.10"
    check f32fmt(0.3'f32, 2) == "0.30"
    check f32fmt(2.71828'f32, 3) == "2.718"
    check f32fmt(1e-7'f32, 2) == "0.00"
    var b = ""
    jsonStr(b, "a\"\\\n\x01")
    check b == "\"a\\\"\\\\\\n\\u0001\""

  test "nil tracker":
    let t: Tracker = nil
    var o = ""
    t.writeJson(o, 0)
    check o == "{\"live\":[],\"done\":[]}"
    var r: QResult
    check not t.series("L1", r)
    t.close()

suite "fuzz":
  test "mutated CRC-valid .vjs blocks":
    var rnd = initRand(0xb10c)
    let dir = createTempDir("vitals-nim-jobfuzz", "")
    defer: removeDir(dir)
    var scratch: Scratch
    var good = ""
    let start = 1_796_600_000'i64
    discard encodeBlock(good, scratch, "L1", "u", start, makeBlock())
    let name = $(start - floorMod64(start, 86400)) & ".vjs"
    for i in 0 ..< iters():
      var data = ""
      for k in 0 .. rnd.rand(3):
        var p = good
        for _ in 0 .. rnd.rand(6):
          let at = rnd.rand(p.high)
          case rnd.rand(4)
          of 0: p[at] = char(rnd.rand(255))
          of 1: p.setLen(at)
          of 2: p.insert($char(rnd.rand(255)), at)
          of 3:   # absurd start / scale / counts
            for j in 0 ..< min(8, p.len - at): p[at + j] = '\xff'
          else: p[at] = char(ord(p[at]) xor (1 shl rnd.rand(7)))
          if p.len == 0: p = "x"
        data.add vjsFrame(p)
      if rnd.rand(4) == 0: data.add char(rnd.rand(255))
      check writeAtomic(dir, name, data)
      var res: QResult
      check readJobSeries(dir, "L1", if rnd.rand(1) == 0: 0'i64 else: start, res)
      check res.nb <= 5000

  test "random state.json and job lines":
    var rnd = initRand(0x1ea5e)
    let seed = """{"leases": [{"id": "L1", "agent": "a", "label": "x", "cores": 4, "mem": 1e9, "granted": 1796600000, "locks": ["gpu", "nas"]}], "queue": []}"""
    const al = "{}[]\":,\\ 0123456789.eE-+abcdlist\x00\xff"
    var ls: seq[Lease]
    for i in 0 ..< iters() * 10:
      var s = seed
      for _ in 0 .. rnd.rand(10):
        let at = rnd.rand(s.high)
        case rnd.rand(2)
        of 0: s[at] = al[rnd.rand(al.high)]
        of 1: s.delete(at .. at)
        else: s.insert($al[rnd.rand(al.high)], at)
        if s.len == 0: s = "{"
      discard parseLeases(s, ls)
    let dir = createTempDir("vitals-nim-jobfuzz", "")
    defer: removeDir(dir)
    for i in 0 ..< iters():
      var t = ""
      for k in 0 .. rnd.rand(5):
        t.add "{\"end\":"
        for _ in 0 .. rnd.rand(25): t.add "0123456789-x}"[rnd.rand(12)]
        t.add(if rnd.rand(3) == 0: "\n" else: "}\n")
      discard writeAtomic(dir, "2026-12.jsonl", t)
      var o = ""
      appendSummaries(dir, int64(rnd.next() shr 1) - int64(rnd.next() shr 1), o)
