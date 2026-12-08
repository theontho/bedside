# vitals-legacy: the original Python vitals

The first version of vitals: one Python 3 script with no dependencies,
written in a Claude Code session on 2026-12-06 after the question "btop is
nice, but too wide for a phone in portrait: what would look good on a phone
terminal?" It showed CPU (total and per core), RAM, GPU and VRAM, power and
network, reflowing from one column on a phone to two on a desktop. The
native daemon, store and TUI in this repo grew out of it the same day.

Kept here for history and for comparison with the native versions. It is
unchanged apart from its name: it was installed as `vitals` until the Rust
implementation took that name, and is now `vitals-legacy` (file, usage line
and error messages).

- Linux: /proc and sysfs; NVIDIA through NVML (falls back to nvidia-smi);
  AMD through sysfs; CPU package power from RAPL when readable.
- macOS (Apple Silicon): needs `macmon` (`brew install macmon`), no sudo.
- No history and no daemon: it samples while it runs.

Run: `python3 testlangs/python/original/vitals-legacy [interval_seconds]`
(default 2; q quits). Install:

```sh
install -m 0755 testlangs/python/original/vitals-legacy ~/.local/bin/vitals-legacy
```
