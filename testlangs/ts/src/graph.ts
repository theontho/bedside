// Braille graphs and gradient meters for the TUI. Mirrors testlangs/zig/src/graph.zig.
import { type Ink, type Screen, type Style, rgb, r8, g8, b8 } from "./term.ts";

export type Dir = "up" | "down";

/** Anything with `at(n, i)`: the i-th of the last n samples (0 = oldest). */
export interface Src {
  at(n: number, i: number): number | null;
}

const zround = (x: number) => (x < 0 ? -Math.round(-x) : Math.round(x));
const clamp = (v: number, lo: number, hi: number) => (v < lo ? lo : v > hi ? hi : v);

/** A three-stop colour gradient. */
export class Grad {
  constructor(
    public s: Ink,
    public m: Ink,
    public e: Ink,
  ) {}
  at(fracIn: number): Ink {
    const f = zround(clamp(fracIn, 0, 1) * 200) / 200;
    const a = f < 0.5 ? this.s : this.m;
    const b = f < 0.5 ? this.m : this.e;
    const k = f < 0.5 ? f * 2 : (f - 0.5) * 2;
    return rgb(mix(r8(a), r8(b), k), mix(g8(a), g8(b), k), mix(b8(a), b8(b), k));
  }
}
function mix(a: number, b: number, k: number): number {
  return zround(clamp(a + (b - a) * k, 0, 255));
}

export const defaultGrad = new Grad(rgb(0x77, 0xca, 0x9b), rgb(0xcb, 0xc0, 0x6c), rgb(0xdc, 0x4c, 0x4c));
export function gradient(frac: number): Ink {
  return defaultGrad.at(frac);
}
export const BG = rgb(0x24, 0x26, 0x2b);
export const METER_BG = rgb(0x40, 0x40, 0x40);

const UP_LEFT = [6, 2, 1, 0];
const UP_RIGHT = [7, 5, 4, 3];

export function cell(l: number, r: number, dir: Dir): number {
  let bits = 0;
  for (let k = 0; k < Math.min(l, 4); k++) bits |= 1 << (dir === "up" ? UP_LEFT[k]! : UP_LEFT[3 - k]!);
  for (let k = 0; k < Math.min(r, 4); k++) bits |= 1 << (dir === "up" ? UP_RIGHT[k]! : UP_RIGHT[3 - k]!);
  return 0x2800 + bits;
}

/** Dots (0 .. 4h) for value v (an f32) on a scale of `top`. */
export function level(v: number | null, top: number, h: number): number {
  if (v === null) return 0;
  if (!(top > 0) || !(v > 0)) return 0;
  const lv = Math.trunc(zround(clamp(v / top, 0, 1) * (h * 4)));
  return Math.max(lv, 1);
}

export interface Opts {
  top?: number;
  dir?: Dir;
  color?: "height" | "value";
  grad?: Grad;
  background?: boolean;
  baseline?: Ink | null;
}

export function draw(s: Screen, x: number, y: number, w: number, h: number, src: Src, o: Opts = {}): void {
  if (w === 0 || h === 0) return;
  const top = o.top ?? 100;
  const dir = o.dir ?? "up";
  const color = o.color ?? "height";
  const grad = o.grad ?? defaultGrad;
  const n = 2 * w;
  for (let cx = 0; cx < w; cx++) {
    const vl = src.at(n, 2 * cx);
    const vr = src.at(n, 2 * cx + 1);
    const ll = level(vl, top, h);
    const lr = level(vr, top, h);
    const vmax = Math.max(vl ?? 0, vr ?? 0);
    for (let r = 0; r < h; r++) {
      const base = dir === "up" ? (h - 1 - r) * 4 : r * 4;
      const fl = Math.min(4, ll > base ? ll - base : 0);
      const fr = Math.min(4, lr > base ? lr - base : 0);
      const st: Style = { bg: o.background ? BG : 0 };
      if (fl === 0 && fr === 0) {
        const baseRow = dir === "up" ? r === h - 1 : r === 0;
        if (o.baseline !== undefined && o.baseline !== null && baseRow) {
          s.put(x + cx, y + r, cell(1, 1, dir), { fg: o.baseline });
          continue;
        }
        s.put(x + cx, y + r, 32, st);
        continue;
      }
      const frac = color === "height" ? (dir === "up" ? h - r : r + 1) / h : top > 0 ? vmax / top : 0;
      st.fg = grad.at(frac);
      s.put(x + cx, y + r, cell(fl, fr, dir), st);
    }
  }
}

export interface MeterOpts {
  grad?: Grad;
  empty?: Ink;
  reverse?: boolean;
}

export function meter(s: Screen, x: number, y: number, w: number, pct: number | null, o: MeterOpts = {}): void {
  const grad = o.grad ?? defaultGrad;
  const empty = o.empty ?? METER_BG;
  if (pct === null) {
    s.repeat(x, y, 0x25a0, w, { fg: empty });
    return;
  }
  const fw = w;
  const n = Math.trunc(zround((clamp(pct, 0, 100) / 100) * fw));
  for (let i = 0; i < w; i++) {
    const pos = (i + 1) / fw;
    if (i < n) s.put(x + i, y, 0x25a0, { fg: grad.at(o.reverse ? 1 - pos + 1 / fw : pos) });
    else s.put(x + i, y, 0x25a0, { fg: empty });
  }
}

export function niceTop(max: number): number {
  if (!(max > 0)) return 1;
  const e = Math.floor(Math.log10(max));
  const p = Math.pow(10, e);
  for (const m of [1, 2, 5, 10]) if (m * p >= max * (1 - 1e-12)) return m * p;
  return 10 * p;
}

/** A Float32Array of samples as a graph source (NaN = missing). */
export class Slice implements Src {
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
}
