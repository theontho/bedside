"""Fuzz the decoders with mutated but CRC-valid input: chunk files, WAL
records, query results, live/directory frames, jobs JSON and host-telemetry
archives. Only the documented errors may escape (none for WAL recovery).
FUZZ_N sets the iteration count (default 300)."""
import os
import random
import shutil
import struct
import tempfile
import unittest

from vitals_py import proto, store
from vitals_py.codec import MISSING, Corrupt, Overflow, crc32
from vitals_py.db import Db
from vitals_py.series import Registry

N = int(os.environ.get("FUZZ_N", "300"))


def mutate(rng: random.Random, b: bytearray, lo: int = 0) -> None:
    for _ in range(rng.randrange(1, 6)):
        if len(b) <= lo:
            return
        k = rng.randrange(4)
        i = rng.randrange(lo, len(b))
        if k == 0:
            b[i] ^= 1 << rng.randrange(8)
        elif k == 1:
            b[i] = rng.choice([0, 0xFF, 0x7F, 0x80, rng.randrange(256)])
        elif k == 2:
            del b[i:i + rng.randrange(1, 8)]
        else:
            b[i:i] = bytes(rng.randrange(256) for _ in range(rng.randrange(1, 8)))


def make_chunk(rng: random.Random) -> bytes:
    kind = rng.choice([store.RAW, store.ROLLUP])
    slots = rng.choice([4, 60, 240])
    w = store.ChunkWriter(kind, 3600 * rng.randrange(1, 100), rng.choice([1, 15, 60]), slots)
    for i in range(rng.randrange(1, 6)):
        cols = [[rng.choice([MISSING, rng.randrange(-5000, 5000)]) for _ in range(slots)]
                for _ in range(1 if kind == store.RAW else 4)]
        w.add_series(f"s.{i}", rng.randrange(0, 1000), cols)
    return bytes(w.finish())


class FuzzTest(unittest.TestCase):
    def test_chunks(self) -> None:
        rng = random.Random(10)
        for _ in range(N):
            data = bytearray(make_chunk(rng))
            body = data[:-4]
            mutate(rng, body, 0 if rng.random() < 0.2 else 32)
            fixed = bytes(body) + struct.pack("<I", crc32(body))
            try:
                r = store.ChunkReader(fixed)
            except (Corrupt, Overflow, struct.error):
                continue
            for e in r.entries():
                try:
                    store.decode_entry(e, r.slots)
                except (Corrupt, Overflow):
                    pass

    def test_wal(self) -> None:
        rng = random.Random(11)
        tmp = tempfile.mkdtemp()
        try:
            for it in range(max(N // 5, 20)):
                root = f"{tmp}/d{it}"
                tiers = store.Tiers()
                reg = Registry()
                for i in range(6):
                    reg.add(f"m.{i}", 10)
                db = Db(root, tiers, reg)
                t0 = 3_600_000
                db.recover(t0)
                for k in range(rng.randrange(1, 40)):
                    db.append(t0 + k, [rng.choice([MISSING, rng.randrange(-99999, 99999)]) for _ in range(6)])
                db.sync()
                db.close_fd()
                with open(f"{root}/wal", "rb") as fh:
                    raw = fh.read()
                recs = []
                p = 0
                while p + 8 <= len(raw):
                    n, _c = struct.unpack_from("<II", raw, p)
                    recs.append(bytearray(raw[p + 8:p + 8 + n]))
                    p += 8 + n
                for _ in range(rng.randrange(1, 4)):
                    j = rng.randrange(len(recs))
                    mutate(rng, recs[j])
                out = bytearray()
                for r in recs:
                    out += struct.pack("<II", len(r), crc32(r)) + r
                if rng.random() < 0.3:
                    out = out[:rng.randrange(len(out) + 1)]
                with open(f"{root}/wal", "wb") as f:
                    f.write(out)
                reg2 = Registry()
                for i in range(6):
                    reg2.add(f"m.{i}", 10)
                db2 = Db(root, tiers, reg2)
                db2.log = lambda _m: None
                db2.recover(t0 + 50)
                db2.append(t0 + 60, [1] * reg2.count())
                db2.close_fd()
        finally:
            shutil.rmtree(tmp)

    def test_query_result(self) -> None:
        rng = random.Random(12)
        for _ in range(N):
            b = bytearray(struct.pack("<qII", 1000, 60, 3))
            proto.str16(b, "1m")
            b += struct.pack("<H", 2)
            for name in ("cpu", "mem.used"):
                proto.str16(b, name)
                b += struct.pack("<I", 10)
                b += struct.pack("<12i", *[rng.randrange(-100, 100) for _ in range(12)])
            mutate(rng, b)
            try:
                proto.decode_result(bytes(b))
            except (Corrupt, struct.error):
                pass

    def test_tui_frames(self) -> None:
        from vitals_py.config import Config
        from vitals_py.tui import app as A
        from vitals_py.tui import btheme
        btheme.load("")
        rng = random.Random(13)
        names = ["cpu", "c.0", "c.1", "mem.used", "mem.total", "mem.app", "g0.u", "g0.mem", "g0.memt", "p.pkg",
                 "n.en0.rx", "n.en0.tx", "d.sda.u", "fs.root.size", "fs.root.used", "t.cpu", "batt", "load1"]
        for it in range(max(N // 3, 20)):
            app = A.App(Config())
            app.hosts.append(type("H", (), {"name": "x", "addr": "/nonexistent"})())
            app.have_data = True
            app.info.set(b"host=h\ngpu.g0=NV\nif.en0=ether\nos=linux\ncores.e=1\nboot=-99999999999999\n")
            d = bytearray(struct.pack("<IH", 0, len(names)))
            for nm in names:
                proto.str16(d, nm)
                d += struct.pack("<I", rng.choice([0, 1, 10, 1000]))
            vals = [rng.choice([proto.NONE, 0, -1, 2**31 - 1, -(2**31) + 1, rng.randrange(-10**6, 10**6)]) for _ in names]
            live = bytearray(struct.pack("<qH", rng.choice([0, -1, 2**62, 1700000000]), len(vals)))
            live += struct.pack(f"<{len(vals)}i", *vals)
            if it % 2:
                mutate(rng, d)
                mutate(rng, live)
            for f, p in ((app.on_directory, d), (app.on_live, live)):
                try:
                    f(bytes(p))
                except (Corrupt, struct.error):
                    pass
            for style in (A.BTOP, A.CLASSIC):
                app.style = style
                for w, h in ((1, 1), (20, 5), (39, 20), (80, 24), (120, 40), (200, 60)):
                    app.scr.resize(w, h)
                    app.draw()

    def test_jobs_json(self) -> None:
        from vitals_py.tui import jobsview
        from vitals_py.tui.term import Screen
        rng = random.Random(14)
        base = (b'{"live":[{"label":"a","lease":"l1","as":"me","wall":1e300,"res_cores":2,"spark":[-1,-1e30,1e30,3],'
                b'"now":{"cpu":1,"w":3}}],"done":[{"label":"b","end":1e300,"wall":-1e300},{"label":"c","end":-1e300,'
                b'"wall":1e999}]}')
        s = Screen()
        for _ in range(N):
            b = bytearray(base)
            mutate(rng, b)
            v = jobsview.View()
            v.price = 0.5
            v.on_jobs(bytes(b))
            for w, h in ((10, 3), (140, 20)):
                s.resize(w, h)
                s.clear()
                v.draw(s, "h", True, True)

    def test_import_tables(self) -> None:
        from vitals_py import importer
        rng = random.Random(15)
        base = "#ht1 host=x\n#cols t,cpu/10,n,cpu~max/10\n#rows 3\n100,60,60\n5,1,-2\n1,1,1\n7,,3\n"
        for _ in range(N):
            b = bytearray(base.encode())
            mutate(rng, b)
            text = b.decode("utf-8", "surrogateescape")
            for archive in (True, False):
                try:
                    importer.parse_table(text, archive)
                except importer.ImportError_:
                    pass


if __name__ == "__main__":
    unittest.main()
