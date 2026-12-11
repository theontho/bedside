// Tests of collect_macos.zig (ported) plus a live run of the collector on a
// Mac: CS_MACOS_PRINT=1 prints the bench-sample line (name=value/scale) to
// diff the series names, order and scales against `vitals-zig bench-sample`.
using System;
using System.Text;

namespace Vitals.Tests;

public static class CollectMacosTests
{
    [Test]
    public static void ClassifyTemp()
    {
        T.Eq<CollectMacos.TempKind?>(CollectMacos.TempKind.Cpu, CollectMacos.ClassifyTemp("PMU tdie3"));
        T.Eq<CollectMacos.TempKind?>(CollectMacos.TempKind.Gpu, CollectMacos.ClassifyTemp("PMU TP2g"));
        T.Eq<CollectMacos.TempKind?>(null, CollectMacos.ClassifyTemp("PMU TP2s"));
        T.Eq<CollectMacos.TempKind?>(CollectMacos.TempKind.Cpu, CollectMacos.ClassifyTemp("pACC MTR Temp Sensor4"));
        T.Eq<CollectMacos.TempKind?>(CollectMacos.TempKind.Gpu, CollectMacos.ClassifyTemp("GPU MTR Temp Sensor1"));
        T.Eq<CollectMacos.TempKind?>(CollectMacos.TempKind.Batt, CollectMacos.ClassifyTemp("gas gauge battery"));
    }

    [Test]
    public static void NaNTemperaturesAreNotPlausible()
    {
        // regression: NaN passed `v <= 0 or v > 150` and reached @intFromFloat
        T.False(CollectMacos.Mac.PlausibleTemp(double.NaN));
        T.False(CollectMacos.Mac.PlausibleTemp(double.PositiveInfinity));
        T.False(CollectMacos.Mac.PlausibleTemp(0));
        T.True(CollectMacos.Mac.PlausibleTemp(45.5));
        // and a NaN that still got through is not stored
        var smp = new Series.Sample();
        smp.Reset(1, 0);
        smp.SetF(0, 1, double.NaN);
        T.Eq(Codec.MISSING, smp.Get(0));
    }

    /// The bench-sample line of main.zig for the last of `n` samples.
    public static string BenchLine(Series.Registry reg, Series.Sample s)
    {
        var sb = new StringBuilder();
        for (int i = 0; i < reg.List.Count; i++)
        {
            var sr = reg.List[i];
            long v = s.Get((uint)i);
            if (v == Series.MISSING) sb.Append(sr.Name + "=-  ");
            else sb.Append(sr.Name + "=" + Z.D(v) + "/" + Z.D(sr.Scale) + "  ");
        }
        return sb.ToString();
    }

    [Test]
    public static void LiveCollector()
    {
        if (!OperatingSystem.IsMacOS()) return;
        var reg = new Series.Registry();
        using var col = new CollectMacos.Mac(reg);
        var s = new Series.Sample();
        s.Reset(reg.Count(), Sys.Now());
        col.Sample(s);
        int n = int.TryParse(Environment.GetEnvironmentVariable("CS_MACOS_N"), out int nn) ? nn : 3;
        for (int i = 0; i < n; i++)
        {
            Sys.SleepMs(100);
            s.Reset(reg.Count(), Sys.Now());
            col.Sample(s);
        }
        T.True(s.Get(reg.Find("cpu")!.Value) != Series.MISSING, "cpu measured");
        T.True(s.Get(reg.Find("mem.total")!.Value) > 0, "mem.total");
        var info = new Codec.Buf();
        col.Info(info);
        string it = B.FromBytes(info.RO());
        T.True(it.StartsWith("os=macos\n", StringComparison.Ordinal), "info starts with os=macos");
        var sens = new Codec.Buf();
        col.SensorList(sens, s);
        if (Environment.GetEnvironmentVariable("CS_MACOS_PRINT") == "1")
        {
            Console.WriteLine(reg.Count() + " series");
            Console.WriteLine(BenchLine(reg, s));
            Console.Write("--- info\n" + it);
            Console.Write("--- sensors\n" + B.FromBytes(sens.RO()));
        }
    }

    [Test]
    public static void LiveCollectorSteadyStateDoesNotGrow()
    {
        if (!OperatingSystem.IsMacOS()) return;
        int loops = int.TryParse(Environment.GetEnvironmentVariable("CS_MACOS_LEAK_N"), out int ln) ? ln : 0;
        if (loops == 0) return; // opt-in: run with `leaks` or watch RSS
        var reg = new Series.Registry();
        using var col = new CollectMacos.Mac(reg);
        var s = new Series.Sample();
        for (int i = 0; i < loops; i++)
        {
            s.Reset(reg.Count(), Sys.Now());
            col.Sample(s);
            var b = new Codec.Buf();
            col.SensorList(b, s);
            Sys.SleepMs(20);
        }
    }
}
