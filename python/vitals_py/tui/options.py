"""TUI command-line options (main.zig's tui.Options)."""
from __future__ import annotations

from dataclasses import dataclass


@dataclass
class Options:
    dump_ansi: bool = False
    dump_spec: str | None = None
    dump_zoom: int = 0
    dump_jobs: bool = False
    style_override: str | None = None
    privacy: int = 0
    fleet_start: bool = False
    dump_keys: str | None = None
    dump_scroll: int | None = None
    no_mouse: bool = False
