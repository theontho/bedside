// Zig fix-up round 3 (branch zig-fixes3): the adaptive process scan period,
// the mean package power for the Linux energy split, `interval=` in the P
// header and the client's request rate, and the LZMA end-of-chunk check.
import { test, expect } from "bun:test";
import * as fs from "node:fs";
import * as os from "node:os";
import { Buf } from "../src/codec.ts";
import * as pbox from "../src/panels.ts";
import * as procs from "../src/procs.ts";
import { PERIOD_LARGE_NS as L, PERIOD_SMALL_NS as S, PowerMean, Scanner, nextPeriod } from "../src/procs.ts";
import * as sys from "../src/sys.ts";
import { xzDecode, XzError } from "../src/xz.ts";

const MS = 1e6;

test("scan period: 2 s up to about 1,000 processes, 4 s above, with hysteresis", () => {
  expect(nextPeriod(S, 0)).toBe(S);
  expect(nextPeriod(S, 1100)).toBe(S);
  expect(nextPeriod(S, 1101)).toBe(L);
  expect(nextPeriod(L, 1101)).toBe(L);
  expect(nextPeriod(L, 1000)).toBe(L); // between: no flapping
  expect(nextPeriod(L, 900)).toBe(L);
  expect(nextPeriod(L, 899)).toBe(S);
  expect(nextPeriod(S, 1000)).toBe(S);
  const m = new PowerMean();
  expect(m.take(7)).toBe(7);
  expect(m.take(null)).toBeNull();
  m.add(10);
  m.add(null);
  m.add(NaN);
  m.add(20);
  expect(m.take(99)).toBe(15);
  expect(m.take(99)).toBe(99); // cleared
});

test("P header: interval= parsed; missing means an older daemon", () => {
  const r = procs.parse("sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n", 4);
  expect(r.hdr.interval).toBe(4);
  expect(r.hdr.procs).toBe(412);
  expect(procs.parse("sort=cpu\nwindow=2.00\n\n", 4).hdr.interval).toBe(0);
});

test("client asks every max(sample interval, 2, interval) s; 1 s while window=0", () => {
  let sent = 0;
  const cn = { send: (_b: Uint8Array) => void sent++ };
  const info = { get: (k: string) => (k === "procs" ? "cpu,mem" : null) };
  const pv = new pbox.State();
  pv.want_procs = true;
  // whether a request goes out `ms` after the last one
  const asks = (ms: number, iv: number): boolean => {
    pv.p_req_ns = sys.monoNs() - ms * MS;
    const n = sent;
    pv.maybeRequest(cn as never, info as never, iv);
    return sent > n;
  };
  expect(asks(0, 1)).toBe(false);
  pv.onProcs("sort=cpu\nwindow=0.00\ninterval=4\n\n"); // no rates yet: 1 s
  expect(asks(900, 1)).toBe(false);
  expect(asks(1100, 1)).toBe(true);
  pv.onProcs("sort=cpu\nwindow=2.00\ninterval=4\n\n");
  expect(asks(2100, 1)).toBe(false);
  expect(asks(3900, 1)).toBe(false);
  expect(asks(4100, 1)).toBe(true);
  pv.onProcs("sort=cpu\nwindow=2.00\n\n"); // no interval= (an older daemon): 2 s
  expect(asks(1900, 1)).toBe(false);
  expect(asks(2100, 1)).toBe(true);
  pv.onProcs("sort=cpu\nwindow=2.00\ninterval=4\n\n"); // a longer sampling interval wins
  expect(asks(4100, 5)).toBe(false);
  expect(asks(5100, 5)).toBe(true);
});

function overwrite(dir: string, name: string, data: string): void {
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(`${dir}/${name}`, data); // truncates in place: a kept fd reads the new text
}
function fakeProc(root: string, pid: number, ticks: number, start: number, rd: number): void {
  overwrite(`${root}/${pid}`, "stat", `${pid} (x y) S 1 1 1 0 -1 0 0 0 0 0 ${ticks} 0 0 0 20 0 1 0 ${start} 100 25 0\n`);
  overwrite(`${root}/${pid}`, "io", `rchar: 1\nread_bytes: ${rd}\nwrite_bytes: 0\n`);
}
function fakeStatOnly(root: string, pid: number): void {
  overwrite(`${root}/${pid}`, "stat", `${pid} (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 ${pid} 100 25 0\n`);
}
function find(s: Scanner, pid: number): { cpu: number; rd: number; watts: number } {
  for (let i = 0; i < s.n; i++) if (s.pid[i] === pid) return { cpu: s.cpu.a[i]!, rd: s.rd.a[i]!, watts: s.watts.a[i]! };
  throw new Error(`pid ${pid} not listed`);
}

test.skipIf(!sys.isLinux)("Linux fake proc root: the period follows the process count; rates over the elapsed time", () => {
  const root = fs.mkdtempSync(`${os.tmpdir()}/fakeproc-period`);
  const s = new Scanner(root);
  try {
    fakeProc(root, 100, 1000, 77, 0);
    fakeProc(root, 200, 500, 88, 0);
    for (let i = 0; i < 1148; i++) fakeStatOnly(root, 1000 + i); // 1,150 in all
    expect(s.periodNs).toBe(S);
    s.scan(1000 * MS, 10);
    expect(s.n).toBe(1150);
    // above 1,100: 4 s, but the scan after a first reading comes at 2 s
    expect(s.periodNs).toBe(L);
    expect(s.periodNow()).toBe(S);
    expect(s.due(2900 * MS, 0)).toBe(false);
    expect(s.due(3000 * MS, 0)).toBe(true);
    s.scan(3000 * MS, 10);
    expect(s.periodNow()).toBe(L);
    expect(s.due(6900 * MS, 0)).toBe(false);
    expect(s.due(6900 * MS, 100 * MS)).toBe(true);
    expect(s.due(7000 * MS, 0)).toBe(true);
    const b = new Buf(4096);
    s.write(b, procs.Key.cpu, 1, false);
    const r = procs.parse(sys.zdec(b.toBytes()), 1);
    expect(r.hdr.interval).toBe(4);
    expect(r.hdr.procs).toBe(1150);

    // 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
    // too; package power over the window is 12 W: rates are per second of
    // the 4 s, not of 2 s
    fakeProc(root, 100, 1200, 77, 8192);
    fakeProc(root, 200, 700, 88, 0);
    s.scan(7000 * MS, 12);
    const p = find(s, 100);
    expect(Math.abs(s.windowS - 4)).toBeLessThan(1e-9);
    expect(p.cpu).toBeCloseTo(50, 3);
    expect(p.rd).toBe(2048);
    expect(p.watts).toBeCloseTo(6, 3); // half the ticks
    expect(find(s, 200).watts).toBeCloseTo(6, 3);
    expect(find(s, 1000).cpu).toBe(0);

    // down to 950 (between the thresholds): stays at 4 s
    for (let i = 948; i < 1148; i++) fs.rmSync(`${root}/${1000 + i}`, { recursive: true });
    s.scan(11000 * MS, 10);
    expect(s.n).toBe(950);
    expect(s.periodNs).toBe(L);
    // below 900: back to 2 s
    for (let i = 848; i < 948; i++) fs.rmSync(`${root}/${1000 + i}`, { recursive: true });
    s.scan(15000 * MS, 10);
    expect(s.n).toBe(850);
    expect(s.periodNs).toBe(S);
    // up to 1,050 (between): stays at 2 s
    for (let i = 848; i < 1048; i++) fakeStatOnly(root, 1000 + i);
    s.scan(17000 * MS, 10);
    expect(s.n).toBe(1050);
    expect(s.periodNs).toBe(S);
    // a pause keeps the period (it follows the host) but needs a new window
    s.reset();
    expect(s.due(17001 * MS, 0)).toBe(true);
    expect(s.periodNow()).toBe(S);
  } finally {
    s.close();
    fs.rmSync(root, { recursive: true });
  }
});

test("xz: an LZMA chunk whose range coder does not end at code 0 is corrupt", () => {
  // import.zig's fixture: python lzma.compress(text, check=CHECK_CRC32,
  // preset=0), one LZMA chunk, its data at bytes 30..85
  const text = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n";
  const good = new Uint8Array(Buffer.from(
    "fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a",
    "hex",
  ));
  expect(Buffer.from(xzDecode(good)).toString("latin1")).toBe(text);
  const errOf = (b: Uint8Array): string | null => {
    try {
      xzDecode(b);
      return null;
    } catch (e) {
      expect(e instanceof XzError).toBe(true);
      return (e as Error).message;
    }
  };
  // the last data byte 0x00 -> 0x01: the same text, but code != 0 at the end
  const bad = good.slice();
  bad[84]! ^= 0x01;
  expect(errOf(bad)).toBe("ReadFailed");
  // every one of the 440 single-bit flips of the LZMA data is rejected, as by
  // liblzma (Python)
  const accepted: string[] = [];
  for (let i = 30; i < 85; i++)
    for (let bit = 0; bit < 8; bit++) {
      const y = good.slice();
      y[i]! ^= 1 << bit;
      if (errOf(y) === null) accepted.push(`${i}.${bit}`);
    }
  expect(accepted).toEqual([]);
});
