#!/usr/bin/env python3
"""Record a fixture (info, directory, a few live samples, jobs) from a running
vitals daemon, read-only, and sanitize it for the fake daemon:
  record.py ADDR NAME OUT.json [--samples N]
Host name becomes NAME, IPv4 addresses become 192.0.2.x, job labels and
other free text in the jobs JSON become generic strings."""
import json
import re
import sys
import time

sys.path.insert(0, __import__("os").path.dirname(__file__))
import vproto as vp


def sanitize_info(text, name):
    out, n = [], 0
    for line in text.splitlines():
        k, _, v = line.partition("=")
        if k == "host":
            v = name
        elif k.startswith("addr."):
            n += 1
            v = "192.0.2.%d" % n
        elif k in ("price_per_kwh", "currency", "baseline_watts", "psu_efficiency"):
            pass
        out.append(k + "=" + v)
    return "\n".join(out) + "\n"


def sanitize_jobs(obj):
    keep_text = {"state", "kind", "unit_kind"}
    counter = {}

    def walk(x, key=None):
        if isinstance(x, dict):
            return {k: walk(v, k) for k, v in x.items()}
        if isinstance(x, list):
            return [walk(v, key) for v in x]
        if isinstance(x, str) and key not in keep_text:
            if key in ("lease",):
                return x
            m = counter.setdefault((key, x), "%s-%d" % (key or "s", len(counter) + 1))
            return m
        return x
    return walk(obj)


def main():
    addr, name, out = sys.argv[1:4]
    nsamp = int(sys.argv[sys.argv.index("--samples") + 1]) if "--samples" in sys.argv else 6
    c = vp.Client(addr, timeout=10)
    c.send(vp.frame("i") + vp.frame("s"))
    info = c.await_type("I").decode("utf-8", "replace")
    _, entries = vp.parse_directory(c.await_type("D"))
    lives = []
    while len(lives) < nsamp:
        ty, p = c.recv_frame()
        if ty == "L":
            lives.append(vp.parse_live(p))
        elif ty == "D":
            _, entries = vp.parse_directory(p)
    c.send(vp.frame("j", b"\0" * 8))
    jobs = json.loads(c.await_type("J").decode("utf-8", "replace"))
    c.close()
    t0 = lives[0][0]
    fx = {
        "name": name,
        "t0": t0,
        "info": sanitize_info(info, name),
        "dir": entries,
        "lives": [[t - t0, v] for t, v in lives],
        "jobs": sanitize_jobs(jobs),
    }
    # interface names stay (they are what privacy level 2 masks)
    with open(out, "w") as f:
        json.dump(fx, f, indent=0)
    print("%s: %d series, %d samples, %d live jobs" % (out, len(entries), len(lives), len(jobs.get("live", []))))


if __name__ == "__main__":
    main()
