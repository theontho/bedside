package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.io.File;
import java.nio.file.Files;
import java.util.Comparator;

/** Port of the procs.zig tests. */
public final class ProcsTest {
    private ProcsTest() {}

    static void near(double want, double got, double tol, String what) {
        check(Math.abs(want - got) <= tol, what + ": want " + want + " got " + got);
    }

    static void testParseStatHostileName() {
        String text = "4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 15400960 2468 18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n";
        Procs.StatFields st = Procs.parseStat(text);
        check(st != null, "parsed");
        eq("tmux: server (x) ", st.comm);
        eq((int) 'S', st.state);
        eq(1, st.ppid);
        eq(165L, st.ticks);
        eq(3L, st.threads);
        eq(99887766L, st.start);
        eq(2468L, st.rssPages);
        check(Procs.parseStat("12 (x) S 1 2") == null, "short");
        check(Procs.parseStat("garbage") == null, "garbage");
    }

    static void testParseIoStatusCmdline() {
        String io = "rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n";
        long[] v = Procs.parseIo(io);
        eq(4096L, v[0]);
        eq(8192L, v[1]);
        check(Procs.parseIo("rchar: 1\n") == null, "no io");
        eq(1000L, Procs.parseStatusUid("Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n"));
        eq("python3 -c print(1) ", Procs.cmdline("python3\0-c\0print(1)\t\0", 64));
        eq("", Procs.cmdline("", 64));
    }

    static void testProcArgsAndNettop() {
        String body = "/bin/zsh\0\0\0zsh\0-l\0HOME=/x\0";
        byte[] raw = new byte[4 + body.length()];
        raw[0] = 2;
        byte[] bb = Sys.bytes(body);
        System.arraycopy(bb, 0, raw, 4, bb.length);
        eq("zsh -l", Procs.procArgs2(raw, raw.length, 64));
        long[] e = Procs.parseNettopLine("com.apple.WebKi.8123,3141120,3747468,");
        eq(8123L, e[0]);
        eq(3141120L, e[1]);
        check(Procs.parseNettopLine(",bytes_in,bytes_out,") == null, "header line");
    }

    static Procs.Proc proc(int pid, float cpu, long mem) {
        Procs.Proc p = new Procs.Proc(pid);
        p.cpu = cpu;
        p.mem = mem;
        return p;
    }

    static void testTopN() {
        java.util.List<Procs.Proc> list = new java.util.ArrayList<>();
        Procs.Proc a = proc(10, 5, 300);
        a.rd = 10;
        a.wr = 0;
        a.watts = 0.5f;
        list.add(a);
        list.add(proc(11, 50, 100));
        Procs.Proc c = proc(12, Float.NaN, 900);
        c.rd = 0;
        c.wr = 1000;
        c.rx = 5;
        c.watts = 2;
        list.add(c);
        list.add(proc(13, 50, 200));
        Object[][] exp = {
            {Procs.Key.CPU, 11, 13}, {Procs.Key.MEM, 12, 10}, {Procs.Key.DISK, 12, 10},
            {Procs.Key.NET, 12, 10}, {Procs.Key.ENERGY, 12, 10},
        };
        for (Object[] e : exp) {
            int[] top = Procs.topN(list, (Procs.Key) e[0], 2);
            eq(2, top.length);
            eq(e[1], list.get(top[0]).pid);
            eq(e[2], list.get(top[1]).pid);
        }
        int[] all = Procs.topN(list, Procs.Key.CPU, 99);
        eq(12, list.get(all[3]).pid);
    }

    static void testPayloadRoundTrip() {
        Codec.Buf b = new Codec.Buf();
        b.str8("sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n");
        Procs.Proc p = new Procs.Proc(77);
        p.cpu = 12.34f;
        p.mem = 1L << 30;
        p.rd = 512;
        p.watts = 1.5f;
        p.setName("my\tproc");
        Procs.writeRow(b, p, "alice", "my proc --flag\twith tab");
        b.str8("88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n");
        Procs.Header hdr = new Procs.Header();
        Procs.Row[] rows = new Procs.Row[4];
        int n = Procs.parse(b.string(), hdr, rows);
        eq(2, n);
        eq(Procs.Key.MEM, hdr.sort);
        check(hdr.keys[Procs.Key.DISK.ordinal()] && !hdr.keys[Procs.Key.NET.ordinal()], "keys");
        check(hdr.energyEst, "est");
        eq(412L, hdr.procs);
        eq(3L, hdr.unreadable);
        eq(4.0, hdr.interval);
        eq(77, rows[0].pid);
        eq("alice", rows[0].user);
        near(12.3, rows[0].cpu, 0.001, "cpu");
        eq((double) (1L << 30), rows[0].mem);
        check(Double.isNaN(rows[0].wr) && Double.isNaN(rows[0].rx), "nulls");
        eq("my proc", rows[0].name);
        eq("my proc --flag with tab", rows[0].args);
        eq("sh", rows[1].name);
        check(Double.isNaN(rows[1].mem), "mem null");
        eq(0, Procs.parse("", hdr, rows));
        eq(0, Procs.parse("sort=bogus\n\nnot-a-pid\tx\n", hdr, rows));
        eq(Procs.Key.CPU, hdr.sort);
        // the exact row bytes
        Codec.Buf r = new Codec.Buf();
        Procs.writeRow(r, p, "alice", "a\tb");
        eq("77\talice\t12.3\t1073741824\t512\t-\t-\t-\t1.500\tmy proc\ta b\n", r.string());
    }

    static void testLiveScan() {
        Procs.Scanner s = new Procs.Scanner();
        try {
            s.scan(Sys.monoNs(), 10);
            Sys.sleepMs(50);
            s.scan(Sys.monoNs(), 10);
            check(!s.list.isEmpty(), "procs seen");
            int me = Native.getpid();
            boolean found = false;
            for (Procs.Proc p : s.list) {
                if (p.pid != me) continue;
                found = true;
                check(p.mem != Procs.NONE && p.mem > 0, "own mem");
                check(!Float.isNaN(p.cpu), "own cpu");
            }
            check(found, "own process found");
            Codec.Buf b = new Codec.Buf();
            s.write(b, new Procs.Opts(Procs.Key.MEM, 5, true));
            Procs.Header hdr = new Procs.Header();
            Procs.Row[] rows = new Procs.Row[8];
            int n = Procs.parse(b.string(), hdr, rows);
            check(n > 0 && n <= 5, "rows " + n);
            check(!rows[0].name.isEmpty(), "name");
            if (n > 1) check(rows[0].mem >= rows[1].mem, "sorted");
        } finally {
            s.close();
        }
    }

    static int held(Procs.Scanner s) {
        int h = 0;
        for (Procs.Prev v : s.prev.values()) {
            if (v.statFd >= 0) h++;
            if (v.ioFd >= 0) h++;
        }
        return h;
    }

    static void testLinuxKeepsStatFds() {
        if (!Sys.IS_LINUX) return;
        Procs.Scanner s = new Procs.Scanner();
        try {
            s.scan(Sys.monoNs(), Double.NaN);
            long n1 = s.openFds;
            check(n1 > 0 && n1 <= s.fdBudget, "fds kept " + n1);
            Sys.sleepMs(20);
            s.scan(Sys.monoNs(), 10);
            check(s.openFds <= n1 + 64, "no growth");
            eq(s.openFds, (long) held(s));
            s.reset();
            eq(0L, s.openFds);
        } finally {
            s.close();
        }
    }

    static void overwrite(String dir, String name, String data) throws Exception {
        new File(dir).mkdirs();
        // same inode: a kept fd reads the new content, as with /proc
        try (java.io.RandomAccessFile f = new java.io.RandomAccessFile(dir + "/" + name, "rw")) {
            f.setLength(0);
            f.write(Sys.bytes(data));
        }
    }

    static void fakeProc(String root, int pid, long ticks, long start, long rd) throws Exception {
        String dir = root + "/" + pid;
        overwrite(dir, "stat", pid + " (x y) S 1 1 1 0 -1 0 0 0 0 0 " + ticks + " 0 0 0 20 0 1 0 " + start + " 100 25 0\n");
        overwrite(dir, "io", "rchar: 1\nread_bytes: " + rd + "\nwrite_bytes: 0\n");
    }

    static void fakeStatOnly(String root, int pid) throws Exception {
        overwrite(root + "/" + pid, "stat", pid + " (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 " + pid + " 100 25 0\n");
    }

    static Procs.Proc find(Procs.Scanner s, int pid) {
        for (Procs.Proc p : s.list) if (p.pid == pid) return p;
        return null;
    }

    static void rmTree(File f) throws Exception {
        if (!f.exists()) return;
        try (var st = Files.walk(f.toPath())) {
            st.sorted(Comparator.reverseOrder()).forEach(p -> p.toFile().delete());
        }
    }

    static void testLinuxFakeProcRoot() throws Exception {
        if (!Sys.IS_LINUX) return;
        File rootF = Files.createTempDirectory("fakeproc").toFile();
        String root = rootF.getPath();
        Procs.Scanner s = null;
        try {
            fakeProc(root, 100, 1000, 77, 0);
            fakeProc(root, 200, 500, 88, 0);
            overwrite(root + "/300", "stat", "300 (noio) S 1 1 1 0 -1 0 0 0 0 0 9 0 0 0 20 0 1 0 99 100 25 0\n");
            s = new Procs.Scanner(root);
            long ms = 1_000_000L;
            s.scan(1000 * ms, 10);
            eq(3, s.list.size());
            check(Float.isNaN(find(s, 100).cpu), "first cpu null");
            eq(25 * s.page, find(s, 100).mem);
            eq(-1, s.prev.get(100).ioFd);
            check(s.prev.get(300).ioDenied, "300 denied");

            fakeProc(root, 100, 1050, 77, 4096);
            s.scan(3000 * ms, 10);
            Procs.Proc p = find(s, 100);
            near(25, p.cpu, 0.001, "cpu");
            eq(2048.0, p.rd);
            near(10, p.watts, 0.001, "watts");
            eq(0.0, find(s, 200).rd);
            check(Double.isNaN(find(s, 300).rd), "300 rd null");
            check(s.prev.get(100).ioFd >= 0, "io fd kept");

            fakeProc(root, 100, 1060, 77, 6096);
            s.scan(5000 * ms, 10);
            eq(1000.0, find(s, 100).rd);
            check(s.prev.get(100).ioFd >= 0, "io fd kept 2");

            fakeProc(root, 100, 3, 999, 50);
            s.scan(7000 * ms, 10);
            Procs.Proc q = find(s, 100);
            check(Float.isNaN(q.cpu) && Double.isNaN(q.rd) && Float.isNaN(q.watts), "reused pid: no rates");
            eq(-1, s.prev.get(100).ioFd);
            eq(s.openFds, (long) held(s));
            s.reset();
            eq(0L, s.openFds);
        } finally {
            if (s != null) s.close();
            rmTree(rootF);
        }
    }

    static void testScanPeriodAndPowerMean() {
        long S = Procs.PERIOD_SMALL_NS, L = Procs.PERIOD_LARGE_NS;
        eq(S, Procs.nextPeriod(S, 0));
        eq(S, Procs.nextPeriod(S, 1100));
        eq(L, Procs.nextPeriod(S, 1101));
        eq(L, Procs.nextPeriod(L, 1101));
        eq(L, Procs.nextPeriod(L, 1000));
        eq(L, Procs.nextPeriod(L, 900));
        eq(S, Procs.nextPeriod(L, 899));
        eq(S, Procs.nextPeriod(S, 1000));
        Procs.PowerMean m = new Procs.PowerMean();
        eq(7.0, m.take(7));
        check(Double.isNaN(m.take(Double.NaN)), "null");
        m.add(10);
        m.add(Double.NaN);
        m.add(20);
        eq(15.0, m.take(99));
        eq(99.0, m.take(99));
    }

    static void testLinuxFakeProcPeriod() throws Exception {
        if (!Sys.IS_LINUX) return;
        File rootF = Files.createTempDirectory("fakeproc-period").toFile();
        String root = rootF.getPath();
        Procs.Scanner s = null;
        try {
            fakeProc(root, 100, 1000, 77, 0);
            fakeProc(root, 200, 500, 88, 0);
            for (int i = 0; i < 1148; i++) fakeStatOnly(root, 1000 + i);
            s = new Procs.Scanner(root);
            long ms = 1_000_000L;
            eq(Procs.PERIOD_SMALL_NS, s.periodNs);
            s.scan(1000 * ms, 10);
            eq(1150, s.list.size());
            eq(Procs.PERIOD_LARGE_NS, s.periodNs);
            eq(Procs.PERIOD_SMALL_NS, s.periodNow());
            check(!s.due(2900 * ms, 0) && s.due(3000 * ms, 0), "due after first");
            s.scan(3000 * ms, 10);
            eq(Procs.PERIOD_LARGE_NS, s.periodNow());
            check(!s.due(6900 * ms, 0) && s.due(6900 * ms, 100 * ms) && s.due(7000 * ms, 0), "due slack");
            {
                Codec.Buf b = new Codec.Buf();
                s.write(b, new Procs.Opts(Procs.Key.CPU, 1, false));
                Procs.Header hdr = new Procs.Header();
                Procs.Row[] rows = new Procs.Row[1];
                Procs.parse(b.string(), hdr, rows);
                eq(4.0, hdr.interval);
                eq(1150L, hdr.procs);
            }
            fakeProc(root, 100, 1200, 77, 8192);
            fakeProc(root, 200, 700, 88, 0);
            s.scan(7000 * ms, 12);
            Procs.Proc p = find(s, 100);
            near(4, s.windowS, 1e-9, "window");
            near(50, p.cpu, 0.001, "cpu");
            eq(2048.0, p.rd);
            near(6, p.watts, 0.001, "watts");
            near(6, find(s, 200).watts, 0.001, "watts 200");
            eq(0.0f, find(s, 1000).cpu);
            for (int i = 948; i < 1148; i++) rmTree(new File(root + "/" + (1000 + i)));
            s.scan(11000 * ms, 10);
            eq(950, s.list.size());
            eq(Procs.PERIOD_LARGE_NS, s.periodNs);
            for (int i = 848; i < 948; i++) rmTree(new File(root + "/" + (1000 + i)));
            s.scan(15000 * ms, 10);
            eq(850, s.list.size());
            eq(Procs.PERIOD_SMALL_NS, s.periodNs);
            for (int i = 848; i < 1048; i++) fakeStatOnly(root, 1000 + i);
            s.scan(17000 * ms, 10);
            eq(1050, s.list.size());
            eq(Procs.PERIOD_SMALL_NS, s.periodNs);
            s.reset();
            check(s.due(17001 * ms, 0), "due after reset");
            eq(Procs.PERIOD_SMALL_NS, s.periodNow());
        } finally {
            if (s != null) s.close();
            rmTree(rootF);
        }
    }

    static void testKeyNames() {
        eq("energy", Procs.keyName(Procs.Key.ENERGY));
        eq(Procs.Key.NET, Procs.keyFromName("net"));
        check(Procs.keyFromName("bogus") == null, "unknown");
        eq(5, Procs.KEY_NAMES.length);
    }
}
