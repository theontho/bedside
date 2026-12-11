// series.zig: series registry, samples and naming conventions.
using System;
using System.Collections.Generic;

namespace Vitals;

/// One series: a name and the scale its integers are stored with.
public sealed class Series
{
    public const long MISSING = Codec.MISSING;

    public string Name;
    public uint Scale;

    public Series(string name, uint scale) { Name = name; Scale = scale; }

    public sealed class Registry
    {
        public List<Series> List = new();
        readonly Dictionary<string, uint> index = new();
        /// Bumped whenever a series is added (clients resend the directory).
        public uint Generation;

        public int Count() => List.Count;
        public uint? Find(string name) => index.TryGetValue(name, out uint id) ? id : null;
        /// The id for `name`, adding it when new.
        public uint Add(string name, uint scale)
        {
            if (Find(name) is uint id) return id;
            List.Add(new Series(name, scale));
            index[name] = (uint)(List.Count - 1);
            Generation = unchecked(Generation + 1);
            return (uint)(List.Count - 1);
        }
        public Series Get(uint id) => List[(int)id];
    }

    /// A sample: one value per registry id (MISSING when not measured).
    public sealed class Sample
    {
        public long T;
        public long[] Vals = Array.Empty<long>();
        public int N;

        public void Reset(int n, long t)
        {
            if (Vals.Length < n) Vals = new long[Math.Max(n, Vals.Length * 2)];
            N = n;
            Vals.AsSpan(0, n).Fill(MISSING);
            T = t;
        }
        public void Set(uint id, long v)
        {
            while (id >= N)
            {
                if (N == Vals.Length) Array.Resize(ref Vals, Math.Max(16, Vals.Length * 2));
                Vals[N++] = MISSING;
            }
            Vals[id] = v;
        }
        /// Store a real value: stored = round(v * scale).
        public void SetF(uint id, uint scale, double v)
        {
            if (!double.IsFinite(v)) return;
            Set(id, (long)Math.Round(Math.Clamp(v * scale, -2e9, 2e9), MidpointRounding.AwayFromZero));
        }
        public long Get(uint id) => id < N ? Vals[id] : MISSING;
        public ReadOnlySpan<long> Items => Vals.AsSpan(0, N);
    }

    public enum Unit { Pct, Mib, Kibps, Watts, Celsius, Count, Mhz, Load, Ratio, Mbytes, Rpm, None }

    /// Infer a display unit from a series name (docs/FORMAT.md, "Series names").
    public static Unit UnitOf(string name)
    {
        bool sw(string p) => name.StartsWith(p, StringComparison.Ordinal);
        bool ew(string p) => name.EndsWith(p, StringComparison.Ordinal);
        if (sw("p.") || name == "batt.w") return Unit.Watts;
        if (sw("fan.")) return Unit.Rpm;
        if (sw("t.") || ew(".temp")) return Unit.Celsius;
        if (sw("n.") && (ew(".rxtot") || ew(".txtot"))) return Unit.Mib;
        if (name == "cpu.mhz") return Unit.Mhz;
        if (sw("n.") || (sw("d.") && (ew(".r") || ew(".w")))) return Unit.Kibps;
        if (sw("d.") && ew(".u")) return Unit.Pct;
        if (sw("mem.") || sw("swap.used") || sw("swap.total") || sw("zram.") || name == "arc.size") return Unit.Mib;
        if (sw("g") && (ew(".mem") || ew(".memt"))) return Unit.Mib;
        if (sw("g") && (ew(".pw") || ew(".pl"))) return Unit.Watts;
        if (sw("g") && ew(".t")) return Unit.Celsius;
        if (sw("g") && (ew(".sm") || ew(".mclk"))) return Unit.Mhz;
        if (name == "load1" || name == "load5" || name == "load15") return Unit.Load;
        if (sw("cpu") || sw("c.") || sw("psi.") || name == "arc.hit" || ew(".u") || ew(".mu") || name == "batt") return Unit.Pct;
        return Unit.Count;
    }

    public static string UnitSuffix(Unit u) => u switch
    {
        Unit.Pct => "%",
        Unit.Mib => "MiB",
        Unit.Kibps => "KiB/s",
        Unit.Watts => "W",
        Unit.Celsius => "C",
        Unit.Mhz => "MHz",
        Unit.Mbytes => "MB",
        Unit.Rpm => "rpm",
        _ => "",
    };

    /// Default "% time at or above" thresholds for summary.
    public static double? DefaultThreshold(string name)
    {
        bool sw(string p) => name.StartsWith(p, StringComparison.Ordinal);
        bool ew(string p) => name.EndsWith(p, StringComparison.Ordinal);
        if (name == "cpu") return 90;
        if (name == "t.cpu") return 85;
        if (sw("g") && ew(".t")) return 80;
        if (sw("g") && ew(".u")) return 90;
        if (sw("psi.mem")) return 10;
        if (sw("psi.io")) return 20;
        if (sw("d.") && ew(".u")) return 90;
        return null;
    }
}
