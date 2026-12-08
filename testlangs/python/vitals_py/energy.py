"""Whole-machine ("wall") power from recorded series (TUI cost line, summary, export).

  1. p.wall (smart plug)                    -> measured at the wall
  2. p.sys  (macOS battery controller)      -> whole machine, DC side
  3. (parts + baseline_watts) / psu_efficiency, parts = p.apu, or
     p.cpu + p.gpu + p.ane + p.dram, or p.pkg + every gN.pw / aN.pw.
"""
from __future__ import annotations

from collections.abc import Callable, Iterable
from dataclasses import dataclass

PLUG, SYSTEM, ESTIMATE = "plug", "system", "estimate"


@dataclass
class Params:
    baseline_watts: float = 30.0
    psu_efficiency: float = 0.9


@dataclass
class Wall:
    w: float
    method: str


def wall(get: Callable[[str], float | None], names: Iterable[str], p: Params) -> Wall | None:
    """`get(name)` gives the real value of a series or None."""
    w = get("p.wall")
    if w is not None:
        return Wall(w, PLUG)
    w = get("p.sys")
    if w is not None:
        return Wall(w, SYSTEM)
    parts: float | None = None
    w = get("p.apu")
    if w is not None:
        parts = w
    else:
        w = get("p.cpu")
        if w is not None:
            parts = w + (get("p.gpu") or 0.0) + (get("p.ane") or 0.0) + (get("p.dram") or 0.0)
        else:
            w = get("p.pkg")
            if w is not None:
                parts = w
            for n in names:
                if not is_gpu_power(n):
                    continue
                g = get(n)
                if g is not None:
                    parts = (parts or 0.0) + g
    if parts is None:
        return None
    return Wall((parts + p.baseline_watts) / max(p.psu_efficiency, 0.1), ESTIMATE)


def is_gpu_power(n: str) -> bool:
    """gN.pw (NVIDIA) and aN.pw (discrete AMD)."""
    if len(n) < 5 or n[0] not in "ga" or not ("0" <= n[1] <= "9"):
        return False
    return n.endswith(".pw")


FIXED = ("p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg")


def inputs(names: Iterable[str]) -> list[str]:
    return [n for n in names if is_gpu_power(n) or n in FIXED]


def method_text(m: str) -> str:
    return {PLUG: "measured at the wall (smart plug)",
            SYSTEM: "whole machine (battery controller)",
            ESTIMATE: "estimated: (measured parts + baseline) / PSU efficiency"}[m]
