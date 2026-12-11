// Tests ported from collect_linux.zig.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Text;

namespace Vitals.Tests;

public static class CollectLinuxTests
{
    [Test]
    public static void AgentKindAndCleanCpuName()
    {
        T.Eq((int?)0, CollectLinux.AgentKind("2.1.30"));
        T.Eq((int?)0, CollectLinux.AgentKind("claude"));
        T.Eq((int?)2, CollectLinux.AgentKind("node-MainThread"));
        T.Eq((int?)null, CollectLinux.AgentKind("bash"));
        T.Eq("Ryzen 5 5600X 6-Core", CollectLinux.CleanCpuName("AMD Ryzen 5 5600X 6-Core Processor", 48));
    }

    [Test]
    public static void CleanCpuNameCutsOnUtf8Boundary()
    {
        string o = CollectLinux.CleanCpuName(B.U("AMD Ryzen éé"), 7);
        T.Eq("Ryzen ", o);
        var lng = new char[256];
        Array.Fill(lng, 'a');
        T.True(CollectLinux.Name.Fits(new string(lng, 0, 255)) && !CollectLinux.Name.Fits(new string(lng)));
        lng[254] = (char)0xc3;
        lng[255] = (char)0xa9;
        var n = new CollectLinux.Name();
        n.Set(new string(lng));
        T.Eq(254, n.Len);
    }

    [Test]
    public static void RaplHelperReplyCoreMaxNeverFromPackage()
    {
        var max = new ulong[] { 0, 0 };
        var e = CollectLinux.Rapl.ParseHelperReply("100 - 262143328850 -", false, max);
        T.Eq((ulong?)100, e[0]);
        T.Eq((ulong?)null, e[1]);
        T.SeqEq(new ulong[] { 262143328850, 0 }, max);
        e = CollectLinux.Rapl.ParseHelperReply("200 - 262143328850 -", false, max);
        T.Eq((ulong?)200, e[0]);
        T.SeqEq(new ulong[] { 262143328850, 0 }, max);
        max = new ulong[] { 0, 0 };
        e = CollectLinux.Rapl.ParseHelperReply("5 7 1000 2000", false, max);
        T.Eq((ulong?)7, e[1]);
        T.SeqEq(new ulong[] { 1000, 2000 }, max);
        max = new ulong[] { 0, 0 };
        e = CollectLinux.Rapl.ParseHelperReply("5", true, max);
        T.Eq((ulong?)5, e[0]);
        T.SeqEq(new ulong[] { 0, 0 }, max);
    }

    /// On Linux: a full collector against the real machine (gpu-box run).
    [Test]
    public static void LinuxCollectorSamples()
    {
        if (!OperatingSystem.IsLinux()) return;
        var reg = new Series.Registry();
        using var col = new CollectLinux.Linux(reg);
        var s = new Series.Sample();
        s.Reset(reg.Count(), Sys.Now());
        col.Sample(s);
        System.Threading.Thread.Sleep(100);
        s.Reset(reg.Count(), Sys.Now());
        col.Sample(s);
        T.True(reg.Find("cpu") != null);
        T.True(s.Get(reg.Find("mem.total")!.Value) > 0);
        var b = new Codec.Buf();
        col.Info(b);
        T.True(b.ToString().StartsWith("os=linux\n", StringComparison.Ordinal));
    }
}
