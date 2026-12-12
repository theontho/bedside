// `vitals daemon`: sample every interval, append to the store, serve the
// read-only API on a Unix socket and optional TCP listeners. Mirrors
// testlangs/zig/src/daemon.zig. Sampling runs on the event loop: while a tick runs, the
// listeners do not accept, so with the backlog of 16 a stalled daemon
// refuses connections the same way the Zig one does.
import * as fs from "node:fs";
import * as net from "node:net";
import { Buf, Reader, MISSING } from "./codec.ts";
import * as collect from "./collect.ts";
import type { Config } from "./config.ts";
import { Db } from "./db.ts";
import { acquireLock, type FileLock, setBacklog } from "./libc_any.ts";
import * as proto from "./proto.ts";
import { ReqError, checkQuery } from "./proto.ts";
import { PowerMean, Scanner } from "./procs.ts";
import { Registry, Sample } from "./series.ts";
import type { Result } from "./store.ts";
import * as sys from "./sys.ts";

export const VERSION_STRING = "0.1.0";
export const MAX_CLIENTS = 64;
/** Requests are not answered while more than this much output is unread;
 * one answer (at most proto.MAX_FRAME) may go beyond it. A subscriber whose
 * unread output passes it is dropped. */
export const MAX_OUT = 8 << 20;
/** Largest request frame (type + payload), as in docs/PROTOCOL.md. */
export const MAX_REQ = 1 << 20;
/** A client that has not subscribed and has neither sent a request nor
 * taken output for this long is closed. */
export const IDLE_NS = 30e9;
const BACKLOG = 16;

/** The job tracker (Linux cgroups, macOS process trees) as the daemon uses it (jobs.ts). */
export interface JobTracker {
  tick(t: number, col: collect.Collector): void;
  writeJson(b: Buf, since: bigint): void;
  series(key: string): Result;
  close(): void;
}

export interface Client {
  sock: net.Socket;
  inb: Buffer;
  out: Buf;
  subscribed: boolean;
  dirGen: number;
  dead: boolean;
  tcp: boolean;
  /** last accept, complete request or write taken by the socket (monotonic ns) */
  activeNs: number;
  /** reading stopped: its unread output is over MAX_OUT (back-pressure) */
  held: boolean;
  /** output not yet handed to the socket, written WRITE_CHUNK at a time */
  q: Uint8Array[];
  /** bytes of q[0] already handed over, and the unsent total */
  qOff: number;
  qBytes: number;
}

/** Output goes to the socket in pieces of this size, the next one only when
 * the socket has taken the last (its write() returned true, or 'drain').
 * Handing node:net in Bun a whole 1.4 MB query answer that the socket cannot
 * take at once cost about 0.4 s of CPU per 84 MB (it re-buffers what is
 * left); in 64 KiB pieces the same bytes cost about 0.08 s. */
const WRITE_CHUNK = 64 << 10;

export { ReqError, checkQuery };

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
  lock: FileLock | null = null;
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
  /** process panel: scanned every tick while a client asked within 10 s */
  procs = new Scanner();
  procsUntilNs = 0;
  /** CPU package power over the current scan window (energy split) */
  procsW = new PowerMean();

  constructor(public cfg: Config) {
    sys.mkdirp(cfg.data_dir);
    this.lock = acquireLock(`${cfg.data_dir}/lock`);
    if (!this.lock) throw new Error("AlreadyRunning");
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
    if ((sys.isLinux || sys.isMacos) && this.cfg.jobs) {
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
    if (this.socketPath.length > 0 && !proto.isPipePath(this.socketPath)) sys.unlink(this.socketPath);
    this.col?.close();
    this.procs.close();
    this.lock?.close();
    this.lock = null;
  }

  buildInfo(): void {
    const c = this.cfg;
    let s = `host=${this.host}\nversion=${VERSION_STRING}\nproto=${proto.VERSION}\ninterval=${c.interval}\nsource=daemon\nimpl=vitals-ts\n`;
    s += this.col.info();
    if (c.price_per_kwh !== null) s += `price_per_kwh=${sys.fmtD(c.price_per_kwh)}\ncurrency=${c.currency}\n`;
    s += `baseline_watts=${sys.fmtD(c.baseline_watts)}\npsu_efficiency=${sys.fmtD(c.psu_efficiency)}\n`;
    s += this.jobs ? "jobs=1\n" : "jobs=0\n";
    s += `procs=${this.procs.keysText()}\n`;
    this.info.clear();
    this.info.bytes(sys.utf8(s));
  }

  // ------------------------------------------------------------ listeners

  private async listenUnix(rawPath: string): Promise<void> {
    const path = proto.normalizePipePath(rawPath);
    const isPipe = proto.isPipePath(path);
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
    if (!isPipe) {
      sys.unlink(path);
      const slash = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
      if (slash > 0) sys.mkdirp(path.slice(0, slash));
    }
    const srv = this.makeServer(false);
    await new Promise<void>((resolve, reject) => {
      srv.once("error", (e) => reject(new Error(listenErr(e))));
      srv.listen({ path, backlog: BACKLOG }, () => resolve());
    });
    if (!isPipe) {
      setBacklog({ path }, BACKLOG);
      try {
        fs.chmodSync(path, 0o600);
      } catch {}
    }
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
    const srv = this.makeServer(true);
    await new Promise<void>((resolve, reject) => {
      srv.once("error", (e) => reject(new Error(listenErr(e))));
      srv.listen({ host, port: pn, backlog: BACKLOG, exclusive: true }, () => resolve());
    });
    const bound = srv.address();
    const nb = setBacklog({ port: typeof bound === "object" && bound ? bound.port : pn }, BACKLOG);
    if (process.env.VITALS_DEBUG) sys.eprint(`backlog set on ${nb} tcp sockets\n`);
    this.servers.push(srv);
  }

  private makeServer(tcp: boolean): net.Server {
    const srv = net.createServer({ pauseOnConnect: false, noDelay: true }, (sock) => this.accept(sock, tcp));
    srv.on("error", () => {});
    return srv;
  }

  private accept(sock: net.Socket, tcp: boolean): void {
    if (this.stopping || !this.addClient(sock, tcp, sys.monoNs())) sock.destroy();
  }

  /** Serve a new connection. When all slots are taken, the client that has
   * been idle longest (not subscribed) makes room; if every client is
   * subscribed, the new one is refused (false). */
  addClient(sock: net.Socket, tcp: boolean, now: number): boolean {
    if (this.clients.size >= MAX_CLIENTS) {
      let victim: Client | null = null;
      for (const c of this.clients) if (!c.subscribed && !c.dead && (victim === null || c.activeNs < victim.activeNs)) victim = c;
      if (victim === null) return false;
      this.kill(victim);
    }
    const cl: Client = { sock, inb: Buffer.alloc(0), out: new Buf(256), subscribed: false, dirGen: 0xffffffff, dead: false, tcp, activeNs: now, held: false, q: [], qOff: 0, qBytes: 0 };
    this.clients.add(cl);
    sock.on("data", (d: Buffer) => this.readClient(cl, d));
    sock.on("drain", () => this.onDrain(cl));
    sock.on("error", () => this.kill(cl));
    sock.on("close", () => this.kill(cl));
    sock.on("end", () => this.kill(cl));
    return true;
  }

  /** Close clients that have not subscribed and have been idle for IDLE_NS
   * (no request, no output taken): idle or half-open connections must not
   * hold the 64 slots. */
  sweepIdle(now: number): void {
    for (const c of this.clients) if (!c.subscribed && now - c.activeNs >= IDLE_NS) this.kill(c);
  }

  private kill(cl: Client): void {
    if (!cl.dead) {
      cl.dead = true;
      cl.sock.destroy();
    }
    this.clients.delete(cl);
  }

  /** Unread output: what the socket has not taken yet, plus what is
   * buffered here. */
  pending(cl: Client): number {
    return cl.sock.writableLength + cl.qBytes + cl.out.len;
  }

  private flush(cl: Client): void {
    if (cl.dead || cl.out.len === 0) return;
    const big = cl.out.len > 4 << 20;
    cl.q.push(cl.out.toBytes());
    cl.qBytes += cl.out.len;
    if (big) cl.out = new Buf(4096);
    else cl.out.clear();
    this.pump(cl);
  }

  /** Hand queued output to the socket until it pushes back. */
  private pump(cl: Client): void {
    while (!cl.dead && cl.q.length > 0) {
      const b = cl.q[0]!;
      const end = Math.min(b.length, cl.qOff + WRITE_CHUNK);
      const last = end === b.length;
      // a big answer left megabytes of garbage: collect it once it is sent
      // rather than whenever the heap next grows (rare; a full collection
      // costs ms)
      const big = last && b.length > 4 << 20;
      const ok = cl.sock.write(b.subarray(cl.qOff, end), (err) => {
        if (!err) cl.activeNs = sys.monoNs();
        if (big) Bun.gc(true);
      });
      cl.qBytes -= end - cl.qOff;
      if (last) {
        cl.q.shift();
        cl.qOff = 0;
      } else cl.qOff = end;
      if (!ok) return;
    }
  }

  /** The socket took its queued output: send more, then answer the
   * requests held back. */
  private onDrain(cl: Client): void {
    cl.activeNs = sys.monoNs();
    this.pump(cl);
    if (!cl.held || cl.dead || cl.q.length > 0) return;
    cl.held = false;
    cl.sock.resume();
    this.answer(cl);
  }

  // ------------------------------------------------------------ requests

  private readClient(cl: Client, d: Buffer): void {
    if (cl.dead) return;
    cl.inb = cl.inb.length === 0 ? d : Buffer.concat([cl.inb, d]);
    this.answer(cl);
  }

  /** Answer buffered requests while the client's unread output allows; over
   * MAX_OUT, stop reading its socket (back-pressure) until it drains. At
   * most one request frame (header plus 1 MiB) is buffered beyond that. */
  answer(cl: Client): void {
    let start = 0;
    const b = cl.inb;
    while (!cl.dead && b.length - start >= 4) {
      const len = b.readUInt32LE(start);
      if (len === 0 || len > MAX_REQ) {
        this.kill(cl);
        return;
      }
      if (this.pending(cl) > MAX_OUT) {
        this.flush(cl);
        if (!cl.held) {
          cl.held = true;
          cl.sock.pause();
        }
        break;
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
      cl.activeNs = sys.monoNs();
    }
    if (cl.dead) return;
    cl.inb = start === b.length ? Buffer.alloc(0) : start === 0 ? b : Buffer.from(b.subarray(start));
    this.flush(cl);
    // over the cap with a frame still to come: wait for the drain
    if (!cl.held && this.pending(cl) > MAX_OUT) {
      cl.held = true;
      cl.sock.pause();
    }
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
      case proto.Req.procs:
        this.answerProcs(cl, payload);
        return;
      case proto.Req.sensors: {
        const at = proto.begin(cl.out, proto.Resp.sensors);
        cl.out.bytes(sys.utf8(`t=${this.sample.t}\n\n${this.col.sensorList(this.sample)}`));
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

  /** CPU package power for the Linux per-process energy estimate. */
  cpuWatts(): number | null {
    for (const name of ["p.pkg", "p.apu.cpu"]) {
      const id = this.reg.find(name);
      if (id === null) continue;
      const v = this.sample.get(id);
      if (v === MISSING) continue;
      return v / this.reg.get(id).scale;
    }
    return null;
  }

  /** Answer a process request. A cold start (nobody asked in the last 10 s)
   * scans once and answers without rates (window=0); clients ask again a
   * second later. The daemon never sleeps for a client. */
  private answerProcs(cl: Client, payload: Uint8Array): void {
    const kraw = payload.length >= 1 ? payload[0]! : 0;
    const n = payload.length >= 3 ? payload[1]! | (payload[2]! << 8) : 20;
    const key = kraw < 5 && this.procs.keys()[kraw] ? kraw : 0;
    const now = sys.monoNs();
    if (key === 3) this.procs.wantNet(now);
    if (now >= this.procsUntilNs || this.procs.lastNs === 0) {
      this.procs.reset();
      this.procsW.clear();
      this.procs.scan(now, this.cpuWatts());
    } else if (this.procs.due(now, 0)) {
      // a request before the next tick: fresh rates
      this.procs.scan(now, this.procsW.take(this.cpuWatts()));
    }
    this.procsUntilNs = sys.monoNs() + 10e9;
    const pa = this.cfg.proc_args;
    const args = pa === "all" ? true : pa === "none" ? false : !cl.tcp;
    const at = proto.begin(cl.out, proto.Resp.procs);
    this.procs.write(cl.out, key, Math.max(n, 1), args);
    proto.end(cl.out, at);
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
    // processes: while asked, every 2 s, or 4 s on hosts with many
    // processes (procs.nextPeriod; a scan reads a file or two per process)
    const pn = sys.monoNs();
    if (pn < this.procsUntilNs) {
      const cw = this.cpuWatts();
      this.procsW.add(cw);
      if (this.procs.due(pn, 100e6)) this.procs.scan(pn, this.procsW.take(cw));
    }
    // nobody is asking any more: drop the kept /proc fds and old readings
    if (pn >= this.procsUntilNs && this.procs.lastNs !== 0) {
      this.procs.reset();
      this.procsW.clear();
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
    this.sweepIdle(sys.monoNs());
    let liveBytes: Uint8Array | null = null;
    for (const cl of this.clients) {
      if (!cl.subscribed || cl.dead) continue;
      // a subscriber that stopped reading
      if (this.pending(cl) > MAX_OUT) {
        this.kill(cl);
        continue;
      }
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
  if (!sys.isWindows) process.on("SIGPIPE", () => {});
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
