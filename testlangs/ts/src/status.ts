// `vitals status`, `vitals fsck` and `chunk-stats`. Mirrors testlangs/zig/src/status.zig.
import { MISSING } from "./codec.ts";
import * as proto from "./proto.ts";
import * as store from "./store.ts";
import type { Config } from "./config.ts";
import * as sys from "./sys.ts";
import { fmtD, padL, padR } from "./sys.ts";

interface TierUse {
  files: number;
  bytes: number;
  oldest: bigint;
  full_bytes: number;
  full_files: number;
}

function tierUse(root: string, tier: store.Tier, now: number): TierUse {
  const dir = store.tierDir(root, tier.name);
  const starts = store.listChunksBig(dir);
  const u: TierUse = { files: starts.length, bytes: 0, oldest: 0n, full_bytes: 0, full_files: 0 };
  starts.forEach((s, i) => {
    const size = sys.fileSize(`${dir}/${s}.vch`) ?? 0;
    u.bytes += size;
    if (i === 0) u.oldest = s;
    let end = s + BigInt(tier.chunk_secs);
    if (end > sys.I64_MAX) end = sys.I64_MAX;
    if (end <= BigInt(now) && i > 0) {
      u.full_bytes += size;
      u.full_files++;
    }
  });
  return u;
}

export async function status(cfg: Config): Promise<void> {
  const out = new sys.Out();
  const now = sys.now();
  let cn: proto.Conn | null = null;
  try {
    cn = await proto.Conn.connect(cfg.socket);
  } catch {}
  if (cn) {
    cn.send(proto.frame(proto.Req.info));
    let info = "";
    try {
      info = Buffer.from(await cn.await(proto.Resp.info, 3000)).toString("utf8");
    } catch {}
    cn.close();
    out.write(`daemon     running (${cfg.socket})\n`);
    for (const line of info.split("\n")) if (line.length > 0) out.write(`  ${line}\n`);
  } else out.write(`daemon     not running (no answer on ${cfg.socket})\n`);
  out.write(`data       ${cfg.data_dir}\n`);
  const w = sys.fileSize(`${cfg.data_dir}/wal`);
  if (w !== null) out.write(`wal        ${sys.humanBytes(w)}\n`);
  let projected = 0;
  out.write(`${padL("tier", 6)} ${padR("files", 6)} ${padR("size", 11)} ${padR("per day", 12)} ${padR("oldest", 17)}  retention\n`);
  for (const t of [cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15]) {
    const u = tierUse(cfg.data_dir, t, now);
    const perDay = u.full_files > 0 ? ((u.full_bytes / u.full_files) * 86400.0) / t.chunk_secs : 0;
    const retDays = Math.floor(t.retention / 86400);
    projected += perDay * retDays;
    out.write(`${padL(t.name, 6)} ${padR(String(u.files), 6)} ${padR(sys.humanBytes(u.bytes), 11)} ${padR(u.full_files > 0 ? sys.humanBytes(perDay) : "-", 12)} ${padR(u.files > 0 ? sys.fmtLocal(Number(u.oldest)) : "-", 17)}  ${retDays}d\n`);
  }
  out.write(`full-retention projection: ${sys.humanBytes(projected)} (from complete chunks so far)\n`);
  const jdir = `${cfg.data_dir}/jobs`;
  const names = sys.listDir(jdir);
  if (names && names.length > 0) {
    let jbytes = 0;
    for (const n of names) jbytes += sys.fileSize(`${jdir}/${n}`) ?? 0;
    out.write(`jobs       ${names.length} files, ${sys.humanBytes(jbytes)}\n`);
  }
  out.flush();
}

/** Verify every chunk file. Returns the bad count. */
export function fsck(cfg: Config): number {
  const out = new sys.Out();
  let bad = 0;
  let total = 0;
  for (const t of [cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15]) {
    const dir = store.tierDir(cfg.data_dir, t.name);
    const starts = store.listChunksBig(dir);
    let nseries = 0;
    for (const s of starts) {
      total++;
      let data: Buffer;
      try {
        data = store.readChunk(dir, s);
      } catch {
        out.write(`${dir}/${s}.vch: unreadable\n`);
        bad++;
        continue;
      }
      let ok = false;
      try {
        const cr = store.ChunkReader.open(data);
        if (cr.startBig !== s || cr.interval !== t.interval || cr.slots !== store.tierSlots(t)) {
          out.write(`${dir}/${s}.vch: header does not match tier (interval ${cr.interval}, slots ${cr.slots})\n`);
        }
        const cols = [0, 1, 2, 3].map(() => new Float64Array(cr.slots));
        for (let e = cr.next(); e; e = cr.next()) {
          store.decodeEntry(e, cols.slice(0, e.ncols));
          nseries++;
        }
        ok = cr.seen === cr.nseries;
      } catch {
        ok = false;
      }
      if (!ok) {
        out.write(`${dir}/${s}.vch: CORRUPT\n`);
        bad++;
      }
    }
    out.write(`${padL(t.name, 4)} ${starts.length} chunks, ${nseries} series columns checked\n`);
  }
  out.write(`${total - bad} of ${total} chunk files OK\n`);
  out.flush();
  return bad;
}

export function chunkStats(path: string): void {
  const data = sys.readFile(path, 256 << 20);
  const cr = store.ChunkReader.open(data);
  const out = new sys.Out();
  const cols = [0, 1, 2, 3].map(() => new Float64Array(cr.slots));
  let total = 0;
  for (let e = cr.next(); e; e = cr.next()) {
    store.decodeEntry(e, cols.slice(0, e.ncols));
    let present = 0;
    let runs = 0;
    let prev = MISSING;
    for (const v of cols[0]!) {
      if (v !== MISSING) present++;
      if (v !== prev) runs++;
      prev = v;
    }
    const mode = e.body.length > 0 ? e.body[0]! : 0;
    out.write(`${padL(e.name, 20)} ${padR(String(e.body.length), 6)} B  ${padR(String(present), 5)} present  ${padR(String(runs), 5)} changes  ${fmtD((e.body.length * 8) / Math.max(present, 1), 2)} bits/value  mode ${mode}\n`);
    total += e.body.length;
  }
  out.write(`total ${total} B of ${data.length} (header+names ${data.length - total})\n`);
  out.flush();
}
