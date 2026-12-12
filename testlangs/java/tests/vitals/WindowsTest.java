package vitals;

import java.nio.ByteBuffer;
import java.nio.channels.SocketChannel;
import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** Unit and live host tests for the native Windows collector, IPC and procs. */
public final class WindowsTest {
    private WindowsTest() {}

    static void testNetNameAndDamp() {
        eq("ethernet-2", CollectWindows.netName("Ethernet 2"));
        eq("wi-fi", CollectWindows.netName("Wi-Fi"));
        eq("vethernet-wsl-hyper-v-firewall", CollectWindows.netName("vEthernet (WSL (Hyper-V firewall))"));
        double[] l = {0.0, 0.0, 0.0};
        for (int i = 0; i < 60; i++) CollectWindows.damp(l, 4.0, 1.0);
        check(Math.abs(l[0] - 4.0 * (1.0 - Math.exp(-1.0))) < 1e-9, "load1 damp");
        check(l[0] > l[1] && l[1] > l[2], "load ordering");
    }

    static void testPipeNamesAndLocalAddr() {
        eq("\\\\.\\pipe\\bedside-x", WinPipe.pipeName("\\\\.\\pipe\\bedside-x"));
        eq("\\\\.\\PIPE\\Other", WinPipe.pipeName("\\\\.\\PIPE\\Other"));
        eq("\\\\.\\pipe\\vitals-java-C--Users-me-sock", WinPipe.pipeName("C:\\Users\\me\\sock"));
        eq("\\\\.\\pipe\\vitals-java--tmp-x-sock", WinPipe.pipeName("/tmp/x/sock"));
        check(WinPipe.isLocalAddr("\\\\.\\pipe\\test"), "pipe is local");
        check(WinPipe.isLocalAddr("C:\\Temp\\sock"), "drive path is local");
        check(WinPipe.isLocalAddr("/tmp/sock"), "unix path is local");
        check(!WinPipe.isLocalAddr("127.0.0.1:7788"), "tcp is not local");
        check(!WinPipe.isLocalAddr("myhost:7788"), "host:port is not local");
    }

    static void testCollectWindowsLive() {
        if (!Sys.IS_WINDOWS) return;
        Series.Registry reg = new Series.Registry();
        Collector col = Collector.create(reg);
        try {
            Series.Sample s = new Series.Sample();
            for (int i = 0; i < 2; i++) {
                s.reset(reg.count(), Sys.now());
                col.sample(s);
                if (i == 0) Sys.sleepMs(200);
            }
            int cpuId = reg.find("cpu");
            int memId = reg.find("mem.total");
            int loadId = reg.find("load1");
            check(cpuId >= 0 && s.get(cpuId) != Codec.MISSING, "cpu sampled");
            check(memId >= 0 && s.get(memId) > 0, "mem.total > 0");
            check(loadId >= 0 && s.get(loadId) != Codec.MISSING, "load1 sampled");
            Codec.Buf info = new Codec.Buf();
            col.info(info);
            String txt = info.string();
            check(txt.contains("os=windows\n"), "os=windows in info");
            check(txt.contains("cores="), "cores in info");
            check(txt.contains("fs."), "fixed drives in info");
        } finally {
            col.close();
        }
    }

    static void testWinPipeRoundTrip() throws Exception {
        if (!Sys.IS_WINDOWS) return;
        String name = "\\\\.\\pipe\\vitals-java-test-" + Native.getpid() + "-" + (Sys.monoNs() & 0xfffffffL);
        WinPipe.Listener l = WinPipe.Listener.bind(name);
        try {
            boolean dup = false;
            try {
                WinPipe.Listener l2 = WinPipe.Listener.bind(name);
                l2.close();
            } catch (VErr e) {
                dup = e.name.equals("AlreadyRunning");
            }
            check(dup, "second bind on same pipe must fail with AlreadyRunning");

            try (SocketChannel client = WinPipe.connect(name)) {
                ByteBuffer out = ByteBuffer.wrap(Sys.bytes("ping"));
                while (out.hasRemaining()) client.write(out);

                SocketChannel srv = null;
                for (int i = 0; i < 100 && srv == null; i++) {
                    srv = l.accept();
                    if (srv == null) Sys.sleepMs(10);
                }
                check(srv != null, "server accepted client");
                try (SocketChannel s = srv) {
                    ByteBuffer in = ByteBuffer.allocate(4);
                    while (in.hasRemaining()) {
                        if (s.read(in) < 0) break;
                    }
                    eq("ping", Sys.str(in.array(), 0, 4));
                    ByteBuffer rep = ByteBuffer.wrap(Sys.bytes("pong"));
                    while (rep.hasRemaining()) s.write(rep);
                }
                ByteBuffer cin = ByteBuffer.allocate(4);
                while (cin.hasRemaining()) {
                    if (client.read(cin) < 0) break;
                }
                eq("pong", Sys.str(cin.array(), 0, 4));
            }
        } finally {
            l.close();
        }
    }

    static void testProcsWindowsLive() {
        if (!Sys.IS_WINDOWS) return;
        Procs.Scanner sc = new Procs.Scanner();
        try {
            sc.scan(Sys.monoNs(), Double.NaN);
            check(sc.list.size() > 10, "process list populated");
        } finally {
            sc.close();
        }
    }
}
