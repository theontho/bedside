// A small .xz decoder (LZMA2 filter only, which is what Python's lzma module
// writes by default) for `import-host-telemetry`. This port takes no
// third-party packages. The LZMA2/LZMA data follows Zig 0.17's
// std.compress.{lzma2,lzma} (as cpp/src/xz.cpp does: the window is everything
// since the last dictionary reset, the range decoder normalizes after each
// bit, each chunk's packed size must match exactly, and its range coder
// must end with code 0, as liblzma's rc_is_finished); the container
// follows the Zig reference's xzText/xzBody in testlangs/zig/src/import.zig and verifies
// everything:
// - each block header's CRC32, its reserved flag bits, and the sizes it
//   declares;
// - each block's check (CRC32, CRC64 or SHA-256 of its uncompressed data);
// - the index: one record per block whose unpadded and uncompressed sizes
//   match the blocks read, zero padding, CRC32;
// - the footer: CRC32, backward size, the header's stream flags, "YZ".
// Only the first stream is read; bytes after its footer are ignored. Errors
// are named as Zig's: EndOfStream, NotXzStream or WrongChecksum for the
// 12-byte stream header, ReadFailed for anything after it. Every read is
// bounds-checked; nothing loops forever.
import { createHash } from "node:crypto";
import { crc32 } from "./codec.ts";

export class XzError extends Error {}

/** Any failure after the stream header (the message is replaced by ReadFailed). */
class Bad extends Error {}
const bad = (): never => {
  throw new Bad();
};

// CRC-64/XZ (ECMA-182, reflected) in two 32-bit halves.
let c64lo: Uint32Array | null = null;
let c64hi: Uint32Array | null = null;
export function crc64(d: Uint8Array): [number, number] {
  if (!c64lo || !c64hi) {
    c64lo = new Uint32Array(256);
    c64hi = new Uint32Array(256);
    for (let i = 0; i < 256; i++) {
      let c = BigInt(i);
      for (let k = 0; k < 8; k++) c = c & 1n ? 0xc96c5795d7870f42n ^ (c >> 1n) : c >> 1n;
      c64lo[i] = Number(c & 0xffffffffn);
      c64hi[i] = Number(c >> 32n);
    }
  }
  const tl = c64lo,
    th = c64hi;
  let lo = 0xffffffff,
    hi = 0xffffffff;
  for (let i = 0; i < d.length; i++) {
    const x = (lo ^ d[i]!) & 0xff;
    lo = (((lo >>> 8) | (hi << 24)) ^ tl[x]!) >>> 0;
    hi = ((hi >>> 8) ^ th[x]!) >>> 0;
  }
  return [(lo ^ 0xffffffff) >>> 0, (hi ^ 0xffffffff) >>> 0];
}

const le32 = (d: Uint8Array, p: number) => (d[p]! | (d[p + 1]! << 8) | (d[p + 2]! << 16) | (d[p + 3]! << 24)) >>> 0;

/** The compressed input (Zig's fixed std.Io.Reader over the whole file). */
class In {
  constructor(
    public d: Uint8Array,
    public pos: number,
    public end: number = d.length,
  ) {}
  byte(): number {
    if (this.pos >= this.end) bad();
    return this.d[this.pos++]!;
  }
  take(n: number): number {
    if (this.end - this.pos < n) bad();
    const at = this.pos;
    this.pos += n;
    return at;
  }
  be16(): number {
    const p = this.take(2);
    return (this.d[p]! << 8) | this.d[p + 1]!;
  }
  /** Unsigned LEB128 into 64 bits (Zig takeLeb128(u64)): an error when the
   *  value needs more bits; continuation bytes after the 10th must be zero.
   *  Values past 2^53 lose precision, but every such value is compared with
   *  a small one and fails either way. */
  leb128(): number {
    let val = 0;
    for (let i = 0; i < 10; i++) {
      const b = this.byte();
      const bits = b & 0x7f;
      let more = (b & 0x80) !== 0;
      val += bits * 2 ** (7 * i);
      if (i === 9) {
        let fits = bits >> 1 === 0;
        while (more) {
          const nb = this.byte();
          if ((nb & 0x7f) !== 0) fits = false;
          more = (nb & 0x80) !== 0;
        }
        if (!fits) bad();
        return val;
      }
      if (!more) return val;
    }
    return val;
  }
}

/** Output; also the LZMA window (everything since the last dictionary reset). */
class Out {
  buf = new Uint8Array(1 << 16);
  len = 0;
  constructor(public max: number) {}
  ensure(n: number): void {
    if (this.len + n <= this.buf.length) return;
    if (this.len + n > this.max) bad();
    let cap = this.buf.length;
    while (cap < this.len + n) cap *= 2;
    const nb = new Uint8Array(Math.min(cap, Math.max(this.max, this.len + n)));
    nb.set(this.buf.subarray(0, this.len));
    this.buf = nb;
  }
}

class Range {
  range = 0xffffffff;
  code = 0;
  constructor(public i: In) {
    if (i.byte() !== 0) bad(); // InvalidRangeCode
    for (let k = 0; k < 4; k++) this.code = ((this.code << 8) | i.byte()) >>> 0;
  }
  private normalize(): void {
    if (this.range < 0x01000000) {
      this.range = (this.range << 8) >>> 0;
      this.code = ((this.code << 8) ^ this.i.byte()) >>> 0;
    }
  }
  bit(p: Uint16Array, k: number): number {
    const pr = p[k]!;
    const bound = (this.range >>> 11) * pr;
    if (this.code < bound) {
      p[k] = pr + ((2048 - pr) >> 5);
      this.range = bound;
      this.normalize();
      return 0;
    }
    p[k] = pr - (pr >> 5);
    this.code = (this.code - bound) >>> 0;
    this.range = (this.range - bound) >>> 0;
    this.normalize();
    return 1;
  }
  direct(count: number): number {
    let r = 0;
    for (let k = 0; k < count; k++) {
      this.range >>>= 1;
      let b = 0;
      if (this.code >= this.range) {
        this.code = (this.code - this.range) >>> 0;
        b = 1;
      }
      this.normalize();
      r = r * 2 + b;
    }
    return r;
  }
  tree(p: Uint16Array, base: number, bits: number): number {
    let m = 1;
    for (let k = 0; k < bits; k++) m = (m << 1) | this.bit(p, base + m);
    return m - (1 << bits);
  }
  reverseTree(p: Uint16Array, base: number, bits: number): number {
    let m = 1,
      r = 0;
    for (let k = 0; k < bits; k++) {
      const b = this.bit(p, base + m);
      m = (m << 1) | b;
      r |= b << k;
    }
    return r;
  }
}

const PROB_INIT = 1024;

class LenDecoder {
  p = new Uint16Array(2 + 16 * 8 + 16 * 8 + 256).fill(PROB_INIT);
  reset(): void {
    this.p.fill(PROB_INIT);
  }
  decode(rc: Range, posState: number): number {
    if (rc.bit(this.p, 0) === 0) return rc.tree(this.p, 2 + posState * 8, 3);
    if (rc.bit(this.p, 1) === 0) return 8 + rc.tree(this.p, 2 + 128 + posState * 8, 3);
    return 16 + rc.tree(this.p, 2 + 256, 8);
  }
}

class Lzma {
  lc = 0;
  lp = 0;
  pb = 0;
  state = 0;
  reps = [0, 0, 0, 0];
  literal = new Uint16Array(0);
  isMatch = new Uint16Array(12 * 16);
  isRep = new Uint16Array(12);
  isRepG0 = new Uint16Array(12);
  isRepG1 = new Uint16Array(12);
  isRepG2 = new Uint16Array(12);
  isRep0Long = new Uint16Array(12 * 16);
  posSlot = new Uint16Array(4 * 64);
  posSpecial = new Uint16Array(115);
  align = new Uint16Array(16);
  lenDec = new LenDecoder();
  repLenDec = new LenDecoder();

  constructor() {
    this.resetState(); // lc = lp = pb = 0 until a chunk sets properties
  }

  setProps(b: number): void {
    let d = b;
    if (d >= 9 * 5 * 5) bad();
    const lc = d % 9;
    d = Math.floor(d / 9);
    const lp = d % 5;
    const pb = Math.floor(d / 5);
    if (lc + lp > 4) bad();
    this.lc = lc;
    this.lp = lp;
    this.pb = pb;
  }

  resetState(): void {
    this.state = 0;
    this.reps = [0, 0, 0, 0];
    this.literal = new Uint16Array(0x300 << (this.lc + this.lp)).fill(PROB_INIT);
    for (const a of [this.isMatch, this.isRep, this.isRepG0, this.isRepG1, this.isRepG2, this.isRep0Long, this.posSlot, this.posSpecial, this.align]) a.fill(PROB_INIT);
    this.lenDec.reset();
    this.repLenDec.reset();
  }

  /** Decode until `expected` bytes since the dictionary reset at `dict`, or
   *  the end marker. */
  decodeChunk(rc: Range, out: Out, dict: number, expected: number): void {
    const pbMask = (1 << this.pb) - 1;
    const lpMask = (1 << this.lp) - 1;
    const reps = this.reps;
    out.ensure(expected - (out.len - dict) + 273);
    while (out.len - dict < expected) {
      if (out.buf.length - out.len < 273) out.ensure(273);
      const o = out.buf;
      const alen = out.len - dict;
      const posState = alen & pbMask;
      if (rc.bit(this.isMatch, this.state * 16 + posState) === 0) {
        const prev = alen > 0 ? o[out.len - 1]! : 0;
        const base = 0x300 * (((alen & lpMask) << this.lc) + (prev >> (8 - this.lc)));
        let sym = 1;
        if (this.state >= 7) {
          if (reps[0]! + 1 > alen) bad();
          let matchByte = o[out.len - reps[0]! - 1]!;
          while (sym < 0x100) {
            const matchBit = (matchByte >> 7) & 1;
            matchByte = (matchByte << 1) & 0xff;
            const b = rc.bit(this.literal, base + ((1 + matchBit) << 8) + sym);
            sym = (sym << 1) | b;
            if (matchBit !== b) break;
          }
        }
        while (sym < 0x100) sym = (sym << 1) | rc.bit(this.literal, base + sym);
        o[out.len++] = sym & 0xff;
        this.state = this.state < 4 ? 0 : this.state < 10 ? this.state - 3 : this.state - 6;
        continue;
      }
      let len: number;
      if (rc.bit(this.isRep, this.state) === 1) {
        if (rc.bit(this.isRepG0, this.state) === 0) {
          if (rc.bit(this.isRep0Long, this.state * 16 + posState) === 0) {
            this.state = this.state < 7 ? 9 : 11;
            if (reps[0]! + 1 > alen) bad();
            o[out.len] = o[out.len - reps[0]! - 1]!;
            out.len++;
            continue;
          }
        } else {
          let dist: number;
          if (rc.bit(this.isRepG1, this.state) === 0) dist = reps[1]!;
          else {
            if (rc.bit(this.isRepG2, this.state) === 0) dist = reps[2]!;
            else {
              dist = reps[3]!;
              reps[3] = reps[2]!;
            }
            reps[2] = reps[1]!;
          }
          reps[1] = reps[0]!;
          reps[0] = dist;
        }
        len = this.repLenDec.decode(rc, posState);
        this.state = this.state < 7 ? 8 : 11;
      } else {
        reps[3] = reps[2]!;
        reps[2] = reps[1]!;
        reps[1] = reps[0]!;
        len = this.lenDec.decode(rc, posState);
        this.state = this.state < 7 ? 7 : 10;
        const slot = rc.tree(this.posSlot, Math.min(len, 3) * 64, 6);
        let dist: number;
        if (slot < 4) dist = slot;
        else {
          const nbits = (slot >> 1) - 1;
          dist = (2 | (slot & 1)) * 2 ** nbits;
          if (slot < 14) dist += rc.reverseTree(this.posSpecial, dist - slot, nbits);
          else {
            dist += rc.direct(nbits - 4) * 16;
            dist += rc.reverseTree(this.align, 0, 4);
          }
        }
        reps[0] = dist;
        if (dist === 0xffffffff) {
          // the end marker: only with a finished range coder
          if (rc.code === 0) return;
          bad();
        }
      }
      len += 2;
      if (reps[0]! + 1 > alen) bad();
      // byte by byte: overlapping copies repeat the pattern
      const from = out.len - reps[0]! - 1;
      for (let k = 0; k < len; k++) o[out.len++] = o[from + k]!;
    }
  }
}

/** One xz block's LZMA2 data into out; returns the bytes read. */
function lzma2(i: In, out: Out): number {
  const start = i.pos;
  const lz = new Lzma();
  let dict = out.len;
  for (;;) {
    const ctl = i.byte();
    if (ctl === 0) return i.pos - start;
    if (ctl === 1 || ctl === 2) {
      const size = i.be16() + 1;
      if (ctl === 1) dict = out.len;
      const at = i.take(size);
      out.ensure(size);
      out.buf.set(i.d.subarray(at, at + size), out.len);
      out.len += size;
      continue;
    }
    if ((ctl & 0x80) === 0) bad();
    const mode = (ctl >> 5) & 3;
    const unpacked = (((ctl & 0x1f) << 16) | i.be16()) + 1;
    const packed = i.be16() + 1;
    if (mode === 3) dict = out.len;
    if (mode >= 1) {
      if (mode >= 2) lz.setProps(i.byte());
      lz.resetState();
    }
    const expected = out.len - dict + unpacked;
    const rcStart = i.pos;
    const rc = new Range(i);
    lz.decodeChunk(rc, out, dict, expected);
    if (out.len - dict !== expected) bad(); // DecompressedSizeMismatch
    if (i.pos - rcStart !== packed) bad(); // CompressedSizeMismatch
    // the range coder must end at code 0, as liblzma's rc_is_finished (Zig's
    // import.zig lzma2Decompress; std accepted a chunk whose damaged last
    // bytes decoded to the same text)
    if (rc.code !== 0) bad();
  }
}

const MAGIC = [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];

/** The first xz stream of `d`, decompressed (see the top of this file). */
export function xzDecode(d: Uint8Array, maxOut = 1 << 30): Uint8Array {
  if (d.length < 6) throw new XzError("EndOfStream");
  if (MAGIC.some((m, k) => d[k] !== m)) throw new XzError("NotXzStream");
  if (d.length < 12) throw new XzError("EndOfStream");
  if (crc32(d, 6, 8) !== le32(d, 8)) throw new XzError("WrongChecksum");
  try {
    return xzBody(d, maxOut);
  } catch (e) {
    if (e instanceof Bad) throw new XzError("ReadFailed");
    throw e;
  }
}

function xzBody(d: Uint8Array, maxOut: number): Uint8Array {
  // stream flags: a zero byte, then the check type in the low 4 bits
  const check = d[7]!;
  if (d[6] !== 0 || (check & 0xf0) !== 0) bad();
  const checkLen = check === 0 ? 0 : check === 1 ? 4 : check === 4 ? 8 : check === 0x0a ? 32 : bad();
  const i = new In(d, 12);
  const out = new Out(maxOut);
  // per block: unpadded size (header + data + check), uncompressed size
  const records: [number, number][] = [];
  for (;;) {
    if (i.pos >= d.length) bad();
    const first = d[i.pos]!;
    if (first === 0) break; // the index
    const hsize = (first + 1) * 4;
    const h = i.take(hsize);
    if (crc32(d, h, h + hsize - 4) !== le32(d, h + hsize - 4)) bad();
    const hr = new In(d, h + 1, h + hsize - 4);
    const flags = hr.byte();
    if (flags & 0x3c) bad(); // reserved bits
    if (flags & 0x03) bad(); // more than one filter
    const packedSize = flags & 0x40 ? hr.leb128() : null;
    const unpackedSize = flags & 0x80 ? hr.leb128() : null;
    if (hr.leb128() !== 0x21) bad(); // LZMA2 only
    if (hr.leb128() !== 1) bad();
    hr.byte(); // dictionary size: unused (the whole block is the window)
    for (let k = hr.pos; k < hr.end; k++) if (d[k] !== 0) bad();

    const before = out.len;
    const packedN = lzma2(i, out);
    const dataLen = out.len - before;
    if (packedSize !== null && packedSize !== packedN) bad();
    if (unpackedSize !== null && unpackedSize !== dataLen) bad();
    const padN = (4 - ((hsize + packedN) % 4)) % 4;
    const pad = i.take(padN);
    for (let k = 0; k < padN; k++) if (d[pad + k] !== 0) bad();
    const want = i.take(checkLen);
    const data = out.buf.subarray(before, out.len);
    let ok = true;
    if (check === 0x01) ok = crc32(data) === le32(d, want);
    else if (check === 0x04) {
      const [lo, hi] = crc64(data);
      ok = lo === le32(d, want) && hi === le32(d, want + 4);
    } else if (check === 0x0a) {
      const sum = createHash("sha256").update(data).digest();
      for (let k = 0; k < 32; k++) if (sum[k] !== d[want + k]) ok = false;
    }
    if (!ok) bad(); // WrongChecksum
    records.push([hsize + packedN + checkLen, dataLen]);
  }
  // index
  const istart = i.pos;
  i.pos++;
  if (i.leb128() !== records.length) bad();
  for (const r of records) {
    if (i.leb128() !== r[0]) bad();
    if (i.leb128() !== r[1]) bad();
  }
  const padN = (4 - ((i.pos - istart) % 4)) % 4;
  const pad = i.take(padN);
  for (let k = 0; k < padN; k++) if (d[pad + k] !== 0) bad();
  const isize = i.pos - istart;
  const icrc = crc32(d, istart, i.pos);
  if (icrc !== le32(d, i.take(4))) bad();
  // footer: CRC32 of (backward size, flags), backward size, flags, "YZ"
  const f = i.take(12);
  if (crc32(d, f + 4, f + 10) !== le32(d, f)) bad();
  if ((le32(d, f + 4) + 1) * 4 !== isize + 4) bad();
  if (d[f + 8] !== d[6] || d[f + 9] !== d[7] || d[f + 10] !== 0x59 || d[f + 11] !== 0x5a) bad();
  return out.buf.subarray(0, out.len);
}
