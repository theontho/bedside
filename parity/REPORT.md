# vitals parity audit (December 2026)

Rust has since been chosen: it is now `vitals` and the harness's default
reference (`parity/run.sh`). This report predates that. In it, Zig is the
reference, "vitals-rs" is today's `vitals`, Zig's binary is today's
`vitals-zig`, and the ports' paths are now under `testlangs/`.

Six implementations compared against Zig main (`testlangs/zig/src/`, then the reference):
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

## Fixes on branch parity-fix (7 December 2026)

Critical and High findings, plus R4 (Medium), are fixed; each fix has a
regression test that fails before it.

| finding | change | regression test |
|---|---|---|
| R1, O1 | Rust and Odin daemons validate a query before any arithmetic, as Zig's `checkQuery`: `BadRange` outside ±2^62 s or over 200 000 buckets, `TooLarge` past one 16 MiB frame. Store bucket, slot and chunk-name math saturates; chunks and WAL headers with an absurd start are skipped. | rs `daemon::tests::extreme_query_times_get_bad_range_not_a_panic`, `check_query_…`, `store::tests::queries_survive_scale_0_and_absurd_chunk_starts`, `db::tests::wal_replay_ignores_…`; odin `test_daemon_extreme_query_times`, `test_queries_survive_bad_chunks`, `test_wal_absurd_header_start` |
| O2, R2 | Short names (`n.rx`, `n.tx`, `d.u`, `fs.size`, `n.rxtot`) skipped in every view; `boot` uptime and the zoom end saturate; Odin job sparks clamp; labels cut by codepoints. | odin `test_tui_hostile_names_and_info`; rs `tui::tests::hostile_names_and_info_draw_without_panicking`, `fleet::tests::fleet_survives_short_series_names` |
| Z1 | Zig, C, Odin and Swift ignore SIGPIPE process-wide (as Rust and Nim); a failed write marks the connection broken and the TUI reconnects. C++ already ignored it process-wide and Objective-C in the TUI (its CLI commands still do not); Go is not on main. | zig `proto.zig` "send to a daemon that closed first…", C `conn_send_to_a_closed_daemon_marks_the_connection_lost`, Swift `SigpipeTests`; harness `tui-while-64-held`, hostile-daemon `close-now` |
| R3, O5 | `--interval` clamps to 1..3600 (Rust panicked, Odin ignored 0); config `interval` too. | rs `config::tests::config_numbers_out_of_range_saturate`; harness `flags-daemon-interval0` |
| O3 | Rust and Odin stop answering a client once its unread output passes 8 MiB and drop it, checked after each request instead of after all requests of one read. | rs `daemon::tests::unread_output_is_capped_while_answering`, odin `test_daemon_unread_output_capped`; harness `q-big-answer`, `rss-growth` |
| R4 | Classic disk rates are looked up by the real device; privacy masks only the label. | rs `tui::tests::classic_disk_rates_use_the_real_device_at_privacy_2` |
| R5 | `--zoom` past 4 rejected in Rust and Odin ("--zoom takes 0 to 4", exit 2). | harness `flags` `zoom-5` … `zoom-10` |
| O4 | Odin's btop top border follows a758771 (right side first: interval, battery, power; then host and clock). | harness `dump-fake-btop` |

Also ported to Rust and Odin from 4a8b5fd, 3ceb4d8 and e778660: remote
interval clamped to 1 s..1 day, a result must carry every requested
series, `pick_step` saturates at a year, export refuses times outside
±2^62 and `--step` past u32, retention durations saturate, import rejects
impossible timestamps and scale 0, sorted job summaries (Odin), month names
clamp to 1970..9999, saturating /proc sums and RAPL `wrap_delta`, and (Rust)
CPU and NVML names cut on a char boundary (`String::truncate` panicked).
Not changed: wire and disk formats, series names; Medium Z2-Z4 and the
Low findings other than R5, O4 and O5's interval part (for Zig, see
zig-fixes below).

### Re-run (`parity/run.sh --quick`, reference = installed vitals-zig of 6 December)

mac, new builds `vitals-{zig,rs,c,odin,swift}-new`:

```
check                   | vitals-zig  | zig-new   | rs-new      | c-new     | odin-new  | swift-new
------------------------+-------------+-----------+-------------+-----------+-----------+----------
flags-daemon-interval0  | identical   | identical | identical   | identical | identical | identical
dump-fake-btop          | identical   | identical | identical   | identical | identical | identical
dump-fake-classic       | identical   | identical | differs*    | identical | identical | identical
dump-fake-jobs          | identical   | identical | differs*    | identical | identical | identical
hostile-daemon (85)     | crash 2     | ok        | ok          | ok        | ok        | ok
hostile-client (41)     | crash 2     | fail 1    | fail 1      | fail 1    | fail 1    | fail 1
```

`*` only the binary-name prefix (`vitals-rs:` is printed literally and the
harness masks the basename `vitals-rs-new`) and R6; R4 is gone. The
remaining hostile-client "fail" is Z2 (idle clients lock others out). RSS
in `rss-growth`: Odin 12.6 → 72 MB (was 550-945 MB), Rust 11 → 58 MB, Zig
13 → 63 MB, Swift 11.9 → 85 MB. `tui-while-64-held` passes for all five. Flags differences left
are the known low items (Z6, Z7, C1, S1, Rust's help text); `zoom-5` …
`zoom-10` now match.

lin-big-omarchy (x86_64), same binaries built from this branch: the same
picture. hostile-daemon: the old Zig crashes on 2 of 85 cases, all new
builds are ok. hostile-client: old Zig crashes 2 of 41 (`tui-while-64-held`
dies with SIGPIPE, rc=-13); every new build fails only Z2, and
`tui-while-64-held` returns 0 for all five. `rss-growth`: Zig 33.5 → 45.8 MB,
Rust 31.5 → 33.0 MB, C 30.9 → 32.1 MB, Odin 18.4 → 37.7 MB, Swift 21.2 →
42.9 MB. `flags-daemon-interval0`, `dump-fake-btop`, `dump-fake-fleet`,
`daemon-*`, `stall-recover` and `nodaemon-*` are identical/ok for all; Rust's
classic/jobs dumps differ only by the binary name and R6.

## Fixes on branch zig-fixes (7 December 2026, Zig only)

The remaining Medium and Low Zig findings, plus Zig bugs listed in the
ports' COMPARISON.md files. Each fix has a unit test that fails before it
unless noted ("by reading").

| finding | change | regression test |
|---|---|---|
| Z2 | A client that has not subscribed and has sent no request and read no output for 30 s is closed. When all 64 slots are taken, a new connection displaces the longest-idle unsubscribed client; only if all 64 are subscribed is it refused. | `daemon` "idle clients are closed after 30 s and evicted…"; harness `100-idle-conns` ok |
| Z3 | A request frame of exactly 1 MiB (len = 1 MiB, header not counted) is served; larger ones drop the client. | `daemon` "a request of exactly 1 MiB is served…"; harness `len-exactly-1MiB` now `R` |
| Z4 | Back-pressure instead of a drop: while more than 8 MiB of output is unread, the daemon stops reading that client's requests and answers them once it has read enough. So one answer of up to 16 MiB (the `checkQuery` limit) is always delivered whole. A subscriber whose unread output passes 8 MiB is still dropped. Documented in docs/PROTOCOL.md (Limits). | `daemon` "an answer over the 8 MiB backlog is delivered…"; harness `q-n65535` now `R` (≈11 MB) |
| export/summary runaway (nim COMPARISON) | Without a daemon, `export`/`summary` apply the daemon's `checkQuery` (moved to proto.zig): `--since 999999999999d` gives `vitals: BadRange` (exit 1) instead of allocating ~22 GB. | `report` "file-mode queries refuse a huge --since…" |
| `jobs` reply shape (nim COMPARISON) | A `J` reply that is not a JSON object (or not JSON) is `Corrupt`, not a panic. | `report` "jobs reply that is not a JSON object…" |
| import order (python COMPARISON) | `import-host-telemetry` skips raw rows before their hour and 1m/15m rows before a segment's first row (as vitals-py) instead of panicking. | `import` "rows out of time order are skipped…" |
| NVML (nim COMPARISON) | NVML is not loaded when `/proc/driver/nvidia/version` is missing, and is shut down and dlclosed when init or device listing fails. nvmlInit loads libcuda first and touches ~18.8 MiB: on lin-omarchy (libnvidia-ml installed, AMD GPU) the daemon started at 31 MB RSS, now 6 MB. A build from before the panels merge (0388b51) also starts at 31 MB, so the panels merge did not double RSS; lower readings earlier were those untouched pages swapped to zram, which a restart faults back in. | measured with a scratch daemon on lin-omarchy (by hand; no unit test) |
| NVML maps | `pageOutInitMemory` keeps spaces in /proc/self/maps paths (the 64 KiB read limit was already gone). | `nvml` "maps path keeps spaces" |
| RAPL helper | Every token of the helper's reply is read in place; once the package max was known, its token was left unread and became the core max. | `collect_linux` "RAPL helper reply: core max never taken…" |
| fs | Disk lists use the 1024-byte field (were joined in 96 bytes: disks after ~12 dropped); udev records are read whole (were cut at 4 KiB) and the pool label compared per line (was built in 128 bytes); a `-N` suffix cuts the label instead of being dropped near the 80-byte limit (two filesystems wrote the same series); mount paths that do not fit in 1024 bytes are skipped instead of measured at the cut path. | `fs` "disk lists hold more than a dozen disks", "udev records past 4 KiB…", "mounts with paths longer than 1024 bytes are skipped…" (mounts fixture through `parseMounts`), "label suffixes are kept near the 80-byte limit" |
| fs label numbering | **Series-name change**: the third filesystem with the same label (same mount path) is `data-3`, not `data-2-3` (fourth `data-4`). No host has such a mount (mac: `root`; lin-big-omarchy: `root`, `models`, `windows`; lin-omarchy: `root`, `nas`), so no existing series changes. | `fs` "three filesystems at the same path: data, data-2, data-3" |
| macOS | A NaN HID temperature is skipped (it passed `v <= 0 or v > 150` and reached `@intFromFloat`); fans and temperatures go through `setF`. SystemConfiguration is loaded once, not every 60 s scan. The `mach_host_self()` port is released. The IOReport subscribed dictionary was already released (fa40716) and the process scan already lists every pid (a6264f4). | `collect_macos` "NaN temperatures are not plausible"; the rest by reading |
| Z5 | Complete CSI and SS3 sequences are parsed as one key and ignored unless bound (F1, F2, F4, F5, shift/ctrl arrows); arrows also work as `ESC O C/D`; alt+key is skipped; a sequence split across reads waits for the rest. | `tui` "escape sequences are parsed whole", "F1, F2 and modified arrows are not read as their bytes"; harness `keys` ok |
| reconnect status | After a reconnect the status line says "reconnected; waiting for data from …" until the first live frame, instead of a blank status over "loading…". | `tui` "after a reconnect the status says so until data arrives" |
| fleet live | A reconnected fleet host shows "reconnected · waiting…" until a live frame, not "live" with its old values; dumps wait for a live frame. | `fleet` "a reconnected host is not live before its first live frame" |
| Z9 | Fleet resolves names on a short-lived thread (slow DNS no longer freezes the TUI; a lookup over 10 s counts as failed) and tries every address in turn. | `fleet` "tries every address…", "lookups run off the UI thread…" |
| Z10 | Still at most 16 hosts, but the footer counts the others ("+N not shown"). | `fleet` "fleet footer counts hosts past the 16 it shows" |
| Z11 | Scrolling back stops at the longest tier retention (10 years by default). | `tui` "scrolling back stops at the longest retention" |
| Z7 | A bad `--dump` size prints `vitals: bad --dump size 'X' (want WxH)` and exits 2, as C and Nim; `0x0` stays an empty frame. | `tui` "parseDumpSize"; harness `dump-x`, `dump-huge` |
| Z8 | The command is the first word that is not an option or option value: `vitals --data D daemon` runs the daemon; `import-host-telemetry DIR` takes DIR the same way. | `main` "the command is found after options"; harness `unknown-command` |
| Z6 | Not changed: not reproduced on current main (the dump's status line shows "cannot connect to …"). | harness `host-unknown` identical |

Not changed: wire and disk formats, and series names except the
`data-3` numbering above.

**For the other ports to follow** (behaviour changes in Zig, the reference):

1. Daemon: idle timeout (30 s, unsubscribed, no request, no output read)
   and eviction of the longest-idle unsubscribed client when 64 are
   connected (Z2).
2. Daemon: request frames up to and including len = 1 MiB (Z3).
3. Daemon: back-pressure: stop reading a client's requests while its
   unread output is over 8 MiB, answer them later; never drop a client for
   one answer of up to 16 MiB; drop a stalled subscriber at 8 MiB (Z4).
   docs/PROTOCOL.md "Limits".
4. CLI without a daemon: `checkQuery` limits (`BadRange`/`TooLarge`) for
   `export` and `summary`.
5. `jobs`: a non-object `J` reply is `Corrupt`.
6. `import-host-telemetry`: skip out-of-order rows (as vitals-py).
7. NVML: skip without `/proc/driver/nvidia/version`; dlclose (after
   nvmlShutdown when init succeeded) when no device is usable.
8. fs: `-N` suffixes cut the label to fit 80 bytes; repeated labels number
   `data`, `data-2`, `data-3`; skip mount paths over 1024 bytes; unbounded
   udev records and disk lists.
9. TUI: CSI/SS3 parsing (Z5); "reconnected; waiting for data" status
   until a live frame; scroll-back bound; fleet "reconnected · waiting…"
   until a live frame, every address tried, lookups off the UI thread,
   "+N not shown" for hosts past 16.
10. CLI: `bad --dump size` (exit 2); the command may follow options.

### Re-run (`parity/run.sh --quick`, reference = installed vitals-zig)

mac, `vitals-zig` (installed, 6 December) against the zig-fixes build:

```
check                           | vitals-zig       | vitals-zig-new  
--------------------------------+------------------+-----------------
cli                             | identical        | identical       
flags                           | identical        | differs 3/29    
flags-notty                     | identical        | identical       
flags-daemon-interval0          | identical        | identical       
dump-fake-btop                  | identical        | identical       
dump-fake-classic               | identical        | identical       
dump-fake-jobs                  | identical        | identical       
dump-fake-fleet                 | identical        | identical       
daemon-start                    | ok               | ok              
daemon-info-keys                | identical        | identical       
daemon-series                   | identical        | identical       
daemon-live                     | ok               | ok              
dump-real-daemon-vitals-zig     | identical        | identical       
dump-real-daemon-vitals-zig-new | identical        | identical       
hostile-daemon                  | ok               | ok              
hostile-client                  | fail 1/41        | ok              
hostile-client-answers          | -                | differs 2/40    
stall-recover                   | ok               | ok              
nodaemon-dump                   | identical        | identical       
nodaemon-pty                    | ok               | ok              
keys: shift-right               | fail             | ok              
keys: F1                        | fail             | ok              
keys: F2                        | fail             | ok
```

Every difference is intended: `flags` are Z7 (`dump-x`, `dump-huge`) and Z8
(`unknown-command`: the command after the options is now found and
reported as unknown instead of starting the TUI); `hostile-client-answers`
are Z3 and Z4 (the old build closed the connection; the new one answers
`R`).

lin-big-omarchy (x86_64, RTX 3090), the same two builds: the same table,
with the same intended differences (Z7, Z8; Z3 and Z4 answered; Z2 and
the three `keys` checks ok for the new build, fail for the old).

## Fixes on branch port-fixes (7 December 2026, ports other than Zig and Go)

Every fix has a unit test that fails before it, unless the table says
otherwise. The Zig behaviour changes from zig-fixes (Z2, Z3, Z4, Z5, Z8,
reconnect status, fleet, label numbering) and the panels and sensors series
are **not** ported. A later change will port them with the panels.

| finding | ports | change | regression test |
|---|---|---|---|
| Z1 (CLI) | objc | Every command ignores SIGPIPE. Before, only the daemon and TUI did. | objc `sigpipe_ignored_process_wide` |
| UBSan | objc | `VTFs.m`: no zero offset is applied to a NULL mount-data pointer. | objc tests under ASan/UBSan on Linux: clean |
| NVML | rs, odin, c, cpp, nim, swift, objc, py, ts | Matches Zig. NVML is not loaded when `/proc/driver/nvidia/version` is missing. When init or device listing fails, NVML is shut down and dlclosed. | measured by hand (table below) |
| R6 | rs | "vitals: too small" fits 16 columns as in Zig. | harness `dump-fake-classic`/`-jobs` identical |
| R7 | rs | Query names are bytes. Names that are not UTF-8 or that contain NUL get empty series, as in Zig, not `E:Corrupt`. | rs `query_names_that_are_not_utf8_get_empty_series`; harness `q-bad-names` |
| R8 | rs | Jobs tables round ties away from zero (`zf`). | rs `jobs_table_rounds_ties_as_zig` |
| flags | rs | Zig's usage text, `vitals:` prefix, `version` line, and `bad --dump size` (exit 2). No extra blank line after the usage on errors. | harness `flags` `help`, `dump-x`, `dump-huge`, `unknown-option` |
| S1 | swift, rs, c, cpp, odin | Config read errors say `NotFound`, `Access` or `Sys`, as Zig does. | rs `config_read_errors_use_zig_names`, cpp `config_read_errors_use_zig_names`, odin `test_config_errors_use_zig_names`, swift `ConfigErrorTests` |
| C1 (usage) | c, cpp, odin | The usage texts drop `--listen` and list `import-host-telemetry`. The importer itself is still missing in C, Nim and Objective-C (C++ has it since cpp-catchup). | harness `flags` `help` |
| O5 | odin | `--dump 0x0` is an empty frame. Sizes over 900x1000 are rejected. | harness `flags` `dump-0x0` |
| launcher | ts | The launcher finds its runtime next to itself (`$0/../opt/vitals-ts`), not through `$HOME`. Every harness case failed because the harness sets `HOME`. | harness (all groups run) |
| json-bomb | objc | JSON nested deeper than 512 levels is refused before parsing. GNUstep's recursive NSJSONSerialization overflowed the stack on a 100 000-deep `J` reply (SIGSEGV on Linux). | objc `tui_jobs_deep_json_is_rejected_not_a_crash`; harness `hostile-daemon` |
| O3 | ts | The daemon writes out its answers once unread output passes 8 MiB. Before, it answered all pipelined requests in a read first. `rss-growth` went from 133 to 499 MB; by hand, 59 to 547 MB before the fix and 59 to 166 MB after. | by hand (hostile-client `q-big-answer` pattern) |
| q-n65535 | py | The open hour is bucketed once per name and merged into each repeat. A query that names `cpu` 65 535 times took 6 s on mac and timed out on Linux, which made five later probes hang. It now takes 0.24 s. | py `tests/test_query.py` (merge equals per-series add) |
| dump-0x0 | py | `--dump 0x0` prints no blank line before the separator. | harness `flags` `dump-0x0` |

**NVML RSS** on lin-omarchy: libnvidia-ml is installed, the GPU is AMD and there is no NVIDIA driver. Values are daemon RSS in KiB, read from `/proc/PID/status` after restart. "nvml maps" counts the libnvidia-ml/libcuda mappings.

| port | before | nvml maps | after (~10 min) | nvml maps |
|---|---:|---:|---:|---:|
| rs | 23444 | 6 | 5812 | 0 |
| odin | 23632 | 6 | 6888 | 0 |
| c | 23340 | 6 | 5228 | 0 |
| cpp | 11688 | 0 | 8160 | 0 |
| nim | 16092 | 0 | 7688 | 0 |
| swift | 22460 | 6 | 11352 | 0 |
| objc | 21484 | 6 | 19416 | 0 |
| py | 29188 | 6 | 22412 | 0 |
| ts | 81212 | 6 | 77952 | 0 |
| zig (for reference, zig-fixes) | 32824 | 6 | 7324 | 0 |

On lin-big-omarchy, which has an RTX 3090, every daemon still loads NVML.

### Re-run (`parity/run.sh --quick`, every port installed from port-fixes after `git merge main`, reference = installed vitals-zig from main)

mac:

```
check                         | vitals-zig       | vitals-rs        | vitals-odin      | vitals-c         | vitals-cpp       | vitals-swift     | vitals-nim       | vitals-objc      | vitals-py        | vitals-ts       
------------------------------+------------------+------------------+------------------+------------------+------------------+------------------+------------------+------------------+------------------+-----------------
cli                           | identical        | differs 6/26     | differs 5/26     | differs 5/26     | differs 5/26     | differs 5/26     | differs 5/26     | differs 5/26     | differs 5/26     | differs 5/26    
flags                         | identical        | differs 3/29     | differs 2/29     | differs 1/29     | differs 3/29     | differs 4/29     | differs 1/29     | differs 3/29     | differs 4/29     | differs 3/29    
flags-notty                   | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
flags-daemon-interval0        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-fake-btop                | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-fake-classic             | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-fake-jobs                | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-fake-fleet               | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
daemon-start                  | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok              
daemon-info-keys              | identical        | differs          | differs          | differs          | differs          | differs          | differs          | differs          | differs          | differs         
daemon-series                 | identical        | differs          | differs          | differs          | differs          | differs          | differs          | differs          | differs          | differs         
daemon-live                   | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok              
dump-real-daemon-vitals-zig   | identical        | differs 2/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 2/4     
dump-real-daemon-vitals-rs    | identical        | identical        | identical        | identical        | identical        | identical        | differs 1/4      | differs 1/4      | differs 2/4      | differs 2/4     
dump-real-daemon-vitals-odin  | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-real-daemon-vitals-c     | identical        | identical        | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4     
dump-real-daemon-vitals-cpp   | identical        | identical        | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4      | differs 2/4      | differs 2/4     
dump-real-daemon-vitals-swift | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-real-daemon-vitals-nim   | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-real-daemon-vitals-objc  | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-real-daemon-vitals-py    | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-real-daemon-vitals-ts    | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
hostile-daemon                | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok              
hostile-client                | ok               | fail 1/41        | fail 1/41        | fail 1/41        | fail 1/41        | fail 1/41        | fail 1/41        | fail 1/41        | fail 1/41        | fail 2/41       
hostile-client-answers        | -                | differs 2/40     | differs 2/40     | differs 2/40     | differs 1/40     | differs 1/40     | differs 2/40     | differs 1/40     | differs 3/40     | differs 1/39    
stall-recover                 | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok              
nodaemon-dump                 | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
nodaemon-pty                  | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok              
keys: shift-right             | ok               | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail            
keys: F1                      | ok               | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail            
keys: F2                      | ok               | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail
```

lin-big-omarchy (x86_64, RTX 3090):

```
check                         | vitals-zig       | vitals-rs        | vitals-odin      | vitals-c         | vitals-cpp       | vitals-swift     | vitals-nim       | vitals-objc      | vitals-py        | vitals-ts       
------------------------------+------------------+------------------+------------------+------------------+------------------+------------------+------------------+------------------+------------------+-----------------
cli                           | identical        | differs 1/26     | identical        | identical        | differs 1/26     | differs 2/26     | differs 2/26     | differs 2/26     | differs 2/26     | differs 2/26    
flags                         | identical        | differs 3/29     | differs 2/29     | differs 1/29     | differs 3/29     | differs 4/29     | differs 1/29     | differs 3/29     | differs 4/29     | differs 3/29    
flags-notty                   | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
flags-daemon-interval0        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-fake-btop                | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-fake-classic             | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-fake-jobs                | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-fake-fleet               | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
daemon-start                  | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok              
daemon-info-keys              | identical        | differs          | differs          | differs          | differs          | differs          | differs          | differs          | differs          | differs         
daemon-series                 | identical        | differs          | differs          | differs          | differs          | differs          | differs          | differs          | differs          | differs         
daemon-live                   | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok              
dump-real-daemon-vitals-zig   | identical        | differs 2/4      | differs 3/4      | differs 3/4      | differs 3/4      | differs 3/4      | differs 3/4      | differs 3/4      | differs 4/4      | differs 4/4     
dump-real-daemon-vitals-rs    | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-real-daemon-vitals-odin  | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
dump-real-daemon-vitals-c     | identical        | identical        | differs 1/4      | differs 1/4      | identical        | identical        | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4     
dump-real-daemon-vitals-cpp   | identical        | identical        | differs 1/4      | differs 1/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 1/4      | differs 1/4      | differs 1/4     
dump-real-daemon-vitals-swift | identical        | identical        | differs 2/4      | differs 2/4      | differs 3/4      | differs 3/4      | differs 2/4      | differs 1/4      | differs 1/4      | differs 1/4     
dump-real-daemon-vitals-nim   | identical        | identical        | differs 2/4      | differs 2/4      | differs 3/4      | differs 3/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 2/4     
dump-real-daemon-vitals-objc  | identical        | identical        | differs 2/4      | differs 2/4      | differs 4/4      | differs 4/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 2/4     
dump-real-daemon-vitals-py    | identical        | identical        | differs 1/4      | differs 1/4      | differs 2/4      | differs 2/4      | differs 1/4      | differs 1/4      | differs 1/4      | differs 1/4     
dump-real-daemon-vitals-ts    | identical        | identical        | differs 1/4      | differs 1/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 2/4      | differs 1/4      | differs 1/4     
hostile-daemon                | ok               | ok               | ok               | ok               | ok               | ok               | ok               | crash 1/85       | ok               | ok              
hostile-client                | ok               | fail 1/41        | fail 1/41        | fail 1/41        | fail 1/41        | fail 1/41        | fail 1/41        | fail 1/41        | hang 6/41        | fail 1/41       
hostile-client-answers        | -                | differs 2/40     | differs 1/40     | differs 2/40     | differs 1/40     | differs 1/40     | differs 2/40     | differs 1/40     | differs 1/35     | differs 1/40    
stall-recover                 | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok              
nodaemon-dump                 | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical        | identical       
nodaemon-pty                  | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok               | ok              
keys: shift-right             | ok               | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail            
keys: F1                      | ok               | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail            
keys: F2                      | ok               | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail             | fail
```

Then the objc, rs, py and ts fixes above (4706d3b to 4e46904) were
installed. The affected groups were run again on lin-big-omarchy:

```
check                  | vitals-zig       | vitals-rs        | vitals-objc      | vitals-py        | vitals-ts       
-----------------------+------------------+------------------+------------------+------------------+-----------------
flags                  | identical        | differs 16/29    | differs 18/29    | differs 18/29    | differs 18/29   
flags-notty            | identical        | identical        | identical        | identical        | identical       
flags-daemon-interval0 | identical        | identical        | identical        | identical        | identical       
hostile-daemon         | ok               | ok               | ok               | ok               | ok              
hostile-client         | ok               | fail 1/41        | fail 1/41        | hang 2/41        | fail 1/41       
hostile-client-answers | -                | differs 2/40     | differs 1/40     | differs 2/39     | differs 2/40
```

In this second run, objc's `hostile-daemon` crash is gone, and so are
Python's five hangs after `q-n65535`. Python's `pipelined-1.5MiB` is still
slow: it answers `R` but past the harness limit. That case falls under Z3.
`flags` differs in 16-18 of 29 cases because main moved on between the
runs: the installed vitals-zig on lin-big-omarchy was rebuilt at 02:58 with
mouse support (bb957cd), which adds `--no-mouse` to the help text and
reorders the hint line. That is another Zig-only feature that is not ported
here.

**The remaining differences are all expected:**

- `cli` `summary-*`: on mac, Zig's summary shows units for `batt.w` and the
  fans (sensors series from the panels merge). The other differences are
  the `end`/`start` clock seconds.
- `cli` `export-reversed` (rs): Rust prints "--until must be after
  --since". Zig exits 1 without a message.
- `flags` `unknown-command` (all): Z8. Zig finds the command after the
  options.
- `flags` `dump-x`/`dump-huge` (cpp, objc, swift, py, ts): Z7. These
  ports keep their own message for a bad `--dump` size.
- `flags` `host-unknown` (rs, odin, swift): these ports show "cannot
  connect to …" on the status line. Zig's new reconnect status leaves
  the hint line.
- `daemon-info-keys`, `daemon-series` and `dump-real-daemon-vitals-zig`:
  the panels and sensors series and info keys that only Zig has.
  `dump-real-daemon-<port>` differences are values that moved between
  frames of real daemons.
- `hostile-client` `100-idle-conns`: Z2, the idle-client eviction.
- `hostile-client-answers` `len-exactly-1MiB` and `q-n65535`: Z3 and Z4.
  The ports close the connection, and Zig answers.
- `keys` `shift-right`, F1 and F2: Z5, escape-sequence parsing.

**Still open for the ports:**

- The `import-host-telemetry` importer in C, C++, Nim and Objective-C (C1).
- Python, Objective-C, C++, Swift and TS keep their own `--dump` size
  messages (Z7).
- The zig-fixes behaviour changes listed under "For the other ports to
  follow".

## Swift catch-up to main (branch swift-catchup, 7 December 2026, Swift only)

vitals-swift ported zig-fixes, zig-panels (process and sensors boxes, daemon
`p`/`n` requests, privacy, fleet top process) and zig-mouse (SGR mouse,
`^Z`, scrolling fleet and host pages, `--scroll`, `--keys`). Re-run
(`parity/run.sh --quick vitals-zig vitals-swift-new`, mac, reference =
installed vitals-zig from main 75c4048):

```
check                             | vitals-zig       | vitals-swift-new
----------------------------------+------------------+-----------------
cli                               | identical        | identical
flags                             | identical        | differs 2/29
flags-notty                       | identical        | identical
flags-daemon-interval0            | identical        | identical
dump-fake-btop                    | identical        | identical
dump-fake-classic                 | identical        | identical
dump-fake-jobs                    | identical        | identical
dump-fake-fleet                   | identical        | identical
daemon-start                      | ok               | ok
daemon-info-keys                  | identical        | identical
daemon-series                     | identical        | identical
daemon-live                       | ok               | ok
dump-real-daemon-vitals-zig       | identical        | identical
dump-real-daemon-vitals-swift-new | identical        | identical
hostile-daemon                    | ok               | ok
hostile-client                    | ok               | ok
hostile-client-answers            | -                | identical
stall-recover                     | ok               | ok
nodaemon-dump                     | identical        | identical
nodaemon-pty                      | ok               | ok
keys: shift-right                 | ok               | ok
keys: F1                          | ok               | ok
keys: F2                          | ok               | ok
```

The two `flags` differences are the expected ones: `version` (the binary
names itself) and `host-unknown` (Z6: Swift shows the connection error).
Beyond the harness, 1018 `--dump` cases against fake daemons with fixed
process and sensor answers (sizes × privacy × hosts with and without
panels, sort keys, `o`, wheel and `--scroll`, classic, jobs, fleets of 40 and
300 hosts) were all identical to vitals-zig, and a pty script checking mouse
mode on/off around `q`, `^Z`, `SIGTERM`/`INT`/`HUP`/`QUIT`/`SEGV` and
`--no-mouse` passed for both on mac and lin-big-omarchy. See
`testlangs/swift/docs/COMPARISON.md` for Zig issues found (fleet `onTop` buffer
overflow on multi-byte names, procs header misaligned below 35 columns,
process requests continuing in classic view).

### vitals-cpp catch-up to main (branch cpp-catchup, 7 December 2026)

vitals-cpp now has the zig-fixes behaviours, the sensors and process
panels, mouse, touch and scrolling, and `import-host-telemetry` (its own
xz/LZMA2 decoder, a port of Zig std's; C1 is fixed for C++). Re-run on the
Mac, `parity/run.sh --quick vitals-zig testlangs/cpp/build/vitals-cpp`, reference =
installed vitals-zig from main:

```
check                       | vitals-zig       | vitals-cpp
----------------------------+------------------+-----------------
cli                         | identical        | identical
flags                       | identical        | identical
flags-notty                 | identical        | identical
flags-daemon-interval0      | identical        | identical
dump-fake-btop              | identical        | identical
dump-fake-classic           | identical        | identical
dump-fake-jobs              | identical        | identical
dump-fake-fleet             | identical        | identical
daemon-start                | ok               | ok
daemon-info-keys            | identical        | identical
daemon-series               | identical        | identical
daemon-live                 | ok               | ok
dump-real-daemon-vitals-zig | identical        | identical
dump-real-daemon-vitals-cpp | identical        | identical
hostile-daemon              | ok               | ok
hostile-client              | ok               | ok
hostile-client-answers      | -                | identical
stall-recover               | ok               | ok
nodaemon-dump               | identical        | identical
nodaemon-pty                | ok               | ok
keys: shift-right           | ok               | ok
keys: F1                    | ok               | ok
keys: F2                    | ok               | ok
```

Also: `testlangs/cpp/tests/compare-dump.sh` 408/408 byte-identical (host view with
panels, `--keys` incl. SGR mouse reports, `--scroll`, privacy; fleet);
`testlangs/cpp/tests/compare-import.py` 300/300 random import directories identical
in output and chunk files; `fuzz-xz` 2,000,000 mutated archives under
ASan + UBSan, 0 crashes. Details in `testlangs/cpp/docs/COMPARISON.md`.

## vitals-nim caught up to main (branch nim-catchup, 7 December 2026)

vitals-nim was brought up to main 75c4048. The new parts are:

- the process and sensors boxes;
- mouse, touch and scrolling;
- the scrolling fleet;
- `import-host-telemetry`;
- the fs label rules;
- daemon back-pressure;
- the TUI fix-ups.

Details are in `testlangs/nim/docs/COMPARISON.md`. The harness ran as `parity/run.sh --quick vitals-zig testlangs/nim/build/vitals-nim`, with the installed vitals-zig built from main as the reference.

mac:

```
check                       | vitals-zig       | vitals-nim      
----------------------------+------------------+-----------------
cli                         | identical        | identical       
flags                       | identical        | identical       
flags-notty                 | identical        | identical       
flags-daemon-interval0      | identical        | identical       
dump-fake-btop              | identical        | identical       
dump-fake-classic           | identical        | identical       
dump-fake-jobs              | identical        | identical       
dump-fake-fleet             | identical        | identical       
daemon-start                | ok               | ok              
daemon-info-keys            | identical        | identical       
daemon-series               | identical        | identical       
daemon-live                 | ok               | ok              
dump-real-daemon-vitals-zig | identical        | identical       
dump-real-daemon-vitals-nim | identical        | identical       
hostile-daemon              | ok               | ok              
hostile-client              | ok               | ok              
hostile-client-answers      | -                | identical       
stall-recover               | ok               | ok              
nodaemon-dump               | identical        | identical       
nodaemon-pty                | ok               | ok              
keys: shift-right           | ok               | ok              
keys: F1                    | ok               | ok              
keys: F2                    | ok               | ok              
```

lin-big-omarchy (gpu-box):

```
check                       | vitals-zig       | vitals-nim      
----------------------------+------------------+-----------------
cli                         | identical        | differs 1/26    
flags                       | identical        | identical       
flags-notty                 | identical        | identical       
flags-daemon-interval0      | identical        | identical       
dump-fake-btop              | identical        | identical       
dump-fake-classic           | identical        | identical       
dump-fake-jobs              | identical        | identical       
dump-fake-fleet             | identical        | identical       
daemon-start                | ok               | ok              
daemon-info-keys            | identical        | identical       
daemon-series               | identical        | identical       
daemon-live                 | ok               | ok              
dump-real-daemon-vitals-zig | identical        | identical       
dump-real-daemon-vitals-nim | identical        | identical       
hostile-daemon              | ok               | ok              
hostile-client              | ok               | ok              
hostile-client-answers      | -                | identical       
stall-recover               | ok               | ok              
nodaemon-dump               | identical        | identical       
nodaemon-pty                | ok               | ok              
keys: shift-right           | ok               | ok              
keys: F1                    | ok               | ok              
keys: F2                    | ok               | ok              
```

The `cli` difference on gpu-box is `summary-abs-json`. Its `end` is one
second later, because the two runs straddled a second boundary. Rerunning
`--only cli` gave `identical`.

An extra `--dump` sweep ran against fake daemons that also answer `p`/`n`.
It covered 910 cases: views × hosts × privacy × 14 sizes, `--keys` (sort
keys, `o`, arrows, PgDn, End, wheel, a click, F1/F2), `--scroll`, and a
15-host fleet. The Zig main build and vitals-nim were identical in 910 of
910 cases, on the Mac and on gpu-box.

## Rust catch-up to main (branch rust-catchup, 7 December 2026)

vitals-rs now follows Zig `main` after the zig-fixes, zig-panels and
zig-mouse merges: the fix-up behaviours above, the process and sensors
collectors with the daemon's `p`/`n` requests, the TUI's process and
sensors boxes, mouse and touch, narrow pages and the scrolling fleet.

### Re-run (`parity/run.sh --quick vitals-zig vitals-rs`, rs release build from rust-catchup, reference = installed vitals-zig from main)

mac:

```
check                       | vitals-zig       | vitals-rs       
----------------------------+------------------+-----------------
cli                         | identical        | identical       
flags                       | identical        | differs 1/29    
flags-notty                 | identical        | identical       
flags-daemon-interval0      | identical        | identical       
dump-fake-btop              | identical        | identical       
dump-fake-classic           | identical        | identical       
dump-fake-jobs              | identical        | identical       
dump-fake-fleet             | identical        | identical       
daemon-start                | ok               | ok              
daemon-info-keys            | identical        | identical       
daemon-series               | identical        | identical       
daemon-live                 | ok               | ok              
dump-real-daemon-vitals-zig | identical        | identical       
dump-real-daemon-vitals-rs  | identical        | identical       
hostile-daemon              | ok               | ok              
hostile-client              | ok               | ok              
hostile-client-answers      | -                | identical       
stall-recover               | ok               | ok              
nodaemon-dump               | identical        | identical       
nodaemon-pty                | ok               | ok              
keys: shift-right           | ok               | ok              
keys: F1                    | ok               | ok              
keys: F2                    | ok               | ok              
```

lin-big-omarchy (x86_64, RTX 3090), the same binary installed on lin-omarchy:

```
check                       | vitals-zig       | vitals-rs       
----------------------------+------------------+-----------------
cli                         | identical        | identical       
flags                       | identical        | differs 1/29    
flags-notty                 | identical        | identical       
flags-daemon-interval0      | identical        | identical       
dump-fake-btop              | identical        | identical       
dump-fake-classic           | identical        | identical       
dump-fake-jobs              | identical        | identical       
dump-fake-fleet             | identical        | identical       
daemon-start                | ok               | ok              
daemon-info-keys            | identical        | identical       
daemon-series               | identical        | identical       
daemon-live                 | ok               | ok              
dump-real-daemon-vitals-zig | identical        | identical       
dump-real-daemon-vitals-rs  | identical        | identical       
hostile-daemon              | ok               | ok              
hostile-client              | ok               | ok              
hostile-client-answers      | -                | identical       
stall-recover               | ok               | ok              
nodaemon-dump               | identical        | identical       
nodaemon-pty                | ok               | ok              
keys: shift-right           | ok               | ok              
keys: F1                    | ok               | ok              
keys: F2                    | ok               | ok              
```

The one `flags` difference is `host-unknown` (Z6). Its cause: Zig's
`setStatus` formats into a 128-byte `status_msg` and, when the message
does not fit, sets it to "" (`bufPrint(...) catch ""`). The harness's
socket path makes "cannot connect to … (…); retrying in 1s (r now)"
longer than 128 bytes, so the status vanishes and the hint line shows; a
short address shows the status in both. vitals-rs keeps the message
(`String`). Low severity: a long address loses its error message.

Process and sensors boxes (not covered by the harness, whose fake daemon
does not answer `p`/`n`): `--dump` of vitals-zig and vitals-rs against a
fake daemon that also answers `p` and `n` with fixed process and sensor
lists (three hosts: the local fixture with macOS-style keys including net,
gpu-box and nas with Linux keys and "W est"), over sizes from 16x5 to
200x60, btop/classic/jobs/fleet, privacy 0–2, `--keys` (`o`, `oo`, sort
keys, ↓, PgDn, End, shift-↓, a wheel step over the process box, a click
on a sort tag, `s`, `b`) and `--scroll` 0/3/40:

| host | cases | identical | differ |
|---|---|---|---|
| mac (local fixture `mac`, a third of the cases) | 434 (btop 357, classic 21, fleet 35, jobs 21) | 434 | 0 |
| lin-big-omarchy (local fixture `gpu-box`, every case) | 3162 (btop 2601, classic 153, fleet 255, jobs 153) | 3108 | 54, all fleet |

The 54 fleet differences are a Zig race (RC3 below): there the local
fixture and the `gpu-box` host report the same host name, and vitals-zig
sometimes shows both cards where vitals-rs hides the second. Run one at a
time, both hide it every time (6 of 6 each).

Mouse mode in a pty (120x40, both binaries the same): the SGR mouse
modes 1000/1002/1006 are turned on at start and off before the alternate
screen is left on `q`, on `SIGTERM` and on `^Z` (and on again after
`SIGCONT`); `--no-mouse` never turns them on.

Daemon cost with a TUI showing the process and sensors boxes (5 min,
installed daemons, CPU / RSS): mac 0.61% / 13.4 MB (Zig 0.61% / 21.6 MB),
lin-big-omarchy 1.53% / 16.1 MB (Zig 1.46% / 18.8 MB), lin-omarchy
0.31% / 7.0 MB (Zig 0.30% / 7.1 MB). Idle, before → after this branch:
mac 0.15% → 0.16%, lin-big-omarchy 0.27% → 0.24%, lin-omarchy 0.088% →
0.092%.

Found while porting (Zig, not fixed here):

| # | finding | severity |
|---|---|---|
| RC1 | `fleet.zig` `onTop` cuts the busiest process name with `tui.ucut(name, 32)`, which counts code points, then copies that many bytes into the 32-byte `top_name`. A daemon that sends a longer multi-byte name (Zig's own caps names at 32 bytes; any other or hostile daemon) crashes the fleet view: 20 × `Ä` gives `panic: index out of bounds: index 40, len 32` in the installed vitals-zig. vitals-rs is not affected. | critical (a hostile daemon crashes the client) |
| RC2 | Z6's cause, above: status messages over 128 bytes are dropped. | low |
| RC3 | `fleet.zig` `markDup` runs only when a host's own `I` frame arrives and compares it with the hosts listed before it. If the later entry's info arrives first (load, a slower local socket), neither host is marked and the same machine shows twice. vitals-rs re-checks every host after each frame, so the result does not depend on arrival order. | low |

## Odin catch-up to main (branch odin-catchup, 7 December 2026, Odin only)

vitals-odin ported zig-fixes, zig-panels (process and sensors boxes, daemon
`p`/`n` requests, privacy, fleet top process) and zig-mouse (SGR mouse,
`^Z`, scrolling fleet and host pages, `--scroll`, `--keys`);
`import-host-telemetry` was already there. Re-run
(`parity/run.sh --quick vitals-zig vitals-odin-new`, mac, reference =
installed vitals-zig from main):

```
check                            | vitals-zig       | vitals-odin-new
---------------------------------+------------------+-----------------
cli                              | identical        | identical
flags                            | identical        | differs 1/29
flags-notty                      | identical        | identical
flags-daemon-interval0           | identical        | identical
dump-fake-btop                   | identical        | identical
dump-fake-classic                | identical        | identical
dump-fake-jobs                   | identical        | identical
dump-fake-fleet                  | identical        | identical
daemon-start                     | ok               | ok
daemon-info-keys                 | identical        | identical
daemon-series                    | identical        | identical
daemon-live                      | ok               | ok
dump-real-daemon-vitals-zig      | identical        | identical
dump-real-daemon-vitals-odin-new | identical        | identical
hostile-daemon                   | ok               | ok
hostile-client                   | ok               | ok
hostile-client-answers           | -                | identical
stall-recover                    | ok               | ok
nodaemon-dump                    | identical        | identical
nodaemon-pty                     | ok               | ok
keys: shift-right                | ok               | ok
keys: F1                         | ok               | ok
keys: F2                         | ok               | ok
```

The one `flags` difference is the expected `host-unknown` (Z6: Odin shows
the connection error). Beyond the harness, `testlangs/odin/tests/compare-dump.py`
compared 522 `--dump` cases against fake daemons with fixed process and
sensor answers (29 modes: privacy, hosts with and without panels, sort keys,
`o`, arrows, wheel, click, F-keys, `--scroll`, classic, jobs, zoom, fleets of
3 and 40 hosts; × 18 sizes down to 1x1): all identical to vitals-zig.
`testlangs/odin/tests/pty-mouse.py` (mouse mode on/off around `q`, `^Z`,
`SIGTERM`/`INT`/`HUP`/`QUIT`/`SEGV`, `--no-mouse`) passed for both. The
daemons' `n` sensor rows and info keys match Zig on lin-big-omarchy,
lin-omarchy and mac. See `testlangs/odin/docs/COMPARISON.md` for CPU/RSS and friction.

### vitals-objc catch-up to main (branch objc-catchup, 7 December 2026)

vitals-objc now has the zig-fixes behaviours, the sensors and process
panels, mouse, touch and scrolling, and `import-host-telemetry` (its own
xz/LZMA2 decoder, ported from vitals-c's). Re-run on the Mac,
`parity/run.sh --quick vitals-zig vitals-objc` (the new build), reference =
installed vitals-zig from main:

```
check                        | vitals-zig       | vitals-objc
-----------------------------+------------------+-----------------
cli                          | identical        | identical
flags                        | identical        | identical
flags-notty                  | identical        | identical
flags-daemon-interval0       | identical        | identical
dump-fake-btop               | identical        | identical
dump-fake-classic            | identical        | identical
dump-fake-jobs               | identical        | identical
dump-fake-fleet              | identical        | identical
daemon-start                 | ok               | ok
daemon-info-keys             | identical        | identical
daemon-series                | identical        | identical
daemon-live                  | ok               | ok
dump-real-daemon-vitals-zig  | identical        | identical
dump-real-daemon-vitals-objc | identical        | identical
hostile-daemon               | ok               | ok
hostile-client               | ok               | ok
hostile-client-answers       | -                | identical
stall-recover                | ok               | ok
nodaemon-dump                | identical        | identical
nodaemon-pty                 | ok               | ok
keys: shift-right            | ok               | ok
keys: F1                     | ok               | ok
keys: F2                     | ok               | ok
```

Also: `testlangs/objc/tests/compare-dump.py` 468/468 byte-identical on the Mac and
468/468 on lin-big-omarchy (host view with panels, sort keys, `o`, `--keys`
incl. SGR mouse reports, `--scroll`, privacy, classic, jobs, fleet);
`testlangs/objc/tests/compare-import.py` 300/300 random import directories identical
in output and chunk files; unit tests under ASan + UBSan pass on the Mac
(109) and Linux (117); a pty check of mouse mode around `q`, signals, `^Z`
and `--no-mouse` matches vitals-zig on both. Details in
`testlangs/objc/docs/COMPARISON.md`.

## Fixes on branch zig-fixes2 (7 December 2026, Zig only)

The Zig bugs the Swift, C++, Odin, Rust and C catch-ups found (RC1–RC3,
Z6, the ports' COMPARISON.md files). Each was reproduced first: the new
unit test was run against the unfixed code (RC1 panicked with exactly
`index out of bounds: index 40, len 32`; the others failed their
assertions), and the xz cut was also reproduced with the installed
binary ("raw/….htz: 0 rows", exit 0). Swift's "leaked DNS lookup in
Fleet.open" cannot happen and was not changed.

| finding | change | regression test |
|---|---|---|
| RC1 | The fleet's top-process name: `ucut(name, 32)` (32 characters), then `utf8Prefix(…, 32)` (at most 32 bytes, backing off over continuation bytes). The C++ and Odin rule; same text as before for ASCII names. | `fleet` "the top process name is cut to 32 bytes on a character boundary" |
| RC2 / Z6 | `status_msg` is 512 bytes; a longer status keeps its first 509 bytes cut on a UTF-8 boundary, then "…" (`sys.fmtCut`), instead of becoming empty. The same `fmtCut` replaces `catch ""` for the jobs view's "REQUESTER LEASE" line (256 bytes) and privacy-2 sensor labels "GROUP N" (32 bytes). | `tui` "a status message too long for its buffer is cut with an ellipsis…", `sys` "fmtCut…"; harness `host-unknown` now identical for Rust and Odin |
| RC3 | `markDups` runs over every host after each `I` frame: a host is hidden when an earlier, still-visible entry reports the same `host`; the earlier entry always wins. A host hidden this way also drops a pending connect or lookup. | `fleet` "duplicate hosts do not depend on which info frame arrives first" (4 arrival orders) |
| procs in classic | `App.draw` clears `want_procs`/`want_sensors` before every frame (only btop's draw did): classic, a too-small screen and `o` send no `p`/`n` requests, and the sort keys `c m d n e` no longer act on the hidden list in the classic view. | `btop` "leaving the btop view stops the process and sensor requests" |
| procs header < 35 columns | Without the pid column the header is laid out as the rows: the name title at 0 ("Program", or "Program  Command" under the same rule as with pid: privacy 0, a row has args, name column ≥ 18), then the other titles after the name column. | `btop` "process box below 35 columns: the header lines up with the rows" (widths 22–60) |
| xz checks (C++ #10, Nim) | `import-host-telemetry` reads the xz container itself (`std.compress.lzma2` for the data) and verifies each block header CRC32, reserved flag bits and declared sizes; each block's CRC32/CRC64/SHA-256; the index (record count, each record's unpadded and uncompressed size against the block, zero padding, CRC32); the footer (CRC32, backward size, flags equal to the header's, `YZ`). Every cut is an error, including one inside a check field (std returned the text so far: the block was lost, "0 rows", exit 0). Errors after the stream header print `ReadFailed` as before and skip the file; bytes after the footer are still ignored. | `import` "xz: block checks, index and footer are verified; any cut is an error" (python-lzma CRC32/CRC64/SHA-256/none and a 3-block `xz` archive: every prefix, every bit flip, a changed data byte that std accepts) |
| CSV memory (C catch-up) | CSV columns grow as lists instead of being copied one element longer per row into the arena (quadratic: 11 GB for 9,065 rows on the Mac). | `import` "csv rows: memory grows linearly with the row count" (500/1000/2000 rows; fails before the fix) |

Other instances looked for: copies of character-count cuts into fixed
buffers (none left: every other `@memcpy` into a fixed buffer is bounded
in bytes); `catch ""` on user-visible text (the remaining ones format
numbers or fixed labels into buffers that fit them; the btop theme source
path and keys built for lookups are not shown); per-frame-only checks (the
fleet dup check was the only cross-host one).

Behaviour the ports should copy:

1. Fleet top process: cut the name to 32 characters (lead-byte lengths as
   `ucut`), then, if that is over 32 bytes, to 32 bytes backing off over
   continuation bytes (`s[n] & 0xC0 == 0x80`). C++ and Odin already do
   this; Rust, Swift and Nim keep 32 characters (differs only for names
   over 32 bytes).
2. Status line: keep up to 512 bytes; a longer message becomes its first
   509 bytes cut back to a UTF-8 boundary, then "…" (U+2026, 3 bytes). Nim,
   C and C++ drop messages of 128+ bytes (Zig's old bug); Odin cuts at 160
   bytes without a boundary check; Rust and Swift keep the whole string
   (identical on any terminal under ~500 columns).
3. Jobs view "REQUESTER LEASE" (256-byte buffer) and privacy-2 sensor
   labels "GROUP N" (32-byte buffer): the same cut-with-"…" rule instead of
   an empty string.
4. Fleet duplicates: after each info frame, re-check all hosts in table
   order; hide a host whose `host` equals that of an earlier visible host
   (Rust already does this after each read).
5. Process/sensor requests only while the btop view draws those boxes;
   sort keys do nothing in the classic view.
6. Process header without the pid column: "Program" (or "Program  Command")
   at x = 0, then Cpu%/Mem/… right-aligned at the same ends as the row
   values. Any port that copied the overwritten header changes its dumps
   below 35 columns.
7. `import-host-telemetry`: reject (print `PATH: ReadFailed`, skip the
   file) any xz archive whose block check, index or footer fails, or that
   is cut anywhere. Nim already rejects bad CRC32/CRC64 (also check
   SHA-256 and the index record sizes); C++ copied Zig's skip on purpose
   and should verify now.
8. CSV import memory must be linear in rows.

### Re-run (`parity/run.sh --quick vitals-zig vitals-rs vitals-odin`, mac, installed builds; vitals-zig from zig-fixes2)

```
check                        | vitals-zig       | vitals-rs        | vitals-odin
-----------------------------+------------------+------------------+-----------------
cli                          | identical        | differs 1/26     | differs 1/26
flags                        | identical        | identical        | identical
(every other row)            | identical / ok   | identical / ok   | identical / ok
```

Changed rows: `flags` for vitals-rs and vitals-odin, `differs 1/29` →
`identical` (`host-unknown`, Z6: Zig now shows the "cannot connect"
status as they do). The `cli` difference is `summary-1d-json`, whose
window ends at the current second: a re-run of the group alone was
identical for both, and another showed it for Odin only, so it is timing,
not a change. Every other row is as before. Ports that still drop long
status messages (Nim, C, C++) will now differ on `host-unknown`.

## C++ copies zig-fixes2

vitals-cpp (branch cpp-fixes2) copies rules 1–8 of "Fixes on branch
zig-fixes2". Rule 1 was already its own; rule 8 holds already (columns are
`std::vector`s). `src/xz.cpp` now verifies the xz container as Zig's
`xzText` does (it had copied std's skipped checks on purpose), with its own
CRC64 and SHA-256. The Zig regression tests are ported (`tests/test_import.cpp`,
`tests/test_tui.cpp`).

| check (Mac unless named) | result |
|---|---|
| unit tests, ASan + UBSan | 133 pass; all pass on lin-big-omarchy |
| `parity/run.sh --quick vitals-zig vitals-cpp` | identical / ok in every row; `flags` identical (`host-unknown` now shows the cut status as Zig does) |
| `--dump` vs vitals-zig: 17 sizes incl. 22–40 columns with the process box × 10 modes; duplicate-host fleets; long socket paths up to 600 columns | 200/200 identical |
| import vs vitals-zig: `compare-import.py` (150 Mac + 100 lin-big-omarchy cases), every prefix and bit flip of six archives (4,070 files) | identical |
| `fuzz-xz` 220,000 inputs (ASan + UBSan, lin-big-omarchy), `make check` | 0 crashes |

## Nim copies zig-fixes2

vitals-nim (branch nim-fixes2) copies rules 1–8 of "Fixes on branch
zig-fixes2" (rule 8 held already: columns are `seq`s). `src/xz.nim` already
verified CRC32/CRC64; it now also verifies SHA-256, the block header's
reserved bits, declared sizes and padding, the index records' sizes, the
footer's stream flags and each LZMA chunk's exact packed size, and accepts a
first LZMA chunk without properties as Zig's decoder does. A column line of
an archive is now parsed before its field count is checked, so a bad field
reports `InvalidCharacter` as in Zig (it was `Corrupt`: two
`compare-import.py` cases out of 150 differed before). The Zig regression
tests are ported (`tests/test_import.nim`, suite "zig-fixes2" in
`tests/test_tui.nim`).

| check (Mac unless named) | result |
|---|---|
| unit tests | all pass on the Mac and lin-big-omarchy |
| `parity/run.sh --quick vitals-zig vitals-nim` | identical / ok in every row; `flags` identical (`host-unknown`) |
| `--dump` vs vitals-zig: 17 sizes incl. 22–40 columns with the process box × 10 modes; duplicate-host fleets; long socket paths up to 600 columns | 200/200 identical |
| import vs vitals-zig: `testlangs/cpp/tests/compare-import.py` (200 Mac + 100 lin-big-omarchy cases), every prefix and bit flip of six archives (4,070 files) | identical |
| xz fuzz, runtime checks on (lin-big-omarchy) | 303,000 inputs, no Defect |

## Objective-C copies zig-fixes2

vitals-objc (branch objc-fixes2) copies rules 1–8 of "Fixes on branch
zig-fixes2" (rule 8 held already: CSV columns double). `src/VTXz.m` now
verifies the xz container as Zig's `xzText` does (it had copied std's
skipped checks on purpose), with its own CRC64 and SHA-256. Rule 1 fixed a
real overrun: 32 characters of a multibyte top-process name were copied into
the 33-byte `top_name` (Zig's RC1). The fleet footer now shows the whole
status line (it copied at most 255 bytes), and the privacy-2 sensor label no
longer cuts the group name at 23 bytes. The Zig regression tests are ported
(`tests/test_import.m`, `tests/test_tui.m`).

| check (Mac unless named) | result |
|---|---|
| unit tests, ASan + UBSan | Mac 117, lin-big-omarchy 125: all pass; `make check` clean |
| `parity/run.sh --quick vitals-zig vitals-objc` | identical / ok in every row; `flags` identical (`host-unknown`) |
| `--dump` vs vitals-zig: 17 sizes incl. 22–40 columns with the process box × 10 modes; duplicate-host fleets; long socket paths up to 600 columns | 200/200 identical |
| import vs vitals-zig: `testlangs/cpp/tests/compare-import.py` (200 cases), every prefix and bit flip of six archives (4,070 files) | identical |
| xz fuzz, ASan + UBSan (lin-big-omarchy, scratch harness over `xz_decode`) | 303,000 inputs, no reports |

## vitals-c caught up with main 75c4048 (7 December 2026, branch c-catchup)

vitals-c now has every Zig change after 8ac1005: process and sensors boxes,
mouse/touch/scrolling, the fleet rework, the daemon limits, the CLI and
collector fixes, and `import-host-telemetry` with its own xz decoder (see
`testlangs/c/docs/COMPARISON.md`). `parity/run.sh --quick vitals-zig testlangs/c/build/vitals-c`
on the Mac:

```
check                       | vitals-zig       | vitals-c
----------------------------+------------------+-----------------
cli                         | identical        | identical
flags                       | identical        | identical
flags-notty                 | identical        | identical
flags-daemon-interval0      | identical        | identical
dump-fake-btop              | identical        | identical
dump-fake-classic           | identical        | identical
dump-fake-jobs              | identical        | identical
dump-fake-fleet             | identical        | identical
daemon-start                | ok               | ok
daemon-info-keys            | identical        | identical
daemon-series               | identical        | identical
daemon-live                 | ok               | ok
dump-real-daemon-vitals-zig | identical        | identical
dump-real-daemon-vitals-c   | identical        | identical
hostile-daemon              | ok               | ok
hostile-client              | ok               | ok
hostile-client-answers      | -                | identical
stall-recover               | ok               | ok
nodaemon-dump               | identical        | identical
nodaemon-pty                | ok               | ok
keys: shift-right           | ok               | ok
keys: F1                    | ok               | ok
keys: F2                    | ok               | ok
```

Every C row of the result matrix above that said `differs`, `crash` or
`FAIL` (flags 5, hostile-daemon SIGPIPE, hostile-client, keys) is now
`identical`/`ok`. Beyond the harness, on the Mac and on lin-big-omarchy
against a ReleaseSafe build of main: `--dump` with recorded process and
sensor panels, `--keys` and `--scroll` (176 cases per fixture; all identical
but a clock cut too short to mask), fleet and `--host` dumps (88 of 88), and
`import-host-telemetry` on real and synthetic archives (identical output and
chunk files).

New Zig findings from this round, not fixed in Zig:
`import-host-telemetry` needs memory quadratic in the rows of a live CSV
(11 GB for 9,000 rows on the Mac; it passed 38 GB on lin-big-omarchy's
47,000-row CSV). `std.compress.xz` never verifies block checks, and an
archive cut inside a check field imports without that block and without an
error.

## TypeScript catch-up to main (branch ts-catchup, 7 December 2026)

vitals-ts now follows Zig `main` at d304a77: the fix-up behaviours above,
the process and sensors collectors with the daemon's `p`/`n` requests and
the series `fan.N`, `batt.w` and `t.board`, the TUI's process and sensors
boxes, mouse and touch, narrow pages and the scrolling fleet.

The reference here is vitals-zig built from d304a77, not the installed
`~/.local/bin/vitals-zig`: that binary was replaced during this work (06:12,
on the Mac and lin-big-omarchy) by a build of branch zig-fixes2, whose
process box aligns its header differently below 35 columns. A sweep
against the replaced binary showed 46 differences, all from that change.

### Re-run (`parity/run.sh --quick vitals-zig vitals-ts`, ts from ts-catchup: the Mac bundle run by bun, the Linux `bun build --compile` executable)

mac:

```
check                       | vitals-zig       | vitals-ts       
----------------------------+------------------+-----------------
cli                         | identical        | identical       
flags                       | identical        | identical       
flags-notty                 | identical        | identical       
flags-daemon-interval0      | identical        | identical       
dump-fake-btop              | identical        | identical       
dump-fake-classic           | identical        | identical       
dump-fake-jobs              | identical        | identical       
dump-fake-fleet             | identical        | identical       
daemon-start                | ok               | ok              
daemon-info-keys            | identical        | identical       
daemon-series               | identical        | identical       
daemon-live                 | ok               | ok              
dump-real-daemon-vitals-zig | identical        | identical       
dump-real-daemon-vitals-ts  | identical        | identical       
hostile-daemon              | ok               | ok              
hostile-client              | ok               | ok              
hostile-client-answers      | -                | identical       
stall-recover               | ok               | ok              
nodaemon-dump               | identical        | identical       
nodaemon-pty                | ok               | ok              
keys: shift-right           | ok               | ok              
keys: F1                    | ok               | ok              
keys: F2                    | ok               | ok              
```

lin-big-omarchy (x86_64, RTX 3090), the same executable installed on
lin-omarchy:

```
check                       | vitals-zig       | vitals-ts       
----------------------------+------------------+-----------------
cli                         | identical        | identical       
flags                       | identical        | identical       
flags-notty                 | identical        | identical       
flags-daemon-interval0      | identical        | identical       
dump-fake-btop              | identical        | identical       
dump-fake-classic           | identical        | identical       
dump-fake-jobs              | identical        | identical       
dump-fake-fleet             | identical        | identical       
daemon-start                | ok               | ok              
daemon-info-keys            | identical        | identical       
daemon-series               | identical        | identical       
daemon-live                 | ok               | ok              
dump-real-daemon-vitals-zig | identical        | identical       
dump-real-daemon-vitals-ts  | identical        | identical       
hostile-daemon              | ok               | ok              
hostile-client              | ok               | ok              
hostile-client-answers      | -                | identical       
stall-recover               | ok               | ok              
nodaemon-dump               | identical        | identical       
nodaemon-pty                | ok               | ok              
keys: shift-right           | ok               | ok              
keys: F1                    | ok               | ok              
keys: F2                    | ok               | ok              
```

`hostile-client` failed `rss-growth` on the Mac before this branch's last
commit (115 MB to 390 MB), and with the installed pre-catch-up build too
(60 MB to 300 MB); the limit is 200 MB of growth, Zig went from 12 MB to
65 MB. After an 11 MB answer
the daemon kept the grown output buffer and its garbage until the heap
next grew. It now gives a big answer's client a fresh buffer and runs a
full collection once the answer is written: 116 MB to 232 MB in this run
(60 to 235 and 61 to 233 in two others). On Linux the growth was within
the limit throughout (121 MB to 189 MB before the fix, none after).

Process and sensors boxes: the same `--dump` sweep as the Rust section
(fake daemons that also answer `p` and `n`; three hosts; 14 sizes from
16x5 to 200x55; btop, classic, jobs, fleet; privacy 0 to 2; 18 `--keys`
cases; `--scroll` 3 and 40), vitals-zig from d304a77 against vitals-ts:

| host | cases | identical | differ |
|---|---|---|---|
| mac (local fixture `mac`) | 1218 (btop 924, classic 126, fleet 126, jobs 42) | 1218 | 0 |
| lin-big-omarchy (local fixture `gpu-box`) | 1218 (the same) | 1176 | 42, all fleet |

The 42 fleet differences are RC3: the local fixture and `gpu-box` report
the same host name, and which card is hidden depends on which info frame
arrives first. Under the sweep's load Zig showed 3 cards where vitals-ts
showed 2 in 22 cases, and the reverse in 12. One at a time, both show the
same 3 cards 8 times of 8. vitals-ts ports `markDup` as Zig has it.

Mouse mode in a pty (120x40, a job-control parent so that `SIGTSTP` stops
the TUI; vitals-ts and vitals-zig the same): the SGR modes 1000/1002/1006
are on at start and off before the alternate screen is left on `q`,
`SIGTERM`, `^Z` and an outside `SIGTSTP`, and on again after `SIGCONT`;
`--no-mouse` never turns them on.

Daemon cost, throwaway daemons (empty config, one GC marker), 60 s after
a 20 s warm-up, CPU / RSS, idle and with a client asking for `p` (40 rows)
and `n` every 2 s: mac 0.25% / 75 MB and 0.76% / 102 MB (Zig 0.12% /
13 MB and 0.38% / 14 MB); lin-big-omarchy 0.55% / 110 MB and 1.12% /
125 MB (Zig 0.20% / 17 MB and 0.58% / 17 MB). Idle before → after this
branch, lin-big-omarchy over 180 s: 0.37% → 0.43%, the same RSS. A process
scan with its answer takes 3.0 ms for 620 processes on the Mac and 8.7 ms
for 572 on lin-big-omarchy, with no heap growth over 30 scans.

TS reproduces RC2 on purpose (statuses over 128 bytes are dropped, as in
Zig), so `flags` is identical. RC1 cannot happen in TS: the name is cut
by code points into a string, with no fixed buffer to overrun. No new Zig
findings. The Mac sensors list first looked different (21 more rows in
vitals-ts): the SMC is enumerated once and rails that read 0 then are left
out; fresh daemons started together list the same 312 rows.

## Rust copies zig-fixes2 (branch rust-fixes2, 7 December 2026, Rust only)

The eight rules of "Fixes on branch zig-fixes2", in vitals-rs:

| rule | change |
|---|---|
| 1 top process | `str_prefix(ucut(name, 32), 32)`: 32 characters, then at most 32 bytes on a character boundary (was 32 characters, up to 128 bytes). |
| 2 status line | `set_status` goes through `fmt_cut(STATUS_MAX = 512)`: a longer message keeps its first 509 bytes on a boundary and "…" (Rust kept the whole string). |
| 3 lease / GROUP N | `fmt_cut(256, …)` and `fmt_cut(32, …)` instead of `sf!` (cut at the buffer size with no "…"). |
| 4 duplicates | `mark_dups` already ran over every host after each read; a hidden host now also drops a pending connect, a lookup and a scheduled reconnect. |
| 5 procs in classic | `State::draw` clears `want_procs`/`want_sensors` before every frame (a loading screen in btop kept the previous frame's flags; the sort keys then acted). |
| 6 header < 35 cols | name title first at 0, then the other titles after the name column. |
| 7 xz | `xz_text` walks the container as Zig's xzText (lzma-rs's raw LZMA2 decoder for the data, `raw_decoder` feature): block header CRC32/reserved bits/sizes, CRC32/CRC64/SHA-256 block checks (hand-written CRC64 and SHA-256), index, footer; bytes after the footer ignored. lzma-rs had rejected every SHA-256 archive and any trailing bytes, and accepted a chunk whose range coder's first byte is not 0 or whose packed size is wrong (now checked from the chunk headers). Errors are Zig's names (`EndOfStream`, `NotXzStream`, `WrongChecksum`, `ReadFailed`). |
| 8 CSV memory | already linear (`Vec::push`); test added. |

Also found by `testlangs/cpp/tests/compare-import.py` and fixed: decompressed text with
invalid UTF-8 (stored garbage before the header) made the whole file
`Corrupt` where Zig imports it (now replaced, as Zig only fails the lines it is
on); archive integers are read as Zig's `parseInt` (sign, `_` between digits)
with its error names `InvalidCharacter`/`Overflow` instead of `Corrupt`; CSV
rows over 512 fields are skipped as in Zig.

Tests: the Zig tests ported (`fmt_cut…`, status cut, top name 32 bytes,
duplicates in 4 arrival orders, leaving btop stops requests, header below 35
columns, xz every cut/every bit flip/changed data byte/stream-header names
over the same five archives, CSV memory) plus CRC64/SHA-256 vectors and Zig
integer errors; the top-name and header tests fail without the fix. `cargo
test`: 149 passed on mac and lin-big-omarchy.

Verification (release builds against the installed vitals-zig bbb632a):

- `parity/run.sh --quick vitals-zig <new vitals-rs>`: every row identical/ok
  on mac and lin-big-omarchy (flags incl. host-unknown).
- import (`testlangs/cpp/tests/compare-import.py`): 300 random corpora on mac and 200
  on lin-big-omarchy with valid, truncated and mutated archives: all
  identical (stdout, rc, every chunk file); before the fixes 35 of 150
  differed.
- dumps: the parity fakes at 14 sizes of 20-40 columns × 3 hosts × 3
  privacy levels (btop and classic), fleets with duplicate hosts at 4 sizes
  × 3 privacy levels, long socket paths and host names at 80-600 columns:
  identical; process-box headers at 20-40 columns against a scratch vitals-zig
  daemon (the fakes have no processes): identical; a 900-column "cannot
  connect" status for a 600-byte path is now cut exactly as Zig's (the old
  build showed it whole).

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## Swift copies zig-fixes2 (branch swift-fixes2, 7 December 2026, Swift only)

The eight rules of "Fixes on branch zig-fixes2", in vitals-swift:

| rule | change |
|---|---|
| 1 top process | `utf8Cut(cut(name, 32), 32)`: 32 characters, then at most 32 bytes on a character boundary (was 32 characters). |
| 2 status line | `status` cuts itself in `didSet` with `fmtCut(…, statusMax = 512)`: the first 509 bytes on a boundary and "…" (Swift kept the whole string). |
| 3 lease / GROUP N | `fmtCut(…, 256)` and `fmtCut(…, 32)` (were not cut). |
| 4 duplicates | `markDups` already ran over every host after each read; a hidden host now also drops a pending connect, a lookup and a scheduled reconnect. |
| 5 procs in classic | `draw` clears `pv.wantProcs`/`wantSensors` before every frame. |
| 6 header < 35 cols | name title first at 0, then the other titles after the name column. |
| 7 xz | `xzDecode` (the port's own decoder) follows Zig's xzText: first stream only (it read every stream and skipped stream padding), the index records checked against the blocks (they were skipped), zero index padding, index CRC32, footer CRC32/backward size/flags (only "YZ" was checked), SHA-256 block checks (not checked; hand-written SHA-256 added), one filter only, reserved bits. The LZMA2 decoder now counts input as Zig's (range coder normalized after each bit) and rejects a chunk that does not use exactly its packed size, accepts a first LZMA chunk without properties (defaults lc = lp = pb = 0) and no longer rejects an initial code of 0xFFFFFFFF, as Zig. Errors are Zig's names (`EndOfStream`, `NotXzStream`, `WrongChecksum`, `ReadFailed`). |
| 8 CSV memory | already linear (`Array.append`); test added. |

Also, for `testlangs/cpp/tests/compare-import.py`: archive and CSV text is split into
lines and fields on bytes (Swift's `"\r\n"` is one `Character`, so such a
line was never split), and integers are read as Zig's `parseInt` (`_`
between digits; `#rows` and delta errors named `InvalidCharacter` /
`Overflow` as Zig, not `Corrupt`).

Tests: `Tests/VitalsTests/Fixes2Tests.swift`, the Zig tests ported (fmtCut,
status cut, top name 32 bytes, duplicates in 4 arrival orders, leaving btop
stops requests, header below 35 columns, xz every cut/every bit flip/changed
data byte/trailing bytes/second stream/stream-header names over the same
five archives, CSV memory) plus SHA-256 vectors and Zig integer errors.
`swift test`: 58 tests pass on mac (Swift 6.4) and lin-big-omarchy (6.2.1).

Verification (release builds against the installed vitals-zig bbb632a; Linux
build `--static-swift-stdlib`):

- `parity/run.sh --quick vitals-zig <new vitals-swift>`: every row
  identical/ok on mac and lin-big-omarchy (flags incl. host-unknown).
- import (`testlangs/cpp/tests/compare-import.py`): 300 random corpora on mac and 200
  on lin-big-omarchy with valid, truncated and mutated archives: all
  identical (stdout, rc, every chunk file).
- dumps: the parity fakes at 14 sizes of 20-40 columns × 3 hosts × 3
  privacy levels (btop and classic), fleets with duplicate hosts, long socket
  paths and host names: identical; process-box headers at 20-40 columns
  against a scratch vitals-zig daemon: identical; a 900-column "cannot
  connect" status for a 600-byte path is cut exactly as Zig's (the old build
  showed it whole).

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## Odin copies zig-fixes2 (branch odin-fixes2, 7 December 2026, Odin only)

The eight rules of "Fixes on branch zig-fixes2", in vitals-odin:

| rule | change |
|---|---|
| 1 top process | already 32 characters then at most 32 bytes on a boundary; test added. |
| 2 status line | `status_buf` is `STATUS_MAX = 512` bytes and `app_set_status` goes through `fmt_cut`: the first 509 bytes on a UTF-8 boundary and "…" (was cut at 160 bytes anywhere, possibly inside a character). |
| 3 lease / GROUP N | `fmt_cut` into 256- and 32-byte buffers (were not cut). |
| 4 duplicates | `mark_dup` (on a host's own info frame, against earlier hosts) became `mark_dups` over every host after each info frame; a hidden host also drops a pending connect, a lookup and a scheduled reconnect. |
| 5 procs in classic | `app_draw` clears `want_procs`/`want_sensors` before every frame. |
| 6 header < 35 cols | name title first at 0, then the other titles after the name column. |
| 7 xz | `xz_text` walks the container as Zig's xzText, with `core:compress/lzma`'s raw LZMA2 decoder for the data (`core:compress/xz` read every stream after the first, accepted BCJ/Delta filters and printed its own error names): block header CRC32/reserved bits/sizes, CRC32/CRC64/SHA-256 checks, index, footer, bytes after the footer ignored; chunk headers checked as Zig's decoder does (exact packed sizes, properties under 225, range coder starting with 0) and no dictionary-size limit on distances. Errors are Zig's names (`EndOfStream`, `NotXzStream`, `WrongChecksum`, `ReadFailed`). |
| 8 CSV memory | already linear (dynamic arrays); test added. |

Also found by `testlangs/cpp/tests/compare-import.py` and fixed: `strings.split_iterator`
drops a trailing empty field, so an archive column ending in a missing value
was one value short (the file `Corrupt`) and a CSV row ending in one was
skipped (229 of 300 random corpora differed from vitals-zig, most for this);
fields are now split as Zig's `splitScalar`. Integers are read as Zig's
`parseInt` with its error names (`InvalidCharacter`, `Overflow`) instead of
`Corrupt`.

Leak: `nv_load_from` cloned each GPU name (`strings.clone`, nvml.odin:150)
and nothing freed it, so every Linux test that made a collector on a host
with an NVIDIA GPU warned "leak 8B" (reproduced on lin-big-omarchy);
`collector_destroy` now deletes them.

Tests: `src/fixes2_test.odin`, the Zig tests ported (fmt_cut, status cut,
top name 32 bytes, duplicates in 4 arrival orders, leaving btop stops
requests, header below 35 columns, xz every cut/every bit flip/changed data
byte/trailing bytes/second stream/stream-header names over the same five
archives, CSV memory) plus trailing empty fields and Zig integer errors.
`./build.sh test`: 82 tests pass on mac and lin-big-omarchy, with no leak
warnings on Linux.

Verification (release builds against the installed vitals-zig bbb632a):

- `parity/run.sh --quick vitals-zig <new vitals-odin>` on mac and
  lin-big-omarchy: every row identical/ok (flags incl. host-unknown).
- import (`testlangs/cpp/tests/compare-import.py`): 300 random corpora on mac and 200
  on lin-big-omarchy with valid, truncated and mutated archives: all
  identical (stdout, rc, every chunk file).
- dumps: the parity fakes at 14 sizes of 20-40 columns × 3 hosts × 3
  privacy levels (btop and classic), fleets with duplicate hosts, long socket
  paths and host names: identical except one case whose clock second ticked
  between the two runs (classic 20x30, "##:##:0" / "##:##:1"); process-box
  headers at 20-40 columns against a scratch vitals-zig daemon: identical; a
  900-column "cannot connect" status for a 600-byte path is cut exactly as
  Zig's (the old build cut it at 160 bytes).

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## vitals-py caught up to main (branch python-catchup, 7 December 2026, Python only)

vitals-py was brought up to main fdc513f, and then to bbb632a once
zig-fixes2 was merged during the work. The new parts are:

- zig-fixes: daemon idle timeout and eviction, 1 MiB requests, 8 MiB
  back-pressure, the CLI and fs label rules, and the TUI fixes;
- the process and sensor collectors, `p`/`n` requests, and the process and
  sensors boxes;
- mouse, touch and scrolling, including the scrolling fleet;
- the zig-fixes2 list: the status cut with "…", fleet duplicates, no
  requests outside btop, the header below 35 columns, and the xz checks.

Details are in `testlangs/python/docs/COMPARISON.md`. The harness ran as
`parity/run.sh --quick vitals-zig vitals-py-new`. `vitals-py-new` is a
wrapper that runs the `python-catchup` worktree, and the reference is the
installed vitals-zig built from main bbb632a.

mac:

```
check                          | vitals-zig       | vitals-py-new   
-------------------------------+------------------+-----------------
cli                            | identical        | identical       
flags                          | identical        | identical       
flags-notty                    | identical        | identical       
flags-daemon-interval0         | identical        | identical       
dump-fake-btop                 | identical        | identical       
dump-fake-classic              | identical        | identical       
dump-fake-jobs                 | identical        | identical       
dump-fake-fleet                | identical        | identical       
daemon-start                   | ok               | ok              
daemon-info-keys               | identical        | identical       
daemon-series                  | identical        | identical       
daemon-live                    | ok               | ok              
dump-real-daemon-vitals-zig    | identical        | identical       
dump-real-daemon-vitals-py-new | identical        | identical       
hostile-daemon                 | ok               | ok              
hostile-client                 | ok               | ok              
hostile-client-answers         | -                | identical       
stall-recover                  | ok               | ok              
nodaemon-dump                  | identical        | identical       
nodaemon-pty                   | ok               | ok              
keys: shift-right              | ok               | ok              
keys: F1                       | ok               | ok              
keys: F2                       | ok               | ok              
```

lin-big-omarchy (gpu-box):

```
check                          | vitals-zig       | vitals-py-new   
-------------------------------+------------------+-----------------
cli                            | identical        | identical       
flags                          | identical        | identical       
flags-notty                    | identical        | identical       
flags-daemon-interval0         | identical        | identical       
dump-fake-btop                 | identical        | identical       
dump-fake-classic              | identical        | identical       
dump-fake-jobs                 | identical        | identical       
dump-fake-fleet                | identical        | identical       
daemon-start                   | ok               | ok              
daemon-info-keys               | identical        | identical       
daemon-series                  | identical        | identical       
daemon-live                    | ok               | ok              
dump-real-daemon-vitals-zig    | identical        | identical       
dump-real-daemon-vitals-py-new | identical        | identical       
hostile-daemon                 | ok               | ok              
hostile-client                 | ok               | ok              
hostile-client-answers         | -                | identical       
stall-recover                  | ok               | ok              
nodaemon-dump                  | identical        | identical       
nodaemon-pty                   | ok               | ok              
keys: shift-right              | ok               | ok              
keys: F1                       | ok               | ok              
keys: F2                       | ok               | ok              
```

An earlier Mac run showed `hostile-client-answers differs 1/41`
(`pipelined-1.5MiB`: "timed out"). The Python daemon needed 4.2 s to read a
pipelined burst of 39,321 queries, close to the probe's 5 s socket timeout.
main's vitals-py takes as long (4.0 s), so this was not a regression.
`add_raw_slots` now visits only the live slots inside the query's buckets,
and the burst takes 1.2 s (Zig: 0.1 s).

A `--dump` sweep ran against fake daemons that also answer `p`/`n`
(`gpu-box`, `mac`, `nas`, and an old daemon without them). It covered 1,520
cases:

- 20 sizes from 200x55 to 20x2;
- 25 key sets: sort keys, `o`, arrows, PgDn, End, Home+shift-down, wheel
  steps, clicks, `b`, `p`, `f`, `j`, F2, shift-right, ←, `s`;
- `--scroll` 1/5/40, privacy 1 and 2, classic, and `--no-mouse` with
  `mouse = false`;
- a 30-host fleet with a duplicate host, scrolled 0/1/3/100 and with a
  wheel step.

Result: identical in 1,520 of 1,520 cases on the Mac and on gpu-box. Two
problems turned up on the way:

- **The fleet frame.** After `f` from a narrow host view, Python drew bare
  fleet cards; Zig's fleet has its own frame function. 4 cases, now fixed.
- **Duplicate hosts.** Before zig-fixes2, both implementations' handling of
  duplicate hosts depended on arrival order (18 cases, neither side wrong).

A pty check ran both TUIs on a real terminal: `q`, ^Z then `fg`, SIGTERM,
^C, `--no-mouse` and `mouse = false`. Mouse reporting was on exactly when
wanted and off at every exit, and the termios state was restored, for
vitals-py and vitals-zig alike.

Daemon CPU (share of one core) and RSS by phase, 40 s each. "panels" is a
subscribed client plus `p` every 2 s and `n` every 5 s, as the TUI with
both boxes sends:

| host (processes) | impl | idle | subscribed | panels | RSS (panels) |
|---|---|---|---|---|---|
| gpu-box (2,167) | vitals-zig | 0.23% | 0.23% | 1.23% | 17.7M |
| gpu-box (2,167) | vitals-py | 0.28% | 0.28% | 2.00% | 32.2M |
| gpu-box (3,657) | vitals-zig | 0.25% | 0.23% | 2.29% | 29.5M |
| gpu-box (3,657) | vitals-py | 0.33% | 0.35% | 3.24% | 34.6M |
| gpu-box (3,657) | vitals-py from main | 0.33% | 0.23% | 0.30% (no `p`/`n`) | 32.7M |
| mac (~900) | vitals-zig | 0.18% | 0.14% | 0.29% | 14.2M |
| mac (~900) | vitals-py | 0.10% | 0.24% | 1.14% | 27.5M |

The gpu-box process counts include 1,600 `sleep` processes started for the
run. At gpu-box's usual 566 processes (an earlier run, before the last two
optimisations), the panels phase was 0.70% for vitals-py and 0.52% for
vitals-zig, and idle was 0.23% for both. Idle stays under 0.5% everywhere.
With the boxes open, neither implementation stays under 0.5% on gpu-box. One `/proc` scan of about 2,200 processes takes the Python collector
18.7 ms of CPU (median; 17.4 ms best), against about 3.4 µs per process of
kernel time to generate `/proc/PID/stat` in any language. The Mac numbers
were taken while other agents' jobs kept the load average near 7. The
best-case Mac scan is 2.2 ms, of which 1.6 ms is the `proc_pid_rusage`
calls through ctypes.

Hot-path changes:

- the energy split reuses each process's tick delta;
- macOS command lines are copied with `string_at` (not the 256 KiB buffer);
- the macOS scan unpacks 8 rusage fields instead of 41;
- queries walk only the live slots in range.

A garbage-collection check found the collector off made no difference
(18.7 vs 19.4 ms).

Zig bug found: the fleet's top-process name was cut to 32 code points and
then copied into a 32-byte buffer. A daemon sending 40 × "é" crashed the
fleet with "index out of bounds: index 64, len 32", reproduced against the
fdc513f build. zig-fixes2 fixed the same bug independently (RC1).

## C copies zig-fixes2

vitals-c (branch c-fixes2) copies rules 1–8 of "Fixes on branch
zig-fixes2" (rule 8 held already: CSV columns double). `src/xz.c` now
verifies the xz container as Zig's `xzText` does (it had copied std's
skipped checks and the quiet end inside a check field on purpose), with its
own CRC64 and SHA-256. Rule 1 fixed a real overrun: 32 characters of a
multibyte top-process name were copied into the 33-byte `top_name`. The
status line kept nothing at 128+ bytes; the fleet footer copied at most 255
bytes of it; the privacy-2 sensor label cut the group name at 23 bytes. The
Zig regression tests are ported (`tests/test_import.c`, `tests/test_tui.c`);
the xz one fails against the old decoder.

| check (Mac unless named) | result |
|---|---|
| unit tests, ASan + UBSan | Mac 128, lin-big-omarchy 127: all pass; `make check` clean (gcc -Werror on Linux) |
| `parity/run.sh --quick vitals-zig vitals-c` | identical / ok in every row; `flags` identical (`host-unknown`) |
| `--dump` with long socket paths (10–600 characters), btop/classic/jobs, 80x24 to 900x20 | 60/60 byte-identical |
| process header lines vs vitals-zig, widths 22–60 × 5 modes | 95/95 identical |
| import vs vitals-zig: `testlangs/cpp/tests/compare-import.py` (200 Mac + 100 lin-big-omarchy cases), every prefix and byte flip of the five Zig test archives (1,129 cases) | identical |
| libFuzzer xz decode (ASan + UBSan, lin-big-omarchy, 4 × 600 s); xz differential against Zig main's `xzText` (seeds, corpus, every prefix and 3 bit flips per byte) | 10.2 M runs, no reports; 34,910/34,910 identical |

Not identical: `--dump` against the long-running Zig daemons differs in a
few history graph cells (and per-core values next to them) on both hosts.
The installed (pre-round) vitals-c gives the same output as the new one, so
this is older than this round; the harness's fresh daemons match. Masked,
117 of 170 host views and 12 of 18 duplicate-host fleet views are identical,
the rest differ only there.

## TypeScript copies zig-fixes2

vitals-ts (branch ts-fixes2) copies rules 1–8 of "Fixes on branch
zig-fixes2" (rule 8 held already: CSV columns grow by `push`). It no longer
reproduces RC2: the status line keeps 512 bytes and cuts a longer message
on a character boundary with "…" (`sys.fmtCut`), as do "REQUESTER LEASE"
and "GROUP N". `src/xz.ts` now verifies the xz container as Zig's `xzText`
does (block header CRC32, reserved bits and sizes; CRC32/CRC64/SHA-256
block checks; index count, sizes, padding and CRC32; footer), reads only
the first stream (it decoded concatenated streams before), names errors
after the stream header `ReadFailed`, and follows Zig's LZMA2 decoder
where damaged input could decode differently (window since the last
dictionary reset, range-coder normalization after each bit, exact packed
chunk sizes, a first LZMA chunk without properties). The Zig regression
tests are ported (`testlangs/ts/test/fixes2.test.ts`). The daemon memory fix of
ebd280f is unchanged.

| check (Mac unless named) | result |
|---|---|
| `bun test`, typecheck | 61 pass on the Mac and lin-big-omarchy (compiled binary, `BUN_BE_BUN=1`) |
| `parity/run.sh --quick vitals-zig vitals-ts` | identical / ok in every row; `flags` identical (`host-unknown`). lin-big-omarchy: the same but `cli` 1/26 (`summary-abs-json` one second later: timing) |
| `--dump` vs vitals-zig: 14 narrow sizes (20–40 columns) × btop/classic × 3 hosts × privacy 0–2, duplicate-host fleets, long socket paths and host names up to 1000 columns | Mac 276/276 identical; lin-big-omarchy 275, the other a clock cut at 20 columns |
| the ts-catchup panel sweep (1218 cases) vs vitals-zig | 1218/1218 identical (the ts-catchup build differed in 46, all the header below 35 columns) |
| import vs vitals-zig: every prefix and bit flip of six archives (4,070 files), `testlangs/cpp/tests/compare-import.py` (200 Mac + 100 lin-big-omarchy cases) | identical |

## Real-history graph difference (branch graph-diff)

The history-cell and per-core differences between vitals-c and vitals-zig
against the long-running daemons (above) came from **different daemons'
data, not from rendering**. Neither implementation is wrong, and nothing
changes in `src/` or `c/`.

- Host views: vitals-zig read the Zig daemon and vitals-c read the C
  daemon. Without `--socket`/`--host`, each binary reads its own state
  directory (`~/.local/state/vitals/sock` vs `~/.local/state/vitals-c/sock`).
  The two daemons sample the same machine independently. Their raw
  histories match bucket for bucket in time (no lag in any series), but the
  values differ by sampling noise: mean |Δ| of `cpu` 0.8–1.1 (scale 10) for
  the C, Rust, Odin and C++ daemons against Zig. The C daemon also had a
  2-sample gap from its restart at install time. Any of these shows up as a
  different braille cell or per-core percentage.
- Fleet views: the local card comes from each binary's own default socket
  even when the configured remote hosts are the same, so the Mac card
  differed for the same reason. With `--socket` set to one daemon, fleet
  output is identical, including duplicate hosts.

Verification. Each test ran both binaries at the same moment (installed
binaries):

| test | result |
|---|---|
| one recorded session (proxy) replayed to both, 160x50 | byte-identical |
| Mac, `--socket` Zig daemon: 7 sizes × btop/classic × zoom 0–4 | 70/70 identical |
| lin-big-omarchy, `--host …:7777`: same 70 views | 68/70; the 2 started on either side of a 1 s sample boundary |
| zig TUI on the C daemon vs c TUI on the C daemon (Mac 120x40, lin 160x50) | identical; zig TUI on the Zig daemon vs on the C daemon differs (6–22 lines), as it does against the Rust daemon (4–34) |
| fleet, 3 hosts with a duplicate, `--socket` pinned, 120x40 | 3/3 identical (without `--socket`: the Mac card differs) |

New fake-daemon coverage: `record.py --history STEP:NB,...` records real
query results (gaps, multi-sample and partial buckets, min ≠ max, raw/1m/15m
tiers), stored zlib+base64 in the fixture. `fakedaemon.py` serves them,
aligned to the end of any query with a recorded step, and falls back to the
synthetic shape for other steps. New fixtures `mac-hist` (Mac, 10 cores, 2 s)
and `lin-hist` (lin-big-omarchy, 12 cores + RTX 3090, 1 s) carry 21 recorded
steps: the prefill ring and the zoom 1–4 steps for btop 120/80 and classic
200/120/80 columns. The new group `dump-hist` (`dump-real-history`) renders
both hosts in btop and classic at every size, zoom 1–4, and the fleet (Mac
local + Linux remote): 100 cases. For vitals-zig, -c, -rs, -odin, -cpp, -nim,
-swift, -go and -objc, all 100 are identical.

To compare against live daemons, give both binaries the same `--socket` or
`--host`, run them at the same moment, and use `--socket` in fleet views too.

## Process panel cost (branch zig-procs-cost)

Zig only. Daemon CPU (% of one core) over 120 s per row, old (main
dafae91) and new daemons side by side with temp data dirs, each with a
btop TUI in a 200x60 tmux pane showing the process box, sorted by the key.
`procs` is the host's process count during the row. gpu-box had 1,500 to
1,700 idle children of a test program added to reach about 2,200, and was
running other agents' jobs (the rows drift with that load; compare old and
new within a row).

| host | row | procs | old | new |
|---|---|---|---|---|
| gpu-box, round 1 (native builds) | idle | 2188 | 0.200 | 0.192 |
| | sort cpu | 2229 | 0.942 | 0.925 |
| | sort mem | 2225 | 1.092 | 1.025 |
| | sort disk | 2298 | 1.217 | 1.150 |
| | sort energy | 2989 | 1.425 | 1.375 |
| gpu-box, round 2 (release builds) | idle | 2279 | 0.250 | 0.250 |
| | sort cpu | 2108 | 1.392 | 1.292 |
| | sort mem | 2113 | 1.333 | 1.250 |
| | sort disk | 2110 | 1.250 | 1.150 |
| | sort energy | 2161 | 1.158 | 1.108 |
| nas | idle | 415 | 0.092 | 0.083 |
| | sort cpu | 421 | 0.283 | 0.275 |
| | sort mem | 415 | 0.308 | 0.300 |
| | sort disk | 412 | 0.292 | 0.267 |
| | sort energy | 413 | 0.267 | 0.250 |
| mac (scanner unchanged) | idle | 886 | 0.267 | 0.258 |
| | sort cpu | 891 | 0.900 | 0.883 |
| | sort mem | 890 | 0.892 | 0.883 |
| | sort disk | 892 | 0.875 | 0.917 |
| | sort net | 895 | 0.925 | 0.942 |

The mac net row leaves out nettop's own CPU (15 to 17 ms per run, every
5 s). The 0.6% target at 2,200 processes on gpu-box was not reached: the
kernel's generation of `/proc/<pid>/stat` for every process every 2 s is
about 0.4 to 0.5% on its own (see testlangs/zig/docs/DEV-NOTES.md, "Process panel
cost"). Identity: old and new scanners over the same mutating fake
`/proc` (700 processes, 12 scans, exits, pid reuse, unreadable io, every
key, 5 seeds) gave byte-identical `P` payloads.

What the other ports should copy (they mirror this scanner): one `pread`
for `/proc/<pid>/{stat,io,status}` and sysfs attributes instead of reading
to end of file; keep `/proc/<pid>/io` open for processes seen before that
used CPU, falling back to a fresh open when a kept fd fails; parse `stat`
fields by hand; carry per-process tick deltas from the scan into the
energy split instead of looking both maps up again.

## Go port and catch-up to main

vitals-go (branch go-port, Go only) now follows Zig main at 919da61:
the zig-fixes and zig-fixes2 behaviours, the process and sensors
collectors with the daemon's `p`/`n` requests and `proc_args`, the TUI's
process and sensors boxes, mouse and touch, narrow paged host views and the
scrolling fleet. Installed as `vitals-go` on the Mac (LaunchAgent, port 7782)
and on lin-big-omarchy and lin-omarchy (systemd user units, `Nice=5`,
`CPUWeight=20`), with its own config and `~/.local/state/vitals-go`.

`parity/parity.py vitals-zig vitals-go` (full run, Mac, reference =
installed vitals-zig from main):

```
check                          | vitals-zig       | vitals-go
-------------------------------+------------------+-----------------
cli                            | identical        | identical
flags                          | identical        | differs 3/29
flags-notty                    | identical        | identical
flags-daemon-interval0         | identical        | identical
dump-fake-btop                 | identical        | identical
dump-fake-classic              | identical        | identical
dump-fake-jobs                 | identical        | identical
dump-fake-fleet                | identical        | identical
daemon-start                   | ok               | ok
daemon-info-keys               | identical        | identical
daemon-series                  | identical        | identical
daemon-live                    | ok               | ok
dump-real-daemon-vitals-zig    | identical        | identical
dump-real-daemon-vitals-go     | identical        | identical
hostile-daemon                 | ok               | ok
hostile-client                 | ok               | ok
hostile-client-answers         | -                | identical
stall-recover                  | ok               | ok
nodaemon-dump                  | identical        | identical
nodaemon-pty                   | ok               | ok
keys: shift-right              | ok               | ok
keys: F1                       | ok               | ok
keys: F2                       | ok               | ok
```

`flags` 3/29: `--help` and the two usage texts list `--listen` (Go and C
accept it; deliberate). The run first showed 4/29: a missing `--config`
file printed `FileNotFound` where Zig prints `NotFound`; fixed.

| check | result |
|---|---|
| `--dump` vs vitals-zig, fake and real daemons, styles, privacy, `--scroll`, `--keys` with mouse reports | 522/522 byte-identical; long-socket-path dumps identical |
| process box header lines, 14 narrow sizes × 3 privacy levels | 42/42 the same |
| `import-host-telemetry` vs vitals-zig (40 cases, 26 of them corrupt) | 40/40 identical |
| xz prefixes and bit flips of the test archives (about 4,100) | identical after the change below |
| daemon `info`, `n` labels, `P` answers vs vitals-zig on both Linux hosts | identical |
| pty mouse and signal tests | pass on Linux; macOS fails only the SIGSEGV case |
| `go test ./...` and `go test -race ./...` | pass on the Mac and lin-omarchy |

Zig finding: Zig's LZMA decoder does not require the range coder to end
with `code == 0` at the end of an LZMA2 chunk. liblzma, `xz` and Python
reject these streams; Zig accepts them. Go had followed liblzma, which made
31 of about 4,100 corrupted archives differ; Go now matches Zig.

Go gap: on macOS a SIGSEGV sent with `kill` arrives with `si_code` 2, so
the Go runtime treats it as a real fault and the TUI cannot restore the
terminal; on Linux it does, as Zig does.

Daemon cost, 120 s, no client (Go just restarted, Zig up 2 h 17 min):

| host | CPU Go / Zig | RSS Go / Zig |
|---|---|---|
| Mac (M1 Pro) | 0.23% / 0.18% | 18.6 / 22.4 MiB |
| lin-big-omarchy | 0.28% / 0.62% | 23.9 / 18.4 MiB |
| lin-omarchy | 0.13% / 0.09% | 13.2 / 6.5 MiB |

With a client showing the process and sensors boxes on the Mac: Go 0.78%,
Zig 0.72%. Binary 4.6 MB (Mac) and 5.4 MB (Linux, cgo for NVML) against
Zig's 1.4 and 1.8 MB; 27,109 lines (cloc, incl. tests) against Zig's 20,487;
clean release build 4.0 s against 73.8 s for Zig with empty caches.

## Fixes on branch zig-fixes3 (7 December 2026, Zig only)

**Adaptive process scan interval.** While a client wants process data the
daemon scans every 2 s on hosts with up to about 1,000 processes and every
4 s above. Rules for the other ports:

- Constants (testlangs/zig/src/procs.zig): `period_small` 2 s, `period_large` 4 s,
  `large_above` 1,100, `small_below` 900. After every scan, from the
  count it saw (processes listed plus unreadable ones, the header's
  `procs`): at 2 s, switch to 4 s when count > 1,100; at 4 s, switch to
  2 s when count < 900; otherwise keep the period. It starts at 2 s and
  is kept across the 10 s idle reset (it follows the host, not the client).
- A scan is due when `now - last_scan >= period` (the 1 s tick loop allows
  100 ms early). A scan without rates (`window=0`: the first after a pause)
  is followed by one at 2 s whatever the period, so opening the box shows
  rates as soon as before.
- Rates (CPU %, disk B/s, macOS watts) are deltas over the actual time
  between the two scans (already the case everywhere). The Linux energy
  estimate now splits the **mean** CPU package power of the samples taken
  since the previous scan (`PowerMean`: add each tick's `p.pkg` or
  `p.apu.cpu` while the window is open, take the mean at the scan, clear
  it on reset; the current sample when none was added), not the last
  sample's.
- Protocol: the `P` header gains `interval=<seconds>` (2 or 4) after
  `window=`; docs/PROTOCOL.md. Clients ask every `max(sample interval, 2,
  interval)` seconds (1 s while `window=0`, as before); a missing key
  (older daemon) means 2.
- TUI: nothing new is drawn. The standalone TUI (no daemon) still scans
  at every sample while the period is 2 s, and at the 4 s period (re-sorting
  the last scan when the key or scroll changes) above the threshold.

Tests: `nextPeriod` and `PowerMean` units; a fake `/proc` of 1,150
processes: 4 s after the first scan, the second scan still due at 2 s
(window=0), then 4 s; 50% CPU, 2048 B/s and 6 W for a process that ran
200 ticks and read 8192 bytes over 4 s with 12 W split half and half; down
to 950 stays at 4 s, 850 goes to 2 s, back up to 1,050 stays at 2 s;
`interval=4` in the answer and in the parsed header.

Daemon CPU (% of one core), 120 s per row, old (main 9f2062f) and new
release builds side by side with temp data dirs, each with a btop TUI in a
200x60 tmux pane showing the process box sorted by cpu (`idle`: no
client). gpu-box was running other agents' jobs; idle children of a test
program raised its count where noted.

| host | row | procs | old | new |
|---|---|---|---|---|
| gpu-box, +1,650 children | idle | 2293-2426 | 0.233 | 0.242 |
| | sort cpu | 2478-2249 | 1.317 | 0.858 |
| | sort cpu | 2249-2232 | 1.333 | 0.817 |
| gpu-box, +1,500 children | sort cpu | 2280-2922 | 1.183 | 0.708 |
| | sort cpu | 2922-4179 | 1.317 | 0.817 |
| gpu-box, no children | idle | 2686-3029 | 0.233 | 0.242 |
| | sort cpu | 532-579 | 0.400 | 0.400 |
| | sort cpu | 579-627 | 0.492 | 0.483 |
| nas (lin-omarchy) | sort cpu | 418-419 | 0.250 | 0.258 |
| | sort cpu | 419-423 | 0.267 | 0.258 |
| mac (2 s samples) | sort cpu | 904-895 | 0.408 | 0.425 |
| | sort cpu | 895-915 | 0.492 | 0.467 |

At about 2,300 processes the panel's cost above idle fell from about
1.09% to 0.60% of a core (45%); the remainder includes serving the TUI's
live frames every second. Small hosts are unchanged within noise.

**LZMA range-coder end check.** std's LZMA decoder accepted an LZMA2 chunk
whose range coder did not end with `code == 0` (damage in a chunk's last
bytes that decodes to the same bytes, so the block check matches too);
liblzma, xz and Python reject it. testlangs/zig/src/import.zig now decodes LZMA2 itself
on std's LZMA decoder and, at the end of every LZMA chunk (after the
chunk's uncompressed size is reached and its packed size checked), rejects
a non-zero code: the import prints `PATH: ReadFailed` and skips the file.
Rule for the ports: after each LZMA (not uncompressed) chunk, with the
range decoder normalized as after every bit, `code != 0` is corrupt
input, as liblzma's `rc_is_finished`. Go's testlangs/go/internal/xz/lzma2.go had
this check and removed it to match Zig; it should put it back. Fixture
(import.zig test): python `lzma.compress` of a 60-byte table (one LZMA
chunk, data at bytes 30..85) with byte 84 flipped 0x00 -> 0x01: std
decodes the original text, Python rejects it, xzText returns ReadFailed;
all 440 single-bit flips of the chunk data are rejected, as by Python (std
accepted 20 of them with the right text).

## Python copies zig-fixes3

vitals-py (branch python-fixes3) copies "Fixes on branch zig-fixes3".
`procs.py`: `next_period` (2 s / 4 s, up above 1,100, down below 900,
from the last scan's `procs`), `PowerMean`, `Scanner.period_ns` (kept
across `reset`, which now also clears `window_s`), `period_now`/`due`,
`interval=` in the header and `Header.interval`; `Scanner(root)` takes a
fake proc root for the tests. `daemon.py`: the tick scans when `due`
(100 ms early allowed) and splits the mean package power of the ticks
since the last scan; a request scans when `due` with no slack. The TUI
asks every `max(sample interval, 2, interval)` s (1 s while `window=0`);
the standalone TUI scans every refresh at 2 s and at the period above the
threshold, re-sorting the last scan when the key or scroll changes. The
LZMA end check needs no change: `xz_text` uses Python's `lzma` (liblzma),
which already rejects the fixture and all 440 bit flips. Tests:
`testlangs/python/tests/test_procs.py` (the Zig units, the 1,150-process fake
`/proc`, the request rate, the bit-flip set).

| check (Mac unless named) | result |
|---|---|
| `python3 -X dev -W error -m unittest discover`, `mypy --strict` | 58 pass on the Mac (fake `/proc` skipped), lin-big-omarchy and lin-omarchy; mypy clean |
| `parity/run.sh --quick vitals-zig vitals-py` | identical / ok in every row |
| `P` vs vitals-zig on lin-big-omarchy (2,226 processes: 1,650 idle children added) | both `interval=4`, `window=4.00` after the first follow-up, the same 11 columns |
| import vs vitals-zig: the fixture and its 440 bit flips (442 files), `testlangs/cpp/tests/compare-import.py` (40 cases) | identical (441 `ReadFailed`); 40/40 identical |

Daemon CPU (% of one core) on lin-big-omarchy, 120 s, main and this
branch side by side with temp data dirs, each with its own TUI in a
200x60 tmux pane showing the process box sorted by cpu, 1,650 idle
children added (other agents' jobs raised the count further):

| procs | main | python-fixes3 |
|---|---|---|
| 2377-2698 | 2.008 | 1.217 (-39%) |
| 2621-3693 | 2.733 | 1.633 (-40%) |

Installed with `testlangs/python/install.sh` on the Mac, lin-big-omarchy and
lin-omarchy and the service restarted; the installed daemons answer
`interval=2` (Mac, 935 processes; lin-omarchy, 419) and `interval=4`
(lin-big-omarchy).

## TypeScript copies zig-fixes3

vitals-ts (branch ts-fixes3) copies "Fixes on branch zig-fixes3".
`src/procs.ts`: `nextPeriod` (2 s / 4 s, up above 1,100, down below
900, from the last scan's `procs`), `PowerMean`, `Scanner.periodNs`
(kept across `reset`, which now also clears `windowS`), `periodNow`/`due`,
`interval=` in the header and `Header.interval`; `new Scanner(root)`
takes a fake proc root for the tests. `src/daemon.ts`: the tick scans when
`due` (100 ms early allowed) and splits the mean package power of the
ticks since the last scan; a request scans when `due` with no slack.
`src/panels.ts`: the TUI asks every `max(sample interval, 2, interval)` s
(1 s while `window=0`); the standalone TUI scans every refresh at 2 s and
at the period above the threshold, re-sorting the last scan when the key
or scroll changes. `src/xz.ts`: after each LZMA chunk's size checks,
`rc.code !== 0` is `ReadFailed` (liblzma's `rc_is_finished`); without it
the new test sees the byte-84 fixture and other flips decode. Tests:
`testlangs/ts/test/fixes3.test.ts` (the Zig units, the 1,150-process fake `/proc`,
the request rate, the 440 bit flips).

| check (Mac unless named) | result |
|---|---|
| `bun test`, typecheck | 65 pass + 1 skip (fake `/proc`) on the Mac; 66 pass on lin-big-omarchy and lin-omarchy (compiled binary, `BUN_BE_BUN=1`); tsc clean |
| `parity/run.sh --quick vitals-zig vitals-ts` | identical / ok in every row |
| `P` vs vitals-zig on lin-big-omarchy (4,378-4,833 processes: 1,650 idle children plus other agents' jobs) | both `interval=4`, `window` about 4.00, the same 11 columns |
| import vs vitals-zig: the fixture and its 440 bit flips (442 files), `testlangs/cpp/tests/compare-import.py` (40 cases) | identical (441 `ReadFailed`); 40/40 identical |

Daemon CPU (% of one core) on lin-big-omarchy, 120 s, main and this
branch (compiled binaries, `BUN_JSC_numberOfGCMarkers=1`) side by side
with temp data dirs, each with its own TUI in a 200x60 tmux pane showing
the process box sorted by cpu, 1,650 idle children added:

| procs | main | ts-fixes3 |
|---|---|---|
| 4291-4445 | 3.108 | 1.908 (-39%) |
| 4523-3390 | 2.492 | 1.567 (-37%) |

Installed per testlangs/ts/README.md on the Mac (bundle), lin-big-omarchy and
lin-omarchy (compiled binary) and the service restarted; the installed
daemons answer `interval=2` (Mac, 927 processes; lin-omarchy, 459) and
`interval=4` (lin-big-omarchy, 2,221).

## Go copies zig-fixes3 (branch go-fixes3, 7 December 2026, Go only)

Both rules of "Fixes on branch zig-fixes3", in vitals-go:

- Scan period: `procs.NextPeriod` (2 s / 4 s, above 1,100 / below 900 from
  the last scan's listed + unreadable count) and `procs.PowerMean`;
  `ProcScanner` keeps `PeriodNs` across `Reset` (which now also clears the
  window), `PeriodNow` (2 s after a scan without rates) and `Due(now,
  slack)`. The daemon tick scans when `Due(now, 100 ms)` and splits the
  mean package power of the ticks since the last scan; a request scans when
  `Due(now, 0)`. The P header has `interval=`; the TUI asks every
  `max(sample interval, 2, interval)` s (1 s while `window=0`); the
  standalone TUI scans at the period above the threshold and re-sorts the
  last scan when the key or scroll changes. The Linux scanner takes a proc
  root (tests).
- LZMA: `internal/xz/lzma2.go` again rejects a chunk whose range coder does
  not end at `code == 0` (after the packed-size check), as liblzma and now
  Zig; docs/COMPARISON.md updated.

Tests: `TestScanPeriod` (NextPeriod, PowerMean), `interval=4` in the P round
trip, `TestProcScanPeriodFakeRoot` (Zig's 1,150-process fake /proc: 2 s
after the first scan, then 4 s, 50% CPU / 2048 B/s / 6 W over 4 s, 950
stays 4 s, 850 goes 2 s, 1,050 stays 2 s, reset), `TestLZMAEndCode` (the
fixture with byte 84 flipped and all 440 bit flips rejected; it fails
without the check). `go test ./...` passes on mac and lin-big-omarchy
(cross-compiled test binaries).

Verification (release builds against the installed vitals-zig c08c61d):

- P answers on lin-big-omarchy with 1,600 idle children (about 2,150-3,800
  processes): the new Go daemon and vitals-zig both say `interval=4`, 11
  columns per row; the first answer `window=0`, the next scan 2 s later.
- import: the fixture and its 440 bit flips identical to vitals-zig (440
  `ReadFailed`) on mac and lin-big-omarchy; `compare-import.py` 120 corpora
  on each: all identical.
- `parity/run.sh --quick vitals-zig vitals-go`: identical/ok except
  `flags` 3/29 (the deliberate `--listen` usage line) on both, and on
  lin-big-omarchy `hostile-client-answers` 1/41 (`k-empty`: Zig answers
  a job, Go `NoJob`), which the installed pre-change vitals-go shows too.
- Daemon CPU on lin-big-omarchy, old (installed 3171ede) and new side by
  side, scratch data dirs, each with its own btop TUI in a 200x60 tmux
  pane, 1,650 idle children, 120 s: 2,221-2,241 processes, old 1.450%, new
  0.867% of a core (40% lower).

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## Swift copies zig-fixes3 (branch swift-fixes3, 7 December 2026, Swift only)

Both rules of "Fixes on branch zig-fixes3", in vitals-swift:

- Scan period: `nextProcPeriod` (2 s / 4 s, above 1,100 / below 900 from
  the last scan's listed + unreadable count) and `PowerMean` (Procs.swift);
  `ProcScanner.periodNs` survives `reset()` (which now also clears the
  window), `periodNow` (2 s after a scan without rates), `due(now, slack)`.
  The daemon tick scans when `due(now, 100 ms)` with the mean package power
  of the ticks since the last scan; a request scans when `due(now, 0)`. The
  P header has `interval=` (parsed into `ProcHeader.interval`); the TUI asks
  every `max(sample interval, 2, interval)` s (1 s while `window=0`); the
  standalone TUI keeps a `PowerMean` in `LocalSampler`, scans at the period
  above the threshold and re-sorts the last scan when the key or scroll
  changes. `ProcScanner(root:)` takes a proc root (tests).
- LZMA: XZ.swift rejects an LZMA chunk whose range coder does not end at
  `code == 0`, after the packed-size check (`ReadFailed`).

Tests: `Tests/VitalsTests/Fixes3Tests.swift`, Zig's ported: nextPeriod and
PowerMean, `interval=` parsed (0 when absent), the LZMA fixture (byte 84 and
all 440 bit flips rejected), and on Linux the 1,150-process fake /proc
(switching, hysteresis, 50% / 2048 B/s / 6 W over 4 s, reset). `swift
test`: 61 tests on mac (Swift 6.4), 62 on lin-big-omarchy (6.2.1).

Verification (release builds; Linux `--static-swift-stdlib`; against the
installed vitals-zig c08c61d):

- P answers on lin-big-omarchy with 1,600 idle children (about 2,180
  processes): new Swift daemon and vitals-zig both `interval=4`, 11 columns;
  after the children exit both go back to `interval=2`.
- import: fixture + 440 bit flips identical to vitals-zig (440 `ReadFailed`)
  on mac and lin-big-omarchy; `compare-import.py` 120 corpora on each: all
  identical.
- `parity/run.sh --quick vitals-zig vitals-swift`: every row identical/ok on
  mac and lin-big-omarchy.
- Daemon CPU on lin-big-omarchy, old (installed) and new side by side, own
  btop TUIs in 200x60 tmux panes, 1,650 idle children, 120 s: 2,498-2,966
  processes, old 1.542%, new 0.925% of a core (40% lower).

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## Nim copies zig-fixes3 (branch nim-fixes3, 7 December 2026, Nim only)

Both rules of "Fixes on branch zig-fixes3", in vitals-nim:

- Scan period: `nextPeriod` (2 s / 4 s, above 1,100 / below 900 from the
  last scan's listed + unreadable count) and `PowerMean` in src/procs.nim;
  `Scanner.periodNs` survives `reset` (which now also clears the window),
  `periodNow` (2 s after a scan without rates), `due(now, slack)`. The
  daemon tick scans when `due(now, 100 ms)` with the mean package power of
  the ticks since the last scan; a request scans when `due(now, 0)`. The P
  header has `interval=` (parsed into `Header.interval`); the TUI asks every
  `max(sample interval, 2, interval)` s (1 s while `window=0`); the
  standalone TUI (tuilocal.nim) keeps a `PowerMean`, scans at the period
  above the threshold and re-sorts the last scan when the key or scroll
  changes. `newScanner(root)` takes a proc root (tests).
- LZMA: src/xz.nim rejects an LZMA chunk whose range coder does not end at
  `code == 0`, after the packed-size check (`ReadFailed`).

Tests: tests/test_panels.nim (nextPeriod and PowerMean, `interval=4` in the
P round trip, and on Linux the 1,150-process fake /proc: switching,
hysteresis, 50% / 2048 B/s / 6 W over 4 s, reset) and tests/test_import.nim
(the LZMA fixture: byte 84 and all 440 bit flips rejected). `./build.sh
test` passes on mac and lin-big-omarchy.

Verification (release builds against the installed vitals-zig c08c61d):

- P answers on lin-big-omarchy with 1,600 idle children (about 3,500
  processes, other jobs running): new Nim daemon and vitals-zig both
  `interval=4`, 11 columns.
- import: fixture + 440 bit flips identical to vitals-zig (440 `ReadFailed`)
  on mac and lin-big-omarchy; `compare-import.py` 120 corpora on each: all
  identical.
- `parity/run.sh --quick vitals-zig vitals-nim`: every row identical/ok on
  mac and lin-big-omarchy.
- Daemon CPU on lin-big-omarchy, old (installed) and new side by side, own
  btop TUIs in 200x60 tmux panes, 1,650 idle children, 120 s: 4,154-4,181
  processes, old 1.633%, new 0.992% of a core (39% lower).

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## Objective-C copies zig-fixes3 (branch objc-fixes3, 7 December 2026, Objective-C only)

Both rules of "Fixes on branch zig-fixes3", in vitals-objc:

- Scan period: `procs_next_period` (2 s / 4 s, above 1,100 / below 900 from
  the last scan's listed + unreadable count) and `power_mean_t`
  (VTProcs.h/.m); the scanner's period survives `pscanner_reset` (which now
  also clears the window), `pscanner_period_now` (2 s after a scan without
  rates), `pscanner_due(now, slack)`. The daemon tick scans when `due(now,
  100 ms)` with the mean package power of the ticks since the last scan; a
  request scans when `due(now, 0)`. The P header has `interval=` (parsed
  into `phdr_t.interval`); the TUI asks every `max(sample interval, 2,
  interval)` s (1 s while `window=0`); the standalone TUI keeps a
  `power_mean_t` in `VTLocalSource`, scans at the period above the threshold
  and re-sorts the last scan when the key or scroll changes.
  `pscanner_new_at(root)` takes a proc root (tests).
- LZMA: VTXz.m rejects an LZMA chunk whose range coder does not end at
  `code == 0`, after the packed-size check (`ReadFailed`).

Tests: tests/test_fixes3.m (nextPeriod and power mean, `interval=` parsed
and 0 when absent, the LZMA fixture with byte 84 and all 440 bit flips
rejected, and on Linux the 1,150-process fake /proc: switching, hysteresis,
50% / 2048 B/s / 6 W over 4 s, reset); `interval=4` in the P round trip.
`make test` (ASan + UBSan): 120 tests on mac, 129 on lin-big-omarchy, no
failed checks.

Verification (release builds; Linux built with the user-level GNUstep on
lin-big-omarchy, the binary copied to lin-omarchy; against the installed
vitals-zig c08c61d):

- P answers on lin-big-omarchy with 1,600 idle children (about 3,800
  processes, other jobs running): new objc daemon and vitals-zig both
  `interval=4`, 11 columns.
- import: fixture + 440 bit flips identical to vitals-zig (440 `ReadFailed`)
  on mac and lin-big-omarchy; `compare-import.py` 120 corpora on each: all
  identical.
- `parity/run.sh --quick vitals-zig vitals-objc`: every row identical/ok on
  mac and lin-big-omarchy.
- Daemon CPU on lin-big-omarchy, old (installed) and new side by side, own
  btop TUIs in 200x60 tmux panes, 1,650 idle children, 120 s: 2,264-2,265
  processes, old 1.225%, new 0.775% of a core (37% lower).

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## C copies zig-fixes3 (branch c-fixes3, 7 December 2026, C only)

The rules of "Fixes on branch zig-fixes3", in vitals-c:

| rule | change |
|---|---|
| scan period | `procs_next_period` with `PROCS_PERIOD_SMALL_NS`/`PROCS_PERIOD_LARGE_NS` 2 s/4 s, `PROCS_LARGE_ABOVE` 1,100, `PROCS_SMALL_BELOW` 900, from `len + unreadable` after every scan; the scanner's `period_ns` starts at 2 s and survives `pscanner_reset` (which now also clears the window). |
| due | `pscanner_due(now, slack)` / `pscanner_period_now` (2 s while the window is 0); the tick scans with 100 ms slack, a request with none. |
| energy | `power_mean_t`: the daemon adds `p.pkg`/`p.apu.cpu` every tick while asked, takes the mean at each scan (current sample when empty), clears it on reset and on a cold request. |
| protocol | `interval=<2\|4>` after `window=`; `phdr_t.interval` parsed; the TUI asks every `max(interval_s, 2, interval)` s (1 s while `window=0`). |
| standalone TUI | scans every refresh at 2 s; at 4 s only when due, re-sorting the last scan when the key or scroll changed. |
| LZMA end check | `src/xz.c` `lzma2_chunk`: after the size checks, `rc.code != 0` is corrupt (ReadFailed). |

Tests: the Zig tests ported (`procs_next_period`/`power_mean`, the
1,150-process fake `/proc` with `pscanner_new_at(root)`, `interval=4` in the
P round trip, the LZMA fixture and its 440 bit flips). `make test` (ASan +
UBSan): 130 passed, clean, on mac and lin-big-omarchy; `make check` (plus the
WAL fuzz pass) clean on mac.

Verification (release builds against the installed vitals-zig c08c61d):

- `P` from a scratch vitals-c daemon and the installed vitals-zig daemon on
  lin-big-omarchy (about 2,890 processes): both `interval=4`, same header
  keys and 11 columns; vitals-c answered `window=0`, then 2.09, then 4.03.
- LZMA bit-flip set (the 440 flips of the Zig fixture plus 1,152 flips of two
  300-row archives at presets 0 and 6): identical to vitals-zig, all
  `ReadFailed`, on mac and lin-big-omarchy; the old vitals-c differed on 55.
- `testlangs/cpp/tests/compare-import.py`: 150 corpora on mac and 100 on
  lin-big-omarchy, all identical.
- `parity/run.sh --quick vitals-zig <new vitals-c>`: every row identical/ok
  on mac and lin-big-omarchy.

Daemon CPU (% of one core, 120 s), old (installed, main) and new release
daemons side by side on lin-big-omarchy with temp data dirs and an empty
config, each with a btop vitals-c TUI in a 200x60 tmux pane showing the
process box sorted by cpu:

| procs | old | new |
|---|---|---|
| 3167-2510 (other agents' load) | 1.275 | 0.858 |
| 2299-4404 (+1,700 idle `sleep` children) | 1.300 | 0.817 |

About 35% lower; the rest is mostly answering the TUI's live frames.

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## C++ copies zig-fixes3 (branch cpp-fixes3, 7 December 2026, C++ only)

The rules of "Fixes on branch zig-fixes3", in vitals-cpp:

| rule | change |
|---|---|
| scan period | `procs::next_period` with `kPeriodSmallNs`/`kPeriodLargeNs` 2 s/4 s, `kLargeAbove` 1,100, `kSmallBelow` 900, from `list_.size() + unreadable_` after every scan; `Scanner::period_ns_` starts at 2 s and survives `reset()` (which now also clears the window). |
| due | `Scanner::due(now, slack)` / `period_now()` (2 s while the window is 0); the tick scans with 100 ms slack, a request with none. |
| energy | `procs::PowerMean`: the daemon adds `p.pkg`/`p.apu.cpu` every tick while asked, takes the mean at each scan (current sample when empty), clears it on reset and on a cold request. |
| protocol | `interval=<2\|4>` after `window=`; `Header::interval` parsed; the TUI asks every `max(interval_s, 2, interval)` s (1 s while `window=0`). |
| standalone TUI | scans every refresh at 2 s; at 4 s only when due, re-sorting the last scan when the key or scroll changed. |
| LZMA end check | `src/xz.cpp` LZMA chunk: after the size checks, `!rc.finished()` (code != 0) is corrupt (ReadFailed). `Range::finished()` existed but was used only for the end marker. |

Tests: the Zig tests ported (`next_period`/`PowerMean`, the 1,150-process
fake `/proc` with `Scanner(root)`, files rewritten in place because stat fds
are kept, `interval=4` in the P round trip, the LZMA fixture and its 440 bit
flips). `make test` (ASan + UBSan): 135 passed on mac, 130 on
lin-big-omarchy, clean; `make check` (WAL, parser and xz fuzz passes under the
sanitizers) clean on mac.

Verification (release builds against the installed vitals-zig c08c61d):

- `P` from a scratch vitals-cpp daemon and the installed vitals-zig daemon
  on lin-big-omarchy with 1,700 idle `sleep` children (about 2,290
  processes; without them the host had 585 and both said `interval=2`):
  both `interval=4`, same header keys and 11 columns; vitals-cpp answered
  `window=0`, then 2.08, then 4.02.
- LZMA bit-flip set (the 440 flips of the Zig fixture plus 1,152 flips of two
  300-row archives at presets 0 and 6): identical to vitals-zig, all
  `ReadFailed`, on mac and lin-big-omarchy; the old vitals-cpp differed on
  55.
- `testlangs/cpp/tests/compare-import.py`: 150 corpora on mac and 100 on
  lin-big-omarchy, all identical.
- `parity/run.sh --quick vitals-zig <new vitals-cpp>`: every row
  identical/ok on mac and lin-big-omarchy.

Daemon CPU (% of one core, 120 s), old (installed, main) and new release
daemons side by side on lin-big-omarchy (+1,700 idle children, procs
2316-2279) with temp data dirs and an empty config, each with a btop
vitals-cpp TUI in a 200x60 tmux pane showing the process box sorted by cpu:
old 1.075, new 0.692 (36% lower; the rest is mostly answering the TUI's live
frames).

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## Odin copies zig-fixes3 (branch odin-fixes3, 7 December 2026, Odin only)

The rules of "Fixes on branch zig-fixes3", in vitals-odin:

| rule | change |
|---|---|
| scan period | `procs_next_period` with `PROCS_PERIOD_SMALL`/`PROCS_PERIOD_LARGE` 2 s/4 s, `PROCS_LARGE_ABOVE` 1,100, `PROCS_SMALL_BELOW` 900, from `len(list) + unreadable` after every scan; `Proc_Scanner.period_ns` starts at 2 s and survives `procs_reset` (which now also clears `window_s`). |
| due | `procs_due(now, slack)` / `procs_period_now` (2 s while `window_s == 0`); the tick scans with 100 ms slack, a request with none. |
| energy | `Power_Mean`: the daemon adds `p.pkg`/`p.apu.cpu` every tick while asked, takes the mean at each scan (current sample when empty), clears it on reset and on a cold request. |
| protocol | `interval=<2\|4>` after `window=`; `Procs_Header.interval` parsed; the TUI asks every `max(interval_s, 2, interval)` s (1 s while `window=0`). |
| standalone TUI | scans every refresh at 2 s; at 4 s only when due, re-sorting the last scan when the key or scroll changed. |
| LZMA end check | nothing to change: `xz_text` walks the container by hand but decodes the LZMA2 data with `core:compress/lzma`, which already rejects a chunk that does not end with `code == 0` (`Invalid_Chunk`). The installed vitals-odin already matched vitals-zig on all 1,592 archives of the bit-flip set below. The Zig test is ported. |

Tests: the Zig tests ported in `src/fixes3_test.odin` (`procs_next_period`/
`Power_Mean`, the 1,150-process fake `/proc` with `procs_init_at(root)`,
the LZMA fixture and its 440 bit flips) and `interval=4` in the P round
trip. `./build.sh test`: 84 passed on mac, 85 on lin-big-omarchy.

Verification (release builds against the installed vitals-zig c08c61d):

- `P` from a scratch vitals-odin daemon and the installed vitals-zig daemon
  on lin-big-omarchy with 1,700 idle `sleep` children (about 4,240
  processes with other agents' jobs): both `interval=4`, same header keys
  and 11 columns; vitals-odin answered `window=0`, then 2.13, then 4.03.
- LZMA bit-flip set (the 440 flips of the Zig fixture plus 1,152 flips of two
  300-row archives at presets 0 and 6): identical to vitals-zig, all
  `ReadFailed`, on mac and lin-big-omarchy.
- `testlangs/cpp/tests/compare-import.py`: 150 corpora on mac and 100 on
  lin-big-omarchy, all identical.
- `parity/run.sh --quick vitals-zig <new vitals-odin>`: every row
  identical/ok on mac and lin-big-omarchy, except once `cli` 1/26 on
  lin-big-omarchy: `summary-abs-json` ends at the wall-clock second, and
  the two runs straddled one (`end` 1796670521 vs 1796670522). The `cli`
  group re-run twice was identical; the old vitals-odin showed the same
  1/26 once.

Daemon CPU (% of one core, 120 s), old (installed, main) and new release
daemons side by side on lin-big-omarchy (+1,700 idle children, procs
2285-2297) with temp data dirs and an empty config, each with a btop
vitals-odin TUI in a 200x60 tmux pane showing the process box sorted by
cpu: old 0.950, new 0.608 (36% lower; the rest is mostly answering the
TUI's live frames).

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## Rust copies zig-fixes3 (branch rust-fixes3, 7 December 2026, Rust only)

The rules of "Fixes on branch zig-fixes3", in vitals-rs:

| rule | change |
|---|---|
| scan period | `procs::next_period` with `PERIOD_SMALL_NS`/`PERIOD_LARGE_NS` 2 s/4 s, `LARGE_ABOVE` 1,100, `SMALL_BELOW` 900, from `list.len() + unreadable` after every scan; `Scanner::period_ns` starts at 2 s and survives `reset()` (which now also clears `window_s`). |
| due | `Scanner::due(now, slack)` / `period_now()` (2 s while `window_s == 0`); the tick scans with 100 ms slack, a request with none. |
| energy | `procs::PowerMean`: the daemon adds `p.pkg`/`p.apu.cpu` every tick while asked, takes the mean at each scan (current sample when empty), clears it on reset and on a cold request. |
| protocol | `interval=<2\|4>` after `window=`; `Header::interval` parsed; the TUI asks every `max(interval_s, 2, interval)` s (1 s while `window=0`). |
| standalone TUI | scans every refresh at 2 s; at 4 s only when due, re-sorting the last scan when the key or scroll changed (`p_req_ns == 0`). |
| LZMA end check | lzma-rs had no such check (with a known unpacked size its loop stops at the size and never looks at `code`) and its range coder is not reachable from outside, so `import.rs` now decodes LZMA2 by hand (`lzma2_decode`, about 300 lines, Zig std's decoder step by step plus `code != 0` -> corrupt at the end of each LZMA chunk). lzma-rs and its three crates are gone (1 crate left: libc); the old `lzma2_sizes` header walk is no longer needed. |

Tests: the Zig tests ported (`next_period`/`PowerMean`, the 1,150-process
fake `/proc` for switching, hysteresis, rates over 4 s, 6 W energy split and
`interval=4`, which needed `Scanner::new_at(root)`; `interval=4` in the P
round trip; the LZMA fixture and its 440 bit flips) plus `xz -0/-9e/-6
--check=sha256 --block-size` round trips of about 340 KB through the new decoder.
The fixture test fails without the end check. `cargo test`: 152 passed on
mac, 153 on lin-big-omarchy.

Verification (release builds against the installed vitals-zig c08c61d):

- `P` from a scratch vitals-rs daemon and the installed vitals-zig daemon
  on lin-big-omarchy (about 2,350 processes), asked every second for 14 s:
  both `interval=4`, same header keys and 11 columns; vitals-rs answered
  `window=0`, then 2.10 (the 2 s follow-up), then 4.02.
- LZMA bit-flip set (every single-bit flip of the Zig fixture's LZMA data,
  plus the last 12 bytes and 60 others of two 300-row archives at presets 0
  and 6: 1,592 archives) imported by both: identical, all `ReadFailed`, on
  mac and lin-big-omarchy; the old vitals-rs differed on 55.
- `testlangs/cpp/tests/compare-import.py`: 150 corpora on mac and 100 on
  lin-big-omarchy, all identical.
- `parity/run.sh --quick vitals-zig <new vitals-rs>`: every row
  identical/ok on mac and lin-big-omarchy.

Daemon CPU (% of one core, 120 s), old (main) and new release daemons side
by side on lin-big-omarchy with temp data dirs and an empty config, each
with a btop vitals-rs TUI in a 200x60 tmux pane showing the process box
sorted by cpu:

| procs | old | new |
|---|---|---|
| 2319-2899 (other agents' load) | 1.558 | 0.900 |
| 2366-2364 (+1,700 idle `sleep` children) | 1.150 | 0.742 |

35 to 42% lower; the rest is mostly answering the TUI's live frames.

Installed on mac, lin-big-omarchy and lin-omarchy (services restarted).

## Fixes on branch fixes4 (7 December 2026: Objective-C, Go, Swift)

The remaining non-timing differences from docs/SHOOTOUT.md §5.

| finding | port | fix | test |
|---|---|---|---|
| intermittent SIGSEGV (hostile-daemon bitflip, seed 3, jobs view, gpu-box) | objc | `main` ends with `VTExitProcess`: flush, then `_exit` under GNUstep (see below) | objc `tui_jobs_corrupt_frame_then_exit_is_clean` |
| `k-empty` (hostile-client-answers, Linux) | go | `Tracker.Series("")` no longer refuses an empty key: like Zig's `series`, it answers with the series of jobs whose lease id or unit is empty (none: an empty result) | go `TestSeriesEmptyKeyIsNoError` (fails without the fix) |
| `--help`/usage list `--listen` (flags 3/29) | go | the line is gone; `--help` is Zig's byte for byte. `--listen` is still accepted (the installed units use it), as in vitals-c | harness `flags` |
| Linux binary 17.8 MB installed (unstripped) | swift | `Package.swift` passes `--strip-all` to the linker on Linux release builds; the macOS build is unchanged | stripped binary: `status`, `--dump`, `fuzz-wal -n 200` and the harness below |

### The Objective-C crash

The crash is at process exit, after the dump was printed, not in vitals
code. A backtrace (an `LD_PRELOAD` SIGSEGV handler on an `-O2 -g` build;
systemd-coredump keeps no cores on gpu-box):

```
exit -> __run_exit_handlers -> handleExit (NSObject+GNUstepBase.m:213)
     -> +[NSUserDefaults atExit] (NSUserDefaults.m:665)
     -> objc_release -> objc_delete_weak_refs   SEGV_MAPERR
```

libobjc2 2.2 keeps its weak-reference table in a function-local static
(`weakRefs()` in arc.mm), so its C++ destructor is registered with
`__cxa_atexit` when the first `__weak` reference is made. GNUstep registers
its clean-up (`handleExit`, via `atexit`) earlier, from
`+[NSString initialize]` (gdb on the registrations shows this order). Exit
handlers run in reverse order: the table is destroyed first, then
`handleExit` releases `NSUserDefaults`, which has a weak notification
observer, and `objc_delete_weak_refs` looks it up in the freed table. Whether
that faults depends on what the freed memory holds, hence about 1 exit in
100. A failed `NSJSONSerialization` parse creates `NSUserDefaults` (GNUstep
localizes the error message), which is why bit-flipped jobs frames (invalid
JSON) set it up. ASan never crashed because its allocator quarantine keeps
the freed table readable, and the Mac's Foundation has no such clean-up.

Isolated outside vitals, on gpu-box (`-O2`, GNUstep base 1.31.1, libobjc2 2.2.1):

| 10-line program, runs | crashes at exit |
|---|---|
| valid JSON parse, return from main, 500 | 0 |
| invalid JSON parse, return from main, 300 | 1 |
| `[NSUserDefaults standardUserDefaults]`, return from main, 1000 | 13 |
| the same with a `__weak` reference made first, 1000 | 3 |
| the same ending with `fflush(NULL); _exit(0)`, 1000 | 0 |

Nothing in vitals-objc needs atexit handlers (output goes through
`VTOutFlush`; the daemon closes its store before `main` returns), so `main`
now ends with `VTExitProcess(rc)`: `VTOutFlush`, `fflush(NULL)`, `_exit`
under GNUstep and `exit` on macOS. Ruled out on the way: the jobs view's
JSON handling (GNUstep rejects invalid UTF-8 and lone surrogates; no NULL
`UTF8String`), out-of-bounds reads on corrupt D/L/R frames, and threads
(a dump has none).

`hfuzz.py` (scratch) runs `--dump` against the harness's hostile fake daemon;
each run is a new connection, so each gets new mutations (the fake seeds
its rng with `seed*1000003 + connection`). Runs on gpu-box, 4 in parallel,
0-50 ms start jitter:

| binary | cases | runs | crashes |
|---|---|---|---|
| before, release (`-O2`) | bitflip, seeds 1-3, jobs view | 500 | 4 (SIGSEGV) |
| before, release (`-O2`, `-O2 -g`), earlier runs | bitflip seed 3, jobs view | about 310 | 4 |
| before, ASan+UBSan | bitflip seed 3, jobs view | 300 | 0 |
| before, `-O0 -g` under gdb | bitflip seed 3, jobs view | 232 | 0 |
| after, release | bitflip, seeds 1-3, jobs view | 1000 | 0 |
| after, ASan+UBSan | all 17 hostile scenarios, seeds 1-3, all 5 views | 1020 | 0 (no sanitizer report) |

The unit test forks 40 children that parse a corrupt jobs frame (which
creates NSUserDefaults), make a weak reference, register an atexit
handler and leave through `VTExitProcess(7)`: each must exit 7 without a
signal and, under GNUstep, without running the handler. With `exit` instead
of `_exit` it fails on gpu-box.

### Verification

- objc: `make test` (ASan+UBSan) on mac 121 tests and gpu-box 130 tests,
  0 failed checks.
- go: `go test ./...` passes on lin-omarchy; on the Mac everything passes
  except `internal/tui` `TestMouseNeverKeys` ("esc then p"), which fails the
  same way on main without these changes (not looked into here).
- swift: `swift test` passes on mac (61 XCTest) and lin-big-omarchy (62);
  the stripped Linux build is 8,736,760 bytes (installed was 17,793,008).
- `parity/run.sh --only hostile-daemon,hostile-client,flags vitals-zig vitals-go vitals-objc`
  (new builds), mac:

```
check                  | vitals-zig       | vitals-go        | vitals-objc     
-----------------------+------------------+------------------+-----------------
hostile-daemon         | ok               | ok               | ok              
hostile-client         | ok               | ok               | ok              
hostile-client-answers | -                | identical        | identical       
flags                  | identical        | identical        | identical       
flags-notty            | identical        | identical        | identical       
flags-daemon-interval0 | identical        | identical        | identical       
```

  lin-big-omarchy (Go cross-built from the Mac as in testlangs/go/README.md):

```
check                  | vitals-zig       | vitals-go        | vitals-objc      | vitals-swift    
-----------------------+------------------+------------------+------------------+-----------------
hostile-daemon         | ok               | ok               | ok               | ok              
hostile-client         | ok               | ok               | ok               | ok              
hostile-client-answers | -                | identical        | identical        | identical       
flags                  | identical        | identical        | identical        | identical       
flags-notty            | identical        | identical        | identical        | identical       
flags-daemon-interval0 | identical        | identical        | identical        | identical       
dump-fake-btop         | identical        | identical        | identical        | identical       
dump-fake-classic      | identical        | identical        | identical        | identical       
dump-fake-jobs         | identical        | identical        | identical        | identical       
dump-fake-fleet        | identical        | identical        | identical        | identical       
```

  (with `dump` and the stripped vitals-swift added). No differences on
  either host, timing ones included.

Installed on mac, lin-big-omarchy and lin-omarchy (vitals-objc, vitals-go,
vitals-swift; services restarted).

## Fixes on branch zig-sync-frame (7 December 2026, Zig then all ports)

Two behaviour differences found by docs/SHOOTOUT.md §3 (latency), made in
Zig first and copied to every port.

**Durable syncs on macOS.** Rust (`sync_all`/`sync_data`) and Go
(`File.Sync`) already synced with `fcntl(F_FULLFSYNC)` on macOS through
their standard libraries; the other nine used `fsync()`, which on macOS
leaves the data in the drive's write cache (and Bun's `fs.fsyncSync` is
a plain `fsync()` too: 0.03 ms a call against 8.6 ms for `F_FULLFSYNC`).
Rule: one helper (Zig `sys.fsync`) that on macOS issues
`fcntl(fd, F_FULLFSYNC)` and, if that fails, `fsync(fd)`; on Linux
`fsync(fd)`. It is used at exactly these points, the same in all eleven:

- the WAL sync (`Db.sync`, every `fsync_seconds` and at shutdown);
- `writeAtomic`: the temp file before the rename, then the directory
  (`fsyncDir`);
- the jobs tracker's appends to `<day>.vjs` and `<month>.jsonl`.

Rust's WAL used `sync_data` (fdatasync on Linux) and Swift's
`fdatasync` on Linux; both now `fsync` like the rest. Go needed no
change (its `File.Sync` falls back to `fsync` on ENOTSUP). No port synced
more often than the others (the import writes, per imported hour, the raw
chunk and its 1m and 15m rollup chunks, each with a file and a directory
sync, in every port), so nothing was batched. docs/FORMAT.md says what
"fsync" means.

Cost on the M1 Pro, `import-host-telemetry` of the shootout archive
(rebuilt from the same gpu-box day: 77,157 rows, 23 raw hours) into a
fresh data dir, Zig release build run alone, 5 runs: before 0.273-0.289 s
(median 0.276), after 1.37-1.84 s (median 1.56); Rust as installed
1.34 s. Linux is unchanged.

**Instant full frame.** Every TUI asked for the process and sensors boxes
(`p`, `n`; and `j` in the jobs view) at the end of a main-loop pass, after
the poll. Right after connecting nothing arrives until the next live
sample, so the first request went out up to a second after the first
paint, and the full frame came at 0.9-1.1 s. TypeScript's async
connection woke its loop as soon as the subscription's `D` frame arrived,
so it asked at once (0.2 s). The daemons were already identical (they
answer from the cached scan while one is fresh). Rule: make the requests
right after the draw, before waiting (the draw decides which boxes are on
screen); nothing else moves. TypeScript now does it explicitly as well.
`--dump` is unchanged. docs/PROTOCOL.md is unchanged (no protocol change).

Full frame after the change (tools/shootout/latency.sh, median of 5, ms;
before in brackets): Mac 138-147 for the compiled ports [839-1147],
Python 254 [1294], TypeScript 210 [209]; gpu-box 78-134 [908-944],
Python 252 [876], TypeScript 189 [206]. Table in docs/SHOOTOUT.md §3.

Tests: every port's unit tests on the Mac and on gpu-box (Go's on lin-nas,
which has the Go toolchain; TypeScript on Linux through the compiled
executable with `BUN_BE_BUN=1`; Zig `zig build test` on both). All pass
except Go's `TestMouseNeverKeys` on the Mac, which is flaky on main too
(3 of 6 runs of `go test ./internal/tui/` fail on main without this
branch; it fails every time with `-count=5`): it is not caused by this
change and is left for a separate fix.

Installed on the Mac, gpu-box and nas (all eleven, daemons restarted).

### Re-run (`parity/run.sh`, all groups, every port installed from zig-sync-frame, reference = installed vitals-zig from zig-sync-frame)

Mac (about 1 h 30 min) and gpu-box, all eleven, 4-core lease each.
Excluding the `dump-real-daemon-*` rows (live daemons, timing):

| check | Mac | gpu-box |
|---|---|---|
| `cli` | Rust identical, the other nine differ 1/26 (`summary --since 1d --json`, window ends a second later) | 1/26 to 3/26 for all ten (same timing) |
| `flags` | Go 3/29 (its `--listen` in the help), rest identical | the same |
| `dump-fake-btop` | Nim and Swift 1/108 each (`btop-nas-p0-100x4`: the CPU sparkline had one sample instead of the history); a re-run of the `dump` group for zig, nim and swift was identical, so timing | identical |
| `dump-fake-classic/jobs/fleet` | identical | identical |
| `dump-real-history` | identical | Python and TypeScript 1/100: the range label ends `12-08` instead of `12-07` (they ran after midnight UTC) |
| daemon, hostile-daemon, hostile-client, stall, nodaemon, keys | ok / identical | ok / identical, except Python `hostile-client-answers` 1/41 (`pipelined-1.5MiB` connect timed out under load, as in the shootout run) |

No new difference: the only non-timing ones are Go's `--listen`, as
before. Go's gpu-box `hostile-client-answers` difference from the
shootout run (empty job key) did not appear this time.

## Fixes on branch smallfix5 (7 December 2026: C and Objective-C export speed, a Go test flake)

- **C, Objective-C: shortest float digits by Ryu instead of trial.** `zfmt`
  / `vt_zfmt` found Zig's `{d}` digits by `snprintf("%.*e", p)` + `strtod`
  for p = 0, 1, ... (most of export's time, see docs/SHOOTOUT.md §3). New
  `testlangs/c/src/zigfmt.c`, a C port of the f64 Ryu in Zig's `std/fmt/float.zig`
  (MIT; tables copied and checked against their definition) plus Zig's
  decimal layout and an integer fast path, shared by both ports
  (`testlangs/objc/src/VTZigFmt.m` includes it). C's export writes cells straight into
  the output buffer. Exports are 3 to 5 times faster (Mac C 1.44 → 0.43 s,
  gpu-box C 5.7 → 1.1 s, Objective-C 1.21 → 0.53 s and 6.0 → 1.5 s).
- **Behaviour.** `export --since … --until … --csv` against the installed
  daemons is byte-identical old vs new (both ports, both hosts), and on the
  Mac new vs vitals-zig against the same daemon. `make -C c zigfmt-diff`
  compares the new formatter with the old trial loop (kept as
  `testlangs/c/tests/zigfmt_ref.h`) on millions of doubles (random bit patterns,
  subnormals, powers of 2 and 10 and neighbours, 2^53 ± k, ties at each
  precision, -0, NaN, inf) at `{d}` and `{d:.0}` to `{d:.4}`: 0 failures on
  5 M (Mac, libSystem) and 3 M (gpu-box, glibc). The only differences are
  at some powers of two where the old loop printed 17 digits and Ryu finds
  16 (the round-trip interval is wider above the value); a Zig program
  printing the same 3 M doubles at all six precisions matched the new code
  byte for byte, so these were small Zig-parity bugs of the old code. A
  20,000-value version runs in `make test`.
- **Go: `TestMouseNeverKeys` "esc then p" flake.** Cause: the test aged the
  held ESC with `keyPendNs -= 2 * escJoinNs` (100 ms) on the
  process-relative `sys.MonoNs()` clock; the test runs about 100 ms after
  the test binary starts, so the subtraction wrapped the unsigned clock,
  the ESC looked fresh, and `p` was read as alt+p. It always shows with
  `-count` (otherwise the cached pass is reported). The other reads in that
  test also depended on less than 50 ms passing between calls. Fix:
  `App.keyClock` (nil = `sys.MonoNs`) times the held ESC and the test uses a
  fake clock that it advances; the code path is otherwise unchanged. On
  main: 5 of 6 `-count=5` runs failed on the Mac; with the fix
  `-count=50` passes on the Mac (6 runs focused, 1 whole package), gpu-box
  and lin-nas (3 focused, 1 whole package each).

### Verification

- c: `make test` 131 tests, 0 failed (Mac, gpu-box, lin-nas). objc: `make
  test` Mac 121 tests, gpu-box 130, 0 failed checks. go: `go vet` and `go
  test ./...` pass on Mac and gpu-box (and lin-nas).
- `parity/run.sh --only cli,dump,keys vitals-zig <new vitals-c, vitals-objc, vitals-go>`:

```
Mac
check             | vitals-zig       | vitals-c         | vitals-objc      | vitals-go
------------------+------------------+------------------+------------------+-----------------
cli               | identical        | identical        | identical        | differs 1/26
dump-fake-btop    | identical        | identical        | identical        | identical
dump-fake-classic | identical        | identical        | identical        | identical
dump-fake-jobs    | identical        | identical        | identical        | identical
dump-fake-fleet   | identical        | identical        | identical        | identical
keys: shift-right | ok               | ok               | ok               | ok
keys: F1          | ok               | ok               | ok               | ok
keys: F2          | ok               | ok               | ok               | ok

gpu-box: the same, except cli differs 1/26 for vitals-c, vitals-objc and vitals-go
```

  Every `cli` difference is `summary --since 1d --json` with the window
  ending a second later (timing, as in earlier runs); the export cases are
  identical. No new differences.

Installed on mac, lin-big-omarchy and lin-omarchy (vitals-c, vitals-objc,
vitals-go; services restarted; lin-omarchy's vitals-objc is the gpu-box
build, as it has no GNUstep).

## Fixes on branch import-sync (7 December 2026, Zig then all ports)

After zig-sync-frame, `import-host-telemetry` wrote every chunk with a
file `F_FULLFSYNC` and a directory `F_FULLFSYNC` (for each imported hour a
raw chunk plus rewrites of its day's 1m and week's 15m rollup), about 140
full syncs per imported day on the Mac: Zig 0.28 s became 1.56 s.

**Rule (Zig `store.Batch`, copied to all eleven).** The import writes
through a batch. A chunk is written to `.tmp-<name>` with no sync and is
not renamed; a later read of a pending chunk (a rollup rewritten the next
hour, or the raw "already have this hour" check) goes to its temp file. A
flush full-syncs every pending temp file once, full-syncs the data
directory (tier directories the import created), renames the `1m` and
`15m` files and full-syncs those directories, then renames the raw chunks
and full-syncs `raw/`. The import flushes before it prints its summary
and exits 0, and also, at a whole raw hour or a whole source file, once 256
files are pending (about ten days of raw hours with their rollups: it
bounds the temp files, the batch's memory and what a crash can lose; a
per-day flush would full-sync the same 1m and 15m files again every day).
On an error the pending temp files are deleted. The daemon's WAL and
chunk syncs are unchanged (`rollupInto`/`mergeBuckets` take an optional
batch; the daemon passes none).

**Crash safety.** No rename happens before its file's data is synced, so a
crash before a flush leaves the store exactly as after the previous flush
(plus `.tmp-*` files, which readers ignore and a re-import overwrites).
Rollups are renamed and synced before raw chunks, so a crash inside a
flush can leave rollups that already include raw hours whose raw chunks
are missing, never a raw chunk without its rollups. Running the import
again then writes those raw hours and the same rollup buckets again
(`rollupInto` and `mergeBuckets` replace the buckets they get, so it is
idempotent), and skips the hours it finds in `raw/`. Before this change a
crash between an hour's raw chunk and its rollups left that hour out of
the rollups for good, because a re-import skips hours it already has.
Documented in docs/FORMAT.md ("Durability of import-host-telemetry"),
which also now names the temp file correctly (`.tmp-<name>`, not
`name.tmp`).

**Tests.** A unit test in every port: a batch changes nothing on disk
until a flush (the temp file exists, the chunk does not), a batch dropped
without a flush leaves no temp file, two hours rolled up through a batch
leave one pending file per tier, and after the flush the 1m and 15m files
are byte-identical to the same hours written without a batch.
`tools/import-crash.py BIN ARCHIVE WORK [N]` imports the shootout day
once, then N times killing the import with SIGKILL at moments spread over
its run time; after each kill `fsck` must exit 0 and a re-import must give
exactly the clean import's chunk files. Every port passed on the Mac
(8 to 16 kills each, some inside a flush: rollups renamed, raw still
temp) and on gpu-box (10 kills each; Python on the Mac only).

**Output.** For every port, the shootout day imported by the port and by
the new Zig gives identical stdout and identical chunk files (Mac).
`testlangs/cpp/tests/compare-import.py` (random valid and mutated archives and CSV
files, several files per corpus) against the new Zig: 40 corpora each (15
for Python), all identical, on the Mac and on gpu-box.

**Unit tests**, Mac and gpu-box, all ports: pass. Exception: Go's
`TestMouseNeverKeys` failed once on the Mac (the known flaky test, see
zig-sync-frame; it passed on gpu-box). mypy --strict clean (uvx), `bun run
typecheck` clean, `cargo clippy` no new warnings. On gpu-box TypeScript
ran its tests through the compiled executable with `BUN_BE_BUN=1`.

**Import time** (shootout archive, median of 5, ms, before = main build,
after = this branch, interleaved runs; details in docs/SHOOTOUT.md §3):
Mac Zig 1712 to 314, Rust 1294 to 319, C 1603 to 265, C++ 1551 to 313,
Odin 1777 to 506, Go 1688 to 385, Nim 1868 to 496, Swift 1746 to 774,
Objective-C 1585 to 306, Python 9514 to 8554, TypeScript 2688 to 1566;
gpu-box unchanged within noise (Zig 406 to 370, Rust 374 to 374). Note:
the Swift and Objective-C binaries installed on the Mac before this branch
were older than main (734 and 276 ms: no full syncs), so main was built to
measure them.

Installed on the Mac, gpu-box and nas (all eleven; gpu-box built
natively, the same binaries copied to nas; daemons restarted, all
running).

### Re-run (`parity/run.sh --only cli,nodaemon`, all eleven installed from import-sync, reference = installed vitals-zig from import-sync)

The harness has no import group; `cli` covers `fsck` and the store read
paths, and the import itself was checked with `compare-import.py` above.

| check | Mac | gpu-box |
|---|---|---|
| `cli` | Rust, C, C++ identical; the others 1/26 to 3/26: `summary --since 1d` (`--json`) windows that end a second later | Rust identical; the others 1/26 to 3/26, the same `summary` timing cases |
| `nodaemon-dump`, `nodaemon-pty` | identical / ok | identical / ok |

No new difference.

## Fixes on branch mac-jobs (7 December 2026, Zig then all ports)

agent-coord job tracking on macOS. Linux tracks leases by their cgroups;
macOS has none, so a lease that has a pid (`run`, `hold --pid`,
`--pidfile`/`--unit` leases; agent-coord's state.json `pid` field) is
tracked as its process tree. Rule, the same in all eleven:

- every 2 s, `stat` state.json (re-read when it changed); if a lease with a
  pid has no job yet, or any job is alive, take one `sysctl KERN_PROC_ALL`
  snapshot (pid, ppid, start time), sorted by (ppid, pid), shared by all
  leases;
- a lease becomes a job once its pid is in the snapshot (unit = the
  lease's `run_unit`, else `unit`, else `pid-<pid>`; start = grant time).
  If the lease's pid changes the job follows the new tree and keeps its
  totals. A root whose start time no longer matches is gone;
- walk the root's descendants by ppid (at most 4096, then sorted by pid) and
  read each with `proc_pid_rusage` (v6; v4 without energy before macOS 14):
  CPU user/system (own plus reaped children, Mach units times the timebase),
  `phys_footprint`, disk bytes read/written, `ri_energy_nj`;
- a member that vanished passes its counted CPU (own, reaped children,
  credit) to its parent as a credit, which absorbs the jump in the parent's
  reaped-children time, so reaped work counts once. Unreadable members keep
  their last counters with no memory. Totals only grow;
- a root older than the grant (`hold --pid` of a shell) counts only CPU
  after the first sample;
- series: `cpu`, `cpu.sys`, `mem` (sum of footprints), `io.r`, `io.w` and
  `w` (measured energy per tick, not apportioned; `e_cpu_wh` is the
  measured total). `psi.*`, `vram` and `sm` are absent, and in the J and
  summary JSON `psi_cpu_s`, `psi_mem_s`, `psi_io_s`, `vram_peak`, `sm_avg`
  and `gpu_active_s` are `null`;
- the job ends 10 s after its tree is gone (summary line, as on Linux);
- the daemon tracks jobs whenever `jobs` is on (it was Linux-only); the TUI
  jobs view shows `n/a` for watts it lacks, a macOS footer ("energy
  measured per process · pressure, GPU n/a"), and says why a host shows no jobs (below).

Not counted (docs/FORMAT.md): disk bytes and energy of a child after its
last 2 s sample (they are own counters only), processes that leave the
tree (reparented to launchd), per-process GPU (IOAccelerator `AppUsage`
is undocumented, 1.4 ms a read). Linux is unchanged.

Daemon cost (docs/DEV-NOTES.md, "macOS job tracking cost"; M1 Pro, about
1,040 processes, 300 s side by side): jobs off 0.153% of a core, on with
no leases 0.150%, with 3 or 10 leases 0.187% (+0.034 points; Linux's
cgroup tracking costs about +0.04). The snapshot is 0.5 ms cold and is
skipped when no lease has a pid.

Per port: Zig `testlangs/zig/src/jobs.zig` (Tree, `bench-jobs`); Rust, C, C++, Odin, Go,
Nim, Swift, Objective-C, Python and TypeScript each have a portable tree
module with the Zig unit test (`jobs_tree.*`, `JobsTree.swift`,
`VTJobsTree.m`, Go `internal/jobs/tree.go`) and a macOS path in the
tracker. C++ `jobs_linux.cpp` became `jobs_tracker.cpp` (`jobs_none.cpp`
removed), Objective-C `VTJobsLinux.m` became `VTJobsTracker.m`
(`VTJobsNone.m` removed; `VTLinuxParse.m` now also builds on the Mac), Odin
`jobs.odin` builds for linux and darwin with an OS layer, Go reads the
process table through cgo (`vg_kinfo_all`).

Check: eleven daemons on the same fake agent-coord state (3 sleeper
leases and a CPU, memory, disk and short-lived-children burner,
`--dump`-style comparison of the J reply and the k names and scales):
identical, except the last digit of `cores_max` (1.29 against 1.30 for
Odin, Objective-C and TypeScript) and `mem_peak` within 2 MiB (the
footprint moved between their samples). The burner's summary line in
every port: wall 32 s, CPU 10.9 s user and 4.2 s system, 624 MiB written,
0.01 Wh. A real `agent-coord run` lease shows the same in all eleven
installed daemons (cores_avg 0.88-0.89, mem_peak 15 MiB, 4.1 W).

**Why no jobs (user-approved addition, Zig then all ports).** The info
reply's `jobs` key is now `1` (tracked) or `0` (`jobs = false`); a missing
key means an older daemon. The J reply gains `"agent_coord":true|false`
(whether `<agent_coord_dir>/state.json` exists when it answers); a daemon
without a tracker still answers `{"live":[],"done":[]}` and clients read a
missing key as found. The TUI jobs view and `vitals jobs` now say which
case it is: "job tracking is off on this host (jobs = false in its vitals
config)", "this host's vitals daemon does not track agent-coord jobs (an
older version)", "agent-coord not found on this host (no state.json): no
jobs to track", or, with agent-coord present, "no agent-coord jobs
running" (TUI) and "no agent-coord jobs in this period" (CLI note under the
column header). README says agent-coord is optional; docs/PROTOCOL.md
documents the key and the field.

**Privacy (user-approved addition).** At privacy 2 and up the net box's
"tailscale ▼… ▲…" tag (btop layout) and the classic net line's
"· tailscale" label read "vpn". The other views have no such label (fleet
shows host names already masked). A unit test per port.

Check: eleven daemons with no state.json and with `jobs = false`; each
port's `jobs`, `jobs --json` and `--dump 100x6 --jobs` output is
byte-identical to Zig's in both cases (Mac).

**Unit tests**, all eleven, Mac and gpu-box: pass (tree with main 829a051
merged). Each port has the Zig tree unit test, a no-jobs messages test and
a privacy `vpn` label test. Linux job tracking is unchanged: the gpu-box
and nas daemons show the same live jobs as before. One Linux difference
that predates this branch: Go lists the cgroup units sorted by name and
the others in readdir order, so after a restart the order of live jobs in
the J reply can differ (seen on nas). The jobs are the same.

Installed on the Mac, gpu-box and nas (all eleven; gpu-box built
natively, the same binaries copied to nas; daemons restarted, all
running).

### Re-run (full `parity/run.sh -j 4`, all eleven installed from mac-jobs, reference = installed vitals-zig)

| check | Mac | gpu-box |
|---|---|---|
| `cli` | Rust, C, C++ identical; the others 1/26: `summary --since 1d --json` window that ends a second later | Rust identical; C, C++ 1/26, the others 3/26 (TypeScript 4/26): `summary --since 1d` / `summary <abs>` (`--json`) windows that end a second later |
| `flags`, `flags-notty`, `flags-daemon-interval0` | identical | identical |
| `dump-fake-*` (btop, classic, jobs, fleet), `dump-real-history` | identical | identical |
| `daemon-*` (start, info-keys, series, live) | identical / ok | identical / ok |
| `dump-real-daemon-*` | 1/12 to 7/12 for every port, growing with capture order: elapsed seconds and live process rows that change between captures, as in earlier runs. At p2 the net box reads `vpn` in all eleven | 1/12 to 11/12, the same live-data differences; Rust against the Swift and Objective-C daemons identical |
| `hostile-daemon`, `hostile-client`, `hostile-client-answers`, `stall-recover` | ok / identical | ok / identical, except Python `hostile-client-answers` 1/41 (`pipelined-1.5MiB` timed out under load; known, see python-catchup) |
| `nodaemon-dump`, `nodaemon-pty`, `keys` | identical / ok | identical / ok |

No new difference. Status at the end of the branch: the user chose Rust;
the ten other daemons were uninstalled on the Mac and nas after this run
(gpu-box follows), so the install note above describes the state at
verification time.

## Findings by severity

**critical**: a remote client or a hostile daemon can crash a process;
**high**: crash or unbounded resource use in normal operation;
**medium**: wrong data or denial of service; **low**: UX, cosmetic, text.

### Critical

| # | impl | finding | repro |
|---|------|---------|-------|
| R1 | rs | **Fixed** (parity-fix). **One query frame kills the daemon.** `q` with start = i64 min, end = i64 max panics with `attempt to subtract with overflow` at src/daemon.rs:492 (`(stop - start) / step` before any range check; Zig fixed this in 77bf9e6 with `checkQuery`). A start near i64 min with a short span panics at src/store.rs:572 (`t - rstart`). The TCP API is unauthenticated, so anyone who can reach it stops collection. | hostile-client `q-i64-full`, `q-i64-step-max`, `q-near-i64min` (mac and nas) |
| O1 | odin | **Fixed** (parity-fix). **Same in Odin**: `Bounds check failed: -9223372035058148372 is out of range 0..<0` at testlangs/odin/src/store.odin:526 (bucket index from an overflowed `t - r.start`). | hostile-client `q-i64-full`, `q-i64-step-max`, `q-near-i64min` (mac and nas) |
| O2 | odin | **Fixed** (parity-fix). **TUI panics on a short series name from the daemon**: a directory entry `n.tx` or `n.rx` (4 bytes) panics at testlangs/odin/src/tui.odin:523 (`name[2:len(name)-3]`, "Invalid slice indices 2:1"). Every view dies (btop, classic, jobs, fleet). Zig fixed this class in 627a5cd. | hostile-daemon `extremes` |
| R2 | rs | **Fixed** (parity-fix). **TUI panics on hostile info**: `boot=-1e300` (any `boot` for which `now - boot` overflows) panics at src/tui/btop.rs:1132 (subtract overflow). Rust lacks the 627a5cd hardening (saneTime/satI64). | hostile-daemon `extremes` (btop views) |

### High

| # | impl | finding | repro |
|---|------|---------|-------|
| Z1 | zig, c, odin, swift | **Fixed** (parity-fix; Objective-C CLI commands in port-fixes). **The TUI is killed by SIGPIPE when the daemon closes the connection before the TUI writes.** Only the daemon ignores SIGPIPE (testlangs/zig/src/daemon.zig:33). The TUI sends `i`/`s` right after connecting and `q`/`j` later. A daemon restart at the wrong moment, or the 64-client cap (the daemon accepts and closes at once, testlangs/zig/src/daemon.zig:139), ends the TUI with signal 13 and no message. Rust (ignores SIGPIPE by default) and Nim survive. | `tui-while-64-held` (TUI `--dump --jobs` while 64 idle clients are held: rc=-13); hostile-daemon `close-now` with `--jobs` and `--zoom 2` |
| R3 | rs | **Fixed** (parity-fix). `vitals-rs daemon --interval 0` panics: `attempt to divide by zero` at src/store.rs:35 (`chunk_secs / interval`). Zig clamps to 1..3600 since f5c23e0. | `flags-daemon-interval0` |
| O3 | odin (rs) | **Fixed** (parity-fix). Daemon memory balloons when a client pipelines large queries without reading: Odin RSS 11-18 MB → 550-945 MB on mac (two runs). Every request in one read is answered into the output buffer before the 8 MiB unread-output check runs. Rust grew to 333 MB in one run; Zig stayed at 65 MB. | hostile-client `q-big-answer` (20 × 200 000-bucket queries, never read) and `rss-growth` |

### Medium

| # | impl | finding | repro |
|---|------|---------|-------|
| Z2 | all six | **Fixed in Zig** (zig-fixes). **No idle timeout or keepalive on daemon clients**: 64 idle connections lock every other client out (new connections are accepted and closed). On the unauthenticated TCP API this is a trivial denial of service, and half-open TCP connections from laptops that slept accumulate the same way. With Z1, locked-out TUIs also die. | `100-idle-conns`: "new client served=False; after closing them served=True" for all six on mac and nas |
| R4 | rs | **Fixed** (parity-fix). **Classic view at privacy 2 shows 0 B disk read/write rates.** src/tui/mod.rs:2114 looks up `d.<masked name>.r` (`d.disk1.r`) instead of the real device; Zig masks only the label. The same line slices `name[2..len-2]` for any `d.*.u` name and will panic on a 3-byte `d.u` (by reading; Zig skips `name.len < 4`). | `dump-fake-classic` `classic-local-p2-160x50`: Zig `▼4.1M ▲6.5M`, Rust `▼0B ▲0B` |
| Z3 | zig, rs, c, odin, nim | **Fixed in Zig** (zig-fixes). A request of exactly 1 MiB, the documented maximum (PROTOCOL.md: 1 .. 1 MiB), gets the client dropped: testlangs/zig/src/daemon.zig:398 rejects when the buffered bytes, header included, exceed 1 MiB, which a full-size frame always does. Swift serves it. | hostile-client `len-exactly-1MiB` |
| Z4 | all six | **Fixed in Zig** (zig-fixes). An answer between 8 and 16 MiB is never delivered. The unread-output cap (8 MiB, testlangs/zig/src/daemon.zig:170) is checked right after the first write attempt, so an answer the socket cannot take at once drops the client, although frames up to 16 MiB are allowed. A query for 65 535 names over 10 buckets (≈11 MB) gets the connection closed instead of an `R` or an `E`. Connection close reproduced; cause by reading. | hostile-client `q-n65535` |

### Low

| # | impl | finding | repro |
|---|------|---------|-------|
| Z5 | all six | **Fixed in Zig** (zig-fixes). **Escape sequences the TUI does not parse are read as keys.** Only `ESC [ C/D/Z` are recognised (testlangs/zig/src/tui.zig `onKeys`); any other sequence falls through byte by byte: F1 (`ESC O P`) cycles privacy, **F2 (`ESC O Q`) quits**, shift+right (`ESC [ 1 ; 2 C`) switches to host 2 (reproduced); by the same path F4 (`ESC O S`) toggles net sync, ctrl+arrows switch to host 5, F5 (`ESC [ 1 5 ~`) to host 5 (by reading). | `keys` group (pty): all three checks fail for every implementation |
| Z6 | zig (c and nim copy it) | **Not reproduced on current main** (zig-fixes): Zig at 02a6c68 and the installed build both print "cannot connect to … ; retrying in 1s" on the status line of the dump. `--dump` against an unreachable `--host` shows an empty frame and the key footer, without the "cannot connect" status. Rust, Odin and Swift show the error. | `flags` `host-unknown` |
| Z7 | zig | **Fixed** (zig-fixes; 0x0 still an empty frame, as C). Bad `--dump` sizes print raw error names: `--dump x` → `error: InvalidCharacter`, `--dump 99999x1` → `error: BadSize` (exit 1); `--dump 0x0` prints an empty frame and exits 0. C and Nim print "bad --dump size … (want WxH)" and exit 2; Odin rejects 0x0. | `flags` `dump-x`, `dump-huge`, `dump-0x0` |
| Z8 | zig | **Fixed** (zig-fixes). Options placed before the subcommand hide it: `vitals --data D daemon` starts the TUI (`cmd` is `argv[1]` only when it does not start with `-`, testlangs/zig/src/main.zig). By reading. | `vitals-zig --config X status` runs the TUI |
| Z9 | zig | **Fixed** (zig-fixes): every address is tried; lookups run on a thread. Fleet connects to the first `getaddrinfo` result only (testlangs/zig/src/fleet.zig:137, `const ai = res.?`); the main view tries each. A `[hosts]` name that resolves to IPv6 first while the daemon listens on IPv4 works in the main view but fails in fleet. Both resolve synchronously on the UI thread, so slow DNS freezes the TUI. By reading. | none |
| Z10 | zig | **Fixed in part** (zig-fixes): still 16, but the footer counts the rest ("+N not shown"). Fleet shows at most 16 hosts (testlangs/zig/src/fleet.zig:24, 75) and silently drops the rest; number keys reach only hosts 1-9. By reading. | none |
| Z11 | zig | **Fixed** (zig-fixes): bounded at the longest tier retention. Scrolling back has no bound: `h` / `←` move the offset past the oldest data indefinitely (testlangs/zig/src/tui.zig:1370). By reading. | none |
| R5 | rs, odin | **Fixed** (parity-fix). `--zoom 5` … `--zoom 10` are accepted (shown as 1mo); Zig, C, Nim and Swift reject them ("--zoom takes 0 to 4"). Rust at `--zoom 10` also drops the clock from the top border. | `flags` `zoom-5` … `zoom-10` |
| R6 | rs | **Fixed** (port-fixes). "vitals: too small" is cut to `vitals: too s` at 16 columns in the classic and jobs views (Zig: `vitals: too smal`). | `dump-fake-classic`/`-jobs` `*-16x5` |
| R7 | rs | **Fixed** (port-fixes): names are bytes; the range part was already gone with R1. `q` names that are invalid UTF-8 or contain NUL get `E:Corrupt` (Zig answers with empty series); a range ending 10 s before i64 max gets an `R` (Zig `E:BadRange`). | `hostile-client-answers` |
| O4 | odin | **Fixed** (parity-fix). The btop top border drops the power tag (`↯39W`) at 80 columns and the battery tag at 40 columns, where Zig keeps both. Odin's TUI follows f6546f1; a758771 ("battery keeps its place in narrow CPU borders") is not ported. Also seen against real daemons. | `dump-fake-btop` `btop-local-*-80x24`, `*-40x12` |
| O5 | odin | **Fixed** (parity-fix: `--interval 0` clamps to 1; port-fixes: `--dump 0x0` is an empty frame). `daemon --interval 0` runs at the platform default (2 s on macOS) instead of Zig's clamp to 1; `--dump 0x0` is rejected (Zig prints an empty frame). | `flags-daemon-interval0`, `flags` `dump-0x0` |
| C1 | c, nim | **Fixed in part** (port-fixes: usage texts are Zig's; the importer is still missing in C, C++, Nim and Objective-C). `import-host-telemetry` is not implemented (message, exit 2). The C and Odin usage texts list a `--listen` option; C's omits `import-host-telemetry`. | `flags` `help` |
| R8 | rs | **Fixed** (port-fixes). `jobs` tables round ties half to even (`0.25` → `0.2`; Zig `0.3`); see [gpu-box run](#gpu-box-run). | `cli` `jobs` on gpu-box |
| S1 | swift | **Fixed** (port-fixes): NotFound, Access or Sys in Swift, Rust, C, C++ and Odin. Config read errors say `FileNotFound` (Zig `NotFound`; Rust prints the OS error). | `flags` `config-missing` |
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

Each user-facing feature of Zig main (README, `testlangs/zig/src/main.zig` usage and
option list, `onKeys` in testlangs/zig/src/tui.zig, testlangs/zig/src/config.zig keys, testlangs/zig/src/btheme.zig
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
| config keys (all of testlangs/zig/src/config.zig, incl. `[power]`, `[power.plug]`, `fsync_seconds`, `agent_coord_dir`, `cgroup_root`, `jobs`, `[cache] ttl`, `[api] socket/listen`) | yes | yes | yes | yes | yes |
| btop.conf options (`color_theme`, `theme_background`, `rounded_corners`, `cpu_single_graph`, `cpu_invert_lower`, `show_coretemp`, `show_cpu_freq`, `show_battery`, `show_uptime`, `net_sync`, `swap_disk`, `show_io_stat`) | yes | yes | yes | yes | yes |
| env `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_RUNTIME_DIR`, `COLORTERM`, `VITALS_STATS` | yes | yes | yes | yes | yes |
| smart plug shelly / shelly1 / tasmota | yes | yes | yes | yes | yes |
| collectors: RAPL helper, NVML via dlopen, AMD gpu_metrics, zram, ZFS ARC, coretemp per core, `scaling_cur_freq`, agent process counts, SMC PSTR/PDBR, AGXAccelerator, thermal pressure, Tailscale | yes | yes | yes | yes | yes |
| series emitted (daemon directories compared on mac and nas) | same | same | same | same | same |
| privacy levels 0/1/2 | yes (R4) | yes | yes | yes | yes |
| local fallback without a daemon | yes | yes | yes | yes | yes |
| TUI ignores SIGPIPE | yes | **no** (Z1) → yes (parity-fix) | **no** (Z1) → yes (parity-fix) | yes | **no** (Z1) → yes (parity-fix) |
| Zig hardening 6effb4c … e778660 | **partly** (R1-R3) → yes (parity-fix) | yes | **partly** (O1, O2) → yes (parity-fix) | yes | yes |

Odin also lacked a758771 (O4; ported in parity-fix). C now follows Zig main, privacy included.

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
