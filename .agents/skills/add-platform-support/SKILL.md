---
name: add-platform-support
description: >-
  Use when adding or upgrading hardware platform, SoC, GPU/NPU, laptop/SBC, or
  OS support in bedside (e.g., new Apple Silicon generations, Qualcomm/ARM64
  laptops, Intel/AMD GPUs, Raspberry Pi/SBCs, Windows/Linux/macOS telemetry
  parity, or porting to a new OS). Encodes bedside's engineering taste, target
  parity bar, hardware probing workflow, least-privilege helper tiers, and
  end-to-end verification checklist so platform bring-up succeeds cleanly in one
  pass.
---

# Add Platform Support to bedside

Turn a new hardware platform, SoC, or OS into a first-class bedside target
without bloating dependencies, breaking protocol 4, or publishing misleading
metrics. For the deeper design rationale and worked case studies (Apple M1 Pro,
Apple M6, Snapdragon X2 Elite on Windows and Linux, Raspberry Pi 4), see
[docs/PLATFORM-SUPPORT.md](../../../docs/PLATFORM-SUPPORT.md).

## Phase 0: Taste and Scope ("How Far to Go")

Hold every decision to these rules before writing code:

1. **Measure real hardware or omit it.** Never fabricate zeros (`txdrop = 0`)
   or misuse proxies (e.g., `PagefileUsage - private WS` as swap, or an idle
   power-domain wake flag as NPU compute `%`). Missing beats misleading.
2. **Unprivileged first, zero per-sample spawns.** Exhaust unprivileged kernel
   APIs (sysfs, netlink, IOKit/IOReport/CoreWLAN, Win32/D3DKMT/DXCore) before
   touching a privileged helper. Never fork a subprocess on the 1–2 s hot loop.
3. **Move slow probes off the sampling thread.** Anything taking >5 ms wall
   time (e.g., `wdutil info`, `IOReport` CCA, `powermetrics`, SMART ioctls)
   belongs on a dedicated background thread or slow timer (30 s–5 min), never
   blocking the daemon event loop.
4. **Privilege helpers are strictly read-only and tiered.** Never add mutating
   actions (`kill`, `renice`, config writes) to a helper. Put new privileged
   reads into the narrowest existing privilege tier (see Phase 4) rather than
   creating per-vendor helper binaries.
5. **Embrace honest estimates when hardware sensors do not exist, and mark them
   `≈`.** If a platform lacks a wall/system power meter (e.g., RPi4, battery-only
   laptops on AC), build a grounded model or battery-calibrated estimator
   (`energy::Method::Model` / `PowerEst`), prefix rendered watts/kWh/cost with
   `≈` everywhere, and let any real hardware sensor supersede it automatically.
6. **iStat-grade sensor names, not raw keys.** Map opaque SMC keys, hwmon
   labels, and ACPI `_STR` / thermal zones into clean human-readable names and
   canonical groups (`cpu`, `gpu`, `soc`, `memory`, `drives`, `power`, `fans`,
   `battery`, `display`, `board`), leaving zero mystery hex/4CC keys visible.
7. **Stay inside bedside's core mission.** Keep dependencies minimal (zero new
   crates for platform bindings; `dlopen`/FFI by hand), keep steady-state
   sampling fast (~0.5–2 ms/sample), keep protocol 4 backwards-compatible, and
   skip out-of-scope features (alerts, job tracking, process-killing helpers).
8. **Close the parity loop across every surface.** A metric or badge is not
   done until it works in the daemon, standalone TUI (no daemon), Fleet
   (cards/table/period), `show`/`tail`, `summary`, `export`, and `collector`.

## Phase 1: Baseline and Live Hardware Survey

Run on the target machine before changing code:

1. Build and run current `bedside` on the target hardware:
   ```sh
   cargo build --release
   ./target/release/bedside bench-sample -n 5
   ./target/release/bedside status
   ./target/release/bedside export --prom | head -n 120
   ./target/release/bedside --dump 160x45
   ```
2. Probe every OS/hardware telemetry interface using
   [references/platform-probes.md](./references/platform-probes.md).
3. Classify every gap into four buckets:
   - **Bucket A — Unprivileged, direct:** available right now with zero root.
   - **Bucket B — Narrow read-only helper:** blocked by permissions/redaction,
     worth adding to an existing helper tier.
   - **Bucket C — Honest estimate (`≈`):** no hardware counter exists, but a
     calibrated or physical model gives useful signal (power only).
   - **Bucket D — Absent / kernel-missing:** hardware or OS driver does not
     expose a real signal. Document why it is omitted and stop.

Check all 10 parity areas against [docs/METRICS.md](../../../docs/METRICS.md):
- CPU topology (homogeneous vs. 2-tier E/P vs. 3-tier E/S/P `cores.types`, per-tier clocks `cpu.{e,p,s}.mhz`, `cpu.irq`, `intr`, `procs.threads`)
- GPU (model + core count, util, unified vs. dedicated VRAM, temp, power, video `enc`/`dec`, per-PID GPU/VRAM)
- NPU / ANE (device presence `npu=`, util `npu.u`/`ane.u`, memory, temp `t.npu`, power `p.npu`)
- Memory (platform-native split, compression, swap/page-ins, pressure `mem.press`, bandwidth `mem.bw`)
- Power & Battery (`p.sys`, `p.cpu`, `p.gpu`, `p.dram`, `p.in`, `batt.w`, AC wall loss or `PowerEst`/`Model` `≈`, charge limits, peripheral HID/BT batteries, Power Plan/Mode)
- Storage (IOPS `rio`/`wio`, latency `await`, filesystem→physical drive `fs.<label>.dev`, NVMe/SATA SMART, ZFS/mdraid)
- Network & Wi-Fi (NIC packets/errors/drops, TCP counters, unprivileged Wi-Fi RSSI/noise/rate/CCA/channel+PHY)
- Thermal & Sensors (die + per-core temps, throttling level `thermal` 0..4, fans + targets, friendly sensor names)
- Processes (live threads, native grouping — systemd/cgroups, `.app` bundles, `svc:<name>` — arch/emulation badges, detail card `Inspect`, `O` inspector `f`/`t`/`e`, `ports --env`)
- Packaging & Service ergonomics (user service, helper staleness check in `bedside service status`, installer scripts, EcoQoS/low priority)

## Phase 2: Map Onto Existing Protocol 4 and Architecture

Before adding any new series name or `INFO` key:

1. Check [crates/bedside-proto/src/series.rs](../../../crates/bedside-proto/src/series.rs),
   [crates/bedside-proto/src/info.rs](../../../crates/bedside-proto/src/info.rs),
   and [docs/PROTOCOL.md](../../../docs/PROTOCOL.md). Reuse existing canonical
   names (`cpu.e`, `cpu.s`, `cpu.p`, `cores.types`, `npu.u`, `mem.bw`,
   `wifi.cca`, `wifi.channel`, `fs.<label>.dev`, `power_method`, `power_est`)
   so existing TUI boxes, Fleet views, and `bedside-client` consumers pick them
   up automatically.
2. Never break protocol 4 framing or older clients:
   - New series names and `INFO` keys are additive.
   - Keep helper `V\n` versions backwards-compatible where possible; prefer a
     separate capability query (like macOS helper `C\n`) or optional trailing
     fields over breaking existing parsers.
3. For a brand-new OS, add a collector module under `src/collect/`, wire it in
   `src/collect/mod.rs`, add process/sensor/fs/service hooks, and add its target
   triple to `.github/workflows/ci.yml` (`msrv`, `targets`, `features`) and
   `.github/workflows/release.yml`.

## Phase 3: Implement Unprivileged Telemetry First

1. Implement Bucket A items cleanly inside the platform collector (`src/collect/`)
   and sensor mapper (`src/sensors.rs` or `src/collect/winsensors.rs`).
2. Design every parser for hostile/malformed inputs and unit-test it with
   captured fixtures (e.g., `tests/fixtures/` for binary ACPI/PerfLib blobs,
   inline strings for `wdutil`/`hwmon`/`fdinfo`).
3. Keep baselines exact:
   - Pair every cached/async reading with its capture timestamp and active
     context (interface, channel, source).
   - Reset baselines on read failure, counter wrap/regression, or source switch.
4. Keep feature gates intact: verify `--no-default-features` and every feature
   subset (`tui`, `net`, `storage`, `collector`, `storage,net`, `tui,net`).

## Phase 4: Privileged Helpers (Only When Earned)

Follow the platform's existing tier model:

- **Linux (two-tier + Pi mailbox):**
  - **Tier 1 (`bedside-read`, `cap_dac_read_search=ep`):** open fixed read-only
    sysfs/debugfs counter files at startup, immediately drop all capabilities
    to zero and set `PR_SET_NO_NEW_PRIVS` before reading stdin. Never open
    arbitrary paths after startup.
  - **Tier 2 (`bedside-smart`, `cap_dac_read_search,cap_sys_rawio,cap_sys_admin=ep`):**
    NVMe/SATA SMART ioctls only.
  - **Pi (`bedside-vcio`, `cap_dac_override=ep`):** open `/dev/vcio` and drop
    all capabilities immediately.
- **macOS (`bedside macos-helper` LaunchDaemon):**
  - Strictly read-only commands; binary and all parent directories must be
    root-owned (`check_root_owned`).
  - Keep `V\n` → `ok 2` compatible; advertise new commands in `C\n`
    (`HELPER_CAPS`) and invalidate cached capabilities on every reconnect
    (`Client::conn_gen()`).
  - Gate own-UID environment access (`EA <pid>`) behind `--allow-env`, peer
    UID checks, and before/after PID-reuse checks.
- **Windows (`bedside win-helper` LocalSystem service):**
  - Named pipe ACL must grant client read/write *without*
    `FILE_CREATE_PIPE_INSTANCE`; enforce per-connection deadlines, slot limits,
    and TTL response caching; never expose mutating actions.

Whenever you add or change a helper binary or capability:
- Update `install.sh` / `install.ps1`, `tools/deploy.sh`, `packaging/render.sh`,
  `.github/workflows/release.yml`, `.github/workflows/old-glibc.yml`,
  `INSTALL.md`, and `bedside service status` staleness/capability checks.
- Add round-trip fuzz coverage in `src/fuzzing.rs` for any new wire codec.

## Phase 5: Wire Every User-Facing Surface

Verify each new metric or behavior across all surfaces:
- Host TUI boxes (`src/tui/btop/`), hover crosshairs, and Sensors (`⁷sensors`)
- Standalone TUI (no daemon running: check `local_refresh` paths!)
- Fleet view (`src/tui/fleet.rs`, `src/tui/fleet/table.rs`: cards, table, period)
- CLI views (`bedside show`, `tail`, `summary`, `export`, `status`, `ports`)
- History collector sync (`src/collector/mod.rs`) if adding new journal/snapshot types
- Docs: update `docs/METRICS.md`, `docs/PROTOCOL.md`, and `INSTALL.md` in the
  same PR.

## Phase 6: Local Build, Deploy, Live Verification, and Gate

Always validate on the real target hardware before opening a PR:

1. **Sweep for known review bugs** using
   [references/review-pitfalls.md](./references/review-pitfalls.md).
2. **Run the full local CI gate:**
   ```sh
   cargo fmt --all --check
   cargo clippy --locked --workspace --all-targets -- -D warnings
   cargo clippy --locked -p bedside --all-targets --no-default-features -- -D warnings
   RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p bedside-proto -p bedside-client
   python3 tools/check-links.py
   python3 tools/check-features.py
   cargo test --locked --workspace
   ```
3. **Build and deploy locally** (replacing the running daemon and helper on the
   dev machine so the owner can test immediately): use
   `./install.sh --fast --service` (or `.\install.ps1 -FromSource -Fast -Service`
   on Windows) for fast iterative dev deploys, reserving fat-LTO `--release`
   (`./install.sh --service`) for final verification and `bench-sample`
   baselines. Keep `cargo test --locked --workspace` in the default `test`
   profile (avoid fat-LTO `--release` for test runs).
4. **Verify live numbers under both idle and real load:**
   - Run `bedside bench-sample -n 5` and confirm sample cost stays low and free
     of one-time calibration skew.
   - Check `bedside status`, `bedside show -n 3`, `bedside summary --since 5m`,
     `bedside export --prom`, and `bedside --dump 160x45`.
   - Exercise idle vs. CPU/GPU/NPU/disk/network load to confirm counters scale
     plausibly (catch unit errors like MATUs vs. interrupts or DC vs. AC wall
     power immediately!).
   - Verify helper disconnect/reconnect and unprivileged fallback behavior.

## Phase 7: Ship Cleanly

1. Keep PRs cohesive: land platform bring-up first, then follow up with generic
   OS parity extras or polish if the diff grows large.
2. Include exact hardware specs, commands run, and live measured values in the
   PR description.
3. On review feedback, sweep related code for every instance of each finding,
   add regression tests (including fuzz/codec edge cases), batch fixes into one
   push, reply with commit SHA, and resolve threads.
