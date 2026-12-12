"""The process and sensors boxes, mouse, touch and scrolling, and the other
catch-up behaviours ported from Zig (tui.zig, btop.zig, panels.zig,
fleet.zig and term.zig tests)."""
import os
import socket
import struct
import time
import unittest
from typing import Any

from vitals_py import config, proto, util
from vitals_py.tui import app as A
from vitals_py.tui import btop, fleet, panels
from vitals_py.tui import term as T
from vitals_py.tui.term import Screen


def fake_app(mac: bool = False) -> A.App:
    app = A.App(config.Config())
    app.hosts.append(config.Host("local", "/nonexistent"))
    ncores = 10 if mac else 12
    names = ["cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail", "mem.cache",
             "mem.free", "mem.app", "mem.wired", "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem", "g0.memt",
             "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w", "d.sda.u", "d.sda.r", "d.sda.w",
             "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx",
             "n.eno1.rxtot", "n.eno1.txtot"] + [f"c.{i}" for i in range(ncores)]
    app.dir.reset(len(names))
    for i, nm in enumerate(names):
        app.dir.set(i, nm, 1)
        app.dir.vals[i] = 10 + (i * 37) % 90
    app.tracks.sync(app.dir.names)
    app.info.set("host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\n"
                 "gpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n" if mac else
                 "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\n"
                 "gpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n")
    for i in range(700):
        app.h_cpu.push(float(i % 100))
        app.h_rx.push(float((i * 7919) % 5_000_000))
        app.h_tx.push(float((i * 104729) % 800_000))
        app.tracks.push(app.dir)
    app.style = A.BTOP
    app.have_data = True
    return app


def fake_panels(app: A.App) -> None:
    """The info keys a new daemon sends and one answer of each."""
    app.info.set(app.info.text + "procs=cpu,mem,disk,energy\nsensors=1\n")
    head = "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n"
    rows = "".join(f"{1000 + i}\tsecretuser\t{99 - i}.5\t{(60 - i) * 1048576}\t{i * 4096}\t{i * 512}\t-\t-\t{i % 7}.25"
                   f"\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n" for i in range(60))
    app.pv.on_procs(head + rows)
    app.pv.on_sensors("t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\n"
                      "drives\tnvme0 Composite\tC\t41.85\t84.85\nboard\tgigabyte_wmi temp1\tC\t38\n"
                      "fans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n"
                      "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\n"
                      "other\tacpitz temp1\tC\t16.80\n")


def row_text(s: Screen, y: int) -> str:
    return "".join(map(chr, s.ch[y * s.w:(y + 1) * s.w]))


def screen_has(s: Screen, needle: str) -> bool:
    return any(needle in row_text(s, y) for y in range(s.h))


def hit_of(app: A.App, act: A.Act) -> tuple[int, int, int, int, A.Act] | None:
    for h in app.hits.items:
        if h[4] == act:
            return h
    return None


def click(app: A.App, x: int, y: int) -> bool:
    changed = app.on_keys(f"\x1b[<0;{x + 1};{y + 1}M".encode())
    changed = app.on_keys(f"\x1b[<0;{x + 1};{y + 1}m".encode()) or changed
    app.draw()
    return changed


class Saved(unittest.TestCase):
    def setUp(self) -> None:
        self.priv0 = A.privacy

    def tearDown(self) -> None:
        A.privacy = self.priv0
        A.quit_flag = False


class KeysTest(Saved):
    def test_escape_sequences_parsed_whole(self) -> None:
        self.assertEqual(A.parse_key(b"\x1bOQ")[:2], (A.K_SS3, ord("Q")))
        self.assertEqual(A.parse_key(b"\x1bOQq")[2], 3)
        k, v, n = A.parse_key(b"\x1b[1;2Cx")
        self.assertEqual((k, v, n), (A.K_CSI, (b"1;2", ord("C")), 6))
        self.assertEqual(A.parse_key(b"\x1b[15~")[2], 5)
        self.assertEqual(A.parse_key(b"\x1b[1;")[0], A.K_INCOMPLETE)
        self.assertEqual(A.parse_key(b"\x1bO")[0], A.K_INCOMPLETE)
        self.assertEqual(A.parse_key(b"\x1bq")[2], 2)
        self.assertEqual(A.parse_key(b"\x1b\x1b[C")[2], 1)
        self.assertEqual(A.parse_key(b"q")[:2], (A.K_BYTE, ord("q")))

    def test_function_keys_not_read_as_bytes(self) -> None:
        app = fake_app()
        app.hosts.append(config.Host("two", "/nonexistent-2"))
        app.hosts.append(config.Host("five", "/nonexistent-5"))
        for seq in (b"\x1bOP", b"\x1bOQ", b"\x1bOS", b"\x1b[1;2C", b"\x1b[1;5C", b"\x1b[15~", b"\x1b[2~", b"\x1b[1;2D"):
            app.on_keys(seq)
            self.assertEqual(A.privacy, self.priv0)
            self.assertFalse(A.quit_flag)
            self.assertEqual(app.host_i, 0)
            self.assertEqual(app.mode, A.MODE_LIVE)
            self.assertFalse(app.net_sync)
        app.on_keys(b"\x1b[1;")
        app.on_keys(b"2Q")
        self.assertFalse(A.quit_flag)
        app.on_keys(b"\x1b[D")
        self.assertEqual(app.mode, A.MODE_H1)
        app.mode = A.MODE_LIVE
        app.on_keys(b"\x1bOD")
        self.assertEqual(app.mode, A.MODE_H1)
        app.on_keys(b"q")
        self.assertTrue(A.quit_flag)

    def test_mouse_reports(self) -> None:
        k, m, n = A.parse_key(b"\x1b[<0;12;5Mq")
        self.assertEqual((k, n), (A.K_MOUSE, 10))
        self.assertEqual(m, A.Mouse(A.EV_PRESS, 11, 4, 0))
        self.assertEqual(A.parse_key(b"\x1b[<0;12;5m")[1], A.Mouse(A.EV_RELEASE, 11, 4, 0))
        self.assertEqual(A.parse_key(b"\x1b[<64;1;1M")[1].ev, A.EV_WHEEL_UP)
        self.assertEqual(A.parse_key(b"\x1b[<65;1;1M")[1].ev, A.EV_WHEEL_DOWN)
        self.assertEqual(A.parse_key(b"\x1b[<69;1;1M")[1].ev, A.EV_WHEEL_DOWN)
        self.assertEqual(A.parse_key(b"\x1b[<32;3;8M")[1], A.Mouse(A.EV_DRAG, 2, 7, 0))
        self.assertEqual(A.parse_key(b"\x1b[<2;3;8m")[1].ev, A.EV_RELEASE)
        self.assertEqual(A.parse_key(b"\x1b[<0;300;250M")[1], A.Mouse(A.EV_PRESS, 299, 249, 0))
        for b in (b"\x1b[<0;1M", b"\x1b[<0;1;2;3M", b"\x1b[<;1;1M", b"\x1b[<99999999999;1;1M"):
            k, _v, n = A.parse_key(b)
            self.assertEqual((k, n), (A.K_IGNORED, len(b)))
        self.assertEqual(A.parse_key(b"\x1b[<0;12")[0], A.K_INCOMPLETE)
        k, m, n = A.parse_key(b"\x1b[M" + bytes([32, 42, 37]) + b"z")
        self.assertEqual((n, m), (6, A.Mouse(A.EV_PRESS, 9, 4, 0)))
        self.assertEqual(A.parse_key(b"\x1b[M" + bytes([35, 33, 33]))[1].ev, A.EV_RELEASE)
        self.assertEqual(A.parse_key(b"\x1b[M" + bytes([97, 33, 33]))[1].ev, A.EV_WHEEL_DOWN)
        self.assertEqual(A.parse_key(b"\x1b[M ")[0], A.K_INCOMPLETE)
        self.assertEqual(A.parse_key(b"\x1b[M")[0], A.K_INCOMPLETE)

    def test_mouse_reports_never_act_as_keys(self) -> None:
        app = fake_app()
        app.hosts.append(config.Host("two", "/nonexistent-2"))
        app.scr.resize(120, 40)
        app.draw()
        rep = b"\x1b[<65;21;13M"
        for cut in range(1, len(rep)):
            app.on_keys(rep[:cut])
            app.on_keys(rep[cut:])
            self.assertEqual(app.key_pend, b"")
        leg = b"\x1b[Mq2p"
        for cut in range(1, len(leg)):
            app.on_keys(leg[:cut])
            app.on_keys(leg[cut:])
        burst = bytearray()
        while len(burst) + len(rep) <= A.READ_MAX:
            burst += rep
        burst += b"x" * (A.READ_MAX - len(burst))
        burst[-1] = 0x1B
        app.on_keys(bytes(burst))
        self.assertEqual(app.key_pend, b"\x1b")
        app.on_keys(rep[1:])
        self.assertEqual(app.key_pend, b"")
        self.assertFalse(A.quit_flag)
        self.assertEqual(A.privacy, self.priv0)
        self.assertEqual(app.host_i, 0)
        # a typed ESC is dropped when the next key comes later
        app.on_keys(b"\x1b")
        self.assertEqual(app.key_pend, b"\x1b")
        app.key_pend_ns -= 2 * A.ESC_JOIN_NS
        app.on_keys(b"p")
        self.assertEqual(A.privacy, (self.priv0 + 1) % 3)

    def test_scroll_back_stops_at_retention(self) -> None:
        app = fake_app()
        app.mode = A.MODE_MO1
        for _ in range(1000):
            app.scroll(1)
        self.assertEqual(app.offset, app.cfg.tiers.m15.retention)
        app.scroll(-1)
        self.assertLess(app.offset, app.cfg.tiers.m15.retention)
        for _ in range(1000):
            app.scroll(-1)
        self.assertEqual(app.offset, 0)

    def test_parse_dump_size(self) -> None:
        self.assertEqual(A.parse_dump_size("120x40"), (120, 40))
        self.assertEqual(A.parse_dump_size("0x0"), (0, 0))
        for b in ("x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001"):
            self.assertIsNone(A.parse_dump_size(b))


class HintsTest(unittest.TestCase):
    def test_hint_line(self) -> None:
        s = Screen()
        s.resize(30, 1)
        hits = A.Hits()
        segs = [A.Hint("q quits"), A.Hint("b classic", ("key", ord("b"))), A.Hint("p privacy", ("key", ord("p"))),
                A.Hint("▼ 5 more", ("nav", A.NAV_PAGE_DOWN))]
        A.hint_line(s, 0, 30, segs, 3, hits)
        line = row_text(s, 0)
        self.assertTrue(line.endswith("▼ 5 more"))
        self.assertTrue(line.startswith("q quits · b classic   ▼"))
        self.assertFalse(hits.has(("key", ord("p"))))
        self.assertEqual(hits.at(10, 0), ("key", ord("b")))
        self.assertEqual(hits.at(29, 0), ("nav", A.NAV_PAGE_DOWN))
        self.assertIsNone(hits.at(0, 0))
        h2 = A.Hits(dy=10, clip_h=5)
        self.assertTrue(h2.add(0, 8, 10, 4, A.ACT_PROCS))
        self.assertFalse(h2.add(0, 20, 10, 4, ("key", ord("c"))))
        self.assertEqual(len(h2.items), 1)
        self.assertEqual(h2.at(3, 1), A.ACT_PROCS)
        self.assertIsNone(h2.at(3, 2))


class TermTest(unittest.TestCase):
    def test_mouse_modes(self) -> None:
        r, w = os.pipe()
        try:
            tm = T.Term()
            tm.fd_in, tm.fd_out, tm.mouse = -1, w, True
            tm.enter_tty(True)
            self.assertEqual(os.read(r, 256), T.SCREEN_ON + T.MOUSE_ON)
            tm.leave()
            out = os.read(r, 256)
            self.assertEqual(out, T.MOUSE_OFF + T.SCREEN_OFF)
            for m in (b"\x1b[?1000l", b"\x1b[?1002l", b"\x1b[?1006l"):
                self.assertIn(m, out)
            tm.leave()  # a second leave writes nothing
            tm.enter_tty(True)
            self.assertEqual(os.read(r, 256), T.SCREEN_ON + T.MOUSE_ON)
            tm.leave()
            self.assertEqual(os.read(r, 256), T.MOUSE_OFF + T.SCREEN_OFF)
            tm.enter_tty(False)
            tm.leave()
            self.assertEqual(os.read(r, 256), T.SCREEN_ON + T.SCREEN_OFF)
            tm.mouse = False
            tm.enter_tty(True)
            tm.leave()
            self.assertEqual(os.read(r, 256), T.SCREEN_ON + T.SCREEN_OFF)
        finally:
            os.close(r)
            os.close(w)


SIZES = ((200, 55), (160, 50), (120, 40), (80, 30), (40, 60), (60, 40), (100, 24), (150, 24), (200, 10), (160, 12),
         (120, 16), (100, 8), (60, 20), (48, 6), (24, 50), (34, 40), (16, 30), (30, 12), (120, 4), (80, 3), (20, 2))


class LayoutTest(Saved):
    def test_plan_with_panels_tiles(self) -> None:
        for w, h in ((200, 55), (160, 50), (120, 40), (80, 30), (40, 60), (60, 40), (100, 24), (150, 24), (200, 10),
                     (160, 12), (120, 16), (60, 20), (30, 12)):
            for o0 in (btop.Opts(has_power=True, procs=True, sensors=True), btop.Opts(procs=True),
                       btop.Opts(has_power=True, sensors=True)):
                for flip in (False, True):
                    o = btop.Opts(o0.has_gpu, o0.has_power, o0.procs, o0.sensors, flip)
                    p = btop.plan_with(w, h, o)
                    cover = [0] * (w * h)
                    for r in (p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors):
                        if r.h == 0 or r.w == 0:
                            continue
                        self.assertTrue(r.w >= 4 and r.h >= 3)
                        self.assertTrue(r.x + r.w <= w and r.y + r.h <= p.footer_y)
                        for y in range(r.y, r.y + r.h):
                            for x in range(r.x, r.x + r.w):
                                cover[y * w + x] += 1
                    for y in range(p.footer_y):
                        for x in range(w):
                            self.assertEqual(cover[y * w + x], 1, (w, h, o, x, y))
                    on = p.procs.h > 0 or p.sensors.h > 0
                    if p.kind == btop.WIDE:
                        self.assertEqual(on, not flip)
                    elif p.kind == btop.MEDIUM:
                        self.assertEqual(on, flip)
                    elif flip:
                        self.assertFalse(on)
        self.assertGreaterEqual(btop.plan_with(60, 40, btop.Opts(has_power=True, procs=True, sensors=True)).procs.h, 6)
        sp = btop.plan_with(200, 14, btop.Opts(has_power=True, procs=True, sensors=True))
        self.assertTrue(sp.procs.h > 0 and sp.sensors.h > 0)

    def test_writes_stay_inside_boxes(self) -> None:
        for mac in (False, True):
            for pmode in (0, 1, 2):
                app = fake_app(mac)
                if pmode > 0:
                    fake_panels(app)
                app.panels_flip = pmode == 2
                for w, h in SIZES:
                    app.scr.resize(w, h)
                    app.vscroll = 0
                    seen_procs = seen_sensors = False
                    while True:
                        app.scr.clear()
                        app.scr.clipped = 0
                        btop.draw(app)
                        self.assertEqual(app.scr.clipped, 0, (w, h, mac, pmode, app.vscroll))
                        if h >= 6 and w >= btop.BARE_BELOW:
                            self.assertNotEqual(app.scr.ch[(h - 1) * w], 32)
                        seen_procs = seen_procs or screen_has(app.scr, "sshd-session")
                        seen_sensors = seen_sensors or screen_has(app.scr, "cpu")
                        if app.vscroll >= app.vmax:
                            break
                        app.vscroll = min(app.vscroll + 3, app.vmax)
                    p = btop.plan_with(w, h, app.box_opts(True))
                    if p.procs.h >= 4 and p.procs.w >= 30:
                        self.assertTrue(seen_procs, (w, h, mac, pmode))
                    if p.sensors.h >= 3 and p.sensors.w >= 24:
                        self.assertTrue(seen_sensors, (w, h, mac, pmode))

    def test_process_box_keys(self) -> None:
        app = fake_app()
        fake_panels(app)
        app.scr.resize(200, 55)
        app.draw()
        self.assertTrue(app.pv.want_procs and app.pv.want_sensors)
        for t in ("c cpu", "e energy", "W est", "37 other users", "↑↓ 1-"):
            self.assertTrue(screen_has(app.scr, t), t)
        self.assertFalse(screen_has(app.scr, "n net"))
        self.assertTrue(app.pv.on_key(ord("m"), app.info))
        self.assertFalse(app.pv.on_key(ord("n"), app.info))
        self.assertEqual(app.pv.key, 1)
        app.pv.scroll_by(5)
        self.assertEqual(app.pv.scroll, 5)
        app.pv.scroll_by(-100)
        self.assertEqual(app.pv.scroll, 0)
        app.pv.scroll_by(10_000)
        self.assertLessEqual(app.pv.scroll + app.pv.visible, 412)
        app.scr.clear()
        app.scr.clipped = 0
        app.draw()
        self.assertEqual(app.scr.clipped, 0)

    def test_classic_and_fleet_do_not_ask(self) -> None:
        app = fake_app(True)
        fake_panels(app)
        app.style = A.CLASSIC
        app.scr.resize(200, 55)
        app.pv.want_procs = app.pv.want_sensors = False
        app.draw()
        self.assertFalse(app.pv.want_procs or app.pv.want_sensors)

    def test_privacy_hides_process_details(self) -> None:
        app = fake_app()
        fake_panels(app)
        app.scr.resize(200, 55)
        for lvl in (0, 1, 2):
            A.privacy = lvl
            app.draw()
            self.assertEqual(screen_has(app.scr, "secretus"), lvl == 0)
            self.assertEqual(screen_has(app.scr, "--token"), lvl == 0)
            self.assertEqual(screen_has(app.scr, "sshd"), lvl < 2)

    def test_clicks(self) -> None:
        app = fake_app(True)
        fake_panels(app)
        app.scr.resize(200, 55)
        app.draw()
        m = hit_of(app, ("key", ord("m")))
        assert m is not None
        self.assertLess(m[1], app.scr.h - 1)
        self.assertTrue(click(app, m[0] + 1, m[1]))
        self.assertEqual(app.pv.key, 1)
        ph = hit_of(app, ("key", ord("p")))
        assert ph is not None
        self.assertEqual(ph[1], app.scr.h - 1)
        self.assertTrue(click(app, ph[0], ph[1]))
        self.assertEqual(A.privacy, (self.priv0 + 1) % 3)
        bh = hit_of(app, ("key", ord("b")))
        assert bh is not None
        bx, by = bh[0] + 1, bh[1] + 1
        app.on_keys(b"\x1b[<0;1;1M")
        app.on_keys(f"\x1b[<0;{bx};{by}M\x1b[<32;{bx};{by - 1}M\x1b[<0;{bx};{by}m".encode())
        self.assertEqual(app.style, A.BTOP)
        app.on_keys(f"\x1b[<0;{bx};{by}M\x1b[<0;{ph[0] + 1};{ph[1] + 1}m".encode())
        self.assertEqual(app.style, A.BTOP)
        self.assertTrue(click(app, bh[0], bh[1]))
        self.assertEqual(app.style, A.CLASSIC)
        self.assertFalse(click(app, 0, app.scr.h - 1))
        self.assertFalse(A.quit_flag)
        self.assertFalse(click(app, app.scr.w // 2, app.scr.h // 2))
        bh2 = hit_of(app, ("key", ord("b")))
        assert bh2 is not None
        app.on_keys(f"\x1b[<2;{bh2[0] + 1};{bh2[1] + 1}M\x1b[<2;{bh2[0] + 1};{bh2[1] + 1}m".encode())
        self.assertEqual(app.style, A.CLASSIC)

    def test_narrow_page_scrolls(self) -> None:
        app = fake_app(True)
        fake_panels(app)
        for w, h in ((40, 80), (50, 100), (200, 55), (120, 40), (100, 30)):
            app.scr.resize(w, h)
            app.draw()
            self.assertEqual(app.vmax, 0)
            self.assertFalse(app.on_keys(b"\x1b[H"))
            self.assertFalse(app.on_keys(b"\x1b[1;2B"))
        app.scr.resize(60, 40)
        app.vscroll = 0
        app.draw()
        self.assertGreater(app.vmax, 0)
        self.assertEqual(app.vpage, 39)
        foot = row_text(app.scr, 39)
        self.assertTrue("▼" in foot and "▲" not in foot)
        self.assertTrue(app.on_keys(b"\x1b[<65;5;3M"))
        self.assertEqual(app.vscroll, 3)
        self.assertTrue(app.on_keys(b"\x1b[<64;5;3M"))
        self.assertEqual(app.vscroll, 0)
        self.assertFalse(app.on_keys(b"\x1b[<64;5;3M"))
        app.on_keys(b"\x1b[F")
        self.assertEqual(app.vscroll, app.vmax)
        app.draw()
        foot = row_text(app.scr, 39)
        self.assertTrue("▲" in foot and "▼" not in foot)
        app.on_keys(b"\x1b[H")
        self.assertEqual(app.vscroll, 0)
        app.on_keys(b"\x1b[1;2B")
        self.assertEqual(app.vscroll, 1)
        app.on_keys(b"\x1b[6;2~")
        self.assertEqual(app.vscroll, min(1 + 38, app.vmax))
        app.on_keys(b"\x1b[H")
        app.draw()
        self.assertFalse(app.procs_on_screen)
        app.on_keys(b"\x1b[B")
        self.assertEqual(app.vscroll, 1)
        self.assertEqual(app.pv.scroll, 0)
        app.on_keys(b"\x1b[F")
        app.draw()
        self.assertTrue(app.procs_on_screen)
        pr = hit_of(app, A.ACT_PROCS)
        assert pr is not None
        self.assertTrue(app.on_keys(f"\x1b[<65;{pr[0] + 3};{pr[1] + 2}M".encode()))
        self.assertEqual(app.pv.scroll, 3)
        self.assertEqual(app.vscroll, app.vmax)
        app.on_keys(b"\x1b[B")
        self.assertEqual(app.pv.scroll, 4)
        app.on_keys(b"\x1b[A\x1b[A\x1b[A\x1b[A")
        self.assertEqual(app.pv.scroll, 0)
        self.assertEqual(app.vscroll, app.vmax)
        app.on_keys(b"\x1b[A")
        self.assertEqual(app.vscroll, app.vmax - 1)
        app.on_keys(b"\x1b[H")
        app.draw()
        self.assertIsNone(hit_of(app, ("key", ord("m"))))


class PanelsTest(unittest.TestCase):
    def test_args_tail(self) -> None:
        self.assertEqual(panels.args_tail("bun", "/opt/bin/bun --x 1"), "--x 1")
        self.assertEqual(panels.args_tail("corespotlightd", "/System/Library/corespotlightd"), "")
        self.assertEqual(panels.args_tail("2.1.337", "claude --flag"), "claude --flag")
        self.assertEqual(panels.args_tail("MainThread", "/usr/bin/node a.js"), "node a.js")
        self.assertEqual(panels.args_tail("identityservice", "/System/x/identityservicesd -l"), "-l")
        self.assertEqual(panels.args_tail("Brave Browser",
                                          "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu"),
                         "--type=gpu")

    def test_only_offered_keys(self) -> None:
        info = A.Info()
        info.set("host=x\nprocs=cpu,mem,disk,energy\n")
        st = panels.State()
        self.assertTrue(st.on_key(ord("m"), info))
        self.assertEqual(st.key, 1)
        self.assertFalse(st.on_key(ord("n"), info))
        self.assertFalse(st.on_key(ord("x"), info))
        info.set("host=x\n")
        self.assertFalse(st.on_key(ord("c"), info))
        self.assertFalse(panels.supports_procs(info) or panels.supports_sensors(info))

    def test_requests_and_answers(self) -> None:
        a, b = socket.socketpair()
        cn = proto.Conn(a)
        peer = proto.Conn(b)
        try:
            st = panels.State()
            st.want_procs = st.want_sensors = True
            info = A.Info()
            info.set("host=x\nproto=1\n")
            st.maybe_request(cn, info, 1)
            b.settimeout(0.05)
            with self.assertRaises(socket.timeout):
                b.recv(1, socket.MSG_PEEK)
            info.set("host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n")
            st.on_key(ord("m"), info)
            st.maybe_request(cn, info, 1)
            peer.fill(500)
            f1 = peer.poll()
            assert f1 is not None
            self.assertEqual(f1[0], ord("p"))
            self.assertEqual(f1[1][0], 1)
            self.assertGreaterEqual(struct.unpack("<H", f1[1][1:3])[0], 40)
            f2 = peer.poll()
            if f2 is None:
                peer.fill(500)
                f2 = peer.poll()
            assert f2 is not None
            self.assertEqual(f2[0], ord("n"))
            out = bytearray()
            proto.end(out, proto.begin(out, ord("P")))
            out = bytearray()
            at = proto.begin(out, ord("P"))
            out += b"sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n"
            proto.end(out, at)
            at = proto.begin(out, ord("N"))
            out += b"t=1\n\nfans\tFan 1\trpm\t1200\t5000\n"
            proto.end(out, at)
            peer.send(out)
            got = 0
            while got < 2:
                cn.fill(500)
                while True:
                    fr = cn.poll()
                    if fr is None:
                        break
                    if fr[0] == ord("P"):
                        st.on_procs(fr[1])
                        got += 1
                    elif fr[0] == ord("N"):
                        st.on_sensors(fr[1])
                        got += 1
            self.assertEqual(len(st.rows), 1)
            self.assertEqual(st.rows[0].name, "init")
            self.assertEqual(st.rows[0].mem, 4096)
            self.assertIsNone(st.rows[0].rd)
            self.assertEqual(len(st.ents), 1)
            self.assertEqual(st.ents[0].max, 5000)
            st.maybe_request(cn, info, 2)
            with self.assertRaises(socket.timeout):
                b.recv(1, socket.MSG_PEEK)
        finally:
            cn.close()
            peer.close()


class ReconnectTest(unittest.TestCase):
    def test_status_until_data(self) -> None:
        import tempfile
        d = tempfile.mkdtemp(prefix="vt-")
        path = os.path.join(d, "stall.sock")
        if util.IS_WINDOWS:
            from vitals_py import win_ipc
            lst: Any = win_ipc.PipeListener(path)
        else:
            lst = socket.socket(socket.AF_UNIX)
            lst.bind(path)
            lst.listen(4)
        app = fake_app()
        try:
            app.hosts[0].addr = path
            app.loaded = 0
            app.have_data = True
            app.conn_lost("went silent")
            app.prefill = lambda since: None  # type: ignore[method-assign]
            app.connect_host()
            self.assertIsNotNone(app.conn)
            self.assertIn("waiting for data", app.status_msg)
            app.on_live(struct.pack("<qH", 1_800_000_000, 0))
            self.assertEqual(app.status_msg, "")
            app.set_status("x")
            app.loaded = 1
            app.connect_host()
            self.assertEqual(app.status_msg, "")
        finally:
            if app.conn is not None:
                app.conn.close()
            lst.close()
            try:
                os.unlink(path)
            except OSError:
                pass
            os.rmdir(d)


def fake_fleet_host(f: fleet.Fleet, i: int) -> None:
    h = f.hosts[i]
    h.info.set("host=h%d\ncpu=Ryzen\nif.eno1=ether\n" % i)
    h.dir.reset(3)
    for k, (n, v) in enumerate((("cpu", 40), ("mem.used", 4096), ("mem.total", 16384))):
        h.dir.set(k, n, 1)
        h.dir.vals[k] = v
    h.have = True
    h.live_seen = True
    h.state = fleet.LIVE
    h.last_frame_ns = time.monotonic_ns()


class FleetTest(Saved):
    def test_grid_math(self) -> None:
        sizes = ((40, 80), (80, 24), (120, 40), (200, 60), (50, 100), (60, 40), (100, 10), (30, 5))
        for n in (1, 16, 40, 100):
            for w, h in sizes:
                g0 = fleet.grid_for(w, h, n, 0)
                self.assertTrue(1 <= g0.vis <= g0.rows)
                self.assertTrue(g0.rows * g0.cols >= n and (g0.rows - 1) * g0.cols < n)
                self.assertEqual(sum(g0.row_h(r) for r in range(g0.vis)), g0.avail)
                if g0.scrolls():
                    if g0.avail >= fleet.CARD_MIN:
                        self.assertGreaterEqual(g0.row_h(g0.vis - 1), fleet.CARD_MIN)
                    self.assertTrue(g0.footer)
                    self.assertEqual(g0.above(), 0)
                    self.assertGreater(g0.below(n), 0)
                    ge = fleet.grid_for(w, h, n, 1 << 20)
                    self.assertEqual(ge.first, ge.rows - ge.vis)
                    self.assertEqual(ge.below(n), 0)
                    for sc in range(ge.first + 1):
                        g = fleet.grid_for(w, h, n, sc)
                        shown = min(n, (g.first + g.vis) * g.cols) - g.first * g.cols
                        self.assertEqual(g.above() + shown + g.below(n), n)
                else:
                    self.assertEqual(g0.below(n), 0)
        self.assertFalse(fleet.grid_for(80, 24, 1, 0).scrolls())
        self.assertFalse(fleet.grid_for(200, 60, 16, 0).scrolls())
        g = fleet.grid_for(80, 24, 100, 0)
        self.assertEqual((g.cols, g.vis), (1, 4))
        self.assertEqual(fleet.grid_for(80, 24, 100, 99).first, 96)
        self.assertEqual(fleet.grid_for(200, 60, 100, 0).cols, 2)

    def test_counts_and_clicks(self) -> None:
        hosts = [config.Host(f"h{i}", "/nonexistent") for i in range(100)]
        for n in (1, 16, 40, 100):
            f = fleet.Fleet(hosts[:n])
            self.assertEqual(f.extra, 0)
            for i in range(n):
                fake_fleet_host(f, i)
            s = Screen()
            for w, h in ((40, 80), (80, 24), (120, 40), (200, 60)):
                s.resize(w, h)
                sc = 0
                while True:
                    f.scroll = sc
                    s.clear()
                    s.clipped = 0
                    hits = A.Hits()
                    fleet.draw(f, s, "", hits)
                    self.assertEqual(s.clipped, 0)
                    g = f.grid
                    foot = row_text(s, h - 1)
                    self.assertEqual(g.above() > 0, "▲" in foot)
                    self.assertEqual(g.below(n) > 0, "▼" in foot)
                    self.assertNotIn("not shown", foot)
                    self.assertEqual(hits.at(1, 1), ("host", g.first * g.cols))
                    self.assertEqual("f host view" in foot, hits.has(("key", ord("f"))))
                    if (sc >= g.first and sc > 0) or not g.scrolls():
                        break
                    sc += 1
                if n == 100:
                    self.assertTrue(f.grid.scrolls())

    def test_footer_counts_extra(self) -> None:
        hosts = [config.Host("h", "/nonexistent") for _ in range(fleet.MAX_HOSTS + 4)]
        f = fleet.Fleet(hosts)
        self.assertEqual(f.extra, 4)
        s = Screen()
        s.resize(200, 60)
        fleet.draw(f, s, "")
        self.assertIn("+4 not shown", row_text(s, 59))

    def test_reconnected_not_live(self) -> None:
        f = fleet.Fleet([config.Host("gpu-box", "127.0.0.1:1")])
        fake_fleet_host(f, 0)
        h = f.hosts[0]
        self.assertEqual(fleet.state_label(h)[0], "live")
        a, b = socket.socketpair()
        try:
            f.lost(h)
            f.established(h, a)
            t, warn = fleet.state_label(h)
            self.assertNotEqual(t, "live")
            self.assertTrue(warn)
            fleet.on_live(h, struct.pack("<qH", 1, 0))
            self.assertEqual(fleet.state_label(h)[0], "live")
        finally:
            if h.conn is not None:
                h.conn.close()
            b.close()

    def test_every_address_tried(self) -> None:
        lst = socket.socket(socket.AF_INET)
        lst.bind(("127.0.0.1", 0))
        lst.listen(4)
        port = lst.getsockname()[1]
        try:
            f = fleet.Fleet([config.Host("x", "localhost:1")])
            f.open_ = True
            h = f.hosts[0]
            h.addrs = [(socket.AF_INET6, ("::1", port, 0, 0)), (socket.AF_INET, ("127.0.0.1", port))]
            # a closed port on ::1 (or no IPv6): make the first one refuse
            probe = socket.socket(socket.AF_INET6)
            try:
                probe.bind(("::1", port))
                probe.close()
            except OSError:
                probe.close()
            h.addrs[0] = (socket.AF_INET6, ("::1", 1, 0, 0))
            h.addr_i = 0
            h.state = fleet.CONNECTING
            f.connect_next(h)
            until = time.monotonic() + 3
            while h.conn is None and h.state != fleet.DOWN and time.monotonic() < until:
                fl = f.fds()
                if not fl:
                    break
                p = util.Poller()
                for fd, ev in fl:
                    p.register(fd, ev)
                evs = dict(p.poll(100))
                f.handle([(fd, evs.get(fd, 0)) for fd, _ in fl])
            self.assertIsNotNone(h.conn)
            self.assertEqual(h.state, fleet.LIVE)
            self.assertEqual(h.addr_i, 1)
            f.close()
        finally:
            lst.close()

    def test_lookups_off_thread(self) -> None:
        f = fleet.Fleet([config.Host("a", "127.0.0.1:1"), config.Host("b", "127.0.0.1:2")])
        f.open()
        until = time.monotonic() + 5
        while (f.hosts[0].state != fleet.DOWN or f.hosts[1].state != fleet.DOWN) and time.monotonic() < until:
            fl = f.fds()
            p = util.Poller()
            for fd, ev in fl:
                p.register(fd, ev)
            evs = dict(p.poll(20))
            f.handle([(fd, evs.get(fd, 0)) for fd, _ in fl])
            f.tick()
        self.assertEqual(f.hosts[0].state, fleet.DOWN)
        self.assertIsNone(f.hosts[0].res)
        f.hosts[1].reconnect_at_ns = 1
        f.tick()
        f.close()
        self.assertIsNone(f.hosts[1].res)

    def test_top_process(self) -> None:
        f = fleet.Fleet([config.Host("gpu-box", "/nonexistent")])
        fake_fleet_host(f, 0)
        h = f.hosts[0]
        fleet.on_top(h, b"sort=cpu\nkeys=cpu,mem\nprocs=9\nwindow=2.00\n\n42\troot\t87.6\t4096\t-\t-\t-\t-\t-\tollama\t\n")
        self.assertEqual((h.top_name, h.top_cpu), ("ollama", 87.6))
        s = Screen()
        s.resize(100, 12)
        fleet.draw(f, s, "")
        self.assertTrue(screen_has(s, "top ollama 88%"))
        A.privacy = 2
        s.clear()
        fleet.draw(f, s, "")
        self.assertFalse(screen_has(s, "ollama"))
        self.assertTrue(screen_has(s, "top 88%"))
        # a hostile name over 32 bytes keeps whole codepoints within 32 bytes
        fleet.on_top(h, ("\n\n1\tu\t1\t1\t-\t-\t-\t-\t-\t" + "é" * 40 + "\t\n").encode())
        self.assertEqual(h.top_name, "é" * 16)
        fleet.on_top(h, b"\n\n")
        self.assertEqual(h.top_name, "")

    def test_fleet_click_wheel_keys(self) -> None:
        app = fake_app()
        for i in range(1, 30):
            app.hosts.append(config.Host(f"h{i}", "/nonexistent-h"))
        f = fleet.Fleet(app.hosts)
        app.fleet = f
        app.show_fleet = True
        app.scr.resize(80, 24)
        app.draw()
        self.assertTrue(f.grid.scrolls())
        self.assertEqual(f.scroll, 0)
        app.on_keys(b"\x1b[<65;10;10M")
        self.assertEqual(f.scroll, 1)
        app.on_keys(b"\x1b[B")
        self.assertEqual(f.scroll, 2)
        app.on_keys(b"\x1b[6~")
        self.assertEqual(f.scroll, 2 + f.grid.vis - 1)
        app.on_keys(b"\x1b[F")
        self.assertEqual(f.scroll, f.grid.max_first())
        self.assertFalse(app.on_keys(b"\x1b[<65;10;10M"))
        app.on_keys(b"\x1b[H")
        self.assertEqual(f.scroll, 0)
        rh = f.grid.row_h(0)
        app.on_keys(f"\x1b[<0;5;{rh + 2}M\x1b[<32;5;2M\x1b[<0;5;2m".encode())
        self.assertEqual(f.scroll, 1)
        self.assertTrue(app.show_fleet)
        app.draw()
        more = hit_of(app, ("nav", A.NAV_PAGE_DOWN))
        assert more is not None
        self.assertTrue(click(app, more[0], more[1]))
        self.assertEqual(f.scroll, 1 + f.grid.vis - 1)
        app.on_keys(b"\x1b[F")
        app.draw()
        last = len(app.hosts) - 1
        card = hit_of(app, ("host", last))
        assert card is not None
        self.assertTrue(click(app, card[0] + 2, card[1] + 1))
        self.assertFalse(app.show_fleet)
        self.assertEqual(app.host_i, last)
        if app.conn is not None:
            app.conn.close()
        f.close()


class NoMouseTest(unittest.TestCase):
    def test_no_mouse_never_on(self) -> None:
        tm: Any = T.Term()
        tm.fd_in, tm.fd_out, tm.mouse = -1, -1, False
        tm.enter_tty(True)
        self.assertFalse(tm.mouse_active)
        tm.active = False


class VpnLabel(unittest.TestCase):
    def test_privacy_2_shows_the_tailnet_traffic_as_vpn(self) -> None:
        app = fake_app()
        # add a tailnet interface beside eno1
        names = list(app.dir.names) + ["n.tailscale0.rx", "n.tailscale0.tx"]
        app.dir.reset(len(names))
        for i, nm in enumerate(names):
            app.dir.set(i, nm, 1)
            app.dir.vals[i] = 10 + (i * 37) % 90
        app.tracks.sync(app.dir.names)
        app.info.set(app.info.text + "if.tailscale0=tailscale\n")
        app.scr.resize(200, 55)
        try:
            for sty in (A.BTOP, A.CLASSIC):
                app.style = sty
                for lvl in range(3):
                    A.privacy = lvl
                    app.scr.clear()
                    app.draw()
                    self.assertEqual(screen_has(app.scr, "tailscale"), lvl < 2, (sty, lvl))
                    self.assertEqual(screen_has(app.scr, "vpn ▼"), lvl >= 2, (sty, lvl))
        finally:
            A.privacy = 0


if __name__ == "__main__":
    unittest.main()


class SlotsFastPathTest(unittest.TestCase):
    """add_raw_slots visits only the slots inside the buckets; the result
    must equal the slot-by-slot walk."""

    def test_same_as_full_walk(self) -> None:
        import random
        from vitals_py import store
        from vitals_py.util import sat64, I64_MAX

        def walk(res: store.Result, start: int, iv: int, vals: list[int], scale: int, none: int) -> None:
            s = res.series[0]
            if s.scale == 0:
                s.scale = scale
            for i, v in enumerate(vals):
                if v in (store.MISSING, -2147483648, none):
                    continue
                t = sat64(start + sat64(i * iv))
                if t < res.start or t - res.start > I64_MAX or (t - res.start) // res.step >= res.nb:
                    continue
                s.add_raw((t - res.start) // res.step, store.rescale(v, scale, s.scale))

        rnd = random.Random(1)
        for _ in range(3000):
            st = rnd.randint(-5000, 5000)
            stop = st + rnd.randint(0, 3000)
            step = rnd.randint(1, 300)
            a = store.Result(["x"], st, stop, step, "1m")
            b = store.Result(["x"], st, stop, step, "1m")
            pre = rnd.choice([0, 1000, 7])
            a.series[0].scale = b.series[0].scale = pre
            vals = [rnd.choice([store.MISSING, -2147483648, 5, rnd.randint(-10**6, 10**6)]) for _ in range(rnd.randint(0, 120))]
            s0, iv, sc = rnd.randint(-6000, 6000), rnd.randint(1, 120), rnd.choice([1000, 7, 1])
            a.add_raw_slots(0, s0, iv, vals, sc, 5)
            walk(b, s0, iv, vals, sc, 5)
            x, y = a.series[0], b.series[0]
            self.assertEqual((x.n, x.mn, x.mx, x.sm, x.scale), (y.n, y.mn, y.mx, y.sm, y.scale))


class ZigFixes2Test(Saved):
    """The behaviour zig-fixes2 asks the ports to copy."""

    def test_fmt_cut(self) -> None:
        from vitals_py.util import fmt_cut
        self.assertEqual(fmt_cut("abc 12", 10), "abc 12")
        self.assertEqual(fmt_cut("0123456789", 10), "0123456789")
        self.assertEqual(fmt_cut("0123456789a", 10), "0123456…")
        self.assertEqual(fmt_cut("abcdef" + "é" * 3, 10), "abcdef…")
        self.assertEqual(fmt_cut("€" * 4, 10), "€€…")
        self.assertEqual(fmt_cut("abc", 2), "a")

    def test_long_status_cut_not_dropped(self) -> None:
        app = fake_app()
        addr = "/private/var/folders/xy/" + "d" * 120 + "/T/vitals-parity/host-unknown/vitals.sock"
        app.set_status(f"cannot connect to nope ({addr}); retrying in 1s (r now)")
        self.assertTrue(app.status_msg.endswith("retrying in 1s (r now)"))
        app.set_status("cannot connect to " + "€" * 300)
        b = app.status_msg.encode()
        self.assertTrue(A.STATUS_MAX - 6 < len(b) <= A.STATUS_MAX)
        self.assertTrue(app.status_msg.endswith("€…"))

    def test_leaving_btop_stops_requests(self) -> None:
        app = fake_app()
        fake_panels(app)
        app.scr.resize(200, 55)
        app.draw()
        self.assertTrue(app.pv.want_procs and app.pv.want_sensors)
        app.style = A.CLASSIC
        app.draw()
        self.assertFalse(app.pv.want_procs or app.pv.want_sensors)
        app.style = A.BTOP
        app.draw()
        self.assertTrue(app.pv.want_procs)
        app.show_jobs = True
        app.draw()
        self.assertFalse(app.pv.want_procs or app.pv.want_sensors)
        app.show_jobs = False
        app.panels_flip = True
        app.draw()
        self.assertFalse(app.pv.want_procs or app.pv.want_sensors)
        app.panels_flip = False
        app.draw()
        self.assertTrue(app.pv.want_procs)
        app.scr.resize(10, 1)
        app.draw()
        self.assertFalse(app.pv.want_procs or app.pv.want_sensors)

    def test_narrow_proc_header_lines_up(self) -> None:
        app = fake_app()
        fake_panels(app)
        for w in (22, 28, 30, 34, 36, 40, 60):
            app.scr.resize(w, 12)
            app.scr.clear()
            panels.proc_box(app, btop.Rect(0, 0, w, 12))
            head, row = row_text(app.scr, 1), row_text(app.scr, 2)
            self.assertEqual(head.index("Cpu%"), row.index("99.5"), w)
            self.assertEqual(head.index("Program"), row.index("sshd-session"), w)

    def test_duplicates_independent_of_order(self) -> None:
        hosts = [config.Host("local", "/x"), config.Host("mac", "/y"), config.Host("other", "/z")]
        names = ["host=mac\n", "host=mac\n", "host=gpu-box\n"]
        for order in ((0, 1, 2), (1, 0, 2), (2, 1, 0), (1, 2, 0)):
            f = fleet.Fleet(hosts)
            for i in order:
                f.hosts[i].info.set(names[i])
                f.mark_dups()
            self.assertEqual([h.dup for h in f.hosts], [False, True, False], order)
            self.assertIsNone(f.hosts[1].conn)

    def test_xz_checks(self) -> None:
        import lzma
        from vitals_py import importer
        text = b"time,cpu\n" + b"".join(b"%d,%d\n" % (i, i % 9) for i in range(200))
        for chk in (lzma.CHECK_CRC32, lzma.CHECK_CRC64, lzma.CHECK_SHA256, lzma.CHECK_NONE):
            blob = lzma.compress(text, format=lzma.FORMAT_XZ, check=chk)
            self.assertEqual(importer.xz_text(blob), text)
            self.assertEqual(importer.xz_text(blob + b"junk"), text)
            for k in range(12, len(blob)):
                with self.assertRaises(importer.ImportError_):
                    importer.xz_text(blob[:k])
            if chk != lzma.CHECK_NONE:
                for k in range(12, len(blob)):
                    b = bytearray(blob)
                    b[k] ^= 0x10
                    with self.assertRaises(importer.ImportError_):
                        importer.xz_text(bytes(b))
        bcj = lzma.compress(text, format=lzma.FORMAT_XZ, filters=[{"id": lzma.FILTER_X86}, {"id": lzma.FILTER_LZMA2}])
        with self.assertRaisesRegex(importer.ImportError_, "ReadFailed"):
            importer.xz_text(bcj)
        with self.assertRaisesRegex(importer.ImportError_, "NotXzStream"):
            importer.xz_text(b"not xz at all")
        with self.assertRaises(EOFError):
            importer.xz_text(blob[:8])

    def test_fleet_cards_keep_sides_after_narrow_view(self) -> None:
        # a narrow host view sets btop.bare; the fleet's cards keep all sides
        btop.bare = True
        try:
            f = fleet.Fleet([config.Host("gpu-box", "/nonexistent")])
            fake_fleet_host(f, 0)
            s = Screen()
            s.resize(34, 12)
            fleet.draw(f, s, "")
            self.assertTrue(row_text(s, 0).startswith("╭"))
            self.assertTrue(row_text(s, 1).startswith("│"))
        finally:
            btop.bare = False
