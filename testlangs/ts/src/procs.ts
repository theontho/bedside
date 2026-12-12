// Per-process statistics for the process panel (live only, never stored).
// Mirrors testlangs/zig/src/procs.zig.
//
// The daemon scans processes only while a client asks for them (a `p`
// request in the last 10 s). A scan reads, per process, CPU time, memory,
// disk bytes and (macOS) energy; rates are deltas against the previous scan.
// Names, users and command lines are looked up only for the rows sent. See
// docs/PROTOCOL.md (`p` / `P`) for the text format.
//
// The scan keeps allocations out of its loop: one Map entry per process
// (updated in place from scan to scan), readings in growable typed arrays,
// and one reused read buffer; on Linux the /proc/<pid>/stat fds are kept
// open between scans (a pread is far cheaper than open + read + close).
import * as fs from "node:fs";
import { Buf } from "./codec.ts";
import * as sys from "./sys.ts";

export const KEY_NAMES = ["cpu", "mem", "disk", "net", "energy"] as const;
export const Key = { cpu: 0, mem: 1, disk: 2, net: 3, energy: 4 } as const;

export function keyName(k: number): string {
  return k >= 0 && k < KEY_NAMES.length ? KEY_NAMES[k]! : "cpu";
}
export function keyFromName(s: string): number | null {
  const i = (KEY_NAMES as readonly string[]).indexOf(s);
  return i < 0 ? null : i;
}

// ---------------------------------------------------------------- Linux parsers

export interface StatFields {
  comm: string;
  state: string;
  ppid: number;
  ticks: number;
  threads: number;
  start: number;
  rss_pages: number;
}

/** Parse /proc/<pid>/stat. The command name may hold spaces and
 * parentheses, so the fields start after the last ')'. */
export function parseStat(text: string): StatFields | null {
  const open = text.indexOf("(");
  const close = text.lastIndexOf(")");
  if (open < 0 || close < 0 || close < open || close + 2 > text.length) return null;
  const f = text
    .slice(close + 1)
    .split(/[ \n]+/)
    .filter((x) => x.length > 0);
  if (f.length < 22) return null;
  const u = (s: string) => {
    const v = sys.parseIntZ(s, 0n, 18446744073709551615n);
    return v === null ? 0 : Number(v);
  };
  const ppid = sys.parseIntZ(f[1]!, -2147483648n, 2147483647n);
  return {
    comm: text.slice(open + 1, close),
    state: f[0]!.length > 0 ? f[0]![0]! : "?",
    ppid: ppid === null ? 0 : Number(ppid),
    ticks: u(f[11]!) + u(f[12]!),
    threads: Math.min(u(f[17]!), 4294967295),
    start: u(f[19]!),
    rss_pages: u(f[21]!),
  };
}

/** read_bytes and write_bytes from /proc/<pid>/io (storage I/O, not cache). */
export function parseIo(text: string): [number, number] | null {
  const out: (number | null)[] = [null, null];
  const keys = ["read_bytes:", "write_bytes:"];
  for (const line of text.split("\n")) {
    keys.forEach((k, i) => {
      if (!line.startsWith(k)) return;
      const v = sys.parseIntZ(line.slice(k.length).replace(/^[ \t]+|[ \t]+$/g, ""), 0n, 18446744073709551615n);
      out[i] = v === null ? null : Number(v);
    });
  }
  return out[0] !== null && out[1] !== null ? [out[0]!, out[1]!] : null;
}

/** parseIo over the first `len` bytes of `b`, in place: plain decimal values
 * are summed digit by digit, anything else takes parseIo's string path (the
 * same result). */
export function parseIoBytes(b: Uint8Array, len: number): [number, number] | null {
  let rd: number | null = null;
  let wr: number | null = null;
  let i = 0;
  while (i <= len) {
    let e = i;
    while (e < len && b[e] !== 0x0a) e++;
    // read_bytes: / write_bytes:
    let k = -1;
    if (e - i >= 11 && b[i] === 0x72 && b[i + 1] === 0x65 && b[i + 2] === 0x61 && b[i + 3] === 0x64 && matchBytes(b, i + 4, "_bytes:")) k = 0;
    else if (e - i >= 12 && b[i] === 0x77 && b[i + 1] === 0x72 && b[i + 2] === 0x69 && b[i + 3] === 0x74 && b[i + 4] === 0x65 && matchBytes(b, i + 5, "_bytes:")) k = 1;
    if (k >= 0) {
      let a = i + (k === 0 ? 11 : 12);
      let z = e;
      while (a < z && (b[a] === 0x20 || b[a] === 0x09)) a++;
      while (z > a && (b[z - 1] === 0x20 || b[z - 1] === 0x09)) z--;
      let v: number | null = 0;
      if (z === a || z - a > 15) v = null;
      for (let j = a; v !== null && j < z; j++) {
        const c = b[j]!;
        if (c < 48 || c > 57) v = null;
        else v = v * 10 + (c - 48);
      }
      if (v === null) {
        // signs, underscores, long or malformed values: parseIo's own path
        let t = "";
        for (let j = a; j < z; j++) t += String.fromCharCode(b[j]!);
        const w = sys.parseIntZ(t, 0n, 18446744073709551615n);
        v = w === null ? null : Number(w);
      }
      if (k === 0) rd = v;
      else wr = v;
    }
    i = e + 1;
  }
  return rd !== null && wr !== null ? [rd, wr] : null;
}

function matchBytes(b: Uint8Array, at: number, s: string): boolean {
  for (let j = 0; j < s.length; j++) if (b[at + j] !== s.charCodeAt(j)) return false;
  return true;
}

/** Real uid from /proc/<pid>/status ("Uid:\treal\teffective..."). */
export function parseStatusUid(text: string): number | null {
  for (const line of text.split("\n")) {
    if (!line.startsWith("Uid:")) continue;
    const f = line.slice(4).split(/[ \t]+/).filter((x) => x.length > 0);
    if (f.length === 0) return null;
    return sys.parseU32(f[0]!);
  }
  return null;
}

/** A command line as one line: NULs (argument ends), tabs and other
 * controls are spaces; trailing NULs dropped; cut at `max` bytes on a UTF-8
 * boundary. */
export function cmdline(raw: Uint8Array, max = 512): string {
  let n = raw.length;
  while (n > 0 && raw[n - 1] === 0) n--;
  n = Math.min(n, max);
  const b = Buffer.alloc(n);
  for (let i = 0; i < n; i++) {
    const ch = raw[i]!;
    b[i] = ch < 0x20 || ch === 0x7f ? 0x20 : ch;
  }
  return prefixBytes(b, n);
}

/** macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
 * Returns the arguments joined by spaces (at most `max` bytes). */
export function procArgs2(raw: Uint8Array, max = 512): string {
  if (raw.length < 4) return "";
  const argc = new DataView(raw.buffer, raw.byteOffset, raw.byteLength).getInt32(0, true);
  let i = 4;
  while (i < raw.length && raw[i] !== 0) i++; // exec path
  while (i < raw.length && raw[i] === 0) i++; // padding
  const out = Buffer.alloc(max);
  let o = 0;
  for (let k = 0; k < argc && i < raw.length && o < max; k++) {
    if (k > 0) out[o++] = 0x20;
    while (i < raw.length && raw[i] !== 0 && o < max) {
      const ch = raw[i++]!;
      out[o++] = ch < 0x20 || ch === 0x7f ? 0x20 : ch;
    }
    i++;
  }
  return prefixBytes(out, o);
}

/** The first `n` bytes of `b` as UTF-8, a multi-byte sequence cut at the
 * end dropped. */
function prefixBytes(b: Uint8Array, n: number): string {
  let k = n;
  let j = k;
  while (j > 0 && (b[j - 1]! & 0xc0) === 0x80) j--;
  if (j > 0) {
    const lead = b[j - 1]!;
    const need = lead >= 0xf0 ? 4 : lead >= 0xe0 ? 3 : lead >= 0xc0 ? 2 : 1;
    if (need > 1 && k - (j - 1) < need) k = j - 1;
  }
  return Buffer.from(b.buffer, b.byteOffset, k).toString("utf8");
}

/** One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,". */
export function parseNettopLine(line: string): { pid: number; rx: number; tx: number } | null {
  const f = line.split(",");
  if (f.length < 3) return null;
  const who = f[0]!;
  const dot = who.lastIndexOf(".");
  if (dot < 0) return null;
  const pid = sys.parseIntZ(who.slice(dot + 1), -2147483648n, 2147483647n);
  const rx = sys.parseIntZ(f[1]!, 0n, 18446744073709551615n);
  const tx = sys.parseIntZ(f[2]!, 0n, 18446744073709551615n);
  if (pid === null || rx === null || tx === null) return null;
  return { pid: Number(pid), rx: Number(rx), tx: Number(tx) };
}

// ---------------------------------------------------------------- wire format

export interface Header {
  sort: number;
  keys: boolean[];
  energy_est: boolean;
  procs: number;
  unreadable: number;
  window: number;
  /** seconds between the daemon's scans (0: not sent, an older daemon) */
  interval: number;
}

export function emptyHeader(): Header {
  return { sort: 0, keys: [false, false, false, false, false], energy_est: false, procs: 0, unreadable: 0, window: 0, interval: 0 };
}

export interface Row {
  pid: number;
  user: string;
  cpu: number | null;
  mem: number | null;
  rd: number | null;
  wr: number | null;
  rx: number | null;
  tx: number | null;
  watts: number | null;
  name: string;
  args: string;
}

export function rowRank(r: Row, k: number): number {
  switch (k) {
    case Key.mem:
      return r.mem ?? -1;
    case Key.disk:
      return r.rd === null && r.wr === null ? -1 : (r.rd ?? 0) + (r.wr ?? 0);
    case Key.net:
      return r.rx === null && r.tx === null ? -1 : (r.rx ?? 0) + (r.tx ?? 0);
    case Key.energy:
      return r.watts ?? -1;
  }
  return r.cpu ?? -1;
}

function optNum(s: string | undefined): number | null {
  if (s === undefined || s.length === 0 || s === "-") return null;
  const v = sys.parseFloatZ(s);
  return v !== null && Number.isFinite(v) ? v : null;
}

/** Parse a `P` payload: header lines (key=value) up to an empty line, then
 * one tab-separated row per process (at most `max`). Unknown header keys and
 * extra columns are ignored. */
export function parse(text: string, max: number): { hdr: Header; rows: Row[] } {
  const hdr = emptyHeader();
  const rows: Row[] = [];
  const lines = text.split("\n");
  let i = 0;
  for (; i < lines.length; i++) {
    const line = lines[i]!;
    if (line.length === 0) break;
    const eq = line.indexOf("=");
    if (eq < 0) continue;
    const k = line.slice(0, eq);
    const v = line.slice(eq + 1);
    if (k === "sort") hdr.sort = keyFromName(v) ?? Key.cpu;
    else if (k === "keys") {
      for (const name of v.split(",")) {
        const kk = keyFromName(name);
        if (kk !== null) hdr.keys[kk] = true;
      }
    } else if (k === "energy") hdr.energy_est = v === "est";
    else if (k === "procs") hdr.procs = sys.parseUsize(v) ?? 0;
    else if (k === "unreadable") hdr.unreadable = sys.parseUsize(v) ?? 0;
    else if (k === "window") hdr.window = optNum(v) ?? 0;
    else if (k === "interval") hdr.interval = optNum(v) ?? 0;
  }
  for (i++; i < lines.length; i++) {
    if (rows.length === max) break;
    const line = lines[i]!;
    if (line.length === 0) continue;
    const f = line.split("\t");
    const pid = sys.parseIntZ(f[0]!, -2147483648n, 2147483647n);
    if (pid === null) continue;
    rows.push({
      pid: Number(pid),
      user: f[1] ?? "",
      cpu: optNum(f[2]),
      mem: optNum(f[3]),
      rd: optNum(f[4]),
      wr: optNum(f[5]),
      rx: optNum(f[6]),
      tx: optNum(f[7]),
      watts: optNum(f[8]),
      name: f[9] ?? "",
      args: f[10] ?? "",
    });
  }
  return { hdr, rows };
}

/** Text field with tabs and line breaks replaced (they delimit the format). */
function field(s: string): string {
  return s.replace(/[\t\n\r]/g, " ");
}

function num(v: number | null, prec: number): string {
  if (v === null || !Number.isFinite(v)) return "-";
  return sys.fmtD(v, prec);
}

/** One row (see parse for the column order). */
export function rowText(pid: number, user: string, cpu: number | null, mem: number | null, rd: number | null, wr: number | null, rx: number | null, tx: number | null, watts: number | null, name: string, args: string): string {
  return `${pid}\t${field(user)}\t${num(cpu, 1)}\t${num(mem, 0)}\t${num(rd, 0)}\t${num(wr, 0)}\t${num(rx, 0)}\t${num(tx, 0)}\t${num(watts, 3)}\t${field(name)}\t${field(args)}\n`;
}

// ---------------------------------------------------------------- users

const userCache = new Map<number, string>();
let pwLib: { getpwuid(uid: number): unknown } | null = null;

/** uid -> user name (getpwuid once per uid; the uid when unknown). */
export function userName(uid: number): string {
  const c = userCache.get(uid);
  if (c !== undefined) return c;
  let name = `${uid}`;
  try {
    const ffi = require("bun:ffi") as typeof import("bun:ffi");
    pwLib ??= sys.isMacos ? (require("./darwin.ts") as typeof import("./darwin.ts")).libc : (require("./libc_linux.ts") as typeof import("./libc_linux.ts")).libc;
    const pw = pwLib.getpwuid(uid) as import("bun:ffi").Pointer | null;
    if (pw) {
      const np = ffi.read.ptr(pw, 0) as import("bun:ffi").Pointer;
      if (np) name = sys.utf8Prefix(new ffi.CString(np).toString(), 23);
    }
  } catch {}
  userCache.set(uid, name);
  return name;
}

// ---------------------------------------------------------------- scanner

/** The previous reading of a process (one entry per pid, updated in place). */
interface Prev {
  gen: number;
  start: number;
  cpu: number; // Linux clock ticks; macOS ns
  rd: number; // -1: unknown
  wr: number;
  energy: number; // nJ, -1: unknown
  io_denied: boolean;
  /** Linux: /proc/<pid>/stat kept open */
  fd: number;
  /** Linux: /proc/<pid>/io kept open for a process that used CPU (within
   * the fd budget), -1 when none */
  ioFd: number;
  /** this scan's index in the lists, -1 when not seen */
  idx: number;
}

/** Growable typed column (NaN = unknown). */
class Col {
  a: Float64Array;
  constructor(n: number) {
    this.a = new Float64Array(n);
  }
  grow(n: number): void {
    if (n <= this.a.length) return;
    const b = new Float64Array(Math.max(n, this.a.length * 2));
    b.set(this.a);
    this.a = b;
  }
}

const NETTOP = "/usr/bin/nettop";

function pairRank(a: number, b: number): number {
  if (Number.isNaN(a) && Number.isNaN(b)) return -1;
  return (Number.isNaN(a) ? 0 : a) + (Number.isNaN(b) ? 0 : b);
}

// ---------------------------------------------------------------- scan period

/** How often to scan while a client wants process data. A scan costs about
 * the same per process (mostly the kernel generating /proc/<pid>/stat), so
 * a host with many processes scans half as often: every 2 s up to about
 * 1,000 processes, every 4 s above. The choice is made from the last scan's
 * count (processes seen, unreadable ones included) with hysteresis so it
 * does not flap: 2 s -> 4 s above `LARGE_ABOVE`, 4 s -> 2 s below
 * `SMALL_BELOW`. Rates are always over the actual time between the two
 * scans. */
export const PERIOD_SMALL_NS = 2e9;
export const PERIOD_LARGE_NS = 4e9;
export const LARGE_ABOVE = 1100;
export const SMALL_BELOW = 900;

/** The period after a scan that saw `procs` processes, from the current one. */
export function nextPeriod(cur: number, procs: number): number {
  if (cur === PERIOD_LARGE_NS) return procs < SMALL_BELOW ? PERIOD_SMALL_NS : PERIOD_LARGE_NS;
  return procs > LARGE_ABOVE ? PERIOD_LARGE_NS : PERIOD_SMALL_NS;
}

/** The mean CPU package power over a scan window, for the Linux energy
 * split: add each sample taken since the last scan and take the mean at the
 * next one, so a 4 s window splits 4 s of power, not the last second's. */
export class PowerMean {
  sum = 0;
  n = 0;

  add(w: number | null): void {
    if (w === null || !Number.isFinite(w)) return;
    this.sum += w;
    this.n++;
  }

  /** The mean since the last take (`fallback` when nothing was added); clears. */
  take(fallback: number | null): number | null {
    const r = this.n > 0 ? this.sum / this.n : fallback;
    this.clear();
    return r;
  }

  clear(): void {
    this.sum = 0;
    this.n = 0;
  }
}

export class Scanner {
  /** processes in the last scan: pid and readings (NaN = unknown) */
  n = 0;
  pid = new Int32Array(1024);
  cpu = new Col(1024);
  mem = new Col(1024);
  rd = new Col(1024);
  wr = new Col(1024);
  rx = new Col(1024);
  tx = new Col(1024);
  watts = new Col(1024);
  /** Linux: clock ticks since the previous scan (energy estimate) */
  private dtk = new Col(1024);
  private prev = new Map<number, Prev>();
  private gen = 0;
  lastNs = 0;
  windowS = 0;
  unreadable = 0;
  /** scan period chosen from the last scan's process count (nextPeriod) */
  periodNs = PERIOD_SMALL_NS;
  energyEst = sys.isLinux;
  // Linux
  private page = 4096;
  openFds = 0;
  fdBudget = 0;
  private buf = Buffer.alloc(1024);
  private ioBuf = Buffer.alloc(512);
  // macOS
  private pidBox = { buf: new Int32Array(1024) };
  private tbNum = 1;
  private tbDen = 1;
  private ri = new Uint32Array(4 + 80 * 2); // rusage_info_v6: 16-byte uuid, then u64 fields
  private v6ok = false;
  // network (macOS nettop), on demand
  private netUntilNs = 0;
  private netLastNs = 0;
  private netBusy = false;
  private netPrev = new Map<number, [number, number]>();
  private netRates = new Map<number, [number, number]>();
  netOk = false;
  private argsBuf: Buffer | null = null;
  private idx = new Uint32Array(1024);
  // Windows
  private winBufState = { buf: new Uint8Array(0) };
  private winNames = new Map<number, string>();

  /** `root`: the proc file system (a fake one in tests) */
  constructor(private readonly root = "/proc") {
    if (sys.isLinux) {
      try {
        const L = (require("./libc_linux.ts") as typeof import("./libc_linux.ts")).libc;
        // room for a stat fd per process: raise the soft limit toward the
        // hard one, and leave 512 for clients and collectors
        const rl = new BigUint64Array(2);
        if (L.getrlimit(7, rl) === 0) {
          const want = rl[1]! < 16384n ? rl[1]! : 16384n;
          if (rl[0]! < want) {
            rl[0] = want;
            L.setrlimit(7, rl);
            L.getrlimit(7, rl);
          }
          const cur = Number(rl[0]! < 16384n ? rl[0]! : 16384n);
          this.fdBudget = Math.max(cur - 512, 0);
        }
      } catch {}
    }
    if (sys.isMacos) {
      const d = require("./darwin.ts") as typeof import("./darwin.ts");
      const tb = new Uint32Array(2);
      if (d.libc.mach_timebase_info(tb) === 0 && tb[1]! > 0) {
        this.tbNum = tb[0]!;
        this.tbDen = tb[1]!;
      }
      try {
        fs.accessSync(NETTOP, fs.constants.X_OK);
        this.netOk = true;
      } catch {}
    }
  }

  close(): void {
    for (const p of this.prev.values()) this.closeFd(p);
    this.prev.clear();
  }

  private closeFd(p: Prev): void {
    if (p.fd >= 0) {
      sys.closeFd(p.fd);
      p.fd = -1;
      this.openFds = Math.max(this.openFds - 1, 0);
    }
    this.closeIoFd(p);
  }

  private closeIoFd(p: Prev): void {
    if (p.ioFd >= 0) {
      sys.closeFd(p.ioFd);
      p.ioFd = -1;
      this.openFds = Math.max(this.openFds - 1, 0);
    }
  }

  /** Forget previous readings (a scan after a long pause would average
   * rates over the whole pause). The period is kept: it follows the host's
   * process count, not the client. */
  reset(): void {
    this.close();
    this.lastNs = 0;
    this.windowS = 0;
  }

  /** Time from the last scan to the next one. A scan without rates (the
   * first after a pause) is followed by one at the short period, so a client
   * that just opened the box sees rates as soon as on a small host. */
  periodNow(): number {
    return this.windowS === 0 ? PERIOD_SMALL_NS : this.periodNs;
  }

  /** A scan is due at `nowNs` (`slackNs`: how early a periodic caller may be). */
  due(nowNs: number, slackNs: number): boolean {
    return this.lastNs === 0 || Math.max(nowNs - this.lastNs, 0) + slackNs >= this.periodNow();
  }

  /** Sort keys this host can answer. */
  keys(): boolean[] {
    return [true, true, true, sys.isMacos && this.netOk, !sys.isWindows];
  }

  keysText(): string {
    const k = this.keys();
    return KEY_NAMES.filter((_, i) => k[i]).join(",");
  }

  private ensure(n: number): void {
    if (n <= this.pid.length) {
      return;
    }
    const m = Math.max(n, this.pid.length * 2);
    const p = new Int32Array(m);
    p.set(this.pid);
    this.pid = p;
    for (const c of [this.cpu, this.mem, this.rd, this.wr, this.rx, this.tx, this.watts, this.dtk]) c.grow(m);
  }

  private push(pid: number): number {
    const i = this.n++;
    this.ensure(this.n);
    this.pid[i] = pid;
    this.cpu.a[i] = NaN;
    this.mem.a[i] = NaN;
    this.rd.a[i] = NaN;
    this.wr.a[i] = NaN;
    this.rx.a[i] = NaN;
    this.tx.a[i] = NaN;
    this.watts.a[i] = NaN;
    this.dtk.a[i] = NaN;
    return i;
  }

  /** Read every process; rates are against the previous scan. `cpuW` is the
   * CPU package power for the Linux energy estimate (null: none). */
  scan(nowNs: number, cpuW: number | null): void {
    const dt = this.lastNs > 0 && nowNs > this.lastNs ? (nowNs - this.lastNs) / 1e9 : 0;
    this.n = 0;
    this.unreadable = 0;
    this.gen++;
    if (sys.isLinux) this.scanLinux(dt, cpuW);
    else if (sys.isMacos) this.scanMac(dt);
    else if (sys.isWindows) this.scanWindows(dt);
    // processes that are gone
    for (const [pid, p] of this.prev) {
      if (p.gen !== this.gen) {
        this.closeFd(p);
        this.prev.delete(pid);
      }
    }
    this.windowS = dt;
    this.lastNs = nowNs;
    this.periodNs = nextPeriod(this.periodNs, this.n + this.unreadable);
    if (sys.isMacos && nowNs < this.netUntilNs && nowNs - this.netLastNs >= 4900e6) this.sampleNet(nowNs);
    if (sys.isMacos && this.netRates.size > 0 && nowNs < this.netUntilNs) {
      for (let i = 0; i < this.n; i++) {
        const r = this.netRates.get(this.pid[i]!);
        if (r) {
          this.rx.a[i] = r[0];
          this.tx.a[i] = r[1];
        }
      }
    }
  }

  private scanLinux(dt: number, cpuW: number | null): void {
    let names: string[];
    try {
      names = fs.readdirSync(this.root);
    } catch {
      return;
    }
    let totalDticks = 0;
    const buf = this.buf;
    const gen = this.gen;
    for (const name of names) {
      const c0 = name.charCodeAt(0);
      if (c0 < 48 || c0 > 57) continue;
      const pid = Number(name);
      if (!Number.isInteger(pid)) continue;
      let old = this.prev.get(pid);
      // the stat fd kept from the last scan (a read fails once its process
      // is gone, even if the pid was reused), else open it
      let fd = -1;
      let len: number | null = null;
      if (old && old.fd >= 0) {
        fd = old.fd;
        old.fd = -1;
        len = sys.preadOnce(fd, buf);
        if (len === null) {
          sys.closeFd(fd);
          this.openFds = Math.max(this.openFds - 1, 0);
          fd = -1;
        }
      }
      if (len === null) {
        fd = sys.openRead(`${this.root}/${name}/stat`);
        if (fd < 0) continue;
        len = sys.preadOnce(fd, buf);
        if (len === null || this.openFds >= this.fdBudget) {
          sys.closeFd(fd);
          fd = -1;
        } else this.openFds++;
        if (len === null) continue;
      }
      // fields after the last ')': state ppid ... utime(11) stime(12) ...
      // starttime(19) vsize rss(21)
      let close = len - 1;
      while (close >= 0 && buf[close] !== 0x29) close--;
      let ticks = 0,
        start = 0,
        rss = 0,
        nf = 0;
      if (close > 0) {
        let i = close + 1;
        while (i < len && nf < 22) {
          while (i < len && (buf[i] === 0x20 || buf[i] === 0x0a)) i++;
          if (i >= len) break;
          let v = 0;
          let digits = true;
          const s0 = i;
          while (i < len && buf[i] !== 0x20 && buf[i] !== 0x0a) {
            const ch = buf[i]!;
            if (ch < 48 || ch > 57) digits = false;
            else v = v * 10 + (ch - 48);
            i++;
          }
          if (!digits || i === s0) v = 0;
          if (nf === 11 || nf === 12) ticks += v;
          else if (nf === 19) start = v;
          else if (nf === 21) rss = v;
          nf++;
        }
      }
      if (nf < 22) {
        if (fd >= 0) {
          sys.closeFd(fd);
          this.openFds = Math.max(this.openFds - 1, 0);
        }
        continue;
      }
      const i = this.push(pid);
      this.mem.a[i] = rss * this.page;
      const same = old !== undefined && old.gen === gen - 1 && old.start === start;
      if (!old) {
        old = { gen, start, cpu: ticks, rd: -1, wr: -1, energy: -1, io_denied: false, fd, ioFd: -1, idx: i };
        this.prev.set(pid, old);
        this.readIo(name, old, false, dt, i);
        continue;
      }
      const oldCpu = old.cpu;
      const oldDenied = old.io_denied;
      if (same && dt > 0) {
        const dtk = Math.max(ticks - oldCpu, 0);
        totalDticks += dtk;
        this.dtk.a[i] = dtk;
        this.cpu.a[i] = Math.fround((dtk / 100 / dt) * 100);
      }
      old.gen = gen;
      old.fd = fd;
      old.idx = i;
      old.cpu = ticks;
      if (!same) {
        // a new process under a reused pid: the io fd was the old one's
        this.closeIoFd(old);
        old.start = start;
        old.rd = -1;
        old.wr = -1;
        old.io_denied = false;
        this.readIo(name, old, false, dt, i);
        continue;
      }
      // storage I/O: readable for our own processes only; a denied process
      // is not retried. /proc/<pid>/io sums every thread and costs as much
      // as stat, so a process that used no CPU since the last scan (it
      // cannot have issued I/O) keeps its counters
      if (ticks === oldCpu && !oldDenied) {
        if (dt > 0 && old.rd >= 0) {
          this.rd.a[i] = 0;
          this.wr.a[i] = 0;
        }
      } else if (!oldDenied) this.readIo(name, old, true, dt, i);
    }
    // energy estimate: package power split by each process's CPU time
    if (cpuW !== null && totalDticks > 0 && dt > 0) {
      for (let i = 0; i < this.n; i++) {
        const dtk = this.dtk.a[i]!;
        if (!Number.isNaN(dtk)) this.watts.a[i] = Math.fround((dtk / totalDticks) * cpuW);
      }
    }
  }

  /** /proc/<pid>/io into `p` (rates when `same` and the old counters are
   * known), through the fd kept for the same process, else a fresh open. The
   * fd is kept (within the fd budget) only for a process seen before that
   * used CPU (`same`), as Zig's readIo; a kept fd that fails is retried by a
   * fresh open. */
  private readIo(name: string, p: Prev, same: boolean, dt: number, i: number): void {
    let len: number | null = null;
    if (same && p.ioFd >= 0) {
      len = sys.preadOnce(p.ioFd, this.ioBuf);
      if (len === null) this.closeIoFd(p);
    }
    if (len === null) {
      const fd = sys.openRead(`${this.root}/${name}/io`);
      len = fd >= 0 ? sys.preadOnce(fd, this.ioBuf) : null;
      if (len !== null && same && this.openFds < this.fdBudget) {
        p.ioFd = fd;
        this.openFds++;
      } else sys.closeFd(fd);
    }
    if (len === null) {
      p.io_denied = true;
      return;
    }
    const io = parseIoBytes(this.ioBuf, len);
    if (!io) return;
    if (same && dt > 0 && p.rd >= 0 && p.wr >= 0) {
      this.rd.a[i] = Math.max(io[0] - p.rd, 0) / dt;
      this.wr.a[i] = Math.max(io[1] - p.wr, 0) / dt;
    }
    p.rd = io[0];
    p.wr = io[1];
  }

  private scanMac(dt: number): void {
    const d = require("./darwin.ts") as typeof import("./darwin.ts");
    const np = d.listAllPids(this.pidBox);
    const pids = this.pidBox.buf;
    const ri = this.ri;
    const gen = this.gen;
    // u64 field k of rusage_info_v6 (after the 16-byte uuid), exact below 2^53
    const f = (k: number) => ri[4 + 2 * k]! + ri[5 + 2 * k]! * 4294967296;
    for (let j = 0; j < np; j++) {
      const pid = pids[j]!;
      if (pid <= 0) continue;
      let energyOk = true;
      if (d.libc.proc_pid_rusage(pid, 6, ri) !== 0) {
        energyOk = false;
        // macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6 worked,
        // a failure means no access: skip the second call.
        if (this.v6ok || d.libc.proc_pid_rusage(pid, 4, ri) !== 0) {
          this.unreadable++;
          continue;
        }
      }
      if (energyOk) this.v6ok = true;
      const cpuNs = ((f(0) + f(1)) * this.tbNum) / this.tbDen;
      const energy = energyOk && f(40) > 0 ? f(40) : f(31) > 0 ? f(31) : -1;
      const i = this.push(pid);
      this.mem.a[i] = f(7);
      const start = f(8);
      const rd = f(16);
      const wr = f(17);
      let old = this.prev.get(pid);
      if (old && old.gen === gen - 1 && old.start === start && dt > 0) {
        this.cpu.a[i] = Math.fround((Math.max(cpuNs - old.cpu, 0) / 1e9 / dt) * 100);
        this.rd.a[i] = Math.max(rd - Math.max(old.rd, 0), 0) / dt;
        this.wr.a[i] = Math.max(wr - Math.max(old.wr, 0), 0) / dt;
        if (energy >= 0 && old.energy >= 0) this.watts.a[i] = Math.fround(Math.max(energy - old.energy, 0) / 1e9 / dt);
      }
      if (!old) {
        old = { gen, start, cpu: cpuNs, rd, wr, energy, io_denied: false, fd: -1, ioFd: -1, idx: i };
        this.prev.set(pid, old);
      } else {
        old.gen = gen;
        old.start = start;
        old.cpu = cpuNs;
        old.rd = rd;
        old.wr = wr;
        old.energy = energy;
        old.idx = i;
      }
    }
  }

  private scanWindows(dt: number): void {
    const w = require("./win32.ts") as typeof import("./win32.ts");
    const gen = this.gen;
    this.winNames.clear();
    w.scanProcs(this.winBufState, (p) => {
      const i = this.push(p.pid);
      this.mem.a[i] = p.mem;
      if (p.name.length > 0) this.winNames.set(p.pid, sys.utf8Prefix(p.name, 32));
      let old = this.prev.get(p.pid);
      if (old && old.gen === gen - 1 && old.start === p.start && dt > 0) {
        this.cpu.a[i] = Math.fround((Math.max(p.cpuNs - old.cpu, 0) / 1e9 / dt) * 100);
        this.rd.a[i] = Math.max(p.rd - Math.max(old.rd, 0), 0) / dt;
        this.wr.a[i] = Math.max(p.wr - Math.max(old.wr, 0), 0) / dt;
      }
      if (!old) {
        old = { gen, start: p.start, cpu: p.cpuNs, rd: p.rd, wr: p.wr, energy: -1, io_denied: false, fd: -1, ioFd: -1, idx: i };
        this.prev.set(p.pid, old);
      } else {
        old.gen = gen;
        old.start = p.start;
        old.cpu = p.cpuNs;
        old.rd = p.rd;
        old.wr = p.wr;
        old.idx = i;
      }
    });
  }

  /** Per-process network bytes from one run of nettop (macOS), in the
   * background: its rates show from the next answer on. Its counters are
   * per open socket, so a closed socket lowers a total: such deltas count
   * as 0. */
  private sampleNet(nowNs: number): void {
    if (!sys.isMacos || !this.netOk || this.netBusy) return;
    const dt = this.netLastNs > 0 ? (nowNs - this.netLastNs) / 1e9 : 0;
    this.netLastNs = nowNs;
    this.netBusy = true;
    let proc: ReturnType<typeof Bun.spawn>;
    try {
      proc = Bun.spawn([NETTOP, "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"], { stdin: "ignore", stdout: "pipe", stderr: "ignore", env: {} });
    } catch {
      this.netBusy = false;
      return;
    }
    const timer = setTimeout(() => proc.kill(9), 1500);
    new Response(proc.stdout as ReadableStream).text().then(
      (out) => {
        clearTimeout(timer);
        this.netBusy = false;
        const cur = new Map<number, [number, number]>();
        this.netRates.clear();
        for (const line of out.split("\n")) {
          const e = parseNettopLine(line);
          if (!e) continue;
          cur.set(e.pid, [e.rx, e.tx]);
          const p = this.netPrev.get(e.pid);
          if (dt > 0 && p) this.netRates.set(e.pid, [Math.max(e.rx - p[0], 0) / dt, Math.max(e.tx - p[1], 0) / dt]);
        }
        this.netPrev = cur;
      },
      () => {
        clearTimeout(timer);
        this.netBusy = false;
      },
    );
  }

  /** Keep network sampling on while a client sorts by network. */
  wantNet(nowNs: number): void {
    if (!sys.isMacos || !this.netOk) return;
    const was = nowNs < this.netUntilNs;
    this.netUntilNs = nowNs + 10e9;
    if (!was) {
      this.netLastNs = 0;
      this.sampleNet(nowNs);
    }
  }

  /** The value key `k` ranks process `i` by (higher first); -1 unknown. */
  private rank(i: number, k: number): number {
    switch (k) {
      case Key.mem: {
        const m = this.mem.a[i]!;
        return Number.isNaN(m) ? -1 : m;
      }
      case Key.disk:
        return pairRank(this.rd.a[i]!, this.wr.a[i]!);
      case Key.net:
        return pairRank(this.rx.a[i]!, this.tx.a[i]!);
      case Key.energy: {
        const w = this.watts.a[i]!;
        return Number.isNaN(w) ? -1 : w;
      }
    }
    const c = this.cpu.a[i]!;
    return Number.isNaN(c) ? -1 : c;
  }

  private ranks = new Float64Array(1024);

  /** Indices of the `n` highest-ranked processes for `k` (ties: lower pid). */
  topN(k: number, n: number): Uint32Array {
    if (this.idx.length < this.n) {
      this.idx = new Uint32Array(Math.max(this.n, this.idx.length * 2));
      this.ranks = new Float64Array(this.idx.length);
    }
    const idx = this.idx.subarray(0, this.n);
    const rk = this.ranks;
    const pid = this.pid;
    for (let i = 0; i < this.n; i++) {
      idx[i] = i;
      rk[i] = this.rank(i, k);
    }
    idx.sort((a, b) => (rk[a] !== rk[b] ? (rk[a]! > rk[b]! ? -1 : 1) : pid[a]! - pid[b]!));
    return idx.subarray(0, Math.min(n, this.n));
  }

  /** Answer: header, then the top `n` rows for `key`; command lines only
   * when `args`. */
  write(out: Buf, key: number, n: number, args: boolean): void {
    let s = `sort=${keyName(key)}\nkeys=${this.keysText()}\nenergy=${this.energyEst ? "est" : "measured"}\nprocs=${this.n + this.unreadable}\nunreadable=${this.unreadable}\nwindow=${sys.fmtD(this.windowS, 2)}\ninterval=${Math.floor(this.periodNs / 1e9)}\n\n`;
    const top = this.topN(key, Math.min(n, 500));
    const nn = (c: Col, i: number) => {
      const x = c.a[i]!;
      return Number.isNaN(x) ? null : x;
    };
    for (const i of top) {
      const pid = this.pid[i]!;
      let user = "";
      let argv = "";
      let name = "";
      if (sys.isLinux) {
        const st = this.readSmall(`${this.root}/${pid}/stat`, 1024);
        if (st !== null) {
          const o = st.indexOf("(");
          const c = st.lastIndexOf(")");
          if (o >= 0 && c > o) name = sys.utf8Prefix(st.slice(o + 1, c), 32);
        }
        const t = this.readSmall(`${this.root}/${pid}/status`, 2048);
        if (t !== null) {
          const uid = parseStatusUid(t);
          if (uid !== null) user = userName(uid);
        }
        if (args) {
          const raw = this.readRaw(`${this.root}/${pid}/cmdline`, 512, false);
          if (raw !== null) argv = cmdline(raw);
        }
      } else if (sys.isMacos) {
        const d = require("./darwin.ts") as typeof import("./darwin.ts");
        const nb = this.buf;
        const k = d.libc.proc_name(pid, nb, 64);
        if (k > 0) name = sys.utf8Prefix(nb.toString("utf8", 0, k), 32);
        const si = this.rowBuf.subarray(0, 64);
        if (d.libc.proc_pidinfo(pid, 13, 0, si, 64) === 64) {
          user = userName(si.readUInt32LE(36));
          if (name.length === 0) {
            const z = si.indexOf(0, 16);
            name = sys.utf8Prefix(si.toString("utf8", 16, z < 0 || z > 32 ? 32 : z), 32);
          }
        }
        if (args) {
          // the argument area includes the environment: it can be far over
          // a page, and a short buffer fails the call
          this.argsBuf ??= Buffer.alloc(256 * 1024);
          const len = new BigUint64Array([BigInt(this.argsBuf.length)]);
          const mib = new Int32Array([1, 49, pid]); // CTL_KERN, KERN_PROCARGS2
          if (d.libc.sysctl(mib, 3, this.argsBuf, len, null, 0) === 0) argv = procArgs2(this.argsBuf.subarray(0, Number(len[0]!)));
        }
      } else if (sys.isWindows) {
        const w = require("./win32.ts") as typeof import("./win32.ts");
        name = this.winNames.get(pid) ?? "";
        user = sys.utf8Prefix(w.procUserOf(pid), 23);
        if (args) argv = sys.utf8Prefix(w.procCmdline(pid), 512);
      }
      s += rowText(pid, user, nn(this.cpu, i), nn(this.mem, i), nn(this.rd, i), nn(this.wr, i), nn(this.rx, i), nn(this.tx, i), nn(this.watts, i), name, argv);
    }
    out.bytes(sys.utf8(s));
  }

  /** one buffer for every per-row read in `write` (stat, status, cmdline) */
  private rowBuf = Buffer.alloc(2048);

  /** Up to `max` bytes of `path` (a view of `rowBuf`, valid until the next
   * read). `once`: one pread, for files generated whole on each read (stat,
   * status); cmdline is read from the process's memory, to EOF. */
  private readRaw(path: string, max: number, once = true): Uint8Array | null {
    const fd = sys.openRead(path);
    if (fd < 0) return null;
    const b = this.rowBuf.subarray(0, max);
    const n = once ? sys.preadOnce(fd, b) : sys.preadAll(fd, b);
    sys.closeFd(fd);
    return n === null ? null : b.subarray(0, n);
  }

  private readSmall(path: string, max: number): string | null {
    const r = this.readRaw(path, max);
    return r === null ? null : Buffer.from(r.buffer, r.byteOffset, r.length).toString("utf8");
  }
}
