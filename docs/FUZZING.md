# Fuzzing

`fuzz/` holds [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz)
targets for the code that reads bytes bedside did not write itself, or
that may be damaged: frames from network clients and daemons, the store's
files, the config and tokens files. It is its own workspace, never
published, and not part of `cargo test --workspace`.

bedside is a program, not a library, so `fuzz/Cargo.toml` compiles its
source (`src/main.rs`) as the fuzz package's library. cargo fuzz builds
with `--cfg fuzzing`, which adds the `fuzzing` module
([src/fuzzing.rs](../src/fuzzing.rs)): one entry point per target, which
describes the input's layout and the checks made on it. A target in
`fuzz/fuzz_targets/` only calls its entry point. The fuzz package builds bedside's
default features, `net` among them, which the `handshake` and
`records` targets need. Under `fuzzing`, fsync does
nothing.

| target | what it reads |
|---|---|
| `frames` | a daemon's answers, as bedside-client reads them: `D`, `L`, `C`, `I`, `Y`, `H`, `N`, `P`, `T`, `V`, the hello's answer and version errors |
| `query` | a history query (`c`): the daemon's check, then its answer encoded and decoded |
| `daemon_requests` | a client's requests to a running daemon, local or over TCP before authenticating; the payloads of process, listening-sockets and storage-settings requests are decoded but not answered |
| `tokens` | the daemon's tokens file and a client's key |
| `chunk` | a chunk file: `fsck`, queries with and without the chunk cache, a seal's rollups |
| `column` | one encoded column |
| `wal` | the WAL: read without a daemon, then recovered, sealed and queried |
| `json` | the JSON parser |
| `config` | `config.toml`, then edited as the TUI's storage page and `bedside storage` do |
| `handshake` | the hello and the encrypted handshake: a client's `a` (of any version) and `x` to a daemon with tokens, a daemon's `A`, `X` and version errors to a client with a token, and the Noise messages and their decoders |
| `records` | encrypted records after a real handshake, as the daemon and bedside-client read them: requests and answers sealed whole or cut, changed, replayed, dropped or in the clear |
| `changes` | the change journal behind `y` (`<data>/changes`) as a daemon reads it at start, then follows a cursor across a restart; the same bytes as a `y` payload and a `Y` answer |
| `tzif` | a zone file of the tz database (`--tz`), then offsets, dates and local times in that zone; the same bytes as a POSIX TZ rule |
| `helper` | the macOS root helper's protocol: its answers as the daemon reads them, `wdutil info`, and the request lines the helper (root) reads; Windows helper CPU power capabilities and snapshots |
| `scrub` | a message (which can come from a daemon) with the paths in home directories hidden, as the TUI shows it at privacy 1 |

## Running

cargo fuzz needs a nightly toolchain:

```sh
rustup toolchain install nightly
cargo install cargo-fuzz
cargo +nightly fuzz list
cargo +nightly fuzz run -O chunk fuzz/corpus/chunk fuzz/seeds/chunk -- -max_total_time=300
```

The first directory collects the inputs that found new code (ignored by
git); `fuzz/seeds/` holds the seeds, made from the tests' fixtures. A
crash, hang or out-of-memory stops the run and leaves its input in
`fuzz/artifacts/TARGET/`; `cargo +nightly fuzz run TARGET FILE` runs it
again. Every fix gets a regression test in the normal test suite that
reproduces the input.

A run is CPU-heavy: on a shared machine, bound parallelism with
`-jobs=N -workers=N` (or run at lower priority with `nice`).

When an input format or a seed changes, write the seeds again:

```sh
cargo test write_fuzz_seeds -- --ignored
```

`cargo test` runs every entry point over its seeds
(`fuzzing::tests::every_target_takes_its_seeds`), so a target that no
longer builds or no longer passes its own seeds fails the normal tests.

## CI

[.github/workflows/fuzz.yml](../.github/workflows/fuzz.yml) runs every
target for 10 minutes each night (one job per target), keeping each
target's corpus in the Actions cache, and for 30 seconds on a pull request
that touches a decoder. A failing job uploads the crashing inputs as an
artifact.
