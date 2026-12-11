// main.zig: command dispatch, option parsing, the dev bench commands.
using System;
using System.Collections.Generic;

namespace Vitals;

public static class Program
{
    const string Usage =
        "vitals: compact system stats daemon and TUI\n" +
        "\n" +
        "usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)\n" +
        "       vitals --version | --help\n" +
        "              [--style btop|classic]                   TUI look (b toggles it; config: style)\n" +
        "              [--privacy 1|2]                          for screenshots: 1 hides host names and\n" +
        "                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)\n" +
        "              [--fleet]                                every host at once (f toggles it)\n" +
        "              [--no-mouse]                             no clicks/wheel; the terminal keeps its\n" +
        "                                                       own selection (config: mouse = false)\n" +
        "       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API\n" +
        "       vitals status                                     daemon and storage status\n" +
        "       vitals summary --since 7d [--json]                metric statistics, power and cost\n" +
        "       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency\n" +
        "       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv\n" +
        "       vitals fsck                                       verify stored chunks\n" +
        "       vitals import-host-telemetry DIR                  import host-telemetry archives\n";

    static readonly string[] WithValue = { "--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--keys", "--metrics", "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--scroll", "--until", "--zoom", "-n",
        // dev commands of this port (as vitals-go and vitals-c): not in the usage text
        "--from", "--out", "--seed", "--listen" };
    static readonly string[] Flags = { "--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse" };
    static int badArg;

    /// The positional words (command, then its arguments), skipping options
    /// and their values; null (index in badArg) for an unknown option.
    public static List<string>? SplitArgs(IReadOnlyList<string> list, int max = 8)
    {
        var o = new List<string>();
        for (int i = 0; i < list.Count; i++)
        {
            string x = list[i];
            if (x.Length < 2 || x[0] != '-')
            {
                if (o.Count < max) o.Add(x);
                continue;
            }
            int eq = x.IndexOf('=');
            string name = eq >= 0 ? x.Substring(0, eq) : x;
            bool known = false;
            foreach (var w in WithValue)
            {
                if (w == name)
                {
                    known = true;
                    if (name.Length == x.Length) i++;
                }
            }
            foreach (var f in Flags) if (f == x) known = true;
            if (!known)
            {
                badArg = i;
                return null;
            }
        }
        return o;
    }

    public sealed class Args
    {
        public readonly IReadOnlyList<string> List;
        public Args(IReadOnlyList<string> list) { List = list; }
        /// Value of --name (or --name=value) anywhere in the arguments.
        public string? Opt(string name)
        {
            for (int i = 0; i < List.Count; i++)
            {
                string x = List[i];
                if (x == name && i + 1 < List.Count) return List[i + 1];
                if (x.StartsWith(name, StringComparison.Ordinal) && x.Length > name.Length && x[name.Length] == '=') return x.Substring(name.Length + 1);
            }
            return null;
        }
        public bool Flag(string name)
        {
            foreach (var x in List) if (x == name) return true;
            return false;
        }
    }

    static void Fail(ZErr e)
    {
        if (e.Name != "BadArgs" && e.Name != "Connect") Sys.Eprint($"vitals: {e.Name}\n");
        Environment.Exit(1);
    }

    public static int Main(string[] argv)
    {
        var list = new List<string>(argv.Length);
        foreach (var a in argv) list.Add(B.FromUtf16(a));
        try { return Run(list); }
        catch (ZErr e)
        {
            // an error Zig's main returns (`try`): Zig prints "error: Name"
            Sys.Eprint($"error: {e.Name}\n");
            return 1;
        }
        catch (Exception)
        {
            // the equivalent of a Zig panic: put the terminal back, then let
            // the runtime print the exception and abort
            Tui.EmergencyRestore();
            throw;
        }
    }

    static int Run(List<string> list)
    {
        var args = new Args(list);
        if (args.Flag("-h") || args.Flag("--help"))
        {
            try { Sys.WriteAll(1, Usage); } catch (ZErr) { }
            return 0;
        }
        if (args.Flag("-V") || args.Flag("--version"))
        {
            try { Sys.WriteAll(1, "vitals " + Daemon.VersionString + "\n"); } catch (ZErr) { }
            return 0;
        }
        var pos = SplitArgs(list);
        if (pos == null)
        {
            Sys.Eprint($"vitals: unknown option {list[badArg]}\n\n{Usage}");
            return 2;
        }
        Config cfg;
        try { cfg = Config.Load(args.Opt("--config")); }
        catch (ZErr e)
        {
            Sys.Eprint($"vitals: config: {e.Name}\n");
            return 2;
        }
        if (args.Opt("--data") is string d) cfg.DataDir = d;
        if (args.Opt("--socket") is string so) cfg.Socket = so;
        if (args.Opt("--listen") is string li) cfg.Listen = li == "none" ? Array.Empty<string>() : li.Split(',');
        if (args.Opt("--interval") is string ivs)
        {
            cfg.Interval = Math.Clamp(B.ParseU32(ivs) ?? cfg.Interval, 1u, 3600u);
            cfg.Tiers.Raw.Interval = cfg.Interval;
        }
        string cmd = pos.Count > 0 ? pos[0] : "tui";
        switch (cmd)
        {
            case "tui":
                {
                    if (args.Opt("--dump") == null && args.Opt("--dump-ansi") == null && (Libc.isatty(0) == 0 || Libc.isatty(1) == 0))
                    {
                        Sys.Eprint("vitals: the TUI needs a terminal (use --dump WxH for text output)\n");
                        return 2;
                    }
                    Tui.DumpAnsi = args.Opt("--dump-ansi") != null;
                    Tui.DumpSpec = args.Opt("--dump") ?? args.Opt("--dump-ansi");
                    if (Tui.DumpSpec is string spec && Tui.ParseDumpSize(spec) == null)
                    {
                        Sys.Eprint($"vitals: bad --dump size '{spec}' (want WxH)\n");
                        return 2;
                    }
                    if (args.Opt("--zoom") is string zs)
                    {
                        Tui.DumpZoom = B.ParseU8(zs) ?? 0;
                        if (Tui.ZoomMode(Tui.DumpZoom) == null)
                        {
                            Sys.Eprint($"vitals: --zoom takes 0 to {Tui.ModeSpan.Length - 1}\n");
                            return 2;
                        }
                    }
                    Tui.DumpJobs = args.Flag("--jobs");
                    Tui.DumpKeys = args.Opt("--keys");
                    Tui.StyleOverride = args.Opt("--style");
                    if (args.Opt("--privacy") is string pv) Tui.Privacy = Math.Min((byte)2, B.ParseU8(pv) ?? 1);
                    Tui.FleetStart = args.Flag("--fleet");
                    Tui.NoMouse = args.Flag("--no-mouse");
                    if (args.Opt("--scroll") is string sc)
                    {
                        if (B.ParseU64(sc) is not ulong scv || scv > int.MaxValue)
                        {
                            Sys.Eprint("vitals: --scroll takes a number of rows\n");
                            return 2;
                        }
                        Tui.DumpScroll = (int)scv;
                    }
                    Tui.Main(cfg, args.Opt("--host"));
                    return 0;
                }
            case "daemon":
                try { Daemon.Main(cfg); }
                catch (ZErr) { return 1; }
                return 0;
            case "summary":
                try { Report.Summary(cfg, args.Opt("--host"), args.Opt("--since"), args.Flag("--json")); }
                catch (ZErr e) { Fail(e); }
                return 0;
            case "jobs":
                try { Report.Jobs(cfg, args.Opt("--host"), args.Opt("--since"), args.Opt("--by"), args.Flag("--json")); }
                catch (ZErr e) { Fail(e); }
                return 0;
            case "export":
                try { Report.ExportCsv(cfg, args.Opt("--host"), args.Opt("--since"), args.Opt("--until"), args.Opt("--step"), args.Opt("--metrics"), args.Flag("--wall")); }
                catch (ZErr e) { Fail(e); }
                return 0;
            case "import-host-telemetry":
                if (pos.Count < 2)
                {
                    Sys.Eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n");
                    return 2;
                }
                try { Import.Run(cfg, pos[1]); }
                catch (ZErr e) { Fail(e); }
                return 0;
            case "chunk-stats":
                Status.ChunkStats(pos.Count > 1 ? pos[1] : "");
                return 0;
            case "bench-jobs":
                BenchJobs(cfg, args);
                return 0;
            case "bench-sample":
                BenchSample(args);
                return 0;
            case "bench-procs":
                BenchProcs(args);
                return 0;
            case "status":
                Status.Run(cfg);
                return 0;
            case "fsck":
                return Status.Fsck(cfg) > 0 ? 1 : 0;
            case "recode":
                return Dev.Recode(pos.Count > 1 ? pos[1] : "", pos.Count > 2 ? pos[2] : null);
            case "rebuild-rollups":
                return Dev.RebuildRollups(pos.Count > 1 ? pos[1] : "", pos.Count > 2 ? pos[2] : "");
            case "fuzz-chunks":
                return Dev.FuzzChunks(args.Opt("--from"), args.Opt("--out"), NumOpt(args, "-n", 10000), NumOpt(args, "--seed", 7));
            case "fuzz-wal":
                return Dev.FuzzWal(NumOpt(args, "-n", 2000), NumOpt(args, "--seed", 7));
            default:
                Sys.Eprint($"vitals: unknown command '{cmd}'\n\n{Usage}");
                return 2;
        }
    }

    static ulong NumOpt(Args a, string name, ulong def) => a.Opt(name) is string s ? B.ParseU64(s) ?? def : def;

    static int OptInt(Args a, string name, int def) => a.Opt(name) is string s && B.ParseU64(s) is ulong v && v <= int.MaxValue ? (int)v : def;

    static ulong ThreadCpuNs() => (ulong)Libc.ClockNs(Libc.CLOCK_THREAD_CPUTIME_ID);

    /// Development: CPU per process scan and per `p` answer.
    static void BenchProcs(Args args)
    {
        int n = OptInt(args, "-n", 10);
        int pause = OptInt(args, "--sleep-ms", 2000);
        var s = new Procs.Scanner();
        s.Scan(Sys.MonoNs(), 50);
        ulong scanNs = 0, writeNs = 0;
        var b = new Codec.Buf(4096);
        for (int i = 0; i < n; i++)
        {
            Sys.SleepMs((ulong)pause);
            ulong t0 = ThreadCpuNs();
            s.Scan(Sys.MonoNs(), 50);
            ulong t1 = ThreadCpuNs();
            b.Clear();
            s.Write(b, new Procs.Opts { Key = Procs.Key.Cpu, N = 70 });
            scanNs += t1 - t0;
            writeNs += ThreadCpuNs() - t1;
        }
        var o = new Out();
        o.Print($"{s.List.Count} processes ({s.Unreadable} unreadable): scan {scanNs / (ulong)n / 1000} us CPU, answer (70 rows) {writeNs / (ulong)n / 1000} us CPU\n");
        o.Flush();
    }

    /// Development: CPU per job-tracker tick, by phase.
    static void BenchJobs(Config cfg, Args args)
    {
        int n = OptInt(args, "-n", 20);
        var reg = new Series.Registry();
        using var col = Collector.Create(reg);
        var s = new Series.Sample();
        using var tr = new Jobs.Tracker(cfg, col);
        long t = Sys.Now();
        t -= Z.Mod(t, 2);
        for (int i = 0; i < 2; i++)
        {
            s.Reset(reg.Count(), Sys.Now());
            col.Sample(s);
            tr.Tick(t, col);
            t += 2;
            Sys.SleepMs(1000);
        }
        Array.Fill(Jobs.ProfNs, 0UL);
        for (int i = 0; i < n; i++)
        {
            Sys.SleepMs(2000);
            s.Reset(reg.Count(), Sys.Now());
            col.Sample(s);
            tr.Tick(t, col);
            t += 2;
        }
        var o = new Out();
        ulong total = 0;
        for (int i = 0; i < Jobs.ProfNs.Length; i++)
        {
            o.Print($"{Jobs.ProfNames[i]}: {Jobs.ProfNs[i] / (ulong)n / 1000} us/tick\n");
            total += Jobs.ProfNs[i];
        }
        o.Print($"total: {total / (ulong)n / 1000} us/tick ({tr.Jobs.Count} jobs)\n");
        o.Flush();
    }

    static unsafe (long user, long sys) Rusage()
    {
        // struct rusage starts with ru_utime and ru_stime (timeval: 2 x 8 bytes)
        byte* ru = stackalloc byte[256];
        Libc.getrusage(0, ru);
        long* p = (long*)ru;
        return (p[0] * 1000000 + p[1], p[2] * 1000000 + p[3]);
    }

    static void BenchSample(Args args)
    {
        int n = OptInt(args, "-n", 20);
        int pause = OptInt(args, "--sleep-ms", 100);
        var reg = new Series.Registry();
        using var col = Collector.Create(reg);
        var s = new Series.Sample();
        s.Reset(reg.Count(), Sys.Now());
        col.Sample(s);
        if (Sys.IsLinux) CollectLinux.Linux.Profile = true;
        ulong t0 = Sys.MonoNs();
        var r0 = Rusage();
        for (int i = 0; i < n; i++)
        {
            Sys.SleepMs((ulong)pause);
            s.Reset(reg.Count(), Sys.Now());
            col.Sample(s);
        }
        ulong el = Sys.MonoNs() - t0 - (ulong)n * (ulong)pause * 1_000_000;
        var o = new Out();
        var r1 = Rusage();
        long cpuUs = (r1.user - r0.user) + (r1.sys - r0.sys);
        o.Print($"{reg.Count()} series, {n} samples, avg {el / (ulong)n / 1000} us/sample wall, {Z.DivFloor(cpuUs, n)} us/sample CPU\n");
        if (Sys.IsMacos)
        {
            for (int i = 0; i < CollectMacos.ProfNs.Length; i++) o.Print($"  {CollectMacos.ProfNames[i]}: {CollectMacos.ProfNs[i] / (ulong)(n + 1) / 1000} us\n");
        }
        if (Sys.IsLinux)
        {
            string[] names = { "temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net" };
            for (int i = 0; i < names.Length; i++) o.Print($"  {B.PadR(names[i], 9)} {CollectLinux.Linux.ProfNs[i] / (ulong)n / 1000} us\n");
        }
        for (int i = 0; i < reg.List.Count; i++)
        {
            var sr = reg.List[i];
            long v = s.Get((uint)i);
            if (v == Series.MISSING) o.Print($"{sr.Name}=-  ");
            else o.Print($"{sr.Name}={v}/{sr.Scale}  ");
        }
        o.Print("\n");
        o.Flush();
    }
}
