"""The adaptive process scan period, the mean package power for the Linux
energy split, `interval=` in the P header, and the LZMA end-of-chunk check
(procs.zig and import.zig tests of branch zig-fixes3)."""
import os
import shutil
import tempfile
import unittest
from typing import Any
from unittest import mock

from vitals_py import importer, procs, util
from vitals_py.procs import PERIOD_LARGE_NS, PERIOD_SMALL_NS, PowerMean, Scanner, next_period
from vitals_py.tui import panels

MS = 1_000_000


def _overwrite(d: str, name: str, data: str) -> None:
    os.makedirs(d, exist_ok=True)
    # truncate in place: a kept stat fd reads the new text, as with /proc
    with open(os.path.join(d, name), "w") as f:
        f.write(data)


def _fake_proc(root: str, pid: int, ticks: int, start: int, rd: int) -> None:
    d = f"{root}/{pid}"
    _overwrite(d, "stat", f"{pid} (x y) S 1 1 1 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 {start} 100 25 0\n")
    _overwrite(d, "io", f"rchar: 1\nread_bytes: {rd}\nwrite_bytes: 0\n")


def _fake_stat_only(root: str, pid: int) -> None:
    _overwrite(f"{root}/{pid}", "stat", f"{pid} (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 {pid} 100 25 0\n")


def _find(s: Scanner, pid: int) -> procs.Proc:
    for p in s.list:
        if p.pid == pid:
            return p
    raise AssertionError(f"pid {pid} not listed")


class PeriodTest(unittest.TestCase):
    def test_next_period_and_power_mean(self) -> None:
        s, lg = PERIOD_SMALL_NS, PERIOD_LARGE_NS
        self.assertEqual(next_period(s, 0), s)
        self.assertEqual(next_period(s, 1100), s)
        self.assertEqual(next_period(s, 1101), lg)
        self.assertEqual(next_period(lg, 1101), lg)
        self.assertEqual(next_period(lg, 1000), lg)  # between: no flapping
        self.assertEqual(next_period(lg, 900), lg)
        self.assertEqual(next_period(lg, 899), s)
        self.assertEqual(next_period(s, 1000), s)
        m = PowerMean()
        self.assertEqual(m.take(7), 7)
        self.assertIsNone(m.take(None))
        m.add(10)
        m.add(None)
        m.add(float("nan"))
        m.add(20)
        self.assertEqual(m.take(99), 15)
        self.assertEqual(m.take(99), 99)  # cleared

    def test_header_interval(self) -> None:
        hdr, rows = procs.parse("sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\n"
                                "window=1.00\ninterval=4\nfuture=ignored\n\n77\talice\t12.3\t1\t-\t-\t-\t-\t-\tp\t\n", 4)
        self.assertEqual(hdr.interval, 4)
        self.assertEqual(hdr.procs, 412)
        self.assertEqual(len(rows), 1)
        hdr, _ = procs.parse("sort=cpu\nwindow=2.00\n\n", 4)
        self.assertEqual(hdr.interval, 0)  # an older daemon

    def test_client_asks_at_the_scan_interval(self) -> None:
        sent: list[bytes] = []

        class Conn:
            def send(self, b: bytes) -> None:
                sent.append(b)

        info: Any = mock.Mock()
        info.get = lambda k: "cpu,mem" if k == "procs" else None
        pv = panels.State()
        pv.want_procs = True
        clock = [100_000 * MS]
        with mock.patch.object(util, "mono_ns", lambda: clock[0]), \
                mock.patch.object(panels, "supports_procs", lambda _i: True):
            pv.maybe_request(Conn(), info, 1)
            self.assertEqual(len(sent), 1)
            # window=0: again after 1 s
            pv.on_procs("sort=cpu\nwindow=0.00\ninterval=4\n\n")
            clock[0] += 1000 * MS
            pv.maybe_request(Conn(), info, 1)
            self.assertEqual(len(sent), 2)
            # interval=4: not at 2 s or 3.9 s, at 4 s
            pv.on_procs("sort=cpu\nwindow=2.00\ninterval=4\n\n")
            for dt, n in ((2000, 2), (1900, 2), (100, 3)):
                clock[0] += dt * MS
                pv.maybe_request(Conn(), info, 1)
                self.assertEqual(len(sent), n)
            # no interval= (an older daemon): every 2 s
            pv.on_procs("sort=cpu\nwindow=2.00\n\n")
            clock[0] += 2000 * MS
            pv.maybe_request(Conn(), info, 1)
            self.assertEqual(len(sent), 4)
            # a longer sampling interval wins
            pv.on_procs("sort=cpu\nwindow=2.00\ninterval=4\n\n")
            clock[0] += 4000 * MS
            pv.maybe_request(Conn(), info, 5)
            self.assertEqual(len(sent), 4)
            clock[0] += 1000 * MS
            pv.maybe_request(Conn(), info, 5)
            self.assertEqual(len(sent), 5)

    @unittest.skipUnless(util.IS_LINUX, "reads a fake /proc")
    def test_fake_proc_period_follows_the_count(self) -> None:
        root = tempfile.mkdtemp(prefix="fakeproc-period")
        self.addCleanup(shutil.rmtree, root)
        _fake_proc(root, 100, 1000, 77, 0)
        _fake_proc(root, 200, 500, 88, 0)
        # 1,148 idle processes: 1,150 in all
        for i in range(1148):
            _fake_stat_only(root, 1000 + i)
        s = Scanner(root)
        self.addCleanup(s.close)
        self.assertEqual(s.period_ns, PERIOD_SMALL_NS)
        s.scan(1000 * MS, 10)
        self.assertEqual(len(s.list), 1150)
        # above 1,100: 4 s, but the scan after a first reading comes at 2 s
        self.assertEqual(s.period_ns, PERIOD_LARGE_NS)
        self.assertEqual(s.period_now(), PERIOD_SMALL_NS)
        self.assertFalse(s.due(2900 * MS, 0))
        self.assertTrue(s.due(3000 * MS, 0))
        s.scan(3000 * MS, 10)
        self.assertEqual(s.period_now(), PERIOD_LARGE_NS)
        self.assertFalse(s.due(6900 * MS, 0))
        self.assertTrue(s.due(6900 * MS, 100 * MS))
        self.assertTrue(s.due(7000 * MS, 0))
        b = bytearray()
        s.write(b, procs.CPU, 1, False)
        hdr, _ = procs.parse(b.decode(), 1)
        self.assertEqual(hdr.interval, 4)
        self.assertEqual(hdr.procs, 1150)

        # 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
        # too; package power over the window is 12 W: rates are per second of
        # the 4 s, not of 2 s
        _fake_proc(root, 100, 1200, 77, 8192)
        _fake_proc(root, 200, 700, 88, 0)
        s.scan(7000 * MS, 12)
        p = _find(s, 100)
        self.assertAlmostEqual(s.window_s, 4, delta=1e-9)
        assert p.cpu is not None and p.watts is not None
        self.assertAlmostEqual(p.cpu, 50, delta=0.001)
        self.assertEqual(p.rd, 2048)
        self.assertAlmostEqual(p.watts, 6, delta=0.001)  # half the ticks
        w200 = _find(s, 200).watts
        assert w200 is not None
        self.assertAlmostEqual(w200, 6, delta=0.001)
        self.assertEqual(_find(s, 1000).cpu, 0)

        # down to 950 (between the thresholds): stays at 4 s
        for i in range(948, 1148):
            shutil.rmtree(f"{root}/{1000 + i}")
        s.scan(11000 * MS, 10)
        self.assertEqual(len(s.list), 950)
        self.assertEqual(s.period_ns, PERIOD_LARGE_NS)
        # below 900: back to 2 s
        for i in range(848, 948):
            shutil.rmtree(f"{root}/{1000 + i}")
        s.scan(15000 * MS, 10)
        self.assertEqual(len(s.list), 850)
        self.assertEqual(s.period_ns, PERIOD_SMALL_NS)
        # up to 1,050 (between): stays at 2 s
        for i in range(848, 1048):
            _fake_stat_only(root, 1000 + i)
        s.scan(17000 * MS, 10)
        self.assertEqual(len(s.list), 1050)
        self.assertEqual(s.period_ns, PERIOD_SMALL_NS)
        # a pause keeps the period (it follows the host) but needs a new window
        s.reset()
        self.assertTrue(s.due(17001 * MS, 0))
        self.assertEqual(s.period_now(), PERIOD_SMALL_NS)


class XzEndCheckTest(unittest.TestCase):
    TEXT = b"#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n"
    # python lzma.compress(TEXT, check=CHECK_CRC32, preset=0): one LZMA chunk,
    # its data at bytes 30..85 (import.zig's fixture)
    GOOD = bytes.fromhex(
        "fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde"
        "5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d01"
        "0000000001595a")

    def test_range_coder_must_end_at_code_0(self) -> None:
        # Zig's std decoder accepted the last data byte 0x00 -> 0x01 (same
        # text, but code != 0 at the end); liblzma rejects it, and every one
        # of the 440 single-bit flips of the LZMA data
        self.assertEqual(importer.xz_text(self.GOOD), self.TEXT)
        bad = bytearray(self.GOOD)
        bad[84] ^= 0x01
        with self.assertRaises(importer.ImportError_) as cm:
            importer.xz_text(bytes(bad))
        self.assertEqual(str(cm.exception), "ReadFailed")
        for i in range(30, 85):
            for bit in range(8):
                y = bytearray(self.GOOD)
                y[i] ^= 1 << bit
                with self.assertRaises(importer.ImportError_, msg=f"flip {i}.{bit}"):
                    importer.xz_text(bytes(y))


if __name__ == "__main__":
    unittest.main()
