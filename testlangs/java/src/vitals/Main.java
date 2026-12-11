package vitals;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;

/** Entry point and argument handling (main.zig). */
public final class Main {
    private Main() {}

    static final String USAGE = Sys.u("""
            vitals: compact system stats daemon and TUI

            usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)
                   vitals --version | --help
                          [--style btop|classic]                   TUI look (b toggles it; config: style)
                          [--privacy 1|2]                          for screenshots: 1 hides host names and
                                                                   IPs, 2 also CPU/GPU, disk and NIC names (p)
                          [--fleet]                                every host at once (f toggles it)
                          [--no-mouse]                             no clicks/wheel; the terminal keeps its
                                                                   own selection (config: mouse = false)
                   vitals daemon [--data DIR] [--socket PATH]        collector + read-only API
                   vitals status                                     daemon and storage status
                   vitals summary --since 7d [--json]                metric statistics, power and cost
                   vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency
                   vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv
                   vitals fsck                                       verify stored chunks
                   vitals import-host-telemetry DIR                  import host-telemetry archives
            """);

    static final String[] WITH_VALUE = {"--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--keys", "--metrics",
        "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--scroll", "--until", "--zoom", "-n"};
    static final String[] FLAGS = {"--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse"};
    static int badArg = 0;

    /** The positional words (command, then its arguments); null on an unknown option (index in badArg). */
    static List<String> splitArgs(String[] list) {
        List<String> out = new ArrayList<>();
        for (int i = 0; i < list.length; i++) {
            String x = list[i];
            if (x.length() < 2 || x.charAt(0) != '-') {
                if (out.size() < 8) out.add(x);
                continue;
            }
            int e = x.indexOf('=');
            String name = e >= 0 ? x.substring(0, e) : x;
            boolean known = false;
            for (String o : WITH_VALUE) {
                if (o.equals(name)) {
                    known = true;
                    if (name.length() == x.length()) i++;
                }
            }
            for (String o : FLAGS) if (o.equals(x)) known = true;
            if (!known) {
                badArg = i;
                return null;
            }
        }
        return out;
    }

    static final class Args {
        final String[] list;

        Args(String[] list) { this.list = list; }

        String opt(String name) {
            for (int i = 0; i < list.length; i++) {
                String x = list[i];
                if (x.equals(name) && i + 1 < list.length) return list[i + 1];
                if (x.startsWith(name) && x.length() > name.length() && x.charAt(name.length()) == '=') return x.substring(name.length() + 1);
            }
            return null;
        }

        boolean flag(String name) {
            for (String x : list) if (x.equals(name)) return true;
            return false;
        }
    }

    static void fail(VErr e) {
        if (!e.name.equals("BadArgs") && !e.name.equals("Connect")) Sys.eprint("vitals: " + e.name + "\n");
        exit(1);
    }

    static void exit(int code) {
        System.out.flush();
        Runtime.getRuntime().halt(code);
    }

    /** argv as byte strings: Java decoded them with sun.jnu.encoding. */
    static String[] byteArgs(String[] argv) {
        String[] out = new String[argv.length];
        for (int i = 0; i < argv.length; i++) out[i] = Sys.fromJavaName(argv[i]);
        return out;
    }

    public static void main(String[] argv) {
        Thread.setDefaultUncaughtExceptionHandler((t, e) -> panic(e));
        try {
            run(byteArgs(argv));
        } catch (VErr e) {
            // an error main.zig's `try` would return from main: "error: Name"
            Sys.eprint("error: " + e.name + "\n");
            exit(1);
        } catch (Throwable e) {
            panic(e);
        }
        exit(0);
    }

    /** A Zig panic: restore the terminal, report, abort (exit 134). */
    static void panic(Throwable e) {
        try {
            Tui.emergencyRestore();
        } catch (Throwable x) { /* ignore */ }
        StringBuilder sb = new StringBuilder("thread " + Thread.currentThread().getName() + " panic: " + e + "\n");
        for (StackTraceElement s : e.getStackTrace()) sb.append("    at ").append(s).append('\n');
        Sys.eprint(sb.toString());
        Runtime.getRuntime().halt(134);
    }

    static long devNum(Args a, String name, long def) {
        String v = a.opt(name);
        Long n = v == null ? null : Sys.parseU64(v);
        return n == null ? def : n;
    }

    static void run(String[] list) {
        Args args = new Args(list);
        if (args.flag("-h") || args.flag("--help")) {
            Sys.writeFd(1, USAGE);
            return;
        }
        if (args.flag("-V") || args.flag("--version")) {
            Sys.writeFd(1, "vitals " + Daemon.VERSION_STRING + "\n");
            return;
        }
        if (list.length > 0 && (list[0].equals("fuzz-chunks") || list[0].equals("fuzz-wal") || list[0].equals("recode"))) {
            // developer commands (not in Zig): their options are not in splitArgs' lists
            long n = devNum(args, "-n", list[0].equals("fuzz-wal") ? 2000 : 10000), seed = devNum(args, "--seed", 7);
            exit(switch (list[0]) {
                case "fuzz-chunks" -> Dev.fuzzChunks(args.opt("--from"), args.opt("--out"), n, seed);
                case "fuzz-wal" -> Dev.fuzzWal(n, seed);
                default -> list.length < 2 ? 2 : Dev.recode(list[1], list.length > 2 ? list[2] : null);
            });
        }
        List<String> pos = splitArgs(list);
        if (pos == null) {
            Sys.eprint("vitals: unknown option " + list[badArg] + "\n\n" + USAGE);
            exit(2);
        }
        Config cfg;
        try {
            cfg = Config.load(args.opt("--config"));
        } catch (VErr e) {
            Sys.eprint("vitals: config: " + e.name + "\n");
            exit(2);
            return;
        }
        String d = args.opt("--data");
        if (d != null) cfg.dataDir = d;
        String s = args.opt("--socket");
        if (s != null) cfg.socket = s;
        String iv = args.opt("--interval");
        if (iv != null) {
            Long v = Sys.parseInt(iv, 0, 0xffffffffL);
            cfg.interval = Sys.clamp(v == null ? cfg.interval : v, 1, 3600);
            cfg.tiers.raw.interval = cfg.interval;
        }
        String cmd = pos.isEmpty() ? "tui" : pos.get(0);
        switch (cmd) {
            case "tui" -> {
                if (args.opt("--dump") == null && args.opt("--dump-ansi") == null && (!Native.isatty(0) || !Native.isatty(1))) {
                    Sys.eprint("vitals: the TUI needs a terminal (use --dump WxH for text output)\n");
                    exit(2);
                }
                Tui.dumpAnsi = args.opt("--dump-ansi") != null;
                Tui.dumpSpec = args.opt("--dump") != null ? args.opt("--dump") : args.opt("--dump-ansi");
                if (Tui.dumpSpec != null && Tui.parseDumpSize(Tui.dumpSpec) == null) {
                    Sys.eprint("vitals: bad --dump size '" + Tui.dumpSpec + "' (want WxH)\n");
                    exit(2);
                }
                String z = args.opt("--zoom");
                if (z != null) {
                    Long zv = Sys.parseInt(z, 0, 255);
                    Tui.dumpZoom = zv == null ? 0 : (int) (long) zv;
                    if (Tui.zoomMode(Tui.dumpZoom) < 0) {
                        Sys.eprint("vitals: --zoom takes 0 to " + (Tui.MODE_SPAN.length - 1) + "\n");
                        exit(2);
                    }
                }
                Tui.dumpJobs = args.flag("--jobs");
                Tui.dumpKeys = args.opt("--keys");
                Tui.styleOverride = args.opt("--style");
                String pv = args.opt("--privacy");
                if (pv != null) {
                    Long p = Sys.parseInt(pv, 0, 255);
                    Tui.privacy = (int) Math.min(2, p == null ? 1 : p);
                }
                Tui.fleetStart = args.flag("--fleet");
                Tui.noMouse = args.flag("--no-mouse");
                String sc = args.opt("--scroll");
                if (sc != null) {
                    Long v = Sys.parseU64(sc);
                    if (v == null) {
                        Sys.eprint("vitals: --scroll takes a number of rows\n");
                        exit(2);
                    }
                    Tui.dumpScroll = v;
                }
                Tui.main(cfg, args.opt("--host"));
            }
            case "daemon" -> {
                try {
                    Daemon.main(cfg);
                } catch (VErr e) {
                    exit(1);
                }
            }
            case "summary" -> {
                try {
                    Report.summary(cfg, args.opt("--host"), args.opt("--since"), args.flag("--json"));
                } catch (VErr e) {
                    fail(e);
                }
            }
            case "jobs" -> {
                try {
                    Report.jobs(cfg, args.opt("--host"), args.opt("--since"), args.opt("--by"), args.flag("--json"));
                } catch (VErr e) {
                    fail(e);
                }
            }
            case "export" -> {
                try {
                    Report.exportCsv(cfg, args.opt("--host"), args.opt("--since"), args.opt("--until"), args.opt("--step"), args.opt("--metrics"), args.flag("--wall"));
                } catch (VErr e) {
                    fail(e);
                }
            }
            case "import-host-telemetry" -> {
                if (pos.size() < 2) {
                    Sys.eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n");
                    exit(2);
                }
                try {
                    Import.run(cfg, pos.get(1));
                } catch (VErr e) {
                    fail(e);
                }
            }
            case "chunk-stats" -> Status.chunkStats(pos.size() > 1 ? pos.get(1) : "");
            case "bench-jobs" -> Bench.jobs(cfg, args);
            case "bench-sample" -> Bench.sample(args);
            case "bench-procs" -> Bench.procs(args);
            case "status" -> Status.status(cfg);
            case "fsck" -> {
                long bad = Status.fsck(cfg);
                if (bad > 0) exit(1);
            }
            default -> {
                Sys.eprint("vitals: unknown command '" + cmd + "'\n\n" + USAGE);
                exit(2);
            }
        }
    }

    /** Development benchmarks (bench-sample, bench-jobs, bench-procs). */
    static final class Bench {
        static long threadCpuNs() {
            return Native.threadCpuNs();
        }

        static int n(Args a, String def) {
            Long v = Sys.parseInt(a.opt("-n") == null ? def : a.opt("-n"), 0, Integer.MAX_VALUE);
            return v == null ? Integer.parseInt(def) : (int) (long) v;
        }

        static long sleepMs(Args a, String def) {
            Long v = Sys.parseInt(a.opt("--sleep-ms") == null ? def : a.opt("--sleep-ms"), 0, 0xffffffffL);
            return v == null ? Long.parseLong(def) : v;
        }

        static void procs(Args args) {
            int n = n(args, "10");
            long pause = sleepMs(args, "2000");
            Procs.Scanner s = new Procs.Scanner();
            s.scan(Sys.monoNs(), 50);
            long scanNs = 0, writeNs = 0;
            Codec.Buf b = new Codec.Buf();
            for (int i = 0; i < n; i++) {
                Sys.sleepMs(pause);
                long t0 = threadCpuNs();
                s.scan(Sys.monoNs(), 50);
                long t1 = threadCpuNs();
                b.clear();
                s.write(b, new Procs.Opts(Procs.Key.CPU, 70, false));
                scanNs += t1 - t0;
                writeNs += threadCpuNs() - t1;
            }
            Sys.Out out = new Sys.Out();
            out.print(s.list.size() + " processes (" + s.unreadable + " unreadable): scan " + (scanNs / n / 1000) + " us CPU, answer (70 rows) "
                    + (writeNs / n / 1000) + " us CPU\n");
            out.flush();
        }

        static long procCpuUs() {
            return Native.processCpuNs() / 1000;
        }

        static void jobs(Config cfg, Args args) {
            int n = n(args, "20");
            Series.Registry reg = new Series.Registry();
            Collector col = Collector.create(reg);
            Series.Sample s = new Series.Sample();
            Jobs.Tracker tr = new Jobs.Tracker(cfg, col);
            long t = Sys.now();
            t -= Math.floorMod(t, 2);
            for (int i = 0; i < 2; i++) {
                s.reset(reg.count(), Sys.now());
                col.sample(s);
                tr.tick(t, col);
                t += 2;
                Sys.sleepMs(1000);
            }
            java.util.Arrays.fill(Jobs.profNs, 0);
            for (int i = 0; i < n; i++) {
                Sys.sleepMs(2000);
                s.reset(reg.count(), Sys.now());
                col.sample(s);
                tr.tick(t, col);
                t += 2;
            }
            Sys.Out out = new Sys.Out();
            long total = 0;
            for (int i = 0; i < Jobs.PROF_NAMES.length; i++) {
                out.print(Jobs.PROF_NAMES[i] + ": " + (Jobs.profNs[i] / n / 1000) + " us/tick\n");
                total += Jobs.profNs[i];
            }
            out.print("total: " + (total / n / 1000) + " us/tick (" + tr.jobs.size() + " jobs)\n");
            out.flush();
        }

        static void sample(Args args) {
            int n = n(args, "20");
            long pause = sleepMs(args, "100");
            Series.Registry reg = new Series.Registry();
            Collector col = Collector.create(reg);
            Series.Sample s = new Series.Sample();
            s.reset(reg.count(), Sys.now());
            col.sample(s);
            if (Sys.IS_LINUX) CollectLinux.profile = true;
            long t0 = Sys.monoNs();
            long c0 = procCpuUs();
            for (int i = 0; i < n; i++) {
                Sys.sleepMs(pause);
                s.reset(reg.count(), Sys.now());
                col.sample(s);
            }
            long el = Sys.monoNs() - t0 - n * pause * 1_000_000L;
            long cpu = procCpuUs() - c0;
            Sys.Out out = new Sys.Out();
            out.print(reg.count() + " series, " + n + " samples, avg " + (el / n / 1000) + " us/sample wall, "
                    + Math.floorDiv(cpu, n) + " us/sample CPU\n");
            if (Native.MAC) {
                for (int i = 0; i < CollectMacos.PROF_NAMES.length; i++)
                    out.print("  " + CollectMacos.PROF_NAMES[i] + ": " + (CollectMacos.PROF_NS[i] / (n + 1) / 1000) + " us\n");
            }
            if (Sys.IS_LINUX) {
                for (int i = 0; i < CollectLinux.PROF_NAMES.length; i++)
                    out.print("  " + ZigFmt.padRight(CollectLinux.PROF_NAMES[i], 9) + " " + (CollectLinux.profNs[i] / n / 1000) + " us\n");
            }
            for (int i = 0; i < reg.count(); i++) {
                Series.Def d = reg.get(i);
                long v = s.get(i);
                if (v == Series.MISSING) out.print(d.name() + "=-  ");
                else out.print(d.name() + "=" + v + "/" + d.scale() + "  ");
            }
            out.print("\n");
            out.flush();
        }
    }
}
