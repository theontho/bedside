package vitals;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import vitals.Term.Screen;

/**
 * `vitals` TUI (tui.zig): classic and btop views, history zoom and
 * scrollback, jobs view, host switching, fleet view.
 */
public final class Tui {
    private Tui() {}

    public static final int HIST = 600;
    static final int[] BLOCKS = {' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588};

    // ---------------------------------------------------------------- helpers

    /** A value lookup by series name (null when absent). */
    public interface Look {
        Double get(String name);
    }

    public static long pctColor(Double p) {
        if (p == null) return Term.DIM;
        double v = p;
        if (v >= 85) return Term.fgc(Term.RED);
        if (v >= 60) return Term.fgc(Term.YELLOW);
        return Term.fgc(Term.GREEN);
    }

    public static long pctColor(double v) {
        return pctColor(Double.valueOf(v));
    }

    /** Compact binary size: 7.1G, 512M, 660B. */
    public static String human(double nIn, String suffix) {
        double n = nIn;
        String[] units = {"B", "K", "M", "G", "T"};
        for (int i = 0; i < units.length; i++) {
            if (Math.abs(n) < 1000 || i == units.length - 1) {
                if (i == 0) return ZigFmt.fmt(n, 0) + "B" + suffix;
                if (Math.abs(n) < 100) return ZigFmt.fmt(n, 1) + units[i] + suffix;
                return ZigFmt.fmt(n, 0) + units[i] + suffix;
            }
            n /= 1024;
        }
        return "?";
    }

    /** human() into a Zig buffer of `cap` bytes ("?" when it does not fit). */
    public static String human(int cap, double n, String suffix) {
        String s = human(n, suffix);
        return s.length() <= cap ? s : "?";
    }

    public static String wattsStr(double w) {
        if (w < 10) return ZigFmt.fmt(w, 1) + "W";
        return ZigFmt.fmt(w, 0) + "W";
    }

    /** Codepoints of s; bytes when it is not valid UTF-8. */
    public static int ulen(String s) {
        int n = 0;
        int i = 0;
        int len = s.length();
        while (i < len) {
            int sl = Term.seqLen(s.charAt(i) & 0xff);
            if (sl == 0 || i + sl > len || Term.decode(s, i, sl) < 0) return len;
            i += sl;
            n++;
        }
        return n;
    }

    public static final int STATUS_MAX = 512;

    /** The first n codepoints of s (invalid UTF-8 counts bytes). */
    public static String ucut(String s, long n) {
        int k = 0;
        int i = 0;
        while (i < s.length() && k < n) {
            int l = Term.seqLen(s.charAt(i) & 0xff);
            if (l == 0) l = 1;
            if (i + l > s.length()) break;
            i += l;
            k++;
        }
        return s.substring(0, i);
    }

    /** s if it fits a Zig buffer of cap bytes, else null (bufPrint failed). */
    static String fit(int cap, String s) {
        return s.length() <= cap ? s : null;
    }

    /** s if it fits cap bytes, else `alt` (bufPrint ... catch alt). */
    static String fit(int cap, String s, String alt) {
        return s.length() <= cap ? s : alt;
    }

    static boolean isDigit(char c) {
        return c >= '0' && c <= '9';
    }

    // ---------------------------------------------------------------- history

    public static final class Hist implements Graph.Src {
        public final float[] v = new float[HIST];
        public int head = 0;
        public int len = 0;

        public void push(Double x) {
            v[head] = x != null ? (float) (double) x : Float.NaN;
            head = (head + 1) % HIST;
            len = Math.min(len + 1, HIST);
        }

        public void clear() {
            len = 0;
            head = 0;
        }

        public Hist copy() {
            Hist h = new Hist();
            System.arraycopy(v, 0, h.v, 0, HIST);
            h.head = head;
            h.len = len;
            return h;
        }

        /** i-th of the last n values (0 = oldest); NaN if missing. */
        public float at(int n, int i) {
            if (n > len) {
                int pad = n - len;
                if (i < pad) return Float.NaN;
                return at(len, i - pad);
            }
            int idx = ((head + HIST - n + i) % HIST + HIST) % HIST;
            return v[idx];
        }

        public float max(long n) {
            float m = 0;
            int k = (int) Math.min(n, len);
            for (int i = 0; i < k; i++) {
                float x = at(k, i);
                if (!Float.isNaN(x)) m = Math.max(m, x);
            }
            return m;
        }
    }

    /** Per-series history for the btop view (tracks.zig part of tui.zig). */
    public static final class Tracks {
        public final List<String> names = new ArrayList<>();
        public final List<Hist> hist = new ArrayList<>();
        /** zoom buckets per track (null: none) */
        public final List<float[]> z = new ArrayList<>();
        final HashMap<String, Integer> map = new HashMap<>();

        public void clear() {
            names.clear();
            hist.clear();
            z.clear();
            map.clear();
        }

        public static boolean wanted(String name) {
            if (name.startsWith("c.") && name.length() > 2 && isDigit(name.charAt(2))) return true;
            if (name.startsWith("d.") && name.endsWith(".u")) return true;
            if (name.startsWith("t.c.") || name.equals("t.cpu")) return true;
            if (name.length() > 2 && (name.charAt(0) == 'g' || name.charAt(0) == 'm') && isDigit(name.charAt(1)) && name.endsWith(".t")) return true;
            if (name.length() > 2 && (name.charAt(0) == 'g' || name.charAt(0) == 'a' || name.charAt(0) == 'm') && isDigit(name.charAt(1))
                    && (name.endsWith(".mem") || name.endsWith(".vram") || name.endsWith(".gtt"))) return true;
            switch (name) {
                case "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "zram.mem", "swap.used":
                    return true;
                default:
                    return false;
            }
        }

        public void sync(String[] dnames, int n) {
            for (int i = 0; i < n; i++) {
                String name = dnames[i];
                if (!wanted(name) || map.containsKey(name)) continue;
                names.add(name);
                hist.add(new Hist());
                z.add(null);
                map.put(name, names.size() - 1);
            }
        }

        public void push(Look look) {
            for (int i = 0; i < names.size(); i++) hist.get(i).push(look.get(names.get(i)));
        }

        /** index or -1 */
        public int find(String name) {
            Integer i = map.get(name);
            return i == null ? -1 : i;
        }
    }

    // ---------------------------------------------------------------- data model

    public static final int MAX_GPUS = 4;

    /** Name -> index for the current series directory. */
    public static final class Dir implements Look {
        public String[] names = new String[0];
        public long[] scales = new long[0];
        public long[] vals = new long[0];
        /** entries in use (names.length may be larger after keep) */
        public int n = 0;
        public HashMap<String, Integer> map = new HashMap<>();

        public void reset(int count) {
            names = new String[count];
            scales = new long[count];
            vals = new long[count];
            java.util.Arrays.fill(vals, Series.MISSING);
            n = count;
            map = new HashMap<>(Math.max(16, count * 2));
        }

        /** Keep only the first k entries (a directory frame cut short). */
        public void keep(int k) {
            n = k;
        }

        public void set(int i, String name, long scale) {
            names[i] = name;
            scales[i] = scale == 0 ? 1 : scale;
            map.put(name, i);
        }

        public int len() { return n; }

        public Double get(String name) {
            Integer i = map.get(name);
            if (i == null) return null;
            long v = vals[i];
            if (v == Series.MISSING) return null;
            return (double) v / (double) scales[i];
        }

        public String name(int i) { return names[i]; }
    }

    /** Info text from the daemon or local collector (key=value lines). */
    public static final class Info {
        public static final int CAP = 8192;
        String text = "";

        public void set(String t) {
            text = t.length() > CAP ? t.substring(0, CAP) : t;
        }

        public String text() { return text; }

        public String get(String key) {
            int i = 0;
            int len = text.length();
            while (true) {
                int nl = text.indexOf('\n', i);
                int e = nl < 0 ? len : nl;
                int eq = text.indexOf('=', i);
                if (eq >= 0 && eq < e && eq - i == key.length() && text.startsWith(key, i)) return text.substring(eq + 1, e);
                if (nl < 0) return null;
                i = nl + 1;
            }
        }

        public Double num(String key) {
            String s = get(key);
            if (s == null) return null;
            Double v = Sys.parseFloat(s);
            if (v == null || !Double.isFinite(v)) return null;
            return v;
        }

        /** Lines (split on '\n', like std.mem.splitScalar). */
        public String[] lines() {
            return text.split("\n", -1);
        }

        public Info copy() {
            Info c = new Info();
            c.text = text;
            return c;
        }
    }

    /** Derived values used by panels and graphs. */
    public static final class Derived {
        public Double cpu;
        public final Double[] gpu = new Double[MAX_GPUS];
        public Double watts;
        public Double ram;
        public Double rx;
        public Double tx;
    }

    public record PowerPart(String label, Double w, Double limit) {}

    public static final class Power {
        public Double total = null;
        public String label = "";
        public final PowerPart[] parts = new PowerPart[8];
        public int n = 0;
        public String note = "";

        void add(String label, Double w, Double limit) {
            if (n < parts.length) parts[n++] = new PowerPart(label, w, limit);
        }
    }

    public static final int GPU_NVIDIA = 0, GPU_AMD = 1, GPU_APPLE = 2;

    /** prefix: at most 8 bytes of the info key's prefix. */
    public record GpuDesc(String prefix, int kind, String name) {}

    public static List<GpuDesc> gpusOf(Info info) {
        return gpusOf(info, MAX_GPUS);
    }

    public static List<GpuDesc> gpusOf(Info info, int max) {
        List<GpuDesc> out = new ArrayList<>();
        for (String line : info.lines()) {
            if (!line.startsWith("gpu.")) continue;
            int eq = line.indexOf('=');
            if (eq < 0) continue;
            if (out.size() == max) break;
            if (eq <= 4) continue;
            String pre = line.substring(4, eq);
            int kind = pre.charAt(0) == 'g' ? GPU_NVIDIA : pre.charAt(0) == 'a' ? GPU_AMD : GPU_APPLE;
            out.add(new GpuDesc(pre.length() > 8 ? pre.substring(0, 8) : pre, kind, line.substring(eq + 1)));
        }
        return out;
    }

    static double orZero(Double d) {
        return d == null ? 0 : d;
    }

    /** Power breakdown from a host's info and a value lookup. */
    public static Power powerOf(Info info, Look look) {
        Power p = new Power();
        Double sysw = look.get("p.sys");
        if (sysw != null) {
            p.add("CPU", look.get("p.cpu"), null);
            p.add("GPU", look.get("p.gpu"), null);
            Double a = look.get("p.ane");
            if (a != null && a > 0.05) p.add("ANE", a, null);
            a = look.get("p.dram");
            if (a != null) p.add("DRAM", a, null);
            a = look.get("p.display");
            if (a != null && a > 0.05) p.add("Display", a, null);
            double known = 0;
            for (int i = 0; i < p.n; i++) known += orZero(p.parts[i].w());
            if (sysw - known > 0.05) p.add("Other", sysw - known, null);
            p.total = sysw;
            p.label = "whole Mac";
            return p;
        }
        Double apu = look.get("p.apu");
        if (apu != null) {
            Double gfx = look.get("p.apu.gfx");
            p.add("CPU", look.get("p.apu.cpu"), null);
            if (gfx != null) {
                p.add("GPU", gfx, null);
                p.add("SoC", look.get("p.apu.soc"), null);
            } else p.add("GPU+SoC", look.get("p.apu.soc"), null);
            p.total = apu;
            p.label = "chip";
            return p;
        }
        Double cpuw = look.get("p.cpu");
        if (cpuw != null) {
            p.add("CPU", cpuw, null);
            p.add("GPU", look.get("p.gpu"), null);
            p.total = cpuw + orZero(look.get("p.gpu")) + orZero(look.get("p.ane"));
            p.label = "chip";
            return p;
        }
        Double pkg = look.get("p.pkg");
        p.add("CPU", pkg, null);
        double gsum = 0;
        int ng = 0;
        for (GpuDesc g : gpusOf(info)) {
            // "{s}.pw" in a 32-byte buffer: an 8-byte prefix always fits
            Double w = look.get(g.prefix() + ".pw");
            Double lim = look.get(g.prefix() + ".pl");
            p.add("GPU", w, lim);
            if (w != null) {
                gsum += w;
                ng++;
            }
        }
        if (pkg != null && ng > 0) {
            p.total = pkg + gsum;
            p.label = "CPU+GPU";
        } else if (ng > 0) {
            p.total = gsum;
            p.label = "GPU only";
            String nr = info.get("note.rapl");
            p.note = nr != null ? nr : "CPU power: RAPL is root-only (install vitals-rapl)";
        } else if (pkg != null) {
            p.total = pkg;
            p.label = "CPU";
        }
        return p;
    }

    // ---------------------------------------------------------------- modes

    public static final int LIVE = 0, H1 = 1, D1 = 2, W1 = 3, MO1 = 4;
    public static final long[] MODE_SPAN = {0, 3600, 86400, 7 * 86400, 30 * 86400};
    public static final String[] MODE_NAME = {"live", "1h", "1d", "1w", "1mo"};

    /** --zoom N as a mode; -1 when N names none. */
    public static int zoomMode(long n) {
        return n >= 0 && n <= 4 ? (int) n : -1;
    }

    // ---------------------------------------------------------------- clicks

    public static final int NAV_UP = 0, NAV_DOWN = 1, NAV_PAGE_UP = 2, NAV_PAGE_DOWN = 3, NAV_HOME = 4, NAV_END = 5;

    /** What a click does: a key, a host, scrolling, or the process list. */
    public record Act(int kind, long v) {
        public static final int KEY = 0, HOST = 1, NAV = 2, PROCS = 3;

        public static Act key(int k) { return new Act(KEY, k); }
        public static Act host(long i) { return new Act(HOST, i); }
        public static Act nav(int n) { return new Act(NAV, n); }
        public static final Act PROCS_ACT = new Act(PROCS, 0);
    }

    public record Hit(long x, long y, long w, long h, Act act) {}

    /** The clickable areas of the last frame, in screen cells. */
    public static final class Hits {
        public static final int MAX = 320;
        public final Hit[] items = new Hit[MAX];
        public int n = 0;
        public long dy = 0;
        public long clipH = Long.MAX_VALUE;

        public Hits() {}

        public Hits(long dy, long clipH) {
            this.dy = dy;
            this.clipH = clipH;
        }

        public void clear() {
            n = 0;
            dy = 0;
            clipH = Long.MAX_VALUE;
        }

        public boolean add(long x, long y, long w, long hh, Act act) {
            if (w == 0 || hh == 0 || n == MAX) return false;
            long top = Math.max(y, dy);
            long bot = Math.min(y + hh, Sys.satAdd(dy, clipH));
            if (bot <= top) return false;
            items[n++] = new Hit(x, top - dy, w, bot - top, act);
            return true;
        }

        public Act at(long x, long y) {
            for (int i = n - 1; i >= 0; i--) {
                Hit t = items[i];
                if (x >= t.x() && x < t.x() + t.w() && y >= t.y() && y < t.y() + t.h()) return t.act();
            }
            return null;
        }

        public boolean has(Act a) {
            for (int i = 0; i < n; i++) if (items[i].act().equals(a)) return true;
            return false;
        }
    }

    /** A footer hint; with an action it is clickable. */
    public record Hint(String t, Act act, boolean join, long st) {
        public Hint(String t) { this(t, null, false, Term.DIM); }
        public Hint(String t, Act act) { this(t, act, false, Term.DIM); }
        public Hint(String t, Act act, boolean join) { this(t, act, join, Term.DIM); }
        public static Hint styled(String t, long st) { return new Hint(t, null, false, st); }
    }

    static final String SEP = Sys.u(" · ");

    /** Hints joined by " · " on row y; hints from `pin` on stay in view. */
    public static void hintLine(Screen s, long y, long w, Hint[] segs, int pin, Hits hits) {
        if (y >= s.h || w == 0) return;
        long total = 0;
        long pinned = 0;
        boolean any = false;
        for (int i = 0; i < segs.length; i++) {
            Hint sg = segs[i];
            if (sg.t().isEmpty()) continue;
            long n = ulen(sg.t()) + (any && !sg.join() ? 3 : 0);
            total += n;
            if (i >= pin) pinned += ulen(sg.t()) + 3;
            any = true;
        }
        boolean split = total > w && pinned > 0 && pinned < w;
        long x = 0;
        boolean first = true;
        boolean full = false;
        for (int i = 0; i < segs.length; i++) {
            Hint sg = segs[i];
            if (sg.t().isEmpty()) continue;
            if (split && i >= pin && x < w - pinned + 3) {
                x = w - pinned + 3;
                first = true;
                full = false;
            }
            if (full) continue;
            long lim = split && i < pin ? w - pinned : w;
            if (!first && !sg.join()) {
                if (x + 3 >= lim) {
                    full = true;
                    continue;
                }
                x += s.text(x, y, SEP, Term.DIM, lim - x);
            }
            first = false;
            if (x >= lim) {
                full = true;
                continue;
            }
            int n = s.text(x, y, sg.t(), sg.st(), lim - x);
            if (sg.act() != null && hits != null && n == ulen(sg.t())) hits.add(x, y, n, 1, sg.act());
            x += n;
            if (n < ulen(sg.t())) full = true;
        }
    }

    // ---------------------------------------------------------------- privacy

    /** Screenshot privacy (p cycles, --privacy N): 0 off, 1 names, 2 all. */
    public static int privacy = 0;

    public static String vpnLabel() {
        return privacy >= 2 ? "vpn" : "tailscale";
    }

    /** `real`, or "prefix N" when privacy is at least `level` (buffer of cap bytes). */
    public static String masked(int cap, int level, String prefix, long n, String real) {
        if (privacy < level) return real;
        String s = prefix + n;
        return s.length() <= cap ? s : prefix;
    }

    // ---------------------------------------------------------------- options (main.zig sets these)

    public static String dumpSpec = null;
    public static int dumpZoom = 0;
    public static boolean dumpJobs = false;
    public static String dumpKeys = null;
    public static long dumpScroll = 0;
    public static boolean noMouse = false;
    public static boolean dumpAnsi = false;
    public static String styleOverride = null;
    public static boolean fleetStart = false;

    /** `WxH` for --dump: at most 900x1000; null when bad. */
    public static int[] parseDumpSize(String spec) {
        int x = spec.indexOf('x');
        if (x < 0) return null;
        Long w = Sys.parseInt(spec.substring(0, x), 0, Long.MAX_VALUE);
        Long h = Sys.parseInt(spec.substring(x + 1), 0, Long.MAX_VALUE);
        if (w == null || h == null) return null;
        if (w > 900 || h > 1000) return null;
        return new int[] {(int) (long) w, (int) (long) h};
    }

    // ---------------------------------------------------------------- layout

    /** What a cached layout depends on; any change re-plans from scratch. */
    public record LayoutKey(long w, long h, long host, long np, long ng, int style) {}

    public interface Measure {
        int measure(long gh, long[] out);
    }

    /** Sticky panel layout (classic view). */
    public static final class Layout {
        public boolean valid = false;
        public LayoutKey key = new LayoutKey(0, 0, 0, 0, 0, 0);
        public long gh = 0;
        public final int[] side = new int[16];

        public int plan(LayoutKey k, long rows, int ncol, Measure ctx, long[] heights) {
            if (valid && key.equals(k)) {
                long g = gh;
                while (true) {
                    int np = ctx.measure(g, heights);
                    if (np != k.np()) break;
                    if (body(heights, np, ncol) + 2 <= rows) {
                        gh = g;
                        return np;
                    }
                    if (g == 0) break;
                    g -= 1;
                }
            }
            long g = Sys.clamp(rows / 3, 8, 30);
            int np;
            while (true) {
                np = ctx.measure(g, heights);
                long b = ncol == 1 ? sum(heights, np) : twoColHeight(heights, np);
                if (b + 2 <= rows || g == 0) break;
                g -= 1;
            }
            long hl = 0, hr = 0;
            for (int i = 0; i < np; i++) {
                long x = heights[i];
                if (ncol == 1 || hl <= hr) {
                    side[i] = 0;
                    hl += x;
                } else {
                    side[i] = 1;
                    hr += x;
                }
            }
            gh = g;
            key = k;
            valid = true;
            return np;
        }

        long body(long[] h, int np, int ncol) {
            long[] t = {0, 0};
            for (int i = 0; i < np; i++) t[ncol == 1 ? 0 : side[i]] += h[i];
            return Math.max(t[0], t[1]);
        }
    }

    static long sum(long[] h, int n) {
        long t = 0;
        for (int i = 0; i < n; i++) t += h[i];
        return t;
    }

    static long twoColHeight(long[] h, int n) {
        long hl = 0, hr = 0;
        for (int i = 0; i < n; i++) {
            if (hl <= hr) hl += h[i];
            else hr += h[i];
        }
        return Math.max(hl, hr);
    }

    // ---------------------------------------------------------------- keys

    static final int KEY_PEND_MAX = 32;
    static final int READ_MAX = 1024;
    static final int WHEEL_LINES = 3;
    static final long ESC_JOIN_NS = 50_000_000L;

    public static final int EV_PRESS = 0, EV_RELEASE = 1, EV_DRAG = 2, EV_MOVE = 3, EV_WHEEL_UP = 4, EV_WHEEL_DOWN = 5, EV_OTHER = 6;

    /** A mouse report (0-based cells). */
    public record Mouse(int ev, int button, long x, long y) {
        public static Mouse decode(long cb, long x1, long y1, boolean released) {
            long x = Math.max(x1 - 1, 0);
            long y = Math.max(y1 - 1, 0);
            int btn = (int) (cb & 3);
            if ((cb & 64) != 0 && (cb & 128) == 0) {
                int ev = switch (btn) {
                    case 0 -> EV_WHEEL_UP;
                    case 1 -> EV_WHEEL_DOWN;
                    default -> EV_OTHER;
                };
                return new Mouse(ev, 0, x, y);
            }
            if ((cb & 128) != 0) return new Mouse(EV_OTHER, 0, x, y);
            if ((cb & 32) != 0) return new Mouse(btn == 3 ? EV_MOVE : EV_DRAG, btn, x, y);
            if (released) return new Mouse(EV_RELEASE, btn, x, y);
            if (btn == 3) return new Mouse(EV_RELEASE, 0, x, y);
            return new Mouse(EV_PRESS, btn, x, y);
        }
    }

    public static final int K_BYTE = 0, K_CSI = 1, K_SS3 = 2, K_MOUSE = 3, K_IGNORED = 4, K_INCOMPLETE = 5;

    /** A parsed key and its length in bytes. */
    public record Key(int kind, int b, String params, int fin, Mouse mouse, int len) {
        static Key of(int kind, int len) { return new Key(kind, 0, "", 0, null, len); }
    }

    static Mouse parseSgrMouse(String params, int fin) {
        if (params.length() < 2 || params.charAt(0) != '<') return null;
        String[] parts = params.substring(1).split(";", -1);
        if (parts.length < 3) return null;
        long[] v = new long[3];
        for (int i = 0; i < 3; i++) {
            Long x = Sys.parseInt(parts[i], 0, 0xffffffffL);
            if (x == null) return null;
            v[i] = x;
        }
        if (parts.length > 3) return null;
        return Mouse.decode(v[0], v[1], v[2], fin == 'm');
    }

    /** The next key in b[off..] (non-empty). */
    public static Key parseKey(String b, int off) {
        int len = b.length() - off;
        int c0 = b.charAt(off);
        if (c0 != 0x1b) return new Key(K_BYTE, c0, "", 0, null, 1);
        if (len == 1) return Key.of(K_IGNORED, 1);
        int c1 = b.charAt(off + 1);
        if (c1 == '[') {
            if (len >= 3 && b.charAt(off + 2) == 'M') {
                if (len < 6) return Key.of(K_INCOMPLETE, len);
                int b3 = b.charAt(off + 3), b4 = b.charAt(off + 4), b5 = b.charAt(off + 5);
                if (b3 < 32 || b4 <= 32 || b5 <= 32) return Key.of(K_IGNORED, 6);
                return new Key(K_MOUSE, 0, "", 0, Mouse.decode(b3 - 32, b4 - 32, b5 - 32, false), 6);
            }
            int i = 2;
            while (i < len && b.charAt(off + i) >= 0x30 && b.charAt(off + i) <= 0x3f) i++;
            int pend = i;
            while (i < len && b.charAt(off + i) >= 0x20 && b.charAt(off + i) <= 0x2f) i++;
            if (i == len) return Key.of(K_INCOMPLETE, len);
            int f = b.charAt(off + i);
            if (f >= 0x40 && f <= 0x7e) {
                String params = b.substring(off + 2, off + pend);
                if (!params.isEmpty() && params.charAt(0) == '<' && (f == 'M' || f == 'm')) {
                    Mouse m = parseSgrMouse(params, f);
                    if (m != null) return new Key(K_MOUSE, 0, "", 0, m, i + 1);
                    return Key.of(K_IGNORED, i + 1);
                }
                return new Key(K_CSI, 0, params, f, null, i + 1);
            }
            return Key.of(K_IGNORED, i);
        }
        if (c1 == 'O') {
            int i = 2;
            while (i < len && (isDigit(b.charAt(off + i)) || b.charAt(off + i) == ';')) i++;
            if (i == len) return Key.of(K_INCOMPLETE, len);
            int f = b.charAt(off + i);
            if (f >= 0x40 && f <= 0x7e) return new Key(K_SS3, 0, "", i == 2 ? f : 0, null, i + 1);
            return Key.of(K_IGNORED, i);
        }
        if (c1 == 0x1b) return Key.of(K_IGNORED, 1);
        return Key.of(K_IGNORED, 2);
    }

    public static Key parseKey(String b) {
        return parseKey(b, 0);
    }

    // ---------------------------------------------------------------- signals and terminal state

    static volatile boolean quitFlag = false;
    static volatile boolean redrawAll = false;
    static final java.util.concurrent.atomic.AtomicBoolean WAKE = new java.util.concurrent.atomic.AtomicBoolean(false);
    static volatile java.nio.channels.Selector wakeSel = null;
    static volatile Term.Tty activeTerm = null;

    static void wake() {
        WAKE.set(true);
        java.nio.channels.Selector s = wakeSel;
        if (s != null) s.wakeup();
    }

    /** Leave the TUI's terminal modes (signal or crash paths). */
    public static void emergencyRestore() {
        Term.Tty t = activeTerm;
        if (t != null) t.leave();
    }

    static void retake() {
        Term.Tty t = activeTerm;
        if (t != null && !t.active) t.enterTty(Term.isatty(t.fdOut) != 0);
        redrawAll = true;
        wake();
    }

    static boolean signalsInstalled = false;

    @SuppressWarnings("removal")
    static void installSignals() {
        if (signalsInstalled) return;
        signalsInstalled = true;
        sun.misc.SignalHandler quit = sig -> {
            quitFlag = true;
            wake();
        };
        for (String name : new String[] {"TERM", "INT", "HUP", "QUIT"}) {
            try {
                sun.misc.Signal.handle(new sun.misc.Signal(name), quit);
            } catch (IllegalArgumentException e) { /* reserved by the VM (QUIT without -Xrs) */ }
        }
        try {
            sun.misc.Signal.handle(new sun.misc.Signal("WINCH"), sig -> wake());
        } catch (IllegalArgumentException e) { /* ignore */ }
        try {
            sun.misc.Signal.handle(new sun.misc.Signal("CONT"), sig -> retake());
        } catch (IllegalArgumentException e) { /* ignore */ }
        try {
            sun.misc.Signal.handle(new sun.misc.Signal("TSTP"), Tui::onTstp);
        } catch (IllegalArgumentException e) { /* ignore */ }
        // a JVM exit that skips the loop's own restore (System.exit elsewhere)
        Runtime.getRuntime().addShutdownHook(new Thread(Tui::emergencyRestore));
    }

    @SuppressWarnings("removal")
    static void onTstp(sun.misc.Signal sig) {
        emergencyRestore();
        try {
            sun.misc.SignalHandler old = sun.misc.Signal.handle(sig, sun.misc.SignalHandler.SIG_DFL);
            sun.misc.Signal.raise(sig); // stops here until fg
            sun.misc.Signal.handle(sig, old);
        } catch (IllegalArgumentException e) { /* ignore */ }
        retake();
    }

    // ---------------------------------------------------------------- entry points

    /** The TUI: `vitals [--host H]` (main.zig's TUI branch sets the statics first). */
    public static void main(Config cfg, String hostArg) {
        Term.colorMode = dumpAnsi ? Term.TRUECOLOR : Term.detectColorMode();
        App app = new App(cfg);
        app.style = cfg.style.equals("classic") ? CLASSIC : BTOP;
        app.t.mouse = cfg.mouse && !noMouse;
        app.memSplit = cfg.memGraphs.equals("split");
        app.cacheTtl = cfg.cacheTtl;
        BTheme.load(cfg.btopTheme);
        app.netSync = BTheme.opts.netSync;
        if (styleOverride != null) app.style = styleOverride.equals("classic") ? CLASSIC : BTOP;
        try {
            app.hosts.add(new Config.Host("local", cfg.socket));
            String selfName = null;
            for (Config.Host h : cfg.hosts) {
                if (Sys.isLocalAddr(h.addr())) {
                    selfName = h.name();
                    continue;
                }
                app.hosts.add(h);
            }
            if (hostArg != null) {
                boolean found = selfName != null && selfName.equals(hostArg);
                for (int i = 0; i < app.hosts.size(); i++) {
                    if (app.hosts.get(i).name().equals(hostArg)) {
                        app.hostI = i;
                        found = true;
                    }
                }
                if (!found) {
                    app.hosts.add(new Config.Host(hostArg, hostArg));
                    app.hostI = app.hosts.size() - 1;
                }
            }
            if (fleetStart) app.toggleFleet();
            if (dumpSpec != null) {
                if (dumpZoom > 0) {
                    int m = zoomMode(dumpZoom);
                    app.mode = m < 0 ? MO1 : m;
                }
                if (dumpJobs) app.showJobs = true;
                app.dump(dumpSpec, 1);
                return;
            }
            long t0 = Sys.monoNs();
            app.run();
            if (Sys.getenv("VITALS_STATS") != null) {
                double wallS = (double) (Sys.monoNs() - t0) / 1e9;
                long[] ru = rusage();
                long cpuUs = ru[0];
                long rss = Native.MAC ? Math.floorDiv(ru[1], 1024) : ru[1];
                Sys.eprint("tui: " + ZigFmt.fmt(wallS, 1) + "s wall, " + Math.floorDiv(cpuUs, 1000) + " ms CPU (" + ZigFmt.fmt((double) cpuUs / 1e4 / wallS, 3)
                        + "% of a core), max RSS " + rss + " KiB, " + app.frames + " frames, " + app.bytesOut + " bytes out\n");
            }
        } finally {
            app.close();
        }
    }

    private static final java.lang.invoke.MethodHandle GETRUSAGE = Native.fn("getrusage",
            java.lang.foreign.FunctionDescriptor.of(java.lang.foreign.ValueLayout.JAVA_INT, java.lang.foreign.ValueLayout.JAVA_INT, java.lang.foreign.ValueLayout.ADDRESS));

    /** getrusage(RUSAGE_SELF): {user+system CPU in us, ru_maxrss}. */
    static long[] rusage() {
        if (Native.WIN) {
            return new long[] {Win32.processCpuNs() / 1000L, Win32.processPeakRssKib()};
        }
        try (java.lang.foreign.Arena a = java.lang.foreign.Arena.ofConfined()) {
            java.lang.foreign.MemorySegment ru = a.allocate(144, 8);
            if ((int) GETRUSAGE.invokeExact(0, ru) != 0) return new long[] {0, 0};
            java.lang.foreign.ValueLayout.OfLong L = java.lang.foreign.ValueLayout.JAVA_LONG;
            long usec = Native.MAC ? ru.get(java.lang.foreign.ValueLayout.JAVA_INT, 8) : ru.get(L, 8);
            long ssec = ru.get(L, 16);
            long susec = Native.MAC ? ru.get(java.lang.foreign.ValueLayout.JAVA_INT, 24) : ru.get(L, 24);
            long cpu = (ru.get(L, 0) + ssec) * 1_000_000L + usec + susec;
            return new long[] {cpu, ru.get(L, 32)};
        } catch (Throwable e) {
            return new long[] {0, 0};
        }
    }

    // ---------------------------------------------------------------- app

    public static final int CLASSIC = 0, BTOP = 1;
    static final int MAX_CACHED = 10;

    static final class Local {
        Series.Registry reg;
        Collector col;
        Series.Sample sample;
        Procs.Scanner procs;
        Procs.PowerMean procsW = new Procs.PowerMean();
    }

    static final class HostCache {
        long saved, lastT, intervalS;
        Dir dir;
        Info info;
        Tracks tracks;
        Hist hCpu, hWatts, hRam, hRx, hTx;
        Hist[] hGpu;
        byte[] jobs;
    }

    /** Zoom buckets. */
    public static final class Zoom {
        public int n = 0;
        public final float[] cpu = new float[2048];
        public final float[][] gpu = new float[MAX_GPUS][2048];
        public final float[] watts = new float[2048], ram = new float[2048], rx = new float[2048], tx = new float[2048];
        public double kwh = 0;
        public long start = 0, end = 0;
        public String tier = "";
    }

    public record Press(long x, long y, long lastY, boolean moved, long acc, Act target) {}

    public static final class App {
        public final Config cfg;
        public Screen scr = new Screen();
        public final Term.Tty t = new Term.Tty();
        public Dir dir = new Dir();
        public Info info = new Info();
        Local local = null;
        public Proto.Conn conn = null;
        public final List<Config.Host> hosts = new ArrayList<>();
        public int hostI = 0;
        public Hist hCpu = new Hist(), hWatts = new Hist(), hRam = new Hist(), hRx = new Hist(), hTx = new Hist();
        public Hist[] hGpu = {new Hist(), new Hist(), new Hist(), new Hist()};
        public int mode = LIVE;
        public long offset = 0;
        public final Zoom z = new Zoom();
        public boolean zDirty = true;
        long zLastNs = 0;
        long zWidth = 0;
        public long lastT = 0;
        public String statusMsg = "";
        public boolean showJobs = false;
        public boolean memSplit = false;
        public final JobsView.View jobs = new JobsView.View();
        public long intervalS = 1;
        public long frames = 0;
        public long bytesOut = 0;
        public final Layout layout = new Layout();
        public int style = BTOP;
        public Tracks tracks = new Tracks();
        public boolean netSync = false;
        public boolean narrow = false;
        final HostCache[] cache = new HostCache[MAX_CACHED];
        int loaded = -1;
        public long cacheTtl = 900;
        public boolean haveData = false;
        String keyPend = "";
        boolean awaitLive = false;
        public long cachedAt = 0;
        public boolean connecting = false;
        long connectNs = 0;
        long reconnectAtNs = 0;
        long backoffMs = 0;
        long lastFrameNs = 0;
        boolean tty = false;
        boolean slowPainted = false;
        byte[] pendLive = null;
        public Fleet fleet = null;
        public boolean showFleet = false;
        public final Panels.State pv = new Panels.State();
        public boolean panelsFlip = false;
        public final Hits hits = new Hits();
        public long vscroll = 0, vmax = 0, vpage = 0;
        public Screen vscr = new Screen();
        public boolean procsOnScreen = false;
        Press press = null;
        long keyPendNs = 0;

        public App(Config cfg) {
            this.cfg = cfg;
        }

        void close() {
            stopLocal();
            if (conn != null) conn.close();
            conn = null;
            if (fleet != null) fleet.deinit();
            fleet = null;
        }

        public int statusLen() { return statusMsg.length(); }

        void setStatus(String msg) {
            statusMsg = Sys.fmtCut(STATUS_MAX, msg);
        }

        // ------------------------------------------------------------ host cache

        void freeCached(int i) {
            cache[i] = null;
        }

        void saveHost() {
            int i = loaded;
            if (i < 0) return;
            loaded = -1;
            if (i >= MAX_CACHED || dir.n == 0) return;
            HostCache hc = new HostCache();
            hc.saved = Sys.now();
            hc.lastT = lastT;
            hc.intervalS = intervalS;
            hc.dir = dir;
            hc.info = info.copy();
            hc.tracks = tracks;
            hc.hCpu = hCpu;
            hc.hGpu = hGpu;
            hc.hWatts = hWatts;
            hc.hRam = hRam;
            hc.hRx = hRx;
            hc.hTx = hTx;
            hc.jobs = jobs.takeRaw();
            dir = new Dir();
            tracks = new Tracks();
            hCpu = hCpu.copy();
            hWatts = hWatts.copy();
            hRam = hRam.copy();
            hRx = hRx.copy();
            hTx = hTx.copy();
            Hist[] g = new Hist[MAX_GPUS];
            for (int k = 0; k < MAX_GPUS; k++) g[k] = hGpu[k].copy();
            hGpu = g;
            cache[i] = hc;
        }

        /** Restore host i from the cache; returns when it was saved, or null. */
        Long restoreHost(int i) {
            if (i >= MAX_CACHED) return null;
            HostCache hc = cache[i];
            if (hc == null) return null;
            if (Sys.now() - hc.saved > cacheTtl) {
                freeCached(i);
                return null;
            }
            dir = hc.dir;
            tracks = hc.tracks;
            info = hc.info;
            lastT = hc.lastT;
            intervalS = hc.intervalS;
            hCpu = hc.hCpu;
            hGpu = hc.hGpu;
            hWatts = hc.hWatts;
            hRam = hc.hRam;
            hRx = hc.hRx;
            hTx = hc.hTx;
            long saved = hc.saved;
            if (hc.jobs != null && hc.jobs.length > 0) jobs.restore(hc.jobs, saved);
            cache[i] = null;
            return saved;
        }

        // ------------------------------------------------------------ connection

        public Long switchState() {
            saveHost();
            jobs.reset();
            pv.reset();
            Long since = restoreHost(hostI);
            cachedAt = since != null ? since : 0;
            if (since == null) {
                hCpu.clear();
                for (Hist h : hGpu) h.clear();
                hWatts.clear();
                hRx.clear();
                hTx.clear();
                hRam.clear();
                tracks.clear();
                dir.reset(0);
                info.set("");
                lastT = 0;
            }
            loaded = hostI;
            zDirty = true;
            haveData = since != null;
            connectNs = Sys.monoNs();
            slowPainted = false;
            statusMsg = "";
            return since;
        }

        void connectHost() {
            if (conn != null) conn.close();
            conn = null;
            boolean retry = !statusMsg.isEmpty() && loaded >= 0 && loaded == hostI;
            Long since = switchState();
            connecting = true;
            try {
                paintNow();
                Config.Host h = hosts.get(hostI);
                java.nio.channels.SocketChannel ch;
                try {
                    ch = Proto.connect(h.addr());
                } catch (VErr e) {
                    long wait = scheduleReconnect();
                    if (hostI == 0) {
                        try {
                            startLocal();
                        } catch (RuntimeException x) { /* ignore */ }
                        setStatus("no daemon on " + (privacy >= 1 ? "this host" : h.addr()) + ": sampling locally, retrying in " + wait + "s");
                    } else {
                        if (privacy >= 1) setStatus("cannot connect to " + hostName() + "; retrying in " + wait + "s (r now)");
                        else setStatus("cannot connect to " + h.name() + " (" + h.addr() + "); retrying in " + wait + "s (r now)");
                        if (!haveData) {
                            info.set("");
                            dir.reset(0);
                        }
                    }
                    return;
                }
                reconnectAtNs = 0;
                backoffMs = 0;
                lastFrameNs = Sys.monoNs();
                stopLocal();
                conn = new Proto.Conn(ch);
                Codec.Buf b = new Codec.Buf();
                int at = Proto.begin(b, 'i');
                Proto.end(b, at);
                at = Proto.begin(b, 's');
                Proto.end(b, at);
                try {
                    conn.send(b);
                } catch (VErr e) { /* broken: the loop notices */ }
                statusMsg = "";
                awaitLive = retry;
                if (retry) setStatus("reconnected; waiting for data from " + hostName() + Sys.u("…"));
                pendLive = null;
                connecting = false;
                paintNow();
                prefill(since);
                if (pendLive != null) {
                    try {
                        onLive(pendLive, 0, pendLive.length);
                    } catch (VErr e) { /* ignore */ }
                    pendLive = null;
                }
            } finally {
                connecting = false;
            }
        }

        long scheduleReconnect() {
            backoffMs = backoffMs == 0 ? 1000 : Math.min(backoffMs * 2, 10_000);
            reconnectAtNs = Sys.monoNs() + backoffMs * 1_000_000L;
            return backoffMs / 1000;
        }

        void connLost(String why) {
            if (conn != null) conn.close();
            conn = null;
            long wait = scheduleReconnect();
            setStatus("daemon connection " + why + "; reconnecting in " + wait + "s (r now)");
        }

        void startLocal() {
            if (local != null) return;
            Local l = new Local();
            l.reg = new Series.Registry();
            l.col = Collector.create(l.reg);
            l.sample = new Series.Sample();
            l.procs = new Procs.Scanner();
            local = l;
            intervalS = cfg.interval;
            Codec.Buf ib = new Codec.Buf();
            ib.str8("host=" + Sys.hostname() + "\nsource=local\n");
            l.sample.reset(l.reg.count(), Sys.now());
            l.col.sample(l.sample);
            l.col.info(ib);
            ib.str8("procs=" + l.procs.keysText() + "\n");
            if (cfg.pricePerKwh != null) ib.str8("price_per_kwh=" + ZigFmt.fmt(cfg.pricePerKwh) + "\ncurrency=" + cfg.currency + "\n");
            ib.str8("baseline_watts=" + ZigFmt.fmt(cfg.baselineWatts) + "\npsu_efficiency=" + ZigFmt.fmt(cfg.psuEfficiency) + "\n");
            info.set(Sys.str(ib.a, 0, ib.n));
        }

        void stopLocal() {
            Local l = local;
            if (l == null) return;
            l.col.close();
            local = null;
        }

        void localSample() {
            Local l = local;
            if (l == null) return;
            l.sample.reset(l.reg.count(), Sys.now());
            try {
                l.col.sample(l.sample);
            } catch (RuntimeException e) {
                return;
            }
            if (dir.n != l.reg.count()) {
                dir.reset(l.reg.count());
                for (int i = 0; i < l.reg.count(); i++) dir.set(i, l.reg.get(i).name(), l.reg.get(i).scale());
                tracks.sync(dir.names, dir.n);
            }
            for (int i = 0; i < l.sample.n; i++) if (i < dir.n) dir.vals[i] = l.sample.vals[i];
            haveData = true;
            lastT = l.sample.t;
            pushHist();
            localPanels();
        }

        void localPanels() {
            Local l = local;
            if (l == null) return;
            if (!pv.wantProcs && !pv.wantSensors) return;
            Double cpuW = dir.get("p.pkg");
            if (cpuW == null) cpuW = dir.get("p.apu.cpu");
            if (pv.wantProcs) l.procsW.add(cpuW != null ? cpuW : Double.NaN);
            pv.localRefresh(l.procs, l.procsW, l.col, l.sample, cpuW);
        }

        public Btop.Opts boxOpts(boolean hasPower) {
            Btop.Opts o = new Btop.Opts();
            o.hasPower = hasPower;
            o.procs = Panels.supportsProcs(info);
            o.sensors = Panels.supportsSensors(info);
            o.flip = panelsFlip;
            return o;
        }

        /** An R frame bucket lookup. */
        static Look bucketLook(Proto.RFrame f, int i) {
            return name -> {
                Proto.RSeries s = f.find(name);
                if (s == null) return null;
                if (s.n()[i] == 0) return null;
                return (double) s.avg()[i] / (double) s.scale();
            };
        }

        void prefill(Long since) {
            if (conn == null) return;
            byte[] inf;
            try {
                inf = awaitFrame('I', 3000);
            } catch (VErr e) {
                return;
            }
            info.set(Sys.str(inf));
            Double iv0 = info.num("interval");
            intervalS = Sys.clampUsize(iv0 != null ? iv0 : 1, 3600);
            if (intervalS == 0) intervalS = 1;
            if (dir.n == 0) {
                try {
                    byte[] d = awaitFrame('D', 3000);
                    onDirectory(d, 0, d.length);
                } catch (VErr e) {
                    return;
                }
            }
            List<String> names = graphNames();
            long now = Sys.now();
            long iv = intervalS;
            long start = now - HIST * iv;
            if (since != null) {
                if (now - since < iv) return;
                start = Math.max(start, since);
            }
            Codec.Buf b = new Codec.Buf();
            Proto.encodeQuery(b, start, now, iv, names);
            try {
                conn.send(b);
            } catch (VErr e) {
                return;
            }
            Proto.RFrame f;
            try {
                byte[] payload = awaitFrame('R', 5000);
                f = Proto.decodeResult(payload);
            } catch (VErr e) {
                return;
            }
            for (int i = 0; i < f.nb; i++) {
                Look look = bucketLook(f, i);
                Derived d = derive(look);
                pushDerived(d);
                tracks.push(look);
            }
            for (int di = 0; di < dir.n; di++) {
                if (dir.vals[di] != Series.MISSING) continue;
                Proto.RSeries sr = f.find(dir.names[di]);
                if (sr == null) continue;
                long k = f.nb;
                while (k > 0) {
                    k--;
                    if (sr.n()[(int) k] == 0) continue;
                    double v = (double) sr.avg()[(int) k] / (double) sr.scale();
                    dir.vals[di] = Sys.satI64(Sys.round(v * (double) dir.scales[di]));
                    haveData = true;
                    break;
                }
            }
        }

        /** Wait for one frame of type want; other frames are applied meanwhile. */
        byte[] awaitFrame(int want, int timeoutMs) {
            Proto.Conn cn = conn;
            if (cn == null) throw new VErr("Closed");
            while (true) {
                Proto.Frame fr;
                while ((fr = cn.poll()) != null) {
                    if (fr.ty() == want) return fr.payload();
                    switch (fr.ty()) {
                        case 'D' -> {
                            try {
                                onDirectory(fr.data(), fr.off(), fr.len());
                            } catch (VErr e) { /* ignore */ }
                        }
                        case 'I' -> info.set(fr.text());
                        case 'J' -> jobs.onJobs(fr.payload());
                        case 'L' -> pendLive = fr.payload();
                        case 'E' -> throw new VErr("ServerError");
                        default -> {}
                    }
                }
                if (!cn.fill(timeoutMs)) throw new VErr("Closed");
            }
        }

        public void drainFrames() {
            Proto.Conn cn = conn;
            if (cn == null) return;
            while (true) {
                Proto.Frame fr;
                try {
                    fr = cn.poll();
                } catch (VErr e) {
                    return;
                }
                if (fr == null) return;
                dispatch(fr);
            }
        }

        /** Apply one frame (a bad one is skipped). */
        void dispatch(Proto.Frame fr) {
            try {
                switch (fr.ty()) {
                    case 'D' -> onDirectory(fr.data(), fr.off(), fr.len());
                    case 'L' -> onLive(fr.data(), fr.off(), fr.len());
                    case 'I' -> info.set(fr.text());
                    case 'J' -> jobs.onJobs(fr.payload());
                    case 'R' -> onResult(fr.payload());
                    case 'P' -> pv.onProcs(fr.payload());
                    case 'N' -> pv.onSensors(fr.payload());
                    default -> {}
                }
            } catch (VErr e) { /* a bad frame is skipped */ }
        }

        void onDirectory(byte[] d, int off, int len) {
            Codec.Reader r = new Codec.Reader(d, off, len);
            r.u32();
            int n = r.u16();
            if (n == dir.n && n > 0) {
                Codec.Reader r2 = new Codec.Reader(d, r.pos, r.end - r.pos);
                boolean same = true;
                try {
                    for (int i = 0; i < n; i++) {
                        String name = Proto.readStr16(r2);
                        long scale = r2.u32();
                        if (!name.equals(dir.names[i]) || (scale == 0 ? 1 : scale) != dir.scales[i]) {
                            same = false;
                            break;
                        }
                    }
                } catch (VErr e) {
                    same = false;
                }
                if (same) {
                    tracks.sync(dir.names, dir.n);
                    return;
                }
            }
            dir.reset(n);
            for (int i = 0; i < n; i++) {
                try {
                    String name = Proto.readStr16(r);
                    long scale = r.u32();
                    dir.set(i, name, scale);
                } catch (VErr e) {
                    dir.keep(i);
                    throw e;
                }
            }
            tracks.sync(dir.names, dir.n);
        }

        public void onLive(byte[] d, int off, int len) {
            Codec.Reader r = new Codec.Reader(d, off, len);
            long t = r.i64();
            int n = r.u16();
            for (int i = 0; i < n; i++) {
                int v = r.i32();
                if (i < dir.n) dir.vals[i] = v == Proto.NONE ? Series.MISSING : v;
            }
            lastT = t;
            haveData = true;
            cachedAt = 0;
            if (awaitLive) {
                awaitLive = false;
                statusMsg = "";
            }
            pushHist();
        }

        void pushHist() {
            Derived d = derive(dir);
            pushDerived(d);
            tracks.push(dir);
        }

        void pushDerived(Derived d) {
            hCpu.push(d.cpu);
            for (int i = 0; i < MAX_GPUS; i++) hGpu[i].push(d.gpu[i]);
            hWatts.push(d.watts);
            hRam.push(d.ram);
            hRx.push(d.rx);
            hTx.push(d.tx);
        }

        // ------------------------------------------------------------ derivations

        public List<GpuDesc> gpus() {
            return gpusOf(info);
        }

        public String ifaceKind(String name) {
            String key = "if." + name;
            if (key.length() > 64) return "";
            String v = info.get(key);
            return v != null ? v : "";
        }

        List<String> graphNames() {
            List<String> buf = new ArrayList<>();
            String[] fixed = {"cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall"};
            for (String f : fixed) buf.add(f);
            for (int i = 0; i < dir.n; i++) {
                String name = dir.names[i];
                if (buf.size() + 1 >= 512) break;
                boolean isGpu = name.length() > 2 && (name.charAt(0) == 'g' || name.charAt(0) == 'a' || name.charAt(0) == 'm') && isDigit(name.charAt(1))
                        && (name.endsWith(".u") || name.endsWith(".pw"));
                boolean isNet = name.startsWith("n.") && (name.endsWith(".rx") || name.endsWith(".tx"));
                if (isGpu || isNet) buf.add(name);
            }
            for (String name : tracks.names) {
                if (buf.size() >= 512) break;
                buf.add(name);
            }
            return buf;
        }

        public Derived derive(Look look) {
            Derived d = new Derived();
            d.cpu = look.get("cpu");
            Double u = look.get("mem.used");
            if (u != null) {
                Double t = look.get("mem.total");
                if (t != null && t > 0) d.ram = 100 * u / t;
            }
            List<GpuDesc> gd = gpus();
            for (int i = 0; i < gd.size(); i++) d.gpu[i] = look.get(gd.get(i).prefix() + ".u");
            d.watts = power(look).total;
            double rx = 0, tx = 0;
            boolean any = false;
            for (int i = 0; i < dir.n; i++) {
                String name = dir.names[i];
                if (!name.startsWith("n.")) continue;
                boolean isRx = name.endsWith(".rx");
                if ((!isRx && !name.endsWith(".tx")) || name.length() < 5) continue;
                String ifname = name.substring(2, name.length() - 3);
                String kind = ifaceKind(ifname);
                if (!kind.equals("ether") && !kind.equals("wifi")) continue;
                Double v = look.get(name);
                if (v == null) continue;
                any = true;
                if (isRx) rx += v * 1024;
                else tx += v * 1024;
            }
            if (any) {
                d.rx = rx;
                d.tx = tx;
            }
            return d;
        }

        public Power power(Look look) {
            return powerOf(info, look);
        }

        // ------------------------------------------------------------ zoom queries

        void refreshZoom(long width) {
            zDirty = false;
            zLastNs = Sys.monoNs();
            zWidth = width;
            if (conn == null) {
                z.n = 0;
                setStatus("history needs the daemon (vitals daemon)");
                return;
            }
            long span = MODE_SPAN[mode];
            long end = Sys.now() - offset;
            long start = end - span;
            long want = style == BTOP ? 2L * scr.w : width;
            long nb = Math.max(Math.min(want, z.cpu.length), 8);
            long step = Math.max(Math.floorDiv(span, nb), 1);
            Codec.Buf b = new Codec.Buf();
            Proto.encodeQuery(b, start, end, step, graphNames());
            try {
                conn.send(b);
            } catch (VErr e) { /* ignore */ }
        }

        void onResult(byte[] payload) {
            Proto.RFrame f;
            try {
                f = Proto.decodeResult(payload);
            } catch (VErr e) {
                return;
            }
            int n = (int) Math.min(f.nb, z.cpu.length);
            z.n = n;
            z.start = f.start;
            z.end = Sys.satAdd(f.start, Sys.satMul(f.nb, f.step));
            z.tier = f.tier.length() > 8 ? f.tier.substring(0, 8) : f.tier;
            double kwh = 0;
            for (int i = 0; i < n; i++) {
                Derived d = derive(bucketLook(f, i));
                z.cpu[i] = d.cpu != null ? (float) (double) d.cpu : Float.NaN;
                for (int g = 0; g < MAX_GPUS; g++) z.gpu[g][i] = d.gpu[g] != null ? (float) (double) d.gpu[g] : Float.NaN;
                z.watts[i] = d.watts != null ? (float) (double) d.watts : Float.NaN;
                z.rx[i] = d.rx != null ? (float) (double) d.rx : Float.NaN;
                z.tx[i] = d.tx != null ? (float) (double) d.tx : Float.NaN;
                z.ram[i] = d.ram != null ? (float) (double) d.ram : Float.NaN;
                if (d.watts != null) kwh += d.watts * (double) f.step / 3.6e6;
            }
            z.kwh = kwh;
            for (int ti = 0; ti < tracks.names.size(); ti++) {
                tracks.z.set(ti, new float[0]);
                Proto.RSeries sr = f.find(tracks.names.get(ti));
                if (sr == null) continue;
                float[] out = new float[n];
                for (int i = 0; i < n; i++) {
                    out[i] = sr.n()[i] == 0 ? Float.NaN : (float) ((double) sr.avg()[i] / (double) (sr.scale() == 0 ? 1 : sr.scale()));
                }
                tracks.z.set(ti, out);
            }
        }

        // ------------------------------------------------------------ main loop

        void paintNow() {
            if (!tty) return;
            int[] sz = t.size();
            if (sz[0] != scr.w || sz[1] != scr.h) scr.resize(sz[0], sz[1]);
            draw();
            bytesOut += scr.flush(t.fdOut);
        }

        public String loadingMsg() {
            if (haveData || local != null) return null;
            String host = masked(24, 1, "host ", hostI + 1, hosts.get(hostI).name());
            if (connecting) return fit(96, "connecting to " + host + Sys.u("…"), Sys.u("connecting…"));
            if (conn == null) return null;
            if (Sys.monoNs() - connectNs > 10_000_000_000L)
                return fit(96, "still waiting for data from " + host + Sys.u("…"), Sys.u("still waiting…"));
            return Sys.u("loading…");
        }

        java.nio.channels.SocketChannel connCh = null;
        java.nio.channels.SelectionKey connKey = null;

        void run() {
            t.enter();
            tty = true;
            activeTerm = t;
            java.nio.channels.Selector sel;
            java.nio.channels.Pipe inPipe;
            try {
                sel = java.nio.channels.Selector.open();
                inPipe = java.nio.channels.Pipe.open();
                inPipe.source().configureBlocking(false);
                inPipe.source().register(sel, java.nio.channels.SelectionKey.OP_READ);
            } catch (java.io.IOException e) {
                activeTerm = null;
                t.leave();
                throw new VErr("Sys");
            }
            wakeSel = sel;
            startStdinThread(inPipe.sink());
            try {
                installSignals();
                connectHost();
                loop(sel, inPipe.source());
            } finally {
                wakeSel = null;
                activeTerm = null;
                t.leave();
                try {
                    sel.close();
                } catch (java.io.IOException e) { /* ignore */ }
            }
        }

        static void startStdinThread(java.nio.channels.Pipe.SinkChannel sink) {
            Thread th = new Thread(() -> {
                if (Sys.IS_WINDOWS && Win32.isatty(0)) {
                    Win32.readConsoleLoop(sink, Tui::wake);
                    try {
                        sink.close();
                    } catch (java.io.IOException e) { /* ignore */ }
                    return;
                }
                java.io.FileInputStream in = new java.io.FileInputStream(java.io.FileDescriptor.in);
                byte[] b = new byte[READ_MAX];
                while (true) {
                    int n;
                    try {
                        n = in.read(b);
                    } catch (java.io.IOException e) {
                        n = -1;
                    }
                    if (n <= 0) break;
                    java.nio.ByteBuffer bb = java.nio.ByteBuffer.wrap(b, 0, n);
                    try {
                        while (bb.hasRemaining()) sink.write(bb);
                    } catch (java.io.IOException e) {
                        break;
                    }
                }
                try {
                    sink.close();
                } catch (java.io.IOException e) { /* ignore */ }
            }, "vitals-stdin");
            th.setDaemon(true);
            th.start();
        }

        void loop(java.nio.channels.Selector sel, java.nio.channels.Pipe.SourceChannel in) {
            long nextLocalNs = Sys.monoNs() + 300_000_000L;
            boolean dirty = true;
            long lastAgeS = 0;
            java.nio.ByteBuffer kb = java.nio.ByteBuffer.allocate(READ_MAX);
            while (!quitFlag) {
                int[] sz = t.size();
                if (sz[0] != scr.w || sz[1] != scr.h) {
                    scr.resize(sz[0], sz[1]);
                    dirty = true;
                    if (mode != LIVE) zDirty = true;
                }
                if (mode != LIVE && (zDirty || Sys.monoNs() - zLastNs > 30_000_000_000L)) refreshZoom(graphWidth());
                if (!haveData && conn != null && !slowPainted && Sys.monoNs() - connectNs > 10_000_000_000L) {
                    slowPainted = true;
                    dirty = true;
                }
                if ((cachedAt != 0 || jobs.cachedAt != 0 || showFleet) && Sys.now() != lastAgeS) {
                    lastAgeS = Sys.now();
                    dirty = true;
                }
                if (redrawAll) {
                    redrawAll = false;
                    scr.full = true;
                    dirty = true;
                }
                if (dirty) {
                    draw();
                    bytesOut += scr.flush(t.fdOut);
                    frames++;
                    dirty = false;
                }
                if (showJobs && conn != null) jobs.maybeRequest(conn);
                if (!showJobs && !showFleet && conn != null) pv.maybeRequest(conn, info, intervalS);
                // the main connection's channel in the selector
                java.nio.channels.SocketChannel ch = conn != null ? conn.ch : null;
                if (ch != connCh) {
                    if (connKey != null) connKey.cancel();
                    connKey = null;
                    connCh = ch;
                    if (ch != null) {
                        try {
                            if (ch.isBlocking()) ch.configureBlocking(false);
                            sel.selectNow(); // flush cancelled keys
                            sel.selectedKeys().clear();
                            connKey = ch.register(sel, java.nio.channels.SelectionKey.OP_READ);
                        } catch (java.io.IOException | RuntimeException e) {
                            connKey = null;
                        }
                    }
                }
                if (fleet != null) fleet.register(sel);
                long timeout = 1000;
                if (fleet != null) timeout = Math.min(timeout, fleet.timeoutMs());
                if (local != null) {
                    long now = Sys.monoNs();
                    timeout = nextLocalNs > now ? (nextLocalNs - now) / 1_000_000L + 1 : 0;
                }
                if (reconnectAtNs != 0) {
                    long now = Sys.monoNs();
                    long until = reconnectAtNs > now ? (reconnectAtNs - now) / 1_000_000L + 1 : 0;
                    timeout = Math.min(timeout, until);
                }
                try {
                    if (timeout <= 0) sel.selectNow();
                    else sel.select(timeout);
                } catch (java.io.IOException e) { /* ignore */ }
                boolean inReady = false, connReady = false;
                for (java.nio.channels.SelectionKey k : sel.selectedKeys()) {
                    if (k.channel() == in) inReady = true;
                    else if (k == connKey) connReady = true;
                }
                boolean fleetChanged = fleet != null && fleet.handle(sel);
                sel.selectedKeys().clear();
                if (inReady) {
                    kb.clear();
                    int n;
                    try {
                        n = in.read(kb);
                    } catch (java.io.IOException e) {
                        n = -1;
                    }
                    if (n < 0) break;
                    if (n > 0 && onKeys(Sys.str(kb.array(), 0, n))) dirty = true;
                }
                if (WAKE.getAndSet(false)) dirty = true;
                if (fleet != null) {
                    if (fleetChanged && showFleet) dirty = true;
                    if (fleet.tick() && showFleet) dirty = true;
                }
                if (conn != null && conn.broken) {
                    connLost("closed");
                    dirty = true;
                }
                if (conn != null && connReady) {
                    Proto.Conn cn = conn;
                    try {
                        if (!cn.fill(0)) {
                            connLost("closed");
                        } else {
                            lastFrameNs = Sys.monoNs();
                            drainFrames();
                        }
                    } catch (VErr e) { /* timeout: nothing new yet */ }
                    dirty = true;
                }
                if (conn != null) {
                    long quiet = Math.max(3 * intervalS * 1_000_000_000L, 10_000_000_000L);
                    if (Sys.monoNs() - lastFrameNs > quiet) {
                        connLost("went silent");
                        dirty = true;
                    }
                }
                if (reconnectAtNs != 0 && Sys.monoNs() >= reconnectAtNs) {
                    reconnectAtNs = 0;
                    connectHost();
                    dirty = true;
                }
                if (local != null && Sys.monoNs() >= nextLocalNs) {
                    localSample();
                    nextLocalNs = Sys.monoNs() + intervalS * 1_000_000_000L;
                    dirty = true;
                }
            }
        }

        long graphWidth() {
            long cols = scr.w;
            if (cols < 84) return Math.min(cols, 72);
            return (cols - 3) / 2;
        }

        /** Returns true when the screen needs a redraw. */
        public boolean onKeys(String keysIn) {
            String keys = keysIn;
            if (keyPend.length() == 1 && Sys.monoNs() - keyPendNs > ESC_JOIN_NS) keyPend = "";
            if (!keyPend.isEmpty()) {
                int n = Math.min(keysIn.length(), KEY_PEND_MAX + READ_MAX - keyPend.length());
                keys = keyPend + keysIn.substring(0, n);
                keyPend = "";
            }
            int i = 0;
            boolean changed = false;
            while (i < keys.length()) {
                if (keys.charAt(i) == 0x1b && i + 1 == keys.length()) {
                    keyPend = "\u001b";
                    keyPendNs = Sys.monoNs();
                    break;
                }
                Key pk = parseKey(keys, i);
                int k;
                switch (pk.kind()) {
                    case K_BYTE -> k = pk.b();
                    case K_MOUSE -> {
                        i += pk.len();
                        if (onMouse(pk.mouse())) changed = true;
                        continue;
                    }
                    case K_INCOMPLETE -> {
                        if (pk.len() <= KEY_PEND_MAX) keyPend = keys.substring(i, i + pk.len());
                        i = keys.length();
                        continue;
                    }
                    case K_IGNORED -> {
                        i += pk.len();
                        continue;
                    }
                    default -> {
                        i += pk.len();
                        if (onSequence(pk)) changed = true;
                        continue;
                    }
                }
                i += pk.len();
                if (k == t.quitChar && t.active) {
                    quitFlag = true; // the terminal's SIGQUIT key (see Term.VQUIT)
                    changed = true;
                    continue;
                }
                if (pv.wantProcs && !showJobs && !showFleet && pv.onKey(k, info)) {
                    changed = true;
                    continue;
                }
                switch (k) {
                    case 'q', 'Q', 3 -> quitFlag = true;
                    case '\t' -> nextHost();
                    case '+', '=', 'z' -> zoom(-1);
                    case '-', '_', 'Z' -> zoom(1);
                    case 'h' -> scroll(1);
                    case 'l' -> scroll(-1);
                    case 'L', 'g' -> {
                        mode = LIVE;
                        offset = 0;
                    }
                    case 'j', 'J' -> {
                        showJobs = !showJobs;
                        jobs.lastReqNs = 0;
                    }
                    case 'r' -> {
                        backoffMs = 0;
                        reconnectAtNs = 0;
                        connectHost();
                    }
                    case 'b', 'B' -> {
                        style = style == CLASSIC ? BTOP : CLASSIC;
                        layout.valid = false;
                        if (mode != LIVE) zDirty = true;
                    }
                    case 's', 'S' -> netSync = !netSync;
                    case 'o', 'O' -> {
                        if (style != BTOP || !panelsAvail()) continue;
                        panelsFlip = !panelsFlip;
                        pv.scroll = 0;
                    }
                    case 'f', 'F' -> toggleFleet();
                    case 'p', 'P' -> {
                        privacy = (privacy + 1) % 3;
                        layout.valid = false;
                    }
                    default -> {
                        if (k >= '1' && k <= '9') {
                            int idx = k - '1';
                            if (showFleet && idx < hosts.size()) toggleFleet();
                            if (idx < hosts.size() && idx != hostI) {
                                hostI = idx;
                                connectHost();
                            }
                        } else continue;
                    }
                }
                changed = true;
            }
            return changed;
        }

        boolean onSequence(Key key) {
            int a;
            String params;
            if (key.kind() == K_CSI) {
                a = key.fin();
                params = key.params();
            } else if (key.kind() == K_SS3) {
                a = key.fin();
                params = "";
            } else return false;
            if (params.isEmpty()) {
                switch (a) {
                    case 'D' -> scroll(1);
                    case 'C' -> scroll(-1);
                    case 'Z' -> {
                        if (key.kind() == K_CSI) prevHost();
                        else return false;
                    }
                    case 'A' -> { return nav(NAV_UP, false); }
                    case 'B' -> { return nav(NAV_DOWN, false); }
                    case 'H' -> { return nav(NAV_HOME, true); }
                    case 'F' -> { return nav(NAV_END, true); }
                    default -> { return false; }
                }
                return true;
            }
            if (key.kind() != K_CSI) return false;
            if (params.equals("1;2") && (a == 'A' || a == 'B')) return nav(a == 'A' ? NAV_UP : NAV_DOWN, true);
            if (a != '~') return false;
            switch (params) {
                case "5": return nav(NAV_PAGE_UP, false);
                case "6": return nav(NAV_PAGE_DOWN, false);
                case "5;2": return nav(NAV_PAGE_UP, true);
                case "6;2": return nav(NAV_PAGE_DOWN, true);
                case "1", "7": return nav(NAV_HOME, true);
                case "4", "8": return nav(NAV_END, true);
                default: return false;
            }
        }

        public boolean nav(int n, boolean page) {
            if (showJobs) return false;
            if (showFleet) {
                Fleet f = fleet;
                if (f == null) return false;
                Fleet.Grid g = f.grid;
                if (!g.scrolls()) return false;
                long step = switch (n) {
                    case NAV_UP, NAV_DOWN -> 1;
                    case NAV_PAGE_UP, NAV_PAGE_DOWN -> Math.max(g.vis, 2) - 1;
                    default -> g.rows;
                };
                long old = f.scroll;
                if (n == NAV_UP || n == NAV_PAGE_UP || n == NAV_HOME) f.scroll = Math.max(f.scroll - step, 0);
                else f.scroll = Math.min(f.scroll + step, g.maxFirst());
                return f.scroll != old;
            }
            if (!page && pv.wantProcs && procsOnScreen && n != NAV_HOME && n != NAV_END) {
                long before = pv.scroll;
                long pstep = (n == NAV_UP || n == NAV_DOWN) ? 1 : Math.max(pv.visible, 2) - 1;
                pv.scrollBy(n == NAV_UP || n == NAV_PAGE_UP ? -pstep : pstep);
                if (pv.scroll != before || vmax == 0) return true;
            }
            if (vmax == 0) return false;
            long step = switch (n) {
                case NAV_UP, NAV_DOWN -> 1;
                case NAV_PAGE_UP, NAV_PAGE_DOWN -> Math.max(vpage, 2) - 1;
                default -> vmax;
            };
            long old = vscroll;
            if (n == NAV_UP || n == NAV_PAGE_UP || n == NAV_HOME) vscroll = Math.max(vscroll - step, 0);
            else vscroll = Math.min(vscroll + step, vmax);
            return vscroll != old;
        }

        public boolean onMouse(Mouse m) {
            switch (m.ev()) {
                case EV_WHEEL_UP, EV_WHEEL_DOWN -> {
                    boolean up = m.ev() == EV_WHEEL_UP;
                    if (showFleet) return nav(up ? NAV_UP : NAV_DOWN, false);
                    Act over = hits.at(m.x(), m.y());
                    boolean onProcs = over != null && over.kind() == Act.PROCS;
                    boolean moved = false;
                    for (int i = 0; i < WHEEL_LINES; i++) if (nav(up ? NAV_UP : NAV_DOWN, !onProcs)) moved = true;
                    return moved;
                }
                case EV_PRESS -> {
                    if (m.button() != 0) return false;
                    press = new Press(m.x(), m.y(), m.y(), false, 0, hits.at(m.x(), m.y()));
                    return false;
                }
                case EV_DRAG -> {
                    Press p = press;
                    if (p == null) return false;
                    if (m.button() != 0 || m.y() == p.lastY()) return false;
                    long d = p.lastY() - m.y();
                    press = new Press(p.x(), p.y(), m.y(), true, p.acc(), p.target());
                    return dragBy(d);
                }
                case EV_RELEASE -> {
                    Press p = press;
                    if (p == null) return false;
                    press = null;
                    if (p.moved()) return false;
                    Act tg = p.target();
                    if (tg == null) return false;
                    Act r = hits.at(m.x(), m.y());
                    if (r == null) return false;
                    if (!tg.equals(r)) return false;
                    return act(tg);
                }
                default -> {
                    return false;
                }
            }
        }

        boolean dragBy(long d) {
            Press p = press;
            if (showFleet) {
                Fleet f = fleet;
                if (f == null) return false;
                long acc = p.acc() + d;
                long rh = Math.max(f.grid.rowH(0), 1);
                boolean moved = false;
                while (acc >= rh) {
                    moved = nav(NAV_DOWN, false) || moved;
                    acc -= rh;
                }
                while (acc <= -rh) {
                    moved = nav(NAV_UP, false) || moved;
                    acc += rh;
                }
                press = new Press(p.x(), p.y(), p.lastY(), p.moved(), acc, p.target());
                return moved;
            }
            boolean onProcs = p.target() != null && p.target().kind() == Act.PROCS;
            boolean moved = false;
            for (long i = 0; i < Math.abs(d); i++) moved = nav(d > 0 ? NAV_DOWN : NAV_UP, !onProcs) || moved;
            return moved;
        }

        public boolean act(Act a) {
            switch (a.kind()) {
                case Act.KEY -> {
                    return onKeys(String.valueOf((char) a.v()));
                }
                case Act.HOST -> {
                    long idx = a.v();
                    if (idx >= hosts.size()) return false;
                    if (showFleet) toggleFleet();
                    if (idx != hostI) {
                        hostI = (int) idx;
                        connectHost();
                    }
                    return true;
                }
                case Act.NAV -> {
                    return nav((int) a.v(), true);
                }
                default -> {
                    return false;
                }
            }
        }

        public void toggleFleet() {
            if (showFleet) {
                showFleet = false;
                if (fleet != null) fleet.close();
                layout.valid = false;
                return;
            }
            if (fleet == null) {
                try {
                    fleet = Fleet.create(hosts);
                } catch (RuntimeException e) {
                    return;
                }
            }
            fleet.open();
            showFleet = true;
        }

        public boolean panelsAvail() {
            if (!Panels.supportsProcs(info) && !Panels.supportsSensors(info)) return false;
            return Btop.kindOf(scr.w, scr.h) != Btop.TICKER;
        }

        void nextHost() {
            if (hosts.size() < 2) return;
            hostI = (hostI + 1) % hosts.size();
            connectHost();
        }

        void prevHost() {
            if (hosts.size() < 2) return;
            hostI = (hostI + hosts.size() - 1) % hosts.size();
            connectHost();
        }

        void zoom(int d) {
            int nm = (int) Sys.clamp(mode + d, 0, MODE_SPAN.length - 1);
            mode = nm;
            if (mode == LIVE) offset = 0;
            zDirty = true;
        }

        void scroll(int d) {
            if (mode == LIVE) {
                if (d > 0) {
                    mode = H1;
                    offset = 0;
                    zDirty = true;
                }
                return;
            }
            long span = MODE_SPAN[mode];
            long oldest = Math.max(cfg.tiers.m15.retention, Math.max(cfg.tiers.m1.retention, cfg.tiers.raw.retention));
            offset = Sys.clamp(Sys.satAdd(offset, Math.floorDiv(span, 2) * d), 0, Math.max(oldest, 0));
            zDirty = true;
        }

        // ------------------------------------------------------------ drawing

        public void draw() {
            Screen s = scr;
            s.clear();
            hits.clear();
            vmax = 0;
            vpage = 0;
            procsOnScreen = false;
            pv.wantProcs = false;
            pv.wantSensors = false;
            boolean tiny = style == BTOP && !showJobs ? (s.w < 16 || s.h < 2) : (s.w < 20 || s.h < 5);
            if (tiny) {
                s.text(0, 0, "vitals: too small", Term.DIM, s.w);
                return;
            }
            if (showFleet && fleet != null) {
                Fleet.draw(fleet, s, statusMsg, hits);
                return;
            }
            if (showJobs) {
                jobs.price = info.num("price_per_kwh");
                String cur = info.get("currency");
                jobs.currency = cur != null ? cur : "$";
                String os = info.get("os");
                jobs.macos = "macos".equals(os);
                String lm = loadingMsg();
                if (lm != null && connecting) {
                    s.text(0, 0, hostName(), Term.BOLD, s.w);
                    s.text(0, 2, lm, Term.DIM, s.w);
                    return;
                }
                String jv = info.get("jobs");
                jobs.off = jv != null && jv.equals("0");
                Boolean tracked = info.get("host") == null ? null : (jv != null && jv.equals("1"));
                jobs.draw(s, hostName(), conn != null, tracked);
                if (s.w >= 6) {
                    String jb = "j back";
                    boolean ok = true;
                    int base = (s.h - 1) * s.w;
                    for (int i = 0; i < 6; i++) ok = ok && s.ch[base + i] == jb.charAt(i);
                    if (ok) hits.add(0, s.h - 1, 6, 1, Act.key('j'));
                }
                return;
            }
            if (style == BTOP && Btop.fits(s.w, s.h)) {
                Btop.draw(this);
                return;
            }
            {
                String lm = loadingMsg();
                if (lm != null) {
                    s.text(0, 0, hostName(), Term.BOLD, s.w);
                    s.text(Math.max(s.w - ulen(lm), 0) / 2, s.h / 2, lm, Term.DIM, s.w);
                    footer(s.h - 1, s.w);
                    return;
                }
            }
            int cols = s.w;
            int rows = s.h;
            int ncol = cols < 84 ? 1 : 2;
            int colw = ncol == 1 ? Math.min(cols, 72) : (cols - 3) / 2;
            narrow = ncol == 1;
            long[] heights = new long[16];
            P p0 = new P(s, 0, colw, 0, true);
            Measure ctx = (gh, out) -> panels(p0, gh, out);
            LayoutKey key = new LayoutKey(cols, rows, hostI, ctx.measure(0, heights), gpus().size(), 0);
            int np = layout.plan(key, rows, ncol, ctx, heights);
            long gh = layout.gh;
            Derived d = derive(dir);
            header(d, ncol == 1 ? colw : cols);
            if (ncol == 1) {
                long y = 1;
                for (int pi = 0; pi < np; pi++) {
                    panel(pi, new P(s, 0, colw, y, false), gh);
                    y += heights[pi];
                }
                footer(y, colw);
            } else {
                long yl = 1, yr = 1;
                for (int pi = 0; pi < np; pi++) {
                    if (layout.side[pi] == 0) {
                        panel(pi, new P(s, 0, colw, yl, false), gh);
                        yl += heights[pi];
                    } else {
                        panel(pi, new P(s, colw + 3, colw, yr, false), gh);
                        yr += heights[pi];
                    }
                }
                long bottom = Math.max(yl, yr);
                for (long y = 1; y < Math.min(bottom, rows); y++) s.put(colw + 1, y, 0x2502, Term.DIM);
                footer(bottom, cols);
            }
        }

        public String cachedLabel() {
            if (cachedAt == 0) return "";
            return fit(48, Sys.u(" · cached ") + Math.max(0, Sys.now() - cachedAt) + "s ago", "");
        }

        public String hostName() {
            String h = info.get("host");
            return masked(24, 1, "host ", hostI + 1, h != null ? h : hosts.get(hostI).name());
        }

        public String cpuModel() {
            if (privacy >= 2) return "CPU";
            String c = info.get("cpu");
            return c != null ? c : "CPU";
        }

        String clock() {
            Sys.Tm tm = Sys.localTm(lastT > 0 ? lastT : Sys.now());
            return Sys.pad0(tm.hour, 2) + ":" + Sys.pad0(tm.min, 2) + ":" + Sys.pad0(tm.sec, 2);
        }

        void header(Derived d, long w) {
            Screen s = scr;
            String host = hostName();
            String clock = clock();
            String pw = d.watts != null ? Sys.u("↯") + wattsStr(d.watts) : "";
            if (pw.length() > 32) pw = "";
            long used = ulen(host) + clock.length() + ulen(pw);
            long gap = w > used ? w - used : 1;
            long x = s.text(0, 0, host, Term.BOLD, w);
            String cl = cachedLabel();
            if (!cl.isEmpty() && x + ulen(cl) + 2 < gap / 2 + x) x += s.text(x, 0, cl, Term.DIM, w - x);
            x += gap / 2;
            x += s.text(x, 0, pw, Term.fgc(Term.YELLOW), w - Math.min(x, w));
            x += gap - gap / 2;
            s.text(x, 0, clock, Term.DIM, w - Math.min(x, w));
        }

        public void footer(long y, long w) {
            Screen s = scr;
            if (y >= s.h) return;
            String up = vscroll > 0 ? Sys.u("▲ ") + vscroll + " rows" : "";
            String down = vscroll < vmax ? Sys.u("▼ ") + (vmax - vscroll) + " rows" : "";
            if (!statusMsg.isEmpty()) {
                Hint[] segs = {
                    Hint.styled(statusMsg, Term.fgc(Term.YELLOW)),
                    new Hint(up, Act.nav(NAV_PAGE_UP)),
                    new Hint(down, Act.nav(NAV_PAGE_DOWN)),
                };
                hintLine(s, y, w, segs, 1, hits);
                return;
            }
            String m = MODE_NAME[mode];
            String md = offset > 0 ? fit(32, m + " -" + Math.floorDiv(offset, 3600) + "h", m) : m;
            boolean btop = style == BTOP;
            String priv = switch (privacy) {
                case 0 -> "p privacy";
                case 1 -> "p privacy:names";
                default -> "p privacy:all";
            };
            Hint[] segs = {
                new Hint("q quits"),
                new Hint(md),
                new Hint("+", Act.key('+')),
                new Hint("/", null, true),
                new Hint("-", Act.key('-'), true),
                new Hint(" zoom", null, true),
                new Hint(Sys.u("←"), Act.key('h')),
                new Hint(Sys.u("→"), Act.key('l'), true),
                new Hint(" scroll", null, true),
                new Hint(btop ? "b classic" : "b btop", Act.key('b')),
                new Hint(!btop ? "" : netSync ? "s unsync" : "s sync", Act.key('s')),
                new Hint(!(btop && panelsAvail()) ? "" : (pv.wantProcs || pv.wantSensors) ? "o hide procs" : "o procs", Act.key('o')),
                new Hint(hosts.size() > 1 ? "tab host" : "", Act.key('\t')),
                new Hint("j jobs", Act.key('j')),
                new Hint(priv, Act.key('p')),
                new Hint(fit(16, intervalS + "s", "")),
                new Hint(up, Act.nav(NAV_PAGE_UP)),
                new Hint(down, Act.nav(NAV_PAGE_DOWN)),
            };
            hintLine(s, y, w, segs, segs.length - 2, hits);
        }

        // ------------------------------------------------------------ classic panels

        int panels(P p0, long gh, long[] heights) {
            int n = 0;
            for (int i = 0; i < 2 + MAX_GPUS + 3; i++) {
                long h = panel(i, p0, gh);
                if (h < 0) continue;
                heights[n++] = h;
            }
            return n;
        }

        /** Draw panel k; -1 if absent. */
        long panel(int k, P p0, long gh) {
            List<GpuDesc> gd = gpus();
            int ng = gd.size();
            P p = p0.copy();
            if (k == 0) cpuPanel(p, gh);
            else if (k <= ng) gpuPanel(p, gh, gd.get(k - 1), k - 1);
            else if (k == ng + 1) powerPanel(p, gh);
            else if (k == ng + 2) netPanel(p, gh);
            else if (k == ng + 3) {
                if (!diskPanel(p)) return -1;
            } else return -1;
            return p.lines;
        }

        public boolean zoomed() {
            return mode != LIVE && z.n > 0;
        }

        Graph.Slice zsrc(float[] v) {
            return new Graph.Slice(v, z.n);
        }

        void cpuPanel(P p, long gh) {
            Dir d = dir;
            section(p, cpuModel());
            long rw = rightWidth(p.w);
            Double t = d.get("t.cpu");
            String temp = t != null ? fit(16, ZigFmt.fmt(t, 0) + Sys.u("°C"), "") : "";
            Double cpu = zoomed() ? lastZ(z.cpu, z.n) : d.get("cpu");
            barLine(p, "CPU", cpu, temp, rw, null, 4);
            if (gh > 0) {
                if (zoomed()) graph(p, zsrc(z.cpu), gh, 100, null);
                else graph(p, hCpu, gh, 100, null);
            }
            double[] cores = new double[256];
            int nc = 0;
            while (nc < cores.length) {
                String nm = "c." + nc;
                Double v = d.get(nm);
                if (v == null) {
                    if (!d.map.containsKey(nm)) break;
                    cores[nc] = 0;
                    nc++;
                    continue;
                }
                cores[nc] = v;
                nc++;
            }
            if (nc > 0) {
                long ch = gh == 0 ? 1 : gh <= 4 ? 2 : 3;
                long[] groups = null;
                Double e = info.num("cores.e");
                if (e != null) {
                    long ne = Sys.clampUsize(e, nc);
                    groups = new long[] {ne, nc - ne};
                }
                double[] cs = java.util.Arrays.copyOf(cores, nc);
                if (narrow) coreNumbers(p, cs, groups != null ? groups[0] : -1);
                else coreStrip(p, cs, ch, groups);
                int top = 0;
                int hot = 0;
                for (int i = 0; i < nc; i++) {
                    if (cs[i] > cs[top]) top = i;
                    if (cs[i] >= 90) hot++;
                }
                String detail = "";
                Double ce = d.get("cpu.e");
                if (ce != null) {
                    Double cp = d.get("cpu.p");
                    if (cp != null) detail = fit(48, "E " + ZigFmt.fmt(ce, 0) + "%  P " + ZigFmt.fmt(cp, 0) + Sys.u("%  ·  "), "");
                }
                String line = hot > 0
                        ? fit(160, detail + "max c" + top + " " + ZigFmt.fmt(cs[top], 0) + Sys.u("%  ·  ") + hot + " of " + nc + Sys.u(" ≥90%"), "")
                        : fit(160, detail + "max c" + top + " " + ZigFmt.fmt(cs[top], 0) + Sys.u("%  ·  ") + nc + " cores", "");
                p.txt(0, line, Term.DIM);
                p.nl();
            }
            Double mt = d.get("mem.total");
            if (mt != null) {
                double mu = orZero(d.get("mem.used"));
                String right = human(16, mu * 1048576, "") + "/" + human(16, mt * 1048576, "");
                if (d.get("mem.app") != null && mt > 0) {
                    ramStacked(p, d, mt, right, rw, "linux".equals(info.get("os")));
                } else barLine(p, "RAM", mt > 0 ? 100 * mu / mt : null, right, rw, null, 4);
                if (gh > 0) {
                    long rh = Math.max(1, gh / 2);
                    if (zoomed()) graph(p, zsrc(z.ram), rh, 100, null);
                    else graph(p, hRam, rh, 100, null);
                }
            }
            Double st = d.get("swap.total");
            if (st != null && st > 0) {
                double su = orZero(d.get("swap.used"));
                String right = human(16, su * 1048576, "") + "/" + human(16, st * 1048576, "");
                barLine(p, "SWAP", 100 * su / st, right, rw, null, 4);
            }
            Double pm = d.get("psi.mem");
            if (pm != null && pm >= 1) {
                p.txt(0, fit(96, "memory pressure " + ZigFmt.fmt(pm, 0) + "% stalled  io " + ZigFmt.fmt(orZero(d.get("psi.io")), 0) + "%", ""), Term.fgc(Term.YELLOW));
                p.nl();
            }
        }

        void gpuPanel(P p, long gh, GpuDesc g, int gi) {
            Dir d = dir;
            String pre = g.prefix();
            section(p, privacy >= 2 ? "GPU" : g.name());
            long rw = rightWidth(p.w);
            String tkey = g.kind() == GPU_AMD ? "t.agpu" : pre + ".t";
            Double tv = d.get(tkey);
            String temp = tv != null ? fit(16, ZigFmt.fmt(tv, 0) + Sys.u("°C"), "") : "";
            Double util = zoomed() ? lastZ(z.gpu[gi], z.n) : d.get(pre + ".u");
            barLine(p, "GPU", util, temp, rw, null, 4);
            if (gh > 0) {
                if (zoomed()) graph(p, zsrc(z.gpu[gi]), gh, 100, null);
                else graph(p, hGpu[gi], gh, 100, null);
            }
            String[][] mems = switch (g.kind()) {
                case GPU_NVIDIA -> new String[][] {{"VRAM", "mem", "memt"}};
                case GPU_AMD -> new String[][] {{"VRAM", "vram", "vramt"}, {"SHRD", "gtt", "gttt"}};
                default -> new String[][] {{"GMEM", "mem", "memt"}};
            };
            for (String[] m : mems) {
                Double used = d.get(pre + "." + m[1]);
                if (used == null) continue;
                Double total = d.get(pre + "." + m[2]);
                if (total == null) continue;
                if (total <= 0) continue;
                String right = human(16, used * 1048576, "") + "/" + human(16, total * 1048576, "");
                barLine(p, m[0], 100 * used / total, right, rw, null, 4);
            }
            if (g.kind() == GPU_NVIDIA) {
                Double sm = d.get(pre + ".sm");
                Double thr = d.get(pre + ".thr");
                if (sm != null) {
                    long tt = thr != null ? Sys.clampUsize(thr, 0xffffffffL) : 0;
                    String why = (tt & 0x20) != 0 || (tt & 0x40) != 0 ? "  thermal throttle" : (tt & 0x4) != 0 ? "  power cap" : "";
                    p.txt(0, fit(96, ZigFmt.fmt(sm, 0) + " MHz" + why, ""), !why.isEmpty() ? Term.fgc(Term.YELLOW) : Term.DIM);
                    p.nl();
                }
            }
        }

        void powerPanel(P p, long gh) {
            Power pw = power(dir);
            section(p, "Power");
            long x = p.txt(0, Sys.u("↯ "), Term.fgc(Term.YELLOW));
            if (pw.total != null) {
                x += p.txt(x, wattsStr(pw.total), Term.BOLD);
                x += p.txt(x, fit(96, Sys.u(" total · ") + pw.label, ""), Term.DIM);
            } else x += p.txt(x, "total n/a", Term.DIM);
            String extra = "";
            Double b = dir.get("batt");
            if (b != null) {
                double ac = orZero(dir.get("ac"));
                extra = fit(96, "batt " + ZigFmt.fmt(b, 0) + "%" + (ac > 0 ? " AC" : ""), "");
            }
            if (!extra.isEmpty() && x + 2 + ulen(extra) <= p.w) p.txt(p.w - ulen(extra), extra, Term.DIM);
            p.nl();
            if (gh > 0) {
                if (zoomed()) {
                    Graph.Slice zs = zsrc(z.watts);
                    graph(p, zs, Math.max(1, gh / 2), Graph.zmax(zs.max((int) p.w), 1), Term.fgc(Term.YELLOW));
                } else if (hWatts.max(p.w) > 0) {
                    double limits = 0;
                    for (int i = 0; i < pw.n; i++) limits += orZero(pw.parts[i].limit());
                    graph(p, hWatts, Math.max(1, gh / 2), Graph.zmax(Graph.zmax(hWatts.max(p.w), limits), 1), Term.fgc(Term.YELLOW));
                }
            }
            double ref = pw.total != null ? pw.total : 1;
            long lw = 4;
            for (int i = 0; i < pw.n; i++) {
                ref = Graph.zmax(ref, orZero(pw.parts[i].w()));
                lw = Math.max(lw, pw.parts[i].label().length());
            }
            long rw = rightWidth(p.w);
            for (int i = 0; i < pw.n; i++) {
                PowerPart pt = pw.parts[i];
                if (pt.w() == null) {
                    barLine(p, pt.label(), null, "", rw, "n/a", lw);
                    continue;
                }
                double w = pt.w();
                String right = pt.limit() != null ? fit(32, "of " + ZigFmt.fmt(pt.limit(), 0) + "W", "")
                        : pw.total != null ? fit(32, ZigFmt.fmt(100 * w / ref, 0) + "% of total", "") : "";
                barLine(p, pt.label(), 100 * w / (pt.limit() != null ? pt.limit() : ref), right, rw, fit(16, wattsStr(w), "?"), lw);
            }
            Double price = info.num("price_per_kwh");
            if (price != null) {
                String cur = info.get("currency");
                if (cur == null) cur = "$";
                if (zoomed()) {
                    String line = fit(128, MODE_NAME[mode] + " window: " + ZigFmt.fmt(z.kwh, 2) + " kWh = " + cur + ZigFmt.fmt(z.kwh * price, 2) + " (" + cur + ZigFmt.fmt(price, 2) + "/kWh)", "");
                    p.txt(0, line, Term.DIM);
                    p.nl();
                } else if (pw.total != null) {
                    double t = pw.total;
                    boolean wallKnown = pw.label.equals("whole Mac");
                    Double bw = info.num("baseline_watts");
                    double base = bw != null ? bw : 30;
                    Double ef = info.num("psu_efficiency");
                    double eff = ef != null ? ef : 0.9;
                    Double pl = dir.get("p.wall");
                    double wall = pl != null ? pl : wallKnown ? t : (t + base) / eff;
                    String line = fit(128, cur + ZigFmt.fmt(wall / 1000 * price, 3) + Sys.u("/h · ") + cur + ZigFmt.fmt(wall * 24 / 1000 * price, 2) + "/day at "
                            + (pl != null || wallKnown ? "" : Sys.u("≈")) + ZigFmt.fmt(wall, 0) + "W" + (pl != null ? " wall" : wallKnown ? "" : " wall est."), "");
                    p.txt(0, line, Term.DIM);
                    p.nl();
                }
            }
            if (!pw.note.isEmpty()) {
                p.txt(0, pw.note, Term.DIM);
                p.nl();
            }
        }

        boolean diskPanel(P p) {
            Dir d = dir;
            boolean any = false;
            for (int i = 0; i < d.n; i++) {
                String name = d.names[i];
                if (name.startsWith("d.") || name.startsWith("fs.")) {
                    any = true;
                    break;
                }
            }
            if (!any) return false;
            section(p, "Disk");
            long rw = rightWidth(p.w);
            long lw = 4;
            for (int i = 0; i < d.n; i++) {
                String name = d.names[i];
                if (name.startsWith("d.") && name.endsWith(".u")) lw = Math.max(lw, Math.min(Math.max(ulen(name) - 4, 0), 10));
            }
            int diskI = 0;
            for (int i = 0; i < d.n; i++) {
                String name = d.names[i];
                if (!name.startsWith("d.") || !name.endsWith(".u") || name.length() < 4) continue;
                String dn = name.substring(2, name.length() - 2);
                if (dn.length() + 4 > 64) continue;
                double r = orZero(d.get("d." + dn + ".r"));
                double w = orZero(d.get("d." + dn + ".w"));
                Double u = d.get(name);
                String right = Sys.u("▼") + human(16, r * 1024, "") + Sys.u(" ▲") + human(16, w * 1024, "");
                diskI++;
                String shown = masked(16, 2, "disk", diskI, dn);
                barLine(p, ucut(shown, lw), u, right, Math.max(rw, ulen(right)), null, lw);
            }
            int volI = 0;
            for (int i = 0; i < d.n; i++) {
                String name = d.names[i];
                if (!name.startsWith("fs.") || !name.endsWith(".size") || name.length() < 8) continue;
                String lbl = name.substring(3, name.length() - 5);
                Double size = d.get(name);
                if (size == null) continue;
                if (lbl.length() + 8 > 64) continue;
                Double used = d.get("fs." + lbl + ".used");
                if (used == null) continue;
                String right = human(16, used * 1048576, "") + "/" + human(16, size * 1048576, "");
                volI++;
                String vl = masked(16, 2, "vol", volI, lbl);
                barLine(p, ucut(vl, lw), size > 0 ? 100 * used / size : null, right, Math.max(rw, ulen(right)), null, lw);
            }
            return true;
        }

        void netPanel(P p, long gh) {
            section(p, "Network");
            Derived d = derive(dir);
            long half = p.w / 2;
            long x = p.txt(0, Sys.u("▼ "), Term.fgc(Term.CYAN));
            p.txt(x, human(24, d.rx != null ? d.rx : 0, "/s"), Term.BOLD);
            x = half;
            x += p.txt(x, Sys.u("▲ "), Term.fgc(Term.MAGENTA));
            p.txt(x, human(24, d.tx != null ? d.tx : 0, "/s"), Term.BOLD);
            p.nl();
            long nh = gh > 0 ? Math.max(1, gh / 2) : 1;
            double top;
            if (zoomed()) {
                Graph.Slice zr = zsrc(z.rx), zt = zsrc(z.tx);
                top = Graph.zmax(1, Graph.zmax(zr.max((int) p.w), zt.max((int) p.w)));
                graph(p, zr, nh, top, Term.fgc(Term.CYAN));
                graph(p, zt, nh, top, Term.fgc(Term.MAGENTA));
            } else {
                top = Graph.zmax(1, Graph.zmax(hRx.max(p.w), hTx.max(p.w)));
                graph(p, hRx, nh, top, Term.fgc(Term.CYAN));
                graph(p, hTx, nh, top, Term.fgc(Term.MAGENTA));
            }
            String line = fit(96, "peak " + human(24, top, "/s"), "");
            Double tsRx = null, tsTx = null;
            for (int i = 0; i < dir.n; i++) {
                String name = dir.names[i];
                if (!name.startsWith("n.") || name.length() < 6) continue;
                if (!ifaceKind(name.substring(2, name.length() - 3)).equals("tailscale")) continue;
                if (name.endsWith(".rx")) tsRx = (tsRx != null ? tsRx : 0) + orZero(dir.get(name)) * 1024;
                if (name.endsWith(".tx")) tsTx = (tsTx != null ? tsTx : 0) + orZero(dir.get(name)) * 1024;
            }
            if (tsRx != null || tsTx != null) {
                line = fit(128, line + Sys.u("  ·  ") + vpnLabel() + Sys.u(" ▼") + human(24, tsRx != null ? tsRx : 0, "/s") + Sys.u(" ▲") + human(24, tsTx != null ? tsTx : 0, "/s"), line);
            }
            if (zoomed()) {
                line = fit(160, line + Sys.u("  ·  ") + Sys.fmtLocal(z.start).substring(5) + Sys.u(" → ") + Sys.fmtLocal(z.end).substring(5) + " (" + z.tier + ")", line);
            }
            p.txt(0, line, Term.DIM);
            p.nl();
        }

        // ------------------------------------------------------------ dump

        void dump(String spec, int nframes) {
            int[] wh = parseDumpSize(spec);
            if (wh == null) throw new VErr("BadSize");
            int w = wh[0], h = wh[1];
            scr.resize(w, h);
            if (!showFleet) connectHost();
            Sys.Out out = new Sys.Out();
            try {
                for (int fr = 0; fr < nframes; fr++) {
                    if (showFleet && fleet != null) fleet.gather(3000);
                    long until = Sys.monoNs() + 2500_000_000L;
                    while (!showFleet && Sys.monoNs() < until) {
                        if (local != null) {
                            localSample();
                            Sys.sleepMs(intervalS * 1000);
                        } else if (conn != null) {
                            if (showJobs) jobs.maybeRequest(conn);
                            try {
                                conn.fill(200);
                            } catch (VErr e) { /* timeout */ }
                            drainFrames();
                        } else Sys.sleepMs(50);
                    }
                    if (mode != LIVE) {
                        refreshZoom(graphWidth());
                        if (conn != null) {
                            long tEnd = Sys.monoNs() + 3000_000_000L;
                            while (z.n == 0 && Sys.monoNs() < tEnd) {
                                try {
                                    conn.fill(200);
                                } catch (VErr e) { /* timeout */ }
                                drainFrames();
                            }
                        }
                    }
                    draw();
                    if (dumpScroll > 0) {
                        if (showFleet) {
                            if (fleet != null) fleet.scroll = dumpScroll;
                        } else vscroll = dumpScroll;
                        draw();
                    }
                    if (dumpKeys != null) {
                        String ks = dumpKeys;
                        int i = 0;
                        while (i < ks.length()) {
                            int n = parseKey(ks, i).len();
                            onKeys(ks.substring(i, i + n));
                            draw();
                            i += n;
                        }
                    }
                    if (!showFleet && !showJobs && (pv.wantProcs || pv.wantSensors)) {
                        if (local != null) {
                            localPanels();
                            if (pv.wantProcs) {
                                Sys.sleepMs(1000);
                                localPanels();
                            }
                        } else if (conn != null) {
                            Proto.Conn cn = conn;
                            pv.maybeRequest(cn, info, intervalS);
                            long tEnd = Sys.monoNs() + 4000_000_000L;
                            while (Sys.monoNs() < tEnd && ((pv.wantProcs && Panels.supportsProcs(info) && (!pv.haveProcs || pv.hdr.window == 0))
                                    || (pv.wantSensors && Panels.supportsSensors(info) && !pv.haveSensors))) {
                                boolean alive;
                                try {
                                    alive = cn.fill(200);
                                } catch (VErr e) {
                                    alive = true;
                                }
                                if (!alive) break;
                                drainFrames();
                                pv.maybeRequest(cn, info, intervalS);
                            }
                        }
                        draw();
                    }
                    Term.Bytes line = new Term.Bytes();
                    for (int y = 0; y < h; y++) {
                        line.n = 0;
                        boolean haveCur = false;
                        long cur = 0;
                        for (int xx = 0; xx < w; xx++) {
                            int i = y * w + xx;
                            long st = scr.st[i];
                            if (dumpAnsi && (!haveCur || cur != st)) {
                                Term.sgr(line, st);
                                cur = st;
                                haveCur = true;
                            }
                            int before = line.n;
                            if (line.utf8(scr.ch[i]) < 0) line.n = before; // not encodable: nothing
                        }
                        if (dumpAnsi) {
                            line.add("\u001b[0m");
                            out.write(line.str());
                        } else {
                            int n = line.n;
                            while (n > 0 && line.a[n - 1] == ' ') n--;
                            out.write(Sys.str(line.a, 0, n));
                        }
                        out.write("\n");
                    }
                    out.write("----\n");
                }
            } finally {
                out.flush();
            }
        }
    }

    // ---------------------------------------------------------------- classic panel writer

    static final class P {
        final Screen scr;
        final long x, w, y;
        final boolean dry;
        long lines = 0;

        P(Screen scr, long x, long w, long y, boolean dry) {
            this.scr = scr;
            this.x = x;
            this.w = w;
            this.y = y;
            this.dry = dry;
        }

        P copy() {
            return new P(scr, x, w, y, dry);
        }

        long row() { return y + lines; }

        void nl() { lines++; }

        long txt(long col, String s, long st) {
            if (dry || col >= w) return ulen(s);
            return scr.text(x + col, row(), s, st, w - col);
        }

        void rep(long col, int ch, long n, long st) {
            if (dry) return;
            for (long i = 0; i < n && col + i < w; i++) scr.put(x + col + i, row(), ch, st);
        }

        void put(long col, int ch, long st) {
            if (dry || col >= w) return;
            scr.put(x + col, row(), ch, st);
        }
    }

    static long rightWidth(long w) {
        return Sys.clamp(w / 3, 6, 13);
    }

    static void section(P p, String title) {
        long x = p.txt(0, Sys.u("─ "), Term.DIM);
        x += p.txt(x, title, Term.BOLD);
        x += p.txt(x, " ", Term.PLAIN);
        if (x < p.w) p.rep(x, 0x2500, p.w - x, Term.DIM);
        p.nl();
    }

    static void bar(P p, long col, Double pct, long bw) {
        if (pct == null) {
            p.rep(col, 0x00B7, bw, Term.DIM);
            return;
        }
        double v = pct;
        long n = (long) Sys.round(Graph.zclamp(v, 0, 100) / 100 * (double) bw);
        p.rep(col, 0x2588, n, pctColor(v));
        p.rep(col + n, 0x2591, bw - n, Term.DIM);
    }

    static String pct3(double v) {
        return fit(16, ZigFmt.padLeft(ZigFmt.fmt(v, 0), 3) + "%", "");
    }

    static void ramStacked(P p, Dir d, double mt, String right, long rw, boolean linux) {
        double app = orZero(d.get("mem.app"));
        double wired = orZero(d.get("mem.wired"));
        Double compV = d.get("mem.comp");
        if (compV == null) compV = d.get("zram.mem");
        double comp = orZero(compV);
        double free = orZero(d.get("mem.free"));
        double rest = Graph.zmax(0, mt - app - wired - comp - free);
        Double mc = d.get("mem.cache");
        double cache = Graph.zmin(mc != null ? mc : rest, rest);
        String[] names = {linux ? "used" : "app", linux ? "kernel" : "wired", linux ? "zram" : "comp", "cache"};
        double[] vals = {app, wired, comp, cache};
        long[] sts = {Term.fgc(Term.YELLOW), Term.fgc(Term.RED), Term.fgc(Term.MAGENTA), Term.fgc(Term.CYAN)};
        List<Integer> segs = new ArrayList<>();
        for (int i = 0; i < 4; i++) {
            if (i == 2 && compV == null) continue;
            segs.add(i);
        }
        double used = app + wired + comp;
        double pct = 100 * used / mt;
        String value = pct3(pct);
        long vw = Math.max(4, ulen(value));
        long need = 4 + 1 + 1 + vw + 1 + rw;
        long bw = p.w > need + 4 ? p.w - need : 4;
        p.txt(0, "RAM", Term.BOLD);
        long x = 5;
        double acc = 0;
        long drawn = 0;
        for (int k : segs) {
            acc += vals[k];
            long upto = (long) Sys.round(Graph.zclamp(acc / mt, 0, 1) * (double) bw);
            if (upto > drawn) {
                p.rep(x + drawn, 0x2588, upto - drawn, sts[k]);
                drawn = upto;
            }
        }
        if (bw > drawn) p.rep(x + drawn, 0x2591, bw - drawn, Term.DIM);
        x += bw + 1;
        x += vw - ulen(value);
        x += p.txt(x, value, pctColor(pct));
        x += 1;
        long rl = ulen(right);
        if (rw > rl) x += rw - rl;
        p.txt(x, right, Term.PLAIN);
        p.nl();
        long lx = 4;
        boolean broke = false;
        for (int k : segs) {
            String t = fit(32, names[k] + " " + human(16, vals[k] * 1048576, ""));
            if (t == null) continue;
            if (lx > 5) lx += 1;
            if (lx + 1 + ulen(t) > p.w) {
                broke = true;
                break;
            }
            lx += p.txt(lx, Sys.u("■"), sts[k]);
            lx += p.txt(lx, t, Term.DIM);
            lx += 1;
        }
        if (!broke) {
            String t = fit(32, "free " + human(16, free * 1048576, ""), "");
            if (lx > 5) lx += 1;
            if (lx + ulen(t) <= p.w) p.txt(lx, t, Term.DIM);
        }
        p.nl();
    }

    static void barLine(P p, String label, Double pct, String right, long rw, String valueIn, long lw) {
        String value = valueIn != null ? valueIn : pct != null ? pct3(pct) : " n/a";
        long vw = Math.max(4, ulen(value));
        long need = lw + 1 + 1 + vw + 1 + rw;
        long bw = p.w > need + 4 ? p.w - need : 4;
        p.txt(0, label, Term.BOLD);
        long x = lw + 1;
        bar(p, x, pct, bw);
        x += bw + 1;
        x += vw - ulen(value);
        x += p.txt(x, value, pctColor(pct));
        x += 1;
        long rl = ulen(right);
        if (rw > rl) x += rw - rl;
        p.txt(x, right, Term.PLAIN);
        p.nl();
    }

    static void graph(P p, Graph.Src src, long h, double top, Long tint) {
        long w = p.w;
        long r = h;
        while (r > 0) {
            r--;
            if (!p.dry) {
                for (int i = 0; i < w; i++) {
                    float v = src.at((int) w, i);
                    long lv = 0;
                    if (!Float.isNaN(v)) {
                        double frac = top > 0 ? Graph.zmax(0, (double) v) / top : 0;
                        lv = (long) Sys.round(Graph.zmin(1.0, frac) * (double) (h * 8));
                        if (v > 0 && lv == 0) lv = 1;
                    }
                    long cell = lv > r * 8 ? Math.min(8, lv - r * 8) : 0;
                    if (cell > 0) {
                        long st = tint != null ? tint : (top == 100 ? pctColor(Float.isNaN(v) ? null : (Double) (double) v) : Term.DIM);
                        p.put(i, BLOCKS[(int) cell], st);
                    } else if (r == 0) {
                        p.put(i, 0x2581, Term.DIM);
                    }
                }
            }
            p.nl();
        }
    }

    public static Double lastZ(float[] v, int n) {
        for (int i = n - 1; i >= 0; i--) if (!Float.isNaN(v[i])) return (double) v[i];
        return null;
    }

    static void coreNumbers(P p, double[] cores, long brk) {
        long x = 0;
        for (int i = 0; i < cores.length; i++) {
            double v = cores[i];
            long pct = (long) Sys.round(Graph.zclamp(v, 0, 100));
            String t = Long.toString(pct);
            boolean sep = brk >= 0 && brk == i && i > 0;
            long need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + t.length();
            if (x > 0 && x + need > p.w) {
                p.nl();
                x = 0;
            }
            if (x > 0) x += 1;
            if (sep) {
                p.put(x, 0x2502, Term.DIM);
                x += 2;
            }
            x += p.txt(x, t, pctColor(v));
        }
        p.nl();
    }

    static void coreStrip(P p, double[] cores, long h, long[] groups) {
        int n = cores.length;
        if (n == 0) return;
        long w = p.w;
        long gap = 2L * n - 1 <= w ? 1 : 0;
        long room = w - (groups != null ? 1 : 0);
        long cw = Sys.clamp(Math.max((room + gap) / n - gap, 0), 1, 5);
        long perLine = Math.max(1, (w + gap) / (cw + gap));
        long brk = -1;
        if (groups != null && gap == 1 && n * (cw + gap) + 1 <= w) brk = groups[0];
        for (long start = 0; start < n; start += perLine) {
            int end = (int) Math.min(n, start + perLine);
            long r = h;
            while (r > 0) {
                r--;
                long x = 0;
                for (int i = (int) start; i < end; i++) {
                    double v = cores[i];
                    if (brk >= 0 && i == brk) {
                        p.put(x, 0x2502, Term.DIM);
                        x += 1;
                    }
                    long lv = (long) Sys.round(Graph.zclamp(v, 0, 100) / 100 * (double) (h * 8));
                    if (v >= 1 && lv == 0) lv = 1;
                    long cell = lv > r * 8 ? Math.min(8, lv - r * 8) : 0;
                    if (cell > 0) p.rep(x, BLOCKS[(int) cell], cw, pctColor(v));
                    else if (r == 0) p.rep(x, 0x2581, cw, Term.DIM);
                    x += cw;
                    if (gap == 1 && i < end - 1) x += 1;
                }
                p.nl();
            }
            if (cw >= 2) {
                long x = 0;
                for (int i = (int) start; i < end; i++) {
                    double v = cores[i];
                    if (brk >= 0 && i == brk) {
                        p.put(x, 0x2502, Term.DIM);
                        x += 1;
                    }
                    long pct = (long) Sys.round(Graph.zclamp(v, 0, 100));
                    String txt = cw >= 4 ? pct + "%" : Long.toString(Math.min(pct, cw >= 3 ? 100 : 99));
                    long pad = Math.max(cw - txt.length(), 0);
                    p.txt(x + pad, txt, pctColor(v));
                    x += cw;
                    if (gap == 1 && i < end - 1) x += 1;
                }
                p.nl();
            }
        }
    }
}
