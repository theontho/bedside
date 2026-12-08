#!/usr/bin/env python3
"""Compare TUI --dump output of vitals-objc with the Zig reference, byte for
byte, against the same daemon at the same moment.

    tests/compare-dump.py ZIG_BIN OBJC_BIN OUT_DIR [--config PATH] [--quick]

Both binaries run in parallel for each case (so they see the same live
frames); a differing case is retried (RETRIES, default 4), because a sample,
the process list or the clock can tick between the two runs. Prints SAME /
DIFF per case, keeps the last differing pair under OUT_DIR and ends with the
counts. JOBS cases run at once (default 2: four processes).
"""
import os, subprocess, sys
from concurrent.futures import ThreadPoolExecutor

args = sys.argv[1:]
quick = "--quick" in args
if quick:
    args.remove("--quick")
cfg = []
if "--config" in args:
    i = args.index("--config")
    cfg = ["--config", args[i + 1]]
    del args[i : i + 2]
if len(args) < 3:
    sys.exit(__doc__)
ZIG, OBJC, OUT = args[0], args[1], args[2]
os.makedirs(OUT, exist_ok=True)
RETRIES = int(os.environ.get("RETRIES", "4"))
JOBS = int(os.environ.get("JOBS", "2"))

SIZES = "1x1 10x3 20x5 30x8 39x12 39x20 40x12 40x60 60x20 80x24 80x60 100x30 100x45 120x5 120x40 160x50 200x60 250x70".split()
if quick:
    SIZES = "20x5 40x12 40x60 80x24 120x40 160x50".split()
E = "\x1b"
MODES = [
    [],
    ["--style", "classic"],
    ["--fleet"],
    ["--fleet", "--scroll", "1"],
    ["--jobs"],
    ["--privacy", "1"],
    ["--privacy", "2"],
    ["--zoom", "1"],
    ["--zoom", "3"],
    ["--style", "classic", "--zoom", "2"],
    ["--keys", "o"],
    ["--keys", "m"],
    ["--keys", "d"],
    ["--keys", "e"],
    ["--keys", "n"],
    ["--keys", E + "[B" + E + "[B"],
    ["--keys", E + "[6~"],
    ["--keys", E + "[<65;10;30M" + E + "[<65;10;30M"],
    ["--keys", E + "[<64;100;20M"],
    ["--keys", E + "OQ" + E + "[1;2B" + E + "[15~"],
    ["--keys", "o" + E + "[1;2B"],
    ["--scroll", "5"],
    ["--scroll", "30"],
    ["--scroll", "4", "--keys", E + "[H"],
    ["--privacy", "2", "--scroll", "40"],
    ["--no-mouse", "--keys", "p"],
]
if quick:
    MODES = MODES[:3] + MODES[4:7] + MODES[10:12] + MODES[15:18] + MODES[21:23]


def name_of(mode, size):
    s = "_".join(m.replace(E, "E").replace("[", "").replace(";", ".").replace("~", "t").replace("<", "") for m in mode)
    return (s.replace("-", "") or "btop") + "-" + size


def run_case(mode, size):
    name = name_of(mode, size)
    z = os.path.join(OUT, name + ".zig")
    o = os.path.join(OUT, name + ".objc")
    for t in range(1, RETRIES + 1):
        argv = cfg + ["--dump", size] + mode
        pz = subprocess.Popen([ZIG] + argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        po = subprocess.run([OBJC] + argv, capture_output=True)
        zo, ze = pz.communicate()
        if zo == po.stdout and ze == po.stderr and pz.returncode == po.returncode:
            for f in (z, o):
                if os.path.exists(f):
                    os.remove(f)
            return ("SAME", name, t)
        with open(z, "wb") as f:
            f.write(zo + b"\n== stderr ==\n" + ze + b"\n== rc %d\n" % pz.returncode)
        with open(o, "wb") as f:
            f.write(po.stdout + b"\n== stderr ==\n" + po.stderr + b"\n== rc %d\n" % po.returncode)
    return ("DIFF", name, RETRIES)


cases = [(m, s) for m in MODES for s in SIZES]
same = diff = 0
with ThreadPoolExecutor(JOBS) as ex:
    for st, name, t in ex.map(lambda c: run_case(*c), cases):
        print(f"{st}  {name}" + (f" (try {t})" if st == "SAME" and t > 1 else ""), flush=True)
        if st == "SAME":
            same += 1
        else:
            diff += 1
print(f"{same} same, {diff} differ of {same + diff}; outputs: {OUT}")
