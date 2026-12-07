# vitals daemon protocol (version 1)

The daemon serves a **read-only** binary protocol on a Unix socket (default
`$XDG_RUNTIME_DIR/vitals.sock`, else `<data>/sock`, mode 0600) and on optional
TCP listeners (`[api] listen = ["100.x.y.z:7777"]`; no authentication, so bind
only to trusted interfaces such as a tailnet address). All integers are
little-endian.

## Framing

Both directions use frames:

```
u32 len      length of type + payload (1 .. 1 MiB for requests, .. 16 MiB for responses)
u8  type
payload[len - 1]
```

`str16` = `u16 n` followed by `n` bytes of UTF-8. A client may pipeline
requests; responses come in request order, interleaved with live frames if
the client subscribed. Errors produce an `E` frame instead of the expected
response. Clients that send malformed frames are disconnected; so are clients
whose unread output exceeds 8 MiB. At most 64 clients are served.

## Requests

| type | name        | payload | response |
|------|-------------|---------|----------|
| `i`  | info        | none | `I` |
| `s`  | subscribe   | none | `D`, then `L` every sample (and a new `D` before the first `L` whose directory changed) |
| `q`  | query       | i64 start, i64 end, u32 step, u16 n, n × str16 name | `R` |
| `j`  | jobs        | i64 since (0 = live jobs only) | `J` |
| `k`  | job series  | str16 key (lease id such as `L123`, or cgroup unit name) | `R` (tier `job`) |

### Query semantics

The daemon returns `nb = ceil((end - start) / step)` buckets starting at
`start`; bucket `b` covers `[start + b*step, start + (b+1)*step)`. It requires
`end > start` and `nb <= 200000`. It picks the coarsest tier whose interval is
`<= step` and whose retention still covers `start` (else the finest tier that
covers it) and aggregates every stored slot (raw values or rollup buckets,
weighted by their `n`) whose time falls in a bucket. The open (unsealed) hour
is included. Unknown names yield a series with scale 0 and no data.

## Responses

| type | name | payload |
|------|------|---------|
| `I`  | info | text, `key=value` lines (see below) |
| `D`  | directory | u32 generation, u16 n, n × (str16 name, u32 scale) |
| `L`  | live sample | i64 t, u16 n, n × i32 value (index = directory position; `NONE` = -2147483648 missing) |
| `R`  | result | i64 start, u32 step, u32 nb, str16 tier, u16 ns, then per series: str16 name, u32 scale, nb × (i32 n, i32 min, i32 avg, i32 max) |
| `J`  | jobs | JSON: `{"live":[...],"done":[...]}` |
| `E`  | error | text (error name) |

In `R`, a bucket with `n = 0` has `min = avg = max = NONE`. Values are
stored integers: real value = value / scale. `n` counts underlying raw
samples. `avg` is the n-weighted mean, rounded. The directory only grows
while the daemon runs (new disks, interfaces or GPUs append entries); the
generation number changes whenever it does. An `L` frame may have fewer
values than the directory has entries; missing trailing values are `NONE`.

### `J` objects

`done` holds the summaries of jobs that ended at or after `since` (fields as
in [FORMAT.md](FORMAT.md#yyyy-mmjsonl-summaries)). `live` holds running jobs
with the same fields except `end`, plus `"now"`: an object of the latest
value of each job series (real units: `cpu` cores, `mem` MiB, `vram` MiB,
`sm` %, `w` watts, `psi.*` %), and `"spark"`: the last 60 `cpu` readings
(cores, oldest first, `null` = none).

## Info keys

| key | example | meaning |
|-----|---------|---------|
| `host` | `gpu-box` | hostname |
| `version` | `0.1.0` | vitals version |
| `proto` | `1` | protocol version |
| `interval` | `1` | raw sampling interval, seconds |
| `source` | `daemon` | `daemon`, or `local` in a standalone TUI |
| `os` | `linux` | `linux` or `macos` |
| `cpu` | `Ryzen 5 5600X 6-Core` | CPU model |
| `cores` | `12` | logical CPUs |
| `cores.e` | `2` | efficiency cores (Apple Silicon; they are `c.0 .. c.(e-1)`) |
| `gpu.<p>` | `gpu.g0=RTX 3090` | one per GPU; `<p>` is the series prefix: `gN` NVIDIA, `aN` AMD, `m0` Apple |
| `if.<name>` | `if.eth0=ether` | interface kind: `ether`, `wifi`, `tailscale` or `vpn` (WireGuard) |
| `fs.<label>` | `fs.root=/` | mount point of filesystem series `fs.<label>.used` / `fs.<label>.size` (MiB) |
| `fs.<label>.dev` | `fs.nas.dev=sdb,sdc,sdd` | block devices (`d.<d>` series) under the filesystem: the disk of a partition, the slaves of a dm/md device, the member disks of a ZFS pool (Linux) |
| `boot` | `1795946074` | boot time, Unix seconds (uptime = sample time − boot) |
| `addr.<if>` | `addr.eth0=192.168.1.5` | first IPv4 address of the interface when the host description was made |
| `rapl` | `helper` | how CPU package power is read: `direct`, `helper`, `helper-legacy` |
| `note.rapl` | text | why CPU power is unavailable |
| `nvml_paged_kib` | `18868` | NVML init memory paged out at start |
| `price_per_kwh`, `currency` | `0.55`, `$` | from the config |
| `baseline_watts`, `psu_efficiency` | `30`, `0.9` | wall-power estimate parameters |
| `jobs` | `1` | per-job tracking is active |

Unknown keys must be ignored.

## Series

Names are dot-separated; `<d>` is a block device, `<if>` a network interface,
`N` an index. Unit and scale (stored = real × scale):

| series | unit | scale | notes |
|--------|------|-------|-------|
| `cpu` | % | 10 | busy, all CPUs |
| `cpu.usr`, `cpu.sys`, `cpu.iow`, `cpu.nice` | % | 1 | split (`iow` Linux only) |
| `cpu.e`, `cpu.p` | % | 1 | Apple efficiency / performance clusters |
| `c.N` | % | 1 | per logical CPU |
| `load1`, `load5`, `load15` | | 100 | 1, 5 and 15-minute load averages |
| `cpu.mhz` | MHz | 1 | mean current frequency over all CPUs (Linux `scaling_cur_freq`, else `/proc/cpuinfo`; every 5 s) |
| `procs.run`, `procs.blk` | | 1 | runnable / blocked (Linux) |
| `forks` | /s | 1 | 2 significant digits |
| `psi.cpu`, `psi.mem`, `psi.io` (+ `.f` for "full") | % | 1 | share of the interval stalled, from PSI totals |
| `mem.total`, `mem.avail`, `mem.used`, `mem.cache` | MiB | 1 | macOS `used` = app + wired + compressed |
| `mem.app`, `mem.wired`, `mem.free` | MiB | 1 | Linux: `wired` = SUnreclaim + KernelStack + PageTables + Percpu, `free` = MemFree, `app` = total − available − wired − `zram.mem` (≥ 0) |
| `mem.comp` | MiB | 1 | macOS compressor; on Linux the compressed size is `zram.mem` |
| `swap.total`, `swap.used` | MiB | 1 | |
| `swap.in`, `swap.out`, `majflt` | pages/s | 1 | 2 significant digits; macOS `majflt` = page-ins |
| `zram.orig`, `zram.mem` | MiB | 1 | |
| `arc.size` | MiB | 1 | ZFS ARC; `arc.hit` % |
| `d.<d>.r`, `d.<d>.w` | KiB/s | 1 | 2 significant digits |
| `d.<d>.u` | % | 1 | busy time |
| `n.<if>.rx`, `n.<if>.tx` | KiB/s | 1 | 2 significant digits; physical interfaces plus Tailscale and WireGuard (Linux), Wi-Fi/Ethernet/Tailscale (macOS); loopback, veth, docker and bridges are skipped |
| `n.<if>.rxtot`, `n.<if>.txtot` | MiB | 1 | bytes received / sent since the interface came up (normally boot) |
| `t.cpu`, `t.nvmeN`, `t.<d>`, `t.agpu`, `t.ssd`, `t.batt` | °C | 1 | |
| `t.c.N` | °C | 1 | per logical CPU, from Intel coretemp "Core K" (every 5 s); absent on AMD k10temp and macOS |
| `gN.u`, `gN.mu` | % | 1 | NVIDIA GPU / memory controller utilization |
| `gN.mem`, `gN.memt` | MiB | 1 | VRAM used / total |
| `gN.pw` | W | 10 | board power |
| `gN.pl` | W | 1 | power limit (every 10 s) |
| `gN.t` | °C | 1 | |
| `gN.sm`, `gN.mclk` | MHz | 1 | clocks |
| `gN.thr` | | 1 | NVML clock-event-reason bitmask |
| `gN.fan`, `gN.ps` | %, P-state | 1 | every 10 s |
| `aN.u` | % | 1 | AMD busy |
| `aN.vram`, `aN.vramt`, `aN.gtt`, `aN.gttt` | MiB | 1 | |
| `aN.pw` | W | 10 | discrete AMD power |
| `m0.u` | % | 1 | Apple GPU active residency |
| `m0.t` | °C | 1 | Apple GPU temperature |
| `p.pkg`, `p.core` | W | 10 | RAPL package / cores |
| `p.apu`, `p.apu.cpu`, `p.apu.soc`, `p.apu.gfx` | W | 10 | AMD APU (gpu_metrics) |
| `p.cpu`, `p.gpu`, `p.ane`, `p.dram` | W | 10 | Apple IOReport energy model (4 s averages) |
| `p.sys` | W | 10 | whole Mac, battery controller |
| `p.wall` | W | 10 | smart plug |
| `batt` | % | 1 | battery charge; `ac` 1 on external power |
| `thermal` | | 1 | macOS thermal pressure (0 nominal .. 4) |
| `procs`, `ag.claude`, `ag.codex`, `ag.node` | | 1 | every 30 s |

Whole-machine power for cost figures is `p.wall` if present, else `p.sys`,
else `(measured parts + baseline_watts) / psu_efficiency`, where parts are
`p.apu`, or `p.cpu + p.gpu + p.ane + p.dram`, or `p.pkg + Σ gN.pw + Σ aN.pw`.

## vitals-rapl helper protocol

`vitals-rapl` (installed with `cap_dac_read_search`) talks over its stdin and
stdout, one line each way:

- at start it prints `<pkg_uj>\n`;
- request `z\n` → `<pkg_uj> <core_uj> <pkg_max_uj> <core_max_uj>\n` (`-` for
  an unavailable field);
- any other line → `<pkg_uj>\n`;
- it exits at EOF.

Counters are the raw `energy_uj` values of `intel-rapl:0` and `intel-rapl:0:0`
(AMD exposes the same powercap names); they wrap at `max_energy_range_uj`.
