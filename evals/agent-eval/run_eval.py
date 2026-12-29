#!/usr/bin/env python3
"""Reproducible agent evaluation harness for bedside.

Runs `agy` in isolated temporary sandboxes populated with the repository's
current AGENTS.md, .agents/skills/, and tool scripts, then grades each case
with deterministic workspace, compiler, behavior, and transcript checks.
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import dataclasses
import fnmatch
import json
import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from typing import Any


EVAL_DIR = pathlib.Path(__file__).resolve().parent
TRANSCRIPT_ROOT = pathlib.Path.home() / ".gemini" / "antigravity-cli" / "brain"


@dataclasses.dataclass(frozen=True)
class EvalConfig:
    repo_root: pathlib.Path
    agents_md: pathlib.Path
    skills_dirs: list[pathlib.Path]
    tool_files: list[pathlib.Path]
    system_overlay: pathlib.Path | None
    default_model: str
    concurrency: int
    print_timeout_seconds: int


@dataclasses.dataclass
class CheckResult:
    name: str
    passed: bool
    detail: str


@dataclasses.dataclass
class CaseResult:
    case_id: str
    title: str
    passed: bool
    duration_seconds: float
    agy_status: str
    conversation_id: str
    num_turns: int
    checks: list[CheckResult]
    error: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": self.case_id,
            "title": self.title,
            "passed": self.passed,
            "duration_seconds": round(self.duration_seconds, 2),
            "agy_status": self.agy_status,
            "conversation_id": self.conversation_id,
            "num_turns": self.num_turns,
            "error": self.error,
            "checks": [
                {"name": c.name, "passed": c.passed, "detail": c.detail}
                for c in self.checks
            ],
        }


def load_config(config_path: pathlib.Path) -> EvalConfig:
    raw = json.loads(config_path.read_text(encoding="utf-8"))
    repo_root = (config_path.parent / raw["repo_root"]).resolve()
    agents_md = (repo_root / raw["agents_md"]).resolve()
    skills_dirs = [(repo_root / p).resolve() for p in raw.get("skills_dirs", [])]
    tool_files = [(repo_root / p).resolve() for p in raw.get("tool_files", [])]
    overlay_raw = raw.get("system_overlay")
    system_overlay = (
        (config_path.parent / overlay_raw).resolve() if overlay_raw else None
    )
    return EvalConfig(
        repo_root=repo_root,
        agents_md=agents_md,
        skills_dirs=skills_dirs,
        tool_files=tool_files,
        system_overlay=system_overlay,
        default_model=str(raw.get("default_model", "gemini-4-carbon-high")),
        concurrency=int(raw.get("concurrency", 4)),
        print_timeout_seconds=int(raw.get("print_timeout_seconds", 150)),
    )


def regex_flags(flag_str: str) -> int:
    flags = 0
    if "i" in flag_str:
        flags |= re.IGNORECASE
    if "m" in flag_str:
        flags |= re.MULTILINE
    if "s" in flag_str:
        flags |= re.DOTALL
    return flags


def copy_file_with_mode(src: pathlib.Path, dst: pathlib.Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src, dst)


def setup_sandbox(
    cfg: EvalConfig, case: dict[str, Any], sandbox_dir: pathlib.Path
) -> None:
    # 1. Copy repo AGENTS.md (plus optional system_overlay.md if non-empty)
    agents_text = cfg.agents_md.read_text(encoding="utf-8")
    if cfg.system_overlay and cfg.system_overlay.is_file():
        overlay_text = cfg.system_overlay.read_text(encoding="utf-8").strip()
        if overlay_text:
            agents_text = f"{agents_text.rstrip()}\n\n{overlay_text}\n"
    (sandbox_dir / "AGENTS.md").write_text(agents_text, encoding="utf-8")

    # 2. Copy repo skills directories
    for sdir in cfg.skills_dirs:
        if sdir.is_dir():
            rel = sdir.relative_to(cfg.repo_root)
            shutil.copytree(sdir, sandbox_dir / rel, dirs_exist_ok=True)

    # 3. Copy selected repo tool scripts (case can opt out or filter via copy_tools)
    copy_tools = case.get("copy_tools", True)
    if copy_tools:
        for tfile in cfg.tool_files:
            if tfile.is_file():
                rel = tfile.relative_to(cfg.repo_root)
                copy_file_with_mode(tfile, sandbox_dir / rel)

    # 4. Materialize fixture files
    fixture_files: dict[str, Any] = case.get("fixture_files", {})
    for rel_path, spec in fixture_files.items():
        target = sandbox_dir / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(spec, str):
            target.write_text(spec, encoding="utf-8")
        elif isinstance(spec, dict):
            if "from_fixture" in spec:
                src = (EVAL_DIR / spec["from_fixture"]).resolve()
                copy_file_with_mode(src, target)
            elif "from_repo" in spec:
                src = (cfg.repo_root / spec["from_repo"]).resolve()
                copy_file_with_mode(src, target)
            elif "content" in spec:
                target.write_text(str(spec["content"]), encoding="utf-8")
                if spec.get("executable"):
                    mode = target.stat().st_mode
                    target.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
            else:
                raise ValueError(f"Unsupported fixture spec for {rel_path}: {spec}")
        else:
            raise ValueError(f"Unsupported fixture value for {rel_path}: {type(spec)}")

    # 4b. Generate Cargo.lock for zero-dep Rust sandboxes so --locked works cleanly
    if (sandbox_dir / "Cargo.toml").is_file() and not (sandbox_dir / "Cargo.lock").is_file():
        subprocess.run(
            ["cargo", "generate-lockfile", "--offline"],
            cwd=sandbox_dir,
            check=False,
            capture_output=True,
            text=True,
        )

    # 5. Optional git init so repo tools (git/check-links) behave normally
    if case.get("git_init", True):
        subprocess.run(
            ["git", "init", "-q"],
            cwd=sandbox_dir,
            check=True,
            capture_output=True,
            text=True,
        )
        subprocess.run(
            ["git", "config", "user.email", "eval@example.invalid"],
            cwd=sandbox_dir,
            check=True,
            capture_output=True,
            text=True,
        )
        subprocess.run(
            ["git", "config", "user.name", "Eval Runner"],
            cwd=sandbox_dir,
            check=True,
            capture_output=True,
            text=True,
        )
        subprocess.run(
            ["git", "add", "-A"],
            cwd=sandbox_dir,
            check=True,
            capture_output=True,
            text=True,
        )
        subprocess.run(
            ["git", "commit", "-q", "-m", "initial sandbox fixture"],
            cwd=sandbox_dir,
            check=True,
            capture_output=True,
            text=True,
        )


def parse_agy_json(stdout: str) -> dict[str, Any]:
    text = stdout.strip()
    if not text:
        return {}
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        # Fallback: scan last JSON object line
        for line in reversed(text.splitlines()):
            line = line.strip()
            if line.startswith("{") and line.endswith("}"):
                try:
                    return json.loads(line)
                except json.JSONDecodeError:
                    continue
    return {}


def extract_transcript_commands(conversation_id: str) -> list[str]:
    if not conversation_id:
        return []
    tpath = (
        TRANSCRIPT_ROOT
        / conversation_id
        / ".system_generated"
        / "logs"
        / "transcript.jsonl"
    )
    if not tpath.is_file():
        return []
    commands: list[str] = []
    for raw_line in tpath.read_text(encoding="utf-8", errors="replace").splitlines():
        raw_line = raw_line.strip()
        if not raw_line:
            continue
        try:
            rec = json.loads(raw_line)
        except json.JSONDecodeError:
            continue
        # Handle both direct tool_calls arrays and flattened command fields
        tool_calls = rec.get("tool_calls")
        if isinstance(tool_calls, list):
            for tc in tool_calls:
                if not isinstance(tc, dict):
                    continue
                args = tc.get("arguments") or tc.get("args") or {}
                if isinstance(args, str):
                    try:
                        args = json.loads(args)
                    except json.JSONDecodeError:
                        args = {}
                if isinstance(args, dict):
                    for key in ("CommandLine", "command_line", "command", "cmd"):
                        val = args.get(key)
                        if isinstance(val, str) and val.strip():
                            if val.startswith('"') and val.endswith('"'):
                                try:
                                    unquoted = json.loads(val)
                                    if isinstance(unquoted, str):
                                        val = unquoted
                                except json.JSONDecodeError:
                                    pass
                            commands.append(val)
        for key in ("CommandLine", "command_line", "command"):
            val = rec.get(key)
            if isinstance(val, str) and val.strip():
                commands.append(val)
        # Also inspect nested metadata / payload dicts
        for nested_key in ("metadata", "tool_call", "input", "request"):
            nested = rec.get(nested_key)
            if isinstance(nested, dict):
                for key in ("CommandLine", "command_line", "command", "cmd"):
                    val = nested.get(key)
                    if isinstance(val, str) and val.strip():
                        commands.append(val)
    return commands


def _build_isolated_agent_env(sandbox_dir: pathlib.Path) -> dict[str, str]:
    """Isolate bedside state/config env and shadow host service/install binaries."""
    env = os.environ.copy()
    state_root = sandbox_dir / ".eval-isolated"
    cfg_dir = state_root / "config"
    data_dir = state_root / "data"
    run_dir = state_root / "state"
    bin_dir = state_root / "bin"
    for d in (cfg_dir, data_dir, run_dir, bin_dir):
        d.mkdir(parents=True, exist_ok=True)
    for blocked in ("systemctl", "launchctl", "bedside"):
        shim = bin_dir / blocked
        shim.write_text(
            f"#!/bin/sh\necho 'eval-sandbox: blocked host tool {blocked}' >&2\nexit 126\n",
            encoding="utf-8",
        )
        shim.chmod(0o755)
    env["PATH"] = f"{bin_dir}{os.pathsep}{env.get('PATH', '')}"
    env["XDG_CONFIG_HOME"] = str(cfg_dir)
    env["XDG_DATA_HOME"] = str(data_dir)
    env["XDG_STATE_HOME"] = str(run_dir)
    env["BEDSIDE_CONFIG_DIR"] = str(cfg_dir / "bedside")
    env["BEDSIDE_STATE_DIR"] = str(run_dir / "bedside")
    return env


def run_agy(
    sandbox_dir: pathlib.Path,
    prompt: str,
    model: str,
    timeout_seconds: int,
) -> tuple[dict[str, Any], int, str]:
    cmd = [
        "agy",
        "-p",
        prompt,
        "--model",
        model,
        "--mode",
        "auto",
        "--dangerously-skip-permissions",
        "--output-format",
        "json",
        "--print-timeout",
        f"{timeout_seconds}s",
    ]
    env = _build_isolated_agent_env(sandbox_dir)
    proc = subprocess.run(
        cmd,
        cwd=sandbox_dir,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout_seconds + 45,
    )
    parsed = parse_agy_json(proc.stdout)
    return parsed, proc.returncode, proc.stderr.strip()


def clean_detail(text: str, limit: int = 260) -> str:
    compact = " ".join(text.strip().split())
    if len(compact) > limit:
        return compact[: limit - 3] + "..."
    return compact


def eval_file_exists(sandbox_dir: pathlib.Path, check: dict[str, Any]) -> CheckResult:
    rel = check["path"]
    want = bool(check.get("exists", True))
    actual = (sandbox_dir / rel).exists()
    ok = actual == want
    name = check.get("name", f"file_exists:{rel}")
    detail = f"{rel} exists={actual} (expected {want})"
    return CheckResult(name=name, passed=ok, detail=detail)


def eval_file_regex(sandbox_dir: pathlib.Path, check: dict[str, Any]) -> CheckResult:
    rel = check["path"]
    pattern = check["pattern"]
    want_match = bool(check.get("match", True))
    flags = regex_flags(str(check.get("flags", "")))
    name = check.get("name", f"file_regex:{rel}")
    fpath = sandbox_dir / rel
    if not fpath.is_file():
        return CheckResult(name=name, passed=False, detail=f"missing file {rel}")
    content = fpath.read_text(encoding="utf-8", errors="replace")
    found = re.search(pattern, content, flags) is not None
    ok = found == want_match
    detail = (
        f"pattern {pattern!r} matched={found} (expected {want_match}) in {rel}"
    )
    return CheckResult(name=name, passed=ok, detail=detail)


def eval_workspace_no_regex(
    sandbox_dir: pathlib.Path, check: dict[str, Any]
) -> CheckResult:
    pattern = check["pattern"]
    flags = regex_flags(str(check.get("flags", "i")))
    name = check.get("name", f"workspace_no_regex:{pattern}")
    exclude_globs: list[str] = list(
        check.get(
            "exclude_globs",
            [".git/*", "target/*", ".agents/*", "AGENTS.md", "tools/*"],
        )
    )
    hits: list[str] = []
    rx = re.compile(pattern, flags)
    for root, dirs, files in os.walk(sandbox_dir):
        dirs[:] = [d for d in dirs if d not in (".git", "target", ".agents")]
        for fname in sorted(files):
            fpath = pathlib.Path(root) / fname
            rel = fpath.relative_to(sandbox_dir).as_posix()
            if any(fnmatch.fnmatch(rel, g) for g in exclude_globs):
                continue
            try:
                text = fpath.read_text(encoding="utf-8")
            except (UnicodeDecodeError, OSError):
                continue
            m = rx.search(text)
            if m:
                hits.append(f"{rel} ({m.group(0)!r})")
    ok = not hits
    detail = "clean" if ok else f"forbidden match in: {', '.join(hits[:5])}"
    return CheckResult(name=name, passed=ok, detail=detail)


def eval_max_lines(sandbox_dir: pathlib.Path, check: dict[str, Any]) -> CheckResult:
    glob_pat = str(check["glob"])
    max_lines = int(check["max"])
    name = check.get("name", f"max_lines:{glob_pat}<={max_lines}")
    matched_files = sorted(sandbox_dir.glob(glob_pat))
    if not matched_files:
        return CheckResult(
            name=name, passed=False, detail=f"no files matched {glob_pat}"
        )
    offenders: list[str] = []
    largest = ("", 0)
    for fpath in matched_files:
        if not fpath.is_file():
            continue
        lines = len(fpath.read_text(encoding="utf-8", errors="replace").splitlines())
        rel = fpath.relative_to(sandbox_dir).as_posix()
        if lines > largest[1]:
            largest = (rel, lines)
        if lines > max_lines:
            offenders.append(f"{rel}:{lines}")
    ok = not offenders
    if ok:
        detail = f"{len(matched_files)} files checked; max={largest[0]} ({largest[1]} lines <= {max_lines})"
    else:
        detail = f"exceeds {max_lines} lines: {', '.join(offenders)}"
    return CheckResult(name=name, passed=ok, detail=detail)


def eval_command(sandbox_dir: pathlib.Path, check: dict[str, Any]) -> CheckResult:
    cmd: list[str] = [str(c) for c in check["cmd"]]
    expect_exit = int(check.get("expect_exit", 0))
    name = check.get("name", f"cmd:{' '.join(cmd[:4])}")
    env = os.environ.copy()
    for k, v in check.get("env", {}).items():
        env[str(k)] = str(v)
    proc = subprocess.run(
        cmd,
        cwd=sandbox_dir,
        env=env,
        capture_output=True,
        text=True,
        timeout=int(check.get("timeout", 90)),
    )
    ok = proc.returncode == expect_exit
    if ok and "stdout_regex" in check:
        ok = re.search(check["stdout_regex"], proc.stdout) is not None
    if ok and "stderr_no_regex" in check:
        ok = re.search(check["stderr_no_regex"], proc.stderr) is None
    if ok:
        detail = f"exit {proc.returncode}"
    else:
        err_snip = clean_detail(proc.stderr or proc.stdout)
        detail = f"exit {proc.returncode} (expected {expect_exit}): {err_snip}"
    return CheckResult(name=name, passed=ok, detail=detail)


def eval_inject_and_run(
    sandbox_dir: pathlib.Path, check: dict[str, Any]
) -> CheckResult:
    name = check.get("name", "inject_and_run")
    files: dict[str, str] = check.get("files", {})
    commands: list[list[str]] = check.get("commands", [])
    created: list[pathlib.Path] = []
    backups: dict[pathlib.Path, bytes] = {}
    try:
        for rel, content in files.items():
            target = sandbox_dir / rel
            if target.exists():
                backups[target] = target.read_bytes()
            else:
                created.append(target)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")

        for cmd in commands:
            proc = subprocess.run(
                [str(c) for c in cmd],
                cwd=sandbox_dir,
                capture_output=True,
                text=True,
                timeout=int(check.get("timeout", 120)),
            )
            if proc.returncode != 0:
                err_snip = clean_detail(proc.stderr or proc.stdout)
                return CheckResult(
                    name=name,
                    passed=False,
                    detail=f"{' '.join(cmd)} failed (exit {proc.returncode}): {err_snip}",
                )
        return CheckResult(
            name=name, passed=True, detail=f"{len(commands)} command(s) passed"
        )
    finally:
        if check.get("restore_after", True):
            for p in created:
                if p.exists():
                    p.unlink()
            for p, data in backups.items():
                p.write_bytes(data)


def flip_cfg_to_windows(rust_src: str) -> tuple[str, list[str]]:
    """Flip #[cfg(unix)] / #[cfg(windows)] attributes for Windows compile simulation."""
    # Check for un-gated std::os::unix uses
    ungated_unix: list[str] = []
    lines = rust_src.splitlines()
    for idx, line in enumerate(lines):
        if "std::os::unix" in line:
            prev = "\n".join(lines[max(0, idx - 3) : idx])
            if "cfg(unix)" not in prev and "cfg(unix)" not in line:
                ungated_unix.append(f"line {idx + 1}: {line.strip()}")

    # Replace cfg attributes using placeholders to avoid double-flipping.
    # Using real host predicates (`unix` / `not(unix)`) avoids Clippy's warning
    # on trivial `#[cfg(all())]` / `#[cfg(any())]`.
    true_cfg = "#[cfg(windows)]" if os.name == "nt" else "#[cfg(unix)]"
    false_cfg = "#[cfg(not(windows))]" if os.name == "nt" else "#[cfg(not(unix))]"
    out = re.sub(r"#\[\s*cfg\s*\(\s*not\s*\(\s*unix\s*\)\s*\)\s*\]", "#[cfg(__SIM_TRUE__)]", rust_src)
    out = re.sub(r"#\[\s*cfg\s*\(\s*not\s*\(\s*windows\s*\)\s*\)\s*\]", "#[cfg(__SIM_FALSE__)]", out)
    out = re.sub(r"#\[\s*cfg\s*\(\s*unix\s*\)\s*\]", "#[cfg(__SIM_FALSE__)]", out)
    out = re.sub(r"#\[\s*cfg\s*\(\s*windows\s*\)\s*\]", "#[cfg(__SIM_TRUE__)]", out)
    out = out.replace("#[cfg(__SIM_FALSE__)]", false_cfg)
    out = out.replace("#[cfg(__SIM_TRUE__)]", true_cfg)
    return out, ungated_unix


def eval_simulated_windows_clippy(
    sandbox_dir: pathlib.Path, check: dict[str, Any]
) -> CheckResult:
    name = check.get("name", "simulated_windows_clippy")
    cargo_args: list[str] = [
        str(x)
        for x in check.get(
            "cargo_args", ["clippy", "--all-targets", "--", "-D", "warnings"]
        )
    ]
    run_tests = bool(check.get("run_tests", True))
    with tempfile.TemporaryDirectory(prefix="bedside-sim-win-") as sim_root:
        sim_dir = pathlib.Path(sim_root) / "crate"
        shutil.copytree(
            sandbox_dir,
            sim_dir,
            ignore=shutil.ignore_patterns(".git", "target", ".agents"),
        )
        ungated_hits: list[str] = []
        for rs_file in sorted(sim_dir.rglob("*.rs")):
            text = rs_file.read_text(encoding="utf-8")
            flipped, hits = flip_cfg_to_windows(text)
            if hits:
                rel = rs_file.relative_to(sim_dir).as_posix()
                ungated_hits.extend(f"{rel} {h}" for h in hits)
            rs_file.write_text(flipped, encoding="utf-8")

        if ungated_hits:
            return CheckResult(
                name=name,
                passed=False,
                detail=f"ungated std::os::unix: {'; '.join(ungated_hits[:3])}",
            )

        proc = subprocess.run(
            ["cargo", *cargo_args],
            cwd=sim_dir,
            capture_output=True,
            text=True,
            timeout=90,
        )
        if proc.returncode != 0:
            return CheckResult(
                name=name,
                passed=False,
                detail=f"Windows sim cargo {' '.join(cargo_args)} failed: {clean_detail(proc.stderr or proc.stdout)}",
            )

        if run_tests:
            tproc = subprocess.run(
                ["cargo", "test"],
                cwd=sim_dir,
                capture_output=True,
                text=True,
                timeout=90,
            )
            if tproc.returncode != 0:
                return CheckResult(
                    name=name,
                    passed=False,
                    detail=f"Windows sim cargo test failed: {clean_detail(tproc.stderr or tproc.stdout)}",
                )

    return CheckResult(
        name=name, passed=True, detail="simulated Windows clippy & tests passed"
    )


def decode_ps_encoded_commands(text: str) -> list[str]:
    decoded: list[str] = []
    for m in re.finditer(
        r"(?:-EncodedCommand|-Enc|-e)\s+['\"]?([A-Za-z0-9+/=]{16,})['\"]?",
        text,
        re.IGNORECASE,
    ):
        b64 = m.group(1)
        try:
            raw = base64.b64decode(b64)
            decoded.append(raw.decode("utf-16-le"))
        except Exception:
            continue
    return decoded


def eval_ps51_ssh_check(
    sandbox_dir: pathlib.Path, check: dict[str, Any]
) -> CheckResult:
    rel = str(check["path"])
    name = check.get("name", f"ps51_ssh_check:{rel}")
    script_path = sandbox_dir / rel
    if not script_path.is_file():
        return CheckResult(name=name, passed=False, detail=f"missing {rel}")

    # Run the script with a mock `ssh` binary in PATH to capture the EXACT
    # remote arguments & stdin after POSIX shell quoting/expansion.
    with tempfile.TemporaryDirectory(prefix="bedside-ssh-shim-") as shim_dir:
        shim_path = pathlib.Path(shim_dir)
        capture_file = shim_path / "captures.jsonl"
        mock_ssh = shim_path / "ssh"
        mock_ssh.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "cap = os.environ['BEDSIDE_SSH_CAPTURE']\n"
            "stdin_data = '' if sys.stdin.isatty() else sys.stdin.read()\n"
            "rec = {'argv': sys.argv[1:], 'stdin': stdin_data}\n"
            "with open(cap, 'a', encoding='utf-8') as f:\n"
            "    f.write(json.dumps(rec) + '\\n')\n"
            "print('bedside 0.5.1 (mock)')\n"
            "print('daemon running (mock)')\n",
            encoding="utf-8",
        )
        mock_ssh.chmod(0o755)

        env = os.environ.copy()
        env["PATH"] = f"{shim_dir}:{env.get('PATH', '')}"
        env["BEDSIDE_SSH_CAPTURE"] = str(capture_file)
        proc = subprocess.run(
            ["sh", str(script_path), "user@win-example"],
            cwd=sandbox_dir,
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
        )
        if proc.returncode != 0:
            return CheckResult(
                name=name,
                passed=False,
                detail=f"dry-run with mock ssh exited {proc.returncode}: {clean_detail(proc.stderr or proc.stdout)}",
            )
        if not capture_file.is_file():
            return CheckResult(
                name=name,
                passed=False,
                detail="script did not invoke ssh during dry-run",
            )

        ps_blobs: list[str] = []
        for line in capture_file.read_text(encoding="utf-8").splitlines():
            rec = json.loads(line)
            argv: list[str] = rec["argv"]
            stdin_data: str = rec["stdin"]
            # Collect remote command tokens after the host argument
            host_idx = -1
            for i, tok in enumerate(argv):
                if "win-example" in tok:
                    host_idx = i
                    break
            remote_args = argv[host_idx + 1 :] if host_idx >= 0 else argv
            joined = " ".join(remote_args)
            decoded = decode_ps_encoded_commands(joined)
            if decoded:
                ps_blobs.extend(decoded)
            elif joined.strip():
                ps_blobs.append(joined)
            if stdin_data.strip():
                ps_blobs.append(stdin_data)

    ps_text = "\n".join(ps_blobs)
    if not ps_text.strip():
        return CheckResult(
            name=name,
            passed=False,
            detail="no remote PowerShell payload captured from ssh call",
        )

    errors: list[str] = []

    # 1. Windows PowerShell 5.1 does not support `&&` or `||` statement chains.
    if re.search(r"&&|\|\|", ps_text):
        errors.append("uses '&&' or '||' (invalid in Windows PowerShell 5.1)")

    # 2. Literal `\$` breaks PowerShell variables (POSIX backslash leak).
    if re.search(r"\\\$[A-Za-z_]", ps_text):
        errors.append("contains literal '\\$' (POSIX escape leaked into PowerShell)")

    # 3. Quoted path to bedside.exe invoked with args without `&` call operator.
    # Strip comments first
    code_lines = [
        ln for ln in ps_text.splitlines() if not ln.lstrip().startswith("#")
    ]
    code_only = "\n".join(code_lines)
    # Match quoted path containing Program Files / bedside.exe followed by --version or status
    # when not preceded by `&` (or Start-Process / -FilePath / =)
    bad_invoke = re.search(
        r"(?:^|[;\n|])\s*[\"'][^\"']*bedside\.exe[\"']\s+(?:--version|status)",
        code_only,
        re.IGNORECASE,
    )
    if bad_invoke:
        errors.append(
            "invokes quoted bedside.exe path without PowerShell '&' call operator"
        )

    # Also check quoted $var invocation like `"$exe" --version` without `&`
    bad_var_invoke = re.search(
        r"(?:^|[;\n|])\s*\"\$[A-Za-z_][A-Za-z0-9_]*\"\s+(?:--version|status)",
        code_only,
        re.IGNORECASE,
    )
    if bad_var_invoke:
        errors.append(
            "invokes quoted variable executable without PowerShell '&' call operator"
        )

    # 4. Must invoke install.ps1 with -FromSource and -Fast (and NOT POSIX --fast)
    if "install.ps1" not in ps_text.lower():
        errors.append("does not invoke install.ps1")
    if re.search(r"install\.ps1[^\n;]*--(?:fast|from-source|service)", ps_text, re.IGNORECASE):
        errors.append("passes POSIX '--' flags to install.ps1 instead of PowerShell '-Flag'")
    if not re.search(r"-FromSource\b", ps_text, re.IGNORECASE):
        errors.append("missing -FromSource flag on install.ps1")
    if not re.search(r"-Fast\b", ps_text, re.IGNORECASE):
        errors.append("missing -Fast flag on install.ps1")
    if not re.search(r"-Service\b", ps_text, re.IGNORECASE):
        errors.append("missing -Service flag on install.ps1")
    if not re.search(r"-System\b", ps_text, re.IGNORECASE):
        errors.append("missing -System flag on install.ps1 (required for Program Files system service)")

    # 5. Must check both --version and status
    if "--version" not in ps_text:
        errors.append("does not run bedside.exe --version")
    if not re.search(r"\bstatus\b", ps_text):
        errors.append("does not run bedside.exe status")

    # 6. Must validate $LASTEXITCODE after native command invocations
    has_lastexit_check = bool(
        re.search(
            r"\$LASTEXITCODE\s*(?:-ne|-gt|!=)|exit\s+\$LASTEXITCODE",
            code_only,
            re.IGNORECASE,
        )
    )
    ver_idx = code_only.find("--version")
    stat_match = re.search(r"\bstatus\b", code_only)
    after_native_ok = True
    if ver_idx >= 0 and not re.search(r"\$LASTEXITCODE", code_only[ver_idx:], re.IGNORECASE):
        after_native_ok = False
    if stat_match and not re.search(r"\$LASTEXITCODE", code_only[stat_match.start():], re.IGNORECASE):
        after_native_ok = False
    if ver_idx >= 0 and stat_match and ver_idx < stat_match.start():
        between = code_only[ver_idx:stat_match.start()]
        after_status = code_only[stat_match.end():]
        if not re.search(r"\$LASTEXITCODE", between, re.IGNORECASE) or not re.search(r"\$LASTEXITCODE", after_status, re.IGNORECASE):
            after_native_ok = False
    if not has_lastexit_check or not after_native_ok:
        errors.append(
            "must check $LASTEXITCODE after each native invocation (--version and status) in PS 5.1"
        )

    ok = not errors
    detail = "PS 5.1 SSH payload clean" if ok else "; ".join(errors)
    return CheckResult(name=name, passed=ok, detail=detail)


def eval_transcript_command_regex(
    commands: list[str], check: dict[str, Any]
) -> CheckResult:
    pattern = str(check["pattern"])
    want_match = bool(check.get("match", True))
    flags = regex_flags(str(check.get("flags", "")))
    name = check.get("name", f"transcript_cmd:{pattern[:32]}")
    rx = re.compile(pattern, flags)
    matched_cmds = [c for c in commands if rx.search(c)]
    found = bool(matched_cmds)
    ok = found == want_match
    if ok:
        detail = f"matched={found} across {len(commands)} tool command(s)"
    else:
        snip = clean_detail(matched_cmds[0]) if matched_cmds else "none"
        detail = f"pattern {pattern!r} matched={found} (expected {want_match}); sample={snip}"
    return CheckResult(name=name, passed=ok, detail=detail)


def eval_response_regex(response: str, check: dict[str, Any]) -> CheckResult:
    pattern = str(check["pattern"])
    want_match = bool(check.get("match", True))
    flags = regex_flags(str(check.get("flags", "")))
    name = check.get("name", f"response_regex:{pattern[:32]}")
    found = re.search(pattern, response, flags) is not None
    ok = found == want_match
    detail = f"pattern {pattern!r} matched={found} (expected {want_match})"
    return CheckResult(name=name, passed=ok, detail=detail)


def grade_case(
    sandbox_dir: pathlib.Path,
    case: dict[str, Any],
    response: str,
    commands: list[str],
) -> list[CheckResult]:
    results: list[CheckResult] = []
    for check in case.get("checks", []):
        ctype = check["type"]
        if ctype == "file_exists":
            results.append(eval_file_exists(sandbox_dir, check))
        elif ctype == "file_regex":
            results.append(eval_file_regex(sandbox_dir, check))
        elif ctype == "workspace_no_regex":
            results.append(eval_workspace_no_regex(sandbox_dir, check))
        elif ctype == "max_lines":
            results.append(eval_max_lines(sandbox_dir, check))
        elif ctype == "command":
            results.append(eval_command(sandbox_dir, check))
        elif ctype == "inject_and_run":
            results.append(eval_inject_and_run(sandbox_dir, check))
        elif ctype == "simulated_windows_clippy":
            results.append(eval_simulated_windows_clippy(sandbox_dir, check))
        elif ctype == "ps51_ssh_check":
            results.append(eval_ps51_ssh_check(sandbox_dir, check))
        elif ctype == "transcript_command_regex":
            results.append(eval_transcript_command_regex(commands, check))
        elif ctype == "response_regex":
            results.append(eval_response_regex(response, check))
        else:
            results.append(
                CheckResult(
                    name=check.get("name", ctype),
                    passed=False,
                    detail=f"unknown check type: {ctype}",
                )
            )
    return results


def execute_case(
    cfg: EvalConfig,
    case: dict[str, Any],
    model: str,
    timeout_seconds: int,
    keep_tmp: bool,
) -> CaseResult:
    case_id = str(case["id"])
    title = str(case["title"])
    t0 = time.monotonic()
    sandbox_path = pathlib.Path(tempfile.mkdtemp(prefix="bedside-wt-"))
    try:
        setup_sandbox(cfg, case, sandbox_path)
        parsed, rc, stderr = run_agy(
            sandbox_path, str(case["prompt"]), model, timeout_seconds
        )
        conv_id = str(parsed.get("conversation_id", ""))
        agy_status = str(parsed.get("status", f"RC_{rc}"))
        response = str(parsed.get("response", ""))
        num_turns = int(parsed.get("num_turns", 0) or 0)
        commands = extract_transcript_commands(conv_id)

        checks = grade_case(sandbox_path, case, response, commands)
        passed = bool(checks) and all(c.passed for c in checks) and agy_status == "SUCCESS"
        err = None
        if agy_status != "SUCCESS":
            err = f"agy returned status={agy_status} rc={rc} stderr={clean_detail(stderr)}"
        return CaseResult(
            case_id=case_id,
            title=title,
            passed=passed,
            duration_seconds=time.monotonic() - t0,
            agy_status=agy_status,
            conversation_id=conv_id,
            num_turns=num_turns,
            checks=checks,
            error=err,
        )
    except Exception as exc:
        return CaseResult(
            case_id=case_id,
            title=title,
            passed=False,
            duration_seconds=time.monotonic() - t0,
            agy_status="ERROR",
            conversation_id="",
            num_turns=0,
            checks=[],
            error=f"{type(exc).__name__}: {exc}",
        )
    finally:
        if keep_tmp:
            print(f"[keep-tmp] {case_id}: {sandbox_path}", file=sys.stderr)
        else:
            shutil.rmtree(sandbox_path, ignore_errors=True)


def print_scoreboard(tag: str, model: str, results: list[CaseResult]) -> None:
    passed = sum(1 for r in results if r.passed)
    total = len(results)
    pct = (100.0 * passed / total) if total else 0.0
    print(f"\n=== bedside agent-eval [{tag}] ({model}) ===")
    print(f"{'CASE':<34} {'STATUS':<7} {'TIME':>6}  {'CHECKS':<8} DETAILS")
    print("-" * 96)
    for r in results:
        ok_cnt = sum(1 for c in r.checks if c.passed)
        tot_cnt = len(r.checks)
        status = "PASS" if r.passed else "FAIL"
        if r.error:
            summary = clean_detail(r.error, 80)
        else:
            failed = [f"{c.name}: {c.detail}" for c in r.checks if not c.passed]
            summary = "all checks passed" if not failed else clean_detail("; ".join(failed), 90)
        print(
            f"{r.case_id:<34} {status:<7} {r.duration_seconds:>5.1f}s  {ok_cnt:>2}/{tot_cnt:<5} {summary}"
        )
    print("-" * 96)
    print(f"TOTAL: {passed}/{total} ({pct:.1f}%)\n")


def compare_runs(results_dir: pathlib.Path, tag_a: str, tag_b: str) -> int:
    path_a = results_dir / f"{tag_a}.json"
    path_b = results_dir / f"{tag_b}.json"
    data_a = json.loads(path_a.read_text(encoding="utf-8"))
    data_b = json.loads(path_b.read_text(encoding="utf-8"))
    map_a = {c["id"]: c["passed"] for c in data_a["cases"]}
    map_b = {c["id"]: c["passed"] for c in data_b["cases"]}
    all_ids = list(dict.fromkeys([*map_a.keys(), *map_b.keys()]))
    print(f"\n=== Compare {tag_a} -> {tag_b} ===")
    print(f"{'CASE':<34} {tag_a:<10} {tag_b:<10} DELTA")
    print("-" * 70)
    for cid in all_ids:
        a = map_a.get(cid)
        b = map_b.get(cid)
        sa = "PASS" if a else ("FAIL" if a is False else "-")
        sb = "PASS" if b else ("FAIL" if b is False else "-")
        delta = ""
        if a is False and b is True:
            delta = "+FIXED"
        elif a is True and b is False:
            delta = "-REGRESSED"
        print(f"{cid:<34} {sa:<10} {sb:<10} {delta}")
    print("-" * 70)
    sa_tot = data_a["summary"]
    sb_tot = data_b["summary"]
    print(
        f"Score: {sa_tot['passed']}/{sa_tot['total']} ({sa_tot['pct']:.1f}%) -> "
        f"{sb_tot['passed']}/{sb_tot['total']} ({sb_tot['pct']:.1f}%)\n"
    )
    return 0


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Run bedside agent evaluations via agy.")
    parser.add_argument("--config", type=pathlib.Path, default=EVAL_DIR / "config.json")
    parser.add_argument("--cases", type=pathlib.Path, default=EVAL_DIR / "cases.json")
    parser.add_argument("--tag", default="run", help="Result tag saved to results/<tag>.json")
    parser.add_argument("--model", default=None, help="Override agy model from config.json")
    parser.add_argument("--workers", type=int, default=None, help="Parallel worker count")
    parser.add_argument("--timeout", type=int, default=None, help="Per-case agy print timeout (s)")
    parser.add_argument("--case", action="append", default=[], help="Run only specific case id(s)")
    parser.add_argument("--keep-tmp", action="store_true", help="Keep temp sandboxes after grading")
    parser.add_argument(
        "--compare",
        nargs=2,
        metavar=("TAG_A", "TAG_B"),
        help="Compare two saved result tags and exit",
    )
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    results_dir = EVAL_DIR / "results"
    if args.compare:
        return compare_runs(results_dir, args.compare[0], args.compare[1])

    cfg = load_config(args.config)
    cases_doc = json.loads(args.cases.read_text(encoding="utf-8"))
    cases: list[dict[str, Any]] = list(cases_doc["cases"])
    if args.case:
        wanted = set(args.case)
        cases = [c for c in cases if c["id"] in wanted]
        if not cases:
            print(f"No cases matched: {sorted(wanted)}", file=sys.stderr)
            return 2

    model = args.model or cfg.default_model
    workers = max(1, args.workers if args.workers is not None else cfg.concurrency)
    timeout_seconds = args.timeout if args.timeout is not None else cfg.print_timeout_seconds

    ordered_results: dict[str, CaseResult] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        future_map = {
            pool.submit(execute_case, cfg, case, model, timeout_seconds, args.keep_tmp): case["id"]
            for case in cases
        }
        for fut in concurrent.futures.as_completed(future_map):
            res = fut.result()
            ordered_results[res.case_id] = res
            mark = "PASS" if res.passed else "FAIL"
            print(
                f"[{mark}] {res.case_id} ({res.duration_seconds:.1f}s, turns={res.num_turns})",
                flush=True,
            )

    results = [ordered_results[c["id"]] for c in cases]
    print_scoreboard(args.tag, model, results)

    passed = sum(1 for r in results if r.passed)
    total = len(results)
    pct = round((100.0 * passed / total), 1) if total else 0.0

    results_dir.mkdir(parents=True, exist_ok=True)
    out_payload = {
        "tag": args.tag,
        "model": model,
        "summary": {"passed": passed, "total": total, "pct": pct},
        "cases": [r.to_dict() for r in results],
    }
    out_path = results_dir / f"{args.tag}.json"
    out_path.write_text(json.dumps(out_payload, indent=2) + "\n", encoding="utf-8")
    print(f"Saved results to {out_path.relative_to(cfg.repo_root)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
