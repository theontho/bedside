// Tests of procs.zig, ported (the fake /proc root tests run on Linux only,
// as in Zig).
using System;
using System.Collections.Generic;

namespace Vitals.Tests;

public static class ProcsTests
{
    static byte[] Bytes(string s) => B.ToBytes(s);

    [Test]
    public static void ParseStatWithAHostileCommandName()
    {
        string text = "4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 15400960 2468 18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n";
        var st = Procs.ParseStat(text)!.Value;
        T.Eq("tmux: server (x) ", st.Comm);
        T.Eq((byte)'S', st.State);
        T.Eq(1, st.Ppid);
        T.Eq(165UL, st.Ticks);
        T.Eq(3u, st.Threads);
        T.Eq(99887766UL, st.Start);
        T.Eq(2468UL, st.RssPages);
        T.True(Procs.ParseStat("12 (x) S 1 2") == null);
        T.True(Procs.ParseStat("garbage") == null);
    }

    [Test]
    public static void ParseIoStatusUidAndCmdline()
    {
        string io = "rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n";
        T.Eq<(ulong, ulong)?>((4096UL, 8192UL), Procs.ParseIo(io));
        T.True(Procs.ParseIo("rchar: 1\n") == null);
        T.Eq<uint?>(1000u, Procs.ParseStatusUid("Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n"));
        T.Eq("python3 -c print(1) ", Procs.Cmdline(Bytes("python3\x00-c\x00print(1)\t\x00"), 64));
        T.Eq("", Procs.Cmdline(Bytes(""), 64));
    }

    [Test]
    public static void MacosProcargs2AndNettopLines()
    {
        var raw = new byte[64];
        System.Buffers.Binary.BinaryPrimitives.WriteInt32LittleEndian(raw, 2);
        var body = Bytes("/bin/zsh\x00\x00\x00zsh\x00-l\x00HOME=/x\x00");
        body.CopyTo(raw, 4);
        T.Eq("zsh -l", Procs.ProcArgs2(raw.AsSpan(0, 4 + body.Length), 64));
        var e = Procs.ParseNettopLine("com.apple.WebKi.8123,3141120,3747468,")!.Value;
        T.Eq(8123, e.Pid);
        T.Eq(3141120UL, e.Rx);
        T.True(Procs.ParseNettopLine(",bytes_in,bytes_out,") == null);
    }

    [Test]
    public static void CutArgumentsAndControls()
    {
        // the 512-byte buffer cuts long command lines; controls become spaces
        var big = new byte[600];
        Array.Fill(big, (byte)'a');
        T.Eq(512, Procs.Cmdline(big, 512).Length);
        T.Eq("a b", Procs.Cmdline(Bytes("a\u0001b"), 64));
        T.Eq("", Procs.ProcArgs2(Bytes("\u0001\u0000"), 64));
    }

    [Test]
    public static void TopNByEachKeyUnknownValuesLast()
    {
        var list = new List<Procs.Proc>
        {
            new() { Pid = 10, Cpu = 5, Mem = 300, Rd = 10, Wr = 0, Watts = 0.5f },
            new() { Pid = 11, Cpu = 50, Mem = 100 },
            new() { Pid = 12, Cpu = null, Mem = 900, Rd = 0, Wr = 1000, Rx = 5, Watts = 2 },
            new() { Pid = 13, Cpu = 50, Mem = 200 },
        };
        var exp = new (Procs.Key k, int a, int b)[]
        {
            (Procs.Key.Cpu, 11, 13),
            (Procs.Key.Mem, 12, 10),
            (Procs.Key.Disk, 12, 10),
            (Procs.Key.Net, 12, 10),
            (Procs.Key.Energy, 12, 10),
        };
        foreach (var e in exp)
        {
            var top = Procs.TopN(list, e.k, 2);
            T.Eq(2, top.Length);
            T.Eq(e.a, list[top[0]].Pid);
            T.Eq(e.b, list[top[1]].Pid);
        }
        var all = Procs.TopN(list, Procs.Key.Cpu, 99);
        T.Eq(12, list[all[3]].Pid); // unknown cpu last
    }

    [Test]
    public static void PPayloadRoundTrip()
    {
        var b = new Codec.Buf();
        b.Text("sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n");
        var p = new Procs.Proc { Pid = 77, Cpu = 12.34f, Mem = 1UL << 30, Rd = 512, Wr = null, Watts = 1.5f };
        p.SetName("my\tproc");
        Procs.WriteRow(b, p, "alice", "my proc --flag\twith tab");
        b.Text("88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n");
        var hdr = new Procs.Header();
        var rows = new Procs.Row[4];
        int n = Procs.Parse(B.FromBytes(b.RO()), hdr, rows);
        T.Eq(2, n);
        T.Eq(Procs.Key.Mem, hdr.Sort);
        T.True(hdr.Keys[(int)Procs.Key.Disk] && !hdr.Keys[(int)Procs.Key.Net]);
        T.True(hdr.EnergyEst);
        T.Eq(412L, hdr.Procs);
        T.Eq(3L, hdr.Unreadable);
        T.Eq(4.0, hdr.Interval);
        T.Eq(77, rows[0].Pid);
        T.Eq("alice", rows[0].User);
        T.Near(12.3, rows[0].Cpu!.Value, 0.001);
        T.Eq((double)(1L << 30), rows[0].Mem!.Value);
        T.True(rows[0].Wr == null && rows[0].Rx == null);
        T.Eq("my proc", rows[0].Name);
        T.Eq("my proc --flag with tab", rows[0].Args);
        T.Eq("sh", rows[1].Name);
        T.True(rows[1].Mem == null);
        // an old or garbled answer: no rows, defaults
        T.Eq(0, Procs.Parse("", hdr, rows));
        T.Eq(0, Procs.Parse("sort=bogus\n\nnot-a-pid\tx\n", hdr, rows));
        T.Eq(Procs.Key.Cpu, hdr.Sort);
    }

    [Test]
    public static void RowTextMatchesZig()
    {
        // f32 values print with the f64 they widen to, as in Zig
        var b = new Codec.Buf();
        var p = new Procs.Proc { Pid = -5, Cpu = 0.05f, Mem = 4096, Rd = 1e300, Watts = 0.0125f };
        p.SetName("x\ny");
        Procs.WriteRow(b, p, "u\r", "");
        T.Eq("-5\tu \t0.1\t4096\t-\t-\t-\t-\t0.013\tx y\t\n", B.FromBytes(b.RO()));
    }

    [Test]
    public static void ALiveScanOfThisMachine()
    {
        using var s = new Procs.Scanner();
        s.Scan(Sys.MonoNs(), 10);
        Sys.SleepMs(50);
        s.Scan(Sys.MonoNs(), 10);
        T.True(s.List.Count > 0);
        // our own process is readable and has memory
        int me = Libc.getpid();
        bool found = false;
        foreach (var p in s.List)
        {
            if (p.Pid != me) continue;
            found = true;
            T.True(p.Mem!.Value > 0);
            T.True(p.Cpu != null);
        }
        T.True(found);
        var b = new Codec.Buf();
        s.Write(b, new Procs.Opts { Key = Procs.Key.Mem, N = 5 });
        var hdr = new Procs.Header();
        var rows = new Procs.Row[8];
        int n = Procs.Parse(B.FromBytes(b.RO()), hdr, rows);
        T.True(n > 0 && n <= 5);
        T.True(rows[0].Name.Length > 0);
        if (n > 1) T.True(rows[0].Mem!.Value >= rows[1].Mem!.Value);
        if (Environment.GetEnvironmentVariable("CS_MACOS_PRINT") == "1") Console.Write(B.FromBytes(b.RO()));
    }

    [Test]
    public static void MacosNettopRun()
    {
        if (!OperatingSystem.IsMacOS()) return;
        using var s = new Procs.Scanner();
        if (!s.NetOk) return;
        s.Scan(Sys.MonoNs(), null);
        s.WantNet(Sys.MonoNs());
        T.True(s.NetUntilNs > 0 && s.NetLastNs > 0);
        T.True(s.Keys()[(int)Procs.Key.Net]);
        T.Eq("cpu,mem,disk,net,energy", s.KeysText());
        if (Environment.GetEnvironmentVariable("CS_MACOS_NET") != "1") return; // slow: two nettop runs 5 s apart
        Sys.SleepMs(5000);
        s.Scan(Sys.MonoNs(), null);
        int rated = 0;
        foreach (var p in s.List) if (p.Rx != null) rated++;
        T.True(rated > 0, "nettop rates");
    }

    [Test]
    public static void LinuxKeepsStatFdsBetweenScansAndDropsThemOnReset()
    {
        if (!Sys.IsLinux) return;
        using var s = new Procs.Scanner();
        s.Scan(Sys.MonoNs(), null);
        int n1 = s.OpenFds;
        T.True(n1 > 0 && n1 <= s.FdBudget);
        Sys.SleepMs(20);
        s.Scan(Sys.MonoNs(), 10);
        // the same processes reuse their fds: no growth beyond new arrivals
        T.True(s.OpenFds <= n1 + 64);
        T.Eq(s.OpenFds, Held(s));
        s.Reset();
        T.Eq(0, s.OpenFds);
    }

    static int Held(Procs.Scanner s)
    {
        int held = 0;
        foreach (var v in s.Prev_.Values)
        {
            if (v.StatFd >= 0) held++;
            if (v.IoFd >= 0) held++;
        }
        return held;
    }

    /// Rewrite a file in place (same inode): a kept fd then reads the new
    /// content, as with /proc.
    static void Overwrite(string dir, string name, string data)
    {
        Sys.Mkdirp(dir);
        int fd = Sys.OpenFlags(dir + "/" + name, Libc.O_WRONLY | Libc.O_CREAT | Libc.O_TRUNC, 0x180);
        try { Sys.WriteAll(fd, data); }
        finally { Sys.Close(fd); }
    }

    static void FakeProc(string root, int pid, ulong ticks, ulong start, ulong rd)
    {
        string dir = root + "/" + pid;
        Overwrite(dir, "stat", $"{pid} (x y) S 1 1 1 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 {start} 100 25 0\n");
        Overwrite(dir, "io", $"rchar: 1\nread_bytes: {rd}\nwrite_bytes: 0\n");
    }

    static Procs.Proc? FindProc(Procs.Scanner s, int pid)
    {
        foreach (var p in s.List) if (p.Pid == pid) return p;
        return null;
    }

    const ulong Ms = 1_000_000;

    [Test]
    public static void LinuxScanOfAFakeProcRoot()
    {
        if (!Sys.IsLinux) return;
        string root = Store.TmpDir("fakeproc");
        try
        {
            FakeProc(root, 100, 1000, 77, 0);
            FakeProc(root, 200, 500, 88, 0);
            Overwrite(root + "/300", "stat", "300 (noio) S 1 1 1 0 -1 0 0 0 0 0 9 0 0 0 20 0 1 0 99 100 25 0\n");
            using var s = Procs.Scanner.InitAt(root);
            s.Scan(1000 * Ms, 10);
            T.Eq(3, s.List.Count);
            T.True(FindProc(s, 100)!.Cpu == null);
            T.Eq(25 * s.Page, FindProc(s, 100)!.Mem!.Value);
            // a first reading keeps no io fd; 300 has no io file: denied
            T.Eq(-1, s.Prev_[100].IoFd);
            T.True(s.Prev_[300].IoDenied);

            // 100 runs 50 ticks and reads 4096 bytes in 2 s; 200 stays idle
            FakeProc(root, 100, 1050, 77, 4096);
            s.Scan(3000 * Ms, 10);
            var p = FindProc(s, 100)!;
            T.Near(25, p.Cpu!.Value, 0.001);
            T.Eq(2048.0, p.Rd!.Value);
            T.Near(10, p.Watts!.Value, 0.001); // all the ticks
            T.Eq(0.0, FindProc(s, 200)!.Rd!.Value);
            T.True(FindProc(s, 300)!.Rd == null);
            T.True(s.Prev_[100].IoFd >= 0); // active: kept

            // the kept io fd reads the new counters
            FakeProc(root, 100, 1060, 77, 6096);
            s.Scan(5000 * Ms, 10);
            T.Eq(1000.0, FindProc(s, 100)!.Rd!.Value);
            T.True(s.Prev_[100].IoFd >= 0);

            // pid 100 reused (another start time): no rates, its old io fd closed
            FakeProc(root, 100, 3, 999, 50);
            s.Scan(7000 * Ms, 10);
            var q = FindProc(s, 100)!;
            T.True(q.Cpu == null && q.Rd == null && q.Watts == null);
            T.Eq(-1, s.Prev_[100].IoFd);
            T.Eq(s.OpenFds, Held(s));
            s.Reset();
            T.Eq(0, s.OpenFds);
        }
        finally { Store.RmTree(root); }
    }

    [Test]
    public static void ScanPeriodWithHysteresis()
    {
        ulong S = Procs.PeriodSmallNs;
        ulong L = Procs.PeriodLargeNs;
        T.Eq(S, Procs.NextPeriod(S, 0));
        T.Eq(S, Procs.NextPeriod(S, 1100));
        T.Eq(L, Procs.NextPeriod(S, 1101));
        T.Eq(L, Procs.NextPeriod(L, 1101));
        T.Eq(L, Procs.NextPeriod(L, 1000)); // between: no flapping
        T.Eq(L, Procs.NextPeriod(L, 900));
        T.Eq(S, Procs.NextPeriod(L, 899));
        T.Eq(S, Procs.NextPeriod(S, 1000));
        var m = new Procs.PowerMean();
        T.Eq<double?>(7, m.Take(7));
        T.Eq<double?>(null, m.Take(null));
        m.Add(10);
        m.Add(null);
        m.Add(double.NaN);
        m.Add(20);
        T.Eq<double?>(15, m.Take(99));
        T.Eq<double?>(99, m.Take(99)); // cleared
    }

    static void FakeStatOnly(string root, int pid)
    {
        Overwrite(root + "/" + pid, "stat", $"{pid} (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 {pid} 100 25 0\n");
    }

    [Test]
    public static void LinuxFakeProcRootPeriodFollowsProcessCount()
    {
        if (!Sys.IsLinux) return;
        string root = Store.TmpDir("fakeproc-period");
        try
        {
            FakeProc(root, 100, 1000, 77, 0);
            FakeProc(root, 200, 500, 88, 0);
            // 1,148 idle processes: 1,150 in all
            for (int i = 0; i < 1148; i++) FakeStatOnly(root, 1000 + i);
            using var s = Procs.Scanner.InitAt(root);
            T.Eq(Procs.PeriodSmallNs, s.PeriodNs);
            s.Scan(1000 * Ms, 10);
            T.Eq(1150, s.List.Count);
            // above 1,100: 4 s, but the scan after a first reading comes at 2 s
            T.Eq(Procs.PeriodLargeNs, s.PeriodNs);
            T.Eq(Procs.PeriodSmallNs, s.PeriodNow());
            T.True(!s.Due(2900 * Ms, 0) && s.Due(3000 * Ms, 0));
            s.Scan(3000 * Ms, 10);
            T.Eq(Procs.PeriodLargeNs, s.PeriodNow());
            T.True(!s.Due(6900 * Ms, 0) && s.Due(6900 * Ms, 100 * Ms) && s.Due(7000 * Ms, 0));
            {
                var b = new Codec.Buf();
                s.Write(b, new Procs.Opts { N = 1, Args = false });
                var hdr = new Procs.Header();
                var rows = new Procs.Row[1];
                Procs.Parse(B.FromBytes(b.RO()), hdr, rows);
                T.Eq(4.0, hdr.Interval);
                T.Eq(1150L, hdr.Procs);
            }

            // 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
            // too; package power over the window is 12 W: rates are per second of
            // the 4 s, not of 2 s
            FakeProc(root, 100, 1200, 77, 8192);
            FakeProc(root, 200, 700, 88, 0);
            s.Scan(7000 * Ms, 12);
            var p = FindProc(s, 100)!;
            T.Near(4, s.WindowS, 1e-9);
            T.Near(50, p.Cpu!.Value, 0.001);
            T.Eq(2048.0, p.Rd!.Value);
            T.Near(6, p.Watts!.Value, 0.001); // half the ticks
            T.Near(6, FindProc(s, 200)!.Watts!.Value, 0.001);
            T.Eq(0f, FindProc(s, 1000)!.Cpu!.Value);

            // down to 950 (between the thresholds): stays at 4 s
            for (int i = 948; i < 1148; i++) Store.RmTree(root + "/" + (1000 + i));
            s.Scan(11000 * Ms, 10);
            T.Eq(950, s.List.Count);
            T.Eq(Procs.PeriodLargeNs, s.PeriodNs);
            // below 900: back to 2 s
            for (int i = 848; i < 948; i++) Store.RmTree(root + "/" + (1000 + i));
            s.Scan(15000 * Ms, 10);
            T.Eq(850, s.List.Count);
            T.Eq(Procs.PeriodSmallNs, s.PeriodNs);
            // up to 1,050 (between): stays at 2 s
            for (int i = 848; i < 1048; i++) FakeStatOnly(root, 1000 + i);
            s.Scan(17000 * Ms, 10);
            T.Eq(1050, s.List.Count);
            T.Eq(Procs.PeriodSmallNs, s.PeriodNs);
            // a pause keeps the period (it follows the host) but needs a new window
            s.Reset();
            T.True(s.Due(17001 * Ms, 0));
            T.Eq(Procs.PeriodSmallNs, s.PeriodNow());
        }
        finally { Store.RmTree(root); }
    }
}
