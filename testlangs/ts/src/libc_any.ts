// Small libc / OS calls needed across platforms (loaded lazily per OS).
import * as fs from "node:fs";
import * as sys from "./sys.ts";

export const LOCK_EX = 2;
export const LOCK_NB = 4;

export interface FileLock {
  close(): void;
}

interface Libc {
  flock(fd: number, op: number): number;
  listen(fd: number, backlog: number): number;
  getsockname(fd: number, sa: Uint8Array, len: Uint32Array): number;
  getpeername(fd: number, sa: Uint8Array, len: Uint32Array): number;
}

let lc: Libc | null = null;
function libc(): Libc {
  if (lc) return lc;
  lc = (sys.isMacos ? (require("./darwin.ts") as typeof import("./darwin.ts")).libc : (require("./libc_linux.ts") as typeof import("./libc_linux.ts")).libc) as unknown as Libc;
  return lc;
}

/** flock(2) on a numeric fd; returns 0 on success. */
export function flock(fd: number, op: number): number {
  if (sys.isWindows) return 0;
  return libc().flock(fd, op);
}

/** Acquire a non-blocking exclusive lock on `path` (flock on Unix, LockFileEx on Windows). */
export function acquireLock(path: string): FileLock | null {
  if (sys.isWindows) {
    const w = require("./win32.ts") as typeof import("./win32.ts");
    return w.acquireFileLock(path);
  }
  const fd = fs.openSync(path, fs.constants.O_RDWR | fs.constants.O_CREAT, 0o600);
  if (flock(fd, LOCK_EX | LOCK_NB) !== 0) {
    try {
      fs.closeSync(fd);
    } catch {}
    return null;
  }
  let closed = false;
  return {
    close() {
      if (closed) return;
      closed = true;
      try {
        fs.closeSync(fd);
      } catch {}
    },
  };
}

/**
 * Bun's node:net ignores `backlog` (it listens with its own large queue).
 * Find the listening socket bound to `path` (Unix) or `port` (TCP) and call
 * listen() again with `backlog`, which resets the queue length on Linux and
 * macOS. Returns the number of sockets changed.
 */
export function setBacklog(target: { path: string } | { port: number }, backlog: number): number {
  if (sys.isWindows) return 0;
  const L = libc();
  const sa = new Uint8Array(256);
  const len = new Uint32Array(1);
  const peer = new Uint8Array(256);
  let n = 0;
  for (let fd = 0; fd < 4096; fd++) {
    len[0] = sa.length;
    if (L.getsockname(fd, sa, len) !== 0) {
      if (fd > 64 && n > 0) break;
      continue;
    }
    const fam = sys.isMacos ? sa[1]! : sa[0]! | (sa[1]! << 8);
    let match = false;
    if ("path" in target) {
      if (fam !== 1) continue;
      const end = sa.indexOf(0, 2);
      match = Buffer.from(sa.subarray(2, end < 0 ? len[0]! : Math.min(end, len[0]!))).toString("utf8") === target.path;
    } else {
      if (fam !== 2 && fam !== (sys.isMacos ? 30 : 10)) continue;
      match = ((sa[2]! << 8) | sa[3]!) === target.port;
    }
    if (!match) continue;
    len[0] = peer.length;
    if (L.getpeername(fd, peer, len) === 0) continue; // a connected client
    if (L.listen(fd, backlog) === 0) n++;
  }
  return n;
}
