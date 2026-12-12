"""~/.config/vitals-py/config.toml (vitals-py keeps its own config, data and socket): a small TOML subset (README "Configuration").

`[section]`, `key = value` with numbers, "strings", true/false and
["string", ...] arrays, and # comments.
"""
from __future__ import annotations

import os
from dataclasses import dataclass, field

from . import util
from .store import Tiers
from .util import I64_MAX, SANE_TIME


class BadConfig(Exception):
    pass


@dataclass
class Host:
    name: str
    addr: str


@dataclass
class Plug:
    kind: str = ""
    url: str = ""
    channel: int = 0
    interval: int = 10


@dataclass
class Config:
    data_dir: str = ""
    socket: str = ""
    interval: int = 2 if util.IS_MACOS else 1
    fsync_seconds: int = 5
    price_per_kwh: float | None = None
    currency: str = "$"
    baseline_watts: float = 30.0
    psu_efficiency: float = 0.9
    tiers: Tiers = field(default_factory=Tiers)
    jobs_retention: int = 180 * 86400
    listen: list[str] = field(default_factory=list)
    hosts: list[Host] = field(default_factory=list)
    plug: Plug = field(default_factory=Plug)
    agent_coord_dir: str = ""
    cgroup_root: str = ""
    jobs: bool = True
    style: str = "btop"
    # TUI: mouse reporting (clicks, wheel, swipes). Off keeps the terminal's
    # own text selection without holding Shift.
    mouse: bool = True
    # [api] proc_args: who gets process command lines: "local" (the Unix
    # socket only; TCP clients get names), "all" or "none"
    proc_args: str = "local"
    mem_graphs: str = "merged"
    btop_theme: str = ""
    cache_ttl: int = 900


APP = "vitals-py"


def home_path(rel: str) -> str:
    if util.IS_WINDOWS:
        base = os.environ.get("USERPROFILE") or os.path.expanduser("~")
        return os.path.join(base, rel)
    return f"{os.environ.get('HOME', '/tmp')}/{rel}"


def _expand(p: str) -> str:
    return home_path(p[2:]) if p.startswith("~/") else p


def default_socket(data_dir: str) -> str:
    if util.IS_WINDOWS:
        who = os.environ.get("USERNAME", "user")
        return rf"\\.\pipe\{APP}-{who}"
    x = os.environ.get("XDG_RUNTIME_DIR")
    if x is not None:
        return f"{x}/{APP}.sock"
    return f"{data_dir}/sock"


def load(path: str | None) -> Config:
    cfg = Config()
    if path is not None:
        p = path
    elif util.IS_WINDOWS:
        base = os.environ.get("APPDATA") or os.environ.get("LOCALAPPDATA")
        p = os.path.join(base, APP, "config.toml") if base else home_path(f".config/{APP}/config.toml")
    else:
        x = os.environ.get("XDG_CONFIG_HOME")
        p = f"{x}/{APP}/config.toml" if x is not None else home_path(f".config/{APP}/config.toml")
    try:
        text = util.read_file(p, 1 << 20).decode("utf-8", "surrogateescape")
    except FileNotFoundError:
        if path is not None:
            raise
        text = ""
    apply(cfg, text)
    if not cfg.data_dir:
        if util.IS_WINDOWS:
            base = os.environ.get("LOCALAPPDATA")
            cfg.data_dir = os.path.join(base, APP) if base else home_path(f".local/state/{APP}")
        else:
            x = os.environ.get("XDG_STATE_HOME")
            cfg.data_dir = f"{x}/{APP}" if x is not None else home_path(f".local/state/{APP}")
    if not cfg.socket:
        cfg.socket = default_socket(cfg.data_dir)
    if not cfg.agent_coord_dir:
        cfg.agent_coord_dir = home_path(".local/state/agent-coord")
    if not cfg.cgroup_root and not util.IS_WINDOWS:
        uid = os.getuid()
        cfg.cgroup_root = f"/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
    cfg.tiers.raw.interval = cfg.interval
    return cfg


def _unquote(v: str) -> str:
    if len(v) >= 2 and v[0] in "\"'" and v[-1] == v[0]:
        return v[1:-1]
    return v


def _strip_comment(line: str) -> str:
    in_str = ""
    for i, ch in enumerate(line):
        if in_str:
            if ch == in_str:
                in_str = ""
        elif ch in "\"'":
            in_str = ch
        elif ch == "#":
            return line[:i]
    return line


def _parse_array(v: str) -> list[str]:
    inner = v.strip(" []")
    out = []
    for item in inner.split(","):
        t = _unquote(item.strip(" "))
        if t:
            out.append(t)
    return out


def parse_float(v: str) -> float | None:
    """std.fmt.parseFloat: decimal/hex floats, inf, nan; no surrounding space."""
    if not v or v != v.strip() or "_" in v:
        # Zig accepts '_' between digits, rarely used in configs
        if not v or v != v.strip():
            return None
        v = v.replace("_", "")
    try:
        if v.lower().lstrip("+-").startswith("0x"):
            return float.fromhex(v)
        return float(v)
    except ValueError:
        return None


def _num(v: str) -> float:
    f = parse_float(v)
    if f is None:
        raise BadConfig()
    return f


def _to_u32(v: float, lo: int, hi: int) -> int:
    if not (v >= lo):
        return lo
    if v >= hi:
        return hi
    return int(v)


def _parse_int(v: str) -> int | None:
    body = v[1:] if v[:1] in "+-" else v
    if not body or not body.isascii() or not body.replace("_", "").isdigit() or body.startswith("_") or body.endswith("_") or "__" in body:
        return None
    n = int(v.replace("_", ""))
    return n if -(1 << 63) <= n <= I64_MAX else None


def _duration(v: str) -> int:
    n = _parse_int(v)
    if n is not None:
        d = n * 86400
        if d > I64_MAX or d < -(1 << 63):
            raise BadConfig()
    else:
        dd = util.parse_duration(v)
        if dd is None:
            raise BadConfig()
        d = dd
    return max(0, min(d, SANE_TIME))


def apply(cfg: Config, text: str) -> None:
    section = ""
    hosts: list[Host] = []
    for lineno, raw in enumerate(text.split("\n"), 1):
        line = _strip_comment(raw).strip(" \t\r")
        if not line:
            continue
        if line[0] == "[":
            section = line.strip(" []")
            continue
        eq = line.find("=")
        if eq < 0:
            util.eprint(f"vitals: config line {lineno}: expected key = value\n")
            raise BadConfig()
        key = _unquote(line[:eq].strip(" \t"))
        val_raw = line[eq + 1:].strip(" \t")
        val = _unquote(val_raw)
        if section in ("", "power"):
            if key in ("data_dir", "dir"):
                cfg.data_dir = _expand(val)
            elif key == "interval":
                cfg.interval = _to_u32(_num(val), 1, 3600)
            elif key == "fsync_seconds":
                cfg.fsync_seconds = _to_u32(_num(val), 1, 0xFFFFFFFF)
            elif key == "price_per_kwh":
                cfg.price_per_kwh = _num(val)
            elif key == "currency":
                cfg.currency = val
            elif key == "baseline_watts":
                cfg.baseline_watts = _num(val)
            elif key == "psu_efficiency":
                cfg.psu_efficiency = _num(val)
            elif key == "agent_coord_dir":
                cfg.agent_coord_dir = _expand(val)
            elif key == "cgroup_root":
                cfg.cgroup_root = val
            elif key == "jobs":
                cfg.jobs = val != "false"
            elif key == "style":
                cfg.style = val
            elif key == "mouse":
                cfg.mouse = val != "false"
            elif key == "mem_graphs":
                cfg.mem_graphs = val
            elif key == "btop_theme":
                cfg.btop_theme = _expand(val)
        elif section == "retention":
            d = _duration(val)
            if key == "raw":
                cfg.tiers.raw.retention = d
            elif key == "1m":
                cfg.tiers.m1.retention = d
            elif key == "15m":
                cfg.tiers.m15.retention = d
            elif key == "jobs":
                cfg.jobs_retention = d
        elif section == "cache":
            if key == "ttl":
                t = util.parse_duration(val)
                if t is None:
                    raise BadConfig()
                cfg.cache_ttl = t
        elif section == "api":
            if key == "socket":
                cfg.socket = _expand(val)
            elif key == "listen":
                cfg.listen = _parse_array(val_raw)
            elif key == "proc_args":
                cfg.proc_args = val
        elif section == "hosts":
            hosts.append(Host(key, val))
        elif section in ("plug", "power.plug"):
            if key == "type":
                cfg.plug.kind = val
            elif key == "url":
                cfg.plug.url = val
            elif key == "channel":
                cfg.plug.channel = _to_u32(_num(val), 0, 0xFFFFFFFF)
            elif key == "interval":
                cfg.plug.interval = _to_u32(_num(val), 1, 0xFFFFFFFF)
    if hosts:
        cfg.hosts = hosts
