package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.util.ArrayList;
import java.util.List;
import vitals.Term.Screen;

/** fleet.zig tests. */
public final class FleetTest {
    private FleetTest() {}

    static Fleet fleet(String... nameAddr) {
        List<Config.Host> hs = new ArrayList<>();
        for (int i = 0; i < nameAddr.length; i += 2) hs.add(new Config.Host(nameAddr[i], nameAddr[i + 1]));
        return new Fleet(hs);
    }

    static void fakeHost(Fleet f, int i, char kind) {
        Fleet.Host h = f.hosts[i];
        if (kind == 'x') {
            h.state = Fleet.State.DOWN;
            h.reconnectAtNs = Sys.monoNs() + 4 * Fleet.NS_PER_S;
            return;
        }
        String[] names = {"cpu", "load1", "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app", "mem.wired", "mem.comp",
            "mem.cache", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "g0.pl", "p.pkg", "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx"};
        h.dir.reset(names.length);
        for (int k = 0; k < names.length; k++) {
            h.dir.set(k, names[k], 1);
            h.dir.vals[k] = 5 + (k * 37) % 90;
        }
        h.dir.vals[3] = 64000;
        h.info.set(kind == 'g'
                ? "host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
                : "host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n");
        h.have = true;
        h.liveSeen = true;
        h.state = Fleet.State.LIVE;
        h.lastFrameNs = Sys.monoNs();
        for (int k = 0; k < 300; k++) Fleet.pushHist(h);
    }

    static void testLayoutStaysInsideTheScreen() {
        Fleet f = fleet("local", "/nonexistent", "gpu-box", "127.0.0.1:1", "nas", "127.0.0.1:2", "away", "127.0.0.1:3");
        fakeHost(f, 0, 'g');
        fakeHost(f, 1, 'g');
        f.hosts[1].info.set("host=gpu-box2\ngpu.g0=RTX 3090\n");
        fakeHost(f, 2, 'n');
        fakeHost(f, 3, 'x');
        Screen s = new Screen();
        int[][] sizes = {{200, 55}, {120, 40}, {80, 24}, {40, 60}, {60, 40}, {30, 20}, {20, 5}, {160, 12}, {100, 10}};
        for (int[] sz : sizes) {
            s.resize(sz[0], sz[1]);
            s.clear();
            s.clipped = 0;
            Fleet.draw(f, s, "", null);
            check(s.clipped == 0, "fleet clipped at " + sz[0] + "x" + sz[1] + ": " + s.clipped);
        }
    }

    // ---------------------------------------------------------------- feeding frames

    /** A connected loopback pair: [client, server side]. */
    static SocketChannel[] pair() throws Exception {
        try (ServerSocketChannel ss = ServerSocketChannel.open()) {
            ss.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
            SocketChannel a = SocketChannel.open(ss.getLocalAddress());
            SocketChannel b = ss.accept();
            return new SocketChannel[] {a, b};
        }
    }

    static final List<SocketChannel> PEERS = new ArrayList<>();
    static final java.util.IdentityHashMap<Proto.Conn, SocketChannel> PEER_OF = new java.util.IdentityHashMap<>();

    record Fr(int ty, byte[] p) {
        static Fr of(int ty, String p) { return new Fr(ty, Sys.bytes(p)); }
    }

    /** Frames arrive on the host's connection (a loopback pair), then drain. */
    static void feedHost(Fleet f, Fleet.Host h, Fr... frames) throws Exception {
        if (h.conn == null) {
            SocketChannel[] p = pair();
            PEERS.add(p[1]);
            h.conn = new Proto.Conn(p[0]);
            PEER_OF.put(h.conn, p[1]);
        }
        SocketChannel peer = PEER_OF.get(h.conn);
        Codec.Buf b = new Codec.Buf();
        for (Fr fr : frames) {
            b.u32(fr.p().length + 1);
            b.byte_(fr.ty());
            b.bytes(fr.p());
        }
        ByteBuffer bb = ByteBuffer.wrap(b.a, 0, b.n);
        while (bb.hasRemaining()) peer.write(bb);
        long until = Sys.monoNs() + 5 * Fleet.NS_PER_S;
        while (h.conn.buffered() < b.n && Sys.monoNs() < until) {
            try {
                h.conn.fill(100);
            } catch (VErr e) { /* timeout: again */ }
        }
        f.drain(h);
    }

    static void dropConns(Fleet f) throws Exception {
        for (Fleet.Host h : f.hosts) {
            if (h.conn != null) h.conn.close();
            h.conn = null;
        }
        for (SocketChannel p : PEERS) p.close();
        PEERS.clear();
        PEER_OF.clear();
    }

    static byte[] liveFrame() {
        Codec.Buf l = new Codec.Buf();
        l.i64(1);
        l.u16(0);
        return l.toArray();
    }

    static void testDuplicateMidDrainStopsReading() throws Exception {
        Fleet f = fleet("local", "/x", "mac", "/y");
        try {
            f.hosts[0].info.set("host=mac\n");
            byte[] live = liveFrame();
            feedHost(f, f.hosts[1], Fr.of('I', "host=mac\n"), new Fr('L', live), new Fr('L', live));
            check(f.hosts[1].dup && f.hosts[1].conn == null && !f.hosts[1].have, "dup closes and stops reading");
        } finally {
            dropConns(f);
        }
    }

    static void testHostileAndTruncatedFrames() throws Exception {
        String many = Sys.repeat(Sys.u("hé"), 10);
        Fleet f = fleet("local", "/x", many, "/y");
        try {
            Fleet.Host h = f.hosts[0];
            String[] names = {"cpu", "n.rx", "n.tx", "d.u", "g0.u", "g0.pw", "t.cpu", "mem.total", "mem.used", "load1"};
            Codec.Buf d = new Codec.Buf();
            d.u32(1);
            d.u16(names.length);
            for (String n : names) {
                Proto.str16(d, n);
                d.u32(1);
            }
            Codec.Buf l = new Codec.Buf();
            l.i64(Long.MAX_VALUE);
            l.u16(names.length);
            for (int i = 0; i < names.length; i++) l.i32(i % 2 == 0 ? Integer.MAX_VALUE : Integer.MIN_VALUE + 1);
            String info = "host=" + Sys.repeat(Sys.u("€"), 9) + "\nint=1\ninterval=1e300\ngpu.=x\ngpu.g0=G\nif.=ether\ncpu="
                    + Sys.repeat(Sys.u("€"), 13) + "\n";
            feedHost(f, h, Fr.of('I', info), new Fr('D', d.toArray()), new Fr('L', l.toArray()));
            eq(3600L, h.intervalS);
            Screen s = new Screen();
            for (int[] sz : new int[][] {{120, 40}, {50, 20}, {23, 9}}) {
                s.resize(sz[0], sz[1]);
                s.clear();
                Fleet.draw(f, s, "", null);
            }
            // a cut directory keeps only whole entries
            byte[] da = d.toArray();
            for (int cut = 1; cut < da.length; cut++) {
                feedHost(f, h, new Fr('D', java.util.Arrays.copyOf(da, cut)), new Fr('L', l.toArray()));
                for (int i = 0; i < h.dir.n; i++) check(h.dir.names[i] != null, "whole entries only");
                s.clear();
                Fleet.draw(f, s, "", null);
            }
        } finally {
            dropConns(f);
        }
    }

    static void testTopNameCutOnCharBoundary() throws Exception {
        Fleet f = fleet("local", "/x");
        try {
            Fleet.Host h = f.hosts[0];
            String[][] cases = {
                {Sys.repeat(Sys.u("Ä"), 20), Sys.repeat(Sys.u("Ä"), 16)},
                {Sys.repeat(Sys.u("€"), 20), Sys.repeat(Sys.u("€"), 10)},
                {Sys.repeat(Sys.u("😀"), 9), Sys.repeat(Sys.u("😀"), 8)},
                {Sys.repeat("a", 40), Sys.repeat("a", 32)},
                {Sys.repeat("x", 31) + Sys.u("Ä"), Sys.repeat("x", 31)},
                {Sys.u("short Ä"), Sys.u("short Ä")},
            };
            for (String[] cs : cases) {
                String p = "sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t" + cs[0] + "\t\n";
                feedHost(f, h, Fr.of('P', p));
                eq(cs[1], h.topName);
            }
        } finally {
            dropConns(f);
        }
    }

    static void testDuplicatesIndependentOfOrder() throws Exception {
        int[][] orders = {{0, 1, 2}, {1, 0, 2}, {2, 1, 0}, {1, 2, 0}};
        for (int[] order : orders) {
            Fleet f = fleet("local", "/x", "mac", "/y", "other", "/z");
            try {
                String[] names = {"host=mac\n", "host=mac\n", "host=gpu-box\n"};
                for (int i : order) feedHost(f, f.hosts[i], Fr.of('I', names[i]));
                check(!f.hosts[0].dup && f.hosts[1].dup && !f.hosts[2].dup, "dups by table order");
                check(f.hosts[1].conn == null, "dup connection closed");
            } finally {
                dropConns(f);
            }
        }
    }

    static void testHidesSameNameAsEarlier() {
        Fleet f = fleet("local", "/x", "mac", "/y");
        f.hosts[0].info.set("host=mac\n");
        f.hosts[1].info.set("host=mac\n");
        f.markDups();
        check(!f.hosts[0].dup && f.hosts[1].dup, "later entry hidden");
    }

    static void testReconnectedNotLiveBeforeFirstFrame() throws Exception {
        Fleet f = fleet("gpu-box", "127.0.0.1:1");
        fakeHost(f, 0, 'g');
        Fleet.Host h = f.hosts[0];
        eq("live", Fleet.stateLabel(h).t());
        SocketChannel[] p = pair();
        try {
            f.lost(h);
            f.established(h, p[0]);
            Fleet.StateLabel sl = Fleet.stateLabel(h);
            check(!sl.t().equals("live"), "not live yet");
            check(sl.warn(), "warns");
            byte[] live = liveFrame();
            Fleet.onLive(h, new Codec.Reader(live));
            eq("live", Fleet.stateLabel(h).t());
        } finally {
            f.close();
            p[1].close();
        }
    }

    static void testTriesEveryAddress() throws Exception {
        try (ServerSocketChannel lfd = ServerSocketChannel.open()) {
            lfd.bind(new InetSocketAddress(InetAddress.getByName("127.0.0.1"), 0), 4);
            int port = ((InetSocketAddress) lfd.getLocalAddress()).getPort();
            Fleet f = fleet("x", "localhost:1");
            f.open_ = true;
            Fleet.Host h = f.hosts[0];
            h.nAddrs = 2;
            h.addrs[0] = new InetSocketAddress(InetAddress.getByName("::1"), port);
            h.addrs[1] = new InetSocketAddress(InetAddress.getByName("127.0.0.1"), port);
            h.addrI = 0;
            h.state = Fleet.State.CONNECTING;
            f.connectNext(h);
            long until = Sys.monoNs() + 3 * Fleet.NS_PER_S;
            try (Selector sel = Selector.open()) {
                while (h.conn == null && h.state != Fleet.State.DOWN && Sys.monoNs() < until) {
                    int n = f.register(sel);
                    if (n == 0) break;
                    sel.select(100);
                    f.handle(sel);
                }
            }
            check(h.conn != null, "connected");
            eq(Fleet.State.LIVE, h.state);
            eq(1, h.addrI);
            f.close();
        }
    }

    static void testLookupsOffTheUiThread() throws Exception {
        Fleet f = fleet("a", "127.0.0.1:1", "b", "127.0.0.1:2");
        f.open();
        long until = Sys.monoNs() + 5 * Fleet.NS_PER_S;
        try (Selector sel = Selector.open()) {
            while ((f.hosts[0].state != Fleet.State.DOWN || f.hosts[1].state != Fleet.State.DOWN) && Sys.monoNs() < until) {
                f.register(sel);
                sel.select(20);
                f.handle(sel);
                f.tick();
            }
        }
        // port 1 and 2 on localhost refuse: both down, lookups dropped
        eq(Fleet.State.DOWN, f.hosts[0].state);
        check(f.hosts[0].res == null, "lookup taken");
        // closing with a lookup in flight abandons it
        f.hosts[1].reconnectAtNs = 1;
        f.tick();
        f.close();
        check(f.hosts[1].res == null, "lookup abandoned");
    }

    static String screenLine(Screen s, int y) {
        StringBuilder b = new StringBuilder();
        for (int x = 0; x < s.w; x++) b.appendCodePoint(s.ch[y * s.w + x]);
        return b.toString();
    }

    static void testScrollMath() {
        int[][] sizes = {{40, 80}, {80, 24}, {120, 40}, {200, 60}, {50, 100}, {60, 40}, {100, 10}, {30, 5}};
        for (int n : new int[] {1, 16, 40, 100}) {
            for (int[] sz : sizes) {
                Fleet.Grid g0 = Fleet.gridFor(sz[0], sz[1], n, 0);
                check(g0.vis >= 1 && g0.vis <= g0.rows, "vis in range");
                check(g0.rows * g0.cols >= n && (g0.rows - 1) * g0.cols < n, "rows hold n");
                int sum = 0;
                for (int r = 0; r < g0.vis; r++) sum += g0.rowH(r);
                eq(g0.avail, sum);
                if (g0.scrolls()) {
                    if (g0.avail >= Fleet.CARD_MIN) check(g0.rowH(g0.vis - 1) >= Fleet.CARD_MIN, "card_min");
                    check(g0.footer, "footer");
                    eq(0, g0.above());
                    check(g0.below(n) > 0, "below");
                    Fleet.Grid ge = Fleet.gridFor(sz[0], sz[1], n, 1 << 20);
                    eq(ge.rows - ge.vis, ge.first);
                    eq(0, ge.below(n));
                    check(ge.above() > 0, "above");
                    for (int sc = 0; sc < ge.first + 1; sc++) {
                        Fleet.Grid g = Fleet.gridFor(sz[0], sz[1], n, sc);
                        int shown = Math.min(n, (g.first + g.vis) * g.cols) - g.first * g.cols;
                        eq(n, g.above() + shown + g.below(n));
                    }
                } else {
                    eq(0, g0.below(n));
                    if (g0.avail >= Fleet.CARD_MIN * g0.rows) check(g0.rowH(g0.vis - 1) >= Fleet.CARD_MIN, "card_min");
                }
            }
        }
        check(!Fleet.gridFor(80, 24, 1, 0).scrolls(), "one host");
        check(!Fleet.gridFor(200, 60, 16, 0).scrolls(), "16 hosts");
        Fleet.Grid g = Fleet.gridFor(80, 24, 100, 0);
        eq(1, g.cols);
        eq(4, g.vis);
        eq(96, Fleet.gridFor(80, 24, 100, 99).first);
        eq(2, Fleet.gridFor(200, 60, 100, 0).cols);
    }

    static void testScrollsPast16Hosts() {
        for (int n : new int[] {1, 16, 40, 100}) {
            List<Config.Host> hs = new ArrayList<>();
            for (int i = 0; i < n; i++) hs.add(new Config.Host("h" + i, "/nonexistent"));
            Fleet f = new Fleet(hs);
            eq(0, f.extra);
            for (int i = 0; i < n; i++) fakeHost(f, i, i % 3 == 0 ? 'g' : i % 3 == 1 ? 'n' : 'x');
            Screen s = new Screen();
            for (int[] sz : new int[][] {{40, 80}, {80, 24}, {120, 40}, {200, 60}}) {
                s.resize(sz[0], sz[1]);
                f.scroll = 0;
                for (int sc = 0;; sc++) {
                    f.scroll = sc;
                    s.clear();
                    s.clipped = 0;
                    Tui.Hits hits = new Tui.Hits();
                    Fleet.draw(f, s, "", hits);
                    eq(0L, s.clipped);
                    Fleet.Grid g = f.grid;
                    String foot = screenLine(s, s.h - 1);
                    eq(g.above() > 0, foot.contains("▲"));
                    eq(g.below(n) > 0, foot.contains("▼"));
                    check(!foot.contains("not shown"), "no 'not shown'");
                    eq(Tui.Act.host(g.first * g.cols), hits.at(1, 1));
                    if (g.below(n) > 0) check(hits.has(Tui.Act.nav(Tui.NAV_PAGE_DOWN)), "page down hit");
                    if (g.above() > 0) check(hits.has(Tui.Act.nav(Tui.NAV_PAGE_UP)), "page up hit");
                    eq(foot.contains("f host view"), hits.has(Tui.Act.key('f')));
                    if (sc >= g.first && sc > 0 || !g.scrolls()) break;
                }
                if (n == 100) check(f.grid.scrolls(), "100 hosts scroll");
            }
        }
    }

    static void testFooterCountsHostsPastTheCap() {
        int n = Fleet.MAX_HOSTS + 4;
        List<Config.Host> hs = new ArrayList<>();
        for (int i = 0; i < n; i++) hs.add(new Config.Host("h", "/nonexistent"));
        Fleet f = new Fleet(hs);
        eq(4, f.extra);
        Screen s = new Screen();
        s.resize(200, 60);
        s.clear();
        Fleet.draw(f, s, "", null);
        check(screenLine(s, s.h - 1).contains("+4 not shown"), "footer counts the rest");
    }
}
