## Linux sampler (port of collect_linux.zig): /proc and /sys through file
## descriptors kept open and re-read with pread, NVML through dlopen, RAPL
## directly or through the vitals-rapl helper. No process is spawned per
## sample. Series names, scales, cadences and info lines match Zig.
##
## Differences from Zig (all safety or correctness fixes, as in the C port):
## files are read whole (Zig truncates /proc/stat etc. at 256 KiB); names are
## kept whole (Zig cuts them at 48 bytes and then never matches them again);
## per-core temperatures read core_id and physical_package_id separately;
## the job tracker's busy-CPU figure is reset when /proc/stat cannot be read;
## counters from files saturate instead of panicking.

import std/[posix, options, math, strutils]
import sys, series, parse, fs, nvml, rapl, sensors

export nvml.maxDevs

const
  nameMax = 255   ## Zig Name: NAME_MAX; longer names are skipped
  maxCores* = 256
  maxItems = 32
  maxCoretemps = 128
  nsPerS = 1_000_000_000'u64
  rescanNs = 60'u64 * nsPerS
  slowNs = 30'u64 * nsPerS
  mediumNs = 5'u64 * nsPerS   ## CPU frequency and per-core temps: some reads cost an IPI per CPU
  slowDevNs = 10'u64 * nsPerS ## NVMe/drive sensors and slow NVML fields
  userHz = 100.0

type
  Shared* = object
    ## Latest whole-machine readings for the job tracker.
    dtS*, busyUs*: float64       ## busyUs: all-CPU busy time during the last interval
    pkgW*: float64               ## NaN = none
    gpuW*: array[maxDevs, float64] ## NaN = none

  DiskState = object
    name: string
    r, w, u: int
    prev: Option[array[3, uint64]]
    seen: bool

  NetState = object
    name, kind: string
    rx, tx, rxt, txt: int
    prev: Option[array[2, uint64]]
    seen: bool

  TempState = object
    name: string
    fd: cint
    id: int
    last: Option[int64]

  AmdState = object
    dev: string
    apu: bool
    busy, vram, gtt, power, metrics, temp: cint
    vramTotal, gttTotal: uint64
    ids: array[10, int]   ## u vram vramt gtt gttt pw cpu soc gfx t

  Ids = object
    cpu, usr, sys, iow, nice, load1, load5, load15, mhz, run, blk, forks: int
    psi: array[6, int]
    mtotal, mavail, mused, mcache, mfree, mwired, mapp: int
    swused, swtotal, swin, swout, majflt, zorig, zmem, arc, archit, pkg, core, procs: int
    ag: array[3, int]

  Collector* = ref object
    reg: Registry
    buf: string
    coresPrev, coresCur: seq[CpuTicks]
    ncores: int
    totalPrev: Option[CpuTicks]
    forksPrev: Option[uint64]
    prevNs: uint64
    fdStat, fdLoad, fdMem, fdVm, fdDisk, fdNet, fdArc: cint
    fdPsi: array[3, cint]
    psiPrev: array[3, array[2, Option[uint64]]]
    vmPrev: Option[VmStat]
    arcPrev: Option[Arc]
    zram: seq[cint]
    disks: seq[DiskState]
    nets: seq[NetState]
    temps: seq[TempState]
    amd: seq[AmdState]
    nv*: Nvml                      ## nil without NVIDIA (the job tracker uses it)
    nvIds: array[maxDevs, array[12, int]]
    nvSlow: array[maxDevs, array[3, Option[float64]]]
    lastSlowDev: uint64
    nvPaged: int
    rapl: Rapl
    lastScan, lastSlow, lastMedium: uint64
    fs: Fs
    cpuName: string
    bootTime: Option[int64]
    freqFds: seq[cint]
    fdCpuinfo: cint
    mhzLast: Option[float64]
    ctFds: seq[cint]
    ctLast: seq[Option[int64]]
    ctOfCpu: array[maxCores, int16]
    ctIds: array[maxCores, int]
    ctScanned: bool
    shared*: Shared
    id: Ids
    coreIds: array[maxCores, int]
    hw: Hwmon                 ## every hwmon reading: the sensors panel, t.board and fan.N
    boardId: int
    fanIds: array[16, int]
    fanItems: array[16, int]
    nfans: int
    battId: int

var profileEnabled* = false
var profNs*: array[12, uint64]
const profNames* = ["temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"]

proc openRead(p: string): cint = posix.open(p.cstring, O_RDONLY or O_CLOEXEC)

proc closeFd(fd: var cint) =
  if fd >= 0: discard posix.close(fd)
  fd = -1

proc toI64(v: uint64): int64 {.inline.} =
  if v > uint64(high(int64)): high(int64) else: int64(v)

proc tempC(milli: int64): int64 {.inline.} = floorDiv64(satAdd(milli, 500), 1000)

proc noneF(): float64 {.inline.} = NaN

# ------------------------------------------------------------ small reads

proc readFd(c: Collector, fd: cint): int =
  ## Whole content of fd (from offset 0) into c.buf (whose length is its
  ## capacity, doubled while a read fills it); bytes read or -1.
  if fd < 0: return -1
  while true:
    let n = preadAll(fd, c.buf)
    if n < 0: return -1
    if n < c.buf.len or c.buf.len >= 64 shl 20: return n
    c.buf.setLen(c.buf.len * 2)

template withFd(c: Collector, fd: cint, body: untyped) =
  ## Runs body with `text` = the file's content when readable.
  block:
    let nRead = c.readFd(fd)
    if nRead >= 0:
      template text: untyped {.inject, used.} = c.buf.toOpenArray(0, nRead - 1)
      body

proc eqName(n: string, a: openArray[char]): bool =
  if n.len != a.len: return false
  for i in 0 ..< n.len:
    if n[i] != a[i]: return false
  true

proc readNum(fd: cint): Option[uint64] =
  if fd < 0: return
  var b = newString(64)
  let n = preadAll(fd, b)
  if n < 0: return
  var v: uint64
  if parseU64(b, trim(b, Span(a: 0, b: n), {' ', '\n'}), v): some(v) else: none(uint64)

proc readSigned(fd: cint): Option[int64] =
  if fd < 0: return
  var b = newString(64)
  let n = preadAll(fd, b)
  if n < 0: return
  var v: int64
  if parseI64(b, Span(a: 0, b: n), v): some(v) else: none(int64)

proc readSmallMax(path: string, cap: int, ok: var bool): string =
  ## sys.readSmall with Zig's buffer size (content beyond `cap` bytes is cut
  ## before trimming, as Zig's fixed buffers do).
  let fd = openRead(path)
  ok = fd >= 0
  if fd < 0: return ""
  var b = newString(cap)
  let n = preadAll(fd, b)
  discard posix.close(fd)
  if n < 0:
    ok = false
    return ""
  b.setLen(n)
  b.strip(chars = {' ', '\t', '\r', '\n'})

proc readlinkStr(path: string, cap = 256): string =
  var b = newString(cap)
  let n = readlink(path.cstring, cstring(b), cap)
  if n <= 0: return ""
  b.setLen(n)
  b

proc baseName(s: string): string =
  let i = s.rfind('/')
  if i >= 0: s[i + 1 .. ^1] else: s

# ------------------------------------------------------------ setup

proc registerFixed(c: Collector) =
  let r = c.reg
  c.id.cpu = r.add("cpu", 10)
  c.id.usr = r.add("cpu.usr", 1)
  c.id.sys = r.add("cpu.sys", 1)
  c.id.iow = r.add("cpu.iow", 1)
  c.id.nice = r.add("cpu.nice", 1)
  c.id.load1 = r.add("load1", 100)
  c.id.load5 = r.add("load5", 100)
  c.id.load15 = r.add("load15", 100)
  c.id.run = r.add("procs.run", 1)
  c.id.blk = r.add("procs.blk", 1)
  c.id.forks = r.add("forks", 1)
  for i, n in ["psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"]:
    c.id.psi[i] = r.add(n, 1)
  c.id.mtotal = r.add("mem.total", 1)
  c.id.mavail = r.add("mem.avail", 1)
  c.id.mused = r.add("mem.used", 1)
  c.id.mcache = r.add("mem.cache", 1)
  c.id.mfree = r.add("mem.free", 1)
  c.id.mwired = r.add("mem.wired", 1)
  c.id.mapp = r.add("mem.app", 1)
  c.id.swused = r.add("swap.used", 1)
  c.id.swtotal = r.add("swap.total", 1)
  c.id.swin = r.add("swap.in", 1)
  c.id.swout = r.add("swap.out", 1)
  c.id.majflt = r.add("majflt", 1)
  c.id.procs = r.add("procs", 1)
  c.id.ag[0] = r.add("ag.claude", 1)
  c.id.ag[1] = r.add("ag.codex", 1)
  c.id.ag[2] = r.add("ag.node", 1)
  if c.fdArc >= 0:
    c.id.arc = r.add("arc.size", 1)
    c.id.archit = r.add("arc.hit", 1)

proc openFreq(c: Collector) =
  for i in 0 ..< maxCores:
    let fd = openRead("/sys/devices/system/cpu/cpu" & $i & "/cpufreq/scaling_cur_freq")
    if fd < 0: break
    c.freqFds.add fd
  if c.freqFds.len == 0:
    c.fdCpuinfo = openRead("/proc/cpuinfo")
    if c.fdCpuinfo < 0: return
  c.id.mhz = c.reg.add("cpu.mhz", 1)

proc readMhz(c: Collector): Option[float64] =
  if c.freqFds.len > 0:
    var sum = 0.0
    var n = 0
    for fd in c.freqFds:
      let v = readNum(fd)
      if v.isNone: continue
      sum += float64(v.get)
      inc n
    return if n > 0: some(sum / float64(n) / 1000) else: none(float64)
  var r = none(float64)
  c.withFd(c.fdCpuinfo):
    r = parseCpuinfoMhz(text)
  r

proc scanCoreTemps(c: Collector, hw: string) =
  ## Map coretemp "Core K" inputs of package P to the logical CPUs whose
  ## topology says (package P, core K). AMD k10temp has no per-core value.
  var pkg = 0'u64
  let target = readlinkStr("/sys/class/hwmon/" & hw & "/device", 128)
  if target.len > 0:
    let base = baseName(target)
    let dot = base.rfind('.')
    if dot >= 0:
      var v: uint64
      pkg = if parseU64(base[dot + 1 .. ^1], v) and v <= uint64(high(uint32)): v else: 0
  var k = 1
  while k < 256:
    var ok: bool
    let label = readSmallMax("/sys/class/hwmon/" & hw & "/temp" & $k & "_label", 32, ok)
    if not ok:
      if k > 2: break
      inc k
      continue
    let core = coreLabel(label)
    if core.isNone:
      inc k
      continue
    if c.ctFds.len == maxCoretemps: return
    let fd = openRead("/sys/class/hwmon/" & hw & "/temp" & $k & "_input")
    if fd < 0:
      inc k
      continue
    let slot = c.ctFds.len
    c.ctFds.add fd
    c.ctLast.add none(int64)
    for cpu in 0 ..< maxCores:
      # core_id and physical_package_id read separately (Zig 783f5bc read
      # both into one buffer; fixed in Zig main)
      let topo = readCpuTopo("/sys/devices/system/cpu", cpu)
      if topo.isNone: break
      if topo.get.core != uint64(core.get) or topo.get.pkg != pkg: continue
      c.ctOfCpu[cpu] = int16(slot)
      c.ctIds[cpu] = c.reg.add("t.c." & $cpu, 1)
    inc k

proc readCpuName(c: Collector) =
  var text: string
  if readFileMax("/proc/stat", 64 shl 20, text): c.bootTime = parseBtime(text)
  if not readFileMax("/proc/cpuinfo", 64 shl 20, text): return
  var it = initTok(text)
  var line: Span
  while nextLine(text, it, line):
    if not startsWith(text, line, "model name"): continue
    let colon = indexOf(text, line, ':')
    if colon < 0: continue
    let sp = trim(text, Span(a: colon + 1, b: line.b), {' '})
    c.cpuName = cleanCpuName(text.toOpenArray(sp.a, sp.b - 1))
    return
  c.cpuName = "CPU"

# ------------------------------------------------------------ discovery

proc findDisk(c: Collector, name: openArray[char]): int =
  for i in 0 ..< c.disks.len:
    if eqName(c.disks[i].name, name): return i
  -1

proc findNet(c: Collector, name: openArray[char]): int =
  for i in 0 ..< c.nets.len:
    if eqName(c.nets[i].name, name): return i
  -1

proc scanDisks(c: Collector) =
  if not dirExists("/sys/block"): return
  for d in c.disks.mitems: d.seen = false
  for name in listDir("/sys/block"):
    var bad = false
    for p in ["loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"]:
      if name.startsWith(p): bad = true
    if bad or name.len > nameMax: continue
    if not pathExists("/sys/block/" & name & "/device"): continue
    var i = c.findDisk(name)
    if i < 0:
      if c.disks.len == maxItems: continue
      c.disks.add DiskState(name: name, r: c.reg.add("d." & name & ".r", 1),
                            w: c.reg.add("d." & name & ".w", 1), u: c.reg.add("d." & name & ".u", 1))
      i = c.disks.high
    c.disks[i].seen = true

proc scanNets(c: Collector) =
  if not dirExists("/sys/class/net"): return
  for n in c.nets.mitems: n.seen = false
  for name in listDir("/sys/class/net"):
    if name.len > nameMax: continue
    var kind: string
    if name.startsWith("tailscale"): kind = "tailscale"
    elif name.startsWith("wg"): kind = "vpn"
    elif pathExists("/sys/class/net/" & name & "/device"):
      let wireless = pathExists("/sys/class/net/" & name & "/wireless") or
                     pathExists("/sys/class/net/" & name & "/phy80211")
      kind = if wireless: "wifi" else: "ether"
    else: continue
    var i = c.findNet(name)
    if i < 0:
      if c.nets.len == maxItems: continue
      c.nets.add NetState(name: name, kind: kind, rx: c.reg.add("n." & name & ".rx", 1),
                          tx: c.reg.add("n." & name & ".tx", 1), rxt: c.reg.add("n." & name & ".rxtot", 1),
                          txt: c.reg.add("n." & name & ".txtot", 1))
      i = c.nets.high
    c.nets[i].seen = true

proc addTemp(c: Collector, name, path: string) =
  if name.len > nameMax: return
  for t in c.temps:
    if t.name == name: return
  if c.temps.len == maxItems: return
  let fd = openRead(path)
  if fd < 0: return
  c.temps.add TempState(name: name, fd: fd, id: c.reg.add("t." & name, 1))

proc scanTemps(c: Collector) =
  var nvmeN = 0
  for hw in listDir("/sys/class/hwmon"):
    var ok: bool
    let name = readSmallMax("/sys/class/hwmon/" & hw & "/name", 64, ok)
    if not ok: continue
    let input = "/sys/class/hwmon/" & hw & "/temp1_input"
    if name == "k10temp" or name == "zenpower":
      c.addTemp("cpu", input)
    elif name == "coretemp":
      c.addTemp("cpu", input)
      if not c.ctScanned: c.scanCoreTemps(hw)
    elif name == "nvme":
      let devName = baseName(readlinkStr("/sys/class/hwmon/" & hw & "/device"))
      let key = if devName.startsWith("nvme"): devName else: "nvme" & $nvmeN
      inc nvmeN
      c.addTemp(key, input)
    elif name == "drivetemp":
      let disks = listDir("/sys/class/hwmon/" & hw & "/device/block")
      if disks.len == 0 or disks[0].len > 48: continue
      c.addTemp(disks[0], input)

proc scanZram(c: Collector) =
  if c.zram.len > 0: return
  for name in listDir("/sys/block"):
    if not name.startsWith("zram") or c.zram.len == 8: continue
    let fd = openRead("/sys/block/" & name & "/mm_stat")
    if fd >= 0: c.zram.add fd
  if c.zram.len > 0:
    c.id.zorig = c.reg.add("zram.orig", 1)
    c.id.zmem = c.reg.add("zram.mem", 1)

proc scanAmd(c: Collector) =
  if c.amd.len > 0: return
  for card in listDir("/sys/class/drm"):
    if not card.startsWith("card") or '-' in card: continue
    if c.amd.len == 4: break
    let dev = "/sys/class/drm/" & card & "/device"
    var ok: bool
    let vendor = readSmallMax(dev & "/vendor", 64, ok)
    if not ok or vendor != "0x1002": continue
    var a = AmdState(dev: dev, busy: -1, vram: -1, gtt: -1, power: -1, metrics: -1, temp: -1)
    a.busy = openRead(dev & "/gpu_busy_percent")
    a.vram = openRead(dev & "/mem_info_vram_used")
    a.gtt = openRead(dev & "/mem_info_gtt_used")
    a.metrics = openRead(dev & "/gpu_metrics")
    var v: uint64
    var s = readSmallMax(dev & "/mem_info_vram_total", 64, ok)
    if ok: a.vramTotal = if parseU64(s, v): v else: 0
    s = readSmallMax(dev & "/mem_info_gtt_total", 64, ok)
    if ok: a.gttTotal = if parseU64(s, v): v else: 0
    a.apu = a.vramTotal <= (2'u64 shl 30)
    # hwmon power + temp
    let hdir = dev & "/hwmon"
    let hs = listDir(hdir)
    if hs.len > 0:
      let h = hdir & "/" & hs[0]
      a.power = openRead(h & "/power1_average")
      if a.power < 0: a.power = openRead(h & "/power1_input")
      a.temp = openRead(h & "/temp1_input")
    let i = c.amd.len
    for k, n in ["u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"]:
      if n.len == 0: continue
      a.ids[k] = c.reg.add("a" & $i & "." & n, if k == 5: 10 else: 1)
    if a.apu:
      # Zig: the APU's package power replaces a<i>.pw (which stays empty)
      a.ids[5] = c.reg.add("p.apu", 10)
      a.ids[6] = c.reg.add("p.apu.cpu", 10)
      a.ids[7] = c.reg.add("p.apu.soc", 10)
      a.ids[8] = c.reg.add("p.apu.gfx", 10)
    c.amd.add a

proc scanSensors(c: Collector) =
  ## Board temperatures and chassis fans become series (t.board, fan.N); a
  ## battery gives batt.w. The rest of hwmon is read only for the panel.
  c.hw.scan()
  c.hw.scanNs = monoNs()
  c.nfans = 0
  for i, it in c.hw.items:
    if it.board and c.boardId < 0: c.boardId = c.reg.add("t.board", 1)
    if it.kind == kFan and it.group == "fans" and c.nfans < c.fanIds.len:
      c.fanIds[c.nfans] = c.reg.add("fan." & $c.nfans, 1)
      c.fanItems[c.nfans] = i
      inc c.nfans
  var b: Battery
  if c.battId < 0 and linuxBattery(b): c.battId = c.reg.add("batt.w", 10)

proc sval(reg: Registry, s: Sample, id: int): float64 =
  ## A sample value in real units, or NaN.
  if id < 0 or id >= reg.count: return NaN
  let v = s.get(id)
  if v == MISSING: return NaN
  float64(v) / float64(reg.get(id).scale)

proc sensorList*(c: Collector, outp: var string, s: Sample) =
  ## Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`).
  c.hw.refreshAll(monoNs())
  c.hw.write(outp)
  if c.rapl.mode != rmNone:
    writeRow(outp, "cpu", "CPU package", "W", sval(c.reg, s, c.id.pkg))
    writeRow(outp, "cpu", "CPU cores", "W", sval(c.reg, s, c.id.core))
  if c.nv != nil:
    for i in 0 ..< c.nv.n:
      let ids = c.nvIds[i]
      let name = c.nv.devName(i)
      template lab(suffix, dflt: string): string =
        (if name.len + suffix.len <= 96: name & suffix else: dflt)
      writeRow(outp, "gpu", lab(" temperature", "GPU temperature"), "C", sval(c.reg, s, ids[6]))
      writeRow(outp, "gpu", lab(" fan", "GPU fan"), "%", sval(c.reg, s, ids[10]), 100)
      writeRow(outp, "gpu", lab(" power", "GPU power"), "W", sval(c.reg, s, ids[4]), sval(c.reg, s, ids[5]))
  for a in c.amd:
    if a.apu:
      writeRow(outp, "power", "APU package", "W", sval(c.reg, s, a.ids[5]))
      writeRow(outp, "power", "APU CPU", "W", sval(c.reg, s, a.ids[6]))
      writeRow(outp, "power", "APU SoC", "W", sval(c.reg, s, a.ids[7]))
      writeRow(outp, "power", "APU GFX", "W", sval(c.reg, s, a.ids[8]))
  var b: Battery
  if linuxBattery(b): b.write(outp)

proc rescan(c: Collector) =
  c.scanDisks()
  c.scanNets()
  c.scanTemps()
  c.ctScanned = true   # coretemp inputs are fixed; map them once
  c.scanZram()
  c.scanAmd()
  c.scanSensors()

proc newCollector*(reg: Registry): Collector =
  let c = Collector(reg: reg, buf: newString(256 * 1024), fdCpuinfo: -1, fs: newFs(), hw: newHwmon(), boardId: -1,
                    battId: -1)
  c.coresPrev = newSeq[CpuTicks](maxCores)
  c.coresCur = newSeq[CpuTicks](maxCores)
  for x in c.ctOfCpu.mitems: x = -1
  c.shared.pkgW = noneF()
  for g in c.shared.gpuW.mitems: g = noneF()
  c.fdStat = openRead("/proc/stat")
  c.fdLoad = openRead("/proc/loadavg")
  c.fdMem = openRead("/proc/meminfo")
  c.fdVm = openRead("/proc/vmstat")
  c.fdDisk = openRead("/proc/diskstats")
  c.fdNet = openRead("/proc/net/dev")
  c.fdPsi[0] = openRead("/proc/pressure/cpu")
  c.fdPsi[1] = openRead("/proc/pressure/memory")
  c.fdPsi[2] = openRead("/proc/pressure/io")
  c.fdArc = openRead("/proc/spl/kstat/zfs/arcstats")
  c.registerFixed()
  c.readCpuName()
  c.openFreq()
  c.nv = nvml.load()
  if c.nv != nil:
    discard c.nv.read(0, true)
    c.nvPaged = pageOutInitMemory()
    const names = ["u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps"]
    const scales = [1'u32, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1]
    for i in 0 ..< c.nv.n:
      for k in 0 ..< names.len: c.nvIds[i][k] = reg.add("g" & $i & "." & names[k], scales[k])
  initRapl(c.rapl)
  if c.rapl.mode != rmNone:
    c.id.pkg = reg.add("p.pkg", 10)
    c.id.core = reg.add("p.core", 10)
  c.rescan()
  c.lastScan = monoNs()
  c

proc close*(c: Collector) =
  ## Release file descriptors and the RAPL helper.
  c.rapl.close()
  c.hw.close()
  for fd in [addr c.fdStat, addr c.fdLoad, addr c.fdMem, addr c.fdVm, addr c.fdDisk, addr c.fdNet,
             addr c.fdArc, addr c.fdCpuinfo, addr c.fdPsi[0], addr c.fdPsi[1], addr c.fdPsi[2]]:
    closeFd(fd[])
  for fd in c.zram.mitems: closeFd(fd)
  for fd in c.freqFds.mitems: closeFd(fd)
  for fd in c.ctFds.mitems: closeFd(fd)
  for t in c.temps.mitems: closeFd(t.fd)
  for a in c.amd.mitems:
    for fd in [addr a.busy, addr a.vram, addr a.gtt, addr a.power, addr a.metrics, addr a.temp]: closeFd(fd[])
  c.zram.setLen(0)
  c.freqFds.setLen(0)
  c.ctFds.setLen(0)
  c.temps.setLen(0)
  c.amd.setLen(0)

# ------------------------------------------------------------ sampling

template mark(slot: int, t0: var uint64) =
  if profileEnabled:
    let t = monoNs()
    profNs[slot] += t - t0
    t0 = t

proc scanProcs(c: Collector, s: var Sample) =
  var total = 0'i64
  var ag = [0'i64, 0, 0]
  let d = opendir("/proc")
  if d == nil: return
  while true:
    let e = readdir(d)
    if e == nil: break
    let p = cast[cstring](addr e.d_name[0])
    if p[0] notin {'0'..'9'}: continue
    inc total
    var ok: bool
    let comm = readSmallMax("/proc/" & $p & "/comm", 32, ok)
    if not ok: continue
    let k = agentKind(comm)
    if k >= 0: inc ag[k]
  discard closedir(d)
  s.set(c.id.procs, total)
  for k in 0 .. 2: s.set(c.id.ag[k], ag[k])

proc subF(a, b: uint64): float64 {.inline.} = float64(subSat(a, b))

proc sample*(c: Collector, s: var Sample) =
  let nowNs = monoNs()
  var pt = nowNs
  if nowNs - c.lastScan >= rescanNs:
    c.rescan()
    c.lastScan = nowNs
  let havePrev = c.prevNs != 0
  let dt = if havePrev: float64(nowNs - c.prevNs) / 1e9 else: 0.0
  c.shared.dtS = dt
  c.shared.busyUs = 0   # Zig keeps a stale figure when /proc/stat fails
  let id = c.id

  # CPU
  c.withFd(c.fdStat):
    let st = parseStat(text, c.coresCur)
    if st.ncores != c.ncores:
      for i in c.ncores ..< st.ncores: c.coreIds[i] = c.reg.add("c." & $i, 1)
    if c.totalPrev.isSome:
      let p = c.totalPrev.get
      var sp: CpuSplit
      if cpuSplit(p, st.total, sp):
        s.setF(id.cpu, 10, sp.busy)
        s.setF(id.usr, 1, sp.usr)
        s.setF(id.sys, 1, sp.sys)
        s.setF(id.iow, 1, sp.iow)
        s.setF(id.nice, 1, sp.nice)
        var busyTicks = 0.0
        for k in 0 ..< 8:
          if k == 3 or k == 4: continue
          busyTicks += subF(st.total[k], p[k])
        c.shared.busyUs = busyTicks * (1e6 / userHz)
    if st.ncores == c.ncores:
      for i in 0 ..< st.ncores:
        var sp: CpuSplit
        if cpuSplit(c.coresPrev[i], c.coresCur[i], sp): s.setF(c.coreIds[i], 1, sp.busy)
    c.totalPrev = some(st.total)
    c.ncores = st.ncores
    swap(c.coresPrev, c.coresCur)
    s.set(id.run, toI64(st.procsRunning))
    s.set(id.blk, toI64(st.procsBlocked))
    if c.forksPrev.isSome and dt > 0:
      s.setF(id.forks, 1, sig(subF(st.forks, c.forksPrev.get) / dt, 2))
    c.forksPrev = some(st.forks)
  c.withFd(c.fdLoad):
    var v: array[3, float64]
    if parseLoad(text, v):
      s.setF(id.load1, 100, v[0])
      s.setF(id.load5, 100, v[1])
      s.setF(id.load15, 100, v[2])
  mark(5, pt)

  # PSI: % of the interval stalled (exact, from the total= counters)
  for k in 0 .. 2:
    c.withFd(c.fdPsi[k]):
      let p = parsePressure(text)
      let cur = [p.someUs, p.fullUs]
      for j in 0 .. 1:
        if cur[j].isSome and c.psiPrev[k][j].isSome and dt > 0:
          s.setF(id.psi[k * 2 + j], 1, min(100.0, subF(cur[j].get, c.psiPrev[k][j].get) / (dt * 1e4)))
        c.psiPrev[k][j] = cur[j]
  mark(6, pt)

  # memory
  var meminfo = none(MemInfo)
  c.withFd(c.fdMem):
    let m = parseMeminfo(text)
    meminfo = some(m)
    template mib(kb: uint64): int64 = int64(addSatU(kb, 512) div 1024)
    s.set(id.mtotal, mib(m.total))
    s.set(id.mavail, mib(m.available))
    s.set(id.mused, mib(subSat(m.total, m.available)))
    s.set(id.mcache, mib(addSatU(addSatU(m.buffers, m.cached), m.sreclaimable)))
    s.set(id.swtotal, mib(m.swapTotal))
    s.set(id.swused, mib(subSat(m.swapTotal, m.swapFree)))
    s.set(id.mfree, mib(m.free))
    s.set(id.mwired, mib(m.wired))
  c.withFd(c.fdVm):
    let v = parseVmstat(text)
    if c.vmPrev.isSome and dt > 0:
      let p = c.vmPrev.get
      s.setF(id.swin, 1, sig(subF(v.pswpin, p.pswpin) / dt, 2))
      s.setF(id.swout, 1, sig(subF(v.pswpout, p.pswpout) / dt, 2))
      s.setF(id.majflt, 1, sig(subF(v.pgmajfault, p.pgmajfault) / dt, 2))
    c.vmPrev = some(v)
  var zramKb = 0'u64
  if c.zram.len > 0:
    var orig, used: uint64
    for fd in c.zram:
      c.withFd(fd):
        var mm: array[3, uint64]
        if parseMmStat(text, mm):
          orig = addSatU(orig, mm[0])
          used = addSatU(used, mm[2])
    s.set(id.zorig, int64(orig shr 20))
    s.set(id.zmem, int64(used shr 20))
    zramKb = used shr 10
  # app = used - wired - compressed (zram), as macOS splits it
  if meminfo.isSome:
    let m = meminfo.get
    s.set(id.mapp, int64(addSatU(subSat(subSat(subSat(m.total, m.available), m.wired), zramKb), 512) div 1024))
  if c.fdArc >= 0:
    c.withFd(c.fdArc):
      let a = parseArcstats(text)
      s.set(id.arc, int64(a.size shr 20))
      if c.arcPrev.isSome:
        let p = c.arcPrev.get
        let h = subSat(a.hits, p.hits)
        let m = subSat(a.misses, p.misses)
        let hm = addSatU(h, m)
        if hm > 0: s.setF(id.archit, 1, 100 * float64(h) / float64(hm))
      c.arcPrev = some(a)
  mark(7, pt)

  # disks
  c.withFd(c.fdDisk):
    var it = initTok(text)
    var d: Disk
    while nextDisk(text, it, d):
      let di = c.findDisk(c.buf.toOpenArray(d.name.a, d.name.b - 1))
      if di < 0 or not c.disks[di].seen: continue
      let ds = addr c.disks[di]
      let cur = [d.rdSectors, d.wrSectors, d.ioMs]
      if ds.prev.isSome and dt > 0:
        let p = ds.prev.get
        s.setF(ds.r, 1, sig(subF(cur[0], p[0]) * 0.5 / dt, 2))
        s.setF(ds.w, 1, sig(subF(cur[1], p[1]) * 0.5 / dt, 2))
        s.setF(ds.u, 1, min(100.0, subF(cur[2], p[2]) / 10 / dt))
      ds.prev = some(cur)
  # network
  c.withFd(c.fdNet):
    var it = initTok(text)
    var n: Net
    while nextNet(text, it, n):
      let ni = c.findNet(c.buf.toOpenArray(n.name.a, n.name.b - 1))
      if ni < 0 or not c.nets[ni].seen: continue
      let ns = addr c.nets[ni]
      if ns.prev.isSome and dt > 0 and n.rx >= ns.prev.get[0] and n.tx >= ns.prev.get[1]:
        s.setF(ns.rx, 1, sig(float64(n.rx - ns.prev.get[0]) / 1024 / dt, 2))
        s.setF(ns.tx, 1, sig(float64(n.tx - ns.prev.get[1]) / 1024 / dt, 2))
      ns.prev = some([n.rx, n.tx])
      s.set(ns.rxt, int64(n.rx shr 20))
      s.set(ns.txt, int64(n.tx shr 20))
  mark(8, pt)

  # temperatures (millidegrees). Only the CPU sensor every sample: NVMe and
  # drive sensors issue device commands (milliseconds of blocking), so they
  # refresh every 10 s.
  let slowTick = nowNs - c.lastSlowDev >= slowDevNs
  for t in c.temps.mitems:
    if slowTick or t.last.isNone or t.name == "cpu":
      let v = readSigned(t.fd)
      if v.isSome: t.last = some(tempC(v.get))
    if t.last.isSome: s.set(t.id, t.last.get)
  if nowNs - c.lastMedium >= mediumNs:
    c.lastMedium = nowNs
    for k in 0 ..< c.ctFds.len:
      let v = readSigned(c.ctFds[k])
      c.ctLast[k] = if v.isSome: some(tempC(v.get)) else: none(int64)
    if c.freqFds.len > 0 or c.fdCpuinfo >= 0: c.mhzLast = c.readMhz()
  if c.ctFds.len > 0:
    for cpu in 0 ..< min(c.ncores, maxCores):
      let slot = c.ctOfCpu[cpu]
      if slot < 0: continue
      if c.ctLast[slot].isSome: s.set(c.ctIds[cpu], c.ctLast[slot].get)
  if c.mhzLast.isSome: s.setF(id.mhz, 1, c.mhzLast.get)
  if slowTick: c.hw.refreshStored()
  if c.boardId >= 0:
    let v = c.hw.boardMax()
    if not v.isNaN: s.set(c.boardId, int64(round(v)))
  for k in 0 ..< c.nfans:
    let v = c.hw.valueAt(c.fanItems[k])
    if not v.isNaN: s.set(c.fanIds[k], int64(round(v)))
  if c.battId >= 0:
    var b: Battery
    if linuxBattery(b) and not b.watts.isNaN: s.setF(c.battId, 10, b.watts)
  mark(0, pt)

  # RAPL
  if c.rapl.mode != rmNone:
    let w = c.rapl.watts(nowNs)
    if w[0].isSome: s.setF(id.pkg, 10, w[0].get)
    if w[1].isSome: s.setF(id.core, 10, w[1].get)
    c.shared.pkgW = w[0].get(noneF())
  mark(1, pt)

  # NVIDIA
  if c.nv != nil:
    for i in 0 ..< c.nv.n:
      var g = c.nv.read(i, slowTick)
      let ids = c.nvIds[i]
      # hold the slow fields between refreshes
      if slowTick:
        c.nvSlow[i] = [g.limitW, (if g.fan.isSome: some(float64(g.fan.get)) else: none(float64)),
                       (if g.pstate.isSome: some(float64(g.pstate.get)) else: none(float64))]
      else:
        g.limitW = c.nvSlow[i][0]
        if c.nvSlow[i][1].isSome: g.fan = some(uint32(c.nvSlow[i][1].get))
        if c.nvSlow[i][2].isSome: g.pstate = some(int32(c.nvSlow[i][2].get))
      if g.util.isSome: s.set(ids[0], int64(g.util.get))
      if g.memUtil.isSome: s.set(ids[1], int64(g.memUtil.get))
      if g.memUsed.isSome: s.set(ids[2], int64(g.memUsed.get shr 20))
      if g.memTotal.isSome: s.set(ids[3], int64(g.memTotal.get shr 20))
      if g.powerW.isSome: s.setF(ids[4], 10, g.powerW.get)
      c.shared.gpuW[i] = g.powerW.get(noneF())
      if g.limitW.isSome: s.setF(ids[5], 1, g.limitW.get)
      if g.temp.isSome: s.set(ids[6], int64(g.temp.get))
      if g.smMhz.isSome: s.set(ids[7], int64(g.smMhz.get))
      if g.memMhz.isSome: s.set(ids[8], int64(g.memMhz.get))
      if g.reasons.isSome: s.set(ids[9], int64(g.reasons.get and 0x7fffffff'u64))
      if g.fan.isSome: s.set(ids[10], int64(g.fan.get))
      if g.pstate.isSome: s.set(ids[11], int64(g.pstate.get))
  mark(2, pt)

  # AMD
  for a in c.amd.mitems:
    var v = readNum(a.busy)
    if v.isSome: s.set(a.ids[0], toI64(v.get))
    v = readNum(a.vram)
    if v.isSome: s.set(a.ids[1], int64(v.get shr 20))
    s.set(a.ids[2], int64(a.vramTotal shr 20))
    v = readNum(a.gtt)
    if v.isSome: s.set(a.ids[3], int64(v.get shr 20))
    s.set(a.ids[4], int64(a.gttTotal shr 20))
    let t = readSigned(a.temp)
    if t.isSome: s.set(a.ids[9], tempC(t.get))
    var pw = none(float64)
    v = readNum(a.power)
    if v.isSome: pw = some(float64(v.get) / 1e6)
    if a.apu and a.metrics >= 0:
      var mb = newString(512)
      let n = preadAll(a.metrics, mb)
      mb.setLen(max(n, 0))
      let sp = parseGpuMetricsV2(mb)
      if sp.isSome:
        let x = sp.get
        if x.socket.isSome: pw = x.socket
        s.setF(a.ids[6], 10, x.cpu)
        if x.gfx.isSome:
          s.setF(a.ids[8], 10, x.gfx.get)
          s.setF(a.ids[7], 10, max(0.0, x.soc - x.gfx.get))
        else:
          s.setF(a.ids[7], 10, x.soc)
    if pw.isSome: s.setF(a.ids[5], 10, pw.get)
  mark(3, pt)

  if slowTick: c.lastSlowDev = nowNs
  c.fs.sample(c.reg, s, nowNs)
  # sparse: process and agent counts
  if nowNs - c.lastSlow >= slowNs:
    c.lastSlow = nowNs
    c.scanProcs(s)
  mark(4, pt)
  c.prevNs = nowNs

proc info*(c: Collector, outp: var string) =
  ## Host description for clients (key=value lines; see docs/PROTOCOL.md).
  outp.add "os=linux\n"
  c.fs.info(outp)
  outp.add "cpu=" & c.cpuName & "\ncores=" & $c.ncores & "\n"
  if c.bootTime.isSome: outp.add "boot=" & $c.bootTime.get & "\n"
  if c.nv != nil:
    for i in 0 ..< c.nv.n: outp.add "gpu.g" & $i & "=" & c.nv.devName(i) & "\n"
  for i, a in c.amd:
    outp.add "gpu.a" & $i & "=" & (if a.apu: "Radeon (integrated)" else: "Radeon") & "\n"
  for n in c.nets:
    outp.add "if." & n.name & "=" & n.kind & "\n"
    let a = ipv4Of(n.name)
    if a.len > 0: outp.add "addr." & n.name & "=" & a & "\n"
  if c.rapl.problem.len > 0 and c.rapl.mode == rmNone: outp.add "note.rapl=" & c.rapl.problem & "\n"
  if c.rapl.mode == rmHelper: outp.add(if c.rapl.legacy: "rapl=helper-legacy\n" else: "rapl=helper\n")
  if c.rapl.mode == rmDirect: outp.add "rapl=direct\n"
  for k in 0 ..< c.nfans:
    let it = c.hw.items[c.fanItems[k]]
    outp.add "fan." & $k & "=" & it.label & "\n"
    if not it.max.isNaN: outp.add "fan." & $k & ".max=" & zfmt(it.max, 0) & "\n"
  outp.add "sensors=1\n"
  if c.nvPaged > 0: outp.add "nvml_paged_kib=" & $(c.nvPaged div 1024) & "\n"

proc profileReport*(c: Collector, n: int): string =
  ## Per-phase lines of `bench-sample` (Zig: "  {s:<9} {d} us").
  let d = uint64(max(n, 1))
  for i, nm in profNames:
    result.add "  " & nm.alignLeft(9) & " " & $(profNs[i] div d div 1000) & " us\n"
