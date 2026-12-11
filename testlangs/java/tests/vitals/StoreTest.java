package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.util.Arrays;
import java.util.List;

/** store.zig tests. */
final class StoreTest {
    private StoreTest() {}

    static final long MISSING = Codec.MISSING;

    static void near(double want, double got, double tol) {
        check(Math.abs(want - got) <= tol, "want " + want + " +- " + tol + " got " + got);
    }

    static void testChunkWriteReadRoundTripAndCrc() {
        Codec.Scratch s = new Codec.Scratch();
        Store.ChunkWriter w = new Store.ChunkWriter(s, Store.KIND_RAW, 3600, 1, 3600);
        long[] a = new long[3600];
        for (int i = 0; i < a.length; i++) a[i] = i % 100;
        long[] b = new long[3600];
        Arrays.fill(b, MISSING);
        b[5] = -7;
        w.addSeries("cpu", 10, new long[][] {a});
        w.addSeries("n.eth0.rx", 1, new long[][] {b});
        byte[] data = w.finish().toArray();
        Store.ChunkReader cr = Store.ChunkReader.open(data);
        eq(2L, cr.nseries);
        long[] out = new long[3600];
        long[][] outs = {out};
        Codec.DecodeScratch ds = new Codec.DecodeScratch();
        Store.Entry e1 = cr.next();
        eq("cpu", e1.name());
        eq(10L, e1.scale());
        Store.decodeEntry(e1, outs, 3600, ds);
        check(Arrays.equals(a, out), "cpu values");
        Store.Entry e2 = cr.next();
        Store.decodeEntry(e2, outs, 3600, ds);
        check(Arrays.equals(b, out), "rx values");
        check(cr.next() == null, "two entries");
        // flip a byte: CRC must catch it
        byte[] copy = data.clone();
        copy[40] ^= 0x10;
        try {
            Store.ChunkReader.open(copy);
            check(false, "expected Corrupt");
        } catch (VErr e) {
            eq("Corrupt", e.name);
        }
    }

    static void testRollupsMergeHoursAndQueriesReadThem() {
        String root = TestDirs.make("rollup");
        try {
            Codec.Scratch s = new Codec.Scratch();
            Store.Tiers tiers = new Store.Tiers();
            long day = 1_796_515_200L; // a UTC midnight
            long[] vals = new long[3600];
            // hour 0: ramp 0..3599 ; hour 1: constant 50 with a gap
            for (int i = 0; i < vals.length; i++) vals[i] = i;
            Store.rollupInto(s, root, tiers.m1, day, 1, List.of(new Store.RawSeries("x", 1, vals)), null);
            Store.rollupInto(s, root, tiers.m15, day, 1, List.of(new Store.RawSeries("x", 1, vals)), null);
            long[] v2 = new long[3600];
            for (int i = 0; i < v2.length; i++) v2[i] = i < 600 ? MISSING : 50;
            Store.rollupInto(s, root, tiers.m1, day + 3600, 1,
                    List.of(new Store.RawSeries("x", 1, v2), new Store.RawSeries("y", 10, v2)), null);

            Store.Result res = Store.newResult(List.of("x", "y", "z"), day, day + 7200, 60, "1m");
            Store.queryFiles(root, tiers.m1, res);
            Store.SeriesResult x = res.find("x");
            eq(60L, x.n[0]);
            eq(0L, x.min[0]);
            eq(59L, x.max[0]);
            near(29.5, x.avg(0), 0.51);
            eq(0L, x.n[60]); // gap in hour 1
            eq(50L, x.min[70]);
            Store.SeriesResult y = res.find("y");
            eq(10L, y.scale);
            eq(0L, y.n[0]);
            eq(60L, y.n[100]);
            eq(0L, res.find("z").n[0]);

            // 15m tier, one bucket of 900 at 2h step
            Store.Result r2 = Store.newResult(List.of("x"), day, day + 3600, 3600, "15m");
            Store.queryFiles(root, tiers.m15, r2);
            eq(3600L, r2.series[0].n[0]);
            eq(3599L, r2.series[0].max[0]);
            near(1799.5, r2.series[0].avg(0), 0.6);

            // retention removes old 1m day files
            Store.Tier t2 = tiers.m1.copy();
            t2.retention = 86400;
            eq(0, Store.applyRetention(root, t2, day + 86400 + 100));
            eq(1, Store.applyRetention(root, t2, day + 2 * 86400 + 100));
        } finally {
            TestDirs.remove(root);
        }
    }

    static void testABatchChangesNothingUntilFlushThenRenamesEverything() {
        String root = TestDirs.make("batch");
        String ref = TestDirs.make("batchref");
        try {
            Codec.Scratch s = new Codec.Scratch();
            Store.Tiers tiers = new Store.Tiers();
            long day = 1_796_515_200L;
            long[] vals = new long[3600];
            for (int i = 0; i < vals.length; i++) vals[i] = i;
            List<Store.RawSeries> raw = List.of(new Store.RawSeries("x", 1, vals));
            // the same hours unbatched, as the reference
            for (int k = 0; k < 2; k++) {
                long h = day + k * 3600L;
                Store.rollupInto(s, ref, tiers.m1, h, 1, raw, null);
                Store.rollupInto(s, ref, tiers.m15, h, 1, raw, null);
            }
            String m1 = Store.tierDir(root, "1m");
            String name = Store.chunkName(day);
            String fin = m1 + "/" + name;
            {
                // dropped without a flush: no chunk, no temp file left
                Store.Batch b = new Store.Batch(root);
                Store.rollupInto(s, root, tiers.m1, day, 1, raw, b);
                check(!Sys.exists(fin), "no chunk before flush");
                b.deinit();
                eq(0, Store.listChunks(m1).length);
                check(!Sys.exists(m1 + "/.tmp-" + name), "temp file removed");
            }
            Store.Batch b = new Store.Batch(root);
            try {
                for (int k = 0; k < 2; k++) {
                    long h = day + k * 3600L;
                    Store.rollupInto(s, root, tiers.m1, h, 1, raw, b);
                    Store.rollupInto(s, root, tiers.m15, h, 1, raw, b);
                }
                eq(2, b.pending.size()); // one file per tier, rewritten
                check(!Sys.exists(fin), "no chunk before flush");
                b.flush();
                eq(0, b.pending.size());
                String[] tns = {"1m", "15m"};
                long[] css = {day, tiers.m15.chunkStart(day)};
                for (int i = 0; i < 2; i++) {
                    byte[] got = Store.readChunk(Store.tierDir(root, tns[i]), css[i]);
                    byte[] want = Store.readChunk(Store.tierDir(ref, tns[i]), css[i]);
                    check(Arrays.equals(want, got), tns[i] + " chunk equals the unbatched one");
                }
            } finally {
                b.deinit();
            }
        } finally {
            TestDirs.remove(root);
            TestDirs.remove(ref);
        }
    }

    static void testPickTier() {
        Store.Tiers t = new Store.Tiers();
        long now = 1_800_000_000L;
        eq("raw", Store.pickTier(t, now - 3600, 1, now).name);
        eq("1m", Store.pickTier(t, now - 86400, 120, now).name);
        eq("1m", Store.pickTier(t, now - 40 * 86400, 1, now).name);
        eq("15m", Store.pickTier(t, now - 30 * 86400, 3600, now).name);
    }

    static void testMergeBucketsFolds1mBucketsIntoThe15mTier() {
        String root = TestDirs.make("merge");
        try {
            Codec.Scratch scratch = new Codec.Scratch();
            Store.Tiers tiers = new Store.Tiers();
            long start = 1_796_601_600L; // multiple of 900 and 60
            long[] n = new long[30], mn = new long[30], av = new long[30], mx = new long[30];
            for (int i = 0; i < 30; i++) {
                n[i] = 60;
                mn[i] = i;
                av[i] = 10 + i;
                mx[i] = 100 + i;
            }
            n[5] = 0; // a gap
            List<Store.BucketSeries> bs = List.of(new Store.BucketSeries("cpu", 10, start, 60, n, mn, av, mx));
            Store.mergeBuckets(scratch, root, tiers.m15, bs, null);
            Store.Result res = Store.newResult(List.of("cpu"), start, start + 1800, 900, "15m");
            Store.queryFiles(root, tiers.m15, res);
            Store.SeriesResult s = res.find("cpu");
            eq(14L * 60, s.n[0]);
            eq(0L, s.min[0]);
            eq(114L, s.max[0]);
            eq(15L * 60, s.n[1]);
            eq(129L, s.max[1]);
            // avg of 10..24 without 15 -> (sum(10..24) - 15) / 14
            double want = (double) (255 - 15) / 14.0;
            near(want, s.sum[0] / (double) s.n[0], 0.5);
        } finally {
            TestDirs.remove(root);
        }
    }

    static void testQueriesSurviveCrcValidChunksWithScale0OrAnAbsurdStart() {
        // regressions: rescale from scale 0 panicked ("integer part of floating
        // point value out of bounds"), and a header start near maxInt(i64)
        // overflowed `cr.start + i * interval`; both reach export and daemon queries
        String root = TestDirs.make("badchunks");
        try {
            Codec.Scratch s = new Codec.Scratch();
            Store.Tiers tiers = new Store.Tiers();
            long hour = 1_796_594_400L;
            String dir = Store.tierDir(root, "raw");
            Sys.mkdirp(dir);
            long[] vals = new long[3600];
            Arrays.fill(vals, 50);
            long[][] chunks = { // name_start, hdr_start, scale
                {hour, hour, 10},
                {hour + 3600, hour + 3600, 0},
                {hour + 7200, hour + 7200, 10},
                {hour + 10800, Long.MAX_VALUE - 100, 10},
                {hour + 14400, Long.MIN_VALUE + 100, 10},
            };
            for (long[] ch : chunks) {
                Store.ChunkWriter w = new Store.ChunkWriter(s, Store.KIND_RAW, ch[1], 1, 3600);
                w.addSeries("x", ch[2], new long[][] {vals});
                Codec.Buf out = w.finish();
                Sys.writeAtomic(dir, Store.chunkName(ch[0]), out.toArray(), out.len());
            }
            // a stray file name near maxInt(i64) must not overflow `s + chunk_secs`
            byte[] junk = Sys.bytes("junk");
            Sys.writeAtomic(dir, Store.chunkName(Long.MAX_VALUE - 5), junk, junk.length);
            for (long step : new long[] {1, 2, 3600}) {
                Store.Result res = Store.newResult(List.of("x"), hour, hour + 5 * 3600, step, "raw");
                Store.queryFiles(root, tiers.raw, res);
                Store.SeriesResult x = res.find("x");
                eq(10L, x.scale);
                eq(50L, x.min[0]);
                // the scale-0 hour saturates instead of panicking
                check(x.n[(int) Math.floorDiv(3600 + 5, step)] > 0, "scale-0 hour counted at step " + step);
            }
            eq(0, Store.applyRetention(root, tiers.raw, hour));
            // rescale saturates, and maps NaN (0 * inf) to 0
            eq(Long.MAX_VALUE, Store.rescale(5, 0, 10));
            eq(Long.MIN_VALUE, Store.rescale(-5, 0, 10));
            eq(0L, Store.rescale(0, 0, 10));
            eq(Long.MAX_VALUE, Store.rescale(Long.MAX_VALUE, 1, 1000));
        } finally {
            TestDirs.remove(root);
        }
    }

    static void testNewResultSaturatesExtremeRanges() {
        Store.Result res = Store.newResult(List.of("x"), Long.MAX_VALUE - 10, Long.MIN_VALUE, 1, "raw");
        eq(0, res.nb);
        Store.Result r2 = Store.newResult(List.of("x"), Long.MAX_VALUE - 10, Long.MAX_VALUE, 0xffffffffL, "raw");
        eq(1, r2.nb);
    }
}
