#!/usr/bin/env python3
"""Summarize sample.py output into per-implementation rows.

    summarize.py --windows N [--host NAME] [--window-label LABEL] PREFIX [PREFIX ...]

PREFIX is DIR/<tag> (reads <tag>-procs.csv and <tag>-env.csv). For every
implementation and role (daemon, tui; the rapl helper and other children are
reported as <role>-child) it prints a CSV row:

  host,window,impl,role,cpu_pct,cpu_pct_min,cpu_pct_max,rss_mb_mean,rss_mb_max,pids,seconds

cpu_pct is CPU time over the whole window as a percentage of one core;
cpu_pct_min/max are the lowest and highest of N equal sub-windows (the
spread); RSS is the mean and the maximum over all samples (summed over the
processes of that role, e.g. two TUIs). A second table, the background,
goes to <PREFIX>-background.csv: load averages, process counts and the
busiest other processes.
"""
import argparse, csv, collections, os, statistics


def load(prefix):
    procs = list(csv.DictReader(open(prefix + "-procs.csv")))
    env = list(csv.DictReader(open(prefix + "-env.csv")))
    return procs, env


def summarize(prefix, nwin, host, label, out):
    procs, env = load(prefix)
    times = sorted({float(r["t"]) for r in env})
    if len(times) < 2:
        return
    t0, t1 = times[0], times[-1]
    # cpu per (impl, role, pid) at each t; rss per (impl, role) per t
    cpu = collections.defaultdict(dict)
    rss = collections.defaultdict(lambda: collections.defaultdict(int))
    pids = collections.defaultdict(set)
    for r in procs:
        k = (r["impl"], r["role"])
        t = float(r["t"])
        cpu[k + (r["pid"],)][t] = float(r["cpu_s"])
        rss[k][t] += int(r["rss_kb"])
        pids[k].add(r["pid"])

    def used(k, a, b):
        """CPU seconds of key k between times a and b (per-pid deltas)."""
        s = 0.0
        for key, series in cpu.items():
            if key[:2] != k:
                continue
            ts = [t for t in sorted(series) if a <= t <= b]
            if len(ts) >= 2:
                s += max(0.0, series[ts[-1]] - series[ts[0]])
        return s

    edges = [t0 + (t1 - t0) * i / nwin for i in range(nwin + 1)]
    # snap edges to sample times
    edges = [min(times, key=lambda t: abs(t - e)) for e in edges]
    for k in sorted(rss):
        total = used(k, t0, t1) / (t1 - t0) * 100
        subs = [used(k, a, b) / (b - a) * 100 for a, b in zip(edges, edges[1:]) if b > a]
        vals = [v / 1024 for v in rss[k].values()]
        out.writerow([host, label, k[0], k[1], f"{total:.3f}", f"{min(subs):.3f}", f"{max(subs):.3f}",
                      f"{statistics.mean(vals):.1f}", f"{max(vals):.1f}", len(pids[k]), f"{t1 - t0:.0f}"])
    # background
    loads = [float(r["load1"]) for r in env]
    nprocs = [int(r["nprocs"]) for r in env]
    tops = collections.defaultdict(list)
    for r in env:
        for part in filter(None, r["top_other"].split("; ")):
            name, pct = part.rsplit(" ", 1)
            tops[name].append(float(pct.rstrip("%")))
    busiest = sorted(((sum(v) / len(env), n) for n, v in tops.items()), reverse=True)[:8]
    with open(prefix + "-background.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["host", "window", "seconds", "load1_mean", "load1_min", "load1_max", "procs_mean",
                    "procs_min", "procs_max", "busiest_other (mean % of a core over the window)"])
        w.writerow([host, label, f"{t1 - t0:.0f}", f"{statistics.mean(loads):.2f}", f"{min(loads):.2f}",
                    f"{max(loads):.2f}", f"{statistics.mean(nprocs):.0f}", min(nprocs), max(nprocs),
                    "; ".join(f"{n} {v:.0f}%" for v, n in busiest)])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--windows", type=int, default=3)
    ap.add_argument("--host", default="")
    ap.add_argument("--window-label", default="")
    ap.add_argument("--header", action="store_true")
    ap.add_argument("prefixes", nargs="+")
    a = ap.parse_args()
    import sys
    w = csv.writer(sys.stdout)
    if a.header:
        w.writerow(["host", "window", "impl", "role", "cpu_pct", "cpu_pct_min", "cpu_pct_max",
                    "rss_mb_mean", "rss_mb_max", "pids", "seconds"])
    for p in a.prefixes:
        summarize(p, a.windows, a.host or os.path.basename(p), a.window_label, w)


if __name__ == "__main__":
    main()
