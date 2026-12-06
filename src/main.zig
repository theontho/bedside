const std = @import("std");

pub fn main(init: std.process.Init.Minimal) !void {
    _ = init;
}

test {
    _ = @import("codec.zig");
    _ = @import("store.zig");
    _ = @import("sys.zig");
    _ = @import("series.zig");
    _ = @import("db.zig");
}
