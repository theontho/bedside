package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.lang.management.ManagementFactory;

/** import.zig tests (the xz ones are in XzTest). */
final class ImportTest {
    private ImportTest() {}

    static final long MISSING = Codec.MISSING;

    static void corrupt(String text, boolean archive) {
        try {
            Import.parseTable(text, archive);
            check(false, "expected Corrupt for " + text);
        } catch (VErr e) {
            eq("Corrupt", e.name);
        }
    }

    static void testParseHostTelemetryArchiveAndCsvText() {
        String archive = String.join("\n",
                "#ht1 host=gpu-box os=Linux interval=1",
                "#meta {\"if\":{\"eth0\":\"ether\"}}",
                "#cols t,cpu/10,mused",
                "#rows 3",
                "1796600000,1,1",
                "455,,5",
                "20000,0,-100",
                "");
        Import.Table t = Import.parseTable(archive, true);
        eq("gpu-box", t.host);
        Import.Segment sg = t.segments.get(0);
        eq(3, sg.rows());
        eq(1796600002L, sg.cols[0][2]);
        eq(MISSING, sg.cols[1][1]);
        eq(460L, sg.cols[1][2]);
        eq(19900L, sg.cols[2][2]);
        String csv = String.join("\n",
                "#ht1 host=gpu-box os=Linux interval=1",
                "#cols t,cpu/10,load1/100",
                "1796600000,455,120",
                "1796600001,,130",
                "1796600002,44");
        Import.Table c = Import.parseTable(csv, false);
        eq(2, c.segments.get(0).rows()); // torn last line dropped
        eq(MISSING, c.segments.get(0).cols[1][1]);
    }

    static void testMetricNameMappingAndConversion() {
        Import.Target io = Import.mapName("st.iof");
        eq("psi.io.f", io.name());
        eq(25L, Import.convert(250, 1, io)); // 250 ms/s stalled = 25%
        Import.Target t = Import.mapName("t.cpu");
        eq(73L, Import.convert(731, 10, t));
        Import.Target u = Import.mapName("cbusy");
        eq("ht.cbusy", u.name());
        eq(7L, Import.convert(7, 1, u));
        check(Import.mapName("psi.cpu") == null, "psi.* dropped");
        eq("cpu.nice", Import.mapName("nic").name());
        // regression: 9e18 in a cpu/1 column (scale 10) panicked @intFromFloat
        Import.Target cpu = Import.mapName("cpu");
        eq(Long.MAX_VALUE, Import.convert(9_000_000_000_000_000_000L, 1, cpu));
        eq(Long.MIN_VALUE, Import.convert(-9_000_000_000_000_000_000L, 1, cpu));
        eq(1L, Import.specScale("cpu/0"));
    }

    static void testArchivesWithImpossibleTimestampsAreCorrupt() {
        corrupt("#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n", true);
        corrupt("#cols t,cpu/10\n#rows 2\n,1\n1,1\n", true);
        corrupt("#cols t,cpu/10\n9000000000000000000,5\n", false);
    }

    static void testRowsOutOfTimeOrderAreSkippedNotAPanic() {
        // regression: raw rows 3700,100,7300 and 1m rows 1000,100 panicked on
        // a negative slot / span cast
        String root = TestDirs.make("import");
        Store.Batch batch = new Store.Batch(root);
        try {
            Config cfg = new Config();
            cfg.dataDir = root;
            Codec.Scratch scratch = new Codec.Scratch();
            Import.Stats st = new Import.Stats();
            long base = 1_796_594_400L; // an hour boundary
            Import.Table raw = Import.parseTable("#cols t,cpu/10\n" + (base + 3700) + ",5\n" + (base + 100) + ",6\n" + (base + 7300) + ",7\n", false);
            Import.importRaw(cfg, scratch, raw, base + 30 * 86400, st, batch);
            eq(2L, st.hours);
            Store.Tier[] targets = {cfg.tiers.m1, cfg.tiers.m15};
            Import.Table m1 = Import.parseTable("#cols t,cpu/10\n" + (base + 1000) + ",5\n" + (base + 100) + ",6\n", false);
            Import.importBuckets(cfg, scratch, m1, targets, base + 86400, st, batch);
            Import.Table m1b = Import.parseTable("#cols t,cpu/10\n" + (base + 120) + ",5\n" + (base + 60) + ",6\n" + (base + 240) + ",7\n", false);
            Import.importBuckets(cfg, scratch, m1b, targets, base + 86400, st, batch);
            batch.flush();
        } finally {
            batch.deinit();
            TestDirs.remove(root);
        }
    }

    static long allocated() {
        return ((com.sun.management.ThreadMXBean) ManagementFactory.getThreadMXBean()).getCurrentThreadAllocatedBytes();
    }

    /**
     * Zig measures the arena's capacity; Java has no arena, so this counts the
     * bytes parseTable allocates (garbage included: per-row line, field and
     * scratch arrays). The linear-growth check is the regression's point
     * (it was rows^2 / 2 x 48 bytes); the absolute bound is widened from
     * Zig's 6*8*rows*8 + 64 KiB to 16 KiB a row + 1 MiB for Java's garbage.
     */
    static void testCsvRowsMemoryGrowsLinearlyWithTheRowCount() {
        long[] cap = new long[3];
        int[] rowsList = {500, 1000, 2000};
        // warm up (class loading and JIT allocate too)
        for (int w = 0; w < 3; w++) Import.parseTable(csvText(500), false);
        for (int k = 0; k < 3; k++) {
            int rows = rowsList[k];
            String text = csvText(rows);
            long before = allocated();
            Import.Table t = Import.parseTable(text, false);
            cap[k] = allocated() - before;
            eq(rows, t.segments.get(0).rows());
            eq(1796600000L + rows - 1, t.segments.get(0).cols[0][rows - 1]);
            eq((long) rows - 1, t.segments.get(0).cols[3][rows - 1]);
            check(cap[k] < 16L * 1024 * rows + (1 << 20), rows + " rows allocated " + cap[k] + " bytes");
        }
        // four times the rows: not sixteen times the memory
        check(cap[2] < 10 * cap[0], "allocations " + cap[0] + " -> " + cap[2]);
    }

    static String csvText(int rows) {
        StringBuilder sb = new StringBuilder("#ht1 host=t\n#cols t,cpu/10,load1/100,mused,mfree,t.cpu/10\n");
        for (int i = 0; i < rows; i++) {
            sb.append(1796600000L + i).append(',').append(i % 1000).append(',').append(i % 300).append(',')
                    .append(i).append(',').append(i * 2).append(',').append(400 + i % 90).append('\n');
        }
        return sb.toString();
    }
}
