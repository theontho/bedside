import { test, expect } from "bun:test";
import * as fs from "node:fs";
import * as os from "node:os";
import { Buf, Reader, Scratch, MISSING, crc32 } from "../src/codec.ts";
import * as store from "../src/store.ts";
import * as sys from "../src/sys.ts";
import { Db } from "../src/db.ts";
import { Registry } from "../src/series.ts";

function tmp(tag: string): string {
  return fs.mkdtempSync(`${os.tmpdir()}/vitals-ts-test-${tag}-`);
}

test("chunk round trip and crc", () => {
  const s = new Scratch();
  const w = new store.ChunkWriter(s, store.Kind.raw, 3600, 1, 3600);
  const a = Array.from({ length: 3600 }, (_, i) => i % 100);
  const b = new Array(3600).fill(MISSING);
  b[5] = -7;
  w.addSeries("cpu", 10, [a]);
  w.addSeries("n.eth0.rx", 1, [b]);
  const data = w.finish().slice();
  const cr = store.ChunkReader.open(data);
  expect(cr.nseries).toBe(2);
  const out = new Float64Array(3600);
  const e1 = cr.next()!;
  expect(e1.name).toBe("cpu");
  expect(e1.scale).toBe(10);
  store.decodeEntry(e1, [out]);
  expect(Array.from(out)).toEqual(a);
  store.decodeEntry(cr.next()!, [out]);
  expect(Array.from(out)).toEqual(b);
  expect(cr.next()).toBeNull();
  data[40] = data[40]! ^ 0x10;
  expect(() => store.ChunkReader.open(data)).toThrow();
});

test("a batch changes nothing until flush, then renames everything", () => {
  const root = tmp("batch");
  const ref = tmp("batchref");
  const s = new Scratch();
  const tiers = store.defaultTiers();
  const day = 1_796_515_200;
  const raw = [{ name: "x", scale: 1, vals: Array.from({ length: 3600 }, (_, i) => i) }];
  for (let k = 0; k < 2; k++) {
    store.rollupInto(s, ref, tiers.m1, day + k * 3600, 1, raw);
    store.rollupInto(s, ref, tiers.m15, day + k * 3600, 1, raw);
  }
  const final = `${root}/1m/${day}.vch`;
  const tmpf = `${root}/1m/.tmp-${day}.vch`;
  // dropped without a flush: no chunk, no temp file left
  let b = new store.Batch(root);
  store.rollupInto(s, root, tiers.m1, day, 1, raw, b);
  expect(fs.existsSync(final)).toBe(false);
  expect(fs.existsSync(tmpf)).toBe(true);
  b.discard();
  expect(fs.existsSync(tmpf)).toBe(false);
  b = new store.Batch(root);
  for (let k = 0; k < 2; k++) {
    store.rollupInto(s, root, tiers.m1, day + k * 3600, 1, raw, b);
    store.rollupInto(s, root, tiers.m15, day + k * 3600, 1, raw, b);
  }
  expect(b.pending.length).toBe(2); // one file per tier, rewritten
  expect(fs.existsSync(final)).toBe(false);
  b.flush();
  expect(b.pending.length).toBe(0);
  for (const tier of [tiers.m1, tiers.m15]) {
    const cs = store.chunkStart(tier, day);
    expect(Buffer.compare(store.readChunk(store.tierDir(root, tier.name), cs), store.readChunk(store.tierDir(ref, tier.name), cs))).toBe(0);
  }
  fs.rmSync(root, { recursive: true });
  fs.rmSync(ref, { recursive: true });
});

test("rollups merge hours and queries read them", () => {
  const root = tmp("rollup");
  const s = new Scratch();
  const tiers = store.defaultTiers();
  const day = 1_796_515_200;
  let vals = Array.from({ length: 3600 }, (_, i) => i);
  store.rollupInto(s, root, tiers.m1, day, 1, [{ name: "x", scale: 1, vals }]);
  store.rollupInto(s, root, tiers.m15, day, 1, [{ name: "x", scale: 1, vals }]);
  vals = Array.from({ length: 3600 }, (_, i) => (i < 600 ? MISSING : 50));
  store.rollupInto(s, root, tiers.m1, day + 3600, 1, [{ name: "x", scale: 1, vals }, { name: "y", scale: 10, vals }]);
  const res = store.newResult(["x", "y", "z"], day, day + 7200, 60, "1m");
  store.queryFiles(root, tiers.m1, res);
  const x = res.find("x")!;
  expect(x.aggs.n[0]).toBe(60);
  expect(x.aggs.min[0]).toBe(0);
  expect(x.aggs.max[0]).toBe(59);
  expect(Math.abs(x.aggs.avg(0)! - 29.5)).toBeLessThan(0.51);
  expect(x.aggs.n[60]).toBe(0);
  expect(x.aggs.min[70]).toBe(50);
  const y = res.find("y")!;
  expect(y.scale).toBe(10);
  expect(y.aggs.n[100]).toBe(60);
  const r2 = store.newResult(["x"], day, day + 3600, 3600, "15m");
  store.queryFiles(root, tiers.m15, r2);
  expect(r2.series[0]!.aggs.n[0]).toBe(3600);
  expect(r2.series[0]!.aggs.max[0]).toBe(3599);
  const t2 = { ...tiers.m1, retention: 86400 };
  expect(store.applyRetention(root, t2, day + 86400 + 100)).toBe(0);
  expect(store.applyRetention(root, t2, day + 2 * 86400 + 100)).toBe(1);
  fs.rmSync(root, { recursive: true });
});

test("pickTier", () => {
  const t = store.defaultTiers();
  const now = 1_800_000_000;
  expect(store.pickTier(t, now - 3600, 1, now).name).toBe("raw");
  expect(store.pickTier(t, now - 86400, 120, now).name).toBe("1m");
  expect(store.pickTier(t, now - 40 * 86400, 1, now).name).toBe("1m");
  expect(store.pickTier(t, now - 30 * 86400, 3600, now).name).toBe("15m");
});

test("mergeBuckets", () => {
  const root = tmp("merge");
  const tiers = store.defaultTiers();
  const start = 1_796_601_600;
  const n = new Array(30).fill(60);
  n[5] = 0;
  const mn = Array.from({ length: 30 }, (_, i) => i);
  const av = Array.from({ length: 30 }, (_, i) => 10 + i);
  const mx = Array.from({ length: 30 }, (_, i) => 100 + i);
  store.mergeBuckets(new Scratch(), root, tiers.m15, [{ name: "cpu", scale: 10, start, interval: 60, n, min: mn, avg: av, max: mx }]);
  const res = store.newResult(["cpu"], start, start + 1800, 900, "15m");
  store.queryFiles(root, tiers.m15, res);
  const s = res.find("cpu")!;
  expect(s.aggs.n[0]).toBe(14 * 60);
  expect(s.aggs.max[0]).toBe(114);
  expect(s.aggs.max[1]).toBe(129);
  fs.rmSync(root, { recursive: true });
});

test("bad chunks: scale 0 and absurd start", () => {
  const root = tmp("bad");
  const s = new Scratch();
  const tiers = store.defaultTiers();
  const hour = 1_796_594_400;
  const dir = store.tierDir(root, "raw");
  sys.mkdirp(dir);
  const vals = new Array(3600).fill(50);
  const chunks: [number, bigint, number][] = [
    [hour, BigInt(hour), 10], [hour + 3600, BigInt(hour + 3600), 0], [hour + 7200, BigInt(hour + 7200), 10],
    [hour + 10800, 9223372036854775807n - 100n, 10], [hour + 14400, -9223372036854775808n + 100n, 10],
  ];
  for (const [ns, hs, sc] of chunks) {
    const w = new store.ChunkWriter(s, store.Kind.raw, hs, 1, 3600);
    w.addSeries("x", sc, [vals]);
    sys.writeAtomic(dir, `${ns}.vch`, w.finish());
  }
  sys.writeAtomic(dir, `${9223372036854775807n - 5n}.vch`, "junk");
  for (const step of [1, 2, 3600]) {
    const res = store.newResult(["x"], hour, hour + 5 * 3600, step, "raw");
    store.queryFiles(root, tiers.raw, res);
    const x = res.find("x")!;
    expect(x.scale).toBe(10);
    expect(x.aggs.min[0]).toBe(50);
    expect(x.aggs.n[Math.floor((3600 + 5) / step)]).toBeGreaterThan(0);
  }
  expect(store.applyRetention(root, tiers.raw, hour)).toBe(0);
  expect(store.rescale(5, 0, 10)).toBe(sys.TWO63);
  expect(store.rescale(-5, 0, 10)).toBe(-sys.TWO63);
  expect(store.rescale(0, 0, 10)).toBe(0);
  fs.rmSync(root, { recursive: true });
});

test("newResult saturates", () => {
  expect(store.newResult(["x"], 9223372036854775807n - 10n, -9223372036854775808n, 1, "raw").nb).toBe(0);
  expect(store.newResult(["x"], 9223372036854775807n - 10n, 9223372036854775807n, 4294967295, "raw").nb).toBe(1);
});

test("db append, torn tail recovery, seal", () => {
  const root = tmp("db");
  const hour = 1_796_594_400;
  {
    const reg = new Registry();
    const db = new Db(root, store.defaultTiers(), reg);
    db.recover(hour + 10);
    reg.add("cpu", 10);
    reg.add("mem.used", 1);
    for (let t = hour + 10; t < hour + 110; t++) db.append(t, [(t % 7) * 10, 1000 + (t % 3)]);
    db.sync();
    fs.appendFileSync(db.walPath(), Buffer.from([50, 0, 0, 0, 1, 2]));
  }
  {
    const reg = new Registry();
    reg.add("mem.used", 1);
    const db = new Db(root, store.defaultTiers(), reg);
    db.log = () => {};
    db.recover(hour + 200);
    const cpu = reg.find("cpu")!;
    const mem = reg.find("mem.used")!;
    expect(db.valueAt(cpu, hour + 50)).toBe(((hour + 50) % 7) * 10);
    expect(db.valueAt(mem, hour + 109)).toBe(1000 + ((hour + 109) % 3));
    expect(db.valueAt(mem, hour + 110)).toBe(MISSING);
    const vals = [5, MISSING];
    vals[mem] = 7;
    vals[cpu] = 3;
    db.append(hour + 200, vals);
    db.append(hour + 3600 + 5, vals);
    const q = db.query(["cpu", "mem.used"], hour, hour + 7200, 60);
    expect(q.tier).toBe("1m");
    expect(q.find("cpu")!.aggs.n[1]).toBe(50);
    expect(q.find("cpu")!.aggs.n[60]).toBe(1);
    const r = db.query(["cpu"], hour, hour + 7200, 1);
    expect(r.tier).toBe("raw");
    expect(r.series[0]!.aggs.min[200]).toBe(3);
    db.close();
  }
  {
    const reg = new Registry();
    const db = new Db(root, store.defaultTiers(), reg);
    db.recover(hour + 3700);
    expect(db.valueAt(reg.find("cpu")!, hour + 3605)).toBe(3);
    db.sync();
  }
  {
    const reg = new Registry();
    const db = new Db(root, store.defaultTiers(), reg);
    db.recover(hour + 4 * 3600);
    expect(store.listChunks(store.tierDir(root, "raw"))).toEqual([hour, hour + 3600]);
  }
  fs.rmSync(root, { recursive: true });
});

function rec(w: Buf, p: Buf) { w.u32(p.len); w.u32(crc32(p.items())); w.bytes(p.items()); }

test("WAL replay: overflowing deltas and absurd starts", () => {
  const root = tmp("wal");
  const now = 1_796_594_400 + 5;
  {
    const reg = new Registry();
    const db = new Db(root, store.defaultTiers(), reg);
    db.log = () => {};
    const wal = new Buf(), p = new Buf();
    p.byte(0x48); p.i64(BigInt(store.chunkStart(db.tiers.raw, now))); p.u32(db.interval); rec(wal, p);
    p.clear(); p.byte(0x44); p.varint(0); p.varint(1); p.str("x"); rec(wal, p);
    for (let slot = 0; slot < 3; slot++) { p.clear(); p.byte(0x53); p.varint(slot); p.varint(1); p.varint(18446744073709551614n); rec(wal, p); }
    sys.writeAtomic(root, "wal", wal.items());
    db.recover(now);
    db.close();
  }
  for (const start of [9223372036854775807n - 100n, -9223372036854775808n + 7n, 1_796_594_400n]) {
    const reg = new Registry();
    const db = new Db(root, store.defaultTiers(), reg);
    db.log = () => {};
    const wal = new Buf(), p = new Buf();
    p.byte(0x48); p.i64(start); p.u32(db.interval); rec(wal, p);
    p.clear(); p.byte(0x44); p.varint(0); p.varint(0); p.str("x"); rec(wal, p);
    p.clear(); p.byte(0x53); p.varint(3599); p.varint(1); p.varint(5); rec(wal, p);
    sys.writeAtomic(root, "wal", wal.items());
    db.recover(now);
    expect(db.openStart).toBe(store.chunkStart(db.tiers.raw, now));
    const id = reg.find("x");
    if (id !== null) {
      expect(reg.get(id).scale).toBe(1);
      expect(db.valueAt(id, Number(start) + 3599)).toBe(2);
      db.append(now + 1, [7]);
    } else db.append(now + 1, []);
    db.close();
  }
  // random garbage
  let seed = 99;
  const rnd = () => ((seed = (seed * 1103515245 + 12345) >>> 0) / 4294967296);
  for (let it = 0; it < 50; it++) {
    const reg = new Registry();
    const db = new Db(root, store.defaultTiers(), reg);
    db.log = () => {};
    const junk = new Uint8Array(Math.floor(rnd() * 300)).map(() => Math.floor(rnd() * 256));
    sys.writeAtomic(root, "wal", junk);
    db.recover(1_796_594_400 + 5);
    db.close();
  }
  fs.rmSync(root, { recursive: true });
});
