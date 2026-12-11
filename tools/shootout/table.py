#!/usr/bin/env python3
"""Markdown table from summarize.py output: one row per port, hosts as columns.

    table.py SUMMARY.csv ROLE [--child]   (ROLE: daemon or tui)

Each cell: CPU % of one core (range of the sub-windows) and RSS MB mean / max.
With --child, the role's children (the vitals-rapl helper) are added to CPU.
"""
import csv, sys, collections
path, role = sys.argv[1], sys.argv[2]
child = "--child" in sys.argv
rows = list(csv.DictReader(open(path)))
hosts = [h for h in ("mac", "gpu-box", "nas") if any(r["host"] == h for r in rows)]
names = {"zig": "Zig", "rs": "Rust", "c": "C", "cpp": "C++", "odin": "Odin", "go": "Go", "nim": "Nim",
         "swift": "Swift", "objc": "Objective-C", "py": "Python", "ts": "TypeScript", "java": "Java",
         "cs": "C#", "kt": "Kotlin/Native", "ktjvm": "Kotlin/JVM", "lisp": "Common Lisp"}
d = {(r["host"], r["impl"], r["role"]): r for r in rows}
label = {"mac": "Mac (M1 Pro)", "gpu-box": "gpu-box", "nas": "nas"}
print("| port | " + " | ".join(f"{label[h]}: CPU % | {label[h]}: RSS MB mean / max" for h in hosts) + " |")
print("|---|" + "---|---|" * len(hosts))
for i in names:
    cells = []
    for h in hosts:
        r = d.get((h, i, role))
        if not r:
            cells += ["-", "-"]; continue
        c, lo, hi = float(r["cpu_pct"]), float(r["cpu_pct_min"]), float(r["cpu_pct_max"])
        k = d.get((h, i, role + "-child"))
        if child and k:
            c += float(k["cpu_pct"]); lo += float(k["cpu_pct_min"]); hi += float(k["cpu_pct_max"])
        cells += [f"{c:.3f} ({lo:.3f}-{hi:.3f})" if hi - lo >= 0.0005 else f"{c:.3f}",
                  f"{float(r['rss_mb_mean']):.1f} / {float(r['rss_mb_max']):.1f}"]
    print(f"| {names[i]} | " + " | ".join(cells) + " |")
