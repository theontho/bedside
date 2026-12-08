// Optional smart plug: whole-machine power at the wall, recorded as `p.wall`.
// Mirrors testlangs/zig/src/plug.zig; the poll loop is an async task instead of a thread.
import * as net from "node:net";
import type { Plug as PlugCfg } from "./config.ts";
import type { Registry, Sample } from "./series.ts";
import * as sys from "./sys.ts";

export type Kind = "shelly" | "shelly1" | "tasmota";

export class Plug {
  host: string;
  port: number;
  hostname: string;
  kind: Kind;
  channel: number;
  intervalS: number;
  watts = 0;
  stampNs = 0;
  stopped = false;
  started = false;
  id: number;

  constructor(cfg: PlugCfg, reg: Registry) {
    let url = cfg.url;
    if (url.startsWith("http://")) url = url.slice(7);
    if (url.startsWith("https://")) throw new Error("HttpsUnsupported");
    const sl = url.indexOf("/");
    if (sl >= 0) url = url.slice(0, sl);
    if (url.length === 0 || Buffer.byteLength(url) > 200) throw new Error("BadUrl");
    const colon = url.lastIndexOf(":");
    const hasPort = colon >= 0 && url[0] !== "[";
    this.hostname = hasPort ? url.slice(0, colon) : url;
    this.host = this.hostname.replace(/^\[|\]$/g, "");
    this.port = hasPort ? Number(url.slice(colon + 1)) || 80 : 80;
    this.kind = cfg.kind === "tasmota" ? "tasmota" : cfg.kind === "shelly1" ? "shelly1" : "shelly";
    this.channel = cfg.channel;
    this.intervalS = Math.max(cfg.interval, 1);
    this.id = reg.add("p.wall", 10);
  }

  stop(): void {
    this.stopped = true;
  }

  sample(s: Sample): void {
    if (!this.started) {
      this.started = true;
      void this.poll();
    }
    if (this.stampNs === 0 || sys.monoNs() - this.stampNs > 3 * this.intervalS * 1e9) return;
    s.setF(this.id, 10, this.watts);
  }

  private async poll(): Promise<void> {
    let fails = 0;
    while (!this.stopped) {
      const t0 = sys.monoNs();
      const w = await this.readOnce();
      if (w !== null) {
        this.watts = w;
        this.stampNs = sys.monoNs();
        fails = 0;
      } else {
        fails++;
        if (this.kind === "shelly" && fails >= 3) this.kind = "shelly1";
      }
      const periodMs = this.intervalS * 1000 * Math.min(fails + 1, 15);
      while (!this.stopped && (sys.monoNs() - t0) / 1e6 < periodMs) await sys.sleepMs(100);
    }
  }

  private async readOnce(): Promise<number | null> {
    const path = this.kind === "shelly" ? `/rpc/Switch.GetStatus?id=${this.channel}` : this.kind === "shelly1" ? `/meter/${this.channel}` : "/cm?cmnd=Status%208";
    const body = await httpGet(this.host, this.port, this.hostname, path);
    return body === null ? null : parsePower(this.kind, body);
  }
}

/** Minimal HTTP/1.0 GET with a 3 s timeout; returns the body (at most 16 KiB read). */
function httpGet(host: string, port: number, hostname: string, path: string): Promise<string | null> {
  return new Promise((resolve) => {
    const chunks: Buffer[] = [];
    let n = 0;
    let done = false;
    const sock = net.connect({ host, port });
    const finish = () => {
      if (done) return;
      done = true;
      sock.destroy();
      const resp = Buffer.concat(chunks).subarray(0, 16384).toString("latin1");
      if (!resp.startsWith("HTTP/1.") || resp.length < 12 || resp[9] !== "2") return resolve(null);
      const he = resp.indexOf("\r\n\r\n");
      resolve(he < 0 ? null : resp.slice(he + 4));
    };
    sock.setTimeout(3000, finish);
    sock.on("error", () => {
      if (!done) {
        done = true;
        sock.destroy();
        resolve(null);
      }
    });
    sock.on("connect", () => sock.write(`GET ${path} HTTP/1.0\r\nHost: ${hostname}\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n`));
    sock.on("data", (d: Buffer) => {
      chunks.push(d);
      n += d.length;
      if (n >= 16384) finish();
    });
    sock.on("end", finish);
    sock.on("close", finish);
  });
}

export function parsePower(kind: Kind, body: string): number | null {
  const key = kind === "shelly" ? '"apower"' : kind === "shelly1" ? '"power"' : '"Power"';
  const at = body.indexOf(key);
  if (at < 0) return null;
  let i = at + key.length;
  while (i < body.length && (body[i] === " " || body[i] === ":")) i++;
  let j = i;
  while (j < body.length && /[0-9.eE+-]/.test(body[j]!)) j++;
  const v = sys.parseFloatZ(body.slice(i, j));
  if (v === null || !Number.isFinite(v) || v < 0 || v > 100000) return null;
  return v;
}
