// Sensor list for the sensors panel: every temperature, fan, voltage,
// current and power reading the host exposes, grouped, plus battery details.
// Read on demand (an `n` request) and throttled; a few readings are also
// stored as series by the collectors (see docs/PROTOCOL.md). Mirrors
// testlangs/zig/src/sensors.zig.
import * as sys from "./sys.ts";

/** Group order for display. Unknown groups sort last. */
export const GROUPS = ["cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage", "current"];

export function groupRank(g: string): number {
  const i = GROUPS.indexOf(g);
  return i < 0 ? GROUPS.length : i;
}

export interface Entry {
  group: string;
  label: string;
  /** C rpm V A W % mAh Wh min cycles, or "" (count or text) */
  unit: string;
  value: number | null;
  /** upper bound for a meter: fan max rpm, critical temperature, design capacity */
  max: number | null;
  /** non-numeric value (battery state) */
  text: string;
}

function field(s: string): string {
  return s.replace(/[\t\n\r]/g, " ");
}

function fmtVal(unit: string, v: number): string {
  if (unit === "V" || unit === "A") return sys.fmtD(v, 3);
  if (unit === "W" || unit === "C") return sys.fmtD(v, 2);
  return sys.fmtD(v, 0);
}

/** group TAB label TAB unit TAB value [TAB max]; nothing for a missing value. */
export function row(group: string, label: string, unit: string, value: number | null, max: number | null): string {
  if (value === null || !Number.isFinite(value)) return "";
  let s = `${field(group)}\t${field(label)}\t${field(unit)}\t${fmtVal(unit, value)}`;
  if (max !== null && Number.isFinite(max) && max > 0) s += `\t${fmtVal(unit, max)}`;
  return s + "\n";
}

/** A text value (unit empty): "battery TAB State TAB TAB charging". */
export function textRow(group: string, label: string, text: string): string {
  return `${field(group)}\t${field(label)}\t\t${field(text)}\n`;
}

/** Parse an `N` payload: `key=value` header lines up to an empty line, then
 * rows (at most `max`). */
export function parse(text: string, max: number): Entry[] {
  const out: Entry[] = [];
  const lines = text.split("\n");
  let i = 0;
  while (i < lines.length && lines[i]!.length > 0) i++;
  for (i++; i < lines.length; i++) {
    if (out.length === max) break;
    const line = lines[i]!;
    if (line.length === 0) continue;
    const f = line.split("\t");
    if (f.length < 4) continue;
    const e: Entry = { group: f[0]!, label: f[1]!, unit: f[2]!, value: null, max: null, text: "" };
    const v = sys.parseFloatZ(f[3]!);
    e.value = v !== null && Number.isFinite(v) ? v : null;
    if (e.value === null) e.text = f[3]!;
    if (f.length > 4) e.max = sys.parseFloatZ(f[4]!);
    out.push(e);
  }
  return out;
}

// ---------------------------------------------------------------- battery

/** Battery details (macOS AppleSmartBattery, Linux power_supply). */
export interface Battery {
  pct: number | null;
  state: string;
  cycles: number | null;
  design_cycles: number | null;
  health: number | null;
  full_mah: number | null;
  design_mah: number | null;
  full_wh: number | null;
  design_wh: number | null;
  watts: number | null;
  volts: number | null;
  amps: number | null;
  temp: number | null;
  minutes: number | null;
  adapter_w: number | null;
}

export function emptyBattery(): Battery {
  return { pct: null, state: "", cycles: null, design_cycles: null, health: null, full_mah: null, design_mah: null, full_wh: null, design_wh: null, watts: null, volts: null, amps: null, temp: null, minutes: null, adapter_w: null };
}

export function batteryRows(b: Battery): string {
  const g = "battery";
  let s = row(g, "Charge", "%", b.pct, 100);
  if (b.state.length > 0) s += textRow(g, "State", b.state);
  s += row(g, "Health", "%", b.health, 100);
  s += row(g, "Cycles", "cycles", b.cycles, b.design_cycles);
  s += row(g, "Full charge", "mAh", b.full_mah, b.design_mah);
  s += row(g, "Full charge", "Wh", b.full_wh, b.design_wh);
  s += row(g, "Power", "W", b.watts, null);
  s += row(g, "Voltage", "V", b.volts, null);
  s += row(g, "Current", "A", b.amps, null);
  s += row(g, "Temperature", "C", b.temp, null);
  s += row(g, b.watts !== null && b.watts > 0 ? "Time to full" : "Time left", "min", b.minutes, null);
  s += row(g, "Adapter", "W", b.adapter_w, null);
  return s;
}

/** Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines). */
export function parseUevent(text: string): Battery {
  const b = emptyBattery();
  let st = "";
  let enNow: number | null = null;
  let chNow: number | null = null;
  let cur: number | null = null;
  let pw: number | null = null;
  const div = (x: number | null, d: number) => (x === null ? null : x / d);
  for (const line of text.split("\n")) {
    const eq = line.indexOf("=");
    if (eq < 0 || !line.startsWith("POWER_SUPPLY_")) continue;
    const k = line.slice(13, eq);
    const v = line.slice(eq + 1);
    const x = sys.parseFloatZ(v);
    switch (k) {
      case "STATUS":
        st = v;
        break;
      case "CAPACITY":
        b.pct = x;
        break;
      case "CYCLE_COUNT":
        b.cycles = x;
        break;
      case "ENERGY_FULL":
        b.full_wh = div(x, 1e6);
        break;
      case "ENERGY_FULL_DESIGN":
        b.design_wh = div(x, 1e6);
        break;
      case "ENERGY_NOW":
        enNow = div(x, 1e6);
        break;
      case "CHARGE_FULL":
        b.full_mah = div(x, 1e3);
        break;
      case "CHARGE_FULL_DESIGN":
        b.design_mah = div(x, 1e3);
        break;
      case "CHARGE_NOW":
        chNow = div(x, 1e3);
        break;
      case "POWER_NOW":
        pw = div(x, 1e6);
        break;
      case "CURRENT_NOW":
        cur = div(x, 1e6);
        break;
      case "VOLTAGE_NOW":
        b.volts = div(x, 1e6);
        break;
      case "TEMP":
        b.temp = div(x, 10);
        break;
    }
  }
  b.state = st === "Charging" ? "charging" : st === "Discharging" ? "discharging" : st === "Full" ? "full" : st === "Not charging" ? "not charging" : "";
  const sign = b.state === "discharging" ? -1 : 1;
  if (pw === null && cur !== null && b.volts !== null) pw = cur * b.volts;
  if (pw !== null) b.watts = sign * Math.abs(pw);
  if (cur !== null) b.amps = sign * Math.abs(cur);
  if (b.full_wh !== null && b.design_wh !== null && b.design_wh > 0) b.health = (100 * b.full_wh) / b.design_wh;
  else if (b.full_mah !== null && b.design_mah !== null && b.design_mah > 0) b.health = (100 * b.full_mah) / b.design_mah;
  // time left from energy (or charge) and the current draw
  if (b.watts !== null && Math.abs(b.watts) > 0.05) {
    const w = b.watts;
    if (enNow !== null) {
      const full = b.full_wh ?? enNow;
      b.minutes = (60 * (w < 0 ? enNow : Math.max(full - enNow, 0))) / Math.abs(w);
    } else if (chNow !== null && b.amps !== null && Math.abs(b.amps) > 0.001) {
      const a = b.amps;
      const full = b.full_mah ?? chNow;
      b.minutes = (60 * (a < 0 ? chNow : Math.max(full - chNow, 0))) / 1000 / Math.abs(a);
    }
  }
  if (b.state.length === 0 && b.pct === null) return emptyBattery();
  return b;
}

/** Linux batteries: the first power_supply of type Battery (uevent). */
export function linuxBattery(root = "/sys/class/power_supply"): Battery | null {
  const names = sys.listDir(root);
  if (!names) return null;
  for (const name of names) {
    if (sys.readSmall(`${root}/${name}/type`) !== "Battery") continue;
    const text = sys.readText(`${root}/${name}/uevent`);
    if (text === null) continue;
    const b = parseUevent(text);
    if (b.pct !== null || b.state.length > 0) return b;
  }
  return null;
}

// ---------------------------------------------------------------- Linux hwmon

/** Group of an hwmon chip by its driver name. */
export function chipGroup(name: string): string {
  const sw = (p: string) => name.startsWith(p);
  if (name === "k10temp" || name === "zenpower" || name === "coretemp" || name === "cpu_thermal" || sw("x86_pkg")) return "cpu";
  if (name === "amdgpu" || name === "radeon" || name === "nouveau" || name === "i915" || name === "xe") return "gpu";
  if (name === "nvme" || name === "drivetemp") return "drives";
  if (name === "spd5118" || name === "jc42") return "memory";
  if (sw("BAT") || name === "battery") return "battery";
  if (sw("nct") || sw("it8") || sw("w83") || sw("f71") || sw("asus") || name === "gigabyte_wmi" || name === "dell_smm" || name === "thinkpad" || sw("applesmc")) return "board";
  return "other";
}

export const Kind = { temp: 0, fan: 1, in: 2, curr: 3, power: 4 } as const;
const KIND_PREFIX = ["temp", "fan", "in", "curr", "power"];
export const KIND_UNIT = ["C", "rpm", "V", "A", "W"];
const KIND_DIV = [1000, 1, 1000, 1000, 1e6];

/** "temp3_input" -> (temp, 3); also power1_average. */
export function hwmonFile(name: string): { kind: number; n: number } | null {
  const us = name.indexOf("_");
  if (us < 0) return null;
  const suffix = name.slice(us + 1);
  if (suffix !== "input" && suffix !== "average") return null;
  for (let k = 0; k < KIND_PREFIX.length; k++) {
    const p = KIND_PREFIX[k]!;
    if (!name.startsWith(p)) continue;
    const digits = name.slice(p.length, us);
    if (digits.length === 0) continue;
    const n = sys.parseU32(digits);
    if (n === null) continue;
    // power: prefer *_input, *_average only when no input exists (checked by the caller)
    if (suffix !== "input" && k !== Kind.power) return null;
    return { kind: k, n };
  }
  return null;
}

/** A plausible reading (absent sensors report 0, -273 or huge values). */
export function plausible(kind: number, v: number): boolean {
  switch (kind) {
    case Kind.temp:
      return v > -40 && v < 200 && v !== 0;
    case Kind.fan:
      return v >= 0 && v < 30000;
    case Kind.in:
      return v > -100 && v < 1000;
    case Kind.curr:
      return v > -1000 && v < 1000;
  }
  return v >= 0 && v < 5000;
}

export interface Item {
  fd: number;
  kind: number;
  group: string;
  label: string;
  max: number | null;
  /** nvme / drivetemp: device commands, every 10 s */
  slow: boolean;
  board: boolean;
  /** read periodically by the collector (t.board, fan.N) */
  stored: boolean;
  value: number | null;
}

/** Every hwmon reading (Linux), read on demand at most every 2 s (drive
 * sensors every 10 s). */
export class Hwmon {
  items: Item[] = [];
  scanNs = 0;
  readNs = 0;
  slowNs = 0;
  private rb = Buffer.alloc(32);

  constructor(public root = "/sys/class/hwmon") {}

  close(): void {
    for (const it of this.items) sys.closeFd(it.fd);
    this.items = [];
  }

  scan(): void {
    this.close();
    const names = (sys.listDir(this.root) ?? []).slice(0, 64).map((x) => x.slice(0, 15));
    // hwmonN in numeric order, so the list order is stable
    names.sort((a, b) => (a.length !== b.length ? a.length - b.length : a < b ? -1 : a > b ? 1 : 0));
    for (const hw of names) this.scanChip(hw);
  }

  private scanChip(hw: string): void {
    const chipRaw = sys.readSmall(`${this.root}/${hw}/name`);
    if (chipRaw === null) return;
    let chip = chipRaw.slice(0, 64);
    const group = chipGroup(chip);
    // a drive's sensors are named after the drive (nvme0, sda)
    if (chip === "nvme") {
      try {
        const t = require("node:fs").readlinkSync(`${this.root}/${hw}/device`) as string;
        const base = t.slice(t.lastIndexOf("/") + 1);
        if (base.startsWith("nvme")) chip = base.slice(0, 64);
      } catch {}
    } else if (chip === "drivetemp") {
      const disks = sys.listDir(`${this.root}/${hw}/device/block`);
      if (disks && disks.length > 0) chip = disks[0]!.slice(0, 64);
    }
    const dir = `${this.root}/${hw}`;
    const files = (sys.listDir(dir) ?? []).filter((f) => f.length < 24 && hwmonFile(f) !== null).slice(0, 128);
    files.sort((a, b) => {
      const fa = hwmonFile(a)!;
      const fb = hwmonFile(b)!;
      if (fa.kind !== fb.kind) return fa.kind - fb.kind;
      if (fa.n !== fb.n) return fa.n - fb.n;
      // *_input before *_average
      const ia = a.endsWith("_input"),
        ib = b.endsWith("_input");
      return ia === ib ? 0 : ia ? -1 : 1;
    });
    files.forEach((f, fi) => {
      const hf = hwmonFile(f)!;
      // power: skip *_average when *_input of the same sensor exists
      if (hf.kind === Kind.power && f.endsWith("_average") && fi > 0) {
        const pf = hwmonFile(files[fi - 1]!);
        if (pf && pf.kind === Kind.power && pf.n === hf.n) return;
      }
      const fd = sys.openRead(`${dir}/${f}`);
      if (fd < 0) return;
      const g = hf.kind === Kind.fan && group !== "gpu" ? "fans" : hf.kind === Kind.in ? (group === "gpu" ? group : "voltage") : hf.kind === Kind.curr ? (group === "gpu" ? group : "current") : group;
      const pre = KIND_PREFIX[hf.kind]!;
      const lab = sys.readSmall(`${dir}/${pre}${hf.n}_label`);
      let text = lab !== null ? (lab.length > 0 ? `${chip} ${lab}` : chip) : `${chip} ${pre}${hf.n}`;
      if (sys.byteLen(text) > 64) text = chip;
      const maxName = hf.kind === Kind.temp ? "crit" : hf.kind === Kind.power ? "cap" : "max";
      let max: number | null = null;
      const ms = sys.readSmall(`${dir}/${pre}${hf.n}_${maxName}`);
      if (ms !== null) {
        const m = sys.parseFloatZ(ms);
        if (m !== null && m > 0) max = m / KIND_DIV[hf.kind]!;
      }
      const board = group === "board" && hf.kind === Kind.temp;
      this.items.push({
        fd,
        kind: hf.kind,
        group: g,
        label: sys.utf8Prefix(text, 64),
        max,
        slow: group === "drives",
        board,
        stored: board || (hf.kind === Kind.fan && g === "fans"),
        value: null,
      });
    });
  }

  /** Read every item for the panel (scan first if needed), at most every
   * 2 s; drive sensors (device commands) at most every 10 s. */
  refreshAll(nowNs: number): void {
    if (this.scanNs === 0) {
      this.scan();
      this.scanNs = nowNs;
    }
    if (this.readNs !== 0 && nowNs - this.readNs < 2e9) return;
    this.readNs = nowNs;
    const slow = this.slowNs === 0 || nowNs - this.slowNs >= 10e9;
    if (slow) this.slowNs = nowNs;
    for (const it of this.items) {
      if (it.slow && !slow && it.value !== null) continue;
      this.readItem(it);
    }
  }

  /** Read only the items kept as series (board temperatures, fans). */
  refreshStored(): void {
    for (const it of this.items) if (it.stored) this.readItem(it);
  }

  valueAt(i: number): number | null {
    return i < this.items.length ? this.items[i]!.value : null;
  }

  private readItem(it: Item): void {
    const n = sys.preadAll(it.fd, this.rb);
    if (n === null) {
      it.value = null;
      return;
    }
    const x = sys.parseFloatZ(this.rb.toString("latin1", 0, n).replace(/^[ \n]+|[ \n]+$/g, ""));
    if (x === null) {
      it.value = null;
      return;
    }
    const v = x / KIND_DIV[it.kind]!;
    it.value = plausible(it.kind, v) ? v : null;
  }

  write(): string {
    let s = "";
    for (const it of this.items) s += row(it.group, it.label, KIND_UNIT[it.kind]!, it.value, it.max);
    return s;
  }

  /** Hottest motherboard temperature (t.board), from the last refresh. */
  boardMax(): number | null {
    let m: number | null = null;
    for (const it of this.items) if (it.board && it.value !== null) m = m === null ? it.value : Math.max(m, it.value);
    return m;
  }
}

// ---------------------------------------------------------------- macOS SMC keys

/** Group and descriptive label prefix of an Apple Silicon SMC key. Key
 * meanings beyond these prefixes are model-specific and undocumented, so
 * labels keep the raw key ("P-core Tp01"). */
export function smcGroup(key: string): { group: string; what: string } | null {
  if (key.length !== 4) return null;
  const k1 = key[1]!;
  switch (key[0]) {
    case "T":
      if (key.slice(2) === "0P" && k1 === "s") return { group: "other", what: "Palm rest" };
      switch (k1) {
        case "p":
          return { group: "cpu", what: "P-core" };
        case "e":
          return { group: "cpu", what: "E-core" };
        case "C":
          return { group: "cpu", what: "CPU" };
        case "g":
        case "G":
          return { group: "gpu", what: "GPU" };
        case "m":
          return { group: "memory", what: "Memory" };
        case "s":
        case "S":
          return { group: "soc", what: "SoC" };
        case "B":
          return { group: "battery", what: "Battery" };
        case "H":
          return { group: "drives", what: "SSD" };
        case "a":
          return { group: "other", what: "Airflow" };
        case "W":
          return { group: "other", what: "Wi-Fi" };
      }
      return { group: "other", what: "" };
    case "P":
      return { group: "power", what: smcPowerName(key) };
    case "V":
      return { group: "voltage", what: key === "VD0R" ? "DC in" : "" };
    case "I":
      return { group: "current", what: key === "ID0R" ? "DC in" : "" };
  }
  return null;
}

function smcPowerName(key: string): string {
  const names: Record<string, string> = { PSTR: "System total", PDTR: "DC in", PPBR: "Battery", PDBR: "Display", PBwo: "Display" };
  return names[key] ?? "";
}
