# Coding agents

bedside follows the coding agents on the host: Claude Code, Codex, Pi
(and oh-my-pi), GitHub Copilot CLI, Antigravity (`agy`), Grok Build and OpenCode. From the session
logs each agent already writes (nothing needs a provider login or a web
request) it records tokens per minute (input, output, cache read and write,
reasoning) and an estimated cost as series (`tok.*`), active sessions
(`ses.*`) and Codex's plan-limit use (`lim.*`), and keeps a per-day table by
agent, model and repository. The `a` view and `bedside agents --live` list the
running sessions with their repository, model, state, CPU, memory and tokens.
Logs are read incrementally (only appended bytes, newest first, at most
`read_kib` per 5 s pass), and only the logs the system reports as changed
(inotify on Linux, FSEvents and kqueue on macOS; polling on Windows and network
filesystems) are looked at, so idle cost stays near zero. Credential files next
to the logs are never opened. OpenCode keeps its sessions in SQLite
(`~/.local/share/opencode/opencode.db`): bedside reads it read-only with the
`sqlite3` shell (part of macOS, and packaged on every Linux distribution; no
library is linked in), in the background and only when the database changed,
selecting token counts, cost, model, session directory and title, never
message text. Without `sqlite3` OpenCode is simply not tracked.
`agents = false` turns this off.

The `agents` Cargo feature builds this in (docs/FEATURES.md); `agents =
false` in the config, or `[agents] enabled = false`, turns it off at run
time ([CONFIG.md](CONFIG.md#agents)).

## Where the logs are

| Agent | Kind | Logs |
|---|---|---|
| Claude Code | `claude` | `~/.claude/projects` (or `$CLAUDE_CONFIG_DIR`), `~/.config/claude/projects`, with subagents' logs |
| Codex | `codex` | `~/.codex/sessions` (or `$CODEX_HOME`) |
| Pi, oh-my-pi | `pi` | `~/.pi/agent/sessions`, `~/.omp/agent/sessions` |
| GitHub Copilot CLI | `copilot` | `~/.copilot/session-state` |
| Antigravity | `agy` | `~/.gemini/antigravity-cli/brain` |
| OpenCode | `opencode` | `~/.local/share/opencode/opencode.db` (SQLite, through `sqlite3`) |
| Grok Build | `grok` | `~/.grok/sessions` |

A first start reads back as far as `[retention] agents` (365 days) in the
logs still on disk, so the per-day table starts with the history the agents
kept.

## Sessions and their state

A session is **working** while its log was written in the last 30 s, its
processes are busy, or a turn is still open: the last entry is a prompt or
a tool result the model has not answered yet, or a response that called a
tool (each agent's log has its own events for this), so a long generation
or tool run counts as working although the log is quiet. A session whose
process runs and whose turn has ended is **idle** (waiting for you; the
`agents.waiting` alert rule fires on it, docs/ALERTS.md); one whose
process has ended but whose log was written lately is **recent**. A
session's subagents show as `+5`, or `+2/5` while 2 of them work, and a
session that runs agent-coord jobs is linked to them (when the `jobs`
feature is built in too).

## The agents view

`a` in the TUI lists the sessions with their repository, model, state,
CPU, memory and tokens (input, cached input, output and total), and graphs
of tokens per minute. In it `t` `c` `m` `n` sort by tokens/min, CPU, memory
and most recent; `d` shows the totals of today, yesterday, the last 7 or 30
days, or `D` days typed in (1–3650, saved as `agent_days` in `[btop]`); `i`
picks the token kinds tokens/min and the graphs count (all, input+output,
output, ...; `agent_rate`). In the fleet view, `a` shows every host's
sessions with a host column and the totals summed.

`bedside agents --since 7d --by kind|repo|model|day` prints the per-day
table's totals, and `bedside agents --live` the running sessions; both take
`--json`, `--host` and `--privacy 1`. With privacy on (`p`, `--privacy`),
repository paths, worktrees, branches and session titles are not sent by
the daemon at all, and over TCP they are sent only if the daemon's `[api]
agent_details` is `"all"`.

## Cost and prices

Cost is what the log records where it records one: in dollars (Pi, Grok
Build) or in Copilot AI credits (at `copilot_usd_per_credit`, $0.01 by
default). Otherwise it is an estimate from list prices per million tokens
(input, output, cache read, cache write by duration, web searches, fast
mode, US-only inference, Claude Haiku 5.5's long-prompt tier).

The prices are a TOML file, not code:
[src/agents/prices.toml](../src/agents/prices.toml) holds the defaults
(Anthropic's list prices, and for OpenAI and Google models the per-token
rates Copilot logs), and a `prices.toml` next to your config file overrides
them entry by entry, in the same format:

```toml
[settings]
copilot_usd_per_credit = 0.01
[models]   # USD per million tokens: [input, output, cache read, cache write 5m, cache write 1h]
"gpt-6.1-sol" = [1.25, 10, 0.125]   # write prices default to 1.25x and 2x input
```

`bedside prices` prints the table in use and where each entry came from;
`bedside prices --defaults` prints the default file to start from. Claude Code also logs its own running cost
when a session exits; where that figure is higher than the estimate (it
includes calls that leave no response in the log, such as titles and
compaction), it replaces the estimate for that session and model, on the
day of its last response. It is not a bill: subscriptions, discounts and
batch pricing are not known to bedside. Models without a known price show
no cost: the agents view marks such a cost `-?` and names the model above
its footer (`no price for MODEL: add it to prices.toml (bedside prices)`). The config's `[agent_prices]` also overrides entries, after
`prices.toml`.

`bedside prices` prints the table in use and where each entry came from;
the `[settings]` of `prices.toml` also hold `web_search_usd`, `us_only` and
`fast`, the price of a web search and the multipliers for US-only
inference and fast mode.

## Rebuilding from the logs

`bedside agents-backfill --since 30d` compares the stored `tok.*` and
`ses.*` series with a fresh count of the agents' logs and prints what
would change. `--apply`, with the daemon stopped, rewrites them from the
logs, filling hours the daemon missed and dropping what a tracker bug
counted; rewritten chunks are copied to `<data>/backfill-backup-<time>/`
first. It also adds the per-day totals of days before the oldest one kept,
from the logs still on disk; `--since 400d --days-only` does only that.

## What it keeps

The tracker keeps where it got to in each log, the recent per-day rows
and the sessions it has seen under `agents/` in the data directory: a
`state` file and an append-only `journal` of what changed since, folded
into the state file daily and when the journal outgrows it, so a save
every few minutes writes only the changes. Older per-day rows (`days`),
logs not written for a week (`cold`) and counted Claude responses (`seen`)
have files of their own that are rewritten only when they change.
[FORMAT.md](FORMAT.md) describes the files.
