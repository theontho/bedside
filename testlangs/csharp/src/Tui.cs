// tui.zig: the `vitals` TUI: a port of the Python vitals layout (one column
// on a narrow terminal, two on a wide one, graphs that grow with the space)
// plus history zoom and scrollback from the daemon's rollups, a jobs view,
// host switching and a power/cost line. Falls back to sampling locally when
// no daemon runs.
//
// This file: module-level helpers and the data model (histories, the series
// directory, info text, derived values, power, layout, click areas, hints,
// key and mouse parsing). The App lives in TuiApp.cs (state, connection,
// keys) and TuiDraw.cs (the classic view); signals, dump mode and Main in
// TuiMain.cs.
using System;
using System.Collections.Generic;
using St = Vitals.Term.Style;
using ZF = Vitals.Z;

namespace Vitals;

public static partial class Tui
{
    public const int HIST = 600;
    static readonly int[] Blocks = { ' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588 };

    // ---------------------------------------------------------------- helpers

    /// Zig's @min/@max on floats: a NaN operand yields the other one.
    public static double FMin(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Min(a, b);
    public static double FMax(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Max(a, b);
    public static float FMin(float a, float b) => float.IsNaN(a) ? b : float.IsNaN(b) ? a : Math.Min(a, b);
    public static float FMax(float a, float b) => float.IsNaN(a) ? b : float.IsNaN(b) ? a : Math.Max(a, b);
    /// std.math.clamp on floats (@max(lo, @min(v, hi))): NaN becomes `hi`.
    public static double FClamp(double v, double lo, double hi) => FMax(lo, FMin(v, hi));

    /// std.fmt.bufPrint into a `cap`-byte buffer: the text, or `fallback`
    /// when it does not fit (the Zig code's `catch` value).
    public static string Cap(int cap, string s, string fallback) => s.Length <= cap ? s : fallback;

    public static St PctColor(double? p)
    {
        if (p is not double v) return St.Dim_;
        if (v >= 85) return St.Fgc(Term.Color.Red);
        if (v >= 60) return St.Fgc(Term.Color.Yellow);
        return St.Fgc(Term.Color.Green);
    }

    static readonly string[] units = { "B", "K", "M", "G", "T" };

    /// Compact binary size: 7.1G, 512M, 660B. `cap`: the caller's buffer size
    /// in Zig (16 almost everywhere; "?" when the text does not fit).
    public static string Human(double nIn, string suffix, int cap = 16)
    {
        double n = nIn;
        for (int i = 0; i < units.Length; i++)
        {
            if (Math.Abs(n) < 1000 || i == units.Length - 1)
            {
                if (i == 0) return Cap(cap, ZF.D(n, 0) + "B" + suffix, "?");
                if (Math.Abs(n) < 100) return Cap(cap, ZF.D(n, 1) + units[i] + suffix, "?");
                return Cap(cap, ZF.D(n, 0) + units[i] + suffix, "?");
            }
            n /= 1024;
        }
        return "?";
    }

    public static string WattsStr(double w, int cap = 16)
    {
        if (w < 10) return Cap(cap, ZF.D(w, 1) + "W", "?");
        return Cap(cap, ZF.D(w, 0) + "W", "?");
    }

    /// Zig's utf8ByteSequenceLength: 1-4, or 0 for a byte that starts no sequence.
    static int SeqLen(int b)
    {
        if (b < 0x80) return 1;
        if (b >= 0xC0 && b <= 0xDF) return 2;
        if (b >= 0xE0 && b <= 0xEF) return 3;
        if (b >= 0xF0 && b <= 0xF7) return 4;
        return 0;
    }

    /// Decode the sequence of `l` bytes at s[i] as Zig's utf8Decode does;
    /// -1 when it is invalid (bad continuation, overlong, surrogate, too large).
    static int Decode(string s, int i, int l)
    {
        int b0 = s[i];
        switch (l)
        {
            case 1: return b0;
            case 2:
                {
                    int b1 = s[i + 1];
                    if ((b1 & 0xC0) != 0x80) return -1;
                    int cp = ((b0 & 0x1F) << 6) | (b1 & 0x3F);
                    return cp < 0x80 ? -1 : cp;
                }
            case 3:
                {
                    int b1 = s[i + 1], b2 = s[i + 2];
                    if ((b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80) return -1;
                    int cp = ((b0 & 0x0F) << 12) | ((b1 & 0x3F) << 6) | (b2 & 0x3F);
                    if (cp < 0x800) return -1;
                    if (cp >= 0xD800 && cp <= 0xDFFF) return -1;
                    return cp;
                }
            default:
                {
                    int b1 = s[i + 1], b2 = s[i + 2], b3 = s[i + 3];
                    if ((b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80 || (b3 & 0xC0) != 0x80) return -1;
                    int cp = ((b0 & 0x07) << 18) | ((b1 & 0x3F) << 12) | ((b2 & 0x3F) << 6) | (b3 & 0x3F);
                    if (cp < 0x10000 || cp > 0x10FFFF) return -1;
                    return cp;
                }
        }
    }

    /// Codepoints in `s` (std.unicode.utf8CountCodepoints); invalid UTF-8 counts bytes.
    public static int Ulen(string s)
    {
        int n = 0;
        int i = 0;
        while (i < s.Length)
        {
            int c = s[i];
            if (c < 0x80)
            {
                i++;
                n++;
                continue;
            }
            int l = SeqLen(c);
            if (l == 0 || i + l > s.Length || Decode(s, i, l) < 0) return s.Length;
            i += l;
            n++;
        }
        return n;
    }

    /// Bytes kept of a status line message: a longer one keeps its first
    /// StatusMax - 3 bytes (cut on a character boundary) and "…" (SetStatus).
    public const int StatusMax = 512;

    /// The first `n` codepoints of `s` (labels cut to a column width without
    /// splitting a UTF-8 sequence; invalid UTF-8 counts bytes).
    public static string Ucut(string s, int n)
    {
        int k = 0;
        int i = 0;
        while (i < s.Length && k < n)
        {
            int l = SeqLen(s[i]);
            if (l == 0) l = 1;
            if (i + l > s.Length) break;
            i += l;
            k++;
        }
        return i == s.Length ? s : s.Substring(0, i);
    }

    /// UTF-8 bytes (as a byte string) of codepoint `cp`; "" for a surrogate or
    /// a value past U+10FFFF (std.unicode.utf8Encode fails: 0 bytes).
    public static string Utf8Encode(int cp)
    {
        if (cp < 0x80) return ((char)cp).ToString();
        if (cp < 0x800) return string.Concat((char)(0xC0 | (cp >> 6)), (char)(0x80 | (cp & 0x3F)));
        if (cp < 0x10000)
        {
            if (cp >= 0xD800 && cp <= 0xDFFF) return "";
            return string.Concat((char)(0xE0 | (cp >> 12)), (char)(0x80 | ((cp >> 6) & 0x3F)), (char)(0x80 | (cp & 0x3F)));
        }
        if (cp > 0x10FFFF) return "";
        return new string(new[] { (char)(0xF0 | (cp >> 18)), (char)(0x80 | ((cp >> 12) & 0x3F)), (char)(0x80 | ((cp >> 6) & 0x3F)), (char)(0x80 | (cp & 0x3F)) });
    }

    /// A value lookup by series name: the current values (Dir), one bucket of
    /// a history result, or another view's own (Zig: `look: anytype` with
    /// `get(name) ?f64`).
    public interface ILook
    {
        double? Get(string name);
    }

    /// A lookup from a function (for callers with their own value source).
    public sealed class FnLook : ILook
    {
        readonly Func<string, double?> f;
        public FnLook(Func<string, double?> f) { this.f = f; }
        public double? Get(string name) => f(name);
    }

    /// One bucket of a history result as a lookup (the bucket's average).
    public sealed class RLook : ILook
    {
        public Proto.RFrame F;
        public int I;
        public RLook(Proto.RFrame f, int i) { F = f; I = i; }
        public double? Get(string name)
        {
            var s = F.Find(name);
            if (s == null) return null;
            var bk = s.B[I];
            if (bk.N == 0) return null;
            return (double)bk.Avg / (double)s.Scale;
        }
    }

    /// A source of the last values of a series for the block graph (Hist or a zoom slice).
    public interface IAt
    {
        float? At(int n, int i);
    }

    /// Per-series history for the btop view (cores, memory parts, disk busy):
    /// a live ring and zoom buckets for each wanted directory name. The
    /// directory only grows, so tracks are only appended (cleared on host switch).
    public sealed class Tracks
    {
        public List<string> Names = new();
        public List<Hist> Hist = new();
        public List<float[]> Z = new();
        public Dictionary<string, uint> Map = new(StringComparer.Ordinal);

        public void Clear()
        {
            Names.Clear();
            Hist.Clear();
            Z.Clear();
            Map.Clear();
        }

        public static bool Wanted(string name)
        {
            bool sw(string p) => name.StartsWith(p, StringComparison.Ordinal);
            bool ew(string p) => name.EndsWith(p, StringComparison.Ordinal);
            if (sw("c.") && name.Length > 2 && B.IsDigit(name[2])) return true;
            if (sw("d.") && ew(".u")) return true;
            // temperatures (btop sparklines): CPU, per core, GPU
            if (sw("t.c.") || name == "t.cpu") return true;
            if (name.Length > 2 && (name[0] == 'g' || name[0] == 'm') && B.IsDigit(name[1]) && ew(".t")) return true;
            // GPU memory in use (VRAM/GMEM/SHRD history in the btop GPU box)
            if (name.Length > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && B.IsDigit(name[1]) &&
                (ew(".mem") || ew(".vram") || ew(".gtt"))) return true;
            foreach (var f in fixedTracks) if (f == name) return true;
            return false;
        }
        static readonly string[] fixedTracks = { "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "zram.mem", "swap.used" };

        /// Add tracks for wanted names new in the directory.
        public void Sync(IReadOnlyList<string> names)
        {
            foreach (var name in names)
            {
                if (!Wanted(name) || Map.ContainsKey(name)) continue;
                Names.Add(name);
                Hist.Add(new Hist());
                Z.Add(Array.Empty<float>());
                Map[name] = (uint)(Names.Count - 1);
            }
        }

        public void Push(ILook look)
        {
            for (int i = 0; i < Names.Count; i++) Hist[i].Push(look.Get(Names[i]));
        }

        public uint? Find(string name) => Map.TryGetValue(name, out uint i) ? i : null;
    }

    public sealed class Hist : IAt
    {
        public float[] V = new float[HIST];
        public int Head;
        public int Len;

        public void Push(double? x)
        {
            V[Head] = x is double y ? (float)y : float.NaN;
            Head = (Head + 1) % HIST;
            Len = Math.Min(Len + 1, HIST);
        }
        public void Clear()
        {
            Len = 0;
            Head = 0;
        }
        /// i-th of the last n values (0 = oldest); null if missing.
        public float? At(int n, int i)
        {
            if (n > Len)
            {
                int pad = n - Len;
                if (i < pad) return null;
                return At(Len, i - pad);
            }
            int idx = (Head + HIST - n + i) % HIST;
            float x = V[idx];
            return float.IsNaN(x) ? null : x;
        }
        public float Max(int n)
        {
            float m = 0;
            int k = Math.Min(n, Len);
            for (int i = 0; i < k; i++) if (At(k, i) is float x) m = FMax(m, x);
            return m;
        }
        public Hist Clone()
        {
            var h = new Hist { Head = Head, Len = Len };
            Array.Copy(V, h.V, HIST);
            return h;
        }
    }

    // ---------------------------------------------------------------- data model

    public const int MaxGpus = 4;

    /// Name -> index for the current series directory.
    public sealed class Dir : ILook
    {
        public string[] Names = Array.Empty<string>();
        public uint[] Scales = Array.Empty<uint>();
        public long[] Vals = Array.Empty<long>();
        public Dictionary<string, uint> Map = new(StringComparer.Ordinal);

        public void Reset(int n)
        {
            Names = new string[n];
            for (int i = 0; i < n; i++) Names[i] = "";
            Scales = new uint[n];
            Vals = new long[n];
            Array.Fill(Vals, Series.MISSING);
            Map = new Dictionary<string, uint>(n, StringComparer.Ordinal);
        }
        /// Keep only the first `n` entries (a directory frame cut short: the
        /// names after it were never set).
        public void Keep(int n)
        {
            Array.Resize(ref Names, n);
            Array.Resize(ref Scales, n);
            Array.Resize(ref Vals, n);
        }
        public void Set(int i, string name, uint scale)
        {
            Names[i] = name;
            Scales[i] = scale == 0 ? 1 : scale;
            Map[name] = (uint)i;
        }
        public double? Get(string name)
        {
            if (!Map.TryGetValue(name, out uint i)) return null;
            long v = Vals[i];
            if (v == Series.MISSING) return null;
            return (double)v / (double)Scales[i];
        }
    }

    /// Info text from the daemon or local collector (key=value lines), at
    /// most 8192 bytes (Zig's fixed buffer).
    public sealed class Info
    {
        public const int Cap = 8192;
        public string Buf = "";
        public int Len => Buf.Length;

        public void Set(string text)
        {
            Buf = text.Length <= Cap ? text : text.Substring(0, Cap);
        }
        public string? Get(string key)
        {
            string b = Buf;
            int start = 0;
            while (true)
            {
                int nl = b.IndexOf('\n', start);
                int end = nl < 0 ? b.Length : nl;
                int eq = b.IndexOf('=', start, end - start);
                if (eq >= 0 && eq - start == key.Length && string.CompareOrdinal(b, start, key, 0, key.Length) == 0)
                    return b.Substring(eq + 1, end - eq - 1);
                if (nl < 0) return null;
                start = nl + 1;
            }
        }
        public double? Num(string key)
        {
            // remote text: non-finite values are treated as absent
            if (Get(key) is not string s) return null;
            if (B.ParseF64(s) is not double v) return null;
            return double.IsFinite(v) ? v : null;
        }
        /// The lines (std.mem.splitScalar on '\n').
        public string[] Iter() => Buf.Split('\n');
    }

    /// Derived values used by panels and graphs, computed from any name lookup.
    public sealed class Derived
    {
        public double? Cpu;
        public double?[] Gpu = new double?[MaxGpus];
        public double? Watts;
        public double? Ram; // % of memory used
        public double? Rx; // bytes/s, physical interfaces
        public double? Tx;
    }

    public struct PowerPart
    {
        public string Label;
        public double? W;
        public double? Limit;
    }

    public sealed class Power
    {
        public double? Total;
        public string Label = "";
        public PowerPart[] Parts = new PowerPart[8];
        public int N;
        public string Note = "";
        internal void Add(string label, double? w, double? limit)
        {
            if (N < Parts.Length)
            {
                Parts[N] = new PowerPart { Label = label, W = w, Limit = limit };
                N++;
            }
        }
    }

    public enum GpuKind { Nvidia, Amd, Apple }
    /// Prefix: at most 8 bytes (Zig's [8]u8 + plen); Plen == Prefix.Length.
    public struct GpuDesc
    {
        public string Prefix;
        public int Plen;
        public GpuKind Kind;
        public string Name;
    }

    // ---------------------------------------------------------------- sources

    public sealed class Local
    {
        public Series.Registry Reg = null!;
        public Collector Col = null!;
        public Series.Sample Sample = null!;
        public Procs.Scanner Procs = null!;
        /// CPU package power since the last process scan (energy split)
        public Procs.PowerMean ProcsW = new();
    }

    public enum Style_ { Classic, Btop }
    public enum Mode { Live, H1, D1, W1, Mo1 }
    public static readonly long[] ModeSpan = { 0, 3600, 86400, 7 * 86400, 30 * 86400 };

    /// `--zoom N` as a mode; null when N names none (an unchecked @enumFromInt
    /// would panic).
    public static Mode? ZoomMode(byte n) => n < ModeSpan.Length ? (Mode)n : null;

    public static readonly string[] ModeName = { "live", "1h", "1d", "1w", "1mo" };

    /// What a cached layout depends on; any change re-plans from scratch.
    public readonly record struct LayoutKey(int W = 0, int H = 0, int Host = 0, int Np = 0, int Ng = 0, byte Style = 0);

    /// Sticky panel layout: graph height `Gh` and the column of each panel are
    /// chosen once per key (size, host, panel set, style). A panel whose height
    /// changes by a line (a power part crossing its threshold, an n/a value) never
    /// moves to the other column: when the cached layout no longer fits, `Gh`
    /// shrinks first, and only if even gh = 0 does not fit are panels reassigned.
    public sealed class Layout
    {
        public bool Valid;
        public LayoutKey Key;
        public int Gh;
        public byte[] Side = new byte[16];

        /// `measure(gh, heights)` fills panel heights for a graph height and
        /// returns the panel count. Returns the panel count; heights are left
        /// for the chosen gh.
        public int Plan(LayoutKey key, int rows, int ncol, Func<int, int[], int> measure, int[] heights)
        {
            if (Valid && Key == key)
            {
                int g = Gh;
                while (true)
                {
                    int n = measure(g, heights);
                    if (n != key.Np) break;
                    if (Body(heights, n, ncol) + 2 <= rows)
                    {
                        Gh = g;
                        return n;
                    }
                    if (g == 0) break;
                    g -= 1;
                }
            }
            int gh = Math.Clamp(rows / 3, 8, 30);
            int np;
            while (true)
            {
                np = measure(gh, heights);
                int b = ncol == 1 ? App.Sum(heights, np) : App.TwoColHeight(heights, np);
                if (b + 2 <= rows || gh == 0) break;
                gh -= 1;
            }
            int hl = 0, hr = 0;
            for (int i = 0; i < np; i++)
            {
                int x = heights[i];
                if (ncol == 1 || hl <= hr)
                {
                    Side[i] = 0;
                    hl += x;
                }
                else
                {
                    Side[i] = 1;
                    hr += x;
                }
            }
            Gh = gh;
            Key = key;
            Valid = true;
            return np;
        }

        int Body(int[] h, int n, int ncol)
        {
            int t0 = 0, t1 = 0;
            for (int i = 0; i < n; i++)
            {
                if (ncol == 1 || Side[i] == 0) t0 += h[i];
                else t1 += h[i];
            }
            return Math.Max(t0, t1);
        }
    }

    // ---------------------------------------------------------------- clicks

    /// Scrolling that keys, the wheel, swipes and the "more" counts share.
    public enum Nav { Up, Down, PageUp, PageDown, Home, End }

    /// What a click does. Every target is something on screen with a key
    /// equivalent: a key, a host (its number key or tab), or scrolling.
    /// (Zig: union(enum) { key: u8, host: usize, nav: Nav, procs }.)
    public readonly record struct Act(Act.Tag Kind, int V)
    {
        public enum Tag { Key, Host, Nav, Procs }
        public static Act Key(byte k) => new(Tag.Key, k);
        public static Act Key(char k) => new(Tag.Key, (byte)k);
        public static Act Host(int i) => new(Tag.Host, i);
        public static Act Nav(Tui.Nav n) => new(Tag.Nav, (int)n);
        /// the process list: the wheel scrolls it; a click does nothing
        public static readonly Act Procs = new(Tag.Procs, 0);
        public byte KeyV => (byte)V;
        public int HostV => V;
        public Tui.Nav NavV => (Tui.Nav)V;
        public bool Eql(Act b) => this == b;
    }

    public struct Hit
    {
        public int X, Y, W, H;
        public Act Act;
    }

    /// The clickable areas of the last frame, in screen cells. A page taller
    /// than the window is drawn with `Dy` rows scrolled away and `ClipH` rows
    /// shown: areas are moved and cut to what is on screen.
    public sealed class Hits
    {
        public const int Max = 320;
        public Hit[] Items = new Hit[Max];
        public int N;
        public int Dy;
        public int ClipH = int.MaxValue;

        public void Clear()
        {
            N = 0;
            Dy = 0;
            ClipH = int.MaxValue;
        }

        /// Returns whether any of it is on screen.
        public bool Add(int x, int y, int w, int hh, Act act)
        {
            if (w == 0 || hh == 0 || N == Max) return false;
            int top = Math.Max(y, Dy);
            int bot = Math.Min(y + hh, (int)Math.Min((long)Dy + ClipH, int.MaxValue));
            if (bot <= top) return false;
            Items[N] = new Hit { X = x, Y = top - Dy, W = w, H = bot - top, Act = act };
            N += 1;
            return true;
        }

        /// The topmost area at (x, y): later areas (tags in a border) are on
        /// top of earlier ones (the box).
        public Act? At(int x, int y)
        {
            int i = N;
            while (i > 0)
            {
                i -= 1;
                var t = Items[i];
                if (x >= t.X && x < t.X + t.W && y >= t.Y && y < t.Y + t.H) return t.Act;
            }
            return null;
        }

        public bool Has(Act act)
        {
            for (int i = 0; i < N; i++) if (Items[i].Act == act) return true;
            return false;
        }
    }

    /// A footer hint ("b classic"); with an action it is clickable. `Join`:
    /// no " · " before it ("+/- zoom" is "+", "/", "-", " zoom").
    public struct Hint
    {
        public string T;
        public Act? Act;
        public bool Join;
        public St St;
        public Hint(string t, Act? act = null, bool join = false, St? st = null)
        {
            T = t;
            Act = act;
            Join = join;
            St = st ?? Term.Style.Dim_;
        }
    }

    static readonly string sepDot = B.U(" · ");

    /// Hints joined by " · " on row y. Hints from `pin` on (scroll counts) are
    /// kept in view: when the line is too long they are right-aligned and the
    /// others are cut before them.
    public static void HintLine(Term.Screen s, int y, int w, IReadOnlyList<Hint> segs, int pin, Hits? hits)
    {
        if (y >= s.H || w == 0) return;
        int total = 0;
        int pinned = 0;
        bool any = false;
        for (int i = 0; i < segs.Count; i++)
        {
            var sg = segs[i];
            if (sg.T.Length == 0) continue;
            int n = Ulen(sg.T) + (any && !sg.Join ? 3 : 0);
            total += n;
            if (i >= pin) pinned += Ulen(sg.T) + 3;
            any = true;
        }
        bool split = total > w && pinned > 0 && pinned < w;
        int x = 0;
        bool first = true;
        // out of room: nothing more before the pinned part (no hint after a
        // gap, no "→" without its "←")
        bool full = false;
        for (int i = 0; i < segs.Count; i++)
        {
            var sg = segs[i];
            if (sg.T.Length == 0) continue;
            if (split && i >= pin && x < w - pinned + 3)
            {
                // the pinned part starts at its right-aligned place
                x = w - pinned + 3;
                first = true;
                full = false;
            }
            if (full) continue;
            int lim = split && i < pin ? w - pinned : w;
            if (!first && !sg.Join)
            {
                // no separator without some of the hint after it
                if (x + 3 >= lim)
                {
                    full = true;
                    continue;
                }
                x += s.Text(x, y, sepDot, St.Dim_, lim - x);
            }
            first = false;
            if (x >= lim)
            {
                full = true;
                continue;
            }
            int nn = s.Text(x, y, sg.T, sg.St, lim - x);
            if (sg.Act is Act a && hits != null && nn == Ulen(sg.T)) hits.Add(x, y, nn, 1, a);
            x += nn;
            if (nn < Ulen(sg.T)) full = true;
        }
    }

    // ---------------------------------------------------------------- keys

    const int KeyPendMax = 32;
    /// bytes per read of the terminal (a burst of wheel reports is ~16 each)
    public const int ReadMax = 1024;
    /// lines a wheel step (or a phone swipe's step) scrolls the host view
    const int WheelLines = 3;
    /// a lone ESC and the read after it are one sequence within this time
    public const ulong EscJoinNs = 50UL * 1_000_000;

    /// A parsed key (Zig: union(enum) { byte, csi, ss3, mouse, ignored, incomplete }).
    public readonly struct Key
    {
        public enum Tag { Byte, Csi, Ss3, Mouse, Ignored, Incomplete }
        public readonly Tag Kind;
        public readonly byte Byte;
        /// ESC [ params final
        public readonly string Params;
        public readonly byte Final;
        /// ESC O final (F1-F4, application-mode arrows)
        public readonly byte Ss3;
        /// a mouse report (SGR ESC [ < b ; x ; y M/m, or legacy ESC [ M b x y)
        public readonly Mouse Mouse;
        Key(Tag k, byte b = 0, string p = "", byte f = 0, byte ss3 = 0, Mouse m = default)
        {
            Kind = k;
            Byte = b;
            Params = p;
            Final = f;
            Ss3 = ss3;
            Mouse = m;
        }
        public static Key OfByte(byte b) => new(Tag.Byte, b: b);
        public static Key OfCsi(string p, byte f) => new(Tag.Csi, p: p, f: f);
        public static Key OfSs3(byte f) => new(Tag.Ss3, ss3: f);
        public static Key OfMouse(Mouse m) => new(Tag.Mouse, m: m);
        public static readonly Key Ignored = new(Tag.Ignored);
        public static readonly Key Incomplete = new(Tag.Incomplete);
    }

    /// A mouse report. Coordinates are 0-based cells; wheel events (and the
    /// swipes of phone terminals, which arrive as wheel events) have no release.
    public readonly record struct Mouse(Mouse.Ev Ev_, byte Button, int X, int Y)
    {
        public enum Ev { Press, Release, Drag, Move, WheelUp, WheelDown, Other }

        /// From the button byte (`cb`, already minus 32 in legacy reports),
        /// 1-based coordinates and, for SGR, whether the final was 'm'.
        public static Mouse Decode(uint cb, long x1, long y1, bool released)
        {
            int x = (int)Math.Min(Math.Max(x1 - 1, 0), int.MaxValue);
            int y = (int)Math.Min(Math.Max(y1 - 1, 0), int.MaxValue);
            byte btn = (byte)(cb & 3);
            if ((cb & 64) != 0 && (cb & 128) == 0)
            {
                Ev ev = btn switch
                {
                    0 => Ev.WheelUp,
                    1 => Ev.WheelDown,
                    _ => Ev.Other, // horizontal wheel
                };
                return new Mouse(ev, 0, x, y);
            }
            if ((cb & 128) != 0) return new Mouse(Ev.Other, 0, x, y); // buttons 8-11
            if ((cb & 32) != 0) return new Mouse(btn == 3 ? Ev.Move : Ev.Drag, btn, x, y);
            if (released) return new Mouse(Ev.Release, btn, x, y);
            // legacy reports say "released" with button 3, not which one
            if (btn == 3) return new Mouse(Ev.Release, 0, x, y);
            return new Mouse(Ev.Press, btn, x, y);
        }
    }

    /// "<b;x;y" with final M (press, drag, wheel) or m (release).
    static Mouse? ParseSgrMouse(string pars, byte final)
    {
        if (pars.Length < 2 || pars[0] != '<') return null;
        var parts = pars.Substring(1).Split(';');
        if (parts.Length != 3) return null;
        var v = new uint[3];
        for (int i = 0; i < 3; i++)
        {
            if (B.ParseU32(parts[i]) is not uint x) return null;
            v[i] = x;
        }
        return Mouse.Decode(v[0], v[1], v[2], final == 'm');
    }

    public readonly record struct Parsed(Key Key, int Len);

    /// The next key in `b` (non-empty) and its length in bytes. Complete CSI
    /// and SS3 sequences are one key, so F2 (ESC O Q) is not ESC, O, Q; mouse
    /// reports are one key, so their coordinates are never read as keys.
    public static Parsed ParseKey(ReadOnlySpan<byte> b)
    {
        if (b[0] != 0x1b) return new(Key.OfByte(b[0]), 1);
        if (b.Length == 1) return new(Key.Ignored, 1);
        switch (b[1])
        {
            case (byte)'[':
                {
                    // legacy (X10) mouse: ESC [ M and three bytes, each value + 32
                    if (b.Length >= 3 && b[2] == 'M')
                    {
                        if (b.Length < 6) return new(Key.Incomplete, b.Length);
                        if (b[3] < 32 || b[4] <= 32 || b[5] <= 32) return new(Key.Ignored, 6);
                        return new(Key.OfMouse(Mouse.Decode((uint)(b[3] - 32), b[4] - 32, b[5] - 32, false)), 6);
                    }
                    int i = 2;
                    while (i < b.Length && b[i] >= 0x30 && b[i] <= 0x3f) i++; // parameters
                    int pend = i;
                    while (i < b.Length && b[i] >= 0x20 && b[i] <= 0x2f) i++; // intermediates
                    if (i == b.Length) return new(Key.Incomplete, b.Length);
                    if (b[i] >= 0x40 && b[i] <= 0x7e)
                    {
                        string pars = B.FromBytes(b.Slice(2, pend - 2));
                        if (pars.Length > 0 && pars[0] == '<' && (b[i] == 'M' || b[i] == 'm'))
                        {
                            // a malformed report is dropped whole, never typed
                            if (ParseSgrMouse(pars, b[i]) is Mouse m) return new(Key.OfMouse(m), i + 1);
                            return new(Key.Ignored, i + 1);
                        }
                        return new(Key.OfCsi(pars, b[i]), i + 1);
                    }
                    return new(Key.Ignored, i); // broken: drop what was read
                }
            case (byte)'O':
                {
                    int i = 2;
                    while (i < b.Length && (B.IsDigit((char)b[i]) || b[i] == ';')) i++; // modifiers
                    if (i == b.Length) return new(Key.Incomplete, b.Length);
                    if (b[i] >= 0x40 && b[i] <= 0x7e) return new(Key.OfSs3(i == 2 ? b[i] : (byte)0), i + 1);
                    return new(Key.Ignored, i);
                }
            // ESC ESC [ C (alt+arrow): the second ESC starts the sequence
            case 0x1b: return new(Key.Ignored, 1);
            default: return new(Key.Ignored, 2); // alt+key
        }
    }

    public static Parsed ParseKey(string s) => ParseKey(B.ToBytes(s));

    /// `WxH` for --dump: at most 900x1000 (a row, up to 4 bytes and a 64-byte
    /// SGR per cell, must fit the line buffer); 0x0 is an empty frame.
    public static (int W, int H)? ParseDumpSize(string spec)
    {
        int x = spec.IndexOf('x');
        if (x < 0) return null;
        if (B.ParseU64(spec.Substring(0, x)) is not ulong w) return null;
        if (B.ParseU64(spec.Substring(x + 1)) is not ulong h) return null;
        if (w > 900 || h > 1000) return null;
        return ((int)w, (int)h);
    }

    // ---------------------------------------------------------------- privacy

    /// Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names and
    /// IP addresses ("host 2", tab number); 2 also hides hardware and OS
    /// identity: CPU/GPU models, interface, disk and volume names.
    public static byte Privacy = 0;

    /// The label of the tailnet interface's traffic: "vpn" at privacy 2, which
    /// hides interface names (and so the VPN product).
    public static string VpnLabel() => Privacy >= 2 ? "vpn" : "tailscale";

    /// `real`, or "prefix N" when privacy is at least `level`. `cap`: the
    /// caller's buffer in Zig (the prefix alone when it does not fit).
    public static string Masked(int level, string prefix, long n, string real, int cap = 16)
    {
        if (Privacy < level) return real;
        return Cap(cap, prefix + ZF.D(n), prefix);
    }
}
