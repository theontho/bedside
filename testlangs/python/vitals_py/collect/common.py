"""Helpers shared by the macOS and Linux collectors."""
from __future__ import annotations

import math

from ..util import round_half_away


def sig(v: float, digits: int) -> float:
    """Round to `digits` significant figures (parse.zig `sig`)."""
    if not (v > 0):
        return 0.0
    mag = math.floor(math.log10(v)) + 1
    p = math.pow(10.0, mag - digits)
    if p <= 1:
        return round_half_away(v)
    return round_half_away(v / p) * p


def agent_kind(comm: str) -> int | None:
    """Agent process classification from comm: 0 claude, 1 codex, 2 node."""
    if comm == "claude":
        return 0
    # Claude Code's native binary is named after its version (e.g. 2.1.3)
    if comm and comm.count(".") == 2 and all(ch == "." or "0" <= ch <= "9" for ch in comm):
        return 0
    if comm == "codex":
        return 1
    if comm == "node" or comm.startswith("node-"):
        return 2
    return None
