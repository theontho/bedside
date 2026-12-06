//! Optional smart plug (Shelly / Tasmota) polling (later step).
const std = @import("std");
const config = @import("config.zig");
const series = @import("series.zig");

pub const Plug = struct {
    pub fn init(gpa: std.mem.Allocator, cfg: config.Plug, reg: *series.Registry) !Plug {
        _ = gpa;
        _ = cfg;
        _ = reg;
        return .{};
    }
    pub fn deinit(p: *Plug) void {
        _ = p;
    }
    pub fn sample(p: *Plug, s: *series.Sample) void {
        _ = p;
        _ = s;
    }
};
