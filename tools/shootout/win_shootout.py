#!/usr/bin/env python3
"""Native Windows shootout benchmark runner for bedside and its language ports.

Runs natively on Windows Python 3.13+ using Win32 process APIs (kernel32/psapi)
with zero external Python dependencies and zero WSL2 usage.

Benchmarks one or more native Windows executables/launchers:
  1. Side-by-side idle daemons with scratch data dirs & native Windows IPC (--socket):
     samples CPU % (mean and sub-window min-max), WorkingSet MB, PrivateMemory MB
     across each daemon and its descendant processes.
  2. CLI latencies against each running scratch daemon:
     status, --dump 160x48, export --since <S> --csv, summary --since <S>, fsck
     (wall ms median/min/max, process CPU ms, peak WorkingSet MB, output bytes).
  3. Binary file size (bytes, KiB, MiB).
  4. Clean and no-op release build times using isolated compiler cache directories
     and toolchains from tools/shootout/win-toolchains.json.
  5. Writes CSV files and a Markdown summary report (summary.md).

Examples:
    python tools/shootout/win_shootout.py --out-dir out --window 15 --latency-runs 5
    python tools/shootout/win_shootout.py --targets-json targets.json --out-dir out
    python tools/shootout/win_shootout.py ^
        --target bedside=target\\release\\bedside.exe ^
        --build "bedside=cargo build --release --offline --bin bedside" ^
        --out-dir out --window 30
"""
from __future__ import annotations

import argparse
import collections
import csv
import ctypes
from ctypes import wintypes
import dataclasses
import datetime
import json
import os
import platform
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

# ---------------------------------------------------------------------------
# Win32 process metrics & process-tree helpers (stdlib ctypes only, no WSL2)
# ---------------------------------------------------------------------------

if sys.platform != "win32":
    raise SystemExit("win_shootout.py requires native Windows Python (sys.platform == 'win32').")

PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
PROCESS_VM_READ = 0x0010
PROCESS_TERMINATE = 0x0001
TH32CS_SNAPPROCESS = 0x00000002
INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value
CREATE_NEW_PROCESS_GROUP = 0x00000200
CREATE_NO_WINDOW = 0x08000000


class FILETIME(ctypes.Structure):
    _fields_ = [
        ("dwLowDateTime", wintypes.DWORD),
        ("dwHighDateTime", wintypes.DWORD),
    ]


class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("PageFaultCount", wintypes.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("cntUsage", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("th32DefaultHeapID", ctypes.c_size_t),
        ("th32ModuleID", wintypes.DWORD),
        ("cntThreads", wintypes.DWORD),
        ("th32ParentProcessID", wintypes.DWORD),
        ("pcPriClassBase", wintypes.LONG),
        ("dwFlags", wintypes.DWORD),
        ("szExeFile", wintypes.WCHAR * 260),
    ]


_kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

_kernel32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
_kernel32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE

_kernel32.Process32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
_kernel32.Process32FirstW.restype = wintypes.BOOL

_kernel32.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
_kernel32.Process32NextW.restype = wintypes.BOOL

_kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
_kernel32.OpenProcess.restype = wintypes.HANDLE

_kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
_kernel32.CloseHandle.restype = wintypes.BOOL

_kernel32.GetProcessTimes.argtypes = [
    wintypes.HANDLE,
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
]
_kernel32.GetProcessTimes.restype = wintypes.BOOL

_kernel32.TerminateProcess.argtypes = [wintypes.HANDLE, wintypes.UINT]
_kernel32.TerminateProcess.restype = wintypes.BOOL

try:
    _get_process_memory_info = _kernel32.K32GetProcessMemoryInfo
except AttributeError:
    _psapi = ctypes.WinDLL("psapi", use_last_error=True)
    _get_process_memory_info = _psapi.GetProcessMemoryInfo

_get_process_memory_info.argtypes = [
    wintypes.HANDLE,
    ctypes.POINTER(PROCESS_MEMORY_COUNTERS_EX),
    wintypes.DWORD,
]
_get_process_memory_info.restype = wintypes.BOOL


def _filetime_to_seconds(ft: FILETIME) -> float:
    ticks = (ft.dwHighDateTime << 32) | ft.dwLowDateTime
    return ticks / 10_000_000.0


@dataclasses.dataclass
class ProcMetrics:
    cpu_s: float
    working_set_bytes: int
    private_bytes: int
    peak_ws_bytes: int


def query_handle_metrics(handle: int) -> ProcMetrics | None:
    """Query CPU time and memory counters for an open Win32 process HANDLE."""
    if not handle:
        return None
    creation = FILETIME()
    exit_ft = FILETIME()
    kernel = FILETIME()
    user = FILETIME()
    if not _kernel32.GetProcessTimes(
        handle,
        ctypes.byref(creation),
        ctypes.byref(exit_ft),
        ctypes.byref(kernel),
        ctypes.byref(user),
    ):
        return None
    cpu_s = _filetime_to_seconds(kernel) + _filetime_to_seconds(user)

    pmc = PROCESS_MEMORY_COUNTERS_EX()
    pmc.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS_EX)
    ws = 0
    priv = 0
    peak_ws = 0
    if _get_process_memory_info(handle, ctypes.byref(pmc), pmc.cb):
        ws = int(pmc.WorkingSetSize)
        priv = int(pmc.PrivateUsage)
        peak_ws = int(pmc.PeakWorkingSetSize)
    return ProcMetrics(
        cpu_s=cpu_s,
        working_set_bytes=ws,
        private_bytes=priv,
        peak_ws_bytes=peak_ws,
    )


def query_pid_metrics(pid: int) -> ProcMetrics | None:
    """Query Win32 CPU time and WorkingSet/PrivateMemory for a PID."""
    h = _kernel32.OpenProcess(
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid
    )
    if not h:
        h = _kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not h:
        return None
    try:
        return query_handle_metrics(h)
    finally:
        _kernel32.CloseHandle(h)


def snapshot_process_tree(exclude_names: frozenset[str] = frozenset()) -> dict[int, int]:
    """Return {pid: ppid} for all running Windows processes via Toolhelp32."""
    snap = _kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap == INVALID_HANDLE_VALUE:
        return {}
    try:
        entry = PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        out: dict[int, int] = {}
        if _kernel32.Process32FirstW(snap, ctypes.byref(entry)):
            while True:
                exe = str(entry.szExeFile).lower()
                if exe not in exclude_names:
                    out[int(entry.th32ProcessID)] = int(entry.th32ParentProcessID)
                if not _kernel32.Process32NextW(snap, ctypes.byref(entry)):
                    break
        return out
    finally:
        _kernel32.CloseHandle(snap)


def descendants_of(root_pid: int, tree: dict[int, int]) -> list[int]:
    """Return [root_pid, ...all descendant pids] present in `tree`."""
    if root_pid not in tree:
        return []
    children_by_parent: dict[int, list[int]] = collections.defaultdict(list)
    for pid, ppid in tree.items():
        if pid != ppid:
            children_by_parent[ppid].append(pid)
    result: list[int] = []
    stack = [root_pid]
    seen: set[int] = set()
    while stack:
        p = stack.pop()
        if p in seen:
            continue
        seen.add(p)
        result.append(p)
        stack.extend(children_by_parent.get(p, ()))
    return result


def terminate_process_tree(pid: int) -> None:
    """Forcefully terminate a process and all its descendants on Windows."""
    tree = snapshot_process_tree()
    pids = descendants_of(pid, tree)
    # Terminate children before parent
    for p in reversed(pids):
        h = _kernel32.OpenProcess(PROCESS_TERMINATE, False, p)
        if h:
            try:
                _kernel32.TerminateProcess(h, 1)
            finally:
                _kernel32.CloseHandle(h)
    # Fallback via taskkill if root is still alive
    if pid in snapshot_process_tree():
        try:
            subprocess.run(
                ["taskkill", "/PID", str(pid), "/T", "/F"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
                creationflags=CREATE_NO_WINDOW,
            )
        except Exception:
            pass


# ---------------------------------------------------------------------------
# Toolchain environment & target configuration
# ---------------------------------------------------------------------------

def load_toolchain_env(toolchains_json: Path | None) -> dict[str, str]:
    """Build an environment dict with native Windows toolchains from win-toolchains.json."""
    env = os.environ.copy()
    env.setdefault("PYTHONUTF8", "1")
    if not toolchains_json or not toolchains_json.is_file():
        return env
    try:
        data = json.loads(toolchains_json.read_text(encoding="utf-8"))
    except Exception:
        return env

    for k, v in (data.get("env_vars") or {}).items():
        if isinstance(v, str):
            env[k] = os.path.expandvars(v)

    existing = [p for p in env.get("PATH", "").split(";") if p]
    existing_norm = {p.rstrip("\\").lower() for p in existing}
    prepend: list[str] = []
    for raw in data.get("path_entries") or []:
        if not isinstance(raw, str):
            continue
        expanded = os.path.expandvars(raw)
        if os.path.isdir(expanded) and expanded.rstrip("\\").lower() not in existing_norm:
            prepend.append(expanded)
            existing_norm.add(expanded.rstrip("\\").lower())
    if prepend:
        env["PATH"] = ";".join(prepend + existing)
    return env


def parse_cmd_string(raw: str) -> list[str]:
    """Parse a Windows command/launcher string into argv tokens."""
    stripped = raw.strip()
    if not stripped:
        return []
    # If the whole string is an existing file path (e.g. path with spaces), keep it as one token.
    if os.path.exists(stripped):
        return [stripped]
    parts = shlex.split(stripped, posix=False)
    cleaned: list[str] = []
    for p in parts:
        if len(p) >= 2 and ((p[0] == '"' and p[-1] == '"') or (p[0] == "'" and p[-1] == "'")):
            cleaned.append(p[1:-1])
        else:
            cleaned.append(p)
    return cleaned


@dataclasses.dataclass
class TargetSpec:
    name: str
    cmd: list[str]
    binary_path: str | None = None
    build_cmd: str | None = None
    clean_cmd: str | None = None
    build_cwd: str | None = None
    socket_style: str = "pipe"
    env: dict[str, str] = dataclasses.field(default_factory=dict)
    notes: str = ""

    def resolved_binary(self, repo_root: Path) -> Path | None:
        if self.binary_path == "":
            return None
        cand = self.binary_path or (self.cmd[0] if self.cmd else None)
        if not cand:
            return None
        p = Path(cand)
        if not p.is_absolute():
            p = repo_root / p
        if p.is_file():
            return p
        which = shutil.which(cand)
        return Path(which) if which else p

    def target_env(self, base_env: dict[str, str], repo_root: Path, cache_dir: Path | None = None) -> dict[str, str]:
        if not self.env:
            return base_env
        merged = base_env.copy()
        for k, v in self.env.items():
            val = v.replace("{repo_root}", str(repo_root))
            if cache_dir is not None:
                val = val.replace("{cache_dir}", str(cache_dir))
            merged[k] = os.path.expandvars(val)
        return merged


def default_all_targets(repo_root: Path) -> list[TargetSpec]:
    """Return all 15 native Windows shootout targets (root bedside + 14 language ports)."""
    return [
        TargetSpec(
            name="bedside",
            cmd=[str(repo_root / "target" / "release" / "bedside.exe")],
            binary_path="target/release/bedside.exe",
            build_cmd="cargo build --release --offline --bin bedside",
            build_cwd=".",
            socket_style="pipe",
            notes="Root Rust (bedside)",
        ),
        TargetSpec(
            name="rust",
            cmd=[str(repo_root / "testlangs" / "rust" / "target" / "release" / "vitals-rs.exe")],
            binary_path="testlangs/rust/target/release/vitals-rs.exe",
            build_cmd="cargo build --release --offline",
            build_cwd="testlangs/rust",
            socket_style="pipe",
            notes="Frozen Rust port",
        ),
        TargetSpec(
            name="zig",
            cmd=[str(repo_root / "testlangs" / "zig" / "zig-out" / "bin" / "vitals-zig.exe")],
            binary_path="testlangs/zig/zig-out/bin/vitals-zig.exe",
            build_cmd='zig build -Drelease --prefix "{cache_dir}\\zig-out"',
            build_cwd="testlangs/zig",
            socket_style="pipe",
            notes="Zig 0.17.1",
        ),
        TargetSpec(
            name="c",
            cmd=[str(repo_root / "testlangs" / "c" / "build" / "vitals-c.exe")],
            binary_path="testlangs/c/build/vitals-c.exe",
            clean_cmd="powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File build.ps1 -Target clean",
            build_cmd="powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File build.ps1 -Target release",
            build_cwd="testlangs/c",
            socket_style="pipe",
            notes="C17 via zig cc",
        ),
        TargetSpec(
            name="cpp",
            cmd=[str(repo_root / "testlangs" / "cpp" / "build" / "vitals-cpp.exe")],
            binary_path="testlangs/cpp/build/vitals-cpp.exe",
            clean_cmd="mingw32-make clean",
            build_cmd="mingw32-make -j4 build/vitals-cpp.exe",
            build_cwd="testlangs/cpp",
            socket_style="pipe",
            notes="C++23 via zig c++",
        ),
        TargetSpec(
            name="go",
            cmd=[str(repo_root / "testlangs" / "go" / "build" / "vitals-go.exe")],
            binary_path="testlangs/go/build/vitals-go.exe",
            build_cmd='go build -o "{cache_dir}\\vitals-go.exe" ./cmd/vitals-go',
            build_cwd="testlangs/go",
            socket_style="pipe",
            notes="Go 1.27.5",
        ),
        TargetSpec(
            name="odin",
            cmd=[str(repo_root / "testlangs" / "odin" / "build" / "vitals-odin.exe")],
            binary_path="testlangs/odin/build/vitals-odin.exe",
            clean_cmd="powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File build.ps1 -Target clean",
            build_cmd="powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File build.ps1 -Target release",
            build_cwd="testlangs/odin",
            socket_style="pipe",
            notes="Odin + lld-link",
        ),
        TargetSpec(
            name="nim",
            cmd=[str(repo_root / "testlangs" / "nim" / "build" / "vitals-nim.exe")],
            binary_path="testlangs/nim/build/vitals-nim.exe",
            build_cmd='nim c --hints:off --parallelBuild:4 --mm:orc --cc:gcc -d:release --nimcache:"{cache_dir}\\nimcache" -o:"{cache_dir}\\vitals-nim.exe" src/vitals.nim',
            build_cwd="testlangs/nim",
            socket_style="pipe",
            notes="Nim 2.4.2 + MinGW gcc",
        ),
        TargetSpec(
            name="csharp",
            cmd=[str(repo_root / "testlangs" / "csharp" / "src" / "bin" / "Release" / "net10.0" / "publish" / "vitals-cs.exe")],
            binary_path="testlangs/csharp/src/bin/Release/net10.0/publish/vitals-cs.exe",
            clean_cmd="dotnet clean src/vitals-cs.csproj -c Release -v minimal",
            build_cmd="dotnet publish src/vitals-cs.csproj -c Release -v minimal",
            build_cwd="testlangs/csharp",
            socket_style="pipe",
            notes=".NET 10 apphost (IsAotCompatible)",
        ),
        TargetSpec(
            name="java",
            cmd=[str(repo_root / "testlangs" / "java" / "build" / "vitals-java.cmd")],
            binary_path="testlangs/java/build/vitals-java.jar",
            build_cmd="powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File build.ps1",
            build_cwd="testlangs/java",
            socket_style="pipe",
            notes="Temurin JDK 27 + AOT cache",
        ),
        TargetSpec(
            name="kotlin-jvm",
            cmd=[str(repo_root / "testlangs" / "kotlin" / "bin" / "vitals-ktjvm.cmd")],
            binary_path="testlangs/kotlin/build/ktjvm/vitals-ktjvm.jar",
            clean_cmd="gradlew.bat clean",
            build_cmd="gradlew.bat ktjvmJar ktjvmAot",
            build_cwd="testlangs/kotlin",
            socket_style="path",
            notes="Kotlin/JVM (JDK 27 + AOT, AF_UNIX)",
        ),
        TargetSpec(
            name="kotlin-native",
            cmd=[str(repo_root / "testlangs" / "kotlin" / "build" / "bin" / "mingwX64" / "releaseExecutable" / "vitals-kt.exe")],
            binary_path="testlangs/kotlin/build/bin/mingwX64/releaseExecutable/vitals-kt.exe",
            build_cmd="gradlew.bat linkReleaseExecutableMingwX64",
            build_cwd="testlangs/kotlin",
            socket_style="path",
            notes="Kotlin/Native mingwX64 (AF_UNIX)",
        ),
        TargetSpec(
            name="ts",
            cmd=[str(repo_root / "testlangs" / "ts" / "dist" / "vitals-ts.exe")],
            binary_path="testlangs/ts/dist/vitals-ts.exe",
            build_cmd='bun build --compile --minify --target=bun-windows-x64 src/main.ts --outfile "{cache_dir}\\vitals-ts.exe"',
            build_cwd="testlangs/ts",
            socket_style="pipe",
            notes="TypeScript / Bun 1.4.5",
        ),
        TargetSpec(
            name="lisp",
            cmd=[str(repo_root / "testlangs" / "lisp" / "build" / "vitals-lisp.exe")],
            binary_path="testlangs/lisp/build/vitals-lisp.exe",
            build_cmd="powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File build.ps1 -Target release",
            build_cwd="testlangs/lisp",
            socket_style="pipe",
            env={"BUILD_DIR": "{cache_dir}\\build"},
            notes="SBCL 2.6.11 standalone image",
        ),
        TargetSpec(
            name="python",
            cmd=[sys.executable, "-m", "vitals_py"],
            binary_path="",
            build_cmd=None,
            build_cwd="testlangs/python",
            socket_style="pipe",
            env={"PYTHONPATH": "{repo_root}\\testlangs\\python"},
            notes="Python 3.13.14 (interpreted)",
        ),
    ]


def load_targets(args: argparse.Namespace, repo_root: Path) -> list[TargetSpec]:
    targets: dict[str, TargetSpec] = {}

    if args.all:
        for spec in default_all_targets(repo_root):
            targets[spec.name] = spec

    if args.targets_json:
        raw = json.loads(Path(args.targets_json).read_text(encoding="utf-8"))
        entries = raw["targets"] if isinstance(raw, dict) and "targets" in raw else raw
        if not isinstance(entries, list):
            raise SystemExit("--targets-json must contain a list or {'targets': [...]}")
        for item in entries:
            name = str(item["name"])
            cmd_val = item["cmd"]
            cmd = [str(x) for x in cmd_val] if isinstance(cmd_val, list) else parse_cmd_string(str(cmd_val))
            targets[name] = TargetSpec(
                name=name,
                cmd=cmd,
                binary_path=item.get("binary_path"),
                build_cmd=item.get("build_cmd"),
                clean_cmd=item.get("clean_cmd"),
                build_cwd=item.get("build_cwd"),
                socket_style=str(item.get("socket_style") or args.socket_style),
                env=dict(item.get("env") or {}),
                notes=str(item.get("notes") or ""),
            )

    for spec in args.target or []:
        if "=" not in spec:
            raise SystemExit(f"Invalid --target '{spec}': expected NAME=CMD_OR_PATH")
        name, rhs = spec.split("=", 1)
        name = name.strip()
        cmd = parse_cmd_string(rhs)
        if not name or not cmd:
            raise SystemExit(f"Invalid --target '{spec}': empty name or command")
        targets[name] = TargetSpec(name=name, cmd=cmd, socket_style=args.socket_style)

    if not targets:
        default_bin = repo_root / "target" / "release" / "bedside.exe"
        targets["bedside"] = TargetSpec(
            name="bedside",
            cmd=[str(default_bin)],
            binary_path=str(default_bin),
            build_cmd="cargo build --release --offline --bin bedside",
            build_cwd=str(repo_root),
            socket_style=args.socket_style,
        )

    for spec in args.binary or []:
        if "=" not in spec:
            raise SystemExit(f"Invalid --binary '{spec}': expected NAME=PATH")
        name, path = spec.split("=", 1)
        if name not in targets:
            raise SystemExit(f"--binary references unknown target '{name}'")
        targets[name].binary_path = path.strip()

    for spec in args.build or []:
        if "=" not in spec:
            raise SystemExit(f"Invalid --build '{spec}': expected NAME=CMD")
        name, cmd_str = spec.split("=", 1)
        if name not in targets:
            raise SystemExit(f"--build references unknown target '{name}'")
        targets[name].build_cmd = cmd_str.strip()

    for spec in args.build_cwd or []:
        if "=" not in spec:
            raise SystemExit(f"Invalid --build-cwd '{spec}': expected NAME=DIR")
        name, cwd_str = spec.split("=", 1)
        if name not in targets:
            raise SystemExit(f"--build-cwd references unknown target '{name}'")
        targets[name].build_cwd = cwd_str.strip()

    if args.only:
        wanted = [x.strip() for x in args.only.split(",") if x.strip()]
        missing = [x for x in wanted if x not in targets]
        if missing:
            raise SystemExit(f"--only references unknown target(s): {', '.join(missing)}")
        return [targets[x] for x in wanted]

    return list(targets.values())


# ---------------------------------------------------------------------------
# Side-by-side daemon management
# ---------------------------------------------------------------------------

@dataclasses.dataclass
class RunningDaemon:
    spec: TargetSpec
    data_dir: Path
    socket_addr: str
    log_path: Path
    proc: subprocess.Popen[bytes]
    log_fp: Any
    ready: bool = False
    startup_s: float | None = None


def resolve_cmd(cmd: list[str], repo_root: Path) -> list[str]:
    if not cmd:
        return cmd
    first = Path(cmd[0])
    if not first.is_absolute() and (repo_root / first).is_file():
        return [str(repo_root / first), *cmd[1:]]
    return list(cmd)


def csv_name(out_dir: Path, base: str, suffix: str) -> Path:
    if suffix:
        mapping = {
            "idle_samples": f"idle-samples{suffix}.csv",
            "idle_summary": f"idle{suffix}.csv",
            "latency_runs": f"latency-runs{suffix}.csv",
            "latency_summary": f"latency{suffix}.csv",
            "binary_sizes": f"binaries{suffix}.csv",
            "build_times": f"builds{suffix}.csv",
            "parity_summary": f"parity{suffix}.csv",
        }
        return out_dir / mapping[base]
    return out_dir / f"{base}.csv"


def make_socket_addr(spec: TargetSpec, scratch_root: Path, run_id: str) -> str:
    safe = "".join(c if c.isalnum() or c in "-_" else "_" for c in spec.name)
    if spec.socket_style == "path":
        # Keep AF_UNIX sun_path comfortably under the 108-byte WinSock2 limit.
        return str(scratch_root / f"s-{safe}.sock")
    return rf"\\.\pipe\bedside-shootout-{run_id}-{safe}"


def start_daemons(
    targets: list[TargetSpec],
    scratch_root: Path,
    empty_cfg: Path,
    repo_root: Path,
    env: dict[str, str],
    startup_timeout: float,
    warmup: float,
) -> list[RunningDaemon]:
    run_id = f"{os.getpid()}-{int(time.time())}"
    daemons: list[RunningDaemon] = []

    for spec in targets:
        d_dir = scratch_root / "daemons" / spec.name
        data_dir = d_dir / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        sock = make_socket_addr(spec, scratch_root, run_id)
        if spec.socket_style == "path":
            try:
                Path(sock).unlink(missing_ok=True)
            except OSError:
                pass
        log_path = d_dir / "daemon.log"
        log_fp = open(log_path, "wb")
        t_env = spec.target_env(env, repo_root)
        argv = [
            *resolve_cmd(spec.cmd, repo_root),
            "--config",
            str(empty_cfg),
            "daemon",
            "--data",
            str(data_dir),
            "--socket",
            sock,
        ]
        proc = subprocess.Popen(
            argv,
            cwd=str(repo_root),
            env=t_env,
            stdin=subprocess.DEVNULL,
            stdout=log_fp,
            stderr=subprocess.STDOUT,
            creationflags=CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
        )
        daemons.append(
            RunningDaemon(
                spec=spec,
                data_dir=data_dir,
                socket_addr=sock,
                log_path=log_path,
                proc=proc,
                log_fp=log_fp,
            )
        )

    # Wait for all daemons to answer `status` concurrently.
    t_start = time.perf_counter()
    deadline = t_start + startup_timeout
    while time.perf_counter() < deadline:
        pending = [d for d in daemons if not d.ready and d.proc.poll() is None]
        if not pending:
            break
        for d in pending:
            t_env = d.spec.target_env(env, repo_root)
            status_cmd = [
                *resolve_cmd(d.spec.cmd, repo_root),
                "--config",
                str(empty_cfg),
                "--data",
                str(d.data_dir),
                "--socket",
                d.socket_addr,
                "status",
            ]
            try:
                res = subprocess.run(
                    status_cmd,
                    cwd=str(repo_root),
                    env=t_env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=5.0,
                    creationflags=CREATE_NO_WINDOW,
                )
                if res.returncode == 0:
                    d.ready = True
                    d.startup_s = time.perf_counter() - t_start
            except Exception:
                pass
        if any(not d.ready and d.proc.poll() is None for d in daemons):
            time.sleep(0.25)

    if warmup > 0 and any(d.ready for d in daemons):
        time.sleep(warmup)

    return daemons


def stop_daemons(daemons: list[RunningDaemon]) -> None:
    for d in daemons:
        try:
            if d.proc.poll() is None:
                terminate_process_tree(d.proc.pid)
                try:
                    d.proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    pass
        finally:
            try:
                d.log_fp.close()
            except Exception:
                pass


# ---------------------------------------------------------------------------
# Phase 1: Idle daemon CPU % and WorkingSet / PrivateMemory MB sampling
# ---------------------------------------------------------------------------

def sample_idle_daemons(
    daemons: list[RunningDaemon],
    duration_s: float,
    interval_s: float,
    subwindows: int,
    out_dir: Path,
    csv_suffix: str = "",
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Sample all running daemons side-by-side over `duration_s`."""
    raw_rows: list[dict[str, Any]] = []
    ready_daemons = [d for d in daemons if d.ready and d.proc.poll() is None]
    if not ready_daemons:
        return raw_rows, []

    t0 = time.monotonic()
    sample_idx = 0
    while True:
        now = time.monotonic()
        rel_t = now - t0
        tree = snapshot_process_tree(exclude_names=frozenset({"conhost.exe"}))
        for d in ready_daemons:
            pids = descendants_of(d.proc.pid, tree)
            for pid in pids:
                m = query_pid_metrics(pid)
                if m is None:
                    continue
                raw_rows.append(
                    {
                        "t_s": round(rel_t, 3),
                        "target": d.spec.name,
                        "pid": pid,
                        "is_root": 1 if pid == d.proc.pid else 0,
                        "cpu_s": round(m.cpu_s, 6),
                        "working_set_mb": round(m.working_set_bytes / (1024 * 1024), 3),
                        "private_mb": round(m.private_bytes / (1024 * 1024), 3),
                        "peak_ws_mb": round(m.peak_ws_bytes / (1024 * 1024), 3),
                    }
                )
        sample_idx += 1
        if rel_t >= duration_s and sample_idx >= 2:
            break
        nxt = t0 + sample_idx * interval_s
        sleep_for = max(0.0, nxt - time.monotonic())
        if sleep_for > 0:
            time.sleep(sleep_for)

    # Summarize per target
    summary_rows: list[dict[str, Any]] = []
    by_target: dict[str, list[dict[str, Any]]] = collections.defaultdict(list)
    for r in raw_rows:
        by_target[r["target"]].append(r)

    for d in daemons:
        rows = by_target.get(d.spec.name, [])
        times = sorted({r["t_s"] for r in rows})
        if len(times) < 2:
            summary_rows.append(
                {
                    "target": d.spec.name,
                    "status": "not_ready" if not d.ready else "insufficient_samples",
                    "cpu_pct": "",
                    "cpu_pct_min": "",
                    "cpu_pct_max": "",
                    "ws_mb_mean": "",
                    "ws_mb_max": "",
                    "private_mb_mean": "",
                    "private_mb_max": "",
                    "pids": 0,
                    "seconds": 0.0,
                    "samples": len(times),
                }
            )
            continue

        t_start, t_end = times[0], times[-1]
        span = t_end - t_start
        cpu_by_pid: dict[int, dict[float, float]] = collections.defaultdict(dict)
        ws_by_t: dict[float, float] = collections.defaultdict(float)
        priv_by_t: dict[float, float] = collections.defaultdict(float)
        pids_seen: set[int] = set()

        for r in rows:
            t = r["t_s"]
            pid = r["pid"]
            pids_seen.add(pid)
            cpu_by_pid[pid][t] = r["cpu_s"]
            ws_by_t[t] += r["working_set_mb"]
            priv_by_t[t] += r["private_mb"]

        def cpu_used(a: float, b: float) -> float:
            total = 0.0
            for series in cpu_by_pid.values():
                ts = [t for t in sorted(series) if a <= t <= b]
                if len(ts) >= 2:
                    total += max(0.0, series[ts[-1]] - series[ts[0]])
            return total

        cpu_pct = (cpu_used(t_start, t_end) / span) * 100.0 if span > 0 else 0.0
        nwin = max(1, min(subwindows, len(times) - 1))
        edges = [t_start + span * i / nwin for i in range(nwin + 1)]
        snapped = [min(times, key=lambda t: abs(t - e)) for e in edges]
        sub_pcts = [
            (cpu_used(a, b) / (b - a)) * 100.0
            for a, b in zip(snapped, snapped[1:])
            if b > a
        ]
        if not sub_pcts:
            sub_pcts = [cpu_pct]

        ws_vals = list(ws_by_t.values())
        priv_vals = list(priv_by_t.values())
        summary_rows.append(
            {
                "target": d.spec.name,
                "status": "ok",
                "cpu_pct": round(cpu_pct, 3),
                "cpu_pct_min": round(min(sub_pcts), 3),
                "cpu_pct_max": round(max(sub_pcts), 3),
                "ws_mb_mean": round(statistics.mean(ws_vals), 2),
                "ws_mb_max": round(max(ws_vals), 2),
                "private_mb_mean": round(statistics.mean(priv_vals), 2),
                "private_mb_max": round(max(priv_vals), 2),
                "pids": len(pids_seen),
                "seconds": round(span, 2),
                "samples": len(times),
            }
        )

    write_csv(
        csv_name(out_dir, "idle_samples", csv_suffix),
        ["t_s", "target", "pid", "is_root", "cpu_s", "working_set_mb", "private_mb", "peak_ws_mb"],
        raw_rows,
    )
    write_csv(
        csv_name(out_dir, "idle_summary", csv_suffix),
        [
            "target",
            "status",
            "cpu_pct",
            "cpu_pct_min",
            "cpu_pct_max",
            "ws_mb_mean",
            "ws_mb_max",
            "private_mb_mean",
            "private_mb_max",
            "pids",
            "seconds",
            "samples",
        ],
        summary_rows,
    )
    return raw_rows, summary_rows


# ---------------------------------------------------------------------------
# Phase 2: CLI latencies (status, --dump 160x48, export, summary, fsck)
# ---------------------------------------------------------------------------

def run_timed_cli(
    argv: list[str],
    cwd: Path,
    env: dict[str, str],
    timeout_s: float,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        argv,
        cwd=str(cwd),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        creationflags=CREATE_NO_WINDOW,
    )
    timed_out = False
    try:
        out, err = proc.communicate(timeout=timeout_s)
    except subprocess.TimeoutExpired:
        timed_out = True
        terminate_process_tree(proc.pid)
        out, err = proc.communicate()
    wall_ms = (time.perf_counter() - t0) * 1000.0
    rc = -1 if timed_out else int(proc.returncode or 0)

    # Read process CPU and peak WorkingSet from the still-open Win32 handle.
    cpu_ms = 0.0
    peak_ws_mb = 0.0
    handle = getattr(proc, "_handle", None)
    if handle is not None:
        m = query_handle_metrics(int(handle))
        if m is not None:
            cpu_ms = m.cpu_s * 1000.0
            peak_ws_mb = m.peak_ws_bytes / (1024 * 1024)

    return {
        "rc": rc,
        "timed_out": int(timed_out),
        "wall_ms": round(wall_ms, 2),
        "cpu_ms": round(cpu_ms, 2),
        "peak_ws_mb": round(peak_ws_mb, 2),
        "out_bytes": len(out),
        "err_bytes": len(err),
        "err_preview": err.decode("utf-8", errors="replace").strip().splitlines()[:1],
    }


def benchmark_cli_latencies(
    daemons: list[RunningDaemon],
    empty_cfg: Path,
    repo_root: Path,
    env: dict[str, str],
    runs: int,
    since_spec: str,
    timeout_s: float,
    out_dir: Path,
    csv_suffix: str = "",
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    cli_tests = [
        ("status", ["status"]),
        ("dump_160x48", ["--dump", "160x48"]),
        ("export", ["export", "--since", since_spec, "--csv"]),
        ("summary", ["summary", "--since", since_spec]),
        ("fsck", ["fsck"]),
    ]

    raw_rows: list[dict[str, Any]] = []
    summary_rows: list[dict[str, Any]] = []

    for d in daemons:
        if not d.ready:
            for test_name, _ in cli_tests:
                summary_rows.append(
                    {
                        "target": d.spec.name,
                        "test": test_name,
                        "ok": 0,
                        "failed": runs,
                        "ms_median": "",
                        "ms_min": "",
                        "ms_max": "",
                        "cpu_ms_median": "",
                        "peak_ws_mb": "",
                        "out_bytes_median": "",
                    }
                )
            continue

        t_env = d.spec.target_env(env, repo_root)
        base_cmd = [
            *resolve_cmd(d.spec.cmd, repo_root),
            "--config",
            str(empty_cfg),
            "--data",
            str(d.data_dir),
            "--socket",
            d.socket_addr,
        ]
        for test_name, extra in cli_tests:
            argv = base_cmd + extra
            test_runs: list[dict[str, Any]] = []
            for r_idx in range(1, runs + 1):
                res = run_timed_cli(argv, repo_root, t_env, timeout_s)
                row = {
                    "target": d.spec.name,
                    "test": test_name,
                    "run": r_idx,
                    "rc": res["rc"],
                    "timed_out": res["timed_out"],
                    "wall_ms": res["wall_ms"],
                    "cpu_ms": res["cpu_ms"],
                    "peak_ws_mb": res["peak_ws_mb"],
                    "out_bytes": res["out_bytes"],
                }
                raw_rows.append(row)
                test_runs.append(row)

            ok_runs = [r for r in test_runs if r["rc"] == 0]
            summary_rows.append(
                {
                    "target": d.spec.name,
                    "test": test_name,
                    "ok": len(ok_runs),
                    "failed": len(test_runs) - len(ok_runs),
                    "ms_median": round(statistics.median(r["wall_ms"] for r in ok_runs), 2) if ok_runs else "",
                    "ms_min": round(min(r["wall_ms"] for r in ok_runs), 2) if ok_runs else "",
                    "ms_max": round(max(r["wall_ms"] for r in ok_runs), 2) if ok_runs else "",
                    "cpu_ms_median": round(statistics.median(r["cpu_ms"] for r in ok_runs), 2) if ok_runs else "",
                    "peak_ws_mb": round(max(r["peak_ws_mb"] for r in ok_runs), 2) if ok_runs else "",
                    "out_bytes_median": int(statistics.median(r["out_bytes"] for r in ok_runs)) if ok_runs else "",
                }
            )

    write_csv(
        csv_name(out_dir, "latency_runs", csv_suffix),
        ["target", "test", "run", "rc", "timed_out", "wall_ms", "cpu_ms", "peak_ws_mb", "out_bytes"],
        raw_rows,
    )
    write_csv(
        csv_name(out_dir, "latency_summary", csv_suffix),
        [
            "target",
            "test",
            "ok",
            "failed",
            "ms_median",
            "ms_min",
            "ms_max",
            "cpu_ms_median",
            "peak_ws_mb",
            "out_bytes_median",
        ],
        summary_rows,
    )
    return raw_rows, summary_rows


# ---------------------------------------------------------------------------
# Phase 2b: Native Windows parity & cross-format checks
# ---------------------------------------------------------------------------

def _run_capture(argv: list[str], cwd: Path, env: dict[str, str], timeout_s: float) -> tuple[int, str, str]:
    try:
        proc = subprocess.Popen(
            argv,
            cwd=str(cwd),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            creationflags=CREATE_NO_WINDOW,
        )
        try:
            out, err = proc.communicate(timeout=timeout_s)
            rc = int(proc.returncode or 0)
        except subprocess.TimeoutExpired:
            terminate_process_tree(proc.pid)
            out, err = proc.communicate()
            rc = -1
        return rc, out.decode("utf-8", errors="replace"), err.decode("utf-8", errors="replace")
    except Exception as exc:
        return -2, "", str(exc)


def benchmark_parity(
    daemons: list[RunningDaemon],
    empty_cfg: Path,
    repo_root: Path,
    env: dict[str, str],
    since_spec: str,
    timeout_s: float,
    out_dir: Path,
    csv_suffix: str = "",
) -> list[dict[str, Any]]:
    """Verify native Windows CLI/daemon/TUI/storage parity across all running targets."""
    ref_bedside = repo_root / "target" / "release" / "bedside.exe"
    has_ref = ref_bedside.is_file()
    rows: list[dict[str, Any]] = []

    for d in daemons:
        t_env = d.spec.target_env(env, repo_root)
        cmd = resolve_cmd(d.spec.cmd, repo_root)
        base_cmd = [
            *cmd,
            "--config",
            str(empty_cfg),
            "--data",
            str(d.data_dir),
            "--socket",
            d.socket_addr,
        ]

        # 1. --version
        rc_v, out_v, _ = _run_capture([*cmd, "--version"], repo_root, t_env, timeout_s)
        ver_str = out_v.strip().splitlines()[0] if out_v.strip() else ""
        c_version = "ok" if (rc_v == 0 and bool(ver_str)) else f"fail(rc={rc_v})"

        # 2. daemon_ready
        c_daemon = "ok" if d.ready else "fail(not_ready)"

        if not d.ready:
            checks = {
                "version": c_version,
                "daemon_ready": c_daemon,
                "status": "skip",
                "dump_160x48": "skip",
                "dump_80x24": "skip",
                "export_csv": "skip",
                "summary": "skip",
                "fsck": "skip",
                "cross_fsck": "skip",
            }
        else:
            # 3. status
            rc_s, out_s, _ = _run_capture(base_cmd + ["status"], repo_root, t_env, timeout_s)
            c_status = "ok" if (rc_s == 0 and len(out_s.strip()) > 0) else f"fail(rc={rc_s})"

            # 4. --dump 160x48
            rc_d1, out_d1, _ = _run_capture(base_cmd + ["--dump", "160x48"], repo_root, t_env, timeout_s)
            lines_d1 = len(out_d1.splitlines())
            c_dump160 = "ok" if (rc_d1 == 0 and lines_d1 >= 20) else f"fail(rc={rc_d1},lines={lines_d1})"

            # 5. --dump 80x24
            rc_d2, out_d2, _ = _run_capture(base_cmd + ["--dump", "80x24"], repo_root, t_env, timeout_s)
            lines_d2 = len(out_d2.splitlines())
            c_dump80 = "ok" if (rc_d2 == 0 and lines_d2 >= 10) else f"fail(rc={rc_d2},lines={lines_d2})"

            # 6. export --since <S> --csv
            rc_e, out_e, _ = _run_capture(base_cmd + ["export", "--since", since_spec, "--csv"], repo_root, t_env, timeout_s)
            e_lines = [ln for ln in out_e.splitlines() if ln.strip()]
            c_export = "ok" if (rc_e == 0 and len(e_lines) >= 2 and "," in e_lines[0]) else f"fail(rc={rc_e},rows={len(e_lines)})"

            # 7. summary --since <S>
            rc_sum, out_sum, _ = _run_capture(base_cmd + ["summary", "--since", since_spec], repo_root, t_env, timeout_s)
            c_summary = "ok" if (rc_sum == 0 and len(out_sum.strip()) > 0) else f"fail(rc={rc_sum})"

            # 8. fsck
            rc_f, _, _ = _run_capture(base_cmd + ["fsck"], repo_root, t_env, timeout_s)
            c_fsck = "ok" if rc_f == 0 else f"fail(rc={rc_f})"

            # 9. cross_fsck with root bedside.exe against this target's data dir
            if has_ref:
                rc_cf, _, _ = _run_capture(
                    [str(ref_bedside), "--config", str(empty_cfg), "--data", str(d.data_dir), "fsck"],
                    repo_root,
                    env,
                    timeout_s,
                )
                c_cross = "ok" if rc_cf == 0 else f"fail(rc={rc_cf})"
            else:
                c_cross = "skip"

            checks = {
                "version": c_version,
                "daemon_ready": c_daemon,
                "status": c_status,
                "dump_160x48": c_dump160,
                "dump_80x24": c_dump80,
                "export_csv": c_export,
                "summary": c_summary,
                "fsck": c_fsck,
                "cross_fsck": c_cross,
            }

        passed = sum(1 for v in checks.values() if v == "ok")
        total = len(checks)
        rows.append(
            {
                "target": d.spec.name,
                "passed": passed,
                "total": total,
                **checks,
                "version_str": ver_str,
            }
        )

    write_csv(
        csv_name(out_dir, "parity_summary", csv_suffix),
        [
            "target",
            "passed",
            "total",
            "version",
            "daemon_ready",
            "status",
            "dump_160x48",
            "dump_80x24",
            "export_csv",
            "summary",
            "fsck",
            "cross_fsck",
            "version_str",
        ],
        rows,
    )
    return rows


# ---------------------------------------------------------------------------
# Phase 3: Binary sizes & clean / no-op release build times
# ---------------------------------------------------------------------------

def measure_binary_sizes(
    targets: list[TargetSpec],
    repo_root: Path,
    out_dir: Path,
    csv_suffix: str = "",
) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for spec in targets:
        p = spec.resolved_binary(repo_root)
        if p and p.is_file():
            sz = p.stat().st_size
            try:
                rel_p = str(p.relative_to(repo_root)).replace("\\", "/")
            except ValueError:
                rel_p = str(p)
            rows.append(
                {
                    "target": spec.name,
                    "binary_path": rel_p,
                    "bytes": sz,
                    "kb": round(sz / 1024.0, 1),
                    "mb": round(sz / (1024.0 * 1024.0), 3),
                }
            )
        else:
            rows.append(
                {
                    "target": spec.name,
                    "binary_path": "",
                    "bytes": "",
                    "kb": "",
                    "mb": "",
                }
            )
    write_csv(csv_name(out_dir, "binary_sizes", csv_suffix), ["target", "binary_path", "bytes", "kb", "mb"], rows)
    return rows


def benchmark_build_times(
    targets: list[TargetSpec],
    scratch_root: Path,
    repo_root: Path,
    base_env: dict[str, str],
    build_timeout: float,
    out_dir: Path,
    logs_dir: Path | None = None,
    csv_suffix: str = "",
) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    if logs_dir is None:
        logs_dir = out_dir / "logs"
    logs_dir.mkdir(parents=True, exist_ok=True)

    for spec in targets:
        if not spec.build_cmd:
            continue
        cwd = Path(spec.build_cwd) if spec.build_cwd else repo_root
        if not cwd.is_absolute():
            cwd = repo_root / cwd

        cache_dir = scratch_root / "build-cache" / spec.name
        cache_dir.mkdir(parents=True, exist_ok=True)

        build_env = spec.target_env(base_env, repo_root, cache_dir=cache_dir)
        build_env["CARGO_TARGET_DIR"] = str(cache_dir / "cargo-target")
        build_env["CARGO_BUILD_BUILD_DIR"] = str(cache_dir / "cargo-build")
        build_env["ZIG_LOCAL_CACHE_DIR"] = str(cache_dir / "zig-local")
        build_env["ZIG_GLOBAL_CACHE_DIR"] = str(cache_dir / "zig-global")
        build_env["GOCACHE"] = str(cache_dir / "gocache")
        build_env["NIMCACHE"] = str(cache_dir / "nimcache")
        build_env["BUN_INSTALL_CACHE_DIR"] = str(cache_dir / "bun-cache")
        build_env["SHOOTOUT_CACHE_DIR"] = str(cache_dir)

        if spec.clean_cmd:
            clean_str = spec.clean_cmd.replace("{cache_dir}", str(cache_dir))
            print(f"[win_shootout]   pre-clean {spec.name}...", file=sys.stderr, flush=True)
            with open(logs_dir / f"build-{spec.name}-preclean.log", "wb") as lf:
                try:
                    proc = subprocess.Popen(
                        clean_str,
                        shell=True,
                        cwd=str(cwd),
                        env=build_env,
                        stdin=subprocess.DEVNULL,
                        stdout=lf,
                        stderr=subprocess.STDOUT,
                        creationflags=CREATE_NO_WINDOW,
                    )
                    proc.wait(timeout=build_timeout)
                except Exception as exc:
                    lf.write(f"Pre-clean error: {exc}\n".encode("utf-8"))

        cmd_str = spec.build_cmd.replace("{cache_dir}", str(cache_dir))

        for kind in ("clean", "noop"):
            log_path = logs_dir / f"build-{spec.name}-{kind}.log"
            t0 = time.perf_counter()
            with open(log_path, "wb") as lf:
                try:
                    proc = subprocess.Popen(
                        cmd_str,
                        shell=True,
                        cwd=str(cwd),
                        env=build_env,
                        stdin=subprocess.DEVNULL,
                        stdout=lf,
                        stderr=subprocess.STDOUT,
                        creationflags=CREATE_NO_WINDOW,
                    )
                    try:
                        rc = proc.wait(timeout=build_timeout)
                    except subprocess.TimeoutExpired:
                        terminate_process_tree(proc.pid)
                        proc.wait()
                        rc = -1
                except Exception as exc:
                    lf.write(f"Failed to launch build command: {exc}\n".encode("utf-8"))
                    rc = -2
            secs = round(time.perf_counter() - t0, 2)
            print(
                f"[win_shootout]   build {spec.name} ({kind}): {secs:.2f}s (rc={rc})",
                file=sys.stderr,
                flush=True,
            )
            rows.append(
                {
                    "target": spec.name,
                    "kind": kind,
                    "seconds": secs,
                    "status": rc,
                    "command": spec.build_cmd,
                }
            )

    write_csv(
        csv_name(out_dir, "build_times", csv_suffix),
        ["target", "kind", "seconds", "status", "command"],
        rows,
    )
    return rows


# ---------------------------------------------------------------------------
# CSV & Markdown report writers
# ---------------------------------------------------------------------------

def write_csv(path: Path, fieldnames: list[str], rows: list[dict[str, Any]]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=fieldnames)
        w.writeheader()
        w.writerows(rows)


def render_markdown(
    targets: list[TargetSpec],
    idle_rows: list[dict[str, Any]],
    latency_rows: list[dict[str, Any]],
    parity_rows: list[dict[str, Any]],
    size_rows: list[dict[str, Any]],
    build_rows: list[dict[str, Any]],
    meta: dict[str, Any],
) -> str:
    lines: list[str] = []
    lines.append("# Native Windows Shootout Summary")
    lines.append("")
    lines.append(f"- **Timestamp (UTC)**: {meta['timestamp_utc']}")
    lines.append(f"- **Host**: {meta['host']} ({meta['platform']}, Python {meta['python']}, {meta['cpu_count']} logical CPUs)")
    lines.append(f"- **WSL2**: No (native Win32 `GetProcessTimes` + `K32GetProcessMemoryInfo` + Toolhelp32)")
    lines.append(
        f"- **Parameters**: idle window={meta['window_s']}s (interval={meta['interval_s']}s, warmup={meta['warmup_s']}s), "
        f"CLI runs={meta['latency_runs']}, since=`{meta['since']}`, socket_style=`{meta['socket_style']}`"
    )
    lines.append("")

    # Table 1: Idle Daemon Resources
    lines.append("## Idle Daemon Resource Usage")
    lines.append("")
    lines.append("| Target | Status | CPU % (min-max) | WorkingSet MB (mean / max) | Private MB (mean / max) | PIDs | Window (s) |")
    lines.append("|---|---|---:|---:|---:|---:|---:|")
    idle_by_t = {r["target"]: r for r in idle_rows}
    for spec in targets:
        r = idle_by_t.get(spec.name)
        if not r or r["status"] != "ok":
            st = r["status"] if r else "skipped"
            lines.append(f"| {spec.name} | {st} | - | - | - | - | - |")
            continue
        cpu_cell = f"{r['cpu_pct']:.3f} ({r['cpu_pct_min']:.3f}-{r['cpu_pct_max']:.3f})"
        ws_cell = f"{r['ws_mb_mean']:.2f} / {r['ws_mb_max']:.2f}"
        priv_cell = f"{r['private_mb_mean']:.2f} / {r['private_mb_max']:.2f}"
        lines.append(
            f"| {spec.name} | ok | {cpu_cell} | {ws_cell} | {priv_cell} | {r['pids']} | {r['seconds']:.1f} |"
        )
    lines.append("")

    # Table 2: CLI Latencies
    tests = [
        ("status", "status (ms)"),
        ("dump_160x48", "--dump 160x48 (ms)"),
        ("export", "export (ms)"),
        ("summary", "summary (ms)"),
        ("fsck", "fsck (ms)"),
    ]
    lines.append(f"## CLI Latencies (median of {meta['latency_runs']} runs)")
    lines.append("")
    lines.append("| Target | " + " | ".join(label for _, label in tests) + " |")
    lines.append("|---|" + "---:|" * len(tests))
    lat_idx = {(r["target"], r["test"]): r for r in latency_rows}
    for spec in targets:
        cells: list[str] = []
        for key, _ in tests:
            r = lat_idx.get((spec.name, key))
            if not r:
                cells.append("-")
            elif r["ms_median"] == "":
                cells.append("FAIL")
            else:
                v = float(r["ms_median"])
                s = f"{v:.1f}" if v < 100 else f"{v:.0f}"
                if r["failed"]:
                    s += f" ({r['failed']} fail)"
                cells.append(s)
        lines.append(f"| {spec.name} | " + " | ".join(cells) + " |")
    lines.append("")

    # Table 3: Parity Results
    if parity_rows:
        lines.append("## Native Windows Parity Checks")
        lines.append("")
        lines.append("| Target | Score | version | daemon | status | dump 160x48 | dump 80x24 | export | summary | fsck | cross_fsck |")
        lines.append("|---|---:|---|---|---|---|---|---|---|---|---|")
        par_idx = {r["target"]: r for r in parity_rows}
        for spec in targets:
            r = par_idx.get(spec.name)
            if not r:
                lines.append(f"| {spec.name} | - | - | - | - | - | - | - | - | - | - |")
                continue
            lines.append(
                f"| {spec.name} | {r['passed']}/{r['total']} | {r['version']} | {r['daemon_ready']} | "
                f"{r['status']} | {r['dump_160x48']} | {r['dump_80x24']} | {r['export_csv']} | "
                f"{r['summary']} | {r['fsck']} | {r['cross_fsck']} |"
            )
        lines.append("")

    # Table 4: Binary Size & Build Times
    lines.append("## Binary Size & Release Build Times")
    lines.append("")
    lines.append("| Target | Binary Size (KB / MB) | Clean Build (s) | No-op Build (s) |")
    lines.append("|---|---:|---:|---:|")
    size_idx = {r["target"]: r for r in size_rows}
    build_idx = {(r["target"], r["kind"]): r for r in build_rows}
    for spec in targets:
        sr = size_idx.get(spec.name)
        if sr and sr["bytes"] != "":
            sz_cell = f"{sr['kb']:.1f} KB ({sr['mb']:.2f} MB)"
        else:
            sz_cell = "-"
        bc = build_idx.get((spec.name, "clean"))
        bn = build_idx.get((spec.name, "noop"))
        c_cell = f"{bc['seconds']:.2f}" if bc and bc["status"] == 0 else ("FAIL" if bc else "-")
        n_cell = f"{bn['seconds']:.2f}" if bn and bn["status"] == 0 else ("FAIL" if bn else "-")
        lines.append(f"| {spec.name} | {sz_cell} | {c_cell} | {n_cell} |")
    lines.append("")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# CLI entrypoint
# ---------------------------------------------------------------------------

def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Native Windows shootout benchmark runner (no WSL2)."
    )
    p.add_argument(
        "--all",
        action="store_true",
        help="Benchmark root bedside.exe and all 14 native Windows language ports.",
    )
    p.add_argument(
        "--only",
        help="Comma-separated subset of target names to run (used with --all or --targets-json).",
    )
    p.add_argument(
        "--target",
        action="append",
        help="Target executable/launcher as NAME=CMD_OR_PATH (repeatable). Defaults to root bedside.exe.",
    )
    p.add_argument(
        "--binary",
        action="append",
        help="Override binary path for size check as NAME=PATH (repeatable).",
    )
    p.add_argument(
        "--build",
        action="append",
        help="Release build command for clean/noop timing as NAME=CMD (repeatable).",
    )
    p.add_argument(
        "--build-cwd",
        action="append",
        help="Working directory for NAME's build command as NAME=DIR (repeatable).",
    )
    p.add_argument(
        "--targets-json",
        help="JSON file describing targets (list or {'targets': [...]}).",
    )
    p.add_argument(
        "--out-dir",
        default="target/shootout-win",
        help="Output directory for CSV files, logs, and summary.md (default: target/shootout-win).",
    )
    p.add_argument(
        "--log-dir",
        help="Directory for daemon/build logs (default: <out-dir>/logs).",
    )
    p.add_argument(
        "--summary-md",
        help="Path for generated Markdown summary (default: <out-dir>/summary.md; pass 'none' to skip).",
    )
    p.add_argument(
        "--csv-suffix",
        default="",
        help="Optional CSV filename suffix (e.g. '-win' writes idle-win.csv, latency-win.csv, binaries-win.csv, builds-win.csv, parity-win.csv).",
    )
    p.add_argument(
        "--window",
        type=float,
        default=30.0,
        help="Idle daemon sampling window in seconds (default: 30).",
    )
    p.add_argument(
        "--interval",
        type=float,
        default=2.0,
        help="Sampling interval in seconds (default: 2).",
    )
    p.add_argument(
        "--subwindows",
        type=int,
        default=3,
        help="Number of sub-windows for CPU %% min-max spread (default: 3).",
    )
    p.add_argument(
        "--warmup",
        type=float,
        default=3.0,
        help="Seconds to wait after daemons become ready before idle sampling (default: 3).",
    )
    p.add_argument(
        "--startup-timeout",
        type=float,
        default=30.0,
        help="Max seconds to wait for daemons to answer `status` (default: 30).",
    )
    p.add_argument(
        "--latency-runs",
        type=int,
        default=5,
        help="Number of repetitions per CLI latency command (default: 5).",
    )
    p.add_argument(
        "--cli-timeout",
        type=float,
        default=60.0,
        help="Timeout in seconds per CLI invocation (default: 60).",
    )
    p.add_argument(
        "--build-timeout",
        type=float,
        default=1200.0,
        help="Timeout in seconds per build invocation (default: 1200).",
    )
    p.add_argument(
        "--since",
        default="1h",
        help="--since argument for export and summary CLI benchmarks (default: 1h).",
    )
    p.add_argument(
        "--socket-style",
        choices=("pipe", "path"),
        default="pipe",
        help="Native Windows IPC --socket style: 'pipe' (\\\\.\\pipe\\...) or 'path' (default: pipe).",
    )
    p.add_argument(
        "--toolchains-json",
        help="Path to win-toolchains.json (default: tools/shootout/win-toolchains.json).",
    )
    p.add_argument("--skip-idle", action="store_true", help="Skip idle daemon sampling.")
    p.add_argument("--skip-latency", action="store_true", help="Skip CLI latency benchmarks.")
    p.add_argument("--skip-parity", action="store_true", help="Skip native Windows parity checks.")
    p.add_argument("--skip-build", action="store_true", help="Skip clean/noop build timing.")
    p.add_argument("--scratch-dir", help="Explicit scratch directory (default: temp dir).")
    p.add_argument("--keep-scratch", action="store_true", help="Do not delete scratch directory on exit.")
    p.add_argument("--no-print-md", action="store_true", help="Do not print Markdown summary to stdout.")
    return p


def main(argv: list[str] | None = None) -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    if hasattr(sys.stderr, "reconfigure"):
        sys.stderr.reconfigure(encoding="utf-8", errors="replace")

    args = build_arg_parser().parse_args(argv)
    script_path = Path(__file__).resolve()
    repo_root = script_path.parent.parent.parent
    toolchains_path = (
        Path(args.toolchains_json)
        if args.toolchains_json
        else script_path.parent / "win-toolchains.json"
    )
    env = load_toolchain_env(toolchains_path)
    targets = load_targets(args, repo_root)

    out_dir = Path(args.out_dir)
    if not out_dir.is_absolute():
        out_dir = Path.cwd() / out_dir
    out_dir.mkdir(parents=True, exist_ok=True)

    logs_dir = Path(args.log_dir) if args.log_dir else (out_dir / "logs")
    if not logs_dir.is_absolute():
        logs_dir = Path.cwd() / logs_dir

    if args.scratch_dir:
        scratch_root = Path(args.scratch_dir).resolve()
        scratch_root.mkdir(parents=True, exist_ok=True)
        owned_scratch = False
    else:
        scratch_root = Path(tempfile.mkdtemp(prefix="bedside-win-shootout-"))
        owned_scratch = True

    empty_cfg = scratch_root / "empty.toml"
    empty_cfg.write_text("", encoding="utf-8")

    idle_rows: list[dict[str, Any]] = []
    latency_rows: list[dict[str, Any]] = []
    parity_rows: list[dict[str, Any]] = []
    size_rows: list[dict[str, Any]] = []
    build_rows: list[dict[str, Any]] = []
    daemons: list[RunningDaemon] = []

    try:
        need_daemons = (not args.skip_idle) or (not args.skip_latency) or (not args.skip_parity)
        if need_daemons:
            print(
                f"[win_shootout] Starting {len(targets)} daemon(s) side-by-side...",
                file=sys.stderr,
                flush=True,
            )
            daemons = start_daemons(
                targets=targets,
                scratch_root=scratch_root,
                empty_cfg=empty_cfg,
                repo_root=repo_root,
                env=env,
                startup_timeout=args.startup_timeout,
                warmup=args.warmup,
            )
            for d in daemons:
                status_str = f"ready in {d.startup_s:.2f}s" if d.ready else "NOT READY"
                print(
                    f"[win_shootout]   {d.spec.name}: pid={d.proc.pid} {status_str} ({d.socket_addr})",
                    file=sys.stderr,
                    flush=True,
                )

        if not args.skip_idle:
            print(
                f"[win_shootout] Sampling idle daemons for {args.window}s "
                f"(interval={args.interval}s)...",
                file=sys.stderr,
                flush=True,
            )
            _, idle_rows = sample_idle_daemons(
                daemons=daemons,
                duration_s=args.window,
                interval_s=args.interval,
                subwindows=args.subwindows,
                out_dir=out_dir,
                csv_suffix=args.csv_suffix,
            )

        if not args.skip_latency:
            print(
                f"[win_shootout] Benchmarking CLI latencies ({args.latency_runs} runs each)...",
                file=sys.stderr,
                flush=True,
            )
            _, latency_rows = benchmark_cli_latencies(
                daemons=daemons,
                empty_cfg=empty_cfg,
                repo_root=repo_root,
                env=env,
                runs=args.latency_runs,
                since_spec=args.since,
                timeout_s=args.cli_timeout,
                out_dir=out_dir,
                csv_suffix=args.csv_suffix,
            )

        if not args.skip_parity:
            print(
                "[win_shootout] Running native Windows parity checks...",
                file=sys.stderr,
                flush=True,
            )
            parity_rows = benchmark_parity(
                daemons=daemons,
                empty_cfg=empty_cfg,
                repo_root=repo_root,
                env=env,
                since_spec=args.since,
                timeout_s=args.cli_timeout,
                out_dir=out_dir,
                csv_suffix=args.csv_suffix,
            )
            for r in parity_rows:
                print(
                    f"[win_shootout]   parity {r['target']}: {r['passed']}/{r['total']} ({r['version_str']})",
                    file=sys.stderr,
                    flush=True,
                )
    finally:
        if daemons:
            logs_dir.mkdir(parents=True, exist_ok=True)
            stop_daemons(daemons)
            for d in daemons:
                if d.log_path.is_file():
                    shutil.copy2(d.log_path, logs_dir / f"daemon-{d.spec.name}.log")

    print("[win_shootout] Measuring binary sizes...", file=sys.stderr, flush=True)
    size_rows = measure_binary_sizes(targets, repo_root, out_dir, csv_suffix=args.csv_suffix)

    if not args.skip_build:
        print("[win_shootout] Benchmarking clean and no-op release builds...", file=sys.stderr, flush=True)
        build_rows = benchmark_build_times(
            targets=targets,
            scratch_root=scratch_root,
            repo_root=repo_root,
            base_env=env,
            build_timeout=args.build_timeout,
            out_dir=out_dir,
            logs_dir=logs_dir,
            csv_suffix=args.csv_suffix,
        )

    if owned_scratch and not args.keep_scratch:
        shutil.rmtree(scratch_root, ignore_errors=True)

    meta = {
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "host": platform.node(),
        "platform": f"{platform.system()} {platform.release()} ({platform.machine()})",
        "python": platform.python_version(),
        "cpu_count": os.cpu_count() or 1,
        "window_s": args.window,
        "interval_s": args.interval,
        "warmup_s": args.warmup,
        "latency_runs": args.latency_runs,
        "since": args.since,
        "socket_style": args.socket_style,
    }
    md = render_markdown(targets, idle_rows, latency_rows, parity_rows, size_rows, build_rows, meta)
    if args.summary_md != "none":
        md_path = Path(args.summary_md) if args.summary_md else (out_dir / "summary.md")
        if not md_path.is_absolute():
            md_path = Path.cwd() / md_path
        md_path.parent.mkdir(parents=True, exist_ok=True)
        md_path.write_text(md, encoding="utf-8")

    if not args.no_print_md:
        print(md)

    # Return non-zero if any target failed to start, parity failed, or any build failed
    any_daemon_fail = any(not d.ready for d in daemons)
    any_build_fail = any(r["status"] != 0 for r in build_rows)
    any_lat_fail = any(r["ok"] == 0 for r in latency_rows)
    any_par_fail = any(r["passed"] != r["total"] for r in parity_rows)
    return 1 if (any_daemon_fail or any_build_fail or any_lat_fail or any_par_fail) else 0


if __name__ == "__main__":
    raise SystemExit(main())
