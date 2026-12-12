// ~/.config/vitals-ts/config.toml: a small TOML subset. Mirrors testlangs/zig/src/config.zig.
// vitals-ts keeps its own config, data and socket (like vitals-rs) so it never
// shares state with vitals-zig.
import * as sys from "./sys.ts";
import { defaultTiers, type Tiers } from "./store.ts";

export interface Host {
  name: string;
  addr: string;
}

export interface Plug {
  kind: string;
  url: string;
  channel: number;
  interval: number;
}

export interface Config {
  data_dir: string;
  socket: string;
  interval: number;
  fsync_seconds: number;
  price_per_kwh: number | null;
  currency: string;
  baseline_watts: number;
  psu_efficiency: number;
  tiers: Tiers;
  jobs_retention: number;
  listen: string[];
  hosts: Host[];
  plug: Plug;
  agent_coord_dir: string;
  cgroup_root: string;
  jobs: boolean;
  /** TUI: mouse reporting (clicks, wheel, swipes). Off keeps the terminal's
   * own text selection without holding Shift. */
  mouse: boolean;
  /** [api] proc_args: who gets process command lines: "local" (the Unix
   * socket only; TCP clients get names), "all" or "none" */
  proc_args: string;
  style: string;
  mem_graphs: string;
  btop_theme: string;
  cache_ttl: number;
}

export class BadConfig extends Error {
  constructor() {
    super("BadConfig");
  }
}

export function defaults(): Config {
  return {
    data_dir: "",
    socket: "",
    interval: sys.isMacos ? 2 : 1,
    fsync_seconds: 5,
    price_per_kwh: null,
    currency: "$",
    baseline_watts: 30,
    psu_efficiency: 0.9,
    tiers: defaultTiers(),
    jobs_retention: 180 * 86400,
    listen: [],
    hosts: [],
    plug: { kind: "", url: "", channel: 0, interval: 10 },
    agent_coord_dir: "",
    cgroup_root: "",
    jobs: true,
    mouse: true,
    proc_args: "local",
    style: "btop",
    mem_graphs: "merged",
    btop_theme: "",
    cache_ttl: 900,
  };
}

export const APP = "vitals-ts";

export function homePath(rel: string): string {
  const home = sys.getenv("HOME") ?? (sys.isWindows ? sys.getenv("USERPROFILE") : undefined) ?? (sys.isWindows ? sys.getenv("TEMP") ?? "C:/Temp" : "/tmp");
  return `${home}/${rel}`;
}

function expand(p: string): string {
  return p.startsWith("~/") ? homePath(p.slice(2)) : p;
}

/** Load config from `path` (or the default location); missing file = defaults. */
export function load(path: string | null): Config {
  const cfg = defaults();
  let p = path;
  if (p === null) {
    if (sys.isWindows) {
      const appData = sys.getenv("APPDATA");
      p = appData !== undefined ? `${appData}\\${APP}\\config.toml` : homePath(`.config/${APP}/config.toml`);
    } else {
      const x = sys.getenv("XDG_CONFIG_HOME");
      p = x !== undefined ? `${x}/${APP}/config.toml` : homePath(`.config/${APP}/config.toml`);
    }
  }
  let text = "";
  try {
    text = sys.readFile(p, 1 << 20).toString("utf8");
  } catch (e) {
    if (!(sys.isNotFound(e) && path === null)) throw new Error(sys.errName(e));
  }
  apply(cfg, text);
  if (cfg.data_dir.length === 0) {
    if (sys.isWindows) {
      const localAppData = sys.getenv("LOCALAPPDATA");
      cfg.data_dir = localAppData !== undefined ? `${localAppData}\\${APP}` : homePath(`.local/state/${APP}`);
    } else {
      const x = sys.getenv("XDG_STATE_HOME");
      cfg.data_dir = x !== undefined ? `${x}/${APP}` : homePath(`.local/state/${APP}`);
    }
  }
  if (cfg.socket.length === 0) cfg.socket = defaultSocket(cfg.data_dir);
  if (cfg.agent_coord_dir.length === 0) cfg.agent_coord_dir = homePath(".local/state/agent-coord");
  if (cfg.cgroup_root.length === 0) {
    const uid = process.getuid?.() ?? 0;
    cfg.cgroup_root = `/sys/fs/cgroup/user.slice/user-${uid}.slice/user@${uid}.service`;
  }
  cfg.tiers.raw.interval = cfg.interval;
  return cfg;
}

export function defaultSocket(dataDir: string): string {
  if (sys.isWindows) return `\\\\.\\pipe\\${APP}`;
  const x = sys.getenv("XDG_RUNTIME_DIR");
  if (x !== undefined) return `${x}/${APP}.sock`;
  return `${dataDir}/sock`;
}

function unquote(v: string): string {
  if (v.length >= 2 && (v[0] === '"' || v[0] === "'") && v[v.length - 1] === v[0]) return v.slice(1, -1);
  return v;
}

function stripComment(line: string): string {
  let inStr = "";
  for (let i = 0; i < line.length; i++) {
    const ch = line[i]!;
    if (inStr !== "") {
      if (ch === inStr) inStr = "";
    } else if (ch === '"' || ch === "'") inStr = ch;
    else if (ch === "#") return line.slice(0, i);
  }
  return line;
}

function trimSet(s: string, set: string): string {
  let a = 0,
    b = s.length;
  while (a < b && set.includes(s[a]!)) a++;
  while (b > a && set.includes(s[b - 1]!)) b--;
  return s.slice(a, b);
}

function parseArray(v: string): string[] {
  const inner = trimSet(v, " []");
  const out: string[] = [];
  for (const item of inner.split(",")) {
    if (item.length === 0) continue;
    const t = unquote(trimSet(item, " "));
    if (t.length > 0) out.push(t);
  }
  return out;
}

function duration(v: string): number {
  let d: number;
  const n = sys.parseI64(v);
  if (n !== null) {
    const m = n * 86400n;
    if (m > sys.I64_MAX || m < sys.I64_MIN) throw new BadConfig();
    d = Number(m);
  } else {
    const p = sys.parseDuration(v);
    if (p === null) throw new BadConfig();
    d = p;
  }
  return sys.clamp(d, 0, sys.SANE_TIME);
}

function toU32(v: number, lo: number, hi: number): number {
  if (!(v >= lo)) return lo;
  if (v >= hi) return hi;
  return Math.trunc(v);
}

function num(v: string): number {
  const f = sys.parseFloatZ(v);
  if (f === null) throw new BadConfig();
  return f;
}

export function apply(cfg: Config, text: string): void {
  let section = "";
  const hosts: Host[] = [];
  let lineno = 0;
  for (const raw of text.split("\n")) {
    lineno++;
    const line = trimSet(stripComment(raw), " \t\r");
    if (line.length === 0) continue;
    if (line[0] === "[") {
      section = trimSet(line, " []");
      continue;
    }
    const eq = line.indexOf("=");
    if (eq < 0) {
      sys.eprint(`vitals: config line ${lineno}: expected key = value\n`);
      throw new BadConfig();
    }
    const key = unquote(trimSet(line.slice(0, eq), " \t"));
    const valRaw = trimSet(line.slice(eq + 1), " \t");
    const val = unquote(valRaw);
    if (section === "" || section === "power") {
      if (key === "data_dir" || key === "dir") cfg.data_dir = expand(val);
      else if (key === "interval") cfg.interval = toU32(num(val), 1, 3600);
      else if (key === "fsync_seconds") cfg.fsync_seconds = toU32(num(val), 1, sys.U32_MAX);
      else if (key === "price_per_kwh") cfg.price_per_kwh = num(val);
      else if (key === "currency") cfg.currency = val;
      else if (key === "baseline_watts") cfg.baseline_watts = num(val);
      else if (key === "psu_efficiency") cfg.psu_efficiency = num(val);
      else if (key === "agent_coord_dir") cfg.agent_coord_dir = expand(val);
      else if (key === "cgroup_root") cfg.cgroup_root = val;
      else if (key === "jobs") cfg.jobs = val !== "false";
      else if (key === "style") cfg.style = val;
      else if (key === "mouse") cfg.mouse = val !== "false";
      else if (key === "mem_graphs") cfg.mem_graphs = val;
      else if (key === "btop_theme") cfg.btop_theme = expand(val);
    } else if (section === "retention") {
      const d = duration(val);
      if (key === "raw") cfg.tiers.raw.retention = d;
      else if (key === "1m") cfg.tiers.m1.retention = d;
      else if (key === "15m") cfg.tiers.m15.retention = d;
      else if (key === "jobs") cfg.jobs_retention = d;
    } else if (section === "cache") {
      if (key === "ttl") {
        const d = sys.parseDuration(val);
        if (d === null) throw new BadConfig();
        cfg.cache_ttl = d;
      }
    } else if (section === "api") {
      if (key === "socket") cfg.socket = expand(val);
      else if (key === "listen") cfg.listen = parseArray(valRaw);
      else if (key === "proc_args") cfg.proc_args = val;
    } else if (section === "hosts") {
      hosts.push({ name: key, addr: val });
    } else if (section === "plug" || section === "power.plug") {
      if (key === "type") cfg.plug.kind = val;
      else if (key === "url") cfg.plug.url = val;
      else if (key === "channel") cfg.plug.channel = toU32(num(val), 0, sys.U32_MAX);
      else if (key === "interval") cfg.plug.interval = toU32(num(val), 1, sys.U32_MAX);
    }
  }
  if (hosts.length > 0) cfg.hosts = hosts;
}
