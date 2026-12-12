package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.io.IOException;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.util.List;

/** proto.zig tests. */
final class ProtoTest {
    private ProtoTest() {}

    static void testResultFrameRoundTrip() {
        Store.Result res = Store.newResult(List.of("cpu", "mem.used"), 1000, 1060, 10, "raw");
        res.series[0].scale = 10;
        res.series[0].addRaw(0, 55);
        res.series[0].addRaw(0, 65);
        Codec.Buf b = new Codec.Buf();
        Proto.encodeResult(b, res);
        byte[] d = b.toArray();
        long n = Codec.le32(d, 0) & 0xffffffffL;
        eq(n + 4, (long) b.len());
        eq((int) 'R', d[4] & 0xff);
        Proto.RFrame f = Proto.decodeResult(d, 5, d.length - 5);
        eq(6L, f.nb);
        eq("raw", f.tier);
        Proto.RSeries cpu = f.find("cpu");
        eq(10L, cpu.scale());
        eq(2, cpu.n()[0]);
        eq(60, cpu.avg()[0]);
        eq(Proto.NONE, cpu.avg()[1]);
    }

    static void testResultEncodingSaturatesExtremeAveragesFromDisk() {
        // regression: a rollup mean near maxInt(i64) panicked @intFromFloat
        Store.Result res = Store.newResult(List.of("x"), 0, 60, 60, "1m");
        long big = Long.MAX_VALUE;
        res.series[0].addRollup(0, big, big, big, big);
        res.series[0].addRollup(0, big, big, big, big);
        Codec.Buf b = new Codec.Buf();
        Proto.encodeResult(b, res);
        byte[] d = b.toArray();
        Proto.RFrame f = Proto.decodeResult(d, 5, d.length - 5);
        eq(Integer.MAX_VALUE, f.series[0].avg()[0]);
        eq(Integer.MAX_VALUE, f.series[0].n()[0]);
    }

    static void testSendToADaemonThatClosedFirstFailsWithEpipeAndMarksTheConnectionLost() throws IOException {
        // regression: the TUI died of SIGPIPE when the daemon closed first.
        // Zig uses socketpair(); Java has none, so a listening socket in a temp dir.
        String dir = TestDirs.make("proto");
        try {
            UnixDomainSocketAddress addr = UnixDomainSocketAddress.of(dir + "/sock");
            Proto.Conn cn;
            try (ServerSocketChannel srv = ServerSocketChannel.open(StandardProtocolFamily.UNIX)) {
                srv.bind(addr);
                SocketChannel client = SocketChannel.open(addr);
                SocketChannel peer = srv.accept();
                peer.close();
                cn = new Proto.Conn(client);
            }
            try {
                byte[] frame = Sys.bytes("\u0001\u0000\u0000\u0000i");
                boolean failed = false;
                for (int tries = 0; tries < (Sys.IS_WINDOWS ? 20 : 1) && !failed; tries++) {
                    try {
                        cn.send(frame, 0, frame.length);
                        if (Sys.IS_WINDOWS) Sys.sleepMs(10);
                    } catch (VErr e) {
                        failed = true;
                    }
                }
                check(failed, "send to a closed peer must fail");
                check(cn.broken, "connection marked broken");
            } finally {
                cn.close();
            }
        } finally {
            TestDirs.remove(dir);
        }
    }
}
