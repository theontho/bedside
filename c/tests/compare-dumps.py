#!/usr/bin/env python3
"""Compare `--dump WxH` of two vitals TUIs against the same daemons.

usage: tests/compare-dumps.py REF_BIN NEW_BIN [--hosts local,mac,gpu-box,nas]
           [--sizes 200x60,...] [--privacy 0,1,2] [--views btop,classic,jobs,fleet]
           [-j 4] [--tries 3] [--show N]

Each case runs both binaries at the same moment (so they see the same live
samples), then masks what changes between frames: digits, braille graph
cells and block/shade characters. A case that differs is retried up to
--tries times. Cases that only differ in the width of numbers (a "9%" next
to a "10%") are reported as `width` after collapsing digit runs and spaces.
Exit status 1 when any case is still `DIFF`.
"""
import argparse
import concurrent.futures as cf
import difflib
import re
import subprocess
import sys

SIZES = "200x60,160x50,120x40,100x30,80x24,60x20,48x16,40x12,30x10,20x8,16x5,100x4"


def mask(text):
    text = re.sub(r"[0-9]", "0", text)
    text = re.sub(r"[⠀-⣿]", "⣿", text)  # braille graphs
    text = re.sub(r"[▁-█░-▓]", "█", text)  # blocks, shades
    return text


def loose(text):
    text = re.sub(r"0+", "#", mask(text))
    text = re.sub(r"[ ─]+", " ", text)  # spaces and the lines that pad tags
    return text


def run(binary, args):
    p = subprocess.Popen([binary] + args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    return p


def case(ref, new, args, tries):
    last = None
    for _ in range(tries):
        a, b = run(ref, args), run(new, args)
        ra, rb = a.communicate(timeout=60)[0], b.communicate(timeout=60)[0]
        ta, tb = ra.decode("utf-8", "replace"), rb.decode("utf-8", "replace")
        if a.returncode == b.returncode and mask(ta) == mask(tb):
            return "SAME", None
        last = (a.returncode, b.returncode, ta, tb)
    ca, cb, ta, tb = last
    if ca == cb and loose(ta) == loose(tb):
        return "width", last
    return "DIFF", last


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("ref")
    ap.add_argument("new")
    ap.add_argument("--hosts", default="local,mac,gpu-box,nas")
    ap.add_argument("--sizes", default=SIZES)
    ap.add_argument("--privacy", default="0,1,2")
    ap.add_argument("--views", default="btop,classic,jobs,fleet")
    ap.add_argument("-j", type=int, default=4)
    ap.add_argument("--tries", type=int, default=3)
    ap.add_argument("--show", type=int, default=6, help="diff lines shown per failing case")
    o = ap.parse_args()
    cases = []
    for view in o.views.split(","):
        for host in (["*"] if view == "fleet" else o.hosts.split(",")):
            for size in o.sizes.split(","):
                for pv in o.privacy.split(","):
                    args = ["--dump", size, "--privacy", pv]
                    if host not in ("*", "local"):
                        args += ["--host", host]
                    if view == "classic":
                        args += ["--style", "classic"]
                    elif view == "jobs":
                        args += ["--jobs"]
                    elif view == "fleet":
                        args += ["--fleet"]
                    if pv == "0":
                        args = args[:2] + args[4:]  # the default, as users run it
                    cases.append(((view, host, size, pv), args))
    counts = {"SAME": 0, "width": 0, "DIFF": 0}
    with cf.ThreadPoolExecutor(o.j) as ex:
        futs = {ex.submit(case, o.ref, o.new, args, o.tries): key for key, args in cases}
        for fut in cf.as_completed(futs):
            key = futs[fut]
            verdict, last = fut.result()
            counts[verdict] += 1
            if verdict == "SAME":
                continue
            view, host, size, pv = key
            print("%-5s %-7s %-7s %-7s privacy %s (exit %d/%d)" % (verdict, view, host, size, pv, last[0], last[1]))
            if verdict == "DIFF" and o.show:
                d = difflib.unified_diff(mask(last[2]).splitlines(), mask(last[3]).splitlines(), "ref", "new", n=0, lineterm="")
                for line in list(d)[2:2 + o.show]:
                    print("    " + line)
            sys.stdout.flush()
    print("cases %d: %d identical, %d differ only in number widths, %d different" %
          (len(cases), counts["SAME"], counts["width"], counts["DIFF"]))
    return 1 if counts["DIFF"] else 0


if __name__ == "__main__":
    sys.exit(main())
