// btop-style view of the TUI: rounded boxes with titles in the border, a large
// braille CPU graph beside per-core rows, memory parts with their own graphs,
// disks with I/O sparklines and used bars, and a mirrored network graph.
// Layout depends on the terminal size only. Mirrors testlangs/zig/src/btop.zig.
import * as btheme from "./btheme.ts";
import * as graph from "./graph.ts";
import * as sys from "./sys.ts";
import { type Ink, type Screen, type Style, rgb, r8, g8, b8 } from "./term.ts";
import type { App, Hist, Power } from "./tui.ts";
import * as tui from "./tui.ts";
import { cap, human, sub, ulen, zround } from "./tui.ts";
import * as pbox from "./panels.ts";

export interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}
const R = (x = 0, y = 0, w = 0, h = 0): Rect => ({ x, y, w, h });

export type Kind = "wide" | "medium" | "narrow" | "strip" | "ticker";
export interface Plan {
  kind: Kind;
  cpu: Rect;
  mem: Rect;
  disks: Rect;
  net: Rect;
  gpu: Rect;
  power: Rect;
  /** process and sensors boxes (h = 0 when absent or toggled off) */
  procs: Rect;
  sensors: Rect;
  footer_y: number;
}

/** Which boxes exist. `flip` is the `o` key: it turns the process and
 * sensors boxes off where they are on by default (wide, narrow, strip) and
 * on where they are off (medium, where they take the net and disks areas). */
export interface Opts {
  has_gpu?: boolean;
  has_power?: boolean;
  procs?: boolean;
  sensors?: boolean;
  flip?: boolean;
}

export function fits(w: number, h: number): boolean {
  return w >= 16 && h >= 2;
}

const fl = Math.floor;
const clampI = (v: number, lo: number, hi: number) => (v < lo ? lo : v > hi ? hi : v);

export function plan(w: number, h: number, hasGpu: boolean, hasPower: boolean): Plan {
  return planWith(w, h, { has_gpu: hasGpu, has_power: hasPower });
}

/** The kind of layout a size gets (the `o` key's meaning depends on it). */
export function kindOf(w: number, h: number): Kind {
  if (h < 6) return "ticker";
  if (h < 24 && w >= 48) return "strip";
  if (w >= 150) return "wide";
  if (w >= 100) return "medium";
  if (h < 12) return "strip";
  return "narrow";
}

function emptyPlan(kind: Kind, footer_y: number): Plan {
  return { kind, cpu: R(), mem: R(), disks: R(), net: R(), gpu: R(), power: R(), procs: R(), sensors: R(), footer_y };
}

export function planWith(w: number, h: number, o: Opts): Plan {
  const hasGpu = !!o.has_gpu;
  const hasPower = !!o.has_power;
  const panels = (!!o.procs || !!o.sensors) && !hasGpu;
  if (h < 6) return emptyPlan("ticker", h);
  const avail = h >= 12 ? h - 1 : h;
  if (h < 24 && w >= 48) return stripPlan(w, avail, hasPower, panels && !o.flip ? o : {});
  if (w >= 150 && panels && !o.flip) return widePanels(w, avail, o);
  const bottom = hasGpu || hasPower;
  if (w >= 100) {
    const wide = w >= 150;
    const ch = bottom ? Math.max(10, fl((avail * (wide ? 34 : 32)) / 100)) : clampI(fl((avail * 45) / 100), 10, avail - 10);
    const rest = avail - ch;
    const mh = bottom ? fl((rest * 52) / 100) : rest;
    const bh = rest - mh;
    const p = emptyPlan(wide ? "wide" : "medium", avail);
    p.cpu = R(0, 0, w, ch);
    if (wide) {
      const mw = fl((w * 27) / 100);
      const dw = fl((w * 30) / 100);
      p.mem = R(0, ch, mw, mh);
      p.disks = R(mw, ch, dw, mh);
      p.net = R(mw + dw, ch, w - mw - dw, mh);
    } else {
      const lw = fl((w * 45) / 100);
      const dh = fl(mh / 2);
      p.mem = R(0, ch, lw, mh - dh);
      p.disks = R(0, ch + mh - dh, lw, dh);
      p.net = R(lw, ch, w - lw, mh);
    }
    const by = ch + mh;
    if (hasGpu && hasPower) {
      const gw = fl((w * 55) / 100);
      p.gpu = R(0, by, gw, bh);
      p.power = R(gw, by, w - gw, bh);
    } else if (hasGpu) p.gpu = R(0, by, w, bh);
    else if (hasPower) p.power = R(0, by, w, bh);
    // medium with `o`: processes in the net area, sensors in the disks one
    if (!wide && panels && o.flip) {
      if (o.procs) {
        p.procs = p.net;
        p.net = R();
        if (o.sensors) {
          p.sensors = p.disks;
          p.disks = R();
        }
      } else {
        p.sensors = p.net;
        p.net = R();
      }
    }
    return p;
  }
  if (h < 12) return stripPlan(w, avail, hasPower, panels && !o.flip ? o : {});
  // narrow: stacked; boxes join in priority order while their minimum
  // heights fit, then the rest is shared by weight
  const order = [0, 1, 3, 4, 5, 2, 6, 7]; // cpu mem net gpu power disks procs sensors
  const mins = [8, 4, 4, 5, 5, 5, 6, 5];
  const weights = [30, 14, 12, 14, 15, 15, 24, 14];
  const onP = panels && !o.flip;
  const present = [true, true, true, true, hasGpu, hasPower, onP && !!o.procs, onP && !!o.sensors];
  const on = new Array<boolean>(8).fill(false);
  let used = 0;
  for (const i of order) {
    if (!present[i] || used + mins[i]! > avail) continue;
    on[i] = true;
    used += mins[i]!;
  }
  let wsum = 0;
  for (let i = 0; i < 8; i++) if (on[i]) wsum += weights[i]!;
  const hs = new Array<number>(8).fill(0);
  let left = avail - used;
  for (let i = 0; i < 8; i++)
    if (on[i]) {
      hs[i] = mins[i]! + fl(((avail - used) * weights[i]!) / wsum);
      left -= hs[i]! - mins[i]!;
    }
  hs[0]! += left;
  const rects: Rect[] = [];
  let y = 0;
  for (let i = 0; i < 8; i++) {
    rects.push(R(0, y, on[i] ? w : 0, hs[i]!));
    y += hs[i]!;
  }
  return { kind: "narrow", cpu: rects[0]!, mem: rects[1]!, disks: rects[2]!, net: rects[3]!, gpu: rects[4]!, power: rects[5]!, procs: rects[6]!, sensors: rects[7]!, footer_y: avail };
}

/** Wide with the process and sensors boxes: cpu on top; on the left a row of
 * mem | disks | net and a row of power | sensors; processes take the right
 * 36% at full height. */
function widePanels(w: number, avail: number, o: Opts): Plan {
  const ch = Math.max(10, fl((avail * 34) / 100));
  const rest = avail - ch;
  const pw = o.procs ? fl((w * 36) / 100) : 0;
  const lw = w - pw;
  const row2 = !!o.has_power || !!o.sensors;
  const mh = row2 ? fl((rest * 48) / 100) : rest;
  const bh = rest - mh;
  const p = emptyPlan("wide", avail);
  p.cpu = R(0, 0, w, ch);
  const mw = fl((lw * 32) / 100);
  const dw = fl((lw * 32) / 100);
  p.mem = R(0, ch, mw, mh);
  p.disks = R(mw, ch, dw, mh);
  p.net = R(mw + dw, ch, lw - mw - dw, mh);
  const by = ch + mh;
  if (o.has_power && o.sensors) {
    const ww = fl((lw * 38) / 100);
    p.power = R(0, by, ww, bh);
    p.sensors = R(ww, by, lw - ww, bh);
  } else if (o.has_power) p.power = R(0, by, lw, bh);
  else if (o.sensors) p.sensors = R(0, by, lw, bh);
  if (o.procs) p.procs = R(lw, ch, pw, rest);
  return p;
}

/** One row of boxes, full height: cpu, mem, disks, net, power, procs,
 * sensors from the left. Boxes join in priority order while their minimum
 * widths fit; the spare width is shared by weight. */
function stripPlan(w: number, avail: number, hasPower: boolean, o: Opts): Plan {
  const mins = [30, 22, 22, 22, 24, 44, 28];
  const weights = [60, 16, 12, 14, 14, 40, 18];
  const order = [0, 1, 3, 4, 2, 5, 6];
  const present = [true, true, true, true, hasPower, !!o.procs, !!o.sensors];
  const on = new Array<boolean>(7).fill(false);
  let used = 0;
  for (const i of order) {
    if (!present[i] || (i !== 0 && used + mins[i]! > w)) continue;
    on[i] = true;
    used += Math.min(mins[i]!, w);
  }
  let wsum = 0;
  for (let i = 0; i < 7; i++) if (on[i]) wsum += weights[i]!;
  const spare = sub(w, used);
  const ws = new Array<number>(7).fill(0);
  let left = spare;
  for (let i = 0; i < 7; i++)
    if (on[i]) {
      const extra = fl((spare * weights[i]!) / wsum);
      ws[i] = Math.min(mins[i]!, w) + extra;
      left -= extra;
    }
  ws[0]! += left;
  const rects: Rect[] = [];
  let x = 0;
  for (let i = 0; i < 7; i++) {
    rects.push(R(x, 0, ws[i]!, on[i] ? avail : 0));
    x += ws[i]!;
  }
  return { kind: "strip", cpu: rects[0]!, mem: rects[1]!, disks: rects[2]!, net: rects[3]!, gpu: R(), power: rects[4]!, procs: rects[5]!, sensors: rects[6]!, footer_y: avail };
}

/** Heights a stacked box needs to be readable (cpu mem disks net gpu power
 * procs sensors). A narrow window that cannot give every present box this
 * much gets a page this tall that scrolls, instead of dropping or squeezing
 * boxes. */
export const TALL_H = [14, 8, 7, 8, 9, 9, 14, 9];

/** The narrow plan as a page taller than `avail` rows, or null when the
 * boxes fit (the normal narrow plan is used). */
export function tallPlan(w: number, avail: number, o: Opts): Plan | null {
  const panels = (!!o.procs || !!o.sensors) && !o.has_gpu && !o.flip;
  const present = [true, true, true, true, !!o.has_gpu, !!o.has_power, panels && !!o.procs, panels && !!o.sensors];
  let total = 0;
  for (let i = 0; i < 8; i++) if (present[i]) total += TALL_H[i]!;
  if (total <= avail) return null;
  const rects: Rect[] = [];
  let y = 0;
  for (let i = 0; i < 8; i++) {
    const hh = present[i] ? TALL_H[i]! : 0;
    rects.push(R(0, y, present[i] ? w : 0, hh));
    y += hh;
  }
  return { kind: "narrow", cpu: rects[0]!, mem: rects[1]!, disks: rects[2]!, net: rects[3]!, gpu: rects[4]!, power: rects[5]!, procs: rects[6]!, sensors: rects[7]!, footer_y: total };
}

// ---------------------------------------------------------------- colours

export const T = () => btheme.cur;
export const st = (k: Ink): Style => ({ fg: k });
export const plain: Style = {};
export const bold: Style = { bold: true };
export const titleSt = (): Style => ({ fg: T().title, bold: true });
export const hiSt = (): Style => ({ fg: T().hi_fg, bold: true });
export const gtext = () => st(T().graph_text);
export const divSt = () => st(T().div_line);
export const inactive = () => st(T().inactive_fg);
export const warnSt = () => st(T().available.e);
export function pctStyle(p: number | null): Style {
  if (p === null) return inactive();
  return st(T().cpu.at(p / 100));
}
export const tempStyle = (t: number) => st(T().temp.at(t / 100));
function pwrBoxInk(): Ink {
  const a = T().mem_box,
    b = T().proc_box;
  return rgb(fl((r8(a) + r8(b)) / 2), fl((g8(a) + g8(b)) / 2), fl((b8(a) + b8(b)) / 2));
}

export function paintTheme(s: Screen): void {
  const fg = T().main_fg;
  const bgk = T().main_bg;
  const paintBg = btheme.opts.background;
  const n = s.w * s.h;
  for (let i = 0; i < n; i++) {
    const a = s.a[i]!;
    if ((a & 0x3000000) === 0) s.a[i] = ((a & 0xc000000) | fg) >>> 0;
    if (paintBg && s.b[i]! >>> 24 === 0) s.b[i] = bgk;
  }
}

// ---------------------------------------------------------------- sources

export interface Src {
  at(n: number, i: number): number | null;
}
export const NONE: Src = { at: () => null };
class ZoomSrc implements Src {
  constructor(public z: Float32Array) {}
  at(n: number, i: number): number | null {
    const len = this.z.length;
    if (len === 0 || n === 0) return null;
    const lo = fl((i * len) / n);
    const hi = Math.max(lo + 1, fl(((i + 1) * len) / n));
    let m: number | null = null;
    for (let k = lo; k < Math.min(hi, len); k++) {
      const x = this.z[k]!;
      if (!Number.isNaN(x)) m = m === null ? x : Math.max(x, m);
    }
    return m;
  }
}
function srcMax(s: Src, n: number): number {
  let m = 0;
  for (let i = 0; i < n; i++) {
    const x = s.at(n, i);
    if (x !== null) m = Math.max(m, x);
  }
  return m;
}
class MaxSrc implements Src {
  srcs: Src[] = [];
  at(n: number, i: number): number | null {
    let out: number | null = null;
    for (const s of this.srcs) {
      const x = s.at(n, i);
      if (x !== null) out = out === null ? x : Math.max(x, out);
    }
    return out;
  }
}
function pick(app: App, h: Hist, z: Float32Array): Src {
  return app.zoomed() ? new ZoomSrc(app.zslice(z)) : h;
}
function track(app: App, name: string): Src {
  const i = app.tracks.find(name);
  if (i === null) return NONE;
  if (app.zoomed()) return new ZoomSrc(app.tracks.z[i]!);
  return app.tracks.hist[i]!;
}

// ---------------------------------------------------------------- region writer

export class Reg {
  constructor(
    public s: Screen,
    public r: Rect,
  ) {}
  put(x: number, y: number, ch: number, sty: Style): void {
    if (x >= this.r.w || y >= this.r.h) {
      this.s.clipped++;
      return;
    }
    this.s.put(this.r.x + x, this.r.y + y, ch, sty);
  }
  text(x: number, y: number, str: string, sty: Style): number {
    if (str.length === 0) return 0;
    if (x >= this.r.w || y >= this.r.h) {
      this.s.clipped++;
      return 0;
    }
    return this.s.text(this.r.x + x, this.r.y + y, str, sty, this.r.w - x);
  }
  textR(end: number, y: number, str: string, sty: Style): void {
    const n = ulen(str);
    if (n > end) return;
    this.text(end - n, y, str, sty);
  }
  sub(x: number, y: number, w: number, h: number): Reg {
    const cx = Math.min(x, this.r.w);
    const cy = Math.min(y, this.r.h);
    return new Reg(this.s, R(this.r.x + cx, this.r.y + cy, Math.min(w, this.r.w - cx), Math.min(h, this.r.h - cy)));
  }
  graphAt(x: number, y: number, w: number, h: number, src: Src, o: graph.Opts): void {
    if (w <= 0 || h <= 0) return;
    if (x + w > this.r.w || y + h > this.r.h) {
      this.s.clipped++;
      return;
    }
    graph.draw(this.s, this.r.x + x, this.r.y + y, w, h, src, o);
  }
  meterAt(x: number, y: number, w: number, pct: number | null): void {
    this.meterG(x, y, w, pct, T().cpu);
  }
  meterG(x: number, y: number, w: number, pct: number | null, grad: graph.Grad): void {
    if (w <= 0) return;
    if (x + w > this.r.w || y >= this.r.h) {
      this.s.clipped++;
      return;
    }
    graph.meter(this.s, this.r.x + x, this.r.y + y, w, pct, { grad, empty: T().meter_bg });
  }
}

export let bare = false;
export const BARE_BELOW = 40;

export function frame(s: Screen, r: Rect, col: Ink): void {
  const g = new Reg(s, r);
  if (r.w < 2 || r.h < 2) return;
  if (bare) {
    for (let x = 0; x < r.w; x++) g.put(x, 0, 0x2500, st(col));
    return;
  }
  const b = st(col);
  const rd = btheme.opts.rounded;
  g.put(0, 0, rd ? 0x256d : 0x250c, b);
  g.put(r.w - 1, 0, rd ? 0x256e : 0x2510, b);
  g.put(0, r.h - 1, rd ? 0x2570 : 0x2514, b);
  g.put(r.w - 1, r.h - 1, rd ? 0x256f : 0x2518, b);
  for (let x = 1; x < r.w - 1; x++) {
    g.put(x, 0, 0x2500, b);
    g.put(x, r.h - 1, 0x2500, b);
  }
  for (let y = 1; y < r.h - 1; y++) {
    g.put(0, y, 0x2502, b);
    g.put(r.w - 1, y, 0x2502, b);
  }
}

export function box(s: Screen, r: Rect, col: Ink, num: string, title: string): Reg {
  const g = new Reg(s, r);
  if (r.w < 4 || r.h < 2) return g.sub(0, 0, 0, 0);
  frame(s, r, col);
  tag(
    s,
    r,
    2,
    0,
    col,
    [
      { t: num, st: hiSt() },
      { t: title, st: titleSt() },
    ],
    false,
  );
  if (bare) return g.sub(0, 1, r.w, r.h - 1);
  return g.sub(1, 1, r.w - 2, r.h - 2);
}

export interface Seg {
  t: string;
  st: Style;
}
export function tagWidth(segs: Seg[]): number {
  let n = 2;
  for (const sg of segs) n += ulen(sg.t);
  return n;
}
export function tag(s: Screen, r: Rect, x: number, y: number, col: Ink, segs: Seg[], bottom: boolean): number {
  const w = tagWidth(segs);
  if (x < 1 || x + w + 1 > r.w || w === 2) return 0;
  const g = new Reg(s, r);
  g.put(x, y, bottom ? 0x2518 : 0x2510, st(col));
  let cx = x + 1;
  for (const sg of segs) cx += g.text(cx, y, sg.t, sg.st);
  g.put(cx, y, bottom ? 0x2514 : 0x250c, st(col));
  return w;
}
export function tagR(s: Screen, r: Rect, end: number, y: number, col: Ink, segs: Seg[], bottom: boolean): number {
  const w = tagWidth(segs);
  if (end < w + 1) return 0;
  return tag(s, r, end - w, y, col, segs, bottom);
}
export function borderText(s: Screen, r: Rect, x: number, y: number, str: string, sty: Style): void {
  const n = ulen(str);
  if (x < 1 || x + n + 1 > r.w) return;
  new Reg(s, r).text(x, y, str, sty);
}

// ---------------------------------------------------------------- formatting

export function rateStr(bps: number): string {
  const units = ["B/s", "KiB/s", "MiB/s", "GiB/s"];
  let v = bps;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  let s: string;
  if (i === 0) s = `${sys.fmtD(v, 0)} ${units[0]}`;
  else if (v < 10) s = `${sys.fmtD(v, 2)} ${units[i]}`;
  else if (v < 100) s = `${sys.fmtD(v, 1)} ${units[i]}`;
  else s = `${sys.fmtD(v, 0)} ${units[i]}`;
  return cap(24, s);
}
export function niceRate(max: number): number {
  let unit = 1024;
  while (max >= unit * 512 && unit < 2 ** 40) unit *= 1024;
  return graph.niceTop(Math.max(max, 1024) / unit) * unit;
}
function mbps(bps: number): string {
  const m = (bps * 8) / 1e6;
  if (m < 10) return cap(24, `${sys.fmtD(m, 2)} Mbps`);
  if (m < 1000) return cap(24, `${sys.fmtD(m, 1)} Mbps`);
  return cap(24, `${sys.fmtD(m / 1000, 2)} Gbps`);
}
const mib = (v: number) => human(v * 1048576, "");
const pct0 = (v: number) => cap(8, `${sys.fmtD(v, 0)}%`);
export function uptimeStr(secs: number): string {
  if (secs < 0) return "";
  const d = fl(secs / 86400);
  const h = fl(sys.mod(secs, 86400) / 3600);
  const m = fl(sys.mod(secs, 3600) / 60);
  if (d > 0) return cap(32, `up ${d}d ${sys.pad0(h, 2)}:${sys.pad0(m, 2)}`);
  return cap(32, `up ${sys.pad0(h, 2)}:${sys.pad0(m, 2)}`);
}

// ---------------------------------------------------------------- frame

export function draw(app: App): void {
  const s = app.scr;
  // a page taller than the window only where drawPaged says so
  app.vmax = 0;
  app.vpage = 0;
  const lm = app.loadingMsg();
  if (lm !== null) return drawLoading(app, lm);
  const pw = app.power(app.dir);
  let hasPower = false;
  for (const name of app.dir.names) {
    const c1 = name.charCodeAt(1);
    if (name.startsWith("p.") || (name.length > 3 && c1 >= 48 && c1 <= 57 && name.endsWith(".pw"))) hasPower = true;
  }
  const o = app.boxOpts(hasPower);
  const p = planWith(s.w, s.h, o);
  app.pv.want_procs = false;
  app.pv.want_sensors = false;
  bare = s.w < BARE_BELOW && p.kind === "narrow";
  if (p.kind === "ticker") return drawTicker(app);
  if (p.kind === "narrow") {
    const tp = tallPlan(s.w, p.footer_y, o);
    if (tp !== null) return drawPaged(app, tp, p.footer_y, pw);
  }
  app.vscroll = 0;
  drawBoxes(app, p, pw);
  app.footer(p.footer_y, s.w);
  paintTheme(s);
}

function drawBoxes(app: App, p: Plan, pw: Power): void {
  cpuBox(app, p.cpu, p.kind === "narrow" || (p.kind === "strip" && p.cpu.w < 90));
  if (p.mem.h > 0) memBox(app, p.mem);
  if (p.disks.h > 0) diskBox(app, p.disks);
  if (p.net.h > 0) netBox(app, p.net);
  if (p.power.h > 0) powerBox(app, p.power, pw);
  if (p.procs.h > 0) pbox.procBox(app, p.procs);
  if (p.sensors.h > 0) pbox.sensorsBox(app, p.sensors);
}

/** Draw the tall page off screen, then show its rows from app.vscroll. */
function drawPaged(app: App, tp: Plan, avail: number, pw: Power): void {
  const w = app.scr.w;
  const total = tp.footer_y;
  app.vscr.resizeGrid(w, total);
  app.vmax = total - avail;
  app.vpage = avail;
  app.vscroll = Math.min(app.vscroll, app.vmax);
  app.vscr.clear();
  app.vscr.clipped = 0;
  const main = app.scr;
  app.scr = app.vscr;
  app.hits.dy = app.vscroll;
  app.hits.clip_h = avail;
  try {
    drawBoxes(app, tp, pw);
    paintTheme(app.scr);
  } finally {
    app.scr = main;
    app.hits.dy = 0;
    app.hits.clip_h = Number.MAX_SAFE_INTEGER;
  }
  const s = app.scr;
  const v = app.vscr;
  s.clipped += v.clipped;
  const from = app.vscroll * w;
  const n = avail * w;
  s.ch.set(v.ch.subarray(from, from + n), 0);
  s.a.set(v.a.subarray(from, from + n), 0);
  s.b.set(v.b.subarray(from, from + n), 0);
  app.footer(avail, w);
  paintTheme(s);
}

function drawLoading(app: App, msg: string): void {
  const s = app.scr;
  const p = plan(s.w, s.h, false, false);
  bare = s.w < BARE_BELOW && p.kind === "narrow";
  if (p.kind === "ticker") {
    s.text(0, 0, app.hostName(), titleSt(), s.w);
    if (s.h > 1) s.text(0, 1, msg, plain, s.w);
    return paintTheme(s);
  }
  const boxes = [
    { r: p.cpu, col: T().cpu_box, t: "cpu" },
    { r: p.mem, col: T().mem_box, t: "mem" },
    { r: p.disks, col: T().mem_box, t: "disks" },
    { r: p.net, col: T().net_box, t: "net" },
  ];
  for (const b of boxes) {
    if (b.r.h === 0) continue;
    const inn = box(s, b.r, b.col, "", b.t);
    if (inn.r.w === 0 || inn.r.h === 0) continue;
    const m = tui.ucut(msg, inn.r.w);
    inn.text(fl(sub(inn.r.w, ulen(m)) / 2), fl(inn.r.h / 2), m, plain);
  }
  tag(s, p.cpu, 8, 0, T().cpu_box, [{ t: app.hostName(), st: titleSt() }], false);
  app.footer(p.footer_y, s.w);
  paintTheme(s);
}

function drawTicker(app: App): void {
  const s = app.scr;
  const g = new Reg(s, R(0, 0, s.w, s.h));
  let y = 0;
  const dv = app.derive(app.dir);
  {
    const cl = app.cachedLabel();
    let x = g.text(0, 0, app.hostName(), titleSt());
    if (cl.length > 0) x += g.text(x, 0, cl, gtext());
    const pw = app.power(app.dir);
    const right = cap(64, `${pw.total !== null ? cap(48, `↯${tui.wattsStr(pw.total)} `) : ""}▼${dv.rx !== null ? mbps(dv.rx) : "-"} ▲${dv.tx !== null ? mbps(dv.tx) : "-"}`);
    if (x + 2 + ulen(right) <= s.w) g.textR(s.w, 0, right, plain);
    y = 1;
  }
  if (y < s.h) {
    cpuLine(app, g.sub(0, y, s.w, 1));
    y++;
  }
  const gr = gpuRows(app);
  if (y < s.h && dv.ram !== null) {
    const tot = app.dir.get("mem.total") ?? 0;
    const right = cap(40, `${mib((tot * dv.ram) / 100)}/${mib(tot)}`);
    meterLine(g.sub(0, y, s.w, 1), "RAM", dv.ram, NONE, 100, right);
    y++;
  }
  for (const r of gr) {
    if (y >= s.h) break;
    gpuLine(app, g.sub(0, y, s.w, 1), r);
    y++;
  }
  if (y < s.h && app.status.length > 0) g.text(0, y, app.status, warnSt());
  paintTheme(s);
}

function meterLine(g: Reg, label: string, pct: number | null, hist: Src, top: number, right: string): void {
  const w = g.r.w;
  g.text(0, 0, label, bold);
  const lw = ulen(label) + 1;
  const rw = ulen(right);
  const room = sub(w, lw + 5 + 1 + rw);
  const spark = hist !== NONE && room >= 20 ? fl(room / 3) : 0;
  const mw = sub(room, spark > 0 ? spark + 1 : 0);
  if (mw > 0) g.meterG(lw, 0, mw, pct, T().used);
  g.textR(lw + mw + 5, 0, pct !== null ? pct0(pct) : "n/a", pctStyle(pct));
  if (spark > 0) g.graphAt(lw + mw + 6, 0, spark, 1, hist, { top, color: "value", grad: T().used, baseline: T().inactive_fg });
  g.textR(w, 0, right, plain);
}

// ---------------------------------------------------------------- power

function powerBox(app: App, r: Rect, pw: Power): void {
  const s = app.scr;
  const inn = box(s, r, pwrBoxInk(), "", "power");
  if (inn.r.w < 12 || inn.r.h < 1) return;
  const d = app.dir;
  let x = inn.text(0, 0, "↯ ", warnSt());
  if (pw.total !== null) {
    x += inn.text(x, 0, tui.wattsStr(pw.total), bold);
    x += inn.text(x, 0, cap(96, ` total · ${pw.label}`), plain);
  } else x += inn.text(x, 0, "total n/a", plain);
  const bt = d.get("batt");
  if (bt !== null) {
    const e = cap(32, `batt ${sys.fmtD(bt, 0)}%${(d.get("ac") ?? 0) > 0 ? " AC" : ""}`);
    if (x + 2 + ulen(e) <= inn.r.w) inn.textR(inn.r.w, 0, e, plain);
  }
  const price = app.info.num("price_per_kwh");
  const hasCost = price !== null && (app.zoomed() || pw.total !== null);
  const hasNote = pw.note.length > 0;
  const tail = (hasCost ? 1 : 0) + (hasNote ? 1 : 0);
  const partsRows = Math.min(pw.parts.length, sub(inn.r.h, 1 + tail));
  const gh = sub(inn.r.h, 1 + partsRows + tail);
  let y = 1;
  if (gh > 0) {
    const src = pick(app, app.h_watts, app.z.watts);
    let limits = 0;
    for (const pt of pw.parts) limits += pt.limit ?? 0;
    const top = graph.niceTop(Math.max(Math.max(srcMax(src, 2 * inn.r.w), limits), 1));
    inn.graphAt(0, y, inn.r.w, gh, src, { top, grad: T().cpu });
    if (inn.r.w > 10) inn.text(0, y, tui.wattsStr(top), plain);
    y += gh;
  }
  let ref = pw.total ?? 1;
  let lw = 4;
  for (const pt of pw.parts) {
    ref = Math.max(ref, pt.w ?? 0);
    lw = Math.max(lw, sys.byteLen(pt.label));
  }
  for (const pt of pw.parts.slice(0, partsRows)) {
    const g = inn.sub(0, y, inn.r.w, 1);
    y++;
    g.text(0, 0, pt.label, bold);
    if (pt.w === null) {
      g.textR(g.r.w, 0, "n/a", plain);
      continue;
    }
    const w = pt.w;
    const share =
      pt.limit !== null
        ? cap(40, `${tui.wattsStr(w)} of ${sys.fmtD(pt.limit, 0)}W`)
        : pw.total !== null
          ? cap(40, `${tui.wattsStr(w)} ${sys.padR(sys.fmtD((100 * w) / ref, 0), 3)}%`)
          : tui.wattsStr(w);
    const rw = ulen(share);
    if (g.r.w > lw + 1 + rw + 2) g.meterAt(lw + 1, 0, g.r.w - lw - 1 - rw - 1, (100 * w) / (pt.limit ?? ref));
    g.textR(g.r.w, 0, share, plain);
  }
  if (hasCost && y < inn.r.h) {
    const cur = app.info.get("currency") ?? "$";
    const pr = price!;
    let line: string;
    if (app.zoomed()) {
      line = cap(128, `${tui.MODE_NAME[app.mode]} window: ${sys.fmtD(app.z.kwh, 2)} kWh = ${cur}${sys.fmtD(app.z.kwh * pr, 2)} (${cur}${sys.fmtD(pr, 2)}/kWh)`);
    } else {
      const t = pw.total!;
      const wallKnown = pw.label === "whole Mac";
      const base = app.info.num("baseline_watts") ?? 30;
      const eff = app.info.num("psu_efficiency") ?? 0.9;
      const plug = d.get("p.wall");
      const wall = plug !== null ? plug : wallKnown ? t : (t + base) / eff;
      line = cap(
        128,
        `${cur}${sys.fmtD((wall / 1000) * pr, 3)}/h · ${cur}${sys.fmtD(((wall * 24) / 1000) * pr, 2)}/day at ${plug !== null || wallKnown ? "" : "≈"}${sys.fmtD(wall, 0)}W${plug !== null ? " wall" : wallKnown ? "" : " wall est."}`,
      );
    }
    inn.text(0, y, line, plain);
    y++;
  }
  if (hasNote && y < inn.r.h) inn.text(0, y, pw.note, plain);
}

// ---------------------------------------------------------------- cpu

function coreSummary(app: App, nc: number): string {
  if (nc === 0) return "";
  const d = app.dir;
  let top = 0,
    topv = -1,
    hot = 0;
  for (let i = 0; i < nc; i++) {
    const v = d.get(`c.${i}`) ?? 0;
    if (v > topv) {
      topv = v;
      top = i;
    }
    if (v >= 90) hot++;
  }
  const e = d.get("cpu.e"),
    pp = d.get("cpu.p");
  const ep = e !== null && pp !== null ? cap(40, `E ${sys.fmtD(e, 0)}% P ${sys.fmtD(pp, 0)}% · `) : "";
  const hots = hot > 0 ? cap(32, ` · ${hot} of ${nc} ≥90%`) : "";
  return cap(128, `${ep}max c${top} ${sys.fmtD(topv, 0)}%${hots}`);
}

function countCores(app: App): number {
  let n = 0;
  while (n < 512 && app.dir.map.has(`c.${n}`)) n++;
  return n;
}

function cpuWatts(app: App): number | null {
  const d = app.dir;
  return d.get("p.pkg") ?? d.get("p.apu.cpu") ?? (d.get("p.sys") !== null || d.get("p.gpu") !== null ? d.get("p.cpu") : null);
}

interface GpuRow {
  label: string;
  prefix: string;
  util: number | null;
  used: number | null;
  total: number | null;
  temp: number | null;
  watts: number | null;
  gi: number;
  kind: tui.GpuKind;
}

function gpuRows(app: App): GpuRow[] {
  const gd = app.gpus();
  const d = app.dir;
  const out: GpuRow[] = [];
  gd.forEach((g, gi) => {
    const pre = g.prefix;
    const row: GpuRow = { label: gd.length > 1 ? `GPU${gi}` : "GPU", prefix: pre, util: d.get(`${pre}.u`), used: null, total: null, temp: null, watts: null, gi, kind: g.kind };
    if (g.kind === "nvidia") {
      row.used = d.get(`${pre}.mem`);
      row.total = d.get(`${pre}.memt`);
      row.temp = d.get(`${pre}.t`);
      row.watts = d.get(`${pre}.pw`);
    } else if (g.kind === "amd") {
      row.used = d.get(`${pre}.vram`);
      row.total = d.get(`${pre}.vramt`);
      row.temp = d.get("t.agpu") ?? d.get(`${pre}.t`);
      row.watts = d.get("p.apu.gfx") ?? d.get(`${pre}.pw`);
    } else {
      row.used = d.get(`${pre}.mem`);
      row.total = d.get(`${pre}.memt`);
      row.temp = d.get(`${pre}.t`);
      row.watts = d.get("p.gpu");
    }
    out.push(row);
  });
  return out;
}

function cpuBox(app: App, r: Rect, narrow: boolean): void {
  const s = app.scr;
  const d = app.dir;
  const col = T().cpu_box;
  const inn = box(s, r, col, "", "cpu");
  if (inn.r.w === 0 || inn.r.h === 0) return;
  {
    const hx = 9;
    const cl = app.cachedLabel();
    const host = app.hostName();
    const hostW = tagWidth([
      { t: host, st: plain },
      { t: cl, st: plain },
    ]);
    let x = hx + Math.min(hostW, 6);
    const zl = app.zoomed() ? cap(24, `zoom ${tui.MODE_NAME[app.mode]}`) : cap(24, `${app.intervalS}s`);
    let end = r.w - 1;
    end = sub(end, tagR(s, r, end, 0, col, [{ t: zl, st: titleSt() }], false));
    const b = btheme.opts.battery ? d.get("batt") : null;
    if (b !== null) {
      const charging = (d.get("ac") ?? 0) > 0;
      const sym = b >= 99.5 && charging ? "■" : charging ? "▲" : "▼";
      const bt = cap(24, `BAT${sym} ${sys.fmtD(b, 0)}% `);
      const bts = bt.slice(0, -1);
      const mw = 10;
      const full = tagWidth([{ t: bt, st: plain }]) + mw;
      const short = tagWidth([{ t: bts, st: plain }]);
      if (end > x + full + 1) {
        const bx = end - full;
        tag(s, r, bx, 0, col, [{ t: bt, st: titleSt() }], false);
        const g = new Reg(s, r);
        const mx = bx + 1 + ulen(bt);
        g.put(mx + mw, 0, 0x250c, st(col));
        graph.meter(s, r.x + mx, r.y, mw, b, { grad: T().cpu, empty: T().meter_bg, reverse: true });
        end = bx;
      } else if (end > x + short + 1) {
        end = sub(end, tagR(s, r, end, 0, col, [{ t: bts, st: titleSt() }], false));
      } else {
        const tiny = cap(16, `${sym}${sys.fmtD(b, 0)}%`);
        if (end > x + ulen(tiny) + 3) end = sub(end, tagR(s, r, end, 0, col, [{ t: tiny, st: titleSt() }], false));
      }
    }
    const pwt = app.power(app.dir).total;
    if (pwt !== null) {
      const t = cap(24, `↯${tui.wattsStr(pwt)}`);
      if (end > hx + hostW + ulen(t) + 3) end = sub(end, tagR(s, r, end, 0, col, [{ t, st: warnSt() }], false));
    }
    {
      const room = sub(end, hx + 1);
      x = hx;
      if (hostW <= room)
        x += tag(
          s,
          r,
          hx,
          0,
          col,
          [
            { t: host, st: titleSt() },
            { t: cl, st: gtext() },
          ],
          false,
        );
      else if (room >= 5) x += tag(s, r, hx, 0, col, [{ t: tui.ucut(host, room - 2), st: titleSt() }], false);
    }
    const clock = app.clockStr();
    const cw = ulen(clock) + 2;
    const cx = fl(sub(r.w, cw) / 2);
    if (cx > x + 1 && cx + cw + 1 < end) tag(s, r, cx, 0, col, [{ t: clock, st: titleSt() }], false);
  }
  if (app.zoomed()) {
    const zl = cap(80, `${sys.fmtLocal(app.z.start).slice(5)} → ${sys.fmtLocal(app.z.end).slice(5)} (${app.z.tier})`);
    if (!bare) tag(s, r, 2, r.h - 1, col, [{ t: zl, st: warnSt() }], true);
  }
  const nc = countCores(app);
  const gr = gpuRows(app);
  const ng = gr.length;
  const hasLoad = d.map.has("load1");

  if (narrow) {
    const w = inn.r.w;
    const numRows = coreNumberRows(app, nc, w);
    let nd = 0;
    for (const g of gr) if (hasDetail(app, g)) nd++;
    const ndet = nd > 0 && inn.r.h >= 1 + numRows + ng + nd + (hasLoad ? 1 : 0) + 4 ? 1 : 0;
    let lines = 1 + numRows + ng + ndet * nd + (hasLoad ? 1 : 0);
    const summaryOn = nc > 0 && inn.r.h >= lines + 4;
    if (summaryOn) lines++;
    const gh = inn.r.h > lines + 1 ? inn.r.h - lines : 1;
    cpuGraph(app, inn.sub(0, 0, w, gh), ng);
    let y = gh;
    if (y < inn.r.h) {
      cpuLine(app, inn.sub(0, y, w, 1));
      y++;
    }
    if (y < inn.r.h) y += coreNumbersB(app, inn.sub(0, y, w, inn.r.h - y), nc);
    if (summaryOn && y < inn.r.h) {
      inn.text(0, y, coreSummary(app, nc), gtext());
      y++;
    }
    for (const g of gr) {
      if (y >= inn.r.h) break;
      gpuLine(app, inn.sub(0, y, w, 1), g);
      y++;
      if (ndet === 1 && y < inn.r.h && gpuDetail(app, inn.sub(0, y, w, 1), g)) y++;
    }
    if (hasLoad && y < inn.r.h) loadLine(app, inn.sub(0, y, w, 1), false);
    return;
  }

  const lw = Math.max(3, ulen(`C${sub(nc, 1)}`));
  const baseRows = 1 + ng + (hasLoad ? 1 : 0);
  let ndetRows = 0;
  for (const g of gr) if (hasDetail(app, g)) ndetRows++;
  const det = ndetRows > 0 && inn.r.h >= 2 + baseRows + ndetRows + fl((nc + 1) / 2) ? 1 : 0;
  const fixedRows = baseRows + det * ndetRows;
  const availRows = sub(inn.r.h, 2 + fixedRows);
  let cols = nc >= 4 ? 2 : 1;
  while (availRows > 0 && cols * availRows < nc) cols++;
  const coreRows = nc === 0 ? 0 : Math.min(availRows, fl((nc + cols - 1) / cols));
  const tempOn = btheme.opts.coretemp && d.map.has("t.c.0");
  const maxPanel = fl((inn.r.w * 48) / 100);
  const tempW = tempOn ? 1 + 5 + 6 : 0;
  let gw = tempOn ? 10 : 16;
  let ew = 0;
  let panelW = 0;
  for (;;) {
    ew = lw + 1 + gw + 5 + tempW;
    panelW = cols * ew + (cols - 1) + 2;
    if (panelW <= maxPanel || gw === 0) break;
    gw--;
  }
  panelW = Math.min(maxPanel, Math.max(panelW, 44));
  ew = fl((panelW - 2 - (cols - 1)) / cols);
  gw = sub(ew, lw + 1 + 5 + tempW);
  const panelH = Math.min(inn.r.h, 2 + coreRows + fixedRows);
  const graphW = inn.r.w - panelW;
  cpuGraph(app, inn.sub(0, 0, graphW, inn.r.h), ng);
  const pr = R(inn.r.x + graphW, inn.r.y + fl((inn.r.h - panelH) / 2), panelW, panelH);
  frame(s, pr, T().div_line);
  const pin = new Reg(s, pr).sub(1, 1, sub(pr.w, 2), sub(pr.h, 2));
  {
    const model = app.cpuModel();
    let freq = "";
    const m = d.get("cpu.mhz");
    if (btheme.opts.cpu_freq && m !== null) freq = m >= 1000 ? cap(24, `${sys.fmtD(m / 1000, 1)} GHz`) : cap(24, `${sys.fmtD(m, 0)} MHz`);
    const fw = freq.length > 0 ? ulen(freq) + 3 : 0;
    tag(s, pr, 2, 0, T().div_line, [{ t: tui.ucut(model, sub(pr.w, fw + 6)), st: titleSt() }], false);
    if (freq.length > 0) tagR(s, pr, pr.w - 1, 0, T().div_line, [{ t: freq, st: titleSt() }], false);
    const sm = coreSummary(app, nc);
    if (sm.length > 0 && pr.h > 2) tag(s, pr, 2, pr.h - 1, T().div_line, [{ t: sm, st: gtext() }], true);
  }
  if (pin.r.w === 0 || pin.r.h === 0) return;
  let y = 0;
  cpuLine(app, pin.sub(0, y, pin.r.w, 1));
  y++;
  if (coreRows > 0) {
    for (let i = 0; i < nc; i++) {
      const c = fl(i / coreRows);
      const row = i % coreRows;
      if (c >= cols || y + row >= pin.r.h) continue;
      const x0 = c * (ew + 1);
      if (c > 0) pin.put(x0 - 1, y + row, 0x2502, divSt());
      coreEntry(app, pin.sub(x0, y + row, ew, 1), i, lw, gw, tempOn);
    }
    y += coreRows;
  }
  if (hasLoad && y < pin.r.h) {
    loadLine(app, pin.sub(0, y, pin.r.w, 1), true);
    y++;
  }
  for (const g of gr) {
    if (y >= pin.r.h) break;
    gpuLine(app, pin.sub(0, y, pin.r.w, 1), g);
    y++;
    if (det === 1 && y < pin.r.h && gpuDetail(app, pin.sub(0, y, pin.r.w, 1), g)) y++;
  }
}

function hasDetail(app: App, row: GpuRow): boolean {
  const m = app.dir.map;
  const pre = row.prefix;
  if (row.kind === "nvidia") return m.has(`${pre}.sm`) || m.has(`${pre}.pl`);
  if (row.kind === "amd") return m.has(`${pre}.gttt`) || m.has(`${pre}.pl`);
  return m.has(`${pre}.pl`);
}

function gpuDetail(app: App, g: Reg, row: GpuRow): boolean {
  const d = app.dir;
  const pre = row.prefix;
  const parts: string[] = [];
  let warn = false;
  if (row.kind === "nvidia") {
    const clk = d.get(`${pre}.sm`);
    if (clk !== null) {
      const tv = d.get(`${pre}.thr`);
      const thr = tv !== null ? sys.clampUsize(tv, 4294967295) : 0;
      const why = thr & 0x20 || thr & 0x40 ? " · thermal throttle" : thr & 0x4 ? " · power cap" : "";
      if (why.length > 0) warn = true;
      parts.push(cap(48, `${sys.fmtD(clk, 0)} MHz${why}`));
    }
  }
  if (row.watts !== null) {
    const l = d.get(`${pre}.pl`);
    if (l !== null && l > 0) parts.push(cap(40, `${tui.wattsStr(row.watts)} of ${sys.fmtD(l, 0)}W (${sys.fmtD((100 * row.watts) / l, 0)}%)`));
  }
  if (row.kind === "amd") {
    const u = d.get(`${pre}.gtt`);
    const t = u !== null ? d.get(`${pre}.gttt`) : null;
    if (u !== null && t !== null && t > 0) parts.push(cap(40, `shared ${mib(u)}/${mib(t)}`));
  }
  if (parts.length === 0) return false;
  let x = 4;
  for (let i = 0; i < parts.length; i++) {
    const t = parts[i]!;
    const sep = i > 0 ? 3 : 0;
    if (x + sep + ulen(t) > g.r.w) break;
    if (i > 0) x += g.text(x, 0, " · ", gtext());
    x += g.text(x, 0, t, warn && i === 0 ? warnSt() : gtext());
  }
  return true;
}

function cpuGraph(app: App, g: Reg, ng: number): void {
  const w = g.r.w;
  const h = g.r.h;
  if (w === 0 || h === 0) return;
  const cpuSrc = pick(app, app.h_cpu, app.z.cpu);
  const grad = T().cpu;
  const uptime = () => {
    if (!btheme.opts.uptime) return;
    const boot = app.info.num("boot");
    if (boot === null) return;
    const now = app.lastT > 0 ? app.lastT : sys.now();
    const u = cap(40, ` ${uptimeStr(sys.satI64(now - sys.satI64(boot)))}`);
    if (h >= 3 && w > ulen(u) + 2) g.text(0, h - 1, u, gtext());
  };
  if (btheme.opts.single_graph || h < 4) {
    g.graphAt(0, 0, w, h, cpuSrc, { grad });
    return uptime();
  }
  const ms = new MaxSrc();
  const n = Math.min(ng, app.gpus().length);
  for (let gi = 0; gi < n; gi++) {
    if (ms.srcs.length === 8) continue;
    ms.srcs.push(pick(app, app.h_gpu[gi]!, app.z.gpu[gi]!));
  }
  if (ms.srcs.length > 0) {
    const up = fl((h - 1) / 2);
    const dn = h - 1 - up;
    g.graphAt(0, 0, w, up, cpuSrc, { grad });
    for (let x = 0; x < w; x++) g.put(x, up, 0x2500, divSt());
    const lbl = "total ▲▼ gpu-totals";
    const lx = fl(sub(w, ulen(lbl)) / 2);
    if (w > ulen(lbl) + 2) g.text(lx, up, lbl, gtext());
    g.graphAt(0, up + 1, w, dn, ms, { grad, dir: btheme.opts.invert_lower ? "down" : "up" });
    return uptime();
  }
  const up = fl((h + 1) / 2);
  g.graphAt(0, 0, w, up, cpuSrc, { grad });
  g.graphAt(0, up, w, h - up, cpuSrc, { grad, dir: btheme.opts.invert_lower ? "down" : "up" });
  uptime();
}

function cpuLine(app: App, g: Reg): void {
  const d = app.dir;
  const w = g.r.w;
  const cpu = d.get("cpu");
  const temp = d.get("t.cpu");
  const ttxt = temp !== null ? cap(16, `${sys.fmtD(temp, 0)}°C`) : "";
  const cw = cpuWatts(app);
  const watts = cw !== null ? tui.wattsStr(cw) : "";
  let right = 5;
  if (ttxt.length > 0) right += 1 + ulen(ttxt);
  if (watts.length > 0) right += 1 + ulen(watts);
  const spark = temp !== null && w >= 4 + right + 16 ? 5 : 0;
  const mw = sub(w, 4 + right + (spark > 0 ? spark + 1 : 0));
  g.text(0, 0, "CPU", bold);
  if (mw > 0) g.meterAt(4, 0, mw, cpu);
  let x = 4 + mw;
  g.textR(x + 5, 0, cpu !== null ? pct0(cpu) : "", pctStyle(cpu));
  x += 5;
  if (spark > 0) {
    g.graphAt(x + 1, 0, spark, 1, track(app, "t.cpu"), { grad: T().temp, color: "value", baseline: T().inactive_fg });
    x += spark + 1;
  }
  if (ttxt.length > 0) {
    x += 1;
    x += g.text(x, 0, ttxt, tempStyle(temp!));
  }
  if (watts.length > 0 && x + 1 + ulen(watts) <= w) g.text(x + 1, 0, watts, plain);
}

function coreEntry(app: App, g: Reg, i: number, lw: number, gw: number, tempOn: boolean): void {
  g.text(0, 0, cap(8, `C${i}`), bold);
  let x = lw + 1;
  const name = `c.${i}`;
  if (gw > 0) {
    g.graphAt(x, 0, gw, 1, track(app, name), { grad: T().cpu, color: "value", baseline: T().inactive_fg });
    x += gw;
  }
  const v = app.dir.get(name);
  g.textR(x + 5, 0, v !== null ? pct0(v) : "", pctStyle(v));
  x += 5;
  if (tempOn) {
    const tname = `t.c.${i}`;
    if (x + 6 <= g.r.w) g.graphAt(x + 1, 0, 5, 1, track(app, tname), { grad: T().temp, color: "value", baseline: T().inactive_fg });
    x += 6;
    const t = app.dir.get(tname);
    if (t !== null) g.textR(Math.min(g.r.w, x + 6), 0, cap(16, `${sys.fmtD(t, 0)}°C`), tempStyle(t));
  }
}

function coreNumberRows(app: App, nc: number, w: number): number {
  let rows = 1;
  let x = 0;
  const e = app.info.num("cores.e");
  const brk = e !== null ? sys.clampUsize(e, nc) : null;
  for (let i = 0; i < nc; i++) {
    const v = app.dir.get(`c.${i}`) ?? 0;
    const len = v >= 99.5 ? 3 : v >= 9.5 ? 2 : 1;
    const need = (x > 0 ? 1 : 0) + (brk !== null && brk === i && i > 0 ? 2 : 0) + len;
    if (x > 0 && x + need > w) {
      rows++;
      x = 0;
    }
    x += need;
  }
  return nc === 0 ? 0 : rows;
}

function coreNumbersB(app: App, g: Reg, nc: number): number {
  if (nc === 0) return 0;
  let x = 0,
    y = 0;
  const e = app.info.num("cores.e");
  const brk = e !== null ? sys.clampUsize(e, nc) : null;
  for (let i = 0; i < nc; i++) {
    const v = app.dir.get(`c.${i}`);
    const t = cap(8, sys.fmtD(clampI(v ?? 0, 0, 100), 0));
    const sep = brk !== null && brk === i && i > 0;
    const need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + t.length;
    if (x > 0 && x + need > g.r.w) {
      y++;
      x = 0;
    }
    if (y >= g.r.h) return y;
    if (x > 0) x++;
    if (sep) {
      g.put(x, y, 0x2502, plain);
      x += 2;
    }
    x += g.text(x, y, t, pctStyle(v));
  }
  return y + 1;
}

function gpuLine(app: App, g: Reg, row: GpuRow): void {
  const w = g.r.w;
  const mem = row.used !== null && row.total !== null ? cap(32, `${mib(row.used)}/${mib(row.total)}`) : "";
  const temp = row.temp !== null ? cap(16, `${sys.fmtD(row.temp, 0)}°C`) : "";
  const watts = row.watts !== null ? tui.wattsStr(row.watts) : "";
  const lw = Math.max(4, ulen(row.label) + 1);
  const lens = [6, ulen(mem), 6, ulen(temp), ulen(watts)];
  if (mem.length === 0) lens[1] = 0;
  if (row.temp === null) lens[2] = 0;
  let right = 5;
  for (const l of lens) if (l > 0) right += 1 + l;
  let k = lens.length;
  while (k > 0 && lw + 8 + right > w) {
    k--;
    if (lens[k]! > 0) right -= 1 + lens[k]!;
    lens[k] = 0;
  }
  const mw = sub(w, lw + right);
  g.text(0, 0, row.label, bold);
  if (mw > 0) g.meterAt(lw, 0, mw, row.util);
  let x = lw + mw;
  g.textR(x + 5, 0, row.util !== null ? pct0(row.util) : "", pctStyle(row.util));
  x += 5;
  if (lens[0]! > 0) {
    g.graphAt(x + 1, 0, 5, 1, pick(app, app.h_gpu[row.gi]!, app.z.gpu[row.gi]!), { grad: T().cpu, color: "value", baseline: T().inactive_fg });
    x += 6;
  }
  if (lens[1]! > 0) {
    x++;
    x += g.text(x, 0, mem, plain);
  }
  if (lens[2]! > 0) {
    g.graphAt(x + 1, 0, 5, 1, track(app, `${row.prefix}.t`), { grad: T().temp, color: "value", baseline: T().inactive_fg });
    x += 6;
  }
  if (lens[3]! > 0) {
    x++;
    x += g.text(x, 0, temp, tempStyle(row.temp!));
  }
  if (lens[4]! > 0) {
    x++;
    x += g.text(x, 0, watts, plain);
  }
}

function loadLine(app: App, g: Reg, right: boolean): void {
  const d = app.dir;
  const l1 = d.get("load1");
  if (l1 === null) return;
  const l5 = d.get("load5");
  const t = l5 !== null ? cap(64, `${sys.fmtD(l1, 2)} ${sys.fmtD(l5, 2)} ${sys.fmtD(d.get("load15") ?? 0, 2)}`) : cap(64, sys.fmtD(l1, 2));
  const nc = app.info.num("cores") ?? 1;
  const x0 = right ? sub(g.r.w, 10 + ulen(t)) : 0;
  const x = x0 + g.text(x0, 0, "Load avg: ", plain);
  g.text(x, 0, t, pctStyle((100 * l1) / Math.max(nc, 1)));
}

// ---------------------------------------------------------------- memory

function memInks(): Ink[] {
  const t = T();
  const u = t.used.e;
  const c = t.cached.e;
  const comp = rgb(fl((r8(u) + r8(c)) / 2), fl((g8(u) + g8(c)) / 2), fl((b8(u) + b8(c)) / 2));
  return [u, t.available.e, comp, t.cached.m];
}
const MEM_NAMES_MAC = ["app", "wired", "comp", "cache"];
const MEM_NAMES_LINUX = ["used", "kernel", "zram", "cache"];

function memBox(app: App, r: Rect): void {
  const s = app.scr;
  const d = app.dir;
  const inn = box(s, r, T().mem_box, "", "mem");
  if (inn.r.w < 8 || inn.r.h === 0) return;
  const pm = d.get("psi.mem");
  if (pm !== null && pm >= 1) {
    if (!bare) borderText(s, r, 2, r.h - 1, cap(64, ` memory pressure ${sys.fmtD(pm, 0)}% stalled · io ${sys.fmtD(d.get("psi.io") ?? 0, 0)}% `), warnSt());
  }
  const total = d.get("mem.total");
  if (total === null) {
    inn.text(0, 0, "no memory data", plain);
    return;
  }
  if (app.memSplit) return memSplit(app, inn, total);
  const inks = memInks();
  const compName = d.map.has("mem.comp") ? "mem.comp" : d.map.has("zram.mem") ? "zram.mem" : null;
  const v = [d.get("mem.app") ?? 0, d.get("mem.wired") ?? 0, compName !== null ? (d.get(compName) ?? 0) : 0, 0];
  const free = d.get("mem.free") ?? 0;
  const rest = Math.max(0, total - v[0]! - v[1]! - v[2]! - free);
  v[3] = Math.min(d.get("mem.cache") ?? rest, rest);
  const used = v[0]! + v[1]! + v[2]!;
  const pct = (100 * used) / Math.max(total, 1);
  const full = cap(40, `${mib(used)}/${mib(total)}`);
  const right = inn.r.w >= 4 + 6 + 5 + ulen(full) + 1 ? full : mib(used);
  inn.text(0, 0, "RAM", bold);
  const bw = sub(inn.r.w, 4 + 5 + ulen(right) + 1);
  if (bw > 0) {
    let acc = 0;
    let drawn = 0;
    for (let k = 0; k < 4; k++) {
      if (k === 2 && compName === null) continue;
      acc += v[k]!;
      const upto = Math.trunc(zround(clampI(acc / total, 0, 1) * bw));
      for (; drawn < upto; drawn++) inn.put(4 + drawn, 0, 0x25a0, { fg: inks[k]! });
    }
    for (; drawn < bw; drawn++) inn.put(4 + drawn, 0, 0x25a0, { fg: T().meter_bg });
  }
  inn.textR(4 + bw + 5, 0, pct0(pct), pctStyle(pct));
  inn.textR(inn.r.w, 0, right, plain);
  if (inn.r.h < 2) return;
  let x = 0;
  let ly = 1;
  const linux = (app.info.get("os") ?? "") === "linux";
  const names = linux ? MEM_NAMES_LINUX : MEM_NAMES_MAC;
  const avail = d.get("mem.avail");
  for (let k = 0; k < 6; k++) {
    if (k === 2 && compName === null) continue;
    if (k === 5 && (!linux || avail === null)) continue;
    const t = k < 4 ? cap(32, `${names[k]} ${mib(v[k]!)}`) : k === 4 ? cap(32, `free ${mib(free)}`) : cap(32, `avail ${mib(avail!)}`);
    const tst: Style = k < 4 ? plain : st(T().free.m);
    const need = ulen(t) + (k < 4 ? 1 : 0);
    if (x > 0 && x + need > inn.r.w) {
      if (ly + 1 >= sub(inn.r.h, 1)) break;
      ly++;
      x = 0;
    }
    if (k < 4) x += inn.text(x, ly, "■", { fg: inks[k]! });
    x += inn.text(x, ly, t, tst) + 1;
  }
  if (inn.r.h < ly + 2) return;
  const srcs = [track(app, "mem.app"), track(app, "mem.wired"), compName !== null ? track(app, compName) : NONE, track(app, "mem.cache")];
  stackedGraph(inn.sub(0, ly + 1, inn.r.w, inn.r.h - ly - 1), srcs, inks, total);
}

function stackedGraph(g: Reg, srcs: Src[], inks: Ink[], top: number): void {
  const w = g.r.w;
  const h = g.r.h;
  if (w === 0 || h === 0 || !(top > 0)) return;
  const n = 2 * w;
  const dots = h * 4;
  const ns = srcs.length;
  const cum = [new Array<number>(ns + 1).fill(0), new Array<number>(ns + 1).fill(0)];
  for (let cx = 0; cx < w; cx++) {
    for (let sb = 0; sb < 2; sb++) {
      let acc = 0;
      cum[sb]![0] = 0;
      srcs.forEach((src, k) => {
        acc += src.at(n, 2 * cx + sb) ?? 0;
        cum[sb]![k + 1] = Math.trunc(zround(clampI(acc / top, 0, 1) * dots));
      });
    }
    for (let row = 0; row < h; row++) {
      const base = (h - 1 - row) * 4;
      const fl0 = Math.min(4, sub(cum[0]![ns]!, base));
      const fr0 = Math.min(4, sub(cum[1]![ns]!, base));
      if (fl0 === 0 && fr0 === 0) {
        g.put(cx, row, 0x20, {});
        continue;
      }
      let best = 0,
        bestN = 0;
      for (let k = 0; k < ns; k++) {
        let cnt = 0;
        for (let sb = 0; sb < 2; sb++) {
          const lo = Math.max(cum[sb]![k]!, base);
          const hi = Math.min(cum[sb]![k + 1]!, base + 4);
          cnt += sub(hi, lo);
        }
        if (cnt > bestN) {
          bestN = cnt;
          best = k;
        }
      }
      g.put(cx, row, graph.cell(fl0, fr0, "up"), { fg: inks[best]! });
    }
  }
}

function memGrad(series: string): graph.Grad {
  if (series.endsWith(".avail")) return T().available;
  if (series.endsWith(".cache")) return T().cached;
  if (series.endsWith(".free")) return T().free;
  return T().used;
}

function memSplit(app: App, inn: Reg, total: number): void {
  const d = app.dir;
  const mac = (app.info.get("os") ?? "") === "macos";
  const items = mac
    ? [
        ["App", "mem.app"],
        ["Wired", "mem.wired"],
        ["Compressed", "mem.comp"],
        ["Cached", "mem.cache"],
        ["Free", "mem.free"],
      ]
    : [
        ["Used", "mem.app"],
        ["Kernel", "mem.wired"],
        ["Zram", "zram.mem"],
        ["Cached", "mem.cache"],
        ["Free", "mem.free"],
        ["Available", "mem.avail"],
      ];
  inn.text(0, 0, "Total:", bold);
  inn.textR(inn.r.w, 0, mib(total), bold);
  const rows = inn.r.h - 1;
  const per = fl(rows / items.length);
  for (let i = 0; i < items.length; i++) {
    const [label, series] = items[i]! as [string, string];
    const v = d.get(series);
    const pct = v !== null ? (100 * v) / Math.max(total, 1) : null;
    const val = v !== null ? mib(v) : "-";
    const ptxt = pct !== null ? pct0(pct) : "";
    const src = track(app, series);
    if (per >= 2) {
      const y = 1 + i * per;
      const x = inn.text(0, y, `${label}:`, plain);
      inn.textR(Math.max(x + 5, 16), y, ptxt, pctStyle(pct));
      inn.textR(inn.r.w, y, val, plain);
      inn.graphAt(0, y + 1, inn.r.w, per - 1, src, { top: total, grad: memGrad(series) });
    } else {
      const y = 1 + i;
      if (y >= inn.r.h) break;
      const lw = inn.r.w >= 30 ? 12 : 6;
      inn.text(0, y, `${tui.ucut(label, lw - 1)}:`, plain);
      inn.textR(lw + 4, y, ptxt, pctStyle(pct));
      const vw = ulen(val);
      const gx = lw + 5;
      if (inn.r.w > gx + vw + 2) inn.graphAt(gx, y, inn.r.w - gx - vw - 1, 1, src, { top: total, color: "value", grad: memGrad(series) });
      inn.textR(inn.r.w, y, val, plain);
    }
  }
}

// ---------------------------------------------------------------- disks

type DiskKind = "fs" | "swap" | "bare";
interface DiskEnt {
  label: string;
  kind: DiskKind;
  size: number;
  used: number;
  ms: MaxSrc;
  hasIo: boolean;
  rd: number;
  wr: number;
  util: number | null;
}
function entRows(e: DiskEnt, m: number): number {
  if (e.kind === "fs") return m;
  if (e.kind === "swap") return m === 4 ? 3 : m >= 2 ? 2 : 1;
  return m >= 2 ? 2 : 1;
}
const newEnt = (label: string, kind: DiskKind): DiskEnt => ({ label, kind, size: 0, used: 0, ms: new MaxSrc(), hasIo: false, rd: 0, wr: 0, util: null });

function diskBox(app: App, r: Rect): void {
  const s = app.scr;
  const d = app.dir;
  const inn = box(s, r, T().mem_box, "", "disks");
  if (inn.r.w < 12 || inn.r.h === 0) return;
  const ents: DiskEnt[] = [];
  let onlyDisk: string | null = null;
  let ndisk = 0;
  for (const name of d.names)
    if (name.startsWith("d.") && name.endsWith(".u") && sys.byteLen(name) >= 4) {
      ndisk++;
      onlyDisk = name.slice(2, name.length - 2);
    }
  if (ndisk !== 1) onlyDisk = null;
  for (const name of d.names) {
    if (ents.length + 2 >= 24) break;
    if (!name.startsWith("fs.") || !name.endsWith(".size") || sys.byteLen(name) < 8) continue;
    const label = name.slice(3, name.length - 5);
    const e = newEnt(label, "fs");
    e.size = d.get(name) ?? 0;
    e.used = d.get(`fs.${label}.used`) ?? 0;
    for (const dev of (app.info.get(`fs.${label}.dev`) ?? onlyDisk ?? "").split(",")) {
      if (dev.length === 0) continue;
      const src = track(app, `d.${dev}.u`);
      if (src === NONE) continue;
      if (e.ms.srcs.length < 8) e.ms.srcs.push(src);
      e.hasIo = true;
      e.rd += d.get(`d.${dev}.r`) ?? 0;
      e.wr += d.get(`d.${dev}.w`) ?? 0;
    }
    ents.push(e);
  }
  const swapTotal = d.get("swap.total") ?? 0;
  if (btheme.opts.swap_disk && swapTotal > 0) {
    const e = newEnt("swap", "swap");
    e.size = swapTotal;
    e.used = d.get("swap.used") ?? 0;
    ents.push(e);
  }
  if (onlyDisk === null)
    for (const name of d.names) {
      if (ents.length === 24) break;
      if (!name.startsWith("d.") || !name.endsWith(".u") || sys.byteLen(name) < 4) continue;
      const dev = name.slice(2, name.length - 2);
      let claimed = false;
      for (const e of ents) {
        if (e.kind !== "fs") continue;
        for (const x of (app.info.get(`fs.${e.label}.dev`) ?? "").split(",")) if (x === dev) claimed = true;
      }
      if (claimed) continue;
      const e = newEnt(dev, "bare");
      e.hasIo = true;
      e.ms.srcs.push(track(app, name));
      e.rd = d.get(`d.${dev}.r`) ?? 0;
      e.wr = d.get(`d.${dev}.w`) ?? 0;
      e.util = d.get(name);
      ents.push(e);
    }
  if (ents.length === 0) {
    inn.text(0, 0, "no filesystems", plain);
    return;
  }
  let mode = 4;
  while (mode > 1) {
    let need = 0;
    for (const e of ents) need += entRows(e, mode);
    if (need <= inn.r.h) break;
    mode--;
  }
  let y = 0;
  ents.forEach((e, ei) => {
    if (y >= inn.r.h) return;
    const g = inn.sub(0, y, inn.r.w, entRows(e, mode));
    y += entRows(e, mode);
    const ec = { ...e };
    if (e.kind !== "swap") ec.label = tui.masked(2, "disk", ei + 1, e.label);
    diskEntry(g, ec, mode);
  });
}

function diskEntry(g: Reg, e: DiskEnt, mode: number): void {
  const w = g.r.w;
  const lw = Math.min(Math.max(ulen(e.label), 4), 12);
  const pct = e.size > 0 ? (100 * e.used) / e.size : null;
  if (mode === 1) {
    g.text(0, 0, tui.ucut(e.label, lw), titleSt());
    if (e.kind === "bare") return ioLine(g, lw + 1, e, true);
    const tail = cap(40, `${mib(e.used)}/${mib(e.size)}`);
    const mx = lw + 1;
    const room = sub(w, mx + 5 + ulen(tail) + 1);
    if (room > 0) g.meterG(mx, 0, room, pct, T().used);
    g.textR(mx + room + 5, 0, pct !== null ? pct0(pct) : "", pctStyle(pct));
    g.textR(w, 0, tail, plain);
    return;
  }
  g.text(0, 0, tui.ucut(e.label, lw), titleSt());
  const sizeS = e.kind === "bare" ? "" : mib(e.size);
  let x = Math.min(sys.byteLen(e.label), lw);
  const end = sub(w, ulen(sizeS) + 1);
  const rates = e.hasIo && btheme.opts.io_stat ? cap(48, ` ▼${human(e.rd * 1024, "")} ▲${human(e.wr * 1024, "")} `) : "";
  const rx = sub(end, ulen(rates));
  for (; x < sub(w, ulen(sizeS)); x++) g.put(x, 0, 0x2500, divSt());
  if (rates.length > 0 && rx > lw + 2) g.text(rx, 0, rates, plain);
  if (sizeS.length > 0) g.textR(w, 0, sizeS, plain);
  let y = 1;
  if ((mode >= 3 || e.kind === "bare") && e.hasIo && y < g.r.h) {
    ioLine(g.sub(0, y, w, 1), 0, e, false);
    y++;
  }
  if (e.kind === "bare") return;
  const rowsLeft = sub(g.r.h, y);
  const fields = [
    { l: "Used:", v: e.used, grad: T().used },
    { l: "Free:", v: Math.max(0, e.size - e.used), grad: T().free },
  ];
  for (const f of fields.slice(0, Math.min(rowsLeft, 2))) {
    const fp = e.size > 0 ? (100 * f.v) / e.size : null;
    const vs = mib(f.v);
    g.text(1, y, f.l, plain);
    g.textR(11, y, fp !== null ? pct0(fp) : "", pctStyle(fp));
    const mx = 12;
    if (w > mx + ulen(vs) + 2) g.meterG(mx, y, w - mx - ulen(vs) - 1, fp, f.grad);
    g.textR(w, y, vs, plain);
    y++;
  }
}

function ioLine(g: Reg, x0: number, e: DiskEnt, rates: boolean): void {
  const w = g.r.w;
  const tail = rates ? cap(48, `▼${human(e.rd * 1024, "")} ▲${human(e.wr * 1024, "")} ${e.util !== null ? cap(8, `${sys.padR(sys.fmtD(e.util, 0), 3)}%`) : ""}`) : "";
  const tx = sub(w, ulen(tail));
  if (tail.length > 0 && tx > x0 + 1) g.textR(w, 0, tail, plain);
  g.text(x0 + 1, 0, "IO%", plain);
  const gx = x0 + 5;
  const gend = tail.length > 0 ? sub(tx, 1) : sub(w, 1);
  if (gend > gx + 2) g.graphAt(gx, 0, gend - gx, 1, e.ms, { grad: T().cpu, color: "value", baseline: T().inactive_fg });
}

// ---------------------------------------------------------------- network

function netBox(app: App, r: Rect): void {
  const s = app.scr;
  const d = app.dir;
  const col = T().net_box;
  const inn = box(s, r, col, "", "net");
  if (inn.r.w < 10 || inn.r.h < 2) return;
  let best = "";
  let bestTot = -1;
  let rxTot: number | null = null;
  let txTot: number | null = null;
  for (const name of d.names) {
    if (!name.startsWith("n.") || !name.endsWith(".rxtot") || sys.byteLen(name) < 8) continue;
    const ifn = name.slice(2, name.length - 6);
    const kind = app.ifaceKind(ifn);
    if (kind !== "ether" && kind !== "wifi") continue;
    const rt = d.get(name) ?? 0;
    const tt = d.get(`n.${ifn}.txtot`) ?? 0;
    rxTot = (rxTot ?? 0) + rt;
    txTot = (txTot ?? 0) + tt;
    if (rt + tt > bestTot) {
      bestTot = rt + tt;
      best = ifn;
    }
  }
  if (best.length === 0) {
    for (const name of d.names)
      if (name.startsWith("n.") && name.endsWith(".rx") && sys.byteLen(name) >= 5) {
        const ifn = name.slice(2, name.length - 3);
        const kind = app.ifaceKind(ifn);
        if (kind === "ether" || kind === "wifi") {
          best = ifn;
          break;
        }
      }
  }
  {
    let x = 2 + tagWidth([{ t: "net", st: plain }]);
    const ip = best.length > 0 && tui.privacy === 0 ? (app.info.get(`addr.${best}`) ?? "") : "";
    x += tag(s, r, x, 0, col, [{ t: ip, st: titleSt() }], false);
    let end = r.w - 1;
    if (tui.privacy < 2) end = sub(end, tagR(s, r, end, 0, col, [{ t: best, st: titleSt() }], false));
    const syncSt = app.netSync ? titleSt() : inactive();
    if (end > x + 8)
      tagR(
        s,
        r,
        end,
        0,
        col,
        [
          { t: "s", st: hiSt() },
          { t: "ync", st: syncSt },
        ],
        false,
      );
  }
  {
    let tsRx: number | null = null;
    let tsTx: number | null = null;
    for (const name of d.names) {
      if (!name.startsWith("n.") || name.length < 6) continue;
      const isRx = name.endsWith(".rx");
      if (!isRx && !name.endsWith(".tx")) continue;
      if (app.ifaceKind(name.slice(2, name.length - 3)) !== "tailscale") continue;
      const v = (d.get(name) ?? 0) * 1024;
      if (isRx) tsRx = (tsRx ?? 0) + v;
      else tsTx = (tsTx ?? 0) + v;
    }
    if (tsRx !== null || tsTx !== null) {
      const t = cap(80, `${tui.vpnLabel()} ▼${rateStr(tsRx ?? 0)} ▲${rateStr(tsTx ?? 0)}`);
      if (!bare) tagR(s, r, r.w - 1, r.h - 1, col, [{ t, st: gtext() }], true);
    }
  }
  const der = app.derive(app.dir);
  const zoomed = app.zoomed();
  const rxSrc = pick(app, app.h_rx, app.z.rx);
  const txSrc = pick(app, app.h_tx, app.z.tx);
  const ibW = 27;
  const side = inn.r.w >= ibW + 20 && inn.r.h >= 6;
  const infoRows = side ? 0 : Math.min(2, sub(inn.r.h, 2));
  const gw = side ? inn.r.w - ibW : inn.r.w;
  const ghTotal = inn.r.h - infoRows;
  const upH = fl((ghTotal + 1) / 2);
  const dnH = ghTotal - upH;
  const n = 2 * gw;
  const rxMax = srcMax(rxSrc, n);
  const txMax = srcMax(txSrc, n);
  let rtop = niceRate(rxMax);
  let ttop = niceRate(txMax);
  if (app.netSync) {
    rtop = Math.max(rtop, ttop);
    ttop = rtop;
  }
  inn.graphAt(0, 0, gw, upH, rxSrc, { top: rtop, dir: "up", grad: T().download });
  inn.graphAt(0, upH, gw, dnH, txSrc, { top: ttop, dir: "down", grad: T().upload });
  if (gw > 8) {
    inn.text(0, 0, human(rtop, "", 24), gtext());
    if (dnH > 0) inn.text(0, ghTotal - 1, human(ttop, "", 24), gtext());
  }
  const rx = der.rx ?? 0;
  const tx = der.tx ?? 0;
  if (side) {
    const per = inn.r.h >= 10 ? 3 : inn.r.h >= 8 ? 2 : 1;
    const gap = inn.r.h >= 2 * per + 3 ? 1 : 0;
    const bh = 2 * per + gap + 2;
    const br = R(inn.r.x + gw, inn.r.y + fl(sub(inn.r.h, bh) / 2), ibW, Math.min(bh, inn.r.h));
    frame(s, br, T().div_line);
    tag(s, br, 2, 0, T().div_line, [{ t: "download", st: titleSt() }], false);
    tag(s, br, 2, br.h - 1, T().div_line, [{ t: "upload", st: titleSt() }], true);
    const g = new Reg(s, br).sub(1, 1, br.w - 2, sub(br.h, 2));
    netInfo(g, 0, per, "▼", T().download.e, rx, rxMax, rxTot, zoomed);
    netInfo(g, per + gap, per, "▲", T().upload.e, tx, txMax, txTot, zoomed);
  } else if (infoRows > 0) {
    const y0 = ghTotal;
    inn.text(0, y0, cap(96, `▼ ${rateStr(rx)}  ▲ ${rateStr(tx)}`), plain);
    if (infoRows > 1) {
      const t2 = rxTot !== null ? cap(96, `Total ▼ ${human(rxTot * 1048576, "", 24)} ▲ ${human((txTot ?? 0) * 1048576, "", 24)}`) : cap(96, `Top ▼ ${rateStr(rxMax)} ▲ ${rateStr(txMax)}`);
      inn.text(0, y0 + 1, t2, plain);
    }
  }
}

function netInfo(g: Reg, y: number, rows: number, arrow: string, col: Ink, now: number, top: number, total: number | null, zoomed: boolean): void {
  if (rows === 0 || y >= g.r.h) return;
  g.text(0, y, arrow, st(col));
  g.text(2, y, cap(64, `${rateStr(now)} (${mbps(now)})`), plain);
  if (rows > 1 && y + 1 < g.r.h) {
    g.text(0, y + 1, arrow, st(col));
    g.text(2, y + 1, zoomed ? "Peak:" : "Top:", plain);
    g.textR(g.r.w, y + 1, rateStr(top), plain);
  }
  if (rows > 2 && y + 2 < g.r.h && total !== null) {
    g.text(0, y + 2, arrow, st(col));
    g.text(2, y + 2, "Total:", plain);
    g.textR(g.r.w, y + 2, human(total * 1048576, "", 24), plain);
  }
}
