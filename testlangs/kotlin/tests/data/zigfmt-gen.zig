const std = @import("std");
pub fn main() !void {
    var prng = std.Random.DefaultPrng.init(42);
    const r = prng.random();
    const fixed = [_]f64{ 0, -0.0, 1, -1, 0.1, 0.5, 1.5, 2.5, 0.05, 0.15, 0.25, 0.35, 123.456, 1e21, 1e22, 1e-7, 5e-324, 1.7976931348623157e308, 9007199254740992.0, 4.35, 2.675, 0.045, 99.95, 999.5, 0.0005, 1234567.891, 3.14159265358979, 100, 1e15, 123456789012345678.0, 0.3, 2.0 / 3.0 };
    var i: usize = 0;
    while (i < 400) : (i += 1) {
        const v: f64 = if (i < fixed.len) fixed[i] else switch (i % 5) {
            0 => r.float(f64) * 1000,
            1 => @as(f64, @floatFromInt(r.intRangeAtMost(i64, -100000, 100000))) / 100.0,
            2 => @as(f64, @bitCast(r.int(u64) & 0x7fefffffffffffff)),
            3 => r.float(f64) * 1e-3,
            else => @as(f64, @floatFromInt(r.intRangeAtMost(i64, -9, 9))) * 0.05 + @as(f64, @floatFromInt(r.intRangeAtMost(i64, 0, 999))),
        };
        std.debug.print("{x}|{d}|{d:.0}|{d:.1}|{d:.2}|{d:.3}\n", .{ @as(u64, @bitCast(v)), v, v, v, v, v });
    }
}
