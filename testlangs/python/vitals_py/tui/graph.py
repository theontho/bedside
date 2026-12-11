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


class Grad:
    __slots__ = ("s", "m", "e")

    def __init__(self, s: int, m: int, e: int) -> None:
        self.s = s
        self.m = m
        self.e = e

    def at(self, frac_in: float) -> int:
        """Colour at frac (0..1), quantized to 1/200 steps. fclamp, @round
        and mix are written out here: the values are finite and not
        negative, so rounding half away from zero is truncation plus one at
        a half or more."""
        if not (frac_in <= 1.0):
            x = 200.0  # also NaN, as fclamp
        elif frac_in < 0.0:
            x = 0.0
        else:
            x = frac_in * 200
        q = int(x)
        if x - q >= 0.5:
            q += 1
        f = q / 200
        if f < 0.5:
            a = self.s
            b = self.m
            k = f * 2
        else:
            a = self.m
            b = self.e
            k = (f - 0.5) * 2
        k8 = 0
        for sh in (16, 8, 0):
            ca = (a >> sh) & 0xFF
            v = ca + (((b >> sh) & 0xFF) - ca) * k
            if v < 0.0:
                v = 0.0
            elif v > 255.0:
                v = 255.0
            i = int(v)
            if v - i >= 0.5:
                i += 1
            k8 = (k8 << 8) | i
        return (T.K_RGB << 24) | k8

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


def cell(l: int, r: int, d: int) -> int:
    bits = 0
    for k in range(min(l, 4)):
        bits |= 1 << (_UP_LEFT[k] if d == UP else _UP_LEFT[3 - k])
    for k in range(min(r, 4)):
        bits |= 1 << (_UP_RIGHT[k] if d == UP else _UP_RIGHT[3 - k])
    return 0x2800 + bits


def level(v: float | None, top: float, h: int) -> int:
    if v is None:
        return 0
    if not (top > 0) or not (v > 0):
        return 0
    return max(dots_of(v / top, h * 4), 1)


def dots_of(frac: float, dots: int) -> int:
    """int(round_half_away(fclamp(frac, 0, 1) * dots)), without the calls:
    the product is finite and not negative, so rounding half away from zero
    is truncation plus one at a half or more."""
    if not (frac <= 1.0):
        frac = 1.0  # also NaN, as fclamp
    elif frac < 0.0:
        frac = 0.0
    x = frac * dots
    i = int(x)
    return i + 1 if x - i >= 0.5 else i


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
    sw = s.w
    if x < 0 or y < 0 or x + w > sw or y + h > s.h:
        _draw_cells(s, x, y, w, h, vals, o, up, bgst)
        return
    # each column's cells as Zig draws them, then stored into the screen's
    # column with one slice assignment each for characters and styles
    height = o.color == HEIGHT
    grad_at = o.grad.at
    ch = s.ch
    st = s.st
    span = h * sw
    i = y * sw + x
    d = o.dir
    bl = o.baseline
    fh = float(h)
    for cx in range(w):
        vl = vals[2 * cx]
        vr = vals[2 * cx + 1]
        ll = level(vl, top, h)
        lr = level(vr, top, h)
        vmax = max(vl if vl is not None else 0.0, vr if vr is not None else 0.0)
        chs: list[int] = []
        sts: list[int] = []
        for r in range(h):
            base = (h - 1 - r) * 4 if up else r * 4
            fl = min(4, max(ll - base, 0))
            fr = min(4, max(lr - base, 0))
            if fl == 0 and fr == 0:
                if bl is not None and ((r == h - 1) if up else (r == 0)):
                    chs.append(cell(1, 1, d))
                    sts.append(bl)
                    continue
                chs.append(32)
                sts.append(bgst)
                continue
            if height:
                frac = float(h - r if up else r + 1) / fh
            else:
                frac = vmax / top if top > 0 else 0.0
            chs.append(cell(fl, fr, d))
            sts.append(bgst | grad_at(frac))
        j = i + cx
        ch[j:j + span:sw] = chs
        st[j:j + span:sw] = sts


def _draw_cells(s: Screen, x: int, y: int, w: int, h: int, vals: list[float | None], o: Opts, up: bool,
                bgst: int) -> None:
    """draw, cell by cell, for a graph not wholly on the screen (each cell
    off it counts as clipped)."""
    top = o.top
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
    if x >= 0 and y >= 0 and x + w <= s.w and y < s.h:
        # wholly on the screen: the row's cells as Zig computes them, stored
        # with one slice assignment
        sts = [o.grad.at(1 - (float(i) + 1) / fw + 1 / fw if o.reverse else (float(i) + 1) / fw)
               if i < n else o.empty for i in range(w)]
        i0 = y * s.w + x
        s.ch[i0:i0 + w] = [0x25A0] * w
        s.st[i0:i0 + w] = sts
        return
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
