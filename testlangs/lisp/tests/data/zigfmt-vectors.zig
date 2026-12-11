const std = @import("std");
pub fn main() !void {
    const big = try std.heap.c_allocator.alloc(u8, 4 << 20);
    var fw = std.Io.Writer.fixed(big);
    const w = &fw;
    var prng = std.Random.DefaultPrng.init(12345);
    const r = prng.random();
    const specials = [_]f64{ 0, -0.0, 1, -1, 0.1, 0.5, 1.5, 2.5, 0.05, 0.15, 0.25, 0.35, 0.45, 9.95, 99.95, 999.5, 1e21, 1e22, 1e-7, 123456789.125, 5e-324, 1.7976931348623157e308, 2.2250738585072014e-308, 0.3, 2.0 / 3.0, 100, 1024, 12.345, 0.0049999, 0.005, 0.0051, 1e15, 1e16, 9007199254740994.0, 9007199254740992.0, 4503599627370497.5, 4.35, 1234.5, 99.5, 0.95, 0.995 };
    for (0..4000) |i| {
        var v: f64 = undefined;
        if (i < specials.len) v = specials[i] else switch (i % 5) {
            0 => v = @bitCast(r.int(u64)),
            1 => v = @as(f64, @floatFromInt(r.intRangeAtMost(i64, -100000, 100000))) / 100.0,
            2 => v = r.float(f64) * std.math.pow(f64, 10, @floatFromInt(r.intRangeAtMost(i32, -12, 20))),
            3 => v = @as(f64, @floatFromInt(r.intRangeAtMost(i64, -1 << 40, 1 << 40))),
            else => v = @as(f64, @floatFromInt(r.intRangeAtMost(i64, 0, 2000))) / 8.0 + 0.0001 * @as(f64, @floatFromInt(r.intRangeAtMost(i64, 0, 3))),
        }
        if (std.math.isNan(v) or std.math.isInf(v)) continue;
        const bits: u64 = @bitCast(v);
        try w.print("d {x} {d}|{d:.0}|{d:.1}|{d:.2}|{d:.3}\n", .{ bits, v, v, v, v, v });
        const f: f32 = @floatCast(v);
        if (!std.math.isInf(f)) {
            const fb: u32 = @bitCast(f);
            try w.print("f {x} {d}|{d:.0}|{d:.1}|{d:.2}|{d:.3}\n", .{ fb, f, f, f, f, f });
        }
    }
    _ = std.c.write(1, big.ptr, w.end);
}
