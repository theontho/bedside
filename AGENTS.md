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
- **Windows OpenSSH (PowerShell 5.1) remote deploys:** Windows OpenSSH targets
  typically default to Windows PowerShell 5.1 (not `sh` or PowerShell 7):
  - Never use `&&` or `||` in PS 5.1 commands; separate statements with `;` or
    newlines, set `$ErrorActionPreference = 'Stop'`, and check
    `if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }` after native commands
    (`install.ps1`, `bedside.exe`, `cargo`, `git`).
  - Invoke quoted executable paths with the `&` call operator (e.g.,
    `& 'C:\Program Files\bedside\bin\bedside.exe' --version`), never bare
    `"path" args`.
  - Pass PowerShell `-Flag` switches (`.\install.ps1 -FromSource -Fast -Service -System`,
    never POSIX `--fast` flags); `install.ps1` builds the local checkout directly
    (do not add `git pull` unless requested), stops any running service before
    replacing `bedside.exe`, defaults `-Prefix` to `C:\Program Files\bedside`
    when `-System` is set, and restarts the service afterward.
  - To prevent POSIX shell quoting/escaping bugs (literal `\$var` leaks or
    stripped quotes), pipe a single-quoted heredoc (`<<'PS'`) to
    `ssh "$target" powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command -`
    (or pass UTF-16LE base64 via `-EncodedCommand`), and verify POSIX wrapper
    scripts with `sh -n`. Keep wrapper scripts concise; do not wrap commands in
    unnecessary `try/catch` boilerplate when `$ErrorActionPreference = 'Stop'` and
    `$LASTEXITCODE` checks suffice.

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

## Rust safety, performance, and module hygiene

- **Keep Rust source files `<= 1,000` lines.** Before adding new APIs or tests
  to a module already near ~900 lines (or that would exceed 1,000 lines),
  split it into a directory module (`src/<mod>/mod.rs` plus cohesive
  submodules such as `tests.rs` or topic helpers) and re-export public items
  via `pub use` so the existing `crate::<mod>::*` module path stays intact.
  When splitting an existing large file, move or slice unchanged blocks with
  shell/Python (`mv`, `sed`, `python3`) instead of rewriting hundreds of
  unchanged lines in tool calls.
- **Cross-platform `cfg` and feature parity.** Gate Unix-only imports
  (`std::os::unix`, `RawFd`, `AsRawFd`), helpers, and tests under
  `#[cfg(unix)]` (with `#[cfg(windows)]` counterparts where needed). Keep
  Cargo features (`tui`, `net`, `storage`, `collector`) cleanly gated, and
  keep `Cargo.toml` `include = [...]` and lockstep `=VERSION` workspace pins in
  sync when adding fixtures or bumping versions.
- **Hot paths, caches, and counter baselines.**
  - Prefer `HashMap` for O(1) key-value lookup stores when dense `Vec` order is
    not required; if maintaining a `Vec` alongside an index map, update the
    swapped-in element's index on `swap_remove`.
  - Pair every counter baseline and TTL-cached reading with its capture
    timestamp (`Option<(u64, T)>`); never advance a shared `last_tick_ns` when a
    counter read returns `None` (a missed tick must not divide multi-interval
    growth by a single interval). Cache valid `Some` readings across the TTL
    window rather than negative-caching transient `None` probe failures.
  - On disconnect, source switch, or clock regression (`now_ns < prev_ns`),
    clear *all* held/cached probe values and baselines (`on_disconnect`) so
    stale readings are never republished.
- **Wire codecs, overflow safety, environment, and TTY output.**
  - Key-value parsers: never rely on a sticky `seen_any` boolean if a later
    invalid duplicate line can clear an `Option` field; check whether any field
    of the struct is `Some(...)` before returning `Some`.
  - Integer arithmetic on metadata/remote counts: release profiles enable
    `overflow-checks = true`, so use `checked_add` (returning `None` on
    overflow) instead of unchecked `+`.
  - Environment reads: never call `std::env::vars()` (panics on non-UTF-8 OS
    strings); use `std::env::vars_os()` with lossy conversion (or
    `as_encoded_bytes()` prefix checks) and deterministic sorting.
  - Background stderr warnings: guard with
    `std::io::IsTerminal::is_terminal(&std::io::stderr())` (suppressing when
    stderr is a TTY so standalone TUI screens are never corrupted) and write
    via a locked stderr handle ignoring broken-pipe errors rather than
    panicking with `eprintln!`. In unit tests, keep tests concise and factor
    pure helpers for non-UTF-8/writer/TTY-bool inputs instead of mutating
    process env (`unsafe` in Rust 2024) or allocating PTYs.
- **Public repo privacy.** Never leave private hostnames, Tailscale FQDNs
  (`.ts.net`), personal usernames, or local user paths (`/Users/...`,
  `/home/...`, `C:\Users\...`) in docs, fixtures, or scripts; delete scratch
  capture logs after summarizing sanitized results.

## Adding new hardware or OS support

Only when adding or upgrading support for a hardware platform, SoC, GPU/NPU,
laptop/SBC, or OS (skip for routine Rust modules, codecs, or deploy scripts),
read and follow the repo skill at `.agents/skills/add-platform-support/SKILL.md`
(and `docs/PLATFORM-SUPPORT.md`). It defines bedside's target parity bar,
engineering taste (unprivileged first, no fabricated zeros/proxies, honest
`≈` estimates, read-only tiered helpers, iStat-grade sensor naming), hardware
probes, and pre-push review checklist.
