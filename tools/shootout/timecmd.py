#!/usr/bin/env python3
"""Run a command N times; print wall time, CPU time and peak RSS of each run.

    timecmd.py [-n 5] [--timeout 300] [--fresh-dir DIR] [--label L] -- CMD ARGS...

Output is one JSON line per run (label, run, wall_s, cpu_s, maxrss_mb, rc,
out_bytes). stdout of the command is counted and discarded. With --fresh-dir,
every run gets a new empty directory DIR/run-<i>, substituted for {dir} in
the arguments (a scratch data dir; nothing is deleted here).
"""
import argparse, json, os, subprocess, sys, time

ap = argparse.ArgumentParser()
ap.add_argument("-n", type=int, default=5)
ap.add_argument("--timeout", type=float, default=300)
ap.add_argument("--fresh-dir")
ap.add_argument("--label", default="")
ap.add_argument("cmd", nargs=argparse.REMAINDER)
a = ap.parse_args()
cmd = a.cmd[1:] if a.cmd and a.cmd[0] == "--" else a.cmd
scale = 1 / (1024 * 1024) if sys.platform == "darwin" else 1 / 1024  # ru_maxrss: bytes vs KiB
for i in range(a.n):
    argv = cmd
    if a.fresh_dir:
        d = os.path.join(a.fresh_dir, f"run-{i}")
        os.makedirs(d)
        argv = [x.replace("{dir}", d) for x in cmd]
    t0 = time.monotonic()
    p = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL)
    n = 0
    deadline = t0 + a.timeout
    while True:
        chunk = p.stdout.read(65536)
        if not chunk:
            break
        n += len(chunk)
        if time.monotonic() > deadline:
            p.kill()
            break
    _, status, ru = os.wait4(p.pid, 0)
    wall = time.monotonic() - t0
    rc = os.waitstatus_to_exitcode(status)
    print(json.dumps({"label": a.label, "run": i, "wall_s": round(wall, 4),
                      "cpu_s": round(ru.ru_utime + ru.ru_stime, 4),
                      "maxrss_mb": round(ru.ru_maxrss * scale, 1), "rc": rc, "out_bytes": n}), flush=True)
