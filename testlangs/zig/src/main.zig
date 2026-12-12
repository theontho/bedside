const std = @import("std");
const sys = @import("sys.zig");
const config = @import("config.zig");
const daemon = @import("daemon.zig");
const status = @import("status.zig");
const report = @import("report.zig");

/// A panic in the TUI must not leave the terminal in raw or mouse mode.
pub const panic = std.debug.FullPanic(panicRestore);

fn panicRestore(msg: []const u8, first_trace_addr: ?usize) noreturn {
    @import("tui.zig").emergencyRestore();
    std.debug.defaultPanic(msg, first_trace_addr);
}

fn fail(e: anyerror) noreturn {
    if (e != error.BadArgs and e != error.Connect) sys.eprint("vitals: {s}\n", .{@errorName(e)});
    std.process.exit(1);
}

const usage =
    \\vitals: compact system stats daemon and TUI
    \\
    \\usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)
    \\       vitals --version | --help
    \\              [--style btop|classic]                   TUI look (b toggles it; config: style)
    \\              [--privacy 1|2]                          for screenshots: 1 hides host names and
    \\                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)
    \\              [--fleet]                                every host at once (f toggles it)
    \\              [--no-mouse]                             no clicks/wheel; the terminal keeps its
    \\                                                       own selection (config: mouse = false)
    \\       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API
    \\       vitals status                                     daemon and storage status
    \\       vitals summary --since 7d [--json]                metric statistics, power and cost
    \\       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency
    \\       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv
    \\       vitals fsck                                       verify stored chunks
    \\       vitals import-host-telemetry DIR                  import host-telemetry archives
    \\
;

const with_value = [_][]const u8{ "--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--keys", "--metrics", "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--scroll", "--until", "--zoom", "-n" };
const flags = [_][]const u8{ "--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse" };
var bad_arg: usize = 0;

/// The positional words of `list` (command, then its arguments), skipping
/// options and their values. UnknownOption (index in `bad_arg`) for an
/// option that is not known; extra positionals past `out` are dropped.
fn splitArgs(list: []const [:0]const u8, out: [][]const u8) error{UnknownOption}![]const []const u8 {
    var n: usize = 0;
    var i: usize = 0;
    while (i < list.len) : (i += 1) {
        const x = list[i];
        if (x.len < 2 or x[0] != '-') {
            if (n < out.len) {
                out[n] = x;
                n += 1;
            }
            continue;
        }
        const name = if (std.mem.indexOfScalar(u8, x, '=')) |e| x[0..e] else x;
        var known = false;
        for (with_value) |o| if (std.mem.eql(u8, o, name)) {
            known = true;
            if (name.len == x.len) i += 1; // skip its value
        };
        for (flags) |o| if (std.mem.eql(u8, o, x)) {
            known = true;
        };
        if (!known) {
            bad_arg = i;
            return error.UnknownOption;
        }
    }
    return out[0..n];
}

test "the command is found after options" {
    // regression: `vitals --data D daemon` started the TUI (the command was
    // argv[1] only)
    var buf: [8][]const u8 = undefined;
    const t = std.testing;
    var p = try splitArgs(&.{ "--data", "D", "daemon" }, &buf);
    try t.expectEqual(@as(usize, 1), p.len);
    try t.expectEqualStrings("daemon", p[0]);
    p = try splitArgs(&.{ "--config=X", "status" }, &buf);
    try t.expectEqualStrings("status", p[0]);
    p = try splitArgs(&.{ "import-host-telemetry", "--data", "D", "DIR" }, &buf);
    try t.expectEqual(@as(usize, 2), p.len);
    try t.expectEqualStrings("DIR", p[1]);
    p = try splitArgs(&.{ "--data", "D", "import-host-telemetry", "DIR" }, &buf);
    try t.expectEqualStrings("import-host-telemetry", p[0]);
    try t.expectEqualStrings("DIR", p[1]);
    p = try splitArgs(&.{ "--dump", "80x24", "--host", "h" }, &buf);
    try t.expectEqual(@as(usize, 0), p.len);
    try t.expectError(error.UnknownOption, splitArgs(&.{ "status", "--nope" }, &buf));
    try t.expectEqual(@as(usize, 1), bad_arg);
}

pub const Args = struct {
    list: []const [:0]const u8,
    i: usize = 0,
    pub fn next(a: *Args) ?[:0]const u8 {
        if (a.i >= a.list.len) return null;
        a.i += 1;
        return a.list[a.i - 1];
    }
    /// Value of --name (or --name=value) anywhere in the arguments.
    pub fn opt(a: *const Args, name: []const u8) ?[]const u8 {
        for (a.list, 0..) |x, i| {
            if (std.mem.eql(u8, x, name) and i + 1 < a.list.len) return a.list[i + 1];
            if (std.mem.startsWith(u8, x, name) and x.len > name.len and x[name.len] == '=') return x[name.len + 1 ..];
        }
        return null;
    }
    pub fn flag(a: *const Args, name: []const u8) bool {
        for (a.list) |x| if (std.mem.eql(u8, x, name)) return true;
        return false;
    }
};

pub fn main(init: std.process.Init.Minimal) !void {
    sys.ignoreSigpipe();
    const gpa = std.heap.c_allocator;
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const argv = try init.args.toSlice(arena.allocator());
    var args = Args{ .list = argv[1..] };
    if (args.flag("-h") or args.flag("--help")) {
        sys.writeAll(sys.stdoutFd(), usage) catch {};
        return;
    }
    if (args.flag("-V") or args.flag("--version")) {
        sys.writeAll(sys.stdoutFd(), "vitals " ++ daemon.version_string ++ "\n") catch {};
        return;
    }
    // reject unknown options rather than ignoring them (an unknown flag used
    // to fall through to the TUI, which then ran without a terminal); the
    // command and its arguments are the words that are not options or
    // option values, wherever they are (`vitals --data D daemon`)
    var pos_buf: [8][]const u8 = undefined;
    const pos = splitArgs(args.list, &pos_buf) catch |e| {
        if (e == error.UnknownOption) sys.eprint("vitals: unknown option {s}\n\n{s}", .{ args.list[bad_arg], usage });
        std.process.exit(2);
    };
    var cfg = config.load(gpa, args.opt("--config")) catch |e| {
        sys.eprint("vitals: config: {s}\n", .{@errorName(e)});
        std.process.exit(2);
    };
    defer cfg.deinit();
    if (args.opt("--data")) |d| cfg.data_dir = d;
    if (args.opt("--socket")) |s| cfg.socket = s;
    if (args.opt("--interval")) |s| {
        // 0 would divide by zero (slots per chunk); as in config.toml, 1..3600
        cfg.interval = std.math.clamp(std.fmt.parseInt(u32, s, 10) catch cfg.interval, 1, 3600);
        cfg.tiers.raw.interval = cfg.interval;
    }
    const cmd: []const u8 = if (pos.len > 0) pos[0] else "tui";
    const eql = std.mem.eql;
    if (eql(u8, cmd, "tui")) {
        const tui = @import("tui.zig");
        if (args.opt("--dump") == null and args.opt("--dump-ansi") == null and
            (!sys.isTty(sys.stdinFd()) or !sys.isTty(sys.stdoutFd())))
        {
            sys.eprint("vitals: the TUI needs a terminal (use --dump WxH for text output)\n", .{});
            std.process.exit(2);
        }
        tui.dump_ansi = args.opt("--dump-ansi") != null;
        tui.dump_spec = args.opt("--dump") orelse args.opt("--dump-ansi");
        if (tui.dump_spec) |spec| if (tui.parseDumpSize(spec) == null) {
            sys.eprint("vitals: bad --dump size '{s}' (want WxH)\n", .{spec});
            std.process.exit(2);
        };
        if (args.opt("--zoom")) |z| {
            tui.dump_zoom = std.fmt.parseInt(u8, z, 10) catch 0;
            if (tui.zoomMode(tui.dump_zoom) == null) {
                sys.eprint("vitals: --zoom takes 0 to {d}\n", .{tui.mode_span.len - 1});
                std.process.exit(2);
            }
        }
        tui.dump_jobs = args.flag("--jobs");
        tui.dump_keys = args.opt("--keys");
        tui.style_override = args.opt("--style");
        if (args.opt("--privacy")) |pv| tui.privacy = @min(2, std.fmt.parseInt(u8, pv, 10) catch 1);
        tui.fleet_start = args.flag("--fleet");
        tui.no_mouse = args.flag("--no-mouse");
        if (args.opt("--scroll")) |sc| tui.dump_scroll = std.fmt.parseInt(usize, sc, 10) catch {
            sys.eprint("vitals: --scroll takes a number of rows\n", .{});
            std.process.exit(2);
        };
        try tui.main(gpa, &cfg, args.opt("--host"));
    } else if (eql(u8, cmd, "daemon")) {
        daemon.main(gpa, &cfg) catch std.process.exit(1);
    } else if (eql(u8, cmd, "summary")) {
        report.summary(gpa, &cfg, args.opt("--host"), args.opt("--since"), args.flag("--json")) catch |e| fail(e);
    } else if (eql(u8, cmd, "jobs")) {
        report.jobs(gpa, &cfg, args.opt("--host"), args.opt("--since"), args.opt("--by"), args.flag("--json")) catch |e| fail(e);
    } else if (eql(u8, cmd, "export")) {
        report.exportCsv(gpa, &cfg, args.opt("--host"), args.opt("--since"), args.opt("--until"), args.opt("--step"), args.opt("--metrics"), args.flag("--wall")) catch |e| fail(e);
    } else if (eql(u8, cmd, "import-host-telemetry")) {
        if (pos.len < 2) {
            sys.eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n", .{});
            std.process.exit(2);
        }
        @import("import.zig").run(gpa, &cfg, pos[1]) catch |e| fail(e);
    } else if (eql(u8, cmd, "chunk-stats")) {
        try status.chunkStats(gpa, if (pos.len > 1) pos[1] else "");
    } else if (eql(u8, cmd, "bench-jobs")) {
        try benchJobs(gpa, &cfg, &args);
    } else if (eql(u8, cmd, "bench-sample")) {
        try benchSample(gpa, &args);
    } else if (eql(u8, cmd, "bench-procs")) {
        try benchProcs(gpa, &args);
    } else if (eql(u8, cmd, "status")) {
        try status.status(gpa, &cfg, &args);
    } else if (eql(u8, cmd, "fsck")) {
        const bad = try status.fsck(gpa, &cfg);
        if (bad > 0) std.process.exit(1);
    } else {
        sys.eprint("vitals: unknown command '{s}'\n\n{s}", .{ cmd, usage });
        std.process.exit(2);
    }
}

fn threadCpuNs() u64 {
    if (comptime sys.is_windows) {
        return sys.monoNs();
    } else {
        var ts: sys.c.timespec = undefined;
        _ = sys.c.clock_gettime(sys.c.CLOCK.THREAD_CPUTIME_ID, &ts);
        return @as(u64, @intCast(ts.sec)) * std.time.ns_per_s + @as(u64, @intCast(ts.nsec));
    }
}

/// Development: CPU per process scan and per `p` answer (the daemon's
/// process panel), scans --sleep-ms apart (default 2000, as the daemon).
fn benchProcs(gpa: std.mem.Allocator, args: *Args) !void {
    const procs = @import("procs.zig");
    const codec = @import("codec.zig");
    const n = std.fmt.parseInt(usize, args.opt("-n") orelse "10", 10) catch 10;
    const pause = std.fmt.parseInt(u32, args.opt("--sleep-ms") orelse "2000", 10) catch 2000;
    var s = procs.Scanner.init(gpa);
    defer s.deinit();
    s.scan(sys.monoNs(), 50);
    var scan_ns: u64 = 0;
    var write_ns: u64 = 0;
    var b = codec.Buf.init(gpa);
    defer b.deinit();
    for (0..n) |_| {
        sys.sleepMs(pause);
        const t0 = threadCpuNs();
        s.scan(sys.monoNs(), 50);
        const t1 = threadCpuNs();
        b.clear();
        try s.write(&b, .{ .key = .cpu, .n = 70 });
        scan_ns += t1 - t0;
        write_ns += threadCpuNs() - t1;
    }
    var out = sys.Out{};
    defer out.flush();
    out.print("{d} processes ({d} unreadable): scan {d} us CPU, answer (70 rows) {d} us CPU\n", .{ s.list.items.len, s.unreadable, scan_ns / n / 1000, write_ns / n / 1000 });
}

/// Development: CPU per job-tracker tick, by phase (uses --data for job files).
fn benchJobs(gpa: std.mem.Allocator, cfg: *config.Config, args: *Args) !void {
    const series = @import("series.zig");
    const collect = @import("collect.zig");
    const jobs = @import("jobs.zig");
    const n = std.fmt.parseInt(usize, args.opt("-n") orelse "20", 10) catch 20;
    var reg = series.Registry.init(gpa);
    defer reg.deinit();
    var col = try collect.Collector.init(gpa, &reg);
    defer col.deinit();
    var s = series.Sample.init(gpa);
    defer s.deinit();
    var tr = try jobs.Tracker.init(gpa, cfg, &col);
    defer tr.deinit();
    var t: i64 = sys.now();
    t -= @mod(t, 2);
    for (0..2) |_| {
        s.reset(reg.count(), sys.now());
        try col.sample(&s);
        try tr.tick(t, &col);
        t += 2;
        sys.sleepMs(1000);
    }
    jobs.prof_ns = @splat(0);
    for (0..n) |_| {
        sys.sleepMs(2000);
        s.reset(reg.count(), sys.now());
        try col.sample(&s);
        try tr.tick(t, &col);
        t += 2;
    }
    var out = sys.Out{};
    defer out.flush();
    var total: u64 = 0;
    for (jobs.prof_ns, jobs.prof_names) |ns, name| {
        out.print("{s}: {d} us/tick\n", .{ name, ns / n / 1000 });
        total += ns;
    }
    out.print("total: {d} us/tick ({d} jobs)\n", .{ total / n / 1000, tr.jobs.items.len });
}

fn benchSample(gpa: std.mem.Allocator, args: *Args) !void {
    const series = @import("series.zig");
    const collect = @import("collect.zig");
    const n = std.fmt.parseInt(usize, args.opt("-n") orelse "20", 10) catch 20;
    const pause = std.fmt.parseInt(u32, args.opt("--sleep-ms") orelse "100", 10) catch 100;
    var reg = series.Registry.init(gpa);
    defer reg.deinit();
    var col = try collect.Collector.init(gpa, &reg);
    defer col.deinit();
    var s = series.Sample.init(gpa);
    defer s.deinit();
    s.reset(reg.count(), sys.now());
    try col.sample(&s);
    if (sys.is_linux) @import("collect_linux.zig").Linux.profile = true;
    const t0 = sys.monoNs();
    const r0 = if (comptime !sys.is_windows) std.posix.getrusage(0) else {};
    for (0..n) |_| {
        sys.sleepMs(pause);
        s.reset(reg.count(), sys.now());
        try col.sample(&s);
    }
    const el = sys.monoNs() - t0 - n * pause * std.time.ns_per_ms;
    var out = sys.Out{};
    defer out.flush();
    const cpu_us: i64 = if (comptime !sys.is_windows) blk: {
        const r1 = std.posix.getrusage(0);
        break :blk (r1.utime.sec - r0.utime.sec + r1.stime.sec - r0.stime.sec) * 1000000 + (r1.utime.usec - r0.utime.usec) + (r1.stime.usec - r0.stime.usec);
    } else 0;
    out.print("{d} series, {d} samples, avg {d} us/sample wall, {d} us/sample CPU\n", .{ reg.count(), n, el / n / 1000, @divFloor(cpu_us, @as(i64, @intCast(n))) });
    if (sys.is_macos) {
        const mac = @import("collect_macos.zig");
        for (mac.prof_ns, mac.prof_names) |ns, name| out.print("  {s}: {d} us\n", .{ name, ns / (n + 1) / 1000 });
    }
    if (sys.is_linux) {
        const names = [_][]const u8{ "temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net" };
        for (names, 0..) |nm, i| out.print("  {s:<9} {d} us\n", .{ nm, @import("collect_linux.zig").Linux.prof_ns[i] / n / 1000 });
    }
    for (reg.list.items, 0..) |sr, i| {
        const v = s.get(@intCast(i));
        if (v == series.MISSING) out.print("{s}=-  ", .{sr.name}) else out.print("{s}={d}/{d}  ", .{ sr.name, v, sr.scale });
    }
    out.print("\n", .{});
}

test {
    _ = @import("codec.zig");
    _ = @import("fs.zig");
    _ = @import("store.zig");
    _ = @import("sys.zig");
    _ = @import("series.zig");
    _ = @import("db.zig");
    _ = @import("parse.zig");
    _ = @import("config.zig");
    _ = @import("proto.zig");
    _ = @import("term.zig");
    _ = @import("graph.zig");
    _ = @import("btop.zig");
    _ = @import("fleet.zig");
    _ = @import("btheme.zig");
    _ = @import("tui_hostile_test.zig");
    _ = @import("tui.zig");
    _ = @import("jobsview.zig");
    _ = @import("jobs.zig");
    _ = @import("energy.zig");
    _ = @import("plug.zig");
    _ = @import("import.zig");
    _ = @import("report.zig");
    _ = @import("daemon.zig");
    _ = @import("status.zig");
    _ = @import("procs.zig");
    _ = @import("sensors.zig");
    _ = @import("panels.zig");
    _ = @import("nvml.zig");
    if (@import("sys.zig").is_macos) _ = @import("collect_macos.zig");
    if (sys.is_linux) _ = @import("collect_linux.zig");
    if (sys.is_windows) {
        _ = @import("win.zig");
        _ = @import("collect_windows.zig");
    }
}
