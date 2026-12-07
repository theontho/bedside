// TUI (work in progress).
import type { Config } from "./config.ts";
export const MODE_SPAN = [0, 0, 0, 0, 0];
export interface TuiOptions {
  dumpAnsi: boolean;
  dumpSpec: string | null;
  dumpZoom: number;
  dumpJobs: boolean;
  styleOverride: string | null;
  privacy: number;
  fleetStart: boolean;
}
export async function main(_cfg: Config, _host: string | null, _opts: TuiOptions): Promise<void> {
  throw new Error("Unsupported");
}
