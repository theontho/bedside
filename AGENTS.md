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
- **Don't take shootout issues or tasks unless the person asking names them
  explicitly** (for example "update the shootout data"). A general request
  ("work the issue queue", "clean up the repo", "update the docs") does not
  include them: skip them and say you skipped them.
- Paths like `testlangs/<lang>/...` and `tools/shootout/...` in the results
  documents refer to bedside-testlangs.
