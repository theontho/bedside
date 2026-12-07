// The Zig regression tests of branch zig-fixes2 (parity/REPORT.md "Fixes on
// branch zig-fixes2"), ported.
import { test, expect } from "bun:test";
import * as config from "../src/config.ts";
import * as fleet from "../src/fleet.ts";
import { parseTable } from "../src/import.ts";
import * as pbox from "../src/panels.ts";
import * as sys from "../src/sys.ts";
import * as term from "../src/term.ts";
import * as tui from "../src/tui.ts";
import { crc64, xzDecode, XzError } from "../src/xz.ts";

const enc = (s: string) => new Uint8Array(Buffer.from(s, "utf8"));

test("fmtCut keeps what fits and ends a cut text with an ellipsis", () => {
  expect(sys.fmtCut(10, "abc 12")).toBe("abc 12");
  expect(sys.fmtCut(10, "0123456789")).toBe("0123456789"); // exactly full
  expect(sys.fmtCut(10, "0123456789a")).toBe("0123456…");
  // never inside a character: "é" (2 bytes) would straddle byte 7
  expect(sys.fmtCut(10, "abcdefééé")).toBe("abcdef…");
  expect(sys.fmtCut(10, "€€€€")).toBe("€€…");
  expect(sys.fmtCut(2, "abc")).toBe("a");
});

// ---------------------------------------------------------------- TUI

function fakeApp(): tui.App {
  const app = new tui.App(config.defaults());
  app.hosts.push({ name: "local", addr: "/nonexistent-vitals-ts" });
  app.info.setStr("host=gpu-box\nos=linux\ncpu=Ryzen 5 5600X\ncores=12\ninterval=1\nprocs=cpu,mem,disk,energy\nsensors=1\n");
  app.haveData = true;
  app.loaded = 0;
  let p = "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n";
  for (let i = 0; i < 60; i++) p += `${1000 + i}\tsecretuser\t${99 - i}.5\t${(60 - i) * 1048576}\t${i * 4096}\t${i * 512}\t-\t-\t${i % 7}.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n`;
  app.pv.onProcs(p);
  app.pv.onSensors("t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\nfans\tnct6798 fan2\trpm\t1203\t2400\n");
  return app;
}

function row(s: term.Screen, y: number): string {
  return Array.from(s.ch.subarray(y * s.w, (y + 1) * s.w), (c) => (c < 128 ? String.fromCharCode(c) : "?")).join("");
}

test("a status message too long for its buffer is cut with an ellipsis, not dropped", () => {
  const app = fakeApp();
  const addr = `/private/var/folders/xy/${"d".repeat(120)}/T/vitals-parity/host-unknown/vitals.sock`;
  app.setStatus(`cannot connect to nope (${addr}); retrying in 1s (r now)`);
  expect(app.status.startsWith("cannot connect to nope (/private")).toBe(true);
  expect(app.status.endsWith("retrying in 1s (r now)")).toBe(true); // 191 bytes: fits
  // longer than the buffer: the first STATUS_MAX - 3 bytes on a character
  // boundary, then "…"
  app.setStatus(`cannot connect to ${"€".repeat(300)}`);
  const n = sys.byteLen(app.status);
  expect(n <= tui.STATUS_MAX && n > tui.STATUS_MAX - 6).toBe(true);
  expect(app.status.endsWith("€…")).toBe(true);
});

test("leaving the btop view stops the process and sensor requests", () => {
  const app = fakeApp();
  app.scr.resize(200, 55);
  app.draw();
  expect(app.pv.want_procs && app.pv.want_sensors).toBe(true);
  app.style = "classic";
  app.draw();
  expect(app.pv.want_procs || app.pv.want_sensors).toBe(false);
  app.style = "btop";
  app.draw();
  expect(app.pv.want_procs).toBe(true);
  app.showJobs = true;
  app.draw();
  expect(app.pv.want_procs || app.pv.want_sensors).toBe(false);
  app.showJobs = false;
  // `o` hides the boxes
  app.panels_flip = true;
  app.draw();
  expect(app.pv.want_procs || app.pv.want_sensors).toBe(false);
  app.panels_flip = false;
  app.draw();
  expect(app.pv.want_procs).toBe(true);
  // too small to draw anything
  app.scr.resize(10, 1);
  app.draw();
  expect(app.pv.want_procs || app.pv.want_sensors).toBe(false);
});

test("sort keys do nothing in the classic view", async () => {
  const app = fakeApp();
  app.scr.resize(200, 55);
  app.style = "classic";
  app.draw();
  const key = app.pv.key;
  await app.onKeys(enc("m"));
  expect(app.pv.key).toBe(key);
});

test("process box below 35 columns: the header lines up with the rows", () => {
  const app = fakeApp();
  for (const w of [22, 28, 30, 34, 36, 40, 60]) {
    app.scr.resize(w, 12);
    app.scr.clear();
    pbox.procBox(app, { x: 0, y: 0, w, h: 12 });
    const head = row(app.scr, 1);
    const r = row(app.scr, 2);
    // fakeApp's first row: cpu 99.5, name sshd-session
    expect(head.indexOf("Cpu%")).toBeGreaterThanOrEqual(0);
    expect(head.indexOf("Cpu%")).toBe(r.indexOf("99.5"));
    expect(head.indexOf("Program")).toBeGreaterThanOrEqual(0);
    expect(head.indexOf("Program")).toBe(r.indexOf("sshd-session"));
  }
});

// ---------------------------------------------------------------- fleet

test("fleet: the top process name is cut to 32 bytes on a character boundary", () => {
  const f = new fleet.Fleet([{ name: "local", addr: "/x" }]);
  const h = f.hosts[0]!;
  const cases: [string, string][] = [
    ["Ä".repeat(20), "Ä".repeat(16)], // 2-byte: 32 bytes exactly
    ["€".repeat(20), "€".repeat(10)], // 3-byte: 30, not 33
    ["\u{1f600}".repeat(9), "\u{1f600}".repeat(8)], // 4-byte: 32
    ["a".repeat(40), "a".repeat(32)],
    [`${"x".repeat(31)}Ä`, "x".repeat(31)], // a character straddling byte 32
    ["short Ä", "short Ä"],
  ];
  for (const [name, want] of cases) {
    fleet.onTop(h, enc(`sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t${name}\t\n`));
    expect(h.topName).toBe(want);
  }
});

test("fleet: duplicate hosts do not depend on which info frame arrives first", () => {
  const hosts = [
    { name: "local", addr: "/x" },
    { name: "mac", addr: "/y" },
    { name: "other", addr: "/z" },
  ];
  const names = ["host=MacBookPro\n", "host=MacBookPro\n", "host=gpu-box\n"];
  for (const order of [[0, 1, 2], [1, 0, 2], [2, 1, 0], [1, 2, 0]]) {
    const f = new fleet.Fleet(hosts);
    let closed = 0;
    // a connected host and one with a connect in progress
    f.hosts[1]!.conn = { close: () => closed++ } as unknown as fleet.FHost["conn"];
    f.hosts[1]!.reconnectAtNs = 5;
    for (const i of order) {
      f.hosts[i]!.info.setStr(names[i]!);
      f.markDups();
    }
    expect(f.hosts.map((h) => h.dup)).toEqual([false, true, false]);
    expect(f.hosts[1]!.conn).toBeNull();
    expect(f.hosts[1]!.reconnectAtNs).toBe(0);
    expect(closed).toBe(1);
  }
  // a pending connect is dropped too
  const f = new fleet.Fleet(hosts);
  f.hosts[1]!.pending = true;
  f.hosts[1]!.info.setStr(names[1]!);
  f.hosts[0]!.info.setStr(names[0]!);
  f.markDups();
  expect(f.hosts[1]!.dup).toBe(true);
  expect(f.hosts[1]!.pending).toBe(false);
});

// ---------------------------------------------------------------- import

const unhex = (h: string) => new Uint8Array(Buffer.from(h, "hex"));
const text = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n";
// python lzma (preset 0: one stored LZMA2 chunk, so a flipped data byte
// still decodes) and `xz -0 --block-size=20` (three blocks with sizes)
const crc32x = unhex("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a");
const crc64x = unhex("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a");
const shax = unhex("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a");
const nonex = unhex("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a");
const multix = unhex("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a");
const all = [crc32x, crc64x, shax, nonex, multix];

const dec = (b: Uint8Array) => Buffer.from(xzDecode(b)).toString("latin1");
function errOf(b: Uint8Array): string | null {
  try {
    xzDecode(b);
    return null;
  } catch (e) {
    expect(e instanceof XzError).toBe(true);
    return (e as Error).message;
  }
}

test("xz: block checks, index and footer are verified; any cut is an error", () => {
  for (const x of all) {
    expect(dec(x)).toBe(text);
    // trailing bytes after the footer are ignored
    expect(dec(Buffer.concat([x, Buffer.from("\x00\x00\x00\x00junk", "latin1")]))).toBe(text);
    // every cut is an error
    for (let n = 0; n < x.length; n++) expect(errOf(x.subarray(0, n))).not.toBeNull();
  }
  // cut in the single-block CRC32 archive's check field (std lost the block)
  expect(errOf(crc32x.subarray(0, 12 + 12 + 3 + 52 + 1 + 2))).toBe("ReadFailed");
  // a data byte changed ("1,2" -> "1,3"): the check rejects it
  for (const x of [crc32x, crc64x, shax, multix]) {
    const bad = x.slice();
    const at = Buffer.from(bad).lastIndexOf("1,2\n");
    bad[at + 2] = 0x33;
    expect(errOf(bad)).toBe("ReadFailed");
  }
  all.forEach((x, xi) => {
    for (let i = 12; i < x.length; i++) {
      const bad = x.slice();
      bad[i]! ^= 0x10;
      const e = errOf(bad);
      // check "none" relies on the index's sizes and CRC
      if (e === null && xi !== 3) expect(dec(bad)).toBe(text);
    }
  });
  // the stream header keeps Zig's error names
  expect(errOf(enc("not xz at all"))).toBe("NotXzStream");
  expect(errOf(crc32x.subarray(0, 8))).toBe("EndOfStream");
  const hb = crc32x.slice();
  hb[7] = 4;
  expect(errOf(hb)).toBe("WrongChecksum");
});

test("xz: CRC-64/XZ check value", () => {
  // the catalogue check value of CRC-64/XZ: "123456789" -> 0x995dc9bbdf1939fa
  expect(crc64(enc("123456789"))).toEqual([0xdf1939fa, 0x995dc9bb]);
  expect(crc64(new Uint8Array(0))).toEqual([0, 0]);
});

test("csv rows: memory grows linearly with the row count", () => {
  // Zig copied every column one element longer per row; columns here are
  // arrays that grow by push: check the parse is right and not slow
  for (const rows of [500, 1000, 20000]) {
    let t = "#ht1 host=t\n#cols t,cpu/10,load1/100,mused,mfree,t.cpu/10\n";
    for (let i = 0; i < rows; i++) t += `${1796600000 + i},${i % 1000},${i % 300},${i},${i * 2},${400 + (i % 90)}\n`;
    const t0 = performance.now();
    const tb = parseTable(t, false);
    expect(performance.now() - t0).toBeLessThan(5000);
    expect(tb.segments[0]!.cols[0]!.length).toBe(rows);
    expect(tb.segments[0]!.cols[0]![rows - 1]).toBe(1796600000 + rows - 1);
    expect(tb.segments[0]!.cols[3]![rows - 1]).toBe(rows - 1);
  }
});
