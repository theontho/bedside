## Native Windows collector using Win32 and Native APIs (modeled on
## src/collect/windows.rs; no WMI, no PDH, no administrator rights).
##
## - CPU per logical processor: NtQuerySystemInformation(SystemProcessorPerformanceInformation)
## - Load average & processes & agents: NtQuerySystemInformation(SystemProcessInformation)
##   every 5 s, exponentially damped over 1, 5 and 15 minutes
## - Memory: GlobalMemoryStatusEx, K32GetPerformanceInfo, SystemPageFileInformation
## - Disks: IOCTL_DISK_PERFORMANCE on \\.\PhysicalDrive0..15
## - Network: GetIfTable2 (rescan every 60 s) + GetIfEntry2 (every sample)
## - Filesystems: fixed drives (fs.nim)
## - Battery: GetSystemPowerStatus
## - CPU clock: CallNtPowerInformation(ProcessorInformation)

import std/[math, strutils]
import sys, winapi, series, parse, fs

const
  maxCores* = 1024
  maxDisks = 16
  maxNets = 16
  rescanNs = 60_000_000_000'u64
  mediumNs = 5_000_000_000'u64
  loadNs = 5_000_000_000'u64

type
  Shared* = object
    dtS*, busyUs*, pkgW*: float64
    gpuW*: array[8, float64]

  WinIds = object
    cpu, usr, sys, load1, load5, load15, run: int
    mtotal, mavail, mused, mcache, mfree, mwired, mapp, swused, swtotal: int
    procs: int
    ag: array[3, int]
    cmax, cbusy, mhz: int

  DiskState = object
    name: string
    h: HANDLE
    r, w, u: int
    hasPrev: bool
    prev: array[4, uint64]

  NetState = object
    luid: uint64
    index: uint32
    name, kind: string
    rx, tx, rxt, txt: int
    hasPrev: bool
    prevRx, prevTx: uint64
    seen: bool

  Collector* = ref object
    shared*: Shared
    reg: Registry
    id: WinIds
    coreIds: seq[int]
    prevCpu: seq[SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION]
    curCpu: seq[SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION]
    ncores: int
    prevNs: uint64
    disks: seq[DiskState]
    nets: seq[NetState]
    lastScan: uint64
    lastMedium: uint64
    hasMedium: bool
    mhzLast: float64
    hasMhz: bool
    fs: Fs
    cpuName: string
    boot: int64
    load: array[3, float64]
    hasLoad: bool
    lastLoad: uint64
    hasLastLoad: bool
    procBuf: seq[uint64]
    pfBuf: seq[uint64]
    hasBatt: bool
    battIds: array[3, int]
    busy: seq[float64]
    profNs: array[5, uint64]

var profileEnabled* = false

const profNames = ["cpu", "procs", "mem", "disk+net", "other"]

proc netName*(alias: string): string =
  ## "Ethernet 2" -> "ethernet-2": series names keep [a-z0-9_.-].
  var outp = ""
  for c in alias:
    if c in {'A'..'Z'}: outp.add char(ord(c) + 32)
    elif c in {'a'..'z', '0'..'9', '_', '-'}: outp.add c
    elif outp.len == 0 or outp[^1] != '-': outp.add '-'
  let t = outp.strip(chars = {'-'})
  if t.len == 0: "if" else: utf8Prefix(t, 32)

proc damp*(load: var array[3, float64], n, dt: float64) =
  ## Exponentially damped moving averages (1, 5, 15 min) as Unix kernels keep them.
  const periods = [60.0, 300.0, 900.0]
  for i in 0 .. 2:
    let e = exp(-dt / periods[i])
    load[i] = load[i] * e + n * (1.0 - e)

proc diskPerf(h: HANDLE, p: var DISK_PERFORMANCE): bool =
  var ret: DWORD = 0
  DeviceIoControl(h, IOCTL_DISK_PERFORMANCE, nil, 0, addr p, DWORD(sizeof(DISK_PERFORMANCE)), addr ret, nil) != 0

proc cpuMhz(n: int): (bool, float64) =
  if n <= 0: return (false, 0.0)
  var v = newSeq[PROCESSOR_POWER_INFORMATION](n)
  let sz = DWORD(n * sizeof(PROCESSOR_POWER_INFORMATION))
  if CallNtPowerInformation(ProcessorInformation, nil, 0, addr v[0], sz) != 0:
    return (false, 0.0)
  var sum = 0.0
  var k = 0
  for p in v:
    if p.CurrentMhz > 0:
      sum += float64(p.CurrentMhz)
      inc k
  if k > 0: (true, sum / float64(k)) else: (false, 0.0)

proc scanDisks(c: Collector) =
  for n in 0 ..< maxDisks:
    let name = "disk" & $n
    var exists = false
    for d in c.disks:
      if d.name == name:
        exists = true
        break
    if exists: continue
    let w = toWide("\\\\.\\PhysicalDrive" & $n)
    let h = CreateFileW(unsafeAddr w[0], 0, FILE_SHARE_READ or FILE_SHARE_WRITE, nil, OPEN_EXISTING, 0, nil)
    if h == INVALID_HANDLE_VALUE: continue
    var dp: DISK_PERFORMANCE
    if not diskPerf(h, dp):
      discard CloseHandle(h)
      continue
    c.disks.add DiskState(
      name: name, h: h,
      r: c.reg.add("d." & name & ".r", 1),
      w: c.reg.add("d." & name & ".w", 1),
      u: c.reg.add("d." & name & ".u", 1)
    )

proc scanNets(c: Collector) =
  var t: ptr MIB_IF_TABLE2 = nil
  if GetIfTable2(addr t) != 0 or t == nil: return
  defer: FreeMibTable(t)
  let rows = cast[ptr UncheckedArray[MIB_IF_ROW2]](addr t.Table[0])
  for i in 0 ..< int(t.NumEntries):
    if c.nets.len == maxNets: break
    let r = addr rows[i]
    var seen = false
    for n in c.nets:
      if n.luid == r.InterfaceLuid:
        seen = true
        break
    if seen: continue
    let alias = fromWide(r.Alias)
    let hw = (r.InterfaceAndOperStatusFlags and 1'u8) != 0
    let filter = (r.InterfaceAndOperStatusFlags and 2'u8) != 0
    var kind = ""
    if alias.toLowerAscii().startsWith("tailscale"):
      kind = "tailscale"
    elif not hw or filter:
      continue
    elif r.Type == 71'u32:
      kind = "wifi"
    elif r.Type == 6'u32:
      kind = "ether"
    else:
      continue
    var name = netName(alias)
    for n in c.nets:
      if n.name == name:
        name = name & "-" & $r.InterfaceIndex
        break
    c.nets.add NetState(
      luid: r.InterfaceLuid, index: r.InterfaceIndex, name: name, kind: kind,
      rx: c.reg.add("n." & name & ".rx", 1),
      tx: c.reg.add("n." & name & ".tx", 1),
      rxt: c.reg.add("n." & name & ".rxtot", 1),
      txt: c.reg.add("n." & name & ".txtot", 1)
    )

proc sampleCpu(c: Collector, s: var Sample) =
  c.shared.busyUs = 0.0
  let n = clamp(int(GetActiveProcessorCount(0xFFFF'u16)), 1, maxCores)
  if c.curCpu.len != n: c.curCpu.setLen(n)
  let sz = sizeof(SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION)
  var ret: DWORD = 0
  if NtQuerySystemInformation(SysInfoProcessorPerformance, addr c.curCpu[0], DWORD(n * sz), addr ret) != 0:
    return
  let got = min(int(ret) div sz, n)
  for i in c.coreIds.len ..< got:
    c.coreIds.add c.reg.add("c." & $i, 1)
  if c.prevCpu.len == got:
    var tot, idle, user = 0'u64
    c.busy.setLen(0)
    for i in 0 ..< got:
      let cur = c.curCpu[i]
      let prev = c.prevCpu[i]
      let di = uint64(max(0'i64, wrapSub(cur.IdleTime, prev.IdleTime)))
      let dk = uint64(max(0'i64, wrapSub(cur.KernelTime, prev.KernelTime)))
      let du = uint64(max(0'i64, wrapSub(cur.UserTime, prev.UserTime)))
      let t = dk + du
      tot += t
      let idi = min(di, t)
      idle += idi
      user += du
      if t > 0:
        let b = 100.0 * float64(t - idi) / float64(t)
        s.setF(c.coreIds[i], 1, b)
        c.busy.add b
    if tot > 0:
      let b = float64(tot - idle)
      s.setF(c.id.cpu, 10, 100.0 * b / float64(tot))
      s.setF(c.id.usr, 1, 100.0 * float64(user) / float64(tot))
      s.setF(c.id.sys, 1, 100.0 * max(0.0, b - float64(user)) / float64(tot))
      c.shared.busyUs = b / 10.0
    if c.busy.len > 0:
      var mx = 0.0
      var nb = 0'i64
      for b in c.busy:
        if b > mx: mx = b
        if b >= 50.0: inc nb
      s.setF(c.id.cmax, 10, mx)
      s.set(c.id.cbusy, nb)
  c.ncores = got
  c.prevCpu.setLen(got)
  for i in 0 ..< got: c.prevCpu[i] = c.curCpu[i]

proc sampleProcs(c: Collector, s: var Sample, dt: float64) =
  if c.procBuf.len == 0: c.procBuf.setLen(64 * 1024)
  var ok = false
  for _ in 0 ..< 5:
    var ret: DWORD = 0
    let st = NtQuerySystemInformation(SysInfoProcess, addr c.procBuf[0], DWORD(c.procBuf.len * 8), addr ret)
    if st == STATUS_INFO_LENGTH_MISMATCH:
      let want = max(int(ret), c.procBuf.len * 8) * 5 div 4
      c.procBuf.setLen((want + 7) div 8)
      continue
    ok = st == 0
    break
  if not ok: return
  let base = cast[uint](addr c.procBuf[0])
  let total = c.procBuf.len * 8
  var off = 0
  var nProcs = 0'i64
  var run = 0'u32
  var ag: array[3, int64]
  let pSz = sizeof(SYSTEM_PROCESS_INFORMATION)
  let tSz = sizeof(SYSTEM_THREAD_INFORMATION)
  while off + pSz <= total:
    let e = cast[ptr SYSTEM_PROCESS_INFORMATION](base + uint(off))
    let pid = uint32(e.UniqueProcessId)
    if pid != 0:
      inc nProcs
      let nt = int(e.NumberOfThreads)
      let t0 = off + pSz
      if t0 + nt * tSz <= total:
        for k in 0 ..< nt:
          let th = cast[ptr SYSTEM_THREAD_INFORMATION](base + uint(t0 + k * tSz))
          if th.ThreadState == 1'u32 or th.ThreadState == 2'u32 or th.ThreadState == 7'u32: inc run
      if e.ImageName.Buffer != nil and e.ImageName.Length > 0:
        var nm = fromWideLen(e.ImageName.Buffer, int(e.ImageName.Length) div 2).toLowerAscii()
        if nm.endsWith(".exe"): nm.setLen(nm.len - 4)
        let k = agentKind(nm)
        if k >= 0: inc ag[k]
    if e.NextEntryOffset == 0: break
    off += int(e.NextEntryOffset)
  if c.procBuf.len > (4 shl 20): c.procBuf.setLen(0)
  s.set(c.id.procs, nProcs)
  s.set(c.id.run, int64(run))
  for i in 0 .. 2: s.set(c.id.ag[i], ag[i])
  let r = float64(run)
  if not c.hasLoad:
    c.load = [r, r, r]
    c.hasLoad = true
  elif dt > 0.0:
    damp(c.load, r, dt)

proc pagefiles(c: Collector, total, used: var uint64): bool =
  if c.pfBuf.len == 0: c.pfBuf.setLen(512)
  var ret: DWORD = 0
  if NtQuerySystemInformation(SysInfoPageFile, addr c.pfBuf[0], DWORD(c.pfBuf.len * 8), addr ret) != 0:
    return false
  let base = cast[uint](addr c.pfBuf[0])
  var off = 0
  total = 0
  used = 0
  while off + 16 <= int(ret):
    let f = cast[ptr array[4, uint32]](base + uint(off))
    total += uint64(f[1]) * 4096'u64
    used += uint64(f[2]) * 4096'u64
    if f[0] == 0: break
    off += int(f[0])
  true

proc sampleMem(c: Collector, s: var Sample) =
  var m: MEMORYSTATUSEX
  m.dwLength = DWORD(sizeof(MEMORYSTATUSEX))
  var pi: PERFORMANCE_INFORMATION
  pi.cb = DWORD(sizeof(PERFORMANCE_INFORMATION))
  let ok = GlobalMemoryStatusEx(addr m) != 0
  let okPi = K32GetPerformanceInfo(addr pi, pi.cb) != 0
  proc mib(b: uint64): int64 = int64(satAddU(b, 1'u64 shl 19) shr 20)
  if ok:
    let used = subSat(m.ullTotalPhys, m.ullAvailPhys)
    s.set(c.id.mtotal, mib(m.ullTotalPhys))
    s.set(c.id.mavail, mib(m.ullAvailPhys))
    s.set(c.id.mused, mib(used))
    if okPi:
      let page = uint64(pi.PageSize)
      let wired = uint64(pi.KernelNonpaged) * page
      let cache = uint64(pi.SystemCache) * page
      s.set(c.id.mwired, mib(wired))
      s.set(c.id.mcache, mib(cache))
      s.set(c.id.mfree, mib(subSat(m.ullAvailPhys, cache)))
      s.set(c.id.mapp, mib(subSat(used, wired)))
  var swt, swu: uint64
  if c.pagefiles(swt, swu):
    s.set(c.id.swtotal, mib(swt))
    s.set(c.id.swused, mib(swu))

proc sampleDisks(c: Collector, s: var Sample, dt: float64) =
  for d in c.disks.mitems:
    var p: DISK_PERFORMANCE
    if not diskPerf(d.h, p): continue
    let cur = [uint64(max(0'i64, p.BytesRead)), uint64(max(0'i64, p.BytesWritten)),
               uint64(max(0'i64, p.IdleTime)), uint64(max(0'i64, p.QueryTime))]
    if d.hasPrev and dt > 0.0:
      s.setF(d.r, 1, float64(subSat(cur[0], d.prev[0])) / 1024.0 / dt)
      s.setF(d.w, 1, float64(subSat(cur[1], d.prev[1])) / 1024.0 / dt)
      let q = subSat(cur[3], d.prev[3])
      if q > 0:
        let idle = min(subSat(cur[2], d.prev[2]), q)
        s.setF(d.u, 1, 100.0 * float64(q - idle) / float64(q))
    d.prev = cur
    d.hasPrev = true

proc sampleNets(c: Collector, s: var Sample, dt: float64, rescan: bool) =
  if rescan: c.scanNets()
  for n in c.nets.mitems:
    var row: MIB_IF_ROW2
    row.InterfaceLuid = n.luid
    n.seen = GetIfEntry2(addr row) == 0
    if not n.seen:
      n.hasPrev = false
      continue
    if n.hasPrev and dt > 0.0:
      s.setF(n.rx, 1, float64(subSat(row.InOctets, n.prevRx)) / 1024.0 / dt)
      s.setF(n.tx, 1, float64(subSat(row.OutOctets, n.prevTx)) / 1024.0 / dt)
    s.set(n.rxt, int64(row.InOctets shr 20))
    s.set(n.txt, int64(row.OutOctets shr 20))
    n.prevRx = row.InOctets
    n.prevTx = row.OutOctets
    n.hasPrev = true

proc sampleBattery(c: Collector, s: var Sample) =
  if not c.hasBatt: return
  var ps: SYSTEM_POWER_STATUS
  if GetSystemPowerStatus(addr ps) == 0: return
  if ps.BatteryLifePercent <= 100'u8: s.set(c.battIds[0], int64(ps.BatteryLifePercent))
  if ps.ACLineStatus <= 1'u8: s.set(c.battIds[1], int64(ps.ACLineStatus))
  if ps.BatteryLifeTime != high(uint32) and ps.ACLineStatus == 0'u8:
    s.set(c.battIds[2], int64(ps.BatteryLifeTime div 60'u32))

proc sensorList*(c: Collector, outp: var string, s: Sample) = discard

proc newCollector*(reg: Registry): Collector =
  let c = Collector(reg: reg, fs: newFs())
  c.shared.pkgW = NaN
  for g in c.shared.gpuW.mitems: g = NaN
  c.boot = nowS() - int64(GetTickCount64() div 1000'u64)
  c.id.cpu = reg.add("cpu", 10)
  c.id.usr = reg.add("cpu.usr", 1)
  c.id.sys = reg.add("cpu.sys", 1)
  c.id.load1 = reg.add("load1", 100)
  c.id.load5 = reg.add("load5", 100)
  c.id.load15 = reg.add("load15", 100)
  c.id.run = reg.add("procs.run", 1)
  c.id.mtotal = reg.add("mem.total", 1)
  c.id.mavail = reg.add("mem.avail", 1)
  c.id.mused = reg.add("mem.used", 1)
  c.id.mcache = reg.add("mem.cache", 1)
  c.id.mfree = reg.add("mem.free", 1)
  c.id.mwired = reg.add("mem.wired", 1)
  c.id.mapp = reg.add("mem.app", 1)
  c.id.swused = reg.add("swap.used", 1)
  c.id.swtotal = reg.add("swap.total", 1)
  c.id.procs = reg.add("procs", 1)
  c.id.ag = [reg.add("ag.claude", 1), reg.add("ag.codex", 1), reg.add("ag.node", 1)]
  c.id.cmax = reg.add("cpu.max", 10)
  c.id.cbusy = reg.add("cpu.nbusy", 1)
  c.id.mhz = reg.add("cpu.mhz", 1)
  let raw = regString("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString")
  c.cpuName = if raw.len == 0: "CPU" else: cleanCpuName(raw)
  var ps: SYSTEM_POWER_STATUS
  if GetSystemPowerStatus(addr ps) != 0 and ps.BatteryFlag != 128'u8 and ps.BatteryFlag != 255'u8:
    c.hasBatt = true
    c.battIds = [reg.add("batt", 1), reg.add("ac", 1), reg.add("batt.min", 1)]
  c.scanDisks()
  c.lastScan = monoNs()
  c

proc close*(c: Collector) =
  for d in c.disks.mitems:
    if d.h != INVALID_HANDLE_VALUE and d.h != nil:
      discard CloseHandle(d.h)
      d.h = INVALID_HANDLE_VALUE

proc mark(c: Collector, i: int, pt: var uint64) =
  if profileEnabled:
    let now = monoNs()
    c.profNs[i] += now - pt
    pt = now

proc sample*(c: Collector, s: var Sample) =
  let now = monoNs()
  var pt = if profileEnabled: now else: 0'u64
  let rescan = now - c.lastScan >= rescanNs
  if rescan:
    c.scanDisks()
    c.lastScan = now
  let dt = if c.prevNs != 0: float64(now - c.prevNs) / 1e9 else: 0.0
  c.shared.dtS = dt
  c.sampleCpu(s)
  c.mark(0, pt)
  if not c.hasLastLoad or now - c.lastLoad >= loadNs:
    let ldt = if c.hasLastLoad: float64(now - c.lastLoad) / 1e9 else: 0.0
    c.lastLoad = now
    c.hasLastLoad = true
    c.sampleProcs(s, ldt)
  if c.hasLoad:
    s.setF(c.id.load1, 100, c.load[0])
    s.setF(c.id.load5, 100, c.load[1])
    s.setF(c.id.load15, 100, c.load[2])
  c.mark(1, pt)
  c.sampleMem(s)
  c.mark(2, pt)
  c.sampleDisks(s, dt)
  c.sampleNets(s, dt, rescan or c.prevNs == 0)
  c.mark(3, pt)
  if not c.hasMedium or now - c.lastMedium >= mediumNs:
    c.lastMedium = now
    c.hasMedium = true
    (c.hasMhz, c.mhzLast) = cpuMhz(max(c.ncores, 1))
  if c.hasMhz: s.setF(c.id.mhz, 1, c.mhzLast)
  c.sampleBattery(s)
  c.fs.sample(c.reg, s, now)
  c.mark(4, pt)
  c.prevNs = now

proc info*(c: Collector, outp: var string) =
  outp.add "os=windows\n"
  c.fs.info(outp)
  outp.add "cpu=" & c.cpuName & "\ncores=" & $c.ncores & "\nboot=" & $c.boot & "\n"
  let addrs = winIpv4Addrs()
  for n in c.nets:
    if not n.seen: continue
    outp.add "if." & n.name & "=" & n.kind & "\n"
    for (idx, ip) in addrs:
      if idx == n.index:
        outp.add "addr." & n.name & "=" & ip & "\n"
        break

proc profileReport*(c: Collector, n: int): string =
  if n <= 0: return ""
  for i, name in profNames:
    result.add "  " & name & ": " & $(c.profNs[i] div uint64(n) div 1000) & " us/sample\n"
