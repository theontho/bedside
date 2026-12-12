// Port of term.zig. Terminal output: a cell grid with front/back buffers;
// each frame writes only changed cells (cursor moves + SGR + UTF-8) in one
// write(). Buffers are sized on resize only.
using System;

namespace Vitals;

/// term.zig: the module class is the `Term` struct (terminal mode), with the
/// module's other types nested.
public sealed unsafe partial class Term
{
    public enum Color : byte { Default = 0, Red, Green, Yellow, Blue, Magenta, Cyan, White }

    /// A colour: the terminal default, one of the 8 ANSI colours, a 256-colour
    /// palette index or 24-bit RGB. A value type (Zig: packed u26).
    public readonly struct Ink : IEquatable<Ink>
    {
        public readonly uint V;
        public readonly Kind Kind_;

        public enum Kind : byte { Default, Ansi, X256, Rgb }

        public Ink(Kind kind, uint v) { Kind_ = kind; V = v & 0xFFFFFF; }

        public static readonly Ink None = default;

        public static Ink Ansi(Color col) => col == Color.Default ? default : new Ink(Kind.Ansi, (uint)col);
        public static Ink Idx(byte i) => new Ink(Kind.X256, i);
        public static Ink Rgb(byte r, byte g, byte b) => new Ink(Kind.Rgb, ((uint)r << 16) | ((uint)g << 8) | b);
        public byte R8() => unchecked((byte)(V >> 16));
        public byte G8() => unchecked((byte)(V >> 8));
        public byte B8() => unchecked((byte)V);

        /// The packed u26 value (v: low 24 bits, kind: top 2).
        public ulong Bits() => V | ((ulong)Kind_ << 24);

        public bool Equals(Ink o) => V == o.V && Kind_ == o.Kind_;
        public override bool Equals(object? o) => o is Ink k && Equals(k);
        public override int GetHashCode() => (int)Bits();
        public static bool operator ==(Ink a, Ink b) => a.Equals(b);
        public static bool operator !=(Ink a, Ink b) => !a.Equals(b);
        public override string ToString() => $"Ink({Kind_},{V:x6})";
    }

    /// A cell style (Zig: packed u64). default(Style) is Zig's `plain`.
    public struct Style : IEquatable<Style>
    {
        public Ink Fg;
        public Ink Bg;
        public bool Bold;
        public bool Dim;

        public static readonly Style Plain = default;
        public static readonly Style Dim_ = new Style { Dim = true };
        public static readonly Style Bold_ = new Style { Bold = true };
        public static Style Fgc(Color col) => new Style { Fg = Term.Ink.Ansi(col) };
        public static Style Ink(Ink k) => new Style { Fg = k };
        public readonly ulong Bits() => Fg.Bits() | (Bg.Bits() << 26) | (Bold ? 1UL << 52 : 0) | (Dim ? 1UL << 53 : 0);

        public readonly bool Equals(Style o) => Bits() == o.Bits();
        public override readonly bool Equals(object? o) => o is Style s && Equals(s);
        public override readonly int GetHashCode() => Bits().GetHashCode();
        public static bool operator ==(Style a, Style b) => a.Bits() == b.Bits();
        public static bool operator !=(Style a, Style b) => a.Bits() != b.Bits();
    }

    /// How RGB inks are written: as 24-bit SGR when the terminal says it can
    /// (COLORTERM=truecolor or 24bit), else mapped to the 256-colour cube.
    public enum ColorMode { Truecolor, X256 }
    public static ColorMode ColorMode_ = ColorMode.X256;

    public static ColorMode DetectColorMode()
    {
        if (Sys.IsWindows) return ColorMode.Truecolor;
        string? ct = Sys.Getenv("COLORTERM");
        if (ct == null) return ColorMode.X256;
        if (ct == "truecolor" || ct == "24bit") return ColorMode.Truecolor;
        return ColorMode.X256;
    }

    /// Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp).
    public static byte To256(byte r, byte g, byte b)
    {
        static int F(byte x)
        {
            if (x < 48) return 0;
            if (x < 115) return 1;
            return (x - 35) / 40;
        }
        static int Lvl(int i) => i == 0 ? 0 : 55 + i * 40;
        static int D(int ar, int ag, int ab, int br, int bg, int bb) =>
            (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb);
        int qr = F(r), qg = F(g), qb = F(b);
        int cube = 16 + 36 * qr + 6 * qg + qb;
        int avg = (int)Z.DivFloor((long)r + g + b, 3);
        int gi = avg > 238 ? 23 : Math.Max(0, (int)Z.DivFloor(avg - 3, 10));
        int gv = 8 + gi * 10;
        int dc = D(r, g, b, Lvl(qr), Lvl(qg), Lvl(qb));
        int dg = D(r, g, b, gv, gv, gv);
        return dg < dc ? (byte)(232 + gi) : (byte)cube;
    }

    /// One screen cell (a value type: lives in the screen arrays).
    public struct Cell
    {
        public int Ch;
        public Style St;
        public Cell(int ch, Style st) { Ch = ch; St = st; }
        public static readonly Cell Empty = new(' ', default);
        internal readonly bool Eql(Cell b) => Ch == b.Ch && St.Bits() == b.St.Bits();
    }

    // ------------------------------------------------------------ UTF-8 (std.unicode)

    /// std.unicode.utf8ByteSequenceLength; 0 for an invalid first byte.
    public static int Utf8SeqLen(char b)
    {
        if (b < 0x80) return 1;
        if ((b & 0xE0) == 0xC0) return 2;
        if ((b & 0xF0) == 0xE0) return 3;
        if ((b & 0xF8) == 0xF0) return 4;
        return 0;
    }

    /// std.unicode.utf8Decode of s[i..i+len]: -1 on any error (continuation,
    /// overlong, surrogate half, too large).
    public static int Utf8Decode(string s, int i, int len)
    {
        int c0 = s[i];
        switch (len)
        {
            case 1: return c0;
            case 2:
                {
                    int c1 = s[i + 1];
                    if ((c1 & 0xC0) != 0x80) return -1;
                    int v = ((c0 & 0x1F) << 6) | (c1 & 0x3F);
                    return v < 0x80 ? -1 : v;
                }
            case 3:
                {
                    int c1 = s[i + 1], c2 = s[i + 2];
                    if ((c1 & 0xC0) != 0x80 || (c2 & 0xC0) != 0x80) return -1;
                    int v = ((c0 & 0x0F) << 12) | ((c1 & 0x3F) << 6) | (c2 & 0x3F);
                    if (v < 0x800) return -1;
                    if (v >= 0xD800 && v <= 0xDFFF) return -1;
                    return v;
                }
            case 4:
                {
                    int c1 = s[i + 1], c2 = s[i + 2], c3 = s[i + 3];
                    if ((c1 & 0xC0) != 0x80 || (c2 & 0xC0) != 0x80 || (c3 & 0xC0) != 0x80) return -1;
                    int v = ((c0 & 0x07) << 18) | ((c1 & 0x3F) << 12) | ((c2 & 0x3F) << 6) | (c3 & 0x3F);
                    if (v < 0x10000 || v > 0x10FFFF) return -1;
                    return v;
                }
        }
        return -1;
    }

    /// std.unicode.utf8Encode into buf at p; returns bytes written, or 0 when
    /// the code point cannot be encoded (surrogate half, too large).
    public static int Utf8Encode(int cp, byte[] buf, int p)
    {
        if (cp < 0) return 0;
        if (cp < 0x80) { buf[p] = (byte)cp; return 1; }
        if (cp < 0x800)
        {
            buf[p] = (byte)(0xC0 | (cp >> 6));
            buf[p + 1] = (byte)(0x80 | (cp & 0x3F));
            return 2;
        }
        if (cp < 0x10000)
        {
            if (cp >= 0xD800 && cp <= 0xDFFF) return 0;
            buf[p] = (byte)(0xE0 | (cp >> 12));
            buf[p + 1] = (byte)(0x80 | ((cp >> 6) & 0x3F));
            buf[p + 2] = (byte)(0x80 | (cp & 0x3F));
            return 3;
        }
        if (cp <= 0x10FFFF)
        {
            buf[p] = (byte)(0xF0 | (cp >> 18));
            buf[p + 1] = (byte)(0x80 | ((cp >> 12) & 0x3F));
            buf[p + 2] = (byte)(0x80 | ((cp >> 6) & 0x3F));
            buf[p + 3] = (byte)(0x80 | (cp & 0x3F));
            return 4;
        }
        return 0;
    }

    /// A code point as a byte string (its UTF-8 bytes; "" if not encodable).
    public static string CpStr(int cp)
    {
        var b = new byte[4];
        int n = Utf8Encode(cp, b, 0);
        return B.FromBytes(b, 0, n);
    }

    // ------------------------------------------------------------ screen

    public sealed class Screen
    {
        public int W;
        public int H;
        public Cell[] Back = Array.Empty<Cell>();
        public Cell[] Front = Array.Empty<Cell>();
        public byte[] Out = Array.Empty<byte>();
        public bool Full = true;
        /// Writes that fell outside the screen (clipped); layout tests expect 0.
        public int Clipped;

        public void Resize(int w, int h)
        {
            if (w == W && h == H) return;
            Back = NewCells(checked(w * h));
            Front = NewCells(w * h);
            // worst case per cell: cursor move (12) + SGR (max_sgr) + 4 bytes UTF-8
            Out = new byte[checked(w * h * (12 + MaxSgr + 4) + 64)];
            W = w;
            H = h;
            Full = true;
        }

        static Cell[] NewCells(int n)
        {
            var a = new Cell[n];
            a.AsSpan().Fill(Cell.Empty);
            return a;
        }

        /// A grid that is drawn into but never flushed (the host view's page
        /// taller than the window): no front buffer, no output buffer.
        public void ResizeGrid(int w, int h)
        {
            if (w == W && h == H) return;
            Back = NewCells(checked(w * h));
            W = w;
            H = h;
        }

        public void Clear() => Back.AsSpan().Fill(Cell.Empty);

        public void Put(int x, int y, int ch, Style st)
        {
            if (x >= W || y >= H)
            {
                Clipped++;
                return;
            }
            Back[y * W + x] = new Cell(ch, st);
        }

        /// Write text at (x, y), clipped at `maxw` cells; returns cells used.
        public int Text(int x, int y, string str, Style st, int maxw)
        {
            int n = 0;
            int i = 0;
            // text from other hosts may be invalid UTF-8: each bad byte is U+FFFD
            while (i < str.Length)
            {
                if (n >= maxw) break;
                int cp = 0xFFFD;
                int l = 1;
                int sl = Utf8SeqLen(str[i]);
                if (sl > 0 && i + sl <= str.Length)
                {
                    int d = Utf8Decode(str, i, sl);
                    if (d >= 0)
                    {
                        cp = d;
                        l = sl;
                    }
                }
                Put(x + n, y, cp, st);
                n++;
                i += l;
            }
            return n;
        }

        public void Repeat(int x, int y, int ch, int n, Style st)
        {
            for (int i = 0; i < n; i++) Put(x + i, y, ch, st);
        }

        static void Add(byte[] t, ref int k, string v)
        {
            for (int i = 0; i < v.Length; i++) t[k + i] = (byte)v[i];
            k += v.Length;
        }

        /// Decimal digits of v straight into t.
        static void AddU(byte[] t, ref int k, uint v)
        {
            int n = 1;
            for (uint x = v; x >= 10; x /= 10) n++;
            for (int i = n - 1; i >= 0; i--)
            {
                t[k + i] = (byte)('0' + v % 10);
                v /= 10;
            }
            k += n;
        }

        static readonly string[] fgs = { "", ";31", ";32", ";33", ";34", ";35", ";36", ";37" };
        static readonly string[] bgs = { "", ";41", ";42", ";43", ";44", ";45", ";46", ";47" };

        static void InkSgr(byte[] t, ref int k, Ink ink, bool bg)
        {
            switch (ink.Kind_)
            {
                case Ink.Kind.Default: break;
                case Ink.Kind.Ansi:
                    Add(t, ref k, (bg ? bgs : fgs)[ink.V & 7]);
                    break;
                case Ink.Kind.X256:
                    Add(t, ref k, bg ? ";48;5;" : ";38;5;");
                    AddU(t, ref k, (uint)(ink.V & 0xff));
                    break;
                case Ink.Kind.Rgb:
                    if (ColorMode_ == ColorMode.Truecolor)
                    {
                        Add(t, ref k, bg ? ";48;2;" : ";38;2;");
                        AddU(t, ref k, (uint)ink.R8());
                        t[k++] = (byte)';';
                        AddU(t, ref k, (uint)ink.G8());
                        t[k++] = (byte)';';
                        AddU(t, ref k, (uint)ink.B8());
                    }
                    else
                    {
                        Add(t, ref k, bg ? ";48;5;" : ";38;5;");
                        AddU(t, ref k, (uint)To256(ink.R8(), ink.G8(), ink.B8()));
                    }
                    break;
            }
        }

        /// Longest SGR sequence: "\x1b[0;1;2;38;2;255;255;255;48;2;255;255;255m".
        public const int MaxSgr = 48;

        public static void Sgr(byte[] buf, ref int pos, Style st)
        {
            // (Zig builds it in a 64-byte scratch buffer first: same bytes)
            Add(buf, ref pos, "\x1b[0");
            if (st.Bold) Add(buf, ref pos, ";1");
            if (st.Dim) Add(buf, ref pos, ";2");
            InkSgr(buf, ref pos, st.Fg, false);
            InkSgr(buf, ref pos, st.Bg, true);
            Add(buf, ref pos, "m");
        }

        /// Emit changed cells and swap. Returns bytes written.
        public int Flush(int fd)
        {
            int p = 0;
            byte[] o = Out;
            if (Full) Add(o, ref p, "\x1b[0m\x1b[2J");
            bool haveSt = false;
            ulong curSt = 0;
            int cx = int.MaxValue, cy = int.MaxValue;
            for (int y = 0; y < H; y++)
            {
                for (int x = 0; x < W; x++)
                {
                    int i = y * W + x;
                    Cell b = Back[i];
                    if (!Full && b.Eql(Front[i])) continue;
                    if (cy != y || cx != x)
                    {
                        Add(o, ref p, "\x1b[");
                        AddU(o, ref p, (uint)(y + 1));
                        o[p++] = (byte)';';
                        AddU(o, ref p, (uint)(x + 1));
                        o[p++] = (byte)'H';
                    }
                    ulong bits = b.St.Bits();
                    if (!haveSt || curSt != bits)
                    {
                        Sgr(o, ref p, b.St);
                        curSt = bits;
                        haveSt = true;
                    }
                    int e = Utf8Encode(b.Ch, o, p);
                    if (e == 0)
                    {
                        o[p] = (byte)'?';
                        e = 1;
                    }
                    p += e;
                    cx = x + 1;
                    cy = y;
                }
            }
            if (p > 0)
            {
                Add(o, ref p, "\x1b[0m");
                try { Sys.WriteAll(fd, o.AsSpan(0, p)); } catch (ZErr) { }
            }
            Array.Copy(Back, Front, Back.Length);
            Full = false;
            return p;
        }
    }

    // ------------------------------------------------------------ terminal mode

    /// Mouse reporting: button presses and releases (1000), motion while a
    /// button is held (1002, touch drags), SGR coordinates (1006).
    public const string MouseOn = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
    public const string MouseOff = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
    internal const string ScreenOn = "\x1b[?1049h\x1b[?25l";
    internal const string ScreenOff = "\x1b[0m\x1b[?25h\x1b[?1049l";

    // struct termios, per OS: macOS tcflag_t is 8 bytes (iflag oflag cflag
    // lflag, then cc[20]); Linux 4 bytes (4 flags, c_line, cc[32]).
    const int TermiosSize = 256;
    static readonly bool mac = OperatingSystem.IsMacOS();
    static readonly int lflagOff = mac ? 24 : 12;
    static readonly int ccOff = mac ? 32 : 17;
    static readonly ulong ICANON = mac ? 0x100UL : 0x2UL;
    const ulong ECHO = 0x8;
    static readonly int VMIN = mac ? 16 : 6;
    static readonly int VTIME = mac ? 17 : 5;
    const int TCSAFLUSH = 2;

    public int FdIn = 0;
    public int FdOut = 1;
    /// the terminal's mode before enter (restored by leave): an opaque termios
    public byte[]? Saved;
    /// mouse reporting wanted
    public bool Mouse;
    /// mouse reporting is on now (leave turns it off)
    public bool MouseActive;
    /// in the alternate screen with the raw mode set
    public bool Active;

    public void Enter()
    {
        if (Sys.IsWindows)
        {
            Win.Console.Enter();
            EnterTty(Win.Console.IsTty(FdOut));
            return;
        }
        if (Libc.isatty(FdIn) != 0)
        {
            var tio = new byte[TermiosSize];
            fixed (byte* p = tio)
                if (Libc.tcgetattr(FdIn, p) == 0) Saved = tio;
        }
        EnterTty(Libc.isatty(FdOut) != 0);
    }

    /// Raw mode, alternate screen, hidden cursor and (on a terminal, when
    /// wanted) mouse reporting. Also used on SIGCONT.
    public void EnterTty(bool outTty)
    {
        if (!Sys.IsWindows && Saved is byte[] s0)
        {
            var tio = (byte[])s0.Clone();
            fixed (byte* p = tio)
            {
                if (mac)
                {
                    ulong* lf = (ulong*)(p + lflagOff);
                    *lf &= ~(ICANON | ECHO);
                }
                else
                {
                    uint* lf = (uint*)(p + lflagOff);
                    *lf &= ~(uint)(ICANON | ECHO);
                }
                p[ccOff + VMIN] = 1;
                p[ccOff + VTIME] = 0;
                Libc.tcsetattr(FdIn, TCSAFLUSH, p);
            }
        }
        string b = ScreenOn;
        MouseActive = Mouse && outTty;
        if (MouseActive) b += MouseOn;
        Active = true;
        try { Sys.WriteAll(FdOut, b); } catch (ZErr) { }
    }

    /// Undo enter: mouse reporting off first, then the main screen, the
    /// cursor and the saved mode.
    public void Leave()
    {
        if (!Active) return;
        string b = "";
        if (MouseActive) b = MouseOff;
        b += ScreenOff;
        try { Sys.WriteAll(FdOut, b); } catch (ZErr) { }
        MouseActive = false;
        Active = false;
        if (Sys.IsWindows)
        {
            Win.Console.Leave();
            return;
        }
        if (Saved is byte[] tio)
            fixed (byte* p = tio) Libc.tcsetattr(FdIn, TCSAFLUSH, p);
    }

    /// {columns, rows}; 80x24 when unknown.
    public int[] Size()
    {
        if (Sys.IsWindows) return Win.Console.Size() ?? new int[] { 80, 24 };
        ushort* ws = stackalloc ushort[4];
        if (Libc.ioctl(FdOut, Libc.TIOCGWINSZ, ws) == 0 && ws[1] > 0 && ws[0] > 0)
            return new int[] { ws[1], ws[0] };
        return new int[] { 80, 24 };
    }
}
