## Development harness until vitals.nim wires `bench-sample`: same output as
## `vitals-zig bench-sample [-n N] [--sleep-ms MS]`, plus `--info` (host
## description lines) and `--leak N` (fd count and RSS before/after N samples).

import std/[os, strutils, posix]
import ../src/[sys, series, collect]

proc fdCount(): int =
  for k in walkDir("/proc/self/fd"): inc result

proc rssKb(): int =
  for l in lines("/proc/self/status"):
    if l.startsWith("VmRSS:"): return parseInt(l.splitWhitespace()[1])

proc main() =
  var n = 20
  var pause = 100
  var showInfo = false
  var leak = 0
  var i = 1
  while i <= paramCount():
    let a = paramStr(i)
    case a
    of "-n": n = parseInt(paramStr(i + 1)); inc i
    of "--sleep-ms": pause = parseInt(paramStr(i + 1)); inc i
    of "--info": showInfo = true
    of "--leak": leak = parseInt(paramStr(i + 1)); inc i
    else: discard
    inc i
  signal(SIGPIPE, SIG_IGN)
  if leak > 0: echo "rss_kb at start ", rssKb()
  let reg = newRegistry()
  let col = newCollector(reg)
  if leak > 0: echo "rss_kb after init ", rssKb()
  var s: Sample
  s.reset(reg.count, nowS())
  col.sample(s)
  if showInfo:
    var o = ""
    col.info(o)
    stdout.write o
    return
  if leak > 0:
    let f0 = fdCount()
    let r0 = rssKb()
    for k in 0 ..< leak:
      s.reset(reg.count, nowS())
      col.sample(s)
      if k == 10:
        discard
    echo "fds ", f0, " -> ", fdCount(), "  rss_kb ", r0, " -> ", rssKb(), "  series ", reg.count
    col.close()
    echo "after close fds ", fdCount()
    return
  profileEnabled = true
  let t0 = monoNs()
  var r0, r1: Rusage
  discard getrusage(RUSAGE_SELF, addr r0)
  for k in 0 ..< n:
    sleepMs(uint64(pause))
    s.reset(reg.count, nowS())
    col.sample(s)
  let el = monoNs() - t0 - uint64(n) * uint64(pause) * 1_000_000'u64
  discard getrusage(RUSAGE_SELF, addr r1)
  let cpuUs = (int64(r1.ru_utime.tv_sec) - int64(r0.ru_utime.tv_sec) + int64(r1.ru_stime.tv_sec) - int64(r0.ru_stime.tv_sec)) * 1_000_000 +
    (int64(r1.ru_utime.tv_usec) - int64(r0.ru_utime.tv_usec)) + (int64(r1.ru_stime.tv_usec) - int64(r0.ru_stime.tv_usec))
  var o = $reg.count & " series, " & $n & " samples, avg " & $(el div uint64(n) div 1000) & " us/sample wall, " &
    $(floorDiv64(cpuUs, n)) & " us/sample CPU\n"
  o.add col.profileReport(n)
  for k, sr in reg.list:
    let v = s.get(k)
    if v == MISSING: o.add sr.name & "=-  " else: o.add sr.name & "=" & $v & "/" & $sr.scale & "  "
  o.add "\n"
  stdout.write o
  col.close()

main()
