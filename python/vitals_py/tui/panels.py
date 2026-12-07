"""The btop view's process and sensors boxes (panels.zig): request state
(answers from the daemon's `p` / `n` requests, or the local collector), key
handling and drawing. Requests are sent only while a box is on screen and
only to daemons that advertise them (`procs=` / `sensors=1` info keys), so
older daemons never see an unknown request."""
from __future__ import annotations

import struct
from typing import TYPE_CHECKING, Any

from .. import procs, sensors, util
from ..util import zfmt
from . import btop
from .btop import Rect, Reg
from .term import ucut, ulen

if TYPE_CHECKING:
    from .app import App, Info

MAX_ROWS = 500
MAX_SENSORS = 1024

# Hotkeys of the sort keys, in procs key order.
SORT_KEYS = "cmdne"


class State:
    def __init__(self) -> None:
        self.key = procs.CPU
        self.scroll = 0
        self.hdr = procs.Header()
        self.rows: list[procs.Row] = []
        self.have_procs = False
        self.ents: list[sensors.Entry] = []
        self.have_sensors = False
        self.p_req_ns = 0
        self.s_req_ns = 0
        # set while drawing: the boxes are on screen (requests are made only then)
        self.want_procs = False
        self.want_sensors = False
        # process rows that fit in the box (scroll paging, request size)
        self.visible = 20

    def reset(self) -> None:
        """Another host: nothing of the previous one stays."""
        self.rows = []
        self.ents = []
        self.have_procs = False
        self.have_sensors = False
        self.p_req_ns = 0
        self.s_req_ns = 0
        self.scroll = 0
        self.hdr = procs.Header()

    def on_procs(self, payload: bytes | str) -> None:
        text = payload if isinstance(payload, str) else payload.decode("utf-8", "surrogateescape")
        self.hdr, self.rows = procs.parse(text, MAX_ROWS)
        self.have_procs = True

    def on_sensors(self, payload: bytes | str) -> None:
        text = payload if isinstance(payload, str) else payload.decode("utf-8", "surrogateescape")
        self.ents = sensors.parse(text, MAX_SENSORS)
        self.have_sensors = True

    def want_rows(self) -> int:
        return min(MAX_ROWS, max(40, self.scroll + self.visible + 20))

    def maybe_request(self, cn: Any, info: Info, interval_s: int) -> None:
        """Ask the daemon for what the visible boxes show: processes every
        sampling interval, at least 2 s and at least the daemon's scan
        interval (`interval=` in the P header: 4 s on hosts with many
        processes), sensors every 5 s. Old daemons (no info key) are never
        asked."""
        now = util.mono_ns()
        # the first answer after a pause has no rates (window=0): ask again in
        # 1 s (the daemon rescans at most every `interval` s, so asking faster
        # gains nothing)
        iv = self.hdr.interval
        scan_s = int(iv) if 1 <= iv <= 60 else 0
        every = 1_000_000_000 if (self.have_procs and self.hdr.window == 0) else max(interval_s, 2, scan_s) * 1_000_000_000
        if self.want_procs and supports_procs(info) and (self.p_req_ns == 0 or now - self.p_req_ns >= every):
            self.p_req_ns = now
            try:
                cn.send(struct.pack("<IBBH", 4, ord("p"), self.key, self.want_rows()))
            except OSError:
                pass
        if self.want_sensors and supports_sensors(info) and (self.s_req_ns == 0 or now - self.s_req_ns >= 5_000_000_000):
            self.s_req_ns = now
            try:
                cn.send(struct.pack("<IB", 1, ord("n")))
            except OSError:
                pass

    def local_refresh(self, sc: procs.Scanner, pw: procs.PowerMean, col: Any, sample: Any,
                      cpu_w: float | None) -> None:
        """Standalone TUI: the same answers from an in-process scanner and collector."""
        if self.want_procs:
            if self.key == procs.NET:
                sc.want_net(util.mono_ns())
            # every refresh on small hosts (as before); at the long period on
            # hosts with many processes, re-sorting the last scan in between
            # when the key or the scroll position changed
            now0 = util.mono_ns()
            scan = sc.period_ns <= procs.PERIOD_SMALL_NS or sc.window_s == 0 or sc.due(now0, 100_000_000)
            if scan:
                sc.scan(now0, pw.take(cpu_w))
            if scan or self.p_req_ns == 0:
                self.p_req_ns = now0
                b = bytearray()
                sc.write(b, self.key, self.want_rows())
                self.on_procs(bytes(b))
        now = util.mono_ns()
        if self.want_sensors and (self.s_req_ns == 0 or now - self.s_req_ns >= 5_000_000_000):
            self.s_req_ns = now
            b = bytearray(b"t=0\n\n")
            try:
                col.sensor_list(b, sample)
            except OSError:
                return
            self.on_sensors(bytes(b))

    def on_key(self, k: int, info: Info) -> bool:
        """A key for the boxes; true when handled. Sort keys the host does not
        offer do nothing (they are not shown either)."""
        i = SORT_KEYS.find(chr(k)) if k < 128 else -1
        if i < 0:
            return False
        if not has_key(info, i):
            return False
        self.key = i
        self.scroll = 0
        self.p_req_ns = 0
        return True

    def scroll_by(self, n: int) -> None:
        """Scroll the process list by `n` rows (negative: up)."""
        mx = self.max_scroll()
        self.scroll = min(max(self.scroll + n, 0), mx)
        self.p_req_ns = 0

    def max_scroll(self) -> int:
        total = max(max(self.hdr.procs - self.hdr.unreadable, 0), len(self.rows))
        return max(min(total, MAX_ROWS) - self.visible, 0)


def supports_procs(info: Info) -> bool:
    v = info.get("procs")
    return v is not None and len(v) > 0


def supports_sensors(info: Info) -> bool:
    return info.get("sensors") is not None


def has_key(info: Info, k: int) -> bool:
    v = info.get("procs")
    return procs.key_name(k) in (v if v is not None else "").split(",")


# ---------------------------------------------------------------- drawing

def _rate(v: float | None) -> str:
    """A byte rate for a column headed "/s": "1.2M", "0"."""
    from .app import human
    if v is None:
        return "-"
    if v < 0.5:
        return "0"
    return human(v, "", 24)


def args_tail(name: str, args: str) -> str:
    """The command line without what the name already says: arguments after
    argv[0] when argv[0] is the program itself, else argv[0]'s base name and
    the arguments."""
    # a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
    if args and args[0] == "/" and name:
        pos = 0
        while True:
            at = args.find(name, pos)
            if at < 0:
                break
            end = at + len(name)
            if at > 0 and args[at - 1] == "/" and (end == len(args) or args[end] == " "):
                if " " not in args[:at] or ".app/" in args[:at]:
                    return args[end:].lstrip(" ")
            pos = at + 1
    sp = args.find(" ")
    if sp < 0:
        sp = len(args)
    argv0 = args[:sp]
    sl = argv0.rfind("/")
    if sl < 0:
        return args
    base = argv0[sl + 1:]
    rest = args[sp:].lstrip(" ")
    # macOS truncates p_comm to 16 bytes
    nb = len(name.encode("utf-8", "surrogateescape"))
    if base == name or (nb >= 15 and base.startswith(name)):
        return rest
    return args[len(argv0) - len(base):]


PID, NAME, USER, CPU, MEM, DISK, NET, ENERGY = range(8)


def _is_sort_col(c: int, k: int) -> bool:
    return (k == procs.CPU and c == CPU) or (k == procs.MEM and c == MEM) or (k == procs.DISK and c == DISK) or \
        (k == procs.NET and c == NET) or (k == procs.ENERGY and c == ENERGY)


def proc_box(app: App, r: Rect) -> None:
    """The process box: a header row and one row per process, sorted by the
    chosen key; the sort keys the host offers are tags in the top border, the
    scroll position in the bottom one."""
    from . import app as A
    s = app.scr
    pv = app.pv
    pv.want_procs = True
    # the wheel over the box scrolls the list
    app.procs_on_screen = app.hits.add(r.x, r.y, r.w, r.h, ("procs",))
    col = btop.TH().proc_box
    inr = btop.box(s, r, col, "", "proc")
    # sort keys, right-aligned in the top border: "c cpu" with the hotkey
    # lit; narrower: "c▼ m d"; narrower still: only the active key. The
    # title ("proc", 8 columns with its corner) is never overwritten.
    full_w = 0
    short_w = 0
    for i in range(len(SORT_KEYS)):
        if not has_key(app.info, i):
            continue
        act = 1 if pv.key == i else 0
        full_w += 2 + 2 + len(procs.KEY_NAMES[i]) + act
        short_w += 2 + 1 + act
    title_w = 9
    mode = 2 if full_w + title_w <= r.w else (1 if short_w + title_w <= r.w else 0)
    end = max(r.w - 1, 0)
    i = len(SORT_KEYS)
    while i > 0:
        i -= 1
        if not has_key(app.info, i):
            continue
        active = pv.key == i
        if mode == 0 and not active:
            continue
        if mode == 2:
            t1 = " " + procs.KEY_NAMES[i] + ("▼" if active else "")
        else:
            t1 = "▼" if active else ""
        segs = [(SORT_KEYS[i], btop.hi_st()), (t1, btop.title_st() if active else btop.inactive())]
        if end < title_w + btop.tag_width(segs):
            break
        w = btop.tag_r(s, r, end, 0, col, segs, False)
        if w == 0:
            break
        # a click on the tag sorts as its key does
        app.hits.add(r.x + end - w, r.y, w, 1, ("key", ord(SORT_KEYS[i])))
        end -= w
    if inr.r.w < 14 or inr.r.h < 2:
        return
    if not pv.have_procs:
        lm = app.loading_msg()
        m = lm if lm is not None else "loading…"
        inr.text(max(inr.r.w - ulen(m), 0) // 2, inr.r.h // 2, ucut(m, inr.r.w), btop.PLAIN)
        return
    W = inr.r.w
    H = inr.r.h
    pv.visible = H - 1
    if pv.scroll > pv.max_scroll():
        pv.scroll = pv.max_scroll()
    hdr = pv.hdr
    rows = pv.rows
    nrows = len(rows)
    # command lines come only over the Unix socket (proc_args = "local")
    any_args = any(row.args for row in rows)
    net_data = any(row.rx is not None or row.tx is not None for row in rows)
    # columns (right to left priority: what is dropped first when narrow)
    want = (
        (PID, 8, True),  # Linux pids reach 7 digits
        (USER, 9, A.privacy == 0 and W >= 66),
        (CPU, 6, True),
        (MEM, 7, True),
        (DISK, 8, hdr.keys[procs.DISK]),
        (NET, 8, hdr.keys[procs.NET] and (net_data or pv.key == procs.NET)),
        (ENERGY, 7, hdr.keys[procs.ENERGY]),
    )
    on = [wc[2] for wc in want]
    name_min = 14
    drop_order = (USER, NET, DISK, ENERGY, PID, MEM)
    while True:
        used = sum(wc[1] for k, wc in enumerate(want) if on[k])
        if used + name_min <= W:
            break
        dropped = False
        for dc in drop_order:
            for k, wc in enumerate(want):
                if wc[0] == dc and on[k] and not _is_sort_col(dc, pv.key):
                    on[k] = False
                    dropped = True
                    break
            if dropped:
                break
        if not dropped:
            break
    fixed = sum(wc[1] for k, wc in enumerate(want) if on[k])
    name_w = max(W - fixed, 0)
    # header row, laid out as the rows are: without the pid column the name
    # comes first
    x = 0
    hs = btop.title_st()
    prog = "Program  Command" if (A.privacy == 0 and any_args and name_w >= 18) else "Program"
    if not on[0]:
        inr.text(0, 0, prog, hs)
        x = name_w
    for k, (c, cw, _o) in enumerate(want):
        if not on[k]:
            continue
        if c == PID:
            inr.text_r(x + cw - 1, 0, "Pid", hs)
            x += cw
            inr.text(x, 0, prog, hs)
            x += name_w
            continue
        if c == USER:
            label = "User"
        elif c == CPU:
            label = "Cpu%"
        elif c == MEM:
            label = "Mem"
        elif c == DISK:
            label = "Disk/s"
        elif c == NET:
            label = "Net/s"
        else:
            label = "W est" if hdr.energy_est else "Watts"
        if c == USER:
            inr.text(x, 0, label, hs)
        else:
            inr.text_r(x + cw, 0, label, btop.hi_st() if _is_sort_col(c, pv.key) else hs)
        x += cw
    # rows
    y = 1
    ri = pv.scroll
    gt = btop.gtext()
    while y < H and ri < nrows:
        row = rows[ri]
        x = 0
        if not on[0]:
            _proc_name(inr, 0, y, name_w, row, ri)
            x = name_w
        for k, (c, cw, _o) in enumerate(want):
            if not on[k]:
                continue
            if c == PID:
                inr.text_r(x + cw - 1, y, str(row.pid), gt)
                x += cw
                _proc_name(inr, x, y, name_w, row, ri)
                x += name_w
                continue
            if c == USER:
                inr.text(x, y, ucut(row.user, cw - 1), btop.inactive())
            elif c == CPU:
                v = row.cpu
                t = "-" if v is None else (zfmt(v, 0) if v >= 100 else zfmt(v, 1))
                inr.text_r(x + cw, y, t, btop.pct_style(None if v is None else min(v, 100)))
            elif c == MEM:
                inr.text_r(x + cw, y, "-" if row.mem is None else A.human(row.mem, "", 24), btop.PLAIN)
            elif c == DISK:
                t = "-" if (row.rd is None and row.wr is None) else _rate((row.rd or 0) + (row.wr or 0))
                inr.text_r(x + cw, y, t, btop.PLAIN)
            elif c == NET:
                t = "-" if (row.rx is None and row.tx is None) else _rate((row.rx or 0) + (row.tx or 0))
                inr.text_r(x + cw, y, t, btop.PLAIN)
            elif c == ENERGY:
                v = row.watts
                t = "-" if v is None else (zfmt(v, 1) if v >= 10 else zfmt(v, 2))
                inr.text_r(x + cw, y, t, btop.PLAIN)
            x += cw
        y += 1
        ri += 1
    if nrows == 0:
        inr.text(0, 1, "no readable processes", btop.inactive())
    # bottom border: position and what was not readable
    if not btop.bare and r.h >= 3:
        total = max(max(hdr.procs - hdr.unreadable, 0), nrows)
        first = min(pv.scroll + 1, nrows)
        last = min(pv.scroll + H - 1, nrows)
        scrollable = total > H - 1
        pos = f"↑↓ {first}-{last}/{total}" if scrollable else f"{total} processes"
        w1 = btop.tag(s, r, 2, r.h - 1, col, [(pos, gt)], True)
        if hdr.unreadable > 0:
            t = f"{hdr.unreadable} other users' not readable"
            if 2 + w1 + ulen(t) + 6 <= r.w:
                btop.tag_r(s, r, max(r.w - 1, 0), r.h - 1, col, [(t, btop.inactive())], True)


def _proc_name(inr: Reg, x: int, y: int, w: int, row: procs.Row, i: int) -> None:
    """Program name, then (privacy off, room left) its command line dimmed.
    Privacy 1 hides command lines and users, 2 also program names."""
    from . import app as A
    if w < 2:
        return
    if A.privacy >= 2:
        name = f"process {i + 1}"
    else:
        name = row.name if row.name else "?"
    nw = min(ulen(name), w - 1)
    inr.text(x, y, ucut(name, nw), btop.PLAIN)
    if A.privacy > 0 or not row.args:
        return
    room = max(w - (nw + 2), 0)
    if room < 6:
        return
    tail = args_tail(row.name, row.args)
    if tail:
        inr.text(x + nw + 1, y, ucut(tail, room), btop.inactive())


# ---------------------------------------------------------------- sensors

def unit_text(e: sensors.Entry) -> str:
    v = e.value
    if v is None:
        return e.text if e.text else "-"
    u = e.unit
    if u == "C":
        return zfmt(v, 0) + "°C"
    if u == "rpm":
        return zfmt(v, 0) + "rpm"
    if u == "V":
        return zfmt(v, 2) + "V"
    if u == "A":
        return zfmt(v, 2) + "A"
    if u == "W":
        return (zfmt(v, 2) if abs(v) < 10 else zfmt(v, 1)) + "W"
    if u == "%":
        return zfmt(v, 0) + "%"
    if u == "min":
        m = int(max(v, 0))
        return "%dh%02dm" % (m // 60, m % 60)
    if u == "mAh":
        return zfmt(v, 0) + "mAh"
    if u == "Wh":
        return zfmt(v, 1) + "Wh"
    return zfmt(v, 0)


def _value_style(e: sensors.Entry) -> int:
    v = e.value
    if v is None:
        return btop.inactive()
    if e.unit == "C":
        return btop.temp_style(v)
    if e.max is not None and e.max > 0:
        return btop.pct_style(100 * v / e.max)
    return btop.PLAIN


def _val_or(v: float | None, d: float) -> float:
    return d if v is None else v


class _Span:
    __slots__ = ("name", "first", "n", "shown", "max", "temps")

    def __init__(self, name: str, first: int) -> None:
        self.name = name
        self.first = first
        self.n = 0
        self.shown = 0
        self.max: float | None = None
        self.temps = False


def sensors_box(app: App, r: Rect) -> None:
    """The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
    board, power, other, voltage, current) flowing down columns. When not
    every reading fits, each group shows its hottest (largest) readings and
    how many more it has."""
    from . import app as A
    s = app.scr
    pv = app.pv
    pv.want_sensors = True
    col = btop.TH().cpu_box
    inr = btop.box(s, r, col, "", "sensors")
    if inr.r.w < 12 or inr.r.h < 1:
        return
    if not pv.have_sensors:
        lm = app.loading_msg()
        m = lm if lm is not None else "loading…"
        inr.text(max(inr.r.w - ulen(m), 0) // 2, inr.r.h // 2, ucut(m, inr.r.w), btop.PLAIN)
        return
    ents = pv.ents
    if not ents:
        inr.text(0, 0, "no sensors readable on this host", btop.inactive())
        return
    ng = len(sensors.GROUPS)

    def okey(a: int) -> tuple[int, str, int]:
        gn = ents[a].group
        rk = sensors.group_rank(gn)
        return (rk, gn if rk == ng else "", a)

    idx = sorted(range(len(ents)), key=okey)
    spans: list[_Span] = []
    for i, e in enumerate(idx):
        gname = ents[e].group
        if not spans or spans[-1].name != gname:
            if len(spans) == 32:
                break
            spans.append(_Span(gname, i))
        sp = spans[-1]
        sp.n += 1
        v = ents[e].value
        if v is not None and ents[e].unit == "C":
            sp.temps = True
            sp.max = v if sp.max is None else max(sp.max, v)
    cw_min = 24
    W = inr.r.w
    H = inr.r.h
    ncols = max(1, min(W // cw_min, 6))
    cw = W // ncols
    budget = ncols * H
    ns = len(spans)
    tst = btop.title_st()
    ina = btop.inactive()
    # too little room for a header and a reading per group: one summary line
    # per group (its hottest or largest reading)
    if budget < 2 * ns:
        for gi, sp in enumerate(spans):
            cx = gi // H
            if cx >= ncols:
                break
            g = inr.sub(cx * cw, 0, cw - 1, H)
            y = gi % H
            best: int | None = None
            for e in idx[sp.first:sp.first + sp.n]:
                v = ents[e].value
                if v is None:
                    continue
                if sp.temps and ents[e].unit != "C":
                    continue
                bv = ents[best].value if best is not None else None
                if best is None or (bv is not None and v > bv):
                    best = e
            g.text(0, y, sp.name, tst)
            cnt = f" {sp.n}"
            if ulen(sp.name) + ulen(cnt) + 10 <= g.r.w:
                g.text(ulen(sp.name), y, cnt, ina)
            if best is not None:
                g.text_r(g.r.w, y, unit_text(ents[best]), _value_style(ents[best]))
        return
    # one header line per group, then entries round-robin across groups
    left = max(budget - ns, 0)
    progress = True
    while left > 0 and progress:
        progress = False
        for sp in spans:
            if left == 0:
                break
            if sp.shown < sp.n:
                sp.shown += 1
                left -= 1
                progress = True
    # a group whose header alone would end a column moves to the next one
    cx = 0
    cy = 0
    for sp in spans:
        if cx >= ncols:
            break
        if cy + 1 >= H and sp.shown > 0 and cy > 0:
            cx += 1
            cy = 0
            if cx >= ncols:
                break
        g = inr.sub(cx * cw, 0, cw - 1, H)
        # header: name, and "+N" / max temperature when entries are hidden
        g.text(0, cy, sp.name, tst)
        if sp.shown < sp.n:
            if sp.temps and sp.max is not None:
                more = f"+{sp.n - sp.shown} max {zfmt(sp.max, 0)}°C"
            else:
                more = f"+{sp.n - sp.shown}"
            if ulen(sp.name) + 1 + ulen(more) <= g.r.w:
                g.text_r(g.r.w, cy, more, ina)
        cy += 1
        # the shown entries: all in order, or the largest values first
        pick = idx[sp.first:sp.first + sp.n]
        if sp.shown < sp.n:
            pick = sorted(pick, key=lambda a: -_val_or(ents[a].value, -1e9))
        shown = 0
        for k, e in enumerate(pick):
            if shown == sp.shown:
                break
            if cy >= H:
                cx += 1
                cy = 0
                if cx >= ncols:
                    break
            gg = inr.sub(cx * cw, 0, cw - 1, H)
            ent = ents[e]
            val = unit_text(ent)
            label = util.fmt_cut(f"{sp.name} {k + 1}", 32) if A.privacy >= 2 else ent.label
            room = max(gg.r.w - (ulen(val) + 1), 0)
            gg.text(0, cy, ucut(label, room), btop.PLAIN)
            gg.text_r(gg.r.w, cy, val, _value_style(ent))
            cy += 1
            shown += 1
