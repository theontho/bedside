// Port of graph.zig: braille graphs and gradient meters for the TUI. A
// braille cell holds 2x4 dots, so a graph of w x h cells shows 2w samples at
// 4h levels.
using System;
using Ink = Vitals.Term.Ink;
using Screen = Vitals.Term.Screen;
using Style = Vitals.Term.Style;

namespace Vitals;

public static class Graph
{
    public enum Dir { Up, Down }
    public enum ColorBy { Height, Value }

    /// A graph source (Zig: `anytype` with `at(n, i) ?f32`): the i-th of the
    /// last n samples, i = 0 oldest; null when missing.
    public interface ISrc
    {
        float? At(int n, int i);
    }

    // Zig float @min/@max/clamp: a NaN operand yields the other one.
    internal static double FMin(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Min(a, b);
    internal static double FMax(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Max(a, b);
    /// std.math.clamp(v, lo, hi) = @max(lo, @min(v, hi)).
    internal static double FClamp(double v, double lo, double hi) => FMax(lo, FMin(v, hi));

    /// A three-stop colour gradient (start -> mid -> end), as in btop themes.
    public struct Grad : IEquatable<Grad>
    {
        public Ink S;
        public Ink M;
        public Ink E;

        public Grad(Ink s, Ink m, Ink e) { S = s; M = m; E = e; }

        /// Colour at frac (0..1), quantized to 1/200 steps.
        public readonly Ink At(double fracIn)
        {
            double f = Z.Round(FClamp(fracIn, 0, 1) * 200) / 200;
            Ink a = f < 0.5 ? S : M;
            Ink b = f < 0.5 ? M : E;
            double k = f < 0.5 ? f * 2 : (f - 0.5) * 2;
            return Ink.Rgb(Mix(a.R8(), b.R8(), k), Mix(a.G8(), b.G8(), k), Mix(a.B8(), b.B8(), k));
        }
        static byte Mix(byte a, byte b, double k)
        {
            double v = a + ((double)b - a) * k;
            return (byte)Z.Round(FClamp(v, 0, 255));
        }

        public readonly bool Equals(Grad o) => S == o.S && M == o.M && E == o.E;
        public override readonly bool Equals(object? o) => o is Grad g && Equals(g);
        public override readonly int GetHashCode() => HashCode.Combine(S, M, E);
    }

    /// btop's default cpu gradient: green -> yellow -> red.
    public static readonly Grad DefaultGrad = new(Ink.Rgb(0x77, 0xca, 0x9b), Ink.Rgb(0xcb, 0xc0, 0x6c), Ink.Rgb(0xdc, 0x4c, 0x4c));

    public static Ink Gradient(double frac) => DefaultGrad.At(frac);

    /// Background of graph areas (opt-in): a dim grey.
    public static readonly Ink Bg = Ink.Rgb(0x24, 0x26, 0x2b);
    /// Unfilled meter cells (btop's default meter_bg).
    public static readonly Ink MeterBg = Ink.Rgb(0x40, 0x40, 0x40);

    static readonly byte[] upLeft = { 6, 2, 1, 0 }; // dot bits from the bottom up
    static readonly byte[] upRight = { 7, 5, 4, 3 };

    /// Braille cell with the bottom `l` dots of the left column and `r` of the
    /// right one filled (up), or the top ones (down). l, r in 0..4.
    public static int Cell(int l, int r, Dir dir)
    {
        int bits = 0;
        for (int k = 0; k < Math.Min(l, 4); k++) bits |= 1 << (dir == Dir.Up ? upLeft[k] : upLeft[3 - k]);
        for (int k = 0; k < Math.Min(r, 4); k++) bits |= 1 << (dir == Dir.Up ? upRight[k] : upRight[3 - k]);
        return 0x2800 + bits;
    }

    /// Dots (0 .. 4h) for value v on a scale of `top`; any positive value shows.
    public static int Level(float? v, double top, int h)
    {
        if (v is not float x) return 0;
        if (!(top > 0) || !(x > 0)) return 0;
        double dots = h * 4;
        int lv = (int)Z.Round(FClamp(x / top, 0, 1) * dots);
        return Math.Max(lv, 1);
    }

    public struct Opts
    {
        public double Top = 100;
        public Dir Dir = Dir.Up;
        /// Height: each row takes the gradient at its height; Value: each
        /// column takes it at its value (mini graphs).
        public ColorBy Color = ColorBy.Height;
        public Grad Grad = DefaultGrad;
        /// Fill empty cells with the dim background.
        public bool Background = false;
        /// Draw empty columns of a one-row graph as a dim baseline.
        public Ink? Baseline = null;
        public Opts() { }
    }

    /// Draw the last 2w samples of `src` (i = 0 oldest) into the w x h cells at (x, y).
    public static void Draw(Screen s, int x, int y, int w, int h, ISrc src, Opts o)
    {
        if (w == 0 || h == 0) return;
        int n = 2 * w;
        for (int cx = 0; cx < w; cx++)
        {
            float? vl = src.At(n, 2 * cx);
            float? vr = src.At(n, 2 * cx + 1);
            int ll = Level(vl, o.Top, h);
            int lr = Level(vr, o.Top, h);
            double vmax = FMax(vl is float a ? a : 0, vr is float b2 ? b2 : 0);
            for (int r = 0; r < h; r++)
            {
                // dots below (up) or above (down) this row
                int bas = o.Dir == Dir.Up ? (h - 1 - r) * 4 : r * 4;
                int fl = Math.Min(4, Math.Max(ll - bas, 0));
                int fr = Math.Min(4, Math.Max(lr - bas, 0));
                var st = new Style { Bg = o.Background ? Bg : default };
                if (fl == 0 && fr == 0)
                {
                    bool baseRow = o.Dir == Dir.Up ? r == h - 1 : r == 0;
                    if (o.Baseline is Ink bl && baseRow)
                    {
                        s.Put(x + cx, y + r, Cell(1, 1, o.Dir), new Style { Fg = bl });
                        continue;
                    }
                    s.Put(x + cx, y + r, ' ', st);
                    continue;
                }
                double frac = o.Color == ColorBy.Height
                    ? (double)(o.Dir == Dir.Up ? h - r : r + 1) / h
                    : (o.Top > 0 ? vmax / o.Top : 0);
                st.Fg = o.Grad.At(frac);
                s.Put(x + cx, y + r, Cell(fl, fr, o.Dir), st);
            }
        }
    }

    public struct MeterOpts
    {
        public Grad Grad = DefaultGrad;
        public Ink Empty = MeterBg;
        /// Colour along the length end -> start (battery: full is the good end).
        public bool Reverse = false;
        public MeterOpts() { }
    }

    /// A one-row gradient meter of w cells for pct (0..100).
    public static void Meter(Screen s, int x, int y, int w, double? pct, MeterOpts o)
    {
        if (pct is not double v)
        {
            s.Repeat(x, y, 0x25A0, w, new Style { Fg = o.Empty });
            return;
        }
        double fw = w;
        int n = (int)Z.Round(FClamp(v, 0, 100) / 100 * fw);
        for (int i = 0; i < w; i++)
        {
            double pos = ((double)i + 1) / fw;
            if (i < n)
                s.Put(x + i, y, 0x25A0, new Style { Fg = o.Grad.At(o.Reverse ? 1 - pos + 1 / fw : pos) });
            else
                s.Put(x + i, y, 0x25A0, new Style { Fg = o.Empty });
        }
    }

    /// Round a positive maximum up to 1, 2 or 5 x 10^k.
    public static double NiceTop(double max)
    {
        if (!(max > 0)) return 1;
        double e = Math.Floor(Math.Log10(max));
        double p = Pow(10, e);
        foreach (double m in new double[] { 1, 2, 5, 10 })
            if (m * p >= max * (1 - 1e-12)) return m * p;
        return 10 * p;
    }

    /// std.math.pow(f64, x, y) for x > 0 and integral y (exponentiation by
    /// squaring on the significand, as Zig does), so large and negative
    /// powers round the same way.
    internal static double Pow(double x, double y)
    {
        if (y == 0) return 1;
        if (double.IsInfinity(y) || double.IsNaN(y) || Math.Abs(y) >= 9.2e18) return Math.Pow(x, y);
        double yi = Math.Truncate(Math.Abs(y));
        if (yi != Math.Abs(y)) return Math.Pow(x, y);
        double a1 = 1.0;
        long ae = 0;
        int xe;
        double x1 = Frexp(x, out xe);
        long i = (long)yi;
        long xel = xe;
        while (i != 0)
        {
            if ((i & 1) == 1)
            {
                a1 *= x1;
                ae += xel;
            }
            x1 *= x1;
            xel <<= 1;
            if (x1 < 0.5)
            {
                x1 += x1;
                xel -= 1;
            }
            i >>= 1;
            if (Math.Abs(xel) > 1 << 20) return Math.Pow(x, y);
        }
        if (y < 0)
        {
            a1 = 1.0 / a1;
            ae = -ae;
        }
        return Math.ScaleB(a1, (int)Math.Clamp(ae, -100000, 100000));
    }

    static double Frexp(double v, out int e)
    {
        if (v == 0 || double.IsNaN(v) || double.IsInfinity(v)) { e = 0; return v; }
        long bits = BitConverter.DoubleToInt64Bits(v);
        int exp = (int)((bits >> 52) & 0x7FF);
        if (exp == 0)
        {
            // subnormal: normalize
            v *= 18014398509481984.0; // 2^54
            bits = BitConverter.DoubleToInt64Bits(v);
            exp = (int)((bits >> 52) & 0x7FF) - 54;
        }
        e = exp - 1022;
        bits = (bits & unchecked((long)0x800FFFFFFFFFFFFFUL)) | (1022L << 52);
        return BitConverter.Int64BitsToDouble(bits);
    }

    /// A slice of samples as a graph source (NaN = missing).
    public sealed class Slice : ISrc
    {
        public float[] V;
        public Slice(float[] v) { V = v; }
        public float? At(int n, int i)
        {
            int len = V.Length;
            if (n > len)
            {
                if (i < n - len) return null;
                return At(len, i - (n - len));
            }
            float x = V[len - n + i];
            return float.IsNaN(x) ? null : x;
        }
    }
}
