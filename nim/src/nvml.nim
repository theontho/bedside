## NVIDIA Management Library through dlopen("libnvidia-ml.so.1") (port of
## nvml.zig). No process is ever spawned. Every symbol is optional except
## init/count/handle.

import std/[dynlib, options, os, strutils]
import sys

const maxDevs* = 8

type
  Ret = cint
  Dev = pointer

  Utilization* {.bycopy.} = object
    gpu*, memory*: cuint
  Memory* {.bycopy.} = object
    total*, free*, used*: culonglong
  ProcessInfo* {.bycopy.} = object
    ## nvmlProcessInfo_t (v2/v3 layout).
    pid*: cuint
    usedGpuMemory*: culonglong
    gpuInstanceId*, computeInstanceId*: cuint
  ProcessUtil* {.bycopy.} = object
    pid*: cuint
    timestamp*: culonglong
    smUtil*, memUtil*, encUtil*, decUtil*: cuint

  FInit = proc (): Ret {.cdecl, gcsafe.}
  FCount = proc (n: ptr cuint): Ret {.cdecl, gcsafe.}
  FHandle = proc (i: cuint, d: ptr Dev): Ret {.cdecl, gcsafe.}
  FName = proc (d: Dev, buf: ptr char, n: cuint): Ret {.cdecl, gcsafe.}
  FUtil = proc (d: Dev, u: ptr Utilization): Ret {.cdecl, gcsafe.}
  FMem = proc (d: Dev, m: ptr Memory): Ret {.cdecl, gcsafe.}
  FUint = proc (d: Dev, x: ptr cuint): Ret {.cdecl, gcsafe.}
  FTyped = proc (d: Dev, kind: cint, x: ptr cuint): Ret {.cdecl, gcsafe.}
  FU64 = proc (d: Dev, x: ptr culonglong): Ret {.cdecl, gcsafe.}
  FInt = proc (d: Dev, x: ptr cint): Ret {.cdecl, gcsafe.}
  FProcs = proc (d: Dev, n: ptr cuint, p: ptr ProcessInfo): Ret {.cdecl, gcsafe.}
  FPutil = proc (d: Dev, p: ptr ProcessUtil, n: ptr cuint, since: culonglong): Ret {.cdecl, gcsafe.}

  Stats* = object
    util*, memUtil*: Option[uint32]
    memUsed*, memTotal*: Option[uint64]
    powerW*, limitW*: Option[float64]
    temp*, smMhz*, memMhz*: Option[uint32]
    reasons*: Option[uint64]
    fan*: Option[uint32]
    pstate*: Option[int32]

  Nvml* = ref object
    lib: LibHandle
    init: FInit
    count: FCount
    handle: FHandle
    name: FName
    util: FUtil
    mem: FMem
    power, limit, fan: FUint
    temp, clock: FTyped
    reasons: FU64
    pstate: FInt
    compute, graphics: FProcs
    putil: FPutil
    devs: array[maxDevs, Dev]
    names: array[maxDevs, string]
    n*: int
    lastPutilTs: array[maxDevs, uint64]

proc sym[T](lib: LibHandle, name: string): T = cast[T](lib.symAddr(name))

proc strip(s, prefix: string): string = (if s.startsWith(prefix): s[prefix.len .. ^1] else: s)

proc loadDevices(): Nvml

proc load*(): Nvml =
  ## nil when the library or a GPU is missing. As in Zig, a library that
  ## finds no GPU is shut down and unloaded: on a host with NVIDIA's
  ## userspace but no NVIDIA GPU, nvmlInit's ~18 MiB of .bss would otherwise
  ## stay resident for the daemon's lifetime.
  loadDevices()

proc loadDevices(): Nvml =
  # no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
  # first, which stays mapped after dlclose (as Zig)
  if not fileExists("/proc/driver/nvidia/version"): return nil
  let lib = loadLib("libnvidia-ml.so.1")
  if lib == nil: return nil
  var inited = false
  defer:
    if result == nil:
      if inited:
        let shutdown = sym[FInit](lib, "nvmlShutdown")
        if shutdown != nil: discard shutdown()
      unloadLib(lib)
  let nv = Nvml(lib: lib)
  nv.init = sym[FInit](lib, "nvmlInit_v2")
  nv.count = sym[FCount](lib, "nvmlDeviceGetCount_v2")
  nv.handle = sym[FHandle](lib, "nvmlDeviceGetHandleByIndex_v2")
  if nv.init == nil or nv.count == nil or nv.handle == nil: return nil
  nv.name = sym[FName](lib, "nvmlDeviceGetName")
  nv.util = sym[FUtil](lib, "nvmlDeviceGetUtilizationRates")
  nv.mem = sym[FMem](lib, "nvmlDeviceGetMemoryInfo")
  nv.power = sym[FUint](lib, "nvmlDeviceGetPowerUsage")
  nv.limit = sym[FUint](lib, "nvmlDeviceGetEnforcedPowerLimit")
  nv.temp = sym[FTyped](lib, "nvmlDeviceGetTemperature")
  nv.clock = sym[FTyped](lib, "nvmlDeviceGetClockInfo")
  nv.reasons = sym[FU64](lib, "nvmlDeviceGetCurrentClocksEventReasons")
  if nv.reasons == nil: nv.reasons = sym[FU64](lib, "nvmlDeviceGetCurrentClocksThrottleReasons")
  nv.fan = sym[FUint](lib, "nvmlDeviceGetFanSpeed")
  nv.pstate = sym[FInt](lib, "nvmlDeviceGetPerformanceState")
  nv.compute = sym[FProcs](lib, "nvmlDeviceGetComputeRunningProcesses_v3")
  if nv.compute == nil: nv.compute = sym[FProcs](lib, "nvmlDeviceGetComputeRunningProcesses_v2")
  nv.graphics = sym[FProcs](lib, "nvmlDeviceGetGraphicsRunningProcesses_v3")
  if nv.graphics == nil: nv.graphics = sym[FProcs](lib, "nvmlDeviceGetGraphicsRunningProcesses_v2")
  nv.putil = sym[FPutil](lib, "nvmlDeviceGetProcessUtilization")
  if nv.init() != 0: return nil
  inited = true
  var count: cuint = 0
  if nv.count(addr count) != 0: return nil
  var i = 0'u32
  while i < count and nv.n < maxDevs:
    var h: Dev = nil
    if nv.handle(i, addr h) == 0:
      nv.devs[nv.n] = h
      var buf: array[96, char]
      var name = "NVIDIA GPU"
      if nv.name != nil and nv.name(h, addr buf[0], cuint(buf.len)) == 0:
        name = ""
        for c in buf:
          if c == '\0': break
          name.add c
      name = strip(strip(name, "NVIDIA "), "GeForce ")
      name = utf8Prefix(name, 63)
      nv.names[nv.n] = name
      inc nv.n
    inc i
  if nv.n == 0: return nil
  result = nv

proc devName*(nv: Nvml, i: int): string = nv.names[i]

when defined(linux):
  proc madvise(a: pointer, len: csize_t, advice: cint): cint {.importc, header: "<sys/mman.h>".}

proc pageOutInitMemory*(): int =
  ## nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it again.
  ## Ask the kernel to page those anonymous mappings out (MADV_PAGEOUT, Linux
  ## 5.4+): contents are preserved in swap/zram, where zero pages cost nothing.
  ## Without swap this is a no-op. Bytes advised.
  when defined(linux):
    var maps: string
    if not readFileMax("/proc/self/maps", 64 shl 20, maps): return 0
    var prevNv = false
    for l in maps.split('\n'):
      var toks: seq[string]
      for t in l.split(' '):
        if t.len > 0: toks.add t
      if toks.len == 0: continue
      let rng = toks[0]
      let path = if toks.len >= 6: toks[5] else: ""
      let dash = rng.find('-')
      if dash < 0: continue
      var lo, hi: uint64
      try:
        lo = fromHex[uint64](rng[0 ..< dash])
        hi = fromHex[uint64](rng[dash + 1 .. ^1])
      except ValueError:
        continue
      if path.len == 0 and prevNv and hi > lo and hi - lo >= (1'u64 shl 20):
        if madvise(cast[pointer](lo), csize_t(hi - lo), 21) == 0: result += int(hi - lo)
      prevNv = "libnvidia-ml" in path or "libcuda" in path
  else:
    0

proc read*(nv: Nvml, i: int, slow: bool): Stats =
  ## Read device i. `slow` also reads the rarely changing, expensive fields
  ## (fan: ~0.5 ms CPU; limit, pstate); the energy counter is never read per
  ## sample because it costs ~4 ms of CPU per call on recent drivers.
  let h = nv.devs[i]
  if nv.util != nil:
    var u: Utilization
    if nv.util(h, addr u) == 0:
      result.util = some(uint32(u.gpu))
      result.memUtil = some(uint32(u.memory))
  if nv.mem != nil:
    var m: Memory
    if nv.mem(h, addr m) == 0:
      result.memUsed = some(uint64(m.used))
      result.memTotal = some(uint64(m.total))
  var x: cuint = 0
  if nv.power != nil and nv.power(h, addr x) == 0: result.powerW = some(float64(x) / 1000)
  if slow and nv.limit != nil and nv.limit(h, addr x) == 0: result.limitW = some(float64(x) / 1000)
  if nv.temp != nil and nv.temp(h, 0, addr x) == 0: result.temp = some(uint32(x))
  if nv.clock != nil:
    if nv.clock(h, 1, addr x) == 0: result.smMhz = some(uint32(x))   # NVML_CLOCK_SM
    if nv.clock(h, 2, addr x) == 0: result.memMhz = some(uint32(x))  # NVML_CLOCK_MEM
  if nv.reasons != nil:
    var r: culonglong = 0
    if nv.reasons(h, addr r) == 0: result.reasons = some(uint64(r))
  if slow:
    if nv.fan != nil and nv.fan(h, addr x) == 0: result.fan = some(uint32(x))
    if nv.pstate != nil:
      var p: cint = 0
      if nv.pstate(h, addr p) == 0: result.pstate = some(int32(p))

proc processes*(nv: Nvml, i: int, outp: var seq[ProcessInfo]): int =
  ## Processes using device i (compute and graphics), VRAM in bytes. The
  ## count NVML reports is clamped to the buffer (Zig trusts it).
  var n = 0
  for f in [nv.compute, nv.graphics]:
    if f == nil: continue
    let room = outp.len - n
    if room <= 0: break
    var cnt = cuint(room)
    if f(nv.devs[i], addr cnt, addr outp[n]) == 0: n += min(int(cnt), room)
  n

proc processUtil*(nv: Nvml, i: int, outp: var seq[ProcessUtil]): int =
  ## Per-process SM utilization samples since the previous call.
  if nv.putil == nil or outp.len == 0: return 0
  var cnt = cuint(outp.len)
  if nv.putil(nv.devs[i], addr outp[0], addr cnt, culonglong(nv.lastPutilTs[i])) != 0: return 0
  let k = min(int(cnt), outp.len)
  var newest = nv.lastPutilTs[i]
  for p in outp.toOpenArray(0, k - 1): newest = max(newest, uint64(p.timestamp))
  nv.lastPutilTs[i] = newest
  k
