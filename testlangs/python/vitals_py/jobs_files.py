"""Job summary files shared by the daemon and the CLI: JSON strings, month
names and the YYYY-MM.jsonl reader (jobs.zig helpers)."""
from __future__ import annotations

import os

from . import util

_ESC = {0x22: b'\\"', 0x5C: b"\\\\", 0x0A: b"\\n", 0x0D: b"\\r", 0x09: b"\\t"}
_TABLE: list[bytes] = []
for _c in range(256):
    if _c in _ESC:
        _TABLE.append(_ESC[_c])
    elif _c < 32:
        _TABLE.append(b"\\u%04x" % _c)
    else:
        _TABLE.append(bytes([_c]))


def json_str(b: bytearray, s: str | bytes) -> None:
    raw = s.encode("utf-8", "surrogateescape") if isinstance(s, str) else s
    b.append(0x22)
    if all(32 <= ch and ch not in (0x22, 0x5C) for ch in raw):
        b += raw
    else:
        b += b"".join(_TABLE[ch] for ch in raw)
    b.append(0x22)


MAX_MONTH_TS = 253_402_300_799


def _civil(days: int) -> tuple[int, int, int]:
    z = days + 719468
    era = z // 146097
    doe = z - era * 146097
    yoe = (doe - doe // 1460 + doe // 36524 - doe // 146096) // 365
    y = yoe + era * 400
    doy = doe - (365 * yoe + yoe // 4 - yoe // 100)
    mp = (5 * doy + 2) // 153
    d = doy - (153 * mp + 2) // 5 + 1
    m = mp + 3 if mp < 10 else mp - 9
    return (y + 1 if m <= 2 else y), m, d


def month_name(ts: int) -> str:
    y, m, _ = _civil(util.clamp(ts, 0, MAX_MONTH_TS) // 86400)
    return f"{y:04d}-{m:02d}"


def month_start(y: int, m: int) -> int:
    yy = y - 1 if m <= 2 else y
    era = yy // 400
    yoe = yy - era * 400
    mp = (m + 9) % 12
    doy = (153 * mp + 2) // 5
    doe = yoe * 365 + yoe // 4 - yoe // 100 + doy
    return (era * 146097 + doe - 719468) * 86400


def append_summaries(d: str, since: int, out: bytearray) -> None:
    """Append summary objects (comma-separated) that ended at or after `since`."""
    try:
        names = sorted(n for n in os.listdir(d) if len(n.encode()) == 13 and n.endswith(".jsonl"))
    except OSError:
        names = []
    since_month = month_name(since)
    first = True
    for name in names:
        if name[:7] < since_month:
            continue
        try:
            data = util.read_file(f"{d}/{name}", 256 << 20)
        except OSError:
            continue
        for line in data.split(b"\n"):
            if len(line) < 2 or line[0] != 0x7B or line[-1] != 0x7D:
                continue
            e = line.find(b'"end":')
            if e < 0:
                continue
            k = e + 6
            while k < len(line) and (48 <= line[k] <= 57 or line[k] == 45):
                k += 1
            txt = line[e + 6:k]
            try:
                end = int(txt)
            except ValueError:
                continue
            if txt.startswith(b"--") or end > util.I64_MAX or end < util.I64_MIN or b"-" in txt[1:]:
                continue
            if end < since:
                continue
            if not first:
                out.append(0x2C)
            first = False
            out += line


# Why there are no jobs, as the TUI jobs view and `vitals jobs` say it.
MSG_OFF = "job tracking is off on this host (jobs = false in its vitals config)"
"""Job tracking is off in the daemon's config."""
MSG_OLD = "this host's vitals daemon does not track agent-coord jobs (an older version)"
"""The daemon predates job tracking on this OS (no `jobs` info key)."""
MSG_NO_AGENT_COORD = "agent-coord not found on this host (no state.json): no jobs to track"
"""No agent-coord state on the host: agent-coord is optional."""
