// report.zig: `vitals summary`, `vitals jobs` and `vitals export`.
//
// Data comes from the daemon (local socket, or `--host` name/address), which
// includes the open hour; without a daemon the local chunk files are read
// directly (the last, unsealed hour is then missing).
using System;
using System.Buffers.Binary;
using System.Collections.Generic;

namespace Vitals;

public static class Report
{
    /// Max buckets per series fetched for statistics (percentiles use bucket
    /// averages, so they are exact while one bucket holds one sample).
    const int MaxBuckets = 50_000;

    static readonly string Dot = B.U("  ·  ");
    static readonly string Arrow = B.U(" → ");

    /// Zig's @max/@min on floats: a NaN operand yields the other one.
    static double FMax(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Max(a, b);
    static double FMin(double a, double b) => double.IsNaN(a) ? b : double.IsNaN(b) ? a : Math.Min(a, b);

    public sealed class Source : IDisposable
    {
        public Config Cfg;
        public Proto.Conn? Conn;
        public string InfoText = "";
        public string[] Names = Array.Empty<string>();
        public uint Interval = 1;
        public string Label = "";

        public Source(Config cfg) { Cfg = cfg; }

        public static Source Open(Config cfg, string? hostArg)
        {
            var s = new Source(cfg);
            try
            {
                string addr = cfg.Socket;
                if (hostArg is string h)
                {
                    addr = h;
                    foreach (var ho in cfg.Hosts) if (ho.Name == h) addr = ho.Addr;
                }
                int fd;
                try { fd = Proto.Connect(addr); }
                catch (ZErr) { fd = -1; }
                if (fd >= 0)
                {
                    s.Conn = new Proto.Conn(fd);
                    var b = new Codec.Buf();
                    int at = Proto.Begin(b, (byte)'i');
                    Proto.End(b, at);
                    at = Proto.Begin(b, (byte)'s');
                    Proto.End(b, at);
                    s.Conn.Send(b.RO());
                    s.InfoText = B.FromBytes(s.Conn.Await(Proto.Resp.Info, 5000));
                    var dir = s.Conn.Await(Proto.Resp.Directory, 5000);
                    // close and reconnect without the live subscription
                    s.Conn.Dispose();
                    s.Conn = null;
                    s.Conn = new Proto.Conn(Proto.Connect(addr));
                    var r = new Codec.Reader(dir);
                    r.U32();
                    int n = r.U16();
                    s.Names = new string[n];
                    for (int i = 0; i < n; i++)
                    {
                        s.Names[i] = Proto.ReadStr16(ref r);
                        r.U32();
                    }
                    s.Interval = RemoteInterval(s.Num("interval"));
                    s.Label = s.Get("host") ?? addr;
                }
                else
                {
                    if (hostArg != null)
                    {
                        Sys.Eprint("vitals: cannot connect to " + addr + "\n");
                        throw new ZErr("Connect");
                    }
                    s.Names = LocalNames(cfg.DataDir);
                    s.Interval = cfg.Interval;
                    s.Label = Sys.Hostname() + " (files; open hour not included)";
                    // bufPrint into a 256-byte buffer
                    string info = "baseline_watts=" + Z.D(cfg.BaselineWatts) + "\npsu_efficiency=" + Z.D(cfg.PsuEfficiency) + "\ncurrency=" + cfg.Currency + "\n";
                    if (info.Length > 256) throw new ZErr("NoSpaceLeft");
                    if (cfg.PricePerKwh is double p)
                    {
                        string pl = "price_per_kwh=" + Z.D(p) + "\n";
                        if (pl.Length > 256) throw new ZErr("NoSpaceLeft");
                        info += pl;
                    }
                    s.InfoText = info;
                }
                return s;
            }
            catch
            {
                s.Dispose();
                throw;
            }
        }

        public void Dispose()
        {
            Conn?.Dispose();
            Conn = null;
        }

        public string? Get(string key)
        {
            foreach (var line in InfoText.Split('\n'))
            {
                int eq = line.IndexOf('=');
                if (eq < 0) continue;
                if (line.Substring(0, eq) == key) return line.Substring(eq + 1);
            }
            return null;
        }

        public double? Num(string key) => Get(key) is string v ? B.ParseF64(v) : null;

        public Energy.Params Params() => new() { BaselineWatts = Num("baseline_watts") ?? 30, PsuEfficiency = Num("psu_efficiency") ?? 0.9 };

        /// Query buckets.
        public Proto.RFrame Query(IReadOnlyList<string> names, long start, long end, uint step)
        {
            if (Conn != null)
            {
                var b = new Codec.Buf();
                Proto.EncodeQuery(b, start, end, step, names);
                Conn.Send(b.RO());
                var payload = Conn.Await(Proto.Resp.Result, 60_000);
                var f = Proto.DecodeResult(payload);
                // callers index series by position: a daemon must answer every name
                if (f.Series.Length != names.Count) throw new ZErr("Corrupt");
                return f;
            }
            // the daemon's limits: a huge --since must not allocate gigabytes
            Proto.CheckQuery(start, end, step, names);
            var tier = Store.PickTier(Cfg.Tiers, start, step, Sys.Now());
            var res = Store.NewResult(names, start, end, step, tier.Name);
            Store.QueryFiles(Cfg.DataDir, tier, res);
            return ToFrame(res);
        }

        public string JobsJson(long since)
        {
            if (Conn != null)
            {
                var b = new byte[13];
                BinaryPrimitives.WriteUInt32LittleEndian(b, 9);
                b[4] = (byte)'j';
                BinaryPrimitives.WriteInt64LittleEndian(b.AsSpan(5), since);
                Conn.Send(b);
                return B.FromBytes(Conn.Await(Proto.Resp.Jobs, 30_000));
            }
            var output = new Codec.Buf();
            output.Text("{\"live\":[],\"done\":[");
            string dir = Cfg.DataDir + "/jobs";
            if (dir.Length > 1024) throw new ZErr("NoSpaceLeft");
            global::Vitals.Jobs.AppendSummaries(dir, since, output);
            output.Text("]}");
            return output.ToString();
        }
    }

    static Proto.RFrame ToFrame(Store.Result res)
    {
        var f = new Proto.RFrame { Start = res.Start, Step = res.Step, Nb = (uint)res.Nb, Tier = res.Tier, Series = new Proto.RSeries[res.Series.Length] };
        for (int k = 0; k < res.Series.Length; k++)
        {
            var sr = res.Series[k];
            var fs = new Proto.RSeries { Name = sr.Name, Scale = sr.Scale == 0 ? 1 : sr.Scale, B = new Proto.Bucket[res.Nb] };
            for (int i = 0; i < res.Nb; i++)
            {
                var ag = sr.Aggs[i];
                if (ag.N == 0)
                {
                    fs.B[i] = new Proto.Bucket { N = 0, Min = Proto.NONE, Avg = Proto.NONE, Max = Proto.NONE };
                }
                else
                {
                    fs.B[i] = new Proto.Bucket
                    {
                        N = (int)Math.Min(ag.N, int.MaxValue),
                        Min = Proto.Clamp32(ag.Min),
                        Avg = Proto.Clamp32(Sys.SatI64(Z.Round(ag.Sum / (double)ag.N))),
                        Max = Proto.Clamp32(ag.Max),
                    };
                }
            }
            f.Series[k] = fs;
        }
        return f;
    }

    /// Series names from the newest raw chunks (no daemon running).
    static string[] LocalNames(string root)
    {
        string dir = Store.TierDir(root, "raw");
        var starts = Store.ListChunks(dir);
        var list = new List<string>();
        int i = starts.Length;
        for (int seen = 0; i > 0 && seen < 3; seen++)
        {
            i--;
            byte[] data;
            try { data = Store.ReadChunk(dir, starts[i]); } catch (ZErr) { continue; }
            Store.ChunkReader cr;
            try { cr = Store.ChunkReader.Open(data); } catch (ZErr) { continue; }
            while (cr.NextOrNull() is Store.Entry e)
            {
                if (!list.Contains(e.Name)) list.Add(e.Name);
            }
        }
        return list.ToArray();
    }

    /// The daemon's sampling interval, clamped to 1 s .. 1 day: 0 divided by
    /// zero in `summary`, and a huge value panicked the float-to-int cast.
    public static uint RemoteInterval(double? v) => (uint)Math.Max(1, Sys.ClampUsize(v ?? 1, 86400));

    static double Real(int v, uint scale) => (double)v / (double)Math.Max(scale, 1u);

    public static uint PickStep(uint interval, long span, int cap)
    {
        long per = Z.DivFloor(Z.SatAdd(span, cap) - 1, cap);
        // at most a year per bucket (a span of thousands of years is not data)
        uint step = (uint)Math.Clamp(per, interval, 365 * 86400);
        // round to a whole multiple of the interval (and of a minute past an hour)
        if (step > 60) step = (step + 59) / 60 * 60;
        else step = (step + interval - 1) / interval * interval;
        return step;
    }

    static string FmtTime(long t)
    {
        var tm = Sys.LocalTm(t);
        return Z.D0(tm.year + 1900, 4) + "-" + Z.D0(tm.mon + 1, 2) + "-" + Z.D0(tm.mday, 2) + " " + Z.D0(tm.hour, 2) + ":" + Z.D0(tm.min, 2);
    }

    static long ParseSince(string? argsSince, string def)
    {
        string txt = argsSince ?? def;
        long now = Sys.Now();
        if (Sys.ParseTime(txt, now) is long t) return t;
        if (Sys.ParseDuration(txt) is not long d)
        {
            Sys.Eprint("vitals: bad --since '" + txt + "' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n");
            throw new ZErr("BadArgs");
        }
        return Sys.Now() - d;
    }

    static void JsonNum(Out output, double? v)
    {
        if (v is double x && double.IsFinite(x)) output.F(x, 3);
        else output.Write("null");
    }

    static void JsonStr(Out output, string s)
    {
        var b = new Codec.Buf();
        global::Vitals.Jobs.JsonStr(b, s);
        output.Write(b.ToString());
    }

    // ---------------------------------------------------------------- summary

    sealed class Stats
    {
        public string Name = "";
        public string Unit = "";
        public double Avg, P5, P50, P95, Max;
        public double? Thr;
        public double? Above; // % of time above thr
    }

    static double Q(double[] v, double p) => v[(int)(long)Z.Round(p * (double)(v.Length - 1))];

    static Stats? ComputeStats(Proto.RSeries s)
    {
        var vals = new List<double>();
        double sum = 0, n = 0, mx = double.NegativeInfinity;
        double? thr = Series.DefaultThreshold(s.Name);
        double above = 0;
        foreach (var bk in s.B)
        {
            if (bk.N <= 0) continue;
            double v = Real(bk.Avg, s.Scale);
            double w = bk.N;
            vals.Add(v);
            sum += v * w;
            n += w;
            mx = FMax(mx, Real(bk.Max, s.Scale));
            if (thr is double t && v > t) above += w;
        }
        if (vals.Count == 0) return null;
        var sorted = vals.ToArray();
        Array.Sort(sorted);
        return new Stats
        {
            Name = s.Name,
            Unit = Series.UnitSuffix(Series.UnitOf(s.Name)),
            Avg = sum / n,
            P5 = Q(sorted, 0.05),
            P50 = Q(sorted, 0.5),
            P95 = Q(sorted, 0.95),
            Max = mx,
            Thr = thr,
            Above = thr != null ? 100 * above / n : null,
        };
    }

    static bool SummaryWanted(string name) => !B.StartsWith(name, "c."); // per-core: see cpu

    sealed class EnergyStats
    {
        public double Kwh, CoveredS, AvgW;
        public double? IdleW;
        public Energy.Method? Method;
    }

    static Func<string, double?> Look(Proto.RFrame f, int i) => name =>
    {
        var s = f.Find(name);
        if (s == null) return null;
        var bk = s.B[i];
        if (bk.N <= 0) return null;
        return Real(bk.Avg, s.Scale);
    };

    static EnergyStats ComputeEnergy(Source src, long start, long end, uint step)
    {
        var inputs = new List<string>();
        Energy.Inputs(src.Names, inputs);
        var es = new EnergyStats();
        if (inputs.Count == 0) return es;
        var f = src.Query(inputs, start, end, step);
        var ws = new List<double>();
        var p = src.Params();
        double j = 0;
        for (int i = 0; i < (int)f.Nb; i++)
        {
            // samples in this bucket: the most-covered input
            int n = 0;
            foreach (var s in f.Series) n = Math.Max(n, s.B[i].N);
            if (n <= 0) continue;
            if (Energy.Wall_(Look(f, i), src.Names, p) is not Energy.Wall wl) continue;
            es.Method = wl.Method;
            double secs = (double)n * (double)src.Interval;
            // rollup buckets count samples of the underlying interval
            double covered = FMin(secs, (double)step);
            j += wl.W * covered;
            es.CoveredS += covered;
            ws.Add(wl.W);
        }
        es.Kwh = j / 3.6e6;
        if (es.CoveredS > 0) es.AvgW = j / es.CoveredS;
        if (ws.Count > 0)
        {
            var a = ws.ToArray();
            SortAsc(a);
            es.IdleW = a[(int)(long)Z.Round(0.05 * (double)(a.Length - 1))];
        }
        return es;
    }

    /// std.sort.asc(f64) with `<`: NaNs compare false both ways; an
    /// insertion sort (stable) matches std's for any input that has no NaN.
    static void SortAsc(double[] a)
    {
        for (int i = 1; i < a.Length; i++)
        {
            double x = a[i];
            int k = i;
            while (k > 0 && x < a[k - 1]) { a[k] = a[k - 1]; k--; }
            a[k] = x;
        }
    }

    public static void Summary(Config cfg, string? host, string? sinceArg, bool json)
    {
        using var src = Source.Open(cfg, host);
        long now = Sys.Now();
        long startRaw = ParseSince(sinceArg, "7d");
        long span = now - startRaw;
        uint step = PickStep(src.Interval, span, MaxBuckets);
        long start = startRaw - Z.Mod(startRaw, step);
        var stats = new List<Stats>();
        string tier = "";
        double coverage = 0;
        foreach (var name in src.Names)
        {
            if (!SummaryWanted(name)) continue;
            var f = src.Query(new[] { name }, start, now, step);
            tier = f.Tier;
            if (name == "cpu")
            {
                double n = 0;
                foreach (var bk in f.Series[0].B) if (bk.N > 0) n += bk.N;
                double perBucket = (double)step / (double)src.Interval;
                coverage = 100 * n / (perBucket * (double)f.Nb);
            }
            if (ComputeStats(f.Series[0]) is Stats st) stats.Add(st);
        }
        var es = ComputeEnergy(src, start, now, step);
        double? price = src.Num("price_per_kwh");
        string cur = src.Get("currency") ?? "$";
        var output = new Out();
        try
        {
            if (json)
            {
                output.Write("{\"host\":");
                JsonStr(output, src.Label);
                output.Write(",\"start\":" + Z.D(start) + ",\"end\":" + Z.D(now) + ",\"step\":" + Z.D(step) + ",\"tier\":");
                JsonStr(output, tier);
                output.Write(",\"coverage_pct\":");
                JsonNum(output, coverage);
                output.Write(",\"series\":[");
                for (int i = 0; i < stats.Count; i++)
                {
                    var s = stats[i];
                    if (i > 0) output.Write(",");
                    output.Write("{\"name\":");
                    JsonStr(output, s.Name);
                    output.Write(",\"unit\":");
                    JsonStr(output, s.Unit);
                    output.Write(",\"avg\":");
                    JsonNum(output, s.Avg);
                    output.Write(",\"p5\":");
                    JsonNum(output, s.P5);
                    output.Write(",\"p50\":");
                    JsonNum(output, s.P50);
                    output.Write(",\"p95\":");
                    JsonNum(output, s.P95);
                    output.Write(",\"max\":");
                    JsonNum(output, s.Max);
                    output.Write(",\"threshold\":");
                    JsonNum(output, s.Thr);
                    output.Write(",\"above_pct\":");
                    JsonNum(output, s.Above);
                    output.Write("}");
                }
                output.Write("],\"energy\":{\"kwh\":");
                JsonNum(output, es.Kwh);
                output.Write(",\"avg_w\":");
                JsonNum(output, es.AvgW);
                output.Write(",\"covered_s\":");
                JsonNum(output, es.CoveredS);
                output.Write(",\"cost\":");
                JsonNum(output, price is double pc ? es.Kwh * pc : null);
                output.Write(",\"currency\":");
                JsonStr(output, cur);
                output.Write(",\"idle_w\":");
                JsonNum(output, es.IdleW);
                output.Write(",\"idle_kwh_year\":");
                JsonNum(output, es.IdleW is double iw ? iw * 8.766 : null);
                output.Write(",\"idle_cost_year\":");
                JsonNum(output, es.IdleW is double iw2 && price is double p2 ? iw2 * 8.766 * p2 : null);
                output.Write(",\"method\":");
                JsonStr(output, es.Method is Energy.Method m ? Energy.TagName(m) : "none");
                output.Write("}}\n");
                return;
            }
            output.Write(src.Label + Dot + FmtTime(start) + Arrow + FmtTime(now) + Dot + "coverage " + Z.D(coverage, 1) + "%" + Dot + tier + " tier, " + Z.D(step) + "s buckets\n\n");
            output.Write(B.PadR("series", 18) + " " + B.PadL("unit", 6) + " " + B.PadL("avg", 9) + " " + B.PadL("p5", 9) + " " + B.PadL("p50", 9) + " " + B.PadL("p95", 9) + " " + B.PadL("max", 9) + "  time above\n");
            foreach (var s in stats)
            {
                string above = "";
                if (s.Above is double ap)
                {
                    above = B.PadL(Z.D(ap, 1), 5) + "% >" + Z.D(s.Thr!.Value);
                    if (above.Length > 48) above = ""; // bufPrint into 48 bytes
                }
                output.Write(B.PadR(s.Name, 18) + " " + B.PadL(s.Unit, 6) + " " + B.PadL(Z.D(s.Avg, 1), 9) + " " + B.PadL(Z.D(s.P5, 1), 9) + " " + B.PadL(Z.D(s.P50, 1), 9) + " " + B.PadL(Z.D(s.P95, 1), 9) + " " + B.PadL(Z.D(s.Max, 1), 9) + "  " + above + "\n");
            }
            output.Write("\n");
            if (es.Method is Energy.Method em)
            {
                output.Write("energy   " + Z.D(es.Kwh, 2) + " kWh over " + Z.D(es.CoveredS / 3600, 1) + " h" + Dot + "avg " + Z.D(es.AvgW, 0) + " W" + Dot + Energy.MethodText(em) + "\n");
                if (price is double p) output.Write("cost     " + cur + Z.D(es.Kwh * p, 2) + " at " + cur + Z.D(p) + "/kWh\n");
                if (es.IdleW is double w)
                {
                    output.Write("idle     floor (p5) " + Z.D(w, 0) + " W" + Dot + Z.D(w * 8.766, 0) + " kWh/year");
                    if (price is double p3) output.Write(Dot + cur + Z.D(w * 8.766 * p3, 0) + "/year");
                    output.Write("\n");
                }
            }
            else output.Write("energy   no power series recorded\n");
        }
        finally { output.Flush(); }
    }

    // ---------------------------------------------------------------- jobs

    public sealed class JobRow
    {
        public string Key = "";
        public long Count, Live;
        public double Wall, ResCoreS, UsedCoreS, P95Max, MemPeak, ResMem, VramPeak, GpuS, Wh, LastEnd;
    }

    /// Group the daemon's `J` reply into rows. The reply comes from the socket
    /// or the network: anything but an object is `Corrupt`.
    public static List<JobRow> JobRows(string text, string? keyField)
    {
        Json.Value v;
        try { v = Json.Parse(text); }
        catch (Json.Error) { throw new ZErr("Corrupt"); }
        if (v.Kind != Json.Kind.Object) throw new ZErr("Corrupt");
        var rows = new List<JobRow>();
        foreach (var part in new[] { "live", "done" })
        {
            if (v.Get(part) is not Json.Value arr) continue;
            if (arr.Kind != Json.Kind.Array) continue;
            foreach (var o in arr.Items!)
            {
                if (o.Kind != Json.Kind.Object) continue;
                string key = keyField is string k ? JStr(o.Get(k)) : JStr(o.Get("lease"));
                JobRow? row = null;
                if (keyField != null) foreach (var r0 in rows) if (r0.Key == key) row = r0;
                if (row == null)
                {
                    row = new JobRow { Key = keyField == null && JStr(o.Get("label")).Length > 0 ? JStr(o.Get("label")) : key };
                    rows.Add(row);
                }
                var r = row;
                double wall = JNum(o.Get("wall"));
                r.Count += 1;
                if (part == "live") r.Live += 1;
                r.Wall += wall;
                r.ResCoreS += JNum(o.Get("res_cores")) * wall;
                r.UsedCoreS += JNum(o.Get("cores_avg")) * wall;
                r.P95Max = FMax(r.P95Max, JNum(o.Get("cores_p95")));
                r.MemPeak = FMax(r.MemPeak, JNum(o.Get("mem_peak")));
                r.ResMem = FMax(r.ResMem, JNum(o.Get("res_mem")));
                r.VramPeak = FMax(r.VramPeak, JNum(o.Get("vram_peak")));
                r.GpuS += JNum(o.Get("gpu_active_s"));
                r.Wh += JNum(o.Get("e_wh"));
                r.LastEnd = FMax(r.LastEnd, o.Get("end") != null ? JNum(o.Get("end")) : (double)Sys.Now());
            }
        }
        return rows;
    }

    /// `vitals jobs` (the jobs module is `global::Vitals.Jobs` in this class).
    public static void Jobs(Config cfg, string? host, string? sinceArg, string? by, bool json)
    {
        using var src = Source.Open(cfg, host);
        long since = ParseSince(sinceArg, "7d");
        string text = src.JobsJson(since);
        var output = new Out();
        try
        {
            if (json && by == null)
            {
                output.Write(text);
                output.Write("\n");
                return;
            }
            string? keyField = null;
            if (by is string b)
            {
                if (b == "label" || b == "as" || b == "repo") keyField = b;
                else if (b == "agent" || b == "requester") keyField = "as";
                else
                {
                    Sys.Eprint("vitals: --by takes label, as (requester) or repo\n");
                    throw new ZErr("BadArgs");
                }
            }
            var rows = JobRows(text, keyField);
            // std.mem.sort is stable: an insertion sort keeps equal rows in order
            for (int i = 1; i < rows.Count; i++)
            {
                var x = rows[i];
                int k = i;
                while (k > 0 && x.Wh > rows[k - 1].Wh) { rows[k] = rows[k - 1]; k--; }
                rows[k] = x;
            }
            double? price = src.Num("price_per_kwh");
            string cur = src.Get("currency") ?? "$";
            if (json)
            {
                output.Write("[");
                for (int i = 0; i < rows.Count; i++)
                {
                    var r = rows[i];
                    if (i > 0) output.Write(",");
                    output.Write("{\"key\":");
                    JsonStr(output, r.Key);
                    output.Write(",\"jobs\":" + Z.D(r.Count) + ",\"live\":" + Z.D(r.Live) + ",\"wall_s\":" + Z.D(r.Wall, 0) + ",\"reserved_core_h\":" + Z.D(r.ResCoreS / 3600, 2) + ",\"used_core_h\":" + Z.D(r.UsedCoreS / 3600, 2) + ",\"cores_p95_max\":" + Z.D(r.P95Max, 2) + ",\"mem_peak\":" + Z.D(r.MemPeak, 0) + ",\"res_mem\":" + Z.D(r.ResMem, 0) + ",\"vram_peak\":" + Z.D(r.VramPeak, 0) + ",\"gpu_active_s\":" + Z.D(r.GpuS, 0) + ",\"wh\":" + Z.D(r.Wh, 2) + ",\"cost\":");
                    JsonNum(output, price is double p ? r.Wh / 1000 * p : null);
                    output.Write("}");
                }
                output.Write("]\n");
                return;
            }
            output.Write(src.Label + Dot + "jobs since " + FmtTime(since) + (src.Conn == null ? " (finished jobs only)" : "") + "\n\n");
            output.Write(B.PadR(keyField ?? "job", 30) + " " + B.PadL("n", 4) + " " + B.PadL("wall", 8) + " " + B.PadL("core-h used/res", 13) + " " + B.PadL("p95", 5) + " " + B.PadL("mem peak/res", 15) + " " + B.PadL("vram", 7) + " " + B.PadL("gpu-h", 6) + " " + B.PadL("energy", 9) + " " + B.PadL("cost", 8) + "\n");
            foreach (var r in rows)
            {
                string key = r.Key.Length == 0 ? "(none)" : Sys.Utf8Prefix(r.Key, 30);
                string cb = Cut(24, Z.D(r.UsedCoreS / 3600, 1) + "/" + Z.D(r.ResCoreS / 3600, 1), "");
                string mb = Cut(24, Bytes(16, r.MemPeak) + "/" + (r.ResMem > 0 ? Bytes(16, r.ResMem) : "-"), "");
                string vb = r.VramPeak > 0 ? Bytes(16, r.VramPeak) : "-";
                string eb = Cut(16, Z.D(r.Wh, 1) + "Wh", "");
                string kb = price is double p ? Cut(16, cur + Z.D(r.Wh / 1000 * p, 2), "") : "-";
                output.Write(B.PadR(key, 30) + " " + B.PadL(Z.D(r.Count), 4) + " " + B.PadL(Dur(16, r.Wall), 8) + " " + B.PadL(cb, 13) + " " + B.PadL(Z.D(r.P95Max, 1), 5) + " " + B.PadL(mb, 15) + " " + B.PadL(vb, 7) + " " + B.PadL(Z.D(r.GpuS / 3600, 1), 6) + " " + B.PadL(eb, 9) + " " + B.PadL(kb, 8) + (r.Live > 0 ? "  (running)" : "") + "\n");
            }
            if (rows.Count == 0) output.Write(NoJobsNote(text, src.Get("jobs")) + "\n");
        }
        finally { output.Flush(); }
    }

    /// std.fmt.bufPrint into a `cap`-byte buffer: the text, or `fallback` when it does not fit.
    static string Cut(int cap, string s, string fallback) => s.Length > cap ? fallback : s;

    /// Why `vitals jobs` lists nothing: tracking off (info `jobs=0`), agent-coord
    /// not installed (the answer's `agent_coord` is false), or no jobs.
    static string NoJobsNote(string text, string? jobsInfo)
    {
        if (jobsInfo == "0") return global::Vitals.Jobs.MsgOff;
        Json.Value val;
        try { val = Json.Parse(text); }
        catch (Json.Error) { return "no agent-coord jobs in this period"; }
        if (val.Kind == Json.Kind.Object && val.Get("agent_coord") is Json.Value x && x.Kind == Json.Kind.Bool && !x.Bool) return global::Vitals.Jobs.MsgNoAgentCoord;
        return "no agent-coord jobs in this period";
    }

    /// dur into a `cap`-byte buffer ("?" when it does not fit).
    public static string Dur(int cap, double sIn)
    {
        // wall times come from the daemon's JSON: NaN, inf or 1e300 must not panic
        ulong s = (ulong)Sys.SatI64(FMax(sIn, 0));
        string r;
        if (s < 3600) r = Z.D(s / 60) + "m" + Z.D0((long)(s % 60), 2) + "s";
        else if (s < 86400 * 2) r = Z.D(s / 3600) + "h" + Z.D0((long)(s % 3600 / 60), 2) + "m";
        else r = Z.D(s / 86400) + "d" + Z.D0((long)(s % 86400 / 3600), 2) + "h";
        return Cut(cap, r, "?");
    }

    static string Bytes(int cap, double n) => Cut(cap, Sys.HumanBytes(FMax(n, 0)), "?");

    static string JStr(Json.Value? v) => v is Json.Value x && x.Kind == Json.Kind.String ? x.Str : "";

    /// std.json numbers: an integer that fits i64, a finite float, or the
    /// number text (then parseFloat); each comes out as parseFloat of the text.
    static double JNum(Json.Value? v)
    {
        if (v is not Json.Value x || x.Kind != Json.Kind.Number) return 0;
        return B.ParseF64(x.Str) ?? 0;
    }

    // ---------------------------------------------------------------- export

    public static void ExportCsv(Config cfg, string? host, string? sinceArg, string? untilArg, string? stepArg, string? seriesArg, bool withWall)
    {
        using var src = Source.Open(cfg, host);
        long startRaw = ParseSince(sinceArg, "1d");
        long end;
        if (untilArg is string u) end = Sys.ParseTime(u, Sys.Now()) ?? throw new ZErr("BadArgs");
        else end = Sys.Now();
        if (end <= startRaw) throw new ZErr("BadArgs");
        // the store cannot hold times outside ±2^62 s; refusing them here keeps
        // the bucket arithmetic below from overflowing (checked before the
        // span: Zig computes `end - start` first, which panics when one of
        // them is near ±2^63)
        if (!Sys.SaneTime(startRaw) || !Sys.SaneTime(end)) throw new ZErr("BadArgs");
        long span = end - startRaw;
        uint step;
        if (stepArg is string sa)
        {
            long d = Sys.ParseDuration(sa) ?? throw new ZErr("BadArgs");
            if (d < 0 || d > uint.MaxValue) throw new ZErr("BadArgs");
            step = (uint)d;
        }
        else step = PickStep(src.Interval, span, 200_000);
        step = Math.Max(step, src.Interval);
        if (Z.DivFloor(span, step) > 200_000) step = PickStep(src.Interval, span, 200_000);
        long start = startRaw - Z.Mod(startRaw, step);
        // before the columns are allocated (daemon or not)
        Proto.CheckQuery(start, end, step, Array.Empty<string>());
        var names = new List<string>();
        if (seriesArg is string list)
        {
            foreach (var n in B.Tokenize(list, ",")) names.Add(n);
        }
        else
        {
            foreach (var n in src.Names) if (SummaryWanted(n)) names.Add(n);
        }
        // one column at a time keeps frames small
        int nb = (int)((end - start + step - 1) / step);
        var cols = new double[names.Count][];
        for (int c = 0; c < names.Count; c++)
        {
            var col = new double[nb];
            Array.Fill(col, double.NaN);
            cols[c] = col;
            var f = src.Query(new[] { names[c] }, start, end, step);
            var s = f.Series[0];
            for (int i = 0; i < s.B.Length; i++)
                if (s.B[i].N > 0 && i < nb) col[i] = Real(s.B[i].Avg, s.Scale);
        }
        double[]? wallCol = null;
        if (withWall)
        {
            var inputs = new List<string>();
            Energy.Inputs(src.Names, inputs);
            if (inputs.Count > 0)
            {
                var f = src.Query(inputs, start, end, step);
                var wc = new double[nb];
                Array.Fill(wc, double.NaN);
                var p = src.Params();
                int m = (int)Math.Min((long)nb, (long)f.Nb);
                for (int i = 0; i < m; i++)
                    if (Energy.Wall_(Look(f, i), src.Names, p) is Energy.Wall w) wc[i] = w.W;
                wallCol = wc;
            }
        }
        var output = new Out();
        try
        {
            output.Write("time,unix");
            foreach (var n in names) output.Write("," + n);
            if (wallCol != null) output.Write(",wall_w");
            output.Write("\n");
            for (int i = 0; i < nb; i++)
            {
                bool any = false;
                foreach (var col in cols) any = any || !double.IsNaN(col[i]);
                if (!any) continue;
                long t = start + (long)i * step;
                var tm = Sys.LocalTm(t);
                output.D0(tm.year + 1900, 4);
                output.Byte('-');
                output.D0(tm.mon + 1, 2);
                output.Byte('-');
                output.D0(tm.mday, 2);
                output.Byte('T');
                output.D0(tm.hour, 2);
                output.Byte(':');
                output.D0(tm.min, 2);
                output.Byte(':');
                output.D0(tm.sec, 2);
                output.Byte(',');
                output.I(t);
                foreach (var col in cols)
                {
                    output.Byte(',');
                    if (!double.IsNaN(col[i])) output.F(col[i]);
                }
                if (wallCol is double[] wc2)
                {
                    output.Byte(',');
                    if (!double.IsNaN(wc2[i])) output.F(wc2[i], 1);
                }
                output.Byte('\n');
            }
        }
        finally { output.Flush(); }
    }

    // ---------------------------------------------------------------- json

    /// std.json.parseFromSliceLeaky(std.json.Value, ...) with default
    /// options: RFC 8259, strict UTF-8 in strings, \u escapes with paired
    /// surrogates, duplicate object keys an error, nothing after the value
    /// but whitespace. Strings come out as byte strings (UTF-8 bytes).
    public static class Json
    {
        public sealed class Error : Exception
        {
            public Error(string m) : base(m) { }
        }

        public enum Kind { Null, Bool, Number, String, Array, Object }

        public sealed class Value
        {
            public Kind Kind;
            public bool Bool;
            /// String: the decoded bytes; Number: the number's text.
            public string Str = "";
            public List<Value>? Items;
            public List<KeyValuePair<string, Value>>? Fields;

            public Value? Get(string key)
            {
                if (Fields == null) return null;
                foreach (var kv in Fields) if (kv.Key == key) return kv.Value;
                return null;
            }
        }

        public static Value Parse(string s)
        {
            var p = new Parser(s);
            p.Ws();
            var v = p.Val(0);
            p.Ws();
            if (p.I != s.Length) throw new Error("trailing");
            return v;
        }

        sealed class Parser
        {
            readonly string s;
            public int I;
            public Parser(string s) { this.s = s; }

            public void Ws()
            {
                while (I < s.Length && (s[I] == ' ' || s[I] == '\t' || s[I] == '\n' || s[I] == '\r')) I++;
            }

            char Peek() => I < s.Length ? s[I] : throw new Error("eof");

            void Lit(string w)
            {
                if (I + w.Length > s.Length || string.CompareOrdinal(s, I, w, 0, w.Length) != 0) throw new Error("literal");
                I += w.Length;
            }

            public Value Val(int depth)
            {
                // the scanner's nesting is limited only by memory; keep the C# stack safe
                if (depth > 10_000) throw new Error("depth");
                char c = Peek();
                switch (c)
                {
                    case '{':
                    {
                        I++;
                        var v = new Value { Kind = Kind.Object, Fields = new() };
                        Ws();
                        if (Peek() == '}') { I++; return v; }
                        while (true)
                        {
                            Ws();
                            if (Peek() != '"') throw new Error("key");
                            string key = Str();
                            Ws();
                            if (Peek() != ':') throw new Error("colon");
                            I++;
                            Ws();
                            var x = Val(depth + 1);
                            foreach (var kv in v.Fields) if (kv.Key == key) throw new Error("DuplicateField");
                            v.Fields.Add(new(key, x));
                            Ws();
                            char d = Peek();
                            I++;
                            if (d == '}') return v;
                            if (d != ',') throw new Error("comma");
                        }
                    }
                    case '[':
                    {
                        I++;
                        var v = new Value { Kind = Kind.Array, Items = new() };
                        Ws();
                        if (Peek() == ']') { I++; return v; }
                        while (true)
                        {
                            Ws();
                            v.Items.Add(Val(depth + 1));
                            Ws();
                            char d = Peek();
                            I++;
                            if (d == ']') return v;
                            if (d != ',') throw new Error("comma");
                        }
                    }
                    case '"':
                        return new Value { Kind = Kind.String, Str = Str() };
                    case 't':
                        Lit("true");
                        return new Value { Kind = Kind.Bool, Bool = true };
                    case 'f':
                        Lit("false");
                        return new Value { Kind = Kind.Bool, Bool = false };
                    case 'n':
                        Lit("null");
                        return new Value { Kind = Kind.Null };
                    default:
                        if (c == '-' || (c >= '0' && c <= '9')) return Num();
                        throw new Error("value");
                }
            }

            static bool Digit(char c) => c >= '0' && c <= '9';

            Value Num()
            {
                int st = I;
                if (s[I] == '-') I++;
                if (I >= s.Length) throw new Error("number");
                if (s[I] == '0') I++;
                else if (Digit(s[I])) { while (I < s.Length && Digit(s[I])) I++; }
                else throw new Error("number");
                if (I < s.Length && s[I] == '.')
                {
                    I++;
                    if (I >= s.Length || !Digit(s[I])) throw new Error("number");
                    while (I < s.Length && Digit(s[I])) I++;
                }
                if (I < s.Length && (s[I] == 'e' || s[I] == 'E'))
                {
                    I++;
                    if (I < s.Length && (s[I] == '+' || s[I] == '-')) I++;
                    if (I >= s.Length || !Digit(s[I])) throw new Error("number");
                    while (I < s.Length && Digit(s[I])) I++;
                }
                return new Value { Kind = Kind.Number, Str = s.Substring(st, I - st) };
            }

            int Hex4()
            {
                if (I + 4 > s.Length) throw new Error("eof");
                int v = 0;
                for (int k = 0; k < 4; k++)
                {
                    char c = s[I++];
                    int d = c >= '0' && c <= '9' ? c - '0' : c >= 'a' && c <= 'f' ? c - 'a' + 10 : c >= 'A' && c <= 'F' ? c - 'A' + 10 : -1;
                    if (d < 0) throw new Error("hex");
                    v = v * 16 + d;
                }
                return v;
            }

            static void Utf8(System.Text.StringBuilder sb, int cp)
            {
                if (cp < 0x80) sb.Append((char)cp);
                else if (cp < 0x800) { sb.Append((char)(0xC0 | (cp >> 6))); sb.Append((char)(0x80 | (cp & 0x3F))); }
                else if (cp < 0x10000) { sb.Append((char)(0xE0 | (cp >> 12))); sb.Append((char)(0x80 | ((cp >> 6) & 0x3F))); sb.Append((char)(0x80 | (cp & 0x3F))); }
                else { sb.Append((char)(0xF0 | (cp >> 18))); sb.Append((char)(0x80 | ((cp >> 12) & 0x3F))); sb.Append((char)(0x80 | ((cp >> 6) & 0x3F))); sb.Append((char)(0x80 | (cp & 0x3F))); }
            }

            string Str()
            {
                I++; // opening quote
                var sb = new System.Text.StringBuilder();
                while (true)
                {
                    char c = Peek();
                    I++;
                    if (c == '"') return sb.ToString();
                    if (c < 0x20) throw new Error("control");
                    if (c == '\\')
                    {
                        char e = Peek();
                        I++;
                        switch (e)
                        {
                            case '"': sb.Append('"'); break;
                            case '\\': sb.Append('\\'); break;
                            case '/': sb.Append('/'); break;
                            case 'b': sb.Append('\b'); break;
                            case 'f': sb.Append('\f'); break;
                            case 'n': sb.Append('\n'); break;
                            case 'r': sb.Append('\r'); break;
                            case 't': sb.Append('\t'); break;
                            case 'u':
                            {
                                int cp = Hex4();
                                if (cp >= 0xD800 && cp <= 0xDBFF)
                                {
                                    if (I + 2 > s.Length || s[I] != '\\' || s[I + 1] != 'u') throw new Error("surrogate");
                                    I += 2;
                                    int lo = Hex4();
                                    if (lo < 0xDC00 || lo > 0xDFFF) throw new Error("surrogate");
                                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                }
                                else if (cp >= 0xDC00 && cp <= 0xDFFF) throw new Error("surrogate");
                                Utf8(sb, cp);
                                break;
                            }
                            default: throw new Error("escape");
                        }
                        continue;
                    }
                    if (c < 0x80) { sb.Append(c); continue; }
                    // strict UTF-8, as the scanner checks it
                    int need;
                    int lo2 = 0x80, hi2 = 0xBF;
                    if (c >= 0xC2 && c <= 0xDF) need = 1;
                    else if (c == 0xE0) { need = 2; lo2 = 0xA0; }
                    else if (c >= 0xE1 && c <= 0xEC) need = 2;
                    else if (c == 0xED) { need = 2; hi2 = 0x9F; }
                    else if (c >= 0xEE && c <= 0xEF) need = 2;
                    else if (c == 0xF0) { need = 3; lo2 = 0x90; }
                    else if (c >= 0xF1 && c <= 0xF3) need = 3;
                    else if (c == 0xF4) { need = 3; hi2 = 0x8F; }
                    else throw new Error("utf8");
                    sb.Append(c);
                    for (int k = 0; k < need; k++)
                    {
                        char d = Peek();
                        if (k == 0 ? (d < lo2 || d > hi2) : (d < 0x80 || d > 0xBF)) throw new Error("utf8");
                        I++;
                        sb.Append(d);
                    }
                }
            }
        }
    }
}
