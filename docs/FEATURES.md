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
| `net` | The TCP API with token (HMAC) authentication, remote hosts (`--host`, TCP `[hosts]` entries), `bedside token`, and the TUI's fleet view. Pulls in the `hmac` and `sha2` crates |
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
disk (`crates/bedside-store/src/live.rs`):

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

bedside is a Cargo workspace (#119). The `bedside` program is the package
at the root (`src/`); the features above are its features, and it turns on
the matching features of the library crates under `crates/`:

| Crate | Contents | Features |
|---|---|---|
| `bedside-core` | OS glue (`sys`, and `win` on Windows), the column codecs, series names, JSON, civil time and text formatting, the version | |
| `bedside-proto` | The wire protocol (docs/PROTOCOL.md): frames, request and answer codecs, history query results, connecting to a daemon | `net`: TCP addresses |
| `bedside-store` | Chunk files, rollup tiers, retention, the query cache, `[budget]`, and the daemon's history: on disk with a WAL (`db`), or the last hour in memory (`live`) | `storage`: on disk |
| `bedside-collect` | The samplers: CPU, memory, disks, network, GPUs, power, sensors, processes, per-app energy, smart plugs, the macOS root helper | |
| `bedside-net` | Client tokens, the HMAC challenge-response and the rate limit on failures, for the TCP API | `net`: the HMAC (`hmac`, `sha2`) |
| `bedside-client` | Connecting to a daemon: the client half of the handshake and the key it uses | `net`: TCP and tokens |

Every crate has a `test-util` feature with the helpers the other crates'
tests use (`TmpDir`, the test clock); only `[dev-dependencies]` turn it on.
Build and test the whole workspace from the root: `cargo build`, `cargo
test` and `cargo clippy` cover every crate, and `target/release/bedside` is
where it always was.
