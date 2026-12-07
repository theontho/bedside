"""Open-hour merging in queries."""
import random
import unittest

from vitals_py import store
from vitals_py.codec import MISSING


class MergeTest(unittest.TestCase):
    def test_merge_equals_adding_the_slots(self) -> None:
        # Db.query buckets the open hour once per name and merges it into
        # every series of that name (hostile-client q-n65535 took 6-8 s)
        rng = random.Random(3)
        for _ in range(50):
            start = 1_800_000_000 + rng.randrange(-4000, 4000)
            step = rng.choice([1, 7, 60, 600])
            vals = [rng.choice([MISSING, rng.randrange(-(1 << 31) + 1, 1 << 31)]) for _ in range(rng.randrange(0, 3700))]
            a = store.Result(["cpu", "cpu"], start, start + 3600, step, "raw")
            a.series[0].add_raw(0, 5)  # file data already in the first
            a.series[0].scale = 10
            b = store.Result(["cpu", "cpu"], start, start + 3600, step, "raw")
            b.series[0].add_raw(0, 5)
            b.series[0].scale = 10
            for si in range(2):
                a.add_raw_slots(si, 1_800_000_000, 1, vals, 10)
            tmp = store.Result(["cpu"], start, start + 3600, step, "raw")
            tmp.add_raw_slots(0, 1_800_000_000, 1, vals, 10)
            for s in b.series:
                s.merge(tmp.series[0])
            for x, y in zip(a.series, b.series):
                self.assertEqual((x.scale, x.n, x.mn, x.mx, x.sm), (y.scale, y.n, y.mn, y.mx, y.sm))


if __name__ == "__main__":
    unittest.main()
