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
    footer_y: usize,
};

/// Smallest terminal the btop view draws on; smaller ones use classic.
pub fn fits(w: usize, h: usize) bool {
    return w >= 40 and h >= 24;
}

pub fn plan(w: usize, h: usize) Plan {
    const avail = h - 1; // footer
    if (w >= 150) {
        const ch = std.math.clamp(avail * 45 / 100, 10, avail - 10);
        const bh = avail - ch;
        const mw = w * 27 / 100;
        const dw = w * 30 / 100;
        return .{
            .kind = .wide,
            .cpu = .{ .w = w, .h = ch },
            .mem = .{ .y = ch, .w = mw, .h = bh },
            .disks = .{ .x = mw, .y = ch, .w = dw, .h = bh },
            .net = .{ .x = mw + dw, .y = ch, .w = w - mw - dw, .h = bh },
            .footer_y = avail,
        };
    }
    if (w >= 100) {
        const ch = std.math.clamp(avail * 42 / 100, 10, avail - 12);
        const bh = avail - ch;
        const lw = w * 45 / 100;
        const dh = bh / 2;
        return .{
            .kind = .medium,
            .cpu = .{ .w = w, .h = ch },
            .mem = .{ .y = ch, .w = lw, .h = bh - dh },
            .disks = .{ .y = ch + bh - dh, .w = lw, .h = dh },
            .net = .{ .x = lw, .y = ch, .w = w - lw, .h = bh },
            .footer_y = avail,
        };
    }
    const ch = @max(9, avail * 36 / 100);
    const mh = @max(5, avail * 22 / 100);
    const dh = @max(4, avail * 18 / 100);
    const nh = avail - ch - mh - dh;
    return .{
        .kind = .narrow,
        .cpu = .{ .w = w, .h = ch },
        .mem = .{ .y = ch, .w = w, .h = mh },
        .disks = .{ .y = ch + mh, .w = w, .h = dh },
        .net = .{ .y = ch + mh + dh, .w = w, .h = nh },
        .footer_y = avail,
    };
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
        graph.meter(g.s, g.r.x + x, g.r.y + y, w, pct);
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
    const p = plan(s.w, s.h);
    cpuBox(app, p.cpu, p.kind == .narrow);
    memBox(app, p.mem);
    diskBox(app, p.disks);
    netBox(app, p.net);
    app.footer(p.footer_y, s.w);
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
        const lines = 1 + num_rows + ng + @as(usize, if (has_load) 1 else 0);
        const gh = if (in.r.h > lines + 1) in.r.h - lines else 1;
        in.graphAt(0, 0, w, gh, cpu_src, .{});
        var y = gh;
        if (y < in.r.h) {
            cpuLine(app, in.sub(0, y, w, 1), cpu_src);
            y += 1;
        }
        if (y < in.r.h) y += coreNumbers(app, in.sub(0, y, w, in.r.h - y), nc);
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
    var have_temp = false;
    for (0..nc) |i| if (coreTemp(app, i) != null) {
        have_temp = true;
        break;
    };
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

fn memBox(app: *App, r: Rect) void {
    const s = &app.scr;
    const d = &app.dir;
    const in = box(s, r, c_mem, "²", "mem");
    if (in.r.w < 8 or in.r.h == 0) return;
    const total = d.get("mem.total") orelse {
        _ = in.text(0, 0, "no memory data", label_st);
        return;
    };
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
    const two = in.r.h >= 2 * k;
    // the only disk, when filesystems do not name theirs (macOS)
    var only_disk: ?[]const u8 = null;
    var ndisk: usize = 0;
    for (d.names) |name| if (std.mem.startsWith(u8, name, "d.") and std.mem.endsWith(u8, name, ".u")) {
        ndisk += 1;
        only_disk = name[2 .. name.len - 2];
    };
    if (ndisk != 1) only_disk = null;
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
        const p = plan(sz[0], sz[1]);
        var cover: [200 * 60]u8 = @splat(0);
        for ([_]Rect{ p.cpu, p.mem, p.disks, p.net }) |r| {
            try testing.expect(r.w >= 4 and r.h >= 3);
            try testing.expect(r.x + r.w <= sz[0] and r.y + r.h <= p.footer_y);
            for (r.y..r.y + r.h) |y| for (r.x..r.x + r.w) |x| {
                cover[y * 200 + x] += 1;
            };
        }
        for (0..p.footer_y) |y| for (0..sz[0]) |x| try testing.expectEqual(@as(u8, 1), cover[y * 200 + x]);
    }
    try testing.expectEqual(Kind.wide, plan(200, 55).kind);
    try testing.expectEqual(Kind.wide, plan(160, 50).kind);
    try testing.expectEqual(Kind.medium, plan(120, 40).kind);
    try testing.expectEqual(Kind.narrow, plan(80, 30).kind);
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
