package vitals;

import java.math.BigInteger;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.zip.CRC32;

/** Chunk files, rollup tiers, retention and range queries (store.zig). */
public final class Store {
    private Store() {}

    public static final String MAGIC = "VTLC";
    public static final int VERSION = 1;
    public static final int KIND_RAW = 0, KIND_ROLLUP = 1;
    public static final int COL_N = 0, COL_MIN = 1, COL_AVG = 2, COL_MAX = 3;
    public static final int HEADER_LEN = 28;
    static final long MISSING = Codec.MISSING;

    public static final class Tier {
        public final String name;
        public long interval; // u32 seconds per slot
        public final long chunkSecs; // u32
        public long retention; // seconds

        public Tier(String name, long interval, long chunkSecs, long retention) {
            this.name = name;
            this.interval = interval;
            this.chunkSecs = chunkSecs;
            this.retention = retention;
        }

        public int slots() { return (int) (chunkSecs / interval); }

        public long chunkStart(long ts) { return ts - Math.floorMod(ts, chunkSecs); }

        public Tier copy() { return new Tier(name, interval, chunkSecs, retention); }
    }

    public static final class Tiers {
        public Tier raw = new Tier("raw", 1, 3600, 30L * 86400);
        public Tier m1 = new Tier("1m", 60, 86400, 2L * 365 * 86400);
        public Tier m15 = new Tier("15m", 900, 7L * 86400, 10L * 365 * 86400);

        public Tier[] rollups() { return new Tier[] {m1, m15}; }
        public Tier[] all() { return new Tier[] {raw, m1, m15}; }
    }

    public static long crc32(byte[] d, int off, int len) {
        CRC32 c = new CRC32();
        c.update(d, off, len);
        return c.getValue();
    }

    // ---------------------------------------------------------------- writer

    public static final class ChunkWriter {
        final Codec.Buf out = new Codec.Buf(4096);
        final Codec.Buf body = new Codec.Buf(1024);
        final Codec.Scratch scratch;
        int nseries = 0;
        final int ncols;

        public ChunkWriter(Codec.Scratch scratch, int kind, long start, long interval, long slots) {
            this.scratch = scratch;
            this.ncols = kind == KIND_RAW ? 1 : 4;
            out.str8(MAGIC);
            out.u16(VERSION);
            out.byte_(kind);
            out.byte_(0);
            out.i64(start);
            out.u32(interval);
            out.u32(slots);
            out.u32(0);
        }

        public void addSeries(String name, long scale, long[][] cols) {
            body.clear();
            for (long[] col : cols) Codec.encodeColumn(scratch, body, col);
            out.str(name);
            out.varint(scale);
            out.byte_(ncols);
            out.varint(body.n);
            out.bytes(body.a, 0, body.n);
            nseries++;
        }

        /** Patch the series count and append the CRC; returns the buffer (length out.n). */
        public Codec.Buf finish() {
            out.putU32At(24, nseries);
            long crc = crc32(out.a, 0, out.n);
            out.u32(crc);
            return out;
        }
    }

    // ---------------------------------------------------------------- reader

    public record Entry(String name, long scale, int ncols, byte[] data, int off, int len) {}

    public static final class ChunkReader {
        public final byte[] data;
        public final int kind;
        public final long start;
        public final long interval; // u32
        public final long slots; // u32
        public final long nseries; // u32
        final Codec.Reader r;
        long seen = 0;

        private ChunkReader(byte[] data, int kind, long start, long interval, long slots, long nseries, Codec.Reader r) {
            this.data = data;
            this.kind = kind;
            this.start = start;
            this.interval = interval;
            this.slots = slots;
            this.nseries = nseries;
            this.r = r;
        }

        public static ChunkReader open(byte[] data) {
            if (data.length < HEADER_LEN + 4) throw new VErr("Corrupt");
            if (!Sys.str(data, 0, 4).equals(MAGIC)) throw new VErr("Corrupt");
            int blen = data.length - 4;
            long crc = Codec.le32(data, blen) & 0xffffffffL;
            if (crc32(data, 0, blen) != crc) throw new VErr("Corrupt");
            Codec.Reader r = new Codec.Reader(data, 0, blen);
            r.take(4);
            if (r.u16() != VERSION) throw new VErr("Corrupt");
            int kind = r.byte_();
            if (kind > 1) throw new VErr("Corrupt");
            r.byte_();
            long start = r.i64();
            long interval = r.u32();
            long slots = r.u32();
            long nseries = r.u32();
            if (interval == 0 || slots == 0 || slots > 1 << 20) throw new VErr("Corrupt");
            return new ChunkReader(data, kind, start, interval, slots, nseries, r);
        }

        /** Next entry or null; throws Corrupt. */
        public Entry next() {
            if (seen >= nseries) return null;
            String name = r.str();
            long scale = r.varint();
            int ncols = r.byte_();
            long blen = r.varint();
            if (Long.compareUnsigned(blen, r.rest()) > 0) throw new VErr("Corrupt");
            int at = r.take(blen);
            seen++;
            if (ncols != (kind == KIND_RAW ? 1 : 4)) throw new VErr("Corrupt");
            long sc = Long.compareUnsigned(scale, 0xffffffffL) > 0 ? 0xffffffffL : scale;
            return new Entry(name, sc, ncols, data, at, (int) blen);
        }

        /** next() with errors read as the end (Zig's `next() catch null`). */
        public Entry nextOrNull() {
            try {
                return next();
            } catch (VErr e) {
                return null;
            }
        }

        public long end() { return start + slots * interval; }
    }

    /** Decode all columns of an entry into outs (each of slot length). */
    public static void decodeEntry(Entry e, long[][] outs, int slots, Codec.DecodeScratch ds) {
        Codec.Reader r = new Codec.Reader(e.data(), e.off(), e.len());
        for (int k = 0; k < e.ncols(); k++) Codec.decodeColumn(r, outs[k], 0, slots, ds);
    }

    // ---------------------------------------------------------------- paths

    public static String tierDir(String root, String tier) { return root + "/" + tier; }

    public static String chunkName(long start) { return start + ".vch"; }

    public static Long parseChunkName(String name) {
        if (!name.endsWith(".vch")) return null;
        return Sys.parseI64(name.substring(0, name.length() - 4));
    }

    public static long[] listChunks(String dir) {
        List<String> names = Sys.listDir(dir);
        if (names == null) return new long[0];
        long[] out = new long[names.size()];
        int n = 0;
        for (String nm : names) {
            Long s = parseChunkName(nm);
            if (s != null) out[n++] = s;
        }
        out = Arrays.copyOf(out, n);
        Arrays.sort(out);
        return out;
    }

    public static byte[] readChunk(String dir, long start) {
        String p = dir + "/" + start + ".vch";
        if (p.length() >= 1023) throw new VErr("NameTooLong");
        return Sys.readFile(p, 256L << 20);
    }

    // ---------------------------------------------------------------- batch

    /** Deferred durable writes for import (see store.zig Batch). */
    public static final class Batch {
        final String root;
        final List<String[]> pending = new ArrayList<>(); // {dir, name}
        public static final int LIMIT = 256;

        public Batch(String root) { this.root = root; }

        public int size() { return pending.size(); }

        public void deinit() {
            for (String[] p : pending) {
                String t = p[0] + "/.tmp-" + p[1];
                if (t.length() < 1023) Sys.unlink(t);
            }
            pending.clear();
        }

        boolean find(String dir, String name) {
            for (String[] p : pending) if (p[0].equals(dir) && p[1].equals(name)) return true;
            return false;
        }

        public String path(String dir, String name) {
            String s = find(dir, name) ? dir + "/.tmp-" + name : dir + "/" + name;
            if (s.length() >= 1023) throw new VErr("NameTooLong");
            return s;
        }

        public void write(String dir, String name, Codec.Buf data) {
            String tmp = dir + "/.tmp-" + name;
            if (tmp.length() >= 1023) throw new VErr("NameTooLong");
            if (!find(dir, name)) pending.add(new String[] {dir, name});
            Sys.writeFile(tmp, data.a, 0, data.n);
        }

        public void flush() {
            if (pending.isEmpty()) return;
            String rawDir = tierDir(root, "raw");
            for (String[] p : pending) Sys.fsyncPath(p[0] + "/.tmp-" + p[1]);
            Sys.fsyncDir(root);
            for (boolean raw : new boolean[] {false, true}) {
                for (String[] p : pending) {
                    if (p[0].equals(rawDir) != raw) continue;
                    Sys.rename(p[0] + "/.tmp-" + p[1], p[0] + "/" + p[1]);
                }
                for (int i = 0; i < pending.size(); i++) {
                    String[] p = pending.get(i);
                    if (p[0].equals(rawDir) != raw) continue;
                    boolean seen = false;
                    for (int k = 0; k < i; k++) seen = seen || pending.get(k)[0].equals(p[0]);
                    if (!seen) Sys.fsyncDir(p[0]);
                }
            }
            pending.clear();
        }
    }

    static void writeChunk(Batch batch, String dir, String name, Codec.Buf data) {
        if (batch != null) batch.write(dir, name, data);
        else Sys.writeAtomic(dir, name, data.a, data.n);
    }

    static byte[] readChunkIn(Batch batch, String dir, long start) {
        if (batch == null) return readChunk(dir, start);
        return Sys.readFile(batch.path(dir, chunkName(start)), 256L << 20);
    }

    // ---------------------------------------------------------------- rollups

    public record RawSeries(String name, long scale, long[] vals) {}

    private static ChunkReader openOld(String dir, long cstart, Batch batch, int slots, Tier tier) {
        byte[] d;
        try {
            d = readChunkIn(batch, dir, cstart);
        } catch (VErr e) {
            return null;
        }
        ChunkReader o;
        try {
            o = ChunkReader.open(d);
        } catch (VErr e) {
            preserveCorrupt(dir, cstart);
            return null;
        }
        if (o.slots != slots || o.interval != tier.interval || o.start != cstart || o.kind != KIND_ROLLUP) {
            preserveCorrupt(dir, cstart);
            return null;
        }
        return o;
    }

    /** Merge buckets from a raw window into the tier's rollup chunk. */
    public static void rollupInto(Codec.Scratch scratch, String root, Tier tier, long rawStart, long rawInterval, List<RawSeries> raw, Batch batch) {
        String dir = tierDir(root, tier.name);
        Sys.mkdirp(dir);
        long cstart = tier.chunkStart(rawStart);
        int slots = tier.slots();
        ChunkReader old = openOld(dir, cstart, batch, slots, tier);
        ChunkWriter w = new ChunkWriter(scratch, KIND_ROLLUP, cstart, tier.interval, slots);
        long[][] cols = new long[4][slots];
        Codec.DecodeScratch ds = new Codec.DecodeScratch();
        boolean[] used = new boolean[raw.size()];
        if (old != null) {
            Entry e;
            while ((e = old.nextOrNull()) != null) {
                try {
                    decodeEntry(e, cols, slots, ds);
                } catch (VErr x) {
                    continue;
                }
                long scale = e.scale();
                for (int i = 0; i < raw.size(); i++) {
                    RawSeries rs = raw.get(i);
                    if (!used[i] && rs.name().equals(e.name())) {
                        used[i] = true;
                        bucketize(cols, slots, cstart, tier.interval, rs.vals(), rawStart, rawInterval, e.scale(), rs.scale());
                        break;
                    }
                }
                w.addSeries(e.name(), scale, cols);
            }
        }
        for (int i = 0; i < raw.size(); i++) {
            if (used[i]) continue;
            RawSeries rs = raw.get(i);
            boolean allMissing = true;
            for (long v : rs.vals()) if (v != MISSING) { allMissing = false; break; }
            if (allMissing) continue;
            for (long[] col : cols) Arrays.fill(col, MISSING);
            bucketize(cols, slots, cstart, tier.interval, rs.vals(), rawStart, rawInterval, rs.scale(), rs.scale());
            w.addSeries(rs.name(), rs.scale(), cols);
        }
        writeChunk(batch, dir, chunkName(cstart), w.finish());
    }

    /** Pre-aggregated buckets for one series. */
    public record BucketSeries(String name, long scale, long start, long interval, long[] n, long[] min, long[] avg, long[] max) {}

    public static void mergeBuckets(Codec.Scratch scratch, String root, Tier tier, List<BucketSeries> in, Batch batch) {
        if (in.isEmpty()) return;
        String dir = tierDir(root, tier.name);
        Sys.mkdirp(dir);
        long lo = Long.MAX_VALUE, hi = Long.MIN_VALUE;
        for (BucketSeries bs : in) {
            if (bs.n().length == 0 || !Sys.saneTime(bs.start())) continue;
            lo = Math.min(lo, tier.chunkStart(bs.start()));
            hi = Math.max(hi, tier.chunkStart(Sys.satAdd(bs.start(), Sys.satMul(bs.n().length - 1, bs.interval()))));
        }
        if (lo > hi) return;
        int slots = tier.slots();
        long[][] cols = new long[4][slots];
        double[] sums = new double[slots];
        boolean[] hit = new boolean[slots];
        Codec.DecodeScratch ds = new Codec.DecodeScratch();
        boolean[] used = new boolean[in.size()];
        for (long cstart = lo; cstart <= hi; cstart += tier.chunkSecs) {
            ChunkReader old = openOld(dir, cstart, batch, slots, tier);
            ChunkWriter w = new ChunkWriter(scratch, KIND_ROLLUP, cstart, tier.interval, slots);
            Arrays.fill(used, false);
            boolean any = false;
            if (old != null) {
                Entry e;
                while ((e = old.nextOrNull()) != null) {
                    try {
                        decodeEntry(e, cols, slots, ds);
                    } catch (VErr x) {
                        continue;
                    }
                    for (int i = 0; i < in.size(); i++) {
                        if (!used[i] && in.get(i).name().equals(e.name())) {
                            used[i] = true;
                            combine(cols, slots, sums, hit, cstart, tier.interval, in.get(i), e.scale());
                        }
                    }
                    w.addSeries(e.name(), e.scale(), cols);
                    any = true;
                }
            }
            for (int i = 0; i < in.size(); i++) {
                if (used[i]) continue;
                BucketSeries bs = in.get(i);
                for (long[] col : cols) Arrays.fill(col, MISSING);
                if (!combine(cols, slots, sums, hit, cstart, tier.interval, bs, bs.scale())) continue;
                w.addSeries(bs.name(), bs.scale(), cols);
                any = true;
            }
            if (!any) continue;
            writeChunk(batch, dir, chunkName(cstart), w.finish());
        }
    }

    static boolean combine(long[][] cols, int slots, double[] sums, boolean[] hit, long cstart, long interval, BucketSeries bs, long toScale) {
        long cend = cstart + (long) slots * interval;
        Arrays.fill(sums, 0);
        Arrays.fill(hit, false);
        boolean touched = false;
        if (!Sys.saneTime(bs.start())) return false;
        long[] ns = bs.n();
        for (int i = 0; i < ns.length; i++) {
            long n = ns[i];
            if (n <= 0) continue;
            long t = Math.addExact(bs.start(), Math.multiplyExact((long) i, bs.interval()));
            if (t < cstart || t >= cend) continue;
            int b = (int) Math.floorDiv(t - cstart, interval);
            if (!hit[b]) {
                hit[b] = true;
                cols[COL_N][b] = 0;
                cols[COL_MIN][b] = Long.MAX_VALUE;
                cols[COL_MAX][b] = Long.MIN_VALUE;
            }
            cols[COL_N][b] = Sys.satAdd(cols[COL_N][b], n);
            cols[COL_MIN][b] = Math.min(cols[COL_MIN][b], rescale(bs.min()[i], bs.scale(), toScale));
            cols[COL_MAX][b] = Math.max(cols[COL_MAX][b], rescale(bs.max()[i], bs.scale(), toScale));
            sums[b] += (double) rescale(bs.avg()[i], bs.scale(), toScale) * (double) n;
            touched = true;
        }
        for (int b = 0; b < slots; b++) {
            if (hit[b]) cols[COL_AVG][b] = Sys.satI64(Sys.round(sums[b] / (double) cols[COL_N][b]));
        }
        return touched;
    }

    /** Convert a scaled value between scales (saturating; scales come from disk). */
    public static long rescale(long v, long from, long to) {
        if (from == to) return v;
        double f = (double) v * (double) to / (double) from;
        return Sys.satI64(Sys.round(f));
    }

    static void bucketize(long[][] cols, int slots, long cstart, long interval, long[] vals, long rawStart, long rawInterval, long toScale, long fromScale) {
        int i = 0;
        while (i < vals.length) {
            long t = rawStart + (long) i * rawInterval;
            long bi = Math.floorDiv(t - cstart, interval);
            long bEndT = cstart + (bi + 1) * interval;
            long n = 0, lo = Long.MAX_VALUE, hi = Long.MIN_VALUE;
            long sum = 0;
            BigInteger big = null;
            while (i < vals.length && rawStart + (long) i * rawInterval < bEndT) {
                long v = vals[i];
                i++;
                if (v == MISSING) continue;
                n++;
                lo = Math.min(lo, v);
                hi = Math.max(hi, v);
                if (big != null) big = big.add(BigInteger.valueOf(v));
                else {
                    long r = sum + v;
                    if (((sum ^ r) & (v ^ r)) < 0) big = BigInteger.valueOf(sum).add(BigInteger.valueOf(v));
                    else sum = r;
                }
            }
            if (bi < 0 || bi >= slots) continue;
            int b = (int) bi;
            if (n == 0) continue;
            long avg;
            if (big == null && Math.abs(sum) < (1L << 61)) {
                avg = Math.floorDiv(sum * 2 + n, 2 * n);
            } else {
                BigInteger s = big != null ? big : BigInteger.valueOf(sum);
                BigInteger num = s.shiftLeft(1).add(BigInteger.valueOf(n));
                BigInteger den = BigInteger.valueOf(2 * n);
                BigInteger[] qr = num.divideAndRemainder(den);
                BigInteger q = qr[0];
                if (qr[1].signum() < 0) q = q.subtract(BigInteger.ONE);
                avg = q.longValueExact(); // Zig's @intCast panics outside i64
            }
            cols[COL_N][b] = n;
            cols[COL_MIN][b] = rescale(lo, fromScale, toScale);
            cols[COL_AVG][b] = rescale(avg, fromScale, toScale);
            cols[COL_MAX][b] = rescale(hi, fromScale, toScale);
        }
    }

    public static void preserveCorrupt(String dir, long start) {
        String from = dir + "/" + start + ".vch";
        String to = dir + "/" + start + ".vch.bad";
        if (to.length() >= 1023) return;
        Sys.tryRename(from, to);
    }

    // ---------------------------------------------------------------- retention

    public static int applyRetention(String root, Tier tier, long now) {
        String dir = tierDir(root, tier.name);
        int removed = 0;
        for (long s : listChunks(dir)) {
            if (Sys.satAdd(s, tier.chunkSecs) <= now - tier.retention) {
                String p = dir + "/" + s + ".vch";
                if (p.length() >= 1023) throw new VErr("NameTooLong");
                Sys.unlink(p);
                removed++;
            }
        }
        return removed;
    }

    // ---------------------------------------------------------------- queries

    /**
     * One series of a query: per-bucket aggregates as parallel primitive
     * arrays (Zig: a slice of Agg structs), no object per bucket.
     */
    public static final class SeriesResult {
        public final String name;
        public long scale;
        public final long[] n;
        public final long[] min;
        public final long[] max;
        public final double[] sum;

        SeriesResult(String name, long scale, int nb) {
            this.name = name;
            this.scale = scale;
            this.n = new long[nb];
            this.min = new long[nb];
            this.max = new long[nb];
            this.sum = new double[nb];
            Arrays.fill(min, Long.MAX_VALUE);
            Arrays.fill(max, Long.MIN_VALUE);
        }

        public int nb() { return n.length; }

        public void addRaw(int b, long v) {
            n[b]++;
            min[b] = Math.min(min[b], v);
            max[b] = Math.max(max[b], v);
            sum[b] += (double) v;
        }

        public void addRollup(int b, long cnt, long lo, long mean, long hi) {
            n[b] = Sys.satAdd(n[b], cnt);
            min[b] = Math.min(min[b], lo);
            max[b] = Math.max(max[b], hi);
            sum[b] += (double) mean * (double) cnt;
        }

        /** Mean of bucket b, or NaN when empty (Zig: null). */
        public double avg(int b) {
            if (n[b] == 0) return Double.NaN;
            return sum[b] / (double) n[b];
        }
    }

    public static final class Result {
        public long start;
        public long step; // u32
        public int nb;
        public SeriesResult[] series;
        public String tier;

        public SeriesResult find(String name) {
            for (SeriesResult s : series) if (s.name.equals(name)) return s;
            return null;
        }

        /** Add raw slots (e.g. the open chunk, NONE32 or MISSING = absent). */
        public void addRawSlots(int si, long start, long interval, int[] vals, long scale) {
            SeriesResult s = series[si];
            if (s.scale == 0) s.scale = scale;
            for (int i = 0; i < vals.length; i++) {
                long v = vals[i];
                if (v == Integer.MIN_VALUE) continue;
                long t = Sys.satAdd(start, Sys.satMul(i, interval));
                if (t < this.start) continue;
                long off;
                try {
                    off = Math.subtractExact(t, this.start);
                } catch (ArithmeticException e) {
                    continue;
                }
                long b = Math.floorDiv(off, step);
                if (b >= nb) continue;
                s.addRaw((int) b, rescale(v, scale, s.scale));
            }
        }

        public void addRawSlots(int si, long start, long interval, long[] vals, long scale) {
            SeriesResult s = series[si];
            if (s.scale == 0) s.scale = scale;
            for (int i = 0; i < vals.length; i++) {
                long v = vals[i];
                if (v == MISSING || v == Integer.MIN_VALUE) continue;
                long t = Sys.satAdd(start, Sys.satMul(i, interval));
                if (t < this.start) continue;
                long off;
                try {
                    off = Math.subtractExact(t, this.start);
                } catch (ArithmeticException e) {
                    continue;
                }
                long b = Math.floorDiv(off, step);
                if (b >= nb) continue;
                s.addRaw((int) b, rescale(v, scale, s.scale));
            }
        }
    }

    public static Result newResult(List<String> names, long start, long end, long stepIn, String tier) {
        long step = Math.max(stepIn, 1);
        long span = Math.max(Sys.satSub(end, start), 0);
        long nbl = Math.floorDiv(span, step) + (Math.floorMod(span, step) != 0 ? 1 : 0);
        if (nbl > Integer.MAX_VALUE - 16) throw new VErr("OutOfMemory");
        int nb = (int) nbl;
        Result r = new Result();
        r.start = start;
        r.step = step;
        r.nb = nb;
        r.tier = tier;
        r.series = new SeriesResult[names.size()];
        for (int i = 0; i < names.size(); i++) r.series[i] = new SeriesResult(names.get(i), 0, nb);
        return r;
    }

    /** Coarsest tier with slot interval <= step that still retains `start`. */
    public static Tier pickTier(Tiers tiers, long start, long step, long now) {
        Tier[] all = tiers.all();
        for (int i = all.length - 1; i >= 0; i--) {
            Tier t = all[i];
            if (t.interval <= step && start >= now - t.retention) return t;
        }
        for (Tier t : all) if (start >= now - t.retention) return t;
        return tiers.m15;
    }

    /** Fill `res` from the chunk files of `tier`. */
    public static void queryFiles(String root, Tier tier, Result res) {
        String dir = tierDir(root, tier.name);
        long[] starts = listChunks(dir);
        long end = Sys.satAdd(res.start, Sys.satMul(res.nb, res.step));
        long[][] cache = new long[4][0];
        Codec.DecodeScratch ds = new Codec.DecodeScratch();
        for (long s : starts) {
            if (s >= end || Sys.satAdd(s, tier.chunkSecs) <= res.start) continue;
            byte[] data;
            try {
                data = readChunk(dir, s);
            } catch (VErr e) {
                continue;
            }
            ChunkReader cr;
            try {
                cr = ChunkReader.open(data);
            } catch (VErr e) {
                continue;
            }
            if (!Sys.saneTime(cr.start)) continue;
            int slots = (int) cr.slots;
            Entry e;
            while ((e = cr.nextOrNull()) != null) {
                int si = -1;
                for (int i = 0; i < res.series.length; i++) if (res.series[i].name.equals(e.name())) { si = i; break; }
                if (si < 0) continue;
                if (cache[0].length != slots) for (int k = 0; k < 4; k++) cache[k] = new long[slots];
                long[][] outs = cache;
                try {
                    decodeEntry(e, outs, slots, ds);
                } catch (VErr x) {
                    continue;
                }
                SeriesResult sr = res.series[si];
                if (sr.scale == 0) sr.scale = e.scale();
                for (int i = 0; i < slots; i++) {
                    long t = cr.start + (long) i * cr.interval;
                    if (t < res.start || t >= end) continue;
                    long off;
                    try {
                        off = Math.subtractExact(t, res.start);
                    } catch (ArithmeticException x) {
                        continue;
                    }
                    long b = Math.floorDiv(off, res.step);
                    if (b >= res.nb) continue;
                    if (cr.kind == KIND_RAW) {
                        long v = outs[0][i];
                        if (v == MISSING) continue;
                        sr.addRaw((int) b, rescale(v, e.scale(), sr.scale));
                    } else {
                        long n = outs[COL_N][i];
                        if (n == MISSING || n <= 0) continue;
                        sr.addRollup((int) b, n, rescale(outs[COL_MIN][i], e.scale(), sr.scale),
                                rescale(outs[COL_AVG][i], e.scale(), sr.scale), rescale(outs[COL_MAX][i], e.scale(), sr.scale));
                    }
                }
            }
        }
    }
}
