#!/usr/bin/env python3
"""Sample the CPU time and RSS of every vitals process on this machine.

    sample.py --duration 1800 --interval 10 --out DIR [--tag NAME] [--start-at EPOCH]

Every INTERVAL seconds it records, for each vitals daemon and TUI (and their
children, such as the vitals-rapl helper), the cumulative CPU time and the
resident set size; and for the machine the load averages, the process count
and the ten busiest other processes over the last interval (the background).

Writes DIR/<tag>-procs.csv (one row per process per sample) and
DIR/<tag>-env.csv (one row per sample). summarize.py turns them into tables.
Standard library only; runs on Linux and macOS. It only reads.
"""
import argparse, csv, os, re, subprocess, sys, time

LINUX = sys.platform.startswith("linux")
TICK = os.sysconf("SC_CLK_TCK") if LINUX else 100
IMPL_RE = re.compile(r"vitals(?:-(zig|rs|c|cpp|odin|go|swift|nim|objc|ts|cs|kt|lisp))?$")


def impl_of(args):
    """Implementation name for a vitals process's argument string, else None."""
    words = args.split()
    if not words:
        return None
    first = os.path.basename(words[0])
    m = IMPL_RE.match(first)
    if m:
        return m.group(1) or "rs"  # plain vitals is the Rust build
    if first == "bun" and "vitals-ts" in args:
        return "ts"
    if first.lower().startswith("python") and "vitals_py" in args:
        return "py"
    if first == "java" and "vitals-ktjvm" in args:
        return "ktjvm"
    if first == "java" and "vitals-java" in args:
        return "java"
    return None


def mac_secs(t):
    secs = 0.0
    for part in t.replace("-", ":").split(":"):
        secs = secs * 60 + float(part)
    return secs


def snapshot():
    """{pid: (ppid, rss_kb, cpu_s, args)} for every process."""
    procs = {}
    if LINUX:
        for d in os.listdir("/proc"):
            if not d.isdigit():
                continue
            try:
                with open(f"/proc/{d}/stat", "rb") as f:
                    s = f.read().decode(errors="replace")
                rp = s.rindex(")")
                comm = s[s.index("(") + 1:rp]
                fields = s[rp + 2:].split()
                ppid = int(fields[1])
                cpu = (int(fields[11]) + int(fields[12])) / TICK
                rss = int(fields[21]) * (os.sysconf("SC_PAGE_SIZE") // 1024)
                try:
                    with open(f"/proc/{d}/cmdline", "rb") as f:
                        args = f.read().replace(b"\0", b" ").decode(errors="replace").strip()
                except OSError:
                    args = ""
                procs[int(d)] = (ppid, rss, cpu, args or f"[{comm}]")
            except (OSError, ValueError, IndexError):
                continue
    else:
        out = subprocess.run(["ps", "-axo", "pid=,ppid=,rss=,time=,args="],
                             capture_output=True, text=True, timeout=20).stdout
        for line in out.splitlines():
            p = line.split(None, 4)
            if len(p) < 5:
                continue
            try:
                procs[int(p[0])] = (int(p[1]), int(p[2]), mac_secs(p[3]), p[4])
            except ValueError:
                continue
    return procs


def classify(procs, me, roots=None):
    """{pid: (impl, role)} for vitals processes and their descendants.

    With roots ({pid: (impl, role)}), only those processes and their
    descendants count, so other copies of the same binaries running on the
    machine (test harnesses, other users' TUIs) are left out."""
    out = {}
    for pid, (ppid, rss, cpu, args) in procs.items():
        if roots is not None:
            if pid in roots:
                out[pid] = roots[pid]
            continue
        impl = impl_of(args)
        if impl:
            role = "daemon" if re.search(r"(^|\s)daemon(\s|$)", args) else "tui"
            out[pid] = (impl, role)
    changed = True
    while changed:  # children (vitals-rapl, nettop) inherit, as "<role>-child"
        changed = False
        for pid, (ppid, *_r) in procs.items():
            if pid not in out and ppid in out and pid != me:
                impl, role = out[ppid]
                out[pid] = (impl, role if role.endswith("-child") else role + "-child")
                changed = True
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--duration", type=float, required=True)
    ap.add_argument("--interval", type=float, default=10)
    ap.add_argument("--out", required=True)
    ap.add_argument("--tag", default=os.uname().nodename.split(".")[0])
    ap.add_argument("--start-at", type=float, default=0)
    ap.add_argument("--roots", help="file of 'impl role pid' lines: track only these and their children")
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    if a.start_at:
        delay = a.start_at - time.time()
        if delay > 0:
            time.sleep(min(delay, 3600))
    me = os.getpid()
    roots = None
    if a.roots:
        roots = {}
        for line in open(a.roots):
            f = line.split()
            if len(f) == 3:
                roots[int(f[2])] = (f[0], f[1])
    pf = open(os.path.join(a.out, f"{a.tag}-procs.csv"), "w", newline="")
    ef = open(os.path.join(a.out, f"{a.tag}-env.csv"), "w", newline="")
    pw, ew = csv.writer(pf), csv.writer(ef)
    pw.writerow(["t", "impl", "role", "pid", "cpu_s", "rss_kb"])
    ew.writerow(["t", "load1", "load5", "load15", "nprocs", "vitals_procs", "top_other"])
    t0 = time.time()
    prev = {}
    n = 0
    while True:
        now = time.time()
        procs = snapshot()
        cls = classify(procs, me, roots)
        for pid, (impl, role) in sorted(cls.items(), key=lambda kv: kv[1]):
            ppid, rss, cpu, args = procs[pid]
            pw.writerow([f"{now:.3f}", impl, role, pid, f"{cpu:.2f}", rss])
        # background: busiest non-vitals processes over the last interval
        top = []
        for pid, (ppid, rss, cpu, args) in procs.items():
            if pid in cls or pid == me:
                continue
            if pid in prev and now > prev[pid][0]:
                d = (cpu - prev[pid][1]) / (now - prev[pid][0]) * 100
                if d >= 1.0:
                    name = os.path.basename(args.split()[0]) if args.split() else "?"
                    top.append((d, name))
        top.sort(reverse=True)
        prev = {pid: (now, v[2]) for pid, v in procs.items()}
        l1, l5, l15 = os.getloadavg()
        ew.writerow([f"{now:.3f}", f"{l1:.2f}", f"{l5:.2f}", f"{l15:.2f}", len(procs), len(cls),
                     "; ".join(f"{name} {d:.0f}%" for d, name in top[:10])])
        pf.flush(); ef.flush()
        n += 1
        if now - t0 >= a.duration:
            break
        nxt = t0 + n * a.interval
        time.sleep(max(0.0, nxt - time.time()))
    pf.close(); ef.close()
    print(f"sampled {n} times over {time.time() - t0:.0f} s into {a.out}")


if __name__ == "__main__":
    main()
