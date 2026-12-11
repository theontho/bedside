// Column codec: integer series -> compact bytes. See docs/FORMAT.md.
//
// Values are i64 in the format. Here a decoded column is a Float64Array:
// every value the daemon writes is within i32, so doubles hold them exactly.
// The decoder does its wrapping i64 arithmetic exactly (falling back to BigInt
// when a corrupt but CRC-valid column leaves the 2^53 range) and only rounds
// the final value to a double, the same conversion Zig does with
// @floatFromInt before printing or averaging.

/** Missing value marker inside columns (minInt(i64) as a double). */
export const MISSING = -9223372036854775808;

export const Mode = { empty: 0, constant: 1, frame: 2, delta: 3, dod: 4 } as const;

export class Corrupt extends Error {
  constructor() {
    super("Corrupt");
  }
}
const CORRUPT = new Corrupt();
export function corrupt(): never {
  throw CORRUPT;
}

const TWO32 = 4294967296;
const SAFE = 9007199254740992; // 2^53

// ---------------------------------------------------------------- CRC32

const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    t[i] = c >>> 0;
  }
  return t;
})();

/** CRC-32 (IEEE, zlib's). Bun's native crc32 is the same function, about
 * 80 times faster than the table loop below (0.5 ms against 39 ms for 4 MB);
 * every query checks the CRC of each chunk it reads. */
export function crc32(data: Uint8Array, start = 0, end = data.length): number {
  if (typeof Bun !== "undefined") return Bun.hash.crc32(start === 0 && end === data.length ? data : data.subarray(start, end));
  let c = 0xffffffff;
  for (let i = start; i < end; i++) c = CRC_TABLE[(c ^ data[i]!) & 0xff]! ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

/** Typed arrays use the host's byte order; the formats are little-endian. */
export const HOST_LE = new Uint8Array(new Uint32Array([1]).buffer)[0] === 1;

// ---------------------------------------------------------------- zigzag

export function zigzagBig(v: bigint): bigint {
  return BigInt.asUintN(64, (v << 1n) ^ (v >> 63n));
}
export function unzigzagBig(u: bigint): bigint {
  return BigInt.asIntN(64, (u >> 1n) ^ -(u & 1n));
}
/** zigzag for |v| < 2^52 (result < 2^53). */
export function zigzag(v: number): number {
  return v >= 0 ? v * 2 : -v * 2 - 1;
}
/** unzigzag for u < 2^53. */
export function unzigzag(u: number): number {
  return u % 2 === 0 ? u / 2 : -(u + 1) / 2;
}

// ---------------------------------------------------------------- Buf

/** Growable byte buffer. */
export class Buf {
  buf: Uint8Array;
  len = 0;
  private dv: DataView;
  constructor(cap = 256) {
    this.buf = new Uint8Array(cap);
    this.dv = new DataView(this.buf.buffer);
  }
  private grow(extra: number): void {
    const need = this.len + extra;
    if (need <= this.buf.length) return;
    let cap = this.buf.length * 2;
    while (cap < need) cap *= 2;
    const nb = new Uint8Array(cap);
    nb.set(this.buf.subarray(0, this.len));
    this.buf = nb;
    this.dv = new DataView(nb.buffer);
  }
  items(): Uint8Array {
    return this.buf.subarray(0, this.len);
  }
  clear(): void {
    this.len = 0;
  }
  byte(v: number): void {
    this.grow(1);
    this.buf[this.len++] = v & 0xff;
  }
  bytes(v: Uint8Array): void {
    this.grow(v.length);
    this.buf.set(v, this.len);
    this.len += v.length;
  }
  /** Unsigned LEB128 of a non-negative number (< 2^64) or bigint. */
  varint(v: number | bigint): void {
    if (typeof v === "bigint") {
      let x = BigInt.asUintN(64, v);
      this.grow(10);
      while (x >= 0x80n) {
        this.buf[this.len++] = Number(x & 0x7fn) | 0x80;
        x >>= 7n;
      }
      this.buf[this.len++] = Number(x);
      return;
    }
    this.grow(10);
    let x = v;
    while (x >= 0x80) {
      this.buf[this.len++] = (x % 128) | 0x80;
      x = Math.floor(x / 128);
    }
    this.buf[this.len++] = x;
  }
  svarint(v: number): void {
    if (Math.abs(v) < 4503599627370496) this.varint(zigzag(v));
    else this.varint(zigzagBig(BigInt(v)));
  }
  u16(v: number): void {
    this.grow(2);
    this.dv.setUint16(this.len, v, true);
    this.len += 2;
  }
  u32(v: number): void {
    this.grow(4);
    this.dv.setUint32(this.len, v >>> 0, true);
    this.len += 4;
  }
  i32(v: number): void {
    this.grow(4);
    this.dv.setInt32(this.len, v, true);
    this.len += 4;
  }
  /** Append i32 words little-endian: one copy on a little-endian host
   * (DataView.setInt32 per word cost the daemon about 0.25 s per export). */
  i32s(a: Int32Array): void {
    if (HOST_LE) {
      this.bytes(new Uint8Array(a.buffer, a.byteOffset, a.byteLength));
      return;
    }
    for (let i = 0; i < a.length; i++) this.i32(a[i]!);
  }
  i64(v: number | bigint): void {
    this.grow(8);
    this.dv.setBigInt64(this.len, typeof v === "bigint" ? v : BigInt(v), true);
    this.len += 8;
  }
  u64Parts(lo: number, hi: number): void {
    this.grow(8);
    this.dv.setUint32(this.len, lo >>> 0, true);
    this.dv.setUint32(this.len + 4, hi >>> 0, true);
    this.len += 8;
  }
  f64(v: number): void {
    this.grow(8);
    this.dv.setFloat64(this.len, v, true);
    this.len += 8;
  }
  /** Patch a u32 at `at`. */
  putU32(at: number, v: number): void {
    this.dv.setUint32(at, v >>> 0, true);
  }
  /** Length-prefixed (varint) string. */
  str(s: string | Uint8Array): void {
    const b = typeof s === "string" ? Buffer.from(s, "utf8") : s;
    this.varint(b.length);
    this.bytes(b);
  }
  /** Copy of the contents. */
  toBytes(): Uint8Array {
    return this.buf.slice(0, this.len);
  }
}

// ---------------------------------------------------------------- Reader

const dec = new TextDecoder();

/** Bounds-checked reader over a byte slice; throws Corrupt. */
export class Reader {
  pos = 0;
  private dv: DataView;
  constructor(public data: Uint8Array) {
    this.dv = new DataView(data.buffer, data.byteOffset, data.byteLength);
  }
  rest(): number {
    return this.data.length - this.pos;
  }
  byte(): number {
    if (this.pos >= this.data.length) corrupt();
    return this.data[this.pos++]!;
  }
  take(n: number): Uint8Array {
    if (n > this.rest()) corrupt();
    this.pos += n;
    return this.data.subarray(this.pos - n, this.pos);
  }
  /** varint as an exact bigint. */
  varintBig(): bigint {
    let v = 0n;
    let shift = 0n;
    for (;;) {
      const b = this.byte();
      if (shift === 63n && b > 1) corrupt();
      v |= BigInt(b & 0x7f) << shift;
      if ((b & 0x80) === 0) return v;
      shift += 7n;
      if (shift > 63n) corrupt();
    }
  }
  /** varint as a number: exact below 2^53, the nearest double above. */
  varint(): number {
    const start = this.pos;
    let v = 0;
    let mul = 1;
    for (let i = 0; i < 7; i++) {
      const b = this.byte();
      v += (b & 0x7f) * mul;
      if ((b & 0x80) === 0) return v;
      mul *= 128;
    }
    // 8+ bytes: may exceed 2^49; redo exactly
    this.pos = start;
    return Number(this.varintBig());
  }
  /** True when the next varint fits in 53 bits (peek). */
  svarintBig(): bigint {
    return unzigzagBig(this.varintBig());
  }
  /** svarint: returns a number when exact, else a bigint. */
  svarintExact(): number | bigint {
    const start = this.pos;
    let v = 0;
    let mul = 1;
    for (let i = 0; i < 7; i++) {
      const b = this.byte();
      v += (b & 0x7f) * mul;
      if ((b & 0x80) === 0) return unzigzag(v);
      mul *= 128;
    }
    this.pos = start;
    const u = this.varintBig();
    if (u < 9007199254740992n) return unzigzag(Number(u));
    return unzigzagBig(u);
  }
  svarint(): number {
    const v = this.svarintExact();
    return typeof v === "bigint" ? Number(v) : v;
  }
  u8(): number {
    return this.byte();
  }
  u16(): number {
    if (this.rest() < 2) corrupt();
    const v = this.dv.getUint16(this.pos, true);
    this.pos += 2;
    return v;
  }
  u32(): number {
    if (this.rest() < 4) corrupt();
    const v = this.dv.getUint32(this.pos, true);
    this.pos += 4;
    return v;
  }
  i32(): number {
    if (this.rest() < 4) corrupt();
    const v = this.dv.getInt32(this.pos, true);
    this.pos += 4;
    return v;
  }
  /** n i32 words little-endian, as a new array (a copy). */
  i32s(n: number): Int32Array {
    if (n * 4 > this.rest()) corrupt();
    let out: Int32Array;
    if (HOST_LE) {
      out = new Int32Array(this.data.slice(this.pos, this.pos + n * 4).buffer);
      this.pos += n * 4;
    } else {
      out = new Int32Array(n);
      for (let k = 0; k < n; k++) out[k] = this.i32();
    }
    return out;
  }
  i64Big(): bigint {
    if (this.rest() < 8) corrupt();
    const v = this.dv.getBigInt64(this.pos, true);
    this.pos += 8;
    return v;
  }
  i64(): number {
    return Number(this.i64Big());
  }
  /** u64 word as (lo, hi) u32 halves. */
  u64Parts(): [number, number] {
    if (this.rest() < 8) corrupt();
    const lo = this.dv.getUint32(this.pos, true);
    const hi = this.dv.getUint32(this.pos + 4, true);
    this.pos += 8;
    return [lo, hi];
  }
  strBytes(): Uint8Array {
    const n = this.varint();
    if (n > this.rest()) corrupt();
    return this.take(n);
  }
  str(): string {
    return dec.decode(this.strBytes());
  }
}

// ---------------------------------------------------------------- Simple-8b

const SEL_COUNT = [240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1];
const SEL_BITS = [0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60];
const POW2: number[] = [];
for (let i = 0; i <= 64; i++) POW2.push(Math.pow(2, i));

export const MAX_SIMPLE8B = 1152921504606846975n; // 2^60 - 1

/** Number of bits needed for a non-negative integer number (< 2^64). */
function bitsNeeded(v: number): number {
  if (v === 0) return 0;
  if (v < TWO32) return 32 - Math.clz32(v);
  const hi = Math.floor(v / TWO32);
  return 64 - Math.clz32(hi);
}

/** Append Simple-8b words for `vals` (non-negative numbers < 2^53). Returns
 * the number of words written. */
export function simple8bEncode(out: Buf, vals: ArrayLike<number>, n_vals = vals.length): number {
  let i = 0;
  let words = 0;
  while (i < n_vals) {
    const remaining = n_vals - i;
    let sel = 0;
    for (; sel < 16; sel++) {
      const cnt = SEL_COUNT[sel]!;
      if (sel < 2 && remaining < cnt) continue;
      const n = Math.min(cnt, remaining);
      const bits = SEL_BITS[sel]!;
      let ok = true;
      for (let k = 0; k < n; k++) {
        if (bitsNeeded(vals[i + k]!) > bits) {
          ok = false;
          break;
        }
      }
      if (ok) break;
    }
    if (sel >= 16) throw new Error("Overflow");
    const n = Math.min(SEL_COUNT[sel]!, remaining);
    let lo = 0;
    let hi = sel * 268435456; // sel << 28
    if (sel >= 2 && SEL_BITS[sel]! <= 30) {
      // every value is below 2^30: pack with 32-bit integer shifts (the
      // division and modulo below were most of an import's encode time)
      const bits = SEL_BITS[sel]!;
      let l = 0;
      let h = 0;
      for (let k = 0; k < n; k++) {
        const v = vals[i + k]!;
        const off = bits * k;
        if (off >= 32) h |= v << (off - 32);
        else {
          l |= v << off;
          if (off + bits > 32) h |= v >>> (32 - off);
        }
      }
      lo = l >>> 0;
      hi += h >>> 0;
    } else if (sel >= 2) {
      const bits = SEL_BITS[sel]!;
      for (let k = 0; k < n; k++) {
        const v = vals[i + k]!;
        if (v === 0) continue;
        const off = bits * k;
        if (off >= 32) {
          hi += v * POW2[off - 32]!;
        } else {
          const lowBits = 32 - off;
          const lowPart = v % POW2[lowBits]!;
          lo += lowPart * POW2[off]!;
          hi += Math.floor(v / POW2[lowBits]!);
        }
      }
    }
    out.u64Parts(lo, hi);
    words++;
    i += n;
  }
  return words;
}

/** Decode exactly `count` values from `nwords` words into `out` (from 0).
 * Returns false if a value needs more than 53 bits (caller retries with BigInt). */
function simple8bDecode(r: Reader, nwords: number, out: Float64Array, count: number): boolean {
  let i = 0;
  let exact = true;
  for (let w = 0; w < nwords; w++) {
    const [lo, hi] = r.u64Parts();
    const sel = hi >>> 28;
    const n = SEL_COUNT[sel]!;
    const bits = SEL_BITS[sel]!;
    const take = Math.min(n, count - i);
    if (take === 0) corrupt();
    if (sel < 2) {
      if (n > count - i) corrupt();
      out.fill(0, i, i + n);
    } else if (bits === 60) {
      const h = hi & 0x0fffffff;
      if (h >= 2097152) exact = false; // >= 2^53
      out[i] = h * TWO32 + lo;
    } else {
      const mask = POW2[bits]! - 1;
      for (let k = 0; k < take; k++) {
        const off = bits * k;
        let v: number;
        if (off + bits <= 32) v = (lo >>> off) & mask;
        else if (off >= 32) v = (hi >>> (off - 32)) & mask;
        else v = ((lo >>> off) | (hi << (32 - off))) & mask;
        out[i + k] = v >>> 0;
      }
    }
    i += take;
  }
  if (i !== count) corrupt();
  return exact;
}

function simple8bDecodeBig(r: Reader, nwords: number, out: BigUint64Array, count: number): void {
  let i = 0;
  for (let w = 0; w < nwords; w++) {
    const [lo, hi] = r.u64Parts();
    const word = (BigInt(hi) << 32n) | BigInt(lo);
    const sel = hi >>> 28;
    const n = SEL_COUNT[sel]!;
    const bits = BigInt(SEL_BITS[sel]!);
    const take = Math.min(n, count - i);
    if (take === 0) corrupt();
    if (sel < 2) {
      if (n > count - i) corrupt();
      out.fill(0n, i, i + n);
    } else {
      const mask = (1n << bits) - 1n;
      for (let k = 0; k < take; k++) out[i + k] = (word >> (bits * BigInt(k))) & mask;
    }
    i += take;
  }
  if (i !== count) corrupt();
}

// ---------------------------------------------------------------- columns

/** Scratch space reused across columns. */
export class Scratch {
  vals = new Float64Array(4096);
  u = new Float64Array(4096);
  tmp = [new Buf(), new Buf(), new Buf(), new Buf()] as const;
  ensure(n: number): void {
    if (this.vals.length < n) {
      this.vals = new Float64Array(n);
      this.u = new Float64Array(n);
    }
  }
}

function encodeMode(s: Scratch, out: Buf, mode: number, vals: Float64Array, k: number): boolean {
  const u = s.u;
  let nu = 0;
  const v0 = vals[0]!;
  switch (mode) {
    case Mode.frame: {
      let lo = v0;
      for (let i = 0; i < k; i++) if (vals[i]! < lo) lo = vals[i]!;
      out.svarint(lo);
      for (let i = 0; i < k; i++) u[nu++] = vals[i]! - lo;
      break;
    }
    case Mode.delta: {
      out.svarint(v0);
      let prev = v0;
      for (let i = 1; i < k; i++) {
        const v = vals[i]!;
        u[nu++] = zigzag(v - prev);
        prev = v;
      }
      break;
    }
    case Mode.dod: {
      out.svarint(v0);
      if (k >= 2) {
        let pd = vals[1]! - v0;
        out.svarint(pd);
        let prev = vals[1]!;
        for (let i = 2; i < k; i++) {
          const v = vals[i]!;
          const d = v - prev;
          u[nu++] = zigzag(d - pd);
          pd = d;
          prev = v;
        }
      }
      break;
    }
  }
  for (let i = 0; i < nu; i++) if (u[i]! > 1152921504606846975 || !(u[i]! >= 0)) return false;
  const words = s.tmp[3];
  words.clear();
  const n = simple8bEncode(words, u, nu);
  out.varint(n);
  out.bytes(words.items());
  return true;
}

function isSafe(v: number): boolean {
  return v >= -4503599627370496 && v <= 4503599627370496;
}

/** Encode one column of `n` slots (MISSING = absent) onto `out`. Values must be
 * integers within ±2^52 (vitals stores i32-range values). */
export function encodeColumn(s: Scratch, out: Buf, slots: ArrayLike<number>, n = slots.length): void {
  s.ensure(n);
  const vals = s.vals;
  let k = 0;
  {
    const tmp = s.tmp[0];
    tmp.clear();
    let nruns = 0;
    let present = true;
    let run = 0;
    for (let i = 0; i < n; i++) {
      const v = slots[i]!;
      const p = v !== MISSING;
      if (p !== present) {
        tmp.varint(run);
        nruns++;
        run = 0;
        present = p;
      }
      run++;
      if (p) {
        if (!isSafe(v)) throw new Error("Overflow");
        vals[k++] = v;
      }
    }
    tmp.varint(run);
    nruns++;
    out.varint(nruns);
    out.bytes(tmp.items());
  }
  if (k === 0) {
    out.byte(Mode.empty);
    return;
  }
  const v0 = vals[0]!;
  let allSame = true;
  for (let i = 1; i < k; i++)
    if (vals[i] !== v0) {
      allSame = false;
      break;
    }
  if (allSame) {
    out.byte(Mode.constant);
    out.svarint(v0);
    return;
  }
  let best = -1;
  let bestLen = Infinity;
  let cand = s.tmp[1];
  let keep = s.tmp[2];
  for (const m of [Mode.frame, Mode.delta, Mode.dod]) {
    cand.clear();
    if (!encodeMode(s, cand, m, vals, k)) continue;
    if (cand.len < bestLen) {
      bestLen = cand.len;
      best = m;
      const t = cand;
      cand = keep;
      keep = t;
    }
  }
  if (best < 0) throw new Error("Overflow");
  out.byte(best);
  out.bytes(keep.items());
}

/** Decode scratch, reused across columns. */
export class DecodeScratch {
  u = new Float64Array(4096);
  ensure(n: number): Float64Array {
    if (this.u.length < n) this.u = new Float64Array(Math.max(n, this.u.length * 2));
    return this.u;
  }
}
const defaultDecodeScratch = new DecodeScratch();

function readWordCount(r: Reader): number {
  const nw = r.varint();
  if (nw > Math.floor(r.rest() / 8)) corrupt();
  return nw;
}

/** Decode a column into `out` (whose length is the slot count). */
export function decodeColumn(r: Reader, out: Float64Array, ds: DecodeScratch = defaultDecodeScratch): void {
  const slots = out.length;
  const nruns = r.varint();
  if (nruns === 0 || nruns > slots + 1) corrupt();
  let pos = 0;
  let present = true;
  let npresent = 0;
  for (let k = 0; k < nruns; k++) {
    const run = r.varint();
    if (run > slots - pos) corrupt();
    out.fill(present ? 0 : MISSING, pos, pos + run);
    if (present) npresent += run;
    pos += run;
    present = !present;
  }
  if (pos !== slots) corrupt();
  const mode = r.byte();
  if (mode > 4) corrupt();
  if (mode === Mode.empty) {
    if (npresent !== 0) corrupt();
    return;
  }
  if (npresent === 0) corrupt();
  const vals = ds.ensure(npresent);
  const payloadAt = r.pos;
  if (!decodeFast(r, mode, vals, npresent)) {
    r.pos = payloadAt;
    decodeBig(r, mode, vals, npresent);
  }
  let j = 0;
  for (let i = 0; i < slots; i++) {
    if (out[i] !== MISSING) out[i] = vals[j++]!;
  }
}

/** Number path; false when exact i64 arithmetic needs BigInt. */
function decodeFast(r: Reader, mode: number, vals: Float64Array, np: number): boolean {
  switch (mode) {
    case Mode.constant: {
      const c = r.svarintExact();
      const cv = typeof c === "bigint" ? Number(c) : c;
      vals.fill(cv, 0, np);
      return true;
    }
    case Mode.frame: {
      const lo = r.svarintExact();
      if (typeof lo === "bigint") return false;
      const nw = readWordCount(r);
      if (!simple8bDecode(r, nw, vals, np)) return false;
      for (let i = 0; i < np; i++) {
        const v = lo + vals[i]!;
        if (v >= SAFE) return false; // wraps or loses precision: exact path
        vals[i] = v;
      }
      return true;
    }
    case Mode.delta: {
      const p0 = r.svarintExact();
      if (typeof p0 === "bigint") return false;
      let prev = p0;
      const nw = readWordCount(r);
      const tail = vals.subarray(1);
      if (!simple8bDecode(r, nw, tail, np - 1)) return false;
      vals[0] = prev;
      for (let i = 1; i < np; i++) {
        prev += unzigzag(vals[i]!);
        if (prev >= SAFE || prev <= -SAFE) return false;
        vals[i] = prev;
      }
      return true;
    }
    case Mode.dod: {
      const p0 = r.svarintExact();
      if (typeof p0 === "bigint") return false;
      let prev = p0;
      vals[0] = prev;
      if (np >= 2) {
        const d0 = r.svarintExact();
        if (typeof d0 === "bigint") return false;
        let d = d0;
        prev += d;
        if (prev >= SAFE || prev <= -SAFE) return false;
        vals[1] = prev;
        const nw = readWordCount(r);
        const tail = vals.subarray(2);
        if (!simple8bDecode(r, nw, tail, np - 2)) return false;
        for (let i = 2; i < np; i++) {
          d += unzigzag(vals[i]!);
          prev += d;
          if (d >= SAFE || d <= -SAFE || prev >= SAFE || prev <= -SAFE) return false;
          vals[i] = prev;
        }
      } else {
        const nw = readWordCount(r);
        simple8bDecode(r, nw, vals, 0);
      }
      return true;
    }
  }
  corrupt();
}

/** Exact wrapping i64 path (corrupt-but-CRC-valid columns). */
function decodeBig(r: Reader, mode: number, vals: Float64Array, np: number): void {
  const w = (x: bigint) => BigInt.asIntN(64, x);
  const u = new BigUint64Array(np);
  switch (mode) {
    case Mode.constant: {
      vals.fill(Number(r.svarintBig()), 0, np);
      return;
    }
    case Mode.frame: {
      const lo = r.svarintBig();
      simple8bDecodeBig(r, readWordCount(r), u, np);
      for (let i = 0; i < np; i++) vals[i] = Number(w(lo + u[i]!));
      return;
    }
    case Mode.delta: {
      let prev = r.svarintBig();
      const tail = u.subarray(1);
      simple8bDecodeBig(r, readWordCount(r), tail, np - 1);
      vals[0] = Number(prev);
      for (let i = 1; i < np; i++) {
        prev = w(prev + unzigzagBig(u[i]!));
        vals[i] = Number(prev);
      }
      return;
    }
    case Mode.dod: {
      let prev = r.svarintBig();
      vals[0] = Number(prev);
      if (np >= 2) {
        let d = r.svarintBig();
        prev = w(prev + d);
        vals[1] = Number(prev);
        simple8bDecodeBig(r, readWordCount(r), u.subarray(2), np - 2);
        for (let i = 2; i < np; i++) {
          d = w(d + unzigzagBig(u[i]!));
          prev = w(prev + d);
          vals[i] = Number(prev);
        }
      } else simple8bDecodeBig(r, readWordCount(r), u.subarray(0, 0), 0);
      return;
    }
  }
  corrupt();
}
