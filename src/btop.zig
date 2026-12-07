//! btop-style view of the TUI (`b` toggles it, `--style btop`, config
//! `style = "btop"`): rounded boxes with titles in the border, a large braille
//! CPU graph beside per-core rows, memory parts with their own graphs, disks
//! with I/O sparklines and used bars, and a mirrored network graph. The look
//! follows btop's; the code is written from scratch for vitals' data.
//!
//! Layout depends on the terminal size only (never on content), so boxes do
//! not move between frames: wide (CPU on top, mem | disks | net below),
//! medium (CPU on top, mem over disks beside net) and narrow (stacked).
const std = @import("std");
const sys = @import("sys.zig");
const term = @import("term.zig");
const graph = @import("graph.zig");
const tui = @import("tui.zig");
const Screen = term.Screen;
const Style = term.Style;
const Ink = term.Ink;
const App = tui.App;
const Hist = tui.Hist;
const human = tui.human;
const ulen = tui.ulen;

pub const Rect = struct {
    x: usize = 0,
    y: usize = 0,
    w: usize = 0,
    h: usize = 0,
    fn inner(r: Rect) Rect {
        if (r.w < 2 or r.h < 2) return .{ .x = r.x, .y = r.y };
        return .{ .x = r.x + 1, .y = r.y + 1, .w = r.w - 2, .h = r.h - 2 };
    }
};

pub const Kind = enum { wide, medium, narrow };

pub const Plan = struct {
    kind: Kind,
    cpu: Rect,
    mem: Rect,
    disks: Rect,
    net: Rect,
    /// h = 0 when absent (no GPU / no power data, or no room when narrow)
    gpu: Rect = .{},
    power: Rect = .{},
    footer_y: usize,
};

/// Smallest terminal the btop view draws on; smaller ones use classic.
pub fn fits(w: usize, h: usize) bool {
    return w >= 40 and h >= 24;
}

/// Box placement from the terminal size and which boxes exist, never from
/// their content: a value that adds or drops a line moves nothing, so the
/// layout is sticky by construction (it changes only with the size, the
/// host's GPU/power presence or the style).
pub fn plan(w: usize, h: usize, has_gpu: bool, has_power: bool) Plan {
    const avail = h - 1; // footer
    const bottom = has_gpu or has_power;
    if (w >= 100) {
        const wide = w >= 150;
        const ch = if (bottom) @max(10, avail * (if (wide) @as(usize, 34) else 32) / 100) else std.math.clamp(avail * 45 / 100, 10, avail - 10);
        const rest = avail - ch;
        const mh = if (bottom) rest * 52 / 100 else rest;
        const bh = rest - mh;
        var p = Plan{ .kind = if (wide) .wide else .medium, .cpu = .{ .w = w, .h = ch }, .mem = .{}, .disks = .{}, .net = .{}, .footer_y = avail };
        if (wide) {
            const mw = w * 27 / 100;
            const dw = w * 30 / 100;
            p.mem = .{ .y = ch, .w = mw, .h = mh };
            p.disks = .{ .x = mw, .y = ch, .w = dw, .h = mh };
            p.net = .{ .x = mw + dw, .y = ch, .w = w - mw - dw, .h = mh };
        } else {
            const lw = w * 45 / 100;
            const dh = mh / 2;
            p.mem = .{ .y = ch, .w = lw, .h = mh - dh };
            p.disks = .{ .y = ch + mh - dh, .w = lw, .h = dh };
            p.net = .{ .x = lw, .y = ch, .w = w - lw, .h = mh };
        }
        const by = ch + mh;
        if (has_gpu and has_power) {
            const gw = w * 55 / 100;
            p.gpu = .{ .y = by, .w = gw, .h = bh };
            p.power = .{ .x = gw, .y = by, .w = w - gw, .h = bh };
        } else if (has_gpu) {
            p.gpu = .{ .y = by, .w = w, .h = bh };
        } else if (has_power) {
            p.power = .{ .y = by, .w = w, .h = bh };
        }
        return p;
    }
    // narrow: stacked; boxes join in priority order while their minimum
    // heights fit, then the rest is shared by weight
    const order = [_]usize{ 0, 1, 3, 4, 5, 2 }; // cpu mem net gpu power disks
    const mins = [_]usize{ 8, 4, 4, 5, 5, 5 }; // cpu mem disks net gpu power
    const weights = [_]usize{ 30, 14, 12, 14, 15, 15 };
    const present = [_]bool{ true, true, true, true, has_gpu, has_power };
    var on: [6]bool = @splat(false);
    var used: usize = 0;
    for (order) |i| {
        if (!present[i] or used + mins[i] > avail) continue;
        on[i] = true;
        used += mins[i];
    }
    var wsum: usize = 0;
    for (0..6) |i| {
        if (on[i]) wsum += weights[i];
    }
    var hs: [6]usize = @splat(0);
    var left = avail - used;
    for (0..6) |i| if (on[i]) {
        hs[i] = mins[i] + (avail - used) * weights[i] / wsum;
        left -= hs[i] - mins[i];
    };
    hs[0] += left; // rounding goes to the CPU box
    var rects: [6]Rect = undefined;
    var y: usize = 0;
    for (0..6) |i| {
        rects[i] = .{ .y = y, .w = if (on[i]) w else 0, .h = hs[i] };
        y += hs[i];
    }
    return .{ .kind = .narrow, .cpu = rects[0], .mem = rects[1], .disks = rects[2], .net = rects[3], .gpu = rects[4], .power = rects[5], .footer_y = avail };
}

// ---------------------------------------------------------------- colours

const c_cpu = Ink.rgb(0x5f, 0x8f, 0x6f);
const c_mem = Ink.rgb(0x8f, 0x8a, 0x5a);
const c_net = Ink.rgb(0x76, 0x70, 0xb0);
const c_num = Ink.rgb(0xe0, 0x62, 0x5c);
const c_label = Ink.rgb(0x9a, 0x9e, 0xa8);
const c_inner = Ink.rgb(0x4c, 0x50, 0x58);
const c_dl = Ink.rgb(0x6a, 0xb0, 0xe0);
const c_ul = Ink.rgb(0xd0, 0x7a, 0xc8);

fn st(k: Ink) Style {
    return .{ .fg = k };
}
const label_st = Style{ .fg = c_label };
const plain = Style{};
const bold = Style{ .bold = true };

fn pctStyle(p: ?f64) Style {
    const v = p orelse return label_st;
    return st(graph.gradient(v / 100));
}

fn tempStyle(t: f64) Style {
    return st(graph.gradient((t - 30) / 65));
}

// ---------------------------------------------------------------- region writer

/// Writes clipped to a rectangle; a write that starts outside it counts in
/// Screen.clipped (layout tests require none).
const Reg = struct {
    s: *Screen,
    r: Rect,

    fn put(g: Reg, x: usize, y: usize, ch: u21, sty: Style) void {
        if (x >= g.r.w or y >= g.r.h) {
            g.s.clipped += 1;
            return;
        }
        g.s.put(g.r.x + x, g.r.y + y, ch, sty);
    }
    /// Text at (x, y), cut at the region's right edge; returns cells used.
    fn text(g: Reg, x: usize, y: usize, str: []const u8, sty: Style) usize {
        if (str.len == 0) return 0;
        if (x >= g.r.w or y >= g.r.h) {
            g.s.clipped += 1;
            return 0;
        }
        return g.s.text(g.r.x + x, g.r.y + y, str, sty, g.r.w - x);
    }
    /// Right-aligned text ending at column `end` (exclusive).
    fn textR(g: Reg, end: usize, y: usize, str: []const u8, sty: Style) void {
        const n = ulen(str);
        if (n > end) return;
        _ = g.text(end - n, y, str, sty);
    }
    fn sub(g: Reg, x: usize, y: usize, w: usize, h: usize) Reg {
        const cx = @min(x, g.r.w);
        const cy = @min(y, g.r.h);
        return .{ .s = g.s, .r = .{ .x = g.r.x + cx, .y = g.r.y + cy, .w = @min(w, g.r.w - cx), .h = @min(h, g.r.h - cy) } };
    }
    fn graphAt(g: Reg, x: usize, y: usize, w: usize, h: usize, src: anytype, o: graph.Opts) void {
        if (w == 0 or h == 0) return;
        if (x + w > g.r.w or y + h > g.r.h) {
            g.s.clipped += 1;
            return;
        }
        graph.draw(g.s, g.r.x + x, g.r.y + y, w, h, src, o);
    }
    fn meterAt(g: Reg, x: usize, y: usize, w: usize, pct: ?f64) void {
        if (w == 0) return;
        if (x + w > g.r.w or y >= g.r.h) {
            g.s.clipped += 1;
            return;
        }
        graph.meter(g.s, g.r.x + x, g.r.y + y, w, pct, .{});
    }
};

/// Rounded box with a title set into the top border; returns the inner region.
fn box(s: *Screen, r: Rect, col: Ink, num: []const u8, title: []const u8) Reg {
    const g = Reg{ .s = s, .r = r };
    if (r.w < 4 or r.h < 2) return g.sub(0, 0, 0, 0);
    const b = st(col);
    g.put(0, 0, 0x256D, b);
    g.put(r.w - 1, 0, 0x256E, b);
    g.put(0, r.h - 1, 0x2570, b);
    g.put(r.w - 1, r.h - 1, 0x256F, b);
    for (1..r.w - 1) |x| {
        g.put(x, 0, 0x2500, b);
        g.put(x, r.h - 1, 0x2500, b);
    }
    for (1..r.h - 1) |y| {
        g.put(0, y, 0x2502, b);
        g.put(r.w - 1, y, 0x2502, b);
    }
    var x: usize = 2;
    if (x + 2 + ulen(num) + ulen(title) < r.w) {
        x += g.text(x, 0, " ", plain);
        x += g.text(x, 0, num, st(c_num));
        x += g.text(x, 0, title, bold);
        _ = g.text(x, 0, " ", plain);
    }
    return g.sub(1, 1, r.w - 2, r.h - 2);
}

/// Text set into a border row of `r` at column x (skipped if it won't fit).
fn borderText(s: *Screen, r: Rect, x: usize, y: usize, str: []const u8, sty: Style) void {
    const n = ulen(str);
    if (x < 1 or x + n + 1 > r.w) return;
    const g = Reg{ .s = s, .r = r };
    _ = g.text(x, y, str, sty);
}

// ---------------------------------------------------------------- sources

/// A graph source: the live ring, or zoom buckets resampled to the graph
/// width so every graph spans the whole zoom window.
const Src = union(enum) {
    hist: *const Hist,
    zoom: []const f32,
    none,

    pub fn at(s: Src, n: usize, i: usize) ?f32 {
        switch (s) {
            .hist => |h| return h.at(n, i),
            .zoom => |z| {
                if (z.len == 0 or n == 0) return null;
                const lo = i * z.len / n;
                const hi = @max(lo + 1, (i + 1) * z.len / n);
                var m: ?f32 = null;
                for (z[lo..@min(hi, z.len)]) |x| if (!std.math.isNan(x)) {
                    m = if (m) |y| @max(x, y) else x;
                };
                return m;
            },
            .none => return null,
        }
    }
    fn max(s: Src, n: usize) f64 {
        var m: f64 = 0;
        for (0..n) |i| if (s.at(n, i)) |x| {
            m = @max(m, x);
        };
        return m;
    }
};

/// Max over several sources (a filesystem on several disks).
const MaxSrc = struct {
    srcs: [8]Src = undefined,
    n: usize = 0,
    pub fn at(m: *const MaxSrc, n: usize, i: usize) ?f32 {
        var out: ?f32 = null;
        for (m.srcs[0..m.n]) |s| if (s.at(n, i)) |x| {
            out = if (out) |y| @max(x, y) else x;
        };
        return out;
    }
};

fn pick(app: *App, h: *const Hist, z: []const f32) Src {
    return if (app.zoomed()) .{ .zoom = z } else .{ .hist = h };
}

fn track(app: *App, name: []const u8) Src {
    const i = app.tracks.find(name) orelse return .none;
    if (app.zoomed()) return .{ .zoom = app.tracks.z.items[i] };
    return .{ .hist = &app.tracks.hist.items[i] };
}

// ---------------------------------------------------------------- formatting

fn fmt(buf: []u8, comptime f: []const u8, args: anytype) []const u8 {
    return std.fmt.bufPrint(buf, f, args) catch "";
}

/// Byte rate with binary units: "1.21 MiB/s".
pub fn rateStr(buf: []u8, bps: f64) []const u8 {
    const units = [_][]const u8{ "B/s", "KiB/s", "MiB/s", "GiB/s" };
    var v = bps;
    var i: usize = 0;
    while (v >= 1024 and i < units.len - 1) : (i += 1) v /= 1024;
    if (i == 0) return fmt(buf, "{d:.0} {s}", .{ v, units[0] });
    if (v < 10) return fmt(buf, "{d:.2} {s}", .{ v, units[i] });
    if (v < 100) return fmt(buf, "{d:.1} {s}", .{ v, units[i] });
    return fmt(buf, "{d:.0} {s}", .{ v, units[i] });
}

/// Graph scale for a byte rate: 1, 2 or 5 × 10^k of the unit it is shown in.
pub fn niceRate(max: f64) f64 {
    var unit: f64 = 1024;
    while (max >= unit * 512 and unit < 1 << 40) unit *= 1024;
    return graph.niceTop(@max(max, 1024) / unit) * unit;
}

fn mbps(buf: []u8, bps: f64) []const u8 {
    const m = bps * 8 / 1e6;
    if (m < 10) return fmt(buf, "{d:.2} Mbps", .{m});
    if (m < 1000) return fmt(buf, "{d:.1} Mbps", .{m});
    return fmt(buf, "{d:.2} Gbps", .{m / 1000});
}

fn mib(buf: []u8, v: f64) []const u8 {
    return human(buf, v * 1048576, "");
}

pub fn uptimeStr(buf: []u8, secs: i64) []const u8 {
    if (secs < 0) return "";
    const d = @divFloor(secs, 86400);
    const h = @divFloor(@mod(secs, 86400), 3600);
    const m = @divFloor(@mod(secs, 3600), 60);
    if (d > 0) return fmt(buf, "up {d}d {d:0>2}:{d:0>2}", .{ @as(u64, @intCast(d)), @as(u64, @intCast(h)), @as(u64, @intCast(m)) });
    return fmt(buf, "up {d:0>2}:{d:0>2}", .{ @as(u64, @intCast(h)), @as(u64, @intCast(m)) });
}

fn nameIdx(buf: []u8, comptime f: []const u8, i: usize) []const u8 {
    return std.fmt.bufPrint(buf, f, .{i}) catch "";
}

// ---------------------------------------------------------------- frame

pub fn draw(app: *App) void {
    const s = &app.scr;
    var lb: [96]u8 = undefined;
    if (app.loadingMsg(&lb)) |lm| return drawLoading(app, lm);
    var gd: [tui.max_gpus]tui.GpuDesc = undefined;
    const ng = app.gpus(&gd);
    const pw = app.power(&app.dir);
    // presence from the series directory, not from this sample's values
    var has_power = false;
    for (app.dir.names) |name| {
        if (std.mem.startsWith(u8, name, "p.") or (name.len > 3 and std.ascii.isDigit(name[1]) and std.mem.endsWith(u8, name, ".pw"))) has_power = true;
    }
    const p = plan(s.w, s.h, ng > 0, has_power);
    cpuBox(app, p.cpu, p.kind == .narrow);
    if (p.mem.h > 0) memBox(app, p.mem);
    if (p.disks.h > 0) diskBox(app, p.disks);
    if (p.net.h > 0) netBox(app, p.net);
    if (p.gpu.h > 0) gpuBox(app, p.gpu, gd[0..ng]);
    if (p.power.h > 0) powerBox(app, p.power, &pw);
    app.footer(p.footer_y, s.w);
}

/// Box frames with the message in each body until the host's data arrives
/// (GPU and power boxes appear once the directory says they exist).
fn drawLoading(app: *App, msg: []const u8) void {
    const s = &app.scr;
    const p = plan(s.w, s.h, false, false);
    const boxes = [_]struct { r: Rect, col: Ink, num: []const u8, t: []const u8 }{
        .{ .r = p.cpu, .col = c_cpu, .num = "¹", .t = "cpu" },
        .{ .r = p.mem, .col = c_mem, .num = "²", .t = "mem" },
        .{ .r = p.disks, .col = c_mem, .num = "", .t = "disks" },
        .{ .r = p.net, .col = c_net, .num = "³", .t = "net" },
    };
    for (boxes) |b| {
        if (b.r.h == 0) continue;
        const in = box(s, b.r, b.col, b.num, b.t);
        if (in.r.w == 0 or in.r.h == 0) continue;
        const m = msg[0..@min(msg.len, in.r.w)];
        _ = in.text((in.r.w -| ulen(m)) / 2, in.r.h / 2, m, label_st);
    }
    const host = app.hostName();
    borderText(s, p.cpu, 9, 0, host, bold);
    app.footer(p.footer_y, s.w);
}

// ---------------------------------------------------------------- GPU

const c_gpu = Ink.rgb(0x5a, 0x8a, 0x9a);
const c_pwr = Ink.rgb(0xa0, 0x80, 0x50);
const warn_st = Style{ .fg = Ink.rgb(0xe8, 0xc8, 0x40) };

/// One section per GPU: name, clocks and throttle reason; a braille
/// utilization graph; memory bars with history; power against its limit.
fn gpuBox(app: *App, r: Rect, gd: []const tui.GpuDesc) void {
    const s = &app.scr;
    const in = box(s, r, c_gpu, "⁴", "gpu");
    if (in.r.w < 12 or in.r.h < 2 or gd.len == 0) return;
    const hs = in.r.h / gd.len;
    for (gd, 0..) |g, gi| gpuSection(app, in.sub(0, gi * hs, in.r.w, hs), g, gi);
}

fn gpuSection(app: *App, g: Reg, gdesc: tui.GpuDesc, gi: usize) void {
    if (g.r.h == 0) return;
    const d = &app.dir;
    const pre = gdesc.prefix[0..gdesc.plen];
    var k: [6][32]u8 = undefined;
    const util = d.get(fmt(&k[0], "{s}.u", .{pre}));
    const temp = if (gdesc.kind == .amd) d.get("t.agpu") orelse d.get(fmt(&k[1], "{s}.t", .{pre})) else d.get(fmt(&k[1], "{s}.t", .{pre}));
    const watts: ?f64 = switch (gdesc.kind) {
        .nvidia => d.get(fmt(&k[2], "{s}.pw", .{pre})),
        .amd => d.get("p.apu.gfx") orelse d.get(fmt(&k[2], "{s}.pw", .{pre})),
        .apple => d.get("p.gpu"),
    };
    const limit = d.get(fmt(&k[3], "{s}.pl", .{pre}));
    // row 0: name · util % · temp   ...   SM clock · throttle
    var x = g.text(0, 0, gdesc.name, bold);
    var pb: [8]u8 = undefined;
    x += 1;
    x += g.text(x, 0, if (util) |u| fmt(&pb, "{d:.0}%", .{u}) else "n/a", pctStyle(util));
    if (temp) |t| {
        var tb: [16]u8 = undefined;
        x += 1;
        x += g.text(x, 0, fmt(&tb, "{d:.0}°C", .{t}), tempStyle(t));
    }
    if (gdesc.kind == .nvidia) if (d.get(fmt(&k[4], "{s}.sm", .{pre}))) |clk| {
        const thr: u32 = if (d.get(fmt(&k[5], "{s}.thr", .{pre}))) |v| @intFromFloat(v) else 0;
        const why: []const u8 = if (thr & 0x20 != 0 or thr & 0x40 != 0) " thermal throttle" else if (thr & 0x4 != 0) " power cap" else "";
        var cb: [48]u8 = undefined;
        const t = fmt(&cb, "{d:.0} MHz{s}", .{ clk, why });
        if (x + 2 + ulen(t) <= g.r.w) g.textR(g.r.w, 0, t, if (why.len > 0) warn_st else label_st);
    };
    // memory rows: VRAM/GMEM/SHRD
    const mems = switch (gdesc.kind) {
        .nvidia => [_][3][]const u8{ .{ "VRAM", "mem", "memt" }, .{ "", "", "" } },
        .amd => [_][3][]const u8{ .{ "VRAM", "vram", "vramt" }, .{ "SHRD", "gtt", "gttt" } },
        .apple => [_][3][]const u8{ .{ "GMEM", "mem", "memt" }, .{ "", "", "" } },
    };
    var nmem: usize = 0;
    for (mems) |m| {
        if (m[0].len > 0 and d.get(fmt(&k[0], "{s}.{s}", .{ pre, m[2] })) != null) nmem += 1;
    }
    const fixed = 1 + nmem + 1; // name row, memory rows, power row
    const gh = g.r.h -| fixed;
    var y: usize = 1;
    if (gh > 0) {
        const src = pick(app, &app.h_gpu[gi], app.z.gpu[gi][0..app.z.n]);
        g.graphAt(0, y, g.r.w, gh, src, .{});
        y += gh;
    }
    for (mems) |m| {
        if (m[0].len == 0 or y >= g.r.h) continue;
        const used = d.get(fmt(&k[0], "{s}.{s}", .{ pre, m[1] })) orelse continue;
        const total = d.get(fmt(&k[1], "{s}.{s}", .{ pre, m[2] })) orelse continue;
        if (total <= 0) continue;
        meterLine(g.sub(0, y, g.r.w, 1), m[0], 100 * used / total, track(app, fmt(&k[2], "{s}.{s}", .{ pre, m[1] })), total, blk: {
            var b1: [16]u8 = undefined;
            var b2: [16]u8 = undefined;
            break :blk fmt(&k[3], "{s}/{s}", .{ mib(&b1, used), mib(&b2, total) });
        });
        y += 1;
    }
    if (y < g.r.h) if (watts) |w| {
        var wb: [16]u8 = undefined;
        var rb: [40]u8 = undefined;
        const right = if (limit) |l| fmt(&rb, "{s} of {d:.0}W", .{ tui.wattsStr(&wb, w), l }) else tui.wattsStr(&wb, w);
        const gg = g.sub(0, y, g.r.w, 1);
        _ = gg.text(0, 0, "PWR", bold);
        const rw = ulen(right);
        if (limit) |l| {
            if (gg.r.w > 5 + rw + 6) gg.meterAt(5, 0, gg.r.w - 5 - rw - 1, 100 * w / @max(l, 1));
        }
        gg.textR(gg.r.w, 0, right, plain);
    };
}

/// "LBL ■■■■■■ 31% ⣀⣤⣶ right": meter, % and an optional history (top = `top`).
fn meterLine(g: Reg, label: []const u8, pct: ?f64, hist: Src, top: f64, right: []const u8) void {
    const w = g.r.w;
    _ = g.text(0, 0, label, bold);
    const lw = ulen(label) + 1;
    const rw = ulen(right);
    const room = w -| (lw + 5 + 1 + rw);
    const spark: usize = if (hist != .none and room >= 20) room / 3 else 0;
    const mw = room -| (if (spark > 0) spark + 1 else 0);
    if (mw > 0) g.meterAt(lw, 0, mw, pct);
    var pb: [8]u8 = undefined;
    g.textR(lw + mw + 5, 0, if (pct) |p| fmt(&pb, "{d:.0}%", .{p}) else "n/a", pctStyle(pct));
    if (spark > 0) g.graphAt(lw + mw + 6, 0, spark, 1, hist, .{ .top = top, .color = .value });
    g.textR(w, 0, right, plain);
}

// ---------------------------------------------------------------- power

/// Total watts and its source, battery, a braille history, the per-part
/// bars, the cost line (or the zoom window's kWh and cost) and any note.
fn powerBox(app: *App, r: Rect, pw: *const tui.Power) void {
    const s = &app.scr;
    const in = box(s, r, c_pwr, "⁵", "power");
    if (in.r.w < 12 or in.r.h < 1) return;
    const d = &app.dir;
    var wb: [16]u8 = undefined;
    var lb: [96]u8 = undefined;
    var x = in.text(0, 0, "↯ ", warn_st);
    if (pw.total) |t| {
        x += in.text(x, 0, tui.wattsStr(&wb, t), bold);
        x += in.text(x, 0, fmt(&lb, " total · {s}", .{pw.label}), label_st);
    } else x += in.text(x, 0, "total n/a", label_st);
    if (d.get("batt")) |b| {
        var eb: [32]u8 = undefined;
        const e = fmt(&eb, "batt {d:.0}%{s}", .{ b, if ((d.get("ac") orelse 0) > 0) " AC" else "" });
        if (x + 2 + ulen(e) <= in.r.w) in.textR(in.r.w, 0, e, label_st);
    }
    // bottom-up: note, cost, parts; the graph takes what is left
    const price = app.info.num("price_per_kwh");
    const has_cost = price != null and (app.zoomed() or pw.total != null);
    const has_note = pw.note.len > 0;
    const tail = @as(usize, if (has_cost) 1 else 0) + @as(usize, if (has_note) 1 else 0);
    const parts_rows = @min(pw.n, in.r.h -| (1 + tail));
    const gh = in.r.h -| (1 + parts_rows + tail);
    var y: usize = 1;
    if (gh > 0) {
        const src = pick(app, &app.h_watts, app.z.watts[0..app.z.n]);
        var limits: f64 = 0;
        for (pw.parts[0..pw.n]) |pt| limits += pt.limit orelse 0;
        const top = graph.niceTop(@max(@max(src.max(2 * in.r.w), limits), 1));
        in.graphAt(0, y, in.r.w, gh, src, .{ .top = top });
        var tb: [16]u8 = undefined;
        if (in.r.w > 10) _ = in.text(0, y, tui.wattsStr(&tb, top), label_st);
        y += gh;
    }
    var ref: f64 = pw.total orelse 1;
    var lw: usize = 4;
    for (pw.parts[0..pw.n]) |pt| {
        ref = @max(ref, pt.w orelse 0);
        lw = @max(lw, pt.label.len);
    }
    for (pw.parts[0..parts_rows]) |pt| {
        const g = in.sub(0, y, in.r.w, 1);
        y += 1;
        _ = g.text(0, 0, pt.label, bold);
        const w = pt.w orelse {
            g.textR(g.r.w, 0, "n/a", label_st);
            continue;
        };
        var rb: [40]u8 = undefined;
        var vb: [16]u8 = undefined;
        const share = if (pt.limit) |l| fmt(&rb, "{s} of {d:.0}W", .{ tui.wattsStr(&vb, w), l }) else if (pw.total != null) fmt(&rb, "{s} {d:3.0}%", .{ tui.wattsStr(&vb, w), 100 * w / ref }) else tui.wattsStr(&vb, w);
        const rw = ulen(share);
        if (g.r.w > lw + 1 + rw + 2) g.meterAt(lw + 1, 0, g.r.w - lw - 1 - rw - 1, 100 * w / (pt.limit orelse ref));
        g.textR(g.r.w, 0, share, plain);
    }
    if (has_cost and y < in.r.h) {
        const cur = app.info.get("currency") orelse "$";
        var cb: [128]u8 = undefined;
        const line = if (app.zoomed())
            fmt(&cb, "{s} window: {d:.2} kWh = {s}{d:.2} ({s}{d:.2}/kWh)", .{ tui.mode_name[@intFromEnum(app.mode)], app.z.kwh, cur, app.z.kwh * price.?, cur, price.? })
        else blk: {
            const t = pw.total.?;
            const wall_known = std.mem.eql(u8, pw.label, "whole Mac");
            const base = app.info.num("baseline_watts") orelse 30;
            const eff = app.info.num("psu_efficiency") orelse 0.9;
            const plug = d.get("p.wall");
            const wall = if (plug) |pl| pl else if (wall_known) t else (t + base) / eff;
            break :blk fmt(&cb, "{s}{d:.3}/h · {s}{d:.2}/day at {s}{d:.0}W{s}", .{ cur, wall / 1000 * price.?, cur, wall * 24 / 1000 * price.?, if (plug != null or wall_known) "" else "≈", wall, if (plug != null) " wall" else if (wall_known) "" else " wall est." });
        };
        _ = in.text(0, y, line, label_st);
        y += 1;
    }
    if (has_note and y < in.r.h) _ = in.text(0, y, pw.note, label_st);
}

/// "E 36% P 27% · max c2 57% · 3 of 12 ≥90%" (the classic CPU detail line).
fn coreSummary(app: *App, buf: []u8, nc: usize) []const u8 {
    if (nc == 0) return "";
    const d = &app.dir;
    var top: usize = 0;
    var topv: f64 = -1;
    var hot: usize = 0;
    for (0..nc) |i| {
        var nb: [16]u8 = undefined;
        const v = d.get(nameIdx(&nb, "c.{d}", i)) orelse 0;
        if (v > topv) {
            topv = v;
            top = i;
        }
        if (v >= 90) hot += 1;
    }
    var eb: [40]u8 = undefined;
    const ep: []const u8 = if (d.get("cpu.e")) |e| (if (d.get("cpu.p")) |pp| fmt(&eb, "E {d:.0}% P {d:.0}% · ", .{ e, pp }) else "") else "";
    var hb: [32]u8 = undefined;
    const hots: []const u8 = if (hot > 0) fmt(&hb, " · {d} of {d} ≥90%", .{ hot, nc }) else "";
    return fmt(buf, "{s}max c{d} {d:.0}%{s}", .{ ep, top, topv, hots });
}

fn countCores(app: *App) usize {
    var n: usize = 0;
    while (n < 512) : (n += 1) {
        var nb: [16]u8 = undefined;
        if (app.dir.map.get(nameIdx(&nb, "c.{d}", n)) == null) break;
    }
    return n;
}

fn cpuWatts(app: *App) ?f64 {
    const d = &app.dir;
    return d.get("p.pkg") orelse d.get("p.apu.cpu") orelse (if (d.get("p.sys") != null or d.get("p.gpu") != null) d.get("p.cpu") else null);
}

fn coreTemp(app: *App, i: usize) ?f64 {
    var nb: [16]u8 = undefined;
    return app.dir.get(nameIdx(&nb, "t.c.{d}", i)) orelse app.dir.get("t.cpu");
}

const GpuRow = struct { label: []const u8, util: ?f64, used: ?f64, total: ?f64, temp: ?f64, watts: ?f64, gi: usize };

fn gpuRows(app: *App, out: []GpuRow, lb: [][8]u8) usize {
    var gd: [tui.max_gpus]tui.GpuDesc = undefined;
    const ng = app.gpus(&gd);
    const d = &app.dir;
    var n: usize = 0;
    for (gd[0..ng], 0..) |g, gi| {
        if (n == out.len) break;
        const pre = g.prefix[0..g.plen];
        var k: [4][32]u8 = undefined;
        var row = GpuRow{ .label = if (ng > 1) fmt(&lb[n], "GPU{d}", .{gi}) else "GPU", .util = null, .used = null, .total = null, .temp = null, .watts = null, .gi = gi };
        row.util = d.get(fmt(&k[0], "{s}.u", .{pre}));
        switch (g.kind) {
            .nvidia => {
                row.used = d.get(fmt(&k[1], "{s}.mem", .{pre}));
                row.total = d.get(fmt(&k[2], "{s}.memt", .{pre}));
                row.temp = d.get(fmt(&k[3], "{s}.t", .{pre}));
                row.watts = d.get(fmt(&k[0], "{s}.pw", .{pre}));
            },
            .amd => {
                row.used = d.get(fmt(&k[1], "{s}.vram", .{pre}));
                row.total = d.get(fmt(&k[2], "{s}.vramt", .{pre}));
                row.temp = d.get("t.agpu") orelse d.get(fmt(&k[3], "{s}.t", .{pre}));
                row.watts = d.get("p.apu.gfx") orelse d.get(fmt(&k[0], "{s}.pw", .{pre}));
            },
            .apple => {
                row.used = d.get(fmt(&k[1], "{s}.mem", .{pre}));
                row.total = d.get(fmt(&k[2], "{s}.memt", .{pre}));
                row.temp = d.get(fmt(&k[3], "{s}.t", .{pre}));
                row.watts = d.get("p.gpu");
            },
        }
        out[n] = row;
        n += 1;
    }
    return n;
}

fn cpuBox(app: *App, r: Rect, narrow: bool) void {
    const s = &app.scr;
    const d = &app.dir;
    const in = box(s, r, c_cpu, "¹", "cpu");
    if (in.r.w == 0 or in.r.h == 0) return;
    // border: host, clock, power, zoom
    {
        var x: usize = 9;
        const host = app.hostName();
        if (x + ulen(host) + 3 < r.w) {
            borderText(s, r, x, 0, " ", plain);
            borderText(s, r, x + 1, 0, host, bold);
            borderText(s, r, x + 1 + ulen(host), 0, " ", plain);
            x += ulen(host) + 2;
            var cb: [48]u8 = undefined;
            const cl = app.cachedLabel(&cb);
            if (cl.len > 0 and x + ulen(cl) + 30 < r.w) {
                borderText(s, r, x - 1, 0, cl, label_st);
                x += ulen(cl);
            }
        }
        var cb: [16]u8 = undefined;
        const tm = sys.localTm(if (app.last_t > 0) app.last_t else sys.now());
        const clock = fmt(&cb, " {d:0>2}:{d:0>2}:{d:0>2} ", .{ @as(u32, @intCast(tm.hour)), @as(u32, @intCast(tm.min)), @as(u32, @intCast(tm.sec)) });
        const cx = (r.w -| ulen(clock)) / 2;
        if (cx > x) borderText(s, r, cx, 0, clock, bold);
        var zb: [32]u8 = undefined;
        const z = fmt(&zb, " - {s} + ", .{tui.mode_name[@intFromEnum(app.mode)]});
        const zx = r.w -| (ulen(z) + 2);
        if (zx > cx + ulen(clock) + 1) borderText(s, r, zx, 0, z, label_st);
        var pb: [24]u8 = undefined;
        var wb: [16]u8 = undefined;
        const pw = app.power(&app.dir).total;
        if (pw) |w| {
            const t = fmt(&pb, " ↯{s} ", .{tui.wattsStr(&wb, w)});
            const px = zx -| (ulen(t) + 1);
            if (px > cx + ulen(clock) + 1) borderText(s, r, px, 0, t, st(graph.gradient(0.5)));
        }
        if (app.info.num("boot")) |boot| {
            var ub: [32]u8 = undefined;
            const now = if (app.last_t > 0) app.last_t else sys.now();
            var ub2: [40]u8 = undefined;
            const u = fmt(&ub2, " {s} ", .{uptimeStr(&ub, now - @as(i64, @intFromFloat(boot)))});
            borderText(s, r, r.w -| (ulen(u) + 2), r.h - 1, u, label_st);
        }
    }
    if (app.zoomed()) {
        var tb1: [24]u8 = undefined;
        var tb2: [24]u8 = undefined;
        var zb: [80]u8 = undefined;
        const zl = fmt(&zb, " {s} → {s} ({s}) ", .{ sys.fmtLocal(&tb1, app.z.start)[5..], sys.fmtLocal(&tb2, app.z.end)[5..], app.z.tier[0..app.z.tier_len] });
        borderText(s, r, 2, r.h - 1, zl, warn_st);
    }
    const nc = countCores(app);
    var gr: [tui.max_gpus]GpuRow = undefined;
    var glb: [tui.max_gpus][8]u8 = undefined;
    const ng = gpuRows(app, &gr, &glb);
    const has_load = d.get("load1") != null;
    const cpu_src = pick(app, &app.h_cpu, app.z.cpu[0..app.z.n]);

    if (narrow) {
        // graph on top, then the CPU line, compact per-core numbers, GPUs, load
        const w = in.r.w;
        const num_rows = coreNumberRows(app, nc, w);
        var lines = 1 + num_rows + ng + @as(usize, if (has_load) 1 else 0);
        const summary_on = nc > 0 and in.r.h >= lines + 4;
        if (summary_on) lines += 1;
        const gh = if (in.r.h > lines + 1) in.r.h - lines else 1;
        in.graphAt(0, 0, w, gh, cpu_src, .{});
        var y = gh;
        if (y < in.r.h) {
            cpuLine(app, in.sub(0, y, w, 1), cpu_src);
            y += 1;
        }
        if (y < in.r.h) y += coreNumbers(app, in.sub(0, y, w, in.r.h - y), nc);
        if (summary_on and y < in.r.h) {
            var sb: [128]u8 = undefined;
            _ = in.text(0, y, coreSummary(app, &sb, nc), label_st);
            y += 1;
        }
        for (gr[0..ng]) |g| {
            if (y >= in.r.h) break;
            gpuLine(app, in.sub(0, y, w, 1), g);
            y += 1;
        }
        if (has_load and y < in.r.h) loadLine(app, in.sub(0, y, w, 1));
        return;
    }

    // info panel on the right: inner box with model and frequency
    var lwb: [8]u8 = undefined;
    const lw = ulen(nameIdx(&lwb, "C{d}", nc -| 1));
    const fixed_rows = 1 + ng + @as(usize, if (has_load) 1 else 0);
    const rows_avail = @max(1, in.r.h -| (2 + fixed_rows));
    const cols = @max(1, (nc + rows_avail - 1) / rows_avail);
    // from the directory, so the panel width does not follow the values
    const have_temp = d.map.contains("t.cpu") or d.map.contains("t.c.0");
    const max_panel = in.r.w * 55 / 100;
    var gw: usize = 0;
    var temp_on = false;
    var panel_w: usize = 0;
    const gws = [_]usize{ 8, 6, 4, 0 };
    outer: for ([_]bool{ true, false }) |tmp| {
        if (tmp and !have_temp) continue;
        for (gws) |g| {
            const ew = lw + 1 + g + (if (g > 0) @as(usize, 1) else 0) + 4 + (if (tmp) @as(usize, 4) else 0);
            const pw = cols * ew + (cols - 1) + 2;
            if (pw <= max_panel) {
                gw = g;
                temp_on = tmp;
                panel_w = pw;
                break :outer;
            }
        }
    }
    if (panel_w == 0) panel_w = max_panel; // cores are cut; still show what fits
    panel_w = @max(panel_w, @min(42, max_panel));
    const graph_w = in.r.w - panel_w;
    in.graphAt(0, 0, graph_w, in.r.h, cpu_src, .{});
    const pr = Rect{ .x = in.r.x + graph_w, .y = in.r.y, .w = panel_w, .h = in.r.h };
    var title_b: [96]u8 = undefined;
    var fb: [24]u8 = undefined;
    const freq: []const u8 = if (d.get("cpu.mhz")) |m| (if (m >= 1000) fmt(&fb, " {d:.1} GHz", .{m / 1000}) else fmt(&fb, " {d:.0} MHz", .{m})) else "";
    const model = app.info.get("cpu") orelse "CPU";
    const title = fmt(&title_b, "{s}{s}", .{ model[0..@min(model.len, panel_w -| (ulen(freq) + 6))], freq });
    const pin = box(s, pr, c_inner, "", title);
    if (pin.r.w == 0) return;
    {
        var sb: [128]u8 = undefined;
        var sb2: [132]u8 = undefined;
        const sum = coreSummary(app, &sb, nc);
        if (sum.len > 0) borderText(s, pr, 1, pr.h - 1, fmt(&sb2, " {s} ", .{sum}), label_st);
    }
    var y: usize = 0;
    cpuLine(app, pin.sub(0, y, pin.r.w, 1), cpu_src);
    y += 1;
    // cores in columns
    const core_rows = @min(rows_avail, pin.r.h -| fixed_rows);
    if (core_rows > 0 and nc > 0) {
        const ew = (pin.r.w + 1) / cols -| 1;
        // spare width goes to the per-core history (up to 16 cells)
        const base = lw + 1 + 1 + 4 + (if (temp_on) @as(usize, 4) else 0);
        if (ew >= base + 3) gw = @min(16, ew - base - 1) else if (ew < base + gw + 1) gw = 0;
        for (0..nc) |i| {
            const col = i / core_rows;
            const row = i % core_rows;
            if (col >= cols) break;
            coreEntry(app, pin.sub(col * (ew + 1), y + row, ew, 1), i, lw, gw, temp_on);
        }
        y += @min(core_rows, nc);
    }
    for (gr[0..ng]) |g| {
        if (y >= pin.r.h) break;
        gpuLine(app, pin.sub(0, y, pin.r.w, 1), g);
        y += 1;
    }
    if (has_load and y < pin.r.h) loadLine(app, pin.sub(0, y, pin.r.w, 1));
}

/// "CPU ■■■■■■  45% ⣀⣤⣶ 65°C 80W": meter, %, a short history, temperature
/// and package power, dropping the history first when narrow.
fn cpuLine(app: *App, g: Reg, src: Src) void {
    const d = &app.dir;
    const w = g.r.w;
    const cpu = d.get("cpu");
    var tb: [16]u8 = undefined;
    var wb: [16]u8 = undefined;
    var wb2: [16]u8 = undefined;
    const temp: []const u8 = if (d.get("t.cpu")) |t| fmt(&tb, "{d:.0}°C", .{t}) else "";
    const watts: []const u8 = if (cpuWatts(app)) |x| fmt(&wb2, "{s}", .{tui.wattsStr(&wb, x)}) else "";
    var right: usize = 5; // " 100%"
    if (temp.len > 0) right += 1 + ulen(temp);
    if (watts.len > 0) right += 1 + ulen(watts);
    const room = w -| (4 + right);
    const spark = if (room >= 16) room * 2 / 5 else 0;
    const mw = room -| (spark + @as(usize, if (spark > 0) 1 else 0));
    _ = g.text(0, 0, "CPU", bold);
    if (mw > 0) g.meterAt(4, 0, mw, cpu);
    var x = 4 + mw;
    var pb: [8]u8 = undefined;
    const pct = if (cpu) |v| fmt(&pb, "{d:.0}%", .{v}) else "n/a";
    g.textR(x + 5, 0, pct, pctStyle(cpu));
    x += 5;
    if (spark > 0) {
        g.graphAt(x + 1, 0, spark, 1, src, .{ .color = .value });
        x += spark + 1;
    }
    if (temp.len > 0) {
        x += 1;
        x += g.text(x, 0, temp, tempStyle(d.get("t.cpu").?));
    }
    if (watts.len > 0 and x + 1 + ulen(watts) <= w) _ = g.text(x + 1, 0, watts, label_st);
}

fn coreEntry(app: *App, g: Reg, i: usize, lw: usize, gw: usize, temp_on: bool) void {
    var nb: [16]u8 = undefined;
    var lb: [8]u8 = undefined;
    _ = g.text(0, 0, nameIdx(&lb, "C{d}", i), label_st);
    var x = lw + 1;
    const name = nameIdx(&nb, "c.{d}", i);
    if (gw > 0) {
        g.graphAt(x, 0, gw, 1, track(app, name), .{ .color = .value });
        x += gw + 1;
    }
    const v = app.dir.get(name);
    var pb: [8]u8 = undefined;
    g.textR(x + 4, 0, if (v) |p| fmt(&pb, "{d:.0}%", .{p}) else "-", pctStyle(v));
    x += 4;
    if (temp_on) if (coreTemp(app, i)) |t| {
        var tb: [8]u8 = undefined;
        g.textR(x + 4, 0, fmt(&tb, "{d:.0}°", .{t}), tempStyle(t));
    };
}

/// Per-core percentages as compact numbers ("51 50 │ 72 53 ..."), wrapping.
fn coreNumberRows(app: *App, nc: usize, w: usize) usize {
    var rows: usize = 1;
    var x: usize = 0;
    const brk: ?usize = if (app.info.num("cores.e")) |e| @intFromFloat(e) else null;
    for (0..nc) |i| {
        var nb: [16]u8 = undefined;
        const v = app.dir.get(nameIdx(&nb, "c.{d}", i)) orelse 0;
        const len: usize = if (v >= 99.5) 3 else if (v >= 9.5) 2 else 1;
        const need = (if (x > 0) @as(usize, 1) else 0) + (if (brk != null and brk.? == i and i > 0) @as(usize, 2) else 0) + len;
        if (x > 0 and x + need > w) {
            rows += 1;
            x = 0;
        }
        x += need;
    }
    return if (nc == 0) 0 else rows;
}

fn coreNumbers(app: *App, g: Reg, nc: usize) usize {
    if (nc == 0) return 0;
    var x: usize = 0;
    var y: usize = 0;
    const brk: ?usize = if (app.info.num("cores.e")) |e| @intFromFloat(e) else null;
    for (0..nc) |i| {
        var nb: [16]u8 = undefined;
        const v = app.dir.get(nameIdx(&nb, "c.{d}", i));
        var tb: [8]u8 = undefined;
        const t = fmt(&tb, "{d:.0}", .{std.math.clamp(v orelse 0, 0, 100)});
        const sep = brk != null and brk.? == i and i > 0;
        const need = (if (x > 0) @as(usize, 1) else 0) + (if (sep) @as(usize, 2) else 0) + t.len;
        if (x > 0 and x + need > g.r.w) {
            y += 1;
            x = 0;
        }
        if (y >= g.r.h) return y;
        if (x > 0) x += 1;
        if (sep) {
            g.put(x, y, 0x2502, label_st);
            x += 2;
        }
        x += g.text(x, y, t, pctStyle(v));
    }
    return y + 1;
}

fn gpuLine(app: *App, g: Reg, row: GpuRow) void {
    _ = app;
    const w = g.r.w;
    var mb: [32]u8 = undefined;
    var b1: [16]u8 = undefined;
    var b2: [16]u8 = undefined;
    const mem: []const u8 = if (row.used) |u| (if (row.total) |t| fmt(&mb, "{s}/{s}", .{ mib(&b1, u), mib(&b2, t) }) else "") else "";
    var tb: [16]u8 = undefined;
    const temp: []const u8 = if (row.temp) |t| fmt(&tb, "{d:.0}°C", .{t}) else "";
    var wb: [16]u8 = undefined;
    const watts: []const u8 = if (row.watts) |x| tui.wattsStr(&wb, x) else "";
    const lw = @max(4, ulen(row.label) + 1);
    // fields dropped from the right when narrow: watts, temp, memory
    var parts = [_][]const u8{ mem, temp, watts };
    var right: usize = 5;
    for (parts) |p| if (p.len > 0) {
        right += 1 + ulen(p);
    };
    var k: usize = parts.len;
    while (k > 0 and lw + 8 + right > w) {
        k -= 1;
        if (parts[k].len > 0) right -= 1 + ulen(parts[k]);
        parts[k] = "";
    }
    const mw = w -| (lw + right);
    _ = g.text(0, 0, row.label, bold);
    if (mw > 0) g.meterAt(lw, 0, mw, row.util);
    var x = lw + mw;
    var pb: [8]u8 = undefined;
    g.textR(x + 5, 0, if (row.util) |u| fmt(&pb, "{d:.0}%", .{u}) else "n/a", pctStyle(row.util));
    x += 5;
    for (parts, 0..) |p, i| {
        if (p.len == 0) continue;
        x += 1;
        const sty = if (i == 1) tempStyle(row.temp.?) else label_st;
        x += g.text(x, 0, p, sty);
    }
}

fn loadLine(app: *App, g: Reg) void {
    const d = &app.dir;
    var lb: [64]u8 = undefined;
    const l1 = d.get("load1") orelse return;
    const t = if (d.get("load5")) |l5|
        fmt(&lb, "{d:.2} {d:.2} {d:.2}", .{ l1, l5, d.get("load15") orelse 0 })
    else
        fmt(&lb, "{d:.2}", .{l1});
    const x = g.text(0, 0, "Load avg: ", label_st);
    const nc: f64 = app.info.num("cores") orelse 1;
    _ = g.text(x, 0, t, pctStyle(100 * l1 / @max(nc, 1)));
}

// ---------------------------------------------------------------- memory

const MemItem = struct { label: []const u8, series: []const u8 };

// Memory kinds of the merged view, bottom of the stack first (vitals'
// classic colours, as truecolour).
const mem_inks = [4]Ink{ Ink.rgb(0xe0, 0xc0, 0x40), Ink.rgb(0xe0, 0x50, 0x50), Ink.rgb(0xc0, 0x60, 0xd0), Ink.rgb(0x40, 0xc0, 0xd0) };
const mem_names = [4][]const u8{ "app", "wired", "comp", "cache" };

fn memBox(app: *App, r: Rect) void {
    const s = &app.scr;
    const d = &app.dir;
    const in = box(s, r, c_mem, "²", "mem");
    if (in.r.w < 8 or in.r.h == 0) return;
    if (d.get("psi.mem")) |pm| if (pm >= 1) {
        var pb: [64]u8 = undefined;
        borderText(s, r, 2, r.h - 1, fmt(&pb, " memory pressure {d:.0}% stalled · io {d:.0}% ", .{ pm, d.get("psi.io") orelse 0 }), warn_st);
    };
    const total = d.get("mem.total") orelse {
        _ = in.text(0, 0, "no memory data", label_st);
        return;
    };
    if (app.mem_split) return memSplit(app, in, total);
    // segment values: app, wired, comp (mem.comp or zram), cache (capped)
    const comp_name: ?[]const u8 = if (d.map.contains("mem.comp")) "mem.comp" else if (d.map.contains("zram.mem")) "zram.mem" else null;
    var v: [4]f64 = .{ d.get("mem.app") orelse 0, d.get("mem.wired") orelse 0, if (comp_name) |c| d.get(c) orelse 0 else 0, 0 };
    const free = d.get("mem.free") orelse 0;
    const rest = @max(0, total - v[0] - v[1] - v[2] - free);
    v[3] = @min(d.get("mem.cache") orelse rest, rest);
    const used = v[0] + v[1] + v[2];
    const pct = 100 * used / @max(total, 1);
    // row 0: RAM ■■■■■■■■■■ 38% 23.5G/62.7G
    var b1: [16]u8 = undefined;
    var b2: [16]u8 = undefined;
    var tb: [40]u8 = undefined;
    const right = fmt(&tb, "{s}/{s}", .{ mib(&b1, used), mib(&b2, total) });
    _ = in.text(0, 0, "RAM", bold);
    const bw = in.r.w -| (4 + 5 + ulen(right) + 1);
    if (bw > 0) {
        var acc: f64 = 0;
        var drawn: usize = 0;
        for (0..4) |k| {
            if (k == 2 and comp_name == null) continue;
            acc += v[k];
            const upto: usize = @intFromFloat(@round(std.math.clamp(acc / total, 0, 1) * @as(f64, @floatFromInt(bw))));
            while (drawn < upto) : (drawn += 1) in.put(4 + drawn, 0, 0x25A0, .{ .fg = mem_inks[k] });
        }
        while (drawn < bw) : (drawn += 1) in.put(4 + drawn, 0, 0x25A0, .{ .fg = graph.meter_bg });
    }
    var pb: [8]u8 = undefined;
    in.textR(4 + bw + 5, 0, fmt(&pb, "{d:.0}%", .{pct}), pctStyle(pct));
    in.textR(in.r.w, 0, right, plain);
    if (in.r.h < 2) return;
    // legend, wrapped onto a second row when the box is narrow:
    // ■app 18.6G ■wired 1.5G ■comp 3.4G ■cache 37.6G free 1.5G
    var x: usize = 0;
    var ly: usize = 1;
    for (0..5) |k| {
        if (k == 2 and comp_name == null) continue;
        var hb: [16]u8 = undefined;
        var lb: [32]u8 = undefined;
        const t = if (k < 4) fmt(&lb, "{s} {s}", .{ mem_names[k], mib(&hb, v[k]) }) else fmt(&lb, "free {s}", .{mib(&hb, free)});
        const need = ulen(t) + @as(usize, if (k < 4) 1 else 0);
        if (x > 0 and x + need > in.r.w) {
            if (ly + 1 >= in.r.h -| 1) break;
            ly += 1;
            x = 0;
        }
        if (k < 4) x += in.text(x, ly, "■", .{ .fg = mem_inks[k] });
        x += in.text(x, ly, t, label_st) + 1;
    }
    if (in.r.h < ly + 2) return;
    // the rest: the same stack over time, as a braille area chart
    const srcs = [4]Src{ track(app, "mem.app"), track(app, "mem.wired"), if (comp_name) |c| track(app, c) else .none, track(app, "mem.cache") };
    stackedGraph(in.sub(0, ly + 1, in.r.w, in.r.h - ly - 1), &srcs, &mem_inks, total);
}

/// Braille stacked area chart: each sample stacks srcs[0..] from the
/// bottom; a cell takes the colour of the segment covering most of its dots.
fn stackedGraph(g: Reg, srcs: []const Src, inks: []const Ink, top: f64) void {
    const w = g.r.w;
    const h = g.r.h;
    if (w == 0 or h == 0 or !(top > 0)) return;
    const n = 2 * w;
    const dots = h * 4;
    var cum: [2][5]usize = undefined;
    for (0..w) |cx| {
        for (0..2) |sub| {
            var acc: f64 = 0;
            cum[sub][0] = 0;
            for (srcs, 0..) |src, k| {
                acc += if (src.at(n, 2 * cx + sub)) |x| @as(f64, x) else 0;
                cum[sub][k + 1] = @intFromFloat(@round(std.math.clamp(acc / top, 0, 1) * @as(f64, @floatFromInt(dots))));
            }
        }
        const ns = srcs.len;
        for (0..h) |row| {
            const base = (h - 1 - row) * 4; // dots below this row
            const fl: u8 = @intCast(@min(4, cum[0][ns] -| base));
            const fr: u8 = @intCast(@min(4, cum[1][ns] -| base));
            var cs = Style{ .bg = graph.bg };
            if (fl == 0 and fr == 0) {
                g.put(cx, row, ' ', cs);
                continue;
            }
            var best: usize = 0;
            var best_n: usize = 0;
            for (0..ns) |k| {
                var cnt: usize = 0;
                for (0..2) |sub| {
                    const lo = @max(cum[sub][k], base);
                    const hi = @min(cum[sub][k + 1], base + 4);
                    cnt += hi -| lo;
                }
                if (cnt > best_n) {
                    best_n = cnt;
                    best = k;
                }
            }
            cs.fg = inks[best];
            g.put(cx, row, graph.cell(fl, fr, .up), cs);
        }
    }
}

/// mem_graphs = "split": one labelled history per kind.
fn memSplit(app: *App, in: Reg, total: f64) void {
    const d = &app.dir;
    const mac = std.mem.eql(u8, app.info.get("os") orelse "", "macos");
    const items: []const MemItem = if (mac) &.{
        .{ .label = "App", .series = "mem.app" },
        .{ .label = "Wired", .series = "mem.wired" },
        .{ .label = "Compressed", .series = "mem.comp" },
        .{ .label = "Cached", .series = "mem.cache" },
        .{ .label = "Free", .series = "mem.free" },
    } else &.{
        .{ .label = "Used", .series = "mem.used" },
        .{ .label = "Available", .series = "mem.avail" },
        .{ .label = "Cached", .series = "mem.cache" },
        .{ .label = "Free", .series = "mem.free" },
    };
    var b: [16]u8 = undefined;
    _ = in.text(0, 0, "Total:", bold);
    in.textR(in.r.w, 0, mib(&b, total), bold);
    const rows = in.r.h - 1;
    const k = items.len;
    const per = rows / k;
    for (items, 0..) |it, i| {
        const v = d.get(it.series);
        const pct = if (v) |x| 100 * x / @max(total, 1) else null;
        var vb: [16]u8 = undefined;
        const val = if (v) |x| mib(&vb, x) else "-";
        var pb: [8]u8 = undefined;
        const ptxt = if (pct) |p| fmt(&pb, "{d:.0}%", .{p}) else "";
        const src = track(app, it.series);
        if (per >= 2) {
            // "Used:      42%      13.3G" then its history below
            const y = 1 + i * per;
            var lb: [16]u8 = undefined;
            const x = in.text(0, y, fmt(&lb, "{s}:", .{it.label}), label_st);
            in.textR(@max(x + 5, 16), y, ptxt, pctStyle(pct));
            in.textR(in.r.w, y, val, plain);
            in.graphAt(0, y + 1, in.r.w, per - 1, src, .{ .top = total, .color = .value });
        } else {
            const y = 1 + i;
            if (y >= in.r.h) break;
            const lw: usize = if (in.r.w >= 30) 12 else 6;
            var lb: [16]u8 = undefined;
            const lab = fmt(&lb, "{s}:", .{it.label[0..@min(it.label.len, lw - 1)]});
            _ = in.text(0, y, lab, label_st);
            in.textR(lw + 4, y, ptxt, pctStyle(pct));
            const vw = ulen(val);
            const gx = lw + 5;
            if (in.r.w > gx + vw + 2) in.graphAt(gx, y, in.r.w - gx - vw - 1, 1, src, .{ .top = total, .color = .value });
            in.textR(in.r.w, y, val, plain);
        }
    }
}

// ---------------------------------------------------------------- disks

fn diskBox(app: *App, r: Rect) void {
    const s = &app.scr;
    const d = &app.dir;
    const in = box(s, r, c_mem, "", "disks");
    if (in.r.w < 12 or in.r.h == 0) return;
    // entries: filesystems, then swap
    var labels: [20][]const u8 = undefined;
    var n: usize = 0;
    for (d.names) |name| {
        if (n == labels.len - 1) break;
        if (!std.mem.startsWith(u8, name, "fs.") or !std.mem.endsWith(u8, name, ".size")) continue;
        labels[n] = name[3 .. name.len - 5];
        n += 1;
    }
    const swap_total = d.get("swap.total") orelse 0;
    const has_swap = swap_total > 0;
    const k = n + @as(usize, if (has_swap) 1 else 0);
    if (k == 0) {
        _ = in.text(0, 0, "no filesystems", label_st);
        return;
    }
    // the only disk, when filesystems do not name theirs (macOS)
    var only_disk: ?[]const u8 = null;
    var ndisk: usize = 0;
    for (d.names) |name| if (std.mem.startsWith(u8, name, "d.") and std.mem.endsWith(u8, name, ".u")) {
        ndisk += 1;
        only_disk = name[2 .. name.len - 2];
    };
    if (ndisk != 1) only_disk = null;
    // disks under no listed filesystem get an I/O-only row (as classic shows them)
    var bare: [16][]const u8 = undefined;
    var nbare: usize = 0;
    if (only_disk == null) for (d.names) |name| {
        if (!std.mem.startsWith(u8, name, "d.") or !std.mem.endsWith(u8, name, ".u") or nbare == bare.len) continue;
        const dev = name[2 .. name.len - 2];
        var claimed = false;
        for (labels[0..n]) |lbl| {
            var kb: [96]u8 = undefined;
            var it = std.mem.splitScalar(u8, app.info.get(fmt(&kb, "fs.{s}.dev", .{lbl})) orelse "", ',');
            while (it.next()) |x| if (std.mem.eql(u8, x, dev)) {
                claimed = true;
            };
        }
        if (!claimed) {
            bare[nbare] = dev;
            nbare += 1;
        }
    };
    const two = in.r.h >= 2 * k + nbare;
    var y: usize = 0;
    for (0..k) |i| {
        if (y >= in.r.h) break;
        const is_swap = i == n;
        const label = if (is_swap) "swap" else labels[i];
        var kb: [96]u8 = undefined;
        const size = if (is_swap) swap_total else d.get(fmt(&kb, "fs.{s}.size", .{label})) orelse 0;
        const used = if (is_swap) d.get("swap.used") orelse 0 else d.get(fmt(&kb, "fs.{s}.used", .{label})) orelse 0;
        const pct: ?f64 = if (size > 0) 100 * used / size else null;
        // I/O of the disks underneath
        var ms = MaxSrc{};
        var rd: f64 = 0;
        var wr: f64 = 0;
        var has_io = false;
        if (!is_swap) {
            var devs_it = std.mem.splitScalar(u8, app.info.get(fmt(&kb, "fs.{s}.dev", .{label})) orelse (only_disk orelse ""), ',');
            while (devs_it.next()) |dev| {
                if (dev.len == 0) continue;
                var nb: [96]u8 = undefined;
                const src = track(app, fmt(&nb, "d.{s}.u", .{dev}));
                if (src == .none) continue;
                if (ms.n < ms.srcs.len) {
                    ms.srcs[ms.n] = src;
                    ms.n += 1;
                }
                has_io = true;
                rd += d.get(fmt(&nb, "d.{s}.r", .{dev})) orelse 0;
                wr += d.get(fmt(&nb, "d.{s}.w", .{dev})) orelse 0;
            }
        }
        var sb: [16]u8 = undefined;
        var ub: [16]u8 = undefined;
        const lw = @min(@max(ulen(label), 4), 10);
        var pb: [8]u8 = undefined;
        const ptxt = if (pct) |p| fmt(&pb, "{d:.0}%", .{p}) else "-";
        if (two) {
            // name  IO ⣀⣤⣶  ▼1.2M ▲300K      1.9T
            _ = in.text(0, y, label[0..@min(label.len, lw)], bold);
            const size_s = mib(&sb, size);
            in.textR(in.r.w, y, size_s, label_st);
            if (has_io) {
                var rb: [40]u8 = undefined;
                var r1: [16]u8 = undefined;
                var r2: [16]u8 = undefined;
                const rates = fmt(&rb, "▼{s} ▲{s}", .{ human(&r1, rd * 1024, ""), human(&r2, wr * 1024, "") });
                const end = in.r.w -| (ulen(size_s) + 1);
                const rx = end -| ulen(rates);
                if (rx > lw + 1) _ = in.text(rx, y, rates, label_st);
                const gx = lw + 4;
                if (rx > gx + 2) {
                    _ = in.text(lw + 1, y, "IO", label_st);
                    in.graphAt(gx, y, rx - gx - 1, 1, &ms, .{ .color = .value });
                }
            }
            if (y + 1 < in.r.h) {
                const x = in.text(0, y + 1, "Used:", label_st);
                in.textR(x + 5, y + 1, ptxt, pctStyle(pct));
                const ustr = mib(&ub, used);
                const mx = x + 6;
                if (in.r.w > mx + ulen(ustr) + 2) in.meterAt(mx, y + 1, in.r.w - mx - ulen(ustr) - 1, pct);
                in.textR(in.r.w, y + 1, ustr, plain);
            }
            y += 2;
        } else {
            // name ■■■■ 45% 420G/1.9T
            _ = in.text(0, y, label[0..@min(label.len, lw)], bold);
            var tb: [40]u8 = undefined;
            const tail = fmt(&tb, "{s}/{s}", .{ mib(&ub, used), mib(&sb, size) });
            const mx = lw + 1;
            const room = in.r.w -| (mx + 5 + ulen(tail) + 1);
            if (room > 0) in.meterAt(mx, y, room, pct);
            in.textR(mx + room + 5, y, ptxt, pctStyle(pct));
            in.textR(in.r.w, y, tail, plain);
            y += 1;
        }
    }
    // name IO ⣀⣤⣶ ▼1.2M ▲300K busy%
    for (bare[0..nbare]) |dev| {
        if (y >= in.r.h) break;
        var nb: [96]u8 = undefined;
        const u = d.get(fmt(&nb, "d.{s}.u", .{dev}));
        const rd = d.get(fmt(&nb, "d.{s}.r", .{dev})) orelse 0;
        const wr = d.get(fmt(&nb, "d.{s}.w", .{dev})) orelse 0;
        const lw = @min(@max(ulen(dev), 4), 10);
        _ = in.text(0, y, dev[0..@min(dev.len, lw)], bold);
        var rb: [48]u8 = undefined;
        var r1: [16]u8 = undefined;
        var r2: [16]u8 = undefined;
        var pb: [8]u8 = undefined;
        const tail = fmt(&rb, "▼{s} ▲{s} {s}", .{ human(&r1, rd * 1024, ""), human(&r2, wr * 1024, ""), if (u) |v| fmt(&pb, "{d:3.0}%", .{v}) else "  -" });
        const tx = in.r.w -| ulen(tail);
        if (tx > lw + 1) in.textR(in.r.w, y, tail, label_st);
        const gx = lw + 4;
        if (tx > gx + 2) {
            _ = in.text(lw + 1, y, "IO", label_st);
            in.graphAt(gx, y, tx - gx - 1, 1, track(app, fmt(&nb, "d.{s}.u", .{dev})), .{ .color = .value });
        }
        y += 1;
    }
}

// ---------------------------------------------------------------- network

fn netBox(app: *App, r: Rect) void {
    const s = &app.scr;
    const d = &app.dir;
    const in = box(s, r, c_net, "³", "net");
    if (in.r.w < 10 or in.r.h < 2) return;
    // physical interfaces: the busiest names the box, totals are summed
    var best: []const u8 = "";
    var best_tot: f64 = -1;
    var rx_tot: ?f64 = null;
    var tx_tot: ?f64 = null;
    for (d.names) |name| {
        if (!std.mem.startsWith(u8, name, "n.") or !std.mem.endsWith(u8, name, ".rxtot")) continue;
        const ifn = name[2 .. name.len - 6];
        const kind = app.ifaceKind(ifn);
        if (!std.mem.eql(u8, kind, "ether") and !std.mem.eql(u8, kind, "wifi")) continue;
        var kb: [96]u8 = undefined;
        const rt = d.get(name) orelse 0;
        const tt = d.get(fmt(&kb, "n.{s}.txtot", .{ifn})) orelse 0;
        rx_tot = (rx_tot orelse 0) + rt;
        tx_tot = (tx_tot orelse 0) + tt;
        if (rt + tt > best_tot) {
            best_tot = rt + tt;
            best = ifn;
        }
    }
    if (best.len == 0) {
        // no totals yet (older daemon): first physical interface with a rate
        for (d.names) |name| if (std.mem.startsWith(u8, name, "n.") and std.mem.endsWith(u8, name, ".rx")) {
            const ifn = name[2 .. name.len - 3];
            const kind = app.ifaceKind(ifn);
            if (std.mem.eql(u8, kind, "ether") or std.mem.eql(u8, kind, "wifi")) {
                best = ifn;
                break;
            }
        };
    }
    if (best.len > 0) {
        var tb: [96]u8 = undefined;
        var kb: [64]u8 = undefined;
        const ip = app.info.get(fmt(&kb, "addr.{s}", .{best})) orelse "";
        const t = if (ip.len > 0) fmt(&tb, " {s} {s} ", .{ best, ip }) else fmt(&tb, " {s} ", .{best});
        borderText(s, r, r.w -| (ulen(t) + 2), 0, t, label_st);
    }
    {
        var ts_rx: ?f64 = null;
        var ts_tx: ?f64 = null;
        for (d.names) |name| {
            if (!std.mem.startsWith(u8, name, "n.") or name.len < 6) continue;
            const is_rx = std.mem.endsWith(u8, name, ".rx");
            if (!is_rx and !std.mem.endsWith(u8, name, ".tx")) continue;
            if (!std.mem.eql(u8, app.ifaceKind(name[2 .. name.len - 3]), "tailscale")) continue;
            const v = (d.get(name) orelse 0) * 1024;
            if (is_rx) ts_rx = (ts_rx orelse 0) + v else ts_tx = (ts_tx orelse 0) + v;
        }
        if (ts_rx != null or ts_tx != null) {
            var a1: [24]u8 = undefined;
            var a2: [24]u8 = undefined;
            var tl: [80]u8 = undefined;
            const t = fmt(&tl, " tailscale ▼{s} ▲{s} ", .{ rateStr(&a1, ts_rx orelse 0), rateStr(&a2, ts_tx orelse 0) });
            borderText(s, r, r.w -| (ulen(t) + 2), r.h - 1, t, label_st);
        }
    }
    const der = app.derive(&app.dir);
    const zoomed = app.zoomed();
    const rx_src = pick(app, &app.h_rx, app.z.rx[0..app.z.n]);
    const tx_src = pick(app, &app.h_tx, app.z.tx[0..app.z.n]);
    // info column on the right when there is room, else below the graph
    const side = in.r.w >= 46;
    const info_w: usize = if (side) 23 else in.r.w;
    const info_rows: usize = if (side) 0 else @as(usize, @min(2, in.r.h -| 2));
    const gw = if (side) in.r.w - info_w - 1 else in.r.w;
    const gh_total = in.r.h - info_rows;
    const up_h = (gh_total + 1) / 2;
    const dn_h = gh_total - up_h;
    const n = 2 * gw;
    const rx_max = rx_src.max(n);
    const tx_max = tx_src.max(n);
    var rtop = niceRate(rx_max);
    var ttop = niceRate(tx_max);
    if (app.net_sync) {
        rtop = @max(rtop, ttop);
        ttop = rtop;
    }
    in.graphAt(0, 0, gw, up_h, rx_src, .{ .top = rtop, .dir = .up });
    in.graphAt(0, up_h, gw, dn_h, tx_src, .{ .top = ttop, .dir = .down });
    var lb1: [24]u8 = undefined;
    var lb2: [24]u8 = undefined;
    if (gw > 12) {
        _ = in.text(0, 0, rateStr(&lb1, rtop), st(c_dl));
        if (dn_h > 0) _ = in.text(0, up_h + dn_h - 1, rateStr(&lb2, ttop), st(c_ul));
    }
    const rx = der.rx orelse 0;
    const tx = der.tx orelse 0;
    if (side) {
        const g = in.sub(gw + 1, 0, info_w, in.r.h);
        const per_dir: usize = @min(4, g.r.h / 2);
        netInfo(g, 0, per_dir, "▼", c_dl, rx, rx_max, rx_tot, zoomed, if (app.net_sync) "sync" else "auto");
        netInfo(g, per_dir + @as(usize, if (g.r.h >= 2 * per_dir + 1) 1 else 0), per_dir, "▲", c_ul, tx, tx_max, tx_tot, zoomed, "");
    } else if (info_rows > 0) {
        var a: [24]u8 = undefined;
        var b: [24]u8 = undefined;
        var line: [96]u8 = undefined;
        const y0 = gh_total;
        const t1 = fmt(&line, "▼ {s}  ▲ {s}", .{ rateStr(&a, rx), rateStr(&b, tx) });
        _ = in.text(0, y0, t1, plain);
        if (info_rows > 1) {
            var c1: [24]u8 = undefined;
            var c2: [24]u8 = undefined;
            var line2: [96]u8 = undefined;
            const t2 = if (rx_tot != null)
                fmt(&line2, "Total ▼ {s} ▲ {s}", .{ mib(&c1, rx_tot.?), mib(&c2, tx_tot orelse 0) })
            else
                fmt(&line2, "Top ▼ {s} ▲ {s}", .{ rateStr(&c1, rx_max), rateStr(&c2, tx_max) });
            _ = in.text(0, y0 + 1, t2, label_st);
        }
    }
}

fn netInfo(g: Reg, y: usize, rows: usize, arrow: []const u8, col: Ink, now: f64, top: f64, total: ?f64, zoomed: bool, mode: []const u8) void {
    if (rows == 0) return;
    var a: [24]u8 = undefined;
    var b: [24]u8 = undefined;
    _ = g.text(0, y, arrow, st(col));
    _ = g.text(2, y, rateStr(&a, now), bold);
    if (mode.len > 0) g.textR(g.r.w, y, mode, label_st);
    if (rows > 1) g.textR(g.r.w, y + 1, mbps(&b, now), label_st);
    if (rows > 2) {
        var c1: [24]u8 = undefined;
        _ = g.text(0, y + 2, if (zoomed) "Peak:" else "Top:", label_st);
        g.textR(g.r.w, y + 2, rateStr(&c1, top), plain);
    }
    if (rows > 3) if (total) |t| {
        var c2: [24]u8 = undefined;
        _ = g.text(0, y + 3, "Total:", label_st);
        g.textR(g.r.w, y + 3, mib(&c2, t), plain);
    };
}

// ---------------------------------------------------------------- tests

const testing = std.testing;

test "plan: boxes tile the screen at every size" {
    const sizes = [_][2]usize{ .{ 200, 55 }, .{ 160, 50 }, .{ 120, 40 }, .{ 80, 30 }, .{ 40, 60 }, .{ 60, 40 }, .{ 40, 24 } };
    for (sizes) |sz| {
        for ([_][2]bool{ .{ true, true }, .{ false, true }, .{ false, false } }) |hp| {
        const p = plan(sz[0], sz[1], hp[0], hp[1]);
        var cover: [200 * 60]u8 = @splat(0);
        for ([_]Rect{ p.cpu, p.mem, p.disks, p.net, p.gpu, p.power }) |r| {
            if (r.h == 0) continue;
            try testing.expect(r.w >= 4 and r.h >= 3);
            try testing.expect(r.x + r.w <= sz[0] and r.y + r.h <= p.footer_y);
            for (r.y..r.y + r.h) |y| for (r.x..r.x + r.w) |x| {
                cover[y * 200 + x] += 1;
            };
        }
        for (0..p.footer_y) |y| for (0..sz[0]) |x| try testing.expectEqual(@as(u8, 1), cover[y * 200 + x]);
        // wide and medium always show every box
        if (sz[0] >= 100) try testing.expect(p.disks.h > 0 and (p.gpu.h > 0) == hp[0] and (p.power.h > 0) == hp[1]);
        }
    }
    try testing.expectEqual(Kind.wide, plan(200, 55, true, true).kind);
    try testing.expectEqual(Kind.wide, plan(160, 50, true, true).kind);
    try testing.expectEqual(Kind.medium, plan(120, 40, true, true).kind);
    try testing.expectEqual(Kind.narrow, plan(80, 30, true, true).kind);
    // narrow at 60x40 still fits all six boxes
    const n = plan(60, 40, true, true);
    try testing.expect(n.gpu.h > 0 and n.power.h > 0 and n.disks.h > 0);
}

test "formatting" {
    var b: [32]u8 = undefined;
    try testing.expectEqualStrings("1.21 MiB/s", rateStr(&b, 1.21 * 1048576));
    try testing.expectEqualStrings("512 B/s", rateStr(&b, 512));
    try testing.expectEqualStrings("10.0 Mbps", mbps(&b, 1.25e6));
    try testing.expectEqualStrings("up 7d 15:28", uptimeStr(&b, 7 * 86400 + 15 * 3600 + 28 * 60 + 5));
    try testing.expectEqualStrings("up 00:05", uptimeStr(&b, 300));
    try testing.expectEqualStrings("10.0 MiB/s", rateStr(&b, niceRate(9.54 * 1048576)));
    try testing.expectEqualStrings("1.00 KiB/s", rateStr(&b, niceRate(0)));
    try testing.expectEqualStrings("500 KiB/s", rateStr(&b, niceRate(300 * 1024)));
    try testing.expectEqualStrings("1.00 MiB/s", rateStr(&b, niceRate(650 * 1024)));
}

test "zoom source resamples the whole window" {
    const z = [_]f32{ 1, 2, 3, 4, 5, 6, 7, 8 };
    const src = Src{ .zoom = &z };
    try testing.expectEqual(@as(?f32, 2), src.at(4, 0)); // max of 1,2
    try testing.expectEqual(@as(?f32, 8), src.at(4, 3));
    try testing.expectEqual(@as(?f32, 1), src.at(16, 0)); // stretched
    try testing.expectEqual(@as(?f32, 8), src.at(16, 15));
}

fn fakeApp(gpa: std.mem.Allocator, cfg: *@import("config.zig").Config, mac: bool) !*App {
    const app = try gpa.create(App);
    app.* = App{
        .gpa = gpa,
        .cfg = cfg,
        .scr = .{ .gpa = gpa },
        .dir = tui.Dir.init(gpa),
        .jobs = @import("jobsview.zig").View.init(gpa),
        .tracks = tui.Tracks.init(gpa),
    };
    try app.hosts.append(gpa, .{ .name = "local", .addr = "/nonexistent" });
    var names: std.ArrayList([]const u8) = .empty;
    defer {
        for (names.items) |x| gpa.free(x);
        names.deinit(gpa);
    }
    const ncores: usize = if (mac) 10 else 12;
    const fixed = [_][]const u8{ "cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w", "d.sda.u", "d.sda.r", "d.sda.w", "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx", "n.eno1.rxtot", "n.eno1.txtot" };
    for (fixed) |f| try names.append(gpa, try gpa.dupe(u8, f));
    for (0..ncores) |i| try names.append(gpa, try std.fmt.allocPrint(gpa, "c.{d}", .{i}));
    try app.dir.reset(names.items.len);
    for (names.items, 0..) |nm, i| {
        try app.dir.set(i, nm, 1);
        app.dir.vals[i] = @intCast(10 + (i * 37) % 90);
    }
    try app.tracks.sync(app.dir.names);
    app.info.set(if (mac)
        "host=mac\nos=macos\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"
    else
        "host=gpu-box\nos=linux\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n");
    for (0..700) |i| {
        app.h_cpu.push(@floatFromInt(i % 100));
        app.h_rx.push(@floatFromInt((i * 7919) % 5_000_000));
        app.h_tx.push(@floatFromInt((i * 104729) % 800_000));
        app.tracks.push(&app.dir);
    }
    app.style = .btop;
    app.have_data = true;
    return app;
}

fn freeApp(app: *App) void {
    const gpa = app.gpa;
    app.scr.deinit();
    app.dir.deinit();
    app.jobs.deinit();
    app.tracks.deinit();
    app.hosts.deinit(gpa);
    gpa.destroy(app);
}

test "btop layout writes stay inside their boxes at every size" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const sizes = [_][2]usize{ .{ 200, 55 }, .{ 160, 50 }, .{ 120, 40 }, .{ 80, 30 }, .{ 40, 60 }, .{ 60, 40 }, .{ 100, 24 }, .{ 150, 24 } };
    for ([_]bool{ false, true }) |mac| {
        const app = try fakeApp(gpa, &cfg, mac);
        defer freeApp(app);
        for (sizes) |sz| {
            try app.scr.resize(sz[0], sz[1]);
            app.scr.clear();
            app.scr.clipped = 0;
            draw(app);
            if (app.scr.clipped != 0) std.debug.print("clipped writes at {d}x{d} mac={}: {d}\n", .{ sz[0], sz[1], mac, app.scr.clipped });
            try testing.expectEqual(@as(usize, 0), app.scr.clipped);
            // the CPU box has its rounded corner and the footer is drawn
            try testing.expectEqual(@as(u21, 0x256D), app.scr.back[0].ch);
            try testing.expect(app.scr.back[(sz[1] - 1) * sz[0]].ch != ' ');
        }
    }
}

test "btop boxes do not move when values change" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, false);
    defer freeApp(app);
    try app.scr.resize(160, 50);
    var first: [160 * 50]bool = undefined;
    for (0..12) |frame| {
        // values that add or drop lines in classic: n/a fields, pressure, parts
        for (app.dir.vals, 0..) |*v, i| v.* = if ((i + frame) % 5 == 0) series_missing else @intCast(5 + (i * 13 + frame * 29) % 95);
        app.scr.clear();
        app.scr.clipped = 0;
        draw(app);
        try testing.expectEqual(@as(usize, 0), app.scr.clipped);
        for (app.scr.back, 0..) |c, i| {
            const corner = c.ch == 0x256D or c.ch == 0x256F;
            if (frame == 0) first[i] = corner else try testing.expectEqual(first[i], corner);
        }
    }
}

const series_missing = @import("series.zig").MISSING;

test "stacked braille graph colours cells by the segment with most dots" {
    var s = term.Screen{ .gpa = testing.allocator };
    defer s.deinit();
    try s.resize(4, 2);
    s.clear();
    const a = [_]f32{ 10, 10, 10, 10, 10, 10, 10, 10 };
    const b = [_]f32{ 40, 40, 40, 40, 40, 40, 40, 40 };
    const c = [_]f32{ 50, 50, 50, 50, 50, 50, 50, 50 };
    const inks = [3]Ink{ Ink.rgb(1, 0, 0), Ink.rgb(2, 0, 0), Ink.rgb(3, 0, 0) };
    const g = Reg{ .s = &s, .r = .{ .w = 4, .h = 2 } };
    stackedGraph(g, &[_]Src{ .{ .zoom = &a }, .{ .zoom = &b }, .{ .zoom = &c } }, &inks, 100);
    try testing.expectEqual(@as(usize, 0), s.clipped);
    // bottom row: 1 dot of a, 3 of b per column -> b; top row: all c
    try testing.expectEqual(inks[1], s.back[4].st.fg);
    try testing.expectEqual(inks[2], s.back[0].st.fg);
    try testing.expectEqual(graph.cell(4, 4, .up), s.back[0].ch);
}

test "before data arrives every view says loading, never empty results" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, false);
    defer freeApp(app);
    try app.scr.resize(120, 40);
    app.have_data = false;
    const has = struct {
        fn f(sc: *const Screen, needle: []const u8) bool {
            var line: [2048]u8 = undefined;
            for (0..sc.h) |y| {
                var n: usize = 0;
                for (0..sc.w) |x| n += std.unicode.utf8Encode(sc.back[y * sc.w + x].ch, line[n..][0..4]) catch 0;
                if (std.mem.indexOf(u8, line[0..n], needle) != null) return true;
            }
            return false;
        }
    }.f;
    for ([_]tui.Style_{ .btop, .classic }) |sty| for ([_]bool{ false, true }) |jobs| for ([_]bool{ true, false }) |conning| {
        app.style = sty;
        app.show_jobs = jobs;
        app.connecting = conning;
        // waiting for the first frame on an open connection (fd unused)
        app.conn = if (conning) null else .{ .fd = -1, .gpa = gpa };
        defer app.conn = null;
        app.jobs.have = false;
        app.connect_ns = sys.monoNs();
        app.scr.clear();
        app.scr.clipped = 0;
        app.draw();
        try testing.expectEqual(@as(usize, 0), app.scr.clipped);
        // not connecting and no connection: the failure status explains;
        // connecting must say so; nothing may claim "no jobs" or n/a
        try testing.expect(has(&app.scr, if (conning) "connecting to local" else "loading…"));
        try testing.expect(!has(&app.scr, "no agent-coord jobs running"));
        try testing.expect(!has(&app.scr, "n/a"));
    };
    // after 10 s without data it says so
    app.conn = .{ .fd = -1, .gpa = gpa };
    defer app.conn = null;
    app.connecting = false;
    app.show_jobs = false;
    app.connect_ns = sys.monoNs() -| 11 * std.time.ns_per_s;
    app.scr.clear();
    app.draw();
    try testing.expect(has(&app.scr, "still waiting for data from local"));
}

fn screenHas(sc: *const Screen, needle: []const u8) bool {
    var line: [4096]u8 = undefined;
    for (0..sc.h) |y| {
        var n: usize = 0;
        for (0..sc.w) |x| n += std.unicode.utf8Encode(sc.back[y * sc.w + x].ch, line[n..][0..4]) catch 0;
        if (std.mem.indexOf(u8, line[0..n], needle) != null) return true;
    }
    return false;
}

test "host switch A -> B -> A: never A's data under B, cached A marked with age" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, false);
    defer freeApp(app);
    try app.hosts.append(gpa, .{ .name = "nas", .addr = "/nonexistent" });
    try app.scr.resize(160, 50);
    app.loaded = 0;
    // A's distinctive state: a job and the host name in info
    app.jobs.onJobs("{\"live\":[{\"label\":\"train-on-A\",\"lease\":\"L1\"}],\"done\":[]}");
    app.conn = .{ .fd = -1, .gpa = gpa }; // connected, frames pending
    defer app.conn = null;
    for ([_]tui.Style_{ .btop, .classic }) |sty| for ([_]bool{ false, true }) |jobs| {
        app.style = sty;
        app.show_jobs = jobs;
        // A -> B: B's data is delayed (no frames delivered)
        app.host_i = 1;
        try testing.expect(app.switchState() == null);
        app.scr.clear();
        app.draw();
        try testing.expect(!screenHas(&app.scr, "gpu-box")); // A's host name
        try testing.expect(!screenHas(&app.scr, "train-on-A"));
        try testing.expect(!screenHas(&app.scr, "Ryzen")); // A's CPU model
        try testing.expect(screenHas(&app.scr, "loading…"));
        try testing.expect(screenHas(&app.scr, "nas"));
        // B -> A within the TTL: A's own snapshot, marked cached with age
        app.host_i = 0;
        try testing.expect(app.switchState() != null);
        app.scr.clear();
        app.draw();
        try testing.expect(screenHas(&app.scr, "gpu-box"));
        try testing.expect(screenHas(&app.scr, "cached 0s ago"));
        if (jobs) try testing.expect(screenHas(&app.scr, "train-on-A"));
        // a fresh live frame (and jobs answer) drops the label
        var b = @import("codec.zig").Buf.init(gpa);
        defer b.deinit();
        try b.int(i64, sys.now());
        try b.int(u16, @intCast(app.dir.vals.len));
        for (app.dir.vals) |v| try b.int(i32, @intCast(v));
        try app.onLive(b.items());
        const again = try gpa.dupe(u8, app.jobs.raw.items);
        defer gpa.free(again);
        app.jobs.onJobs(again);
        app.scr.clear();
        app.draw();
        try testing.expect(!screenHas(&app.scr, "cached"));
        // and A must survive the next round trip (save it again)
    };
}
