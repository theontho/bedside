#!/usr/bin/env python3
"""Record a fixture (info, directory, a few live samples, jobs) from a running
vitals daemon, read-only, and sanitize it for the fake daemon:
  record.py ADDR NAME OUT.json [--samples N] [--history STEP:NB,...]
Host name becomes NAME, IPv4 addresses become 192.0.2.x, job labels and
other free text in the jobs JSON become generic strings.
--history also records real query results (gaps, partial and multi-sample
buckets, min != max) for every series, NB buckets at each STEP ending at
the last live sample; STEP 0 means the daemon's interval. The fake daemon
serves them end-aligned to any query with the same step (fakedaemon.py)."""
import base64
import zlib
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


def pack_series(series):
    """{name: [scale, [[n, min, avg, max] or 0 for an empty bucket]]} as
    zlib + base64 JSON (real history is ~100 KB per host otherwise)."""
    d = {n: [sc, [list(b) if b[0] else 0 for b in bks]] for n, sc, bks in series}
    return base64.b64encode(zlib.compress(json.dumps(d, separators=(",", ":")).encode(), 9)).decode()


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
    hist = {}
    if "--history" in sys.argv:
        iv = 1
        for line in info.splitlines():
            if line.startswith("interval="):
                iv = max(1, int(float(line[9:])))
        end = lives[-1][0] + iv
        for spec in sys.argv[sys.argv.index("--history") + 1].split(","):
            step, nb = (int(x) for x in spec.split(":"))
            step = step or iv
            c.send(vp.query(end - nb * step, end, step, [n for n, _ in entries]))
            _, rstep, rnb, tier, series = vp.parse_result(c.await_type("R"))
            hist[str(rstep)] = {"tier": tier, "nb": rnb, "z": pack_series(series)}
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
    if hist:
        fx["hist"] = hist
    # interface names stay (they are what privacy level 2 masks)
    with open(out, "w") as f:
        json.dump(fx, f, indent=0)
    print("%s: %d series, %d samples, %d live jobs" % (out, len(entries), len(lives), len(jobs.get("live", []))))


if __name__ == "__main__":
    main()
