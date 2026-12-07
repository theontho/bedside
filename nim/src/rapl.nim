## CPU package/core power from RAPL (part of collect_linux.zig): the powercap
## energy counters read directly when they are readable, else through the
## /usr/local/bin/vitals-rapl helper (installed with cap_dac_read_search; see
## docs/PROTOCOL.md "vitals-rapl helper protocol"). Linux only.

import std/[posix, options]
import sys, parse

type
  RaplMode* = enum rmNone, rmDirect, rmHelper

  Rapl* = object
    mode*: RaplMode
    fds: array[2, cint]
    max: array[2, uint64]
    pid: Pid
    to, frm: cint
    legacy*: bool
    prev: array[2, Option[uint64]]
    prevNs: uint64
    problem*: string

const
  zoneE = ["/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj"]
  zoneM = ["/sys/class/powercap/intel-rapl:0/max_energy_range_uj",
           "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"]

proc openRead(p: string): cint = posix.open(p.cstring, O_RDONLY or O_CLOEXEC)

proc readLine(r: var Rapl, line: var string): bool =
  ## One line from the helper (500 ms per read), trimmed of " \r".
  var buf = newString(128)
  var n = 0
  while n < buf.len:
    var pfd = TPollfd(fd: r.frm, events: POLLIN, revents: 0)
    if poll(addr pfd, 1, 500) <= 0: return false
    let k = posix.read(r.frm, addr buf[n], buf.len - n)
    if k <= 0: return false
    n += k
    for i in 0 ..< n:
      if buf[i] == '\n':
        let sp = trim(buf, Span(a: 0, b: i), {' ', '\r'})
        line = str(buf, sp)
        return true
  false

proc request(r: var Rapl, line: var string): bool =
  writeAllFd(r.to, "z\n") and r.readLine(line)

proc stopHelper(r: var Rapl) =
  if r.to >= 0: discard posix.close(r.to)
  if r.frm >= 0: discard posix.close(r.frm)
  r.to = -1
  r.frm = -1
  if r.pid > 0:
    discard kill(r.pid, SIGTERM)
    var st: cint = 0
    discard waitpid(r.pid, st, 0)
  r.pid = -1
  r.mode = rmNone

proc fieldCount(s: string): int =
  var t = initTok(s)
  var f: Span
  while nextField(s, t, f): inc result

proc tryHelper(r: var Rapl, path: string): bool =
  var pIn, pOut: array[2, cint]
  if pipe(pIn) != 0: return false
  if pipe(pOut) != 0:
    discard posix.close(pIn[0])
    discard posix.close(pIn[1])
    return false
  let argv = allocCStringArray([path])
  let envp = allocCStringArray([])
  defer:
    deallocCStringArray(argv)
    deallocCStringArray(envp)
  let pid = fork()
  if pid < 0:
    for fd in [pIn[0], pIn[1], pOut[0], pOut[1]]: discard posix.close(fd)
    return false
  if pid == 0:
    discard dup2(pIn[0], 0)
    discard dup2(pOut[1], 1)
    let devnull = posix.open("/dev/null", O_WRONLY)
    if devnull >= 0: discard dup2(devnull, 2)
    discard execve(argv[0], argv, envp)
    exitnow(127)
  discard posix.close(pIn[0])
  discard posix.close(pOut[1])
  discard fcntl(pIn[1], F_SETFD, FD_CLOEXEC)
  discard fcntl(pOut[0], F_SETFD, FD_CLOEXEC)
  r.pid = pid
  r.to = pIn[1]
  r.frm = pOut[0]
  var line: string
  var v: uint64
  if not r.readLine(line) or not parseU64(line, v):
    r.stopHelper()
    return false
  # probe the extended request; a legacy helper answers with one number
  if not r.request(line):
    r.stopHelper()
    return false
  r.legacy = fieldCount(line) < 4
  r.mode = rmHelper
  true

proc spawnHelper(r: var Rapl) =
  var paths: seq[string]
  var exe = newString(1024)
  let n = readlink("/proc/self/exe", cstring(exe), 1023)
  if n > 0:
    exe.setLen(n)
    var slash = -1
    for i in 0 ..< exe.len:
      if exe[i] == '/': slash = i
    if slash >= 0: paths.add exe[0 ..< slash] & "/vitals-rapl"
  paths.add "/usr/local/bin/vitals-rapl"
  for p in paths:
    if access(p.cstring, X_OK) != 0: continue
    if r.tryHelper(p): return
  r.problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)"

proc initRapl*(r: var Rapl) =
  r = Rapl(fds: [-1.cint, -1], pid: -1, to: -1, frm: -1)
  if not pathExists(zoneE[0]):
    r.problem = "no RAPL powercap zone"
    return
  for i in 0 .. 1:
    var ok: bool
    let s = readSmallOpt(zoneM[i], ok)
    if ok:
      var v: uint64
      r.max[i] = if parseU64(s, v): v else: 0
  let fd = openRead(zoneE[0])
  if fd >= 0:
    var tmp = newString(32)
    if preadAll(fd, tmp) >= 0:
      r.fds[0] = fd
      r.fds[1] = openRead(zoneE[1])
      r.mode = rmDirect
      return
    discard posix.close(fd)
  r.spawnHelper()

proc close*(r: var Rapl) =
  if r.mode == rmHelper: r.stopHelper()
  for fd in r.fds.mitems:
    if fd >= 0: discard posix.close(fd)
    fd = -1

proc tokU64(s: string, t: var Tok): Option[uint64] =
  ## Next field as u64 ("-" and garbage are none).
  var f: Span
  var v: uint64
  if nextField(s, t, f) and parseU64(s, f, v): some(v) else: none(uint64)

proc read(r: var Rapl): array[2, Option[uint64]] =
  ## Current (pkg, core) energy counters in microjoules.
  case r.mode
  of rmNone: discard
  of rmDirect:
    var buf = newString(32)
    for i in 0 .. 1:
      if r.fds[i] < 0: continue
      let n = preadAll(r.fds[i], buf)
      if n < 0: continue
      let sp = trim(buf, Span(a: 0, b: n), {' ', '\n'})
      var v: uint64
      if parseU64(buf, sp, v): result[i] = some(v)
  of rmHelper:
    var line: string
    if not r.request(line):
      r.stopHelper()
      r.problem = "vitals-rapl helper stopped answering"
      return
    var t = initTok(line)
    result[0] = tokU64(line, t)
    if not r.legacy:
      result[1] = tokU64(line, t)
      let m0 = tokU64(line, t)
      if r.max[0] == 0: r.max[0] = m0.get(0)
      let m1 = tokU64(line, t)
      if r.max[1] == 0: r.max[1] = m1.get(0)

proc watts*(r: var Rapl, nowNs: uint64): array[2, Option[float64]] =
  ## Watts for (pkg, core) since the previous call.
  let e = r.read()
  let dt = float64(nowNs - r.prevNs) / 1e9
  for i in 0 .. 1:
    if e[i].isSome and r.prev[i].isSome and dt > 0.05:
      let cur = e[i].get
      let p = r.prev[i].get
      var d: uint64
      if cur >= p: d = cur - p
      # counter wrapped (Zig computes cur + max - p, which underflows when
      # the previous value is above the stated maximum)
      elif r.max[i] > p: d = addSatU(r.max[i] - p, cur)
      else: d = 0
      result[i] = some(float64(d) / 1e6 / dt)
    r.prev[i] = e[i]
  r.prevNs = nowNs
