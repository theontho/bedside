"""Braille graphs and gradient meters (graph.zig). A braille cell holds 2x4 dots,
so a graph of w x h cells shows 2w samples at 4h levels."""
from __future__ import annotations

import math
from typing import Any, Protocol

from ..util import round_half_away
from . import term as T
from .term import Screen

UP, DOWN = 0, 1
HEIGHT, VALUE = 0, 1


class Source(Protocol):
    def at(self, n: int, i: int) -> float | None: ...


def fclamp(v: float, lo: float, hi: float) -> float:
    """std.math.clamp on floats: @max(lo, @min(v, hi)); NaN gives hi."""
    if v != v:
        return hi
    return lo if v < lo else (hi if v > hi else v)


def fdiv(a: float, b: float) -> float:
    """IEEE division as Zig does it: x/0 is +-inf, 0/0 is NaN."""
    try:
        return a / b
    except ZeroDivisionError:
        if a != a or a == 0:
            return math.nan
        return math.copysign(math.inf, a) * math.copysign(1.0, b)


def _mix(a: int, b: int, k: float) -> int:
    v = float(a) + (float(b) - float(a)) * k
    return int(round_half_away(fclamp(v, 0.0, 255.0)))


class Grad:
    __slots__ = ("s", "m", "e", "_cache")

    def __init__(self, s: int, m: int, e: int) -> None:
        self.s = s
        self.m = m
        self.e = e
        self._cache: dict[int, int] = {}

    def at(self, frac_in: float) -> int:
        fr = fclamp(frac_in, 0.0, 1.0)
        q = int(round_half_away(fr * 200))
        r = self._cache.get(q)
        if r is not None:
            return r
        f = q / 200
        a = self.s if f < 0.5 else self.m
        b = self.m if f < 0.5 else self.e
        k = f * 2 if f < 0.5 else (f - 0.5) * 2
        r = T.rgb(_mix(T.r8(a), T.r8(b), k), _mix(T.g8(a), T.g8(b), k), _mix(T.b8(a), T.b8(b), k))
        self._cache[q] = r
        return r

    def __eq__(self, o: object) -> bool:
        return isinstance(o, Grad) and (self.s, self.m, self.e) == (o.s, o.m, o.e)

    def __hash__(self) -> int:
        return hash((self.s, self.m, self.e))


DEFAULT_GRAD = Grad(T.rgb(0x77, 0xCA, 0x9B), T.rgb(0xCB, 0xC0, 0x6C), T.rgb(0xDC, 0x4C, 0x4C))


def gradient(frac: float) -> int:
    return DEFAULT_GRAD.at(frac)


BG = T.rgb(0x24, 0x26, 0x2B)
METER_BG = T.rgb(0x40, 0x40, 0x40)

_UP_LEFT = (6, 2, 1, 0)
_UP_RIGHT = (7, 5, 4, 3)
_CELL: dict[tuple[int, int, int], int] = {}


def cell(l: int, r: int, d: int) -> int:
    key = (l, r, d)
    c = _CELL.get(key)
    if c is not None:
        return c
    bits = 0
    for k in range(min(l, 4)):
        bits |= 1 << (_UP_LEFT[k] if d == UP else _UP_LEFT[3 - k])
    for k in range(min(r, 4)):
        bits |= 1 << (_UP_RIGHT[k] if d == UP else _UP_RIGHT[3 - k])
    c = 0x2800 + bits
    _CELL[key] = c
    return c


def level(v: float | None, top: float, h: int) -> int:
    if v is None:
        return 0
    if not (top > 0) or not (v > 0):
        return 0
    dots = float(h * 4)
    lv = int(round_half_away(fclamp(v / top, 0.0, 1.0) * dots))
    return max(lv, 1)


class Opts:
    __slots__ = ("top", "dir", "color", "grad", "background", "baseline")

    def __init__(self, top: float = 100, dir: int = UP, color: int = HEIGHT, grad: Grad = DEFAULT_GRAD,
                 background: bool = False, baseline: int | None = None) -> None:
        self.top = top
        self.dir = dir
        self.color = color
        self.grad = grad
        self.background = background
        self.baseline = baseline


def draw(s: Screen, x: int, y: int, w: int, h: int, src: Any, o: Opts) -> None:
    if w == 0 or h == 0:
        return
    n = 2 * w
    up = o.dir == UP
    bgst = T.style(bg=BG) if o.background else 0
    top = o.top
    vals = values(src, n)
    put = s.put
    for cx in range(w):
        vl = vals[2 * cx]
        vr = vals[2 * cx + 1]
        ll = level(vl, top, h)
        lr = level(vr, top, h)
        vmax = max(vl if vl is not None else 0.0, vr if vr is not None else 0.0)
        for r in range(h):
            base = (h - 1 - r) * 4 if up else r * 4
            fl = min(4, max(ll - base, 0))
            fr = min(4, max(lr - base, 0))
            if fl == 0 and fr == 0:
                base_row = (r == h - 1) if up else (r == 0)
                if o.baseline is not None and base_row:
                    put(x + cx, y + r, cell(1, 1, o.dir), o.baseline)
                    continue
                put(x + cx, y + r, 32, bgst)
                continue
            if o.color == HEIGHT:
                frac = float(h - r if up else r + 1) / float(h)
            else:
                frac = vmax / top if top > 0 else 0.0
            put(x + cx, y + r, cell(fl, fr, o.dir), bgst | o.grad.at(frac))


def values(src: Any, n: int) -> list[float | None]:
    """The last n values of a source (None for gaps)."""
    f = getattr(src, "last", None)
    if f is not None:
        return f(n)  # type: ignore[no-any-return]
    return [src.at(n, i) for i in range(n)]


class MeterOpts:
    __slots__ = ("grad", "empty", "reverse")

    def __init__(self, grad: Grad = DEFAULT_GRAD, empty: int = METER_BG, reverse: bool = False) -> None:
        self.grad = grad
        self.empty = empty
        self.reverse = reverse


def meter(s: Screen, x: int, y: int, w: int, pct: float | None, o: MeterOpts) -> None:
    if pct is None:
        s.repeat(x, y, 0x25A0, w, o.empty)
        return
    fw = float(w)
    n = int(round_half_away(fclamp(pct, 0.0, 100.0) / 100 * fw))
    for i in range(w):
        pos = (float(i) + 1) / fw
        if i < n:
            s.put(x + i, y, 0x25A0, o.grad.at(1 - pos + 1 / fw if o.reverse else pos))
        else:
            s.put(x + i, y, 0x25A0, o.empty)


def nice_top(mx: float) -> float:
    if not (mx > 0):
        return 1.0
    e = math.floor(math.log10(mx))
    p = math.pow(10, e)
    for m in (1.0, 2.0, 5.0, 10.0):
        if m * p >= mx * (1 - 1e-12):
            return m * p
    return 10 * p


class Slice:
    """Values as a source; NaN = missing."""
    __slots__ = ("v",)

    def __init__(self, v: Any) -> None:
        self.v = v

    def at(self, n: int, i: int) -> float | None:
        ln = len(self.v)
        if n > ln:
            if i < n - ln:
                return None
            return self.at(ln, i - (n - ln))
        x = self.v[ln - n + i]
        return None if x != x else float(x)

    def last(self, n: int) -> list[float | None]:
        ln = len(self.v)
        if n > ln:
            out: list[float | None] = [None] * (n - ln)
            seg = self.v
        else:
            out = []
            seg = self.v[ln - n:]
        out.extend(None if x != x else float(x) for x in seg)
        return out

    def max(self, n: int) -> float:
        m = 0.0
        k = min(n, len(self.v))
        for x in self.v[len(self.v) - k:]:
            if x == x and x > m:
                m = float(x)
        return m
