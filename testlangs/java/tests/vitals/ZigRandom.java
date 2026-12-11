package vitals;

/**
 * Zig's std.Random.DefaultPrng (Xoshiro256++, seeded through SplitMix64) and
 * the std.Random helpers the Zig tests use, so the ported tests walk the
 * same pseudo-random inputs as the Zig ones.
 */
final class ZigRandom {
    private final long[] s = new long[4];

    ZigRandom(long seed) {
        long x = seed;
        for (int i = 0; i < 4; i++) {
            x += 0x9e3779b97f4a7c15L;
            long z = x;
            z = (z ^ (z >>> 30)) * 0xbf58476d1ce4e5b9L;
            z = (z ^ (z >>> 27)) * 0x94d049bb133111ebL;
            s[i] = z ^ (z >>> 31);
        }
    }

    long next() {
        long r = Long.rotateLeft(s[0] + s[3], 23) + s[0];
        long t = s[1] << 17;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= t;
        s[3] = Long.rotateLeft(s[3], 45);
        return r;
    }

    /** rnd.int(u64) (and any integer type up to 64 bits: its low bits). */
    long int64() { return next(); }

    boolean bool() { return (next() & 1) != 0; }

    /** rnd.bytes(buf[0..n]). */
    void bytes(byte[] buf, int n) {
        int i = 0;
        int aligned = n - (n & 7);
        while (i < aligned) {
            long v = next();
            for (int j = 0; j < 8; j++, v >>>= 8) buf[i + j] = (byte) v;
            i += 8;
        }
        if (i != n) {
            long v = next();
            for (; i < n; i++, v >>>= 8) buf[i] = (byte) v;
        }
    }

    /** uintLessThan for types of at most 32 bits (u6, u8, u32). */
    long uintLessThan32(long lessThan) {
        long x = next() & 0xffffffffL;
        long m = x * lessThan;
        long l = m & 0xffffffffL;
        if (l < lessThan) {
            long t = (-lessThan) & 0xffffffffL;
            if (t >= lessThan) {
                t -= lessThan;
                if (t >= lessThan) t %= lessThan;
            }
            while (l < t) {
                x = next() & 0xffffffffL;
                m = x * lessThan;
                l = m & 0xffffffffL;
            }
        }
        return m >>> 32;
    }

    /** uintLessThan for u64 / usize. */
    long uintLessThan64(long lessThan) {
        long x = next();
        long hi = Math.unsignedMultiplyHigh(x, lessThan);
        long l = x * lessThan;
        if (Long.compareUnsigned(l, lessThan) < 0) {
            long t = -lessThan;
            if (Long.compareUnsigned(t, lessThan) >= 0) {
                t -= lessThan;
                if (Long.compareUnsigned(t, lessThan) >= 0) t = Long.remainderUnsigned(t, lessThan);
            }
            while (Long.compareUnsigned(l, t) < 0) {
                x = next();
                hi = Math.unsignedMultiplyHigh(x, lessThan);
                l = x * lessThan;
            }
        }
        return hi;
    }

    /** intRangeAtMost(i64, lo, hi). */
    long intRangeAtMost64(long lo, long hi) {
        long span = hi - lo;
        long u = span == -1L ? next() : uintLessThan64(span + 1);
        return lo + u;
    }
}
