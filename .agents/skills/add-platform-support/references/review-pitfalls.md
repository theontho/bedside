# Review Pitfalls Checklist (Mined from PRs #295–#303)

Sweep your diff against every category below before pushing. Every item here
was a real bug caught by CI, libFuzzer, or code review during platform bring-ups.

## 1. Never Fabricate Data or Misuse Proxies

- **No fake zeros:** If an OS lacks a counter (e.g., macOS `txdrop`), leave the
  metric unset rather than emitting `0`.
- **Verify physical units under load:** On macOS `Interrupt Statistics`, summing
  all simple channels mixed handler MATUs with interrupt counts (220k/s instead
  of 400/s). On desktop Macs, DC logic-board rails omitted AC/DC PSU loss
  (1.1 W vs. 2.8 W wall). Always compare idle vs. CPU/GPU burn against physics.
- **No false memory/swap proxies:** `PagefileUsage - private WS` includes
  untouched commit and RAM-resident pages, not real paging — leave `swap`
  unset unless real paged-out usage is available.
- **No false compute proxies:** Power-domain wake residency (`ANE0` on M1–M5)
  does not measure compute utilization — omit `ane.u` unless a real active
  utilization counter exists.
- **Never integrate charging watts into consumption:** Display `+W · charging`
  if helpful, but exclude charging-only buckets from kWh and cost totals.
- **Do not let peripheral batteries hijack system battery:** On Linux, filter
  out `power_supply/*/scope == "Device"` when picking the host battery and
  sort `/sys/class/power_supply` deterministically.

## 2. Counter Deltas, Timestamps, and Baseline Invalidation

- **Missed tick ≠ single interval:** If a disk, NIC, CPU, or TCP read fails on
  tick N while a shared `last_rate` clock advances, tick N+1 divides 2× growth
  by 1× `dt` (doubling rates). Either track per-source `last_ok_ns` or clear
  the baseline and held rate on failure.
- **Async / cached poller snapshots need capture timestamps:** Never compute
  deltas from a background poller (`WifiPoller`, `PowerPoller`, `T`) using the
  sampling loop's elapsed time; attach `captured_mono_ns` to each snapshot and
  advance the baseline only when the snapshot changes.
- **Reset baselines on channel, interface, or source switch:**
  - Wi-Fi CCA/survey counters belong to a specific `(ifindex, channel/freq)`.
    Cache the channel alongside CCA, ignore mismatched channels, clear on
    change, and wake the background poller on positive-to-positive channel
    changes too.
  - Switching between unprivileged redacted counters and a helper (e.g., macOS
    `tcp.stats`) must reset the baseline to avoid a one-time uptime spike.
- **Check counter semantics, not just monotonicity:** Consecutive per-dwell
  counters (like `ath12k` Wi-Fi survey) can accidentally increase (`100 -> 120`)
  and produce bogus 100% busy if treated as cumulative.
- **Hold no stale values on helper disconnect:** When a helper disconnects,
  clear held thermal/throttling/power values instead of republishing them as
  fresh.

## 3. Fallbacks, Standalone TUI, and Service Ergonomics

- **Decouple independent telemetry subscriptions:** Failure of power/DVFS
  subscription must not suppress unrelated subscriptions like `intr`.
- **Preserve fallback when partial data is missing:**
  - A readable DRM `fdinfo` client with no engine counter must still fall back
    to runtime-PM GPU utilization.
  - Direct read access to one debugfs file (e.g., CDSP) must not prevent
    querying `bedside-read` for another root-only file (e.g., GEM).
- **Standalone TUI parity:** Any process/GPU/NPU enrichment added to daemon
  scans (like `fill_win_gpu`) must also run in standalone TUI `local_refresh`.
- **Keep cached process metadata undecorated:** Store raw command lines /
  executable paths separately from dynamic suffixes or service labels (`svchost`
  `svc:<name>`), and never match `.app/Contents/` on space-joined CLI args
  (breaks `"Visual Studio Code - Insiders.app"` and misclassifies
  `cat Foo.app/Contents/...`).
- **Handle helper capability checks accurately:**
  - `getcap` missing/failing is "check unavailable", not "missing caps".
  - Require effective+permitted flags (`=ep`), not merely capability name
    substrings (`=p` alone does not work for non-promoting helpers).
  - In `WifiPoller`, track `Client::conn_gen()` so internal reconnects after a
    helper upgrade clear `note.helper=stale` without restarting `bedside`, and
    do not overwrite `active` to `false` if an optional `C` probe times out
    right after `W` succeeded.
  - On `install.ps1 -Helper` (without `-Service`), preserve and restore the
    running daemon task instead of leaving it stopped.
  - In `install.sh`, isolate helper functions in subshells or avoid clobbering
    global shell variables like `out`.

## 4. Wire Codecs, Fuzzing, Safety, and Security

- **Round-trip fuzz invariant (`written_twice`):** Never use a sticky `any`
  boolean in a key-value parser if a later malformed duplicate line can clear
  the only populated `Option` field (`threads=1\nthreads=x\n\n`). Check the
  final populated fields before returning `Some`.
- **Release builds enable `overflow-checks = true`:** Always use `checked_add`
  / `saturating_*` when validating remote metadata (e.g., `cores.e + cores.s`
  from hostile `INFO`).
- **Never panic on non-UTF-8 OS strings:** Use `std::env::vars_os()` with lossy
  conversion instead of `std::env::vars()` (panics on unpaired UTF-16
  surrogates on Windows).
- **Never `elog!` directly to a TTY:** Guard background-thread warnings with
  `!io::IsTerminal::is_terminal(&io::stderr())` so standalone TUI screens are
  never corrupted.
- **Tight helper security:**
  - Windows named pipe ACLs must grant client data rights *without*
    `FILE_CREATE_PIPE_INSTANCE`; enforce idle/request deadlines and per-user
    slot caps so one local client cannot starve all slots.
  - Linux Tier-1 helpers must open fixed read-only paths at startup and drop
    all capabilities + `PR_SET_NO_NEW_PRIVS` immediately.
  - macOS `EA <pid>` must enforce `--allow-env`, peer UID ownership, and
    before/after PID-reuse checks.
- **Parse binary specs completely:** ACPI `ThermalZone` names can be rooted
  multi-segment `NameString`s (`\_TZ.TZ00`), not only bare 4-byte names.
- **Escape-aware string stripping:** When stripping systemd cgroup launcher
  prefixes (`app-sway-...`), verify the prefix exists literally before
  unescaping `\x2d` so `app-sway\x2dnotification\x2dcenter-...` stays intact.

## 5. Cross-Surface Propagation, Estimators, and Collector Sync

- **Seed estimators after WAL replay:** Seed `PowerEst` after `db.recover()` so
  unsealed current-hour discharge samples survive restarts.
- **Guard low-variance regression:** When load variance is too low for OLS,
  anchor to observed mean instead of treating total load power as idle base.
- **Propagate live `INFO` updates:** Long-lived TUI, Fleet, and `bedside tail`
  sessions must periodically refresh `INFO` (even when series schemas haven't
  changed) so newly calibrated `power_est` appears without reconnecting.
- **Consistent `≈` estimate indicators:** Verify `Method::Model` and
  battery-calibrated `PowerEst` both carry `≈` across Host TUI, Fleet
  cards/table/period, `show`, `tail`, and `summary`.
- **Debounced marks must retry pending transitions:** Do not update `last_ac`
  when a transition is rejected by debounce; keep a pending transition so
  connect→unplug within 60 s still records the final state.
- **Collector sync hygiene:** Start uninitialized cursors at the retention
  floor (bounded per round by `catchup`), cap query windows to
  `MAX_SNAPSHOTS` at minimum cadence, advance cursors only after successful
  writes, handle zero retention by cleaning up old files, include marks and
  top-procs in disk budget accounting, and merge mutable suspend marks by
  start time.

## 6. Cross-Platform Builds and CI

- **Check all targets & feature sets:** Types shared across OS parsers or tests
  (like `Guid` in `winsensors.rs`) must compile on non-target OSes too.
- **Condition OS-version- and VM-dependent test assertions:** Do not assert
  that live OS/hardware probes return `Some` unconditionally in unit tests —
  GitHub Actions VMs and older OS builds routinely omit hardware-backed APIs
  (e.g., `IOPMCopyActivePMPreferences` on macOS VMs, `IsWow64Process2` on
  Windows 10 < 1709). Validate returned values inside `if let Some(...)` and
  unit-test the pure parsing logic deterministically.
- **Keep clippy clean across toolchains:** Run strict `clippy -- -D warnings`
  on both default features and `--no-default-features`, plus `cargo doc -D
  warnings` and `tools/check-links.py` / `tools/check-features.py`.
- **Keep Rust source files `<= 1,000` LOC:** Split growing modules into
  `src/<mod>/mod.rs` plus submodules with `pub use` re-exports instead of
  bloating single files past 1,000 lines.
