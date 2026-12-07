"""Series registry, samples and naming conventions (units, thresholds)."""
from __future__ import annotations

import math

from .codec import MISSING


class Registry:
    """Ordered (name, scale) list; ids are positions. `generation` bumps on add."""

    __slots__ = ("names", "scales", "index", "generation")

    def __init__(self) -> None:
        self.names: list[str] = []
        self.scales: list[int] = []
        self.index: dict[str, int] = {}
        self.generation = 0

    def count(self) -> int:
        return len(self.names)

    def find(self, name: str) -> int | None:
        return self.index.get(name)

    def add(self, name: str, scale: int) -> int:
        i = self.index.get(name)
        if i is not None:
            return i
        i = len(self.names)
        self.names.append(name)
        self.scales.append(scale)
        self.index[name] = i
        self.generation = (self.generation + 1) & 0xFFFFFFFF
        return i

    def get(self, i: int) -> tuple[str, int]:
        return self.names[i], self.scales[i]


class Sample:
    """One value per registry id (MISSING when not measured)."""

    __slots__ = ("t", "vals")

    def __init__(self) -> None:
        self.t = 0
        self.vals: list[int] = []

    def reset(self, n: int, t: int) -> None:
        v = self.vals
        if len(v) != n:
            del v[n:]
            v.extend([MISSING] * (n - len(v)))
        for i in range(n):
            v[i] = MISSING
        self.t = t

    def set(self, i: int, v: int) -> None:
        vals = self.vals
        if i >= len(vals):
            vals.extend([MISSING] * (i + 1 - len(vals)))
        vals[i] = v

    def set_f(self, i: int, scale: int, v: float) -> None:
        """stored = round(v * scale), clamped to +-2e9; non-finite values are skipped."""
        if not math.isfinite(v):
            return
        x = v * scale
        if x > 2e9:
            x = 2e9
        elif x < -2e9:
            x = -2e9
        # Zig @round: half away from zero
        a = abs(x)
        f = math.floor(a)
        r = f + 1 if a - f >= 0.5 else f
        self.set(i, int(r) if x >= 0 else -int(r))

    def get(self, i: int) -> int:
        return self.vals[i] if i < len(self.vals) else MISSING


# ---------------------------------------------------------------- units

PCT, MIB, KIBPS, WATTS, CELSIUS, COUNT, MHZ, LOAD, RATIO, MBYTES, RPM, NONE = range(12)


def unit_of(name: str) -> int:
    sw = name.startswith
    ew = name.endswith
    if sw("p.") or name == "batt.w":
        return WATTS
    if sw("fan."):
        return RPM
    if sw("t.") or ew(".temp"):
        return CELSIUS
    if sw("n.") and (ew(".rxtot") or ew(".txtot")):
        return MIB
    if name == "cpu.mhz":
        return MHZ
    if sw("n.") or (sw("d.") and (ew(".r") or ew(".w"))):
        return KIBPS
    if sw("d.") and ew(".u"):
        return PCT
    if sw("mem.") or sw("swap.used") or sw("swap.total") or sw("zram.") or name == "arc.size":
        return MIB
    if sw("g") and (ew(".mem") or ew(".memt")):
        return MIB
    if sw("g") and (ew(".pw") or ew(".pl")):
        return WATTS
    if sw("g") and ew(".t"):
        return CELSIUS
    if sw("g") and (ew(".sm") or ew(".mclk")):
        return MHZ
    if name in ("load1", "load5", "load15"):
        return LOAD
    if sw("cpu") or sw("c.") or sw("psi.") or name == "arc.hit" or ew(".u") or ew(".mu") or name == "batt":
        return PCT
    return COUNT


def unit_suffix(u: int) -> str:
    return {PCT: "%", MIB: "MiB", KIBPS: "KiB/s", WATTS: "W", CELSIUS: "C", MHZ: "MHz", MBYTES: "MB", RPM: "rpm"}.get(u, "")


def default_threshold(name: str) -> float | None:
    if name == "cpu":
        return 90
    if name == "t.cpu":
        return 85
    if name.startswith("g") and name.endswith(".t"):
        return 80
    if name.startswith("g") and name.endswith(".u"):
        return 90
    if name.startswith("psi.mem"):
        return 10
    if name.startswith("psi.io"):
        return 20
    if name.startswith("d.") and name.endswith(".u"):
        return 90
    return None
