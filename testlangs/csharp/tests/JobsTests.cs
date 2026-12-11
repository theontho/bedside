// Tests of jobs.zig, ported, plus fake agent-coord state and cgroup trees.
using System;
using System.Collections.Generic;

namespace Vitals.Tests;

public static class JobsTests
{
    static byte[] Frame(Codec.Buf p)
    {
        var f = new Codec.Buf();
        f.U32((uint)p.Len);
        f.U32(Crc32.Hash(p.RO()));
        f.Bytes(p.RO());
        return f.ToArray();
    }

    static int[][] Block(int fill)
    {
        var b = new int[Jobs.NS][];
        for (int i = 0; i < Jobs.NS; i++)
        {
            b[i] = new int[Jobs.BlockSlots];
            Array.Fill(b[i], fill);
        }
        return b;
    }

    static string Str(Codec.Buf b) => b.ToString();

    [Test]
    public static void LeasesSliceExtractsTheArray()
    {
        string s = "{\"leases\": [{\"id\": \"L1\", \"label\": \"a ] b\", \"locks\": [\"gpu\"], \"cores\": 4.0}, {\"id\": \"L2\", \"x\": {\"y\": [1]}}], \"queue\": [], \"messages\": [{\"text\": \"x\"}]}";
        string sl = Jobs.LeasesSlice(s)!;
        T.True(B.StartsWith(sl, "[{\"id\": \"L1\""));
        T.True(B.EndsWith(sl, "}]"));
        var bytes = B.ToBytes(sl);
        var v = Jobs.Json.Parse(bytes, 0, bytes.Length);
        T.Eq(2, v.Arr!.Count);
    }

    [Test]
    public static void JobBlockEncodeAndReadBack()
    {
        string dir = Store.TmpDir("jobs");
        try
        {
            var scratch = new Codec.Scratch();
            var block = Block(int.MinValue);
            for (int i = 0; i < Jobs.BlockSlots; i++) block[Jobs.S.Cpu][i] = i * 10;
            block[Jobs.S.Mem][3] = 512;
            var p = new Codec.Buf();
            long start = 1_796_600_000;
            Jobs.EncodeBlock(p, scratch, "L42", "agent-coord-L42-1.scope", start, block);
            var frame = new Codec.Buf();
            frame.Bytes(Frame(p));
            frame.Bytes(new byte[] { 9, 0, 0 }); // torn tail
            Sys.WriteAtomic(dir, Z.D(start - Z.Mod(start, 86400)) + ".vjs", frame.RO());
            var res = Jobs.ReadJobSeries(dir, "L42", 0);
            var cpu = res.Find("cpu")!;
            T.Eq(100u, cpu.Scale);
            T.Eq(1L, cpu.Aggs[0].N);
            T.Eq(10L, cpu.Aggs[1].Max);
            T.Eq(512L, res.Find("mem")!.Aggs[3].Min);
            // by unit too; another key finds nothing
            T.Eq(10L, Jobs.ReadJobSeries(dir, "agent-coord-L42-1.scope", 0).Find("cpu")!.Aggs[1].Max);
            T.Eq(1, Jobs.ReadJobSeries(dir, "L43", 0).Nb);
        }
        finally { Store.RmTree(dir); }
    }

    [Test]
    public static void MonthNameAndMonthStart()
    {
        T.Eq("2026-12", Jobs.MonthName(1_796_600_000));
        T.Eq(1_796_083_200L, Jobs.MonthStart(2026, 12));
    }

    [Test]
    public static void MonthNameClampsExtremeTimes()
    {
        T.Eq("1970-01", Jobs.MonthName(long.MinValue));
        T.Eq("9999-12", Jobs.MonthName(long.MaxValue));
    }

    [Test]
    public static void AppendSummariesMonthFilesInOrderExtremeSince()
    {
        string dir = Store.TmpDir("jobsum");
        try
        {
            // created out of order; most filesystems list them in creation or hash order
            Sys.WriteAtomic(dir, "2026-11.jsonl", B.ToBytes("{\"lease\":\"b\",\"end\":1793000000}\n"));
            Sys.WriteAtomic(dir, "2027-01.jsonl", B.ToBytes("{\"lease\":\"c\",\"end\":1799000000}\n"));
            Sys.WriteAtomic(dir, "2026-10.jsonl", B.ToBytes("{\"lease\":\"a\",\"end\":1790000000}\n"));
            var output = new Codec.Buf();
            Jobs.AppendSummaries(dir, 1, output);
            T.Eq("{\"lease\":\"a\",\"end\":1790000000},{\"lease\":\"b\",\"end\":1793000000},{\"lease\":\"c\",\"end\":1799000000}", Str(output));
            output.Clear();
            Jobs.AppendSummaries(dir, long.MaxValue, output);
            T.Eq(0, output.Len);
            Jobs.AppendSummaries(dir, long.MinValue, output);
            T.True(output.Len > 0);
        }
        finally { Store.RmTree(dir); }
    }

    [Test]
    public static void AppendSummariesSkipsBadLines()
    {
        string dir = Store.TmpDir("jobsum2");
        try
        {
            Sys.WriteAtomic(dir, "2026-11.jsonl", B.ToBytes("junk\n{\"end\":}\n{\"end\":--5}\n{\"x\":1}\n{\"end\":1793000000,\"y\":2}\n{\"end\":5}\n{\"end\":1793000001}"));
            Sys.WriteAtomic(dir, "2026-1.jsonl", B.ToBytes("{\"end\":1793000000}\n"));
            var output = new Codec.Buf();
            Jobs.AppendSummaries(dir, 1_790_000_000, output);
            T.Eq("{\"end\":1793000000,\"y\":2},{\"end\":1793000001}", Str(output));
        }
        finally { Store.RmTree(dir); }
    }

    [Test]
    public static void GrantTimeRejectsImplausibleGrants()
    {
        T.Eq(5L, Jobs.GrantTime(0, 5));
        T.Eq(5L, Jobs.GrantTime(double.NaN, 5));
        T.Eq(5L, Jobs.GrantTime(1e300, 5));
        T.Eq(5L, Jobs.GrantTime(double.PositiveInfinity, 5));
        T.Eq(1_790_000_000L, Jobs.GrantTime(1_790_000_000.5, 5));
    }

    [Test]
    public static void StrKeepsWholeNamesAndCutsLongTextOnAUtf8Boundary()
    {
        var lng = new char[300];
        Array.Fill(lng, 'u');
        T.True(Jobs.Str.Fits(new string(lng, 0, 255)) && !Jobs.Str.Fits(new string(lng)));
        lng[254] = (char)0xe2; // a 3-byte character starting at the limit
        lng[255] = (char)0x82;
        lng[256] = (char)0xac;
        string s = Jobs.Str.Set(new string(lng));
        T.Eq(254, s.Length);
        T.True(System.Text.Encoding.UTF8.GetString(B.ToBytes(s)).Length == 254);
    }

    [Test]
    public static void ReadJobSeriesSkipsBlocksWithAbsurdStartTimesOrScales()
    {
        string dir = Store.TmpDir("jobsbad");
        try
        {
            var scratch = new Codec.Scratch();
            var block = Block(7);
            var frame = new Codec.Buf();
            long good = 1_796_600_000;
            // near the i64 limits, and near 2^61 (Zig: the u32 step overflows)
            foreach (long st in new[] { long.MaxValue - 100, long.MinValue + 5, 1L << 61, good })
            {
                var p = new Codec.Buf();
                Jobs.EncodeBlock(p, scratch, "L9", "u", st, block);
                frame.Bytes(Frame(p));
            }
            // a block whose cpu series claims a scale beyond u32
            {
                var p = new Codec.Buf();
                p.Str("L9");
                p.Str("u");
                p.I64(good + 300);
                p.U32(Jobs.Interval);
                p.U32(Jobs.BlockSlots);
                p.Varint(1);
                p.Str("cpu");
                p.Varint(1UL << 40);
                var v64 = new long[Jobs.BlockSlots];
                Array.Fill(v64, 1);
                Codec.EncodeColumn(scratch, p, v64);
                frame.Bytes(Frame(p));
            }
            Sys.WriteAtomic(dir, Z.D(good - Z.Mod(good, 86400)) + ".vjs", frame.RO());
            // a file name near the i64 limits
            Sys.WriteAtomic(dir, "9223372036854775807.vjs", frame.RO());
            var res = Jobs.ReadJobSeries(dir, "L9", 1_796_000_000);
            T.True(res.Find("cpu")!.Aggs.Length > 0);
            long n = 0;
            foreach (var a in res.Find("cpu")!.Aggs) n += a.N;
            T.Eq((long)Jobs.BlockSlots, n);
            // a live job's start hint far out does not overflow the step either
            var res2 = Jobs.ReadJobSeries(dir, "L9", 1L << 61);
            T.True(res2.Nb <= 4001);
        }
        finally { Store.RmTree(dir); }
    }

    sealed class Fake : Jobs.IUsageReader
    {
        public Dictionary<int, Jobs.Usage> U = new();
        public Jobs.Usage? Read(int pid) => U.TryGetValue(pid, out var u) ? u : null;
    }

    static Jobs.ProcEntry[] SortP(params Jobs.ProcEntry[] p)
    {
        Array.Sort(p, (a, b) => a.Ppid != b.Ppid ? a.Ppid.CompareTo(b.Ppid) : a.Pid.CompareTo(b.Pid));
        return p;
    }

    [Test]
    public static void ProcessTreeReapedChildrenAreCountedOnceEscapedOnesStop()
    {
        var f = new Fake();
        var tr = new Jobs.Tree();
        // root 10 -> child 11 -> grandchild 12; 99 is unrelated
        var p1 = SortP(new(99, 1, 1), new(10, 1, 5), new(11, 10, 6), new(12, 11, 7));
        f.U[99] = new Jobs.Usage { U = 1000 };
        f.U[10] = new Jobs.Usage { U = 100, Mem = 1 };
        f.U[11] = new Jobs.Usage { U = 200, S = 20, Rd = 5, Mem = 2 };
        f.U[12] = new Jobs.Usage { U = 300, E = 7, HasE = true, Mem = 4 };
        T.True(tr.Sample(p1, 10, 5, f));
        T.Eq(600UL, tr.U);
        T.Eq(7UL, tr.Mem);
        T.True(tr.HasE);
        // 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
        var p2 = SortP(new(99, 1, 1), new(10, 1, 5), new(11, 10, 6));
        f.U[11] = new Jobs.Usage { U = 210, S = 20, Cu = 350, Rd = 9, Mem = 2 };
        T.True(tr.Sample(p2, 10, 5, f));
        // 600 + 10 (11) + the 50 that 12 used after its last sample
        T.Eq(660UL, tr.U);
        T.Eq(9UL, tr.Rd);
        T.Eq(7UL, tr.E);
        // 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
        // lived and was reaped in between (child time +40)
        var p3 = SortP(new(10, 1, 5), new(14, 1, 9));
        f.U[10] = new Jobs.Usage { U = 100, Cu = 210 + 350 + 40, Mem = 1 };
        T.True(tr.Sample(p3, 10, 5, f));
        T.Eq(700UL, tr.U);
        T.Eq(20UL, tr.S);
        // a pid reused by another process: the root is gone
        var p4 = new Jobs.ProcEntry[] { new(10, 1, 50) };
        T.False(tr.Sample(p4, 10, 5, f));
        T.False(tr.Sample(ReadOnlySpan<Jobs.ProcEntry>.Empty, 10, 5, f));
    }

    [Test]
    public static void JsonOfAMacosTreeJobHasNullPressureAndGpuFields()
    {
        var j = new Jobs.Job(new Jobs.Lease(), 100, 100) { Tree_ = new Jobs.Tree() };
        var b = new Codec.Buf();
        Jobs.SummaryJson(b, j, 160);
        T.True(B.IndexOf(Str(b), "\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null,\"e_cpu_wh\"") >= 0);
        j.Tree_ = null;
        b.Clear();
        Jobs.SummaryJson(b, j, 160);
        T.True(B.IndexOf(Str(b), "\"psi_cpu_s\":0.0") >= 0);
    }

    // ------------------------------------------------------------ added

    [Test]
    public static void SummaryJsonWholeLine()
    {
        var l = new Jobs.Lease { Id = "L7", Agent = "cs\"x", Label = "a\tb\u0001", Repo = "r", Locks = "gpu,disk", Cores = 4, Mem = 2147483648, Granted = 1000 };
        var j = new Jobs.Job(l, 1000, 1000) { SeenStart = 1000 };
        j.Unit = "u.service";
        j.Cpu = new Parse.CpuStat { UsageUs = 3_000_000, UserUs = 2_500_000, SystemUs = 500_000 };
        j.CoresMax = 1.75;
        j.Hist[4] = 19;
        j.Hist[7] = 1;
        j.MemPeak = 123;
        j.MemSum = 300;
        j.MemN = 2;
        j.Io = new ulong[] { 4096, 0 };
        j.PsiUs = new ulong[] { 1_250_000, 0, 50_000 };
        j.ECpuJ = 36;
        j.EGpuJ = 0.5;
        var b = new Codec.Buf();
        Jobs.SummaryJson(b, j, 1010);
        T.Eq("{\"v\":1,\"lease\":\"L7\",\"unit\":\"u.service\",\"label\":\"a\\tb\\u0001\",\"as\":\"cs\\\"x\",\"repo\":\"r\",\"locks\":\"gpu,disk\",\"start\":1000,\"wall\":10,\"res_cores\":4.00,\"res_mem\":2147483648,\"cpu_user_s\":2.5,\"cpu_sys_s\":0.5,\"cpu_seen_s\":0.0,\"cores_avg\":0.30,\"cores_p95\":1.00,\"cores_max\":1.75,\"mem_peak\":123,\"mem_avg\":150,\"io_r\":4096,\"io_w\":0,\"psi_cpu_s\":1.3,\"psi_mem_s\":0.0,\"psi_io_s\":0.1,\"vram_peak\":0,\"sm_avg\":0.0,\"gpu_active_s\":0,\"e_cpu_wh\":0.010,\"e_gpu_wh\":0.000,\"e_wh\":0.010,\"end\":1010}", Str(b));
        // a value past Zig's 128-byte buffer prints as 0
        l.Cores = 1e300;
        b.Clear();
        Jobs.SummaryJson(b, j, 1010);
        T.True(B.IndexOf(Str(b), ",\"res_cores\":0,") >= 0);
    }

    [Test]
    public static void LiveJsonNowAndSpark()
    {
        var j = new Jobs.Job(new Jobs.Lease { Id = "L1" }, 100, 100);
        j.Last[Jobs.S.Cpu] = 150;
        j.Last[Jobs.S.Mem] = 7;
        j.Last[Jobs.S.W] = 3;
        j.Spark[0] = 1.5f;
        j.Spark[1] = 0.125f;
        j.Spark[2] = 1.1f;
        j.SparkHead = 3;
        var b = new Codec.Buf();
        Jobs.LiveJson(b, j, 100);
        string s = Str(b);
        T.True(B.IndexOf(s, ",\"now\":{\"cpu\":1.5,\"mem\":7,\"w\":0.3},\"spark\":[null,") >= 0, s);
        T.True(B.EndsWith(s, "null,1.50,0.13,1.10]}"), s);
    }

    [Test]
    public static void JsonParserIsStrictLikeStdJson()
    {
        JVal(" [1, -0.5e1, 1e999, \"a\\u00e9\\ud83d\\ude00\\n\", true, null, {\"k\": []}] ");
        var v = JVal("[1, -0.5e1, 1e999, \"a\\u00e9\\ud83d\\ude00\"]");
        T.Eq(1.0, v.Arr![0].Num);
        T.Eq(-5.0, v.Arr![1].Num);
        T.True(double.IsPositiveInfinity(v.Arr![2].Num));
        T.Eq(B.U("aé😀"), v.Arr![3].Str);
        foreach (var bad in new[] { "[1,]", "[01]", "[1.]", "[-]", "[\"\\x\"]", "[\"\\ud800\"]", "[\"\\udc00\"]", "{\"a\":1,\"a\":2}", "[tru]", "[1 2]", "[\"a\nb\"]", "{1:2}", "[" })
        {
            bool threw = false;
            try { JVal(bad); } catch (ZErr) { threw = true; }
            T.True(threw, bad);
        }
        foreach (var bad in new byte[][] { new byte[] { (byte)'[', (byte)'"', 0xC0, 0x80, (byte)'"', (byte)']' }, new byte[] { (byte)'[', (byte)'"', 0xED, 0xA0, 0x80, (byte)'"', (byte)']' }, new byte[] { (byte)'[', (byte)'"', 0xFF, (byte)'"', (byte)']' } })
        {
            bool threw = false;
            try { Jobs.Json.Parse(bad, 0, bad.Length); } catch (ZErr) { threw = true; }
            T.True(threw, "utf8");
        }
        var ok = new byte[] { (byte)'[', (byte)'"', 0xE2, 0x82, 0xAC, (byte)'"', (byte)']' };
        T.Eq(B.U("€"), Jobs.Json.Parse(ok, 0, ok.Length).Arr![0].Str);
    }

    static Jobs.JVal JVal(string s)
    {
        var b = B.ToBytes(s);
        return Jobs.Json.Parse(b, 0, b.Length);
    }

    sealed class FakeCol : Collector
    {
        public override void Sample(Series.Sample s) => throw new NotImplementedException();
        public override void Info(Codec.Buf output) => throw new NotImplementedException();
        public override void SensorList(Codec.Buf output, Series.Sample s) => throw new NotImplementedException();
    }

    static void W(string dir, string name, string text) => Sys.WriteAtomic(dir, name, B.ToBytes(text));

    [Test]
    public static void TrackerOnAFakeCgroupTree()
    {
        string root = Store.TmpDir("jobstrack");
        try
        {
            var cfg = new Config { DataDir = root + "/data", AgentCoordDir = root + "/ac", CgroupRoot = root + "/cg" };
            Sys.Mkdirp(cfg.AgentCoordDir);
            W(cfg.AgentCoordDir, "state.json", "{\"version\": 3, \"leases\": [{\"id\": \"L5\", \"agent\": \"cs-jobs\", \"label\": \"build\", \"repo\": \"vitals\", \"cores\": 4, \"mem\": 1e9, \"granted\": 1796600000.5, \"locks\": [\"gpu\", \"nas\"]}, {\"id\": \"L6\", \"run_unit\": \"train.service\", \"label\": \"train\"}, 7, {\"id\": 9}], \"queue\": []}");
            string scope = cfg.CgroupRoot + "/app.slice/agent-coord-L5-123.scope";
            string svc = cfg.CgroupRoot + "/app.slice/train.service";
            Sys.Mkdirp(scope);
            Sys.Mkdirp(svc);
            Sys.Mkdirp(cfg.CgroupRoot + "/app.slice/other.service");
            Sys.Mkdirp(cfg.CgroupRoot + "/app.slice/agent-coord.service");
            // cgroup files change in place (the tracker keeps them open)
            void Wp(string d, string name, string text) => System.IO.File.WriteAllBytes(B.Real(d + "/" + name), B.ToBytes(text));
            void Cg(string d, ulong usage, ulong sysu, ulong mem, ulong rb, ulong psi)
            {
                Wp(d, "cpu.stat", $"usage_usec {usage}\nuser_usec {usage - sysu}\nsystem_usec {sysu}\n");
                Wp(d, "memory.current", $"{mem}\n");
                Wp(d, "memory.peak", $"{mem * 2}\n");
                Wp(d, "io.stat", $"8:0 rbytes={rb} wbytes=0 rios=1 wios=0\n");
                Wp(d, "cpu.pressure", $"some avg10=0.00 avg60=0.00 avg300=0.00 total={psi}\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n");
            }
            Cg(scope, 1_000_000, 200_000, 64 << 20, 0, 0);
            Cg(svc, 5_000_000, 0, 1 << 20, 0, 0);
            var col = new FakeCol();
            using (var tr = new Jobs.Tracker(cfg, col))
            {
                // SampleJob stamps last_seen with the real clock (as Zig does)
                long now = Sys.Now() - Z.Mod(Sys.Now(), 2);
                ulong pt = 0;
                tr.TickCgroups(now, col, ref pt);
                T.Eq(2, tr.Leases.Count);
                T.Eq(2, tr.Jobs.Count);
                var j5 = tr.Jobs.Find(x => x.Lease.Id == "L5")!;
                T.Eq("gpu,nas", j5.Lease.Locks);
                T.True(j5.Lease.GpuLock);
                T.Eq(1_796_600_000L, j5.Start);
                T.Eq("agent-coord-L5-123.scope", j5.Unit);
                T.True(j5.Fds[7] < 0); // no cgroup.procs in the fake tree
                // the second sample has a delta (Sys.MonoNs moved on)
                Cg(scope, 3_000_000, 400_000, 128 << 20, 1 << 20, 500_000);
                System.Threading.Thread.Sleep(20);
                tr.TickCgroups(now + 2, col, ref pt);
                T.True(j5.Last[Jobs.S.Cpu] > 0);
                T.Eq(128L, j5.Last[Jobs.S.Mem]);
                T.Eq(256UL << 20, j5.MemPeak);
                T.True(j5.Last[Jobs.S.IoR] > 0);
                T.True(j5.Last[Jobs.S.PsiCpu] >= 0);
                var b = new Codec.Buf();
                tr.WriteJson(b, 0);
                string js = Str(b);
                T.True(B.StartsWith(js, "{\"live\":[{\"v\":1,\"lease\":\""), js);
                T.True(B.EndsWith(js, "],\"done\":[],\"agent_coord\":true}"), js);
                // the job's live block is in its series
                var res = tr.Series("L5");
                long n = 0;
                foreach (var a in res.Find("cpu")!.Aggs) n += a.N;
                T.Eq(1L, n);
                // the scope goes away: the job ends 10 s later with a summary line
                Store.RmTree(scope);
                // a removed cgroup's files fail to read; a deleted plain file
                // still reads, so stand in an fd that fails
                Sys.Close(j5.Fds[0]);
                j5.Fds[0] = 1_000_000;
                tr.TickCgroups(now + 4, col, ref pt);
                T.False(j5.Alive);
                tr.TickCgroups(now + 16, col, ref pt);
                T.Eq(1, tr.Jobs.Count);
                string month = Sys.ReadFileAlloc(tr.JobsDir + "/" + Jobs.MonthName(now + 16) + ".jsonl", 1 << 20);
                T.True(B.StartsWith(month, "{\"v\":1,\"lease\":\"L5\",\"unit\":\"agent-coord-L5-123.scope\",\"label\":\"build\",\"as\":\"cs-jobs\",\"repo\":\"vitals\",\"locks\":\"gpu,nas\",\"start\":1796600000,\"wall\":" + Z.D(now + 16 - 1796600000) + ",\"res_cores\":4.00,\"res_mem\":1000000000,"), month);
                T.True(B.EndsWith(month, ",\"end\":" + Z.D(now + 16) + "}\n"), month);
                // its block went to the day file
                var res2 = Jobs.ReadJobSeries(tr.JobsDir, "L5", 0);
                n = 0;
                foreach (var a in res2.Find("cpu")!.Aggs) n += a.N;
                T.Eq(1L, n);
                b.Clear();
                tr.WriteJson(b, 1);
                T.True(B.IndexOf(Str(b), "],\"done\":[{\"v\":1,\"lease\":\"L5\"") >= 0);
                // persist and restore of the live accumulators
                var j6 = tr.Jobs[0];
                j6.ECpuJ = 12.5;
                j6.CoresMax = 2;
                tr.PersistForTest(now);
                string st = Sys.ReadFileAlloc(tr.JobsDir + "/live.state", 1 << 20);
                T.Eq($"train.service {j6.Start} 12.500 0.000 2.000 2097152 0 0.0 0 0.0\n", st);
            }
            // a new tracker picks up the persisted values
            using (var tr = new Jobs.Tracker(cfg, col))
            {
                ulong pt = 0;
                tr.TickCgroups(Sys.Now() + 100, col, ref pt);
                var j6 = tr.Jobs.Find(x => x.Unit == "train.service")!;
                T.Eq(12.5, j6.ECpuJ);
                T.Eq(2.0, j6.CoresMax);
            }
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void BadStateJsonKeepsTheOldLeases()
    {
        string root = Store.TmpDir("jobsstate");
        try
        {
            var cfg = new Config { DataDir = root + "/data", AgentCoordDir = root + "/ac", CgroupRoot = root + "/cg" };
            Sys.Mkdirp(cfg.AgentCoordDir);
            W(cfg.AgentCoordDir, "state.json", "{\"leases\": [{\"id\": \"L1\", \"pid\": 2147483648.0}, {\"id\": \"L2\", \"pid\": 12.9, \"locks\": [\"a\", 5, \"gpu\"]}]}");
            using var tr = new Jobs.Tracker(cfg, new FakeCol());
            tr.RefreshLeasesForTest(true);
            T.Eq(2, tr.Leases.Count);
            T.Eq(0L, tr.Leases[0].Pid);
            T.Eq(12L, tr.Leases[1].Pid);
            T.Eq("a,gpu", tr.Leases[1].Locks);
            // a duplicate key fails the whole parse (std.json's default)
            System.Threading.Thread.Sleep(20);
            W(cfg.AgentCoordDir, "state.json", "{\"leases\": [{\"id\": \"L3\", \"id\": \"L4\"}]}");
            System.IO.File.SetLastWriteTimeUtc(B.Real(cfg.AgentCoordDir + "/state.json"), DateTime.UtcNow.AddSeconds(5));
            tr.RefreshLeasesForTest(true);
            T.Eq(2, tr.Leases.Count);
            // locks past 96 bytes stop at the last whole item
            string many = "";
            for (int i = 0; i < 20; i++) many += (i > 0 ? ", " : "") + "\"lock" + i + "\"";
            W(cfg.AgentCoordDir, "state.json", "{\"leases\": [{\"id\": \"L5\", \"locks\": [" + many + ", \"gpu\"]}]}");
            System.IO.File.SetLastWriteTimeUtc(B.Real(cfg.AgentCoordDir + "/state.json"), DateTime.UtcNow.AddSeconds(10));
            tr.RefreshLeasesForTest(true);
            T.Eq(1, tr.Leases.Count);
            T.Eq("lock0,lock1,lock2,lock3,lock4,lock5,lock6,lock7,lock8,lock9,lock10,lock11,lock12,lock13,lock14", tr.Leases[0].Locks);
            T.False(tr.Leases[0].GpuLock); // the loop stopped before "gpu"
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void RetentionDropsOldFiles()
    {
        string root = Store.TmpDir("jobsret");
        try
        {
            var cfg = new Config { DataDir = root, AgentCoordDir = root + "/ac", CgroupRoot = root + "/cg", JobsRetention = 86400 * 10 };
            using var tr = new Jobs.Tracker(cfg, new FakeCol());
            long now = 1_796_600_000;
            foreach (var n in new[] { "1795000000.vjs", "1796500000.vjs", "2026-10.jsonl", "2026-12.jsonl", "x.vjs", "live.state" }) W(tr.JobsDir, n, "x");
            tr.RetentionForTest(now);
            var left = Sys.ListDir(tr.JobsDir)!;
            left.Sort(string.CompareOrdinal);
            T.SeqEq(new[] { "1796500000.vjs", "2026-12.jsonl", "live.state", "x.vjs" }, left);
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void JobOfCgroupMatchesASubstringAsZigDoes()
    {
        string root = Store.TmpDir("jobsofpid");
        try
        {
            var cfg = new Config { DataDir = root, AgentCoordDir = root + "/ac", CgroupRoot = root + "/cg" };
            using var tr = new Jobs.Tracker(cfg, new FakeCol());
            tr.Jobs.Add(new Jobs.Job(new Jobs.Lease { Id = "L1" }, 1, 1) { Unit = "a.service" });
            T.Eq(0, tr.JobOfCgroup("/user.slice/user-1.slice/user@1.service/app.slice/a.service"));
            T.Eq(0, tr.JobOfCgroup("/user.slice/app.slice/xa.service"));
            T.Eq(null, tr.JobOfCgroup("/user.slice/b.service"));
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void FrameIterStopsAtCorruptFrames()
    {
        var p = new Codec.Buf();
        p.Text("hello");
        var data = new Codec.Buf();
        data.Bytes(Frame(p));
        data.Bytes(Frame(p));
        var bad = Frame(p);
        bad[8] ^= 1;
        data.Bytes(bad);
        data.Bytes(Frame(p));
        var it = new Jobs.FrameIter(data.ToArray());
        int n = 0;
        while (it.Next() is ArraySegment<byte> seg)
        {
            T.Eq(5, seg.Count);
            n++;
        }
        T.Eq(2, n);
    }
}
