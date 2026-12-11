#!/usr/bin/env python3
"""Summarize latency.sh output.

    lat-table.py OUT.csv HOST=FILE.jsonl ...      writes a CSV, prints Markdown

Per host, port and test: median, min and max of wall time (ms), median CPU
time, peak RSS and output size (export throughput is output MB per
second, since each port exports its own daemon's history). Import throughput is rows per second (77,159 rows in the
standard archive). For first-frame: first paint and full frame medians.
"""
import csv, json, statistics, sys
ROWS = 77159
names = {"zig": "Zig", "rs": "Rust", "c": "C", "cpp": "C++", "odin": "Odin", "go": "Go", "nim": "Nim",
         "swift": "Swift", "objc": "Objective-C", "py": "Python", "ts": "TypeScript", "java": "Java",
         "cs": "C#", "kt": "Kotlin/Native", "ktjvm": "Kotlin/JVM", "lisp": "Common Lisp"}
out = sys.argv[1]
data = {}
for a in sys.argv[2:]:
    host, path = a.split("=", 1)
    for line in open(path):
        d = json.loads(line)
        data.setdefault((host, d["impl"], d["test"]), []).append(d)
rows = []
for (host, impl, test), runs in sorted(data.items()):
    if test == "first-frame":
        fp = [r["first_paint"] for r in runs if r.get("first_paint") is not None]
        ff = [r["full_frame"] for r in runs if r.get("full_frame") is not None]
        rows.append(dict(host=host, impl=impl, test="first-paint", n=len(fp),
                         ms_median=round(statistics.median(fp), 1) if fp else "", ms_min=round(min(fp), 1) if fp else "",
                         ms_max=round(max(fp), 1) if fp else "", cpu_ms_median="", maxrss_mb="", failed=len(runs) - len(fp), out_mb=""))
        rows.append(dict(host=host, impl=impl, test="full-frame", n=len(ff),
                         ms_median=round(statistics.median(ff), 1) if ff else "", ms_min=round(min(ff), 1) if ff else "",
                         ms_max=round(max(ff), 1) if ff else "", cpu_ms_median="", maxrss_mb="", failed=len(runs) - len(ff), out_mb=""))
        continue
    ok = [r for r in runs if r["rc"] == 0]
    w = [r["wall_s"] * 1000 for r in ok]
    rows.append(dict(host=host, impl=impl, test=test, n=len(ok),
                     ms_median=round(statistics.median(w), 1) if w else "", ms_min=round(min(w), 1) if w else "",
                     ms_max=round(max(w), 1) if w else "",
                     cpu_ms_median=round(statistics.median([r["cpu_s"] * 1000 for r in ok]), 1) if ok else "",
                     maxrss_mb=max(r["maxrss_mb"] for r in ok) if ok else "", failed=len(runs) - len(ok),
                     out_mb=round(statistics.median([r["out_bytes"] for r in ok]) / 1e6, 2) if ok else ""))
with open(out, "w", newline="") as f:
    wr = csv.DictWriter(f, fieldnames=list(rows[0]))
    wr.writeheader(); wr.writerows(rows)
idx = {(r["host"], r["impl"], r["test"]): r for r in rows}
hosts = [h for h in ("mac", "gpu-box", "nas") if any(k[0] == h for k in idx)]
label = {"mac": "Mac (M1 Pro)", "gpu-box": "gpu-box", "nas": "nas"}
def cell(h, i, t, rate=False, mbs=False):
    r = idx.get((h, i, t))
    if not r or r["ms_median"] == "":
        return "fail" if r else "-"
    if mbs:
        return f"{r['out_mb'] / (r['ms_median'] / 1000):.1f}"
    if rate:
        return f"{ROWS / (r['ms_median'] / 1000) / 1000:.0f}k"
    m = r["ms_median"]
    s = f"{m:.0f}" if m >= 10 else f"{m:.1f}"
    if r["failed"]:
        s += f" ({r['failed']} failed)"
    return s
tests = [("first-paint", "first paint"), ("full-frame", "full frame"), ("dump", "--dump"),
         ("export-1d", "export 1d"), ("export-1d", "export 1d MB/s"), ("export-7d", "export 7d"), ("summary-1d", "summary 1d"),
         ("summary-7d", "summary 7d"), ("import", "import (ms)"), ("import", "import rows/s")]
def runs(h):
    ns = sorted({r["n"] + r["failed"] for k, r in idx.items() if k[0] == h and k[2] != "import"})
    ni = sorted({r["n"] + r["failed"] for k, r in idx.items() if k[0] == h and k[2] == "import"})
    s = "median of " + "/".join(map(str, ns))
    if ni and ni != ns:
        s += "; import median of " + "/".join(map(str, ni))
    return s
for h in hosts:
    print(f"\n**{label[h]}** ({runs(h)}, ms)\n")
    print("| port | " + " | ".join(t[1] for t in tests) + " |")
    print("|---|" + "---|" * len(tests))
    for i in names:
        print(f"| {names[i]} | " + " | ".join(cell(h, i, t, rate=(lab == 'import rows/s'), mbs=lab.endswith('MB/s')) for t, lab in tests) + " |")
