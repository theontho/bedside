## macOS collector harness: sample N times and print name=value/scale like
## Zig's bench-sample.
##   bench_macos [-n N] [--sleep-ms MS] [--info] [--quiet]
import std/[os, strutils, posix]
import ../src/[sys, series, collect_macos]

var n = 20
var pause = 100
var showInfo, quiet, watch = false
var cycles = 0
var i = 1
while i <= paramCount():
  case paramStr(i)
  of "-n": inc i; n = parseInt(paramStr(i))
  of "--sleep-ms": inc i; pause = parseInt(paramStr(i))
  of "--info": showInfo = true
  of "--quiet": quiet = true
  of "--watch": watch = true
  of "--cycle": inc i; cycles = parseInt(paramStr(i))
  else: discard
  inc i

proc cpuUs(): int64 =
  var ru: Rusage
  discard getrusage(RUSAGE_SELF, addr ru)
  (int64(ru.ru_utime.tv_sec) + int64(ru.ru_stime.tv_sec)) * 1_000_000 +
    int64(ru.ru_utime.tv_usec) + int64(ru.ru_stime.tv_usec)

if cycles > 0:
  # open, sample twice and close repeatedly: close must release everything
  for k in 0 ..< cycles:
    let reg = newRegistry()
    let col = newCollector(reg)
    var s: Sample
    for j in 0 ..< 2:
      s.reset(reg.count, nowS())
      col.sample(s)
    col.close()
    if k mod 20 == 0:
      var ru: Rusage
      discard getrusage(RUSAGE_SELF, addr ru)
      stderr.writeLine "cycle " & $k & ": maxrss " & $(int(ru.ru_maxrss) div 1024) & " KiB"
  quit 0

let reg = newRegistry()
let col = newCollector(reg)
var s: Sample
s.reset(reg.count, nowS())
col.sample(s)
let t0 = monoNs()
let r0 = cpuUs()
proc openFds(): int =
  for fd in 0 .. 1023:
    if fcntl(cint(fd), F_GETFD) != -1: inc result

proc maxRssKiB(): int =
  var ru: Rusage
  discard getrusage(RUSAGE_SELF, addr ru)
  int(ru.ru_maxrss) div 1024   # bytes on macOS

for k in 0 ..< n:
  sleepMs(uint64(pause))
  s.reset(reg.count, nowS())
  col.sample(s)
  if watch and k mod 50 == 0:
    stderr.writeLine "sample " & $k & ": maxrss " & $maxRssKiB() & " KiB, fds " & $openFds()
let el = (monoNs() - t0) - uint64(n) * uint64(pause) * 1_000_000'u64
let cpu = cpuUs() - r0
var o = $reg.count & " series, " & $n & " samples, avg " & $(el div uint64(n) div 1000) &
  " us/sample wall, " & $(cpu div n) & " us/sample CPU\n"
o.add col.profileReport(n)
if not quiet:
  for id in 0 ..< reg.count:
    let sr = reg.get(id)
    let v = s.get(id)
    if v == MISSING: o.add sr.name & "=-  " else: o.add sr.name & "=" & $v & "/" & $sr.scale & "  "
  o.add "\n"
if showInfo:
  var inf: string
  col.info(inf)
  o.add inf
stdout.write o
col.close()
