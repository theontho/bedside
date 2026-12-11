package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** Port of the collect_macos.zig tests, plus a live check of the collector. */
public final class MacosTest {
    private MacosTest() {}

    static void testClassifyTemp() {
        eq(CollectMacos.T_CPU, CollectMacos.classifyTemp("PMU tdie3"));
        eq(CollectMacos.T_GPU, CollectMacos.classifyTemp("PMU TP2g"));
        eq(-1, CollectMacos.classifyTemp("PMU TP2s"));
        eq(CollectMacos.T_CPU, CollectMacos.classifyTemp("pACC MTR Temp Sensor4"));
        eq(CollectMacos.T_GPU, CollectMacos.classifyTemp("GPU MTR Temp Sensor1"));
        eq(CollectMacos.T_BATT, CollectMacos.classifyTemp("gas gauge battery"));
    }

    static void testNanTemperaturesNotPlausible() {
        check(!CollectMacos.plausibleTemp(Double.NaN), "nan");
        check(!CollectMacos.plausibleTemp(Double.POSITIVE_INFINITY), "inf");
        check(!CollectMacos.plausibleTemp(0), "zero");
        check(CollectMacos.plausibleTemp(45.5), "45.5");
        Series.Sample smp = new Series.Sample();
        smp.reset(1, 0);
        smp.setF(0, 1, Double.NaN);
        eq(Series.MISSING, smp.get(0));
    }

    static void testSmcPlausibleAndChannels() {
        check(CollectMacos.smcPlausible('T', 45), "temp");
        check(!CollectMacos.smcPlausible('T', 5), "cold");
        check(!CollectMacos.smcPlausible('P', 100), "round 100 W is a limit");
        check(CollectMacos.smcPlausible('P', 100.5), "100.5 W");
        check(!CollectMacos.smcPlausible('V', 0), "off rail");
        check(CollectMacos.wantChannel("CPU Energy") && !CollectMacos.wantChannel("GPU0 DTL"), "channels");
        eq(2.0, CollectMacos.energyJ(2000, "mJ"));
        eq(0, CollectMacos.agentKind("2.1.3"));
        eq(2, CollectMacos.agentKind("node-22"));
        eq(-1, CollectMacos.agentKind("1.2"));
    }

    static void testDarwinBindings() {
        if (!Sys.IS_MACOS) return;
        long[] tb = Darwin.machTimebaseInfo();
        check(tb != null && tb[1] > 0, "timebase");
        Darwin.PidList pl = new Darwin.PidList();
        int n = pl.load();
        check(n > 10, "pids " + n);
        pl.close();
        Darwin.RusageV6 ri = new Darwin.RusageV6();
        check(ri.read(Native.getpid(), 6) == 0 || ri.read(Native.getpid(), 4) == 0, "own rusage");
        check(ri.f(7) > 0, "own footprint");
        // KERN_PROC_ALL size query
        long need = Darwin.sysctlMib(new int[] {1, 14, 0}, null, 0);
        check(need >= Darwin.KINFO_PROC_SIZE, "kinfo_proc table");
        check(Darwin.sysctlInt("hw.ncpu", 4) > 0, "ncpu");
    }

    /** Live collector: a few samples, and the core series are filled. */
    static void testLiveCollector() {
        if (!Sys.IS_MACOS) return;
        Series.Registry reg = new Series.Registry();
        Collector c = CollectMacos.create(reg);
        try {
            Series.Sample s = new Series.Sample();
            for (int i = 0; i < 3; i++) {
                s.reset(reg.count(), Sys.now());
                c.sample(s);
                // the process count is taken every 30 s: on the first sample here
                if (i == 0) check(s.get(reg.find("procs")) > 10, "procs");
                Sys.sleepMs(100);
            }
            check(s.get(reg.find("cpu")) != Series.MISSING, "cpu");
            check(s.get(reg.find("mem.used")) > 0, "mem.used");
            Codec.Buf info = new Codec.Buf();
            c.info(info);
            check(info.string().startsWith("os=macos\n"), "info");
            Codec.Buf n = new Codec.Buf();
            c.sensorList(n, s);
        } finally {
            c.close();
        }
    }

    /**
     * `bench-sample` output for comparison with the Zig daemon: run with
     * java -cp ... vitals.MacosTest [-n N] [--sleep-ms MS] [--info] [--sensors].
     */
    public static void main(String[] args) {
        int n = 3;
        int pause = 100;
        boolean info = false, sensors = false;
        for (int i = 0; i < args.length; i++) {
            if (args[i].equals("-n")) n = Integer.parseInt(args[++i]);
            else if (args[i].equals("--sleep-ms")) pause = Integer.parseInt(args[++i]);
            else if (args[i].equals("--info")) info = true;
            else if (args[i].equals("--sensors")) sensors = true;
        }
        Series.Registry reg = new Series.Registry();
        Collector c = Collector.create(reg);
        Series.Sample s = new Series.Sample();
        s.reset(reg.count(), Sys.now());
        c.sample(s);
        long t0 = System.nanoTime();
        for (int i = 0; i < n; i++) {
            Sys.sleepMs(pause);
            s.reset(reg.count(), Sys.now());
            c.sample(s);
        }
        long el = System.nanoTime() - t0 - (long) n * pause * 1_000_000L;
        StringBuilder b = new StringBuilder();
        b.append(reg.count()).append(" series, ").append(n).append(" samples, avg ").append(el / n / 1000).append(" us/sample wall\n");
        if (Sys.IS_MACOS) {
            for (int i = 0; i < CollectMacos.PROF_NS.length; i++)
                b.append("  ").append(CollectMacos.PROF_NAMES[i]).append(": ").append(CollectMacos.PROF_NS[i] / (n + 1) / 1000).append(" us\n");
        }
        for (int i = 0; i < reg.count(); i++) {
            Series.Def d = reg.get(i);
            long v = s.get(i);
            if (v == Series.MISSING) b.append(d.name()).append("=-  ");
            else b.append(d.name()).append('=').append(v).append('/').append(d.scale()).append("  ");
        }
        b.append('\n');
        if (info) {
            Codec.Buf o = new Codec.Buf();
            c.info(o);
            b.append(o.string());
        }
        if (sensors) {
            Codec.Buf o = new Codec.Buf();
            c.sensorList(o, s);
            b.append(o.string());
        }
        Sys.writeFd(1, b.toString());
        c.close();
    }
}
