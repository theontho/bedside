// Tests ported from parse.zig.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Text;

namespace Vitals.Tests;

public static class ParseTests
{
    const string StatFixture =
        "cpu  1000 50 300 8000 100 10 20 0 0 0\n" +
        "cpu0 500 25 150 4000 50 5 10 0 0 0\n" +
        "cpu1 500 25 150 4000 50 5 10 0 0 0\n" +
        "intr 12345 1 2 3\n" +
        "ctxt 999\n" +
        "btime 1700000000\n" +
        "processes 4242\n" +
        "procs_running 3\n" +
        "procs_blocked 1\n";

    [Test]
    public static void ParseStatAndCpuSplit()
    {
        var cores = new ulong[4][];
        var st = Parse.ParseStat(StatFixture, cores);
        T.Eq(2, st.Ncores);
        T.Eq(1000UL, st.Total[0]);
        T.Eq(4242UL, st.Forks);
        T.Eq(3UL, st.ProcsRunning);
        var later = (ulong[])st.Total.Clone();
        later[0] += 60;
        later[2] += 20;
        later[3] += 100;
        later[4] += 20;
        var s = Parse.CpuSplit_(st.Total, later)!;
        T.Near(40, s.Busy, 1e-9);
        T.Near(30, s.Usr, 1e-9);
        T.Near(10, s.Iow, 1e-9);
        T.True(Parse.CpuSplit_(st.Total, st.Total) == null);
    }

    [Test]
    public static void ParseMeminfo()
    {
        var m = Parse.ParseMeminfo(
            "MemTotal:       65000000 kB\n" +
            "MemFree:         1000000 kB\n" +
            "MemAvailable:   30000000 kB\n" +
            "Buffers:          100000 kB\n" +
            "Cached:         20000000 kB\n" +
            "SwapCached:            0 kB\n" +
            "SReclaimable:     500000 kB\n" +
            "SwapTotal:       8000000 kB\n" +
            "SwapFree:        7000000 kB\n" +
            "SUnreclaim:       300000 kB\n" +
            "KernelStack:       20000 kB\n" +
            "PageTables:        60000 kB\n" +
            "Percpu:            10000 kB\n");
        T.Eq(390000UL, m.Wired());
        T.Eq(65000000UL, m.Total);
        T.Eq(30000000UL, m.Available);
        T.Eq(500000UL, m.Sreclaimable);
        T.Eq(7000000UL, m.SwapFree);
    }

    [Test]
    public static void PressureVmstatArcMmstatLoad()
    {
        var p = Parse.ParsePressure(
            "some avg10=1.50 avg60=0.80 avg300=0.10 total=123456\n" +
            "full avg10=0.00 avg60=0.00 avg300=0.00 total=789\n");
        T.Eq((ulong?)123456, p.SomeUs);
        T.Eq((ulong?)789, p.FullUs);
        T.Near(1.5, p.SomeAvg10!.Value, 1e-9);
        var cpuOnly = Parse.ParsePressure("some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n");
        T.True(cpuOnly.FullUs == null);
        var v = Parse.ParseVmstat("nr_free_pages 1\npswpin 10\npswpout 20\npgmajfault 30\n");
        T.Eq(20UL, v.Pswpout);
        var a = Parse.ParseArcstats(
            "13 1 0x01 123 33456 1234 5678\n" +
            "name                            type data\n" +
            "hits                            4    1000\n" +
            "misses                          4    10\n" +
            "size                            4    2147483648\n");
        T.Eq(2147483648UL, a.Size);
        T.Eq(10UL, a.Misses);
        T.Eq(4096UL, Parse.ParseMmStat("4096 1024 2048 0 2048 0 0 0 0\n")![0]);
        T.Near(2.5, Parse.ParseLoad1("2.50 1.00 0.50 2/300 1234\n")!.Value, 1e-9);
        var l = Parse.ParseLoad("2.50 1.00 0.50 2/300 1234\n")!;
        T.Near(0.5, l[2], 1e-9);
        T.Eq((long?)1700000000, Parse.ParseBtime("cpu 1 2 3\nbtime 1700000000\nprocesses 5\n"));
        T.Near(3000, Parse.ParseCpuinfoMhz("processor\t: 0\ncpu MHz\t\t: 2000.000\nprocessor\t: 1\ncpu MHz\t\t: 4000.000\n")!.Value, 1e-9);
        T.Eq((uint?)7, Parse.CoreLabel("Core 7\n"));
        T.Eq((uint?)null, Parse.CoreLabel("Package id 0\n"));
    }

    [Test]
    public static void DiskstatsAndNetDev()
    {
        var d = Parse.Diskstats(
            " 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0\n" +
            "   8       0 sda 1 2 3\n" +
            "   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0\n");
        var a = d.Next()!;
        T.Eq("nvme0n1", a.Name);
        T.Eq(2048UL, a.RdSectors);
        T.Eq(4096UL, a.WrSectors);
        T.Eq(700UL, a.IoMs);
        T.Eq("sdb", d.Next()!.Name);
        T.True(d.Next() == null);
        var n = Parse.Netdev(
            "Inter-|   Receive                                                |  Transmit\n" +
            " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n" +
            "    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0\n" +
            "  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0\n");
        T.Eq("lo", n.Next()!.Name);
        var e = n.Next()!;
        T.Eq("eth0", e.Name);
        T.Eq(7000UL, e.Tx);
    }

    [Test]
    public static void CgroupFiles()
    {
        var c = Parse.ParseCpuStat("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n");
        T.Eq(1500UL, c.UsageUs);
        var io = Parse.ParseIoStat("259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n8:0 rbytes=1 wbytes=2\n");
        T.Eq(101UL, io[0]);
        T.Eq(202UL, io[1]);
        T.Eq("/user.slice/x.scope", Parse.CgroupV2Path("0::/user.slice/x.scope\n"));
    }

    [Test]
    public static void SigAndGpuMetrics()
    {
        T.Eq(1200.0, Parse.Sig(1234, 2));
        T.Eq(7.0, Parse.Sig(7.2, 2));
        T.Eq(0.0, Parse.Sig(-1, 2));
        var b = new byte[80];
        b[2] = 2;
        BinaryPrimitives.WriteUInt16LittleEndian(b.AsSpan(40), 15);
        BinaryPrimitives.WriteUInt16LittleEndian(b.AsSpan(42), 6000);
        BinaryPrimitives.WriteUInt16LittleEndian(b.AsSpan(44), 4000);
        BinaryPrimitives.WriteUInt16LittleEndian(b.AsSpan(46), 0xFFFF);
        var s = Parse.ParseGpuMetricsV2(b)!;
        T.Near(6, s.Cpu, 1e-9);
        T.True(s.Gfx == null);
        T.Eq((double?)15, s.Socket);
    }

    [Test]
    public static void SaturatingSums()
    {
        var io = Parse.ParseIoStat("8:0 rbytes=18446744073709551615 wbytes=1\n8:16 rbytes=5 wbytes=2\n");
        T.Eq(ulong.MaxValue, io[0]);
        T.Eq(3UL, io[1]);
        var m = new Parse.MemInfo { Sunreclaim = ulong.MaxValue, Percpu = 10 };
        T.Eq(ulong.MaxValue, m.Wired());
    }

    [Test]
    public static void WrapDelta()
    {
        T.Eq(5UL, Parse.WrapDelta(15, 10, 100));
        T.Eq(15UL, Parse.WrapDelta(5, 90, 100));
        T.Eq(0UL, Parse.WrapDelta(5, 90, 0));
        T.Eq(0UL, Parse.WrapDelta(5, 500, 100));
    }

    [Test]
    public static void ReadCpuTopoReadsBothFiles()
    {
        string root = Store.TmpDir("topo");
        try
        {
            Sys.Mkdirp(root + "/cpu0/topology");
            Sys.WriteAtomic(root + "/cpu0/topology", "core_id", B.ToBytes("3\n"));
            Sys.WriteAtomic(root + "/cpu0/topology", "physical_package_id", B.ToBytes("1\n"));
            var t = Parse.ReadCpuTopo(root, 0)!;
            T.Eq(3UL, t.Core);
            T.Eq(1UL, t.Pkg);
            T.True(Parse.ReadCpuTopo(root, 1) == null);
        }
        finally { Store.RmTree(root); }
    }
}
