// Windows-specific unit tests: WinCollector live sample, Named Pipe IPC,
// Windows drive filesystem listing, process scan, and file locking.
using System;
using System.IO;
using System.Linq;
using System.Text;

namespace Vitals.Tests;

public static unsafe class CollectWindowsTests
{
    [Test]
    public static void LiveCollectorProducesCoreMetrics()
    {
        if (!OperatingSystem.IsWindows()) return;
        var reg = new Series.Registry();
        using var col = new CollectWindows.WinCollector(reg);
        var s = new Series.Sample();
        s.Reset(reg.Count(), Sys.Now());
        col.Sample(s);
        uint? memTot = reg.Find("mem.total");
        uint? memUsed = reg.Find("mem.used");
        uint? memAvail = reg.Find("mem.avail");
        uint? procsTotal = reg.Find("procs");
        T.True(memTot.HasValue, "mem.total series registered");
        T.True(memUsed.HasValue, "mem.used series registered");
        T.True(memAvail.HasValue, "mem.avail series registered");
        T.True(procsTotal.HasValue, "procs series registered");
        T.True(s.Get(memTot!.Value) > 0, "mem.total > 0");
        T.True(s.Get(memUsed!.Value) > 0, "mem.used > 0");
        T.True(s.Get(memAvail!.Value) > 0, "mem.avail > 0");
        T.True(s.Get(procsTotal!.Value) > 0, "procs > 0");

        System.Threading.Thread.Sleep(50);
        s.Reset(reg.Count(), Sys.Now());
        col.Sample(s);

        uint? cpu = reg.Find("cpu");
        T.True(cpu.HasValue, "cpu series registered");
        T.True(s.Get(cpu!.Value) >= 0 && s.Get(cpu.Value) <= 1000, "cpu in 0..100%");
    }

    [Test]
    public static void NamedPipeRoundTrip()
    {
        if (!OperatingSystem.IsWindows()) return;
        string sockPath = Path.Combine(Path.GetTempPath(), $"vitals-cs-pipe-test-{Environment.ProcessId}-{Sys.MonoNs()}.sock");
        using var srv = new Daemon.Server();
        srv.ListenUnix(sockPath);
        int lfd = srv.Listeners[0];
        int cfd = Proto.Connect(sockPath);
        try
        {
            int sfd = -1;
            for (int i = 0; i < 50 && sfd < 0; i++)
            {
                sfd = Libc.accept(lfd, null, null);
                if (sfd < 0) System.Threading.Thread.Sleep(10);
            }
            T.True(sfd >= 0, "accept succeeded");
            try
            {
                var msg = Encoding.UTF8.GetBytes("hello-pipe");
                Sys.WriteAll(cfd, msg);
                var buf = new byte[msg.Length];
                int got = 0;
                for (int i = 0; i < 50 && got < msg.Length; i++)
                {
                    fixed (byte* p = buf)
                    {
                        nint n = Libc.read(sfd, p + got, msg.Length - got);
                        if (n > 0) got += (int)n;
                        else System.Threading.Thread.Sleep(10);
                    }
                }
                T.Eq(msg.Length, got);
                T.Eq("hello-pipe", Encoding.UTF8.GetString(buf));
            }
            finally { Sys.Close(sfd); }
        }
        finally { Sys.Close(cfd); }
    }

    [Test]
    public static void FsListWinFindsSystemDrive()
    {
        if (!OperatingSystem.IsWindows()) return;
        var fs = new Fs();
        var reg = new Series.Registry();
        var s = new Series.Sample();
        s.Reset(reg.Count(), Sys.Now());
        fs.Sample(reg, s, Sys.MonoNs());
        T.True(fs.N > 0, "at least one drive");
        T.True(fs.Entries.Take(fs.N).Any(e => e.SizeMib > 0 && e.Mount.EndsWith(":\\", StringComparison.Ordinal)), "has drive mount");
        T.Eq("c", Fs.LabelFor("C:\\", 1));
        T.Eq("d", Fs.LabelFor("d:\\", 1));
    }

    [Test]
    public static void ProcsScanWinFindsSelf()
    {
        if (!OperatingSystem.IsWindows()) return;
        using var sc = new Procs.Scanner();
        sc.Scan(Sys.MonoNs(), null);
        int self = Environment.ProcessId;
        T.True(sc.List.Any(p => p.Pid == self), "self pid present");
    }

    [Test]
    public static void FileLockContention()
    {
        if (!OperatingSystem.IsWindows()) return;
        string path = Path.Combine(Path.GetTempPath(), $"vitals-cs-lock-test-{Environment.ProcessId}-{Sys.MonoNs()}.lock");
        int fd1 = Sys.OpenFlags(path, Libc.O_RDWR | Libc.O_CREAT, 0x180);
        int fd2 = Sys.OpenFlags(path, Libc.O_RDWR, 0x180);
        try
        {
            T.Eq(0, Libc.flock(fd1, Libc.LOCK_EX | Libc.LOCK_NB));
            T.Eq(-1, Libc.flock(fd2, Libc.LOCK_EX | Libc.LOCK_NB));
            T.Eq(0, Libc.flock(fd1, Libc.LOCK_UN));
            T.Eq(0, Libc.flock(fd2, Libc.LOCK_EX | Libc.LOCK_NB));
            T.Eq(0, Libc.flock(fd2, Libc.LOCK_UN));
        }
        finally
        {
            Sys.Close(fd2);
            Sys.Close(fd1);
            try { File.Delete(path); } catch { }
        }
    }
}
