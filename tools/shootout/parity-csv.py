#!/usr/bin/env python3
"""Turn testlangs/parity/run.sh results.json into a path-free CSV and a per-port summary.

    parity-csv.py HOST RESULTS.json OUT.csv

OUT.csv: host,check,impl,status,n,bad (one row per check and port; the
detail and example fields, which hold absolute paths, are left out).
Prints a Markdown summary row per port: checks passed / total, excluding
the dump-real-daemon-* checks (live values that move between the frames
of a running daemon, so they differ by timing, not by port), and the
non-passing checks by name.
"""
import collections, csv, json, os, sys
host, src, out = sys.argv[1:4]
d = json.load(open(src))
rows = []
for key, v in d.items():
    check, impl = key.split("|", 1)
    impl = os.path.basename(impl).replace("vitals-", "")
    rows.append(dict(host=host, check=check, impl=impl, status=v["status"], n=v.get("n", ""), bad=v.get("bad", "")))
with open(out, "w", newline="") as f:
    w = csv.DictWriter(f, fieldnames=list(rows[0])); w.writeheader(); w.writerows(rows)
GOOD = {"identical", "ok", "-"}
per = collections.defaultdict(list)
for r in rows:
    if r["check"].startswith("dump-real-daemon-"):
        continue
    per[r["impl"]].append(r)
for impl in ["zig", "rs", "c", "cpp", "odin", "go", "nim", "swift", "objc", "py", "ts", "java", "cs", "kt", "ktjvm", "lisp"]:
    rs = per.get(impl, [])
    good = sum(r["status"] in GOOD for r in rs)
    bad = ["%s %s%s" % (r["check"], r["status"], " %s/%s" % (r["bad"], r["n"]) if r["n"] != "" and r["bad"] != "" else "")
           for r in rs if r["status"] not in GOOD]
    print("| %s | %d/%d | %s |" % (impl, good, len(rs), "; ".join(bad) or "none"))
