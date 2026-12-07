"""Colours and options for the btop-style view, read from the user's btop setup
(btheme.zig): btop.conf names a theme (color_theme), theme files hold
theme[key]="#rrggbb" lines. "Default" is btop's built-in palette."""
from __future__ import annotations

import copy
import os
from dataclasses import dataclass

from . import term as T
from .graph import Grad


def _hex(s: str) -> int:
    v = int(s, 16)
    return T.rgb(v >> 16, (v >> 8) & 0xFF, v & 0xFF)


def _g3(a: str, b: str, c: str) -> Grad:
    return Grad(_hex(a), _hex(b), _hex(c))


INKS = ("main_bg", "main_fg", "title", "hi_fg", "inactive_fg", "graph_text", "meter_bg", "div_line", "cpu_box",
        "mem_box", "net_box", "proc_box")
GRADS = ("temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process")


@dataclass
class Theme:
    main_bg: int
    main_fg: int
    title: int
    hi_fg: int
    inactive_fg: int
    graph_text: int
    meter_bg: int
    div_line: int
    cpu_box: int
    mem_box: int
    net_box: int
    proc_box: int
    temp: Grad
    cpu: Grad
    free: Grad
    cached: Grad
    available: Grad
    used: Grad
    download: Grad
    upload: Grad
    process: Grad


def default_theme() -> Theme:
    return Theme(
        main_bg=_hex("000000"), main_fg=_hex("cccccc"), title=_hex("eeeeee"), hi_fg=_hex("b54040"),
        inactive_fg=_hex("404040"), graph_text=_hex("606060"), meter_bg=_hex("404040"), div_line=_hex("303030"),
        cpu_box=_hex("556d59"), mem_box=_hex("6c6c4b"), net_box=_hex("5c588d"), proc_box=_hex("805252"),
        temp=_g3("4897d4", "5474e8", "ff40b6"), cpu=_g3("77ca9b", "cbc06c", "dc4c4c"),
        free=_g3("384f21", "b5e685", "dcff85"), cached=_g3("163350", "74e6fc", "26c5ff"),
        available=_g3("4e3f0e", "ffd77a", "ffb814"), used=_g3("592b26", "d9626d", "ff4769"),
        download=_g3("291f75", "4f43a3", "b0a9de"), upload=_g3("620665", "7d4180", "dcafde"),
        process=_g3("80d0a3", "dcd179", "d45454"))


@dataclass
class Opts:
    background: bool = True
    rounded: bool = True
    single_graph: bool = False
    invert_lower: bool = True
    coretemp: bool = True
    cpu_freq: bool = True
    battery: bool = True
    battery_watts: bool = True
    net_sync: bool = True
    swap_disk: bool = True
    io_stat: bool = True
    uptime: bool = True
    update_ms: int = 2000


cur: Theme = default_theme()
opts: Opts = Opts()
source = "Default"


def _parse_u(s: str, mx: int) -> int | None:
    if not s or not all(c in "0123456789" for c in s.lstrip("+")) or s.count("+") > 1 or (s[0] != "+" and "+" in s) or s == "+":
        return None
    v = int(s)
    return v if 0 <= v <= mx else None


def _parse_hex(s: str, mx: int) -> int | None:
    t = s[1:] if s[:1] == "+" else s
    if not t or not all(c in "0123456789abcdefABCDEF_" for c in t) or t.startswith("_") or t.endswith("_") or "__" in t:
        return None
    v = int(t.replace("_", ""), 16)
    return v if v <= mx else None


def parse_color(v: str) -> int | None:
    t = v.strip(" \t")
    if len(t) == 7 and t[0] == "#":
        x = _parse_hex(t[1:], 0xFFFFFF)
        return None if x is None else T.rgb(x >> 16, (x >> 8) & 0xFF, x & 0xFF)
    if len(t) == 3 and t[0] == "#":
        x = _parse_hex(t[1:], 0xFF)
        return None if x is None else T.rgb(x, x, x)
    parts = [p for p in t.replace("\t", " ").split(" ") if p]
    if len(parts) != 3:
        return None
    c = [_parse_u(p, 255) for p in parts]
    if any(x is None for x in c):
        return None
    return T.rgb(c[0], c[1], c[2])  # type: ignore[arg-type]


def _avg(a: int, b: int) -> int:
    return (a + b + 1) // 2


def parse_theme(t: Theme, text: str) -> None:
    stops: list[list[int | None]] = [[None, None, None] for _ in GRADS]
    seen = [False] * len(GRADS)
    for raw in text.split("\n"):
        line = raw.strip(" \t\r")
        if not line.startswith("theme["):
            continue
        close = line.find("]")
        if close < 0:
            continue
        key = line[6:close]
        eq = line.find("=", close)
        if eq < 0:
            continue
        val = line[eq + 1:].strip(" \t\"'")
        col = parse_color(val)
        if key in INKS and col is not None:
            setattr(t, key, col)
        for gi, g in enumerate(GRADS):
            if not key.startswith(g) or len(key) <= len(g) or key[len(g)] != "_":
                continue
            part = key[len(g) + 1:]
            k = {"start": 0, "mid": 1, "end": 2}.get(part)
            if k is None:
                continue
            stops[gi][k] = col
            seen[gi] = True
    for gi, f in enumerate(GRADS):
        s0 = stops[gi][0]
        if seen[gi] and s0 is not None:
            e2 = stops[gi][2]
            e = e2 if e2 is not None else s0
            m = stops[gi][1]
            if m is None:
                m = T.rgb(_avg(T.r8(s0), T.r8(e)), _avg(T.g8(s0), T.g8(e)), _avg(T.b8(s0), T.b8(e)))
            setattr(t, f, Grad(s0, m, e))


_BOOL_KEYS = {"theme_background": "background", "rounded_corners": "rounded", "cpu_single_graph": "single_graph",
              "cpu_invert_lower": "invert_lower", "show_coretemp": "coretemp", "show_cpu_freq": "cpu_freq",
              "show_battery": "battery", "show_battery_watts": "battery_watts", "net_sync": "net_sync",
              "swap_disk": "swap_disk", "show_io_stat": "io_stat", "show_uptime": "uptime"}


def parse_conf(o: Opts, text: str) -> str | None:
    theme: str | None = None
    for raw in text.split("\n"):
        line = raw.strip(" \t\r")
        if not line or line[0] == "#":
            continue
        eq = line.find("=")
        if eq < 0:
            continue
        key = line[:eq].strip(" \t")
        val = line[eq + 1:].strip(" \t\"")
        yes = val in ("true", "True")
        if key == "color_theme":
            theme = val
        elif key in _BOOL_KEYS:
            setattr(o, _BOOL_KEYS[key], yes)
        elif key == "update_ms":
            v = _parse_u(val, 0xFFFFFFFF)
            if v is not None:
                o.update_ms = v
    return theme


def _read(path: str) -> str | None:
    try:
        with open(path, "rb") as f:
            return f.read(64 * 1024).decode("utf-8", "surrogateescape")
    except (OSError, ValueError):
        return None


def _config_dir() -> str | None:
    x = os.environ.get("XDG_CONFIG_HOME")
    if x:
        return f"{x}/btop"
    h = os.environ.get("HOME")
    return f"{h}/.config/btop" if h is not None else None


def load(override: str) -> None:
    global cur, opts, source
    cur = default_theme()
    opts = Opts()
    source = "Default"
    d = _config_dir() or ""
    name = "Default"
    if d:
        text = _read(f"{d}/btop.conf")
        if text is not None:
            n = parse_conf(opts, text)
            if n is not None:
                name = n[:512]
    if override:
        name = override
    if not name or name.lower() in ("default", "tty"):
        return
    text = None
    if "/" in name:
        text = _read(name)
        if text is None:
            return
        source = name
    else:
        for dd in (d, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"):
            if not dd:
                continue
            p = f"{dd}/themes/{name}.theme"
            text = _read(p)
            if text is not None:
                source = p
                break
        if text is None:
            return
    t = copy.copy(cur)
    parse_theme(t, text)
    cur = t
