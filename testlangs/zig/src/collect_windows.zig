//! Windows collector, from the Win32 and Native APIs (no WMI, no PDH, no
//! administrator rights):
//!
//! - CPU per logical processor: NtQuerySystemInformation(SystemProcessor-
//!   PerformanceInformation); user and system split, busiest core.
//! - Load average: Windows keeps none. `load1/5/15` are the Unix formula
//!   (exponentially damped over 1, 5 and 15 minutes) applied to the number
//!   of runnable threads (running or ready) counted every 5 s from the system
//!   process list, which also gives `procs` and the agent process counts.
//! - Memory: GlobalMemoryStatusEx and K32GetPerformanceInfo; page files via
//!   NtQuerySystemInformation(SystemPageFileInformation).
//! - Disks: IOCTL_DISK_PERFORMANCE on each \\.\PhysicalDriveN (bytes read
//!   and written, busy % from idle time).
//! - Network: GetIfTable2 / GetIfEntry2 (physical adapters and Tailscale).
//! - Filesystems: fixed drives (fs.zig). Battery: GetSystemPowerStatus.
//!   CPU clock: CallNtPowerInformation.
const std = @import("std");
const sys = @import("sys.zig");
const win = @import("win.zig");
const series = @import("series.zig");
const codec = @import("codec.zig");
const fsmod = @import("fs.zig");
const linux = @import("collect_linux.zig");
const Allocator = std.mem.Allocator;
const Registry = series.Registry;
const Sample = series.Sample;

const max_cores = 1024;
const max_disks = 16;
const max_nets = 16;
const rescan_ns: u64 = 60 * std.time.ns_per_s;
const medium_ns: u64 = 5 * std.time.ns_per_s;
const load_ns: u64 = 5 * std.time.ns_per_s;
const page_file_info_class: u32 = 18;
const processor_information_level: u32 = 11;

pub const Shared = struct {
    dt_s: f64 = 0,
    busy_us: f64 = 0,
    pkg_w: ?f64 = null,
    gpu_w: [8]?f64 = @splat(null),
};

const Name = struct {
    buf: [64]u8 = undefined,
    len: usize = 0,
    fn set(n: *Name, s: []const u8) void {
        const v = sys.utf8Prefix(s, n.buf.len);
        n.len = v.len;
        @memcpy(n.buf[0..n.len], v);
    }
    fn get(n: *const Name) []const u8 {
        return n.buf[0..n.len];
    }
};

const Ids = struct {
    cpu: u32 = 0,
    usr: u32 = 0,
    sys_cpu: u32 = 0,
    load1: u32 = 0,
    load5: u32 = 0,
    load15: u32 = 0,
    run: u32 = 0,
    mtotal: u32 = 0,
    mavail: u32 = 0,
    mused: u32 = 0,
    mcache: u32 = 0,
    mfree: u32 = 0,
    mwired: u32 = 0,
    mapp: u32 = 0,
    swused: u32 = 0,
    swtotal: u32 = 0,
    procs: u32 = 0,
    ag: [3]u32 = .{ 0, 0, 0 },
    cmax: u32 = 0,
    cbusy: u32 = 0,
    mhz: u32 = 0,
};

const Disk = struct {
    name: Name = .{},
    h: win.HANDLE = win.INVALID_HANDLE_VALUE,
    ids: [3]u32 = .{ 0, 0, 0 }, // r, w, u
    prev: ?[4]u64 = null, // bytes_read, bytes_written, idle, query
};

const Net = struct {
    luid: u64 = 0,
    index: u32 = 0,
    name: Name = .{},
    kind: []const u8 = "ether",
    ids: [4]u32 = .{ 0, 0, 0, 0 }, // rx, tx, rxt, txt
    prev: ?[2]u64 = null,
    seen: bool = false,
};

fn netName(out: []u8, alias: []const u8) []const u8 {
    var n: usize = 0;
    for (alias) |ch| {
        if (n >= out.len) break;
        if (ch >= 'A' and ch <= 'Z') {
            out[n] = ch + 32;
            n += 1;
        } else if ((ch >= 'a' and ch <= 'z') or (ch >= '0' and ch <= '9') or ch == '_' or ch == '-') {
            out[n] = ch;
            n += 1;
        } else if (n > 0 and out[n - 1] != '-') {
            out[n] = '-';
            n += 1;
        }
    }
    const trimmed = std.mem.trim(u8, out[0..n], "-");
    if (trimmed.len == 0) return "if";
    return sys.utf8Prefix(trimmed, 32);
}

fn damp(load: *[3]f64, n: f64, dt: f64) void {
    const periods = [3]f64{ 60.0, 300.0, 900.0 };
    for (0..3) |i| {
        const e = @exp(-dt / periods[i]);
        load[i] = load[i] * e + n * (1.0 - e);
    }
}

fn kibPerS(bytes: u64, dt: f64) f64 {
    return @as(f64, @floatFromInt(bytes)) / 1024.0 / dt;
}

fn diskPerf(h: win.HANDLE) ?win.DISK_PERFORMANCE {
    var p: win.DISK_PERFORMANCE = .{};
    var ret: u32 = 0;
    const ok = win.DeviceIoControl(
        h,
        win.IOCTL_DISK_PERFORMANCE,
        null,
        0,
        @ptrCast(&p),
        @sizeOf(win.DISK_PERFORMANCE),
        &ret,
        null,
    );
    return if (ok != 0) p else null;
}

fn cpuMhz(ncores: usize) ?f64 {
    const n = std.math.clamp(ncores, 1, 256);
    var buf: [256]win.PROCESSOR_POWER_INFORMATION = undefined;
    const sz: u32 = @intCast(n * @sizeOf(win.PROCESSOR_POWER_INFORMATION));
    if (win.CallNtPowerInformation(processor_information_level, null, 0, @ptrCast(&buf), sz) != 0) return null;
    var sum: u64 = 0;
    var cnt: u64 = 0;
    for (buf[0..n]) |p| {
        if (p.CurrentMhz > 0) {
            sum += p.CurrentMhz;
            cnt += 1;
        }
    }
    if (cnt == 0) return null;
    return @as(f64, @floatFromInt(sum)) / @as(f64, @floatFromInt(cnt));
}

pub const Win = struct {
    gpa: Allocator,
    reg: *Registry,
    shared: Shared = .{},
    id: Ids = .{},
    core_ids: std.ArrayList(u32) = .empty,
    prev: std.ArrayList(win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION) = .empty,
    cur: std.ArrayList(win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION) = .empty,
    ncores: usize = 0,
    prev_ns: u64 = 0,
    disks: [max_disks]Disk = @splat(.{}),
    ndisks: usize = 0,
    nets: [max_nets]Net = @splat(.{}),
    nnets: usize = 0,
    last_scan: u64 = 0,
    last_medium: ?u64 = null,
    mhz_last: ?f64 = null,
    fs: fsmod.Fs = .{},
    cpu_name: Name = .{},
    boot: i64 = 0,
    load: ?[3]f64 = null,
    last_load: ?u64 = null,
    proc_buf: std.ArrayList(u64) = .empty,
    pf_buf: [512]u64 = @splat(0),
    batt_ids: ?[3]u32 = null,

    pub fn init(gpa: Allocator, reg: *Registry) !Win {
        var w = Win{
            .gpa = gpa,
            .reg = reg,
            .boot = sys.now() - @as(i64, @intCast(win.GetTickCount64() / 1000)),
        };
        errdefer w.deinit();

        w.id.cpu = try reg.add("cpu", 10);
        w.id.usr = try reg.add("cpu.usr", 1);
        w.id.sys_cpu = try reg.add("cpu.sys", 1);
        w.id.load1 = try reg.add("load1", 100);
        w.id.load5 = try reg.add("load5", 100);
        w.id.load15 = try reg.add("load15", 100);
        w.id.run = try reg.add("procs.run", 1);
        w.id.mtotal = try reg.add("mem.total", 1);
        w.id.mavail = try reg.add("mem.avail", 1);
        w.id.mused = try reg.add("mem.used", 1);
        w.id.mcache = try reg.add("mem.cache", 1);
        w.id.mfree = try reg.add("mem.free", 1);
        w.id.mwired = try reg.add("mem.wired", 1);
        w.id.mapp = try reg.add("mem.app", 1);
        w.id.swused = try reg.add("swap.used", 1);
        w.id.swtotal = try reg.add("swap.total", 1);
        w.id.procs = try reg.add("procs", 1);
        w.id.ag = .{
            try reg.add("ag.claude", 1),
            try reg.add("ag.codex", 1),
            try reg.add("ag.node", 1),
        };
        w.id.cmax = try reg.add("cpu.max", 10);
        w.id.cbusy = try reg.add("cpu.nbusy", 1);
        w.id.mhz = try reg.add("cpu.mhz", 1);

        var raw_buf: [256]u8 = undefined;
        var clean_buf: [64]u8 = undefined;
        if (win.regString("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString", &raw_buf)) |raw| {
            const cleaned = linux.cleanCpuName(std.mem.trim(u8, raw, " \t"), &clean_buf);
            w.cpu_name.set(if (cleaned.len > 0) cleaned else "CPU");
        } else {
            w.cpu_name.set("CPU");
        }

        var ps: win.SYSTEM_POWER_STATUS = .{};
        if (win.GetSystemPowerStatus(&ps) != 0 and ps.BatteryFlag != 128 and ps.BatteryFlag != 255) {
            w.batt_ids = .{
                try reg.add("batt", 1),
                try reg.add("ac", 1),
                try reg.add("batt.min", 1),
            };
        }

        w.rescan();
        w.last_scan = sys.monoNs();
        return w;
    }

    pub fn deinit(w: *Win) void {
        for (w.disks[0..w.ndisks]) |*d| {
            if (d.h != win.INVALID_HANDLE_VALUE) {
                _ = win.CloseHandle(d.h);
                d.h = win.INVALID_HANDLE_VALUE;
            }
        }
        w.core_ids.deinit(w.gpa);
        w.prev.deinit(w.gpa);
        w.cur.deinit(w.gpa);
        w.proc_buf.deinit(w.gpa);
    }

    fn rescan(w: *Win) void {
        w.scanDisks();
    }

    fn scanDisks(w: *Win) void {
        for (0..max_disks) |n| {
            if (w.ndisks >= max_disks) break;
            var nb: [16]u8 = undefined;
            const name = std.fmt.bufPrint(&nb, "disk{d}", .{n}) catch continue;
            var exists = false;
            for (w.disks[0..w.ndisks]) |*d| {
                if (std.mem.eql(u8, d.name.get(), name)) {
                    exists = true;
                    break;
                }
            }
            if (exists) continue;
            var pb: [64]u8 = undefined;
            const pstr = std.fmt.bufPrint(&pb, "\\\\.\\PhysicalDrive{d}", .{n}) catch continue;
            var wbuf: [64]u16 = undefined;
            const wp = win.toWide(&wbuf, pstr) catch continue;
            const h = win.CreateFileW(wp.ptr, 0, win.FILE_SHARE_READ | win.FILE_SHARE_WRITE, null, win.OPEN_EXISTING, 0, null);
            if (h == win.INVALID_HANDLE_VALUE) continue;
            if (diskPerf(h) == null) {
                _ = win.CloseHandle(h);
                continue;
            }
            const r_id = w.reg.addFmt(1, "d.{s}.r", .{name}) catch {
                _ = win.CloseHandle(h);
                continue;
            };
            const w_id = w.reg.addFmt(1, "d.{s}.w", .{name}) catch {
                _ = win.CloseHandle(h);
                continue;
            };
            const u_id = w.reg.addFmt(1, "d.{s}.u", .{name}) catch {
                _ = win.CloseHandle(h);
                continue;
            };
            var d = Disk{
                .h = h,
                .ids = .{ r_id, w_id, u_id },
            };
            d.name.set(name);
            w.disks[w.ndisks] = d;
            w.ndisks += 1;
        }
    }

    pub fn sample(w: *Win, s: *Sample) !void {
        const now_ns = sys.monoNs();
        const rescan_now = now_ns -| w.last_scan >= rescan_ns;
        if (rescan_now) {
            w.rescan();
            w.last_scan = now_ns;
        }
        const dt: f64 = if (w.prev_ns != 0) @as(f64, @floatFromInt(now_ns -| w.prev_ns)) / 1e9 else 0.0;
        w.shared.dt_s = dt;

        w.sampleCpu(s);

        if (w.last_load == null or now_ns -| w.last_load.? >= load_ns) {
            const ldt: f64 = if (w.last_load) |t| @as(f64, @floatFromInt(now_ns -| t)) / 1e9 else 0.0;
            w.last_load = now_ns;
            w.sampleProcs(s, ldt);
        }
        if (w.load) |l| {
            s.setF(w.id.load1, 100, l[0]);
            s.setF(w.id.load5, 100, l[1]);
            s.setF(w.id.load15, 100, l[2]);
        }

        w.sampleMem(s);
        w.sampleDisks(s, dt);
        w.sampleNets(s, dt, rescan_now or w.prev_ns == 0);

        if (w.last_medium == null or now_ns -| w.last_medium.? >= medium_ns) {
            w.last_medium = now_ns;
            w.mhz_last = cpuMhz(@max(w.ncores, 1));
        }
        if (w.mhz_last) |v| s.setF(w.id.mhz, 1, v);

        w.sampleBattery(s);
        w.fs.sample(w.reg, s, now_ns);
        w.prev_ns = now_ns;
    }

    fn sampleCpu(w: *Win, s: *Sample) void {
        w.shared.busy_us = 0.0;
        const n_raw = win.GetActiveProcessorCount(0xFFFF);
        const n: usize = std.math.clamp(@as(usize, n_raw), 1, max_cores);
        w.cur.resize(w.gpa, n) catch return;
        const sz = @sizeOf(win.SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION);
        var ret: u32 = 0;
        const st = win.NtQuerySystemInformation(
            win.SystemProcessorPerformanceInformation,
            @ptrCast(w.cur.items.ptr),
            @intCast(n * sz),
            &ret,
        );
        if (st != 0) return;
        const got = @min(@as(usize, ret) / sz, n);
        while (w.core_ids.items.len < got) {
            const cid = w.reg.addFmt(1, "c.{d}", .{w.core_ids.items.len}) catch break;
            w.core_ids.append(w.gpa, cid) catch break;
        }
        if (w.prev.items.len == got) {
            var tot: u64 = 0;
            var idle: u64 = 0;
            var user: u64 = 0;
            var max_b: f64 = 0;
            var nbusy: i64 = 0;
            var have_b = false;
            for (0..got) |i| {
                const c = w.cur.items[i];
                const p = w.prev.items[i];
                const di: u64 = @intCast(@max(@as(i64, 0), c.IdleTime -% p.IdleTime));
                const dk: u64 = @intCast(@max(@as(i64, 0), c.KernelTime -% p.KernelTime));
                const du: u64 = @intCast(@max(@as(i64, 0), c.UserTime -% p.UserTime));
                const t = dk + du; // kernel time includes idle time
                const di_c = @min(di, t);
                tot += t;
                idle += di_c;
                user += du;
                if (t > 0) {
                    const b = 100.0 * @as(f64, @floatFromInt(t - di_c)) / @as(f64, @floatFromInt(t));
                    if (i < w.core_ids.items.len) s.setF(w.core_ids.items[i], 1, b);
                    if (!have_b or b > max_b) max_b = b;
                    have_b = true;
                    if (b >= 50.0) nbusy += 1;
                }
            }
            if (tot > 0) {
                const b = @as(f64, @floatFromInt(tot - idle));
                const tf = @as(f64, @floatFromInt(tot));
                const uf = @as(f64, @floatFromInt(user));
                s.setF(w.id.cpu, 10, 100.0 * b / tf);
                s.setF(w.id.usr, 1, 100.0 * uf / tf);
                s.setF(w.id.sys_cpu, 1, 100.0 * @max(0.0, b - uf) / tf);
                w.shared.busy_us = b / 10.0;
            }
            if (have_b) {
                s.setF(w.id.cmax, 10, max_b);
                s.set(w.id.cbusy, nbusy);
            }
        }
        w.ncores = got;
        w.prev.resize(w.gpa, got) catch return;
        @memcpy(w.prev.items[0..got], w.cur.items[0..got]);
    }

    const ProcCountCtx = struct {
        n: i64 = 0,
        run: u32 = 0,
        ag: [3]i64 = .{ 0, 0, 0 },
    };

    fn onProc(ctx: *ProcCountCtx, p: win.WinProc) void {
        ctx.n += 1;
        ctx.run += p.runnable;
        var low: [64]u8 = undefined;
        const m = @min(p.name.len, low.len);
        for (0..m) |i| low[i] = std.ascii.toLower(p.name[i]);
        const s = low[0..m];
        const stem = if (std.mem.endsWith(u8, s, ".exe")) s[0 .. s.len - 4] else s;
        if (linux.agentKind(stem)) |k| ctx.ag[k] += 1;
    }

    fn sampleProcs(w: *Win, s: *Sample, dt: f64) void {
        var ctx = ProcCountCtx{};
        const ok = win.scanProcs(w.gpa, &w.proc_buf, &ctx, onProc);
        if (w.proc_buf.capacity > 4 << 20) {
            w.proc_buf.deinit(w.gpa);
            w.proc_buf = .empty;
        }
        if (!ok) return;
        s.set(w.id.procs, ctx.n);
        s.set(w.id.run, @intCast(ctx.run));
        for (w.id.ag, ctx.ag) |id, cnt| s.set(id, cnt);
        const r: f64 = @floatFromInt(ctx.run);
        if (w.load == null) {
            w.load = .{ r, r, r };
        } else if (dt > 0.0) {
            damp(&w.load.?, r, dt);
        }
    }

    fn mib(b: u64) i64 {
        return @intCast((b +| (@as(u64, 1) << 19)) >> 20);
    }

    fn sampleMem(w: *Win, s: *Sample) void {
        var m: win.MEMORYSTATUSEX = .{};
        var pi: win.PERFORMANCE_INFORMATION = .{};
        const ok = win.GlobalMemoryStatusEx(&m) != 0;
        const ok_pi = win.K32GetPerformanceInfo(&pi, pi.cb) != 0;
        if (ok) {
            const used = m.ullTotalPhys -| m.ullAvailPhys;
            s.set(w.id.mtotal, mib(m.ullTotalPhys));
            s.set(w.id.mavail, mib(m.ullAvailPhys));
            s.set(w.id.mused, mib(used));
            if (ok_pi) {
                const page: u64 = @intCast(pi.PageSize);
                const wired = @as(u64, @intCast(pi.KernelNonpaged)) * page;
                const cache = @as(u64, @intCast(pi.SystemCache)) * page;
                s.set(w.id.mwired, mib(wired));
                s.set(w.id.mcache, mib(cache));
                s.set(w.id.mfree, mib(m.ullAvailPhys -| cache));
                s.set(w.id.mapp, mib(used -| wired));
            }
        }
        if (w.pagefiles()) |pf| {
            s.set(w.id.swtotal, mib(pf[0]));
            s.set(w.id.swused, mib(pf[1]));
        }
    }

    fn pagefiles(w: *Win) ?[2]u64 {
        var ret: u32 = 0;
        const st = win.NtQuerySystemInformation(
            page_file_info_class,
            @ptrCast(&w.pf_buf),
            @intCast(w.pf_buf.len * @sizeOf(u64)),
            &ret,
        );
        if (st != 0) return null;
        const page: u64 = 4096;
        const base: [*]const u8 = @ptrCast(&w.pf_buf);
        var total: u64 = 0;
        var used: u64 = 0;
        var off: usize = 0;
        while (off + 16 <= ret) {
            const f: *align(1) const [4]u32 = @ptrCast(base + off);
            total += @as(u64, f[1]) * page;
            used += @as(u64, f[2]) * page;
            if (f[0] == 0) break;
            off += f[0];
        }
        return .{ total, used };
    }

    fn sampleDisks(w: *Win, s: *Sample, dt: f64) void {
        for (w.disks[0..w.ndisks]) |*d| {
            const p = diskPerf(d.h) orelse continue;
            const cur = [4]u64{
                @intCast(@max(@as(i64, 0), p.BytesRead)),
                @intCast(@max(@as(i64, 0), p.BytesWritten)),
                @intCast(@max(@as(i64, 0), p.IdleTime)),
                @intCast(@max(@as(i64, 0), p.QueryTime)),
            };
            if (d.prev) |o| {
                if (dt > 0.0) {
                    s.setF(d.ids[0], 1, kibPerS(cur[0] -| o[0], dt));
                    s.setF(d.ids[1], 1, kibPerS(cur[1] -| o[1], dt));
                    const q = cur[3] -| o[3];
                    if (q > 0) {
                        const idle = @min(cur[2] -| o[2], q);
                        s.setF(d.ids[2], 1, 100.0 * @as(f64, @floatFromInt(q - idle)) / @as(f64, @floatFromInt(q)));
                    }
                }
            }
            d.prev = cur;
        }
    }

    fn sampleNets(w: *Win, s: *Sample, dt: f64, rescan_now: bool) void {
        if (rescan_now) w.scanNets();
        for (w.nets[0..w.nnets]) |*n| {
            var row = std.mem.zeroes(win.MIB_IF_ROW2);
            row.InterfaceLuid = n.luid;
            n.seen = win.GetIfEntry2(&row) == 0;
            if (!n.seen) {
                n.prev = null;
                continue;
            }
            if (n.prev) |o| {
                if (dt > 0.0) {
                    s.setF(n.ids[0], 1, kibPerS(row.InOctets -| o[0], dt));
                    s.setF(n.ids[1], 1, kibPerS(row.OutOctets -| o[1], dt));
                }
            }
            s.set(n.ids[2], @intCast(row.InOctets >> 20));
            s.set(n.ids[3], @intCast(row.OutOctets >> 20));
            n.prev = .{ row.InOctets, row.OutOctets };
        }
    }

    fn scanNets(w: *Win) void {
        var tbl: ?*win.MIB_IF_TABLE2 = null;
        if (win.GetIfTable2(&tbl) != 0 or tbl == null) return;
        defer win.FreeMibTable(@ptrCast(tbl.?));
        const count: usize = tbl.?.NumEntries;
        const rows: [*]const win.MIB_IF_ROW2 = @ptrCast(&tbl.?.Table);
        for (rows[0..count]) |*r| {
            if (w.nnets >= max_nets) break;
            var dup = false;
            for (w.nets[0..w.nnets]) |*n| {
                if (n.luid == r.InterfaceLuid) {
                    dup = true;
                    break;
                }
            }
            if (dup) continue;
            var abuf: [512]u8 = undefined;
            const alias = win.fromWide(&abuf, &r.Alias);
            const hw = (r.InterfaceAndOperStatusFlags & 1) != 0;
            const filter = (r.InterfaceAndOperStatusFlags & 2) != 0;
            var lower_prefix: [9]u8 = undefined;
            const plen = @min(alias.len, lower_prefix.len);
            for (0..plen) |i| lower_prefix[i] = std.ascii.toLower(alias[i]);
            const kind: []const u8 = if (std.mem.eql(u8, lower_prefix[0..plen], "tailscale"))
                "tailscale"
            else if (!hw or filter)
                continue
            else if (r.Type == 71)
                "wifi"
            else if (r.Type == 6)
                "ether"
            else
                continue;

            var nbuf: [64]u8 = undefined;
            var name = netName(&nbuf, alias);
            var name_dup = false;
            for (w.nets[0..w.nnets]) |*n| {
                if (std.mem.eql(u8, n.name.get(), name)) {
                    name_dup = true;
                    break;
                }
            }
            var nbuf2: [64]u8 = undefined;
            if (name_dup) {
                name = std.fmt.bufPrint(&nbuf2, "{s}-{d}", .{ name, r.InterfaceIndex }) catch name;
            }
            const rx = w.reg.addFmt(1, "n.{s}.rx", .{name}) catch continue;
            const tx = w.reg.addFmt(1, "n.{s}.tx", .{name}) catch continue;
            const rxt = w.reg.addFmt(1, "n.{s}.rxt", .{name}) catch continue;
            const txt = w.reg.addFmt(1, "n.{s}.txt", .{name}) catch continue;
            var net = Net{
                .luid = r.InterfaceLuid,
                .index = r.InterfaceIndex,
                .kind = kind,
                .ids = .{ rx, tx, rxt, txt },
            };
            net.name.set(name);
            w.nets[w.nnets] = net;
            w.nnets += 1;
        }
    }

    fn sampleBattery(w: *Win, s: *Sample) void {
        const ids = w.batt_ids orelse return;
        var ps: win.SYSTEM_POWER_STATUS = .{};
        if (win.GetSystemPowerStatus(&ps) == 0) return;
        if (ps.BatteryLifePercent <= 100) s.set(ids[0], ps.BatteryLifePercent);
        if (ps.ACLineStatus <= 1) s.set(ids[1], ps.ACLineStatus);
        if (ps.BatteryLifeTime != std.math.maxInt(u32) and ps.ACLineStatus == 0) {
            s.set(ids[2], @intCast(ps.BatteryLifeTime / 60));
        }
    }

    pub fn sensorList(_: *Win, _: *codec.Buf, _: *const Sample) !void {}

    pub fn info(w: *const Win, out: *codec.Buf) !void {
        try out.bytes("os=windows\n");
        var fs_copy = w.fs;
        try fs_copy.info(out);
        var buf: [256]u8 = undefined;
        const hdr = std.fmt.bufPrint(&buf, "cpu={s}\ncores={d}\nboot={d}\n", .{ w.cpu_name.get(), w.ncores, w.boot }) catch "";
        try out.bytes(hdr);

        // Fetch IPv4 address table once to match interface indices
        var ip_buf: [8192]u8 = undefined;
        var ip_sz: u32 = ip_buf.len;
        const have_ips = win.GetIpAddrTable(&ip_buf, &ip_sz, 0) == 0 and ip_sz >= 4;
        const num_ips: usize = if (have_ips) std.mem.readInt(u32, ip_buf[0..4], .little) else 0;

        for (w.nets[0..w.nnets]) |*n| {
            if (!n.seen) continue;
            const line = std.fmt.bufPrint(&buf, "if.{s}={s}\n", .{ n.name.get(), n.kind }) catch continue;
            try out.bytes(line);
            if (have_ips) {
                var off: usize = 4;
                for (0..num_ips) |_| {
                    if (off + @sizeOf(win.MIB_IPADDRROW) > ip_sz) break;
                    const row: *align(1) const win.MIB_IPADDRROW = @ptrCast(ip_buf[off..].ptr);
                    off += @sizeOf(win.MIB_IPADDRROW);
                    if (row.dwIndex == n.index and row.dwAddr != 0) {
                        const ip: [4]u8 = @bitCast(row.dwAddr);
                        const aline = std.fmt.bufPrint(&buf, "addr.{s}={d}.{d}.{d}.{d}\n", .{ n.name.get(), ip[0], ip[1], ip[2], ip[3] }) catch break;
                        try out.bytes(aline);
                        break;
                    }
                }
            }
        }
    }
};

test "netName sanitizes Windows adapter aliases" {
    var b: [64]u8 = undefined;
    try std.testing.expectEqualStrings("ethernet-2", netName(&b, "Ethernet 2"));
    try std.testing.expectEqualStrings("wi-fi", netName(&b, "Wi-Fi"));
    try std.testing.expectEqualStrings("tailscale", netName(&b, "Tailscale"));
    try std.testing.expectEqualStrings("if", netName(&b, "   "));
}

test "damp converges toward runnable count" {
    var l = [3]f64{ 0, 0, 0 };
    damp(&l, 4.0, 60.0);
    try std.testing.expect(l[0] > 2.4 and l[0] < 2.6);
    try std.testing.expect(l[1] < l[0]);
    try std.testing.expect(l[2] < l[1]);
}
