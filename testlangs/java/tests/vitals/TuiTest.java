package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import vitals.Tui.App;
import vitals.Tui.Key;
import vitals.Tui.Mouse;

/** tui.zig tests. */
public final class TuiTest {
    private TuiTest() {}

    static Key pk(String s) {
        return Tui.parseKey(Sys.u(s));
    }

    public static void testUcut() {
        eq("ab", Tui.ucut("abc", 2));
        String e = Sys.u("€");
        eq(e + e, Tui.ucut(e + e + e, 2));
        eq(e, Tui.ucut(e, 9));
        eq("a", Tui.ucut("aâ\u0082", 3));
    }

    public static void testZoomMode() {
        eq(Tui.MO1, Tui.zoomMode(4));
        eq(Tui.LIVE, Tui.zoomMode(0));
        check(Tui.zoomMode(5) < 0, "5");
        check(Tui.zoomMode(255) < 0, "255");
    }

    public static void testParseDumpSize() {
        int[] a = Tui.parseDumpSize("120x40");
        eq(120, a[0]);
        eq(40, a[1]);
        int[] z = Tui.parseDumpSize("0x0");
        eq(0, z[0]);
        for (String b : new String[] {"x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001"}) check(Tui.parseDumpSize(b) == null, b);
    }

    public static void testEscapeSequences() {
        eq((int) 'Q', pk("\u001bOQ").fin());
        eq(Tui.K_SS3, pk("\u001bOQ").kind());
        eq(3, pk("\u001bOQq").len());
        Key sr = pk("\u001b[1;2Cx");
        eq(6, sr.len());
        eq("1;2", sr.params());
        eq((int) 'C', sr.fin());
        eq(5, pk("\u001b[15~").len());
        eq(Tui.K_INCOMPLETE, pk("\u001b[1;").kind());
        eq(Tui.K_INCOMPLETE, pk("\u001bO").kind());
        eq(2, pk("\u001bq").len());
        eq(1, pk("\u001b\u001b[C").len());
        eq((int) 'q', pk("q").b());
    }

    public static void testFunctionKeysAreNotTheirBytes() {
        App app = BtopTest.fakeApp(false);
        app.hosts.add(new Config.Host("two", "/nonexistent-2"));
        app.hosts.add(new Config.Host("five", "/nonexistent-5"));
        int priv0 = Tui.privacy;
        try {
            for (String seq : new String[] {"\u001bOP", "\u001bOQ", "\u001bOS", "\u001b[1;2C", "\u001b[1;5C", "\u001b[15~", "\u001b[2~", "\u001b[1;2D"}) {
                app.onKeys(seq);
                eq(priv0, Tui.privacy);
                check(!Tui.quitFlag, "no quit " + seq);
                eq(0, app.hostI);
                eq(Tui.LIVE, app.mode);
                check(!app.netSync, "sync");
            }
            app.onKeys("\u001b[1;");
            app.onKeys("2Q");
            check(!Tui.quitFlag, "split");
            app.onKeys("\u001b[D");
            eq(Tui.H1, app.mode);
            app.mode = Tui.LIVE;
            app.onKeys("\u001bOD");
            eq(Tui.H1, app.mode);
            app.onKeys("q");
            check(Tui.quitFlag, "q quits");
        } finally {
            Tui.privacy = priv0;
            Tui.quitFlag = false;
        }
    }

    public static void testLongStatusCut() {
        App app = BtopTest.fakeApp(false);
        String addr = "/private/var/folders/xy/" + "d".repeat(120) + "/T/vitals-parity/host-unknown/vitals.sock";
        app.setStatus("cannot connect to nope (" + addr + "); retrying in 1s (r now)");
        check(app.statusMsg.startsWith("cannot connect to nope (/private"), "start");
        check(app.statusMsg.endsWith("retrying in 1s (r now)"), "end");
        app.setStatus("cannot connect to " + Sys.u("€").repeat(300));
        String m = app.statusMsg;
        check(m.length() <= Tui.STATUS_MAX && m.length() > Tui.STATUS_MAX - 6, "len");
        check(m.endsWith(Sys.u("€…")), "ellipsis");
    }

    public static void testScrollStopsAtRetention() {
        App app = BtopTest.fakeApp(false);
        app.mode = Tui.MO1;
        for (int i = 0; i < 1000; i++) app.scroll(1);
        eq(app.cfg.tiers.m15.retention, app.offset);
        app.scroll(-1);
        check(app.offset < app.cfg.tiers.m15.retention, "back");
        for (int i = 0; i < 1000; i++) app.scroll(-1);
        eq(0L, app.offset);
    }

    public static void testMouseReports() {
        Key p = pk("\u001b[<0;12;5Mq");
        eq(10, p.len());
        eq(new Mouse(Tui.EV_PRESS, 0, 11, 4), p.mouse());
        eq(new Mouse(Tui.EV_RELEASE, 0, 11, 4), pk("\u001b[<0;12;5m").mouse());
        eq(Tui.EV_WHEEL_UP, pk("\u001b[<64;1;1M").mouse().ev());
        eq(Tui.EV_WHEEL_DOWN, pk("\u001b[<65;1;1M").mouse().ev());
        eq(Tui.EV_WHEEL_DOWN, pk("\u001b[<69;1;1M").mouse().ev());
        eq(new Mouse(Tui.EV_DRAG, 0, 2, 7), pk("\u001b[<32;3;8M").mouse());
        eq(Tui.EV_RELEASE, pk("\u001b[<2;3;8m").mouse().ev());
        eq(new Mouse(Tui.EV_PRESS, 0, 299, 249), pk("\u001b[<0;300;250M").mouse());
        for (String b : new String[] {"\u001b[<0;1M", "\u001b[<0;1;2;3M", "\u001b[<;1;1M", "\u001b[<99999999999;1;1M"}) {
            Key r = pk(b);
            eq(Tui.K_IGNORED, r.kind());
            eq(b.length(), r.len());
        }
        eq(Tui.K_INCOMPLETE, pk("\u001b[<0;12").kind());
        Key x = Tui.parseKey("\u001b[M" + (char) 32 + (char) 42 + (char) 37 + "z");
        eq(6, x.len());
        eq(new Mouse(Tui.EV_PRESS, 0, 9, 4), x.mouse());
        eq(Tui.EV_RELEASE, Tui.parseKey("\u001b[M" + (char) 35 + (char) 33 + (char) 33).mouse().ev());
        eq(Tui.EV_WHEEL_DOWN, Tui.parseKey("\u001b[M" + (char) 97 + (char) 33 + (char) 33).mouse().ev());
        eq(Tui.K_INCOMPLETE, Tui.parseKey("\u001b[M" + (char) 32).kind());
        eq(Tui.K_INCOMPLETE, pk("\u001b[M").kind());
    }

    public static void testMouseNeverTypes() {
        App app = BtopTest.fakeApp(false);
        app.hosts.add(new Config.Host("two", "/nonexistent-2"));
        int priv0 = Tui.privacy;
        try {
            app.scr.resize(120, 40);
            app.draw();
            String rep = "\u001b[<65;21;13M";
            for (int cut = 1; cut < rep.length(); cut++) {
                app.onKeys(rep.substring(0, cut));
                app.onKeys(rep.substring(cut));
                eq(0, app.hostI);
                check(!Tui.quitFlag, "no quit");
                eq(priv0, Tui.privacy);
            }
            app.onKeys(rep.repeat(40));
            eq(0, app.hostI);
            check(!Tui.quitFlag, "burst");
        } finally {
            Tui.privacy = priv0;
            Tui.quitFlag = false;
        }
    }

    public static void testLayoutSticky() {
        Tui.Layout l = new Tui.Layout();
        long[] h = new long[16];
        int[] calls = {0};
        Tui.Measure m = (gh, out) -> {
            calls[0]++;
            out[0] = 2 + gh;
            out[1] = 3 + (calls[0] % 2);
            out[2] = 4;
            return 3;
        };
        Tui.LayoutKey k = new Tui.LayoutKey(120, 40, 0, 3, 0, 0);
        l.plan(k, 40, 2, m, h);
        int[] side = l.side.clone();
        long gh = l.gh;
        for (int i = 0; i < 10; i++) {
            l.plan(k, 40, 2, m, h);
            eq(gh, l.gh);
            for (int j = 0; j < 3; j++) eq(side[j], l.side[j]);
        }
    }
}
