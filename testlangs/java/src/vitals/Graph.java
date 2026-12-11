package vitals;

import vitals.Term.Screen;

/**
 * Braille graphs and gradient meters (graph.zig). Sample sources return NaN
 * for a missing value (Zig: null).
 */
public final class Graph {
    private Graph() {}

    public static final int UP = 0, DOWN = 1;
    public static final int BY_HEIGHT = 0, BY_VALUE = 1;

    /** A sample source: i-th of the last n values (0 = oldest), NaN when missing. */
    public interface Src {
        float at(int n, int i);
    }

    /** Zig @max/@min on floats: a NaN operand yields the other one. */
    public static double zmax(double a, double b) {
        if (Double.isNaN(a)) return b;
        if (Double.isNaN(b)) return a;
        return Math.max(a, b);
    }

    public static double zmin(double a, double b) {
        if (Double.isNaN(a)) return b;
        if (Double.isNaN(b)) return a;
        return Math.min(a, b);
    }

    /** std.math.clamp with Zig's NaN handling (NaN -> hi). */
    public static double zclamp(double v, double lo, double hi) {
        return zmax(lo, zmin(v, hi));
    }

    /** A three-stop colour gradient (inks). */
    public record Grad(int s, int m, int e) {
        public int at(double fracIn) {
            double f = Sys.round(zclamp(fracIn, 0, 1) * 200) / 200;
            int a = f < 0.5 ? s : m;
            int b = f < 0.5 ? m : e;
            double k = f < 0.5 ? f * 2 : (f - 0.5) * 2;
            return Term.rgb(mix(Term.r8(a), Term.r8(b), k), mix(Term.g8(a), Term.g8(b), k), mix(Term.b8(a), Term.b8(b), k));
        }

        static int mix(int a, int b, double k) {
            double v = a + ((double) b - a) * k;
            return (int) Sys.round(zclamp(v, 0, 255));
        }
    }

    public static final Grad DEFAULT_GRAD = new Grad(Term.rgb(0x77, 0xca, 0x9b), Term.rgb(0xcb, 0xc0, 0x6c), Term.rgb(0xdc, 0x4c, 0x4c));

    public static int gradient(double frac) {
        return DEFAULT_GRAD.at(frac);
    }

    public static final int BG = Term.rgb(0x24, 0x26, 0x2b);
    public static final int METER_BG = Term.rgb(0x40, 0x40, 0x40);

    static final int[] UP_LEFT = {6, 2, 1, 0};
    static final int[] UP_RIGHT = {7, 5, 4, 3};

    public static int cell(long l, long r, int dir) {
        int bits = 0;
        for (int k = 0; k < Math.min(l, 4); k++) bits |= 1 << (dir == UP ? UP_LEFT[k] : UP_LEFT[3 - k]);
        for (int k = 0; k < Math.min(r, 4); k++) bits |= 1 << (dir == UP ? UP_RIGHT[k] : UP_RIGHT[3 - k]);
        return 0x2800 + bits;
    }

    /** Dots (0 .. 4h) for value v (NaN: none) on a scale of top. */
    public static long level(float v, double top, long h) {
        if (Float.isNaN(v)) return 0;
        if (!(top > 0) || !(v > 0)) return 0;
        double dots = (double) (h * 4);
        long lv = (long) Sys.round(zclamp((double) v / top, 0, 1) * dots);
        return Math.max(lv, 1);
    }

    public static final class Opts {
        public double top = 100;
        public int dir = UP;
        public int color = BY_HEIGHT;
        public Grad grad = DEFAULT_GRAD;
        public boolean background = false;
        /** ink for empty columns of the base row, or -1 (none) */
        public int baseline = -1;

        public Opts top(double t) { top = t; return this; }
        public Opts dir(int d) { dir = d; return this; }
        public Opts color(int c) { color = c; return this; }
        public Opts grad(Grad g) { grad = g; return this; }
        public Opts background(boolean b) { background = b; return this; }
        public Opts baseline(int b) { baseline = b; return this; }
    }

    public static void draw(Screen s, long x, long y, long w, long h, Src src, Opts o) {
        if (w == 0 || h == 0) return;
        int n = (int) (2 * w);
        for (int cx = 0; cx < w; cx++) {
            float vl = src.at(n, 2 * cx);
            float vr = src.at(n, 2 * cx + 1);
            long ll = level(vl, o.top, h);
            long lr = level(vr, o.top, h);
            double vmax = Math.max(Float.isNaN(vl) ? 0 : (double) vl, Float.isNaN(vr) ? 0 : (double) vr);
            for (int r = 0; r < h; r++) {
                long base = o.dir == UP ? (h - 1 - r) * 4 : (long) r * 4;
                long fl = Math.min(4, Math.max(ll - base, 0));
                long fr = Math.min(4, Math.max(lr - base, 0));
                long st = o.background ? Term.bgInk(BG) : 0;
                if (fl == 0 && fr == 0) {
                    boolean baseRow = o.dir == UP ? r == h - 1 : r == 0;
                    if (o.baseline != -1 && baseRow) {
                        s.put(x + cx, y + r, cell(1, 1, o.dir), Term.ink(o.baseline));
                        continue;
                    }
                    s.put(x + cx, y + r, ' ', st);
                    continue;
                }
                double frac = o.color == BY_HEIGHT
                        ? (double) (o.dir == UP ? h - r : r + 1) / (double) h
                        : (o.top > 0 ? vmax / o.top : 0);
                st = Term.withFg(st, o.grad.at(frac));
                s.put(x + cx, y + r, cell(fl, fr, o.dir), st);
            }
        }
    }

    public static final class MeterOpts {
        public Grad grad = DEFAULT_GRAD;
        public int empty = METER_BG;
        public boolean reverse = false;

        public MeterOpts grad(Grad g) { grad = g; return this; }
        public MeterOpts empty(int e) { empty = e; return this; }
        public MeterOpts reverse(boolean r) { reverse = r; return this; }
    }

    /** One-row gradient meter of w cells for pct (NaN: none). */
    public static void meter(Screen s, long x, long y, long w, double pct, MeterOpts o) {
        if (Double.isNaN(pct)) {
            s.repeat(x, y, 0x25A0, w, Term.ink(o.empty));
            return;
        }
        double fw = (double) w;
        long n = (long) Sys.round(zclamp(pct, 0, 100) / 100 * fw);
        for (int i = 0; i < w; i++) {
            double pos = ((double) i + 1) / fw;
            if (i < n) {
                s.put(x + i, y, 0x25A0, Term.ink(o.grad.at(o.reverse ? 1 - pos + 1 / fw : pos)));
            } else s.put(x + i, y, 0x25A0, Term.ink(o.empty));
        }
    }

    /** Round a positive maximum up to 1, 2 or 5 x 10^k. */
    public static double niceTop(double max) {
        if (!(max > 0)) return 1;
        double e = Math.floor(Math.log10(max));
        double p = Math.pow(10, e);
        for (double m : new double[] {1, 2, 5, 10}) if (m * p >= max * (1 - 1e-12)) return m * p;
        return 10 * p;
    }

    /** A slice of samples as a graph source (NaN = missing). */
    public static final class Slice implements Src {
        final float[] v;
        final int len;

        public Slice(float[] v) { this(v, v.length); }

        public Slice(float[] v, int len) {
            this.v = v;
            this.len = len;
        }

        public float at(int n, int i) {
            if (n > len) {
                if (i < n - len) return Float.NaN;
                return at(len, i - (n - len));
            }
            return v[len - n + i];
        }

        public float max(int n) {
            float m = 0;
            int k = Math.min(n, len);
            for (int i = len - k; i < len; i++) if (!Float.isNaN(v[i])) m = Math.max(m, v[i]);
            return m;
        }
    }
}
