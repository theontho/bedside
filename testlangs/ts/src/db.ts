// Live time-series database: the open raw chunk in memory, an append-only WAL
// for crash safety, hourly sealing into chunk files, rollups and retention.
import * as fs from "node:fs";
import { Buf, Reader, Scratch, MISSING, crc32, zigzag, unzigzagBig } from "./codec.ts";
import * as store from "./store.ts";
import * as sys from "./sys.ts";
import { Registry } from "./series.ts";

export const NONE32 = -2147483648;

function clampI32(v: number): number {
  return v < -2147483647 ? -2147483647 : v > 2147483647 ? 2147483647 : v;
}

export class Db {
  interval: number;
  openStart = 0;
  slots: number;
  /** Per registry id: open-chunk column (lazily allocated). */
  cols: (Int32Array | null)[] = [];
  scratch = new Scratch();
  walFd = -1;
  walBuf = new Buf(8192);
  private rec = new Buf(1024);
  walDefined = 0;
  walPrev: number[] = [];
  lastSyncNs = 0;
  syncEveryNs = 5e9;
  walBytes = 0;
  lastT = 0;
  sealed = 0;
  log: (msg: string) => void = (m) => sys.eprint(`vitals: ${m}\n`);

  constructor(
    public root: string,
    public tiers: store.Tiers,
    public reg: Registry,
  ) {
    sys.mkdirp(root);
    sys.mkdirp(store.tierDir(root, "raw"));
    this.interval = tiers.raw.interval;
    this.slots = store.tierSlots(tiers.raw);
  }

  walPath(): string {
    return `${this.root}/wal`;
  }

  private colAlloc(id: number): Int32Array {
    while (this.cols.length <= id) this.cols.push(null);
    let c = this.cols[id];
    if (!c) {
      c = new Int32Array(this.slots).fill(NONE32);
      this.cols[id] = c;
    }
    return c;
  }

  private clearOpen(): void {
    for (let i = 0; i < this.cols.length; i++) this.cols[i] = null;
  }

  private put(id: number, slot: number, v: number): void {
    this.colAlloc(id)[slot] = clampI32(v);
  }

  /** Value of series `id` at the slot for time t, or MISSING. */
  valueAt(id: number, t: number): number {
    const c = this.cols[id];
    if (!c) return MISSING;
    if (t < this.openStart) return MISSING;
    const slot = Math.floor((t - this.openStart) / this.interval);
    if (slot >= this.slots) return MISSING;
    const v = c[slot]!;
    return v === NONE32 ? MISSING : v;
  }

  // ------------------------------------------------------------ WAL

  private walRecord(p: Buf): void {
    this.walBuf.u32(p.len);
    this.walBuf.u32(crc32(p.buf, 0, p.len));
    this.walBuf.bytes(p.items());
  }

  private walHeader(): void {
    const p = this.rec;
    p.clear();
    p.byte(0x48); // H
    p.i64(BigInt(this.openStart));
    p.u32(this.interval);
    this.walRecord(p);
    this.walDefined = 0;
    this.walPrev.length = 0;
  }

  private walSample(slot: number, vals: ArrayLike<number>): void {
    const p = this.rec;
    while (this.walDefined < vals.length) {
      const id = this.walDefined;
      const s = this.reg.get(id);
      p.clear();
      p.byte(0x44); // D
      p.varint(id);
      p.varint(s.scale);
      p.str(s.name);
      this.walRecord(p);
      this.walDefined++;
      this.walPrev.push(0);
    }
    p.clear();
    p.byte(0x53); // S
    p.varint(slot);
    p.varint(vals.length);
    for (let i = 0; i < vals.length; i++) {
      const v = vals[i]!;
      if (v === MISSING) p.varint(0);
      else {
        const cv = clampI32(v);
        p.varint(zigzag(cv - this.walPrev[i]!) + 1);
        this.walPrev[i] = cv;
      }
    }
    this.walRecord(p);
  }

  /** Write buffered WAL records and fsync. */
  sync(): void {
    if (this.walBuf.len === 0 || this.walFd < 0) return;
    try {
      sys.writeAllFd(this.walFd, this.walBuf.items());
    } catch (e) {
      sys.eprint(`vitals: WAL write failed: ${sys.errName(e)}\n`);
      return;
    }
    this.walBytes += this.walBuf.len;
    try {
      sys.fsync(this.walFd);
    } catch {}
    this.walBuf.clear();
  }

  private walReset(): void {
    if (this.walFd >= 0) fs.closeSync(this.walFd);
    const c = fs.constants;
    this.walFd = fs.openSync(this.walPath(), c.O_WRONLY | c.O_CREAT | c.O_TRUNC | c.O_APPEND, 0o600);
    this.walBuf.clear();
    this.walBytes = 0;
    this.walHeader();
  }

  /** Recover the open chunk from the WAL, then start a fresh WAL. */
  recover(now: number): void {
    let data: Buffer;
    try {
      data = sys.readFile(this.walPath(), 1 << 30);
    } catch (e) {
      if (sys.isNotFound(e)) {
        this.openStart = store.chunkStart(this.tiers.raw, now);
        this.walReset();
        return;
      }
      throw e;
    }
    const res = this.replay(data);
    if (res.ok) {
      const already = sys.exists(`${store.tierDir(this.root, "raw")}/${this.openStart}.vch`);
      if (already) {
        this.clearOpen();
        this.openStart = store.chunkStart(this.tiers.raw, now);
      } else if (this.openStart + this.tiers.raw.chunk_secs <= now) {
        this.sealOpen();
        this.openStart = store.chunkStart(this.tiers.raw, now);
      }
      if (res.torn) this.log(`WAL: dropped torn tail after ${res.samples} samples`);
    } else {
      this.openStart = store.chunkStart(this.tiers.raw, now);
    }
    this.walReset();
    this.rewriteWal();
    this.sync();
  }

  private replay(data: Uint8Array): { ok: boolean; torn: boolean; samples: number } {
    const r = new Reader(data);
    const map: number[] = [];
    const prev: bigint[] = [];
    let haveHeader = false;
    let samples = 0;
    const dv = new DataView(data.buffer, data.byteOffset, data.byteLength);
    outer: while (r.rest() > 0) {
      if (r.rest() < 8) return { ok: haveHeader, torn: true, samples };
      const len = dv.getUint32(r.pos, true);
      const crc = dv.getUint32(r.pos + 4, true);
      r.pos += 8;
      if (len > r.rest()) return { ok: haveHeader, torn: true, samples };
      const payload = r.take(len);
      if (crc32(payload) !== crc || payload.length === 0) return { ok: haveHeader, torn: true, samples };
      const pr = new Reader(payload);
      const ty = pr.byte();
      try {
        switch (ty) {
          case 0x48: {
            let st: bigint, iv: number;
            try {
              st = pr.i64Big();
              iv = pr.u32();
            } catch {
              return { ok: false, torn: true, samples: 0 };
            }
            if (iv !== this.interval) return { ok: false, torn: false, samples: 0 };
            // Zig accepts |start| < 2^62; a double holds times exactly only
            // below 2^53, so beyond that (years past 285 million) the WAL is
            // dropped like Zig drops one beyond 2^62.
            if (!(st > -(1n << 53n) && st < 1n << 53n)) return { ok: false, torn: false, samples: 0 };
            this.openStart = Number(st);
            haveHeader = true;
            break;
          }
          case 0x44: {
            const id = pr.varint();
            const scale = pr.varintBig();
            const name = pr.str();
            if (id !== map.length) break outer;
            const sc = scale < 1n ? 1 : scale > 1n << 30n ? 1 << 30 : Number(scale);
            map.push(this.reg.add(name, sc));
            prev.push(0n);
            break;
          }
          case 0x53: {
            if (!haveHeader) break outer;
            const slot = pr.varint();
            const n = pr.varint();
            if (slot >= this.slots || n > map.length) break outer;
            for (let i = 0; i < n; i++) {
              let x: bigint;
              try {
                x = pr.varintBig();
              } catch {
                break;
              }
              if (x === 0n) continue;
              // wrapping: the WAL is input; wild deltas must not stop startup
              prev[i] = BigInt.asIntN(64, prev[i]! + unzigzagBig(x - 1n));
              const p = prev[i]!;
              this.put(map[i]!, slot, p < -2147483647n ? -2147483647 : p > 2147483647n ? 2147483647 : Number(p));
            }
            samples++;
            this.lastT = this.openStart + slot * this.interval;
            break;
          }
          default:
            break outer;
        }
      } catch {
        break outer;
      }
    }
    return { ok: haveHeader, torn: false, samples };
  }

  private rewriteWal(): void {
    const nreg = this.reg.count();
    const vals = new Float64Array(nreg);
    for (let slot = 0; slot < this.slots; slot++) {
      let any = false;
      for (let id = 0; id < nreg; id++) {
        vals[id] = MISSING;
        const c = this.cols[id];
        if (c && c[slot] !== NONE32) {
          vals[id] = c[slot]!;
          any = true;
        }
      }
      if (any) this.walSample(slot, vals);
    }
  }

  // ------------------------------------------------------------ append / seal

  /** Append a sample (values indexed by registry id) at unix time t. */
  append(t: number, vals: ArrayLike<number>): void {
    if (this.walFd < 0) this.recover(t);
    if (t < this.openStart) return;
    if (t >= this.openStart + this.tiers.raw.chunk_secs) {
      this.sealOpen();
      this.openStart = store.chunkStart(this.tiers.raw, t);
      this.walReset();
    }
    const slot = Math.floor((t - this.openStart) / this.interval);
    for (let id = 0; id < vals.length; id++) {
      const v = vals[id]!;
      if (v !== MISSING) this.put(id, slot, v);
    }
    this.walSample(slot, vals);
    this.lastT = t;
    const mono = sys.monoNs();
    if (mono - this.lastSyncNs >= this.syncEveryNs) {
      this.sync();
      this.lastSyncNs = mono;
    }
  }

  /** Encode the open chunk to raw/<start>.vch, update rollups, apply retention. */
  sealOpen(): void {
    if (!this.cols.some((c) => c !== null)) return;
    const w = new store.ChunkWriter(this.scratch, store.Kind.raw, this.openStart, this.interval, this.slots);
    const raws: store.RawSeries[] = [];
    for (let id = 0; id < this.cols.length; id++) {
      const c = this.cols[id];
      if (!c) continue;
      const v64 = new Float64Array(this.slots);
      for (let i = 0; i < this.slots; i++) v64[i] = c[i] === NONE32 ? MISSING : c[i]!;
      const s = this.reg.get(id);
      raws.push({ name: s.name, scale: s.scale, vals: v64 });
      w.addSeries(s.name, s.scale, [v64]);
    }
    sys.writeAtomic(store.tierDir(this.root, "raw"), `${this.openStart}.vch`, w.finish());
    for (const tier of store.rollupTiers(this.tiers)) {
      try {
        store.rollupInto(this.scratch, this.root, tier, this.openStart, this.interval, raws);
      } catch (e) {
        sys.eprint(`vitals: rollup ${tier.name} failed: ${sys.errName(e)}\n`);
      }
    }
    this.clearOpen();
    this.sealed++;
    this.retention(sys.now());
  }

  retention(now: number): void {
    for (const t of [this.tiers.raw, this.tiers.m1, this.tiers.m15]) {
      try {
        store.applyRetention(this.root, t, now);
      } catch {}
    }
  }

  close(): void {
    this.sync();
    if (this.walFd >= 0) {
      sys.closeFd(this.walFd);
      this.walFd = -1;
    }
  }

  /** Range query across files of the chosen tier plus the open chunk. */
  query(names: string[], start: number | bigint, end: number | bigint, step: number): store.Result {
    const tier = store.pickTier(this.tiers, Number(start), step, sys.now());
    const res = store.newResult(names, start, end, step, tier.name);
    store.queryFiles(this.root, tier, res);
    for (let si = 0; si < res.series.length; si++) {
      const id = this.reg.find(res.series[si]!.name);
      if (id === null) continue;
      const c = this.cols[id];
      if (!c) continue;
      res.addRawSlots(si, this.openStart, this.interval, c, this.reg.get(id).scale);
    }
    return res;
  }
}
