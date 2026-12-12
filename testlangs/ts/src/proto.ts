// Daemon wire protocol (read-only). See docs/PROTOCOL.md.
import * as net from "node:net";
import { Buf, Reader, corrupt } from "./codec.ts";
import { type Result } from "./store.ts";
import * as sys from "./sys.ts";

export const MAX_FRAME = 16 << 20;
export const VERSION = 1;
export const PORT_DEFAULT = 7777;
export const NONE = -2147483648;

export const Req = { info: 0x69, subscribe: 0x73, query: 0x71, jobs: 0x6a, job_series: 0x6b, procs: 0x70, sensors: 0x6e } as const; // i s q j k p n
export const Resp = { info: 0x49, directory: 0x44, live: 0x4c, result: 0x52, jobs: 0x4a, procs: 0x50, sensors: 0x4e, err: 0x45 } as const; // I D L R J P N E

export class ReqError extends Error {}

/** Validate a query before any arithmetic on it (BadRange / TooLarge). Every
 * field comes from the socket or the TCP port, so extreme times must not
 * overflow, and the answer must fit in one frame rather than allocate without
 * bound. The CLI applies the same rule when it reads the data files itself. */
export function checkQuery(start: bigint, stop: bigint, step: number, names: string[]): void {
  if (!sys.saneTimeBig(start) || !sys.saneTimeBig(stop) || stop <= start) throw new ReqError("BadRange");
  const span = stop - start;
  const st = BigInt(Math.max(step, 1));
  if (span / st > 200000n) throw new ReqError("BadRange");
  const nb = (span + st - 1n) / st;
  // 'R' frame: type, start, step, nb, tier, count, then per series its name,
  // scale and 16 bytes per bucket
  let size = BigInt(1 + 8 + 4 + 4 + 2 + 3 + 2);
  for (const nm of names) size += BigInt(2 + Buffer.byteLength(nm) + 4) + nb * 16n;
  if (size > BigInt(MAX_FRAME)) throw new ReqError("TooLarge");
}

/** Start a frame of `ty`; returns the offset to pass to `end`. */
export function begin(b: Buf, ty: number): number {
  const at = b.len;
  b.u32(0);
  b.byte(ty);
  return at;
}
export function end(b: Buf, at: number): void {
  b.putU32(at, b.len - at - 4);
}

export function str16(b: Buf, s: string | Uint8Array): void {
  let bytes = typeof s === "string" ? Buffer.from(s, "utf8") : s;
  if (bytes.length > 65535) bytes = bytes.subarray(0, 65535);
  b.u16(bytes.length);
  b.bytes(bytes);
}

const dec = new TextDecoder();
export function readStr16(r: Reader): string {
  const n = r.u16();
  return dec.decode(r.take(n));
}

export function clamp32(v: number): number {
  if (v < -2147483647) return -2147483647;
  if (v > 2147483647) return 2147483647;
  return v;
}

function zround(v: number): number {
  return v < 0 ? -Math.round(-v) : Math.round(v);
}

/** Encode a query result ('R'). */
export function encodeResult(b: Buf, res: Result): void {
  const at = begin(b, Resp.result);
  b.i64(BigInt(res.start));
  b.u32(res.step);
  b.u32(res.nb);
  str16(b, res.tier);
  b.u16(res.series.length);
  for (const s of res.series) {
    str16(b, s.name);
    b.u32(s.scale === 0 ? 1 : s.scale);
    const a = s.aggs;
    const w = new Int32Array(a.length * 4);
    for (let i = 0; i < a.length; i++) {
      const n = a.n[i]!;
      if (n === 0) {
        w[i * 4 + 1] = NONE;
        w[i * 4 + 2] = NONE;
        w[i * 4 + 3] = NONE;
      } else {
        w[i * 4] = Math.min(n, 2147483647);
        w[i * 4 + 1] = clamp32(a.min[i]!);
        w[i * 4 + 2] = clamp32(sys.satI64(zround(a.sum[i]! / n)));
        w[i * 4 + 3] = clamp32(a.max[i]!);
      }
    }
    b.i32s(w);
  }
  end(b, at);
}

export interface RSeries {
  name: string;
  scale: number;
  /** nb × (n, min, avg, max) */
  b: Int32Array;
}
export interface RFrame {
  start: number;
  startBig: bigint;
  step: number;
  nb: number;
  tier: string;
  series: RSeries[];
}

export function findSeries(f: RFrame, name: string): RSeries | null {
  for (const s of f.series) if (s.name === name) return s;
  return null;
}

/** Decode an 'R' payload (after the type byte). Throws Corrupt. */
export function decodeResult(payload: Uint8Array): RFrame {
  const r = new Reader(payload);
  const startBig = r.i64Big();
  const step = r.u32();
  const nb = r.u32();
  const tier = readStr16(r);
  const ns = r.u16();
  const series: RSeries[] = [];
  for (let i = 0; i < ns; i++) {
    const name = readStr16(r);
    const scale = r.u32();
    if (nb * 16 > r.rest()) corrupt();
    const bb = r.i32s(nb * 4);
    series.push({ name, scale, b: bb });
  }
  return { start: Number(startBig), startBig, step, nb, tier, series };
}

export function encodeQuery(b: Buf, start: number | bigint, stop: number | bigint, step: number, names: string[]): void {
  const at = begin(b, Req.query);
  b.i64(BigInt(start));
  b.i64(BigInt(stop));
  b.u32(step);
  b.u16(names.length);
  for (const n of names) str16(b, n);
  end(b, at);
}

export function frame(ty: number, payload?: Uint8Array): Uint8Array {
  const b = new Buf(8 + (payload?.length ?? 0));
  const at = begin(b, ty);
  if (payload) b.bytes(payload);
  end(b, at);
  return b.toBytes();
}

// ---------------------------------------------------------------- connections

export class ConnError extends Error {}

/** True for Windows named pipe paths (\\.\pipe\... or //./pipe/...). */
export function isPipePath(s: string): boolean {
  return s.startsWith("\\\\.\\pipe\\") || s.startsWith("//./pipe/");
}

export function normalizePipePath(s: string): string {
  return s.startsWith("//./pipe/") ? `\\\\.\\pipe\\${s.slice(9).replace(/\//g, "\\")}` : s;
}

/** Parse an address into a socket path or host/port. */
export function parseAddr(addr: string): { path: string } | { host: string; port: number } {
  let path = addr;
  if (addr.startsWith("unix:")) path = addr.slice(5);
  if (path.length > 0 && (path[0] === "/" || path[0] === "." || isPipePath(path) || /^[A-Za-z]:[\\/]/.test(path))) {
    return { path: normalizePipePath(path) };
  }
  let host = addr;
  let port = "7777";
  const colon = addr.lastIndexOf(":");
  if (colon >= 0) {
    host = addr.slice(0, colon);
    port = addr.slice(colon + 1);
  }
  host = host.replace(/^\[+|\]+$/g, "");
  const p = Number(port);
  return { host, port: Number.isInteger(p) && p >= 0 && p < 65536 ? p : -1 };
}

export interface Frame {
  ty: number;
  payload: Uint8Array;
}

/** Buffered frame connection to a daemon. */
export class Conn {
  private buf = new Uint8Array(65536);
  private len = 0;
  private start = 0;
  closed = false;
  error: Error | null = null;
  /** Bytes received so far, and a callback on any data or close (TUI loop). */
  rx = 0;
  notify: (() => void) | null = null;
  private wake: ((data: boolean) => void) | null = null;

  private constructor(public sock: net.Socket) {
    sock.on("data", (d: Buffer) => this.onData(d));
    sock.on("end", () => this.onClose());
    sock.on("close", () => this.onClose());
    sock.on("error", (e) => {
      this.error = e;
      this.onClose();
    });
  }

  /** Connect to "unix:/path", "/path" or "host:port" (default port 7777). */
  static connect(addr: string, timeoutMs = 3000): Promise<Conn> {
    const a = parseAddr(addr);
    return new Promise((resolve, reject) => {
      if ("port" in a && a.port < 0) return reject(new ConnError("Resolve"));
      if ("path" in a && !sys.isWindows && Buffer.byteLength(a.path) >= (sys.isMacos ? 104 : 108)) return reject(new ConnError("NameTooLong"));
      const sock = "path" in a ? net.createConnection({ path: a.path }) : net.createConnection({ host: a.host, port: a.port });
      let done = false;
      const timer = setTimeout(() => {
        if (done) return;
        done = true;
        sock.destroy();
        reject(new ConnError("Connect"));
      }, timeoutMs);
      sock.once("connect", () => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        sock.setNoDelay?.(true);
        resolve(new Conn(sock));
      });
      // `on`, not `once`: a socket can report more than one error (a second
      // one with no listener would be thrown)
      sock.on("error", () => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        sock.destroy();
        reject(new ConnError("Connect"));
      });
    });
  }

  private onData(d: Buffer): void {
    if (this.start === this.len) {
      this.start = 0;
      this.len = 0;
    }
    if (this.len + d.length > this.buf.length) {
      const live = this.len - this.start;
      let cap = this.buf.length;
      while (live + d.length > cap) cap *= 2;
      if (cap === this.buf.length) this.buf.copyWithin(0, this.start, this.len);
      else {
        const nb = new Uint8Array(cap);
        nb.set(this.buf.subarray(this.start, this.len));
        this.buf = nb;
      }
      this.len = live;
      this.start = 0;
    }
    this.buf.set(d, this.len);
    this.len += d.length;
    this.rx += d.length;
    this.kick(true);
  }

  private onClose(): void {
    this.closed = true;
    this.kick(false);
  }

  private kick(data: boolean): void {
    const w = this.wake;
    this.wake = null;
    w?.(data);
    this.notify?.();
  }

  /** A write failed (the daemon closed first): the connection is lost even
   * if nothing has been read from it yet. */
  broken = false;

  send(data: Uint8Array): void {
    if (this.closed) throw new ConnError("Closed");
    try {
      this.sock.write(data);
    } catch (e) {
      this.broken = true;
      throw e;
    }
  }

  /** The next complete buffered frame, or null. Throws Corrupt on a bad length.
   * The payload is a copy. */
  poll(): Frame | null {
    const avail = this.len - this.start;
    if (avail < 4) return null;
    const b = this.buf;
    const s = this.start;
    const n = (b[s]! | (b[s + 1]! << 8) | (b[s + 2]! << 16) | (b[s + 3]! << 24)) >>> 0;
    if (n === 0 || n > MAX_FRAME) corrupt();
    if (avail < 4 + n) return null;
    this.start += 4 + n;
    return { ty: b[s + 4]!, payload: b.slice(s + 5, s + 4 + n) };
  }

  /** Wait until more bytes arrive. Resolves false on EOF; rejects with
   * "Timeout" when nothing arrives in time. */
  fill(timeoutMs: number): Promise<boolean> {
    if (this.closed) return Promise.resolve(false);
    return new Promise((resolve, reject) => {
      const timer =
        timeoutMs >= 0
          ? setTimeout(() => {
              this.wake = null;
              reject(new ConnError("Timeout"));
            }, timeoutMs)
          : null;
      this.wake = (data) => {
        if (timer) clearTimeout(timer);
        resolve(data);
      };
    });
  }

  /** Wait for a frame of type `want` (skipping others). */
  async await(want: number, timeoutMs: number): Promise<Uint8Array> {
    for (;;) {
      for (let f = this.poll(); f; f = this.poll()) {
        if (f.ty === want) return f.payload;
        if (f.ty === Resp.err) {
          sys.eprint(`vitals: server error: ${Buffer.from(f.payload).toString("latin1")}\n`);
          throw new ConnError("ServerError");
        }
      }
      if (this.closed) throw new ConnError("Closed");
      if (!(await this.fill(timeoutMs))) {
        if (this.closed && this.len - this.start < 4) throw new ConnError("Closed");
      }
    }
  }

  close(): void {
    this.closed = true;
    this.sock.destroy();
  }
}
