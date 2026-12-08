"""Column codec: integer series <-> compact bytes (docs/FORMAT.md, "Column encoding").

presence runs, a mode byte (0 empty, 1 const, 2 frame-of-reference, 3 delta,
4 delta-of-delta) and Simple-8b words. The encoder tries modes 2-4 and keeps
the shortest (ties: the earlier mode), byte-identical to the Zig encoder.
"""
from __future__ import annotations

import struct
import zlib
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

def s8b_encode(out: bytearray, vals: Sequence[int]) -> int:
    """Append Simple-8b words for vals (each <= MAX_S8B); returns the word count."""
    n_all = len(vals)
    bl = [v.bit_length() for v in vals]
    i = 0
    words = 0
    pack = _U64.pack
    while i < n_all:
        rem = n_all - i
        sel = -1
        # zero runs (selectors 0 and 1) only for full runs
        if rem >= 120 and bl[i] == 0:
            z = 0
            lim = 240 if rem >= 240 else 120
            while z < lim and bl[i + z] == 0:
                z += 1
            if z >= 240:
                sel = 0
            elif z >= 120:
                sel = 1
        if sel < 0:
            # pm[k] = max bit length of vals[i..i+k]
            pm: list[int] = []
            m = 0
            for s in range(2, 16):
                n = SEL_COUNT[s] if SEL_COUNT[s] < rem else rem
                bits = SEL_BITS[s]
                if n <= len(pm):
                    if pm[n - 1] <= bits:
                        sel = s
                        break
                    continue
                ok = True
                while len(pm) < n:
                    x = bl[i + len(pm)]
                    if x > m:
                        m = x
                    pm.append(m)
                    if m > bits:
                        ok = False
                        break
                if ok:
                    sel = s
                    break
            assert sel >= 2
        n = SEL_COUNT[sel] if SEL_COUNT[sel] < rem else rem
        word = sel << 60
        if sel >= 2:
            bits = SEL_BITS[sel]
            sh = 0
            for v in vals[i:i + n]:
                word |= v << sh
                sh += bits
        out += pack(word)
        words += 1
        i += n
    return words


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

def _encode_mode(mode: int, vals: list[int]) -> bytearray | None:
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
    vals: list[int] = []
    present = True
    run = 0
    for v in slots:
        p = v != MISSING
        if p != present:
            runs.append(run)
            run = 0
            present = p
        run += 1
        if p:
            vals.append(v)
    runs.append(run)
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
        vals = [wrap(lo + x) for x in u]
    elif mode == DELTA:
        prev = wrap(r.svarint())
        u = _read_words(r, npresent - 1)
        vals = [prev]
        for x in u:
            prev = wrap(prev + ((x >> 1) ^ -(x & 1)))
            vals.append(prev)
    else:
        prev = wrap(r.svarint())
        vals = [prev]
        if npresent >= 2:
            d = wrap(r.svarint())
            prev = wrap(prev + d)
            vals.append(prev)
            u = _read_words(r, npresent - 2)
            for x in u:
                d = wrap(d + ((x >> 1) ^ -(x & 1)))
                prev = wrap(prev + d)
                vals.append(prev)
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
