// Tests of panels.zig.
using System;
using System.Buffers.Binary;

namespace Vitals.Tests;

public static unsafe class PanelsTests
{
    [Test]
    public static void CommandLineTailDropsTheProgramPath()
    {
        T.Eq("--x 1", Panels.ArgsTail("bun", "/opt/bin/bun --x 1"));
        T.Eq("", Panels.ArgsTail("corespotlightd", "/System/Library/corespotlightd"));
        T.Eq("claude --flag", Panels.ArgsTail("2.1.337", "claude --flag"));
        T.Eq("node a.js", Panels.ArgsTail("MainThread", "/usr/bin/node a.js"));
        T.Eq("-l", Panels.ArgsTail("identityservice", "/System/x/identityservicesd -l"));
        T.Eq("--type=gpu", Panels.ArgsTail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu"));
    }

    [Test]
    public static void SortKeysOnlyOfferedKeysRespond()
    {
        var info = new Tui.Info();
        info.Set("host=x\nprocs=cpu,mem,disk,energy\n");
        var st = new Panels.State();
        T.True(st.OnKey((byte)'m', info));
        T.Eq(Procs.Key.Mem, st.Key);
        T.False(st.OnKey((byte)'n', info)); // no per-process network here
        T.Eq(Procs.Key.Mem, st.Key);
        T.False(st.OnKey((byte)'x', info));
        info.Set("host=x\n"); // an older daemon
        T.False(st.OnKey((byte)'c', info));
        T.True(!Panels.SupportsProcs(info) && !Panels.SupportsSensors(info));
    }

    static int PollIn(int fd, int ms)
    {
        var pfd = new PollFd { fd = fd, events = Libc.POLLIN };
        return Libc.poll(&pfd, 1, ms);
    }

    [Test]
    public static void RequestsReachOnlyDaemonsThatOfferThemAnswersRoundTrip()
    {
        int* fds = stackalloc int[2];
        T.Eq(0, Libc.socketpair(Libc.AF_UNIX, Libc.SOCK_STREAM, 0, fds));
        using var cn = new Proto.Conn(fds[0]);
        using var peer = new Proto.Conn(fds[1]);
        var st = new Panels.State { WantProcs = true, WantSensors = true };
        var info = new Tui.Info();
        // an older daemon: nothing is sent
        info.Set("host=x\nproto=1\n");
        st.MaybeRequest(cn, info, 1);
        T.Eq(0, PollIn(fds[1], 50));
        // a new one: `p` (key, n) and `n`
        info.Set("host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n");
        st.OnKey((byte)'m', info);
        st.MaybeRequest(cn, info, 1);
        peer.Fill(500);
        var f1 = peer.Poll()!.Value;
        T.Eq((byte)'p', f1.Ty);
        T.Eq((byte)Procs.Key.Mem, f1.Payload[0]);
        T.True(BinaryPrimitives.ReadUInt16LittleEndian(f1.Payload.Slice(1)) >= 40);
        var f2o = peer.Poll();
        if (f2o == null)
        {
            peer.Fill(500);
            f2o = peer.Poll();
        }
        T.Eq((byte)'n', f2o!.Value.Ty);
        // answers, framed as the daemon frames them
        var b = new Codec.Buf();
        int at = Proto.Begin(b, Proto.Resp.Procs);
        b.Text("sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n");
        Proto.End(b, at);
        at = Proto.Begin(b, Proto.Resp.Sensors);
        b.Text("t=1\n\nfans\tFan 1\trpm\t1200\t5000\n");
        Proto.End(b, at);
        peer.Send(b.RO());
        int got = 0;
        while (got < 2)
        {
            cn.Fill(500);
            while (cn.Poll() is Proto.Frame fr)
            {
                if (fr.Ty == (byte)'P') { st.OnProcs(fr.PayloadStr()); got++; }
                else if (fr.Ty == (byte)'N') { st.OnSensors(fr.PayloadStr()); got++; }
            }
        }
        T.Eq(1, st.Nrows);
        T.Eq("init", st.Rows[0].Name);
        T.Eq((double?)4096, st.Rows[0].Mem);
        T.True(st.Rows[0].Rd == null);
        T.Eq(1, st.Nents);
        T.Eq((double?)5000, st.Ents[0].Max);
        // within the interval nothing is asked again
        st.MaybeRequest(cn, info, 2);
        T.Eq(0, PollIn(fds[1], 50));
    }

    [Test]
    public static void HostileProcessRowsAndSensorValuesDrawWithoutPanicking()
    {
        // trap: process rows and sensor readings from a hostile daemon (huge
        // numbers, a "min" reading past u64 where Zig's @intFromFloat panics)
        var app = Btop.FakeApp(new Config(), false);
        Btop.FakePanels(app);
        app.Pv.OnProcs("sort=cpu\nkeys=cpu,mem,disk,net,energy\nprocs=18446744073709551615\nunreadable=99999999999\nwindow=1e308\n\n" +
            "-2147483648\t\t1e300\t1e300\t1e300\t1e300\t1e300\t1e300\t1e300\t" + B.Repeat("\xe2\x82\xac", 40) + "\t/a b/c " + B.Repeat("x", 300) + "\n" +
            "1\tu\t-1e300\t-5\t-\t-\t-\t-\t-1e300\t\xff\xfe\t\n");
        app.Pv.OnSensors("t=1\n\nbattery\tleft\tmin\t1e30\nbattery\tneg\tmin\t-5\ncpu\tx\tC\t1e300\t0\nfans\tf\trpm\t1e300\tnan\nzz\t\xc3\tW\t-1e300\n");
        foreach (var sz in new[] { (200, 60), (120, 40), (80, 24), (40, 50) })
        {
            app.Scr.Resize(sz.Item1, sz.Item2);
            for (byte pv = 0; pv < 3; pv++)
            {
                Tui.Privacy = pv;
                app.Scr.Clear();
                Panels.ProcBox(app, new Btop.Rect { X = 0, Y = 0, W = sz.Item1, H = sz.Item2 / 2 });
                Panels.SensorsBox(app, new Btop.Rect { X = 0, Y = sz.Item2 / 2, W = sz.Item1, H = sz.Item2 / 2 });
            }
        }
        Tui.Privacy = 0;
    }
}
