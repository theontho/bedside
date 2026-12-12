// Windows collector via Win32 and Native APIs (bun:ffi, no WMI, no PDH, no
// administrator rights). Modeled on src/collect/windows.rs.
import type { Collector, Shared } from "./collect.ts";
import { Fs } from "./fs.ts";
import * as parse from "./parse.ts";
import type { Registry, Sample } from "./series.ts";
import * as sys from "./sys.ts";
import * as w from "./win32.ts";
import type { Pointer } from "bun:ffi";

const MAX_CORES = 1024;
const MAX_DISKS = 16;
const MAX_NETS = 16;
const RESCAN_NS = 60e9;
const MEDIUM_NS = 5e9;
const LOAD_NS = 5e9;

export const profNames = ["cpu", "procs", "mem", "disk+net", "other"];
export const profNs = new Array<number>(profNames.length).fill(0);
let profOn = false;
export function setProfile(v: boolean): void {
  profOn = v;
}

interface DiskState {
  name: string;
  h: bigint;
  r: number;
  w: number;
  u: number;
  prev: [bigint, bigint, bigint, bigint] | null;
}

interface NetState {
  luid: bigint;
  index: number;
  name: string;
  kind: string;
  rx: number;
  tx: number;
  rxt: number;
  txt: number;
  prev: [bigint, bigint] | null;
  seen: boolean;
}

/** "Ethernet 2" -> "ethernet-2": series names keep [a-z0-9_.-]. */
export function netName(alias: string): string {
  let out = "";
  for (let i = 0; i < alias.length; i++) {
    const c = alias.charCodeAt(i);
    if (c >= 65 && c <= 90) out += String.fromCharCode(c + 32);
    else if ((c >= 97 && c <= 122) || (c >= 48 && c <= 57) || c === 95 || c === 45) out += alias[i];
    else if (!out.endsWith("-")) out += "-";
  }
  const t = out.replace(/^-+|-+$/g, "");
  return t.length === 0 ? "if" : sys.utf8Prefix(t, 32);
}

/** Exponentially damped moving averages as the Unix kernels keep them. */
export function damp(load: [number, number, number], n: number, dt: number): void {
  const periods = [60, 300, 900];
  for (let i = 0; i < 3; i++) {
    const e = Math.exp(-dt / periods[i]!);
    load[i] = load[i]! * e + n * (1 - e);
  }
}

const SPPI_SIZE = 48;
const DISK_PERF_SIZE = 88;
const MIB_IF_ROW2_SIZE = 1352;
const PPI_SIZE = 24;

function diskPerf(h: bigint, buf: Uint8Array, ret: Uint32Array): [bigint, bigint, bigint, bigint] | null {
  ret[0] = 0;
  const ok = w.k32.DeviceIoControl(h, w.IOCTL_DISK_PERFORMANCE, null, 0, buf, DISK_PERF_SIZE, ret, null);
  if (ok === 0) return null;
  const dv = new DataView(buf.buffer, buf.byteOffset, DISK_PERF_SIZE);
  const rd = dv.getBigInt64(0, true);
  const wr = dv.getBigInt64(8, true);
  const idle = dv.getBigInt64(32, true);
  const qtime = dv.getBigInt64(56, true);
  return [rd > 0n ? rd : 0n, wr > 0n ? wr : 0n, idle > 0n ? idle : 0n, qtime > 0n ? qtime : 0n];
}

function cpuMhz(n: number): number | null {
  const cnt = Math.max(n, 1);
  const buf = new Uint8Array(cnt * PPI_SIZE);
  if (w.powrprof.CallNtPowerInformation(w.ProcessorInformation, null, 0, buf, buf.byteLength) !== 0) return null;
  const dv = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  let sum = 0;
  let k = 0;
  for (let i = 0; i < cnt; i++) {
    const cur = dv.getUint32(i * PPI_SIZE + 8, true);
    if (cur > 0) {
      sum += cur;
      k++;
    }
  }
  return k > 0 ? sum / k : null;
}

const satBig = (a: bigint, b: bigint): bigint => (a > b ? a - b : 0n);
const mibOf = (b: bigint): number => Number((b + (1n << 19n)) >> 20n);

export class Win implements Collector {
  shared: Shared = { dt_s: 0, busy_us: 0, pkg_w: null, gpu_w: [] };
  private reg: Registry;
  private id: {
    cpu: number;
    usr: number;
    sys: number;
    load1: number;
    load5: number;
    load15: number;
    run: number;
    mtotal: number;
    mavail: number;
    mused: number;
    mcache: number;
    mfree: number;
    mwired: number;
    mapp: number;
    swused: number;
    swtotal: number;
    procs: number;
    ag: [number, number, number];
    cmax: number;
    cbusy: number;
    mhz: number;
  };
  private coreIds: number[] = [];
  private prevCpu: [bigint, bigint, bigint][] = [];
  private cpuBuf = new Uint8Array(64 * SPPI_SIZE);
  private cpuRet = new Uint32Array(1);
  private ncores = 0;
  private prevNs = 0;
  private disks: DiskState[] = [];
  private diskBuf = new Uint8Array(DISK_PERF_SIZE);
  private diskRet = new Uint32Array(1);
  private nets: NetState[] = [];
  private netRowBuf = new Uint8Array(MIB_IF_ROW2_SIZE);
  private lastScan = 0;
  private lastMedium = 0;
  private mhzLast: number | null = null;
  private fs = new Fs();
  private cpuName = "CPU";
  private boot = 0;
  private load: [number, number, number] | null = null;
  private lastLoad = 0;
  private procBufState = { buf: new Uint8Array(512 * 1024) };
  private pfBuf = new Uint8Array(4096);
  private pfRet = new Uint32Array(1);
  private memBuf = new Uint8Array(64);
  private piBuf = new Uint8Array(104);
  private battBuf = new Uint8Array(12);
  private battIds: [number, number, number] | null = null;
  private busy: number[] = [];

  constructor(reg: Registry) {
    this.reg = reg;
    this.boot = sys.now() - Number(w.k32.GetTickCount64() / 1000n);
    this.id = {
      cpu: reg.add("cpu", 10),
      usr: reg.add("cpu.usr", 1),
      sys: reg.add("cpu.sys", 1),
      load1: reg.add("load1", 100),
      load5: reg.add("load5", 100),
      load15: reg.add("load15", 100),
      run: reg.add("procs.run", 1),
      mtotal: reg.add("mem.total", 1),
      mavail: reg.add("mem.avail", 1),
      mused: reg.add("mem.used", 1),
      mcache: reg.add("mem.cache", 1),
      mfree: reg.add("mem.free", 1),
      mwired: reg.add("mem.wired", 1),
      mapp: reg.add("mem.app", 1),
      swused: reg.add("swap.used", 1),
      swtotal: reg.add("swap.total", 1),
      procs: reg.add("procs", 1),
      ag: [reg.add("ag.claude", 1), reg.add("ag.codex", 1), reg.add("ag.node", 1)],
      cmax: reg.add("cpu.max", 10),
      cbusy: reg.add("cpu.nbusy", 1),
      mhz: reg.add("cpu.mhz", 1),
    };
    const rawCpu = w.regString("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString");
    if (rawCpu && rawCpu.length > 0) this.cpuName = parse.cleanCpuName(rawCpu, 48);
    if (w.k32.GetSystemPowerStatus(this.battBuf) !== 0) {
      const flag = this.battBuf[1]!;
      if (flag !== 128 && flag !== 255) {
        this.battIds = [reg.add("batt", 1), reg.add("ac", 1), reg.add("batt.min", 1)];
      }
    }
    this.rescan();
    this.lastScan = sys.monoNs();
  }

  close(): void {
    for (const d of this.disks) {
      if (d.h !== 0n && d.h !== w.INVALID_HANDLE_VALUE) w.k32.CloseHandle(d.h);
    }
    this.disks.length = 0;
  }

  private rescan(): void {
    this.scanDisks();
  }

  private scanDisks(): void {
    for (let n = 0; n < MAX_DISKS; n++) {
      const name = `disk${n}`;
      if (this.disks.some((d) => d.name === name)) continue;
      const wp = w.wide(`\\\\.\\PhysicalDrive${n}`);
      const h = w.k32.CreateFileW(wp, 0, w.FILE_SHARE_READ | w.FILE_SHARE_WRITE, null, w.OPEN_EXISTING, 0, 0n);
      if (h === 0n || h === w.INVALID_HANDLE_VALUE) continue;
      if (diskPerf(h, this.diskBuf, this.diskRet) === null) {
        w.k32.CloseHandle(h);
        continue;
      }
      this.disks.push({
        name,
        h,
        r: this.reg.add(`d.${name}.r`, 1),
        w: this.reg.add(`d.${name}.w`, 1),
        u: this.reg.add(`d.${name}.u`, 1),
        prev: null,
      });
    }
  }

  sample(s: Sample): void {
    const nowNs = sys.monoNs();
    let pt = profOn ? nowNs : 0;
    const mark = (idx: number) => {
      if (!profOn) return;
      const t = sys.monoNs();
      profNs[idx]! += t - pt;
      pt = t;
    };

    const rescan = nowNs - this.lastScan >= RESCAN_NS;
    if (rescan) {
      this.rescan();
      this.lastScan = nowNs;
    }
    const dt = this.prevNs !== 0 ? (nowNs - this.prevNs) / 1e9 : 0;
    this.shared.dt_s = dt;

    this.sampleCpu(s);
    mark(0);

    if (this.lastLoad === 0 || nowNs - this.lastLoad >= LOAD_NS) {
      const ldt = this.lastLoad === 0 ? 0 : (nowNs - this.lastLoad) / 1e9;
      this.lastLoad = nowNs;
      this.sampleProcs(s, ldt);
    }
    if (this.load !== null) {
      s.setF(this.id.load1, 100, this.load[0]);
      s.setF(this.id.load5, 100, this.load[1]);
      s.setF(this.id.load15, 100, this.load[2]);
    }
    mark(1);

    this.sampleMem(s);
    mark(2);

    this.sampleDisks(s, dt);
    this.sampleNets(s, dt, rescan || this.prevNs === 0);
    mark(3);

    if (this.lastMedium === 0 || nowNs - this.lastMedium >= MEDIUM_NS) {
      this.lastMedium = nowNs;
      this.mhzLast = cpuMhz(Math.max(this.ncores, 1));
    }
    if (this.mhzLast !== null) s.setF(this.id.mhz, 1, this.mhzLast);
    this.sampleBattery(s);
    this.fs.sample(this.reg, s, nowNs);
    mark(4);

    this.prevNs = nowNs;
  }

  private sampleCpu(s: Sample): void {
    this.shared.busy_us = 0;
    const nReq = Math.max(1, Math.min(w.k32.GetActiveProcessorCount(0xffff), MAX_CORES));
    if (this.cpuBuf.length < nReq * SPPI_SIZE) this.cpuBuf = new Uint8Array(nReq * SPPI_SIZE);
    this.cpuRet[0] = 0;
    const st = w.ntdll.NtQuerySystemInformation(w.SystemProcessorPerformanceInformation, this.cpuBuf, nReq * SPPI_SIZE, this.cpuRet);
    if (st !== 0) return;
    const n = Math.min(Math.floor(this.cpuRet[0]! / SPPI_SIZE), nReq);
    for (let i = this.coreIds.length; i < n; i++) {
      this.coreIds.push(this.reg.add(`c.${i}`, 1));
    }
    const dv = new DataView(this.cpuBuf.buffer, this.cpuBuf.byteOffset, n * SPPI_SIZE);
    const cur: [bigint, bigint, bigint][] = new Array(n);
    for (let i = 0; i < n; i++) {
      const o = i * SPPI_SIZE;
      cur[i] = [dv.getBigInt64(o, true), dv.getBigInt64(o + 8, true), dv.getBigInt64(o + 16, true)];
    }
    if (this.prevCpu.length === n) {
      let tot = 0n;
      let idle = 0n;
      let user = 0n;
      this.busy.length = 0;
      for (let i = 0; i < n; i++) {
        const c = cur[i]!;
        const p = this.prevCpu[i]!;
        const di = c[0] > p[0] ? c[0] - p[0] : 0n;
        const dk = c[1] > p[1] ? c[1] - p[1] : 0n;
        const du = c[2] > p[2] ? c[2] - p[2] : 0n;
        const t = dk + du; // KernelTime includes IdleTime
        const idi = di < t ? di : t;
        tot += t;
        idle += idi;
        user += du;
        if (t > 0n) {
          const b = (100 * Number(t - idi)) / Number(t);
          s.setF(this.coreIds[i]!, 1, b);
          this.busy.push(b);
        }
      }
      if (tot > 0n) {
        const totN = Number(tot);
        const busyN = Number(tot - idle);
        const userN = Number(user);
        s.setF(this.id.cpu, 10, (100 * busyN) / totN);
        s.setF(this.id.usr, 1, (100 * userN) / totN);
        s.setF(this.id.sys, 1, (100 * Math.max(busyN - userN, 0)) / totN);
        this.shared.busy_us = busyN / 10;
      }
      if (this.busy.length > 0) {
        let mx = 0;
        let nb = 0;
        for (const b of this.busy) {
          if (b > mx) mx = b;
          if (b >= 50) nb++;
        }
        s.setF(this.id.cmax, 10, mx);
        s.set(this.id.cbusy, nb);
      }
    }
    this.ncores = n;
    this.prevCpu = cur;
  }

  private sampleProcs(s: Sample, dt: number): void {
    let n = 0;
    let run = 0;
    const ag = [0, 0, 0];
    const ok = w.scanProcs(this.procBufState, (p) => {
      n++;
      run += p.runnable;
      const lower = p.name.toLowerCase();
      const base = lower.endsWith(".exe") ? lower.slice(0, -4) : lower;
      const k = parse.agentKind(base);
      if (k !== null) ag[k]!++;
    });
    if (this.procBufState.buf.length > 4 << 20) this.procBufState.buf = new Uint8Array(512 * 1024);
    if (!ok) return;
    s.set(this.id.procs, n);
    s.set(this.id.run, run);
    for (let i = 0; i < 3; i++) s.set(this.id.ag[i]!, ag[i]!);
    if (this.load === null) this.load = [run, run, run];
    else if (dt > 0) damp(this.load, run, dt);
  }

  private sampleMem(s: Sample): void {
    const mdv = new DataView(this.memBuf.buffer, this.memBuf.byteOffset, 64);
    mdv.setUint32(0, 64, true);
    const pdv = new DataView(this.piBuf.buffer, this.piBuf.byteOffset, 104);
    pdv.setUint32(0, 104, true);
    const ok = w.k32.GlobalMemoryStatusEx(this.memBuf) !== 0;
    const okPi = w.k32.K32GetPerformanceInfo(this.piBuf, 104) !== 0;
    if (ok) {
      const total = mdv.getBigUint64(8, true);
      const avail = mdv.getBigUint64(16, true);
      const used = satBig(total, avail);
      s.set(this.id.mtotal, mibOf(total));
      s.set(this.id.mavail, mibOf(avail));
      s.set(this.id.mused, mibOf(used));
      if (okPi) {
        const page = pdv.getBigUint64(80, true);
        const wired = pdv.getBigUint64(72, true) * page;
        const cache = pdv.getBigUint64(48, true) * page;
        s.set(this.id.mwired, mibOf(wired));
        s.set(this.id.mcache, mibOf(cache));
        s.set(this.id.mfree, mibOf(satBig(avail, cache)));
        s.set(this.id.mapp, mibOf(satBig(used, wired)));
      }
    }
    const pf = this.pagefiles();
    if (pf !== null) {
      s.set(this.id.swtotal, mibOf(pf[0]));
      s.set(this.id.swused, mibOf(pf[1]));
    }
  }

  private pagefiles(): [bigint, bigint] | null {
    this.pfRet[0] = 0;
    const st = w.ntdll.NtQuerySystemInformation(w.SystemPageFileInformation, this.pfBuf, this.pfBuf.length, this.pfRet);
    if (st !== 0) return null;
    const len = Math.min(this.pfRet[0]!, this.pfBuf.length);
    const dv = new DataView(this.pfBuf.buffer, this.pfBuf.byteOffset, len);
    let total = 0n;
    let used = 0n;
    let off = 0;
    while (off + 16 <= len) {
      const next = dv.getUint32(off, true);
      total += BigInt(dv.getUint32(off + 4, true)) * 4096n;
      used += BigInt(dv.getUint32(off + 8, true)) * 4096n;
      if (next === 0) break;
      off += next;
    }
    return [total, used];
  }

  private sampleDisks(s: Sample, dt: number): void {
    for (const d of this.disks) {
      const cur = diskPerf(d.h, this.diskBuf, this.diskRet);
      if (cur === null) continue;
      if (d.prev !== null && dt > 0) {
        s.setF(d.r, 1, Number(satBig(cur[0], d.prev[0])) / 1024 / dt);
        s.setF(d.w, 1, Number(satBig(cur[1], d.prev[1])) / 1024 / dt);
        const q = satBig(cur[3], d.prev[3]);
        if (q > 0n) {
          const idleRaw = satBig(cur[2], d.prev[2]);
          const idle = idleRaw < q ? idleRaw : q;
          s.setF(d.u, 1, (100 * Number(q - idle)) / Number(q));
        }
      }
      d.prev = cur;
    }
  }

  private sampleNets(s: Sample, dt: number, rescan: boolean): void {
    if (rescan) this.scanNets();
    const row = this.netRowBuf;
    const dv = new DataView(row.buffer, row.byteOffset, MIB_IF_ROW2_SIZE);
    for (const n of this.nets) {
      row.fill(0);
      dv.setBigUint64(0, n.luid, true);
      n.seen = w.iphlpapi.GetIfEntry2(row) === 0;
      if (!n.seen) {
        n.prev = null;
        continue;
      }
      const rx = dv.getBigUint64(1208, true);
      const tx = dv.getBigUint64(1280, true);
      s.set(n.rxt, Number(rx >> 20n));
      s.set(n.txt, Number(tx >> 20n));
      if (n.prev !== null && dt > 0) {
        s.setF(n.rx, 1, Number(satBig(rx, n.prev[0])) / 1024 / dt);
        s.setF(n.tx, 1, Number(satBig(tx, n.prev[1])) / 1024 / dt);
      }
      n.prev = [rx, tx];
    }
  }

  private scanNets(): void {
    const tPtr = new BigUint64Array(1);
    if (w.iphlpapi.GetIfTable2(tPtr) !== 0 || tPtr[0] === 0n) return;
    const tablePtr = Number(tPtr[0]!) as Pointer;
    try {
      const numEntries = w.read.u32(tablePtr, 0);
      if (numEntries === 0) return;
      const ab = w.toArrayBuffer(tablePtr, 8, numEntries * MIB_IF_ROW2_SIZE);
      const bytes = new Uint8Array(ab);
      const dv = new DataView(ab);
      for (let i = 0; i < numEntries; i++) {
        if (this.nets.length === MAX_NETS) break;
        const o = i * MIB_IF_ROW2_SIZE;
        const luid = dv.getBigUint64(o, true);
        if (this.nets.some((n) => n.luid === luid)) continue;
        const idx = dv.getUint32(o + 8, true);
        const alias = w.fromWideBytes(bytes, o + 28, 514);
        const flags = bytes[o + 1152]!;
        const hw = (flags & 1) !== 0;
        const filter = (flags & 2) !== 0;
        const ty = dv.getUint32(o + 1128, true);
        let kind: string;
        if (alias.toLowerCase().startsWith("tailscale")) kind = "tailscale";
        else if (!hw || filter) continue;
        else if (ty === 71) kind = "wifi";
        else if (ty === 6) kind = "ether";
        else continue;

        let name = netName(alias);
        if (this.nets.some((n) => n.name === name)) name = `${name}-${idx}`;
        this.nets.push({
          luid,
          index: idx,
          name,
          kind,
          rx: this.reg.add(`n.${name}.rx`, 1),
          tx: this.reg.add(`n.${name}.tx`, 1),
          rxt: this.reg.add(`n.${name}.rxtot`, 1),
          txt: this.reg.add(`n.${name}.txtot`, 1),
          prev: null,
          seen: false,
        });
      }
    } finally {
      w.iphlpapi.FreeMibTable(tablePtr);
    }
  }

  private sampleBattery(s: Sample): void {
    if (this.battIds === null) return;
    if (w.k32.GetSystemPowerStatus(this.battBuf) === 0) return;
    const ac = this.battBuf[0]!;
    const pct = this.battBuf[2]!;
    const life = new DataView(this.battBuf.buffer, this.battBuf.byteOffset, 12).getUint32(4, true);
    if (pct <= 100) s.set(this.battIds[0], pct);
    if (ac <= 1) s.set(this.battIds[1], ac);
    if (life !== 0xffffffff && ac === 0) s.set(this.battIds[2], Math.floor(life / 60));
  }

  sensorList(_s: Sample): string {
    return "";
  }

  info(): string {
    let out = "os=windows\n";
    out += this.fs.info();
    out += `cpu=${this.cpuName}\ncores=${this.ncores}\nboot=${this.boot}\n`;
    const addrs = w.ipv4Addrs();
    for (const n of this.nets) {
      if (!n.seen) continue;
      out += `if.${n.name}=${n.kind}\n`;
      const a = addrs.get(n.index);
      if (a !== undefined) out += `addr.${n.name}=${a}\n`;
    }
    return out;
  }
}
