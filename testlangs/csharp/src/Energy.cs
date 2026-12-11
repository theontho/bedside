// energy.zig: whole-machine ("wall") power from the recorded series, shared
// by the TUI cost line, `summary` and `export`. Rules, in order:
//   1. p.wall (smart plug)                       -> measured at the wall
//   2. p.sys  (macOS battery controller)         -> whole machine, DC side
//   3. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency
//      parts = p.apu, or p.cpu + p.gpu + p.ane + p.dram (Apple without
//      battery telemetry), or p.pkg + every gN.pw / aN.pw.
using System;
using System.Collections.Generic;

namespace Vitals;

public static class Energy
{
    public enum Method { Plug, System, Estimate }

    /// energy.Wall (the function `wall` is `Wall_`: a member cannot share the type's name).
    public readonly struct Wall
    {
        public readonly double W;
        public readonly Method Method;
        public Wall(double w, Method m) { W = w; Method = m; }
    }

    public sealed class Params
    {
        public double BaselineWatts = 30;
        public double PsuEfficiency = 0.9;
    }

    /// Zig's @max on floats: a NaN operand yields the other one.
    static double FMax(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Max(a, b);

    /// `look(name)` gives the real value of a series (null: none in this
    /// bucket); `names` lists the series present (to find GPU power series).
    public static Wall? Wall_(Func<string, double?> look, IReadOnlyList<string> names, Params p)
    {
        if (look("p.wall") is double pw) return new Wall(pw, Method.Plug);
        if (look("p.sys") is double ps) return new Wall(ps, Method.System);
        double? parts = null;
        if (look("p.apu") is double apu)
        {
            parts = apu;
        }
        else if (look("p.cpu") is double cpu)
        {
            parts = cpu + (look("p.gpu") ?? 0) + (look("p.ane") ?? 0) + (look("p.dram") ?? 0);
        }
        else
        {
            if (look("p.pkg") is double pkg) parts = pkg;
            foreach (var n in names)
            {
                if (!IsGpuPower(n)) continue;
                if (look(n) is double w) parts = (parts ?? 0) + w;
            }
        }
        if (parts is not double m) return null;
        return new Wall((m + p.BaselineWatts) / FMax(p.PsuEfficiency, 0.1), Method.Estimate);
    }

    /// gN.pw (NVIDIA) and aN.pw (discrete AMD).
    public static bool IsGpuPower(string n)
    {
        if (n.Length < 5 || !(n[0] == 'g' || n[0] == 'a') || !B.IsDigit(n[1])) return false;
        return B.EndsWith(n, ".pw");
    }

    static readonly string[] Fixed = { "p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg" };

    /// The series `Wall_` may read, for a query.
    public static void Inputs(IReadOnlyList<string> names, List<string> output)
    {
        foreach (var n in names)
        {
            bool want = IsGpuPower(n);
            foreach (var f in Fixed) want = want || n == f;
            if (want) output.Add(n);
        }
    }

    public static string MethodText(Method m) => m switch
    {
        Method.Plug => "measured at the wall (smart plug)",
        Method.System => "whole machine (battery controller)",
        _ => "estimated: (measured parts + baseline) / PSU efficiency",
    };

    /// @tagName
    public static string TagName(Method m) => m switch
    {
        Method.Plug => "plug",
        Method.System => "system",
        _ => "estimate",
    };
}
