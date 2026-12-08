## macOS FFI: Mach host statistics, sysctl, libproc, notify, CoreFoundation and
## IOKit (linked), plus private IOReport / IOHIDEventSystem / SystemConfiguration
## symbols resolved with dlopen/dlsym at runtime (the SDK ships no stubs for
## them). A port of darwin.zig.
##
## The C prototypes are declared here (no SDK headers are included), with
## every CoreFoundation reference as an opaque `pointer`, so nothing here can
## clash with what std/posix pulls in.

import std/posix

{.passL: "-framework IOKit -framework CoreFoundation".}

type
  KernReturn* = cint
  MachPort* = cuint
  Natural32* = cuint
  IoObject* = MachPort
  CFTypeRef* = pointer
  CFIndex* = int

proc mach_host_self*(): MachPort {.importc, cdecl.}
proc mach_task_self*(): MachPort {.importc, cdecl.}
proc host_processor_info*(host: MachPort, flavor: cint, outCount: ptr Natural32,
                          info: ptr ptr UncheckedArray[cint], infoCount: ptr cuint): KernReturn {.importc, cdecl.}
proc host_statistics64*(host: MachPort, flavor: cint, info: pointer, count: ptr cuint): KernReturn {.importc, cdecl.}
proc vm_deallocate*(task: MachPort, address: uint, size: uint): KernReturn {.importc, cdecl.}
proc mach_port_deallocate*(task: MachPort, name: MachPort): KernReturn {.importc, cdecl.}
proc getloadavg*(loads: ptr float64, n: cint): cint {.importc, cdecl.}
proc sysctl*(name: ptr cint, namelen: cuint, oldp: pointer, oldlenp: ptr csize_t,
             newp: pointer, newlen: csize_t): cint {.importc, cdecl.}
proc sysctlbyname*(name: cstring, oldp: pointer, oldlenp: ptr csize_t, newp: pointer,
                   newlen: csize_t): cint {.importc, cdecl.}
proc proc_listallpids*(buf: pointer, size: cint): cint {.importc, cdecl.}
proc proc_name*(pid: cint, buf: pointer, size: uint32): cint {.importc, cdecl.}
proc proc_pid_rusage*(pid: cint, flavor: cint, buf: pointer): cint {.importc, cdecl.}
proc proc_pidinfo*(pid: cint, flavor: cint, arg: uint64, buf: pointer, size: cint): cint {.importc, cdecl.}

type
  TimebaseInfo* = object
    numer*, denom*: uint32

  RusageV6* = object
    ## struct rusage_info_v6: a 16-byte UUID, then u64 fields. f[k] is the
    ## k-th u64: 0 user_time, 1 system_time (mach absolute units), 7
    ## phys_footprint, 8 proc_start_abstime, 16/17 diskio bytes read/written,
    ## 31 billed_energy, 40 energy_nj. Sized past every SDK's v6.
    uuid*: array[16, uint8]
    f*: array[80, uint64]

  BsdShortInfo* = object
    ## struct proc_bsdshortinfo (PROC_PIDTBSDSHORTINFO = 13), 64 bytes.
    pid*, ppid*, pgid*, status*: uint32
    comm*: array[16, char]
    flags*, uid*, gid*, ruid*, rgid*, svuid*, svgid*, rfu*: uint32

static: doAssert sizeof(BsdShortInfo) == 64

proc mach_timebase_info*(info: ptr TimebaseInfo): KernReturn {.importc, cdecl.}

proc listAllPids*(buf: var seq[cint]): int =
  ## Every pid, in a buffer grown to what the kernel reports (plus slack for
  ## processes started meanwhile; a full buffer is grown and asked again).
  ## Returns the count (buf[0 ..< result]).
  while true:
    let need = int(proc_listallpids(nil, 0))
    let want = max(need, 64) + 64
    if buf.len < want: buf.setLen(want + want div 4)
    let n = int(proc_listallpids(addr buf[0], cint(buf.len * sizeof(cint))))
    if n <= 0: return 0
    if n < buf.len: return n
    buf.setLen(buf.len * 2)

proc if_indextoname*(index: cuint, name: cstring): cstring {.importc, cdecl.}
proc notify_register_check*(name: cstring, token: ptr cint): uint32 {.importc, cdecl.}
proc notify_get_state*(token: cint, state: ptr uint64): uint32 {.importc, cdecl.}
proc notify_cancel*(token: cint): uint32 {.importc, cdecl.}

const
  PROCESSOR_CPU_LOAD_INFO* = 2.cint
  HOST_VM_INFO64* = 4.cint

type
  VmStats64* = object   ## vm_statistics64_data_t
    freeCount*, activeCount*, inactiveCount*, wireCount*: Natural32
    zeroFillCount*, reactivations*, pageins*, pageouts*, faults*, cowFaults*,
      lookups*, hits*, purges*: uint64
    purgeableCount*, speculativeCount*: Natural32
    decompressions*, compressions*, swapins*, swapouts*: uint64
    compressorPageCount*, throttledCount*, externalPageCount*, internalPageCount*: Natural32
    totalUncompressedPagesInCompressor*: uint64

  XswUsage* = object    ## struct xsw_usage
    total*, avail*, used*: uint64
    pagesize*: uint32
    encrypted*: uint32

static:
  doAssert sizeof(VmStats64) == 152   # HOST_VM_INFO64_COUNT * 4
  doAssert sizeof(XswUsage) == 32

proc sysctlU64*(name: string, v: var uint64): bool =
  ## Integer sysctl of 4 or 8 bytes.
  var x: uint64 = 0
  var len = csize_t(sizeof(x))
  if sysctlbyname(name.cstring, addr x, addr len, nil, 0) != 0: return false
  v = (if len == 4: x and 0xffff_ffff'u64 else: x)
  true

proc sysctlStr*(name: string): string =
  ## String sysctl ("" when missing or empty).
  var buf = newString(256)
  var len = csize_t(buf.len)
  if sysctlbyname(name.cstring, addr buf[0], addr len, nil, 0) != 0 or len == 0: return ""
  let n = min(int(len), buf.len)
  buf.setLen(n)
  let z = buf.find('\0')
  if z >= 0: buf.setLen(z)
  buf

# ---------------------------------------------------------------- CoreFoundation

proc CFRelease*(cf: CFTypeRef) {.importc, cdecl.}
proc CFRetain*(cf: CFTypeRef): CFTypeRef {.importc, cdecl.}
proc CFGetTypeID*(cf: CFTypeRef): uint {.importc, cdecl.}
proc CFStringGetTypeID*(): uint {.importc, cdecl.}
proc CFNumberGetTypeID*(): uint {.importc, cdecl.}
proc CFDictionaryGetTypeID*(): uint {.importc, cdecl.}
proc CFArrayGetTypeID*(): uint {.importc, cdecl.}
proc CFBooleanGetTypeID*(): uint {.importc, cdecl.}
proc CFBooleanGetValue*(b: CFTypeRef): uint8 {.importc, cdecl.}
proc CFStringCreateWithCString*(alloc: pointer, s: cstring, enc: uint32): CFTypeRef {.importc, cdecl.}
proc CFStringGetCString*(s: CFTypeRef, buf: pointer, size: CFIndex, enc: uint32): uint8 {.importc, cdecl.}
proc CFDictionaryGetValue*(d: CFTypeRef, key: pointer): pointer {.importc, cdecl.}
proc CFDictionaryGetCount*(d: CFTypeRef): CFIndex {.importc, cdecl.}
proc CFDictionaryCreateMutableCopy*(alloc: pointer, cap: CFIndex, d: CFTypeRef): CFTypeRef {.importc, cdecl.}
proc CFDictionaryCreateMutable*(alloc: pointer, cap: CFIndex, kcb, vcb: pointer): CFTypeRef {.importc, cdecl.}
proc CFDictionarySetValue*(d: CFTypeRef, key, value: pointer) {.importc, cdecl.}
proc CFArrayCreateMutable*(alloc: pointer, cap: CFIndex, cb: pointer): CFTypeRef {.importc, cdecl.}
proc CFArrayAppendValue*(a: CFTypeRef, v: pointer) {.importc, cdecl.}
proc CFArrayGetCount*(a: CFTypeRef): CFIndex {.importc, cdecl.}
proc CFArrayGetValueAtIndex*(a: CFTypeRef, i: CFIndex): pointer {.importc, cdecl.}
proc CFNumberCreate*(alloc: pointer, ty: CFIndex, v: pointer): CFTypeRef {.importc, cdecl.}
proc CFNumberGetValue*(n: CFTypeRef, ty: CFIndex, v: pointer): uint8 {.importc, cdecl.}

type CFCallBacks* {.bycopy.} = object
  ## Opaque stand-in for CFArrayCallBacks / CFDictionary*CallBacks (only
  ## their address is used).
  pad: array[8, pointer]

var
  kCFTypeArrayCallBacks* {.importc.}: CFCallBacks
  kCFTypeDictionaryKeyCallBacks* {.importc.}: CFCallBacks
  kCFTypeDictionaryValueCallBacks* {.importc.}: CFCallBacks

const
  utf8* = 0x08000100'u32
  kCFNumberSInt32Type* = 3
  kCFNumberSInt64Type* = 4
  kCFNumberDoubleType* = 13

proc cfstr*(s: string): CFTypeRef =
  ## A new CFString (+1: the caller releases it).
  CFStringCreateWithCString(nil, s.cstring, utf8)

proc release*(cf: var CFTypeRef) =
  ## CFRelease and clear (no-op on nil).
  if cf != nil:
    CFRelease(cf)
    cf = nil

proc cfToStr*(s: pointer, cap = 128): string =
  ## A CFString's UTF-8 text, at most cap-1 bytes ("" when not a string or
  ## when it does not fit, as CFStringGetCString fails then).
  if s == nil or CFGetTypeID(s) != CFStringGetTypeID(): return ""
  var buf = newString(cap)
  if CFStringGetCString(s, addr buf[0], CFIndex(cap), utf8) == 0: return ""
  let z = buf.find('\0')
  buf.setLen(if z >= 0: z else: 0)
  buf

proc cfToI64*(v: pointer, outp: var int64): bool =
  ## CFNumber (as SInt64) or CFBoolean (0/1).
  if v == nil: return false
  let t = CFGetTypeID(v)
  if t == CFBooleanGetTypeID():
    outp = int64(CFBooleanGetValue(v) != 0)
    return true
  if t != CFNumberGetTypeID(): return false
  var x: int64 = 0
  if CFNumberGetValue(v, kCFNumberSInt64Type, addr x) == 0: return false
  outp = x
  true

proc dictI64*(d: CFTypeRef, key: CFTypeRef, outp: var int64): bool =
  cfToI64(CFDictionaryGetValue(d, key), outp)

# ---------------------------------------------------------------- IOKit

proc IOServiceMatching*(name: cstring): CFTypeRef {.importc, cdecl.}
proc IOServiceGetMatchingService*(main: MachPort, matching: CFTypeRef): IoObject {.importc, cdecl.}
proc IOServiceGetMatchingServices*(main: MachPort, matching: CFTypeRef, it: ptr IoObject): KernReturn {.importc, cdecl.}
proc IOIteratorNext*(it: IoObject): IoObject {.importc, cdecl.}
proc IOObjectRelease*(o: IoObject): KernReturn {.importc, cdecl.}
proc IORegistryEntryCreateCFProperty*(e: IoObject, key: CFTypeRef, alloc: pointer, opts: uint32): CFTypeRef {.importc, cdecl.}
proc IORegistryEntrySearchCFProperty*(e: IoObject, plane: cstring, key: CFTypeRef, alloc: pointer, opts: uint32): CFTypeRef {.importc, cdecl.}
proc IORegistryEntryGetChildEntry*(e: IoObject, plane: cstring, child: ptr IoObject): KernReturn {.importc, cdecl.}
proc IORegistryEntryGetName*(e: IoObject, name: ptr array[128, char]): KernReturn {.importc, cdecl.}
proc IOServiceOpen*(svc: IoObject, task: MachPort, ty: uint32, conn: ptr IoObject): KernReturn {.importc, cdecl.}
proc IOServiceClose*(conn: IoObject): KernReturn {.importc, cdecl.}
proc IOConnectCallStructMethod*(conn: IoObject, sel: uint32, inp: pointer, inSize: csize_t,
                                outp: pointer, outSize: ptr csize_t): KernReturn {.importc, cdecl.}

const
  kIORegistryIterateRecursively* = 1'u32
  kIORegistryIterateParents* = 2'u32

# ---------------------------------------------------------------- SMC
# AppleSMC user client (no root needed), as used by macmon: open the
# "AppleSMCKeysEndpoint" service and call selector 2 with SMCKeyData_t.

type
  SmcKeyData* = object
    key*: uint32
    vers*: array[8, uint8]     # major, minor, build, reserved, u16 release, 2 pad
    plimit*: array[16, uint8]
    infoSize*: uint32
    infoType*: uint32
    infoAttr*: uint8
    pad0: array[3, uint8]
    result*: uint8
    status*: uint8
    data8*: uint8
    pad1: uint8
    data32*: uint32
    bytes*: array[32, uint8]

  SmcInfo* = tuple[size, ty: uint32]

  Smc* = object
    conn*: IoObject   ## 0 = closed

static: doAssert sizeof(SmcKeyData) == 80

proc fourcc*(k: string): uint32 =
  uint32(k[0]) shl 24 or uint32(k[1]) shl 16 or uint32(k[2]) shl 8 or uint32(k[3])

proc smcOpen*(): Smc =
  ## The SMC keys endpoint, or conn 0.
  var it: IoObject = 0
  if IOServiceGetMatchingServices(0, IOServiceMatching("AppleSMC"), addr it) != 0: return
  defer: discard IOObjectRelease(it)
  while true:
    let o = IOIteratorNext(it)
    if o == 0: return
    var nb: array[128, char]
    let want = IORegistryEntryGetName(o, addr nb) == 0 and $cast[cstring](addr nb[0]) == "AppleSMCKeysEndpoint"
    var conn: IoObject = 0
    if want and IOServiceOpen(o, mach_task_self(), 0, addr conn) != 0: conn = 0
    discard IOObjectRelease(o)
    if want:
      result.conn = conn
      return

proc close*(s: var Smc) =
  if s.conn != 0:
    discard IOServiceClose(s.conn)
    s.conn = 0

proc call(s: Smc, inp: SmcKeyData, outp: var SmcKeyData): bool =
  var i = inp
  outp = SmcKeyData()
  var sz = csize_t(sizeof(SmcKeyData))
  if IOConnectCallStructMethod(s.conn, 2, addr i, csize_t(sizeof(SmcKeyData)), addr outp, addr sz) != 0:
    return false
  outp.result == 0

proc keyInfo*(s: Smc, key: uint32, info: var SmcInfo): bool =
  ## Key info (size, type) for `key`; false if the key does not exist.
  var o: SmcKeyData
  if not s.call(SmcKeyData(key: key, data8: 9), o): return false
  info = (o.infoSize, o.infoType)
  true

proc keyAt*(s: Smc, index: uint32, key: var uint32): bool =
  ## The key at `index` (0 .. keyCount), for enumeration.
  var o: SmcKeyData
  if not s.call(SmcKeyData(data8: 8, data32: index), o): return false
  key = o.key
  true

proc keyCount*(s: Smc): uint32 =
  ## Number of keys ('#KEY', big-endian ui32).
  var inf: SmcInfo
  if not s.keyInfo(fourcc("#KEY"), inf): return 0
  var o: SmcKeyData
  if not s.call(SmcKeyData(key: fourcc("#KEY"), infoSize: inf.size, infoType: inf.ty, data8: 5), o): return 0
  uint32(o.bytes[0]) shl 24 or uint32(o.bytes[1]) shl 16 or uint32(o.bytes[2]) shl 8 or uint32(o.bytes[3])

proc numericType*(info: SmcInfo): bool =
  if info.ty == fourcc("flt "): info.size == 4
  elif info.ty == fourcc("sp78") or info.ty == fourcc("fpe2") or info.ty == fourcc("ui16"): info.size == 2
  elif info.ty == fourcc("ui8 "): info.size == 1
  elif info.ty == fourcc("ui32"): info.size == 4
  else: false

proc readFloat*(s: Smc, key: uint32, info: SmcInfo, v: var float32): bool

proc readValue*(s: Smc, key: uint32, info: SmcInfo, v: var float64): bool =
  ## Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78'
  ## (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'.
  if not numericType(info): return false
  if info.ty == fourcc("flt "):
    var f: float32
    if not s.readFloat(key, info, f): return false
    v = float64(f)
    return true
  var o: SmcKeyData
  if not s.call(SmcKeyData(key: key, infoSize: info.size, infoType: info.ty, data8: 5), o): return false
  let b = o.bytes
  if info.ty == fourcc("sp78"): v = float64(cast[int16](uint16(b[0]) shl 8 or uint16(b[1]))) / 256
  elif info.ty == fourcc("fpe2"): v = float64(uint16(b[0]) shl 8 or uint16(b[1])) / 4
  elif info.ty == fourcc("ui8 "): v = float64(b[0])
  elif info.ty == fourcc("ui16"): v = float64(uint16(b[0]) shl 8 or uint16(b[1]))
  elif info.ty == fourcc("ui32"): v = float64(uint32(b[0]) shl 24 or uint32(b[1]) shl 16 or uint32(b[2]) shl 8 or uint32(b[3]))
  else: return false
  true

proc readFloat*(s: Smc, key: uint32, info: SmcInfo, v: var float32): bool =
  ## Read a 'flt ' key (little-endian f32). `info` comes from keyInfo.
  if info.size != 4 or info.ty != fourcc("flt "): return false
  var o: SmcKeyData
  if not s.call(SmcKeyData(key: key, infoSize: info.size, infoType: info.ty, data8: 5), o): return false
  let bits = uint32(o.bytes[0]) or uint32(o.bytes[1]) shl 8 or uint32(o.bytes[2]) shl 16 or uint32(o.bytes[3]) shl 24
  let f = cast[float32](bits)
  if f != f or f == Inf.float32 or f == NegInf.float32: return false
  v = f
  true

# ---------------------------------------------------------------- private (dlsym)

type
  IOReport* = object
    copyChannelsInGroup*: proc (g, sg: CFTypeRef, a, b, c: uint64): CFTypeRef {.cdecl.}
    mergeChannels*: proc (a, b: CFTypeRef, nl: CFTypeRef) {.cdecl.}
    createSubscription*: proc (a: pointer, chans: CFTypeRef, subbed: ptr CFTypeRef, x: uint64, nl: CFTypeRef): pointer {.cdecl.}
    createSamples*: proc (sub: pointer, chans: CFTypeRef, nl: CFTypeRef): CFTypeRef {.cdecl.}
    createSamplesDelta*: proc (a, b: CFTypeRef, nl: CFTypeRef): CFTypeRef {.cdecl.}
    channelGetGroup*: proc (ch: CFTypeRef): CFTypeRef {.cdecl.}
    channelGetSubGroup*: proc (ch: CFTypeRef): CFTypeRef {.cdecl.}
    channelGetChannelName*: proc (ch: CFTypeRef): CFTypeRef {.cdecl.}
    channelGetUnitLabel*: proc (ch: CFTypeRef): CFTypeRef {.cdecl.}
    simpleGetIntegerValue*: proc (ch: CFTypeRef, i: int32): int64 {.cdecl.}
    stateGetCount*: proc (ch: CFTypeRef): int32 {.cdecl.}
    stateGetNameForIndex*: proc (ch: CFTypeRef, i: int32): CFTypeRef {.cdecl.}
    stateGetResidency*: proc (ch: CFTypeRef, i: int32): int64 {.cdecl.}

  Hid* = object
    clientCreate*: proc (alloc: pointer): pointer {.cdecl.}
    setMatching*: proc (client: pointer, match: CFTypeRef): cint {.cdecl.}
    copyServices*: proc (client: pointer): CFTypeRef {.cdecl.}
    serviceCopyProperty*: proc (svc: pointer, key: CFTypeRef): CFTypeRef {.cdecl.}
    serviceCopyEvent*: proc (svc: pointer, ty: int64, a: int32, b: int64): CFTypeRef {.cdecl.}
    eventGetFloatValue*: proc (ev: CFTypeRef, field: int32): float64 {.cdecl.}

  SC* = object
    copyAll*: proc (): CFTypeRef {.cdecl.}
    getBSDName*: proc (ifc: pointer): CFTypeRef {.cdecl.}
    getType*: proc (ifc: pointer): CFTypeRef {.cdecl.}

var libHandles: array[3, pointer]   # dlopen once per library (never closed)

proc lib(i: int, path: string): pointer =
  if libHandles[i] == nil: libHandles[i] = dlopen(path.cstring, RTLD_LAZY)
  libHandles[i]

template sym(h: pointer, field: untyped, name: string): untyped =
  block:
    let p = dlsym(h, name)
    if p == nil: return false
    field = cast[typeof(field)](p)

proc load*(r: var IOReport): bool =
  let h = lib(0, "/usr/lib/libIOReport.dylib")
  if h == nil: return false
  sym(h, r.copyChannelsInGroup, "IOReportCopyChannelsInGroup")
  sym(h, r.mergeChannels, "IOReportMergeChannels")
  sym(h, r.createSubscription, "IOReportCreateSubscription")
  sym(h, r.createSamples, "IOReportCreateSamples")
  sym(h, r.createSamplesDelta, "IOReportCreateSamplesDelta")
  sym(h, r.channelGetGroup, "IOReportChannelGetGroup")
  sym(h, r.channelGetSubGroup, "IOReportChannelGetSubGroup")
  sym(h, r.channelGetChannelName, "IOReportChannelGetChannelName")
  sym(h, r.channelGetUnitLabel, "IOReportChannelGetUnitLabel")
  sym(h, r.simpleGetIntegerValue, "IOReportSimpleGetIntegerValue")
  sym(h, r.stateGetCount, "IOReportStateGetCount")
  sym(h, r.stateGetNameForIndex, "IOReportStateGetNameForIndex")
  sym(h, r.stateGetResidency, "IOReportStateGetResidency")
  true

proc load*(r: var Hid): bool =
  let h = lib(1, "/System/Library/Frameworks/IOKit.framework/IOKit")
  if h == nil: return false
  sym(h, r.clientCreate, "IOHIDEventSystemClientCreate")
  sym(h, r.setMatching, "IOHIDEventSystemClientSetMatching")
  sym(h, r.copyServices, "IOHIDEventSystemClientCopyServices")
  sym(h, r.serviceCopyProperty, "IOHIDServiceClientCopyProperty")
  sym(h, r.serviceCopyEvent, "IOHIDServiceClientCopyEvent")
  sym(h, r.eventGetFloatValue, "IOHIDEventGetFloatValue")
  true

proc load*(r: var SC): bool =
  let h = lib(2, "/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration")
  if h == nil: return false
  sym(h, r.copyAll, "SCNetworkInterfaceCopyAll")
  sym(h, r.getBSDName, "SCNetworkInterfaceGetBSDName")
  sym(h, r.getType, "SCNetworkInterfaceGetInterfaceType")
  true
