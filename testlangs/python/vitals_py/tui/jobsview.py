"""TUI jobs view (jobsview.zig): live agent-coord jobs (reserved vs used cores,
memory, GPU, power, energy) plus jobs that ended in the last 24 h, from the
daemon's 'j' request every 2 s."""
from __future__ import annotations

import json
import math
import struct
from typing import Any

from .. import proto, util
from ..jobs_files import MSG_NO_AGENT_COORD, MSG_OFF, MSG_OLD
from ..util import round_half_away, zfmt, zpad
from . import term as T
from .term import Screen, ulen

MAX_ROWS = 48
SPARK = 60
_BLOCKS = (32, 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588)


class _Bad(Exception):
    pass


def _no_dups(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    d: dict[str, Any] = {}
    for k, v in pairs:
        if k in d:
            raise _Bad()
        d[k] = v
    return d


def _no_const(_c: str) -> Any:
    raise _Bad()


def _has_surrogate(s: str) -> bool:
    return not s.isascii() and any(0xD800 <= ord(c) <= 0xDFFF for c in s)


def _check_strings(v: Any) -> None:
    """std.json rejects lone surrogate escapes; Python keeps them."""
    if isinstance(v, str):
        if _has_surrogate(v):
            raise _Bad()
    elif isinstance(v, list):
        for x in v:
            _check_strings(x)
    elif isinstance(v, dict):
        for k, x in v.items():
            _check_strings(k)
            _check_strings(x)


def parse_json(payload: bytes) -> Any:
    """Parse like std.json: strict UTF-8, no NaN/Infinity, duplicate keys rejected."""
    try:
        text = payload.decode("utf-8")
        v = json.loads(text, object_pairs_hook=_no_dups, parse_constant=_no_const)
        if "\\u" in text:
            _check_strings(v)
        return v
    except (ValueError, RecursionError, _Bad):
        return None


def _num(x: Any) -> float | None:
    if isinstance(x, bool) or x is None:
        return None
    if isinstance(x, int):
        try:
            return float(x)
        except OverflowError:
            return math.copysign(math.inf, x)
    if isinstance(x, float):
        return x
    return None


def _str(x: Any) -> str:
    return x if isinstance(x, str) else ""


class Row:
    __slots__ = ("lease", "label", "as_", "locks", "wall", "res_cores", "res_mem", "cores_now", "cores_avg", "cores_p95",
                 "mem_now", "mem_peak", "vram", "vram_peak", "sm", "sm_avg", "watts", "e_wh", "end", "spark")

    def __init__(self, m: dict[str, Any]) -> None:
        def n0(k: str) -> float:
            v = _num(m.get(k))
            return v if v is not None else 0.0

        self.lease = _str(m.get("lease"))
        self.label = _str(m.get("label"))
        self.as_ = _str(m.get("as"))
        self.locks = _str(m.get("locks"))
        self.wall = n0("wall")
        self.res_cores = n0("res_cores")
        self.res_mem = n0("res_mem")
        self.cores_avg = n0("cores_avg")
        self.cores_p95 = n0("cores_p95")
        self.mem_peak = n0("mem_peak")
        self.vram_peak = n0("vram_peak")
        self.sm_avg = n0("sm_avg")
        self.e_wh = n0("e_wh")
        self.end = n0("end")
        self.cores_now: float | None = None
        self.mem_now: float | None = None
        self.vram: float | None = None
        self.sm: float | None = None
        self.watts: float | None = None
        nw = m.get("now")
        if isinstance(nw, dict):
            self.cores_now = _num(nw.get("cpu"))
            self.mem_now = _num(nw.get("mem"))
            self.vram = _num(nw.get("vram"))
            self.sm = _num(nw.get("sm"))
            self.watts = _num(nw.get("w"))
        self.spark: list[float | None] = [None] * SPARK
        sp = m.get("spark")
        if isinstance(sp, list):
            for i, e in enumerate(sp):
                if i >= SPARK:
                    break
                f = _num(e)
                self.spark[i] = None if f is None else util.f32(f)

    def name(self) -> str:
        return self.label if self.label else self.lease


def _fill(x: Any) -> list[Row]:
    if not isinstance(x, list):
        return []
    out: list[Row] = []
    for o in x:
        if not isinstance(o, dict) or len(out) == MAX_ROWS:
            continue
        out.append(Row(o))
    return out


def dur(s_in: float) -> str:
    s = util.clamp_usize(s_in, (1 << 64) - 1)
    if s < 3600:
        return f"{s // 60}m{s % 60:02d}s"
    if s < 86400:
        return f"{s // 3600}h{s % 3600 // 60:02d}m"
    return f"{s // 86400}d{s % 86400 // 3600:02d}h"


def _blen(s: str) -> int:
    return len(s) if s.isascii() else len(s.encode("utf-8", "surrogateescape"))


def _fit(s: str, cap: int) -> str:
    return s if _blen(s) <= cap else ""


class View:
    def __init__(self) -> None:
        self.last_req_ns = 0
        self.live: list[Row] = []
        self.done: list[Row] = []
        self.have = False
        self.raw = b""
        self.cached_at = 0
        self.price: float | None = None
        self.currency = "$"
        self.macos = False  # jobs are process trees: measured energy, no pressure or per-process GPU
        self.off = False  # the daemon's config turns job tracking off (info jobs=0)
        # the answer says agent-coord's state.json is missing (agent_coord
        # false; an older daemon does not say, and counts as found)
        self.no_agent_coord = False

    def maybe_request(self, cn: proto.Conn) -> None:
        now = util.mono_ns()
        if now - self.last_req_ns < 2_000_000_000 and self.last_req_ns != 0:
            return
        self.last_req_ns = now
        try:
            cn.send(struct.pack("<IBq", 9, ord("j"), util.now() - 86400))
        except OSError:
            pass

    def on_jobs(self, payload: bytes) -> None:
        self.raw = bytes(payload)
        self.cached_at = 0
        self.parse(payload)

    def restore(self, payload: bytes, saved: int) -> None:
        self.raw = bytes(payload)
        self.parse(payload)
        self.cached_at = saved if self.have else 0

    def reset(self) -> None:
        self.have = False
        self.live = []
        self.done = []
        self.cached_at = 0
        self.raw = b""
        self.last_req_ns = 0

    def parse(self, payload: bytes) -> None:
        val = parse_json(payload)
        if not isinstance(val, dict):
            return
        self.no_agent_coord = val.get("agent_coord") is False
        self.live = _fill(val.get("live"))
        self.done = _fill(val.get("done"))
        self.done.sort(key=_end_key)
        self.live.sort(key=_watts_key)
        self.have = True

    def cost_str(self, wh: float) -> str:
        p = self.price
        if p is None:
            return ""
        return _fit(f" {self.currency}{zfmt(wh / 1000 * p, 2)}", 32)

    def draw(self, s: Screen, host: str, connected: bool, tracked: bool | None) -> None:
        from .app import human, pct_color, watts_str
        y = 0
        s.text(0, y, host, T.BOLD, s.w)
        hw = ulen(host)
        tx = hw + s.text(hw, y, " · jobs", T.DIM, max(s.w - hw, 0))
        if self.cached_at != 0 and self.have:
            age = max(0, util.now() - self.cached_at)
            s.text(tx, y, f" · cached {age}s ago", T.DIM, max(s.w - tx, 0))
        y += 1
        if not connected:
            s.text(0, y + 1, "jobs need a daemon (vitals daemon)", T.DIM, s.w)
            return
        if tracked is None:
            s.text(0, y + 1, "loading…", T.DIM, s.w)
            return
        if not tracked:
            s.text(0, y + 1, MSG_OFF if self.off else MSG_OLD, T.DIM, s.w)
            return
        if not self.have:
            s.text(0, y + 1, "loading…", T.DIM, s.w)
            return
        w = s.w
        s.repeat(0, y, 0x2500, w, T.DIM)
        s.text(2, y, f" running {len(self.live)} ", T.BOLD, w)
        y += 1
        if not self.live:
            s.text(0, y, MSG_NO_AGENT_COORD if self.no_agent_coord else "no agent-coord jobs running", T.DIM, w)
            y += 1
        name_w = min(28, w // 4)
        for r in self.live:
            if y + 2 >= s.h:
                break
            s.text(0, y, r.name(), T.BOLD, name_w)
            x = name_w + 1
            who = util.fmt_cut(f"{r.as_} {r.lease}", 256)
            s.text(x, y, who, T.DIM, max(w - x, 0))
            wall = dur(r.wall)
            if w > len(wall):
                s.text(w - len(wall), y, wall, T.DIM, len(wall))
            y += 1
            cn = r.cores_now if r.cores_now is not None else 0.0
            pct = cn / r.res_cores * 100 if r.res_cores > 0 else None
            head = _fit(f"CPU {zpad(zfmt(cn, 2), 5, '>')}/{zpad(zfmt(r.res_cores, 1), 4, '<')}", 256)
            x = s.text(0, y, head, pct_color(pct), w)
            x += 1
            sw = min(30, w // 4)
            top = util.f32(_fmax(r.res_cores, 1.0))
            for p in r.spark:
                if p is not None:
                    top = _fmax(top, p)
            for i in range(sw):
                val = r.spark[SPARK - sw + i]
                if val is None:
                    continue
                q = util.f32(val / top) if top == top else math.nan
                lvl = util.clamp_usize(round_half_away(q * 8) if q == q else q, 8)
                sty = T.fgc(T.RED) if (r.res_cores > 0 and val > r.res_cores * 1.05) else T.fgc(T.CYAN)
                s.put(x + i, y, _BLOCKS[lvl], sty)
            x += sw + 2
            mem = _fit(f"mem {human((r.mem_now if r.mem_now is not None else 0.0) * 1024 * 1024, '')} pk "
                       f"{human(r.mem_peak, '')}/{human(r.res_mem, '') if r.res_mem > 0 else '-'}", 256)
            x += s.text(x, y, mem, T.PLAIN, max(w - x, 0)) + 2
            if r.vram is not None or r.vram_peak > 0:
                g = _fit(f"GPU {zfmt(r.sm if r.sm is not None else 0.0, 0)}% "
                         f"{human((r.vram if r.vram is not None else 0.0) * 1024 * 1024, '')}", 256)
                x += s.text(x, y, g, pct_color(r.sm), max(w - x, 0)) + 2
            pw = _fit(f"{watts_str(r.watts) if r.watts is not None else 'n/a'} {zfmt(r.e_wh, 1)}Wh{self.cost_str(r.e_wh)}", 256)
            pl = _blen(pw)
            if w > x + pl:
                s.text(w - pl, y, pw, T.fgc(T.YELLOW), pl)
            else:
                s.text(x, y, pw, T.fgc(T.YELLOW), max(w - x, 0))
            y += 1
        if y + 2 < s.h:
            s.repeat(0, y, 0x2500, w, T.DIM)
            s.text(2, y, f" ended in 24h: {len(self.done)} ", T.BOLD, w)
            y += 1
        for r in self.done:
            if y + 1 >= s.h:
                break
            s.text(0, y, r.name(), T.PLAIN, name_w)
            tm = util.local_tm(util.sat_i64(r.end))
            line = _fit(f"{tm.tm_hour:02d}:{tm.tm_min:02d} {zpad(dur(r.wall), 7, '>')} cores {zfmt(r.cores_avg, 1)}/"
                        f"{zfmt(r.res_cores, 1)} p95 {zfmt(r.cores_p95, 1)}  pk {human(r.mem_peak, '')}  "
                        f"{zfmt(r.e_wh, 1)}Wh{self.cost_str(r.e_wh)}", 256)
            over = r.res_cores > 0 and r.cores_p95 > r.res_cores * 1.1
            s.text(name_w + 1, y, line, T.fgc(T.YELLOW) if over else T.DIM, max(w - (name_w + 1), 0))
            y += 1
        foot = ("j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a" if self.macos
                else "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM")
        s.text(0, s.h - 1, foot, T.DIM, w)


def _fmax(a: float, b: float) -> float:
    if a != a:
        return b
    if b != b:
        return a
    return a if a >= b else b


def _end_key(r: Row) -> float:
    return -r.end if r.end == r.end else 0.0


def _watts_key(r: Row) -> float:
    w = r.watts if r.watts is not None else 0.0
    return -w if w == w else 0.0
