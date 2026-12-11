#!/usr/bin/env python3
"""Merge build-times.sh CSVs into docs/shootout/builds.csv and a Markdown table.

    build-table.py OUT.csv IN.csv [IN.csv ...]

Rows with a non-zero exit status are dropped. Rows can be excluded with
EXCLUDE="host:port,host:port" (e.g. runs known to be invalid).
"""
import csv, os, statistics, sys, collections

out, ins = sys.argv[1], sys.argv[2:]
excl = set(filter(None, os.environ.get("EXCLUDE", "").split(",")))
rows = []
for p in ins:
    for r in csv.DictReader(open(p)):
        if r["status"] != "0" or f'{r["host"]}:{r["port"]}' in excl:
            continue
        rows.append(r)
with open(out, "w", newline="") as f:
    w = csv.writer(f)
    w.writerow(["host", "port", "kind", "seconds", "command"])
    for r in rows:
        w.writerow([r["host"], r["port"], r["kind"], r["seconds"], r["command"]])
d = collections.defaultdict(list)
for r in rows:
    d[(r["port"], r["host"], r["kind"])].append(float(r["seconds"]))
order = ["zig", "zig-warm", "rs", "c", "cpp", "odin", "go", "nim", "swift", "objc", "ts", "py",
         "java", "cs", "kt", "ktjvm", "lisp"]
hosts = ["mac", "gpu-box"]


def cell(v):
    if not v:
        return "n/a"
    if len(v) == 1:
        return f"{v[0]:.1f}"
    lo, hi = min(v), max(v)
    return f"{statistics.mean(v):.1f} ({lo:.1f}-{hi:.1f})" if hi - lo >= 0.1 else f"{statistics.mean(v):.1f}"


print("| port | clean, Mac | no-op, Mac | clean, gpu-box | no-op, gpu-box |")
print("|---|---|---|---|---|")
for p in order:
    print(f"| {p} | " + " | ".join(cell(d[(p, h, k)]) for h in hosts for k in ("clean", "noop")) + " |")
