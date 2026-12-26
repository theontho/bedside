#!/usr/bin/env python3
"""Live CPU and memory of every vitals TUI and daemon on this machine.

Used by tools/wall.sh. Every INTERVAL seconds (default 5) it prints, per
implementation, the TUI's and the daemon's CPU (% of one core over the last
interval and since this monitor started) and resident memory.
"""
import os, re, subprocess, sys, time

IMPLS = ["zig", "rs", "c", "cpp", "odin", "go", "swift", "nim", "objc", "py", "ts"]
INTERVAL = float(sys.argv[1]) if len(sys.argv) > 1 else 5.0
LINUX = sys.platform.startswith("linux")
TICK = os.sysconf("SC_CLK_TCK") if LINUX else 100


def impl_of(args):
    first = os.path.basename(args.split()[0]) if args.split() else ""
    m = re.match(r"vitals(?:-(zig|rs|c|cpp|odin|go|swift|nim|objc|ts))?$", first)
    if m:
        return m.group(1) or "rs"  # plain vitals is the Rust build
    if first == "bun" and "vitals-ts" in args:
        return "ts"
    if first.lower().startswith("python") and "vitals_py" in args:
        return "py"
    return None


def cputime(pid, mac_time):
    if LINUX:
        try:
            with open(f"/proc/{pid}/stat") as f:
                s = f.read()
            fields = s[s.rindex(")") + 2:].split()
            return (int(fields[11]) + int(fields[12])) / TICK
        except (OSError, ValueError, IndexError):
            return None
    days = 0
    rest = mac_time
    if "-" in rest:
        d_str, rest = rest.split("-", 1)
        days = int(d_str)
    secs = 0.0
    for part in rest.split(":"):
        secs = secs * 60 + float(part)
    return days * 86400 + secs


def sample():
    res = subprocess.run(["ps", "-axo", "pid=,rss=,time=,args="] if not LINUX else
                         ["ps", "-eo", "pid=,rss=,time=,args="],
                         capture_output=True, text=True, timeout=10)
    if res.returncode != 0:
        sys.stderr.write(f"wall-mon: ps failed ({res.returncode}): {res.stderr.strip()}\n")
        return None
    out = res.stdout
    procs = {}
    for line in out.splitlines():
        parts = line.split(None, 3)
        if len(parts) < 4:
            continue
        pid, rss, t, args = int(parts[0]), int(parts[1]), parts[2], parts[3]
        impl = impl_of(args)
        if not impl:
            continue
        role = "daemon" if re.search(r"(^|\s)daemon(\s|$)", args) else "tui"
        c = cputime(pid, t)
        if c is not None:
            procs[pid] = (impl, role, rss, c)
    return procs


def main():
    start = {}
    prev = {}
    t0 = time.monotonic()
    tprev = t0
    def add_opt(a, b):
        if a is None and b is None:
            return None
        return (a or 0.0) + (b or 0.0)

    while True:
        now = time.monotonic()
        cur = sample()
        if cur is None:
            time.sleep(INTERVAL)
            continue
        for pid, v in cur.items():
            start.setdefault(pid, (v[3], now))
        rows = {}
        for pid, (impl, role, rss, c) in cur.items():
            last = (c - prev[pid][3]) / (now - tprev) * 100 if pid in prev and now > tprev else None
            c0, t_seen = start[pid]
            avg = (c - c0) / (now - t_seen) * 100 if now - t_seen > 0.5 else None
            r = rows.setdefault(impl, {})
            # several TUIs of one implementation: add them up
            old = r.get(role)
            if old:
                last = add_opt(old[0], last)
                avg = add_opt(old[1], avg)
                rss += old[2]
            r[role] = (last, avg, rss)
        prev, tprev = cur, now
        f = lambda x: "    -" if x is None else f"{x:5.2f}"
        m = lambda kb: f"{kb/1024:5.0f}"
        lines = [f"vitals · {time.strftime('%H:%M:%S')} · {int(now - t0)} s",
                 f"CPU % of a core: now ({INTERVAL:g} s), avg",
                 "",
                 "      ── TUI ────── ── daemon ───",
                 "      now  avg  MB  now  avg  MB"]
        for impl in IMPLS:
            r = rows.get(impl, {})
            tu, dm = r.get("tui"), r.get("daemon")
            tui = f"{f(tu[0])}{f(tu[1])}{m(tu[2])}" if tu else "   off         "
            dae = f"{f(dm[0])}{f(dm[1])}{m(dm[2])}" if dm else "   off"
            lines.append(f"{impl:<5}{tui} {dae}")
        tot = [sum((rows.get(i, {}).get(k) or (0, 0, 0))[j] or 0 for i in IMPLS) for k in ("tui", "daemon") for j in (0, 1, 2)]
        g = lambda x: f"{x:6.2f}"
        lines += ["", f"all {g(tot[0])}{g(tot[1])}{m(tot[2])}{g(tot[3])}{g(tot[4])}{m(tot[5])}"]
        sys.stdout.write("\x1b[H\x1b[2J\x1b[3J" + "\n".join(lines) + "\n")
        sys.stdout.flush()
        time.sleep(INTERVAL)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
