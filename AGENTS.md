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

## Local dev deploys by default

After finishing code changes (features, fixes, or UI updates), build and deploy
the updated binary locally on this machine by default so the owner can test
immediately without asking.

- Prefer `./install.sh --fast --service` (or `./install.sh --fast --bin-only --service`
  on Linux for routine daemon/TUI dev deploys when the helper binaries have not
  changed; `install.sh` already passes `--bin bedside` automatically on macOS
  and other non-Linux hosts; use `.\install.ps1 -FromSource -Fast -Service` on
  Windows, or `tools/deploy.sh --fast ...` for remote dev hosts). `--fast`
  builds with Cargo's `release-fast` thin-LTO profile (~3x faster than fat-LTO
  `--release`, with a slightly larger binary and identical collector cost).
  Reserve fat-LTO `--release` (`./install.sh --service` /
  `.\install.ps1 -FromSource -Service`) for benchmarks or final verification.
- Atomically install the built binary to the active install path (e.g.,
  `~/.local/bin/bedside` on macOS/Linux or `C:\Program Files\bedside\bin\bedside.exe`
  on Windows), update any privileged helper binary when privileges are already
  available (e.g., `/Library/PrivilegedHelperTools/bedside` via active
  `sudo-session`, or Linux `bedside-read`/`bedside-smart`/`bedside-vcio`), and
  restart the local daemon/service so the running `bedside` matches the new
  build.
- Skip only for docs-only changes or when explicitly asked not to deploy.

## Build & test compute hygiene

Keep local builds, tests, and multi-worktree sessions fast and lean:

- **Use `./tools/verify.sh` for one-shot verification (always `test` profile,
  never `--release`).** Default `./tools/verify.sh` runs `cargo fmt --all -- --check`,
  `tools/check-links.py`, `tools/check-features.py`,
  `cargo clippy --locked --workspace --all-targets -- -D warnings`, and
  `cargo test --locked --workspace`. Pass `--features` to add the 7 CI
  feature-combo clippy checks, `bedside-client --no-default-features`, and
  rustdoc (`RUSTDOCFLAGS="-D warnings"`); `--targets` to run cross-target
  clippy for any installed `rustup` targets; and `--remote HOST` (with optional
  `--remote-dir` / `--remote-target-dir`) to sync via `rsync` and verify in one
  SSH session reusing a persistent `CARGO_TARGET_DIR`. When an optimized test
  run is genuinely needed (e.g., stress or timing checks), use
  `--profile release-fast` instead of `--release` (fat LTO with
  `codegen-units = 1` serializes codegen across every test binary).
- **Keep Cargo fingerprints stable.** Leave `RUSTFLAGS` unset locally — do not
  toggle `RUSTFLAGS="-D warnings"` between commands, which invalidates
  fingerprints across every dependency and workspace crate and bloats
  `target/debug/incremental/`. Use
  `cargo clippy --locked --workspace --all-targets -- -D warnings` instead. Do
  not pass redundant `--all-features` on `bedside` (its `default` features
  already enable all four features; workspace `--all-features` also flips
  `bedside-client/testing`, fragmenting build caches).
- **Keep `CARGO_TARGET_DIR` off RAM-backed `/tmp`.** On Linux hosts where `/tmp`
  is a RAM-backed `tmpfs`, pointing `CARGO_TARGET_DIR` at `/tmp` consumes
  physical RAM and can trigger ENOSPC or swap thrashing. Keep target directories
  on persistent SSD/NVMe storage (or share compilation results across git
  worktrees via disk-backed `sccache`), and avoid running multiple `cargo`
  commands concurrently against the same `target/` directory.
- **Optional user-level linker / cache acceleration.** Contributors who want
  faster local links or warm multi-worktree builds can configure `ld.lld`
  (e.g., `rustflags = ["-C", "link-arg=-fuse-ld=lld"]` for their Linux target)
  or `RUSTC_WRAPPER = "sccache"` in their personal `~/.cargo/config.toml`.
  When using `sccache` in ephemeral git worktrees (starting from a cold
  `target/`), export `CARGO_INCREMENTAL=0` so `sccache` caches workspace
  dependencies across worktrees instead of bypassing incremental compilation;
  keep `CARGO_INCREMENTAL=1` in long-lived checkouts. Keep linker overrides out
  of the repository's `.cargo/config.toml` so external `cargo install` users
  without `lld` are unaffected.

## Adding new hardware or OS support

When adding or upgrading support for a hardware platform, SoC, GPU/NPU,
laptop/SBC, or OS, read and follow the repo skill at
`.agents/skills/add-platform-support/SKILL.md` (and
`docs/PLATFORM-SUPPORT.md`). It defines bedside's target parity bar,
engineering taste (unprivileged first, no fabricated zeros/proxies, honest
`≈` estimates, read-only tiered helpers, iStat-grade sensor naming), hardware
probes, and pre-push review checklist.
