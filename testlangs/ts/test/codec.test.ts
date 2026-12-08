import { test, expect } from "bun:test";
import { Buf, Reader, Scratch, encodeColumn, decodeColumn, MISSING, zigzagBig, unzigzagBig, simple8bEncode, crc32 } from "../src/codec.ts";

function roundTrip(slots: number[]): number {
  const s = new Scratch();
  const out = new Buf();
  encodeColumn(s, out, slots);
  const back = new Float64Array(slots.length);
  const r = new Reader(out.items());
  decodeColumn(r, back);
  expect(r.pos).toBe(out.len);
  expect(Array.from(back)).toEqual(slots);
  return out.len;
}

test("zigzag", () => {
  for (const c of [0n, 1n, -1n, 2n, -2n, 9223372036854775807n, -9223372036854775807n, -9223372036854775808n]) expect(unzigzagBig(zigzagBig(c))).toBe(c);
  expect(zigzagBig(-1n)).toBe(1n);
});

test("varint", () => {
  const b = new Buf();
  const cases = [0n, 1n, 127n, 128n, 300n, 1n << 35n, 18446744073709551615n];
  for (const c of cases) b.varint(c);
  const r = new Reader(b.items());
  for (const c of cases) expect(r.varintBig()).toBe(c);
  expect(() => r.varint()).toThrow();
});

test("crc32", () => {
  expect(crc32(new TextEncoder().encode("123456789"))).toBe(0xcbf43926);
});

test("column modes", () => {
  expect(roundTrip(new Array(3600).fill(42))).toBeLessThan(10);
  expect(roundTrip(new Array(3600).fill(MISSING))).toBeLessThan(6);
  expect(roundTrip(Array.from({ length: 3600 }, (_, i) => i * 7 + 1000))).toBeLessThan(150);
  roundTrip(Array.from({ length: 3600 }, (_, i) => (i % 600 < 30 ? MISSING : i % 17)));
  roundTrip([5]);
  roundTrip([5, -9]);
  roundTrip([MISSING, 3]);
  roundTrip([2147483647, -2147483648, 0, 2147483647]);
});

test("column fuzz", () => {
  let seed = 0xc0ffee;
  const rnd = () => ((seed = (seed * 1103515245 + 12345) >>> 0) / 4294967296);
  for (let it = 0; it < 300; it++) {
    const n = 1 + Math.floor(rnd() * 4000);
    const style = Math.floor(rnd() * 5);
    const amp = Math.pow(2, Math.floor(rnd() * 40));
    let x = Math.floor((rnd() * 2 - 1) * amp);
    const slots: number[] = [];
    for (let i = 0; i < n; i++) {
      if (style === 0) x = Math.floor((rnd() * 2 - 1) * amp);
      else if (style === 1) x += Math.floor(rnd() * 7) - 3;
      else if (style === 2) x += 5;
      else if (style === 3) x = rnd() < 0.5 ? 0 : amp;
      else x = Math.floor(rnd() * 4294967296) - 2147483648;
      slots.push(rnd() < 0.03 ? MISSING : x);
    }
    roundTrip(slots);
  }
});

test("big values decode exactly through the BigInt path", () => {
  // frame mode with a 60-bit word: lo = 0, value 2^59 + 1
  const b = new Buf();
  b.varint(1); b.varint(2); // presence: one run of 2
  b.byte(2); // frame
  b.svarint(0);
  const words = new Buf();
  const n = simple8bEncode(words, [0, 0]);
  void n;
  b.varint(2);
  // two sel-15 words
  b.u64Parts(1, (15 << 28) | 0x08000000); // 2^59 + 1
  b.u64Parts(0, 15 << 28);
  const out = new Float64Array(2);
  decodeColumn(new Reader(b.items()), out);
  expect(out[0]).toBe(Number(2n ** 59n + 1n));
  expect(out[1]).toBe(0);
});

test("decode garbage never crashes", () => {
  let seed = 7;
  const rnd = () => ((seed = (seed * 1103515245 + 12345) >>> 0) / 4294967296);
  for (let it = 0; it < 5000; it++) {
    const n = Math.floor(rnd() * 256);
    const bytes = new Uint8Array(n);
    for (let i = 0; i < n; i++) bytes[i] = Math.floor(rnd() * 256);
    const out = new Float64Array(1 + Math.floor(rnd() * 500));
    try { decodeColumn(new Reader(bytes), out); } catch (e) { if ((e as Error).message !== "Corrupt") throw e; }
  }
});
