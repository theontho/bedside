// Filesystem space: `fs.<label>.used` and `fs.<label>.size` in MiB.
// Mirrors testlangs/zig/src/fs.zig (labels, picks, ZFS pools, APFS containers).
import * as nfs from "node:fs";
import type { Registry, Sample } from "./series.ts";
import * as sys from "./sys.ts";

export const MAX_FS = 32;
const PATH_MAX = 1024;
const REFRESH_NS = 30e9;
const MIN_SIZE = 2 ** 30;
const LABEL_MAX = 80;

interface Entry {
  label: string;
  mount: string;
  key: string;
  devs: string;
  used_id: number;
  size_id: number;
  used_mib: number | null;
  size_mib: number | null;
  seen: boolean;
}

/** One mounted filesystem as listed by the OS. Sizes are bigint bytes. */
export interface Mnt {
  key: string;
  mount: string;
  zfs_pool: string | null;
  size: bigint;
  avail: bigint;
  used: bigint;
}

export interface Pick {
  key: string;
  mount: string;
  zfs: boolean;
  size: bigint;
  avail: bigint;
  label: string;
}

/** Cut to at most `n` bytes (byte semantics like the Zig fixed buffers). */
function cutBytes(s: string, n: number): string {
  const b = Buffer.from(s, "utf8");
  return b.length <= n ? s : b.subarray(0, n).toString("utf8");
}

export class Fs {
  entries: Entry[] = [];
  lastNs = 0;

  sample(reg: Registry, s: Sample, nowNs: number): void {
    if (this.lastNs === 0 || nowNs - this.lastNs >= REFRESH_NS) {
      this.lastNs = nowNs;
      try {
        this.refresh(reg);
      } catch {}
    }
    for (const e of this.entries) {
      if (!e.seen) continue;
      if (e.used_mib !== null) s.set(e.used_id, e.used_mib);
      if (e.size_mib !== null) s.set(e.size_id, e.size_mib);
    }
  }

  info(): string {
    let out = "";
    for (const e of this.entries) {
      if (!e.seen) continue;
      out += `fs.${e.label}=${e.mount}\n`;
      if (e.devs.length > 0) out += `fs.${e.label}.dev=${e.devs}\n`;
    }
    return out;
  }

  private refresh(reg: Registry): void {
    for (const e of this.entries) e.seen = false;
    const mnts = list();
    const picks = pickAll(mnts, MAX_FS);
    for (const pk of picks) {
      let e = this.entries.find((x) => x.key === pk.key);
      if (!e) {
        if (this.entries.length === MAX_FS) continue;
        let label = pk.label;
        for (let k = 2; this.entries.some((x) => x.label === label); k++) label = suffixed(pk.label, k);
        e = {
          label,
          mount: "",
          key: pk.key,
          devs: "",
          used_id: reg.add(`fs.${label}.used`, 1),
          size_id: reg.add(`fs.${label}.size`, 1),
          used_mib: null,
          size_mib: null,
          seen: false,
        };
        if (sys.isLinux) e.devs = linuxDevs(pk.key, pk.zfs);
        this.entries.push(e);
      }
      e.mount = pk.mount;
      e.seen = true;
      e.size_mib = Number(pk.size >> 20n);
      e.used_mib = Number((pk.size > pk.avail ? pk.size - pk.avail : 0n) >> 20n);
    }
  }
}

/** One pick per key (device, ZFS pool, APFS container). */
export function pickAll(mnts: Mnt[], cap: number): Pick[] {
  const out: Pick[] = [];
  for (let i = 0; i < mnts.length; i++) {
    const m = mnts[i]!;
    let done = false;
    for (let j = 0; j < i; j++) if (mnts[j]!.key === m.key) done = true;
    if (done) continue;
    let size = m.size;
    let avail = m.avail;
    let mount = m.mount;
    const blen = (s: string) => Buffer.byteLength(s);
    if (m.zfs_pool !== null) {
      let used = 0n;
      avail = 18446744073709551615n;
      for (let j = i; j < mnts.length; j++) {
        const o = mnts[j]!;
        if (o.key !== m.key) continue;
        used += o.used;
        if (o.avail < avail) avail = o.avail;
        if (blen(o.mount) < blen(mount)) mount = o.mount;
      }
      size = used + avail;
    } else {
      for (let j = i; j < mnts.length; j++) {
        const o = mnts[j]!;
        if (o.key === m.key && blen(o.mount) < blen(mount)) mount = o.mount;
      }
    }
    if (size < BigInt(MIN_SIZE) || out.length === cap) continue;
    out.push({ key: m.key, mount, zfs: m.zfs_pool !== null, size, avail, label: m.zfs_pool !== null ? sanitize(m.zfs_pool) : labelFor(mount, 1) });
  }
  uniqueLabels(out);
  return out;
}

function uniqueLabels(ps: Pick[]): void {
  for (let depth = 2; depth <= 16; depth++) {
    const hit = ps.map(() => false);
    let clash = false;
    for (let i = 0; i < ps.length; i++)
      for (let j = 0; j < ps.length; j++)
        if (i !== j && ps[i]!.label === ps[j]!.label) {
          hit[i] = !ps[i]!.zfs;
          clash = clash || hit[i]!;
        }
    if (!clash) return;
    for (let i = 0; i < ps.length; i++) if (hit[i]) ps[i]!.label = labelFor(ps[i]!.mount, depth);
  }
  // still equal (the same path): the first keeps the label, the others get
  // -2, -3, ... in order ("data", "data-2", "data-3")
  for (let i = 0; i < ps.length; i++) {
    const base = ps[i]!.label;
    const taken = (l: string) => {
      for (let j = 0; j < i; j++) if (ps[j]!.label === l) return true;
      return false;
    };
    for (let k = 2; taken(ps[i]!.label); k++) ps[i]!.label = suffixed(base, k);
  }
}

/** `base` with "-k" appended, `base` cut so the whole fits in a label: the
 * suffix is never dropped, or two filesystems would write the same series. */
export function suffixed(base: string, k: number): string {
  const suf = `-${k}`;
  return cutBytes(base, LABEL_MAX - suf.length) + suf;
}

/** The last `parts` path components joined with '-', sanitised; "/" is root. */
export function labelFor(mount: string, parts: number): string {
  if (mount === "/") return "root";
  if (/^[A-Za-z]:\\?$/.test(mount)) return mount[0]!.toLowerCase();
  const b = Buffer.from(mount, "utf8");
  let end = b.length;
  while (end > 0 && b[end - 1] === 0x2f) end--;
  const trimmed = b.subarray(0, end);
  let start = trimmed.length;
  for (let k = 0; k < parts && start > 0; k++) {
    const i = trimmed.subarray(0, start).lastIndexOf(0x2f);
    start = i >= 0 ? i : 0;
  }
  let rest = trimmed.subarray(start);
  let s0 = 0;
  while (s0 < rest.length && rest[s0] === 0x2f) s0++;
  rest = rest.subarray(s0);
  const tb: number[] = [];
  while (rest.length > 0 && tb.length < LABEL_MAX) {
    let e = rest.indexOf(0x2f);
    if (e < 0) e = rest.length;
    if (tb.length > 0 && tb.length < LABEL_MAX) tb.push(0x2d);
    const l = Math.min(e, LABEL_MAX - tb.length);
    for (let i = 0; i < l; i++) tb.push(rest[i]!);
    rest = e < rest.length ? rest.subarray(e + 1) : rest.subarray(rest.length);
  }
  return sanitizeBytes(tb);
}

function sanitizeBytes(bytes: ArrayLike<number>): string {
  let out = "";
  const n = Math.min(bytes.length, LABEL_MAX);
  for (let i = 0; i < n; i++) {
    const ch = bytes[i]!;
    const ok = (ch >= 48 && ch <= 57) || (ch >= 65 && ch <= 90) || (ch >= 97 && ch <= 122) || ch === 0x2d || ch === 0x5f;
    out += ok ? String.fromCharCode(ch) : "_";
  }
  return out.length === 0 ? "fs" : out;
}

export function sanitize(s: string): string {
  return sanitizeBytes(Buffer.from(s, "utf8"));
}

/** Undo the octal escapes /proc/self/mounts uses. Null if the path is
 * longer than PATH_MAX bytes. */
export function unescape(s: string): string | null {
  const b = Buffer.from(s, "latin1");
  const out: number[] = [];
  let i = 0;
  while (i < b.length) {
    if (out.length === PATH_MAX) return null;
    if (b[i] === 0x5c && i + 3 < b.length) {
      const t = b.toString("latin1", i + 1, i + 4);
      if (/^[0-7]{3}$/.test(t) && parseInt(t, 8) < 256) {
        out.push(parseInt(t, 8));
        i += 4;
        continue;
      }
    }
    out.push(b[i]!);
    i++;
  }
  return Buffer.from(out).toString("utf8");
}

// ------------------------------------------------------------------ Linux

const LINUX_TYPES = ["ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs", "reiserfs"];

function listLinux(): Mnt[] {
  const text = sys.readText("/proc/self/mounts");
  if (text === null) return [];
  const L = require("./libc_linux.ts") as typeof import("./libc_linux.ts");
  const out: Mnt[] = [];
  const st = new BigUint64Array(15); // struct statfs (x86_64): 120 bytes
  for (const line of text.split("\n")) {
    if (out.length === 512) break;
    const f = line.split(" ").filter((x) => x.length > 0);
    if (f.length < 3) continue;
    const dev = f[0]!,
      mntEsc = f[1]!,
      ty = f[2]!;
    if (mntEsc === "/boot" || mntEsc === "/efi" || mntEsc.startsWith("/boot/")) continue;
    if (!LINUX_TYPES.includes(ty)) continue;
    // a path too long to keep is skipped: cut, statfs would measure another
    // directory (or fail)
    const mnt = unescape(mntEsc);
    if (mnt === null) continue;
    if (L.libc.statfs(Buffer.from(mnt + "\0", "utf8"), st) !== 0) continue;
    const dv = new DataView(st.buffer);
    const bsize = dv.getBigInt64(8, true);
    const blocks = dv.getBigUint64(16, true);
    const bfree = dv.getBigUint64(24, true);
    const bavail = dv.getBigUint64(32, true);
    const frsize = dv.getBigInt64(80, true);
    const bs = BigInt.asUintN(64, frsize > 0n ? frsize : bsize);
    const isZfs = ty === "zfs";
    const slash = dev.indexOf("/");
    const pool = isZfs ? (slash >= 0 ? dev.slice(0, slash) : dev) : dev;
    if (Buffer.byteLength(pool) > PATH_MAX) continue;
    const key = cutBytes(isZfs ? pool : dev, PATH_MAX);
    out.push({
      key,
      mount: cutBytes(mnt, PATH_MAX),
      zfs_pool: isZfs ? key : null,
      size: BigInt.asUintN(64, blocks * bs),
      avail: BigInt.asUintN(64, bavail * bs),
      used: BigInt.asUintN(64, (blocks > bfree ? blocks - bfree : 0n) * bs),
    });
  }
  return out;
}

function linuxDevs(key: string, isZfs: boolean): string {
  const out: string[] = [];
  if (isZfs) {
    for (const name of sys.listDir("/sys/class/block") ?? []) {
      const dev = sys.readSmall(`/sys/class/block/${name}/dev`);
      if (dev === null) continue;
      // a udev record lists every symlink: it can pass 4 KiB
      const text = sys.readText(`/run/udev/data/b${dev.trim()}`);
      if (text === null || !zfsMemberOf(text, key)) continue;
      addDisk(out, name);
    }
    return out.join(",");
  }
  if (!key.startsWith("/dev/")) return "";
  let real: string;
  try {
    real = nfs.realpathSync(key);
  } catch {
    return "";
  }
  leaves(out, real.slice(real.lastIndexOf("/") + 1), 0);
  return out.join(",");
}

function leaves(out: string[], name: string, depth: number): void {
  if (depth > 4) return;
  const sl = sys.listDir(`/sys/class/block/${name}/slaves`);
  let any = false;
  if (sl) for (const s of sl) {
    any = true;
    leaves(out, s, depth + 1);
  }
  if (!any) addDisk(out, name);
}

function addDisk(out: string[], name: string): void {
  let disk = name;
  if (sys.exists(`/sys/class/block/${name}/partition`)) {
    try {
      const t = nfs.readlinkSync(`/sys/class/block/${name}`);
      const last = t.lastIndexOf("/");
      if (last < 0) return;
      const prev = t.lastIndexOf("/", last - 1);
      if (prev < 0) return;
      disk = t.slice(prev + 1, last);
    } catch {}
  }
  appendDisk(out, disk);
}

/** Add `disk` to the list unless it is there (or the joined list would pass
 * PATH_MAX bytes, about 100 disk names). */
export function appendDisk(out: string[], disk: string): void {
  if (disk.length === 0 || out.includes(disk)) return;
  let len = 0;
  for (const x of out) len += Buffer.byteLength(x) + 1;
  if (len + Buffer.byteLength(disk) > PATH_MAX) return;
  out.push(disk);
}

/** Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`. */
export function zfsMemberOf(text: string, pool: string): boolean {
  let typeOk = false,
    labelOk = false;
  for (const line of text.split("\n")) {
    if (line === "E:ID_FS_TYPE=zfs_member") typeOk = true;
    if (line.startsWith("E:ID_FS_LABEL=") && line.slice(14) === pool) labelOk = true;
  }
  return typeOk && labelOk;
}

// ------------------------------------------------------------------ macOS

const MNT_LOCAL = 0x1000;
const MNT_DONTBROWSE = 0x100000;
const MNT_NOWAIT = 2;
const STATFS_SIZE = 2168;

function cstr(b: Buffer, off: number, len: number): string {
  let e = b.indexOf(0, off);
  if (e < 0 || e > off + len) e = off + len;
  return b.toString("utf8", off, e);
}

function listMac(): Mnt[] {
  const d = require("./darwin.ts") as typeof import("./darwin.ts");
  const want = d.libc.getfsstat(null, 0, MNT_NOWAIT);
  if (want <= 0) return [];
  const buf = Buffer.alloc((want + 16) * STATFS_SIZE);
  const cnt = d.libc.getfsstat(buf, buf.length, MNT_NOWAIT);
  if (cnt <= 0) return [];
  const out: Mnt[] = [];
  for (let i = 0; i < cnt && out.length < 512; i++) {
    const o = i * STATFS_SIZE;
    const flags = buf.readUInt32LE(o + 64);
    if ((flags & MNT_LOCAL) === 0) continue;
    const ty = cstr(buf, o + 72, 16);
    const mnt = cstr(buf, o + 88, 1024);
    const from = cstr(buf, o + 1112, 1024);
    if (ty === "devfs" || ty === "autofs") continue;
    if (mnt.startsWith("/System/Volumes/")) continue;
    if ((flags & MNT_DONTBROWSE) !== 0 && mnt !== "/") continue;
    if (!from.startsWith("/dev/disk")) continue;
    const dn = from.slice(5);
    let e = 4;
    while (e < dn.length && dn.charCodeAt(e) >= 48 && dn.charCodeAt(e) <= 57) e++;
    const key = ty === "apfs" ? dn.slice(0, e) : dn;
    const bs = BigInt(buf.readUInt32LE(o));
    const blocks = buf.readBigUInt64LE(o + 8);
    const bfree = buf.readBigUInt64LE(o + 16);
    const bavail = buf.readBigUInt64LE(o + 24);
    out.push({ key, mount: mnt, zfs_pool: null, size: blocks * bs, avail: bavail * bs, used: (blocks > bfree ? blocks - bfree : 0n) * bs });
  }
  return out;
}

function listWindows(): Mnt[] {
  const w = require("./win32.ts") as typeof import("./win32.ts");
  const out: Mnt[] = [];
  for (const d of w.listWinDrives()) {
    const used = d.size > d.free ? d.size - d.free : 0n;
    out.push({ key: d.root, mount: d.root, zfs_pool: null, size: d.size, avail: d.avail, used });
  }
  return out;
}

function list(): Mnt[] {
  if (sys.isLinux) return listLinux();
  if (sys.isMacos) return listMac();
  if (sys.isWindows) return listWindows();
  return [];
}
