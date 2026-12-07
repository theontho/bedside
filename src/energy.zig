//! Whole-machine ("wall") power from the recorded series, shared by the TUI
//! cost line, `summary` and `export`. Rules, in order:
//!   1. p.wall (smart plug)                       -> measured at the wall
//!   2. p.sys  (macOS battery controller)         -> whole machine, DC side
//!   3. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency
//!      parts = p.apu, or p.cpu + p.gpu + p.ane + p.dram (Apple without
//!      battery telemetry), or p.pkg + every gN.pw / aN.pw.
const std = @import("std");

pub const Method = enum { plug, system, estimate };

pub const Wall = struct { w: f64, method: Method };

pub const Params = struct {
    baseline_watts: f64 = 30,
    psu_efficiency: f64 = 0.9,
};

/// `look.get(name) ?f64` gives the real value of a series; `names` lists the
/// series present (to find GPU power series).
pub fn wall(look: anytype, names: []const []const u8, p: Params) ?Wall {
    if (look.get("p.wall")) |w| return .{ .w = w, .method = .plug };
    if (look.get("p.sys")) |w| return .{ .w = w, .method = .system };
    var parts: ?f64 = null;
    if (look.get("p.apu")) |w| {
        parts = w;
    } else if (look.get("p.cpu")) |w| {
        parts = w + (look.get("p.gpu") orelse 0) + (look.get("p.ane") orelse 0) + (look.get("p.dram") orelse 0);
    } else {
        if (look.get("p.pkg")) |w| parts = w;
        for (names) |n| {
            if (!isGpuPower(n)) continue;
            if (look.get(n)) |w| parts = (parts orelse 0) + w;
        }
    }
    const m = parts orelse return null;
    return .{ .w = (m + p.baseline_watts) / @max(p.psu_efficiency, 0.1), .method = .estimate };
}

/// gN.pw (NVIDIA) and aN.pw (discrete AMD).
pub fn isGpuPower(n: []const u8) bool {
    if (n.len < 5 or !(n[0] == 'g' or n[0] == 'a') or !std.ascii.isDigit(n[1])) return false;
    return std.mem.endsWith(u8, n, ".pw");
}

/// The series `wall` may read, for a query.
pub fn inputs(names: []const []const u8, out: *std.ArrayList([]const u8), gpa: std.mem.Allocator) !void {
    const fixed = [_][]const u8{ "p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg" };
    for (names) |n| {
        var want = isGpuPower(n);
        for (fixed) |f| want = want or std.mem.eql(u8, n, f);
        if (want) try out.append(gpa, n);
    }
}

pub fn methodText(m: Method) []const u8 {
    return switch (m) {
        .plug => "measured at the wall (smart plug)",
        .system => "whole machine (battery controller)",
        .estimate => "estimated: (measured parts + baseline) / PSU efficiency",
    };
}

test "wall rules" {
    const L = struct {
        vals: []const struct { []const u8, f64 },
        pub fn get(l: @This(), n: []const u8) ?f64 {
            for (l.vals) |v| if (std.mem.eql(u8, v[0], n)) return v[1];
            return null;
        }
    };
    const names = [_][]const u8{ "p.pkg", "g0.pw", "g0.pl", "cpu" };
    const a = wall(L{ .vals = &.{ .{ "p.pkg", 70 }, .{ "g0.pw", 200 } } }, &names, .{ .baseline_watts = 30, .psu_efficiency = 0.75 }).?;
    try std.testing.expectApproxEqAbs(@as(f64, 400), a.w, 1e-9);
    try std.testing.expectEqual(Method.estimate, a.method);
    const b = wall(L{ .vals = &.{ .{ "p.sys", 20 }, .{ "p.cpu", 5 } } }, &names, .{}).?;
    try std.testing.expectEqual(Method.system, b.method);
    try std.testing.expect(wall(L{ .vals = &.{} }, &names, .{}) == null);
    try std.testing.expect(!isGpuPower("g0.pl") and isGpuPower("a1.pw"));
}
