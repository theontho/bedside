// Parsers for /proc and /sys text. Mirrors testlangs/zig/src/parse.zig.
// Counters are u64 in the kernel; they are kept as numbers (exact up to 2^53,
// which no tick or byte counter reaches in practice).
import * as sys from "./sys.ts";

const DIGITS15 = /^[0-9]{1,15}$/;
export function parseU64(s: string): number | null {
  // fast path: plain digits below 2^53 (the BigInt parse is the slow, exact one)
  if (DIGITS15.test(s)) return Number(s);
  const v = sys.parseIntZ(s, 0n, 18446744073709551615n);
  return v === null ? null : Number(v);
}
export function parseI64(s: string): number | null {
  const v = sys.parseI64(s.replace(/^[ \n\t]+|[ \n\t]+$/g, ""));
  return v === null ? null : Number(v);
}

/** Round to `digits` significant figures. */
export function sig(v: number, digits: number): number {
  if (!(v > 0)) return 0;
  const mag = Math.floor(Math.log10(v)) + 1;
  const p = Math.pow(10, mag - digits);
  const r = (x: number) => (x < 0 ? -Math.round(-x) : Math.round(x));
  if (p <= 1) return r(v);
  return r(v / p) * p;
}

export function fields(line: string): string[] {
  return line.split(/[ \t]+/).filter((x) => x.length > 0);
}

/** Fields of every line whose first field is `key`, in order. Same result as
 * splitting every line, without allocating for the lines that cannot match. */
function* keyedLines(text: string, key: string): Generator<string[]> {
  for (let at = text.indexOf(key); at >= 0; at = text.indexOf(key, at + 1)) {
    let b = at;
    while (b > 0 && (text[b - 1] === " " || text[b - 1] === "\t")) b--;
    if (b > 0 && text[b - 1] !== "\n") continue;
    const after = text[at + key.length];
    if (after !== undefined && after !== " " && after !== "\t" && after !== "\n") continue;
    let e = text.indexOf("\n", at);
    if (e < 0) e = text.length;
    yield fields(text.slice(b, e));
  }
}

/** user nice system idle iowait irq softirq steal */
export type CpuTicks = number[];

export interface Stat {
  total: CpuTicks;
  ncores: number;
  procs_running: number;
  procs_blocked: number;
  forks: number;
}

export function parseStat(text: string, cores: CpuTicks[], maxCores: number): Stat {
  const st: Stat = { total: [0, 0, 0, 0, 0, 0, 0, 0], ncores: 0, procs_running: 0, procs_blocked: 0, forks: 0 };
  for (const line of text.split("\n")) {
    if (line.startsWith("cpu")) {
      const f = fields(line);
      const name = f[0];
      if (name === undefined) continue;
      const ticks: number[] = [];
      for (let i = 0; i < 8; i++) ticks.push(parseU64(f[i + 1] ?? "0") ?? 0);
      if (name.length === 3) st.total = ticks;
      else if (st.ncores < maxCores) {
        cores[st.ncores] = ticks;
        st.ncores++;
      }
    } else if (line.startsWith("procs_running ")) st.procs_running = parseU64(line.slice(14)) ?? 0;
    else if (line.startsWith("procs_blocked ")) st.procs_blocked = parseU64(line.slice(14)) ?? 0;
    else if (line.startsWith("processes ")) st.forks = parseU64(line.slice(10)) ?? 0;
  }
  return st;
}

export interface CpuSplit {
  busy: number;
  usr: number;
  sys: number;
  iow: number;
  nice: number;
  steal: number;
}

export function cpuSplit(prev: CpuTicks, cur: CpuTicks): CpuSplit | null {
  const d: number[] = [];
  let total = 0;
  for (let i = 0; i < 8; i++) {
    const x = cur[i]! >= prev[i]! ? cur[i]! - prev[i]! : 0;
    d.push(x);
    total += x;
  }
  if (total <= 0) return null;
  const k = 100 / total;
  return {
    busy: (total - d[3]! - d[4]!) * k,
    usr: d[0]! * k,
    sys: (d[2]! + d[5]! + d[6]!) * k,
    iow: d[4]! * k,
    nice: d[1]! * k,
    steal: d[7]! * k,
  };
}

export interface MemInfo {
  total: number;
  free: number;
  available: number;
  buffers: number;
  cached: number;
  sreclaimable: number;
  swap_total: number;
  swap_free: number;
  sunreclaim: number;
  kernel_stack: number;
  page_tables: number;
  percpu: number;
}

export function memWired(m: MemInfo): number {
  return m.sunreclaim + m.kernel_stack + m.page_tables + m.percpu;
}

const MEMKEYS: Record<string, keyof MemInfo> = {
  MemTotal: "total",
  MemFree: "free",
  MemAvailable: "available",
  Buffers: "buffers",
  Cached: "cached",
  SReclaimable: "sreclaimable",
  SwapTotal: "swap_total",
  SwapFree: "swap_free",
  SUnreclaim: "sunreclaim",
  KernelStack: "kernel_stack",
  PageTables: "page_tables",
  Percpu: "percpu",
};

export function parseMeminfo(text: string): MemInfo {
  const m: MemInfo = { total: 0, free: 0, available: 0, buffers: 0, cached: 0, sreclaimable: 0, swap_total: 0, swap_free: 0, sunreclaim: 0, kernel_stack: 0, page_tables: 0, percpu: 0 };
  for (const line of text.split("\n")) {
    const colon = line.indexOf(":");
    if (colon < 0) continue;
    const key = MEMKEYS[line.slice(0, colon)];
    const f = fields(line.slice(colon + 1));
    if (f[0] === undefined) continue;
    const v = parseU64(f[0]);
    if (v === null) continue;
    if (key) m[key] = v;
  }
  return m;
}

export interface VmStat {
  pswpin: number;
  pswpout: number;
  pgmajfault: number;
}

export function parseVmstat(text: string): VmStat {
  const v: VmStat = { pswpin: 0, pswpout: 0, pgmajfault: 0 };
  for (const k of ["pswpin", "pswpout", "pgmajfault"] as const)
    for (const f of keyedLines(text, k)) {
      if (f.length < 2) continue;
      const n = parseU64(f[1]!);
      if (n !== null) v[k] = n;
    }
  return v;
}

export interface Pressure {
  some_us: number | null;
  full_us: number | null;
  some_avg10: number | null;
}

export function parsePressure(text: string): Pressure {
  const p: Pressure = { some_us: null, full_us: null, some_avg10: null };
  for (const line of text.split("\n")) {
    const f = fields(line);
    const kind = f[0];
    if (kind === undefined) continue;
    let total: number | null = null;
    let avg10: number | null = null;
    for (const kv of f.slice(1)) {
      if (kv.startsWith("total=")) total = parseU64(kv.slice(6));
      if (kv.startsWith("avg10=")) avg10 = sys.parseFloatZ(kv.slice(6));
    }
    if (kind === "some") {
      p.some_us = total;
      p.some_avg10 = avg10;
    } else if (kind === "full") p.full_us = total;
  }
  return p;
}

export interface Disk {
  name: string;
  rd_sectors: number;
  wr_sectors: number;
  io_ms: number;
}

export function diskstats(text: string): Disk[] {
  const out: Disk[] = [];
  for (const line of text.split("\n")) {
    const f = fields(line);
    if (f.length < 14) continue;
    out.push({ name: f[2]!, rd_sectors: parseU64(f[5]!) ?? 0, wr_sectors: parseU64(f[9]!) ?? 0, io_ms: parseU64(f[12]!) ?? 0 });
  }
  return out;
}

export interface Net {
  name: string;
  rx: number;
  tx: number;
}

export function netdev(text: string): Net[] {
  const out: Net[] = [];
  for (const line of text.split("\n")) {
    const colon = line.indexOf(":");
    if (colon < 0) continue;
    const name = line.slice(0, colon).replace(/^ +| +$/g, "");
    const f = fields(line.slice(colon + 1));
    if (f.length < 9) continue;
    const cols = f.slice(0, 9).map((x) => parseU64(x) ?? 0);
    out.push({ name, rx: cols[0]!, tx: cols[8]! });
  }
  return out;
}

export interface Arc {
  size: number;
  hits: number;
  misses: number;
}

export function parseArcstats(text: string): Arc {
  const a: Arc = { size: 0, hits: 0, misses: 0 };
  for (const k of ["size", "hits", "misses"] as const)
    for (const f of keyedLines(text, k)) {
      if (f.length < 3) continue;
      const v = parseU64(f[2]!);
      if (v !== null) a[k] = v;
    }
  return a;
}

export function parseMmStat(text: string): [number, number, number] | null {
  const f = fields(text.replace(/\n/g, " "));
  if (f.length < 3) return null;
  const out = f.slice(0, 3).map((x) => parseU64(x));
  if (out.some((x) => x === null)) return null;
  return out as [number, number, number];
}

export function parseLoad(text: string): [number, number, number] | null {
  const f = fields(text.replace(/\n/g, " "));
  if (f.length < 3) return null;
  const out = f.slice(0, 3).map((x) => sys.parseFloatZ(x));
  if (out.some((x) => x === null)) return null;
  return out as [number, number, number];
}

export function parseBtime(text: string): number | null {
  for (const line of text.split("\n")) if (line.startsWith("btime ")) return parseI64(line.slice(6));
  return null;
}

export function parseCpuinfoMhz(text: string): number | null {
  let sum = 0;
  let n = 0;
  for (const line of text.split("\n")) {
    if (!line.startsWith("cpu MHz")) continue;
    const colon = line.indexOf(":");
    if (colon < 0) continue;
    const v = sys.parseFloatZ(line.slice(colon + 1).replace(/^[ \t]+|[ \t]+$/g, ""));
    if (v === null) continue;
    sum += v;
    n++;
  }
  return n > 0 ? sum / n : null;
}

export function coreLabel(label: string): number | null {
  const l = label.replace(/^[ \n]+|[ \n]+$/g, "");
  if (!l.startsWith("Core ")) return null;
  return sys.parseU32(l.slice(5));
}

export interface ApuSplit {
  socket: number | null;
  cpu: number;
  soc: number;
  gfx: number | null;
}

export function parseGpuMetricsV2(b: Uint8Array): ApuSplit | null {
  if (b.length < 64 || b[2] !== 2) return null;
  const rd = (off: number) => b[off]! | (b[off + 1]! << 8);
  const sock = rd(40),
    cpu = rd(42),
    soc = rd(44),
    gfx = rd(46);
  if (cpu === 0xffff || soc === 0xffff) return null;
  const socket = sock > 0 && sock < 1000 ? sock : null;
  const cpuW = cpu / 1000;
  const socW = soc / 1000;
  if (socket !== null && cpuW > socket * 1.5 + 5) return null;
  return { socket, cpu: cpuW, soc: socW, gfx: gfx === 0xffff ? null : gfx / 1000 };
}

export interface CpuStat {
  usage_us: number;
  user_us: number;
  system_us: number;
}

export function parseCpuStat(text: string): CpuStat {
  const c: CpuStat = { usage_us: 0, user_us: 0, system_us: 0 };
  for (const line of text.split("\n")) {
    const f = fields(line);
    if (f.length < 2) continue;
    const v = parseU64(f[1]!);
    if (v === null) continue;
    if (f[0] === "usage_usec") c.usage_us = v;
    else if (f[0] === "user_usec") c.user_us = v;
    else if (f[0] === "system_usec") c.system_us = v;
  }
  return c;
}

const U64MAX = 18446744073709551615;
export function parseIoStat(text: string): [number, number] {
  const out: [number, number] = [0, 0];
  for (const line of text.split("\n")) {
    const f = fields(line);
    for (const kv of f.slice(1)) {
      if (kv.startsWith("rbytes=")) out[0] = Math.min(out[0] + (parseU64(kv.slice(7)) ?? 0), U64MAX);
      if (kv.startsWith("wbytes=")) out[1] = Math.min(out[1] + (parseU64(kv.slice(7)) ?? 0), U64MAX);
    }
  }
  return out;
}

export function cgroupV2Path(text: string): string | null {
  for (const line of text.split("\n")) if (line.startsWith("0::")) return line.slice(3);
  return null;
}

export function wrapDelta(cur: number, prev: number, max: number): number {
  if (cur >= prev) return cur - prev;
  if (max === 0 || prev > max) return 0;
  return Math.min(cur + (max - prev), U64MAX);
}

export interface Topo {
  core: number;
  pkg: number;
}
export function readCpuTopo(root: string, cpu: number): Topo | null {
  const cid = sys.readSmall(`${root}/cpu${cpu}/topology/core_id`);
  if (cid === null) return null;
  const pid = sys.readSmall(`${root}/cpu${cpu}/topology/physical_package_id`) ?? "0";
  return { core: parseU64(cid) ?? 999999, pkg: parseU64(pid) ?? 0 };
}

export function agentKind(comm: string): number | null {
  if (comm === "claude") return 0;
  let dots = 0;
  let ok = comm.length > 0;
  for (const ch of comm) {
    if (ch === ".") dots++;
    else if (ch < "0" || ch > "9") ok = false;
  }
  if (ok && dots === 2) return 0;
  if (comm === "codex") return 1;
  if (comm === "node" || comm.startsWith("node-")) return 2;
  return null;
}

/** "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core" (out: at most `cap` bytes). */
export function cleanCpuName(raw: string, cap: number): string {
  const junk = ["AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics"];
  const rb = Buffer.from(raw, "utf8");
  const tmp: number[] = [];
  let i = 0;
  outer: while (i < rb.length) {
    for (const j of junk) {
      const jb = Buffer.from(j);
      if (rb.subarray(i, i + jb.length).equals(jb)) {
        i += jb.length;
        continue outer;
      }
    }
    if (tmp.length < 256) tmp.push(rb[i]!);
    i++;
  }
  let n = tmp.length;
  if (n === 256) {
    while (n > 0 && (tmp[n - 1]! & 0xc0) === 0x80) n--;
    if (n > 0 && tmp[n - 1]! >= 0xc0) n--;
  }
  const words = Buffer.from(tmp.slice(0, n)).toString("utf8").split(" ").filter((w) => w.length > 0);
  let out = "";
  let o = 0;
  for (let w = 0; w < words.length && w < 4; w++) {
    if (o > 0 && o < cap) {
      out += " ";
      o++;
    }
    const k = sys.utf8Prefix(words[w]!, cap - o);
    out += k;
    o += Buffer.byteLength(k);
  }
  return out;
}
