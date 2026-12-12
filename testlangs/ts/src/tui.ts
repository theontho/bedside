// `vitals` TUI: btop-style (default) or classic panels, history zoom and
// scrollback from the daemon's rollups, a jobs view, host switching with a
// per-host cache, a fleet view and a power/cost line. Falls back to sampling
// locally when no daemon runs. Mirrors testlangs/zig/src/tui.zig.
import { Buf, MISSING, Reader } from "./codec.ts";
import * as collect from "./collect.ts";
import type { Config, Host } from "./config.ts";
import * as proto from "./proto.ts";
import { Conn } from "./proto.ts";
import { Registry, Sample } from "./series.ts";
import * as sys from "./sys.ts";
import * as term from "./term.ts";
import { BOLD, C, DIM, PLAIN, type Screen, type Style, fgc } from "./term.ts";
import * as btheme from "./btheme.ts";
import * as btop from "./btop.ts";
import * as fleet from "./fleet.ts";
import { View as JobsView } from "./jobsview.ts";
import * as pbox from "./panels.ts";
import { PowerMean, Scanner } from "./procs.ts";

const HIST = 600;
const BLOCKS = [0x20, 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588];
export const MAX_GPUS = 4;

// ---------------------------------------------------------------- options (set by main)

/** Screenshot privacy: 0 off; 1 hides host names and addresses; 2 also hides
 * hardware and OS identity. */
export let privacy = 0;
let dumpAnsi = false;

export interface TuiOptions {
  dumpAnsi: boolean;
  dumpSpec: string | null;
  dumpZoom: number;
  dumpJobs: boolean;
  styleOverride: string | null;
  privacy: number;
  fleetStart: boolean;
  /** --keys STR: keys applied before a --dump screenshot */
  dumpKeys: string | null;
  /** --scroll N: a --dump screenshot scrolled N card rows (fleet view) or N
   * rows (a host view page taller than the window) */
  dumpScroll: number;
  /** --no-mouse: no mouse reporting */
  noMouse: boolean;
}

// ---------------------------------------------------------------- helpers

export const zround = (x: number) => (x < 0 ? -Math.round(-x) : Math.round(x));
export const sub = (a: number, b: number) => (a > b ? a - b : 0);
const clampF = (v: number, lo: number, hi: number) => (v < lo ? lo : v > hi ? hi : v);

/** `s`, or "" when it would not fit a Zig buffer of `n` bytes (bufPrint fails). */
/** Bytes kept of a status line message: a longer one keeps its first
 * STATUS_MAX - 3 bytes (cut on a character boundary) and "…" (setStatus). */
export const STATUS_MAX = 512;

export function cap(n: number, s: string): string {
  if (s.length * 3 <= n) return s;
  return sys.byteLen(s) <= n ? s : "";
}

export function pctColor(p: number | null): Style {
  if (p === null) return DIM;
  if (p >= 85) return fgc(C.red);
  if (p >= 60) return fgc(C.yellow);
  return fgc(C.green);
}

/** Compact binary size: 7.1G, 512M, 660B ("?" when it would not fit `bufLen`). */
export function human(nIn: number, suffix: string, bufLen = 16): string {
  let n = nIn;
  const units = ["B", "K", "M", "G", "T"];
  for (let i = 0; i < units.length; i++) {
    if (Math.abs(n) < 1000 || i === units.length - 1) {
      let s: string;
      if (i === 0) s = `${sys.fmtD(n, 0)}B${suffix}`;
      else if (Math.abs(n) < 100) s = `${sys.fmtD(n, 1)}${units[i]}${suffix}`;
      else s = `${sys.fmtD(n, 0)}${units[i]}${suffix}`;
      return cap(bufLen, s) || "?";
    }
    n /= 1024;
  }
  return "?";
}

export function wattsStr(w: number): string {
  return cap(16, w < 10 ? `${sys.fmtD(w, 1)}W` : `${sys.fmtD(w, 0)}W`) || "?";
}

/** Columns (code points) of a string. */
export function ulen(s: string): number {
  let n = s.length;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c >= 0xdc00 && c <= 0xdfff) n--;
  }
  return n;
}

/** The first `n` code points of `s`. */
export function ucut(s: string, n: number): string {
  if (s.length <= n) return s;
  let k = 0;
  let i = 0;
  while (i < s.length && k < n) {
    const c = s.charCodeAt(i);
    i += c >= 0xd800 && c <= 0xdbff ? 2 : 1;
    k++;
  }
  return s.slice(0, i);
}

/** The tailnet interface's traffic label: "vpn" at privacy 2, which hides
 * interface names (and so the VPN product). */
export function vpnLabel(): string {
  return privacy >= 2 ? "vpn" : "tailscale";
}

/** `real`, or "prefix N" when privacy is at least `level`. */
export function masked(level: number, prefix: string, n: number, real: string): string {
  if (privacy < level) return real;
  return cap(16, `${prefix}${n}`) || prefix;
}

const pct0 = (v: number) => cap(8, `${sys.fmtD(v, 0)}%`);
const pct3 = (v: number) => cap(16, `${sys.padR(sys.fmtD(v, 0), 3)}%`);

/** Zig std.fmt.parseInt(usize, s, 10), throwing its error names. */
function parseUsizeZ(s: string): number {
  if (s.length === 0) throw new Error("InvalidCharacter");
  let i = 0;
  let neg = false;
  if (s[0] === "+" || s[0] === "-") {
    neg = s[0] === "-";
    i = 1;
    if (s.length === 1) throw new Error("InvalidCharacter");
  }
  const start = i;
  let v = 0n;
  for (; i < s.length; i++) {
    const ch = s[i]!;
    if (ch === "_") {
      if (i === start || i === s.length - 1) throw new Error("InvalidCharacter");
      continue;
    }
    const d = ch.charCodeAt(0) - 48;
    if (d < 0 || d > 9) throw new Error("InvalidCharacter");
    v = neg ? v * 10n - BigInt(d) : v * 10n + BigInt(d);
    if (v < 0n || v > 18446744073709551615n) throw new Error("Overflow");
  }
  return Number(v);
}

// ---------------------------------------------------------------- waking the loop

class Waker {
  private r: (() => void) | null = null;
  private pending = false;
  kick(): void {
    const r = this.r;
    if (r) {
      this.r = null;
      r();
    } else this.pending = true;
  }
  wait(ms: number): Promise<void> {
    if (this.pending) {
      this.pending = false;
      return Promise.resolve();
    }
    return new Promise((res) => {
      const t = setTimeout(
        () => {
          this.r = null;
          res();
        },
        Math.max(0, ms),
      );
      this.r = () => {
        clearTimeout(t);
        res();
      };
    });
  }
}
export const waker = new Waker();

// ---------------------------------------------------------------- data model

export interface Look {
  get(name: string): number | null;
}

export class Hist {
  v = new Float32Array(HIST);
  head = 0;
  len = 0;
  push(x: number | null): void {
    this.v[this.head] = x === null ? NaN : x;
    this.head = (this.head + 1) % HIST;
    this.len = Math.min(this.len + 1, HIST);
  }
  clear(): void {
    this.len = 0;
    this.head = 0;
  }
  at(n: number, i: number): number | null {
    if (n > this.len) {
      const pad = n - this.len;
      if (i < pad) return null;
      return this.at(this.len, i - pad);
    }
    const x = this.v[(this.head + HIST - n + i) % HIST]!;
    return Number.isNaN(x) ? null : x;
  }
  max(n: number): number {
    let m = 0;
    const k = Math.min(n, this.len);
    for (let i = 0; i < k; i++) {
      const x = this.at(k, i);
      if (x !== null && x > m) m = x;
    }
    return m;
  }
  copy(): Hist {
    const h = new Hist();
    h.v.set(this.v);
    h.head = this.head;
    h.len = this.len;
    return h;
  }
}

export class Tracks {
  names: string[] = [];
  hist: Hist[] = [];
  z: Float32Array[] = [];
  map = new Map<string, number>();

  clear(): void {
    this.names = [];
    this.hist = [];
    this.z = [];
    this.map.clear();
  }
  static wanted(name: string): boolean {
    const sw = (p: string) => name.startsWith(p);
    const ew = (p: string) => name.endsWith(p);
    const dig = (i: number) => {
      const c = name.charCodeAt(i);
      return c >= 48 && c <= 57;
    };
    if (sw("c.") && name.length > 2 && dig(2)) return true;
    if (sw("d.") && ew(".u")) return true;
    if (sw("t.c.") || name === "t.cpu") return true;
    if (name.length > 2 && (name[0] === "g" || name[0] === "m") && dig(1) && ew(".t")) return true;
    if (name.length > 2 && (name[0] === "g" || name[0] === "a" || name[0] === "m") && dig(1) && (ew(".mem") || ew(".vram") || ew(".gtt"))) return true;
    return ["mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "zram.mem", "swap.used"].includes(name);
  }
  sync(names: string[]): void {
    for (const name of names) {
      if (!Tracks.wanted(name) || this.map.has(name)) continue;
      this.names.push(name);
      this.hist.push(new Hist());
      this.z.push(new Float32Array(0));
      this.map.set(name, this.names.length - 1);
    }
  }
  push(look: Look): void {
    for (let i = 0; i < this.names.length; i++) this.hist[i]!.push(look.get(this.names[i]!));
  }
  find(name: string): number | null {
    const i = this.map.get(name);
    return i === undefined ? null : i;
  }
}

/** Name -> index for the current series directory. */
export class Dir implements Look {
  names: string[] = [];
  scales: number[] = [];
  vals: number[] = [];
  map = new Map<string, number>();

  reset(n: number): void {
    this.names = new Array<string>(n).fill("");
    this.scales = new Array<number>(n).fill(1);
    this.vals = new Array<number>(n).fill(MISSING);
    this.map = new Map();
  }
  keep(n: number): void {
    this.names.length = n;
    this.scales.length = n;
    this.vals.length = n;
  }
  set(i: number, name: string, scale: number): void {
    this.names[i] = name;
    this.scales[i] = scale === 0 ? 1 : scale;
    this.map.set(name, i);
  }
  get(name: string): number | null {
    const i = this.map.get(name);
    if (i === undefined) return null;
    const v = this.vals[i]!;
    if (v === MISSING) return null;
    return v / this.scales[i]!;
  }
}

/** Info text from the daemon or local collector (key=value lines). */
export class Info {
  text = "";
  lines: string[] = [];
  private kv = new Map<string, string>();

  set(b: Uint8Array): void {
    this.text = sys.zdec(b.length > 8192 ? b.subarray(0, 8192) : b);
    this.lines = this.text.split("\n");
    this.kv = new Map();
    for (const line of this.lines) {
      const eq = line.indexOf("=");
      if (eq < 0) continue;
      const k = line.slice(0, eq);
      if (!this.kv.has(k)) this.kv.set(k, line.slice(eq + 1));
    }
  }
  setStr(s: string): void {
    this.set(sys.utf8(s));
  }
  get(key: string): string | null {
    const v = this.kv.get(key);
    return v === undefined ? null : v;
  }
  num(key: string): number | null {
    const s = this.get(key);
    if (s === null) return null;
    const v = sys.parseFloatZ(s);
    return v !== null && Number.isFinite(v) ? v : null;
  }
  copy(): Info {
    const i = new Info();
    i.text = this.text;
    i.lines = this.lines;
    i.kv = this.kv;
    return i;
  }
}

export interface Derived {
  cpu: number | null;
  gpu: (number | null)[];
  watts: number | null;
  ram: number | null;
  rx: number | null;
  tx: number | null;
}

export interface PowerPart {
  label: string;
  w: number | null;
  limit: number | null;
}
export class Power {
  total: number | null = null;
  label = "";
  parts: PowerPart[] = [];
  note = "";
  add(label: string, w: number | null, limit: number | null): void {
    if (this.parts.length < 8) this.parts.push({ label, w, limit });
  }
}

export type GpuKind = "nvidia" | "amd" | "apple";
export interface GpuDesc {
  prefix: string;
  kind: GpuKind;
  name: string;
}

export function gpusOf(info: Info): GpuDesc[] {
  const out: GpuDesc[] = [];
  for (const line of info.lines) {
    if (!line.startsWith("gpu.")) continue;
    const eq = line.indexOf("=");
    if (eq < 0) continue;
    if (out.length === MAX_GPUS) break;
    if (eq <= 4) continue;
    let pre = line.slice(4, eq);
    if (sys.byteLen(pre) > 8) pre = sys.zdec(sys.utf8(pre).subarray(0, 8));
    out.push({ prefix: pre, kind: pre[0] === "g" ? "nvidia" : pre[0] === "a" ? "amd" : "apple", name: line.slice(eq + 1) });
  }
  return out;
}

/** Power breakdown from a host's info and a value lookup. */
export function powerOf(info: Info, look: Look): Power {
  const p = new Power();
  const sysw = look.get("p.sys");
  if (sysw !== null) {
    p.add("CPU", look.get("p.cpu"), null);
    p.add("GPU", look.get("p.gpu"), null);
    const a = look.get("p.ane");
    if (a !== null && a > 0.05) p.add("ANE", a, null);
    const dr = look.get("p.dram");
    if (dr !== null) p.add("DRAM", dr, null);
    const di = look.get("p.display");
    if (di !== null && di > 0.05) p.add("Display", di, null);
    let known = 0;
    for (const pt of p.parts) known += pt.w ?? 0;
    if (sysw - known > 0.05) p.add("Other", sysw - known, null);
    p.total = sysw;
    p.label = "whole Mac";
    return p;
  }
  const apu = look.get("p.apu");
  if (apu !== null) {
    const gfx = look.get("p.apu.gfx");
    p.add("CPU", look.get("p.apu.cpu"), null);
    if (gfx !== null) {
      p.add("GPU", gfx, null);
      p.add("SoC", look.get("p.apu.soc"), null);
    } else p.add("GPU+SoC", look.get("p.apu.soc"), null);
    p.total = apu;
    p.label = "chip";
    return p;
  }
  const cpuw = look.get("p.cpu");
  if (cpuw !== null) {
    p.add("CPU", cpuw, null);
    p.add("GPU", look.get("p.gpu"), null);
    p.total = cpuw + (look.get("p.gpu") ?? 0) + (look.get("p.ane") ?? 0);
    p.label = "chip";
    return p;
  }
  const pkg = look.get("p.pkg");
  p.add("CPU", pkg, null);
  let gsum = 0;
  let ng = 0;
  for (const g of gpusOf(info)) {
    const w = look.get(`${g.prefix}.pw`);
    const lim = look.get(`${g.prefix}.pl`);
    p.add("GPU", w, lim);
    if (w !== null) {
      gsum += w;
      ng++;
    }
  }
  if (pkg !== null && ng > 0) {
    p.total = pkg + gsum;
    p.label = "CPU+GPU";
  } else if (ng > 0) {
    p.total = gsum;
    p.label = "GPU only";
    p.note = info.get("note.rapl") ?? "CPU power: RAPL is root-only (install vitals-rapl)";
  } else if (pkg !== null) {
    p.total = pkg;
    p.label = "CPU";
  }
  return p;
}

/** Look up bucket i of a query result. */
export class BucketLook implements Look {
  map = new Map<string, proto.RSeries>();
  i = 0;
  constructor(public f: proto.RFrame) {
    for (const s of f.series) if (!this.map.has(s.name)) this.map.set(s.name, s);
  }
  get(name: string): number | null {
    const s = this.map.get(name);
    if (!s) return null;
    if (s.b[this.i * 4] === 0) return null;
    return s.b[this.i * 4 + 2]! / (s.scale === 0 ? 1 : s.scale);
  }
}

/** Decode an 'R' payload, reading names as the Zig TUI shows them. */
export function decodeResultZ(payload: Uint8Array): proto.RFrame {
  const r = new Reader(payload);
  const startBig = r.i64Big();
  const step = r.u32();
  const nb = r.u32();
  const tier = readStr16Z(r);
  const ns = r.u16();
  const series: proto.RSeries[] = [];
  for (let i = 0; i < ns; i++) {
    const name = readStr16Z(r);
    const scale = r.u32();
    if (nb * 16 > r.rest()) throw new Error("Corrupt");
    const bb = new Int32Array(nb * 4);
    for (let k = 0; k < nb * 4; k++) bb[k] = r.i32();
    series.push({ name, scale, b: bb });
  }
  return { start: Number(startBig), startBig, step, nb, tier, series };
}

export function readStr16Z(r: Reader): string {
  return sys.zdec(r.take(r.u16()));
}

/** Directory frame into `dir` (names Zig-decoded). Throws on a short frame. */
export function readDirectory(dir: Dir, p: Uint8Array): void {
  const r = new Reader(p);
  r.u32();
  const n = r.u16();
  dir.reset(n);
  for (let i = 0; i < n; i++) {
    try {
      const name = readStr16Z(r);
      const scale = r.u32();
      dir.set(i, name, scale);
    } catch (e) {
      dir.keep(i);
      throw e;
    }
  }
}

/** Live frame into `dir`; returns its time. */
export function readLive(dir: Dir, p: Uint8Array): number {
  const r = new Reader(p);
  const t = r.i64();
  const n = r.u16();
  for (let i = 0; i < n; i++) {
    const v = r.i32();
    if (i < dir.vals.length) dir.vals[i] = v === proto.NONE ? MISSING : v;
  }
  return t;
}

// ---------------------------------------------------------------- modes and layout

export type StyleKind = "classic" | "btop";
export const MODE_SPAN = [0, 3600, 86400, 7 * 86400, 30 * 86400];
export const MODE_NAME = ["live", "1h", "1d", "1w", "1mo"];

interface LayoutKey {
  w: number;
  h: number;
  host: number;
  np: number;
  ng: number;
  style: number;
}
const keyEq = (a: LayoutKey, b: LayoutKey) => a.w === b.w && a.h === b.h && a.host === b.host && a.np === b.np && a.ng === b.ng && a.style === b.style;

export class Layout {
  valid = false;
  key: LayoutKey = { w: 0, h: 0, host: 0, np: 0, ng: 0, style: 0 };
  gh = 0;
  side = new Array<number>(16).fill(0);

  plan(key: LayoutKey, rows: number, ncol: number, measure: (gh: number, out: number[]) => number, heights: number[]): number {
    if (this.valid && keyEq(this.key, key)) {
      let gh = this.gh;
      for (;;) {
        const np = measure(gh, heights);
        if (np !== key.np) break;
        if (this.body(heights.slice(0, np), ncol) + 2 <= rows) {
          this.gh = gh;
          return np;
        }
        if (gh === 0) break;
        gh -= 1;
      }
    }
    let gh = clampF(Math.floor(rows / 3), 8, 30);
    let np = 0;
    for (;;) {
      np = measure(gh, heights);
      const hs = heights.slice(0, np);
      const b = ncol === 1 ? sum(hs) : twoColHeight(hs);
      if (b + 2 <= rows || gh === 0) break;
      gh -= 1;
    }
    let hl = 0,
      hr = 0;
    for (let i = 0; i < np; i++) {
      const x = heights[i]!;
      if (ncol === 1 || hl <= hr) {
        this.side[i] = 0;
        hl += x;
      } else {
        this.side[i] = 1;
        hr += x;
      }
    }
    this.gh = gh;
    this.key = key;
    this.valid = true;
    return np;
  }
  private body(h: number[], ncol: number): number {
    const t = [0, 0];
    h.forEach((x, i) => (t[ncol === 1 ? 0 : this.side[i]!]! += x));
    return Math.max(t[0]!, t[1]!);
  }
}
function sum(h: number[]): number {
  let t = 0;
  for (const x of h) t += x;
  return t;
}
function twoColHeight(h: number[]): number {
  let hl = 0,
    hr = 0;
  for (const x of h) {
    if (hl <= hr) hl += x;
    else hr += x;
  }
  return Math.max(hl, hr);
}

/** Classic panel writer: a column at x of width w, rows from y. */
class P {
  lines = 0;
  constructor(
    public scr: Screen,
    public x: number,
    public w: number,
    public y: number,
    public dry: boolean,
  ) {}
  clone(): P {
    return new P(this.scr, this.x, this.w, this.y, this.dry);
  }
  row(): number {
    return this.y + this.lines;
  }
  nl(): void {
    this.lines += 1;
  }
  txt(col: number, s: string, st: Style): number {
    if (this.dry || col >= this.w) return ulen(s);
    return this.scr.text(this.x + col, this.row(), s, st, this.w - col);
  }
  rep(col: number, ch: number, n: number, st: Style): void {
    if (this.dry) return;
    for (let i = 0; i < n && col + i < this.w; i++) this.scr.put(this.x + col + i, this.row(), ch, st);
  }
  put(col: number, ch: number, st: Style): void {
    if (this.dry || col >= this.w) return;
    this.scr.put(this.x + col, this.row(), ch, st);
  }
}

/** Zoom buckets as a classic graph source (newest at the end). */
export class ZSrc {
  constructor(public v: Float32Array) {}
  at(n: number, i: number): number | null {
    const len = this.v.length;
    if (n > len) {
      if (i < n - len) return null;
      return this.at(len, i - (n - len));
    }
    const x = this.v[len - n + i]!;
    return Number.isNaN(x) ? null : x;
  }
  max(n: number): number {
    let m = 0;
    const k = Math.min(n, this.v.length);
    for (let i = this.v.length - k; i < this.v.length; i++) {
      const x = this.v[i]!;
      if (!Number.isNaN(x) && x > m) m = x;
    }
    return m;
  }
}

interface GSrc {
  at(n: number, i: number): number | null;
}

function section(p: P, title: string): void {
  let x = p.txt(0, "─ ", DIM);
  x += p.txt(x, title, BOLD);
  x += p.txt(x, " ", PLAIN);
  if (x < p.w) p.rep(x, 0x2500, p.w - x, DIM);
  p.nl();
}

function bar(p: P, col: number, pct: number | null, bw: number): void {
  if (pct === null) {
    p.rep(col, 0xb7, bw, DIM);
    return;
  }
  const n = Math.trunc(zround((clampF(pct, 0, 100) / 100) * bw));
  p.rep(col, 0x2588, n, pctColor(pct));
  p.rep(col + n, 0x2591, bw - n, DIM);
}

function ramStacked(p: P, d: Dir, mt: number, right: string, rw: number, linux: boolean): void {
  const app_ = d.get("mem.app") ?? 0;
  const wired = d.get("mem.wired") ?? 0;
  const compV = d.get("mem.comp") ?? d.get("zram.mem");
  const comp = compV ?? 0;
  const free = d.get("mem.free") ?? 0;
  const rest = Math.max(0, mt - app_ - wired - comp - free);
  const cache = Math.min(d.get("mem.cache") ?? rest, rest);
  const all = [
    { name: linux ? "used" : "app", v: app_, st: fgc(C.yellow) },
    { name: linux ? "kernel" : "wired", v: wired, st: fgc(C.red) },
    { name: linux ? "zram" : "comp", v: comp, st: fgc(C.magenta) },
    { name: "cache", v: cache, st: fgc(C.cyan) },
  ];
  const segs = all.filter((_, i) => !(i === 2 && compV === null));
  const used = app_ + wired + comp;
  const pct = (100 * used) / mt;
  const value = pct3(pct);
  const vw = Math.max(4, ulen(value));
  const need = 4 + 1 + 1 + vw + 1 + rw;
  const bw = p.w > need + 4 ? p.w - need : 4;
  p.txt(0, "RAM", BOLD);
  let x = 5;
  let acc = 0;
  let drawn = 0;
  for (const sg of segs) {
    acc += sg.v;
    const upto = Math.trunc(zround(clampF(acc / mt, 0, 1) * bw));
    if (upto > drawn) {
      p.rep(x + drawn, 0x2588, upto - drawn, sg.st);
      drawn = upto;
    }
  }
  if (bw > drawn) p.rep(x + drawn, 0x2591, bw - drawn, DIM);
  x += bw + 1;
  x += vw - ulen(value);
  x += p.txt(x, value, pctColor(pct));
  x += 1;
  const rl = ulen(right);
  if (rw > rl) x += rw - rl;
  p.txt(x, right, PLAIN);
  p.nl();
  let lx = 4;
  let broke = false;
  for (const sg of segs) {
    const t = `${sg.name} ${human(sg.v * 1048576, "")}`;
    if (sys.byteLen(t) > 32) continue;
    if (lx > 5) lx += 1;
    if (lx + 1 + ulen(t) > p.w) {
      broke = true;
      break;
    }
    lx += p.txt(lx, "■", sg.st);
    lx += p.txt(lx, t, DIM);
    lx += 1;
  }
  if (!broke) {
    const t = cap(32, `free ${human(free * 1048576, "")}`);
    if (lx > 5) lx += 1;
    if (lx + ulen(t) <= p.w) p.txt(lx, t, DIM);
  }
  p.nl();
}

function barLine(p: P, label: string, pct: number | null, right: string, rw: number, valueIn: string | null, lw: number): void {
  const value = valueIn ?? (pct !== null ? pct3(pct) : " n/a");
  const vw = Math.max(4, ulen(value));
  const need = lw + 1 + 1 + vw + 1 + rw;
  const bw = p.w > need + 4 ? p.w - need : 4;
  p.txt(0, label, BOLD);
  let x = lw + 1;
  bar(p, x, pct, bw);
  x += bw + 1;
  x += vw - ulen(value);
  x += p.txt(x, value, pctColor(pct));
  x += 1;
  const rl = ulen(right);
  if (rw > rl) x += rw - rl;
  p.txt(x, right, PLAIN);
  p.nl();
}

function graph(p: P, src: GSrc, h: number, top: number, tint: Style | null): void {
  const w = p.w;
  let r = h;
  while (r > 0) {
    r -= 1;
    if (!p.dry) {
      for (let i = 0; i < w; i++) {
        const v = src.at(w, i);
        let lv = 0;
        if (v !== null) {
          const frac = top > 0 ? Math.max(0, v) / top : 0;
          lv = Math.trunc(zround(Math.min(1, frac) * (h * 8)));
          if (v > 0 && lv === 0) lv = 1;
        }
        const cell = lv > r * 8 ? Math.min(8, lv - r * 8) : 0;
        if (cell > 0) {
          const st = tint ?? (top === 100 ? pctColor(v) : DIM);
          p.put(i, BLOCKS[cell]!, st);
        } else if (r === 0) p.put(i, 0x2581, DIM);
      }
    }
    p.nl();
  }
}

function coreNumbers(p: P, cores: number[], brk: number | null): void {
  let x = 0;
  cores.forEach((v, i) => {
    const t = String(Math.trunc(zround(clampF(v, 0, 100))));
    const sep = brk !== null && brk === i && i > 0;
    const need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + t.length;
    if (x > 0 && x + need > p.w) {
      p.nl();
      x = 0;
    }
    if (x > 0) x += 1;
    if (sep) {
      p.put(x, 0x2502, DIM);
      x += 2;
    }
    x += p.txt(x, t, pctColor(v));
  });
  p.nl();
}

function coreStrip(p: P, cores: number[], h: number, groups: [number, number] | null): void {
  const n = cores.length;
  if (n === 0) return;
  const w = p.w;
  const gap = 2 * n - 1 <= w ? 1 : 0;
  const room = w - (groups !== null ? 1 : 0);
  const cw = clampF(sub(Math.floor((room + gap) / n), gap), 1, 5);
  const perLine = Math.max(1, Math.floor((w + gap) / (cw + gap)));
  let brk: number | null = null;
  if (groups !== null && gap === 1 && n * (cw + gap) + 1 <= w) brk = groups[0];
  for (let start = 0; start < n; start += perLine) {
    const chunk = cores.slice(start, Math.min(n, start + perLine));
    let r = h;
    while (r > 0) {
      r -= 1;
      let x = 0;
      chunk.forEach((v, i) => {
        if (brk !== null && start + i === brk) {
          p.put(x, 0x2502, DIM);
          x += 1;
        }
        let lv = Math.trunc(zround((clampF(v, 0, 100) / 100) * (h * 8)));
        if (v >= 1 && lv === 0) lv = 1;
        const cell = lv > r * 8 ? Math.min(8, lv - r * 8) : 0;
        if (cell > 0) p.rep(x, BLOCKS[cell]!, cw, pctColor(v));
        else if (r === 0) p.rep(x, 0x2581, cw, DIM);
        x += cw;
        if (gap === 1 && i < chunk.length - 1) x += 1;
      });
      p.nl();
    }
    if (cw >= 2) {
      let x = 0;
      chunk.forEach((v, i) => {
        if (brk !== null && start + i === brk) {
          p.put(x, 0x2502, DIM);
          x += 1;
        }
        const pct = Math.trunc(zround(clampF(v, 0, 100)));
        const txt = cw >= 4 ? `${pct}%` : String(Math.min(pct, cw >= 3 ? 100 : 99));
        const pad = sub(cw, txt.length);
        p.txt(x + pad, txt, pctColor(v));
        x += cw;
        if (gap === 1 && i < chunk.length - 1) x += 1;
      });
      p.nl();
    }
  }
}

function rightWidth(w: number): number {
  return clampF(Math.floor(w / 3), 6, 13);
}

export function lastZ(v: Float32Array): number | null {
  for (let i = v.length - 1; i >= 0; i--) if (!Number.isNaN(v[i]!)) return v[i]!;
  return null;
}

// ---------------------------------------------------------------- the app

interface Local {
  reg: Registry;
  col: collect.Collector;
  sample: Sample;
  procs: Scanner;
  /** CPU package power since the last process scan (energy split) */
  procsW: PowerMean;
}

interface HostCache {
  saved: number;
  last_t: number;
  interval_s: number;
  dir: Dir;
  info: Info;
  tracks: Tracks;
  h_cpu: Hist;
  h_gpu: Hist[];
  h_watts: Hist;
  h_ram: Hist;
  h_rx: Hist;
  h_tx: Hist;
  jobs: Uint8Array;
}

const MAX_CACHED = 10;
const ZN = 2048;

class Zoom {
  n = 0;
  cpu = new Float32Array(ZN);
  gpu = [new Float32Array(ZN), new Float32Array(ZN), new Float32Array(ZN), new Float32Array(ZN)];
  watts = new Float32Array(ZN);
  ram = new Float32Array(ZN);
  rx = new Float32Array(ZN);
  tx = new Float32Array(ZN);
  kwh = 0;
  start = 0;
  end = 0;
  tier = "";
}

// ---------------------------------------------------------------- clicks

/** Scrolling that keys, the wheel, swipes and the "more" counts share. */
export type Nav = "up" | "down" | "page_up" | "page_down" | "home" | "end";

/** What a click does. Every target is something on screen with a key
 * equivalent: a key, a host (its number key or tab), or scrolling; `procs`
 * is the process list (the wheel scrolls it; a click does nothing). */
export type Act = { key: number } | { host: number } | { nav: Nav } | { procs: true };

export function actEq(a: Act, b: Act): boolean {
  if ("key" in a) return "key" in b && a.key === b.key;
  if ("host" in a) return "host" in b && a.host === b.host;
  if ("nav" in a) return "nav" in b && a.nav === b.nav;
  return "procs" in b;
}

export interface Hit {
  x: number;
  y: number;
  w: number;
  h: number;
  act: Act;
}

/** The clickable areas of the last frame, in screen cells. A page taller
 * than the window is drawn with `dy` rows scrolled away and `clip_h` rows
 * shown: areas are moved and cut to what is on screen. */
export class Hits {
  static readonly MAX = 320;
  items: Hit[] = [];
  dy = 0;
  clip_h = Number.MAX_SAFE_INTEGER;

  get n(): number {
    return this.items.length;
  }

  clear(): void {
    this.items = [];
    this.dy = 0;
    this.clip_h = Number.MAX_SAFE_INTEGER;
  }

  /** Returns whether any of it is on screen. */
  add(x: number, y: number, w: number, hh: number, act: Act): boolean {
    if (w === 0 || hh === 0 || this.items.length === Hits.MAX) return false;
    const top = Math.max(y, this.dy);
    const bot = Math.min(y + hh, this.dy + this.clip_h);
    if (bot <= top) return false;
    this.items.push({ x, y: top - this.dy, w, h: bot - top, act });
    return true;
  }

  /** The topmost area at (x, y): later areas (tags in a border) are on top
   * of earlier ones (the box). */
  at(x: number, y: number): Act | null {
    for (let i = this.items.length - 1; i >= 0; i--) {
      const t = this.items[i]!;
      if (x >= t.x && x < t.x + t.w && y >= t.y && y < t.y + t.h) return t.act;
    }
    return null;
  }

  has(act: Act): boolean {
    for (const t of this.items) if (actEq(t.act, act)) return true;
    return false;
  }
}

/** A footer hint ("b classic"); with an action it is clickable. `join`: no
 * " · " before it ("+/- zoom" is "+", "/", "-", " zoom"). */
export interface Hint {
  t: string;
  act?: Act | null;
  join?: boolean;
  st?: Style;
}

/** Hints joined by " · " on row y. Hints from `pin` on (scroll counts) are
 * kept in view: when the line is too long they are right-aligned and the
 * others are cut before them. */
export function hintLine(s: Screen, y: number, w: number, segs: Hint[], pin: number, hits: Hits | null): void {
  if (y >= s.h || w === 0) return;
  const sep = " · ";
  let total = 0;
  let pinned = 0;
  let any = false;
  segs.forEach((sg, i) => {
    if (sg.t.length === 0) return;
    total += ulen(sg.t) + (any && !sg.join ? 3 : 0);
    if (i >= pin) pinned += ulen(sg.t) + 3;
    any = true;
  });
  const split = total > w && pinned > 0 && pinned < w;
  let x = 0;
  let first = true;
  // out of room: nothing more before the pinned part (no hint after a gap,
  // no "→" without its "←")
  let full = false;
  for (let i = 0; i < segs.length; i++) {
    const sg = segs[i]!;
    if (sg.t.length === 0) continue;
    if (split && i >= pin && x < w - pinned + 3) {
      // the pinned part starts at its right-aligned place
      x = w - pinned + 3;
      first = true;
      full = false;
    }
    if (full) continue;
    const lim = split && i < pin ? w - pinned : w;
    if (!first && !sg.join) {
      // no separator without some of the hint after it
      if (x + 3 >= lim) {
        full = true;
        continue;
      }
      x += s.text(x, y, sep, DIM, lim - x);
    }
    first = false;
    if (x >= lim) {
      full = true;
      continue;
    }
    const n = s.text(x, y, sg.t, sg.st ?? DIM, lim - x);
    if (sg.act && hits && n === ulen(sg.t)) hits.add(x, y, n, 1, sg.act);
    x += n;
    if (n < ulen(sg.t)) full = true;
  }
}

// ---------------------------------------------------------------- keys and mouse

const KEY_PEND_MAX = 32;
/** bytes per read of the terminal (a burst of wheel reports is ~16 each) */
export const READ_MAX = 1024;
/** lines a wheel step (or a phone swipe's step) scrolls the host view */
const WHEEL_LINES = 3;
/** a lone ESC and the read after it are one sequence within this time */
export const ESC_JOIN_NS = 50e6;

export type MouseEv = "press" | "release" | "drag" | "move" | "wheel_up" | "wheel_down" | "other";

/** A mouse report. Coordinates are 0-based cells; wheel events (and the
 * swipes of phone terminals, which arrive as wheel events) have no release. */
export interface Mouse {
  ev: MouseEv;
  /** 0 left, 1 middle, 2 right (press, release, drag) */
  button: number;
  x: number;
  y: number;
}

/** From the button byte (`cb`, already minus 32 in legacy reports), 1-based
 * coordinates and, for SGR, whether the final was 'm'. */
export function mouseDecode(cb: number, x1: number, y1: number, released: boolean): Mouse {
  const x = sub(x1, 1);
  const y = sub(y1, 1);
  const btn = cb & 3;
  if ((cb & 64) !== 0 && (cb & 128) === 0) {
    const ev: MouseEv = btn === 0 ? "wheel_up" : btn === 1 ? "wheel_down" : "other"; // horizontal wheel
    return { ev, button: 0, x, y };
  }
  if ((cb & 128) !== 0) return { ev: "other", button: 0, x, y }; // buttons 8-11
  if ((cb & 32) !== 0) return { ev: btn === 3 ? "move" : "drag", button: btn, x, y };
  if (released) return { ev: "release", button: btn, x, y };
  // legacy reports say "released" with button 3, not which one
  if (btn === 3) return { ev: "release", button: 0, x, y };
  return { ev: "press", button: btn, x, y };
}

const U32_MAX = 4294967295;

/** Zig std.fmt.parseInt(u32, s, 10) (null on any error). */
function parseU32Z(s: string): number | null {
  try {
    const v = parseUsizeZ(s);
    return v > U32_MAX ? null : v;
  } catch {
    return null;
  }
}

/** "<b;x;y" with final M (press, drag, wheel) or m (release). */
function parseSgrMouse(params: string, final: number): Mouse | null {
  if (params.length < 2 || params[0] !== "<") return null;
  const f = params.slice(1).split(";");
  if (f.length !== 3) return null;
  const v: number[] = [];
  for (const x of f) {
    const n = parseU32Z(x);
    if (n === null) return null;
    v.push(n);
  }
  return mouseDecode(v[0]!, v[1]!, v[2]!, final === 0x6d);
}

export type Key =
  | { t: "byte"; b: number }
  /** ESC [ params final */
  | { t: "csi"; params: string; final: number }
  /** ESC O final (F1-F4, application-mode arrows) */
  | { t: "ss3"; f: number }
  /** a mouse report (SGR ESC [ < b ; x ; y M/m, or legacy ESC [ M b x y) */
  | { t: "mouse"; m: Mouse }
  /** alt+key, a lone ESC, a malformed sequence: skipped */
  | { t: "ignored" }
  /** ESC [ or ESC O whose end is not in this read */
  | { t: "incomplete" };

const isDigit = (c: number) => c >= 0x30 && c <= 0x39;

/** The next key in `b` (non-empty) and its length in bytes. Complete CSI and
 * SS3 sequences are one key, so F2 (ESC O Q) is not ESC, O, Q; mouse reports
 * are one key, so their coordinates are never read as keys. */
export function parseKey(b: Uint8Array): { key: Key; len: number } {
  if (b[0] !== 0x1b) return { key: { t: "byte", b: b[0]! }, len: 1 };
  if (b.length === 1) return { key: { t: "ignored" }, len: 1 };
  switch (b[1]) {
    case 0x5b: {
      // legacy (X10) mouse: ESC [ M and three bytes, each value + 32
      if (b.length >= 3 && b[2] === 0x4d) {
        if (b.length < 6) return { key: { t: "incomplete" }, len: b.length };
        if (b[3]! < 32 || b[4]! <= 32 || b[5]! <= 32) return { key: { t: "ignored" }, len: 6 };
        return { key: { t: "mouse", m: mouseDecode(b[3]! - 32, b[4]! - 32, b[5]! - 32, false) }, len: 6 };
      }
      let i = 2;
      while (i < b.length && b[i]! >= 0x30 && b[i]! <= 0x3f) i++; // parameters
      const pend = i;
      while (i < b.length && b[i]! >= 0x20 && b[i]! <= 0x2f) i++; // intermediates
      if (i === b.length) return { key: { t: "incomplete" }, len: b.length };
      if (b[i]! >= 0x40 && b[i]! <= 0x7e) {
        const params = Buffer.from(b.subarray(2, pend)).toString("latin1");
        if (params.length > 0 && params[0] === "<" && (b[i] === 0x4d || b[i] === 0x6d)) {
          // a malformed report is dropped whole, never typed
          const m = parseSgrMouse(params, b[i]!);
          if (m !== null) return { key: { t: "mouse", m }, len: i + 1 };
          return { key: { t: "ignored" }, len: i + 1 };
        }
        return { key: { t: "csi", params, final: b[i]! }, len: i + 1 };
      }
      return { key: { t: "ignored" }, len: i }; // broken: drop what was read
    }
    case 0x4f: {
      let i = 2;
      while (i < b.length && (isDigit(b[i]!) || b[i] === 0x3b)) i++; // modifiers
      if (i === b.length) return { key: { t: "incomplete" }, len: b.length };
      if (b[i]! >= 0x40 && b[i]! <= 0x7e) return { key: { t: "ss3", f: i === 2 ? b[i]! : 0 }, len: i + 1 };
      return { key: { t: "ignored" }, len: i };
    }
    // ESC ESC [ C (alt+arrow): the second ESC starts the sequence
    case 0x1b:
      return { key: { t: "ignored" }, len: 1 };
  }
  return { key: { t: "ignored" }, len: 2 }; // alt+key
}

/** `WxH` for --dump: at most 900x1000; 0x0 is an empty frame. */
export function parseDumpSize(spec: string): [number, number] | null {
  const x = spec.indexOf("x");
  if (x < 0) return null;
  let w: number, h: number;
  try {
    w = parseUsizeZ(spec.slice(0, x));
    h = parseUsizeZ(spec.slice(x + 1));
  } catch {
    return null;
  }
  if (w > 900 || h > 1000) return null;
  return [w, h];
}

/** Zig std.fmt.parseInt(usize, s, 10), or null. */
export function parseUsizeOrNull(s: string): number | null {
  try {
    return parseUsizeZ(s);
  } catch {
    return null;
  }
}

let quitFlag = false;
/** set on SIGCONT: repaint every cell */
let redrawAll = false;
/** the terminal set up by run (restored on the exit and signal paths) */
let activeTerm: term.Term | null = null;
const QUIT_SIGNALS: readonly NodeJS.Signals[] = sys.isWindows ? ["SIGTERM", "SIGINT"] : ["SIGTERM", "SIGINT", "SIGHUP", "SIGQUIT"];

/** ^Z: give the terminal back (mouse reporting off, main screen, the saved
 * mode), stop as the default action would, and take it again on fg. When
 * the stop is discarded (an orphaned process group) the terminal is taken
 * back at once. */
function suspendTui(): void {
  const t = activeTerm;
  if (t) t.leave();
  process.stdin.pause();
  try {
    // SIGTSTP with its default action: stops here until fg (signals to
    // oneself are delivered before kill returns)
    const own = process.listeners("SIGTSTP");
    for (const l of own) process.off("SIGTSTP", l as () => void);
    process.kill(process.pid, "SIGTSTP");
    for (const l of own) process.on("SIGTSTP", l as () => void);
  } catch {}
  retake();
}

/** fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
 * terminal again if it was given back. */
function retake(): void {
  const t = activeTerm;
  if (t && !t.entered) t.enterTty(!!process.stdout.isTTY);
  process.stdin.resume();
  redrawAll = true;
  waker.kick();
}

/** Leave the TUI's terminal modes (mouse reporting first) from an exit or
 * signal path; nothing when the TUI is not running. */
export function emergencyRestore(): void {
  activeTerm?.leave();
}

export class App {
  scr = new term.Screen();
  t = new term.Term();
  dir = new Dir();
  info = new Info();
  local: Local | null = null;
  conn: Conn | null = null;
  hosts: Host[] = [];
  hostI = 0;
  h_cpu = new Hist();
  h_gpu = [new Hist(), new Hist(), new Hist(), new Hist()];
  h_watts = new Hist();
  h_ram = new Hist();
  h_rx = new Hist();
  h_tx = new Hist();
  mode = 0;
  offset = 0;
  z = new Zoom();
  zDirty = true;
  zLastNs = 0;
  zWidth = 0;
  lastT = 0;
  status = "";
  showJobs = false;
  memSplit = false;
  jobs = new JobsView();
  intervalS = 1;
  frames = 0;
  bytesOut = 0;
  layout = new Layout();
  style: StyleKind = "btop";
  tracks = new Tracks();
  netSync = false;
  narrow = false;
  cache: (HostCache | null)[] = new Array<HostCache | null>(MAX_CACHED).fill(null);
  loaded: number | null = null;
  cacheTtl = 900;
  haveData = false;
  cachedAt = 0;
  connecting = false;
  connectNs = 0;
  reconnectAtNs = 0;
  backoffMs = 0;
  lastFrameNs = 0;
  lastRx = 0;
  tty = false;
  slowPainted = false;
  pendLive: Uint8Array | null = null;
  fleet: fleet.Fleet | null = null;
  showFleet = false;
  /** an escape sequence cut at the end of a read, and when a lone ESC was held */
  keyPend = new Uint8Array(0);
  keyPendNs = 0;
  /** The status line says "reconnected; waiting for data" until a live frame. */
  awaitLive = false;
  /** process and sensors boxes (btop view): answers and key state */
  pv = new pbox.State();
  /** `o`: the process/sensors boxes off where they are on by default (wide,
   * narrow, strip) and on where they are off (medium) */
  panels_flip = false;
  /** clickable areas of the last frame */
  hits = new Hits();
  /** host view page taller than the window: first row shown, the largest
   * first row (0: the page fits), rows shown */
  vscroll = 0;
  vmax = 0;
  vpage = 0;
  /** the tall page is drawn here, then its visible rows are copied */
  vscr = new term.Screen();
  /** the process box has rows on screen this frame */
  procs_on_screen = false;
  /** a left-button press: a click on release if it did not move, a drag
   * (touch scrolling) if it did */
  press: { x: number; y: number; last_y: number; moved: boolean; acc: number; target: Act | null } | null = null;

  constructor(public cfg: Config) {}

  private saveHost(): void {
    const i = this.loaded;
    if (i === null) return;
    this.loaded = null;
    if (i >= MAX_CACHED || this.dir.names.length === 0) return;
    this.cache[i] = {
      saved: sys.now(),
      last_t: this.lastT,
      interval_s: this.intervalS,
      dir: this.dir,
      info: this.info,
      tracks: this.tracks,
      h_cpu: this.h_cpu.copy(),
      h_gpu: this.h_gpu.map((h) => h.copy()),
      h_watts: this.h_watts.copy(),
      h_ram: this.h_ram.copy(),
      h_rx: this.h_rx.copy(),
      h_tx: this.h_tx.copy(),
      jobs: this.jobs.raw,
    };
    this.jobs.raw = new Uint8Array(0);
    this.dir = new Dir();
    this.info = this.info.copy();
    this.tracks = new Tracks();
  }

  private restoreHost(i: number): number | null {
    if (i >= MAX_CACHED) return null;
    const hc = this.cache[i];
    if (!hc) return null;
    if (sys.now() - hc.saved > this.cacheTtl) {
      this.cache[i] = null;
      return null;
    }
    this.dir = hc.dir;
    this.tracks = hc.tracks;
    this.info = hc.info;
    this.lastT = hc.last_t;
    this.intervalS = hc.interval_s;
    this.h_cpu = hc.h_cpu;
    this.h_gpu = hc.h_gpu;
    this.h_watts = hc.h_watts;
    this.h_ram = hc.h_ram;
    this.h_rx = hc.h_rx;
    this.h_tx = hc.h_tx;
    if (hc.jobs.length > 0) this.jobs.restore(hc.jobs, hc.saved);
    this.cache[i] = null;
    return hc.saved;
  }

  setStatus(s: string): void {
    // cut, not dropped: "cannot connect to …" must show for a long address
    this.status = sys.fmtCut(STATUS_MAX, s);
  }

  // ------------------------------------------------------------ connection

  switchState(): number | null {
    this.saveHost();
    this.jobs.reset();
    this.pv.reset();
    const since = this.restoreHost(this.hostI);
    this.cachedAt = since ?? 0;
    if (since === null) {
      this.h_cpu.clear();
      for (const h of this.h_gpu) h.clear();
      this.h_watts.clear();
      this.h_rx.clear();
      this.h_tx.clear();
      this.h_ram.clear();
      this.tracks.clear();
      this.dir.reset(0);
      this.info.setStr("");
      this.lastT = 0;
    }
    this.loaded = this.hostI;
    this.zDirty = true;
    this.haveData = since !== null;
    this.connectNs = sys.monoNs();
    this.slowPainted = false;
    this.status = "";
    return since;
  }

  async connectHost(): Promise<void> {
    this.conn?.close();
    this.conn = null;
    // a retry after a lost or failed connection (the status line says so):
    // keep saying it until data arrives, not a plain "loading…"
    const retry = this.status.length > 0 && this.loaded !== null && this.loaded === this.hostI;
    const since = this.switchState();
    this.connecting = true;
    this.paintNow();
    try {
      const h = this.hosts[this.hostI]!;
      let cn: Conn;
      try {
        cn = await Conn.connect(h.addr);
      } catch {
        const wait = this.scheduleReconnect();
        if (this.hostI === 0) {
          try {
            await this.startLocal();
          } catch {}
          this.setStatus(`no daemon on ${privacy >= 1 ? "this host" : h.addr}: sampling locally, retrying in ${wait}s`);
        } else {
          if (privacy >= 1) this.setStatus(`cannot connect to ${this.hostName()}; retrying in ${wait}s (r now)`);
          else this.setStatus(`cannot connect to ${h.name} (${h.addr}); retrying in ${wait}s (r now)`);
          if (!this.haveData) {
            this.info.setStr("");
            this.dir.reset(0);
          }
        }
        return;
      }
      this.reconnectAtNs = 0;
      this.backoffMs = 0;
      this.lastFrameNs = sys.monoNs();
      this.stopLocal();
      cn.notify = () => waker.kick();
      this.conn = cn;
      this.lastRx = cn.rx;
      const b = new Buf();
      proto.end(b, proto.begin(b, proto.Req.info));
      proto.end(b, proto.begin(b, proto.Req.subscribe));
      try {
        cn.send(b.toBytes());
      } catch {}
      this.status = "";
      this.awaitLive = retry;
      if (retry) this.setStatus(`reconnected; waiting for data from ${this.hostName()}…`);
      this.pendLive = null;
      this.connecting = false;
      this.paintNow();
      await this.prefill(since);
      if (this.pendLive !== null) {
        try {
          this.onLive(this.pendLive);
        } catch {}
        this.pendLive = null;
      }
    } finally {
      this.connecting = false;
    }
  }

  private scheduleReconnect(): number {
    this.backoffMs = this.backoffMs === 0 ? 1000 : Math.min(this.backoffMs * 2, 10_000);
    this.reconnectAtNs = sys.monoNs() + this.backoffMs * 1e6;
    return Math.floor(this.backoffMs / 1000);
  }

  private connLost(why: string): void {
    this.conn?.close();
    this.conn = null;
    const wait = this.scheduleReconnect();
    this.setStatus(`daemon connection ${why}; reconnecting in ${wait}s (r now)`);
  }

  private async startLocal(): Promise<void> {
    if (this.local !== null) return;
    const reg = new Registry();
    const col = await collect.create(reg);
    const l: Local = { reg, col, sample: new Sample(), procs: new Scanner(), procsW: new PowerMean() };
    this.local = l;
    this.intervalS = this.cfg.interval;
    let ib = cap(256, `host=${sys.hostname()}\nsource=local\n`);
    l.sample.reset(reg.count(), sys.now());
    col.sample(l.sample);
    ib += col.info();
    ib += `procs=${l.procs.keysText()}\n`;
    const c = this.cfg;
    if (c.price_per_kwh !== null) ib += cap(256, `price_per_kwh=${sys.fmtD(c.price_per_kwh)}\ncurrency=${c.currency}\n`);
    ib += cap(256, `baseline_watts=${sys.fmtD(c.baseline_watts)}\npsu_efficiency=${sys.fmtD(c.psu_efficiency)}\n`);
    this.info.setStr(ib);
  }

  stopLocal(): void {
    const l = this.local;
    if (!l) return;
    try {
      l.col.close();
    } catch {}
    l.procs.close();
    this.local = null;
  }

  localSample(): void {
    const l = this.local;
    if (!l) return;
    l.sample.reset(l.reg.count(), sys.now());
    try {
      l.col.sample(l.sample);
    } catch {
      return;
    }
    if (this.dir.names.length !== l.reg.count()) {
      this.dir.reset(l.reg.count());
      l.reg.list.forEach((s, i) => this.dir.set(i, s.name, s.scale));
      this.tracks.sync(this.dir.names);
    }
    l.sample.vals.forEach((v, i) => {
      if (i < this.dir.vals.length) this.dir.vals[i] = v;
    });
    this.haveData = true;
    this.lastT = l.sample.t;
    this.pushHist();
    this.localPanels();
  }

  /** Standalone mode: the process and sensors boxes from in-process readers. */
  localPanels(): void {
    const l = this.local;
    if (!l) return;
    if (!this.pv.want_procs && !this.pv.want_sensors) return;
    const cpuW = this.dir.get("p.pkg") ?? this.dir.get("p.apu.cpu");
    if (this.pv.want_procs) l.procsW.add(cpuW);
    this.pv.localRefresh(l.procs, l.procsW, l.col, l.sample, cpuW);
  }

  /** Which boxes the btop layout has for this host. */
  boxOpts(hasPower: boolean): btop.Opts {
    return { has_power: hasPower, procs: pbox.supportsProcs(this.info), sensors: pbox.supportsSensors(this.info), flip: this.panels_flip };
  }

  private async prefill(since: number | null): Promise<void> {
    const cn = this.conn;
    if (!cn) return;
    let info: Uint8Array;
    try {
      info = await this.awaitFrame(cn, proto.Resp.info, 3000);
    } catch {
      return;
    }
    this.info.set(info);
    this.intervalS = sys.clampUsize(this.info.num("interval") ?? 1, 3600);
    if (this.intervalS === 0) this.intervalS = 1;
    if (this.dir.names.length === 0) {
      try {
        const dir = await this.awaitFrame(cn, proto.Resp.directory, 3000);
        this.onDirectory(dir);
      } catch {
        return;
      }
    }
    const names = this.graphNames();
    const now = sys.now();
    const iv = this.intervalS;
    let start = now - HIST * iv;
    if (since !== null) {
      if (now - since < iv) return;
      start = Math.max(start, since);
    }
    const b = new Buf();
    proto.encodeQuery(b, start, now, iv, names);
    try {
      cn.send(b.toBytes());
    } catch {
      return;
    }
    let f: proto.RFrame;
    try {
      const payload = await this.awaitFrame(cn, proto.Resp.result, 5000);
      f = decodeResultZ(payload);
    } catch {
      return;
    }
    const look = new BucketLook(f);
    for (let i = 0; i < f.nb; i++) {
      look.i = i;
      this.pushDerived(this.derive(look));
      this.tracks.push(look);
    }
    this.dir.names.forEach((name, di) => {
      if (this.dir.vals[di] !== MISSING) return;
      const sr = look.map.get(name);
      if (!sr) return;
      for (let k = f.nb - 1; k >= 0; k--) {
        if (sr.b[k * 4] === 0) continue;
        const v = sr.b[k * 4 + 2]! / (sr.scale === 0 ? 1 : sr.scale);
        this.dir.vals[di] = sys.satI64(zround(v * this.dir.scales[di]!));
        this.haveData = true;
        break;
      }
    });
  }

  private async awaitFrame(cn: Conn, want: number, timeoutMs: number): Promise<Uint8Array> {
    for (;;) {
      for (let fr = cn.poll(); fr; fr = cn.poll()) {
        if (fr.ty === want) return fr.payload;
        switch (fr.ty) {
          case proto.Resp.directory:
            try {
              this.onDirectory(fr.payload);
            } catch {}
            break;
          case proto.Resp.info:
            this.info.set(fr.payload);
            break;
          case proto.Resp.jobs:
            this.jobs.onJobs(fr.payload);
            break;
          case proto.Resp.live:
            this.pendLive = fr.payload;
            break;
          case proto.Resp.err:
            throw new Error("ServerError");
        }
      }
      if (cn.closed) throw new Error("Closed");
      if (!(await cn.fill(timeoutMs))) throw new Error("Closed");
    }
  }

  drainFrames(): void {
    const cn = this.conn;
    if (!cn) return;
    for (;;) {
      let fr: proto.Frame | null;
      try {
        fr = cn.poll();
      } catch {
        return;
      }
      if (!fr) return;
      try {
        switch (fr.ty) {
          case proto.Resp.directory:
            this.onDirectory(fr.payload);
            break;
          case proto.Resp.live:
            this.onLive(fr.payload);
            break;
          case proto.Resp.info:
            this.info.set(fr.payload);
            break;
          case proto.Resp.jobs:
            this.jobs.onJobs(fr.payload);
            break;
          case proto.Resp.result:
            this.onResult(fr.payload);
            break;
          case proto.Resp.procs:
            this.pv.onProcs(fr.payload);
            break;
          case proto.Resp.sensors:
            this.pv.onSensors(fr.payload);
            break;
        }
      } catch {}
    }
  }

  private onDirectory(p: Uint8Array): void {
    const r = new Reader(p);
    r.u32();
    const n = r.u16();
    if (n === this.dir.names.length && n > 0) {
      let same = true;
      try {
        for (let i = 0; i < n; i++) {
          const name = readStr16Z(r);
          const scale = r.u32();
          if (name !== this.dir.names[i] || (scale === 0 ? 1 : scale) !== this.dir.scales[i]) {
            same = false;
            break;
          }
        }
      } catch {
        same = false;
      }
      if (same) {
        this.tracks.sync(this.dir.names);
        return;
      }
    }
    readDirectory(this.dir, p);
    this.tracks.sync(this.dir.names);
  }

  onLive(p: Uint8Array): void {
    const t = readLive(this.dir, p);
    this.lastT = t;
    this.haveData = true;
    this.cachedAt = 0;
    if (this.awaitLive) {
      this.awaitLive = false;
      this.status = "";
    }
    this.pushHist();
  }

  private pushHist(): void {
    this.pushDerived(this.derive(this.dir));
    this.tracks.push(this.dir);
  }

  private pushDerived(d: Derived): void {
    this.h_cpu.push(d.cpu);
    for (let i = 0; i < MAX_GPUS; i++) this.h_gpu[i]!.push(d.gpu[i] ?? null);
    this.h_watts.push(d.watts);
    this.h_ram.push(d.ram);
    this.h_rx.push(d.rx);
    this.h_tx.push(d.tx);
  }

  // ------------------------------------------------------------ derivations

  gpus(): GpuDesc[] {
    return gpusOf(this.info);
  }

  ifaceKind(name: string): string {
    return this.info.get(`if.${name}`) ?? "";
  }

  private graphNames(): string[] {
    const buf = ["cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall"];
    for (const name of this.dir.names) {
      if (buf.length + 1 >= 512) break;
      const c1 = name.charCodeAt(1);
      const isGpu = name.length > 2 && (name[0] === "g" || name[0] === "a" || name[0] === "m") && c1 >= 48 && c1 <= 57 && (name.endsWith(".u") || name.endsWith(".pw"));
      const isNet = name.startsWith("n.") && (name.endsWith(".rx") || name.endsWith(".tx"));
      if (isGpu || isNet) buf.push(name);
    }
    for (const name of this.tracks.names) {
      if (buf.length >= 512) break;
      buf.push(name);
    }
    return buf;
  }

  derive(look: Look): Derived {
    const d: Derived = { cpu: look.get("cpu"), gpu: [null, null, null, null], watts: null, ram: null, rx: null, tx: null };
    const u = look.get("mem.used");
    const t = look.get("mem.total");
    if (u !== null && t !== null && t > 0) d.ram = (100 * u) / t;
    this.gpus().forEach((g, i) => (d.gpu[i] = look.get(`${g.prefix}.u`)));
    d.watts = this.power(look).total;
    let rx = 0,
      tx = 0,
      any = false;
    for (const name of this.dir.names) {
      if (!name.startsWith("n.")) continue;
      const isRx = name.endsWith(".rx");
      if ((!isRx && !name.endsWith(".tx")) || name.length < 5) continue;
      const kind = this.ifaceKind(name.slice(2, name.length - 3));
      if (kind !== "ether" && kind !== "wifi") continue;
      const v = look.get(name);
      if (v === null) continue;
      any = true;
      if (isRx) rx += v * 1024;
      else tx += v * 1024;
    }
    if (any) {
      d.rx = rx;
      d.tx = tx;
    }
    return d;
  }

  power(look: Look): Power {
    return powerOf(this.info, look);
  }

  // ------------------------------------------------------------ zoom

  refreshZoom(width: number): void {
    this.zDirty = false;
    this.zLastNs = sys.monoNs();
    this.zWidth = width;
    const cn = this.conn;
    if (!cn) {
      this.z.n = 0;
      this.setStatus("history needs the daemon (vitals daemon)");
      return;
    }
    const span = MODE_SPAN[this.mode]!;
    const end = sys.now() - this.offset;
    const start = end - span;
    const want = this.style === "btop" ? 2 * this.scr.w : width;
    const nb = Math.max(Math.min(want, ZN), 8);
    const step = Math.max(Math.floor(span / nb), 1);
    const b = new Buf();
    proto.encodeQuery(b, start, end, step, this.graphNames());
    try {
      cn.send(b.toBytes());
    } catch {}
  }

  private onResult(payload: Uint8Array): void {
    let f: proto.RFrame;
    try {
      f = decodeResultZ(payload);
    } catch {
      return;
    }
    const n = Math.min(f.nb, ZN);
    const z = this.z;
    z.n = n;
    z.start = f.start;
    const zEnd = f.startBig + BigInt(f.nb) * BigInt(f.step);
    z.end = Number(zEnd > sys.I64_MAX ? sys.I64_MAX : zEnd);
    z.tier = sys.byteLen(f.tier) > 8 ? sys.zdec(sys.utf8(f.tier).subarray(0, 8)) : f.tier;
    let kwh = 0;
    const look = new BucketLook(f);
    for (let i = 0; i < n; i++) {
      look.i = i;
      const d = this.derive(look);
      z.cpu[i] = d.cpu ?? NaN;
      for (let g = 0; g < MAX_GPUS; g++) z.gpu[g]![i] = d.gpu[g] ?? NaN;
      z.watts[i] = d.watts ?? NaN;
      z.rx[i] = d.rx ?? NaN;
      z.tx[i] = d.tx ?? NaN;
      z.ram[i] = d.ram ?? NaN;
      if (d.watts !== null) kwh += (d.watts * f.step) / 3.6e6;
    }
    z.kwh = kwh;
    this.tracks.names.forEach((name, ti) => {
      this.tracks.z[ti] = new Float32Array(0);
      const sr = look.map.get(name);
      if (!sr) return;
      const out = new Float32Array(n);
      for (let i = 0; i < n; i++) out[i] = sr.b[i * 4] === 0 ? NaN : sr.b[i * 4 + 2]! / (sr.scale === 0 ? 1 : sr.scale);
      this.tracks.z[ti] = out;
    });
  }

  zslice(v: Float32Array): Float32Array {
    return v.subarray(0, this.z.n);
  }

  // ------------------------------------------------------------ main loop

  private paintNow(): void {
    if (!this.tty) return;
    const [w, h] = this.t.size();
    if (w !== this.scr.w || h !== this.scr.h) this.scr.resize(w, h);
    this.draw();
    this.bytesOut += this.scr.flush(this.t.fdOut);
  }

  loadingMsg(): string | null {
    if (this.haveData || this.local !== null) return null;
    const host = masked(1, "host ", this.hostI + 1, this.hosts[this.hostI]!.name);
    if (this.connecting) return cap(96, `connecting to ${host}…`) || "connecting…";
    if (this.conn === null) return null;
    if (sub(sys.monoNs(), this.connectNs) > 10e9) return cap(96, `still waiting for data from ${host}…`) || "still waiting…";
    return "loading…";
  }

  async run(): Promise<void> {
    this.t.enter();
    this.tty = true;
    activeTerm = this.t;
    const keyq: Buffer[] = [];
    let stdinGone = false;
    const onData = (d: Buffer) => {
      keyq.push(d);
      waker.kick();
    };
    const onEnd = () => {
      stdinGone = true;
      waker.kick();
    };
    process.stdin.on("data", onData);
    process.stdin.on("end", onEnd);
    process.stdin.on("error", onEnd);
    const onWinch = () => waker.kick();
    const onTerm = () => {
      quitFlag = true;
      waker.kick();
    };
    const onTstp = () => suspendTui();
    const onCont = () => retake();
    const onExit = () => emergencyRestore();
    if (!sys.isWindows) process.on("SIGWINCH", onWinch);
    // TERM, INT, HUP, QUIT quit (the terminal is restored on the way out)
    for (const sg of QUIT_SIGNALS) process.on(sg, onTerm);
    if (!sys.isWindows) {
      process.on("SIGTSTP", onTstp);
      process.on("SIGCONT", onCont);
    }
    process.on("exit", onExit);
    process.stdout.on?.("resize", onWinch);
    try {
      await this.connectHost();
      let nextLocalNs = sys.monoNs() + 300e6;
      let dirty = true;
      let lastAgeS = 0;
      while (!quitFlag) {
        const [w, h] = this.t.size();
        if (w !== this.scr.w || h !== this.scr.h) {
          this.scr.resize(w, h);
          dirty = true;
          if (this.mode !== 0) this.zDirty = true;
        }
        if (this.mode !== 0 && (this.zDirty || sys.monoNs() - this.zLastNs > 30e9)) this.refreshZoom(this.graphWidth());
        if (!this.haveData && this.conn !== null && !this.slowPainted && sub(sys.monoNs(), this.connectNs) > 10e9) {
          this.slowPainted = true;
          dirty = true;
        }
        if ((this.cachedAt !== 0 || this.jobs.cachedAt !== 0 || this.showFleet) && sys.now() !== lastAgeS) {
          lastAgeS = sys.now();
          dirty = true;
        }
        if (redrawAll) {
          // back from ^Z: the terminal was in another state meanwhile
          redrawAll = false;
          this.scr.full = true;
          dirty = true;
        }
        if (dirty) {
          this.draw();
          this.bytesOut += this.scr.flush(this.t.fdOut);
          this.frames++;
          dirty = false;
        }
        // ask for what the frame just drawn shows (the drawing decides
        // which boxes are on screen) before waiting: right after connecting
        // the daemon's cached process scan and sensors then arrive at once
        // instead of after the next live sample, up to a second later
        if (this.showJobs && this.conn !== null) this.jobs.maybeRequest(this.conn);
        if (!this.showJobs && !this.showFleet && this.conn !== null) this.pv.maybeRequest(this.conn, this.info, this.intervalS);
        let timeout = 1000;
        if (this.fleet) timeout = Math.min(timeout, this.fleet.timeoutMs());
        if (this.local !== null) {
          const now = sys.monoNs();
          timeout = nextLocalNs > now ? Math.floor((nextLocalNs - now) / 1e6) + 1 : 0;
        }
        if (this.reconnectAtNs !== 0) {
          const now = sys.monoNs();
          timeout = Math.min(timeout, this.reconnectAtNs > now ? Math.floor((this.reconnectAtNs - now) / 1e6) + 1 : 0);
        }
        if (keyq.length === 0 && !stdinGone) await waker.wait(timeout);
        if (stdinGone && keyq.length === 0) break;
        while (keyq.length > 0) {
          const k = keyq.shift()!;
          for (let i = 0; i < k.length; i += READ_MAX) if (await this.onKeys(k.subarray(i, i + READ_MAX))) dirty = true;
        }
        if (this.fleet) {
          if (this.fleet.handle() && this.showFleet) dirty = true;
          if (this.fleet.tick() && this.showFleet) dirty = true;
        }
        if (this.conn !== null && this.conn.broken) {
          this.connLost("closed");
          dirty = true;
        }
        const cn = this.conn;
        if (cn !== null && (cn.rx !== this.lastRx || cn.closed)) {
          if (cn.rx !== this.lastRx) {
            this.lastRx = cn.rx;
            this.lastFrameNs = sys.monoNs();
            this.drainFrames();
          }
          if (cn.closed && this.conn === cn) this.connLost("closed");
          dirty = true;
        }
        if (this.conn !== null) {
          const quiet = Math.max(3 * this.intervalS * 1e9, 10e9);
          if (sub(sys.monoNs(), this.lastFrameNs) > quiet) {
            this.connLost("went silent");
            dirty = true;
          }
        }
        if (this.reconnectAtNs !== 0 && sys.monoNs() >= this.reconnectAtNs) {
          this.reconnectAtNs = 0;
          await this.connectHost();
          dirty = true;
        }
        if (this.local !== null && sys.monoNs() >= nextLocalNs) {
          this.localSample();
          nextLocalNs = sys.monoNs() + this.intervalS * 1e9;
          dirty = true;
        }
      }
    } finally {
      process.stdin.off("data", onData);
      if (!sys.isWindows) process.off("SIGWINCH", onWinch);
      for (const sg of QUIT_SIGNALS) process.off(sg, onTerm);
      if (!sys.isWindows) {
        process.off("SIGTSTP", onTstp);
        process.off("SIGCONT", onCont);
      }
      process.off("exit", onExit);
      activeTerm = null;
      this.t.leave();
      process.stdin.pause();
    }
  }

  graphWidth(): number {
    const cols = this.scr.w;
    if (cols < 84) return Math.min(cols, 72);
    return Math.floor((cols - 3) / 2);
  }

  /** Returns true when the screen needs a redraw. */
  async onKeys(keysIn: Uint8Array): Promise<boolean> {
    let keys = keysIn;
    // a lone ESC held from a read long ago was typed: drop it, so the next
    // key is not read as alt+key
    if (this.keyPend.length === 1 && sys.monoNs() - this.keyPendNs > ESC_JOIN_NS) this.keyPend = new Uint8Array(0);
    // a sequence cut by the previous read comes first
    if (this.keyPend.length > 0) {
      const n = Math.min(keysIn.length, KEY_PEND_MAX + READ_MAX - this.keyPend.length);
      const j = new Uint8Array(this.keyPend.length + n);
      j.set(this.keyPend, 0);
      j.set(keysIn.subarray(0, n), this.keyPend.length);
      keys = j;
      this.keyPend = new Uint8Array(0);
    }
    let i = 0;
    let changed = false;
    while (i < keys.length) {
      // a read that ends in ESC may have cut a sequence (a burst of wheel
      // reports): keep the ESC for the next read, which joins it if it
      // comes at once (a typed ESC does nothing either way)
      if (keys[i] === 0x1b && i + 1 === keys.length) {
        this.keyPend = new Uint8Array([0x1b]);
        this.keyPendNs = sys.monoNs();
        break;
      }
      const pk = parseKey(keys.subarray(i));
      const key = pk.key;
      if (key.t === "mouse") {
        i += pk.len;
        if (await this.onMouse(key.m)) changed = true;
        continue;
      }
      if (key.t === "incomplete") {
        // wait for the rest (terminals write a sequence at once, so this is
        // a read boundary, not a typed ESC)
        if (pk.len <= KEY_PEND_MAX) this.keyPend = keys.slice(i, i + pk.len);
        break;
      }
      if (key.t === "ignored") {
        i += pk.len;
        continue;
      }
      if (key.t === "csi" || key.t === "ss3") {
        i += pk.len;
        if (await this.onSequence(key)) changed = true;
        continue;
      }
      const k = key.b;
      i += pk.len;
      // ^Z (raw mode reads it as a byte): give the terminal back and stop
      if (k === 0x1a && this.tty) {
        suspendTui();
        changed = true;
        continue;
      }
      // process box sort keys (only those the host offers, only while shown)
      if (this.pv.want_procs && !this.showJobs && !this.showFleet && this.pv.onKey(k, this.info)) {
        changed = true;
        continue;
      }
      const ch = String.fromCharCode(k);
      switch (ch) {
        case "q":
        case "Q":
        case "\x03":
          quitFlag = true;
          break;
        case "\t":
          await this.nextHost();
          break;
        case "+":
        case "=":
        case "z":
          this.zoom(-1);
          break;
        case "-":
        case "_":
        case "Z":
          this.zoom(1);
          break;
        case "h":
          this.scroll(1);
          break;
        case "l":
          this.scroll(-1);
          break;
        case "L":
        case "g":
          this.mode = 0;
          this.offset = 0;
          break;
        case "j":
        case "J":
          this.showJobs = !this.showJobs;
          this.jobs.lastReqNs = 0;
          break;
        case "r":
          this.backoffMs = 0;
          this.reconnectAtNs = 0;
          await this.connectHost();
          break;
        case "b":
        case "B":
          this.style = this.style === "classic" ? "btop" : "classic";
          this.layout.valid = false;
          if (this.mode !== 0) this.zDirty = true;
          break;
        case "s":
        case "S":
          this.netSync = !this.netSync;
          break;
        case "o":
        case "O":
          if (this.style !== "btop" || !this.panelsAvail()) continue;
          this.panels_flip = !this.panels_flip;
          this.pv.scroll = 0;
          break;
        case "f":
        case "F":
          this.toggleFleet();
          break;
        case "p":
        case "P":
          privacy = (privacy + 1) % 3;
          this.layout.valid = false;
          break;
        default:
          if (k >= 0x31 && k <= 0x39) {
            const idx = k - 0x31;
            if (this.showFleet && idx < this.hosts.length) this.toggleFleet();
            if (idx < this.hosts.length && idx !== this.hostI) {
              this.hostI = idx;
              await this.connectHost();
            }
            break;
          }
          continue;
      }
      changed = true;
    }
    return changed;
  }

  /** Arrows, shift-tab, page keys and Home/End; every other complete
   * sequence (F1, F2, modified arrows, ...) is ignored rather than read as
   * its bytes. */
  private async onSequence(key: Key): Promise<boolean> {
    let a: number;
    let params: string;
    if (key.t === "csi") {
      a = key.final;
      params = key.params;
    } else if (key.t === "ss3") {
      a = key.f; // application cursor keys: ESC O C
      params = "";
    } else return false;
    if (params.length === 0) {
      switch (a) {
        case 0x44:
          this.scroll(1);
          break;
        case 0x43:
          this.scroll(-1);
          break;
        case 0x5a:
          if (key.t !== "csi") return false;
          await this.prevHost();
          break;
        case 0x41:
          return this.nav("up", false);
        case 0x42:
          return this.nav("down", false);
        case 0x48:
          return this.nav("home", true);
        case 0x46:
          return this.nav("end", true);
        default:
          return false;
      }
      return true;
    }
    if (key.t !== "csi") return false;
    // shift+arrows and shift+PgUp/PgDn: the page, never the process list
    if (params === "1;2" && (a === 0x41 || a === 0x42)) return this.nav(a === 0x41 ? "up" : "down", true);
    if (a !== 0x7e) return false;
    if (params === "5") return this.nav("page_up", false);
    if (params === "6") return this.nav("page_down", false);
    if (params === "5;2") return this.nav("page_up", true);
    if (params === "6;2") return this.nav("page_down", true);
    if (params === "1" || params === "7") return this.nav("home", true);
    if (params === "4" || params === "8") return this.nav("end", true);
    return false;
  }

  /** Scrolling by keys, wheel, swipe or a "more" count. The fleet view
   * scrolls by card rows. The host view: the process list when its box is on
   * screen (unless `page`), else the page when it is taller than the window;
   * at either end of the list, the page goes on. True when something moved. */
  nav(n: Nav, page: boolean): boolean {
    if (this.showJobs) return false;
    const upish = n === "up" || n === "page_up" || n === "home";
    if (this.showFleet) {
      const f = this.fleet;
      if (!f) return false;
      const g = f.grid;
      if (!g.scrolls()) return false;
      const step = n === "up" || n === "down" ? 1 : n === "page_up" || n === "page_down" ? Math.max(g.vis, 2) - 1 : g.rows;
      const old = f.scroll;
      f.scroll = upish ? sub(f.scroll, step) : Math.min(f.scroll + step, g.maxFirst());
      return f.scroll !== old;
    }
    if (!page && this.pv.want_procs && this.procs_on_screen && n !== "home" && n !== "end") {
      const before = this.pv.scroll;
      const pstep = n === "up" || n === "down" ? 1 : Math.max(this.pv.visible, 2) - 1;
      this.pv.scrollBy(n === "up" || n === "page_up" ? -pstep : pstep);
      if (this.pv.scroll !== before || this.vmax === 0) return true;
    }
    if (this.vmax === 0) return false;
    const step = n === "up" || n === "down" ? 1 : n === "page_up" || n === "page_down" ? Math.max(this.vpage, 2) - 1 : this.vmax;
    const old = this.vscroll;
    this.vscroll = upish ? sub(this.vscroll, step) : Math.min(this.vscroll + step, this.vmax);
    return this.vscroll !== old;
  }

  /** Wheel (and phone swipes, which arrive as wheel events): over the
   * process list it scrolls the list, elsewhere the page or the fleet. A
   * left click acts on release where it was pressed; a press that moves is a
   * drag, which scrolls like a swipe (finger up = down). */
  async onMouse(m: Mouse): Promise<boolean> {
    switch (m.ev) {
      case "wheel_up":
      case "wheel_down": {
        const up = m.ev === "wheel_up";
        if (this.showFleet) return this.nav(up ? "up" : "down", false);
        const over = this.hits.at(m.x, m.y);
        const onProcs = over !== null && "procs" in over;
        let moved = false;
        for (let k = 0; k < WHEEL_LINES; k++) if (this.nav(up ? "up" : "down", !onProcs)) moved = true;
        return moved;
      }
      case "press":
        if (m.button !== 0) return false;
        this.press = { x: m.x, y: m.y, last_y: m.y, moved: false, acc: 0, target: this.hits.at(m.x, m.y) };
        return false;
      case "drag": {
        const p = this.press;
        if (!p || m.button !== 0 || m.y === p.last_y) return false;
        const d = p.last_y - m.y;
        p.last_y = m.y;
        p.moved = true;
        return this.dragBy(d, p);
      }
      case "release": {
        const p = this.press;
        if (!p) return false;
        this.press = null;
        if (p.moved) return false;
        // a click: pressed and released on the same target
        const t = p.target;
        if (t === null) return false;
        const r = this.hits.at(m.x, m.y);
        if (r === null || !actEq(t, r)) return false;
        return this.act(t);
      }
    }
    return false;
  }

  /** Drag scrolling: the fleet by whole card rows, the page or the process
   * list (when the drag started on it) by lines. */
  private dragBy(d: number, p: { acc: number; target: Act | null }): boolean {
    if (this.showFleet) {
      const f = this.fleet;
      if (!f) return false;
      p.acc += d;
      const rh = Math.max(f.grid.rowH(0), 1);
      let moved = false;
      for (; p.acc >= rh; p.acc -= rh) moved = this.nav("down", false) || moved;
      for (; p.acc <= -rh; p.acc += rh) moved = this.nav("up", false) || moved;
      return moved;
    }
    const onProcs = p.target !== null && "procs" in p.target;
    let moved = false;
    for (let k = 0; k < Math.abs(d); k++) moved = this.nav(d > 0 ? "down" : "up", !onProcs) || moved;
    return moved;
  }

  /** A click on a target: the key it stands for, the host, or scrolling. */
  async act(a: Act): Promise<boolean> {
    if ("key" in a) return this.onKeys(new Uint8Array([a.key]));
    if ("host" in a) {
      const idx = a.host;
      if (idx >= this.hosts.length) return false;
      // as its number key does in the fleet view
      if (this.showFleet) this.toggleFleet();
      if (idx !== this.hostI) {
        this.hostI = idx;
        await this.connectHost();
      }
      return true;
    }
    if ("nav" in a) return this.nav(a.nav, true);
    return false;
  }

  /** The host offers process or sensor lists and the btop layout at this
   * size can show them. */
  panelsAvail(): boolean {
    if (!pbox.supportsProcs(this.info) && !pbox.supportsSensors(this.info)) return false;
    return btop.kindOf(this.scr.w, this.scr.h) !== "ticker";
  }

  toggleFleet(): void {
    if (this.showFleet) {
      this.showFleet = false;
      this.fleet?.close();
      this.layout.valid = false;
      return;
    }
    if (this.fleet === null) this.fleet = new fleet.Fleet(this.hosts);
    this.fleet.open();
    this.showFleet = true;
  }

  private async nextHost(): Promise<void> {
    if (this.hosts.length < 2) return;
    this.hostI = (this.hostI + 1) % this.hosts.length;
    await this.connectHost();
  }
  private async prevHost(): Promise<void> {
    if (this.hosts.length < 2) return;
    this.hostI = (this.hostI + this.hosts.length - 1) % this.hosts.length;
    await this.connectHost();
  }

  private zoom(dir: number): void {
    this.mode = clampF(this.mode + dir, 0, MODE_SPAN.length - 1);
    if (this.mode === 0) this.offset = 0;
    this.zDirty = true;
  }

  private scroll(dir: number): void {
    if (this.mode === 0) {
      if (dir > 0) {
        this.mode = 1;
        this.offset = 0;
        this.zDirty = true;
      }
      return;
    }
    const span = MODE_SPAN[this.mode]!;
    // no further back than the longest retention (the 15m tier: 10 years by
    // default): beyond it there is never data
    const t = this.cfg.tiers;
    const oldest = Math.max(t.m15.retention, t.m1.retention, t.raw.retention);
    this.offset = clampF(this.offset + Math.floor(span / 2) * dir, 0, Math.max(oldest, 0));
    this.zDirty = true;
  }

  // ------------------------------------------------------------ drawing

  draw(): void {
    const s = this.scr;
    s.clear();
    this.hits.clear();
    // only the btop host view has a page taller than the window
    this.vmax = 0;
    this.vpage = 0;
    this.procs_on_screen = false;
    // the boxes drawn below ask again: none shown (classic, jobs, fleet,
    // `o`, too small) means no process or sensor requests
    this.pv.want_procs = false;
    this.pv.want_sensors = false;
    const tiny = this.style === "btop" && !this.showJobs ? s.w < 16 || s.h < 2 : s.w < 20 || s.h < 5;
    if (tiny) {
      s.text(0, 0, "vitals: too small", DIM, s.w);
      return;
    }
    if (this.showFleet && this.fleet) return fleet.draw(this.fleet, s, this.status, this.hits);
    if (this.showJobs) {
      this.jobs.price = this.info.num("price_per_kwh");
      this.jobs.currency = this.info.get("currency") ?? "$";
      this.jobs.macos = this.info.get("os") === "macos";
      const lm = this.loadingMsg();
      if (lm !== null && this.connecting) {
        s.text(0, 0, this.hostName(), BOLD, s.w);
        s.text(0, 2, lm, DIM, s.w);
        return;
      }
      // jobs=1: tracked; jobs=0: off in its config
      const jv = this.info.get("jobs");
      this.jobs.off = jv === "0";
      const tracked = this.info.get("host") === null ? null : jv === "1";
      this.jobs.draw(s, this.hostName(), this.conn !== null, tracked);
      // its footer, when drawn, starts with "j back"
      if (s.w >= 6) {
        const at = (s.h - 1) * s.w;
        let ok = true;
        for (let k = 0; k < 6; k++) ok = ok && s.ch[at + k] === "j back".charCodeAt(k);
        if (ok) this.hits.add(0, s.h - 1, 6, 1, { key: 0x6a });
      }
      return;
    }
    if (this.style === "btop" && btop.fits(s.w, s.h)) {
      btop.draw(this);
      return;
    }
    {
      const lm = this.loadingMsg();
      if (lm !== null) {
        s.text(0, 0, this.hostName(), BOLD, s.w);
        s.text(Math.floor(sub(s.w, ulen(lm)) / 2), Math.floor(s.h / 2), lm, DIM, s.w);
        this.footer(s.h - 1, s.w);
        return;
      }
    }
    const cols = s.w;
    const rows = s.h;
    const ncol = cols < 84 ? 1 : 2;
    const colw = ncol === 1 ? Math.min(cols, 72) : Math.floor((cols - 3) / 2);
    this.narrow = ncol === 1;
    const heights = new Array<number>(16).fill(0);
    const measure = (gh: number, out: number[]) => this.panels(new P(s, 0, colw, 0, true), gh, out);
    const key: LayoutKey = { w: cols, h: rows, host: this.hostI, np: measure(0, heights), ng: this.gpus().length, style: 0 };
    const np = this.layout.plan(key, rows, ncol, measure, heights);
    const gh = this.layout.gh;
    const d = this.derive(this.dir);
    this.header(d, ncol === 1 ? colw : cols);
    if (ncol === 1) {
      let y = 1;
      for (let pi = 0; pi < np; pi++) {
        this.panel(pi, new P(s, 0, colw, y, false), gh);
        y += heights[pi]!;
      }
      this.footer(y, colw);
    } else {
      let yl = 1,
        yr = 1;
      for (let pi = 0; pi < np; pi++) {
        if (this.layout.side[pi] === 0) {
          this.panel(pi, new P(s, 0, colw, yl, false), gh);
          yl += heights[pi]!;
        } else {
          this.panel(pi, new P(s, colw + 3, colw, yr, false), gh);
          yr += heights[pi]!;
        }
      }
      const bottom = Math.max(yl, yr);
      for (let y = 1; y < Math.min(bottom, rows); y++) s.put(colw + 1, y, 0x2502, DIM);
      this.footer(bottom, cols);
    }
  }

  cachedLabel(): string {
    if (this.cachedAt === 0) return "";
    return cap(48, ` · cached ${Math.max(0, sys.now() - this.cachedAt)}s ago`);
  }

  hostName(): string {
    return masked(1, "host ", this.hostI + 1, this.info.get("host") ?? this.hosts[this.hostI]!.name);
  }
  cpuModel(): string {
    return privacy >= 2 ? "CPU" : (this.info.get("cpu") ?? "CPU");
  }

  zoomed(): boolean {
    return this.mode !== 0 && this.z.n > 0;
  }

  clockStr(): string {
    const tm = sys.localTm(this.lastT > 0 ? this.lastT : sys.now());
    return `${sys.pad0(tm.hour, 2)}:${sys.pad0(tm.min, 2)}:${sys.pad0(tm.sec, 2)}`;
  }

  private header(d: Derived, w: number): void {
    const s = this.scr;
    const host = this.hostName();
    const clock = this.clockStr();
    const pw = d.watts !== null ? cap(32, `↯${wattsStr(d.watts)}`) : "";
    const used = ulen(host) + clock.length + ulen(pw);
    const gap = w > used ? w - used : 1;
    let x = s.text(0, 0, host, BOLD, w);
    const cl = this.cachedLabel();
    if (cl.length > 0 && x + ulen(cl) + 2 < Math.floor(gap / 2) + x) x += s.text(x, 0, cl, DIM, w - x);
    x += Math.floor(gap / 2);
    x += s.text(x, 0, pw, fgc(C.yellow), w - Math.min(x, w));
    x += gap - Math.floor(gap / 2);
    s.text(x, 0, clock, DIM, w - Math.min(x, w));
  }

  footer(y: number, w: number): void {
    const s = this.scr;
    if (y >= s.h || y < 0) return;
    // a page taller than the window: rows above and below, kept in view
    const up = this.vscroll > 0 ? `▲ ${this.vscroll} rows` : "";
    const down = this.vscroll < this.vmax ? `▼ ${this.vmax - this.vscroll} rows` : "";
    if (this.status.length > 0) {
      const segs: Hint[] = [
        { t: this.status, st: fgc(C.yellow) },
        { t: up, act: { nav: "page_up" } },
        { t: down, act: { nav: "page_down" } },
      ];
      hintLine(s, y, w, segs, 1, this.hits);
      return;
    }
    const m = MODE_NAME[this.mode]!;
    const mode = this.offset > 0 ? cap(32, `${m} -${Math.floor(this.offset / 3600)}h`) || m : m;
    const btop_ = this.style === "btop";
    const segs: Hint[] = [
      { t: "q quits" },
      { t: mode },
      { t: "+", act: { key: 0x2b } },
      { t: "/", join: true },
      { t: "-", act: { key: 0x2d }, join: true },
      { t: " zoom", join: true },
      { t: "←", act: { key: 0x68 } },
      { t: "→", act: { key: 0x6c }, join: true },
      { t: " scroll", join: true },
      { t: btop_ ? "b classic" : "b btop", act: { key: 0x62 } },
      { t: !btop_ ? "" : this.netSync ? "s unsync" : "s sync", act: { key: 0x73 } },
      { t: !(btop_ && this.panelsAvail()) ? "" : this.pv.want_procs || this.pv.want_sensors ? "o hide procs" : "o procs", act: { key: 0x6f } },
      { t: this.hosts.length > 1 ? "tab host" : "", act: { key: 0x09 } },
      { t: "j jobs", act: { key: 0x6a } },
      { t: privacy === 0 ? "p privacy" : privacy === 1 ? "p privacy:names" : "p privacy:all", act: { key: 0x70 } },
      { t: cap(16, `${this.intervalS}s`) },
      { t: up, act: { nav: "page_up" } },
      { t: down, act: { nav: "page_down" } },
    ];
    hintLine(s, y, w, segs, segs.length - 2, this.hits);
  }

  private panels(p0: P, gh: number, heights: number[]): number {
    let n = 0;
    for (let i = 0; i < 2 + MAX_GPUS + 3; i++) {
      const h = this.panel(i, p0, gh);
      if (h === null) continue;
      heights[n] = h;
      n++;
    }
    return n;
  }

  private panel(k: number, p0: P, gh: number): number | null {
    const gd = this.gpus();
    const ng = gd.length;
    const p = p0.clone();
    if (k === 0) this.cpuPanel(p, gh);
    else if (k <= ng) this.gpuPanel(p, gh, gd[k - 1]!, k - 1);
    else if (k === ng + 1) this.powerPanel(p, gh);
    else if (k === ng + 2) this.netPanel(p, gh);
    else if (k === ng + 3) {
      if (!this.diskPanel(p)) return null;
    } else return null;
    return p.lines;
  }

  private cpuPanel(p: P, gh: number): void {
    const d = this.dir;
    section(p, this.cpuModel());
    const rw = rightWidth(p.w);
    const t = d.get("t.cpu");
    const temp = t !== null ? cap(16, `${sys.fmtD(t, 0)}°C`) : "";
    const cpu = this.zoomed() ? lastZ(this.zslice(this.z.cpu)) : d.get("cpu");
    barLine(p, "CPU", cpu, temp, rw, null, 4);
    if (gh > 0) graph(p, this.zoomed() ? new ZSrc(this.zslice(this.z.cpu)) : this.h_cpu, gh, 100, null);
    const cores: number[] = [];
    while (cores.length < 256) {
      const nm = `c.${cores.length}`;
      const v = d.get(nm);
      if (v === null) {
        if (!d.map.has(nm)) break;
        cores.push(0);
        continue;
      }
      cores.push(v);
    }
    const nc = cores.length;
    if (nc > 0) {
      const ch = gh === 0 ? 1 : gh <= 4 ? 2 : 3;
      let groups: [number, number] | null = null;
      const e = this.info.num("cores.e");
      if (e !== null) {
        const ne = sys.clampUsize(e, nc);
        groups = [ne, nc - ne];
      }
      if (this.narrow) coreNumbers(p, cores, groups ? groups[0] : null);
      else coreStrip(p, cores, ch, groups);
      let top = 0,
        hot = 0;
      cores.forEach((v, i) => {
        if (v > cores[top]!) top = i;
        if (v >= 90) hot++;
      });
      let detail = "";
      const ce = d.get("cpu.e"),
        cpp = d.get("cpu.p");
      if (ce !== null && cpp !== null) detail = cap(48, `E ${sys.fmtD(ce, 0)}%  P ${sys.fmtD(cpp, 0)}%  ·  `);
      const line =
        hot > 0
          ? cap(160, `${detail}max c${top} ${sys.fmtD(cores[top]!, 0)}%  ·  ${hot} of ${nc} ≥90%`)
          : cap(160, `${detail}max c${top} ${sys.fmtD(cores[top]!, 0)}%  ·  ${nc} cores`);
      p.txt(0, line, DIM);
      p.nl();
    }
    const mt = d.get("mem.total");
    if (mt !== null) {
      const mu = d.get("mem.used") ?? 0;
      const right = cap(40, `${human(mu * 1048576, "")}/${human(mt * 1048576, "")}`);
      if (d.get("mem.app") !== null && mt > 0) ramStacked(p, d, mt, right, rw, (this.info.get("os") ?? "") === "linux");
      else barLine(p, "RAM", mt > 0 ? (100 * mu) / mt : null, right, rw, null, 4);
      if (gh > 0) {
        const rh = Math.max(1, Math.floor(gh / 2));
        graph(p, this.zoomed() ? new ZSrc(this.zslice(this.z.ram)) : this.h_ram, rh, 100, null);
      }
    }
    const st = d.get("swap.total");
    if (st !== null && st > 0) {
      const su = d.get("swap.used") ?? 0;
      const right = cap(40, `${human(su * 1048576, "")}/${human(st * 1048576, "")}`);
      barLine(p, "SWAP", (100 * su) / st, right, rw, null, 4);
    }
    const pm = d.get("psi.mem");
    if (pm !== null && pm >= 1) {
      p.txt(0, cap(96, `memory pressure ${sys.fmtD(pm, 0)}% stalled  io ${sys.fmtD(d.get("psi.io") ?? 0, 0)}%`), fgc(C.yellow));
      p.nl();
    }
  }

  private gpuPanel(p: P, gh: number, g: GpuDesc, gi: number): void {
    const d = this.dir;
    const pre = g.prefix;
    section(p, privacy >= 2 ? "GPU" : g.name);
    const rw = rightWidth(p.w);
    const tkey = g.kind === "amd" ? "t.agpu" : `${pre}.t`;
    const t = d.get(tkey);
    const temp = t !== null ? cap(16, `${sys.fmtD(t, 0)}°C`) : "";
    const util = this.zoomed() ? lastZ(this.zslice(this.z.gpu[gi]!)) : d.get(`${pre}.u`);
    barLine(p, "GPU", util, temp, rw, null, 4);
    if (gh > 0) graph(p, this.zoomed() ? new ZSrc(this.zslice(this.z.gpu[gi]!)) : this.h_gpu[gi]!, gh, 100, null);
    const mems: [string, string, string][] =
      g.kind === "nvidia"
        ? [["VRAM", "mem", "memt"]]
        : g.kind === "amd"
          ? [
              ["VRAM", "vram", "vramt"],
              ["SHRD", "gtt", "gttt"],
            ]
          : [["GMEM", "mem", "memt"]];
    for (const m of mems) {
      const used = d.get(`${pre}.${m[1]}`);
      if (used === null) continue;
      const total = d.get(`${pre}.${m[2]}`);
      if (total === null || total <= 0) continue;
      const right = cap(40, `${human(used * 1048576, "")}/${human(total * 1048576, "")}`);
      barLine(p, m[0], (100 * used) / total, right, rw, null, 4);
    }
    if (g.kind === "nvidia") {
      const sm = d.get(`${pre}.sm`);
      const thr = d.get(`${pre}.thr`);
      if (sm !== null) {
        const tv = thr !== null ? sys.clampUsize(thr, 4294967295) : 0;
        const why = tv & 0x20 || tv & 0x40 ? "  thermal throttle" : tv & 0x4 ? "  power cap" : "";
        p.txt(0, cap(96, `${sys.fmtD(sm, 0)} MHz${why}`), why.length > 0 ? fgc(C.yellow) : DIM);
        p.nl();
      }
    }
  }

  private powerPanel(p: P, gh: number): void {
    const pw = this.power(this.dir);
    section(p, "Power");
    let x = p.txt(0, "↯ ", fgc(C.yellow));
    if (pw.total !== null) {
      x += p.txt(x, wattsStr(pw.total), BOLD);
      x += p.txt(x, cap(96, ` total · ${pw.label}`), DIM);
    } else x += p.txt(x, "total n/a", DIM);
    let extra = "";
    const b = this.dir.get("batt");
    if (b !== null) {
      const ac = this.dir.get("ac") ?? 0;
      extra = cap(96, `batt ${sys.fmtD(b, 0)}%${ac > 0 ? " AC" : ""}`);
    }
    if (extra.length > 0 && x + 2 + ulen(extra) <= p.w) p.txt(p.w - ulen(extra), extra, DIM);
    p.nl();
    if (gh > 0) {
      if (this.zoomed()) {
        const z = new ZSrc(this.zslice(this.z.watts));
        graph(p, z, Math.max(1, Math.floor(gh / 2)), Math.max(z.max(p.w), 1), fgc(C.yellow));
      } else if (this.h_watts.max(p.w) > 0) {
        let limits = 0;
        for (const pt of pw.parts) limits += pt.limit ?? 0;
        graph(p, this.h_watts, Math.max(1, Math.floor(gh / 2)), Math.max(Math.max(this.h_watts.max(p.w), limits), 1), fgc(C.yellow));
      }
    }
    let ref = pw.total ?? 1;
    let lw = 4;
    for (const pt of pw.parts) {
      ref = Math.max(ref, pt.w ?? 0);
      lw = Math.max(lw, sys.byteLen(pt.label));
    }
    const rw = rightWidth(p.w);
    for (const pt of pw.parts) {
      if (pt.w === null) {
        barLine(p, pt.label, null, "", rw, "n/a", lw);
        continue;
      }
      const w = pt.w;
      const right = pt.limit !== null ? cap(32, `of ${sys.fmtD(pt.limit, 0)}W`) : pw.total !== null ? cap(32, `${sys.fmtD((100 * w) / ref, 0)}% of total`) : "";
      barLine(p, pt.label, (100 * w) / (pt.limit ?? ref), right, rw, wattsStr(w), lw);
    }
    const price = this.info.num("price_per_kwh");
    if (price !== null) {
      const cur = this.info.get("currency") ?? "$";
      if (this.zoomed()) {
        const z = this.z;
        p.txt(0, cap(128, `${MODE_NAME[this.mode]} window: ${sys.fmtD(z.kwh, 2)} kWh = ${cur}${sys.fmtD(z.kwh * price, 2)} (${cur}${sys.fmtD(price, 2)}/kWh)`), DIM);
        p.nl();
      } else if (pw.total !== null) {
        const t = pw.total;
        const wallKnown = pw.label === "whole Mac";
        const base = this.info.num("baseline_watts") ?? 30;
        const eff = this.info.num("psu_efficiency") ?? 0.9;
        const plug = this.dir.get("p.wall");
        const wall = plug !== null ? plug : wallKnown ? t : (t + base) / eff;
        p.txt(
          0,
          cap(
            128,
            `${cur}${sys.fmtD((wall / 1000) * price, 3)}/h · ${cur}${sys.fmtD(((wall * 24) / 1000) * price, 2)}/day at ${plug !== null || wallKnown ? "" : "≈"}${sys.fmtD(wall, 0)}W${plug !== null ? " wall" : wallKnown ? "" : " wall est."}`,
          ),
          DIM,
        );
        p.nl();
      }
    }
    if (pw.note.length > 0) {
      p.txt(0, pw.note, DIM);
      p.nl();
    }
  }

  private diskPanel(p: P): boolean {
    const d = this.dir;
    if (!d.names.some((n) => n.startsWith("d.") || n.startsWith("fs."))) return false;
    section(p, "Disk");
    const rw = rightWidth(p.w);
    let lw = 4;
    for (const name of d.names) if (name.startsWith("d.") && name.endsWith(".u")) lw = Math.max(lw, Math.min(sub(ulen(name), 4), 10));
    let diskI = 0;
    for (const name of d.names) {
      if (!name.startsWith("d.") || !name.endsWith(".u") || sys.byteLen(name) < 4) continue;
      const dn = name.slice(2, name.length - 2);
      const r = d.get(`d.${dn}.r`) ?? 0;
      const w = d.get(`d.${dn}.w`) ?? 0;
      const u = d.get(name);
      const right = cap(48, `▼${human(r * 1024, "")} ▲${human(w * 1024, "")}`);
      diskI++;
      const shown = masked(2, "disk", diskI, dn);
      barLine(p, ucut(shown, lw), u, right, Math.max(rw, ulen(right)), null, lw);
    }
    let volI = 0;
    for (const name of d.names) {
      if (!name.startsWith("fs.") || !name.endsWith(".size") || sys.byteLen(name) < 8) continue;
      const lbl = name.slice(3, name.length - 5);
      const size = d.get(name);
      if (size === null) continue;
      const used = d.get(`fs.${lbl}.used`);
      if (used === null) continue;
      const right = cap(40, `${human(used * 1048576, "")}/${human(size * 1048576, "")}`);
      volI++;
      const vl = masked(2, "vol", volI, lbl);
      barLine(p, ucut(vl, lw), size > 0 ? (100 * used) / size : null, right, Math.max(rw, ulen(right)), null, lw);
    }
    return true;
  }

  private netPanel(p: P, gh: number): void {
    section(p, "Network");
    const d = this.derive(this.dir);
    const half = Math.floor(p.w / 2);
    let x = p.txt(0, "▼ ", fgc(C.cyan));
    p.txt(x, human(d.rx ?? 0, "/s", 24), BOLD);
    x = half;
    x += p.txt(x, "▲ ", fgc(C.magenta));
    p.txt(x, human(d.tx ?? 0, "/s", 24), BOLD);
    p.nl();
    const nh = gh > 0 ? Math.max(1, Math.floor(gh / 2)) : 1;
    let top = 1;
    if (this.zoomed()) {
      const zr = new ZSrc(this.zslice(this.z.rx));
      const zt = new ZSrc(this.zslice(this.z.tx));
      top = Math.max(1, Math.max(zr.max(p.w), zt.max(p.w)));
      graph(p, zr, nh, top, fgc(C.cyan));
      graph(p, zt, nh, top, fgc(C.magenta));
    } else {
      top = Math.max(1, Math.max(this.h_rx.max(p.w), this.h_tx.max(p.w)));
      graph(p, this.h_rx, nh, top, fgc(C.cyan));
      graph(p, this.h_tx, nh, top, fgc(C.magenta));
    }
    let line = cap(96, `peak ${human(top, "/s", 24)}`);
    let tsRx: number | null = null;
    let tsTx: number | null = null;
    for (const name of this.dir.names) {
      if (!name.startsWith("n.") || name.length < 6) continue;
      if (this.ifaceKind(name.slice(2, name.length - 3)) !== "tailscale") continue;
      if (name.endsWith(".rx")) tsRx = (tsRx ?? 0) + (this.dir.get(name) ?? 0) * 1024;
      if (name.endsWith(".tx")) tsTx = (tsTx ?? 0) + (this.dir.get(name) ?? 0) * 1024;
    }
    if (tsRx !== null || tsTx !== null) line = cap(128, `${line}  ·  ${vpnLabel()} ▼${human(tsRx ?? 0, "/s", 24)} ▲${human(tsTx ?? 0, "/s", 24)}`) || line;
    if (this.zoomed()) {
      line = cap(160, `${line}  ·  ${sys.fmtLocal(this.z.start).slice(5)} → ${sys.fmtLocal(this.z.end).slice(5)} (${this.z.tier})`) || line;
    }
    p.txt(0, line, DIM);
    p.nl();
  }
}

// ---------------------------------------------------------------- dump and main

async function dump(app: App, spec: string, frames: number, opts: TuiOptions): Promise<void> {
  const wh = parseDumpSize(spec);
  if (wh === null) throw new Error("BadSize");
  const [w, h] = wh;
  app.scr.resize(w, h);
  if (!app.showFleet) await app.connectHost();
  const out = new sys.Out();
  try {
    for (let f = 0; f < frames; f++) {
      if (app.showFleet && app.fleet) await app.fleet.gather(3000);
      const until = sys.monoNs() + 2500e6;
      while (!app.showFleet && sys.monoNs() < until) {
        if (app.local !== null) {
          app.localSample();
          await sys.sleepMs(app.intervalS * 1000);
        } else if (app.conn !== null) {
          const cn = app.conn;
          if (app.showJobs) app.jobs.maybeRequest(cn);
          try {
            await cn.fill(200);
          } catch {}
          app.drainFrames();
          if (cn.closed) await sys.sleepMs(20);
        } else await sys.sleepMs(50);
      }
      if (app.mode !== 0) {
        app.refreshZoom(app.graphWidth());
        const cn = app.conn;
        if (cn !== null) {
          const tEnd = sys.monoNs() + 3000e6;
          while (app.z.n === 0 && sys.monoNs() < tEnd) {
            try {
              await cn.fill(200);
            } catch {}
            app.drainFrames();
            if (cn.closed) await sys.sleepMs(20);
          }
        }
      }
      app.draw();
      // --scroll N: card rows (fleet) or page rows (host view) scrolled
      if (opts.dumpScroll > 0) {
        if (app.showFleet) {
          if (app.fleet) app.fleet.scroll = opts.dumpScroll;
        } else app.vscroll = opts.dumpScroll;
        app.draw();
      }
      // --keys: keys pressed before the screenshot (o, sort keys, arrows,
      // mouse reports such as "\e[<65;10;5M" for a wheel step down)
      if (opts.dumpKeys !== null) {
        const ks = Buffer.from(opts.dumpKeys, "utf8");
        let i = 0;
        while (i < ks.length) {
          const n = parseKey(ks.subarray(i)).len;
          await app.onKeys(ks.subarray(i, i + n));
          app.draw();
          i += n;
        }
      }
      // the process and sensors boxes ask once they are on screen
      if (!app.showFleet && !app.showJobs && (app.pv.want_procs || app.pv.want_sensors)) {
        if (app.local !== null) {
          app.localPanels();
          if (app.pv.want_procs) {
            await sys.sleepMs(1000); // a second scan: rates
            app.localPanels();
          }
        } else if (app.conn !== null) {
          const cn = app.conn;
          const pv = app.pv;
          pv.maybeRequest(cn, app.info, app.intervalS);
          const tEnd = sys.monoNs() + 4000e6;
          while (sys.monoNs() < tEnd && ((pv.want_procs && pbox.supportsProcs(app.info) && (!pv.have_procs || pv.hdr.window === 0)) || (pv.want_sensors && pbox.supportsSensors(app.info) && !pv.have_sensors))) {
            let alive = true;
            try {
              alive = await cn.fill(200);
            } catch {}
            if (!alive && cn.closed) break;
            app.drainFrames();
            pv.maybeRequest(cn, app.info, app.intervalS); // rates: a second answer
          }
        }
        app.draw();
      }
      const s = app.scr;
      for (let y = 0; y < h; y++) {
        let line = "";
        let curA = -1,
          curB = -1;
        for (let x = 0; x < w; x++) {
          const i = y * w + x;
          if (dumpAnsi && (s.a[i] !== curA || s.b[i] !== curB)) {
            curA = s.a[i]!;
            curB = s.b[i]!;
            line += term.sgrAB(curA, curB);
          }
          const ch = s.ch[i]!;
          if (ch <= 0x10ffff && !(ch >= 0xd800 && ch <= 0xdfff)) line += String.fromCodePoint(ch);
        }
        if (dumpAnsi) line += "\x1b[0m";
        else line = line.replace(/ +$/, "");
        out.write(line);
        out.write("\n");
      }
      out.write("----\n");
    }
  } finally {
    out.flush();
  }
}

export async function main(cfg: Config, hostArg: string | null, opts: TuiOptions): Promise<void> {
  privacy = opts.privacy;
  dumpAnsi = opts.dumpAnsi;
  term.setColorMode(dumpAnsi ? "truecolor" : term.detectColorMode());
  const app = new App(cfg);
  app.style = cfg.style === "classic" ? "classic" : "btop";
  app.t.mouse = cfg.mouse && !opts.noMouse;
  app.memSplit = cfg.mem_graphs === "split";
  app.cacheTtl = cfg.cache_ttl;
  btheme.load(cfg.btop_theme);
  app.netSync = btheme.opts.net_sync;
  if (opts.styleOverride !== null) app.style = opts.styleOverride === "classic" ? "classic" : "btop";
  app.hosts.push({ name: "local", addr: cfg.socket });
  let selfName: string | null = null;
  for (const h of cfg.hosts) {
    if (sys.isLocalAddr(h.addr)) {
      selfName = h.name;
      continue;
    }
    app.hosts.push(h);
  }
  if (hostArg !== null) {
    let found = selfName !== null && selfName === hostArg;
    app.hosts.forEach((x, i) => {
      if (x.name === hostArg) {
        app.hostI = i;
        found = true;
      }
    });
    if (!found) {
      app.hosts.push({ name: hostArg, addr: hostArg });
      app.hostI = app.hosts.length - 1;
    }
  }
  if (opts.fleetStart) app.toggleFleet();
  if (opts.dumpSpec !== null) {
    if (opts.dumpZoom > 0) app.mode = opts.dumpZoom <= 4 ? opts.dumpZoom : 4;
    if (opts.dumpJobs) app.showJobs = true;
    try {
      await dump(app, opts.dumpSpec, 1, opts);
    } catch (e) {
      sys.eprint(`error: ${e instanceof Error ? e.message : "Unexpected"}\n`);
      process.exit(1);
    }
    app.conn?.close();
    app.fleet?.close();
    app.stopLocal();
    return;
  }
  const t0 = sys.monoNs();
  const cpu0 = process.cpuUsage();
  await app.run();
  app.conn?.close();
  app.fleet?.close();
  app.stopLocal();
  if (sys.getenv("VITALS_STATS") !== undefined) {
    const cu = process.cpuUsage(cpu0);
    const cpuUs = cu.user + cu.system;
    const wallS = (sys.monoNs() - t0) / 1e9;
    // Bun passes ru_maxrss through: bytes on macOS, KiB on Linux
    const rssKib = Math.floor(process.resourceUsage().maxRSS / (sys.isMacos ? 1024 : 1));
    sys.eprint(`tui: ${sys.fmtD(wallS, 1)}s wall, ${Math.floor(cpuUs / 1000)} ms CPU (${sys.fmtD(cpuUs / 1e4 / wallS, 3)}% of a core), max RSS ${rssKib} KiB, ${app.frames} frames, ${app.bytesOut} bytes out\n`);
  }
}

