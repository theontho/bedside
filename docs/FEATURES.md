# Cargo features

bedside builds with every feature by default, so `cargo build` and
`cargo install bedside` give the full program. To leave parts out, build with
`--no-default-features` and list the ones to keep:

```sh
cargo build --release --no-default-features --features tui,net   # a remote viewer
cargo build --release --no-default-features --features agents    # a daemon that tracks agents
```

| Feature | What it adds |
|---|---|
| `agents` | Coding-agent log tracking (`src/agents`): token and cost counting, prices, `bedside agents`, `agents-backfill`, `prices`, and the TUI's agents views |
| `jobs` | agent-coord job tracking (`src/jobs.rs`, job GPU use): `bedside jobs` and the TUI's jobs views. Agent sessions are linked to jobs only when both `agents` and `jobs` are built in |
| `tui` | The terminal UI (`bedside` with no command, `import-btop`) |
| `net` | The TCP API with token (HMAC) authentication, remote hosts (`--host`, TCP `[hosts]` entries), `bedside token`, and the TUI's fleet view. Turns on bedside-client's `remote` feature, which pulls in the `hmac` and `sha2` crates |
| `storage` | The on-disk store: chunk files, the WAL, rollups, `[budget]`, the query cache, and reading the files when no daemon runs (`summary`, `export`, `show`, `fsck`) |

Without any feature, bedside is the collector and daemon with its local API
(Unix socket, or a named pipe on Windows), plus `status`, `show`, `tail`,
`summary`, `export`, `service` and `connect --stdio`. The local API is always
built: `ssh HOST bedside connect --stdio` works in every build.

`bedside --version` and `--help` name the features a build leaves out.

## A feature left out behaves like one switched off

- The daemon leaves its info key out, as it does for `agents = false` or
  `jobs = false` in config.toml (no `agents=`, `jobs=0`), so every client,
  of any build, hides those views and never asks.
- A client built without a feature hides its views even when the daemon it
  reads offers them.
- A config that turns on a feature that is not built in (`agents = true`,
  `jobs = true`, `[api] listen`, TCP `[hosts]` entries) is not an error: the
  feature stays off and bedside prints a warning. Other settings of a missing
  feature (`[agents]`, `[agent_prices]`, `[retention]`, `[budget]`) are
  ignored.
- A command that needs a missing feature exits with status 2 and says which
  feature it needs.

The runtime switches skip all of a tracker's work: with `agents = false`
the daemon builds no agent tracker, reads no price table and scans no logs;
with `jobs = false` it builds no job tracker, creates no `jobs/` directory and
reads no agent-coord state.

## Without `storage`: live only

A daemon built without `storage` keeps its history in memory instead of on
disk (`src/live.rs`):

- It keeps the last hour of samples, one per interval (at most 3600 per
  series: about 14 KB per series, as much as the open hour of the store).
- Queries reach back one hour; older buckets come back empty. There are no
  rollups, so a week's graph shows only the last hour.
- The history starts empty at every start: nothing survives a restart or a
  crash.
- It writes nothing under the data directory except its lock file (and the
  job and agent state files when those features are on).
- History older than the hour before the newest sample is gone, also after a
  gap in sampling (a suspend) or a clock set back.
- Its info says `storage=memory` and `history=3600` instead of the `store.*`
  disk figures. `bedside status` and the TUI's storage page (on the local
  host or a remote one) say so, read-only: there are no retention or budget
  settings to change.
- A client built without `storage` cannot read the files: without a daemon
  `summary`, `export` and `show` fail (the agents and jobs reports, which
  read their own state files, still work), `status` says it cannot show disk
  use, and `fsck`, `chunk-stats`, `recode` and
  `fuzz-chunks` are left out.

## Crates

bedside is a Cargo workspace of three crates, published together with one
version (#119):

| Crate | Contents | Features |
|---|---|---|
| `bedside` | The program (the package at the root, `src/`): the daemon, collectors, store, TUI, CLI, agents and jobs, as modules | the ones above |
| `bedside-proto` (`crates/bedside-proto`) | The wire protocol (docs/PROTOCOL.md): frames, request and answer codecs, history query results, query limits (`check_query`), info keys, the token handshake's messages; the byte codecs (`Put`, `Reader`) the store shares. No I/O, no dependencies | |
| `bedside-client` (`crates/bedside-client`) | A client of the daemon: the local socket or pipe and TCP, the buffered frame connection, the token handshake (client half) and the HMAC, and a blocking `Client` for info, history and live samples. Depends on `bedside-proto`, `libc` (Unix), and with `remote` on `hmac` and `sha2` | `remote` (default): TCP and the token handshake |

The program uses the two library crates for everything it shares with
other clients: its TUI, fleet view and CLI connect, authenticate and read
frames with bedside-client, and the daemon's streams, polling and named
pipe are bedside-client's too, so there is one implementation of each. Its
`crate::proto`, `crate::auth` and `crate::sys` re-export what they need, so
the rest of the program names them as before.

Build and test from the root: `cargo build` builds the program
(`target/release/bedside` is where it always was); `cargo test
--workspace` and `cargo clippy --workspace` cover all three crates.
`cargo package --workspace` (CI's `package` job) packages and builds each
crate from its package alone, in publishing order; release.yml publishes
them in that order on a `v*` tag.
