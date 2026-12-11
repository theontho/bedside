// Tests of tui.zig (TUI helpers, layout, hints, keys, mouse, status, reconnect).
using System;
using Vitals;

namespace Vitals.Tests;

public static unsafe class TuiTests
{
    static string Row(Term.Screen s, int y)
    {
        var sb = new System.Text.StringBuilder();
        for (int x = 0; x < s.W; x++) sb.Append(Tui.Utf8Encode(s.Back[y * s.W + x].Ch));
        return sb.ToString();
    }

    [Test]
    public static void UcutCutsOnCodepoints()
    {
        T.Eq("ab", Tui.Ucut("abc", 2));
        T.Eq(B.U("€€"), Tui.Ucut(B.U("€€€"), 2));
        T.Eq(B.U("€"), Tui.Ucut(B.U("€"), 9));
        T.Eq("a", Tui.Ucut("a\xe2\x82", 3)); // a sequence cut short is dropped
    }

    [Test]
    public static void UlenCountsValidUtf8OnlyElseBytes()
    {
        T.Eq(3, Tui.Ulen(B.U("a€b")));
        T.Eq(3, Tui.Ulen("a\xe2\x82")); // invalid: bytes
        T.Eq(2, Tui.Ulen("\xc0\x80")); // overlong: bytes
    }

    [Test]
    public static void ZoomModeRejectsLevelsPastTheLast()
    {
        T.Eq<Tui.Mode?>(Tui.Mode.Mo1, Tui.ZoomMode(4));
        T.Eq<Tui.Mode?>(Tui.Mode.Live, Tui.ZoomMode(0));
        T.Eq<Tui.Mode?>(null, Tui.ZoomMode(5));
        T.Eq<Tui.Mode?>(null, Tui.ZoomMode(255));
    }

    [Test]
    public static void LayoutStaysPutWhenPanelHeightsFluctuate()
    {
        int frame = 0;
        int Measure(int gh, int[] output)
        {
            int[] a = { 10, 10, 5, 5 }, b = { 10, 9, 5, 5 };
            var src = frame % 2 == 0 ? a : b;
            for (int i = 0; i < src.Length; i++) output[i] = src[i] + gh;
            return src.Length;
        }
        var l = new Tui.Layout();
        var h = new int[16];
        var key = new Tui.LayoutKey(W: 160, H: 50, Np: 4);
        l.Plan(key, 50, 2, Measure, h);
        var side0 = (byte[])l.Side.Clone();
        int gh0 = l.Gh;
        frame = 1;
        var fresh = new Tui.Layout();
        fresh.Plan(key, 50, 2, Measure, h);
        T.False(side0.AsSpan(0, 4).SequenceEqual(fresh.Side.AsSpan(0, 4)), "fresh plan differs");
        for (int i = 0; i < 20; i++)
        {
            frame = i;
            l.Plan(key, 50, 2, Measure, h);
            T.SeqEq(side0[..4], l.Side[..4]);
            T.Eq(gh0, l.Gh);
        }
        l.Plan(key, 2 + 15 + 2 * gh0 - 2, 2, Measure, h);
        T.SeqEq(side0[..4], l.Side[..4]);
        T.True(l.Gh < gh0);
        l.Plan(new Tui.LayoutKey(W: 100, H: 50, Np: 4), 50, 2, Measure, h);
        T.Eq(100, l.Key.W);
    }

    [Test]
    public static void HintLineClickableHintsPinnedScrollCounts()
    {
        var s = new Term.Screen();
        s.Resize(30, 1);
        s.Clear();
        var hits = new Tui.Hits();
        var segs = new[]
        {
            new Tui.Hint("q quits"),
            new Tui.Hint("b classic", Tui.Act.Key('b')),
            new Tui.Hint("p privacy", Tui.Act.Key('p')),
            new Tui.Hint(B.U("▼ 5 more"), Tui.Act.Nav(Tui.Nav.PageDown)),
        };
        Tui.HintLine(s, 0, 30, segs, 3, hits);
        string line = Row(s, 0);
        T.True(line.EndsWith(B.U("▼ 5 more"), StringComparison.Ordinal), "ends with more");
        T.True(line.StartsWith(B.U("q quits · b classic   ▼"), StringComparison.Ordinal), "start: " + line);
        T.False(hits.Has(Tui.Act.Key('p')));
        T.Eq<Tui.Act?>(Tui.Act.Key('b'), hits.At(10, 0));
        T.Eq<Tui.Act?>(Tui.Act.Nav(Tui.Nav.PageDown), hits.At(29, 0));
        T.Eq<Tui.Act?>(null, hits.At(0, 0));
        var h2 = new Tui.Hits { Dy = 10, ClipH = 5 };
        T.True(h2.Add(0, 8, 10, 4, Tui.Act.Procs));
        T.False(h2.Add(0, 20, 10, 4, Tui.Act.Key('c')));
        T.Eq(1, h2.N);
        T.Eq<Tui.Act?>(Tui.Act.Procs, h2.At(3, 1));
        T.Eq<Tui.Act?>(null, h2.At(3, 2));
    }

    [Test]
    public static void ParseDumpSize()
    {
        T.Eq<(int, int)?>((120, 40), Tui.ParseDumpSize("120x40"));
        T.Eq<(int, int)?>((0, 0), Tui.ParseDumpSize("0x0"));
        foreach (var b in new[] { "x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001" })
            T.Eq<(int, int)?>(null, Tui.ParseDumpSize(b), b);
    }

    [Test]
    public static void EscapeSequencesAreParsedWhole()
    {
        T.Eq((byte)'Q', Tui.ParseKey("\x1bOQ").Key.Ss3);
        T.Eq(3, Tui.ParseKey("\x1bOQq").Len);
        var sr = Tui.ParseKey("\x1b[1;2Cx");
        T.Eq(6, sr.Len);
        T.Eq("1;2", sr.Key.Params);
        T.Eq((byte)'C', sr.Key.Final);
        T.Eq(5, Tui.ParseKey("\x1b[15~").Len);
        T.Eq(Tui.Key.Tag.Incomplete, Tui.ParseKey("\x1b[1;").Key.Kind);
        T.Eq(Tui.Key.Tag.Incomplete, Tui.ParseKey("\x1bO").Key.Kind);
        T.Eq(2, Tui.ParseKey("\x1bq").Len);
        T.Eq(1, Tui.ParseKey("\x1b\x1b[C").Len);
        T.Eq((byte)'q', Tui.ParseKey("q").Key.Byte);
    }

    static Tui.App Fake(bool mac = false)
    {
        var cfg = new Config();
        return Btop.FakeApp(cfg, mac);
    }

    [Test]
    public static void F1F2AndModifiedArrowsAreNotReadAsTheirBytes()
    {
        var app = Fake();
        app.Hosts.Add(new Config.Host("two", "/nonexistent-2"));
        app.Hosts.Add(new Config.Host("five", "/nonexistent-5"));
        byte priv0 = Tui.Privacy;
        try
        {
            foreach (var seq in new[] { "\x1bOP", "\x1bOQ", "\x1bOS", "\x1b[1;2C", "\x1b[1;5C", "\x1b[15~", "\x1b[2~", "\x1b[1;2D" })
            {
                app.OnKeys(seq);
                T.Eq(priv0, Tui.Privacy);
                T.False(Tui.QuitFlag);
                T.Eq(0, app.HostI);
                T.Eq(Tui.Mode.Live, app.Mode);
                T.False(app.NetSync);
            }
            app.OnKeys("\x1b[1;");
            app.OnKeys("2Q");
            T.False(Tui.QuitFlag);
            T.Eq(priv0, Tui.Privacy);
            app.OnKeys("\x1b[D");
            T.Eq(Tui.Mode.H1, app.Mode);
            app.Mode = Tui.Mode.Live;
            app.OnKeys("\x1bOD");
            T.Eq(Tui.Mode.H1, app.Mode);
            app.OnKeys("q");
            T.True(Tui.QuitFlag);
        }
        finally
        {
            Tui.Privacy = priv0;
            Tui.QuitFlag = false;
            app.Close();
        }
    }

    [Test]
    public static void LongStatusIsCutWithAnEllipsis()
    {
        var app = Fake();
        string addr = "/private/var/folders/xy/" + B.Repeat("d", 120) + "/T/vitals-parity/host-unknown/vitals.sock";
        app.SetStatus("cannot connect to nope (" + addr + "); retrying in 1s (r now)");
        string msg = app.Status;
        T.True(msg.StartsWith("cannot connect to nope (/private", StringComparison.Ordinal));
        T.True(msg.EndsWith("retrying in 1s (r now)", StringComparison.Ordinal));
        app.SetStatus("cannot connect to " + B.Repeat(B.U("€"), 300));
        string m2 = app.Status;
        T.True(m2.Length <= Tui.StatusMax && m2.Length > Tui.StatusMax - 6, "len " + m2.Length);
        T.True(m2.EndsWith(B.U("€…"), StringComparison.Ordinal));
        T.Eq(Tui.Ulen(m2), B.CodepointCount(m2)); // valid UTF-8
    }

    [Test]
    public static void AfterAReconnectTheStatusSaysSoUntilDataArrives()
    {
        var app = Fake();
        string path = "/tmp/vitals-test-stall-" + Libc.getpid() + ".sock";
        Sys.Unlink(path);
        var sa = Proto.UnixAddr(path);
        int lfd = Libc.socket(Libc.AF_UNIX, Libc.SOCK_STREAM, 0);
        try
        {
            fixed (byte* p = sa) T.Eq(0, Libc.bind(lfd, p, (uint)sa.Length));
            T.Eq(0, Libc.listen(lfd, 4));
            app.Hosts[0] = new Config.Host("local", path);
            app.Loaded = 0;
            app.HaveData = true;
            app.ConnLost("went silent");
            app.ConnectHost();
            T.True(app.Conn != null);
            T.True(app.Status.Contains("waiting for data", StringComparison.Ordinal), app.Status);
            var lb = new byte[10];
            System.Buffers.Binary.BinaryPrimitives.WriteInt64LittleEndian(lb, 1_800_000_000);
            app.OnLive(lb);
            T.Eq(0, app.StatusLen);
            app.SetStatus("x");
            app.Loaded = 1;
            app.ConnectHost();
            T.Eq(0, app.StatusLen);
        }
        finally
        {
            app.Close();
            Sys.Close(lfd);
            Sys.Unlink(path);
        }
    }

    [Test]
    public static void ScrollingBackStopsAtTheLongestRetention()
    {
        var app = Fake();
        app.Mode = Tui.Mode.Mo1;
        for (int i = 0; i < 1000; i++) app.Scroll(1);
        T.Eq(app.Cfg.Tiers.M15.Retention, app.Offset);
        app.Scroll(-1);
        T.True(app.Offset < app.Cfg.Tiers.M15.Retention);
        for (int i = 0; i < 1000; i++) app.Scroll(-1);
        T.Eq(0L, app.Offset);
    }

    static Tui.Mouse M(string s) => Tui.ParseKey(s).Key.Mouse;

    [Test]
    public static void MouseReportsSgrAndLegacy()
    {
        var p = Tui.ParseKey("\x1b[<0;12;5Mq");
        T.Eq(10, p.Len);
        T.Eq(new Tui.Mouse(Tui.Mouse.Ev.Press, 0, 11, 4), p.Key.Mouse);
        T.Eq(new Tui.Mouse(Tui.Mouse.Ev.Release, 0, 11, 4), M("\x1b[<0;12;5m"));
        T.Eq(Tui.Mouse.Ev.WheelUp, M("\x1b[<64;1;1M").Ev_);
        T.Eq(Tui.Mouse.Ev.WheelDown, M("\x1b[<65;1;1M").Ev_);
        T.Eq(Tui.Mouse.Ev.WheelDown, M("\x1b[<69;1;1M").Ev_);
        T.Eq(new Tui.Mouse(Tui.Mouse.Ev.Drag, 0, 2, 7), M("\x1b[<32;3;8M"));
        T.Eq(Tui.Mouse.Ev.Release, M("\x1b[<2;3;8m").Ev_);
        T.Eq(new Tui.Mouse(Tui.Mouse.Ev.Press, 0, 299, 249), M("\x1b[<0;300;250M"));
        foreach (var b in new[] { "\x1b[<0;1M", "\x1b[<0;1;2;3M", "\x1b[<;1;1M", "\x1b[<99999999999;1;1M" })
        {
            var r = Tui.ParseKey(b);
            T.Eq(Tui.Key.Tag.Ignored, r.Key.Kind, b);
            T.Eq(b.Length, r.Len);
        }
        T.Eq(Tui.Key.Tag.Incomplete, Tui.ParseKey("\x1b[<0;12").Key.Kind);
        var x = Tui.ParseKey("\x1b[M" + (char)32 + (char)(32 + 10) + (char)(32 + 5) + "z");
        T.Eq(6, x.Len);
        T.Eq(new Tui.Mouse(Tui.Mouse.Ev.Press, 0, 9, 4), x.Key.Mouse);
        T.Eq(Tui.Mouse.Ev.Release, M("\x1b[M" + (char)35 + (char)33 + (char)33).Ev_);
        T.Eq(Tui.Mouse.Ev.WheelDown, M("\x1b[M" + (char)97 + (char)33 + (char)33).Ev_);
        T.Eq(Tui.Key.Tag.Incomplete, Tui.ParseKey("\x1b[M" + (char)32).Key.Kind);
        T.Eq(Tui.Key.Tag.Incomplete, Tui.ParseKey("\x1b[M").Key.Kind);
    }

    [Test]
    public static void MouseReportsNeverActAsKeys()
    {
        var app = Fake();
        app.Hosts.Add(new Config.Host("two", "/nonexistent-2"));
        byte priv0 = Tui.Privacy;
        try
        {
            app.Scr.Resize(120, 40);
            app.Draw();
            string rep = "\x1b[<65;21;13M";
            for (int cut = 1; cut < rep.Length; cut++)
            {
                app.OnKeys(rep[..cut]);
                app.OnKeys(rep[cut..]);
                T.Eq(0, app.KeyPendLen);
            }
            string leg = "\x1b[Mq2p";
            for (int cut = 1; cut < leg.Length; cut++)
            {
                app.OnKeys(leg[..cut]);
                app.OnKeys(leg[cut..]);
            }
            var burst = new byte[Tui.ReadMax];
            var rb = B.ToBytes(rep);
            int n = 0;
            while (n + rb.Length <= burst.Length)
            {
                rb.CopyTo(burst, n);
                n += rb.Length;
            }
            for (int i = n; i < burst.Length; i++) burst[i] = (byte)'x';
            burst[^1] = 0x1b;
            app.OnKeys(burst);
            T.Eq(1, app.KeyPendLen);
            app.OnKeys(rep[1..]);
            T.Eq(0, app.KeyPendLen);
            T.False(Tui.QuitFlag);
            T.Eq(priv0, Tui.Privacy);
            T.Eq(0, app.HostI);
            app.OnKeys("\x1b");
            T.Eq(1, app.KeyPendLen);
            app.KeyPendNs = Z.SatSubU(app.KeyPendNs, 2 * Tui.EscJoinNs);
            app.OnKeys("p");
            T.Eq((byte)((priv0 + 1) % 3), Tui.Privacy);
        }
        finally
        {
            Tui.Privacy = priv0;
            Tui.QuitFlag = false;
            app.Close();
        }
    }

    static bool Click(Tui.App app, int x, int y)
    {
        bool changed = app.OnKeys("\x1b[<0;" + (x + 1) + ";" + (y + 1) + "M");
        changed = app.OnKeys("\x1b[<0;" + (x + 1) + ";" + (y + 1) + "m") || changed;
        app.Draw();
        return changed;
    }

    static Tui.Hit? HitOf(Tui.App app, Tui.Act a)
    {
        for (int i = 0; i < app.Hits.N; i++) if (app.Hits.Items[i].Act == a) return app.Hits.Items[i];
        return null;
    }

    [Test]
    public static void ClicksSortTagsFooterKeysDragsDoNotClick()
    {
        var app = Fake(true);
        Btop.FakePanels(app);
        byte priv0 = Tui.Privacy;
        try
        {
            app.Scr.Resize(200, 55);
            app.Draw();
            var m = HitOf(app, Tui.Act.Key('m')) ?? throw new TestFailure("no sort tag");
            T.True(m.Y < app.Scr.H - 1);
            T.True(Click(app, m.X + 1, m.Y));
            T.Eq(Procs.Key.Mem, app.Pv.Key);
            var ph = HitOf(app, Tui.Act.Key('p')) ?? throw new TestFailure("no privacy hint");
            T.Eq(app.Scr.H - 1, ph.Y);
            T.True(Click(app, ph.X, ph.Y));
            T.Eq((byte)((priv0 + 1) % 3), Tui.Privacy);
            var bh = HitOf(app, Tui.Act.Key('b')) ?? throw new TestFailure("no style hint");
            app.OnKeys("\x1b[<0;1;1M");
            app.OnKeys($"\x1b[<0;{bh.X + 1};{bh.Y + 1}M\x1b[<32;{bh.X + 1};{bh.Y}M\x1b[<0;{bh.X + 1};{bh.Y + 1}m");
            T.Eq(Tui.Style_.Btop, app.Style);
            app.OnKeys($"\x1b[<0;{bh.X + 1};{bh.Y + 1}M\x1b[<0;{ph.X + 1};{ph.Y + 1}m");
            T.Eq(Tui.Style_.Btop, app.Style);
            T.True(Click(app, bh.X, bh.Y));
            T.Eq(Tui.Style_.Classic, app.Style);
            T.False(Click(app, 0, app.Scr.H - 1));
            T.False(Tui.QuitFlag);
            T.False(Click(app, app.Scr.W / 2, app.Scr.H / 2));
            var bh2 = HitOf(app, Tui.Act.Key('b')) ?? throw new TestFailure("no style hint");
            app.OnKeys($"\x1b[<2;{bh2.X + 1};{bh2.Y + 1}M\x1b[<2;{bh2.X + 1};{bh2.Y + 1}m");
            T.Eq(Tui.Style_.Classic, app.Style);
        }
        finally
        {
            Tui.Privacy = priv0;
            Tui.QuitFlag = false;
            app.Close();
        }
    }

    [Test]
    public static void FleetClickOpensHostWheelAndKeysScrollByRows()
    {
        var app = Fake();
        try
        {
            for (int i = 1; i < 30; i++) app.Hosts.Add(new Config.Host("h" + i, "/nonexistent-h"));
            var f = new Fleet(app.Hosts);
            app.Fleet = f;
            app.ShowFleet = true;
            app.Scr.Resize(80, 24);
            app.Draw();
            T.True(f.Grid_.Scrolls());
            T.Eq(0, f.Scroll);
            app.OnKeys("\x1b[<65;10;10M");
            T.Eq(1, f.Scroll);
            app.OnKeys("\x1b[B");
            T.Eq(2, f.Scroll);
            app.OnKeys("\x1b[6~");
            T.Eq(2 + f.Grid_.Vis - 1, f.Scroll);
            app.OnKeys("\x1b[F");
            T.Eq(f.Grid_.MaxFirst(), f.Scroll);
            T.False(app.OnKeys("\x1b[<65;10;10M"));
            app.OnKeys("\x1b[H");
            T.Eq(0, f.Scroll);
            int rh = f.Grid_.RowH(0);
            app.OnKeys($"\x1b[<0;5;{rh + 2}M\x1b[<32;5;2M\x1b[<0;5;2m");
            T.Eq(1, f.Scroll);
            T.True(app.ShowFleet);
            app.Draw();
            var more = HitOf(app, Tui.Act.Nav(Tui.Nav.PageDown)) ?? throw new TestFailure("no more count");
            T.True(Click(app, more.X, more.Y));
            T.Eq(1 + f.Grid_.Vis - 1, f.Scroll);
            app.OnKeys("\x1b[F");
            app.Draw();
            int last = app.Hosts.Count - 1;
            var card = HitOf(app, Tui.Act.Host(last)) ?? throw new TestFailure("no card");
            T.True(Click(app, card.X + 2, card.Y + 1));
            T.False(app.ShowFleet);
            T.Eq(last, app.HostI);
        }
        finally { app.Close(); }
    }

    [Test]
    public static void HostViewNarrowWindowScrollsThePage()
    {
        var app = Fake(true);
        Btop.FakePanels(app);
        try
        {
            foreach (var (w, h) in new[] { (40, 80), (50, 100), (200, 55), (120, 40), (100, 30) })
            {
                app.Scr.Resize(w, h);
                app.Draw();
                T.Eq(0, app.Vmax, $"{w}x{h}");
                T.False(app.OnKeys("\x1b[H"));
                T.False(app.OnKeys("\x1b[1;2B"));
            }
            app.Scr.Resize(60, 40);
            app.Vscroll = 0;
            app.Draw();
            T.True(app.Vmax > 0);
            T.Eq(39, app.Vpage);
            string foot = Row(app.Scr, 39);
            T.True(foot.Contains(B.U("▼"), StringComparison.Ordinal) && !foot.Contains(B.U("▲"), StringComparison.Ordinal));
            T.True(app.OnKeys("\x1b[<65;5;3M"));
            T.Eq(3, app.Vscroll);
            T.True(app.OnKeys("\x1b[<64;5;3M"));
            T.Eq(0, app.Vscroll);
            T.False(app.OnKeys("\x1b[<64;5;3M"));
            app.OnKeys("\x1b[F");
            T.Eq(app.Vmax, app.Vscroll);
            app.Draw();
            string foot2 = Row(app.Scr, 39);
            T.True(foot2.Contains(B.U("▲"), StringComparison.Ordinal) && !foot2.Contains(B.U("▼"), StringComparison.Ordinal));
            app.OnKeys("\x1b[H");
            T.Eq(0, app.Vscroll);
            app.OnKeys("\x1b[1;2B");
            T.Eq(1, app.Vscroll);
            app.OnKeys("\x1b[6;2~");
            T.Eq(Math.Min(1 + 38, app.Vmax), app.Vscroll);
            app.OnKeys("\x1b[H");
            app.Draw();
            T.False(app.ProcsOnScreen);
            app.OnKeys("\x1b[B");
            T.Eq(1, app.Vscroll);
            T.Eq(0, app.Pv.Scroll);
            app.OnKeys("\x1b[F");
            app.Draw();
            T.True(app.ProcsOnScreen);
            var pr = HitOf(app, Tui.Act.Procs) ?? throw new TestFailure("no procs");
            T.True(app.OnKeys($"\x1b[<65;{pr.X + 3};{pr.Y + 2}M"));
            T.Eq(3, app.Pv.Scroll);
            T.Eq(app.Vmax, app.Vscroll);
            app.OnKeys("\x1b[B");
            T.Eq(4, app.Pv.Scroll);
            app.OnKeys("\x1b[A\x1b[A\x1b[A\x1b[A");
            T.Eq(0, app.Pv.Scroll);
            T.Eq(app.Vmax, app.Vscroll);
            app.OnKeys("\x1b[A");
            T.Eq(app.Vmax - 1, app.Vscroll);
            app.OnKeys("\x1b[H");
            app.Draw();
            T.True(HitOf(app, Tui.Act.Key('m')) == null);
            var tm = new Term { FdIn = -1, FdOut = -1, Mouse = false };
            tm.EnterTty(true);
            T.False(tm.MouseActive);
        }
        finally { app.Close(); }
    }

    [Test]
    public static void HostileFramesNeverCrashTheHandlers()
    {
        // OnDirectory/OnLive/OnResult on cut payloads: ZErr only, never a crash
        var app = Fake();
        var b = new Codec.Buf();
        b.U32(1);
        b.U16(3);
        foreach (var n in new[] { "cpu", "d.u", "n.rx" }) { Proto.Str16(b, n); b.U32(0); }
        var full = b.ToArray();
        for (int cut = 0; cut <= full.Length; cut++)
        {
            try { app.OnDirectory(full[..cut]); } catch (ZErr) { }
            if (cut >= 6) T.True(app.Dir.Names.Length <= 3, "names after a cut directory");
        }
        var lb = new Codec.Buf();
        lb.I64(long.MaxValue);
        lb.U16(3);
        lb.I32(int.MaxValue); lb.I32(Proto.NONE); lb.I32(-1);
        try { app.OnLive(lb.ToArray()); } catch (ZErr) { }
        app.Scr.Resize(80, 24);
        app.Style = Tui.Style_.Classic;
        app.Draw();
        app.Close();
    }
}
