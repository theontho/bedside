// `vitals daemon`: sample every interval, append to the store, serve the
// read-only API on a Unix socket and optional TCP listeners. Mirrors
// src/daemon.zig. Sampling runs on the event loop: while a tick runs, the
// listeners do not accept, so with the backlog of 16 a stalled daemon
// refuses connections the same way the Zig one does.
import * as fs from "node:fs";
import * as net from "node:net";
import { Buf, Reader, MISSING } from "./codec.ts";
import * as collect from "./collect.ts";
import type { Config } from "./config.ts";
import { Db } from "./db.ts";
import { flock, LOCK_EX, LOCK_NB, setBacklog } from "./libc_any.ts";
import * as proto from "./proto.ts";
import { Registry, Sample } from "./series.ts";
import type { Result } from "./store.ts";
import * as sys from "./sys.ts";

export const VERSION_STRING = "0.1.0";
const MAX_CLIENTS = 64;
const MAX_OUT = 8 << 20;
const MAX_IN = 1 << 20;
const BACKLOG = 16;

/** The Linux job tracker as the daemon uses it (jobs.ts). */
export interface JobTracker {
  tick(t: number, col: collect.Collector): void;
  writeJson(b: Buf, since: bigint): void;
  series(key: string): Result;
  close(): void;
}

interface Client {
  sock: net.Socket;
  inb: Buffer;
  out: Buf;
  subscribed: boolean;
  dirGen: number;
  dead: boolean;
}

export class ReqError extends Error {}

/** Validate a client's query before any arithmetic on it (BadRange / TooLarge). */
export function checkQuery(start: bigint, stop: bigint, step: number, names: string[]): void {
  if (!sys.saneTimeBig(start) || !sys.saneTimeBig(stop) || stop <= start) throw new ReqError("BadRange");
  const span = stop - start;
  const st = BigInt(Math.max(step, 1));
  if (span / st > 200000n) throw new ReqError("BadRange");
  const nb = (span + st - 1n) / st;
  let size = BigInt(1 + 8 + 4 + 4 + 2 + 3 + 2);
  for (const nm of names) size += BigInt(2 + Buffer.byteLength(nm) + 4) + nb * 16n;
  if (size > BigInt(proto.MAX_FRAME)) throw new ReqError("TooLarge");
}

function listenErr(e: unknown): string {
  const code = (e as { code?: string })?.code;
  if (code === "ENOTFOUND" || code === "EAI_NONAME" || code === "EINVAL") return "Resolve";
  return "Bind";
}

export class Daemon {
  reg = new Registry();
  sample = new Sample();
  db: Db;
  col!: collect.Collector;
  jobs: JobTracker | null = null;
  plug: import("./plug.ts").Plug | null = null;
  host = sys.hostname();
  lockFd = -1;
  info = new Buf(1024);
  lastInfoNs = 0;
  ticks = 0;
  sampleNsTotal = 0;
  servers: net.Server[] = [];
  clients = new Set<Client>();
  socketPath = "";
  pendingListen: string[] = [];
  lastListenTryNs = 0;
  stopping = false;
  timer: ReturnType<typeof setTimeout> | null = null;
  nextNs = 0n;
  private liveBuf = new Buf(4096);
  private dirBuf = new Buf(4096);
  private dirBufGen = -1;

  constructor(public cfg: Config) {
    sys.mkdirp(cfg.data_dir);
    this.lockFd = fs.openSync(`${cfg.data_dir}/lock`, fs.constants.O_RDWR | fs.constants.O_CREAT, 0o600);
    if (flock(this.lockFd, LOCK_EX | LOCK_NB) !== 0) throw new Error("AlreadyRunning");
    this.db = new Db(cfg.data_dir, cfg.tiers, this.reg);
    this.db.syncEveryNs = cfg.fsync_seconds * 1e9;
  }

  async init(): Promise<void> {
    this.col = await collect.create(this.reg);
    if (this.cfg.plug.url.length > 0) {
      try {
        const { Plug } = await import("./plug.ts");
        this.plug = new Plug(this.cfg.plug, this.reg);
      } catch {}
    }
    if (sys.isLinux && this.cfg.jobs) {
      const jobs = await import("./jobs.ts");
      this.jobs = new jobs.Tracker(this.cfg, this.col);
    }
  }

  close(): void {
    this.db.close();
    this.jobs?.close();
    this.plug?.stop();
    for (const s of this.servers) s.close();
    for (const c of this.clients) c.sock.destroy();
    this.clients.clear();
    if (this.socketPath.length > 0) sys.unlink(this.socketPath);
    this.col.close();
    if (this.lockFd >= 0) fs.closeSync(this.lockFd);
  }

  buildInfo(): void {
    const c = this.cfg;
    let s = `host=${this.host}\nversion=${VERSION_STRING}\nproto=${proto.VERSION}\ninterval=${c.interval}\nsource=daemon\nimpl=vitals-ts\n`;
    s += this.col.info();
    if (c.price_per_kwh !== null) s += `price_per_kwh=${sys.fmtD(c.price_per_kwh)}\ncurrency=${c.currency}\n`;
    s += `baseline_watts=${sys.fmtD(c.baseline_watts)}\npsu_efficiency=${sys.fmtD(c.psu_efficiency)}\n`;
    if (this.jobs) s += "jobs=1\n";
    this.info.clear();
    this.info.bytes(sys.utf8(s));
  }

  // ------------------------------------------------------------ listeners

  private async listenUnix(path: string): Promise<void> {
    // A stale socket from a crashed daemon: remove it if nobody answers.
    const alive = await new Promise<boolean>((resolve) => {
      const s = net.connect({ path });
      s.once("connect", () => {
        s.destroy();
        resolve(true);
      });
      s.once("error", () => resolve(false));
    });
    if (alive) throw new Error("AlreadyRunning");
    sys.unlink(path);
    const slash = path.lastIndexOf("/");
    if (slash > 0) sys.mkdirp(path.slice(0, slash));
    const srv = this.makeServer();
    await new Promise<void>((resolve, reject) => {
      srv.once("error", (e) => reject(new Error(listenErr(e))));
      srv.listen({ path, backlog: BACKLOG }, () => resolve());
    });
    setBacklog({ path }, BACKLOG);
    try {
      fs.chmodSync(path, 0o600);
    } catch {}
    this.servers.push(srv);
    this.socketPath = path;
  }

  private async listenTcp(addr: string): Promise<void> {
    let host = addr;
    let port = "7777";
    const colon = addr.lastIndexOf(":");
    if (colon >= 0) {
      host = addr.slice(0, colon);
      port = addr.slice(colon + 1);
    }
    host = host.replace(/^[[\]]+|[[\]]+$/g, "");
    const pn = /^[0-9]+$/.test(port) ? Number(port) : NaN;
    if (!(pn >= 0 && pn <= 65535) || net.isIP(host) === 0) throw new Error("Resolve");
    const srv = this.makeServer();
    await new Promise<void>((resolve, reject) => {
      srv.once("error", (e) => reject(new Error(listenErr(e))));
      srv.listen({ host, port: pn, backlog: BACKLOG, exclusive: true }, () => resolve());
    });
    const bound = srv.address();
    const nb = setBacklog({ port: typeof bound === "object" && bound ? bound.port : pn }, BACKLOG);
    if (process.env.VITALS_DEBUG) sys.eprint(`backlog set on ${nb} tcp sockets\n`);
    this.servers.push(srv);
  }

  private makeServer(): net.Server {
    const srv = net.createServer({ pauseOnConnect: false, noDelay: true }, (sock) => this.accept(sock));
    srv.on("error", () => {});
    return srv;
  }

  private accept(sock: net.Socket): void {
    if (this.clients.size >= MAX_CLIENTS || this.stopping) {
      sock.destroy();
      return;
    }
    const cl: Client = { sock, inb: Buffer.alloc(0), out: new Buf(256), subscribed: false, dirGen: 0xffffffff, dead: false };
    this.clients.add(cl);
    sock.on("data", (d: Buffer) => this.readClient(cl, d));
    sock.on("error", () => this.kill(cl));
    sock.on("close", () => this.kill(cl));
    sock.on("end", () => this.kill(cl));
  }

  private kill(cl: Client): void {
    if (!cl.dead) {
      cl.dead = true;
      cl.sock.destroy();
    }
    this.clients.delete(cl);
  }

  private flush(cl: Client): void {
    if (cl.dead) return;
    // Zig drops a client whose unsent output exceeds MAX_OUT after a
    // non-blocking write. Bun queues a write without trying the socket first,
    // so judge only what is still queued from earlier writes: a client that
    // reads one big answer (up to a 16 MiB frame) is served, one that stops
    // reading is dropped at the next write.
    if (cl.sock.writableLength > MAX_OUT) {
      this.kill(cl);
      return;
    }
    if (cl.out.len > 0) {
      cl.sock.write(cl.out.toBytes());
      cl.out.clear();
    }
  }

  // ------------------------------------------------------------ requests

  private readClient(cl: Client, d: Buffer): void {
    if (cl.dead) return;
    cl.inb = cl.inb.length === 0 ? d : Buffer.concat([cl.inb, d]);
    if (cl.inb.length > MAX_IN) {
      this.kill(cl);
      return;
    }
    let start = 0;
    const b = cl.inb;
    while (b.length - start >= 4) {
      const len = b.readUInt32LE(start);
      if (len === 0 || len > MAX_IN) {
        this.kill(cl);
        return;
      }
      if (b.length - start < 4 + len) break;
      const ty = b[start + 4]!;
      const payload = b.subarray(start + 5, start + 4 + len);
      const mark = cl.out.len;
      try {
        this.handle(cl, ty, payload);
      } catch (e) {
        // drop a half-written answer before the error frame
        cl.out.len = mark;
        const at = proto.begin(cl.out, proto.Resp.err);
        cl.out.bytes(sys.utf8(sys.errName(e) === "Sys" ? "Unexpected" : sys.errName(e)));
        proto.end(cl.out, at);
      }
      start += 4 + len;
      // A client that pipelines requests without reading the answers must
      // not grow the daemon's memory (hostile-client q-big-answer: 133 ->
      // 499 MB): once the answers pass the cap, hand them to the socket,
      // which drops the client at the next one if they stay unread (O3).
      if (cl.out.len > MAX_OUT) {
        this.flush(cl);
        if (cl.dead) return;
      }
    }
    cl.inb = start === b.length ? Buffer.alloc(0) : Buffer.from(b.subarray(start));
    this.flush(cl);
  }

  private handle(cl: Client, ty: number, payload: Uint8Array): void {
    switch (ty) {
      case proto.Req.info: {
        const at = proto.begin(cl.out, proto.Resp.info);
        cl.out.bytes(this.info.items());
        proto.end(cl.out, at);
        return;
      }
      case proto.Req.subscribe:
        cl.subscribed = true;
        cl.out.bytes(this.directory());
        cl.dirGen = this.reg.generation;
        if (this.sample.t !== 0) cl.out.bytes(this.live());
        return;
      case proto.Req.query: {
        const r = new Reader(payload);
        const start = r.i64Big();
        const stop = r.i64Big();
        const step = Math.max(r.u32(), 1);
        const n = r.u16();
        const names: string[] = [];
        for (let i = 0; i < n; i++) names.push(proto.readStr16(r));
        checkQuery(start, stop, step, names);
        proto.encodeResult(cl.out, this.db.query(names, start, stop, step));
        return;
      }
      case proto.Req.jobs: {
        const r = new Reader(payload);
        let since = 0n;
        try {
          since = r.i64Big();
        } catch {}
        const at = proto.begin(cl.out, proto.Resp.jobs);
        if (this.jobs) this.jobs.writeJson(cl.out, since);
        else cl.out.bytes(sys.utf8('{"live":[],"done":[]}'));
        proto.end(cl.out, at);
        return;
      }
      case proto.Req.job_series: {
        const r = new Reader(payload);
        const key = proto.readStr16(r);
        if (!this.jobs) throw new ReqError("NoJobs");
        proto.encodeResult(cl.out, this.jobs.series(key));
        return;
      }
      default:
        throw new ReqError("UnknownRequest");
    }
  }

  private directory(): Uint8Array {
    if (this.dirBufGen !== this.reg.generation) {
      const b = this.dirBuf;
      b.clear();
      const at = proto.begin(b, proto.Resp.directory);
      b.u32(this.reg.generation);
      b.u16(this.reg.count());
      for (const s of this.reg.list) {
        proto.str16(b, s.name);
        b.u32(s.scale);
      }
      proto.end(b, at);
      this.dirBufGen = this.reg.generation;
    }
    return this.dirBuf.items();
  }

  private live(): Uint8Array {
    const b = this.liveBuf;
    b.clear();
    const at = proto.begin(b, proto.Resp.live);
    b.i64(this.sample.t);
    const vals = this.sample.vals;
    b.u16(vals.length);
    for (const v of vals) b.i32(v === MISSING ? proto.NONE : proto.clamp32(v));
    proto.end(b, at);
    return b.items();
  }

  // ------------------------------------------------------------ main loop

  async run(): Promise<void> {
    const now = sys.now();
    this.db.recover(now);
    try {
      await this.listenUnix(this.cfg.socket);
    } catch (e) {
      sys.eprint(`vitals: cannot listen on ${this.cfg.socket}: ${sys.errName(e)}\n`);
      if (sys.errName(e) === "AlreadyRunning") throw e;
    }
    for (const addr of this.cfg.listen) {
      try {
        await this.listenTcp(addr);
      } catch (e) {
        sys.eprint(`vitals: cannot listen on ${addr}: ${sys.errName(e)}; retrying every 30 s\n`);
        this.pendingListen.push(addr);
      }
    }
    this.lastListenTryNs = sys.monoNs();
    // prime rate counters
    this.sample.reset(this.reg.count(), now);
    this.col.sample(this.sample);
    this.buildInfo();
    this.lastInfoNs = sys.monoNs();
    const iv = BigInt(this.cfg.interval) * 1_000_000_000n;
    const nowNs = sys.nowNs();
    this.nextNs = (nowNs / iv) * iv + iv;
    await new Promise<void>((resolve) => {
      const onSig = () => {
        this.stopping = true;
        if (this.timer) clearTimeout(this.timer);
        resolve();
      };
      process.on("SIGTERM", onSig);
      process.on("SIGINT", onSig);
      const schedule = () => {
        if (this.stopping) return;
        const wait = Number(this.nextNs - sys.nowNs()) / 1e6;
        this.timer = setTimeout(step, Math.max(0, Math.ceil(wait)));
      };
      const step = () => {
        if (this.stopping) return;
        if (sys.nowNs() < this.nextNs) return schedule();
        const t = Number(this.nextNs / 1_000_000_000n);
        try {
          this.tick(t);
        } catch (e) {
          sys.eprint(`vitals: tick failed: ${sys.errName(e)}\n`);
          if (process.env.VITALS_DEBUG) console.error(e);
        }
        this.nextNs += iv;
        const behind = sys.nowNs() - this.nextNs;
        if (behind > 0n) this.nextNs += (behind / iv) * iv + iv;
        schedule();
      };
      schedule();
    });
    this.db.sync();
  }

  private retryListeners(): void {
    const pend = this.pendingListen;
    this.pendingListen = [];
    for (const addr of pend) {
      this.listenTcp(addr).then(
        () => sys.eprint(`vitals: now listening on ${addr}\n`),
        () => this.pendingListen.push(addr),
      );
    }
  }

  tick(t: number): void {
    const t0 = sys.monoNs();
    this.sample.reset(this.reg.count(), t);
    this.col.sample(this.sample);
    this.plug?.sample(this.sample);
    if (this.jobs) {
      try {
        this.jobs.tick(t, this.col);
      } catch (e) {
        sys.eprint(`vitals: jobs: ${sys.errName(e)}\n`);
      }
    }
    this.db.append(t, this.sample.vals);
    this.sampleNsTotal += sys.monoNs() - t0;
    this.ticks++;
    if (this.pendingListen.length > 0 && sys.monoNs() - this.lastListenTryNs >= 30e9) {
      this.lastListenTryNs = sys.monoNs();
      this.retryListeners();
    }
    if (sys.monoNs() - this.lastInfoNs > 60e9) {
      try {
        this.buildInfo();
      } catch {}
      this.lastInfoNs = sys.monoNs();
    }
    let liveBytes: Uint8Array | null = null;
    for (const cl of this.clients) {
      if (!cl.subscribed || cl.dead) continue;
      if (cl.dirGen !== this.reg.generation) {
        cl.out.bytes(this.directory());
        cl.dirGen = this.reg.generation;
      }
      liveBytes ??= this.live();
      cl.out.bytes(liveBytes);
      this.flush(cl);
    }
  }
}

export async function main(cfg: Config): Promise<void> {
  process.on("SIGPIPE", () => {});
  let d: Daemon;
  try {
    d = new Daemon(cfg);
    await d.init();
  } catch (e) {
    if (sys.errName(e) === "AlreadyRunning") sys.eprint(`vitals: another daemon already uses ${cfg.data_dir}\n`);
    else sys.eprint(`vitals: ${sys.errName(e)}\n`);
    if (process.env.VITALS_DEBUG) console.error(e);
    throw e;
  }
  sys.eprint(`vitals: daemon on ${d.host}: ${d.reg.count()} series, data in ${cfg.data_dir}, socket ${cfg.socket}\n`);
  try {
    await d.run();
  } finally {
    d.close();
  }
  sys.eprint(`vitals: stopping after ${d.ticks} samples (avg ${d.ticks > 0 ? Math.floor(d.sampleNsTotal / d.ticks / 1000) : 0} us/sample)\n`);
}
