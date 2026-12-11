package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;

/**
 * ZigFmt.fmt / fmtF32 against Zig's own "{d}" / "{d:.N}" output.
 * zigfmt-gold.txt was written by a small Zig 0.17.1 program (fixed cases,
 * splitmix-generated doubles like testlangs/c/tests/zigfmt-diff.c: random bit
 * patterns, decimals, quotients, integers near 2^53/2^63, powers of 10 and 2
 * and their neighbours, ties, subnormals; and f32 bit patterns). Lines:
 *   d HEXBITS {d} {d:.0} {d:.1} ... {d:.6}
 *   f HEXBITS32 {d}
 */
final class ZigFmtTest {
    private ZigFmtTest() {}

    static List<String> gold() throws IOException {
        for (Path p : new Path[] {Path.of("tests/vitals/zigfmt-gold.txt"), Path.of("java/tests/vitals/zigfmt-gold.txt")}) {
            if (Files.exists(p)) return Files.readAllLines(p, StandardCharsets.ISO_8859_1);
        }
        try (InputStream in = ZigFmtTest.class.getResourceAsStream("zigfmt-gold.txt")) {
            if (in != null) return List.of(new String(in.readAllBytes(), StandardCharsets.ISO_8859_1).split("\n"));
        }
        throw new AssertionError("zigfmt-gold.txt not found (run from testlangs/java)");
    }

    static void testGoldenDoublesAndFloats() throws IOException {
        int nd = 0, nf = 0, bad = 0;
        StringBuilder first = new StringBuilder();
        for (String line : gold()) {
            if (line.isEmpty()) continue;
            String[] f = line.split(" ");
            if (f[0].equals("d")) {
                double v = Double.longBitsToDouble(Long.parseUnsignedLong(f[1], 16));
                String[] got = new String[8];
                got[0] = ZigFmt.fmt(v);
                for (int p = 0; p <= 6; p++) got[p + 1] = ZigFmt.fmt(v, p);
                for (int k = 0; k < 8; k++) {
                    if (!got[k].equals(f[k + 2])) {
                        if (bad++ < 10) first.append("\n  ").append(f[1]).append(k == 0 ? " {d}" : " {d:." + (k - 1) + "}")
                                .append(" want ").append(f[k + 2]).append(" got ").append(got[k]);
                    }
                }
                nd++;
            } else if (f[0].equals("f")) {
                float v = Float.intBitsToFloat((int) Long.parseLong(f[1], 16));
                if (oneDigitSubnormal(v)) continue; // covered by testFmtF32OneDigitSubnormals
                String got = ZigFmt.fmtF32(v);
                if (!got.equals(f[2]) && bad++ < 10) first.append("\n  f32 ").append(f[1]).append(" want ").append(f[2]).append(" got ").append(got);
                nf++;
            }
        }
        check(nd > 1000 && nf > 1000, "gold file has " + nd + " doubles, " + nf + " floats");
        check(bad == 0, bad + " mismatches with Zig:" + first);
    }

    /** f32 whose shortest digits are one digit (Java's Float.toString pads to two). */
    static boolean oneDigitSubnormal(float v) {
        return Math.abs(v) < Float.MIN_NORMAL && v != 0 && Float.toString(Math.abs(v)).matches("[0-9]\\.[1-9]E-[0-9]+");
    }

    /**
     * KNOWN SRC BUG (ZigFmt.fmtF32): it takes the digits of Float.toString,
     * which never prints a single digit (JDK spec: when the shortest decimal
     * has one digit, the closest two-digit decimal is chosen instead). Zig
     * prints the shortest: 1e-45 for the smallest subnormal where Java gives
     * 1.4e-45. Expected values are Zig 0.17.1 output.
     */
    static void testFmtF32OneDigitSubnormals() {
        String z = "0.000000000000000000000000000000000000000000";
        eq(z + "001", ZigFmt.fmtF32(Float.intBitsToFloat(1)));
        eq(z + "003", ZigFmt.fmtF32(Float.intBitsToFloat(2)));
        eq(z + "004", ZigFmt.fmtF32(Float.intBitsToFloat(3)));
        eq(z + "007", ZigFmt.fmtF32(Float.intBitsToFloat(5)));
        eq("-" + z + "001", ZigFmt.fmtF32(Float.intBitsToFloat(0x80000001)));
        eq(z + "01", ZigFmt.fmtF32(Float.intBitsToFloat(7)));
        eq(z + "022", ZigFmt.fmtF32(Float.intBitsToFloat(0x10)));
    }

    // known cases from testlangs/c/tests/test_codec.c (zfmt_matches_zig)
    static void testKnownCases() {
        eq("45.7", ZigFmt.fmt(45.7));
        eq("30", ZigFmt.fmt(30));
        eq("0.55", ZigFmt.fmt(0.55));
        eq("0.3333333333333333", ZigFmt.fmt(1.0 / 3));
        eq("0.13", ZigFmt.fmt(0.125, 2)); // Zig rounds the shortest digits half up
        eq("3", ZigFmt.fmt(2.5, 0));
        eq("0.00", ZigFmt.fmt(0.004, 2));
        eq("0.01", ZigFmt.fmt(0.006, 2));
        eq("100.0", ZigFmt.fmt(99.96, 1));
        eq("0.000", ZigFmt.fmt(0, 3));
        eq("-1.5", ZigFmt.fmt(-1.5, 1));
        eq("1000000000000000000000", ZigFmt.fmt(1e21));
        eq("12346", ZigFmt.fmt(12345.678, 0));
        // 2^378: Zig prints 6156563468186638 and 98 zeros
        eq("6156563468186638" + "0".repeat(98), ZigFmt.fmt(Math.scalb(1.0, 378)));
    }
}
