// `vitals summary`, `vitals jobs` and `vitals export`. Mirrors testlangs/zig/src/report.zig.
import { Buf, Reader } from "./codec.ts";
import * as proto from "./proto.ts";
import * as store from "./store.ts";
import * as series from "./series.ts";
import * as energy from "./energy.ts";
import { jsonStr, appendSummaries, MSG_NO_AGENT_COORD, MSG_OFF } from "./jobsfmt.ts";
import type { Config } from "./config.ts";
import * as sys from "./sys.ts";
import { SysError, fmtD, padL, padR } from "./sys.ts";

const MAX_BUCKETS = 50_000;

export class Source {
  conn: proto.Conn | null = null;
  infoText = "";
  names: string[] = [];
  interval = 1;
  label = "";
  constructor(public cfg: Config) {}

  static async open(cfg: Config, hostArg: string | null): Promise<Source> {
    const s = new Source(cfg);
    let addr = cfg.socket;
    if (hostArg !== null) {
      addr = hostArg;
      for (const h of cfg.hosts) if (h.name === hostArg) addr = h.addr;
    }
    let cn: proto.Conn | null = null;
    try {
      cn = await proto.Conn.connect(addr);
    } catch {
      cn = null;
    }
    if (cn) {
      cn.send(Buffer.concat([proto.frame(proto.Req.info), proto.frame(proto.Req.subscribe)]));
      s.infoText = Buffer.from(await cn.await(proto.Resp.info, 5000)).toString("utf8");
      const dir = await cn.await(proto.Resp.directory, 5000);
      cn.close();
      s.conn = await proto.Conn.connect(addr);
      const r = new Reader(dir);
      r.u32();
      const n = r.u16();
      for (let i = 0; i < n; i++) {
        s.names.push(proto.readStr16(r));
        r.u32();
      }
      s.interval = remoteInterval(s.num("interval"));
      s.label = s.get("host") ?? addr;
    } else {
      if (hostArg !== null) {
        sys.eprint(`vitals: cannot connect to ${addr}\n`);
        throw new SysError("Connect");
      }
      s.names = localNames(cfg.data_dir);
      s.interval = cfg.interval;
      s.label = `${sys.hostname()} (files; open hour not included)`;
      s.infoText = `baseline_watts=${fmtD(cfg.baseline_watts)}\npsu_efficiency=${fmtD(cfg.psu_efficiency)}\ncurrency=${cfg.currency}\n`;
      if (cfg.price_per_kwh !== null) s.infoText += `price_per_kwh=${fmtD(cfg.price_per_kwh)}\n`;
    }
    return s;
  }

  close(): void {
    this.conn?.close();
  }

  get(key: string): string | null {
    for (const line of this.infoText.split("\n")) {
      const eq = line.indexOf("=");
      if (eq < 0) continue;
      if (line.slice(0, eq) === key) return line.slice(eq + 1);
    }
    return null;
  }
  num(key: string): number | null {
    const v = this.get(key);
    return v === null ? null : sys.parseFloatZ(v);
  }
  params(): energy.Params {
    return { baseline_watts: this.num("baseline_watts") ?? 30, psu_efficiency: this.num("psu_efficiency") ?? 0.9 };
  }

  async query(names: string[], start: number, end: number, step: number): Promise<proto.RFrame> {
    if (this.conn) {
      const b = new Buf();
      proto.encodeQuery(b, start, end, step, names);
      this.conn.send(b.toBytes());
      const payload = await this.conn.await(proto.Resp.result, 60_000);
      const f = proto.decodeResult(payload);
      if (f.series.length !== names.length) throw new SysError("Corrupt");
      return f;
    }
    // the daemon's limits: a huge --since must not allocate gigabytes
    proto.checkQuery(bigOf(start), bigOf(end), step, names);
    const tier = store.pickTier(this.cfg.tiers, start, step, sys.now());
    const res = store.newResult(names, start, end, step, tier.name);
    store.queryFiles(this.cfg.data_dir, tier, res);
    return toFrame(res);
  }

  async jobsJson(since: number): Promise<string> {
    if (this.conn) {
      const p = Buffer.alloc(8);
      p.writeBigInt64LE(BigInt(since));
      this.conn.send(proto.frame(proto.Req.jobs, p));
      return Buffer.from(await this.conn.await(proto.Resp.jobs, 30_000)).toString("utf8");
    }
    return `{"live":[],"done":[${appendSummaries(`${this.cfg.data_dir}/jobs`, since)}]}`;
  }
}

function zround(v: number): number {
  return v < 0 ? -Math.round(-v) : Math.round(v);
}

export function toFrame(res: store.Result): proto.RFrame {
  return {
    start: res.start,
    startBig: BigInt(Math.trunc(res.start)),
    step: res.step,
    nb: res.nb,
    tier: res.tier,
    series: res.series.map((sr) => {
      const b = new Int32Array(res.nb * 4);
      for (let i = 0; i < res.nb; i++) {
        const ag = sr.aggs;
        const n = ag.n[i]!;
        if (n === 0) {
          b[i * 4] = 0;
          b[i * 4 + 1] = proto.NONE;
          b[i * 4 + 2] = proto.NONE;
          b[i * 4 + 3] = proto.NONE;
        } else {
          b[i * 4] = Math.min(n, 2147483647);
          b[i * 4 + 1] = proto.clamp32(ag.min[i]!);
          b[i * 4 + 2] = proto.clamp32(sys.satI64(zround(ag.sum[i]! / n)));
          b[i * 4 + 3] = proto.clamp32(ag.max[i]!);
        }
      }
      return { name: sr.name, scale: sr.scale === 0 ? 1 : sr.scale, b };
    }),
  };
}

/** Series names from the newest raw chunks (no daemon running). */
function localNames(root: string): string[] {
  const dir = store.tierDir(root, "raw");
  const starts = store.listChunksBig(dir);
  const list: string[] = [];
  let i = starts.length;
  for (let seen = 0; i > 0 && seen < 3; seen++) {
    i--;
    let data: Buffer;
    try {
      data = store.readChunk(dir, starts[i]!);
    } catch {
      continue;
    }
    let cr: store.ChunkReader;
    try {
      cr = store.ChunkReader.open(data);
    } catch {
      continue;
    }
    for (let e = cr.nextOrNull(); e; e = cr.nextOrNull()) if (!list.includes(e.name)) list.push(e.name);
  }
  return list;
}

export function remoteInterval(v: number | null): number {
  return Math.max(1, sys.clampUsize(v ?? 1, 86400));
}

function real(v: number, scale: number): number {
  return v / Math.max(scale, 1);
}

export function pickStep(interval: number, span: number, cap: number): number {
  const per = Math.floor(Math.min(span + cap - 1, 9223372036854775807) / cap);
  let step = sys.clamp(per, interval, 365 * 86400);
  if (step > 60) step = Math.floor((step + 59) / 60) * 60;
  else step = Math.floor((step + interval - 1) / interval) * interval;
  return step;
}

function fmtTime(t: number): string {
  return sys.fmtLocal(t);
}

function parseSince(arg: string | null, def: string): number {
  const txt = arg ?? def;
  const t = sys.parseTime(txt, sys.now());
  if (t !== null) return t;
  const d = sys.parseDuration(txt);
  if (d === null) {
    sys.eprint(`vitals: bad --since '${txt}' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n`);
    throw new SysError("BadArgs");
  }
  return sys.now() - d;
}

function jsonNum(v: number | null): string {
  if (v === null || !Number.isFinite(v)) return "null";
  return fmtD(v, 3);
}

// ---------------------------------------------------------------- summary

interface Stats {
  name: string;
  unit: string;
  avg: number;
  p5: number;
  p50: number;
  p95: number;
  max: number;
  thr: number | null;
  above: number | null;
}

function computeStats(s: proto.RSeries): Stats | null {
  const vals: number[] = [];
  let sum = 0;
  let n = 0;
  let mx = -Infinity;
  const thr = series.defaultThreshold(s.name);
  let above = 0;
  const nb = s.b.length / 4;
  for (let i = 0; i < nb; i++) {
    const bn = s.b[i * 4]!;
    if (bn <= 0) continue;
    const v = real(s.b[i * 4 + 2]!, s.scale);
    vals.push(v);
    sum += v * bn;
    n += bn;
    mx = Math.max(mx, real(s.b[i * 4 + 3]!, s.scale));
    if (thr !== null && v > thr) above += bn;
  }
  if (vals.length === 0) return null;
  vals.sort((a, b) => a - b);
  const q = (p: number) => vals[zround(p * (vals.length - 1))]!;
  return {
    name: s.name,
    unit: series.unitSuffix(series.unitOf(s.name)),
    avg: sum / n,
    p5: q(0.05),
    p50: q(0.5),
    p95: q(0.95),
    max: mx,
    thr,
    above: thr !== null ? (100 * above) / n : null,
  };
}

function summaryWanted(name: string): boolean {
  return !name.startsWith("c.");
}

interface EnergyStats {
  kwh: number;
  covered_s: number;
  avg_w: number;
  idle_w: number | null;
  method: energy.Method | null;
}

function lookup(f: proto.RFrame, i: number): (name: string) => number | null {
  return (name) => {
    const s = proto.findSeries(f, name);
    if (!s) return null;
    if (s.b[i * 4]! <= 0) return null;
    return real(s.b[i * 4 + 2]!, s.scale);
  };
}

async function computeEnergy(src: Source, start: number, end: number, step: number): Promise<EnergyStats> {
  const inputs = energy.inputs(src.names);
  const es: EnergyStats = { kwh: 0, covered_s: 0, avg_w: 0, idle_w: null, method: null };
  if (inputs.length === 0) return es;
  const f = await src.query(inputs, start, end, step);
  const ws: number[] = [];
  const p = src.params();
  let j = 0;
  for (let i = 0; i < f.nb; i++) {
    let n = 0;
    for (const s of f.series) n = Math.max(n, s.b[i * 4]!);
    if (n <= 0) continue;
    const wl = energy.wall(lookup(f, i), src.names, p);
    if (!wl) continue;
    es.method = wl.method;
    const secs = n * src.interval;
    const covered = Math.min(secs, step);
    j += wl.w * covered;
    es.covered_s += covered;
    ws.push(wl.w);
  }
  es.kwh = j / 3.6e6;
  if (es.covered_s > 0) es.avg_w = j / es.covered_s;
  if (ws.length > 0) {
    ws.sort((a, b) => a - b);
    es.idle_w = ws[zround(0.05 * (ws.length - 1))]!;
  }
  return es;
}

export async function summary(cfg: Config, host: string | null, sinceArg: string | null, asJson: boolean): Promise<void> {
  const src = await Source.open(cfg, host);
  try {
    const now = sys.now();
    const startRaw = parseSince(sinceArg, "7d");
    const span = now - startRaw;
    const step = pickStep(src.interval, span, MAX_BUCKETS);
    const start = startRaw - sys.mod(startRaw, step);
    const stats: Stats[] = [];
    let tier = "";
    let coverage = 0;
    for (const name of src.names) {
      if (!summaryWanted(name)) continue;
      const f = await src.query([name], start, now, step);
      tier = f.tier;
      const s0 = f.series[0]!;
      if (name === "cpu") {
        let n = 0;
        for (let i = 0; i < f.nb; i++) if (s0.b[i * 4]! > 0) n += s0.b[i * 4]!;
        const perBucket = step / src.interval;
        coverage = (100 * n) / (perBucket * f.nb);
      }
      const st = computeStats(s0);
      if (st) stats.push(st);
    }
    const es = await computeEnergy(src, start, now, step);
    const price = src.num("price_per_kwh");
    const cur = src.get("currency") ?? "$";
    const out = new sys.Out();
    if (asJson) {
      out.write(`{"host":${jsonStr(src.label)},"start":${start},"end":${now},"step":${step},"tier":${jsonStr(tier)},"coverage_pct":${jsonNum(coverage)},"series":[`);
      stats.forEach((s, i) => {
        if (i > 0) out.write(",");
        out.write(`{"name":${jsonStr(s.name)},"unit":${jsonStr(s.unit)}`);
        out.write(`,"avg":${jsonNum(s.avg)},"p5":${jsonNum(s.p5)},"p50":${jsonNum(s.p50)},"p95":${jsonNum(s.p95)},"max":${jsonNum(s.max)}`);
        out.write(`,"threshold":${jsonNum(s.thr)},"above_pct":${jsonNum(s.above)}}`);
      });
      out.write(`],"energy":{"kwh":${jsonNum(es.kwh)},"avg_w":${jsonNum(es.avg_w)},"covered_s":${jsonNum(es.covered_s)},"cost":${jsonNum(price !== null ? es.kwh * price : null)}`);
      out.write(`,"currency":${jsonStr(cur)},"idle_w":${jsonNum(es.idle_w)},"idle_kwh_year":${jsonNum(es.idle_w !== null ? es.idle_w * 8.766 : null)}`);
      out.write(`,"idle_cost_year":${jsonNum(es.idle_w !== null && price !== null ? es.idle_w * 8.766 * price : null)},"method":${jsonStr(es.method ?? "none")}}}\n`);
      out.flush();
      return;
    }
    out.write(`${src.label}  ·  ${fmtTime(start)} → ${fmtTime(now)}  ·  coverage ${fmtD(coverage, 1)}%  ·  ${tier} tier, ${step}s buckets\n\n`);
    out.write(`${padL("series", 18)} ${padR("unit", 6)} ${padR("avg", 9)} ${padR("p5", 9)} ${padR("p50", 9)} ${padR("p95", 9)} ${padR("max", 9)}  time above\n`);
    for (const s of stats) {
      const above = s.above !== null ? `${padR(fmtD(s.above, 1), 5)}% >${fmtD(s.thr!)}` : "";
      out.write(`${padL(s.name, 18)} ${padR(s.unit, 6)} ${padR(fmtD(s.avg, 1), 9)} ${padR(fmtD(s.p5, 1), 9)} ${padR(fmtD(s.p50, 1), 9)} ${padR(fmtD(s.p95, 1), 9)} ${padR(fmtD(s.max, 1), 9)}  ${above}\n`);
    }
    out.write("\n");
    if (es.method !== null) {
      out.write(`energy   ${fmtD(es.kwh, 2)} kWh over ${fmtD(es.covered_s / 3600, 1)} h  ·  avg ${fmtD(es.avg_w, 0)} W  ·  ${energy.methodText(es.method)}\n`);
      if (price !== null) out.write(`cost     ${cur}${fmtD(es.kwh * price, 2)} at ${cur}${fmtD(price)}/kWh\n`);
      if (es.idle_w !== null) {
        const w = es.idle_w;
        out.write(`idle     floor (p5) ${fmtD(w, 0)} W  ·  ${fmtD(w * 8.766, 0)} kWh/year`);
        if (price !== null) out.write(`  ·  ${cur}${fmtD(w * 8.766 * price, 0)}/year`);
        out.write("\n");
      }
    } else out.write("energy   no power series recorded\n");
    out.flush();
  } finally {
    src.close();
  }
}

// ---------------------------------------------------------------- jobs

export interface JobRow {
  key: string;
  count: number;
  live: number;
  wall: number;
  res_core_s: number;
  used_core_s: number;
  p95_max: number;
  mem_peak: number;
  res_mem: number;
  vram_peak: number;
  gpu_s: number;
  wh: number;
  last_end: number;
}

function jstr(v: unknown): string {
  return typeof v === "string" ? v : "";
}
function jnum(v: unknown): number {
  return typeof v === "number" ? v : 0;
}

/** Group the daemon's `J` reply into rows. The reply comes from the socket
 * or the network: anything but a JSON object is Corrupt. */
/** Why `vitals jobs` lists nothing: tracking off (info jobs=0), agent-coord
 * not installed (the answer's agent_coord is false), or no jobs. */
export function noJobsNote(text: string, jobsInfo: string | null): string {
  if (jobsInfo === "0") return MSG_OFF;
  try {
    const v = JSON.parse(text) as unknown;
    if (v && typeof v === "object" && (v as Record<string, unknown>).agent_coord === false) return MSG_NO_AGENT_COORD;
  } catch {
    // jobRows already rejected a malformed reply
  }
  return "no agent-coord jobs in this period";
}

export function jobRows(text: string, keyField: string | null): JobRow[] {
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch {
    throw new SysError("Corrupt");
  }
  if (!v || typeof v !== "object" || Array.isArray(v)) throw new SysError("Corrupt");
  const obj = v as Record<string, unknown>;
  const rows: JobRow[] = [];
  for (const part of ["live", "done"]) {
    const arr = obj[part];
    if (!Array.isArray(arr)) continue;
    for (const o of arr) {
      if (!o || typeof o !== "object" || Array.isArray(o)) continue;
      const m = o as Record<string, unknown>;
      const key = keyField !== null ? jstr(m[keyField]) : jstr(m["lease"]);
      let row: JobRow | null = null;
      if (keyField !== null) for (const r of rows) if (r.key === key) row = r;
      if (!row) {
        row = {
          key: keyField === null && jstr(m["label"]).length > 0 ? jstr(m["label"]) : key,
          count: 0, live: 0, wall: 0, res_core_s: 0, used_core_s: 0, p95_max: 0, mem_peak: 0, res_mem: 0, vram_peak: 0, gpu_s: 0, wh: 0, last_end: 0,
        };
        rows.push(row);
      }
      const wall = jnum(m["wall"]);
      row.count++;
      if (part === "live") row.live++;
      row.wall += wall;
      row.res_core_s += jnum(m["res_cores"]) * wall;
      row.used_core_s += jnum(m["cores_avg"]) * wall;
      row.p95_max = Math.max(row.p95_max, jnum(m["cores_p95"]));
      row.mem_peak = Math.max(row.mem_peak, jnum(m["mem_peak"]));
      row.res_mem = Math.max(row.res_mem, jnum(m["res_mem"]));
      row.vram_peak = Math.max(row.vram_peak, jnum(m["vram_peak"]));
      row.gpu_s += jnum(m["gpu_active_s"]);
      row.wh += jnum(m["e_wh"]);
      row.last_end = Math.max(row.last_end, "end" in m ? jnum(m["end"]) : sys.now());
    }
  }
  return rows;
}

function bigOf(t: number): bigint {
  if (!Number.isFinite(t)) throw new SysError("BadRange");
  return BigInt(Math.trunc(t));
}

export async function jobs(cfg: Config, host: string | null, sinceArg: string | null, by: string | null, asJson: boolean): Promise<void> {
  const src = await Source.open(cfg, host);
  try {
    const since = parseSince(sinceArg, "7d");
    const text = await src.jobsJson(since);
    const out = new sys.Out();
    if (asJson && by === null) {
      out.write(text + "\n");
      out.flush();
      return;
    }
    let keyField: string | null = null;
    if (by !== null) {
      if (by === "label" || by === "as" || by === "repo") keyField = by;
      else if (by === "agent" || by === "requester") keyField = "as";
      else {
        sys.eprint("vitals: --by takes label, as (requester) or repo\n");
        throw new SysError("BadArgs");
      }
    }
    const rows = jobRows(text, keyField);
    rows.sort((x, y) => (x.wh > y.wh ? -1 : y.wh > x.wh ? 1 : 0));
    const price = src.num("price_per_kwh");
    const cur = src.get("currency") ?? "$";
    if (asJson) {
      out.write("[");
      rows.forEach((r, i) => {
        if (i > 0) out.write(",");
        out.write(`{"key":${jsonStr(r.key)},"jobs":${r.count},"live":${r.live},"wall_s":${fmtD(r.wall, 0)},"reserved_core_h":${fmtD(r.res_core_s / 3600, 2)},"used_core_h":${fmtD(r.used_core_s / 3600, 2)},"cores_p95_max":${fmtD(r.p95_max, 2)},"mem_peak":${fmtD(r.mem_peak, 0)},"res_mem":${fmtD(r.res_mem, 0)},"vram_peak":${fmtD(r.vram_peak, 0)},"gpu_active_s":${fmtD(r.gpu_s, 0)},"wh":${fmtD(r.wh, 2)},"cost":`);
        out.write(jsonNum(price !== null ? (r.wh / 1000) * price : null));
        out.write("}");
      });
      out.write("]\n");
      out.flush();
      return;
    }
    out.write(`${src.label}  ·  jobs since ${fmtTime(since)}${src.conn === null ? " (finished jobs only)" : ""}\n\n`);
    out.write(`${padL(keyField ?? "job", 30)} ${padR("n", 4)} ${padR("wall", 8)} ${padR("core-h used/res", 13)} ${padR("p95", 5)} ${padR("mem peak/res", 15)} ${padR("vram", 7)} ${padR("gpu-h", 6)} ${padR("energy", 9)} ${padR("cost", 8)}\n`);
    for (const r of rows) {
      const key = r.key.length === 0 ? "(none)" : sys.utf8Prefix(r.key, 30);
      out.write(
        `${padL(key, 30)} ${padR(String(r.count), 4)} ${padR(dur(r.wall), 8)} ${padR(`${fmtD(r.used_core_s / 3600, 1)}/${fmtD(r.res_core_s / 3600, 1)}`, 13)} ${padR(fmtD(r.p95_max, 1), 5)} ${padR(`${bytes(r.mem_peak)}/${r.res_mem > 0 ? bytes(r.res_mem) : "-"}`, 15)} ${padR(r.vram_peak > 0 ? bytes(r.vram_peak) : "-", 7)} ${padR(fmtD(r.gpu_s / 3600, 1), 6)} ${padR(`${fmtD(r.wh, 1)}Wh`, 9)} ${padR(price !== null ? `${cur}${fmtD((r.wh / 1000) * price, 2)}` : "-", 8)}${r.live > 0 ? "  (running)" : ""}\n`,
      );
    }
    if (rows.length === 0) out.write(noJobsNote(text, src.get("jobs")) + "\n");
    out.flush();
  } finally {
    src.close();
  }
}

export function dur(sIn: number): string {
  const sv = sys.satI64(Math.max(sIn, 0));
  // u64 arithmetic on the saturated value
  const s = BigInt(sv >= sys.TWO63 ? "9223372036854775807" : Math.trunc(sv).toString());
  const p2 = (x: bigint) => x.toString().padStart(2, "0");
  if (s < 3600n) return `${s / 60n}m${p2(s % 60n)}s`;
  if (s < 86400n * 2n) return `${s / 3600n}h${p2((s % 3600n) / 60n)}m`;
  return `${s / 86400n}d${p2((s % 86400n) / 3600n)}h`;
}

function bytes(n: number): string {
  return sys.humanBytes(Math.max(n, 0));
}

// ---------------------------------------------------------------- export

export async function exportCsv(cfg: Config, host: string | null, sinceArg: string | null, untilArg: string | null, stepArg: string | null, seriesArg: string | null, withWall: boolean): Promise<void> {
  const src = await Source.open(cfg, host);
  try {
    const startRaw = parseSince(sinceArg, "1d");
    let end = sys.now();
    if (untilArg !== null) {
      const u = sys.parseTime(untilArg, sys.now());
      if (u === null) throw new SysError("BadArgs");
      end = u;
    }
    if (end <= startRaw) throw new SysError("BadArgs");
    if (!sys.saneTime(startRaw) || !sys.saneTime(end)) throw new SysError("BadArgs");
    const span = end - startRaw;
    let step: number;
    if (stepArg !== null) {
      const d = sys.parseDuration(stepArg);
      if (d === null || d < 0 || d > sys.U32_MAX) throw new SysError("BadArgs");
      step = d;
    } else step = pickStep(src.interval, span, 200_000);
    step = Math.max(step, src.interval);
    if (Math.floor(span / step) > 200_000) step = pickStep(src.interval, span, 200_000);
    const start = startRaw - sys.mod(startRaw, step);
    // before the columns are allocated (daemon or not)
    proto.checkQuery(bigOf(start), bigOf(end), step, []);
    const names: string[] = [];
    if (seriesArg !== null) {
      for (const n of seriesArg.split(",")) if (n.length > 0) names.push(n);
    } else for (const n of src.names) if (summaryWanted(n)) names.push(n);
    const nb = Math.floor((end - start + step - 1) / step);
    const cols: Float64Array[] = [];
    for (const n of names) {
      const col = new Float64Array(nb).fill(NaN);
      const f = await src.query([n], start, end, step);
      const s = f.series[0]!;
      const fnb = s.b.length / 4;
      for (let i = 0; i < fnb; i++) if (s.b[i * 4]! > 0 && i < nb) col[i] = real(s.b[i * 4 + 2]!, s.scale);
      cols.push(col);
    }
    let wallCol: Float64Array | null = null;
    if (withWall) {
      const inputs = energy.inputs(src.names);
      if (inputs.length > 0) {
        const f = await src.query(inputs, start, end, step);
        const wc = new Float64Array(nb).fill(NaN);
        for (let i = 0; i < Math.min(nb, f.nb); i++) {
          const w = energy.wall(lookup(f, i), src.names, src.params());
          if (w) wc[i] = w.w;
        }
        wallCol = wc;
      }
    }
    const out = new sys.Out();
    out.write("time,unix");
    for (const n of names) out.write(`,${n}`);
    if (wallCol) out.write(",wall_w");
    out.write("\n");
    const nc = cols.length;
    for (let i = 0; i < nb; i++) {
      let any = false;
      for (let k = 0; k < nc && !any; k++) any = !Number.isNaN(cols[k]![i]!);
      if (!any) continue;
      const t = start + i * step;
      const tm = sys.localTm(t);
      let line = `${sys.pad0(tm.year + 1900, 4)}-${sys.pad0(tm.mon + 1, 2)}-${sys.pad0(tm.mday, 2)}T${sys.pad0(tm.hour, 2)}:${sys.pad0(tm.min, 2)}:${sys.pad0(tm.sec, 2)},${t}`;
      for (let k = 0; k < nc; k++) {
        const v = cols[k]![i]!;
        line += Number.isNaN(v) ? "," : "," + fmtD(v);
      }
      if (wallCol) line += Number.isNaN(wallCol[i]!) ? "," : `,${fmtD(wallCol[i]!, 1)}`;
      out.write(line + "\n");
    }
    out.flush();
  } finally {
    src.close();
  }
}
