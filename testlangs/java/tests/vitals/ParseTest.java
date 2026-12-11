package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** Port of parse.zig's tests. */
public final class ParseTest {
    static final String STAT = "cpu  1000 50 300 8000 100 10 20 0 0 0\n"
            + "cpu0 500 25 150 4000 50 5 10 0 0 0\n"
            + "cpu1 500 25 150 4000 50 5 10 0 0 0\n"
            + "intr 12345 1 2 3\nctxt 999\nbtime 1700000000\nprocesses 4242\nprocs_running 3\nprocs_blocked 1\n";

    static boolean near(double a, double b, double eps) {
        return Math.abs(a - b) <= eps;
    }

    static String tmpRoot(String what) {
        return System.getProperty("java.io.tmpdir").replaceAll("/+$", "") + "/vitals-test-" + what + "-" + Native.getpid();
    }

    static void testStatAndCpuSplit() {
        long[][] cores = new long[4][Parse.TICKS];
        Parse.Stat st = Parse.parseStat(STAT, cores);
        eq(2, st.ncores);
        eq(1000L, st.total[0]);
        eq(4242L, st.forks);
        eq(3L, st.procsRunning);
        long[] later = st.total.clone();
        later[0] += 60;
        later[2] += 20;
        later[3] += 100;
        later[4] += 20;
        Parse.CpuSplit s = Parse.cpuSplit(st.total, later);
        check(near(40, s.busy(), 1e-9) && near(30, s.usr(), 1e-9) && near(10, s.iow(), 1e-9), "split");
        check(Parse.cpuSplit(st.total, st.total) == null, "no delta");
        eq(s.busy(), Parse.cpuBusy(st.total, later));
        check(Double.isNaN(Parse.cpuBusy(st.total, st.total)), "busy nan");
    }

    static void testMeminfo() {
        Parse.MemInfo m = Parse.parseMeminfo("MemTotal:       65000000 kB\nMemFree:         1000000 kB\nMemAvailable:   30000000 kB\n"
                + "Buffers:          100000 kB\nCached:         20000000 kB\nSwapCached:            0 kB\nSReclaimable:     500000 kB\n"
                + "SwapTotal:       8000000 kB\nSwapFree:        7000000 kB\nSUnreclaim:       300000 kB\nKernelStack:       20000 kB\n"
                + "PageTables:        60000 kB\nPercpu:            10000 kB\n");
        eq(390000L, m.wired());
        eq(65000000L, m.total);
        eq(30000000L, m.available);
        eq(500000L, m.sreclaimable);
        eq(7000000L, m.swapFree);
    }

    static void testPressureVmstatArcMmLoad() {
        Parse.Pressure p = Parse.parsePressure("some avg10=1.50 avg60=0.80 avg300=0.10 total=123456\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=789\n");
        eq(123456L, p.someUs);
        eq(789L, p.fullUs);
        check(near(1.5, p.someAvg10, 1e-9), "avg10");
        check(Parse.parsePressure("some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n").fullUs == null, "cpu only");
        eq(20L, Parse.parseVmstat("nr_free_pages 1\npswpin 10\npswpout 20\npgmajfault 30\n").pswpout);
        Parse.Arc a = Parse.parseArcstats("13 1 0x01 123 33456 1234 5678\nname                            type data\n"
                + "hits                            4    1000\nmisses                          4    10\nsize                            4    2147483648\n");
        eq(2147483648L, a.size);
        eq(10L, a.misses);
        eq(4096L, Parse.parseMmStat("4096 1024 2048 0 2048 0 0 0 0\n")[0]);
        check(near(2.5, Parse.parseLoad1("2.50 1.00 0.50 2/300 1234\n"), 1e-9), "load1");
        check(near(0.5, Parse.parseLoad("2.50 1.00 0.50 2/300 1234\n")[2], 1e-9), "load15");
        eq(1700000000L, Parse.parseBtime("cpu 1 2 3\nbtime 1700000000\nprocesses 5\n"));
        check(near(3000, Parse.parseCpuinfoMhz("processor\t: 0\ncpu MHz\t\t: 2000.000\nprocessor\t: 1\ncpu MHz\t\t: 4000.000\n"), 1e-9), "mhz");
        eq(7L, Parse.coreLabel("Core 7\n"));
        eq(-1L, Parse.coreLabel("Package id 0\n"));
    }

    static void testDiskstatsAndNetdev() {
        Parse.DiskIter d = Parse.diskstats(" 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0\n"
                + "   8       0 sda 1 2 3\n   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0\n");
        Parse.Disk a = d.next();
        eq("nvme0n1", a.name());
        eq(2048L, a.rdSectors());
        eq(4096L, a.wrSectors());
        eq(700L, a.ioMs());
        eq("sdb", d.next().name());
        check(d.next() == null, "end");
        Parse.NetIter n = Parse.netdev("Inter-|   Receive                                                |  Transmit\n"
                + " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n"
                + "    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0\n  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0\n");
        eq("lo", n.next().name());
        Parse.Net e = n.next();
        eq("eth0", e.name());
        eq(7000L, e.tx());
    }

    static void testCgroupFiles() {
        eq(1500L, Parse.parseCpuStat("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n").usageUs);
        long[] io = Parse.parseIoStat("259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n8:0 rbytes=1 wbytes=2\n");
        eq(101L, io[0]);
        eq(202L, io[1]);
        eq("/user.slice/x.scope", Parse.cgroupV2Path("0::/user.slice/x.scope\n"));
    }

    static void testSigAndGpuMetrics() {
        eq(1200.0, Parse.sig(1234, 2));
        eq(7.0, Parse.sig(7.2, 2));
        eq(0.0, Parse.sig(-1, 2));
        byte[] b = new byte[80];
        b[2] = 2;
        b[40] = 15;
        b[42] = (byte) (6000 & 0xff);
        b[43] = (byte) (6000 >> 8);
        b[44] = (byte) (4000 & 0xff);
        b[45] = (byte) (4000 >> 8);
        b[46] = (byte) 0xff;
        b[47] = (byte) 0xff;
        Parse.ApuSplit s = Parse.parseGpuMetricsV2(b, b.length);
        check(near(6, s.cpu(), 1e-9), "cpu");
        check(Double.isNaN(s.gfx()), "gfx null");
        eq(15.0, s.socket());
    }

    static void testSaturatingSums() {
        long[] io = Parse.parseIoStat("8:0 rbytes=18446744073709551615 wbytes=1\n8:16 rbytes=5 wbytes=2\n");
        eq(-1L, io[0]);
        eq(3L, io[1]);
        Parse.MemInfo m = new Parse.MemInfo();
        m.sunreclaim = -1L;
        m.percpu = 10;
        eq(-1L, m.wired());
    }

    static void testWrapDelta() {
        eq(5L, Parse.wrapDelta(15, 10, 100));
        eq(15L, Parse.wrapDelta(5, 90, 100));
        eq(0L, Parse.wrapDelta(5, 90, 0));
        eq(0L, Parse.wrapDelta(5, 500, 100));
    }

    static void testReadCpuTopo() {
        String root = tmpRoot("topo");
        Sys.mkdirp(root + "/cpu0/topology");
        try {
            Sys.writeAtomic(root + "/cpu0/topology", "core_id", Sys.bytes("3\n"), 2);
            Sys.writeAtomic(root + "/cpu0/topology", "physical_package_id", Sys.bytes("1\n"), 2);
            long[] t = Parse.readCpuTopo(root, 0);
            eq(3L, t[0]);
            eq(1L, t[1]);
            check(Parse.readCpuTopo(root, 1) == null, "absent cpu");
        } finally {
            Sys.unlink(root + "/cpu0/topology/core_id");
            Sys.unlink(root + "/cpu0/topology/physical_package_id");
            Sys.unlink(root + "/cpu0/topology");
            Sys.unlink(root + "/cpu0");
            Sys.unlink(root);
        }
    }

    static void testRawFdHelpers() {
        String root = tmpRoot("fd");
        Sys.mkdirp(root);
        try {
            byte[] big = new byte[300_000];
            for (int i = 0; i < big.length; i++) big[i] = (byte) ('a' + i % 26);
            Sys.writeAtomic(root, "big", big, big.length);
            int fd = Parse.openRead(root + "/big");
            check(fd >= 0, "open");
            eq(300_000, Parse.preadAll(fd, 1 << 20).length());
            eq(100, Parse.preadAll(fd, 100).length());
            eq("abc", Parse.preadOnce(fd, 3));
            Parse.close(fd);
            eq("abcd", Parse.readSmall(root + "/big", 4));
            check(Parse.readSmall(root + "/nope", 4) == null, "missing");
            check(Parse.exists(root + "/big") && !Parse.exists(root + "/nope"), "exists");
        } finally {
            Sys.unlink(root + "/big");
            Sys.unlink(root);
        }
    }

    static void testLinesTrailingEmpty() {
        Parse.Lines l = Parse.lines("a\n");
        eq("a", l.next());
        eq("", l.next());
        check(l.next() == null, "end");
    }
}
