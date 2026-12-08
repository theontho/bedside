// NVIDIA Management Library through dlopen("libnvidia-ml.so.1"). No process
// is ever spawned. Every symbol is optional except init/count/handle.
// Mirrors testlangs/zig/src/nvml.zig.
import * as fs from "node:fs";
import { CFunction, FFIType as T, type Pointer } from "bun:ffi";
import { dl } from "./libc_linux.ts";
import * as sys from "./sys.ts";

export const MAX_DEVS = 8;

export interface Stats {
  util: number | null;
  mem_util: number | null;
  mem_used: bigint | null;
  mem_total: bigint | null;
  power_w: number | null;
  limit_w: number | null;
  temp: number | null;
  sm_mhz: number | null;
  mem_mhz: number | null;
  reasons: bigint | null;
  fan: number | null;
  pstate: number | null;
}

export interface ProcInfo {
  pid: number;
  used: bigint;
}
export interface ProcUtil {
  pid: number;
  ts: bigint;
  sm: number;
}

type Fn = (...a: unknown[]) => number;

function cz(s: string): Buffer {
  return Buffer.from(s + "\0");
}

export class Nvml {
  devs: bigint[] = [];
  names: string[] = [];
  lastPutilTs: bigint[] = [];
  private f: Record<string, Fn | null> = {};
  private u32 = new Uint32Array(4);
  private i32 = new Int32Array(1);
  private u64 = new BigUint64Array(3);
  private h = new BigUint64Array(1);

  get n(): number {
    return this.devs.length;
  }

  /**
   * A library that found a GPU stays loaded for the life of the process.
   * As in Zig, one that finds none is shut down and unloaded: on a host with
   * NVIDIA's userspace but no NVIDIA GPU, nvmlInit's ~18 MiB would otherwise
   * stay resident in the daemon.
   */
  static load(): Nvml | null {
    // no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
    // first, which stays mapped after dlclose (as Zig)
    if (!fs.existsSync("/proc/driver/nvidia/version")) return null;
    const lib = dl.dlopen(cz("libnvidia-ml.so.1"), 1);
    if (lib === 0n) return null;
    const nv = Nvml.loadFrom(lib);
    if (nv) return nv;
    const p = dl.dlsym(lib, cz("nvmlShutdown"));
    // NOT_INITIALIZED when nvmlInit failed
    if (p !== 0n) CFunction({ ptr: Number(p) as Pointer, args: [], returns: T.i32 })();
    dl.dlclose(lib);
    return null;
  }

  private static loadFrom(lib: bigint): Nvml | null {
    const self = new Nvml();
    const sym = (names: string[], args: T[]): Fn | null => {
      for (const nm of names) {
        const p = dl.dlsym(lib, cz(nm));
        if (p !== 0n) return CFunction({ ptr: Number(p) as Pointer, args, returns: T.i32 }) as unknown as Fn;
      }
      return null;
    };
    const P = T.ptr,
      R = T.u64;
    const init = sym(["nvmlInit_v2"], []);
    const count = sym(["nvmlDeviceGetCount_v2"], [P]);
    const handle = sym(["nvmlDeviceGetHandleByIndex_v2"], [T.u32, P]);
    if (!init || !count || !handle) return null;
    const f = self.f;
    f.name = sym(["nvmlDeviceGetName"], [R, P, T.u32]);
    f.util = sym(["nvmlDeviceGetUtilizationRates"], [R, P]);
    f.mem = sym(["nvmlDeviceGetMemoryInfo"], [R, P]);
    f.power = sym(["nvmlDeviceGetPowerUsage"], [R, P]);
    f.limit = sym(["nvmlDeviceGetEnforcedPowerLimit"], [R, P]);
    f.temp = sym(["nvmlDeviceGetTemperature"], [R, T.i32, P]);
    f.clock = sym(["nvmlDeviceGetClockInfo"], [R, T.i32, P]);
    f.reasons = sym(["nvmlDeviceGetCurrentClocksEventReasons", "nvmlDeviceGetCurrentClocksThrottleReasons"], [R, P]);
    f.fan = sym(["nvmlDeviceGetFanSpeed"], [R, P]);
    f.pstate = sym(["nvmlDeviceGetPerformanceState"], [R, P]);
    f.compute = sym(["nvmlDeviceGetComputeRunningProcesses_v3", "nvmlDeviceGetComputeRunningProcesses_v2"], [R, P, P]);
    f.graphics = sym(["nvmlDeviceGetGraphicsRunningProcesses_v3", "nvmlDeviceGetGraphicsRunningProcesses_v2"], [R, P, P]);
    f.putil = sym(["nvmlDeviceGetProcessUtilization"], [R, P, P, R]);
    if (init() !== 0) return null;
    const cnt = new Uint32Array(1);
    if (count(cnt) !== 0) return null;
    for (let i = 0; i < cnt[0]! && self.devs.length < MAX_DEVS; i++) {
      const h = new BigUint64Array(1);
      if (handle(i, h) !== 0) continue;
      self.devs.push(h[0]!);
      let name = "NVIDIA GPU";
      const buf = Buffer.alloc(96);
      if (f.name && f.name(h[0]!, buf, 96) === 0) {
        const z = buf.indexOf(0);
        name = buf.toString("utf8", 0, z < 0 ? 96 : z);
      }
      if (name.startsWith("NVIDIA ")) name = name.slice(7);
      if (name.startsWith("GeForce ")) name = name.slice(8);
      self.names.push(sys.utf8Prefix(name, 63));
      self.lastPutilTs.push(0n);
    }
    if (self.devs.length === 0) return null;
    return self;
  }

  /**
   * nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it again:
   * ask the kernel to page those anonymous mappings out (MADV_PAGEOUT).
   */
  static pageOutInitMemory(): number {
    const maps = sys.readText("/proc/self/maps");
    if (maps === null) return 0;
    let prevNv = false;
    let total = 0;
    for (const l of maps.split("\n")) {
      const f = l.split(" ").filter((x) => x.length > 0);
      const range = f[0];
      if (range === undefined) continue;
      const path = f[5] ?? "";
      const dash = range.indexOf("-");
      if (dash < 0) continue;
      const lo = BigInt("0x" + range.slice(0, dash));
      const hi = BigInt("0x" + range.slice(dash + 1));
      if (path.length === 0 && prevNv && hi - lo >= 1n << 20n) {
        if (dl.madvise(lo, hi - lo, 21) === 0) total += Number(hi - lo);
      }
      prevNv = path.includes("libnvidia-ml") || path.includes("libcuda");
    }
    return total;
  }

  devName(i: number): string {
    return this.names[i]!;
  }

  read(i: number, slow: boolean): Stats {
    const h = this.devs[i]!;
    const f = this.f;
    const s: Stats = { util: null, mem_util: null, mem_used: null, mem_total: null, power_w: null, limit_w: null, temp: null, sm_mhz: null, mem_mhz: null, reasons: null, fan: null, pstate: null };
    const u = this.u32;
    if (f.util && f.util(h, u) === 0) {
      s.util = u[0]!;
      s.mem_util = u[1]!;
    }
    const m = this.u64;
    if (f.mem && f.mem(h, m) === 0) {
      s.mem_total = m[0]!;
      s.mem_used = m[2]!;
    }
    if (f.power && f.power(h, u) === 0) s.power_w = u[0]! / 1000;
    if (slow && f.limit && f.limit(h, u) === 0) s.limit_w = u[0]! / 1000;
    if (f.temp && f.temp(h, 0, u) === 0) s.temp = u[0]!;
    if (f.clock) {
      if (f.clock(h, 1, u) === 0) s.sm_mhz = u[0]!;
      if (f.clock(h, 2, u) === 0) s.mem_mhz = u[0]!;
    }
    if (f.reasons && f.reasons(h, this.h) === 0) s.reasons = this.h[0]!;
    if (slow) {
      if (f.fan && f.fan(h, u) === 0) s.fan = u[0]!;
      if (f.pstate && f.pstate(h, this.i32) === 0) s.pstate = this.i32[0]!;
    }
    return s;
  }

  /** Processes using device i (compute and graphics), VRAM in bytes. */
  processes(i: number, max: number): ProcInfo[] {
    const out: ProcInfo[] = [];
    // nvmlProcessInfo_t v2/v3: pid u32, used u64 @8, gi u32 @16, ci u32 @20 (24 bytes)
    for (const fn of [this.f.compute, this.f.graphics]) {
      if (!fn) continue;
      const room = max - out.length;
      if (room <= 0) break;
      const buf = new Uint8Array(room * 24);
      const cnt = new Uint32Array([room]);
      if (fn(this.devs[i]!, cnt, buf) !== 0) continue;
      const dv = new DataView(buf.buffer);
      for (let k = 0; k < Math.min(cnt[0]!, room); k++) out.push({ pid: dv.getUint32(k * 24, true), used: dv.getBigUint64(k * 24 + 8, true) });
    }
    return out;
  }

  /** Per-process SM utilization samples since the previous call. */
  processUtil(i: number, max: number): ProcUtil[] {
    const fn = this.f.putil;
    if (!fn) return [];
    // nvmlProcessUtilizationSample_t: pid u32, ts u64 @8, sm u32 @16, mem, enc, dec (32 bytes)
    const buf = new Uint8Array(max * 32);
    const cnt = new Uint32Array([max]);
    if (fn(this.devs[i]!, buf, cnt, this.lastPutilTs[i]!) !== 0) return [];
    const n = Math.min(cnt[0]!, max);
    const dv = new DataView(buf.buffer);
    const out: ProcUtil[] = [];
    let newest = this.lastPutilTs[i]!;
    for (let k = 0; k < n; k++) {
      const p = { pid: dv.getUint32(k * 32, true), ts: dv.getBigUint64(k * 32 + 8, true), sm: dv.getUint32(k * 32 + 16, true) };
      if (p.ts > newest) newest = p.ts;
      out.push(p);
    }
    this.lastPutilTs[i] = newest;
    return out;
  }
}
