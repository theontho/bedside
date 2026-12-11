// tui_hostile_test.zig: the TUI against a hostile or broken daemon: truncated
// and mutated frames and extreme values must never crash the client (frame
// handlers and every view's drawing).
using System;
using System.Buffers.Binary;
using System.Collections.Generic;

namespace Vitals.Tests;

public static class TuiHostileTests
{
    static void DirFrame(Codec.Buf b, IReadOnlyList<string> names)
    {
        b.U32(1);
        b.U16((ushort)names.Count);
        foreach (var n in names)
        {
            Proto.Str16(b, n);
            b.U32(1);
        }
    }

    static void LiveFrame(Codec.Buf b, long t, IReadOnlyList<int> vals)
    {
        b.I64(t);
        b.U16((ushort)vals.Count);
        foreach (var v in vals) b.I32(v);
    }

    /// An 'R' payload (without the frame header and type byte).
    static void ResultFrame(Codec.Buf b, IReadOnlyList<string> names, long start, uint nb, uint step, long v)
    {
        var res = Store.NewResult(names, 0, (long)nb * step, step, "raw");
        res.Start = start;
        foreach (var s in res.Series) for (int i = 0; i < s.Aggs.Length; i++) s.Aggs[i].AddRaw(v);
        var fb = new Codec.Buf();
        Proto.EncodeResult(fb, res);
        b.Bytes(fb.RO().Slice(5));
    }

    /// Deliver frames through the client's own path (Conn buffer -> DrainFrames).
    static void Feed(Tui.App app, params (char ty, byte[] p)[] frames)
    {
        var cn = app.Conn!;
        foreach (var (ty, p) in frames)
        {
            int need = cn.InLen + 5 + p.Length;
            if (cn.In.Length < need) Array.Resize(ref cn.In, need);
            BinaryPrimitives.WriteUInt32LittleEndian(cn.In.AsSpan(cn.InLen), (uint)(p.Length + 1));
            cn.In[cn.InLen + 4] = (byte)ty;
            p.CopyTo(cn.In, cn.InLen + 5);
            cn.InLen += 5 + p.Length;
        }
        app.DrainFrames();
        cn.InLen = 0;
        cn.Start = 0;
    }

    static void DrawAll(Tui.App app, (int w, int h)[] sizes)
    {
        var modes = new[] { Tui.Mode.Live, Tui.Mode.H1, Tui.Mode.Mo1 };
        foreach (var sz in sizes)
        {
            app.Scr.Resize(sz.w, sz.h);
            foreach (var sty in new[] { Tui.Style_.Btop, Tui.Style_.Classic })
                foreach (var jobs in new[] { false, true })
                    foreach (var m in modes)
                    {
                        app.Style = sty;
                        app.ShowJobs = jobs;
                        app.Mode = m;
                        app.Scr.Clear();
                        app.Draw();
                    }
        }
        app.Mode = Tui.Mode.Live;
    }

    static readonly string[] HostileNames =
    {
        "cpu", "mem.used", "mem.total", "n.rx", "n.tx", "n.rxtot", "n.txtot", "d.u", "d.r", "d.w",
        "fs.size", "fs.used", "fs..size", "g0.thr", "g0.u", "g0.pw", "g0.t", "c.", "c.0", "c.99999999999",
        "", "n.", "d.", "p.sys", "p.cpu", "load1", "swap.total", "swap.used", "t.cpu", "\xc3",
        "cpu.mhz", "n.e\xc3\xa9.rx", "d.\xe2\x82.u", "fs.\xc3.size", "a0.u", "m0.u", "mem.avail",
    };

    static readonly string HostileInfo =
        "host=h" + B.Repeat("\xc3\xa9", 22) + "\n" +
        "os=linux\njobs=1\ninterval=1e300\nboot=-1e300\ncores=12\ncores.e=99\ngpu.=x\ngpu.g0=" + B.Repeat("\xe2\x82\xac", 24) + "\n" +
        "cpu=" + B.Repeat("\xe2\x82\xac", 23) + "\n" +
        "if.=ether\nif.e\xc3\xa9=ether\nfs.size.dev=d\nfs..dev=,,\nnote.rapl=x\n";

    const string HostileJobs =
        "{\"live\":[{\"label\":\"a\",\"lease\":\"L\",\"wall\":1e300,\"res_cores\":-5,\"spark\":[-1,-1e30,1e30,0,5,-0.5],\"now\":{\"cpu\":-1e300,\"mem\":1e300,\"vram\":-1,\"sm\":1e300,\"w\":-1e300}},\n" +
        " {\"label\":\"b\",\"wall\":-1e300,\"res_cores\":1e-300,\"spark\":[1e300,-1e300]}],\n" +
        " \"done\":[{\"label\":\"c\",\"end\":1e300,\"wall\":1e300},{\"label\":\"d\",\"end\":-1e300},{\"end\":9.3e18},{\"end\":-9.3e18},{\"end\":1e999}]}";

    static byte[] Bs(string s) => B.ToBytes(s);

    [Test]
    public static void TuiSurvivesHostileDaemonFramesHandpickedExtremes()
    {
        var app = Btop.FakeApp(new Config(), false);
        app.Conn = new Proto.Conn(-1);
        try
        {
            var bd = new Codec.Buf();
            DirFrame(bd, HostileNames);
            var vals = new int[HostileNames.Length];
            for (int i = 0; i < vals.Length; i++) vals[i] = (i % 4) switch { 0 => int.MaxValue, 1 => int.MinValue + 1, 2 => -1, _ => 0 };
            var bl = new Codec.Buf();
            LiveFrame(bl, long.MaxValue, vals);
            var bl2 = new Codec.Buf();
            LiveFrame(bl2, long.MinValue, vals);
            Feed(app, ('I', Bs(HostileInfo)), ('D', bd.ToArray()), ('L', bl.ToArray()), ('J', Bs(HostileJobs)));
            var sizes = new[] { (200, 55), (120, 40), (80, 24), (40, 12) };
            DrawAll(app, sizes);
            Feed(app, ('L', bl2.ToArray()));
            // results with extreme starts, steps and values (zoomed views)
            long[] starts = { long.MaxValue - 100, long.MinValue, -(1L << 61), 1L << 61, 0 };
            foreach (var st in starts)
                foreach (var step in new uint[] { 1, uint.MaxValue })
                {
                    var br = new Codec.Buf();
                    ResultFrame(br, HostileNames, st, 8, step, int.MaxValue);
                    Feed(app, ('R', br.ToArray()));
                    DrawAll(app, sizes[1..3]);
                }
            // a truncated directory keeps only the names that arrived whole
            var bda = bd.ToArray();
            for (int cut = 1; cut < bda.Length; cut++)
            {
                Feed(app, ('D', bda.AsSpan(0, cut).ToArray()));
                foreach (var n in app.Dir.Names) _ = n.Length;
            }
            DrawAll(app, sizes[2..3]);
        }
        finally { app.Conn = null; }
    }

    [Test]
    public static void TuiSurvivesTruncatedAndMutatedFramesFuzz()
    {
        var app = Btop.FakeApp(new Config(), false);
        app.Conn = new Proto.Conn(-1);
        try
        {
            // valid frames from the fake app's own state, plus the hostile ones
            var bd = new Codec.Buf();
            DirFrame(bd, app.Dir.Names);
            var bd2 = new Codec.Buf();
            DirFrame(bd2, HostileNames);
            var lvals = new int[app.Dir.Vals.Length];
            for (int i = 0; i < lvals.Length; i++) lvals[i] = (int)app.Dir.Vals[i];
            var bl = new Codec.Buf();
            LiveFrame(bl, 1_800_000_000, lvals);
            var br = new Codec.Buf();
            ResultFrame(br, app.Dir.Names[..12], 1_800_000_000, 16, 60, 50);
            const string info = "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen\ncores=12\ncores.e=2\nboot=1700000000\ninterval=1\ngpu.g0=RTX\nif.eno1=ether\n";
            const string jobs = "{\"live\":[{\"label\":\"a\",\"lease\":\"L\",\"wall\":100,\"res_cores\":4,\"spark\":[1,2,3],\"now\":{\"cpu\":2,\"mem\":100,\"w\":50}}],\"done\":[{\"label\":\"c\",\"end\":1800000000,\"wall\":60}]}";
            var bases = new (char ty, byte[] p)[]
            {
                ('D', bd.ToArray()), ('D', bd2.ToArray()), ('L', bl.ToArray()),
                ('R', br.ToArray()), ('I', Bs(info)), ('I', Bs(HostileInfo)),
                ('J', Bs(jobs)), ('J', Bs(HostileJobs)),
            };
            var rnd = new Random(0x5eed);
            var sizes = new[] { (160, 50), (100, 30), (60, 20), (30, 10) };
            var modes = new[] { Tui.Mode.Live, Tui.Mode.H1, Tui.Mode.D1 };
            ulong[] ext = { 0, ulong.MaxValue, 1UL << 63, (1UL << 63) - 1, 0x80000000, 0x7fffffff, 0xffff };
            for (int it = 0; it < 2500; it++)
            {
                var f = bases[rnd.Next(bases.Length)];
                var scratch = (byte[])f.p.Clone();
                int len = scratch.Length;
                switch (rnd.Next(4))
                {
                    case 0: len = rnd.Next(len + 1); break; // truncate
                    case 1: // flip bytes
                        for (int k = 0, m = 1 + rnd.Next(8); k < m && len > 0; k++) scratch[rnd.Next(len)] ^= (byte)(1 << rnd.Next(8));
                        break;
                    case 2: // an extreme integer somewhere
                        if (len >= 8) BinaryPrimitives.WriteUInt64LittleEndian(scratch.AsSpan(rnd.Next(len - 7)), ext[rnd.Next(ext.Length)]);
                        break;
                    default: // random bytes
                        for (int k = 0, m = 1 + rnd.Next(4); k < m && len > 0; k++) scratch[rnd.Next(len)] = (byte)rnd.Next(256);
                        break;
                }
                Feed(app, (f.ty, scratch.AsSpan(0, len).ToArray()));
                if (it % 5 == 0)
                {
                    var sz = sizes[rnd.Next(sizes.Length)];
                    app.Scr.Resize(sz.Item1, sz.Item2);
                    app.Style = rnd.Next(2) == 0 ? Tui.Style_.Btop : Tui.Style_.Classic;
                    app.ShowJobs = rnd.Next(4) == 0;
                    app.Mode = modes[rnd.Next(modes.Length)];
                    app.Scr.Clear();
                    app.Draw();
                }
            }
            app.Mode = Tui.Mode.Live;
        }
        finally { app.Conn = null; }
    }
}
