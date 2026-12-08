// macOS FFI through bun:ffi: Mach host statistics, sysctl, libproc, notify,
// CoreFoundation, IOKit, the AppleSMC user client, and the private IOReport /
// IOHIDEventSystem / SystemConfiguration symbols. Mirrors testlangs/zig/src/darwin.zig.
import { dlopen, FFIType, ptr, read, toArrayBuffer, type Pointer } from "bun:ffi";

const T = FFIType;
const P = T.ptr; // a buffer (TypedArray) or raw address
const R = T.u64; // a CF / IOReport object reference as bigint (CF uses tagged pointers above 2^53)
export type Ref = bigint;

export const libc = dlopen("/usr/lib/libSystem.B.dylib", {
  mach_host_self: { args: [], returns: T.u32 },
  mach_task_self: { args: [], returns: T.u32 },
  host_processor_info: { args: [T.u32, T.i32, P, P, P], returns: T.i32 },
  host_statistics64: { args: [T.u32, T.i32, P, P], returns: T.i32 },
  vm_deallocate: { args: [T.u32, T.u64, T.u64], returns: T.i32 },
  getloadavg: { args: [P, T.i32], returns: T.i32 },
  sysctl: { args: [P, T.u32, P, P, P, T.u64], returns: T.i32 },
  sysctlbyname: { args: [P, P, P, P, T.u64], returns: T.i32 },
  proc_listallpids: { args: [P, T.i32], returns: T.i32 },
  proc_name: { args: [T.i32, P, T.u32], returns: T.i32 },
  proc_pid_rusage: { args: [T.i32, T.i32, P], returns: T.i32 },
  proc_pidinfo: { args: [T.i32, T.i32, T.u64, P, T.i32], returns: T.i32 },
  mach_timebase_info: { args: [P], returns: T.i32 },
  mach_port_deallocate: { args: [T.u32, T.u32], returns: T.i32 },
  getpwuid: { args: [T.u32], returns: P },
  if_indextoname: { args: [T.u32, P], returns: P },
  notify_register_check: { args: [P, P], returns: T.u32 },
  notify_get_state: { args: [T.i32, P], returns: T.u32 },
  notify_cancel: { args: [T.i32], returns: T.u32 },
  getifaddrs: { args: [P], returns: T.i32 },
  freeifaddrs: { args: [P], returns: T.void },
  getfsstat: { args: [P, T.i32, T.i32], returns: T.i32 },
  flock: { args: [T.i32, T.i32], returns: T.i32 },
  listen: { args: [T.i32, T.i32], returns: T.i32 },
  getsockname: { args: [T.i32, P, P], returns: T.i32 },
  getpeername: { args: [T.i32, P, P], returns: T.i32 },
  dlopen: { args: [P, T.i32], returns: R },
  dlsym: { args: [R, P], returns: R },
}).symbols;

const cf = dlopen("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", {
  CFRelease: { args: [R], returns: T.void },
  CFGetTypeID: { args: [R], returns: T.u64 },
  CFStringGetTypeID: { args: [], returns: T.u64 },
  CFNumberGetTypeID: { args: [], returns: T.u64 },
  CFDictionaryGetTypeID: { args: [], returns: T.u64 },
  CFBooleanGetTypeID: { args: [], returns: T.u64 },
  CFBooleanGetValue: { args: [R], returns: T.u8 },
  CFStringCreateWithCString: { args: [R, P, T.u32], returns: R },
  CFStringGetCString: { args: [R, P, T.i64, T.u32], returns: T.u8 },
  CFDictionaryGetValue: { args: [R, R], returns: R },
  CFDictionaryGetCount: { args: [R], returns: T.i64 },
  CFDictionaryCreateMutableCopy: { args: [R, T.i64, R], returns: R },
  CFDictionaryCreateMutable: { args: [R, T.i64, R, R], returns: R },
  CFDictionarySetValue: { args: [R, R, R], returns: T.void },
  CFArrayCreateMutable: { args: [R, T.i64, R], returns: R },
  CFArrayAppendValue: { args: [R, R], returns: T.void },
  CFArrayGetCount: { args: [R], returns: T.i64 },
  CFArrayGetValueAtIndex: { args: [R, T.i64], returns: R },
  CFNumberCreate: { args: [R, T.i64, P], returns: R },
  CFNumberGetValue: { args: [R, T.i64, P], returns: T.u8 },
});
export const CF = cf.symbols;
const cfHandle = libc.dlopen(Buffer.from("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation\0"), 1);
function dataSym(name: string): Ref {
  return libc.dlsym(cfHandle, Buffer.from(name + "\0"));
}
export const kCFTypeArrayCallBacks = dataSym("kCFTypeArrayCallBacks");
export const kCFTypeDictionaryKeyCallBacks = dataSym("kCFTypeDictionaryKeyCallBacks");
export const kCFTypeDictionaryValueCallBacks = dataSym("kCFTypeDictionaryValueCallBacks");

export const IOK = dlopen("/System/Library/Frameworks/IOKit.framework/IOKit", {
  IOServiceMatching: { args: [P], returns: R },
  IOServiceGetMatchingService: { args: [T.u32, R], returns: T.u32 },
  IOServiceGetMatchingServices: { args: [T.u32, R, P], returns: T.i32 },
  IOIteratorNext: { args: [T.u32], returns: T.u32 },
  IOObjectRelease: { args: [T.u32], returns: T.i32 },
  IORegistryEntryCreateCFProperty: { args: [T.u32, R, R, T.u32], returns: R },
  IORegistryEntrySearchCFProperty: { args: [T.u32, P, R, R, T.u32], returns: R },
  IORegistryEntryGetChildEntry: { args: [T.u32, P, P], returns: T.i32 },
  IORegistryEntryGetName: { args: [T.u32, P], returns: T.i32 },
  IOServiceOpen: { args: [T.u32, T.u32, T.u32, P], returns: T.i32 },
  IOServiceClose: { args: [T.u32], returns: T.i32 },
  IOConnectCallStructMethod: { args: [T.u32, T.u32, P, T.u64, P, P], returns: T.i32 },
}).symbols;

export const UTF8 = 0x08000100;
export const kCFNumberSInt32Type = 3;
export const kCFNumberSInt64Type = 4;

const enc = new TextEncoder();
export function cz(s: string): Buffer {
  return Buffer.from(s + "\0", "utf8");
}

/** A CFString (caller releases, or keeps for the process). */
export function cfstr(s: string): Ref {
  return CF.CFStringCreateWithCString(0n, cz(s), UTF8);
}

const strBuf = Buffer.alloc(256);
let TID_STRING = 0n,
  TID_NUMBER = 0n,
  TID_DICT = 0n,
  TID_BOOL = 0n;
function tids(): void {
  if (TID_STRING !== 0n) return;
  TID_STRING = BigInt(CF.CFStringGetTypeID());
  TID_NUMBER = BigInt(CF.CFNumberGetTypeID());
  TID_DICT = BigInt(CF.CFDictionaryGetTypeID());
  TID_BOOL = BigInt(CF.CFBooleanGetTypeID());
}
export function typeId(x: Ref): bigint {
  return BigInt(CF.CFGetTypeID(x));
}
export function isDict(x: Ref): boolean {
  tids();
  return typeId(x) === TID_DICT;
}

/** CFString -> JS string ("" when not a string). */
export function cfToStr(s: Ref, cap = 256): string {
  if (s === 0n) return "";
  tids();
  if (typeId(s) !== TID_STRING) return "";
  const b = cap <= strBuf.length ? strBuf : Buffer.alloc(cap);
  if (CF.CFStringGetCString(s, b, cap, UTF8) === 0) return "";
  const end = b.indexOf(0);
  return b.toString("utf8", 0, end < 0 ? cap : end);
}

const i64Buf = new BigInt64Array(1);
export function cfToI64(v: Ref): number | null {
  if (v === 0n) return null;
  tids();
  const t = typeId(v);
  if (t === TID_BOOL) return CF.CFBooleanGetValue(v);
  if (t !== TID_NUMBER) return null;
  i64Buf[0] = 0n;
  if (CF.CFNumberGetValue(v, kCFNumberSInt64Type, i64Buf) === 0) return null;
  return Number(i64Buf[0]!);
}

export function dictI64(d: Ref, key: Ref): number | null {
  return cfToI64(CF.CFDictionaryGetValue(d, key));
}

// ---------------------------------------------------------------- sysctl

export function sysctlU64(name: string): number | null {
  const b = new BigUint64Array(1);
  const len = new BigUint64Array([8n]);
  if (libc.sysctlbyname(cz(name), b, len, null, 0) !== 0) return null;
  return Number(len[0] === 4n ? b[0]! & 0xffffffffn : b[0]!);
}
export function sysctlU32(name: string): number | null {
  const b = new Uint32Array(1);
  const len = new BigUint64Array([4n]);
  if (libc.sysctlbyname(cz(name), b, len, null, 0) !== 0) return null;
  return b[0]!;
}
export function sysctlStr(name: string): string | null {
  const b = Buffer.alloc(256);
  const len = new BigUint64Array([256n]);
  if (libc.sysctlbyname(cz(name), b, len, null, 0) !== 0 || len[0] === 0n) return null;
  const n = Number(len[0]!);
  const z = b.indexOf(0);
  return b.toString("utf8", 0, z >= 0 && z < n ? z : n);
}
export function sysctlRaw(name: string, buf: Uint8Array): number | null {
  const len = new BigUint64Array([BigInt(buf.length)]);
  if (libc.sysctlbyname(cz(name), buf, len, null, 0) !== 0) return null;
  return Number(len[0]!);
}

// ---------------------------------------------------------------- SMC

export function fourcc(k: string): number {
  return ((k.charCodeAt(0) << 24) | (k.charCodeAt(1) << 16) | (k.charCodeAt(2) << 8) | k.charCodeAt(3)) >>> 0;
}

const FLT = fourcc("flt ");
const SP78 = fourcc("sp78");
const FPE2 = fourcc("fpe2");
const UI8 = fourcc("ui8 ");
const UI16 = fourcc("ui16");
const UI32 = fourcc("ui32");

/** Every pid, in a buffer grown to what the kernel reports (plus slack for
 * processes started meanwhile; a full buffer is grown and asked again).
 * Returns the count; the pids are in `box.buf`. */
export function listAllPids(box: { buf: Int32Array }): number {
  for (;;) {
    const need = libc.proc_listallpids(null, 0);
    const want = Math.max(need, 64) + 64;
    if (box.buf.length < want) box.buf = new Int32Array(want + (want >> 2));
    const n = libc.proc_listallpids(box.buf, box.buf.byteLength);
    if (n <= 0) return 0;
    if (n < box.buf.length) return n;
    box.buf = new Int32Array(box.buf.length * 2);
  }
}

/** AppleSMC user client ("AppleSMCKeysEndpoint", selector 2, SMCKeyData_t). */
export class Smc {
  private inb = Buffer.alloc(80);
  private outb = Buffer.alloc(80);
  private sz = new BigUint64Array(1);
  private constructor(public conn: number) {}

  static open(): Smc | null {
    const it = new Uint32Array(1);
    if (IOK.IOServiceGetMatchingServices(0, IOK.IOServiceMatching(cz("AppleSMC")), it) !== 0) return null;
    try {
      const nb = Buffer.alloc(128);
      for (;;) {
        const o = IOK.IOIteratorNext(it[0]!);
        if (o === 0) return null;
        try {
          if (IOK.IORegistryEntryGetName(o, nb) !== 0) continue;
          const z = nb.indexOf(0);
          if (nb.toString("latin1", 0, z < 0 ? 128 : z) !== "AppleSMCKeysEndpoint") continue;
          const conn = new Uint32Array(1);
          if (IOK.IOServiceOpen(o, libc.mach_task_self(), 0, conn) !== 0) return null;
          return new Smc(conn[0]!);
        } finally {
          IOK.IOObjectRelease(o);
        }
      }
    } finally {
      IOK.IOObjectRelease(it[0]!);
    }
  }

  close(): void {
    IOK.IOServiceClose(this.conn);
  }

  // SMCKeyData_t: key u32 @0, vers[8] @4, plimit[16] @12, info_size u32 @28,
  // info_type u32 @32, info_attr u8 @36, result u8 @40, status @41,
  // data8 u8 @42, data32 u32 @44, bytes[32] @48
  private call(key: number, infoSize: number, infoType: number, data8: number, data32 = 0): Buffer | null {
    const i = this.inb;
    i.fill(0);
    i.writeUInt32LE(key, 0);
    i.writeUInt32LE(infoSize, 28);
    i.writeUInt32LE(infoType, 32);
    i[42] = data8;
    i.writeUInt32LE(data32 >>> 0, 44);
    this.outb.fill(0);
    this.sz[0] = 80n;
    if (IOK.IOConnectCallStructMethod(this.conn, 2, i, 80, this.outb, this.sz) !== 0) return null;
    if (this.outb[40] !== 0) return null;
    return this.outb;
  }

  keyInfo(key: number): [number, number] | null {
    const o = this.call(key, 0, 0, 9);
    if (!o) return null;
    return [o.readUInt32LE(28), o.readUInt32LE(32)];
  }

  /** The key at `index` (0 .. keyCount), for enumeration. */
  keyAt(index: number): number | null {
    const o = this.call(0, 0, 0, 8, index);
    return o ? o.readUInt32LE(0) : null;
  }

  /** Number of keys ('#KEY', big-endian ui32). */
  keyCount(): number {
    const k = fourcc("#KEY");
    const inf = this.keyInfo(k);
    if (!inf) return 0;
    const o = this.call(k, inf[0], inf[1], 5);
    return o ? o.readUInt32BE(48) : 0;
  }

  /** Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78'
   * (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'. */
  readValue(key: number, info: [number, number]): number | null {
    if (!Smc.numericType(info)) return null;
    if (info[1] === FLT) {
      const f = this.readFloat(key, info);
      return f === null ? null : Math.fround(f);
    }
    const o = this.call(key, info[0], info[1], 5);
    if (!o) return null;
    switch (info[1]) {
      case SP78:
        return o.readInt16BE(48) / 256;
      case FPE2:
        return o.readUInt16BE(48) / 4;
      case UI8:
        return o[48]!;
      case UI16:
        return o.readUInt16BE(48);
      case UI32:
        return o.readUInt32BE(48);
    }
    return null;
  }

  static numericType(info: [number, number]): boolean {
    switch (info[1]) {
      case FLT:
        return info[0] === 4;
      case SP78:
      case FPE2:
      case UI16:
        return info[0] === 2;
      case UI8:
        return info[0] === 1;
      case UI32:
        return info[0] === 4;
    }
    return false;
  }

  readFloat(key: number, info: [number, number]): number | null {
    if (info[0] !== 4 || info[1] !== fourcc("flt ")) return null;
    const o = this.call(key, info[0], info[1], 5);
    if (!o) return null;
    const v = o.readFloatLE(48);
    return Number.isFinite(v) ? v : null;
  }
}

// ---------------------------------------------------------------- private frameworks

function tryOpen<S extends Record<string, { args: FFIType[]; returns: FFIType }>>(path: string, syms: S) {
  try {
    return dlopen(path, syms).symbols;
  } catch {
    return null;
  }
}

export function loadIOReport() {
  return tryOpen("/usr/lib/libIOReport.dylib", {
    IOReportCopyChannelsInGroup: { args: [R, R, T.u64, T.u64, T.u64], returns: R },
    IOReportMergeChannels: { args: [R, R, R], returns: T.void },
    IOReportCreateSubscription: { args: [R, R, P, T.u64, R], returns: R },
    IOReportCreateSamples: { args: [R, R, R], returns: R },
    IOReportCreateSamplesDelta: { args: [R, R, R], returns: R },
    IOReportChannelGetGroup: { args: [R], returns: R },
    IOReportChannelGetSubGroup: { args: [R], returns: R },
    IOReportChannelGetChannelName: { args: [R], returns: R },
    IOReportChannelGetUnitLabel: { args: [R], returns: R },
    IOReportSimpleGetIntegerValue: { args: [R, T.i32], returns: T.i64 },
    IOReportStateGetCount: { args: [R], returns: T.i32 },
    IOReportStateGetNameForIndex: { args: [R, T.i32], returns: R },
    IOReportStateGetResidency: { args: [R, T.i32], returns: T.i64 },
  });
}
export type IOReport = NonNullable<ReturnType<typeof loadIOReport>>;

export function loadHid() {
  return tryOpen("/System/Library/Frameworks/IOKit.framework/IOKit", {
    IOHIDEventSystemClientCreate: { args: [R], returns: R },
    IOHIDEventSystemClientSetMatching: { args: [R, R], returns: T.i32 },
    IOHIDEventSystemClientCopyServices: { args: [R], returns: R },
    IOHIDServiceClientCopyProperty: { args: [R, R], returns: R },
    IOHIDServiceClientCopyEvent: { args: [R, T.i64, T.i32, T.i64], returns: R },
    IOHIDEventGetFloatValue: { args: [R, T.i32], returns: T.f64 },
  });
}
export type Hid = NonNullable<ReturnType<typeof loadHid>>;

export function loadSC() {
  return tryOpen("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", {
    SCNetworkInterfaceCopyAll: { args: [], returns: R },
    SCNetworkInterfaceGetBSDName: { args: [R], returns: R },
    SCNetworkInterfaceGetInterfaceType: { args: [R], returns: R },
  });
}

export { ptr, read, toArrayBuffer };
export type { Pointer };
void enc;

let scCache: ReturnType<typeof loadSC> | undefined;
export function loadSCCached() {
  if (scCache === undefined) scCache = loadSC();
  return scCache;
}
