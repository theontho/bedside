# testlangs: the frozen comparison set

vitals was written first in Zig and then ported to ten languages, so that
one could be chosen on measurements rather than taste. The comparison is
[docs/SHOOTOUT.md](../docs/SHOOTOUT.md); Rust won and now lives at the
repository root as `vitals`. This directory keeps the other ten:

- **zig/**: the original implementation and the parity reference until the
  decision. It also builds `vitals-rapl`, the RAPL helper the ports use;
  bedside has its own, `bedside-rapl`, written in Rust.
- the ports to **C, C++, Odin, Go, Nim, Swift, Objective-C, Python and
  TypeScript**;
- ports added after the decision, on 10 December 2026, to widen the
  comparison: **Java, C#, Kotlin (Native and JVM, one codebase) and Common
  Lisp (SBCL)**. They were written to the same rules and pass the same
  parity run against Zig.

**They are not maintained.** They get no new features and no parity
upkeep, and they will fall behind vitals. None of them is installed by
default: only `vitals` is. Build and run them from their own directories
(each port's README still has its install notes, from the shootout).
They are kept so that the shootout can be reproduced and its numbers checked, and they must still
build and pass their own unit tests (the `testlangs` CI workflow).

All of them share the on-disk format and wire protocol in
[docs/](../docs/FORMAT.md), so any TUI reads any daemon. Each one defaults to
its own config (`~/.config/vitals-<impl>/config.toml`), data
(`~/.local/state/vitals-<impl>`) and socket
(`$XDG_RUNTIME_DIR/vitals-<impl>.sock`, else `sock` in the data dir), so it
can run beside vitals. Zig's default TCP port is 7788.

In the documents written before the decision (each port's README and
docs/COMPARISON.md, the shootout and the parity report), "vitals-rs" is
today's `vitals`, and "vitals" or "vitals (Zig)" meaning the Zig build is
today's `vitals-zig`. Paths there are repository paths from the root, now
under `testlangs/`.

## Building

Run each from its directory, `testlangs/<dir>`. Each port's README has the
toolchain versions, install steps and service files.

| dir | language | binary | build | unit tests |
|---|---|---|---|---|
| `zig/` | Zig 0.17.1 | `vitals-zig` | `zig build -Drelease` (zig-out/bin) | `zig build test` |
| `rust/` | Rust (frozen at a2ba840, the shootout's Rust) | `vitals-rs` | `cargo build --release` (target/release) | `cargo test` |
| `c/` | C | `vitals-c` | `make` | `make test` |
| `cpp/` | C++ | `vitals-cpp` | `make -j4` | `make test` |
| `odin/` | Odin | `vitals-odin` | `./build.sh` | `./build.sh test` |
| `go/` | Go | `vitals-go` | `go build -o build/vitals-go ./cmd/vitals-go` | `go test ./...` |
| `nim/` | Nim | `vitals-nim` | `./build.sh` | `./build.sh test` |
| `swift/` | Swift | `vitals-swift` | `swift build -c release` | `swift test` |
| `objc/` | Objective-C | `vitals-objc` | `make` (GNUstep on Linux, see objc/README.md) | `make test` |
| `python/` | Python (stdlib only) | `vitals-py` | none (`PYTHONPATH=. python3 -m vitals_py`) | `python3 -m unittest discover -s tests -t .` |
| `ts/` | TypeScript (Bun) | `vitals-ts` | `bun install && ./build.sh` | `bun test` |
| `java/` | Java (JDK 27, java.base + FFM) | `vitals-java` | `./build.sh` (build/) | `./build.sh test` |
| `csharp/` | C# (.NET 10, NativeAOT) | `vitals-cs` | `dotnet publish src/vitals-cs.csproj -c Release -p:Aot=true -o build` | `dotnet run --project tests` |
| `kotlin/` | Kotlin 2.5 (Multiplatform: Native and JVM) | `vitals-kt`, `vitals-ktjvm` | `./gradlew` (see kotlin/README.md) | `./gradlew jvmTest macosArm64Test` (or `linuxX64Test`) |
| `lisp/` | Common Lisp (SBCL 2.6) | `vitals-lisp` | `./build.sh` (build/) | `./build.sh test` |
| `python/original/` | Python, the first monitor (no daemon) | `vitals-legacy` | none | none |

`parity/run.sh` (the parity harness, kept here with the implementations it
checks) compares any of them with the Zig reference, installed or straight
from the build directory, e.g.
`parity/run.sh --quick testlangs/zig/zig-out/bin/vitals-zig testlangs/c/build/vitals-c`
from the repository root as `testlangs/parity/run.sh`. Its history is in
[docs/PARITY.md](../docs/PARITY.md).
