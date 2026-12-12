// Win32 and Native API bindings via bun:ffi (loaded lazily on Windows only).
// Mirrors src/win/ffi.rs, src/win/mod.rs, src/win/procs.rs and src/win/console.rs.
import { dlopen, FFIType, ptr, read, toArrayBuffer, type Pointer } from "bun:ffi";

export const INVALID_HANDLE_VALUE = 0xffffffffffffffffn;
export const GENERIC_READ = 0x80000000;
export const GENERIC_WRITE = 0x40000000;
export const FILE_SHARE_READ = 1;
export const FILE_SHARE_WRITE = 2;
export const FILE_SHARE_DELETE = 4;
export const OPEN_EXISTING = 3;
export const OPEN_ALWAYS = 4;
export const FILE_ATTRIBUTE_NORMAL = 0x80;
export const LOCKFILE_FAIL_IMMEDIATELY = 0x1;
export const LOCKFILE_EXCLUSIVE_LOCK = 0x2;

export const DRIVE_FIXED = 3;
export const IOCTL_DISK_PERFORMANCE = 0x00070020;
export const SystemProcessInformation = 5;
export const SystemProcessorPerformanceInformation = 8;
export const SystemPageFileInformation = 18;
export const ProcessCommandLineInformation = 60;
export const STATUS_INFO_LENGTH_MISMATCH = -1073741820; // 0xC0000004 as i32
export const ProcessorInformation = 11;

export const PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
export const TOKEN_QUERY = 0x0008;
export const TokenUser = 1;

export const HKEY_LOCAL_MACHINE = 0x80000002n;
export const RRF_RT_REG_SZ = 0x2;

export const STD_INPUT_HANDLE = 0xfffffff6; // -10 as u32
export const STD_OUTPUT_HANDLE = 0xfffffff5; // -11 as u32
export const ENABLE_PROCESSED_INPUT = 0x1;
export const ENABLE_WINDOW_INPUT = 0x8;
export const ENABLE_EXTENDED_FLAGS = 0x80;
export const ENABLE_VIRTUAL_TERMINAL_INPUT = 0x200;
export const ENABLE_PROCESSED_OUTPUT = 0x1;
export const ENABLE_VIRTUAL_TERMINAL_PROCESSING = 0x4;
export const DISABLE_NEWLINE_AUTO_RETURN = 0x8;
export const CP_UTF8 = 65001;

// ------------------------------------------------------------------ UTF-16 helpers

export function wide(s: string): Uint16Array {
  const out = new Uint16Array(s.length + 1);
  for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i);
  out[s.length] = 0;
  return out;
}

export function fromWide(u16: Uint16Array, start = 0, maxUnits = u16.length - start): string {
  let end = start;
  const lim = Math.min(u16.length, start + maxUnits);
  while (end < lim && u16[end] !== 0) end++;
  if (end === start) return "";
  return Buffer.from(u16.buffer, u16.byteOffset + start * 2, (end - start) * 2).toString("utf16le");
}

export function fromWideBytes(buf: Uint8Array, byteOffset: number, byteLen: number): string {
  let end = 0;
  while (end + 1 < byteLen && (buf[byteOffset + end] !== 0 || buf[byteOffset + end + 1] !== 0)) end += 2;
  if (end === 0) return "";
  return Buffer.from(buf.buffer, buf.byteOffset + byteOffset, end).toString("utf16le");
}

// ------------------------------------------------------------------ DLL bindings

export const k32 = dlopen("kernel32.dll", {
  GetLastError: { args: [], returns: FFIType.u32 },
  CloseHandle: { args: [FFIType.u64], returns: FFIType.i32 },
  GetTickCount64: { args: [], returns: FFIType.u64 },
  GetActiveProcessorCount: { args: [FFIType.u16], returns: FFIType.u32 },
  GlobalMemoryStatusEx: { args: [FFIType.ptr], returns: FFIType.i32 },
  K32GetPerformanceInfo: { args: [FFIType.ptr, FFIType.u32], returns: FFIType.i32 },
  GetSystemPowerStatus: { args: [FFIType.ptr], returns: FFIType.i32 },
  CreateFileW: {
    args: [FFIType.ptr, FFIType.u32, FFIType.u32, FFIType.ptr, FFIType.u32, FFIType.u32, FFIType.u64],
    returns: FFIType.u64,
  },
  DeviceIoControl: {
    args: [FFIType.u64, FFIType.u32, FFIType.ptr, FFIType.u32, FFIType.ptr, FFIType.u32, FFIType.ptr, FFIType.ptr],
    returns: FFIType.i32,
  },
  LockFileEx: {
    args: [FFIType.u64, FFIType.u32, FFIType.u32, FFIType.u32, FFIType.u32, FFIType.ptr],
    returns: FFIType.i32,
  },
  UnlockFileEx: {
    args: [FFIType.u64, FFIType.u32, FFIType.u32, FFIType.u32, FFIType.ptr],
    returns: FFIType.i32,
  },
  GetLogicalDriveStringsW: { args: [FFIType.u32, FFIType.ptr], returns: FFIType.u32 },
  GetDriveTypeW: { args: [FFIType.ptr], returns: FFIType.u32 },
  GetDiskFreeSpaceExW: { args: [FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.ptr], returns: FFIType.i32 },
  OpenProcess: { args: [FFIType.u32, FFIType.i32, FFIType.u32], returns: FFIType.u64 },
  GetStdHandle: { args: [FFIType.u32], returns: FFIType.u64 },
  GetConsoleMode: { args: [FFIType.u64, FFIType.ptr], returns: FFIType.i32 },
  SetConsoleMode: { args: [FFIType.u64, FFIType.u32], returns: FFIType.i32 },
  GetConsoleScreenBufferInfo: { args: [FFIType.u64, FFIType.ptr], returns: FFIType.i32 },
  GetConsoleOutputCP: { args: [], returns: FFIType.u32 },
  SetConsoleOutputCP: { args: [FFIType.u32], returns: FFIType.i32 },
}).symbols;

export const ntdll = dlopen("ntdll.dll", {
  NtQuerySystemInformation: { args: [FFIType.u32, FFIType.ptr, FFIType.u32, FFIType.ptr], returns: FFIType.i32 },
  NtQueryInformationProcess: { args: [FFIType.u64, FFIType.u32, FFIType.ptr, FFIType.u32, FFIType.ptr], returns: FFIType.i32 },
}).symbols;

export const advapi32 = dlopen("advapi32.dll", {
  RegGetValueW: {
    args: [FFIType.u64, FFIType.ptr, FFIType.ptr, FFIType.u32, FFIType.ptr, FFIType.ptr, FFIType.ptr],
    returns: FFIType.i32,
  },
  OpenProcessToken: { args: [FFIType.u64, FFIType.u32, FFIType.ptr], returns: FFIType.i32 },
  GetTokenInformation: { args: [FFIType.u64, FFIType.u32, FFIType.ptr, FFIType.u32, FFIType.ptr], returns: FFIType.i32 },
  GetLengthSid: { args: [FFIType.u64], returns: FFIType.u32 },
  LookupAccountSidW: {
    args: [FFIType.ptr, FFIType.u64, FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.ptr, FFIType.ptr],
    returns: FFIType.i32,
  },
}).symbols;

export const powrprof = dlopen("powrprof.dll", {
  CallNtPowerInformation: { args: [FFIType.u32, FFIType.ptr, FFIType.u32, FFIType.ptr, FFIType.u32], returns: FFIType.i32 },
}).symbols;

export const iphlpapi = dlopen("iphlpapi.dll", {
  GetIfTable2: { args: [FFIType.ptr], returns: FFIType.u32 },
  GetIfEntry2: { args: [FFIType.ptr], returns: FFIType.u32 },
  FreeMibTable: { args: [FFIType.ptr], returns: FFIType.void },
  GetIpAddrTable: { args: [FFIType.ptr, FFIType.ptr, FFIType.i32], returns: FFIType.u32 },
}).symbols;

// ------------------------------------------------------------------ File locking

export interface WinLock {
  close(): void;
}

/** Acquire a non-blocking exclusive lock on `path` via CreateFileW + LockFileEx. */
export function acquireFileLock(path: string): WinLock | null {
  const wp = wide(path);
  const h = k32.CreateFileW(
    wp,
    GENERIC_READ | GENERIC_WRITE,
    FILE_SHARE_READ | FILE_SHARE_WRITE,
    null,
    OPEN_ALWAYS,
    FILE_ATTRIBUTE_NORMAL,
    0n,
  );
  if (h === 0n || h === INVALID_HANDLE_VALUE) return null;
  const ov = new Uint8Array(32); // OVERLAPPED (32 bytes on x64), all zero
  const ok = k32.LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, ov);
  if (ok === 0) {
    k32.CloseHandle(h);
    return null;
  }
  let closed = false;
  return {
    close() {
      if (closed) return;
      closed = true;
      k32.UnlockFileEx(h, 0, 1, 0, ov);
      k32.CloseHandle(h);
    },
  };
}

// ------------------------------------------------------------------ Registry

export function regString(subkey: string, value: string): string | null {
  const wk = wide(subkey);
  const wv = wide(value);
  const buf = new Uint16Array(512);
  const sz = new Uint32Array([buf.byteLength]);
  const r = advapi32.RegGetValueW(HKEY_LOCAL_MACHINE, wk, wv, RRF_RT_REG_SZ, null, buf, sz);
  if (r !== 0) return null;
  return fromWide(buf).trim();
}

// ------------------------------------------------------------------ Process list

export interface WinProc {
  pid: number;
  ppid: number;
  name: string;
  start: number;
  cpuNs: number;
  mem: number;
  rd: number;
  wr: number;
  threads: number;
  handles: number;
  runnable: number;
}

const SPI_SIZE = 256;
const STI_SIZE = 80;

/** Read every process from NtQuerySystemInformation(SystemProcessInformation). */
export function scanProcs(state: { buf: Uint8Array }, cb: (p: WinProc) => void): boolean {
  if (state.buf.length < 512 * 1024) state.buf = new Uint8Array(512 * 1024);
  const ret = new Uint32Array(1);
  let ok = false;
  for (let tries = 0; tries < 5; tries++) {
    const st = ntdll.NtQuerySystemInformation(SystemProcessInformation, state.buf, state.buf.length, ret);
    if (st === STATUS_INFO_LENGTH_MISMATCH) {
      const want = Math.max(ret[0]!, state.buf.length);
      state.buf = new Uint8Array(Math.ceil((want * 5) / 4 / 8) * 8);
      continue;
    }
    ok = st === 0;
    break;
  }
  if (!ok) return false;

  const buf = state.buf;
  const basePtr = BigInt(ptr(buf));
  const dv = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  const total = buf.length;
  let off = 0;

  for (;;) {
    if (off + SPI_SIZE > total) break;
    const nextOff = dv.getUint32(off, true);
    const numThreads = dv.getUint32(off + 4, true);
    const pid = Number(dv.getBigUint64(off + 80, true));
    if (pid !== 0) {
      const imgLen = dv.getUint16(off + 56, true);
      const imgPtr = dv.getBigUint64(off + 64, true);
      let name = "";
      if (imgLen > 0 && imgPtr !== 0n) {
        const rel = Number(imgPtr - basePtr);
        if (rel >= 0 && rel + imgLen <= total) {
          name = Buffer.from(buf.buffer, buf.byteOffset + rel, imgLen).toString("utf16le");
        }
      }
      let runnable = 0;
      const t0 = off + SPI_SIZE;
      if (numThreads > 0 && t0 + numThreads * STI_SIZE <= total) {
        for (let k = 0; k < numThreads; k++) {
          const tState = dv.getUint32(t0 + k * STI_SIZE + 68, true);
          if (tState === 1 || tState === 2 || tState === 7) runnable++;
        }
      }
      const userTime = dv.getBigInt64(off + 40, true);
      const kernelTime = dv.getBigInt64(off + 48, true);
      const createTime = dv.getBigInt64(off + 32, true);
      const wsPriv = dv.getBigInt64(off + 8, true);
      const rd = dv.getBigInt64(off + 232, true);
      const wr = dv.getBigInt64(off + 240, true);
      cb({
        pid,
        ppid: Number(dv.getBigUint64(off + 88, true)),
        name,
        start: Number(createTime),
        cpuNs: Number(userTime + kernelTime) * 100,
        mem: wsPriv > 0n ? Number(wsPriv) : 0,
        rd: rd > 0n ? Number(rd) : 0,
        wr: wr > 0n ? Number(wr) : 0,
        threads: numThreads,
        handles: dv.getUint32(off + 96, true),
        runnable,
      });
    }
    if (nextOff === 0) break;
    off += nextOff;
  }
  return true;
}

const sidNameCache = new Map<string, string>();
const tokBuf = new Uint8Array(512);
const tokHandle = new BigUint64Array(1);
const tokRet = new Uint32Array(1);
const accName = new Uint16Array(128);
const accDom = new Uint16Array(128);
const accNn = new Uint32Array(1);
const accDn = new Uint32Array(1);
const accUse = new Uint32Array(1);

export function procUserOf(pid: number): string {
  const h = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
  if (h === 0n || h === INVALID_HANDLE_VALUE) return "";
  try {
    tokHandle[0] = 0n;
    if (advapi32.OpenProcessToken(h, TOKEN_QUERY, tokHandle) === 0 || tokHandle[0] === 0n) return "";
    const tok = tokHandle[0]!;
    try {
      tokRet[0] = 0;
      if (advapi32.GetTokenInformation(tok, TokenUser, tokBuf, tokBuf.length, tokRet) === 0) return "";
      const sidPtr = new DataView(tokBuf.buffer, tokBuf.byteOffset, 8).getBigUint64(0, true);
      if (sidPtr === 0n) return "";
      const slen = Math.min(advapi32.GetLengthSid(sidPtr), 256);
      let key = "";
      if (slen > 0) {
        const ab = toArrayBuffer(Number(sidPtr) as Pointer, 0, slen);
        key = Buffer.from(ab).toString("hex");
        const cached = sidNameCache.get(key);
        if (cached !== undefined) return cached;
      }
      accNn[0] = accName.length;
      accDn[0] = accDom.length;
      accUse[0] = 0;
      if (advapi32.LookupAccountSidW(null, sidPtr, accName, accNn, accDom, accDn, accUse) === 0) return "";
      const name = fromWide(accName, 0, accNn[0]!);
      if (key.length > 0) {
        if (sidNameCache.size >= 64) sidNameCache.clear();
        sidNameCache.set(key, name);
      }
      return name;
    } finally {
      k32.CloseHandle(tok);
    }
  } finally {
    k32.CloseHandle(h);
  }
}

let cmdScratch = new Uint8Array(4096);
const cmdRet = new Uint32Array(1);

export function procCmdline(pid: number): string {
  const h = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
  if (h === 0n || h === INVALID_HANDLE_VALUE) return "";
  try {
    for (let tries = 0; tries < 3; tries++) {
      cmdRet[0] = 0;
      const st = ntdll.NtQueryInformationProcess(h, ProcessCommandLineInformation, cmdScratch, cmdScratch.length, cmdRet);
      if (st === STATUS_INFO_LENGTH_MISMATCH || st === -2147483643 /* 0x80000005 */ || st === -1073741789 /* 0xC0000023 */) {
        const want = Math.max(cmdRet[0]! + 64, cmdScratch.length * 2);
        if (want > 1 << 20) return "";
        cmdScratch = new Uint8Array(Math.ceil(want / 8) * 8);
        continue;
      }
      if (st !== 0) return "";
      const dv = new DataView(cmdScratch.buffer, cmdScratch.byteOffset, 16);
      const len = dv.getUint16(0, true);
      const bufPtr = dv.getBigUint64(8, true);
      if (len === 0 || bufPtr === 0n) return "";
      const base = BigInt(ptr(cmdScratch));
      const rel = Number(bufPtr - base);
      if (rel >= 0 && rel + len <= cmdScratch.length) {
        return Buffer.from(cmdScratch.buffer, cmdScratch.byteOffset + rel, len).toString("utf16le").replace(/[\t\n\r]/g, " ");
      }
      return "";
    }
    return "";
  } finally {
    k32.CloseHandle(h);
  }
}

// ------------------------------------------------------------------ IPv4 addresses

export function ipv4Addrs(): Map<number, string> {
  const out = new Map<number, string>();
  const sz = new Uint32Array(1);
  iphlpapi.GetIpAddrTable(null, sz, 0);
  if (sz[0]! === 0) return out;
  const buf = new Uint8Array(sz[0]! + 64);
  sz[0] = buf.length;
  if (iphlpapi.GetIpAddrTable(buf, sz, 0) !== 0) return out;
  const dv = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  const count = dv.getUint32(0, true);
  // MIB_IPADDRROW is 24 bytes: dwAddr(0), dwIndex(4), ...
  for (let i = 0; i < count; i++) {
    const o = 4 + i * 24;
    if (o + 24 > buf.length) break;
    const idx = dv.getUint32(o + 4, true);
    if (!out.has(idx)) {
      const addr = `${buf[o]}.${buf[o + 1]}.${buf[o + 2]}.${buf[o + 3]}`;
      if (addr !== "0.0.0.0") out.set(idx, addr);
    }
  }
  return out;
}

// ------------------------------------------------------------------ Fixed drives

export interface WinDrive {
  root: string;
  size: bigint;
  avail: bigint;
  free: bigint;
}

export function listWinDrives(): WinDrive[] {
  const buf = new Uint16Array(512);
  const n = k32.GetLogicalDriveStringsW(buf.length, buf);
  if (n === 0 || n > buf.length) return [];
  const out: WinDrive[] = [];
  const avail = new BigUint64Array(1);
  const total = new BigUint64Array(1);
  const free = new BigUint64Array(1);
  let i = 0;
  while (i < n) {
    let e = i;
    while (e < n && buf[e] !== 0) e++;
    if (e === i) break;
    const root = fromWide(buf, i, e - i);
    const w = wide(root);
    if (k32.GetDriveTypeW(w) === DRIVE_FIXED) {
      if (k32.GetDiskFreeSpaceExW(w, avail, total, free) !== 0) {
        out.push({ root, size: total[0]!, avail: avail[0]!, free: free[0]! });
      }
    }
    i = e + 1;
  }
  return out;
}

// ------------------------------------------------------------------ Console VT mode

let savedInMode = -1;
let savedOutMode = -1;
let savedCp = 0;

function getMode(h: bigint): number | null {
  if (h === 0n || h === INVALID_HANDLE_VALUE) return null;
  const m = new Uint32Array(1);
  return k32.GetConsoleMode(h, m) !== 0 ? m[0]! : null;
}

export function isConsoleOut(): boolean {
  return getMode(k32.GetStdHandle(STD_OUTPUT_HANDLE)) !== null;
}

export function consoleEnter(): void {
  const hi = k32.GetStdHandle(STD_INPUT_HANDLE);
  const ho = k32.GetStdHandle(STD_OUTPUT_HANDLE);
  const mi = getMode(hi);
  if (mi !== null) {
    if (savedInMode < 0) savedInMode = mi;
    const raw = ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_PROCESSED_INPUT | ENABLE_EXTENDED_FLAGS;
    k32.SetConsoleMode(hi, raw);
  }
  const mo = getMode(ho);
  if (mo !== null) {
    if (savedOutMode < 0) savedOutMode = mo;
    k32.SetConsoleMode(ho, mo | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN);
    const cp = k32.GetConsoleOutputCP();
    if (cp !== CP_UTF8) {
      if (savedCp === 0) savedCp = cp;
      k32.SetConsoleOutputCP(CP_UTF8);
    }
  }
}

export function consoleLeave(): void {
  if (savedInMode >= 0) {
    k32.SetConsoleMode(k32.GetStdHandle(STD_INPUT_HANDLE), savedInMode);
    savedInMode = -1;
  }
  if (savedOutMode >= 0) {
    k32.SetConsoleMode(k32.GetStdHandle(STD_OUTPUT_HANDLE), savedOutMode);
    savedOutMode = -1;
  }
  if (savedCp !== 0) {
    k32.SetConsoleOutputCP(savedCp);
    savedCp = 0;
  }
}

export function consoleSize(): [number, number] | null {
  const ho = k32.GetStdHandle(STD_OUTPUT_HANDLE);
  if (ho === 0n || ho === INVALID_HANDLE_VALUE) return null;
  const info = new Uint8Array(24);
  if (k32.GetConsoleScreenBufferInfo(ho, info) === 0) return null;
  const dv = new DataView(info.buffer);
  const left = dv.getInt16(10, true);
  const top = dv.getInt16(12, true);
  const right = dv.getInt16(14, true);
  const bottom = dv.getInt16(16, true);
  const w = right - left + 1;
  const h = bottom - top + 1;
  return w > 0 && h > 0 ? [w, h] : null;
}

export { read, toArrayBuffer, ptr };
