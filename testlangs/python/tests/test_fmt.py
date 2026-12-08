"""Zig-compatible number formatting (values checked against zig 0.17)."""
import unittest

from vitals_py.util import f32, zfmt, zfmt32, zpad


class FmtTest(unittest.TestCase):
    def test_round_half_up_on_shortest_digits(self) -> None:
        self.assertEqual(zpad(zfmt(0.5, 0), 3, ">"), "  1")
        self.assertEqual(zpad(zfmt(2.5, 0), 3, ">"), "  3")
        self.assertEqual(zpad(zfmt(42.5, 0), 3, ">"), " 43")
        self.assertEqual(zfmt(1.005, 2), "1.01")
        self.assertEqual(zfmt(0.125, 2), "0.13")

    def test_plain(self) -> None:
        self.assertEqual(zfmt(3.0), "3")
        self.assertEqual(zfmt(0.1), "0.1")
        self.assertEqual(zfmt(float("nan"), 2), "nan")
        self.assertEqual(zfmt(float("inf"), 1), "inf")

    def test_f32(self) -> None:
        self.assertEqual(zfmt32(f32(0.1), 2), "0.10")
        self.assertEqual(zfmt32(f32(1.005), 2), "1.01")
        self.assertEqual(zfmt32(f32(2.5), 0), "3")


if __name__ == "__main__":
    unittest.main()
