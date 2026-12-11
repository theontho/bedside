// Tests of fleet.zig, plus traps the other ports found.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Net;
using System.Text;

namespace Vitals.Tests;

public static unsafe class FleetTests
{
    static Fleet NewFleet(params (string name, string addr)[] hs)
    {
        var l = new List<Config.Host>();
        foreach (var (n, a) in hs) l.Add(new Config.Host(n, a));
        return new Fleet(l);
    }

    static void FakeHost(Fleet f, int i, char kind)
    {
        var h = f.Hosts[i];
        if (kind == 'x')
        {
            h.State = Fleet.State.Down;
            h.ReconnectAtNs = Sys.MonoNs() + 4_000_000_000UL;
            return;
        }
        string[] names = { "cpu", "load1", "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app", "mem.wired", "mem.comp", "mem.cache", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "g0.pl", "p.pkg", "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx" };
        h.Dir.Reset(names.Length);
        for (int k = 0; k < names.Length; k++)
        {
            h.Dir.Set(k, names[k], 1);
            h.Dir.Vals[k] = 5 + (k * 37) % 90;
        }
        h.Dir.Vals[3] = 64000;
        h.Info.Set(kind == 'g'
            ? "host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
            : "host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n");
        h.Have = true;
        h.LiveSeen = true;
        h.State = Fleet.State.Live;
        h.LastFrameNs = Sys.MonoNs();
        for (int k = 0; k < 300; k++) Fleet.PushHist(h);
    }

    [Test]
    public static void LayoutWritesStayInsideTheScreenAtEverySize()
    {
        var f = NewFleet(("local", "/nonexistent"), ("gpu-box", "127.0.0.1:1"), ("nas", "127.0.0.1:2"), ("away", "127.0.0.1:3"));
        FakeHost(f, 0, 'g');
        FakeHost(f, 1, 'g');
        f.Hosts[1].Info.Set("host=gpu-box2\ngpu.g0=RTX 3090\n");
        FakeHost(f, 2, 'n');
        FakeHost(f, 3, 'x');
        var s = new Term.Screen();
        int[][] sizes = { new[] { 200, 55 }, new[] { 120, 40 }, new[] { 80, 24 }, new[] { 40, 60 }, new[] { 60, 40 }, new[] { 30, 20 }, new[] { 20, 5 }, new[] { 160, 12 }, new[] { 100, 10 } };
        foreach (var sz in sizes)
        {
            s.Resize(sz[0], sz[1]);
            s.Clear();
            s.Clipped = 0;
            Fleet.Draw(f, s, "", null);
            T.Eq(0, s.Clipped, $"clipped at {sz[0]}x{sz[1]}");
        }
    }

    static void FeedHost(Fleet f, Fleet.Host h, params (char ty, byte[] p)[] frames)
    {
        h.Conn ??= new Proto.Conn(-1);
        var cn = h.Conn;
        foreach (var (ty, p) in frames)
        {
            int need = cn.InLen + 5 + p.Length;
            if (cn.In.Length < need) Array.Resize(ref cn.In, need);
            BinaryPrimitives.WriteUInt32LittleEndian(cn.In.AsSpan(cn.InLen), (uint)(p.Length + 1));
            cn.In[cn.InLen + 4] = (byte)ty;
            p.CopyTo(cn.In, cn.InLen + 5);
            cn.InLen += 5 + p.Length;
        }
        f.Drain(h);
        if (h.Conn is Proto.Conn c2)
        {
            c2.InLen = 0;
            c2.Start = 0;
        }
    }

    static byte[] Bs(string s) => B.ToBytes(s);

    static void DropConns(Fleet f)
    {
        foreach (var h in f.Hosts) h.Conn = null; // fd -1: nothing to close
    }

    static byte[] LiveEmpty()
    {
        var live = new byte[10];
        BinaryPrimitives.WriteInt64LittleEndian(live, 1);
        BinaryPrimitives.WriteUInt16LittleEndian(live.AsSpan(8), 0);
        return live;
    }

    [Test]
    public static void ADuplicateFoundMidDrainStopsReadingItsClosedConnection()
    {
        var f = NewFleet(("local", "/x"), ("mac", "/y"));
        f.Hosts[0].Info.Set("host=mac\n");
        var live = LiveEmpty();
        f.Hosts[1].Conn = new Proto.Conn(-100); // Dispose closes it: an fd that is never open
        FeedHost(f, f.Hosts[1], ('I', Bs("host=mac\n")), ('L', live), ('L', live));
        T.True(f.Hosts[1].Dup && f.Hosts[1].Conn == null && !f.Hosts[1].Have);
        DropConns(f);
    }

    [Test]
    public static void SurvivesHostileAndTruncatedFrames()
    {
        var f = NewFleet(("local", "/x"), (B.Repeat("h\xc3\xa9", 10), "/y"));
        var h = f.Hosts[0];
        var d = new Codec.Buf();
        string[] names = { "cpu", "n.rx", "n.tx", "d.u", "g0.u", "g0.pw", "t.cpu", "mem.total", "mem.used", "load1" };
        d.U32(1);
        d.U16((ushort)names.Length);
        foreach (var n in names)
        {
            Proto.Str16(d, n);
            d.U32(1);
        }
        var l = new Codec.Buf();
        l.I64(long.MaxValue);
        l.U16((ushort)names.Length);
        for (int i = 0; i < names.Length; i++) l.I32(i % 2 == 0 ? int.MaxValue : int.MinValue + 1);
        string e = "\xe2\x82\xac";
        string info = "host=" + B.Repeat(e, 9) + "\nint=1\ninterval=1e300\ngpu.=x\ngpu.g0=G\nif.=ether\ncpu=" + B.Repeat(e, 13) + "\n";
        FeedHost(f, h, ('I', Bs(info)), ('D', d.ToArray()), ('L', l.ToArray()));
        var s = new Term.Screen();
        foreach (var sz in new[] { (120, 40), (50, 20), (23, 9) })
        {
            s.Resize(sz.Item1, sz.Item2);
            s.Clear();
            Fleet.Draw(f, s, "", null);
        }
        // a cut directory keeps only whole entries
        var da = d.ToArray();
        for (int cut = 1; cut < da.Length; cut++)
        {
            FeedHost(f, h, ('D', da.AsSpan(0, cut).ToArray()), ('L', l.ToArray()));
            foreach (var n in h.Dir.Names) _ = n.Length;
            s.Clear();
            Fleet.Draw(f, s, "", null);
        }
        DropConns(f);
    }

    [Test]
    public static void TheTopProcessNameIsCutTo32BytesOnACharacterBoundary()
    {
        // regression: ucut counted characters, so 20 × "Ä" (40 bytes) overran the 32-byte top_name
        var f = NewFleet(("local", "/x"));
        var h = f.Hosts[0];
        string a = B.U("Ä"), eu = B.U("€"), sm = B.U("\U0001F600");
        var cases = new (string name, string want)[]
        {
            (B.Repeat(a, 20), B.Repeat(a, 16)),
            (B.Repeat(eu, 20), B.Repeat(eu, 10)),
            (B.Repeat(sm, 9), B.Repeat(sm, 8)),
            (B.Repeat("a", 40), B.Repeat("a", 32)),
            (B.Repeat("x", 31) + a, B.Repeat("x", 31)),
            ("short " + a, "short " + a),
        };
        foreach (var (name, want) in cases)
        {
            string p = "sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t" + name + "\t\n";
            FeedHost(f, h, ('P', Bs(p)));
            T.Eq(want, h.TopName.Substring(0, h.TopLen));
        }
        DropConns(f);
    }

    [Test]
    public static void DuplicateHostsDoNotDependOnWhichInfoFrameArrivesFirst()
    {
        // regression (RC3): the later entry's info arriving first left both shown
        foreach (var order in new[] { new[] { 0, 1, 2 }, new[] { 1, 0, 2 }, new[] { 2, 1, 0 }, new[] { 1, 2, 0 } })
        {
            var f = NewFleet(("local", "/x"), ("mac", "/y"), ("other", "/z"));
            string[] names = { "host=mac\n", "host=mac\n", "host=gpu-box\n" };
            foreach (int i in order) FeedHost(f, f.Hosts[i], ('I', Bs(names[i])));
            T.True(!f.Hosts[0].Dup && f.Hosts[1].Dup && !f.Hosts[2].Dup);
            T.True(f.Hosts[1].Conn == null);
            DropConns(f);
        }
    }

    [Test]
    public static void HidesAHostThatReportsTheSameNameAsAnEarlierOne()
    {
        var f = NewFleet(("local", "/x"), ("mac", "/y"));
        f.Hosts[0].Info.Set("host=mac\n");
        f.Hosts[1].Info.Set("host=mac\n");
        f.MarkDups();
        T.True(!f.Hosts[0].Dup && f.Hosts[1].Dup);
    }

    [Test]
    public static void AReconnectedHostIsNotLiveBeforeItsFirstLiveFrame()
    {
        // regression: established() marked the host live with the old values
        var f = NewFleet(("gpu-box", "127.0.0.1:1"));
        FakeHost(f, 0, 'g');
        var h = f.Hosts[0];
        T.Eq("live", Fleet.StateLabel(h).t);
        int* fds = stackalloc int[2];
        T.Eq(0, Libc.socketpair(Libc.AF_UNIX, Libc.SOCK_STREAM, 0, fds));
        try
        {
            f.Lost(h);
            f.Established(h, fds[0]);
            var sl = Fleet.StateLabel(h);
            T.True(sl.t != "live");
            T.True(sl.warn);
            var live = LiveEmpty();
            Fleet.OnLive(h, live, 0, live.Length);
            T.Eq("live", Fleet.StateLabel(h).t);
        }
        finally
        {
            f.Close();
            Sys.Close(fds[1]);
        }
    }

    [Test]
    public static void TriesEveryAddressOfAHostNotOnlyTheFirst()
    {
        // regression: fleet used the first getaddrinfo result only; a name
        // resolving to ::1 first failed while the daemon listened on 127.0.0.1
        int lfd = Libc.socket(Libc.AF_INET, Libc.SOCK_STREAM, 0);
        try
        {
            var sa = Proto.SockAddr(IPAddress.Loopback, 0);
            fixed (byte* p = sa)
            {
                T.Eq(0, Libc.bind(lfd, p, (uint)sa.Length));
                T.Eq(0, Libc.listen(lfd, 4));
                uint sl = (uint)sa.Length;
                Libc.getsockname(lfd, p, &sl);
            }
            ushort port = BinaryPrimitives.ReadUInt16BigEndian(sa.AsSpan(2));
            // a closed port on ::1 (or no IPv6 at all), then the listener
            var f = NewFleet(("x", "localhost:1"));
            f.Open_ = true;
            var h = f.Hosts[0];
            h.NAddrs = 2;
            h.Addrs[0] = Proto.SockAddr(IPAddress.IPv6Loopback, port);
            h.Fams[0] = Libc.AF_INET6;
            h.Addrs[1] = sa;
            h.Fams[1] = Libc.AF_INET;
            h.AddrI = 0;
            h.State = Fleet.State.Connecting;
            f.ConnectNext(h);
            ulong until = Sys.MonoNs() + 3_000_000_000UL;
            var pfds = new PollFd[Fleet.MaxHosts];
            while (h.Conn == null && h.State != Fleet.State.Down && Sys.MonoNs() < until)
            {
                int n = f.Fds(pfds);
                if (n == 0) break;
                fixed (PollFd* pp = pfds) Libc.poll(pp, (nuint)n, 100);
                f.Handle(pfds.AsSpan(0, n));
            }
            T.True(h.Conn != null);
            T.Eq(Fleet.State.Live, h.State);
            T.Eq(1, h.AddrI);
            f.Close();
        }
        finally { Sys.Close(lfd); }
    }

    [Test]
    public static void LookupsRunOffTheUiThreadAndResolveNumericHosts()
    {
        var f = NewFleet(("a", "127.0.0.1:1"), ("b", "127.0.0.1:2"));
        f.Open();
        ulong until = Sys.MonoNs() + 5_000_000_000UL;
        var pfds = new PollFd[Fleet.MaxHosts];
        while ((f.Hosts[0].State != Fleet.State.Down || f.Hosts[1].State != Fleet.State.Down) && Sys.MonoNs() < until)
        {
            int n = f.Fds(pfds);
            fixed (PollFd* pp = pfds) Libc.poll(pp, (nuint)n, 20);
            f.Handle(pfds.AsSpan(0, n));
            f.Tick();
        }
        // port 1 and 2 on localhost refuse: both down, lookups dropped
        T.Eq(Fleet.State.Down, f.Hosts[0].State);
        T.True(f.Hosts[0].Res == null);
        // closing with a lookup in flight abandons it
        f.Hosts[1].ReconnectAtNs = 1;
        f.Tick();
        f.Close();
        T.True(f.Hosts[1].Res == null);
    }

    static string ScreenLine(Term.Screen s, int y)
    {
        var sb = new StringBuilder();
        for (int x = 0; x < s.W; x++) sb.Append(Term.CpStr(s.Back[y * s.W + x].Ch));
        return sb.ToString();
    }

    [Test]
    public static void ScrollMathEveryHostReachableCardsNeverSqueezed()
    {
        int[][] sizes = { new[] { 40, 80 }, new[] { 80, 24 }, new[] { 120, 40 }, new[] { 200, 60 }, new[] { 50, 100 }, new[] { 60, 40 }, new[] { 100, 10 }, new[] { 30, 5 } };
        foreach (int n in new[] { 1, 16, 40, 100 })
        {
            foreach (var sz in sizes)
            {
                var g0 = Fleet.GridFor(sz[0], sz[1], n, 0);
                T.True(g0.Vis >= 1 && g0.Vis <= g0.Rows);
                T.True(g0.Rows * g0.Cols >= n && (g0.Rows - 1) * g0.Cols < n);
                int sum = 0;
                for (int r = 0; r < g0.Vis; r++) sum += g0.RowH(r);
                T.Eq(g0.Avail, sum);
                if (g0.Scrolls())
                {
                    if (g0.Avail >= Fleet.CardMin) T.True(g0.RowH(g0.Vis - 1) >= Fleet.CardMin);
                    T.True(g0.Footer);
                    T.Eq(0, g0.Above());
                    T.True(g0.Below(n) > 0);
                    var ge = Fleet.GridFor(sz[0], sz[1], n, 1 << 20);
                    T.Eq(ge.Rows - ge.Vis, ge.First);
                    T.Eq(0, ge.Below(n));
                    T.True(ge.Above() > 0);
                    for (int sc = 0; sc <= ge.First; sc++)
                    {
                        var g = Fleet.GridFor(sz[0], sz[1], n, sc);
                        int shown = Math.Min(n, (g.First + g.Vis) * g.Cols) - g.First * g.Cols;
                        T.Eq(n, g.Above() + shown + g.Below(n));
                    }
                }
                else
                {
                    T.Eq(0, g0.Below(n));
                    if (g0.Avail >= Fleet.CardMin * g0.Rows) T.True(g0.RowH(g0.Vis - 1) >= Fleet.CardMin);
                }
            }
        }
        T.True(!Fleet.GridFor(80, 24, 1, 0).Scrolls());
        T.True(!Fleet.GridFor(200, 60, 16, 0).Scrolls());
        var gg = Fleet.GridFor(80, 24, 100, 0);
        T.Eq(1, gg.Cols);
        T.Eq(4, gg.Vis);
        T.Eq(96, Fleet.GridFor(80, 24, 100, 99).First);
        T.Eq(2, Fleet.GridFor(200, 60, 100, 0).Cols);
    }

    [Test]
    public static void ScrollsPast16HostsCountsOnlyWhenThereIsMoreCardsClickable()
    {
        var hosts = new List<Config.Host>();
        for (int i = 0; i < 100; i++) hosts.Add(new Config.Host("h" + i, "/nonexistent"));
        string up = B.U("▲"), down = B.U("▼");
        foreach (int n in new[] { 1, 16, 40, 100 })
        {
            var f = new Fleet(hosts.GetRange(0, n));
            T.Eq(0, f.Extra);
            for (int i = 0; i < n; i++) FakeHost(f, i, i % 3 == 0 ? 'g' : i % 3 == 1 ? 'n' : 'x');
            var s = new Term.Screen();
            foreach (var sz in new[] { (40, 80), (80, 24), (120, 40), (200, 60) })
            {
                s.Resize(sz.Item1, sz.Item2);
                f.Scroll = 0;
                for (int sc = 0; ; sc++)
                {
                    f.Scroll = sc;
                    s.Clear();
                    s.Clipped = 0;
                    var hits = new Tui.Hits();
                    Fleet.Draw(f, s, "", hits);
                    T.Eq(0, s.Clipped);
                    var g = f.Grid_;
                    string foot = ScreenLine(s, s.H - 1);
                    T.Eq(g.Above() > 0, B.IndexOf(foot, up) >= 0);
                    T.Eq(g.Below(n) > 0, B.IndexOf(foot, down) >= 0);
                    T.True(B.IndexOf(foot, "not shown") < 0);
                    T.Eq((Tui.Act?)Tui.Act.Host(g.First * g.Cols), hits.At(1, 1));
                    if (g.Below(n) > 0) T.True(hits.Has(Tui.Act.Nav(Tui.Nav.PageDown)));
                    if (g.Above() > 0) T.True(hits.Has(Tui.Act.Nav(Tui.Nav.PageUp)));
                    T.Eq(B.IndexOf(foot, "f host view") >= 0, hits.Has(Tui.Act.Key((byte)'f')));
                    if ((sc >= g.First && sc > 0) || !g.Scrolls()) break;
                }
                if (n == 100) T.True(f.Grid_.Scrolls());
            }
        }
    }

    [Test]
    public static void FooterCountsHostsPastTheOnesItCanShow()
    {
        // regression: hosts past the cap were dropped without a word
        var hosts = new List<Config.Host>();
        for (int i = 0; i < Fleet.MaxHosts + 4; i++) hosts.Add(new Config.Host("h", "/nonexistent"));
        var f = new Fleet(hosts);
        T.Eq(4, f.Extra);
        var s = new Term.Screen();
        s.Resize(200, 60);
        s.Clear();
        Fleet.Draw(f, s, "", null);
        T.True(B.IndexOf(ScreenLine(s, s.H - 1), "+4 not shown") >= 0);
    }

    [Test]
    public static void ShortSeriesNamesAndHugeValuesDrawWithoutPanicking()
    {
        // trap (other ports): "n.rx" / "d.u" short names are skipped; values
        // near i32 limits and a 0 or negative mem.total stay finite
        var f = NewFleet(("local", "/x"));
        var h = f.Hosts[0];
        string[] names = { "n.rx", "n.tx", "n.", "d.u", "t.", "mem.total", "mem.used", "batt", "ac", "cpu", "t.cpu", "load1" };
        h.Dir.Reset(names.Length);
        for (int k = 0; k < names.Length; k++)
        {
            h.Dir.Set(k, names[k], 1);
            h.Dir.Vals[k] = k % 2 == 0 ? int.MaxValue : int.MinValue + 1;
        }
        h.Dir.Vals[5] = 0;
        h.Info.Set("host=x\nif.=ether\nprocs=cpu\n");
        h.Have = h.LiveSeen = true;
        h.State = Fleet.State.Live;
        h.TopName = B.Repeat("p", 32);
        h.TopLen = 32;
        h.TopCpu = 1e300;
        var s = new Term.Screen();
        foreach (var sz in new[] { (200, 50), (80, 24), (33, 9), (12, 4) })
        {
            s.Resize(sz.Item1, sz.Item2);
            s.Clear();
            s.Clipped = 0;
            Fleet.Draw(f, s, "", null);
            T.Eq(0, s.Clipped);
        }
    }
}
