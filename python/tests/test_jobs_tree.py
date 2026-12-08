"""Process tree accounting for macOS jobs (jobs_tree.py), as the Zig test."""
import unittest

from vitals_py.jobs_tree import ProcTree, ProcUsage


class ProcessTreeTest(unittest.TestCase):
    def test_reaped_children_counted_once_escaped_ones_stop(self) -> None:
        u: dict[int, ProcUsage] = {}
        tr = ProcTree()
        # root 10 -> child 11 -> grandchild 12; 99 is unrelated (tuples: ppid, pid, start)
        p1 = sorted([(1, 99, 1), (1, 10, 5), (10, 11, 6), (11, 12, 7)])
        u[99] = ProcUsage(u=1000)
        u[10] = ProcUsage(u=100, mem=1)
        u[11] = ProcUsage(u=200, s=20, rd=5, mem=2)
        u[12] = ProcUsage(u=300, e=7, mem=4, has_e=True)
        self.assertTrue(tr.sample(p1, 10, 5, u.get))
        self.assertEqual((tr.u, tr.mem, tr.has_e), (600, 7, True))
        # 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
        p2 = sorted([(1, 99, 1), (1, 10, 5), (10, 11, 6)])
        u[11] = ProcUsage(u=210, s=20, cu=350, rd=9, mem=2)
        self.assertTrue(tr.sample(p2, 10, 5, u.get))
        self.assertEqual((tr.u, tr.rd, tr.e), (660, 9, 7))
        # 11 exits (reaped by 10 with child time 210+350), unseen child 13 of
        # 10 lived and was reaped in between (child time +40)
        p3 = sorted([(1, 10, 5), (1, 14, 9)])
        u[10] = ProcUsage(u=100, cu=210 + 350 + 40, mem=1)
        self.assertTrue(tr.sample(p3, 10, 5, u.get))
        self.assertEqual((tr.u, tr.s), (700, 20))
        # a pid reused by another process: the root is gone
        self.assertFalse(tr.sample([(1, 10, 50)], 10, 5, u.get))
        self.assertFalse(tr.sample([], 10, 5, u.get))


if __name__ == "__main__":
    unittest.main()
