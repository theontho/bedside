# Agent instructions for bedside

## testlangs/ is moving out: don't work on it

The language shootout (`testlangs/`, `tools/shootout/`, `docs/SHOOTOUT.md`,
`docs/shootout/`, the parity reports and the shootout pages in `site/`) now
lives in its own repository,
[theontho/bedside-testlangs](https://github.com/theontho/bedside-testlangs),
copied with its full history on 2026-12-11. Once the pending Windows
testlangs pull request is merged here and ported there, `testlangs/` will be
removed from this repository and its history, so that bedside holds only the
Rust program.

Until then:

- **Don't take issues, tasks or fixes in `testlangs/` or the shootout files
  unless the person asking names them explicitly** (for example "fix the Go
  port" or "update the shootout data"). A general request ("work the issue
  queue", "fix the failing tests", "clean up the repo", "update the docs")
  does not include them: skip testlangs issues and say you skipped them.
- Don't change `testlangs/` as a side effect of other work: no refactors,
  formatting, dependency bumps, renames or doc sweeps reaching into it. If a
  change to bedside seems to need one, stop and ask.
- New shootout work goes to bedside-testlangs, not here.
- Failures in the `testlangs` CI workflow don't block bedside pull requests
  that don't touch `testlangs/`.
