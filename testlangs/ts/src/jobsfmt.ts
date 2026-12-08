// Job summary files and JSON helpers shared by the daemon, reports and the
// job tracker. Mirrors parts of testlangs/zig/src/jobs.zig.
import * as sys from "./sys.ts";

/** JSON string literal, escaping like jobs.zig jsonStr. */
export function jsonStr(s: string): string {
  let out = '"';
  for (let i = 0; i < s.length; i++) {
    const ch = s.charCodeAt(i);
    if (ch === 0x22) out += '\\"';
    else if (ch === 0x5c) out += "\\\\";
    else if (ch === 0x0a) out += "\\n";
    else if (ch === 0x0d) out += "\\r";
    else if (ch === 0x09) out += "\\t";
    else if (ch < 0x20) out += "\\u" + ch.toString(16).padStart(4, "0");
    else out += s[i];
  }
  return out + '"';
}

const MAX_MONTH_TS = 253_402_300_799;

/** "YYYY-MM" (UTC) of a time, clamped to 1970..9999. */
export function monthName(ts: number): string {
  const t = sys.clamp(ts, 0, MAX_MONTH_TS);
  const d = new Date(t * 1000);
  return `${sys.pad0(d.getUTCFullYear(), 4)}-${sys.pad0(d.getUTCMonth() + 1, 2)}`;
}

export function monthStart(y: number, m: number): number {
  return Date.UTC(y, m - 1, 1) / 1000;
}

/** Summary lines (comma-joined JSON objects) of jobs ended at or after `since`. */
export function appendSummaries(dir: string, since: number | bigint): string {
  const names = (sys.listDir(dir) ?? []).filter((n) => n.length === 13 && n.endsWith(".jsonl")).sort();
  const sinceMonth = monthName(Number(since));
  const sinceB = BigInt(since);
  const parts: string[] = [];
  for (const name of names) {
    if (name.slice(0, 7) < sinceMonth) continue;
    let data: string;
    try {
      data = sys.readFile(`${dir}/${name}`, 256 << 20).toString("utf8");
    } catch {
      continue;
    }
    for (const line of data.split("\n")) {
      if (line.length < 2 || line[0] !== "{" || line[line.length - 1] !== "}") continue;
      const e = line.indexOf('"end":');
      if (e < 0) continue;
      let k = e + 6;
      while (k < line.length && /[0-9-]/.test(line[k]!)) k++;
      const end = sys.parseI64(line.slice(e + 6, k));
      if (end === null || end < sinceB) continue;
      parts.push(line);
    }
  }
  return parts.join(",");
}

// Why there are no jobs, as the TUI jobs view and `vitals jobs` say it.
/** Job tracking is off in the daemon's config. */
export const MSG_OFF = "job tracking is off on this host (jobs = false in its vitals config)";
/** The daemon predates job tracking on this OS (no `jobs` info key). */
export const MSG_OLD = "this host's vitals daemon does not track agent-coord jobs (an older version)";
/** No agent-coord state on the host: agent-coord is optional. */
export const MSG_NO_AGENT_COORD = "agent-coord not found on this host (no state.json): no jobs to track";
