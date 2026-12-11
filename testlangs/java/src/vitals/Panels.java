package vitals;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import vitals.Btop.Rect;
import vitals.Btop.Reg;
import vitals.Btop.Seg;
import vitals.Term.Screen;
import vitals.Tui.App;

/** The btop view's process and sensors boxes (panels.zig). */
public final class Panels {
    private Panels() {}

    public static final int MAX_ROWS = 500;
    public static final int MAX_SENSORS = 1024;

    /** Hotkeys of the sort keys, in Procs.Key order. */
    public static final char[] SORT_KEYS = {'c', 'm', 'd', 'n', 'e'};

    public static final class State {
        public Procs.Key key = Procs.Key.CPU;
        public long scroll = 0;
        public Procs.Header hdr = new Procs.Header();
        public Procs.Row[] rows = new Procs.Row[MAX_ROWS];
        public int nrows = 0;
        public boolean haveProcs = false;
        public List<Sensors.Entry> ents = new ArrayList<>();
        public int nents = 0;
        public boolean haveSensors = false;
        public long pReqNs = 0, sReqNs = 0;
        public boolean wantProcs = false, wantSensors = false;
        public long visible = 20;

        public void reset() {
            nrows = 0;
            nents = 0;
            ents = new ArrayList<>();
            haveProcs = false;
            haveSensors = false;
            pReqNs = 0;
            sReqNs = 0;
            scroll = 0;
            hdr = new Procs.Header();
        }

        public void onProcs(byte[] payload) {
            nrows = Procs.parse(Sys.str(payload), hdr, rows);
            haveProcs = true;
        }

        public void onSensors(byte[] payload) {
            ents = Sensors.parse(Sys.str(payload), MAX_SENSORS);
            nents = ents.size();
            haveSensors = true;
        }

        long wantRows() {
            return Math.min(MAX_ROWS, Math.max(40, scroll + visible + 20));
        }

        public void maybeRequest(Proto.Conn cn, Tui.Info info, long intervalS) {
            long now = Sys.monoNs();
            long scanS = hdr.interval >= 1 && hdr.interval <= 60 ? (long) hdr.interval : 0;
            long every = haveProcs && hdr.window == 0 ? 1_000_000_000L : Math.max(Math.max(intervalS, 2), scanS) * 1_000_000_000L;
            if (wantProcs && supportsProcs(info) && (pReqNs == 0 || Sys.satSub(now, pReqNs) >= every)) {
                pReqNs = now;
                byte[] b = new byte[8];
                b[0] = 4;
                b[4] = 'p';
                b[5] = (byte) key.ordinal();
                long n = wantRows();
                b[6] = (byte) n;
                b[7] = (byte) (n >> 8);
                try {
                    cn.send(b, 0, 8);
                } catch (VErr e) { /* ignore */ }
            }
            if (wantSensors && supportsSensors(info) && (sReqNs == 0 || Sys.satSub(now, sReqNs) >= 5_000_000_000L)) {
                sReqNs = now;
                byte[] b = {1, 0, 0, 0, 'n'};
                try {
                    cn.send(b, 0, 5);
                } catch (VErr e) { /* ignore */ }
            }
        }

        /** Standalone TUI: answers from an in-process scanner and collector. */
        public void localRefresh(Procs.Scanner sc, Procs.PowerMean pw, Collector col, Series.Sample sample, Double cpuW) {
            Codec.Buf b = new Codec.Buf();
            if (wantProcs) {
                if (key == Procs.Key.NET) sc.wantNet(Sys.monoNs());
                long now0 = Sys.monoNs();
                boolean scan = sc.periodNs <= Procs.PERIOD_SMALL_NS || sc.windowS == 0 || sc.due(now0, 100_000_000L);
                if (scan) sc.scan(now0, pw.take(cpuW != null ? cpuW : Double.NaN));
                if (scan || pReqNs == 0) {
                    pReqNs = now0;
                    sc.write(b, new Procs.Opts(key, (int) wantRows(), true));
                    onProcs(b.toArray());
                }
            }
            long now = Sys.monoNs();
            if (wantSensors && (sReqNs == 0 || Sys.satSub(now, sReqNs) >= 5_000_000_000L)) {
                sReqNs = now;
                b.clear();
                b.str8("t=0\n\n");
                try {
                    col.sensorList(b, sample);
                } catch (RuntimeException e) {
                    return;
                }
                onSensors(b.toArray());
            }
        }

        public boolean onKey(int k, Tui.Info info) {
            for (int i = 0; i < SORT_KEYS.length; i++) {
                if (k == SORT_KEYS[i]) {
                    if (!hasKey(info, Procs.Key.fromIndex(i))) return false;
                    key = Procs.Key.fromIndex(i);
                    scroll = 0;
                    pReqNs = 0;
                    return true;
                }
            }
            return false;
        }

        public void scrollBy(long n) {
            long max = maxScroll();
            scroll = Math.max(0, Math.min(scroll + n, max));
            pReqNs = 0;
        }

        long maxScroll() {
            long total = Math.max(Math.max(hdr.procs - hdr.unreadable, 0), nrows);
            return Math.max(Math.min(total, MAX_ROWS) - visible, 0);
        }
    }

    public static boolean supportsProcs(Tui.Info info) {
        String v = info.get("procs");
        return v != null && !v.isEmpty();
    }

    public static boolean supportsSensors(Tui.Info info) {
        return info.get("sensors") != null;
    }

    public static boolean hasKey(Tui.Info info, Procs.Key k) {
        String v = info.get("procs");
        for (String name : (v != null ? v : "").split(",", -1)) if (name.equals(Procs.keyName(k))) return true;
        return false;
    }

    // ---------------------------------------------------------------- drawing

    static String cutTo(String s, long n) {
        return Tui.ucut(s, n);
    }

    static String rate(double x) {
        if (x < 0.5) return "0";
        return Tui.human(24, x, "");
    }

    static String trimStart(String s) {
        int i = 0;
        while (i < s.length() && s.charAt(i) == ' ') i++;
        return s.substring(i);
    }

    public static String argsTail(String name, String args) {
        if (!args.isEmpty() && args.charAt(0) == '/' && !name.isEmpty()) {
            int pos = 0;
            while (true) {
                int at = args.indexOf(name, pos);
                if (at < 0) break;
                int end = at + name.length();
                if (at > 0 && args.charAt(at - 1) == '/' && (end == args.length() || args.charAt(end) == ' ')) {
                    String pre = args.substring(0, at);
                    if (pre.indexOf(' ') < 0 || pre.contains(".app/")) return trimStart(args.substring(end));
                }
                pos = at + 1;
            }
        }
        int sp = args.indexOf(' ');
        if (sp < 0) sp = args.length();
        String argv0 = args.substring(0, sp);
        int slash = argv0.lastIndexOf('/');
        if (slash < 0) return args;
        String base = argv0.substring(slash + 1);
        String rest = trimStart(args.substring(sp));
        if (base.equals(name) || (name.length() >= 15 && base.startsWith(name))) return rest;
        return args.substring(argv0.length() - base.length());
    }

    static final int C_PID = 0, C_NAME = 1, C_USER = 2, C_CPU = 3, C_MEM = 4, C_DISK = 5, C_NET = 6, C_ENERGY = 7;

    public static void procBox(App app, Rect r) {
        Screen s = app.scr;
        State pv = app.pv;
        pv.wantProcs = true;
        app.procsOnScreen = app.hits.add(r.x(), r.y(), r.w(), r.h(), Tui.Act.PROCS_ACT);
        int col = Btop.T().procBox;
        Reg in = Btop.box(s, r, col, "", "proc");
        {
            long fullW = 0, shortW = 0;
            for (int i = 0; i < SORT_KEYS.length; i++) {
                Procs.Key k = Procs.Key.fromIndex(i);
                if (!hasKey(app.info, k)) continue;
                fullW += 2 + 2 + Procs.KEY_NAMES[i].length() + (pv.key == k ? 1 : 0);
                shortW += 2 + 1 + (pv.key == k ? 1 : 0);
            }
            long titleW = 9;
            int mode = fullW + titleW <= r.w() ? 2 : shortW + titleW <= r.w() ? 1 : 0;
            long end = Math.max(r.w() - 1, 0);
            int i = SORT_KEYS.length;
            while (i > 0) {
                i--;
                Procs.Key k = Procs.Key.fromIndex(i);
                if (!hasKey(app.info, k)) continue;
                boolean active = pv.key == k;
                if (mode == 0 && !active) continue;
                String t2 = mode == 2 ? Btop.fmt(16, " " + Procs.KEY_NAMES[i] + (active ? Sys.u("▼") : "")) : active ? Sys.u("▼") : "";
                Seg[] segs = {new Seg(String.valueOf(SORT_KEYS[i]), Btop.hiSt()), new Seg(t2, active ? Btop.titleSt() : Btop.inactive())};
                if (end < titleW + Btop.tagWidth(segs)) break;
                long w = Btop.tagR(s, r, end, 0, col, segs, false);
                if (w == 0) break;
                app.hits.add(r.x() + end - w, r.y(), w, 1, Tui.Act.key(SORT_KEYS[i]));
                end -= w;
            }
        }
        if (in.r.w() < 14 || in.r.h() < 2) return;
        if (!pv.haveProcs) {
            String lm = app.loadingMsg();
            String m = lm != null ? lm : Sys.u("loading…");
            in.text(Math.max(in.r.w() - Tui.ulen(m), 0) / 2, in.r.h() / 2, cutTo(m, in.r.w()), Btop.PLAIN);
            return;
        }
        long W = in.r.w();
        long H = in.r.h();
        pv.visible = H - 1;
        if (pv.scroll > pv.maxScroll()) pv.scroll = pv.maxScroll();
        Procs.Header hdr = pv.hdr;
        boolean anyArgs = false, netData = false;
        for (int i = 0; i < pv.nrows; i++) {
            Procs.Row row = pv.rows[i];
            if (!row.args.isEmpty()) anyArgs = true;
            if (!Double.isNaN(row.rx) || !Double.isNaN(row.tx)) netData = true;
        }
        int[] wc = {C_PID, C_USER, C_CPU, C_MEM, C_DISK, C_NET, C_ENERGY};
        long[] ww = {8, 9, 6, 7, 8, 8, 7};
        boolean[] on = {
            true,
            Tui.privacy == 0 && W >= 66,
            true,
            true,
            hdr.keys[Procs.Key.DISK.ordinal()],
            hdr.keys[Procs.Key.NET.ordinal()] && (netData || pv.key == Procs.Key.NET),
            hdr.keys[Procs.Key.ENERGY.ordinal()],
        };
        long nameMin = 14;
        int[] dropOrder = {C_USER, C_NET, C_DISK, C_ENERGY, C_PID, C_MEM};
        while (true) {
            long used = 0;
            for (int i = 0; i < wc.length; i++) if (on[i]) used += ww[i];
            if (used + nameMin <= W) break;
            boolean dropped = false;
            for (int dc : dropOrder) {
                for (int i = 0; i < wc.length; i++) {
                    if (wc[i] == dc && on[i] && !isSortCol(dc, pv.key)) {
                        on[i] = false;
                        dropped = true;
                        break;
                    }
                }
                if (dropped) break;
            }
            if (!dropped) break;
        }
        long fixed = 0;
        for (int i = 0; i < wc.length; i++) if (on[i]) fixed += ww[i];
        long nameW = Math.max(W - fixed, 0);
        {
            long x = 0;
            long hs = Btop.titleSt();
            String prog = Tui.privacy == 0 && anyArgs && nameW >= 18 ? "Program  Command" : "Program";
            if (!on[0]) {
                in.text(0, 0, prog, hs);
                x = nameW;
            }
            for (int i = 0; i < wc.length; i++) {
                if (!on[i]) continue;
                int c = wc[i];
                if (c == C_PID) {
                    in.textR(x + ww[i] - 1, 0, "Pid", hs);
                    x += ww[i];
                    in.text(x, 0, prog, hs);
                    x += nameW;
                    continue;
                }
                String label = switch (c) {
                    case C_USER -> "User";
                    case C_CPU -> "Cpu%";
                    case C_MEM -> "Mem";
                    case C_DISK -> "Disk/s";
                    case C_NET -> "Net/s";
                    case C_ENERGY -> hdr.energyEst ? "W est" : "Watts";
                    default -> "";
                };
                boolean sortMark = isSortCol(c, pv.key);
                if (c == C_USER) in.text(x, 0, label, hs);
                else in.textR(x + ww[i], 0, label, sortMark ? Btop.hiSt() : hs);
                x += ww[i];
            }
        }
        long y = 1;
        long ri = pv.scroll;
        while (y < H && ri < pv.nrows) {
            Procs.Row row = pv.rows[(int) ri];
            long x = 0;
            if (!on[0]) {
                procName(in, 0, y, nameW, row, ri);
                x = nameW;
            }
            for (int i = 0; i < wc.length; i++) {
                if (!on[i]) continue;
                long cw = ww[i];
                switch (wc[i]) {
                    case C_PID -> {
                        in.textR(x + cw - 1, y, Btop.fmt(24, Integer.toString(row.pid)), Btop.gtext());
                        x += cw;
                        procName(in, x, y, nameW, row, ri);
                        x += nameW;
                        continue;
                    }
                    case C_USER -> in.text(x, y, cutTo(row.user, cw - 1), Btop.inactive());
                    case C_CPU -> in.textR(x + cw, y,
                            Double.isNaN(row.cpu) ? "-" : row.cpu >= 100 ? Btop.fmt(24, ZigFmt.fmt(row.cpu, 0)) : Btop.fmt(24, ZigFmt.fmt(row.cpu, 1)),
                            Btop.pctStyle(Double.isNaN(row.cpu) ? null : Graph.zmin(row.cpu, 100)));
                    case C_MEM -> in.textR(x + cw, y, Double.isNaN(row.mem) ? "-" : Tui.human(24, row.mem, ""), Btop.PLAIN);
                    case C_DISK -> in.textR(x + cw, y, Double.isNaN(row.rd) && Double.isNaN(row.wr) ? "-" : rate(z(row.rd) + z(row.wr)), Btop.PLAIN);
                    case C_NET -> in.textR(x + cw, y, Double.isNaN(row.rx) && Double.isNaN(row.tx) ? "-" : rate(z(row.rx) + z(row.tx)), Btop.PLAIN);
                    case C_ENERGY -> in.textR(x + cw, y,
                            Double.isNaN(row.watts) ? "-" : row.watts >= 10 ? Btop.fmt(24, ZigFmt.fmt(row.watts, 1)) : Btop.fmt(24, ZigFmt.fmt(row.watts, 2)), Btop.PLAIN);
                    default -> {}
                }
                x += cw;
            }
            y++;
            ri++;
        }
        if (pv.nrows == 0) in.text(0, 1, "no readable processes", Btop.inactive());
        if (!Btop.bare && r.h() >= 3) {
            long total = Math.max(Math.max(hdr.procs - hdr.unreadable, 0), pv.nrows);
            long first = Math.min(pv.scroll + 1, pv.nrows);
            long last = Math.min(pv.scroll + H - 1, pv.nrows);
            boolean scrollable = total > H - 1;
            String pos = scrollable ? Btop.fmt(48, Sys.u("↑↓ ") + first + "-" + last + "/" + total) : Btop.fmt(48, total + " processes");
            long w1 = Btop.tag(s, r, 2, r.h() - 1, col, new Seg[] {new Seg(pos, Btop.gtext())}, true);
            if (hdr.unreadable > 0) {
                String t = Btop.fmt(48, hdr.unreadable + " other users' not readable");
                if (2 + w1 + Tui.ulen(t) + 6 <= r.w()) Btop.tagR(s, r, Math.max(r.w() - 1, 0), r.h() - 1, col, new Seg[] {new Seg(t, Btop.inactive())}, true);
            }
        }
    }

    static double z(double v) {
        return Double.isNaN(v) ? 0 : v;
    }

    static boolean isSortCol(int c, Procs.Key k) {
        return switch (k) {
            case CPU -> c == C_CPU;
            case MEM -> c == C_MEM;
            case DISK -> c == C_DISK;
            case NET -> c == C_NET;
            case ENERGY -> c == C_ENERGY;
        };
    }

    static void procName(Reg in, long x, long y, long w, Procs.Row row, long i) {
        if (w < 2) return;
        String name = Tui.privacy >= 2 ? Btop.fmt(32, "process " + (i + 1)) : !row.name.isEmpty() ? row.name : "?";
        long nw = Math.min(Tui.ulen(name), w - 1);
        in.text(x, y, cutTo(name, nw), Btop.PLAIN);
        if (Tui.privacy > 0 || row.args.isEmpty()) return;
        long room = Math.max(w - (nw + 2), 0);
        if (room < 6) return;
        String tail = argsTail(row.name, row.args);
        if (!tail.isEmpty()) in.text(x + nw + 1, y, cutTo(tail, room), Btop.inactive());
    }

    // ---------------------------------------------------------------- sensors

    static String unitText(Sensors.Entry e) {
        double v = e.value;
        if (Double.isNaN(v)) return !e.text.isEmpty() ? e.text : "-";
        String u = e.unit;
        String r;
        switch (u) {
            case "C" -> r = ZigFmt.fmt(v, 0) + Sys.u("°C");
            case "rpm" -> r = ZigFmt.fmt(v, 0) + "rpm";
            case "V" -> r = ZigFmt.fmt(v, 2) + "V";
            case "A" -> r = ZigFmt.fmt(v, 2) + "A";
            case "W" -> r = Math.abs(v) < 10 ? ZigFmt.fmt(v, 2) + "W" : ZigFmt.fmt(v, 1) + "W";
            case "%" -> r = ZigFmt.fmt(v, 0) + "%";
            case "min" -> {
                long m = (long) Math.max(v, 0);
                r = Long.toUnsignedString(Long.divideUnsigned(m, 60)) + "h" + Sys.pad0(Long.remainderUnsigned(m, 60), 2) + "m";
            }
            case "mAh" -> r = ZigFmt.fmt(v, 0) + "mAh";
            case "Wh" -> r = ZigFmt.fmt(v, 1) + "Wh";
            default -> r = ZigFmt.fmt(v, 0);
        }
        return Btop.fmt(24, r);
    }

    static long valueStyle(Sensors.Entry e) {
        double v = e.value;
        if (Double.isNaN(v)) return Btop.inactive();
        if (e.unit.equals("C")) return Btop.tempStyle(v);
        if (!Double.isNaN(e.max) && e.max > 0) return Btop.pctStyle(100 * v / e.max);
        return Btop.PLAIN;
    }

    static final class GroupSpan {
        String name;
        int first, n, shown = 0;
        Double max = null;
        boolean temps = false;

        GroupSpan(String name, int first) {
            this.name = name;
            this.first = first;
        }
    }

    static Integer[] groupOrder(List<Sensors.Entry> ents, int n) {
        Integer[] idx = new Integer[n];
        for (int i = 0; i < n; i++) idx[i] = i;
        int ng = Sensors.GROUPS.length;
        Arrays.sort(idx, (a, b) -> {
            int ga = Sensors.groupRank(ents.get(a).group);
            int gb = Sensors.groupRank(ents.get(b).group);
            if (ga != gb) return Integer.compare(ga, gb);
            if (ga == ng) {
                int o = ents.get(a).group.compareTo(ents.get(b).group);
                if (o != 0) return o;
            }
            return Integer.compare(a, b);
        });
        return idx;
    }

    public static void sensorsBox(App app, Rect r) {
        Screen s = app.scr;
        State pv = app.pv;
        pv.wantSensors = true;
        int col = Btop.T().cpuBox;
        Reg in = Btop.box(s, r, col, "", "sensors");
        if (in.r.w() < 12 || in.r.h() < 1) return;
        if (!pv.haveSensors) {
            String lm = app.loadingMsg();
            String m = lm != null ? lm : Sys.u("loading…");
            in.text(Math.max(in.r.w() - Tui.ulen(m), 0) / 2, in.r.h() / 2, cutTo(m, in.r.w()), Btop.PLAIN);
            return;
        }
        if (pv.nents == 0) {
            in.text(0, 0, "no sensors readable on this host", Btop.inactive());
            return;
        }
        List<Sensors.Entry> ents = pv.ents;
        int n = pv.nents;
        Integer[] idx = groupOrder(ents, n);
        List<GroupSpan> spans = new ArrayList<>();
        for (int i = 0; i < n; i++) {
            Sensors.Entry e = ents.get(idx[i]);
            String g = e.group;
            if (spans.isEmpty() || !spans.get(spans.size() - 1).name.equals(g)) {
                if (spans.size() == 32) break;
                spans.add(new GroupSpan(g, i));
            }
            GroupSpan sp = spans.get(spans.size() - 1);
            sp.n++;
            if (!Double.isNaN(e.value) && e.unit.equals("C")) {
                sp.temps = true;
                sp.max = sp.max != null ? Graph.zmax(sp.max, e.value) : e.value;
            }
        }
        int ns = spans.size();
        long cwMin = 24;
        long ncols = Math.max(1, Math.min(in.r.w() / cwMin, 6));
        long cw = in.r.w() / ncols;
        long budget = ncols * in.r.h();
        if (budget < 2L * ns) {
            for (int gi = 0; gi < ns; gi++) {
                GroupSpan sp = spans.get(gi);
                long cx = gi / in.r.h();
                if (cx >= ncols) break;
                Reg g = in.sub(cx * cw, 0, cw - 1, in.r.h());
                long y = gi % in.r.h();
                Integer best = null;
                for (int k = sp.first; k < sp.first + sp.n; k++) {
                    int e = idx[k];
                    double v = ents.get(e).value;
                    if (Double.isNaN(v)) continue;
                    if (sp.temps && !ents.get(e).unit.equals("C")) continue;
                    if (best == null || v > ents.get(best).value) best = e;
                }
                g.text(0, y, sp.name, Btop.titleSt());
                String cnt = Btop.fmt(16, " " + sp.n);
                if (Tui.ulen(sp.name) + Tui.ulen(cnt) + 10 <= g.r.w()) g.text(Tui.ulen(sp.name), y, cnt, Btop.inactive());
                if (best != null) g.textR(g.r.w(), y, unitText(ents.get(best)), valueStyle(ents.get(best)));
            }
            return;
        }
        long left = Math.max(budget - ns, 0);
        boolean progress = true;
        while (left > 0 && progress) {
            progress = false;
            for (GroupSpan sp : spans) {
                if (left == 0) break;
                if (sp.shown < sp.n) {
                    sp.shown++;
                    left--;
                    progress = true;
                }
            }
        }
        long cx = 0, cy = 0;
        for (GroupSpan sp : spans) {
            if (cx >= ncols) break;
            if (cy + 1 >= in.r.h() && sp.shown > 0 && cy > 0) {
                cx++;
                cy = 0;
                if (cx >= ncols) break;
            }
            Reg g = in.sub(cx * cw, 0, cw - 1, in.r.h());
            g.text(0, cy, sp.name, Btop.titleSt());
            if (sp.shown < sp.n) {
                String more = sp.temps && sp.max != null
                        ? Btop.fmt(32, "+" + (sp.n - sp.shown) + " max " + ZigFmt.fmt(sp.max, 0) + Sys.u("°C"))
                        : Btop.fmt(32, "+" + (sp.n - sp.shown));
                if (Tui.ulen(sp.name) + 1 + Tui.ulen(more) <= g.r.w()) g.textR(g.r.w(), cy, more, Btop.inactive());
            }
            cy++;
            Integer[] pick = Arrays.copyOfRange(idx, sp.first, sp.first + sp.n);
            if (sp.shown < sp.n) {
                Arrays.sort(pick, (a, b) -> {
                    double va = Double.isNaN(ents.get(a).value) ? -1e9 : ents.get(a).value;
                    double vb = Double.isNaN(ents.get(b).value) ? -1e9 : ents.get(b).value;
                    return va > vb ? -1 : vb > va ? 1 : 0;
                });
            }
            int shown = 0;
            for (int k = 0; k < sp.n; k++) {
                int e = pick[k];
                if (shown == sp.shown) break;
                if (cy >= in.r.h()) {
                    cx++;
                    cy = 0;
                    if (cx >= ncols) break;
                }
                Reg gg = in.sub(cx * cw, 0, cw - 1, in.r.h());
                Sensors.Entry ent = ents.get(e);
                String val = unitText(ent);
                String label = Tui.privacy >= 2 ? Sys.fmtCut(32, sp.name + " " + (k + 1)) : ent.label;
                long room = Math.max(gg.r.w() - (Tui.ulen(val) + 1), 0);
                gg.text(0, cy, cutTo(label, room), Btop.PLAIN);
                gg.textR(gg.r.w(), cy, val, valueStyle(ent));
                cy++;
                shown++;
            }
        }
    }
}
