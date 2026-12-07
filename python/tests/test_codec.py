"""Column codec and chunk round trips."""
import random
import unittest

from vitals_py import store
from vitals_py.codec import MISSING, Reader, decode_column, encode_column


def _series(rng: random.Random, n: int) -> list[int]:
    kind = rng.randrange(5)
    if kind == 0:
        return [MISSING] * n
    if kind == 1:
        c = rng.randrange(-1000, 1000)
        return [c] * n
    if kind == 2:
        v = 0
        out = []
        for _ in range(n):
            v += rng.randrange(-3, 4)
            out.append(v if rng.random() > 0.1 else MISSING)
        return out
    if kind == 3:
        return [rng.randrange(-(1 << 31) + 1, 1 << 31) for _ in range(n)]
    return [rng.choice([MISSING, 0, 1, -1, (1 << 31) - 1, -(1 << 31) + 1]) for _ in range(n)]


class CodecTest(unittest.TestCase):
    def test_column_round_trip(self) -> None:
        rng = random.Random(1)
        for _ in range(300):
            n = rng.choice([1, 2, 7, 60, 900, 3600])
            vals = _series(rng, n)
            b = bytearray()
            encode_column(b, vals)
            self.assertEqual(decode_column(Reader(bytes(b)), n), vals)

    def test_chunk_round_trip(self) -> None:
        rng = random.Random(2)
        w = store.ChunkWriter(store.RAW, 3600, 1, 3600)
        want = {}
        for i in range(20):
            vals = _series(rng, 3600)
            want[f"s{i}"] = vals
            w.add_series(f"s{i}", i + 1, [vals])
        data = bytes(w.finish())
        r = store.ChunkReader(data)
        got = {e.name: store.decode_entry(e, r.slots)[0] for e in r.entries()}
        self.assertEqual(got, want)

    def test_crc_detects_flip(self) -> None:
        w = store.ChunkWriter(store.RAW, 0, 1, 60)
        w.add_series("cpu", 10, [list(range(60))])
        data = bytearray(w.finish())
        data[40] ^= 1
        with self.assertRaises(Exception):
            store.ChunkReader(bytes(data))


if __name__ == "__main__":
    unittest.main()
