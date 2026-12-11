package vitals;

import java.util.List;
import vitals.Graph.Grad;
import vitals.Term.Screen;
import vitals.Tui.App;
import vitals.Tui.Hist;

/** btop-style view of the TUI (btop.zig). */
public final class Btop {
    private Btop() {}

    public record Rect(long x, long y, long w, long h) {
        public static final Rect ZERO = new Rect(0, 0, 0, 0);
    }

    public static final int WIDE = 0, MEDIUM = 1, NARROW = 2, STRIP = 3, TICKER = 4;

    public static final class Plan {
        public int kind;
        public Rect cpu = Rect.ZERO, mem = Rect.ZERO, disks = Rect.ZERO, net = Rect.ZERO, gpu = Rect.ZERO, power = Rect.ZERO,
                procs = Rect.ZERO, sensors = Rect.ZERO;
        public long footerY;
    }

    public static final class Opts {
        public boolean hasGpu = false, hasPower = false, procs = false, sensors = false, flip = false;

        static Opts of(boolean hasGpu, boolean hasPower) {
            Opts o = new Opts();
            o.hasGpu = hasGpu;
            o.hasPower = hasPower;
            return o;
        }
    }

    public static boolean fits(long w, long h) {
        return w >= 16 && h >= 2;
    }

    public static Plan plan(long w, long h, boolean hasGpu, boolean hasPower) {
        return planWith(w, h, Opts.of(hasGpu, hasPower));
    }

    public static int kindOf(long w, long h) {
        if (h < 6) return TICKER;
        if (h < 24 && w >= 48) return STRIP;
        if (w >= 150) return WIDE;
        if (w >= 100) return MEDIUM;
        if (h < 12) return STRIP;
        return NARROW;
    }

    public static Plan planWith(long w, long h, Opts o) {
        boolean hasGpu = o.hasGpu;
        boolean hasPower = o.hasPower;
        boolean panels = (o.procs || o.sensors) && !hasGpu;
        Plan p = new Plan();
        if (h < 6) {
            p.kind = TICKER;
            p.footerY = h;
            return p;
        }
        long avail = h >= 12 ? h - 1 : h;
        if (h < 24 && w >= 48) return stripPlan(w, avail, hasPower, panels && !o.flip ? o : new Opts());
        if (w >= 150 && panels && !o.flip) return widePanels(w, avail, o);
        boolean bottom = hasGpu || hasPower;
        if (w >= 100) {
            boolean wide = w >= 150;
            long ch = bottom ? Math.max(10, avail * (wide ? 34 : 32) / 100) : Sys.clamp(avail * 45 / 100, 10, avail - 10);
            long rest = avail - ch;
            long mh = bottom ? rest * 52 / 100 : rest;
            long bh = rest - mh;
            p.kind = wide ? WIDE : MEDIUM;
            p.cpu = new Rect(0, 0, w, ch);
            p.footerY = avail;
            if (wide) {
                long mw = w * 27 / 100;
                long dw = w * 30 / 100;
                p.mem = new Rect(0, ch, mw, mh);
                p.disks = new Rect(mw, ch, dw, mh);
                p.net = new Rect(mw + dw, ch, w - mw - dw, mh);
            } else {
                long lw = w * 45 / 100;
                long dh = mh / 2;
                p.mem = new Rect(0, ch, lw, mh - dh);
                p.disks = new Rect(0, ch + mh - dh, lw, dh);
                p.net = new Rect(lw, ch, w - lw, mh);
            }
            long by = ch + mh;
            if (hasGpu && hasPower) {
                long gw = w * 55 / 100;
                p.gpu = new Rect(0, by, gw, bh);
                p.power = new Rect(gw, by, w - gw, bh);
            } else if (hasGpu) {
                p.gpu = new Rect(0, by, w, bh);
            } else if (hasPower) {
                p.power = new Rect(0, by, w, bh);
            }
            if (!wide && panels && o.flip) {
                if (o.procs) {
                    p.procs = p.net;
                    p.net = Rect.ZERO;
                    if (o.sensors) {
                        p.sensors = p.disks;
                        p.disks = Rect.ZERO;
                    }
                } else {
                    p.sensors = p.net;
                    p.net = Rect.ZERO;
                }
            }
            return p;
        }
        if (h < 12) return stripPlan(w, avail, hasPower, panels && !o.flip ? o : new Opts());
        int[] order = {0, 1, 3, 4, 5, 2, 6, 7};
        long[] mins = {8, 4, 4, 5, 5, 5, 6, 5};
        long[] weights = {30, 14, 12, 14, 15, 15, 24, 14};
        boolean onP = panels && !o.flip;
        boolean[] present = {true, true, true, true, hasGpu, hasPower, onP && o.procs, onP && o.sensors};
        boolean[] on = new boolean[8];
        long used = 0;
        for (int i : order) {
            if (!present[i] || used + mins[i] > avail) continue;
            on[i] = true;
            used += mins[i];
        }
        long wsum = 0;
        for (int i = 0; i < 8; i++) if (on[i]) wsum += weights[i];
        long[] hs = new long[8];
        long left = avail - used;
        for (int i = 0; i < 8; i++) {
            if (on[i]) {
                hs[i] = mins[i] + (avail - used) * weights[i] / wsum;
                left -= hs[i] - mins[i];
            }
        }
        hs[0] += left;
        Rect[] rects = new Rect[8];
        long y = 0;
        for (int i = 0; i < 8; i++) {
            rects[i] = new Rect(0, y, on[i] ? w : 0, hs[i]);
            y += hs[i];
        }
        return fill(NARROW, rects, avail);
    }

    static Plan fill(int kind, Rect[] r, long footer) {
        Plan p = new Plan();
        p.kind = kind;
        p.cpu = r[0];
        p.mem = r[1];
        p.disks = r[2];
        p.net = r[3];
        p.gpu = r[4];
        p.power = r[5];
        p.procs = r[6];
        p.sensors = r[7];
        p.footerY = footer;
        return p;
    }

    static Plan widePanels(long w, long avail, Opts o) {
        long ch = Math.max(10, avail * 34 / 100);
        long rest = avail - ch;
        long pw = o.procs ? w * 36 / 100 : 0;
        long lw = w - pw;
        boolean row2 = o.hasPower || o.sensors;
        long mh = row2 ? rest * 48 / 100 : rest;
        long bh = rest - mh;
        Plan p = new Plan();
        p.kind = WIDE;
        p.cpu = new Rect(0, 0, w, ch);
        p.footerY = avail;
        long mw = lw * 32 / 100;
        long dw = lw * 32 / 100;
        p.mem = new Rect(0, ch, mw, mh);
        p.disks = new Rect(mw, ch, dw, mh);
        p.net = new Rect(mw + dw, ch, lw - mw - dw, mh);
        long by = ch + mh;
        if (o.hasPower && o.sensors) {
            long ww = lw * 38 / 100;
            p.power = new Rect(0, by, ww, bh);
            p.sensors = new Rect(ww, by, lw - ww, bh);
        } else if (o.hasPower) {
            p.power = new Rect(0, by, lw, bh);
        } else if (o.sensors) {
            p.sensors = new Rect(0, by, lw, bh);
        }
        if (o.procs) p.procs = new Rect(lw, ch, pw, rest);
        return p;
    }

    static Plan stripPlan(long w, long avail, boolean hasPower, Opts o) {
        long[] mins = {30, 22, 22, 22, 24, 44, 28};
        long[] weights = {60, 16, 12, 14, 14, 40, 18};
        int[] order = {0, 1, 3, 4, 2, 5, 6};
        boolean[] present = {true, true, true, true, hasPower, o.procs, o.sensors};
        boolean[] on = new boolean[7];
        long used = 0;
        for (int i : order) {
            if (!present[i] || (i != 0 && used + mins[i] > w)) continue;
            on[i] = true;
            used += Math.min(mins[i], w);
        }
        long wsum = 0;
        for (int i = 0; i < 7; i++) if (on[i]) wsum += weights[i];
        long spare = Math.max(w - used, 0);
        long[] ws = new long[7];
        long left = spare;
        for (int i = 0; i < 7; i++) {
            if (on[i]) {
                long extra = spare * weights[i] / wsum;
                ws[i] = Math.min(mins[i], w) + extra;
                left -= extra;
            }
        }
        ws[0] += left;
        Rect[] rects = new Rect[7];
        long x = 0;
        for (int i = 0; i < 7; i++) {
            rects[i] = new Rect(x, 0, ws[i], on[i] ? avail : 0);
            x += ws[i];
        }
        Plan p = new Plan();
        p.kind = STRIP;
        p.cpu = rects[0];
        p.mem = rects[1];
        p.disks = rects[2];
        p.net = rects[3];
        p.power = rects[4];
        p.procs = rects[5];
        p.sensors = rects[6];
        p.footerY = avail;
        return p;
    }

    static void drawTicker(App app) {
        Screen s = app.scr;
        Reg g = new Reg(s, new Rect(0, 0, s.w, s.h));
        long y = 0;
        Tui.Derived dv = app.derive(app.dir);
        {
            String cl = app.cachedLabel();
            long x = g.text(0, 0, app.hostName(), titleSt());
            if (!cl.isEmpty()) x += g.text(x, 0, cl, gtext());
            Tui.Power pw = app.power(app.dir);
            String right = fmt(64, (pw.total != null ? fmt(48, Sys.u("↯") + Tui.wattsStr(pw.total) + " ") : "")
                    + Sys.u("▼") + (dv.rx != null ? mbps(dv.rx) : "-") + Sys.u(" ▲") + (dv.tx != null ? mbps(dv.tx) : "-"));
            if (x + 2 + Tui.ulen(right) <= s.w) g.textR(s.w, 0, right, PLAIN);
            y = 1;
        }
        if (y < s.h) {
            cpuLine(app, g.sub(0, y, s.w, 1));
            y++;
        }
        GpuRow[] gr = gpuRows(app);
        if (y < s.h && dv.ram != null) {
            Tui.Dir d = app.dir;
            double tot = Tui.orZero(d.get("mem.total"));
            String right = mib(tot * dv.ram / 100) + "/" + mib(tot);
            meterLine(g.sub(0, y, s.w, 1), "RAM", dv.ram, NONE, 100, right);
            y++;
        }
        for (GpuRow r : gr) {
            if (y >= s.h) break;
            gpuLine(app, g.sub(0, y, s.w, 1), r);
            y++;
        }
        if (y < s.h && !app.statusMsg.isEmpty()) g.text(0, y, app.statusMsg, warnSt());
        paintTheme(s);
    }

    // ---------------------------------------------------------------- colours

    public static BTheme.Theme T() {
        return BTheme.cur;
    }

    public static long st(int k) {
        return Term.ink(k);
    }

    public static final long PLAIN = 0;
    public static final long BOLD = Term.BOLD;

    public static long titleSt() { return Term.ink(T().title) | Term.BOLD; }
    public static long hiSt() { return Term.ink(T().hiFg) | Term.BOLD; }
    public static long gtext() { return st(T().graphText); }
    public static long divSt() { return st(T().divLine); }
    public static long inactive() { return st(T().inactiveFg); }
    public static long warnSt() { return st(T().available.e()); }

    public static long pctStyle(Double p) {
        if (p == null) return inactive();
        return st(T().cpu.at(p / 100));
    }

    public static long tempStyle(double t) {
        return st(T().temp.at(t / 100));
    }

    static int gpuBoxInk() { return T().procBox; }

    static int pwrBoxInk() {
        int a = T().memBox, b = T().procBox;
        return Term.rgb((Term.r8(a) + Term.r8(b)) / 2, (Term.g8(a) + Term.g8(b)) / 2, (Term.b8(a) + Term.b8(b)) / 2);
    }

    static void paintTheme(Screen s) {
        int fg = T().mainFg;
        int bgk = T().mainBg;
        boolean paintBg = BTheme.opts.background;
        long[] sts = s.st;
        int n = s.w * s.h;
        for (int i = 0; i < n; i++) {
            long c = sts[i];
            if (Term.kind(Term.fgOf(c)) == Term.K_DEFAULT) c = Term.withFg(c, fg);
            if (paintBg && Term.kind(Term.bgOf(c)) == Term.K_DEFAULT) c = Term.withBg(c, bgk);
            sts[i] = c;
        }
    }

    // ---------------------------------------------------------------- region writer

    public static final class Reg {
        public final Screen s;
        public final Rect r;

        public Reg(Screen s, Rect r) {
            this.s = s;
            this.r = r;
        }

        public void put(long x, long y, int ch, long sty) {
            if (x >= r.w() || y >= r.h()) {
                s.clipped++;
                return;
            }
            s.put(r.x() + x, r.y() + y, ch, sty);
        }

        public long text(long x, long y, String str, long sty) {
            if (str.isEmpty()) return 0;
            if (x >= r.w() || y >= r.h()) {
                s.clipped++;
                return 0;
            }
            return s.text(r.x() + x, r.y() + y, str, sty, r.w() - x);
        }

        public void textR(long end, long y, String str, long sty) {
            long n = Tui.ulen(str);
            if (n > end) return;
            text(end - n, y, str, sty);
        }

        public Reg sub(long x, long y, long w, long h) {
            long cx = Math.min(x, r.w());
            long cy = Math.min(y, r.h());
            return new Reg(s, new Rect(r.x() + cx, r.y() + cy, Math.min(w, r.w() - cx), Math.min(h, r.h() - cy)));
        }

        public void graphAt(long x, long y, long w, long h, Graph.Src src, Graph.Opts o) {
            if (w == 0 || h == 0) return;
            if (x + w > r.w() || y + h > r.h()) {
                s.clipped++;
                return;
            }
            Graph.draw(s, r.x() + x, r.y() + y, w, h, src, o);
        }

        public void meterAt(long x, long y, long w, Double pct) {
            meterG(x, y, w, pct, T().cpu);
        }

        public void meterG(long x, long y, long w, Double pct, Grad grad) {
            if (w == 0) return;
            if (x + w > r.w() || y >= r.h()) {
                s.clipped++;
                return;
            }
            Graph.meter(s, r.x() + x, r.y() + y, w, pct == null ? Double.NaN : pct, new Graph.MeterOpts().grad(grad).empty(T().meterBg));
        }
    }

    public static boolean bare = false;
    public static final long BARE_BELOW = 40;

    public static void frame(Screen s, Rect r, int col) {
        Reg g = new Reg(s, r);
        if (r.w() < 2 || r.h() < 2) return;
        if (bare) {
            for (long x = 0; x < r.w(); x++) g.put(x, 0, 0x2500, st(col));
            return;
        }
        long b = st(col);
        boolean rd = BTheme.opts.rounded;
        g.put(0, 0, rd ? 0x256D : 0x250C, b);
        g.put(r.w() - 1, 0, rd ? 0x256E : 0x2510, b);
        g.put(0, r.h() - 1, rd ? 0x2570 : 0x2514, b);
        g.put(r.w() - 1, r.h() - 1, rd ? 0x256F : 0x2518, b);
        for (long x = 1; x < r.w() - 1; x++) {
            g.put(x, 0, 0x2500, b);
            g.put(x, r.h() - 1, 0x2500, b);
        }
        for (long y = 1; y < r.h() - 1; y++) {
            g.put(0, y, 0x2502, b);
            g.put(r.w() - 1, y, 0x2502, b);
        }
    }

    public static Reg box(Screen s, Rect r, int col, String num, String title) {
        Reg g = new Reg(s, r);
        if (r.w() < 4 || r.h() < 2) return g.sub(0, 0, 0, 0);
        frame(s, r, col);
        tag(s, r, 2, 0, col, new Seg[] {new Seg(num, hiSt()), new Seg(title, titleSt())}, false);
        if (bare) return g.sub(0, 1, r.w(), r.h() - 1);
        return g.sub(1, 1, r.w() - 2, r.h() - 2);
    }

    public record Seg(String t, long st) {}

    public static long tagWidth(Seg[] segs) {
        long n = 2;
        for (Seg sg : segs) n += Tui.ulen(sg.t());
        return n;
    }

    public static long tag(Screen s, Rect r, long x, long y, int col, Seg[] segs, boolean bottom) {
        long w = tagWidth(segs);
        if (x < 1 || x + w + 1 > r.w() || w == 2) return 0;
        Reg g = new Reg(s, r);
        g.put(x, y, bottom ? 0x2518 : 0x2510, st(col));
        long cx = x + 1;
        for (Seg sg : segs) cx += g.text(cx, y, sg.t(), sg.st());
        g.put(cx, y, bottom ? 0x2514 : 0x250C, st(col));
        return w;
    }

    public static long tag1(Screen s, Rect r, long x, long y, int col, String t, long sty, boolean bottom) {
        return tag(s, r, x, y, col, new Seg[] {new Seg(t, sty)}, bottom);
    }

    public static long tagR(Screen s, Rect r, long end, long y, int col, Seg[] segs, boolean bottom) {
        long w = tagWidth(segs);
        if (end < w + 1) return 0;
        return tag(s, r, end - w, y, col, segs, bottom);
    }

    public static long tagR1(Screen s, Rect r, long end, long y, int col, String t, long sty, boolean bottom) {
        return tagR(s, r, end, y, col, new Seg[] {new Seg(t, sty)}, bottom);
    }

    public static void borderText(Screen s, Rect r, long x, long y, String str, long sty) {
        long n = Tui.ulen(str);
        if (x < 1 || x + n + 1 > r.w()) return;
        new Reg(s, r).text(x, y, str, sty);
    }

    // ---------------------------------------------------------------- sources

    /** No data (Zig's .none). */
    public static final Graph.Src NONE = (n, i) -> Float.NaN;

    /** Zoom buckets resampled to the graph width. */
    public record Zoom(float[] z, int len) implements Graph.Src {
        public float at(int n, int i) {
            if (len == 0 || n == 0) return Float.NaN;
            long lo = (long) i * len / n;
            long hi = Math.max(lo + 1, (long) (i + 1) * len / n);
            float m = Float.NaN;
            for (long k = lo; k < Math.min(hi, len); k++) {
                float x = z[(int) k];
                if (!Float.isNaN(x)) m = Float.isNaN(m) ? x : Math.max(x, m);
            }
            return m;
        }
    }

    static double srcMax(Graph.Src s, long n) {
        double m = 0;
        for (int i = 0; i < n; i++) {
            float x = s.at((int) n, i);
            if (!Float.isNaN(x)) m = Graph.zmax(m, x);
        }
        return m;
    }

    /** Max over several sources. */
    static final class MaxSrc implements Graph.Src {
        final Graph.Src[] srcs = new Graph.Src[8];
        int n = 0;

        public float at(int nn, int i) {
            float out = Float.NaN;
            for (int k = 0; k < n; k++) {
                float x = srcs[k].at(nn, i);
                if (!Float.isNaN(x)) out = Float.isNaN(out) ? x : Math.max(x, out);
            }
            return out;
        }

        MaxSrc copy() {
            MaxSrc m = new MaxSrc();
            System.arraycopy(srcs, 0, m.srcs, 0, 8);
            m.n = n;
            return m;
        }
    }

    static Graph.Src pick(App app, Hist h, float[] z) {
        return app.zoomed() ? new Zoom(z, app.z.n) : h;
    }

    static Graph.Src track(App app, String name) {
        int i = app.tracks.find(name);
        if (i < 0) return NONE;
        if (app.zoomed()) {
            float[] z = app.tracks.z.get(i);
            return z == null ? new Zoom(new float[0], 0) : new Zoom(z, z.length);
        }
        return app.tracks.hist.get(i);
    }

    // ---------------------------------------------------------------- formatting

    /** bufPrint into a cap-byte buffer, "" when it does not fit. */
    static String fmt(int cap, String s) {
        return s.length() <= cap ? s : "";
    }

    public static String rateStr(double bps) {
        String[] units = {"B/s", "KiB/s", "MiB/s", "GiB/s"};
        double v = bps;
        int i = 0;
        while (v >= 1024 && i < units.length - 1) {
            v /= 1024;
            i++;
        }
        String r;
        if (i == 0) r = ZigFmt.fmt(v, 0) + " " + units[0];
        else if (v < 10) r = ZigFmt.fmt(v, 2) + " " + units[i];
        else if (v < 100) r = ZigFmt.fmt(v, 1) + " " + units[i];
        else r = ZigFmt.fmt(v, 0) + " " + units[i];
        return fmt(24, r);
    }

    public static double niceRate(double max) {
        double unit = 1024;
        while (max >= unit * 512 && unit < (double) (1L << 40)) unit *= 1024;
        return Graph.niceTop(Graph.zmax(max, 1024) / unit) * unit;
    }

    static String mbps(double bps) {
        double m = bps * 8 / 1e6;
        if (m < 10) return fmt(24, ZigFmt.fmt(m, 2) + " Mbps");
        if (m < 1000) return fmt(24, ZigFmt.fmt(m, 1) + " Mbps");
        return fmt(24, ZigFmt.fmt(m / 1000, 2) + " Gbps");
    }

    public static String mib(double v) {
        return Tui.human(16, v * 1048576, "");
    }

    public static String uptimeStr(long secs) {
        if (secs < 0) return "";
        long d = Math.floorDiv(secs, 86400);
        long h = Math.floorDiv(Math.floorMod(secs, 86400), 3600);
        long m = Math.floorDiv(Math.floorMod(secs, 3600), 60);
        if (d > 0) return fmt(32, "up " + d + "d " + Sys.pad0(h, 2) + ":" + Sys.pad0(m, 2));
        return fmt(32, "up " + Sys.pad0(h, 2) + ":" + Sys.pad0(m, 2));
    }

    static String pct0(Double v, int cap) {
        return v == null ? null : fmt(cap, ZigFmt.fmt(v, 0) + "%");
    }

    static String degC(double t) {
        return fmt(16, ZigFmt.fmt(t, 0) + Sys.u("°C"));
    }

    // ---------------------------------------------------------------- frame

    public static void draw(App app) {
        Screen s = app.scr;
        app.vmax = 0;
        app.vpage = 0;
        String lm = app.loadingMsg();
        if (lm != null) {
            drawLoading(app, lm);
            return;
        }
        Tui.Power pw = app.power(app.dir);
        boolean hasPower = false;
        for (int i = 0; i < app.dir.n; i++) {
            String name = app.dir.names[i];
            if (name.startsWith("p.") || (name.length() > 3 && Tui.isDigit(name.charAt(1)) && name.endsWith(".pw"))) hasPower = true;
        }
        Opts o = app.boxOpts(hasPower);
        Plan p = planWith(s.w, s.h, o);
        app.pv.wantProcs = false;
        app.pv.wantSensors = false;
        bare = s.w < BARE_BELOW && p.kind == NARROW;
        if (p.kind == TICKER) {
            drawTicker(app);
            return;
        }
        if (p.kind == NARROW) {
            Plan tp = tallPlan(s.w, p.footerY, o);
            if (tp != null && drawPaged(app, tp, p.footerY, pw)) return;
        }
        app.vscroll = 0;
        drawBoxes(app, p, pw);
        app.footer(p.footerY, s.w);
        paintTheme(s);
    }

    static void drawBoxes(App app, Plan p, Tui.Power pw) {
        cpuBox(app, p.cpu, p.kind == NARROW || (p.kind == STRIP && p.cpu.w() < 90));
        if (p.mem.h() > 0) memBox(app, p.mem);
        if (p.disks.h() > 0) diskBox(app, p.disks);
        if (p.net.h() > 0) netBox(app, p.net);
        if (p.power.h() > 0) powerBox(app, p.power, pw);
        if (p.procs.h() > 0) Panels.procBox(app, p.procs);
        if (p.sensors.h() > 0) Panels.sensorsBox(app, p.sensors);
    }

    static final long[] TALL_H = {14, 8, 7, 8, 9, 9, 14, 9};

    public static Plan tallPlan(long w, long avail, Opts o) {
        boolean panels = (o.procs || o.sensors) && !o.hasGpu && !o.flip;
        boolean[] present = {true, true, true, true, o.hasGpu, o.hasPower, panels && o.procs, panels && o.sensors};
        long total = 0;
        for (int i = 0; i < 8; i++) total += present[i] ? TALL_H[i] : 0;
        if (total <= avail) return null;
        Rect[] rects = new Rect[8];
        long y = 0;
        for (int i = 0; i < 8; i++) {
            long hh = present[i] ? TALL_H[i] : 0;
            rects[i] = new Rect(0, y, present[i] ? w : 0, hh);
            y += hh;
        }
        return fill(NARROW, rects, total);
    }

    static boolean drawPaged(App app, Plan tp, long avail, Tui.Power pw) {
        int w = app.scr.w;
        long total = tp.footerY;
        if (total > 100_000) return false;
        app.vscr.resizeGrid(w, (int) total);
        app.vmax = total - avail;
        app.vpage = avail;
        app.vscroll = Math.min(app.vscroll, app.vmax);
        app.vscr.clear();
        app.vscr.clipped = 0;
        Screen tmp = app.scr;
        app.scr = app.vscr;
        app.vscr = tmp;
        app.hits.dy = app.vscroll;
        app.hits.clipH = avail;
        drawBoxes(app, tp, pw);
        paintTheme(app.scr);
        tmp = app.scr;
        app.scr = app.vscr;
        app.vscr = tmp;
        app.hits.dy = 0;
        app.hits.clipH = Long.MAX_VALUE;
        Screen s = app.scr;
        s.clipped += app.vscr.clipped;
        int from = (int) (app.vscroll * w);
        System.arraycopy(app.vscr.ch, from, s.ch, 0, (int) (avail * w));
        System.arraycopy(app.vscr.st, from, s.st, 0, (int) (avail * w));
        app.footer(avail, w);
        paintTheme(s);
        return true;
    }

    static void drawLoading(App app, String msg) {
        Screen s = app.scr;
        Plan p = plan(s.w, s.h, false, false);
        bare = s.w < BARE_BELOW && p.kind == NARROW;
        if (p.kind == TICKER) {
            s.text(0, 0, app.hostName(), titleSt(), s.w);
            if (s.h > 1) s.text(0, 1, msg, PLAIN, s.w);
            paintTheme(s);
            return;
        }
        Object[][] boxes = {
            {p.cpu, T().cpuBox, "cpu"},
            {p.mem, T().memBox, "mem"},
            {p.disks, T().memBox, "disks"},
            {p.net, T().netBox, "net"},
        };
        for (Object[] b : boxes) {
            Rect r = (Rect) b[0];
            if (r.h() == 0) continue;
            Reg in = box(s, r, (Integer) b[1], "", (String) b[2]);
            if (in.r.w() == 0 || in.r.h() == 0) continue;
            String m = Tui.ucut(msg, in.r.w());
            in.text(Math.max(in.r.w() - Tui.ulen(m), 0) / 2, in.r.h() / 2, m, PLAIN);
        }
        String host = app.hostName();
        tag1(s, p.cpu, 8, 0, T().cpuBox, host, titleSt(), false);
        app.footer(p.footerY, s.w);
        paintTheme(s);
    }

    // ---------------------------------------------------------------- meters

    static void meterLine(Reg g, String label, Double pct, Graph.Src hist, double top, String right) {
        long w = g.r.w();
        g.text(0, 0, label, BOLD);
        long lw = Tui.ulen(label) + 1;
        long rw = Tui.ulen(right);
        long room = Math.max(w - (lw + 5 + 1 + rw), 0);
        long spark = hist != NONE && room >= 20 ? room / 3 : 0;
        long mw = Math.max(room - (spark > 0 ? spark + 1 : 0), 0);
        if (mw > 0) g.meterG(lw, 0, mw, pct, T().used);
        g.textR(lw + mw + 5, 0, pct != null ? fmt(8, ZigFmt.fmt(pct, 0) + "%") : "n/a", pctStyle(pct));
        if (spark > 0) g.graphAt(lw + mw + 6, 0, spark, 1, hist, new Graph.Opts().top(top).color(Graph.BY_VALUE).grad(T().used).baseline(T().inactiveFg));
        g.textR(w, 0, right, PLAIN);
    }

    // ---------------------------------------------------------------- power

    static void powerBox(App app, Rect r, Tui.Power pw) {
        Screen s = app.scr;
        Reg in = box(s, r, pwrBoxInk(), "", "power");
        if (in.r.w() < 12 || in.r.h() < 1) return;
        Tui.Dir d = app.dir;
        long x = in.text(0, 0, Sys.u("↯ "), warnSt());
        if (pw.total != null) {
            x += in.text(x, 0, Tui.wattsStr(pw.total), BOLD);
            x += in.text(x, 0, fmt(96, Sys.u(" total · ") + pw.label), PLAIN);
        } else x += in.text(x, 0, "total n/a", PLAIN);
        Double b = d.get("batt");
        if (b != null) {
            String e = fmt(32, "batt " + ZigFmt.fmt(b, 0) + "%" + (Tui.orZero(d.get("ac")) > 0 ? " AC" : ""));
            if (x + 2 + Tui.ulen(e) <= in.r.w()) in.textR(in.r.w(), 0, e, PLAIN);
        }
        Double price = app.info.num("price_per_kwh");
        boolean hasCost = price != null && (app.zoomed() || pw.total != null);
        boolean hasNote = !pw.note.isEmpty();
        long tail = (hasCost ? 1 : 0) + (hasNote ? 1 : 0);
        long partsRows = Math.min(pw.n, Math.max(in.r.h() - (1 + tail), 0));
        long gh = Math.max(in.r.h() - (1 + partsRows + tail), 0);
        long y = 1;
        if (gh > 0) {
            Graph.Src src = pick(app, app.hWatts, app.z.watts);
            double limits = 0;
            for (int i = 0; i < pw.n; i++) limits += Tui.orZero(pw.parts[i].limit());
            double top = Graph.niceTop(Graph.zmax(Graph.zmax(srcMax(src, 2 * in.r.w()), limits), 1));
            in.graphAt(0, y, in.r.w(), gh, src, new Graph.Opts().top(top).grad(T().cpu));
            if (in.r.w() > 10) in.text(0, y, Tui.fit(16, Tui.wattsStr(top), "?"), PLAIN);
            y += gh;
        }
        double ref = pw.total != null ? pw.total : 1;
        long lw = 4;
        for (int i = 0; i < pw.n; i++) {
            ref = Graph.zmax(ref, Tui.orZero(pw.parts[i].w()));
            lw = Math.max(lw, pw.parts[i].label().length());
        }
        for (int i = 0; i < partsRows; i++) {
            Tui.PowerPart pt = pw.parts[i];
            Reg g = in.sub(0, y, in.r.w(), 1);
            y++;
            g.text(0, 0, pt.label(), BOLD);
            if (pt.w() == null) {
                g.textR(g.r.w(), 0, "n/a", PLAIN);
                continue;
            }
            double w = pt.w();
            String ws = Tui.fit(16, Tui.wattsStr(w), "?");
            String share = pt.limit() != null ? fmt(40, ws + " of " + ZigFmt.fmt(pt.limit(), 0) + "W")
                    : pw.total != null ? fmt(40, ws + " " + ZigFmt.padLeft(ZigFmt.fmt(100 * w / ref, 0), 3) + "%") : ws;
            long rw = Tui.ulen(share);
            if (g.r.w() > lw + 1 + rw + 2) g.meterAt(lw + 1, 0, g.r.w() - lw - 1 - rw - 1, 100 * w / (pt.limit() != null ? pt.limit() : ref));
            g.textR(g.r.w(), 0, share, PLAIN);
        }
        if (hasCost && y < in.r.h()) {
            String cur = app.info.get("currency");
            if (cur == null) cur = "$";
            String line;
            if (app.zoomed()) {
                line = fmt(128, Tui.MODE_NAME[app.mode] + " window: " + ZigFmt.fmt(app.z.kwh, 2) + " kWh = " + cur + ZigFmt.fmt(app.z.kwh * price, 2) + " (" + cur
                        + ZigFmt.fmt(price, 2) + "/kWh)");
            } else {
                double t = pw.total;
                boolean wallKnown = pw.label.equals("whole Mac");
                Double bw = app.info.num("baseline_watts");
                double base = bw != null ? bw : 30;
                Double ef = app.info.num("psu_efficiency");
                double eff = ef != null ? ef : 0.9;
                Double plug = d.get("p.wall");
                double wall = plug != null ? plug : wallKnown ? t : (t + base) / eff;
                line = fmt(128, cur + ZigFmt.fmt(wall / 1000 * price, 3) + Sys.u("/h · ") + cur + ZigFmt.fmt(wall * 24 / 1000 * price, 2) + "/day at "
                        + (plug != null || wallKnown ? "" : Sys.u("≈")) + ZigFmt.fmt(wall, 0) + "W" + (plug != null ? " wall" : wallKnown ? "" : " wall est."));
            }
            in.text(0, y, line, PLAIN);
            y++;
        }
        if (hasNote && y < in.r.h()) in.text(0, y, pw.note, PLAIN);
    }

    static String coreSummary(App app, long nc) {
        if (nc == 0) return "";
        Tui.Dir d = app.dir;
        long top = 0;
        double topv = -1;
        long hot = 0;
        for (long i = 0; i < nc; i++) {
            double v = Tui.orZero(d.get("c." + i));
            if (v > topv) {
                topv = v;
                top = i;
            }
            if (v >= 90) hot++;
        }
        String ep = "";
        Double e = d.get("cpu.e");
        if (e != null) {
            Double pp = d.get("cpu.p");
            ep = pp != null ? fmt(40, "E " + ZigFmt.fmt(e, 0) + "% P " + ZigFmt.fmt(pp, 0) + Sys.u("% · ")) : "";
        }
        String hots = hot > 0 ? fmt(32, Sys.u(" · ") + hot + " of " + nc + Sys.u(" ≥90%")) : "";
        return fmt(128, ep + "max c" + top + " " + ZigFmt.fmt(topv, 0) + "%" + hots);
    }

    static long countCores(App app) {
        long n = 0;
        while (n < 512) {
            if (!app.dir.map.containsKey("c." + n)) break;
            n++;
        }
        return n;
    }

    static Double cpuWatts(App app) {
        Tui.Dir d = app.dir;
        Double v = d.get("p.pkg");
        if (v != null) return v;
        v = d.get("p.apu.cpu");
        if (v != null) return v;
        if (d.get("p.sys") != null || d.get("p.gpu") != null) return d.get("p.cpu");
        return null;
    }

    static final class GpuRow {
        String label;
        String pfx;
        Double util, used, total, temp, watts;
        int gi;
        int kind = Tui.GPU_NVIDIA;
    }

    static GpuRow[] gpuRows(App app) {
        List<Tui.GpuDesc> gd = app.gpus();
        int ng = gd.size();
        Tui.Dir d = app.dir;
        GpuRow[] out = new GpuRow[ng];
        for (int gi = 0; gi < ng; gi++) {
            Tui.GpuDesc g = gd.get(gi);
            String pre = g.prefix();
            GpuRow row = new GpuRow();
            row.label = ng > 1 ? "GPU" + gi : "GPU";
            row.gi = gi;
            row.util = d.get(pre + ".u");
            switch (g.kind()) {
                case Tui.GPU_NVIDIA -> {
                    row.used = d.get(pre + ".mem");
                    row.total = d.get(pre + ".memt");
                    row.temp = d.get(pre + ".t");
                    row.watts = d.get(pre + ".pw");
                }
                case Tui.GPU_AMD -> {
                    row.used = d.get(pre + ".vram");
                    row.total = d.get(pre + ".vramt");
                    row.temp = d.get("t.agpu");
                    if (row.temp == null) row.temp = d.get(pre + ".t");
                    row.watts = d.get("p.apu.gfx");
                    if (row.watts == null) row.watts = d.get(pre + ".pw");
                }
                default -> {
                    row.used = d.get(pre + ".mem");
                    row.total = d.get(pre + ".memt");
                    row.temp = d.get(pre + ".t");
                    row.watts = d.get("p.gpu");
                }
            }
            row.kind = g.kind();
            row.pfx = pre;
            out[gi] = row;
        }
        return out;
    }

    static void cpuBox(App app, Rect r, boolean narrow) {
        Screen s = app.scr;
        Tui.Dir d = app.dir;
        int col = T().cpuBox;
        Reg in = box(s, r, col, "", "cpu");
        if (in.r.w() == 0 || in.r.h() == 0) return;
        {
            long hx = 9;
            String cl = app.cachedLabel();
            String host = app.hostName();
            long hostW = tagWidth(new Seg[] {new Seg(host, PLAIN), new Seg(cl, PLAIN)});
            long x = hx + Math.min(hostW, 6);
            String zl = app.zoomed() ? fmt(24, "zoom " + Tui.MODE_NAME[app.mode]) : fmt(24, app.intervalS + "s");
            long end = r.w() - 1;
            end = Math.max(end - tagR1(s, r, end, 0, col, zl, titleSt(), false), 0);
            if (BTheme.opts.battery) {
                Double b = d.get("batt");
                if (b != null) {
                    boolean charging = Tui.orZero(d.get("ac")) > 0;
                    String sym = b >= 99.5 && charging ? Sys.u("■") : charging ? Sys.u("▲") : Sys.u("▼");
                    String bt = fmt(24, "BAT" + sym + " " + ZigFmt.fmt(b, 0) + "% ");
                    long mw = 10;
                    long full = tagWidth(new Seg[] {new Seg(bt, PLAIN)}) + mw;
                    String btShort = bt.isEmpty() ? "" : bt.substring(0, bt.length() - 1);
                    long shortW = tagWidth(new Seg[] {new Seg(btShort, PLAIN)});
                    if (end > x + full + 1) {
                        long bx = end - full;
                        tag1(s, r, bx, 0, col, bt, titleSt(), false);
                        Reg g = new Reg(s, r);
                        long mx = bx + 1 + Tui.ulen(bt);
                        g.put(mx + mw, 0, 0x250C, st(col));
                        Graph.meter(s, r.x() + mx, r.y(), mw, b, new Graph.MeterOpts().grad(T().cpu).empty(T().meterBg).reverse(true));
                        end = bx;
                    } else if (end > x + shortW + 1) {
                        end = Math.max(end - tagR1(s, r, end, 0, col, btShort, titleSt(), false), 0);
                    } else {
                        String tiny = fmt(16, sym + ZigFmt.fmt(b, 0) + "%");
                        if (end > x + Tui.ulen(tiny) + 3) end = Math.max(end - tagR1(s, r, end, 0, col, tiny, titleSt(), false), 0);
                    }
                }
            }
            Double w = app.power(app.dir).total;
            if (w != null) {
                String t = fmt(24, Sys.u("↯") + Tui.fit(16, Tui.wattsStr(w), "?"));
                if (end > hx + hostW + Tui.ulen(t) + 3) end = Math.max(end - tagR1(s, r, end, 0, col, t, warnSt(), false), 0);
            }
            {
                long room = Math.max(end - (hx + 1), 0);
                x = hx;
                if (hostW <= room) {
                    x += tag(s, r, hx, 0, col, new Seg[] {new Seg(host, titleSt()), new Seg(cl, gtext())}, false);
                } else if (room >= 5) {
                    x += tag1(s, r, hx, 0, col, Tui.ucut(host, room - 2), titleSt(), false);
                }
            }
            Sys.Tm tm = Sys.localTm(app.lastT > 0 ? app.lastT : Sys.now());
            String clock = Sys.pad0(tm.hour, 2) + ":" + Sys.pad0(tm.min, 2) + ":" + Sys.pad0(tm.sec, 2);
            long cw = Tui.ulen(clock) + 2;
            long cx = Math.max(r.w() - cw, 0) / 2;
            if (cx > x + 1 && cx + cw + 1 < end) tag1(s, r, cx, 0, col, clock, titleSt(), false);
        }
        if (app.zoomed()) {
            String zl = fmt(80, Sys.fmtLocal(app.z.start).substring(5) + Sys.u(" → ") + Sys.fmtLocal(app.z.end).substring(5) + " (" + app.z.tier + ")");
            if (!bare) tag1(s, r, 2, r.h() - 1, col, zl, warnSt(), true);
        }
        long nc = countCores(app);
        GpuRow[] gr = gpuRows(app);
        int ng = gr.length;
        boolean hasLoad = d.map.containsKey("load1");

        if (narrow) {
            long w = in.r.w();
            long numRows = coreNumberRows(app, nc, w);
            long nd = 0;
            for (GpuRow g : gr) if (hasDetail(app, g)) nd++;
            long ndet = nd > 0 && in.r.h() >= 1 + numRows + ng + nd + (hasLoad ? 1 : 0) + 4 ? 1 : 0;
            long lines = 1 + numRows + ng + ndet * nd + (hasLoad ? 1 : 0);
            boolean summaryOn = nc > 0 && in.r.h() >= lines + 4;
            if (summaryOn) lines++;
            long gh = in.r.h() > lines + 1 ? in.r.h() - lines : 1;
            cpuGraph(app, in.sub(0, 0, w, gh), ng);
            long y = gh;
            if (y < in.r.h()) {
                cpuLine(app, in.sub(0, y, w, 1));
                y++;
            }
            if (y < in.r.h()) y += coreNumbers(app, in.sub(0, y, w, in.r.h() - y), nc);
            if (summaryOn && y < in.r.h()) {
                in.text(0, y, coreSummary(app, nc), gtext());
                y++;
            }
            for (GpuRow g : gr) {
                if (y >= in.r.h()) break;
                gpuLine(app, in.sub(0, y, w, 1), g);
                y++;
                if (ndet == 1 && y < in.r.h() && gpuDetail(app, in.sub(0, y, w, 1), g)) y++;
            }
            if (hasLoad && y < in.r.h()) loadLine(app, in.sub(0, y, w, 1), false);
            return;
        }

        long lw = Math.max(3, ("C" + Math.max(nc - 1, 0)).length());
        long baseRows = 1 + ng + (hasLoad ? 1 : 0);
        long ndetRows = 0;
        for (GpuRow g : gr) if (hasDetail(app, g)) ndetRows++;
        long det = ndetRows > 0 && in.r.h() >= 2 + baseRows + ndetRows + (nc + 1) / 2 ? 1 : 0;
        long fixedRows = baseRows + det * ndetRows;
        long availRows = Math.max(in.r.h() - (2 + fixedRows), 0);
        long cols = nc >= 4 ? 2 : 1;
        while (availRows > 0 && cols * availRows < nc) cols++;
        long coreRows = nc == 0 ? 0 : Math.min(availRows, (nc + cols - 1) / cols);
        boolean tempOn = BTheme.opts.coretemp && d.map.containsKey("t.c.0");
        long maxPanel = in.r.w() * 48 / 100;
        long tempW = tempOn ? 1 + 5 + 6 : 0;
        long gw = tempOn ? 10 : 16;
        long ew;
        long panelW;
        while (true) {
            ew = lw + 1 + gw + 5 + tempW;
            panelW = cols * ew + (cols - 1) + 2;
            if (panelW <= maxPanel || gw == 0) break;
            gw--;
        }
        panelW = Math.min(maxPanel, Math.max(panelW, 44));
        ew = (panelW - 2 - (cols - 1)) / cols;
        gw = Math.max(ew - (lw + 1 + 5 + tempW), 0);
        long panelH = Math.min(in.r.h(), 2 + coreRows + fixedRows);
        long graphW = in.r.w() - panelW;
        cpuGraph(app, in.sub(0, 0, graphW, in.r.h()), ng);
        Rect pr = new Rect(in.r.x() + graphW, in.r.y() + (in.r.h() - panelH) / 2, panelW, panelH);
        frame(s, pr, T().divLine);
        Reg pin = new Reg(s, pr).sub(1, 1, Math.max(pr.w() - 2, 0), Math.max(pr.h() - 2, 0));
        {
            String model = app.cpuModel();
            String freq = "";
            if (BTheme.opts.cpuFreq) {
                Double m = d.get("cpu.mhz");
                if (m != null) freq = m >= 1000 ? fmt(24, ZigFmt.fmt(m / 1000, 1) + " GHz") : fmt(24, ZigFmt.fmt(m, 0) + " MHz");
            }
            long fw = !freq.isEmpty() ? Tui.ulen(freq) + 3 : 0;
            tag1(s, pr, 2, 0, T().divLine, Tui.ucut(model, Math.max(pr.w() - (fw + 6), 0)), titleSt(), false);
            if (!freq.isEmpty()) tagR1(s, pr, pr.w() - 1, 0, T().divLine, freq, titleSt(), false);
            String sum = coreSummary(app, nc);
            if (!sum.isEmpty() && pr.h() > 2) tag1(s, pr, 2, pr.h() - 1, T().divLine, sum, gtext(), true);
        }
        if (pin.r.w() == 0 || pin.r.h() == 0) return;
        long y = 0;
        cpuLine(app, pin.sub(0, y, pin.r.w(), 1));
        y++;
        if (coreRows > 0) {
            for (long i = 0; i < nc; i++) {
                long c = i / coreRows;
                long row = i % coreRows;
                if (c >= cols || y + row >= pin.r.h()) continue;
                long x0 = c * (ew + 1);
                if (c > 0) pin.put(x0 - 1, y + row, 0x2502, divSt());
                coreEntry(app, pin.sub(x0, y + row, ew, 1), i, lw, gw, tempOn);
            }
            y += coreRows;
        }
        if (hasLoad && y < pin.r.h()) {
            loadLine(app, pin.sub(0, y, pin.r.w(), 1), true);
            y++;
        }
        for (GpuRow g : gr) {
            if (y >= pin.r.h()) break;
            gpuLine(app, pin.sub(0, y, pin.r.w(), 1), g);
            y++;
            if (det == 1 && y < pin.r.h() && gpuDetail(app, pin.sub(0, y, pin.r.w(), 1), g)) y++;
        }
    }

    static boolean hasDetail(App app, GpuRow row) {
        Tui.Dir d = app.dir;
        String pre = row.pfx;
        return switch (row.kind) {
            case Tui.GPU_NVIDIA -> d.map.containsKey(pre + ".sm") || d.map.containsKey(pre + ".pl");
            case Tui.GPU_AMD -> d.map.containsKey(pre + ".gttt") || d.map.containsKey(pre + ".pl");
            default -> d.map.containsKey(pre + ".pl");
        };
    }

    static boolean gpuDetail(App app, Reg g, GpuRow row) {
        Tui.Dir d = app.dir;
        String pre = row.pfx;
        String[] parts = new String[4];
        int np = 0;
        boolean warn = false;
        if (row.kind == Tui.GPU_NVIDIA) {
            Double clk = d.get(pre + ".sm");
            if (clk != null) {
                Double tv = d.get(pre + ".thr");
                long thr = tv != null ? Sys.clampUsize(tv, 0xffffffffL) : 0;
                String why = (thr & 0x20) != 0 || (thr & 0x40) != 0 ? Sys.u(" · thermal throttle") : (thr & 0x4) != 0 ? Sys.u(" · power cap") : "";
                if (!why.isEmpty()) warn = true;
                parts[np++] = fmt(48, ZigFmt.fmt(clk, 0) + " MHz" + why);
            }
        }
        if (row.watts != null) {
            Double l = d.get(pre + ".pl");
            if (l != null && l > 0) {
                double w = row.watts;
                parts[np++] = fmt(40, Tui.fit(16, Tui.wattsStr(w), "?") + " of " + ZigFmt.fmt(l, 0) + "W (" + ZigFmt.fmt(100 * w / l, 0) + "%)");
            }
        }
        if (row.kind == Tui.GPU_AMD) {
            Double u = d.get(pre + ".gtt");
            if (u != null) {
                Double t = d.get(pre + ".gttt");
                if (t != null && t > 0) parts[np++] = fmt(40, "shared " + mib(u) + "/" + mib(t));
            }
        }
        if (np == 0) return false;
        long x = 4;
        for (int i = 0; i < np; i++) {
            String t = parts[i];
            long sep = i > 0 ? 3 : 0;
            if (x + sep + Tui.ulen(t) > g.r.w()) break;
            if (i > 0) x += g.text(x, 0, Sys.u(" · "), gtext());
            x += g.text(x, 0, t, warn && i == 0 ? warnSt() : gtext());
        }
        return true;
    }

    static void cpuGraph(App app, Reg g, int ng) {
        long w = g.r.w();
        long h = g.r.h();
        if (w == 0 || h == 0) return;
        Graph.Src cpuSrc = pick(app, app.hCpu, app.z.cpu);
        Grad grad = T().cpu;
        try {
            if (BTheme.opts.singleGraph || h < 4) {
                g.graphAt(0, 0, w, h, cpuSrc, new Graph.Opts().grad(grad));
                return;
            }
            MaxSrc ms = new MaxSrc();
            int ngp = Math.min(ng, app.gpus().size());
            for (int gi = 0; gi < ngp; gi++) {
                if (ms.n == ms.srcs.length) continue;
                ms.srcs[ms.n++] = pick(app, app.hGpu[gi], app.z.gpu[gi]);
            }
            if (ms.n > 0) {
                long up = (h - 1) / 2;
                long dn = h - 1 - up;
                g.graphAt(0, 0, w, up, cpuSrc, new Graph.Opts().grad(grad));
                for (long x = 0; x < w; x++) g.put(x, up, 0x2500, divSt());
                String lbl = Sys.u("total ▲▼ gpu-totals");
                long lx = Math.max(w - Tui.ulen(lbl), 0) / 2;
                if (w > Tui.ulen(lbl) + 2) g.text(lx, up, lbl, gtext());
                g.graphAt(0, up + 1, w, dn, ms, new Graph.Opts().grad(grad).dir(BTheme.opts.invertLower ? Graph.DOWN : Graph.UP));
                return;
            }
            long up = (h + 1) / 2;
            g.graphAt(0, 0, w, up, cpuSrc, new Graph.Opts().grad(grad));
            g.graphAt(0, up, w, h - up, cpuSrc, new Graph.Opts().grad(grad).dir(BTheme.opts.invertLower ? Graph.DOWN : Graph.UP));
        } finally {
            if (BTheme.opts.uptime) {
                Double boot = app.info.num("boot");
                if (boot != null) {
                    long now = app.lastT > 0 ? app.lastT : Sys.now();
                    String u = fmt(40, " " + uptimeStr(Sys.satSub(now, Sys.satI64(boot))));
                    if (h >= 3 && w > Tui.ulen(u) + 2) g.text(0, h - 1, u, gtext());
                }
            }
        }
    }

    static void cpuLine(App app, Reg g) {
        Tui.Dir d = app.dir;
        long w = g.r.w();
        Double cpu = d.get("cpu");
        Double temp = d.get("t.cpu");
        String ttxt = temp != null ? degC(temp) : "";
        Double cw = cpuWatts(app);
        String watts = cw != null ? Tui.fit(16, Tui.wattsStr(cw), "?") : "";
        long right = 5;
        if (!ttxt.isEmpty()) right += 1 + Tui.ulen(ttxt);
        if (!watts.isEmpty()) right += 1 + Tui.ulen(watts);
        long spark = temp != null && w >= 4 + right + 16 ? 5 : 0;
        long mw = Math.max(w - (4 + right + (spark > 0 ? spark + 1 : 0)), 0);
        g.text(0, 0, "CPU", BOLD);
        if (mw > 0) g.meterAt(4, 0, mw, cpu);
        long x = 4 + mw;
        g.textR(x + 5, 0, cpu != null ? fmt(8, ZigFmt.fmt(cpu, 0) + "%") : "", pctStyle(cpu));
        x += 5;
        if (spark > 0) {
            g.graphAt(x + 1, 0, spark, 1, track(app, "t.cpu"), new Graph.Opts().grad(T().temp).color(Graph.BY_VALUE).baseline(T().inactiveFg));
            x += spark + 1;
        }
        if (!ttxt.isEmpty()) {
            x += 1;
            x += g.text(x, 0, ttxt, tempStyle(temp));
        }
        if (!watts.isEmpty() && x + 1 + Tui.ulen(watts) <= w) g.text(x + 1, 0, watts, PLAIN);
    }

    static void coreEntry(App app, Reg g, long i, long lw, long gw, boolean tempOn) {
        g.text(0, 0, fmt(8, "C" + i), BOLD);
        long x = lw + 1;
        String name = "c." + i;
        if (gw > 0) {
            g.graphAt(x, 0, gw, 1, track(app, name), new Graph.Opts().grad(T().cpu).color(Graph.BY_VALUE).baseline(T().inactiveFg));
            x += gw;
        }
        Double v = app.dir.get(name);
        g.textR(x + 5, 0, v != null ? fmt(8, ZigFmt.fmt(v, 0) + "%") : "", pctStyle(v));
        x += 5;
        if (tempOn) {
            String tname = "t.c." + i;
            if (x + 6 <= g.r.w()) g.graphAt(x + 1, 0, 5, 1, track(app, tname), new Graph.Opts().grad(T().temp).color(Graph.BY_VALUE).baseline(T().inactiveFg));
            x += 6;
            Double t = app.dir.get(tname);
            if (t != null) g.textR(Math.min(g.r.w(), x + 6), 0, degC(t), tempStyle(t));
        }
    }

    static long coreNumberRows(App app, long nc, long w) {
        long rows = 1;
        long x = 0;
        Double e = app.info.num("cores.e");
        long brk = e != null ? Sys.clampUsize(e, nc) : -1;
        for (long i = 0; i < nc; i++) {
            double v = Tui.orZero(app.dir.get("c." + i));
            long len = v >= 99.5 ? 3 : v >= 9.5 ? 2 : 1;
            long need = (x > 0 ? 1 : 0) + (brk >= 0 && brk == i && i > 0 ? 2 : 0) + len;
            if (x > 0 && x + need > w) {
                rows++;
                x = 0;
            }
            x += need;
        }
        return nc == 0 ? 0 : rows;
    }

    static long coreNumbers(App app, Reg g, long nc) {
        if (nc == 0) return 0;
        long x = 0, y = 0;
        Double e = app.info.num("cores.e");
        long brk = e != null ? Sys.clampUsize(e, nc) : -1;
        for (long i = 0; i < nc; i++) {
            Double v = app.dir.get("c." + i);
            String t = fmt(8, ZigFmt.fmt(Graph.zclamp(v != null ? v : 0, 0, 100), 0));
            boolean sep = brk >= 0 && brk == i && i > 0;
            long need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + t.length();
            if (x > 0 && x + need > g.r.w()) {
                y++;
                x = 0;
            }
            if (y >= g.r.h()) return y;
            if (x > 0) x++;
            if (sep) {
                g.put(x, y, 0x2502, PLAIN);
                x += 2;
            }
            x += g.text(x, y, t, pctStyle(v));
        }
        return y + 1;
    }

    static void gpuLine(App app, Reg g, GpuRow row) {
        long w = g.r.w();
        String mem = row.used != null && row.total != null ? fmt(32, mib(row.used) + "/" + mib(row.total)) : "";
        String temp = row.temp != null ? degC(row.temp) : "";
        String watts = row.watts != null ? Tui.fit(16, Tui.wattsStr(row.watts), "?") : "";
        long lw = Math.max(4, Tui.ulen(row.label) + 1);
        long[] lens = {6, Tui.ulen(mem), 6, Tui.ulen(temp), Tui.ulen(watts)};
        if (mem.isEmpty()) lens[1] = 0;
        if (row.temp == null) lens[2] = 0;
        long right = 5;
        for (long l : lens) if (l > 0) right += 1 + l;
        int k = lens.length;
        while (k > 0 && lw + 8 + right > w) {
            k--;
            if (lens[k] > 0) right -= 1 + lens[k];
            lens[k] = 0;
        }
        long mw = Math.max(w - (lw + right), 0);
        g.text(0, 0, row.label, BOLD);
        if (mw > 0) g.meterAt(lw, 0, mw, row.util);
        long x = lw + mw;
        g.textR(x + 5, 0, row.util != null ? fmt(8, ZigFmt.fmt(row.util, 0) + "%") : "", pctStyle(row.util));
        x += 5;
        if (lens[0] > 0) {
            g.graphAt(x + 1, 0, 5, 1, pick(app, app.hGpu[row.gi], app.z.gpu[row.gi]), new Graph.Opts().grad(T().cpu).color(Graph.BY_VALUE).baseline(T().inactiveFg));
            x += 6;
        }
        if (lens[1] > 0) {
            x += 1;
            x += g.text(x, 0, mem, PLAIN);
        }
        if (lens[2] > 0) {
            g.graphAt(x + 1, 0, 5, 1, track(app, row.pfx + ".t"), new Graph.Opts().grad(T().temp).color(Graph.BY_VALUE).baseline(T().inactiveFg));
            x += 6;
        }
        if (lens[3] > 0) {
            x += 1;
            x += g.text(x, 0, temp, tempStyle(row.temp));
        }
        if (lens[4] > 0) {
            x += 1;
            x += g.text(x, 0, watts, PLAIN);
        }
    }

    static void loadLine(App app, Reg g, boolean right) {
        Tui.Dir d = app.dir;
        Double l1 = d.get("load1");
        if (l1 == null) return;
        Double l5 = d.get("load5");
        String t = l5 != null
                ? fmt(64, ZigFmt.fmt(l1, 2) + " " + ZigFmt.fmt(l5, 2) + " " + ZigFmt.fmt(Tui.orZero(d.get("load15")), 2))
                : fmt(64, ZigFmt.fmt(l1, 2));
        Double ncv = app.info.num("cores");
        double nc = ncv != null ? ncv : 1;
        long x0 = right ? Math.max(g.r.w() - (10 + Tui.ulen(t)), 0) : 0;
        long x = x0 + g.text(x0, 0, "Load avg: ", PLAIN);
        g.text(x, 0, t, pctStyle(100 * l1 / Graph.zmax(nc, 1)));
    }

    // ---------------------------------------------------------------- memory

    static int[] memInks() {
        BTheme.Theme t = T();
        int u = t.used.e();
        int c = t.cached.e();
        int comp = Term.rgb((Term.r8(u) + Term.r8(c)) / 2, (Term.g8(u) + Term.g8(c)) / 2, (Term.b8(u) + Term.b8(c)) / 2);
        return new int[] {u, t.available.e(), comp, t.cached.m()};
    }

    static final String[] MEM_NAMES_MAC = {"app", "wired", "comp", "cache"};
    static final String[] MEM_NAMES_LINUX = {"used", "kernel", "zram", "cache"};

    static void memBox(App app, Rect r) {
        Screen s = app.scr;
        Tui.Dir d = app.dir;
        Reg in = box(s, r, T().memBox, "", "mem");
        if (in.r.w() < 8 || in.r.h() == 0) return;
        Double pm = d.get("psi.mem");
        if (pm != null && pm >= 1) {
            if (!bare) borderText(s, r, 2, r.h() - 1, fmt(64, " memory pressure " + ZigFmt.fmt(pm, 0) + Sys.u("% stalled · io ") + ZigFmt.fmt(Tui.orZero(d.get("psi.io")), 0) + "% "), warnSt());
        }
        Double totalV = d.get("mem.total");
        if (totalV == null) {
            in.text(0, 0, "no memory data", PLAIN);
            return;
        }
        double total = totalV;
        if (app.memSplit) {
            memSplit(app, in, total);
            return;
        }
        int[] inks = memInks();
        String compName = d.map.containsKey("mem.comp") ? "mem.comp" : d.map.containsKey("zram.mem") ? "zram.mem" : null;
        double[] v = {Tui.orZero(d.get("mem.app")), Tui.orZero(d.get("mem.wired")), compName != null ? Tui.orZero(d.get(compName)) : 0, 0};
        double free = Tui.orZero(d.get("mem.free"));
        double rest = Graph.zmax(0, total - v[0] - v[1] - v[2] - free);
        Double mc = d.get("mem.cache");
        v[3] = Graph.zmin(mc != null ? mc : rest, rest);
        double used = v[0] + v[1] + v[2];
        double pct = 100 * used / Graph.zmax(total, 1);
        String full = fmt(40, mib(used) + "/" + mib(total));
        String right = in.r.w() >= 4 + 6 + 5 + Tui.ulen(full) + 1 ? full : mib(used);
        in.text(0, 0, "RAM", BOLD);
        long bw = Math.max(in.r.w() - (4 + 5 + Tui.ulen(right) + 1), 0);
        if (bw > 0) {
            double acc = 0;
            long drawn = 0;
            for (int k = 0; k < 4; k++) {
                if (k == 2 && compName == null) continue;
                acc += v[k];
                long upto = (long) Sys.round(Graph.zclamp(acc / total, 0, 1) * (double) bw);
                while (drawn < upto) {
                    in.put(4 + drawn, 0, 0x25A0, Term.ink(inks[k]));
                    drawn++;
                }
            }
            while (drawn < bw) {
                in.put(4 + drawn, 0, 0x25A0, Term.ink(T().meterBg));
                drawn++;
            }
        }
        in.textR(4 + bw + 5, 0, fmt(8, ZigFmt.fmt(pct, 0) + "%"), pctStyle(pct));
        in.textR(in.r.w(), 0, right, PLAIN);
        if (in.r.h() < 2) return;
        long x = 0;
        long ly = 1;
        boolean linux = "linux".equals(app.info.get("os"));
        String[] names = linux ? MEM_NAMES_LINUX : MEM_NAMES_MAC;
        Double avail = d.get("mem.avail");
        for (int k = 0; k < 6; k++) {
            if (k == 2 && compName == null) continue;
            if (k == 5 && (!linux || avail == null)) continue;
            String t = k < 4 ? fmt(32, names[k] + " " + mib(v[k])) : k == 4 ? fmt(32, "free " + mib(free)) : fmt(32, "avail " + mib(avail));
            long tst = k < 4 ? PLAIN : st(T().free.m());
            long need = Tui.ulen(t) + (k < 4 ? 1 : 0);
            if (x > 0 && x + need > in.r.w()) {
                if (ly + 1 >= Math.max(in.r.h() - 1, 0)) break;
                ly++;
                x = 0;
            }
            if (k < 4) x += in.text(x, ly, Sys.u("■"), Term.ink(inks[k]));
            x += in.text(x, ly, t, tst) + 1;
        }
        if (in.r.h() < ly + 2) return;
        Graph.Src[] srcs = {track(app, "mem.app"), track(app, "mem.wired"), compName != null ? track(app, compName) : NONE, track(app, "mem.cache")};
        stackedGraph(in.sub(0, ly + 1, in.r.w(), in.r.h() - ly - 1), srcs, inks, total);
    }

    static void stackedGraph(Reg g, Graph.Src[] srcs, int[] inks, double top) {
        long w = g.r.w();
        long h = g.r.h();
        if (w == 0 || h == 0 || !(top > 0)) return;
        int n = (int) (2 * w);
        long dots = h * 4;
        int ns = srcs.length;
        long[][] cum = new long[2][ns + 1];
        for (int cx = 0; cx < w; cx++) {
            for (int sub = 0; sub < 2; sub++) {
                double acc = 0;
                cum[sub][0] = 0;
                for (int k = 0; k < ns; k++) {
                    float x = srcs[k].at(n, 2 * cx + sub);
                    acc += Float.isNaN(x) ? 0 : (double) x;
                    cum[sub][k + 1] = (long) Sys.round(Graph.zclamp(acc / top, 0, 1) * (double) dots);
                }
            }
            for (long row = 0; row < h; row++) {
                long base = (h - 1 - row) * 4;
                long fl = Math.min(4, Math.max(cum[0][ns] - base, 0));
                long fr = Math.min(4, Math.max(cum[1][ns] - base, 0));
                if (fl == 0 && fr == 0) {
                    g.put(cx, row, ' ', 0);
                    continue;
                }
                int best = 0;
                long bestN = 0;
                for (int k = 0; k < ns; k++) {
                    long cnt = 0;
                    for (int sub = 0; sub < 2; sub++) {
                        long lo = Math.max(cum[sub][k], base);
                        long hi = Math.min(cum[sub][k + 1], base + 4);
                        cnt += Math.max(hi - lo, 0);
                    }
                    if (cnt > bestN) {
                        bestN = cnt;
                        best = k;
                    }
                }
                g.put(cx, row, Graph.cell(fl, fr, Graph.UP), Term.ink(inks[best]));
            }
        }
    }

    static Grad memGrad(String series) {
        if (series.endsWith(".avail")) return T().available;
        if (series.endsWith(".cache")) return T().cached;
        if (series.endsWith(".free")) return T().free;
        return T().used;
    }

    static void memSplit(App app, Reg in, double total) {
        Tui.Dir d = app.dir;
        boolean mac = "macos".equals(app.info.get("os"));
        String[][] items = mac
                ? new String[][] {{"App", "mem.app"}, {"Wired", "mem.wired"}, {"Compressed", "mem.comp"}, {"Cached", "mem.cache"}, {"Free", "mem.free"}}
                : new String[][] {{"Used", "mem.app"}, {"Kernel", "mem.wired"}, {"Zram", "zram.mem"}, {"Cached", "mem.cache"}, {"Free", "mem.free"}, {"Available", "mem.avail"}};
        in.text(0, 0, "Total:", BOLD);
        in.textR(in.r.w(), 0, mib(total), BOLD);
        long rows = in.r.h() - 1;
        long k = items.length;
        long per = rows / k;
        for (int i = 0; i < items.length; i++) {
            String label = items[i][0], series = items[i][1];
            Double v = d.get(series);
            Double pct = v != null ? 100 * v / Graph.zmax(total, 1) : null;
            String val = v != null ? mib(v) : "-";
            String ptxt = pct != null ? fmt(8, ZigFmt.fmt(pct, 0) + "%") : "";
            Graph.Src src = track(app, series);
            if (per >= 2) {
                long y = 1 + i * per;
                long x = in.text(0, y, fmt(16, label + ":"), PLAIN);
                in.textR(Math.max(x + 5, 16), y, ptxt, pctStyle(pct));
                in.textR(in.r.w(), y, val, PLAIN);
                in.graphAt(0, y + 1, in.r.w(), per - 1, src, new Graph.Opts().top(total).grad(memGrad(series)));
            } else {
                long y = 1 + i;
                if (y >= in.r.h()) break;
                long lw = in.r.w() >= 30 ? 12 : 6;
                String lab = fmt(16, Tui.ucut(label, lw - 1) + ":");
                in.text(0, y, lab, PLAIN);
                in.textR(lw + 4, y, ptxt, pctStyle(pct));
                long vw = Tui.ulen(val);
                long gx = lw + 5;
                if (in.r.w() > gx + vw + 2) in.graphAt(gx, y, in.r.w() - gx - vw - 1, 1, src, new Graph.Opts().top(total).color(Graph.BY_VALUE).grad(memGrad(series)));
                in.textR(in.r.w(), y, val, PLAIN);
            }
        }
    }

    // ---------------------------------------------------------------- disks

    static final int FS = 0, SWAP = 1, BARE = 2;

    static final class DiskEnt {
        String label;
        int kind;
        double size = 0, used = 0;
        MaxSrc ms = new MaxSrc();
        boolean hasIo = false;
        double rd = 0, wr = 0;
        Double util = null;

        DiskEnt(String label, int kind) {
            this.label = label;
            this.kind = kind;
        }

        long rows(long m) {
            return switch (kind) {
                case FS -> m;
                case SWAP -> m == 4 ? 3 : m >= 2 ? 2 : 1;
                default -> m >= 2 ? 2 : 1;
            };
        }
    }

    static String[] splitComma(String s) {
        return s.split(",", -1);
    }

    static void diskBox(App app, Rect r) {
        Screen s = app.scr;
        Tui.Dir d = app.dir;
        Reg in = box(s, r, T().memBox, "", "disks");
        if (in.r.w() < 12 || in.r.h() == 0) return;
        DiskEnt[] ents = new DiskEnt[24];
        int n = 0;
        String onlyDisk = null;
        int ndisk = 0;
        for (int i = 0; i < d.n; i++) {
            String name = d.names[i];
            if (name.startsWith("d.") && name.endsWith(".u") && name.length() >= 4) {
                ndisk++;
                onlyDisk = name.substring(2, name.length() - 2);
            }
        }
        if (ndisk != 1) onlyDisk = null;
        for (int i = 0; i < d.n; i++) {
            String name = d.names[i];
            if (n + 2 >= ents.length) break;
            if (!name.startsWith("fs.") || !name.endsWith(".size") || name.length() < 8) continue;
            String label = name.substring(3, name.length() - 5);
            DiskEnt e = new DiskEnt(label, FS);
            e.size = Tui.orZero(d.get(name));
            String k1 = fmt(96, "fs." + label + ".used");
            e.used = Tui.orZero(d.get(k1));
            String devKey = fmt(96, "fs." + label + ".dev");
            String devs = app.info.get(devKey);
            if (devs == null) devs = onlyDisk != null ? onlyDisk : "";
            for (String dev : splitComma(devs)) {
                if (dev.isEmpty()) continue;
                Graph.Src src = track(app, fmt(96, "d." + dev + ".u"));
                if (src == NONE) continue;
                if (e.ms.n < e.ms.srcs.length) e.ms.srcs[e.ms.n++] = src;
                e.hasIo = true;
                e.rd += Tui.orZero(d.get(fmt(96, "d." + dev + ".r")));
                e.wr += Tui.orZero(d.get(fmt(96, "d." + dev + ".w")));
            }
            ents[n++] = e;
        }
        double swapTotal = Tui.orZero(d.get("swap.total"));
        if (BTheme.opts.swapDisk && swapTotal > 0) {
            DiskEnt e = new DiskEnt("swap", SWAP);
            e.size = swapTotal;
            e.used = Tui.orZero(d.get("swap.used"));
            ents[n++] = e;
        }
        if (onlyDisk == null) {
            for (int i = 0; i < d.n; i++) {
                String name = d.names[i];
                if (n == ents.length) break;
                if (!name.startsWith("d.") || !name.endsWith(".u") || name.length() < 4) continue;
                String dev = name.substring(2, name.length() - 2);
                boolean claimed = false;
                for (int j = 0; j < n; j++) {
                    DiskEnt e = ents[j];
                    if (e.kind != FS) continue;
                    String dl = app.info.get(fmt(96, "fs." + e.label + ".dev"));
                    for (String x : splitComma(dl != null ? dl : "")) if (x.equals(dev)) claimed = true;
                }
                if (claimed) continue;
                DiskEnt e = new DiskEnt(dev, BARE);
                e.hasIo = true;
                e.ms.srcs[0] = track(app, name);
                e.ms.n = 1;
                e.rd = Tui.orZero(d.get(fmt(96, "d." + dev + ".r")));
                e.wr = Tui.orZero(d.get(fmt(96, "d." + dev + ".w")));
                e.util = d.get(name);
                ents[n++] = e;
            }
        }
        if (n == 0) {
            in.text(0, 0, "no filesystems", PLAIN);
            return;
        }
        long mode = 4;
        while (mode > 1) {
            long need = 0;
            for (int i = 0; i < n; i++) need += ents[i].rows(mode);
            if (need <= in.r.h()) break;
            mode--;
        }
        long y = 0;
        for (int ei = 0; ei < n; ei++) {
            DiskEnt e = ents[ei];
            if (y >= in.r.h()) break;
            Reg g = in.sub(0, y, in.r.w(), e.rows(mode));
            y += e.rows(mode);
            DiskEnt ec = new DiskEnt(e.label, e.kind);
            ec.size = e.size;
            ec.used = e.used;
            ec.ms = e.ms;
            ec.hasIo = e.hasIo;
            ec.rd = e.rd;
            ec.wr = e.wr;
            ec.util = e.util;
            if (e.kind != SWAP) ec.label = Tui.masked(16, 2, "disk", ei + 1, e.label);
            diskEntry(g, ec, mode);
        }
    }

    static void diskEntry(Reg g, DiskEnt e, long mode) {
        long w = g.r.w();
        long lw = Math.min(Math.max(Tui.ulen(e.label), 4), 12);
        Double pct = e.size > 0 ? 100 * e.used / e.size : null;
        if (mode == 1) {
            g.text(0, 0, Tui.ucut(e.label, lw), titleSt());
            if (e.kind == BARE) {
                ioLine(g, lw + 1, e, true);
                return;
            }
            String tail = fmt(40, mib(e.used) + "/" + mib(e.size));
            long mx = lw + 1;
            long room = Math.max(w - (mx + 5 + Tui.ulen(tail) + 1), 0);
            if (room > 0) g.meterG(mx, 0, room, pct, T().used);
            g.textR(mx + room + 5, 0, pct != null ? fmt(8, ZigFmt.fmt(pct, 0) + "%") : "", pctStyle(pct));
            g.textR(w, 0, tail, PLAIN);
            return;
        }
        g.text(0, 0, Tui.ucut(e.label, lw), titleSt());
        String sizeS = e.kind == BARE ? "" : mib(e.size);
        long x = Math.min(e.label.length(), lw);
        long end = Math.max(w - (Tui.ulen(sizeS) + 1), 0);
        String rates = e.hasIo && BTheme.opts.ioStat ? fmt(48, Sys.u(" ▼") + Tui.human(16, e.rd * 1024, "") + Sys.u(" ▲") + Tui.human(16, e.wr * 1024, "") + " ") : "";
        long rx = Math.max(end - Tui.ulen(rates), 0);
        while (x < Math.max(w - Tui.ulen(sizeS), 0)) {
            g.put(x, 0, 0x2500, divSt());
            x++;
        }
        if (!rates.isEmpty() && rx > lw + 2) g.text(rx, 0, rates, PLAIN);
        if (!sizeS.isEmpty()) g.textR(w, 0, sizeS, PLAIN);
        long y = 1;
        if (mode >= 3 || e.kind == BARE) {
            if (e.hasIo && y < g.r.h()) {
                ioLine(g.sub(0, y, w, 1), 0, e, false);
                y++;
            }
        }
        if (e.kind == BARE) return;
        long rowsLeft = Math.max(g.r.h() - y, 0);
        Object[][] fields = {{"Used:", e.used, T().used}, {"Free:", Graph.zmax(0, e.size - e.used), T().free}};
        for (int i = 0; i < Math.min(rowsLeft, 2); i++) {
            double fv = (Double) fields[i][1];
            Double fp = e.size > 0 ? 100 * fv / e.size : null;
            String vs = mib(fv);
            g.text(1, y, (String) fields[i][0], PLAIN);
            g.textR(11, y, fp != null ? fmt(8, ZigFmt.fmt(fp, 0) + "%") : "", pctStyle(fp));
            long mx = 12;
            if (w > mx + Tui.ulen(vs) + 2) g.meterG(mx, y, w - mx - Tui.ulen(vs) - 1, fp, (Grad) fields[i][2]);
            g.textR(w, y, vs, PLAIN);
            y++;
        }
    }

    static void ioLine(Reg g, long x0, DiskEnt e, boolean rates) {
        long w = g.r.w();
        String tail = rates ? fmt(48, Sys.u("▼") + Tui.human(16, e.rd * 1024, "") + Sys.u(" ▲") + Tui.human(16, e.wr * 1024, "") + " "
                + (e.util != null ? fmt(8, ZigFmt.padLeft(ZigFmt.fmt(e.util, 0), 3) + "%") : "")) : "";
        long tx = Math.max(w - Tui.ulen(tail), 0);
        if (!tail.isEmpty() && tx > x0 + 1) g.textR(w, 0, tail, PLAIN);
        g.text(x0 + 1, 0, "IO%", PLAIN);
        long gx = x0 + 5;
        long gend = !tail.isEmpty() ? Math.max(tx - 1, 0) : Math.max(w - 1, 0);
        if (gend > gx + 2) g.graphAt(gx, 0, gend - gx, 1, e.ms, new Graph.Opts().grad(T().cpu).color(Graph.BY_VALUE).baseline(T().inactiveFg));
    }

    // ---------------------------------------------------------------- network

    static void netBox(App app, Rect r) {
        Screen s = app.scr;
        Tui.Dir d = app.dir;
        int col = T().netBox;
        Reg in = box(s, r, col, "", "net");
        if (in.r.w() < 10 || in.r.h() < 2) return;
        String best = "";
        double bestTot = -1;
        Double rxTot = null, txTot = null;
        for (int i = 0; i < d.n; i++) {
            String name = d.names[i];
            if (!name.startsWith("n.") || !name.endsWith(".rxtot") || name.length() < 8) continue;
            String ifn = name.substring(2, name.length() - 6);
            String kind = app.ifaceKind(ifn);
            if (!kind.equals("ether") && !kind.equals("wifi")) continue;
            double rt = Tui.orZero(d.get(name));
            double tt = Tui.orZero(d.get(fmt(96, "n." + ifn + ".txtot")));
            rxTot = (rxTot != null ? rxTot : 0) + rt;
            txTot = (txTot != null ? txTot : 0) + tt;
            if (rt + tt > bestTot) {
                bestTot = rt + tt;
                best = ifn;
            }
        }
        if (best.isEmpty()) {
            for (int i = 0; i < d.n; i++) {
                String name = d.names[i];
                if (name.startsWith("n.") && name.endsWith(".rx") && name.length() >= 5) {
                    String ifn = name.substring(2, name.length() - 3);
                    String kind = app.ifaceKind(ifn);
                    if (kind.equals("ether") || kind.equals("wifi")) {
                        best = ifn;
                        break;
                    }
                }
            }
        }
        {
            long x = 2 + tagWidth(new Seg[] {new Seg("net", PLAIN)});
            String ip = "";
            if (!best.isEmpty() && Tui.privacy == 0) {
                String key = "addr." + best;
                String v = key.length() <= 64 ? app.info.get(key) : app.info.get("");
                ip = v != null ? v : "";
            }
            x += tag1(s, r, x, 0, col, ip, titleSt(), false);
            long end = r.w() - 1;
            if (Tui.privacy < 2) end = Math.max(end - tagR1(s, r, end, 0, col, best, titleSt(), false), 0);
            long syncSt = app.netSync ? titleSt() : inactive();
            if (end > x + 8) tagR(s, r, end, 0, col, new Seg[] {new Seg("s", hiSt()), new Seg("ync", syncSt)}, false);
        }
        {
            Double tsRx = null, tsTx = null;
            for (int i = 0; i < d.n; i++) {
                String name = d.names[i];
                if (!name.startsWith("n.") || name.length() < 6) continue;
                boolean isRx = name.endsWith(".rx");
                if (!isRx && !name.endsWith(".tx")) continue;
                if (!app.ifaceKind(name.substring(2, name.length() - 3)).equals("tailscale")) continue;
                double v = Tui.orZero(d.get(name)) * 1024;
                if (isRx) tsRx = (tsRx != null ? tsRx : 0) + v;
                else tsTx = (tsTx != null ? tsTx : 0) + v;
            }
            if (tsRx != null || tsTx != null) {
                String t = fmt(80, Tui.vpnLabel() + Sys.u(" ▼") + rateStr(tsRx != null ? tsRx : 0) + Sys.u(" ▲") + rateStr(tsTx != null ? tsTx : 0));
                if (!bare) tagR1(s, r, r.w() - 1, r.h() - 1, col, t, gtext(), true);
            }
        }
        Tui.Derived der = app.derive(app.dir);
        boolean zoomed = app.zoomed();
        Graph.Src rxSrc = pick(app, app.hRx, app.z.rx);
        Graph.Src txSrc = pick(app, app.hTx, app.z.tx);
        long ibW = 27;
        boolean side = in.r.w() >= ibW + 20 && in.r.h() >= 6;
        long infoRows = side ? 0 : Math.min(2, Math.max(in.r.h() - 2, 0));
        long gw = side ? in.r.w() - ibW : in.r.w();
        long ghTotal = in.r.h() - infoRows;
        long upH = (ghTotal + 1) / 2;
        long dnH = ghTotal - upH;
        long n = 2 * gw;
        double rxMax = srcMax(rxSrc, n);
        double txMax = srcMax(txSrc, n);
        double rtop = niceRate(rxMax);
        double ttop = niceRate(txMax);
        if (app.netSync) {
            rtop = Graph.zmax(rtop, ttop);
            ttop = rtop;
        }
        in.graphAt(0, 0, gw, upH, rxSrc, new Graph.Opts().top(rtop).dir(Graph.UP).grad(T().download));
        in.graphAt(0, upH, gw, dnH, txSrc, new Graph.Opts().top(ttop).dir(Graph.DOWN).grad(T().upload));
        if (gw > 8) {
            in.text(0, 0, Tui.human(24, rtop, ""), gtext());
            if (dnH > 0) in.text(0, ghTotal - 1, Tui.human(24, ttop, ""), gtext());
        }
        double rx = der.rx != null ? der.rx : 0;
        double tx = der.tx != null ? der.tx : 0;
        if (side) {
            long per = in.r.h() >= 10 ? 3 : in.r.h() >= 8 ? 2 : 1;
            long gap = in.r.h() >= 2 * per + 3 ? 1 : 0;
            long bh = 2 * per + gap + 2;
            Rect br = new Rect(in.r.x() + gw, in.r.y() + Math.max(in.r.h() - bh, 0) / 2, ibW, Math.min(bh, in.r.h()));
            frame(s, br, T().divLine);
            tag1(s, br, 2, 0, T().divLine, "download", titleSt(), false);
            tag1(s, br, 2, br.h() - 1, T().divLine, "upload", titleSt(), true);
            Reg g = new Reg(s, br).sub(1, 1, br.w() - 2, Math.max(br.h() - 2, 0));
            netInfo(g, 0, per, Sys.u("▼"), T().download.e(), rx, rxMax, rxTot, zoomed);
            netInfo(g, per + gap, per, Sys.u("▲"), T().upload.e(), tx, txMax, txTot, zoomed);
        } else if (infoRows > 0) {
            long y0 = ghTotal;
            String t1 = fmt(96, Sys.u("▼ ") + rateStr(rx) + Sys.u("  ▲ ") + rateStr(tx));
            in.text(0, y0, t1, PLAIN);
            if (infoRows > 1) {
                String t2 = rxTot != null
                        ? fmt(96, Sys.u("Total ▼ ") + mib(rxTot) + Sys.u(" ▲ ") + mib(txTot != null ? txTot : 0))
                        : fmt(96, Sys.u("Top ▼ ") + rateStr(rxMax) + Sys.u(" ▲ ") + rateStr(txMax));
                in.text(0, y0 + 1, t2, PLAIN);
            }
        }
    }

    static void netInfo(Reg g, long y, long rows, String arrow, int col, double now, double top, Double total, boolean zoomed) {
        if (rows == 0 || y >= g.r.h()) return;
        g.text(0, y, arrow, st(col));
        g.text(2, y, fmt(64, rateStr(now) + " (" + mbps(now) + ")"), PLAIN);
        if (rows > 1 && y + 1 < g.r.h()) {
            g.text(0, y + 1, arrow, st(col));
            g.text(2, y + 1, zoomed ? "Peak:" : "Top:", PLAIN);
            g.textR(g.r.w(), y + 1, rateStr(top), PLAIN);
        }
        if (rows > 2 && y + 2 < g.r.h() && total != null) {
            g.text(0, y + 2, arrow, st(col));
            g.text(2, y + 2, "Total:", PLAIN);
            g.textR(g.r.w(), y + 2, mib(total), PLAIN);
        }
    }
}
