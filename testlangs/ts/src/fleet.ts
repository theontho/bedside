// Fleet view: every host in the hosts table at once, one btop-style box each,
// over its own connections (opened while the view is shown) with the same
// reconnect backoff as the main view. Mirrors testlangs/zig/src/fleet.zig.
import * as dns from "node:dns";
import * as btheme from "./btheme.ts";
import { Buf } from "./codec.ts";
import type { Host as CfgHost } from "./config.ts";
import * as graph from "./graph.ts";
import * as procs from "./procs.ts";
import * as proto from "./proto.ts";
import { Conn } from "./proto.ts";
import * as sys from "./sys.ts";
import { type Ink, type Screen, type Style, rgb, r8, g8, b8 } from "./term.ts";
import * as tui from "./tui.ts";
import { BucketLook, Dir, Hist, Info, type Look, cap, decodeResultZ, gpusOf, human, powerOf, readDirectory, readLive, sub, ulen, waker, zround } from "./tui.ts";

/** Hosts the fleet view connects to and shows (more are counted in the
 * footer); the view scrolls when they do not fit. */
export const MAX_HOSTS = 256;
const MAX_ADDRS = 8;
const MAX_GPU_ROWS = 2;
const PREFILL_SAMPLES = 300;
const PREFILL_NAMES = ["cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"];

type State = "idle" | "connecting" | "live" | "down";

export class FHost {
  conn: Conn | null = null;
  pending = false;
  pendUntilNs = 0;
  gen = 0;
  state: State = "idle";
  dir = new Dir();
  info = new Info();
  have = false;
  /** a live frame arrived on the current connection (until then a
   * reconnected host is not "live", whatever it showed before) */
  liveSeen = false;
  lastT = 0;
  lastFrameNs = 0;
  lastRx = 0;
  reconnectAtNs = 0;
  backoffMs = 0;
  intervalS = 1;
  dup = false;
  prefilled = false;
  filled = false;
  h_cpu = new Hist();
  h_gpu = [new Hist(), new Hist()];
  h_ram = new Hist();
  h_watts = new Hist();
  /** busiest process (daemons with `procs=` in their info), every 5 s */
  topName = "";
  topCpu: number | null = null;
  topReqNs = 0;
  constructor(
    public name: string,
    public addr: string,
    public idx: number,
  ) {}
  label(): string {
    return tui.masked(1, "host ", this.idx + 1, this.info.get("host") ?? this.name);
  }
}

export class Fleet {
  hosts: FHost[];
  isOpen = false;
  private changed = false;
  /** hosts in the table beyond MAX_HOSTS (named in the footer) */
  extra: number;
  /** first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End) */
  scroll = 0;
  /** the grid of the last frame (scroll limits, drag step) */
  grid: Grid = new Grid();

  constructor(hosts: CfgHost[]) {
    this.hosts = hosts.slice(0, MAX_HOSTS).map((h, i) => new FHost(h.name, h.addr, i));
    this.extra = hosts.length - this.hosts.length;
  }

  open(): void {
    this.isOpen = true;
    for (const h of this.hosts) {
      h.backoffMs = 0;
      h.reconnectAtNs = 0;
      if (h.conn === null && !h.pending && !h.dup) this.startConnect(h);
    }
  }

  close(): void {
    this.isOpen = false;
    for (const h of this.hosts) {
      h.conn?.close();
      h.conn = null;
      h.pending = false;
      h.gen++;
      h.reconnectAtNs = 0;
      h.state = "idle";
    }
  }

  /** Connect in the background: a TCP host is resolved first (off the UI
   * thread, again on every attempt) and each of its addresses is tried in
   * order until one connects; every address failed: down (retried with
   * backoff). */
  private startConnect(h: FHost): void {
    h.state = "connecting";
    h.pending = true;
    const gen = ++h.gen;
    const a = proto.parseAddr(h.addr);
    const run = async (): Promise<Conn> => {
      if ("path" in a || a.port < 0) {
        h.pendUntilNs = sys.monoNs() + 3e9;
        return Conn.connect(h.addr, 3000);
      }
      h.pendUntilNs = sys.monoNs() + 10e9; // a lookup that does not finish
      const addrs = (await dns.promises.lookup(a.host, { all: true, verbatim: true })).slice(0, MAX_ADDRS);
      for (const ad of addrs) {
        if (h.gen !== gen) break;
        h.pendUntilNs = sys.monoNs() + 3e9;
        try {
          return await Conn.connect(ad.family === 6 ? `[${ad.address}]:${a.port}` : `${ad.address}:${a.port}`, 3000);
        } catch {}
      }
      throw new Error("Connect");
    };
    run().then(
      (cn) => {
        if (h.gen !== gen || !this.isOpen) {
          cn.close();
          return;
        }
        h.pending = false;
        this.established(h, cn);
        this.changed = true;
        waker.kick();
      },
      () => {
        if (h.gen !== gen) return;
        this.failed(h);
        this.changed = true;
        waker.kick();
      },
    );
  }

  private established(h: FHost, cn: Conn): void {
    h.conn = cn;
    cn.notify = () => waker.kick();
    h.lastRx = cn.rx;
    const b = new Buf();
    proto.end(b, proto.begin(b, proto.Req.info));
    proto.end(b, proto.begin(b, proto.Req.subscribe));
    try {
      cn.send(b.toBytes());
    } catch {
      return this.lost(h);
    }
    h.state = "live";
    h.liveSeen = false;
    h.prefilled = false;
    h.filled = false;
    h.backoffMs = 0;
    h.reconnectAtNs = 0;
    h.lastFrameNs = sys.monoNs();
  }

  private schedule(h: FHost): void {
    h.backoffMs = h.backoffMs === 0 ? 1000 : Math.min(h.backoffMs * 2, 10_000);
    h.reconnectAtNs = sys.monoNs() + h.backoffMs * 1e6;
    h.state = "down";
  }
  private failed(h: FHost): void {
    h.pending = false;
    h.gen++;
    this.schedule(h);
  }
  private lost(h: FHost): void {
    h.conn?.close();
    h.conn = null;
    this.schedule(h);
  }

  /** Read what arrived on every connection; true when something changed. */
  handle(): boolean {
    let changed = this.changed;
    this.changed = false;
    if (!this.isOpen) return changed;
    for (const h of this.hosts) {
      const cn = h.conn;
      if (cn === null) continue;
      if (cn.rx !== h.lastRx) {
        h.lastRx = cn.rx;
        h.lastFrameNs = sys.monoNs();
        this.drain(h);
        changed = true;
      }
      if (h.conn === cn && cn.closed) {
        this.lost(h);
        changed = true;
      }
    }
    return changed;
  }

  tick(): boolean {
    if (!this.isOpen) return false;
    const now = sys.monoNs();
    let changed = false;
    for (const h of this.hosts) {
      if (h.dup) continue;
      if (h.pending && now >= h.pendUntilNs) {
        this.failed(h);
        changed = true;
      }
      const tc = h.conn;
      if (tc !== null && h.have && (h.info.get("procs") ?? "").length > 0 && now - h.topReqNs >= 5e9) {
        h.topReqNs = now;
        try {
          tc.send(new Uint8Array([4, 0, 0, 0, 0x70, 0, 1, 0])); // cpu, n = 1
        } catch {}
      }
      if (h.conn !== null) {
        const quiet = Math.max(3 * h.intervalS * 1e9, 10e9);
        if (sub(now, h.lastFrameNs) > quiet) {
          this.lost(h);
          changed = true;
        }
      }
      if (h.conn === null && !h.pending && h.reconnectAtNs !== 0 && now >= h.reconnectAtNs) {
        h.reconnectAtNs = 0;
        this.startConnect(h);
        changed = true;
      }
    }
    return changed;
  }

  timeoutMs(): number {
    if (!this.isOpen) return 1000;
    const now = sys.monoNs();
    let t = 1000e6;
    for (const h of this.hosts) {
      if (h.reconnectAtNs !== 0) t = Math.min(t, sub(h.reconnectAtNs, now));
      if (h.pending) t = Math.min(t, sub(h.pendUntilNs, now));
    }
    return Math.floor(t / 1e6) + 1;
  }

  /** Headless: wait until every visible host has a live frame (or failed). */
  async gather(ms: number): Promise<void> {
    const until = sys.monoNs() + ms * 1e6;
    while (sys.monoNs() < until) {
      let done = true;
      for (const h of this.hosts) if (!h.dup && !(h.liveSeen && h.filled) && h.state !== "down") done = false;
      if (done) break;
      if (!this.hosts.some((h) => h.conn !== null || h.pending)) break;
      await waker.wait(100);
      this.handle();
      const now = sys.monoNs();
      for (const h of this.hosts) if (h.pending && now >= h.pendUntilNs) this.failed(h);
    }
  }

  private drain(h: FHost): void {
    const cn = h.conn;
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
            try {
              readDirectory(h.dir, fr.payload);
            } catch {}
            if (!h.prefilled) this.prefill(h);
            break;
          case proto.Resp.live:
            h.lastT = readLive(h.dir, fr.payload);
            h.have = true;
            h.liveSeen = true;
            pushHist(h);
            break;
          case proto.Resp.procs:
            onTop(h, fr.payload);
            break;
          case proto.Resp.result:
            this.onResult(h, fr.payload);
            break;
          case proto.Resp.info: {
            h.info.set(fr.payload);
            const iv = h.info.num("interval");
            if (iv !== null) h.intervalS = Math.max(1, sys.clampUsize(iv, 3600));
            this.markDups();
            // a duplicate's connection is closed
            if (h.conn === null) return;
            break;
          }
        }
      } catch {}
    }
  }

  private prefill(h: FHost): void {
    h.prefilled = true;
    const cn = h.conn;
    if (!cn) return;
    const names = PREFILL_NAMES.slice();
    for (const g of gpusOf(h.info)) {
      if (names.length + 2 > 24) break;
      names.push(cap(16, `${g.prefix}.u`), cap(16, `${g.prefix}.pw`));
    }
    const step = h.intervalS;
    const end = sys.now();
    const b = new Buf();
    proto.encodeQuery(b, end - PREFILL_SAMPLES * step, end, step, names);
    try {
      cn.send(b.toBytes());
    } catch {}
  }

  private onResult(h: FHost, payload: Uint8Array): void {
    let r: proto.RFrame;
    try {
      r = decodeResultZ(payload);
    } catch {
      return;
    }
    const gd = gpusOf(h.info);
    h.h_cpu.clear();
    h.h_ram.clear();
    h.h_watts.clear();
    for (const g of h.h_gpu) g.clear();
    const lk = new BucketLook(r);
    for (let i = 0; i < r.nb; i++) {
      lk.i = i;
      h.h_cpu.push(lk.get("cpu"));
      for (let gi = 0; gi < MAX_GPU_ROWS; gi++) h.h_gpu[gi]!.push(gi < gd.length ? lk.get(cap(16, `${gd[gi]!.prefix}.u`)) : null);
      h.h_ram.push(ramPct(lk));
      h.h_watts.push(powerOf(h.info, lk).total);
    }
    if (h.have) pushHist(h);
    h.filled = true;
  }

  /** Hide every host that reports the same name as an earlier, visible
   * one. Run over all hosts after each info frame, so the earlier entry
   * wins whichever host answers first. */
  markDups(): void {
    this.hosts.forEach((h, i) => {
      if (h.dup) return;
      const name = h.info.get("host");
      if (name === null) return;
      for (const o of this.hosts.slice(0, i)) {
        if (o.dup) continue;
        const on = o.info.get("host");
        if (on === null || on !== name) continue;
        // hidden for good: drop its connection, and a reconnect in
        // progress (its info is kept from the last connection)
        h.dup = true;
        h.conn?.close();
        h.conn = null;
        h.pending = false;
        h.gen++;
        h.reconnectAtNs = 0;
        h.state = "idle";
        break;
      }
    });
  }
}

export function onTop(h: FHost, payload: Uint8Array): void {
  const r = procs.parse(sys.zdec(payload), 1);
  if (r.rows.length === 0) {
    h.topName = "";
    return;
  }
  // 32 characters, then at most 32 bytes ending on a character boundary
  // (a daemon other than ours may send any name)
  h.topName = sys.utf8Prefix(tui.ucut(r.rows[0]!.name, 32), 32);
  h.topCpu = r.rows[0]!.cpu;
}

export function pushHist(h: FHost): void {
  const d = h.dir;
  h.h_cpu.push(d.get("cpu"));
  const gd = gpusOf(h.info);
  for (let i = 0; i < MAX_GPU_ROWS; i++) h.h_gpu[i]!.push(i < gd.length ? d.get(`${gd[i]!.prefix}.u`) : null);
  h.h_ram.push(ramPct(d));
  h.h_watts.push(powerOf(h.info, d).total);
}

function ramPct(look: Look): number | null {
  const u = look.get("mem.used");
  if (u === null) return null;
  const t = look.get("mem.total");
  if (t === null) return null;
  return t > 0 ? (100 * u) / t : null;
}

// ---------------------------------------------------------------- drawing

const fl = Math.floor;
const T = () => btheme.cur;
const st = (k: Ink): Style => ({ fg: k });
const titleSt = (): Style => ({ fg: T().title, bold: true });
const hiSt = (): Style => ({ fg: T().hi_fg, bold: true });
const gtext = () => st(T().graph_text);
const warnSt = () => st(T().available.e);
function pctStyle(p: number | null): Style {
  if (p === null) return st(T().inactive_fg);
  return st(T().cpu.at(p / 100));
}
const pct0 = (v: number) => cap(8, `${sys.fmtD(v, 0)}%`);

interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}

class Reg {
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
    if (n === 0 || n > end) return;
    this.text(end - n, y, str, sty);
  }
  sub(x: number, y: number, w: number, h: number): Reg {
    const cx = Math.min(x, this.r.w);
    const cy = Math.min(y, this.r.h);
    return new Reg(this.s, { x: this.r.x + cx, y: this.r.y + cy, w: Math.min(w, this.r.w - cx), h: Math.min(h, this.r.h - cy) });
  }
  graphAt(x: number, y: number, w: number, h: number, src: graph.Src, o: graph.Opts): void {
    if (w <= 0 || h <= 0) return;
    if (x + w > this.r.w || y + h > this.r.h) {
      this.s.clipped++;
      return;
    }
    graph.draw(this.s, this.r.x + x, this.r.y + y, w, h, src, o);
  }
  meter(x: number, w: number, pct: number | null, grad: graph.Grad): void {
    if (w <= 0) return;
    if (x + w > this.r.w || this.r.h === 0) {
      this.s.clipped++;
      return;
    }
    graph.meter(this.s, this.r.x + x, this.r.y, w, pct, { grad, empty: T().meter_bg });
  }
}

function frame(s: Screen, r: Rect, col: Ink): void {
  const g = new Reg(s, r);
  if (r.w < 2 || r.h < 2) return;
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

interface Seg {
  t: string;
  st: Style;
}
function tagWidth(segs: Seg[]): number {
  let n = 2;
  for (const sg of segs) n += ulen(sg.t);
  return n;
}
function tag(s: Screen, r: Rect, x: number, y: number, col: Ink, segs: Seg[]): number {
  const w = tagWidth(segs);
  if (x < 1 || x + w + 1 > r.w || w === 2) return 0;
  const g = new Reg(s, r);
  const bottom = y > 0;
  g.put(x, y, bottom ? 0x2518 : 0x2510, st(col));
  let cx = x + 1;
  for (const sg of segs) cx += g.text(cx, y, sg.t, sg.st);
  g.put(cx, y, bottom ? 0x2514 : 0x250c, st(col));
  return w;
}
function tagR(s: Screen, r: Rect, end: number, y: number, col: Ink, segs: Seg[]): number {
  const w = tagWidth(segs);
  if (end < w + 1) return 0;
  return tag(s, r, end - w, y, col, segs);
}

function paintTheme(s: Screen): void {
  const fg = T().main_fg;
  const bgk = T().main_bg;
  const n = s.w * s.h;
  for (let i = 0; i < n; i++) {
    const a = s.a[i]!;
    if ((a & 0x3000000) === 0) s.a[i] = ((a & 0xc000000) | fg) >>> 0;
    if (btheme.opts.background && s.b[i]! >>> 24 === 0) s.b[i] = bgk;
  }
}

function boxInk(i: number): Ink {
  const t = T();
  switch (i % 4) {
    case 0:
      return t.cpu_box;
    case 1:
      return t.mem_box;
    case 2:
      return t.net_box;
    default:
      return t.proc_box;
  }
}

const SUPERSCRIPT = ["¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"];

/** Smallest card that shows CPU, RAM and the info line (border included):
 * below it the view scrolls instead of squeezing the cards. */
export const CARD_MIN = 5;

/** Cards in a grid: `cols` per row, `rows` rows in all, `vis` of them on
 * screen from row `first`; `avail` rows for the cards (the rest is the
 * footer). Scrolls when every row does not fit at CARD_MIN. */
export class Grid {
  cols = 1;
  rows = 0;
  vis = 0;
  first = 0;
  avail = 0;
  footer = false;

  scrolls(): boolean {
    return this.vis < this.rows;
  }
  maxFirst(): number {
    return this.rows - this.vis;
  }
  /** Height of visible row `ri` (rows share the space, the first ones get
   * the remainder). */
  rowH(ri: number): number {
    if (this.vis === 0) return 0;
    return fl(this.avail / this.vis) + (ri < this.avail % this.vis ? 1 : 0);
  }
  /** Hosts above and below the visible rows. */
  above(): number {
    return this.first * this.cols;
  }
  below(n: number): number {
    return sub(n, (this.first + this.vis) * this.cols);
  }
}

export function gridFor(w: number, h: number, n: number, scroll: number): Grid {
  // columns: in a short pane (under 24 rows) the hosts sit side by side, as
  // many as get 32 columns each, like the host view's strip; otherwise two on
  // wide screens, or when one column would leave boxes shorter than their
  // content
  const g = new Grid();
  g.footer = h >= 12;
  g.avail = g.footer ? h - 1 : h;
  g.cols = n === 0 ? 1 : h < 24 ? Math.min(Math.max(fl(w / 32), 1), n) : n >= 2 && (w >= 160 || (w >= 100 && fl(g.avail / n) < 6)) ? 2 : 1;
  g.rows = fl((n + g.cols - 1) / g.cols);
  g.vis = g.rows;
  if (g.rows > 0 && fl(g.avail / g.rows) < CARD_MIN) {
    // a short pane that scrolls gets a footer row for the "more" counts
    if (!g.footer && h >= 4) {
      g.footer = true;
      g.avail = h - 1;
    }
    g.vis = Math.min(Math.max(fl(g.avail / CARD_MIN), 1), g.rows);
  }
  g.first = Math.min(scroll, g.rows - g.vis);
  return g;
}

/** The whole fleet view: boxes in a grid, then the footer (or `status`).
 * Clickable things (cards, the footer's keys and "more" counts) go to `hits`. */
export function draw(f: Fleet, s: Screen, status: string, hits: tui.Hits | null = null): void {
  const vis = f.hosts.filter((h) => !h.dup);
  const nv = vis.length;
  const g = gridFor(s.w, s.h, nv, f.scroll);
  f.grid = g;
  f.scroll = g.first;
  let y = 0;
  for (let vi = 0; vi < g.vis; vi++) {
    const ri = g.first + vi;
    const bh = g.rowH(vi);
    const first = ri * g.cols;
    const inRow = Math.min(g.cols, nv - first);
    let x = 0;
    for (let ci = 0; ci < inRow; ci++) {
      const bw = fl(s.w / inRow) + (ci < s.w % inRow ? 1 : 0);
      const h = vis[first + ci]!;
      hostBox(s, { x, y, w: bw, h: bh }, h, first + ci);
      hits?.add(x, y, bw, bh, { host: h.idx });
      x += bw;
    }
    y += bh;
  }
  if (g.footer) {
    const fy = s.h - 1;
    const up = g.above();
    const down = g.below(nv);
    // only while there is something to scroll to; kept in view (the other
    // hints, or a status message, give way to them)
    const more: tui.Hint[] = [
      { t: up > 0 ? cap(24, `▲ ${up} more`) : "", act: { nav: "page_up" } },
      { t: down > 0 ? cap(24, `▼ ${down} more`) : "", act: { nav: "page_down" } },
    ];
    if (status.length > 0) tui.hintLine(s, fy, s.w, [{ t: status, st: st(T().available.e) }, ...more], 1, hits);
    else {
      const segs: tui.Hint[] = [
        { t: "q quits" },
        { t: "f host view", act: { key: 0x66 } },
        { t: cap(24, `1-${Math.max(Math.min(f.hosts.length, 9), 1)} open a host`) },
        { t: cap(24, `${nv} hosts`) },
        // past the fleet's MAX_HOSTS: counted, never shown
        { t: f.extra > 0 ? cap(32, `+${f.extra} not shown`) : "" },
        ...more,
      ];
      tui.hintLine(s, fy, s.w, segs, segs.length - 2, hits);
    }
  }
  paintTheme(s);
}

function stateLabel(h: FHost): { t: string; warn: boolean } {
  const now = sys.monoNs();
  switch (h.state) {
    case "live":
      if (h.have && h.liveSeen) {
        const age = fl(sub(now, h.lastFrameNs) / 1e9);
        return age > 2 * h.intervalS ? { t: cap(64, `${age}s ago`), warn: true } : { t: "live", warn: false };
      }
      if (h.have) return { t: "reconnected · waiting…", warn: true };
      return { t: "loading…", warn: false };
    case "connecting":
      return { t: "connecting…", warn: false };
    case "idle":
      return { t: h.have ? "paused" : "", warn: false };
    case "down": {
      const secs = Math.max(1, fl((sub(h.reconnectAtNs, now) + 1e9 - 1) / 1e9));
      return { t: h.have ? cap(64, `lost · retrying in ${secs}s`) : cap(64, `unreachable, retrying in ${secs}s`), warn: true };
    }
  }
}

function hostBox(s: Screen, r: Rect, h: FHost, i: number): void {
  if (r.w < 4 || r.h < 2) return;
  const col = boxInk(i);
  frame(s, r, col);
  const num = h.idx < SUPERSCRIPT.length ? SUPERSCRIPT[h.idx]! : "";
  const name = h.label();
  let x = 2;
  x += tag(s, r, x, 0, col, [
    { t: num, st: hiSt() },
    { t: tui.ucut(name, sub(r.w, 6)), st: titleSt() },
  ]);
  const sl = stateLabel(h);
  const pw = h.have ? powerOf(h.info, h.dir).total : null;
  let end = r.w - 1;
  if (pw !== null) {
    const t = cap(24, `↯${tui.wattsStr(pw)}`);
    if (end > x + ulen(t) + 4) end = sub(end, tagR(s, r, end, 0, col, [{ t, st: st(T().available.e) }]));
  }
  const bp = h.have ? h.dir.get("batt") : null;
  if (bp !== null) {
    const charging = (h.dir.get("ac") ?? 0) > 0;
    const sym = bp >= 99.5 && charging ? "■" : charging ? "▲" : "▼";
    const bt = cap(24, `BAT${sym} ${sys.fmtD(bp, 0)}%`);
    const bst = bp < 20 && !charging ? warnSt() : titleSt();
    const mw = 8;
    if (end > x + ulen(bt) + mw + 3 + 12) {
      const w = ulen(bt) + 1 + mw + 2;
      const bx = end - w;
      tag(s, r, bx, 0, col, [{ t: bt, st: bst }]);
      const mx = bx + 1 + ulen(bt);
      s.put(r.x + mx, r.y, 0x20, {});
      graph.meter(s, r.x + mx + 1, r.y, mw, bp, { grad: T().cpu, empty: T().meter_bg, reverse: true });
      s.put(r.x + mx + 1 + mw, r.y, 0x250c, st(col));
      end = bx;
    } else if (end > x + ulen(bt) + 4 + 12) end = sub(end, tagR(s, r, end, 0, col, [{ t: bt, st: bst }]));
  }
  if (sl.t.length > 0 && end > x + ulen(sl.t) + 3) tagR(s, r, end, 0, col, [{ t: sl.t, st: sl.warn ? warnSt() : gtext() }]);
  const model = h.info.get("cpu");
  if (model !== null && r.h > 2 && tui.privacy < 2) {
    const mc = tui.ucut(model, sub(r.w, 8));
    if (ulen(mc) > 4) tag(s, r, 2, r.h - 1, col, [{ t: mc, st: gtext() }]);
  }
  const inn = new Reg(s, r).sub(1, 1, r.w - 2, r.h - 2);
  if (inn.r.w === 0 || inn.r.h === 0) return;
  if (!h.have) {
    const msg = sl.t.length > 0 ? sl.t : "waiting…";
    const m = tui.ucut(msg, inn.r.w);
    inn.text(fl(sub(inn.r.w, ulen(m)) / 2), fl(inn.r.h / 2), m, sl.warn ? warnSt() : gtext());
    return;
  }
  body(inn, h);
}

function body(inn: Reg, h: FHost): void {
  const d = h.dir;
  const gd = gpusOf(h.info);
  const ngAll = gd.length;
  const H = inn.r.h;
  const hasRam = d.map.has("mem.total");
  let wantGpu = Math.min(ngAll, MAX_GPU_ROWS);
  let left = H;
  left = sub(left, 1);
  const ramOn = hasRam && left > 0;
  if (ramOn) left--;
  const infoOn = left > 0;
  if (infoOn) left--;
  wantGpu = Math.min(wantGpu, left);
  left -= wantGpu;
  let y = 0;
  if (left >= 2) {
    const gh = left;
    const w = inn.r.w;
    const mirror = wantGpu > 0 && gh >= 4;
    const upH = mirror ? gh - fl(gh / 2) : gh;
    inn.graphAt(0, 0, w, upH, h.h_cpu, { grad: T().cpu });
    if (mirror) inn.graphAt(0, upH, w, gh - upH, h.h_gpu[0]!, { grad: T().cpu, dir: "down" });
    inn.text(0, 0, "cpu", gtext());
    if (mirror) inn.text(0, gh - 1, "gpu", gtext());
    y = gh;
  }
  {
    const t = d.get("t.cpu");
    const right = t !== null ? cap(16, `${sys.fmtD(t, 0)}°C`) : "";
    meterRow(inn.sub(0, y, inn.r.w, 1), "CPU", d.get("cpu"), h.h_cpu, right, T().cpu);
    y++;
  }
  for (let gi = 0; gi < wantGpu; gi++) {
    const g = gd[gi]!;
    const pre = g.prefix;
    const used = d.get(`${pre}.${g.kind === "amd" ? "vram" : "mem"}`);
    const total = d.get(`${pre}.${g.kind === "amd" ? "vramt" : "memt"}`);
    const right = used !== null && total !== null && total > 0 ? cap(40, `${human(used * 1048576, "")}/${human(total * 1048576, "")}`) : "";
    const label = ngAll > 1 ? `GPU${gi}` : "GPU";
    meterRow(inn.sub(0, y, inn.r.w, 1), label, d.get(`${pre}.u`), h.h_gpu[gi]!, right, T().cpu);
    y++;
  }
  if (ramOn) {
    ramRow(inn.sub(0, y, inn.r.w, 1), d);
    y++;
  }
  if (infoOn) infoRow(inn.sub(0, y, inn.r.w, 1), h);
}

function meterRow(g: Reg, label: string, pct: number | null, hist: Hist, rightIn: string, grad: graph.Grad): void {
  const w = g.r.w;
  const lw = Math.max(ulen(label), 3) + 1;
  if (w < lw + 5) {
    g.text(0, 0, label, { bold: true });
    g.textR(w, 0, pct !== null ? pct0(pct) : "n/a", pctStyle(pct));
    return;
  }
  let right = rightIn;
  if (w < lw + 5 + 4 + ulen(right) + 1) right = "";
  const rw = right.length > 0 ? ulen(right) + 1 : 0;
  const room = w - lw - 5 - rw;
  const spark = room >= 24 ? fl(room / 3) : 0;
  const mw = sub(room, spark > 0 ? spark + 1 : 0);
  g.text(0, 0, label, { bold: true });
  if (mw > 0) g.meter(lw, mw, pct, grad);
  g.textR(lw + mw + 5, 0, pct !== null ? pct0(pct) : "n/a", pctStyle(pct));
  if (spark > 0) g.graphAt(lw + mw + 6, 0, spark, 1, hist, { top: 100, color: "value", grad, baseline: T().inactive_fg });
  if (right.length > 0) g.textR(w, 0, right, {});
}

function memInks(): Ink[] {
  const t = T();
  const u = t.used.e;
  const cc = t.cached.e;
  const comp = rgb(fl((r8(u) + r8(cc)) / 2), fl((g8(u) + g8(cc)) / 2), fl((b8(u) + b8(cc)) / 2));
  return [u, t.available.e, comp, t.cached.m];
}

function ramRow(g: Reg, d: Dir): void {
  const total = d.get("mem.total");
  if (total === null) return;
  const compName = d.map.has("mem.comp") ? "mem.comp" : d.map.has("zram.mem") ? "zram.mem" : null;
  const v = [d.get("mem.app") ?? 0, d.get("mem.wired") ?? 0, compName !== null ? (d.get(compName) ?? 0) : 0, 0];
  if (v[0] === 0 && v[1] === 0) v[0] = d.get("mem.used") ?? 0;
  const free = d.get("mem.free") ?? 0;
  const rest = Math.max(0, total - v[0]! - v[1]! - v[2]! - free);
  v[3] = Math.min(d.get("mem.cache") ?? rest, rest);
  const used = v[0]! + v[1]! + v[2]!;
  const pct = (100 * used) / Math.max(total, 1);
  const w = g.r.w;
  let right = cap(40, `${human(used * 1048576, "")}/${human(total * 1048576, "")}`);
  if (w < 4 + 5 + 4 + ulen(right) + 1) right = "";
  const rw = right.length > 0 ? ulen(right) + 1 : 0;
  g.text(0, 0, "RAM", { bold: true });
  const bw = sub(w, 4 + 5 + rw);
  const inks = memInks();
  if (bw > 0) {
    let acc = 0;
    let drawn = 0;
    for (let k = 0; k < 4; k++) {
      acc += v[k]!;
      const upto = Math.trunc(zround(Math.min(Math.max(acc / total, 0), 1) * bw));
      for (; drawn < upto; drawn++) g.put(4 + drawn, 0, 0x25a0, { fg: inks[k]! });
    }
    for (; drawn < bw; drawn++) g.put(4 + drawn, 0, 0x25a0, { fg: T().meter_bg });
  }
  if (w >= 4 + bw + 5) g.textR(4 + bw + 5, 0, pct0(pct), pctStyle(pct));
  if (right.length > 0) g.textR(w, 0, right, {});
}

function infoRow(g: Reg, h: FHost): void {
  const d = h.dir;
  const parts: string[] = [];
  let rx = 0,
    tx = 0,
    anyNet = false;
  let disk: number | null = null;
  let tmax: number | null = null;
  for (const name of d.names) {
    if (name.startsWith("n.")) {
      const isRx = name.endsWith(".rx");
      if ((!isRx && !name.endsWith(".tx")) || name.length < 5) continue;
      const kind = h.info.get(`if.${name.slice(2, name.length - 3)}`) ?? "";
      if (kind !== "ether" && kind !== "wifi") continue;
      const v = d.get(name);
      if (v === null) continue;
      anyNet = true;
      if (isRx) rx += v * 1024;
      else tx += v * 1024;
    } else if (name.startsWith("d.") && name.endsWith(".u")) {
      const u = d.get(name);
      if (u !== null) disk = Math.max(disk ?? 0, u);
    } else {
      const c1 = name.charCodeAt(1);
      if (name.startsWith("t.") || (name.length > 3 && c1 >= 48 && c1 <= 57 && name.endsWith(".t"))) {
        const t = d.get(name);
        if (t !== null && t > 0 && t < 150) tmax = Math.max(tmax ?? 0, t);
      }
    }
  }
  if (anyNet) parts.push(cap(48, `▼${human(rx, "/s")} ▲${human(tx, "/s")}`));
  if (disk !== null) parts.push(cap(48, `disk ${sys.fmtD(disk, 0)}%`));
  if (tmax !== null) parts.push(cap(48, `max ${sys.fmtD(tmax, 0)}°C`));
  const l = d.get("load1");
  if (l !== null) parts.push(cap(48, `load ${sys.fmtD(l, 1)}`));
  // the busiest process (its name hidden at privacy 2)
  if (h.topName.length > 0 && h.topCpu !== null) parts.push(cap(48, tui.privacy >= 2 ? `top ${sys.fmtD(h.topCpu, 0)}%` : `top ${h.topName} ${sys.fmtD(h.topCpu, 0)}%`));
  let x = 0;
  parts.forEach((t, i) => {
    const sep = i > 0 ? 3 : 0;
    if (x + sep + ulen(t) > g.r.w) return;
    if (i > 0 && x > 0) x += g.text(x, 0, " · ", gtext());
    x += g.text(x, 0, t, {});
  });
}
