// A small .xz decoder (LZMA2 filter only, which is what Python's lzma module
// writes by default) for `import-host-telemetry`. Zig uses std.compress.xz;
// this port takes no third-party packages, so it follows the xz file format
// and LZMA specifications (and the Swift port's decoder). Whole-buffer only:
// the output buffer doubles as the LZMA dictionary. Every read is bounds-
// checked and corrupt input throws; nothing loops forever.
import { crc32 } from "./codec.ts";

export class XzError extends Error {}
const corrupt = (): never => {
  throw new XzError("Corrupt");
};

let crc64Table: BigUint64Array | null = null;
function crc64(d: Uint8Array): bigint {
  if (!crc64Table) {
    crc64Table = new BigUint64Array(256);
    for (let i = 0; i < 256; i++) {
      let c = BigInt(i);
      for (let k = 0; k < 8; k++) c = c & 1n ? 0xc96c5795d7870f42n ^ (c >> 1n) : c >> 1n;
      crc64Table[i] = c;
    }
  }
  let c = 0xffffffffffffffffn;
  for (const b of d) c = crc64Table[Number((c ^ BigInt(b)) & 0xffn)]! ^ (c >> 8n);
  return c ^ 0xffffffffffffffffn;
}

/** Growable output that is also the dictionary. */
class Out {
  buf = new Uint8Array(1 << 16);
  len = 0;
  constructor(public max: number) {}
  ensure(n: number): void {
    if (this.len + n <= this.buf.length) return;
    if (this.len + n > this.max) throw new XzError("TooLarge");
    let cap = this.buf.length;
    while (cap < this.len + n) cap *= 2;
    const nb = new Uint8Array(Math.min(cap, Math.max(this.max, this.len + n)));
    nb.set(this.buf.subarray(0, this.len));
    this.buf = nb;
  }
  push(b: number): void {
    if (this.len === this.buf.length) this.ensure(1);
    this.buf[this.len++] = b;
  }
}

class RangeDecoder {
  range = 0xffffffff;
  code = 0;
  constructor(
    public d: Uint8Array,
    public pos: number,
    public end: number,
  ) {
    if (end - pos < 5 || d[pos] !== 0) corrupt();
    for (let i = 1; i < 5; i++) this.code = ((this.code << 8) | d[pos + i]!) >>> 0;
    this.pos += 5;
    if (this.code === 0xffffffff) corrupt();
  }
  private normalize(): void {
    if (this.range < 1 << 24) {
      if (this.pos >= this.end) corrupt();
      this.range = (this.range << 8) >>> 0;
      this.code = ((this.code << 8) | this.d[this.pos++]!) >>> 0;
    }
  }
  bit(p: Uint16Array, i: number): number {
    this.normalize();
    const pr = p[i]!;
    const bound = (this.range >>> 11) * pr;
    if (this.code < bound) {
      this.range = bound;
      p[i] = pr + ((2048 - pr) >> 5);
      return 0;
    }
    this.range = (this.range - bound) >>> 0;
    this.code = (this.code - bound) >>> 0;
    p[i] = pr - (pr >> 5);
    return 1;
  }
  direct(count: number): number {
    let r = 0;
    for (let k = 0; k < count; k++) {
      this.normalize();
      this.range >>>= 1;
      if (this.code >= this.range) {
        this.code = (this.code - this.range) >>> 0;
        r = r * 2 + 1;
      } else r *= 2;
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
  decode(rc: RangeDecoder, posState: number): number {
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

  setProps(b: number): void {
    let d = b;
    if (d >= 9 * 5 * 5) corrupt();
    this.lc = d % 9;
    d = Math.floor(d / 9);
    this.lp = d % 5;
    this.pb = Math.floor(d / 5);
    if (this.lc + this.lp > 4) corrupt();
  }

  resetState(): void {
    this.state = 0;
    this.reps = [0, 0, 0, 0];
    this.literal = new Uint16Array(0x300 << (this.lc + this.lp)).fill(PROB_INIT);
    for (const a of [this.isMatch, this.isRep, this.isRepG0, this.isRepG1, this.isRepG2, this.isRep0Long, this.posSlot, this.posSpecial, this.align]) a.fill(PROB_INIT);
    this.lenDec.reset();
    this.repLenDec.reset();
  }

  decodeChunk(rc: RangeDecoder, out: Out, unpacked: number, dictStart: number): void {
    const target = out.len + unpacked;
    out.ensure(unpacked);
    const o = out.buf;
    const pbMask = (1 << this.pb) - 1;
    const lpMask = (1 << this.lp) - 1;
    const reps = this.reps;
    while (out.len < target) {
      const pos = out.len;
      const posState = pos & pbMask;
      if (rc.bit(this.isMatch, this.state * 16 + posState) === 0) {
        const prev = pos > dictStart ? o[pos - 1]! : 0;
        const base = 0x300 * (((pos & lpMask) << this.lc) + (prev >> (8 - this.lc)));
        let sym = 1;
        if (this.state >= 7) {
          const d = pos - reps[0]! - 1;
          if (d < dictStart) corrupt();
          let matchByte = o[d]!;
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
        if (pos <= dictStart) corrupt();
        if (rc.bit(this.isRepG0, this.state) === 0) {
          if (rc.bit(this.isRep0Long, this.state * 16 + posState) === 0) {
            this.state = this.state < 7 ? 9 : 11;
            const d = pos - reps[0]! - 1;
            if (d < dictStart) corrupt();
            o[out.len++] = o[d]!;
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
        const lenState = Math.min(len, 3);
        const slot = rc.tree(this.posSlot, lenState * 64, 6);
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
      }
      len += 2;
      const d = pos - reps[0]! - 1;
      if (d < dictStart || len > target - pos) corrupt();
      for (let k = 0; k < len; k++) o[out.len++] = o[d + k]!;
    }
  }
}

function lzma2(d: Uint8Array, start: number, end: number, out: Out): number {
  let pos = start;
  const lz = new Lzma();
  let dictStart = out.len;
  let needProps = true;
  for (;;) {
    if (pos >= end) corrupt();
    const ctl = d[pos++]!;
    if (ctl === 0) return pos;
    if (ctl === 1 || ctl === 2) {
      if (end - pos < 2) corrupt();
      const size = (d[pos]! << 8) + d[pos + 1]! + 1;
      pos += 2;
      if (end - pos < size) corrupt();
      if (ctl === 1) dictStart = out.len;
      out.ensure(size);
      out.buf.set(d.subarray(pos, pos + size), out.len);
      out.len += size;
      pos += size;
      continue;
    }
    if (ctl < 0x80 || end - pos < 4) corrupt();
    const unpacked = ((ctl & 0x1f) << 16) + (d[pos]! << 8) + d[pos + 1]! + 1;
    const packed = (d[pos + 2]! << 8) + d[pos + 3]! + 1;
    pos += 4;
    const mode = (ctl >> 5) & 3;
    if (mode === 3) dictStart = out.len;
    if (mode >= 2) {
      if (pos >= end) corrupt();
      lz.setProps(d[pos]!);
      pos++;
      needProps = false;
    } else if (needProps) corrupt();
    if (mode >= 1) lz.resetState();
    if (end - pos < packed) corrupt();
    const rc = new RangeDecoder(d, pos, pos + packed);
    lz.decodeChunk(rc, out, unpacked, dictStart);
    pos += packed;
  }
}

function readVarint(d: Uint8Array, p: { pos: number }, end: number): number {
  let v = 0;
  for (let i = 0; i < 9; i++) {
    if (p.pos >= end) corrupt();
    const b = d[p.pos++]!;
    v += (b & 0x7f) * 2 ** (7 * i);
    if ((b & 0x80) === 0) return v;
  }
  return corrupt();
}

const le32 = (d: Uint8Array, p: number) => (d[p]! | (d[p + 1]! << 8) | (d[p + 2]! << 16) | (d[p + 3]! << 24)) >>> 0;

/** Decompress a whole .xz file (one or more streams of LZMA2 blocks). */
export function xzDecode(d: Uint8Array, maxOut = 1 << 30): Uint8Array {
  const magic = [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];
  const out = new Out(maxOut);
  let pos = 0;
  while (pos < d.length) {
    if (d[pos] === 0) {
      pos++;
      continue;
    }
    if (d.length - pos < 12 || magic.some((m, i) => d[pos + i] !== m)) throw new XzError("BadHeader");
    if (crc32(d, pos + 6, pos + 8) !== le32(d, pos + 8)) throw new XzError("WrongChecksum");
    if (d[pos + 6] !== 0) throw new XzError("Unsupported");
    const check = d[pos + 7]! & 0x0f;
    const checkSize = check === 0 ? 0 : check === 1 ? 4 : check === 4 ? 8 : check === 10 ? 32 : -1;
    if (checkSize < 0) throw new XzError("UnsupportedCheck");
    pos += 12;
    for (;;) {
      if (pos >= d.length) corrupt();
      if (d[pos] === 0) break;
      const hsize = (d[pos]! + 1) * 4;
      if (d.length - pos < hsize) throw new XzError("EndOfStream");
      if (crc32(d, pos, pos + hsize - 4) !== le32(d, pos + hsize - 4)) throw new XzError("WrongChecksum");
      const flags = d[pos + 1]!;
      const hp = { pos: pos + 2 };
      const hend = pos + hsize - 4;
      if (flags & 0x3c) corrupt();
      const nfilters = (flags & 3) + 1;
      if (flags & 0x40) readVarint(d, hp, hend);
      if (flags & 0x80) readVarint(d, hp, hend);
      for (let f = 0; f < nfilters; f++) {
        const id = readVarint(d, hp, hend);
        const psize = readVarint(d, hp, hend);
        if (hend - hp.pos < psize) corrupt();
        if (f !== nfilters - 1 || id !== 0x21 || psize !== 1) throw new XzError("UnsupportedFilter");
        hp.pos += psize;
      }
      pos += hsize;
      const blockStart = out.len;
      const after = lzma2(d, pos, d.length, out);
      let p = after;
      while ((p - pos) % 4 !== 0) {
        if (p >= d.length || d[p] !== 0) corrupt();
        p++;
      }
      if (d.length - p < checkSize) corrupt();
      const block = out.buf.subarray(blockStart, out.len);
      if (check === 1 && crc32(block) !== le32(d, p)) throw new XzError("WrongChecksum");
      if (check === 4) {
        let want = 0n;
        for (let k = 0; k < 8; k++) want |= BigInt(d[p + k]!) << BigInt(8 * k);
        if (crc64(block) !== want) throw new XzError("WrongChecksum");
      }
      pos = p + checkSize;
    }
    const indexStart = pos;
    const ip = { pos: pos + 1 };
    const nrec = readVarint(d, ip, d.length);
    if (nrec > d.length) corrupt();
    for (let k = 0; k < nrec; k++) {
      readVarint(d, ip, d.length);
      readVarint(d, ip, d.length);
    }
    pos = ip.pos;
    while ((pos - indexStart) % 4 !== 0) {
      if (pos >= d.length) corrupt();
      pos++;
    }
    pos += 4;
    if (d.length - pos < 12 || d[pos + 10] !== 0x59 || d[pos + 11] !== 0x5a) corrupt();
    pos += 12;
  }
  return out.buf.subarray(0, out.len);
}
