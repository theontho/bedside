// Development commands: bench-sample and bench-jobs. Mirrors testlangs/zig/src/main.zig.
import * as collect from "./collect.ts";
import type { Config } from "./config.ts";
import type { Args } from "./main.ts";
import { MISSING, Registry, Sample } from "./series.ts";
import * as sys from "./sys.ts";

function intOpt(args: Args, name: string, dflt: number): number {
  const v = args.opt(name);
  if (v === null) return dflt;
  const n = sys.parseUsize(v);
  return n === null ? dflt : n;
}

function cpuUs(): number {
  const u = process.cpuUsage();
  return u.user + u.system;
}

/** CPU and wall time per collector sample, plus every series' last value. */
export async function benchSample(args: Args): Promise<void> {
  const n = intOpt(args, "-n", 20);
  const pause = intOpt(args, "--sleep-ms", 100);
  const reg = new Registry();
  const col = await collect.create(reg);
  const s = new Sample();
  s.reset(reg.count(), sys.now());
  col.sample(s);
  const prof = await collect.profile();
  prof.set(true);
  const t0 = sys.monoNs();
  const r0 = cpuUs();
  for (let i = 0; i < n; i++) {
    await sys.sleepMs(pause);
    s.reset(reg.count(), sys.now());
    col.sample(s);
  }
  const el = sys.monoNs() - t0 - n * pause * 1e6;
  const out = new sys.Out();
  const cpu = cpuUs() - r0;
  const nn = Math.max(n, 1);
  out.print(`${reg.count()} series, ${n} samples, avg ${Math.floor(el / nn / 1000)} us/sample wall, ${Math.floor(cpu / nn)} us/sample CPU\n`);
  if (sys.isMacos) prof.ns.forEach((ns, i) => out.print(`  ${prof.names[i]}: ${Math.floor(ns / (n + 1) / 1000)} us\n`));
  if (sys.isLinux) {
    const names = ["temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"];
    names.forEach((nm, i) => out.print(`  ${sys.padL(nm, 9)} ${Math.floor(prof.ns[i]! / nn / 1000)} us\n`));
  }
  reg.list.forEach((sr, i) => {
    const v = s.get(i);
    out.print(v === MISSING ? `${sr.name}=-  ` : `${sr.name}=${v}/${sr.scale}  `);
  });
  out.print("\n");
  out.flush();
  col.close();
}

/** CPU per job-tracker tick, by phase (uses --data for job files). */
export async function benchJobs(cfg: Config, args: Args): Promise<void> {
  if (!sys.isLinux) throw new Error("Unsupported");
  const jobs = await import("./jobs.ts");
  const n = intOpt(args, "-n", 20);
  const reg = new Registry();
  const col = await collect.create(reg);
  const s = new Sample();
  const tr = new jobs.Tracker(cfg, col);
  let t = sys.now();
  t -= sys.mod(t, 2);
  for (let i = 0; i < 2; i++) {
    s.reset(reg.count(), sys.now());
    col.sample(s);
    tr.tick(t, col);
    t += 2;
    await sys.sleepMs(1000);
  }
  jobs.profNs.fill(0);
  for (let i = 0; i < n; i++) {
    await sys.sleepMs(2000);
    s.reset(reg.count(), sys.now());
    col.sample(s);
    tr.tick(t, col);
    t += 2;
  }
  const out = new sys.Out();
  let total = 0;
  const nn = Math.max(n, 1);
  jobs.profNs.forEach((ns, i) => {
    out.print(`${jobs.profNames[i]}: ${Math.floor(ns / nn / 1000)} us/tick\n`);
    total += ns;
  });
  out.print(`total: ${Math.floor(total / nn / 1000)} us/tick (${tr.jobs.length} jobs)\n`);
  out.flush();
  tr.close();
  col.close();
}
