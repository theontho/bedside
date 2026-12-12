// Terminal output: a cell grid with front/back buffers; each frame writes only
// changed cells (cursor moves + SGR + UTF-8) in one write. Mirrors testlangs/zig/src/term.zig.
import * as tty from "node:tty";
import * as sys from "./sys.ts";

/** A colour packed as kind << 24 | value (kind 0 default, 1 ansi, 2 x256, 3 rgb). */
export type Ink = number;
export const INK_NONE = 0;
export const C = { default: 0, red: 1, green: 2, yellow: 3, blue: 4, magenta: 5, cyan: 6, white: 7 } as const;
export type Color = (typeof C)[keyof typeof C];

export function ansi(col: number): Ink {
  return col === 0 ? 0 : (1 << 24) | col;
}
export function idx(i: number): Ink {
  return (2 << 24) | (i & 0xff);
}
export function rgb(r: number, g: number, b: number): Ink {
  return (3 << 24) | ((r & 0xff) << 16) | ((g & 0xff) << 8) | (b & 0xff);
}
export const inkKind = (k: Ink) => k >>> 24;
export const r8 = (k: Ink) => (k >>> 16) & 0xff;
export const g8 = (k: Ink) => (k >>> 8) & 0xff;
export const b8 = (k: Ink) => k & 0xff;

export interface Style {
  fg?: Ink;
  bg?: Ink;
  bold?: boolean;
  dim?: boolean;
}
export const PLAIN: Style = {};
export const DIM: Style = { dim: true };
export const BOLD: Style = { bold: true };
export function fgc(col: number): Style {
  return { fg: ansi(col) };
}
export function ink(k: Ink): Style {
  return { fg: k };
}
/** Style as two comparable integers: fg | bold << 26 | dim << 27, and bg. */
export function stA(st: Style): number {
  return ((st.fg ?? 0) | (st.bold ? 1 << 26 : 0) | (st.dim ? 1 << 27 : 0)) >>> 0;
}
export function stB(st: Style): number {
  return st.bg ?? 0;
}

export type ColorMode = "truecolor" | "x256";
export let colorMode: ColorMode = "x256";
export function setColorMode(m: ColorMode): void {
  colorMode = m;
}
export function detectColorMode(): ColorMode {
  const ct = sys.getenv("COLORTERM");
  return ct === "truecolor" || ct === "24bit" ? "truecolor" : "x256";
}

export function to256(r: number, g: number, b: number): number {
  const f = (x: number) => (x < 48 ? 0 : x < 115 ? 1 : Math.floor((x - 35) / 40));
  const lvl = (i: number) => (i === 0 ? 0 : 55 + i * 40);
  const qr = f(r),
    qg = f(g),
    qb = f(b);
  const cube = 16 + 36 * qr + 6 * qg + qb;
  const avg = Math.floor((r + g + b) / 3);
  const gi = avg > 238 ? 23 : Math.max(0, Math.floor((avg - 3) / 10));
  const gv = 8 + gi * 10;
  const d = (ar: number, ag: number, ab: number, br: number, bg: number, bb: number) => (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb);
  const dc = d(r, g, b, lvl(qr), lvl(qg), lvl(qb));
  const dg = d(r, g, b, gv, gv, gv);
  return dg < dc ? 232 + gi : cube;
}

function inkSgr(k: Ink, bg: boolean): string {
  switch (inkKind(k)) {
    case 1:
      return `;${bg ? 4 : 3}${k & 7}`;
    case 2:
      return `;${bg ? 48 : 38};5;${k & 0xff}`;
    case 3:
      return colorMode === "truecolor" ? `;${bg ? 48 : 38};2;${r8(k)};${g8(k)};${b8(k)}` : `;${bg ? 48 : 38};5;${to256(r8(k), g8(k), b8(k))}`;
    default:
      return "";
  }
}

/** SGR for a style given as its two packed integers. */
export function sgrAB(a: number, b: number): string {
  let s = "\x1b[0";
  if (a & (1 << 26)) s += ";1";
  if (a & (1 << 27)) s += ";2";
  s += inkSgr(a & 0x3ffffff, false);
  s += inkSgr(b, true);
  return s + "m";
}
export function sgr(st: Style): string {
  return sgrAB(stA(st), stB(st));
}

/** Code points of a string, decoding nothing more (strings are already Unicode). */
export function* codepoints(s: string): Generator<number> {
  for (const ch of s) yield ch.codePointAt(0)!;
}

export class Screen {
  w = 0;
  h = 0;
  ch = new Uint32Array(0);
  a = new Uint32Array(0);
  b = new Uint32Array(0);
  fch = new Uint32Array(0);
  fa = new Uint32Array(0);
  fb = new Uint32Array(0);
  full = true;
  clipped = 0;

  /** A grid that is drawn into but never flushed (the host view's page
   * taller than the window). */
  resizeGrid(w: number, h: number): void {
    if (w === this.w && h === this.h) return;
    const n = w * h;
    this.ch = new Uint32Array(n);
    this.a = new Uint32Array(n);
    this.b = new Uint32Array(n);
    this.w = w;
    this.h = h;
  }

  resize(w: number, h: number): void {
    if (w === this.w && h === this.h) return;
    const n = w * h;
    this.ch = new Uint32Array(n);
    this.a = new Uint32Array(n);
    this.b = new Uint32Array(n);
    this.fch = new Uint32Array(n);
    this.fa = new Uint32Array(n);
    this.fb = new Uint32Array(n);
    this.w = w;
    this.h = h;
    this.full = true;
  }

  clear(): void {
    this.ch.fill(32);
    this.a.fill(0);
    this.b.fill(0);
  }

  put(x: number, y: number, ch: number, st: Style): void {
    if (x >= this.w || y >= this.h || x < 0 || y < 0) {
      this.clipped++;
      return;
    }
    const i = y * this.w + x;
    this.ch[i] = ch;
    this.a[i] = stA(st);
    this.b[i] = stB(st);
  }

  /** Write text at (x, y), clipped at `maxw` cells; returns cells used. */
  text(x: number, y: number, str: string, st: Style, maxw: number): number {
    let n = 0;
    if (maxw <= 0) return 0;
    const a = stA(st),
      b = stB(st);
    for (const c of str) {
      if (n >= maxw) break;
      const cp = c.codePointAt(0)!;
      const px = x + n;
      if (px >= this.w || y >= this.h || px < 0 || y < 0) this.clipped++;
      else {
        const i = y * this.w + px;
        this.ch[i] = cp;
        this.a[i] = a;
        this.b[i] = b;
      }
      n++;
    }
    return n;
  }

  repeat(x: number, y: number, ch: number, n: number, st: Style): void {
    for (let i = 0; i < n; i++) this.put(x + i, y, ch, st);
  }

  /** Emit changed cells and swap; returns the escape-coded frame. */
  frame(): string {
    const parts: string[] = [];
    if (this.full) parts.push("\x1b[0m\x1b[2J");
    let curA = -1,
      curB = -1;
    let cx = -1,
      cy = -1;
    const w = this.w;
    for (let y = 0; y < this.h; y++) {
      for (let x = 0; x < w; x++) {
        const i = y * w + x;
        const ch = this.ch[i]!,
          a = this.a[i]!,
          b = this.b[i]!;
        if (!this.full && ch === this.fch[i] && a === this.fa[i] && b === this.fb[i]) continue;
        if (cy !== y || cx !== x) parts.push(`\x1b[${y + 1};${x + 1}H`);
        if (a !== curA || b !== curB) {
          parts.push(sgrAB(a, b));
          curA = a;
          curB = b;
        }
        parts.push(ch > 0x10ffff || (ch >= 0xd800 && ch <= 0xdfff) ? "?" : String.fromCodePoint(ch));
        cx = x + 1;
        cy = y;
      }
    }
    if (parts.length > 0) parts.push("\x1b[0m");
    this.fch.set(this.ch);
    this.fa.set(this.a);
    this.fb.set(this.b);
    this.full = false;
    return parts.join("");
  }

  /** Flush changed cells to fd; returns bytes written. */
  flush(fd: number): number {
    const s = this.frame();
    if (s.length === 0) return 0;
    const buf = Buffer.from(s, "utf8");
    try {
      sys.writeAllFd(fd, buf);
    } catch {}
    return buf.length;
  }
}

// ---------------------------------------------------------------- terminal mode

/** Mouse reporting: button presses and releases (1000), motion while a
 * button is held (1002, touch drags), SGR coordinates (1006: no 223-column
 * limit, releases say which button). Wheel and swipe arrive as buttons 64/65. */
export const MOUSE_ON = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
export const MOUSE_OFF = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
export const SCREEN_ON = "\x1b[?1049h\x1b[?25l";
export const SCREEN_OFF = "\x1b[0m\x1b[?25h\x1b[?1049l";

export class Term {
  fdOut = 1;
  /** mouse reporting wanted (on unless --no-mouse or `mouse = false`) */
  mouse = false;
  /** mouse reporting is on now (leave turns it off) */
  mouseActive = false;
  /** in the alternate screen with the raw mode set */
  entered = false;
  /** raw mode is set on stdin (tests use a pipe and no tty) */
  rawIn = true;

  enter(): void {
    this.enterTty(!!(process.stdout as tty.WriteStream).isTTY);
  }

  /** Raw mode, alternate screen, hidden cursor and (on a terminal, when
   * wanted) mouse reporting. Also used on SIGCONT. */
  enterTty(outTty: boolean): void {
    if (sys.isWindows && outTty) {
      try {
        (require("./win32.ts") as typeof import("./win32.ts")).consoleEnter();
      } catch {}
    }
    if (this.rawIn && process.stdin.isTTY) {
      try {
        (process.stdin as tty.ReadStream).setRawMode(true);
      } catch {}
    }
    this.mouseActive = this.mouse && outTty;
    this.entered = true;
    try {
      sys.writeAllFd(this.fdOut, Buffer.from(this.mouseActive ? SCREEN_ON + MOUSE_ON : SCREEN_ON));
    } catch {}
  }

  /** Undo enter: mouse reporting off first (so a terminal never stays in
   * mouse mode), then the main screen, the cursor and the saved mode. A
   * second call writes nothing. */
  leave(): void {
    if (!this.entered) return;
    this.entered = false;
    const seq = this.mouseActive ? MOUSE_OFF + SCREEN_OFF : SCREEN_OFF;
    this.mouseActive = false;
    try {
      sys.writeAllFd(this.fdOut, Buffer.from(seq));
    } catch {}
    try {
      if (this.rawIn && process.stdin.isTTY) (process.stdin as tty.ReadStream).setRawMode(false);
    } catch {}
    if (sys.isWindows) {
      try {
        (require("./win32.ts") as typeof import("./win32.ts")).consoleLeave();
      } catch {}
    }
  }

  size(): [number, number] {
    const out = process.stdout as tty.WriteStream;
    const c = out.columns,
      r = out.rows;
    if (c > 0 && r > 0) return [c, r];
    if (sys.isWindows) {
      try {
        const s = (require("./win32.ts") as typeof import("./win32.ts")).consoleSize();
        if (s) return s;
      } catch {}
    }
    return [80, 24];
  }
}
