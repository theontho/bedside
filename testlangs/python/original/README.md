# vitals (Python): the original

The first version of vitals: one Python 3 script with no dependencies,
written in a Claude Code session on 2026-12-06 after the question "btop is
nice, but too wide for a phone in portrait: what would look good on a phone
terminal?" It showed CPU (total and per core), RAM, GPU and VRAM, power and
network, reflowing from one column on a phone to two on a desktop. The
native daemon, store and TUI in this repo grew out of it the same day.

Kept here unchanged, for history and for comparison with the native
versions (Zig here; Rust, Odin and C ports elsewhere).

- Linux: /proc and sysfs; NVIDIA through NVML (falls back to nvidia-smi);
  AMD through sysfs; CPU package power from RAPL when readable.
- macOS (Apple Silicon): needs `macmon` (`brew install macmon`), no sudo.
- No history and no daemon: it samples while it runs.

Run: `python3 testlangs/python/original/vitals [interval_seconds]` (default 2; q quits).
