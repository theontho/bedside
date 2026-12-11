// Tests of btop.zig, ported.
using System;
using System.Collections.Generic;
using System.Text;
using Rect = Vitals.Btop.Rect;

namespace Vitals.Tests;

public static class BtopTests
{
    static string U(string s) => B.U(s);

    static void CheckTiling(int w, Btop.Plan p, Rect[] rs)
    {
        var cover = new byte[200 * 60];
        foreach (var r in rs)
        {
            if (r.H == 0 || r.W == 0) continue;
            T.True(r.W >= 4 && r.H >= 3, $"box size at {w}");
            T.True(r.X + r.W <= w && r.Y + r.H <= p.FooterY, "inside");
            for (int y = r.Y; y < r.Y + r.H; y++)
                for (int x = r.X; x < r.X + r.W; x++) cover[y * 200 + x]++;
        }
        for (int y = 0; y < p.FooterY; y++)
            for (int x = 0; x < w; x++) T.Eq((byte)1, cover[y * 200 + x], $"cover {x},{y} at width {w}");
    }

    [Test]
    public static void PlanBoxesTileTheScreenAtEverySize()
    {
        int[][] sizes = { new[] { 200, 55 }, new[] { 160, 50 }, new[] { 120, 40 }, new[] { 80, 30 }, new[] { 40, 60 }, new[] { 60, 40 }, new[] { 40, 24 } };
        foreach (var sz in sizes)
        {
            foreach (var hp in new[] { (true, true), (false, true), (false, false) })
            {
                var p = Btop.Plan_(sz[0], sz[1], hp.Item1, hp.Item2);
                CheckTiling(sz[0], p, new[] { p.Cpu, p.Mem, p.Disks, p.Net, p.Gpu, p.Power });
                if (sz[0] >= 100) T.True(p.Disks.H > 0 && (p.Gpu.H > 0) == hp.Item1 && (p.Power.H > 0) == hp.Item2);
            }
            foreach (var o0 in new[] { new Btop.Opts { HasPower = true, Procs = true, Sensors = true }, new Btop.Opts { Procs = true }, new Btop.Opts { HasPower = true, Sensors = true } })
                foreach (bool flip in new[] { false, true })
                {
                    var o = o0;
                    o.Flip = flip;
                    var p = Btop.PlanWith(sz[0], sz[1], o);
                    CheckTiling(sz[0], p, new[] { p.Cpu, p.Mem, p.Disks, p.Net, p.Gpu, p.Power, p.Procs, p.Sensors });
                    bool on = p.Procs.H > 0 || p.Sensors.H > 0;
                    switch (p.Kind)
                    {
                        case Btop.Kind.Wide: T.Eq(!flip, on); break;
                        case Btop.Kind.Medium: T.Eq(flip, on); break;
                        default: if (flip) T.True(!on); break;
                    }
                }
        }
        T.True(Btop.PlanWith(60, 40, new Btop.Opts { HasPower = true, Procs = true, Sensors = true }).Procs.H >= 6);
        var sp = Btop.PlanWith(200, 14, new Btop.Opts { HasPower = true, Procs = true, Sensors = true });
        T.True(sp.Procs.H > 0 && sp.Sensors.H > 0);
        T.Eq(Btop.Kind.Wide, Btop.Plan_(200, 55, true, true).Kind);
        T.Eq(Btop.Kind.Wide, Btop.Plan_(160, 50, true, true).Kind);
        T.Eq(Btop.Kind.Medium, Btop.Plan_(120, 40, true, true).Kind);
        T.Eq(Btop.Kind.Narrow, Btop.Plan_(80, 30, true, true).Kind);
        var n = Btop.Plan_(60, 40, true, true);
        T.True(n.Gpu.H > 0 && n.Power.H > 0 && n.Disks.H > 0);
    }

    [Test]
    public static void Formatting()
    {
        T.Eq("1.21 MiB/s", Btop.RateStr(1.21 * 1048576));
        T.Eq("512 B/s", Btop.RateStr(512));
        T.Eq("10.0 Mbps", Btop.Mbps(1.25e6));
        T.Eq("up 7d 15:28", Btop.UptimeStr(7 * 86400 + 15 * 3600 + 28 * 60 + 5));
        T.Eq("up 00:05", Btop.UptimeStr(300));
        T.Eq("10.0 MiB/s", Btop.RateStr(Btop.NiceRate(9.54 * 1048576)));
        T.Eq("1.00 KiB/s", Btop.RateStr(Btop.NiceRate(0)));
        T.Eq("500 KiB/s", Btop.RateStr(Btop.NiceRate(300 * 1024)));
        T.Eq("1.00 MiB/s", Btop.RateStr(Btop.NiceRate(650 * 1024)));
        // a text that does not fit Zig's buffer is "" (bufPrint catch "")
        T.Eq("", Btop.RateStr(1e300, 24));
    }

    [Test]
    public static void ZoomSourceResamplesTheWholeWindow()
    {
        var z = new float[] { 1, 2, 3, 4, 5, 6, 7, 8 };
        var src = Btop.Src.OfZoom(z);
        T.Eq((float?)2, src.At(4, 0));
        T.Eq((float?)8, src.At(4, 3));
        T.Eq((float?)1, src.At(16, 0));
        T.Eq((float?)8, src.At(16, 15));
    }

    [Test]
    public static void StackedBrailleGraphColoursCellsByTheSegmentWithMostDots()
    {
        var s = new Term.Screen();
        s.Resize(4, 2);
        s.Clear();
        var a = new float[] { 10, 10, 10, 10, 10, 10, 10, 10 };
        var b = new float[] { 40, 40, 40, 40, 40, 40, 40, 40 };
        var c = new float[] { 50, 50, 50, 50, 50, 50, 50, 50 };
        var inks = new[] { Term.Ink.Rgb(1, 0, 0), Term.Ink.Rgb(2, 0, 0), Term.Ink.Rgb(3, 0, 0) };
        var g = new Btop.Reg(s, new Rect(0, 0, 4, 2));
        Btop.StackedGraph(g, new[] { Btop.Src.OfZoom(a), Btop.Src.OfZoom(b), Btop.Src.OfZoom(c) }, inks, 100);
        T.Eq(0, s.Clipped);
        T.Eq(inks[1], s.Back[4].St.Fg);
        T.Eq(inks[2], s.Back[0].St.Fg);
        T.Eq(Graph.Cell(4, 4, Graph.Dir.Up), s.Back[0].Ch);
    }

    // ------------------------------------------------------------ with a fake app

    internal static bool ScreenHas(Term.Screen sc, string needle)
    {
        var line = new byte[4 * sc.W + 4];
        for (int y = 0; y < sc.H; y++)
        {
            int n = 0;
            for (int x = 0; x < sc.W; x++) n += Term.Utf8Encode(sc.Back[y * sc.W + x].Ch, line, n);
            if (B.FromBytes(line, 0, n).Contains(needle, StringComparison.Ordinal)) return true;
        }
        return false;
    }

    static string ScreenRow(Term.Screen sc, int y)
    {
        var sb = new StringBuilder();
        for (int x = 0; x < sc.W; x++)
        {
            int ch = sc.Back[y * sc.W + x].Ch;
            sb.Append(ch < 128 ? (char)ch : '?');
        }
        return sb.ToString();
    }

    static Config Cfg() => new Config();

    [Test]
    public static void BtopLayoutWritesStayInsideTheirBoxesAtEverySize()
    {
        int[][] sizes =
        {
            new[] { 200, 55 }, new[] { 160, 50 }, new[] { 120, 40 }, new[] { 80, 30 }, new[] { 40, 60 }, new[] { 60, 40 }, new[] { 100, 24 }, new[] { 150, 24 },
            new[] { 200, 10 }, new[] { 160, 12 }, new[] { 120, 16 }, new[] { 100, 8 }, new[] { 60, 20 }, new[] { 48, 6 }, new[] { 24, 50 }, new[] { 34, 40 }, new[] { 16, 30 }, new[] { 30, 12 }, new[] { 120, 4 }, new[] { 80, 3 }, new[] { 20, 2 },
        };
        foreach (bool mac in new[] { false, true })
            for (int pmode = 0; pmode < 3; pmode++)
            {
                var app = Btop.FakeApp(Cfg(), mac);
                if (pmode > 0) Btop.FakePanels(app);
                app.PanelsFlip = pmode == 2;
                foreach (var sz in sizes)
                {
                    app.Scr.Resize(sz[0], sz[1]);
                    app.Vscroll = 0;
                    bool seenProcs = false, seenSensors = false;
                    while (true)
                    {
                        app.Scr.Clear();
                        app.Scr.Clipped = 0;
                        Btop.Draw(app);
                        T.Eq(0, app.Scr.Clipped, $"clipped writes at {sz[0]}x{sz[1]} mac={mac} panels={pmode} scroll={app.Vscroll}");
                        int want = sz[0] < Btop.BareBelow && sz[1] >= 6 && Btop.Plan_(sz[0], sz[1], false, true).Kind == Btop.Kind.Narrow ? 0x2500 : 0x256D;
                        if (sz[1] >= 6 && app.Vscroll == 0) T.Eq(want, app.Scr.Back[0].Ch, $"corner at {sz[0]}x{sz[1]}");
                        if (sz[1] >= 6 && sz[0] >= Btop.BareBelow) T.True(app.Scr.Back[(sz[1] - 1) * sz[0]].Ch != ' ', $"last row at {sz[0]}x{sz[1]}");
                        seenProcs = seenProcs || ScreenHas(app.Scr, "sshd-session");
                        seenSensors = seenSensors || ScreenHas(app.Scr, "cpu");
                        if (app.Vscroll >= app.Vmax) break;
                        app.Vscroll = Math.Min(app.Vscroll + 3, app.Vmax);
                    }
                    var p = Btop.PlanWith(sz[0], sz[1], app.BoxOpts(true));
                    if (p.Procs.H >= 4 && p.Procs.W >= 30) T.True(seenProcs, $"process rows at {sz[0]}x{sz[1]} mac={mac} panels={pmode}");
                    if (p.Sensors.H >= 3 && p.Sensors.W >= 24) T.True(seenSensors, "sensors");
                }
            }
    }

    [Test]
    public static void ProcessBoxSortKeysScrollingOnlyOfferedKeysShown()
    {
        var app = Btop.FakeApp(Cfg(), false);
        Btop.FakePanels(app);
        app.Scr.Resize(200, 55);
        app.Scr.Clear();
        Btop.Draw(app);
        T.True(app.Pv.WantProcs && app.Pv.WantSensors);
        T.True(ScreenHas(app.Scr, "c cpu"));
        T.True(ScreenHas(app.Scr, "e energy"));
        T.True(!ScreenHas(app.Scr, "n net"));
        T.True(ScreenHas(app.Scr, "W est"));
        T.True(ScreenHas(app.Scr, "37 other users"));
        T.True(ScreenHas(app.Scr, U("↑↓ 1-")));
        T.True(app.Pv.OnKey((byte)'m', app.Info));
        T.True(!app.Pv.OnKey((byte)'n', app.Info));
        T.Eq(Procs.Key.Mem, app.Pv.Key);
        app.Pv.ScrollBy(5);
        T.Eq(5, app.Pv.Scroll);
        app.Pv.ScrollBy(-100);
        T.Eq(0, app.Pv.Scroll);
        app.Pv.ScrollBy(10_000);
        T.True(app.Pv.Scroll + app.Pv.Visible <= 412);
        app.Scr.Clear();
        app.Scr.Clipped = 0;
        Btop.Draw(app);
        T.Eq(0, app.Scr.Clipped);
    }

    [Test]
    public static void ClassicAndFleetViewsDoNotAskForProcessesOrSensors()
    {
        var app = Btop.FakeApp(Cfg(), true);
        Btop.FakePanels(app);
        app.Style = Tui.Style_.Classic;
        app.Scr.Resize(200, 55);
        app.Pv.WantProcs = false;
        app.Pv.WantSensors = false;
        app.Scr.Clear();
        app.Draw();
        T.True(!app.Pv.WantProcs && !app.Pv.WantSensors);
    }

    [Test]
    public static void LeavingTheBtopViewStopsTheProcessAndSensorRequests()
    {
        var app = Btop.FakeApp(Cfg(), false);
        Btop.FakePanels(app);
        app.Scr.Resize(200, 55);
        app.Draw();
        T.True(app.Pv.WantProcs && app.Pv.WantSensors);
        app.Style = Tui.Style_.Classic;
        app.Draw();
        T.True(!app.Pv.WantProcs && !app.Pv.WantSensors);
        app.Style = Tui.Style_.Btop;
        app.Draw();
        T.True(app.Pv.WantProcs);
        app.ShowJobs = true;
        app.Draw();
        T.True(!app.Pv.WantProcs && !app.Pv.WantSensors);
        app.ShowJobs = false;
        app.PanelsFlip = true;
        app.Draw();
        T.True(!app.Pv.WantProcs && !app.Pv.WantSensors);
        app.PanelsFlip = false;
        app.Draw();
        T.True(app.Pv.WantProcs);
        app.Scr.Resize(10, 1);
        app.Draw();
        T.True(!app.Pv.WantProcs && !app.Pv.WantSensors);
    }

    [Test]
    public static void ProcessBoxBelow35ColumnsTheHeaderLinesUpWithTheRows()
    {
        var app = Btop.FakeApp(Cfg(), false);
        Btop.FakePanels(app);
        foreach (int w in new[] { 22, 28, 30, 34, 36, 40, 60 })
        {
            app.Scr.Resize(w, 12);
            app.Scr.Clear();
            Panels.ProcBox(app, new Rect(0, 0, w, 12));
            string head = ScreenRow(app.Scr, 1);
            string row = ScreenRow(app.Scr, 2);
            int hc = head.IndexOf("Cpu%", StringComparison.Ordinal);
            int rc = row.IndexOf("99.5", StringComparison.Ordinal);
            T.True(hc >= 0 && rc >= 0);
            T.Eq(hc, rc);
            int hp = head.IndexOf("Program", StringComparison.Ordinal);
            int rp = row.IndexOf("sshd-session", StringComparison.Ordinal);
            T.True(hp >= 0 && rp >= 0);
            T.Eq(hp, rp);
        }
    }

    [Test]
    public static void BtopBoxesDoNotMoveWhenValuesChange()
    {
        var app = Btop.FakeApp(Cfg(), false);
        app.Scr.Resize(160, 50);
        var first = new bool[160 * 50];
        for (int fr = 0; fr < 12; fr++)
        {
            var vals = app.Dir.Vals;
            for (int i = 0; i < vals.Length; i++) vals[i] = (i + fr) % 5 == 0 ? Series.MISSING : 5 + (i * 13 + fr * 29) % 95;
            app.Scr.Clear();
            app.Scr.Clipped = 0;
            Btop.Draw(app);
            T.Eq(0, app.Scr.Clipped);
            for (int i = 0; i < app.Scr.Back.Length; i++)
            {
                int ch = app.Scr.Back[i].Ch;
                bool corner = ch == 0x256D || ch == 0x256F;
                if (fr == 0) first[i] = corner;
                else T.Eq(first[i], corner);
            }
        }
    }

    [Test]
    public static void BeforeDataArrivesEveryViewSaysLoadingNeverEmptyResults()
    {
        var app = Btop.FakeApp(Cfg(), false);
        app.Scr.Resize(120, 40);
        app.HaveData = false;
        foreach (var sty in new[] { Tui.Style_.Btop, Tui.Style_.Classic })
            foreach (bool jobs in new[] { false, true })
                foreach (bool conning in new[] { true, false })
                {
                    app.Style = sty;
                    app.ShowJobs = jobs;
                    app.Connecting = conning;
                    app.Conn = conning ? null : new Proto.Conn(-1);
                    app.Jobs.Have = false;
                    app.ConnectNs = Sys.MonoNs();
                    app.Scr.Clear();
                    app.Scr.Clipped = 0;
                    app.Draw();
                    app.Conn = null;
                    T.Eq(0, app.Scr.Clipped);
                    T.True(ScreenHas(app.Scr, conning ? "connecting to local" : U("loading…")), $"{sty} jobs={jobs} conning={conning}");
                    T.True(!ScreenHas(app.Scr, "no agent-coord jobs running"));
                    T.True(!ScreenHas(app.Scr, "n/a"));
                }
        app.Conn = new Proto.Conn(-1);
        app.Connecting = false;
        app.ShowJobs = false;
        app.ConnectNs = Z.SatSubU(Sys.MonoNs(), 11UL * 1_000_000_000);
        app.Scr.Clear();
        app.Draw();
        app.Conn = null;
        T.True(ScreenHas(app.Scr, "still waiting for data from local"));
    }

    [Test]
    public static void HostSwitchABANeverAsDataUnderBCachedAMarkedWithAge()
    {
        var app = Btop.FakeApp(Cfg(), false);
        app.Hosts.Add(new Config.Host("nas", "/nonexistent"));
        app.Scr.Resize(160, 50);
        app.Loaded = 0;
        app.Jobs.OnJobs("{\"live\":[{\"label\":\"train-on-A\",\"lease\":\"L1\"}],\"done\":[]}");
        app.Conn = new Proto.Conn(-1);
        try
        {
            foreach (var sty in new[] { Tui.Style_.Btop, Tui.Style_.Classic })
                foreach (bool jobs in new[] { false, true })
                {
                    app.Style = sty;
                    app.ShowJobs = jobs;
                    app.HostI = 1;
                    T.True(app.SwitchState() == null);
                    app.Scr.Clear();
                    app.Draw();
                    T.True(!ScreenHas(app.Scr, "gpu-box"));
                    T.True(!ScreenHas(app.Scr, "train-on-A"));
                    T.True(!ScreenHas(app.Scr, "Ryzen"));
                    T.True(ScreenHas(app.Scr, U("loading…")));
                    T.True(ScreenHas(app.Scr, "nas"));
                    app.HostI = 0;
                    T.True(app.SwitchState() != null);
                    app.Scr.Clear();
                    app.Draw();
                    T.True(ScreenHas(app.Scr, "gpu-box"));
                    T.True(ScreenHas(app.Scr, "cached 0s ago"));
                    if (jobs) T.True(ScreenHas(app.Scr, "train-on-A"));
                    var b = new Codec.Buf();
                    b.I64(Sys.Now());
                    b.U16((ushort)app.Dir.Vals.Length);
                    foreach (long v in app.Dir.Vals) b.I32((int)v);
                    app.OnLive(b.ToArray());
                    string again = B.FromBytes(app.Jobs.Raw.ToArray());
                    app.Jobs.OnJobs(again);
                    app.Scr.Clear();
                    app.Draw();
                    T.True(!ScreenHas(app.Scr, "cached"));
                }
        }
        finally { app.Conn = null; }
    }

    static void AddTailnet(Tui.App app)
    {
        var names = new List<string>(app.Dir.Names) { "n.tailscale0.rx", "n.tailscale0.tx" };
        app.Dir.Reset(names.Count);
        for (int i = 0; i < names.Count; i++)
        {
            app.Dir.Set(i, names[i], 1);
            app.Dir.Vals[i] = 10 + (i * 37) % 90;
        }
        app.Info.Set(app.Info.Buf + "if.tailscale0=tailscale\n");
    }

    [Test]
    public static void Privacy2ShowsTheTailnetTrafficAsVpnNotTheProductName()
    {
        var app = Btop.FakeApp(Cfg(), false);
        try
        {
            AddTailnet(app);
            foreach (var sty in new[] { Tui.Style_.Btop, Tui.Style_.Classic })
            {
                app.Style = sty;
                app.Scr.Resize(200, 55);
                for (byte lvl = 0; lvl < 3; lvl++)
                {
                    Tui.Privacy = lvl;
                    app.Scr.Clear();
                    app.Draw();
                    T.Eq(lvl < 2, ScreenHas(app.Scr, "tailscale"), $"{sty} {lvl}");
                    T.Eq(lvl >= 2, ScreenHas(app.Scr, U("vpn ▼")), $"{sty} {lvl}");
                }
            }
        }
        finally { Tui.Privacy = 0; }
    }

    [Test]
    public static void PrivacyModesHideNamesThenHardware()
    {
        var app = Btop.FakeApp(Cfg(), false);
        Btop.FakePanels(app);
        try
        {
            foreach (var sty in new[] { Tui.Style_.Btop, Tui.Style_.Classic })
                foreach (var sz in new[] { new[] { 200, 55 }, new[] { 120, 40 }, new[] { 60, 40 }, new[] { 160, 12 } })
                {
                    app.Style = sty;
                    app.Scr.Resize(sz[0], sz[1]);
                    for (byte lvl = 0; lvl < 3; lvl++)
                    {
                        Tui.Privacy = lvl;
                        app.Scr.Clear();
                        app.Draw();
                        string at = $"{sty} {sz[0]}x{sz[1]} lvl {lvl}";
                        if (lvl == 0 && sty == Tui.Style_.Btop && sz[0] == 200)
                        {
                            T.True(ScreenHas(app.Scr, "gpu-box"), at);
                            T.True(ScreenHas(app.Scr, "Ryzen"), at);
                            T.True(ScreenHas(app.Scr, "secretus"), at);
                            T.True(ScreenHas(app.Scr, "--token"), at);
                        }
                        if (lvl >= 1)
                        {
                            T.True(!ScreenHas(app.Scr, "gpu-box"), at);
                            T.True(!ScreenHas(app.Scr, "192.168"), at);
                            T.True(!ScreenHas(app.Scr, "secretus"), at);
                            T.True(!ScreenHas(app.Scr, "--token"), at);
                        }
                        if (lvl >= 2)
                        {
                            T.True(!ScreenHas(app.Scr, "sshd"), at);
                            T.True(!ScreenHas(app.Scr, "Ryzen"), at);
                            T.True(!ScreenHas(app.Scr, "RTX"), at);
                            T.True(!ScreenHas(app.Scr, "models"), at);
                            T.True(!ScreenHas(app.Scr, "nvme"), at);
                        }
                    }
                }
        }
        finally { Tui.Privacy = 0; }
    }

    // ------------------------------------------------------------ traps

    [Test]
    public static void HostileValuesDrawWithoutClippingOrCrashing()
    {
        // values that overflow Zig's fixed format buffers ("" or "?" there)
        var app = Btop.FakeApp(Cfg(), false);
        foreach (long v in new[] { long.MaxValue - 1, long.MinValue + 1, int.MaxValue, -1L, 0L })
        {
            for (int i = 0; i < app.Dir.Vals.Length; i++) app.Dir.Vals[i] = v;
            foreach (var sz in new[] { new[] { 200, 55 }, new[] { 120, 40 }, new[] { 60, 40 }, new[] { 160, 12 }, new[] { 80, 4 } })
            {
                app.Scr.Resize(sz[0], sz[1]);
                app.Scr.Clear();
                app.Scr.Clipped = 0;
                Btop.Draw(app);
                T.Eq(0, app.Scr.Clipped, $"v={v} {sz[0]}x{sz[1]}");
            }
        }
    }
}
