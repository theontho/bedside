"""Column codec: integer series <-> compact bytes (docs/FORMAT.md, "Column encoding").

presence runs, a mode byte (0 empty, 1 const, 2 frame-of-reference, 3 delta,
4 delta-of-delta) and Simple-8b words. The encoder tries modes 2-4 and keeps
the shortest (ties: the earlier mode), byte-identical to the Zig encoder.
"""
from __future__ import annotations

import struct
import zlib
from itertools import accumulate, groupby
from operator import lshift as _lshift
from operator import sub as _sub
from collections.abc import Sequence

MISSING = -(1 << 63)
MASK64 = (1 << 64) - 1
MAX_S8B = (1 << 60) - 1

EMPTY, CONSTANT, FRAME, DELTA, DOD = 0, 1, 2, 3, 4

SEL_COUNT = (240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1)
SEL_BITS = (0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60)

_U32 = struct.Struct("<I")
_U64 = struct.Struct("<Q")
_I64 = struct.Struct("<q")


class Corrupt(Exception):
    """Input bytes do not decode."""


class Overflow(Exception):
    """Values span more than Simple-8b can hold."""


def crc32(data: bytes | bytearray | memoryview) -> int:
    return zlib.crc32(data) & 0xFFFFFFFF


def zigzag(v: int) -> int:
    """i64 -> u64 (v wraps to i64 first)."""
    v &= MASK64
    if v >> 63:
        return ((v << 1) & MASK64) ^ MASK64
    return (v << 1) & MASK64


def unzigzag(u: int) -> int:
    v = (u >> 1) ^ -(u & 1)
    # result of a u64 input is already within i64
    return v


def wrap(v: int) -> int:
    v &= MASK64
    return v - (1 << 64) if v >> 63 else v


# ---------------------------------------------------------------- byte buffer

def put_varint(b: bytearray, v: int) -> None:
    while v >= 0x80:
        b.append((v & 0x7F) | 0x80)
        v >>= 7
    b.append(v)


def put_svarint(b: bytearray, v: int) -> None:
    put_varint(b, zigzag(v))


def put_str(b: bytearray, s: bytes) -> None:
    put_varint(b, len(s))
    b += s


class Reader:
    """Bounds-checked reader over bytes; every failure raises Corrupt."""

    __slots__ = ("data", "pos")

    def __init__(self, data: bytes | bytearray | memoryview, pos: int = 0) -> None:
        self.data = data
        self.pos = pos

    def rest(self) -> int:
        return len(self.data) - self.pos

    def byte(self) -> int:
        p = self.pos
        if p >= len(self.data):
            raise Corrupt()
        self.pos = p + 1
        return self.data[p]

    def take(self, n: int) -> bytes:
        p = self.pos
        if n < 0 or n > len(self.data) - p:
            raise Corrupt()
        self.pos = p + n
        return bytes(self.data[p:p + n])

    def skip(self, n: int) -> int:
        p = self.pos
        if n < 0 or n > len(self.data) - p:
            raise Corrupt()
        self.pos = p + n
        return p

    def varint(self) -> int:
        data = self.data
        p = self.pos
        n = len(data)
        v = 0
        shift = 0
        while True:
            if p >= n:
                raise Corrupt()
            b = data[p]
            p += 1
            if shift == 63 and b > 1:
                raise Corrupt()
            v |= (b & 0x7F) << shift
            if b < 0x80:
                self.pos = p
                return v
            shift += 7
            if shift > 63:
                raise Corrupt()

    def svarint(self) -> int:
        return unzigzag(self.varint())

    def u8(self) -> int:
        return self.byte()

    def u16(self) -> int:
        p = self.skip(2)
        return self.data[p] | (self.data[p + 1] << 8)

    def u32(self) -> int:
        p = self.skip(4)
        v: int = _U32.unpack_from(self.data, p)[0]
        return v

    def i32(self) -> int:
        v = self.u32()
        return v - (1 << 32) if v >> 31 else v

    def u64(self) -> int:
        p = self.skip(8)
        v: int = _U64.unpack_from(self.data, p)[0]
        return v

    def i64(self) -> int:
        p = self.skip(8)
        v: int = _I64.unpack_from(self.data, p)[0]
        return v

    def str(self) -> bytes:
        n = self.varint()
        if n > self.rest():
            raise Corrupt()
        return self.take(n)


# ---------------------------------------------------------------- Simple-8b

_SEL_MAX = tuple((1 << b) - 1 for b in SEL_BITS)
# shifts of each value in a word of selector s: SEL_SHIFTS[s][k] = k * bits
_SEL_SHIFTS = tuple(tuple(range(0, b * n, b)) if b else () for b, n in zip(SEL_BITS, SEL_COUNT))


def s8b_encode(out: bytearray, vals: Sequence[int]) -> int:
    """Append Simple-8b words for vals (each 0 <= v <= MAX_S8B); returns the
    word count. Each word's selector as the Zig encoder picks it: a full
    zero run (240 or 120) if one starts here, else the first selector from
    2 whose count of values all fit its width (each candidate is checked at
    its first value, then with max() over its slice)."""
    n_all = len(vals)
    i = 0
    words: list[int] = []
    while i < n_all:
        rem = n_all - i
        v0 = vals[i]
        # zero runs (selectors 0 and 1) only for full runs
        if rem >= 120 and v0 == 0:
            if rem >= 240 and not any(vals[i:i + 240]):
                words.append(0)
                i += 240
                continue
            if not any(vals[i:i + 120]):
                words.append(1 << 60)
                i += 120
                continue
        for s in range(2, 16):
            mx = _SEL_MAX[s]
            if v0 > mx:
                continue
            n = SEL_COUNT[s] if SEL_COUNT[s] < rem else rem
            if n == 1:
                words.append((s << 60) | v0)
                i += 1
                break
            seg = vals[i:i + n]
            if max(seg) <= mx:
                # the fields do not overlap, so their sum is their OR
                words.append((s << 60) | sum(map(_lshift, seg, _SEL_SHIFTS[s])))
                i += n
                break
        else:
            raise Overflow()  # a value above MAX_S8B
    out += struct.pack("<%dQ" % len(words), *words)
    return len(words)


def s8b_decode(r: Reader, nwords: int, count: int) -> list[int]:
    """Decode exactly `count` values from nwords words."""
    out: list[int] = []
    data = r.data
    if nwords * 8 > r.rest():
        raise Corrupt()
    p = r.pos
    unpack = _U64.unpack_from
    for _ in range(nwords):
        word = unpack(data, p)[0]
        p += 8
        sel = word >> 60
        n = SEL_COUNT[sel]
        left = count - len(out)
        take = n if n < left else left
        if take == 0:
            raise Corrupt()
        if sel < 2:
            if n > left:
                raise Corrupt()
            out.extend([0] * n)
        else:
            bits = SEL_BITS[sel]
            mask = (1 << bits) - 1
            if take == 1:
                out.append(word & mask)
            else:
                out.extend([(word >> (bits * k)) & mask for k in range(take)])
    r.pos = p
    if len(out) != count:
        raise Corrupt()
    return out


# ---------------------------------------------------------------- columns

I64_MIN, I64_MAX = -(1 << 63), (1 << 63) - 1


def _zigzags(ds: list[int]) -> list[int]:
    """zigzag of each value (each wrapped to i64 first)."""
    if ds and (min(ds) < I64_MIN or max(ds) > I64_MAX):
        ds = [wrap(d) for d in ds]
    # within i64, d >> 63 is 0 or -1: the two's-complement zigzag
    return [(d << 1) ^ (d >> 63) for d in ds]


def _mode_inputs(vals: list[int]) -> list[tuple[int, bytearray, list[int]]]:
    """(mode, header bytes, Simple-8b inputs) of FRAME, DELTA and DOD for
    vals within i64. The differences are taken a list at a time, once for
    both difference modes."""
    lo = min(vals)
    frame = bytearray()
    put_svarint(frame, lo)
    first = bytearray()
    put_svarint(first, vals[0])
    ds = list(map(_sub, vals[1:], vals[:-1]))
    # vals within i64: v - lo is already within u64
    out = [(FRAME, frame, [v - lo for v in vals]), (DELTA, first, _zigzags(ds))]
    dod = bytearray(first)
    if len(vals) < 2:
        out.append((DOD, dod, []))
        return out
    if min(ds) < I64_MIN or max(ds) > I64_MAX:
        ds = [wrap(d) for d in ds]
    put_svarint(dod, ds[0])
    out.append((DOD, dod, _zigzags(list(map(_sub, ds[1:], ds[:-1])))))
    return out


def _encode_mode(mode: int, vals: list[int]) -> bytearray | None:
    """One mode's encoding, value by value (vals outside i64)."""
    out = bytearray()
    if mode == FRAME:
        lo = min(vals)
        put_svarint(out, lo)
        u = [(v - lo) & MASK64 for v in vals]
    elif mode == DELTA:
        put_svarint(out, vals[0])
        u = []
        prev = vals[0]
        for v in vals[1:]:
            u.append(zigzag(v - prev))
            prev = v
    else:  # DOD
        put_svarint(out, vals[0])
        u = []
        if len(vals) >= 2:
            pd = wrap(vals[1] - vals[0])
            put_svarint(out, pd)
            prev = vals[1]
            for v in vals[2:]:
                d = wrap(v - prev)
                u.append(zigzag(d - pd))
                pd = d
                prev = v
    if u and max(u) > MAX_S8B:
        return None
    words = bytearray()
    nw = s8b_encode(words, u)
    put_varint(out, nw)
    out += words
    return out


def encode_column(out: bytearray, slots: Sequence[int]) -> None:
    """Encode one column (MISSING = absent) onto out."""
    runs: list[int] = []
    vals: list[int]
    if MISSING not in slots:
        # every slot present: one run (the common case)
        runs.append(len(slots))
        vals = list(slots)
    else:
        # runs of present and absent slots, present first (a run of 0 when
        # the column starts absent)
        for present, grp in groupby(slots, MISSING.__ne__):
            if not runs and not present:
                runs.append(0)
            runs.append(len(list(grp)))
        vals = [v for v in slots if v != MISSING]
    put_varint(out, len(runs))
    for x in runs:
        put_varint(out, x)
    if not vals:
        out.append(EMPTY)
        return
    v0 = vals[0]
    if vals.count(v0) == len(vals):
        out.append(CONSTANT)
        put_svarint(out, v0)
        return
    if min(vals) < I64_MIN or max(vals) > I64_MAX:
        best: bytearray | None = None
        best_mode = 0
        for m in (FRAME, DELTA, DOD):
            cand = _encode_mode(m, vals)
            if cand is None:
                continue
            if best is None or len(cand) < len(best):
                best = cand
                best_mode = m
        if best is None:
            raise Overflow()
        out.append(best_mode)
        out += best
        return
    # every mode encoded in full; the shortest wins (ties: the earlier mode)
    best_c: bytearray | None = None
    best_m = 0
    for m, hdr, u in _mode_inputs(vals):
        if u and max(u) > MAX_S8B:
            continue
        words = bytearray()
        nw = s8b_encode(words, u)
        put_varint(hdr, nw)
        hdr += words
        if best_c is None or len(hdr) < len(best_c):
            best_c = hdr
            best_m = m
    if best_c is None:
        raise Overflow()
    out.append(best_m)
    out += best_c


def _wrapped(vals: list[int]) -> list[int]:
    """vals, each wrapped to i64 (the list itself when all already are)."""
    if vals and (min(vals) < I64_MIN or max(vals) > I64_MAX):
        return [wrap(v) for v in vals]
    return vals


def _read_words(r: Reader, count: int) -> list[int]:
    nw = r.varint()
    if nw > r.rest() // 8:
        raise Corrupt()
    return s8b_decode(r, nw, count)


def decode_column(r: Reader, nslots: int) -> list[int]:
    """Decode a column of nslots slots (MISSING where absent)."""
    nruns = r.varint()
    if nruns == 0 or nruns > nslots + 1:
        raise Corrupt()
    runs: list[int] = []
    pos = 0
    npresent = 0
    present = True
    for _ in range(nruns):
        run = r.varint()
        if run > nslots - pos:
            raise Corrupt()
        runs.append(run)
        if present:
            npresent += run
        pos += run
        present = not present
    if pos != nslots:
        raise Corrupt()
    mode = r.byte()
    if mode > DOD:
        raise Corrupt()
    if mode == EMPTY:
        if npresent != 0:
            raise Corrupt()
        return [MISSING] * nslots
    if npresent == 0:
        raise Corrupt()
    if mode == CONSTANT:
        c = wrap(r.svarint())
        vals = [c] * npresent
    elif mode == FRAME:
        lo = r.svarint()
        u = _read_words(r, npresent)
        vals = _wrapped([lo + x for x in u])
    elif mode == DELTA:
        # running sums a list at a time; wrapping each sum on the way or
        # only at the end gives the same i64 values (sums mod 2^64)
        prev = wrap(r.svarint())
        u = _read_words(r, npresent - 1)
        vals = _wrapped(list(accumulate([(x >> 1) ^ -(x & 1) for x in u], initial=prev)))
    else:
        prev = wrap(r.svarint())
        vals = [prev]
        if npresent >= 2:
            d = wrap(r.svarint())
            u = _read_words(r, npresent - 2)
            ds = accumulate([(x >> 1) ^ -(x & 1) for x in u], initial=d)
            vals = _wrapped(list(accumulate(ds, initial=prev)))
        else:
            _read_words(r, 0)
    if nruns == 1:
        return vals
    out: list[int] = []
    j = 0
    present = True
    for run in runs:
        if present:
            out.extend(vals[j:j + run])
            j += run
        else:
            out.extend([MISSING] * run)
        present = not present
    return out


def dec(b: bytes) -> str:
    """Bytes from disk or the wire -> str; non-UTF-8 survives a round trip."""
    return b.decode("utf-8", "surrogateescape")


def enc(s: str) -> bytes:
    return s.encode("utf-8", "surrogateescape")
