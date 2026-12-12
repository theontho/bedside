"""Chunk files, rollup tiers, retention and range queries (docs/FORMAT.md)."""
from __future__ import annotations

import os
import struct
from collections.abc import Iterator, Sequence
from dataclasses import dataclass, field

from . import util
from .codec import MISSING, Corrupt, Reader, crc32, dec, decode_column, enc, encode_column, put_str, put_varint
from .util import I64_MAX, I64_MIN, round_half_away, sane_time, sat64, sat_i64

MAGIC = b"VTLC"
VERSION = 1
RAW, ROLLUP = 0, 1
COL_N, COL_MIN, COL_AVG, COL_MAX = 0, 1, 2, 3
HEADER_LEN = 28

_HDR = struct.Struct("<4sHBBqIII")


@dataclass
class Tier:
    name: str
    interval: int
    chunk_secs: int
    retention: int

    def slots(self) -> int:
        return self.chunk_secs // self.interval

    def chunk_start(self, ts: int) -> int:
        return ts - ts % self.chunk_secs


@dataclass
class Tiers:
    raw: Tier = field(default_factory=lambda: Tier("raw", 1, 3600, 30 * 86400))
    m1: Tier = field(default_factory=lambda: Tier("1m", 60, 86400, 2 * 365 * 86400))
    m15: Tier = field(default_factory=lambda: Tier("15m", 900, 7 * 86400, 10 * 365 * 86400))

    def rollups(self) -> tuple[Tier, Tier]:
        return (self.m1, self.m15)

    def all(self) -> tuple[Tier, Tier, Tier]:
        return (self.raw, self.m1, self.m15)


# ---------------------------------------------------------------- writer

class ChunkWriter:
    def __init__(self, kind: int, start: int, interval: int, slots: int) -> None:
        self.out = bytearray(_HDR.pack(MAGIC, VERSION, kind, 0, start, interval, slots, 0))
        self.ncols = 1 if kind == RAW else 4
        self.nseries = 0

    def add_series(self, name: str, scale: int, cols: Sequence[Sequence[int]]) -> None:
        assert len(cols) == self.ncols
        body = bytearray()
        for c in cols:
            encode_column(body, c)
        out = self.out
        put_str(out, enc(name))
        put_varint(out, scale)
        out.append(self.ncols)
        put_varint(out, len(body))
        out += body
        self.nseries += 1

    def finish(self) -> bytearray:
        struct.pack_into("<I", self.out, 24, self.nseries)
        self.out += struct.pack("<I", crc32(self.out))
        return self.out


# ---------------------------------------------------------------- reader

@dataclass
class Entry:
    name: str
    scale: int
    ncols: int
    body: memoryview


class ChunkReader:
    def __init__(self, data: bytes) -> None:
        if len(data) < HEADER_LEN + 4 or data[:4] != MAGIC:
            raise Corrupt()
        body = memoryview(data)[: len(data) - 4]
        if crc32(body) != struct.unpack_from("<I", data, len(data) - 4)[0]:
            raise Corrupt()
        _, ver, kind, _, start, interval, slots, nseries = _HDR.unpack_from(data, 0)
        if ver != VERSION or kind > 1:
            raise Corrupt()
        if interval == 0 or slots == 0 or slots > 1 << 20:
            raise Corrupt()
        self.kind = kind
        self.start = start
        self.interval = interval
        self.slots = slots
        self.nseries = nseries
        self.r = Reader(body, HEADER_LEN)
        self.seen = 0

    def next(self) -> Entry | None:
        if self.seen >= self.nseries:
            return None
        r = self.r
        name = dec(r.str())
        scale = r.varint()
        ncols = r.byte()
        blen = r.varint()
        if blen > r.rest():
            raise Corrupt()
        p = r.skip(blen)
        body = r.data[p:p + blen]
        self.seen += 1
        if ncols != (1 if self.kind == RAW else 4):
            raise Corrupt()
        return Entry(name, min(scale, 0xFFFFFFFF), ncols, body)  # type: ignore[arg-type]

    def wanted(self, want: dict[bytes, int]) -> Iterator[tuple[int, Entry]]:
        """(want[name], entry) for the entries whose encoded name is in
        want, in file order. The others are stepped over without building
        an Entry; a fault raises Corrupt where next() would."""
        r = self.r
        ncols_ok = 1 if self.kind == RAW else 4
        while self.seen < self.nseries:
            nm = r.str()
            scale = r.varint()
            ncols = r.byte()
            blen = r.varint()
            if blen > r.rest():
                raise Corrupt()
            p = r.skip(blen)
            self.seen += 1
            if ncols != ncols_ok:
                raise Corrupt()
            si = want.get(nm)
            if si is not None:
                yield si, Entry(dec(nm), min(scale, 0xFFFFFFFF), ncols, r.data[p:p + blen])  # type: ignore[arg-type]

    def entries(self) -> list[Entry]:
        """Entries until the end or the first corrupt one."""
        out: list[Entry] = []
        while True:
            try:
                e = self.next()
            except Corrupt:
                return out
            if e is None:
                return out
            out.append(e)

    def end(self) -> int:
        e: int = self.start + self.slots * self.interval
        return e


def decode_entry(e: Entry, slots: int) -> list[list[int]]:
    r = Reader(e.body)
    return [decode_column(r, slots) for _ in range(e.ncols)]


# ---------------------------------------------------------------- paths

def tier_dir(root: str, tier: str) -> str:
    return f"{root}/{tier}"


def parse_chunk_name(name: str) -> int | None:
    if not name.endswith(".vch"):
        return None
    s = name[:-4]
    # std.fmt.parseInt(i64): optional sign then digits (and '_' between digits)
    body = s[1:] if s[:1] in ("+", "-") else s
    if not body or not body.isascii():
        return None
    if body[0] == "_" or body[-1] == "_" or "__" in body:
        return None
    digits = body.replace("_", "")
    if not digits.isdigit():
        return None
    v = int(digits)
    if s[0] == "-":
        v = -v
    if v < I64_MIN or v > I64_MAX:
        return None
    return v


def list_chunks(d: str) -> list[int]:
    try:
        names = os.listdir(d)
    except OSError:
        return []
    out = [s for s in (parse_chunk_name(n) for n in names) if s is not None]
    out.sort()
    return out


def chunk_path(d: str, start: int) -> str:
    return f"{d}/{start}.vch"


def read_chunk(d: str, start: int) -> bytes:
    return util.read_file(chunk_path(d, start), 256 << 20)


# ---------------------------------------------------------------- batch

class Batch:
    """Deferred durable writes, for import-host-telemetry (docs/FORMAT.md,
    "Durability of import-host-telemetry"; store.zig Batch). A chunk written
    through a batch goes to its temp file .tmp-<name> with no sync and is not
    renamed; reads of it through the batch (path) see the temp file. flush()
    full-syncs every pending temp file once, then renames the rollup-tier
    files and full-syncs their directories, then renames the raw chunks and
    full-syncs the raw directory. discard() (without a flush) deletes the
    pending temp files."""

    # Import flushes, at a whole raw hour or a whole source file, once this
    # many files are pending: about ten days of raw hours with their rollups.
    LIMIT = 256

    def __init__(self, root: str) -> None:
        self.root = root
        self.pending: list[tuple[str, str]] = []

    @staticmethod
    def _tmp(d: str, name: str) -> str:
        return f"{d}/.tmp-{name}"

    def path(self, d: str, name: str) -> str:
        """The file to read for d/name: its pending temp file, or itself."""
        return self._tmp(d, name) if (d, name) in self.pending else f"{d}/{name}"

    def write(self, d: str, name: str, data: bytes | bytearray | memoryview) -> None:
        if (d, name) not in self.pending:
            self.pending.append((d, name))
        fd = os.open(
            self._tmp(d, name),
            os.O_WRONLY | os.O_CREAT | os.O_TRUNC | util.O_CLOEXEC | util.O_BINARY,
            0o600,
        )
        try:
            mv = memoryview(data)
            off = 0
            while off < len(mv):
                off += os.write(fd, mv[off:])
        finally:
            os.close(fd)

    def flush(self) -> None:
        if not self.pending:
            return
        raw_dir = tier_dir(self.root, "raw")
        sync_flags = (os.O_RDWR if util.IS_WINDOWS else os.O_RDONLY) | util.O_CLOEXEC | util.O_BINARY
        for d, n in self.pending:
            fd = os.open(self._tmp(d, n), sync_flags)
            try:
                util.fsync(fd)
            finally:
                os.close(fd)
        util.fsync_dir(self.root)  # tier directories this import created
        for raw in (False, True):
            for d, n in self.pending:
                if (d == raw_dir) == raw:
                    os.replace(self._tmp(d, n), f"{d}/{n}")
            for i, (d, _) in enumerate(self.pending):
                if (d == raw_dir) == raw and all(q != d for q, _ in self.pending[:i]):
                    util.fsync_dir(d)
        self.pending.clear()

    def discard(self) -> None:
        for d, n in self.pending:
            try:
                os.unlink(self._tmp(d, n))
            except OSError:
                pass
        self.pending.clear()


def _write_chunk(batch: Batch | None, d: str, name: str, data: bytes | bytearray | memoryview) -> None:
    if batch is not None:
        batch.write(d, name, data)
    else:
        util.write_atomic(d, name, data)


def preserve_corrupt(d: str, start: int) -> None:
    try:
        os.replace(chunk_path(d, start), f"{d}/{start}.vch.bad")
    except OSError:
        pass


# ---------------------------------------------------------------- rollups

def rescale(v: int, frm: int, to: int) -> int:
    if frm == to:
        return v
    try:
        f = float(v) * float(to) / float(frm)
    except ZeroDivisionError:
        # Zig: x / 0.0 is +-inf (or NaN for 0)
        f = float("nan") if v == 0 else (float("inf") if v > 0 else float("-inf"))
    return sat_i64(round_half_away(f))


@dataclass
class RawSeries:
    name: str
    scale: int
    vals: Sequence[int]


def _open_old(d: str, cstart: int, tier: Tier, batch: Batch | None) -> ChunkReader | None:
    try:
        if batch is not None:
            data = util.read_file(batch.path(d, f"{cstart}.vch"), 256 << 20)
        else:
            data = read_chunk(d, cstart)
    except OSError:
        return None
    try:
        old = ChunkReader(data)
    except Corrupt:
        preserve_corrupt(d, cstart)
        return None
    if old.slots != tier.slots() or old.interval != tier.interval or old.start != cstart or old.kind != ROLLUP:
        preserve_corrupt(d, cstart)
        return None
    return old


def _bucketize(cols: list[list[int]], cstart: int, interval: int, vals: Sequence[int], raw_start: int,
               raw_interval: int, to_scale: int, from_scale: int) -> None:
    slots = len(cols[0])
    i = 0
    nv = len(vals)
    cn, cmin, cavg, cmax = cols
    while i < nv:
        t = raw_start + i * raw_interval
        b_i = (t - cstart) // interval
        b_end_t = cstart + (b_i + 1) * interval
        n = 0
        lo = I64_MAX
        hi = I64_MIN
        s = 0
        while i < nv and raw_start + i * raw_interval < b_end_t:
            v = vals[i]
            i += 1
            if v == MISSING:
                continue
            n += 1
            if v < lo:
                lo = v
            if v > hi:
                hi = v
            s += v
        if b_i < 0 or b_i >= slots or n == 0:
            continue
        avg = (s * 2 + n) // (2 * n)
        cn[b_i] = n
        cmin[b_i] = rescale(lo, from_scale, to_scale)
        cavg[b_i] = rescale(avg, from_scale, to_scale)
        cmax[b_i] = rescale(hi, from_scale, to_scale)


def rollup_into(root: str, tier: Tier, raw_start: int, raw_interval: int, raw: Sequence[RawSeries],
                batch: Batch | None = None) -> None:
    """Merge buckets from a raw window into the tier chunk; rewrite it atomically."""
    d = tier_dir(root, tier.name)
    util.mkdirp(d)
    cstart = tier.chunk_start(raw_start)
    slots = tier.slots()
    old = _open_old(d, cstart, tier, batch)
    w = ChunkWriter(ROLLUP, cstart, tier.interval, slots)
    used = [False] * len(raw)
    if old is not None:
        while True:
            try:
                e = old.next()
            except Corrupt:
                break
            if e is None:
                break
            try:
                cols = decode_entry(e, slots)
            except Corrupt:
                continue
            for i, rs in enumerate(raw):
                if not used[i] and rs.name == e.name:
                    used[i] = True
                    _bucketize(cols, cstart, tier.interval, rs.vals, raw_start, raw_interval, e.scale, rs.scale)
                    break
            w.add_series(e.name, e.scale, cols)
    for i, rs in enumerate(raw):
        if used[i]:
            continue
        if all(v == MISSING for v in rs.vals):
            continue
        cols = [[MISSING] * slots for _ in range(4)]
        _bucketize(cols, cstart, tier.interval, rs.vals, raw_start, raw_interval, rs.scale, rs.scale)
        w.add_series(rs.name, rs.scale, cols)
    _write_chunk(batch, d, f"{cstart}.vch", w.finish())


@dataclass
class BucketSeries:
    """Pre-aggregated buckets (e.g. imported rollups); n <= 0 means absent."""
    name: str
    scale: int
    start: int
    interval: int
    n: Sequence[int]
    min: Sequence[int]
    avg: Sequence[int]
    max: Sequence[int]


def _combine(cols: list[list[int]], cstart: int, interval: int, bs: BucketSeries, to_scale: int) -> bool:
    slots = len(cols[0])
    cend = cstart + slots * interval
    if not sane_time(bs.start):
        return False
    sums: dict[int, float] = {}
    touched = False
    cn, cmin, cavg, cmax = cols
    for i, n in enumerate(bs.n):
        if n <= 0:
            continue
        t = bs.start + i * bs.interval
        if t < cstart or t >= cend:
            continue
        b = (t - cstart) // interval
        if b not in sums:
            sums[b] = 0.0
            cn[b] = 0
            cmin[b] = I64_MAX
            cmax[b] = I64_MIN
        cn[b] = sat64(cn[b] + n)
        cmin[b] = min(cmin[b], rescale(bs.min[i], bs.scale, to_scale))
        cmax[b] = max(cmax[b], rescale(bs.max[i], bs.scale, to_scale))
        sums[b] += float(rescale(bs.avg[i], bs.scale, to_scale)) * float(n)
        touched = True
    for b, sm in sums.items():
        cavg[b] = sat_i64(round_half_away(sm / float(cn[b])))
    return touched


def merge_buckets(root: str, tier: Tier, inp: Sequence[BucketSeries], batch: Batch | None = None) -> None:
    """Fold pre-aggregated buckets into the tier chunks they fall in."""
    if not inp:
        return
    d = tier_dir(root, tier.name)
    util.mkdirp(d)
    lo = I64_MAX
    hi = I64_MIN
    for bs in inp:
        if len(bs.n) == 0 or not sane_time(bs.start):
            continue
        lo = min(lo, tier.chunk_start(bs.start))
        hi = max(hi, tier.chunk_start(sat64(bs.start + sat64((len(bs.n) - 1) * bs.interval))))
    if lo > hi:
        return
    slots = tier.slots()
    cstart = lo
    while cstart <= hi:
        old = _open_old(d, cstart, tier, batch)
        w = ChunkWriter(ROLLUP, cstart, tier.interval, slots)
        used = [False] * len(inp)
        anyw = False
        if old is not None:
            while True:
                try:
                    e = old.next()
                except Corrupt:
                    break
                if e is None:
                    break
                try:
                    cols = decode_entry(e, slots)
                except Corrupt:
                    continue
                for i, bs in enumerate(inp):
                    if not used[i] and bs.name == e.name:
                        used[i] = True
                        _combine(cols, cstart, tier.interval, bs, e.scale)
                w.add_series(e.name, e.scale, cols)
                anyw = True
        for i, bs in enumerate(inp):
            if used[i]:
                continue
            cols = [[MISSING] * slots for _ in range(4)]
            if not _combine(cols, cstart, tier.interval, bs, bs.scale):
                continue
            w.add_series(bs.name, bs.scale, cols)
            anyw = True
        if anyw:
            _write_chunk(batch, d, f"{cstart}.vch", w.finish())
        cstart += tier.chunk_secs


# ---------------------------------------------------------------- retention

def apply_retention(root: str, tier: Tier, now: int) -> int:
    d = tier_dir(root, tier.name)
    removed = 0
    for s in list_chunks(d):
        if sat64(s + tier.chunk_secs) <= now - tier.retention:
            try:
                os.unlink(chunk_path(d, s))
            except OSError:
                pass
            removed += 1
    return removed


# ---------------------------------------------------------------- queries

class SeriesResult:
    """Buckets as parallel lists: n, min, max (stored ints) and sum (float)."""

    __slots__ = ("name", "scale", "n", "mn", "mx", "sm")

    def __init__(self, name: str, nb: int) -> None:
        self.name = name
        self.scale = 0
        self.n = [0] * nb
        self.mn = [I64_MAX] * nb
        self.mx = [I64_MIN] * nb
        self.sm = [0.0] * nb

    def add_raw(self, b: int, v: int) -> None:
        self.n[b] += 1
        if v < self.mn[b]:
            self.mn[b] = v
        if v > self.mx[b]:
            self.mx[b] = v
        self.sm[b] += float(v)

    def merge(self, o: SeriesResult) -> None:
        """Add the raw values bucketed in `o` (same buckets and scale); sums
        of stored integers are exact, so the result equals adding them here."""
        if self.scale == 0:
            self.scale = o.scale
        for b, n in enumerate(o.n):
            if n == 0:
                continue
            self.n[b] += n
            if o.mn[b] < self.mn[b]:
                self.mn[b] = o.mn[b]
            if o.mx[b] > self.mx[b]:
                self.mx[b] = o.mx[b]
            self.sm[b] += o.sm[b]

    def add_rollup(self, b: int, n: int, lo: int, mean: int, hi: int) -> None:
        self.n[b] = sat64(self.n[b] + n)
        if lo < self.mn[b]:
            self.mn[b] = lo
        if hi > self.mx[b]:
            self.mx[b] = hi
        self.sm[b] += float(mean) * float(n)

    def avg(self, b: int) -> float | None:
        n = self.n[b]
        if n == 0:
            return None
        return self.sm[b] / float(n)


class Result:
    def __init__(self, names: Sequence[str], start: int, end: int, step_in: int, tier: str) -> None:
        step = max(step_in, 1)
        span = max(sat64(end - start), 0)
        nb = span // step + (1 if span % step else 0)
        self.start = start
        self.step = step
        self.nb = nb
        self.tier = tier
        self.series = [SeriesResult(n, nb) for n in names]

    def find(self, name: str) -> SeriesResult | None:
        for s in self.series:
            if s.name == name:
                return s
        return None

    def add_raw_slots(self, si: int, start: int, interval: int, vals: Sequence[int], scale: int, none: int = MISSING) -> None:
        s = self.series[si]
        if s.scale == 0:
            s.scale = scale
        rs = self.start
        step = self.step
        nb = self.nb
        end = rs + nb * step
        lim = 1 << 62
        if interval > 0 and -lim < start < lim and -lim < rs < lim and -lim < end < lim and len(vals) * interval < lim:
            # no saturation can happen: Zig's loop over every slot, without
            # the saturating helpers
            sn, smn, smx, ssm = s.n, s.mn, s.mx, s.sm
            frm, to = scale, s.scale
            for i, v in enumerate(vals):
                if v == MISSING or v == -2147483648 or v == none:
                    continue
                t = start + i * interval
                if t < rs:
                    continue
                b = (t - rs) // step
                if b >= nb:
                    continue
                if frm != to:
                    v = rescale(v, frm, to)
                sn[b] += 1
                if v < smn[b]:
                    smn[b] = v
                if v > smx[b]:
                    smx[b] = v
                ssm[b] += float(v)
            return
        for i, v in enumerate(vals):
            if v == MISSING or v == -2147483648 or v == none:
                continue
            t = sat64(start + sat64(i * interval))
            if t < rs:
                continue
            off = t - rs
            if off > I64_MAX:
                continue
            b = off // step
            if b >= nb:
                continue
            s.add_raw(b, rescale(v, scale, s.scale))


def pick_tier(tiers: Tiers, start: int, step: int, now: int) -> Tier:
    alls = tiers.all()
    for t in reversed(alls):
        if t.interval <= step and start >= now - t.retention:
            return t
    for t in alls:
        if start >= now - t.retention:
            return t
    return tiers.m15


def query_files(root: str, tier: Tier, res: Result) -> None:
    d = tier_dir(root, tier.name)
    end = sat64(res.start + sat64(res.nb * res.step))
    # by encoded name; a name that cannot be encoded matches no stored one
    want: dict[bytes, int] = {}
    for i, sr0 in reversed(list(enumerate(res.series))):
        try:
            want[enc(sr0.name)] = i
        except UnicodeEncodeError:
            pass
    for s in list_chunks(d):
        if s >= end or sat64(s + tier.chunk_secs) <= res.start:
            continue
        try:
            data = read_chunk(d, s)
            cr = ChunkReader(data)
        except (OSError, Corrupt):
            continue
        if not sane_time(cr.start):
            continue
        it = cr.wanted(want)
        while True:
            try:
                si, e = next(it)
            except (Corrupt, StopIteration):
                break
            slots = cr.slots
            try:
                cols = decode_entry(e, slots)
            except Corrupt:
                continue
            sr = res.series[si]
            if sr.scale == 0:
                sr.scale = e.scale
            # every slot of the chunk, each tested against [res.start, end)
            cs = cr.start
            iv = cr.interval
            step = res.step
            rstart = res.start
            nb = res.nb
            esc = e.scale
            ssc = sr.scale
            same = esc == ssc
            if cr.kind == RAW:
                col = cols[0]
                n_ = sr.n
                mn = sr.mn
                mx = sr.mx
                sm = sr.sm
                for i in range(slots):
                    t = cs + i * iv
                    if t < rstart or t >= end:
                        continue
                    b = (t - rstart) // step
                    if b >= nb:
                        continue
                    v = col[i]
                    if v == MISSING:
                        continue
                    if not same:
                        v = rescale(v, esc, ssc)
                    n_[b] += 1
                    if v < mn[b]:
                        mn[b] = v
                    if v > mx[b]:
                        mx[b] = v
                    sm[b] += v
            else:
                cn, cmin, cavg, cmax = cols
                for i in range(slots):
                    t = cs + i * iv
                    if t < rstart or t >= end:
                        continue
                    b = (t - rstart) // step
                    if b >= nb:
                        continue
                    n = cn[i]
                    if n == MISSING or n <= 0:
                        continue
                    if same:
                        sr.add_rollup(b, n, cmin[i], cavg[i], cmax[i])
                    else:
                        sr.add_rollup(b, n, rescale(cmin[i], esc, ssc), rescale(cavg[i], esc, ssc), rescale(cmax[i], esc, ssc))
