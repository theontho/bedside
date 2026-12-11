// Tests of term.zig, ported.
using System;

namespace Vitals.Tests;

public static unsafe class TermTests
{
    static string ReadAll(int fd)
    {
        var buf = new byte[256];
        nint n;
        fixed (byte* p = buf) n = Libc.read(fd, p, buf.Length);
        return B.FromBytes(buf, 0, (int)n);
    }

    [Test]
    public static void TerminalModesMouseOnOnlyOnATerminalAlwaysOffOnLeave()
    {
        int* fds = stackalloc int[2];
        T.Eq(0, Libc.pipe(fds));
        try
        {
            var tm = new Term { FdIn = -1, FdOut = fds[1], Mouse = true };
            tm.EnterTty(true);
            T.Eq(Term.ScreenOn + Term.MouseOn, ReadAll(fds[0]));
            tm.Leave();
            string s = ReadAll(fds[0]);
            T.Eq(Term.MouseOff + Term.ScreenOff, s);
            T.True(s.Contains("\x1b[?1000l") && s.Contains("\x1b[?1002l") && s.Contains("\x1b[?1006l"));
            // a second leave writes nothing
            tm.Leave();
            tm.EnterTty(true);
            T.Eq(Term.ScreenOn + Term.MouseOn, ReadAll(fds[0]));
            tm.Leave();
            T.Eq(Term.MouseOff + Term.ScreenOff, ReadAll(fds[0]));
            tm.EnterTty(false);
            tm.Leave();
            T.Eq(Term.ScreenOn + Term.ScreenOff, ReadAll(fds[0]));
            tm.Mouse = false;
            tm.EnterTty(true);
            tm.Leave();
            T.Eq(Term.ScreenOn + Term.ScreenOff, ReadAll(fds[0]));
        }
        finally
        {
            Libc.close(fds[0]);
            Libc.close(fds[1]);
        }
    }

    [Test]
    public static void ScreenDiffOnlyWritesChanges()
    {
        var s = new Term.Screen();
        s.Resize(10, 2);
        s.Clear();
        s.Text(0, 0, "hello", Term.Style.Bold_, 10);
        int fd;
        fixed (byte* p = Libc.Z("/dev/null")) fd = Libc.open(p, Libc.O_WRONLY, 0);
        try
        {
            int first = s.Flush(fd);
            T.True(first > 20);
            s.Clear();
            s.Text(0, 0, "hello", Term.Style.Bold_, 10);
            T.Eq(0, s.Flush(fd));
            s.Put(9, 1, 0x2588, Term.Style.Fgc(Term.Color.Red));
            int third = s.Flush(fd);
            T.True(third > 0 && third < 30);
        }
        finally { Libc.close(fd); }
    }

    [Test]
    public static void Colour256MappingAndColourSgr()
    {
        T.Eq((byte)16, Term.To256(0, 0, 0));
        T.Eq((byte)231, Term.To256(255, 255, 255));
        T.Eq((byte)196, Term.To256(255, 0, 0));
        T.Eq((byte)46, Term.To256(0, 255, 0));
        T.Eq((byte)244, Term.To256(128, 128, 128));
        var buf = new byte[64];
        var saved = Term.ColorMode_;
        try
        {
            int n = 0;
            Term.ColorMode_ = Term.ColorMode.Truecolor;
            Term.Screen.Sgr(buf, ref n, new Term.Style { Fg = Term.Ink.Rgb(1, 2, 3), Bg = Term.Ink.Idx(236), Bold = true });
            T.Eq("\x1b[0;1;38;2;1;2;3;48;5;236m", B.FromBytes(buf, 0, n));
            n = 0;
            Term.ColorMode_ = Term.ColorMode.X256;
            Term.Screen.Sgr(buf, ref n, new Term.Style { Fg = Term.Ink.Rgb(255, 0, 0) });
            T.Eq("\x1b[0;38;5;196m", B.FromBytes(buf, 0, n));
            n = 0;
            Term.Screen.Sgr(buf, ref n, Term.Style.Fgc(Term.Color.Red));
            T.Eq("\x1b[0;31m", B.FromBytes(buf, 0, n));
            n = 0;
            Term.ColorMode_ = Term.ColorMode.Truecolor;
            Term.Screen.Sgr(buf, ref n, new Term.Style { Fg = Term.Ink.Rgb(255, 255, 255), Bg = Term.Ink.Rgb(255, 255, 255), Bold = true, Dim = true });
            T.True(n <= Term.Screen.MaxSgr);
        }
        finally { Term.ColorMode_ = saved; }
    }

    [Test]
    public static void TextFromOtherHostsInvalidUtf8ShowsFffdNeverPanics()
    {
        var s = new Term.Screen();
        s.Resize(8, 1);
        s.Clear();
        T.Eq(3, s.Text(0, 0, "a\xe2\x82", default, 8));
        T.Eq(2, s.Text(3, 0, "\x80\xc3\xa9", default, 8));
        T.Eq((int)'a', s.Back[0].Ch);
        for (int i = 1; i < 4; i++) T.Eq(0xFFFD, s.Back[i].Ch);
        T.Eq(0xE9, s.Back[4].Ch);
        // overlong, surrogate and too-large sequences are U+FFFD per byte, as Zig
        s.Clear();
        T.Eq(2, s.Text(0, 0, "\xc0\x80", default, 8));
        T.Eq(3, s.Text(0, 0, "\xed\xa0\x80", default, 8));
        T.Eq(0xFFFD, s.Back[0].Ch);
    }

    [Test]
    public static void FlushWritesUnencodableCodePointsAsQuestionMark()
    {
        var s = new Term.Screen();
        s.Resize(2, 1);
        s.Clear();
        s.Put(0, 0, 0xD800, default);
        int fd;
        fixed (byte* p = Libc.Z("/dev/null")) fd = Libc.open(p, Libc.O_WRONLY, 0);
        try { s.Flush(fd); } finally { Libc.close(fd); }
        string o = B.FromBytes(s.Out, 0, 30);
        T.True(o.Contains("m? "), o);
    }
}
