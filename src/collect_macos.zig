//! macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses.
//!
//! - CPU: host_processor_info ticks per core; E/P cluster averages.
//! - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
//!   compressed), vm.swapusage, swap in/out and page-in rates.
//! - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
//!   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
//! - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
//! - Power and GPU: IOReport "Energy Model" (CPU/GPU/ANE/DRAM energy) and
//!   "GPU Stats" residency, as macmon does; whole-machine power from
//!   AppleSmartBattery PowerTelemetryData (SystemLoad).
//! - Temperatures: IOHIDEventSystem sensors (no SMC, no sudo), every 10 s.
//! - Thermal pressure via notify(3); battery percent and AC state.
const std = @import("std");
const sys = @import("sys.zig");
const series = @import("series.zig");
const codec = @import("codec.zig");
const fsmod = @import("fs.zig");
const parse = @import("parse.zig");
const d = @import("darwin.zig");
const sensors = @import("sensors.zig");
const agentKind = @import("collect_linux.zig").agentKind;
const Allocator = std.mem.Allocator;
const Registry = series.Registry;
const Sample = series.Sample;

const max_cores = 64;
const max_nets = 8;
const max_disks = 4;
const max_temps = 16;
const ior_every_ns: u64 = 3900 * std.time.ns_per_ms;

pub const Shared = struct {
    dt_s: f64 = 0,
    busy_us: f64 = 0,
    pkg_w: ?f64 = null,
    gpu_w: [8]?f64 = @splat(null),
};

const Name = struct {
    buf: [32]u8 = undefined,
    len: usize = 0,
    fn set(n: *Name, s: []const u8) void {
        const v = sys.utf8Prefix(s, n.buf.len); // never cut inside a character
        n.len = v.len;
        @memcpy(n.buf[0..n.len], v);
    }
    fn get(n: *const Name) []const u8 {
        return n.buf[0..n.len];
    }
};

const Net = struct {
    name: Name = .{},
    kind: Name = .{},
    index: u32 = 0,
    rx: u32 = 0,
    tx: u32 = 0,
    rxt: u32 = 0,
    txt: u32 = 0,
    prev: ?[2]u64 = null,
    seen: bool = false,
};

const Disk = struct {
    obj: d.io_object_t = 0,
    name: Name = .{},
    r: u32 = 0,
    w: u32 = 0,
    u: u32 = 0,
    prev: ?[3]u64 = null,
};

const TempKind = enum { cpu, gpu, ssd, batt };
const Temp = struct { svc: *const anyopaque, kind: TempKind };

const Ticks = [4]u64; // user, system, idle, nice

/// An SMC key in the sensors panel (enumerated on the first request).
const SmcKey = struct {
    key: u32,
    info: [2]u32,
    group: []const u8,
    what: []const u8,
    value: ?f64 = null,
    rail: bool, // P/V/I (8 per refresh) or a temperature (40 per refresh)
};
const max_fans = 4;

/// A reading worth listing: absent temperature sensors read 0 or a few
/// degrees, rails at 0 are off or unused, and round values of 100 W or more,
/// huge voltages or currents are limits or flags, not measurements.
fn smcPlausible(kind: u8, v: f64) bool {
    return switch (kind) {
        'T' => v > 10 and v < 150,
        'P' => v != 0 and @abs(v) < 400 and !(@abs(v) >= 100 and v == @round(v)),
        'V' => v != 0 and @abs(v) <= 60,
        else => v != 0 and @abs(v) <= 40,
    };
}

pub var prof_ns: [10]u64 = @splat(0);
pub const prof_names = [_][]const u8{ "scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs" };
fn cpuNs() u64 {
    var ts: sys.c.timespec = undefined;
    _ = sys.c.clock_gettime(sys.c.CLOCK.THREAD_CPUTIME_ID, &ts);
    return @as(u64, @intCast(ts.sec)) * std.time.ns_per_s + @as(u64, @intCast(ts.nsec));
}
fn mark(slot: usize, t: *u64) void {
    const n = cpuNs();
    prof_ns[slot] += n - t.*;
    t.* = n;
}

pub const Mac = struct {
    gpa: Allocator,
    reg: *Registry,
    shared: Shared = .{},
    host: d.mach_port_t,
    page: u64 = 16384,
    ncores: usize = 0,
    n_e: usize = 0,
    cpu_name: Name = .{},
    fs: fsmod.Fs = .{},
    smc: ?d.Smc = null,
    smc_sys: ?[2]u32 = null, // PSTR key info
    smc_disp_key: u32 = 0,
    smc_disp: ?[2]u32 = null, // PDBR / PBwo key info
    agx: d.io_object_t = 0,
    k_perf: d.CFStringRef = undefined,
    k_gin: d.CFStringRef = undefined,
    k_galloc: d.CFStringRef = undefined,
    prev: [max_cores]Ticks = undefined,
    have_prev: bool = false,
    prev_vm: ?d.VmStats64 = null,
    prev_ns: u64 = 0,
    mem_total: u64 = 0,
    nets: [max_nets]Net = @splat(.{}),
    nnets: usize = 0,
    disks: [max_disks]Disk = @splat(.{}),
    ndisks: usize = 0,
    rtbuf: []u8,
    last_scan: u64 = 0,
    sys_from_smc: bool = false,
    last_slow: u64 = 0,
    last_procs: u64 = 0,
    pids: std.ArrayList(c_int) = .empty,
    // fans (SMC F<n>Ac) and battery power, every 10 s
    fan_info: [max_fans][2]u32 = undefined,
    fan_ids: [max_fans]u32 = undefined,
    fan_max: [max_fans]?f64 = @splat(null),
    fan_min: [max_fans]?f64 = @splat(null),
    fan_last: [max_fans]?f64 = @splat(null),
    nfans: usize = 0,
    batt_w_id: ?u32 = null,
    batt_w_last: ?f64 = null,
    // sensors panel: every SMC temperature, power, voltage and current key
    smc_list: std.ArrayList(SmcKey) = .empty,
    smc_enumerated: bool = false,
    smc_temps_ns: u64 = 0,
    smc_tcur: usize = 0,
    smc_rcur: usize = 0,
    bk: BattKeys = undefined,    // IOReport
    ior: ?d.IOReport = null,
    ior_sub: ?*anyopaque = null,
    ior_chans: ?d.CFMutableDictionaryRef = null,
    ior_subbed: ?d.CFMutableDictionaryRef = null,
    ior_prev: ?d.CFDictionaryRef = null,
    ior_prev_ns: u64 = 0,
    power_last: [5]?f64 = @splat(null), // cpu gpu ane dram W, gpu util %
    power_ids: [5]u32 = undefined,
    // temperatures
    hid: ?d.Hid = null,
    /// SystemConfiguration, loaded on the first interface scan and kept
    sc: ?d.SC = null,
    sc_tried: bool = false,
    hid_client: ?*anyopaque = null,
    hid_services: ?d.CFArrayRef = null,
    temps: [max_temps]Temp = undefined,
    ntemps: usize = 0,
    temp_last: [4]?f64 = @splat(null),
    // battery
    batt: d.io_object_t = 0,
    thermal_token: ?c_int = null,
    k: Keys,
    id: Ids = undefined,
    core_ids: [max_cores]u32 = undefined,

    const Keys = struct {
        stats: d.CFStringRef,
        bytes_r: d.CFStringRef,
        bytes_w: d.CFStringRef,
        time_r: d.CFStringRef,
        time_w: d.CFStringRef,
        bsd: d.CFStringRef,
        telemetry: d.CFStringRef,
        sys_load: d.CFStringRef,
        cur_cap: d.CFStringRef,
        max_cap: d.CFStringRef,
        ext: d.CFStringRef,
        channels: d.CFStringRef,
        product: d.CFStringRef,
        proto_chars: d.CFStringRef,
        phys_ic: d.CFStringRef,
    };

    const BattKeys = struct {
        voltage: d.CFStringRef,
        amperage: d.CFStringRef,
        cycles: d.CFStringRef,
        design_cycles: d.CFStringRef,
        to_empty: d.CFStringRef,
        to_full: d.CFStringRef,
        charging: d.CFStringRef,
        full: d.CFStringRef,
        data: d.CFStringRef,
        design_cap: d.CFStringRef,
        raw_max: d.CFStringRef,
        nominal: d.CFStringRef,
        adapter: d.CFStringRef,
        watts: d.CFStringRef,
        temp: d.CFStringRef,
    };

    const Ids = struct {
        cpu: u32,
        usr: u32,
        sys: u32,
        nice: u32,
        cpu_e: u32,
        cpu_p: u32,
        load1: u32,
        load5: u32,
        load15: u32,
        mtotal: u32,
        mavail: u32,
        mused: u32,
        mcache: u32,
        mapp: u32,
        mwired: u32,
        mcomp: u32,
        mfree: u32,
        swtotal: u32,
        swused: u32,
        swin: u32,
        swout: u32,
        majflt: u32,
        procs: u32,
        ag: [3]u32,
        p_cpu: u32,
        p_gpu: u32,
        p_ane: u32,
        p_dram: u32,
        p_sys: u32,
        p_disp: u32,
        gmem: u32,
        gmemt: u32,
        gpu_u: u32,
        t: [4]u32,
        batt: u32,
        ac: u32,
        thermal: u32,
    };

    pub fn init(gpa: Allocator, reg: *Registry) !Mac {
        var m = Mac{
            .gpa = gpa,
            .reg = reg,
            .host = d.mach_host_self(),
            .rtbuf = try gpa.alloc(u8, 64 * 1024),
            .k = .{
                .stats = d.cfstr("Statistics"),
                .bytes_r = d.cfstr("Bytes (Read)"),
                .bytes_w = d.cfstr("Bytes (Write)"),
                .time_r = d.cfstr("Total Time (Read)"),
                .time_w = d.cfstr("Total Time (Write)"),
                .bsd = d.cfstr("BSD Name"),
                .telemetry = d.cfstr("PowerTelemetryData"),
                .sys_load = d.cfstr("SystemLoad"),
                .cur_cap = d.cfstr("CurrentCapacity"),
                .max_cap = d.cfstr("MaxCapacity"),
                .ext = d.cfstr("ExternalConnected"),
                .channels = d.cfstr("IOReportChannels"),
                .product = d.cfstr("Product"),
                .proto_chars = d.cfstr("Protocol Characteristics"),
                .phys_ic = d.cfstr("Physical Interconnect"),
            },
        };
        m.page = d.sysctlInt(u64, "hw.pagesize") orelse 16384;
        m.mem_total = d.sysctlInt(u64, "hw.memsize") orelse 0;
        m.ncores = @min(d.sysctlInt(u32, "hw.ncpu") orelse 1, max_cores);
        // On Apple Silicon the efficiency cores come first.
        if (d.sysctlInt(u32, "hw.nperflevels") orelse 1 > 1) m.n_e = d.sysctlInt(u32, "hw.perflevel1.logicalcpu") orelse 0;
        var nb: [128]u8 = undefined;
        m.cpu_name.set(d.sysctlStr("machdep.cpu.brand_string", &nb) orelse "Mac");
        m.id = .{
            .cpu = try reg.add("cpu", 10),
            .usr = try reg.add("cpu.usr", 1),
            .sys = try reg.add("cpu.sys", 1),
            .nice = try reg.add("cpu.nice", 1),
            .cpu_e = try reg.add("cpu.e", 1),
            .cpu_p = try reg.add("cpu.p", 1),
            .load1 = try reg.add("load1", 100),
            .load5 = try reg.add("load5", 100),
            .load15 = try reg.add("load15", 100),
            .mtotal = try reg.add("mem.total", 1),
            .mavail = try reg.add("mem.avail", 1),
            .mused = try reg.add("mem.used", 1),
            .mcache = try reg.add("mem.cache", 1),
            .mapp = try reg.add("mem.app", 1),
            .mwired = try reg.add("mem.wired", 1),
            .mcomp = try reg.add("mem.comp", 1),
            .mfree = try reg.add("mem.free", 1),
            .swtotal = try reg.add("swap.total", 1),
            .swused = try reg.add("swap.used", 1),
            .swin = try reg.add("swap.in", 1),
            .swout = try reg.add("swap.out", 1),
            .majflt = try reg.add("majflt", 1),
            .procs = try reg.add("procs", 1),
            .ag = .{ try reg.add("ag.claude", 1), try reg.add("ag.codex", 1), try reg.add("ag.node", 1) },
            .p_cpu = try reg.add("p.cpu", 10),
            .p_gpu = try reg.add("p.gpu", 10),
            .p_ane = try reg.add("p.ane", 10),
            .p_dram = try reg.add("p.dram", 10),
            .p_sys = try reg.add("p.sys", 10),
            .p_disp = try reg.add("p.display", 10),
            .gmem = try reg.add("m0.mem", 1),
            .gmemt = try reg.add("m0.memt", 1),
            .gpu_u = try reg.add("m0.u", 1),
            .t = .{ try reg.add("t.cpu", 1), try reg.add("m0.t", 1), try reg.add("t.ssd", 1), try reg.add("t.batt", 1) },
            .batt = try reg.add("batt", 1),
            .ac = try reg.add("ac", 1),
            .thermal = try reg.add("thermal", 1),
        };
        for (0..m.ncores) |i| m.core_ids[i] = try reg.addFmt(1, "c.{d}", .{i});
        m.power_ids = .{ m.id.p_cpu, m.id.p_gpu, m.id.p_ane, m.id.p_dram, m.id.gpu_u };
        m.initIOReport();
        m.initTemps();
        m.batt = d.IOServiceGetMatchingService(0, d.IOServiceMatching("AppleSmartBattery"));
        m.initSmc();
        m.bk = .{
            .voltage = d.cfstr("Voltage"),
            .amperage = d.cfstr("Amperage"),
            .cycles = d.cfstr("CycleCount"),
            .design_cycles = d.cfstr("DesignCycleCount9C"),
            .to_empty = d.cfstr("AvgTimeToEmpty"),
            .to_full = d.cfstr("AvgTimeToFull"),
            .charging = d.cfstr("IsCharging"),
            .full = d.cfstr("FullyCharged"),
            .data = d.cfstr("BatteryData"),
            .design_cap = d.cfstr("DesignCapacity"),
            .raw_max = d.cfstr("AppleRawMaxCapacity"),
            .nominal = d.cfstr("NominalChargeCapacity"),
            .adapter = d.cfstr("AdapterDetails"),
            .watts = d.cfstr("Watts"),
            .temp = d.cfstr("Temperature"),
        };
        if (m.batt != 0) m.batt_w_id = try reg.add("batt.w", 10);
        m.initFans();
        m.agx = d.IOServiceGetMatchingService(0, d.IOServiceMatching("AGXAccelerator"));
        m.k_perf = d.cfstr("PerformanceStatistics");
        m.k_gin = d.cfstr("In use system memory");
        m.k_galloc = d.cfstr("Alloc system memory");
        var tok: c_int = 0;
        if (d.notify_register_check("com.apple.system.thermalpressurelevel", &tok) == 0) m.thermal_token = tok;
        try m.scan();
        // init just scanned: the first sample need not scan again
        m.last_scan = sys.monoNs();
        return m;
    }

    pub fn deinit(m: *Mac) void {
        for (m.disks[0..m.ndisks]) |*dk| _ = d.IOObjectRelease(dk.obj);
        if (m.batt != 0) _ = d.IOObjectRelease(m.batt);
        if (m.agx != 0) _ = d.IOObjectRelease(m.agx);
        if (m.smc) |*sm| sm.close();
        if (m.ior_prev) |p| d.CFRelease(p);
        if (m.ior_sub) |p| d.CFRelease(p);
        if (m.ior_chans) |p| d.CFRelease(p);
        if (m.ior_subbed) |p| d.CFRelease(p);
        if (m.hid_services) |s| d.CFRelease(s);
        if (m.hid_client) |p| d.CFRelease(p);
        if (m.thermal_token) |tok| _ = d.notify_cancel(tok);
        inline for (@typeInfo(Keys).@"struct".field_names) |f| d.CFRelease(@field(m.k, f));
        for ([_]d.CFStringRef{ m.k_perf, m.k_gin, m.k_galloc }) |k| d.CFRelease(k);
        inline for (@typeInfo(BattKeys).@"struct".field_names) |f| d.CFRelease(@field(m.bk, f));
        m.gpa.free(m.rtbuf);
        m.pids.deinit(m.gpa);
        m.smc_list.deinit(m.gpa);
        // mach_host_self() returned a send right
        _ = d.mach_port_deallocate(d.mach_task_self(), m.host);
    }

    // ------------------------------------------------------------ setup

    fn initIOReport(m: *Mac) void {
        const r = d.IOReport.load() orelse return;
        const groups = [_][2]?[*:0]const u8{ .{ "Energy Model", null }, .{ "GPU Stats", "GPU Performance States" } };
        var chans: ?d.CFMutableDictionaryRef = null;
        for (groups) |g| {
            const g0 = d.cfstr(g[0].?);
            defer d.CFRelease(g0);
            const g1: ?d.CFStringRef = if (g[1]) |s| d.cfstr(s) else null;
            defer if (g1) |x| d.CFRelease(x);
            const ch = r.copyChannelsInGroup(g0, g1, 0, 0, 0) orelse continue;
            defer d.CFRelease(ch);
            if (chans == null) chans = d.CFDictionaryCreateMutableCopy(null, d.CFDictionaryGetCount(ch), ch) else r.mergeChannels(chans.?, ch, null);
        }
        const all = chans orelse return;
        defer d.CFRelease(all);
        // Subscribe only to the channels we read: sampling cost scales with
        // the channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
        const ch = d.CFDictionaryCreateMutableCopy(null, 0, all) orelse return;
        var ok = false;
        defer if (!ok) d.CFRelease(ch);
        if (d.CFDictionaryGetValue(all, m.k.channels)) |arr| {
            const keep = d.CFArrayCreateMutable(null, 0, &d.kCFTypeArrayCallBacks) orelse return;
            defer d.CFRelease(keep);
            const n: usize = @intCast(d.CFArrayGetCount(arr));
            for (0..n) |i| {
                const it = d.CFArrayGetValueAtIndex(arr, @intCast(i)) orelse continue;
                var nb: [64]u8 = undefined;
                const name = d.cfToStr(r.channelGetChannelName(it), &nb);
                if (wantChannel(name)) d.CFArrayAppendValue(keep, it);
            }
            d.CFDictionarySetValue(ch, m.k.channels, keep);
        }
        var subbed: ?d.CFMutableDictionaryRef = null;
        const sub = r.createSubscription(null, ch, &subbed, 0, null) orelse {
            if (subbed) |x| d.CFRelease(x);
            return;
        };
        ok = true;
        m.ior = r;
        m.ior_sub = sub;
        m.ior_chans = ch;
        m.ior_subbed = subbed;
    }

    fn initTemps(m: *Mac) void {
        const h = d.Hid.load() orelse return;
        const cl = h.clientCreate(null) orelse return;
        var ok = false;
        defer if (!ok) d.CFRelease(cl);
        const match = d.CFDictionaryCreateMutable(null, 0, &d.kCFTypeDictionaryKeyCallBacks, &d.kCFTypeDictionaryValueCallBacks) orelse return;
        defer d.CFRelease(match);
        var page: i32 = 0xff00;
        var usage: i32 = 5;
        const np = d.CFNumberCreate(null, d.kCFNumberSInt32Type, &page) orelse return;
        defer d.CFRelease(np);
        const nu = d.CFNumberCreate(null, d.kCFNumberSInt32Type, &usage) orelse return;
        defer d.CFRelease(nu);
        const kp = d.cfstr("PrimaryUsagePage");
        defer d.CFRelease(kp);
        const ku = d.cfstr("PrimaryUsage");
        defer d.CFRelease(ku);
        d.CFDictionarySetValue(match, kp, np);
        d.CFDictionarySetValue(match, ku, nu);
        _ = h.setMatching(cl, match);
        const svcs = h.copyServices(cl) orelse return;
        ok = true;
        m.hid = h;
        m.hid_client = cl;
        m.hid_services = svcs;
        // Keep a handful of sensors per kind: reading each one is an IPC.
        var per: [4]usize = @splat(0);
        const n: usize = @intCast(d.CFArrayGetCount(svcs));
        for (0..n) |i| {
            const s = d.CFArrayGetValueAtIndex(svcs, @intCast(i)) orelse continue;
            const p = h.serviceCopyProperty(s, m.k.product) orelse continue;
            defer d.CFRelease(p);
            var nb: [96]u8 = undefined;
            const name = d.cfToStr(p, &nb);
            const kind: TempKind = classifyTemp(name) orelse continue;
            const cap: usize = switch (kind) {
                .cpu => 6,
                .gpu => 4,
                else => 1,
            };
            if (per[@intFromEnum(kind)] >= cap or m.ntemps == max_temps) continue;
            per[@intFromEnum(kind)] += 1;
            m.temps[m.ntemps] = .{ .svc = s, .kind = kind };
            m.ntemps += 1;
        }
    }

    /// Discover interfaces and disks (startup and every 60 s).
    fn scan(m: *Mac) !void {
        m.scanNets();
        if (m.ndisks == 0) try m.scanDisks();
    }

    fn scanNets(m: *Mac) void {
        // interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
        var wifi: [8]Name = undefined;
        var nwifi: usize = 0;
        var ether: [8]Name = undefined;
        var nether: usize = 0;
        if (!m.sc_tried) {
            m.sc_tried = true;
            m.sc = d.SC.load();
        }
        if (m.sc) |sc| if (sc.copyAll()) |all| {
            defer d.CFRelease(all);
            for (0..@intCast(d.CFArrayGetCount(all))) |i| {
                const ifc = d.CFArrayGetValueAtIndex(all, @intCast(i)) orelse continue;
                var b1: [32]u8 = undefined;
                var b2: [32]u8 = undefined;
                const bsd = d.cfToStr(sc.getBSDName(ifc), &b1);
                const ty = d.cfToStr(sc.getType(ifc), &b2);
                if (bsd.len == 0) continue;
                if (std.mem.eql(u8, ty, "IEEE80211") and nwifi < wifi.len) {
                    wifi[nwifi].set(bsd);
                    nwifi += 1;
                } else if (std.mem.eql(u8, ty, "Ethernet") and nether < ether.len) {
                    ether[nether].set(bsd);
                    nether += 1;
                }
            }
        };
        // Tailscale: utun with an IPv4 address in 100.64.0.0/10
        var ts_name: Name = .{};
        var ifap: ?*d.IfAddrs = null;
        if (d.getifaddrs(&ifap) == 0) {
            defer d.freeifaddrs(ifap);
            var it = ifap;
            while (it) |ifa| : (it = ifa.next) {
                const sa = ifa.addr orelse continue;
                if (sa.family != d.AF_INET) continue;
                const a = sa.data[2..6]; // sin_port, then sin_addr
                const nm = std.mem.sliceTo(ifa.name, 0);
                if (std.mem.startsWith(u8, nm, "utun") and a[0] == 100 and (a[1] & 0xc0) == 64) ts_name.set(nm);
            }
        }
        for (m.nets[0..m.nnets]) |*n| n.seen = false;
        var it = m.rtIter() orelse return;
        while (it.next()) |e| {
            var nb: [32]u8 = undefined;
            const name = std.mem.sliceTo(d.if_indextoname(e.index, &nb) orelse continue, 0);
            const kind: []const u8 = blk: {
                if (ts_name.len > 0 and std.mem.eql(u8, name, ts_name.get())) break :blk "tailscale";
                for (wifi[0..nwifi]) |w| if (std.mem.eql(u8, w.get(), name)) break :blk "wifi";
                for (ether[0..nether]) |w| if (std.mem.eql(u8, w.get(), name)) break :blk "ether";
                continue;
            };
            // only interfaces that are up and have carried traffic
            if (e.flags & 1 == 0 or (e.ibytes == 0 and e.obytes == 0)) continue;
            var found: ?*Net = null;
            for (m.nets[0..m.nnets]) |*n| if (std.mem.eql(u8, n.name.get(), name)) {
                found = n;
            };
            if (found) |n| {
                n.seen = true;
                n.index = e.index;
                continue;
            }
            if (m.nnets == max_nets) continue;
            const n = &m.nets[m.nnets];
            n.* = .{ .index = e.index, .seen = true };
            n.name.set(name);
            n.kind.set(kind);
            n.rx = m.reg.addFmt(1, "n.{s}.rx", .{name}) catch continue;
            n.tx = m.reg.addFmt(1, "n.{s}.tx", .{name}) catch continue;
            n.rxt = m.reg.addFmt(1, "n.{s}.rxtot", .{name}) catch continue;
            n.txt = m.reg.addFmt(1, "n.{s}.txtot", .{name}) catch continue;
            m.nnets += 1;
        }
    }

    fn scanDisks(m: *Mac) !void {
        var iter: d.io_object_t = 0;
        if (d.IOServiceGetMatchingServices(0, d.IOServiceMatching("IOBlockStorageDriver"), &iter) != 0) return;
        defer _ = d.IOObjectRelease(iter);
        while (true) {
            const obj = d.IOIteratorNext(iter);
            if (obj == 0) break;
            var child: d.io_object_t = 0;
            var name: [32]u8 = undefined;
            var nm: []const u8 = "";
            if (d.IORegistryEntryGetChildEntry(obj, "IOService", &child) == 0) {
                if (d.IORegistryEntryCreateCFProperty(child, m.k.bsd, null, 0)) |p| {
                    nm = d.cfToStr(p, &name);
                    d.CFRelease(p);
                }
                _ = d.IOObjectRelease(child);
            }
            // physical disks only: skip disk images ("Virtual Interface") and idle readers
            if (nm.len == 0 or m.ndisks == max_disks or m.isVirtual(obj) or !m.diskHasIo(obj)) {
                _ = d.IOObjectRelease(obj);
                continue;
            }
            const dk = &m.disks[m.ndisks];
            dk.* = .{ .obj = obj };
            dk.name.set(nm);
            dk.r = try m.reg.addFmt(1, "d.{s}.r", .{nm});
            dk.w = try m.reg.addFmt(1, "d.{s}.w", .{nm});
            dk.u = try m.reg.addFmt(1, "d.{s}.u", .{nm});
            m.ndisks += 1;
        }
    }

    /// The interface list, with the buffer grown to what sysctl says it
    /// needs (a fixed 64 KiB lost every network series on hosts with many
    /// interfaces).
    fn rtIter(m: *Mac) ?RtIter {
        const mib = [_]c_int{ 4, 17, 0, 0, 6, 0 };
        var need: usize = 0;
        if (d.sysctl(&mib, mib.len, null, &need, null, 0) == 0 and need > m.rtbuf.len) {
            const nb = m.gpa.alloc(u8, need + need / 4) catch return RtIter.init(m.rtbuf);
            m.gpa.free(m.rtbuf);
            m.rtbuf = nb;
        }
        return RtIter.init(m.rtbuf);
    }

    fn isVirtual(m: *Mac, obj: d.io_object_t) bool {
        // keys made once in init (cfstr creates a string each call: it leaked
        // two per disk on every rescan)
        const pc = d.IORegistryEntrySearchCFProperty(obj, "IOService", m.k.proto_chars, null, 3) orelse return false;
        defer d.CFRelease(pc);
        if (d.CFGetTypeID(pc) != d.CFDictionaryGetTypeID()) return false;
        var b: [64]u8 = undefined;
        const v = d.cfToStr(d.CFDictionaryGetValue(pc, m.k.phys_ic), &b);
        return std.mem.eql(u8, v, "Virtual Interface");
    }

    fn diskHasIo(m: *Mac, obj: d.io_object_t) bool {
        const st = m.diskStats(obj) orelse return false;
        return st[0] +| st[1] > 0;
    }

    fn diskStats(m: *Mac, obj: d.io_object_t) ?[3]u64 {
        const p = d.IORegistryEntryCreateCFProperty(obj, m.k.stats, null, 0) orelse return null;
        defer d.CFRelease(p);
        if (d.CFGetTypeID(p) != d.CFDictionaryGetTypeID()) return null;
        const r: u64 = @intCast(@max(d.dictI64(p, m.k.bytes_r) orelse 0, 0));
        const w: u64 = @intCast(@max(d.dictI64(p, m.k.bytes_w) orelse 0, 0));
        const tr: u64 = @intCast(@max(d.dictI64(p, m.k.time_r) orelse 0, 0));
        const tw: u64 = @intCast(@max(d.dictI64(p, m.k.time_w) orelse 0, 0));
        return .{ r, w, tr +| tw };
    }

    // ------------------------------------------------------------ sampling

    pub fn sample(m: *Mac, s: *Sample) !void {
        const now_ns = sys.monoNs();
        const dt = if (m.prev_ns > 0) @as(f64, @floatFromInt(now_ns - m.prev_ns)) / 1e9 else 0;
        m.prev_ns = now_ns;
        m.shared = .{ .dt_s = dt };
        var pt = cpuNs();
        if (now_ns - m.last_scan > 60 * std.time.ns_per_s) {
            m.last_scan = now_ns;
            m.scan() catch {};
        }
        mark(0, &pt);
        m.sampleCpu(s);
        var la: [3]f64 = undefined;
        if (d.getloadavg(&la, 3) == 3) {
            s.setF(m.id.load1, 100, la[0]);
            s.setF(m.id.load5, 100, la[1]);
            s.setF(m.id.load15, 100, la[2]);
        }
        mark(1, &pt);
        m.sampleMem(s, dt);
        mark(2, &pt);
        m.sampleNet(s, dt);
        mark(3, &pt);
        m.sampleDisk(s, dt);
        m.fs.sample(m.reg, s, now_ns);
        mark(4, &pt);
        // IOReport sampling costs ~4.5 ms of CPU (mostly inside the Energy
        // Model driver), so it runs every 4 s; counters are cumulative, so
        // energy stays exact and the held power is the 4 s average.
        if (m.ior_prev_ns == 0 or now_ns - m.ior_prev_ns >= ior_every_ns) m.samplePower(now_ns);
        for (m.power_last, 0..) |v, i| if (v) |w| s.setF(m.power_ids[i], if (i == 4) 1 else 10, w);
        m.shared.pkg_w = m.power_last[0];
        m.shared.gpu_w[0] = m.power_last[1];
        mark(5, &pt);
        // SMC first: the battery's SystemLoad is the fallback when PSTR
        // is missing or fails to read this sample
        m.sampleSmc(s);
        m.sampleBattery(s);
        m.sampleGpuMem(s);
        mark(6, &pt);
        if (now_ns - m.last_slow >= 10 * std.time.ns_per_s or m.last_slow == 0) {
            m.last_slow = now_ns;
            m.readTemps();
            m.readFans();
            m.batt_w_last = m.batteryWatts();
        }
        for (0..m.nfans) |k| if (m.fan_last[k]) |v| s.setF(m.fan_ids[k], 1, v);
        if (m.batt_w_id) |bid| if (m.batt_w_last) |w| s.setF(bid, 10, w);
        for (m.temp_last, 0..) |t, i| if (t) |v| s.setF(m.id.t[i], 1, v);
        mark(7, &pt);
        if (m.thermal_token) |tok| {
            var st: u64 = 0;
            if (d.notify_get_state(tok, &st) == 0) s.set(m.id.thermal, @intCast(@min(st, 100)));
        }
        mark(8, &pt);
        if (now_ns - m.last_procs >= 30 * std.time.ns_per_s or m.last_procs == 0) {
            m.last_procs = now_ns;
            m.scanProcs(s);
        }
        mark(9, &pt);
    }

    fn sampleCpu(m: *Mac, s: *Sample) void {
        var ncpu: d.natural_t = 0;
        var pinfo: ?[*]c_int = null;
        var cnt: c_uint = 0;
        if (d.host_processor_info(m.host, d.PROCESSOR_CPU_LOAD_INFO, &ncpu, &pinfo, &cnt) != 0) return;
        const arr = pinfo orelse return;
        defer _ = d.vm_deallocate(d.mach_task_self(), @intFromPtr(arr), cnt * @sizeOf(c_int));
        const n = @min(@as(usize, ncpu), m.ncores);
        var cur: [max_cores]Ticks = undefined;
        for (0..n) |i| {
            for (0..4) |k| cur[i][k] = @as(u32, @bitCast(arr[i * 4 + k]));
        }
        if (m.have_prev) {
            var tot: [4]u64 = @splat(0);
            var grp: [2][2]f64 = @splat(@splat(0)); // [e/p][busy,total]
            for (0..n) |i| {
                var dl: [4]u64 = undefined;
                var all: u64 = 0;
                for (0..4) |k| {
                    dl[k] = cur[i][k] -% m.prev[i][k];
                    // u32 counters wrap
                    dl[k] &= 0xffff_ffff;
                    tot[k] += dl[k];
                    all += dl[k];
                }
                if (all == 0) continue;
                const busy = all - dl[2];
                const pct = 100 * @as(f64, @floatFromInt(busy)) / @as(f64, @floatFromInt(all));
                s.setF(m.core_ids[i], 1, pct);
                const g: usize = if (i < m.n_e) 0 else 1;
                grp[g][0] += @floatFromInt(busy);
                grp[g][1] += @floatFromInt(all);
            }
            const all = tot[0] + tot[1] + tot[2] + tot[3];
            if (all > 0) {
                const f = 100 / @as(f64, @floatFromInt(all));
                s.setF(m.id.cpu, 10, @as(f64, @floatFromInt(all - tot[2])) * f);
                s.setF(m.id.usr, 1, @as(f64, @floatFromInt(tot[0])) * f);
                s.setF(m.id.sys, 1, @as(f64, @floatFromInt(tot[1])) * f);
                s.setF(m.id.nice, 1, @as(f64, @floatFromInt(tot[3])) * f);
                // ticks are 1/100 s
                m.shared.busy_us = @as(f64, @floatFromInt(all - tot[2])) * 10000;
            }
            if (m.n_e > 0 and grp[0][1] > 0) s.setF(m.id.cpu_e, 1, 100 * grp[0][0] / grp[0][1]);
            if (m.n_e > 0 and grp[1][1] > 0) s.setF(m.id.cpu_p, 1, 100 * grp[1][0] / grp[1][1]);
        }
        @memcpy(m.prev[0..n], cur[0..n]);
        m.have_prev = true;
    }

    fn sampleMem(m: *Mac, s: *Sample, dt: f64) void {
        var vm: d.VmStats64 = undefined;
        var cnt: c_uint = @sizeOf(d.VmStats64) / @sizeOf(c_int);
        if (d.host_statistics64(m.host, d.HOST_VM_INFO64, &vm, &cnt) == 0) {
            const pg = m.page;
            const app = (@as(u64, vm.internal_page_count) -| vm.purgeable_count) * pg;
            const wired = @as(u64, vm.wire_count) * pg;
            const compressed = @as(u64, vm.compressor_page_count) * pg;
            const used = app + wired + compressed;
            const cache = (@as(u64, vm.external_page_count) + vm.purgeable_count) * pg;
            s.set(m.id.mtotal, @intCast(m.mem_total >> 20));
            s.set(m.id.mused, @intCast(used >> 20));
            s.set(m.id.mavail, @intCast((m.mem_total -| used) >> 20));
            s.set(m.id.mcache, @intCast(cache >> 20));
            s.set(m.id.mapp, @intCast(app >> 20));
            s.set(m.id.mwired, @intCast(wired >> 20));
            s.set(m.id.mcomp, @intCast(compressed >> 20));
            s.set(m.id.mfree, @intCast((@as(u64, vm.free_count) + vm.speculative_count) * pg >> 20));
            if (m.prev_vm) |p| if (dt > 0) {
                s.setF(m.id.swin, 1, parse.sig(@as(f64, @floatFromInt(vm.swapins -| p.swapins)) / dt, 2));
                s.setF(m.id.swout, 1, parse.sig(@as(f64, @floatFromInt(vm.swapouts -| p.swapouts)) / dt, 2));
                s.setF(m.id.majflt, 1, parse.sig(@as(f64, @floatFromInt(vm.pageins -| p.pageins)) / dt, 2));
            };
            m.prev_vm = vm;
        }
        var xs: d.XswUsage = undefined;
        var len: usize = @sizeOf(d.XswUsage);
        if (d.sysctlbyname("vm.swapusage", &xs, &len, null, 0) == 0) {
            s.set(m.id.swtotal, @intCast(xs.total >> 20));
            s.set(m.id.swused, @intCast(xs.used >> 20));
        }
    }

    fn sampleNet(m: *Mac, s: *Sample, dt: f64) void {
        if (m.nnets == 0) return;
        var it = m.rtIter() orelse return;
        while (it.next()) |e| {
            for (m.nets[0..m.nnets]) |*n| {
                if (n.index != e.index or !n.seen) continue;
                if (n.prev) |p| if (dt > 0 and e.ibytes >= p[0] and e.obytes >= p[1]) {
                    s.setF(n.rx, 1, parse.sig(@as(f64, @floatFromInt(e.ibytes - p[0])) / 1024 / dt, 2));
                    s.setF(n.tx, 1, parse.sig(@as(f64, @floatFromInt(e.obytes - p[1])) / 1024 / dt, 2));
                };
                n.prev = .{ e.ibytes, e.obytes };
                s.set(n.rxt, @intCast(e.ibytes >> 20));
                s.set(n.txt, @intCast(e.obytes >> 20));
            }
        }
    }

    fn sampleDisk(m: *Mac, s: *Sample, dt: f64) void {
        for (m.disks[0..m.ndisks]) |*dk| {
            const cur = m.diskStats(dk.obj) orelse continue;
            if (dk.prev) |p| if (dt > 0) {
                s.setF(dk.r, 1, parse.sig(@as(f64, @floatFromInt(cur[0] -| p[0])) / 1024 / dt, 2));
                s.setF(dk.w, 1, parse.sig(@as(f64, @floatFromInt(cur[1] -| p[1])) / 1024 / dt, 2));
                s.setF(dk.u, 1, @min(100, @as(f64, @floatFromInt(cur[2] -| p[2])) / 1e7 / dt));
            };
            dk.prev = cur;
        }
    }

    fn samplePower(m: *Mac, now_ns: u64) void {
        const r = m.ior orelse return;
        const cur = r.createSamples(m.ior_sub.?, m.ior_chans.?, null) orelse return;
        const prev = m.ior_prev;
        const prev_ns = m.ior_prev_ns;
        m.ior_prev = cur;
        m.ior_prev_ns = now_ns;
        const p = prev orelse return;
        defer d.CFRelease(p);
        const dt = @as(f64, @floatFromInt(now_ns - prev_ns)) / 1e9;
        if (dt <= 0) return;
        const delta = r.createSamplesDelta(p, cur, null) orelse return;
        defer d.CFRelease(delta);
        const arr = d.CFDictionaryGetValue(delta, m.k.channels) orelse return;
        var cpu_j: f64 = 0;
        var gpu_j: f64 = 0;
        var ane_j: f64 = 0;
        var dram_j: f64 = 0;
        var gpu_busy: f64 = 0;
        var gpu_all: f64 = 0;
        var have_gpu_energy = false;
        var gpu0_j: f64 = 0;
        const n: usize = @intCast(d.CFArrayGetCount(arr));
        for (0..n) |i| {
            const it: d.CFDictionaryRef = d.CFArrayGetValueAtIndex(arr, @intCast(i)) orelse continue;
            var gb: [32]u8 = undefined;
            const grp = d.cfToStr(r.channelGetGroup(it), &gb);
            var nb: [64]u8 = undefined;
            const name = d.cfToStr(r.channelGetChannelName(it), &nb);
            if (std.mem.eql(u8, grp, "Energy Model")) {
                // skip the per-state "DTL" breakdowns quickly
                if (std.mem.indexOf(u8, name, "DTL") != null) continue;
                var ub: [8]u8 = undefined;
                const unit = d.cfToStr(r.channelGetUnitLabel(it), &ub);
                const j = energyJ(@floatFromInt(r.simpleGetIntegerValue(it, 0)), unit);
                if (std.mem.eql(u8, name, "CPU Energy")) {
                    cpu_j += j;
                } else if (std.mem.eql(u8, name, "GPU Energy")) {
                    gpu_j += j;
                    have_gpu_energy = true;
                } else if (std.mem.startsWith(u8, name, "GPU") and !std.mem.startsWith(u8, name, "GPU SRAM")) {
                    gpu0_j += j;
                } else if (std.mem.startsWith(u8, name, "ANE")) {
                    ane_j += j;
                } else if (std.mem.startsWith(u8, name, "DRAM")) {
                    dram_j += j;
                }
            } else if (std.mem.eql(u8, grp, "GPU Stats") and std.mem.eql(u8, name, "GPUPH")) {
                const sc = r.stateGetCount(it);
                var k: i32 = 0;
                while (k < sc) : (k += 1) {
                    const res: f64 = @floatFromInt(r.stateGetResidency(it, k));
                    var sb: [32]u8 = undefined;
                    const st = d.cfToStr(r.stateGetNameForIndex(it, k), &sb);
                    gpu_all += res;
                    if (!std.mem.eql(u8, st, "OFF") and !std.mem.eql(u8, st, "IDLE") and !std.mem.eql(u8, st, "DOWN")) gpu_busy += res;
                }
            }
        }
        if (!have_gpu_energy) gpu_j = gpu0_j;
        m.power_last = .{ cpu_j / dt, gpu_j / dt, ane_j / dt, dram_j / dt, if (gpu_all > 0) 100 * gpu_busy / gpu_all else null };
    }

    /// SMC power keys (as macmon reads them): PSTR = whole-system power,
    /// PDBR (M1-M4) or PBwo (M5) = built-in display backlight. Both are
    /// instantaneous watts, read every sample.
    fn initSmc(m: *Mac) void {
        var sm = d.Smc.open() orelse return;
        m.smc_sys = sm.keyInfo(d.fourcc("PSTR"));
        for ([_]*const [4]u8{ "PDBR", "PBwo" }) |k| {
            if (sm.keyInfo(d.fourcc(k))) |inf| {
                m.smc_disp_key = d.fourcc(k);
                m.smc_disp = inf;
                break;
            }
        }
        // kept open even without power keys: fans and the sensors panel use it
        m.smc = sm;
    }

    fn sampleSmc(m: *Mac, s: *Sample) void {
        m.sys_from_smc = false;
        const sm = &(m.smc orelse return);
        if (m.smc_sys) |inf| if (sm.readFloat(d.fourcc("PSTR"), inf)) |w| {
            if (w > 0) {
                s.setF(m.id.p_sys, 10, w);
                m.sys_from_smc = true;
            }
        };
        if (m.smc_disp) |inf| if (sm.readFloat(m.smc_disp_key, inf)) |w| {
            if (w >= 0) s.setF(m.id.p_disp, 10, w);
        };
    }

    /// Unified memory the GPU has in use / has allocated (bytes -> MiB).
    fn sampleGpuMem(m: *Mac, s: *Sample) void {
        if (m.agx == 0) return;
        const ps = d.IORegistryEntryCreateCFProperty(m.agx, m.k_perf, null, 0) orelse return;
        defer d.CFRelease(ps);
        if (d.CFGetTypeID(ps) != d.CFDictionaryGetTypeID()) return;
        const used = d.dictI64(ps, m.k_gin) orelse return;
        const alloc = d.dictI64(ps, m.k_galloc) orelse return;
        if (used < 0 or alloc <= 0) return;
        s.set(m.id.gmem, used >> 20);
        s.set(m.id.gmemt, alloc >> 20);
    }

    fn sampleBattery(m: *Mac, s: *Sample) void {
        if (m.batt == 0) return;
        if (d.IORegistryEntryCreateCFProperty(m.batt, m.k.telemetry, null, 0)) |t| {
            defer d.CFRelease(t);
            if (d.CFGetTypeID(t) == d.CFDictionaryGetTypeID()) {
                if (!m.sys_from_smc) if (d.dictI64(t, m.k.sys_load)) |mw| if (mw > 0) s.setF(m.id.p_sys, 10, @as(f64, @floatFromInt(mw)) / 1000);
            }
        }
        const cur = m.prop(m.k.cur_cap);
        const max = m.prop(m.k.max_cap);
        if (cur != null and max != null and max.? > 0) s.setF(m.id.batt, 1, 100 * @as(f64, @floatFromInt(cur.?)) / @as(f64, @floatFromInt(max.?)));
        if (m.prop(m.k.ext)) |e| s.set(m.id.ac, e);
    }

    fn prop(m: *Mac, key: d.CFStringRef) ?i64 {
        const p = d.IORegistryEntryCreateCFProperty(m.batt, key, null, 0) orelse return null;
        defer d.CFRelease(p);
        return d.cfToI64(p);
    }

    /// Fans from the SMC: F<n>Ac (actual rpm), F<n>Mn / F<n>Mx (limits).
    fn initFans(m: *Mac) void {
        const sm = &(m.smc orelse return);
        var n: usize = 0;
        if (sm.keyInfo(d.fourcc("FNum"))) |inf| n = sys.clampUsize(sm.readValue(d.fourcc("FNum"), inf) orelse 0, max_fans);
        for (0..@min(n, max_fans)) |i| {
            var kb: [4]u8 = undefined;
            _ = std.fmt.bufPrint(&kb, "F{d}Ac", .{i}) catch continue;
            const key = d.fourcc(&kb);
            const inf = sm.keyInfo(key) orelse continue;
            if (!d.Smc.numericType(inf)) continue;
            const k = m.nfans;
            m.fan_info[k] = inf;
            m.fan_ids[k] = m.reg.addFmt(1, "fan.{d}", .{k}) catch continue;
            for ([_]u8{ 'x', 'n' }, 0..) |ch, j| {
                _ = std.fmt.bufPrint(&kb, "F{d}M{c}", .{ i, ch }) catch continue;
                const lk = d.fourcc(&kb);
                const li = sm.keyInfo(lk) orelse continue;
                const v = sm.readValue(lk, li);
                if (j == 0) m.fan_max[k] = v else m.fan_min[k] = v;
            }
            m.nfans += 1;
        }
    }

    fn readFans(m: *Mac) void {
        const sm = &(m.smc orelse return);
        for (0..m.nfans) |k| {
            var kb: [4]u8 = undefined;
            _ = std.fmt.bufPrint(&kb, "F{d}Ac", .{k}) catch continue;
            const key = d.fourcc(&kb);
            const v = sm.readValue(key, m.fan_info[k]);
            m.fan_last[k] = if (v) |x| (if (x >= 0 and x < 30000) x else null) else null;
        }
    }

    /// Battery power: + charging, - discharging (Voltage mV x Amperage mA).
    fn batteryWatts(m: *Mac) ?f64 {
        if (m.batt == 0) return null;
        const v = m.prop(m.bk.voltage) orelse return null;
        const a = m.prop(m.bk.amperage) orelse return null;
        return @as(f64, @floatFromInt(v)) * @as(f64, @floatFromInt(a)) / 1e6;
    }

    fn battery(m: *Mac, s: *const Sample) ?sensors.Battery {
        if (m.batt == 0) return null;
        var b = sensors.Battery{};
        const cur = m.prop(m.k.cur_cap);
        const max = m.prop(m.k.max_cap);
        if (cur != null and max != null and max.? > 0) b.pct = 100 * @as(f64, @floatFromInt(cur.?)) / @as(f64, @floatFromInt(max.?));
        const f = struct {
            fn x(v: ?i64) ?f64 {
                return if (v) |y| @floatFromInt(y) else null;
            }
        }.x;
        b.cycles = f(m.prop(m.bk.cycles));
        b.design_cycles = f(m.prop(m.bk.design_cycles));
        if (m.prop(m.bk.voltage)) |v| b.volts = @as(f64, @floatFromInt(v)) / 1000;
        if (m.prop(m.bk.amperage)) |a| b.amps = @as(f64, @floatFromInt(a)) / 1000;
        if (b.volts != null and b.amps != null) b.watts = b.volts.? * b.amps.?;
        const ext = (m.prop(m.k.ext) orelse 0) != 0;
        const charging = (m.prop(m.bk.charging) orelse 0) != 0;
        const full = (m.prop(m.bk.full) orelse 0) != 0;
        b.state = if (charging) "charging" else if (full) "full" else if (ext) "on AC, not charging" else "discharging";
        const mins = if (charging) m.prop(m.bk.to_full) else if (!ext) m.prop(m.bk.to_empty) else null;
        if (mins) |t| if (t > 0 and t < 65535) {
            b.minutes = @floatFromInt(t);
        };
        if (d.IORegistryEntryCreateCFProperty(m.batt, m.bk.data, null, 0)) |dd| {
            defer d.CFRelease(dd);
            if (d.CFGetTypeID(dd) == d.CFDictionaryGetTypeID()) {
                const design = d.dictI64(dd, m.bk.design_cap);
                const raw = d.dictI64(dd, m.bk.raw_max) orelse d.dictI64(dd, m.bk.nominal);
                b.design_mah = f(design);
                b.full_mah = f(raw);
                if (design != null and raw != null and design.? > 0) b.health = 100 * @as(f64, @floatFromInt(raw.?)) / @as(f64, @floatFromInt(design.?));
            }
        }
        if (d.IORegistryEntryCreateCFProperty(m.batt, m.bk.adapter, null, 0)) |ad| {
            defer d.CFRelease(ad);
            if (ext and d.CFGetTypeID(ad) == d.CFDictionaryGetTypeID()) b.adapter_w = f(d.dictI64(ad, m.bk.watts));
        }
        // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
        if (m.prop(m.bk.temp)) |t| b.temp = @as(f64, @floatFromInt(t)) / 100 else if (s.get(m.id.t[3]) != series.MISSING) b.temp = @floatFromInt(s.get(m.id.t[3]));
        return b;
    }

    /// Every SMC temperature, power, voltage and current key, once (about
    /// 0.4 s on an M1 Pro: 2000+ keys, one call each).
    fn enumerateSmc(m: *Mac) void {
        m.smc_enumerated = true;
        const sm = &(m.smc orelse return);
        const n = sm.keyCount();
        var i: u32 = 0;
        while (i < n and i < 8192) : (i += 1) {
            const key = sm.keyAt(i) orelse continue;
            var kb: [4]u8 = undefined;
            std.mem.writeInt(u32, &kb, key, .big);
            const grp = sensors.smcGroup(&kb) orelse continue;
            const inf = sm.keyInfo(key) orelse continue;
            if (!d.Smc.numericType(inf)) continue;
            const v = sm.readValue(key, inf) orelse continue;
            const rail = kb[0] != 'T';
            if (!smcPlausible(kb[0], v)) continue;
            m.smc_list.append(m.gpa, .{ .key = key, .info = inf, .group = grp.group, .what = grp.what, .value = v, .rail = rail }) catch return;
        }
        m.smc_temps_ns = sys.monoNs();
    }

    /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`). SMC
    /// reads cost about 90 us each and there are hundreds of keys, so each
    /// refresh (at most every 4 s, however many clients ask) re-reads a
    /// slice of them in turn: 40 temperatures and 8 rails, about 4 ms.
    pub fn sensorList(m: *Mac, out: *codec.Buf, s: *const Sample) !void {
        if (!m.smc_enumerated) m.enumerateSmc();
        const now = sys.monoNs();
        if (now -| m.smc_temps_ns >= 4 * std.time.ns_per_s) {
            m.smc_temps_ns = now;
            if (m.smc) |*sm| {
                const n = m.smc_list.items.len;
                var temps: usize = 0;
                var rails: usize = 0;
                var i: usize = 0;
                // temperatures from one cursor, rails from the other
                while (i < n and temps < 40) : (i += 1) {
                    m.smc_tcur = (m.smc_tcur + 1) % n;
                    const k = &m.smc_list.items[m.smc_tcur];
                    if (k.rail) continue;
                    k.value = sm.readValue(k.key, k.info);
                    temps += 1;
                }
                i = 0;
                while (i < n and rails < 8) : (i += 1) {
                    m.smc_rcur = (m.smc_rcur + 1) % n;
                    const k = &m.smc_list.items[m.smc_rcur];
                    if (!k.rail) continue;
                    k.value = sm.readValue(k.key, k.info);
                    rails += 1;
                }
            }
        }
        for (m.smc_list.items) |k| {
            var kb: [4]u8 = undefined;
            std.mem.writeInt(u32, &kb, k.key, .big);
            var lb: [48]u8 = undefined;
            const label = if (k.what.len > 0) std.fmt.bufPrint(&lb, "{s} {s}", .{ k.what, &kb }) catch &kb else &kb;
            const unit: []const u8 = switch (kb[0]) {
                'T' => "C",
                'P' => "W",
                'V' => "V",
                else => "A",
            };
            const v = if (k.value) |x| (if (smcPlausible(kb[0], x)) x else null) else null;
            try sensors.writeRow(out, k.group, label, unit, v, null);
        }
        for (0..m.nfans) |k| {
            var lb: [16]u8 = undefined;
            try sensors.writeRow(out, "fans", std.fmt.bufPrint(&lb, "Fan {d}", .{k + 1}) catch "Fan", "rpm", m.fan_last[k], m.fan_max[k]);
        }
        if (m.battery(s)) |b| try b.write(out);
    }

    /// A HID temperature worth keeping: NaN fails every comparison, so it
    /// is tested the positive way (it reached @intFromFloat before).
    fn plausibleTemp(v: f64) bool {
        return v > 0 and v <= 150;
    }

    fn readTemps(m: *Mac) void {
        const h = m.hid orelse return;
        var sum: [4]f64 = @splat(0);
        var max: [4]f64 = @splat(-1000);
        var cnt: [4]f64 = @splat(0);
        for (m.temps[0..m.ntemps]) |t| {
            const ev = h.serviceCopyEvent(t.svc, 15, 0, 0) orelse continue;
            defer d.CFRelease(ev);
            const v = h.eventGetFloatValue(ev, 15 << 16);
            if (!plausibleTemp(v)) continue;
            const k = @intFromEnum(t.kind);
            sum[k] += v;
            cnt[k] += 1;
            max[k] = @max(max[k], v);
        }
        for (0..4) |k| {
            // CPU: hottest die sensor (matches what throttling reacts to); others: average
            m.temp_last[k] = if (cnt[k] == 0) null else if (k == 0) max[k] else sum[k] / cnt[k];
        }
    }

    fn scanProcs(m: *Mac, s: *Sample) void {
        // sized from the kernel's count: a fixed 8192-entry buffer cut the
        // list (and the counts) on hosts with more processes
        const pids = d.listAllPids(m.gpa, &m.pids);
        if (pids.len == 0) return;
        const n: i64 = @intCast(pids.len);
        var ag = [3]i64{ 0, 0, 0 };
        for (pids) |pid| {
            var nb: [64]u8 = undefined;
            const k = d.proc_name(pid, &nb, nb.len);
            if (k <= 0) continue;
            if (agentKind(nb[0..@intCast(k)])) |a| ag[a] += 1;
        }
        s.set(m.id.procs, n);
        for (0..3) |k| s.set(m.id.ag[k], ag[k]);
    }

    /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
    pub fn info(m: *Mac, out: *codec.Buf) !void {
        var tmp: [256]u8 = undefined;
        try out.bytes("os=macos\n");
        try m.fs.info(out);
        try out.bytes(try std.fmt.bufPrint(&tmp, "cpu={s}\ncores={d}\n", .{ m.cpu_name.get(), m.ncores }));
        if (m.n_e > 0) try out.bytes(try std.fmt.bufPrint(&tmp, "cores.e={d}\n", .{m.n_e}));
        var bt: [2]i64 = .{ 0, 0 }; // struct timeval
        var bl: usize = @sizeOf(@TypeOf(bt));
        if (d.sysctlbyname("kern.boottime", &bt, &bl, null, 0) == 0 and bt[0] > 0) try out.bytes(try std.fmt.bufPrint(&tmp, "boot={d}\n", .{bt[0]}));
        if (m.ior != null) try out.bytes(try std.fmt.bufPrint(&tmp, "gpu.m0={s} GPU\n", .{m.cpu_name.get()}));
        for (m.nets[0..m.nnets]) |n| {
            try out.bytes(try std.fmt.bufPrint(&tmp, "if.{s}={s}\n", .{ n.name.get(), n.kind.get() }));
            var ab: [32]u8 = undefined;
            if (sys.ipv4Of(n.name.get(), &ab)) |a| try out.bytes(try std.fmt.bufPrint(&tmp, "addr.{s}={s}\n", .{ n.name.get(), a }));
        }
        if (m.ior == null) try out.bytes("note.power=IOReport unavailable\n");
        for (0..m.nfans) |k| {
            try out.bytes(try std.fmt.bufPrint(&tmp, "fan.{d}=Fan {d}\n", .{ k, k + 1 }));
            if (m.fan_max[k]) |x| try out.bytes(try std.fmt.bufPrint(&tmp, "fan.{d}.max={d:.0}\n", .{ k, x }));
        }
        if (m.smc != null or m.batt != 0) try out.bytes("sensors=1\n");
    }
};

fn wantChannel(name: []const u8) bool {
    if (std.mem.indexOf(u8, name, "DTL") != null) return false;
    return std.mem.eql(u8, name, "CPU Energy") or std.mem.eql(u8, name, "GPU Energy") or
        std.mem.eql(u8, name, "GPUPH") or std.mem.startsWith(u8, name, "ANE") or
        std.mem.startsWith(u8, name, "DRAM") or std.mem.eql(u8, name, "GPU0");
}

fn energyJ(v: f64, unit: []const u8) f64 {
    if (std.mem.eql(u8, unit, "mJ")) return v / 1e3;
    if (std.mem.eql(u8, unit, "uJ")) return v / 1e6;
    if (std.mem.eql(u8, unit, "nJ")) return v / 1e9;
    return v / 1e3;
}

/// Sensor product name -> kind, for Apple Silicon generations seen so far:
/// M1/M1 Pro "PMU tdie*" (CPU die) and "PMU TP*g" (GPU); M2+ "pACC/eACC MTR
/// Temp Sensor*" and "GPU MTR Temp Sensor*"; "NAND CH0 temp"; "gas gauge battery".
pub fn classifyTemp(name: []const u8) ?TempKind {
    if (std.mem.startsWith(u8, name, "PMU tdie") or std.mem.indexOf(u8, name, "ACC MTR Temp") != null) return .cpu;
    if (std.mem.startsWith(u8, name, "GPU MTR Temp")) return .gpu;
    if (std.mem.startsWith(u8, name, "PMU TP") and name.len > 6 and name[name.len - 1] == 'g') return .gpu;
    if (std.mem.startsWith(u8, name, "NAND")) return .ssd;
    if (std.mem.eql(u8, name, "gas gauge battery")) return .batt;
    return null;
}

/// Walks sysctl NET_RT_IFLIST2 RTM_IFINFO2 messages (struct if_msghdr2 with
/// struct if_data64 at offset 32: ibytes at +64, obytes at +72).
const RtIter = struct {
    buf: []const u8,
    pos: usize = 0,

    const Entry = struct { index: u32, flags: u32, ibytes: u64, obytes: u64 };

    fn init(buf: []u8) ?RtIter {
        const mib = [_]c_int{ 4, 17, 0, 0, 6, 0 }; // CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0
        var len: usize = buf.len;
        if (d.sysctl(&mib, mib.len, buf.ptr, &len, null, 0) != 0) return null;
        return .{ .buf = buf[0..len] };
    }

    fn next(it: *RtIter) ?Entry {
        while (it.pos + 4 <= it.buf.len) {
            const msg = it.buf[it.pos..];
            const mlen = std.mem.readInt(u16, msg[0..2], .little);
            if (mlen < 4 or mlen > msg.len) return null;
            it.pos += mlen;
            if (msg[3] != 0x12 or mlen < 32 + 80) continue; // RTM_IFINFO2
            return .{
                .flags = std.mem.readInt(u32, msg[8..12], .little),
                .index = std.mem.readInt(u16, msg[12..14], .little),
                .ibytes = std.mem.readInt(u64, msg[32 + 64 ..][0..8], .little),
                .obytes = std.mem.readInt(u64, msg[32 + 72 ..][0..8], .little),
            };
        }
        return null;
    }
};

test "classifyTemp" {
    try std.testing.expectEqual(TempKind.cpu, classifyTemp("PMU tdie3").?);
    try std.testing.expectEqual(TempKind.gpu, classifyTemp("PMU TP2g").?);
    try std.testing.expectEqual(@as(?TempKind, null), classifyTemp("PMU TP2s"));
    try std.testing.expectEqual(TempKind.cpu, classifyTemp("pACC MTR Temp Sensor4").?);
    try std.testing.expectEqual(TempKind.gpu, classifyTemp("GPU MTR Temp Sensor1").?);
    try std.testing.expectEqual(TempKind.batt, classifyTemp("gas gauge battery").?);
}

test "NaN temperatures are not plausible" {
    // regression: NaN passed `v <= 0 or v > 150` and reached @intFromFloat
    try std.testing.expect(!Mac.plausibleTemp(std.math.nan(f64)));
    try std.testing.expect(!Mac.plausibleTemp(std.math.inf(f64)));
    try std.testing.expect(!Mac.plausibleTemp(0));
    try std.testing.expect(Mac.plausibleTemp(45.5));
    // and a NaN that still got through is not stored
    var smp = series.Sample.init(std.testing.allocator);
    defer smp.deinit();
    smp.reset(1, 0);
    smp.setF(0, 1, std.math.nan(f64));
    try std.testing.expectEqual(codec.MISSING, smp.get(0));
}
