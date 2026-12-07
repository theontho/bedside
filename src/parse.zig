//! Allocation-free parsers for /proc and /sys text. Fixture-tested below.
const std = @import("std");

pub fn parseU64(s: []const u8) ?u64 {
    return std.fmt.parseInt(u64, s, 10) catch null;
}

pub fn parseI64(s: []const u8) ?i64 {
    return std.fmt.parseInt(i64, std.mem.trim(u8, s, " \n\t"), 10) catch null;
}

/// Round to `digits` significant figures (rates rarely need more; it compresses).
pub fn sig(v: f64, digits: u8) f64 {
    if (!(v > 0)) return 0;
    const mag = @floor(std.math.log10(v)) + 1;
    const p = std.math.pow(f64, 10, mag - @as(f64, @floatFromInt(digits)));
    if (p <= 1) return @round(v);
    return @round(v / p) * p;
}

/// Iterate lines of a text buffer.
pub fn lines(text: []const u8) std.mem.SplitIterator(u8, .scalar) {
    return std.mem.splitScalar(u8, text, '\n');
}

pub fn fields(line: []const u8) std.mem.TokenIterator(u8, .any) {
    return std.mem.tokenizeAny(u8, line, " \t");
}

// ---------------------------------------------------------------- /proc/stat

pub const CpuTicks = [8]u64; // user nice system idle iowait irq softirq steal

pub const Stat = struct {
    total: CpuTicks = @splat(0),
    ncores: usize = 0,
    procs_running: u64 = 0,
    procs_blocked: u64 = 0,
    forks: u64 = 0,
};

/// Parse /proc/stat; per-core ticks go into `cores` (up to its length).
pub fn parseStat(text: []const u8, cores: []CpuTicks) Stat {
    var st = Stat{};
    var it = lines(text);
    while (it.next()) |line| {
        if (std.mem.startsWith(u8, line, "cpu")) {
            var f = fields(line);
            const name = f.next() orelse continue;
            var ticks: CpuTicks = @splat(0);
            for (&ticks) |*t| t.* = parseU64(f.next() orelse "0") orelse 0;
            if (name.len == 3) {
                st.total = ticks;
            } else if (st.ncores < cores.len) {
                cores[st.ncores] = ticks;
                st.ncores += 1;
            }
        } else if (std.mem.startsWith(u8, line, "procs_running ")) {
            st.procs_running = parseU64(line[14..]) orelse 0;
        } else if (std.mem.startsWith(u8, line, "procs_blocked ")) {
            st.procs_blocked = parseU64(line[14..]) orelse 0;
        } else if (std.mem.startsWith(u8, line, "processes ")) {
            st.forks = parseU64(line[10..]) orelse 0;
        }
    }
    return st;
}

pub const CpuSplit = struct { busy: f64, usr: f64, sys: f64, iow: f64, nice: f64, steal: f64 };

pub fn cpuSplit(prev: CpuTicks, cur: CpuTicks) ?CpuSplit {
    var d: [8]f64 = undefined;
    var total: f64 = 0;
    for (0..8) |i| {
        d[i] = if (cur[i] >= prev[i]) @floatFromInt(cur[i] - prev[i]) else 0;
        total += d[i];
    }
    if (total <= 0) return null;
    const k = 100 / total;
    return .{
        .busy = (total - d[3] - d[4]) * k,
        .usr = d[0] * k,
        .sys = (d[2] + d[5] + d[6]) * k,
        .iow = d[4] * k,
        .nice = d[1] * k,
        .steal = d[7] * k,
    };
}

// ---------------------------------------------------------------- meminfo

pub const MemInfo = struct {
    total: u64 = 0,
    free: u64 = 0,
    available: u64 = 0,
    buffers: u64 = 0,
    cached: u64 = 0,
    sreclaimable: u64 = 0,
    swap_total: u64 = 0,
    swap_free: u64 = 0,
    sunreclaim: u64 = 0,
    kernel_stack: u64 = 0,
    page_tables: u64 = 0,
    percpu: u64 = 0,

    /// Kernel memory that cannot be reclaimed (kB): the Linux "wired".
    pub fn wired(m: MemInfo) u64 {
        return m.sunreclaim +| m.kernel_stack +| m.page_tables +| m.percpu;
    }
};

/// Values in kB.
pub fn parseMeminfo(text: []const u8) MemInfo {
    var m = MemInfo{};
    var it = lines(text);
    while (it.next()) |line| {
        const colon = std.mem.indexOfScalar(u8, line, ':') orelse continue;
        const key = line[0..colon];
        var f = fields(line[colon + 1 ..]);
        const v = parseU64(f.next() orelse continue) orelse continue;
        const eq = std.mem.eql;
        if (eq(u8, key, "MemTotal")) m.total = v else if (eq(u8, key, "MemFree")) m.free = v else if (eq(u8, key, "MemAvailable")) m.available = v else if (eq(u8, key, "Buffers")) m.buffers = v else if (eq(u8, key, "Cached")) m.cached = v else if (eq(u8, key, "SReclaimable")) m.sreclaimable = v else if (eq(u8, key, "SwapTotal")) m.swap_total = v else if (eq(u8, key, "SwapFree")) m.swap_free = v else if (eq(u8, key, "SUnreclaim")) m.sunreclaim = v else if (eq(u8, key, "KernelStack")) m.kernel_stack = v else if (eq(u8, key, "PageTables")) m.page_tables = v else if (eq(u8, key, "Percpu")) m.percpu = v;
    }
    return m;
}

// ---------------------------------------------------------------- vmstat

pub const VmStat = struct { pswpin: u64 = 0, pswpout: u64 = 0, pgmajfault: u64 = 0 };

pub fn parseVmstat(text: []const u8) VmStat {
    var v = VmStat{};
    var it = lines(text);
    while (it.next()) |line| {
        var f = fields(line);
        const k = f.next() orelse continue;
        const n = parseU64(f.next() orelse continue) orelse continue;
        if (std.mem.eql(u8, k, "pswpin")) v.pswpin = n else if (std.mem.eql(u8, k, "pswpout")) v.pswpout = n else if (std.mem.eql(u8, k, "pgmajfault")) v.pgmajfault = n;
    }
    return v;
}

// ---------------------------------------------------------------- pressure

pub const Pressure = struct { some_us: ?u64 = null, full_us: ?u64 = null, some_avg10: ?f64 = null };

/// /proc/pressure/* or a cgroup's *.pressure.
pub fn parsePressure(text: []const u8) Pressure {
    var p = Pressure{};
    var it = lines(text);
    while (it.next()) |line| {
        var f = fields(line);
        const kind = f.next() orelse continue;
        var total: ?u64 = null;
        var avg10: ?f64 = null;
        while (f.next()) |kv| {
            if (std.mem.startsWith(u8, kv, "total=")) total = parseU64(kv[6..]);
            if (std.mem.startsWith(u8, kv, "avg10=")) avg10 = std.fmt.parseFloat(f64, kv[6..]) catch null;
        }
        if (std.mem.eql(u8, kind, "some")) {
            p.some_us = total;
            p.some_avg10 = avg10;
        } else if (std.mem.eql(u8, kind, "full")) p.full_us = total;
    }
    return p;
}

// ---------------------------------------------------------------- diskstats / net

pub const Disk = struct { name: []const u8, rd_sectors: u64, wr_sectors: u64, io_ms: u64 };

pub const DiskIter = struct {
    it: std.mem.SplitIterator(u8, .scalar),
    pub fn next(d: *DiskIter) ?Disk {
        while (d.it.next()) |line| {
            var f = fields(line);
            var cols: [14][]const u8 = undefined;
            var n: usize = 0;
            while (n < 14) : (n += 1) cols[n] = f.next() orelse break;
            if (n < 14) continue;
            return .{
                .name = cols[2],
                .rd_sectors = parseU64(cols[5]) orelse 0,
                .wr_sectors = parseU64(cols[9]) orelse 0,
                .io_ms = parseU64(cols[12]) orelse 0,
            };
        }
        return null;
    }
};

pub fn diskstats(text: []const u8) DiskIter {
    return .{ .it = lines(text) };
}

pub const Net = struct { name: []const u8, rx: u64, tx: u64 };

pub const NetIter = struct {
    it: std.mem.SplitIterator(u8, .scalar),
    pub fn next(d: *NetIter) ?Net {
        while (d.it.next()) |line| {
            const colon = std.mem.indexOfScalar(u8, line, ':') orelse continue;
            const name = std.mem.trim(u8, line[0..colon], " ");
            var f = fields(line[colon + 1 ..]);
            var cols: [9]u64 = undefined;
            var n: usize = 0;
            while (n < 9) : (n += 1) cols[n] = parseU64(f.next() orelse break) orelse 0;
            if (n < 9) continue;
            return .{ .name = name, .rx = cols[0], .tx = cols[8] };
        }
        return null;
    }
};

pub fn netdev(text: []const u8) NetIter {
    return .{ .it = lines(text) };
}

// ---------------------------------------------------------------- zfs / zram / misc

pub const Arc = struct { size: u64 = 0, hits: u64 = 0, misses: u64 = 0 };

pub fn parseArcstats(text: []const u8) Arc {
    var a = Arc{};
    var it = lines(text);
    while (it.next()) |line| {
        var f = fields(line);
        const k = f.next() orelse continue;
        _ = f.next() orelse continue;
        const v = parseU64(f.next() orelse continue) orelse continue;
        if (std.mem.eql(u8, k, "size")) a.size = v else if (std.mem.eql(u8, k, "hits")) a.hits = v else if (std.mem.eql(u8, k, "misses")) a.misses = v;
    }
    return a;
}

/// zram mm_stat: (orig_data_size, compr_data_size, mem_used_total) bytes.
pub fn parseMmStat(text: []const u8) ?[3]u64 {
    var f = fields(text);
    var out: [3]u64 = undefined;
    for (&out) |*o| o.* = parseU64(f.next() orelse return null) orelse return null;
    return out;
}

pub fn parseLoad1(text: []const u8) ?f64 {
    return (parseLoad(text) orelse return null)[0];
}

/// 1, 5 and 15-minute load averages from /proc/loadavg.
pub fn parseLoad(text: []const u8) ?[3]f64 {
    var f = fields(text);
    var out: [3]f64 = undefined;
    for (&out) |*o| o.* = std.fmt.parseFloat(f64, f.next() orelse return null) catch return null;
    return out;
}

/// "btime N" from /proc/stat: boot time in Unix seconds.
pub fn parseBtime(text: []const u8) ?i64 {
    var it = lines(text);
    while (it.next()) |line| {
        if (std.mem.startsWith(u8, line, "btime ")) return parseI64(line[6..]);
    }
    return null;
}

/// Average "cpu MHz" over the processors listed in /proc/cpuinfo.
pub fn parseCpuinfoMhz(text: []const u8) ?f64 {
    var it = lines(text);
    var sum: f64 = 0;
    var n: usize = 0;
    while (it.next()) |line| {
        if (!std.mem.startsWith(u8, line, "cpu MHz")) continue;
        const colon = std.mem.indexOfScalar(u8, line, ':') orelse continue;
        sum += std.fmt.parseFloat(f64, std.mem.trim(u8, line[colon + 1 ..], " \t")) catch continue;
        n += 1;
    }
    return if (n > 0) sum / @as(f64, @floatFromInt(n)) else null;
}

/// coretemp label "Core 7" -> 7.
pub fn coreLabel(label: []const u8) ?u32 {
    const l = std.mem.trim(u8, label, " \n");
    if (!std.mem.startsWith(u8, l, "Core ")) return null;
    return std.fmt.parseInt(u32, l[5..], 10) catch null;
}

/// APU power split from an amdgpu gpu_metrics v2.x table (watts).
pub const ApuSplit = struct { socket: ?f64, cpu: f64, soc: f64, gfx: ?f64 };

pub fn parseGpuMetricsV2(b: []const u8) ?ApuSplit {
    if (b.len < 64 or b[2] != 2) return null;
    const rd = struct {
        fn u16le(x: []const u8, off: usize) u16 {
            return std.mem.readInt(u16, x[off..][0..2], .little);
        }
    }.u16le;
    const sock = rd(b, 40);
    const cpu = rd(b, 42);
    const soc = rd(b, 44);
    const gfx = rd(b, 46);
    if (cpu == 0xFFFF or soc == 0xFFFF) return null;
    const socket: ?f64 = if (sock > 0 and sock < 1000) @floatFromInt(sock) else null;
    const cpu_w = @as(f64, @floatFromInt(cpu)) / 1000;
    const soc_w = @as(f64, @floatFromInt(soc)) / 1000;
    if (socket) |s| if (cpu_w > s * 1.5 + 5) return null;
    return .{ .socket = socket, .cpu = cpu_w, .soc = soc_w, .gfx = if (gfx == 0xFFFF) null else @as(f64, @floatFromInt(gfx)) / 1000 };
}

/// cgroup cpu.stat: usage/user/system usec.
pub const CpuStat = struct { usage_us: u64 = 0, user_us: u64 = 0, system_us: u64 = 0 };

pub fn parseCpuStat(text: []const u8) CpuStat {
    var c = CpuStat{};
    var it = lines(text);
    while (it.next()) |line| {
        var f = fields(line);
        const k = f.next() orelse continue;
        const v = parseU64(f.next() orelse continue) orelse continue;
        if (std.mem.eql(u8, k, "usage_usec")) c.usage_us = v else if (std.mem.eql(u8, k, "user_usec")) c.user_us = v else if (std.mem.eql(u8, k, "system_usec")) c.system_us = v;
    }
    return c;
}

/// cgroup io.stat summed over devices: rbytes, wbytes.
pub fn parseIoStat(text: []const u8) [2]u64 {
    var out = [2]u64{ 0, 0 };
    var it = lines(text);
    while (it.next()) |line| {
        var f = fields(line);
        _ = f.next() orelse continue;
        while (f.next()) |kv| {
            if (std.mem.startsWith(u8, kv, "rbytes=")) out[0] +|= parseU64(kv[7..]) orelse 0;
            if (std.mem.startsWith(u8, kv, "wbytes=")) out[1] +|= parseU64(kv[7..]) orelse 0;
        }
    }
    return out;
}

/// The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path").
pub fn cgroupV2Path(text: []const u8) ?[]const u8 {
    var it = lines(text);
    while (it.next()) |line| {
        if (std.mem.startsWith(u8, line, "0::")) return line[3..];
    }
    return null;
}

/// Increase of a counter that wraps at `max` (RAPL energy_uj): a counter
/// that went down wrapped once, unless the range is unknown or the previous
/// value lies above the stated maximum (then the delta is unknown: 0).
pub fn wrapDelta(cur: u64, prev: u64, max: u64) u64 {
    if (cur >= prev) return cur - prev;
    if (max == 0 or prev > max) return 0;
    return cur +| (max - prev);
}

/// Topology of logical CPU `cpu` under `root` (normally
/// /sys/devices/system/cpu): core_id and physical_package_id (0 if absent).
/// Null when the CPU has no core_id (past the last CPU).
pub const Topo = struct { core: u64, pkg: u64 };
pub fn readCpuTopo(root: []const u8, cpu: usize) ?Topo {
    const sys = @import("sys.zig");
    var pb: [512]u8 = undefined;
    // separate buffers: the first value must survive the second read
    var cb: [16]u8 = undefined;
    var kb: [16]u8 = undefined;
    const cid = sys.readSmall(sys.fmtz(&pb, "{s}/cpu{d}/topology/core_id", .{ root, cpu }) catch return null, &cb) orelse return null;
    const pid = sys.readSmall(sys.fmtz(&pb, "{s}/cpu{d}/topology/physical_package_id", .{ root, cpu }) catch return null, &kb) orelse "0";
    return .{ .core = parseU64(cid) orelse 999999, .pkg = parseU64(pid) orelse 0 };
}

// ---------------------------------------------------------------- tests

const testing = std.testing;

const stat_fixture =
    \\cpu  1000 50 300 8000 100 10 20 0 0 0
    \\cpu0 500 25 150 4000 50 5 10 0 0 0
    \\cpu1 500 25 150 4000 50 5 10 0 0 0
    \\intr 12345 1 2 3
    \\ctxt 999
    \\btime 1700000000
    \\processes 4242
    \\procs_running 3
    \\procs_blocked 1
    \\
;

test "parseStat and cpuSplit" {
    var cores: [4]CpuTicks = undefined;
    const st = parseStat(stat_fixture, &cores);
    try testing.expectEqual(@as(usize, 2), st.ncores);
    try testing.expectEqual(@as(u64, 1000), st.total[0]);
    try testing.expectEqual(@as(u64, 4242), st.forks);
    try testing.expectEqual(@as(u64, 3), st.procs_running);
    var later = st.total;
    later[0] += 60; // user
    later[2] += 20; // system
    later[3] += 100; // idle
    later[4] += 20; // iowait
    const s = cpuSplit(st.total, later).?;
    try testing.expectApproxEqAbs(@as(f64, 40), s.busy, 1e-9);
    try testing.expectApproxEqAbs(@as(f64, 30), s.usr, 1e-9);
    try testing.expectApproxEqAbs(@as(f64, 10), s.iow, 1e-9);
    try testing.expect(cpuSplit(st.total, st.total) == null);
}

test "parseMeminfo" {
    const m = parseMeminfo(
        \\MemTotal:       65000000 kB
        \\MemFree:         1000000 kB
        \\MemAvailable:   30000000 kB
        \\Buffers:          100000 kB
        \\Cached:         20000000 kB
        \\SwapCached:            0 kB
        \\SReclaimable:     500000 kB
        \\SwapTotal:       8000000 kB
        \\SwapFree:        7000000 kB
        \\SUnreclaim:       300000 kB
        \\KernelStack:       20000 kB
        \\PageTables:        60000 kB
        \\Percpu:            10000 kB
        \\
    );
    try testing.expectEqual(@as(u64, 390000), m.wired());
    try testing.expectEqual(@as(u64, 65000000), m.total);
    try testing.expectEqual(@as(u64, 30000000), m.available);
    try testing.expectEqual(@as(u64, 500000), m.sreclaimable);
    try testing.expectEqual(@as(u64, 7000000), m.swap_free);
}

test "parsePressure, vmstat, arcstats, mm_stat, load" {
    const p = parsePressure(
        \\some avg10=1.50 avg60=0.80 avg300=0.10 total=123456
        \\full avg10=0.00 avg60=0.00 avg300=0.00 total=789
        \\
    );
    try testing.expectEqual(@as(?u64, 123456), p.some_us);
    try testing.expectEqual(@as(?u64, 789), p.full_us);
    try testing.expectApproxEqAbs(@as(f64, 1.5), p.some_avg10.?, 1e-9);
    const cpu_only = parsePressure("some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n");
    try testing.expect(cpu_only.full_us == null);
    const v = parseVmstat("nr_free_pages 1\npswpin 10\npswpout 20\npgmajfault 30\n");
    try testing.expectEqual(@as(u64, 20), v.pswpout);
    const a = parseArcstats(
        \\13 1 0x01 123 33456 1234 5678
        \\name                            type data
        \\hits                            4    1000
        \\misses                          4    10
        \\size                            4    2147483648
        \\
    );
    try testing.expectEqual(@as(u64, 2147483648), a.size);
    try testing.expectEqual(@as(u64, 10), a.misses);
    try testing.expectEqual(@as(u64, 4096), parseMmStat("4096 1024 2048 0 2048 0 0 0 0\n").?[0]);
    try testing.expectApproxEqAbs(@as(f64, 2.5), parseLoad1("2.50 1.00 0.50 2/300 1234\n").?, 1e-9);
    const l = parseLoad("2.50 1.00 0.50 2/300 1234\n").?;
    try testing.expectApproxEqAbs(@as(f64, 0.5), l[2], 1e-9);
    try testing.expectEqual(@as(?i64, 1700000000), parseBtime("cpu 1 2 3\nbtime 1700000000\nprocesses 5\n"));
    try testing.expectApproxEqAbs(@as(f64, 3000), parseCpuinfoMhz("processor\t: 0\ncpu MHz\t\t: 2000.000\nprocessor\t: 1\ncpu MHz\t\t: 4000.000\n").?, 1e-9);
    try testing.expectEqual(@as(?u32, 7), coreLabel("Core 7\n"));
    try testing.expectEqual(@as(?u32, null), coreLabel("Package id 0\n"));
}

test "diskstats and net/dev" {
    var d = diskstats(
        \\ 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0
        \\   8       0 sda 1 2 3
        \\   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0
        \\
    );
    const a = d.next().?;
    try testing.expectEqualStrings("nvme0n1", a.name);
    try testing.expectEqual(@as(u64, 2048), a.rd_sectors);
    try testing.expectEqual(@as(u64, 4096), a.wr_sectors);
    try testing.expectEqual(@as(u64, 700), a.io_ms);
    try testing.expectEqualStrings("sdb", d.next().?.name);
    try testing.expect(d.next() == null);
    var n = netdev(
        \\Inter-|   Receive                                                |  Transmit
        \\ face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
        \\    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0
        \\  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0
        \\
    );
    try testing.expectEqualStrings("lo", n.next().?.name);
    const e = n.next().?;
    try testing.expectEqualStrings("eth0", e.name);
    try testing.expectEqual(@as(u64, 7000), e.tx);
}

test "cgroup files" {
    const c = parseCpuStat("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n");
    try testing.expectEqual(@as(u64, 1500), c.usage_us);
    const io = parseIoStat("259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n8:0 rbytes=1 wbytes=2\n");
    try testing.expectEqual(@as(u64, 101), io[0]);
    try testing.expectEqual(@as(u64, 202), io[1]);
    try testing.expectEqualStrings("/user.slice/x.scope", cgroupV2Path("0::/user.slice/x.scope\n").?);
}

test "sig and gpu_metrics" {
    try testing.expectEqual(@as(f64, 1200), sig(1234, 2));
    try testing.expectEqual(@as(f64, 7), sig(7.2, 2));
    try testing.expectEqual(@as(f64, 0), sig(-1, 2));
    var b: [80]u8 = @splat(0);
    b[2] = 2;
    std.mem.writeInt(u16, b[40..42], 15, .little);
    std.mem.writeInt(u16, b[42..44], 6000, .little);
    std.mem.writeInt(u16, b[44..46], 4000, .little);
    std.mem.writeInt(u16, b[46..48], 0xFFFF, .little);
    const s = parseGpuMetricsV2(&b).?;
    try testing.expectApproxEqAbs(@as(f64, 6), s.cpu, 1e-9);
    try testing.expect(s.gfx == null);
    try testing.expectEqual(@as(?f64, 15), s.socket);
}

test "saturating sums: io.stat and wired" {
    const io = parseIoStat("8:0 rbytes=18446744073709551615 wbytes=1\n8:16 rbytes=5 wbytes=2\n");
    try testing.expectEqual(@as(u64, std.math.maxInt(u64)), io[0]);
    try testing.expectEqual(@as(u64, 3), io[1]);
    const m = MemInfo{ .sunreclaim = std.math.maxInt(u64), .percpu = 10 };
    try testing.expectEqual(@as(u64, std.math.maxInt(u64)), m.wired());
}

test "wrapDelta" {
    try testing.expectEqual(@as(u64, 5), wrapDelta(15, 10, 100));
    try testing.expectEqual(@as(u64, 15), wrapDelta(5, 90, 100));
    try testing.expectEqual(@as(u64, 0), wrapDelta(5, 90, 0));
    // previous reading above the stated maximum: unknown, not a panic
    try testing.expectEqual(@as(u64, 0), wrapDelta(5, 500, 100));
}

test "readCpuTopo reads core_id and physical_package_id separately" {
    const sys = @import("sys.zig");
    var rb: [512]u8 = undefined;
    const base = sys.getenv("TMPDIR") orelse "/tmp";
    const root = try std.fmt.bufPrint(&rb, "{s}/vitals-test-topo-{d}", .{ std.mem.trimEnd(u8, base, "/"), sys.c.getpid() });
    var pb: [600]u8 = undefined;
    try sys.mkdirp(try std.fmt.bufPrint(&pb, "{s}/cpu0/topology", .{root}));
    try sys.writeAtomic(try std.fmt.bufPrint(&pb, "{s}/cpu0/topology", .{root}), "core_id", "3\n");
    try sys.writeAtomic(try std.fmt.bufPrint(&pb, "{s}/cpu0/topology", .{root}), "physical_package_id", "1\n");
    defer {
        var b2: [600]u8 = undefined;
        sys.unlink(sys.fmtz(&b2, "{s}/cpu0/topology/core_id", .{root}) catch unreachable);
        sys.unlink(sys.fmtz(&b2, "{s}/cpu0/topology/physical_package_id", .{root}) catch unreachable);
        for ([_][]const u8{ "/cpu0/topology", "/cpu0", "" }) |sub| {
            const d = sys.fmtz(&b2, "{s}{s}", .{ root, sub }) catch unreachable;
            _ = sys.c.rmdir(d.ptr);
        }
    }
    const t = readCpuTopo(root, 0).?;
    try testing.expectEqual(@as(u64, 3), t.core);
    try testing.expectEqual(@as(u64, 1), t.pkg);
    try testing.expect(readCpuTopo(root, 1) == null);
}
