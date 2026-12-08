#!/usr/bin/env python3
"""Compare `--dump` output of two vitals binaries (Zig reference, then this
port) against fake daemons that also answer process (`p`) and sensor (`n`)
requests with fixed lists, so the panels, sort keys, `o`, wheel and click
reports in `--keys`, `--scroll` and privacy can be compared exactly (only
the clock is masked).

  testlangs/odin/tests/compare-dump.py REF_BIN NEW_BIN [-j 4] [--quick] [--out DIR]

Uses parity/fakedaemon.py and its fixtures (gpu-box, mac, nas). Prints one
line per differing case and the totals; the differing pairs are kept in
--out (default: a new directory under $TMPDIR).
"""
import argparse
import os
import re
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
PARITY = os.path.normpath(os.path.join(HERE, "..", "..", "..", "parity"))
sys.path.insert(0, PARITY)
import fakedaemon  # noqa: E402

CLOCK_RE = re.compile(r"\b\d{1,2}:\d{2}(:\d{2})?\b")
KEYS = ["cpu", "mem", "disk", "net", "energy"]


def procs_payload(key, n, net):
    keys = "cpu,mem,disk,net,energy" if net else "cpu,mem,disk,energy"
    rows = []
    for i in range(80):
        rows.append({
            "pid": 1000 + i * 7, "user": ["root", "secretuser", "www-data"][i % 3],
            "cpu": (97 - i) * 1.25 if i % 9 else None, "mem": ((i * 37) % 80 + 1) * 1048576.0,
            "rd": float((i * 4096) % 70000), "wr": float((i * 512) % 9000) if i % 4 else None,
            "rx": float((i * 1300) % 50000) if net else None, "tx": float((i * 700) % 30000) if net else None,
            "w": ((i * 13) % 50) / 4.0,
            "name": ["sshd-session", "postgres", "Brave Browser", "python3", "kworker/3:1", "zsh"][i % 6],
            "args": ["/usr/sbin/sshd-session --token=hunter2 -D", "postgres: writer process",
                     "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu",
                     "/usr/bin/python3 -m http.server 8080", "", "-zsh"][i % 6],
        })
    k = KEYS[key] if key < len(KEYS) else "cpu"
    rank = {"cpu": lambda r: r["cpu"] if r["cpu"] is not None else -1, "mem": lambda r: r["mem"],
            "disk": lambda r: r["rd"] + (r["wr"] or 0), "net": lambda r: (r["rx"] or 0) + (r["tx"] or 0),
            "energy": lambda r: r["w"]}[k]
    rows.sort(key=lambda r: (-rank(r), r["pid"]))

    def f(v, p):
        return "-" if v is None else ("%.*f" % (p, v))
    out = ["sort=%s" % k, "keys=%s" % keys, "energy=est", "procs=412", "unreadable=37", "window=2.00", ""]
    for r in rows[:max(1, n)]:
        out.append("\t".join([str(r["pid"]), r["user"], f(r["cpu"], 1), f(r["mem"], 0), f(r["rd"], 0), f(r["wr"], 0),
                              f(r["rx"], 0), f(r["tx"], 0), f(r["w"], 3), r["name"], r["args"]]))
    return ("\n".join(out) + "\n").encode()


SENSORS = (
    "t=1\n\n"
    "cpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ncpu\tk10temp Tccd2\tC\t66.25\n"
    "gpu\tRTX 3090 temperature\tC\t55\ngpu\tRTX 3090 fan\t%\t41\t100\ngpu\tRTX 3090 power\tW\t187.40\t350\n"
    "drives\tnvme0 Composite\tC\t41.85\t84.85\ndrives\tnvme1 Composite\tC\t38.85\t84.85\n"
    "board\tgigabyte_wmi temp1\tC\t38\nboard\tgigabyte_wmi temp2\tC\t44\nfans\tnct6798 fan1\trpm\t880\nfans\tnct6798 fan2\trpm\t1203\t2400\n"
    "voltage\tnct6798 in0\tV\t1.218\nvoltage\tnct6798 in1\tV\t0.912\ncurrent\tSoC IP0b\tA\t0.039\n"
    "power\tCPU package\tW\t45.20\npower\tCPU cores\tW\t31.07\n"
    "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nbattery\tHealth\t%\t91\t100\n"
    "other\tacpitz temp1\tC\t16.80\nother\tiwlwifi_1 temp1\tC\t39\nmystery\tthing\tC\t12\n"
).encode()


class PanelFake(fakedaemon.Fake):
    net = False

    def info(self, now):
        extra = "procs=%s\nsensors=1\n" % ("cpu,mem,disk,net,energy" if self.net else "cpu,mem,disk,energy")
        return super().info(now) + extra.encode()

    def answer(self, ty, payload, now, state):
        if ty == "p":
            key = payload[0] if len(payload) > 0 else 0
            n = int.from_bytes(payload[1:3], "little") if len(payload) >= 3 else 20
            return [("P", procs_payload(key, n, self.net))]
        if ty == "n":
            return [("N", SENSORS)]
        return super().answer(ty, payload, now, state)


def start_fake(sock, fixture, net):
    try:
        os.unlink(sock)
    except FileNotFoundError:
        pass
    srv = fakedaemon.Server(sock, fakedaemon.Handler)
    fk = PanelFake(fakedaemon.load_fixture(os.path.join(PARITY, "fixtures", fixture + ".json")), "stable", 0, 1, None)
    fk.net = net
    srv.fake = fk
    threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.2}, daemon=True).start()
    return srv


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("ref")
    ap.add_argument("new")
    ap.add_argument("-j", type=int, default=4)
    ap.add_argument("--quick", action="store_true")
    ap.add_argument("--out")
    a = ap.parse_args()
    out = a.out or tempfile.mkdtemp(prefix="odin-compare-dump.")
    os.makedirs(out, exist_ok=True)
    work = tempfile.mkdtemp(prefix="odin-cd.")
    socks = {h: os.path.join(work, h + ".sock") for h in ("local", "gpu-box", "nas")}
    fakes = [start_fake(socks["local"], "mac", True), start_fake(socks["gpu-box"], "gpu-box", False),
             start_fake(socks["nas"], "nas", False)]
    cfg = os.path.join(work, "fake.toml")
    with open(cfg, "w") as f:
        f.write('price_per_kwh = 0.55\ncurrency = "$"\n[api]\nsocket = "%s"\n[hosts]\ngpu-box = "%s"\nnas = "%s"\n'
                % (socks["local"], socks["gpu-box"], socks["nas"]))
    cfg_many = os.path.join(work, "many.toml")
    with open(cfg_many, "w") as f:
        f.write('[api]\nsocket = "%s"\n[hosts]\ngpu-box = "%s"\nnas = "%s"\n' % (socks["local"], socks["gpu-box"], socks["nas"]))
        for i in range(37):
            f.write('h%02d = "%s/nonexistent-%d.sock"\n' % (i, work, i))
    time.sleep(0.5)

    sizes = ["200x60", "160x50", "150x24", "120x40", "100x30", "80x24", "60x40", "60x20", "50x100", "40x60", "40x12", "34x40",
             "30x10", "24x8", "16x5", "200x10", "100x4", "1x1"]
    if a.quick:
        sizes = ["200x60", "120x40", "80x24", "60x40", "40x60", "30x10", "200x10"]
    wheel = "\x1b[<65;20;30M"
    modes = [
        ("btop", []), ("p1", ["--privacy", "1"]), ("p2", ["--privacy", "2"]),
        ("gpubox", ["--host", "gpu-box"]), ("nas-p2", ["--host", "nas", "--privacy", "2"]),
        ("o", ["--keys", "o"]), ("sort-m", ["--keys", "m"]), ("sort-e-d", ["--keys", "ed"]), ("sort-n", ["--keys", "n"]),
        ("gpubox-n", ["--host", "gpu-box", "--keys", "n"]),
        ("down-pgdn", ["--keys", "\x1b[B\x1b[B\x1b[6~"]), ("wheel", ["--keys", wheel * 2]),
        ("end", ["--keys", "\x1b[F"]), ("scroll5", ["--scroll", "5"]), ("scroll99", ["--scroll", "99"]),
        ("shift-down", ["--keys", "\x1b[1;2B\x1b[6;2~"]), ("click-b", ["--keys", "\x1b[<0;30;60M\x1b[<0;30;60m"]),
        ("fkeys", ["--keys", "\x1bOP\x1bOQ\x1b[1;2C"]), ("classic", ["--style", "classic"]),
        ("classic-o", ["--style", "classic", "--keys", "o"]), ("jobs", ["--jobs"]),
        ("zoom2", ["--zoom", "2"]), ("fleet", ["--fleet"]), ("fleet-p2", ["--fleet", "--privacy", "2"]),
        ("fleet-many", ["--fleet", "--config", cfg_many]), ("fleet-many-scroll3", ["--fleet", "--config", cfg_many, "--scroll", "3"]),
        ("fleet-many-wheel", ["--fleet", "--config", cfg_many, "--keys", wheel * 3]),
        ("fleet-many-end", ["--fleet", "--config", cfg_many, "--keys", "\x1b[F"]),
        ("no-mouse", ["--no-mouse"]),
    ]
    cases = [(m, sz, args) for m, args in modes for sz in sizes]

    def run(binary, sz, args):
        argv = [binary, "--config", cfg, "--data", os.path.join(work, "nodata"), "--dump", sz] + args
        try:
            p = subprocess.run(argv, stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
            s = p.stdout.decode("utf-8", "replace") + "\n--stderr--\n" + p.stderr.decode("utf-8", "replace") + "\nrc=%d" % p.returncode
        except subprocess.TimeoutExpired:
            s = "timeout"
        s = s.replace(work, "<W>")
        return CLOCK_RE.sub("##:##", s)

    def one(case):
        m, sz, args = case
        for _ in range(3):
            r = run(a.ref, sz, args)
            n = run(a.new, sz, args)
            if r == n:
                return case, True
        name = "%s-%s" % (m, sz)
        with open(os.path.join(out, name + ".ref"), "w") as f:
            f.write(r)
        with open(os.path.join(out, name + ".new"), "w") as f:
            f.write(n)
        return case, False

    same = diff = 0
    with ThreadPoolExecutor(max_workers=max(1, a.j)) as ex:
        for case, ok in ex.map(one, cases):
            if ok:
                same += 1
            else:
                diff += 1
                print("DIFF  %s-%s" % (case[0], case[1]), flush=True)
    for s in fakes:
        s.shutdown()
    print("%d identical, %d different of %d cases; differing pairs in %s" % (same, diff, same + diff, out))
    sys.exit(1 if diff else 0)


if __name__ == "__main__":
    main()
