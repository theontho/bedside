// Fuzzing with mutated but CRC-valid input: the WAL, chunk files, job block
// files, query result frames and xz archives. Decoders may reject input (with
// their own error types) but must never crash with anything else, hang or
// return values outside their types.
import { test, expect, setDefaultTimeout } from "bun:test";
import * as fs from "node:fs";
import * as os from "node:os";
import { Buf, Corrupt, MISSING, Scratch, crc32 } from "../src/codec.ts";
import * as store from "../src/store.ts";
import * as proto from "../src/proto.ts";
import * as jobs from "../src/jobs.ts";
import * as sys from "../src/sys.ts";
import { Db } from "../src/db.ts";
import { Registry } from "../src/series.ts";
import { xzDecode, XzError } from "../src/xz.ts";
import { parseTable, mapName, convert } from "../src/import.ts";

const ITER = Number(process.env.FUZZ_ITER ?? 400);
setDefaultTimeout(600_000);
let seed = 12345;
const rnd = () => (seed = (Math.imul(seed, 1103515245) + 12345) >>> 0) / 4294967296;
const ri = (n: number) => Math.floor(rnd() * n);

/** Flip, set, insert or delete a few bytes. */
function mutate(src: Uint8Array): Uint8Array {
  let b = Array.from(src);
  const n = 1 + ri(4);
  for (let k = 0; k < n && b.length > 0; k++) {
    const at = ri(b.length);
    switch (ri(5)) {
      case 0: b[at] = b[at]! ^ (1 << ri(8)); break;
      case 1: b[at] = [0, 0xff, 0x7f, 0x80][ri(4)]!; break;
      case 2: b.splice(at, 0, ri(256)); break;
      case 3: b.splice(at, 1); break;
      default: b[at] = ri(256);
    }
  }
  return Uint8Array.from(b);
}

/** Records are u32 len, u32 crc, payload: mutate payloads, then fix the CRCs. */
function mutateFramed(data: Uint8Array): Uint8Array {
  const recs: Uint8Array[] = [];
  const dv = new DataView(data.buffer, data.byteOffset, data.byteLength);
  for (let pos = 0; pos + 8 <= data.length; ) {
    const len = dv.getUint32(pos, true);
    recs.push(data.slice(pos + 8, pos + 8 + len));
    pos += 8 + len;
  }
  const out = new Buf();
  for (const r of recs) {
    const p = rnd() < 0.3 ? mutate(r) : r;
    out.u32(p.length);
    out.u32(crc32(p));
    out.bytes(p);
  }
  return out.items().slice();
}

function tmp(tag: string): string {
  return fs.mkdtempSync(`${os.tmpdir()}/vitals-ts-fuzz-${tag}-`);
}

test("WAL replay survives mutated CRC-valid records", () => {
  const root = tmp("wal");
  const hour = 1_796_594_400;
  {
    const reg = new Registry();
    const db = new Db(root, store.defaultTiers(), reg);
    db.log = () => {};
    db.recover(hour + 10);
    reg.add("cpu", 10);
    reg.add("mem.used", 1);
    reg.add("n.eth0.rx", 1);
    for (let t = hour + 10; t < hour + 200; t++) db.append(t, [(t % 7) * 10, 1e12 + (t % 3), t % 5 === 0 ? MISSING : -t]);
    db.close();
  }
  const good = fs.readFileSync(`${root}/wal`);
  for (let it = 0; it < ITER; it++) {
    sys.writeAtomic(root, "wal", mutateFramed(good));
    const reg = new Registry();
    const db = new Db(root, store.defaultTiers(), reg);
    db.log = () => {};
    db.recover(hour + 300);
    for (let id = 0; id < reg.count(); id++) {
      const v = db.valueAt(id, hour + 100);
      expect(v === MISSING || (Number.isFinite(v) && Number.isInteger(v))).toBe(true);
    }
    db.append(hour + 301, new Array(reg.count()).fill(1));
    db.close();
    for (const f of fs.readdirSync(`${root}/raw`)) fs.unlinkSync(`${root}/raw/${f}`);
  }
  fs.rmSync(root, { recursive: true });
});

test("chunk reader survives mutated CRC-valid chunks", () => {
  const s = new Scratch();
  const w = new store.ChunkWriter(s, store.Kind.rollup, 86400 * 20000, 60, 1440);
  const cols = [0, 1, 2, 3].map((c) => Array.from({ length: 1440 }, (_, i) => (i % 9 === 0 ? MISSING : c * 1000 + i * (c + 1))));
  w.addSeries("cpu", 10, cols);
  w.addSeries("g0.pw", 10, cols.map((c) => c.map((v) => (v === MISSING ? v : v * 1e9))));
  const good = w.finish().slice();
  const out = [0, 1, 2, 3].map(() => new Float64Array(1440));
  for (let it = 0; it < ITER * 4; it++) {
    const m = mutate(good.subarray(0, good.length - 4));
    const d = new Uint8Array(m.length + 4);
    d.set(m);
    new DataView(d.buffer).setUint32(m.length, crc32(m), true);
    try {
      const cr = store.ChunkReader.open(d);
      for (let e = cr.next(); e !== null; e = cr.next()) {
        store.decodeEntry(e, out.slice(0, e.ncols));
        let bad = 0;
        for (const o of out) for (const v of o) if (!Number.isFinite(v) && v !== MISSING) bad++;
        expect(bad).toBe(0);
      }
    } catch (e) {
      expect(e instanceof Corrupt || (e instanceof Error && /Corrupt|BadVersion|Unsupported|TooLarge/.test(e.message))).toBe(true);
    }
  }
});

test("job block files survive mutated CRC-valid frames", () => {
  const dir = tmp("jobs");
  const s = new Scratch();
  const p = new Buf();
  const day = 1_796_515_200;
  const file = new Buf();
  for (let b = 0; b < 4; b++) {
    const block = jobs.SERIES_NAMES.map((_, i) => Int32Array.from({ length: jobs.BLOCK_SLOTS }, (_, k) => (k % 11 === 0 ? -2147483648 : i * 100 + k)));
    p.clear();
    jobs.encodeBlock(p, s, "L7", "job.service", day + b * jobs.BLOCK_SLOTS * jobs.INTERVAL, block);
    file.u32(p.len);
    file.u32(crc32(p.items()));
    file.bytes(p.items());
  }
  const good = file.items().slice();
  for (let it = 0; it < ITER; it++) {
    fs.writeFileSync(`${dir}/${day}.vjs`, mutateFramed(good));
    const res = jobs.readJobSeries(dir, "L7", 0);
    for (const sr of res.series) for (let i = 0; i < sr.aggs.length; i++) if (sr.aggs.n[i]! > 0) expect(Number.isFinite(sr.aggs.avg(i)!)).toBe(true);
  }
  fs.rmSync(dir, { recursive: true });
});

test("query result frames: mutated payloads decode or throw Corrupt", () => {
  const res = store.newResult(["cpu", "mem.used"], 1_796_594_400, 1_796_598_000, 60, "1m");
  const b = new Buf();
  proto.encodeResult(b, res);
  const good = b.items().slice(5);
  for (let it = 0; it < ITER * 4; it++) {
    try {
      const f = proto.decodeResult(mutate(good));
      for (const s of f.series) expect(s.b.length).toBe(f.nb * 4);
    } catch (e) {
      expect(e instanceof Corrupt || (e instanceof Error && e.message === "Corrupt")).toBe(true);
    }
  }
});

// lzma.compress() output from Python (CRC64 check), text "#ht1 host=x\n" * 40
const XZ_SAMPLE = Buffer.from(
  "/Td6WFoAAATm1rRGAgAhARYAAAB0L+Wj4AHfABVdABGaCoMQRUqhxolKoLrMuqJZAoQAAAAAAAAukuiEwkZLnQABMeADAAAA5GgSNrHEZ/sCAAAAAARZWg==",
  "base64",
);

test("xz: decodes Python lzma output and rejects mutations cleanly", () => {
  const text = Buffer.from(xzDecode(XZ_SAMPLE)).toString("latin1");
  expect(text).toBe("#ht1 host=x\n".repeat(40));
  // only the first stream is read; what follows its footer is ignored (Zig)
  const twice = Buffer.concat([XZ_SAMPLE, Buffer.alloc(4), XZ_SAMPLE]);
  expect(xzDecode(twice).length).toBe(text.length);
  for (let it = 0; it < ITER * 4; it++) {
    try {
      xzDecode(mutate(XZ_SAMPLE), 1 << 20);
    } catch (e) {
      expect(e instanceof XzError).toBe(true);
    }
  }
});

test("host-telemetry archive and csv parsing (Zig tests)", () => {
  const t = parseTable("#ht1 host=gpu-box os=Linux interval=1\n#meta {}\n#cols t,cpu/10,mused\n#rows 3\n1796600000,1,1\n455,,5\n20000,0,-100\n", true);
  expect(t.host).toBe("gpu-box");
  const sg = t.segments[0]!;
  expect(sg.cols[0]![2]).toBe(1796600002);
  expect(sg.cols[1]![1]).toBe(MISSING);
  expect(sg.cols[1]![2]).toBe(460);
  expect(sg.cols[2]![2]).toBe(19900);
  const c = parseTable("#ht1 host=gpu-box\n#cols t,cpu/10,load1/100\n1796600000,455,120\n1796600001,,130\n1796600002,44", false);
  expect(c.segments[0]!.cols[0]!.length).toBe(2);
  expect(c.segments[0]!.cols[1]![1]).toBe(MISSING);
  expect(() => parseTable("#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n", true)).toThrow();
  expect(() => parseTable("#cols t,cpu/10\n#rows 2\n,1\n1,1\n", true)).toThrow();
  expect(() => parseTable("#cols t,cpu/10\n9000000000000000000,5\n", false)).toThrow();
  const io = mapName("st.iof")!;
  expect(io.name).toBe("psi.io.f");
  expect(convert(250, 1, io)).toBe(25);
  expect(convert(731, 10, mapName("t.cpu")!)).toBe(73);
  expect(mapName("cbusy")!.name).toBe("ht.cbusy");
  expect(mapName("psi.cpu")).toBeNull();
  expect(convert(9e18, 1, mapName("cpu")!)).toBe(2 ** 63);
});

// The keyed-line parsers must agree with a plain split of every line.
test("vmstat and arcstats fast parsers match the line-by-line reference", async () => {
  const parse = await import("../src/parse.ts");
  const ref = (text: string, keys: string[], col: number) => {
    const o: Record<string, number> = Object.fromEntries(keys.map((k) => [k, 0]));
    for (const line of text.split("\n")) {
      const f = parse.fields(line);
      if (f.length < col + 1) continue;
      const v = parse.parseU64(f[col]!);
      if (v !== null && keys.includes(f[0]!)) o[f[0]!] = v;
    }
    return o;
  };
  const vm = "nr_free_pages 1\npswpin 12\npgmajfault 7\n pswpout\t99\nxpswpin 5\npswpinx 6\npswpin +3\npswpin 1_0\npgmajfault 18446744073709551615\n";
  const arc = "9 1 0x01 147 39984 1 2\nname type data\nhits 4 100\ndemand_data_hits 4 5\nmisses 4 3\nsize 4 1467000\nsize  4  x\n";
  const words = ["pswpin", "pswpout", "pgmajfault", "size", "hits", "misses", "x", "4", "12", " ", "\t", "\n", "_", "+"];
  for (let it = 0; it < ITER * 4; it++) {
    const base = it % 2 === 0 ? vm : arc;
    let t = base;
    for (let k = ri(6); k > 0; k--) {
      const at = ri(t.length + 1);
      t = t.slice(0, at) + words[ri(words.length)]! + t.slice(at + (rnd() < 0.3 ? 1 : 0));
    }
    expect(parse.parseVmstat(t)).toEqual(ref(t, ["pswpin", "pswpout", "pgmajfault"], 1) as never);
    expect(parse.parseArcstats(t)).toEqual(ref(t, ["size", "hits", "misses"], 2) as never);
  }
});

// Found by the WAL fuzzer: a header start of -504402606713087200 (inside
// Zig's 2^62 bound, beyond a double's exact range) made the rollup bucket
// loop stop advancing, so the daemon hung at startup.
test("WAL with a start beyond 2^53 does not hang recovery", () => {
  const root = tmp("walbig");
  const now = 1_796_594_400 + 300;
  for (const start of [-504402606713087200n, 504402606713087200n, -(2n ** 53n) + 3600n * 2n ** 30n]) {
    const reg = new Registry();
    const db = new Db(root, store.defaultTiers(), reg);
    db.log = () => {};
    const wal = new Buf(), p = new Buf();
    const rec = () => { wal.u32(p.len); wal.u32(crc32(p.items())); wal.bytes(p.items()); };
    p.byte(0x48); p.i64(start); p.u32(db.interval); rec();
    p.clear(); p.byte(0x44); p.varint(0); p.varint(10); p.str("cpu"); rec();
    for (let slot = 0; slot < 50; slot++) { p.clear(); p.byte(0x53); p.varint(slot); p.varint(1); p.varint(3); rec(); }
    sys.writeAtomic(root, "wal", wal.items());
    db.recover(now);
    expect(db.openStart).toBe(store.chunkStart(db.tiers.raw, now));
    db.close();
  }
  fs.rmSync(root, { recursive: true });
});
