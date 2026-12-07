# vitals (Zig) vs vitals-rs (Rust) vs vitals-odin (Odin)

vitals-odin is a port of the Zig program to Odin. It reads and writes the
same chunks (FORMAT.md), speaks the same protocol (PROTOCOL.md) and takes the
same CLI and config keys. Zig, Rust and Odin daemons and
clients can be mixed freely. The port was written by Claude from the Zig
source, with the Rust port's notes (vitals-rs `docs/COMPARISON.md`) as a list
of Zig bugs not to copy. Treat the effort figures as indicative only.

By default `vitals-odin` reads `~/.config/vitals-odin/config.toml` (or
`$XDG_CONFIG_HOME/vitals-odin/config.toml`), keeps its data in
`~/.local/state/vitals-odin` and uses the socket `$XDG_RUNTIME_DIR/vitals-odin.sock`
(`sock` in the data directory when `XDG_RUNTIME_DIR` is unset), so its TUI
and CLI talk to the vitals-odin daemon rather than the Zig one. That config takes
the same keys as vitals; point `[api] listen` and every `[hosts]` entry at
port 7780 so the fleet view also reads vitals-odin daemons. `--config`,
`--socket` or `--host` reach another implementation. `daemon --listen
ADDR,...` (not in Zig, and not listed in `--help`, which matches Zig's) replaces
`[api] listen`; `--listen none` turns TCP off.

- Zig: theontho/vitals at 4b59f09 for the storage and protocol work. The TUI
  follows f6546f1 (privacy levels). Dumps were compared against a build of
  f6546f1.
- Odin: dev-2026-12 (709b1cf). On the Mac it comes from Homebrew. On the Linux
  hosts it is the release tarball, unpacked under `~/.local/opt`.

Hosts: **mac** is an M1 Pro laptop. **gpu-box** is a Ryzen 5 5600X with an
RTX 3090 running Arch, usually loaded by batch jobs. **nas** is a Ryzen 5 PRO
5350GE APU with ZFS.

## Headline

| | Zig 0.17.1 | Rust 1.96.1 | Odin dev-2026-12 |
|---|---|---|---|
| lines of code (`src/`, with tests) | 16 704 | 18 889 | 16 672 (883 of them tests and fuzzers) |
| unit tests | 59 | see vitals-rs | 21, plus a 3000-value float-format corpus test against Zig output |
| third-party dependencies | 0 | 5 crates | 0 (core: crc32, xz, json, posix; libc via `foreign import`) |
| clean release build, mac | about 15 s (ReleaseSafe) | 13 s (fat LTO) | 14.9 s (`-o:speed`), compiler peak 670 MB |
| clean debug build, mac | about 7 s | 1.9 s | 1.0 s, compiler peak 580 MB |
| release binary, mac | 1.02 MB | 1.05 MB | 1.28 MB (1.22 MB stripped) |
| release binary, Linux x86_64 | 1.28 MB | 1.41 MB | 1.67 MB (1.59 MB stripped) |
| daemon CPU over 60 s, gpu-box (1 s, jobs, NVML, RAPL) | 0.23% | | 0.18% |
| daemon CPU over 60 s, nas (1 s) | 0.083% | | 0.083% |
| daemon CPU over 60 s, mac (2 s) | 0.2–0.4% | | 0.18–0.2% |
| daemon RSS, gpu-box / nas / mac | 15.3 / 31.8 / 14.7–30 MB | | 15.5 / 30.4 / 11.1 MB |
| TUI idle on gpu-box, 120x40, 60 s | 0.09% CPU, 8.6 MB | | 0.10% CPU, 13.4 MB |
| chunk bytes for the same values | | byte-identical | byte-identical |
| panics in fuzzing (chunk decoder, 200 000 mutations) | 0 | 0 | 0 (26 517 decoded, 173 483 rejected) |
| panics in WAL fuzzing (20 000 mutated WALs, CRC-valid) | 0 at 4b59f09 (the overflow is fixed upstream) | 0 | 0 |

The CPU figures come from `/proc/PID/stat` on Linux (tick resolution 10 ms,
so ±0.017%) and from `ps` TIME on the Mac. Both daemons ran side by side over
the same 60 s. The Zig daemon on the Mac had just been restarted by another
agent, so its RSS was still settling. Earlier the same day it read 30 MB
against Odin's 11 MB.

## Interoperability (verified)

| check | result |
|---|---|
| Odin `recode` of every Zig chunk on mac (raw, 1m, 15m) | byte-identical |
| `import-host-telemetry` of the same synthetic archives (raw `.htz` and `.csv`, 1m and 15m `.htz`) | all 11 chunk files byte-identical |
| `fsck`, `status`, `summary`, `summary --json`, `export`, `jobs` from files, Zig vs Odin | identical output |
| the same commands as clients of the Zig daemons on mac, gpu-box and nas | identical output |
| Zig `export`, `summary`, `jobs` and TUI `--dump` against the installed Odin daemons (port 7780) | works; the series sets match the Zig daemons exactly (82 on gpu-box, 80 on nas, 57 on mac) |
| Odin TUI `--dump` vs Zig TUI `--dump`, run in parallel, digits and graph cells masked | 39 of 40 cases identical: btop at 160x50, 120x40, 80x24, 39x20 and 120x5, zoom 2, classic, jobs, privacy 2 and fleet, against 4 daemons. The odd one out was 1 s of clock skew between the two runs. The TUI fork also matched 64 cases with only the digits masked. |
| WAL handoff: Zig daemon, then Odin, then Zig on the same data dir | every sample is preserved |
| 3000 mutated chunks with valid CRCs through both `fsck`s, and `export` over them | identical reports and bodies |

## Memory safety

### What Odin checks

| bug class | Zig (ReleaseSafe) | Rust | Odin (`-o:speed`) |
|---|---|---|---|
| out-of-bounds index or slice | run-time panic | run-time panic | run-time panic: bounds checks stay on in optimised builds unless `-no-bounds-check` or `#no_bounds_check` is used |
| integer overflow | run-time panic | panic (overflow checks on) | **wraps silently**, with no check in any build mode |
| float to int out of range | **run-time panic** | saturates | **no check, unspecified result**: `i32(3e30)` gave 0 with `-o:speed` and 1 in a debug build. The port sends every value from a remote host, disk or config through saturating helpers. |
| use-after-free, dangling slices into freed arenas | not detected | compile-time error | not detected |
| data race (plug thread vs sampler) | not detected | compile-time error | not detected; the port uses `core:sync` atomics |
| leaked CF object or fd | not detected | RAII guards | not detected; `defer` at each site |
| unhandled error | compile error (`try`) | compile error (`Result`) | **not enforced**: a call such as `two()` that returns `(int, bool)` compiles as a bare statement unless the procedure is marked `@(require_results)` |
| uninitialised memory | `undefined` allowed | not expressible | zero-initialised by default; `---` opts out |
| invalid enum value from input | panic (`@enumFromInt`) | `TryFrom` | any value is accepted (`E(7)` prints as `BAD ENUM VALUE`); a `switch` on it matches no case |

Odin's one built-in run-time check is bounds checking. It stays on in
release builds, and in this port it was the guard that mattered: the decoders
index into untrusted bytes everywhere. Overflow is the opposite of Zig.
Integers wrap, which matches the WAL replay semantics Zig had to add later
(`+%=`). But nothing points out the places where wrapping is wrong. Every
counter delta, retention subtraction and E-core count had to be checked by
reading, against the list of Zig bugs that vitals-rs had already found.

### Zig bugs found while porting (not fixed in the Zig repo)

| # | bug | class | how found | still in f6546f1 |
|---|---|---|---|---|
| 1 | **A CRC-valid raw chunk whose series has scale 0, next to a chunk where the same name has scale 10, panics in `store.rescale`** with "integer part of floating point value out of bounds". `export --step 1` or `--step 2` hits it. `queryFiles` also serves daemon queries, so a corrupt chunk on disk can crash the Zig daemon on a client request. | float-to-int range, from disk | crafting chunks to cover the scale paths of `rescale` | yes |
| 2 | **`import-host-telemetry` panics on a value that does not fit after conversion** (`convert` in import.zig: `@intFromFloat(@round(real * scale))`). A CSV value of 9e18 in a `cpu/1` column, mapped to scale 10, is enough. | float-to-int range, from input | probing the ported `convert` | yes (import.zig:165) |
| 3 | **`--zoom 5` or higher panics** with "invalid enum value". | enum from user input | TUI port | yes |
| 4 | Labels are cut by byte count and then printed as UTF-8: the CPU model and frequency tag, disk labels, fleet host names and models, and the loading message. A multi-byte character at the cut produces invalid UTF-8 on the terminal. | text handling | TUI port | yes |
| 5 | The jobs view places " · jobs" using the host name's byte length, so it lands in the wrong column for non-ASCII host names. Odin copies this behaviour to keep the dumps identical. | text handling | TUI port | yes |
| 6 | `@intFromFloat` on config values such as `interval` or `fsync` panics for a huge value or NaN in `config.toml`. | float-to-int range, from config | config port | yes |
| 7 | `appendSummaries` (`jobs` from files) reads `done-*.jsonl` in `readdir` order, so the output order depends on the filesystem. | determinism | comparing outputs | yes |

The bugs listed in vitals-rs `COMPARISON.md` were avoided by construction:
- WAL replay and import deltas: replay wraps, and import uses a checked add
  and reports the file as `Corrupt`.
- E-core underflow: clamped.
- Remote float-to-int conversions: saturate.
- CFStrings: created once and released in `collector_destroy`.
- `sysctl` buffer: grows on `ENOMEM`.

### Bugs in the Odin port, and how they were found

- **Float formatting.** Zig's `{d}` prints the shortest round-trip digits in
  plain decimal, and `{d:.N}` rounds those shortest digits half-up. That is
  not the same as rounding the binary value. Odin's `fmt` has neither form,
  so `fmt_float` was written on top of `strconv.generic_ftoa` and checked
  against 3000 values printed by Zig. The Linux fork found the same issue for
  `f32` values: they have to go through 32-bit shortest digits before
  rounding.
- **Integer semantics.** Odin's `%%` is floor modulo, but integer division
  truncates, so `div_floor` had to be written for negative timestamps.
- **No crashes** in any fuzz run, any dump comparison, or interactive PTY runs
  through 9 sizes down to 10x3.

## C interop

| | Zig | Rust | Odin |
|---|---|---|---|
| declaring C functions | `extern fn` | `unsafe extern "C"` | `foreign import lib "system:c"` plus a `foreign lib { }` block; frameworks with `"system:CoreFoundation.framework"` |
| libc | `std.c` | `libc` crate | `core:sys/posix` (wide but incomplete: no `SIGWINCH`, `TIOCGWINSZ`, `flock` or `getifaddrs` on Darwin), plus your own `foreign` declarations |
| per-arch symbol names | `@extern` options | `#[link_name]` | `@(link_name = "getfsstat" when ODIN_ARCH == .arm64 else "getfsstat$INODE64")` |
| dlopen of NVML, IOReport and IOHID | `std.DynLib` | `dlsym` plus `transmute` | `core:dynlib.initialize_symbols` or `dlsym` into typed proc fields with `cast(^rawptr)&field` |
| struct layout | `extern struct` | `#[repr(C)]` | the C layout by default; `#assert(size_of(SmcKeyData) == 80)` |
| marking trusted code | none | `unsafe` blocks (118) | none; raw pointers, `transmute` and multi-pointers are ordinary code |
| visibility of a `foreign import` | n/a | n/a | **file-scoped**: each file that calls libc needs its own import |

Odin's C interop is as direct as Zig's, and shorter to write than Rust's.
Calling conventions, C strings (`cstring`) and C layout are the defaults.
Like Zig, nothing marks or fences the trusted code.

## Language friction (Odin)

- **One flat package.** Every file in `src/` shares one namespace. Two forks
  wrote an `info_get` each; the clash only showed at merge. File-private
  declarations (`@(private = "file")`) and prefixes keep it manageable, but a
  Zig-style `@import("x.zig")` namespace per file would have been simpler.
- **`or_return` needs named results.** Every procedure that propagates a
  `(value, ok)` failure has to be given named returns, which changes its
  signature.
- **No `orelse` or labelled block expressions.** Fallback chains such as
  `a orelse b orelse default` and Zig's `blk: { ... break :blk v }` become
  nested `if`s or helper procedures.
- **No `@splat` or comptime struct defaults from calls.** Arrays defaulting
  to `-1` or `NaN` need constructors. Globals cannot be initialised by calling
  a procedure that needs a context, so the default theme is a `"contextless"`
  procedure.
- **Allocators by value.** An arena embedded in a struct breaks when the
  struct moves, because the allocator points at the old address. The TUI
  host cache had to use heap pointers.
- **Results must be handled.** `vmem.arena_init_growing` and others are
  `@(require_results)`, so they need a `_ =` when the error is irrelevant.
  It's mild friction, but useful.
- **Shell quirk, not Odin:** in zsh, `$h:path` in an rsync target is read as
  a history modifier. One fork's first rsync copied into the worktree.
- **Fast compiler, slow optimiser.** Debug builds take 1 s. `-o:speed` takes
  15 s, all of it in one LLVM thread, about the same as Zig ReleaseSafe. A
  debug build of the TUI costs about 5× the CPU of a release build.

### Where Odin is better

- The easiest port of the three for a C-style program: slices, `defer`,
  multiple returns, `#+build` file tags and direct C calls match Zig's model
  without lifetimes or `unsafe`.
- Bounds checks stay on in optimised builds with no extra flag, and memory
  is zeroed by default.
- The core library covered every need (CRC32, xz, JSON, posix, arenas,
  testing), and the language and core library had no breaking changes during
  the port.
- Integer wrap is the default, so the WAL replay semantics come for free.
- Fastest debug builds of the three (1.0 s).

### Where Odin is worse

- No overflow detection at all, and float-to-int conversion has no defined
  saturation. Safety at the arithmetic level is entirely by review.
- Errors are not forced to be handled the way Zig's `try` and Rust's
  `Result` force it.
- There is no `unsafe` boundary or ownership model. Use-after-free and data
  races are as undetected as in Zig.
- Larger binaries: 1.28 MB vs 1.02 MB on mac, and 1.67 vs 1.28 MB on Linux.
  Part of the difference is `fmt`, `strconv` and the runtime type info that
  Odin always links in.
- Higher compiler memory (580–670 MB peak).
- Pre-1.0 with monthly `dev-YYYY-MM` releases. `core:sys/posix` gaps on
  Darwin need hand-written `foreign` declarations.

## Effort

About 160 tool calls in the coordinating session, plus three parallel forks:
- macOS collector and filesystems: 39 tool calls, 99k tokens.
- Linux collector, NVML, RAPL, jobs and plug: 61 tool calls, 190k tokens.
- TUI: 58 tool calls, 328k tokens.

That's about 320 tool calls and roughly 2.5 hours of wall time. As with
vitals-rs, a port of a working program with a written spec is much less work
than the original.

## Feature gap

- Not exercised: per-job GPU memory and SM use (no GPU job ran during the
  test), restoring job totals from `live.state` after a restart, and Tasmota
  and Shelly Gen1 plugs. The code paths are ported.
