package vitals;

import java.util.Arrays;
import java.util.List;
import java.util.Random;
import vitals.Tui.App;

/** tui_hostile_test.zig: hostile frames never crash the client. */
public final class HostileTest {
    private HostileTest() {}

    record F(int ty, byte[] p) {}

    static byte[] dirFrame(String[] names) {
        Codec.Buf b = new Codec.Buf();
        b.u32(1);
        b.u16(names.length);
        for (String n : names) {
            Proto.str16(b, n);
            b.u32(1);
        }
        return b.toArray();
    }

    static byte[] liveFrame(long t, int[] vals) {
        Codec.Buf b = new Codec.Buf();
        b.i64(t);
        b.u16(vals.length);
        for (int v : vals) b.i32(v);
        return b.toArray();
    }

    static byte[] resultFrame(String[] names, long start, int nb, long step, long v) {
        Store.Result res = Store.newResult(List.of(names), 0, nb * step, step, "raw");
        res.start = start;
        for (Store.SeriesResult s : res.series) for (int k = 0; k < s.nb(); k++) s.addRaw(k, v);
        Codec.Buf fb = new Codec.Buf();
        Proto.encodeResult(fb, res);
        return Arrays.copyOfRange(fb.a, 5, fb.n);
    }

    static void feed(App app, F... frames) {
        for (F f : frames) app.dispatch(new Proto.Frame(f.ty(), f.p(), 0, f.p().length));
    }

    static void drawAll(App app, int[][] sizes) {
        int[] modes = {Tui.LIVE, Tui.H1, Tui.MO1};
        for (int[] sz : sizes) {
            app.scr.resize(sz[0], sz[1]);
            for (int sty : new int[] {Tui.BTOP, Tui.CLASSIC}) {
                for (boolean jobs : new boolean[] {false, true}) {
                    for (int m : modes) {
                        app.style = sty;
                        app.showJobs = jobs;
                        app.mode = m;
                        app.scr.clear();
                        app.draw();
                    }
                }
            }
        }
        app.mode = Tui.LIVE;
    }

    static final String[] HOSTILE_NAMES = {
        "cpu", "mem.used", "mem.total", "n.rx", "n.tx", "n.rxtot", "n.txtot", "d.u", "d.r", "d.w",
        "fs.size", "fs.used", "fs..size", "g0.thr", "g0.u", "g0.pw", "g0.t", "c.", "c.0", "c.99999999999",
        "", "n.", "d.", "p.sys", "p.cpu", "load1", "swap.total", "swap.used", "t.cpu", "Ã",
        "cpu.mhz", "n.eÃ©.rx", "d.â\u0082.u", "fs.Ã.size", "a0.u", "m0.u", "mem.avail",
    };

    static final String EU = "â\u0082¬";
    static final String HOSTILE_INFO = "host=h" + "Ã©".repeat(22) + "\n"
            + "os=linux\njobs=1\ninterval=1e300\nboot=-1e300\ncores=12\ncores.e=99\ngpu.=x\ngpu.g0=" + EU.repeat(24) + "\n"
            + "cpu=" + EU.repeat(23) + "\n"
            + "if.=ether\nif.eÃ©=ether\nfs.size.dev=d\nfs..dev=,,\nnote.rapl=x\n";

    static final String HOSTILE_JOBS = "{\"live\":[{\"label\":\"a\",\"lease\":\"L\",\"wall\":1e300,\"res_cores\":-5,\"spark\":[-1,-1e30,1e30,0,5,-0.5],\"now\":{\"cpu\":-1e300,\"mem\":1e300,\"vram\":-1,\"sm\":1e300,\"w\":-1e300}},\n"
            + " {\"label\":\"b\",\"wall\":-1e300,\"res_cores\":1e-300,\"spark\":[1e300,-1e300]}],\n"
            + " \"done\":[{\"label\":\"c\",\"end\":1e300,\"wall\":1e300},{\"label\":\"d\",\"end\":-1e300},{\"end\":9.3e18},{\"end\":-9.3e18},{\"end\":1e999}]}";

    public static void testHandpickedExtremes() {
        App app = BtopTest.fakeApp(false);
        byte[] bd = dirFrame(HOSTILE_NAMES);
        int[] vals = new int[HOSTILE_NAMES.length];
        for (int i = 0; i < vals.length; i++) vals[i] = switch (i % 4) {
            case 0 -> Integer.MAX_VALUE;
            case 1 -> Integer.MIN_VALUE + 1;
            case 2 -> -1;
            default -> 0;
        };
        byte[] bl = liveFrame(Long.MAX_VALUE, vals);
        byte[] bl2 = liveFrame(Long.MIN_VALUE, vals);
        feed(app, new F('I', Sys.bytes(HOSTILE_INFO)), new F('D', bd), new F('L', bl), new F('J', Sys.bytes(HOSTILE_JOBS)));
        int[][] sizes = {{200, 55}, {120, 40}, {80, 24}, {40, 12}};
        drawAll(app, sizes);
        feed(app, new F('L', bl2));
        long[] starts = {Long.MAX_VALUE - 100, Long.MIN_VALUE, -(1L << 61), 1L << 61, 0};
        for (long st : starts) {
            for (long step : new long[] {1, 0xffffffffL}) {
                feed(app, new F('R', resultFrame(HOSTILE_NAMES, st, 8, step, Integer.MAX_VALUE)));
                drawAll(app, Arrays.copyOfRange(sizes, 1, 3));
            }
        }
        for (int cut = 1; cut < bd.length; cut++) feed(app, new F('D', Arrays.copyOf(bd, cut)));
        drawAll(app, Arrays.copyOfRange(sizes, 2, 3));
    }

    public static void testFuzz() {
        App app = BtopTest.fakeApp(false);
        byte[] bd = dirFrame(Arrays.copyOf(app.dir.names, app.dir.n));
        byte[] bd2 = dirFrame(HOSTILE_NAMES);
        int[] lv = new int[app.dir.n];
        for (int i = 0; i < lv.length; i++) lv[i] = (int) app.dir.vals[i];
        byte[] bl = liveFrame(1_800_000_000L, lv);
        byte[] br = resultFrame(Arrays.copyOf(app.dir.names, 12), 1_800_000_000L, 16, 60, 50);
        String info = "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen\ncores=12\ncores.e=2\nboot=1700000000\ninterval=1\ngpu.g0=RTX\nif.eno1=ether\n";
        String jobs = "{\"live\":[{\"label\":\"a\",\"lease\":\"L\",\"wall\":100,\"res_cores\":4,\"spark\":[1,2,3],\"now\":{\"cpu\":2,\"mem\":100,\"w\":50}}],\"done\":[{\"label\":\"c\",\"end\":1800000000,\"wall\":60}]}";
        F[] base = {new F('D', bd), new F('D', bd2), new F('L', bl), new F('R', br), new F('I', Sys.bytes(info)), new F('I', Sys.bytes(HOSTILE_INFO)),
            new F('J', Sys.bytes(jobs)), new F('J', Sys.bytes(HOSTILE_JOBS))};
        Random rnd = new Random(0x5eed);
        int[][] sizes = {{160, 50}, {100, 30}, {60, 20}, {30, 10}};
        int[] modes = {Tui.LIVE, Tui.H1, Tui.D1};
        long[] ext = {0, -1L, 1L << 63, Long.MAX_VALUE, 0x80000000L, 0x7fffffffL, 0xffffL};
        for (int it = 0; it < 2500; it++) {
            F f = base[rnd.nextInt(base.length)];
            byte[] p = f.p().clone();
            int len = p.length;
            switch (rnd.nextInt(4)) {
                case 0 -> len = rnd.nextInt(len + 1);
                case 1 -> {
                    for (int k = 0, n = 1 + rnd.nextInt(8); k < n && len > 0; k++) p[rnd.nextInt(len)] ^= (byte) (1 << rnd.nextInt(8));
                }
                case 2 -> {
                    if (len >= 8) {
                        int at = rnd.nextInt(len - 7);
                        long v = ext[rnd.nextInt(ext.length)];
                        for (int k = 0; k < 8; k++) p[at + k] = (byte) (v >>> (8 * k));
                    }
                }
                default -> {
                    for (int k = 0, n = 1 + rnd.nextInt(4); k < n && len > 0; k++) p[rnd.nextInt(len)] = (byte) rnd.nextInt(256);
                }
            }
            feed(app, new F(f.ty(), Arrays.copyOf(p, len)));
            if (it % 5 == 0) {
                int[] sz = sizes[rnd.nextInt(sizes.length)];
                app.scr.resize(sz[0], sz[1]);
                app.style = rnd.nextBoolean() ? Tui.BTOP : Tui.CLASSIC;
                app.showJobs = rnd.nextInt(4) == 0;
                app.mode = modes[rnd.nextInt(modes.length)];
                app.scr.clear();
                app.draw();
            }
        }
        app.mode = Tui.LIVE;
    }
}
