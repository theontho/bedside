// Tests of energy.zig.
using System;
using System.Collections.Generic;

namespace Vitals.Tests;

public static class EnergyTests
{
    static Func<string, double?> L(params (string, double)[] vals) => n =>
    {
        foreach (var v in vals) if (v.Item1 == n) return v.Item2;
        return null;
    };

    [Test]
    public static void WallRules()
    {
        var names = new[] { "p.pkg", "g0.pw", "g0.pl", "cpu" };
        var a = Energy.Wall_(L(("p.pkg", 70), ("g0.pw", 200)), names, new Energy.Params { BaselineWatts = 30, PsuEfficiency = 0.75 })!.Value;
        T.Near(400, a.W, 1e-9);
        T.Eq(Energy.Method.Estimate, a.Method);
        var b = Energy.Wall_(L(("p.sys", 20), ("p.cpu", 5)), names, new Energy.Params())!.Value;
        T.Eq(Energy.Method.System, b.Method);
        T.True(Energy.Wall_(L(), names, new Energy.Params()) == null);
        T.True(!Energy.IsGpuPower("g0.pl") && Energy.IsGpuPower("a1.pw"));
    }

    [Test]
    public static void NanEfficiencyIsTheFloorLikeZigMax()
    {
        // Zig's @max(NaN, 0.1) is 0.1 (Math.Max would give NaN)
        var w = Energy.Wall_(L(("p.apu", 10)), Array.Empty<string>(), new Energy.Params { BaselineWatts = 0, PsuEfficiency = double.NaN })!.Value;
        T.Near(100, w.W, 1e-9);
    }
}
