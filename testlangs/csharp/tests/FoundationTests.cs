// Tests for the foundation modules: zigfmt, sys, codec, series, config,
// store, db, proto, plug, daemon and main (ported from the Zig tests).
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.IO;

namespace Vitals.Tests;

public static class ZigFmtTests
{
    static string DataPath(string name)
    {
        // tests/testdata, found from the build output dir upwards
        string? d = AppContext.BaseDirectory;
        while (d != null)
        {
            string p = Path.Combine(d, "testdata", name);
            if (File.Exists(p)) return p;
            p = Path.Combine(d, "tests", "testdata", name);
            if (File.Exists(p)) return p;
            d = Path.GetDirectoryName(d.TrimEnd('/'));
        }
        string env = Environment.GetEnvironmentVariable("VITALS_TESTDATA") ?? "";
        return Path.Combine(env, name);
    }

    /// 4000 values printed by Zig 0.17.1 (from the Go port's testdata):
    /// bits|{d}|{d:.0}|{d:.1}|{d:.2}|{d:.3}|f32 {d}|f32 {d:.1}|f32 {d:.0}
    [Test]
    public static void MatchesZigOn4000Values()
    {
        int bad = 0, n = 0;
        foreach (var line in File.ReadAllLines(DataPath("zfmt-zig.txt")))
        {
            if (line.Length == 0) continue;
            var f = line.Split('|');
            double v = BitConverter.Int64BitsToDouble(unchecked((long)Convert.ToUInt64(f[0], 16)));
            float v32 = (float)v;
            var got = new[] { Z.D(v), Z.D(v, 0), Z.D(v, 1), Z.D(v, 2), Z.D(v, 3), Z.D(v32), Z.D(v32, 1), Z.D(v32, 0) };
            for (int i = 0; i < got.Length; i++)
            {
                if (got[i] != f[i + 1])
                {
                    if (bad < 10) Console.Error.WriteLine($"  {f[0]} col {i}: got {got[i]} want {f[i + 1]}");
                    bad++;
                }
            }
            n++;
        }
        T.Eq(4000, n, "lines");
        T.Eq(0, bad, "mismatches");
    }

    [Test]
    public static void Basics()
    {
        T.Eq("0", Z.D(0.0));
        T.Eq("1.5", Z.D(1.5));
        T.Eq("100", Z.D(100.0));
        T.Eq("0.1", Z.D(0.1));
        T.Eq("1e-7".Length > 0 ? "0.0000001" : "", Z.D(1e-7));
        T.Eq("123456789012345680000", Z.D(1.2345678901234568e20));
        T.Eq("2.50", Z.D(2.5, 2));
        T.Eq("3", Z.D(2.5, 0));
        T.Eq("0.0", Z.D(0.04, 1));
        T.Eq("0.1", Z.D(0.05, 1));
        T.Eq("inf", Z.D(double.PositiveInfinity));
        T.Eq("-inf", Z.D(double.NegativeInfinity));
        T.Eq("nan", Z.D(Z.NaN));
        T.Eq("-nan", Z.D(double.NaN));
        T.Eq("0.1", Z.D(0.1f));
    }
}

public static class SysTests
{
    [Test]
    public static void Utf8Prefix()
    {
        T.Eq("ab", Sys.Utf8Prefix("ab", 5));
        T.Eq("a", Sys.Utf8Prefix(B.U("aé"), 2));
        T.Eq(B.U("aé"), Sys.Utf8Prefix(B.U("aéb"), 3));
        T.Eq("", Sys.Utf8Prefix(B.U("€"), 2));
        T.Eq("", Sys.Utf8Prefix("abc", 0));
    }

    [Test]
    public static void FmtCutKeepsWhatFits()
    {
        T.Eq("abc 12", Sys.FmtCut(10, "abc 12"));
        T.Eq("0123456789", Sys.FmtCut(10, "0123456789"));
        T.Eq(B.U("0123456…"), Sys.FmtCut(10, "0123456789a"));
        T.Eq(B.U("abcdef…"), Sys.FmtCut(10, B.U("abcdefééé")));
        T.Eq(B.U("€€…"), Sys.FmtCut(10, B.U("€€€€")));
        T.Eq("a", Sys.FmtCut(2, "abc"));
    }

    [Test]
    public static void ParseDuration()
    {
        T.Eq((long?)(7 * 86400), Sys.ParseDuration("7d"));
        T.Eq((long?)90, Sys.ParseDuration("90"));
        T.Eq((long?)1800, Sys.ParseDuration("30m"));
        T.Eq((long?)null, Sys.ParseDuration("x"));
        T.Eq((long?)null, Sys.ParseDuration("999999999999999999y"));
    }

    [Test]
    public static void LocalTmStaysWithinPrintableYears()
    {
        foreach (long t in new[] { long.MinValue, -1_000_000_000_000_000L, 0, long.MaxValue })
        {
            var tm = Sys.LocalTm(t);
            T.True(tm.year + 1900 >= 0 && tm.year + 1900 <= 9999);
        }
        Sys.FmtLocal(long.MinValue);
    }

    [Test]
    public static void ParseNumbersLikeZig()
    {
        T.Eq((long?)-12, B.ParseI64("-12"));
        T.Eq((long?)1000, B.ParseI64("1_000"));
        T.Eq((long?)null, B.ParseI64("1_"));
        T.Eq((long?)12, B.ParseI64("1__2"));
        T.Eq((long?)null, B.ParseI64("_1"));
        T.Eq((long?)null, B.ParseI64(" 1"));
        T.Eq((long?)long.MinValue, B.ParseI64("-9223372036854775808"));
        T.Eq((long?)null, B.ParseI64("9223372036854775808"));
        T.Eq((uint?)null, B.ParseU32("-3"));
        T.Eq((uint?)0, B.ParseU32("-0"));
        T.Eq((double?)1e30, B.ParseF64("1e30"));
        T.True(double.IsNaN(B.ParseF64("nan")!.Value));
        T.Eq((double?)double.PositiveInfinity, B.ParseF64("inf"));
        T.Eq((double?)2.5, B.ParseF64("2.5"));
        T.Eq((double?)null, B.ParseF64("2.5x"));
        T.Eq((double?)null, B.ParseF64(""));
    }
}

public static class CodecTests
{
    static int RoundTrip(long[] slots)
    {
        var s = new Codec.Scratch();
        var output = new Codec.Buf();
        Codec.EncodeColumn(s, output, slots);
        var back = new long[slots.Length];
        ulong[] u = new ulong[4];
        var data = output.ToArray();
        var r = new Codec.Reader(data);
        Codec.DecodeColumn(ref r, back, ref u);
        T.Eq(output.Len, r.Pos, "consumed");
        T.SeqEq(slots, back);
        return output.Len;
    }

    [Test]
    public static void Zigzag()
    {
        foreach (long c in new[] { 0L, 1, -1, 2, -2, long.MaxValue, long.MinValue + 1, long.MinValue })
            T.Eq(c, Codec.Unzigzag(Codec.Zigzag(c)));
        T.Eq(1UL, Codec.Zigzag(-1));
        T.Eq(2UL, Codec.Zigzag(1));
    }

    [Test]
    public static void Varint()
    {
        var b = new Codec.Buf();
        ulong[] cases = { 0, 1, 127, 128, 300, 1UL << 35, ulong.MaxValue };
        foreach (var c in cases) b.Varint(c);
        var r = new Codec.Reader(b.ToArray());
        foreach (var c in cases) T.Eq(c, r.Varint());
        T.Throws("Corrupt", () => { var rr = new Codec.Reader(Array.Empty<byte>()); rr.Varint(); });
    }

    [Test]
    public static void Simple8bRoundTrip()
    {
        var rnd = new Random(1);
        var vals = new ulong[1000];
        for (int i = 0; i < vals.Length; i++) vals[i] = i % 97 < 50 ? 0 : (ulong)rnd.NextInt64() >> (4 + rnd.Next(60) - 1 + 1);
        var b = new Codec.Buf();
        int n = Codec.Simple8bEncode(b, vals);
        var o = new ulong[1000];
        var r = new Codec.Reader(b.ToArray());
        Codec.Simple8bDecode(ref r, n, o);
        T.SeqEq(vals, o);
    }

    [Test]
    public static void ColumnModes()
    {
        var c = new long[3600];
        Array.Fill(c, 42);
        T.True(RoundTrip(c) < 10, "constant");
        Array.Fill(c, Codec.MISSING);
        T.True(RoundTrip(c) < 6, "missing");
        for (int i = 0; i < c.Length; i++) c[i] = i * 7 + 1000;
        T.True(RoundTrip(c) < 150, "ramp");
        for (int i = 0; i < c.Length; i++) c[i] = i % 600 < 30 ? Codec.MISSING : i % 17;
        RoundTrip(c);
        RoundTrip(new long[] { 5 });
        RoundTrip(new long[] { 5, -9 });
        RoundTrip(new long[] { Codec.MISSING, 3 });
        RoundTrip(new long[] { int.MaxValue, int.MinValue, 0, int.MaxValue });
    }

    [Test]
    public static void ColumnFuzz()
    {
        var rnd = new Random(0xC0FFEE);
        for (int iter = 0; iter < 400; iter++)
        {
            int n = 1 + rnd.Next(4000);
            var slots = new long[n];
            int style = rnd.Next(5);
            long amp = 1L << rnd.Next(40);
            long x = rnd.NextInt64(-amp, amp + 1);
            for (int i = 0; i < n; i++)
            {
                switch (style)
                {
                    case 0: x = rnd.NextInt64(-amp, amp + 1); break;
                    case 1: x = unchecked(x + rnd.Next(-3, 4)); break;
                    case 2: x = unchecked(x + 5); break;
                    case 3: x = rnd.Next(2) == 0 ? 0 : amp; break;
                    default: x = rnd.NextInt64(int.MinValue, (long)int.MaxValue + 1); break;
                }
                slots[i] = rnd.Next(100) < 3 ? Codec.MISSING : x;
            }
            RoundTrip(slots);
        }
    }

    [Test]
    public static void DecodeGarbageNeverCrashes()
    {
        var rnd = new Random(7);
        var bytes = new byte[256];
        var o = new long[500];
        ulong[] u = new ulong[4];
        for (int iter = 0; iter < 20000; iter++)
        {
            int n = rnd.Next(bytes.Length);
            rnd.NextBytes(bytes.AsSpan(0, n));
            int m = 1 + rnd.Next(o.Length);
            var r = new Codec.Reader(bytes, 0, n);
            try { Codec.DecodeColumn(ref r, o.AsSpan(0, m), ref u); } catch (ZErr) { }
        }
    }
}

public static class SeriesTests
{
    [Test]
    public static void RegistryAndUnits()
    {
        var r = new Series.Registry();
        uint a = r.Add("cpu", 10);
        uint b = r.Add("c.3", 1);
        T.Eq(a, r.Add("cpu", 10));
        T.True(a != b);
        T.Eq(Series.Unit.Pct, Series.UnitOf("c.3"));
        T.Eq(Series.Unit.Watts, Series.UnitOf("p.pkg"));
        T.Eq(Series.Unit.Watts, Series.UnitOf("batt.w"));
        T.Eq(Series.Unit.Rpm, Series.UnitOf("fan.0"));
        T.Eq(Series.Unit.Celsius, Series.UnitOf("t.board"));
        T.Eq(Series.Unit.Kibps, Series.UnitOf("n.eth0.rx"));
        T.Eq(Series.Unit.Mib, Series.UnitOf("n.eth0.rxtot"));
        T.Eq(Series.Unit.Mhz, Series.UnitOf("cpu.mhz"));
        T.Eq(Series.Unit.Celsius, Series.UnitOf("t.c.3"));
        T.Eq(Series.Unit.Mib, Series.UnitOf("g0.mem"));
        T.Eq(Series.Unit.Watts, Series.UnitOf("g0.pw"));
    }

    [Test]
    public static void SetFRoundsHalfAwayFromZero()
    {
        var s = new Series.Sample();
        s.Reset(2, 0);
        s.SetF(0, 10, 0.25);
        s.SetF(1, 1, -2.5);
        T.Eq(3L, s.Get(0));
        T.Eq(-3L, s.Get(1));
    }
}

public static class ConfigTests
{
    [Test]
    public static void Parse()
    {
        var cfg = new Config();
        Config.Apply(cfg, "# vitals config\nprice_per_kwh = 0.55   # USD\nbaseline_watts = 25\nstyle = \"btop\"\nmem_graphs = \"split\"\n[retention]\nraw = \"14d\"\n1m = 365\n[cache]\nttl = \"10m\"\n[api]\nlisten = [\"100.64.0.1:7777\", \"127.0.0.1:7778\"]\n[hosts]\ngpu-box = \"100.64.0.1:7777\"\nnas = \"nas.example:7777\"\n[plug]\ntype = \"shelly\"\nurl = \"http://192.0.2.10\"");
        T.Eq((double?)0.55, cfg.PricePerKwh);
        T.Eq(25.0, cfg.BaselineWatts);
        T.Eq("btop", cfg.Style);
        T.Eq("split", cfg.MemGraphs);
        T.Eq(600L, cfg.CacheTtl);
        T.Eq(14L * 86400, cfg.Tiers.Raw.Retention);
        T.Eq(365L * 86400, cfg.Tiers.M1.Retention);
        T.Eq(2, cfg.Listen.Length);
        T.Eq("127.0.0.1:7778", cfg.Listen[1]);
        T.Eq(2, cfg.Hosts.Length);
        T.Eq("nas", cfg.Hosts[1].Name);
        T.Eq("shelly", cfg.Plug.Kind);
    }

    [Test]
    public static void NumbersOutOfRangeSaturate()
    {
        var cfg = new Config();
        Config.Apply(cfg, "interval = 1e30\nfsync_seconds = nan\n[retention]\nraw = 999999999y\n1m = -106751991167300\n[plug]\nchannel = -3\ninterval = inf");
        T.Eq(3600u, cfg.Interval);
        T.Eq(1u, cfg.FsyncSeconds);
        T.Eq(0u, cfg.Plug.Channel);
        T.Eq(uint.MaxValue, cfg.Plug.Interval);
        T.Eq(0L, cfg.Tiers.M1.Retention);
        T.Throws("BadConfig", () => Config.Apply(cfg, "[retention]\nraw = 999999999999999999"));
        Config.Apply(cfg, "interval = 2.5\nfsync_seconds = 1e10");
        T.Eq(2u, cfg.Interval);
        T.Eq(uint.MaxValue, cfg.FsyncSeconds);
    }
}

public static class StoreTests
{
    [Test]
    public static void ChunkRoundTripAndCrc()
    {
        var s = new Codec.Scratch();
        var w = new Store.ChunkWriter(s, Store.Kind.Raw, 3600, 1, 3600);
        var a = new long[3600];
        for (int i = 0; i < a.Length; i++) a[i] = i % 100;
        var b = new long[3600];
        Array.Fill(b, Codec.MISSING);
        b[5] = -7;
        w.AddSeries("cpu", 10, new[] { a });
        w.AddSeries("n.eth0.rx", 1, new[] { b });
        var data = w.Finish().ToArray();
        var cr = Store.ChunkReader.Open(data);
        T.Eq(2u, cr.Nseries);
        var o = new long[1][] { new long[3600] };
        ulong[] u = new ulong[4];
        var e1 = cr.Next()!.Value;
        T.Eq("cpu", e1.Name);
        T.Eq(10u, e1.Scale);
        Store.DecodeEntry(e1, o, 1, 3600, ref u);
        T.SeqEq(a, o[0]);
        var e2 = cr.Next()!.Value;
        Store.DecodeEntry(e2, o, 1, 3600, ref u);
        T.SeqEq(b, o[0]);
        T.True(cr.Next() == null);
        var copy = (byte[])data.Clone();
        copy[40] ^= 0x10;
        T.Throws("Corrupt", () => Store.ChunkReader.Open(copy));
    }

    [Test]
    public static void RollupsMergeHoursAndQueriesReadThem()
    {
        string root = Store.TmpDir("rollup");
        try
        {
            var s = new Codec.Scratch();
            var tiers = new Store.Tiers();
            long day = 1_796_515_200;
            var vals = new long[3600];
            for (int i = 0; i < vals.Length; i++) vals[i] = i;
            Store.RollupInto(s, root, tiers.M1, day, 1, new[] { new Store.RawSeries("x", 1, vals) }, null);
            Store.RollupInto(s, root, tiers.M15, day, 1, new[] { new Store.RawSeries("x", 1, vals) }, null);
            var v2 = new long[3600];
            for (int i = 0; i < v2.Length; i++) v2[i] = i < 600 ? Codec.MISSING : 50;
            Store.RollupInto(s, root, tiers.M1, day + 3600, 1, new[] { new Store.RawSeries("x", 1, v2), new Store.RawSeries("y", 10, v2) }, null);
            var res = Store.NewResult(new[] { "x", "y", "z" }, day, day + 7200, 60, "1m");
            Store.QueryFiles(root, tiers.M1, res);
            var x = res.Find("x")!;
            T.Eq(60L, x.Aggs[0].N);
            T.Eq(0L, x.Aggs[0].Min);
            T.Eq(59L, x.Aggs[0].Max);
            T.Near(29.5, x.Aggs[0].Avg()!.Value, 0.51);
            T.Eq(0L, x.Aggs[60].N);
            T.Eq(50L, x.Aggs[70].Min);
            var y = res.Find("y")!;
            T.Eq(10u, y.Scale);
            T.Eq(0L, y.Aggs[0].N);
            T.Eq(60L, y.Aggs[100].N);
            T.Eq(0L, res.Find("z")!.Aggs[0].N);
            var r2 = Store.NewResult(new[] { "x" }, day, day + 3600, 3600, "15m");
            Store.QueryFiles(root, tiers.M15, r2);
            T.Eq(3600L, r2.Series[0].Aggs[0].N);
            T.Eq(3599L, r2.Series[0].Aggs[0].Max);
            T.Near(1799.5, r2.Series[0].Aggs[0].Avg()!.Value, 0.6);
            var t2 = tiers.M1;
            t2.Retention = 86400;
            T.Eq(0, Store.ApplyRetention(root, t2, day + 86400 + 100));
            T.Eq(1, Store.ApplyRetention(root, t2, day + 2 * 86400 + 100));
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void BatchChangesNothingUntilFlush()
    {
        string root = Store.TmpDir("batch");
        string reff = Store.TmpDir("batchref");
        try
        {
            var s = new Codec.Scratch();
            var tiers = new Store.Tiers();
            long day = 1_796_515_200;
            var vals = new long[3600];
            for (int i = 0; i < vals.Length; i++) vals[i] = i;
            var raw = new[] { new Store.RawSeries("x", 1, vals) };
            for (int k = 0; k < 2; k++)
            {
                long h = day + k * 3600L;
                Store.RollupInto(s, reff, tiers.M1, h, 1, raw, null);
                Store.RollupInto(s, reff, tiers.M15, h, 1, raw, null);
            }
            string m1 = Store.TierDir(root, "1m");
            string name = Store.ChunkName(day);
            string fin = m1 + "/" + name;
            {
                var b0 = new Store.Batch(root);
                Store.RollupInto(s, root, tiers.M1, day, 1, raw, b0);
                T.False(Sys.Exists(fin));
                b0.Dispose();
                T.Eq(0, Store.ListChunks(m1).Length);
                T.False(Sys.Exists(m1 + "/.tmp-" + name));
            }
            using var b = new Store.Batch(root);
            for (int k = 0; k < 2; k++)
            {
                long h = day + k * 3600L;
                Store.RollupInto(s, root, tiers.M1, h, 1, raw, b);
                Store.RollupInto(s, root, tiers.M15, h, 1, raw, b);
            }
            T.Eq(2, b.Count);
            T.False(Sys.Exists(fin));
            b.Flush();
            T.Eq(0, b.Count);
            foreach (var (tn, cs) in new[] { ("1m", day), ("15m", tiers.M15.ChunkStart(day)) })
            {
                var got = Store.ReadChunk(Store.TierDir(root, tn), cs);
                var want = Store.ReadChunk(Store.TierDir(reff, tn), cs);
                T.SeqEq(want, got);
            }
        }
        finally
        {
            Store.RmTree(root);
            Store.RmTree(reff);
        }
    }

    [Test]
    public static void PickTier()
    {
        var t = new Store.Tiers();
        long now = 1_800_000_000;
        T.Eq("raw", Store.PickTier(t, now - 3600, 1, now).Name);
        T.Eq("1m", Store.PickTier(t, now - 86400, 120, now).Name);
        T.Eq("1m", Store.PickTier(t, now - 40 * 86400, 1, now).Name);
        T.Eq("15m", Store.PickTier(t, now - 30 * 86400, 3600, now).Name);
    }

    [Test]
    public static void MergeBucketsFolds1mInto15m()
    {
        string root = Store.TmpDir("merge");
        try
        {
            var scratch = new Codec.Scratch();
            var tiers = new Store.Tiers();
            long start = 1_796_601_600;
            var n = new long[30];
            var mn = new long[30];
            var av = new long[30];
            var mx = new long[30];
            for (int i = 0; i < 30; i++)
            {
                n[i] = 60;
                mn[i] = i;
                av[i] = 10 + i;
                mx[i] = 100 + i;
            }
            n[5] = 0;
            var bs = new[] { new Store.BucketSeries { Name = "cpu", Scale = 10, Start = start, Interval = 60, N = n, Min = mn, Avg = av, Max = mx } };
            Store.MergeBuckets(scratch, root, tiers.M15, bs, null);
            var res = Store.NewResult(new[] { "cpu" }, start, start + 1800, 900, "15m");
            Store.QueryFiles(root, tiers.M15, res);
            var s = res.Find("cpu")!;
            T.Eq(14L * 60, s.Aggs[0].N);
            T.Eq(0L, s.Aggs[0].Min);
            T.Eq(114L, s.Aggs[0].Max);
            T.Eq(15L * 60, s.Aggs[1].N);
            T.Eq(129L, s.Aggs[1].Max);
            T.Near((255 - 15) / 14.0, s.Aggs[0].Sum / s.Aggs[0].N, 0.5);
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void QueriesSurviveScale0AndAbsurdStarts()
    {
        string root = Store.TmpDir("badchunks");
        try
        {
            var s = new Codec.Scratch();
            var tiers = new Store.Tiers();
            long hour = 1_796_594_400;
            string dir = Store.TierDir(root, "raw");
            Sys.Mkdirp(dir);
            var vals = new long[3600];
            Array.Fill(vals, 50);
            var chunks = new (long nameStart, long hdrStart, uint scale)[]
            {
                (hour, hour, 10), (hour + 3600, hour + 3600, 0), (hour + 7200, hour + 7200, 10),
                (hour + 10800, long.MaxValue - 100, 10), (hour + 14400, long.MinValue + 100, 10),
            };
            foreach (var ch in chunks)
            {
                var w = new Store.ChunkWriter(s, Store.Kind.Raw, ch.hdrStart, 1, 3600);
                w.AddSeries("x", ch.scale, new[] { vals });
                Sys.WriteAtomic(dir, Store.ChunkName(ch.nameStart), w.Finish());
            }
            Sys.WriteAtomic(dir, Store.ChunkName(long.MaxValue - 5), B.ToBytes("junk"));
            foreach (uint step in new uint[] { 1, 2, 3600 })
            {
                var res = Store.NewResult(new[] { "x" }, hour, hour + 5 * 3600, step, "raw");
                Store.QueryFiles(root, tiers.Raw, res);
                var x = res.Find("x")!;
                T.Eq(10u, x.Scale);
                T.Eq(50L, x.Aggs[0].Min);
                T.True(x.Aggs[(3600 + 5) / step].N > 0);
            }
            T.Eq(0, Store.ApplyRetention(root, tiers.Raw, hour));
            T.Eq(long.MaxValue, Store.Rescale(5, 0, 10));
            T.Eq(long.MinValue, Store.Rescale(-5, 0, 10));
            T.Eq(0L, Store.Rescale(0, 0, 10));
            T.Eq(long.MaxValue, Store.Rescale(long.MaxValue, 1, 1000));
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void NewResultSaturatesExtremeRanges()
    {
        var res = Store.NewResult(new[] { "x" }, long.MaxValue - 10, long.MinValue, 1, "raw");
        T.Eq(0, res.Nb);
        var r2 = Store.NewResult(new[] { "x" }, long.MaxValue - 10, long.MaxValue, uint.MaxValue, "raw");
        T.Eq(1, r2.Nb);
    }
}

public static class DbTests
{
    static void Quiet(string _) { }

    [Test]
    public static void AppendRecoverTornTailSeal()
    {
        string root = Store.TmpDir("db");
        try
        {
            long hour = 1_796_594_400;
            {
                var reg = new Series.Registry();
                var db = new Db(root, new Store.Tiers(), reg);
                db.Recover(hour + 10);
                reg.Add("cpu", 10);
                reg.Add("mem.used", 1);
                for (long t = hour + 10; t < hour + 110; t++) db.Append(t, new[] { (t % 7) * 10, 1000 + t % 3 });
                db.Sync();
                int fd = Sys.OpenFlags(root + "/wal", Libc.O_WRONLY | Libc.O_APPEND, 0);
                Sys.WriteAll(fd, new byte[] { 50, 0, 0, 0, 1, 2 });
                Sys.Close(fd);
                db.Dispose();
            }
            {
                var reg = new Series.Registry();
                reg.Add("mem.used", 1);
                using var db = new Db(root, new Store.Tiers(), reg) { Log = Quiet };
                db.Recover(hour + 200);
                uint cpu = reg.Find("cpu")!.Value;
                uint mem = reg.Find("mem.used")!.Value;
                T.Eq(((hour + 50) % 7) * 10, db.ValueAt(cpu, hour + 50));
                T.Eq(1000 + (hour + 109) % 3, db.ValueAt(mem, hour + 109));
                T.Eq(Codec.MISSING, db.ValueAt(mem, hour + 110));
                var vals = new long[] { 5, Codec.MISSING };
                vals[mem] = 7;
                vals[cpu] = 3;
                db.Append(hour + 200, vals);
                db.Append(hour + 3600 + 5, vals);
                var q = db.Query(new[] { "cpu", "mem.used" }, hour, hour + 7200, 60);
                T.Eq("1m", q.Tier);
                T.Eq(50L, q.Find("cpu")!.Aggs[1].N);
                T.Eq(1L, q.Find("cpu")!.Aggs[60].N);
                var r = db.Query(new[] { "cpu" }, hour, hour + 7200, 1);
                T.Eq("raw", r.Tier);
                T.Eq(3L, r.Series[0].Aggs[200].Min);
                db.Close();
            }
            {
                var reg = new Series.Registry();
                using var db = new Db(root, new Store.Tiers(), reg);
                db.Recover(hour + 3700);
                T.Eq(3L, db.ValueAt(reg.Find("cpu")!.Value, hour + 3605));
                db.Sync();
            }
            {
                var reg = new Series.Registry();
                using var db = new Db(root, new Store.Tiers(), reg);
                db.Recover(hour + 4 * 3600);
                T.SeqEq(new[] { hour, hour + 3600 }, Store.ListChunks(Store.TierDir(root, "raw")));
            }
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void WalGarbageIsTolerated()
    {
        string root = Store.TmpDir("walfuzz");
        try
        {
            var rnd = new Random(99);
            for (int iter = 0; iter < 50; iter++)
            {
                var reg = new Series.Registry();
                using var db = new Db(root, new Store.Tiers(), reg) { Log = Quiet };
                var junk = new byte[300];
                rnd.NextBytes(junk);
                Sys.WriteAtomic(root, "wal", junk.AsSpan(0, rnd.Next(junk.Length)));
                db.Recover(1_796_594_400 + 5);
            }
        }
        finally { Store.RmTree(root); }
    }

    static void Rec(Codec.Buf w, ReadOnlySpan<byte> payload)
    {
        w.U32((uint)payload.Length);
        w.U32(Crc32.Hash(payload));
        w.Bytes(payload);
    }

    [Test]
    public static void WalReplaySurvivesOverflowingDeltas()
    {
        string root = Store.TmpDir("waloverflow");
        try
        {
            var reg = new Series.Registry();
            using var db = new Db(root, new Store.Tiers(), reg) { Log = Quiet };
            long now = 1_796_594_400 + 5;
            var wal = new Codec.Buf();
            var p = new Codec.Buf();
            p.Byte((byte)'H');
            p.I64(db.Tiers.Raw.ChunkStart(now));
            p.U32(db.Interval);
            Rec(wal, p.RO());
            p.Clear();
            p.Byte((byte)'D');
            p.Varint(0);
            p.Varint(1);
            p.Str("x");
            Rec(wal, p.RO());
            for (int slot = 0; slot < 3; slot++)
            {
                p.Clear();
                p.Byte((byte)'S');
                p.Varint((ulong)slot);
                p.Varint(1);
                p.Varint(ulong.MaxValue - 1);
                Rec(wal, p.RO());
            }
            Sys.WriteAtomic(root, "wal", wal.RO());
            db.Recover(now);
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void WalReplayIgnoresAbsurdHeaderStart()
    {
        string root = Store.TmpDir("walstart");
        try
        {
            long now = 1_796_594_400 + 5;
            foreach (long start in new[] { long.MaxValue - 100, long.MinValue + 7, 1_796_594_400 })
            {
                var reg = new Series.Registry();
                using var db = new Db(root, new Store.Tiers(), reg) { Log = Quiet };
                var wal = new Codec.Buf();
                var p = new Codec.Buf();
                p.Byte((byte)'H');
                p.I64(start);
                p.U32(db.Interval);
                Rec(wal, p.RO());
                p.Clear();
                p.Byte((byte)'D');
                p.Varint(0);
                p.Varint(0);
                p.Str("x");
                Rec(wal, p.RO());
                p.Clear();
                p.Byte((byte)'S');
                p.Varint(3599);
                p.Varint(1);
                p.Varint(5);
                Rec(wal, p.RO());
                Sys.WriteAtomic(root, "wal", wal.RO());
                db.Recover(now);
                T.Eq(db.Tiers.Raw.ChunkStart(now), db.OpenStart);
                if (reg.Find("x") is uint id)
                {
                    T.True(Sys.SaneTime(start));
                    T.Eq(1u, reg.Get(id).Scale);
                    T.Eq(2L, db.ValueAt(id, start + 3599));
                    db.Append(now + 1, new long[] { 7 });
                }
                else
                {
                    T.False(Sys.SaneTime(start));
                    db.Append(now + 1, Array.Empty<long>());
                }
            }
        }
        finally { Store.RmTree(root); }
    }
}

public static class ProtoTests
{
    [Test]
    public static void ResultFrameRoundTrip()
    {
        var res = Store.NewResult(new[] { "cpu", "mem.used" }, 1000, 1060, 10, "raw");
        res.Series[0].Scale = 10;
        res.Series[0].Aggs[0].AddRaw(55);
        res.Series[0].Aggs[0].AddRaw(65);
        var b = new Codec.Buf();
        Proto.EncodeResult(b, res);
        uint n = BinaryPrimitives.ReadUInt32LittleEndian(b.RO());
        T.Eq((int)n + 4, b.Len);
        T.Eq((byte)'R', b.Data[4]);
        var f = Proto.DecodeResult(b.Data, 5, b.Len - 5);
        T.Eq(6u, f.Nb);
        T.Eq("raw", f.Tier);
        var cpu = f.Find("cpu")!;
        T.Eq(10u, cpu.Scale);
        T.Eq(2, cpu.B[0].N);
        T.Eq(60, cpu.B[0].Avg);
        T.Eq(Proto.NONE, cpu.B[1].Avg);
    }

    [Test]
    public static void ResultEncodingSaturatesExtremeAverages()
    {
        var res = Store.NewResult(new[] { "x" }, 0, 60, 60, "1m");
        long big = long.MaxValue;
        res.Series[0].Aggs[0].AddRollup(big, big, big, big);
        res.Series[0].Aggs[0].AddRollup(big, big, big, big);
        var b = new Codec.Buf();
        Proto.EncodeResult(b, res);
        var f = Proto.DecodeResult(b.Data, 5, b.Len - 5);
        T.Eq(int.MaxValue, f.Series[0].B[0].Avg);
        T.Eq(int.MaxValue, f.Series[0].B[0].N);
    }

    [Test]
    public static unsafe void SendToClosedDaemonMarksConnectionLost()
    {
        int* fds = stackalloc int[2];
        T.Eq(0, Libc.socketpair(Libc.AF_UNIX, Libc.SOCK_STREAM, 0, fds));
        Sys.Close(fds[1]);
        using var cn = new Proto.Conn(fds[0]);
        bool threw = false;
        for (int i = 0; i < 16 && !threw; i++)
        {
            try { cn.Send(new byte[] { 1, 0, 0, 0, (byte)'i' }); } catch (ZErr) { threw = true; }
            if (!threw && OperatingSystem.IsWindows()) System.Threading.Thread.Sleep(5);
        }
        T.True(threw, "send failed");
        T.True(cn.Broken, "broken");
    }

    [Test]
    public static void CheckQueryRejectsExtremeOrOversizedRanges()
    {
        var names = new[] { "cpu", "mem.used" };
        Proto.CheckQuery(1_800_000_000, 1_800_003_600, 1, names);
        T.Throws("BadRange", () => Proto.CheckQuery(long.MinValue, long.MaxValue, 1, names));
        T.Throws("BadRange", () => Proto.CheckQuery(long.MinValue, 0, uint.MaxValue, names));
        T.Throws("BadRange", () => Proto.CheckQuery(0, long.MaxValue, uint.MaxValue, names));
        T.Throws("BadRange", () => Proto.CheckQuery(5, 5, 1, names));
        T.Throws("BadRange", () => Proto.CheckQuery(0, 200_001, 1, names));
        Proto.CheckQuery(0, 200_000, 1, new[] { "cpu" });
        var many = new string[80];
        Array.Fill(many, "x");
        T.Throws("TooLarge", () => Proto.CheckQuery(0, 200_000, 1, many));
        Proto.CheckQuery(0, 3600, 1, many);
    }
}

public static class PlugTests
{
    [Test]
    public static void ParsePower()
    {
        T.Eq((double?)12.3, Plug.ParsePower(Plug.Kind.Shelly, "{\"id\":0,\"source\":\"init\",\"output\":true,\"apower\":12.3,\"voltage\":230.1}"));
        T.Eq((double?)101.5, Plug.ParsePower(Plug.Kind.Shelly1, "{\"power\":101.5,\"overpower\":0.00,\"is_valid\":true}"));
        T.Eq((double?)87, Plug.ParsePower(Plug.Kind.Tasmota, "{\"StatusSNS\":{\"Time\":\"x\",\"ENERGY\":{\"Total\":1.2,\"Power\":87,\"Voltage\":231}}}"));
        T.True(Plug.ParsePower(Plug.Kind.Shelly, "{\"power\":5}") == null);
    }
}

public static unsafe class DaemonTests
{
    static (int, int) Pair()
    {
        int* fds = stackalloc int[2];
        if (Libc.socketpair(Libc.AF_UNIX, Libc.SOCK_STREAM, 0, fds) != 0) throw new ZErr("SocketPair");
        return (fds[0], fds[1]);
    }

    [Test]
    public static void IdleClientsClosedAndEvicted()
    {
        using var s = new Daemon.Server();
        var peers = new List<int>();
        try
        {
            for (int i = 0; i < Daemon.MaxClients; i++)
            {
                var (a, b) = Pair();
                peers.Add(b);
                s.AddClient(a, true, 1000 + (ulong)i);
            }
            s.Clients[0].Subscribed = true;
            int subFd = s.Clients[0].Fd;
            int oldestIdleFd = s.Clients[1].Fd;
            {
                var (a, b) = Pair();
                peers.Add(b);
                s.AddClient(a, true, 5000);
            }
            T.Eq(Daemon.MaxClients, s.Clients.Count);
            bool haveSub = false;
            foreach (var cl in s.Clients)
            {
                T.True(cl.Fd != oldestIdleFd);
                if (cl.Fd == subFd) haveSub = true;
            }
            T.True(haveSub);
            foreach (var cl in s.Clients) cl.Subscribed = true;
            {
                var (a, b) = Pair();
                peers.Add(b);
                T.Throws("Full", () => s.AddClient(a, true, 6000));
            }
            T.Eq(Daemon.MaxClients, s.Clients.Count);
            for (int i = 1; i < s.Clients.Count; i++) s.Clients[i].Subscribed = false;
            s.SweepIdle(5000 + Daemon.IdleNs - 1);
            s.Reap();
            T.Eq(2, s.Clients.Count);
            s.SweepIdle(5000 + Daemon.IdleNs);
            s.Reap();
            T.Eq(1, s.Clients.Count);
            T.Eq(subFd, s.Clients[0].Fd);
            s.SweepIdle(ulong.MaxValue);
            s.Reap();
            T.Eq(1, s.Clients.Count);
        }
        finally { foreach (int p in peers) Sys.Close(p); }
    }

    [Test]
    public static void RequestOfExactly1MiBIsServed()
    {
        using var s = new Daemon.Server();
        foreach (uint len in new uint[] { Daemon.MaxReq, Daemon.MaxReq + 1 })
        {
            var (a, b) = Pair();
            try
            {
                Daemon.SetNonblock(b);
                s.AddClient(a, false, 0);
                var cl = s.Clients[s.Clients.Count - 1];
                var frame = new byte[4 + len];
                BinaryPrimitives.WriteUInt32LittleEndian(frame, len);
                frame[4] = (byte)'i';
                int sent = 0;
                Daemon.Frame? got = null;
                while (!cl.Dead && got == null)
                {
                    if (sent < frame.Length)
                    {
                        fixed (byte* p = frame)
                        {
                            nint n = Libc.write(b, p + sent, frame.Length - sent);
                            if (n > 0) sent += (int)n;
                        }
                    }
                    s.ReadInput(cl);
                    got = Daemon.Server.NextFrame(cl);
                }
                if (len == Daemon.MaxReq)
                {
                    T.False(cl.Dead);
                    T.Eq((byte)'i', got!.Value.Ty);
                    T.Eq(Daemon.MaxReq - 1, got.Value.Len);
                    Daemon.Server.Consume(cl, got.Value);
                    T.Eq(0, cl.InLen);
                }
                else T.True(cl.Dead);
            }
            finally { Sys.Close(b); }
        }
    }

    [Test]
    public static void AnswerOverBacklogIsDelivered()
    {
        // Windows' loopback sockets take the whole 11 MiB answer into the
        // kernel at once, so the back-pressure this checks never starts there
        // (same skip as src/daemon.rs #[cfg(unix)]).
        if (OperatingSystem.IsWindows()) return;
        using var s = new Daemon.Server();
        var (a, b) = Pair();
        try
        {
            s.AddClient(a, false, 0);
            var cl = s.Clients[0];
            var names = new string[65535];
            Array.Fill(names, "x");
            Proto.CheckQuery(0, 10, 1, names);
            int answerLen = 11 << 20;
            cl.Out.Ensure(answerLen);
            cl.Out.Data.AsSpan(0, answerLen).Fill((byte)'R');
            cl.Out.Len = answerLen;
            var req = new byte[] { 1, 0, 0, 0, (byte)'i' };
            fixed (byte* p = req) T.Eq((nint)5, Libc.write(b, p, 5));
            s.ReadInput(cl);
            Daemon.Server.FlushClient(cl);
            T.False(cl.Dead);
            T.True(cl.Pending() > Daemon.MaxOut);
            T.True(Daemon.Server.NextFrame(cl) == null);
            Daemon.SetNonblock(b);
            var buf = new byte[65536];
            long got = 0;
            while (got < answerLen)
            {
                fixed (byte* p = buf)
                {
                    nint n = Libc.read(b, p, buf.Length);
                    if (n > 0) got += n;
                }
                Daemon.Server.FlushClient(cl);
                T.False(cl.Dead);
            }
            s.ReadInput(cl);
            T.Eq((byte)'i', Daemon.Server.NextFrame(cl)!.Value.Ty);
            int extra = (int)Daemon.MaxOutHard + (4 << 20);
            cl.Out.Ensure(extra);
            cl.Out.Data.AsSpan(cl.Out.Len, extra).Fill((byte)'L');
            cl.Out.Len += extra;
            Daemon.Server.FlushClient(cl);
            T.True(cl.Dead);
        }
        finally { Sys.Close(b); }
    }
}

public static class MainTests
{
    [Test]
    public static void CommandIsFoundAfterOptions()
    {
        var p = Program.SplitArgs(new[] { "--data", "D", "daemon" })!;
        T.Eq(1, p.Count);
        T.Eq("daemon", p[0]);
        p = Program.SplitArgs(new[] { "--config=X", "status" })!;
        T.Eq("status", p[0]);
        p = Program.SplitArgs(new[] { "import-host-telemetry", "--data", "D", "DIR" })!;
        T.Eq(2, p.Count);
        T.Eq("DIR", p[1]);
        p = Program.SplitArgs(new[] { "--data", "D", "import-host-telemetry", "DIR" })!;
        T.Eq("import-host-telemetry", p[0]);
        T.Eq("DIR", p[1]);
        p = Program.SplitArgs(new[] { "--dump", "80x24", "--host", "h" })!;
        T.Eq(0, p.Count);
        T.True(Program.SplitArgs(new[] { "status", "--nope" }) == null);
    }
}
