// Chunk files, rollup tiers, retention and range queries. See docs/FORMAT.md.
import { Buf, Reader, Scratch, DecodeScratch, MISSING, crc32, corrupt, decodeColumn, encodeColumn } from "./codec.ts";
import * as fs from "node:fs";
import * as sys from "./sys.ts";

export const MAGIC = new Uint8Array([0x56, 0x54, 0x4c, 0x43]); // "VTLC"
export const VERSION = 1;
export const Kind = { raw: 0, rollup: 1 } as const;
export const COL_N = 0;
export const COL_MIN = 1;
export const COL_AVG = 2;
export const COL_MAX = 3;
const I64MAXD = 9223372036854775807; // == 2^63 as a double
const I64MIND = -9223372036854775808;

export interface Tier {
  name: string;
  interval: number;
  chunk_secs: number;
  retention: number;
}

export function tierSlots(t: Tier): number {
  return Math.floor(t.chunk_secs / t.interval);
}
export function chunkStart(t: Tier, ts: number): number {
  return ts - sys.mod(ts, t.chunk_secs);
}

export interface Tiers {
  raw: Tier;
  m1: Tier;
  m15: Tier;
}

export function defaultTiers(): Tiers {
  return {
    raw: { name: "raw", interval: 1, chunk_secs: 3600, retention: 30 * 86400 },
    m1: { name: "1m", interval: 60, chunk_secs: 86400, retention: 2 * 365 * 86400 },
    m15: { name: "15m", interval: 900, chunk_secs: 7 * 86400, retention: 10 * 365 * 86400 },
  };
}
export function rollupTiers(t: Tiers): Tier[] {
  return [t.m1, t.m15];
}

// ---------------------------------------------------------------- writer

export class ChunkWriter {
  out = new Buf(4096);
  body = new Buf(4096);
  nseries = 0;
  ncols: number;
  constructor(public scratch: Scratch, kind: number, start: number | bigint, interval: number, slots: number) {
    this.ncols = kind === Kind.raw ? 1 : 4;
    this.out.bytes(MAGIC);
    this.out.u16(VERSION);
    this.out.byte(kind);
    this.out.byte(0);
    this.out.i64(start);
    this.out.u32(interval);
    this.out.u32(slots);
    this.out.u32(0);
  }
  addSeries(name: string | Uint8Array, scale: number, cols: ArrayLike<number>[]): void {
    this.body.clear();
    for (const c of cols) encodeColumn(this.scratch, this.body, c);
    this.out.str(name);
    this.out.varint(scale);
    this.out.byte(this.ncols);
    this.out.varint(this.body.len);
    this.out.bytes(this.body.items());
    this.nseries++;
  }
  finish(): Uint8Array {
    this.out.putU32(24, this.nseries);
    this.out.u32(crc32(this.out.buf, 0, this.out.len));
    return this.out.items();
  }
}

export const HEADER_LEN = 28;

// ---------------------------------------------------------------- reader

export interface Entry {
  name: string;
  nameBytes: Uint8Array;
  scale: number;
  ncols: number;
  body: Uint8Array;
}

export class ChunkReader {
  seen = 0;
  private constructor(
    public data: Uint8Array,
    public kind: number,
    public start: number,
    public startBig: bigint,
    public interval: number,
    public slots: number,
    public nseries: number,
    public r: Reader,
  ) {}

  static open(data: Uint8Array): ChunkReader {
    if (data.length < HEADER_LEN + 4) corrupt();
    for (let i = 0; i < 4; i++) if (data[i] !== MAGIC[i]) corrupt();
    const body = data.subarray(0, data.length - 4);
    const crc = new DataView(data.buffer, data.byteOffset + data.length - 4, 4).getUint32(0, true);
    if (crc32(body) !== crc) corrupt();
    const r = new Reader(body);
    r.take(4);
    if (r.u16() !== VERSION) corrupt();
    const kind = r.byte();
    if (kind > 1) corrupt();
    r.byte();
    const startBig = r.i64Big();
    const interval = r.u32();
    const slots = r.u32();
    const nseries = r.u32();
    if (interval === 0 || slots === 0 || slots > 1 << 20) corrupt();
    return new ChunkReader(data, kind, Number(startBig), startBig, interval, slots, nseries, r);
  }

  /** Next entry, null at the end; throws Corrupt. */
  next(): Entry | null {
    if (this.seen >= this.nseries) return null;
    const nameBytes = this.r.strBytes();
    const scale = this.r.varint();
    const ncols = this.r.byte();
    const blen = this.r.varint();
    if (blen > this.r.rest()) corrupt();
    const body = this.r.take(blen);
    this.seen++;
    if (ncols !== (this.kind === Kind.raw ? 1 : 4)) corrupt();
    return { name: dec.decode(nameBytes), nameBytes, scale: Math.min(scale, sys.U32_MAX), ncols, body };
  }

  /** next() that returns null on a corrupt entry (Zig's `next() catch null`). */
  nextOrNull(): Entry | null {
    try {
      return this.next();
    } catch {
      return null;
    }
  }

  end(): number {
    return this.start + this.slots * this.interval;
  }
}
const dec = new TextDecoder();

/** Decode all columns of an entry into `outs` (each of slot length). */
export function decodeEntry(e: Entry, outs: Float64Array[], ds?: DecodeScratch): void {
  const r = new Reader(e.body);
  for (const o of outs) decodeColumn(r, o, ds);
}

// ---------------------------------------------------------------- paths

export function tierDir(root: string, tier: string): string {
  return `${root}/${tier}`;
}

/** Parse "<start>.vch" (i64 decimal). Returns the bigint start. */
export function parseChunkNameBig(name: string): bigint | null {
  if (!name.endsWith(".vch")) return null;
  return sys.parseI64(name.slice(0, -4));
}

/** Sorted chunk starts in a tier directory (as bigint: names are i64). */
export function listChunksBig(dir: string): bigint[] {
  const names = sys.listDir(dir);
  if (!names) return [];
  const out: bigint[] = [];
  for (const n of names) {
    const s = parseChunkNameBig(n);
    if (s !== null) out.push(s);
  }
  out.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
  return out;
}

/** Sorted chunk starts as numbers. */
export function listChunks(dir: string): number[] {
  return listChunksBig(dir).map(Number);
}

export function readChunk(dir: string, start: number | bigint): Buffer {
  return sys.readFile(`${dir}/${start}.vch`, 256 << 20);
}

// ---------------------------------------------------------------- batch

/**
 * Deferred durable writes, for import-host-telemetry (docs/FORMAT.md,
 * "Durability of import-host-telemetry"; store.zig Batch). A chunk written
 * through a batch goes to its temp file .tmp-<name> with no sync and is not
 * renamed; reads of it through the batch (path) see the temp file. flush()
 * full-syncs every pending temp file once, then renames the rollup-tier
 * files and full-syncs their directories, then renames the raw chunks and
 * full-syncs the raw directory. discard() (without a flush) deletes the
 * pending temp files.
 */
export class Batch {
  /** Import flushes, at a whole raw hour or a whole source file, once this
   * many files are pending: about ten days of raw hours with their rollups. */
  static readonly limit = 256;
  readonly pending: [string, string][] = [];
  constructor(readonly root: string) {}

  private static tmp(dir: string, name: string): string {
    return `${dir}/.tmp-${name}`;
  }

  private find(dir: string, name: string): boolean {
    return this.pending.some(([d, n]) => d === dir && n === name);
  }

  /** The file to read for dir/name: its pending temp file, or itself. */
  path(dir: string, name: string): string {
    return this.find(dir, name) ? Batch.tmp(dir, name) : `${dir}/${name}`;
  }

  write(dir: string, name: string, data: Uint8Array): void {
    if (!this.find(dir, name)) this.pending.push([dir, name]);
    const fd = fs.openSync(Batch.tmp(dir, name), "w", 0o600);
    try {
      sys.writeAllFd(fd, data);
    } finally {
      fs.closeSync(fd);
    }
  }

  flush(): void {
    if (this.pending.length === 0) return;
    const rawDir = tierDir(this.root, "raw");
    for (const [d, n] of this.pending) {
      const fd = fs.openSync(Batch.tmp(d, n), sys.isWindows ? "r+" : "r");
      try {
        sys.fsync(fd);
      } finally {
        fs.closeSync(fd);
      }
    }
    sys.fsyncDir(this.root); // tier directories this import created
    for (const raw of [false, true]) {
      for (const [d, n] of this.pending) if ((d === rawDir) === raw) fs.renameSync(Batch.tmp(d, n), `${d}/${n}`);
      this.pending.forEach(([d], i) => {
        if ((d === rawDir) === raw && !this.pending.slice(0, i).some(([q]) => q === d)) sys.fsyncDir(d);
      });
    }
    this.pending.length = 0;
  }

  discard(): void {
    for (const [d, n] of this.pending) {
      try {
        fs.unlinkSync(Batch.tmp(d, n));
      } catch {}
    }
    this.pending.length = 0;
  }
}

function writeChunk(batch: Batch | null, dir: string, name: string, data: Uint8Array): void {
  if (batch) batch.write(dir, name, data);
  else sys.writeAtomic(dir, name, data);
}

// ---------------------------------------------------------------- rollups

export interface RawSeries {
  name: string;
  scale: number;
  vals: ArrayLike<number>;
}

function allocCols(slots: number): Float64Array[] {
  return [new Float64Array(slots), new Float64Array(slots), new Float64Array(slots), new Float64Array(slots)];
}

function openOld(dir: string, cstart: number, slots: number, tier: Tier, batch: Batch | null): ChunkReader | null {
  let data: Buffer;
  try {
    data = batch ? sys.readFile(batch.path(dir, `${cstart}.vch`), 256 << 20) : readChunk(dir, cstart);
  } catch {
    return null;
  }
  let old: ChunkReader | null;
  try {
    old = ChunkReader.open(data);
  } catch {
    preserveCorrupt(dir, cstart);
    return null;
  }
  if (old.slots !== slots || old.interval !== tier.interval || old.start !== cstart || old.startBig !== BigInt(cstart) || old.kind !== Kind.rollup) {
    preserveCorrupt(dir, cstart);
    return null;
  }
  return old;
}

/** Merge buckets computed from a raw window into the rollup chunk for `tier`. */
export function rollupInto(scratch: Scratch, root: string, tier: Tier, rawStart: number, rawInterval: number, raw: RawSeries[], batch: Batch | null = null): void {
  const dir = tierDir(root, tier.name);
  sys.mkdirp(dir);
  const cstart = chunkStart(tier, rawStart);
  const slots = tierSlots(tier);
  const old = openOld(dir, cstart, slots, tier, batch);
  const w = new ChunkWriter(scratch, Kind.rollup, cstart, tier.interval, slots);
  const cols = allocCols(slots);
  const used = new Array<boolean>(raw.length).fill(false);
  if (old) {
    for (;;) {
      const e = old.nextOrNull();
      if (!e) break;
      try {
        decodeEntry(e, cols);
      } catch {
        continue;
      }
      let scale = e.scale;
      for (let i = 0; i < raw.length; i++) {
        const rs = raw[i]!;
        if (!used[i] && rs.name === e.name) {
          used[i] = true;
          bucketize(cols, cstart, tier.interval, rs.vals, rawStart, rawInterval, e.scale, rs.scale);
          scale = e.scale;
          break;
        }
      }
      w.addSeries(e.nameBytes, scale, cols);
    }
  }
  for (let i = 0; i < raw.length; i++) {
    if (used[i]) continue;
    const rs = raw[i]!;
    let allMissing = true;
    for (let k = 0; k < rs.vals.length; k++)
      if (rs.vals[k] !== MISSING) {
        allMissing = false;
        break;
      }
    if (allMissing) continue;
    for (const c of cols) c.fill(MISSING);
    bucketize(cols, cstart, tier.interval, rs.vals, rawStart, rawInterval, rs.scale, rs.scale);
    w.addSeries(rs.name, rs.scale, cols);
  }
  writeChunk(batch, dir, `${cstart}.vch`, w.finish());
}

/** Pre-aggregated buckets for one series (e.g. imported rollups). */
export interface BucketSeries {
  name: string;
  scale: number;
  start: number;
  interval: number;
  n: ArrayLike<number>;
  min: ArrayLike<number>;
  avg: ArrayLike<number>;
  max: ArrayLike<number>;
}

/** Merge pre-aggregated buckets into the `tier` chunk(s) they fall in. */
export function mergeBuckets(scratch: Scratch, root: string, tier: Tier, input: BucketSeries[], batch: Batch | null = null): void {
  if (input.length === 0) return;
  const dir = tierDir(root, tier.name);
  sys.mkdirp(dir);
  let lo = Infinity;
  let hi = -Infinity;
  for (const bs of input) {
    if (bs.n.length === 0 || !sys.saneTime(bs.start)) continue;
    lo = Math.min(lo, chunkStart(tier, bs.start));
    hi = Math.max(hi, chunkStart(tier, bs.start + (bs.n.length - 1) * bs.interval));
  }
  if (lo > hi) return;
  const slots = tierSlots(tier);
  const cols = allocCols(slots);
  const sums = new Float64Array(slots);
  const hit = new Uint8Array(slots);
  const used = new Array<boolean>(input.length);
  for (let cstart = lo; cstart <= hi; cstart += tier.chunk_secs) {
    const old = openOld(dir, cstart, slots, tier, batch);
    const w = new ChunkWriter(scratch, Kind.rollup, cstart, tier.interval, slots);
    used.fill(false);
    let any = false;
    if (old) {
      for (;;) {
        const e = old.nextOrNull();
        if (!e) break;
        try {
          decodeEntry(e, cols);
        } catch {
          continue;
        }
        for (let i = 0; i < input.length; i++) {
          const bs = input[i]!;
          if (!used[i] && bs.name === e.name) {
            used[i] = true;
            combine(cols, sums, hit, cstart, tier.interval, bs, e.scale);
          }
        }
        w.addSeries(e.nameBytes, e.scale, cols);
        any = true;
      }
    }
    for (let i = 0; i < input.length; i++) {
      if (used[i]) continue;
      const bs = input[i]!;
      for (const c of cols) c.fill(MISSING);
      if (!combine(cols, sums, hit, cstart, tier.interval, bs, bs.scale)) continue;
      w.addSeries(bs.name, bs.scale, cols);
      any = true;
    }
    if (!any) continue;
    writeChunk(batch, dir, `${cstart}.vch`, w.finish());
  }
}

function combine(cols: Float64Array[], sums: Float64Array, hit: Uint8Array, cstart: number, interval: number, bs: BucketSeries, toScale: number): boolean {
  const slots = cols[0]!.length;
  const cend = cstart + slots * interval;
  sums.fill(0);
  hit.fill(0);
  let touched = false;
  if (!sys.saneTime(bs.start)) return false;
  const cn = cols[COL_N]!,
    cmin = cols[COL_MIN]!,
    cmax = cols[COL_MAX]!,
    cavg = cols[COL_AVG]!;
  for (let i = 0; i < bs.n.length; i++) {
    const n = bs.n[i]!;
    if (n <= 0) continue;
    const t = bs.start + i * bs.interval;
    if (t < cstart || t >= cend) continue;
    const b = Math.floor((t - cstart) / interval);
    if (!hit[b]) {
      hit[b] = 1;
      cn[b] = 0;
      cmin[b] = I64MAXD;
      cmax[b] = I64MIND;
    }
    cn[b] = Math.min(cn[b]! + n, I64MAXD);
    cmin[b] = Math.min(cmin[b]!, rescale(bs.min[i]!, bs.scale, toScale));
    cmax[b] = Math.max(cmax[b]!, rescale(bs.max[i]!, bs.scale, toScale));
    sums[b] = sums[b]! + rescale(bs.avg[i]!, bs.scale, toScale) * n;
    touched = true;
  }
  for (let b = 0; b < slots; b++) if (hit[b]) cavg[b] = sys.satI64(zround(sums[b]! / cn[b]!));
  return touched;
}

/** Zig @round: half away from zero. */
export function zround(v: number): number {
  return v < 0 ? -Math.round(-v) : Math.round(v);
}

/** Convert a scaled value between scales, saturating. */
export function rescale(v: number, from: number, to: number): number {
  if (from === to) return v;
  const f = (v * to) / from;
  return sys.satI64(zround(f));
}

function bucketize(cols: Float64Array[], cstart: number, interval: number, vals: ArrayLike<number>, rawStart: number, rawInterval: number, toScale: number, fromScale: number): void {
  const slots = cols[0]!.length;
  // offsets from cstart stay small and exact even when the starts are huge
  const rel0 = rawStart - cstart;
  let i = 0;
  while (i < vals.length) {
    const bi = Math.floor((rel0 + i * rawInterval) / interval);
    const bEnd = (bi + 1) * interval;
    let n = 0;
    let lo = Infinity;
    let hi = -Infinity;
    let sum = 0;
    let sumBig: bigint | null = null;
    while (i < vals.length && rel0 + i * rawInterval < bEnd) {
      const v = vals[i]!;
      i++;
      if (v === MISSING) continue;
      n++;
      if (v < lo) lo = v;
      if (v > hi) hi = v;
      if (sumBig !== null) sumBig += BigInt(v);
      else {
        sum += v;
        if (Math.abs(sum) > 4e15) {
          sumBig = BigInt(sum);
        }
      }
    }
    if (bi < 0 || bi >= slots || n === 0) continue;
    let avg: number;
    if (sumBig === null) avg = Math.floor((sum * 2 + n) / (2 * n));
    else {
      const num = sumBig * 2n + BigInt(n);
      const den = 2n * BigInt(n);
      let q = num / den;
      if (num % den !== 0n && num < 0n) q -= 1n;
      avg = Number(q);
    }
    cols[COL_N]![bi] = n;
    cols[COL_MIN]![bi] = rescale(lo, fromScale, toScale);
    cols[COL_AVG]![bi] = rescale(avg, fromScale, toScale);
    cols[COL_MAX]![bi] = rescale(hi, fromScale, toScale);
  }
}

/** Move an unreadable chunk aside (name.bad). */
export function preserveCorrupt(dir: string, start: number | bigint): void {
  try {
    fs.renameSync(`${dir}/${start}.vch`, `${dir}/${start}.vch.bad`);
  } catch {}
}

// ---------------------------------------------------------------- retention

export function applyRetention(root: string, tier: Tier, now: number): number {
  const dir = tierDir(root, tier.name);
  let removed = 0;
  const cut = BigInt(Math.trunc(now - tier.retention));
  for (const s of listChunksBig(dir)) {
    let end = s + BigInt(tier.chunk_secs);
    if (end > sys.I64_MAX) end = sys.I64_MAX;
    if (end <= cut) {
      sys.unlink(`${dir}/${s}.vch`);
      removed++;
    }
  }
  return removed;
}

// ---------------------------------------------------------------- queries

/** Aggregates of a series' buckets, as parallel typed arrays (an object per
 * bucket cost ~70 bytes each: a 200 000-bucket, 15-series answer grew the
 * daemon by 300 MB). min/max are doubles (i64 values from disk round). */
export class Aggs {
  n: Float64Array;
  min: Float64Array;
  max: Float64Array;
  sum: Float64Array;
  constructor(public length: number) {
    this.n = new Float64Array(length);
    this.min = new Float64Array(length).fill(I64MAXD);
    this.max = new Float64Array(length).fill(I64MIND);
    this.sum = new Float64Array(length);
  }
  addRaw(i: number, v: number): void {
    this.n[i]! += 1;
    if (v < this.min[i]!) this.min[i] = v;
    if (v > this.max[i]!) this.max[i] = v;
    this.sum[i]! += v;
  }
  addRollup(i: number, n: number, lo: number, mean: number, hi: number): void {
    this.n[i] = Math.min(this.n[i]! + n, I64MAXD);
    if (lo < this.min[i]!) this.min[i] = lo;
    if (hi > this.max[i]!) this.max[i] = hi;
    this.sum[i]! += mean * n;
  }
  avg(i: number): number | null {
    const n = this.n[i]!;
    return n === 0 ? null : this.sum[i]! / n;
  }
}

export interface SeriesResult {
  name: string;
  scale: number;
  aggs: Aggs;
}

export class Result {
  constructor(
    public start: number,
    public step: number,
    public nb: number,
    public series: SeriesResult[],
    public tier: string,
  ) {}
  find(name: string): SeriesResult | null {
    for (const s of this.series) if (s.name === name) return s;
    return null;
  }
  /** Add raw slots (e.g. from the in-memory open chunk) into the buckets.
   * `none` is an extra missing marker (NONE32 for i32 columns). */
  addRawSlots(si: number, start: number, interval: number, vals: ArrayLike<number>, scale: number): void {
    const s = this.series[si]!;
    if (s.scale === 0) s.scale = scale;
    for (let i = 0; i < vals.length; i++) {
      const v = vals[i]!;
      if (v === MISSING || v === sys.I32_MIN) continue;
      const t = start + i * interval;
      if (t < this.start) continue;
      const b = Math.floor((t - this.start) / this.step);
      if (b >= this.nb) continue;
      s.aggs.addRaw(b, rescale(v, scale, s.scale));
    }
  }
}

/** Build an empty result. `start`/`end` may be any i64 (bigint accepted). */
export function newResult(names: string[], start: number | bigint, end: number | bigint, stepIn: number, tier: string): Result {
  const step = Math.max(stepIn, 1);
  const sb = BigInt(start);
  let span = BigInt(end) - sb;
  if (span > sys.I64_MAX) span = sys.I64_MAX;
  if (span < sys.I64_MIN) span = sys.I64_MIN;
  if (span < 0n) span = 0n;
  const st = BigInt(step);
  const nb = Number(span / st + (span % st !== 0n ? 1n : 0n));
  const series: SeriesResult[] = names.map((n) => {
    return { name: n, scale: 0, aggs: new Aggs(nb) };
  });
  return new Result(Number(sb), step, nb, series, tier);
}

/** Choose the coarsest tier with slot interval <= step that still retains `start`. */
export function pickTier(tiers: Tiers, start: number, step: number, now: number): Tier {
  const all = [tiers.raw, tiers.m1, tiers.m15];
  for (let i = all.length - 1; i >= 0; i--) {
    const t = all[i]!;
    if (t.interval <= step && start >= now - t.retention) return t;
  }
  for (const t of all) if (start >= now - t.retention) return t;
  return tiers.m15;
}

/** Fill `res` from chunk files of `tier` under root. */
export function queryFiles(root: string, tier: Tier, res: Result): void {
  const dir = tierDir(root, tier.name);
  const starts = listChunksBig(dir);
  const end = Math.min(res.start + res.nb * res.step, I64MAXD);
  const ds = new DecodeScratch();
  let cols: Float64Array[] = [];
  let colSlots = 0;
  const rs = BigInt(Math.trunc(res.start));
  const endB = BigInt(Math.trunc(end));
  for (const sb of starts) {
    if (sb >= endB || sb + BigInt(tier.chunk_secs) <= rs) continue;
    let data: Buffer;
    try {
      data = readChunk(dir, sb);
    } catch {
      continue;
    }
    let cr: ChunkReader;
    try {
      cr = ChunkReader.open(data);
    } catch {
      continue;
    }
    if (!(cr.startBig > -(1n << 62n) && cr.startBig < 1n << 62n)) continue;
    for (;;) {
      const e = cr.nextOrNull();
      if (!e) break;
      let si = -1;
      for (let i = 0; i < res.series.length; i++)
        if (res.series[i]!.name === e.name) {
          si = i;
          break;
        }
      if (si < 0) continue;
      const slots = cr.slots;
      if (colSlots !== slots || cols.length < e.ncols) {
        cols = [new Float64Array(slots), new Float64Array(slots), new Float64Array(slots), new Float64Array(slots)];
        colSlots = slots;
      }
      const outs = cols.slice(0, e.ncols);
      try {
        decodeEntry(e, outs, ds);
      } catch {
        continue;
      }
      const sr = res.series[si]!;
      if (sr.scale === 0) sr.scale = e.scale;
      const step = res.step;
      for (let i = 0; i < slots; i++) {
        const t = cr.start + i * cr.interval;
        if (t < res.start || t >= end) continue;
        const b = Math.floor((t - res.start) / step);
        if (b >= res.nb) continue;
        if (cr.kind === Kind.raw) {
          const v = outs[0]![i]!;
          if (v === MISSING) continue;
          sr.aggs.addRaw(b, rescale(v, e.scale, sr.scale));
        } else {
          const n = outs[COL_N]![i]!;
          if (n === MISSING || n <= 0) continue;
          sr.aggs.addRollup(b, n, rescale(outs[COL_MIN]![i]!, e.scale, sr.scale), rescale(outs[COL_AVG]![i]!, e.scale, sr.scale), rescale(outs[COL_MAX]![i]!, e.scale, sr.scale));
        }
      }
    }
  }
}
