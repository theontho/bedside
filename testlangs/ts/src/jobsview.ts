// TUI jobs view: live agent-coord jobs (reserved vs used cores, memory, GPU,
// power, energy) plus jobs that ended in the last 24 h, from the daemon's
// 'j' request every 2 s. Mirrors testlangs/zig/src/jobsview.zig.
import type { Conn } from "./proto.ts";
import * as sys from "./sys.ts";
import { type Screen, BOLD, DIM, PLAIN, fgc, C } from "./term.ts";
import { human, pctColor, ulen, wattsStr, cap } from "./tui.ts";
import { MSG_NO_AGENT_COORD, MSG_OFF, MSG_OLD } from "./jobsfmt.ts";

const MAX_ROWS = 48;
const BLOCKS = [0x20, 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588];

interface Row {
  lease: string;
  label: string;
  as: string;
  locks: string;
  wall: number;
  res_cores: number;
  res_mem: number;
  cores_now: number | null;
  cores_avg: number;
  cores_p95: number;
  mem_now: number | null;
  mem_peak: number;
  vram: number | null;
  vram_peak: number;
  sm: number | null;
  sm_avg: number;
  watts: number | null;
  e_wh: number;
  end: number;
  spark: (number | null)[];
}

function str(x: unknown): string {
  return typeof x === "string" ? x : "";
}
function num(x: unknown): number | null {
  return typeof x === "number" ? x : null;
}

function fill(arr: unknown): Row[] {
  if (!Array.isArray(arr)) return [];
  const rows: Row[] = [];
  for (const o of arr) {
    if (o === null || typeof o !== "object" || Array.isArray(o) || rows.length === MAX_ROWS) continue;
    const m = o as Record<string, unknown>;
    const r: Row = {
      lease: str(m.lease),
      label: str(m.label),
      as: str(m.as),
      locks: str(m.locks),
      wall: num(m.wall) ?? 0,
      res_cores: num(m.res_cores) ?? 0,
      res_mem: num(m.res_mem) ?? 0,
      cores_now: null,
      cores_avg: num(m.cores_avg) ?? 0,
      cores_p95: num(m.cores_p95) ?? 0,
      mem_now: null,
      mem_peak: num(m.mem_peak) ?? 0,
      vram: null,
      vram_peak: num(m.vram_peak) ?? 0,
      sm: null,
      sm_avg: num(m.sm_avg) ?? 0,
      watts: null,
      e_wh: num(m.e_wh) ?? 0,
      end: num(m.end) ?? 0,
      spark: new Array<number | null>(60).fill(null),
    };
    const nw = m.now;
    if (nw !== null && typeof nw === "object" && !Array.isArray(nw)) {
      const n = nw as Record<string, unknown>;
      r.cores_now = num(n.cpu);
      r.mem_now = num(n.mem);
      r.vram = num(n.vram);
      r.sm = num(n.sm);
      r.watts = num(n.w);
    }
    if (Array.isArray(m.spark)) {
      m.spark.forEach((e, i) => {
        if (i >= 60) return;
        const f = num(e);
        r.spark[i] = f === null ? null : Math.fround(f);
      });
    }
    rows.push(r);
  }
  return rows;
}

/** Zig's JSON numbers parse to finite or infinite floats; JSON.parse does too,
 * but rejects 1e999-style overflow less often: both give Infinity. */
function parseJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

function dur(sIn: number): string {
  let s: bigint;
  if (!(sIn > 0)) s = 0n;
  else if (sIn >= 18446744073709551615) s = 18446744073709551615n;
  else s = BigInt(Math.trunc(sIn));
  const p2 = (v: bigint) => v.toString().padStart(2, "0");
  if (s < 3600n) return `${s / 60n}m${p2(s % 60n)}s`;
  if (s < 86400n) return `${s / 3600n}h${p2((s % 3600n) / 60n)}m`;
  return cap(32, `${s / 86400n}d${p2((s % 86400n) / 3600n)}h`) || "?";
}

function name(r: Row): string {
  return r.label.length > 0 ? r.label : r.lease;
}

export class View {
  lastReqNs = 0;
  live: Row[] = [];
  done: Row[] = [];
  have = false;
  /** Last jobs answer as received (the per-host cache keeps a copy). */
  raw: Uint8Array = new Uint8Array(0);
  cachedAt = 0;
  price: number | null = null;
  currency = "$";
  /** jobs are process trees: measured energy, no pressure or per-process GPU */
  macos = false;
  /** the daemon's config turns job tracking off (info jobs=0) */
  off = false;
  /** the answer says agent-coord's state.json is missing (agent_coord false;
   * an older daemon does not say, and counts as found) */
  noAgentCoord = false;

  maybeRequest(cn: Conn): void {
    const now = sys.monoNs();
    if (now - this.lastReqNs < 2e9 && this.lastReqNs !== 0) return;
    this.lastReqNs = now;
    const b = Buffer.alloc(13);
    b.writeUInt32LE(9, 0);
    b[4] = 0x6a;
    b.writeBigInt64LE(BigInt(sys.now() - 86400), 5);
    try {
      cn.send(b);
    } catch {}
  }

  onJobs(payload: Uint8Array): void {
    this.raw = payload.slice();
    this.cachedAt = 0;
    this.parse(payload);
  }

  restore(payload: Uint8Array, saved: number): void {
    this.raw = payload.slice();
    this.parse(payload);
    this.cachedAt = this.have ? saved : 0;
  }

  reset(): void {
    this.have = false;
    this.live = [];
    this.done = [];
    this.cachedAt = 0;
    this.raw = new Uint8Array(0);
    this.lastReqNs = 0;
  }

  private parse(payload: Uint8Array): void {
    const val = parseJson(sys.zdec(payload));
    if (val === null || typeof val !== "object" || Array.isArray(val)) return;
    const o = val as Record<string, unknown>;
    this.noAgentCoord = o.agent_coord === false;
    this.live = fill(o.live);
    this.done = fill(o.done);
    this.done.sort((x, y) => (x.end > y.end ? -1 : y.end > x.end ? 1 : 0));
    this.live.sort((x, y) => {
      const a = x.watts ?? 0,
        b = y.watts ?? 0;
      return a > b ? -1 : b > a ? 1 : 0;
    });
    this.have = true;
  }

  private costStr(wh: number): string {
    if (this.price === null) return "";
    return cap(32, ` ${this.currency}${sys.fmtD((wh / 1000) * this.price, 2)}`);
  }

  draw(s: Screen, host: string, connected: boolean, tracked: boolean | null): void {
    let y = 0;
    s.text(0, y, host, BOLD, s.w);
    const title = " · jobs";
    const hw = ulen(host);
    const tx = hw + s.text(hw, y, title, DIM, sub(s.w, hw));
    if (this.cachedAt !== 0 && this.have) {
      const age = Math.max(0, sys.now() - this.cachedAt);
      s.text(tx, y, ` · cached ${age}s ago`, DIM, sub(s.w, tx));
    }
    y += 1;
    if (!connected) {
      s.text(0, y + 1, "jobs need a daemon (vitals daemon)", DIM, s.w);
      return;
    }
    if (tracked === null) {
      s.text(0, y + 1, "loading…", DIM, s.w);
      return;
    }
    if (!tracked) {
      s.text(0, y + 1, this.off ? MSG_OFF : MSG_OLD, DIM, s.w);
      return;
    }
    if (!this.have) {
      s.text(0, y + 1, "loading…", DIM, s.w);
      return;
    }
    const w = s.w;
    s.repeat(0, y, 0x2500, w, DIM);
    s.text(2, y, ` running ${this.live.length} `, BOLD, w);
    y += 1;
    if (this.live.length === 0) {
      s.text(0, y, this.noAgentCoord ? MSG_NO_AGENT_COORD : "no agent-coord jobs running", DIM, w);
      y += 1;
    }
    const nameW = Math.min(28, Math.floor(w / 4));
    for (const r of this.live) {
      if (y + 2 >= s.h) break;
      let x = s.text(0, y, name(r), BOLD, nameW);
      x = nameW + 1;
      s.text(x, y, sys.fmtCut(256, `${r.as} ${r.lease}`), DIM, sub(w, x));
      const wall = dur(r.wall);
      const wl = sys.byteLen(wall);
      if (w > wl) s.text(w - wl, y, wall, DIM, wl);
      y += 1;
      const cn = r.cores_now ?? 0;
      const pct = r.res_cores > 0 ? (cn / r.res_cores) * 100 : null;
      const head = cap(256, `CPU ${sys.padR(sys.fmtD(cn, 2), 5)}/${sys.padL(sys.fmtD(r.res_cores, 1), 4)}`);
      x = s.text(0, y, head, pctColor(pct), w);
      x += 1;
      const sw = Math.min(30, Math.floor(w / 4));
      let top = Math.fround(Math.max(r.res_cores, 1));
      for (const p of r.spark) if (p !== null) top = Math.max(top, p);
      for (let i = 0; i < sw; i++) {
        const idx = r.spark.length - sw + i;
        const val = r.spark[idx];
        if (val === null || val === undefined) continue;
        const q = Math.fround(Math.fround(val / top) * 8);
        const lvl = sys.clampUsize(zround(q), 8);
        const sty = r.res_cores > 0 && val > r.res_cores * 1.05 ? fgc(C.red) : fgc(C.cyan);
        s.put(x + i, y, BLOCKS[lvl]!, sty);
      }
      x += sw + 2;
      const mem = cap(256, `mem ${human((r.mem_now ?? 0) * 1024 * 1024, "")} pk ${human(r.mem_peak, "")}/${r.res_mem > 0 ? human(r.res_mem, "") : "-"}`);
      x += s.text(x, y, mem, PLAIN, sub(w, x)) + 2;
      if (r.vram !== null || r.vram_peak > 0) {
        const g = cap(256, `GPU ${sys.fmtD(r.sm ?? 0, 0)}% ${human((r.vram ?? 0) * 1024 * 1024, "")}`);
        x += s.text(x, y, g, pctColor(r.sm), sub(w, x)) + 2;
      }
      const pw = cap(256, `${r.watts !== null ? wattsStr(r.watts) : "n/a"} ${sys.fmtD(r.e_wh, 1)}Wh${this.costStr(r.e_wh)}`);
      const pl = sys.byteLen(pw);
      if (w > x + pl) s.text(w - pl, y, pw, fgc(C.yellow), pl);
      else s.text(x, y, pw, fgc(C.yellow), sub(w, x));
      y += 1;
    }
    if (y + 2 < s.h) {
      s.repeat(0, y, 0x2500, w, DIM);
      s.text(2, y, ` ended in 24h: ${this.done.length} `, BOLD, w);
      y += 1;
    }
    for (const r of this.done) {
      if (y + 1 >= s.h) break;
      s.text(0, y, name(r), PLAIN, nameW);
      const tm = sys.localTm(sys.satI64(r.end));
      const line = cap(
        256,
        `${sys.pad0(tm.hour, 2)}:${sys.pad0(tm.min, 2)} ${sys.padR(dur(r.wall), 7)} cores ${sys.fmtD(r.cores_avg, 1)}/${sys.fmtD(r.res_cores, 1)} p95 ${sys.fmtD(r.cores_p95, 1)}  pk ${human(r.mem_peak, "")}  ${sys.fmtD(r.e_wh, 1)}Wh${this.costStr(r.e_wh)}`,
      );
      const over = r.res_cores > 0 && r.cores_p95 > r.res_cores * 1.1;
      s.text(nameW + 1, y, line, over ? fgc(C.yellow) : DIM, sub(w, nameW + 1));
      y += 1;
    }
    const foot = this.macos
      ? "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a"
      : "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM";
    s.text(0, s.h - 1, foot, DIM, w);
  }
}

function sub(a: number, b: number): number {
  return a > b ? a - b : 0;
}
function zround(x: number): number {
  return x < 0 ? -Math.round(-x) : Math.round(x);
}
