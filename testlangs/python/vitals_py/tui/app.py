"""`vitals-py` TUI (tui.zig): one column on a narrow terminal, two on a wide one,
graphs that grow with the space, history zoom and scrollback from the daemon's
rollups, a jobs view, host switching and a power/cost line. Falls back to
sampling locally when no daemon runs."""
from __future__ import annotations

import math
import os
import signal
import socket
import struct
from array import array
from typing import Any

from .. import proto, util
from ..codec import MISSING, Corrupt, Reader
from ..collect import parse as P
from ..util import round_half_away, zfmt, zpad
from . import btheme, jobsview
from . import term as T
from .graph import Slice, fclamp, fdiv, values
from .options import Options
from .term import Screen, ucut, ulen

HIST = 600
BLOCKS = (32, 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588)
MAX_GPUS = 4
NAN = float("nan")

privacy = 0


def vpn_label() -> str:
    """The tailnet interface's traffic label: "vpn" at privacy 2, which hides
    interface names (and so the VPN product)."""
    return "vpn" if privacy >= 2 else "tailscale"


def masked(level: int, prefix: str, n: int, real: str) -> str:
    """`real`, or "prefix N" when privacy is at least `level`."""
    if privacy < level:
        return real
    return f"{prefix}{n}"


# ---------------------------------------------------------------- helpers

def pct_color(p: float | None) -> int:
    if p is None:
        return T.DIM
    if p >= 85:
        return T.fgc(T.RED)
    if p >= 60:
        return T.fgc(T.YELLOW)
    return T.fgc(T.GREEN)


# bytes kept of a status line message (a longer one: its first 509 bytes on
# a character boundary, then "…")
STATUS_MAX = 512


def _fit(s: str, cap: int) -> str:
    """bufPrint into a cap-byte buffer: "?" when it does not fit."""
    return s if len(s) <= cap or len(s.encode("utf-8", "surrogateescape")) <= cap else "?"


def human(n_in: float, suffix: str, cap: int = 16) -> str:
    """Compact binary size: 7.1G, 512M, 660B."""
    n = n_in
    units = ("B", "K", "M", "G", "T")
    for i, u in enumerate(units):
        if abs(n) < 1000 or i == len(units) - 1:
            if i == 0:
                return _fit(f"{zfmt(n, 0)}B{suffix}", cap)
            if abs(n) < 100:
                return _fit(f"{zfmt(n, 1)}{u}{suffix}", cap)
            return _fit(f"{zfmt(n, 0)}{u}{suffix}", cap)
        n /= 1024
    return "?"


def watts_str(w: float, cap: int = 16) -> str:
    if w < 10:
        return _fit(zfmt(w, 1) + "W", cap)
    return _fit(zfmt(w, 0) + "W", cap)


def pct3(v: float) -> str:
    """`{d:3.0}%`."""
    return zpad(zfmt(v, 0), 3, ">") + "%"


def last_z(v: Any) -> float | None:
    for x in reversed(v):
        if x == x:
            return float(x)
    return None


def _isdigit(c: str) -> bool:
    return "0" <= c <= "9"


class Hist:
    """Ring of the last HIST values as float32 (NaN = missing)."""
    __slots__ = ("v", "head", "len")

    def __init__(self) -> None:
        self.v = array("f", [NAN]) * HIST
        self.head = 0
        self.len = 0

    def copy(self) -> Hist:
        h = Hist()
        h.v = array("f", self.v)
        h.head = self.head
        h.len = self.len
        return h

    def push(self, x: float | None) -> None:
        if x is None:
            self.v[self.head] = NAN
        else:
            try:
                self.v[self.head] = x
            except OverflowError:
                self.v[self.head] = math.copysign(math.inf, x)
        self.head = (self.head + 1) % HIST
        self.len = min(self.len + 1, HIST)

    def clear(self) -> None:
        self.len = 0
        self.head = 0

    def _seq(self, n: int) -> list[float]:
        """The last n (<= len) raw values, oldest first."""
        if n <= 0:
            return []
        st = (self.head - n) % HIST
        if st + n <= HIST:
            return self.v[st:st + n].tolist()
        return self.v[st:].tolist() + self.v[:st + n - HIST].tolist()

    def at(self, n: int, i: int) -> float | None:
        if n > self.len:
            pad = n - self.len
            if i < pad:
                return None
            return self.at(self.len, i - pad)
        x = self.v[(self.head + HIST - n + i) % HIST]
        return None if x != x else x

    def last(self, n: int) -> list[float | None]:
        k = min(n, self.len)
        out: list[float | None] = [None] * (n - k)
        out.extend(None if x != x else x for x in self._seq(k))
        return out

    def max(self, n: int) -> float:
        m = 0.0
        for x in self._seq(min(n, self.len)):
            if x == x and x > m:
                m = x
        return m


class Tracks:
    """Per-series history for the btop view (cores, memory parts, disk busy)."""

    def __init__(self) -> None:
        self.names: list[str] = []
        self.hist: list[Hist] = []
        self.z: list[Any] = []
        self.map: dict[str, int] = {}

    def copy(self) -> Tracks:
        t = Tracks()
        t.names = list(self.names)
        t.hist = [h.copy() for h in self.hist]
        t.z = list(self.z)
        t.map = dict(self.map)
        return t

    def clear(self) -> None:
        self.names = []
        self.hist = []
        self.z = []
        self.map = {}

    @staticmethod
    def wanted(name: str) -> bool:
        if name.startswith("c.") and len(name) > 2 and _isdigit(name[2]):
            return True
        if name.startswith("d.") and name.endswith(".u"):
            return True
        if name.startswith("t.c.") or name == "t.cpu":
            return True
        if len(name) > 2 and name[0] in "gm" and _isdigit(name[1]) and name.endswith(".t"):
            return True
        if len(name) > 2 and name[0] in "gam" and _isdigit(name[1]) and (
                name.endswith(".mem") or name.endswith(".vram") or name.endswith(".gtt")):
            return True
        return name in ("mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp",
                        "zram.mem", "swap.used")

    def sync(self, names: list[str]) -> None:
        for name in names:
            if not self.wanted(name) or name in self.map:
                continue
            self.names.append(name)
            self.hist.append(Hist())
            self.z.append(array("f"))
            self.map[name] = len(self.names) - 1

    def push(self, look: Any) -> None:
        get = look.get
        for n, h in zip(self.names, self.hist):
            h.push(get(n))

    def find(self, name: str) -> int | None:
        return self.map.get(name)


# ---------------------------------------------------------------- data model

class Dir:
    """Name -> index for the current series directory."""
    __slots__ = ("names", "scales", "vals", "map")

    def __init__(self) -> None:
        self.names: list[str] = []
        self.scales: list[int] = []
        self.vals: list[int] = []
        self.map: dict[str, int] = {}

    def copy(self) -> Dir:
        d = Dir()
        d.names = list(self.names)
        d.scales = list(self.scales)
        d.vals = list(self.vals)
        d.map = dict(self.map)
        return d

    def reset(self, n: int) -> None:
        self.names = [""] * n
        self.scales = [1] * n
        self.vals = [MISSING] * n
        self.map = {}

    def keep(self, n: int) -> None:
        self.names = self.names[:n]
        self.scales = self.scales[:n]
        self.vals = self.vals[:n]

    def set(self, i: int, name: str, scale: int) -> None:
        self.names[i] = name
        self.scales[i] = 1 if scale == 0 else scale
        self.map[name] = i

    def get(self, name: str) -> float | None:
        i = self.map.get(name)
        if i is None:
            return None
        v = self.vals[i]
        if v == MISSING:
            return None
        return float(v) / float(self.scales[i])


class Info:
    """key=value text from the daemon or the local collector (8 KiB at most)."""
    __slots__ = ("text", "lines", "kv")

    def __init__(self) -> None:
        self.text = ""
        self.lines: list[str] = []
        self.kv: dict[str, str] = {}

    def copy(self) -> Info:
        i = Info()
        i.text, i.lines, i.kv = self.text, self.lines, self.kv
        return i

    def set(self, data: bytes | str) -> None:
        raw = data.encode("utf-8", "surrogateescape") if isinstance(data, str) else data
        self.text = raw[:8192].decode("utf-8", "surrogateescape")
        self.lines = self.text.split("\n")
        kv: dict[str, str] = {}
        for line in self.lines:
            eq = line.find("=")
            if eq < 0:
                continue
            k = line[:eq]
            if k not in kv:
                kv[k] = line[eq + 1:]
        self.kv = kv

    def get(self, key: str) -> str | None:
        return self.kv.get(key)

    def num(self, key: str) -> float | None:
        s = self.kv.get(key)
        if s is None:
            return None
        v = P.parse_float(s.encode("utf-8", "surrogateescape"))
        if v is None or not math.isfinite(v):
            return None
        return v


class Derived:
    __slots__ = ("cpu", "gpu", "watts", "ram", "rx", "tx")

    def __init__(self) -> None:
        self.cpu: float | None = None
        self.gpu: list[float | None] = [None] * MAX_GPUS
        self.watts: float | None = None
        self.ram: float | None = None
        self.rx: float | None = None
        self.tx: float | None = None


class PowerPart:
    __slots__ = ("label", "w", "limit")

    def __init__(self, label: str, w: float | None, limit: float | None) -> None:
        self.label = label
        self.w = w
        self.limit = limit


class Power:
    def __init__(self) -> None:
        self.total: float | None = None
        self.label = ""
        self.parts: list[PowerPart] = []
        self.note = ""

    def add(self, label: str, w: float | None, limit: float | None) -> None:
        if len(self.parts) < 8:
            self.parts.append(PowerPart(label, w, limit))


NVIDIA, AMD, APPLE = 0, 1, 2


class GpuDesc:
    __slots__ = ("prefix", "kind", "name")

    def __init__(self, prefix: str, kind: int, name: str) -> None:
        self.prefix = prefix
        self.kind = kind
        self.name = name


def gpus_of(info: Info) -> list[GpuDesc]:
    out: list[GpuDesc] = []
    for line in info.lines:
        if not line.startswith("gpu."):
            continue
        eq = line.find("=")
        if eq < 0:
            continue
        if len(out) == MAX_GPUS:
            break
        if eq <= 4:
            continue
        pre = line[4:eq]
        kd = NVIDIA if pre[0] == "g" else AMD if pre[0] == "a" else APPLE
        # the prefix is kept to 8 bytes
        pb = pre.encode("utf-8", "surrogateescape")[:8].decode("utf-8", "surrogateescape")
        out.append(GpuDesc(pb, kd, line[eq + 1:]))
    return out


def power_of(info: Info, look: Any) -> Power:
    """Power breakdown from a host's info and a value lookup."""
    get = look.get
    p = Power()
    sysw = get("p.sys")
    if sysw is not None:
        p.add("CPU", get("p.cpu"), None)
        p.add("GPU", get("p.gpu"), None)
        a = get("p.ane")
        if a is not None and a > 0.05:
            p.add("ANE", a, None)
        a = get("p.dram")
        if a is not None:
            p.add("DRAM", a, None)
        a = get("p.display")
        if a is not None and a > 0.05:
            p.add("Display", a, None)
        known = 0.0
        for pt in p.parts:
            known += pt.w if pt.w is not None else 0.0
        if sysw - known > 0.05:
            p.add("Other", sysw - known, None)
        p.total = sysw
        p.label = "whole Mac"
        return p
    apu = get("p.apu")
    if apu is not None:
        gfx = get("p.apu.gfx")
        p.add("CPU", get("p.apu.cpu"), None)
        if gfx is not None:
            p.add("GPU", gfx, None)
            p.add("SoC", get("p.apu.soc"), None)
        else:
            p.add("GPU+SoC", get("p.apu.soc"), None)
        p.total = apu
        p.label = "chip"
        return p
    cpuw = get("p.cpu")
    if cpuw is not None:
        p.add("CPU", cpuw, None)
        p.add("GPU", get("p.gpu"), None)
        g = get("p.gpu")
        a = get("p.ane")
        p.total = cpuw + (g if g is not None else 0.0) + (a if a is not None else 0.0)
        p.label = "chip"
        return p
    pkg = get("p.pkg")
    p.add("CPU", pkg, None)
    gsum = 0.0
    ng = 0
    for g in gpus_of(info):
        w = get(g.prefix + ".pw")
        lim = get(g.prefix + ".pl")
        p.add("GPU", w, lim)
        if w is not None:
            gsum += w
            ng += 1
    if pkg is not None and ng > 0:
        p.total = pkg + gsum
        p.label = "CPU+GPU"
    elif ng > 0:
        p.total = gsum
        p.label = "GPU only"
        n = info.get("note.rapl")
        p.note = n if n is not None else "CPU power: RAPL is root-only (install vitals-rapl)"
    elif pkg is not None:
        p.total = pkg
        p.label = "CPU"
    return p


class FrameLook:
    """Values of bucket i of a query result."""
    __slots__ = ("m", "i")

    def __init__(self, m: dict[str, tuple[int, list[int], list[int]]], i: int) -> None:
        self.m = m
        self.i = i

    def get(self, name: str) -> float | None:
        s = self.m.get(name)
        if s is None:
            return None
        if s[1][self.i] == 0:
            return None
        return fdiv(float(s[2][self.i]), float(s[0]))


def frame_map(f: proto.RFrame, zero_scale_one: bool = False) -> dict[str, tuple[int, list[int], list[int]]]:
    """name -> (scale, n, avg); the first series of a name wins (RFrame.find)."""
    m: dict[str, tuple[int, list[int], list[int]]] = {}
    for s in f.series:
        if s.name not in m:
            sc = s.scale
            if zero_scale_one and sc == 0:
                sc = 1
            m[s.name] = (sc, s.n, s.avg)
    return m


MODE_LIVE, MODE_H1, MODE_D1, MODE_W1, MODE_MO1 = range(5)
MODE_SPAN = (0, 3600, 86400, 7 * 86400, 30 * 86400)
MODE_NAME = ("live", "1h", "1d", "1w", "1mo")
CLASSIC, BTOP = 0, 1


class Layout:
    """Sticky panel layout: graph height and the column of each panel are chosen
    once per key (size, host, panel set, style)."""

    def __init__(self) -> None:
        self.valid = False
        self.key: tuple[int, ...] = ()
        self.gh = 0
        self.side = [0] * 16

    def plan(self, key: tuple[int, ...], rows: int, ncol: int, measure: Any, heights: list[int]) -> int:
        np_key = key[3]
        if self.valid and self.key == key:
            gh = self.gh
            while True:
                np_: int = measure(gh, heights)
                if np_ != np_key:
                    break
                if self._body(heights[:np_], ncol) + 2 <= rows:
                    self.gh = gh
                    return np_
                if gh == 0:
                    break
                gh -= 1
        gh = min(max(rows // 3, 8), 30)
        np_ = 0
        while True:
            np_ = measure(gh, heights)
            b = sum(heights[:np_]) if ncol == 1 else two_col_height(heights[:np_])
            if b + 2 <= rows or gh == 0:
                break
            gh -= 1
        hl = hr = 0
        for i, x in enumerate(heights[:np_]):
            if ncol == 1 or hl <= hr:
                self.side[i] = 0
                hl += x
            else:
                self.side[i] = 1
                hr += x
        self.gh = gh
        self.key = key
        self.valid = True
        return np_

    def _body(self, h: list[int], ncol: int) -> int:
        t = [0, 0]
        for i, x in enumerate(h):
            t[0 if ncol == 1 else self.side[i]] += x
        return max(t)


def two_col_height(h: list[int]) -> int:
    hl = hr = 0
    for x in h:
        if hl <= hr:
            hl += x
        else:
            hr += x
    return max(hl, hr)


class Local:
    def __init__(self) -> None:
        from ..collect import Collector
        from ..series import Registry, Sample
        from ..procs import PowerMean, Scanner
        self.reg = Registry()
        self.col = Collector(self.reg)
        self.sample = Sample()
        self.procs = Scanner()
        # CPU package power since the last process scan (energy split)
        self.procs_w = PowerMean()


class HostCache:
    def __init__(self, app: App) -> None:
        self.saved = util.now()
        self.last_t = app.last_t
        self.interval_s = app.interval_s
        self.dir = app.dir
        self.info = app.info
        self.tracks = app.tracks
        self.h = (app.h_cpu, app.h_gpu, app.h_watts, app.h_ram, app.h_rx, app.h_tx)
        self.jobs = app.jobs.raw


class Z:
    def __init__(self) -> None:
        self.n = 0
        self.cpu = array("f")
        self.gpu = [array("f") for _ in range(MAX_GPUS)]
        self.watts = array("f")
        self.ram = array("f")
        self.rx = array("f")
        self.tx = array("f")
        self.kwh = 0.0
        self.start = 0
        self.end = 0
        self.tier = ""


def _f32(x: float | None) -> float:
    if x is None:
        return NAN
    return util.f32(x)


class PanelPainter:
    """A panel being drawn (or measured, when dry) at column x, width w."""
    __slots__ = ("scr", "x", "w", "y", "dry", "lines")

    def __init__(self, scr: Screen, x: int, w: int, y: int, dry: bool) -> None:
        self.scr = scr
        self.x = x
        self.w = w
        self.y = y
        self.dry = dry
        self.lines = 0

    def row(self) -> int:
        return self.y + self.lines

    def nl(self) -> None:
        self.lines += 1

    def txt(self, col: int, s: str, st: int) -> int:
        if self.dry or col >= self.w:
            return ulen(s)
        return self.scr.text(self.x + col, self.y + self.lines, s, st, self.w - col)

    def rep(self, col: int, ch: int, n: int, st: int) -> None:
        if self.dry:
            return
        k = min(n, self.w - col)
        if k > 0:
            self.scr.repeat(self.x + col, self.y + self.lines, ch, k, st)

    def put(self, col: int, ch: int, st: int) -> None:
        if self.dry or col >= self.w:
            return
        self.scr.put(self.x + col, self.y + self.lines, ch, st)


# ---------------------------------------------------------------- clicks

# Scrolling that keys, the wheel, swipes and the "more" counts share.
NAV_UP, NAV_DOWN, NAV_PAGE_UP, NAV_PAGE_DOWN, NAV_HOME, NAV_END = range(6)

# What a click does (tui.zig Act), as a tuple so it compares by value:
#   ("key", byte), ("host", index), ("nav", NAV_*), ("procs",)
Act = tuple[Any, ...]
ACT_PROCS: Act = ("procs",)


class Hits:
    """The clickable areas of the last frame, in screen cells. A page taller
    than the window is drawn with `dy` rows scrolled away and `clip_h` rows
    shown: areas are moved and cut to what is on screen."""
    MAX = 320
    __slots__ = ("items", "dy", "clip_h")

    def __init__(self, dy: int = 0, clip_h: int = 1 << 62) -> None:
        self.items: list[tuple[int, int, int, int, Act]] = []
        self.dy = dy
        self.clip_h = clip_h

    def clear(self) -> None:
        self.items = []
        self.dy = 0
        self.clip_h = 1 << 62

    def add(self, x: int, y: int, w: int, hh: int, act: Act) -> bool:
        """Returns whether any of it is on screen."""
        if w == 0 or hh == 0 or len(self.items) == self.MAX:
            return False
        top = max(y, self.dy)
        bot = min(y + hh, self.dy + self.clip_h)
        if bot <= top:
            return False
        self.items.append((x, top - self.dy, w, bot - top, act))
        return True

    def at(self, x: int, y: int) -> Act | None:
        """The topmost area at (x, y): later areas (tags in a border) are on
        top of earlier ones (the box)."""
        for tx, ty, tw, th, act in reversed(self.items):
            if tx <= x < tx + tw and ty <= y < ty + th:
                return act
        return None

    def has(self, act: Act) -> bool:
        return any(t[4] == act for t in self.items)


class Hint:
    """A footer hint ("b classic"); with an action it is clickable. `join`:
    no " · " before it ("+/- zoom" is "+", "/", "-", " zoom")."""
    __slots__ = ("t", "act", "join", "st")

    def __init__(self, t: str, act: Act | None = None, join: bool = False, st: int = T.DIM) -> None:
        self.t = t
        self.act = act
        self.join = join
        self.st = st


def hint_line(s: Screen, y: int, w: int, segs: list[Hint], pin: int, hits: Hits | None) -> None:
    """Hints joined by " · " on row y. Hints from `pin` on (scroll counts) are
    kept in view: when the line is too long they are right-aligned and the
    others are cut before them."""
    if y >= s.h or w == 0:
        return
    sep = " · "
    total = 0
    pinned = 0
    anyh = False
    for i, sg in enumerate(segs):
        if not sg.t:
            continue
        total += ulen(sg.t) + (3 if (anyh and not sg.join) else 0)
        if i >= pin:
            pinned += ulen(sg.t) + 3
        anyh = True
    split = total > w and 0 < pinned < w
    x = 0
    first = True
    # out of room: nothing more before the pinned part (no hint after a gap,
    # no "→" without its "←")
    full = False
    for i, sg in enumerate(segs):
        if not sg.t:
            continue
        if split and i >= pin and x < w - pinned + 3:
            # the pinned part starts at its right-aligned place
            x = w - pinned + 3
            first = True
            full = False
        if full:
            continue
        lim = w - pinned if (split and i < pin) else w
        if not first and not sg.join:
            # no separator without some of the hint after it
            if x + 3 >= lim:
                full = True
                continue
            x += s.text(x, y, sep, T.DIM, lim - x)
        first = False
        if x >= lim:
            full = True
            continue
        n = s.text(x, y, sg.t, sg.st, lim - x)
        tl = ulen(sg.t)
        if sg.act is not None and hits is not None and n == tl:
            hits.add(x, y, n, 1, sg.act)
        x += n
        if n < tl:
            full = True


# ---------------------------------------------------------------- keys and mouse

KEY_PEND_MAX = 32
# bytes per read of the terminal (a burst of wheel reports is ~16 each)
READ_MAX = 1024
# lines a wheel step (or a phone swipe's step) scrolls the host view
WHEEL_LINES = 3
# a lone ESC and the read after it are one sequence within this time
ESC_JOIN_NS = 50_000_000

EV_PRESS, EV_RELEASE, EV_DRAG, EV_MOVE, EV_WHEEL_UP, EV_WHEEL_DOWN, EV_OTHER = range(7)


class Mouse:
    """A mouse report. Coordinates are 0-based cells; wheel events (and the
    swipes of phone terminals, which arrive as wheel events) have no release."""
    __slots__ = ("ev", "button", "x", "y")

    def __init__(self, ev: int, x: int, y: int, button: int = 0) -> None:
        self.ev = ev
        self.button = button
        self.x = x
        self.y = y

    def __eq__(self, o: object) -> bool:
        return isinstance(o, Mouse) and (self.ev, self.button, self.x, self.y) == (o.ev, o.button, o.x, o.y)

    def __hash__(self) -> int:
        return hash((self.ev, self.button, self.x, self.y))

    def __repr__(self) -> str:
        return f"Mouse({self.ev}, {self.x}, {self.y}, button={self.button})"

    @staticmethod
    def decode(cb: int, x1: int, y1: int, released: bool) -> Mouse:
        """From the button byte (`cb`, already minus 32 in legacy reports),
        1-based coordinates and, for SGR, whether the final was 'm'."""
        x = max(x1 - 1, 0)
        y = max(y1 - 1, 0)
        btn = cb & 3
        if cb & 64 and not cb & 128:
            ev = EV_WHEEL_UP if btn == 0 else (EV_WHEEL_DOWN if btn == 1 else EV_OTHER)  # else: horizontal wheel
            return Mouse(ev, x, y)
        if cb & 128:
            return Mouse(EV_OTHER, x, y)  # buttons 8-11
        if cb & 32:
            return Mouse(EV_MOVE if btn == 3 else EV_DRAG, x, y, btn)
        if released:
            return Mouse(EV_RELEASE, x, y, btn)
        # legacy reports say "released" with button 3, not which one
        if btn == 3:
            return Mouse(EV_RELEASE, x, y, 0)
        return Mouse(EV_PRESS, x, y, btn)


# kinds of parse_key results
K_BYTE, K_CSI, K_SS3, K_MOUSE, K_IGNORED, K_INCOMPLETE = range(6)

_U32_MAX = 0xFFFFFFFF


def _zig_u32_dec(b: bytes) -> int | None:
    """std.fmt.parseInt(u32, s, 10): optional '+', digits with single '_'."""
    t = b[1:] if b[:1] == b"+" else b
    if not t or t[:1] == b"_" or t[-1:] == b"_" or b"__" in t:
        return None
    if not all(0x30 <= c <= 0x39 or c == 0x5F for c in t):
        return None
    v = int(t.replace(b"_", b""))
    return v if v <= _U32_MAX else None


def parse_sgr_mouse(params: bytes, final: int) -> Mouse | None:
    """"<b;x;y" with final M (press, drag, wheel) or m (release)."""
    if len(params) < 2 or params[0] != 0x3C:
        return None
    parts = params[1:].split(b";")
    if len(parts) != 3:
        return None
    v = [_zig_u32_dec(x) for x in parts]
    if v[0] is None or v[1] is None or v[2] is None:
        return None
    return Mouse.decode(v[0], v[1], v[2], final == 0x6D)


def parse_key(b: bytes) -> tuple[int, Any, int]:
    """The next key in `b` (non-empty): (kind, value, length in bytes).
    Complete CSI and SS3 sequences are one key, so F2 (ESC O Q) is not ESC,
    O, Q; mouse reports are one key, so their coordinates are never read as
    keys. Values: K_BYTE the byte, K_CSI (params, final), K_SS3 the final
    (0 when modified), K_MOUSE a Mouse."""
    if b[0] != 0x1B:
        return K_BYTE, b[0], 1
    n = len(b)
    if n == 1:
        return K_IGNORED, None, 1
    b1 = b[1]
    if b1 == 0x5B:  # '['
        # legacy (X10) mouse: ESC [ M and three bytes, each value + 32
        if n >= 3 and b[2] == 0x4D:
            if n < 6:
                return K_INCOMPLETE, None, n
            if b[3] < 32 or b[4] <= 32 or b[5] <= 32:
                return K_IGNORED, None, 6
            return K_MOUSE, Mouse.decode(b[3] - 32, b[4] - 32, b[5] - 32, False), 6
        i = 2
        while i < n and 0x30 <= b[i] <= 0x3F:  # parameters
            i += 1
        pend = i
        while i < n and 0x20 <= b[i] <= 0x2F:  # intermediates
            i += 1
        if i == n:
            return K_INCOMPLETE, None, n
        f = b[i]
        if 0x40 <= f <= 0x7E:
            params = bytes(b[2:pend])
            if params and params[0] == 0x3C and f in (0x4D, 0x6D):
                # a malformed report is dropped whole, never typed
                m = parse_sgr_mouse(params, f)
                if m is not None:
                    return K_MOUSE, m, i + 1
                return K_IGNORED, None, i + 1
            return K_CSI, (params, f), i + 1
        return K_IGNORED, None, i  # broken: drop what was read
    if b1 == 0x4F:  # 'O'
        i = 2
        while i < n and (0x30 <= b[i] <= 0x39 or b[i] == 0x3B):  # modifiers
            i += 1
        if i == n:
            return K_INCOMPLETE, None, n
        if 0x40 <= b[i] <= 0x7E:
            return K_SS3, (b[i] if i == 2 else 0), i + 1
        return K_IGNORED, None, i
    if b1 == 0x1B:
        # ESC ESC [ C (alt+arrow): the second ESC starts the sequence
        return K_IGNORED, None, 1
    return K_IGNORED, None, 2  # alt+key


# ---------------------------------------------------------------- signals

quit_flag = False
_wake_w = -1
_wake_sock: socket.socket | None = None
# the terminal set up by run (restored by the signal and crash paths)
active_term: T.Term | None = None
# set on SIGCONT: repaint every cell
redraw_all = False


def _wake() -> None:
    if _wake_sock is not None:
        try:
            _wake_sock.send(b"x")
        except OSError:
            pass
        return
    if _wake_w >= 0:
        try:
            os.write(_wake_w, b"x")
        except OSError:
            pass


def _on_signal(sig: int, _frame: Any) -> None:
    global quit_flag
    sigwinch = getattr(signal, "SIGWINCH", None)
    if sig != sigwinch:
        quit_flag = True  # TERM, INT, HUP, QUIT
    _wake()


def _on_tstp(_sig: int, _frame: Any) -> None:
    """^Z: give the terminal back (mouse reporting off, main screen, the
    saved mode), stop as the default action would, and take it again on fg.
    When the stop is discarded (an orphaned process group) the terminal is
    taken back at once."""
    if not hasattr(signal, "SIGTSTP"):
        return
    t = active_term
    if t is not None:
        t.leave()
    signal.signal(signal.SIGTSTP, signal.SIG_DFL)
    signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGTSTP})
    os.kill(os.getpid(), signal.SIGTSTP)  # stops here until fg
    signal.signal(signal.SIGTSTP, _on_tstp)
    _retake()


def _on_cont(_sig: int, _frame: Any) -> None:
    """fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
    terminal again if it was given back."""
    _retake()


def _retake() -> None:
    global redraw_all
    t = active_term
    if t is not None and not t.active:
        t.enter_tty(os.isatty(t.fd_out))
    redraw_all = True
    _wake()


def emergency_restore() -> None:
    """Leave the TUI's terminal modes (mouse reporting first) from a signal or
    crash path; nothing when the TUI is not running."""
    t = active_term
    if t is not None:
        t.leave()


def _install_signals() -> None:
    for name in ("SIGWINCH", "SIGTERM", "SIGINT", "SIGHUP", "SIGQUIT"):
        sg = getattr(signal, name, None)
        if sg is not None:
            signal.signal(sg, _on_signal)
    if hasattr(signal, "SIGTSTP"):
        signal.signal(signal.SIGTSTP, _on_tstp)
    if hasattr(signal, "SIGCONT"):
        signal.signal(signal.SIGCONT, _on_cont)


class App:
    max_cached = 10

    def __init__(self, cfg: Any) -> None:
        self.cfg = cfg
        self.scr = Screen()
        self.t = T.Term()
        self.dir = Dir()
        self.info = Info()
        self.local: Local | None = None
        self.conn: proto.Conn | None = None
        self.hosts: list[Any] = []
        self.host_i = 0
        self.h_cpu = Hist()
        self.h_gpu = [Hist() for _ in range(MAX_GPUS)]
        self.h_watts = Hist()
        self.h_ram = Hist()
        self.h_rx = Hist()
        self.h_tx = Hist()
        self.mode = MODE_LIVE
        self.offset = 0
        self.z = Z()
        self.z_dirty = True
        self.z_last_ns = 0
        self.z_width = 0
        self.last_t = 0
        self.status_msg = ""
        self.show_jobs = False
        self.mem_split = False
        self.jobs = jobsview.View()
        self.interval_s = 1
        self.wake = (-1, -1)
        self.frames = 0
        self.bytes_out = 0
        self.layout = Layout()
        self.style = BTOP
        self.tracks = Tracks()
        self.net_sync = False
        self.narrow = False
        self.cache: list[HostCache | None] = [None] * self.max_cached
        self.loaded: int | None = None
        self.cache_ttl = 900
        self.have_data = False
        self.cached_at = 0
        self.connecting = False
        self.connect_ns = 0
        self.reconnect_at_ns = 0
        self.backoff_ms = 0
        self.last_frame_ns = 0
        self.tty = False
        self.slow_painted = False
        self.pend_live = b""
        self.fleet: Any = None
        self.show_fleet = False
        # an escape sequence cut at the end of a read, and when a lone ESC
        # at the end of a read was held back
        self.key_pend = b""
        self.key_pend_ns = 0
        # the status line says "reconnected; waiting for data" until a live
        # frame arrives
        self.await_live = False
        # process and sensors boxes (btop view): answers and key state
        from .panels import State
        self.pv = State()
        # `o`: the process/sensors boxes off where they are on by default
        # (wide, narrow, strip) and on where they are off (medium)
        self.panels_flip = False
        # clickable areas of the last frame
        self.hits = Hits()
        # host view page taller than the window (narrow btop layouts that
        # would drop or squeeze boxes): first row shown, the largest first
        # row (0: the page fits), rows shown
        self.vscroll = 0
        self.vmax = 0
        self.vpage = 0
        # the tall page is drawn here, then its visible rows are copied
        self.vscr = Screen()
        # the process box has rows on screen this frame
        self.procs_on_screen = False
        # a left-button press: [x, y, last_y, moved, acc, target]; a click on
        # release if it did not move, a drag (touch scrolling) if it did
        self.press: list[Any] | None = None

    # ------------------------------------------------------------ host cache

    def save_host(self) -> None:
        i = self.loaded
        if i is None:
            return
        self.loaded = None
        if i >= self.max_cached or not self.dir.names:
            return
        self.cache[i] = HostCache(self)
        self.jobs.raw = b""
        self.dir = Dir()
        self.tracks = Tracks()
        self.h_cpu = Hist()
        self.h_gpu = [Hist() for _ in range(MAX_GPUS)]
        self.h_watts = Hist()
        self.h_ram = Hist()
        self.h_rx = Hist()
        self.h_tx = Hist()
        self.info = Info()

    def restore_host(self, i: int) -> int | None:
        if i >= self.max_cached:
            return None
        hc = self.cache[i]
        if hc is None:
            return None
        if util.now() - hc.saved > self.cache_ttl:
            self.cache[i] = None
            return None
        self.dir = hc.dir
        self.tracks = hc.tracks
        self.info = hc.info
        self.last_t = hc.last_t
        self.interval_s = hc.interval_s
        self.h_cpu, self.h_gpu, self.h_watts, self.h_ram, self.h_rx, self.h_tx = hc.h
        if hc.jobs:
            self.jobs.restore(hc.jobs, hc.saved)
        self.cache[i] = None
        return hc.saved

    def set_status(self, s: str) -> None:
        # cut, not dropped: "cannot connect to …" must show for a long address
        self.status_msg = util.fmt_cut(s, STATUS_MAX)

    # ------------------------------------------------------------ connection

    def switch_state(self) -> int | None:
        self.save_host()
        self.jobs.reset()
        self.pv.reset()
        since = self.restore_host(self.host_i)
        self.cached_at = since if since is not None else 0
        if since is None:
            self.h_cpu.clear()
            for h in self.h_gpu:
                h.clear()
            self.h_watts.clear()
            self.h_rx.clear()
            self.h_tx.clear()
            self.h_ram.clear()
            self.tracks.clear()
            self.dir.reset(0)
            self.info.set(b"")
            self.last_t = 0
        self.loaded = self.host_i
        self.z_dirty = True
        self.have_data = since is not None
        self.connect_ns = util.mono_ns()
        self.slow_painted = False
        self.status_msg = ""
        return since

    def connect_host(self) -> None:
        if self.conn is not None:
            self.conn.close()
        self.conn = None
        # a retry after a lost or failed connection (the status line says
        # so): keep saying it until data arrives, not a plain "loading…"
        retry = bool(self.status_msg) and self.loaded is not None and self.loaded == self.host_i
        since = self.switch_state()
        self.connecting = True
        self.paint_now()
        try:
            h = self.hosts[self.host_i]
            try:
                sock = proto.connect(h.addr)
            except proto.ProtoError:
                wait = self.schedule_reconnect()
                if self.host_i == 0:
                    try:
                        self.start_local()
                    except Exception:  # noqa: BLE001 - the local collector is optional
                        pass
                    self.set_status(f"no daemon on {'this host' if privacy >= 1 else h.addr}: sampling locally, retrying in {wait}s")
                else:
                    if privacy >= 1:
                        self.set_status(f"cannot connect to {self.host_name()}; retrying in {wait}s (r now)")
                    else:
                        self.set_status(f"cannot connect to {h.name} ({h.addr}); retrying in {wait}s (r now)")
                    if not self.have_data:
                        self.info.set(b"")
                        self.dir.reset(0)
                return
            self.reconnect_at_ns = 0
            self.backoff_ms = 0
            self.last_frame_ns = util.mono_ns()
            self.stop_local()
            self.conn = proto.Conn(sock)
            b = bytearray()
            proto.end(b, proto.begin(b, ord("i")))
            proto.end(b, proto.begin(b, ord("s")))
            try:
                self.conn.send(b)
            except OSError:
                pass
            self.status_msg = ""
            self.await_live = retry
            if retry:
                self.set_status(f"reconnected; waiting for data from {self.host_name()}…")
            self.pend_live = b""
            self.connecting = False
            self.paint_now()
            self.prefill(since)
            if self.pend_live:
                try:
                    self.on_live(self.pend_live)
                except Corrupt:
                    pass
                self.pend_live = b""
        finally:
            self.connecting = False

    def schedule_reconnect(self) -> int:
        self.backoff_ms = 1000 if self.backoff_ms == 0 else min(self.backoff_ms * 2, 10_000)
        self.reconnect_at_ns = util.mono_ns() + self.backoff_ms * 1_000_000
        return self.backoff_ms // 1000

    def conn_lost(self, why: str) -> None:
        if self.conn is not None:
            self.conn.close()
        self.conn = None
        wait = self.schedule_reconnect()
        self.set_status(f"daemon connection {why}; reconnecting in {wait}s (r now)")

    def start_local(self) -> None:
        if self.local is not None:
            return
        lo = Local()
        self.local = lo
        self.interval_s = self.cfg.interval
        ib = bytearray(f"host={util.hostname()}\nsource=local\n".encode("utf-8", "surrogateescape"))
        lo.sample.reset(lo.reg.count(), util.now())
        lo.col.sample(lo.sample)
        lo.col.info(ib)
        ib += f"procs={lo.procs.keys_text()}\n".encode()
        if self.cfg.price_per_kwh is not None:
            ib += f"price_per_kwh={zfmt(self.cfg.price_per_kwh)}\ncurrency={self.cfg.currency}\n".encode("utf-8", "surrogateescape")
        ib += f"baseline_watts={zfmt(self.cfg.baseline_watts)}\npsu_efficiency={zfmt(self.cfg.psu_efficiency)}\n".encode()
        self.info.set(bytes(ib))

    def stop_local(self) -> None:
        if self.local is None:
            return
        self.local.col.close()
        self.local.procs.close()
        self.local = None

    def local_sample(self) -> None:
        lo = self.local
        if lo is None:
            return
        lo.sample.reset(lo.reg.count(), util.now())
        try:
            lo.col.sample(lo.sample)
        except OSError:
            return
        if len(self.dir.names) != lo.reg.count():
            self.dir.reset(lo.reg.count())
            for i, (n, sc) in enumerate(zip(lo.reg.names, lo.reg.scales)):
                self.dir.set(i, n, sc)
            self.tracks.sync(self.dir.names)
        for i, v in enumerate(lo.sample.vals):
            if i < len(self.dir.vals):
                self.dir.vals[i] = v
        self.have_data = True
        self.last_t = lo.sample.t
        self.push_hist()
        self.local_panels()

    def local_panels(self) -> None:
        """Standalone mode: the process and sensors boxes from in-process readers."""
        lo = self.local
        if lo is None:
            return
        if not self.pv.want_procs and not self.pv.want_sensors:
            return
        cpu_w = self.dir.get("p.pkg")
        if cpu_w is None:
            cpu_w = self.dir.get("p.apu.cpu")
        if self.pv.want_procs:
            lo.procs_w.add(cpu_w)
        self.pv.local_refresh(lo.procs, lo.procs_w, lo.col, lo.sample, cpu_w)

    def box_opts(self, has_power: bool) -> Any:
        """Which boxes the btop layout has for this host."""
        from . import btop, panels
        return btop.Opts(has_power=has_power, procs=panels.supports_procs(self.info),
                         sensors=panels.supports_sensors(self.info), flip=self.panels_flip)

    def panels_avail(self) -> bool:
        """The host offers process or sensor lists and the btop layout at this
        size can show them."""
        from . import btop, panels
        if not panels.supports_procs(self.info) and not panels.supports_sensors(self.info):
            return False
        return btop.kind_of(self.scr.w, self.scr.h) != btop.TICKER

    def prefill(self, since: int | None) -> None:
        """Fill the live rings from the daemon's recent raw history."""
        cn = self.conn
        if cn is None:
            return
        try:
            info = self.await_frame(ord("I"), 3000)
        except (proto.ProtoError, Corrupt, OSError):
            return
        self.info.set(info)
        iv = self.info.num("interval")
        self.interval_s = util.clamp_usize(iv if iv is not None else 1.0, 3600)
        if self.interval_s == 0:
            self.interval_s = 1
        if not self.dir.names:
            try:
                d = self.await_frame(ord("D"), 3000)
                self.on_directory(d)
            except (proto.ProtoError, Corrupt, OSError):
                return
        names = self.graph_names()
        now = util.now()
        iv2 = self.interval_s
        start = now - HIST * iv2
        if since is not None:
            if now - since < iv2:
                return
            start = max(start, since)
        try:
            cn.send(proto.encode_query(start, now, iv2, names))
            payload = self.await_frame(ord("R"), 5000)
            f = proto.decode_result(payload)
        except (proto.ProtoError, Corrupt, OSError, struct.error):
            return
        m = frame_map(f)
        for i in range(f.nb):
            look = FrameLook(m, i)
            self.push_derived(self.derive(look))
            self.tracks.push(look)
        for di, name in enumerate(self.dir.names):
            if self.dir.vals[di] != MISSING:
                continue
            sr = m.get(name)
            if sr is None:
                continue
            k = f.nb
            while k > 0:
                k -= 1
                if sr[1][k] == 0:
                    continue
                v = fdiv(float(sr[2][k]), float(sr[0]))
                self.dir.vals[di] = util.sat_i64(round_half_away(v * float(self.dir.scales[di])))
                self.have_data = True
                break

    def await_frame(self, want: int, timeout_ms: int) -> bytes:
        cn = self.conn
        if cn is None:
            raise proto.Closed()
        while True:
            while True:
                fr = cn.poll()
                if fr is None:
                    break
                ty, p = fr
                if ty == want:
                    return p
                if ty == proto.R_DIR:
                    try:
                        self.on_directory(p)
                    except (Corrupt, struct.error):
                        pass
                elif ty == proto.R_INFO:
                    self.info.set(p)
                elif ty == proto.R_JOBS:
                    self.jobs.on_jobs(p)
                elif ty == proto.R_LIVE:
                    self.pend_live = p
                elif ty == proto.R_ERR:
                    raise proto.ServerError("")
            if not cn.fill(timeout_ms):
                raise proto.Closed()

    def drain_frames(self) -> None:
        cn = self.conn
        if cn is None:
            return
        while True:
            try:
                fr = cn.poll()
            except Corrupt:
                return
            if fr is None:
                return
            ty, p = fr
            try:
                if ty == proto.R_DIR:
                    self.on_directory(p)
                elif ty == proto.R_LIVE:
                    self.on_live(p)
                elif ty == proto.R_INFO:
                    self.info.set(p)
                elif ty == proto.R_JOBS:
                    self.jobs.on_jobs(p)
                elif ty == proto.R_RESULT:
                    self.on_result(p)
                elif ty == proto.R_PROCS:
                    self.pv.on_procs(p)
                elif ty == proto.R_SENSORS:
                    self.pv.on_sensors(p)
            except (Corrupt, struct.error):
                pass

    def on_directory(self, p: bytes) -> None:
        r = Reader(p)
        r.u32()
        n = r.u16()
        d = self.dir
        if n == len(d.names) and n > 0:
            r2 = Reader(p, r.pos)
            same = True
            try:
                for i in range(n):
                    name = proto.read_str16(r2)
                    scale = r2.u32()
                    if name != d.names[i] or (1 if scale == 0 else scale) != d.scales[i]:
                        same = False
                        break
            except Corrupt:
                same = False
            if same:
                self.tracks.sync(d.names)
                return
        d.reset(n)
        for i in range(n):
            try:
                name = proto.read_str16(r)
                scale = r.u32()
            except Corrupt:
                d.keep(i)
                raise
            d.set(i, name, scale)
        self.tracks.sync(d.names)

    def on_live(self, p: bytes) -> None:
        r = Reader(p)
        t = r.i64()
        n = r.u16()
        vals = self.dir.vals
        nv = len(vals)
        if r.rest() >= 4 * n:
            raw = struct.unpack_from("<%di" % n, p, r.pos)
            for i in range(min(n, nv)):
                v = raw[i]
                vals[i] = MISSING if v == proto.NONE else v
        else:
            for i in range(n):
                v = r.i32()
                if i < nv:
                    vals[i] = MISSING if v == proto.NONE else v
        self.last_t = t
        self.have_data = True
        self.cached_at = 0
        if self.await_live:
            self.await_live = False
            self.status_msg = ""
        self.push_hist()

    def push_hist(self) -> None:
        self.push_derived(self.derive(self.dir))
        self.tracks.push(self.dir)

    def push_derived(self, d: Derived) -> None:
        self.h_cpu.push(d.cpu)
        for i in range(MAX_GPUS):
            self.h_gpu[i].push(d.gpu[i])
        self.h_watts.push(d.watts)
        self.h_ram.push(d.ram)
        self.h_rx.push(d.rx)
        self.h_tx.push(d.tx)

    # ------------------------------------------------------------ derivations

    def gpus(self) -> list[GpuDesc]:
        return gpus_of(self.info)

    def iface_kind(self, name: str) -> str:
        v = self.info.get("if." + name)
        return v if v is not None else ""

    def graph_names(self) -> list[str]:
        buf = ["cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx",
               "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall"]
        for name in self.dir.names:
            if len(buf) + 1 >= 512:
                break
            is_gpu = len(name) > 2 and name[0] in "gam" and _isdigit(name[1]) and (name.endswith(".u") or name.endswith(".pw"))
            is_net = name.startswith("n.") and (name.endswith(".rx") or name.endswith(".tx"))
            if is_gpu or is_net:
                buf.append(name)
        for name in self.tracks.names:
            if len(buf) >= 512:
                break
            buf.append(name)
        return buf

    def derive(self, look: Any) -> Derived:
        get = look.get
        d = Derived()
        d.cpu = get("cpu")
        u = get("mem.used")
        if u is not None:
            t = get("mem.total")
            if t is not None and t > 0:
                d.ram = 100 * u / t
        for i, g in enumerate(self.gpus()):
            d.gpu[i] = get(g.prefix + ".u")
        d.watts = power_of(self.info, look).total
        rx = tx = 0.0
        anyn = False
        for name in self.dir.names:
            if not name.startswith("n."):
                continue
            is_rx = name.endswith(".rx")
            if (not is_rx and not name.endswith(".tx")) or len(name) < 5:
                continue
            kind = self.iface_kind(name[2:-3])
            if kind != "ether" and kind != "wifi":
                continue
            v = get(name)
            if v is None:
                continue
            anyn = True
            if is_rx:
                rx += v * 1024
            else:
                tx += v * 1024
        if anyn:
            d.rx = rx
            d.tx = tx
        return d

    def power(self, look: Any) -> Power:
        return power_of(self.info, look)

    # ------------------------------------------------------------ zoom queries

    def refresh_zoom(self, width: int) -> None:
        self.z_dirty = False
        self.z_last_ns = util.mono_ns()
        self.z_width = width
        cn = self.conn
        if cn is None:
            self.z.n = 0
            self.set_status("history needs the daemon (vitals daemon)")
            return
        span = MODE_SPAN[self.mode]
        end = util.now() - self.offset
        start = end - span
        want = 2 * self.scr.w if self.style == BTOP else width
        nb = max(min(want, 2048), 8)
        step = max(span // nb, 1)
        try:
            cn.send(proto.encode_query(start, end, step, self.graph_names()))
        except OSError:
            pass

    def on_result(self, payload: bytes) -> None:
        try:
            f = proto.decode_result(payload)
        except (Corrupt, struct.error):
            return
        n = min(f.nb, 2048)
        z = self.z
        z.n = n
        z.start = f.start
        z.end = util.sat64(f.start + util.sat64(f.nb * f.step))
        z.tier = util.utf8_prefix(f.tier.encode("utf-8", "surrogateescape"), 8).decode("utf-8", "surrogateescape") \
            if len(f.tier.encode("utf-8", "surrogateescape")) > 8 else f.tier
        m = frame_map(f)
        cpu, ram, watts, rx, tx = [], [], [], [], []
        gpu: list[list[float]] = [[] for _ in range(MAX_GPUS)]
        kwh = 0.0
        for i in range(n):
            d = self.derive(FrameLook(m, i))
            cpu.append(_f32(d.cpu))
            for g in range(MAX_GPUS):
                gpu[g].append(_f32(d.gpu[g]))
            watts.append(_f32(d.watts))
            rx.append(_f32(d.rx))
            tx.append(_f32(d.tx))
            ram.append(_f32(d.ram))
            if d.watts is not None:
                kwh += d.watts * float(f.step) / 3.6e6
        z.cpu = array("f", cpu)
        z.gpu = [array("f", x) for x in gpu]
        z.watts = array("f", watts)
        z.ram = array("f", ram)
        z.rx = array("f", rx)
        z.tx = array("f", tx)
        z.kwh = kwh
        m1 = frame_map(f, True)
        for k, name in enumerate(self.tracks.names):
            self.tracks.z[k] = array("f")
            sr = m1.get(name)
            if sr is None:
                continue
            self.tracks.z[k] = array("f", [NAN if sr[1][i] == 0 else _f32(fdiv(float(sr[2][i]), float(sr[0]))) for i in range(n)])

    # ------------------------------------------------------------ main loop

    def paint_now(self) -> None:
        if not self.tty:
            return
        w, h = self.t.size()
        if w != self.scr.w or h != self.scr.h:
            self.scr.resize(w, h)
        self.draw()
        self.bytes_out += self.scr.flush(self.t.fd_out)

    def loading_msg(self) -> str | None:
        if self.have_data or self.local is not None:
            return None
        host = masked(1, "host ", self.host_i + 1, self.hosts[self.host_i].name)
        if self.connecting:
            return f"connecting to {host}…"
        if self.conn is None:
            return None
        if util.mono_ns() - self.connect_ns > 10_000_000_000:
            return f"still waiting for data from {host}…"
        return "loading…"

    def run(self) -> None:
        global _wake_w, _wake_sock, quit_flag, active_term
        self.t.enter()
        self.tty = True
        active_term = self.t
        win_keys: socket.socket | None = None
        win_wake: tuple[socket.socket, socket.socket] | None = None
        try:
            if util.IS_WINDOWS:
                wr, ww = socket.socketpair()
                ww.setblocking(False)
                kr, kw = socket.socketpair()
                win_wake = (wr, ww)
                win_keys = kr
                _wake_sock = ww
                self.wake = (wr.fileno(), ww.fileno())
                if self.t._win is not None:
                    self.t._win.spawn_reader(kw, ww)
            else:
                rfd, wfd = os.pipe()
                os.set_blocking(wfd, False)
                self.wake = (rfd, wfd)
                _wake_w = wfd
            _install_signals()
            self._loop(win_keys, win_wake[0] if win_wake else None)
        finally:
            # also on an exception (Python's panic): mouse reporting off first
            _wake_sock = None
            _wake_w = -1
            active_term = None
            self.t.leave()
            if win_keys is not None:
                try:
                    win_keys.close()
                except OSError:
                    pass
            if win_wake is not None:
                for sk in win_wake:
                    try:
                        sk.close()
                    except OSError:
                        pass

    def _loop(self, win_keys: socket.socket | None = None, win_wake_r: socket.socket | None = None) -> None:
        global quit_flag, redraw_all
        self.connect_host()
        next_local_ns = util.mono_ns() + 300_000_000
        dirty = True
        last_age_s = 0
        pollo = util.Poller
        in_fd = win_keys.fileno() if win_keys is not None else 0
        while not quit_flag:
            w, h = self.t.size()
            if w != self.scr.w or h != self.scr.h:
                self.scr.resize(w, h)
                dirty = True
                if self.mode != MODE_LIVE:
                    self.z_dirty = True
            if self.mode != MODE_LIVE and (self.z_dirty or util.mono_ns() - self.z_last_ns > 30_000_000_000):
                self.refresh_zoom(self.graph_width())
            if not self.have_data and self.conn is not None and not self.slow_painted and \
                    util.mono_ns() - self.connect_ns > 10_000_000_000:
                self.slow_painted = True
                dirty = True
            if (self.cached_at != 0 or self.jobs.cached_at != 0 or self.show_fleet) and util.now() != last_age_s:
                last_age_s = util.now()
                dirty = True
            if redraw_all:
                # back from ^Z: the terminal was in another state meanwhile
                redraw_all = False
                self.scr.full = True
                dirty = True
            if dirty:
                self.draw()
                self.bytes_out += self.scr.flush(self.t.fd_out)
                self.frames += 1
                dirty = False
            # ask for what the frame just drawn shows (the drawing decides
            # which boxes are on screen) before waiting: right after connecting
            # the daemon's cached process scan and sensors then arrive at
            # once instead of after the next live sample, up to a second later
            if self.show_jobs and self.conn is not None:
                self.jobs.maybe_request(self.conn)
            if not self.show_jobs and not self.show_fleet and self.conn is not None:
                self.pv.maybe_request(self.conn, self.info, self.interval_s)
            p = pollo()
            p.register(in_fd, util.POLLIN)
            p.register(self.wake[0], util.POLLIN)
            conn_fd = self.conn.fd if self.conn is not None else -1
            if conn_fd >= 0:
                p.register(conn_fd, util.POLLIN)
            fleet_fds: list[tuple[int, int]] = []
            if self.fleet is not None:
                fleet_fds = self.fleet.fds()
                for fd, ev in fleet_fds:
                    p.register(fd, ev)
            timeout = 1000
            if self.fleet is not None:
                timeout = min(timeout, self.fleet.timeout_ms())
            if self.local is not None:
                now = util.mono_ns()
                timeout = (next_local_ns - now) // 1_000_000 + 1 if next_local_ns > now else 0
            if self.reconnect_at_ns != 0:
                now = util.mono_ns()
                until = (self.reconnect_at_ns - now) // 1_000_000 + 1 if self.reconnect_at_ns > now else 0
                timeout = min(timeout, until)
            try:
                evs = dict(p.poll(timeout))
            except InterruptedError:
                evs = {}
            ev0 = evs.get(in_fd, 0)
            if ev0 & (util.POLLHUP | util.POLLERR | util.POLLNVAL) and not ev0 & util.POLLIN:
                break
            if ev0 & util.POLLIN:
                try:
                    kb = win_keys.recv(READ_MAX) if win_keys is not None else os.read(0, READ_MAX)
                except InterruptedError:
                    continue  # ^Z and back, a resize
                except OSError:
                    break
                if not kb:
                    break
                if self.on_keys(kb):
                    dirty = True
            if evs.get(self.wake[0], 0) & util.POLLIN:
                try:
                    if win_wake_r is not None:
                        win_wake_r.recv(64)
                    else:
                        os.read(self.wake[0], 64)
                except OSError:
                    pass
                dirty = True
            if self.fleet is not None:
                if self.fleet.handle([(fd, evs.get(fd, 0)) for fd, _ in fleet_fds]) and self.show_fleet:
                    dirty = True
                if self.fleet.tick() and self.show_fleet:
                    dirty = True
            if self.conn is not None and self.conn.broken:
                self.conn_lost("closed")
                dirty = True
            if self.conn is not None and conn_fd >= 0 and evs.get(conn_fd, 0) & (util.POLLIN | util.POLLHUP):
                try:
                    alive = self.conn.fill(0)
                    if not alive:
                        self.conn_lost("closed")
                    else:
                        self.last_frame_ns = util.mono_ns()
                        self.drain_frames()
                except proto.ProtoError:
                    pass
                dirty = True
            if self.conn is not None:
                quiet = max(3 * self.interval_s * 1_000_000_000, 10_000_000_000)
                if util.mono_ns() - self.last_frame_ns > quiet:
                    self.conn_lost("went silent")
                    dirty = True
            if self.reconnect_at_ns != 0 and util.mono_ns() >= self.reconnect_at_ns:
                self.reconnect_at_ns = 0
                self.connect_host()
                dirty = True
            if self.local is not None and util.mono_ns() >= next_local_ns:
                self.local_sample()
                next_local_ns = util.mono_ns() + self.interval_s * 1_000_000_000
                dirty = True

    def graph_width(self) -> int:
        cols = self.scr.w
        if cols < 84:
            return min(cols, 72)
        return (cols - 3) // 2

    def on_keys(self, keys_in: bytes) -> bool:
        """Returns true when the screen needs a redraw."""
        global quit_flag, privacy
        keys = bytes(keys_in)
        # a lone ESC held from a read long ago was typed: drop it, so the
        # next key is not read as alt+key
        if len(self.key_pend) == 1 and util.mono_ns() - self.key_pend_ns > ESC_JOIN_NS:
            self.key_pend = b""
        if self.key_pend:
            # a sequence cut by the previous read comes first
            keys = self.key_pend + keys[:KEY_PEND_MAX + READ_MAX - len(self.key_pend)]
            self.key_pend = b""
        i = 0
        n = len(keys)
        changed = False
        while i < n:
            # a read that ends in ESC may have cut a sequence (a burst of
            # wheel reports): keep the ESC for the next read, which joins it
            # if it comes at once (a typed ESC does nothing either way)
            if keys[i] == 0x1B and i + 1 == n:
                self.key_pend = b"\x1b"
                self.key_pend_ns = util.mono_ns()
                break
            kind, val, ln = parse_key(keys[i:])
            if kind == K_MOUSE:
                i += ln
                if self.on_mouse(val):
                    changed = True
                continue
            if kind == K_INCOMPLETE:
                # wait for the rest (terminals write a sequence at once, so
                # this is a read boundary, not a typed ESC)
                if ln <= KEY_PEND_MAX:
                    self.key_pend = keys[i:i + ln]
                break
            if kind == K_IGNORED:
                i += ln
                continue
            if kind == K_CSI or kind == K_SS3:
                i += ln
                if self.on_sequence(kind, val):
                    changed = True
                continue
            k = val
            i += ln
            # process box sort keys (only those the host offers, only while shown)
            if self.pv.want_procs and not self.show_jobs and not self.show_fleet and self.pv.on_key(k, self.info):
                changed = True
                continue
            c = chr(k)
            if c in "qQ" or k == 3:
                quit_flag = True
            elif c == "\t":
                self.next_host()
            elif c in "+=z":
                self.zoom(-1)
            elif c in "-_Z":
                self.zoom(1)
            elif c == "h":
                self.scroll(1)
            elif c == "l":
                self.scroll(-1)
            elif c in "Lg":
                self.mode = MODE_LIVE
                self.offset = 0
            elif c in "jJ":
                self.show_jobs = not self.show_jobs
                self.jobs.last_req_ns = 0
            elif c == "r":
                self.backoff_ms = 0
                self.reconnect_at_ns = 0
                self.connect_host()
            elif c in "bB":
                self.style = BTOP if self.style == CLASSIC else CLASSIC
                self.layout.valid = False
                if self.mode != MODE_LIVE:
                    self.z_dirty = True
            elif c in "sS":
                self.net_sync = not self.net_sync
            elif c in "oO":
                if self.style != BTOP or not self.panels_avail():
                    continue
                self.panels_flip = not self.panels_flip
                self.pv.scroll = 0
            elif c in "fF":
                self.toggle_fleet()
            elif c in "pP":
                privacy = (privacy + 1) % 3
                self.layout.valid = False
            elif "1" <= c <= "9":
                ix = k - 0x31
                # in the fleet view a number opens that host
                if self.show_fleet and ix < len(self.hosts):
                    self.toggle_fleet()
                if ix < len(self.hosts) and ix != self.host_i:
                    self.host_i = ix
                    self.connect_host()
            else:
                continue
            changed = True
        return changed

    def on_sequence(self, kind: int, val: Any) -> bool:
        """Arrows, shift-tab, page keys and Home/End; every other complete
        sequence (F1, F2, modified arrows, ...) is ignored rather than read as
        its bytes."""
        if kind == K_CSI:
            params, a = val
        else:
            params, a = b"", val  # application cursor keys: ESC O C
        if not params:
            if a == 0x44:
                self.scroll(1)
            elif a == 0x43:
                self.scroll(-1)
            elif a == 0x5A:
                if kind != K_CSI:
                    return False
                self.prev_host()
            elif a == 0x41:
                return self.nav(NAV_UP, False)
            elif a == 0x42:
                return self.nav(NAV_DOWN, False)
            elif a == 0x48:
                return self.nav(NAV_HOME, True)
            elif a == 0x46:
                return self.nav(NAV_END, True)
            else:
                return False
            return True
        if kind != K_CSI:
            return False
        # shift+arrows and shift+PgUp/PgDn: the page, never the process list
        if params == b"1;2" and a in (0x41, 0x42):
            return self.nav(NAV_UP if a == 0x41 else NAV_DOWN, True)
        if a != 0x7E:
            return False
        if params == b"5":
            return self.nav(NAV_PAGE_UP, False)
        if params == b"6":
            return self.nav(NAV_PAGE_DOWN, False)
        if params == b"5;2":
            return self.nav(NAV_PAGE_UP, True)
        if params == b"6;2":
            return self.nav(NAV_PAGE_DOWN, True)
        if params in (b"1", b"7"):
            return self.nav(NAV_HOME, True)
        if params in (b"4", b"8"):
            return self.nav(NAV_END, True)
        return False

    def nav(self, n: int, page: bool) -> bool:
        """Scrolling by keys, wheel, swipe or a "more" count. The fleet view
        scrolls by card rows. The host view: the process list when its box is
        on screen (unless `page`), else the page when it is taller than the
        window; at either end of the list, the page goes on (as nested scroll
        areas do in a browser). True when something moved."""
        if self.show_jobs:
            return False
        back = n in (NAV_UP, NAV_PAGE_UP, NAV_HOME)
        if self.show_fleet:
            f = self.fleet
            if f is None:
                return False
            g = f.grid
            if not g.scrolls():
                return False
            if n in (NAV_UP, NAV_DOWN):
                step = 1
            elif n in (NAV_PAGE_UP, NAV_PAGE_DOWN):
                step = max(g.vis, 2) - 1
            else:
                step = g.rows
            old = f.scroll
            f.scroll = max(f.scroll - step, 0) if back else min(f.scroll + step, g.max_first())
            return bool(f.scroll != old)
        if not page and self.pv.want_procs and self.procs_on_screen and n not in (NAV_HOME, NAV_END):
            before = self.pv.scroll
            pstep = 1 if n in (NAV_UP, NAV_DOWN) else max(self.pv.visible, 2) - 1
            self.pv.scroll_by(-pstep if back else pstep)
            if self.pv.scroll != before or self.vmax == 0:
                return True
        if self.vmax == 0:
            return False
        if n in (NAV_UP, NAV_DOWN):
            step = 1
        elif n in (NAV_PAGE_UP, NAV_PAGE_DOWN):
            step = max(self.vpage, 2) - 1
        else:
            step = self.vmax
        old = self.vscroll
        self.vscroll = max(self.vscroll - step, 0) if back else min(self.vscroll + step, self.vmax)
        return self.vscroll != old

    def on_mouse(self, m: Mouse) -> bool:
        """Wheel (and phone swipes, which arrive as wheel events): over the
        process list it scrolls the list, elsewhere the page or the fleet. A
        left click acts on release where it was pressed; a press that moves is
        a drag, which scrolls like a swipe (finger up = down)."""
        ev = m.ev
        if ev in (EV_WHEEL_UP, EV_WHEEL_DOWN):
            up = ev == EV_WHEEL_UP
            if self.show_fleet:
                return self.nav(NAV_UP if up else NAV_DOWN, False)
            on_procs = self.hits.at(m.x, m.y) == ACT_PROCS
            moved = False
            for _ in range(WHEEL_LINES):
                if self.nav(NAV_UP if up else NAV_DOWN, not on_procs):
                    moved = True
            return moved
        if ev == EV_PRESS:
            if m.button != 0:
                return False
            self.press = [m.x, m.y, m.y, False, 0, self.hits.at(m.x, m.y)]
            return False
        if ev == EV_DRAG:
            p = self.press
            if p is None or m.button != 0 or m.y == p[2]:
                return False
            d = p[2] - m.y
            p[2] = m.y
            p[3] = True
            return self.drag_by(d, p)
        if ev == EV_RELEASE:
            p = self.press
            if p is None:
                return False
            self.press = None
            if p[3]:
                return False
            # a click: pressed and released on the same target
            t = p[5]
            if t is None:
                return False
            r = self.hits.at(m.x, m.y)
            if r is None or t != r:
                return False
            return self.act(t)
        return False

    def drag_by(self, d: int, p: list[Any]) -> bool:
        """Drag scrolling: the fleet by whole card rows, the page or the
        process list (when the drag started on it) by lines."""
        if self.show_fleet:
            f = self.fleet
            if f is None:
                return False
            p[4] += d
            rh = max(f.grid.row_h(0), 1)
            moved = False
            while p[4] >= rh:
                moved = self.nav(NAV_DOWN, False) or moved
                p[4] -= rh
            while p[4] <= -rh:
                moved = self.nav(NAV_UP, False) or moved
                p[4] += rh
            return moved
        on_procs = p[5] == ACT_PROCS
        moved = False
        for _ in range(abs(d)):
            moved = self.nav(NAV_DOWN if d > 0 else NAV_UP, not on_procs) or moved
        return moved

    def act(self, a: Act) -> bool:
        """A click on a target: the key it stands for, the host, or scrolling."""
        if a[0] == "key":
            return self.on_keys(bytes([a[1]]))
        if a[0] == "host":
            idx = a[1]
            if idx >= len(self.hosts):
                return False
            # as its number key does in the fleet view
            if self.show_fleet:
                self.toggle_fleet()
            if idx != self.host_i:
                self.host_i = idx
                self.connect_host()
            return True
        if a[0] == "nav":
            return self.nav(a[1], True)
        return False

    def toggle_fleet(self) -> None:
        from . import fleet
        if self.show_fleet:
            self.show_fleet = False
            if self.fleet is not None:
                self.fleet.close()
            self.layout.valid = False
            return
        if self.fleet is None:
            self.fleet = fleet.Fleet(self.hosts)
        self.fleet.open()
        self.show_fleet = True

    def next_host(self) -> None:
        if len(self.hosts) < 2:
            return
        self.host_i = (self.host_i + 1) % len(self.hosts)
        self.connect_host()

    def prev_host(self) -> None:
        if len(self.hosts) < 2:
            return
        self.host_i = (self.host_i + len(self.hosts) - 1) % len(self.hosts)
        self.connect_host()

    def zoom(self, d: int) -> None:
        self.mode = min(max(self.mode + d, 0), len(MODE_SPAN) - 1)
        if self.mode == MODE_LIVE:
            self.offset = 0
        self.z_dirty = True

    def scroll(self, d: int) -> None:
        if self.mode == MODE_LIVE:
            if d > 0:
                self.mode = MODE_H1
                self.offset = 0
                self.z_dirty = True
            return
        span = MODE_SPAN[self.mode]
        # no further back than the longest retention (the 15m tier: 10 years
        # by default): beyond it there is never data
        tr = self.cfg.tiers
        oldest = max(tr.m15.retention, tr.m1.retention, tr.raw.retention)
        self.offset = min(max(self.offset + (span // 2) * d, 0), max(oldest, 0))
        self.z_dirty = True

    # ------------------------------------------------------------ drawing

    def draw(self) -> None:
        from . import btop
        s = self.scr
        s.clear()
        self.hits.clear()
        # only the btop host view has a page taller than the window
        self.vmax = 0
        self.vpage = 0
        self.procs_on_screen = False
        # the boxes drawn below ask again: none shown (classic, jobs, fleet,
        # `o`, too small) means no process or sensor requests
        self.pv.want_procs = False
        self.pv.want_sensors = False
        tiny = (s.w < 16 or s.h < 2) if (self.style == BTOP and not self.show_jobs) else (s.w < 20 or s.h < 5)
        if tiny:
            s.text(0, 0, "vitals: too small", T.DIM, s.w)
            return
        if self.show_fleet and self.fleet is not None:
            from . import fleet
            fleet.draw(self.fleet, s, self.status_msg, self.hits)
            return
        if self.show_jobs:
            self.jobs.price = self.info.num("price_per_kwh")
            cur = self.info.get("currency")
            self.jobs.currency = cur if cur is not None else "$"
            self.jobs.macos = self.info.get("os") == "macos"
            lm = self.loading_msg()
            if lm is not None and self.connecting:
                s.text(0, 0, self.host_name(), T.BOLD, s.w)
                s.text(0, 2, lm, T.DIM, s.w)
                return
            # jobs=1: tracked; jobs=0: off in its config
            jv = self.info.get("jobs")
            self.jobs.off = jv == "0"
            tracked = None if self.info.get("host") is None else jv == "1"
            self.jobs.draw(s, self.host_name(), self.conn is not None, tracked)
            # its footer, when drawn, starts with "j back"
            if s.w >= 6:
                row = (s.h - 1) * s.w
                if s.ch[row:row + 6] == [ord(c) for c in "j back"]:
                    self.hits.add(0, s.h - 1, 6, 1, ("key", ord("j")))
            return
        if self.style == BTOP and btop.fits(s.w, s.h):
            btop.draw(self)
            return
        lm = self.loading_msg()
        if lm is not None:
            s.text(0, 0, self.host_name(), T.BOLD, s.w)
            s.text(max(s.w - ulen(lm), 0) // 2, s.h // 2, lm, T.DIM, s.w)
            self.footer(s.h - 1, s.w)
            return
        cols = s.w
        rows = s.h
        ncol = 1 if cols < 84 else 2
        colw = min(cols, 72) if ncol == 1 else (cols - 3) // 2
        self.narrow = ncol == 1
        heights = [0] * 16

        def measure(gh: int, out: list[int]) -> int:
            return self.panels(PanelPainter(s, 0, colw, 0, True), gh, out)

        key = (cols, rows, self.host_i, measure(0, heights), len(self.gpus()), 0)
        np_ = self.layout.plan(key, rows, ncol, measure, heights)
        gh = self.layout.gh
        d = self.derive(self.dir)
        self.header(d, colw if ncol == 1 else cols)
        if ncol == 1:
            y = 1
            for pi in range(np_):
                self.panel(pi, PanelPainter(s, 0, colw, y, False), gh)
                y += heights[pi]
            self.footer(y, colw)
        else:
            yl = yr = 1
            for pi in range(np_):
                if self.layout.side[pi] == 0:
                    self.panel(pi, PanelPainter(s, 0, colw, yl, False), gh)
                    yl += heights[pi]
                else:
                    self.panel(pi, PanelPainter(s, colw + 3, colw, yr, False), gh)
                    yr += heights[pi]
            bottom = max(yl, yr)
            for y in range(1, min(bottom, rows)):
                s.put(colw + 1, y, 0x2502, T.DIM)
            self.footer(bottom, cols)

    def cached_label(self) -> str:
        if self.cached_at == 0:
            return ""
        return f" · cached {max(0, util.now() - self.cached_at)}s ago"

    def host_name(self) -> str:
        h = self.info.get("host")
        return masked(1, "host ", self.host_i + 1, h if h is not None else self.hosts[self.host_i].name)

    def cpu_model(self) -> str:
        if privacy >= 2:
            return "CPU"
        c = self.info.get("cpu")
        return c if c is not None else "CPU"

    def header(self, d: Derived, w: int) -> None:
        s = self.scr
        host = self.host_name()
        tm = util.local_tm(self.last_t if self.last_t > 0 else util.now())
        clock = "%02d:%02d:%02d" % (tm.tm_hour, tm.tm_min, tm.tm_sec)
        pw = "↯" + watts_str(d.watts) if d.watts is not None else ""
        used = ulen(host) + len(clock) + ulen(pw)
        gap = w - used if w > used else 1
        x = s.text(0, 0, host, T.BOLD, w)
        cl = self.cached_label()
        if cl and x + ulen(cl) + 2 < gap // 2 + x:
            x += s.text(x, 0, cl, T.DIM, w - x)
        x += gap // 2
        x += s.text(x, 0, pw, T.fgc(T.YELLOW), w - min(x, w))
        x += gap - gap // 2
        s.text(x, 0, clock, T.DIM, w - min(x, w))

    def footer(self, y: int, w: int) -> None:
        s = self.scr
        if y >= s.h:
            return
        # a page taller than the window: rows above and below, kept in view
        up = f"▲ {self.vscroll} rows" if self.vscroll > 0 else ""
        down = f"▼ {self.vmax - self.vscroll} rows" if self.vscroll < self.vmax else ""
        if self.status_msg:
            hint_line(s, y, w, [Hint(self.status_msg, st=T.fgc(T.YELLOW)), Hint(up, ("nav", NAV_PAGE_UP)),
                                Hint(down, ("nav", NAV_PAGE_DOWN))], 1, self.hits)
            return
        m = MODE_NAME[self.mode]
        mode = f"{m} -{self.offset // 3600}h" if self.offset > 0 else m
        btop_ = self.style == BTOP
        if not (btop_ and self.panels_avail()):
            o_hint = ""
        elif self.pv.want_procs or self.pv.want_sensors:
            o_hint = "o hide procs"
        else:
            o_hint = "o procs"
        segs = [
            Hint("q quits"),
            Hint(mode),
            Hint("+", ("key", ord("+"))),
            Hint("/", join=True),
            Hint("-", ("key", ord("-")), join=True),
            Hint(" zoom", join=True),
            Hint("←", ("key", ord("h"))),
            Hint("→", ("key", ord("l")), join=True),
            Hint(" scroll", join=True),
            Hint("b classic" if btop_ else "b btop", ("key", ord("b"))),
            Hint("" if not btop_ else ("s unsync" if self.net_sync else "s sync"), ("key", ord("s"))),
            Hint(o_hint, ("key", ord("o"))),
            Hint("tab host" if len(self.hosts) > 1 else "", ("key", 9)),
            Hint("j jobs", ("key", ord("j"))),
            Hint(("p privacy", "p privacy:names", "p privacy:all")[min(privacy, 2)], ("key", ord("p"))),
            Hint(f"{self.interval_s}s"),
            Hint(up, ("nav", NAV_PAGE_UP)),
            Hint(down, ("nav", NAV_PAGE_DOWN)),
        ]
        hint_line(s, y, w, segs, len(segs) - 2, self.hits)

    def zoomed(self) -> bool:
        return self.mode != MODE_LIVE and self.z.n > 0

    # ------------------------------------------------------------ classic panels

    def panels(self, p0: PanelPainter, gh: int, heights: list[int]) -> int:
        n = 0
        for i in range(2 + MAX_GPUS + 3):
            h = self.panel(i, p0, gh)
            if h is None:
                continue
            heights[n] = h
            n += 1
        return n

    def panel(self, k: int, p0: PanelPainter, gh: int) -> int | None:
        gd = self.gpus()
        ng = len(gd)
        p = PanelPainter(p0.scr, p0.x, p0.w, p0.y, p0.dry)
        if k == 0:
            self.cpu_panel(p, gh)
        elif k <= ng:
            self.gpu_panel(p, gh, gd[k - 1], k - 1)
        elif k == ng + 1:
            self.power_panel(p, gh)
        elif k == ng + 2:
            self.net_panel(p, gh)
        elif k == ng + 3:
            if not self.disk_panel(p):
                return None
        else:
            return None
        return p.lines

    def cpu_panel(self, p: PanelPainter, gh: int) -> None:
        d = self.dir
        section(p, self.cpu_model())
        rw = right_width(p.w)
        t = d.get("t.cpu")
        temp = zfmt(t, 0) + "°C" if t is not None else ""
        cpu = last_z(self.z.cpu[:self.z.n]) if self.zoomed() else d.get("cpu")
        bar_line(p, "CPU", cpu, temp, rw, None, 4)
        if gh > 0:
            graph_rows(p, Slice(self.z.cpu[:self.z.n]) if self.zoomed() else self.h_cpu, gh, 100, None)
        cores: list[float] = []
        while len(cores) < 256:
            nm = f"c.{len(cores)}"
            v = d.get(nm)
            if v is None:
                if nm not in d.map:
                    break
                cores.append(0.0)
                continue
            cores.append(v)
        nc = len(cores)
        if nc > 0:
            ch = 1 if gh == 0 else 2 if gh <= 4 else 3
            groups: tuple[int, int] | None = None
            e = self.info.num("cores.e")
            if e is not None:
                ne = util.clamp_usize(e, nc)
                groups = (ne, nc - ne)
            if self.narrow:
                core_numbers(p, cores, groups[0] if groups is not None else None)
            else:
                core_strip(p, cores, ch, groups)
            top = 0
            hot = 0
            for i, v in enumerate(cores):
                if v > cores[top]:
                    top = i
                if v >= 90:
                    hot += 1
            detail = ""
            ce = d.get("cpu.e")
            cp = d.get("cpu.p")
            if ce is not None and cp is not None:
                detail = f"E {zfmt(ce, 0)}%  P {zfmt(cp, 0)}%  ·  "
            if hot > 0:
                line = f"{detail}max c{top} {zfmt(cores[top], 0)}%  ·  {hot} of {nc} ≥90%"
            else:
                line = f"{detail}max c{top} {zfmt(cores[top], 0)}%  ·  {nc} cores"
            p.txt(0, line, T.DIM)
            p.nl()
        mt = d.get("mem.total")
        if mt is not None:
            mu = d.get("mem.used")
            mu = mu if mu is not None else 0.0
            right = f"{human(mu * 1048576, '')}/{human(mt * 1048576, '')}"
            if d.get("mem.app") is not None and mt > 0:
                ram_stacked(p, d, mt, right, rw, self.info.get("os") == "linux")
            else:
                bar_line(p, "RAM", 100 * mu / mt if mt > 0 else None, right, rw, None, 4)
            if gh > 0:
                rh = max(1, gh // 2)
                graph_rows(p, Slice(self.z.ram[:self.z.n]) if self.zoomed() else self.h_ram, rh, 100, None)
        st = d.get("swap.total")
        if st is not None and st > 0:
            su = d.get("swap.used")
            su = su if su is not None else 0.0
            right = f"{human(su * 1048576, '')}/{human(st * 1048576, '')}"
            bar_line(p, "SWAP", 100 * su / st, right, rw, None, 4)
        pm = d.get("psi.mem")
        if pm is not None and pm >= 1:
            pio = d.get("psi.io")
            p.txt(0, f"memory pressure {zfmt(pm, 0)}% stalled  io {zfmt(pio if pio is not None else 0.0, 0)}%", T.fgc(T.YELLOW))
            p.nl()

    def gpu_panel(self, p: PanelPainter, gh: int, g: GpuDesc, gi: int) -> None:
        d = self.dir
        pre = g.prefix
        section(p, "GPU" if privacy >= 2 else g.name)
        rw = right_width(p.w)
        tkey = "t.agpu" if g.kind == AMD else pre + ".t"
        t = d.get(tkey)
        temp = zfmt(t, 0) + "°C" if t is not None else ""
        util_ = last_z(self.z.gpu[gi][:self.z.n]) if self.zoomed() else d.get(pre + ".u")
        bar_line(p, "GPU", util_, temp, rw, None, 4)
        if gh > 0:
            graph_rows(p, Slice(self.z.gpu[gi][:self.z.n]) if self.zoomed() else self.h_gpu[gi], gh, 100, None)
        mems = {NVIDIA: (("VRAM", "mem", "memt"),), AMD: (("VRAM", "vram", "vramt"), ("SHRD", "gtt", "gttt")),
                APPLE: (("GMEM", "mem", "memt"),)}[g.kind]
        for lab, uk, tk in mems:
            used = d.get(f"{pre}.{uk}")
            if used is None:
                continue
            total = d.get(f"{pre}.{tk}")
            if total is None or total <= 0:
                continue
            right = f"{human(used * 1048576, '')}/{human(total * 1048576, '')}"
            bar_line(p, lab, 100 * used / total, right, rw, None, 4)
        if g.kind == NVIDIA:
            sm = d.get(pre + ".sm")
            thr = d.get(pre + ".thr")
            if sm is not None:
                tt = util.clamp_usize(thr, 0xFFFFFFFF) if thr is not None else 0
                why = "  thermal throttle" if (tt & 0x20 or tt & 0x40) else "  power cap" if tt & 0x4 else ""
                p.txt(0, f"{zfmt(sm, 0)} MHz{why}", T.fgc(T.YELLOW) if why else T.DIM)
                p.nl()

    def power_panel(self, p: PanelPainter, gh: int) -> None:
        pw = self.power(self.dir)
        section(p, "Power")
        x = p.txt(0, "↯ ", T.fgc(T.YELLOW))
        if pw.total is not None:
            x += p.txt(x, watts_str(pw.total), T.BOLD)
            x += p.txt(x, f" total · {pw.label}", T.DIM)
        else:
            x += p.txt(x, "total n/a", T.DIM)
        extra = ""
        b = self.dir.get("batt")
        if b is not None:
            ac = self.dir.get("ac")
            extra = f"batt {zfmt(b, 0)}%{' AC' if (ac if ac is not None else 0) > 0 else ''}"
        if extra and x + 2 + ulen(extra) <= p.w:
            p.txt(p.w - ulen(extra), extra, T.DIM)
        p.nl()
        if gh > 0:
            if self.zoomed():
                z = Slice(self.z.watts[:self.z.n])
                graph_rows(p, z, max(1, gh // 2), max(z.max(p.w), 1.0), T.fgc(T.YELLOW))
            elif self.h_watts.max(p.w) > 0:
                limits = 0.0
                for pt in pw.parts:
                    limits += pt.limit if pt.limit is not None else 0.0
                graph_rows(p, self.h_watts, max(1, gh // 2), max(max(self.h_watts.max(p.w), limits), 1.0), T.fgc(T.YELLOW))
        ref = pw.total if pw.total is not None else 1.0
        lw = 4
        for pt in pw.parts:
            ref = fmax(ref, pt.w if pt.w is not None else 0.0)
            lw = max(lw, len(pt.label))
        rw = right_width(p.w)
        for pt in pw.parts:
            w = pt.w
            if w is None:
                bar_line(p, pt.label, None, "", rw, "n/a", lw)
                continue
            if pt.limit is not None:
                right = f"of {zfmt(pt.limit, 0)}W"
            elif pw.total is not None:
                right = f"{zfmt(fdiv(100 * w, ref), 0)}% of total"
            else:
                right = ""
            bar_line(p, pt.label, fdiv(100 * w, pt.limit if pt.limit is not None else ref), right, rw, watts_str(w), lw)
        price = self.info.num("price_per_kwh")
        if price is not None:
            cur = self.info.get("currency")
            cur = cur if cur is not None else "$"
            if self.zoomed():
                line = f"{MODE_NAME[self.mode]} window: {zfmt(self.z.kwh, 2)} kWh = {cur}{zfmt(self.z.kwh * price, 2)} ({cur}{zfmt(price, 2)}/kWh)"
                p.txt(0, line if len(line.encode("utf-8", "surrogateescape")) <= 128 else "", T.DIM)
                p.nl()
            elif pw.total is not None:
                line = cost_line(self, pw, price, cur)
                p.txt(0, line, T.DIM)
                p.nl()
        if pw.note:
            p.txt(0, pw.note, T.DIM)
            p.nl()

    def disk_panel(self, p: PanelPainter) -> bool:
        d = self.dir
        if not any(n.startswith("d.") or n.startswith("fs.") for n in d.names):
            return False
        section(p, "Disk")
        rw = right_width(p.w)
        lw = 4
        for name in d.names:
            if name.startswith("d.") and name.endswith(".u"):
                lw = max(lw, min(max(ulen(name) - 4, 0), 10))
        disk_i = 0
        for name in d.names:
            if not name.startswith("d.") or not name.endswith(".u") or len(name) < 4:
                continue
            dn = name[2:-2]
            r = d.get(f"d.{dn}.r")
            w = d.get(f"d.{dn}.w")
            u = d.get(name)
            right = f"▼{human((r if r is not None else 0.0) * 1024, '')} ▲{human((w if w is not None else 0.0) * 1024, '')}"
            disk_i += 1
            shown = masked(2, "disk", disk_i, dn)
            bar_line(p, ucut(shown, lw), u, right, max(rw, ulen(right)), None, lw)
        vol_i = 0
        for name in d.names:
            if not name.startswith("fs.") or not name.endswith(".size") or len(name) < 8:
                continue
            lbl = name[3:-5]
            size = d.get(name)
            if size is None:
                continue
            used = d.get(f"fs.{lbl}.used")
            if used is None:
                continue
            right = f"{human(used * 1048576, '')}/{human(size * 1048576, '')}"
            vol_i += 1
            vl = masked(2, "vol", vol_i, lbl)
            bar_line(p, ucut(vl, lw), 100 * used / size if size > 0 else None, right, max(rw, ulen(right)), None, lw)
        return True

    def net_panel(self, p: PanelPainter, gh: int) -> None:
        section(p, "Network")
        d = self.derive(self.dir)
        half = p.w // 2
        x = p.txt(0, "▼ ", T.fgc(T.CYAN))
        p.txt(x, human(d.rx if d.rx is not None else 0.0, "/s"), T.BOLD)
        x = half
        x += p.txt(x, "▲ ", T.fgc(T.MAGENTA))
        p.txt(x, human(d.tx if d.tx is not None else 0.0, "/s"), T.BOLD)
        p.nl()
        nh = max(1, gh // 2) if gh > 0 else 1
        if self.zoomed():
            zr = Slice(self.z.rx[:self.z.n])
            zt = Slice(self.z.tx[:self.z.n])
            top = max(1.0, max(zr.max(p.w), zt.max(p.w)))
            graph_rows(p, zr, nh, top, T.fgc(T.CYAN))
            graph_rows(p, zt, nh, top, T.fgc(T.MAGENTA))
        else:
            top = max(1.0, max(self.h_rx.max(p.w), self.h_tx.max(p.w)))
            graph_rows(p, self.h_rx, nh, top, T.fgc(T.CYAN))
            graph_rows(p, self.h_tx, nh, top, T.fgc(T.MAGENTA))
        line = f"peak {human(top, '/s')}"
        ts_rx: float | None = None
        ts_tx: float | None = None
        for name in self.dir.names:
            if not name.startswith("n.") or len(name) < 6:
                continue
            if self.iface_kind(name[2:-3]) != "tailscale":
                continue
            v = self.dir.get(name)
            v = v if v is not None else 0.0
            if name.endswith(".rx"):
                ts_rx = (ts_rx if ts_rx is not None else 0.0) + v * 1024
            if name.endswith(".tx"):
                ts_tx = (ts_tx if ts_tx is not None else 0.0) + v * 1024
        if ts_rx is not None or ts_tx is not None:
            l2 = f"{line}  ·  {vpn_label()} ▼{human(ts_rx if ts_rx is not None else 0.0, '/s')} ▲{human(ts_tx if ts_tx is not None else 0.0, '/s')}"
            if len(l2.encode()) <= 128:
                line = l2
        if self.zoomed():
            l3 = f"{line}  ·  {util.fmt_local(self.z.start)[5:]} → {util.fmt_local(self.z.end)[5:]} ({self.z.tier})"
            if len(l3.encode("utf-8", "surrogateescape")) <= 160:
                line = l3
        p.txt(0, line, T.DIM)
        p.nl()


def fmax(a: float, b: float) -> float:
    """Zig @max on floats: a NaN operand gives the other."""
    if a != a:
        return b
    if b != b:
        return a
    return a if a >= b else b


def cost_line(app: App, pw: Power, price: float, cur: str) -> str:
    t = pw.total if pw.total is not None else 0.0
    wall_known = pw.label == "whole Mac"
    base = app.info.num("baseline_watts")
    base = base if base is not None else 30.0
    eff = app.info.num("psu_efficiency")
    eff = eff if eff is not None else 0.9
    plug = app.dir.get("p.wall")
    wall = plug if plug is not None else t if wall_known else fdiv(t + base, eff)
    line = (f"{cur}{zfmt(wall / 1000 * price, 3)}/h · {cur}{zfmt(wall * 24 / 1000 * price, 2)}/day at "
            f"{'' if (plug is not None or wall_known) else '≈'}{zfmt(wall, 0)}W"
            f"{' wall' if plug is not None else '' if wall_known else ' wall est.'}")
    return line if len(line.encode("utf-8", "surrogateescape")) <= 128 else ""


def right_width(w: int) -> int:
    return min(max(w // 3, 6), 13)


def section(p: PanelPainter, title: str) -> None:
    x = p.txt(0, "─ ", T.DIM)
    x += p.txt(x, title, T.BOLD)
    x += p.txt(x, " ", T.PLAIN)
    if x < p.w:
        p.rep(x, 0x2500, p.w - x, T.DIM)
    p.nl()


def bar(p: PanelPainter, col: int, pct: float | None, bw: int) -> None:
    if pct is None:
        p.rep(col, 0x00B7, bw, T.DIM)
        return
    n = int(round_half_away(fclamp(pct, 0, 100) / 100 * float(bw)))
    p.rep(col, 0x2588, n, pct_color(pct))
    p.rep(col + n, 0x2591, bw - n, T.DIM)


def ram_stacked(p: PanelPainter, d: Dir, mt: float, right: str, rw: int, linux: bool) -> None:
    def g(n: str) -> float:
        v = d.get(n)
        return v if v is not None else 0.0

    app_ = g("mem.app")
    wired = g("mem.wired")
    comp_v = d.get("mem.comp")
    if comp_v is None:
        comp_v = d.get("zram.mem")
    comp = comp_v if comp_v is not None else 0.0
    free = g("mem.free")
    rest = fmax(0.0, mt - app_ - wired - comp - free)
    c = d.get("mem.cache")
    cache = fmin(c if c is not None else rest, rest)
    segs_all = [("used" if linux else "app", app_, T.fgc(T.YELLOW)), ("kernel" if linux else "wired", wired, T.fgc(T.RED)),
                ("zram" if linux else "comp", comp, T.fgc(T.MAGENTA)), ("cache", cache, T.fgc(T.CYAN))]
    segs = [sg for i, sg in enumerate(segs_all) if not (i == 2 and comp_v is None)]
    used = app_ + wired + comp
    pct = fdiv(100 * used, mt)
    value = pct3(pct)
    vw = max(4, ulen(value))
    need = 4 + 1 + 1 + vw + 1 + rw
    bw = p.w - need if p.w > need + 4 else 4
    p.txt(0, "RAM", T.BOLD)
    x = 5
    acc = 0.0
    drawn = 0
    for _n, v, st in segs:
        acc += v
        upto = int(round_half_away(fclamp(fdiv(acc, mt), 0, 1) * float(bw)))
        if upto > drawn:
            p.rep(x + drawn, 0x2588, upto - drawn, st)
            drawn = upto
    if bw > drawn:
        p.rep(x + drawn, 0x2591, bw - drawn, T.DIM)
    x += bw + 1
    x += vw - ulen(value)
    x += p.txt(x, value, pct_color(pct))
    x += 1
    rl = ulen(right)
    if rw > rl:
        x += rw - rl
    p.txt(x, right, T.PLAIN)
    p.nl()
    lx = 4
    broke = False
    for name, v, st in segs:
        t = f"{name} {human(v * 1048576, '')}"
        if lx > 5:
            lx += 1
        if lx + 1 + ulen(t) > p.w:
            broke = True
            break
        lx += p.txt(lx, "■", st)
        lx += p.txt(lx, t, T.DIM)
        lx += 1
    if not broke:
        t = f"free {human(free * 1048576, '')}"
        if lx > 5:
            lx += 1
        if lx + ulen(t) <= p.w:
            p.txt(lx, t, T.DIM)
    p.nl()


def fmin(a: float, b: float) -> float:
    if a != a:
        return b
    if b != b:
        return a
    return a if a <= b else b


def bar_line(p: PanelPainter, label: str, pct: float | None, right: str, rw: int, value_in: str | None, lw: int) -> None:
    """LABEL ████░░░ 42% right   (the bar fills the width left over)."""
    if value_in is not None:
        value = value_in
    elif pct is not None:
        value = pct3(pct)
        if len(value.encode()) > 16:
            value = ""
    else:
        value = " n/a"
    vw = max(4, ulen(value))
    need = lw + 1 + 1 + vw + 1 + rw
    bw = p.w - need if p.w > need + 4 else 4
    p.txt(0, label, T.BOLD)
    x = lw + 1
    bar(p, x, pct, bw)
    x += bw + 1
    x += vw - ulen(value)
    x += p.txt(x, value, pct_color(pct))
    x += 1
    rl = ulen(right)
    if rw > rl:
        x += rw - rl
    p.txt(x, right, T.PLAIN)
    p.nl()


def graph_rows(p: PanelPainter, src: Any, h: int, top: float, tint: int | None) -> None:
    """Multi-row block graph of the last w values, h rows tall."""
    w = p.w
    vals = values(src, w) if not p.dry else []
    r = h
    while r > 0:
        r -= 1
        if not p.dry:
            for i in range(w):
                v = vals[i]
                lv = 0
                if v is not None:
                    frac = fmax(0.0, v) / top if top > 0 else 0.0
                    lv = int(round_half_away(fmin(1.0, frac) * float(h * 8)))
                    if v > 0 and lv == 0:
                        lv = 1
                c = min(8, lv - r * 8) if lv > r * 8 else 0
                if c > 0:
                    st = tint if tint is not None else (pct_color(v) if top == 100 else T.DIM)
                    p.put(i, BLOCKS[c], st)
                elif r == 0:
                    p.put(i, 0x2581, T.DIM)
        p.nl()


def core_numbers(p: PanelPainter, cores: list[float], brk: int | None) -> None:
    x = 0
    for i, v in enumerate(cores):
        t = str(int(round_half_away(fclamp(v, 0, 100))))
        sep = brk is not None and brk == i and i > 0
        need = (1 if x > 0 else 0) + (2 if sep else 0) + len(t)
        if x > 0 and x + need > p.w:
            p.nl()
            x = 0
        if x > 0:
            x += 1
        if sep:
            p.put(x, 0x2502, T.DIM)
            x += 2
        x += p.txt(x, t, pct_color(v))
    p.nl()


def core_strip(p: PanelPainter, cores: list[float], h: int, groups: tuple[int, int] | None) -> None:
    n = len(cores)
    if n == 0:
        return
    w = p.w
    gap = 1 if 2 * n - 1 <= w else 0
    room = w - (1 if groups is not None else 0)
    cw = min(max(max((room + gap) // n - gap, 0), 1), 5)
    per_line = max(1, (w + gap) // (cw + gap))
    brk: int | None = None
    if groups is not None and gap == 1 and n * (cw + gap) + 1 <= w:
        brk = groups[0]
    start = 0
    while start < n:
        chunk = cores[start:min(n, start + per_line)]
        r = h
        while r > 0:
            r -= 1
            x = 0
            for i, v in enumerate(chunk):
                if brk is not None and start + i == brk:
                    p.put(x, 0x2502, T.DIM)
                    x += 1
                lv = int(round_half_away(fclamp(v, 0, 100) / 100 * float(h * 8)))
                if v >= 1 and lv == 0:
                    lv = 1
                c = min(8, lv - r * 8) if lv > r * 8 else 0
                if c > 0:
                    p.rep(x, BLOCKS[c], cw, pct_color(v))
                elif r == 0:
                    p.rep(x, 0x2581, cw, T.DIM)
                x += cw
                if gap == 1 and i < len(chunk) - 1:
                    x += 1
            p.nl()
        if cw >= 2:
            x = 0
            for i, v in enumerate(chunk):
                if brk is not None and start + i == brk:
                    p.put(x, 0x2502, T.DIM)
                    x += 1
                pct = int(round_half_away(fclamp(v, 0, 100)))
                if cw >= 4:
                    txt = f"{pct}%"
                else:
                    txt = str(min(pct, 100 if cw >= 3 else 99))
                pad = max(cw - len(txt), 0)
                p.txt(x + pad, txt, pct_color(v))
                x += cw
                if gap == 1 and i < len(chunk) - 1:
                    x += 1
            p.nl()
        start += per_line


# ---------------------------------------------------------------- dump and main

def parse_dump_size(spec: str) -> tuple[int, int] | None:
    """WxH for --dump (tui.zig parseDumpSize): None when malformed or over 900x1000."""
    xi = spec.find("x")
    if xi < 0:
        return None
    w = _parse_size(spec[:xi])
    h = _parse_size(spec[xi + 1:])
    if w is None or h is None or w > 900 or h > 1000:
        return None
    return w, h


def dump(app: App, spec: str, frames: int, ansi_out: bool, keys: bytes | None = None, scroll: int = 0) -> int:
    wh = parse_dump_size(spec)
    if wh is None:
        raise ValueError("BadSize")
    w, h = wh
    app.scr.resize(w, h)
    if not app.show_fleet:
        app.connect_host()
    out = util.Out()
    try:
        for _ in range(frames):
            if app.show_fleet and app.fleet is not None:
                app.fleet.gather(3000)
            until = util.mono_ns() + 2_500_000_000
            while not app.show_fleet and util.mono_ns() < until:
                if app.local is not None:
                    app.local_sample()
                    util.sleep_ms(app.interval_s * 1000)
                elif app.conn is not None:
                    if app.show_jobs:
                        app.jobs.maybe_request(app.conn)
                    try:
                        app.conn.fill(200)
                    except proto.ProtoError:
                        pass
                    app.drain_frames()
                else:
                    util.sleep_ms(50)
            if app.mode != MODE_LIVE:
                app.refresh_zoom(app.graph_width())
                if app.conn is not None:
                    t_end = util.mono_ns() + 3_000_000_000
                    while app.z.n == 0 and util.mono_ns() < t_end:
                        try:
                            app.conn.fill(200)
                        except proto.ProtoError:
                            pass
                        app.drain_frames()
            app.draw()
            # --scroll N: card rows (fleet) or page rows (host view) scrolled
            if scroll > 0:
                if app.show_fleet:
                    if app.fleet is not None:
                        app.fleet.scroll = scroll
                else:
                    app.vscroll = scroll
                app.draw()
            # --keys: keys pressed before the screenshot (o, sort keys,
            # arrows, mouse reports such as "\e[<65;10;5M" for a wheel step)
            if keys:
                i = 0
                while i < len(keys):
                    n = parse_key(keys[i:])[2]
                    app.on_keys(keys[i:i + n])
                    app.draw()
                    i += n
            # the process and sensors boxes ask once they are on screen
            if not app.show_fleet and not app.show_jobs and (app.pv.want_procs or app.pv.want_sensors):
                _dump_panels(app)
                app.draw()
            s = app.scr
            lines: list[str] = []
            for y in range(h):
                chs = s.ch[y * w:(y + 1) * w]
                text_ = "".join(map(chr, chs))
                if ansi_out:
                    sts = s.st[y * w:(y + 1) * w]
                    parts: list[str] = []
                    cur = -1
                    for c, st in zip(text_, sts):
                        if st != cur:
                            parts.append(T.sgr(st))
                            cur = st
                        parts.append(c)
                    parts.append("\x1b[0m")
                    lines.append("".join(parts))
                else:
                    lines.append(text_.rstrip(" "))
            # one line per row, as Zig: a 0-row frame is just the separator
            out.write("".join(ln + "\n" for ln in lines) + "----\n")
    finally:
        out.flush()
    return 0


def _dump_panels(app: App) -> None:
    from . import panels
    pv = app.pv
    if app.local is not None:
        app.local_panels()
        if pv.want_procs:
            util.sleep_ms(1000)  # a second scan: rates
            app.local_panels()
        return
    cn = app.conn
    if cn is None:
        return
    pv.maybe_request(cn, app.info, app.interval_s)
    t_end = util.mono_ns() + 4_000_000_000
    while util.mono_ns() < t_end and (
            (pv.want_procs and panels.supports_procs(app.info) and (not pv.have_procs or pv.hdr.window == 0))
            or (pv.want_sensors and panels.supports_sensors(app.info) and not pv.have_sensors)):
        try:
            alive = cn.fill(200)
        except proto.ProtoError:
            alive = True  # timeout: keep waiting
        if not alive:
            break
        app.drain_frames()
        pv.maybe_request(cn, app.info, app.interval_s)  # rates: a second answer


def _parse_size(s: str) -> int | None:
    t = s[1:] if s[:1] == "+" else s
    if not t or not t.isascii() or not all(c.isdigit() or c == "_" for c in t) or t[0] == "_" or t[-1] == "_" or "__" in t:
        return None
    return int(t.replace("_", ""))


def main(cfg: Any, host_arg: str | None, opts: Options) -> int:
    global privacy
    T.color_mode = T.TRUECOLOR if opts.dump_ansi else T.detect_color_mode()
    privacy = opts.privacy
    app = App(cfg)
    app.style = CLASSIC if cfg.style == "classic" else BTOP
    app.t.mouse = cfg.mouse and not opts.no_mouse
    app.mem_split = cfg.mem_graphs == "split"
    app.cache_ttl = cfg.cache_ttl
    btheme.load(cfg.btop_theme)
    app.net_sync = btheme.opts.net_sync
    if opts.style_override is not None:
        app.style = CLASSIC if opts.style_override == "classic" else BTOP
    from ..config import Host
    app.hosts.append(Host("local", cfg.socket))
    self_name: str | None = None
    for h in cfg.hosts:
        if util.is_local_addr(h.addr):
            self_name = h.name
            continue
        app.hosts.append(h)
    if host_arg is not None:
        found = self_name is not None and self_name == host_arg
        for i, x in enumerate(app.hosts):
            if x.name == host_arg:
                app.host_i = i
                found = True
        if not found:
            app.hosts.append(Host(host_arg, host_arg))
            app.host_i = len(app.hosts) - 1
    if opts.fleet_start:
        app.toggle_fleet()
    try:
        if opts.dump_spec is not None:
            if opts.dump_zoom > 0:
                app.mode = opts.dump_zoom if opts.dump_zoom <= 4 else MODE_MO1
            if opts.dump_jobs:
                app.show_jobs = True
            try:
                keys = os.fsencode(opts.dump_keys) if opts.dump_keys is not None else None
                return dump(app, opts.dump_spec, 1, opts.dump_ansi, keys, opts.dump_scroll or 0)
            except ValueError as e:
                util.eprint(f"vitals: {e}\n")
                return 1
        t0 = util.mono_ns()
        app.run()
        if os.environ.get("VITALS_STATS") is not None:
            cpu_us = util.process_cpu_us()
            wall_s = (util.mono_ns() - t0) / 1e9
            rss_kib = util.process_max_rss_kib()
            util.eprint(f"tui: {zfmt(wall_s, 1)}s wall, {cpu_us // 1000} ms CPU ({zfmt(cpu_us / 1e4 / wall_s, 3)}% of a core), "
                        f"max RSS {rss_kib} KiB, {app.frames} frames, {app.bytes_out} bytes out\n")
        return 0
    finally:
        app.stop_local()
        if app.conn is not None:
            app.conn.close()
        if app.fleet is not None:
            app.fleet.close()
