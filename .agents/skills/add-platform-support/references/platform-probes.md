# Platform Discovery & Hardware Probes

Use these read-only probes in Phase 1 to map what a target machine exposes
unprivileged vs. behind elevated privileges vs. not at all.

## 1. Universal bedside Baseline

Run these first on the target machine:

```sh
./target/release/bedside bench-sample -n 5
./target/release/bedside status
./target/release/bedside export --prom
./target/release/bedside --dump 160x45
```

Check:
- Per-subsystem sampling cost in `bench-sample` (target: <2 ms/sample total).
- Missing or mislabelled `INFO` keys (`cpu`, `cores.e`/`cores.types`, `gpu.*`,
  `npu`, `fs.*.dev`, `smart.*`, `wifi.channel`, `power_method`, `power_est`,
  `helper`, `note.helper`).
- Empty or suspicious values in `export --prom` (stuck zeros, wild spikes,
  missing `p.sys`, missing `gpu`, unlabelled sensor keys).

## 2. Linux (x86_64, ARM64 SoCs, SBCs)

### CPU topology, clocks, and throttling
```sh
cat /proc/device-tree/compatible /proc/device-tree/model 2>/dev/null; echo
for c in /sys/devices/system/cpu/cpu[0-9]*; do
  echo "$c cap=$(cat $c/cpu_capacity 2>/dev/null) max=$(cat $c/cpufreq/cpuinfo_max_freq 2>/dev/null) cur=$(cat $c/cpufreq/scaling_cur_freq 2>/dev/null) gov=$(cat $c/cpufreq/scaling_governor 2>/dev/null)"
done
head -n 1 /sys/class/thermal/cooling_device*/type /sys/class/thermal/cooling_device*/cur_state /sys/class/thermal/cooling_device*/max_state 2>/dev/null
cat /sys/firmware/acpi/platform_profile 2>/dev/null
```

### GPU, NPU, video codecs, and devfreq
```sh
ls -la /sys/class/drm/ /sys/class/devfreq/ /sys/class/remoteproc/ /sys/class/video4linux/ 2>/dev/null
head -n 1 /sys/class/remoteproc/remoteproc*/name /sys/class/remoteproc/remoteproc*/state 2>/dev/null
head -n 1 /sys/class/video4linux/video*/name 2>/dev/null
head -n 1 /sys/class/devfreq/*/cur_freq /sys/class/devfreq/*/max_freq 2>/dev/null
# Check DRM fdinfo (unprivileged per-PID GPU utilization & memory):
grep -r "drm-driver:" /proc/self/fdinfo/ /proc/*/fdinfo/ 2>/dev/null | head -n 20
# Check root-only debugfs (candidates for Tier-1 `bedside-read`):
ls -la /sys/kernel/debug/qcom_stats/ /sys/kernel/debug/dri/*/gem 2>/dev/null
```

### Power, batteries, USB-C PD, and sensors
```sh
for p in /sys/class/power_supply/*; do
  echo "=== $p ==="
  grep -H . "$p"/type "$p"/scope "$p"/status "$p"/capacity "$p"/capacity_level "$p"/power_now "$p"/current_now "$p"/voltage_now "$p"/charge_control_end_threshold "$p"/model_name 2>/dev/null
done
for h in /sys/class/hwmon/hwmon*; do
  echo "=== $h ($(cat $h/name 2>/dev/null)) ==="
  head -n 1 "$h"/*_label "$h"/*_input 2>/dev/null
done
for tz in /sys/class/thermal/thermal_zone*; do
  echo "$(basename $tz) type=$(cat $tz/type 2>/dev/null) temp=$(cat $tz/temp 2>/dev/null)"
done
ls -la /sys/class/powercap/ /sys/class/backlight/ 2>/dev/null
# Raspberry Pi mailbox:
ls -la /dev/vcio 2>/dev/null
```
**Key traps on Linux:**
- Always check `power_supply/*/scope`: skip `scope == "Device"` (Bluetooth
  headsets/mice/keyboards) when selecting the system battery; surface them as
  peripheral sensors instead.
- Check `nl80211` survey counter semantics (`iw dev <if> survey dump` run twice
  2 s apart): some drivers (`ath12k`) report per-dwell values rather than
  cumulative monotonic totals.

### Storage & Wi-Fi
```sh
lsblk -o NAME,TYPE,TRAN,MODEL,MOUNTPOINT
ls -la /sys/class/nvme/*/state /proc/mdstat 2>/dev/null
iw dev 2>/dev/null
```

## 3. macOS (Apple Silicon M1–M6+, Intel)

### CPU topology, GPU, and IOKit
```sh
sysctl hw.model machdep.cpu.brand_string hw.nperflevels \
  hw.perflevel0.name hw.perflevel0.logicalcpu \
  hw.perflevel1.name hw.perflevel1.logicalcpu \
  hw.perflevel2.name hw.perflevel2.logicalcpu 2>/dev/null
ioreg -r -c AGXAccelerator -d 1 | grep -E "model|gpu-core-count|PerformanceStatistics"
ioreg -r -c AppleSmartBattery -d 1 | grep -E "PowerTelemetryData|AdapterDetails|BatteryData|Temperature|CycleCount|MaxCapacity"
ioreg -r -c AppleDeviceManagementHIDEventService -d 1 | grep -E "Product|BatteryPercent"
```

### IOReport channels (generation differences!)
Apple Silicon generations rename and move IOReport channels:
- **M1–M5 vs. M6+:**
  - Core clusters: 2-tier (`ECPU`/`PCPU`) vs. 3-tier (`ECPU`/`SCPU`/`PCPU` or `MCPU`).
  - Memory bandwidth: M1–M5 expose `AMC Stats / Perf Counters / DCS` (exact
    byte counter without a 4 GB/s bucket-0 floor) and `PMP / DCS BW` named
    `"RD+WR"`; M6+ names it `"AMCC RD+WR"`.
  - ANE: M6+ exposes `SoC Stats / Device States`; M1–M5 only expose
    `Cluster Power States / ANE0` (power-domain wake state, NOT compute
    utilization — do not wire as `ane.u`).
  - Interrupts: `Interrupt Statistics (by index)` contains handler times
    (MATUs) and wakeups alongside first-level interrupt counts — filter to
    first-level interrupt-count channels only and verify idle rate (~100–2000/s,
    not 200k/s!).
  - Wi-Fi CCA: `Channel / CCA Last Reported` takes ~28–30 ms wall time — run on
    `WifiPoller`'s background thread, never on the sampling thread, and tag
    cached CCA with the active channel number.

### AppleSMC & Power Mode
- Inspect SMC keys under idle AND under real CPU/GPU load:
  - Power-gated idle GPU diodes (`Tg0*` on M1 Pro reading `0.0–9.2 °C`) are
    filtered by `smc_plausible`; verify whether an idle fallback row is needed.
  - Check whether `Te*` keys are die summary sensors (M1: `Te00/01/02` match
    `TCMb`/`TCMz`, NOT E-cores!) vs. per-core sensors.
  - On desktop Macs without a battery, verify `AdapterEfficiencyLoss` /
    `WallEnergyEstimate` so `p.sys` reflects AC wall draw rather than DC-only
    logic board rails.
- Power Mode: `IOPMCopyActivePMPreferences` in `IOKit.framework` works
  unprivileged (`LowPowerMode` / `HighPowerMode` / `PowerMode`).

### macOS Privileged Helper (`macos-helper`)
Check live endpoints on `/var/run/bedside-helper.sock`:
- `V` (`ok 2`), `C` (capability list), `W` (Wi-Fi via `wdutil`), `T` (kernel
  TCP counters when unprivileged `net.inet.tcp.stats` is redacted), `R` (lazy
  `powermetrics` on M6+), `P` (all-UID proc + threads), `M` (metadata + `.app`
  bundle), `I <pid>` (all-UID numeric inspect), `H <pid>` (all-UID threads),
  `EA <pid>` (opt-in `--allow-env` own-UID env).

## 4. Windows (x86_64 and ARM64 / Snapdragon)

Run in PowerShell on the target Windows machine:

### CPU topology, architecture, and power plan
```powershell
Get-CimInstance Win32_Processor | Select-Object Name, NumberOfCores, NumberOfLogicalProcessors, Architecture
powercfg /getactivescheme
# Check PerfLib V2 counter sets (Energy Meter, Thermal Zone, Power Meter, Processor Information):
typeperf -qx "\Energy Meter(*)\*" 2>$null | Select-Object -First 20
typeperf -qx "\Thermal Zone Information(*)\*" 2>$null | Select-Object -First 20
typeperf -qx "\Power Meter(*)\*" 2>$null | Select-Object -First 20
```

### GPU, NPU, storage, and ACPI `_STR` thermal labels
```powershell
Get-CimInstance Win32_VideoController | Select-Object Name, PNPDeviceID, AdapterRAM
Get-PnpDevice | Where-Object { $_.FriendlyName -match "NPU|Neural|Hexagon|AI Boost|Compute" } | Select-Object Status, Class, FriendlyName, InstanceId
Get-PhysicalDisk | Select-Object DeviceId, FriendlyName, MediaType, BusType, HealthStatus
Get-Partition | Select-Object DiskNumber, DriveLetter, Size
# Check whether unprivileged ACPI DSDT/SSDT registry blobs are present for thermal zone names:
Get-Item "HKLM:\HARDWARE\ACPI\DSDT\*" -ErrorAction SilentlyContinue
```

### Windows-specific traps
- **ARM64 `cycles_to_ns`:** first call calibrates for ~15 ms; warm it before
  `bench-sample` baselines.
- **S4U / Session 0 vs. interactive user:** test both interactive user runs and
  per-user S4U / `LocalSystem` service modes; `EnumServicesStatusExW` may need
  `bedside-helper` `S\n` fallback in restricted sessions.
- **Integrated / unified GPUs:** DXGI `DedicatedVideoMemory` can report dummy
  128 MiB carveouts; verify `D3DKMTQueryStatistics` shared/unified memory.
- **Process environments:** never call `std::env::vars()` (panics on unpaired
  UTF-16 surrogates on Windows); always use `vars_os()` with lossy conversion.

## 5. Adding a Brand-New OS (e.g., FreeBSD, OpenBSD)

Minimum viable checklist before opening a PR:
1. New collector module in `src/collect/<os>.rs` implementing the concrete
   `Collector` API documented at the top of `src/collect/mod.rs` (`new`,
   `sample`, `info`, `set_profile`, `profile`), conditionally re-exported as
   `pub use <os>::<Type> as Collector` in `src/collect/mod.rs` (and extend the
   `compile_error!` `cfg` guard there).
2. Platform `cfg` branches in `src/sys.rs`, `src/procs.rs`, `src/listening.rs`,
   `src/collect/fs.rs`, `src/collect/storage_health.rs`, `src/service.rs`, and
   `src/machineid.rs`.
3. Graceful degradation everywhere: every optional subsystem (GPU, NPU, SMART,
   Wi-Fi, power, sensors) returns `None`/empty without erroring or panicking.
4. Cross-compilation check in `.github/workflows/ci.yml` (`msrv`, `targets`,
   `features`) and packaging in `.github/workflows/release.yml` once ready.
