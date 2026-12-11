package vitals;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** Port of jobs.zig's tests. */
public final class JobsTest {
    static void testLeasesSlice() {
        String s = "{\"leases\": [{\"id\": \"L1\", \"label\": \"a ] b\", \"locks\": [\"gpu\"], \"cores\": 4.0}, {\"id\": \"L2\", \"x\": {\"y\": [1]}}], \"queue\": [], \"messages\": [{\"text\": \"x\"}]}";
        String sl = Jobs.leasesSlice(s);
        check(sl.startsWith("[{\"id\": \"L1\""), "start");
        check(sl.endsWith("}]"), "end");
        eq(2, Json.arr(Json.parse(sl)).size());
        check(Jobs.leasesSlice("{\"leases\" x [1]}") == null, "junk before [");
    }

    static int[][] emptyBlock() {
        int[][] b = new int[Jobs.NS][Jobs.BLOCK_SLOTS];
        for (int[] c : b) Arrays.fill(c, Integer.MIN_VALUE);
        return b;
    }

    static void frame(Codec.Buf frame, Codec.Buf p) {
        frame.u32(p.len());
        frame.u32(Store.crc32(p.a, 0, p.n));
        frame.bytes(p.a, 0, p.n);
    }

    static void testBlockEncodeAndReadBack() {
        String dir = TestDirs.make("jobs");
        try {
            Codec.Scratch scratch = new Codec.Scratch();
            int[][] block = emptyBlock();
            for (int i = 0; i < Jobs.BLOCK_SLOTS; i++) block[Jobs.S_CPU][i] = i * 10;
            block[Jobs.S_MEM][3] = 512;
            Codec.Buf p = new Codec.Buf();
            long start = 1_796_600_000L;
            Jobs.encodeBlock(p, scratch, "L42", "agent-coord-L42-1.scope", start, block);
            Codec.Buf f = new Codec.Buf();
            frame(f, p);
            f.bytes(new byte[] {9, 0, 0}); // torn tail
            Sys.writeAtomic(dir, (start - Math.floorMod(start, 86400L)) + ".vjs", f.a, f.n);
            Store.Result res = Jobs.readJobSeries(dir, "L42", 0);
            Store.SeriesResult cpu = res.find("cpu");
            eq(100L, cpu.scale);
            eq(1L, cpu.n[0]);
            eq(10L, cpu.max[1]);
            eq(512L, res.find("mem").min[3]);
        } finally {
            TestDirs.remove(dir);
        }
    }

    static void testMonthNameAndStart() {
        eq("2026-12", Jobs.monthName(1_796_600_000L));
        eq(1_796_083_200L, Jobs.monthStart(2026, 12));
        eq("1970-01", Jobs.monthName(Long.MIN_VALUE));
        eq("9999-12", Jobs.monthName(Long.MAX_VALUE));
        eq("2024-02", Jobs.monthName(1_709_164_800L)); // 2024-02-29
        eq("2024-03", Jobs.monthName(1_709_251_200L));
    }

    static void testAppendSummaries() {
        String dir = TestDirs.make("jobsum");
        try {
            for (String[] f : new String[][] {{"2026-11.jsonl", "{\"lease\":\"b\",\"end\":1793000000}\n"},
                    {"2027-01.jsonl", "{\"lease\":\"c\",\"end\":1799000000}\n"}, {"2026-10.jsonl", "{\"lease\":\"a\",\"end\":1790000000}\n"}}) {
                Sys.writeAtomic(dir, f[0], Sys.bytes(f[1]), f[1].length());
            }
            Codec.Buf out = new Codec.Buf();
            Jobs.appendSummaries(dir, 1, out);
            eq("{\"lease\":\"a\",\"end\":1790000000},{\"lease\":\"b\",\"end\":1793000000},{\"lease\":\"c\",\"end\":1799000000}", out.string());
            out.clear();
            Jobs.appendSummaries(dir, Long.MAX_VALUE, out);
            eq(0, out.len());
            Jobs.appendSummaries(dir, Long.MIN_VALUE, out);
            check(out.len() > 0, "min since");
        } finally {
            TestDirs.remove(dir);
        }
    }

    static void testGrantTime() {
        eq(5L, Jobs.grantTime(0, 5));
        eq(5L, Jobs.grantTime(Double.NaN, 5));
        eq(5L, Jobs.grantTime(1e300, 5));
        eq(5L, Jobs.grantTime(Double.POSITIVE_INFINITY, 5));
        eq(1_790_000_000L, Jobs.grantTime(1_790_000_000.5, 5));
    }

    static void testStrCut() {
        char[] lng = new char[300];
        Arrays.fill(lng, 'u');
        check(Jobs.strFits(new String(lng, 0, 255)) && !Jobs.strFits(new String(lng)), "fits");
        lng[254] = (char) 0xe2;
        lng[255] = (char) 0x82;
        lng[256] = (char) 0xac;
        eq(254, Jobs.strSet(new String(lng)).length());
    }

    static void testReadJobSeriesSkipsAbsurd() {
        String dir = TestDirs.make("jobsbad");
        try {
            Codec.Scratch scratch = new Codec.Scratch();
            int[][] block = new int[Jobs.NS][Jobs.BLOCK_SLOTS];
            for (int[] c : block) Arrays.fill(c, 7);
            Codec.Buf f = new Codec.Buf();
            long good = 1_796_600_000L;
            for (long st : new long[] {Long.MAX_VALUE - 100, Long.MIN_VALUE + 5, good}) {
                Codec.Buf p = new Codec.Buf();
                Jobs.encodeBlock(p, scratch, "L9", "u", st, block);
                frame(f, p);
            }
            Codec.Buf p = new Codec.Buf();
            p.str("L9");
            p.str("u");
            p.i64(good + 300);
            p.u32(Jobs.INTERVAL);
            p.u32(Jobs.BLOCK_SLOTS);
            p.varint(1);
            p.str("cpu");
            p.varint(1L << 40);
            long[] v64 = new long[Jobs.BLOCK_SLOTS];
            Arrays.fill(v64, 1);
            Codec.encodeColumn(scratch, p, v64);
            frame(f, p);
            Sys.writeAtomic(dir, (good - Math.floorMod(good, 86400L)) + ".vjs", f.a, f.n);
            Sys.writeAtomic(dir, "9223372036854775807.vjs", f.a, f.n);
            Store.Result res = Jobs.readJobSeries(dir, "L9", 1_796_000_000L);
            check(res.find("cpu").n.length > 0, "aggs");
        } finally {
            TestDirs.remove(dir);
        }
    }

    static Jobs.Usage u(long uu, long s, long cu, long rd, long e, boolean hasE, long mem) {
        Jobs.Usage x = new Jobs.Usage();
        x.u = uu;
        x.s = s;
        x.cu = cu;
        x.rd = rd;
        x.e = e;
        x.hasE = hasE;
        x.mem = mem;
        return x;
    }

    static List<Jobs.ProcEntry> sorted(Jobs.ProcEntry... ps) {
        List<Jobs.ProcEntry> l = new ArrayList<>(List.of(ps));
        l.sort((a, b) -> a.ppid() != b.ppid() ? Integer.compare(a.ppid(), b.ppid()) : Integer.compare(a.pid(), b.pid()));
        return l;
    }

    static void testProcessTree() {
        Map<Integer, Jobs.Usage> f = new HashMap<>();
        Jobs.Tree tr = new Jobs.Tree();
        List<Jobs.ProcEntry> p1 = sorted(new Jobs.ProcEntry(99, 1, 1), new Jobs.ProcEntry(10, 1, 5), new Jobs.ProcEntry(11, 10, 6), new Jobs.ProcEntry(12, 11, 7));
        f.put(99, u(1000, 0, 0, 0, 0, false, 0));
        f.put(10, u(100, 0, 0, 0, 0, false, 1));
        Jobs.Usage u11 = u(200, 20, 0, 5, 0, false, 2);
        f.put(11, u11);
        f.put(12, u(300, 0, 0, 0, 7, true, 4));
        check(tr.sample(p1, 10, 5, pid -> f.containsKey(pid) ? f.get(pid).copy() : null), "sample 1");
        eq(600L, tr.u);
        eq(7L, tr.mem);
        check(tr.hasE, "has e");
        List<Jobs.ProcEntry> p2 = sorted(new Jobs.ProcEntry(99, 1, 1), new Jobs.ProcEntry(10, 1, 5), new Jobs.ProcEntry(11, 10, 6));
        f.put(11, u(210, 20, 350, 9, 0, false, 2));
        check(tr.sample(p2, 10, 5, pid -> f.containsKey(pid) ? f.get(pid).copy() : null), "sample 2");
        eq(660L, tr.u);
        eq(9L, tr.rd);
        eq(7L, tr.e);
        List<Jobs.ProcEntry> p3 = sorted(new Jobs.ProcEntry(10, 1, 5), new Jobs.ProcEntry(14, 1, 9));
        f.put(10, u(100, 0, 210 + 350 + 40, 0, 0, false, 1));
        check(tr.sample(p3, 10, 5, pid -> f.containsKey(pid) ? f.get(pid).copy() : null), "sample 3");
        eq(700L, tr.u);
        eq(20L, tr.s);
        check(!tr.sample(List.of(new Jobs.ProcEntry(10, 1, 50)), 10, 5, pid -> null), "reused pid");
        check(!tr.sample(List.of(), 10, 5, pid -> null), "gone");
    }

    static void testTreeJobJsonNulls() {
        Jobs.Job j = new Jobs.Job(new Jobs.Lease(), 100, 0, 100);
        j.tree = new Jobs.Tree();
        Codec.Buf b = new Codec.Buf();
        Jobs.summaryJson(b, j, 160);
        check(b.string().contains("\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null,\"e_cpu_wh\""), b.string());
        j.tree = null;
        b.clear();
        Jobs.summaryJson(b, j, 160);
        check(b.string().contains("\"psi_cpu_s\":0.0"), b.string());
        eq("{\"v\":1,\"lease\":\"\",\"unit\":\"\",\"label\":\"\",\"as\":\"\",\"repo\":\"\",\"locks\":\"\",\"start\":100,\"wall\":60,\"res_cores\":0.00,\"res_mem\":0,"
                + "\"cpu_user_s\":0.0,\"cpu_sys_s\":0.0,\"cpu_seen_s\":0.0,\"cores_avg\":0.00,\"cores_p95\":0.00,\"cores_max\":0.00,\"mem_peak\":0,\"mem_avg\":0,"
                + "\"io_r\":0,\"io_w\":0,\"psi_cpu_s\":0.0,\"psi_mem_s\":0.0,\"psi_io_s\":0.0,\"vram_peak\":0,\"sm_avg\":0.0,\"gpu_active_s\":0,"
                + "\"e_cpu_wh\":0.000,\"e_gpu_wh\":0.000,\"e_wh\":0.000,\"end\":160}", b.string());
    }

    static void testJsonStrEscapes() {
        Codec.Buf b = new Codec.Buf();
        Jobs.jsonStr(b, "a\"b\\c\n\u0001\u001f" + (char) 0xc3 + (char) 0xa9);
        eq("\"a\\\"b\\\\c\\n\\u0001\\u001f" + (char) 0xc3 + (char) 0xa9 + "\"", b.string());
    }

    static void testSparkF32Precision() {
        // {d:.2} of an f32 rounds the f32's shortest digits (1.005 -> 1.01)
        float x = 1.005f;
        eq(ZigFmt.fmt(1.005, 2), Jobs.fmtF32(x, 2));
    }

    static void w(String dir, String name, String text) {
        Sys.writeAtomic(dir, name, Sys.bytes(text), text.length());
    }

    static void testTrackerLiveCgroup() {
        // a fake cgroup tree and agent-coord state: one scope job (Linux path)
        if (!Sys.IS_LINUX) return;
        String root = TestDirs.make("jobscg");
        try {
            String data = root + "/data", ac = root + "/ac", cg = root + "/cg";
            String unitDir = cg + "/app.slice/agent-coord-L7-123.scope";
            Sys.mkdirp(data);
            Sys.mkdirp(ac);
            Sys.mkdirp(unitDir);
            String state = "{\"leases\":[{\"id\":\"L7\",\"agent\":\"w1\",\"label\":\"train\",\"repo\":\"r\",\"cores\":2,\"mem\":1e9,\"granted\":1790000000.5,\"locks\":[\"gpu\",\"nas\"]}]}";
            Sys.writeAtomic(ac, "state.json", Sys.bytes(state), state.length());
            w(unitDir, "cpu.stat", "usage_usec 1000000\nuser_usec 800000\nsystem_usec 200000\n");
            w(unitDir, "memory.current", "1048576\n");
            Config cfg = new Config();
            cfg.dataDir = data;
            cfg.agentCoordDir = ac;
            cfg.cgroupRoot = cg;
            Jobs.Tracker t = new Jobs.Tracker(cfg, null);
            Collector col = new Collector() {
                final Collector.Shared sh = new Collector.Shared();
                public void sample(Series.Sample s) {}
                public void sensorList(Codec.Buf out, Series.Sample s) {}
                public void info(Codec.Buf out) {}
                public Collector.Shared shared() { return sh; }
                public void close() {}
            };
            long now = Sys.now() & ~1L;
            t.tick(now, col);
            eq(1, t.jobs.size());
            Jobs.Job j = t.jobs.get(0);
            eq("w1", j.lease.agent);
            eq("gpu,nas", j.lease.locks);
            check(j.lease.gpuLock, "gpu lock");
            eq(1790000000L, j.start);
            Codec.Buf out = new Codec.Buf();
            t.writeJson(out, 0);
            check(out.string().startsWith("{\"live\":[{\"v\":1,\"lease\":\"L7\",\"unit\":\"agent-coord-L7-123.scope\",\"label\":\"train\""), out.string());
            check(out.string().endsWith("],\"done\":[],\"agent_coord\":true}"), out.string());
            check(out.string().contains("\"now\":{\"mem\":1,\"w\":0}"), out.string());
            t.close();
            check(Sys.exists(data + "/jobs/live.state"), "persisted");
        } finally {
            TestDirs.remove(root);
        }
    }
}
