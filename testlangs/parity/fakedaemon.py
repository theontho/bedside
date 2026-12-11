#!/usr/bin/env python3
"""A fake vitals daemon for the parity harness (Python 3 stdlib only).

  fakedaemon.py --socket PATH --fixture F.json [--mode stable|live|hostile]
                [--scenario N] [--seed S] [--log FILE]

stable   deterministic answers: info, directory, a burst of live samples on
         subscribe (then silence), index-based query results, jobs with
         times shifted to now. Every TUI sees the same bytes, so --dump
         output can be compared exactly (except the clock).
live     as stable, plus one live sample every interval (stall/recovery tests);
         logs connects, requests and frames sent to --log.
hostile  replays the stable frames truncated or mutated (see SCENARIOS), the
         way testlangs/zig/src/tui_hostile_test.zig does in-process.
"""
import argparse
import base64
import json
import math
import os
import random
import socket
import socketserver
import struct
import sys
import threading
import time
import zlib

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import vproto as vp

NONE = vp.NONE
I32MAX, I32MIN1 = 2147483647, -2147483647

HOSTILE_NAMES = [
    "cpu", "mem.used", "mem.total", "n.rx", "n.tx", "n.rxtot", "n.txtot", "d.u", "d.r", "d.w",
    "fs.size", "fs.used", "fs..size", "g0.thr", "g0.u", "g0.pw", "g0.t", "c.", "c.0", "c.99999999999",
    "", "n.", "d.", "p.sys", "p.cpu", "load1", "swap.total", "swap.used", "t.cpu", "\udcc3",
    "cpu.mhz", "n.eé.rx", "d.\udce2\udc82.u", "fs.\udcc3.size", "a0.u", "m0.u", "mem.avail",
]
HOSTILE_INFO = (
    "host=h" + "é" * 22 + "\nos=linux\njobs=1\ninterval=1e300\nboot=-1e300\ncores=12\ncores.e=99\n"
    "gpu.=x\ngpu.g0=" + "€" * 24 + "\ncpu=" + "€" * 23 + "\n"
    "if.=ether\nif.eé=ether\nfs.size.dev=d\nfs..dev=,,\nnote.rapl=x\n"
).encode("utf-8")
HOSTILE_JOBS = (
    b'{"live":[{"label":"a","lease":"L","wall":1e300,"res_cores":-5,"spark":[-1,-1e30,1e30,0,5,-0.5],'
    b'"now":{"cpu":-1e300,"mem":1e300,"vram":-1,"sm":1e300,"w":-1e300}},'
    b'{"label":"b","wall":-1e300,"res_cores":1e-300,"spark":[1e300,-1e300]}],'
    b'"done":[{"label":"c","end":1e300,"wall":1e300},{"label":"d","end":-1e300},{"end":9.3e18},'
    b'{"end":-9.3e18},{"end":1e999}]}'
)

# hostile scenarios: (name, description)
SCENARIOS = [
    ("extremes", "valid frames, extreme values, hostile info/names/jobs (as tui_hostile_test)"),
    ("truncate", "every frame truncated at a random point"),
    ("bitflip", "1-8 random bit flips per frame"),
    ("extreme-int", "an extreme 64-bit integer written at a random offset"),
    ("random-bytes", "1-4 random bytes per frame"),
    ("len-zero", "a zero-length frame after the info"),
    ("len-huge", "a frame header claiming 4 GiB, then the real frames"),
    ("len-over", "a frame header claiming 17 MiB (over the 16 MiB limit)"),
    ("result-lies", "R frames with nb=2^32-1, step 0, start i64 min/max, short payload"),
    ("json-bomb", "J: 100000 nested arrays, invalid UTF-8, 1e999, huge strings"),
    ("info-garbage", "I: 1 MiB of key=value lines, no '=', interval=0/-1/nan, cores.e>cores"),
    ("dir-max", "D: 65535 entries with 300-byte names; L with 65535 values"),
    ("close-now", "close right after accept"),
    ("silent", "accept and never answer"),
    ("half-frame", "send half of each frame and stall"),
    ("unknown-types", "frames of unknown types and E frames between valid ones"),
    ("dir-shrink", "a second D with fewer entries, then L frames sized for the old one"),
]


def load_fixture(path):
    with open(path) as f:
        fx = json.load(f)
    fx["names"] = [n for n, _ in fx["dir"]]
    fx["scales"] = {n: s for n, s in fx["dir"]}
    hist = {}
    for step, h in fx.get("hist", {}).items():
        d = json.loads(zlib.decompress(base64.b64decode(h["z"])))
        hist[int(step)] = (h["tier"], {n: (sc, [tuple(b) if b else (0, NONE, NONE, NONE) for b in bks])
                                       for n, (sc, bks) in d.items()})
    fx["hist"] = hist
    return fx


class Fake:
    def __init__(self, fx, mode, scenario, seed, log):
        self.fx, self.mode, self.scenario, self.seed = fx, mode, scenario, seed
        self.log_f = open(log, "a") if log else None
        self.lock = threading.Lock()
        self.nconn = 0
        info = fx["info"]
        self.interval = 1
        for line in info.splitlines():
            if line.startswith("interval="):
                self.interval = max(1, int(float(line[9:])))
        self.last = {}
        for n, v in zip(fx["names"], fx["lives"][-1][1]):
            self.last[n] = v

    def log(self, *a):
        if self.log_f:
            with self.lock:
                self.log_f.write("%.3f %s\n" % (time.time(), " ".join(str(x) for x in a)))
                self.log_f.flush()

    # ---------------------------------------------------------- stable frames
    def info(self, now):
        out = []
        for line in self.fx["info"].splitlines():
            k, _, v = line.partition("=")
            if k == "boot":
                v = str(int(v) + (now - self.fx["t0"]))
            out.append(k + "=" + v)
        return ("\n".join(out) + "\n").encode()

    def directory(self):
        return vp.directory(1, self.fx["dir"])

    def lives(self, now, k=None):
        iv = self.interval
        ls = self.fx["lives"]
        k = len(ls) if k is None else k
        base = (now // iv) * iv - (k - 1) * iv
        return [vp.live(base + i * iv, ls[i % len(ls)][1]) for i in range(k)]

    def result(self, start, end, step, names):
        if end <= start or step == 0:
            return None
        nb = -(-(end - start) // step)
        if nb > 200000:
            return None
        self.log("query", "step=%d" % step, "nb=%d" % nb, "recorded" if step in self.fx["hist"] else "synthetic")
        if step in self.fx["hist"]:
            return self.recorded(start, step, nb, names)
        tier = "raw" if step < 60 else ("1m" if step < 900 else "15m")
        shape = [100, 92, 108, 96, 104, 85, 115, 100, 70, 130]
        series = []
        for name in names:
            scale = self.fx["scales"].get(name, 0)
            base = self.last.get(name, NONE)
            bks = []
            for i in range(nb):
                j = nb - 1 - i
                if base == NONE or scale == 0 or j >= 1800:
                    bks.append((0, NONE, NONE, NONE))
                    continue
                v = base * shape[j % len(shape)] // 100
                bks.append((1, v, v, v))
            series.append((name, scale or 1, bks))
        return vp.result(start, step, nb, tier, series)

    def recorded(self, start, step, nb, names):
        """Recorded real buckets, the newest answering the query's last."""
        tier, rec = self.fx["hist"][step]
        series = []
        for name in names:
            scale, bks = rec.get(name, (self.fx["scales"].get(name, 0) or 1, []))
            off = len(bks) - nb
            series.append((name, scale or 1,
                           [bks[off + i] if 0 <= off + i < len(bks) else (0, NONE, NONE, NONE) for i in range(nb)]))
        return vp.result(start, step, nb, tier, series)

    def jobs(self, now):
        j = json.loads(json.dumps(self.fx["jobs"]))
        shift = now - self.fx["t0"]
        for lst in (j.get("live", []), j.get("done", [])):
            for o in lst:
                for k in ("start", "end"):
                    if isinstance(o.get(k), (int, float)):
                        o[k] = int(o[k] + shift)
        return json.dumps(j).encode()

    # ------------------------------------------------------------- answering
    def answer(self, ty, payload, now, state):
        """List of (type, payload) frames answering one request."""
        if ty == "i":
            return [("I", self.info(now))]
        if ty == "s":
            state["sub"] = True
            return [("D", self.directory())] + [("L", p) for p in self.lives(now)]
        if ty == "q":
            try:
                start, end, step, names = vp.parse_query(payload)
            except ValueError:
                return [("E", b"Corrupt")]
            r = self.result(start, end, step, names)
            return [("R", r)] if r is not None else [("E", b"BadRange")]
        if ty == "j":
            return [("J", self.jobs(now))]
        return [("E", b"UnknownRequest")]


class Handler(socketserver.BaseRequestHandler):
    def handle(self):
        fk = self.server.fake
        with fk.lock:
            fk.nconn += 1
            cid = fk.nconn
        sock = self.request
        sock.settimeout(0.2)
        fk.log("connect", cid)
        state = {"sub": False}
        rng = random.Random(fk.seed * 1000003 + cid)
        sc = SCENARIOS[fk.scenario][0] if fk.mode == "hostile" else None
        if sc == "close-now":
            return
        buf = b""
        next_live = time.time() + fk.interval
        live_i = 0
        sent_pre = False
        try:
            while True:
                try:
                    d = sock.recv(65536)
                    if not d:
                        fk.log("eof", cid)
                        return
                    buf += d
                except socket.timeout:
                    pass
                while len(buf) >= 5:
                    n = struct.unpack("<I", buf[:4])[0]
                    if n == 0 or n > (1 << 20):
                        fk.log("bad-request", cid, n)
                        return
                    if len(buf) < 4 + n:
                        break
                    ty, payload = chr(buf[4]), buf[5:4 + n]
                    buf = buf[4 + n:]
                    now = int(time.time())
                    fk.log("req", cid, ty, len(payload))
                    if sc == "silent":
                        continue
                    frames = fk.answer(ty, payload, now, state)
                    if fk.mode == "hostile":
                        if not sent_pre:
                            sent_pre = True
                            pre = self.preamble(sc, rng)
                            if pre:
                                sock.sendall(pre)
                        frames = [self.mutate(sc, rng, f) for f in frames]
                        if sc == "unknown-types":
                            frames.insert(0, ("Z", b"\x00" * rng.randint(0, 64)))
                            frames.append(("E", b"\xff\xfe" * 10))
                    out = b"".join(f if isinstance(f, bytes) else vp.frame(f[0], f[1]) for f in frames)
                    if sc == "half-frame":
                        sock.sendall(out[: max(1, len(out) // 2)])
                        time.sleep(30)
                        return
                    sock.sendall(out)
                    fk.log("sent", cid, ",".join(f[0] if isinstance(f, tuple) else "raw" for f in frames))
                if fk.mode == "live" and state["sub"] and time.time() >= next_live:
                    now = int(time.time())
                    ls = fk.fx["lives"]
                    sock.sendall(vp.frame("L", vp.live(now, ls[live_i % len(ls)][1])))
                    live_i += 1
                    fk.log("live", cid, now)
                    next_live += fk.interval
        except (BrokenPipeError, ConnectionResetError, OSError) as e:
            fk.log("gone", cid, type(e).__name__)

    def preamble(self, sc, rng):
        if sc == "len-zero":
            return struct.pack("<I", 0)
        if sc == "len-huge":
            return struct.pack("<IB", 0xFFFFFFFF, ord("L"))
        if sc == "len-over":
            return struct.pack("<IB", (17 << 20), ord("L")) + b"\0" * 1024
        if sc == "dir-max":
            names = [("x%05d." % i) + "y" * 293 for i in range(65535)]
            d = vp.directory(7, [(n, 1) for n in names])
            l = vp.live(int(time.time()), [I32MAX] * 65535)
            return vp.frame("D", d) + vp.frame("L", l)
        if sc == "info-garbage":
            lines = b"".join(b"k%d=%s\n" % (i, b"v" * 40) for i in range(20000))
            bad = b"interval=0\ninterval=-1\ninterval=nan\ncores=1e300\ncores.e=4096\nnoequals\n=\nboot=nan\n"
            return vp.frame("I", bad + lines[: (1 << 20)])
        return b""

    def mutate(self, sc, rng, f):
        ty, p = f
        p = bytearray(p)
        if sc == "extremes":
            if ty == "I":
                return (ty, HOSTILE_INFO)
            if ty == "D":
                return (ty, vp.directory(1, [(n, 1) for n in HOSTILE_NAMES]))
            if ty == "L":
                t = struct.unpack("<q", bytes(p[:8]))[0]
                vals = [[I32MAX, I32MIN1, -1, 0][i % 4] for i in range(len(HOSTILE_NAMES))]
                t = rng.choice([2**63 - 1, -2**63, t])
                return (ty, vp.live(t, vals))
            if ty == "J":
                return (ty, HOSTILE_JOBS)
            if ty == "R":
                start = rng.choice([2**63 - 101, -2**63, -(1 << 61), 1 << 61, 0])
                step = rng.choice([1, 0xFFFFFFFF])
                bks = [(1, I32MAX, I32MAX, I32MAX)] * 8
                return (ty, vp.result(start, step, 8, "raw", [(n, 1, bks) for n in HOSTILE_NAMES]))
            return (ty, bytes(p))
        if sc == "truncate" and p:
            del p[rng.randint(0, len(p)):]
        elif sc == "bitflip" and p:
            for _ in range(rng.randint(1, 8)):
                p[rng.randrange(len(p))] ^= 1 << rng.randrange(8)
        elif sc == "extreme-int" and len(p) >= 8:
            at = rng.randrange(len(p) - 7)
            v = rng.choice([0, 2**64 - 1, 1 << 63, (1 << 63) - 1, 0x80000000, 0x7FFFFFFF, 0xFFFF])
            p[at:at + 8] = struct.pack("<Q", v)
        elif sc == "random-bytes" and p:
            for _ in range(rng.randint(1, 4)):
                p[rng.randrange(len(p))] = rng.randrange(256)
        elif sc == "result-lies" and ty == "R":
            start = rng.choice([-2**63, 2**63 - 1, 0])
            step = rng.choice([0, 1, 0xFFFFFFFF])
            hdr = struct.pack("<qII", start, step, 0xFFFFFFFF) + vp.str16("raw") + struct.pack("<H", 3)
            return (ty, hdr + vp.str16("cpu") + struct.pack("<I", 0) + b"\0" * 64)
        elif sc == "json-bomb" and ty == "J":
            bomb = rng.choice([
                b"[" * 100000 + b"]" * 100000,
                b'{"live":[' + b"[" * 50000 + b'],"done":[]}',
                b'{"live":[{"label":"\xff\xfe\xc3","wall":1e999,"spark":[' + b"1e308," * 5000 + b'1]}],"done":[]}',
                b'{"live":[{"label":"' + b"A" * 500000 + b'"}],"done":[{"end":"x"}]}',
                b'{"live":{"a":1},"done":7}',
                b"\x00\x01\x02",
            ])
            return (ty, bomb)
        elif sc == "dir-shrink" and ty == "D":
            return (ty, bytes(p))
        if sc == "dir-shrink" and ty == "L":
            # a tiny directory announced first, then the full-size live frame
            small = vp.directory(2, self.server.fake.fx["dir"][:3])
            return vp.frame("D", small) + vp.frame("L", bytes(p))
        return (ty, bytes(p))


class Server(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
    allow_reuse_address = True


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--socket", required=True)
    ap.add_argument("--fixture", required=True)
    ap.add_argument("--mode", default="stable", choices=["stable", "live", "hostile"])
    ap.add_argument("--scenario", type=int, default=0)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--log")
    ap.add_argument("--list", action="store_true")
    a = ap.parse_args()
    if a.list:
        for i, (n, d) in enumerate(SCENARIOS):
            print(i, n, "-", d)
        return
    try:
        os.unlink(a.socket)
    except FileNotFoundError:
        pass
    srv = Server(a.socket, Handler)
    srv.fake = Fake(load_fixture(a.fixture), a.mode, a.scenario, a.seed, a.log)
    srv.fake.log("listening", a.socket, a.mode, a.scenario)
    try:
        srv.serve_forever(poll_interval=0.2)
    finally:
        try:
            os.unlink(a.socket)
        except OSError:
            pass


if __name__ == "__main__":
    main()
