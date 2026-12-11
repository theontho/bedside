// `vitals import-host-telemetry DIR`: import the archives of the older Python
// host-telemetry collector (raw/, 1m/ and 15m/ holding YYYY-MM-DD.htz (xz)
// and .csv files). Raw rows become raw chunks (within raw retention) and are
// rolled up like live data; days without raw files merge their 1m/15m
// archives into the rollup tiers. Hours vitals already has, and the current
// hour, are skipped. Mirrors testlangs/zig/src/import.zig.
import * as fs from "node:fs";
import { MISSING, Scratch } from "./codec.ts";
import type { Config } from "./config.ts";
import { flock, LOCK_EX, LOCK_NB } from "./libc_any.ts";
import * as store from "./store.ts";
import * as sys from "./sys.ts";
import { SysError } from "./sys.ts";
import { xzDecode } from "./xz.ts";

const MAX_IMPORT_TIME = 2 ** 34;
const I64_MAX = 9223372036854775807n;
const I64_MIN = -9223372036854775808n;
const MAX_SAFE_BIG = BigInt(Number.MAX_SAFE_INTEGER);

interface Segment {
  specs: string[];
  cols: number[][];
}
interface Table {
  host: string;
  segments: Segment[];
}
const rowsOf = (s: Segment) => (s.cols.length > 0 ? s.cols[0]!.length : 0);

class Corrupt extends Error {
  constructor(name = "Corrupt") {
    super(name);
  }
}

function specName(spec: string): string {
  const i = spec.indexOf("/");
  return i < 0 ? spec : spec.slice(0, i);
}
function specScale(spec: string): number {
  const i = spec.indexOf("/");
  if (i < 0) return 1;
  return Math.max(1, sys.parseU32(spec.slice(i + 1)) ?? 1);
}

/** Zig std.fmt.parseInt(i64, s, 10) as a bigint; throws its error names. */
function parseI64Z(s: string): bigint {
  const v = sys.parseIntZ(s, I64_MIN, I64_MAX);
  if (v === null) throw new Corrupt(/^[+-]?[0-9_]+$/.test(s) && s.length > 1 ? "Overflow" : "InvalidCharacter");
  return v;
}

export function parseTable(text: string, archive: boolean): Table {
  const t: Table = { host: "", segments: [] };
  const lines = text.split("\n");
  let li = 0;
  const next = () => (li < lines.length ? lines[li++]! : null);
  let cur: Segment | null = null;
  for (let line = next(); line !== null; line = next()) {
    if (line.length === 0) continue;
    if (line[0] === "#") {
      if (line.startsWith("#ht1")) {
        for (const w of line.split(" ")) if (w.startsWith("host=")) t.host = w.slice(5);
      } else if (line.startsWith("#cols ")) {
        const specs = line.slice(6).split(",");
        cur = { specs, cols: specs.map(() => []) };
        t.segments.push(cur);
        if (archive) {
          const rl = next();
          if (rl === null || !rl.startsWith("#rows ")) throw new Corrupt();
          const nr = sys.parseIntZ(rl.slice(6).replace(/^[ \r]+|[ \r]+$/g, ""), 0n, 18446744073709551615n);
          if (nr === null) throw new Corrupt("InvalidCharacter");
          const nrows = Number(nr);
          for (let ci = 0; ci < cur.cols.length; ci++) {
            const cl = next();
            if (cl === null) throw new Corrupt();
            const col: number[] = [];
            // the running sum in a number while it is exact (|sum| < 2^53),
            // in a BigInt only outside that range (as the live-CSV path)
            let prev = 0;
            let big: bigint | null = null;
            let k = 0;
            if (nrows > 0) {
              for (const field of cl.split(",")) {
                if (k >= nrows) throw new Corrupt();
                k++;
                if (field.length === 0) {
                  col.push(MISSING);
                  continue;
                }
                if (big === null) {
                  const f = sys.parseSmallInt(field);
                  if (f !== null) {
                    // both exact, so a result within ±(2^53-1) is exact too
                    const s = prev + f;
                    if (s <= Number.MAX_SAFE_INTEGER && s >= -Number.MAX_SAFE_INTEGER) {
                      prev = s;
                      col.push(s);
                      continue;
                    }
                  }
                  big = BigInt(prev);
                }
                big += parseI64Z(field);
                if (big > I64_MAX || big < I64_MIN) throw new Corrupt();
                col.push(Number(big));
                if (big <= MAX_SAFE_BIG && big >= -MAX_SAFE_BIG) {
                  prev = Number(big);
                  big = null;
                }
              }
            }
            if (k !== nrows) throw new Corrupt();
            cur.cols[ci] = col;
          }
        }
      }
      continue;
    }
    if (archive) continue;
    const seg = cur;
    if (seg === null) continue;
    const vals: number[] = [];
    let ok = true;
    for (const field of line.split(",")) {
      if (vals.length >= 512) {
        ok = false;
        break;
      }
      if (field.length === 0) vals.push(MISSING);
      else {
        const v = sys.parseI64Num(field);
        if (v === null) {
          ok = false;
          break;
        }
        vals.push(v);
      }
    }
    if (!ok || vals.length !== seg.specs.length || vals[0] === MISSING) continue;
    seg.cols.forEach((col, i) => col.push(vals[i]!));
  }
  for (const sg of t.segments) if (sg.cols.length > 0) for (const ts of sg.cols[0]!) if (ts < 0 || ts >= MAX_IMPORT_TIME) throw new Corrupt();
  return t;
}

interface Target {
  name: string;
  scale: number;
  mul: number;
}

export function mapName(name: string): Target | null {
  const fixed: [string, string, number][] = [
    ["cpu", "cpu", 10],
    ["usr", "cpu.usr", 1],
    ["sys", "cpu.sys", 1],
    ["iow", "cpu.iow", 1],
    ["nic", "cpu.nice", 1],
    ["load1", "load1", 100],
    ["run", "procs.run", 1],
    ["blk", "procs.blk", 1],
    ["forks", "forks", 1],
    ["mused", "mem.used", 1],
    ["mavail", "mem.avail", 1],
    ["mcache", "mem.cache", 1],
    ["swap", "swap.used", 1],
    ["zorig", "zram.orig", 1],
    ["zmem", "zram.mem", 1],
    ["arc", "arc.size", 1],
    ["therm", "thermal", 1],
    ["batt", "batt", 1],
    ["ac", "ac", 1],
    ["procs", "procs", 1],
  ];
  for (const f of fixed) if (name === f[0]) return { name: f[1], scale: f[2], mul: 1 };
  const sw = (p: string) => name.startsWith(p);
  if (sw("st.")) {
    const rest = name.slice(3);
    const full = rest.endsWith("f");
    const base = full ? rest.slice(0, -1) : rest;
    return { name: `psi.${base}${full ? ".f" : ""}`, scale: 1, mul: 0.1 };
  }
  if (sw("psi.")) return null;
  if (sw("ag.") || sw("t.")) return { name, scale: 1, mul: 1 };
  if ((sw("d.") && !name.endsWith(".io")) || sw("n.")) return { name, scale: 1, mul: 1 };
  if (name === "p.in" || name === "p.batt") return { name: `ht.${name}`, scale: 10, mul: 1 };
  if (sw("p.")) return { name, scale: 10, mul: 1 };
  const c1 = name.charCodeAt(1);
  if (name.length > 3 && name[0] === "g" && c1 >= 48 && c1 <= 57) return { name, scale: name.endsWith(".pw") ? 10 : 1, mul: 1 };
  return { name: `ht.${name}`, scale: 0, mul: 1 };
}

export function convert(v: number, fromScale: number, tgt: Target): number {
  const scale = tgt.scale === 0 ? fromScale : tgt.scale;
  if (scale === fromScale && tgt.mul === 1) return v;
  const real = (v / Math.max(fromScale, 1)) * tgt.mul;
  return sys.satI64(store.zround(real * scale));
}

interface Stats {
  hours: number;
  skipped: number;
  raw_chunks: number;
  buckets_files: number;
  rows: number;
}
interface Mapped {
  tgt: Target;
  fromScale: number;
}

function mapSegment(sg: Segment): (Mapped | null)[] {
  return sg.specs.map((sp, i) => {
    const name = specName(sp);
    if (i === 0 || name === "n" || name.endsWith("~max")) return null;
    const tgt = mapName(name);
    return tgt === null ? null : { tgt, fromScale: specScale(sp) };
  });
}

export async function run(cfg: Config, srcDir: string): Promise<void> {
  sys.mkdirp(cfg.data_dir);
  const lockFd = fs.openSync(`${cfg.data_dir}/lock`, fs.constants.O_RDWR | fs.constants.O_CREAT, 0o600);
  try {
    if (flock(lockFd, LOCK_EX | LOCK_NB) !== 0) {
      sys.eprint(`vitals: the daemon is using ${cfg.data_dir}; stop it first (or import into another --data directory)\n`);
      throw new SysError("BadArgs");
    }
    const scratch = new Scratch();
    // Files are written without syncs and made durable together (see
    // store.Batch); on an error the unflushed ones are dropped.
    const batch = new store.Batch(cfg.data_dir);
    const st: Stats = { hours: 0, skipped: 0, raw_chunks: 0, buckets_files: 0, rows: 0 };
    const out = new sys.Out();
    try {
      const rawDays: string[] = [];
      const m1Days: string[] = [];
      const now = sys.now();
      const me = sys.hostname();
      for (const tierName of ["raw", "1m", "15m"]) {
        const dir = `${srcDir}/${tierName}`;
        const files = (sys.listDir(dir) ?? []).filter((n) => n.length === 14 && sys.byteLen(n) === 14 && (n.endsWith(".htz") || n.endsWith(".csv")));
        files.sort((a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b)));
        for (const name of files) {
          const day = name.slice(0, 10);
          if (tierName !== "raw") {
            let covered = rawDays.includes(day);
            if (tierName === "15m") covered = covered || m1Days.includes(day);
            if (covered) continue;
          }
          const path = `${dir}/${name}`;
          let blob: Uint8Array;
          try {
            blob = sys.readFile(path, 1 << 30);
          } catch (e) {
            out.print(`${path}: ${sys.errName(e)}\n`);
            continue;
          }
          const archive = name.endsWith(".htz");
          let text: string;
          try {
            text = Buffer.from(archive ? xzDecode(blob) : blob).toString("latin1");
          } catch (e) {
            out.print(`${path}: ${e instanceof Error ? e.message : "Corrupt"}\n`);
            continue;
          }
          let table: Table;
          try {
            table = parseTable(text, archive);
          } catch (e) {
            out.print(`${path}: ${e instanceof Error ? e.message : "Corrupt"}\n`);
            continue;
          }
          const host = Buffer.from(table.host, "latin1").toString("utf8");
          if (host.length > 0 && host !== me) out.print(`note: ${name} was recorded on host '${host}', importing into this host's data\n`);
          let nrows = 0;
          for (const sg of table.segments) nrows += rowsOf(sg);
          st.rows += nrows;
          if (tierName === "raw") {
            rawDays.push(day);
            importRaw(cfg, scratch, table, now, st, batch);
          } else {
            if (tierName === "1m") m1Days.push(day);
            const targets = tierName === "1m" ? [cfg.tiers.m1, cfg.tiers.m15] : [cfg.tiers.m15];
            importBuckets(cfg, scratch, table, targets, now, st, batch);
          }
          if (batch.pending.length >= store.Batch.limit) batch.flush();
          out.print(`${tierName}/${name}: ${nrows} rows\n`);
        }
      }
      batch.flush();
      out.print(`imported ${st.rows} rows: ${st.hours} raw hours (${st.raw_chunks} raw chunks written, ${st.skipped} hours skipped because vitals already has them), ${st.buckets_files} rollup-only files\n`);
    } finally {
      batch.discard();
      out.flush();
    }
  } finally {
    fs.closeSync(lockFd);
  }
}

function latin1ToUtf8(s: string): string {
  return Buffer.from(s, "latin1").toString("utf8");
}

function importRaw(cfg: Config, scratch: Scratch, t: Table, now: number, st: Stats, batch: store.Batch): void {
  const iv = cfg.tiers.raw.interval;
  const slots = store.tierSlots(cfg.tiers.raw);
  let lo = Infinity,
    hi = -Infinity;
  for (const sg of t.segments)
    if (rowsOf(sg) > 0) {
      lo = Math.min(lo, sg.cols[0]![0]!);
      hi = Math.max(hi, sg.cols[0]![rowsOf(sg) - 1]!);
    }
  if (lo > hi) return;
  const maps = t.segments.map(mapSegment);
  const cursor = t.segments.map(() => 0);
  const rawDir = store.tierDir(cfg.data_dir, "raw");
  sys.mkdirp(rawDir);
  for (let h = lo - sys.mod(lo, 3600); h <= hi; h += 3600) {
    if (h + 3600 > now - sys.mod(now, 3600)) break;
    const exists = sys.exists(batch.path(rawDir, `${h}.vch`));
    const raws: store.RawSeries[] = [];
    const byName = new Map<string, number[]>();
    let any = false;
    t.segments.forEach((sg, si) => {
      const times = sg.cols[0]!;
      let r = cursor[si]!;
      while (r < times.length && times[r]! < h) r++;
      const first = r;
      while (r < times.length && times[r]! < h + 3600) r++;
      cursor[si] = r;
      if (r === first || exists) return;
      maps[si]!.forEach((mp, ci) => {
        if (mp === null) return;
        const name = latin1ToUtf8(mp.tgt.name);
        const scale = mp.tgt.scale === 0 ? mp.fromScale : mp.tgt.scale;
        let vals = byName.get(name);
        if (!vals) {
          vals = new Array<number>(slots).fill(MISSING);
          byName.set(name, vals);
          raws.push({ name, scale, vals });
        }
        for (let row = first; row < r; row++) {
          const v = sg.cols[ci]![row]!;
          if (v === MISSING) continue;
          const slot = Math.floor((times[row]! - h) / iv);
          // rows out of time order can fall before the hour: skipped
          if (slot < 0 || slot >= slots) continue;
          vals[slot] = convert(v, mp.fromScale, mp.tgt);
          any = true;
        }
      });
    });
    if (exists) {
      st.skipped++;
      continue;
    }
    if (!any) continue;
    st.hours++;
    if (h + 3600 > now - cfg.tiers.raw.retention) {
      const w = new store.ChunkWriter(scratch, store.Kind.raw, h, iv, slots);
      for (const rs of raws) w.addSeries(rs.name, rs.scale, [rs.vals]);
      batch.write(rawDir, `${h}.vch`, w.finish());
      st.raw_chunks++;
    }
    for (const tier of store.rollupTiers(cfg.tiers)) {
      if (h + 3600 <= now - tier.retention) continue;
      store.rollupInto(scratch, cfg.data_dir, tier, h, iv, raws, batch);
    }
    if (batch.pending.length >= store.Batch.limit) batch.flush();
  }
}

function importBuckets(cfg: Config, scratch: Scratch, t: Table, targets: store.Tier[], now: number, st: Stats, batch: store.Batch): void {
  const list: store.BucketSeries[] = [];
  for (const sg of t.segments) {
    const rows = rowsOf(sg);
    if (rows === 0) continue;
    const times = sg.cols[0]!;
    let width = 0;
    for (let r = 1; r < rows; r++) {
      const d = times[r]! - times[r - 1]!;
      if (d > 0 && (width === 0 || d < width)) width = d;
    }
    if (width <= 0) width = sys.mod(times[0]!, 900) === 0 ? 900 : 60;
    if (width > 7 * 86400) continue;
    const start = times[0]!;
    // rows out of time order: those before the first row are skipped, and a
    // segment whose last row is before its first has no span
    const span = Math.floor((times[rows - 1]! - start) / width) + 1;
    if (span <= 0) continue;
    let nCol: number[] | null = null;
    sg.specs.forEach((sp, i) => {
      if (specName(sp) === "n") nCol = sg.cols[i]!;
    });
    const m = mapSegment(sg);
    m.forEach((mp, ci) => {
      if (mp === null) return;
      let maxCol: number[] | null = null;
      const base = specName(sg.specs[ci]!);
      sg.specs.forEach((sp, k) => {
        const nm = specName(sp);
        if (nm.length === base.length + 4 && nm.startsWith(base) && nm.endsWith("~max")) maxCol = sg.cols[k]!;
      });
      const n = new Array<number>(span).fill(0);
      const avg = new Array<number>(span).fill(0);
      const mx = new Array<number>(span).fill(0);
      let any = false;
      for (let r = 0; r < rows; r++) {
        const v = sg.cols[ci]![r]!;
        if (v === MISSING) continue;
        const b = Math.floor((times[r]! - start) / width);
        if (b < 0 || b >= span) continue;
        const nc = nCol as number[] | null;
        const cnt = nc !== null ? (nc[r] === MISSING ? 1 : nc[r]!) : 1;
        n[b] = Math.max(cnt, 1);
        avg[b] = convert(v, mp.fromScale, mp.tgt);
        const mc = maxCol as number[] | null;
        const mv = mc !== null ? (mc[r] === MISSING ? v : mc[r]!) : v;
        mx[b] = convert(mv, mp.fromScale, mp.tgt);
        any = true;
      }
      if (!any) return;
      const scale = mp.tgt.scale === 0 ? mp.fromScale : mp.tgt.scale;
      list.push({ name: latin1ToUtf8(mp.tgt.name), scale, start, interval: width, n, min: avg, avg, max: mx });
    });
  }
  for (const tier of targets) {
    if (list.length === 0) break;
    if (list[0]!.start + 86400 <= now - tier.retention) continue;
    if (sys.mod(tier.interval, list[0]!.interval) !== 0) continue;
    store.mergeBuckets(scratch, cfg.data_dir, tier, list, batch);
  }
  st.buckets_files++;
}
