"""TUI layout and parsing details."""
import unittest

from vitals_py.tui import btop, jobsview
from vitals_py.tui.term import Screen, ucut, ulen


class TuiTest(unittest.TestCase):
    def test_plan_tiles(self) -> None:
        for w, h in ((200, 55), (160, 50), (120, 40), (80, 30), (40, 60), (60, 40), (40, 24)):
            for gpu in (False, True):
                for pw in (False, True):
                    p = btop.plan(w, h, gpu, pw)
                    area = sum(r.w * r.h for r in (p.cpu, p.mem, p.disks, p.net, p.gpu, p.power))
                    self.assertLessEqual(area, w * h)

    def test_jobs_json_strict(self) -> None:
        v = jobsview.View()
        v.on_jobs(b'{"live":[],"done":[{"label":"a"}],"done":[]}')
        self.assertFalse(v.have)
        v.on_jobs(b'{"live":[{"label":"x","now":{"w":NaN}}]}')
        self.assertFalse(v.have)
        v.on_jobs(b'{"live":[{"label":"x","now":{"w":2}},{"label":"y","now":{"w":5}}],"done":[]}')
        self.assertTrue(v.have)
        self.assertEqual([r.label for r in v.live], ["y", "x"])

    def test_untracked_host(self) -> None:
        s = Screen()
        s.resize(100, 6)
        v = jobsview.View()
        v.have = True
        v.draw(s, "mac", True, False)
        text = "".join(map(chr, s.ch))
        self.assertIn("does not track agent-coord jobs (an older version)", text)
        self.assertNotIn("no agent-coord jobs running", text)
        v.off = True
        s.clear()
        v.draw(s, "mac", True, False)
        self.assertIn("job tracking is off on this host", "".join(map(chr, s.ch)))
        v.off = False
        v.on_jobs(b'{"live":[],"done":[]}')
        s.clear()
        v.draw(s, "gpu-box", True, True)
        self.assertIn("no agent-coord jobs running", "".join(map(chr, s.ch)))
        # no state.json: agent-coord is not installed (an answer without the key: found)
        v.on_jobs(b'{"live":[],"done":[],"agent_coord":false}')
        s.clear()
        v.draw(s, "gpu-box", True, True)
        text = "".join(map(chr, s.ch))
        self.assertIn("agent-coord not found on this host", text)
        self.assertNotIn("no agent-coord jobs running", text)

    def test_ulen_invalid_utf8(self) -> None:
        bad = b"ab\xffc".decode("utf-8", "surrogateescape")
        self.assertEqual(ulen(bad), 4)
        self.assertEqual(ulen("höst"), 4)
        self.assertEqual(ucut("höst", 2), "hö")


if __name__ == "__main__":
    unittest.main()
