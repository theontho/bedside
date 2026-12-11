package vitals

import kotlin.random.Random
import kotlin.test.*

// codec.zig's tests.
class CodecTest {
    private fun roundTrip(slots: LongArray): Int {
        val s = Codec.Scratch()
        val out = Buf()
        Codec.encodeColumn(s, out, slots)
        val back = LongArray(slots.size)
        val r = Reader(out.items())
        Codec.decodeColumn(r, back, s)
        assertEquals(out.len, r.pos)
        assertContentEquals(slots, back)
        return out.len
    }

    @Test fun zigzagRoundTrip() {
        for (c in longArrayOf(0, 1, -1, 2, -2, Long.MAX_VALUE, Long.MIN_VALUE + 1, Long.MIN_VALUE)) assertEquals(c, unzigzag(zigzag(c)))
        assertEquals(1L, zigzag(-1))
        assertEquals(2L, zigzag(1))
    }

    @Test fun varint() {
        val b = Buf()
        val cases = longArrayOf(0, 1, 127, 128, 300, 1L shl 35, -1L)
        for (c in cases) b.varint(c)
        val r = Reader(b.items())
        for (c in cases) assertEquals(c, r.varint())
        assertFailsWith<VErr> { r.varint() }
    }

    @Test fun simple8bRoundTrip() {
        val b = Buf()
        val rnd = Random(1)
        val vals = LongArray(1000) { i -> if (i % 97 < 50) 0 else rnd.nextLong() ushr (4 + rnd.nextInt(60)) }
        val n = Codec.simple8bEncode(b, vals)
        val out = LongArray(1000)
        Codec.simple8bDecode(Reader(b.items()), n, out, 0, 1000)
        assertContentEquals(vals, out)
    }

    @Test fun columnModes() {
        val c = LongArray(3600) { 42 }
        assertTrue(roundTrip(c) < 10)
        c.fill(MISSING)
        assertTrue(roundTrip(c) < 6)
        for (i in c.indices) c[i] = i * 7L + 1000
        assertTrue(roundTrip(c) < 150)
        for (i in c.indices) c[i] = if (i % 600 < 30) MISSING else (i % 17).toLong()
        roundTrip(c)
        roundTrip(longArrayOf(5))
        roundTrip(longArrayOf(5, -9))
        roundTrip(longArrayOf(MISSING, 3))
        roundTrip(longArrayOf(Int.MAX_VALUE.toLong(), Int.MIN_VALUE.toLong(), 0, Int.MAX_VALUE.toLong()))
    }

    @Test fun columnFuzz() {
        val rnd = Random(0xC0FFEE)
        repeat(400) {
            val n = 1 + rnd.nextInt(4000)
            val style = rnd.nextInt(5)
            val amp = 1L shl rnd.nextInt(40)
            var x = rnd.nextLong(-amp, amp + 1)
            val slots = LongArray(n) {
                x = when (style) {
                    0 -> rnd.nextLong(-amp, amp + 1)
                    1 -> x + rnd.nextLong(-3, 4)
                    2 -> x + 5
                    3 -> if (rnd.nextBoolean()) 0 else amp
                    else -> rnd.nextLong(Int.MIN_VALUE.toLong(), Int.MAX_VALUE.toLong() + 1)
                }
                if (rnd.nextInt(100) < 3) MISSING else x
            }
            roundTrip(slots)
        }
    }

    @Test fun extremeValuesOverflowOrRoundTrip() {
        // values spanning more than 2^60 cannot be encoded by any mode
        val s = Codec.Scratch()
        assertFailsWith<VErr> { Codec.encodeColumn(s, Buf(), longArrayOf(Long.MAX_VALUE, Long.MIN_VALUE + 1, 0)) }
    }

    @Test fun decodeGarbageNeverCrashes() {
        val rnd = Random(7)
        val s = Codec.Scratch()
        val out = LongArray(500)
        repeat(5000) {
            val n = rnd.nextInt(256)
            val bytes = rnd.nextBytes(n)
            val m = 1 + rnd.nextInt(500)
            try { Codec.decodeColumn(Reader(bytes), out, s, 0, m) } catch (e: VErr) { assertEquals("Corrupt", e.name) }
        }
    }
}
