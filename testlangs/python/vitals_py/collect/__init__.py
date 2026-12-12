"""Platform collector selection.

Contract (both platforms):
    Collector(reg: Registry)            registers series lazily in `reg`
    .sample(s: Sample) -> None          fills s (s.reset() was called by the caller)
    .info(out: bytearray) -> None       appends `key=value\\n` info lines (PROTOCOL.md "Info keys")
    .close() -> None                    releases OS resources
    prof_names: list[str], prof_ns: list[int]   per-phase timing for bench-sample
"""
from __future__ import annotations

from typing import Any

from .. import util


def Collector(reg: Any) -> Any:  # noqa: N802 (factory named like the Zig type)
    if util.IS_LINUX:
        from .linux import Linux
        return Linux(reg)
    if util.IS_MACOS:
        from .macos import Mac
        return Mac(reg)
    if util.IS_WINDOWS:
        from .windows import Windows
        return Windows(reg)
    raise SystemExit("vitals: supports Linux, macOS and Windows")
