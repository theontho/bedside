# Agent instructions for bedside

## The language shootout lives in bedside-testlangs

The other implementations (`testlangs/`), the measurement scripts
(`tools/shootout/`) and the parity harness moved to their own repository,
[theontho/bedside-testlangs](https://github.com/theontho/bedside-testlangs),
with their full history. This repository holds only the Rust program, plus
the shootout's results: the write-ups (`docs/SHOOTOUT.md`,
`docs/SHOOTOUT-WINDOWS.md`, `docs/PARITY.md`, `docs/COMPARISON.md`,
`docs/BENCHMARKS.md`), the data (`docs/shootout/`) and the website's
shootout pages in `site/`.

- Work on the ports, the harness or the measurement scripts goes to
  bedside-testlangs, not here. A new measurement round lands its data and
  site changes here.
- Shootout results here (the write-ups, `docs/shootout/`, the site's
  shootout pages) are ordinary docs: keep them accurate when bedside
  changes, like any other. Change bedside-testlangs only when the task
  is about the ports, the harness or the scripts, or the owner asks.
- bedside no longer keeps its file formats, wire protocol or output
  compatible with the ports; nothing here has to match them.
- Paths like `testlangs/<lang>/...` and `tools/shootout/...` in the results
  documents refer to bedside-testlangs. The Rust port's development notes
  (build, size, footprint and storage measured against Zig) are in
  bedside-testlangs at `testlangs/rust/docs/DEV-NOTES.md`.

## Adding new hardware or OS support

When adding or upgrading support for a hardware platform, SoC, GPU/NPU,
laptop/SBC, or OS, read and follow the repo skill at
`.agents/skills/add-platform-support/SKILL.md` (and
`docs/PLATFORM-SUPPORT.md`). It defines bedside's target parity bar,
engineering taste (unprivileged first, no fabricated zeros/proxies, honest
`≈` estimates, read-only tiered helpers, iStat-grade sensor naming), hardware
probes, and pre-push review checklist.
