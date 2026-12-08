// Whole-machine ("wall") power from the recorded series. Mirrors testlangs/zig/src/energy.zig.
export type Method = "plug" | "system" | "estimate";
export interface Wall {
  w: number;
  method: Method;
}
export interface Params {
  baseline_watts: number;
  psu_efficiency: number;
}

/** `get(name)` gives the real value of a series; `names` lists the series present. */
export function wall(get: (name: string) => number | null, names: string[], p: Params): Wall | null {
  const pw = get("p.wall");
  if (pw !== null) return { w: pw, method: "plug" };
  const ps = get("p.sys");
  if (ps !== null) return { w: ps, method: "system" };
  let parts: number | null = null;
  const apu = get("p.apu");
  const cpu = get("p.cpu");
  if (apu !== null) parts = apu;
  else if (cpu !== null) parts = cpu + (get("p.gpu") ?? 0) + (get("p.ane") ?? 0) + (get("p.dram") ?? 0);
  else {
    const pkg = get("p.pkg");
    if (pkg !== null) parts = pkg;
    for (const n of names) {
      if (!isGpuPower(n)) continue;
      const w = get(n);
      if (w !== null) parts = (parts ?? 0) + w;
    }
  }
  if (parts === null) return null;
  return { w: (parts + p.baseline_watts) / Math.max(p.psu_efficiency, 0.1), method: "estimate" };
}

/** gN.pw (NVIDIA) and aN.pw (discrete AMD). */
export function isGpuPower(n: string): boolean {
  if (n.length < 5 || !(n[0] === "g" || n[0] === "a")) return false;
  const c = n.charCodeAt(1);
  if (c < 48 || c > 57) return false;
  return n.endsWith(".pw");
}

const FIXED = ["p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg"];
/** The series `wall` may read, for a query. */
export function inputs(names: string[]): string[] {
  return names.filter((n) => isGpuPower(n) || FIXED.includes(n));
}

export function methodText(m: Method): string {
  switch (m) {
    case "plug":
      return "measured at the wall (smart plug)";
    case "system":
      return "whole machine (battery controller)";
    case "estimate":
      return "estimated: (measured parts + baseline) / PSU efficiency";
  }
}
