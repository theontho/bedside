# Cargo features

bedside builds with every feature by default, so `cargo build` and
`cargo install bedside` give the full program. To leave parts out, build with
`--no-default-features` and list the ones to keep:

```sh
cargo build --release --no-default-features --features tui,net   # a remote viewer
cargo build --release --no-default-features --features agents    # a daemon that tracks agents
```

Releases ship one such build next to the full one for every target:
`bedside-lite`, built with `--features storage,net,alerts,encrypt`, a
headless collector with its on-disk history, the TCP API (with encryption)
and alert rules
(INSTALL.md, "The daemon-only build").

| Feature | What it adds |
|---|---|
| `agents` | Coding-agent log tracking (`src/agents`): token and cost counting, prices, `bedside agents`, `agents-backfill`, `prices`, and the TUI's agents views |
| `jobs` | agent-coord job tracking (`src/jobs.rs`, job GPU use): `bedside jobs` and the TUI's jobs views. Agent sessions are linked to jobs only when both `agents` and `jobs` are built in |
| `tui` | The terminal UI (`bedside` with no command, `import-btop`) |
| `net` | The TCP API with token (HMAC) authentication, remote hosts (`--host`, TCP `[hosts]` entries), `bedside token`, the TUI's fleet view, and finding daemons on the local network (`[discovery]`, `bedside discover`; multicast DNS in `src/discovery.rs`, no extra crate). Turns on bedside-client's `remote` feature, which pulls in the `hmac` and `sha2` crates |
| `alerts` | Alert rules evaluated by the daemon (`src/alerts`, `[alerts.rules]`), desktop and command notifications, the history file, the `w` request, `bedside alerts`, and the TUI's alert marks and `!` list (docs/ALERTS.md). Off at run time unless rules are configured |
| `storage` | The on-disk store: chunk files, the WAL, rollups, `[budget]`, the query cache, and reading the files when no daemon runs (`summary`, `export`, `show`, `fsck`) |
| `collector` | The history collector (`src/collector`, `[collector]`, docs/COLLECTOR.md): a daemon pulls other hosts' history into its store, and `summary`/`export --host` and the fleet view read that copy when a host does not answer. Needs `storage` (turns it on); TCP hosts need `net` too, ssh hosts do not. Off at run time unless configured |
| `encrypt` | Encrypted TCP connections, keyed by the client tokens (`[api] encrypt`, a host's `encrypt`; docs/SECURITY.md and docs/PROTOCOL.md, "Encryption"). Turns on `net` and bedside-client's `encrypt` feature, which pulls in the `snow` crate with X25519 (`curve25519-dalek`), ChaCha20-Poly1305 and the OS random source (`getrandom`); its SHA-256 is the `sha2` already there. Built by default but off at run time until `[api] encrypt` or a host's `encrypt` turns it on. Adds 66 KB to the release binary on macOS (aarch64), 132 KB on Linux (x86_64) ([below](#encryption-in-the-default-set)) |

Without any feature, bedside is the collector and daemon with its local API
(Unix socket, or a named pipe on Windows), plus `status`, `reload`, `show`, `tail`,
`summary`, `export`, `ports`, `service` and `connect --stdio`. The local API
is always built: `ssh HOST bedside connect --stdio` works in every build.
Like the process list (`p`), the listening-sockets request (`t`, `bedside
ports`) is part of that core in every build: it has no dependency and
costs nothing until asked.

`bedside --version` and `--help` name the features a build leaves out
(of the default set, `encrypt` included).

## What each feature set costs

Measured on 2026-12-11 at 34c0194 (#119, step 5) on four hosts, each
building a fresh clone with its own rustc: the Mac (M1 Pro, 10 cores, rustc
1.96.1), gpu-box (x86_64, 12 cores, 1.99.1), nas (AMD APU, 8 cores, 1.96.1)
and rpi4-hermes (Raspberry Pi 4, aarch64, 4 cores, 1.100.1, built natively).
These are shared, busy machines; the load averages are given with each
table. Builds ran with `-j 4` (on the Mac and the Linux PCs inside a
4-core `agent-coord` lease, which runs them at nice 19; the Pi has no
agent-coord and was otherwise idle).

Release binary (`target/release/bedside`, stripped), MB:

| Feature set | Mac | gpu-box | nas | Pi 4 |
|---|---|---|---|---|
| default (all) | 2.30 | 3.12 | 3.03 | 2.63 |
| `--no-default-features` (collector + local API) | 0.91 | 1.13 | 1.13 | 0.99 |
| `agents` | 1.32 | 1.67 | 1.67 | 1.45 |
| `jobs` | 1.01 | 1.32 | 1.32 | 1.18 |
| `tui,net` (remote viewer) | 1.65 | 2.24 | 2.14 | 1.91 |
| default minus `storage` | 2.15 | 2.93 | 2.84 | 2.43 |

Release build time in seconds: clean (dependencies included) / after
touching a TUI file (`src/tui/draw.rs`) / after touching a daemon file
(`src/daemon/mod.rs`). "–" means the TUI is not built in, so the touch
rebuilds nothing.

| Feature set | Mac | gpu-box | nas | Pi 4 |
|---|---|---|---|---|
| default (all) | 40 / 39 / 38 | 43 / 36 / 51 | 79 / 62 / 51 | 251 / 225 / 227 |
| `--no-default-features` | 14 / – / 13 | 17 / – / 14 | 20 / – / 18 | 87 / – / 78 |
| `agents` | 22 / – / 21 | 24 / – / 22 | 33 / – / 41 | 130 / – / 122 |
| `jobs` | 17 / – / 15 | 19 / – / 18 | 31 / – / 22 | 105 / – / 96 |
| `tui,net` | 28 / 27 / 26 | 30 / 28 / 28 | 38 / 36 / 37 | 171 / 155 / 155 |
| default minus `storage` | 38 / 36 / 35 | 41 / 36 / 40 | 48 / 48 / 44 | 230 / 212 / 214 |
| 1-min load during the builds | 3.2–4.7 | 2.9–12.1 | 3.1–20.2 | 0.4–2.5 |

An incremental build costs almost as much as a clean one: the program is
one crate built with fat LTO and one codegen unit, and its dependencies
(`libc`, `hmac`, `sha2` and the two workspace crates) build in seconds. The
nas builds of default, `agents` and `jobs` ran while its load rose to
12–22 and are the least reliable.

`bedside-client` (library), clean release build in seconds and the size of
its `.rlib` in MB; the `remote_viewer` example (which needs `remote`) is a
0.39–0.43 MB binary on every host:

| | Mac | gpu-box | nas | Pi 4 |
|---|---|---|---|---|
| with `remote` (default) | 1.8 s, 0.27 | 2.3 s, 0.30 | 2.2 s, 0.25 | 13.5 s, 0.31 |
| without `remote` | 1.0 s, 0.24 | 1.2 s, 0.27 | 1.3 s, 0.23 | 6.6 s, 0.27 |

Idle daemon after 10 minutes: five scratch daemons side by side, one per
feature set, each with an empty config file (so every built-in feature is
on with its defaults) and its own data directory and socket. RSS / heap in
MB (heap: `RssAnon` on Linux, the physical footprint from `vmmap` on
macOS), and the CPU time used in the 10 minutes from start:

| Feature set | Mac | gpu-box | nas | Pi 4 |
|---|---|---|---|---|
| default (all) | 23.0 / 12.3, 3.1 s | 22.8 / 12.3, 1.6 s | 14.6 / 9.7, 1.4 s | 5.5 / 1.6, 0.7 s |
| `--no-default-features` | 11.8 / 5.8, 1.3 s | 12.6 / 3.7, 0.5 s | 5.3 / 1.6, 0.4 s | 3.7 / 1.0, 0.6 s |
| `agents` | 22.0 / 12.4, 3.1 s | 21.5 / 12.1, 1.6 s | 13.7 / 9.5, 1.4 s | 4.5 / 1.5, 0.6 s |
| `jobs` | 11.5 / 5.5, 1.3 s | 13.1 / 3.9, 0.5 s | 5.5 / 1.7, 0.4 s | 3.9 / 1.1, 0.6 s |
| default minus `storage` | 22.2 / 12.1, 3.0 s | 22.6 / 12.2, 1.6 s | 14.2 / 9.6, 1.4 s | 5.3 / 1.6, 0.6 s |
| mean 1-min load during the run | 5.5 | 2.8 | 3.4 | 0.2 |

What it shows:

- Agent tracking is nearly all of the daemon's variable cost: on the hosts
  where agents run it adds 7–9 MB of heap and 1–2 s of CPU per 10 minutes,
  and it costs almost nothing on the Pi, where none run. Job tracking, the
  TUI and `net` add nothing measurable to an idle daemon.
- Leaving out `storage` saves no memory in the first 10 minutes: the
  in-memory history (`src/live.rs`) grows to its one-hour cap of about
  14 KB per series, roughly as much as the store's open hour. It saves
  0.15–0.2 MB of binary and a few seconds of build.
- The binary shrinks from 2.3–3.1 MB to 0.9–1.1 MB without any feature;
  the TUI (with `net`) is the largest part, then `agents`. The resident
  code differs by only 1–2 MB between builds, so the size saving is disk
  and download, not RAM, as the memory note in #119 expected.
- A collector-only build (`--no-default-features`) compiles in a quarter to
  two-fifths of the time of the full program.

### Encryption in the default set

`encrypt` joined the default set on 2026-12-12; before, it had to be asked
for with `--features encrypt`. Stripped release binaries without and with
it, in bytes (rustc 1.96.1, measured on the Mac, M1 Pro, and on an
x86_64 Linux PC, each built from the same tree with `-j 4`):

| Build | macOS (aarch64) | Linux (x86_64) |
|---|---|---|
| default without `encrypt` | 2,646,992 | 3,482,312 |
| default (with `encrypt`) | 2,713,232 (+66 KB, +2.5%) | 3,614,000 (+132 KB, +3.8%) |
| `storage,net,alerts` (lite before) | 1,255,104 | 1,589,168 |
| `storage,net,alerts,encrypt` (lite) | 1,321,328 (+66 KB, +5.3%) | 1,720,760 (+132 KB, +8.3%) |

The cost is the same in both builds, and the lite build stays under half
of the full one, so bedside-lite takes `encrypt` too: a headless collector
is the machine most often reached over TCP. With encryption off in its
config (the default), a build with the feature answers, draws and prints
exactly as one without it. These sizes are larger than the table above,
which was measured on an older tree.

## A feature left out behaves like one switched off

- The daemon leaves its info key out, as it does for `agents = false` or
  `jobs = false` in config.toml (no `agents=`, `jobs=0`, no `alerts=`), so every client,
  of any build, hides those views and never asks.
- A client built without a feature hides its views even when the daemon it
  reads offers them.
- A config that turns on a feature that is not built in (`agents = true`,
  `jobs = true`, `[api] listen`, TCP `[hosts]` entries, `[discovery]`
  `advertise` or `browse`, `[alerts.rules]`, `[collector]`) is not an error: the
  feature stays off and bedside prints a warning. Other settings of a missing
  feature (`[agents]`, `[agent_prices]`, `[retention]`, `[budget]`) are
  ignored.
- A command that needs a missing feature exits with status 2 and says which
  feature it needs.

The runtime switches skip all of a tracker's work: with `agents = false`
the daemon builds no agent tracker, reads no price table and scans no logs;
with `jobs = false` it builds no job tracker, creates no `jobs/` directory and
reads no agent-coord state; without `[alerts.rules]` (or with
`[alerts] enabled = false`) it builds no alert engine, writes no `alerts`
file and starts no host-check thread.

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
| `bedside-client` (`crates/bedside-client`) | A client of the daemon: the local socket or pipe, TCP, and a command such as `ssh HOST bedside connect --stdio`; the buffered frame connection, the token handshake (client half) and the HMAC, and a blocking `Client` for info, history and live samples. Depends on `bedside-proto`, `libc` (Unix), and with `remote` on `hmac` and `sha2` | `remote` (default): TCP and the token handshake |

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
