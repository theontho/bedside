# What it measures

Every series has a short name (`cpu`, `mem.used`, `t.cpu`, `g0.u`, ...);
[PROTOCOL.md](PROTOCOL.md#series) lists them with their units.
`bedside export --since 10m --metrics '*'` prints all a host records;
without `--metrics` the per-core ones (`c.N`) are left out.

**Linux** (every second; sensors and slow NVML fields every 10 s; processes
every 30 s):
- CPU: total, per core, the busiest core and how many cores are at or
  above 80 % (`cpu.max`, `cpu.nbusy`: single-thread saturation the average
  hides), and the user/system/iowait/nice split; on hybrid/heterogeneous CPUs
  (Snapdragon X/X2, Intel Hybrid, ARM big.LITTLE), efficiency, performance,
  and super cluster averages (`cpu.e`, `cpu.p`, `cpu.s`, `cores.types`) and
  per-tier clocks (`cpu.e.mhz`, `cpu.p.mhz`, `cpu.s.mhz`); interrupt time,
  time stolen by the hypervisor, context switches and interrupts every 30 s;
  1/5/15-minute load; mean frequency and per-core temperatures (Intel coretemp
  or Qualcomm thermal zones) every 5 s (each core's own frequency is in the
  sensors box, not stored); PSI pressure from the exact `total` counters, as %
  of time (`psi.*`) and as stalled ms per second (`stall.*`).
- Memory split like macOS: app, wired (unreclaimable kernel memory:
  SUnreclaim, kernel stacks, page tables, per-CPU), compressed (zram), cache
  and free; dirty, writeback, slab and huge pages every 30 s; swap and zram;
  ZFS ARC. Inside a constrained Linux container
  (Docker, Kubernetes, Podman, LXC), [cgroup v2 quota awareness](#linux-container-and-cgroup-v2-quotas)
  reflects the container's effective `memory.max` / `cpu.max` limits instead
  of raw host totals.
- Disks: read/write rate and busy %; requests per second and their mean
  time (`rio`, `wio`, `await`) every 30 s; space per filesystem
  (`fs.<label>.used/avail/size`, one entry per device, ZFS pool or APFS
  container, with the disks underneath it) and its inodes
  (`iused`, `itotal`) where their number is fixed; storage health every
  60 s for ZFS pools (`zfs.<pool>.state`) and mdraid arrays
  (`md.<name>.state`, `md.<name>.degraded`) from `/proc`, plus unprivileged
  NVMe controller state (`d.<dev>.health`) from `/sys/class/nvme`; and
  NVMe/SATA SMART health, wear, available spare, power-on hours and media
  errors (`d.<dev>.health`, `.wear`, `.spare`, `.err`) every 5 minutes for
  NVMe/SSD or every 30 minutes for rotational SATA drives, read directly
  when permitted or via the
  [bedside-smart helper](../INSTALL.md#tier-2-bedside-smart-cap_dac_read_searchcap_sys_rawiocap_sys_admin).
- Network: rates and totals since boot of the physical interfaces, with
  packets, errors and drops every 30 s, and TCP connections, opens and
  retransmissions for the whole machine. [Tunnels and virtual
  interfaces](#network-interfaces) are reported separately.
- Wi-Fi signal, noise, link rate, channel utilization, and operating channel
  (`wifi.rssi`, `wifi.noise`, `wifi.rate`, `wifi.cca`, `INFO` `wifi.channel`)
  every 10 s via unprivileged `nl80211`, falling back to `/proc/net/wireless`
  for signal and noise.
- Temperatures and throttling: the CPU (`t.cpu`; further packages `t.cpu1`,
  ...), NVMe and SATA drives (a spinning disk that does no I/O is read only
  every 30 minutes, because reading it may keep it from going to standby),
  and thermal throttling level (`thermal` 0–4) from
  `/sys/class/thermal/cooling_device*`.
- Battery charge, AC state, time left (`batt`, `ac`, `batt.min`), automatic
  debounced AC/battery marks (`power: AC connected` / `power: on battery`),
  and on laptops without an AC power sensor a battery-calibrated 2D CPU+GPU
  AC power estimator (`INFO` `power_est`, `power_est.gpu`) marked with `≈`.
- Raspberry Pi: GPU use (`v0.u`), the firmware's under-voltage alarm
  (`pi.uv`), and on Raspberry Pi 4 / 400 / CM4 (when no hardware power sensor
  is present) a software power model estimating whole-board AC wall power
  (`p.sys`), CPU power (`p.cpu`), and V3D GPU power (`p.gpu`) from CPU
  utilization, frequency, core voltage, V3D utilization, die temperature, and
  active onboard peripherals (Ethernet, Wi-Fi, Bluetooth, HDMI), marked with
  `≈` (`power_method=model`). Live core voltage and PMIC die temperature are
  read from `/dev/vcio` directly (when in the `video` group) or via the
  optional [bedside-vcio helper](../INSTALL.md#raspberry-pi), falling back
  to the BCM2711 DVFS `V(f)` curve otherwise. An external I²C `ina2xx`
  (`ina219`/`ina226`/`ina260`) hwmon power sensor is read directly as
  `p.module` and supersedes the model.
- Jetson AGX Orin: the module's input power and its three rails
  (`p.module`, `p.module.gpu_soc`, `p.module.cpu_cv`, `p.module.5v`).
- NVIDIA GPUs through NVML (a GPU that takes over a quarter of a second to
  answer is read less often), loaded with dlopen: utilization, memory, power,
  clocks, throttle reasons, fan, P-state, NVENC/NVDEC utilization,
  per-process VRAM and SM use. On Jetson, [GPU load](#jetson-gpu-load)
  can also come from the Linux platform driver.
- AMD GPUs and APUs from `gpu_metrics`, including the APU CPU/SoC/GFX power
  split.
- Intel integrated and discrete GPUs (`i915` and `xe` DRM/hwmon, `iN.*`):
  utilization from GT idle residency (`rc6_residency_ms` / `idle_residency_ms`)
  or `gpu_busy_percent`, clock frequency (`iN.sm`), and on discrete GPUs
  power (`iN.pw` from `power1_*` or `energy1_input`), power limit (`iN.pl`),
  temperature (`iN.t`), and VRAM (`iN.mem`, `iN.memt`) where exposed in sysfs.
- Qualcomm Snapdragon SoCs (Adreno GPU `qN.*`, Hexagon NPU `npu.u`/`t.npu`,
  and Iris hardware video codec `media.dec`):
  unprivileged Adreno busy % and resident memory from `msm` DRM `fdinfo` (with
  devfreq runtime PM fallback), GPU clock (`qN.sm`), shared GPU memory budget
  (`qN.memt`), per-core and multi-zone SoC/GPU/NPU temperatures, V4L2 video
  codec activity (`media.dec`, also supporting Venus/Hantro/RKVDEC), and
  Hexagon CDSP online state; with the optional
  [bedside-read helper](../INSTALL.md#tier-1-bedside-read-cap_dac_read_search-open-and-drop),
  adds Hexagon NPU active % (`npu.u` from 19.2 MHz XO CDSP sleep residency) and
  authoritative global `msm` GEM resident memory (`q0.mem`).
- RAPL CPU power across all sockets (`package-*` summed into `p.pkg`), all
  `core` and `dram` child zones (`p.core`, `p.dram`), platform power (`psys`
  as `p.psys`), and AMD `amd_energy`/`zenergy` hwmon energy counters (`Esocket*`,
  `Ecore*`) when powercap is absent or unreadable. Reads counters directly
  when permitted or via the [bedside-read helper](../INSTALL.md#tier-1-bedside-read-cap_dac_read_search-open-and-drop).
  On an Intel Xeon D-1541, the helper was verified with live package
  (`p.pkg`) and DRAM (`p.dram`) readings. Fixture tests cover multi-socket
  summation, multiple child zones (`core` + `dram`), `psys`, `amd_energy`/`zenergy`,
  and legacy 4-field helpers.
- Process count, system-wide thread count (`procs.threads`), and opt-in Linux
  cgroup v2 / systemd unit historical series (`cg.<label>.cpu`, `.mem`, `.r`,
  `.w`) when `[cgroups]` is configured (docs/CONFIG.md).
- Every hwmon sensor (temperatures, fans, voltages, currents, power) for the
  sensors box, plus devfreq memory/cache clocks (DDR Clock, DDR Demand,
  System Cache/LLCC), display brightness, CPU governor, ACPI power profile,
  battery charge limit, online USB-C PD supplies, and peripheral
  (`scope=Device`) Bluetooth/HID batteries; chassis fans (`fan.N`), the
  hottest motherboard sensor (`t.board`) and battery power (`batt.w`) are
  also stored.

**macOS** (every 2 s, no sudo):
- CPU per core with efficiency/performance (and on 3-tier M6+ chips, super)
  cluster averages, the busiest core and the cores at or above 80 %;
  1/5/15-minute load; active-residency weighted CPU frequency (`cpu.mhz`,
  Apple Silicon via IOReport DVFS + `pmgr` / `pmgr-child` tables).
- Memory as Activity Monitor computes it, split into app, wired, compressed,
  cached files and free, and swap; the memory-pressure percentage
  (`mem.press.pct`, 0–100 as Activity Monitor shows) and jetsam band
  (`mem.press`: 1 normal, 2 warn, 4 critical), decompressions per second and
  what the compressor holds uncompressed.
- Wi-Fi, Ethernet, Tailscale and [other VPN](#network-interfaces) traffic,
  separately, with totals since boot, plus 30 s packet, error and drop rates
  on physical interfaces (`IFMIB_IFDATA`) and TCP connection/retransmit stats
  (`tcp.estab`, `tcp.retrans`, `tcp.active`, `tcp.passive`, vended via
  `macos-helper` `T` or direct `sysctl`).
- Wi-Fi PHY stats (`wifi.rssi`, `wifi.noise`, `wifi.rate`, `wifi.cca`, and
  `wifi.channel` including PHY generation such as `5g153/80 ax`) every 10 s:
  read from `macos-helper` (`wdutil info`) when active, with an unprivileged
  fallback via CoreWLAN (`CWInterface` `rssiValue`, `noiseMeasurement`,
  `transmitRate`, `wlanChannel`, `activePHYMode`) and IOReport
  (`Channel / CCA Last Reported`, sampled on the background poller thread) when
  the helper is not installed or omits a field (no sudo or Location Services
  required).
- Every physical disk, including external drives attached later (looked
  for every 60 s); disk images are skipped; read/write throughput, busy %,
  and 30 s read/write IOPS and mean latency (`d.<d>.rio`, `.wio`, `.await`),
  plus unprivileged internal NVMe SMART health, wear, spare, power-on hours
  and media errors every 5 minutes via `IOKit` `NVMeSMARTLib.plugin`.
- From IOReport: CPU, GPU, ANE and DRAM power (on M6+, where unprivileged
  `Energy Model` omits CPU/ANE rails, `macos-helper` vends `powermetrics`
  power when running and unprivileged `p.cpu` falls back to `PMP` / `Energy`
  histograms), GPU utilization, Apple Neural Engine active residency (`ane.u`),
  hardware video encoder/decoder residency (`media.enc`, `media.dec`), unified
  memory bandwidth (`mem.bw` via exact `AMC Stats` / `Perf Counters` `DCS`
  byte counters, falling back to `PMP` / `DCS BW` histograms), and Apple Silicon CPU/GPU
  clock frequencies (`cpu.mhz`, per-tier `cpu.{e,s,p}.mhz`, `m0.clk`) mapped
  from DVFS state residency via `pmgr` / `pmgr-child` `voltage-states*` tables.
- GPU unified memory in use and allocated (`AGXAccelerator` PerformanceStatistics,
  plus GPU core count from `gpu-core-count` in `gpu.m0`) on Apple Silicon; on
  Intel Macs and eGPUs (when Apple Silicon `IOReport` and `AGXAccelerator` are
  absent), generic `IOAccelerator` `PerformanceStatistics`
  (`Device Utilization %`, `vramUsedBytes`/`inUseSystemMemory`, `VRAM,totalMB`)
  populates `g0.u`, `g0.mem`, and `g0.memt` without sudo.
- From the SMC (no sudo): whole-system power (`PSTR`, every sample; on
  desktop Macs without a battery, plus `PowerTelemetryData`
  `AdapterEfficiencyLoss` for the internal AC/DC PSU) and built-in display
  power (`PDBR`/`PBwo`).
- Whole-machine power from `AppleSmartBattery` `PowerTelemetryData`
  (`WallEnergyEstimate` on desktop Macs, else `SystemLoad`) when the SMC is
  unavailable.
- Temperatures (IOHID and AppleSMC die sensors, including per-core `t.c.N`
  on Apple Silicon), thermal pressure, battery and AC state, hardware
  interrupt rate (`intr` via `IOReport` `Interrupt Statistics (by index)` every
  30 s), and system-wide thread count (`procs.threads` via Mach
  `processor_set_statistics` every 30 s).
- Filesystems (`fs.<label>.*`) linked to their backing physical whole disk(s)
  via IOKit (`fs.<label>.dev`, enabling SMART badges on APFS volumes) plus
  fixed-table inodes on non-APFS volumes (HFS+, UFS).
- Fans (`fan.N`, plus target RPM `F<N>Tg` in sensors), Bluetooth/Apple HID
  peripheral batteries (`AppleDeviceManagementHIDEventService` in sensors),
  battery power (`batt.w`, + charging / − discharging) and
  on laptops the power drawn from the adapter (`p.in`, 0 on battery);
  for the sensors box every SMC temperature, power, voltage and current key
  (falling back to IOHID GPU temperature when Apple Silicon GPU diodes are
  power-gated at idle), the active macOS Power Mode (`Low Power`, `Automatic`,
  `High Power` via `IOPMCopyActivePMPreferences`), and the battery's health,
  cycles, charge rate, time remaining and adapter watts.

**Windows** (every second, no administrator rights; Windows 10 or Windows
Server 2016 and newer, which is what Rust supports):
- CPU per logical processor, with the busiest core and the cores at or
  above 80 % and the user/system split, plus DPC/interrupt CPU % (`cpu.irq`)
  and interrupt rate (`intr`, /s) from `SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION`,
  context switches (`ctxt`, /s, every 30 s) from `SystemPerformanceInformation`,
  and system-wide thread count (`procs.threads`, every 30 s) from
  `GetPerformanceInfo`;
  on hybrid CPUs (Snapdragon X / X2, Intel Hybrid, AMD Zen 4c/5c), efficiency,
  performance, and (on 3-tier chips) super cluster averages (`cpu.e`, `cpu.p`,
  `cpu.s`, and `cores.e` when efficiency cores form the leading prefix) from
  `GetSystemCpuSetInformation`, plus per-cluster frequencies (`cpu.e.mhz`,
  `cpu.p.mhz`, `cpu.s.mhz`) from Processor Information's Actual Frequency.
  `cpu.mhz` is the mean of Processor Information's Actual Frequency across
  logical processors with a reading over the interval. Without it,
  `CallNtPowerInformation` every 5 s gives a rough clock that may miss turbo boost.
  The background daemon and `bedside-helper` opt into Windows 11 Efficiency Mode
  (EcoQoS) so 1 Hz ticks stay on efficiency cores.
- On machines that expose thermal zones, bedside reads ACPI DSDT/SSDT
  `_STR` descriptions from `HKLM\HARDWARE\ACPI\{DSDT,SSDT}` (unprivileged)
  to give zones friendly names and canonical groups (`cpu`, `gpu`, `soc`,
  `board`, etc.) instead of raw ACPI paths. `t.cpu` tracks the hottest active
  CPU zone (falling back to the hottest active zone that has been seen to
  change when firmware provides no `_STR` descriptions), a dedicated GPU
  thermal zone (such as Qualcomm's
  `GPU Thermal Zone`) feeds `g0.t` on single-iGPU hosts, and `thermal`
  reports the passive throttling level (`0` nominal, `1` fair, `2` serious,
  `3` critical) from `% Passive Limit` and `Throttle Reasons`. On
  heterogeneous multi-cluster hosts whose ACPI `_STR` exposes
  `"CPU Cluster N"` thermal zones mapped cleanly to distinct
  `LastLevelCacheIndex` clusters (such as Snapdragon X2 Elite), `t.cpu.e`,
  `t.cpu.p`, and `t.cpu.s` record the hottest measured cluster in each tier
  (a tier is omitted when no matching cluster zone is active, and the series
  share the same PerfLib V2 / `bedside-helper` access requirements as
  `t.cpu`). Thermal Zone
  Information's High Precision Temperature is in tenths of a kelvin; zero
  (inactive) and readings outside 0–125 °C are ignored. The zones are read
  every 5 s and held between readings. Desktop boards often have one zone
  whose `_TMP` returns a fixed number rather than reading a sensor (one AM4
  board's `\_TZ.TZ10` returns 16.9 °C at any load, with its passive trip
  point at the same value). When the ACPI tables show a zone's `_TMP` always
  returning one constant and the zone reads exactly that, the zone is left out
  of `t.cpu`, `thermal` and the sensors panel. Such a desktop then has no
  `t.cpu`: Windows offers no unprivileged CPU die temperature there
  (see [PLATFORM-SUPPORT.md](PLATFORM-SUPPORT.md#amd-ryzen-desktop-on-windows-11-x64-308)).
- Where available, Energy Meter gives interval-average watts from changes
  in Energy (picowatt-hours) and Time (milliseconds). `p.cpu` sums the
  `cpu_cluster_*` rails; `p.gpu`, `p.npu`, `p.dram` and `p.sys` are the
  GPU, NPU, memory and whole system (with ACPI `Power Meter` as a fallback
  for `p.sys` when Energy Meter lacks a `system` rail). Additional SoC rails
  (`soc`, `infra`, `multimedia`, `usbc_total`) appear in the Sensors panel.
  The system reading already includes the components. `p.in` is the `psu_usb`
  adapter input; it leaves a gap on battery or when the meter reports no
  positive input on AC. Energy Meter, Power Meter and Actual Frequency share
  one PerfLib V2 query per sample; the slower thermal zones use a separate
  query. Neither needs WMI or PDH.
  In non-interactive standard logons (per-user S4U Scheduled Task, SSH,
  remote terminals) where Windows denies direct PerfLib V2 access, bedside
  automatically falls back to the optional read-only `bedside-helper`
  service (`bedside service enable --helper`, see INSTALL.md).
  The sets and rails depend on the hardware and firmware.
- Windows x64 [optional CPU power](../INSTALL.md#windows-x64-optional-cpu-power):
  on supported AMD Zen CPUs `p.pkg` is RAPL package power when `p.cpu` is
  unavailable. `p.core` sums physical cores once each, not SMT siblings;
  it is part of package power, not additional power. It is sampled only on
  bare metal while clients poll. Hyper-V root partitions get package only;
  guests and Intel CPUs are unsupported. Energy deltas use precise monotonic
  capture intervals, about one second. A plausible single 32-bit wrap is
  counted; detected resets, partial or stale data leave gaps. Neither is wall power.
- A 1/5/15-minute load average. Windows keeps none, so bedside computes the
  Unix one: runnable threads counted every 5 s, damped the same way, along
  with `procs.blk` (threads waiting on paging/memory I/O).
- Memory: app, kernel (non-paged pool), compressed (`mem.comp`, from the
  `"Memory Compression"` system process working set), cache (the standby list
  and the system cache), free and available, as Task Manager counts them;
  commit-charge pressure (`mem.press.pct`, `mem.press`); page files as swap,
  plus `majflt` (hard page fault read I/Os), `swap.in` (pages read from disk)
  and `swap.out` (pagefile writes) from
  `NtQuerySystemInformation(SystemPerformanceInformation)`.
- Disk I/O per physical disk (read/write rate, busy %, plus 30 s read/write
  IOPS and mean latency `d.<d>.rio`, `.wio`, `.await` from
  `IOCTL_DISK_PERFORMANCE`), drive temperatures
  (`t.diskN` via `IOCTL_STORAGE_QUERY_PROPERTY` `StorageDeviceTemperatureProperty`,
  every 5 s, when reported by the drive), space per fixed drive and per volume
  mounted in a folder (mapped to backing physical disk(s) `fs.<label>.dev` via
  `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS` so SMART badges attach directly to
  volumes), and network rates, totals, and 30 s packet/error/drop rates
  (`rxpk`, `txpk`, `rxerr`, `txerr`, `rxdrop`, `txdrop`) for Ethernet, Wi-Fi,
  mobile broadband, Tailscale and [other VPN](#network-interfaces) adapters,
  plus 30 s system-wide TCP stats (`tcp.estab`, `tcp.retrans`, `tcp.active`,
  `tcp.passive`) via `GetTcpStatisticsEx` (IPv4 + IPv6).
  An external disk on USB, FireWire or an SD slot is opened for each reading,
  so that it can be removed safely; fixed NVMe drives report SMART health,
  wear, spare, power-on hours and media errors every 5 minutes via
  `IOCTL_STORAGE_QUERY_PROPERTY` protocol-specific log queries without
  administrator rights, and fixed SATA/ATA drives report SMART health,
  temperature (`t.diskN` fallback when `StorageDeviceTemperatureProperty` is
  absent), wear, power-on hours, and reallocated/pending/offline sector errors
  (`d.<d>.err`) every 5 minutes (SSDs) or 30 minutes (rotational HDDs) via
  strictly read-only IOCTLs (`SMART_RCV_DRIVE_DATA`, `SMART_SEND_DRIVE_COMMAND`,
  `IOCTL_STORAGE_PREDICT_FAILURE`), directly when elevated or via the optional
  `bedside-helper` service.
- Wi-Fi signal strength (`wifi.rssi`) and link rate (`wifi.rate`) every 10 s
  via dynamically loaded `wlanapi.dll` (using the location-free
  `wlan_intf_opcode_realtime_connection_quality` path on Windows 11 24H2+,
  no Location permission required) when connected; gracefully skipped on
  headless servers or when WLAN AutoConfig is stopped.
- NVIDIA GPUs through `nvml.dll`, loaded dynamically without administrator
  rights: utilization, memory, power, clocks, throttle reasons, fan,
  P-state, NVENC/NVDEC utilization, and GPU temperature, fan and power in
  the sensors panel.
- AMD, Intel, Qualcomm Adreno and virtual GPUs (and NVIDIA when `nvml.dll` is
  absent) through DXGI (`dxgi.dll`) and D3DKMT (`gdi32.dll`), without
  administrator rights: engine utilization and dedicated or shared/unified
  GPU memory (including aperture segments on integrated GPUs with a small
  carveout), skipping software renderers (Microsoft Basic Render Driver) and
  deduplicating adapters already reported by NVML.
- Hardware NPUs (Qualcomm Hexagon NPU on Snapdragon X / X2, Intel AI Boost,
  AMD Ryzen AI) via DXCore (`dxcore.dll`, `D3D12_GENERIC_ML` compute-only
  adapters) and D3DKMT (`gdi32.dll`), without administrator rights: engine
  utilization (`npu.u`), memory (`npu.mem`, `npu.memt`) and model name
  (`npu=`).
- Battery and AC state (`GetSystemPowerStatus`), plus unprivileged
  `IOCTL_BATTERY_*` details (`batt.w` power rate, health, design/full Wh,
  cycles, voltage, current, temperature and time remaining) in the sensors
  panel, where several batteries count as one; and process count.
- Sensors panel (`sensors=1`) exposing individual thermal zones with
  iStat-style friendly names, power rails, each logical processor's clock
  (Actual Frequency, labelled `CPU 0` or `E-core 0` / `P-core 0` /
  `S-core 0` as on Linux; live only, not stored), active Windows Power Plan and
  Windows 10/11 Power Mode (`PowerGetActiveScheme` /
  `PowerGetEffectiveOverlayScheme`, plus Energy Saver), drive temperatures,
  NVIDIA GPU sensors and battery details when present. No general chassis
  fan readings, and on AMD and Intel desktops no CPU die temperature or CPU
  package power: Windows exposes those only through MSRs, SMN and SuperIO
  registers, which need a kernel driver ([#309](https://github.com/theontho/bedside/issues/309)).
- Process list & detail card: active Win32 service attribution (`svc:<name>`)
  for `svchost.exe` and service hosts via `EnumServicesStatusExW` (with
  automatic fallback to `bedside-helper` in non-interactive S4U sessions),
  appearing in Group mode, flat args when command lines are unreadable, and
  the detail card; plus on-demand process inspection of handles, working set,
  private working set, private commit (`PagefileUsage`), total thread context
  switches, and Prism/native architecture (`IsWow64Process2`).
- Canonical IANA timezone name (`tz=`) mapped from
  `GetDynamicTimeZoneInformation` via CLDR `windowsZones.xml`.

**Processes** (all three, live on request and periodic recorded snapshots): the
interactive process box asks the daemon for live top processes by CPU, memory,
disk I/O, network (macOS) or energy (`p` → `P`, read only while a client asks).
In addition, `[top_procs]` (on by default in [docs/CONFIG.md](CONFIG.md))
records compact periodic top-process snapshots (`every = "60s"`, `top_n = 8`,
retaining `(pid, user, name, cpu%, mem, rd/wr, gpu%, gpu_mem)` without command
lines or environment variables) for `bedside top --at ...` / `--since ...`
retrospective queries (`~4–5 MiB/week` on disk). What each system can measure
without root:

| sort key | Linux | macOS | Windows |
|----------|-------|-------|---------|
| CPU % | every process (`/proc/<pid>/stat`) | own user's processes (`proc_pid_rusage`); others are counted as not readable | every process (one system process list) |
| memory | every process (resident, `/proc/<pid>/stat`) | own user's (physical footprint) | every process (private working set) |
| disk read/write | own user's (`/proc/<pid>/io` needs ptrace access) | own user's (`ri_diskio_*`) | every process (I/O transfer counts) |
| network | n/a: Linux has no per-process byte counters without eBPF/root | every process, from `nettop -L 1`, run every 5 s on a thread of its own, only while sorted by net | n/a |
| energy | estimate: CPU-time share × CPU package power (RAPL or APU), shown as `W est` | measured by the kernel (`ri_energy_nj`) for own user's processes | estimate: CPU-time share × `p.cpu` when metered (`W est`) |
| GPU % & VRAM | NVIDIA via NVML (`gpu%`, `gpu_mem`); AMD/Intel (`amdgpu`, `i915`, `xe`) via `/proc/<pid>/fdinfo` (read on demand for selected rows) | Apple GPU % via `IOAccelerator` / `AGXDeviceUserClient` `AppUsage` (unified memory is in `phys_footprint`; `gpu_mem` is `-`) | NVIDIA via NVML (`nvml.dll`: `gpu%` and `gpu_mem`); Qualcomm Adreno, AMD, Intel and fallback GPUs via WDDM `D3DKMTQueryStatistics` for own-user processes (`gpu%` and `gpu_mem`) |

Per-process `gpu%` and `gpu_mem` (VRAM) are carried in the `P` protocol and
shown in the TUI process detail card (`Enter`). On macOS, `AGXDeviceUserClient`
exposes `accumulatedGPUTime` deltas over wall time for `gpu%`, and exposes no
separate per-process GPU memory key because unified allocations are already
accounted in `phys_footprint`. For per-process network (`sort=net`),
`/usr/bin/nettop -L 1` remains the safest maintained unprivileged path: neither
`proc_pid_rusage` nor `libproc` (`PROC_PIDFDSOCKETINFO`) exposes cumulative
per-process byte counters, and `nettop` itself relies on the private
`NetworkStatistics.framework` (`NStatManager*`), whose undocumented
kernel-control ABI changes across macOS releases. Spawning `nettop -L 1` only
on demand (every 5 s while sorted by network) covers every user's processes
without root or private ABI fragility.

On Windows the process menu (`X`) offers what Windows can do to another
process: end it, suspend it or resume it; `K` ends it. `+` and `-` move it
one priority class down or up, from low to high (never realtime), and the
detail card shows the class and the handle count.

Nothing spawns a process per sample. Wall power is reported from the
whole-system sensor (`p.sys`) where available, or estimated from measured
component power, `baseline_watts` and `psu_efficiency`.

## Custom metrics

With `[custom] dir` in the config (docs/CONFIG.md) the daemon reads the
files of that directory every 10 s and records each line `name value` as
the series `x.<name>`, with history, like any other: in `export`,
`summary` (`--metrics 'x.*'`), the protocol and the sensor list. bedside
runs no program; a script or a cron job writes the files:

```sh
d=~/.config/bedside/metrics.d
echo "queue.depth $(ls /var/spool/myqueue | wc -l)" > $d/.queue && mv $d/.queue $d/queue
```

- A name has ASCII letters, digits, `_`, `-`, and `.` between them, at
  most 48 characters. A value is a number from -20 million to 20 million;
  two decimals are kept. Empty lines and lines that start with `#` are
  skipped. Any other line is skipped too, with a message in the log.
- A file that was not written for `max_age` (5 minutes) is ignored, so a
  script that stopped leaves a gap and not its last value.
- Only regular files of the daemon's user or of root are read, up to
  16 KiB each; links, FIFOs and devices are not. Hidden files and those that
  end in `.tmp` or `~` are skipped: write one of these and rename it, and
  the daemon never sees half a file.
- At most 64 files are read, and 64 names recorded per run of the daemon.
- The files are read apart from the sampling, so a directory on a network
  mount that hangs costs only its own values.

Every client of the daemon can read these series.

## Network interfaces

Each interface has a kind, in the info as `if.<name>`:

| kind | which | in totals |
|------|-------|-----------|
| `ether`, `wifi` | physical interfaces; inside a Linux container, the container's own (`eth0`) | yes |
| `tailscale` | Tailscale | no |
| `vpn` | Linux: WireGuard, tun and tap devices. macOS: `utun`, `ipsec`, `ppp`, `tun` and `tap` with an IPv4 address (macOS keeps a few `utun` of its own without one). Windows: Wintun, WireGuard, OpenVPN and TAP adapters | no |
| `virtual` | Linux: bridges, bonds and VLANs | no |

Traffic of the last three also passes a physical interface, so adding it up
would count it twice. They are recorded once they are up and have carried
traffic. veth pairs and the taps of virtual machines never are: a container
engine makes them by the hundred. At most 16 virtual interfaces and tunnels
are recorded on Linux, of which 8 may be a container engine's networks
(`br-<id>`), and 8 tunnels on macOS.

## Large machines

There are limits to what is recorded: on Linux 1,024 CPUs, 128 disks, 64
interfaces, 128 temperatures, 32 fans and 32 NVIDIA GPUs; 64 filesystems
anywhere. Past one, bedside logs it once and names it in the info
(`truncated`).

## Jetson GPU load

bedside uses a valid NVML utilization reading first, including 0% at idle.
For a single integrated GPU it can also read the `load` file under the
`gk20a` or `nvgpu` platform driver. The device address can vary. Values
from 0 to 1000 are rounded to whole percent. If NVML is absent, this
supplies `g0.u` on its own. If NVML lists devices, exactly one name must
end in `(nvgpu)` to associate the file with that GPU.

| Hardware | Verification |
| --- | --- |
| Jetson AGX Orin Developer Kit | Verified GPU utilization against `tegrastats` at idle and under CUDA load. Also verified module watts, CPU and GPU temperatures and fan RPM. The shared GPU and SoC rail cannot give GPU-only watts. |
| Other Jetsons, including Orin NX, Orin Nano, Xavier and the original Nano | Hardware unverified. Tests simulate different device names and nested paths. GPU load depends on the driver interface above. The AGX Orin power rails and temperature sensors are separate features. |

To check your board, run `bedside export --since 1m --metrics g0.u --csv`
during a GPU workload and compare the trend with `GR3D_FREQ` in
`tegrastats`. Sampling intervals can differ.

## Linux container and cgroup v2 quotas

When `bedside` runs inside a Linux container (Docker, Kubernetes, Podman, LXC)
under cgroup v2, raw `/proc/meminfo` and `/proc/stat` still show the host's
totals. `bedside` detects container environments and walks the container's
cgroup v2 ancestor chain up to `/sys/fs/cgroup` to find the tightest finite
limits:

- **Container detection & bare-metal safety**: Container mode activates only
  when running inside a private cgroup v2 namespace (where `/sys/fs/cgroup`
  exposes `memory.max` or `cpu.max`, which Linux omits on the host root
  cgroup), when container markers exist (`/.dockerenv`, `/run/.containerenv`,
  `/run/systemd/container`, or `container=` in `/proc/1/environ`), or when
  PID 1's (or `self`'s under `hostPID`) cgroup path carries a container
  runtime segment (`docker`, `kubepods`, `cri-containerd-`, `crio-`,
  `libpod-`, `lxc.payload.`, etc.). Bare-metal and VM hosts — even when
  `bedside` runs inside a resource-limited `bedside.service` or user slice
  — never activate container overrides and report raw host metrics unchanged.
  Inside systemd-managed containers (such as LXC), `/init.scope` and inner
  service slices are stripped so limits and usage always reflect the container
  root rather than `bedside.service`.
- **Memory** (`memory.max`, `memory.current`, `memory.stat`,
  `memory.swap.max`): When the tightest finite `memory.max` is strictly below
  host `MemTotal`, `mem.total`, `mem.used` (working set: `memory.current`
  minus `inactive_file`, matching Docker/Kubernetes accounting), `mem.avail`
  (`total − used`), `mem.cache`, `mem.free`, `mem.wired`, and `mem.app`
  reflect the container's cgroup v2 quota and usage. Likewise, a finite
  `memory.swap.max` (`0` when container swap is disabled) caps `swap.total`
  and `swap.used`. Unlimited (`max`) falls back to `/proc/meminfo`.
- **Per-unit / per-cgroup history (`[cgroups]`)**: Opt-in tracking of selected
  systemd units (`units`), explicit cgroup v2 paths (`paths`), or the busiest
  slices/containers (`auto_top`) under `[cgroups]` in [docs/CONFIG.md](CONFIG.md).
  Records `cg.<label>.cpu` (% of one CPU core), `cg.<label>.mem` (MiB), and
  `cg.<label>.r` / `cg.<label>.w` (KiB/s) sparsely at `[cgroups] every`
  (default 10 s), capped at 32 cgroups with zero overhead when unconfigured.
- **CPU** (`cpu.max`, `cpuset.cpus.effective`, `cpu.stat`): When the tightest
  effective CPU limit (`min(quota / period, cpuset_cpus)`) is strictly below
  the host's logical CPU count, `cpu`, `cpu.usr`, and `cpu.sys` are computed
  from `cpu.stat` `usage_usec` / `user_usec` / `system_usec` deltas normalized
  to that effective CPU quota (clamped to `0–100 %`). Unlimited (`max`) falls
  back to `/proc/stat`.
- **cgroup v1**: its limits are not read. In a container with only v1, CPU
  and memory are the host's, and the info says so (`note.cgroup`).
- **Dynamic updates & metadata**: Pre-opened cgroup files are re-read with
  `pread` every 5 s so live quota changes (`docker update --memory` / `--cpus`)
  take effect without restarting the daemon. In container mode, `info`
  includes `container=1` and, when constrained, `cgroup.cpu_quota` (cores)
  and `cgroup.mem_limit` (bytes).
