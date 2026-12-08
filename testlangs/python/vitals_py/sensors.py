"""Sensor list for the sensors panel (sensors.zig): every temperature, fan,
voltage, current and power reading the host exposes, grouped, plus battery
details. Read on demand (an `n` request) and throttled; a few readings are
also stored as series by the collectors (t.board, fan.N, batt.w). The text
format is in docs/PROTOCOL.md (`n` / `N`)."""
from __future__ import annotations

import math
import os
from dataclasses import dataclass

from .util import mono_ns, utf8_prefix, zfmt

# display order; unknown groups sort last
GROUPS = ("cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage", "current")
_GROUP_RANK = {g: i for i, g in enumerate(GROUPS)}


def group_rank(g: str) -> int:
    return _GROUP_RANK.get(g, len(GROUPS))


@dataclass
class Entry:
    group: str = ""
    label: str = ""
    unit: str = ""  # C rpm V A W % mAh Wh min cycles, or "" (text)
    value: float | None = None
    max: float | None = None  # meter bound: fan max rpm, critical temperature, design capacity
    text: str = ""  # non-numeric value (battery state)


def _field(s: str) -> str:
    if "\t" in s or "\n" in s or "\r" in s:
        return s.replace("\t", " ").replace("\n", " ").replace("\r", " ")
    return s


def fmt_val(unit: str, v: float) -> str:
    if unit in ("V", "A"):
        return zfmt(v, 3)
    if unit in ("W", "C"):
        return zfmt(v, 2)
    return zfmt(v, 0)


def write_row(out: bytearray, group: str, label: str, unit: str, value: float | None, mx: float | None) -> None:
    """group TAB label TAB unit TAB value [TAB max]; nothing when the value is missing."""
    if value is None or not math.isfinite(value):
        return
    s = f"{_field(group)}\t{_field(label)}\t{_field(unit)}\t{fmt_val(unit, value)}"
    if mx is not None and math.isfinite(mx) and mx > 0:
        s += "\t" + fmt_val(unit, mx)
    out += s.encode("utf-8", "surrogateescape") + b"\n"


def write_text(out: bytearray, group: str, label: str, text: str) -> None:
    """A text value (unit empty): "battery TAB State TAB TAB charging"."""
    out += f"{_field(group)}\t{_field(label)}\t\t{_field(text)}\n".encode("utf-8", "surrogateescape")


def _parse_float(s: str) -> float | None:
    """std.fmt.parseFloat: decimal or inf/nan words; no surrounding space."""
    if not s or s != s.strip() or "_" in s:
        return None
    try:
        return float(s)
    except ValueError:
        return None


def parse(text: str, limit: int) -> list[Entry]:
    """An `N` payload: header lines up to an empty line, then rows."""
    lines = text.split("\n")
    i = 0
    while i < len(lines):
        if lines[i] == "":
            i += 1
            break
        i += 1
    out: list[Entry] = []
    for line in lines[i:]:
        if len(out) == limit:
            break
        if not line:
            continue
        f = line.split("\t")
        if len(f) < 4:
            continue
        e = Entry(group=f[0], label=f[1], unit=f[2])
        x = _parse_float(f[3])
        e.value = x if x is not None and math.isfinite(x) else None
        if e.value is None:
            e.text = f[3]
        if len(f) > 4:
            e.max = _parse_float(f[4])
        out.append(e)
    return out


# ---------------------------------------------------------------- battery

@dataclass
class Battery:
    pct: float | None = None
    state: str = ""  # charging, discharging, full, not charging, on AC
    cycles: float | None = None
    design_cycles: float | None = None
    health: float | None = None  # % of design capacity
    full_mah: float | None = None
    design_mah: float | None = None
    full_wh: float | None = None
    design_wh: float | None = None
    watts: float | None = None  # + charging, - discharging
    volts: float | None = None
    amps: float | None = None
    temp: float | None = None
    minutes: float | None = None  # to empty (discharging) or to full (charging)
    adapter_w: float | None = None

    def write(self, out: bytearray) -> None:
        g = "battery"
        write_row(out, g, "Charge", "%", self.pct, 100)
        if self.state:
            write_text(out, g, "State", self.state)
        write_row(out, g, "Health", "%", self.health, 100)
        write_row(out, g, "Cycles", "cycles", self.cycles, self.design_cycles)
        write_row(out, g, "Full charge", "mAh", self.full_mah, self.design_mah)
        write_row(out, g, "Full charge", "Wh", self.full_wh, self.design_wh)
        write_row(out, g, "Power", "W", self.watts, None)
        write_row(out, g, "Voltage", "V", self.volts, None)
        write_row(out, g, "Current", "A", self.amps, None)
        write_row(out, g, "Temperature", "C", self.temp, None)
        write_row(out, g, "Time to full" if self.watts is not None and self.watts > 0 else "Time left", "min", self.minutes, None)
        write_row(out, g, "Adapter", "W", self.adapter_w, None)


def parse_uevent(text: str) -> Battery:
    """Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines)."""
    b = Battery()
    st = ""
    en_now: float | None = None
    ch_now: float | None = None
    cur: float | None = None
    pw: float | None = None

    def sc(x: float | None, d: float) -> float | None:
        return None if x is None else x / d

    for line in text.split("\n"):
        eq = line.find("=")
        if eq < 0 or not line.startswith("POWER_SUPPLY_"):
            continue
        k = line[13:eq]
        v = line[eq + 1:]
        x = _parse_float(v)
        if k == "STATUS":
            st = v
        elif k == "CAPACITY":
            b.pct = x
        elif k == "CYCLE_COUNT":
            b.cycles = x
        elif k == "ENERGY_FULL":
            b.full_wh = sc(x, 1e6)
        elif k == "ENERGY_FULL_DESIGN":
            b.design_wh = sc(x, 1e6)
        elif k == "ENERGY_NOW":
            en_now = sc(x, 1e6)
        elif k == "CHARGE_FULL":
            b.full_mah = sc(x, 1e3)
        elif k == "CHARGE_FULL_DESIGN":
            b.design_mah = sc(x, 1e3)
        elif k == "CHARGE_NOW":
            ch_now = sc(x, 1e3)
        elif k == "POWER_NOW":
            pw = sc(x, 1e6)
        elif k == "CURRENT_NOW":
            cur = sc(x, 1e6)
        elif k == "VOLTAGE_NOW":
            b.volts = sc(x, 1e6)
        elif k == "TEMP":
            b.temp = sc(x, 10)
    b.state = {"Charging": "charging", "Discharging": "discharging", "Full": "full",
               "Not charging": "not charging"}.get(st, "")
    sign = -1.0 if b.state == "discharging" else 1.0
    if pw is None and cur is not None and b.volts is not None:
        pw = cur * b.volts
    if pw is not None:
        b.watts = sign * abs(pw)
    if cur is not None:
        b.amps = sign * abs(cur)
    if b.full_wh is not None and b.design_wh is not None and b.design_wh > 0:
        b.health = 100 * b.full_wh / b.design_wh
    elif b.full_mah is not None and b.design_mah is not None and b.design_mah > 0:
        b.health = 100 * b.full_mah / b.design_mah
    w = b.watts
    if w is not None and abs(w) > 0.05:
        if en_now is not None:
            full = b.full_wh if b.full_wh is not None else en_now
            b.minutes = 60 * (en_now if w < 0 else max(full - en_now, 0)) / abs(w)
        elif ch_now is not None and b.amps is not None and abs(b.amps) > 0.001:
            a = b.amps
            fullq = b.full_mah if b.full_mah is not None else ch_now
            b.minutes = 60 * (ch_now if a < 0 else max(fullq - ch_now, 0)) / 1000 / abs(a)
    if not b.state and b.pct is None:
        return Battery()
    return b


def _read_small(path: str, n: int = 64) -> str | None:
    """sys.readSmall: the file's first bytes, trailing newline/space trimmed."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC)
    except OSError:
        return None
    try:
        data = os.read(fd, n)
    except OSError:
        return None
    finally:
        os.close(fd)
    return data.decode("utf-8", "surrogateescape").strip(" \t\r\n")


def linux_battery() -> Battery | None:
    """The first power_supply of type Battery (uevent)."""
    root = "/sys/class/power_supply"
    try:
        names = os.listdir(root)
    except OSError:
        return None
    for name in names:
        if _read_small(f"{root}/{name}/type", 32) != "Battery":
            continue
        try:
            fd = os.open(f"{root}/{name}/uevent", os.O_RDONLY | os.O_CLOEXEC)
        except OSError:
            continue
        try:
            text = os.pread(fd, 2048, 0).decode("utf-8", "surrogateescape")
        except OSError:
            continue
        finally:
            os.close(fd)
        b = parse_uevent(text)
        if b.pct is not None or b.state:
            return b
    return None


# ---------------------------------------------------------------- Linux hwmon

def chip_group(name: str) -> str:
    """Group of an hwmon chip by its driver name."""
    sw = name.startswith
    if name in ("k10temp", "zenpower", "coretemp", "cpu_thermal") or sw("x86_pkg"):
        return "cpu"
    if name in ("amdgpu", "radeon", "nouveau", "i915", "xe"):
        return "gpu"
    if name in ("nvme", "drivetemp"):
        return "drives"
    if name in ("spd5118", "jc42"):
        return "memory"
    if sw("BAT") or name == "battery":
        return "battery"
    if (sw("nct") or sw("it8") or sw("w83") or sw("f71") or sw("asus") or name in ("gigabyte_wmi", "dell_smm", "thinkpad")
            or sw("applesmc")):
        return "board"
    return "other"


def is_board_chip(name: str) -> bool:
    return chip_group(name) == "board"


TEMP, FAN, IN, CURR, POWER = range(5)
KIND_PREFIX = ("temp", "fan", "in", "curr", "power")
KIND_UNIT = ("C", "rpm", "V", "A", "W")
KIND_DIV = (1000.0, 1.0, 1000.0, 1000.0, 1e6)


def _zig_u32(s: str) -> int | None:
    t = s[1:] if s[:1] == "+" else s
    if not t or not t.isascii() or not all(c.isdigit() or c == "_" for c in t) or t[0] == "_" or t[-1] == "_" or "__" in t:
        return None
    v = int(t.replace("_", ""))
    return v if v < 1 << 32 else None


def hwmon_file(name: str) -> tuple[int, int] | None:
    """"temp3_input" -> (TEMP, 3); also power1_average."""
    us = name.find("_")
    if us < 0:
        return None
    suffix = name[us + 1:]
    if suffix != "input" and suffix != "average":
        return None
    for k, p in enumerate(KIND_PREFIX):
        if not name.startswith(p):
            continue
        digits = name[len(p):us]
        if not digits:
            continue
        n = _zig_u32(digits)
        if n is None:
            continue
        # power: prefer *_input, *_average only when no input exists (checked by the caller)
        if suffix != "input" and k != POWER:
            return None
        return k, n
    return None


def plausible(kind: int, v: float) -> bool:
    """A plausible reading (absent sensors report 0, -273 or huge values)."""
    if kind == TEMP:
        return -40 < v < 200 and v != 0
    if kind == FAN:
        return 0 <= v < 30000
    if kind == IN:
        return -100 < v < 1000
    if kind == CURR:
        return -1000 < v < 1000
    return 0 <= v < 5000


class Item:
    __slots__ = ("fd", "kind", "group", "label", "max", "slow", "board", "stored", "value")

    def __init__(self, fd: int, kind: int, group: str) -> None:
        self.fd = fd
        self.kind = kind
        self.group = group
        self.label = ""
        self.max: float | None = None
        self.slow = False  # nvme / drivetemp: device commands, every 10 s
        self.board = False
        self.stored = False  # read periodically by the collector (t.board, fan.N)
        self.value: float | None = None


def _sort_key_numeric(name: str) -> tuple[int, bytes]:
    b = name.encode("utf-8", "surrogateescape")
    return len(b), b


def _parse_zfloat(s: str) -> float | None:
    return _parse_float(s)


class Hwmon:
    """Every hwmon reading (Linux), re-scanned with the collector's rescan,
    read on demand at most every 2 s (drive sensors every 10 s)."""

    def __init__(self, root: str = "/sys/class/hwmon") -> None:
        self.root = root
        self.items: list[Item] = []
        self.scan_ns = 0
        self.read_ns = 0
        self.slow_ns = 0

    def close(self) -> None:
        for it in self.items:
            try:
                os.close(it.fd)
            except OSError:
                pass
        self.items = []

    def scan(self) -> None:
        self.close()
        try:
            names = os.listdir(self.root)
        except OSError:
            return
        # sys.DirIter skips . and ..; Zig keeps at most 64 chips, 15-byte names
        names = [n[:15] for n in names][:64]
        # hwmonN in numeric order, so the list order is stable
        names.sort(key=_sort_key_numeric)
        for hw in names:
            self._scan_chip(hw)

    def _scan_chip(self, hw: str) -> None:
        root = self.root
        chip_raw = _read_small(f"{root}/{hw}/name", 64)
        if chip_raw is None:
            return
        chip = chip_raw
        group = chip_group(chip)
        # a drive's sensors are named after the drive (nvme0, sda)
        if chip == "nvme":
            try:
                t = os.readlink(f"{root}/{hw}/device")[:256]
            except OSError:
                t = ""
            if t:
                base = t[t.rfind("/") + 1:]
                if base.startswith("nvme"):
                    chip = base[:64]
        elif chip == "drivetemp":
            try:
                disks = os.listdir(f"{root}/{hw}/device/block")
            except OSError:
                disks = []
            if disks:
                chip = disks[0][:64]
        d = f"{root}/{hw}"
        try:
            ents = os.listdir(d)
        except OSError:
            ents = []
        files: list[tuple[int, int, int, str]] = []
        for f in ents:
            if len(files) == 128 or len(f.encode("utf-8", "surrogateescape")) >= 24:
                continue
            hf = hwmon_file(f)
            if hf is None:
                continue
            # *_input before *_average of the same sensor
            files.append((hf[0], hf[1], 0 if f.endswith("_input") else 1, f))
        files.sort()
        prev: tuple[int, int, int, str] | None = None
        for ent in files:
            kind, n, _, f = ent
            # power: skip *_average when *_input of the same sensor exists
            if kind == POWER and f.endswith("_average") and prev is not None and prev[0] == POWER and prev[1] == n:
                prev = ent
                continue
            prev = ent
            try:
                fd = os.open(f"{d}/{f}", os.O_RDONLY | os.O_CLOEXEC)
            except OSError:
                continue
            if kind == FAN and group != "gpu":
                g = "fans"
            elif kind == IN:
                g = group if group == "gpu" else "voltage"
            elif kind == CURR:
                g = group if group == "gpu" else "current"
            else:
                g = group
            item = Item(fd, kind, g)
            item.board = group == "board" and kind == TEMP
            item.slow = group == "drives"
            item.stored = item.board or (kind == FAN and g == "fans")
            pre = KIND_PREFIX[kind]
            lab = _read_small(f"{d}/{pre}{n}_label", 64)
            if lab is not None:
                text = f"{chip} {lab}" if lab else chip
            else:
                text = f"{chip} {pre}{n}"
            if len(text.encode("utf-8", "surrogateescape")) > 64:
                text = chip  # Zig's 64-byte bufPrint fails over to the chip name
            item.label = utf8_prefix(text.encode("utf-8", "surrogateescape"), 64).decode("utf-8", "surrogateescape")
            div = KIND_DIV[kind]
            max_name = "crit" if kind == TEMP else ("cap" if kind == POWER else "max")
            ms = _read_small(f"{d}/{pre}{n}_{max_name}", 32)
            if ms is not None:
                m = _parse_float(ms)
                if m is not None and m > 0:
                    item.max = m / div
            self.items.append(item)

    def refresh_all(self, now_ns: int) -> None:
        """Read every item for the panel (scan first if needed), at most every
        2 s; drive sensors (device commands) at most every 10 s."""
        if self.scan_ns == 0:
            self.scan()
            self.scan_ns = now_ns
        if self.read_ns != 0 and now_ns - self.read_ns < 2_000_000_000:
            return
        self.read_ns = now_ns
        slow = self.slow_ns == 0 or now_ns - self.slow_ns >= 10_000_000_000
        if slow:
            self.slow_ns = now_ns
        for it in self.items:
            if it.slow and not slow and it.value is not None:
                continue
            _read_item(it)

    def refresh_stored(self) -> None:
        """Read only the items kept as series (board temperatures, fans)."""
        for it in self.items:
            if it.stored:
                _read_item(it)

    def value_at(self, i: int) -> float | None:
        return self.items[i].value if i < len(self.items) else None

    def write(self, out: bytearray) -> None:
        for it in self.items:
            write_row(out, it.group, it.label, KIND_UNIT[it.kind], it.value, it.max)

    def board_max(self) -> float | None:
        """Hottest motherboard temperature (t.board), from the last refresh."""
        m: float | None = None
        for it in self.items:
            if it.board and it.value is not None:
                m = it.value if m is None else max(m, it.value)
        return m


def _read_item(it: Item) -> None:
    try:
        s = os.pread(it.fd, 32, 0)
    except OSError:
        it.value = None
        return
    x = _parse_float(s.decode("ascii", "replace").strip(" \n"))
    if x is None:
        it.value = None
        return
    v = x / KIND_DIV[it.kind]
    it.value = v if plausible(it.kind, v) else None


# ---------------------------------------------------------------- macOS SMC keys

def smc_group(key: str) -> tuple[str, str] | None:
    """(group, label prefix) of an Apple Silicon SMC key; labels keep the raw key."""
    if len(key) != 4:
        return None
    k0, k1 = key[0], key[1]
    if k0 == "T":
        if key[2:] == "0P" and k1 == "s":
            return "other", "Palm rest"
        return {
            "p": ("cpu", "P-core"), "e": ("cpu", "E-core"), "C": ("cpu", "CPU"),
            "g": ("gpu", "GPU"), "G": ("gpu", "GPU"), "m": ("memory", "Memory"),
            "s": ("soc", "SoC"), "S": ("soc", "SoC"), "B": ("battery", "Battery"),
            "H": ("drives", "SSD"), "a": ("other", "Airflow"), "W": ("other", "Wi-Fi"),
        }.get(k1, ("other", ""))
    if k0 == "P":
        return "power", {"PSTR": "System total", "PDTR": "DC in", "PPBR": "Battery", "PDBR": "Display",
                         "PBwo": "Display"}.get(key, "")
    if k0 == "V":
        return "voltage", "DC in" if key == "VD0R" else ""
    if k0 == "I":
        return "current", "DC in" if key == "ID0R" else ""
    return None


_ = mono_ns
