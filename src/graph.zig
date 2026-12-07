//! Braille graphs and gradient meters for the TUI. A braille cell holds 2×4
//! dots, so a graph of w×h cells shows 2w samples at 4h levels. Graphs fill
//! the area under the curve (up) or above it (down, for mirrored graphs) and
//! colour each cell from a green → yellow → red gradient, either by its height
//! in the graph or by the value in its column.
const std = @import("std");
const term = @import("term.zig");
const Screen = term.Screen;
const Style = term.Style;
const Ink = term.Ink;

pub const Dir = enum { up, down };
pub const ColorBy = enum { height, value };

/// A three-stop colour gradient (start → mid → end), as in btop themes.
pub const Grad = struct {
    s: Ink,
    m: Ink,
    e: Ink,

    /// Colour at frac (0..1), quantized to 1/200 steps so neighbouring cells
    /// usually share a style and the diffed output stays small.
    pub fn at(g: Grad, frac_in: f64) Ink {
        const f = @round(std.math.clamp(frac_in, 0, 1) * 200) / 200;
        const a = if (f < 0.5) g.s else g.m;
        const b = if (f < 0.5) g.m else g.e;
        const k = if (f < 0.5) f * 2 else (f - 0.5) * 2;
        return Ink.rgb(mix(a.r8(), b.r8(), k), mix(a.g8(), b.g8(), k), mix(a.b8(), b.b8(), k));
    }
    fn mix(a: u8, b: u8, k: f64) u8 {
        const v = @as(f64, @floatFromInt(a)) + (@as(f64, @floatFromInt(b)) - @as(f64, @floatFromInt(a))) * k;
        return @intFromFloat(@round(std.math.clamp(v, 0, 255)));
    }
};

/// btop's default cpu gradient: green → yellow → red.
pub const default_grad = Grad{ .s = Ink.rgb(0x77, 0xca, 0x9b), .m = Ink.rgb(0xcb, 0xc0, 0x6c), .e = Ink.rgb(0xdc, 0x4c, 0x4c) };

pub fn gradient(frac: f64) Ink {
    return default_grad.at(frac);
}

/// Background of graph areas (opt-in): a dim grey.
pub const bg = Ink.rgb(0x24, 0x26, 0x2b);
/// Unfilled meter cells (btop's default meter_bg).
pub const meter_bg = Ink.rgb(0x40, 0x40, 0x40);

const up_left = [4]u8{ 6, 2, 1, 0 }; // dot bits from the bottom up
const up_right = [4]u8{ 7, 5, 4, 3 };

/// Braille cell with the bottom `l` dots of the left column and `r` of the
/// right one filled (`up`), or the top ones (`down`). l, r in 0..4.
pub fn cell(l: u8, r: u8, dir: Dir) u21 {
    var bits: u8 = 0;
    for (0..@min(l, 4)) |k| bits |= @as(u8, 1) << @intCast(if (dir == .up) up_left[k] else up_left[3 - k]);
    for (0..@min(r, 4)) |k| bits |= @as(u8, 1) << @intCast(if (dir == .up) up_right[k] else up_right[3 - k]);
    return 0x2800 + @as(u21, bits);
}

/// Dots (0 .. 4h) for value v on a scale of `top`; any positive value shows.
pub fn level(v: ?f32, top: f64, h: usize) usize {
    const x = v orelse return 0;
    if (!(top > 0) or !(x > 0)) return 0;
    const dots = @as(f64, @floatFromInt(h * 4));
    const lv: usize = @intFromFloat(@round(std.math.clamp(@as(f64, x) / top, 0, 1) * dots));
    return @max(lv, 1);
}

pub const Opts = struct {
    top: f64 = 100,
    dir: Dir = .up,
    /// height: each row takes the gradient at its height (btop's main
    /// graphs); value: each column takes it at its value (mini graphs).
    color: ColorBy = .height,
    grad: Grad = default_grad,
    /// Fill empty cells with the dim background.
    background: bool = false,
    /// Draw empty columns of a one-row graph as a dim baseline (⣀).
    baseline: ?Ink = null,
};

/// Draw the last 2w samples of `src` (anything with `at(n, i) ?f32`,
/// i = 0 oldest) into the w×h cells at (x, y).
pub fn draw(s: *Screen, x: usize, y: usize, w: usize, h: usize, src: anytype, o: Opts) void {
    if (w == 0 or h == 0) return;
    const n = 2 * w;
    for (0..w) |cx| {
        const vl = src.at(n, 2 * cx);
        const vr = src.at(n, 2 * cx + 1);
        const ll = level(vl, o.top, h);
        const lr = level(vr, o.top, h);
        const vmax: f64 = @max(if (vl) |a| @as(f64, a) else 0, if (vr) |a| @as(f64, a) else 0);
        for (0..h) |r| {
            // dots below (up) or above (down) this row
            const base = if (o.dir == .up) (h - 1 - r) * 4 else r * 4;
            const fl: u8 = @intCast(@min(4, ll -| base));
            const fr: u8 = @intCast(@min(4, lr -| base));
            var st = Style{ .bg = if (o.background) bg else .{} };
            if (fl == 0 and fr == 0) {
                const base_row = if (o.dir == .up) r == h - 1 else r == 0;
                if (o.baseline) |bl| if (base_row) {
                    s.put(x + cx, y + r, cell(1, 1, o.dir), .{ .fg = bl });
                    continue;
                };
                s.put(x + cx, y + r, ' ', st);
                continue;
            }
            const frac = switch (o.color) {
                .height => @as(f64, @floatFromInt(if (o.dir == .up) h - r else r + 1)) / @as(f64, @floatFromInt(h)),
                .value => if (o.top > 0) vmax / o.top else 0,
            };
            st.fg = o.grad.at(frac);
            s.put(x + cx, y + r, cell(fl, fr, o.dir), st);
        }
    }
}

pub const MeterOpts = struct {
    grad: Grad = default_grad,
    empty: Ink = meter_bg,
    /// Colour along the length end → start (battery: full is the good end).
    reverse: bool = false,
};

/// A one-row gradient meter of w cells for pct (0..100): filled cell i takes
/// the gradient colour at (i+1)/w along its length, the rest are `empty`.
pub fn meter(s: *Screen, x: usize, y: usize, w: usize, pct: ?f64, o: MeterOpts) void {
    const v = pct orelse {
        s.repeat(x, y, 0x25A0, w, Style{ .fg = o.empty });
        return;
    };
    const fw: f64 = @floatFromInt(w);
    const n: usize = @intFromFloat(@round(std.math.clamp(v, 0, 100) / 100 * fw));
    for (0..w) |i| {
        const pos = (@as(f64, @floatFromInt(i)) + 1) / fw;
        if (i < n) {
            s.put(x + i, y, 0x25A0, Style{ .fg = o.grad.at(if (o.reverse) 1 - pos + 1 / fw else pos) });
        } else s.put(x + i, y, 0x25A0, Style{ .fg = o.empty });
    }
}

/// Round a positive maximum up to 1, 2 or 5 × 10^k (scales of auto-scaled
/// graphs, so the labels stay readable and the scale changes rarely).
pub fn niceTop(max: f64) f64 {
    if (!(max > 0)) return 1;
    const e = @floor(std.math.log10(max));
    const p = std.math.pow(f64, 10, e);
    for ([_]f64{ 1, 2, 5, 10 }) |m| if (m * p >= max * (1 - 1e-12)) return m * p;
    return 10 * p;
}

/// A slice of samples as a graph source (NaN = missing).
pub const Slice = struct {
    v: []const f32,
    pub fn at(z: Slice, n: usize, i: usize) ?f32 {
        const len = z.v.len;
        if (n > len) {
            if (i < n - len) return null;
            return z.at(len, i - (n - len));
        }
        const x = z.v[len - n + i];
        return if (std.math.isNan(x)) null else x;
    }
};

const t = std.testing;

test "braille cells" {
    try t.expectEqual(@as(u21, 0x2800), cell(0, 0, .up));
    try t.expectEqual(@as(u21, 0x28FF), cell(4, 4, .up));
    try t.expectEqual(@as(u21, 0x28FF), cell(4, 4, .down));
    try t.expectEqual(@as(u21, 0x2840), cell(1, 0, .up)); // ⡀ dot 7
    try t.expectEqual(@as(u21, 0x2880), cell(0, 1, .up)); // ⢀ dot 8
    try t.expectEqual(@as(u21, 0x28C0), cell(1, 1, .up)); // ⣀
    try t.expectEqual(@as(u21, 0x2809), cell(1, 1, .down)); // ⠉ dots 1 and 4
    try t.expectEqual(@as(u21, 0x2847), cell(4, 0, .up)); // ⡇ left column full
    try t.expectEqual(@as(u21, 0x28F4), cell(2, 3, .up)); // ⣴
}

test "levels and scaling" {
    try t.expectEqual(@as(usize, 0), level(null, 100, 2));
    try t.expectEqual(@as(usize, 0), level(0, 100, 2));
    try t.expectEqual(@as(usize, 1), level(0.1, 100, 2)); // any activity shows
    try t.expectEqual(@as(usize, 4), level(50, 100, 2));
    try t.expectEqual(@as(usize, 8), level(250, 100, 2)); // clamped
    try t.expectEqual(@as(f64, 1), niceTop(0));
    try t.expectEqual(@as(f64, 1), niceTop(1));
    try t.expectEqual(@as(f64, 2000), niceTop(1001));
    try t.expectEqual(@as(f64, 5e6), niceTop(3.3e6));
    try t.expectEqual(@as(f64, 0.5), niceTop(0.31));
}

test "gradient endpoints and quantization" {
    const g0 = gradient(0);
    const g1 = gradient(1);
    try t.expect(g0.g8() > g0.r8()); // green
    try t.expect(g1.r8() > g1.g8()); // red
    try t.expect(gradient(0.5).r8() > 0xc0 and gradient(0.5).g8() >= 0xc0); // yellow
    try t.expectEqual(gradient(0.5001), gradient(0.5)); // quantized
    // btop's default cpu gradient at its stops
    try t.expectEqual(Ink.rgb(0x77, 0xca, 0x9b), gradient(0));
    try t.expectEqual(Ink.rgb(0xcb, 0xc0, 0x6c), gradient(0.5));
    try t.expectEqual(gradient(-3), gradient(0));
    try t.expectEqual(gradient(7), gradient(1));
}

test "graph draws inside its box, up and down" {
    var s = Screen{ .gpa = t.allocator };
    defer s.deinit();
    try s.resize(10, 6);
    s.clear();
    const vals = [_]f32{ 0, 25, 50, 100, std.math.nan(f32), 75 };
    draw(&s, 2, 1, 3, 2, Slice{ .v = &vals }, .{});
    draw(&s, 2, 3, 3, 2, Slice{ .v = &vals }, .{ .dir = .down, .color = .value });
    try t.expectEqual(@as(usize, 0), s.clipped);
    // column 0: samples 0 and 25 -> left empty, right 2 dots in the bottom row
    try t.expectEqual(cell(0, 2, .up), s.back[2 * 10 + 2].ch);
    try t.expectEqual(@as(u21, ' '), s.back[1 * 10 + 2].ch);
    // column 1: 50 and 100 -> bottom row full, top row 0 and 4
    try t.expectEqual(cell(4, 4, .up), s.back[2 * 10 + 3].ch);
    try t.expectEqual(cell(0, 4, .up), s.back[1 * 10 + 3].ch);
    // mirrored: the first row holds the top dots
    try t.expectEqual(cell(0, 2, .down), s.back[3 * 10 + 2].ch);
    // nothing outside the box
    try t.expectEqual(@as(u21, ' '), s.back[0].ch);
    try t.expectEqual(@as(u21, ' '), s.back[1 * 10 + 5].ch);
    meter(&s, 0, 5, 10, 40, .{});
    try t.expectEqual(@as(usize, 0), s.clipped);
    try t.expect(s.back[5 * 10 + 3].st.fg.kind == .rgb);
}
