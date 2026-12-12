// OS helpers: files, time, formatting. Mirrors testlangs/zig/src/sys.zig.
//
// Integers: timestamps and stored values are JS numbers (exact up to 2^53).
// Where the Zig code takes i64 input from disk or the network and must
// saturate, the helpers below take that into account (see satI64).
import * as fs from "node:fs";
import * as os from "node:os";

export const isLinux = process.platform === "linux";
export const isMacos = process.platform === "darwin";
export const isWindows = process.platform === "win32";

export const I64_MAX = 9223372036854775807n;
export const I64_MIN = -9223372036854775808n;
/** 2^63 as a double (both maxInt(i64) and -minInt(i64) round to it). */
export const TWO63 = 9223372036854775808;
export const I32_MIN = -2147483648;
export const I32_MAX = 2147483647;
export const U32_MAX = 4294967295;

export class SysError extends Error {
  constructor(public code: string, msg?: string) {
    super(msg ?? code);
  }
}

/** Zig error name for a node fs error code. */
export function errName(e: unknown): string {
  const code = (e as { code?: string })?.code;
  if (code === "ENOENT") return "NotFound";
  if (code === "EEXIST") return "Exists";
  if (code === "EACCES" || code === "EPERM") return "Access";
  if (e instanceof SysError) return e.code;
  if (e instanceof Error && /^[A-Z][A-Za-z]+$/.test(e.message)) return e.message;
  return "Sys";
}

export function isNotFound(e: unknown): boolean {
  return (e as { code?: string })?.code === "ENOENT";
}

// ---------------------------------------------------------------- files

export function readFile(path: string, max = 1 << 30): Buffer {
  const b = fs.readFileSync(path);
  if (b.length > max) throw new SysError("Sys", "file too large");
  return b;
}

/** Read a small file (sysfs attribute); trimmed text, or null. */
export function readSmall(path: string): string | null {
  try {
    return fs.readFileSync(path, "latin1").replace(/^[ \t\r\n]+|[ \t\r\n]+$/g, "");
  } catch {
    return null;
  }
}

export function readText(path: string): string | null {
  try {
    return fs.readFileSync(path, "latin1");
  } catch {
    return null;
  }
}

export function mkdirp(path: string): void {
  fs.mkdirSync(path, { recursive: true, mode: 0o700 });
}

const F_FULLFSYNC = 51;
let fcntlFn: ((fd: number, cmd: number) => number) | null = null;

/**
 * Make a file's data and metadata durable, like fs.fsyncSync (which is a
 * plain fsync() in Bun). On macOS fsync() only hands the data to the drive,
 * which may keep it in its write cache; F_FULLFSYNC also flushes that cache.
 * It falls back to fsync() where the file system does not support it.
 */
export function fsync(fd: number): void {
  if (isMacos) {
    if (fcntlFn === null) {
      const ffi = require("bun:ffi") as typeof import("bun:ffi");
      fcntlFn = ffi.dlopen("/usr/lib/libSystem.B.dylib", { fcntl: { args: [ffi.FFIType.i32, ffi.FFIType.i32], returns: ffi.FFIType.i32 } }).symbols.fcntl as (fd: number, cmd: number) => number;
    }
    if (fcntlFn(fd, F_FULLFSYNC) === 0) return;
  }
  fs.fsyncSync(fd);
}

export function fsyncDir(dir: string): void {
  if (isWindows) return;
  let fd = -1;
  try {
    fd = fs.openSync(dir, "r");
    fsync(fd);
  } catch {
    // some filesystems refuse fsync on directories
  } finally {
    if (fd >= 0) fs.closeSync(fd);
  }
}

/** Write `data` to dir/name atomically: temp file, fsync, rename, fsync dir. */
export function writeAtomic(dir: string, name: string, data: Uint8Array | string): void {
  const tmp = `${dir}/.tmp-${name}`;
  const final = `${dir}/${name}`;
  const fd = fs.openSync(tmp, "w", 0o600);
  try {
    try {
      writeAllFd(fd, typeof data === "string" ? Buffer.from(data) : data);
      fsync(fd);
    } finally {
      fs.closeSync(fd);
    }
    fs.renameSync(tmp, final);
  } catch (e) {
    try {
      fs.unlinkSync(tmp);
    } catch {}
    throw e;
  }
  fsyncDir(dir);
}

export function writeAllFd(fd: number, data: Uint8Array): void {
  let off = 0;
  while (off < data.length) {
    try {
      off += fs.writeSync(fd, data, off, data.length - off);
    } catch (e) {
      if ((e as { code?: string }).code === "EAGAIN") {
        Bun.sleepSync(1);
        continue;
      }
      throw e;
    }
  }
}

export function unlink(path: string): void {
  try {
    fs.unlinkSync(path);
  } catch {}
}

export function exists(path: string): boolean {
  try {
    fs.accessSync(path);
    return true;
  } catch {
    return false;
  }
}

export function fileSize(path: string): number | null {
  try {
    return fs.statSync(path).size;
  } catch {
    return null;
  }
}

export function mtimeNs(path: string): bigint | null {
  try {
    return fs.statSync(path, { bigint: true }).mtimeNs;
  } catch {
    return null;
  }
}

/** Directory entry names (without . and ..), or null if it can't be opened. */
/** Directory entries in readdir(3) order (like the Zig DirIter; not sorted). */
export function listDir(path: string): string[] | null {
  let d: fs.Dir;
  try {
    d = fs.opendirSync(path);
  } catch {
    return null;
  }
  const out: string[] = [];
  try {
    for (;;) {
      const e = d.readSync();
      if (e === null) break;
      out.push(e.name);
    }
  } catch {
  } finally {
    d.closeSync();
  }
  return out;
}

export function openRead(path: string): number {
  try {
    return fs.openSync(path, "r");
  } catch {
    return -1;
  }
}

export function closeFd(fd: number): void {
  if (fd < 0) return;
  try {
    fs.closeSync(fd);
  } catch {}
}

/** One pread at offset 0; null on error. /proc stat, io and status are
 * generated whole on each read, so a buffer big enough gets all of it, and a
 * second read at the end would only make the kernel render it again (Zig's
 * sys.preadOnce). */
export function preadOnce(fd: number, buf: Uint8Array): number | null {
  if (fd < 0) return null;
  try {
    return fs.readSync(fd, buf, 0, buf.length, 0);
  } catch {
    return null;
  }
}

/** pread from offset 0 until EOF or `buf` is full; null on error. */
export function preadAll(fd: number, buf: Uint8Array): number | null {
  if (fd < 0) return null;
  let n = 0;
  try {
    while (n < buf.length) {
      const r = fs.readSync(fd, buf, n, buf.length - n, n);
      if (r === 0) break;
      n += r;
    }
  } catch {
    return null;
  }
  return n;
}

// ---------------------------------------------------------------- time

export function now(): number {
  return Math.floor(Date.now() / 1000);
}

export function nowNs(): bigint {
  return BigInt(Date.now()) * 1000000n;
}

/** Monotonic nanoseconds since boot (CLOCK_MONOTONIC / mach_absolute_time). */
/** Monotonic nanoseconds. Bun's hrtime starts near 0 at process start, so a
 * constant offset (~13 days) keeps "last run at 0 = never" checks true at
 * startup, as with CLOCK_MONOTONIC (time since boot) in the Zig version. */
const MONO_BASE = 2 ** 50;
export function monoNs(): number {
  return MONO_BASE + Number(process.hrtime.bigint());
}

export function sleepMs(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

export function getenv(name: string): string | undefined {
  const v = process.env[name];
  return v === undefined ? undefined : v;
}

export function hostname(): string {
  let h = "localhost";
  try {
    h = os.hostname();
  } catch {}
  const dot = h.indexOf(".");
  return dot >= 0 ? h.slice(0, dot) : h;
}

/** First IPv4 address of interface `name`, or null. */
export function ipv4Of(name: string): string | null {
  const ifs = os.networkInterfaces()[name];
  if (!ifs) return null;
  for (const a of ifs) if (a.family === "IPv4") return a.address;
  return null;
}

/** True when `addr` ("host:port" or "host") names this machine. */
export function isLocalAddr(addr: string): boolean {
  const i = addr.lastIndexOf(":");
  const host = i >= 0 ? addr.slice(0, i) : addr;
  if (host === "localhost" || host.startsWith("127.")) return true;
  const all = os.networkInterfaces();
  for (const k of Object.keys(all)) {
    for (const a of all[k] ?? []) if (a.family === "IPv4" && a.address === host) return true;
  }
  return false;
}

// ---------------------------------------------------------------- numbers

/** Float to i64 that cannot panic: NaN is 0, out-of-range values saturate.
 * Returns a number (values beyond 2^53 are the nearest double). */
export function satI64(v: number): number {
  if (Number.isNaN(v)) return 0;
  if (v >= TWO63) return TWO63;
  if (v <= -TWO63) return -TWO63;
  return Math.trunc(v);
}

/** Float to usize clamped to [0, max] (NaN is 0). */
export function clampUsize(v: number, max: number): number {
  if (Number.isNaN(v) || v <= 0) return 0;
  if (v >= max) return max;
  return Math.trunc(v);
}

export function clamp(v: number, lo: number, hi: number): number {
  return v < lo ? lo : v > hi ? hi : v;
}

/** Times outside ±2^62 s cannot be real and would overflow slot arithmetic. */
export const SANE_TIME = 4611686018427387904; // 2^62
export function saneTime(t: number): boolean {
  return t > -SANE_TIME && t < SANE_TIME;
}
export function saneTimeBig(t: bigint): boolean {
  return t > -(1n << 62n) && t < 1n << 62n;
}

/** Zig `@mod` for numbers (result has the sign of the divisor). */
export function mod(a: number, b: number): number {
  const r = a % b;
  return r !== 0 && r < 0 !== b < 0 ? r + b : r;
}

/** Zig `@divFloor`. */
export function divFloor(a: number, b: number): number {
  return Math.floor(a / b);
}

/** Parse a decimal integer the way std.fmt.parseInt(T, s, 10) does: optional
 * sign, digits (underscores allowed between digits), range-checked. */
export function parseIntZ(s: string, lo: bigint, hi: bigint): bigint | null {
  const f = parseSmallInt(s);
  if (f !== null) {
    const b = BigInt(f);
    return b < lo || b > hi ? null : b;
  }
  return parseIntZBig(s, lo, hi);
}

/** Fast path of parseIntZ: an optional sign and 1 to 15 plain digits (exact
 * as a double), else null (the caller takes the BigInt path, which also
 * handles underscores and rejects what is malformed). A BigInt step per digit
 * was the import's largest cost (one call per CSV field). */
export function parseSmallInt(s: string): number | null {
  const n = s.length;
  if (n === 0 || n > 16) return null;
  let i = 0;
  const c0 = s.charCodeAt(0);
  if (c0 === 43 || c0 === 45) i = 1;
  if (i >= n || n - i > 15) return null;
  let v = 0;
  for (; i < n; i++) {
    const c = s.charCodeAt(i);
    if (c < 48 || c > 57) return null;
    v = v * 10 + (c - 48);
  }
  return c0 === 45 && v !== 0 ? -v : v;
}

/** parseIntZ(s, I64_MIN, I64_MAX) as a number (the nearest double above 2^53). */
export function parseI64Num(s: string): number | null {
  const f = parseSmallInt(s);
  if (f !== null) return f;
  const v = parseIntZBig(s, I64_MIN, I64_MAX);
  return v === null ? null : Number(v);
}

function parseIntZBig(s: string, lo: bigint, hi: bigint): bigint | null {
  if (s.length === 0) return null;
  let i = 0;
  let neg = false;
  if (s[0] === "+" || s[0] === "-") {
    neg = s[0] === "-";
    i = 1;
  }
  if (i >= s.length) return null;
  let v = 0n;
  let prevUnderscore = true;
  for (; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c === 95) {
      if (prevUnderscore) return null;
      prevUnderscore = true;
      continue;
    }
    if (c < 48 || c > 57) return null;
    v = v * 10n + BigInt(c - 48);
    prevUnderscore = false;
    if (v > 18446744073709551616n) return null;
  }
  if (prevUnderscore) return null;
  if (neg) v = -v;
  if (v < lo || v > hi) return null;
  return v;
}

export function parseI64(s: string): bigint | null {
  return parseIntZ(s, I64_MIN, I64_MAX);
}
export function parseU32(s: string): number | null {
  const v = parseIntZ(s, 0n, 4294967295n);
  return v === null ? null : Number(v);
}
export function parseU8(s: string): number | null {
  const v = parseIntZ(s, 0n, 255n);
  return v === null ? null : Number(v);
}
export function parseUsize(s: string): number | null {
  const v = parseIntZ(s, 0n, 18446744073709551615n);
  return v === null ? null : Number(v);
}

/** std.fmt.parseFloat: decimal or "inf"/"nan" (case-insensitive), hex floats. */
export function parseFloatZ(s: string): number | null {
  if (s.length === 0) return null;
  const t = s.toLowerCase();
  const body = t[0] === "+" || t[0] === "-" ? t.slice(1) : t;
  const neg = t[0] === "-";
  if (body === "inf" || body === "infinity") return neg ? -Infinity : Infinity;
  if (body === "nan") return NaN;
  if (/^0x/.test(body)) {
    const m = /^0x([0-9a-f_]*)(?:\.([0-9a-f_]*))?(?:p([+-]?[0-9]+))?$/.exec(body);
    if (!m) return null;
    const ip = (m[1] ?? "").replace(/_/g, "");
    const fp = (m[2] ?? "").replace(/_/g, "");
    if (ip.length + fp.length === 0) return null;
    let v = 0;
    for (const ch of ip) v = v * 16 + parseInt(ch, 16);
    let sc = 1 / 16;
    for (const ch of fp) {
      v += parseInt(ch, 16) * sc;
      sc /= 16;
    }
    v *= Math.pow(2, Number(m[3] ?? "0"));
    return neg ? -v : v;
  }
  if (!/^(?:[0-9][0-9_]*)?(?:\.[0-9_]*)?(?:e[+-]?[0-9_]+)?$/.test(body)) return null;
  if (!/[0-9]/.test(body.split("e")[0] ?? "")) return null;
  const v = Number(body.replace(/_/g, ""));
  if (Number.isNaN(v)) return null;
  return neg ? -v : v;
}

// ---------------------------------------------------------------- utf-8

const enc = new TextEncoder();
const dec = new TextDecoder();

export function utf8(s: string): Uint8Array {
  return enc.encode(s);
}
export function fromUtf8(b: Uint8Array): string {
  return dec.decode(b);
}
/** Decode bytes as the Zig TUI shows them: each byte of an invalid or
 * truncated sequence becomes one U+FFFD (term.Screen.text). */
export function zdec(b: Uint8Array): string {
  let ascii = true;
  for (let i = 0; i < b.length; i++)
    if (b[i]! >= 0x80) {
      ascii = false;
      break;
    }
  if (ascii) return Buffer.from(b.buffer, b.byteOffset, b.length).toString("latin1");
  let out = "";
  let i = 0;
  while (i < b.length) {
    const c0 = b[i]!;
    let cp = 0xfffd;
    let l = 1;
    const sl = c0 < 0x80 ? 1 : (c0 & 0xe0) === 0xc0 ? 2 : (c0 & 0xf0) === 0xe0 ? 3 : (c0 & 0xf8) === 0xf0 ? 4 : 0;
    if (sl === 1) cp = c0;
    else if (sl > 1 && i + sl <= b.length) {
      let v = sl === 2 ? c0 & 0x1f : sl === 3 ? c0 & 0x0f : c0 & 0x07;
      let ok = true;
      for (let k = 1; k < sl; k++) {
        const cb = b[i + k]!;
        if ((cb & 0xc0) !== 0x80) {
          ok = false;
          break;
        }
        v = (v << 6) | (cb & 0x3f);
      }
      if (ok) {
        if (sl === 2 && v < 0x80) ok = false;
        else if (sl === 3 && (v < 0x800 || (v >= 0xd800 && v <= 0xdfff))) ok = false;
        else if (sl === 4 && (v < 0x10000 || v > 0x10ffff)) ok = false;
      }
      if (ok) {
        cp = v;
        l = sl;
      }
    }
    out += String.fromCodePoint(cp);
    i += l;
  }
  return out;
}

export function byteLen(s: string): number {
  return Buffer.byteLength(s, "utf8");
}

/** The longest prefix of `s` of at most `max` bytes that does not end in the
 * middle of a UTF-8 sequence. */
export function utf8Prefix(s: string, max: number): string {
  const b = Buffer.from(s, "utf8");
  if (b.length <= max) return s;
  let n = max;
  while (n > 0 && ((b[n] ?? 0) & 0xc0) === 0x80) n -= 1;
  return b.subarray(0, n).toString("utf8");
}

/** `s` kept to `max` UTF-8 bytes (Zig's sys.fmtCut into a `max`-byte
 * buffer): text that does not fit is cut rather than dropped, to the longest
 * prefix that ends on a UTF-8 boundary and leaves room for "…" (3 bytes),
 * then "…". Under 3 bytes only the cut prefix is kept. */
export function fmtCut(max: number, s: string): string {
  if (s.length * 3 <= max || byteLen(s) <= max) return s;
  if (max < 3) return utf8Prefix(utf8Prefix(s, max), max - 1);
  return `${utf8Prefix(s, max - 3)}\u2026`;
}

// ---------------------------------------------------------------- output

/** Buffered stdout writer for CLI output. */
export class Out {
  private parts: string[] = [];
  private n = 0;
  constructor(public fd = 1) {}
  write(s: string): void {
    this.parts.push(s);
    this.n += s.length;
    // 64 KiB of output per write(2), as every port (counted in UTF-16
    // units: the export is ASCII, so that is bytes)
    if (this.n >= 65536) this.flush();
  }
  print(s: string): void {
    this.write(s);
  }
  flush(): void {
    if (this.parts.length === 0) return;
    const s = this.parts.join("");
    this.parts = [];
    this.n = 0;
    try {
      writeAllFd(this.fd, Buffer.from(s, "utf8"));
    } catch {}
  }
}

export function eprint(s: string): void {
  try {
    writeAllFd(2, Buffer.from(s, "utf8"));
  } catch {}
}

// ---------------------------------------------------------------- durations & times

/** Parse a duration like 30s, 15m, 12h, 7d, 2w, 3mo, 1y -> seconds. */
export function parseDuration(s: string): number | null {
  if (s.length === 0) return null;
  let i = 0;
  while (i < s.length && s.charCodeAt(i) >= 48 && s.charCodeAt(i) <= 57) i++;
  if (i === 0) return null;
  const n = parseI64(s.slice(0, i));
  if (n === null) return null;
  const unit = s.slice(i);
  let mult: bigint;
  if (unit === "" || unit === "s") mult = 1n;
  else if (unit === "m" || unit === "min") mult = 60n;
  else if (unit === "h") mult = 3600n;
  else if (unit === "d") mult = 86400n;
  else if (unit === "w") mult = 7n * 86400n;
  else if (unit === "mo") mult = 30n * 86400n;
  else if (unit === "y") mult = 365n * 86400n;
  else return null;
  const v = n * mult;
  if (v > I64_MAX || v < I64_MIN) return null;
  return Number(v);
}

export interface Tm {
  sec: number;
  min: number;
  hour: number;
  mday: number;
  mon: number; // 0..11
  year: number; // years since 1900
  wday: number;
  yday: number;
}

/** localtime_r, with years clamped to 0..9999. */
export function localTm(t: number): Tm {
  const tt = clamp(t, -62_167_219_200 + 86400, 253_402_300_799 - 86400);
  const d = new Date(tt * 1000);
  const start = new Date(d.getFullYear(), 0, 1);
  const yday = Math.round((new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime() - start.getTime()) / 86400000);
  return {
    sec: d.getSeconds(),
    min: d.getMinutes(),
    hour: d.getHours(),
    mday: d.getDate(),
    mon: d.getMonth(),
    year: d.getFullYear() - 1900,
    wday: d.getDay(),
    yday,
  };
}

export function pad0(v: number, w: number): string {
  return String(v).padStart(w, "0");
}

/** "2026-12-06 14:05" in local time. */
export function fmtLocal(t: number): string {
  const tm = localTm(t);
  return `${pad0(tm.year + 1900, 4)}-${pad0(tm.mon + 1, 2)}-${pad0(tm.mday, 2)} ${pad0(tm.hour, 2)}:${pad0(tm.min, 2)}`;
}

function parseCInt(s: string): number | null {
  const v = parseIntZ(s, -2147483648n, 2147483647n);
  return v === null ? null : Number(v);
}

/** Parse an absolute time: epoch seconds, "YYYY-MM-DD", "YYYY-MM-DDTHH:MM[:SS]" (local). */
export function parseTime(s: string, nowS: number): number | null {
  const d = parseDuration(s);
  if (d !== null) {
    if (!/[smhdwy]/.test(s) && d > 1_000_000_000) return d;
    return nowS - d;
  }
  if (s.length < 10 || s[4] !== "-" || s[7] !== "-") return null;
  const y = parseCInt(s.slice(0, 4));
  const mo = parseCInt(s.slice(5, 7));
  const md = parseCInt(s.slice(8, 10));
  if (y === null || mo === null || md === null) return null;
  let h = 0,
    mi = 0,
    se = 0;
  if (s.length >= 16 && (s[10] === "T" || s[10] === " ")) {
    const hh = parseCInt(s.slice(11, 13));
    const mm = parseCInt(s.slice(14, 16));
    if (hh === null || mm === null) return null;
    h = hh;
    mi = mm;
    if (s.length >= 19) se = parseCInt(s.slice(17, 19)) ?? 0;
  }
  const dt = new Date(y, mo - 1, md, h, mi, se);
  if (y >= 0 && y < 100) dt.setFullYear(y);
  return Math.floor(dt.getTime() / 1000);
}

export function humanBytes(n: number): string {
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let v = n;
  let i = 0;
  while (Math.abs(v) >= 1024 && i + 1 < units.length) {
    v /= 1024;
    i++;
  }
  if (i === 0) return `${fmtD(v, 0)} B`;
  return `${fmtD(v, 1)} ${units[i]}`;
}

// ---------------------------------------------------------------- Zig float formatting

/** Shortest round-trip decimal digits of |v| (v finite, > 0): digits string
 * without trailing zeros and the exponent e such that value = digits * 10^e. */
function shortest(v: number, f32 = false): { m: string; e: number } {
  let s = v.toExponential(); // shortest round-trip digits
  if (f32) {
    // shortest digits that round-trip through f32 (Zig formats an f32 that way)
    for (let p = 1; p <= 9; p++) {
      const t = v.toExponential(p - 1);
      if (Math.fround(Number(t)) === v) {
        s = t;
        break;
      }
    }
  }
  const ei = s.indexOf("e");
  let digits = s.slice(0, ei).replace(".", "");
  const exp = Number(s.slice(ei + 1));
  let nd = digits.length;
  while (nd > 1 && digits[nd - 1] === "0") nd--;
  digits = digits.slice(0, nd);
  if (digits === "0") return { m: "0", e: 0 };
  return { m: digits, e: exp - (nd - 1) };
}

/** Format like Zig's `{d}` (prec < 0) or `{d:.N}`: shortest round-trip digits
 * in decimal notation, then (for a precision) half-up rounding on those digits. */
export function fmtD(v: number, prec = -1, f32 = false): string {
  // Fast path: JS's own shortest round-trip digits are the same digits, and
  // in this range String() writes them in plain decimal notation as Zig does
  // (-0 and exponent notation outside it take the general path).
  if (prec < 0 && !f32) {
    const a = v < 0 ? -v : v;
    if (a >= 1e-6 && a < 1e21) return String(v);
    if (v === 0 && !Object.is(v, -0)) return "0";
  }
  if (Number.isNaN(v)) return "nan";
  if (!Number.isFinite(v)) return v < 0 ? "-inf" : "inf";
  const neg = v < 0 || Object.is(v, -0);
  let { m, e } = v === 0 ? { m: "0", e: 0 } : shortest(Math.abs(v), f32);
  let olen = m.length;
  if (prec >= 0) {
    let roundDigit = 0;
    if (e > 0) roundDigit = olen - 1 + prec + e;
    else {
      const minExp = -e;
      if (prec + olen > minExp) roundDigit = prec + olen - minExp;
    }
    if (roundDigit < olen) {
      // drop digits after the rounding digit
      const drop = olen - (roundDigit + 1);
      m = m.slice(0, olen - drop);
      e += drop;
      const last = m.charCodeAt(m.length - 1) - 48;
      if (last >= 5) {
        // (Zig's power-of-ten check never fires: it only matches 0)
        m = incDigits(m.length > 1 ? m.slice(0, -1) : "0");
        e += 1;
      }
    }
    olen = m.length;
  }
  let out = neg ? "-" : "";
  const dp = e + olen;
  if (dp <= 0) {
    let s = "0.";
    const dpi = s.length;
    s += "0".repeat(-dp) + m;
    if (prec >= 0) {
      const written = s.length - dpi;
      if (written < prec) s += "0".repeat(prec - written);
      s = s.slice(0, dpi + prec - (prec === 0 ? 1 : 0));
    }
    out += s;
  } else if (dp >= olen) {
    out += m + "0".repeat(dp - olen);
    if (prec > 0) out += "." + "0".repeat(prec);
  } else {
    let s = m.slice(0, dp) + ".";
    const dpi = s.length;
    s += m.slice(dp);
    if (prec >= 0) {
      const written = olen - dp;
      if (written < prec) s += "0".repeat(prec - written);
      s = s.slice(0, dpi + prec - (prec === 0 ? 1 : 0));
    }
    out += s;
  }
  return out;
}

/** A decimal digit string (no leading zeros, or "0") plus one, exactly:
 * the carry runs over the trailing nines (no BigInt). */
function incDigits(d: string): string {
  let j = d.length - 1;
  while (j >= 0 && d.charCodeAt(j) === 57) j--;
  const zeros = "0".repeat(d.length - 1 - j);
  if (j < 0) return "1" + zeros;
  return d.slice(0, j) + String.fromCharCode(d.charCodeAt(j) + 1) + zeros;
}

/** Zig `{d:.N}` of an f32 value. */
export function fmtF32(v: number, prec = -1): string {
  return fmtD(Math.fround(v), prec, true);
}

/** Pad to `w` columns: `<` left-aligns (pad right), `>` right-aligns. Zig pads
 * by code points. */
export function padL(s: string, w: number): string {
  const n = [...s].length;
  return n >= w ? s : s + " ".repeat(w - n);
}
export function padR(s: string, w: number): string {
  const n = [...s].length;
  return n >= w ? s : " ".repeat(w - n) + s;
}
