## macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses; a port
## of collect_macos.zig.
##
## - CPU: host_processor_info ticks per core; E/P cluster averages.
## - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
##   compressed), vm.swapusage, swap in/out and page-in rates.
## - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
##   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
## - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
## - Power and GPU: IOReport "Energy Model" (CPU/GPU/ANE/DRAM energy) and
##   "GPU Stats" residency, as macmon does; SMC PSTR (whole system) and
##   PDBR/PBwo (display), with the battery's SystemLoad as the per-sample
##   fallback for PSTR.
## - Temperatures: IOHIDEventSystem sensors (no SMC, no sudo), every 10 s.
## - Thermal pressure via notify(3); battery percent and AC state.
##
## Every CoreFoundation / IOKit object created here is released by `close`
## (the Zig version leaks the IOReport subscription, the channel dicts, the
## HID client and a few CFStrings).

import std/[math, posix, strutils]
import sys, series, darwin, fs, parse

const
  maxCores = 64
  maxNets = 8
  maxDisks = 4
  maxTemps = 16
  iorEveryNs = 3900'u64 * 1_000_000'u64
  profNames* = ["scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"]

type
  Shared* = object
    ## Per-sample values the job tracker attributes energy from.
    dtS*, busyUs*: float64
    pkgW*: float64                ## NaN = none
    gpuW*: array[8, float64]      ## NaN = none

  TempKind* = enum tkCpu, tkGpu, tkSsd, tkBatt, tkNone

  Net = object
    name, kind: string
    index: uint32
    rx, tx, rxt, txt: int
    havePrev, seen: bool
    prev: array[2, uint64]

  Disk = object
    obj: IoObject
    name: string
    r, w, u: int
    havePrev: bool
    prev: array[3, uint64]

  Temp = object
    svc: pointer
    kind: TempKind

  Key = enum
    kStats, kBytesR, kBytesW, kTimeR, kTimeW, kBsd, kTelemetry, kSysLoad, kCurCap, kMaxCap,
    kExt, kChannels, kProduct, kProtoChars, kPhysIc, kPerf, kGin, kGalloc

  Ids = object
    cpu, usr, sys, nice, cpuE, cpuP, load1, load5, load15: int
    mtotal, mavail, mused, mcache, mapp, mwired, mcomp, mfree: int
    swtotal, swused, swin, swout, majflt, procs: int
    ag: array[3, int]
    pCpu, pGpu, pAne, pDram, pSys, pDisp, gmem, gmemt, gpuU: int
    t: array[4, int]
    batt, ac, thermal: int

  Collector* = ref object
    shared*: Shared
    reg: Registry
    host: MachPort
    page, memTotal: uint64
    ncores, nE: int
    cpuName: string
    fs: Fs
    smc: Smc
    haveSmcSys, haveSmcDisp, sysFromSmc: bool
    smcSys, smcDisp: SmcInfo
    smcDispKey: uint32
    agx, batt: IoObject
    k: array[Key, CFTypeRef]
    prev: array[maxCores, array[4, uint32]]
    havePrev: bool
    prevVm: VmStats64
    havePrevVm: bool
    prevNs: uint64
    nets: seq[Net]
    disks: seq[Disk]
    rtbuf: string
    lastScan, lastSlow, lastProcs: uint64
    # IOReport
    haveIor: bool
    ior: IOReport
    iorSub: CFTypeRef
    iorChans, iorSubbed, iorPrev: CFTypeRef
    iorPrevNs: uint64
    powerLast: array[5, float64]   ## cpu gpu ane dram W, gpu util % (NaN = none)
    powerIds: array[5, int]
    # temperatures
    haveHid: bool
    hid: Hid
    hidClient: pointer
    hidServices: CFTypeRef
    temps: seq[Temp]
    tempLast: array[4, float64]    ## NaN = none
    thermalToken: cint
    haveThermal: bool
    id: Ids
    coreIds: array[maxCores, int]
    profNs: array[profNames.len, uint64]
    closed: bool

var profileEnabled*: bool
  ## Interface parity with the Linux collector: on macOS the per-phase CPU
  ## times are always accumulated (as in Zig), so this changes nothing.

const keyNames: array[Key, string] = ["Statistics", "Bytes (Read)", "Bytes (Write)",
  "Total Time (Read)", "Total Time (Write)", "BSD Name", "PowerTelemetryData", "SystemLoad",
  "CurrentCapacity", "MaxCapacity", "ExternalConnected", "IOReportChannels", "Product",
  "Protocol Characteristics", "Physical Interconnect", "PerformanceStatistics",
  "In use system memory", "Alloc system memory"]

proc clock_gettime_thread(): uint64 =
  var ts: Timespec
  discard clock_gettime(CLOCK_THREAD_CPUTIME_ID, ts)
  uint64(ts.tv_sec) * 1_000_000_000'u64 + uint64(ts.tv_nsec)

proc mark(c: Collector, slot: int, t: var uint64) =
  let n = clock_gettime_thread()
  c.profNs[slot] = c.profNs[slot] + (n - t)
  t = n

proc satSubU(a, b: uint64): uint64 {.inline.} = (if a > b: a - b else: 0)

# ---------------------------------------------------------------- pure helpers

proc classifyTemp*(name: string): TempKind =
  ## Sensor product name -> kind, for Apple Silicon generations seen so far:
  ## M1/M1 Pro "PMU tdie*" (CPU die) and "PMU TP*g" (GPU); M2+ "pACC/eACC MTR
  ## Temp Sensor*" and "GPU MTR Temp Sensor*"; "NAND CH0 temp"; "gas gauge battery".
  if name.startsWith("PMU tdie") or name.contains("ACC MTR Temp"): return tkCpu
  if name.startsWith("GPU MTR Temp"): return tkGpu
  if name.startsWith("PMU TP") and name.len > 6 and name[^1] == 'g': return tkGpu
  if name.startsWith("NAND"): return tkSsd
  if name == "gas gauge battery": return tkBatt
  tkNone

proc wantChannel*(name: string): bool =
  ## IOReport channels the collector subscribes to.
  if name.contains("DTL"): return false
  name == "CPU Energy" or name == "GPU Energy" or name == "GPUPH" or name.startsWith("ANE") or
    name.startsWith("DRAM") or name == "GPU0"

proc energyJ*(v: float64, unit: string): float64 =
  case unit
  of "mJ": v / 1e3
  of "uJ": v / 1e6
  of "nJ": v / 1e9
  else: v / 1e3

proc netKind*(name, tsName: string, wifi, ether: openArray[string]): string =
  ## Interface kind: "tailscale", "wifi", "ether" or "" (not tracked).
  if tsName.len > 0 and name == tsName: return "tailscale"
  for w in wifi:
    if w == name: return "wifi"
  for w in ether:
    if w == name: return "ether"
  ""

proc isTailscaleAddr*(ifname: string, a: openArray[uint8]): bool =
  ## utun with an IPv4 address in 100.64.0.0/10.
  a.len >= 2 and ifname.startsWith("utun") and a[0] == 100 and (a[1] and 0xc0) == 64

type RtEntry* = object
  index*, flags*: uint32
  ibytes*, obytes*: uint64

proc rtNext*(buf: openArray[char], pos: var int, e: var RtEntry): bool =
  ## Walk sysctl NET_RT_IFLIST2 RTM_IFINFO2 messages (struct if_msghdr2 with
  ## struct if_data64 at offset 32: ibytes at +64, obytes at +72).
  while pos + 4 <= buf.len:
    let at = pos
    let mlen = int(rdLe16(buf, at))
    if mlen < 4 or mlen > buf.len - at: return false
    pos += mlen
    if uint8(buf[at + 3]) != 0x12 or mlen < 32 + 80: continue   # RTM_IFINFO2
    e.flags = rdLe32(buf, at + 8)
    e.index = uint32(rdLe16(buf, at + 12))
    e.ibytes = rdLe64(buf, at + 32 + 64)
    e.obytes = rdLe64(buf, at + 32 + 72)
    return true
  false

# ---------------------------------------------------------------- setup

proc initIOReport(c: Collector) =
  var r: IOReport
  if not r.load(): return
  const groups = [("Energy Model", ""), ("GPU Stats", "GPU Performance States")]
  var all: CFTypeRef = nil
  for g in groups:
    var g0 = cfstr(g[0])
    var g1: CFTypeRef = (if g[1].len > 0: cfstr(g[1]) else: nil)
    var ch = r.copyChannelsInGroup(g0, g1, 0, 0, 0)
    release(g0)
    release(g1)
    if ch == nil: continue
    if all == nil: all = CFDictionaryCreateMutableCopy(nil, CFDictionaryGetCount(ch), ch)
    else: r.mergeChannels(all, ch, nil)
    release(ch)
  if all == nil: return
  # Subscribe only to the channels we read: sampling cost scales with the
  # channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
  var ch = CFDictionaryCreateMutableCopy(nil, 0, all)
  let arr = CFDictionaryGetValue(all, c.k[kChannels])
  if ch != nil and arr != nil and CFGetTypeID(arr) == CFArrayGetTypeID():
    var keep = CFArrayCreateMutable(nil, 0, addr kCFTypeArrayCallBacks)
    if keep != nil:
      for i in 0 ..< CFArrayGetCount(arr):
        let it = CFArrayGetValueAtIndex(arr, i)
        if it != nil and wantChannel(cfToStr(r.channelGetChannelName(it), 64)):
          CFArrayAppendValue(keep, it)
      CFDictionarySetValue(ch, c.k[kChannels], keep)
      release(keep)
  release(all)
  if ch == nil: return
  var subbed: CFTypeRef = nil
  let sub = r.createSubscription(nil, ch, addr subbed, 0, nil)
  if sub == nil:
    release(ch)
    release(subbed)
    return
  c.ior = r
  c.haveIor = true
  c.iorSub = sub
  c.iorChans = ch
  c.iorSubbed = subbed

proc initTemps(c: Collector) =
  var h: Hid
  if not h.load(): return
  var cl = h.clientCreate(nil)
  if cl == nil: return
  var match = CFDictionaryCreateMutable(nil, 0, addr kCFTypeDictionaryKeyCallBacks,
                                        addr kCFTypeDictionaryValueCallBacks)
  if match != nil:
    var page = 0xff00'i32
    var usage = 5'i32
    var np = CFNumberCreate(nil, kCFNumberSInt32Type, addr page)
    var nu = CFNumberCreate(nil, kCFNumberSInt32Type, addr usage)
    var kp = cfstr("PrimaryUsagePage")
    var ku = cfstr("PrimaryUsage")
    if np != nil and nu != nil and kp != nil and ku != nil:
      CFDictionarySetValue(match, kp, np)
      CFDictionarySetValue(match, ku, nu)
      discard h.setMatching(cl, match)
    release(kp); release(ku); release(np); release(nu); release(match)
  let svcs = h.copyServices(cl)
  if svcs == nil:
    release(cl)
    return
  c.hid = h
  c.haveHid = true
  c.hidClient = cl
  c.hidServices = svcs
  # Keep a handful of sensors per kind: reading each one is an IPC.
  var per: array[4, int]
  for i in 0 ..< CFArrayGetCount(svcs):
    let s = CFArrayGetValueAtIndex(svcs, i)
    if s == nil: continue
    var p = h.serviceCopyProperty(s, c.k[kProduct])
    if p == nil: continue
    let kind = classifyTemp(cfToStr(p, 96))
    release(p)
    if kind == tkNone: continue
    let cap = (case kind
               of tkCpu: 6
               of tkGpu: 4
               else: 1)
    if per[ord(kind)] >= cap or c.temps.len == maxTemps: continue
    inc per[ord(kind)]
    c.temps.add Temp(svc: s, kind: kind)

proc initSmc(c: Collector) =
  ## SMC power keys (as macmon reads them): PSTR = whole-system power,
  ## PDBR (M1-M4) or PBwo (M5) = built-in display backlight. Both are
  ## instantaneous watts, read every sample.
  var sm = smcOpen()
  if sm.conn == 0: return
  c.haveSmcSys = sm.keyInfo(fourcc("PSTR"), c.smcSys)
  for k in ["PDBR", "PBwo"]:
    if sm.keyInfo(fourcc(k), c.smcDisp):
      c.smcDispKey = fourcc(k)
      c.haveSmcDisp = true
      break
  if not c.haveSmcSys and not c.haveSmcDisp:
    sm.close()
    return
  c.smc = sm

proc rtFetch(c: Collector): int =
  ## Fill the interface list (NET_RT_IFLIST2), growing the buffer to what
  ## sysctl says it needs; returns its length or 0.
  var mib = [4.cint, 17, 0, 0, 6, 0]   # CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0
  var need: csize_t = 0
  if sysctl(addr mib[0], 6, nil, addr need, nil, 0) == 0 and int(need) > c.rtbuf.len:
    c.rtbuf.setLen(int(need) + int(need) div 4)
  var len = csize_t(c.rtbuf.len)
  if sysctl(addr mib[0], 6, addr c.rtbuf[0], addr len, nil, 0) != 0: return 0
  min(int(len), c.rtbuf.len)

proc scanNets(c: Collector) =
  # interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
  var wifi, ether: seq[string]
  var sc: SC
  if sc.load():
    var all = sc.copyAll()
    if all != nil:
      for i in 0 ..< CFArrayGetCount(all):
        let ifc = CFArrayGetValueAtIndex(all, i)
        if ifc == nil: continue
        let bsd = cfToStr(sc.getBSDName(ifc), 32)
        let ty = cfToStr(sc.getType(ifc), 32)
        if bsd.len == 0: continue
        if ty == "IEEE80211" and wifi.len < 8: wifi.add bsd
        elif ty == "Ethernet" and ether.len < 8: ether.add bsd
      release(all)
  # Tailscale: utun with an IPv4 address in 100.64.0.0/10
  var tsName = ""
  var head: ptr Ifaddrs
  if getifaddrs(addr head) == 0:
    var it = head
    while it != nil:
      if it.ifa_addr != nil and it.ifa_addr.sa_family == TSa_Family(posix.AF_INET):
        let a = cast[ptr array[4, uint8]](addr cast[ptr Sockaddr_in](it.ifa_addr).sin_addr)
        let nm = $it.ifa_name
        if isTailscaleAddr(nm, a[]): tsName = nm
      it = it.ifa_next
    freeifaddrs(head)
  for n in c.nets.mitems: n.seen = false
  let len = c.rtFetch()
  var pos = 0
  var e: RtEntry
  while len > 0 and rtNext(c.rtbuf.toOpenArray(0, len - 1), pos, e):
    var nb: array[32, char]
    if if_indextoname(e.index, cast[cstring](addr nb[0])) == nil: continue
    let name = $cast[cstring](addr nb[0])
    let kind = netKind(name, tsName, wifi, ether)
    if kind.len == 0: continue
    # only interfaces that are up and have carried traffic
    if (e.flags and 1) == 0 or (e.ibytes == 0 and e.obytes == 0): continue
    var found = -1
    for i, n in c.nets:
      if n.name == name: found = i
    if found >= 0:
      c.nets[found].seen = true
      c.nets[found].index = e.index
      continue
    if c.nets.len == maxNets: continue
    c.nets.add Net(name: name, kind: kind, index: e.index, seen: true,
                   rx: c.reg.add("n." & name & ".rx", 1), tx: c.reg.add("n." & name & ".tx", 1),
                   rxt: c.reg.add("n." & name & ".rxtot", 1), txt: c.reg.add("n." & name & ".txtot", 1))

proc diskStats(c: Collector, obj: IoObject, outp: var array[3, uint64]): bool =
  var p = IORegistryEntryCreateCFProperty(obj, c.k[kStats], nil, 0)
  if p == nil: return false
  defer: release(p)
  if CFGetTypeID(p) != CFDictionaryGetTypeID(): return false
  var v: array[4, uint64]
  for i, key in [kBytesR, kBytesW, kTimeR, kTimeW]:
    var x: int64
    v[i] = (if dictI64(p, c.k[key], x) and x > 0: uint64(x) else: 0)
  outp = [v[0], v[1], satAddU(v[2], v[3])]
  true

proc isVirtual(c: Collector, obj: IoObject): bool =
  var pc = IORegistryEntrySearchCFProperty(obj, "IOService", c.k[kProtoChars], nil,
                                           kIORegistryIterateRecursively or kIORegistryIterateParents)
  if pc == nil: return false
  defer: release(pc)
  if CFGetTypeID(pc) != CFDictionaryGetTypeID(): return false
  cfToStr(CFDictionaryGetValue(pc, c.k[kPhysIc]), 64) == "Virtual Interface"

proc scanDisks(c: Collector) =
  var iter: IoObject = 0
  if IOServiceGetMatchingServices(0, IOServiceMatching("IOBlockStorageDriver"), addr iter) != 0: return
  defer: discard IOObjectRelease(iter)
  while true:
    let obj = IOIteratorNext(iter)
    if obj == 0: break
    var child: IoObject = 0
    var nm = ""
    if IORegistryEntryGetChildEntry(obj, "IOService", addr child) == 0:
      var p = IORegistryEntryCreateCFProperty(child, c.k[kBsd], nil, 0)
      if p != nil:
        nm = cfToStr(p, 32)
        release(p)
      discard IOObjectRelease(child)
    # physical disks only: skip disk images ("Virtual Interface") and idle readers
    var st: array[3, uint64]
    if nm.len == 0 or c.disks.len == maxDisks or c.isVirtual(obj) or not c.diskStats(obj, st) or
        satAddU(st[0], st[1]) == 0:
      discard IOObjectRelease(obj)
      continue
    c.disks.add Disk(obj: obj, name: nm, r: c.reg.add("d." & nm & ".r", 1),
                     w: c.reg.add("d." & nm & ".w", 1), u: c.reg.add("d." & nm & ".u", 1))

proc scan(c: Collector) =
  ## Discover interfaces and disks (startup and every 60 s).
  c.scanNets()
  if c.disks.len == 0: c.scanDisks()

proc newCollector*(reg: Registry): Collector =
  let c = Collector(reg: reg, host: mach_host_self(), fs: newFs())
  for k in Key: c.k[k] = cfstr(keyNames[k])
  c.rtbuf = newString(64 * 1024)
  for v in c.powerLast.mitems: v = NaN
  for v in c.tempLast.mitems: v = NaN
  if not sysctlU64("hw.pagesize", c.page): c.page = 16384
  if not sysctlU64("hw.memsize", c.memTotal): c.memTotal = 0
  var v: uint64
  c.ncores = (if sysctlU64("hw.ncpu", v): int(min(v, maxCores)) else: 1)
  if c.ncores < 1: c.ncores = 1
  # On Apple Silicon the efficiency cores come first.
  if sysctlU64("hw.nperflevels", v) and v > 1 and sysctlU64("hw.perflevel1.logicalcpu", v):
    c.nE = int(min(v, uint64(c.ncores)))
  c.cpuName = utf8Prefix(sysctlStr("machdep.cpu.brand_string"), 32)   # Zig Name: 32 bytes
  if c.cpuName.len == 0: c.cpuName = "Mac"
  template a(name: string, scale: uint32): int = reg.add(name, scale)
  c.id = Ids(cpu: a("cpu", 10), usr: a("cpu.usr", 1), sys: a("cpu.sys", 1), nice: a("cpu.nice", 1),
    cpuE: a("cpu.e", 1), cpuP: a("cpu.p", 1),
    load1: a("load1", 100), load5: a("load5", 100), load15: a("load15", 100),
    mtotal: a("mem.total", 1), mavail: a("mem.avail", 1), mused: a("mem.used", 1),
    mcache: a("mem.cache", 1), mapp: a("mem.app", 1), mwired: a("mem.wired", 1),
    mcomp: a("mem.comp", 1), mfree: a("mem.free", 1),
    swtotal: a("swap.total", 1), swused: a("swap.used", 1), swin: a("swap.in", 1),
    swout: a("swap.out", 1), majflt: a("majflt", 1), procs: a("procs", 1),
    ag: [a("ag.claude", 1), a("ag.codex", 1), a("ag.node", 1)],
    pCpu: a("p.cpu", 10), pGpu: a("p.gpu", 10), pAne: a("p.ane", 10), pDram: a("p.dram", 10),
    pSys: a("p.sys", 10), pDisp: a("p.display", 10),
    gmem: a("m0.mem", 1), gmemt: a("m0.memt", 1), gpuU: a("m0.u", 1),
    t: [a("t.cpu", 1), a("m0.t", 1), a("t.ssd", 1), a("t.batt", 1)],
    batt: a("batt", 1), ac: a("ac", 1), thermal: a("thermal", 1))
  for i in 0 ..< c.ncores: c.coreIds[i] = reg.add("c." & $i, 1)
  c.powerIds = [c.id.pCpu, c.id.pGpu, c.id.pAne, c.id.pDram, c.id.gpuU]
  c.initIOReport()
  c.initTemps()
  c.batt = IOServiceGetMatchingService(0, IOServiceMatching("AppleSmartBattery"))
  c.initSmc()
  c.agx = IOServiceGetMatchingService(0, IOServiceMatching("AGXAccelerator"))
  var tok: cint
  if notify_register_check("com.apple.system.thermalpressurelevel", addr tok) == 0:
    c.thermalToken = tok
    c.haveThermal = true
  c.scan()
  # init just scanned: the first sample need not scan again
  c.lastScan = monoNs()
  c

proc close*(c: Collector) =
  ## Release every OS resource (idempotent).
  if c == nil or c.closed: return
  c.closed = true
  for dk in c.disks: discard IOObjectRelease(dk.obj)
  c.disks.setLen(0)
  if c.batt != 0: discard IOObjectRelease(c.batt)
  if c.agx != 0: discard IOObjectRelease(c.agx)
  c.batt = 0
  c.agx = 0
  c.smc.close()
  release(c.iorPrev)
  release(c.iorSub)
  release(c.iorChans)
  release(c.iorSubbed)
  c.haveIor = false
  c.temps.setLen(0)   # the services belong to hidServices
  release(c.hidServices)
  release(c.hidClient)
  c.haveHid = false
  if c.haveThermal:
    discard notify_cancel(c.thermalToken)
    c.haveThermal = false
  for k in Key: release(c.k[k])

# ---------------------------------------------------------------- sampling

proc sampleCpu(c: Collector, s: var Sample) =
  var ncpu: Natural32 = 0
  var info: ptr UncheckedArray[cint] = nil
  var cnt: cuint = 0
  if host_processor_info(c.host, PROCESSOR_CPU_LOAD_INFO, addr ncpu, addr info, addr cnt) != 0 or info == nil:
    return
  var n = min(int(ncpu), c.ncores)
  if int(cnt) < n * 4: n = int(cnt) div 4
  var cur: array[maxCores, array[4, uint32]]
  # CPU_STATE_USER 0, SYSTEM 1, IDLE 2, NICE 3
  for i in 0 ..< n:
    for k in 0 ..< 4: cur[i][k] = cast[uint32](info[i * 4 + k])
  discard vm_deallocate(mach_task_self(), cast[uint](info), uint(cnt) * uint(sizeof(cint)))
  if c.havePrev:
    var tot: array[4, uint64]
    var grp: array[2, array[2, float64]]   # [e/p][busy,total]
    for i in 0 ..< n:
      var dl: array[4, uint64]
      var all = 0'u64
      for k in 0 ..< 4:
        dl[k] = uint64(cur[i][k] - c.prev[i][k])   # u32 counters wrap
        tot[k] += dl[k]
        all += dl[k]
      if all == 0: continue
      let busy = all - dl[2]
      s.setF(c.coreIds[i], 1, 100 * float64(busy) / float64(all))
      let g = (if i < c.nE: 0 else: 1)
      grp[g][0] += float64(busy)
      grp[g][1] += float64(all)
    let all = tot[0] + tot[1] + tot[2] + tot[3]
    if all > 0:
      let f = 100 / float64(all)
      s.setF(c.id.cpu, 10, float64(all - tot[2]) * f)
      s.setF(c.id.usr, 1, float64(tot[0]) * f)
      s.setF(c.id.sys, 1, float64(tot[1]) * f)
      s.setF(c.id.nice, 1, float64(tot[3]) * f)
      # ticks are 1/100 s
      c.shared.busyUs = float64(all - tot[2]) * 10000
    if c.nE > 0 and grp[0][1] > 0: s.setF(c.id.cpuE, 1, 100 * grp[0][0] / grp[0][1])
    if c.nE > 0 and grp[1][1] > 0: s.setF(c.id.cpuP, 1, 100 * grp[1][0] / grp[1][1])
  for i in 0 ..< n: c.prev[i] = cur[i]
  c.havePrev = true

proc mib(v: uint64): int64 {.inline.} = int64(v shr 20)

proc sampleMem(c: Collector, s: var Sample, dt: float64) =
  var vm: VmStats64
  var cnt = cuint(sizeof(VmStats64) div sizeof(cint))
  if host_statistics64(c.host, HOST_VM_INFO64, addr vm, addr cnt) == 0:
    let pg = c.page
    let app = satSubU(vm.internalPageCount, vm.purgeableCount) * pg
    let wired = uint64(vm.wireCount) * pg
    let compressed = uint64(vm.compressorPageCount) * pg
    let used = app + wired + compressed
    let cache = (uint64(vm.externalPageCount) + vm.purgeableCount) * pg
    s.set(c.id.mtotal, mib(c.memTotal))
    s.set(c.id.mused, mib(used))
    s.set(c.id.mavail, mib(satSubU(c.memTotal, used)))
    s.set(c.id.mcache, mib(cache))
    s.set(c.id.mapp, mib(app))
    s.set(c.id.mwired, mib(wired))
    s.set(c.id.mcomp, mib(compressed))
    s.set(c.id.mfree, mib((uint64(vm.freeCount) + vm.speculativeCount) * pg))
    if c.havePrevVm and dt > 0:
      let p = c.prevVm
      s.setF(c.id.swin, 1, sig(float64(satSubU(vm.swapins, p.swapins)) / dt, 2))
      s.setF(c.id.swout, 1, sig(float64(satSubU(vm.swapouts, p.swapouts)) / dt, 2))
      s.setF(c.id.majflt, 1, sig(float64(satSubU(vm.pageins, p.pageins)) / dt, 2))
    c.prevVm = vm
    c.havePrevVm = true
  var xs: XswUsage
  var len = csize_t(sizeof(XswUsage))
  if sysctlbyname("vm.swapusage", addr xs, addr len, nil, 0) == 0:
    s.set(c.id.swtotal, mib(xs.total))
    s.set(c.id.swused, mib(xs.used))

proc sampleNet(c: Collector, s: var Sample, dt: float64) =
  if c.nets.len == 0: return
  let len = c.rtFetch()
  var pos = 0
  var e: RtEntry
  while len > 0 and rtNext(c.rtbuf.toOpenArray(0, len - 1), pos, e):
    for n in c.nets.mitems:
      if n.index != e.index or not n.seen: continue
      if n.havePrev and dt > 0 and e.ibytes >= n.prev[0] and e.obytes >= n.prev[1]:
        s.setF(n.rx, 1, sig(float64(e.ibytes - n.prev[0]) / 1024 / dt, 2))
        s.setF(n.tx, 1, sig(float64(e.obytes - n.prev[1]) / 1024 / dt, 2))
      n.prev = [e.ibytes, e.obytes]
      n.havePrev = true
      s.set(n.rxt, mib(e.ibytes))
      s.set(n.txt, mib(e.obytes))

proc sampleDisk(c: Collector, s: var Sample, dt: float64) =
  for dk in c.disks.mitems:
    var cur: array[3, uint64]
    if not c.diskStats(dk.obj, cur): continue
    if dk.havePrev and dt > 0:
      s.setF(dk.r, 1, sig(float64(satSubU(cur[0], dk.prev[0])) / 1024 / dt, 2))
      s.setF(dk.w, 1, sig(float64(satSubU(cur[1], dk.prev[1])) / 1024 / dt, 2))
      s.setF(dk.u, 1, min(100.0, float64(satSubU(cur[2], dk.prev[2])) / 1e7 / dt))
    dk.prev = cur
    dk.havePrev = true

proc samplePower(c: Collector, nowNs: uint64) =
  if not c.haveIor: return
  let r = addr c.ior
  let cur = r.createSamples(c.iorSub, c.iorChans, nil)
  if cur == nil: return
  var prev = c.iorPrev
  let prevNs = c.iorPrevNs
  c.iorPrev = cur
  c.iorPrevNs = nowNs
  if prev == nil: return
  let dt = float64(nowNs - prevNs) / 1e9
  var delta: CFTypeRef = (if dt > 0: r.createSamplesDelta(prev, cur, nil) else: nil)
  release(prev)
  if delta == nil: return
  defer: release(delta)
  let arr = CFDictionaryGetValue(delta, c.k[kChannels])
  if arr == nil or CFGetTypeID(arr) != CFArrayGetTypeID(): return
  var cpuJ, gpuJ, aneJ, dramJ, gpuBusy, gpuAll, gpu0J: float64
  var haveGpuEnergy = false
  for i in 0 ..< CFArrayGetCount(arr):
    let it = CFArrayGetValueAtIndex(arr, i)
    if it == nil: continue
    let grp = cfToStr(r.channelGetGroup(it), 32)
    let name = cfToStr(r.channelGetChannelName(it), 64)
    if grp == "Energy Model":
      # skip the per-state "DTL" breakdowns quickly
      if name.contains("DTL"): continue
      let j = energyJ(float64(r.simpleGetIntegerValue(it, 0)), cfToStr(r.channelGetUnitLabel(it), 8))
      if name == "CPU Energy": cpuJ += j
      elif name == "GPU Energy":
        gpuJ += j
        haveGpuEnergy = true
      elif name.startsWith("GPU") and not name.startsWith("GPU SRAM"): gpu0J += j
      elif name.startsWith("ANE"): aneJ += j
      elif name.startsWith("DRAM"): dramJ += j
    elif grp == "GPU Stats" and name == "GPUPH":
      let sc = r.stateGetCount(it)
      var k = 0'i32
      while k < sc:
        let res = float64(r.stateGetResidency(it, k))
        let st = cfToStr(r.stateGetNameForIndex(it, k), 32)
        gpuAll += res
        if st != "OFF" and st != "IDLE" and st != "DOWN": gpuBusy += res
        inc k
  if not haveGpuEnergy: gpuJ = gpu0J
  c.powerLast = [cpuJ / dt, gpuJ / dt, aneJ / dt, dramJ / dt,
                 (if gpuAll > 0: 100 * gpuBusy / gpuAll else: NaN)]

proc sampleSmc(c: Collector, s: var Sample) =
  c.sysFromSmc = false
  if c.smc.conn == 0: return
  var w: float32
  if c.haveSmcSys and c.smc.readFloat(fourcc("PSTR"), c.smcSys, w) and w > 0:
    s.setF(c.id.pSys, 10, float64(w))
    c.sysFromSmc = true
  if c.haveSmcDisp and c.smc.readFloat(c.smcDispKey, c.smcDisp, w) and w >= 0:
    s.setF(c.id.pDisp, 10, float64(w))

proc sampleGpuMem(c: Collector, s: var Sample) =
  ## Unified memory the GPU has in use / has allocated (bytes -> MiB).
  if c.agx == 0: return
  var ps = IORegistryEntryCreateCFProperty(c.agx, c.k[kPerf], nil, 0)
  if ps == nil: return
  defer: release(ps)
  if CFGetTypeID(ps) != CFDictionaryGetTypeID(): return
  var used, alloc: int64
  if not dictI64(ps, c.k[kGin], used) or not dictI64(ps, c.k[kGalloc], alloc): return
  if used < 0 or alloc <= 0: return
  s.set(c.id.gmem, used shr 20)
  s.set(c.id.gmemt, alloc shr 20)

proc battProp(c: Collector, key: CFTypeRef, outp: var int64): bool =
  var p = IORegistryEntryCreateCFProperty(c.batt, key, nil, 0)
  if p == nil: return false
  result = cfToI64(p, outp)
  release(p)

proc sampleBattery(c: Collector, s: var Sample) =
  if c.batt == 0: return
  var t = IORegistryEntryCreateCFProperty(c.batt, c.k[kTelemetry], nil, 0)
  if t != nil:
    var mw: int64
    if CFGetTypeID(t) == CFDictionaryGetTypeID() and not c.sysFromSmc and
        dictI64(t, c.k[kSysLoad], mw) and mw > 0:
      s.setF(c.id.pSys, 10, float64(mw) / 1000)
    release(t)
  var cur, mx, e: int64
  if c.battProp(c.k[kCurCap], cur) and c.battProp(c.k[kMaxCap], mx) and mx > 0:
    s.setF(c.id.batt, 1, 100 * float64(cur) / float64(mx))
  if c.battProp(c.k[kExt], e): s.set(c.id.ac, e)

proc readTemps(c: Collector) =
  if not c.haveHid: return
  var sum, cnt: array[4, float64]
  var mx = [-1000.0, -1000.0, -1000.0, -1000.0]
  for t in c.temps:
    var ev = c.hid.serviceCopyEvent(t.svc, 15, 0, 0)
    if ev == nil: continue
    let v = c.hid.eventGetFloatValue(ev, 15 shl 16)
    release(ev)
    if not (v > 0 and v <= 150): continue
    let k = ord(t.kind)
    sum[k] += v
    cnt[k] += 1
    mx[k] = max(mx[k], v)
  for k in 0 ..< 4:
    # CPU: hottest die sensor (matches what throttling reacts to); others: average
    c.tempLast[k] = (if cnt[k] == 0: NaN elif k == 0: mx[k] else: sum[k] / cnt[k])

var pidBuf: array[8192, cint]

proc scanProcs(c: Collector, s: var Sample) =
  var n = int(proc_listallpids(addr pidBuf[0], cint(sizeof(pidBuf))))
  if n <= 0: return
  n = min(n, pidBuf.len)
  var ag: array[3, int64]
  var nb: array[64, char]
  for i in 0 ..< n:
    let k = int(proc_name(pidBuf[i], addr nb[0], uint32(nb.len)))
    if k <= 0: continue
    let a = agentKind(nb.toOpenArray(0, min(k, nb.len) - 1))
    if a >= 0 and a < 3: inc ag[a]
  s.set(c.id.procs, int64(n))
  for k in 0 ..< 3: s.set(c.id.ag[k], ag[k])

proc sample*(c: Collector, s: var Sample) =
  let now = monoNs()
  let dt = (if c.prevNs > 0: float64(now - c.prevNs) / 1e9 else: 0.0)
  c.prevNs = now
  c.shared = Shared(dtS: dt, pkgW: NaN)
  for v in c.shared.gpuW.mitems: v = NaN
  var pt = clock_gettime_thread()
  if now - c.lastScan > 60_000_000_000'u64:
    c.lastScan = now
    c.scan()
  c.mark(0, pt)
  c.sampleCpu(s)
  var la: array[3, float64]
  if getloadavg(addr la[0], 3) == 3:
    s.setF(c.id.load1, 100, la[0])
    s.setF(c.id.load5, 100, la[1])
    s.setF(c.id.load15, 100, la[2])
  c.mark(1, pt)
  c.sampleMem(s, dt)
  c.mark(2, pt)
  c.sampleNet(s, dt)
  c.mark(3, pt)
  c.sampleDisk(s, dt)
  c.fs.sample(c.reg, s, now)
  c.mark(4, pt)
  # IOReport sampling costs ~4.5 ms of CPU (mostly inside the Energy Model
  # driver), so it runs every 4 s; counters are cumulative, so energy stays
  # exact and the held power is the 4 s average.
  if c.iorPrevNs == 0 or now - c.iorPrevNs >= iorEveryNs: c.samplePower(now)
  for i, v in c.powerLast:
    s.setF(c.powerIds[i], (if i == 4: 1'u32 else: 10'u32), v)   # NaN is skipped
  c.shared.pkgW = c.powerLast[0]
  c.shared.gpuW[0] = c.powerLast[1]
  c.mark(5, pt)
  # SMC first: the battery's SystemLoad is the fallback when PSTR is missing
  # or fails to read this sample
  c.sampleSmc(s)
  c.sampleBattery(s)
  c.sampleGpuMem(s)
  c.mark(6, pt)
  if c.lastSlow == 0 or now - c.lastSlow >= 10_000_000_000'u64:
    c.lastSlow = now
    c.readTemps()
  for i, t in c.tempLast:
    if not t.isNaN: s.set(c.id.t[i], int64(round(t)))
  c.mark(7, pt)
  if c.haveThermal:
    var st: uint64 = 0
    if notify_get_state(c.thermalToken, addr st) == 0: s.set(c.id.thermal, int64(min(st, 100'u64)))
  c.mark(8, pt)
  if c.lastProcs == 0 or now - c.lastProcs >= 30_000_000_000'u64:
    c.lastProcs = now
    c.scanProcs(s)
  c.mark(9, pt)

proc info*(c: Collector, outp: var string) =
  ## Host description for clients (key=value lines; see docs/PROTOCOL.md).
  outp.add "os=macos\n"
  c.fs.info(outp)
  outp.add "cpu=" & c.cpuName & "\ncores=" & $c.ncores & "\n"
  if c.nE > 0: outp.add "cores.e=" & $c.nE & "\n"
  var bt: array[2, int64]   # struct timeval
  var bl = csize_t(sizeof(bt))
  if sysctlbyname("kern.boottime", addr bt[0], addr bl, nil, 0) == 0 and bt[0] > 0:
    outp.add "boot=" & $bt[0] & "\n"
  if c.haveIor: outp.add "gpu.m0=" & c.cpuName & " GPU\n"
  for n in c.nets:
    outp.add "if." & n.name & "=" & n.kind & "\n"
    let a = ipv4Of(n.name)
    if a.len > 0: outp.add "addr." & n.name & "=" & a & "\n"
  if not c.haveIor: outp.add "note.power=IOReport unavailable\n"

proc profileReport*(c: Collector, n: int): string =
  ## bench-sample's per-phase CPU lines. `n` is the number of timed samples;
  ## like Zig, the times also include the untimed first sample, so they are
  ## averaged over n + 1.
  let d = uint64(max(n, 0) + 1)
  for i, name in profNames:
    result.add "  " & name & ": " & $(c.profNs[i] div d div 1000) & " us\n"
