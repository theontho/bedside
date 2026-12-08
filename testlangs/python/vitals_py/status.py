"""`vitals status`, `vitals fsck` and `chunk-stats`."""
from __future__ import annotations

import os

from . import proto, store, util
from .codec import MISSING, Corrupt
from .config import Config
from .util import Out, human_bytes, sat64, zfmt, zpad


def _tier_use(root: str, tier: store.Tier, now: int) -> tuple[int, int, int, int, int]:
    d = store.tier_dir(root, tier.name)
    starts = store.list_chunks(d)
    total = full_bytes = full_files = 0
    oldest = 0
    for i, s in enumerate(starts):
        size = util.file_size(store.chunk_path(d, s)) or 0
        total += size
        if i == 0:
            oldest = s
        if sat64(s + tier.chunk_secs) <= now and i > 0:
            full_bytes += size
            full_files += 1
    return len(starts), total, oldest, full_bytes, full_files


def status(cfg: Config) -> None:
    out = Out()
    now = util.now()
    try:
        sock = proto.connect(cfg.socket)
    except proto.ProtoError:
        out.write(f"daemon     not running (no answer on {cfg.socket})\n")
    else:
        cn = proto.Conn(sock)
        try:
            cn.send(proto.frame(ord("i")))
            try:
                info = cn.await_frame(proto.R_INFO, 3000)
            except (proto.ProtoError, Corrupt, OSError):
                info = b""
            out.write(f"daemon     running ({cfg.socket})\n")
            for line in info.split(b"\n"):
                if line:
                    out.write(b"  " + line + b"\n")
        finally:
            cn.close()
    out.write(f"data       {cfg.data_dir}\n")
    w = util.file_size(f"{cfg.data_dir}/wal")
    if w is not None:
        out.write(f"wal        {human_bytes(w)}\n")
    projected = 0.0
    out.write(f"{'tier':<6} {'files':>6} {'size':>11} {'per day':>12} {'oldest':>17}  retention\n")
    for t in cfg.tiers.all():
        files, total, oldest, fb, ff = _tier_use(cfg.data_dir, t, now)
        per_day = fb / ff * 86400.0 / t.chunk_secs if ff > 0 else 0.0
        projected += per_day * float(t.retention // 86400)
        out.write(f"{t.name:<6} {files:>6} {human_bytes(total):>11} {human_bytes(per_day) if ff > 0 else '-':>12} "
                  f"{util.fmt_local(oldest) if files > 0 else '-':>17}  {t.retention // 86400}d\n")
    out.write(f"full-retention projection: {human_bytes(projected)} (from complete chunks so far)\n")
    jdir = f"{cfg.data_dir}/jobs"
    try:
        names = os.listdir(jdir)
    except OSError:
        names = []
    jbytes = sum(util.file_size(f"{jdir}/{n}") or 0 for n in names)
    if names:
        out.write(f"jobs       {len(names)} files, {human_bytes(jbytes)}\n")
    out.flush()


def fsck(cfg: Config) -> int:
    out = Out()
    bad = total = 0
    for t in cfg.tiers.all():
        d = store.tier_dir(cfg.data_dir, t.name)
        starts = store.list_chunks(d)
        nseries = 0
        for s in starts:
            total += 1
            try:
                data = store.read_chunk(d, s)
            except OSError:
                out.write(f"{d}/{s}.vch: unreadable\n")
                bad += 1
                continue
            ok = True
            try:
                cr = store.ChunkReader(data)
            except Corrupt:
                ok = False
            else:
                if cr.start != s or cr.interval != t.interval or cr.slots != t.slots():
                    out.write(f"{d}/{s}.vch: header does not match tier (interval {cr.interval}, slots {cr.slots})\n")
                try:
                    while True:
                        e = cr.next()
                        if e is None:
                            break
                        store.decode_entry(e, cr.slots)
                        nseries += 1
                except Corrupt:
                    ok = False
                if ok:
                    ok = cr.seen == cr.nseries
            if not ok:
                out.write(f"{d}/{s}.vch: CORRUPT\n")
                bad += 1
        out.write(f"{t.name:<4} {len(starts)} chunks, {nseries} series columns checked\n")
    out.write(f"{total - bad} of {total} chunk files OK\n")
    out.flush()
    return bad


def chunk_stats(path: str) -> None:
    data = util.read_file(path)
    cr = store.ChunkReader(data)
    out = Out()
    total = 0
    while True:
        e = cr.next()
        if e is None:
            break
        cols = store.decode_entry(e, cr.slots)
        present = runs = 0
        prev = MISSING
        for v in cols[0]:
            if v != MISSING:
                present += 1
            if v != prev:
                runs += 1
            prev = v
        mode = e.body[0] if len(e.body) > 0 else 0
        out.write(f"{zpad(e.name, 20)} {len(e.body):>6} B  {present:>5} present  {runs:>5} changes  "
                  f"{zfmt(len(e.body) * 8 / max(present, 1), 2)} bits/value  mode {mode}\n")
        total += len(e.body)
    out.write(f"total {total} B of {len(data)} (header+names {len(data) - total})\n")
    out.flush()
