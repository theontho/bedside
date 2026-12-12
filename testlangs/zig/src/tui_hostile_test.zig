//! The TUI against a hostile or broken daemon: truncated and mutated frames
//! and extreme values must never panic the client (frame handlers and every
//! view's drawing).
const std = @import("std");
const sys = @import("sys.zig");
const tui = @import("tui.zig");
const btop = @import("btop.zig");
const proto = @import("proto.zig");
const codec = @import("codec.zig");
const store = @import("store.zig");
const config = @import("config.zig");
const testing = std.testing;

const Frame = struct { ty: u8, p: []const u8 };

fn dirFrame(b: *codec.Buf, names: []const []const u8) !void {
    try b.int(u32, 1);
    try b.int(u16, @intCast(names.len));
    for (names) |n| {
        try proto.str16(b, n);
        try b.int(u32, 1);
    }
}

fn liveFrame(b: *codec.Buf, t: i64, vals: []const i32) !void {
    try b.int(i64, t);
    try b.int(u16, @intCast(vals.len));
    for (vals) |v| try b.int(i32, v);
}

/// An 'R' payload (without the frame header and type byte).
fn resultFrame(gpa: std.mem.Allocator, b: *codec.Buf, names: []const []const u8, start: i64, nb: u32, step: u32, v: i64) !void {
    var res = try store.newResult(gpa, names, 0, @as(i64, nb) * step, step, "raw");
    defer res.deinit();
    res.start = start;
    for (res.series) |*s| for (s.aggs) |*a| a.addRaw(v);
    var fb = codec.Buf.init(gpa);
    defer fb.deinit();
    try proto.encodeResult(&fb, &res);
    try b.bytes(fb.items()[5..]);
}

/// Deliver frames through the client's own path (Conn buffer -> drainFrames).
fn feed(app: *tui.App, frames: []const Frame) !void {
    var cn = &app.conn.?;
    for (frames) |f| {
        try cn.in.ensureUnusedCapacity(cn.gpa, f.p.len + 5);
        var hdr: [5]u8 = undefined;
        std.mem.writeInt(u32, hdr[0..4], @intCast(f.p.len + 1), .little);
        hdr[4] = f.ty;
        cn.in.appendSliceAssumeCapacity(&hdr);
        cn.in.appendSliceAssumeCapacity(f.p);
    }
    app.drainFrames();
    cn.in.clearRetainingCapacity();
    cn.start = 0;
}

fn drawAll(app: *tui.App, sizes: []const [2]usize) !void {
    const modes = [_]tui.Mode{ .live, .h1, .mo1 };
    for (sizes) |sz| {
        try app.scr.resize(sz[0], sz[1]);
        for ([_]tui.Style_{ .btop, .classic }) |sty| for ([_]bool{ false, true }) |jobs| for (modes) |m| {
            app.style = sty;
            app.show_jobs = jobs;
            app.mode = m;
            app.scr.clear();
            app.draw();
        };
    }
    app.mode = .live;
}

const hostile_names = [_][]const u8{
    "cpu",     "mem.used", "mem.total", "n.rx",     "n.tx",   "n.rxtot", "n.txtot", "d.u",  "d.r",   "d.w",
    "fs.size", "fs.used",  "fs..size",  "g0.thr",   "g0.u",   "g0.pw",   "g0.t",    "c.",   "c.0",   "c.99999999999",
    "",        "n.",       "d.",        "p.sys",    "p.cpu",  "load1",   "swap.total", "swap.used", "t.cpu", "\xc3",
    "cpu.mhz", "n.e\xc3\xa9.rx", "d.\xe2\x82.u", "fs.\xc3.size", "a0.u", "m0.u", "mem.avail",
};

const hostile_info =
    "host=h\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\xc3\xa9\n" ++
    "os=linux\njobs=1\ninterval=1e300\nboot=-1e300\ncores=12\ncores.e=99\ngpu.=x\ngpu.g0=\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\n" ++
    "cpu=\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\n" ++
    "if.=ether\nif.e\xc3\xa9=ether\nfs.size.dev=d\nfs..dev=,,\nnote.rapl=x\n";

const hostile_jobs =
    \\{"live":[{"label":"a","lease":"L","wall":1e300,"res_cores":-5,"spark":[-1,-1e30,1e30,0,5,-0.5],"now":{"cpu":-1e300,"mem":1e300,"vram":-1,"sm":1e300,"w":-1e300}},
    \\ {"label":"b","wall":-1e300,"res_cores":1e-300,"spark":[1e300,-1e300]}],
    \\ "done":[{"label":"c","end":1e300,"wall":1e300},{"label":"d","end":-1e300},{"end":9.3e18},{"end":-9.3e18},{"end":1e999}]}
;

test "TUI survives hostile daemon frames (handpicked extremes)" {
    const gpa = testing.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, false);
    defer btop.freeApp(app);
    app.conn = .{ .fd = sys.invalid_sock, .gpa = gpa };
    defer {
        app.conn.?.in.deinit(gpa);
        app.conn = null;
    }
    var bd = codec.Buf.init(gpa);
    defer bd.deinit();
    try dirFrame(&bd, &hostile_names);
    var vals: [hostile_names.len]i32 = undefined;
    for (&vals, 0..) |*v, i| v.* = switch (i % 4) {
        0 => std.math.maxInt(i32),
        1 => std.math.minInt(i32) + 1,
        2 => -1,
        else => 0,
    };
    var bl = codec.Buf.init(gpa);
    defer bl.deinit();
    try liveFrame(&bl, std.math.maxInt(i64), &vals);
    var bl2 = codec.Buf.init(gpa);
    defer bl2.deinit();
    try liveFrame(&bl2, std.math.minInt(i64), &vals);
    try feed(app, &.{
        .{ .ty = 'I', .p = hostile_info },
        .{ .ty = 'D', .p = bd.items() },
        .{ .ty = 'L', .p = bl.items() },
        .{ .ty = 'J', .p = hostile_jobs },
    });
    const sizes = [_][2]usize{ .{ 200, 55 }, .{ 120, 40 }, .{ 80, 24 }, .{ 40, 12 } };
    try drawAll(app, &sizes);
    try feed(app, &.{.{ .ty = 'L', .p = bl2.items() }});
    // results with extreme starts, steps and values (zoomed views)
    const starts = [_]i64{ std.math.maxInt(i64) - 100, std.math.minInt(i64), -(1 << 61), 1 << 61, 0 };
    for (starts) |st| for ([_]u32{ 1, std.math.maxInt(u32) }) |step| {
        var br = codec.Buf.init(gpa);
        defer br.deinit();
        try resultFrame(gpa, &br, &hostile_names, st, 8, step, std.math.maxInt(i32));
        try feed(app, &.{.{ .ty = 'R', .p = br.items() }});
        try drawAll(app, sizes[1..3]);
    };
    // a truncated directory keeps only the names that arrived whole
    for (1..bd.len()) |cut| {
        try feed(app, &.{.{ .ty = 'D', .p = bd.items()[0..cut] }});
        for (app.dir.names) |n| _ = n.len;
    }
    try drawAll(app, sizes[2..3]);
}

test "TUI survives truncated and mutated frames (fuzz)" {
    const gpa = testing.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, false);
    defer btop.freeApp(app);
    app.conn = .{ .fd = sys.invalid_sock, .gpa = gpa };
    defer {
        app.conn.?.in.deinit(gpa);
        app.conn = null;
    }
    // valid frames from the fake app's own state, plus the hostile ones
    var bd = codec.Buf.init(gpa);
    defer bd.deinit();
    try dirFrame(&bd, app.dir.names);
    var bd2 = codec.Buf.init(gpa);
    defer bd2.deinit();
    try dirFrame(&bd2, &hostile_names);
    const lvals = try gpa.alloc(i32, app.dir.vals.len);
    defer gpa.free(lvals);
    for (lvals, app.dir.vals) |*o, v| o.* = @intCast(v);
    var bl = codec.Buf.init(gpa);
    defer bl.deinit();
    try liveFrame(&bl, 1_800_000_000, lvals);
    var br = codec.Buf.init(gpa);
    defer br.deinit();
    try resultFrame(gpa, &br, app.dir.names[0..12], 1_800_000_000, 16, 60, 50);
    const info = "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen\ncores=12\ncores.e=2\nboot=1700000000\ninterval=1\ngpu.g0=RTX\nif.eno1=ether\n";
    const jobs =
        \\{"live":[{"label":"a","lease":"L","wall":100,"res_cores":4,"spark":[1,2,3],"now":{"cpu":2,"mem":100,"w":50}}],"done":[{"label":"c","end":1800000000,"wall":60}]}
    ;
    const base = [_]Frame{
        .{ .ty = 'D', .p = bd.items() }, .{ .ty = 'D', .p = bd2.items() }, .{ .ty = 'L', .p = bl.items() },
        .{ .ty = 'R', .p = br.items() }, .{ .ty = 'I', .p = info },         .{ .ty = 'I', .p = hostile_info },
        .{ .ty = 'J', .p = jobs },       .{ .ty = 'J', .p = hostile_jobs },
    };
    var prng = std.Random.DefaultPrng.init(0x5eed);
    const rnd = prng.random();
    var scratch: std.ArrayList(u8) = .empty;
    defer scratch.deinit(gpa);
    const sizes = [_][2]usize{ .{ 160, 50 }, .{ 100, 30 }, .{ 60, 20 }, .{ 30, 10 } };
    const modes = [_]tui.Mode{ .live, .h1, .d1 };
    for (0..2500) |it| {
        const f = base[rnd.uintLessThan(usize, base.len)];
        scratch.clearRetainingCapacity();
        try scratch.appendSlice(gpa, f.p);
        switch (rnd.uintLessThan(u8, 4)) {
            0 => scratch.items.len = rnd.uintAtMost(usize, scratch.items.len), // truncate
            1 => for (0..1 + rnd.uintLessThan(usize, 8)) |_| { // flip bytes
                if (scratch.items.len == 0) break;
                scratch.items[rnd.uintLessThan(usize, scratch.items.len)] ^= @as(u8, 1) << rnd.int(u3);
            },
            2 => if (scratch.items.len >= 8) { // an extreme integer somewhere
                const at = rnd.uintLessThan(usize, scratch.items.len - 7);
                const ext = [_]u64{ 0, std.math.maxInt(u64), 1 << 63, (1 << 63) - 1, 0x80000000, 0x7fffffff, 0xffff };
                std.mem.writeInt(u64, scratch.items[at..][0..8], ext[rnd.uintLessThan(usize, ext.len)], .little);
            },
            else => for (0..1 + rnd.uintLessThan(usize, 4)) |_| { // random bytes
                if (scratch.items.len == 0) break;
                scratch.items[rnd.uintLessThan(usize, scratch.items.len)] = rnd.int(u8);
            },
        }
        try feed(app, &.{.{ .ty = f.ty, .p = scratch.items }});
        if (it % 5 == 0) {
            const sz = sizes[rnd.uintLessThan(usize, sizes.len)];
            try app.scr.resize(sz[0], sz[1]);
            app.style = if (rnd.boolean()) .btop else .classic;
            app.show_jobs = rnd.uintLessThan(u8, 4) == 0;
            app.mode = modes[rnd.uintLessThan(usize, modes.len)];
            app.scr.clear();
            app.draw();
        }
    }
    app.mode = .live;
}
