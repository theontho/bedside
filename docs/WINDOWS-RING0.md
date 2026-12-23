# Windows x64 CPU and board telemetry — design for #309

**Implementation scope: CPU power only.** See [installation and rollback](../INSTALL.md#windows-x64-optional-cpu-power). Based on [#309](https://github.com/theontho/bedside/issues/309), the [#308 survey](https://github.com/theontho/bedside/blob/bc7685c/docs/PLATFORM-SUPPORT.md) and upstream artifacts inspected 2026-12-23. The MSR-only worker has been tested on one Windows 11 x64 Ryzen desktop; that result does not establish compatibility on other systems.

**Decision: opt-in RAPL only.** Use the existing opt-in LocalSystem `win-helper` with a second explicit admin opt-in for official PawnIO. No driver deployment by bedside, even on upgrade. Read only energy and unit MSRs. No temperature, PCI, SMN or LPC calls are compiled into the reader. AMD temperature needs a guarded **indirect read**, not just an MSR read; require separate approval of the safety conditions below. Do not enable stock LPC access: it cannot enforce the requested discovery allowlist. Seek a [narrower upstream signed module for fans](https://github.com/theontho/bedside/issues/316). If these boundaries cannot be met, omit affected readings (Bucket D), not the rest of the helper.

## What we'd trust

* [PawnIO](https://pawnio.eu/) distinguishes official signed and unrestricted development editions. The [2.2.0 setup release](https://github.com/namazso/PawnIO.Setup/releases/tag/2.2.0) is a PnP driver installer. The [licensing note](https://github.com/namazso/PawnIO.Modules/wiki/Using-PawnIO-Modules) calls official binaries proprietary, allows installer redistribution and recommends redirecting users instead. [Driver source](https://github.com/namazso/PawnIO/blob/2.2.0/README.md) is GPL-2.0-or-later with an exception for independent IOCTL clients, **not** a blanket exception for loaded Pawn code. PawnIOLib is LGPL; we need neither its DLL nor its source. [Official modules](https://github.com/namazso/PawnIO.Modules/releases/tag/0.2.12) below are LGPL-2.1-or-later per their headers. Have the administrator obtain the unmodified upstream release separately, retain COPYING, and point to corresponding tagged source. No blobs in the MIT repo or release. Revisit license obligations before any bundling.
* Offline inspection of the pinned installer (7-Zip, `osslsigncode verify`): installer signed by namazso.eu; official x64 SYS carries a second signature from Microsoft Windows Hardware Compatibility Publisher. Matching PE digests are **not** proof of a trusted Windows chain, WHQL testing, or HVCI compatibility. Local non-Windows chain verification lacked an issuer. Require Windows signature validation, Code Integrity acceptance and a live check with protections still on. [Default INF](https://github.com/namazso/PawnIO/blob/2.2.0/PawnIO/PawnIO.inf.in) grants only SYSTEM and Administrators. Release notes explicitly allow relaxing access: **reject that configuration**.
* [User API](https://github.com/namazso/PawnIO/blob/2.2.0/PawnIOLib/PawnIOLib.cpp), [codes](https://github.com/namazso/PawnIO/blob/2.2.0/PawnIO/include/pawnio_um.h), [dispatch](https://github.com/namazso/PawnIO/blob/2.2.0/PawnIO/src/driver.cpp): hand-bind Windows APIs, open only the native `\Device\PawnIO` as the service (non-inheritable, no DOS path search or third-party DLL). Device type 41394, METHOD_BUFFERED, FILE_ANY_ACCESS: VERSION function `0x861` returns one LE u32 (`0x00020200`), LOAD_BINARY `0x821` takes the exact signed blob once per file object, EXECUTE_FN `0x841` takes a 32-byte NUL-padded ASCII function name followed by LE 64-bit cells; output is cells. CPU reads take one input, one output. Check success **and** exact byte count. Close releases the VM. No generic execution API above this private binding.
* [VM loader](https://github.com/namazso/PawnIO/blob/2.2.0/PawnIO/src/vm.cpp) checks the leading signature length, verifies the signature over the SHA-256 of the remaining bytecode against compiled-in trust before loading it, and runs initialization. Unrestricted builds bypass enforcement. A valid signature alone does not identify a module or make it read-only. Use only pinned bytes. [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor/tree/542e029e7de6174b2c302fccf1a6aa800e4e5141/LibreHardwareMonitorLib) embeds modules as resources, implements the IOCTLs in `KernelDriver/PawnIo`, coordinates bus mutexes and supports writes too. [FanControl](https://github.com/Rem0o/FanControl.Releases#readme) switched to the PawnIO build of LHM in V238. These are adoption evidence, not permission to copy their write paths.
* [Microsoft's recommended block rules](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/app-control-for-business/design/microsoft-recommended-driver-block-rules): [downloaded enforced XML](https://aka.ms/VulnerableDriverBlockList) version `10.0.29545.0` contains WinRing0 and InpOutX deny entries, no case-insensitive PawnIO/namazso name or official x64 SYS Authenticode SHA-256 `29063e0aa0cb5a469427eff20a6cd0168cfe82c4d4aeebfc939ed40b8998e33e`. Not an effective-policy check (signer/page rules, local WDAC, revocation and newer policies may differ). Signed-module enforcement and an admin ACL make this a better candidate than unrestricted drivers; a kernel interpreter and writable hardware modules still carry nontrivial future block/withdrawal risk. No prediction or compatibility promise.
* [Memory Integrity requirements](https://learn.microsoft.com/en-us/windows-hardware/test/hlk/testref/driver-compatibility-with-device-guard): an interpreter using NX data rather than generated executable pages is encouraging, not certification. **Separate AMD risk:** [driver PCI natives](https://github.com/namazso/PawnIO/blob/2.2.0/PawnIO/src/natives_impl_windows.cpp) use `HalGetBusDataByOffset`/`HalSetBusDataByOffset`. [Microsoft](https://learn.microsoft.com/en-us/windows-hardware/drivers/pci/accessing-pci-device-configuration-space) warns unsupported PCI access with SDEV + VBS can bugcheck. Do not try a read to discover compatibility. Reject SMN if SDEV is present, ACPI table enumeration is incomplete/ambiguous, or platform safety isn't established. Require explicit acceptance of residual HAL risk even on reviewed SDEV-free hardware; otherwise wait for a supported PCI path. No protection changes or automatic retries after a safety rejection.

**Other choices.** Reject WinRing0, inpoutx64 and analogous general-purpose hardware drivers: overly broad primitives and known deny rules. [AMD Ryzen Master Monitoring SDK](https://www.amd.com/en/developer/ryzen-master-monitoring-sdk.html) offers a read-only Ryzen subset (temperature, PPT etc.), not a documented cross-vendor raw energy/board interface; AMD driver/runtime deployment, SDK terms and PPT semantics would need separate review. Don't call private Ryzen Master driver interfaces. [Intel Power Gadget](https://www.intel.com/content/www/us/en/developer/archive/tools/power-gadget.html) is discontinued; [Intel PCM on Windows](https://github.com/intel/pcm/blob/master/doc/WINDOWS_HOWTO.md) has MSR driver/signing requirements and broader PMU facilities. Prefer documented unprivileged vendor ACPI/WMI interfaces where real and validated; [Win32_Fan](https://learn.microsoft.com/en-us/windows/win32/cimwin32prov/win32-fan) desired speed isn't tachometry. #308 found neither real CPU counters nor usable fan telemetry that way. Defaulting to no new metrics is safe and supported.

## Admin contract and threat boundary

Elevated `bedside service enable --helper --pawnio` (`install.ps1 -Helper -PawnIO` equivalent) configures **only** a service argument, never downloads, starts or installs a driver. Require a protected machine installation, SYSTEM identity and native x64; refuse interactive driver mode. Plain `--helper` remains PerfLib/service-map only and removes the extra argument on reconfiguration; document re-opt-in on upgrade. `service disable --helper` stops the whole helper. Explain before opt-in that this machine-wide kernel dependency can control hardware outside bedside, expose workload patterns to local readers, and crash the system. Require separate owner approval before any live install.

Use a fixed admin/SYSTEM-owned protected module directory under machine Program Files, no user configuration, DLL search, environment, arbitrary paths or reparse traversal. Verify service image and ancestors similarly. Check PnP/SCM identity, protected local DriverStore image, pinned full SYS hash, device owner and effective DACL (reject unknowns or broader access), and version before LOAD. Neither an uninstall registry entry nor VERSION alone authenticates a driver. Trust Windows CI and the administrator for actual loaded-image identity; on replacement stop and restart after revalidation. Read only the detected CPU's fixed filename into a size-bounded buffer, SHA-256 with Windows CNG, compare to compiled pins, pass **that buffer** to LOAD. Reject even another valid signed module. No new crates. Pin changes require fresh review, Windows validation and release, not an automatic download or downgrade.

| Upstream artifact | SHA-256 (whole file) |
| --- | --- |
| 2.2.0 `PawnIO_setup.exe` | `1f519a22e47187f70a1379a48ca604981c4fcf694f4e65b734aaa74a9fba3032` |
| Official x64 `PawnIO.sys` | `fca6e7d58b0cf38dbb913a2b9e532f48629145d395f454b16a9f58e97b8d3940` |
| `release_0_2_12.zip` | `09698897ce19b92f1043a2e322cfcf0b1fe823e0b576971b178a65244fb0af9d` |
| `AMDFamily17.bin` (10652 bytes) | `dae74615761b78bdf064dfb3e136252ddcc6fc727d88f14738d0e5800d427a91` |
| `IntelMSR.bin` (5452 bytes) | `30a5a302283de1e080dfee99e686eca91d7e53e911095cb91a320fb961f1ce12` |

**Why this tier:** a separate unprivileged service cannot open the default device. Another SYSTEM service would duplicate privileged IPC and installation. Reuse `src/win_helper.rs` with one autonomous fixed-rate worker owning the handle, not request-triggered I/O. This is isolation from blocking, **not** a sandbox: helper compromise already means SYSTEM, and driver, signer, firmware or module compromise can mean kernel compromise. Don't grant device rights to ordinary users or hand out handles. Validate any preexisting named mutex as untrusted; bounded wait, no privileged trust from lock ownership, skip on contention, abandonment or errors. Other software/firmware can ignore cooperative locks.

Keep local authenticated users, remote pipe rejection, data rights without CREATE_PIPE_INSTANCE, first instance, owner validation, 16 total / 6 per user, 5 s first/write and 30 s idle limits. Don't conflate the helper ACL with #313's separate daemon token policy. No changes to daemon authorization. A Medium process (including a local SSH session) can see the same coarse host readings as other local readers, infer activity, consume bounded slots or contend on locks. No driver open, attacker-selected calls, calibration, register values as inputs, sampling acceleration or fine-grained raw energy trace. Normal daemon clients including permitted TCP clients can see exported metrics, not helper operations.

## Fixed operations, default deny

Native single socket and processor group only, verified vendor/display family/model via CPUID and unambiguous OS core/group topology. Use one pinned logical sibling per physical core, verify group/processor, restore affinity on every path. Unknown families, guest/emulation or ambiguous topology: skip unsupported domains. VBS alone isn't proof of a guest. No MSR writes, SMU mailbox, performance programming, fan control or configuration changes.

* [AMDFamily17](https://github.com/namazso/PawnIO.Modules/blob/0.2.12/AMDFamily17.p) covers 17h–1Ah, including both MSR and SMN. **Only** rows below, client subset Zen 2–5. `ioctl_read_msr`: `C0010299` units, `C001029B` package, `C001029A` once per physical core. No RyzenSMU. **Deferred, not implemented:** `ioctl_read_smn` under `Global\Access_PCI` only: module checks AMD at 00:00.0, writes the index to PCI offset `60`, reads `64`. A selector write is intrinsic, not a change to the selected data. If “read-only” forbids even this, disable AMD temperature. Never issue a standalone PCI write. No offset heuristic by brand.

| AMD family : model (hex) | Tctl | CCD base + 4 × i (hex), i = 0…7 only |
| --- | --- | --- |
| 17 : 60, 68, 71 | 59800 | 59954 |
| 19 : 21, 50–5F | 59800 | 59954 |
| 19 : 40–4F | 59800 | 59B00 |
| 19 : 60–6F, 70–7F | 59800 | 59B08 |
| 1A : 40–4F | 59800 | 59B08 |

For the deferred temperature path follow [k10temp](https://github.com/torvalds/linux/blob/master/drivers/hwmon/k10temp.c): Tctl bits 31:21 × 0.125 °C minus 49 °C once if bit 19 or bits 17:16 both set. No separate marketing offset on 5600X. CCD needs bit 11, bits 10:0 × 0.125 − 49. Reject failed, sentinel and implausible results, never infer another CCD from core count.

* [IntelMSR](https://github.com/namazso/PawnIO.Modules/blob/0.2.12/IntelMSR.p) `ioctl_read_msr` only. GenuineIntel family 06 client models `2A,3A,3C,45,46,3D,47,4E,5E,8E,9E,7D,7E,A5,A6,8C,8D,97,9A,B7,BA,BF` (hex). `606` units, `611` package, `639` PP0 aggregate only if supported and advancing. **Deferred, not implemented:** CPUID.06H:EAX DTS bit 0 / package bit 6 gate `19C` core / `1B1` package status respectively; `1A2` target bits 23:16 minus valid DTS distance bits 22:16, no guessed TjMax. Require valid bit 31 on core status; do not apply a reserved-bit test to package status. See [Intel SDM](https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html), [coretemp](https://github.com/torvalds/linux/blob/master/drivers/hwmon/coretemp.c) and [Linux RAPL](https://github.com/torvalds/linux/blob/master/arch/x86/events/rapl.c). Unsupported reads affect only that domain.
* Both: low 32-bit energy deltas × `2^−units[12:8]` joules divided by actual monotonic capture interval in seconds. AMD `p.core` requires all physical-core deltas; never count SMT twice. No first-sample watts. On failed, stuck, wrapped/regressed, implausible or partial counters, sleep, long gap, topology/unit/source change or restart, discard affected baseline and rate, then require a fresh pair. Never add core watts to package watts.

### Board boundary — empty effective allowlist today

[Stock LpcIO](https://github.com/namazso/PawnIO.Modules/blob/0.2.12/LpcIO.p) is the module for both ITE and Nuvoton, not SmbusNCT6793. `ioctl_select_slot` selects 2E/4E. `ioctl_find_bars` selects **all 255 logical device numbers twice**, reading both BAR pairs, before it permits general `ioctl_pio_inb/outb` to those windows. Config access also requires output operations. This isn't a fixed single-LDN read. [LHM's LPC implementation](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor/tree/542e029e7de6174b2c302fccf1a6aa800e4e5141/LibreHardwareMonitorLib/Hardware/Motherboard/Lpc) can even clear Nuvoton I/O locks. **No stock LpcIO load, port scan, unlock, or assumed base.**

Requirements for a future signed, chip-specific read module, not permission to probe: reviewed board model/revision and single known config pair only, `Global\Access_ISABUS.HTP.Method`, bounded transaction, restore selectors/exit on all paths. Verify `20:21` chip ID, select only listed LDN via `07`, confirm active `30`, stable approved aligned `60:61` base twice, monitor index/data base+5/+6 only. No enabling channels, changing modes, clearing locks or writing sensor data.

| Chip | Candidate monitor reads (hex); all others denied |
| --- | --- |
| IT8688E `8688`, LDN `04` | Vendor `58`, mode `0C`, enable `13`; first three low/high tach pairs `0D/18,0E/19,0F/1A` in existing 16-bit mode, RPM = 675000/count; temperatures `29–2E`, ADC `20–27` only for individually validated channels. |
| NCT6798D `D42B`, LDN `0B` | Only if already accessible; bank selector `4E`, vendor `804F:004F` = `5CA3`; tach high/low `4B0/4B1,4B2/4B3,4B4/4B5`, RPM = 1350000/((high << 5) + (low & 31)). No temperature or rail reads without a board map. |

Reject torn pairs, disconnected/sentinel, impossible or ambiguous channels. Compare [it87](https://github.com/torvalds/linux/blob/master/drivers/hwmon/it87.c) register conventions and [board mappings](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor/blob/542e029e7de6174b2c302fccf1a6aa800e4e5141/LibreHardwareMonitorLib/Hardware/Motherboard/SuperIOHardware.cs); neither establishes this board's wiring. Never report a rail without known divider and ADC gain, or label a sensor by chipset alone.

## Transport and surfaces

Keep `V\n` → `[0,3]`, `R/Z/S` unchanged. Add exact two-byte requests, no parameters. `C\n` → `[0,1,state,mask]` u8s, format 1, state `0 off / 1 unsupported / 2 driver unavailable / 3 trust rejected / 4 module unavailable / 5 warming / 6 active / 7 fault`; mask bits 3 and 4 indicate package watts and core watts currently available. All other bits must be zero. `service status` explains opt-in, missing/rejected component or partial availability, never suggests weakening security. Old helper closes on unknown requests: probe on a **dedicated** connection, cache only for its lifetime, back off on absence; no impact on working V/R/Z/S or false stale verdict on timeout.

`H\n` → status u8 + length u32 LE; unavailable `[1,0,0,0,0]`, else format u8 = 1, capture uptime (`GetTickCount64`, u64 ms), count u16, then strictly sorted unique `(kind u8, index u16, value i32)` LE records, kinds 3 and 4 matching bit positions, singleton index 0, tenths W. Max two records, exact length, reject unknowns, future/expired time, invalid ranges and trailing bytes. No strings, raw counters, addresses or module metadata. New board capabilities need their own reviewed extension. Round-trip and malformed/truncation fuzz coverage in `src/fuzzing.rs`.

One worker samples every second independently of clients, computes rates there, publishes immutable snapshots, never holds the PerfLib lock during I/O. Pipe serves only cached data (expire after 2 s, invalidate immediately on detected failure); slow/hung kernel calls cannot be made safe by a pipe timeout. No unbounded replacement workers. Client background polling, bounded exchanges, reset held values on disconnect, no hot-loop spawn. Preserve independent ACPI `thermal`, genuine ACPI temperature fallback and real Energy Meter readings; don't publish a duplicate CPU energy domain or infer `p.sys`.

Protocol 4 framing unchanged: `p.pkg` CPU Package and `p.core` CPU Cores (`power`), no synthetic `p.cpu`. Future sensors only: `t.cpu` CPU Die (Tctl) / CPU Package, additive `t.ccd.N` CPU CCD 1… (zero-based index), Intel `t.c.N` CPU Core 1… mapped to logical siblings, `fan.N` + INFO labels CPU Fan / System Fan 1… (`fans`), board-only sensor rows System Board / CPU Voltage Regulators (`board`), CPU Core Voltage / 12 V Rail (`power`) only when proven. Verify Host and standalone Sensors, Fleet cards/table/period, show/tail/summary/export, collector and process W est, including no double counting. Update service status, installation/packaging and security, metrics, protocol and platform docs with actual scope.

## Live verification on Ryzen 5 5600X

With explicit owner approval, we tested official PawnIO 2.2.0 and the
0.2.12 AMD module on Windows 11 x64 with Memory Integrity and the vulnerable
driver blocklist enabled throughout. Windows validated both installer and
Microsoft driver signatures. The driver and module matched the pins above;
the PnP device reported no problem or reboot requirement. No Code Integrity
rejection for PawnIO appeared. The device granted access only to SYSTEM
and Administrators. A Medium process got access denied opening it directly,
but could read package and core watts through the helper.

An isolated diagnostic build recorded one energy counter per disjoint
physical-core mask, six in total for twelve logical processors. The energy
unit was 2⁻¹⁶ J. A pair of captures with rebased uptime is a regression test
in `src/win_helper/power.rs`. A separate marker immediately before LOAD
confirmed that altering one byte of the module prevented the call. Neither
file logging nor a raw-counter endpoint is part of the shipped reader.

Medians from complete intervals within each phase (CPU utilization from
the daemon, watts from energy deltas, no GPU load added):

| Phase | CPU | Package | All cores | Individual physical cores (W) |
| --- | ---: | ---: | ---: | --- |
| Background, 60 s | 21.9% | 47.4 W | 19.0 W | 1.6, 3.9, 5.2, 2.4, 2.2, 4.0 |
| CPU arithmetic, 25 s | 100% | 75.7 W | 63.1 W | 10.3, 10.4, 10.6, 10.6, 10.6, 10.6 |
| Cooldown, 60 s | 23.8% | 49.4 W | 22.1 W | 1.9, 4.3, 5.7, 2.9, 2.3, 4.6 |

The loaded package approached the expected 76 W limit. The aggregate is
the median of sums, not a sum of medians. Background work continued, so
these are **not** true idle readings. No same-machine Linux energy trace
was available, and Intel hardware remains unverified.

With no driver, a missing module, or an old helper, the new client produced
no RAPL series. A forced seven-second sampling pause in the diagnostic build
made the helper report no fresh reading, then recover. Stopping the helper
left a gap in `show --json`; the same daemon resumed publishing after a
compatible helper returned. `export --prom` still uses the [documented
newest-value lookback](CLI.md) for each series. A recent historical value
there does not prove the reader is active; use `service status --helper`.

## Probe and rollback plan (requires separate owner approval)

1. No production service changes, reboot, GPU stress or protection changes. Before installation record privately: x64 CPU/model/topology, ACPI table IDs including SDEV, board revision, VBS/Memory Integrity and effective block policy, baseline telemetry, cost and any shared-driver ownership. Stop if already installed or ownership unclear. Use only isolated scratch services/pipes, data roots and admin-protected binaries; run Medium clients separately. ARM64 regression only, no driver or service changes.
2. After explicit authorization, owner downloads the pinned official setup and module ZIP from the releases above into a clean protected directory. Verify `Get-FileHash -Algorithm SHA256`, `Get-AuthenticodeSignature` Valid and expected publisher for setup. Run **interactively as administrator** `PawnIO_setup.exe -install` (official defaults, no unrestricted/debug options). Require successful exit, no pending reboot, signed expected SYS, normal PnP state, restrictive ACL and unchanged protections. Review Code Integrity events. Stop on refusal or restart requirement, never force. Stage only verified AMD blob and license for the scratch helper.
3. Establish Medium device access denied and cached pipe reads working; verify off/missing module, wrong hash rejected **before** LOAD, old helper, disconnect/reconnect and cache expiry. Capture sanitized fixtures privately; test MSRs first. No SMN until the separate PCI decision and platform preflight pass; no LPC with stock module. Compare 60 s idle, bounded CPU-only load and cooldown medians, confirm six distinct core samples, no SMT doubling. A future temperature probe would expect one valid CCD on 5600X. Check latency and all Phase 5–7 gates before PR; independent security review before merge.
4. Compare against prior or owner-supplied **same-machine** Linux `k10temp` Tctl/Tccd, powercap `energy_uj` or `amd_energy` per-core/package deltas over measured intervals, and `it87` `fan*_input`, `temp*_input`, `in*_input` with labels/scaling. Match ambient, power policy, fan curve and workload. Investigate >5 °C, >max(3 W,20%), >max(100 rpm,10%) or >5% rail differences; not calibration factors. Existing 40–45 °C idle Tctl is a sanity reference; another host's 10–12 W isn't validation. Record missing comparisons honestly; no reboot for Linux.
5. Stop/remove scratch clients, daemon and helper, close handles and remove scratch module files. With owner confirmation and no shared consumers, use Settings → Apps → Installed apps → PawnIO → Uninstall (or the same verified setup `PawnIO_setup.exe -uninstall` elevated). Confirm PnP device/service gone, protection state unchanged and no-driver fallback. If restart requested or removal blocked, stop and notify owner. Never force-delete a driver or uninstall a shared dependency. For upgrades disable reader first and revalidate new pins before re-enabling.
