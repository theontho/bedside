"""Fleet view (fleet.zig): every host in the hosts table at once, one
btop-style box each. The view keeps its own connections (one per host, opened
while it is shown) with the same reconnect backoff as the main view, and a
short in-memory history per host from live frames."""
from __future__ import annotations

import errno
import select
import socket
import struct
import threading
from typing import Any

from .. import proto, util
from ..codec import MISSING, Corrupt, Reader
from ..util import round_half_away, zfmt
from . import btheme, graph
from . import term as T
from .btop import Rect, Reg, _fit, frame_fast, tag_width
from .graph import fclamp, fdiv
from .term import Screen, ucut, ulen

# Hosts the fleet view connects to and shows (more are counted in the
# footer); the view scrolls when they do not fit.
MAX_HOSTS = 256
MAX_GPU_ROWS = 2
MAX_ADDRS = 8
IDLE, CONNECTING, LIVE, DOWN = range(4)
PREFILL_SAMPLES = 300
PREFILL_NAMES = ("cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu",
                 "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg")


class Resolve:
    """A name lookup on its own thread, so slow DNS never freezes the UI. The
    fleet drops a lookup it no longer wants; the thread's answer is then
    simply never read."""

    def __init__(self, host: str, port: str) -> None:
        self.done = threading.Event()
        self.addrs: list[tuple[int, Any]] = []
        self.host = host
        self.port = port
        try:
            th = threading.Thread(target=self._run, name="vitals-resolve", daemon=True)
            th.start()
        except RuntimeError:
            # no thread: resolve here (blocking, as before)
            self._run()

    def _run(self) -> None:
        try:
            res = socket.getaddrinfo(self.host, self.port, type=socket.SOCK_STREAM)
        except (OSError, UnicodeError, ValueError):
            res = []
        self.addrs = [(fam, sa) for fam, _ty, _pr, _cn, sa in res[:MAX_ADDRS]]
        self.done.set()


class Host:
    def __init__(self, name: str, addr: str, idx: int) -> None:
        from .app import Dir, Hist, Info
        self.name = name
        self.addr = addr
        self.idx = idx
        self.conn: proto.Conn | None = None
        # name lookup in progress (TCP hosts)
        self.res: Resolve | None = None
        # its addresses, tried in order until one connects
        self.addrs: list[tuple[int, Any]] = []
        self.addr_i = 0
        # non-blocking connect in progress
        self.pend: socket.socket | None = None
        self.pend_until_ns = 0
        self.state = IDLE
        self.dir = Dir()
        self.info = Info()
        self.have = False
        # a live frame arrived on the current connection (until then a
        # reconnected host is not "live", whatever it showed before)
        self.live_seen = False
        self.last_t = 0
        self.last_frame_ns = 0
        self.reconnect_at_ns = 0
        self.backoff_ms = 0
        self.interval_s = 1
        self.dup = False
        self.prefilled = False
        self.filled = False
        self.h_cpu = Hist()
        self.h_gpu = [Hist() for _ in range(MAX_GPU_ROWS)]
        self.h_ram = Hist()
        self.h_watts = Hist()
        # busiest process (daemons with `procs=` in their info), every 5 s
        self.top_name = ""
        self.top_cpu: float | None = None
        self.top_req_ns = 0

    def label(self) -> str:
        from .app import masked
        h = self.info.get("host")
        return masked(1, "host ", self.idx + 1, h if h is not None else self.name)


class Fleet:
    def __init__(self, hosts: list[Any]) -> None:
        self.hosts = [Host(h.name, h.addr, i) for i, h in enumerate(hosts[:MAX_HOSTS])]
        self.fd_host: list[int] = []
        self.open_ = False
        # hosts in the table beyond MAX_HOSTS (named in the footer)
        self.extra = max(len(hosts) - MAX_HOSTS, 0)
        # first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End)
        self.scroll = 0
        # the grid of the last frame (scroll limits, drag step)
        self.grid = Grid()

    def open(self) -> None:
        self.open_ = True
        for h in self.hosts:
            h.backoff_ms = 0
            h.reconnect_at_ns = 0
            if h.conn is None and h.pend is None and not h.dup:
                self.start_connect(h)

    def close(self) -> None:
        self.open_ = False
        for h in self.hosts:
            if h.conn is not None:
                h.conn.close()
            h.conn = None
            if h.pend is not None:
                h.pend.close()
            h.pend = None
            h.res = None
            h.reconnect_at_ns = 0
            h.state = IDLE

    # ------------------------------------------------------------ connections

    def start_connect(self, h: Host) -> None:
        h.state = CONNECTING
        addr = h.addr
        path = addr[5:] if addr.startswith("unix:") else addr
        if path and path[0] in "/.":
            try:
                sock = proto.connect(addr)
            except proto.ProtoError:
                self.failed(h)
                return
            self.established(h, sock)
            return
        host = addr
        port = str(proto.PORT_DEFAULT)
        colon = addr.rfind(":")
        if colon >= 0:
            host = addr[:colon]
            port = addr[colon + 1:]
        host = host.strip("[]")
        if len(host.encode("utf-8", "surrogateescape")) >= 256 or len(port.encode("utf-8", "surrogateescape")) >= 16 \
                or "\0" in host or "\0" in port:
            self.failed(h)
            return
        # resolved again on every attempt (addresses change); the answer is
        # picked up by tick()
        h.res = Resolve(host, port)
        h.pend_until_ns = util.mono_ns() + 10_000_000_000
        self.take_resolve(h)

    def take_resolve(self, h: Host) -> None:
        """A finished lookup: connect to its first address."""
        r = h.res
        if r is None or not r.done.is_set():
            return
        h.res = None
        h.addrs = r.addrs
        h.addr_i = 0
        self.connect_next(h)

    def connect_next(self, h: Host) -> None:
        """Non-blocking connect to the next address of the lookup; every
        address failed: down (retried with backoff)."""
        while h.addr_i < len(h.addrs):
            fam, sa = h.addrs[h.addr_i]
            try:
                sock = socket.socket(fam, socket.SOCK_STREAM, 0)
            except OSError:
                h.addr_i += 1
                continue
            sock.setblocking(False)
            try:
                err = sock.connect_ex(sa)
            except OSError:
                err = errno.ECONNREFUSED
            if err == 0:
                sock.setblocking(True)
                self.established(h, sock)
                return
            if err != errno.EINPROGRESS:
                sock.close()
                h.addr_i += 1
                continue
            h.pend = sock
            h.pend_until_ns = util.mono_ns() + 3_000_000_000
            return
        self.failed(h)

    def pend_failed(self, h: Host) -> None:
        """The pending connect failed or timed out: the next address, if any."""
        if h.pend is not None:
            h.pend.close()
        h.pend = None
        h.addr_i += 1
        self.connect_next(h)

    def established(self, h: Host, sock: socket.socket) -> None:
        h.conn = proto.Conn(sock)
        b = bytearray()
        proto.end(b, proto.begin(b, ord("i")))
        proto.end(b, proto.begin(b, ord("s")))
        try:
            h.conn.send(b)
        except OSError:
            self.lost(h)
            return
        h.state = LIVE
        h.live_seen = False
        h.prefilled = False
        h.filled = False
        h.backoff_ms = 0
        h.reconnect_at_ns = 0
        h.last_frame_ns = util.mono_ns()

    @staticmethod
    def schedule(h: Host) -> None:
        h.backoff_ms = 1000 if h.backoff_ms == 0 else min(h.backoff_ms * 2, 10_000)
        h.reconnect_at_ns = util.mono_ns() + h.backoff_ms * 1_000_000
        h.state = DOWN

    def failed(self, h: Host) -> None:
        if h.pend is not None:
            h.pend.close()
        h.pend = None
        h.res = None
        self.schedule(h)

    def lost(self, h: Host) -> None:
        if h.conn is not None:
            h.conn.close()
        h.conn = None
        self.schedule(h)

    def fds(self) -> list[tuple[int, int]]:
        out: list[tuple[int, int]] = []
        self.fd_host = []
        if not self.open_:
            return out
        for i, h in enumerate(self.hosts):
            if h.conn is not None:
                out.append((h.conn.fd, select.POLLIN))
            elif h.pend is not None:
                out.append((h.pend.fileno(), select.POLLOUT))
            else:
                continue
            self.fd_host.append(i)
        return out

    def handle(self, pfds: list[tuple[int, int]]) -> bool:
        changed = False
        for k, (fd, rev) in enumerate(pfds[:len(self.fd_host)]):
            if rev == 0:
                continue
            h = self.hosts[self.fd_host[k]]
            changed = True
            if h.pend is not None and fd == h.pend.fileno():
                err = h.pend.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR)
                if err != 0 or rev & (select.POLLERR | select.POLLHUP | select.POLLNVAL):
                    self.pend_failed(h)
                    continue
                sock = h.pend
                h.pend = None
                sock.setblocking(True)
                self.established(h, sock)
                continue
            if h.conn is not None:
                try:
                    alive = h.conn.fill(0)
                except proto.ProtoError:
                    continue
                if not alive:
                    self.lost(h)
                    continue
                h.last_frame_ns = util.mono_ns()
                self.drain(h)
        return changed

    def tick(self) -> bool:
        if not self.open_:
            return False
        now = util.mono_ns()
        changed = False
        for h in self.hosts:
            if h.dup:
                continue
            if h.res is not None:
                self.take_resolve(h)
                if h.res is None:
                    changed = True
                elif now >= h.pend_until_ns:
                    self.failed(h)  # a lookup that does not finish
                    changed = True
            if h.pend is not None and now >= h.pend_until_ns:
                self.pend_failed(h)
                changed = True
            if h.conn is not None and h.have and h.info.get("procs") and now - h.top_req_ns >= 5_000_000_000:
                h.top_req_ns = now
                try:
                    h.conn.send(b"\x04\x00\x00\x00p\x00\x01\x00")  # cpu, n = 1
                except OSError:
                    pass
            if h.conn is not None:
                quiet = max(3 * h.interval_s * 1_000_000_000, 10_000_000_000)
                if now - h.last_frame_ns > quiet:
                    self.lost(h)
                    changed = True
            if h.conn is None and h.pend is None and h.res is None and h.reconnect_at_ns != 0 and now >= h.reconnect_at_ns:
                h.reconnect_at_ns = 0
                self.start_connect(h)
                changed = True
        return changed

    def timeout_ms(self) -> int:
        if not self.open_:
            return 1000
        now = util.mono_ns()
        t = 1000 * 1_000_000
        for h in self.hosts:
            if h.reconnect_at_ns != 0:
                t = min(t, max(h.reconnect_at_ns - now, 0))
            if h.pend is not None:
                t = min(t, max(h.pend_until_ns - now, 0))
            # a lookup is checked for its answer every 50 ms
            if h.res is not None:
                t = min(t, 50_000_000)
        return t // 1_000_000 + 1

    def gather(self, ms: int) -> None:
        until = util.mono_ns() + ms * 1_000_000
        while util.mono_ns() < until:
            done = True
            resolving = False
            for h in self.hosts:
                if not h.dup and not (h.live_seen and h.filled) and h.state != DOWN:
                    done = False
                if h.res is not None:
                    self.take_resolve(h)
                    resolving = resolving or h.res is not None
            if done:
                break
            fl = self.fds()
            if not fl and not resolving:
                break
            p = select.poll()
            for fd, ev in fl:
                p.register(fd, ev)
            try:
                evs = dict(p.poll(20 if resolving else 100))
            except InterruptedError:
                evs = {}
            self.handle([(fd, evs.get(fd, 0)) for fd, _ in fl])
            # only pending-connect timeouts here: no reconnects in a dump
            now = util.mono_ns()
            for h in self.hosts:
                if h.pend is not None and now >= h.pend_until_ns:
                    self.pend_failed(h)

    # ------------------------------------------------------------ frames

    def drain(self, h: Host) -> None:
        cn = h.conn
        if cn is None:
            return
        while True:
            try:
                fr = cn.poll()
            except Corrupt:
                fr = None
            if fr is None:
                return
            ty, p = fr
            if ty == proto.R_DIR:
                try:
                    on_directory(h, p)
                except (Corrupt, struct.error):
                    pass
                if not h.prefilled:
                    self.prefill(h)
            elif ty == proto.R_LIVE:
                try:
                    on_live(h, p)
                except (Corrupt, struct.error):
                    pass
            elif ty == proto.R_RESULT:
                self.on_result(h, p)
            elif ty == proto.R_PROCS:
                on_top(h, p)
            elif ty == proto.R_INFO:
                h.info.set(p)
                iv = h.info.num("interval")
                if iv is not None:
                    h.interval_s = max(1, util.clamp_usize(iv, 3600))
                self.mark_dups()
                if h.conn is None:
                    return

    def prefill(self, h: Host) -> None:
        from .app import gpus_of
        h.prefilled = True
        cn = h.conn
        if cn is None:
            return
        names = list(PREFILL_NAMES)
        for g in gpus_of(h.info):
            if len(names) + 2 > 24:
                break
            names.append(_fit(f"{g.prefix}.u", 16))
            names.append(_fit(f"{g.prefix}.pw", 16))
        step = h.interval_s
        end = util.now()
        try:
            cn.send(proto.encode_query(end - PREFILL_SAMPLES * step, end, step, names))
        except (OSError, ValueError):
            pass

    def on_result(self, h: Host, payload: bytes) -> None:
        from .app import FrameLook, frame_map, gpus_of, power_of
        try:
            r = proto.decode_result(payload)
        except (Corrupt, struct.error):
            return
        m = frame_map(r, True)
        gd = gpus_of(h.info)
        h.h_cpu.clear()
        h.h_ram.clear()
        h.h_watts.clear()
        for g in h.h_gpu:
            g.clear()
        for i in range(r.nb):
            lk = FrameLook(m, i)
            h.h_cpu.push(lk.get("cpu"))
            for gi in range(MAX_GPU_ROWS):
                h.h_gpu[gi].push(lk.get(_fit(f"{gd[gi].prefix}.u", 16)) if gi < len(gd) else None)
            h.h_ram.push(ram_pct(lk))
            h.h_watts.push(power_of(h.info, lk).total)
        if h.have:
            push_hist(h)
        h.filled = True

    def mark_dups(self) -> None:
        """Hide every host that reports the same name as an earlier, visible
        one. Run over all hosts after each info frame, so the earlier entry
        wins whichever host answers first."""
        for i, h in enumerate(self.hosts):
            if h.dup:
                continue
            name = h.info.get("host")
            if name is None:
                continue
            for o in self.hosts[:i]:
                if o.dup:
                    continue
                if o.info.get("host") == name:
                    # hidden for good: drop its connection, and a reconnect
                    # in progress (its info is kept from the last connection)
                    h.dup = True
                    if h.conn is not None:
                        h.conn.close()
                    h.conn = None
                    if h.pend is not None:
                        h.pend.close()
                    h.pend = None
                    h.res = None  # an abandoned lookup is dropped with its thread
                    h.reconnect_at_ns = 0
                    h.state = IDLE
                    break


def on_directory(h: Host, p: bytes) -> None:
    r = Reader(p)
    r.u32()
    n = r.u16()
    h.dir.reset(n)
    for i in range(n):
        try:
            name = proto.read_str16(r)
            scale = r.u32()
        except Corrupt:
            h.dir.keep(i)
            raise
        h.dir.set(i, name, scale)


def on_top(h: Host, payload: bytes) -> None:
    from .. import procs
    _hdr, rows = procs.parse(payload.decode("utf-8", "surrogateescape"), 1)
    if not rows:
        h.top_name = ""
        return
    # a name over 32 bytes (only from a hostile daemon: names are cut to 32
    # bytes when written) keeps its whole codepoints within 32 bytes
    name = rows[0].name
    b = name.encode("utf-8", "surrogateescape")
    h.top_name = name if len(b) <= 32 else util.utf8_prefix(b, 32).decode("utf-8", "surrogateescape")
    h.top_cpu = rows[0].cpu


def on_live(h: Host, p: bytes) -> None:
    r = Reader(p)
    t = r.i64()
    n = r.u16()
    vals = h.dir.vals
    nv = len(vals)
    for i in range(n):
        v = r.i32()
        if i < nv:
            vals[i] = MISSING if v == proto.NONE else v
    h.last_t = t
    h.have = True
    h.live_seen = True
    push_hist(h)


def push_hist(h: Host) -> None:
    from .app import gpus_of, power_of
    d = h.dir
    h.h_cpu.push(d.get("cpu"))
    gd = gpus_of(h.info)
    for i in range(MAX_GPU_ROWS):
        h.h_gpu[i].push(d.get(_fit(f"{gd[i].prefix}.u", 32)) if i < len(gd) else None)
    h.h_ram.push(ram_pct(d))
    h.h_watts.push(power_of(h.info, d).total)


def ram_pct(look: Any) -> float | None:
    u = look.get("mem.used")
    if u is None:
        return None
    t = look.get("mem.total")
    if t is None:
        return None
    return 100 * u / t if t > 0 else None


# ---------------------------------------------------------------- drawing

def title_st() -> int:
    return btheme.cur.title | T.BOLD


def hi_st() -> int:
    return btheme.cur.hi_fg | T.BOLD


def gtext() -> int:
    return btheme.cur.graph_text


def warn_st() -> int:
    return btheme.cur.available.e


def pct_style(p: float | None) -> int:
    if p is None:
        return btheme.cur.inactive_fg
    return btheme.cur.cpu.at(p / 100)


def tag(s: Screen, r: Rect, x: int, y: int, col: int, segs: list[tuple[str, int]]) -> int:
    w = tag_width(segs)
    if x < 1 or x + w + 1 > r.w or w == 2:
        return 0
    g = Reg(s, r)
    bottom = y > 0
    g.put(x, y, 0x2518 if bottom else 0x2510, col)
    cx = x + 1
    for t, sty in segs:
        cx += g.text(cx, y, t, sty)
    g.put(cx, y, 0x2514 if bottom else 0x250C, col)
    return w


def tag_r(s: Screen, r: Rect, end: int, y: int, col: int, segs: list[tuple[str, int]]) -> int:
    w = tag_width(segs)
    if end < w + 1:
        return 0
    return tag(s, r, end - w, y, col, segs)


def _text_r(g: Reg, end: int, y: int, s: str, sty: int) -> None:
    n = ulen(s)
    if n == 0 or n > end:
        return
    g.text(end - n, y, s, sty)


def _meter(g: Reg, x: int, w: int, pct: float | None, grad: graph.Grad) -> None:
    if w == 0:
        return
    if x + w > g.r.w or g.r.h == 0:
        g.s.clipped += 1
        return
    graph.meter(g.s, g.r.x + x, g.r.y, w, pct, graph.MeterOpts(grad=grad, empty=btheme.cur.meter_bg))


def paint_theme(s: Screen) -> None:
    from .btop import paint_theme as pt
    pt(s)


def box_ink(i: int) -> int:
    t = btheme.cur
    return (t.cpu_box, t.mem_box, t.net_box, t.proc_box)[i % 4]


SUPERSCRIPT = ("¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹")


# Smallest card that shows CPU, RAM and the info line (border included):
# below it the view scrolls instead of squeezing the cards.
CARD_MIN = 5


class Grid:
    """Cards in a grid: `cols` per row, `rows` rows in all, `vis` of them on
    screen from row `first`; `avail` rows for the cards (the rest is the
    footer). Scrolls when every row does not fit at CARD_MIN."""
    __slots__ = ("cols", "rows", "vis", "first", "avail", "footer")

    def __init__(self) -> None:
        self.cols = 1
        self.rows = 0
        self.vis = 0
        self.first = 0
        self.avail = 0
        self.footer = False

    def scrolls(self) -> bool:
        return self.vis < self.rows

    def max_first(self) -> int:
        return self.rows - self.vis

    def row_h(self, ri: int) -> int:
        """Height of visible row `ri` (rows share the space, the first ones
        get the remainder)."""
        if self.vis == 0:
            return 0
        return self.avail // self.vis + (1 if ri < self.avail % self.vis else 0)

    def above(self) -> int:
        return self.first * self.cols

    def below(self, n: int) -> int:
        return max(n - (self.first + self.vis) * self.cols, 0)


def grid_for(w: int, h: int, n: int, scroll: int) -> Grid:
    # columns: in a short pane (under 24 rows) the hosts sit side by side, as
    # many as get 32 columns each, like the host view's strip; otherwise two
    # on wide screens, or when one column would leave boxes shorter than
    # their content
    g = Grid()
    g.footer = h >= 12
    g.avail = h - 1 if g.footer else h
    if n == 0:
        g.cols = 1
    elif h < 24:
        g.cols = min(max(w // 32, 1), n)
    elif n >= 2 and (w >= 160 or (w >= 100 and g.avail // n < 6)):
        g.cols = 2
    else:
        g.cols = 1
    g.rows = (n + g.cols - 1) // g.cols
    g.vis = g.rows
    if g.rows > 0 and g.avail // g.rows < CARD_MIN:
        # a short pane that scrolls gets a footer row for the "more" counts
        if not g.footer and h >= 4:
            g.footer = True
            g.avail = h - 1
        g.vis = min(max(g.avail // CARD_MIN, 1), g.rows)
    g.first = min(scroll, g.rows - g.vis)
    return g


def draw(f: Fleet, s: Screen, status: str, hits: Any = None) -> None:
    """The whole fleet view: boxes in a grid, then the footer (or `status`).
    Clickable things (cards, the footer's keys and "more" counts) go to `hits`."""
    from .app import Hint, hint_line
    vis = [h for h in f.hosts if not h.dup]
    nv = len(vis)
    g = grid_for(s.w, s.h, nv, f.scroll)
    f.grid = g
    f.scroll = g.first
    y = 0
    for vi in range(g.vis):
        ri = g.first + vi
        bh = g.row_h(vi)
        first = ri * g.cols
        in_row = min(g.cols, nv - first)
        x = 0
        for ci in range(in_row):
            bw = s.w // in_row + (1 if ci < s.w % in_row else 0)
            h = vis[first + ci]
            host_box(s, Rect(x, y, bw, bh), h, first + ci)
            if hits is not None:
                hits.add(x, y, bw, bh, ("host", h.idx))
            x += bw
        y += bh
    if g.footer:
        fy = s.h - 1
        up = g.above()
        down = g.below(nv)
        # only while there is something to scroll to; kept in view (the
        # other hints, or a status message, give way to them)
        more = [Hint(f"▲ {up} more" if up > 0 else "", ("nav", 2)),
                Hint(f"▼ {down} more" if down > 0 else "", ("nav", 3))]
        if status:
            hint_line(s, fy, s.w, [Hint(status, st=btheme.cur.available.e)] + more, 1, hits)
        else:
            segs = [
                Hint("q quits"),
                Hint("f host view", ("key", ord("f"))),
                Hint(f"1-{max(min(len(f.hosts), 9), 1)} open a host"),
                Hint(f"{nv} hosts"),
                # past the fleet's MAX_HOSTS: counted, never shown
                Hint(f"+{f.extra} not shown" if f.extra > 0 else ""),
            ] + more
            hint_line(s, fy, s.w, segs, len(segs) - 2, hits)
    paint_theme(s)


def state_label(h: Host) -> tuple[str, bool]:
    now = util.mono_ns()
    if h.state == LIVE:
        if h.have and h.live_seen:
            age = max(now - h.last_frame_ns, 0) // 1_000_000_000
            if age > 2 * h.interval_s:
                return f"{age}s ago", True
            return "live", False
        if h.have:
            return "reconnected · waiting…", True
        return "loading…", False
    if h.state == CONNECTING:
        return "connecting…", False
    if h.state == IDLE:
        return ("paused" if h.have else ""), False
    secs = max(1, (max(h.reconnect_at_ns - now, 0) + 1_000_000_000 - 1) // 1_000_000_000)
    return (f"lost · retrying in {secs}s" if h.have else f"unreachable, retrying in {secs}s"), True


def frame(s: Screen, r: Rect, col: int) -> None:
    """A card's frame: always all four sides (btop.frame drops them on a
    narrow host view, and that setting outlives the view)."""
    g = Reg(s, r)
    if r.w < 2 or r.h < 2:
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


def host_box(s: Screen, r: Rect, h: Host, i: int) -> None:
    from . import app as A
    if r.w < 4 or r.h < 2:
        return
    col = box_ink(i)
    frame(s, r, col)
    num = SUPERSCRIPT[h.idx] if h.idx < len(SUPERSCRIPT) else ""
    name = h.label()
    x = 2
    x += tag(s, r, x, 0, col, [(num, hi_st()), (ucut(name, max(r.w - 6, 0)), title_st())])
    sl_t, sl_warn = state_label(h)
    pw: float | None = None
    if h.have:
        pw = A.power_of(h.info, h.dir).total
    end = r.w - 1
    if pw is not None:
        t = _fit(f"↯{A.watts_str(pw)}", 24)
        if end > x + ulen(t) + 4:
            end = max(end - tag_r(s, r, end, 0, col, [(t, btheme.cur.available.e)]), 0)
    if h.have:
        bp = h.dir.get("batt")
        if bp is not None:
            ac = h.dir.get("ac")
            charging = (ac if ac is not None else 0.0) > 0
            sym = "■" if (bp >= 99.5 and charging) else ("▲" if charging else "▼")
            bt = _fit(f"BAT{sym} {zfmt(bp, 0)}%", 24)
            bst = warn_st() if (bp < 20 and not charging) else title_st()
            mw = 8
            if end > x + ulen(bt) + mw + 3 + 12:
                w = ulen(bt) + 1 + mw + 2
                bx = end - w
                tag(s, r, bx, 0, col, [(bt, bst)])
                mx = bx + 1 + ulen(bt)
                s.put(r.x + mx, r.y, 32, 0)
                graph.meter(s, r.x + mx + 1, r.y, mw, bp, graph.MeterOpts(grad=btheme.cur.cpu, empty=btheme.cur.meter_bg,
                                                                          reverse=True))
                s.put(r.x + mx + 1 + mw, r.y, 0x250C, col)
                end = bx
            elif end > x + ulen(bt) + 4 + 12:
                end = max(end - tag_r(s, r, end, 0, col, [(bt, bst)]), 0)
    if sl_t and end > x + ulen(sl_t) + 3:
        tag_r(s, r, end, 0, col, [(sl_t, warn_st() if sl_warn else gtext())])
    model = h.info.get("cpu")
    if model is not None and r.h > 2 and A.privacy < 2:
        mc = ucut(model, max(r.w - 8, 0))
        if ulen(mc) > 4:
            tag(s, r, 2, r.h - 1, col, [(mc, gtext())])
    inr = Reg(s, r).sub(1, 1, r.w - 2, r.h - 2)
    if inr.r.w == 0 or inr.r.h == 0:
        return
    if not h.have:
        msg = sl_t if sl_t else "waiting…"
        m = ucut(msg, inr.r.w)
        inr.text(max(inr.r.w - ulen(m), 0) // 2, inr.r.h // 2, m, warn_st() if sl_warn else gtext())
        return
    body(inr, h)


def body(inr: Reg, h: Host) -> None:
    from .app import AMD, gpus_of, human
    d = h.dir
    gd = gpus_of(h.info)
    ng_all = len(gd)
    H = inr.r.h
    has_ram = "mem.total" in d.map
    want_gpu = min(ng_all, MAX_GPU_ROWS)
    left = H
    left = max(left - 1, 0)
    ram_on = has_ram and left > 0
    if ram_on:
        left -= 1
    info_on = left > 0
    if info_on:
        left -= 1
    want_gpu = min(want_gpu, left)
    left -= want_gpu
    y = 0
    if left >= 2:
        gh = left
        w = inr.r.w
        mirror = want_gpu > 0 and gh >= 4
        up_h = gh - gh // 2 if mirror else gh
        inr.graph_at(0, 0, w, up_h, h.h_cpu, graph.Opts(grad=btheme.cur.cpu))
        if mirror:
            inr.graph_at(0, up_h, w, gh - up_h, h.h_gpu[0], graph.Opts(grad=btheme.cur.cpu, dir=graph.DOWN))
        inr.text(0, 0, "cpu", gtext())
        if mirror:
            inr.text(0, gh - 1, "gpu", gtext())
        y = gh
    t = d.get("t.cpu")
    right = _fit(f"{zfmt(t, 0)}°C", 16) if t is not None else ""
    meter_row(inr.sub(0, y, inr.r.w, 1), "CPU", d.get("cpu"), h.h_cpu, right, btheme.cur.cpu)
    y += 1
    for gi in range(want_gpu):
        g = gd[gi]
        pre = g.prefix
        used = d.get(_fit(f"{pre}.{'vram' if g.kind == AMD else 'mem'}", 32))
        total = d.get(_fit(f"{pre}.{'vramt' if g.kind == AMD else 'memt'}", 32))
        r = _fit(f"{human(used * 1048576, '')}/{human(total * 1048576, '')}", 40) \
            if (used is not None and total is not None and total > 0) else ""
        label = f"GPU{gi}" if ng_all > 1 else "GPU"
        meter_row(inr.sub(0, y, inr.r.w, 1), label, d.get(_fit(f"{pre}.u", 32)), h.h_gpu[gi], r, btheme.cur.cpu)
        y += 1
    if ram_on:
        ram_row(inr.sub(0, y, inr.r.w, 1), d)
        y += 1
    if info_on:
        info_row(inr.sub(0, y, inr.r.w, 1), h)


def _pct0(p: float) -> str:
    return _fit(zfmt(p, 0) + "%", 8)


def meter_row(g: Reg, label: str, pct: float | None, hist: Any, right_in: str, grad: graph.Grad) -> None:
    w = g.r.w
    lw = max(ulen(label), 3) + 1
    if w < lw + 5:
        g.text(0, 0, label, T.BOLD)
        _text_r(g, w, 0, _pct0(pct) if pct is not None else "n/a", pct_style(pct))
        return
    right = right_in
    if w < lw + 5 + 4 + ulen(right) + 1:
        right = ""
    rw = ulen(right) + 1 if right else 0
    room = w - lw - 5 - rw
    spark = room // 3 if room >= 24 else 0
    mw = max(room - (spark + 1 if spark > 0 else 0), 0)
    g.text(0, 0, label, T.BOLD)
    if mw > 0:
        _meter(g, lw, mw, pct, grad)
    _text_r(g, lw + mw + 5, 0, _pct0(pct) if pct is not None else "n/a", pct_style(pct))
    if spark > 0:
        g.graph_at(lw + mw + 6, 0, spark, 1, hist, graph.Opts(top=100, color=graph.VALUE, grad=grad,
                                                             baseline=btheme.cur.inactive_fg))
    if right:
        _text_r(g, w, 0, right, 0)


def ram_row(g: Reg, d: Any) -> None:
    from .app import human
    from .btop import _fmax, mem_inks
    total = d.get("mem.total")
    if total is None:
        return
    comp_name = "mem.comp" if "mem.comp" in d.map else ("zram.mem" if "zram.mem" in d.map else None)

    def g0(n: str) -> float:
        x = d.get(n)
        return x if x is not None else 0.0

    v = [g0("mem.app"), g0("mem.wired"), g0(comp_name) if comp_name is not None else 0.0, 0.0]
    if v[0] == 0 and v[1] == 0:
        v[0] = g0("mem.used")
    free = g0("mem.free")
    rest = _fmax(0.0, total - v[0] - v[1] - v[2] - free)
    c = d.get("mem.cache")
    cache = c if c is not None else rest
    v[3] = min(cache, rest)
    used = v[0] + v[1] + v[2]
    pct = 100 * used / _fmax(total, 1)
    w = g.r.w
    right = _fit(f"{human(used * 1048576, '')}/{human(total * 1048576, '')}", 40)
    if w < 4 + 5 + 4 + ulen(right) + 1:
        right = ""
    rw = ulen(right) + 1 if right else 0
    g.text(0, 0, "RAM", T.BOLD)
    bw = max(w - (4 + 5 + rw), 0)
    inks = mem_inks()
    if bw > 0:
        acc = 0.0
        drawn = 0
        for k in range(4):
            acc += v[k]
            upto = int(round_half_away(fclamp(fdiv(acc, total), 0, 1) * float(bw)))
            while drawn < upto:
                g.put(4 + drawn, 0, 0x25A0, inks[k])
                drawn += 1
        while drawn < bw:
            g.put(4 + drawn, 0, 0x25A0, btheme.cur.meter_bg)
            drawn += 1
    if w >= 4 + bw + 5:
        _text_r(g, 4 + bw + 5, 0, _pct0(pct), pct_style(pct))
    if right:
        _text_r(g, w, 0, right, 0)


def info_row(g: Reg, h: Host) -> None:
    from .app import human
    d = h.dir
    parts: list[str] = []
    rx = tx = 0.0
    any_net = False
    disk: float | None = None
    tmax: float | None = None
    for name in d.names:
        if name.startswith("n."):
            is_rx = name.endswith(".rx")
            if (not is_rx and not name.endswith(".tx")) or len(name) < 5:
                continue
            kind = h.info.get(_fit(f"if.{name[2:-3]}", 64))
            if kind != "ether" and kind != "wifi":
                continue
            v = d.get(name)
            if v is None:
                continue
            any_net = True
            if is_rx:
                rx += v * 1024
            else:
                tx += v * 1024
        elif name.startswith("d.") and name.endswith(".u"):
            u = d.get(name)
            if u is not None:
                disk = _fm(disk if disk is not None else 0.0, u)
        elif name.startswith("t.") or (len(name) > 3 and "0" <= name[1] <= "9" and name.endswith(".t")):
            t = d.get(name)
            if t is not None and 0 < t < 150:
                tmax = _fm(tmax if tmax is not None else 0.0, t)
    if any_net:
        parts.append(_fit(f"▼{human(rx, '/s')} ▲{human(tx, '/s')}", 48))
    if disk is not None:
        parts.append(_fit(f"disk {zfmt(disk, 0)}%", 48))
    if tmax is not None:
        parts.append(_fit(f"max {zfmt(tmax, 0)}°C", 48))
    ld = d.get("load1")
    if ld is not None:
        parts.append(_fit(f"load {zfmt(ld, 1)}", 48))
    # the busiest process (its name hidden at privacy 2)
    if h.top_name and h.top_cpu is not None:
        from . import app as A
        if A.privacy >= 2:
            parts.append(_fit(f"top {zfmt(h.top_cpu, 0)}%", 48))
        else:
            parts.append(_fit(f"top {h.top_name} {zfmt(h.top_cpu, 0)}%", 48))
    x = 0
    for i, pt in enumerate(parts):
        sep = 3 if i > 0 else 0
        if x + sep + ulen(pt) > g.r.w:
            continue
        if i > 0 and x > 0:
            x += g.text(x, 0, " · ", gtext())
        x += g.text(x, 0, pt, 0)


def _fm(a: float, b: float) -> float:
    return a if a >= b else b
