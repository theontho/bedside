package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.util.ArrayList;
import java.util.List;
import vitals.Term.Screen;
import vitals.Tui.App;

/** btop.zig tests (fakeApp / fakePanels as there). */
public final class BtopTest {
    private BtopTest() {}

    static App fakeApp(boolean mac) {
        Config cfg = new Config();
        App app = new App(cfg);
        app.hosts.add(new Config.Host("local", "/nonexistent"));
        List<String> names = new ArrayList<>();
        String[] fixed = {"cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app",
            "mem.wired", "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r",
            "d.nvme0n1.w", "d.sda.u", "d.sda.r", "d.sda.w", "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx",
            "n.eno1.rxtot", "n.eno1.txtot"};
        for (String f : fixed) names.add(f);
        int ncores = mac ? 10 : 12;
        for (int i = 0; i < ncores; i++) names.add("c." + i);
        app.dir.reset(names.size());
        for (int i = 0; i < names.size(); i++) {
            app.dir.set(i, names.get(i), 1);
            app.dir.vals[i] = 10 + (i * 37) % 90;
        }
        app.tracks.sync(app.dir.names, app.dir.n);
        app.info.set(mac
                ? "host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"
                : "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n");
        for (int i = 0; i < 700; i++) {
            app.hCpu.push((double) (i % 100));
            app.hRx.push((double) ((i * 7919L) % 5_000_000));
            app.hTx.push((double) ((i * 104729L) % 800_000));
            app.tracks.push(app.dir);
        }
        app.style = Tui.BTOP;
        app.haveData = true;
        return app;
    }

    static void fakePanels(App app) {
        app.info.set(app.info.text() + "procs=cpu,mem,disk,energy\nsensors=1\n");
        StringBuilder sb = new StringBuilder("sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n");
        for (int i = 0; i < 60; i++) {
            sb.append(1000 + i).append("\tsecretuser\t").append(99 - i).append(".5\t").append((60L - i) * 1048576).append('\t').append(i * 4096).append('\t')
                    .append(i * 512).append("\t-\t-\t").append(i % 7).append(".25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n");
        }
        app.pv.onProcs(Sys.bytes(sb.toString()));
        String sens = "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\ndrives\tnvme0 Composite\tC\t41.85\t84.85\n"
                + "board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n"
                + "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n";
        app.pv.onSensors(Sys.bytes(sens));
    }

    static String row(Screen s, int y) {
        Term.Bytes b = new Term.Bytes();
        for (int x = 0; x < s.w; x++) {
            int before = b.n;
            if (b.utf8(s.ch[y * s.w + x]) < 0) b.n = before;
        }
        return b.str();
    }

    static boolean has(Screen s, String needle) {
        String n = Sys.u(needle);
        for (int y = 0; y < s.h; y++) if (row(s, y).contains(n)) return true;
        return false;
    }

    public static void testPlanTiles() {
        for (long w = 16; w <= 220; w += 7) {
            for (long h = 2; h <= 70; h += 3) {
                for (int k = 0; k < 4; k++) {
                    Btop.Plan p = Btop.plan(w, h, (k & 1) != 0, (k & 2) != 0);
                    Btop.Rect[] rs = {p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors};
                    for (Btop.Rect r : rs) {
                        if (r.h() == 0 || r.w() == 0) continue;
                        check(r.x() + r.w() <= w, "plan inside width " + w + "x" + h);
                        check(r.y() + r.h() <= p.footerY, "plan above footer " + w + "x" + h);
                    }
                }
            }
        }
    }

    public static void testFormatting() {
        eq("0 B/s", Btop.rateStr(0));
        eq("1.00 KiB/s", Btop.rateStr(1024));
        eq("up 00:01", Btop.uptimeStr(60));
        eq("up 2d 03:04", Btop.uptimeStr(2 * 86400 + 3 * 3600 + 4 * 60));
    }

    public static void testZoomSource() {
        float[] z = {1, 2, 3, 4, 5, 6, 7, 8};
        Btop.Zoom src = new Btop.Zoom(z, 8);
        eq(2.0f, src.at(4, 0));
        eq(8.0f, src.at(4, 3));
        eq(1.0f, src.at(16, 0));
        eq(8.0f, src.at(16, 15));
    }

    public static void testWritesStayInsideBoxes() {
        long[][] sizes = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {100, 24}, {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8},
            {60, 20}, {48, 6}, {24, 50}, {34, 40}, {16, 30}, {30, 12}, {120, 4}, {80, 3}, {20, 2}};
        for (boolean mac : new boolean[] {false, true}) {
            for (int pmode = 0; pmode < 3; pmode++) {
                App app = fakeApp(mac);
                if (pmode > 0) fakePanels(app);
                app.panelsFlip = pmode == 2;
                for (long[] sz : sizes) {
                    app.scr.resize((int) sz[0], (int) sz[1]);
                    app.vscroll = 0;
                    boolean seenProcs = false, seenSensors = false;
                    while (true) {
                        app.scr.clear();
                        app.scr.clipped = 0;
                        Btop.draw(app);
                        eq(0L, app.scr.clipped);
                        int want = sz[0] < Btop.BARE_BELOW && sz[1] >= 6 && Btop.plan(sz[0], sz[1], false, true).kind == Btop.NARROW ? 0x2500 : 0x256D;
                        if (sz[1] >= 6 && app.vscroll == 0) eq(want, app.scr.ch[0]);
                        if (sz[1] >= 6 && sz[0] >= Btop.BARE_BELOW) check(app.scr.ch[(int) ((sz[1] - 1) * sz[0])] != ' ', "last row used " + sz[0] + "x" + sz[1]);
                        seenProcs = seenProcs || has(app.scr, "sshd-session");
                        seenSensors = seenSensors || has(app.scr, "cpu");
                        if (app.vscroll >= app.vmax) break;
                        app.vscroll = Math.min(app.vscroll + 3, app.vmax);
                    }
                    Btop.Plan p = Btop.planWith(sz[0], sz[1], app.boxOpts(true));
                    if (p.procs.h() >= 4 && p.procs.w() >= 30) check(seenProcs, "process rows at " + sz[0] + "x" + sz[1]);
                    if (p.sensors.h() >= 3 && p.sensors.w() >= 24) check(seenSensors, "sensors at " + sz[0] + "x" + sz[1]);
                }
            }
        }
    }

    public static void testProcessBox() {
        App app = fakeApp(false);
        fakePanels(app);
        app.scr.resize(200, 55);
        app.scr.clear();
        Btop.draw(app);
        check(app.pv.wantProcs && app.pv.wantSensors, "boxes wanted");
        check(has(app.scr, "c cpu"), "c cpu");
        check(has(app.scr, "e energy"), "e energy");
        check(!has(app.scr, "n net"), "no n net");
        check(has(app.scr, "W est"), "W est");
        check(has(app.scr, "37 other users"), "unreadable");
        check(has(app.scr, "↑↓ 1-"), "position");
        check(app.pv.onKey('m', app.info), "m");
        check(!app.pv.onKey('n', app.info), "n not offered");
        eq(Procs.Key.MEM, app.pv.key);
        app.pv.scrollBy(5);
        eq(5L, app.pv.scroll);
        app.pv.scrollBy(-100);
        eq(0L, app.pv.scroll);
        app.pv.scrollBy(10_000);
        check(app.pv.scroll + app.pv.visible <= 412, "clamped");
        app.scr.clear();
        app.scr.clipped = 0;
        Btop.draw(app);
        eq(0L, app.scr.clipped);
    }

    public static void testLeavingBtopStopsRequests() {
        App app = fakeApp(false);
        fakePanels(app);
        app.scr.resize(200, 55);
        app.draw();
        check(app.pv.wantProcs && app.pv.wantSensors, "btop wants");
        app.style = Tui.CLASSIC;
        app.draw();
        check(!app.pv.wantProcs && !app.pv.wantSensors, "classic does not");
        app.style = Tui.BTOP;
        app.draw();
        check(app.pv.wantProcs, "btop again");
        app.showJobs = true;
        app.draw();
        check(!app.pv.wantProcs && !app.pv.wantSensors, "jobs does not");
        app.showJobs = false;
        app.panelsFlip = true;
        app.draw();
        check(!app.pv.wantProcs && !app.pv.wantSensors, "o hides");
        app.panelsFlip = false;
        app.draw();
        check(app.pv.wantProcs, "shown again");
        app.scr.resize(10, 1);
        app.draw();
        check(!app.pv.wantProcs && !app.pv.wantSensors, "too small");
    }

    static String ascii(Screen s, int y) {
        StringBuilder b = new StringBuilder();
        for (int x = 0; x < s.w; x++) {
            int c = s.ch[y * s.w + x];
            b.append(c < 128 ? (char) c : '?');
        }
        return b.toString();
    }

    public static void testNarrowProcessHeader() {
        App app = fakeApp(false);
        fakePanels(app);
        for (int w : new int[] {22, 28, 30, 34, 36, 40, 60}) {
            app.scr.resize(w, 12);
            app.scr.clear();
            Panels.procBox(app, new Btop.Rect(0, 0, w, 12));
            String head = ascii(app.scr, 1), row = ascii(app.scr, 2);
            eq(head.indexOf("Cpu%"), row.indexOf("99.5"));
            check(head.indexOf("Cpu%") >= 0, "Cpu% at " + w);
            eq(head.indexOf("Program"), row.indexOf("sshd-session"));
        }
    }

    public static void testBoxesDoNotMove() {
        App app = fakeApp(false);
        app.scr.resize(160, 50);
        boolean[] first = new boolean[160 * 50];
        for (int fr = 0; fr < 12; fr++) {
            for (int i = 0; i < app.dir.n; i++) app.dir.vals[i] = (i + fr) % 5 == 0 ? Series.MISSING : 5 + (i * 13 + fr * 29) % 95;
            app.scr.clear();
            app.scr.clipped = 0;
            Btop.draw(app);
            eq(0L, app.scr.clipped);
            for (int i = 0; i < first.length; i++) {
                int c = app.scr.ch[i];
                boolean corner = c == 0x256D || c == 0x256F;
                if (fr == 0) first[i] = corner;
                else eq(first[i], corner);
            }
        }
    }

    public static void testStackedGraph() {
        Screen s = new Screen();
        s.resize(4, 2);
        s.clear();
        float[] a = {10, 10, 10, 10, 10, 10, 10, 10}, b = {40, 40, 40, 40, 40, 40, 40, 40}, c = {50, 50, 50, 50, 50, 50, 50, 50};
        int[] inks = {Term.rgb(1, 0, 0), Term.rgb(2, 0, 0), Term.rgb(3, 0, 0)};
        Btop.stackedGraph(new Btop.Reg(s, new Btop.Rect(0, 0, 4, 2)), new Graph.Src[] {new Btop.Zoom(a, 8), new Btop.Zoom(b, 8), new Btop.Zoom(c, 8)}, inks, 100);
        eq(0L, s.clipped);
        eq((long) inks[1], (long) Term.fgOf(s.st[4]));
        eq((long) inks[2], (long) Term.fgOf(s.st[0]));
        eq(Graph.cell(4, 4, Graph.UP), s.ch[0]);
    }

    public static void testPrivacyLevels() {
        App app = fakeApp(false);
        fakePanels(app);
        try {
            for (int sty : new int[] {Tui.BTOP, Tui.CLASSIC}) {
                app.style = sty;
                for (int[] sz : new int[][] {{200, 55}, {120, 40}, {60, 40}, {160, 12}}) {
                    app.scr.resize(sz[0], sz[1]);
                    for (int lvl = 0; lvl < 3; lvl++) {
                        Tui.privacy = lvl;
                        app.scr.clear();
                        app.draw();
                        if (lvl == 0 && sty == Tui.BTOP && sz[0] == 200) {
                            check(has(app.scr, "gpu-box") && has(app.scr, "Ryzen"), "names shown");
                            check(has(app.scr, "secretus") && has(app.scr, "--token"), "procs shown");
                        }
                        if (lvl >= 1) {
                            check(!has(app.scr, "gpu-box") && !has(app.scr, "192.168"), "names hidden");
                            check(!has(app.scr, "secretus") && !has(app.scr, "--token"), "owners hidden");
                        }
                        if (lvl >= 2) {
                            check(!has(app.scr, "sshd"), "programs hidden");
                            check(!has(app.scr, "Ryzen") && !has(app.scr, "RTX") && !has(app.scr, "models") && !has(app.scr, "nvme"), "hardware hidden");
                        }
                    }
                }
            }
        } finally {
            Tui.privacy = 0;
        }
    }

    public static void testHostSwitchKeepsHostsApart() {
        App app = fakeApp(false);
        app.hosts.add(new Config.Host("nas", "/nonexistent"));
        app.scr.resize(160, 50);
        for (int sty : new int[] {Tui.BTOP, Tui.CLASSIC}) {
            app.style = sty;
            app.loaded = 0;
            app.hostI = 1;
            check(app.switchState() == null, "B fresh");
            app.scr.clear();
            app.draw();
            check(!has(app.scr, "gpu-box") && !has(app.scr, "Ryzen"), "no A under B");
            check(has(app.scr, "nas"), "B named");
            app.hostI = 0;
            check(app.switchState() != null, "A cached");
            app.scr.clear();
            app.draw();
            check(has(app.scr, "gpu-box"), "A back");
            check(has(app.scr, "cached 0s ago"), "cached label");
        }
    }
}
