//! agent-coord job tracking (step 4).
const std = @import("std");
const config = @import("config.zig");
const collect = @import("collect.zig");
const codec = @import("codec.zig");
const store = @import("store.zig");

pub const Tracker = struct {
    gpa: std.mem.Allocator,
    pub fn init(gpa: std.mem.Allocator, cfg: *config.Config, col: *collect.Collector) !Tracker {
        _ = cfg;
        _ = col;
        return .{ .gpa = gpa };
    }
    pub fn deinit(t: *Tracker) void {
        _ = t;
    }
    pub fn tick(t: *Tracker, now: i64, col: *collect.Collector) !void {
        _ = t;
        _ = now;
        _ = col;
    }
    pub fn writeJson(t: *Tracker, out: *codec.Buf, since: i64) !void {
        _ = t;
        _ = since;
        try out.bytes("[]");
    }
    pub fn series(t: *Tracker, key: []const u8) !store.Result {
        _ = key;
        return store.newResult(t.gpa, &.{}, 0, 1, 1, "job");
    }
};
