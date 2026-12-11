package vitals;

import java.security.MessageDigest;
import java.util.Arrays;

/**
 * .xz (LZMA2) decoder for import-host-telemetry, accepting and rejecting
 * exactly what Zig's import.zig xzText does (its own verified container
 * around std.compress.lzma2). Ported from testlangs/c/src/xz.c. Errors:
 * EndOfStream, NotXzStream or WrongChecksum for the 12-byte stream header,
 * ReadFailed for anything after it.
 */
public final class Xz {
    private Xz() {}

    private static final class Fail extends RuntimeException {
        Fail() { super(null, null, false, false); }
    }

    private static final Fail FAIL = new Fail();

    static final class In {
        final byte[] p;
        final int n;
        int pos;

        In(byte[] p, int n, int pos) {
            this.p = p;
            this.n = n;
            this.pos = pos;
        }

        int take() {
            if (pos >= n) throw FAIL;
            return p[pos++] & 0xff;
        }

        int be16() {
            if (n - pos < 2) throw FAIL;
            int v = (p[pos] & 0xff) << 8 | (p[pos + 1] & 0xff);
            pos += 2;
            return v;
        }

        /** Reader.takeLeb128(u64) */
        long leb() {
            long v = 0;
            for (int it = 0; it < 10; it++) {
                int b = take();
                v |= (long) (b & 0x7F) << (7 * it);
                if (it == 9) {
                    boolean fits = ((b & 0x7F) >> 1) == 0;
                    while ((b & 0x80) != 0) {
                        b = take();
                        if ((b & 0x7F) != 0) fits = false;
                    }
                    if (!fits) throw FAIL;
                    return v;
                }
                if ((b & 0x80) == 0) return v;
            }
            throw FAIL;
        }
    }

    // ------------------------------------------------------------ range coder

    static final class Rc {
        int range, code;
    }

    static void rcInit(Rc rc, In r) {
        if (r.take() != 0) throw FAIL;
        if (r.n - r.pos < 4) throw FAIL;
        rc.code = Codec.le32(r.p, r.pos);
        rc.code = Integer.reverseBytes(rc.code);
        r.pos += 4;
        rc.range = 0xFFFFFFFF;
    }

    static void rcNorm(Rc rc, In r) {
        if (Integer.compareUnsigned(rc.range, 0x01000000) < 0) {
            int b = r.take();
            rc.range <<= 8;
            rc.code = (rc.code << 8) ^ b;
        }
    }

    static int rcBit(Rc rc, In r, short[] probs, int i) {
        int prob = probs[i] & 0xffff;
        int bound = (rc.range >>> 11) * prob;
        int bit;
        if (Integer.compareUnsigned(rc.code, bound) < 0) {
            probs[i] = (short) (prob + ((0x800 - prob) >>> 5));
            rc.range = bound;
            bit = 0;
        } else {
            probs[i] = (short) (prob - (prob >>> 5));
            rc.code -= bound;
            rc.range -= bound;
            bit = 1;
        }
        rcNorm(rc, r);
        return bit;
    }

    static int rcDirect(Rc rc, In r, int count) {
        int v = 0;
        for (int i = 0; i < count; i++) {
            rc.range >>>= 1;
            int bit = Integer.compareUnsigned(rc.code, rc.range) >= 0 ? 1 : 0;
            if (bit != 0) rc.code -= rc.range;
            rcNorm(rc, r);
            v = (v << 1) ^ bit;
        }
        return v;
    }

    static int rcTree(Rc rc, In r, int bits, short[] probs, int off) {
        int t = 1;
        for (int i = 0; i < bits; i++) t = (t << 1) ^ rcBit(rc, r, probs, off + t);
        return t - (1 << bits);
    }

    static int rcRtree(Rc rc, In r, int bits, short[] probs, int off) {
        int v = 0, t = 1;
        for (int i = 0; i < bits; i++) {
            int b = rcBit(rc, r, probs, off + t);
            t = (t << 1) ^ b;
            v ^= b << i;
        }
        return v;
    }

    // ------------------------------------------------------------ LZMA

    static final class Len {
        final short[] p = new short[2 + 16 * 8 + 16 * 8 + 256];
        static final int CHOICE = 0, CHOICE2 = 1, LOW = 2, MID = 2 + 128, HIGH = 2 + 256;
    }

    static final class Lzma {
        int lc, lp, pb;
        final short[] lit = new short[0x300 << 4];
        final short[] posSlot = new short[4 * 64];
        final short[] align = new short[16];
        final short[] posDec = new short[115];
        final short[] isMatch = new short[192], isRep = new short[12], g0 = new short[12], g1 = new short[12], g2 = new short[12],
                rep0long = new short[192];
        int state;
        final long[] rep = new long[4];
        final Len len = new Len(), rlen = new Len();
        final Codec.Buf out;
        int dict;

        Lzma(Codec.Buf out) { this.out = out; }

        void reset(int lc, int lp, int pb) {
            this.lc = lc;
            this.lp = lp;
            this.pb = pb;
            Arrays.fill(lit, 0, 0x300 << (lc + lp), (short) 0x400);
            for (short[] a : new short[][] {posSlot, align, posDec, isMatch, isRep, g0, g1, g2, rep0long, len.p, rlen.p})
                Arrays.fill(a, (short) 0x400);
            state = 0;
            Arrays.fill(rep, 0);
        }

        int winLen() { return out.n - dict; }

        void append(long len, long dist) {
            int have = winLen();
            if (Long.compareUnsigned(dist, have) > 0) throw FAIL;
            if (len > Integer.MAX_VALUE - out.n - 16) throw FAIL;
            out.ensure((int) len);
            byte[] p = out.a;
            int at = out.n;
            int d = (int) dist;
            for (int i = 0; i < len; i++) p[at + i] = p[at + i - d];
            out.n += (int) len;
        }
    }

    static int lenDecode(Len l, Rc rc, In r, int ps) {
        if (rcBit(rc, r, l.p, Len.CHOICE) == 0) return rcTree(rc, r, 3, l.p, Len.LOW + ps * 8);
        if (rcBit(rc, r, l.p, Len.CHOICE2) == 0) return rcTree(rc, r, 3, l.p, Len.MID + ps * 8) + 8;
        return rcTree(rc, r, 8, l.p, Len.HIGH) + 16;
    }

    static int literal(Lzma d, Rc rc, In r) {
        int wl = d.winLen();
        int prev = wl != 0 ? d.out.a[d.out.n - 1] & 0xff : 0;
        int ls = ((wl & ((1 << d.lp) - 1)) << d.lc) + (prev >>> (8 - d.lc));
        int base = ls * 0x300;
        int res = 1;
        if (d.state >= 7) {
            long dist = d.rep[0] + 1;
            if (Long.compareUnsigned(dist, wl) > 0) throw FAIL;
            int mb = d.out.a[d.out.n - (int) dist] & 0xff;
            while (res < 0x100) {
                int mbit = (mb >>> 7) & 1;
                mb <<= 1;
                int b = rcBit(rc, r, d.lit, base + ((1 + mbit) << 8) + res);
                res = (res << 1) ^ b;
                if (mbit != b) break;
            }
        }
        while (res < 0x100) res = (res << 1) ^ rcBit(rc, r, d.lit, base + res);
        return res - 0x100;
    }

    static long distance(Lzma d, Rc rc, In r, int len) {
        int lst = Math.min(len, 3);
        int slot = rcTree(rc, r, 6, d.posSlot, lst * 64);
        if (slot < 4) return slot;
        int ndb = (slot >>> 1) - 1;
        long res = (long) (2 ^ (slot & 1)) << ndb;
        if (slot < 14) {
            res += rcRtree(rc, r, ndb, d.posDec, (int) (res - slot)) & 0xffffffffL;
        } else {
            res += (rcDirect(rc, r, ndb - 4) & 0xffffffffL) << 4;
            res += rcRtree(rc, r, 4, d.align, 0) & 0xffffffffL;
        }
        return res;
    }

    /** 0 = more, 1 = end marker. */
    static int step(Lzma d, Rc rc, In r) {
        int ps = d.winLen() & ((1 << d.pb) - 1);
        if (rcBit(rc, r, d.isMatch, (d.state << 4) + ps) == 0) {
            int lit = literal(d, rc, r);
            d.out.byte_(lit);
            d.state = d.state < 4 ? 0 : d.state < 10 ? d.state - 3 : d.state - 6;
            return 0;
        }
        int len;
        if (rcBit(rc, r, d.isRep, d.state) != 0) {
            if (rcBit(rc, r, d.g0, d.state) == 0) {
                if (rcBit(rc, r, d.rep0long, (d.state << 4) + ps) == 0) {
                    d.state = d.state < 7 ? 9 : 11;
                    d.append(1, d.rep[0] + 1);
                    return 0;
                }
            } else {
                int idx;
                if (rcBit(rc, r, d.g1, d.state) == 0) idx = 1;
                else idx = rcBit(rc, r, d.g2, d.state) != 0 ? 3 : 2;
                long dist = d.rep[idx];
                for (int i = idx; i > 0; i--) d.rep[i] = d.rep[i - 1];
                d.rep[0] = dist;
            }
            len = lenDecode(d.rlen, rc, r, ps);
            d.state = d.state < 7 ? 8 : 11;
        } else {
            d.rep[3] = d.rep[2];
            d.rep[2] = d.rep[1];
            d.rep[1] = d.rep[0];
            len = lenDecode(d.len, rc, r, ps);
            d.state = d.state < 7 ? 7 : 10;
            long r0 = distance(d, rc, r, len);
            d.rep[0] = r0;
            if (r0 == 0xFFFFFFFFL) {
                if (rc.code == 0) return 1;
                throw FAIL;
            }
        }
        d.append(len + 2, d.rep[0] + 1);
        return 0;
    }

    // ------------------------------------------------------------ LZMA2

    static void chunk(Lzma d, In r, int status) {
        if ((status & 0x80) == 0) throw FAIL;
        int reset = (status >>> 5) & 3;
        int lo = r.be16();
        long unpacked = (((long) (status & 0x1F) << 16) | lo) + 1;
        int packed = r.be16() + 1;
        if (reset == 3) d.dict = d.out.n;
        if (reset >= 1) {
            int lc = d.lc, lp = d.lp, pb = d.pb;
            if (reset >= 2) {
                int p = r.take();
                if (p >= 225) throw FAIL;
                lc = p % 9;
                p /= 9;
                lp = p % 5;
                pb = p / 5;
                if (lc + lp > 4) throw FAIL;
            }
            d.reset(lc, lp, pb);
        }
        long expect = d.winLen() + unpacked;
        int start = r.pos;
        Rc rc = new Rc();
        rcInit(rc, r);
        while (d.winLen() < expect) {
            if (step(d, rc, r) == 1) break;
        }
        if (d.winLen() != expect) throw FAIL;
        if (r.pos - start != packed) throw FAIL;
        if (rc.code != 0) throw FAIL;
    }

    static int block(Lzma d, In r) {
        int start = r.pos;
        d.dict = d.out.n;
        d.reset(0, 0, 0);
        while (true) {
            int st = r.take();
            if (st == 0) break;
            if (st == 1 || st == 2) {
                int n = r.be16();
                if (st == 1) d.dict = d.out.n;
                if (r.n - r.pos < n + 1) throw FAIL;
                d.out.bytes(r.p, r.pos, n + 1);
                r.pos += n + 1;
            } else {
                chunk(d, r, st);
            }
        }
        return r.pos - start;
    }

    // ------------------------------------------------------------ checks

    private static final long[] CRC64 = new long[256];

    static {
        for (int i = 0; i < 256; i++) {
            long c = i;
            for (int k = 0; k < 8; k++) c = (c & 1) != 0 ? 0xC96C5795D7870F42L ^ (c >>> 1) : c >>> 1;
            CRC64[i] = c;
        }
    }

    static long crc64(byte[] p, int off, int n) {
        long c = ~0L;
        for (int i = off; i < off + n; i++) c = CRC64[(int) ((c ^ p[i]) & 0xFF)] ^ (c >>> 8);
        return ~c;
    }

    static long crc32(byte[] p, int off, int n) { return Store.crc32(p, off, n); }

    static long le32u(byte[] p, int at) { return Codec.le32(p, at) & 0xffffffffL; }

    static long readBlock(Lzma d, In r, int check, int checkLen, long[] uncompressed) {
        int hsize = ((r.p[r.pos] & 0xff) + 1) * 4;
        if (r.n - r.pos < hsize) throw FAIL;
        int hdr = r.pos;
        r.pos += hsize;
        if (crc32(r.p, hdr, hsize - 4) != le32u(r.p, hdr + hsize - 4)) throw FAIL;
        In hr = new In(r.p, hdr + hsize - 4, hdr + 1);
        int flags = hr.take();
        if ((flags & 0x3C) != 0) throw FAIL;
        if ((flags & 0x03) != 0) throw FAIL;
        long packed = 0, unpacked = 0;
        boolean hasPacked = (flags & 0x40) != 0, hasUnpacked = (flags & 0x80) != 0;
        if (hasPacked) packed = hr.leb();
        if (hasUnpacked) unpacked = hr.leb();
        if (hr.leb() != 0x21) throw FAIL;
        if (hr.leb() != 1) throw FAIL;
        hr.take();
        for (int i = hr.pos; i < hr.n; i++) if (r.p[i] != 0) throw FAIL;
        int before = d.out.n;
        int got = block(d, r);
        int dlen = d.out.n - before;
        if (hasPacked && packed != got) throw FAIL;
        if (hasUnpacked && unpacked != dlen) throw FAIL;
        int pad = (int) ((4 - ((long) hsize + got) % 4) % 4);
        if (r.n - r.pos < pad) throw FAIL;
        for (int i = 0; i < pad; i++) if (r.p[r.pos + i] != 0) throw FAIL;
        r.pos += pad;
        if (r.n - r.pos < checkLen) throw FAIL;
        int want = r.pos;
        r.pos += checkLen;
        boolean ok = true;
        if (check == 0x01) ok = crc32(d.out.a, before, dlen) == le32u(r.p, want);
        else if (check == 0x04) ok = crc64(d.out.a, before, dlen) == Codec.le64(r.p, want);
        else if (check == 0x0A) {
            try {
                MessageDigest md = MessageDigest.getInstance("SHA-256");
                md.update(d.out.a, before, dlen);
                ok = Arrays.equals(md.digest(), Arrays.copyOfRange(r.p, want, want + 32));
            } catch (java.security.NoSuchAlgorithmException e) {
                throw FAIL;
            }
        }
        if (!ok) throw FAIL;
        uncompressed[0] = dlen;
        return (long) hsize + got + checkLen;
    }

    static void finish(In r, long[] recs, int blocks) {
        int istart = r.pos;
        r.pos++;
        if (r.leb() != blocks) throw FAIL;
        for (int i = 0; i < blocks; i++) {
            if (r.leb() != recs[2 * i]) throw FAIL;
            if (r.leb() != recs[2 * i + 1]) throw FAIL;
        }
        int pad = (4 - (r.pos - istart) % 4) % 4;
        if (r.n - r.pos < pad) throw FAIL;
        for (int i = 0; i < pad; i++) if (r.p[r.pos + i] != 0) throw FAIL;
        r.pos += pad;
        int indexSize = r.pos - istart;
        if (r.n - r.pos < 4 || crc32(r.p, istart, indexSize) != le32u(r.p, r.pos)) throw FAIL;
        r.pos += 4;
        if (r.n - r.pos < 12) throw FAIL;
        int foot = r.pos;
        r.pos += 12;
        if (crc32(r.p, foot + 4, 6) != le32u(r.p, foot)) throw FAIL;
        if ((le32u(r.p, foot + 4) + 1) * 4 != (long) indexSize + 4) throw FAIL;
        if (r.p[foot + 8] != r.p[6] || r.p[foot + 9] != r.p[7] || r.p[foot + 10] != 'Y' || r.p[foot + 11] != 'Z') throw FAIL;
    }

    static void body(byte[] in, Codec.Buf out) {
        if (in[6] != 0 || (in[7] & 0xF0) != 0) throw FAIL;
        int check = in[7];
        int checkLen = check == 0x00 ? 0 : check == 0x01 ? 4 : check == 0x04 ? 8 : check == 0x0A ? 32 : -1;
        if (checkLen < 0) throw FAIL;
        In r = new In(in, in.length, 12);
        Lzma d = new Lzma(out);
        long[] recs = new long[16];
        int blocks = 0;
        long[] unc = new long[1];
        while (true) {
            if (r.pos >= r.n) throw FAIL;
            if (r.p[r.pos] == 0) break;
            long unpadded = readBlock(d, r, check, checkLen, unc);
            if (2 * blocks + 2 > recs.length) recs = Arrays.copyOf(recs, recs.length * 2);
            recs[2 * blocks] = unpadded;
            recs[2 * blocks + 1] = unc[0];
            blocks++;
        }
        finish(r, recs, blocks);
    }

    /** The first xz stream of blob, decompressed (as a byte array). */
    public static byte[] decode(byte[] in) {
        if (in.length < 6) throw new VErr("EndOfStream");
        byte[] magic = {(byte) 0xFD, '7', 'z', 'X', 'Z', 0};
        for (int i = 0; i < 6; i++) if (in[i] != magic[i]) throw new VErr("NotXzStream");
        if (in.length < 12) throw new VErr("EndOfStream");
        if (crc32(in, 6, 2) != le32u(in, 8)) throw new VErr("WrongChecksum");
        Codec.Buf out = new Codec.Buf(Math.max(1024, in.length * 4));
        try {
            body(in, out);
        } catch (Fail | VErr | ArrayIndexOutOfBoundsException e) {
            throw new VErr("ReadFailed");
        }
        return out.toArray();
    }
}
