# Adding Platform and Hardware Support to bedside

This guide explains how to bring a new hardware platform, SoC, GPU/NPU, laptop,
SBC, or operating system up to first-class support in `bedside`. It distills the
engineering taste, target parity bar, helper architecture, and real lessons
from bringing up Apple M1 Pro, Apple M6, Qualcomm Snapdragon X2 Elite (on both
Windows 11 ARM64 and Linux aarch64), an AMD Ryzen desktop on Windows 11 x64,
and Raspberry Pi 4.

If you are using an AI coding agent in this repository, invoke the repo skill
[`.agents/skills/add-platform-support/SKILL.md`](../.agents/skills/add-platform-support/SKILL.md)
for the step-by-step runbook, hardware probe scripts, and pre-push review
checklist.

## Philosophy and Taste: How Far to Go

`bedside` is intentionally small (~2.4–3.4 MB binary, four direct runtime
dependencies, sub-2 ms sampling) and strict about signal quality. When bringing
up new hardware, hold every change to these principles:

| Principle | Do | Don't |
| --- | --- | --- |
| **Truth over completeness** | Omit a metric if the hardware or driver has no real counter. | Fabricate zeros (`txdrop = 0`) or fake proxies (`PagefileUsage - private WS` as swap; idle power-domain wake flag as NPU compute `%`). |
| **Unprivileged first** | Use direct kernel/OS APIs (sysfs, netlink, IOKit/IOReport/CoreWLAN, Win32/D3DKMT/DXCore) with zero subprocesses per sample. | Require root for metrics available unprivileged, or shell out on the 1–2 s sampling loop. |
| **Non-blocking slow probes** | Put >5 ms calls (`wdutil`, `IOReport` CCA, `powermetrics`, SMART ioctls) on a background thread or 30 s–5 min timer. | Block the daemon's sampling/event loop on slow IPCs or subprocesses. |
| **Tiered, read-only helpers** | Add privileged reads to the narrowest existing read-only helper tier; drop capabilities immediately after startup where possible. | Create a new helper binary per hardware vendor, or add mutating operations (`kill`, `renice`, writes) to a privileged helper. |
| **Honest estimates (`≈`)** | When no wall/system power meter exists, use a physical model (RPi4) or battery-calibrated OLS (`PowerEst`), prefix with `≈` everywhere, and let real hardware sensors override it automatically. | Present estimated watts as measured hardware readings, or integrate charging power into consumption kWh. |
| **Human-readable sensors** | Map raw SMC 4CC keys, hwmon names, and ACPI `_STR` thermal zones into iStat-style names (`CPU Die`, `SoC Rail 1.1`, `USB-C Port 1`) in canonical groups. | Dump raw register codes (`Te02`, `\_SB.TZ0`, `nsphvx0`) into `⁷sensors`. |
| **Minimal dependencies & protocol stability** | Reuse protocol 4 series names and `INFO` keys; bind OS libraries via manual FFI/`dlopen`; keep binary and RSS lean. | Pull in heavy crates for one vendor, or break protocol 4 compatibility with older daemons/clients. |
| **Cross-surface parity** | Propagate new metrics and `≈` indicators to Host TUI, standalone TUI (no daemon), Fleet (including multi-boot `machine` clustering with paused standby and instant failover; [docs/FLEET.md](FLEET.md)), `show`/`tail`, `summary`, `export`, and `collector`. | Wire a metric into one TUI panel while leaving standalone mode, Fleet, or CLI reports blank or inconsistent. |

## Target Parity Matrix

Full platform support means auditing all ten subsystems and implementing
everything the hardware genuinely exposes:

| Subsystem | Target metrics & metadata | Where it lives |
| --- | --- | --- |
| **CPU & Topology** | `cpu`, `c.N`, `cpu.{e,s,p}`, `cores.types` (`E`/`S`/`P` grid), `cpu.mhz` + `cpu.{e,s,p}.mhz`, `cpu.irq`, `intr`, `procs`, `procs.threads` | `src/collect/{linux,macos,windows}.rs`, `crates/bedside-proto/src/{info,series}.rs`, `src/tui/btop/cpu.rs` |
| **GPU & Media** | `gpu.<p>` (model + core count), `gpu_series.<p>`, util, unified/dedicated VRAM, live core clock (`gN.sm`), temp, power, `media.enc`/`media.dec` (or `gN.enc`/`dec`), per-PID GPU/VRAM | `src/collect/{linux,macos,darwin,nvml,wingpu}.rs`, `src/procgpu.rs` |
| **NPU / ANE** | `npu=` model, `npu.u` or `ane.u`, `npu.mem`/`npu.memt`, `t.npu`, `p.npu` | `src/collect/{qcom,macos,wingpu,winperf}.rs`, `src/tui/btop/cpu.rs` |
| **Memory** | OS-native split, `mem.comp`, `mem.press`/`mem.press.pct`, `swap`/`swap.in`, `mem.bw` (GB/s) | `src/collect/{linux,macos,windows}.rs`, `src/tui/btop/mem.rs` |
| **Power & Battery** | `p.sys`, `p.cpu`, `p.gpu`, `p.dram`, `p.in`, `batt`/`ac`/`batt.w`, `power_method`, `power_est`/`power_est.gpu`, Power Plan/Mode, charge limits, peripheral BT/HID batteries | `src/energy.rs`, `src/collect/{linux,macos,windows,rpi_power}.rs`, `src/sensors.rs` |
| **Storage & SMART** | `d.<d>.{r,w,u,rio,wio,await}`, `fs.<label>.dev`, NVMe/SATA SMART (`health`/`wear`/`spare`/`err` + drive temp), ZFS/mdraid | `src/collect/{fs,storage_health,linux,macos,windows}.rs` |
| **Network & Wi-Fi** | `n.<if>.{rx,tx,rxpk,txpk,rxerr,txerr,rxdrop,txdrop}`, `tcp.{estab,retrans,active,passive}`, unprivileged `wifi.{rssi,noise,rate,cca}` + `wifi.channel` (with PHY mode) | `src/collect/{nl80211,darwin,macos,windows}.rs`, `src/macos_helper.rs` |
| **Thermal & Sensors** | Die + per-core `t.c.N` (or honest cluster `t.cpu.{e,p,s}` when per-core sensors are absent), `thermal` (0..4 throttle level), fans + targets, readable sensor labels & canonical groups | `src/sensors.rs`, `src/collect/winsensors.rs` |
| **Processes & `O` Page** | Live `threads`, native grouping (cgroups/systemd, `.app` bundles, `svc:<name>`), arch/emulation badges, `Inspect`, `O` → `f`/`t`/`e`, `ports --env` | `src/procs.rs`, `src/win/procs.rs`, `src/tui/{panels,procpage}.rs`, `src/listening.rs` |
| **Service & Helpers** | User service (`bedside service enable`), read-only helper install/upgrade, staleness/capability checks in `bedside service status`, EcoQoS/low priority | `src/service.rs`, `src/{macos_helper,win_helper}.rs`, `src/bin/bedside-*.rs`, `install.sh`, `install.ps1`, `tools/deploy.sh` |

## The Privilege Helper Tier Model

Privileged helpers are strictly **opt-in** and **read-only**, grouped by
security boundary rather than by hardware vendor:

- **Linux:**
  - **Tier 1 — `bedside-read`** (`cap_dac_read_search=ep`): opens only fixed
    read-only sysfs/debugfs counter files at startup (RAPL/`amd_energy`,
    Qualcomm CDSP sleep stats and `msm` GEM memory), then immediately drops all
    capabilities to zero and sets `PR_SET_NO_NEW_PRIVS` before reading stdin.
    Any new root-only read-only counter file belongs here.
  - **Tier 2 — `bedside-smart`** (`cap_dac_read_search,cap_sys_rawio,cap_sys_admin=ep`):
    isolated strictly for NVMe/SATA SMART ioctls.
  - **Raspberry Pi — `bedside-vcio`** (`cap_dac_override=ep`): opens `/dev/vcio`
    mailbox and drops all capabilities immediately.
- **macOS (`bedside macos-helper` LaunchDaemon):**
  - Verifies root ownership of its binary and every parent directory before
    serving.
  - Keeps `V\n` → `ok 2` backwards-compatible and advertises optional commands
    via `C\n` (`HELPER_CAPS`); clients track connection generations
    (`conn_gen`) so `note.helper=stale` clears immediately when the helper is
    upgraded.
  - Sensitive own-UID environment reads (`EA <pid>`) are opt-in behind
    `--allow-env`, peer UID checks, and before/after PID-reuse checks.
- **Windows (`bedside win-helper` LocalSystem service):**
  - Serves stateless PerfLib V2 and service-map reads over a hardened named
    pipe (client ACLs omit `FILE_CREATE_PIPE_INSTANCE`, bounded deadlines,
    slot limits, TTL response caching). The separate [x64 CPU power opt-in](WINDOWS-RING0.md)
    adds fixed AMD RAPL MSR reads only (package only under Hyper-V); no PCI, SMN or board access.

## Case Studies from Recent Bring-Ups

### Apple M6 Mac mini (`#295`, `#297`)
- **What made it different:** 3-tier E/S/P core topology (`hw.perflevel{0,1,2}`),
  `PMP` energy channels, desktop Mac without a battery where DC logic-board
  rails reported 1.1 W while real AC wall draw was ~2.8 W, redacted
  unprivileged `net.inet.tcp.stats`, IOHID exposing only PMU sensors (no
  `eACC`/`pACC MTR Temp Sensor` per-core entries), `IOReportCreateSubscription`
  silently rejecting `AMC Stats` unprivileged despite listing it in the channel
  catalog, and no DRAM power rail in either `Energy Model` or `powermetrics`.
- **What we built:** Generic 3-tier `cores.s`/`cpu.s`/`cpu.{e,s,p}.mhz` and
  `E`/`S`/`P` grid labels; incorporated `AdapterEfficiencyLoss` into `p.sys`;
  added `ane.u`, `media.enc`/`dec`, `mem.bw` (retaining `PMP / DCS BW`
  alongside `AMC Stats` and deriving `has_*` flags from the granted
  subscription), `intr`, `procs.threads`, `fs.<label>.dev`, `.app` bundle
  grouping, iStat-style Apple Silicon SMC names (`#324`), SMC per-core
  temperatures `t.c.0..11` mapped from M6's `temp-sensor` hardware map
  (`E0..E5`, `S6..S7` hotspot diode pairs, `P8..P11`, keeping aggregate `t.cpu`
  on `TCMb`; `#330`), helper `R`/`T` endpoints, and helper startup `INFO`
  refresh (`#327`).
- **Taste call:** Filtered `Interrupt Statistics` strictly to first-level
  interrupt counts after live verification showed raw channel sums mixed
  handler MATUs (220k/s vs. 400/s real interrupts). Left `txdrop` and M6
  `p.dram` unset instead of publishing fabricated values.

### Apple M1 Pro MacBook Pro (`#301`)
- **What made it different:** Different IOReport channel names from M6 (`PMP /
  DCS BW` named `"RD+WR"`, plus exact `AMC Stats / Perf Counters / DCS`), no
  `SoC Stats / Device States` (`VENC_SYS`, `AVD_SYS`) video codec channels,
  power-gated idle GPU SMC diodes (`Tg0*` reading `0–9.2 °C`), and `Te00/01/02`
  die summary sensors that were falsely inflating E-core counts.
- **What we built:** Exact `AMC Stats` `mem.bw` with `PMP` fallback; fallback
  `PMP` IOReport channels (`*AVE*Flo*`/`*AVD*Flo*`, subscribed only when
  `SoC Stats / Device States` lacks them) for `media.enc`/`media.dec` (`#330`); GPU core
  count in `gpu.m0`; iStat-style M1 SMC labels, triplet deduplication, dropping
  spurious `Ta0<digit>` ADC keys (`#324`, `#327`), idle GPU die fallback, and NVMe temp;
  unprivileged CoreWLAN `wifi.channel` (with PHY mode) + background IOReport
  `wifi.cca`; unprivileged macOS Power Mode; decoded socket endpoints in
  `O` → `f`; helper `C`/`I`/`H`/`EA` + live thread counts.
- **Taste call:** Probed `SoC Stats / Cluster Power States / ANE0` and
  intentionally **omitted** `ane.u` on M1–M5 (reaffirmed in `#330`) because it
  only reflects power-gate wake state, not Neural Engine utilization.

### Qualcomm Snapdragon X2 Elite on Windows 11 ARM64 (`#296`, `#298`, `#303`)
- **What made it different:** 18-core hybrid ARM64 SoC (`GetSystemCpuSetInformation`),
  unified Adreno GPU memory (dummy 128 MiB DXGI carveouts), bidirectional
  Adreno WDDM `"Video Engine 1/2/3"` codec pipes, Hexagon NPU via DXCore +
  `D3DKMT`, raw ACPI thermal zones (`\_SB.TZ0`) exposing only 3 CPU cluster
  zones (`CPU Cluster 0/1/2`) rather than 18 per-core sensors, `svchost`
  service hosting, Prism x64/x86 emulation, and S4U / Session 0 deployment.
- **What we built:** 3-tier E/P/S cores + per-tier clocks; unified GPU with
  live core clock (`g0.sm` via `KMTQAITYPE_NODEPERFDATA`), cleaned GPU naming
  (`Qualcomm Adreno X2-90`, matching Linux), direction-explicit WDDM video
  engine classification (`gN.enc`/`gN.dec` when dedicated), NPU
  (`npu.u`/`mem`/`memt`, plus `t.npu` and `"npu"` sensor group from ACPI
  `"NSP Thermal Zone"`; `#331`), and per-PID WDDM GPU/NPU; unprivileged ACPI
  DSDT/SSDT `_STR` thermal label parser; honest per-tier CPU cluster
  temperatures (`t.cpu.{e,p,s}`) mapped from LLC groups + ACPI `"CPU Cluster N"`
  zones (rendered in the CPU panel only when per-core `t.c.N` is absent;
  `#332`);
  `cpu.irq`/`intr`; `svchost` `svc:<name>` attribution; Windows `O` inspector +
  `ports --env`; Power Plan/Mode; `win-helper` service with TTL cache; and
  Windows 11 EcoQoS.
- **Taste call:** Rejected `PagefileUsage - private WS` as `swap` because it
  counts untouched commit rather than paged-out memory. Left Adreno's
  empirically verified bidirectional `"Video Engine"` WDDM nodes unclassified
  rather than misreporting encode workloads as `g0.dec`, and published honest
  cluster temperatures (`t.cpu.{e,p,s}`) instead of fabricating 18 per-core
  `t.c.N` readings. Kept `bench-sample` accurate on ARM64 by warming
  `cycles_to_ns` before timing baselines.

### Qualcomm Snapdragon X2 Elite on Linux aarch64 (`#299`, `#300`, `#302`)
- **What made it different:** Mainline ARM64 laptop with device-tree SoC
  discovery, `msm` DRM `fdinfo` + root-only GEM/CDSP debugfs, `ath12k` Wi-Fi 7
  per-dwell survey counters, V4L2 Iris hardware codec, Bluetooth HID peripheral
  batteries, and battery-only power reporting (no AC wall power sensor).
- **What we built:** Unprivileged `msm` DRM `fdinfo` + `nl80211` Wi-Fi 7
  channel/noise/CCA + V4L2 `media.dec` + devfreq/PD/thermal sensors + friendly
  hwmon names; consolidated `bedside-rapl` and Qualcomm debugfs reads into
  Tier-1 `bedside-read`; built the 2D CPU+GPU battery-calibrated AC power
  estimator (`PowerEst`, `≈W`) across every TUI/CLI/Fleet surface; guarded
  system battery discovery against `scope=Device` peripherals.
- **Taste call:** Consolidated per-vendor helpers into a single capability-based
  Tier-1 helper (`bedside-read`) instead of proliferating `bedside-qcom`,
  `bedside-amd`, etc.

### AMD Ryzen desktop on Windows 11 x64 (`#308`)
- **What made it different:** the first bare-metal x64 desktop on Windows:
  Ryzen 5 5600X (Zen 3, 6 cores / 12 threads, homogeneous), a Gigabyte AM4
  (B550) board with an ITE IT8688E SuperIO, RTX 3090 (NVML), NVMe and SATA
  SSDs, Ethernet and Wi-Fi 6, no battery, Windows 11 build 26300 with Memory
  Integrity (HVCI) and the vulnerable-driver blocklist on. No Energy Meter,
  Power Meter or CPU thermal zone exists. The board's only ACPI thermal zone,
  `\_TZ.TZ10` in an OEM SSDT, is a placeholder: its `_TMP` method returns
  the constant `0x0B54` (290.0 K, 16.9 °C) and `_PSV` returns the same value,
  so bedside published `t.cpu = 17` through 100 % CPU load and a permanent
  `thermal = 1` (Windows reports Throttle Reasons = 1 while `% Passive Limit`
  stays at 100). Linux on the same hardware reads Tctl at 40–45 °C at idle.
- **What we built:** the DSDT/SSDT parser that already reads `_STR` now also
  finds a ThermalZone whose `_TMP` is defined once and returns only an integer
  constant. When the zone also reads exactly that value, it is dropped from
  `t.cpu`, `thermal` and the sensors panel. Any doubt keeps the zone, and the
  parser is fixture-tested on the board's real `TZ10` bytes, every truncation
  and byte corruption. The "hottest zone" fallback for unnamed zones
  now needs a zone that has changed at least once, which catches frozen
  zones that read a stale field. The power box no longer tells Windows users
  to install the Linux `bedside-read` helper. The sensors panel lists each
  logical processor's clock, as on Linux.
- **Taste call:** the honest answer for this desktop is "no CPU temperature
  and no CPU power without a driver", not a plausible-looking 17 °C. Both
  need ring-0 reads (SMN, MSRs, SuperIO ports), so they're left to an opt-in,
  read-only helper ([#309](https://github.com/theontho/bedside/issues/309)).

Survey (unprivileged daemon at Medium integrity; ✓ = shipped on `main`,
**new** = added in the `#308`–`#326` Windows x64 bring-up):

| Area | A: unprivileged | B: read-only helper | C: honest estimate | D: absent |
| --- | --- | --- | --- | --- |
| CPU & topology | ✓ `cpu`, `c.N`, `cpu.max`, `cpu.nbusy`, `cpu.irq`, `intr`, `ctxt`, `procs`, `procs.threads`, `cpu.mhz` (Actual Frequency, 4.4–4.6 GHz under load); **new** per-core clocks in the sensors panel | | | `cores.types`: Zen 3 is homogeneous |
| GPU & media | ✓ NVML `g0.u`, `mu`, `mem`, `memt`, `pw`, `pl`, `t`, `sm`, `mclk`, `thr`, `fan`, `ps`, `enc`, `dec`; per-process GPU %; **new** per-process VRAM via D3DKMT for NVML WDDM adapters (`#325`, closes [#310](https://github.com/theontho/bedside/issues/310)) | | | |
| NPU | | | | No NPU on a Zen 3 desktop |
| Memory | ✓ app, wired, compressed, cache, free, commit pressure, page files, `swap.in`/`swap.out`, `majflt` | | | `mem.bw`: AMD Data Fabric counters must be programmed (MSR writes), which a read-only helper can't do |
| Power & battery | ✓ GPU board power (`g0.pw`), Power Plan and Power Mode; **new** the power note names the real reason on Windows | **new** `p.pkg` (and bare-metal `p.core`; package-only under Hyper-V/VBS) from AMD RAPL energy MSRs `0xC001029B`/`0xC001029A` via opt-in `win-helper --pawnio` (`#317`, `#326`; [docs/WINDOWS-RING0.md](WINDOWS-RING0.md)) | ✓ `summary` energy as (measured parts + `baseline_watts`) / `psu_efficiency` | `p.sys`, `p.in`: no Energy Meter, Power Meter or battery (GPU-only watts are explicitly qualified in the fleet, `#319`/`#333`, closing [#311](https://github.com/theontho/bedside/issues/311)) |
| Storage | ✓ per-disk rates and busy %, `rio`/`wio`/`await`, NVMe SMART and Composite temperature, `fs.<label>.dev` | SATA SMART and temperature: `SMART_RCV_DRIVE_DATA` needs a read/write handle on the physical drive (works elevated, access denied at Medium integrity); ATA protocol-specific queries fail even elevated | | |
| Network & Wi-Fi | ✓ Ethernet, Wi-Fi and Tailscale rates, packets, errors and drops; TCP counters; Wi-Fi signal and rate when associated (the adapter was idle during the survey) | | | Wi-Fi noise and channel utilization: no Windows API |
| Thermal & sensors | ✓ GPU die and fan (NVML), NVMe temperatures; **fixed** the constant ACPI zone no longer appears as `t.cpu`, `thermal` or a sensor | Tctl/Tdie (SMN `0x59800`) and per-CCD temperatures (SMN `0x59954`+); IT8688E fans, board temperatures and voltages ([#309](https://github.com/theontho/bedside/issues/309)) | | `thermal`: the board has no real ACPI passive zone |
| Processes | ✓ threads, `svc:<name>` grouping, architecture badges, inspector, `ports` | ✓ Per-process energy (`W est`) once opt-in `win-helper --pawnio` supplies `p.pkg` (`#317`) | | |
| Service & helpers | ✓ `bedside service status` (task, service, optional `bedside-helper`), EcoQoS | **new** opt-in HVCI-compatible PawnIO 2.2.0 reader behind `win-helper --pawnio` (`#317`, `#326`, [docs/WINDOWS-RING0.md](WINDOWS-RING0.md)) for AMD RAPL MSRs; SMN/SuperIO remain open in [#309](https://github.com/theontho/bedside/issues/309) | | |

### Raspberry Pi 4 (`#295`)
- **What made it different:** Zero hardware current/power sensors anywhere on
  the board (not even behind root/I²C), slow microSD, and `/dev/vcio` gated on
  the `video` group.
- **What we built:** Physical software power model (`power_method=model`, `≈W`)
  combining CPU/V3D utilization, DVFS voltage/frequency, die leakage, active
  peripherals, and PSU efficiency; minimal `bedside-vcio` helper for core volts
  and PMIC temp; automatic override when an external `ina2xx` I²C sensor is
  attached.

## Verification Checklist Before Opening a PR

1. **Local gate:**
   ```sh
   cargo fmt --all --check
   cargo clippy --locked --workspace --all-targets -- -D warnings
   cargo clippy --locked -p bedside --all-targets --no-default-features -- -D warnings
   RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p bedside-proto -p bedside-client
   python3 tools/check-links.py
   python3 tools/check-features.py
   cargo test --locked --workspace
   ```
2. **Real hardware verification:** Deploy locally on the target machine
   (`./install.sh --fast --service` or `.\install.ps1 -FromSource -Fast -Service`
   for fast iterative dev deploys; full fat-LTO `--release` for final
   verification and `bench-sample` latency baselines), restart its daemon and
   helper, and inspect `status`, `show`, `summary`, `export --prom`, and
   `--dump` under both idle and real CPU/GPU/disk/network load. Keep
   `cargo test --locked --workspace` in the default `test` profile (avoid
   fat-LTO `--release` for test runs).
3. **Documentation & fuzzing:** Update [docs/METRICS.md](METRICS.md),
   [docs/PROTOCOL.md](PROTOCOL.md), and [INSTALL.md](../INSTALL.md), and add
   round-trip fuzz coverage in `src/fuzzing.rs` for any new wire format.
