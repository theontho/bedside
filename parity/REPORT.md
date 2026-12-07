# vitals parity audit (December 2026)

Six implementations compared against Zig main (`src/`, the reference):
Rust (`vitals-rs`), C (`vitals-c`), Odin (`vitals-odin`), Nim
(`vitals-nim`) and Swift (`vitals-swift`). The binaries were the ones
installed on each host on 6 December 2026 (Zig built 21:20; the ports
between 22:14 and 22:37, after the tui-fix and c-parity merges). Source
references are to main at e9b88f5.

Hosts: **mac** (M1 Pro, macOS), **nas** (Ryzen 5350GE APU, ZFS, Arch),
**gpu-box** (Ryzen 5600X, RTX 3090, RAPL helper, Arch; full run).

How the results were obtained is in [How to run the harness](#how-to-run-the-harness).
"Reproduced" means a harness check shows it; "by reading" means found in
the source and not run.

## Result matrix

mac and nas (both `--quick`: 5 of the 12 dump sizes, one seed per hostile
scenario) agree on every row. gpu-box: see [gpu-box run](#gpu-box-run).

```
check                         | zig       | rs          | c          | odin        | nim        | swift
------------------------------+-----------+-------------+------------+-------------+------------+-----------
cli (26 commands)             | reference | differs 1   | identical  | identical*  | identical* | identical*
flags (29 cases)              | reference | differs 12  | differs 5  | differs 18  | differs 2  | differs 2
flags-notty                   | reference | identical   | identical  | identical   | identical  | identical
daemon --interval 0           | ok        | CRASH       | ok         | differs     | ok         | ok
dump-fake-btop  (45 per impl) | reference | identical   | identical  | differs 6   | identical  | identical
dump-fake-classic (45)        | reference | differs 13  | identical  | identical   | identical  | identical
dump-fake-jobs (45)           | reference | differs 9   | identical  | identical   | identical  | identical
dump-fake-fleet (15)          | reference | identical   | identical  | identical   | identical  | identical
daemon info keys / series     | reference | identical** | identical  | identical   | identical  | identical**
dump vs real daemons (masked) | reference | identical   | noise      | differs     | noise      | noise
hostile-daemon (85 runs)      | crash 2   | CRASH 2     | crash 2    | CRASH 7     | ok         | crash 2
hostile-client (41 probes)    | fail, crash 1 | CRASH 3 | fail, crash 1 | CRASH 3  | fail       | fail, crash 1
stall 20 s, then recover      | ok        | ok          | ok         | ok          | ok         | ok
no daemon: local sampling     | ok        | ok          | ok         | ok          | ok         | ok
keys: F1 / F2 / shift-arrow   | FAIL      | FAIL        | FAIL       | FAIL        | FAIL       | FAIL
```

`*` the only CLI difference is `summary --since … --json` run a second
later than the reference (`end` and `coverage_pct` move with the clock):
not a defect. `**` Rust and Swift add an `impl` info key (allowed: unknown
keys must be ignored); the harness now ignores it. Series directories are
identical on mac and nas. "crash" in the Zig, C and Swift hostile rows is
the SIGPIPE bug (Z1); "fail" in hostile-client is the idle-client lockout
(Z2). "noise" in the real-daemon dumps is the classic E/P line switching
between "N cores" and "N of M ≥90%" with load.

## Findings by severity

**critical**: a remote client or a hostile daemon can crash a process;
**high**: crash or unbounded resource use in normal operation;
**medium**: wrong data or denial of service; **low**: UX, cosmetic, text.

### Critical

| # | impl | finding | repro |
|---|------|---------|-------|
| R1 | rs | **One query frame kills the daemon.** `q` with start = i64 min, end = i64 max panics with `attempt to subtract with overflow` at rust/src/daemon.rs:492 (`(stop - start) / step` before any range check; Zig fixed this in 77bf9e6 with `checkQuery`). A start near i64 min with a short span panics at rust/src/store.rs:572 (`t - rstart`). The TCP API is unauthenticated, so anyone who can reach it stops collection. | hostile-client `q-i64-full`, `q-i64-step-max`, `q-near-i64min` (mac and nas) |
| O1 | odin | **Same in Odin**: `Bounds check failed: -9223372035058148372 is out of range 0..<0` at odin/src/store.odin:526 (bucket index from an overflowed `t - r.start`). | hostile-client `q-i64-full`, `q-i64-step-max`, `q-near-i64min` (mac and nas) |
| O2 | odin | **TUI panics on a short series name from the daemon**: a directory entry `n.tx` or `n.rx` (4 bytes) panics at odin/src/tui.odin:523 (`name[2:len(name)-3]`, "Invalid slice indices 2:1"). Every view dies (btop, classic, jobs, fleet). Zig fixed this class in 627a5cd. | hostile-daemon `extremes` |
| R2 | rs | **TUI panics on hostile info**: `boot=-1e300` (any `boot` for which `now - boot` overflows) panics at rust/src/tui/btop.rs:1132 (subtract overflow). Rust lacks the 627a5cd hardening (saneTime/satI64). | hostile-daemon `extremes` (btop views) |

### High

| # | impl | finding | repro |
|---|------|---------|-------|
| Z1 | zig, c, odin, swift | **The TUI is killed by SIGPIPE when the daemon closes the connection before the TUI writes.** Only the daemon ignores SIGPIPE (src/daemon.zig:33). The TUI sends `i`/`s` right after connecting and `q`/`j` later. A daemon restart at the wrong moment, or the 64-client cap (the daemon accepts and closes at once, src/daemon.zig:139), ends the TUI with signal 13 and no message. Rust (ignores SIGPIPE by default) and Nim survive. | `tui-while-64-held` (TUI `--dump --jobs` while 64 idle clients are held: rc=-13); hostile-daemon `close-now` with `--jobs` and `--zoom 2` |
| R3 | rs | `vitals-rs daemon --interval 0` panics: `attempt to divide by zero` at rust/src/store.rs:35 (`chunk_secs / interval`). Zig clamps to 1..3600 since f5c23e0. | `flags-daemon-interval0` |
| O3 | odin (rs) | Daemon memory balloons when a client pipelines large queries without reading: Odin RSS 11-18 MB → 550-945 MB on mac (two runs). Every request in one read is answered into the output buffer before the 8 MiB unread-output check runs. Rust grew to 333 MB in one run; Zig stayed at 65 MB. | hostile-client `q-big-answer` (20 × 200 000-bucket queries, never read) and `rss-growth` |

### Medium

| # | impl | finding | repro |
|---|------|---------|-------|
| Z2 | all six | **No idle timeout or keepalive on daemon clients**: 64 idle connections lock every other client out (new connections are accepted and closed). On the unauthenticated TCP API this is a trivial denial of service, and half-open TCP connections from laptops that slept accumulate the same way. With Z1, locked-out TUIs also die. | `100-idle-conns`: "new client served=False; after closing them served=True" for all six on mac and nas |
| R4 | rs | **Classic view at privacy 2 shows 0 B disk read/write rates.** rust/src/tui/mod.rs:2114 looks up `d.<masked name>.r` (`d.disk1.r`) instead of the real device; Zig masks only the label. The same line slices `name[2..len-2]` for any `d.*.u` name and will panic on a 3-byte `d.u` (by reading; Zig skips `name.len < 4`). | `dump-fake-classic` `classic-local-p2-160x50`: Zig `▼4.1M ▲6.5M`, Rust `▼0B ▲0B` |
| Z3 | zig, rs, c, odin, nim | A request of exactly 1 MiB, the documented maximum (PROTOCOL.md: 1 .. 1 MiB), gets the client dropped: src/daemon.zig:398 rejects when the buffered bytes, header included, exceed 1 MiB, which a full-size frame always does. Swift serves it. | hostile-client `len-exactly-1MiB` |
| Z4 | all six | An answer between 8 and 16 MiB is never delivered. The unread-output cap (8 MiB, src/daemon.zig:170) is checked right after the first write attempt, so an answer the socket cannot take at once drops the client, although frames up to 16 MiB are allowed. A query for 65 535 names over 10 buckets (≈11 MB) gets the connection closed instead of an `R` or an `E`. Connection close reproduced; cause by reading. | hostile-client `q-n65535` |

### Low

| # | impl | finding | repro |
|---|------|---------|-------|
| Z5 | all six | **Escape sequences the TUI does not parse are read as keys.** Only `ESC [ C/D/Z` are recognised (src/tui.zig `onKeys`); any other sequence falls through byte by byte: F1 (`ESC O P`) cycles privacy, **F2 (`ESC O Q`) quits**, shift+right (`ESC [ 1 ; 2 C`) switches to host 2 (reproduced); by the same path F4 (`ESC O S`) toggles net sync, ctrl+arrows switch to host 5, F5 (`ESC [ 1 5 ~`) to host 5 (by reading). | `keys` group (pty): all three checks fail for every implementation |
| Z6 | zig (c and nim copy it) | `--dump` against an unreachable `--host` shows an empty frame and the key footer, without the "cannot connect" status. Rust, Odin and Swift show the error. | `flags` `host-unknown` |
| Z7 | zig | Bad `--dump` sizes print raw error names: `--dump x` → `error: InvalidCharacter`, `--dump 99999x1` → `error: BadSize` (exit 1); `--dump 0x0` prints an empty frame and exits 0. C and Nim print "bad --dump size … (want WxH)" and exit 2; Odin rejects 0x0. | `flags` `dump-x`, `dump-huge`, `dump-0x0` |
| Z8 | zig | Options placed before the subcommand hide it: `vitals --data D daemon` starts the TUI (`cmd` is `argv[1]` only when it does not start with `-`, src/main.zig). By reading. | `vitals-zig --config X status` runs the TUI |
| Z9 | zig | Fleet connects to the first `getaddrinfo` result only (src/fleet.zig:137, `const ai = res.?`); the main view tries each. A `[hosts]` name that resolves to IPv6 first while the daemon listens on IPv4 works in the main view but fails in fleet. Both resolve synchronously on the UI thread, so slow DNS freezes the TUI. By reading. | none |
| Z10 | zig | Fleet shows at most 16 hosts (src/fleet.zig:24, 75) and silently drops the rest; number keys reach only hosts 1-9. By reading. | none |
| Z11 | zig | Scrolling back has no bound: `h` / `←` move the offset past the oldest data indefinitely (src/tui.zig:1370). By reading. | none |
| R5 | rs, odin | `--zoom 5` … `--zoom 10` are accepted (shown as 1mo); Zig, C, Nim and Swift reject them ("--zoom takes 0 to 4"). Rust at `--zoom 10` also drops the clock from the top border. | `flags` `zoom-5` … `zoom-10` |
| R6 | rs | "vitals: too small" is cut to `vitals: too s` at 16 columns in the classic and jobs views (Zig: `vitals: too smal`). | `dump-fake-classic`/`-jobs` `*-16x5` |
| R7 | rs | `q` names that are invalid UTF-8 or contain NUL get `E:Corrupt` (Zig answers with empty series); a range ending 10 s before i64 max gets an `R` (Zig `E:BadRange`). | `hostile-client-answers` |
| O4 | odin | The btop top border drops the power tag (`↯39W`) at 80 columns and the battery tag at 40 columns, where Zig keeps both. Odin's TUI follows f6546f1; a758771 ("battery keeps its place in narrow CPU borders") is not ported. Also seen against real daemons. | `dump-fake-btop` `btop-local-*-80x24`, `*-40x12` |
| O5 | odin | `daemon --interval 0` runs at the platform default (2 s on macOS) instead of Zig's clamp to 1; `--dump 0x0` is rejected (Zig prints an empty frame). | `flags-daemon-interval0`, `flags` `dump-0x0` |
| C1 | c, nim | `import-host-telemetry` is not implemented (message, exit 2). The C and Odin usage texts list a `--listen` option; C's omits `import-host-telemetry`. | `flags` `help` |
| R8 | rs | `jobs` tables round ties half to even (`0.25` → `0.2`; Zig `0.3`); see [gpu-box run](#gpu-box-run). | `cli` `jobs` on gpu-box |
| S1 | swift | Config read errors say `FileNotFound` (Zig `NotFound`; Rust prints the OS error). | `flags` `config-missing` |
| X1 | all six | At privacy 1 a filesystem label equal to the host name (nas's ZFS pool `nas`) is still shown, because labels are masked only at level 2, as documented. Noted because a level-1 screenshot of nas still reads "nas". | `dump-fake-*` `*-nas-p1-160x50` |

Not findings: CLI `summary` JSON fields that move with the clock; graph
widths in dumps against real daemons (history grows with the daemon's age);
the classic E/P line that changes wording with load.

### Already known (not re-reported)

Huge `--since` without a daemon allocating ~22 GB; NVML kept loaded on nas;
jobs client assumes a JSON object; macOS fixed 8192-pid process buffer;
IOReport `subscribed` leak; status line cleared after reconnect; fleet
marking a host live before data.

## What matched

- **Fake-daemon dumps** (btop, classic and jobs × local/gpu-box/nas
  fixtures × privacy 0/1/2 × sizes, plus fleet): C, Nim and Swift are
  byte-identical to Zig everywhere. Rust differs only in R4 and R6, Odin
  only in O4. The reference matched itself on every repeated case.
- **Privacy**: no host name or IP at level 1, and no CPU/GPU model, NIC,
  disk or volume name at level 2, in any dump of any implementation (apart
  from X1).
- **CLI** on a read-only copy of each host's data (status; summary 1d,
  absolute and default ranges, JSON; jobs with every `--by`, `--json` and
  30d; 12 export step/metric combinations including step 0, odd steps,
  reversed range, unknown metric, `--wall`; fsck): identical except one Rust
  message for a reversed range (`--until must be after --since`, where Zig
  exits 1 silently).
- **Daemons**: on mac and nas every port's daemon reports the same info keys
  and the same series names and scales as the Zig daemon, and streams live
  frames.
- **Hostile daemon** (17 scenarios: truncation, bit flips, extreme
  integers, random bytes, zero and 4 GiB lengths, lying R headers, a
  100 000-deep JSON bomb, 1 MiB info, a 65 535-entry directory, silence,
  half frames, unknown frame types, a shrinking directory) × 5 views: no
  hang anywhere; crashes only as listed (Z1, O2, R2). Nim survived all.
- **Hostile client**: the Zig, C, Nim and Swift daemons survived every
  probe (i64 extremes, step 0, nb 200 000 and 200 001, 65 535 names, bad
  names, short and lying payloads, unknown types, zero and oversized
  lengths, half frames).
- **Stalled daemon** (SIGSTOP 20 s): every TUI kept redrawing, answered a
  key during the stall and got live data again after SIGCONT.
- **No daemon**: every TUI samples locally (dump and interactive) and
  connects once a daemon appears on the socket.

## Feature audit by reading

Each user-facing feature of Zig main (README, `src/main.zig` usage and
option list, `onKeys` in src/tui.zig, src/config.zig keys, src/btheme.zig
options, collector sources) was looked for in every port, and the key
handlers were read side by side. Series lists per OS were compared
empirically (daemon directories, above).

| feature | rs | c | odin | nim | swift |
|---|---|---|---|---|---|
| subcommands status, summary, jobs, export, fsck, chunk-stats, bench-sample | yes | yes | yes | yes | yes |
| `import-host-telemetry` | yes | **no** (C1) | yes | **no** (C1) | yes |
| `bench-jobs` (development) | yes | yes | **no** | yes | yes |
| options `--host --config --style --privacy --fleet --dump --dump-ansi --zoom --jobs --interval --data --socket --since --until --step --metrics --by --json --csv --wall -V` | yes | yes | yes | yes | yes |
| unknown option / command rejected with exit 2 | yes | yes | yes | yes | yes |
| `--zoom` range check 0..4 | **no** (R5) | yes | **no** (R5) | yes | yes |
| keys q Q ^C, tab, shift-tab, + = z, - _ Z, h l ← →, L g, j J, r, b B, s S, f F, p P, 1-9 | yes | yes | yes | yes | yes |
| config keys (all of src/config.zig, incl. `[power]`, `[power.plug]`, `fsync_seconds`, `agent_coord_dir`, `cgroup_root`, `jobs`, `[cache] ttl`, `[api] socket/listen`) | yes | yes | yes | yes | yes |
| btop.conf options (`color_theme`, `theme_background`, `rounded_corners`, `cpu_single_graph`, `cpu_invert_lower`, `show_coretemp`, `show_cpu_freq`, `show_battery`, `show_uptime`, `net_sync`, `swap_disk`, `show_io_stat`) | yes | yes | yes | yes | yes |
| env `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_RUNTIME_DIR`, `COLORTERM`, `VITALS_STATS` | yes | yes | yes | yes | yes |
| smart plug shelly / shelly1 / tasmota | yes | yes | yes | yes | yes |
| collectors: RAPL helper, NVML via dlopen, AMD gpu_metrics, zram, ZFS ARC, coretemp per core, `scaling_cur_freq`, agent process counts, SMC PSTR/PDBR, AGXAccelerator, thermal pressure, Tailscale | yes | yes | yes | yes | yes |
| series emitted (daemon directories compared on mac and nas) | same | same | same | same | same |
| privacy levels 0/1/2 | yes (R4) | yes | yes | yes | yes |
| local fallback without a daemon | yes | yes | yes | yes | yes |
| TUI ignores SIGPIPE | yes | **no** (Z1) | **no** (Z1) | yes | **no** (Z1) |
| Zig hardening 6effb4c … e778660 | **partly** (R1-R3) | yes | **partly** (O1, O2) | yes | yes |

Odin also lacks a758771 (O4). C now follows Zig main, privacy included.

## gpu-box run

Full run (all 12 sizes, three seeds per randomized hostile scenario) on
gpu-box, binaries built 6 December 21:20-22:37. It confirms every mac/nas
row and adds:

- **Dumps at all 12 sizes**: C, Nim and Swift identical to Zig in all 108
  btop, 108 classic, 108 jobs and 36 fleet dumps. Rust differs in 22
  classic dumps (R4 at every size ≥100x30 at privacy 2, R6 at 16x5) and 9
  jobs dumps (R6); Odin in 18 btop dumps (O4 at 30x10 to 80x24).
- **Daemon series** on the NVIDIA/RAPL host (74 series): identical names
  and scales for all six daemons.
- **Hostile daemon** (125 runs per implementation): same crashes as on
  mac (Z1 for Zig, C, Swift; O2 eight times for Odin; R2 twice for Rust;
  Nim none). No hangs.
- **CLI on gpu-box data, which has agent-coord jobs**: one more Rust
  difference, R8 below. The other CLI differences are `summary --json` run
  a second apart.

| # | impl | finding | repro |
|---|------|---------|-------|
| R8 | rs | `jobs` tables round ties differently: a `cores_p95` of exactly 0.25 prints as `0.2` (Rust `{:.1}` rounds half to even) where Zig and the other ports print `0.3`. The JSON values are identical. | `cli` `jobs`, `jobs-30d` on gpu-box (job `steer-collect`: `0.1/0.3` vs `0.1/0.2`) |


## How to run the harness

```sh
parity/run.sh                          # the six installed binaries, Zig first
parity/run.sh vitals-zig vitals-cpp    # any binaries; the first is the reference
parity/run.sh --quick --only cli,flags,dump vitals-zig ./build/vitals-go
agent-coord run --cores 4 --mem 4G --label vitals-parity-sweep -- parity/run.sh
```

- Groups (`--only` / `--skip`): `cli`, `flags`, `dump`, `daemon`,
  `hostile-daemon`, `hostile-client`, `stall`, `nodaemon`, `keys`. A full
  run of six binaries takes about 30-45 minutes at `-j 4` (parallel
  processes per sweep, default 4); `--quick` uses 5 of the 12 sizes and one
  seed per hostile scenario.
- Output: a table on stdout. `--out DIR` (default a new temp dir) gets
  `table.md` (the table plus up to three diffs per cell), `results.json`,
  every case's normalised output under `<check>/<impl>/`, daemon stderr and
  `hostile-client.txt`.
- Isolation: everything runs under `$TMPDIR/vp-*` with `HOME` pointed
  there and `XDG_*` unset, so no user config, data or socket is read or
  touched. CLI checks read a read-only copy of `--data` (default
  `~/.local/state/vitals`). TUIs talk to fake daemons (`fakedaemon.py`) or
  to daemons the harness starts on scratch data and sockets; installed
  daemons are never contacted or signalled.
- `fakedaemon.py --mode stable|live|hostile` serves the fixtures in
  `parity/fixtures/` (mac, gpu-box, nas), recorded read-only with
  `record.py` and sanitized (addresses 192.0.2.x, job text replaced).
  `stable` answers are deterministic, so dumps compare exactly with only
  clocks masked; dumps against real daemons mask digits, units, graphs and
  meters and collapse blank runs.
- Statuses: `identical`/`ok`; `differs` (normalised output differs from the
  reference); `fail` (an absolute expectation failed, the reference
  included); `missing` (rejected as unknown where the reference accepts);
  `crash` (killed by a signal, Rust exit 101, or a panic message); `hang`
  (timeout).
