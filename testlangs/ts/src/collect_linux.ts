// Linux sampler: /proc and /sys through file descriptors kept open and
// re-read with pread, NVML through dlopen, RAPL through the vitals-rapl
// helper. No process is spawned per sample. Mirrors testlangs/zig/src/collect_linux.zig.
import { spawn, type ChildProcess } from "node:child_process";
import * as nfs from "node:fs";
import { Fs } from "./fs.ts";
import { libc, pollIn } from "./libc_linux.ts";
import { MAX_DEVS, Nvml } from "./nvml.ts";
import * as parse from "./parse.ts";
import * as sensors from "./sensors.ts";
import { MISSING, type Registry, type Sample } from "./series.ts";
import * as sys from "./sys.ts";
import type { Shared } from "./collect.ts";

export const MAX_CORES = 256;
const MAX_ITEMS = 32;
const RESCAN_NS = 60e9;
const SLOW_NS = 30e9;
const MEDIUM_NS = 5e9;
const MAX_CORETEMPS = 128;
const USER_HZ = 100;
const NAME_MAX = 255;

export const profNs = new Array<number>(12).fill(0);
export const profNames = ["temps", "rapl", "nvml", "amd", "fs+procs", "cpu", "psi", "mem", "disk+net"];
let profOn = false;
export function setProfile(v: boolean): void {
  profOn = v;
}

function fits(s: string): boolean {
  return Buffer.byteLength(s) <= NAME_MAX;
}
function nameSet(s: string): string {
  return sys.utf8Prefix(s, NAME_MAX);
}
const sat = (a: number, b: number) => (a > b ? a - b : 0);

interface DiskState {
  name: string;
  r: number;
  w: number;
  u: number;
  prev: [number, number, number] | null;
  seen: boolean;
}
interface NetState {
  name: string;
  kind: string;
  rx: number;
  tx: number;
  rxt: number;
  txt: number;
  prev: [number, number] | null;
  seen: boolean;
}
interface TempState {
  name: string;
  fd: number;
  id: number;
  last: number | null;
}
interface AmdState {
  dev: string;
  apu: boolean;
  busy: number;
  vram: number;
  gtt: number;
  power: number;
  metrics: number;
  temp: number;
  vram_total: bigint;
  gtt_total: bigint;
  ids: number[]; // u vram vramt gtt gttt pw cpu soc gfx t
}

// ------------------------------------------------------------------ RAPL

export class Rapl {
  mode: "none" | "direct" | "helper" = "none";
  fds = [-1, -1];
  max = [0, 0];
  child: ChildProcess | null = null;
  to = -1;
  from = -1;
  legacy = false;
  prev: (number | null)[] = [null, null];
  prevNs = 0;
  problem = "";
  private pending = "";

  static ZONE_E = ["/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj"];
  static ZONE_M = ["/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"];

  init(): void {
    if (!sys.exists(Rapl.ZONE_E[0]!)) {
      this.problem = "no RAPL powercap zone";
      return;
    }
    for (let i = 0; i < 2; i++) {
      const s = sys.readSmall(Rapl.ZONE_M[i]!);
      if (s !== null) this.max[i] = parse.parseU64(s) ?? 0;
    }
    const fd = sys.openRead(Rapl.ZONE_E[0]!);
    if (fd >= 0) {
      if (sys.preadAll(fd, new Uint8Array(32)) !== null) {
        this.fds[0] = fd;
        this.fds[1] = sys.openRead(Rapl.ZONE_E[1]!);
        this.mode = "direct";
        return;
      }
      sys.closeFd(fd);
    }
    this.spawnHelper();
  }

  private spawnHelper(): void {
    const paths: string[] = [];
    try {
      const exe = nfs.readlinkSync("/proc/self/exe");
      const slash = exe.lastIndexOf("/");
      if (slash >= 0) paths.push(`${exe.slice(0, slash)}/vitals-rapl`);
    } catch {}
    paths.push("/usr/local/bin/vitals-rapl");
    for (const p of paths) {
      try {
        nfs.accessSync(p, nfs.constants.X_OK);
      } catch {
        continue;
      }
      if (this.tryHelper(p)) return;
    }
    this.problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)";
  }

  private tryHelper(path: string): boolean {
    const pin = new Int32Array(2);
    const pout = new Int32Array(2);
    const O_CLOEXEC = 0o2000000;
    if (libc.pipe2(pin, O_CLOEXEC) !== 0) return false;
    if (libc.pipe2(pout, O_CLOEXEC) !== 0) {
      sys.closeFd(pin[0]!);
      sys.closeFd(pin[1]!);
      return false;
    }
    try {
      this.child = spawn(path, [], { stdio: [pin[0]!, pout[1]!, "ignore"], env: {} });
      this.child.on("error", () => {});
      this.child.unref();
    } catch {
      for (const fd of [pin[0]!, pin[1]!, pout[0]!, pout[1]!]) sys.closeFd(fd);
      return false;
    }
    sys.closeFd(pin[0]!);
    sys.closeFd(pout[1]!);
    this.to = pin[1]!;
    this.from = pout[0]!;
    const first = this.readLine();
    if (first === null || parse.parseU64(first) === null) {
      this.stopHelper();
      return false;
    }
    const resp = this.request();
    if (resp === null) {
      this.stopHelper();
      return false;
    }
    this.legacy = parse.fields(resp).length < 4;
    this.mode = "helper";
    return true;
  }

  private rbuf = Buffer.alloc(128);
  private readLine(): string | null {
    for (;;) {
      const nl = this.pending.indexOf("\n");
      if (nl >= 0) {
        const line = this.pending.slice(0, nl).replace(/^[ \r]+|[ \r]+$/g, "");
        this.pending = this.pending.slice(nl + 1);
        return line;
      }
      if (this.pending.length >= 128) return null;
      if (!pollIn(this.from, 500)) return null;
      let k = 0;
      try {
        k = nfs.readSync(this.from, this.rbuf, 0, this.rbuf.length, null);
      } catch {
        return null;
      }
      if (k <= 0) return null;
      this.pending += this.rbuf.toString("latin1", 0, k);
    }
  }

  private request(): string | null {
    try {
      nfs.writeSync(this.to, "z\n");
    } catch {
      return null;
    }
    return this.readLine();
  }

  private stopHelper(): void {
    sys.closeFd(this.to);
    sys.closeFd(this.from);
    this.to = -1;
    this.from = -1;
    if (this.child) {
      try {
        this.child.kill("SIGTERM");
      } catch {}
    }
    this.child = null;
    this.pending = "";
    this.mode = "none";
  }

  close(): void {
    if (this.mode === "helper") this.stopHelper();
    for (const fd of this.fds) sys.closeFd(fd);
  }

  private nbuf = new Uint8Array(32);
  private read(): (number | null)[] {
    const out: (number | null)[] = [null, null];
    if (this.mode === "direct") {
      for (let i = 0; i < 2; i++) {
        if (this.fds[i]! < 0) continue;
        const n = sys.preadAll(this.fds[i]!, this.nbuf);
        if (n === null) continue;
        out[i] = parse.parseU64(Buffer.from(this.nbuf.buffer, 0, n).toString("latin1").replace(/^[ \n]+|[ \n]+$/g, ""));
      }
    } else if (this.mode === "helper") {
      const resp = this.request();
      if (resp === null) {
        this.stopHelper();
        this.problem = "vitals-rapl helper stopped answering";
        return out;
      }
      const f = parse.fields(resp);
      out[0] = parse.parseU64(f[0] ?? "-");
      if (!this.legacy) {
        out[1] = parse.parseU64(f[1] ?? "-");
        if (this.max[0] === 0) this.max[0] = parse.parseU64(f[2] ?? "-") ?? 0;
        if (this.max[1] === 0) this.max[1] = parse.parseU64(f[3] ?? "-") ?? 0;
      }
    }
    return out;
  }

  watts(nowNs: number): (number | null)[] {
    const e = this.read();
    const out: (number | null)[] = [null, null];
    const dt = (nowNs - this.prevNs) / 1e9;
    for (let i = 0; i < 2; i++) {
      const cur = e[i];
      const p = this.prev[i];
      if (cur !== null && cur !== undefined && p !== null && p !== undefined && dt > 0.05) {
        out[i] = parse.wrapDelta(cur, p, this.max[i]!) / 1e6 / dt;
      }
      this.prev[i] = cur ?? null;
    }
    this.prevNs = nowNs;
    return out;
  }
}

// ------------------------------------------------------------------ Linux

/** A sample value in real units, or null. */
export function sval(reg: Registry, s: Sample, id: number | undefined): number | null {
  if (id === undefined || id >= reg.count()) return null;
  const v = s.get(id);
  if (v === MISSING) return null;
  return v / reg.get(id).scale;
}

export class Linux {
  shared: Shared = { dt_s: 0, busy_us: 0, pkg_w: null, gpu_w: new Array(MAX_DEVS).fill(null) };
  buf = Buffer.alloc(256 * 1024);
  coresPrev: parse.CpuTicks[] = [];
  coresCur: parse.CpuTicks[] = [];
  ncores = 0;
  totalPrev: parse.CpuTicks | null = null;
  forksPrev: number | null = null;
  prevNs = 0;
  fdStat: number;
  fdLoad: number;
  fdMem: number;
  fdVm: number;
  fdDisk: number;
  fdNet: number;
  fdPsi: number[];
  psiPrev: (number | null)[][] = [
    [null, null],
    [null, null],
    [null, null],
  ];
  vmPrev: parse.VmStat | null = null;
  fdArc: number;
  arcPrev: parse.Arc | null = null;
  zram: number[] = [];
  disks: DiskState[] = [];
  nets: NetState[] = [];
  temps: TempState[] = [];
  amd: AmdState[] = [];
  nv: Nvml | null = null;
  nvIds: number[][] = [];
  /** every hwmon reading: the sensors panel (on demand), t.board and fan.N */
  hw = new sensors.Hwmon();
  boardId: number | null = null;
  fanIds: number[] = [];
  fanItems: number[] = [];
  battId: number | null = null;
  nvSlow: (number | null)[][] = [];
  lastSlowDev = 0;
  nvPaged = 0;
  rapl = new Rapl();
  lastScan = 0;
  lastSlow = 0;
  fs = new Fs();
  cpuName = "";
  bootTime: number | null = null;
  freqFds: number[] = [];
  fdCpuinfo = -1;
  mhzLast: number | null = null;
  lastMedium = 0;
  ctFds: number[] = [];
  ctLast: (number | null)[] = [];
  ctOfCpu = new Int16Array(MAX_CORES).fill(-1);
  ctIds: number[] = new Array(MAX_CORES).fill(0);
  ctScanned = false;
  id: Record<string, number> = {};
  psiIds: number[] = [];
  agIds: number[] = [];
  coreIds: number[] = [];

  constructor(public reg: Registry) {
    this.fdStat = sys.openRead("/proc/stat");
    this.fdLoad = sys.openRead("/proc/loadavg");
    this.fdMem = sys.openRead("/proc/meminfo");
    this.fdVm = sys.openRead("/proc/vmstat");
    this.fdDisk = sys.openRead("/proc/diskstats");
    this.fdNet = sys.openRead("/proc/net/dev");
    this.fdPsi = [sys.openRead("/proc/pressure/cpu"), sys.openRead("/proc/pressure/memory"), sys.openRead("/proc/pressure/io")];
    this.fdArc = sys.openRead("/proc/spl/kstat/zfs/arcstats");
    this.registerFixed();
    this.readCpuName();
    this.openFreq();
    this.nv = Nvml.load();
    if (this.nv) {
      this.nv.read(0, true);
      this.nvPaged = Nvml.pageOutInitMemory();
      const names = ["u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps"];
      const scales = [1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1];
      for (let i = 0; i < this.nv.n; i++) {
        this.nvIds.push(names.map((n, k) => reg.add(`g${i}.${n}`, scales[k]!)));
        this.nvSlow.push([null, null, null]);
      }
    }
    this.rapl.init();
    if (this.rapl.mode !== "none") {
      this.id.pkg = reg.add("p.pkg", 10);
      this.id.core = reg.add("p.core", 10);
    }
    this.rescan();
    this.lastScan = sys.monoNs();
  }

  close(): void {
    this.rapl.close();
    this.hw.close();
  }

  private registerFixed(): void {
    const r = this.reg;
    const a = (n: string, s: number) => r.add(n, s);
    const id = this.id;
    id.cpu = a("cpu", 10);
    id.usr = a("cpu.usr", 1);
    id.sys = a("cpu.sys", 1);
    id.iow = a("cpu.iow", 1);
    id.nice = a("cpu.nice", 1);
    id.load1 = a("load1", 100);
    id.load5 = a("load5", 100);
    id.load15 = a("load15", 100);
    id.run = a("procs.run", 1);
    id.blk = a("procs.blk", 1);
    id.forks = a("forks", 1);
    this.psiIds = ["psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"].map((n) => a(n, 1));
    id.mtotal = a("mem.total", 1);
    id.mavail = a("mem.avail", 1);
    id.mused = a("mem.used", 1);
    id.mcache = a("mem.cache", 1);
    id.mfree = a("mem.free", 1);
    id.mwired = a("mem.wired", 1);
    id.mapp = a("mem.app", 1);
    id.swused = a("swap.used", 1);
    id.swtotal = a("swap.total", 1);
    id.swin = a("swap.in", 1);
    id.swout = a("swap.out", 1);
    id.majflt = a("majflt", 1);
    id.procs = a("procs", 1);
    this.agIds = [a("ag.claude", 1), a("ag.codex", 1), a("ag.node", 1)];
    if (this.fdArc >= 0) {
      id.arc = a("arc.size", 1);
      id.archit = a("arc.hit", 1);
    }
  }

  private openFreq(): void {
    for (let i = 0; i < MAX_CORES; i++) {
      const fd = sys.openRead(`/sys/devices/system/cpu/cpu${i}/cpufreq/scaling_cur_freq`);
      if (fd < 0) break;
      this.freqFds.push(fd);
    }
    if (this.freqFds.length === 0) {
      this.fdCpuinfo = sys.openRead("/proc/cpuinfo");
      if (this.fdCpuinfo < 0) return;
    }
    this.id.mhz = this.reg.add("cpu.mhz", 1);
  }

  private readMhz(): number | null {
    if (this.freqFds.length > 0) {
      let sum = 0,
        n = 0;
      for (const fd of this.freqFds) {
        const v = this.readNum(fd);
        if (v === null) continue;
        sum += v;
        n++;
      }
      return n > 0 ? sum / n / 1000 : null;
    }
    const text = this.readFd(this.fdCpuinfo);
    return text === null ? null : parse.parseCpuinfoMhz(text);
  }

  private scanCoreTemps(hw: string): void {
    let pkg = 0;
    try {
      const target = nfs.readlinkSync(`/sys/class/hwmon/${hw}/device`);
      const base = target.slice(target.lastIndexOf("/") + 1);
      const dot = base.lastIndexOf(".");
      if (dot >= 0) pkg = sys.parseU32(base.slice(dot + 1)) ?? 0;
    } catch {}
    for (let k = 1; k < 256; k++) {
      const label = sys.readSmall(`/sys/class/hwmon/${hw}/temp${k}_label`);
      if (label === null) {
        if (k > 2) break;
        continue;
      }
      const core = parse.coreLabel(label);
      if (core === null) continue;
      if (this.ctFds.length === MAX_CORETEMPS) return;
      const fd = sys.openRead(`/sys/class/hwmon/${hw}/temp${k}_input`);
      if (fd < 0) continue;
      const slot = this.ctFds.length;
      this.ctFds.push(fd);
      this.ctLast.push(null);
      for (let cpu = 0; cpu < MAX_CORES; cpu++) {
        const topo = parse.readCpuTopo("/sys/devices/system/cpu", cpu);
        if (topo === null) break;
        if (topo.core !== core || topo.pkg !== pkg) continue;
        this.ctOfCpu[cpu] = slot;
        this.ctIds[cpu] = this.reg.add(`t.c.${cpu}`, 1);
      }
    }
  }

  private readCpuName(): void {
    const st = sys.readText("/proc/stat");
    if (st !== null) this.bootTime = parse.parseBtime(st);
    const fd = sys.openRead("/proc/cpuinfo");
    if (fd < 0) return;
    const b = Buffer.alloc(16384);
    const n = sys.preadAll(fd, b);
    sys.closeFd(fd);
    if (n === null) return;
    for (const line of b.toString("utf8", 0, n).split("\n")) {
      if (!line.startsWith("model name")) continue;
      const colon = line.indexOf(":");
      if (colon < 0) continue;
      this.cpuName = nameSet(parse.cleanCpuName(line.slice(colon + 1).replace(/^ +| +$/g, ""), 48));
      return;
    }
    this.cpuName = "CPU";
  }

  // ------------------------------------------------------------ discovery

  private rescan(): void {
    this.scanDisks();
    this.scanNets();
    this.scanTemps();
    this.ctScanned = true;
    this.scanZram();
    this.scanAmd();
    this.scanSensors();
  }

  /** Board temperatures and chassis fans become series (t.board, fan.N); a
   * battery gives batt.w. The rest of hwmon is read only for the panel. */
  private scanSensors(): void {
    this.hw.scan();
    this.hw.scanNs = sys.monoNs();
    this.fanIds = [];
    this.fanItems = [];
    this.hw.items.forEach((it, i) => {
      if (it.board && this.boardId === null) this.boardId = this.reg.add("t.board", 1);
      if (it.kind === sensors.Kind.fan && it.group === "fans" && this.fanIds.length < 16) {
        this.fanIds.push(this.reg.add(`fan.${this.fanIds.length}`, 1));
        this.fanItems.push(i);
      }
    });
    if (this.battId === null && sensors.linuxBattery() !== null) this.battId = this.reg.add("batt.w", 10);
  }

  /** Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`). */
  sensorList(s: Sample): string {
    this.hw.refreshAll(sys.monoNs());
    let out = this.hw.write();
    const v = (id: number | undefined) => sval(this.reg, s, id);
    if (this.rapl.mode !== "none") {
      out += sensors.row("cpu", "CPU package", "W", v(this.id.pkg), null);
      out += sensors.row("cpu", "CPU cores", "W", v(this.id.core), null);
    }
    const nv = this.nv;
    if (nv) {
      for (let i = 0; i < nv.n; i++) {
        const ids = this.nvIds[i]!;
        const name = nv.devName(i);
        const lab = (x: string, fb: string) => (sys.byteLen(name) + 1 + x.length > 96 ? fb : `${name} ${x}`);
        out += sensors.row("gpu", lab("temperature", "GPU temperature"), "C", v(ids[6]), null);
        out += sensors.row("gpu", lab("fan", "GPU fan"), "%", v(ids[10]), 100);
        out += sensors.row("gpu", lab("power", "GPU power"), "W", v(ids[4]), v(ids[5]));
      }
    }
    for (const a of this.amd) {
      if (!a.apu) continue;
      out += sensors.row("power", "APU package", "W", v(a.ids[5]), null);
      out += sensors.row("power", "APU CPU", "W", v(a.ids[6]), null);
      out += sensors.row("power", "APU SoC", "W", v(a.ids[7]), null);
      out += sensors.row("power", "APU GFX", "W", v(a.ids[8]), null);
    }
    const b = sensors.linuxBattery();
    if (b) out += sensors.batteryRows(b);
    return out;
  }

  private scanDisks(): void {
    const names = sys.listDir("/sys/block");
    if (names === null) return;
    for (const d of this.disks) d.seen = false;
    const skip = ["loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"];
    for (const name of names) {
      if (skip.some((p) => name.startsWith(p)) || !fits(name)) continue;
      if (!sys.exists(`/sys/block/${name}/device`)) continue;
      let d = this.disks.find((x) => x.name === name);
      if (!d) {
        if (this.disks.length === MAX_ITEMS) continue;
        d = { name: nameSet(name), r: this.reg.add(`d.${name}.r`, 1), w: this.reg.add(`d.${name}.w`, 1), u: this.reg.add(`d.${name}.u`, 1), prev: null, seen: false };
        this.disks.push(d);
      }
      d.seen = true;
    }
  }

  private scanNets(): void {
    const names = sys.listDir("/sys/class/net");
    if (names === null) return;
    for (const n of this.nets) n.seen = false;
    for (const name of names) {
      if (!fits(name)) continue;
      let kind: string;
      if (name.startsWith("tailscale")) kind = "tailscale";
      else if (name.startsWith("wg")) kind = "vpn";
      else if (sys.exists(`/sys/class/net/${name}/device`)) {
        const wireless = sys.exists(`/sys/class/net/${name}/wireless`) || sys.exists(`/sys/class/net/${name}/phy80211`);
        kind = wireless ? "wifi" : "ether";
      } else continue;
      let n = this.nets.find((x) => x.name === name);
      if (!n) {
        if (this.nets.length === MAX_ITEMS) continue;
        n = {
          name: nameSet(name),
          kind,
          rx: this.reg.add(`n.${name}.rx`, 1),
          tx: this.reg.add(`n.${name}.tx`, 1),
          rxt: this.reg.add(`n.${name}.rxtot`, 1),
          txt: this.reg.add(`n.${name}.txtot`, 1),
          prev: null,
          seen: false,
        };
        this.nets.push(n);
      }
      n.seen = true;
    }
  }

  private addTemp(name: string, path: string): void {
    if (!fits(name)) return;
    if (this.temps.some((t) => t.name === name)) return;
    if (this.temps.length === MAX_ITEMS) return;
    const fd = sys.openRead(path);
    if (fd < 0) return;
    this.temps.push({ name: nameSet(name), fd, id: this.reg.add(`t.${name}`, 1), last: null });
  }

  private scanTemps(): void {
    const hws = sys.listDir("/sys/class/hwmon");
    if (hws === null) return;
    let nvmeN = 0;
    for (const hw of hws) {
      const name = sys.readSmall(`/sys/class/hwmon/${hw}/name`);
      if (name === null) continue;
      const t1 = `/sys/class/hwmon/${hw}/temp1_input`;
      if (name === "k10temp" || name === "zenpower") this.addTemp("cpu", t1);
      else if (name === "coretemp") {
        this.addTemp("cpu", t1);
        if (!this.ctScanned) this.scanCoreTemps(hw);
      } else if (name === "nvme") {
        let dev = "";
        try {
          const target = nfs.readlinkSync(`/sys/class/hwmon/${hw}/device`);
          dev = target.slice(target.lastIndexOf("/") + 1);
        } catch {}
        const key = dev.startsWith("nvme") ? dev : `nvme${nvmeN}`;
        nvmeN++;
        this.addTemp(key, t1);
      } else if (name === "drivetemp") {
        const blocks = sys.listDir(`/sys/class/hwmon/${hw}/device/block`);
        const disk = blocks?.[0];
        if (disk === undefined || Buffer.byteLength(disk) > 48) continue;
        this.addTemp(disk, t1);
      }
    }
  }

  private scanZram(): void {
    if (this.zram.length > 0) return;
    const names = sys.listDir("/sys/block");
    if (names === null) return;
    for (const name of names) {
      if (!name.startsWith("zram") || this.zram.length === 8) continue;
      const fd = sys.openRead(`/sys/block/${name}/mm_stat`);
      if (fd >= 0) this.zram.push(fd);
    }
    if (this.zram.length > 0) {
      this.id.zorig = this.reg.add("zram.orig", 1);
      this.id.zmem = this.reg.add("zram.mem", 1);
    }
  }

  private scanAmd(): void {
    if (this.amd.length > 0) return;
    const cards = sys.listDir("/sys/class/drm");
    if (cards === null) return;
    for (const card of cards) {
      if (!card.startsWith("card") || card.includes("-")) continue;
      if (this.amd.length === 4) break;
      const vendor = sys.readSmall(`/sys/class/drm/${card}/device/vendor`);
      if (vendor !== "0x1002") continue;
      const dev = `/sys/class/drm/${card}/device`;
      const big = (p: string) => {
        const s = sys.readSmall(p);
        if (s === null) return 0n;
        const v = sys.parseIntZ(s, 0n, 18446744073709551615n);
        return v ?? 0n;
      };
      const a: AmdState = {
        dev,
        apu: false,
        busy: sys.openRead(`${dev}/gpu_busy_percent`),
        vram: sys.openRead(`${dev}/mem_info_vram_used`),
        gtt: sys.openRead(`${dev}/mem_info_gtt_used`),
        metrics: sys.openRead(`${dev}/gpu_metrics`),
        power: -1,
        temp: -1,
        vram_total: big(`${dev}/mem_info_vram_total`),
        gtt_total: big(`${dev}/mem_info_gtt_total`),
        ids: new Array(10).fill(0),
      };
      a.apu = a.vram_total <= 2n << 30n;
      const hs = sys.listDir(`${dev}/hwmon`);
      const h = hs?.[0];
      if (h !== undefined) {
        a.power = sys.openRead(`${dev}/hwmon/${h}/power1_average`);
        if (a.power < 0) a.power = sys.openRead(`${dev}/hwmon/${h}/power1_input`);
        a.temp = sys.openRead(`${dev}/hwmon/${h}/temp1_input`);
      }
      const i = this.amd.length;
      const names = ["u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"];
      names.forEach((n, k) => {
        if (n.length > 0) a.ids[k] = this.reg.add(`a${i}.${n}`, k === 5 ? 10 : 1);
      });
      if (a.apu) {
        a.ids[5] = this.reg.add("p.apu", 10);
        a.ids[6] = this.reg.add("p.apu.cpu", 10);
        a.ids[7] = this.reg.add("p.apu.soc", 10);
        a.ids[8] = this.reg.add("p.apu.gfx", 10);
      }
      this.amd.push(a);
    }
  }

  // ------------------------------------------------------------ sampling

  /** Whole /proc or /sys file; the buffer grows up to 64 MiB. */
  private readFd(fd: number, enc: BufferEncoding = "latin1"): string | null {
    if (fd < 0) return null;
    for (;;) {
      const n = sys.preadAll(fd, this.buf);
      if (n === null) return null;
      if (n < this.buf.length || this.buf.length >= 64 << 20) return this.buf.toString(enc, 0, n);
      this.buf = Buffer.alloc(this.buf.length * 2);
    }
  }

  private small = Buffer.alloc(64);
  private readNum(fd: number): number | null {
    const n = sys.preadAll(fd, this.small);
    if (n === null) return null;
    return parse.parseU64(this.small.toString("latin1", 0, n).replace(/^[ \n]+|[ \n]+$/g, ""));
  }
  private readNumBig(fd: number): bigint | null {
    const n = sys.preadAll(fd, this.small);
    if (n === null) return null;
    return sys.parseIntZ(this.small.toString("latin1", 0, n).replace(/^[ \n]+|[ \n]+$/g, ""), 0n, 18446744073709551615n);
  }
  private readSigned(fd: number): number | null {
    const n = sys.preadAll(fd, this.small);
    if (n === null) return null;
    return parse.parseI64(this.small.toString("latin1", 0, n));
  }

  sample(s: Sample): void {
    const nowNs = sys.monoNs();
    let pt = profOn ? sys.monoNs() : 0;
    const mark = (slot: number) => {
      if (!profOn) return;
      const t = sys.monoNs();
      profNs[slot]! += t - pt;
      pt = t;
    };
    if (nowNs - this.lastScan >= RESCAN_NS) {
      try {
        this.rescan();
      } catch {}
      this.lastScan = nowNs;
    }
    const havePrev = this.prevNs !== 0;
    const dt = havePrev ? (nowNs - this.prevNs) / 1e9 : 0;
    this.shared.dt_s = dt;
    this.shared.busy_us = 0;
    const id = this.id;

    const stat = this.readFd(this.fdStat);
    if (stat !== null) {
      const st = parse.parseStat(stat, this.coresCur, MAX_CORES);
      if (st.ncores !== this.ncores) for (let i = this.ncores; i < st.ncores; i++) this.coreIds[i] = this.reg.add(`c.${i}`, 1);
      const p = this.totalPrev;
      if (p) {
        const sp = parse.cpuSplit(p, st.total);
        if (sp) {
          s.setF(id.cpu!, 10, sp.busy);
          s.setF(id.usr!, 1, sp.usr);
          s.setF(id.sys!, 1, sp.sys);
          s.setF(id.iow!, 1, sp.iow);
          s.setF(id.nice!, 1, sp.nice);
          let busy = 0;
          for (let k = 0; k < 8; k++) if (k !== 3 && k !== 4) busy += sat(st.total[k]!, p[k]!);
          this.shared.busy_us = busy * (1e6 / USER_HZ);
        }
      }
      if (st.ncores === this.ncores) {
        for (let i = 0; i < st.ncores; i++) {
          const a = this.coresPrev[i],
            b = this.coresCur[i];
          if (!a || !b) continue;
          const sp = parse.cpuSplit(a, b);
          if (sp) s.setF(this.coreIds[i]!, 1, sp.busy);
        }
      }
      this.totalPrev = st.total;
      this.ncores = st.ncores;
      const tmp = this.coresPrev;
      this.coresPrev = this.coresCur;
      this.coresCur = tmp;
      s.set(id.run!, st.procs_running);
      s.set(id.blk!, st.procs_blocked);
      if (this.forksPrev !== null && dt > 0) s.setF(id.forks!, 1, parse.sig(sat(st.forks, this.forksPrev) / dt, 2));
      this.forksPrev = st.forks;
    }
    const la = this.readFd(this.fdLoad);
    if (la !== null) {
      const v = parse.parseLoad(la);
      if (v) {
        s.setF(id.load1!, 100, v[0]);
        s.setF(id.load5!, 100, v[1]);
        s.setF(id.load15!, 100, v[2]);
      }
    }
    mark(5);

    for (let k = 0; k < 3; k++) {
      const text = this.readFd(this.fdPsi[k]!);
      if (text === null) continue;
      const p = parse.parsePressure(text);
      const cur = [p.some_us, p.full_us];
      for (let j = 0; j < 2; j++) {
        const v = cur[j];
        const pv = this.psiPrev[k]![j];
        if (v !== null && v !== undefined && pv !== null && pv !== undefined && dt > 0) s.setF(this.psiIds[k * 2 + j]!, 1, Math.min(100, sat(v, pv) / (dt * 1e4)));
        this.psiPrev[k]![j] = v ?? null;
      }
    }
    mark(6);

    let meminfo: parse.MemInfo | null = null;
    const mtext = this.readFd(this.fdMem);
    if (mtext !== null) {
      const m = parse.parseMeminfo(mtext);
      meminfo = m;
      const mib = (kb: number) => Math.floor((kb + 512) / 1024);
      s.set(id.mtotal!, mib(m.total));
      s.set(id.mavail!, mib(m.available));
      s.set(id.mused!, mib(sat(m.total, m.available)));
      s.set(id.mcache!, mib(m.buffers + m.cached + m.sreclaimable));
      s.set(id.swtotal!, mib(m.swap_total));
      s.set(id.swused!, mib(sat(m.swap_total, m.swap_free)));
      s.set(id.mfree!, mib(m.free));
      s.set(id.mwired!, mib(parse.memWired(m)));
    }
    const vtext = this.readFd(this.fdVm);
    if (vtext !== null) {
      const v = parse.parseVmstat(vtext);
      const p = this.vmPrev;
      if (p && dt > 0) {
        s.setF(id.swin!, 1, parse.sig(sat(v.pswpin, p.pswpin) / dt, 2));
        s.setF(id.swout!, 1, parse.sig(sat(v.pswpout, p.pswpout) / dt, 2));
        s.setF(id.majflt!, 1, parse.sig(sat(v.pgmajfault, p.pgmajfault) / dt, 2));
      }
      this.vmPrev = v;
    }
    let zramKb = 0;
    if (this.zram.length > 0) {
      let orig = 0,
        used = 0;
      for (const fd of this.zram) {
        const t = this.readFd(fd);
        if (t === null) continue;
        const mm = parse.parseMmStat(t);
        if (!mm) continue;
        orig += mm[0];
        used += mm[2];
      }
      s.set(id.zorig!, Math.floor(orig / 1048576));
      s.set(id.zmem!, Math.floor(used / 1048576));
      zramKb = Math.floor(used / 1024);
    }
    if (meminfo) s.set(id.mapp!, Math.floor((sat(sat(sat(meminfo.total, meminfo.available), parse.memWired(meminfo)), zramKb) + 512) / 1024));
    if (this.fdArc >= 0) {
      const t = this.readFd(this.fdArc);
      if (t !== null) {
        const a = parse.parseArcstats(t);
        s.set(id.arc!, Math.floor(a.size / 1048576));
        const p = this.arcPrev;
        if (p) {
          const h = sat(a.hits, p.hits);
          const m = sat(a.misses, p.misses);
          if (h + m > 0) s.setF(id.archit!, 1, (100 * h) / (h + m));
        }
        this.arcPrev = a;
      }
    }
    mark(7);

    const dtext = this.readFd(this.fdDisk, "utf8");
    if (dtext !== null) {
      for (const d of parse.diskstats(dtext)) {
        const ds = this.disks.find((x) => x.name === d.name);
        if (!ds || !ds.seen) continue;
        const cur: [number, number, number] = [d.rd_sectors, d.wr_sectors, d.io_ms];
        const p = ds.prev;
        if (p && dt > 0) {
          s.setF(ds.r, 1, parse.sig((sat(cur[0], p[0]) * 0.5) / dt, 2));
          s.setF(ds.w, 1, parse.sig((sat(cur[1], p[1]) * 0.5) / dt, 2));
          s.setF(ds.u, 1, Math.min(100, sat(cur[2], p[2]) / 10 / dt));
        }
        ds.prev = cur;
      }
    }
    const ntext = this.readFd(this.fdNet, "utf8");
    if (ntext !== null) {
      for (const n of parse.netdev(ntext)) {
        const ns = this.nets.find((x) => x.name === n.name);
        if (!ns || !ns.seen) continue;
        const p = ns.prev;
        if (p && dt > 0 && n.rx >= p[0] && n.tx >= p[1]) {
          s.setF(ns.rx, 1, parse.sig((n.rx - p[0]) / 1024 / dt, 2));
          s.setF(ns.tx, 1, parse.sig((n.tx - p[1]) / 1024 / dt, 2));
        }
        ns.prev = [n.rx, n.tx];
        s.set(ns.rxt, Math.floor(n.rx / 1048576));
        s.set(ns.txt, Math.floor(n.tx / 1048576));
      }
    }
    mark(8);

    const slowTick = nowNs - this.lastSlowDev >= 10e9;
    for (const t of this.temps) {
      if (slowTick || t.last === null || t.name === "cpu") {
        const v = this.readSigned(t.fd);
        if (v !== null) t.last = Math.floor((v + 500) / 1000);
      }
      if (t.last !== null) s.set(t.id, t.last);
    }
    if (nowNs - this.lastMedium >= MEDIUM_NS) {
      this.lastMedium = nowNs;
      this.ctFds.forEach((fd, k) => {
        const v = this.readSigned(fd);
        this.ctLast[k] = v === null ? null : Math.floor((v + 500) / 1000);
      });
      if (this.freqFds.length > 0 || this.fdCpuinfo >= 0) this.mhzLast = this.readMhz();
    }
    if (this.ctFds.length > 0) {
      for (let cpu = 0; cpu < Math.min(this.ncores, MAX_CORES); cpu++) {
        const slot = this.ctOfCpu[cpu]!;
        if (slot < 0) continue;
        const v = this.ctLast[slot];
        if (v !== null && v !== undefined) s.set(this.ctIds[cpu]!, v);
      }
    }
    if (this.mhzLast !== null) s.setF(id.mhz!, 1, this.mhzLast);
    if (slowTick) this.hw.refreshStored();
    if (this.boardId !== null) {
      const bm = this.hw.boardMax();
      if (bm !== null) s.set(this.boardId, Math.round(bm));
    }
    this.fanIds.forEach((fid, k) => {
      const fv = this.hw.valueAt(this.fanItems[k]!);
      if (fv !== null) s.set(fid, Math.round(fv));
    });
    if (this.battId !== null) {
      const b = sensors.linuxBattery();
      if (b && b.watts !== null) s.setF(this.battId, 10, b.watts);
    }
    mark(0);

    if (this.rapl.mode !== "none") {
      const w = this.rapl.watts(nowNs);
      if (w[0] !== null && w[0] !== undefined) s.setF(id.pkg!, 10, w[0]);
      if (w[1] !== null && w[1] !== undefined) s.setF(id.core!, 10, w[1]);
      this.shared.pkg_w = w[0] ?? null;
    }
    mark(1);

    const nv = this.nv;
    if (nv) {
      for (let i = 0; i < nv.n; i++) {
        const g = nv.read(i, slowTick);
        const ids = this.nvIds[i]!;
        const sl = this.nvSlow[i]!;
        if (slowTick) {
          sl[0] = g.limit_w;
          sl[1] = g.fan;
          sl[2] = g.pstate;
        } else {
          g.limit_w = sl[0]!;
          if (sl[1] !== null) g.fan = sl[1]!;
          if (sl[2] !== null) g.pstate = sl[2]!;
        }
        if (g.util !== null) s.set(ids[0]!, g.util);
        if (g.mem_util !== null) s.set(ids[1]!, g.mem_util);
        if (g.mem_used !== null) s.set(ids[2]!, Number(g.mem_used >> 20n));
        if (g.mem_total !== null) s.set(ids[3]!, Number(g.mem_total >> 20n));
        if (g.power_w !== null) s.setF(ids[4]!, 10, g.power_w);
        this.shared.gpu_w[i] = g.power_w;
        if (g.limit_w !== null) s.setF(ids[5]!, 1, g.limit_w);
        if (g.temp !== null) s.set(ids[6]!, g.temp);
        if (g.sm_mhz !== null) s.set(ids[7]!, g.sm_mhz);
        if (g.mem_mhz !== null) s.set(ids[8]!, g.mem_mhz);
        if (g.reasons !== null) s.set(ids[9]!, Number(g.reasons & 0x7fffffffn));
        if (g.fan !== null) s.set(ids[10]!, g.fan);
        if (g.pstate !== null) s.set(ids[11]!, g.pstate);
      }
    }
    mark(2);

    for (const a of this.amd) {
      const busy = this.readNum(a.busy);
      if (busy !== null) s.set(a.ids[0]!, busy);
      const vr = this.readNumBig(a.vram);
      if (vr !== null) s.set(a.ids[1]!, Number(vr >> 20n));
      s.set(a.ids[2]!, Number(a.vram_total >> 20n));
      const gt = this.readNumBig(a.gtt);
      if (gt !== null) s.set(a.ids[3]!, Number(gt >> 20n));
      s.set(a.ids[4]!, Number(a.gtt_total >> 20n));
      const tv = this.readSigned(a.temp);
      if (tv !== null) s.set(a.ids[9]!, Math.floor((tv + 500) / 1000));
      let pw: number | null = null;
      const pv = this.readNum(a.power);
      if (pv !== null) pw = pv / 1e6;
      if (a.apu && a.metrics >= 0) {
        const mb = new Uint8Array(512);
        const n = sys.preadAll(a.metrics, mb) ?? 0;
        const sp = parse.parseGpuMetricsV2(mb.subarray(0, n));
        if (sp) {
          if (sp.socket !== null) pw = sp.socket;
          s.setF(a.ids[6]!, 10, sp.cpu);
          if (sp.gfx !== null) {
            s.setF(a.ids[8]!, 10, sp.gfx);
            s.setF(a.ids[7]!, 10, Math.max(0, sp.soc - sp.gfx));
          } else s.setF(a.ids[7]!, 10, sp.soc);
        }
      }
      if (pw !== null) s.setF(a.ids[5]!, 10, pw);
    }
    mark(3);

    if (slowTick) this.lastSlowDev = nowNs;
    this.fs.sample(this.reg, s, nowNs);
    if (nowNs - this.lastSlow >= SLOW_NS) {
      this.lastSlow = nowNs;
      this.scanProcs(s);
    }
    mark(4);
    this.prevNs = nowNs;
  }

  private scanProcs(s: Sample): void {
    const names = sys.listDir("/proc");
    if (names === null) return;
    let total = 0;
    const ag = [0, 0, 0];
    for (const name of names) {
      const c0 = name.charCodeAt(0);
      if (!(c0 >= 48 && c0 <= 57)) continue;
      total++;
      const comm = sys.readSmall(`/proc/${name}/comm`);
      if (comm === null) continue;
      const k = parse.agentKind(comm.slice(0, 32));
      if (k !== null) ag[k]!++;
    }
    s.set(this.id.procs!, total);
    for (let k = 0; k < 3; k++) s.set(this.agIds[k]!, ag[k]!);
  }

  info(): string {
    let out = "os=linux\n";
    out += this.fs.info();
    out += `cpu=${this.cpuName}\ncores=${this.ncores}\n`;
    if (this.bootTime !== null) out += `boot=${this.bootTime}\n`;
    if (this.nv) for (let i = 0; i < this.nv.n; i++) out += `gpu.g${i}=${this.nv.devName(i)}\n`;
    this.amd.forEach((a, i) => (out += `gpu.a${i}=${a.apu ? "Radeon (integrated)" : "Radeon"}\n`));
    for (const n of this.nets) {
      out += `if.${n.name}=${n.kind}\n`;
      const a = sys.ipv4Of(n.name);
      if (a !== null) out += `addr.${n.name}=${a}\n`;
    }
    if (this.rapl.problem.length > 0 && this.rapl.mode === "none") out += `note.rapl=${this.rapl.problem}\n`;
    if (this.rapl.mode === "helper") out += this.rapl.legacy ? "rapl=helper-legacy\n" : "rapl=helper\n";
    if (this.rapl.mode === "direct") out += "rapl=direct\n";
    this.fanIds.forEach((_, k) => {
      const it = this.hw.items[this.fanItems[k]!]!;
      out += `fan.${k}=${it.label}\n`;
      if (it.max !== null) out += `fan.${k}.max=${sys.fmtD(it.max, 0)}\n`;
    });
    out += "sensors=1\n";
    if (this.nvPaged > 0) out += `nvml_paged_kib=${Math.floor(this.nvPaged / 1024)}\n`;
    return out;
  }
}
