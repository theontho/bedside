// Port of btop.zig: the btop-style view of the TUI (`b` toggles it,
// `--style btop`, config `style = "btop"`): rounded boxes with titles in the
// border, a large braille CPU graph beside per-core rows, memory parts with
// their own graphs, disks with I/O sparklines and used bars, and a mirrored
// network graph.
//
// Layout depends on the terminal size only (never on content), so boxes do
// not move between frames.
//
// Zig formats into fixed buffers (`fmt(&buf, ...)` is "" when the text does
// not fit); every such buffer's size is kept here as the `cap` of Fmt, so
// hostile values cut the same way.
using System;
using System.Collections.Generic;
using Ink = Vitals.Term.Ink;
using Screen = Vitals.Term.Screen;
using Style = Vitals.Term.Style;
using App = Vitals.Tui.App;

namespace Vitals;

public static class Btop
{
    // ------------------------------------------------------------ helpers

    static string U(string s) => B.U(s);
    /// `a -| b` on usize.
    static int SS(int a, int b) => a > b ? a - b : 0;
    static int Ulen(string s) => Tui.Ulen(s);
    static double FMax(double a, double b) => Graph.FMax(a, b);
    static double FMin(double a, double b) => Graph.FMin(a, b);

    /// Zig `fmt(&buf, ...)` (bufPrint catch ""): `s` if it fits `cap` bytes.
    public static string Fmt(int cap, string s) => s.Length <= cap ? s : "";

    /// tui.human into a `cap`-byte buffer (bufPrint catch "?").
    static string Human(int cap, double n, string suffix)
    {
        return Tui.Human(n, suffix, cap);
    }
    /// tui.wattsStr into a `cap`-byte buffer (catch "?").
    static string WattsStr(int cap, double w)
    {
        return Tui.WattsStr(w, cap);
    }

    // ------------------------------------------------------------ layout

    /// A screen rectangle (a value type, as in Zig).
    public struct Rect
    {
        public int X;
        public int Y;
        public int W;
        public int H;
        public Rect(int x, int y, int w, int h) { X = x; Y = y; W = w; H = h; }
        public readonly Rect Inner()
        {
            if (W < 2 || H < 2) return new Rect(X, Y, 0, 0);
            return new Rect(X + 1, Y + 1, W - 2, H - 2);
        }
    }

    /// wide/medium: cpu on top, boxes below. narrow: stacked. strip: short
    /// and wide, the boxes side by side in one row. ticker: under 6 rows.
    public enum Kind { Wide, Medium, Narrow, Strip, Ticker }

    public struct Plan
    {
        public Kind Kind;
        public Rect Cpu;
        public Rect Mem;
        public Rect Disks;
        public Rect Net;
        /// h = 0 when absent
        public Rect Gpu;
        public Rect Power;
        /// process and sensors boxes (h = 0 when absent or toggled off)
        public Rect Procs;
        public Rect Sensors;
        public int FooterY;
    }

    /// Which boxes exist. `Flip` is the `o` key.
    public struct Opts
    {
        public bool HasGpu;
        public bool HasPower;
        public bool Procs;
        public bool Sensors;
        public bool Flip;
    }

    /// Smallest terminal the btop view draws on; smaller ones use classic.
    public static bool Fits(int w, int h) => w >= 16 && h >= 2;

    public static Plan Plan_(int w, int h, bool hasGpu, bool hasPower) =>
        PlanWith(w, h, new Opts { HasGpu = hasGpu, HasPower = hasPower });

    /// The kind of layout a size gets (the `o` key's meaning depends on it).
    public static Kind KindOf(int w, int h)
    {
        if (h < 6) return Kind.Ticker;
        if (h < 24 && w >= 48) return Kind.Strip;
        if (w >= 150) return Kind.Wide;
        if (w >= 100) return Kind.Medium;
        if (h < 12) return Kind.Strip;
        return Kind.Narrow;
    }

    public static Plan PlanWith(int w, int h, Opts o)
    {
        bool hasGpu = o.HasGpu;
        bool hasPower = o.HasPower;
        bool panels = (o.Procs || o.Sensors) && !hasGpu;
        if (h < 6) return new Plan { Kind = Kind.Ticker, FooterY = h };
        // short panes give the footer row to the boxes
        int avail = h >= 12 ? h - 1 : h;
        if (h < 24 && w >= 48) return StripPlan(w, avail, hasPower, panels && !o.Flip ? o : new Opts());
        if (w >= 150 && panels && !o.Flip) return WidePanels(w, avail, o);
        bool bottom = hasGpu || hasPower;
        if (w >= 100)
        {
            bool wide = w >= 150;
            int ch = bottom ? Math.Max(10, avail * (wide ? 34 : 32) / 100) : Math.Clamp(avail * 45 / 100, 10, avail - 10);
            int rest = avail - ch;
            int mh = bottom ? rest * 52 / 100 : rest;
            int bh = rest - mh;
            var p = new Plan { Kind = wide ? Kind.Wide : Kind.Medium, Cpu = new Rect(0, 0, w, ch), FooterY = avail };
            if (wide)
            {
                int mw = w * 27 / 100;
                int dw = w * 30 / 100;
                p.Mem = new Rect(0, ch, mw, mh);
                p.Disks = new Rect(mw, ch, dw, mh);
                p.Net = new Rect(mw + dw, ch, w - mw - dw, mh);
            }
            else
            {
                int lw = w * 45 / 100;
                int dh = mh / 2;
                p.Mem = new Rect(0, ch, lw, mh - dh);
                p.Disks = new Rect(0, ch + mh - dh, lw, dh);
                p.Net = new Rect(lw, ch, w - lw, mh);
            }
            int by = ch + mh;
            if (hasGpu && hasPower)
            {
                int gw = w * 55 / 100;
                p.Gpu = new Rect(0, by, gw, bh);
                p.Power = new Rect(gw, by, w - gw, bh);
            }
            else if (hasGpu) p.Gpu = new Rect(0, by, w, bh);
            else if (hasPower) p.Power = new Rect(0, by, w, bh);
            // medium with `o`: processes in the net area, sensors in the disks one
            if (!wide && panels && o.Flip)
            {
                if (o.Procs)
                {
                    p.Procs = p.Net;
                    p.Net = default;
                    if (o.Sensors)
                    {
                        p.Sensors = p.Disks;
                        p.Disks = default;
                    }
                }
                else
                {
                    p.Sensors = p.Net;
                    p.Net = default;
                }
            }
            return p;
        }
        if (h < 12) return StripPlan(w, avail, hasPower, panels && !o.Flip ? o : new Opts());
        // narrow: stacked; boxes join in priority order while their minimum
        // heights fit, then the rest is shared by weight
        int[] order = { 0, 1, 3, 4, 5, 2, 6, 7 }; // cpu mem net gpu power disks procs sensors
        int[] mins = { 8, 4, 4, 5, 5, 5, 6, 5 }; // cpu mem disks net gpu power procs sensors
        int[] weights = { 30, 14, 12, 14, 15, 15, 24, 14 };
        bool onP = panels && !o.Flip;
        bool[] present = { true, true, true, true, hasGpu, hasPower, onP && o.Procs, onP && o.Sensors };
        var on = new bool[8];
        int used = 0;
        foreach (int i in order)
        {
            if (!present[i] || used + mins[i] > avail) continue;
            on[i] = true;
            used += mins[i];
        }
        int wsum = 0;
        for (int i = 0; i < 8; i++) if (on[i]) wsum += weights[i];
        var hs = new int[8];
        int left = avail - used;
        for (int i = 0; i < 8; i++)
        {
            if (!on[i]) continue;
            hs[i] = mins[i] + (avail - used) * weights[i] / wsum;
            left -= hs[i] - mins[i];
        }
        hs[0] += left; // rounding goes to the CPU box
        var rects = new Rect[8];
        int y = 0;
        for (int i = 0; i < 8; i++)
        {
            rects[i] = new Rect(0, y, on[i] ? w : 0, hs[i]);
            y += hs[i];
        }
        return new Plan { Kind = Kind.Narrow, Cpu = rects[0], Mem = rects[1], Disks = rects[2], Net = rects[3], Gpu = rects[4], Power = rects[5], Procs = rects[6], Sensors = rects[7], FooterY = avail };
    }

    /// Wide with the process and sensors boxes.
    static Plan WidePanels(int w, int avail, Opts o)
    {
        int ch = Math.Max(10, avail * 34 / 100);
        int rest = avail - ch;
        int pw = o.Procs ? w * 36 / 100 : 0;
        int lw = w - pw;
        bool row2 = o.HasPower || o.Sensors;
        int mh = row2 ? rest * 48 / 100 : rest;
        int bh = rest - mh;
        var p = new Plan { Kind = Kind.Wide, Cpu = new Rect(0, 0, w, ch), FooterY = avail };
        int mw = lw * 32 / 100;
        int dw = lw * 32 / 100;
        p.Mem = new Rect(0, ch, mw, mh);
        p.Disks = new Rect(mw, ch, dw, mh);
        p.Net = new Rect(mw + dw, ch, lw - mw - dw, mh);
        int by = ch + mh;
        if (o.HasPower && o.Sensors)
        {
            int ww = lw * 38 / 100;
            p.Power = new Rect(0, by, ww, bh);
            p.Sensors = new Rect(ww, by, lw - ww, bh);
        }
        else if (o.HasPower) p.Power = new Rect(0, by, lw, bh);
        else if (o.Sensors) p.Sensors = new Rect(0, by, lw, bh);
        if (o.Procs) p.Procs = new Rect(lw, ch, pw, rest);
        return p;
    }

    /// One row of boxes, full height: cpu, mem, disks, net, power from the left.
    static Plan StripPlan(int w, int avail, bool hasPower, Opts o)
    {
        int[] mins = { 30, 22, 22, 22, 24, 44, 28 }; // cpu mem disks net power procs sensors
        int[] weights = { 60, 16, 12, 14, 14, 40, 18 };
        int[] order = { 0, 1, 3, 4, 2, 5, 6 };
        bool[] present = { true, true, true, true, hasPower, o.Procs, o.Sensors };
        var on = new bool[7];
        int used = 0;
        foreach (int i in order)
        {
            if (!present[i] || (i != 0 && used + mins[i] > w)) continue;
            on[i] = true;
            used += Math.Min(mins[i], w);
        }
        int wsum = 0;
        for (int i = 0; i < 7; i++) if (on[i]) wsum += weights[i];
        int spare = SS(w, used);
        var ws = new int[7];
        int left = spare;
        for (int i = 0; i < 7; i++)
        {
            if (!on[i]) continue;
            int extra = spare * weights[i] / wsum;
            ws[i] = Math.Min(mins[i], w) + extra;
            left -= extra;
        }
        ws[0] += left;
        var rects = new Rect[7];
        int x = 0;
        for (int i = 0; i < 7; i++)
        {
            rects[i] = new Rect(x, 0, ws[i], on[i] ? avail : 0);
            x += ws[i];
        }
        return new Plan { Kind = Kind.Strip, Cpu = rects[0], Mem = rects[1], Disks = rects[2], Net = rects[3], Power = rects[4], Procs = rects[5], Sensors = rects[6], FooterY = avail };
    }

    /// Under 6 rows: no boxes, one line each for CPU, GPUs, RAM and net/power.
    static void DrawTicker(App app)
    {
        Screen s = app.Scr;
        var g = new Reg(s, new Rect(0, 0, s.W, s.H));
        int y = 0;
        var dv = app.Derive(app.Dir);
        // line 0: host (cache age) and the totals the other lines may not reach
        {
            string cl = app.CachedLabel();
            int x = g.Text(0, 0, app.HostName(), TitleSt());
            if (cl.Length > 0) x += g.Text(x, 0, cl, Gtext());
            var pw = app.Power(app.Dir);
            string right = Fmt(64, (pw.Total is double t ? Fmt(48, U("↯") + WattsStr(16, t) + " ") : "")
                + U("▼") + (dv.Rx is double rv ? Mbps(rv, 24) : "-")
                + " " + U("▲") + (dv.Tx is double tv ? Mbps(tv, 24) : "-"));
            if (x + 2 + Ulen(right) <= s.W) g.TextR(s.W, 0, right, Plain);
            y = 1;
        }
        if (y < s.H)
        {
            CpuLine(app, g.Sub(0, y, s.W, 1));
            y += 1;
        }
        var gr = GpuRows(app);
        if (y < s.H && dv.Ram != null)
        {
            var d = app.Dir;
            double tot = d.Get("mem.total") ?? 0;
            string right = Fmt(40, Mib(tot * dv.Ram.Value / 100, 16) + "/" + Mib(tot, 16));
            MeterLine(g.Sub(0, y, s.W, 1), "RAM", dv.Ram, Src.None, 100, right);
            y += 1;
        }
        foreach (var r in gr)
        {
            if (y >= s.H) break;
            GpuLine(app, g.Sub(0, y, s.W, 1), r);
            y += 1;
        }
        if (y < s.H && app.StatusLen > 0) g.Text(0, y, StatusText(app), WarnSt());
        PaintTheme(s);
    }

    /// The status line message (Zig: status_msg[0..status_len]).
    static string StatusText(App app) => app.Status;

    // ------------------------------------------------------------ colours

    /// The theme in use.
    public static ref readonly Btheme.Theme T() => ref Btheme.Cur;
    public static Style St(Ink k) => new Style { Fg = k };
    /// Text styles. Default fg/bg are painted with main_fg/main_bg after the
    /// frame is drawn, so `Plain` is the theme's main text colour.
    public static readonly Style Plain = default;
    public static readonly Style Bold = new Style { Bold = true };
    public static Style TitleSt() => new Style { Fg = T().Title, Bold = true };
    public static Style HiSt() => new Style { Fg = T().HiFg, Bold = true };
    public static Style Gtext() => St(T().GraphText);
    public static Style DivSt() => St(T().DivLine);
    public static Style Inactive() => St(T().InactiveFg);
    public static Style WarnSt() => St(T().Available.E);
    /// Number coloured by value on the cpu gradient.
    public static Style PctStyle(double? p)
    {
        if (p is not double v) return Inactive();
        return St(T().Cpu.At(v / 100));
    }
    public static Style TempStyle(double t) => St(T().Temp.At(t / 100));
    static Ink GpuBoxInk() => T().ProcBox;
    static Ink PwrBoxInk()
    {
        Ink a = T().MemBox, b = T().ProcBox;
        return Ink.Rgb((byte)((a.R8() + b.R8()) / 2), (byte)((a.G8() + b.G8()) / 2), (byte)((a.B8() + b.B8()) / 2));
    }

    /// Fill default colours with the theme's.
    static void PaintTheme(Screen s)
    {
        Ink fg = T().MainFg;
        Ink bgk = T().MainBg;
        bool paintBg = Btheme.Opts_.Background;
        var back = s.Back;
        for (int i = 0; i < back.Length; i++)
        {
            ref var c = ref back[i];
            if (c.St.Fg.Kind_ == Ink.Kind.Default) c.St.Fg = fg;
            if (paintBg && c.St.Bg.Kind_ == Ink.Kind.Default) c.St.Bg = bgk;
        }
    }

    // ------------------------------------------------------------ region writer

    /// Writes clipped to a rectangle; a write that starts outside it counts in
    /// Screen.Clipped. A small value type, as in Zig.
    public readonly struct Reg
    {
        public readonly Screen S;
        public readonly Rect R;
        public Reg(Screen s, Rect r) { S = s; R = r; }

        public void Put(int x, int y, int ch, Style sty)
        {
            if (x >= R.W || y >= R.H)
            {
                S.Clipped++;
                return;
            }
            S.Put(R.X + x, R.Y + y, ch, sty);
        }
        /// Text at (x, y), cut at the region's right edge; returns cells used.
        public int Text(int x, int y, string str, Style sty)
        {
            if (str.Length == 0) return 0;
            if (x >= R.W || y >= R.H)
            {
                S.Clipped++;
                return 0;
            }
            return S.Text(R.X + x, R.Y + y, str, sty, R.W - x);
        }
        /// Right-aligned text ending at column `end` (exclusive).
        public void TextR(int end, int y, string str, Style sty)
        {
            int n = Tui.Ulen(str);
            if (n > end) return;
            Text(end - n, y, str, sty);
        }
        public Reg Sub(int x, int y, int w, int h)
        {
            int cx = Math.Min(x, R.W);
            int cy = Math.Min(y, R.H);
            return new Reg(S, new Rect(R.X + cx, R.Y + cy, Math.Min(w, R.W - cx), Math.Min(h, R.H - cy)));
        }
        public void GraphAt(int x, int y, int w, int h, Graph.ISrc src, Graph.Opts o)
        {
            if (w == 0 || h == 0) return;
            if (x + w > R.W || y + h > R.H)
            {
                S.Clipped++;
                return;
            }
            Graph.Draw(S, R.X + x, R.Y + y, w, h, src, o);
        }
        public void MeterAt(int x, int y, int w, double? pct) => MeterG(x, y, w, pct, T().Cpu);
        public void MeterG(int x, int y, int w, double? pct, Graph.Grad grad)
        {
            if (w == 0) return;
            if (x + w > R.W || y >= R.H)
            {
                S.Clipped++;
                return;
            }
            Graph.Meter(S, R.X + x, R.Y + y, w, pct, new Graph.MeterOpts { Grad = grad, Empty = T().MeterBg });
        }
    }

    /// Skinny terminals (under 40 columns): boxes keep only their top rule.
    public static bool Bare = false;
    public const int BareBelow = 40;

    /// Box frame in `col` (rounded corners unless btop.conf says otherwise).
    public static void Frame(Screen s, Rect r, Ink col)
    {
        var g = new Reg(s, r);
        if (r.W < 2 || r.H < 2) return;
        if (Bare)
        {
            for (int x = 0; x < r.W; x++) g.Put(x, 0, 0x2500, St(col));
            return;
        }
        Style b = St(col);
        bool rd = Btheme.Opts_.Rounded;
        g.Put(0, 0, rd ? 0x256D : 0x250C, b);
        g.Put(r.W - 1, 0, rd ? 0x256E : 0x2510, b);
        g.Put(0, r.H - 1, rd ? 0x2570 : 0x2514, b);
        g.Put(r.W - 1, r.H - 1, rd ? 0x256F : 0x2518, b);
        for (int x = 1; x < r.W - 1; x++)
        {
            g.Put(x, 0, 0x2500, b);
            g.Put(x, r.H - 1, 0x2500, b);
        }
        for (int y = 1; y < r.H - 1; y++)
        {
            g.Put(0, y, 0x2502, b);
            g.Put(r.W - 1, y, 0x2502, b);
        }
    }

    /// btop's box: frame plus "─┐cpu┌─"; returns the inner region.
    public static Reg Box(Screen s, Rect r, Ink col, string num, string title)
    {
        var g = new Reg(s, r);
        if (r.W < 4 || r.H < 2) return g.Sub(0, 0, 0, 0);
        Frame(s, r, col);
        Tag(s, r, 2, 0, col, new[] { new Seg(num, HiSt()), new Seg(title, TitleSt()) }, false);
        if (Bare) return g.Sub(0, 1, r.W, r.H - 1);
        return g.Sub(1, 1, r.W - 2, r.H - 2);
    }

    /// A piece of a border tag: text and its style.
    public struct Seg
    {
        public string T;
        public Style St;
        public Seg(string t, Style st) { T = t; St = st; }
    }

    public static int TagWidth(params Seg[] segs)
    {
        int n = 2;
        foreach (var sg in segs) n += Tui.Ulen(sg.T);
        return n;
    }

    /// "┐text┌" set into the top border (or "┘text└" into the bottom one) of r
    /// at column x; skipped when it does not fit. Returns its width (0 if not).
    public static int Tag(Screen s, Rect r, int x, int y, Ink col, Seg[] segs, bool bottom)
    {
        int w = TagWidth(segs);
        if (x < 1 || x + w + 1 > r.W || w == 2) return 0;
        var g = new Reg(s, r);
        g.Put(x, y, bottom ? 0x2518 : 0x2510, St(col));
        int cx = x + 1;
        foreach (var sg in segs) cx += g.Text(cx, y, sg.T, sg.St);
        g.Put(cx, y, bottom ? 0x2514 : 0x250C, St(col));
        return w;
    }

    /// A tag right-aligned to end before column `end`.
    public static int TagR(Screen s, Rect r, int end, int y, Ink col, Seg[] segs, bool bottom)
    {
        int w = TagWidth(segs);
        if (end < w + 1) return 0;
        return Tag(s, r, end - w, y, col, segs, bottom);
    }

    static Seg[] Segs(string t, Style st) => new[] { new Seg(t, st) };

    /// Text set into a border row of `r` at column x (skipped if it won't fit).
    public static void BorderText(Screen s, Rect r, int x, int y, string str, Style sty)
    {
        int n = Tui.Ulen(str);
        if (x < 1 || x + n + 1 > r.W) return;
        var g = new Reg(s, r);
        g.Text(x, y, str, sty);
    }

    // ------------------------------------------------------------ sources

    /// A graph source: the live ring, or zoom buckets resampled to the graph
    /// width so every graph spans the whole zoom window.
    public sealed class Src : Graph.ISrc
    {
        public enum Kind { Hist, Zoom, None }
        public readonly Kind K;
        readonly Tui.Hist? hist;
        readonly float[]? zoom;
        readonly int zlen;

        Src(Kind k, Tui.Hist? h, float[]? z, int zl) { K = k; hist = h; zoom = z; zlen = zl; }
        public static readonly Src None = new(Kind.None, null, null, 0);
        public static Src OfHist(Tui.Hist h) => new(Kind.Hist, h, null, 0);
        /// zoom buckets z[0..len]
        public static Src OfZoom(float[] z, int len) => new(Kind.Zoom, null, z, len);
        public static Src OfZoom(float[] z) => new(Kind.Zoom, null, z, z.Length);

        public float? At(int n, int i)
        {
            switch (K)
            {
                case Kind.Hist: return hist!.At(n, i);
                case Kind.Zoom:
                    {
                        if (zlen == 0 || n == 0) return null;
                        long lo = (long)i * zlen / n;
                        long hi = Math.Max(lo + 1, (long)(i + 1) * zlen / n);
                        float? m = null;
                        for (long j = lo; j < Math.Min(hi, zlen); j++)
                        {
                            float x = zoom![j];
                            if (float.IsNaN(x)) continue;
                            m = m is float y ? MathF.Max(x, y) : x;
                        }
                        return m;
                    }
                default: return null;
            }
        }
        public double Max(int n)
        {
            double m = 0;
            for (int i = 0; i < n; i++)
                if (At(n, i) is float x) m = FMax(m, x);
            return m;
        }
    }

    /// Max over several sources (a filesystem on several disks).
    public sealed class MaxSrc : Graph.ISrc
    {
        public Src[] Srcs = new Src[8];
        public int N;
        public float? At(int n, int i)
        {
            float? o = null;
            for (int k = 0; k < N; k++)
                if (Srcs[k].At(n, i) is float x) o = o is float y ? MathF.Max(x, y) : x;
            return o;
        }
    }

    static Src Pick(App app, Tui.Hist h, float[] z) => app.Zoomed() ? Src.OfZoom(z, app.Z.N) : Src.OfHist(h);

    static Src Track(App app, string name)
    {
        if (app.Tracks.Find(name) is not uint i) return Src.None;
        if (app.Zoomed()) return Src.OfZoom(app.Tracks.Z[(int)i]);
        return Src.OfHist(app.Tracks.Hist[(int)i]);
    }

    // ------------------------------------------------------------ formatting

    /// Byte rate with binary units: "1.21 MiB/s".
    public static string RateStr(double bps, int cap = int.MaxValue)
    {
        string[] units = { "B/s", "KiB/s", "MiB/s", "GiB/s" };
        double v = bps;
        int i = 0;
        while (v >= 1024 && i < units.Length - 1)
        {
            v /= 1024;
            i++;
        }
        if (i == 0) return Fmt(cap, Z.D(v, 0) + " " + units[0]);
        if (v < 10) return Fmt(cap, Z.D(v, 2) + " " + units[i]);
        if (v < 100) return Fmt(cap, Z.D(v, 1) + " " + units[i]);
        return Fmt(cap, Z.D(v, 0) + " " + units[i]);
    }

    /// Graph scale for a byte rate: 1, 2 or 5 x 10^k of the unit it is shown in.
    public static double NiceRate(double max)
    {
        double unit = 1024;
        while (max >= unit * 512 && unit < (double)(1L << 40)) unit *= 1024;
        return Graph.NiceTop(FMax(max, 1024) / unit) * unit;
    }

    public static string Mbps(double bps, int cap = int.MaxValue)
    {
        double m = bps * 8 / 1e6;
        if (m < 10) return Fmt(cap, Z.D(m, 2) + " Mbps");
        if (m < 1000) return Fmt(cap, Z.D(m, 1) + " Mbps");
        return Fmt(cap, Z.D(m / 1000, 2) + " Gbps");
    }

    public static string Mib(double v, int cap = 16) => Human(cap, v * 1048576, "");

    public static string UptimeStr(long secs, int cap = int.MaxValue)
    {
        if (secs < 0) return "";
        long d = Z.DivFloor(secs, 86400);
        long h = Z.DivFloor(Z.Mod(secs, 86400), 3600);
        long m = Z.DivFloor(Z.Mod(secs, 3600), 60);
        if (d > 0) return Fmt(cap, "up " + Z.D(d) + "d " + Z.D0(h, 2) + ":" + Z.D0(m, 2));
        return Fmt(cap, "up " + Z.D0(h, 2) + ":" + Z.D0(m, 2));
    }

    // ------------------------------------------------------------ frame

    public static void Draw(App app)
    {
        Screen s = app.Scr;
        // a page taller than the window only where DrawPaged says so
        app.Vmax = 0;
        app.Vpage = 0;
        if (app.LoadingMsg() is string lm)
        {
            DrawLoading(app, lm);
            return;
        }
        var pw = app.Power(app.Dir);
        // presence from the series directory, not from this sample's values
        bool hasPower = false;
        foreach (string name in app.Dir.Names)
            if (B.StartsWith(name, "p.") || (name.Length > 3 && B.IsDigit(name[1]) && B.EndsWith(name, ".pw"))) hasPower = true;
        var o = app.BoxOpts(hasPower);
        var p = PlanWith(s.W, s.H, o);
        app.Pv.WantProcs = false;
        app.Pv.WantSensors = false;
        Bare = s.W < BareBelow && p.Kind == Kind.Narrow;
        if (p.Kind == Kind.Ticker)
        {
            DrawTicker(app);
            return;
        }
        if (p.Kind == Kind.Narrow && TallPlan(s.W, p.FooterY, o) is Plan tp && DrawPaged(app, tp, p.FooterY, pw)) return;
        app.Vscroll = 0;
        DrawBoxes(app, p, pw);
        app.Footer(p.FooterY, s.W);
        PaintTheme(s);
    }

    static void DrawBoxes(App app, Plan p, Tui.Power pw)
    {
        CpuBox(app, p.Cpu, p.Kind == Kind.Narrow || (p.Kind == Kind.Strip && p.Cpu.W < 90));
        if (p.Mem.H > 0) MemBox(app, p.Mem);
        if (p.Disks.H > 0) DiskBox(app, p.Disks);
        if (p.Net.H > 0) NetBox(app, p.Net);
        if (p.Power.H > 0) PowerBox(app, p.Power, pw);
        if (p.Procs.H > 0) Panels.ProcBox(app, p.Procs);
        if (p.Sensors.H > 0) Panels.SensorsBox(app, p.Sensors);
    }

    /// Heights a stacked box needs to be readable (cpu mem disks net gpu power
    /// procs sensors).
    static readonly int[] tallH = { 14, 8, 7, 8, 9, 9, 14, 9 };

    /// The narrow plan as a page taller than `avail` rows, or null when the
    /// boxes fit.
    public static Plan? TallPlan(int w, int avail, Opts o)
    {
        bool panels = (o.Procs || o.Sensors) && !o.HasGpu && !o.Flip;
        bool[] present = { true, true, true, true, o.HasGpu, o.HasPower, panels && o.Procs, panels && o.Sensors };
        int total = 0;
        for (int i = 0; i < 8; i++) total += present[i] ? tallH[i] : 0;
        if (total <= avail) return null;
        var rects = new Rect[8];
        int y = 0;
        for (int i = 0; i < 8; i++)
        {
            int hh = present[i] ? tallH[i] : 0;
            rects[i] = new Rect(0, y, present[i] ? w : 0, hh);
            y += hh;
        }
        return new Plan { Kind = Kind.Narrow, Cpu = rects[0], Mem = rects[1], Disks = rects[2], Net = rects[3], Gpu = rects[4], Power = rects[5], Procs = rects[6], Sensors = rects[7], FooterY = total };
    }

    /// Draw the tall page off screen, then show its rows from app.Vscroll.
    static bool DrawPaged(App app, Plan tp, int avail, Tui.Power pw)
    {
        int w = app.Scr.W;
        int total = tp.FooterY;
        app.Vscr.ResizeGrid(w, total);
        app.Vmax = total - avail;
        app.Vpage = avail;
        app.Vscroll = Math.Min(app.Vscroll, app.Vmax);
        app.Vscr.Clear();
        app.Vscr.Clipped = 0;
        (app.Scr, app.Vscr) = (app.Vscr, app.Scr);
        app.Hits.Dy = app.Vscroll;
        app.Hits.ClipH = avail;
        DrawBoxes(app, tp, pw);
        PaintTheme(app.Scr);
        (app.Scr, app.Vscr) = (app.Vscr, app.Scr);
        app.Hits.Dy = 0;
        app.Hits.ClipH = int.MaxValue;
        Screen s = app.Scr;
        s.Clipped += app.Vscr.Clipped;
        Array.Copy(app.Vscr.Back, app.Vscroll * w, s.Back, 0, avail * w);
        app.Footer(avail, w);
        PaintTheme(s);
        return true;
    }

    /// Box frames with the message in each body until the host's data arrives.
    static void DrawLoading(App app, string msg)
    {
        Screen s = app.Scr;
        var p = Plan_(s.W, s.H, false, false);
        Bare = s.W < BareBelow && p.Kind == Kind.Narrow;
        if (p.Kind == Kind.Ticker)
        {
            s.Text(0, 0, app.HostName(), TitleSt(), s.W);
            if (s.H > 1) s.Text(0, 1, msg, Plain, s.W);
            PaintTheme(s);
            return;
        }
        var boxes = new (Rect r, Ink col, string num, string t)[]
        {
            (p.Cpu, T().CpuBox, "", "cpu"),
            (p.Mem, T().MemBox, "", "mem"),
            (p.Disks, T().MemBox, "", "disks"),
            (p.Net, T().NetBox, "", "net"),
        };
        foreach (var b in boxes)
        {
            if (b.r.H == 0) continue;
            var inn = Box(s, b.r, b.col, b.num, b.t);
            if (inn.R.W == 0 || inn.R.H == 0) continue;
            string m = Tui.Ucut(msg, inn.R.W);
            inn.Text(SS(inn.R.W, Ulen(m)) / 2, inn.R.H / 2, m, Plain);
        }
        string host = app.HostName();
        Tag(s, p.Cpu, 8, 0, T().CpuBox, Segs(host, TitleSt()), false);
        app.Footer(p.FooterY, s.W);
        PaintTheme(s);
    }

    // ------------------------------------------------------------ meter line

    /// "LBL ■■■■■■ 31% ⣀⣤⣶ right": meter, % and an optional history.
    static void MeterLine(Reg g, string label, double? pct, Src hist, double top, string right)
    {
        int w = g.R.W;
        g.Text(0, 0, label, Bold);
        int lw = Ulen(label) + 1;
        int rw = Ulen(right);
        int room = SS(w, lw + 5 + 1 + rw);
        int spark = hist.K != Src.Kind.None && room >= 20 ? room / 3 : 0;
        int mw = SS(room, spark > 0 ? spark + 1 : 0);
        if (mw > 0) g.MeterG(lw, 0, mw, pct, T().Used);
        g.TextR(lw + mw + 5, 0, pct is double p ? Fmt(8, Z.D(p, 0) + "%") : "n/a", PctStyle(pct));
        if (spark > 0) g.GraphAt(lw + mw + 6, 0, spark, 1, hist, new Graph.Opts { Top = top, Color = Graph.ColorBy.Value, Grad = T().Used, Baseline = T().InactiveFg });
        g.TextR(w, 0, right, Plain);
    }

    // ------------------------------------------------------------ power

    /// Total watts and its source, battery, a braille history, the per-part
    /// bars, the cost line (or the zoom window's kWh and cost) and any note.
    static void PowerBox(App app, Rect r, Tui.Power pw)
    {
        Screen s = app.Scr;
        var inn = Box(s, r, PwrBoxInk(), "", "power");
        if (inn.R.W < 12 || inn.R.H < 1) return;
        var d = app.Dir;
        int x = inn.Text(0, 0, U("↯ "), WarnSt());
        if (pw.Total is double tot)
        {
            x += inn.Text(x, 0, WattsStr(16, tot), Bold);
            x += inn.Text(x, 0, Fmt(96, U(" total · ") + pw.Label), Plain);
        }
        else x += inn.Text(x, 0, "total n/a", Plain);
        if (d.Get("batt") is double bt)
        {
            string e = Fmt(32, "batt " + Z.D(bt, 0) + "%" + ((d.Get("ac") ?? 0) > 0 ? " AC" : ""));
            if (x + 2 + Ulen(e) <= inn.R.W) inn.TextR(inn.R.W, 0, e, Plain);
        }
        // bottom-up: note, cost, parts; the graph takes what is left
        double? price = app.Info.Num("price_per_kwh");
        bool hasCost = price != null && (app.Zoomed() || pw.Total != null);
        bool hasNote = pw.Note.Length > 0;
        int tail = (hasCost ? 1 : 0) + (hasNote ? 1 : 0);
        int partsRows = Math.Min(pw.N, SS(inn.R.H, 1 + tail));
        int gh = SS(inn.R.H, 1 + partsRows + tail);
        int y = 1;
        if (gh > 0)
        {
            var src = Pick(app, app.HWatts, app.Z.Watts);
            double limits = 0;
            for (int i = 0; i < pw.N; i++) limits += pw.Parts[i].Limit ?? 0;
            double top = Graph.NiceTop(FMax(FMax(src.Max(2 * inn.R.W), limits), 1));
            inn.GraphAt(0, y, inn.R.W, gh, src, new Graph.Opts { Top = top, Grad = T().Cpu });
            if (inn.R.W > 10) inn.Text(0, y, WattsStr(16, top), Plain);
            y += gh;
        }
        double rf = pw.Total ?? 1;
        int lw = 4;
        for (int i = 0; i < pw.N; i++)
        {
            var pt = pw.Parts[i];
            rf = FMax(rf, pt.W ?? 0);
            lw = Math.Max(lw, pt.Label.Length);
        }
        for (int i = 0; i < partsRows; i++)
        {
            var pt = pw.Parts[i];
            var g = inn.Sub(0, y, inn.R.W, 1);
            y += 1;
            g.Text(0, 0, pt.Label, Bold);
            if (pt.W is not double w)
            {
                g.TextR(g.R.W, 0, "n/a", Plain);
                continue;
            }
            string share = pt.Limit is double l
                ? Fmt(40, WattsStr(16, w) + " of " + Z.D(l, 0) + "W")
                : pw.Total != null
                    ? Fmt(40, WattsStr(16, w) + " " + B.PadL(Z.D(100 * w / rf, 0), 3) + "%")
                    : WattsStr(16, w);
            int rw = Ulen(share);
            if (g.R.W > lw + 1 + rw + 2) g.MeterAt(lw + 1, 0, g.R.W - lw - 1 - rw - 1, 100 * w / (pt.Limit ?? rf));
            g.TextR(g.R.W, 0, share, Plain);
        }
        if (hasCost && y < inn.R.H)
        {
            string cur = app.Info.Get("currency") ?? "$";
            double pr = price!.Value;
            string line;
            if (app.Zoomed())
            {
                line = Fmt(128, Tui.ModeName[(int)app.Mode] + " window: " + Z.D(app.Z.Kwh, 2) + " kWh = " + cur + Z.D(app.Z.Kwh * pr, 2) + " (" + cur + Z.D(pr, 2) + "/kWh)");
            }
            else
            {
                double t = pw.Total!.Value;
                bool wallKnown = pw.Label == "whole Mac";
                double bas = app.Info.Num("baseline_watts") ?? 30;
                double eff = app.Info.Num("psu_efficiency") ?? 0.9;
                double? plug = d.Get("p.wall");
                double wall = plug is double pl ? pl : wallKnown ? t : (t + bas) / eff;
                line = Fmt(128, cur + Z.D(wall / 1000 * pr, 3) + U("/h · ") + cur + Z.D(wall * 24 / 1000 * pr, 2) + "/day at "
                    + (plug != null || wallKnown ? "" : U("≈")) + Z.D(wall, 0) + "W" + (plug != null ? " wall" : wallKnown ? "" : " wall est."));
            }
            inn.Text(0, y, line, Plain);
            y += 1;
        }
        if (hasNote && y < inn.R.H) inn.Text(0, y, pw.Note, Plain);
    }

    /// "E 36% P 27% · max c2 57% · 3 of 12 ≥90%" (the classic CPU detail line).
    static string CoreSummary(App app, int nc)
    {
        if (nc == 0) return "";
        var d = app.Dir;
        int top = 0;
        double topv = -1;
        int hot = 0;
        for (int i = 0; i < nc; i++)
        {
            double v = d.Get("c." + Z.D(i)) ?? 0;
            if (v > topv)
            {
                topv = v;
                top = i;
            }
            if (v >= 90) hot += 1;
        }
        string ep = d.Get("cpu.e") is double e ? (d.Get("cpu.p") is double pp ? Fmt(40, "E " + Z.D(e, 0) + "% P " + Z.D(pp, 0) + U("% · ")) : "") : "";
        string hots = hot > 0 ? Fmt(32, U(" · ") + Z.D(hot) + " of " + Z.D(nc) + U(" ≥90%")) : "";
        return Fmt(128, ep + "max c" + Z.D(top) + " " + Z.D(topv, 0) + "%" + hots);
    }

    static int CountCores(App app)
    {
        int n = 0;
        while (n < 512)
        {
            if (!app.Dir.Map.ContainsKey("c." + Z.D(n))) break;
            n++;
        }
        return n;
    }

    static double? CpuWatts(App app)
    {
        var d = app.Dir;
        return d.Get("p.pkg") ?? d.Get("p.apu.cpu") ?? (d.Get("p.sys") != null || d.Get("p.gpu") != null ? d.Get("p.cpu") : null);
    }

    sealed class GpuRow
    {
        public string Label = "";
        public string Pfx = "";
        public double? Util, Used, Total, Temp, Watts;
        public int Gi;
        public Tui.GpuKind Kind = Tui.GpuKind.Nvidia;
        public string Prefix() => Pfx;
    }

    /// The GPU prefix (Zig: prefix[0..plen]).
    static string GpuPrefix(Tui.GpuDesc g) => g.Prefix ?? "";

    static List<GpuRow> GpuRows(App app)
    {
        var gd = new Tui.GpuDesc[Tui.MaxGpus];
        int ng = app.Gpus(gd);
        var d = app.Dir;
        var o = new List<GpuRow>();
        for (int gi = 0; gi < ng; gi++)
        {
            if (o.Count == Tui.MaxGpus) break;
            var g = gd[gi];
            string pre = GpuPrefix(g);
            var row = new GpuRow { Label = ng > 1 ? Fmt(8, "GPU" + Z.D(gi)) : "GPU", Gi = gi };
            row.Util = d.Get(Fmt(32, pre + ".u"));
            switch (g.Kind)
            {
                case Tui.GpuKind.Nvidia:
                    row.Used = d.Get(Fmt(32, pre + ".mem"));
                    row.Total = d.Get(Fmt(32, pre + ".memt"));
                    row.Temp = d.Get(Fmt(32, pre + ".t"));
                    row.Watts = d.Get(Fmt(32, pre + ".pw"));
                    break;
                case Tui.GpuKind.Amd:
                    row.Used = d.Get(Fmt(32, pre + ".vram"));
                    row.Total = d.Get(Fmt(32, pre + ".vramt"));
                    row.Temp = d.Get("t.agpu") ?? d.Get(Fmt(32, pre + ".t"));
                    row.Watts = d.Get("p.apu.gfx") ?? d.Get(Fmt(32, pre + ".pw"));
                    break;
                case Tui.GpuKind.Apple:
                    row.Used = d.Get(Fmt(32, pre + ".mem"));
                    row.Total = d.Get(Fmt(32, pre + ".memt"));
                    row.Temp = d.Get(Fmt(32, pre + ".t"));
                    row.Watts = d.Get("p.gpu");
                    break;
            }
            row.Kind = g.Kind;
            row.Pfx = pre.Length <= 8 ? pre : pre.Substring(0, 8);
            o.Add(row);
        }
        return o;
    }

    static void CpuBox(App app, Rect r, bool narrow)
    {
        Screen s = app.Scr;
        var d = app.Dir;
        Ink col = T().CpuBox;
        var inn = Box(s, r, col, "", "cpu");
        if (inn.R.W == 0 || inn.R.H == 0) return;
        // top border: host (and cache age), clock, then from the right the
        // interval/zoom control, battery and total power
        {
            const int hx = 9;
            string cl = app.CachedLabel();
            string host = app.HostName();
            int hostW = TagWidth(new Seg(host, Plain), new Seg(cl, Plain));
            // the right-hand tags may squeeze the host name down to 6 columns
            int x = hx + Math.Min(hostW, 6);
            string zl = app.Zoomed() ? Fmt(24, "zoom " + Tui.ModeName[(int)app.Mode]) : Fmt(24, Z.D(app.IntervalS) + "s");
            int end = r.W - 1;
            end = SS(end, TagR(s, r, end, 0, col, Segs(zl, TitleSt()), false));
            if (Btheme.Opts_.Battery && d.Get("batt") is double b)
            {
                bool charging = (d.Get("ac") ?? 0) > 0;
                string sym = b >= 99.5 && charging ? U("■") : charging ? U("▲") : U("▼");
                string bt = Fmt(24, "BAT" + sym + " " + Z.D(b, 0) + "% ");
                const int mw = 10;
                // (Zig slices bt[0 .. bt.len - 1], a panic when the text did
                // not fit its buffer: no battery tag then)
                if (bt.Length > 0)
                {
                    string btShort = bt.Substring(0, bt.Length - 1);
                    int full = TagWidth(new Seg(bt, Plain)) + mw;
                    int shortW = TagWidth(new Seg(btShort, Plain));
                    if (end > x + full + 1)
                    {
                        int bx = end - full;
                        Tag(s, r, bx, 0, col, Segs(bt, TitleSt()), false);
                        // the meter sits inside the tag, before its closing corner
                        var g = new Reg(s, r);
                        int mx = bx + 1 + Ulen(bt);
                        g.Put(mx + mw, 0, 0x250C, St(col));
                        Graph.Meter(s, r.X + mx, r.Y, mw, b, new Graph.MeterOpts { Grad = T().Cpu, Empty = T().MeterBg, Reverse = true });
                        end = bx;
                    }
                    else if (end > x + shortW + 1)
                    {
                        end = SS(end, TagR(s, r, end, 0, col, Segs(btShort, TitleSt()), false));
                    }
                    else
                    {
                        // skinny: "■100%"
                        string tiny = Fmt(16, sym + Z.D(b, 0) + "%");
                        if (end > x + Ulen(tiny) + 3) end = SS(end, TagR(s, r, end, 0, col, Segs(tiny, TitleSt()), false));
                    }
                }
            }
            if (app.Power(app.Dir).Total is double pwt)
            {
                string t = Fmt(24, U("↯") + WattsStr(16, pwt));
                // power does not squeeze the host name (only the battery may)
                if (end > hx + hostW + Ulen(t) + 3) end = SS(end, TagR(s, r, end, 0, col, Segs(t, WarnSt()), false));
            }
            // host, truncated to the room the right-hand tags left
            {
                int room = SS(end, hx + 1);
                x = hx;
                if (hostW <= room)
                    x += Tag(s, r, hx, 0, col, new[] { new Seg(host, TitleSt()), new Seg(cl, Gtext()) }, false);
                else if (room >= 5)
                    x += Tag(s, r, hx, 0, col, Segs(Tui.Ucut(host, room - 2), TitleSt()), false);
            }
            var tm = Sys.LocalTm(app.LastT > 0 ? app.LastT : Sys.Now());
            string clock = Fmt(16, Z.D0(tm.hour, 2) + ":" + Z.D0(tm.min, 2) + ":" + Z.D0(tm.sec, 2));
            int cw = Ulen(clock) + 2;
            int cx = SS(r.W, cw) / 2;
            if (cx > x + 1 && cx + cw + 1 < end) Tag(s, r, cx, 0, col, Segs(clock, TitleSt()), false);
        }
        if (app.Zoomed())
        {
            string zl = Fmt(80, Sys.FmtLocal(app.Z.Start).Substring(5) + U(" → ") + Sys.FmtLocal(app.Z.End).Substring(5) + " (" + app.Z.Tier + ")");
            if (!Bare) Tag(s, r, 2, r.H - 1, col, Segs(zl, WarnSt()), true);
        }
        int nc = CountCores(app);
        var gr = GpuRows(app);
        int ng = gr.Count;
        bool hasLoad = d.Map.ContainsKey("load1");

        if (narrow)
        {
            // graph on top, then the CPU line, compact per-core numbers, GPUs, load
            int w = inn.R.W;
            int numRows = CoreNumberRows(app, nc, w);
            int nd = 0;
            foreach (var g in gr) if (HasDetail(app, g)) nd += 1;
            int ndet = nd > 0 && inn.R.H >= 1 + numRows + ng + nd + (hasLoad ? 1 : 0) + 4 ? 1 : 0;
            int lines = 1 + numRows + ng + ndet * nd + (hasLoad ? 1 : 0);
            bool summaryOn = nc > 0 && inn.R.H >= lines + 4;
            if (summaryOn) lines += 1;
            int gh = inn.R.H > lines + 1 ? inn.R.H - lines : 1;
            CpuGraph(app, inn.Sub(0, 0, w, gh), ng);
            int y = gh;
            if (y < inn.R.H)
            {
                CpuLine(app, inn.Sub(0, y, w, 1));
                y += 1;
            }
            if (y < inn.R.H) y += CoreNumbers(app, inn.Sub(0, y, w, inn.R.H - y), nc);
            if (summaryOn && y < inn.R.H)
            {
                inn.Text(0, y, CoreSummary(app, nc), Gtext());
                y += 1;
            }
            foreach (var g in gr)
            {
                if (y >= inn.R.H) break;
                GpuLine(app, inn.Sub(0, y, w, 1), g);
                y += 1;
                if (ndet == 1 && y < inn.R.H && GpuDetail(app, inn.Sub(0, y, w, 1), g)) y += 1;
            }
            if (hasLoad && y < inn.R.H) LoadLine(app, inn.Sub(0, y, w, 1), false);
            return;
        }

        // inner info box on the right, sized to its content and centred
        int lw = Math.Max(3, Ulen(Fmt(8, "C" + Z.D(SS(nc, 1)))));
        // the GPU detail line is optional: only when the cores still fit in two
        // columns with it
        int baseRows = 1 + ng + (hasLoad ? 1 : 0);
        int ndetRows = 0;
        foreach (var g in gr) if (HasDetail(app, g)) ndetRows += 1;
        int det = ndetRows > 0 && inn.R.H >= 2 + baseRows + ndetRows + (nc + 1) / 2 ? 1 : 0;
        int fixedRows = baseRows + det * ndetRows;
        int availRows = SS(inn.R.H, 2 + fixedRows);
        int cols = nc >= 4 ? 2 : 1;
        while (availRows > 0 && cols * availRows < nc) cols += 1;
        int coreRows = nc == 0 ? 0 : Math.Min(availRows, (nc + cols - 1) / cols);
        // per-core temperatures only where the host reports them
        bool tempOn = Btheme.Opts_.Coretemp && d.Map.ContainsKey("t.c.0");
        int maxPanel = inn.R.W * 48 / 100;
        int tempW = tempOn ? 1 + 5 + 6 : 0;
        int gw = tempOn ? 10 : 16;
        int ew;
        int panelW;
        while (true)
        {
            ew = lw + 1 + gw + 5 + tempW;
            panelW = cols * ew + (cols - 1) + 2;
            if (panelW <= maxPanel || gw == 0) break;
            gw -= 1;
        }
        panelW = Math.Min(maxPanel, Math.Max(panelW, 44));
        ew = (panelW - 2 - (cols - 1)) / cols;
        gw = SS(ew, lw + 1 + 5 + tempW);
        int panelH = Math.Min(inn.R.H, 2 + coreRows + fixedRows);
        int graphW = inn.R.W - panelW;
        CpuGraph(app, inn.Sub(0, 0, graphW, inn.R.H), ng);
        var pr = new Rect(inn.R.X + graphW, inn.R.Y + (inn.R.H - panelH) / 2, panelW, panelH);
        Frame(s, pr, T().DivLine);
        var pin = new Reg(s, pr).Sub(1, 1, SS(pr.W, 2), SS(pr.H, 2));
        {
            string model = app.CpuModel();
            string freq = !Btheme.Opts_.CpuFreq ? ""
                : d.Get("cpu.mhz") is double m ? (m >= 1000 ? Fmt(24, Z.D(m / 1000, 1) + " GHz") : Fmt(24, Z.D(m, 0) + " MHz"))
                : "";
            int fw = freq.Length > 0 ? Ulen(freq) + 3 : 0;
            Tag(s, pr, 2, 0, T().DivLine, Segs(Tui.Ucut(model, SS(pr.W, fw + 6)), TitleSt()), false);
            if (freq.Length > 0) TagR(s, pr, pr.W - 1, 0, T().DivLine, Segs(freq, TitleSt()), false);
            string sum = CoreSummary(app, nc);
            if (sum.Length > 0 && pr.H > 2) Tag(s, pr, 2, pr.H - 1, T().DivLine, Segs(sum, Gtext()), true);
        }
        if (pin.R.W == 0 || pin.R.H == 0) return;
        int yy = 0;
        CpuLine(app, pin.Sub(0, yy, pin.R.W, 1));
        yy += 1;
        if (coreRows > 0)
        {
            for (int i = 0; i < nc; i++)
            {
                int c = i / coreRows;
                int row = i % coreRows;
                if (c >= cols || yy + row >= pin.R.H) continue;
                int x0 = c * (ew + 1);
                if (c > 0) pin.Put(x0 - 1, yy + row, 0x2502, DivSt());
                CoreEntry(app, pin.Sub(x0, yy + row, ew, 1), i, lw, gw, tempOn);
            }
            yy += coreRows;
        }
        if (hasLoad && yy < pin.R.H)
        {
            LoadLine(app, pin.Sub(0, yy, pin.R.W, 1), true);
            yy += 1;
        }
        foreach (var g in gr)
        {
            if (yy >= pin.R.H) break;
            GpuLine(app, pin.Sub(0, yy, pin.R.W, 1), g);
            yy += 1;
            if (det == 1 && yy < pin.R.H && GpuDetail(app, pin.Sub(0, yy, pin.R.W, 1), g)) yy += 1;
        }
    }

    /// The GPU details as one dim line under the GPU row. False when there is nothing.
    static bool HasDetail(App app, GpuRow row)
    {
        var m = app.Dir.Map;
        string pre = row.Prefix();
        switch (row.Kind)
        {
            case Tui.GpuKind.Nvidia: return m.ContainsKey(Fmt(32, pre + ".sm")) || m.ContainsKey(Fmt(32, pre + ".pl"));
            case Tui.GpuKind.Amd: return m.ContainsKey(Fmt(32, pre + ".gttt")) || m.ContainsKey(Fmt(32, pre + ".pl"));
            default: return m.ContainsKey(Fmt(32, pre + ".pl"));
        }
    }

    static bool GpuDetail(App app, Reg g, GpuRow row)
    {
        var d = app.Dir;
        string pre = row.Prefix();
        var parts = new List<string>(4);
        bool warn = false;
        if (row.Kind == Tui.GpuKind.Nvidia && d.Get(Fmt(32, pre + ".sm")) is double clk)
        {
            uint thr = d.Get(Fmt(32, pre + ".thr")) is double v ? (uint)Sys.ClampUsize(v, uint.MaxValue) : 0;
            string why = (thr & 0x20) != 0 || (thr & 0x40) != 0 ? U(" · thermal throttle") : (thr & 0x4) != 0 ? U(" · power cap") : "";
            if (why.Length > 0) warn = true;
            parts.Add(Fmt(48, Z.D(clk, 0) + " MHz" + why));
        }
        if (row.Watts is double w && d.Get(Fmt(32, pre + ".pl")) is double l && l > 0)
            parts.Add(Fmt(40, WattsStr(16, w) + " of " + Z.D(l, 0) + "W (" + Z.D(100 * w / l, 0) + "%)"));
        if (row.Kind == Tui.GpuKind.Amd && d.Get(Fmt(32, pre + ".gtt")) is double u && d.Get(Fmt(32, pre + ".gttt")) is double t && t > 0)
            parts.Add(Fmt(40, "shared " + Mib(u) + "/" + Mib(t)));
        if (parts.Count == 0) return false;
        int x = 4;
        for (int i = 0; i < parts.Count; i++)
        {
            string t2 = parts[i];
            int sep = i > 0 ? 3 : 0;
            if (x + sep + Ulen(t2) > g.R.W) break;
            if (i > 0) x += g.Text(x, 0, U(" · "), Gtext());
            x += g.Text(x, 0, t2, warn && i == 0 ? WarnSt() : Gtext());
        }
        return true;
    }

    /// btop's CPU graph: total CPU upward; the lower half shows the GPU total
    /// downward on GPU hosts, or the CPU again inverted, or nothing with
    /// cpu_single_graph.
    static void CpuGraph(App app, Reg g, int ng)
    {
        int w = g.R.W;
        int h = g.R.H;
        if (w == 0 || h == 0) return;
        try
        {
            CpuGraphBody(app, g, ng, w, h);
        }
        finally
        {
            // (Zig: defer) the uptime in the bottom-left corner
            if (Btheme.Opts_.Uptime && app.Info.Num("boot") is double boot)
            {
                long now = app.LastT > 0 ? app.LastT : Sys.Now();
                string u = Fmt(40, " " + UptimeStr(Z.SatSub(now, Sys.SatI64(boot)), 32));
                if (h >= 3 && w > Ulen(u) + 2) g.Text(0, h - 1, u, Gtext());
            }
        }
    }

    static void CpuGraphBody(App app, Reg g, int ng, int w, int h)
    {
        var cpuSrc = Pick(app, app.HCpu, app.Z.Cpu);
        var grad = T().Cpu;
        if (Btheme.Opts_.SingleGraph || h < 4)
        {
            g.GraphAt(0, 0, w, h, cpuSrc, new Graph.Opts { Grad = grad });
            return;
        }
        // GPU totals below whenever the host has any GPU; the CPU is mirrored
        // only on hosts without a GPU
        var gd = new Tui.GpuDesc[Tui.MaxGpus];
        var ms = new MaxSrc();
        int ngd = Math.Min(ng, app.Gpus(gd));
        for (int gi = 0; gi < ngd; gi++)
        {
            if (ms.N == ms.Srcs.Length) continue;
            ms.Srcs[ms.N] = Pick(app, app.HGpu[gi], app.Z.Gpu[gi]);
            ms.N += 1;
        }
        var lowerDir = Btheme.Opts_.InvertLower ? Graph.Dir.Down : Graph.Dir.Up;
        if (ms.N > 0)
        {
            int up2 = (h - 1) / 2;
            int dn = h - 1 - up2;
            g.GraphAt(0, 0, w, up2, cpuSrc, new Graph.Opts { Grad = grad });
            // separator: "────total─▲▼─gpu-totals────"
            for (int x = 0; x < w; x++) g.Put(x, up2, 0x2500, DivSt());
            string lbl = U("total ▲▼ gpu-totals");
            int lx = SS(w, Ulen(lbl)) / 2;
            if (w > Ulen(lbl) + 2) g.Text(lx, up2, lbl, Gtext());
            g.GraphAt(0, up2 + 1, w, dn, ms, new Graph.Opts { Grad = grad, Dir = lowerDir });
            return;
        }
        int up = (h + 1) / 2;
        g.GraphAt(0, 0, w, up, cpuSrc, new Graph.Opts { Grad = grad });
        g.GraphAt(0, up, w, h - up, cpuSrc, new Graph.Opts { Grad = grad, Dir = lowerDir });
    }

    /// "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W".
    static void CpuLine(App app, Reg g)
    {
        var d = app.Dir;
        int w = g.R.W;
        double? cpu = d.Get("cpu");
        double? temp = d.Get("t.cpu");
        string ttxt = temp is double t ? Fmt(16, Z.D(t, 0) + U("°C")) : "";
        string watts = CpuWatts(app) is double xw ? WattsStr(16, xw) : "";
        int right = 5; // " 100%"
        if (ttxt.Length > 0) right += 1 + Ulen(ttxt);
        if (watts.Length > 0) right += 1 + Ulen(watts);
        int spark = temp != null && w >= 4 + right + 16 ? 5 : 0;
        int mw = SS(w, 4 + right + (spark > 0 ? spark + 1 : 0));
        g.Text(0, 0, "CPU", Bold);
        if (mw > 0) g.MeterAt(4, 0, mw, cpu);
        int x = 4 + mw;
        g.TextR(x + 5, 0, cpu is double v ? Fmt(8, Z.D(v, 0) + "%") : "", PctStyle(cpu));
        x += 5;
        if (spark > 0)
        {
            g.GraphAt(x + 1, 0, spark, 1, Track(app, "t.cpu"), new Graph.Opts { Grad = T().Temp, Color = Graph.ColorBy.Value, Baseline = T().InactiveFg });
            x += spark + 1;
        }
        if (ttxt.Length > 0)
        {
            x += 1;
            x += g.Text(x, 0, ttxt, TempStyle(temp!.Value));
        }
        if (watts.Length > 0 && x + 1 + Ulen(watts) <= w) g.Text(x + 1, 0, watts, Plain);
    }

    /// "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C"
    static void CoreEntry(App app, Reg g, int i, int lw, int gw, bool tempOn)
    {
        g.Text(0, 0, Fmt(8, "C" + Z.D(i)), Bold);
        int x = lw + 1;
        string name = "c." + Z.D(i);
        if (gw > 0)
        {
            g.GraphAt(x, 0, gw, 1, Track(app, name), new Graph.Opts { Grad = T().Cpu, Color = Graph.ColorBy.Value, Baseline = T().InactiveFg });
            x += gw;
        }
        double? v = app.Dir.Get(name);
        g.TextR(x + 5, 0, v is double p ? Fmt(8, Z.D(p, 0) + "%") : "", PctStyle(v));
        x += 5;
        if (tempOn)
        {
            string tname = "t.c." + Z.D(i);
            if (x + 6 <= g.R.W) g.GraphAt(x + 1, 0, 5, 1, Track(app, tname), new Graph.Opts { Grad = T().Temp, Color = Graph.ColorBy.Value, Baseline = T().InactiveFg });
            x += 6;
            if (app.Dir.Get(tname) is double t)
                g.TextR(Math.Min(g.R.W, x + 6), 0, Fmt(16, Z.D(t, 0) + U("°C")), TempStyle(t));
        }
    }

    /// Per-core percentages as compact numbers, wrapping: rows needed.
    static int CoreNumberRows(App app, int nc, int w)
    {
        int rows = 1;
        int x = 0;
        int? brk = app.Info.Num("cores.e") is double e ? (int)Sys.ClampUsize(e, nc) : null;
        for (int i = 0; i < nc; i++)
        {
            double v = app.Dir.Get("c." + Z.D(i)) ?? 0;
            int len = v >= 99.5 ? 3 : v >= 9.5 ? 2 : 1;
            int need = (x > 0 ? 1 : 0) + (brk != null && brk.Value == i && i > 0 ? 2 : 0) + len;
            if (x > 0 && x + need > w)
            {
                rows += 1;
                x = 0;
            }
            x += need;
        }
        return nc == 0 ? 0 : rows;
    }

    static int CoreNumbers(App app, Reg g, int nc)
    {
        if (nc == 0) return 0;
        int x = 0;
        int y = 0;
        int? brk = app.Info.Num("cores.e") is double e ? (int)Sys.ClampUsize(e, nc) : null;
        for (int i = 0; i < nc; i++)
        {
            double? v = app.Dir.Get("c." + Z.D(i));
            string t = Fmt(8, Z.D(Graph.FClamp(v ?? 0, 0, 100), 0));
            bool sep = brk != null && brk.Value == i && i > 0;
            int need = (x > 0 ? 1 : 0) + (sep ? 2 : 0) + t.Length;
            if (x > 0 && x + need > g.R.W)
            {
                y += 1;
                x = 0;
            }
            if (y >= g.R.H) return y;
            if (x > 0) x += 1;
            if (sep)
            {
                g.Put(x, y, 0x2502, Plain);
                x += 2;
            }
            x += g.Text(x, y, t, PctStyle(v));
        }
        return y + 1;
    }

    /// "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W"; fields go from the right
    /// when narrow.
    static void GpuLine(App app, Reg g, GpuRow row)
    {
        int w = g.R.W;
        string mem = row.Used is double u ? (row.Total is double t ? Fmt(32, Mib(u) + "/" + Mib(t)) : "") : "";
        string temp = row.Temp is double tt ? Fmt(16, Z.D(tt, 0) + U("°C")) : "";
        string watts = row.Watts is double xw ? WattsStr(16, xw) : "";
        int lw = Math.Max(4, Ulen(row.Label) + 1);
        // optional parts, dropped from the right: watts, temp, temp history,
        // memory, util history
        int[] lens = { 6, Ulen(mem), 6, Ulen(temp), Ulen(watts) };
        if (mem.Length == 0) lens[1] = 0;
        if (row.Temp == null) lens[2] = 0;
        int right = 5;
        foreach (int l in lens) if (l > 0) right += 1 + l;
        int k = lens.Length;
        while (k > 0 && lw + 8 + right > w)
        {
            k -= 1;
            if (lens[k] > 0) right -= 1 + lens[k];
            lens[k] = 0;
        }
        int mw = SS(w, lw + right);
        g.Text(0, 0, row.Label, Bold);
        if (mw > 0) g.MeterAt(lw, 0, mw, row.Util);
        int x = lw + mw;
        g.TextR(x + 5, 0, row.Util is double uu ? Fmt(8, Z.D(uu, 0) + "%") : "", PctStyle(row.Util));
        x += 5;
        if (lens[0] > 0)
        {
            g.GraphAt(x + 1, 0, 5, 1, Pick(app, app.HGpu[row.Gi], app.Z.Gpu[row.Gi]), new Graph.Opts { Grad = T().Cpu, Color = Graph.ColorBy.Value, Baseline = T().InactiveFg });
            x += 6;
        }
        if (lens[1] > 0)
        {
            x += 1;
            x += g.Text(x, 0, mem, Plain);
        }
        if (lens[2] > 0)
        {
            g.GraphAt(x + 1, 0, 5, 1, Track(app, Fmt(32, row.Prefix() + ".t")), new Graph.Opts { Grad = T().Temp, Color = Graph.ColorBy.Value, Baseline = T().InactiveFg });
            x += 6;
        }
        if (lens[3] > 0)
        {
            x += 1;
            x += g.Text(x, 0, temp, TempStyle(row.Temp!.Value));
        }
        if (lens[4] > 0)
        {
            x += 1;
            x += g.Text(x, 0, watts, Plain);
        }
    }

    /// "Load avg: 9.32 9.42 9.36", right-aligned in the info box.
    static void LoadLine(App app, Reg g, bool right)
    {
        var d = app.Dir;
        if (d.Get("load1") is not double l1) return;
        string t = d.Get("load5") is double l5
            ? Fmt(64, Z.D(l1, 2) + " " + Z.D(l5, 2) + " " + Z.D(d.Get("load15") ?? 0, 2))
            : Fmt(64, Z.D(l1, 2));
        double nc = app.Info.Num("cores") ?? 1;
        int x0 = right ? SS(g.R.W, 10 + Ulen(t)) : 0;
        int x = x0 + g.Text(x0, 0, "Load avg: ", Plain);
        g.Text(x, 0, t, PctStyle(100 * l1 / FMax(nc, 1)));
    }

    // ------------------------------------------------------------ memory

    /// vitals' four memory kinds in the theme's hues.
    static Ink[] MemInks()
    {
        ref readonly var t = ref T();
        Ink u = t.Used.E;
        Ink c = t.Cached.E;
        Ink comp = Ink.Rgb((byte)((u.R8() + c.R8()) / 2), (byte)((u.G8() + c.G8()) / 2), (byte)((u.B8() + c.B8()) / 2));
        return new[] { u, t.Available.E, comp, t.Cached.M };
    }
    static readonly string[] memNamesMac = { "app", "wired", "comp", "cache" };
    static readonly string[] memNamesLinux = { "used", "kernel", "zram", "cache" };
    static string[] MemNames(App app) => (app.Info.Get("os") ?? "") == "linux" ? memNamesLinux : memNamesMac;

    static void MemBox(App app, Rect r)
    {
        Screen s = app.Scr;
        var d = app.Dir;
        var inn = Box(s, r, T().MemBox, "", "mem");
        if (inn.R.W < 8 || inn.R.H == 0) return;
        if (d.Get("psi.mem") is double pm && pm >= 1)
        {
            if (!Bare) BorderText(s, r, 2, r.H - 1, Fmt(64, " memory pressure " + Z.D(pm, 0) + U("% stalled · io ") + Z.D(d.Get("psi.io") ?? 0, 0) + "% "), WarnSt());
        }
        if (d.Get("mem.total") is not double total)
        {
            inn.Text(0, 0, "no memory data", Plain);
            return;
        }
        if (app.MemSplit)
        {
            MemSplit(app, inn, total);
            return;
        }
        var memInks = MemInks();
        // segment values: app, wired, comp (mem.comp or zram), cache (capped)
        string? compName = d.Map.ContainsKey("mem.comp") ? "mem.comp" : d.Map.ContainsKey("zram.mem") ? "zram.mem" : null;
        var v = new double[] { d.Get("mem.app") ?? 0, d.Get("mem.wired") ?? 0, compName != null ? d.Get(compName) ?? 0 : 0, 0 };
        double free = d.Get("mem.free") ?? 0;
        double rest = FMax(0, total - v[0] - v[1] - v[2] - free);
        v[3] = FMin(d.Get("mem.cache") ?? rest, rest);
        double used = v[0] + v[1] + v[2];
        double pct = 100 * used / FMax(total, 1);
        // row 0: RAM ■■■■■■■■■■ 38% 23.5G/62.7G
        string b2 = Mib(total);
        string full = Fmt(40, Mib(used) + "/" + b2);
        // narrow boxes: used only, so the meter keeps at least 6 cells
        string right = inn.R.W >= 4 + 6 + 5 + Ulen(full) + 1 ? full : Mib(used);
        inn.Text(0, 0, "RAM", Bold);
        int bw = SS(inn.R.W, 4 + 5 + Ulen(right) + 1);
        if (bw > 0)
        {
            double acc = 0;
            int drawn = 0;
            for (int k = 0; k < 4; k++)
            {
                if (k == 2 && compName == null) continue;
                acc += v[k];
                int upto = (int)Z.Round(Graph.FClamp(acc / total, 0, 1) * bw);
                for (; drawn < upto; drawn++) inn.Put(4 + drawn, 0, 0x25A0, new Style { Fg = memInks[k] });
            }
            for (; drawn < bw; drawn++) inn.Put(4 + drawn, 0, 0x25A0, new Style { Fg = T().MeterBg });
        }
        inn.TextR(4 + bw + 5, 0, Fmt(8, Z.D(pct, 0) + "%"), PctStyle(pct));
        inn.TextR(inn.R.W, 0, right, Plain);
        if (inn.R.H < 2) return;
        // legend, wrapped onto a second row when the box is narrow
        int x = 0;
        int ly = 1;
        var names = MemNames(app);
        double? avail = d.Get("mem.avail");
        bool linux = names == memNamesLinux;
        for (int k = 0; k < 6; k++)
        {
            if (k == 2 && compName == null) continue;
            if (k == 5 && (!linux || avail == null)) continue;
            string t = k < 4 ? Fmt(32, names[k] + " " + Mib(v[k])) : k == 4 ? Fmt(32, "free " + Mib(free)) : Fmt(32, "avail " + Mib(avail!.Value));
            Style tst = k < 4 ? Plain : St(T().Free.M);
            int need = Ulen(t) + (k < 4 ? 1 : 0);
            if (x > 0 && x + need > inn.R.W)
            {
                if (ly + 1 >= SS(inn.R.H, 1)) break;
                ly += 1;
                x = 0;
            }
            if (k < 4) x += inn.Text(x, ly, U("■"), new Style { Fg = memInks[k] });
            x += inn.Text(x, ly, t, tst) + 1;
        }
        if (inn.R.H < ly + 2) return;
        // the rest: the same stack over time, as a braille area chart
        var srcs = new[] { Track(app, "mem.app"), Track(app, "mem.wired"), compName != null ? Track(app, compName) : Src.None, Track(app, "mem.cache") };
        StackedGraph(inn.Sub(0, ly + 1, inn.R.W, inn.R.H - ly - 1), srcs, memInks, total);
    }

    /// Braille stacked area chart: each sample stacks srcs[0..] from the
    /// bottom; a cell takes the colour of the segment covering most of its dots.
    public static void StackedGraph(Reg g, Src[] srcs, Ink[] inks, double top)
    {
        int w = g.R.W;
        int h = g.R.H;
        if (w == 0 || h == 0 || !(top > 0)) return;
        int n = 2 * w;
        int dots = h * 4;
        int ns = srcs.Length;
        var cum = new int[2, ns + 1];
        for (int cx = 0; cx < w; cx++)
        {
            for (int sub = 0; sub < 2; sub++)
            {
                double acc = 0;
                cum[sub, 0] = 0;
                for (int k = 0; k < ns; k++)
                {
                    acc += srcs[k].At(n, 2 * cx + sub) is float x ? x : 0;
                    cum[sub, k + 1] = (int)Z.Round(Graph.FClamp(acc / top, 0, 1) * dots);
                }
            }
            for (int row = 0; row < h; row++)
            {
                int bas = (h - 1 - row) * 4; // dots below this row
                int fl = Math.Min(4, SS(cum[0, ns], bas));
                int fr = Math.Min(4, SS(cum[1, ns], bas));
                var cs = new Style();
                if (fl == 0 && fr == 0)
                {
                    g.Put(cx, row, ' ', cs);
                    continue;
                }
                int best = 0;
                int bestN = 0;
                for (int k = 0; k < ns; k++)
                {
                    int cnt = 0;
                    for (int sub = 0; sub < 2; sub++)
                    {
                        int lo = Math.Max(cum[sub, k], bas);
                        int hi = Math.Min(cum[sub, k + 1], bas + 4);
                        cnt += SS(hi, lo);
                    }
                    if (cnt > bestN)
                    {
                        bestN = cnt;
                        best = k;
                    }
                }
                cs.Fg = inks[best];
                g.Put(cx, row, Graph.Cell(fl, fr, Graph.Dir.Up), cs);
            }
        }
    }

    /// btop's gradient for a memory kind (split view).
    static Graph.Grad MemGrad(string series)
    {
        if (B.EndsWith(series, ".avail")) return T().Available;
        if (B.EndsWith(series, ".cache")) return T().Cached;
        if (B.EndsWith(series, ".free")) return T().Free;
        return T().Used;
    }

    static readonly (string label, string series)[] memItemsMac =
    {
        ("App", "mem.app"), ("Wired", "mem.wired"), ("Compressed", "mem.comp"), ("Cached", "mem.cache"), ("Free", "mem.free"),
    };
    static readonly (string label, string series)[] memItemsLinux =
    {
        ("Used", "mem.app"), ("Kernel", "mem.wired"), ("Zram", "zram.mem"), ("Cached", "mem.cache"), ("Free", "mem.free"), ("Available", "mem.avail"),
    };

    /// mem_graphs = "split": one labelled history per kind.
    static void MemSplit(App app, Reg inn, double total)
    {
        var d = app.Dir;
        bool mac = (app.Info.Get("os") ?? "") == "macos";
        var items = mac ? memItemsMac : memItemsLinux;
        inn.Text(0, 0, "Total:", Bold);
        inn.TextR(inn.R.W, 0, Mib(total), Bold);
        int rows = inn.R.H - 1;
        int k = items.Length;
        int per = rows / k;
        for (int i = 0; i < items.Length; i++)
        {
            var it = items[i];
            double? v = d.Get(it.series);
            double? pct = v is double xv ? 100 * xv / FMax(total, 1) : null;
            string val = v is double x2 ? Mib(x2) : "-";
            string ptxt = pct is double p ? Fmt(8, Z.D(p, 0) + "%") : "";
            var src = Track(app, it.series);
            if (per >= 2)
            {
                // "Used:      42%      13.3G" then its history below
                int y = 1 + i * per;
                int x = inn.Text(0, y, Fmt(16, it.label + ":"), Plain);
                inn.TextR(Math.Max(x + 5, 16), y, ptxt, PctStyle(pct));
                inn.TextR(inn.R.W, y, val, Plain);
                inn.GraphAt(0, y + 1, inn.R.W, per - 1, src, new Graph.Opts { Top = total, Grad = MemGrad(it.series) });
            }
            else
            {
                int y = 1 + i;
                if (y >= inn.R.H) break;
                int lw = inn.R.W >= 30 ? 12 : 6;
                string lab = Fmt(16, Tui.Ucut(it.label, lw - 1) + ":");
                inn.Text(0, y, lab, Plain);
                inn.TextR(lw + 4, y, ptxt, PctStyle(pct));
                int vw = Ulen(val);
                int gx = lw + 5;
                if (inn.R.W > gx + vw + 2) inn.GraphAt(gx, y, inn.R.W - gx - vw - 1, 1, src, new Graph.Opts { Top = total, Color = Graph.ColorBy.Value, Grad = MemGrad(it.series) });
                inn.TextR(inn.R.W, y, val, Plain);
            }
        }
    }

    // ------------------------------------------------------------ disks

    enum DiskKind { Fs, Swap, Bare }

    sealed class DiskEnt
    {
        public string Label = "";
        public DiskKind Kind;
        public double Size;
        public double Used;
        public MaxSrc Ms = new();
        public bool HasIo;
        public double Rd;
        public double Wr;
        public double? Util;

        /// Rows this entry takes in layout mode m (4: name, IO, Used, Free;
        /// 3: no Free; 2: name with rates, Used; 1: one line).
        public int Rows(int m) => Kind switch
        {
            DiskKind.Fs => m,
            DiskKind.Swap => m == 4 ? 3 : m >= 2 ? 2 : 1,
            _ => m >= 2 ? 2 : 1,
        };
        public DiskEnt Copy() => (DiskEnt)MemberwiseClone();
    }

    static void DiskBox(App app, Rect r)
    {
        Screen s = app.Scr;
        var d = app.Dir;
        var inn = Box(s, r, T().MemBox, "", "disks");
        if (inn.R.W < 12 || inn.R.H == 0) return;
        const int entsLen = 24;
        var ents = new List<DiskEnt>(entsLen);
        // the only disk, when filesystems do not name theirs (macOS)
        string? onlyDisk = null;
        int ndisk = 0;
        foreach (string name in d.Names)
            if (B.StartsWith(name, "d.") && B.EndsWith(name, ".u") && name.Length >= 4)
            {
                ndisk += 1;
                onlyDisk = name.Substring(2, name.Length - 4);
            }
        if (ndisk != 1) onlyDisk = null;
        foreach (string name in d.Names)
        {
            if (ents.Count + 2 >= entsLen) break;
            if (!B.StartsWith(name, "fs.") || !B.EndsWith(name, ".size") || name.Length < 8) continue;
            string label = name.Substring(3, name.Length - 8);
            var e = new DiskEnt { Label = label, Kind = DiskKind.Fs };
            e.Size = d.Get(name) ?? 0;
            e.Used = d.Get(Fmt(96, "fs." + label + ".used")) ?? 0;
            string devs = app.Info.Get(Fmt(96, "fs." + label + ".dev")) ?? onlyDisk ?? "";
            foreach (string dev in devs.Split(','))
            {
                if (dev.Length == 0) continue;
                var src = Track(app, Fmt(96, "d." + dev + ".u"));
                if (src.K == Src.Kind.None) continue;
                if (e.Ms.N < e.Ms.Srcs.Length)
                {
                    e.Ms.Srcs[e.Ms.N] = src;
                    e.Ms.N += 1;
                }
                e.HasIo = true;
                e.Rd += d.Get(Fmt(96, "d." + dev + ".r")) ?? 0;
                e.Wr += d.Get(Fmt(96, "d." + dev + ".w")) ?? 0;
            }
            ents.Add(e);
        }
        double swapTotal = d.Get("swap.total") ?? 0;
        if (Btheme.Opts_.SwapDisk && swapTotal > 0)
            ents.Add(new DiskEnt { Label = "swap", Kind = DiskKind.Swap, Size = swapTotal, Used = d.Get("swap.used") ?? 0 });
        // disks under no listed filesystem get an I/O entry (as classic shows)
        if (onlyDisk == null)
            foreach (string name in d.Names)
            {
                if (ents.Count == entsLen) break;
                if (!B.StartsWith(name, "d.") || !B.EndsWith(name, ".u") || name.Length < 4) continue;
                string dev = name.Substring(2, name.Length - 4);
                bool claimed = false;
                foreach (var ce in ents)
                {
                    if (ce.Kind != DiskKind.Fs) continue;
                    string cdevs = app.Info.Get(Fmt(96, "fs." + ce.Label + ".dev")) ?? "";
                    foreach (string x in cdevs.Split(','))
                        if (x == dev) claimed = true;
                }
                if (claimed) continue;
                var e = new DiskEnt { Label = dev, Kind = DiskKind.Bare, HasIo = true };
                e.Ms.Srcs[0] = Track(app, name);
                e.Ms.N = 1;
                e.Rd = d.Get(Fmt(96, "d." + dev + ".r")) ?? 0;
                e.Wr = d.Get(Fmt(96, "d." + dev + ".w")) ?? 0;
                e.Util = d.Get(name);
                ents.Add(e);
            }
        if (ents.Count == 0)
        {
            inn.Text(0, 0, "no filesystems", Plain);
            return;
        }
        // the most detailed mode that fits every entry
        int mode = 4;
        while (mode > 1)
        {
            int need = 0;
            foreach (var e in ents) need += e.Rows(mode);
            if (need <= inn.R.H) break;
            mode -= 1;
        }
        int y = 0;
        for (int ei = 0; ei < ents.Count; ei++)
        {
            var e = ents[ei];
            if (y >= inn.R.H) break;
            var g = inn.Sub(0, y, inn.R.W, e.Rows(mode));
            y += e.Rows(mode);
            var ec = e.Copy();
            if (e.Kind != DiskKind.Swap) ec.Label = Tui.Masked(2, "disk", ei + 1, e.Label);
            DiskEntry(g, ec, mode);
        }
    }

    static void DiskEntry(Reg g, DiskEnt e, int mode)
    {
        int w = g.R.W;
        int lw = Math.Min(Math.Max(Ulen(e.Label), 4), 12);
        double? pct = e.Size > 0 ? 100 * e.Used / e.Size : null;
        if (mode == 1)
        {
            // name ■■■■ 45% 420G/1.9T   (or: name IO ⣀⣤ ▼1M ▲2M 12%)
            g.Text(0, 0, Tui.Ucut(e.Label, lw), TitleSt());
            if (e.Kind == DiskKind.Bare)
            {
                IoLine(g, lw + 1, e, true);
                return;
            }
            string tail = Fmt(40, Mib(e.Used) + "/" + Mib(e.Size));
            int mx = lw + 1;
            int room = SS(w, mx + 5 + Ulen(tail) + 1);
            if (room > 0) g.MeterG(mx, 0, room, pct, T().Used);
            g.TextR(mx + room + 5, 0, pct is double p ? Fmt(8, Z.D(p, 0) + "%") : "", PctStyle(pct));
            g.TextR(w, 0, tail, Plain);
            return;
        }
        // header: "name ───── ▼1.2M ▲300K ── 1.81T"
        g.Text(0, 0, Tui.Ucut(e.Label, lw), TitleSt());
        string sizeS = e.Kind == DiskKind.Bare ? "" : Mib(e.Size);
        int x = Math.Min(e.Label.Length, lw);
        int end = SS(w, Ulen(sizeS) + 1);
        string rates = e.HasIo && Btheme.Opts_.IoStat ? Fmt(48, " " + U("▼") + Human(16, e.Rd * 1024, "") + " " + U("▲") + Human(16, e.Wr * 1024, "") + " ") : "";
        int rx = SS(end, Ulen(rates));
        for (; x < SS(w, Ulen(sizeS)); x++) g.Put(x, 0, 0x2500, DivSt());
        if (rates.Length > 0 && rx > lw + 2) g.Text(rx, 0, rates, Plain);
        if (sizeS.Length > 0) g.TextR(w, 0, sizeS, Plain);
        int y = 1;
        // IO row (modes 3 and 4)
        if ((mode >= 3 || e.Kind == DiskKind.Bare) && e.HasIo && y < g.R.H)
        {
            IoLine(g.Sub(0, y, w, 1), 0, e, false);
            y += 1;
        }
        if (e.Kind == DiskKind.Bare) return;
        // Used / Free
        int rowsLeft = SS(g.R.H, y);
        var fields = new (string l, double v, Graph.Grad grad)[]
        {
            ("Used:", e.Used, T().Used),
            ("Free:", FMax(0, e.Size - e.Used), T().Free),
        };
        for (int fi = 0; fi < Math.Min(rowsLeft, 2); fi++)
        {
            var f = fields[fi];
            double? fp = e.Size > 0 ? 100 * f.v / e.Size : null;
            string vs = Mib(f.v);
            g.Text(1, y, f.l, Plain);
            g.TextR(11, y, fp is double p ? Fmt(8, Z.D(p, 0) + "%") : "", PctStyle(fp));
            const int mx = 12;
            if (w > mx + Ulen(vs) + 2) g.MeterG(mx, y, w - mx - Ulen(vs) - 1, fp, f.grad);
            g.TextR(w, y, vs, Plain);
            y += 1;
        }
    }

    /// " IO% ⣀⣀⣤⣶" (and with `rates`: "▼1M ▲2M 12%" at the end).
    static void IoLine(Reg g, int x0, DiskEnt e, bool rates)
    {
        int w = g.R.W;
        string tail = rates
            ? Fmt(48, U("▼") + Human(16, e.Rd * 1024, "") + " " + U("▲") + Human(16, e.Wr * 1024, "") + " " + (e.Util is double v ? Fmt(8, B.PadL(Z.D(v, 0), 3) + "%") : ""))
            : "";
        int tx = SS(w, Ulen(tail));
        if (tail.Length > 0 && tx > x0 + 1) g.TextR(w, 0, tail, Plain);
        g.Text(x0 + 1, 0, "IO%", Plain);
        int gx = x0 + 5;
        int gend = tail.Length > 0 ? SS(tx, 1) : SS(w, 1);
        if (gend > gx + 2) g.GraphAt(gx, 0, gend - gx, 1, e.Ms, new Graph.Opts { Grad = T().Cpu, Color = Graph.ColorBy.Value, Baseline = T().InactiveFg });
    }

    // ------------------------------------------------------------ network

    static void NetBox(App app, Rect r)
    {
        Screen s = app.Scr;
        var d = app.Dir;
        Ink col = T().NetBox;
        var inn = Box(s, r, col, "", "net");
        if (inn.R.W < 10 || inn.R.H < 2) return;
        // physical interfaces: the busiest names the box, totals are summed
        string best = "";
        double bestTot = -1;
        double? rxTot = null;
        double? txTot = null;
        foreach (string name in d.Names)
        {
            if (!B.StartsWith(name, "n.") || !B.EndsWith(name, ".rxtot") || name.Length < 8) continue;
            string ifn = name.Substring(2, name.Length - 8);
            string kind = app.IfaceKind(ifn);
            if (kind != "ether" && kind != "wifi") continue;
            double rt = d.Get(name) ?? 0;
            double tt = d.Get(Fmt(96, "n." + ifn + ".txtot")) ?? 0;
            rxTot = (rxTot ?? 0) + rt;
            txTot = (txTot ?? 0) + tt;
            if (rt + tt > bestTot)
            {
                bestTot = rt + tt;
                best = ifn;
            }
        }
        if (best.Length == 0)
        {
            // no totals yet (older daemon): first physical interface with a rate
            foreach (string name in d.Names)
                if (B.StartsWith(name, "n.") && B.EndsWith(name, ".rx") && name.Length >= 5)
                {
                    string ifn = name.Substring(2, name.Length - 5);
                    string kind = app.IfaceKind(ifn);
                    if (kind == "ether" || kind == "wifi")
                    {
                        best = ifn;
                        break;
                    }
                }
        }
        // title: "┐192.168.1.5┌" after the name; right: "┐sync┌┐en0┌"
        {
            int x = 2 + TagWidth(new Seg("net", Plain));
            string ip = best.Length > 0 && Tui.Privacy == 0 ? app.Info.Get(Fmt(64, "addr." + best)) ?? "" : "";
            x += Tag(s, r, x, 0, col, Segs(ip, TitleSt()), false);
            int end = r.W - 1;
            if (Tui.Privacy < 2) end = SS(end, TagR(s, r, end, 0, col, Segs(best, TitleSt()), false));
            Style syncSt = app.NetSync ? TitleSt() : Inactive();
            if (end > x + 8) TagR(s, r, end, 0, col, new[] { new Seg("s", HiSt()), new Seg("ync", syncSt) }, false);
        }
        {
            double? tsRx = null;
            double? tsTx = null;
            foreach (string name in d.Names)
            {
                if (!B.StartsWith(name, "n.") || name.Length < 6) continue;
                bool isRx = B.EndsWith(name, ".rx");
                if (!isRx && !B.EndsWith(name, ".tx")) continue;
                if (app.IfaceKind(name.Substring(2, name.Length - 5)) != "tailscale") continue;
                double v = (d.Get(name) ?? 0) * 1024;
                if (isRx) tsRx = (tsRx ?? 0) + v;
                else tsTx = (tsTx ?? 0) + v;
            }
            if (tsRx != null || tsTx != null)
            {
                string t = Fmt(80, Tui.VpnLabel() + " " + U("▼") + RateStr(tsRx ?? 0, 24) + " " + U("▲") + RateStr(tsTx ?? 0, 24));
                if (!Bare) TagR(s, r, r.W - 1, r.H - 1, col, Segs(t, Gtext()), true);
            }
        }
        var der = app.Derive(app.Dir);
        bool zoomed = app.Zoomed();
        var rxSrc = Pick(app, app.HRx, app.Z.Rx);
        var txSrc = Pick(app, app.HTx, app.Z.Tx);
        // rates box on the right when there is room, else two lines below
        const int ibW = 27;
        bool side = inn.R.W >= ibW + 20 && inn.R.H >= 6;
        int infoRows = side ? 0 : Math.Min(2, SS(inn.R.H, 2));
        int gw = side ? inn.R.W - ibW : inn.R.W;
        int ghTotal = inn.R.H - infoRows;
        int upH = (ghTotal + 1) / 2;
        int dnH = ghTotal - upH;
        int n = 2 * gw;
        double rxMax = rxSrc.Max(n);
        double txMax = txSrc.Max(n);
        double rtop = NiceRate(rxMax);
        double ttop = NiceRate(txMax);
        if (app.NetSync)
        {
            rtop = FMax(rtop, ttop);
            ttop = rtop;
        }
        inn.GraphAt(0, 0, gw, upH, rxSrc, new Graph.Opts { Top = rtop, Dir = Graph.Dir.Up, Grad = T().Download });
        inn.GraphAt(0, upH, gw, dnH, txSrc, new Graph.Opts { Top = ttop, Dir = Graph.Dir.Down, Grad = T().Upload });
        // scale labels: top-left and bottom-left
        if (gw > 8)
        {
            inn.Text(0, 0, Human(24, rtop, ""), Gtext());
            if (dnH > 0) inn.Text(0, ghTotal - 1, Human(24, ttop, ""), Gtext());
        }
        double rx = der.Rx ?? 0;
        double tx = der.Tx ?? 0;
        if (side)
        {
            int per = inn.R.H >= 10 ? 3 : inn.R.H >= 8 ? 2 : 1;
            int gap = inn.R.H >= 2 * per + 3 ? 1 : 0;
            int bh = 2 * per + gap + 2;
            var br = new Rect(inn.R.X + gw, inn.R.Y + SS(inn.R.H, bh) / 2, ibW, Math.Min(bh, inn.R.H));
            Frame(s, br, T().DivLine);
            Tag(s, br, 2, 0, T().DivLine, Segs("download", TitleSt()), false);
            Tag(s, br, 2, br.H - 1, T().DivLine, Segs("upload", TitleSt()), true);
            var g = new Reg(s, br).Sub(1, 1, br.W - 2, SS(br.H, 2));
            NetInfo(g, 0, per, U("▼"), T().Download.E, rx, rxMax, rxTot, zoomed);
            NetInfo(g, per + gap, per, U("▲"), T().Upload.E, tx, txMax, txTot, zoomed);
        }
        else if (infoRows > 0)
        {
            int y0 = ghTotal;
            string t1 = Fmt(96, U("▼ ") + RateStr(rx, 24) + "  " + U("▲ ") + RateStr(tx, 24));
            inn.Text(0, y0, t1, Plain);
            if (infoRows > 1)
            {
                string t2 = rxTot != null
                    ? Fmt(96, U("Total ▼ ") + Mib(rxTot.Value, 24) + U(" ▲ ") + Mib(txTot ?? 0, 24))
                    : Fmt(96, U("Top ▼ ") + RateStr(rxMax, 24) + U(" ▲ ") + RateStr(txMax, 24));
                inn.Text(0, y0 + 1, t2, Plain);
            }
        }
    }

    static void NetInfo(Reg g, int y, int rows, string arrow, Ink col, double now, double top, double? total, bool zoomed)
    {
        if (rows == 0 || y >= g.R.H) return;
        g.Text(0, y, arrow, St(col));
        g.Text(2, y, Fmt(64, RateStr(now, 24) + " (" + Mbps(now, 24) + ")"), Plain);
        if (rows > 1 && y + 1 < g.R.H)
        {
            g.Text(0, y + 1, arrow, St(col));
            g.Text(2, y + 1, zoomed ? "Peak:" : "Top:", Plain);
            g.TextR(g.R.W, y + 1, RateStr(top, 24), Plain);
        }
        if (rows > 2 && y + 2 < g.R.H && total is double t)
        {
            g.Text(0, y + 2, arrow, St(col));
            g.Text(2, y + 2, "Total:", Plain);
            g.TextR(g.R.W, y + 2, Mib(t, 24), Plain);
        }
    }

    // ------------------------------------------------------------ test helpers

    /// A fake app with fixed data (Zig fakeApp: used by the btop and tui tests).
    public static App FakeApp(Config cfg, bool mac)
    {
        var app = new App(cfg);
        app.Hosts.Add(new Config.Host("local", "/nonexistent"));
        var names = new List<string>();
        int ncores = mac ? 10 : 12;
        string[] fix = { "cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w", "d.sda.u", "d.sda.r", "d.sda.w", "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx", "n.eno1.rxtot", "n.eno1.txtot" };
        names.AddRange(fix);
        for (int i = 0; i < ncores; i++) names.Add("c." + Z.D(i));
        app.Dir.Reset(names.Count);
        for (int i = 0; i < names.Count; i++)
        {
            app.Dir.Set(i, names[i], 1);
            app.Dir.Vals[i] = 10 + (i * 37) % 90;
        }
        app.Tracks.Sync(app.Dir.Names);
        app.Info.Set(mac
            ? "host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"
            : "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n");
        for (int i = 0; i < 700; i++)
        {
            app.HCpu.Push(i % 100);
            app.HRx.Push((i * 7919) % 5_000_000);
            app.HTx.Push((i * 104729) % 800_000);
            app.Tracks.Push(app.Dir);
        }
        app.Style = Tui.Style_.Btop;
        app.HaveData = true;
        return app;
    }

    /// Give a fake app the process and sensors boxes: the info keys a new
    /// daemon sends and one answer of each.
    public static void FakePanels(App app)
    {
        string cur = app.Info.Buf;
        app.Info.Set(Fmt(4096, cur + "procs=cpu,mem,disk,energy\nsensors=1\n"));
        var pb = new System.Text.StringBuilder();
        pb.Append("sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n");
        for (int i = 0; i < 60; i++)
        {
            string row = Z.D(1000 + i) + "\tsecretuser\t" + Z.D(99 - i) + ".5\t" + Z.D((60 - i) * 1048576) + "\t" + Z.D(i * 4096) + "\t" + Z.D(i * 512)
                + "\t-\t-\t" + Z.D(i % 7) + ".25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n";
            if (pb.Length + row.Length > 8192) break;
            pb.Append(row);
        }
        app.Pv.OnProcs(pb.ToString());
        const string sens = "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\ndrives\tnvme0 Composite\tC\t41.85\t84.85\n"
            + "board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n"
            + "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n";
        app.Pv.OnSensors(sens);
    }

    public static void FreeApp(App app) { _ = app; }
}
