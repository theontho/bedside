// parse.zig: allocation-light parsers for /proc and /sys text.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;

namespace Vitals;

public static class Parse
{
    public static ulong? ParseU64(string s) => B.ParseU64(s);

    public static long? ParseI64(string s) => B.ParseI64(B.Trim(s, " \n\t"));

    /// Round to `digits` significant figures (rates rarely need more; it compresses).
    public static double Sig(double v, byte digits)
    {
        if (!(v > 0)) return 0;
        double mag = Math.Floor(Math.Log10(v)) + 1;
        double p = Math.Pow(10, mag - digits);
        if (p <= 1) return Z.Round(v);
        return Z.Round(v / p) * p;
    }

    /// Lines of a text buffer (std.mem.splitScalar on '\n').
    public static string[] Lines(string text) => text.Split('\n');

    /// Fields of a line (std.mem.tokenizeAny on " \t").
    public static List<string> Fields(string line) => B.Tokenize(line, " \t");

    // ------------------------------------------------------------ /proc/stat

    /// user nice system idle iowait irq softirq steal
    public static ulong[] NewCpuTicks() => new ulong[8];

    public sealed class Stat
    {
        public ulong[] Total = new ulong[8];
        public int Ncores;
        public ulong ProcsRunning;
        public ulong ProcsBlocked;
        public ulong Forks;
    }

    /// Parse /proc/stat; per-core ticks go into `cores` (up to its length).
    public static Stat ParseStat(string text, ulong[][] cores)
    {
        var st = new Stat();
        foreach (var line in Lines(text))
        {
            if (B.StartsWith(line, "cpu"))
            {
                var f = Fields(line);
                if (f.Count == 0) continue;
                string name = f[0];
                var ticks = new ulong[8];
                for (int i = 0; i < 8; i++) ticks[i] = ParseU64(i + 1 < f.Count ? f[i + 1] : "0") ?? 0;
                if (name.Length == 3) st.Total = ticks;
                else if (st.Ncores < cores.Length)
                {
                    cores[st.Ncores] = ticks;
                    st.Ncores++;
                }
            }
            else if (B.StartsWith(line, "procs_running ")) st.ProcsRunning = ParseU64(line.Substring(14)) ?? 0;
            else if (B.StartsWith(line, "procs_blocked ")) st.ProcsBlocked = ParseU64(line.Substring(14)) ?? 0;
            else if (B.StartsWith(line, "processes ")) st.Forks = ParseU64(line.Substring(10)) ?? 0;
        }
        return st;
    }

    public sealed class CpuSplit
    {
        public double Busy, Usr, Sys, Iow, Nice, Steal;
    }

    /// cpuSplit (`_`: CpuSplit is the result type).
    public static CpuSplit? CpuSplit_(ulong[] prev, ulong[] cur)
    {
        var d = new double[8];
        double total = 0;
        for (int i = 0; i < 8; i++)
        {
            d[i] = cur[i] >= prev[i] ? (double)(cur[i] - prev[i]) : 0;
            total += d[i];
        }
        if (total <= 0) return null;
        double k = 100 / total;
        return new CpuSplit
        {
            Busy = (total - d[3] - d[4]) * k,
            Usr = d[0] * k,
            Sys = (d[2] + d[5] + d[6]) * k,
            Iow = d[4] * k,
            Nice = d[1] * k,
            Steal = d[7] * k,
        };
    }

    // ------------------------------------------------------------ meminfo

    public sealed class MemInfo
    {
        public ulong Total, Free, Available, Buffers, Cached, Sreclaimable, SwapTotal, SwapFree, Sunreclaim, KernelStack, PageTables, Percpu;

        /// Kernel memory that cannot be reclaimed (kB): the Linux "wired".
        public ulong Wired() => Z.SatAddU(Z.SatAddU(Z.SatAddU(Sunreclaim, KernelStack), PageTables), Percpu);
    }

    /// Values in kB.
    public static MemInfo ParseMeminfo(string text)
    {
        var m = new MemInfo();
        foreach (var line in Lines(text))
        {
            int colon = line.IndexOf(':');
            if (colon < 0) continue;
            string key = line.Substring(0, colon);
            var f = Fields(line.Substring(colon + 1));
            if (f.Count == 0) continue;
            if (ParseU64(f[0]) is not ulong v) continue;
            switch (key)
            {
                case "MemTotal": m.Total = v; break;
                case "MemFree": m.Free = v; break;
                case "MemAvailable": m.Available = v; break;
                case "Buffers": m.Buffers = v; break;
                case "Cached": m.Cached = v; break;
                case "SReclaimable": m.Sreclaimable = v; break;
                case "SwapTotal": m.SwapTotal = v; break;
                case "SwapFree": m.SwapFree = v; break;
                case "SUnreclaim": m.Sunreclaim = v; break;
                case "KernelStack": m.KernelStack = v; break;
                case "PageTables": m.PageTables = v; break;
                case "Percpu": m.Percpu = v; break;
            }
        }
        return m;
    }

    // ------------------------------------------------------------ vmstat

    public sealed class VmStat
    {
        public ulong Pswpin, Pswpout, Pgmajfault;
    }

    public static VmStat ParseVmstat(string text)
    {
        var v = new VmStat();
        foreach (var line in Lines(text))
        {
            var f = Fields(line);
            if (f.Count < 2) continue;
            if (ParseU64(f[1]) is not ulong n) continue;
            if (f[0] == "pswpin") v.Pswpin = n;
            else if (f[0] == "pswpout") v.Pswpout = n;
            else if (f[0] == "pgmajfault") v.Pgmajfault = n;
        }
        return v;
    }

    // ------------------------------------------------------------ pressure

    public sealed class Pressure
    {
        public ulong? SomeUs;
        public ulong? FullUs;
        public double? SomeAvg10;
    }

    /// /proc/pressure/* or a cgroup's *.pressure.
    public static Pressure ParsePressure(string text)
    {
        var p = new Pressure();
        foreach (var line in Lines(text))
        {
            var f = Fields(line);
            if (f.Count == 0) continue;
            string kind = f[0];
            ulong? total = null;
            double? avg10 = null;
            for (int i = 1; i < f.Count; i++)
            {
                string kv = f[i];
                if (B.StartsWith(kv, "total=")) total = ParseU64(kv.Substring(6));
                if (B.StartsWith(kv, "avg10=")) avg10 = B.ParseF64(kv.Substring(6));
            }
            if (kind == "some")
            {
                p.SomeUs = total;
                p.SomeAvg10 = avg10;
            }
            else if (kind == "full") p.FullUs = total;
        }
        return p;
    }

    // ------------------------------------------------------------ diskstats / net

    public sealed class Disk
    {
        public string Name = "";
        public ulong RdSectors, WrSectors, IoMs;
    }

    public sealed class DiskIter
    {
        readonly string[] lines;
        int i;
        public DiskIter(string text) { lines = Lines(text); }
        public Disk? Next()
        {
            while (i < lines.Length)
            {
                var f = Fields(lines[i++]);
                if (f.Count < 14) continue;
                return new Disk
                {
                    Name = f[2],
                    RdSectors = ParseU64(f[5]) ?? 0,
                    WrSectors = ParseU64(f[9]) ?? 0,
                    IoMs = ParseU64(f[12]) ?? 0,
                };
            }
            return null;
        }
    }

    public static DiskIter Diskstats(string text) => new(text);

    public sealed class Net
    {
        public string Name = "";
        public ulong Rx, Tx;
    }

    public sealed class NetIter
    {
        readonly string[] lines;
        int i;
        public NetIter(string text) { lines = Lines(text); }
        public Net? Next()
        {
            while (i < lines.Length)
            {
                string line = lines[i++];
                int colon = line.IndexOf(':');
                if (colon < 0) continue;
                string name = B.Trim(line.Substring(0, colon), " ");
                var f = Fields(line.Substring(colon + 1));
                if (f.Count < 9) continue;
                var cols = new ulong[9];
                for (int k = 0; k < 9; k++) cols[k] = ParseU64(f[k]) ?? 0;
                return new Net { Name = name, Rx = cols[0], Tx = cols[8] };
            }
            return null;
        }
    }

    public static NetIter Netdev(string text) => new(text);

    // ------------------------------------------------------------ zfs / zram / misc

    public sealed class Arc
    {
        public ulong Size, Hits, Misses;
    }

    public static Arc ParseArcstats(string text)
    {
        var a = new Arc();
        foreach (var line in Lines(text))
        {
            var f = Fields(line);
            if (f.Count < 3) continue;
            if (ParseU64(f[2]) is not ulong v) continue;
            if (f[0] == "size") a.Size = v;
            else if (f[0] == "hits") a.Hits = v;
            else if (f[0] == "misses") a.Misses = v;
        }
        return a;
    }

    /// zram mm_stat: (orig_data_size, compr_data_size, mem_used_total) bytes.
    public static ulong[]? ParseMmStat(string text)
    {
        var f = Fields(text);
        if (f.Count < 3) return null;
        var o = new ulong[3];
        for (int i = 0; i < 3; i++)
        {
            if (ParseU64(f[i]) is not ulong v) return null;
            o[i] = v;
        }
        return o;
    }

    public static double? ParseLoad1(string text) => ParseLoad(text) is double[] l ? l[0] : null;

    /// 1, 5 and 15-minute load averages from /proc/loadavg.
    public static double[]? ParseLoad(string text)
    {
        var f = Fields(text);
        var o = new double[3];
        for (int i = 0; i < 3; i++)
        {
            if (i >= f.Count) return null;
            if (B.ParseF64(f[i]) is not double v) return null;
            o[i] = v;
        }
        return o;
    }

    /// "btime N" from /proc/stat: boot time in Unix seconds.
    public static long? ParseBtime(string text)
    {
        foreach (var line in Lines(text))
            if (B.StartsWith(line, "btime ")) return ParseI64(line.Substring(6));
        return null;
    }

    /// Average "cpu MHz" over the processors listed in /proc/cpuinfo.
    public static double? ParseCpuinfoMhz(string text)
    {
        double sum = 0;
        int n = 0;
        foreach (var line in Lines(text))
        {
            if (!B.StartsWith(line, "cpu MHz")) continue;
            int colon = line.IndexOf(':');
            if (colon < 0) continue;
            if (B.ParseF64(B.Trim(line.Substring(colon + 1), " \t")) is not double v) continue;
            sum += v;
            n++;
        }
        return n > 0 ? sum / n : null;
    }

    /// coretemp label "Core 7" -> 7.
    public static uint? CoreLabel(string label)
    {
        string l = B.Trim(label, " \n");
        if (!B.StartsWith(l, "Core ")) return null;
        return B.ParseU32(l.Substring(5));
    }

    /// APU power split from an amdgpu gpu_metrics v2.x table (watts).
    public sealed class ApuSplit
    {
        public double? Socket;
        public double Cpu;
        public double Soc;
        public double? Gfx;
    }

    public static ApuSplit? ParseGpuMetricsV2(ReadOnlySpan<byte> b)
    {
        if (b.Length < 64 || b[2] != 2) return null;
        ushort sock = BinaryPrimitives.ReadUInt16LittleEndian(b.Slice(40));
        ushort cpu = BinaryPrimitives.ReadUInt16LittleEndian(b.Slice(42));
        ushort soc = BinaryPrimitives.ReadUInt16LittleEndian(b.Slice(44));
        ushort gfx = BinaryPrimitives.ReadUInt16LittleEndian(b.Slice(46));
        if (cpu == 0xFFFF || soc == 0xFFFF) return null;
        double? socket = sock > 0 && sock < 1000 ? sock : null;
        double cpuW = (double)cpu / 1000;
        double socW = (double)soc / 1000;
        if (socket is double s && cpuW > s * 1.5 + 5) return null;
        return new ApuSplit { Socket = socket, Cpu = cpuW, Soc = socW, Gfx = gfx == 0xFFFF ? null : (double)gfx / 1000 };
    }

    /// cgroup cpu.stat: usage/user/system usec.
    public sealed class CpuStat
    {
        public ulong UsageUs, UserUs, SystemUs;
    }

    public static CpuStat ParseCpuStat(string text)
    {
        var c = new CpuStat();
        foreach (var line in Lines(text))
        {
            var f = Fields(line);
            if (f.Count < 2) continue;
            if (ParseU64(f[1]) is not ulong v) continue;
            if (f[0] == "usage_usec") c.UsageUs = v;
            else if (f[0] == "user_usec") c.UserUs = v;
            else if (f[0] == "system_usec") c.SystemUs = v;
        }
        return c;
    }

    /// cgroup io.stat summed over devices: rbytes, wbytes.
    public static ulong[] ParseIoStat(string text)
    {
        var o = new ulong[2];
        foreach (var line in Lines(text))
        {
            var f = Fields(line);
            for (int i = 1; i < f.Count; i++)
            {
                string kv = f[i];
                if (B.StartsWith(kv, "rbytes=")) o[0] = Z.SatAddU(o[0], ParseU64(kv.Substring(7)) ?? 0);
                if (B.StartsWith(kv, "wbytes=")) o[1] = Z.SatAddU(o[1], ParseU64(kv.Substring(7)) ?? 0);
            }
        }
        return o;
    }

    /// The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path").
    public static string? CgroupV2Path(string text)
    {
        foreach (var line in Lines(text))
            if (B.StartsWith(line, "0::")) return line.Substring(3);
        return null;
    }

    /// Increase of a counter that wraps at `max` (RAPL energy_uj): a counter
    /// that went down wrapped once, unless the range is unknown or the previous
    /// value lies above the stated maximum (then the delta is unknown: 0).
    public static ulong WrapDelta(ulong cur, ulong prev, ulong max)
    {
        if (cur >= prev) return cur - prev;
        if (max == 0 || prev > max) return 0;
        return Z.SatAddU(cur, max - prev);
    }

    /// Topology of logical CPU `cpu` under `root` (normally
    /// /sys/devices/system/cpu): core_id and physical_package_id (0 if absent).
    /// Null when the CPU has no core_id (past the last CPU).
    public sealed class Topo
    {
        public ulong Core, Pkg;
    }

    public static Topo? ReadCpuTopo(string root, int cpu)
    {
        string p1 = root + "/cpu" + cpu + "/topology/core_id";
        if (p1.Length + 1 > 512) return null;
        string? cid = Sys.ReadSmall(p1, 16);
        if (cid == null) return null;
        string p2 = root + "/cpu" + cpu + "/topology/physical_package_id";
        if (p2.Length + 1 > 512) return null;
        string pid = Sys.ReadSmall(p2, 16) ?? "0";
        return new Topo { Core = ParseU64(cid) ?? 999999, Pkg = ParseU64(pid) ?? 0 };
    }
}
