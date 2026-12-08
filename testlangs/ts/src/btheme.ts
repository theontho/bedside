// Colours and options for the btop-style view, read from the user's btop
// setup (btop.conf names a theme; theme files hold theme[key]="#rrggbb").
// Mirrors testlangs/zig/src/btheme.zig.
import * as fs from "node:fs";
import { Grad } from "./graph.ts";
import { type Ink, rgb, r8, g8, b8 } from "./term.ts";
import * as sys from "./sys.ts";

const INK_KEYS = ["main_bg", "main_fg", "title", "hi_fg", "inactive_fg", "graph_text", "meter_bg", "div_line", "cpu_box", "mem_box", "net_box", "proc_box"] as const;
const GRAD_KEYS = ["temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"] as const;
type InkKey = (typeof INK_KEYS)[number];
type GradKey = (typeof GRAD_KEYS)[number];
export type Theme = Record<InkKey, Ink> & Record<GradKey, Grad>;

function hex(s: string): Ink {
  const v = parseInt(s, 16);
  return rgb(v >> 16, (v >> 8) & 0xff, v & 0xff);
}
function g3(a: string, b: string, c: string): Grad {
  return new Grad(hex(a), hex(b), hex(c));
}

export function defaultTheme(): Theme {
  return {
    main_bg: hex("000000"),
    main_fg: hex("cccccc"),
    title: hex("eeeeee"),
    hi_fg: hex("b54040"),
    inactive_fg: hex("404040"),
    graph_text: hex("606060"),
    meter_bg: hex("404040"),
    div_line: hex("303030"),
    cpu_box: hex("556d59"),
    mem_box: hex("6c6c4b"),
    net_box: hex("5c588d"),
    proc_box: hex("805252"),
    temp: g3("4897d4", "5474e8", "ff40b6"),
    cpu: g3("77ca9b", "cbc06c", "dc4c4c"),
    free: g3("384f21", "b5e685", "dcff85"),
    cached: g3("163350", "74e6fc", "26c5ff"),
    available: g3("4e3f0e", "ffd77a", "ffb814"),
    used: g3("592b26", "d9626d", "ff4769"),
    download: g3("291f75", "4f43a3", "b0a9de"),
    upload: g3("620665", "7d4180", "dcafde"),
    process: g3("80d0a3", "dcd179", "d45454"),
  };
}

export interface Opts {
  background: boolean;
  rounded: boolean;
  single_graph: boolean;
  invert_lower: boolean;
  coretemp: boolean;
  cpu_freq: boolean;
  battery: boolean;
  battery_watts: boolean;
  net_sync: boolean;
  swap_disk: boolean;
  io_stat: boolean;
  uptime: boolean;
  update_ms: number;
}
export function defaultOpts(): Opts {
  return { background: true, rounded: true, single_graph: false, invert_lower: true, coretemp: true, cpu_freq: true, battery: true, battery_watts: true, net_sync: true, swap_disk: true, io_stat: true, uptime: true, update_ms: 2000 };
}

export let cur: Theme = defaultTheme();
export let opts: Opts = defaultOpts();
export let source = "Default";

const trim = (s: string, chars: string) => {
  let a = 0,
    b = s.length;
  while (a < b && chars.includes(s[a]!)) a++;
  while (b > a && chars.includes(s[b - 1]!)) b--;
  return s.slice(a, b);
};

export function parseColor(v: string): Ink | null {
  const t = trim(v, " \t");
  const hexOk = (x: string) => /^[0-9a-fA-F]+$/.test(x);
  if (Buffer.byteLength(t) === 7 && t[0] === "#") {
    const h = t.slice(1);
    if (!hexOk(h)) return null;
    const x = parseInt(h, 16);
    return rgb(x >> 16, (x >> 8) & 0xff, x & 0xff);
  }
  if (Buffer.byteLength(t) === 3 && t[0] === "#") {
    const h = t.slice(1);
    if (!hexOk(h)) return null;
    const x = parseInt(h, 16);
    return rgb(x, x, x);
  }
  const parts = t.split(/[ \t]+/).filter((p) => p.length > 0);
  if (parts.length !== 3) return null;
  const c: number[] = [];
  for (const p of parts) {
    const n = sys.parseIntZ(p, 0n, 255n);
    if (n === null) return null;
    c.push(Number(n));
  }
  return rgb(c[0]!, c[1]!, c[2]!);
}

function avg(a: number, b: number): number {
  return Math.floor((a + b + 1) / 2);
}

export function parseTheme(t: Theme, text: string): void {
  const stops: (Ink | null)[][] = GRAD_KEYS.map(() => [null, null, null]);
  const seen = GRAD_KEYS.map(() => false);
  for (const raw of text.split("\n")) {
    const line = trim(raw, " \t\r");
    if (!line.startsWith("theme[")) continue;
    const close = line.indexOf("]");
    if (close < 0) continue;
    const key = line.slice(6, close);
    const eq = line.indexOf("=", close);
    if (eq < 0) continue;
    const val = trim(line.slice(eq + 1), " \t\"'");
    const col = parseColor(val);
    for (const f of INK_KEYS) if (key === f && col !== null) t[f] = col;
    GRAD_KEYS.forEach((g, gi) => {
      if (!key.startsWith(g) || key.length <= g.length || key[g.length] !== "_") return;
      const part = key.slice(g.length + 1);
      const k = part === "start" ? 0 : part === "mid" ? 1 : part === "end" ? 2 : -1;
      if (k < 0) return;
      stops[gi]![k] = col;
      seen[gi] = true;
    });
  }
  GRAD_KEYS.forEach((f, gi) => {
    const s0 = stops[gi]![0];
    if (!seen[gi] || s0 === null || s0 === undefined) return;
    const e = stops[gi]![2] ?? s0;
    const m = stops[gi]![1] ?? rgb(avg(r8(s0), r8(e)), avg(g8(s0), g8(e)), avg(b8(s0), b8(e)));
    t[f] = new Grad(s0, m, e);
  });
}

export function parseConf(o: Opts, text: string): string | null {
  let theme: string | null = null;
  for (const raw of text.split("\n")) {
    const line = trim(raw, " \t\r");
    if (line.length === 0 || line[0] === "#") continue;
    const eq = line.indexOf("=");
    if (eq < 0) continue;
    const key = trim(line.slice(0, eq), " \t");
    const val = trim(line.slice(eq + 1), " \t\"");
    const yes = val === "true" || val === "True";
    switch (key) {
      case "color_theme":
        theme = val;
        break;
      case "theme_background":
        o.background = yes;
        break;
      case "rounded_corners":
        o.rounded = yes;
        break;
      case "cpu_single_graph":
        o.single_graph = yes;
        break;
      case "cpu_invert_lower":
        o.invert_lower = yes;
        break;
      case "show_coretemp":
        o.coretemp = yes;
        break;
      case "show_cpu_freq":
        o.cpu_freq = yes;
        break;
      case "show_battery":
        o.battery = yes;
        break;
      case "show_battery_watts":
        o.battery_watts = yes;
        break;
      case "net_sync":
        o.net_sync = yes;
        break;
      case "swap_disk":
        o.swap_disk = yes;
        break;
      case "show_io_stat":
        o.io_stat = yes;
        break;
      case "show_uptime":
        o.uptime = yes;
        break;
      case "update_ms": {
        const v = sys.parseU32(val);
        if (v !== null) o.update_ms = v;
        break;
      }
    }
  }
  return theme;
}

function readSmall(path: string, max: number): string | null {
  try {
    const fd = fs.openSync(path, "r");
    try {
      const b = Buffer.alloc(max);
      let n = 0;
      while (n < max) {
        const r = fs.readSync(fd, b, n, max - n, null);
        if (r <= 0) break;
        n += r;
      }
      return b.toString("utf8", 0, n);
    } finally {
      fs.closeSync(fd);
    }
  } catch {
    return null;
  }
}

function configDir(): string | null {
  const x = sys.getenv("XDG_CONFIG_HOME");
  if (x !== undefined && x.length > 0) return `${x}/btop`;
  const home = sys.getenv("HOME");
  return home === undefined ? null : `${home}/.config/btop`;
}

export function load(override: string): void {
  cur = defaultTheme();
  opts = defaultOpts();
  source = "Default";
  const dir = configDir() ?? "";
  let name = "Default";
  if (dir.length > 0) {
    const text = readSmall(`${dir}/btop.conf`, 64 * 1024);
    if (text !== null) {
      const n = parseConf(opts, text);
      if (n !== null) name = sys.utf8Prefix(n, 512);
    }
  }
  if (override.length > 0) name = override;
  const lower = name.toLowerCase();
  if (name.length === 0 || lower === "default" || lower === "tty") return;
  let text: string | null = null;
  if (name.includes("/")) {
    text = readSmall(name, 64 * 1024);
    if (text === null) return;
    source = name;
  } else {
    for (const d of [dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"]) {
      if (d.length === 0) continue;
      const p = `${d}/themes/${name}.theme`;
      text = readSmall(p, 64 * 1024);
      if (text !== null) {
        source = p;
        break;
      }
    }
    if (text === null) return;
  }
  parseTheme(cur, text);
}
