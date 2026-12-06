//! TUI jobs view (live agent-coord jobs). Filled in with per-job tracking.
const std = @import("std");
const term = @import("term.zig");
const proto = @import("proto.zig");
const sys = @import("sys.zig");

pub const View = struct {
    gpa: std.mem.Allocator,
    last_req_ns: u64 = 0,
    pub fn init(gpa: std.mem.Allocator) View {
        return .{ .gpa = gpa };
    }
    pub fn deinit(v: *View) void {
        _ = v;
    }
    pub fn onJobs(v: *View, payload: []const u8) void {
        _ = v;
        _ = payload;
    }
    pub fn maybeRequest(v: *View, cn: *proto.Conn) void {
        _ = v;
        _ = cn;
    }
    pub fn draw(v: *View, s: *term.Screen, host: []const u8, connected: bool) void {
        _ = v;
        _ = s.text(0, 0, host, term.Style.bold_, s.w);
        _ = s.text(0, 2, if (connected) "no agent-coord jobs" else "jobs need the daemon", term.Style.dim_, s.w);
    }
};
