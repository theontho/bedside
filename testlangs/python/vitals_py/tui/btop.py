"""btop-style view of the TUI (btop.zig): rounded boxes with titles in the
border, a large braille CPU graph beside per-core rows, memory parts with
their own graphs, disks with I/O sparklines and used bars, and a mirrored
network graph. Layout depends on the terminal size only, so boxes do not move
between frames."""
from __future__ import annotations

from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any

from .. import util
from ..util import round_half_away, zfmt, zpad
from . import btheme, graph
from . import term as T
from .graph import Grad, fclamp, fdiv
from .term import Screen, ucut, ulen

if TYPE_CHECKING:
    from .app import App, Hist, Power


@dataclass
class Rect:
    x: int = 0
    y: int = 0
    w: int = 0
    h: int = 0


WIDE, MEDIUM, NARROW, STRIP, TICKER = range(5)


@dataclass
class Plan:
    kind: int
    cpu: Rect
    mem: Rect
    disks: Rect
    net: Rect
    footer_y: int
    gpu: Rect = field(default_factory=Rect)
    power: Rect = field(default_factory=Rect)
    # process and sensors boxes (h = 0 when absent or toggled off)
    procs: Rect = field(default_factory=Rect)
    sensors: Rect = field(default_factory=Rect)


@dataclass
class Opts:
    """Which boxes exist. `flip` is the `o` key: it turns the process and
    sensors boxes off where they are on by default (wide, narrow, strip) and
    on where they are off (medium, where they take the net and disks areas)."""
    has_gpu: bool = False
    has_power: bool = False
    procs: bool = False
    sensors: bool = False
    flip: bool = False


def fits(w: int, h: int) -> bool:
    return w >= 16 and h >= 2


def plan(w: int, h: int, has_gpu: bool, has_power: bool) -> Plan:
    return plan_with(w, h, Opts(has_gpu=has_gpu, has_power=has_power))


def kind_of(w: int, h: int) -> int:
    """The kind of layout a size gets (the `o` key's meaning depends on it)."""
    if h < 6:
        return TICKER
    if h < 24 and w >= 48:
        return STRIP
    if w >= 150:
        return WIDE
    if w >= 100:
        return MEDIUM
    if h < 12:
        return STRIP
    return NARROW


_NO_OPTS = Opts()


def plan_with(w: int, h: int, o: Opts) -> Plan:
    has_gpu = o.has_gpu
    has_power = o.has_power
    panels = (o.procs or o.sensors) and not has_gpu
    if h < 6:
        return Plan(TICKER, Rect(), Rect(), Rect(), Rect(), h)
    avail = h - 1 if h >= 12 else h
    if h < 24 and w >= 48:
        return strip_plan(w, avail, has_power, o if (panels and not o.flip) else _NO_OPTS)
    if w >= 150 and panels and not o.flip:
        return wide_panels(w, avail, o)
    bottom = has_gpu or has_power
    if w >= 100:
        wide = w >= 150
        if bottom:
            ch = max(10, avail * (34 if wide else 32) // 100)
        else:
            ch = min(max(avail * 45 // 100, 10), avail - 10)
        rest = avail - ch
        mh = rest * 52 // 100 if bottom else rest
        bh = rest - mh
        p = Plan(WIDE if wide else MEDIUM, Rect(w=w, h=ch), Rect(), Rect(), Rect(), avail)
        if wide:
            mw = w * 27 // 100
            dw = w * 30 // 100
            p.mem = Rect(0, ch, mw, mh)
            p.disks = Rect(mw, ch, dw, mh)
            p.net = Rect(mw + dw, ch, w - mw - dw, mh)
        else:
            lw = w * 45 // 100
            dh = mh // 2
            p.mem = Rect(0, ch, lw, mh - dh)
            p.disks = Rect(0, ch + mh - dh, lw, dh)
            p.net = Rect(lw, ch, w - lw, mh)
        by = ch + mh
        if has_gpu and has_power:
            gw = w * 55 // 100
            p.gpu = Rect(0, by, gw, bh)
            p.power = Rect(gw, by, w - gw, bh)
        elif has_gpu:
            p.gpu = Rect(0, by, w, bh)
        elif has_power:
            p.power = Rect(0, by, w, bh)
        # medium with `o`: processes in the net area, sensors in the disks one
        if not wide and panels and o.flip:
            if o.procs:
                p.procs = p.net
                p.net = Rect()
                if o.sensors:
                    p.sensors = p.disks
                    p.disks = Rect()
            else:
                p.sensors = p.net
                p.net = Rect()
        return p
    if h < 12:
        return strip_plan(w, avail, has_power, o if (panels and not o.flip) else _NO_OPTS)
    # narrow: stacked; boxes join in priority order while their minimum
    # heights fit, then the rest is shared by weight
    order = (0, 1, 3, 4, 5, 2, 6, 7)  # cpu mem net gpu power disks procs sensors
    mins = (8, 4, 4, 5, 5, 5, 6, 5)
    weights = (30, 14, 12, 14, 15, 15, 24, 14)
    on_p = panels and not o.flip
    present = (True, True, True, True, has_gpu, has_power, on_p and o.procs, on_p and o.sensors)
    on = [False] * 8
    used = 0
    for i in order:
        if not present[i] or used + mins[i] > avail:
            continue
        on[i] = True
        used += mins[i]
    wsum = sum(weights[i] for i in range(8) if on[i])
    hs = [0] * 8
    left = avail - used
    for i in range(8):
        if on[i]:
            hs[i] = mins[i] + (avail - used) * weights[i] // wsum
            left -= hs[i] - mins[i]
    hs[0] += left
    rects: list[Rect] = []
    y = 0
    for i in range(8):
        rects.append(Rect(0, y, w if on[i] else 0, hs[i]))
        y += hs[i]
    return Plan(NARROW, rects[0], rects[1], rects[2], rects[3], avail, rects[4], rects[5], rects[6], rects[7])


def wide_panels(w: int, avail: int, o: Opts) -> Plan:
    """Wide with the process and sensors boxes: cpu on top; on the left a row
    of mem | disks | net and a row of power | sensors; processes take the
    right 36% at full height."""
    ch = max(10, avail * 34 // 100)
    rest = avail - ch
    pw = w * 36 // 100 if o.procs else 0
    lw = w - pw
    row2 = o.has_power or o.sensors
    mh = rest * 48 // 100 if row2 else rest
    bh = rest - mh
    p = Plan(WIDE, Rect(w=w, h=ch), Rect(), Rect(), Rect(), avail)
    mw = lw * 32 // 100
    dw = lw * 32 // 100
    p.mem = Rect(0, ch, mw, mh)
    p.disks = Rect(mw, ch, dw, mh)
    p.net = Rect(mw + dw, ch, lw - mw - dw, mh)
    by = ch + mh
    if o.has_power and o.sensors:
        ww = lw * 38 // 100
        p.power = Rect(0, by, ww, bh)
        p.sensors = Rect(ww, by, lw - ww, bh)
    elif o.has_power:
        p.power = Rect(0, by, lw, bh)
    elif o.sensors:
        p.sensors = Rect(0, by, lw, bh)
    if o.procs:
        p.procs = Rect(lw, ch, pw, rest)
    return p


def strip_plan(w: int, avail: int, has_power: bool, o: Opts = _NO_OPTS) -> Plan:
    mins = (30, 22, 22, 22, 24, 44, 28)  # cpu mem disks net power procs sensors
    weights = (60, 16, 12, 14, 14, 40, 18)
    order = (0, 1, 3, 4, 2, 5, 6)
    present = (True, True, True, True, has_power, o.procs, o.sensors)
    on = [False] * 7
    used = 0
    for i in order:
        if not present[i] or (i != 0 and used + mins[i] > w):
            continue
        on[i] = True
        used += min(mins[i], w)
    wsum = sum(weights[i] for i in range(7) if on[i])
    spare = max(w - used, 0)
    ws = [0] * 7
    left = spare
    for i in range(7):
        if on[i]:
            extra = spare * weights[i] // wsum
            ws[i] = min(mins[i], w) + extra
            left -= extra
    ws[0] += left
    rects: list[Rect] = []
    x = 0
    for i in range(7):
        rects.append(Rect(x, 0, ws[i], avail if on[i] else 0))
        x += ws[i]
    return Plan(STRIP, rects[0], rects[1], rects[2], rects[3], avail, Rect(), rects[4], rects[5], rects[6])


# ---------------------------------------------------------------- colours

def TH() -> btheme.Theme:
    return btheme.cur


def st(k: int) -> int:
    return k


PLAIN = 0
BOLD = T.BOLD


def title_st() -> int:
    return btheme.cur.title | T.BOLD


def hi_st() -> int:
    return btheme.cur.hi_fg | T.BOLD


def gtext() -> int:
    return btheme.cur.graph_text


def div_st() -> int:
    return btheme.cur.div_line


def inactive() -> int:
    return btheme.cur.inactive_fg


def warn_st() -> int:
    return btheme.cur.available.e


def pct_style(p: float | None) -> int:
    if p is None:
        return inactive()
    return btheme.cur.cpu.at(p / 100)


def temp_style(t: float) -> int:
    return btheme.cur.temp.at(t / 100)


def _avg_ink(a: int, b: int) -> int:
    return T.rgb((T.r8(a) + T.r8(b)) // 2, (T.g8(a) + T.g8(b)) // 2, (T.b8(a) + T.b8(b)) // 2)


def pwr_box_ink() -> int:
    return _avg_ink(btheme.cur.mem_box, btheme.cur.proc_box)


def paint_theme(s: Screen) -> None:
    fg = btheme.cur.main_fg
    bgk = btheme.cur.main_bg
    paint_bg = btheme.opts.background
    mask = T.INK_MASK
    bgmask = mask << 26
    out = s.st
    # every cell tested, as Zig; the grid rebuilt in one pass. An ink's
    # kind is its bits from 24 up: default (0) takes the theme's colour
    fkind = mask & ~0xFFFFFF
    bkind = fkind << 26
    nfg = ~mask
    if paint_bg:
        nbg = ~bgmask
        bgv = bgk << 26
        out[:] = [((v & nfg) | fg if not v & fkind else v) & nbg | bgv if not v & bkind else
                  ((v & nfg) | fg if not v & fkind else v) for v in out]
    else:
        out[:] = [(v & nfg) | fg if not v & fkind else v for v in out]


# ---------------------------------------------------------------- region writer

class Reg:
    __slots__ = ("s", "r")

    def __init__(self, s: Screen, r: Rect) -> None:
        self.s = s
        self.r = r

    def put(self, x: int, y: int, ch: int, sty: int) -> None:
        if x >= self.r.w or y >= self.r.h:
            self.s.clipped += 1
            return
        self.s.put(self.r.x + x, self.r.y + y, ch, sty)

    def text(self, x: int, y: int, s: str, sty: int) -> int:
        if not s:
            return 0
        if x >= self.r.w or y >= self.r.h:
            self.s.clipped += 1
            return 0
        return self.s.text(self.r.x + x, self.r.y + y, s, sty, self.r.w - x)

    def text_r(self, end: int, y: int, s: str, sty: int) -> None:
        n = ulen(s)
        if n > end:
            return
        self.text(end - n, y, s, sty)

    def sub(self, x: int, y: int, w: int, h: int) -> Reg:
        cx = min(x, self.r.w)
        cy = min(y, self.r.h)
        return Reg(self.s, Rect(self.r.x + cx, self.r.y + cy, min(w, self.r.w - cx), min(h, self.r.h - cy)))

    def graph_at(self, x: int, y: int, w: int, h: int, src: Any, o: graph.Opts) -> None:
        if w == 0 or h == 0:
            return
        if x + w > self.r.w or y + h > self.r.h:
            self.s.clipped += 1
            return
        graph.draw(self.s, self.r.x + x, self.r.y + y, w, h, src, o)

    def meter_at(self, x: int, y: int, w: int, pct: float | None) -> None:
        self.meter_g(x, y, w, pct, btheme.cur.cpu)

    def meter_g(self, x: int, y: int, w: int, pct: float | None, grad: Grad) -> None:
        if w == 0:
            return
        if x + w > self.r.w or y >= self.r.h:
            self.s.clipped += 1
            return
        graph.meter(self.s, self.r.x + x, self.r.y + y, w, pct, graph.MeterOpts(grad=grad, empty=btheme.cur.meter_bg))


bare = False
BARE_BELOW = 40


def frame_fast(s: Screen, r: Rect, col: int, rd: bool) -> bool:
    """A full frame (r at least 2x2) wholly on the screen, drawn a line at a
    time; false (nothing drawn) when part of it is off the screen."""
    if not (r.x >= 0 and r.y >= 0 and r.x + r.w <= s.w and r.y + r.h <= s.h):
        return False
    sw = s.w
    top = r.y * sw + r.x
    bot = (r.y + r.h - 1) * sw + r.x
    ch = s.ch
    st = s.st
    ch[top] = 0x256D if rd else 0x250C
    ch[top + r.w - 1] = 0x256E if rd else 0x2510
    ch[bot] = 0x2570 if rd else 0x2514
    ch[bot + r.w - 1] = 0x256F if rd else 0x2518
    ch[top + 1:top + r.w - 1] = [0x2500] * (r.w - 2)
    ch[bot + 1:bot + r.w - 1] = [0x2500] * (r.w - 2)
    st[top:top + r.w] = [col] * r.w
    st[bot:bot + r.w] = [col] * r.w
    side = [0x2502] * (r.h - 2)
    sides = [col] * (r.h - 2)
    a = top + sw
    ch[a:bot:sw] = side
    st[a:bot:sw] = sides
    a += r.w - 1
    ch[a:bot:sw] = side
    st[a:bot:sw] = sides
    return True


def frame(s: Screen, r: Rect, col: int) -> None:
    g = Reg(s, r)
    if r.w < 2 or r.h < 2:
        return
    if bare:
        for x in range(r.w):
            g.put(x, 0, 0x2500, col)
        return
    rd = btheme.opts.rounded
    if frame_fast(s, r, col, rd):
        return
    g.put(0, 0, 0x256D if rd else 0x250C, col)
    g.put(r.w - 1, 0, 0x256E if rd else 0x2510, col)
    g.put(0, r.h - 1, 0x2570 if rd else 0x2514, col)
    g.put(r.w - 1, r.h - 1, 0x256F if rd else 0x2518, col)
    for x in range(1, r.w - 1):
        g.put(x, 0, 0x2500, col)
        g.put(x, r.h - 1, 0x2500, col)
    for y in range(1, r.h - 1):
        g.put(0, y, 0x2502, col)
        g.put(r.w - 1, y, 0x2502, col)


def box(s: Screen, r: Rect, col: int, num: str, title: str) -> Reg:
    g = Reg(s, r)
    if r.w < 4 or r.h < 2:
        return g.sub(0, 0, 0, 0)
    frame(s, r, col)
    tag(s, r, 2, 0, col, [(num, hi_st()), (title, title_st())], False)
    if bare:
        return g.sub(0, 1, r.w, r.h - 1)
    return g.sub(1, 1, r.w - 2, r.h - 2)


Seg = tuple[str, int]


def tag_width(segs: list[Seg]) -> int:
    return 2 + sum(ulen(t) for t, _ in segs)


def tag(s: Screen, r: Rect, x: int, y: int, col: int, segs: list[Seg], bottom: bool) -> int:
    w = tag_width(segs)
    if x < 1 or x + w + 1 > r.w or w == 2:
        return 0
    g = Reg(s, r)
    g.put(x, y, 0x2518 if bottom else 0x2510, col)
    cx = x + 1
    for t, sty in segs:
        cx += g.text(cx, y, t, sty)
    g.put(cx, y, 0x2514 if bottom else 0x250C, col)
    return w


def tag_r(s: Screen, r: Rect, end: int, y: int, col: int, segs: list[Seg], bottom: bool) -> int:
    w = tag_width(segs)
    if end < w + 1:
        return 0
    return tag(s, r, end - w, y, col, segs, bottom)


def border_text(s: Screen, r: Rect, x: int, y: int, t: str, sty: int) -> None:
    n = ulen(t)
    if x < 1 or x + n + 1 > r.w:
        return
    Reg(s, r).text(x, y, t, sty)


# ---------------------------------------------------------------- sources

class Zoom:
    """Zoom buckets resampled to the graph width (max of each span)."""
    __slots__ = ("z",)

    def __init__(self, z: Any) -> None:
        self.z = z

    def at(self, n: int, i: int) -> float | None:
        z = self.z
        ln = len(z)
        if ln == 0 or n == 0:
            return None
        lo = i * ln // n
        hi = max(lo + 1, (i + 1) * ln // n)
        m: float | None = None
        for x in z[lo:min(hi, ln)]:
            if x == x:
                m = x if m is None else (x if x > m else m)
        return m

    def last(self, n: int) -> list[float | None]:
        return [self.at(n, i) for i in range(n)]


class NoneSrc:
    def at(self, n: int, i: int) -> float | None:
        return None

    def last(self, n: int) -> list[float | None]:
        return [None] * n


NONE = NoneSrc()


def src_max(s: Any, n: int) -> float:
    m = 0.0
    for x in graph.values(s, n):
        if x is not None:
            m = _fmax(m, x)
    return m


class MaxSrc:
    __slots__ = ("srcs",)

    def __init__(self) -> None:
        self.srcs: list[Any] = []

    def last(self, n: int) -> list[float | None]:
        out: list[float | None] = [None] * n
        for s in self.srcs:
            for i, x in enumerate(graph.values(s, n)):
                if x is not None:
                    y = out[i]
                    out[i] = x if y is None else (x if x > y else y)
        return out

    def at(self, n: int, i: int) -> float | None:
        return self.last(n)[i]


def _fmax(a: float, b: float) -> float:
    if a != a:
        return b
    if b != b:
        return a
    return a if a >= b else b


def pick(app: App, h: Hist, z: Any) -> Any:
    return Zoom(z) if app.zoomed() else h


def track(app: App, name: str) -> Any:
    i = app.tracks.find(name)
    if i is None:
        return NONE
    if app.zoomed():
        return Zoom(app.tracks.z[i])
    return app.tracks.hist[i]


# ---------------------------------------------------------------- formatting

def _fit(s: str, cap: int) -> str:
    return s if len(s) <= cap or len(s.encode("utf-8", "surrogateescape")) <= cap else ""


def rate_str(bps: float, cap: int = 24) -> str:
    units = ("B/s", "KiB/s", "MiB/s", "GiB/s")
    v = bps
    i = 0
    while v >= 1024 and i < len(units) - 1:
        v /= 1024
        i += 1
    if i == 0:
        return _fit(f"{zfmt(v, 0)} {units[0]}", cap)
    if v < 10:
        return _fit(f"{zfmt(v, 2)} {units[i]}", cap)
    if v < 100:
        return _fit(f"{zfmt(v, 1)} {units[i]}", cap)
    return _fit(f"{zfmt(v, 0)} {units[i]}", cap)


def nice_rate(mx: float) -> float:
    unit = 1024.0
    while mx >= unit * 512 and unit < float(1 << 40):
        unit *= 1024
    return graph.nice_top(_fmax(mx, 1024) / unit) * unit


def mbps(bps: float, cap: int = 24) -> str:
    m = bps * 8 / 1e6
    if m < 10:
        return _fit(f"{zfmt(m, 2)} Mbps", cap)
    if m < 1000:
        return _fit(f"{zfmt(m, 1)} Mbps", cap)
    return _fit(f"{zfmt(m / 1000, 2)} Gbps", cap)


def mib(v: float, cap: int = 16) -> str:
    from .app import human
    return human(v * 1048576, "", cap)


def uptime_str(secs: int) -> str:
    if secs < 0:
        return ""
    d = secs // 86400
    h = secs % 86400 // 3600
    m = secs % 3600 // 60
    if d > 0:
        return _fit(f"up {d}d {h:02d}:{m:02d}", 32)
    return f"up {h:02d}:{m:02d}"


def pct0(p: float, cap: int = 8) -> str:
    return _fit(zfmt(p, 0) + "%", cap)


# ---------------------------------------------------------------- frame

def draw(app: App) -> None:
    global bare
    s = app.scr
    # a page taller than the window only where draw_paged says so
    app.vmax = 0
    app.vpage = 0
    lm = app.loading_msg()
    if lm is not None:
        draw_loading(app, lm)
        return
    pw = app.power(app.dir)
    has_power = False
    for name in app.dir.names:
        if name.startswith("p.") or (len(name) > 3 and "0" <= name[1] <= "9" and name.endswith(".pw")):
            has_power = True
    o = app.box_opts(has_power)
    p = plan_with(s.w, s.h, o)
    app.pv.want_procs = False
    app.pv.want_sensors = False
    bare = s.w < BARE_BELOW and p.kind == NARROW
    if p.kind == TICKER:
        draw_ticker(app)
        return
    if p.kind == NARROW:
        tp = tall_plan(s.w, p.footer_y, o)
        if tp is not None:
            draw_paged(app, tp, p.footer_y, pw)
            return
    app.vscroll = 0
    draw_boxes(app, p, pw)
    app.footer(p.footer_y, s.w)
    paint_theme(s)


def draw_boxes(app: App, p: Plan, pw: Power) -> None:
    from . import panels
    cpu_box(app, p.cpu, p.kind == NARROW or (p.kind == STRIP and p.cpu.w < 90))
    if p.mem.h > 0:
        mem_box(app, p.mem)
    if p.disks.h > 0:
        disk_box(app, p.disks)
    if p.net.h > 0:
        net_box(app, p.net)
    if p.power.h > 0:
        power_box(app, p.power, pw)
    if p.procs.h > 0:
        panels.proc_box(app, p.procs)
    if p.sensors.h > 0:
        panels.sensors_box(app, p.sensors)


# Heights a stacked box needs to be readable (cpu mem disks net gpu power
# procs sensors). A narrow window that cannot give every present box this
# much (a phone in portrait, a short split) gets a page this tall that
# scrolls, instead of dropping or squeezing boxes.
TALL_H = (14, 8, 7, 8, 9, 9, 14, 9)


def tall_plan(w: int, avail: int, o: Opts) -> Plan | None:
    """The narrow plan as a page taller than `avail` rows, or None when the
    boxes fit (the normal narrow plan is used)."""
    panels = (o.procs or o.sensors) and not o.has_gpu and not o.flip
    present = (True, True, True, True, o.has_gpu, o.has_power, panels and o.procs, panels and o.sensors)
    total = sum(th for on, th in zip(present, TALL_H) if on)
    if total <= avail:
        return None
    rects: list[Rect] = []
    y = 0
    for i in range(8):
        hh = TALL_H[i] if present[i] else 0
        rects.append(Rect(0, y, w if present[i] else 0, hh))
        y += hh
    return Plan(NARROW, rects[0], rects[1], rects[2], rects[3], total, rects[4], rects[5], rects[6], rects[7])


def draw_paged(app: App, tp: Plan, avail: int, pw: Power) -> None:
    """Draw the tall page off screen, then show its rows from app.vscroll."""
    w = app.scr.w
    total = tp.footer_y
    app.vscr.resize_grid(w, total)
    app.vmax = total - avail
    app.vpage = avail
    app.vscroll = min(app.vscroll, app.vmax)
    app.vscr.clear()
    app.vscr.clipped = 0
    app.scr, app.vscr = app.vscr, app.scr
    app.hits.dy = app.vscroll
    app.hits.clip_h = avail
    try:
        draw_boxes(app, tp, pw)
        paint_theme(app.scr)
    finally:
        app.scr, app.vscr = app.vscr, app.scr
        app.hits.dy = 0
        app.hits.clip_h = 1 << 62
    s = app.scr
    s.clipped += app.vscr.clipped
    a = app.vscroll * w
    s.ch[0:avail * w] = app.vscr.ch[a:a + avail * w]
    s.st[0:avail * w] = app.vscr.st[a:a + avail * w]
    app.footer(avail, w)
    paint_theme(s)


def draw_loading(app: App, msg: str) -> None:
    global bare
    s = app.scr
    p = plan(s.w, s.h, False, False)
    bare = s.w < BARE_BELOW and p.kind == NARROW
    if p.kind == TICKER:
        s.text(0, 0, app.host_name(), title_st(), s.w)
        if s.h > 1:
            s.text(0, 1, msg, PLAIN, s.w)
        paint_theme(s)
        return
    th = btheme.cur
    for r, col, t in ((p.cpu, th.cpu_box, "cpu"), (p.mem, th.mem_box, "mem"), (p.disks, th.mem_box, "disks"),
                      (p.net, th.net_box, "net")):
        if r.h == 0:
            continue
        inr = box(s, r, col, "", t)
        if inr.r.w == 0 or inr.r.h == 0:
            continue
        m = ucut(msg, inr.r.w)
        inr.text(max(inr.r.w - ulen(m), 0) // 2, inr.r.h // 2, m, PLAIN)
    tag(s, p.cpu, 8, 0, th.cpu_box, [(app.host_name(), title_st())], False)
    app.footer(p.footer_y, s.w)
    paint_theme(s)


def draw_ticker(app: App) -> None:
    from .app import watts_str
    s = app.scr
    g = Reg(s, Rect(0, 0, s.w, s.h))
    dv = app.derive(app.dir)
    cl = _fit(app.cached_label(), 48)
    x = g.text(0, 0, app.host_name(), title_st())
    if cl:
        x += g.text(x, 0, cl, gtext())
    pw = app.power(app.dir)
    pws = _fit(f"↯{watts_str(pw.total)} ", 48) if pw.total is not None else ""
    right = _fit(f"{pws}▼{mbps(dv.rx) if dv.rx is not None else '-'} ▲{mbps(dv.tx) if dv.tx is not None else '-'}", 64)
    if x + 2 + ulen(right) <= s.w:
        g.text_r(s.w, 0, right, PLAIN)
    y = 1
    if y < s.h:
        cpu_line(app, g.sub(0, y, s.w, 1))
        y += 1
    gr = gpu_rows(app)
    if y < s.h and dv.ram is not None:
        tot = app.dir.get("mem.total")
        tot = tot if tot is not None else 0.0
        right = _fit(f"{mib(tot * dv.ram / 100)}/{mib(tot)}", 40)
        meter_line(g.sub(0, y, s.w, 1), "RAM", dv.ram, NONE, 100, right)
        y += 1
    for r in gr:
        if y >= s.h:
            break
        gpu_line(app, g.sub(0, y, s.w, 1), r)
        y += 1
    if y < s.h and app.status_msg:
        g.text(0, y, app.status_msg, warn_st())
    paint_theme(s)


def meter_line(g: Reg, label: str, pct: float | None, hist: Any, top: float, right: str) -> None:
    w = g.r.w
    g.text(0, 0, label, BOLD)
    lw = ulen(label) + 1
    rw = ulen(right)
    room = max(w - (lw + 5 + 1 + rw), 0)
    spark = room // 3 if (hist is not NONE and room >= 20) else 0
    mw = max(room - (spark + 1 if spark > 0 else 0), 0)
    if mw > 0:
        g.meter_g(lw, 0, mw, pct, btheme.cur.used)
    g.text_r(lw + mw + 5, 0, pct0(pct) if pct is not None else "n/a", pct_style(pct))
    if spark > 0:
        g.graph_at(lw + mw + 6, 0, spark, 1, hist, graph.Opts(top=top, color=graph.VALUE, grad=btheme.cur.used,
                                                             baseline=btheme.cur.inactive_fg))
    g.text_r(w, 0, right, PLAIN)


# ---------------------------------------------------------------- power

def power_box(app: App, r: Rect, pw: Power) -> None:
    from .app import MODE_NAME, watts_str
    s = app.scr
    inr = box(s, r, pwr_box_ink(), "", "power")
    if inr.r.w < 12 or inr.r.h < 1:
        return
    d = app.dir
    x = inr.text(0, 0, "↯ ", warn_st())
    if pw.total is not None:
        x += inr.text(x, 0, watts_str(pw.total), BOLD)
        x += inr.text(x, 0, _fit(f" total · {pw.label}", 96), PLAIN)
    else:
        x += inr.text(x, 0, "total n/a", PLAIN)
    b = d.get("batt")
    if b is not None:
        ac = d.get("ac")
        e = _fit(f"batt {zfmt(b, 0)}%{' AC' if (ac if ac is not None else 0.0) > 0 else ''}", 32)
        if x + 2 + ulen(e) <= inr.r.w:
            inr.text_r(inr.r.w, 0, e, PLAIN)
    price = app.info.num("price_per_kwh")
    has_cost = price is not None and (app.zoomed() or pw.total is not None)
    has_note = len(pw.note) > 0
    tail = (1 if has_cost else 0) + (1 if has_note else 0)
    parts_rows = min(len(pw.parts), max(inr.r.h - (1 + tail), 0))
    gh = max(inr.r.h - (1 + parts_rows + tail), 0)
    y = 1
    if gh > 0:
        src = pick(app, app.h_watts, app.z.watts[:app.z.n])
        limits = 0.0
        for pt in pw.parts:
            limits += pt.limit if pt.limit is not None else 0.0
        top = graph.nice_top(_fmax(_fmax(src_max(src, 2 * inr.r.w), limits), 1))
        inr.graph_at(0, y, inr.r.w, gh, src, graph.Opts(top=top, grad=btheme.cur.cpu))
        if inr.r.w > 10:
            inr.text(0, y, watts_str(top), PLAIN)
        y += gh
    ref = pw.total if pw.total is not None else 1.0
    lw = 4
    for pt in pw.parts:
        ref = _fmax(ref, pt.w if pt.w is not None else 0.0)
        lw = max(lw, len(pt.label))
    for pt in pw.parts[:parts_rows]:
        g = inr.sub(0, y, inr.r.w, 1)
        y += 1
        g.text(0, 0, pt.label, BOLD)
        w = pt.w
        if w is None:
            g.text_r(g.r.w, 0, "n/a", PLAIN)
            continue
        if pt.limit is not None:
            share = _fit(f"{watts_str(w)} of {zfmt(pt.limit, 0)}W", 40)
        elif pw.total is not None:
            share = _fit(f"{watts_str(w)} {zpad(zfmt(fdiv(100 * w, ref), 0), 3, '>')}%", 40)
        else:
            share = watts_str(w)
        rw = ulen(share)
        if g.r.w > lw + 1 + rw + 2:
            g.meter_at(lw + 1, 0, g.r.w - lw - 1 - rw - 1, fdiv(100 * w, pt.limit if pt.limit is not None else ref))
        g.text_r(g.r.w, 0, share, PLAIN)
    if has_cost and y < inr.r.h:
        assert price is not None
        cur = app.info.get("currency")
        cur = cur if cur is not None else "$"
        if app.zoomed():
            line = (f"{MODE_NAME[app.mode]} window: {zfmt(app.z.kwh, 2)} kWh = {cur}{zfmt(app.z.kwh * price, 2)} "
                    f"({cur}{zfmt(price, 2)}/kWh)")
        else:
            t = pw.total if pw.total is not None else 0.0
            wall_known = pw.label == "whole Mac"
            base = app.info.num("baseline_watts")
            base = base if base is not None else 30.0
            eff = app.info.num("psu_efficiency")
            eff = eff if eff is not None else 0.9
            plug = d.get("p.wall")
            wall = plug if plug is not None else (t if wall_known else fdiv(t + base, eff))
            line = (f"{cur}{zfmt(wall / 1000 * price, 3)}/h · {cur}{zfmt(wall * 24 / 1000 * price, 2)}/day at "
                    f"{'' if (plug is not None or wall_known) else '≈'}{zfmt(wall, 0)}W"
                    f"{' wall' if plug is not None else ('' if wall_known else ' wall est.')}")
        inr.text(0, y, _fit(line, 128), PLAIN)
        y += 1
    if has_note and y < inr.r.h:
        inr.text(0, y, pw.note, PLAIN)


def core_summary(app: App, nc: int) -> str:
    if nc == 0:
        return ""
    d = app.dir
    top = 0
    topv = -1.0
    hot = 0
    for i in range(nc):
        v = d.get(f"c.{i}")
        v = v if v is not None else 0.0
        if v > topv:
            topv = v
            top = i
        if v >= 90:
            hot += 1
    e = d.get("cpu.e")
    pp = d.get("cpu.p")
    ep = _fit(f"E {zfmt(e, 0)}% P {zfmt(pp, 0)}% · ", 40) if (e is not None and pp is not None) else ""
    hots = f" · {hot} of {nc} ≥90%" if hot > 0 else ""
    return _fit(f"{ep}max c{top} {zfmt(topv, 0)}%{hots}", 128)


def count_cores(app: App) -> int:
    n = 0
    m = app.dir.map
    while n < 512:
        if f"c.{n}" not in m:
            break
        n += 1
    return n


def cpu_watts(app: App) -> float | None:
    d = app.dir
    v = d.get("p.pkg")
    if v is not None:
        return v
    v = d.get("p.apu.cpu")
    if v is not None:
        return v
    if d.get("p.sys") is not None or d.get("p.gpu") is not None:
        return d.get("p.cpu")
    return None


@dataclass
class GpuRow:
    label: str
    prefix: str
    util: float | None
    used: float | None
    total: float | None
    temp: float | None
    watts: float | None
    gi: int
    kind: int


def gpu_rows(app: App) -> list[GpuRow]:
    from .app import AMD, NVIDIA
    gd = app.gpus()
    ng = len(gd)
    d = app.dir
    out: list[GpuRow] = []
    for gi, g in enumerate(gd):
        pre = g.prefix
        row = GpuRow(f"GPU{gi}" if ng > 1 else "GPU", pre, d.get(f"{pre}.u"), None, None, None, None, gi, g.kind)
        if g.kind == NVIDIA:
            row.used = d.get(f"{pre}.mem")
            row.total = d.get(f"{pre}.memt")
            row.temp = d.get(f"{pre}.t")
            row.watts = d.get(f"{pre}.pw")
        elif g.kind == AMD:
            row.used = d.get(f"{pre}.vram")
            row.total = d.get(f"{pre}.vramt")
            t = d.get("t.agpu")
            row.temp = t if t is not None else d.get(f"{pre}.t")
            wv = d.get("p.apu.gfx")
            row.watts = wv if wv is not None else d.get(f"{pre}.pw")
        else:
            row.used = d.get(f"{pre}.mem")
            row.total = d.get(f"{pre}.memt")
            row.temp = d.get(f"{pre}.t")
            row.watts = d.get("p.gpu")
        out.append(row)
    return out


def cpu_box(app: App, r: Rect, narrow: bool) -> None:
    from .app import MODE_NAME, watts_str
    s = app.scr
    d = app.dir
    col = btheme.cur.cpu_box
    inr = box(s, r, col, "", "cpu")
    if inr.r.w == 0 or inr.r.h == 0:
        return
    hx = 9
    cl = _fit(app.cached_label(), 48)
    host = app.host_name()
    host_w = tag_width([(host, PLAIN), (cl, PLAIN)])
    x = hx + min(host_w, 6)
    zl = f"zoom {MODE_NAME[app.mode]}" if app.zoomed() else _fit(f"{app.interval_s}s", 24)
    end = r.w - 1
    end = max(end - tag_r(s, r, end, 0, col, [(zl, title_st())], False), 0)
    if btheme.opts.battery:
        b = d.get("batt")
        if b is not None:
            ac = d.get("ac")
            charging = (ac if ac is not None else 0.0) > 0
            sym = "■" if (b >= 99.5 and charging) else ("▲" if charging else "▼")
            bt = _fit(f"BAT{sym} {zfmt(b, 0)}% ", 24)
            mw = 10
            full = tag_width([(bt, PLAIN)]) + mw
            short = tag_width([(bt[:-1], PLAIN)])
            if end > x + full + 1:
                bx = end - full
                tag(s, r, bx, 0, col, [(bt, title_st())], False)
                g = Reg(s, r)
                mx = bx + 1 + ulen(bt)
                g.put(mx + mw, 0, 0x250C, col)
                graph.meter(s, r.x + mx, r.y, mw, b, graph.MeterOpts(grad=btheme.cur.cpu, empty=btheme.cur.meter_bg,
                                                                     reverse=True))
                end = bx
            elif end > x + short + 1:
                end = max(end - tag_r(s, r, end, 0, col, [(bt[:-1], title_st())], False), 0)
            else:
                tiny = _fit(f"{sym}{zfmt(b, 0)}%", 16)
                if end > x + ulen(tiny) + 3:
                    end = max(end - tag_r(s, r, end, 0, col, [(tiny, title_st())], False), 0)
    tot = app.power(app.dir).total
    if tot is not None:
        t = _fit(f"↯{watts_str(tot)}", 24)
        if end > hx + host_w + ulen(t) + 3:
            end = max(end - tag_r(s, r, end, 0, col, [(t, warn_st())], False), 0)
    room = max(end - (hx + 1), 0)
    x = hx
    if host_w <= room:
        x += tag(s, r, hx, 0, col, [(host, title_st()), (cl, gtext())], False)
    elif room >= 5:
        x += tag(s, r, hx, 0, col, [(ucut(host, room - 2), title_st())], False)
    tm = util.local_tm(app.last_t if app.last_t > 0 else util.now())
    clock = "%02d:%02d:%02d" % (tm.tm_hour, tm.tm_min, tm.tm_sec)
    cw = ulen(clock) + 2
    cx = max(r.w - cw, 0) // 2
    if cx > x + 1 and cx + cw + 1 < end:
        tag(s, r, cx, 0, col, [(clock, title_st())], False)
    if app.zoomed():
        zl2 = _fit(f"{util.fmt_local(app.z.start)[5:]} → {util.fmt_local(app.z.end)[5:]} ({app.z.tier})", 80)
        if not bare:
            tag(s, r, 2, r.h - 1, col, [(zl2, warn_st())], True)
    nc = count_cores(app)
    gr = gpu_rows(app)
    ng = len(gr)
    has_load = "load1" in d.map

    if narrow:
        w = inr.r.w
        num_rows = core_number_rows(app, nc, w)
        nd = sum(1 for g in gr if has_detail(app, g))
        ndet = 1 if (nd > 0 and inr.r.h >= 1 + num_rows + ng + nd + (1 if has_load else 0) + 4) else 0
        lines = 1 + num_rows + ng + ndet * nd + (1 if has_load else 0)
        summary_on = nc > 0 and inr.r.h >= lines + 4
        if summary_on:
            lines += 1
        gh = inr.r.h - lines if inr.r.h > lines + 1 else 1
        cpu_graph(app, inr.sub(0, 0, w, gh), ng)
        y = gh
        if y < inr.r.h:
            cpu_line(app, inr.sub(0, y, w, 1))
            y += 1
        if y < inr.r.h:
            y += core_numbers(app, inr.sub(0, y, w, inr.r.h - y), nc)
        if summary_on and y < inr.r.h:
            inr.text(0, y, core_summary(app, nc), gtext())
            y += 1
        for gro in gr:
            if y >= inr.r.h:
                break
            gpu_line(app, inr.sub(0, y, w, 1), gro)
            y += 1
            if ndet == 1 and y < inr.r.h and gpu_detail(app, inr.sub(0, y, w, 1), gro):
                y += 1
        if has_load and y < inr.r.h:
            load_line(app, inr.sub(0, y, w, 1), False)
        return

    lw = max(3, len(f"C{max(nc - 1, 0)}"))
    base_rows = 1 + ng + (1 if has_load else 0)
    ndet_rows = sum(1 for g in gr if has_detail(app, g))
    det = 1 if (ndet_rows > 0 and inr.r.h >= 2 + base_rows + ndet_rows + (nc + 1) // 2) else 0
    fixed_rows = base_rows + det * ndet_rows
    avail_rows = max(inr.r.h - (2 + fixed_rows), 0)
    cols = 2 if nc >= 4 else 1
    while avail_rows > 0 and cols * avail_rows < nc:
        cols += 1
    core_rows = 0 if nc == 0 else min(avail_rows, (nc + cols - 1) // cols)
    temp_on = btheme.opts.coretemp and "t.c.0" in d.map
    max_panel = inr.r.w * 48 // 100
    temp_w = 1 + 5 + 6 if temp_on else 0
    gw = 10 if temp_on else 16
    while True:
        ew = lw + 1 + gw + 5 + temp_w
        panel_w = cols * ew + (cols - 1) + 2
        if panel_w <= max_panel or gw == 0:
            break
        gw -= 1
    panel_w = min(max_panel, max(panel_w, 44))
    ew = (panel_w - 2 - (cols - 1)) // cols
    gw = max(ew - (lw + 1 + 5 + temp_w), 0)
    panel_h = min(inr.r.h, 2 + core_rows + fixed_rows)
    graph_w = inr.r.w - panel_w
    cpu_graph(app, inr.sub(0, 0, graph_w, inr.r.h), ng)
    pr = Rect(inr.r.x + graph_w, inr.r.y + (inr.r.h - panel_h) // 2, panel_w, panel_h)
    frame(s, pr, btheme.cur.div_line)
    pin = Reg(s, pr).sub(1, 1, max(pr.w - 2, 0), max(pr.h - 2, 0))
    model = app.cpu_model()
    freq = ""
    if btheme.opts.cpu_freq:
        m = d.get("cpu.mhz")
        if m is not None:
            freq = _fit(f"{zfmt(m / 1000, 1)} GHz" if m >= 1000 else f"{zfmt(m, 0)} MHz", 24)
    fw = ulen(freq) + 3 if freq else 0
    tag(s, pr, 2, 0, btheme.cur.div_line, [(ucut(model, max(pr.w - (fw + 6), 0)), title_st())], False)
    if freq:
        tag_r(s, pr, pr.w - 1, 0, btheme.cur.div_line, [(freq, title_st())], False)
    sm = core_summary(app, nc)
    if sm and pr.h > 2:
        tag(s, pr, 2, pr.h - 1, btheme.cur.div_line, [(sm, gtext())], True)
    if pin.r.w == 0 or pin.r.h == 0:
        return
    y = 0
    cpu_line(app, pin.sub(0, y, pin.r.w, 1))
    y += 1
    if core_rows > 0:
        for i in range(nc):
            c = i // core_rows
            row = i % core_rows
            if c >= cols or y + row >= pin.r.h:
                continue
            x0 = c * (ew + 1)
            if c > 0:
                pin.put(x0 - 1, y + row, 0x2502, div_st())
            core_entry(app, pin.sub(x0, y + row, ew, 1), i, lw, gw, temp_on)
        y += core_rows
    if has_load and y < pin.r.h:
        load_line(app, pin.sub(0, y, pin.r.w, 1), True)
        y += 1
    for gro in gr:
        if y >= pin.r.h:
            break
        gpu_line(app, pin.sub(0, y, pin.r.w, 1), gro)
        y += 1
        if det == 1 and y < pin.r.h and gpu_detail(app, pin.sub(0, y, pin.r.w, 1), gro):
            y += 1


def has_detail(app: App, row: GpuRow) -> bool:
    from .app import AMD, NVIDIA
    m = app.dir.map
    pre = row.prefix
    if row.kind == NVIDIA:
        return f"{pre}.sm" in m or f"{pre}.pl" in m
    if row.kind == AMD:
        return f"{pre}.gttt" in m or f"{pre}.pl" in m
    return f"{pre}.pl" in m


def gpu_detail(app: App, g: Reg, row: GpuRow) -> bool:
    from .app import AMD, NVIDIA, watts_str
    d = app.dir
    pre = row.prefix
    parts: list[str] = []
    warn = False
    if row.kind == NVIDIA:
        clk = d.get(f"{pre}.sm")
        if clk is not None:
            tv = d.get(f"{pre}.thr")
            thr = util.clamp_usize(tv, 0xFFFFFFFF) if tv is not None else 0
            why = " · thermal throttle" if (thr & 0x20 or thr & 0x40) else (" · power cap" if thr & 0x4 else "")
            if why:
                warn = True
            parts.append(_fit(f"{zfmt(clk, 0)} MHz{why}", 48))
    if row.watts is not None:
        lim = d.get(f"{pre}.pl")
        if lim is not None and lim > 0:
            w = row.watts
            parts.append(_fit(f"{watts_str(w)} of {zfmt(lim, 0)}W ({zfmt(100 * w / lim, 0)}%)", 40))
    if row.kind == AMD:
        u = d.get(f"{pre}.gtt")
        t = d.get(f"{pre}.gttt")
        if u is not None and t is not None and t > 0:
            parts.append(_fit(f"shared {mib(u)}/{mib(t)}", 40))
    if not parts:
        return False
    x = 4
    for i, pt in enumerate(parts):
        sep = 3 if i > 0 else 0
        if x + sep + ulen(pt) > g.r.w:
            break
        if i > 0:
            x += g.text(x, 0, " · ", gtext())
        x += g.text(x, 0, pt, warn_st() if (warn and i == 0) else gtext())
    return True


def cpu_graph(app: App, g: Reg, ng: int) -> None:
    w = g.r.w
    h = g.r.h
    if w == 0 or h == 0:
        return
    cpu_src = pick(app, app.h_cpu, app.z.cpu[:app.z.n])
    grad = btheme.cur.cpu
    try:
        if btheme.opts.single_graph or h < 4:
            g.graph_at(0, 0, w, h, cpu_src, graph.Opts(grad=grad))
            return
        ms = MaxSrc()
        for gi in range(min(ng, len(app.gpus()))):
            if len(ms.srcs) == 8:
                continue
            ms.srcs.append(pick(app, app.h_gpu[gi], app.z.gpu[gi][:app.z.n]))
        lower_dir = graph.DOWN if btheme.opts.invert_lower else graph.UP
        if ms.srcs:
            up = (h - 1) // 2
            dn = h - 1 - up
            g.graph_at(0, 0, w, up, cpu_src, graph.Opts(grad=grad))
            for x in range(w):
                g.put(x, up, 0x2500, div_st())
            lbl = "total ▲▼ gpu-totals"
            lx = max(w - ulen(lbl), 0) // 2
            if w > ulen(lbl) + 2:
                g.text(lx, up, lbl, gtext())
            g.graph_at(0, up + 1, w, dn, ms, graph.Opts(grad=grad, dir=lower_dir))
            return
        up = (h + 1) // 2
        g.graph_at(0, 0, w, up, cpu_src, graph.Opts(grad=grad))
        g.graph_at(0, up, w, h - up, cpu_src, graph.Opts(grad=grad, dir=lower_dir))
    finally:
        if btheme.opts.uptime:
            boot = app.info.num("boot")
            if boot is not None:
                now = app.last_t if app.last_t > 0 else util.now()
                u = _fit(" " + uptime_str(util.sat64(now - util.sat_i64(boot))), 40)
                if h >= 3 and w > ulen(u) + 2:
                    g.text(0, h - 1, u, gtext())


def cpu_line(app: App, g: Reg) -> None:
    from .app import watts_str
    d = app.dir
    w = g.r.w
    cpu = d.get("cpu")
    temp = d.get("t.cpu")
    ttxt = _fit(f"{zfmt(temp, 0)}°C", 16) if temp is not None else ""
    cwv = cpu_watts(app)
    watts = watts_str(cwv) if cwv is not None else ""
    right = 5
    if ttxt:
        right += 1 + ulen(ttxt)
    if watts:
        right += 1 + ulen(watts)
    spark = 5 if (temp is not None and w >= 4 + right + 16) else 0
    mw = max(w - (4 + right + (spark + 1 if spark > 0 else 0)), 0)
    g.text(0, 0, "CPU", BOLD)
    if mw > 0:
        g.meter_at(4, 0, mw, cpu)
    x = 4 + mw
    g.text_r(x + 5, 0, pct0(cpu) if cpu is not None else "", pct_style(cpu))
    x += 5
    if spark > 0:
        g.graph_at(x + 1, 0, spark, 1, track(app, "t.cpu"), graph.Opts(grad=btheme.cur.temp, color=graph.VALUE,
                                                                       baseline=btheme.cur.inactive_fg))
        x += spark + 1
    if ttxt:
        assert temp is not None
        x += 1
        x += g.text(x, 0, ttxt, temp_style(temp))
    if watts and x + 1 + ulen(watts) <= w:
        g.text(x + 1, 0, watts, PLAIN)


def core_entry(app: App, g: Reg, i: int, lw: int, gw: int, temp_on: bool) -> None:
    g.text(0, 0, _fit(f"C{i}", 8), BOLD)
    x = lw + 1
    name = f"c.{i}"
    if gw > 0:
        g.graph_at(x, 0, gw, 1, track(app, name), graph.Opts(grad=btheme.cur.cpu, color=graph.VALUE,
                                                             baseline=btheme.cur.inactive_fg))
        x += gw
    v = app.dir.get(name)
    g.text_r(x + 5, 0, pct0(v) if v is not None else "", pct_style(v))
    x += 5
    if temp_on:
        tname = f"t.c.{i}"
        if x + 6 <= g.r.w:
            g.graph_at(x + 1, 0, 5, 1, track(app, tname), graph.Opts(grad=btheme.cur.temp, color=graph.VALUE,
                                                                     baseline=btheme.cur.inactive_fg))
        x += 6
        t = app.dir.get(tname)
        if t is not None:
            g.text_r(min(g.r.w, x + 6), 0, _fit(f"{zfmt(t, 0)}°C", 16), temp_style(t))


def core_number_rows(app: App, nc: int, w: int) -> int:
    rows = 1
    x = 0
    e = app.info.num("cores.e")
    brk = util.clamp_usize(e, nc) if e is not None else None
    for i in range(nc):
        v = app.dir.get(f"c.{i}")
        v = v if v is not None else 0.0
        ln = 3 if v >= 99.5 else 2 if v >= 9.5 else 1
        need = (1 if x > 0 else 0) + (2 if (brk is not None and brk == i and i > 0) else 0) + ln
        if x > 0 and x + need > w:
            rows += 1
            x = 0
        x += need
    return 0 if nc == 0 else rows


def core_numbers(app: App, g: Reg, nc: int) -> int:
    if nc == 0:
        return 0
    x = 0
    y = 0
    e = app.info.num("cores.e")
    brk = util.clamp_usize(e, nc) if e is not None else None
    for i in range(nc):
        v = app.dir.get(f"c.{i}")
        t = zfmt(fclamp(v if v is not None else 0.0, 0, 100), 0)
        sep = brk is not None and brk == i and i > 0
        need = (1 if x > 0 else 0) + (2 if sep else 0) + len(t)
        if x > 0 and x + need > g.r.w:
            y += 1
            x = 0
        if y >= g.r.h:
            return y
        if x > 0:
            x += 1
        if sep:
            g.put(x, y, 0x2502, PLAIN)
            x += 2
        x += g.text(x, y, t, pct_style(v))
    return y + 1


def gpu_line(app: App, g: Reg, row: GpuRow) -> None:
    from .app import watts_str
    w = g.r.w
    mem = _fit(f"{mib(row.used)}/{mib(row.total)}", 32) if (row.used is not None and row.total is not None) else ""
    temp = _fit(f"{zfmt(row.temp, 0)}°C", 16) if row.temp is not None else ""
    watts = watts_str(row.watts) if row.watts is not None else ""
    lw = max(4, ulen(row.label) + 1)
    lens = [6, ulen(mem), 6, ulen(temp), ulen(watts)]
    if not mem:
        lens[1] = 0
    if row.temp is None:
        lens[2] = 0
    right = 5
    for ln in lens:
        if ln > 0:
            right += 1 + ln
    k = len(lens)
    while k > 0 and lw + 8 + right > w:
        k -= 1
        if lens[k] > 0:
            right -= 1 + lens[k]
        lens[k] = 0
    mw = max(w - (lw + right), 0)
    g.text(0, 0, row.label, BOLD)
    if mw > 0:
        g.meter_at(lw, 0, mw, row.util)
    x = lw + mw
    g.text_r(x + 5, 0, pct0(row.util) if row.util is not None else "", pct_style(row.util))
    x += 5
    if lens[0] > 0:
        g.graph_at(x + 1, 0, 5, 1, pick(app, app.h_gpu[row.gi], app.z.gpu[row.gi][:app.z.n]),
                   graph.Opts(grad=btheme.cur.cpu, color=graph.VALUE, baseline=btheme.cur.inactive_fg))
        x += 6
    if lens[1] > 0:
        x += 1
        x += g.text(x, 0, mem, PLAIN)
    if lens[2] > 0:
        g.graph_at(x + 1, 0, 5, 1, track(app, f"{row.prefix}.t"),
                   graph.Opts(grad=btheme.cur.temp, color=graph.VALUE, baseline=btheme.cur.inactive_fg))
        x += 6
    if lens[3] > 0:
        assert row.temp is not None
        x += 1
        x += g.text(x, 0, temp, temp_style(row.temp))
    if lens[4] > 0:
        x += 1
        x += g.text(x, 0, watts, PLAIN)


def load_line(app: App, g: Reg, right: bool) -> None:
    d = app.dir
    l1 = d.get("load1")
    if l1 is None:
        return
    l5 = d.get("load5")
    if l5 is not None:
        l15 = d.get("load15")
        t = _fit(f"{zfmt(l1, 2)} {zfmt(l5, 2)} {zfmt(l15 if l15 is not None else 0.0, 2)}", 64)
    else:
        t = _fit(zfmt(l1, 2), 64)
    ncv = app.info.num("cores")
    nc = ncv if ncv is not None else 1.0
    x0 = max(g.r.w - (10 + ulen(t)), 0) if right else 0
    x = x0 + g.text(x0, 0, "Load avg: ", PLAIN)
    g.text(x, 0, t, pct_style(100 * l1 / _fmax(nc, 1)))


# ---------------------------------------------------------------- memory

def mem_inks() -> tuple[int, int, int, int]:
    t = btheme.cur
    u = t.used.e
    c = t.cached.e
    return (u, t.available.e, _avg_ink(u, c), t.cached.m)


MEM_NAMES_MAC = ("app", "wired", "comp", "cache")
MEM_NAMES_LINUX = ("used", "kernel", "zram", "cache")


def mem_box(app: App, r: Rect) -> None:
    s = app.scr
    d = app.dir
    inr = box(s, r, btheme.cur.mem_box, "", "mem")
    if inr.r.w < 8 or inr.r.h == 0:
        return
    pm = d.get("psi.mem")
    if pm is not None and pm >= 1:
        pio = d.get("psi.io")
        if not bare:
            border_text(s, r, 2, r.h - 1, _fit(f" memory pressure {zfmt(pm, 0)}% stalled · io "
                                               f"{zfmt(pio if pio is not None else 0.0, 0)}% ", 64), warn_st())
    total = d.get("mem.total")
    if total is None:
        inr.text(0, 0, "no memory data", PLAIN)
        return
    if app.mem_split:
        mem_split(app, inr, total)
        return
    inks = mem_inks()
    comp_name = "mem.comp" if "mem.comp" in d.map else ("zram.mem" if "zram.mem" in d.map else None)

    def g0(n: str) -> float:
        x = d.get(n)
        return x if x is not None else 0.0

    v = [g0("mem.app"), g0("mem.wired"), g0(comp_name) if comp_name is not None else 0.0, 0.0]
    free = g0("mem.free")
    rest = _fmax(0.0, total - v[0] - v[1] - v[2] - free)
    c = d.get("mem.cache")
    cache = c if c is not None else rest
    v[3] = cache if rest != rest else (rest if cache != cache else min(cache, rest))
    used = v[0] + v[1] + v[2]
    pct = 100 * used / _fmax(total, 1)
    full = _fit(f"{mib(used)}/{mib(total)}", 40)
    right = full if inr.r.w >= 4 + 6 + 5 + ulen(full) + 1 else mib(used)
    inr.text(0, 0, "RAM", BOLD)
    bw = max(inr.r.w - (4 + 5 + ulen(right) + 1), 0)
    if bw > 0:
        acc = 0.0
        drawn = 0
        for k in range(4):
            if k == 2 and comp_name is None:
                continue
            acc += v[k]
            upto = int(round_half_away(fclamp(fdiv(acc, total), 0, 1) * float(bw)))
            while drawn < upto:
                inr.put(4 + drawn, 0, 0x25A0, inks[k])
                drawn += 1
        while drawn < bw:
            inr.put(4 + drawn, 0, 0x25A0, btheme.cur.meter_bg)
            drawn += 1
    inr.text_r(4 + bw + 5, 0, pct0(pct), pct_style(pct))
    inr.text_r(inr.r.w, 0, right, PLAIN)
    if inr.r.h < 2:
        return
    x = 0
    ly = 1
    linux = app.info.get("os") == "linux"
    names = MEM_NAMES_LINUX if linux else MEM_NAMES_MAC
    avail = d.get("mem.avail")
    for k in range(6):
        if k == 2 and comp_name is None:
            continue
        if k == 5 and (not linux or avail is None):
            continue
        if k < 4:
            t = _fit(f"{names[k]} {mib(v[k])}", 32)
        elif k == 4:
            t = _fit(f"free {mib(free)}", 32)
        else:
            assert avail is not None
            t = _fit(f"avail {mib(avail)}", 32)
        tst = PLAIN if k < 4 else btheme.cur.free.m
        need = ulen(t) + (1 if k < 4 else 0)
        if x > 0 and x + need > inr.r.w:
            if ly + 1 >= max(inr.r.h - 1, 0):
                break
            ly += 1
            x = 0
        if k < 4:
            x += inr.text(x, ly, "■", inks[k])
        x += inr.text(x, ly, t, tst) + 1
    if inr.r.h < ly + 2:
        return
    srcs = [track(app, "mem.app"), track(app, "mem.wired"), track(app, comp_name) if comp_name is not None else NONE,
            track(app, "mem.cache")]
    stacked_graph(inr.sub(0, ly + 1, inr.r.w, inr.r.h - ly - 1), srcs, inks, total)


def _stacked_column(h: int, c0: tuple[int, ...], c1: tuple[int, ...],
                    inks: tuple[int, ...]) -> tuple[tuple[int, ...], tuple[int, ...]]:
    """One column of the stacked graph, top row first: c0 and c1 are the
    cumulative dot heights of the left and right samples."""
    ns = len(inks)
    cum = (c0, c1)
    chs: list[int] = []
    sts: list[int] = []
    for row in range(h):
        base = (h - 1 - row) * 4
        fl = min(4, max(c0[ns] - base, 0))
        fr = min(4, max(c1[ns] - base, 0))
        if fl == 0 and fr == 0:
            chs.append(32)
            sts.append(0)
            continue
        best = 0
        best_n = 0
        for k in range(ns):
            cnt = 0
            for sub in range(2):
                lo = max(cum[sub][k], base)
                hi = min(cum[sub][k + 1], base + 4)
                cnt += max(hi - lo, 0)
            if cnt > best_n:
                best_n = cnt
                best = k
        chs.append(graph.cell(fl, fr, graph.UP))
        sts.append(inks[best])
    return tuple(chs), tuple(sts)


def stacked_graph(g: Reg, srcs: list[Any], inks: tuple[int, ...], top: float) -> None:
    w = g.r.w
    h = g.r.h
    if w == 0 or h == 0 or not (top > 0):
        return
    n = 2 * w
    dots = h * 4
    ns = len(srcs)
    vals = [graph.values(s, n) for s in srcs]
    sc = g.s
    x0 = g.r.x
    y0 = g.r.y
    sw = sc.w
    fits = x0 >= 0 and y0 >= 0 and x0 + w <= sw and y0 + h <= sc.h
    dots_of = graph.dots_of
    span = h * sw
    for cx in range(w):
        cum: list[tuple[int, ...]] = []
        for sub in range(2):
            acc = 0.0
            row_c = [0]
            for k in range(ns):
                x = vals[k][2 * cx + sub]
                acc += x if x is not None else 0.0
                row_c.append(dots_of(acc / top, dots))
            cum.append(tuple(row_c))
        col = _stacked_column(h, cum[0], cum[1], inks)
        if fits:
            j = y0 * sw + x0 + cx
            sc.ch[j:j + span:sw] = col[0]
            sc.st[j:j + span:sw] = col[1]
        else:
            for row in range(h):
                g.put(cx, row, col[0][row], col[1][row])


def mem_grad(series: str) -> Grad:
    t = btheme.cur
    if series.endswith(".avail"):
        return t.available
    if series.endswith(".cache"):
        return t.cached
    if series.endswith(".free"):
        return t.free
    return t.used


def mem_split(app: App, inr: Reg, total: float) -> None:
    d = app.dir
    mac = app.info.get("os") == "macos"
    items: tuple[tuple[str, str], ...]
    if mac:
        items = (("App", "mem.app"), ("Wired", "mem.wired"), ("Compressed", "mem.comp"), ("Cached", "mem.cache"),
                 ("Free", "mem.free"))
    else:
        items = (("Used", "mem.app"), ("Kernel", "mem.wired"), ("Zram", "zram.mem"), ("Cached", "mem.cache"),
                 ("Free", "mem.free"), ("Available", "mem.avail"))
    inr.text(0, 0, "Total:", BOLD)
    inr.text_r(inr.r.w, 0, mib(total), BOLD)
    rows = inr.r.h - 1
    per = rows // len(items)
    for i, (label, series) in enumerate(items):
        v = d.get(series)
        pct = 100 * v / _fmax(total, 1) if v is not None else None
        val = mib(v) if v is not None else "-"
        ptxt = pct0(pct) if pct is not None else ""
        src = track(app, series)
        if per >= 2:
            y = 1 + i * per
            x = inr.text(0, y, f"{label}:", PLAIN)
            inr.text_r(max(x + 5, 16), y, ptxt, pct_style(pct))
            inr.text_r(inr.r.w, y, val, PLAIN)
            inr.graph_at(0, y + 1, inr.r.w, per - 1, src, graph.Opts(top=total, grad=mem_grad(series)))
        else:
            y = 1 + i
            if y >= inr.r.h:
                break
            lw = 12 if inr.r.w >= 30 else 6
            inr.text(0, y, f"{ucut(label, lw - 1)}:", PLAIN)
            inr.text_r(lw + 4, y, ptxt, pct_style(pct))
            vw = ulen(val)
            gx = lw + 5
            if inr.r.w > gx + vw + 2:
                inr.graph_at(gx, y, inr.r.w - gx - vw - 1, 1, src, graph.Opts(top=total, color=graph.VALUE,
                                                                              grad=mem_grad(series)))
            inr.text_r(inr.r.w, y, val, PLAIN)


# ---------------------------------------------------------------- disks

FS, SWAP, BARE = 0, 1, 2


class DiskEnt:
    __slots__ = ("label", "kind", "size", "used", "ms", "has_io", "rd", "wr", "util")

    def __init__(self, label: str, kind: int) -> None:
        self.label = label
        self.kind = kind
        self.size = 0.0
        self.used = 0.0
        self.ms = MaxSrc()
        self.has_io = False
        self.rd = 0.0
        self.wr = 0.0
        self.util: float | None = None

    def rows(self, m: int) -> int:
        if self.kind == FS:
            return m
        if self.kind == SWAP:
            return 3 if m == 4 else (2 if m >= 2 else 1)
        return 2 if m >= 2 else 1


def _is_disk_u(name: str) -> bool:
    return name.startswith("d.") and name.endswith(".u") and len(name) >= 4


def disk_box(app: App, r: Rect) -> None:
    from . import app as A
    s = app.scr
    d = app.dir
    inr = box(s, r, btheme.cur.mem_box, "", "disks")
    if inr.r.w < 12 or inr.r.h == 0:
        return
    ents: list[DiskEnt] = []
    only_disk: str | None = None
    ndisk = 0
    for name in d.names:
        if _is_disk_u(name):
            ndisk += 1
            only_disk = name[2:-2]
    if ndisk != 1:
        only_disk = None

    def g0(n: str) -> float:
        x = d.get(n)
        return x if x is not None else 0.0

    for name in d.names:
        if len(ents) + 2 >= 24:
            break
        if not name.startswith("fs.") or not name.endswith(".size") or len(name) < 8:
            continue
        label = name[3:-5]
        e = DiskEnt(label, FS)
        e.size = g0(name)
        e.used = g0(f"fs.{label}.used")
        devs = app.info.get(f"fs.{label}.dev")
        if devs is None:
            devs = only_disk if only_disk is not None else ""
        for dev in devs.split(","):
            if not dev:
                continue
            src = track(app, f"d.{dev}.u")
            if src is NONE:
                continue
            if len(e.ms.srcs) < 8:
                e.ms.srcs.append(src)
            e.has_io = True
            e.rd += g0(f"d.{dev}.r")
            e.wr += g0(f"d.{dev}.w")
        ents.append(e)
    swap_total = g0("swap.total")
    if btheme.opts.swap_disk and swap_total > 0:
        e = DiskEnt("swap", SWAP)
        e.size = swap_total
        e.used = g0("swap.used")
        ents.append(e)
    if only_disk is None:
        for name in d.names:
            if len(ents) == 24:
                break
            if not _is_disk_u(name):
                continue
            dev = name[2:-2]
            claimed = False
            for e in ents:
                if e.kind != FS:
                    continue
                dl = app.info.get(f"fs.{e.label}.dev")
                if dl is not None and dev in dl.split(","):
                    claimed = True
            if claimed:
                continue
            e = DiskEnt(dev, BARE)
            e.has_io = True
            e.ms.srcs.append(track(app, name))
            e.rd = g0(f"d.{dev}.r")
            e.wr = g0(f"d.{dev}.w")
            e.util = d.get(name)
            ents.append(e)
    if not ents:
        inr.text(0, 0, "no filesystems", PLAIN)
        return
    mode = 4
    while mode > 1:
        need = sum(e.rows(mode) for e in ents)
        if need <= inr.r.h:
            break
        mode -= 1
    y = 0
    for ei, e in enumerate(ents):
        if y >= inr.r.h:
            break
        g = inr.sub(0, y, inr.r.w, e.rows(mode))
        y += e.rows(mode)
        lab = e.label
        if e.kind != SWAP:
            lab = A.masked(2, "disk", ei + 1, e.label)
        disk_entry(g, e, lab, mode)


def disk_entry(g: Reg, e: DiskEnt, label: str, mode: int) -> None:
    from .app import human
    w = g.r.w
    lw = min(max(ulen(label), 4), 12)
    pct = 100 * e.used / e.size if e.size > 0 else None
    if mode == 1:
        g.text(0, 0, ucut(label, lw), title_st())
        if e.kind == BARE:
            io_line(g, lw + 1, e, True)
            return
        tail = _fit(f"{mib(e.used)}/{mib(e.size)}", 40)
        mx = lw + 1
        room = max(w - (mx + 5 + ulen(tail) + 1), 0)
        if room > 0:
            g.meter_g(mx, 0, room, pct, btheme.cur.used)
        g.text_r(mx + room + 5, 0, pct0(pct) if pct is not None else "", pct_style(pct))
        g.text_r(w, 0, tail, PLAIN)
        return
    g.text(0, 0, ucut(label, lw), title_st())
    size_s = "" if e.kind == BARE else mib(e.size)
    blen = len(label.encode("utf-8", "surrogateescape"))
    x = min(blen, lw)
    end = max(w - (ulen(size_s) + 1), 0)
    rates = _fit(f" ▼{human(e.rd * 1024, '')} ▲{human(e.wr * 1024, '')} ", 48) if (e.has_io and btheme.opts.io_stat) else ""
    rx = max(end - ulen(rates), 0)
    while x < max(w - ulen(size_s), 0):
        g.put(x, 0, 0x2500, div_st())
        x += 1
    if rates and rx > lw + 2:
        g.text(rx, 0, rates, PLAIN)
    if size_s:
        g.text_r(w, 0, size_s, PLAIN)
    y = 1
    if mode >= 3 or e.kind == BARE:
        if e.has_io and y < g.r.h:
            io_line(g.sub(0, y, w, 1), 0, e, False)
            y += 1
    if e.kind == BARE:
        return
    rows_left = max(g.r.h - y, 0)
    fields = (("Used:", e.used, btheme.cur.used), ("Free:", _fmax(0.0, e.size - e.used), btheme.cur.free))
    for lbl, fv, grad in fields[:min(rows_left, 2)]:
        fp = 100 * fv / e.size if e.size > 0 else None
        vs = mib(fv)
        g.text(1, y, lbl, PLAIN)
        g.text_r(11, y, pct0(fp) if fp is not None else "", pct_style(fp))
        mx = 12
        if w > mx + ulen(vs) + 2:
            g.meter_g(mx, y, w - mx - ulen(vs) - 1, fp, grad)
        g.text_r(w, y, vs, PLAIN)
        y += 1


def io_line(g: Reg, x0: int, e: DiskEnt, rates: bool) -> None:
    from .app import human
    w = g.r.w
    if rates:
        u = _fit(zpad(zfmt(e.util, 0), 3, ">") + "%", 8) if e.util is not None else ""
        tail = _fit(f"▼{human(e.rd * 1024, '')} ▲{human(e.wr * 1024, '')} {u}", 48)
    else:
        tail = ""
    tx = max(w - ulen(tail), 0)
    if tail and tx > x0 + 1:
        g.text_r(w, 0, tail, PLAIN)
    g.text(x0 + 1, 0, "IO%", PLAIN)
    gx = x0 + 5
    gend = max(tx - 1, 0) if tail else max(w - 1, 0)
    if gend > gx + 2:
        g.graph_at(gx, 0, gend - gx, 1, e.ms, graph.Opts(grad=btheme.cur.cpu, color=graph.VALUE,
                                                         baseline=btheme.cur.inactive_fg))


# ---------------------------------------------------------------- network

def net_box(app: App, r: Rect) -> None:
    from . import app as A
    from .app import human
    s = app.scr
    d = app.dir
    col = btheme.cur.net_box
    inr = box(s, r, col, "", "net")
    if inr.r.w < 10 or inr.r.h < 2:
        return
    best = ""
    best_tot = -1.0
    rx_tot: float | None = None
    tx_tot: float | None = None
    for name in d.names:
        if not name.startswith("n.") or not name.endswith(".rxtot") or len(name) < 8:
            continue
        ifn = name[2:-6]
        kind = app.iface_kind(ifn)
        if kind != "ether" and kind != "wifi":
            continue
        rt = d.get(name)
        rt = rt if rt is not None else 0.0
        tt = d.get(f"n.{ifn}.txtot")
        tt = tt if tt is not None else 0.0
        rx_tot = (rx_tot if rx_tot is not None else 0.0) + rt
        tx_tot = (tx_tot if tx_tot is not None else 0.0) + tt
        if rt + tt > best_tot:
            best_tot = rt + tt
            best = ifn
    if not best:
        for name in d.names:
            if name.startswith("n.") and name.endswith(".rx") and len(name) >= 5:
                ifn = name[2:-3]
                kind = app.iface_kind(ifn)
                if kind == "ether" or kind == "wifi":
                    best = ifn
                    break
    x = 2 + tag_width([("net", PLAIN)])
    ip = ""
    if best and A.privacy == 0:
        v = app.info.get(f"addr.{best}")
        ip = v if v is not None else ""
    x += tag(s, r, x, 0, col, [(ip, title_st())], False)
    end = r.w - 1
    if A.privacy < 2:
        end = max(end - tag_r(s, r, end, 0, col, [(best, title_st())], False), 0)
    sync_st = title_st() if app.net_sync else inactive()
    if end > x + 8:
        tag_r(s, r, end, 0, col, [("s", hi_st()), ("ync", sync_st)], False)
    ts_rx: float | None = None
    ts_tx: float | None = None
    for name in d.names:
        if not name.startswith("n.") or len(name) < 6:
            continue
        is_rx = name.endswith(".rx")
        if not is_rx and not name.endswith(".tx"):
            continue
        if app.iface_kind(name[2:-3]) != "tailscale":
            continue
        v0 = d.get(name)
        vk = (v0 if v0 is not None else 0.0) * 1024
        if is_rx:
            ts_rx = (ts_rx if ts_rx is not None else 0.0) + vk
        else:
            ts_tx = (ts_tx if ts_tx is not None else 0.0) + vk
    if ts_rx is not None or ts_tx is not None:
        t = _fit(f"{A.vpn_label()} ▼{rate_str(ts_rx if ts_rx is not None else 0.0)} "
                 f"▲{rate_str(ts_tx if ts_tx is not None else 0.0)}", 80)
        if not bare:
            tag_r(s, r, r.w - 1, r.h - 1, col, [(t, gtext())], True)
    der = app.derive(app.dir)
    zoomed = app.zoomed()
    rx_src = pick(app, app.h_rx, app.z.rx[:app.z.n])
    tx_src = pick(app, app.h_tx, app.z.tx[:app.z.n])
    ib_w = 27
    side = inr.r.w >= ib_w + 20 and inr.r.h >= 6
    info_rows = 0 if side else min(2, max(inr.r.h - 2, 0))
    gw = inr.r.w - ib_w if side else inr.r.w
    gh_total = inr.r.h - info_rows
    up_h = (gh_total + 1) // 2
    dn_h = gh_total - up_h
    n = 2 * gw
    rx_max = src_max(rx_src, n)
    tx_max = src_max(tx_src, n)
    rtop = nice_rate(rx_max)
    ttop = nice_rate(tx_max)
    if app.net_sync:
        rtop = _fmax(rtop, ttop)
        ttop = rtop
    inr.graph_at(0, 0, gw, up_h, rx_src, graph.Opts(top=rtop, dir=graph.UP, grad=btheme.cur.download))
    inr.graph_at(0, up_h, gw, dn_h, tx_src, graph.Opts(top=ttop, dir=graph.DOWN, grad=btheme.cur.upload))
    if gw > 8:
        inr.text(0, 0, human(rtop, "", 24), gtext())
        if dn_h > 0:
            inr.text(0, gh_total - 1, human(ttop, "", 24), gtext())
    rx = der.rx if der.rx is not None else 0.0
    tx = der.tx if der.tx is not None else 0.0
    if side:
        per = 3 if inr.r.h >= 10 else (2 if inr.r.h >= 8 else 1)
        gap = 1 if inr.r.h >= 2 * per + 3 else 0
        bh = 2 * per + gap + 2
        br = Rect(inr.r.x + gw, inr.r.y + max(inr.r.h - bh, 0) // 2, ib_w, min(bh, inr.r.h))
        frame(s, br, btheme.cur.div_line)
        tag(s, br, 2, 0, btheme.cur.div_line, [("download", title_st())], False)
        tag(s, br, 2, br.h - 1, btheme.cur.div_line, [("upload", title_st())], True)
        g = Reg(s, br).sub(1, 1, br.w - 2, max(br.h - 2, 0))
        net_info(g, 0, per, "▼", btheme.cur.download.e, rx, rx_max, rx_tot, zoomed)
        net_info(g, per + gap, per, "▲", btheme.cur.upload.e, tx, tx_max, tx_tot, zoomed)
    elif info_rows > 0:
        y0 = gh_total
        inr.text(0, y0, _fit(f"▼ {rate_str(rx)}  ▲ {rate_str(tx)}", 96), PLAIN)
        if info_rows > 1:
            if rx_tot is not None:
                t2 = _fit(f"Total ▼ {mib(rx_tot, 24)} ▲ {mib(tx_tot if tx_tot is not None else 0.0, 24)}", 96)
            else:
                t2 = _fit(f"Top ▼ {rate_str(rx_max)} ▲ {rate_str(tx_max)}", 96)
            inr.text(0, y0 + 1, t2, PLAIN)


def net_info(g: Reg, y: int, rows: int, arrow: str, col: int, now: float, top: float, total: float | None,
             zoomed: bool) -> None:
    if rows == 0 or y >= g.r.h:
        return
    g.text(0, y, arrow, col)
    g.text(2, y, _fit(f"{rate_str(now)} ({mbps(now)})", 64), PLAIN)
    if rows > 1 and y + 1 < g.r.h:
        g.text(0, y + 1, arrow, col)
        g.text(2, y + 1, "Peak:" if zoomed else "Top:", PLAIN)
        g.text_r(g.r.w, y + 1, rate_str(top), PLAIN)
    if rows > 2 and y + 2 < g.r.h and total is not None:
        g.text(0, y + 2, arrow, col)
        g.text(2, y + 2, "Total:", PLAIN)
        g.text_r(g.r.w, y + 2, mib(total, 24), PLAIN)
