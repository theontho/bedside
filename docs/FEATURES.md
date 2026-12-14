# Cargo features

bedside has four optional Cargo features (`tui`, `net`, `storage` and
`collector`), all enabled by default, so `cargo build` and
`cargo install bedside` give the full program. To leave parts out, build with
`--no-default-features` and list the ones to keep:

```sh
cargo build --release --no-default-features --features tui,net      # a remote viewer
cargo build --release --no-default-features --features storage,net  # a headless daemon with TCP API
```

Releases ship one such build next to the full one for every target:
`bedside-lite`, built with `--features storage,net`, a headless daemon
with its on-disk history and the TCP API (encrypted with tokens)
(INSTALL.md, "The daemon-only build").

| Feature | What it adds |
|---|---|
| `tui` | The terminal UI (`bedside` with no command, `import-btop`) |
| `net` | The TCP API with token authentication and encryption (docs/SECURITY.md and docs/PROTOCOL.md, "Encryption"), remote hosts (`--host`, TCP `[hosts]` entries), `bedside token` and the TUI's fleet view. Turns on bedside-client's `remote` feature, which pulls in the `snow` crate with X25519 (`curve25519-dalek`), ChaCha20-Poly1305 and SHA-256 (`sha2`) ([below](#encryption-in-net)) |
| `storage` | The on-disk store: chunk files, the WAL, rollups, `[budget]`, the query cache, and reading the files when no daemon runs (`summary`, `export`, `show`, `fsck`) |
| `collector` | The history collector (`src/collector`, `[collector]`, docs/COLLECTOR.md): a daemon pulls other hosts' history into its store, and `summary`/`export --host` and the fleet view read that copy when a host does not answer. Needs `storage` (turns it on); TCP hosts need `net` too, ssh hosts do not. Off at run time unless configured |

Without any feature, bedside is the collector and daemon with its local API
(Unix socket, or a named pipe on Windows), plus `status`, `reload`, `show`,
`tail`, `summary`, `export`, `ports`, `service`, `report-issue` and
`connect --stdio`. The local API
is always built: `ssh HOST bedside connect --stdio` works in every build.
Like the process list (`p`), the listening-sockets request (`t`, `bedside
ports`) is part of that core in every build: it has no dependency and
costs nothing until asked.

`bedside --version` and `--help` name the features a build leaves out
(of the default set).

## What each feature set costs

Measured on 2026-12-11 at 34c0194 (#119, step 5) on four hosts, each
building a fresh clone with its own rustc: the Mac (M1 Pro, 10 cores, rustc
1.96.1), gpu-box (x86_64, 12 cores, 1.99.1), nas (AMD APU, 8 cores, 1.96.1)
and rpi4-hermes (Raspberry Pi 4, aarch64, 4 cores, 1.100.1, built natively).
These are shared, busy machines; the load averages are given with each
table. Builds ran with `-j 4` (capped to 4 cores at nice 19 on the Mac and
the Linux PCs; the Pi was otherwise idle).

Release binary (`target/release/bedside`, stripped), MB:

| Feature set | Mac | gpu-box | nas | Pi 4 |
|---|---|---|---|---|
| default (all) | 2.30 | 3.12 | 3.03 | 2.63 |
| `--no-default-features` (collector + local API) | 0.91 | 1.13 | 1.13 | 0.99 |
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
| `tui,net` | 28 / 27 / 26 | 30 / 28 / 28 | 38 / 36 / 37 | 171 / 155 / 155 |
| default minus `storage` | 38 / 36 / 35 | 41 / 36 / 40 | 48 / 48 / 44 | 230 / 212 / 214 |
| 1-min load during the builds | 3.2–4.7 | 2.9–12.1 | 3.1–20.2 | 0.4–2.5 |

An incremental build costs almost as much as a clean one: the program is
one crate built with fat LTO and one codegen unit, and its dependencies
(`libc`, `hmac`, `sha2` and the two workspace crates, as measured then)
build in seconds. The nas default build ran while its load rose to 12–22
and is the least reliable.

`bedside-client` (library), clean release build in seconds and the size of
its `.rlib` in MB; the `remote_viewer` example (which needs `remote`) is a
0.39–0.43 MB binary on every host:

| | Mac | gpu-box | nas | Pi 4 |
|---|---|---|---|---|
| with `remote` (default) | 1.8 s, 0.27 | 2.3 s, 0.30 | 2.2 s, 0.25 | 13.5 s, 0.31 |
| without `remote` | 1.0 s, 0.24 | 1.2 s, 0.27 | 1.3 s, 0.23 | 6.6 s, 0.27 |

Idle daemon after 10 minutes: scratch daemons side by side, one per
feature set, each with an empty config file (so every built-in feature is
on with its defaults) and its own data directory and socket. RSS / heap in
MB (heap: `RssAnon` on Linux, the physical footprint from `vmmap` on
macOS), and the CPU time used in the 10 minutes from start:

| Feature set | Mac | gpu-box | nas | Pi 4 |
|---|---|---|---|---|
| `--no-default-features` | 11.8 / 5.8, 1.3 s | 12.6 / 3.7, 0.5 s | 5.3 / 1.6, 0.4 s | 3.7 / 1.0, 0.6 s |
| mean 1-min load during the run | 5.5 | 2.8 | 3.4 | 0.2 |

What it shows:

- The TUI and `net` add nothing measurable to an idle daemon.
- Leaving out `storage` saves no memory in the first 10 minutes: the
  in-memory history (`src/live.rs`) grows to its one-hour cap of about
  14 KB per series, roughly as much as the store's open hour. It saves
  0.15–0.2 MB of binary and a few seconds of build.
- The TUI (with `net`) is the largest optional part of the binary. The
  resident code differs by only 1–2 MB between builds, so the size saving
  is disk and download, not RAM, as the memory note in #119 expected.
- A collector-only build (`--no-default-features`) compiles in a quarter to
  two-fifths of the time of the full program.

### Encryption in `net`

Every TCP connection with a token is encrypted (`net` pulls in `snow` and
`sha2`). Its binary size cost, measured on 2026-12-12 (rustc 1.96.1,
stripped release binaries, the Mac, M1 Pro, and an x86_64 Linux PC, each
built from the same tree with `-j 4`), is +66 KB on macOS (aarch64) and
+132 KB on Linux (x86_64).

## A feature left out behaves like one switched off

- A client built without a feature hides its views even when the daemon it
  reads offers them.
- A config that turns on a feature that is not built in (`[api] listen`,
  TCP `[hosts]` entries, `[collector]`) is not an error: the feature stays
  off and bedside prints a warning. Other settings of a missing feature
  (`[retention]`, `[budget]`) are ignored.
- A command that needs a missing feature exits with status 2 and says which
  feature it needs.

## Without `storage`: live only

A daemon built without `storage` keeps its history in memory instead of on
disk (`src/live.rs`):

- It keeps the last hour of samples, one per interval (at most 3600 per
  series: about 14 KB per series, as much as the open hour of the store).
- Queries reach back one hour; older buckets come back empty. There are no
  rollups, so a week's graph shows only the last hour.
- The history starts empty at every start: nothing survives a restart or a
  crash.
- It writes nothing under the data directory except its lock file.
- History older than the hour before the newest sample is gone, also after a
  gap in sampling (a suspend) or a clock set back.
- Its info says `storage=memory` and `history=3600` instead of the `store.*`
  disk figures. `bedside status` and the TUI's storage page (on the local
  host or a remote one) say so, read-only: there are no retention or budget
  settings to change.
- A client built without `storage` cannot read the files: without a daemon
  `summary`, `export` and `show` fail, `status` says it cannot show disk
  use, and `fsck` and `chunk-stats` are left out.

## Crates

bedside is a Cargo workspace of three crates, published together with one
version (#119):

| Crate | Contents | Features |
|---|---|---|
| `bedside` | The program (the package at the root, `src/`): the daemon, collectors, store, TUI and CLI, as modules | the ones above |
| `bedside-proto` (`crates/bedside-proto`) | The wire protocol (docs/PROTOCOL.md): frames, request and answer codecs, history query results, query limits (`check_query`), info keys, the token handshake's messages; the byte codecs (`Put`, `Reader`) the store shares. No I/O, no dependencies | |
| `bedside-client` (`crates/bedside-client`) | A client of the daemon: the local socket or pipe, TCP, and a command such as `ssh HOST bedside connect --stdio`; the buffered frame connection, the hello and the token handshake (client half, Noise), encrypted records, and a blocking `Client` for info, history and live samples. Depends on `bedside-proto`, `libc` (Unix), and with `remote` on `snow` and `sha2` | `remote` (default): TCP, the token handshake and encryption |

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
