package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.util.HexFormat;

/**
 * import.zig's xz tests (xzText is Sys.str(Xz.decode(blob)) in Java). The
 * assertions about std.compress.xz / std.compress.lzma2 (what Zig's std
 * decoder wrongly accepts) have no Java counterpart and are left out; every
 * xzText assertion is ported byte for byte.
 */
final class XzTest {
    private XzTest() {}

    static byte[] unhex(String h) {
        return HexFormat.of().parseHex(h);
    }

    static String xzText(byte[] blob) {
        return Sys.str(Xz.decode(blob));
    }

    static String err(byte[] blob) {
        try {
            xzText(blob);
            return null;
        } catch (VErr e) {
            return e.name;
        }
    }

    static byte[] cat(byte[] a, byte[] b) {
        byte[] o = new byte[a.length + b.length];
        System.arraycopy(a, 0, o, 0, a.length);
        System.arraycopy(b, 0, o, a.length, b.length);
        return o;
    }

    static int lastIndexOf(byte[] hay, String needle) {
        byte[] n = Sys.bytes(needle);
        outer:
        for (int i = hay.length - n.length; i >= 0; i--) {
            for (int j = 0; j < n.length; j++) if (hay[i + j] != n[j]) continue outer;
            return i;
        }
        return -1;
    }

    static void testBlockChecksIndexAndFooterAreVerifiedAnyCutIsAnError() {
        // regression: std's decoder does not verify block checks, and an
        // archive cut inside a block's check field decoded as a clean end, so a
        // damaged archive imported part of a day without an error
        String text = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n";
        // python lzma (preset 0: one stored LZMA2 chunk, so a flipped data byte
        // still decodes) and `xz -0 --block-size=20` (three blocks with sizes)
        byte[] crc32 = unhex("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a");
        byte[] crc64 = unhex("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a");
        byte[] sha = unhex("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a");
        byte[] none = unhex("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a");
        byte[] multi = unhex("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a");
        byte[][] all = {crc32, crc64, sha, none, multi};
        for (byte[] x : all) {
            eq(text, xzText(x));
            // trailing bytes after the footer are ignored, as std does
            eq(text, xzText(cat(x, Sys.bytes("\u0000\u0000\u0000\u0000junk"))));
            // every cut is an error (std's decoder returned the text so far for a
            // cut inside a check field)
            for (int n = 0; n < x.length; n++) {
                byte[] cut = java.util.Arrays.copyOf(x, n);
                check(err(cut) != null, "cut at " + n + " of " + x.length + " decoded");
            }
        }
        // std accepted the single-block CRC32 archive cut in its check field:
        // the block is lost with no error ("0 rows")
        byte[] cut = java.util.Arrays.copyOf(crc32, 12 + 12 + 3 + 52 + 1 + 2);
        eq("ReadFailed", err(cut));
        // a data byte changed ("1,2" -> "1,3"): the check rejects it
        for (byte[] x : new byte[][] {crc32, crc64, sha, multi}) {
            byte[] bad = x.clone();
            int at = lastIndexOf(bad, "1,2\n");
            check(at >= 0, "data found");
            bad[at + 2] = '3';
            eq("ReadFailed", err(bad));
        }
        for (int xi = 0; xi < all.length; xi++) {
            byte[] x = all[xi];
            for (int i = 12; i < x.length; i++) {
                // a flipped bit anywhere after the stream header is caught (a
                // block with check none relies on the index's sizes and CRC)
                byte[] bad = x.clone();
                bad[i] ^= 0x10;
                String got;
                try {
                    got = xzText(bad);
                } catch (VErr e) {
                    continue;
                }
                check(got.equals(text) || xi == 3, "flip at " + i + " decoded wrong text");
            }
        }
        // the stream header keeps std's error names
        eq("NotXzStream", err(Sys.bytes("not xz at all")));
        eq("EndOfStream", err(java.util.Arrays.copyOf(crc32, 8)));
        byte[] hb = crc32.clone();
        hb[7] = 4;
        eq("WrongChecksum", err(hb));
    }

    static void testAnLzmaChunkWhoseRangeCoderDoesNotEndAtCode0IsCorrupt() {
        // regression: std's LZMA decoder accepted a chunk whose last bytes were
        // damaged when the decoded bytes came out the same (the block check
        // then matches too); liblzma, xz and Python reject it ("Corrupt input
        // data"), and so does the import now (PATH: ReadFailed)
        String text = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n";
        // python lzma.compress(text, check=CHECK_CRC32, preset=0): one LZMA
        // chunk, its data at bytes 30..85
        byte[] good = unhex("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a");
        eq(text, xzText(good));
        // the last data byte 0x00 -> 0x01: same text, but code != 0 at the end
        byte[] bad = good.clone();
        bad[84] ^= 0x01;
        eq("ReadFailed", err(bad));
        // python rejects every one of the 440 single-bit flips of the LZMA
        // data; so does xzText (std accepted 20 of them with the right text)
        for (int i = 30; i < 85; i++) {
            for (int bit = 0; bit < 8; bit++) {
                byte[] y = good.clone();
                y[i] ^= (byte) (1 << bit);
                check(err(y) != null, "flip " + i + "." + bit + " decoded");
            }
        }
    }
}
