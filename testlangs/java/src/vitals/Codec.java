package vitals;

import java.util.Arrays;

/** Column codec (codec.zig): presence runs, mode byte, Simple-8b payload. */
public final class Codec {
    private Codec() {}

    public static final long MISSING = Long.MIN_VALUE;
    public static final int EMPTY = 0, CONSTANT = 1, FRAME = 2, DELTA = 3, DOD = 4;

    public static long zigzag(long v) {
        return (v << 1) ^ (v >> 63);
    }

    public static long unzigzag(long u) {
        return (u >>> 1) ^ -(u & 1);
    }

    /** Growable byte buffer (Zig's codec.Buf). */
    public static final class Buf {
        public byte[] a;
        public int n;

        public Buf() { a = new byte[64]; }
        public Buf(int cap) { a = new byte[Math.max(cap, 16)]; }

        public int len() { return n; }
        public void clear() { n = 0; }
        public byte[] toArray() { return Arrays.copyOf(a, n); }

        public void ensure(int extra) {
            long need = (long) n + extra;
            if (need > a.length) {
                if (need > Integer.MAX_VALUE - 16) throw new VErr("OutOfMemory");
                long cap = Math.max(need, (long) a.length * 2);
                a = Arrays.copyOf(a, (int) Math.min(cap, Integer.MAX_VALUE - 16));
            }
        }

        public void setLen(int len) {
            ensure(len - n);
            n = len;
        }

        public void byte_(int v) {
            ensure(1);
            a[n++] = (byte) v;
        }

        public void bytes(byte[] b) { bytes(b, 0, b.length); }

        public void bytes(byte[] b, int off, int len) {
            ensure(len);
            System.arraycopy(b, off, a, n, len);
            n += len;
        }

        /** Append a byte string. */
        public void str8(String s) {
            int len = s.length();
            ensure(len);
            s.getBytes(0, len, a, n);
            n += len;
        }

        public void varint(long v) {
            while (Long.compareUnsigned(v, 0x80) >= 0) {
                byte_((int) (v & 0x7f) | 0x80);
                v >>>= 7;
            }
            byte_((int) v);
        }

        public void svarint(long v) { varint(zigzag(v)); }

        public void u16(int v) {
            ensure(2);
            a[n++] = (byte) v;
            a[n++] = (byte) (v >>> 8);
        }

        public void u32(long v) {
            ensure(4);
            a[n++] = (byte) v;
            a[n++] = (byte) (v >>> 8);
            a[n++] = (byte) (v >>> 16);
            a[n++] = (byte) (v >>> 24);
        }

        public void i32(int v) { u32(v); }

        public void u64(long v) {
            ensure(8);
            for (int i = 0; i < 8; i++) a[n++] = (byte) (v >>> (8 * i));
        }

        public void i64(long v) { u64(v); }

        /** Length-prefixed (varint) string. */
        public void str(String s) {
            varint(s.length());
            str8(s);
        }

        public void putU32At(int at, long v) {
            a[at] = (byte) v;
            a[at + 1] = (byte) (v >>> 8);
            a[at + 2] = (byte) (v >>> 16);
            a[at + 3] = (byte) (v >>> 24);
        }

        /** Remove the first k bytes. */
        public void dropFront(int k) {
            System.arraycopy(a, k, a, 0, n - k);
            n -= k;
        }

        public String string() { return Sys.str(a, 0, n); }
    }

    /** Bounds-checked reader over a byte slice. */
    public static final class Reader {
        public final byte[] d;
        public int pos;
        public final int end;

        public Reader(byte[] d) { this(d, 0, d.length); }

        public Reader(byte[] d, int off, int len) {
            this.d = d;
            this.pos = off;
            this.end = off + len;
        }

        public int rest() { return end - pos; }

        public int byte_() {
            if (pos >= end) throw new VErr("Corrupt");
            return d[pos++] & 0xff;
        }

        /** Skip n bytes, returning their offset. */
        public int take(long n) {
            if (n < 0 || n > rest()) throw new VErr("Corrupt");
            int at = pos;
            pos += (int) n;
            return at;
        }

        public String takeStr(long n) {
            int at = take(n);
            return Sys.str(d, at, (int) n);
        }

        public long varint() {
            long v = 0;
            int shift = 0;
            while (true) {
                int b = byte_();
                if (shift == 63 && b > 1) throw new VErr("Corrupt");
                v |= (long) (b & 0x7f) << shift;
                if ((b & 0x80) == 0) return v;
                shift += 7;
                if (shift > 63) throw new VErr("Corrupt");
            }
        }

        public long svarint() { return unzigzag(varint()); }

        public int u8() { return byte_(); }

        public int u16() {
            int at = take(2);
            return (d[at] & 0xff) | (d[at + 1] & 0xff) << 8;
        }

        public long u32() {
            int at = take(4);
            return le32(d, at) & 0xffffffffL;
        }

        public int i32() {
            int at = take(4);
            return le32(d, at);
        }

        public long i64() {
            int at = take(8);
            return le64(d, at);
        }

        public long u64() { return i64(); }

        /** varint-length-prefixed string. */
        public String str() {
            long n = varint();
            if (Long.compareUnsigned(n, rest()) > 0) throw new VErr("Corrupt");
            return takeStr(n);
        }
    }

    public static int le32(byte[] d, int at) {
        return (d[at] & 0xff) | (d[at + 1] & 0xff) << 8 | (d[at + 2] & 0xff) << 16 | (d[at + 3] & 0xff) << 24;
    }

    public static long le64(byte[] d, int at) {
        return (le32(d, at) & 0xffffffffL) | ((long) le32(d, at + 4)) << 32;
    }

    // ---------------------------------------------------------------- Simple-8b

    private static final int[] SEL_COUNT = {240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1};
    private static final int[] SEL_BITS = {0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60};
    public static final long MAX_SIMPLE8B = (1L << 60) - 1;

    private static int bitsNeeded(long v) {
        return v == 0 ? 0 : 64 - Long.numberOfLeadingZeros(v);
    }

    /** Append Simple-8b words for vals[0..len); returns the word count. */
    public static int simple8bEncode(Buf out, long[] vals, int len) {
        int i = 0, words = 0;
        while (i < len) {
            int remaining = len - i;
            int sel = 0;
            for (; sel < 16; sel++) {
                int n = Math.min(SEL_COUNT[sel], remaining);
                if (sel < 2 && remaining < SEL_COUNT[sel]) continue;
                int bits = SEL_BITS[sel];
                boolean ok = true;
                for (int k = i; k < i + n; k++) {
                    if (bitsNeeded(vals[k]) > bits) {
                        ok = false;
                        break;
                    }
                }
                if (ok) break;
            }
            if (sel >= 16) throw new IllegalStateException("simple8b");
            int n = Math.min(SEL_COUNT[sel], remaining);
            long word = (long) sel << 60;
            if (sel >= 2) {
                int bits = SEL_BITS[sel];
                for (int k = 0; k < n; k++) word |= vals[i + k] << (bits * k);
            }
            out.u64(word);
            words++;
            i += n;
        }
        return words;
    }

    /** Decode exactly outLen values into out[off..off+outLen) from nwords words. */
    public static void simple8bDecode(Reader r, long nwords, long[] out, int off, int outLen) {
        int i = 0;
        for (long w = 0; w < nwords; w++) {
            long word = r.i64();
            int sel = (int) (word >>> 60);
            int n = SEL_COUNT[sel];
            int bits = SEL_BITS[sel];
            int take = Math.min(n, outLen - i);
            if (take == 0) throw new VErr("Corrupt");
            if (sel < 2) {
                if (n > outLen - i) throw new VErr("Corrupt");
                Arrays.fill(out, off + i, off + i + n, 0);
            } else {
                long mask = (1L << bits) - 1;
                for (int k = 0; k < take; k++) out[off + i + k] = (word >>> (bits * k)) & mask;
            }
            i += take;
        }
        if (i != outLen) throw new VErr("Corrupt");
    }

    // ---------------------------------------------------------------- columns

    /** Scratch reused across columns. */
    public static final class Scratch {
        long[] vals = new long[64];
        long[] u = new long[64];
        final Buf[] tmp = {new Buf(), new Buf(), new Buf(), new Buf()};
    }

    private static final class Overflow extends RuntimeException {
        Overflow() { super(null, null, false, false); }
    }

    private static final Overflow OVERFLOW = new Overflow();

    private static void encodeMode(Scratch s, Buf out, int mode, long[] vals, int len) {
        if (s.u.length < len) s.u = new long[Math.max(len, s.u.length * 2)];
        long[] u = s.u;
        int nu = 0;
        switch (mode) {
            case CONSTANT -> out.svarint(vals[0]);
            case FRAME -> {
                long lo = vals[0];
                for (int i = 0; i < len; i++) lo = Math.min(lo, vals[i]);
                out.svarint(lo);
                for (int i = 0; i < len; i++) u[nu++] = vals[i] - lo;
            }
            case DELTA -> {
                out.svarint(vals[0]);
                long prev = vals[0];
                for (int i = 1; i < len; i++) {
                    u[nu++] = zigzag(vals[i] - prev);
                    prev = vals[i];
                }
            }
            case DOD -> {
                out.svarint(vals[0]);
                if (len >= 2) {
                    long pd = vals[1] - vals[0];
                    out.svarint(pd);
                    long prev = vals[1];
                    for (int i = 2; i < len; i++) {
                        long d = vals[i] - prev;
                        u[nu++] = zigzag(d - pd);
                        pd = d;
                        prev = vals[i];
                    }
                }
            }
            default -> { }
        }
        if (mode == EMPTY || mode == CONSTANT) return;
        for (int i = 0; i < nu; i++) if (Long.compareUnsigned(u[i], MAX_SIMPLE8B) > 0) throw OVERFLOW;
        Buf words = s.tmp[3];
        words.clear();
        int n = simple8bEncode(words, u, nu);
        out.varint(n);
        out.bytes(words.a, 0, words.n);
    }

    /** Encode one column (MISSING = absent) of slots[off..off+len). */
    public static void encodeColumn(Scratch s, Buf out, long[] slots, int off, int len) {
        if (s.vals.length < len) s.vals = new long[Math.max(len, s.vals.length * 2)];
        int nv = 0;
        int nruns = 0;
        boolean present = true;
        long run = 0;
        Buf tmp = s.tmp[0];
        tmp.clear();
        for (int i = 0; i < len; i++) {
            long v = slots[off + i];
            boolean p = v != MISSING;
            if (p != present) {
                tmp.varint(run);
                nruns++;
                run = 0;
                present = p;
            }
            run++;
            if (p) s.vals[nv++] = v;
        }
        tmp.varint(run);
        nruns++;
        out.varint(nruns);
        out.bytes(tmp.a, 0, tmp.n);
        long[] vals = s.vals;
        if (nv == 0) {
            out.byte_(EMPTY);
            return;
        }
        boolean allSame = true;
        for (int i = 0; i < nv; i++) if (vals[i] != vals[0]) { allSame = false; break; }
        if (allSame) {
            out.byte_(CONSTANT);
            out.svarint(vals[0]);
            return;
        }
        int best = -1;
        int bestLen = Integer.MAX_VALUE;
        for (int m : new int[] {FRAME, DELTA, DOD}) {
            Buf cand = s.tmp[1];
            cand.clear();
            try {
                encodeMode(s, cand, m, vals, nv);
            } catch (Overflow e) {
                continue;
            }
            if (cand.n < bestLen) {
                bestLen = cand.n;
                best = m;
                Buf t = s.tmp[1];
                s.tmp[1] = s.tmp[2];
                s.tmp[2] = t;
            }
        }
        if (best < 0) throw new VErr("Overflow");
        out.byte_(best);
        out.bytes(s.tmp[2].a, 0, s.tmp[2].n);
    }

    public static void encodeColumn(Scratch s, Buf out, long[] slots) {
        encodeColumn(s, out, slots, 0, slots.length);
    }

    private static void readWords(Reader r, long[] out, int off, int len) {
        long nw = r.varint();
        if (Long.compareUnsigned(nw, r.rest() / 8) > 0) throw new VErr("Corrupt");
        simple8bDecode(r, nw, out, off, len);
    }

    /** Scratch for decoding (reused). */
    public static final class DecodeScratch {
        long[] u = new long[64];
    }

    /** Decode a column into out[off..off+len). */
    public static void decodeColumn(Reader r, long[] out, int off, int len, DecodeScratch ds) {
        long nruns = r.varint();
        if (nruns == 0 || Long.compareUnsigned(nruns, (long) len + 1) > 0) throw new VErr("Corrupt");
        int pos = 0;
        boolean present = true;
        int npresent = 0;
        for (long k = 0; k < nruns; k++) {
            long run = r.varint();
            if (Long.compareUnsigned(run, len - pos) > 0) throw new VErr("Corrupt");
            int n = (int) run;
            Arrays.fill(out, off + pos, off + pos + n, present ? 0 : MISSING);
            if (present) npresent += n;
            pos += n;
            present = !present;
        }
        if (pos != len) throw new VErr("Corrupt");
        int mode = r.byte_();
        if (mode > DOD) throw new VErr("Corrupt");
        if (mode == EMPTY) {
            if (npresent != 0) throw new VErr("Corrupt");
            return;
        }
        if (npresent == 0) throw new VErr("Corrupt");
        if (ds.u.length < npresent) ds.u = new long[Math.max(npresent, ds.u.length * 2)];
        long[] vals = ds.u;
        switch (mode) {
            case CONSTANT -> {
                long c = r.svarint();
                Arrays.fill(vals, 0, npresent, c);
            }
            case FRAME -> {
                long lo = r.svarint();
                readWords(r, vals, 0, npresent);
                for (int i = 0; i < npresent; i++) vals[i] = lo + vals[i];
            }
            case DELTA -> {
                long prev = r.svarint();
                readWords(r, vals, 1, npresent - 1);
                vals[0] = prev;
                for (int i = 1; i < npresent; i++) {
                    prev += unzigzag(vals[i]);
                    vals[i] = prev;
                }
            }
            default -> { // DOD
                long prev = r.svarint();
                vals[0] = prev;
                if (npresent >= 2) {
                    long d = r.svarint();
                    prev += d;
                    vals[1] = prev;
                    readWords(r, vals, 2, npresent - 2);
                    for (int i = 2; i < npresent; i++) {
                        d += unzigzag(vals[i]);
                        prev += d;
                        vals[i] = prev;
                    }
                } else {
                    readWords(r, vals, 0, 0);
                }
            }
        }
        int j = 0;
        for (int i = off; i < off + len; i++) {
            if (out[i] != MISSING) out[i] = vals[j++];
        }
    }

    public static void decodeColumn(Reader r, long[] out, DecodeScratch ds) {
        decodeColumn(r, out, 0, out.length, ds);
    }
}
