"""`vitals-py import-host-telemetry DIR` (import.zig): import the archives of
the older Python host-telemetry collector (DIR = its state directory with raw/,
1m/ and 15m/ holding YYYY-MM-DD.htz (xz) and .csv files).

Raw rows become raw chunks (within raw retention) and are rolled up into the
1m and 15m tiers as live data would be; days without raw files merge their 1m
archives into 1m and 15m, and 15m archives into 15m. Hours that already have a
raw chunk, and the current hour, are skipped. The daemon must not be running.
"""
from __future__ import annotations

import fcntl
import lzma
import os
import re
import struct
import zlib
from dataclasses import dataclass, field
from itertools import accumulate
from typing import Any

from . import store, util
from .codec import MISSING
from .store import BucketSeries, ChunkWriter, RawSeries

MAX_IMPORT_TIME = 1 << 34
I64_MIN, I64_MAX = -(1 << 63), (1 << 63) - 1


class ImportError_(Exception):
    """An error named like Zig's (Corrupt, InvalidCharacter, Overflow)."""


def zig_int(s: str, lo: int = I64_MIN, hi: int = I64_MAX) -> int:
    """std.fmt.parseInt(T, s, 10): optional sign, digits with single '_' between."""
    body = s[1:] if s[:1] in ("+", "-") else s
    if not body or not body.isascii() or body[0] == "_" or body[-1] == "_" or "__" in body:
        raise ImportError_("InvalidCharacter")
    d = body.replace("_", "")
    if not d.isdigit():
        raise ImportError_("InvalidCharacter")
    v = -int(d) if s[0] == "-" else int(d)
    if v < lo or v > hi:
        raise ImportError_("Overflow")
    return v


# fields that are empty or an optional '-' and ASCII digits: zig_int and
# int() agree on these, so whole lines and columns skip the per-field checks
_PLAIN_ROW = re.compile(r"(?:-?[0-9]+)?(?:,(?:-?[0-9]+)?)*")


def _archive_col(line: str, nrows: int) -> list[int] | None:
    """An archive column line (running sums of deltas; empty = missing)
    parsed a list at a time, or None to take the field-by-field path (other
    spellings, a wrong count, or a value outside i64: that path reports
    the error as before)."""
    fields = line.split(",")
    if len(fields) != nrows or _PLAIN_ROW.fullmatch(line) is None:
        return None
    if "" in fields:
        return None
    ds = list(map(int, fields))
    if min(ds) < I64_MIN or max(ds) > I64_MAX:
        return None
    col = list(accumulate(ds))
    if min(col) < I64_MIN or max(col) > I64_MAX:
        return None
    return col


@dataclass
class Segment:
    specs: list[str]
    cols: list[list[int]]

    def rows(self) -> int:
        return len(self.cols[0]) if self.cols else 0


@dataclass
class Table:
    host: str = ""
    segments: list[Segment] = field(default_factory=list)


def spec_name(spec: str) -> str:
    i = spec.find("/")
    return spec if i < 0 else spec[:i]


def spec_scale(spec: str) -> int:
    i = spec.find("/")
    if i < 0:
        return 1
    try:
        v = zig_int(spec[i + 1:], 0, 0xFFFFFFFF)
    except ImportError_:
        return 1
    return max(1, v)


def parse_table(text: str, archive: bool) -> Table:
    t = Table()
    lines = text.split("\n")
    li = 0
    cur: Segment | None = None

    def nxt() -> str | None:
        nonlocal li
        if li >= len(lines):
            return None
        s = lines[li]
        li += 1
        return s

    while True:
        line = nxt()
        if line is None:
            break
        if not line:
            continue
        if line[0] == "#":
            if line.startswith("#ht1"):
                for word in line.split(" "):
                    if word.startswith("host="):
                        t.host = word[5:]
            elif line.startswith("#cols "):
                specs = line[6:].split(",")
                cur = Segment(specs, [[] for _ in specs])
                t.segments.append(cur)
                if archive:
                    rl = nxt()
                    if rl is None or not rl.startswith("#rows "):
                        raise ImportError_("Corrupt")
                    nrows = zig_int(rl[6:].strip(" \r"), 0, (1 << 64) - 1)
                    for ci in range(len(cur.cols)):
                        cl = nxt()
                        if cl is None:
                            raise ImportError_("Corrupt")
                        col: list[int] = []
                        prev = 0
                        k = 0
                        fast = _archive_col(cl, nrows) if nrows > 0 else None
                        if fast is not None:
                            cur.cols[ci] = fast
                            continue
                        if nrows > 0:
                            for fld in cl.split(","):
                                if k >= nrows:
                                    raise ImportError_("Corrupt")
                                if not fld:
                                    col.append(MISSING)
                                else:
                                    prev += zig_int(fld)
                                    if prev < I64_MIN or prev > I64_MAX:
                                        raise ImportError_("Corrupt")
                                    col.append(prev)
                                k += 1
                        if k != nrows:
                            raise ImportError_("Corrupt")
                        cur.cols[ci] = col
            continue
        if archive:
            continue
        if cur is None:
            continue
        fields = line.split(",")
        if len(fields) > 512 or len(fields) != len(cur.specs):
            continue
        if _PLAIN_ROW.fullmatch(line) is not None:
            # plain decimal fields: int() parses them as zig_int would
            vals = [int(f) if f else MISSING for f in fields]
            if min(vals) < I64_MIN or max(vals) > I64_MAX:
                continue  # zig_int: Overflow
        else:
            vals = []
            try:
                for fld in fields:
                    vals.append(MISSING if not fld else zig_int(fld))
            except ImportError_:
                continue
        if vals[0] == MISSING:
            continue
        for i, col in enumerate(cur.cols):
            col.append(vals[i])
    for sg in t.segments:
        if sg.cols and sg.cols[0] and (min(sg.cols[0]) < 0 or max(sg.cols[0]) >= MAX_IMPORT_TIME):
            raise ImportError_("Corrupt")
    return t


@dataclass
class Target:
    name: str
    scale: int
    mul: float = 1.0


_FIXED = {"cpu": ("cpu", 10), "usr": ("cpu.usr", 1), "sys": ("cpu.sys", 1), "iow": ("cpu.iow", 1),
          "nic": ("cpu.nice", 1), "load1": ("load1", 100), "run": ("procs.run", 1), "blk": ("procs.blk", 1),
          "forks": ("forks", 1), "mused": ("mem.used", 1), "mavail": ("mem.avail", 1), "mcache": ("mem.cache", 1),
          "swap": ("swap.used", 1), "zorig": ("zram.orig", 1), "zmem": ("zram.mem", 1), "arc": ("arc.size", 1),
          "therm": ("thermal", 1), "batt": ("batt", 1), "ac": ("ac", 1), "procs": ("procs", 1)}


def map_name(name: str) -> Target | None:
    f = _FIXED.get(name)
    if f is not None:
        return Target(f[0], f[1])
    if name.startswith("st."):
        rest = name[3:]
        full = rest.endswith("f")
        base = rest[:-1] if full else rest
        return Target(f"psi.{base}{'.f' if full else ''}", 1, 0.1)
    if name.startswith("psi."):
        return None
    if name.startswith("ag.") or name.startswith("t."):
        return Target(name, 1)
    if (name.startswith("d.") and not name.endswith(".io")) or name.startswith("n."):
        return Target(name, 1)
    if name in ("p.in", "p.batt"):
        return Target(f"ht.{name}", 10)
    if name.startswith("p."):
        return Target(name, 10)
    if len(name) > 3 and name[0] == "g" and "0" <= name[1] <= "9":
        return Target(name, 10 if name.endswith(".pw") else 1)
    return Target(f"ht.{name}", 0)


def convert(v: int, from_scale: int, tgt: Target) -> int:
    scale = from_scale if tgt.scale == 0 else tgt.scale
    if scale == from_scale and tgt.mul == 1:
        return v
    real = float(v) / float(max(from_scale, 1)) * tgt.mul
    return util.sat_i64(util.round_half_away(real * float(scale)))


@dataclass
class Stats:
    hours: int = 0
    skipped: int = 0
    raw_chunks: int = 0
    buckets_files: int = 0
    rows: int = 0


def map_segment(sg: Segment) -> list[tuple[Target, int] | None]:
    m: list[tuple[Target, int] | None] = []
    for i, sp in enumerate(sg.specs):
        name = spec_name(sp)
        if i == 0 or name == "n" or name.endswith("~max"):
            m.append(None)
            continue
        tgt = map_name(name)
        m.append(None if tgt is None else (tgt, spec_scale(sp)))
    return m


def _uvarint(b: bytes, i: int) -> tuple[int, int]:
    """An xz multibyte integer at b[i:] (at most 9 bytes): (value, next)."""
    v = 0
    for k in range(9):
        c = b[i + k]
        v |= (c & 0x7F) << (7 * k)
        if c & 0x80 == 0:
            return v, i + k + 1
    raise ImportError_("ReadFailed")


def xz_text(blob: bytes) -> bytes:
    """Decompress one xz stream as Zig's import does: the stream header is
    checked first (EndOfStream, NotXzStream, WrongChecksum); after it, any
    fault is ReadFailed: a failed block check, index or footer, a cut
    anywhere, a check type other than none/CRC32/CRC64/SHA-256, or a block
    with a filter chain other than LZMA2 alone. Bytes after the stream
    footer are ignored."""
    if len(blob) < 6:
        raise EOFError()
    if blob[:6] != b"\xfd7zXZ\x00":
        raise ImportError_("NotXzStream")
    if len(blob) < 12:
        raise EOFError()
    if zlib.crc32(blob[6:8]) != struct.unpack_from("<I", blob, 8)[0]:
        raise ImportError_("WrongChecksum")
    if blob[6] != 0 or blob[7] & 0xF0 or blob[7] & 0x0F not in (0, 1, 4, 10):
        raise ImportError_("ReadFailed")
    dec = lzma.LZMADecompressor(format=lzma.FORMAT_XZ)
    try:
        out = dec.decompress(blob)
    except lzma.LZMAError:
        raise ImportError_("ReadFailed") from None
    if not dec.eof:
        raise ImportError_("ReadFailed")
    # liblzma has verified the checks, index and footer; Zig also rejects
    # any filter chain but LZMA2 alone (liblzma accepts BCJ, delta, ...)
    try:
        end = len(blob) - len(dec.unused_data)
        bsize = (struct.unpack_from("<I", blob, end - 8)[0] + 1) * 4
        i = end - 12 - bsize
        if blob[i] != 0:
            raise ImportError_("ReadFailed")
        nrec, i = _uvarint(blob, i + 1)
        pos = 12
        for _ in range(nrec):
            unpadded, i = _uvarint(blob, i)
            _, i = _uvarint(blob, i)
            flags = blob[pos + 1]
            if flags & 0x03:
                raise ImportError_("ReadFailed")
            j = pos + 2
            if flags & 0x40:
                _, j = _uvarint(blob, j)
            if flags & 0x80:
                _, j = _uvarint(blob, j)
            fid, j = _uvarint(blob, j)
            if fid != 0x21:
                raise ImportError_("ReadFailed")
            pos += (unpadded + 3) // 4 * 4
    except (IndexError, struct.error):
        raise ImportError_("ReadFailed") from None
    return out


def _err_name(e: BaseException) -> str:
    if isinstance(e, ImportError_):
        return str(e)
    if isinstance(e, FileNotFoundError):
        return "FileNotFound"
    if isinstance(e, PermissionError):
        return "AccessDenied"
    if isinstance(e, IsADirectoryError):
        return "IsDir"
    if isinstance(e, lzma.LZMAError):
        return "CorruptInput"
    if isinstance(e, EOFError):
        return "EndOfStream"
    if isinstance(e, MemoryError):
        return "OutOfMemory"
    return type(e).__name__


def run(cfg: Any, src_dir: str) -> None:
    util.mkdirp(cfg.data_dir)
    lock_fd = os.open(f"{cfg.data_dir}/lock", os.O_RDWR | os.O_CREAT | os.O_CLOEXEC, 0o600)
    try:
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            util.eprint(f"vitals: the daemon is using {cfg.data_dir}; stop it first (or import into another --data directory)\n")
            from .report import BadArgs
            raise BadArgs()
        _run(cfg, src_dir)
    finally:
        os.close(lock_fd)


def _run(cfg: Any, src_dir: str) -> None:
    # Files are written without syncs and made durable together (see
    # store.Batch); on an error the unflushed ones are dropped.
    batch = store.Batch(cfg.data_dir)
    st = Stats()
    out = util.Out()
    raw_days: list[str] = []
    m1_days: list[str] = []
    now = util.now()
    me = util.hostname()
    try:
        for tier_name in ("raw", "1m", "15m"):
            d = f"{src_dir}/{tier_name}"
            try:
                names = os.listdir(d)
            except OSError:
                names = []
            files = sorted(n for n in names if len(n.encode("utf-8", "surrogateescape")) == 14 and
                           (n.endswith(".htz") or n.endswith(".csv")))
            for name in files:
                day = name[:10]
                if tier_name != "raw":
                    covered = day in raw_days or (tier_name == "15m" and day in m1_days)
                    if covered:
                        continue
                path = f"{d}/{name}"
                try:
                    blob = util.read_file(path, 1 << 30)
                except (OSError, ValueError) as e:
                    out.write(f"{path}: {_err_name(e)}\n")
                    continue
                archive = name.endswith(".htz")
                try:
                    raw = xz_text(blob) if archive else blob
                    text = raw.decode("utf-8", "surrogateescape")
                    table = parse_table(text, archive)
                except (ImportError_, lzma.LZMAError, EOFError, MemoryError) as e:
                    out.write(f"{path}: {_err_name(e)}\n")
                    continue
                if table.host and table.host != me:
                    out.write(f"note: {name} was recorded on host '{table.host}', importing into this host's data\n")
                nrows = sum(sg.rows() for sg in table.segments)
                st.rows += nrows
                if tier_name == "raw":
                    raw_days.append(day)
                    import_raw(cfg, table, now, st, batch)
                else:
                    if tier_name == "1m":
                        m1_days.append(day)
                    targets = (cfg.tiers.m1, cfg.tiers.m15) if tier_name == "1m" else (cfg.tiers.m15,)
                    import_buckets(cfg, table, targets, now, st, batch)
                if len(batch.pending) >= store.Batch.LIMIT:
                    batch.flush()
                out.write(f"{tier_name}/{name}: {nrows} rows\n")
        batch.flush()
        out.write(f"imported {st.rows} rows: {st.hours} raw hours ({st.raw_chunks} raw chunks written, {st.skipped} hours "
                  f"skipped because vitals already has them), {st.buckets_files} rollup-only files\n")
    finally:
        batch.discard()
        out.flush()


def import_raw(cfg: Any, t: Table, now: int, st: Stats, batch: store.Batch) -> None:
    iv = cfg.tiers.raw.interval
    slots = cfg.tiers.raw.slots()
    lo = I64_MAX
    hi = I64_MIN
    for sg in t.segments:
        if sg.rows() > 0:
            lo = min(lo, sg.cols[0][0])
            hi = max(hi, sg.cols[0][-1])
    if lo > hi:
        return
    maps = [map_segment(sg) for sg in t.segments]
    cursor = [0] * len(t.segments)
    raw_dir = store.tier_dir(cfg.data_dir, "raw")
    util.mkdirp(raw_dir)
    h = lo - lo % 3600
    while h <= hi:
        if h + 3600 > now - now % 3600:
            break
        exists = os.path.exists(batch.path(raw_dir, f"{h}.vch"))
        raws: list[RawSeries] = []
        by_name: dict[str, list[int]] = {}
        anyv = False
        for si, (sg, m) in enumerate(zip(t.segments, maps)):
            times = sg.cols[0]
            r = cursor[si]
            while r < len(times) and times[r] < h:
                r += 1
            first = r
            while r < len(times) and times[r] < h + 3600:
                r += 1
            cursor[si] = r
            if r == first or exists:
                continue
            # the rows' slots, shared by every column of the segment
            row_slots = [(t - h) // iv for t in times[first:r]]
            for ci, mm in enumerate(m):
                if mm is None:
                    continue
                tgt, from_scale = mm
                scale = from_scale if tgt.scale == 0 else tgt.scale
                sv = by_name.get(tgt.name)
                if sv is None:
                    sv = [MISSING] * slots
                    by_name[tgt.name] = sv
                    raws.append(RawSeries(tgt.name, scale, sv))
                same = scale == from_scale and tgt.mul == 1  # convert() is the identity
                for slot, v in zip(row_slots, sg.cols[ci][first:r]):
                    if v == MISSING:
                        continue
                    # unsorted rows can fall before the hour (Zig panics on the cast)
                    if slot < 0 or slot >= slots:
                        continue
                    sv[slot] = v if same else convert(v, from_scale, tgt)
                    anyv = True
        if exists:
            st.skipped += 1
            h += 3600
            continue
        if not anyv:
            h += 3600
            continue
        st.hours += 1
        if h + 3600 > now - cfg.tiers.raw.retention:
            w = ChunkWriter(store.RAW, h, iv, slots)
            for rs in raws:
                w.add_series(rs.name, rs.scale, [rs.vals])
            batch.write(raw_dir, f"{h}.vch", w.finish())
            st.raw_chunks += 1
        for tier in cfg.tiers.rollups():
            if h + 3600 <= now - tier.retention:
                continue
            store.rollup_into(cfg.data_dir, tier, h, iv, raws, batch)
        if len(batch.pending) >= store.Batch.LIMIT:
            batch.flush()
        h += 3600


def import_buckets(cfg: Any, t: Table, targets: tuple[Any, ...], now: int, st: Stats, batch: store.Batch) -> None:
    lst: list[BucketSeries] = []
    for sg in t.segments:
        rows = sg.rows()
        if rows == 0:
            continue
        times = sg.cols[0]
        width = 0
        for r in range(1, rows):
            d = times[r] - times[r - 1]
            if d > 0 and (width == 0 or d < width):
                width = d
        if width <= 0:
            width = 900 if times[0] % 900 == 0 else 60
        if width > 7 * 86400:
            continue
        start = times[0]
        span = (times[rows - 1] - start) // width + 1
        if span <= 0:
            continue
        n_col: list[int] | None = None
        for i, sp in enumerate(sg.specs):
            if spec_name(sp) == "n":
                n_col = sg.cols[i]
        m = map_segment(sg)
        for ci, mm in enumerate(m):
            if mm is None:
                continue
            tgt, from_scale = mm
            max_col: list[int] | None = None
            base = spec_name(sg.specs[ci])
            for k, sp in enumerate(sg.specs):
                nm = spec_name(sp)
                if len(nm) == len(base) + 4 and nm.startswith(base) and nm.endswith("~max"):
                    max_col = sg.cols[k]
            n = [0] * span
            avg = [0] * span
            mx = [0] * span
            anyv = False
            col = sg.cols[ci]
            for r in range(rows):
                v = col[r]
                if v == MISSING:
                    continue
                b = (times[r] - start) // width
                if b < 0 or b >= span:
                    continue
                cnt = (1 if n_col[r] == MISSING else n_col[r]) if n_col is not None else 1
                n[b] = max(cnt, 1)
                avg[b] = convert(v, from_scale, tgt)
                mv = (v if max_col[r] == MISSING else max_col[r]) if max_col is not None else v
                mx[b] = convert(mv, from_scale, tgt)
                anyv = True
            if not anyv:
                continue
            scale = from_scale if tgt.scale == 0 else tgt.scale
            lst.append(BucketSeries(tgt.name, scale, start, width, n, avg, avg, mx))
    for tier in targets:
        if not lst:
            break
        if lst[0].start + 86400 <= now - tier.retention:
            continue
        if tier.interval % lst[0].interval != 0:
            continue
        store.merge_buckets(cfg.data_dir, tier, lst, batch)
    st.buckets_files += 1

