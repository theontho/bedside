// Platform collector selection (Linux or macOS), loaded lazily so each OS
// only dlopens its own libraries.
import type { Registry, Sample } from "./series.ts";
import * as sys from "./sys.ts";

export interface Shared {
  dt_s: number;
  busy_us: number;
  pkg_w: number | null;
  gpu_w: (number | null)[];
}

export interface Collector {
  shared: Shared;
  sample(s: Sample): void;
  info(): string;
  /** Sensor list for the sensors panel (`N` rows, see docs/PROTOCOL.md). */
  sensorList(s: Sample): string;
  close(): void;
}

export async function create(reg: Registry): Promise<Collector> {
  if (sys.isMacos) return new (await import("./collect_macos.ts")).Mac(reg);
  if (sys.isLinux) return new (await import("./collect_linux.ts")).Linux(reg);
  if (sys.isWindows) return new (await import("./collect_windows.ts")).Win(reg);
  throw new Error("Unsupported");
}

export async function profile(): Promise<{ ns: number[]; names: string[]; set: (v: boolean) => void }> {
  const m = sys.isMacos
    ? await import("./collect_macos.ts")
    : sys.isWindows
      ? await import("./collect_windows.ts")
      : await import("./collect_linux.ts");
  return { ns: m.profNs, names: m.profNames, set: m.setProfile };
}
