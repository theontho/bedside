//! `vitals` TUI: a port of the Python vitals layout (one column on a narrow
//! terminal, two on a wide one, graphs that grow with the space) plus history
//! zoom and scrollback from the daemon's rollups, a jobs view, host switching
//! and a power/cost line. Falls back to sampling locally when no daemon runs.
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const term = @import("term.zig");
const proto = @import("proto.zig");
const series = @import("series.zig");
const config = @import("config.zig");
const collect = @import("collect.zig");
const jobsview = @import("jobsview.zig");
const btop = @import("btop.zig");
const fleet = @import("fleet.zig");
const pbox = @import("panels.zig");
const procs_mod = @import("procs.zig");
const c = sys.c;
const Allocator = std.mem.Allocator;
const Screen = term.Screen;
const Style = term.Style;

const HIST = 600;
const blocks = [_]u21{ ' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588 };

// ---------------------------------------------------------------- helpers

pub fn pctColor(p: ?f64) Style {
    const v = p orelse return Style.dim_;
    if (v >= 85) return Style.fgc(.red);
    if (v >= 60) return Style.fgc(.yellow);
    return Style.fgc(.green);
}

/// Compact binary size: 7.1G, 512M, 660B.
pub fn human(buf: []u8, n_in: f64, suffix: []const u8) []const u8 {
    var n = n_in;
    const units = [_][]const u8{ "B", "K", "M", "G", "T" };
    for (units, 0..) |u, i| {
        if (@abs(n) < 1000 or i == units.len - 1) {
            if (i == 0) return std.fmt.bufPrint(buf, "{d:.0}B{s}", .{ n, suffix }) catch "?";
            if (@abs(n) < 100) return std.fmt.bufPrint(buf, "{d:.1}{s}{s}", .{ n, u, suffix }) catch "?";
            return std.fmt.bufPrint(buf, "{d:.0}{s}{s}", .{ n, u, suffix }) catch "?";
        }
        n /= 1024;
    }
    return "?";
}

pub fn wattsStr(buf: []u8, w: f64) []const u8 {
    if (w < 10) return std.fmt.bufPrint(buf, "{d:.1}W", .{w}) catch "?";
    return std.fmt.bufPrint(buf, "{d:.0}W", .{w}) catch "?";
}

pub fn ulen(s: []const u8) usize {
    return std.unicode.utf8CountCodepoints(s) catch s.len;
}

/// The first `n` codepoints of `s` (labels cut to a column width without
/// splitting a UTF-8 sequence; invalid UTF-8 counts bytes).
/// Bytes kept of a status line message: a longer one keeps its first
/// status_max - 3 bytes (cut on a character boundary) and "…" (setStatus).
pub const status_max = 512;

pub fn ucut(s: []const u8, n: usize) []const u8 {
    var k: usize = 0;
    var i: usize = 0;
    while (i < s.len and k < n) : (k += 1) {
        const l = std.unicode.utf8ByteSequenceLength(s[i]) catch 1;
        if (i + l > s.len) break;
        i += l;
    }
    return s[0..i];
}

/// Per-series history for the btop view (cores, memory parts, disk busy):
/// a live ring and zoom buckets for each wanted directory name. The
/// directory only grows, so tracks are only appended (cleared on host switch).
pub const Tracks = struct {
    gpa: Allocator,
    names: std.ArrayList([]const u8) = .empty,
    hist: std.ArrayList(Hist) = .empty,
    z: std.ArrayList([]f32) = .empty,
    z_arena: std.heap.ArenaAllocator,
    map: std.StringHashMapUnmanaged(u32) = .empty,

    pub fn init(gpa: Allocator) Tracks {
        return .{ .gpa = gpa, .z_arena = std.heap.ArenaAllocator.init(gpa) };
    }
    pub fn deinit(t: *Tracks) void {
        t.clear();
        t.names.deinit(t.gpa);
        t.hist.deinit(t.gpa);
        t.z.deinit(t.gpa);
        t.map.deinit(t.gpa);
        t.z_arena.deinit();
    }
    pub fn clear(t: *Tracks) void {
        for (t.names.items) |n| t.gpa.free(n);
        t.names.clearRetainingCapacity();
        t.hist.clearRetainingCapacity();
        t.z.clearRetainingCapacity();
        t.map.clearRetainingCapacity();
        _ = t.z_arena.reset(.retain_capacity);
    }
    pub fn wanted(name: []const u8) bool {
        const sw = std.mem.startsWith;
        const ew = std.mem.endsWith;
        if (sw(u8, name, "c.") and name.len > 2 and std.ascii.isDigit(name[2])) return true;
        if (sw(u8, name, "d.") and ew(u8, name, ".u")) return true;
        // temperatures (btop sparklines): CPU, per core, GPU
        if (sw(u8, name, "t.c.") or std.mem.eql(u8, name, "t.cpu")) return true;
        if (name.len > 2 and (name[0] == 'g' or name[0] == 'm') and std.ascii.isDigit(name[1]) and ew(u8, name, ".t")) return true;
        // GPU memory in use (VRAM/GMEM/SHRD history in the btop GPU box)
        if (name.len > 2 and (name[0] == 'g' or name[0] == 'a' or name[0] == 'm') and std.ascii.isDigit(name[1]) and
            (ew(u8, name, ".mem") or ew(u8, name, ".vram") or ew(u8, name, ".gtt"))) return true;
        const fixed = [_][]const u8{ "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "zram.mem", "swap.used" };
        for (fixed) |f| if (std.mem.eql(u8, f, name)) return true;
        return false;
    }
    /// Add tracks for wanted names new in the directory.
    pub fn sync(t: *Tracks, names: []const []const u8) !void {
        for (names) |name| {
            if (!wanted(name) or t.map.contains(name)) continue;
            const own = try t.gpa.dupe(u8, name);
            errdefer t.gpa.free(own);
            try t.names.append(t.gpa, own);
            try t.hist.append(t.gpa, .{});
            try t.z.append(t.gpa, &.{});
            try t.map.put(t.gpa, own, @intCast(t.names.items.len - 1));
        }
    }
    pub fn push(t: *Tracks, look: anytype) void {
        for (t.names.items, t.hist.items) |n, *h| h.push(look.get(n));
    }
    pub fn find(t: *const Tracks, name: []const u8) ?u32 {
        return t.map.get(name);
    }
};

pub const Hist = struct {
    v: [HIST]f32 = undefined,
    head: usize = 0,
    len: usize = 0,

    pub fn push(h: *Hist, x: ?f64) void {
        h.v[h.head] = if (x) |y| @floatCast(y) else std.math.nan(f32);
        h.head = (h.head + 1) % HIST;
        h.len = @min(h.len + 1, HIST);
    }
    pub fn clear(h: *Hist) void {
        h.len = 0;
        h.head = 0;
    }
    /// i-th of the last n values (0 = oldest); null if missing.
    pub fn at(h: *const Hist, n: usize, i: usize) ?f32 {
        if (n > h.len) {
            const pad = n - h.len;
            if (i < pad) return null;
            return h.at(h.len, i - pad);
        }
        const idx = (h.head + HIST - n + i) % HIST;
        const x = h.v[idx];
        return if (std.math.isNan(x)) null else x;
    }
    pub fn max(h: *const Hist, n: usize) f32 {
        var m: f32 = 0;
        for (0..@min(n, h.len)) |i| if (h.at(@min(n, h.len), i)) |x| {
            m = @max(m, x);
        };
        return m;
    }
};

// ---------------------------------------------------------------- data model

pub const max_gpus = 4;

/// Name -> index for the current series directory.
pub const Dir = struct {
    gpa: Allocator,
    arena: std.heap.ArenaAllocator,
    names: [][]const u8 = &.{},
    scales: []u32 = &.{},
    vals: []i64 = &.{},
    map: std.StringHashMapUnmanaged(u32) = .empty,

    pub fn init(gpa: Allocator) Dir {
        return .{ .gpa = gpa, .arena = std.heap.ArenaAllocator.init(gpa) };
    }
    pub fn deinit(d: *Dir) void {
        d.arena.deinit();
    }
    pub fn reset(d: *Dir, n: usize) !void {
        _ = d.arena.reset(.retain_capacity);
        const a = d.arena.allocator();
        d.names = try a.alloc([]const u8, n);
        d.scales = try a.alloc(u32, n);
        d.vals = try a.alloc(i64, n);
        @memset(d.vals, series.MISSING);
        d.map = .empty;
        try d.map.ensureTotalCapacity(a, @intCast(n));
    }
    /// Keep only the first `n` entries (a directory frame cut short: the
    /// names after it were never set).
    pub fn keep(d: *Dir, n: usize) void {
        d.names = d.names[0..n];
        d.scales = d.scales[0..n];
        d.vals = d.vals[0..n];
    }
    pub fn set(d: *Dir, i: usize, name: []const u8, scale: u32) !void {
        const a = d.arena.allocator();
        d.names[i] = try a.dupe(u8, name);
        d.scales[i] = if (scale == 0) 1 else scale;
        d.map.putAssumeCapacity(d.names[i], @intCast(i));
    }
    pub fn get(d: *const Dir, name: []const u8) ?f64 {
        const i = d.map.get(name) orelse return null;
        const v = d.vals[i];
        if (v == series.MISSING) return null;
        return @as(f64, @floatFromInt(v)) / @as(f64, @floatFromInt(d.scales[i]));
    }
};

/// Info text from the daemon or local collector (key=value lines).
pub const Info = struct {
    buf: [8192]u8 = undefined,
    len: usize = 0,

    pub fn set(i: *Info, text: []const u8) void {
        i.len = @min(text.len, i.buf.len);
        @memcpy(i.buf[0..i.len], text[0..i.len]);
    }
    pub fn get(i: *const Info, key: []const u8) ?[]const u8 {
        var it = std.mem.splitScalar(u8, i.buf[0..i.len], '\n');
        while (it.next()) |line| {
            const eq = std.mem.indexOfScalar(u8, line, '=') orelse continue;
            if (std.mem.eql(u8, line[0..eq], key)) return line[eq + 1 ..];
        }
        return null;
    }
    pub fn num(i: *const Info, key: []const u8) ?f64 {
        // remote text: non-finite values are treated as absent
        const v = std.fmt.parseFloat(f64, i.get(key) orelse return null) catch return null;
        return if (std.math.isFinite(v)) v else null;
    }
    pub fn iter(i: *const Info) std.mem.SplitIterator(u8, .scalar) {
        return std.mem.splitScalar(u8, i.buf[0..i.len], '\n');
    }
};

/// Derived values used by panels and graphs, computed from any name lookup.
pub const Derived = struct {
    cpu: ?f64 = null,
    gpu: [max_gpus]?f64 = @splat(null),
    watts: ?f64 = null,
    ram: ?f64 = null, // % of memory used
    rx: ?f64 = null, // bytes/s, physical interfaces
    tx: ?f64 = null,
};

pub const PowerPart = struct { label: []const u8, w: ?f64, limit: ?f64 = null };
pub const Power = struct {
    total: ?f64 = null,
    label: []const u8 = "",
    parts: [8]PowerPart = undefined,
    n: usize = 0,
    note: []const u8 = "",
    fn add(p: *Power, label: []const u8, w: ?f64, limit: ?f64) void {
        if (p.n < p.parts.len) {
            p.parts[p.n] = .{ .label = label, .w = w, .limit = limit };
            p.n += 1;
        }
    }
};

pub const GpuKind = enum { nvidia, amd, apple };
pub const GpuDesc = struct { prefix: [8]u8 = undefined, plen: usize = 0, kind: GpuKind, name: []const u8 };

// ---------------------------------------------------------------- sources

const Local = struct {
    reg: series.Registry,
    col: collect.Collector,
    sample: series.Sample,
    procs: procs_mod.Scanner,
    /// CPU package power since the last process scan (energy split)
    procs_w: procs_mod.PowerMean = .{},
};

pub const Style_ = enum { classic, btop };
pub const Mode = enum { live, h1, d1, w1, mo1 };
pub const mode_span = [_]i64{ 0, 3600, 86400, 7 * 86400, 30 * 86400 };

/// `--zoom N` as a mode; null when N names none (an unchecked @enumFromInt
/// would panic).
pub fn zoomMode(n: u8) ?Mode {
    return std.enums.fromInt(Mode, n);
}

test "ucut cuts labels on codepoint boundaries" {
    try std.testing.expectEqualStrings("ab", ucut("abc", 2));
    try std.testing.expectEqualStrings("\u{20ac}\u{20ac}", ucut("\u{20ac}\u{20ac}\u{20ac}", 2)); // never mid-sequence
    try std.testing.expectEqualStrings("\u{20ac}", ucut("\u{20ac}", 9));
    try std.testing.expectEqualStrings("a", ucut("a\xe2\x82", 3)); // a sequence cut short is dropped
}

test "zoomMode rejects levels past the last mode" {
    try std.testing.expectEqual(@as(?Mode, .mo1), zoomMode(4));
    try std.testing.expectEqual(@as(?Mode, .live), zoomMode(0));
    try std.testing.expectEqual(@as(?Mode, null), zoomMode(5));
    try std.testing.expectEqual(@as(?Mode, null), zoomMode(255));
}
pub const mode_name = [_][]const u8{ "live", "1h", "1d", "1w", "1mo" };

/// What a cached layout depends on; any change re-plans from scratch.
pub const LayoutKey = struct { w: usize = 0, h: usize = 0, host: usize = 0, np: usize = 0, ng: usize = 0, style: u8 = 0 };

/// Sticky panel layout: graph height `gh` and the column of each panel are
/// chosen once per key (size, host, panel set, style). A panel whose height
/// changes by a line (a power part crossing its threshold, an n/a value) never
/// moves to the other column: when the cached layout no longer fits, `gh`
/// shrinks first, and only if even gh = 0 does not fit are panels reassigned.
pub const Layout = struct {
    valid: bool = false,
    key: LayoutKey = .{},
    gh: usize = 0,
    side: [16]u1 = @splat(0),

    /// `ctx.measure(gh, heights) usize` fills panel heights for a graph height
    /// and returns the panel count. Returns the panel count; heights are left
    /// for the chosen `gh`.
    pub fn plan(l: *Layout, key: LayoutKey, rows: usize, ncol: usize, ctx: anytype, heights: []usize) usize {
        if (l.valid and std.meta.eql(l.key, key)) {
            var gh = l.gh;
            while (true) {
                const np = ctx.measure(gh, heights);
                if (np != key.np) break;
                if (l.body(heights[0..np], ncol) + 2 <= rows) {
                    l.gh = gh;
                    return np;
                }
                if (gh == 0) break;
                gh -= 1;
            }
        }
        var gh: usize = std.math.clamp(rows / 3, 8, 30);
        var np: usize = 0;
        while (true) : (gh -= 1) {
            np = ctx.measure(gh, heights);
            const b = if (ncol == 1) App.sum(heights[0..np]) else App.twoColHeight(heights[0..np]);
            if (b + 2 <= rows or gh == 0) break;
        }
        var hl: usize = 0;
        var hr: usize = 0;
        for (heights[0..np], 0..) |x, i| {
            if (ncol == 1 or hl <= hr) {
                l.side[i] = 0;
                hl += x;
            } else {
                l.side[i] = 1;
                hr += x;
            }
        }
        l.gh = gh;
        l.key = key;
        l.valid = true;
        return np;
    }

    fn body(l: *const Layout, h: []const usize, ncol: usize) usize {
        var t = [2]usize{ 0, 0 };
        for (h, 0..) |x, i| t[if (ncol == 1) 0 else l.side[i]] += x;
        return @max(t[0], t[1]);
    }
};

test "layout stays put when panel heights fluctuate" {
    // Greedy assignment flips between these two height sets (L R L R vs
    // L R R L); the sticky layout must not.
    const Ctx = struct {
        frame: *usize,
        pub fn measure(c_: @This(), gh: usize, out: []usize) usize {
            const a = [_]usize{ 10, 10, 5, 5 };
            const b = [_]usize{ 10, 9, 5, 5 };
            const src = if (c_.frame.* % 2 == 0) a else b;
            for (src, 0..) |x, i| out[i] = x + gh;
            return src.len;
        }
    };
    var frame: usize = 0;
    const ctx = Ctx{ .frame = &frame };
    var l = Layout{};
    var h: [16]usize = undefined;
    const key = LayoutKey{ .w = 160, .h = 50, .np = 4 };
    _ = l.plan(key, 50, 2, ctx, &h);
    const side0 = l.side;
    const gh0 = l.gh;
    // precondition: a fresh plan of frame 1 would assign differently
    frame = 1;
    var fresh = Layout{};
    _ = fresh.plan(key, 50, 2, ctx, &h);
    try std.testing.expect(!std.mem.eql(u1, side0[0..4], fresh.side[0..4]));
    for (0..20) |i| {
        frame = i;
        _ = l.plan(key, 50, 2, ctx, &h);
        try std.testing.expectEqualSlices(u1, side0[0..4], l.side[0..4]);
        try std.testing.expectEqual(gh0, l.gh);
    }
    // too tight for the cached gh: shrink gh, keep the columns
    _ = l.plan(key, 2 + 15 + 2 * gh0 - 2, 2, ctx, &h);
    try std.testing.expectEqualSlices(u1, side0[0..4], l.side[0..4]);
    try std.testing.expect(l.gh < gh0);
    // a new terminal size re-plans
    _ = l.plan(.{ .w = 100, .h = 50, .np = 4 }, 50, 2, ctx, &h);
    try std.testing.expectEqual(@as(usize, 100), l.key.w);
}

// ---------------------------------------------------------------- clicks

/// Scrolling that keys, the wheel, swipes and the "more" counts share.
pub const Nav = enum { up, down, page_up, page_down, home, end };

/// What a click does. Every target is something on screen with a key
/// equivalent: a key, a host (its number key or tab), or scrolling.
pub const Act = union(enum) {
    key: u8,
    host: usize,
    nav: Nav,
    /// the process list: the wheel scrolls it; a click does nothing
    procs,

    fn eql(a: Act, b: Act) bool {
        return std.meta.eql(a, b);
    }
};

pub const Hit = struct { x: usize, y: usize, w: usize, h: usize, act: Act };

/// The clickable areas of the last frame, in screen cells. A page taller
/// than the window is drawn with `dy` rows scrolled away and `clip_h` rows
/// shown: areas are moved and cut to what is on screen.
pub const Hits = struct {
    items: [max]Hit = undefined,
    n: usize = 0,
    dy: usize = 0,
    clip_h: usize = std.math.maxInt(usize),

    const max = 320;

    pub fn clear(h: *Hits) void {
        h.* = .{};
    }

    /// Returns whether any of it is on screen.
    pub fn add(h: *Hits, x: usize, y: usize, w: usize, hh: usize, act: Act) bool {
        if (w == 0 or hh == 0 or h.n == max) return false;
        const top = @max(y, h.dy);
        const bot = @min(y + hh, h.dy +| h.clip_h);
        if (bot <= top) return false;
        h.items[h.n] = .{ .x = x, .y = top - h.dy, .w = w, .h = bot - top, .act = act };
        h.n += 1;
        return true;
    }

    /// The topmost area at (x, y): later areas (tags in a border) are on
    /// top of earlier ones (the box).
    pub fn at(h: *const Hits, x: usize, y: usize) ?Act {
        var i = h.n;
        while (i > 0) {
            i -= 1;
            const t = h.items[i];
            if (x >= t.x and x < t.x + t.w and y >= t.y and y < t.y + t.h) return t.act;
        }
        return null;
    }

    pub fn has(h: *const Hits, act: Act) bool {
        for (h.items[0..h.n]) |t| if (t.act.eql(act)) return true;
        return false;
    }
};

/// A footer hint ("b classic"); with an action it is clickable. `join`:
/// no " · " before it ("+/- zoom" is "+", "/", "-", " zoom").
pub const Hint = struct { t: []const u8, act: ?Act = null, join: bool = false, st: Style = Style.dim_ };

/// Hints joined by " · " on row y. Hints from `pin` on (scroll counts) are
/// kept in view: when the line is too long they are right-aligned and the
/// others are cut before them.
pub fn hintLine(s: *Screen, y: usize, w: usize, segs: []const Hint, pin: usize, hits: ?*Hits) void {
    if (y >= s.h or w == 0) return;
    const sep = " · ";
    var total: usize = 0;
    var pinned: usize = 0;
    var any = false;
    for (segs, 0..) |sg, i| {
        if (sg.t.len == 0) continue;
        const n = ulen(sg.t) + (if (any and !sg.join) @as(usize, 3) else 0);
        total += n;
        if (i >= pin) pinned += ulen(sg.t) + 3;
        any = true;
    }
    const split = total > w and pinned > 0 and pinned < w;
    var x: usize = 0;
    var first = true;
    // out of room: nothing more before the pinned part (no hint after a
    // gap, no "→" without its "←")
    var full = false;
    for (segs, 0..) |sg, i| {
        if (sg.t.len == 0) continue;
        if (split and i >= pin and x < w - pinned + 3) {
            // the pinned part starts at its right-aligned place
            x = w - pinned + 3;
            first = true;
            full = false;
        }
        if (full) continue;
        const lim = if (split and i < pin) w - pinned else w;
        if (!first and !sg.join) {
            // no separator without some of the hint after it
            if (x + 3 >= lim) {
                full = true;
                continue;
            }
            x += s.text(x, y, sep, Style.dim_, lim - x);
        }
        first = false;
        if (x >= lim) {
            full = true;
            continue;
        }
        const n = s.text(x, y, sg.t, sg.st, lim - x);
        if (sg.act) |a| if (hits) |h| if (n == ulen(sg.t)) {
            _ = h.add(x, y, n, 1, a);
        };
        x += n;
        if (n < ulen(sg.t)) full = true;
    }
}

test "hint line: clickable hints, pinned scroll counts" {
    const t = std.testing;
    var s = Screen{ .gpa = t.allocator };
    defer s.deinit();
    try s.resize(30, 1);
    s.clear();
    var hits = Hits{};
    const segs = [_]Hint{ .{ .t = "q quits" }, .{ .t = "b classic", .act = .{ .key = 'b' } }, .{ .t = "p privacy", .act = .{ .key = 'p' } }, .{ .t = "▼ 5 more", .act = .{ .nav = .page_down } } };
    hintLine(&s, 0, 30, &segs, 3, &hits);
    var lb: [128]u8 = undefined;
    var n: usize = 0;
    for (s.back[0..30]) |cl| n += std.unicode.utf8Encode(cl.ch, lb[n..]) catch 0;
    // too long: "p privacy" is cut, "▼ 5 more" stays at the right edge
    try t.expect(std.mem.endsWith(u8, lb[0..n], "▼ 5 more"));
    try t.expect(std.mem.startsWith(u8, lb[0..n], "q quits · b classic   ▼"));
    // the cut hint is not clickable; whole ones are, where they are drawn
    try t.expect(!hits.has(.{ .key = 'p' }));
    try t.expectEqual(@as(?Act, .{ .key = 'b' }), hits.at(10, 0));
    try t.expectEqual(@as(?Act, .{ .nav = .page_down }), hits.at(29, 0));
    try t.expectEqual(@as(?Act, null), hits.at(0, 0)); // q quits: not a click target
    // areas moved and cut to the window of a scrolled page
    var h2 = Hits{ .dy = 10, .clip_h = 5 };
    try t.expect(h2.add(0, 8, 10, 4, .procs)); // rows 8-11: 10 and 11 on screen as 0 and 1
    try t.expect(!h2.add(0, 20, 10, 4, .{ .key = 'c' })); // below the window
    try t.expectEqual(@as(usize, 1), h2.n);
    try t.expectEqual(@as(?Act, .procs), h2.at(3, 1));
    try t.expectEqual(@as(?Act, null), h2.at(3, 2));
}

pub const App = struct {
    gpa: Allocator,
    cfg: *config.Config,
    scr: Screen,
    t: term.Term = .{},
    dir: Dir,
    info: Info = .{},
    local: ?*Local = null,
    conn: ?proto.Conn = null,
    hosts: std.ArrayList(config.Host) = .empty,
    host_i: usize = 0,
    // history rings
    h_cpu: Hist = .{},
    h_gpu: [max_gpus]Hist = @splat(.{}),
    h_watts: Hist = .{},
    h_ram: Hist = .{},
    h_rx: Hist = .{},
    h_tx: Hist = .{},
    // zoom data (bucketed)
    mode: Mode = .live,
    offset: i64 = 0, // seconds back from now (scrollback)
    z: struct {
        n: usize = 0,
        cpu: [2048]f32 = undefined,
        gpu: [max_gpus][2048]f32 = undefined,
        watts: [2048]f32 = undefined,
        ram: [2048]f32 = undefined,
        rx: [2048]f32 = undefined,
        tx: [2048]f32 = undefined,
        kwh: f64 = 0,
        start: i64 = 0,
        end: i64 = 0,
        tier: [8]u8 = undefined,
        tier_len: usize = 0,
    } = .{},
    z_dirty: bool = true,
    z_last_ns: u64 = 0,
    z_width: usize = 0,
    last_t: i64 = 0,
    status_msg: [status_max]u8 = undefined,
    status_len: usize = 0,
    show_jobs: bool = false,
    /// btop memory box: one graph per kind instead of the stacked one
    mem_split: bool = false,
    jobs: jobsview.View,
    interval_s: u32 = 1,
    wake: [2]sys.Sock = .{ sys.invalid_sock, sys.invalid_sock },
    key_sock: sys.Sock = sys.invalid_sock,
    frames: u64 = 0,
    bytes_out: u64 = 0,
    layout: Layout = .{},
    style: Style_ = .btop,
    tracks: Tracks,
    /// btop net graph: one scale for download and upload ("sync").
    net_sync: bool = false,
    /// Single-column (narrow) layout this frame: compact per-core numbers.
    narrow: bool = false,
    /// State of hosts switched away from, restored on return within the TTL.
    cache: [max_cached]?*HostCache = @splat(null),
    /// Host whose state is loaded (null before the first connect).
    loaded: ?usize = null,
    cache_ttl: i64 = 900,
    /// Values for the loaded host have arrived (live frame, prefill, cache
    /// or local sample). Until then panels say loading, never n/a or 0.
    have_data: bool = false,
    /// Shown values come from the host cache, saved at this time (0: fresh).
    /// (key_pend: an escape sequence cut at the end of a read)
    key_pend: [key_pend_max]u8 = undefined,
    key_pend_len: usize = 0,
    /// The status line says "reconnected; waiting for data" until a live
    /// frame arrives.
    await_live: bool = false,
    cached_at: i64 = 0,
    /// A connection attempt is in progress (painted as "connecting to …").
    connecting: bool = false,
    connect_ns: u64 = 0,
    priv_host: [24]u8 = undefined,
    // automatic reconnection: when the daemon connection drops, goes silent
    // or cannot be made, retry with backoff (1 s doubling to 10 s); while the
    // local daemon is down, sample locally and keep retrying
    reconnect_at_ns: u64 = 0,
    backoff_ms: u64 = 0,
    last_frame_ns: u64 = 0,
    /// The terminal is set up (connect progress can be painted).
    tty: bool = false,
    slow_painted: bool = false,
    /// Live frame received while waiting for the prefill result; applied
    /// after the history so it stays in time order.
    pend_live: std.ArrayList(u8) = .empty,
    /// Fleet view (f): every host at once over its own connections.
    fleet: ?*fleet.Fleet = null,
    show_fleet: bool = false,
    /// process and sensors boxes (btop view): answers and key state
    pv: pbox.State = .{},
    /// `o`: the process/sensors boxes off where they are on by default
    /// (wide, narrow, strip) and on where they are off (medium)
    panels_flip: bool = false,
    /// clickable areas of the last frame
    hits: Hits = .{},
    /// host view page taller than the window (narrow btop layouts that
    /// would drop or squeeze boxes): first row shown, the largest first
    /// row (0: the page fits), rows shown
    vscroll: usize = 0,
    vmax: usize = 0,
    vpage: usize = 0,
    /// the tall page is drawn here, then its visible rows are copied
    vscr: Screen,
    /// the process box has rows on screen this frame
    procs_on_screen: bool = false,
    /// a left-button press: a click on release if it did not move, a
    /// drag (touch scrolling) if it did
    press: ?struct { x: usize, y: usize, last_y: usize, moved: bool, acc: isize, target: ?Act } = null,
    /// when a lone ESC at the end of a read was held back
    key_pend_ns: u64 = 0,

    const max_cached = 10;
    const HostCache = struct {
        saved: i64,
        last_t: i64,
        interval_s: u32,
        dir: Dir,
        info: Info,
        tracks: Tracks,
        h_cpu: Hist,
        h_gpu: [max_gpus]Hist,
        h_watts: Hist,
        h_ram: Hist,
        h_rx: Hist,
        h_tx: Hist,
        jobs: std.ArrayList(u8),
    };

    fn freeCached(app: *App, i: usize) void {
        const hc = app.cache[i] orelse return;
        hc.dir.deinit();
        hc.tracks.deinit();
        hc.jobs.deinit(app.gpa);
        app.gpa.destroy(hc);
        app.cache[i] = null;
    }

    /// Move the loaded host's state (directory, values, info, histories)
    /// into the cache, leaving the app empty.
    fn saveHost(app: *App) void {
        const i = app.loaded orelse return;
        app.loaded = null;
        if (i >= max_cached or app.dir.names.len == 0) return;
        app.freeCached(i);
        const hc = app.gpa.create(HostCache) catch return;
        hc.* = .{
            .saved = sys.now(),
            .last_t = app.last_t,
            .interval_s = app.interval_s,
            .dir = app.dir,
            .info = app.info,
            .tracks = app.tracks,
            .h_cpu = app.h_cpu,
            .h_gpu = app.h_gpu,
            .h_watts = app.h_watts,
            .h_ram = app.h_ram,
            .h_rx = app.h_rx,
            .h_tx = app.h_tx,
            .jobs = app.jobs.raw,
        };
        app.jobs.raw = .empty;
        app.dir = Dir.init(app.gpa);
        app.tracks = Tracks.init(app.gpa);
        app.cache[i] = hc;
    }

    /// Restore host `i` from the cache if it is younger than the TTL;
    /// returns when it was saved (the start of the gap to prefill).
    fn restoreHost(app: *App, i: usize) ?i64 {
        if (i >= max_cached) return null;
        const hc = app.cache[i] orelse return null;
        if (sys.now() - hc.saved > app.cache_ttl) {
            app.freeCached(i);
            return null;
        }
        app.dir.deinit();
        app.tracks.deinit();
        app.dir = hc.dir;
        app.tracks = hc.tracks;
        app.info = hc.info;
        app.last_t = hc.last_t;
        app.interval_s = hc.interval_s;
        app.h_cpu = hc.h_cpu;
        app.h_gpu = hc.h_gpu;
        app.h_watts = hc.h_watts;
        app.h_ram = hc.h_ram;
        app.h_rx = hc.h_rx;
        app.h_tx = hc.h_tx;
        const saved = hc.saved;
        if (hc.jobs.items.len > 0) app.jobs.restore(hc.jobs.items, saved);
        hc.jobs.deinit(app.gpa);
        app.gpa.destroy(hc);
        app.cache[i] = null;
        return saved;
    }

    fn setStatus(app: *App, comptime f: []const u8, args: anytype) void {
        // cut, not dropped: "cannot connect to …" must show for a long address
        app.status_len = sys.fmtCut(&app.status_msg, f, args).len;
    }

    // ------------------------------------------------------------ connection

    /// Swap the shown state to host_i: save the old host's, then restore the
    /// new one's from the cache (marked cached) or start empty (loading).
    /// Nothing of the previous host stays on screen. Returns the restored
    /// snapshot's time, if any.
    pub fn switchState(app: *App) ?i64 {
        app.saveHost();
        app.jobs.reset();
        app.pv.reset();
        const since = app.restoreHost(app.host_i);
        app.cached_at = since orelse 0;
        if (since == null) {
            app.h_cpu.clear();
            for (&app.h_gpu) |*h| h.clear();
            app.h_watts.clear();
            app.h_rx.clear();
            app.h_tx.clear();
            app.h_ram.clear();
            app.tracks.clear();
            // a fresh directory comes with the subscription
            app.dir.reset(0) catch {};
            app.info.set("");
            app.last_t = 0;
        }
        app.loaded = app.host_i;
        app.z_dirty = true;
        app.have_data = since != null;
        app.connect_ns = sys.monoNs();
        app.slow_painted = false;
        app.status_len = 0;
        return since;
    }

    fn connectHost(app: *App) void {
        if (app.conn) |*cn| cn.deinit();
        app.conn = null;
        // a retry after a lost or failed connection (the status line says
        // so): keep saying it until data arrives, not a plain "loading…"
        const retry = app.status_len > 0 and app.loaded != null and app.loaded.? == app.host_i;
        const since = app.switchState();
        app.connecting = true;
        app.paintNow();
        defer app.connecting = false;
        const h = app.hosts.items[app.host_i];
        const fd = proto.connect(h.addr) catch {
            const wait = app.scheduleReconnect();
            if (app.host_i == 0) {
                app.startLocal() catch {};
                app.setStatus("no daemon on {s}: sampling locally, retrying in {d}s", .{ if (privacy >= 1) "this host" else h.addr, wait });
            } else {
                if (privacy >= 1) app.setStatus("cannot connect to {s}; retrying in {d}s (r now)", .{ app.hostName(), wait }) else app.setStatus("cannot connect to {s} ({s}); retrying in {d}s (r now)", .{ h.name, h.addr, wait });
                if (!app.have_data) {
                    app.info.set("");
                    app.dir.reset(0) catch {};
                }
            }
            return;
        };
        app.reconnect_at_ns = 0;
        app.backoff_ms = 0;
        app.last_frame_ns = sys.monoNs();
        app.stopLocal();
        app.conn = .{ .fd = fd, .gpa = app.gpa };
        var b = codec.Buf.init(app.gpa);
        defer b.deinit();
        var at = proto.begin(&b, 'i') catch return;
        proto.end(&b, at);
        at = proto.begin(&b, 's') catch return;
        proto.end(&b, at);
        app.conn.?.send(b.items()) catch {};
        app.status_len = 0;
        app.await_live = retry;
        if (retry) app.setStatus("reconnected; waiting for data from {s}…", .{app.hostName()});
        app.pend_live.clearRetainingCapacity();
        app.connecting = false;
        app.paintNow();
        app.prefill(since);
        if (app.pend_live.items.len > 0) {
            app.onLive(app.pend_live.items) catch {};
            app.pend_live.clearRetainingCapacity();
        }
    }

    /// Arm the next reconnection attempt; returns the wait in seconds.
    fn scheduleReconnect(app: *App) u64 {
        app.backoff_ms = if (app.backoff_ms == 0) 1000 else @min(app.backoff_ms * 2, 10_000);
        app.reconnect_at_ns = sys.monoNs() + app.backoff_ms * std.time.ns_per_ms;
        return app.backoff_ms / 1000;
    }

    fn connLost(app: *App, why: []const u8) void {
        if (app.conn) |*cn| cn.deinit();
        app.conn = null;
        const wait = app.scheduleReconnect();
        app.setStatus("daemon connection {s}; reconnecting in {d}s (r now)", .{ why, wait });
    }

    fn startLocal(app: *App) !void {
        if (app.local != null) return;
        const l = try app.gpa.create(Local);
        l.reg = series.Registry.init(app.gpa);
        l.col = try collect.Collector.init(app.gpa, &l.reg);
        l.sample = series.Sample.init(app.gpa);
        l.procs = procs_mod.Scanner.init(app.gpa);
        l.procs_w = .{};
        app.local = l;
        app.interval_s = app.cfg.interval;
        var ib = codec.Buf.init(app.gpa);
        defer ib.deinit();
        var hb: [128]u8 = undefined;
        var tmp: [256]u8 = undefined;
        try ib.bytes(try std.fmt.bufPrint(&tmp, "host={s}\nsource=local\n", .{sys.hostname(&hb)}));
        l.sample.reset(l.reg.count(), sys.now());
        try l.col.sample(&l.sample);
        try l.col.info(&ib);
        var kb: [64]u8 = undefined;
        try ib.bytes(try std.fmt.bufPrint(&tmp, "procs={s}\n", .{l.procs.keysText(&kb)}));
        if (app.cfg.price_per_kwh) |p| try ib.bytes(try std.fmt.bufPrint(&tmp, "price_per_kwh={d}\ncurrency={s}\n", .{ p, app.cfg.currency }));
        try ib.bytes(try std.fmt.bufPrint(&tmp, "baseline_watts={d}\npsu_efficiency={d}\n", .{ app.cfg.baseline_watts, app.cfg.psu_efficiency }));
        app.info.set(ib.items());
    }

    fn stopLocal(app: *App) void {
        const l = app.local orelse return;
        l.col.deinit();
        l.reg.deinit();
        l.sample.deinit();
        l.procs.deinit();
        app.gpa.destroy(l);
        app.local = null;
    }

    fn localSample(app: *App) void {
        const l = app.local orelse return;
        l.sample.reset(l.reg.count(), sys.now());
        l.col.sample(&l.sample) catch return;
        if (app.dir.names.len != l.reg.count()) {
            app.dir.reset(l.reg.count()) catch return;
            for (l.reg.list.items, 0..) |s, i| app.dir.set(i, s.name, s.scale) catch return;
            app.tracks.sync(app.dir.names) catch {};
        }
        for (l.sample.vals.items, 0..) |v, i| if (i < app.dir.vals.len) {
            app.dir.vals[i] = v;
        };
        app.have_data = true;
        app.last_t = l.sample.t;
        app.pushHist();
        app.localPanels();
    }

    /// Standalone mode: the process and sensors boxes from in-process readers.
    fn localPanels(app: *App) void {
        const l = app.local orelse return;
        if (!app.pv.want_procs and !app.pv.want_sensors) return;
        const cpu_w = app.dir.get("p.pkg") orelse app.dir.get("p.apu.cpu");
        if (app.pv.want_procs) l.procs_w.add(cpu_w);
        app.pv.localRefresh(app.gpa, &l.procs, &l.procs_w, &l.col, &l.sample, cpu_w);
    }

    /// Which boxes the btop layout has for this host.
    pub fn boxOpts(app: *App, has_power: bool) btop.Opts {
        return .{ .has_power = has_power, .procs = pbox.supportsProcs(&app.info), .sensors = pbox.supportsSensors(&app.info), .flip = app.panels_flip };
    }

    /// Fill the live rings from the daemon's recent raw history.
    /// Load history for every graphed series (the whole ring, or only the gap
    /// since `since` for a host restored from the cache), then seed values
    /// still missing from the newest bucket so bars show numbers at once.
    fn prefill(app: *App, since: ?i64) void {
        var cn = &(app.conn orelse return);
        // wait for info + directory first
        // Wait for info, then the series directory; frames that arrive in the
        // meantime are handled, not dropped (proto.Conn.await discards them).
        const info = app.awaitFrame('I', 3000) catch return;
        defer app.gpa.free(info);
        app.info.set(info);
        app.interval_s = @intCast(sys.clampUsize(app.info.num("interval") orelse 1, 3600));
        if (app.interval_s == 0) app.interval_s = 1;
        if (app.dir.names.len == 0) {
            const dir = app.awaitFrame('D', 3000) catch return;
            defer app.gpa.free(dir);
            app.onDirectory(dir) catch return;
        }
        var names_buf: [512][]const u8 = undefined;
        const names = app.graphNames(&names_buf);
        const now = sys.now();
        const iv: i64 = app.interval_s;
        var start = now - HIST * iv;
        if (since) |s0| {
            if (now - s0 < iv) return;
            start = @max(start, s0);
        }
        var b = codec.Buf.init(app.gpa);
        defer b.deinit();
        proto.encodeQuery(&b, start, now, @intCast(iv), names) catch return;
        cn.send(b.items()) catch return;
        const payload = app.awaitFrame('R', 5000) catch return;
        defer app.gpa.free(payload);
        var arena = std.heap.ArenaAllocator.init(app.gpa);
        defer arena.deinit();
        const f = proto.decodeResult(arena.allocator(), payload) catch return;
        for (0..f.nb) |i| {
            const look = struct {
                f: *const proto.RFrame,
                i: usize,
                pub fn get(self: @This(), name: []const u8) ?f64 {
                    const s = self.f.find(name) orelse return null;
                    const bk = s.b[self.i];
                    if (bk.n == 0) return null;
                    return @as(f64, @floatFromInt(bk.avg)) / @as(f64, @floatFromInt(s.scale));
                }
            }{ .f = &f, .i = i };
            const d = app.derive(look);
            app.pushDerived(d);
            app.tracks.push(look);
        }
        for (app.dir.names, 0..) |name, di| {
            if (app.dir.vals[di] != series.MISSING) continue;
            const sr = f.find(name) orelse continue;
            var k = f.nb;
            while (k > 0) {
                k -= 1;
                const bk = sr.b[k];
                if (bk.n == 0) continue;
                const v = @as(f64, @floatFromInt(bk.avg)) / @as(f64, @floatFromInt(sr.scale));
                app.dir.vals[di] = sys.satI64(@round(v * @as(f64, @floatFromInt(app.dir.scales[di]))));
                app.have_data = true;
                break;
            }
        }
    }

    /// Wait for one frame of type `want` and return a copy of its payload.
    /// Directory, info and jobs frames received meanwhile are applied; live
    /// samples are skipped so history pushed afterwards stays in time order.
    fn awaitFrame(app: *App, want: u8, timeout_ms: c_int) ![]u8 {
        var cn = &(app.conn orelse return error.Closed);
        while (true) {
            while (try cn.poll()) |fr| {
                if (fr.ty == want) return app.gpa.dupe(u8, fr.payload);
                switch (fr.ty) {
                    'D' => app.onDirectory(fr.payload) catch {},
                    'I' => app.info.set(fr.payload),
                    'J' => app.jobs.onJobs(fr.payload),
                    'L' => {
                        app.pend_live.clearRetainingCapacity();
                        app.pend_live.appendSlice(app.gpa, fr.payload) catch {};
                    },
                    'E' => return error.ServerError,
                    else => {},
                }
            }
            if (!try cn.fill(timeout_ms)) return error.Closed;
        }
    }

    /// Process every buffered frame from the daemon (directory, live, results).
    pub fn drainFrames(app: *App) void {
        var cn = &(app.conn orelse return);
        while (cn.poll() catch null) |fr| {
            switch (fr.ty) {
                'D' => app.onDirectory(fr.payload) catch {},
                'L' => app.onLive(fr.payload) catch {},
                'I' => app.info.set(fr.payload),
                'J' => app.jobs.onJobs(fr.payload),
                'R' => app.onResult(fr.payload),
                'P' => app.pv.onProcs(app.gpa, fr.payload),
                'N' => app.pv.onSensors(app.gpa, fr.payload),
                else => {},
            }
        }
    }

    fn onDirectory(app: *App, p: []const u8) !void {
        var r = codec.Reader.init(p);
        _ = try r.int(u32);
        const n = try r.int(u16);
        // the same directory again (resubscribe, restored host): keep values
        if (n == app.dir.names.len and n > 0) same: {
            var r2 = r;
            for (0..n) |i| {
                const name = proto.readStr16(&r2) catch break :same;
                const scale = r2.int(u32) catch break :same;
                if (!std.mem.eql(u8, name, app.dir.names[i]) or (if (scale == 0) 1 else scale) != app.dir.scales[i]) break :same;
            }
            return app.tracks.sync(app.dir.names);
        }
        try app.dir.reset(n);
        for (0..n) |i| {
            errdefer app.dir.keep(i);
            const name = try proto.readStr16(&r);
            const scale = try r.int(u32);
            try app.dir.set(i, name, scale);
        }
        try app.tracks.sync(app.dir.names);
    }

    pub fn onLive(app: *App, p: []const u8) !void {
        var r = codec.Reader.init(p);
        const t = try r.int(i64);
        const n = try r.int(u16);
        for (0..n) |i| {
            const v = try r.int(i32);
            if (i < app.dir.vals.len) app.dir.vals[i] = if (v == proto.NONE) series.MISSING else v;
        }
        app.last_t = t;
        app.have_data = true;
        app.cached_at = 0;
        if (app.await_live) {
            app.await_live = false;
            app.status_len = 0;
        }
        app.pushHist();
    }

    fn pushHist(app: *App) void {
        const d = app.derive(&app.dir);
        app.pushDerived(d);
        app.tracks.push(&app.dir);
    }

    fn pushDerived(app: *App, d: Derived) void {
        app.h_cpu.push(d.cpu);
        for (0..max_gpus) |i| app.h_gpu[i].push(d.gpu[i]);
        app.h_watts.push(d.watts);
        app.h_ram.push(d.ram);
        app.h_rx.push(d.rx);
        app.h_tx.push(d.tx);
    }

    // ------------------------------------------------------------ derivations

    pub fn gpus(app: *App, out: []GpuDesc) usize {
        return gpusOf(&app.info, out);
    }

    pub fn gpusOf(info: *const Info, out: []GpuDesc) usize {
        var n: usize = 0;
        var it = info.iter();
        while (it.next()) |line| {
            if (!std.mem.startsWith(u8, line, "gpu.")) continue;
            const eq = std.mem.indexOfScalar(u8, line, '=') orelse continue;
            if (n == out.len) break;
            if (eq <= 4) continue; // "gpu.=x": no prefix
            const pre = line[4..eq];
            var g = GpuDesc{ .kind = if (pre[0] == 'g') .nvidia else if (pre[0] == 'a') .amd else .apple, .name = line[eq + 1 ..] };
            g.plen = @min(pre.len, g.prefix.len);
            @memcpy(g.prefix[0..g.plen], pre[0..g.plen]);
            out[n] = g;
            n += 1;
        }
        return n;
    }

    pub fn ifaceKind(app: *App, name: []const u8) []const u8 {
        var kb: [64]u8 = undefined;
        const key = std.fmt.bufPrint(&kb, "if.{s}", .{name}) catch return "";
        return app.info.get(key) orelse "";
    }

    /// Names of the underlying series needed for graphs (for history queries).
    fn graphNames(app: *App, buf: [][]const u8) [][]const u8 {
        var n: usize = 0;
        const fixed = [_][]const u8{ "cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall" };
        for (fixed) |f| {
            buf[n] = f;
            n += 1;
        }
        for (app.dir.names) |name| {
            if (n + 1 >= buf.len) break;
            const is_gpu = (name.len > 2 and (name[0] == 'g' or name[0] == 'a' or name[0] == 'm') and std.ascii.isDigit(name[1]) and
                (std.mem.endsWith(u8, name, ".u") or std.mem.endsWith(u8, name, ".pw")));
            const is_net = std.mem.startsWith(u8, name, "n.") and (std.mem.endsWith(u8, name, ".rx") or std.mem.endsWith(u8, name, ".tx"));
            if (is_gpu or is_net) {
                buf[n] = name;
                n += 1;
            }
        }
        for (app.tracks.names.items) |name| {
            if (n >= buf.len) break;
            buf[n] = name;
            n += 1;
        }
        return buf[0..n];
    }

    /// Compute Derived from a lookup (current values or one history bucket).
    pub fn derive(app: *App, look: anytype) Derived {
        var d = Derived{ .cpu = look.get("cpu") };
        if (look.get("mem.used")) |u| if (look.get("mem.total")) |t| if (t > 0) {
            d.ram = 100 * u / t;
        };
        var gd: [max_gpus]GpuDesc = undefined;
        const ng = app.gpus(&gd);
        for (gd[0..ng], 0..) |g, i| {
            var kb: [32]u8 = undefined;
            d.gpu[i] = look.get(std.fmt.bufPrint(&kb, "{s}.u", .{g.prefix[0..g.plen]}) catch continue);
        }
        d.watts = app.power(look).total;
        var rx: f64 = 0;
        var tx: f64 = 0;
        var any = false;
        for (app.dir.names) |name| {
            if (!std.mem.startsWith(u8, name, "n.")) continue;
            const is_rx = std.mem.endsWith(u8, name, ".rx");
            if ((!is_rx and !std.mem.endsWith(u8, name, ".tx")) or name.len < 5) continue;
            const ifname = name[2 .. name.len - 3];
            const kind = app.ifaceKind(ifname);
            if (!std.mem.eql(u8, kind, "ether") and !std.mem.eql(u8, kind, "wifi")) continue;
            const v = look.get(name) orelse continue;
            any = true;
            if (is_rx) rx += v * 1024 else tx += v * 1024;
        }
        if (any) {
            d.rx = rx;
            d.tx = tx;
        }
        return d;
    }

    pub fn power(app: *App, look: anytype) Power {
        return powerOf(&app.info, look);
    }

    /// Power breakdown from a host's info and a value lookup (the fleet view
    /// keeps one Info and Dir per host).
    pub fn powerOf(info: *const Info, look: anytype) Power {
        var p = Power{};
        if (look.get("p.sys")) |sysw| {
            // macOS: whole-machine from the battery controller
            p.add("CPU", look.get("p.cpu"), null);
            p.add("GPU", look.get("p.gpu"), null);
            if (look.get("p.ane")) |a| if (a > 0.05) p.add("ANE", a, null);
            if (look.get("p.dram")) |a| p.add("DRAM", a, null);
            if (look.get("p.display")) |a| if (a > 0.05) p.add("Display", a, null);
            var known: f64 = 0;
            for (p.parts[0..p.n]) |pt| known += pt.w orelse 0;
            if (sysw - known > 0.05) p.add("Other", sysw - known, null);
            p.total = sysw;
            p.label = "whole Mac";
            return p;
        }
        if (look.get("p.apu")) |apu| {
            const gfx = look.get("p.apu.gfx");
            p.add("CPU", look.get("p.apu.cpu"), null);
            if (gfx) |g| {
                p.add("GPU", g, null);
                p.add("SoC", look.get("p.apu.soc"), null);
            } else p.add("GPU+SoC", look.get("p.apu.soc"), null);
            p.total = apu;
            p.label = "chip";
            return p;
        }
        if (look.get("p.cpu")) |cpuw| {
            p.add("CPU", cpuw, null);
            p.add("GPU", look.get("p.gpu"), null);
            p.total = cpuw + (look.get("p.gpu") orelse 0) + (look.get("p.ane") orelse 0);
            p.label = "chip";
            return p;
        }
        const pkg = look.get("p.pkg");
        p.add("CPU", pkg, null);
        var gsum: f64 = 0;
        var ng: usize = 0;
        var gd: [max_gpus]GpuDesc = undefined;
        const n = gpusOf(info, &gd);
        for (gd[0..n]) |g| {
            var kb: [32]u8 = undefined;
            var lb: [32]u8 = undefined;
            const w = look.get(std.fmt.bufPrint(&kb, "{s}.pw", .{g.prefix[0..g.plen]}) catch continue);
            const lim = look.get(std.fmt.bufPrint(&lb, "{s}.pl", .{g.prefix[0..g.plen]}) catch continue);
            p.add("GPU", w, lim);
            if (w) |x| {
                gsum += x;
                ng += 1;
            }
        }
        if (pkg != null and ng > 0) {
            p.total = pkg.? + gsum;
            p.label = "CPU+GPU";
        } else if (ng > 0) {
            p.total = gsum;
            p.label = "GPU only";
            p.note = info.get("note.rapl") orelse "CPU power: RAPL is root-only (install vitals-rapl)";
        } else if (pkg) |x| {
            p.total = x;
            p.label = "CPU";
        }
        return p;
    }

    // ------------------------------------------------------------ zoom queries

    fn refreshZoom(app: *App, width: usize) void {
        app.z_dirty = false;
        app.z_last_ns = sys.monoNs();
        app.z_width = width;
        var cn = &(app.conn orelse {
            app.z.n = 0;
            app.setStatus("history needs the daemon (vitals daemon)", .{});
            return;
        });
        const span = mode_span[@intFromEnum(app.mode)];
        const end = sys.now() - app.offset;
        const start = end - span;
        // braille graphs show two samples per cell
        const want = if (app.style == .btop) 2 * app.scr.w else width;
        const nb = @max(@min(want, app.z.cpu.len), 8);
        const step: u32 = @intCast(@max(@divFloor(span, @as(i64, @intCast(nb))), 1));
        var names_buf: [512][]const u8 = undefined;
        const names = app.graphNames(&names_buf);
        var b = codec.Buf.init(app.gpa);
        defer b.deinit();
        proto.encodeQuery(&b, start, end, step, names) catch return;
        cn.send(b.items()) catch return;
        // the answer arrives through drainFrames -> onResult
    }

    fn onResult(app: *App, payload: []const u8) void {
        var arena = std.heap.ArenaAllocator.init(app.gpa);
        defer arena.deinit();
        const f = proto.decodeResult(arena.allocator(), payload) catch return;
        const n = @min(f.nb, app.z.cpu.len);
        app.z.n = n;
        app.z.start = f.start;
        app.z.end = f.start +| @as(i64, f.nb) *| f.step;
        app.z.tier_len = @min(f.tier.len, app.z.tier.len);
        @memcpy(app.z.tier[0..app.z.tier_len], f.tier[0..app.z.tier_len]);
        var kwh: f64 = 0;
        for (0..n) |i| {
            const look = struct {
                f: *const proto.RFrame,
                i: usize,
                pub fn get(self: @This(), name: []const u8) ?f64 {
                    const s = self.f.find(name) orelse return null;
                    const bk = s.b[self.i];
                    if (bk.n == 0) return null;
                    return @as(f64, @floatFromInt(bk.avg)) / @as(f64, @floatFromInt(s.scale));
                }
            }{ .f = &f, .i = i };
            const d = app.derive(look);
            const nan = std.math.nan(f32);
            app.z.cpu[i] = if (d.cpu) |x| @floatCast(x) else nan;
            for (0..max_gpus) |g| app.z.gpu[g][i] = if (d.gpu[g]) |x| @floatCast(x) else nan;
            app.z.watts[i] = if (d.watts) |x| @floatCast(x) else nan;
            app.z.rx[i] = if (d.rx) |x| @floatCast(x) else nan;
            app.z.tx[i] = if (d.tx) |x| @floatCast(x) else nan;
            app.z.ram[i] = if (d.ram) |x| @floatCast(x) else nan;
            if (d.watts) |w| kwh += w * @as(f64, @floatFromInt(f.step)) / 3.6e6;
        }
        app.z.kwh = kwh;
        _ = app.tracks.z_arena.reset(.retain_capacity);
        for (app.tracks.names.items, app.tracks.z.items) |name, *zv| {
            zv.* = &.{};
            const sr = f.find(name) orelse continue;
            const out = app.tracks.z_arena.allocator().alloc(f32, n) catch continue;
            for (out, 0..) |*o, i| {
                const bk = sr.b[i];
                o.* = if (bk.n == 0) std.math.nan(f32) else @floatCast(@as(f64, @floatFromInt(bk.avg)) / @as(f64, @floatFromInt(if (sr.scale == 0) 1 else sr.scale)));
            }
            zv.* = out;
        }
    }

    // ------------------------------------------------------------ main loop

    /// Draw and flush now (connect progress, before the event loop runs).
    fn paintNow(app: *App) void {
        if (!app.tty) return;
        const sz = app.t.size();
        if (sz[0] != app.scr.w or sz[1] != app.scr.h) app.scr.resize(sz[0], sz[1]) catch return;
        app.draw();
        app.bytes_out += app.scr.flush(app.t.outFd());
    }

    /// What panels show while the loaded host has no data yet, or null.
    pub fn loadingMsg(app: *App, buf: []u8) ?[]const u8 {
        if (app.have_data or app.local != null) return null;
        const host = masked(&app.priv_host, 1, "host ", app.host_i + 1, app.hosts.items[app.host_i].name);
        if (app.connecting) return std.fmt.bufPrint(buf, "connecting to {s}…", .{host}) catch "connecting…";
        if (app.conn == null) return null; // failed: the status line explains
        if (sys.monoNs() -| app.connect_ns > 10 * std.time.ns_per_s)
            return std.fmt.bufPrint(buf, "still waiting for data from {s}…", .{host}) catch "still waiting…";
        return "loading…";
    }

    pub fn run(app: *App) !void {
        app.t.enter();
        app.tty = true;
        active_term = &app.t;
        defer {
            active_term = null;
            app.t.leave();
        }
        if (comptime sys.is_windows) {
            if (sys.sockPair()) |wp| {
                app.wake = wp;
                wake_sock = wp[1];
                sys.sockSetNonblock(wp[1], true);
            } else |_| {}
            if (sys.sockPair()) |kp| {
                app.key_sock = kp[0];
                sys.win.spawnConsoleReader(kp[1], app.wake[1]);
            } else |_| {}
        } else {
            if (c.pipe(&app.wake) == 0) {
                wake_sock = app.wake[1];
                const fl = c.fcntl(app.wake[1], c.F.GETFL);
                _ = c.fcntl(app.wake[1], c.F.SETFL, fl | @as(c_int, @bitCast(c.O{ .NONBLOCK = true })));
            }
        }
        defer {
            wake_sock = sys.invalid_sock;
            if (comptime sys.is_windows) {
                if (sys.isValidSock(app.key_sock)) sys.sockClose(app.key_sock);
                if (sys.isValidSock(app.wake[0])) sys.sockClose(app.wake[0]);
                if (sys.isValidSock(app.wake[1])) sys.sockClose(app.wake[1]);
                app.key_sock = sys.invalid_sock;
                app.wake = .{ sys.invalid_sock, sys.invalid_sock };
            }
        }
        installSignals();
        app.connectHost();
        var next_local_ns: u64 = sys.monoNs() + 300 * std.time.ns_per_ms;
        var dirty = true;
        var last_age_s: i64 = 0;
        while (!quit_flag) {
            const sz = app.t.size();
            if (sz[0] != app.scr.w or sz[1] != app.scr.h) {
                try app.scr.resize(sz[0], sz[1]);
                dirty = true;
                if (app.mode != .live) app.z_dirty = true;
            }
            if (app.mode != .live and (app.z_dirty or sys.monoNs() - app.z_last_ns > 30 * std.time.ns_per_s)) {
                app.refreshZoom(app.graphWidth());
            }
            if (!app.have_data and app.conn != null and !app.slow_painted and sys.monoNs() -| app.connect_ns > 10 * std.time.ns_per_s) {
                app.slow_painted = true; // "still waiting for data from …"
                dirty = true;
            }
            if ((app.cached_at != 0 or app.jobs.cached_at != 0 or app.show_fleet) and sys.now() != last_age_s) {
                last_age_s = sys.now(); // the "cached Ns ago" label ticks
                dirty = true;
            }
            if (redraw_all) {
                // back from ^Z: the terminal was in another state meanwhile
                redraw_all = false;
                app.scr.full = true;
                dirty = true;
            }
            if (dirty) {
                app.draw();
                app.bytes_out += app.scr.flush(app.t.outFd());
                app.frames += 1;
                dirty = false;
            }
            // ask for what the frame just drawn shows (the drawing decides
            // which boxes are on screen) before waiting: right after connecting
            // the daemon's cached process scan and sensors then arrive at
            // once instead of after the next live sample, up to a second later
            if (app.show_jobs and app.conn != null) app.jobs.maybeRequest(&app.conn.?);
            if (!app.show_jobs and !app.show_fleet and app.conn != null) app.pv.maybeRequest(&app.conn.?, &app.info, app.interval_s);
            // stdin (or console reader socket on Windows), wake pipe/socket,
            // the main connection (invalid when there is none: poll skips it),
            // then the fleet view's connections
            var pfds: [3 + fleet.max_hosts]sys.PollFd = undefined;
            var np: usize = 0;
            pfds[np] = sys.sockPollFd(if (sys.is_windows) app.key_sock else 0, sys.POLL.IN);
            np += 1;
            pfds[np] = sys.sockPollFd(app.wake[0], sys.POLL.IN);
            np += 1;
            pfds[np] = sys.sockPollFd(if (app.conn) |cn| cn.fd else sys.invalid_sock, sys.POLL.IN);
            np += 1;
            if (app.fleet) |f| np += f.fds(pfds[3..]);
            var timeout: i32 = 1000;
            if (app.fleet) |f| timeout = @min(timeout, f.timeoutMs());
            if (app.local != null) {
                const now = sys.monoNs();
                timeout = if (next_local_ns > now) @intCast((next_local_ns - now) / std.time.ns_per_ms + 1) else 0;
            }
            if (app.reconnect_at_ns != 0) {
                const now = sys.monoNs();
                const until: i32 = if (app.reconnect_at_ns > now) @intCast((app.reconnect_at_ns - now) / std.time.ns_per_ms + 1) else 0;
                timeout = @min(timeout, until);
            }
            _ = sys.poll(pfds[0..np], timeout);
            // the terminal went away (hangup, closed or invalid fd): leave
            // instead of spinning on a poll that returns at once
            if (pfds[0].revents & (sys.POLL.HUP | sys.POLL.ERR | sys.POLL.NVAL) != 0 and pfds[0].revents & sys.POLL.IN == 0) break;
            if (pfds[0].revents & sys.POLL.IN != 0) {
                var kb: [read_max]u8 = undefined;
                const n = if (comptime sys.is_windows)
                    sys.sockReadRaw(app.key_sock, &kb)
                else
                    c.read(0, &kb, kb.len);
                if (comptime !sys.is_windows) {
                    if (n < 0 and sys.errnoValue() == .INTR) continue; // ^Z and back, a resize
                }
                if (n <= 0) break;
                if (app.onKeys(kb[0..@intCast(n)])) dirty = true;
            }
            if (pfds[1].revents & sys.POLL.IN != 0) {
                var wb: [64]u8 = undefined;
                if (comptime sys.is_windows) {
                    _ = sys.sockReadRaw(app.wake[0], &wb);
                } else {
                    _ = c.read(app.wake[0], &wb, wb.len);
                }
                dirty = true;
            }
            if (app.fleet) |f| {
                if (f.handle(pfds[3..np]) and app.show_fleet) dirty = true;
                if (f.tick() and app.show_fleet) dirty = true;
            }
            if (app.conn != null and app.conn.?.broken) {
                app.connLost("closed");
                dirty = true;
            }
            if (app.conn != null and pfds[2].revents & (sys.POLL.IN | sys.POLL.HUP) != 0) {
                var cn = &app.conn.?;
                // timeout/interrupt: nothing new yet, the liveness check decides
                if (cn.fill(0)) |alive| {
                    if (!alive) {
                        app.connLost("closed");
                    } else {
                        app.last_frame_ns = sys.monoNs();
                        app.drainFrames();
                    }
                } else |_| {}
                dirty = true;
            }
            // a connection that silently died (network change, sleep) sends
            // nothing: live frames arrive every interval, so give up after 3
            // intervals or 10 s, whichever is longer
            if (app.conn != null) {
                const quiet = @max(3 * @as(u64, app.interval_s) * std.time.ns_per_s, 10 * std.time.ns_per_s);
                if (sys.monoNs() -| app.last_frame_ns > quiet) {
                    app.connLost("went silent");
                    dirty = true;
                }
            }
            if (app.reconnect_at_ns != 0 and sys.monoNs() >= app.reconnect_at_ns) {
                app.reconnect_at_ns = 0;
                app.connectHost();
                dirty = true;
            }
            if (app.local != null and sys.monoNs() >= next_local_ns) {
                app.localSample();
                next_local_ns = sys.monoNs() + @as(u64, app.interval_s) * std.time.ns_per_s;
                dirty = true;
            }
        }
    }

    fn graphWidth(app: *App) usize {
        const cols = app.scr.w;
        if (cols < 84) return @min(cols, 72);
        return (cols - 3) / 2;
    }

    /// Returns true when the screen needs a redraw.
    fn onKeys(app: *App, keys_in: []const u8) bool {
        // a sequence cut by the previous read comes first
        var jb: [key_pend_max + read_max]u8 = undefined;
        var keys = keys_in;
        // a lone ESC held from a read long ago was typed: drop it, so the
        // next key is not read as alt+key
        if (app.key_pend_len == 1 and sys.monoNs() -| app.key_pend_ns > esc_join_ns) app.key_pend_len = 0;
        if (app.key_pend_len > 0) {
            const n = @min(keys_in.len, jb.len - app.key_pend_len);
            @memcpy(jb[0..app.key_pend_len], app.key_pend[0..app.key_pend_len]);
            @memcpy(jb[app.key_pend_len..][0..n], keys_in[0..n]);
            keys = jb[0 .. app.key_pend_len + n];
            app.key_pend_len = 0;
        }
        var i: usize = 0;
        var changed = false;
        while (i < keys.len) {
            // a read that ends in ESC may have cut a sequence (a burst of
            // wheel reports): keep the ESC for the next read, which joins
            // it if it comes at once (a typed ESC does nothing either way)
            if (keys[i] == 0x1b and i + 1 == keys.len) {
                app.key_pend[0] = 0x1b;
                app.key_pend_len = 1;
                app.key_pend_ns = sys.monoNs();
                break;
            }
            const pk = parseKey(keys[i..]);
            const k = switch (pk.key) {
                .byte => |b| b,
                .mouse => |m| {
                    i += pk.len;
                    if (app.onMouse(m)) changed = true;
                    continue;
                },
                .incomplete => {
                    // wait for the rest (terminals write a sequence at once,
                    // so this is a read boundary, not a typed ESC)
                    if (pk.len <= key_pend_max) {
                        @memcpy(app.key_pend[0..pk.len], keys[i..][0..pk.len]);
                        app.key_pend_len = pk.len;
                    }
                    break;
                },
                .ignored => {
                    i += pk.len;
                    continue;
                },
                .csi, .ss3 => {
                    i += pk.len;
                    if (app.onSequence(pk.key)) changed = true;
                    continue;
                },
            };
            i += pk.len;
            // process box sort keys (only those the host offers, only while shown)
            if (app.pv.want_procs and !app.show_jobs and !app.show_fleet and app.pv.onKey(k, &app.info)) {
                changed = true;
                continue;
            }
            switch (k) {
                'q', 'Q', 3 => quit_flag = true,
                '\t' => app.nextHost(),
                // + zooms in (shorter span), - zooms out (longer span)
                '+', '=', 'z' => app.zoom(-1),
                '-', '_', 'Z' => app.zoom(1),
                'h' => app.scroll(1),
                'l' => app.scroll(-1),
                'L', 'g' => {
                    app.mode = .live;
                    app.offset = 0;
                },
                'j', 'J' => {
                    app.show_jobs = !app.show_jobs;
                    app.jobs.last_req_ns = 0;
                },
                'r' => {
                    app.backoff_ms = 0;
                    app.reconnect_at_ns = 0;
                    app.connectHost();
                },
                'b', 'B' => {
                    app.style = if (app.style == .classic) .btop else .classic;
                    app.layout.valid = false;
                    if (app.mode != .live) app.z_dirty = true;
                },
                's', 'S' => app.net_sync = !app.net_sync,
                'o', 'O' => {
                    if (app.style != .btop or !app.panelsAvail()) continue;
                    app.panels_flip = !app.panels_flip;
                    app.pv.scroll = 0;
                },
                'f', 'F' => app.toggleFleet(),
                'p', 'P' => {
                    privacy = (privacy + 1) % 3;
                    app.layout.valid = false;
                },
                '1'...'9' => {
                    const idx: usize = k - '1';
                    // in the fleet view a number opens that host
                    if (app.show_fleet and idx < app.hosts.items.len) app.toggleFleet();
                    if (idx < app.hosts.items.len and idx != app.host_i) {
                        app.host_i = idx;
                        app.connectHost();
                    }
                },
                else => continue,
            }
            changed = true;
        }
        return changed;
    }

    /// Arrows, shift-tab, page keys and Home/End; every other complete
    /// sequence (F1, F2, modified arrows, ...) is ignored rather than read
    /// as its bytes.
    fn onSequence(app: *App, key: Key) bool {
        const a: u8, const params: []const u8 = switch (key) {
            .csi => |q| .{ q.final, q.params },
            .ss3 => |f| .{ f, "" }, // application cursor keys: ESC O C
            else => return false,
        };
        const eql = std.mem.eql;
        if (params.len == 0) {
            switch (a) {
                'D' => app.scroll(1),
                'C' => app.scroll(-1),
                'Z' => if (key == .csi) app.prevHost() else return false,
                'A' => return app.nav(.up, false),
                'B' => return app.nav(.down, false),
                'H' => return app.nav(.home, true),
                'F' => return app.nav(.end, true),
                else => return false,
            }
            return true;
        }
        if (key != .csi) return false;
        // shift+arrows and shift+PgUp/PgDn: the page, never the process list
        if (eql(u8, params, "1;2") and (a == 'A' or a == 'B')) return app.nav(if (a == 'A') .up else .down, true);
        if (a != '~') return false;
        if (eql(u8, params, "5")) return app.nav(.page_up, false);
        if (eql(u8, params, "6")) return app.nav(.page_down, false);
        if (eql(u8, params, "5;2")) return app.nav(.page_up, true);
        if (eql(u8, params, "6;2")) return app.nav(.page_down, true);
        if (eql(u8, params, "1") or eql(u8, params, "7")) return app.nav(.home, true);
        if (eql(u8, params, "4") or eql(u8, params, "8")) return app.nav(.end, true);
        return false;
    }

    /// Scrolling by keys, wheel, swipe or a "more" count. The fleet view
    /// scrolls by card rows. The host view: the process list when its box
    /// is on screen (unless `page`), else the page when it is taller than
    /// the window; at either end of the list, the page goes on (as nested
    /// scroll areas do in a browser). True when something moved.
    pub fn nav(app: *App, n: Nav, page: bool) bool {
        if (app.show_jobs) return false;
        if (app.show_fleet) {
            const f = app.fleet orelse return false;
            const g = f.grid;
            if (!g.scrolls()) return false;
            const step: usize = switch (n) {
                .up, .down => 1,
                .page_up, .page_down => @max(g.vis, 2) - 1,
                .home, .end => g.rows,
            };
            const old = f.scroll;
            f.scroll = switch (n) {
                .up, .page_up, .home => f.scroll -| step,
                .down, .page_down, .end => @min(f.scroll + step, g.maxFirst()),
            };
            return f.scroll != old;
        }
        if (!page and app.pv.want_procs and app.procs_on_screen and (n != .home and n != .end)) {
            const before = app.pv.scroll;
            const pstep: isize = switch (n) {
                .up, .down => 1,
                else => @intCast(@max(app.pv.visible, 2) - 1),
            };
            app.pv.scrollBy(if (n == .up or n == .page_up) -pstep else pstep);
            if (app.pv.scroll != before or app.vmax == 0) return true;
        }
        if (app.vmax == 0) return false;
        const step: usize = switch (n) {
            .up, .down => 1,
            .page_up, .page_down => @max(app.vpage, 2) - 1,
            .home, .end => app.vmax,
        };
        const old = app.vscroll;
        app.vscroll = switch (n) {
            .up, .page_up, .home => app.vscroll -| step,
            .down, .page_down, .end => @min(app.vscroll + step, app.vmax),
        };
        return app.vscroll != old;
    }

    /// Wheel (and phone swipes, which arrive as wheel events): over the
    /// process list it scrolls the list, elsewhere the page or the fleet.
    /// A left click acts on release where it was pressed; a press that
    /// moves is a drag, which scrolls like a swipe (finger up = down).
    pub fn onMouse(app: *App, m: Mouse) bool {
        switch (m.ev) {
            .wheel_up, .wheel_down => {
                const up = m.ev == .wheel_up;
                if (app.show_fleet) return app.nav(if (up) .up else .down, false);
                const over = app.hits.at(m.x, m.y);
                const on_procs = over != null and over.? == .procs;
                var moved = false;
                for (0..wheel_lines) |_| {
                    if (app.nav(if (up) .up else .down, !on_procs)) moved = true;
                }
                return moved;
            },
            .press => {
                if (m.button != 0) return false;
                app.press = .{ .x = m.x, .y = m.y, .last_y = m.y, .moved = false, .acc = 0, .target = app.hits.at(m.x, m.y) };
                return false;
            },
            .drag => {
                const p = if (app.press) |*x| x else return false;
                if (m.button != 0 or m.y == p.last_y) return false;
                const d: isize = @as(isize, @intCast(p.last_y)) - @as(isize, @intCast(m.y));
                p.last_y = m.y;
                p.moved = true;
                return app.dragBy(d, p);
            },
            .release => {
                const p = app.press orelse return false;
                app.press = null;
                if (p.moved) return false;
                // a click: pressed and released on the same target
                const t = p.target orelse return false;
                const r = app.hits.at(m.x, m.y) orelse return false;
                if (!t.eql(r)) return false;
                return app.act(t);
            },
            .move, .other => return false,
        }
    }

    /// Drag scrolling: the fleet by whole card rows, the page or the
    /// process list (when the drag started on it) by lines.
    fn dragBy(app: *App, d: isize, p: anytype) bool {
        if (app.show_fleet) {
            const f = app.fleet orelse return false;
            p.acc += d;
            const rh: isize = @intCast(@max(f.grid.rowH(0), 1));
            var moved = false;
            while (p.acc >= rh) : (p.acc -= rh) moved = app.nav(.down, false) or moved;
            while (p.acc <= -rh) : (p.acc += rh) moved = app.nav(.up, false) or moved;
            return moved;
        }
        const on_procs = p.target != null and p.target.? == .procs;
        var moved = false;
        for (0..@abs(d)) |_| moved = app.nav(if (d > 0) .down else .up, !on_procs) or moved;
        return moved;
    }

    /// A click on a target: the key it stands for, the host, or scrolling.
    pub fn act(app: *App, a: Act) bool {
        switch (a) {
            .key => |k| return app.onKeys(&[_]u8{k}),
            .host => |idx| {
                if (idx >= app.hosts.items.len) return false;
                // as its number key does in the fleet view
                if (app.show_fleet) app.toggleFleet();
                if (idx != app.host_i) {
                    app.host_i = idx;
                    app.connectHost();
                }
                return true;
            },
            .nav => |n| return app.nav(n, true),
            .procs => return false,
        }
    }

    /// Show or leave the fleet view; its connections are open only while
    /// it is shown.
    pub fn toggleFleet(app: *App) void {
        if (app.show_fleet) {
            app.show_fleet = false;
            if (app.fleet) |f| f.close();
            app.layout.valid = false;
            return;
        }
        if (app.fleet == null) app.fleet = fleet.Fleet.init(app.gpa, app.hosts.items) catch return;
        app.fleet.?.open();
        app.show_fleet = true;
    }

    /// The host offers process or sensor lists and the btop layout at this
    /// size can show them.
    pub fn panelsAvail(app: *App) bool {
        if (!pbox.supportsProcs(&app.info) and !pbox.supportsSensors(&app.info)) return false;
        return btop.kindOf(app.scr.w, app.scr.h) != .ticker;
    }

    fn nextHost(app: *App) void {
        if (app.hosts.items.len < 2) return;
        app.host_i = (app.host_i + 1) % app.hosts.items.len;
        app.connectHost();
    }
    fn prevHost(app: *App) void {
        if (app.hosts.items.len < 2) return;
        app.host_i = (app.host_i + app.hosts.items.len - 1) % app.hosts.items.len;
        app.connectHost();
    }

    fn zoom(app: *App, dir: i32) void {
        const m: i32 = @intFromEnum(app.mode);
        const nm = std.math.clamp(m + dir, 0, @as(i32, mode_span.len - 1));
        app.mode = @enumFromInt(nm);
        if (app.mode == .live) app.offset = 0;
        app.z_dirty = true;
    }

    fn scroll(app: *App, dir: i32) void {
        if (app.mode == .live) {
            if (dir > 0) {
                app.mode = .h1;
                app.offset = 0;
                app.z_dirty = true;
            }
            return;
        }
        const span = mode_span[@intFromEnum(app.mode)];
        // no further back than the longest retention (the 15m tier: 10
        // years by default): beyond it there is never data
        const oldest = @max(app.cfg.tiers.m15.retention, app.cfg.tiers.m1.retention, app.cfg.tiers.raw.retention);
        app.offset = std.math.clamp(app.offset +| @divFloor(span, 2) * dir, 0, @max(oldest, 0));
        app.z_dirty = true;
    }

    // ------------------------------------------------------------ drawing

    pub fn draw(app: *App) void {
        const s = &app.scr;
        s.clear();
        app.hits.clear();
        // only the btop host view has a page taller than the window
        app.vmax = 0;
        app.vpage = 0;
        app.procs_on_screen = false;
        // the boxes drawn below ask again: none shown (classic, jobs, fleet,
        // `o`, too small) means no process or sensor requests
        app.pv.want_procs = false;
        app.pv.want_sensors = false;
        const tiny = if (app.style == .btop and !app.show_jobs) (s.w < 16 or s.h < 2) else (s.w < 20 or s.h < 5);
        if (tiny) {
            _ = s.text(0, 0, "vitals: too small", Style.dim_, s.w);
            return;
        }
        if (app.show_fleet) if (app.fleet) |f| return fleet.draw(f, s, app.status_msg[0..app.status_len], &app.hits);
        if (app.show_jobs) {
            app.jobs.price = app.info.num("price_per_kwh");
            app.jobs.currency = app.info.get("currency") orelse "$";
            app.jobs.macos = std.mem.eql(u8, app.info.get("os") orelse "", "macos");
            var lb: [96]u8 = undefined;
            const lm = app.loadingMsg(&lb);
            if (lm != null and app.connecting) {
                _ = s.text(0, 0, app.hostName(), Style.bold_, s.w);
                _ = s.text(0, 2, lm.?, Style.dim_, s.w);
                return;
            }
            // the daemon advertises job tracking with jobs=1 (Linux and macOS);
            // only judge once the host's info has arrived
            // (jobs=0: off in its config)
            const jv = app.info.get("jobs");
            app.jobs.off = jv != null and std.mem.eql(u8, jv.?, "0");
            const tracked: ?bool = if (app.info.get("host") == null) null else jv != null and std.mem.eql(u8, jv.?, "1");
            app.jobs.draw(s, app.hostName(), app.conn != null, tracked);
            // its footer, when drawn, starts with "j back"
            if (s.w >= 6) {
                const row = s.back[(s.h - 1) * s.w ..][0..6];
                var ok = true;
                for (row, "j back") |cl, ch| ok = ok and cl.ch == ch;
                if (ok) _ = app.hits.add(0, s.h - 1, 6, 1, .{ .key = 'j' });
            }
            return;
        }
        if (app.style == .btop and btop.fits(s.w, s.h)) {
            btop.draw(app);
            return;
        }
        {
            var lb: [96]u8 = undefined;
            if (app.loadingMsg(&lb)) |lm| {
                // classic has no frames to keep: host line, message, footer
                _ = s.text(0, 0, app.hostName(), Style.bold_, s.w);
                _ = s.text((s.w -| ulen(lm)) / 2, s.h / 2, lm, Style.dim_, s.w);
                app.footer(s.h - 1, s.w);
                return;
            }
        }
        const cols = s.w;
        const rows = s.h;
        const ncol: usize = if (cols < 84) 1 else 2;
        const colw: usize = if (ncol == 1) @min(cols, 72) else (cols - 3) / 2;
        app.narrow = ncol == 1;
        var heights: [16]usize = undefined;
        const ctx = struct {
            app: *App,
            p0: P,
            pub fn measure(c_: @This(), gh: usize, out: []usize) usize {
                return c_.app.panels(c_.p0, gh, out);
            }
        }{ .app = app, .p0 = .{ .scr = s, .x = 0, .w = colw, .y = 0, .dry = true } };
        var gd: [max_gpus]GpuDesc = undefined;
        const key = LayoutKey{ .w = cols, .h = rows, .host = app.host_i, .np = ctx.measure(0, &heights), .ng = app.gpus(&gd), .style = 0 };
        const np = app.layout.plan(key, rows, ncol, ctx, &heights);
        const gh = app.layout.gh;
        // header
        const d = app.derive(&app.dir);
        app.header(d, if (ncol == 1) colw else cols);
        if (ncol == 1) {
            var y: usize = 1;
            var pi: usize = 0;
            while (pi < np) : (pi += 1) {
                _ = app.panel(pi, .{ .scr = s, .x = 0, .w = colw, .y = y, .dry = false }, gh);
                y += heights[pi];
            }
            app.footer(y, colw);
        } else {
            var yl: usize = 1;
            var yr: usize = 1;
            for (0..np) |pi| {
                if (app.layout.side[pi] == 0) {
                    _ = app.panel(pi, .{ .scr = s, .x = 0, .w = colw, .y = yl, .dry = false }, gh);
                    yl += heights[pi];
                } else {
                    _ = app.panel(pi, .{ .scr = s, .x = colw + 3, .w = colw, .y = yr, .dry = false }, gh);
                    yr += heights[pi];
                }
            }
            const bottom = @max(yl, yr);
            for (1..@min(bottom, rows)) |y| s.put(colw + 1, y, 0x2502, Style.dim_);
            app.footer(bottom, cols);
        }
    }

    fn sum(h: []const usize) usize {
        var t: usize = 0;
        for (h) |x| t += x;
        return t;
    }

    fn twoColHeight(h: []const usize) usize {
        var hl: usize = 0;
        var hr: usize = 0;
        for (h) |x| {
            if (hl <= hr) hl += x else hr += x;
        }
        return @max(hl, hr);
    }

    /// " · cached 12s ago" while the shown values come from the host cache.
    pub fn cachedLabel(app: *const App, buf: []u8) []const u8 {
        if (app.cached_at == 0) return "";
        return std.fmt.bufPrint(buf, " · cached {d}s ago", .{@max(0, sys.now() - app.cached_at)}) catch "";
    }

    pub fn hostName(app: *App) []const u8 {
        return masked(&app.priv_host, 1, "host ", app.host_i + 1, app.info.get("host") orelse app.hosts.items[app.host_i].name);
    }
    /// The CPU model, or "CPU" at privacy 2.
    pub fn cpuModel(app: *App) []const u8 {
        return if (privacy >= 2) "CPU" else app.info.get("cpu") orelse "CPU";
    }

    fn header(app: *App, d: Derived, w: usize) void {
        const s = &app.scr;
        const host = app.hostName();
        var clock_b: [16]u8 = undefined;
        const tm = sys.localTm(if (app.last_t > 0) app.last_t else sys.now());
        const clock = std.fmt.bufPrint(&clock_b, "{d:0>2}:{d:0>2}:{d:0>2}", .{ @as(u32, @intCast(tm.hour)), @as(u32, @intCast(tm.min)), @as(u32, @intCast(tm.sec)) }) catch "";
        var pw_b: [32]u8 = undefined;
        var wb: [16]u8 = undefined;
        const pw: []const u8 = if (d.watts) |x| std.fmt.bufPrint(&pw_b, "↯{s}", .{wattsStr(&wb, x)}) catch "" else "";
        const used = ulen(host) + clock.len + ulen(pw);
        const gap = if (w > used) w - used else 1;
        var x = s.text(0, 0, host, Style.bold_, w);
        var cb: [48]u8 = undefined;
        const cl = app.cachedLabel(&cb);
        if (cl.len > 0 and x + ulen(cl) + 2 < gap / 2 + x) x += s.text(x, 0, cl, Style.dim_, w - x);
        x += gap / 2;
        x += s.text(x, 0, pw, Style.fgc(.yellow), w - @min(x, w));
        x += gap - gap / 2;
        _ = s.text(x, 0, clock, Style.dim_, w - @min(x, w));
    }

    pub fn footer(app: *App, y: usize, w: usize) void {
        const s = &app.scr;
        if (y >= s.h) return;
        var ab: [24]u8 = undefined;
        var bb: [24]u8 = undefined;
        // a page taller than the window: rows above and below, kept in view
        const up: []const u8 = if (app.vscroll > 0) std.fmt.bufPrint(&ab, "▲ {d} rows", .{app.vscroll}) catch "" else "";
        const down: []const u8 = if (app.vscroll < app.vmax) std.fmt.bufPrint(&bb, "▼ {d} rows", .{app.vmax - app.vscroll}) catch "" else "";
        if (app.status_len > 0) {
            const segs = [_]Hint{
                .{ .t = app.status_msg[0..app.status_len], .st = Style.fgc(.yellow) },
                .{ .t = up, .act = .{ .nav = .page_up } },
                .{ .t = down, .act = .{ .nav = .page_down } },
            };
            hintLine(s, y, w, &segs, 1, &app.hits);
            return;
        }
        const m = mode_name[@intFromEnum(app.mode)];
        var ob: [32]u8 = undefined;
        const mode: []const u8 = if (app.offset > 0) std.fmt.bufPrint(&ob, "{s} -{d}h", .{ m, @divFloor(app.offset, 3600) }) catch m else m;
        var ib: [16]u8 = undefined;
        const btop_ = app.style == .btop;
        const segs = [_]Hint{
            .{ .t = "q quits" },
            .{ .t = mode },
            .{ .t = "+", .act = .{ .key = '+' } },
            .{ .t = "/", .join = true },
            .{ .t = "-", .act = .{ .key = '-' }, .join = true },
            .{ .t = " zoom", .join = true },
            .{ .t = "←", .act = .{ .key = 'h' } },
            .{ .t = "→", .act = .{ .key = 'l' }, .join = true },
            .{ .t = " scroll", .join = true },
            .{ .t = if (btop_) "b classic" else "b btop", .act = .{ .key = 'b' } },
            .{ .t = if (!btop_) "" else if (app.net_sync) "s unsync" else "s sync", .act = .{ .key = 's' } },
            .{ .t = if (!(btop_ and app.panelsAvail())) "" else if (app.pv.want_procs or app.pv.want_sensors) "o hide procs" else "o procs", .act = .{ .key = 'o' } },
            .{ .t = if (app.hosts.items.len > 1) "tab host" else "", .act = .{ .key = '\t' } },
            .{ .t = "j jobs", .act = .{ .key = 'j' } },
            .{ .t = switch (privacy) {
                0 => "p privacy",
                1 => "p privacy:names",
                else => "p privacy:all",
            }, .act = .{ .key = 'p' } },
            .{ .t = std.fmt.bufPrint(&ib, "{d}s", .{app.interval_s}) catch "" },
            .{ .t = up, .act = .{ .nav = .page_up } },
            .{ .t = down, .act = .{ .nav = .page_down } },
        };
        hintLine(s, y, w, &segs, segs.len - 2, &app.hits);
    }

    const P = struct {
        scr: *Screen,
        x: usize,
        w: usize,
        y: usize,
        dry: bool,
        lines: usize = 0,

        fn row(p: *P) usize {
            return p.y + p.lines;
        }
        fn nl(p: *P) void {
            p.lines += 1;
        }
        fn txt(p: *P, col: usize, s: []const u8, st: Style) usize {
            if (p.dry or col >= p.w) return ulen(s);
            return p.scr.text(p.x + col, p.row(), s, st, p.w - col);
        }
        fn rep(p: *P, col: usize, ch: u21, n: usize, st: Style) void {
            if (p.dry) return;
            var i: usize = 0;
            while (i < n and col + i < p.w) : (i += 1) p.scr.put(p.x + col + i, p.row(), ch, st);
        }
        fn put(p: *P, col: usize, ch: u21, st: Style) void {
            if (p.dry or col >= p.w) return;
            p.scr.put(p.x + col, p.row(), ch, st);
        }
    };

    fn section(p: *P, title: []const u8) void {
        var x = p.txt(0, "─ ", Style.dim_);
        x += p.txt(x, title, Style.bold_);
        x += p.txt(x, " ", Style.plain);
        if (x < p.w) p.rep(x, 0x2500, p.w - x, Style.dim_);
        p.nl();
    }

    fn bar(p: *P, col: usize, pct: ?f64, bw: usize) void {
        const v = pct orelse {
            p.rep(col, 0x00B7, bw, Style.dim_);
            return;
        };
        const n: usize = @intFromFloat(@round(std.math.clamp(v, 0, 100) / 100 * @as(f64, @floatFromInt(bw))));
        p.rep(col, 0x2588, n, pctColor(v));
        p.rep(col + n, 0x2591, bw - n, Style.dim_);
    }

    /// RAM split as Activity Monitor shows it: app, wired, compressed,
    /// cached files and free, as one stacked bar plus a legend line. macOS
    /// reports the split directly; on Linux wired is unreclaimable kernel
    /// memory, compressed is zram and app the rest of used.
    fn ramStacked(p: *P, d: *const Dir, mt: f64, right: []const u8, rw: usize, linux: bool) void {
        const Seg = struct { name: []const u8, v: f64, st: Style };
        const app_ = d.get("mem.app") orelse 0;
        const wired = d.get("mem.wired") orelse 0;
        const comp_v = d.get("mem.comp") orelse d.get("zram.mem");
        const comp = comp_v orelse 0;
        const free = d.get("mem.free") orelse 0;
        const rest = @max(0, mt - app_ - wired - comp - free);
        const cache = @min(d.get("mem.cache") orelse rest, rest);
        const all = [_]Seg{
            .{ .name = if (linux) "used" else "app", .v = app_, .st = Style.fgc(.yellow) },
            .{ .name = if (linux) "kernel" else "wired", .v = wired, .st = Style.fgc(.red) },
            .{ .name = if (linux) "zram" else "comp", .v = comp, .st = Style.fgc(.magenta) },
            .{ .name = "cache", .v = cache, .st = Style.fgc(.cyan) },
        };
        var segs_b: [4]Seg = undefined;
        var ns: usize = 0;
        for (all, 0..) |sg, i| {
            if (i == 2 and comp_v == null) continue;
            segs_b[ns] = sg;
            ns += 1;
        }
        const segs = segs_b[0..ns];
        const used = app_ + wired + comp;
        const pct = 100 * used / mt;
        var vb: [16]u8 = undefined;
        const value = std.fmt.bufPrint(&vb, "{d:3.0}%", .{pct}) catch "";
        const vw = @max(4, ulen(value));
        const need = 4 + 1 + 1 + vw + 1 + rw;
        const bw = if (p.w > need + 4) p.w - need else 4;
        _ = p.txt(0, "RAM", Style.bold_);
        var x: usize = 5;
        var acc: f64 = 0;
        var drawn: usize = 0;
        for (segs) |sg| {
            acc += sg.v;
            const upto: usize = @intFromFloat(@round(std.math.clamp(acc / mt, 0, 1) * @as(f64, @floatFromInt(bw))));
            if (upto > drawn) {
                p.rep(x + drawn, 0x2588, upto - drawn, sg.st);
                drawn = upto;
            }
        }
        if (bw > drawn) p.rep(x + drawn, 0x2591, bw - drawn, Style.dim_);
        x += bw + 1;
        x += vw - ulen(value);
        x += p.txt(x, value, pctColor(pct));
        x += 1;
        const rl = ulen(right);
        if (rw > rl) x += rw - rl;
        _ = p.txt(x, right, Style.plain);
        p.nl();
        // legend: ■app ■wired ■comp ■cache free (trailing items dropped when narrow)
        var lx: usize = 4;
        for (segs) |sg| {
            var hb: [16]u8 = undefined;
            var tb: [32]u8 = undefined;
            const t = std.fmt.bufPrint(&tb, "{s} {s}", .{ sg.name, human(&hb, sg.v * 1048576, "") }) catch continue;
            if (lx > 5) lx += 1;
            if (lx + 1 + ulen(t) > p.w) break;
            lx += p.txt(lx, "■", sg.st);
            lx += p.txt(lx, t, Style.dim_);
            lx += 1;
        } else {
            var hb: [16]u8 = undefined;
            var tb: [32]u8 = undefined;
            const t = std.fmt.bufPrint(&tb, "free {s}", .{human(&hb, free * 1048576, "")}) catch "";
            if (lx > 5) lx += 1;
            if (lx + ulen(t) <= p.w) _ = p.txt(lx, t, Style.dim_);
        }
        p.nl();
    }

    /// LABEL ████░░░ 42% right   (bar fills the width left over).
    fn barLine(p: *P, label: []const u8, pct: ?f64, right: []const u8, rw: usize, value_in: ?[]const u8, lw: usize) void {
        var vb: [16]u8 = undefined;
        const value = value_in orelse if (pct) |v| (std.fmt.bufPrint(&vb, "{d:3.0}%", .{v}) catch "") else " n/a";
        const vw = @max(4, ulen(value));
        const need = lw + 1 + 1 + vw + 1 + rw;
        const bw = if (p.w > need + 4) p.w - need else 4;
        _ = p.txt(0, label, Style.bold_);
        var x = lw + 1;
        bar(p, x, pct, bw);
        x += bw + 1;
        x += vw - ulen(value);
        x += p.txt(x, value, pctColor(pct));
        x += 1;
        const rl = ulen(right);
        if (rw > rl) x += rw - rl;
        _ = p.txt(x, right, Style.plain);
        p.nl();
    }

    /// Multi-row block graph of the last w values, h rows tall.
    fn graph(p: *P, src: anytype, h: usize, top: f64, tint: ?Style) void {
        const w = p.w;
        var r: usize = h;
        while (r > 0) {
            r -= 1;
            if (!p.dry) {
                for (0..w) |i| {
                    const v = src.at(w, i);
                    var lv: usize = 0;
                    if (v) |x| {
                        const frac = if (top > 0) @max(0, @as(f64, x)) / top else 0;
                        lv = @intFromFloat(@round(@min(1.0, frac) * @as(f64, @floatFromInt(h * 8))));
                        if (x > 0 and lv == 0) lv = 1;
                    }
                    const cell = if (lv > r * 8) @min(8, lv - r * 8) else 0;
                    if (cell > 0) {
                        const st = tint orelse (if (top == 100) pctColor(if (v) |x| @as(f64, x) else null) else Style.dim_);
                        p.put(i, blocks[cell], st);
                    } else if (r == 0) {
                        p.put(i, 0x2581, Style.dim_);
                    }
                }
            }
            p.nl();
        }
    }

    const ZSrc = struct {
        v: []const f32,
        pub fn at(z: ZSrc, n: usize, i: usize) ?f32 {
            const len = z.v.len;
            if (n > len) {
                if (i < n - len) return null;
                return z.at(len, i - (n - len));
            }
            const x = z.v[len - n + i];
            return if (std.math.isNan(x)) null else x;
        }
        fn max(z: ZSrc, n: usize) f32 {
            var m: f32 = 0;
            const k = @min(n, z.v.len);
            for (z.v[z.v.len - k ..]) |x| if (!std.math.isNan(x)) {
                m = @max(m, x);
            };
            return m;
        }
    };

    pub fn zoomed(app: *App) bool {
        return app.mode != .live and app.z.n > 0;
    }

    /// Narrow layouts: per-core percentages only, as compact numbers that
    /// wrap ("51 50 │ 72 53 ..."), with the E|P separator before core `brk`.
    fn coreNumbers(p: *P, cores: []const f64, brk: ?usize) void {
        var x: usize = 0;
        for (cores, 0..) |v, i| {
            var nb: [8]u8 = undefined;
            const pct: u32 = @intFromFloat(@round(std.math.clamp(v, 0, 100)));
            const t = std.fmt.bufPrint(&nb, "{d}", .{pct}) catch "";
            const sep = brk != null and brk.? == i and i > 0;
            const need = (if (x > 0) @as(usize, 1) else 0) + (if (sep) @as(usize, 2) else 0) + t.len;
            if (x > 0 and x + need > p.w) {
                p.nl();
                x = 0;
            }
            if (x > 0) x += 1;
            if (sep) {
                p.put(x, 0x2502, Style.dim_);
                x += 2;
            }
            x += p.txt(x, t, pctColor(v));
        }
        p.nl();
    }

    fn coreStrip(p: *P, cores: []const f64, h: usize, groups: ?[2]usize) void {
        const n = cores.len;
        if (n == 0) return;
        const w = p.w;
        const gap: usize = if (2 * n - 1 <= w) 1 else 0;
        const room = w - (if (groups != null) @as(usize, 1) else 0);
        const cw = std.math.clamp((room + gap) / n -| gap, 1, 5);
        const per_line = @max(1, (w + gap) / (cw + gap));
        var brk: ?usize = null;
        if (groups) |g| if (gap == 1 and n * (cw + gap) + 1 <= w) {
            brk = g[0];
        };
        var start: usize = 0;
        while (start < n) : (start += per_line) {
            const chunk = cores[start..@min(n, start + per_line)];
            var r: usize = h;
            while (r > 0) {
                r -= 1;
                var x: usize = 0;
                for (chunk, 0..) |v, i| {
                    if (brk) |b| if (start + i == b) {
                        p.put(x, 0x2502, Style.dim_);
                        x += 1;
                    };
                    var lv: usize = @intFromFloat(@round(std.math.clamp(v, 0, 100) / 100 * @as(f64, @floatFromInt(h * 8))));
                    if (v >= 1 and lv == 0) lv = 1;
                    const cell = if (lv > r * 8) @min(8, lv - r * 8) else 0;
                    if (cell > 0) p.rep(x, blocks[cell], cw, pctColor(v)) else if (r == 0) p.rep(x, 0x2581, cw, Style.dim_);
                    x += cw;
                    if (gap == 1 and i < chunk.len - 1) x += 1;
                }
                p.nl();
            }
            // per-core percentage under each column (needs 2+ cells per core)
            if (cw >= 2) {
                var x: usize = 0;
                for (chunk, 0..) |v, i| {
                    if (brk) |b| if (start + i == b) {
                        p.put(x, 0x2502, Style.dim_);
                        x += 1;
                    };
                    const pct: u32 = @intFromFloat(@round(std.math.clamp(v, 0, 100)));
                    var nb: [8]u8 = undefined;
                    const txt = if (cw >= 4)
                        std.fmt.bufPrint(&nb, "{d}%", .{pct}) catch ""
                    else
                        std.fmt.bufPrint(&nb, "{d}", .{@min(pct, @as(u32, if (cw >= 3) 100 else 99))}) catch "";
                    const pad = cw -| txt.len;
                    _ = p.txt(x + pad, txt, pctColor(v));
                    x += cw;
                    if (gap == 1 and i < chunk.len - 1) x += 1;
                }
                p.nl();
            }
        }
    }

    fn panels(app: *App, p0: P, gh: usize, heights: []usize) usize {
        var n: usize = 0;
        var i: usize = 0;
        while (i < 2 + max_gpus + 3) : (i += 1) {
            const h = app.panel(i, p0, gh);
            if (h == null) continue;
            heights[n] = h.?;
            n += 1;
        }
        return n;
    }

    /// Draw panel `idx` (cpu, gpus, power, network, disk); null if absent.
    /// Panel indices are compacted: the k-th existing panel.
    fn panel(app: *App, k: usize, p0: P, gh: usize) ?usize {
        var gd: [max_gpus]GpuDesc = undefined;
        const ng = app.gpus(&gd);
        var p = p0;
        // map compact index -> kind
        if (k == 0) {
            app.cpuPanel(&p, gh);
        } else if (k <= ng) {
            app.gpuPanel(&p, gh, gd[k - 1], k - 1);
        } else if (k == ng + 1) {
            app.powerPanel(&p, gh);
        } else if (k == ng + 2) {
            app.netPanel(&p, gh);
        } else if (k == ng + 3) {
            if (!app.diskPanel(&p)) return null;
        } else return null;
        return p.lines;
    }

    fn rightWidth(w: usize) usize {
        return std.math.clamp(w / 3, 6, 13);
    }

    fn cpuPanel(app: *App, p: *P, gh: usize) void {
        const d = &app.dir;
        section(p, app.cpuModel());
        const rw = rightWidth(p.w);
        var tb: [16]u8 = undefined;
        const temp: []const u8 = if (d.get("t.cpu")) |t| std.fmt.bufPrint(&tb, "{d:.0}°C", .{t}) catch "" else "";
        const cpu = if (app.zoomed()) lastZ(app.z.cpu[0..app.z.n]) else d.get("cpu");
        barLine(p, "CPU", cpu, temp, rw, null, 4);
        if (gh > 0) {
            if (app.zoomed()) graph(p, ZSrc{ .v = app.z.cpu[0..app.z.n] }, gh, 100, null) else graph(p, &app.h_cpu, gh, 100, null);
        }
        var cores_buf: [256]f64 = undefined;
        var nc: usize = 0;
        while (nc < cores_buf.len) : (nc += 1) {
            var nb: [16]u8 = undefined;
            const v = d.get(std.fmt.bufPrint(&nb, "c.{d}", .{nc}) catch break) orelse {
                if (d.map.get(std.fmt.bufPrint(&nb, "c.{d}", .{nc}) catch break) == null) break;
                cores_buf[nc] = 0;
                continue;
            };
            cores_buf[nc] = v;
        }
        if (nc > 0) {
            const ch: usize = if (gh == 0) 1 else if (gh <= 4) 2 else 3;
            var groups: ?[2]usize = null;
            // cores.e comes from the daemon: never more than the cores shown
            if (app.info.num("cores.e")) |e| {
                const ne = sys.clampUsize(e, nc);
                groups = .{ ne, nc - ne };
            }
            if (app.narrow) coreNumbers(p, cores_buf[0..nc], if (groups) |g| g[0] else null) else coreStrip(p, cores_buf[0..nc], ch, groups);
            var top: usize = 0;
            var hot: usize = 0;
            for (cores_buf[0..nc], 0..) |v, i| {
                if (v > cores_buf[top]) top = i;
                if (v >= 90) hot += 1;
            }
            var lb: [160]u8 = undefined;
            var eb: [48]u8 = undefined;
            var detail: []const u8 = "";
            if (d.get("cpu.e")) |e| if (d.get("cpu.p")) |pp| {
                detail = std.fmt.bufPrint(&eb, "E {d:.0}%  P {d:.0}%  ·  ", .{ e, pp }) catch "";
            };
            const line = if (hot > 0)
                std.fmt.bufPrint(&lb, "{s}max c{d} {d:.0}%  ·  {d} of {d} ≥90%", .{ detail, top, cores_buf[top], hot, nc }) catch ""
            else
                std.fmt.bufPrint(&lb, "{s}max c{d} {d:.0}%  ·  {d} cores", .{ detail, top, cores_buf[top], nc }) catch "";
            _ = p.txt(0, line, Style.dim_);
            p.nl();
        }
        // RAM / swap (MiB series)
        if (d.get("mem.total")) |mt| {
            const mu = d.get("mem.used") orelse 0;
            var b1: [16]u8 = undefined;
            var b2: [16]u8 = undefined;
            var rb: [40]u8 = undefined;
            const right = std.fmt.bufPrint(&rb, "{s}/{s}", .{ human(&b1, mu * 1048576, ""), human(&b2, mt * 1048576, "") }) catch "";
            if (d.get("mem.app") != null and mt > 0) {
                ramStacked(p, d, mt, right, rw, std.mem.eql(u8, app.info.get("os") orelse "", "linux"));
            } else barLine(p, "RAM", if (mt > 0) 100 * mu / mt else null, right, rw, null, 4);
            if (gh > 0) {
                const rh = @max(1, gh / 2);
                if (app.zoomed()) graph(p, ZSrc{ .v = app.z.ram[0..app.z.n] }, rh, 100, null) else graph(p, &app.h_ram, rh, 100, null);
            }
        }
        if (d.get("swap.total")) |st| if (st > 0) {
            const su = d.get("swap.used") orelse 0;
            var b1: [16]u8 = undefined;
            var b2: [16]u8 = undefined;
            var rb: [40]u8 = undefined;
            const right = std.fmt.bufPrint(&rb, "{s}/{s}", .{ human(&b1, su * 1048576, ""), human(&b2, st * 1048576, "") }) catch "";
            barLine(p, "SWAP", 100 * su / st, right, rw, null, 4);
        };
        if (d.get("psi.mem")) |pm| if (pm >= 1) {
            var lb: [96]u8 = undefined;
            _ = p.txt(0, std.fmt.bufPrint(&lb, "memory pressure {d:.0}% stalled  io {d:.0}%", .{ pm, d.get("psi.io") orelse 0 }) catch "", Style.fgc(.yellow));
            p.nl();
        };
    }

    pub fn lastZ(v: []const f32) ?f64 {
        var i = v.len;
        while (i > 0) {
            i -= 1;
            if (!std.math.isNan(v[i])) return v[i];
        }
        return null;
    }

    fn gpuPanel(app: *App, p: *P, gh: usize, g: GpuDesc, gi: usize) void {
        const d = &app.dir;
        const pre = g.prefix[0..g.plen];
        section(p, if (privacy >= 2) "GPU" else g.name);
        const rw = rightWidth(p.w);
        var kb: [32]u8 = undefined;
        var tb: [16]u8 = undefined;
        const tkey = if (g.kind == .amd) "t.agpu" else std.fmt.bufPrint(&kb, "{s}.t", .{pre}) catch "";
        const temp: []const u8 = if (d.get(tkey)) |t| std.fmt.bufPrint(&tb, "{d:.0}°C", .{t}) catch "" else "";
        var ub: [32]u8 = undefined;
        const util = if (app.zoomed()) lastZ(app.z.gpu[gi][0..app.z.n]) else d.get(std.fmt.bufPrint(&ub, "{s}.u", .{pre}) catch "");
        barLine(p, "GPU", util, temp, rw, null, 4);
        if (gh > 0) {
            if (app.zoomed()) graph(p, ZSrc{ .v = app.z.gpu[gi][0..app.z.n] }, gh, 100, null) else graph(p, &app.h_gpu[gi], gh, 100, null);
        }
        const mems = switch (g.kind) {
            .nvidia => [_][3][]const u8{ .{ "VRAM", "mem", "memt" }, .{ "", "", "" } },
            .amd => [_][3][]const u8{ .{ "VRAM", "vram", "vramt" }, .{ "SHRD", "gtt", "gttt" } },
            .apple => [_][3][]const u8{ .{ "GMEM", "mem", "memt" }, .{ "", "", "" } },
        };
        for (mems) |m| {
            if (m[0].len == 0) continue;
            var k1: [32]u8 = undefined;
            var k2: [32]u8 = undefined;
            const used = d.get(std.fmt.bufPrint(&k1, "{s}.{s}", .{ pre, m[1] }) catch continue) orelse continue;
            const total = d.get(std.fmt.bufPrint(&k2, "{s}.{s}", .{ pre, m[2] }) catch continue) orelse continue;
            if (total <= 0) continue;
            var b1: [16]u8 = undefined;
            var b2: [16]u8 = undefined;
            var rb: [40]u8 = undefined;
            const right = std.fmt.bufPrint(&rb, "{s}/{s}", .{ human(&b1, used * 1048576, ""), human(&b2, total * 1048576, "") }) catch "";
            barLine(p, m[0], 100 * used / total, right, rw, null, 4);
        }
        if (g.kind == .nvidia) {
            var k1: [32]u8 = undefined;
            var k2: [32]u8 = undefined;
            var lb: [96]u8 = undefined;
            const sm = d.get(std.fmt.bufPrint(&k1, "{s}.sm", .{pre}) catch "");
            const thr = d.get(std.fmt.bufPrint(&k2, "{s}.thr", .{pre}) catch "");
            if (sm) |clk| {
                const t: u32 = if (thr) |x| @intCast(sys.clampUsize(x, std.math.maxInt(u32))) else 0;
                const why: []const u8 = if (t & 0x20 != 0 or t & 0x40 != 0) "  thermal throttle" else if (t & 0x4 != 0) "  power cap" else "";
                _ = p.txt(0, std.fmt.bufPrint(&lb, "{d:.0} MHz{s}", .{ clk, why }) catch "", if (why.len > 0) Style.fgc(.yellow) else Style.dim_);
                p.nl();
            }
        }
    }

    fn powerPanel(app: *App, p: *P, gh: usize) void {
        const pw = app.power(&app.dir);
        section(p, "Power");
        var x = p.txt(0, "↯ ", Style.fgc(.yellow));
        var wb: [16]u8 = undefined;
        var lb: [96]u8 = undefined;
        if (pw.total) |t| {
            x += p.txt(x, wattsStr(&wb, t), Style.bold_);
            x += p.txt(x, std.fmt.bufPrint(&lb, " total · {s}", .{pw.label}) catch "", Style.dim_);
        } else x += p.txt(x, "total n/a", Style.dim_);
        // extras (right aligned)
        var eb: [96]u8 = undefined;
        var extra: []const u8 = "";
        if (app.dir.get("batt")) |b| {
            const ac = app.dir.get("ac") orelse 0;
            extra = std.fmt.bufPrint(&eb, "batt {d:.0}%{s}", .{ b, if (ac > 0) " AC" else "" }) catch "";
        }
        if (extra.len > 0 and x + 2 + ulen(extra) <= p.w) _ = p.txt(p.w - ulen(extra), extra, Style.dim_);
        p.nl();
        if (gh > 0) {
            if (app.zoomed()) {
                const z = ZSrc{ .v = app.z.watts[0..app.z.n] };
                graph(p, z, @max(1, gh / 2), @max(z.max(p.w), 1), Style.fgc(.yellow));
            } else if (app.h_watts.max(p.w) > 0) {
                var limits: f64 = 0;
                for (pw.parts[0..pw.n]) |pt| limits += pt.limit orelse 0;
                graph(p, &app.h_watts, @max(1, gh / 2), @max(@max(app.h_watts.max(p.w), limits), 1), Style.fgc(.yellow));
            }
        }
        var ref: f64 = pw.total orelse 1;
        var lw: usize = 4;
        for (pw.parts[0..pw.n]) |pt| {
            ref = @max(ref, pt.w orelse 0);
            lw = @max(lw, pt.label.len);
        }
        const rw = rightWidth(p.w);
        for (pw.parts[0..pw.n]) |pt| {
            const w = pt.w orelse {
                barLine(p, pt.label, null, "", rw, "n/a", lw);
                continue;
            };
            var rb: [32]u8 = undefined;
            var vb: [16]u8 = undefined;
            const right = if (pt.limit) |l| std.fmt.bufPrint(&rb, "of {d:.0}W", .{l}) catch "" else if (pw.total != null) std.fmt.bufPrint(&rb, "{d:.0}% of total", .{100 * w / ref}) catch "" else "";
            barLine(p, pt.label, 100 * w / (pt.limit orelse ref), right, rw, wattsStr(&vb, w), lw);
        }
        // cost line
        if (app.info.num("price_per_kwh")) |price| {
            const cur = app.info.get("currency") orelse "$";
            var cb: [128]u8 = undefined;
            if (app.zoomed()) {
                const line = std.fmt.bufPrint(&cb, "{s} window: {d:.2} kWh = {s}{d:.2} ({s}{d:.2}/kWh)", .{ mode_name[@intFromEnum(app.mode)], app.z.kwh, cur, app.z.kwh * price, cur, price }) catch "";
                _ = p.txt(0, line, Style.dim_);
                p.nl();
            } else if (pw.total) |t| {
                const wall_known = std.mem.eql(u8, pw.label, "whole Mac");
                const base = app.info.num("baseline_watts") orelse 30;
                const eff = app.info.num("psu_efficiency") orelse 0.9;
                const wall = if (app.dir.get("p.wall")) |pl| pl else if (wall_known) t else (t + base) / eff;
                const line = std.fmt.bufPrint(&cb, "{s}{d:.3}/h · {s}{d:.2}/day at {s}{d:.0}W{s}", .{ cur, wall / 1000 * price, cur, wall * 24 / 1000 * price, if (app.dir.get("p.wall") != null or wall_known) "" else "≈", wall, if (app.dir.get("p.wall") != null) " wall" else if (wall_known) "" else " wall est." }) catch "";
                _ = p.txt(0, line, Style.dim_);
                p.nl();
            }
        }
        if (pw.note.len > 0) {
            _ = p.txt(0, pw.note, Style.dim_);
            p.nl();
        }
    }

    /// Disks: read/write rates and busy % per physical disk, then space per
    /// filesystem. Returns false when the host reports neither.
    fn diskPanel(app: *App, p: *P) bool {
        const d = &app.dir;
        var any = false;
        for (d.names) |name| if (std.mem.startsWith(u8, name, "d.") or std.mem.startsWith(u8, name, "fs.")) {
            any = true;
            break;
        };
        if (!any) return false;
        section(p, "Disk");
        const rw = rightWidth(p.w);
        // I/O, busiest first is overkill: keep the kernel's order, skip idle
        // disks that have never shown activity in this view.
        var lw: usize = 4;
        for (d.names) |name| if (std.mem.startsWith(u8, name, "d.") and std.mem.endsWith(u8, name, ".u")) {
            lw = @max(lw, @min(ulen(name) -| 4, 10));
        };
        var disk_i: usize = 0;
        for (d.names) |name| {
            if (!std.mem.startsWith(u8, name, "d.") or !std.mem.endsWith(u8, name, ".u") or name.len < 4) continue;
            const dn = name[2 .. name.len - 2];
            var kb: [64]u8 = undefined;
            const r = d.get(std.fmt.bufPrint(&kb, "d.{s}.r", .{dn}) catch continue) orelse 0;
            const w = d.get(std.fmt.bufPrint(&kb, "d.{s}.w", .{dn}) catch continue) orelse 0;
            const u = d.get(name);
            var b1: [16]u8 = undefined;
            var b2: [16]u8 = undefined;
            var rb: [48]u8 = undefined;
            const right = std.fmt.bufPrint(&rb, "▼{s} ▲{s}", .{ human(&b1, r * 1024, ""), human(&b2, w * 1024, "") }) catch "";
            disk_i += 1;
            var mb: [16]u8 = undefined;
            const shown = masked(&mb, 2, "disk", disk_i, dn);
            barLine(p, ucut(shown, lw), u, right, @max(rw, ulen(right)), null, lw);
        }
        var vol_i: usize = 0;
        // space
        for (d.names) |name| {
            if (!std.mem.startsWith(u8, name, "fs.") or !std.mem.endsWith(u8, name, ".size") or name.len < 8) continue;
            const lbl = name[3 .. name.len - 5];
            var kb: [64]u8 = undefined;
            const size = d.get(name) orelse continue;
            const used = d.get(std.fmt.bufPrint(&kb, "fs.{s}.used", .{lbl}) catch continue) orelse continue;
            var b1: [16]u8 = undefined;
            var b2: [16]u8 = undefined;
            var rb: [40]u8 = undefined;
            const right = std.fmt.bufPrint(&rb, "{s}/{s}", .{ human(&b1, used * 1048576, ""), human(&b2, size * 1048576, "") }) catch "";
            vol_i += 1;
            var vb: [16]u8 = undefined;
            const vl = masked(&vb, 2, "vol", vol_i, lbl);
            barLine(p, ucut(vl, lw), if (size > 0) 100 * used / size else null, right, @max(rw, ulen(right)), null, lw);
        }
        return true;
    }

    fn netPanel(app: *App, p: *P, gh: usize) void {
        section(p, "Network");
        const d = app.derive(&app.dir);
        var b1: [24]u8 = undefined;
        var b2: [24]u8 = undefined;
        const half = p.w / 2;
        var x = p.txt(0, "▼ ", Style.fgc(.cyan));
        _ = p.txt(x, human(&b1, d.rx orelse 0, "/s"), Style.bold_);
        x = half;
        x += p.txt(x, "▲ ", Style.fgc(.magenta));
        _ = p.txt(x, human(&b2, d.tx orelse 0, "/s"), Style.bold_);
        p.nl();
        const nh: usize = if (gh > 0) @max(1, gh / 2) else 1;
        var top: f64 = 1;
        if (app.zoomed()) {
            const zr = ZSrc{ .v = app.z.rx[0..app.z.n] };
            const zt = ZSrc{ .v = app.z.tx[0..app.z.n] };
            top = @max(1, @max(zr.max(p.w), zt.max(p.w)));
            graph(p, zr, nh, top, Style.fgc(.cyan));
            graph(p, zt, nh, top, Style.fgc(.magenta));
        } else {
            top = @max(1, @max(app.h_rx.max(p.w), app.h_tx.max(p.w)));
            graph(p, &app.h_rx, nh, top, Style.fgc(.cyan));
            graph(p, &app.h_tx, nh, top, Style.fgc(.magenta));
        }
        var lb: [96]u8 = undefined;
        var pb: [24]u8 = undefined;
        var line: []const u8 = std.fmt.bufPrint(&lb, "peak {s}", .{human(&pb, top, "/s")}) catch "";
        // tailscale separately
        var ts_rx: ?f64 = null;
        var ts_tx: ?f64 = null;
        for (app.dir.names) |name| {
            if (!std.mem.startsWith(u8, name, "n.") or name.len < 6) continue;
            if (!std.mem.eql(u8, app.ifaceKind(name[2 .. name.len - 3]), "tailscale")) continue;
            if (std.mem.endsWith(u8, name, ".rx")) ts_rx = (ts_rx orelse 0) + (app.dir.get(name) orelse 0) * 1024;
            if (std.mem.endsWith(u8, name, ".tx")) ts_tx = (ts_tx orelse 0) + (app.dir.get(name) orelse 0) * 1024;
        }
        var lb2: [128]u8 = undefined;
        if (ts_rx != null or ts_tx != null) {
            var t1: [24]u8 = undefined;
            var t2: [24]u8 = undefined;
            line = std.fmt.bufPrint(&lb2, "{s}  ·  {s} ▼{s} ▲{s}", .{ line, vpnLabel(), human(&t1, ts_rx orelse 0, "/s"), human(&t2, ts_tx orelse 0, "/s") }) catch line;
        }
        if (app.zoomed()) {
            var lb3: [160]u8 = undefined;
            var tb1: [24]u8 = undefined;
            var tb2: [24]u8 = undefined;
            line = std.fmt.bufPrint(&lb3, "{s}  ·  {s} → {s} ({s})", .{ line, sys.fmtLocal(&tb1, app.z.start)[5..], sys.fmtLocal(&tb2, app.z.end)[5..], app.z.tier[0..app.z.tier_len] }) catch line;
        }
        _ = p.txt(0, line, Style.dim_);
        p.nl();
    }
};

const key_pend_max = 32;
/// bytes per read of the terminal (a burst of wheel reports is ~16 each)
const read_max = 1024;
/// lines a wheel step (or a phone swipe's step) scrolls the host view
const wheel_lines = 3;
/// a lone ESC and the read after it are one sequence within this time
const esc_join_ns = 50 * std.time.ns_per_ms;

pub const Key = union(enum) {
    byte: u8,
    /// ESC [ params final
    csi: struct { params: []const u8, final: u8 },
    /// ESC O final (F1-F4, application-mode arrows)
    ss3: u8,
    /// a mouse report (SGR ESC [ < b ; x ; y M/m, or legacy ESC [ M b x y)
    mouse: Mouse,
    /// alt+key, a lone ESC, a malformed sequence: skipped
    ignored,
    /// ESC [ or ESC O whose end is not in this read
    incomplete,
};

/// A mouse report. Coordinates are 0-based cells; wheel events (and the
/// swipes of phone terminals, which arrive as wheel events) have no release.
pub const Mouse = struct {
    ev: Ev,
    /// 0 left, 1 middle, 2 right (press, release, drag)
    button: u8 = 0,
    x: usize,
    y: usize,

    pub const Ev = enum { press, release, drag, move, wheel_up, wheel_down, other };

    /// From the button byte (`cb`, already minus 32 in legacy reports),
    /// 1-based coordinates and, for SGR, whether the final was 'm'.
    pub fn decode(cb: u32, x1: usize, y1: usize, released: bool) Mouse {
        const x = x1 -| 1;
        const y = y1 -| 1;
        const btn: u8 = @intCast(cb & 3);
        if (cb & 64 != 0 and cb & 128 == 0) {
            const ev: Ev = switch (btn) {
                0 => .wheel_up,
                1 => .wheel_down,
                else => .other, // horizontal wheel
            };
            return .{ .ev = ev, .x = x, .y = y };
        }
        if (cb & 128 != 0) return .{ .ev = .other, .x = x, .y = y }; // buttons 8-11
        if (cb & 32 != 0) return .{ .ev = if (btn == 3) .move else .drag, .button = btn, .x = x, .y = y };
        if (released) return .{ .ev = .release, .button = btn, .x = x, .y = y };
        // legacy reports say "released" with button 3, not which one
        if (btn == 3) return .{ .ev = .release, .button = 0, .x = x, .y = y };
        return .{ .ev = .press, .button = btn, .x = x, .y = y };
    }
};

/// "<b;x;y" with final M (press, drag, wheel) or m (release).
fn parseSgrMouse(params: []const u8, final: u8) ?Mouse {
    if (params.len < 2 or params[0] != '<') return null;
    var it = std.mem.splitScalar(u8, params[1..], ';');
    var v: [3]u32 = undefined;
    for (&v) |*x| x.* = std.fmt.parseInt(u32, it.next() orelse return null, 10) catch return null;
    if (it.next() != null) return null;
    return Mouse.decode(v[0], v[1], v[2], final == 'm');
}

/// The next key in `b` (non-empty) and its length in bytes. Complete CSI
/// and SS3 sequences are one key, so F2 (ESC O Q) is not ESC, O, Q; mouse
/// reports are one key, so their coordinates are never read as keys.
pub fn parseKey(b: []const u8) struct { key: Key, len: usize } {
    if (b[0] != 0x1b) return .{ .key = .{ .byte = b[0] }, .len = 1 };
    if (b.len == 1) return .{ .key = .ignored, .len = 1 };
    switch (b[1]) {
        '[' => {
            // legacy (X10) mouse: ESC [ M and three bytes, each value + 32
            if (b.len >= 3 and b[2] == 'M') {
                if (b.len < 6) return .{ .key = .incomplete, .len = b.len };
                if (b[3] < 32 or b[4] <= 32 or b[5] <= 32) return .{ .key = .ignored, .len = 6 };
                return .{ .key = .{ .mouse = Mouse.decode(b[3] - 32, b[4] - 32, b[5] - 32, false) }, .len = 6 };
            }
            var i: usize = 2;
            while (i < b.len and b[i] >= 0x30 and b[i] <= 0x3f) i += 1; // parameters
            const pend = i;
            while (i < b.len and b[i] >= 0x20 and b[i] <= 0x2f) i += 1; // intermediates
            if (i == b.len) return .{ .key = .incomplete, .len = b.len };
            if (b[i] >= 0x40 and b[i] <= 0x7e) {
                const params = b[2..pend];
                if (params.len > 0 and params[0] == '<' and (b[i] == 'M' or b[i] == 'm')) {
                    // a malformed report is dropped whole, never typed
                    if (parseSgrMouse(params, b[i])) |m| return .{ .key = .{ .mouse = m }, .len = i + 1 };
                    return .{ .key = .ignored, .len = i + 1 };
                }
                return .{ .key = .{ .csi = .{ .params = params, .final = b[i] } }, .len = i + 1 };
            }
            return .{ .key = .ignored, .len = i }; // broken: drop what was read
        },
        'O' => {
            var i: usize = 2;
            while (i < b.len and (std.ascii.isDigit(b[i]) or b[i] == ';')) i += 1; // modifiers
            if (i == b.len) return .{ .key = .incomplete, .len = b.len };
            if (b[i] >= 0x40 and b[i] <= 0x7e) return .{ .key = .{ .ss3 = if (i == 2) b[i] else 0 }, .len = i + 1 };
            return .{ .key = .ignored, .len = i };
        },
        // ESC ESC [ C (alt+arrow): the second ESC starts the sequence
        0x1b => return .{ .key = .ignored, .len = 1 },
        else => return .{ .key = .ignored, .len = 2 }, // alt+key
    }
}

var quit_flag: bool = false;
var wake_sock: sys.Sock = sys.invalid_sock;
/// the terminal set up by run (restored by the signal and panic paths)
var active_term: ?*term.Term = null;
/// set on SIGCONT: repaint every cell
var redraw_all: bool = false;

fn onWinCtrl(_: u32) callconv(.winapi) i32 {
    quit_flag = true;
    if (comptime sys.is_windows) {
        if (sys.isValidSock(wake_sock)) _ = sys.sockWriteRaw(wake_sock, "x");
    }
    return 1;
}

const unix_sig = if (!sys.is_windows) struct {
    fn onWinch(sig: c.SIG) callconv(.c) void {
        if (sig != c.SIG.WINCH) quit_flag = true; // TERM, INT, HUP, QUIT
        if (wake_sock >= 0) _ = c.write(wake_sock, "x", 1);
    }

    /// ^Z: give the terminal back (mouse reporting off, main screen, the
    /// saved mode), stop as the default action would, and take it again on fg.
    /// When the stop is discarded (an orphaned process group: vitals run as the
    /// terminal's own command) the terminal is taken back at once.
    fn onTstp(_: c.SIG) callconv(.c) void {
        if (active_term) |t| t.leave();
        var act = std.mem.zeroes(c.Sigaction);
        act.handler = .{ .handler = c.SIG.DFL };
        _ = c.sigaction(c.SIG.TSTP, &act, null);
        var set = std.posix.sigemptyset();
        std.posix.sigaddset(&set, c.SIG.TSTP);
        _ = c.sigprocmask(c.SIG.UNBLOCK, &set, null);
        _ = c.raise(c.SIG.TSTP); // stops here until fg
        act.handler = .{ .handler = onTstp };
        _ = c.sigaction(c.SIG.TSTP, &act, null);
        retake();
    }

    /// fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
    /// terminal again if it was given back.
    fn onCont(_: c.SIG) callconv(.c) void {
        retake();
    }

    fn retake() void {
        if (active_term) |t| if (!t.active) t.enterTty(sys.isTty(t.outFd()));
        redraw_all = true;
        if (wake_sock >= 0) _ = c.write(wake_sock, "x", 1);
    }

    /// A crash: restore the terminal, then die of the same signal.
    fn onCrash(sig: c.SIG) callconv(.c) void {
        emergencyRestore();
        var dfl = std.mem.zeroes(c.Sigaction);
        dfl.handler = .{ .handler = c.SIG.DFL };
        _ = c.sigaction(sig, &dfl, null);
        _ = c.raise(sig);
    }
} else struct {};

/// Leave the TUI's terminal modes (mouse reporting first) from a signal
/// or panic path; nothing when the TUI is not running.
pub fn emergencyRestore() void {
    if (active_term) |t| t.leave();
}

fn installSignals() void {
    if (comptime sys.is_windows) {
        _ = sys.win.SetConsoleCtrlHandler(onWinCtrl, 1);
    } else {
        var act = std.mem.zeroes(c.Sigaction);
        act.handler = .{ .handler = unix_sig.onWinch };
        for ([_]c.SIG{ c.SIG.WINCH, c.SIG.TERM, c.SIG.INT, c.SIG.HUP, c.SIG.QUIT }) |sg| _ = c.sigaction(sg, &act, null);
        act.handler = .{ .handler = unix_sig.onTstp };
        _ = c.sigaction(c.SIG.TSTP, &act, null);
        act.handler = .{ .handler = unix_sig.onCont };
        _ = c.sigaction(c.SIG.CONT, &act, null);
        act.handler = .{ .handler = unix_sig.onCrash };
        for ([_]c.SIG{ c.SIG.SEGV, c.SIG.BUS, c.SIG.ILL, c.SIG.FPE, c.SIG.ABRT }) |sg| _ = c.sigaction(sg, &act, null);
    }
}

/// `WxH` for --dump: at most 900x1000 (a row, up to 4 bytes and a 64-byte
/// SGR per cell, must fit the line buffer); 0x0 is an empty frame.
pub fn parseDumpSize(spec: []const u8) ?[2]usize {
    const x = std.mem.indexOfScalar(u8, spec, 'x') orelse return null;
    const w = std.fmt.parseInt(usize, spec[0..x], 10) catch return null;
    const h = std.fmt.parseInt(usize, spec[x + 1 ..], 10) catch return null;
    if (w > 900 or h > 1000) return null;
    return .{ w, h };
}

test "parseDumpSize" {
    try std.testing.expectEqual(@as(?[2]usize, .{ 120, 40 }), parseDumpSize("120x40"));
    try std.testing.expectEqual(@as(?[2]usize, .{ 0, 0 }), parseDumpSize("0x0"));
    for ([_][]const u8{ "x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001" }) |b| try std.testing.expectEqual(@as(?[2]usize, null), parseDumpSize(b));
}

/// Render frames as plain text (testing/screenshots): `vitals --dump 120x40`.
fn dump(app: *App, spec: []const u8, frames: usize) !void {
    const w, const h = parseDumpSize(spec) orelse return error.BadSize;
    try app.scr.resize(w, h);
    if (!app.show_fleet) app.connectHost();
    var out = sys.Out{};
    defer out.flush();
    for (0..frames) |_| {
        // fleet: one live frame from every host, at most 3 s
        if (app.show_fleet) if (app.fleet) |f| f.gather(3000);
        // gather ~2 samples
        const until = sys.monoNs() + 2500 * std.time.ns_per_ms;
        while (!app.show_fleet and sys.monoNs() < until) {
            if (app.local != null) {
                app.localSample();
                sys.sleepMs(app.interval_s * 1000);
            } else if (app.conn) |*cn| {
                if (app.show_jobs) app.jobs.maybeRequest(cn);
                _ = cn.fill(200) catch {};
                app.drainFrames();
            } else sys.sleepMs(50); // no daemon: wait out the window, do not spin
        }
        if (app.mode != .live) {
            app.refreshZoom(app.graphWidth());
            if (app.conn) |*cn| {
                const t_end = sys.monoNs() + 3000 * std.time.ns_per_ms;
                while (app.z.n == 0 and sys.monoNs() < t_end) {
                    _ = cn.fill(200) catch {};
                    app.drainFrames();
                }
            }
        }
        app.draw();
        // --scroll N: card rows (fleet) or page rows (host view) scrolled
        if (dump_scroll > 0) {
            if (app.show_fleet) {
                if (app.fleet) |f| f.scroll = dump_scroll;
            } else app.vscroll = dump_scroll;
            app.draw();
        }
        // --keys: keys pressed before the screenshot (o, sort keys, arrows,
        // mouse reports such as "\e[<65;10;5M" for a wheel step down)
        if (dump_keys) |ks| {
            var i: usize = 0;
            while (i < ks.len) {
                const n = parseKey(ks[i..]).len;
                _ = app.onKeys(ks[i .. i + n]);
                app.draw();
                i += n;
            }
        }
        // the process and sensors boxes ask once they are on screen
        if (!app.show_fleet and !app.show_jobs and (app.pv.want_procs or app.pv.want_sensors)) {
            if (app.local != null) {
                app.localPanels();
                if (app.pv.want_procs) {
                    sys.sleepMs(1000); // a second scan: rates
                    app.localPanels();
                }
            } else if (app.conn) |*cn| {
                app.pv.maybeRequest(cn, &app.info, app.interval_s);
                const t_end = sys.monoNs() + 4000 * std.time.ns_per_ms;
                while (sys.monoNs() < t_end and ((app.pv.want_procs and pbox.supportsProcs(&app.info) and (!app.pv.have_procs or app.pv.hdr.window == 0)) or (app.pv.want_sensors and pbox.supportsSensors(&app.info) and !app.pv.have_sensors))) {
                    const alive = cn.fill(200) catch true; // timeout: keep waiting
                    if (!alive) break;
                    app.drainFrames();
                    app.pv.maybeRequest(cn, &app.info, app.interval_s); // rates: a second answer
                }
            }
            app.draw();
        }
        for (0..h) |y| {
            var line: [65536]u8 = undefined;
            var n: usize = 0;
            var cur: ?u64 = null;
            for (0..w) |xx| {
                const cell = app.scr.back[y * w + xx];
                if (dump_ansi and (cur == null or cur.? != cell.st.bits())) {
                    term.Screen.sgr(&line, &n, cell.st);
                    cur = cell.st.bits();
                }
                n += std.unicode.utf8Encode(cell.ch, line[n..][0..4]) catch 0;
            }
            if (dump_ansi) {
                @memcpy(line[n..][0..4], "\x1b[0m");
                n += 4;
            }
            out.write(if (dump_ansi) line[0..n] else std.mem.trimEnd(u8, line[0..n], " "));
            out.write("\n");
        }
        out.write("----\n");
    }
}

pub fn main(gpa: Allocator, cfg: *config.Config, host_arg: ?[]const u8) !void {
    term.color_mode = if (dump_ansi) .truecolor else term.detectColorMode();
    var app = App{
        .gpa = gpa,
        .cfg = cfg,
        .scr = .{ .gpa = gpa },
        .vscr = .{ .gpa = gpa },
        .dir = Dir.init(gpa),
        .jobs = jobsview.View.init(gpa),
        .tracks = Tracks.init(gpa),
    };
    app.style = if (std.mem.eql(u8, cfg.style, "classic")) .classic else .btop;
    app.t.mouse = cfg.mouse and !no_mouse;
    app.mem_split = std.mem.eql(u8, cfg.mem_graphs, "split");
    app.cache_ttl = cfg.cache_ttl;
    btop.btheme.load(cfg.btop_theme);
    app.net_sync = btop.btheme.opts.net_sync;
    if (style_override) |st| app.style = if (std.mem.eql(u8, st, "classic")) .classic else .btop;
    defer {
        app.scr.deinit();
        app.vscr.deinit();
        app.dir.deinit();
        app.jobs.deinit();
        app.pv.deinit(gpa);
        app.tracks.deinit();
        for (0..App.max_cached) |i| app.freeCached(i);
        app.pend_live.deinit(gpa);
        app.stopLocal();
        if (app.conn) |*cn| cn.deinit();
        if (app.fleet) |f| f.deinit();
        app.hosts.deinit(gpa);
    }
    try app.hosts.append(gpa, .{ .name = "local", .addr = cfg.socket });
    // a hosts entry for this machine (its tailnet address) would be a second
    // tab of the same host: the local socket already is it
    var self_name: ?[]const u8 = null;
    for (cfg.hosts) |h| {
        if (sys.isLocalAddr(h.addr)) {
            self_name = h.name;
            continue;
        }
        try app.hosts.append(gpa, h);
    }
    if (host_arg) |h| {
        var found = self_name != null and std.mem.eql(u8, self_name.?, h);
        for (app.hosts.items, 0..) |x, i| if (std.mem.eql(u8, x.name, h)) {
            app.host_i = i;
            found = true;
        };
        if (!found) {
            try app.hosts.append(gpa, .{ .name = h, .addr = h });
            app.host_i = app.hosts.items.len - 1;
        }
    }
    if (fleet_start) app.toggleFleet();
    if (dump_spec) |spec| {
        if (dump_zoom > 0) app.mode = zoomMode(dump_zoom) orelse .mo1;
        if (dump_jobs) app.show_jobs = true;
        return dump(&app, spec, 1);
    }
    const t0 = sys.monoNs();
    try app.run();
    if (sys.getenv("VITALS_STATS") != null) {
        if (comptime !sys.is_windows) {
            const ru = std.posix.getrusage(0);
            const cpu_us = (ru.utime.sec + ru.stime.sec) * 1000000 + ru.utime.usec + ru.stime.usec;
            const wall_s = @as(f64, @floatFromInt(sys.monoNs() - t0)) / 1e9;
            const rss_kib = if (sys.is_macos) @divFloor(ru.maxrss, 1024) else ru.maxrss;
            sys.eprint("tui: {d:.1}s wall, {d} ms CPU ({d:.3}% of a core), max RSS {d} KiB, {d} frames, {d} bytes out\n", .{ wall_s, @divFloor(cpu_us, 1000), @as(f64, @floatFromInt(cpu_us)) / 1e4 / wall_s, rss_kib, app.frames, app.bytes_out });
        }
    }
}

pub var dump_spec: ?[]const u8 = null;
pub var dump_zoom: u8 = 0;
pub var dump_jobs: bool = false;
/// --keys STR: keys applied before a --dump screenshot ("\e[B" style
/// escapes are given literally by the shell)
pub var dump_keys: ?[]const u8 = null;
/// --scroll N: a --dump screenshot scrolled N card rows (fleet view) or N
/// rows (a host view page taller than the window)
pub var dump_scroll: usize = 0;
/// --no-mouse or config `mouse = false`: no mouse reporting (the terminal
/// keeps its own selection and wheel scrollback)
pub var no_mouse: bool = false;
/// --dump-ansi: the dump keeps its colours (truecolor SGR per style change)
pub var dump_ansi: bool = false;
pub var style_override: ?[]const u8 = null;
/// Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names and
/// IP addresses ("host 2", tab number); 2 also hides hardware and OS
/// identity: CPU/GPU models, interface, disk and volume names.
pub var privacy: u8 = 0;

/// The label of the tailnet interface's traffic: "vpn" at privacy 2, which
/// hides interface names (and so the VPN product).
pub fn vpnLabel() []const u8 {
    return if (privacy >= 2) "vpn" else "tailscale";
}

/// `real`, or "prefix N" when privacy is at least `level`.
pub fn masked(buf: []u8, level: u8, prefix: []const u8, n: usize, real: []const u8) []const u8 {
    if (privacy < level) return real;
    return std.fmt.bufPrint(buf, "{s}{d}", .{ prefix, n }) catch prefix;
}
/// --fleet: start in the fleet view
pub var fleet_start: bool = false;

test "escape sequences are parsed whole" {
    const t = std.testing;
    try t.expectEqual(@as(u8, 'Q'), parseKey("\x1bOQ").key.ss3);
    try t.expectEqual(@as(usize, 3), parseKey("\x1bOQq").len);
    const sr = parseKey("\x1b[1;2Cx");
    try t.expectEqual(@as(usize, 6), sr.len);
    try t.expectEqualStrings("1;2", sr.key.csi.params);
    try t.expectEqual(@as(u8, 'C'), sr.key.csi.final);
    try t.expectEqual(@as(usize, 5), parseKey("\x1b[15~").len);
    try t.expect(parseKey("\x1b[1;").key == .incomplete);
    try t.expect(parseKey("\x1bO").key == .incomplete);
    try t.expectEqual(@as(usize, 2), parseKey("\x1bq").len); // alt+q: not q
    try t.expectEqual(@as(usize, 1), parseKey("\x1b\x1b[C").len);
    try t.expectEqual(@as(u8, 'q'), parseKey("q").key.byte);
}

test "F1, F2 and modified arrows are not read as their bytes" {
    // regression: F1 (ESC O P) cycled privacy, F2 (ESC O Q) quit and
    // shift+right (ESC [ 1 ; 2 C) switched to host 2
    const t = std.testing;
    const gpa = t.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, false);
    defer btop.freeApp(app);
    try app.hosts.append(gpa, .{ .name = "two", .addr = "/nonexistent-2" });
    try app.hosts.append(gpa, .{ .name = "five", .addr = "/nonexistent-5" });
    const priv0 = privacy;
    defer privacy = priv0;
    defer quit_flag = false;
    for ([_][]const u8{ "\x1bOP", "\x1bOQ", "\x1bOS", "\x1b[1;2C", "\x1b[1;5C", "\x1b[15~", "\x1b[2~", "\x1b[1;2D" }) |seq| {
        _ = app.onKeys(seq);
        try t.expectEqual(priv0, privacy);
        try t.expect(!quit_flag);
        try t.expectEqual(@as(usize, 0), app.host_i);
        try t.expectEqual(Mode.live, app.mode);
        try t.expect(!app.net_sync);
    }
    // a sequence split across two reads is still one key
    _ = app.onKeys("\x1b[1;");
    _ = app.onKeys("2Q");
    try t.expect(!quit_flag);
    try t.expectEqual(priv0, privacy);
    // plain arrows still work (left scrolls back), also in application mode
    _ = app.onKeys("\x1b[D");
    try t.expectEqual(Mode.h1, app.mode);
    app.mode = .live;
    _ = app.onKeys("\x1bOD");
    try t.expectEqual(Mode.h1, app.mode);
    _ = app.onKeys("q");
    try t.expect(quit_flag);
}

test "a status message too long for its buffer is cut with an ellipsis, not dropped" {
    // regression (Z6/RC2): bufPrint(...) catch "" emptied the status line
    // for a long address, so "cannot connect to …" never showed
    const t = std.testing;
    const gpa = t.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, false);
    defer btop.freeApp(app);
    const addr = "/private/var/folders/xy/" ++ sys.repeat("d", 120) ++ "/T/vitals-parity/host-unknown/vitals.sock";
    app.setStatus("cannot connect to {s} ({s}); retrying in {d}s (r now)", .{ "nope", addr, 1 });
    const msg = app.status_msg[0..app.status_len];
    try t.expect(std.mem.startsWith(u8, msg, "cannot connect to nope (/private"));
    try t.expect(std.mem.endsWith(u8, msg, "retrying in 1s (r now)")); // 191 bytes: fits
    // longer than the buffer: the first status_max - 3 bytes on a character
    // boundary, then "…"
    const long = sys.repeat("\u{20ac}", 300);
    app.setStatus("cannot connect to {s}", .{long});
    const m2 = app.status_msg[0..app.status_len];
    try t.expect(m2.len <= status_max and m2.len > status_max - 6);
    try t.expect(std.mem.endsWith(u8, m2, "\u{20ac}\u{2026}"));
    try t.expect(std.unicode.utf8ValidateSlice(m2));
}

test "after a reconnect the status says so until data arrives" {
    // regression: the status line was cleared on reconnect, so a stalled
    // daemon showed a plain "loading…"
    const t = std.testing;
    const gpa = t.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, false);
    defer btop.freeApp(app);
    defer if (app.conn) |*cn| {
        cn.deinit();
        app.conn = null;
    };
    defer for (&app.cache) |*hc| if (hc.*) |h| {
        h.jobs.deinit(gpa);
        h.dir.deinit();
        h.tracks.deinit();
        gpa.destroy(h);
        hc.* = null;
    };
    // a daemon that accepts and never answers
    var pb: [104]u8 = undefined;
    var zb: [128]u8 = undefined;
    var lfd: sys.Sock = sys.invalid_sock;
    var cleanup_unix: ?[:0]const u8 = null;
    defer {
        if (sys.isValidSock(lfd)) sys.sockClose(lfd);
        if (cleanup_unix) |pz| sys.unlink(pz);
    }
    const addr_str: []const u8 = if (comptime sys.is_windows) blk: {
        sys.win.wsaInit();
        lfd = sys.win.socket(sys.win.AF_INET, sys.win.SOCK_STREAM, sys.win.IPPROTO_TCP);
        try t.expect(sys.isValidSock(lfd));
        var sa = std.mem.zeroes(sys.win.sockaddr_in);
        sa.sin_family = @intCast(sys.win.AF_INET);
        sa.sin_addr = .{ 127, 0, 0, 1 };
        try t.expectEqual(@as(i32, 0), sys.win.bind(lfd, @ptrCast(&sa), @sizeOf(sys.win.sockaddr_in)));
        try t.expectEqual(@as(i32, 0), sys.win.listen(lfd, 4));
        var slen: i32 = @sizeOf(sys.win.sockaddr_in);
        try t.expectEqual(@as(i32, 0), sys.win.getsockname(lfd, @ptrCast(&sa), &slen));
        const port = std.mem.bigToNative(u16, sa.sin_port);
        break :blk try std.fmt.bufPrint(&pb, "127.0.0.1:{d}", .{port});
    } else blk: {
        const path = try std.fmt.bufPrint(&pb, "/tmp/vitals-test-stall-{d}.sock", .{c.getpid()});
        const pz = try sys.z(&zb, path);
        sys.unlink(pz);
        cleanup_unix = pz;
        const sa = try proto.unixAddr(path);
        lfd = c.socket(c.AF.UNIX, c.SOCK.STREAM, 0);
        try t.expectEqual(@as(c_int, 0), c.bind(lfd, @ptrCast(&sa), @sizeOf(c.sockaddr.un)));
        try t.expectEqual(@as(c_int, 0), c.listen(lfd, 4));
        break :blk path;
    };
    app.hosts.items[0].addr = addr_str;
    app.loaded = 0;
    app.have_data = true;
    app.connLost("went silent");
    app.connectHost();
    try t.expect(app.conn != null);
    try t.expect(std.mem.indexOf(u8, app.status_msg[0..app.status_len], "waiting for data") != null);
    // the first live frame clears it
    var lb: [10]u8 = undefined;
    std.mem.writeInt(i64, lb[0..8], 1_800_000_000, .little);
    std.mem.writeInt(u16, lb[8..10], 0, .little);
    try app.onLive(&lb);
    try t.expectEqual(@as(usize, 0), app.status_len);
    // a host switch (not a retry) starts with an empty status line
    app.setStatus("x", .{});
    app.loaded = 1;
    app.connectHost();
    try t.expectEqual(@as(usize, 0), app.status_len);
}

test "scrolling back stops at the longest retention" {
    // regression: h / left moved the window back without bound
    const t = std.testing;
    const gpa = t.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, false);
    defer btop.freeApp(app);
    app.mode = .mo1;
    for (0..1000) |_| app.scroll(1);
    try t.expectEqual(cfg.tiers.m15.retention, app.offset);
    app.scroll(-1);
    try t.expect(app.offset < cfg.tiers.m15.retention);
    for (0..1000) |_| app.scroll(-1);
    try t.expectEqual(@as(i64, 0), app.offset);
}

test "mouse reports: SGR and legacy, releases, big coordinates, split reads" {
    const t = std.testing;
    // SGR press, release (final m), wheel, drag; 1-based in, 0-based out
    const p = parseKey("\x1b[<0;12;5Mq");
    try t.expectEqual(@as(usize, 10), p.len);
    try t.expectEqual(Mouse{ .ev = .press, .button = 0, .x = 11, .y = 4 }, p.key.mouse);
    try t.expectEqual(Mouse{ .ev = .release, .button = 0, .x = 11, .y = 4 }, parseKey("\x1b[<0;12;5m").key.mouse);
    try t.expectEqual(Mouse.Ev.wheel_up, parseKey("\x1b[<64;1;1M").key.mouse.ev);
    try t.expectEqual(Mouse.Ev.wheel_down, parseKey("\x1b[<65;1;1M").key.mouse.ev);
    try t.expectEqual(Mouse.Ev.wheel_down, parseKey("\x1b[<69;1;1M").key.mouse.ev); // with shift
    try t.expectEqual(Mouse{ .ev = .drag, .button = 0, .x = 2, .y = 7 }, parseKey("\x1b[<32;3;8M").key.mouse);
    try t.expectEqual(Mouse.Ev.release, parseKey("\x1b[<2;3;8m").key.mouse.ev); // right button
    // coordinates past 223 (where legacy reports end)
    try t.expectEqual(Mouse{ .ev = .press, .button = 0, .x = 299, .y = 249 }, parseKey("\x1b[<0;300;250M").key.mouse);
    // malformed reports are dropped whole, never typed
    for ([_][]const u8{ "\x1b[<0;1M", "\x1b[<0;1;2;3M", "\x1b[<;1;1M", "\x1b[<99999999999;1;1M" }) |b| {
        const r = parseKey(b);
        try t.expect(r.key == .ignored);
        try t.expectEqual(b.len, r.len);
    }
    try t.expect(parseKey("\x1b[<0;12").key == .incomplete);
    // legacy (X10): ESC [ M and three bytes + 32; release is button 3
    const x = parseKey("\x1b[M" ++ [_]u8{ 32, 32 + 10, 32 + 5 } ++ "z");
    try t.expectEqual(@as(usize, 6), x.len);
    try t.expectEqual(Mouse{ .ev = .press, .button = 0, .x = 9, .y = 4 }, x.key.mouse);
    try t.expectEqual(Mouse.Ev.release, parseKey("\x1b[M" ++ [_]u8{ 35, 33, 33 }).key.mouse.ev);
    try t.expectEqual(Mouse.Ev.wheel_down, parseKey("\x1b[M" ++ [_]u8{ 97, 33, 33 }).key.mouse.ev);
    try t.expect(parseKey("\x1b[M" ++ [_]u8{32}).key == .incomplete);
    try t.expect(parseKey("\x1b[M").key == .incomplete);
}

test "mouse reports never act as keys, split or in bursts" {
    // coordinates are digits ('1'-'9' open hosts), 'q', 'p', ...: a report
    // cut by a read or a whole burst of them must not type any of it
    const t = std.testing;
    const gpa = t.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, false);
    defer btop.freeApp(app);
    try app.hosts.append(gpa, .{ .name = "two", .addr = "/nonexistent-2" });
    const priv0 = privacy;
    defer privacy = priv0;
    defer quit_flag = false;
    try app.scr.resize(120, 40);
    app.draw();
    // split anywhere inside an SGR report
    const rep = "\x1b[<65;21;13M";
    for (1..rep.len) |cut| {
        _ = app.onKeys(rep[0..cut]);
        _ = app.onKeys(rep[cut..]);
        try t.expectEqual(@as(usize, 0), app.key_pend_len);
    }
    // legacy report whose bytes are 'q', '2' and 'p'
    const leg = "\x1b[M" ++ [_]u8{ 'q', '2', 'p' };
    for (1..leg.len) |cut| {
        _ = app.onKeys(leg[0..cut]);
        _ = app.onKeys(leg[cut..]);
    }
    // a burst cut by a full read right after an ESC
    var burst: [read_max]u8 = undefined;
    var n: usize = 0;
    while (n + rep.len <= burst.len) : (n += rep.len) @memcpy(burst[n..][0..rep.len], rep);
    @memset(burst[n..], 'x'); // filler that does nothing
    burst[burst.len - 1] = 0x1b;
    _ = app.onKeys(&burst);
    try t.expectEqual(@as(usize, 1), app.key_pend_len);
    _ = app.onKeys(rep[1..]);
    try t.expectEqual(@as(usize, 0), app.key_pend_len);
    try t.expect(!quit_flag);
    try t.expectEqual(priv0, privacy);
    try t.expectEqual(@as(usize, 0), app.host_i);
    // a typed ESC is dropped when the next key comes later: that key works
    _ = app.onKeys("\x1b");
    try t.expectEqual(@as(usize, 1), app.key_pend_len);
    app.key_pend_ns -|= 2 * esc_join_ns;
    _ = app.onKeys("p");
    try t.expectEqual((priv0 + 1) % 3, privacy);
}

fn click(app: *App, x: usize, y: usize) bool {
    var b: [64]u8 = undefined;
    const press = std.fmt.bufPrint(&b, "\x1b[<0;{d};{d}M", .{ x + 1, y + 1 }) catch unreachable;
    var changed = app.onKeys(press);
    var b2: [64]u8 = undefined;
    const rel = std.fmt.bufPrint(&b2, "\x1b[<0;{d};{d}m", .{ x + 1, y + 1 }) catch unreachable;
    changed = app.onKeys(rel) or changed;
    app.draw();
    return changed;
}

fn hitOf(app: *const App, a: Act) ?Hit {
    for (app.hits.items[0..app.hits.n]) |h| if (h.act.eql(a)) return h;
    return null;
}

test "clicks: sort tags, footer keys, nothing else; drags do not click" {
    const t = std.testing;
    const gpa = t.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, true);
    defer btop.freeApp(app);
    btop.fakePanels(app);
    const priv0 = privacy;
    defer privacy = priv0;
    defer quit_flag = false;
    try app.scr.resize(200, 55);
    app.draw();
    // sort tags in the process box's border: a click sorts as the key does
    const m = hitOf(app, .{ .key = 'm' }) orelse return error.NoSortTag;
    try t.expect(m.y < app.scr.h - 1);
    try t.expect(click(app, m.x + 1, m.y));
    try t.expectEqual(procs_mod.Key.mem, app.pv.key);
    // footer hints: privacy, then the btop/classic switch
    const ph = hitOf(app, .{ .key = 'p' }) orelse return error.NoPrivacyHint;
    try t.expectEqual(app.scr.h - 1, ph.y);
    try t.expect(click(app, ph.x, ph.y));
    try t.expectEqual((priv0 + 1) % 3, privacy);
    // a drag that starts on a hint is not a click
    const bh = hitOf(app, .{ .key = 'b' }) orelse return error.NoStyleHint;
    _ = app.onKeys("\x1b[<0;1;1M");
    var b: [64]u8 = undefined;
    _ = app.onKeys(std.fmt.bufPrint(&b, "\x1b[<0;{d};{d}M\x1b[<32;{d};{d}M\x1b[<0;{d};{d}m", .{ bh.x + 1, bh.y + 1, bh.x + 1, bh.y, bh.x + 1, bh.y + 1 }) catch unreachable);
    try t.expectEqual(Style_.btop, app.style);
    // pressed on one hint, released on another: nothing
    _ = app.onKeys(std.fmt.bufPrint(&b, "\x1b[<0;{d};{d}M\x1b[<0;{d};{d}m", .{ bh.x + 1, bh.y + 1, ph.x + 1, ph.y + 1 }) catch unreachable);
    try t.expectEqual(Style_.btop, app.style);
    try t.expect(click(app, bh.x, bh.y));
    try t.expectEqual(Style_.classic, app.style);
    // "q quits" and plain text are not click targets; right clicks do nothing
    try t.expect(!click(app, 0, app.scr.h - 1));
    try t.expect(!quit_flag);
    try t.expect(!click(app, app.scr.w / 2, app.scr.h / 2));
    const bh2 = hitOf(app, .{ .key = 'b' }) orelse return error.NoStyleHint;
    _ = app.onKeys(std.fmt.bufPrint(&b, "\x1b[<2;{d};{d}M\x1b[<2;{d};{d}m", .{ bh2.x + 1, bh2.y + 1, bh2.x + 1, bh2.y + 1 }) catch unreachable);
    try t.expectEqual(Style_.classic, app.style);
}

test "fleet: a click on a card opens that host, wheel and keys scroll by rows" {
    const t = std.testing;
    const gpa = t.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, false);
    defer btop.freeApp(app);
    defer if (app.conn) |*cn| {
        cn.deinit();
        app.conn = null;
    };
    var names: [30][8]u8 = undefined;
    for (1..30) |i| try app.hosts.append(gpa, .{ .name = std.fmt.bufPrint(&names[i], "h{d}", .{i}) catch unreachable, .addr = "/nonexistent-h" });
    const f = try fleet.Fleet.init(gpa, app.hosts.items);
    app.fleet = f;
    defer {
        f.deinit();
        app.fleet = null;
    }
    app.show_fleet = true;
    try app.scr.resize(80, 24);
    app.draw();
    try t.expect(f.grid.scrolls());
    try t.expectEqual(@as(usize, 0), f.scroll);
    // wheel down: one card row; ↓ one more; PgDn a page; End; Home
    _ = app.onKeys("\x1b[<65;10;10M");
    try t.expectEqual(@as(usize, 1), f.scroll);
    _ = app.onKeys("\x1b[B");
    try t.expectEqual(@as(usize, 2), f.scroll);
    _ = app.onKeys("\x1b[6~");
    try t.expectEqual(@as(usize, 2 + f.grid.vis - 1), f.scroll);
    _ = app.onKeys("\x1b[F");
    try t.expectEqual(f.grid.maxFirst(), f.scroll);
    try t.expect(!app.onKeys("\x1b[<65;10;10M")); // at the end: nothing moves
    _ = app.onKeys("\x1b[H");
    try t.expectEqual(@as(usize, 0), f.scroll);
    // a drag up of a card row's height scrolls one row (a finger swipe)
    const rh = f.grid.rowH(0);
    var b: [96]u8 = undefined;
    _ = app.onKeys(std.fmt.bufPrint(&b, "\x1b[<0;5;{d}M\x1b[<32;5;{d}M\x1b[<0;5;{d}m", .{ rh + 2, 2, 2 }) catch unreachable);
    try t.expectEqual(@as(usize, 1), f.scroll);
    try t.expect(app.show_fleet); // the drag did not open a card
    // the "▼ N more" count pages down
    app.draw();
    const more = hitOf(app, .{ .nav = .page_down }) orelse return error.NoMoreCount;
    try t.expect(click(app, more.x, more.y));
    try t.expectEqual(@as(usize, 1 + f.grid.vis - 1), f.scroll);
    // a click on the last card opens that host (past 9: no number key)
    _ = app.onKeys("\x1b[F");
    app.draw();
    const last = app.hosts.items.len - 1;
    const card = hitOf(app, .{ .host = last }) orelse return error.NoCard;
    try t.expect(click(app, card.x + 2, card.y + 1));
    try t.expect(!app.show_fleet);
    try t.expectEqual(last, app.host_i);
}

test "host view: a narrow window too short for every box scrolls the page" {
    const t = std.testing;
    const gpa = t.allocator;
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try btop.fakeApp(gpa, &cfg, true);
    defer btop.freeApp(app);
    btop.fakePanels(app);
    // everything fits: the page does not scroll, keys behave as before
    for ([_][2]usize{ .{ 40, 80 }, .{ 50, 100 }, .{ 200, 55 }, .{ 120, 40 }, .{ 100, 30 } }) |sz| {
        try app.scr.resize(sz[0], sz[1]);
        app.draw();
        try t.expectEqual(@as(usize, 0), app.vmax);
        try t.expect(!app.onKeys("\x1b[H"));
        try t.expect(!app.onKeys("\x1b[1;2B"));
    }
    // phone portrait, short: a page taller than the window
    try app.scr.resize(60, 40);
    app.vscroll = 0;
    app.draw();
    try t.expect(app.vmax > 0);
    try t.expectEqual(@as(usize, 39), app.vpage);
    var lb: [512]u8 = undefined;
    const foot = screenRow(&app.scr, 39, &lb);
    try t.expect(std.mem.indexOf(u8, foot, "▼") != null and std.mem.indexOf(u8, foot, "▲") == null);
    // the wheel outside the process box scrolls the page by 3 rows
    try t.expect(app.onKeys("\x1b[<65;5;3M"));
    try t.expectEqual(@as(usize, 3), app.vscroll);
    try t.expect(app.onKeys("\x1b[<64;5;3M"));
    try t.expectEqual(@as(usize, 0), app.vscroll);
    try t.expect(!app.onKeys("\x1b[<64;5;3M")); // at the top: nothing
    // End / Home, shift+arrows, shift+PgDn
    _ = app.onKeys("\x1b[F");
    try t.expectEqual(app.vmax, app.vscroll);
    app.draw();
    const foot2 = screenRow(&app.scr, 39, &lb);
    try t.expect(std.mem.indexOf(u8, foot2, "▲") != null and std.mem.indexOf(u8, foot2, "▼") == null);
    _ = app.onKeys("\x1b[H");
    try t.expectEqual(@as(usize, 0), app.vscroll);
    _ = app.onKeys("\x1b[1;2B");
    try t.expectEqual(@as(usize, 1), app.vscroll);
    _ = app.onKeys("\x1b[6;2~");
    try t.expectEqual(@min(1 + 38, app.vmax), app.vscroll);
    _ = app.onKeys("\x1b[H");
    app.draw();
    // the process box is off screen: ↓ and PgDn scroll the page
    try t.expect(!app.procs_on_screen);
    _ = app.onKeys("\x1b[B");
    try t.expectEqual(@as(usize, 1), app.vscroll);
    try t.expectEqual(@as(usize, 0), app.pv.scroll);
    // scrolled to it: the wheel over the box scrolls the list, ↓ too
    _ = app.onKeys("\x1b[F");
    app.draw();
    try t.expect(app.procs_on_screen);
    const pr = hitOf(app, .procs) orelse return error.NoProcs;
    var b: [64]u8 = undefined;
    try t.expect(app.onKeys(std.fmt.bufPrint(&b, "\x1b[<65;{d};{d}M", .{ pr.x + 3, pr.y + 2 }) catch unreachable));
    try t.expectEqual(@as(usize, 3), app.pv.scroll);
    try t.expectEqual(app.vmax, app.vscroll);
    _ = app.onKeys("\x1b[B");
    try t.expectEqual(@as(usize, 4), app.pv.scroll);
    // at the top of the list, ↑ goes on to the page
    _ = app.onKeys("\x1b[A\x1b[A\x1b[A\x1b[A");
    try t.expectEqual(@as(usize, 0), app.pv.scroll);
    try t.expectEqual(app.vmax, app.vscroll);
    _ = app.onKeys("\x1b[A");
    try t.expectEqual(app.vmax - 1, app.vscroll);
    // sort tags scrolled out of view are not clickable
    _ = app.onKeys("\x1b[H");
    app.draw();
    try t.expect(hitOf(app, .{ .key = 'm' }) == null);
    // --no-mouse never turns mouse reporting on
    var tm = term.Term{ .fd_in = sys.invalid_fd, .fd_out = sys.invalid_fd, .mouse = false };
    tm.enterTty(true);
    try t.expect(!tm.mouse_active);
}

fn screenRow(s: *const Screen, y: usize, buf: []u8) []const u8 {
    var n: usize = 0;
    for (s.back[y * s.w ..][0..s.w]) |cl| n += std.unicode.utf8Encode(cl.ch, buf[n..]) catch 0;
    return buf[0..n];
}
