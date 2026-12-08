//! Series registry and naming conventions (units, display, thresholds).
const std = @import("std");
const Allocator = std.mem.Allocator;
pub const MISSING = @import("codec.zig").MISSING;

pub const Series = struct {
    name: []const u8,
    scale: u32,
};

pub const Registry = struct {
    gpa: Allocator,
    list: std.ArrayList(Series) = .empty,
    /// Bumped whenever a series is added (clients resend the directory).
    generation: u32 = 0,

    pub fn init(gpa: Allocator) Registry {
        return .{ .gpa = gpa };
    }
    pub fn deinit(r: *Registry) void {
        for (r.list.items) |s| r.gpa.free(s.name);
        r.list.deinit(r.gpa);
    }
    pub fn count(r: *const Registry) usize {
        return r.list.items.len;
    }
    pub fn find(r: *const Registry, name: []const u8) ?u32 {
        for (r.list.items, 0..) |s, i| if (std.mem.eql(u8, s.name, name)) return @intCast(i);
        return null;
    }
    /// Return the id for `name`, adding it when new.
    pub fn add(r: *Registry, name: []const u8, scale: u32) !u32 {
        if (r.find(name)) |id| return id;
        try r.list.append(r.gpa, .{ .name = try r.gpa.dupe(u8, name), .scale = scale });
        r.generation +%= 1;
        return @intCast(r.list.items.len - 1);
    }
    pub fn addFmt(r: *Registry, scale: u32, comptime f: []const u8, args: anytype) !u32 {
        var buf: [128]u8 = undefined;
        const name = std.fmt.bufPrint(&buf, f, args) catch return error.NameTooLong;
        return r.add(name, scale);
    }
    pub fn get(r: *const Registry, id: u32) Series {
        return r.list.items[id];
    }
};

/// A sample: one value per registry id (MISSING when not measured).
pub const Sample = struct {
    gpa: Allocator,
    t: i64 = 0,
    vals: std.ArrayList(i64) = .empty,

    pub fn init(gpa: Allocator) Sample {
        return .{ .gpa = gpa };
    }
    pub fn reset(s: *Sample, n: usize, t: i64) void {
        s.vals.resize(s.gpa, n) catch {};
        @memset(s.vals.items, MISSING);
        s.t = t;
    }
    pub fn set(s: *Sample, id: u32, v: i64) void {
        while (id >= s.vals.items.len) s.vals.append(s.gpa, MISSING) catch return;
        s.vals.items[id] = v;
    }
    /// Store a real value: stored = round(v * scale).
    pub fn setF(s: *Sample, id: u32, scale: u32, v: f64) void {
        if (!std.math.isFinite(v)) return;
        s.set(id, @intFromFloat(@round(std.math.clamp(v * @as(f64, @floatFromInt(scale)), -2e9, 2e9))));
    }
    pub fn get(s: *const Sample, id: u32) i64 {
        return if (id < s.vals.items.len) s.vals.items[id] else MISSING;
    }
    pub fn deinit(s: *Sample) void {
        s.vals.deinit(s.gpa);
    }
};

pub const Unit = enum { pct, mib, kibps, watts, celsius, count, mhz, load, ratio, mbytes, rpm, none };

/// Infer a display unit from a series name (see docs/FORMAT.md, "Series names").
pub fn unitOf(name: []const u8) Unit {
    const eql = std.mem.eql;
    const sw = std.mem.startsWith;
    const ew = std.mem.endsWith;
    if (sw(u8, name, "p.") or eql(u8, name, "batt.w")) return .watts;
    if (sw(u8, name, "fan.")) return .rpm;
    if (sw(u8, name, "t.") or ew(u8, name, ".temp")) return .celsius;
    if (sw(u8, name, "n.") and (ew(u8, name, ".rxtot") or ew(u8, name, ".txtot"))) return .mib;
    if (eql(u8, name, "cpu.mhz")) return .mhz;
    if (sw(u8, name, "n.") or (sw(u8, name, "d.") and (ew(u8, name, ".r") or ew(u8, name, ".w")))) return .kibps;
    if (sw(u8, name, "d.") and ew(u8, name, ".u")) return .pct;
    if (sw(u8, name, "mem.") or sw(u8, name, "swap.used") or sw(u8, name, "swap.total") or sw(u8, name, "zram.") or eql(u8, name, "arc.size")) return .mib;
    if (sw(u8, name, "g") and (ew(u8, name, ".mem") or ew(u8, name, ".memt"))) return .mib;
    if (sw(u8, name, "g") and (ew(u8, name, ".pw") or ew(u8, name, ".pl"))) return .watts;
    if (sw(u8, name, "g") and ew(u8, name, ".t")) return .celsius;
    if (sw(u8, name, "g") and (ew(u8, name, ".sm") or ew(u8, name, ".mclk"))) return .mhz;
    if (eql(u8, name, "load1") or eql(u8, name, "load5") or eql(u8, name, "load15")) return .load;
    if (sw(u8, name, "cpu") or sw(u8, name, "c.") or sw(u8, name, "psi.") or eql(u8, name, "arc.hit") or ew(u8, name, ".u") or ew(u8, name, ".mu") or eql(u8, name, "batt")) return .pct;
    return .count;
}

pub fn unitSuffix(u: Unit) []const u8 {
    return switch (u) {
        .pct => "%",
        .mib => "MiB",
        .kibps => "KiB/s",
        .watts => "W",
        .celsius => "C",
        .mhz => "MHz",
        .mbytes => "MB",
        .rpm => "rpm",
        else => "",
    };
}

/// Default "% time at or above" thresholds for summary.
pub fn defaultThreshold(name: []const u8) ?f64 {
    if (std.mem.eql(u8, name, "cpu")) return 90;
    if (std.mem.eql(u8, name, "t.cpu")) return 85;
    if (std.mem.startsWith(u8, name, "g") and std.mem.endsWith(u8, name, ".t")) return 80;
    if (std.mem.startsWith(u8, name, "g") and std.mem.endsWith(u8, name, ".u")) return 90;
    if (std.mem.startsWith(u8, name, "psi.mem")) return 10;
    if (std.mem.startsWith(u8, name, "psi.io")) return 20;
    if (std.mem.startsWith(u8, name, "d.") and std.mem.endsWith(u8, name, ".u")) return 90;
    return null;
}

test "registry and units" {
    var r = Registry.init(std.testing.allocator);
    defer r.deinit();
    const a = try r.add("cpu", 10);
    const b = try r.addFmt(1, "c.{d}", .{3});
    try std.testing.expectEqual(a, try r.add("cpu", 10));
    try std.testing.expect(a != b);
    try std.testing.expectEqual(Unit.pct, unitOf("c.3"));
    try std.testing.expectEqual(Unit.watts, unitOf("p.pkg"));
    try std.testing.expectEqual(Unit.watts, unitOf("batt.w"));
    try std.testing.expectEqual(Unit.rpm, unitOf("fan.0"));
    try std.testing.expectEqual(Unit.celsius, unitOf("t.board"));
    try std.testing.expectEqual(Unit.kibps, unitOf("n.eth0.rx"));
    try std.testing.expectEqual(Unit.mib, unitOf("n.eth0.rxtot"));
    try std.testing.expectEqual(Unit.mhz, unitOf("cpu.mhz"));
    try std.testing.expectEqual(Unit.celsius, unitOf("t.c.3"));
    try std.testing.expectEqual(Unit.mib, unitOf("g0.mem"));
    try std.testing.expectEqual(Unit.watts, unitOf("g0.pw"));
}
