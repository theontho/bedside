package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.util.Arrays;

/** codec.zig tests. */
final class CodecTest {
    private CodecTest() {}

    static final long MISSING = Codec.MISSING;

    /** codec.zig roundTrip: encode, decode, compare; returns the encoded size. */
    static int roundTrip(long[] slots) {
        Codec.Scratch s = new Codec.Scratch();
        Codec.Buf out = new Codec.Buf();
        Codec.encodeColumn(s, out, slots);
        long[] back = new long[slots.length];
        Codec.Reader r = new Codec.Reader(out.toArray());
        Codec.decodeColumn(r, back, new Codec.DecodeScratch());
        eq(0, r.rest());
        check(Arrays.equals(slots, back), "round trip of " + slots.length + " slots");
        return out.len();
    }

    static void testZigzag() {
        long[] cases = {0, 1, -1, 2, -2, Long.MAX_VALUE, Long.MIN_VALUE + 1, Long.MIN_VALUE};
        for (long c : cases) eq(c, Codec.unzigzag(Codec.zigzag(c)));
        eq(1L, Codec.zigzag(-1));
        eq(2L, Codec.zigzag(1));
    }

    static void testVarint() {
        Codec.Buf b = new Codec.Buf();
        long[] cases = {0, 1, 127, 128, 300, 1L << 35, -1L /* maxInt(u64) */};
        for (long c : cases) b.varint(c);
        Codec.Reader r = new Codec.Reader(b.toArray());
        for (long c : cases) eq(c, r.varint());
        try {
            r.varint();
            check(false, "expected Corrupt");
        } catch (VErr e) {
            eq("Corrupt", e.name);
        }
    }

    static void testSimple8bRoundTrip() {
        Codec.Buf b = new Codec.Buf();
        long[] vals = new long[1000];
        ZigRandom rnd = new ZigRandom(1);
        for (int i = 0; i < vals.length; i++) {
            if (i % 97 < 50) vals[i] = 0;
            else {
                long x = rnd.int64();
                vals[i] = x >>> (4 + rnd.uintLessThan32(60));
            }
        }
        int n = Codec.simple8bEncode(b, vals, vals.length);
        long[] out = new long[1000];
        Codec.Reader r = new Codec.Reader(b.toArray());
        Codec.simple8bDecode(r, n, out, 0, out.length);
        check(Arrays.equals(vals, out), "simple8b values");
    }

    static void testColumnModes() {
        long[] c = new long[3600];
        // constant
        Arrays.fill(c, 42);
        check(roundTrip(c) < 10, "constant");
        // all missing
        Arrays.fill(c, MISSING);
        check(roundTrip(c) < 6, "all missing");
        // linear ramp (dod -> all zeros)
        for (int i = 0; i < c.length; i++) c[i] = (long) i * 7 + 1000;
        check(roundTrip(c) < 150, "ramp");
        // gaps
        for (int i = 0; i < c.length; i++) c[i] = i % 600 < 30 ? MISSING : i % 17;
        roundTrip(c);
        // single value, two values
        roundTrip(new long[] {5});
        roundTrip(new long[] {5, -9});
        roundTrip(new long[] {MISSING, 3});
        // extremes
        roundTrip(new long[] {Integer.MAX_VALUE, Integer.MIN_VALUE, 0, Integer.MAX_VALUE});
    }

    static void testColumnFuzz() {
        ZigRandom rnd = new ZigRandom(0xC0FFEE);
        long[] buf = new long[4000];
        for (int iter = 0; iter < 400; iter++) {
            int n = 1 + (int) rnd.uintLessThan64(buf.length);
            long[] slots = new long[n];
            long style = rnd.uintLessThan32(5);
            long amp = 1L << rnd.uintLessThan32(40);
            long x = rnd.intRangeAtMost64(-amp, amp);
            for (int i = 0; i < n; i++) {
                if (style == 0) x = rnd.intRangeAtMost64(-amp, amp);
                else if (style == 1) x += rnd.intRangeAtMost64(-3, 3);
                else if (style == 2) x += 5;
                else if (style == 3) x = rnd.bool() ? 0 : amp;
                else x = rnd.intRangeAtMost64(Integer.MIN_VALUE, Integer.MAX_VALUE);
                slots[i] = rnd.uintLessThan32(100) < 3 ? MISSING : x;
            }
            roundTrip(slots);
        }
    }

    static void testDecodeGarbageNeverCrashes() {
        ZigRandom rnd = new ZigRandom(7);
        byte[] bytes = new byte[256];
        long[] out = new long[500];
        Codec.DecodeScratch ds = new Codec.DecodeScratch();
        for (int iter = 0; iter < 5000; iter++) {
            int n = (int) rnd.uintLessThan64(bytes.length);
            rnd.bytes(bytes, n);
            int m = 1 + (int) rnd.uintLessThan64(out.length);
            Codec.Reader r = new Codec.Reader(bytes, 0, n);
            try {
                Codec.decodeColumn(r, out, 0, m, ds);
            } catch (VErr e) {
                // an error is fine; any other exception is a crash
            }
        }
    }
}
