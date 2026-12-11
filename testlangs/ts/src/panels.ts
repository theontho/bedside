// The btop view's process and sensors boxes: request state (answers from the
// daemon's `p` / `n` requests, or the local collector), key handling and
// drawing. Requests are sent only while a box is on screen and only to
// daemons that advertise them (`procs=` / `sensors=1` info keys), so older
// daemons never see an unknown request. Mirrors testlangs/zig/src/panels.zig.
import * as btop from "./btop.ts";
import { Buf } from "./codec.ts";
import type { Collector } from "./collect.ts";
import * as procs from "./procs.ts";
import type { Sample } from "./series.ts";
import * as sensors from "./sensors.ts";
import * as sys from "./sys.ts";
import type { Style } from "./term.ts";
import * as tui from "./tui.ts";
import type { App, Info } from "./tui.ts";

export const MAX_ROWS = 500;
export const MAX_SENSORS = 1024;

/** Hotkeys of the sort keys, in procs.Key order. */
export const SORT_KEYS = ["c", "m", "d", "n", "e"];

const ulen = tui.ulen;
const cutTo = (s: string, n: number) => tui.ucut(s, n);
const fmtD = sys.fmtD;

/** Something frames can be sent on (proto.Conn). */
export interface Sender {
  send(b: Uint8Array): void;
}

export class State {
  key = 0;
  scroll = 0;
  hdr: procs.Header = procs.emptyHeader();
  rows: procs.Row[] = [];
  have_procs = false;
  ents: sensors.Entry[] = [];
  have_sensors = false;
  p_req_ns = 0;
  s_req_ns = 0;
  /** set while drawing: the boxes are on screen (requests are made only then) */
  want_procs = false;
  want_sensors = false;
  /** process rows that fit in the box (scroll paging, request size) */
  visible = 20;

  get nrows(): number {
    return this.rows.length;
  }

  /** Another host: nothing of the previous one stays. */
  reset(): void {
    this.rows = [];
    this.ents = [];
    this.have_procs = false;
    this.have_sensors = false;
    this.p_req_ns = 0;
    this.s_req_ns = 0;
    this.scroll = 0;
    this.hdr = procs.emptyHeader();
  }

  onProcs(payload: Uint8Array | string): void {
    const text = typeof payload === "string" ? payload : sys.zdec(payload);
    const r = procs.parse(text, MAX_ROWS);
    this.hdr = r.hdr;
    this.rows = r.rows;
    this.have_procs = true;
  }

  onSensors(payload: Uint8Array | string): void {
    const text = typeof payload === "string" ? payload : sys.zdec(payload);
    this.ents = sensors.parse(text, MAX_SENSORS);
    this.have_sensors = true;
  }

  wantRows(): number {
    return Math.min(MAX_ROWS, Math.max(40, this.scroll + this.visible + 20));
  }

  /** Ask the daemon for what the visible boxes show: processes every
   * sampling interval, at least 2 s and at least the daemon's scan interval
   * (`interval=` in the P header: 4 s on hosts with many processes),
   * sensors every 5 s. Old daemons (no info key) are never asked. */
  maybeRequest(cn: Sender, info: Info, intervalS: number): void {
    const now = sys.monoNs();
    // the first answer after a pause has no rates (window=0): ask again in 1 s
    // (the daemon rescans at most every `interval` s, so asking faster gains
    // nothing)
    const iv = this.hdr.interval;
    const scanS = iv >= 1 && iv <= 60 ? Math.floor(iv) : 0;
    const every = this.have_procs && this.hdr.window === 0 ? 1e9 : Math.max(intervalS, 2, scanS) * 1e9;
    if (this.want_procs && supportsProcs(info) && (this.p_req_ns === 0 || now - this.p_req_ns >= every)) {
      this.p_req_ns = now;
      const b = new Uint8Array(8);
      const dv = new DataView(b.buffer);
      dv.setUint32(0, 4, true);
      b[4] = 0x70;
      b[5] = this.key;
      dv.setUint16(6, this.wantRows(), true);
      try {
        cn.send(b);
      } catch {}
    }
    if (this.want_sensors && supportsSensors(info) && (this.s_req_ns === 0 || now - this.s_req_ns >= 5e9)) {
      this.s_req_ns = now;
      const b = new Uint8Array([1, 0, 0, 0, 0x6e]);
      try {
        cn.send(b);
      } catch {}
    }
  }

  /** Standalone TUI: the same answers from an in-process scanner and collector. */
  localRefresh(sc: procs.Scanner, pw: procs.PowerMean, col: Collector, sample: Sample, cpuW: number | null): void {
    if (this.want_procs) {
      if (this.key === procs.Key.net) sc.wantNet(sys.monoNs());
      // every refresh on small hosts (as before); at the long period on
      // hosts with many processes, re-sorting the last scan in between when
      // the key or the scroll position changed
      const now0 = sys.monoNs();
      const scan = sc.periodNs <= procs.PERIOD_SMALL_NS || sc.windowS === 0 || sc.due(now0, 100e6);
      if (scan) sc.scan(now0, pw.take(cpuW));
      if (scan || this.p_req_ns === 0) {
        this.p_req_ns = now0;
        const b = new Buf(4096);
        sc.write(b, this.key, this.wantRows(), true);
        this.onProcs(b.toBytes());
      }
    }
    const now = sys.monoNs();
    if (this.want_sensors && (this.s_req_ns === 0 || now - this.s_req_ns >= 5e9)) {
      this.s_req_ns = now;
      let text: string;
      try {
        text = `t=0\n\n${col.sensorList(sample)}`;
      } catch {
        return;
      }
      this.onSensors(text);
    }
  }

  /** A key for the boxes; true when handled. Sort keys the host does not
   * offer do nothing (they are not shown either). */
  onKey(k: number, info: Info): boolean {
    const ch = String.fromCharCode(k);
    const i = SORT_KEYS.indexOf(ch);
    if (i < 0) return false;
    if (!hasKey(info, i)) return false;
    this.key = i;
    this.scroll = 0;
    this.p_req_ns = 0;
    return true;
  }

  /** Scroll the process list by `n` rows (negative: up). */
  scrollBy(n: number): void {
    const max = this.maxScroll();
    this.scroll = Math.min(Math.max(this.scroll + n, 0), max);
    this.p_req_ns = 0;
  }

  maxScroll(): number {
    const total = Math.max(tui.sub(this.hdr.procs, this.hdr.unreadable), this.nrows);
    return tui.sub(Math.min(total, MAX_ROWS), this.visible);
  }
}

export function supportsProcs(info: Info): boolean {
  const v = info.get("procs");
  return v !== null && v.length > 0;
}
export function supportsSensors(info: Info): boolean {
  return info.get("sensors") !== null;
}

export function hasKey(info: Info, k: number): boolean {
  for (const name of (info.get("procs") ?? "").split(",")) if (name === procs.keyName(k)) return true;
  return false;
}

// ---------------------------------------------------------------- drawing

/** A byte rate for a column headed "/s": "1.2M", "0". */
function rate(v: number | null): string {
  if (v === null) return "-";
  if (v < 0.5) return "0";
  return tui.human(v, "", 24);
}

/** The command line without what the name already says: arguments after
 * argv[0] when argv[0] is the program itself, else argv[0]'s base name and
 * the arguments. Byte-wise, as Zig does. */
export function argsTail(name: string, args: string): string {
  // a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
  if (args.length > 0 && args[0] === "/" && name.length > 0) {
    let pos = 0;
    for (;;) {
      const at = args.indexOf(name, pos);
      if (at < 0) break;
      const end = at + name.length;
      if (at > 0 && args[at - 1] === "/" && (end === args.length || args[end] === " ")) {
        const before = args.slice(0, at);
        if (!before.includes(" ") || before.includes(".app/")) return args.slice(end).replace(/^ +/, "");
      }
      pos = at + 1;
    }
  }
  const spI = args.indexOf(" ");
  const sp = spI < 0 ? args.length : spI;
  const argv0 = args.slice(0, sp);
  const slash = argv0.lastIndexOf("/");
  if (slash < 0) return args;
  const base = argv0.slice(slash + 1);
  const rest = args.slice(sp).replace(/^ +/, "");
  // macOS truncates p_comm to 16 bytes
  if (base === name || (sys.byteLen(name) >= 15 && base.startsWith(name))) return rest;
  return args.slice(argv0.length - base.length);
}

const enum Col {
  pid,
  name,
  user,
  cpu,
  mem,
  disk,
  net,
  energy,
}

function isSortCol(c: Col, k: number): boolean {
  switch (k) {
    case procs.Key.cpu:
      return c === Col.cpu;
    case procs.Key.mem:
      return c === Col.mem;
    case procs.Key.disk:
      return c === Col.disk;
    case procs.Key.net:
      return c === Col.net;
    case procs.Key.energy:
      return c === Col.energy;
  }
  return false;
}

/** The process box: a header row and one row per process, sorted by the
 * chosen key; the sort keys the host offers are tags in the top border, the
 * scroll position in the bottom one. */
export function procBox(app: App, r: btop.Rect): void {
  const s = app.scr;
  const pv = app.pv;
  pv.want_procs = true;
  // the wheel over the box scrolls the list
  app.procs_on_screen = app.hits.add(r.x, r.y, r.w, r.h, { procs: true });
  const col = btop.T().proc_box;
  const inn = btop.box(s, r, col, "", "proc");
  // sort keys, right-aligned in the top border: "c cpu" with the hotkey lit;
  // narrower: "c▼ m d"; narrower still: only the active key. The title
  // ("proc", 8 columns with its corner) is never overwritten.
  {
    let fullW = 0;
    let shortW = 0;
    for (let i = 0; i < SORT_KEYS.length; i++) {
      if (!hasKey(app.info, i)) continue;
      fullW += 2 + 2 + procs.KEY_NAMES[i]!.length + (pv.key === i ? 1 : 0);
      shortW += 2 + 1 + (pv.key === i ? 1 : 0);
    }
    const titleW = 9;
    const mode = fullW + titleW <= r.w ? 2 : shortW + titleW <= r.w ? 1 : 0;
    let end = tui.sub(r.w, 1);
    for (let i = SORT_KEYS.length - 1; i >= 0; i--) {
      if (!hasKey(app.info, i)) continue;
      const active = pv.key === i;
      if (mode === 0 && !active) continue;
      const segs: btop.Seg[] = [
        { t: SORT_KEYS[i]!, st: btop.hiSt() },
        { t: mode === 2 ? ` ${procs.KEY_NAMES[i]}${active ? "▼" : ""}` : active ? "▼" : "", st: active ? btop.titleSt() : btop.inactive() },
      ];
      if (end < titleW + btop.tagWidth(segs)) break;
      const w = btop.tagR(s, r, end, 0, col, segs, false);
      if (w === 0) break;
      // a click on the tag sorts as its key does
      app.hits.add(r.x + end - w, r.y, w, 1, { key: SORT_KEYS[i]!.charCodeAt(0) });
      end -= w;
    }
  }
  if (inn.r.w < 14 || inn.r.h < 2) return;
  if (!pv.have_procs) {
    const m = app.loadingMsg() ?? "loading…";
    inn.text(Math.floor(tui.sub(inn.r.w, ulen(m)) / 2), Math.floor(inn.r.h / 2), cutTo(m, inn.r.w), btop.plain);
    return;
  }
  const W = inn.r.w;
  const H = inn.r.h;
  pv.visible = H - 1;
  if (pv.scroll > pv.maxScroll()) pv.scroll = pv.maxScroll();
  const hdr = pv.hdr;
  const has = (k: number) => hdr.keys[k] === true;
  // command lines come only over the Unix socket (proc_args = "local")
  let anyArgs = false;
  let netData = false;
  for (const row of pv.rows) {
    if (row.args.length > 0) anyArgs = true;
    if (row.rx !== null || row.tx !== null) netData = true;
  }
  // columns (right to left priority: what is dropped first when narrow)
  const want: { c: Col; w: number; on: boolean }[] = [
    { c: Col.pid, w: 8, on: true }, // Linux pids reach 7 digits
    { c: Col.user, w: 9, on: tui.privacy === 0 && W >= 66 },
    { c: Col.cpu, w: 6, on: true },
    { c: Col.mem, w: 7, on: true },
    { c: Col.disk, w: 8, on: has(procs.Key.disk) },
    { c: Col.net, w: 8, on: has(procs.Key.net) && (netData || pv.key === procs.Key.net) },
    { c: Col.energy, w: 7, on: has(procs.Key.energy) },
  ];
  const on = want.map((x) => x.on);
  const nameMin = 14;
  const dropOrder = [Col.user, Col.net, Col.disk, Col.energy, Col.pid, Col.mem];
  for (;;) {
    let used = 0;
    want.forEach((x, i) => {
      if (on[i]) used += x.w;
    });
    if (used + nameMin <= W) break;
    let dropped = false;
    for (const dc of dropOrder) {
      for (let i = 0; i < want.length; i++) {
        if (want[i]!.c === dc && on[i] && !isSortCol(dc, pv.key)) {
          on[i] = false;
          dropped = true;
          break;
        }
      }
      if (dropped) break;
    }
    if (!dropped) break;
  }
  let fixed = 0;
  want.forEach((x, i) => {
    if (on[i]) fixed += x.w;
  });
  const nameW = tui.sub(W, fixed);
  // header row, laid out as the rows are: without the pid column the name
  // comes first
  {
    let x = 0;
    const hs = btop.titleSt();
    const prog = tui.privacy === 0 && anyArgs && nameW >= 18 ? "Program  Command" : "Program";
    if (!on[0]) {
      inn.text(0, 0, prog, hs);
      x = nameW;
    }
    for (let i = 0; i < want.length; i++) {
      if (!on[i]) continue;
      const c = want[i]!;
      if (c.c === Col.pid) {
        inn.textR(x + c.w - 1, 0, "Pid", hs);
        x += c.w;
        inn.text(x, 0, prog, hs);
        x += nameW;
        continue;
      }
      const label = c.c === Col.user ? "User" : c.c === Col.cpu ? "Cpu%" : c.c === Col.mem ? "Mem" : c.c === Col.disk ? "Disk/s" : c.c === Col.net ? "Net/s" : c.c === Col.energy ? (hdr.energy_est ? "W est" : "Watts") : "";
      const sortMark = isSortCol(c.c, pv.key);
      if (c.c === Col.user) inn.text(x, 0, label, hs);
      else inn.textR(x + c.w, 0, label, sortMark ? btop.hiSt() : hs);
      x += c.w;
    }
  }
  // rows
  for (let y = 1, ri = pv.scroll; y < H && ri < pv.nrows; y++, ri++) {
    const row = pv.rows[ri]!;
    let x = 0;
    if (!on[0]) {
      procName(inn, 0, y, nameW, row, ri);
      x = nameW;
    }
    for (let i = 0; i < want.length; i++) {
      if (!on[i]) continue;
      const c = want[i]!;
      switch (c.c) {
        case Col.pid:
          inn.textR(x + c.w - 1, y, String(row.pid), btop.gtext());
          x += c.w;
          procName(inn, x, y, nameW, row, ri);
          x += nameW;
          continue;
        case Col.user:
          inn.text(x, y, cutTo(row.user, c.w - 1), btop.inactive());
          break;
        case Col.cpu: {
          const v = row.cpu;
          inn.textR(x + c.w, y, v !== null ? (v >= 100 ? fmtD(v, 0) : fmtD(v, 1)) : "-", btop.pctStyle(v !== null ? Math.min(v, 100) : null));
          break;
        }
        case Col.mem:
          inn.textR(x + c.w, y, row.mem !== null ? tui.human(row.mem, "", 24) : "-", btop.plain);
          break;
        case Col.disk:
          inn.textR(x + c.w, y, row.rd === null && row.wr === null ? "-" : rate((row.rd ?? 0) + (row.wr ?? 0)), btop.plain);
          break;
        case Col.net:
          inn.textR(x + c.w, y, row.rx === null && row.tx === null ? "-" : rate((row.rx ?? 0) + (row.tx ?? 0)), btop.plain);
          break;
        case Col.energy: {
          const v = row.watts;
          inn.textR(x + c.w, y, v !== null ? (v >= 10 ? fmtD(v, 1) : fmtD(v, 2)) : "-", btop.plain);
          break;
        }
      }
      x += c.w;
    }
  }
  if (pv.nrows === 0) inn.text(0, 1, "no readable processes", btop.inactive());
  // bottom border: position and what was not readable
  if (!btop.bare && r.h >= 3) {
    const total = Math.max(tui.sub(hdr.procs, hdr.unreadable), pv.nrows);
    const first = Math.min(pv.scroll + 1, pv.nrows);
    const last = Math.min(pv.scroll + H - 1, pv.nrows);
    const scrollable = total > H - 1;
    const pos = scrollable ? `↑↓ ${first}-${last}/${total}` : `${total} processes`;
    const w1 = btop.tag(s, r, 2, r.h - 1, col, [{ t: pos, st: btop.gtext() }], true);
    if (hdr.unreadable > 0) {
      const t = `${hdr.unreadable} other users' not readable`;
      if (2 + w1 + ulen(t) + 6 <= r.w) btop.tagR(s, r, tui.sub(r.w, 1), r.h - 1, col, [{ t, st: btop.inactive() }], true);
    }
  }
}

/** Program name, then (privacy off, room left) its command line dimmed.
 * Privacy 1 hides command lines and users, 2 also program names. */
function procName(inn: btop.Reg, x: number, y: number, w: number, row: procs.Row, i: number): void {
  if (w < 2) return;
  const name = tui.privacy >= 2 ? `process ${i + 1}` : row.name.length > 0 ? row.name : "?";
  const nw = Math.min(ulen(name), w - 1);
  inn.text(x, y, cutTo(name, nw), btop.plain);
  if (tui.privacy > 0 || row.args.length === 0) return;
  const room = tui.sub(w, nw + 2);
  if (room < 6) return;
  const tail = argsTail(row.name, row.args);
  if (tail.length > 0) inn.text(x + nw + 1, y, cutTo(tail, room), btop.inactive());
}

// ---------------------------------------------------------------- sensors

function unitText(e: sensors.Entry): string {
  const v = e.value;
  if (v === null) return e.text.length > 0 ? e.text : "-";
  switch (e.unit) {
    case "C":
      return `${fmtD(v, 0)}°C`;
    case "rpm":
      return `${fmtD(v, 0)}rpm`;
    case "V":
      return `${fmtD(v, 2)}V`;
    case "A":
      return `${fmtD(v, 2)}A`;
    case "W":
      return Math.abs(v) < 10 ? `${fmtD(v, 2)}W` : `${fmtD(v, 1)}W`;
    case "%":
      return `${fmtD(v, 0)}%`;
    case "min": {
      const m = Math.trunc(Math.max(v, 0));
      return `${Math.floor(m / 60)}h${String(m % 60).padStart(2, "0")}m`;
    }
    case "mAh":
      return `${fmtD(v, 0)}mAh`;
    case "Wh":
      return `${fmtD(v, 1)}Wh`;
  }
  return fmtD(v, 0);
}

function valueStyle(e: sensors.Entry): Style {
  const v = e.value;
  if (v === null) return btop.inactive();
  if (e.unit === "C") return btop.tempStyle(v);
  if (e.max !== null && e.max > 0) return btop.pctStyle((100 * v) / e.max);
  return btop.plain;
}

interface GroupSpan {
  name: string;
  first: number;
  n: number;
  shown: number;
  max: number | null;
  temps: boolean;
}

/** The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
 * board, power, other, voltage, current) flowing down columns. When not
 * every reading fits, each group shows its hottest (largest) readings and how
 * many more it has. */
export function sensorsBox(app: App, r: btop.Rect): void {
  const s = app.scr;
  const pv = app.pv;
  pv.want_sensors = true;
  const col = btop.T().cpu_box;
  const inn = btop.box(s, r, col, "", "sensors");
  if (inn.r.w < 12 || inn.r.h < 1) return;
  if (!pv.have_sensors) {
    const m = app.loadingMsg() ?? "loading…";
    inn.text(Math.floor(tui.sub(inn.r.w, ulen(m)) / 2), Math.floor(inn.r.h / 2), cutTo(m, inn.r.w), btop.plain);
    return;
  }
  const ents = pv.ents;
  if (ents.length === 0) {
    inn.text(0, 0, "no sensors readable on this host", btop.inactive());
    return;
  }
  const n = ents.length;
  const idx: number[] = [];
  for (let i = 0; i < n; i++) idx.push(i);
  const NG = sensors.GROUPS.length;
  // sort keys once per frame: the group rank, and for groups outside the
  // known list their UTF-8 bytes (compared bytewise, as Zig's order)
  const rank = new Int32Array(n);
  const bytes: (Buffer | null)[] = new Array(n);
  for (let i = 0; i < n; i++) {
    const g = ents[i]!.group;
    rank[i] = sensors.groupRank(g);
    bytes[i] = rank[i] === NG ? Buffer.from(g) : null;
  }
  idx.sort((a, b) => {
    const ga = rank[a]!;
    const gb = rank[b]!;
    if (ga !== gb) return ga - gb;
    if (ga === NG) {
      const o = Buffer.compare(bytes[a]!, bytes[b]!);
      if (o !== 0) return o;
    }
    return a - b;
  });
  const spans: GroupSpan[] = [];
  for (let i = 0; i < n; i++) {
    const e = idx[i]!;
    const g = ents[e]!.group;
    if (spans.length === 0 || spans[spans.length - 1]!.name !== g) {
      if (spans.length === 32) break;
      spans.push({ name: g, first: i, n: 0, shown: 0, max: null, temps: false });
    }
    const sp = spans[spans.length - 1]!;
    sp.n++;
    const v = ents[e]!.value;
    if (v !== null && ents[e]!.unit === "C") {
      sp.temps = true;
      sp.max = sp.max === null ? v : Math.max(sp.max, v);
    }
  }
  const ns = spans.length;
  const cwMin = 24;
  const ncols = Math.max(1, Math.min(Math.floor(inn.r.w / cwMin), 6));
  const cw = Math.floor(inn.r.w / ncols);
  const budget = ncols * inn.r.h;
  // too little room for a header and a reading per group: one summary line
  // per group (its hottest or largest reading)
  if (budget < 2 * ns) {
    for (let gi = 0; gi < ns; gi++) {
      const sp = spans[gi]!;
      const cx = Math.floor(gi / inn.r.h);
      if (cx >= ncols) break;
      const g = inn.sub(cx * cw, 0, cw - 1, inn.r.h);
      const y = gi % inn.r.h;
      let best: number | null = null;
      for (let k = sp.first; k < sp.first + sp.n; k++) {
        const e = idx[k]!;
        const v = ents[e]!.value;
        if (v === null) continue;
        if (sp.temps && ents[e]!.unit !== "C") continue;
        if (best === null || v > ents[best]!.value!) best = e;
      }
      g.text(0, y, sp.name, btop.titleSt());
      const cnt = ` ${sp.n}`;
      if (ulen(sp.name) + ulen(cnt) + 10 <= g.r.w) g.text(ulen(sp.name), y, cnt, btop.inactive());
      if (best !== null) g.textR(g.r.w, y, unitText(ents[best]!), valueStyle(ents[best]!));
    }
    return;
  }
  // one header line per group, then entries round-robin across groups
  let left = tui.sub(budget, ns);
  let progress = true;
  while (left > 0 && progress) {
    progress = false;
    for (const sp of spans) {
      if (left === 0) break;
      if (sp.shown < sp.n) {
        sp.shown++;
        left--;
        progress = true;
      }
    }
  }
  // a group whose header alone would end a column moves to the next one
  let cx = 0;
  let cy = 0;
  for (const sp of spans) {
    if (cx >= ncols) break;
    if (cy + 1 >= inn.r.h && sp.shown > 0 && cy > 0) {
      cx++;
      cy = 0;
      if (cx >= ncols) break;
    }
    const g = inn.sub(cx * cw, 0, cw - 1, inn.r.h);
    // header: name, and "+N" / max temperature when entries are hidden
    g.text(0, cy, sp.name, btop.titleSt());
    if (sp.shown < sp.n) {
      const more = sp.temps && sp.max !== null ? `+${sp.n - sp.shown} max ${fmtD(sp.max, 0)}°C` : `+${sp.n - sp.shown}`;
      if (ulen(sp.name) + 1 + ulen(more) <= g.r.w) g.textR(g.r.w, cy, more, btop.inactive());
    }
    cy++;
    // the shown entries: all in order, or the largest values first
    const pick = idx.slice(sp.first, sp.first + sp.n);
    if (sp.shown < sp.n) stableSortDesc(pick, (e) => ents[e]!.value ?? -1e9);
    let shown = 0;
    for (let k = 0; k < pick.length; k++) {
      if (shown === sp.shown) break;
      if (cy >= inn.r.h) {
        cx++;
        cy = 0;
        if (cx >= ncols) break;
      }
      const gg = inn.sub(cx * cw, 0, cw - 1, inn.r.h);
      const ent = ents[pick[k]!]!;
      const val = unitText(ent);
      const label = tui.privacy >= 2 ? sys.fmtCut(32, `${sp.name} ${k + 1}`) : ent.label;
      const room = tui.sub(gg.r.w, ulen(val) + 1);
      gg.text(0, cy, cutTo(label, room), btop.plain);
      gg.textR(gg.r.w, cy, val, valueStyle(ent));
      cy++;
      shown++;
    }
  }
}

/** Zig's std.mem.sort is a stable block sort: equal values keep their order. */
function stableSortDesc(a: number[], key: (e: number) => number): void {
  const k = a.map((e, i) => [key(e), i, e] as [number, number, number]);
  k.sort((x, y) => (x[0] > y[0] ? -1 : x[0] < y[0] ? 1 : x[1] - y[1]));
  for (let i = 0; i < a.length; i++) a[i] = k[i]![2];
}
