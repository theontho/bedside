// Series registry and naming conventions (units, display, thresholds).
import { MISSING } from "./codec.ts";
export { MISSING };

export interface Series {
  name: string;
  scale: number;
}

export class Registry {
  list: Series[] = [];
  private index = new Map<string, number>();
  /** Bumped whenever a series is added (clients resend the directory). */
  generation = 0;

  count(): number {
    return this.list.length;
  }
  find(name: string): number | null {
    const i = this.index.get(name);
    return i === undefined ? null : i;
  }
  /** Return the id for `name`, adding it when new. */
  add(name: string, scale: number): number {
    const id = this.index.get(name);
    if (id !== undefined) return id;
    this.list.push({ name, scale });
    this.index.set(name, this.list.length - 1);
    this.generation = (this.generation + 1) >>> 0;
    return this.list.length - 1;
  }
  get(id: number): Series {
    return this.list[id]!;
  }
}

/** A sample: one value per registry id (MISSING when not measured). */
export class Sample {
  t = 0;
  vals: number[] = [];
  reset(n: number, t: number): void {
    const v = this.vals;
    v.length = n;
    for (let i = 0; i < n; i++) v[i] = MISSING;
    this.t = t;
  }
  set(id: number, v: number): void {
    while (id >= this.vals.length) this.vals.push(MISSING);
    this.vals[id] = v;
  }
  /** Store a real value: stored = round(v * scale). */
  setF(id: number, scale: number, v: number): void {
    if (!Number.isFinite(v)) return;
    let x = v * scale;
    if (x < -2e9) x = -2e9;
    else if (x > 2e9) x = 2e9;
    this.set(id, x < 0 ? -Math.round(-x) : Math.round(x));
  }
  get(id: number): number {
    return id < this.vals.length ? this.vals[id]! : MISSING;
  }
}

export type Unit = "pct" | "mib" | "kibps" | "watts" | "celsius" | "count" | "mhz" | "load" | "ratio" | "mbytes" | "rpm" | "none";

/** Infer a display unit from a series name. */
export function unitOf(name: string): Unit {
  const sw = (p: string) => name.startsWith(p);
  const ew = (p: string) => name.endsWith(p);
  if (sw("p.") || name === "batt.w") return "watts";
  if (sw("fan.")) return "rpm";
  if (sw("t.") || ew(".temp")) return "celsius";
  if (sw("n.") && (ew(".rxtot") || ew(".txtot"))) return "mib";
  if (name === "cpu.mhz") return "mhz";
  if (sw("n.") || (sw("d.") && (ew(".r") || ew(".w")))) return "kibps";
  if (sw("d.") && ew(".u")) return "pct";
  if (sw("mem.") || sw("swap.used") || sw("swap.total") || sw("zram.") || name === "arc.size") return "mib";
  if (sw("g") && (ew(".mem") || ew(".memt"))) return "mib";
  if (sw("g") && (ew(".pw") || ew(".pl"))) return "watts";
  if (sw("g") && ew(".t")) return "celsius";
  if (sw("g") && (ew(".sm") || ew(".mclk"))) return "mhz";
  if (name === "load1" || name === "load5" || name === "load15") return "load";
  if (sw("cpu") || sw("c.") || sw("psi.") || name === "arc.hit" || ew(".u") || ew(".mu") || name === "batt") return "pct";
  return "count";
}

export function unitSuffix(u: Unit): string {
  switch (u) {
    case "pct":
      return "%";
    case "mib":
      return "MiB";
    case "kibps":
      return "KiB/s";
    case "watts":
      return "W";
    case "celsius":
      return "C";
    case "mhz":
      return "MHz";
    case "mbytes":
      return "MB";
    case "rpm":
      return "rpm";
    default:
      return "";
  }
}

/** Default "% time at or above" thresholds for summary. */
export function defaultThreshold(name: string): number | null {
  if (name === "cpu") return 90;
  if (name === "t.cpu") return 85;
  if (name.startsWith("g") && name.endsWith(".t")) return 80;
  if (name.startsWith("g") && name.endsWith(".u")) return 90;
  if (name.startsWith("psi.mem")) return 10;
  if (name.startsWith("psi.io")) return 20;
  if (name.startsWith("d.") && name.endsWith(".u")) return 90;
  return null;
}
