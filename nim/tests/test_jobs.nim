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

suite "jobs (Zig main)":
  test "monthName clamps extreme times":
    check monthName(low(int64)) == "1970-01"
    check monthName(high(int64)) == "9999-12"

  test "appendSummaries: month files in order, extreme since":
    let dir = createTempDir("vitals-nim-jobsum", "")
    defer: removeDir(dir)
    check writeAtomic(dir, "2026-11.jsonl", "{\"lease\":\"b\",\"end\":1793000000}\n")
    check writeAtomic(dir, "2027-01.jsonl", "{\"lease\":\"c\",\"end\":1799000000}\n")
    check writeAtomic(dir, "2026-10.jsonl", "{\"lease\":\"a\",\"end\":1790000000}\n")
    var o = ""
    appendSummaries(dir, 1, o)
    check o == "{\"lease\":\"a\",\"end\":1790000000},{\"lease\":\"b\",\"end\":1793000000},{\"lease\":\"c\",\"end\":1799000000}"
    o = ""
    appendSummaries(dir, high(int64), o)
    check o.len == 0
    appendSummaries(dir, low(int64), o)
    check o.len > 0

  test "grantTime rejects implausible grants":
    check grantTime(0, 5) == 5
    check grantTime(NaN, 5) == 5
    check grantTime(1e300, 5) == 5
    check grantTime(Inf, 5) == 5
    check grantTime(1_790_000_000.5, 5) == 1_790_000_000

  test "lease text is cut on a UTF-8 boundary; locks stop at 96 bytes":
    var ls: seq[Lease]
    let label = repeat('u', 254) & "\xe2\x82\xac" & "tail"
    let locks = "[\"" & repeat('a', 60) & "\",\"" & repeat('b', 40) & "\",\"gpu\"]"
    check parseLeases("{\"leases\":[{\"id\":\"L1\",\"label\":\"" & label & "\",\"locks\":" & locks & "}]}", ls)
    check ls[0].label.len == 254
    check ls[0].locks == repeat('a', 60)
    check not ls[0].gpuLock   # Zig breaks before it reaches "gpu"

  test "readJobSeries skips blocks with absurd start times or scales":
    let dir = createTempDir("vitals-nim-jobsbad", "")
    defer: removeDir(dir)
    var scratch: Scratch
    var blk: array[11, array[int(blockSlots), int32]]
    for col in blk.mitems:
      for x in col.mitems: x = 7
    var data = ""
    let good = 1_796_600_000'i64
    for st in [high(int64) - 100, low(int64) + 5, good]:
      var p = ""
      check encodeBlock(p, scratch, "L9", "u", st, blk)
      data.add vjsFrame(p)
    var p = ""
    p.addStrV("L9"); p.addStrV("u"); p.addI64(good + 300); p.addU32(interval); p.addU32(blockSlots)
    p.addVarint(1); p.addStrV("cpu"); p.addVarint(1'u64 shl 40)
    var v64: array[int(blockSlots), int64]
    for x in v64.mitems: x = 1
    check encodeColumn(scratch, p, v64)
    data.add vjsFrame(p)
    check writeAtomic(dir, $(good - floorMod64(good, 86400)) & ".vjs", data)
    check writeAtomic(dir, "9223372036854775807.vjs", data)
    var res: QResult
    check readJobSeries(dir, "L9", 1_796_000_000, res)
    let cpu = res.find("cpu")
    check res.series[cpu].aggs.len > 0
    var n = 0'i64
    for a in res.series[cpu].aggs: n += a.n
    check n == int64(blockSlots)   # only the good block's 150 slots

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

import std/tables
import ../src/jobs_tree

suite "process trees":
  test "reaped children are counted once, escaped ones stop":
    var u = initTable[int32, ProcUsage]()
    let rd = proc(pid: int32, x: var ProcUsage): bool =
      if pid notin u: return false
      x = u[pid]
      true
    proc sorted(p: seq[ProcEntry]): seq[ProcEntry] =
      result = p
      sortProcEntries(result)
    let tr = ProcTree()
    # root 10 -> child 11 -> grandchild 12; 99 is unrelated
    let p1 = sorted(@[ProcEntry(pid: 99, ppid: 1, startUs: 1), ProcEntry(pid: 10, ppid: 1, startUs: 5),
                      ProcEntry(pid: 11, ppid: 10, startUs: 6), ProcEntry(pid: 12, ppid: 11, startUs: 7)])
    u[99] = ProcUsage(u: 1000)
    u[10] = ProcUsage(u: 100, mem: 1)
    u[11] = ProcUsage(u: 200, s: 20, rd: 5, mem: 2)
    u[12] = ProcUsage(u: 300, e: 7, mem: 4, hasE: true)
    check tr.sample(p1, 10, 5, rd)
    check tr.u == 600 and tr.mem == 7 and tr.hasE
    # 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
    let p2 = sorted(@[ProcEntry(pid: 99, ppid: 1, startUs: 1), ProcEntry(pid: 10, ppid: 1, startUs: 5),
                      ProcEntry(pid: 11, ppid: 10, startUs: 6)])
    u[11] = ProcUsage(u: 210, s: 20, cu: 350, rd: 9, mem: 2)
    check tr.sample(p2, 10, 5, rd)
    check tr.u == 660 and tr.rd == 9 and tr.e == 7
    # 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
    # lived and was reaped in between (child time +40)
    let p3 = sorted(@[ProcEntry(pid: 10, ppid: 1, startUs: 5), ProcEntry(pid: 14, ppid: 1, startUs: 9)])
    u[10] = ProcUsage(u: 100, cu: 210 + 350 + 40, mem: 1)
    check tr.sample(p3, 10, 5, rd)
    check tr.u == 700 and tr.s == 20
    # a pid reused by another process: the root is gone
    check not tr.sample(@[ProcEntry(pid: 10, ppid: 1, startUs: 50)], 10, 5, rd)
    check not tr.sample(@[], 10, 5, rd)
