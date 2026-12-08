// Per-job tracking for agent-coord leases. Mirrors testlangs/zig/src/jobs.zig.
//
// Linux (cgroup v2), every 2 s: discover agent-coord job cgroups, map them to
// leases from agent-coord's state.json (read-only), sample cgroup counters
// and NVML per-process VRAM/SM.
//
// macOS (no cgroups), every 2 s: read state.json when it changed, take one
// process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's process
// tree from its pid (jobs_tree.ts), summing proc_pid_rusage: CPU time (own
// plus reaped children), phys_footprint, disk bytes and ri_energy_nj.
// Pressure and GPU fields are unavailable there (null in the JSON).
//
// 5-minute blocks go to jobs/<day>.vjs and a summary line to
// jobs/<YYYY-MM>.jsonl when a job ends.
import * as nfs from "node:fs";
import { Buf, Reader, Scratch, MISSING, crc32, encodeColumn, decodeColumn, DecodeScratch } from "./codec.ts";
import type { Collector } from "./collect.ts";
import type { Config } from "./config.ts";
import { appendSummaries, jsonStr, monthName, monthStart } from "./jobsfmt.ts";
import { ProcTree, sortProcEntries, type ProcEntry, type ProcUsage } from "./jobs_tree.ts";
import type { Nvml } from "./nvml.ts";
import * as parse from "./parse.ts";
import * as store from "./store.ts";
import * as sys from "./sys.ts";

export const INTERVAL = 2;
export const BLOCK_SLOTS = 150;
const GPU_EVERY = 10;
const MAX_JOBS = 64;
const STR_MAX = 255;

export const SERIES_NAMES = ["cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"];
export const SERIES_SCALES = [100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10];
const S = { cpu: 0, cpu_sys: 1, mem: 2, io_r: 3, io_w: 4, psi_cpu: 5, psi_mem: 6, psi_io: 7, vram: 8, sm: 9, w: 10 };
const NS = SERIES_NAMES.length;
const I32_MIN = -2147483648;

export const profNs = new Array<number>(8).fill(0);
export const profNames = ["leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util"];
function cpuNs(): number {
  const u = process.cpuUsage();
  return (u.user + u.system) * 1000;
}
function mark(slot: number, t: { v: number }): void {
  const n = cpuNs();
  profNs[slot]! += n - t.v;
  t.v = n;
}

function fits(s: string): boolean {
  return Buffer.byteLength(s) <= STR_MAX;
}
function cut(s: string): string {
  return sys.utf8Prefix(s, STR_MAX);
}
const sat = (a: number, b: number) => (a > b ? a - b : 0);
function zround(x: number): number {
  return x < 0 ? -Math.round(-x) : Math.round(x);
}
/** @intFromFloat of a float (truncation; out of range is a Zig panic, saturate here). */
function intF(x: number): number {
  return sys.satI64(Math.trunc(x));
}

export interface Lease {
  id: string;
  agent: string;
  label: string;
  repo: string;
  run_unit: string;
  unit: string;
  cores: number;
  mem: number;
  gpu_lock: boolean;
  locks: string;
  granted: number;
  /** macOS: root of the job's process tree (0: none) */
  pid: number;
}

function emptyLease(id = ""): Lease {
  return { id, agent: "", label: "", repo: "", run_unit: "", unit: "", cores: 0, mem: 0, gpu_lock: false, locks: "", granted: 0, pid: 0 };
}

interface CpuStat {
  usage_us: number;
  user_us: number;
  system_us: number;
}

class Job {
  unit = "";
  fds = new Array<number>(8).fill(-1);
  seen_start: number;
  prev_cpu: CpuStat | null = null;
  prev_io: [number, number] | null = null;
  prev_psi: (number | null)[] = [null, null, null];
  prev_ns = 0;
  cpu: CpuStat = { usage_us: 0, user_us: 0, system_us: 0 };
  io: [number, number] = [0, 0];
  psi_us = [0, 0, 0];
  psi_base: (number | null)[] = [null, null, null];
  cpu_base: CpuStat | null = null;
  io_base: [number, number] | null = null;
  mem_peak = 0;
  mem_sum = 0;
  mem_n = 0;
  cores_max = 0;
  hist = new Uint32Array(256);
  vram_peak = 0;
  sm_sum = 0;
  sm_n = 0;
  gpu_active_s = 0;
  e_cpu_j = 0;
  e_gpu_j = 0;
  vram_now = 0;
  sm_now = 0;
  sm_seen = false;
  cpu_delta_us = 0;
  block_start = 0;
  block: Int32Array[] = [];
  block_used = false;
  last: number[] = new Array(NS).fill(MISSING);
  spark = new Float32Array(60).fill(NaN);
  spark_head = 0;
  alive = true;
  // macOS: the lease's process tree
  tree: ProcTree | null = null;
  tree_root = 0;
  /** the root's start time (us), 0 until seen */
  tree_start = 0;
  /** tree CPU (ns) from before the grant */
  life_base: [number, number] = [0, 0];
  /** energy counter (nJ) at the previous tick */
  prev_e: number | null = null;

  constructor(
    public lease: Lease,
    public start: number,
    public last_seen: number,
  ) {
    this.seen_start = last_seen;
    for (let i = 0; i < NS; i++) this.block.push(new Int32Array(BLOCK_SLOTS));
  }

  clearBlock(start: number): void {
    this.block_start = start;
    for (const c of this.block) c.fill(I32_MIN);
    this.block_used = false;
  }
}

export class Tracker {
  jobs: Job[] = [];
  leases: Lease[] = [];
  stateMtime = -1n;
  stateCheckedNs = 0;
  accBusyUs = 0;
  accPkgJ = 0;
  accPkgKnown = false;
  accGpuJ = new Array<number>(8).fill(0);
  lastGpuQuery = 0;
  lastPersist = 0;
  lastRetention = 0;
  jobsDir: string;
  scratch = new Scratch();
  restored = false;
  /** macOS: the process table snapshot and the rusage reader */
  private mac: MacProcs | null = null;
  private procs: ProcEntry[] = [];

  constructor(
    public cfg: Config,
    _col: Collector,
  ) {
    this.jobsDir = `${cfg.data_dir}/jobs`;
    sys.mkdirp(this.jobsDir);
    if (sys.isMacos) this.mac = new MacProcs();
  }

  close(): void {
    this.persist(sys.now());
    for (const j of this.jobs) {
      this.flushBlock(j);
      this.closeJob(j);
    }
  }

  // ------------------------------------------------------------ agent-coord state

  private refreshLeases(force: boolean): void {
    const nowNs = sys.monoNs();
    if (!force && nowNs - this.stateCheckedNs < 60e9) return;
    this.stateCheckedNs = nowNs;
    const path = `${this.cfg.agent_coord_dir}/state.json`;
    let mt: bigint;
    try {
      mt = nfs.statSync(path, { bigint: true }).mtimeNs;
    } catch {
      return;
    }
    if (mt === this.stateMtime) return;
    let data: string;
    try {
      data = sys.readFile(path, 64 << 20).toString("utf8");
    } catch {
      return;
    }
    const slice = leasesSlice(data);
    if (slice === null) return;
    let parsed: unknown;
    try {
      parsed = JSON.parse(slice);
    } catch {
      return;
    }
    if (!Array.isArray(parsed)) return;
    this.leases = [];
    for (const x of parsed) {
      if (typeof x !== "object" || x === null || Array.isArray(x)) continue;
      const o = x as Record<string, unknown>;
      const l = emptyLease(cut(jstr(o.id)));
      l.agent = cut(jstr(o.agent));
      l.label = cut(jstr(o.label));
      l.repo = cut(jstr(o.repo));
      l.run_unit = cut(jstr(o.run_unit));
      l.unit = cut(jstr(o.unit));
      l.cores = jnum(o.cores);
      l.mem = jnum(o.mem);
      l.granted = jnum(o.granted);
      const pid = jnum(o.pid);
      l.pid = pid >= 1 && pid <= 2147483647 ? Math.trunc(pid) : 0;
      if (Array.isArray(o.locks)) {
        let lb = "";
        for (const item of o.locks) {
          if (typeof item !== "string") continue;
          if (item === "gpu") l.gpu_lock = true;
          const w = (lb.length > 0 ? "," : "") + item;
          if (Buffer.byteLength(lb + w) > 96) break;
          lb += w;
        }
        l.locks = cut(lb);
      }
      if (l.id.length > 0) this.leases.push(l);
    }
    this.stateMtime = mt;
  }

  private findLease(id: string): Lease | null {
    return this.leases.find((l) => l.id === id) ?? null;
  }
  private findLeaseByUnit(unit: string): Lease | null {
    return this.leases.find((l) => (l.run_unit.length > 0 && l.run_unit === unit) || (l.unit.length > 0 && l.unit === unit)) ?? null;
  }

  // ------------------------------------------------------------ discovery

  private discover(now: number): void {
    const slices = sys.listDir(this.cfg.cgroup_root);
    if (slices === null) return;
    for (const sliceName of slices) {
      if (!sliceName.endsWith(".slice")) continue;
      const sdir = `${this.cfg.cgroup_root}/${sliceName}`;
      const units = sys.listDir(sdir);
      if (units === null) continue;
      for (const unit of units) {
        const isScope = unit.startsWith("agent-coord-L") && unit.endsWith(".scope");
        const isService = unit.endsWith(".service") && unit !== "agent-coord.service";
        if (!isScope && !isService) continue;
        if (!fits(unit)) continue;
        const existing = this.jobs.find((j) => j.unit === unit);
        if (existing) {
          existing.last_seen = now;
          continue;
        }
        let lease: Lease | null;
        if (isScope) {
          const rest = unit.slice("agent-coord-".length);
          const dash = rest.indexOf("-");
          const id = dash < 0 ? rest : rest.slice(0, dash);
          lease = this.findLease(id);
          if (!lease) {
            this.refreshLeases(true);
            lease = this.findLease(id) ?? emptyLease(cut(id));
          }
        } else {
          lease = this.findLeaseByUnit(unit);
          if (!lease) continue;
        }
        if (this.jobs.length >= MAX_JOBS) return;
        this.addJob(lease, unit, `${sdir}/${unit}`, now);
      }
    }
  }

  private addJob(lease: Lease, unit: string, cdir: string, now: number): void {
    for (const j of this.jobs) {
      if (j.lease.id === lease.id && lease.id.length > 0) {
        this.closeJob(j);
        j.unit = cut(unit);
        j.alive = true;
        j.prev_cpu = null;
        j.prev_io = null;
        j.prev_psi = [null, null, null];
        j.cpu_base = null;
        j.io_base = null;
        j.psi_base = [null, null, null];
        this.openFds(j, cdir);
        return;
      }
    }
    const j = new Job(lease, grantTime(lease.granted, now), now);
    j.unit = cut(unit);
    j.clearBlock(now - sys.mod(now, INTERVAL));
    this.openFds(j, cdir);
    this.jobs.push(j);
    this.restore(j);
  }

  private openFds(j: Job, cdir: string): void {
    const files = ["cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"];
    files.forEach((f, i) => (j.fds[i] = sys.openRead(`${cdir}/${f}`)));
  }

  private closeJob(j: Job): void {
    for (let i = 0; i < j.fds.length; i++) {
      sys.closeFd(j.fds[i]!);
      j.fds[i] = -1;
    }
  }

  // ------------------------------------------------------------ sampling

  tick(now: number, col: Collector): void {
    if (this.mac) {
      if (sys.mod(now, INTERVAL) !== 0) return;
      if (!this.restored) this.restored = true;
      const pt = { v: cpuNs() };
      this.tickTrees(now, this.mac, pt);
      this.endTick(now, pt);
      return;
    }
    const sh = col.shared;
    this.accBusyUs += sh.busy_us;
    if (sh.pkg_w !== null) {
      this.accPkgJ += sh.pkg_w * sh.dt_s;
      this.accPkgKnown = true;
    }
    for (let i = 0; i < 8; i++) {
      const w = sh.gpu_w[i];
      if (w !== null && w !== undefined) this.accGpuJ[i]! += w * sh.dt_s;
    }
    if (sys.mod(now, INTERVAL) !== 0) return;
    if (!this.restored) this.restored = true;
    const pt = { v: cpuNs() };
    this.refreshLeases(false);
    mark(0, pt);
    this.discover(now);
    mark(1, pt);
    const nowNs = sys.monoNs();
    let totalJobCpu = 0;
    for (const j of this.jobs) {
      if (!j.alive) continue;
      this.sampleJob(j, nowNs);
      totalJobCpu += j.cpu_delta_us;
    }
    mark(2, pt);
    this.sampleGpu(col, now, pt);
    mark(3, pt);
    const busy = Math.max(this.accBusyUs, totalJobCpu);
    let smTotal = 0;
    let lockHolders = 0;
    for (const j of this.jobs) {
      if (!j.alive) continue;
      if (j.sm_seen) smTotal += j.sm_now;
      if (j.lease.gpu_lock) lockHolders++;
    }
    let gpuJ = 0;
    for (const x of this.accGpuJ) gpuJ += x;
    for (const j of this.jobs) {
      if (!j.alive) continue;
      let ej = 0;
      if (this.accPkgKnown && busy > 0) ej = this.accPkgJ * (j.cpu_delta_us / busy);
      let eg = 0;
      if (smTotal > 0) eg = gpuJ * (j.sm_now / smTotal);
      else if (lockHolders > 0 && j.lease.gpu_lock) eg = gpuJ / lockHolders;
      j.e_cpu_j += ej;
      j.e_gpu_j += eg;
      const w = (ej + eg) / INTERVAL;
      this.record(j, now, S.w, intF(zround(w * 10)));
      if (j.vram_now > 0 || j.sm_seen) {
        this.record(j, now, S.vram, Math.floor(j.vram_now / 1048576));
        this.record(j, now, S.sm, intF(zround(j.sm_now)));
      }
    }
    this.accBusyUs = 0;
    this.accPkgJ = 0;
    this.accPkgKnown = false;
    this.accGpuJ.fill(0);
    this.endTick(now, pt);
  }

  /** Drop finished jobs (summary line), persist and apply retention. */
  private endTick(now: number, pt: { v: number }): void {
    // finished jobs: cgroup (or process tree) gone
    let i = 0;
    while (i < this.jobs.length) {
      const j = this.jobs[i]!;
      if (!j.alive && now - j.last_seen > 10) {
        this.finish(j, now);
        // swapRemove like the Zig ArrayList
        const last = this.jobs.pop()!;
        if (i < this.jobs.length) this.jobs[i] = last;
      } else i++;
    }
    mark(5, pt);
    if (now - this.lastPersist >= 60) {
      this.persist(now);
      this.lastPersist = now;
    }
    if (now - this.lastRetention >= 86400) {
      this.retention(now);
      this.lastRetention = now;
    }
    mark(4, pt);
  }

  private buf = Buffer.alloc(4096);
  private readFd(fd: number): string | null {
    if (fd < 0) return null;
    const n = sys.preadAll(fd, this.buf);
    return n === null ? null : this.buf.toString("latin1", 0, n);
  }

  private sampleJob(j: Job, nowNs: number): void {
    const dt = j.prev_ns > 0 ? (nowNs - j.prev_ns) / 1e9 : 0;
    j.cpu_delta_us = 0;
    const now = sys.now();
    const cpuText = this.readFd(j.fds[0]!);
    if (cpuText === null) {
      j.alive = false;
      return;
    }
    j.last_seen = now;
    this.recordCpu(j, now, dt, parse.parseCpuStat(cpuText));
    const m = this.readFd(j.fds[1]!);
    if (m !== null) {
      const cur = parse.parseU64(m.replace(/^[ \n]+|[ \n]+$/g, ""));
      if (cur !== null) this.recordMem(j, now, cur);
    }
    const pk = this.readFd(j.fds[2]!);
    if (pk !== null) {
      const v = parse.parseU64(pk.replace(/^[ \n]+|[ \n]+$/g, ""));
      if (v !== null) j.mem_peak = Math.max(j.mem_peak, v);
    }
    const iot = this.readFd(j.fds[3]!);
    if (iot !== null) this.recordIo(j, now, dt, parse.parseIoStat(iot));
    for (let k = 0; k < 3; k++) {
      const text = this.readFd(j.fds[4 + k]!);
      if (text === null) continue;
      const v = parse.parsePressure(text).some_us;
      if (v === null) continue;
      if (j.psi_base[k] === null) j.psi_base[k] = v;
      const pv = j.prev_psi[k];
      if (pv !== null && pv !== undefined && dt > 0) this.record(j, now, S.psi_cpu + k, intF(zround(Math.min(100, sat(v, pv) / (dt * 1e4)))));
      j.prev_psi[k] = v;
      j.psi_us[k] = v;
    }
    j.prev_ns = nowNs;
  }

  /** Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline. */
  private recordCpu(j: Job, now: number, dt: number, cs: CpuStat): void {
    if (j.cpu_base === null) j.cpu_base = cs;
    const p = j.prev_cpu;
    if (p && dt > 0) {
      const d = sat(cs.usage_us, p.usage_us);
      j.cpu_delta_us = d;
      const cores = d / 1e6 / dt;
      this.record(j, now, S.cpu, intF(zround(cores * 100)));
      this.record(j, now, S.cpu_sys, intF(zround((sat(cs.system_us, p.system_us) / 1e6 / dt) * 100)));
      j.cores_max = Math.max(j.cores_max, cores);
      const b = Math.trunc(Math.min(255, zround(cores * 4)));
      j.hist[b]!++;
      j.spark[j.spark_head] = cores;
      j.spark_head = (j.spark_head + 1) % j.spark.length;
    }
    j.prev_cpu = cs;
    j.cpu = cs;
  }

  /** Memory in use now (bytes): the mem series, average and peak. */
  private recordMem(j: Job, now: number, cur: number): void {
    this.record(j, now, S.mem, Math.floor(cur / 1048576));
    j.mem_sum += cur;
    j.mem_n++;
    j.mem_peak = Math.max(j.mem_peak, cur);
  }

  /** Cumulative disk bytes read and written: the io.r and io.w series. */
  private recordIo(j: Job, now: number, dt: number, io: [number, number]): void {
    if (j.io_base === null) j.io_base = io;
    const pi = j.prev_io;
    if (pi && dt > 0) {
      this.record(j, now, S.io_r, intF(parse.sig(sat(io[0], pi[0]) / 1024 / dt, 2)));
      this.record(j, now, S.io_w, intF(parse.sig(sat(io[1], pi[1]) / 1024 / dt, 2)));
    }
    j.prev_io = io;
    j.io = io;
  }

  // ------------------------------------------------------------ macOS trees

  private jobOfLease(id: string): Job | null {
    for (const j of this.jobs) if (j.lease.id === id) return j;
    return null;
  }

  private sampleTree(j: Job, mac: MacProcs, now: number, nowNs: number): void {
    const tr = j.tree!;
    if (j.tree_start === 0) {
      for (const p of this.procs) if (p.pid === j.tree_root) j.tree_start = p.start_us;
      if (j.tree_start === 0) {
        j.alive = false;
        return;
      }
    }
    if (!tr.sample(this.procs, j.tree_root, j.tree_start, (pid) => mac.read(pid))) {
      j.alive = false;
      return;
    }
    j.last_seen = now;
    const dt = j.prev_ns > 0 ? (nowNs - j.prev_ns) / 1e9 : 0;
    j.cpu_delta_us = 0;
    // a root older than the grant (hold --pid of a shell): its earlier CPU
    // time is not the job's
    if (j.cpu_base === null) {
      const rootS = j.tree_start / 1e6;
      if (j.lease.granted > 0 && rootS < j.lease.granted - 2) j.life_base = [tr.u, tr.s];
    }
    const user_us = Math.floor(sat(tr.u, j.life_base[0]) / 1000);
    const system_us = Math.floor(sat(tr.s, j.life_base[1]) / 1000);
    this.recordCpu(j, now, dt, { usage_us: user_us + system_us, user_us, system_us });
    this.recordMem(j, now, tr.mem);
    this.recordIo(j, now, dt, [tr.rd, tr.wr]);
    if (tr.has_e) {
      if (j.prev_e !== null && dt > 0) {
        const ej = sat(tr.e, j.prev_e) / 1e9;
        j.e_cpu_j += ej;
        this.record(j, now, S.w, intF(zround((ej / dt) * 10)));
      }
      j.prev_e = tr.e;
    }
    j.prev_ns = nowNs;
  }

  /** Leases with a pid become jobs; each job's process tree is walked in one
   * process table snapshot. */
  private tickTrees(now: number, mac: MacProcs, pt: { v: number }): void {
    this.refreshLeases(true);
    mark(0, pt);
    for (const j of this.jobs) j.alive = false;
    let wantNew = false;
    for (const l of this.leases) {
      if (l.pid <= 0) continue;
      const j = this.jobOfLease(l.id);
      if (!j) {
        wantNew = true;
        continue;
      }
      if (j.tree_root !== l.pid) {
        // the lease's pid changed (a restarted unit or pidfile): follow the
        // new tree; the job's totals keep counting
        j.tree_root = l.pid;
        j.tree_start = 0;
        j.tree!.clear();
        j.unit = cut(treeUnit(l));
      }
      j.alive = true;
    }
    if (!wantNew && !this.jobs.some((j) => j.alive)) return;
    const procs = mac.load();
    if (!procs) return;
    this.procs = procs;
    mark(1, pt);
    // a lease becomes a job once its process is seen (a lease whose process
    // has ended is not tracked again)
    if (wantNew) {
      const pids = new Set(procs.map((p) => p.pid));
      for (const l of this.leases) {
        if (l.pid <= 0 || this.jobOfLease(l.id)) continue;
        if (this.jobs.length >= MAX_JOBS) break;
        if (!pids.has(l.pid)) continue;
        const j = new Job(l, grantTime(l.granted, now), now);
        j.unit = cut(treeUnit(l));
        j.tree = new ProcTree();
        j.tree_root = l.pid;
        j.clearBlock(now - sys.mod(now, INTERVAL));
        this.jobs.push(j);
        this.restore(j);
      }
    }
    const nowNs = sys.monoNs();
    for (const j of this.jobs) if (j.alive) this.sampleTree(j, mac, now, nowNs);
    mark(2, pt);
  }

  private sampleGpu(col: Collector, now: number, pt: { v: number }): void {
    const nv = (col as unknown as { nv: Nvml | null }).nv;
    if (!nv) return;
    let any = false;
    for (const j of this.jobs) any = any || j.alive;
    if (any && now - this.lastGpuQuery >= GPU_EVERY) {
      this.lastGpuQuery = now;
      for (const j of this.jobs) {
        j.vram_now = 0;
        j.sm_now = 0;
        j.sm_seen = false;
      }
      for (let d = 0; d < nv.n; d++) {
        mark(3, pt);
        const procs = nv.processes(d, 256);
        mark(6, pt);
        for (const p of procs) {
          const j = this.jobOfPid(p.pid);
          if (!j) continue;
          if (p.used < 1n << 50n) j.vram_now += Number(p.used);
        }
        mark(6, pt);
        const ps = nv.processUtil(d, 256);
        mark(7, pt);
        for (let k = 0; k < ps.length; k++) {
          const u = ps[k]!;
          let dup = false;
          for (let e = 0; e < k; e++) dup = dup || ps[e]!.pid === u.pid;
          if (dup) continue;
          let sum = 0,
            cnt = 0;
          for (let e = k; e < ps.length; e++)
            if (ps[e]!.pid === u.pid) {
              sum += ps[e]!.sm;
              cnt++;
            }
          const j = this.jobOfPid(u.pid);
          if (!j) continue;
          j.sm_now += sum / cnt;
          j.sm_seen = true;
        }
      }
      for (const j of this.jobs) j.sm_now = Math.min(j.sm_now, 100);
    }
    for (const j of this.jobs) {
      if (!j.alive) continue;
      j.vram_peak = Math.max(j.vram_peak, j.vram_now);
      if (j.sm_seen) {
        j.sm_sum += j.sm_now;
        j.sm_n++;
        if (j.sm_now > 0) j.gpu_active_s += INTERVAL;
      }
    }
  }

  private jobOfPid(pid: number): Job | null {
    const text = sys.readSmall(`/proc/${pid}/cgroup`);
    if (text === null) return null;
    const cg = parse.cgroupV2Path(text.slice(0, 1024));
    if (cg === null) return null;
    for (const j of this.jobs) if (j.alive && cg.includes(j.unit)) return j;
    return null;
  }

  private record(j: Job, now: number, s: number, v: number): void {
    if (now >= j.block_start + BLOCK_SLOTS * INTERVAL) {
      this.flushBlock(j);
      j.clearBlock(now - sys.mod(now, INTERVAL));
    }
    if (now < j.block_start) return;
    const slot = Math.floor((now - j.block_start) / INTERVAL);
    j.block[s]![slot] = sys.clamp(v, I32_MIN + 1, 2147483647);
    j.block_used = true;
    j.last[s] = v;
  }

  // ------------------------------------------------------------ files

  private flushBlock(j: Job): void {
    if (!j.block_used) return;
    const p = new Buf(4096);
    try {
      encodeBlock(p, this.scratch, j.lease.id, j.unit, j.block_start, j.block);
    } catch {
      return;
    }
    const frame = new Buf(p.len + 8);
    frame.u32(p.len);
    frame.u32(crc32(p.items(), 0, p.len));
    frame.bytes(p.items());
    const path = `${this.jobsDir}/${j.block_start - sys.mod(j.block_start, 86400)}.vjs`;
    try {
      const fd = nfs.openSync(path, nfs.constants.O_WRONLY | nfs.constants.O_CREAT | nfs.constants.O_APPEND, 0o600);
      try {
        sys.writeAllFd(fd, frame.items());
        sys.fsync(fd);
      } finally {
        nfs.closeSync(fd);
      }
    } catch {
      return;
    }
    j.block_used = false;
  }

  private finish(j: Job, now: number): void {
    this.flushBlock(j);
    this.closeJob(j);
    const line = summaryJson(j, now) + "\n";
    const path = `${this.jobsDir}/${monthName(now)}.jsonl`;
    try {
      const fd = nfs.openSync(path, nfs.constants.O_WRONLY | nfs.constants.O_CREAT | nfs.constants.O_APPEND, 0o600);
      try {
        sys.writeAllFd(fd, Buffer.from(line, "utf8"));
        sys.fsync(fd);
      } finally {
        nfs.closeSync(fd);
      }
    } catch {}
  }

  private persist(_now: number): void {
    let b = "";
    for (const j of this.jobs) {
      if (!j.alive) continue;
      const line = `${j.unit} ${j.start} ${sys.fmtD(j.e_cpu_j, 3)} ${sys.fmtD(j.e_gpu_j, 3)} ${sys.fmtD(j.cores_max, 3)} ${j.mem_peak} ${j.vram_peak} ${sys.fmtD(j.sm_sum, 1)} ${j.sm_n} ${sys.fmtD(j.gpu_active_s, 1)}\n`;
      if (Buffer.byteLength(line) > 512) continue;
      b += line;
    }
    try {
      sys.writeAtomic(this.jobsDir, "live.state", Buffer.from(b, "utf8"));
    } catch {}
  }

  private restore(j: Job): void {
    let data: string;
    try {
      data = sys.readFile(`${this.jobsDir}/live.state`, 1 << 20).toString("utf8");
    } catch {
      return;
    }
    for (const line of data.split("\n")) {
      const f = line.split(" ").filter((x) => x.length > 0);
      if (f[0] === undefined || f[0] !== j.unit) continue;
      const g = (i: number) => f[i] ?? "0";
      const st = sys.parseI64(g(1));
      const stn = st === null ? j.start : Number(st);
      if (st === null || sys.saneTimeBig(st)) j.start = stn;
      const fl = (i: number) => sys.parseFloatZ(g(i)) ?? 0;
      const u64 = (i: number) => {
        const v = sys.parseIntZ(g(i), 0n, 18446744073709551615n);
        return v === null ? 0 : Number(v);
      };
      j.e_cpu_j = fl(2);
      j.e_gpu_j = fl(3);
      j.cores_max = fl(4);
      j.mem_peak = u64(5);
      j.vram_peak = u64(6);
      j.sm_sum = fl(7);
      j.sm_n = u64(8);
      j.gpu_active_s = fl(9);
      return;
    }
  }

  private retention(now: number): void {
    const names = sys.listDir(this.jobsDir);
    if (names === null) return;
    const cutoff = sys.satI64(now - this.cfg.jobs_retention);
    for (const name of names) {
      let old = false;
      if (name.endsWith(".vjs")) {
        const s = sys.parseI64(name.slice(0, -4));
        if (s === null) continue;
        old = Number(s) + 86400 < cutoff;
      } else if (name.endsWith(".jsonl") && name.length === 13) {
        const y = sys.parseIntZ(name.slice(0, 4), -2147483648n, 2147483647n);
        const m = sys.parseIntZ(name.slice(5, 7), -2147483648n, 2147483647n);
        if (y === null || m === null) continue;
        const yy = Number(y),
          mm = Number(m);
        old = monthStart(mm === 12 ? yy + 1 : yy, mm === 12 ? 1 : mm + 1) < cutoff;
      }
      if (old && name.length < 64) sys.unlink(`${this.jobsDir}/${name}`);
    }
  }

  // ------------------------------------------------------------ API

  writeJson(out: Buf, since: bigint): void {
    const now = sys.now();
    let s = '{"live":[';
    let first = true;
    for (const j of this.jobs) {
      if (!j.alive) continue;
      if (!first) s += ",";
      first = false;
      s += liveJson(j, now);
    }
    s += '],"done":[';
    if (since > 0n) s += appendSummaries(this.jobsDir, since);
    // agent-coord is optional: say whether its state file exists
    s += nfs.existsSync(`${this.cfg.agent_coord_dir}/state.json`) ? '],"agent_coord":true}' : '],"agent_coord":false}';
    out.bytes(Buffer.from(s, "utf8"));
  }

  series(key: string): store.Result {
    let live: Job | null = null;
    for (const j of this.jobs) if (j.lease.id === key || j.unit === key) live = j;
    const res = readJobSeries(this.jobsDir, key, live ? live.start : 0);
    if (live && live.block_used) {
      for (let s = 0; s < NS; s++) {
        const v = Array.from(live.block[s]!, (x) => (x === I32_MIN ? MISSING : x));
        res.addRawSlots(s, live.block_start, INTERVAL, v, SERIES_SCALES[s]!);
      }
    }
    return res;
  }
}

// ---------------------------------------------------------------- encoding

export function encodeBlock(p: Buf, scratch: Scratch, lease: string, unit: string, start: number, block: Int32Array[]): void {
  p.str(lease);
  p.str(unit);
  p.i64(start);
  p.u32(INTERVAL);
  p.u32(BLOCK_SLOTS);
  p.varint(NS);
  const v64 = new Array<number>(BLOCK_SLOTS);
  for (let s = 0; s < NS; s++) {
    p.str(SERIES_NAMES[s]!);
    p.varint(SERIES_SCALES[s]!);
    const col = block[s]!;
    for (let i = 0; i < BLOCK_SLOTS; i++) v64[i] = col[i] === I32_MIN ? MISSING : col[i]!;
    encodeColumn(scratch, p, v64, BLOCK_SLOTS);
  }
}

/** CRC-checked frames of a .vjs file; stops at the first bad frame. */
export function* frames(data: Uint8Array): Generator<Uint8Array> {
  const dv = new DataView(data.buffer, data.byteOffset, data.byteLength);
  let pos = 0;
  while (data.length - pos >= 8) {
    const len = dv.getUint32(pos, true);
    const crc = dv.getUint32(pos + 4, true);
    if (len > data.length - pos - 8) return;
    const payload = data.subarray(pos + 8, pos + 8 + len);
    if (crc32(payload, 0, payload.length) !== crc) return;
    pos += 8 + len;
    yield payload;
  }
}

/** Every block of job `key` from jobs/*.vjs as a Result at 2 s steps. */
export function readJobSeries(dir: string, key: string, startHint: number): store.Result {
  let lo = sys.I64_MAX;
  let hi = sys.I64_MIN;
  const files: bigint[] = [];
  for (const name of sys.listDir(dir) ?? []) {
    if (!name.endsWith(".vjs")) continue;
    const d = sys.parseI64(name.slice(0, -4));
    if (d === null || !sys.saneTimeBig(d)) continue;
    if (startHint > 0 && Number(d) + 86400 < startHint) continue;
    files.push(d);
  }
  files.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
  const blocks: Uint8Array[] = [];
  for (const d of files) {
    let data: Uint8Array;
    try {
      data = sys.readFile(`${dir}/${d}.vjs`, 1 << 30);
    } catch {
      continue;
    }
    for (const payload of frames(data)) {
      const r = new Reader(payload);
      let lease: string, unit: string, st: bigint;
      try {
        lease = r.str();
        unit = r.str();
        if (lease !== key && unit !== key) continue;
        st = r.i64Big();
      } catch {
        continue;
      }
      if (!sys.saneTimeBig(st)) continue;
      if (st < lo) lo = st;
      const end = st + BigInt(BLOCK_SLOTS * INTERVAL);
      if (end > hi) hi = end;
      blocks.push(payload.slice());
    }
  }
  if (startHint > 0 && sys.saneTime(startHint)) {
    const a = BigInt(startHint - sys.mod(startHint, INTERVAL));
    if (a < lo) lo = a;
    const b = BigInt(sys.now() + INTERVAL);
    if (b > hi) hi = b;
  }
  if (lo > hi) {
    lo = 0n;
    hi = BigInt(INTERVAL);
  }
  const span = hi - lo;
  const q = (span + 3999n) / 4000n; // Zig @divFloor; span >= 0 here
  const step = q > BigInt(INTERVAL) ? Number(q) : INTERVAL;
  const aligned = step + ((INTERVAL - (step % INTERVAL)) % INTERVAL);
  const res = store.newResult(SERIES_NAMES, lo, hi, aligned, "job");
  res.series.forEach((s, i) => (s.scale = SERIES_SCALES[i]!));
  const col = new Float64Array(BLOCK_SLOTS);
  const ds = new DecodeScratch();
  for (const payload of blocks) {
    const r = new Reader(payload);
    let st: number, iv: number, n: number, ns: number;
    try {
      r.str();
      r.str();
      st = r.i64();
      iv = r.u32();
      n = r.u32();
      if (n !== BLOCK_SLOTS || iv !== INTERVAL) continue;
      ns = r.varint();
    } catch {
      continue;
    }
    for (let k = 0; k < ns; k++) {
      let name: string, scale: number;
      try {
        name = r.str();
        scale = r.varint();
        decodeColumn(r, col, ds);
      } catch {
        break;
      }
      if (scale === 0 || scale > 0xffffffff) continue;
      SERIES_NAMES.forEach((sn, si) => {
        if (sn === name) res.addRawSlots(si, st, iv, col, scale);
      });
    }
  }
  return res;
}

function jstr(v: unknown): string {
  return typeof v === "string" ? v : "";
}
function jnum(v: unknown): number {
  return typeof v === "number" ? v : 0;
}

/** The text of the top-level "leases": [...] array of agent-coord's state.json. */
export function leasesSlice(data: string): string | null {
  const key = '"leases"';
  const at = data.indexOf(key);
  if (at < 0) return null;
  let i = at + key.length;
  while (i < data.length && data[i] !== "[") {
    const ch = data[i];
    if (ch !== " " && ch !== ":" && ch !== "\n" && ch !== "\t" && ch !== "\r") return null;
    i++;
  }
  const start = i;
  let depth = 0;
  let inStr = false;
  for (; i < data.length; i++) {
    const ch = data[i];
    if (inStr) {
      if (ch === "\\") i++;
      else if (ch === '"') inStr = false;
      continue;
    }
    if (ch === '"') inStr = true;
    else if (ch === "[" || ch === "{") depth++;
    else if (ch === "]" || ch === "}") {
      depth--;
      if (depth === 0) return data.slice(start, i + 1);
    }
  }
  return null;
}

function coresP95(j: Job): number {
  let n = 0;
  for (const x of j.hist) n += x;
  if (n === 0) return 0;
  const target = Math.floor((n * 95 + 99) / 100);
  let acc = 0;
  for (let i = 0; i < j.hist.length; i++) {
    acc += j.hist[i]!;
    if (acc >= target) return i / 4;
  }
  return j.cores_max;
}

function commonJson(j: Job, now: number): string {
  const kv = (k: string, v: string) => `,${jsonStr(k)}:${v}`;
  let b = `{"v":1,"lease":${jsonStr(j.lease.id)},"unit":${jsonStr(j.unit)},"label":${jsonStr(j.lease.label)},"as":${jsonStr(j.lease.agent)},"repo":${jsonStr(j.lease.repo)},"locks":${jsonStr(j.lease.locks)}`;
  b += kv("start", String(j.start));
  b += kv("wall", String(now - j.start));
  b += kv("res_cores", sys.fmtD(j.lease.cores, 2));
  b += kv("res_mem", sys.fmtD(j.lease.mem, 0));
  const base = j.cpu_base ?? j.cpu;
  const userS = sat(j.cpu.user_us, base.user_us) / 1e6;
  const sysS = sat(j.cpu.system_us, base.system_us) / 1e6;
  const totalUser = j.cpu.user_us / 1e6;
  const totalSys = j.cpu.system_us / 1e6;
  b += kv("cpu_user_s", sys.fmtD(totalUser, 1));
  b += kv("cpu_sys_s", sys.fmtD(totalSys, 1));
  b += kv("cpu_seen_s", sys.fmtD(userS + sysS, 1));
  const wall = Math.max(now - j.start, 1);
  const avg = j.lease.granted > 0 ? (totalUser + totalSys) / wall : (userS + sysS) / Math.max(now - j.seen_start, 1);
  b += kv("cores_avg", sys.fmtD(avg, 2));
  b += kv("cores_p95", sys.fmtD(coresP95(j), 2));
  b += kv("cores_max", sys.fmtD(j.cores_max, 2));
  b += kv("mem_peak", String(j.mem_peak));
  b += kv("mem_avg", sys.fmtD(j.mem_n > 0 ? j.mem_sum / j.mem_n : 0, 0));
  b += kv("io_r", String(j.io[0]));
  b += kv("io_w", String(j.io[1]));
  if (j.tree) {
    // macOS process trees: no pressure, no per-process GPU
    b += ',"psi_cpu_s":null,"psi_mem_s":null,"psi_io_s":null,"vram_peak":null,"sm_avg":null,"gpu_active_s":null';
  } else {
    b += kv("psi_cpu_s", sys.fmtD(j.psi_us[0]! / 1e6, 1));
    b += kv("psi_mem_s", sys.fmtD(j.psi_us[1]! / 1e6, 1));
    b += kv("psi_io_s", sys.fmtD(j.psi_us[2]! / 1e6, 1));
    b += kv("vram_peak", String(j.vram_peak));
    b += kv("sm_avg", sys.fmtD(j.sm_n > 0 ? j.sm_sum / j.sm_n : 0, 1));
    b += kv("gpu_active_s", sys.fmtD(j.gpu_active_s, 0));
  }
  b += kv("e_cpu_wh", sys.fmtD(j.e_cpu_j / 3600, 3));
  b += kv("e_gpu_wh", sys.fmtD(j.e_gpu_j / 3600, 3));
  b += kv("e_wh", sys.fmtD((j.e_cpu_j + j.e_gpu_j) / 3600, 3));
  return b;
}

function summaryJson(j: Job, now: number): string {
  return commonJson(j, now) + `,"end":${now}}`;
}

function liveJson(j: Job, now: number): string {
  let b = commonJson(j, now) + ',"now":{';
  let first = true;
  for (let s = 0; s < NS; s++) {
    if (j.last[s] === MISSING) continue;
    if (!first) b += ",";
    first = false;
    b += `${jsonStr(SERIES_NAMES[s]!)}:${sys.fmtD(j.last[s]! / SERIES_SCALES[s]!)}`;
  }
  b += '},"spark":[';
  for (let i = 0; i < j.spark.length; i++) {
    if (i > 0) b += ",";
    const x = j.spark[(j.spark_head + i) % j.spark.length]!;
    b += Number.isNaN(x) ? "null" : sys.fmtF32(x, 2);
  }
  return b + "]}";
}

function grantTime(granted: number, now: number): number {
  if (!(granted > 0)) return now;
  const t = sys.satI64(granted);
  return sys.saneTime(t) ? t : now;
}

function treeUnit(l: Lease): string {
  if (l.run_unit) return l.run_unit;
  if (l.unit) return l.unit;
  return `pid-${l.pid}`;
}

/** The macOS process table (sysctl KERN_PROC_ALL) and proc_pid_rusage. */
class MacProcs {
  private d = require("./darwin.ts") as typeof import("./darwin.ts");
  private mib = new Int32Array([1, 14, 0]); // CTL_KERN, KERN_PROC, KERN_PROC_ALL
  private raw = new Uint8Array(0);
  private ri = new Uint32Array(4 + 80 * 2); // rusage_info_v6: 16-byte uuid, then u64 fields
  private tbNum = 1;
  private tbDen = 1;
  private v6ok = false;

  constructor() {
    const tb = new Uint32Array(2);
    if (this.d.libc.mach_timebase_info(tb) === 0 && tb[1]! > 0) {
      this.tbNum = tb[0]!;
      this.tbDen = tb[1]!;
    }
  }

  /** struct kinfo_proc (LP64, arm64 and x86_64) is 648 bytes:
   * kp_proc.p_starttime (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560.
   * The result is sorted by ppid, then pid. */
  load(): ProcEntry[] | null {
    const KP = 648;
    const sysctl = this.d.libc.sysctl;
    for (let tries = 0; tries < 4; tries++) {
      const need = new BigUint64Array(1);
      if (this.raw.length < 64 * KP) {
        if (sysctl(this.mib, 3, null, need, null, 0) !== 0) return null;
        const n = Number(need[0]!);
        this.raw = new Uint8Array(n + Math.floor(n / 4) + 16 * KP);
      }
      const len = new BigUint64Array([BigInt(this.raw.length)]);
      if (sysctl(this.mib, 3, this.raw, len, null, 0) !== 0) {
        // ENOMEM: the table grew past the buffer
        if (sysctl(this.mib, 3, null, need, null, 0) !== 0) return null;
        const n = Number(need[0]!);
        this.raw = new Uint8Array(Math.max(n + Math.floor(n / 4), this.raw.length * 2));
        continue;
      }
      const dv = new DataView(this.raw.buffer, this.raw.byteOffset, this.raw.byteLength);
      const count = Math.floor(Number(len[0]!) / KP);
      const out: ProcEntry[] = new Array(count);
      for (let i = 0; i < count; i++) {
        const o = i * KP;
        const sec = Number(dv.getBigInt64(o, true));
        const usec = dv.getInt32(o + 8, true);
        out[i] = { pid: dv.getInt32(o + 40, true), ppid: dv.getInt32(o + 560, true), start_us: Math.max(sec, 0) * 1e6 + Math.max(usec, 0) };
      }
      sortProcEntries(out);
      return out;
    }
    return null;
  }

  /** proc_pid_rusage: v6 for energy, v4 before macOS 14. */
  read(pid: number): ProcUsage | null {
    const ri = this.ri;
    const rusage = this.d.libc.proc_pid_rusage;
    let v6 = true;
    if (rusage(pid, 6, ri) !== 0) {
      v6 = false;
      if (this.v6ok || rusage(pid, 4, ri) !== 0) return null;
    }
    if (v6) this.v6ok = true;
    // u64 field k after the 16-byte uuid, exact below 2^53
    const f = (k: number) => ri[4 + 2 * k]! + ri[5 + 2 * k]! * 4294967296;
    const ns = (x: number) => Math.floor((x * this.tbNum) / this.tbDen);
    return { u: ns(f(0)), s: ns(f(1)), cu: ns(f(10)), cs: ns(f(11)), rd: f(16), wr: f(17), e: v6 ? f(40) : 0, mem: f(7), has_e: v6 };
  }
}
