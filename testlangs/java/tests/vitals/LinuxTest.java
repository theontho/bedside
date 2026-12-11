package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** Port of collect_linux.zig, nvml.zig and plug.zig tests, plus a live collector check on Linux. */
public final class LinuxTest {
    static void testAgentKindAndCleanCpuName() {
        eq(0, CollectLinux.agentKind("2.1.30"));
        eq(0, CollectLinux.agentKind("claude"));
        eq(1, CollectLinux.agentKind("codex"));
        eq(2, CollectLinux.agentKind("node-MainThread"));
        eq(null, CollectLinux.agentKind("bash"));
        eq(null, CollectLinux.agentKind("1.2"));
        eq("Ryzen 5 5600X 6-Core", CollectLinux.cleanCpuName("AMD Ryzen 5 5600X 6-Core Processor", 48));
        eq("Xeon Gold 6338 @", CollectLinux.cleanCpuName("Intel(R) Xeon(R) Gold 6338 CPU @ 2.00GHz", 48));
    }

    static void testCleanCpuNameUtf8Boundary() {
        String out = CollectLinux.cleanCpuName("AMD Ryzen " + Sys.u("éé"), 7);
        eq("Ryzen ", out);
        String lng = "a".repeat(254) + (char) 0xc3 + (char) 0xa9;
        check(CollectLinux.nameFits(lng.substring(0, 255)) && !CollectLinux.nameFits(lng), "fits");
        eq(254, CollectLinux.nameSet(lng).length());
    }

    static void testRaplHelperReply() {
        long[] max = {0, 0};
        Long[] e = CollectLinux.Rapl.parseHelperReply("100 - 262143328850 -", false, max);
        eq(100L, e[0]);
        eq(null, e[1]);
        eq(262143328850L, max[0]);
        eq(0L, max[1]);
        e = CollectLinux.Rapl.parseHelperReply("200 - 262143328850 -", false, max);
        eq(200L, e[0]);
        eq(0L, max[1]);
        max = new long[] {0, 0};
        e = CollectLinux.Rapl.parseHelperReply("5 7 1000 2000", false, max);
        eq(7L, e[1]);
        eq(1000L, max[0]);
        eq(2000L, max[1]);
        max = new long[] {0, 0};
        e = CollectLinux.Rapl.parseHelperReply("5", true, max);
        eq(5L, e[0]);
        eq(0L, max[0]);
    }

    static void testMapsPathKeepsSpaces() {
        eq("/opt/my libs/libnvidia-ml.so.1", Nvml.mapsPath("7f0000000000-7f0000100000 r-xp 00000000 08:01 1234                       /opt/my libs/libnvidia-ml.so.1"));
        eq("", Nvml.mapsPath("7f0000100000-7f0001300000 rw-p 00000000 00:00 0 "));
        eq("", Nvml.mapsPath("7f0000100000-7f0001300000 rw-p 00000000 00:00 0"));
        eq("[heap]", Nvml.mapsPath("55d0-55e0 rw-p 00000000 00:00 0      [heap]"));
    }

    static void testPlugParsePower() {
        eq(12.3, Plug.parsePower(Plug.SHELLY, "{\"id\":0,\"source\":\"init\",\"output\":true,\"apower\":12.3,\"voltage\":230.1}"));
        eq(101.5, Plug.parsePower(Plug.SHELLY1, "{\"power\":101.5,\"overpower\":0.00,\"is_valid\":true}"));
        eq(87.0, Plug.parsePower(Plug.TASMOTA, "{\"StatusSNS\":{\"Time\":\"x\",\"ENERGY\":{\"Total\":1.2,\"Power\":87,\"Voltage\":231}}}"));
        check(Double.isNaN(Plug.parsePower(Plug.SHELLY, "{\"power\":5}")), "no key");
    }

    static void testPlugUrl() {
        Config.Plug c = new Config.Plug();
        c.url = "https://x";
        try {
            new Plug(c, new Series.Registry());
            check(false, "https accepted");
        } catch (VErr e) {
            eq("HttpsUnsupported", e.name);
        }
        c.url = "http://192.0.2.10/status";
        Series.Registry reg = new Series.Registry();
        Plug p = new Plug(c, reg);
        eq(0, reg.find("p.wall"));
        p.close();
    }

    /**
     * Live collector (Linux only): three samples a second apart. With
     * -Dvitals.benchSample=1 it prints name=value (real units) like
     * `vitals-zig bench-sample`, then the info lines and the 'N' body.
     */
    static void testLiveCollector() {
        if (!Sys.IS_LINUX) return;
        Series.Registry reg = new Series.Registry();
        Collector col = CollectLinux.create(reg);
        Series.Sample s = new Series.Sample();
        try {
            int n = Integer.getInteger("vitals.benchN", 3);
            for (int i = 0; i < n; i++) {
                if (i > 0) Sys.sleepMs(1000);
                s.reset(reg.count(), Sys.now());
                col.sample(s);
            }
            check(reg.find("cpu") == 0, "cpu first");
            check(s.get(reg.find("mem.total")) > 0, "mem.total");
            check(s.get(reg.find("cpu")) != Series.MISSING, "cpu value");
            Codec.Buf info = new Codec.Buf();
            col.info(info);
            check(info.string().startsWith("os=linux\n") && info.string().contains("\nsensors=1\n"), info.string());
            Codec.Buf sl = new Codec.Buf();
            col.sensorList(sl, s);
            if (System.getProperty("vitals.benchSample") != null) {
                StringBuilder o = new StringBuilder();
                for (int id = 0; id < reg.count(); id++) {
                    Series.Def d = reg.get(id);
                    long v = s.get(id);
                    o.append(d.name()).append(" scale=").append(d.scale()).append(" = ")
                            .append(v == Series.MISSING ? "-" : ZigFmt.fmt((double) v / (double) d.scale())).append('\n');
                }
                o.append("--- info\n").append(info.string()).append("--- sensors\n").append(sl.string());
                Sys.OUT_RAW.print(o);
                Sys.OUT_RAW.flush();
            }
        } finally {
            col.close();
        }
    }
}
