"""Deferred durable writes of import-host-telemetry (store.Batch)."""
import os
import tempfile
import unittest

from vitals_py import store


class BatchTest(unittest.TestCase):
    def test_a_batch_changes_nothing_until_flush(self) -> None:
        tiers = store.Tiers()
        day = 1_796_515_200
        raw = [store.RawSeries("x", 1, list(range(3600)))]
        with tempfile.TemporaryDirectory() as root, tempfile.TemporaryDirectory() as ref:
            for k in range(2):
                store.rollup_into(ref, tiers.m1, day + k * 3600, 1, raw)
                store.rollup_into(ref, tiers.m15, day + k * 3600, 1, raw)
            final = f"{root}/1m/{day}.vch"
            tmp = f"{root}/1m/.tmp-{day}.vch"
            # dropped without a flush: no chunk, no temp file left
            b = store.Batch(root)
            store.rollup_into(root, tiers.m1, day, 1, raw, b)
            self.assertFalse(os.path.exists(final))
            self.assertTrue(os.path.exists(tmp))
            b.discard()
            self.assertFalse(os.path.exists(tmp))
            b = store.Batch(root)
            for k in range(2):
                store.rollup_into(root, tiers.m1, day + k * 3600, 1, raw, b)
                store.rollup_into(root, tiers.m15, day + k * 3600, 1, raw, b)
            self.assertEqual(len(b.pending), 2)  # one file per tier, rewritten
            self.assertFalse(os.path.exists(final))
            b.flush()
            self.assertEqual(b.pending, [])
            for tier in (tiers.m1, tiers.m15):
                cs = tier.chunk_start(day)
                self.assertEqual(store.read_chunk(store.tier_dir(root, tier.name), cs),
                                 store.read_chunk(store.tier_dir(ref, tier.name), cs))


if __name__ == "__main__":
    unittest.main()
