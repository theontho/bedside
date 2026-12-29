# `bedside` Agent Eval Harness

Lightweight, reproducible evaluation harness built from recurring real-world
agent failures in `bedside` (strict Clippy & feature matrix regressions,
cross-platform `cfg(unix)`/`cfg(windows)` traps, >1,000 LOC module bloat,
Windows PowerShell 5.1 SSH quoting & file locks, perf optimization tradeoffs,
public-repo privacy hygiene, release overflow / parser safety, and
`tools/verify.sh` / `tools/deploy.sh` workflow hygiene).

## Layout

- `config.json` — editable paths to the repo's `AGENTS.md`, skills directories,
  copied tool scripts, optional `system_overlay.md`, default `agy` model, and
  concurrency.
- `cases.json` — structured eval cases (prompt, minimal sandbox fixtures, and
  deterministic grading checks).
- `fixtures/` — larger starter fixture files referenced from `cases.json`.
- `run_eval.py` — standalone Python 3.10+ (stdlib only) parallel runner and
  deterministic grader.
- `results/` — saved JSON scoreboards (`baseline.json`, `final.json`, etc.).

## Quick Start

Run the full suite with the default model (`gemini-4-carbon-high`, 4 workers):

```sh
python3 evals/agent-eval/run_eval.py --tag baseline
```

Run a subset of cases while iterating:

```sh
python3 evals/agent-eval/run_eval.py --tag iter1 --case cross-platform-cfg-trap --case module-size-1000-loc
```

Compare two runs:

```sh
python3 evals/agent-eval/run_eval.py --compare baseline final
```

Keep temporary sandboxes for debugging a failure:

```sh
python3 evals/agent-eval/run_eval.py --tag debug --case perf-without-tradeoffs --keep-tmp
```

## Iterating on `AGENTS.md`, Skills, and Tools

1. Edit `AGENTS.md`, `.agents/skills/**`, `tools/**`, or optionally
   `evals/agent-eval/system_overlay.md`.
2. Re-run `python3 evals/agent-eval/run_eval.py --tag iter1`. Each case runs in
   a fresh temporary sandbox populated with the repository's current `AGENTS.md`,
   skills, and tool scripts, so changes take effect immediately.
3. Add or edit cases in `evals/agent-eval/cases.json`. Keep prompts realistic
   and free of hints, and keep all committed fixtures and results free of
   private hostnames, personal paths, or secrets.

> **Isolation note:** `run_eval.py` sandboxes XDG/`BEDSIDE_*` env vars and shadows host service managers (`systemctl`, `launchctl`, `bedside`), but runs with host permissions disabled (`--dangerously-skip-permissions`). Execute unattended suites inside a disposable VM/container for strong OS isolation.
