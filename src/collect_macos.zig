//! macOS sampler (placeholder until step 5).
const std = @import("std");
const series = @import("series.zig");
const codec = @import("codec.zig");

pub const Shared = struct {
    dt_s: f64 = 0,
    busy_us: f64 = 0,
    pkg_w: ?f64 = null,
    gpu_w: [8]?f64 = @splat(null),
};

pub const Mac = struct {
    reg: *series.Registry,
    shared: Shared = .{},
    pub fn init(gpa: std.mem.Allocator, reg: *series.Registry) !Mac {
        _ = gpa;
        return .{ .reg = reg };
    }
    pub fn deinit(m: *Mac) void {
        _ = m;
    }
    pub fn sample(m: *Mac, s: *series.Sample) !void {
        _ = m;
        _ = s;
    }
    pub fn info(m: *Mac, out: *codec.Buf) !void {
        _ = m;
        try out.bytes("os=macos\n");
    }
};
