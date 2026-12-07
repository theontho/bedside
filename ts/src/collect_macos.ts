// macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses.
// Mirrors src/collect_macos.zig; FFI declarations are in darwin.ts.
import * as os from "node:os";
import * as d from "./darwin.ts";
import { toArrayBuffer } from "bun:ffi";
import { Fs } from "./fs.ts";
import { sig, agentKind } from "./parse.ts";
import type { Registry, Sample } from "./series.ts";
import * as sys from "./sys.ts";

const MAX_CORES = 64;
const MAX_NETS = 8;
const MAX_DISKS = 4;
const MAX_TEMPS = 16;
const IOR_EVERY_NS = 3900e6;

export interface Shared {
  dt_s: number;
  busy_us: number;
  pkg_w: number | null;
  gpu_w: (number | null)[];
}

export const profNs = new Array<number>(10).fill(0);
export const profNames = ["scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"];
function cpuNs(): number {
  const u = process.cpuUsage();
  return (u.user + u.system) * 1000;
}

interface Net {
  name: string;
  kind: string;
  index: number;
  rx: number;
  tx: number;
  rxt: number;
  txt: number;
  prev: [number, number] | null;
  seen: boolean;
}
interface Disk {
  obj: number;
  name: string;
  r: number;
  w: number;
  u: number;
  prev: [number, number, number] | null;
}
type TempKind = 0 | 1 | 2 | 3; // cpu gpu ssd batt
interface Temp {
  svc: d.Ref;
  kind: TempKind;
}

const u32max = 0xffffffff;

/** Name cut to 32 bytes on a UTF-8 boundary (Zig's Name buffer). */
function name32(s: string): string {
  return sys.utf8Prefix(s, 32);
}

export class Mac {
  shared: Shared = { dt_s: 0, busy_us: 0, pkg_w: null, gpu_w: new Array(8).fill(null) };
  host: number;
  page = 16384;
  ncores = 0;
  nE = 0;
  cpuName = "";
  fs = new Fs();
  smc: d.Smc | null = null;
  smcSys: [number, number] | null = null;
  smcDispKey = 0;
  smcDisp: [number, number] | null = null;
  agx = 0;
  prev: Uint32Array;
  havePrev = false;
  prevVm: { swapins: bigint; swapouts: bigint; pageins: bigint } | null = null;
  prevNs = 0;
  memTotal = 0n;
  nets: Net[] = [];
  disks: Disk[] = [];
  rtbuf = new Uint8Array(64 * 1024);
  lastScan = 0;
  sysFromSmc = false;
  lastSlow = 0;
  lastProcs = 0;
  ior: d.IOReport | null = null;
  iorSub = 0n;
  iorChans = 0n;
  iorSubbed = 0n;
  iorPrev = 0n;
  iorPrevNs = 0;
  powerLast: (number | null)[] = [null, null, null, null, null];
  powerIds: number[];
  hid: d.Hid | null = null;
  hidClient = 0n;
  hidServices = 0n;
  temps: Temp[] = [];
  tempLast: (number | null)[] = [null, null, null, null];
  batt = 0;
  thermalToken: number | null = null;
  k: Record<string, d.Ref>;
  id: Record<string, number>;
  ag: number[];
  t: number[];
  coreIds: number[] = [];
  // reusable FFI buffers
  private cnt = new Uint32Array(1);
  private ncpu = new Uint32Array(1);
  private infoPtr = new BigUint64Array(1);
  private vm = new BigUint64Array(19); // 152 bytes
  private vmCnt = new Uint32Array(1);
  private xsw = new BigUint64Array(4);
  private la = new Float64Array(3);
  private st = new BigUint64Array(1);
  private pids = new Int32Array(8192);
  private pname = Buffer.alloc(64);
  private ifname = Buffer.alloc(32);
  private mib = new Int32Array([4, 17, 0, 0, 6, 0]);
  private rtlen = new BigUint64Array(1);

  constructor(public reg: Registry) {
    this.host = d.libc.mach_host_self();
    const ks: Record<string, string> = {
      stats: "Statistics",
      bytes_r: "Bytes (Read)",
      bytes_w: "Bytes (Write)",
      time_r: "Total Time (Read)",
      time_w: "Total Time (Write)",
      bsd: "BSD Name",
      telemetry: "PowerTelemetryData",
      sys_load: "SystemLoad",
      cur_cap: "CurrentCapacity",
      max_cap: "MaxCapacity",
      ext: "ExternalConnected",
      channels: "IOReportChannels",
      product: "Product",
      proto_chars: "Protocol Characteristics",
      phys_ic: "Physical Interconnect",
      perf: "PerformanceStatistics",
      gin: "In use system memory",
      galloc: "Alloc system memory",
    };
    this.k = {};
    for (const [k, v] of Object.entries(ks)) this.k[k] = d.cfstr(v);
    this.page = d.sysctlU64("hw.pagesize") ?? 16384;
    this.memTotal = BigInt(d.sysctlU64("hw.memsize") ?? 0);
    this.ncores = Math.min(d.sysctlU32("hw.ncpu") ?? 1, MAX_CORES);
    if ((d.sysctlU32("hw.nperflevels") ?? 1) > 1) this.nE = d.sysctlU32("hw.perflevel1.logicalcpu") ?? 0;
    this.cpuName = name32(d.sysctlStr("machdep.cpu.brand_string") ?? "Mac");
    this.prev = new Uint32Array(MAX_CORES * 4);
    const a = (n: string, s: number) => reg.add(n, s);
    this.id = {
      cpu: a("cpu", 10),
      usr: a("cpu.usr", 1),
      sys: a("cpu.sys", 1),
      nice: a("cpu.nice", 1),
      cpu_e: a("cpu.e", 1),
      cpu_p: a("cpu.p", 1),
      load1: a("load1", 100),
      load5: a("load5", 100),
      load15: a("load15", 100),
      mtotal: a("mem.total", 1),
      mavail: a("mem.avail", 1),
      mused: a("mem.used", 1),
      mcache: a("mem.cache", 1),
      mapp: a("mem.app", 1),
      mwired: a("mem.wired", 1),
      mcomp: a("mem.comp", 1),
      mfree: a("mem.free", 1),
      swtotal: a("swap.total", 1),
      swused: a("swap.used", 1),
      swin: a("swap.in", 1),
      swout: a("swap.out", 1),
      majflt: a("majflt", 1),
      procs: a("procs", 1),
    };
    this.ag = [a("ag.claude", 1), a("ag.codex", 1), a("ag.node", 1)];
    Object.assign(this.id, {
      p_cpu: a("p.cpu", 10),
      p_gpu: a("p.gpu", 10),
      p_ane: a("p.ane", 10),
      p_dram: a("p.dram", 10),
      p_sys: a("p.sys", 10),
      p_disp: a("p.display", 10),
      gmem: a("m0.mem", 1),
      gmemt: a("m0.memt", 1),
      gpu_u: a("m0.u", 1),
    });
    this.t = [a("t.cpu", 1), a("m0.t", 1), a("t.ssd", 1), a("t.batt", 1)];
    Object.assign(this.id, { batt: a("batt", 1), ac: a("ac", 1), thermal: a("thermal", 1) });
    for (let i = 0; i < this.ncores; i++) this.coreIds.push(reg.add(`c.${i}`, 1));
    const id = this.id;
    this.powerIds = [id.p_cpu!, id.p_gpu!, id.p_ane!, id.p_dram!, id.gpu_u!];
    this.initIOReport();
    this.initTemps();
    this.batt = d.IOK.IOServiceGetMatchingService(0, d.IOK.IOServiceMatching(d.cz("AppleSmartBattery")));
    this.initSmc();
    this.agx = d.IOK.IOServiceGetMatchingService(0, d.IOK.IOServiceMatching(d.cz("AGXAccelerator")));
    const tok = new Int32Array(1);
    if (d.libc.notify_register_check(d.cz("com.apple.system.thermalpressurelevel"), tok) === 0) this.thermalToken = tok[0]!;
    this.scan();
    this.lastScan = sys.monoNs();
  }

  close(): void {
    for (const dk of this.disks) d.IOK.IOObjectRelease(dk.obj);
    if (this.batt) d.IOK.IOObjectRelease(this.batt);
    if (this.agx) d.IOK.IOObjectRelease(this.agx);
    this.smc?.close();
    for (const r of [this.iorPrev, this.iorSub, this.iorChans, this.iorSubbed, this.hidServices, this.hidClient]) if (r !== 0n) d.CF.CFRelease(r);
    if (this.thermalToken !== null) d.libc.notify_cancel(this.thermalToken);
    for (const v of Object.values(this.k)) d.CF.CFRelease(v);
  }

  // ------------------------------------------------------------ setup

  private initIOReport(): void {
    const r = d.loadIOReport();
    if (!r) return;
    const CF = d.CF;
    let chans = 0n;
    for (const [g0s, g1s] of [
      ["Energy Model", null],
      ["GPU Stats", "GPU Performance States"],
    ] as [string, string | null][]) {
      const g0 = d.cfstr(g0s);
      const g1 = g1s ? d.cfstr(g1s) : 0n;
      const ch = r.IOReportCopyChannelsInGroup(g0, g1, 0n, 0n, 0n);
      CF.CFRelease(g0);
      if (g1) CF.CFRelease(g1);
      if (ch === 0n) continue;
      if (chans === 0n) chans = CF.CFDictionaryCreateMutableCopy(0n, CF.CFDictionaryGetCount(ch), ch);
      else r.IOReportMergeChannels(chans, ch, 0n);
      CF.CFRelease(ch);
    }
    if (chans === 0n) return;
    const all = chans;
    const ch = CF.CFDictionaryCreateMutableCopy(0n, 0, all);
    if (ch === 0n) {
      CF.CFRelease(all);
      return;
    }
    let ok = false;
    try {
      const arr = CF.CFDictionaryGetValue(all, this.k.channels!);
      if (arr !== 0n) {
        const keep = CF.CFArrayCreateMutable(0n, 0, d.kCFTypeArrayCallBacks);
        if (keep === 0n) return;
        const n = Number(CF.CFArrayGetCount(arr));
        for (let i = 0; i < n; i++) {
          const it = CF.CFArrayGetValueAtIndex(arr, i);
          if (it === 0n) continue;
          if (wantChannel(d.cfToStr(r.IOReportChannelGetChannelName(it), 64))) CF.CFArrayAppendValue(keep, it);
        }
        CF.CFDictionarySetValue(ch, this.k.channels!, keep);
        CF.CFRelease(keep);
      }
      const subbed = new BigUint64Array(1);
      const sub = r.IOReportCreateSubscription(0n, ch, subbed, 0n, 0n);
      if (sub === 0n) {
        if (subbed[0]) CF.CFRelease(subbed[0]);
        return;
      }
      ok = true;
      this.ior = r;
      this.iorSub = sub;
      this.iorChans = ch;
      this.iorSubbed = subbed[0]!;
    } finally {
      CF.CFRelease(all);
      if (!ok) CF.CFRelease(ch);
    }
  }

  private initTemps(): void {
    const h = d.loadHid();
    if (!h) return;
    const CF = d.CF;
    const cl = h.IOHIDEventSystemClientCreate(0n);
    if (cl === 0n) return;
    let ok = false;
    try {
      const match = CF.CFDictionaryCreateMutable(0n, 0, d.kCFTypeDictionaryKeyCallBacks, d.kCFTypeDictionaryValueCallBacks);
      if (match === 0n) return;
      const np = CF.CFNumberCreate(0n, d.kCFNumberSInt32Type, new Int32Array([0xff00]));
      const nu = CF.CFNumberCreate(0n, d.kCFNumberSInt32Type, new Int32Array([5]));
      const kp = d.cfstr("PrimaryUsagePage");
      const ku = d.cfstr("PrimaryUsage");
      CF.CFDictionarySetValue(match, kp, np);
      CF.CFDictionarySetValue(match, ku, nu);
      h.IOHIDEventSystemClientSetMatching(cl, match);
      for (const x of [kp, ku, np, nu, match]) CF.CFRelease(x);
      const svcs = h.IOHIDEventSystemClientCopyServices(cl);
      if (svcs === 0n) return;
      ok = true;
      this.hid = h;
      this.hidClient = cl;
      this.hidServices = svcs;
      const per = [0, 0, 0, 0];
      const n = Number(CF.CFArrayGetCount(svcs));
      for (let i = 0; i < n; i++) {
        const s = CF.CFArrayGetValueAtIndex(svcs, i);
        if (s === 0n) continue;
        const p = h.IOHIDServiceClientCopyProperty(s, this.k.product!);
        if (p === 0n) continue;
        const name = d.cfToStr(p, 96);
        CF.CFRelease(p);
        const kind = classifyTemp(name);
        if (kind === null) continue;
        const cap = kind === 0 ? 6 : kind === 1 ? 4 : 1;
        if (per[kind]! >= cap || this.temps.length === MAX_TEMPS) continue;
        per[kind]!++;
        this.temps.push({ svc: s, kind });
      }
    } finally {
      if (!ok) CF.CFRelease(cl);
    }
  }

  private scan(): void {
    this.scanNets();
    if (this.disks.length === 0) this.scanDisks();
  }

  private scanNets(): void {
    const wifi: string[] = [];
    const ether: string[] = [];
    const sc = d.loadSCCached();
    if (sc) {
      const all = sc.SCNetworkInterfaceCopyAll();
      if (all !== 0n) {
        const n = Number(d.CF.CFArrayGetCount(all));
        for (let i = 0; i < n; i++) {
          const ifc = d.CF.CFArrayGetValueAtIndex(all, i);
          if (ifc === 0n) continue;
          const bsd = d.cfToStr(sc.SCNetworkInterfaceGetBSDName(ifc), 32);
          const ty = d.cfToStr(sc.SCNetworkInterfaceGetInterfaceType(ifc), 32);
          if (bsd.length === 0) continue;
          if (ty === "IEEE80211" && wifi.length < 8) wifi.push(name32(bsd));
          else if (ty === "Ethernet" && ether.length < 8) ether.push(name32(bsd));
        }
        d.CF.CFRelease(all);
      }
    }
    // Tailscale: utun with an IPv4 address in 100.64.0.0/10 (last one wins)
    let tsName = "";
    const ifs = os.networkInterfaces();
    for (const nm of Object.keys(ifs)) {
      for (const a of ifs[nm] ?? []) {
        if (a.family !== "IPv4") continue;
        const p = a.address.split(".").map(Number);
        if (nm.startsWith("utun") && p[0] === 100 && ((p[1] ?? 0) & 0xc0) === 64) tsName = name32(nm);
      }
    }
    for (const n of this.nets) n.seen = false;
    for (const e of this.rtIter()) {
      const pn = d.libc.if_indextoname(e.index, this.ifname);
      if (!pn) continue;
      const z = this.ifname.indexOf(0);
      const name = this.ifname.toString("utf8", 0, z < 0 ? 32 : z);
      let kind: string | null = null;
      if (tsName.length > 0 && name === tsName) kind = "tailscale";
      else if (wifi.includes(name)) kind = "wifi";
      else if (ether.includes(name)) kind = "ether";
      if (kind === null) continue;
      if ((e.flags & 1) === 0 || (e.ibytes === 0n && e.obytes === 0n)) continue;
      const found = this.nets.find((n) => n.name === name);
      if (found) {
        found.seen = true;
        found.index = e.index;
        continue;
      }
      if (this.nets.length === MAX_NETS) continue;
      const nm = name32(name);
      this.nets.push({
        name: nm,
        kind,
        index: e.index,
        seen: true,
        prev: null,
        rx: this.reg.add(`n.${name}.rx`, 1),
        tx: this.reg.add(`n.${name}.tx`, 1),
        rxt: this.reg.add(`n.${name}.rxtot`, 1),
        txt: this.reg.add(`n.${name}.txtot`, 1),
      });
    }
  }

  private scanDisks(): void {
    const iter = new Uint32Array(1);
    if (d.IOK.IOServiceGetMatchingServices(0, d.IOK.IOServiceMatching(d.cz("IOBlockStorageDriver")), iter) !== 0) return;
    const child = new Uint32Array(1);
    const plane = d.cz("IOService");
    for (;;) {
      const obj = d.IOK.IOIteratorNext(iter[0]!);
      if (obj === 0) break;
      let nm = "";
      if (d.IOK.IORegistryEntryGetChildEntry(obj, plane, child) === 0) {
        const p = d.IOK.IORegistryEntryCreateCFProperty(child[0]!, this.k.bsd!, 0n, 0);
        if (p !== 0n) {
          nm = d.cfToStr(p, 32);
          d.CF.CFRelease(p);
        }
        d.IOK.IOObjectRelease(child[0]!);
      }
      if (nm.length === 0 || this.disks.length === MAX_DISKS || this.isVirtual(obj) || !this.diskHasIo(obj)) {
        d.IOK.IOObjectRelease(obj);
        continue;
      }
      this.disks.push({ obj, name: nm, prev: null, r: this.reg.add(`d.${nm}.r`, 1), w: this.reg.add(`d.${nm}.w`, 1), u: this.reg.add(`d.${nm}.u`, 1) });
    }
    d.IOK.IOObjectRelease(iter[0]!);
  }

  private *rtIter(): Generator<{ index: number; flags: number; ibytes: bigint; obytes: bigint }> {
    this.rtlen[0] = 0n;
    if (d.libc.sysctl(this.mib, 6, null, this.rtlen, null, 0) === 0 && Number(this.rtlen[0]!) > this.rtbuf.length) {
      const need = Number(this.rtlen[0]!);
      this.rtbuf = new Uint8Array(need + Math.floor(need / 4));
    }
    this.rtlen[0] = BigInt(this.rtbuf.length);
    if (d.libc.sysctl(this.mib, 6, this.rtbuf, this.rtlen, null, 0) !== 0) return;
    const len = Number(this.rtlen[0]!);
    const b = this.rtbuf;
    const dv = new DataView(b.buffer, b.byteOffset, len);
    let pos = 0;
    while (pos + 4 <= len) {
      const mlen = dv.getUint16(pos, true);
      if (mlen < 4 || mlen > len - pos) return;
      const at = pos;
      pos += mlen;
      if (b[at + 3] !== 0x12 || mlen < 32 + 80) continue;
      yield {
        flags: dv.getUint32(at + 8, true),
        index: dv.getUint16(at + 12, true),
        ibytes: dv.getBigUint64(at + 32 + 64, true),
        obytes: dv.getBigUint64(at + 32 + 72, true),
      };
    }
  }

  private isVirtual(obj: number): boolean {
    const pc = d.IOK.IORegistryEntrySearchCFProperty(obj, d.cz("IOService"), this.k.proto_chars!, 0n, 3);
    if (pc === 0n) return false;
    try {
      if (!d.isDict(pc)) return false;
      return d.cfToStr(d.CF.CFDictionaryGetValue(pc, this.k.phys_ic!), 64) === "Virtual Interface";
    } finally {
      d.CF.CFRelease(pc);
    }
  }

  private diskHasIo(obj: number): boolean {
    const st = this.diskStats(obj);
    return st !== null && st[0] + st[1] > 0;
  }

  private diskStats(obj: number): [number, number, number] | null {
    const p = d.IOK.IORegistryEntryCreateCFProperty(obj, this.k.stats!, 0n, 0);
    if (p === 0n) return null;
    try {
      if (!d.isDict(p)) return null;
      const g = (k: string) => Math.max(d.dictI64(p, this.k[k]!) ?? 0, 0);
      return [g("bytes_r"), g("bytes_w"), g("time_r") + g("time_w")];
    } finally {
      d.CF.CFRelease(p);
    }
  }

  // ------------------------------------------------------------ sampling

  sample(s: Sample): void {
    const nowNs = sys.monoNs();
    const dt = this.prevNs > 0 ? (nowNs - this.prevNs) / 1e9 : 0;
    this.prevNs = nowNs;
    this.shared = { dt_s: dt, busy_us: 0, pkg_w: null, gpu_w: new Array(8).fill(null) };
    const prof = profOn;
    let pt = prof ? cpuNs() : 0;
    const mark = (slot: number) => {
      if (!prof) return;
      const n = cpuNs();
      profNs[slot]! += n - pt;
      pt = n;
    };
    if (nowNs - this.lastScan > 60e9) {
      this.lastScan = nowNs;
      try {
        this.scan();
      } catch {}
    }
    mark(0);
    this.sampleCpu(s);
    if (d.libc.getloadavg(this.la, 3) === 3) {
      s.setF(this.id.load1!, 100, this.la[0]!);
      s.setF(this.id.load5!, 100, this.la[1]!);
      s.setF(this.id.load15!, 100, this.la[2]!);
    }
    mark(1);
    this.sampleMem(s, dt);
    mark(2);
    this.sampleNet(s, dt);
    mark(3);
    this.sampleDisk(s, dt);
    this.fs.sample(this.reg, s, nowNs);
    mark(4);
    if (this.iorPrevNs === 0 || nowNs - this.iorPrevNs >= IOR_EVERY_NS) this.samplePower(nowNs);
    this.powerLast.forEach((v, i) => {
      if (v !== null) s.setF(this.powerIds[i]!, i === 4 ? 1 : 10, v);
    });
    this.shared.pkg_w = this.powerLast[0]!;
    this.shared.gpu_w[0] = this.powerLast[1]!;
    mark(5);
    this.sampleSmc(s);
    this.sampleBattery(s);
    this.sampleGpuMem(s);
    mark(6);
    if (nowNs - this.lastSlow >= 10e9 || this.lastSlow === 0) {
      this.lastSlow = nowNs;
      this.readTemps();
    }
    this.tempLast.forEach((t, i) => {
      if (t !== null) s.set(this.t[i]!, Math.round(t));
    });
    mark(7);
    if (this.thermalToken !== null) {
      if (d.libc.notify_get_state(this.thermalToken, this.st) === 0) s.set(this.id.thermal!, Number(this.st[0]! > 100n ? 100n : this.st[0]!));
    }
    mark(8);
    if (nowNs - this.lastProcs >= 30e9 || this.lastProcs === 0) {
      this.lastProcs = nowNs;
      this.scanProcs(s);
    }
    mark(9);
  }

  private sampleCpu(s: Sample): void {
    if (d.libc.host_processor_info(this.host, 2, this.ncpu, this.infoPtr, this.cnt) !== 0) return;
    const addr = Number(this.infoPtr[0]!);
    if (addr === 0) return;
    const cnt = this.cnt[0]!;
    const arr = new Uint32Array(toArrayBuffer(addr as never, 0, cnt * 4).slice(0));
    d.libc.vm_deallocate(d.libc.mach_task_self(), addr, cnt * 4);
    const n = Math.min(this.ncpu[0]!, this.ncores);
    if (this.havePrev) {
      const tot = [0, 0, 0, 0];
      const grp = [
        [0, 0],
        [0, 0],
      ];
      for (let i = 0; i < n; i++) {
        const dl = [0, 0, 0, 0];
        let all = 0;
        for (let k = 0; k < 4; k++) {
          dl[k] = (arr[i * 4 + k]! - this.prev[i * 4 + k]!) >>> 0;
          tot[k]! += dl[k]!;
          all += dl[k]!;
        }
        if (all === 0) continue;
        const busy = all - dl[2]!;
        s.setF(this.coreIds[i]!, 1, (100 * busy) / all);
        const g = i < this.nE ? 0 : 1;
        grp[g]![0]! += busy;
        grp[g]![1]! += all;
      }
      const all = tot[0]! + tot[1]! + tot[2]! + tot[3]!;
      if (all > 0) {
        const f = 100 / all;
        s.setF(this.id.cpu!, 10, (all - tot[2]!) * f);
        s.setF(this.id.usr!, 1, tot[0]! * f);
        s.setF(this.id.sys!, 1, tot[1]! * f);
        s.setF(this.id.nice!, 1, tot[3]! * f);
        this.shared.busy_us = (all - tot[2]!) * 10000;
      }
      if (this.nE > 0 && grp[0]![1]! > 0) s.setF(this.id.cpu_e!, 1, (100 * grp[0]![0]!) / grp[0]![1]!);
      if (this.nE > 0 && grp[1]![1]! > 0) s.setF(this.id.cpu_p!, 1, (100 * grp[1]![0]!) / grp[1]![1]!);
    }
    this.prev.set(arr.subarray(0, n * 4));
    this.havePrev = true;
  }

  private sampleMem(s: Sample, dt: number): void {
    this.vmCnt[0] = 38;
    if (d.libc.host_statistics64(this.host, 4, this.vm, this.vmCnt) === 0) {
      const dv = new DataView(this.vm.buffer);
      const u32 = (o: number) => BigInt(dv.getUint32(o, true));
      const u64 = (o: number) => dv.getBigUint64(o, true);
      const pg = BigInt(this.page);
      const internal = u32(140),
        purgeable = u32(88),
        wire = u32(12),
        comp = u32(128),
        external = u32(136),
        free = u32(0),
        spec = u32(92);
      const app = (internal > purgeable ? internal - purgeable : 0n) * pg;
      const wired = wire * pg;
      const compressed = comp * pg;
      const used = app + wired + compressed;
      const cache = (external + purgeable) * pg;
      const mib = (x: bigint) => Number(x >> 20n);
      s.set(this.id.mtotal!, mib(this.memTotal));
      s.set(this.id.mused!, mib(used));
      s.set(this.id.mavail!, mib(this.memTotal > used ? this.memTotal - used : 0n));
      s.set(this.id.mcache!, mib(cache));
      s.set(this.id.mapp!, mib(app));
      s.set(this.id.mwired!, mib(wired));
      s.set(this.id.mcomp!, mib(compressed));
      s.set(this.id.mfree!, mib((free + spec) * pg));
      const cur = { pageins: u64(32), swapins: u64(112), swapouts: u64(120) };
      const p = this.prevVm;
      if (p && dt > 0) {
        const dd = (a: bigint, b: bigint) => Number(a > b ? a - b : 0n);
        s.setF(this.id.swin!, 1, sig(dd(cur.swapins, p.swapins) / dt, 2));
        s.setF(this.id.swout!, 1, sig(dd(cur.swapouts, p.swapouts) / dt, 2));
        s.setF(this.id.majflt!, 1, sig(dd(cur.pageins, p.pageins) / dt, 2));
      }
      this.prevVm = cur;
    }
    if (d.sysctlRaw("vm.swapusage", new Uint8Array(this.xsw.buffer)) !== null) {
      s.set(this.id.swtotal!, Number(this.xsw[0]! >> 20n));
      s.set(this.id.swused!, Number(this.xsw[2]! >> 20n));
    }
  }

  private sampleNet(s: Sample, dt: number): void {
    if (this.nets.length === 0) return;
    for (const e of this.rtIter()) {
      for (const n of this.nets) {
        if (n.index !== e.index || !n.seen) continue;
        const ib = Number(e.ibytes),
          ob = Number(e.obytes);
        const p = n.prev;
        if (p && dt > 0 && ib >= p[0] && ob >= p[1]) {
          s.setF(n.rx, 1, sig((ib - p[0]) / 1024 / dt, 2));
          s.setF(n.tx, 1, sig((ob - p[1]) / 1024 / dt, 2));
        }
        n.prev = [ib, ob];
        s.set(n.rxt, Number(e.ibytes >> 20n));
        s.set(n.txt, Number(e.obytes >> 20n));
      }
    }
  }

  private sampleDisk(s: Sample, dt: number): void {
    for (const dk of this.disks) {
      const cur = this.diskStats(dk.obj);
      if (!cur) continue;
      const p = dk.prev;
      if (p && dt > 0) {
        const dd = (a: number, b: number) => (a > b ? a - b : 0);
        s.setF(dk.r, 1, sig(dd(cur[0], p[0]) / 1024 / dt, 2));
        s.setF(dk.w, 1, sig(dd(cur[1], p[1]) / 1024 / dt, 2));
        s.setF(dk.u, 1, Math.min(100, dd(cur[2], p[2]) / 1e7 / dt));
      }
      dk.prev = cur;
    }
  }

  private samplePower(nowNs: number): void {
    const r = this.ior;
    if (!r) return;
    const CF = d.CF;
    const cur = r.IOReportCreateSamples(this.iorSub, this.iorChans, 0n);
    if (cur === 0n) return;
    const prev = this.iorPrev;
    const prevNs = this.iorPrevNs;
    this.iorPrev = cur;
    this.iorPrevNs = nowNs;
    if (prev === 0n) return;
    try {
      const dt = (nowNs - prevNs) / 1e9;
      if (dt <= 0) return;
      const delta = r.IOReportCreateSamplesDelta(prev, cur, 0n);
      if (delta === 0n) return;
      try {
        const arr = CF.CFDictionaryGetValue(delta, this.k.channels!);
        if (arr === 0n) return;
        let cpuJ = 0,
          gpuJ = 0,
          aneJ = 0,
          dramJ = 0,
          gpuBusy = 0,
          gpuAll = 0,
          gpu0J = 0;
        let haveGpuEnergy = false;
        const n = Number(CF.CFArrayGetCount(arr));
        for (let i = 0; i < n; i++) {
          const it = CF.CFArrayGetValueAtIndex(arr, i);
          if (it === 0n) continue;
          const grp = d.cfToStr(r.IOReportChannelGetGroup(it), 32);
          const name = d.cfToStr(r.IOReportChannelGetChannelName(it), 64);
          if (grp === "Energy Model") {
            if (name.includes("DTL")) continue;
            const unit = d.cfToStr(r.IOReportChannelGetUnitLabel(it), 8);
            const j = energyJ(Number(r.IOReportSimpleGetIntegerValue(it, 0)), unit);
            if (name === "CPU Energy") cpuJ += j;
            else if (name === "GPU Energy") {
              gpuJ += j;
              haveGpuEnergy = true;
            } else if (name.startsWith("GPU") && !name.startsWith("GPU SRAM")) gpu0J += j;
            else if (name.startsWith("ANE")) aneJ += j;
            else if (name.startsWith("DRAM")) dramJ += j;
          } else if (grp === "GPU Stats" && name === "GPUPH") {
            const sc = r.IOReportStateGetCount(it);
            for (let k = 0; k < sc; k++) {
              const res = Number(r.IOReportStateGetResidency(it, k));
              const st = d.cfToStr(r.IOReportStateGetNameForIndex(it, k), 32);
              gpuAll += res;
              if (st !== "OFF" && st !== "IDLE" && st !== "DOWN") gpuBusy += res;
            }
          }
        }
        if (!haveGpuEnergy) gpuJ = gpu0J;
        this.powerLast = [cpuJ / dt, gpuJ / dt, aneJ / dt, dramJ / dt, gpuAll > 0 ? (100 * gpuBusy) / gpuAll : null];
      } finally {
        CF.CFRelease(delta);
      }
    } finally {
      CF.CFRelease(prev);
    }
  }

  private initSmc(): void {
    const sm = d.Smc.open();
    if (!sm) return;
    this.smcSys = sm.keyInfo(d.fourcc("PSTR"));
    for (const k of ["PDBR", "PBwo"]) {
      const inf = sm.keyInfo(d.fourcc(k));
      if (inf) {
        this.smcDispKey = d.fourcc(k);
        this.smcDisp = inf;
        break;
      }
    }
    if (this.smcSys === null && this.smcDisp === null) {
      sm.close();
      return;
    }
    this.smc = sm;
  }

  private sampleSmc(s: Sample): void {
    this.sysFromSmc = false;
    const sm = this.smc;
    if (!sm) return;
    if (this.smcSys) {
      const w = sm.readFloat(d.fourcc("PSTR"), this.smcSys);
      if (w !== null && w > 0) {
        s.setF(this.id.p_sys!, 10, w);
        this.sysFromSmc = true;
      }
    }
    if (this.smcDisp) {
      const w = sm.readFloat(this.smcDispKey, this.smcDisp);
      if (w !== null && w >= 0) s.setF(this.id.p_disp!, 10, w);
    }
  }

  private sampleGpuMem(s: Sample): void {
    if (this.agx === 0) return;
    const ps = d.IOK.IORegistryEntryCreateCFProperty(this.agx, this.k.perf!, 0n, 0);
    if (ps === 0n) return;
    try {
      if (!d.isDict(ps)) return;
      const used = d.dictI64(ps, this.k.gin!);
      const alloc = d.dictI64(ps, this.k.galloc!);
      if (used === null || alloc === null || used < 0 || alloc <= 0) return;
      s.set(this.id.gmem!, Math.floor(used / 1048576));
      s.set(this.id.gmemt!, Math.floor(alloc / 1048576));
    } finally {
      d.CF.CFRelease(ps);
    }
  }

  private sampleBattery(s: Sample): void {
    if (this.batt === 0) return;
    const t = d.IOK.IORegistryEntryCreateCFProperty(this.batt, this.k.telemetry!, 0n, 0);
    if (t !== 0n) {
      if (d.isDict(t) && !this.sysFromSmc) {
        const mw = d.dictI64(t, this.k.sys_load!);
        if (mw !== null && mw > 0) s.setF(this.id.p_sys!, 10, mw / 1000);
      }
      d.CF.CFRelease(t);
    }
    const cur = this.prop(this.k.cur_cap!);
    const max = this.prop(this.k.max_cap!);
    if (cur !== null && max !== null && max > 0) s.setF(this.id.batt!, 1, (100 * cur) / max);
    const e = this.prop(this.k.ext!);
    if (e !== null) s.set(this.id.ac!, e);
  }

  private prop(key: d.Ref): number | null {
    const p = d.IOK.IORegistryEntryCreateCFProperty(this.batt, key, 0n, 0);
    if (p === 0n) return null;
    const v = d.cfToI64(p);
    d.CF.CFRelease(p);
    return v;
  }

  private readTemps(): void {
    const h = this.hid;
    if (!h) return;
    const sum = [0, 0, 0, 0],
      max = [-1000, -1000, -1000, -1000],
      cnt = [0, 0, 0, 0];
    for (const t of this.temps) {
      const ev = h.IOHIDServiceClientCopyEvent(t.svc, 15, 0, 0);
      if (ev === 0n) continue;
      const v = h.IOHIDEventGetFloatValue(ev, 15 << 16);
      d.CF.CFRelease(ev);
      if (v <= 0 || v > 150) continue;
      sum[t.kind]! += v;
      cnt[t.kind]!++;
      max[t.kind] = Math.max(max[t.kind]!, v);
    }
    for (let k = 0; k < 4; k++) this.tempLast[k] = cnt[k] === 0 ? null : k === 0 ? max[k]! : sum[k]! / cnt[k]!;
  }

  private scanProcs(s: Sample): void {
    const n = d.libc.proc_listallpids(this.pids, this.pids.byteLength);
    if (n <= 0) return;
    const ag = [0, 0, 0];
    for (let i = 0; i < n && i < this.pids.length; i++) {
      const k = d.libc.proc_name(this.pids[i]!, this.pname, 64);
      if (k <= 0) continue;
      const a = agentKind(this.pname.toString("utf8", 0, k));
      if (a !== null) ag[a]!++;
    }
    s.set(this.id.procs!, n);
    for (let k = 0; k < 3; k++) s.set(this.ag[k]!, ag[k]!);
  }

  info(): string {
    let out = "os=macos\n";
    out += this.fs.info();
    out += `cpu=${this.cpuName}\ncores=${this.ncores}\n`;
    if (this.nE > 0) out += `cores.e=${this.nE}\n`;
    const bt = new BigInt64Array(2);
    if (d.sysctlRaw("kern.boottime", new Uint8Array(bt.buffer)) !== null && bt[0]! > 0n) out += `boot=${bt[0]}\n`;
    if (this.ior) out += `gpu.m0=${this.cpuName} GPU\n`;
    for (const n of this.nets) {
      out += `if.${n.name}=${n.kind}\n`;
      const a = sys.ipv4Of(n.name);
      if (a !== null) out += `addr.${n.name}=${a}\n`;
    }
    if (!this.ior) out += "note.power=IOReport unavailable\n";
    return out;
  }
}

export let profOn = false;
export function setProfile(v: boolean): void {
  profOn = v;
}

function wantChannel(name: string): boolean {
  if (name.includes("DTL")) return false;
  return name === "CPU Energy" || name === "GPU Energy" || name === "GPUPH" || name.startsWith("ANE") || name.startsWith("DRAM") || name === "GPU0";
}

function energyJ(v: number, unit: string): number {
  if (unit === "mJ") return v / 1e3;
  if (unit === "uJ") return v / 1e6;
  if (unit === "nJ") return v / 1e9;
  return v / 1e3;
}

export function classifyTemp(name: string): TempKind | null {
  if (name.startsWith("PMU tdie") || name.includes("ACC MTR Temp")) return 0;
  if (name.startsWith("GPU MTR Temp")) return 1;
  if (name.startsWith("PMU TP") && name.length > 6 && name.endsWith("g")) return 1;
  if (name.startsWith("NAND")) return 2;
  if (name === "gas gauge battery") return 3;
  return null;
}

void u32max;
