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
pub const btheme = @import("btheme.zig");
const tui = @import("tui.zig");
const pbox = @import("panels.zig");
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

/// wide/medium: cpu on top, boxes below. narrow: stacked (also the thin
/// sidebar, down to 16 columns). strip: short and wide, the boxes side by
/// side in one row (a bottom pane). ticker: under 6 rows, unboxed lines.
pub const Kind = enum { wide, medium, narrow, strip, ticker };

pub const Plan = struct {
    kind: Kind,
    cpu: Rect,
    mem: Rect,
    disks: Rect,
    net: Rect,
    /// h = 0 when absent (no GPU / no power data, or no room when narrow)
    gpu: Rect = .{},
    power: Rect = .{},
    /// process and sensors boxes (h = 0 when absent or toggled off)
    procs: Rect = .{},
    sensors: Rect = .{},
    footer_y: usize,
};

/// Which boxes exist. `flip` is the `o` key: it turns the process and
/// sensors boxes off where they are on by default (wide, narrow, strip) and
/// on where they are off (medium, where they take the net and disks areas).
pub const Opts = struct {
    has_gpu: bool = false,
    has_power: bool = false,
    procs: bool = false,
    sensors: bool = false,
    flip: bool = false,
};

/// Smallest terminal the btop view draws on; smaller ones use classic.
pub fn fits(w: usize, h: usize) bool {
    return w >= 16 and h >= 2;
}

/// Box placement from the terminal size and which boxes exist, never from
/// their content: a value that adds or drops a line moves nothing, so the
/// layout is sticky by construction (it changes only with the size, the
/// host's GPU/power presence or the style).
pub fn plan(w: usize, h: usize, has_gpu: bool, has_power: bool) Plan {
    return planWith(w, h, .{ .has_gpu = has_gpu, .has_power = has_power });
}

/// The kind of layout a size gets (the `o` key's meaning depends on it).
pub fn kindOf(w: usize, h: usize) Kind {
    if (h < 6) return .ticker;
    if (h < 24 and w >= 48) return .strip;
    if (w >= 150) return .wide;
    if (w >= 100) return .medium;
    if (h < 12) return .strip;
    return .narrow;
}

pub fn planWith(w: usize, h: usize, o: Opts) Plan {
    const has_gpu = o.has_gpu;
    const has_power = o.has_power;
    const panels = (o.procs or o.sensors) and !has_gpu;
    if (h < 6) return .{ .kind = .ticker, .cpu = .{}, .mem = .{}, .disks = .{}, .net = .{}, .footer_y = h };
    // short panes give the footer row to the boxes
    const avail = if (h >= 12) h - 1 else h;
    if (h < 24 and w >= 48) return stripPlan(w, avail, has_power, if (panels and !o.flip) o else .{});
    if (w >= 150 and panels and !o.flip) return widePanels(w, avail, o);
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
        // medium with `o`: processes in the net area, sensors in the disks one
        if (!wide and panels and o.flip) {
            if (o.procs) {
                p.procs = p.net;
                p.net = .{};
                if (o.sensors) {
                    p.sensors = p.disks;
                    p.disks = .{};
                }
            } else {
                p.sensors = p.net;
                p.net = .{};
            }
        }
        return p;
    }
    if (h < 12) return stripPlan(w, avail, has_power, if (panels and !o.flip) o else .{});
    // narrow: stacked; boxes join in priority order while their minimum
    // heights fit, then the rest is shared by weight
    const order = [_]usize{ 0, 1, 3, 4, 5, 2, 6, 7 }; // cpu mem net gpu power disks procs sensors
    const mins = [_]usize{ 8, 4, 4, 5, 5, 5, 6, 5 }; // cpu mem disks net gpu power procs sensors
    const weights = [_]usize{ 30, 14, 12, 14, 15, 15, 24, 14 };
    const on_p = panels and !o.flip;
    const present = [_]bool{ true, true, true, true, has_gpu, has_power, on_p and o.procs, on_p and o.sensors };
    var on: [8]bool = @splat(false);
    var used: usize = 0;
    for (order) |i| {
        if (!present[i] or used + mins[i] > avail) continue;
        on[i] = true;
        used += mins[i];
    }
    var wsum: usize = 0;
    for (0..8) |i| {
        if (on[i]) wsum += weights[i];
    }
    var hs: [8]usize = @splat(0);
    var left = avail - used;
    for (0..8) |i| if (on[i]) {
        hs[i] = mins[i] + (avail - used) * weights[i] / wsum;
        left -= hs[i] - mins[i];
    };
    hs[0] += left; // rounding goes to the CPU box
    var rects: [8]Rect = undefined;
    var y: usize = 0;
    for (0..8) |i| {
        rects[i] = .{ .y = y, .w = if (on[i]) w else 0, .h = hs[i] };
        y += hs[i];
    }
    return .{ .kind = .narrow, .cpu = rects[0], .mem = rects[1], .disks = rects[2], .net = rects[3], .gpu = rects[4], .power = rects[5], .procs = rects[6], .sensors = rects[7], .footer_y = avail };
}

/// Wide with the process and sensors boxes: cpu on top; on the left a row
/// of mem | disks | net and a row of power | sensors; processes take the
/// right 36% at full height.
fn widePanels(w: usize, avail: usize, o: Opts) Plan {
    const ch = @max(10, avail * 34 / 100);
    const rest = avail - ch;
    const pw = if (o.procs) w * 36 / 100 else 0;
    const lw = w - pw;
    const row2 = o.has_power or o.sensors;
    const mh = if (row2) rest * 48 / 100 else rest;
    const bh = rest - mh;
    var p = Plan{ .kind = .wide, .cpu = .{ .w = w, .h = ch }, .mem = .{}, .disks = .{}, .net = .{}, .footer_y = avail };
    const mw = lw * 32 / 100;
    const dw = lw * 32 / 100;
    p.mem = .{ .y = ch, .w = mw, .h = mh };
    p.disks = .{ .x = mw, .y = ch, .w = dw, .h = mh };
    p.net = .{ .x = mw + dw, .y = ch, .w = lw - mw - dw, .h = mh };
    const by = ch + mh;
    if (o.has_power and o.sensors) {
        const ww = lw * 38 / 100;
        p.power = .{ .y = by, .w = ww, .h = bh };
        p.sensors = .{ .x = ww, .y = by, .w = lw - ww, .h = bh };
    } else if (o.has_power) {
        p.power = .{ .y = by, .w = lw, .h = bh };
    } else if (o.sensors) {
        p.sensors = .{ .y = by, .w = lw, .h = bh };
    }
    if (o.procs) p.procs = .{ .x = lw, .y = ch, .w = pw, .h = rest };
    return p;
}

/// One row of boxes, full height: cpu, mem, disks, net, power from the left.
/// Boxes join in priority order (cpu mem net power disks) while their
/// minimum widths fit; the spare width is shared by weight.
fn stripPlan(w: usize, avail: usize, has_power: bool, o: Opts) Plan {
    const mins = [_]usize{ 30, 22, 22, 22, 24, 44, 28 }; // cpu mem disks net power procs sensors
    const weights = [_]usize{ 60, 16, 12, 14, 14, 40, 18 };
    const order = [_]usize{ 0, 1, 3, 4, 2, 5, 6 };
    const present = [_]bool{ true, true, true, true, has_power, o.procs, o.sensors };
    var on: [7]bool = @splat(false);
    var used: usize = 0;
    for (order) |i| {
        if (!present[i] or (i != 0 and used + mins[i] > w)) continue;
        on[i] = true;
        used += @min(mins[i], w);
    }
    var wsum: usize = 0;
    for (0..7) |i| {
        if (on[i]) wsum += weights[i];
    }
    const spare = w -| used;
    var ws: [7]usize = @splat(0);
    var left = spare;
    for (0..7) |i| if (on[i]) {
        const extra = spare * weights[i] / wsum;
        ws[i] = @min(mins[i], w) + extra;
        left -= extra;
    };
    ws[0] += left;
    var rects: [7]Rect = undefined;
    var x: usize = 0;
    for (0..7) |i| {
        rects[i] = .{ .x = x, .w = ws[i], .h = if (on[i]) avail else 0 };
        x += ws[i];
    }
    return .{ .kind = .strip, .cpu = rects[0], .mem = rects[1], .disks = rects[2], .net = rects[3], .power = rects[4], .procs = rects[5], .sensors = rects[6], .footer_y = avail };
}

/// Under 6 rows: no boxes, one line each for CPU, GPUs, RAM and net/power,
/// as many as fit.
fn drawTicker(app: *App) void {
    const s = &app.scr;
    const g = Reg{ .s = s, .r = .{ .w = s.w, .h = s.h } };
    var y: usize = 0;
    var hb: [64]u8 = undefined;
    var cb: [48]u8 = undefined;
    const dv = app.derive(&app.dir);
    // line 0: host (cache age) and the totals the other lines may not reach
    {
        const cl = app.cachedLabel(&cb);
        var x = g.text(0, 0, app.hostName(), titleSt());
        if (cl.len > 0) x += g.text(x, 0, cl, gtext());
        var rb: [24]u8 = undefined;
        var tb: [24]u8 = undefined;
        var wb: [16]u8 = undefined;
        const pw = app.power(&app.dir);
        const right = fmt(&hb, "{s}▼{s} ▲{s}", .{
            if (pw.total) |t| fmt(&cb, "↯{s} ", .{tui.wattsStr(&wb, t)}) else "",
            if (dv.rx) |v| mbps(&rb, v) else "-",
            if (dv.tx) |v| mbps(&tb, v) else "-",
        });
        if (x + 2 + ulen(right) <= s.w) g.textR(s.w, 0, right, plain);
        y = 1;
    }
    if (y < s.h) {
        cpuLine(app, g.sub(0, y, s.w, 1));
        y += 1;
    }
    var gr: [tui.max_gpus]GpuRow = undefined;
    var glb: [tui.max_gpus][8]u8 = undefined;
    const ng = gpuRows(app, &gr, &glb);
    if (y < s.h and dv.ram != null) {
        var b1: [16]u8 = undefined;
        var b2: [16]u8 = undefined;
        var rt: [40]u8 = undefined;
        const d = &app.dir;
        const tot = d.get("mem.total") orelse 0;
        const right = fmt(&rt, "{s}/{s}", .{ mib(&b1, tot * dv.ram.? / 100), mib(&b2, tot) });
        meterLine(g.sub(0, y, s.w, 1), "RAM", dv.ram, .none, 100, right);
        y += 1;
    }
    for (gr[0..ng]) |r| {
        if (y >= s.h) break;
        gpuLine(app, g.sub(0, y, s.w, 1), r);
        y += 1;
    }
    if (y < s.h and app.status_len > 0) _ = g.text(0, y, app.status_msg[0..app.status_len], warnSt());
    paintTheme(s);
}

// ---------------------------------------------------------------- colours

/// The theme in use (btheme.load reads the user's btop.conf and theme).
pub fn T() *const btheme.Theme {
    return &btheme.cur;
}
pub fn st(k: Ink) Style {
    return .{ .fg = k };
}
/// Text styles. Default fg/bg are painted with main_fg/main_bg after the
/// frame is drawn, so `plain` is the theme's main text colour.
pub const plain = Style{};
pub const bold = Style{ .bold = true };
pub fn titleSt() Style {
    return .{ .fg = T().title, .bold = true };
}
pub fn hiSt() Style {
    return .{ .fg = T().hi_fg, .bold = true };
}
pub fn gtext() Style {
    return st(T().graph_text);
}
pub fn divSt() Style {
    return st(T().div_line);
}
pub fn inactive() Style {
    return st(T().inactive_fg);
}
pub fn warnSt() Style {
    return st(T().available.e);
}
/// Number coloured by value on the cpu gradient (btop colours percentages so).
pub fn pctStyle(p: ?f64) Style {
    const v = p orelse return inactive();
    return st(T().cpu.at(v / 100));
}
pub fn tempStyle(t: f64) Style {
    return st(T().temp.at(t / 100));
}
/// GPU and power boxes have no btop theme key: proc_box for the GPU, and
/// a blend of mem_box and proc_box for power.
fn gpuBoxInk() Ink {
    return T().proc_box;
}
fn pwrBoxInk() Ink {
    const a = T().mem_box;
    const b = T().proc_box;
    return Ink.rgb(@intCast((@as(u16, a.r8()) + b.r8()) / 2), @intCast((@as(u16, a.g8()) + b.g8()) / 2), @intCast((@as(u16, a.b8()) + b.b8()) / 2));
}

/// Fill default colours with the theme's: main_fg for text, main_bg for the
/// background when theme_background is on.
fn paintTheme(s: *Screen) void {
    const fg = T().main_fg;
    const bgk = T().main_bg;
    const paint_bg = btheme.opts.background;
    for (s.back) |*c| {
        if (c.st.fg.kind == .default) c.st.fg = fg;
        if (paint_bg and c.st.bg.kind == .default) c.st.bg = bgk;
    }
}

// ---------------------------------------------------------------- region writer

/// Writes clipped to a rectangle; a write that starts outside it counts in
/// Screen.clipped (layout tests require none).
pub const Reg = struct {
    s: *Screen,
    r: Rect,

    pub fn put(g: Reg, x: usize, y: usize, ch: u21, sty: Style) void {
        if (x >= g.r.w or y >= g.r.h) {
            g.s.clipped += 1;
            return;
        }
        g.s.put(g.r.x + x, g.r.y + y, ch, sty);
    }
    /// Text at (x, y), cut at the region's right edge; returns cells used.
    pub fn text(g: Reg, x: usize, y: usize, str: []const u8, sty: Style) usize {
        if (str.len == 0) return 0;
        if (x >= g.r.w or y >= g.r.h) {
            g.s.clipped += 1;
            return 0;
        }
        return g.s.text(g.r.x + x, g.r.y + y, str, sty, g.r.w - x);
    }
    /// Right-aligned text ending at column `end` (exclusive).
    pub fn textR(g: Reg, end: usize, y: usize, str: []const u8, sty: Style) void {
        const n = ulen(str);
        if (n > end) return;
        _ = g.text(end - n, y, str, sty);
    }
    pub fn sub(g: Reg, x: usize, y: usize, w: usize, h: usize) Reg {
        const cx = @min(x, g.r.w);
        const cy = @min(y, g.r.h);
        return .{ .s = g.s, .r = .{ .x = g.r.x + cx, .y = g.r.y + cy, .w = @min(w, g.r.w - cx), .h = @min(h, g.r.h - cy) } };
    }
    pub fn graphAt(g: Reg, x: usize, y: usize, w: usize, h: usize, src: anytype, o: graph.Opts) void {
        if (w == 0 or h == 0) return;
        if (x + w > g.r.w or y + h > g.r.h) {
            g.s.clipped += 1;
            return;
        }
        graph.draw(g.s, g.r.x + x, g.r.y + y, w, h, src, o);
    }
    pub fn meterAt(g: Reg, x: usize, y: usize, w: usize, pct: ?f64) void {
        g.meterG(x, y, w, pct, T().cpu);
    }
    pub fn meterG(g: Reg, x: usize, y: usize, w: usize, pct: ?f64, grad: graph.Grad) void {
        if (w == 0) return;
        if (x + w > g.r.w or y >= g.r.h) {
            g.s.clipped += 1;
            return;
        }
        graph.meter(g.s, g.r.x + x, g.r.y + y, w, pct, .{ .grad = grad, .empty = T().meter_bg });
    }
};

/// Box frame in `col` (rounded corners unless btop.conf says otherwise).
/// Skinny terminals (under 40 columns): boxes keep only their top rule with
/// its tags ("──┐cpu┌──── ↯15W ──"); no sides or bottom, so the content gets
/// the full width and one more row.
pub var bare = false;
pub const bare_below: usize = 40;

pub fn frame(s: *Screen, r: Rect, col: Ink) void {
    const g = Reg{ .s = s, .r = r };
    if (r.w < 2 or r.h < 2) return;
    if (bare) {
        for (0..r.w) |x| g.put(x, 0, 0x2500, st(col));
        return;
    }
    const b = st(col);
    const rd = btheme.opts.rounded;
    g.put(0, 0, if (rd) 0x256D else 0x250C, b);
    g.put(r.w - 1, 0, if (rd) 0x256E else 0x2510, b);
    g.put(0, r.h - 1, if (rd) 0x2570 else 0x2514, b);
    g.put(r.w - 1, r.h - 1, if (rd) 0x256F else 0x2518, b);
    for (1..r.w - 1) |x| {
        g.put(x, 0, 0x2500, b);
        g.put(x, r.h - 1, 0x2500, b);
    }
    for (1..r.h - 1) |y| {
        g.put(0, y, 0x2502, b);
        g.put(r.w - 1, y, 0x2502, b);
    }
}

/// btop's box: frame plus "─┐cpu┌─" (title bold; no btop-style hotkey number, as no key selects a box); returns
/// the inner region.
pub fn box(s: *Screen, r: Rect, col: Ink, num: []const u8, title: []const u8) Reg {
    const g = Reg{ .s = s, .r = r };
    if (r.w < 4 or r.h < 2) return g.sub(0, 0, 0, 0);
    frame(s, r, col);
    _ = tag(s, r, 2, 0, col, &.{ .{ .t = num, .st = hiSt() }, .{ .t = title, .st = titleSt() } }, false);
    if (bare) return g.sub(0, 1, r.w, r.h - 1);
    return g.sub(1, 1, r.w - 2, r.h - 2);
}

/// A piece of a border tag: text and its style (hotkey letters in hi_fg).
pub const Seg = struct { t: []const u8, st: Style };

pub fn tagWidth(segs: []const Seg) usize {
    var n: usize = 2;
    for (segs) |sg| n += ulen(sg.t);
    return n;
}

/// "┐text┌" set into the top border (or "┘text└" into the bottom one) of r
/// at column x; skipped when it does not fit. Returns its width (0 if not).
pub fn tag(s: *Screen, r: Rect, x: usize, y: usize, col: Ink, segs: []const Seg, bottom: bool) usize {
    const w = tagWidth(segs);
    if (x < 1 or x + w + 1 > r.w or w == 2) return 0;
    const g = Reg{ .s = s, .r = r };
    g.put(x, y, if (bottom) 0x2518 else 0x2510, st(col));
    var cx = x + 1;
    for (segs) |sg| cx += g.text(cx, y, sg.t, sg.st);
    g.put(cx, y, if (bottom) 0x2514 else 0x250C, st(col));
    return w;
}

/// A tag right-aligned to end before column `end`.
pub fn tagR(s: *Screen, r: Rect, end: usize, y: usize, col: Ink, segs: []const Seg, bottom: bool) usize {
    const w = tagWidth(segs);
    if (end < w + 1) return 0;
    return tag(s, r, end - w, y, col, segs, bottom);
}

/// Text set into a border row of `r` at column x (skipped if it won't fit).
pub fn borderText(s: *Screen, r: Rect, x: usize, y: usize, str: []const u8, sty: Style) void {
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

pub fn fmt(buf: []u8, comptime f: []const u8, args: anytype) []const u8 {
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

pub fn mib(buf: []u8, v: f64) []const u8 {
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
    // a page taller than the window only where drawPaged says so
    app.vmax = 0;
    app.vpage = 0;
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
    // the GPU lives in the CPU box (mirrored graph, GPU row and detail line)
    _ = ng;
    const o = app.boxOpts(has_power);
    const p = planWith(s.w, s.h, o);
    app.pv.want_procs = false;
    app.pv.want_sensors = false;
    bare = s.w < bare_below and p.kind == .narrow;
    if (p.kind == .ticker) return drawTicker(app);
    if (p.kind == .narrow) if (tallPlan(s.w, p.footer_y, o)) |tp| if (drawPaged(app, tp, p.footer_y, &pw)) return;
    app.vscroll = 0;
    drawBoxes(app, p, &pw);
    app.footer(p.footer_y, s.w);
    paintTheme(s);
}

fn drawBoxes(app: *App, p: Plan, pw: *const tui.Power) void {
    cpuBox(app, p.cpu, p.kind == .narrow or (p.kind == .strip and p.cpu.w < 90));
    if (p.mem.h > 0) memBox(app, p.mem);
    if (p.disks.h > 0) diskBox(app, p.disks);
    if (p.net.h > 0) netBox(app, p.net);
    if (p.power.h > 0) powerBox(app, p.power, pw);
    if (p.procs.h > 0) pbox.procBox(app, p.procs);
    if (p.sensors.h > 0) pbox.sensorsBox(app, p.sensors);
}

/// Heights a stacked box needs to be readable (cpu mem disks net gpu power
/// procs sensors). A narrow window that cannot give every present box this
/// much (a phone in portrait, a short split) gets a page this tall that
/// scrolls, instead of dropping or squeezing boxes.
const tall_h = [_]usize{ 14, 8, 7, 8, 9, 9, 14, 9 };

/// The narrow plan as a page taller than `avail` rows, or null when the
/// boxes fit (the normal narrow plan is used). Depends on the size and the
/// boxes present only, like every plan.
pub fn tallPlan(w: usize, avail: usize, o: Opts) ?Plan {
    const panels = (o.procs or o.sensors) and !o.has_gpu and !o.flip;
    const present = [_]bool{ true, true, true, true, o.has_gpu, o.has_power, panels and o.procs, panels and o.sensors };
    var total: usize = 0;
    for (present, tall_h) |on, th| total += if (on) th else 0;
    if (total <= avail) return null;
    var rects: [8]Rect = undefined;
    var y: usize = 0;
    for (0..8) |i| {
        const hh = if (present[i]) tall_h[i] else 0;
        rects[i] = .{ .y = y, .w = if (present[i]) w else 0, .h = hh };
        y += hh;
    }
    return .{ .kind = .narrow, .cpu = rects[0], .mem = rects[1], .disks = rects[2], .net = rects[3], .gpu = rects[4], .power = rects[5], .procs = rects[6], .sensors = rects[7], .footer_y = total };
}

/// Draw the tall page off screen, then show its rows from app.vscroll.
/// False when the page cannot be allocated (the normal plan is drawn).
fn drawPaged(app: *App, tp: Plan, avail: usize, pw: *const tui.Power) bool {
    const w = app.scr.w;
    const total = tp.footer_y;
    app.vscr.resizeGrid(w, total) catch return false;
    app.vmax = total - avail;
    app.vpage = avail;
    app.vscroll = @min(app.vscroll, app.vmax);
    app.vscr.clear();
    app.vscr.clipped = 0;
    std.mem.swap(Screen, &app.scr, &app.vscr);
    app.hits.dy = app.vscroll;
    app.hits.clip_h = avail;
    drawBoxes(app, tp, pw);
    paintTheme(&app.scr);
    std.mem.swap(Screen, &app.scr, &app.vscr);
    app.hits.dy = 0;
    app.hits.clip_h = std.math.maxInt(usize);
    const s = &app.scr;
    s.clipped += app.vscr.clipped;
    @memcpy(s.back[0 .. avail * w], app.vscr.back[app.vscroll * w ..][0 .. avail * w]);
    app.footer(avail, w);
    paintTheme(s);
    return true;
}

/// Box frames with the message in each body until the host's data arrives
/// (GPU and power boxes appear once the directory says they exist).
fn drawLoading(app: *App, msg: []const u8) void {
    const s = &app.scr;
    const p = plan(s.w, s.h, false, false);
    bare = s.w < bare_below and p.kind == .narrow;
    if (p.kind == .ticker) {
        _ = s.text(0, 0, app.hostName(), titleSt(), s.w);
        if (s.h > 1) _ = s.text(0, 1, msg, plain, s.w);
        return paintTheme(s);
    }
    const boxes = [_]struct { r: Rect, col: Ink, num: []const u8, t: []const u8 }{
        .{ .r = p.cpu, .col = T().cpu_box, .num = "", .t = "cpu" },
        .{ .r = p.mem, .col = T().mem_box, .num = "", .t = "mem" },
        .{ .r = p.disks, .col = T().mem_box, .num = "", .t = "disks" },
        .{ .r = p.net, .col = T().net_box, .num = "", .t = "net" },
    };
    for (boxes) |b| {
        if (b.r.h == 0) continue;
        const in = box(s, b.r, b.col, b.num, b.t);
        if (in.r.w == 0 or in.r.h == 0) continue;
        const m = tui.ucut(msg, in.r.w);
        _ = in.text((in.r.w -| ulen(m)) / 2, in.r.h / 2, m, plain);
    }
    const host = app.hostName();
    _ = tag(s, p.cpu, 8, 0, T().cpu_box, &.{.{ .t = host, .st = titleSt() }}, false);
    app.footer(p.footer_y, s.w);
    paintTheme(s);
}

// ---------------------------------------------------------------- GPU


/// One section per GPU: name, clocks and throttle reason; a braille
/// utilization graph; memory bars with history; power against its limit.
/// "LBL ■■■■■■ 31% ⣀⣤⣶ right": meter, % and an optional history (top = `top`).
fn meterLine(g: Reg, label: []const u8, pct: ?f64, hist: Src, top: f64, right: []const u8) void {
    const w = g.r.w;
    _ = g.text(0, 0, label, bold);
    const lw = ulen(label) + 1;
    const rw = ulen(right);
    const room = w -| (lw + 5 + 1 + rw);
    const spark: usize = if (hist != .none and room >= 20) room / 3 else 0;
    const mw = room -| (if (spark > 0) spark + 1 else 0);
    if (mw > 0) g.meterG(lw, 0, mw, pct, T().used);
    var pb: [8]u8 = undefined;
    g.textR(lw + mw + 5, 0, if (pct) |p| fmt(&pb, "{d:.0}%", .{p}) else "n/a", pctStyle(pct));
    if (spark > 0) g.graphAt(lw + mw + 6, 0, spark, 1, hist, .{ .top = top, .color = .value, .grad = T().used, .baseline = T().inactive_fg });
    g.textR(w, 0, right, plain);
}

// ---------------------------------------------------------------- power

/// Total watts and its source, battery, a braille history, the per-part
/// bars, the cost line (or the zoom window's kWh and cost) and any note.
fn powerBox(app: *App, r: Rect, pw: *const tui.Power) void {
    const s = &app.scr;
    const in = box(s, r, pwrBoxInk(), "", "power");
    if (in.r.w < 12 or in.r.h < 1) return;
    const d = &app.dir;
    var wb: [16]u8 = undefined;
    var lb: [96]u8 = undefined;
    var x = in.text(0, 0, "↯ ", warnSt());
    if (pw.total) |t| {
        x += in.text(x, 0, tui.wattsStr(&wb, t), bold);
        x += in.text(x, 0, fmt(&lb, " total · {s}", .{pw.label}), plain);
    } else x += in.text(x, 0, "total n/a", plain);
    if (d.get("batt")) |b| {
        var eb: [32]u8 = undefined;
        const e = fmt(&eb, "batt {d:.0}%{s}", .{ b, if ((d.get("ac") orelse 0) > 0) " AC" else "" });
        if (x + 2 + ulen(e) <= in.r.w) in.textR(in.r.w, 0, e, plain);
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
        in.graphAt(0, y, in.r.w, gh, src, .{ .top = top, .grad = T().cpu });
        var tb: [16]u8 = undefined;
        if (in.r.w > 10) _ = in.text(0, y, tui.wattsStr(&tb, top), plain);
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
            g.textR(g.r.w, 0, "n/a", plain);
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
        _ = in.text(0, y, line, plain);
        y += 1;
    }
    if (has_note and y < in.r.h) _ = in.text(0, y, pw.note, plain);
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

const GpuRow = struct {
    label: []const u8,
    pfx: [8]u8 = undefined,
    plen: usize = 0,
    util: ?f64,
    used: ?f64,
    total: ?f64,
    temp: ?f64,
    watts: ?f64,
    gi: usize,
    kind: tui.GpuKind = .nvidia,
    fn prefix(r: *const GpuRow) []const u8 {
        return r.pfx[0..r.plen];
    }
};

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
        row.kind = g.kind;
        row.plen = @min(pre.len, row.pfx.len);
        @memcpy(row.pfx[0..row.plen], pre[0..row.plen]);
        out[n] = row;
        n += 1;
    }
    return n;
}

fn cpuBox(app: *App, r: Rect, narrow: bool) void {
    const s = &app.scr;
    const d = &app.dir;
    const col = T().cpu_box;
    const in = box(s, r, col, "", "cpu");
    if (in.r.w == 0 or in.r.h == 0) return;
    // top border: host (and cache age), clock, then from the right the
    // interval/zoom control, battery and total power
    {
        const hx: usize = 9;
        var cb: [48]u8 = undefined;
        const cl = app.cachedLabel(&cb);
        const host = app.hostName();
        const host_w = tagWidth(&.{ .{ .t = host, .st = plain }, .{ .t = cl, .st = plain } });
        // the right-hand tags may squeeze the host name down to 6 columns
        var x: usize = hx + @min(host_w, 6);
        // right to left by priority: interval, battery (its meter goes
        // first when short of room), power; the centred clock only takes
        // what is left, so narrow windows keep the battery
        var zb: [24]u8 = undefined;
        const zl = if (app.zoomed()) fmt(&zb, "zoom {s}", .{tui.mode_name[@intFromEnum(app.mode)]}) else fmt(&zb, "{d}s", .{app.interval_s});
        var end = r.w - 1;
        end -|= tagR(s, r, end, 0, col, &.{.{ .t = zl, .st = titleSt() }}, false);
        if (btheme.opts.battery) if (d.get("batt")) |b| {
            var bb: [24]u8 = undefined;
            const charging = (d.get("ac") orelse 0) > 0;
            const sym: []const u8 = if (b >= 99.5 and charging) "■" else if (charging) "▲" else "▼";
            const bt = fmt(&bb, "BAT{s} {d:.0}% ", .{ sym, b });
            const mw: usize = 10;
            const full = tagWidth(&.{.{ .t = bt, .st = plain }}) + mw;
            const short = tagWidth(&.{.{ .t = bt[0 .. bt.len - 1], .st = plain }});
            if (end > x + full + 1) {
                const bx = end - full;
                _ = tag(s, r, bx, 0, col, &.{.{ .t = bt, .st = titleSt() }}, false);
                // the meter sits inside the tag, before its closing corner
                const g = Reg{ .s = s, .r = r };
                const mx = bx + 1 + ulen(bt);
                g.put(mx + mw, 0, 0x250C, st(col));
                graph.meter(s, r.x + mx, r.y, mw, b, .{ .grad = T().cpu, .empty = T().meter_bg, .reverse = true });
                end = bx;
            } else if (end > x + short + 1) {
                end -|= tagR(s, r, end, 0, col, &.{.{ .t = bt[0 .. bt.len - 1], .st = titleSt() }}, false);
            } else {
                // skinny: "■100%"
                var cb2: [16]u8 = undefined;
                const tiny = fmt(&cb2, "{s}{d:.0}%", .{ sym, b });
                if (end > x + ulen(tiny) + 3) end -|= tagR(s, r, end, 0, col, &.{.{ .t = tiny, .st = titleSt() }}, false);
            }
        };
        if (app.power(&app.dir).total) |w| {
            var pb: [24]u8 = undefined;
            var wb: [16]u8 = undefined;
            const t = fmt(&pb, "↯{s}", .{tui.wattsStr(&wb, w)});
            // power does not squeeze the host name (only the battery may)
            if (end > hx + host_w + ulen(t) + 3) end -|= tagR(s, r, end, 0, col, &.{.{ .t = t, .st = warnSt() }}, false);
        }
        // host, truncated to the room the right-hand tags left
        {
            const room = end -| (hx + 1);
            x = hx;
            if (host_w <= room) {
                x += tag(s, r, hx, 0, col, &.{ .{ .t = host, .st = titleSt() }, .{ .t = cl, .st = gtext() } }, false);
            } else if (room >= 5) {
                x += tag(s, r, hx, 0, col, &.{.{ .t = tui.ucut(host, room - 2), .st = titleSt() }}, false);
            }
        }
        var tb: [16]u8 = undefined;
        const tm = sys.localTm(if (app.last_t > 0) app.last_t else sys.now());
        const clock = fmt(&tb, "{d:0>2}:{d:0>2}:{d:0>2}", .{ @as(u32, @intCast(tm.hour)), @as(u32, @intCast(tm.min)), @as(u32, @intCast(tm.sec)) });
        const cw = ulen(clock) + 2;
        const cx = (r.w -| cw) / 2;
        if (cx > x + 1 and cx + cw + 1 < end) _ = tag(s, r, cx, 0, col, &.{.{ .t = clock, .st = titleSt() }}, false);
    }
    if (app.zoomed()) {
        var tb1: [24]u8 = undefined;
        var tb2: [24]u8 = undefined;
        var zb: [80]u8 = undefined;
        const zl = fmt(&zb, "{s} → {s} ({s})", .{ sys.fmtLocal(&tb1, app.z.start)[5..], sys.fmtLocal(&tb2, app.z.end)[5..], app.z.tier[0..app.z.tier_len] });
        if (!bare) _ = tag(s, r, 2, r.h - 1, col, &.{.{ .t = zl, .st = warnSt() }}, true);
    }
    const nc = countCores(app);
    var gr: [tui.max_gpus]GpuRow = undefined;
    var glb: [tui.max_gpus][8]u8 = undefined;
    const ng = gpuRows(app, &gr, &glb);
    const has_load = d.map.contains("load1");

    if (narrow) {
        // graph on top, then the CPU line, compact per-core numbers, GPUs, load
        const w = in.r.w;
        const num_rows = coreNumberRows(app, nc, w);
        var nd: usize = 0;
        for (gr[0..ng]) |g| {
            if (hasDetail(app, g)) nd += 1;
        }
        const ndet: usize = if (nd > 0 and in.r.h >= 1 + num_rows + ng + nd + @as(usize, if (has_load) 1 else 0) + 4) 1 else 0;
        var lines = 1 + num_rows + ng + ndet * nd + @as(usize, if (has_load) 1 else 0);
        const summary_on = nc > 0 and in.r.h >= lines + 4;
        if (summary_on) lines += 1;
        const gh = if (in.r.h > lines + 1) in.r.h - lines else 1;
        cpuGraph(app, in.sub(0, 0, w, gh), ng);
        var y = gh;
        if (y < in.r.h) {
            cpuLine(app, in.sub(0, y, w, 1));
            y += 1;
        }
        if (y < in.r.h) y += coreNumbers(app, in.sub(0, y, w, in.r.h - y), nc);
        if (summary_on and y < in.r.h) {
            var sb: [128]u8 = undefined;
            _ = in.text(0, y, coreSummary(app, &sb, nc), gtext());
            y += 1;
        }
        for (gr[0..ng]) |g| {
            if (y >= in.r.h) break;
            gpuLine(app, in.sub(0, y, w, 1), g);
            y += 1;
            if (ndet == 1 and y < in.r.h and gpuDetail(app, in.sub(0, y, w, 1), g)) y += 1;
        }
        if (has_load and y < in.r.h) loadLine(app, in.sub(0, y, w, 1), false);
        return;
    }

    // inner info box on the right, sized to its content and centred
    var lwb: [8]u8 = undefined;
    const lw = @max(3, ulen(nameIdx(&lwb, "C{d}", nc -| 1)));
    // the GPU detail line is optional: only when the cores still fit in two
    // columns with it
    const base_rows = 1 + ng + @as(usize, if (has_load) 1 else 0);
    var ndet_rows: usize = 0;
    for (gr[0..ng]) |g| {
        if (hasDetail(app, g)) ndet_rows += 1;
    }
    const det: usize = if (ndet_rows > 0 and in.r.h >= 2 + base_rows + ndet_rows + (nc + 1) / 2) 1 else 0;
    const fixed_rows = base_rows + det * ndet_rows;
    const avail_rows = in.r.h -| (2 + fixed_rows);
    var cols: usize = if (nc >= 4) 2 else 1;
    while (avail_rows > 0 and cols * avail_rows < nc) cols += 1;
    const core_rows = if (nc == 0) 0 else @min(avail_rows, (nc + cols - 1) / cols);
    // per-core temperatures only where the host reports them
    const temp_on = btheme.opts.coretemp and d.map.contains("t.c.0");
    const max_panel = in.r.w * 48 / 100;
    // entry: "C0  ⣀⣀⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣀⣤  56°C"
    const temp_w: usize = if (temp_on) 1 + 5 + 6 else 0;
    var gw: usize = if (temp_on) 10 else 16;
    var ew: usize = 0;
    var panel_w: usize = 0;
    while (true) : (gw -= 1) {
        ew = lw + 1 + gw + 5 + temp_w;
        panel_w = cols * ew + (cols - 1) + 2;
        if (panel_w <= max_panel or gw == 0) break;
    }
    panel_w = @min(max_panel, @max(panel_w, 44));
    ew = (panel_w - 2 - (cols - 1)) / cols;
    gw = ew -| (lw + 1 + 5 + temp_w);
    const panel_h = @min(in.r.h, 2 + core_rows + fixed_rows);
    const graph_w = in.r.w - panel_w;
    cpuGraph(app, in.sub(0, 0, graph_w, in.r.h), ng);
    const pr = Rect{ .x = in.r.x + graph_w, .y = in.r.y + (in.r.h - panel_h) / 2, .w = panel_w, .h = panel_h };
    frame(s, pr, T().div_line);
    const pin = (Reg{ .s = s, .r = pr }).sub(1, 1, pr.w -| 2, pr.h -| 2);
    {
        const model = app.cpuModel();
        var fb: [24]u8 = undefined;
        const freq: []const u8 = if (!btheme.opts.cpu_freq) "" else if (d.get("cpu.mhz")) |m| (if (m >= 1000) fmt(&fb, "{d:.1} GHz", .{m / 1000}) else fmt(&fb, "{d:.0} MHz", .{m})) else "";
        const fw = if (freq.len > 0) ulen(freq) + 3 else 0;
        _ = tag(s, pr, 2, 0, T().div_line, &.{.{ .t = tui.ucut(model, pr.w -| (fw + 6)), .st = titleSt() }}, false);
        if (freq.len > 0) _ = tagR(s, pr, pr.w - 1, 0, T().div_line, &.{.{ .t = freq, .st = titleSt() }}, false);
        var sb: [128]u8 = undefined;
        const sum = coreSummary(app, &sb, nc);
        if (sum.len > 0 and pr.h > 2) _ = tag(s, pr, 2, pr.h - 1, T().div_line, &.{.{ .t = sum, .st = gtext() }}, true);
    }
    if (pin.r.w == 0 or pin.r.h == 0) return;
    var y: usize = 0;
    cpuLine(app, pin.sub(0, y, pin.r.w, 1));
    y += 1;
    if (core_rows > 0) {
        for (0..nc) |i| {
            const c = i / core_rows;
            const row = i % core_rows;
            if (c >= cols or y + row >= pin.r.h) continue;
            const x0 = c * (ew + 1);
            if (c > 0) pin.put(x0 - 1, y + row, 0x2502, divSt());
            coreEntry(app, pin.sub(x0, y + row, ew, 1), i, lw, gw, temp_on);
        }
        y += core_rows;
    }
    if (has_load and y < pin.r.h) {
        loadLine(app, pin.sub(0, y, pin.r.w, 1), true);
        y += 1;
    }
    for (gr[0..ng]) |g| {
        if (y >= pin.r.h) break;
        gpuLine(app, pin.sub(0, y, pin.r.w, 1), g);
        y += 1;
        if (det == 1 and y < pin.r.h and gpuDetail(app, pin.sub(0, y, pin.r.w, 1), g)) y += 1;
    }
}

/// The GPU details that used to have their own box, as one dim line under
/// the GPU row: SM clock and throttle reason (NVIDIA), power against its
/// limit, and the shared-memory pool (AMD GTT). False when there is nothing.
fn hasDetail(app: *App, row: GpuRow) bool {
    const d = &app.dir;
    var k: [32]u8 = undefined;
    const pre = row.prefix();
    return switch (row.kind) {
        .nvidia => d.map.contains(fmt(&k, "{s}.sm", .{pre})) or d.map.contains(fmt(&k, "{s}.pl", .{pre})),
        .amd => d.map.contains(fmt(&k, "{s}.gttt", .{pre})) or d.map.contains(fmt(&k, "{s}.pl", .{pre})),
        .apple => d.map.contains(fmt(&k, "{s}.pl", .{pre})),
    };
}

fn gpuDetail(app: *App, g: Reg, row: GpuRow) bool {
    const d = &app.dir;
    const pre = row.prefix();
    var k: [6][32]u8 = undefined;
    var parts: [4][]const u8 = undefined;
    var np: usize = 0;
    var warn = false;
    var cb: [48]u8 = undefined;
    if (row.kind == .nvidia) if (d.get(fmt(&k[0], "{s}.sm", .{pre}))) |clk| {
        const thr: u32 = if (d.get(fmt(&k[1], "{s}.thr", .{pre}))) |v| @intCast(sys.clampUsize(v, std.math.maxInt(u32))) else 0;
        const why: []const u8 = if (thr & 0x20 != 0 or thr & 0x40 != 0) " · thermal throttle" else if (thr & 0x4 != 0) " · power cap" else "";
        if (why.len > 0) warn = true;
        parts[np] = fmt(&cb, "{d:.0} MHz{s}", .{ clk, why });
        np += 1;
    };
    var pb: [40]u8 = undefined;
    if (row.watts) |w| if (d.get(fmt(&k[2], "{s}.pl", .{pre}))) |l| if (l > 0) {
        var wb: [16]u8 = undefined;
        parts[np] = fmt(&pb, "{s} of {d:.0}W ({d:.0}%)", .{ tui.wattsStr(&wb, w), l, 100 * w / l });
        np += 1;
    };
    var sb: [40]u8 = undefined;
    if (row.kind == .amd) if (d.get(fmt(&k[3], "{s}.gtt", .{pre}))) |u| if (d.get(fmt(&k[4], "{s}.gttt", .{pre}))) |t| if (t > 0) {
        var b1: [16]u8 = undefined;
        var b2: [16]u8 = undefined;
        parts[np] = fmt(&sb, "shared {s}/{s}", .{ mib(&b1, u), mib(&b2, t) });
        np += 1;
    };
    if (np == 0) return false;
    var x: usize = 4;
    for (parts[0..np], 0..) |t, i| {
        const sep: usize = if (i > 0) 3 else 0;
        if (x + sep + ulen(t) > g.r.w) break;
        if (i > 0) x += g.text(x, 0, " · ", gtext());
        x += g.text(x, 0, t, if (warn and i == 0) warnSt() else gtext());
    }
    return true;
}

/// btop's CPU graph: total CPU upward; the lower half shows the GPU total
/// downward on GPU hosts (labelled "total ▲▼ gpu-totals"), or the CPU again
/// inverted (cpu_invert_lower), or nothing with cpu_single_graph.
fn cpuGraph(app: *App, g: Reg, ng: usize) void {
    const w = g.r.w;
    const h = g.r.h;
    if (w == 0 or h == 0) return;
    const cpu_src = pick(app, &app.h_cpu, app.z.cpu[0..app.z.n]);
    const grad = T().cpu;
    const uptime_on = btheme.opts.uptime;
    defer if (uptime_on) if (app.info.num("boot")) |boot| {
        var ub: [32]u8 = undefined;
        const now = if (app.last_t > 0) app.last_t else sys.now();
        var ub2: [40]u8 = undefined;
        const u = fmt(&ub2, " {s}", .{uptimeStr(&ub, now -| sys.satI64(boot))});
        if (h >= 3 and w > ulen(u) + 2) _ = g.text(0, h - 1, u, gtext());
    };
    if (btheme.opts.single_graph or h < 4) {
        g.graphAt(0, 0, w, h, cpu_src, .{ .grad = grad });
        return;
    }
    // GPU totals below whenever the host has any GPU (discrete, Apple or an
    // APU's integrated Radeon), so every GPU host reads the same way; the CPU
    // is mirrored only on hosts without a GPU
    var gd: [tui.max_gpus]tui.GpuDesc = undefined;
    var ms = MaxSrc{};
    for (gd[0..@min(ng, app.gpus(&gd))], 0..) |_, gi| {
        if (ms.n == ms.srcs.len) continue;
        ms.srcs[ms.n] = pick(app, &app.h_gpu[gi], app.z.gpu[gi][0..app.z.n]);
        ms.n += 1;
    }
    if (ms.n > 0) {
        const up = (h - 1) / 2;
        const dn = h - 1 - up;
        g.graphAt(0, 0, w, up, cpu_src, .{ .grad = grad });
        // separator: "────total─▲▼─gpu-totals────"
        for (0..w) |x| g.put(x, up, 0x2500, divSt());
        const lbl = "total ▲▼ gpu-totals";
        const lx = (w -| ulen(lbl)) / 2;
        if (w > ulen(lbl) + 2) _ = g.text(lx, up, lbl, gtext());
        g.graphAt(0, up + 1, w, dn, &ms, .{ .grad = grad, .dir = if (btheme.opts.invert_lower) .down else .up });
        return;
    }
    const up = (h + 1) / 2;
    g.graphAt(0, 0, w, up, cpu_src, .{ .grad = grad });
    g.graphAt(0, up, w, h - up, cpu_src, .{ .grad = grad, .dir = if (btheme.opts.invert_lower) .down else .up });
}

/// "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W": meter, %, temperature history and
/// temperature, package power; the history goes first when narrow.
fn cpuLine(app: *App, g: Reg) void {
    const d = &app.dir;
    const w = g.r.w;
    const cpu = d.get("cpu");
    const temp = d.get("t.cpu");
    var tb: [16]u8 = undefined;
    var wb: [16]u8 = undefined;
    const ttxt: []const u8 = if (temp) |t| fmt(&tb, "{d:.0}°C", .{t}) else "";
    const watts: []const u8 = if (cpuWatts(app)) |x| tui.wattsStr(&wb, x) else "";
    var right: usize = 5; // " 100%"
    if (ttxt.len > 0) right += 1 + ulen(ttxt);
    if (watts.len > 0) right += 1 + ulen(watts);
    const spark: usize = if (temp != null and w >= 4 + right + 16) 5 else 0;
    const mw = w -| (4 + right + (if (spark > 0) spark + 1 else 0));
    _ = g.text(0, 0, "CPU", bold);
    if (mw > 0) g.meterAt(4, 0, mw, cpu);
    var x = 4 + mw;
    var pb: [8]u8 = undefined;
    g.textR(x + 5, 0, if (cpu) |v| fmt(&pb, "{d:.0}%", .{v}) else "", pctStyle(cpu));
    x += 5;
    if (spark > 0) {
        g.graphAt(x + 1, 0, spark, 1, track(app, "t.cpu"), .{ .grad = T().temp, .color = .value, .baseline = T().inactive_fg });
        x += spark + 1;
    }
    if (ttxt.len > 0) {
        x += 1;
        x += g.text(x, 0, ttxt, tempStyle(temp.?));
    }
    if (watts.len > 0 and x + 1 + ulen(watts) <= w) _ = g.text(x + 1, 0, watts, plain);
}

/// "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C"
fn coreEntry(app: *App, g: Reg, i: usize, lw: usize, gw: usize, temp_on: bool) void {
    var nb: [16]u8 = undefined;
    var lb: [8]u8 = undefined;
    _ = g.text(0, 0, nameIdx(&lb, "C{d}", i), bold);
    var x = lw + 1;
    const name = nameIdx(&nb, "c.{d}", i);
    if (gw > 0) {
        g.graphAt(x, 0, gw, 1, track(app, name), .{ .grad = T().cpu, .color = .value, .baseline = T().inactive_fg });
        x += gw;
    }
    const v = app.dir.get(name);
    var pb: [8]u8 = undefined;
    g.textR(x + 5, 0, if (v) |p| fmt(&pb, "{d:.0}%", .{p}) else "", pctStyle(v));
    x += 5;
    if (temp_on) {
        var tn: [16]u8 = undefined;
        const tname = nameIdx(&tn, "t.c.{d}", i);
        if (x + 6 <= g.r.w) g.graphAt(x + 1, 0, 5, 1, track(app, tname), .{ .grad = T().temp, .color = .value, .baseline = T().inactive_fg });
        x += 6;
        if (app.dir.get(tname)) |t| {
            var tb: [16]u8 = undefined;
            g.textR(@min(g.r.w, x + 6), 0, fmt(&tb, "{d:.0}°C", .{t}), tempStyle(t));
        }
    }
}

/// Per-core percentages as compact numbers ("51 50 │ 72 53 ..."), wrapping.
fn coreNumberRows(app: *App, nc: usize, w: usize) usize {
    var rows: usize = 1;
    var x: usize = 0;
    const brk: ?usize = if (app.info.num("cores.e")) |e| sys.clampUsize(e, nc) else null;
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
    const brk: ?usize = if (app.info.num("cores.e")) |e| sys.clampUsize(e, nc) else null;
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
            g.put(x, y, 0x2502, plain);
            x += 2;
        }
        x += g.text(x, y, t, pctStyle(v));
    }
    return y + 1;
}

/// "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W": meter, %, utilization
/// history, memory, temperature history and temperature, power; fields go
/// from the right when narrow.
fn gpuLine(app: *App, g: Reg, row: GpuRow) void {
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
    // optional parts, dropped from the right: watts, temp, temp history,
    // memory, util history
    var lens = [_]usize{ 6, ulen(mem), 6, ulen(temp), ulen(watts) };
    if (mem.len == 0) lens[1] = 0;
    if (row.temp == null) lens[2] = 0;
    var right: usize = 5;
    for (lens) |l| if (l > 0) {
        right += 1 + l;
    };
    var k: usize = lens.len;
    while (k > 0 and lw + 8 + right > w) {
        k -= 1;
        if (lens[k] > 0) right -= 1 + lens[k];
        lens[k] = 0;
    }
    const mw = w -| (lw + right);
    _ = g.text(0, 0, row.label, bold);
    if (mw > 0) g.meterAt(lw, 0, mw, row.util);
    var x = lw + mw;
    var pb: [8]u8 = undefined;
    g.textR(x + 5, 0, if (row.util) |u| fmt(&pb, "{d:.0}%", .{u}) else "", pctStyle(row.util));
    x += 5;
    var tn: [32]u8 = undefined;
    if (lens[0] > 0) {
        g.graphAt(x + 1, 0, 5, 1, pick(app, &app.h_gpu[row.gi], app.z.gpu[row.gi][0..app.z.n]), .{ .grad = T().cpu, .color = .value, .baseline = T().inactive_fg });
        x += 6;
    }
    if (lens[1] > 0) {
        x += 1;
        x += g.text(x, 0, mem, plain);
    }
    if (lens[2] > 0) {
        g.graphAt(x + 1, 0, 5, 1, track(app, fmt(&tn, "{s}.t", .{row.prefix()})), .{ .grad = T().temp, .color = .value, .baseline = T().inactive_fg });
        x += 6;
    }
    if (lens[3] > 0) {
        x += 1;
        x += g.text(x, 0, temp, tempStyle(row.temp.?));
    }
    if (lens[4] > 0) {
        x += 1;
        x += g.text(x, 0, watts, plain);
    }
}

/// "Load avg: 9.32 9.42 9.36", right-aligned in the info box.
fn loadLine(app: *App, g: Reg, right: bool) void {
    const d = &app.dir;
    var lb: [64]u8 = undefined;
    const l1 = d.get("load1") orelse return;
    const t = if (d.get("load5")) |l5|
        fmt(&lb, "{d:.2} {d:.2} {d:.2}", .{ l1, l5, d.get("load15") orelse 0 })
    else
        fmt(&lb, "{d:.2}", .{l1});
    const nc: f64 = app.info.num("cores") orelse 1;
    const x0 = if (right) g.r.w -| (10 + ulen(t)) else 0;
    const x = x0 + g.text(x0, 0, "Load avg: ", plain);
    _ = g.text(x, 0, t, pctStyle(100 * l1 / @max(nc, 1)));
}

// ---------------------------------------------------------------- memory

const MemItem = struct { label: []const u8, series: []const u8 };

// Memory kinds of the merged view, bottom of the stack first (vitals'
// classic colours, as truecolour).
/// vitals' four memory kinds in the theme's hues: app = used, wired =
/// available, comp = a blend of used and cached, cache = cached.
fn memInks() [4]Ink {
    const t = T();
    const u = t.used.e;
    const c = t.cached.e;
    const comp = Ink.rgb(@intCast((@as(u16, u.r8()) + c.r8()) / 2), @intCast((@as(u16, u.g8()) + c.g8()) / 2), @intCast((@as(u16, u.b8()) + c.b8()) / 2));
    return .{ u, t.available.e, comp, t.cached.m };
}
/// Segment names as each OS reports them: macOS's Activity Monitor terms,
/// and on Linux used (anonymous/app), kernel (unreclaimable slab, stacks,
/// page tables), zram and buffers/cache.
const mem_names_mac = [4][]const u8{ "app", "wired", "comp", "cache" };
const mem_names_linux = [4][]const u8{ "used", "kernel", "zram", "cache" };
fn memNames(app: *App) *const [4][]const u8 {
    return if (std.mem.eql(u8, app.info.get("os") orelse "", "linux")) &mem_names_linux else &mem_names_mac;
}

fn memBox(app: *App, r: Rect) void {
    const s = &app.scr;
    const d = &app.dir;
    const in = box(s, r, T().mem_box, "", "mem");
    if (in.r.w < 8 or in.r.h == 0) return;
    if (d.get("psi.mem")) |pm| if (pm >= 1) {
        var pb: [64]u8 = undefined;
        if (!bare) borderText(s, r, 2, r.h - 1, fmt(&pb, " memory pressure {d:.0}% stalled · io {d:.0}% ", .{ pm, d.get("psi.io") orelse 0 }), warnSt());
    };
    const total = d.get("mem.total") orelse {
        _ = in.text(0, 0, "no memory data", plain);
        return;
    };
    if (app.mem_split) return memSplit(app, in, total);
    const mem_inks = memInks();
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
    // narrow boxes: used only, so the meter keeps at least 6 cells
    const full = fmt(&tb, "{s}/{s}", .{ mib(&b1, used), mib(&b2, total) });
    const right = if (in.r.w >= 4 + 6 + 5 + ulen(full) + 1) full else mib(&b2, used);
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
        while (drawn < bw) : (drawn += 1) in.put(4 + drawn, 0, 0x25A0, .{ .fg = T().meter_bg });
    }
    var pb: [8]u8 = undefined;
    in.textR(4 + bw + 5, 0, fmt(&pb, "{d:.0}%", .{pct}), pctStyle(pct));
    in.textR(in.r.w, 0, right, plain);
    if (in.r.h < 2) return;
    // legend, wrapped onto a second row when the box is narrow:
    // ■app 18.6G ■wired 1.5G ■comp 3.4G ■cache 37.6G free 1.5G
    var x: usize = 0;
    var ly: usize = 1;
    const names = memNames(app);
    const avail = d.get("mem.avail");
    const linux = names == &mem_names_linux;
    for (0..6) |k| {
        if (k == 2 and comp_name == null) continue;
        if (k == 5 and (!linux or avail == null)) continue;
        var hb: [16]u8 = undefined;
        var lb: [32]u8 = undefined;
        const t = if (k < 4) fmt(&lb, "{s} {s}", .{ names[k], mib(&hb, v[k]) }) else if (k == 4) fmt(&lb, "free {s}", .{mib(&hb, free)}) else fmt(&lb, "avail {s}", .{mib(&hb, avail.?)});
        const tst: Style = if (k < 4) plain else st(T().free.m);
        const need = ulen(t) + @as(usize, if (k < 4) 1 else 0);
        if (x > 0 and x + need > in.r.w) {
            if (ly + 1 >= in.r.h -| 1) break;
            ly += 1;
            x = 0;
        }
        if (k < 4) x += in.text(x, ly, "■", .{ .fg = mem_inks[k] });
        x += in.text(x, ly, t, tst) + 1;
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
            var cs = Style{};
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

/// btop's gradient for a memory kind (split view).
fn memGrad(series: []const u8) graph.Grad {
    const e = std.mem.endsWith;
    if (e(u8, series, ".avail")) return T().available;
    if (e(u8, series, ".cache")) return T().cached;
    if (e(u8, series, ".free")) return T().free;
    return T().used;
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
        .{ .label = "Used", .series = "mem.app" },
        .{ .label = "Kernel", .series = "mem.wired" },
        .{ .label = "Zram", .series = "zram.mem" },
        .{ .label = "Cached", .series = "mem.cache" },
        .{ .label = "Free", .series = "mem.free" },
        .{ .label = "Available", .series = "mem.avail" },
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
            const x = in.text(0, y, fmt(&lb, "{s}:", .{it.label}), plain);
            in.textR(@max(x + 5, 16), y, ptxt, pctStyle(pct));
            in.textR(in.r.w, y, val, plain);
            in.graphAt(0, y + 1, in.r.w, per - 1, src, .{ .top = total, .grad = memGrad(it.series) });
        } else {
            const y = 1 + i;
            if (y >= in.r.h) break;
            const lw: usize = if (in.r.w >= 30) 12 else 6;
            var lb: [16]u8 = undefined;
            const lab = fmt(&lb, "{s}:", .{tui.ucut(it.label, lw - 1)});
            _ = in.text(0, y, lab, plain);
            in.textR(lw + 4, y, ptxt, pctStyle(pct));
            const vw = ulen(val);
            const gx = lw + 5;
            if (in.r.w > gx + vw + 2) in.graphAt(gx, y, in.r.w - gx - vw - 1, 1, src, .{ .top = total, .color = .value, .grad = memGrad(it.series) });
            in.textR(in.r.w, y, val, plain);
        }
    }
}

// ---------------------------------------------------------------- disks

const DiskEnt = struct {
    label: []const u8,
    kind: enum { fs, swap, bare },
    size: f64 = 0,
    used: f64 = 0,
    ms: MaxSrc = .{},
    has_io: bool = false,
    rd: f64 = 0,
    wr: f64 = 0,
    util: ?f64 = null,

    /// Rows this entry takes in layout mode m (4: name, IO, Used, Free;
    /// 3: no Free; 2: name with rates, Used; 1: one line).
    fn rows(e: *const DiskEnt, m: usize) usize {
        return switch (e.kind) {
            .fs => m,
            .swap => if (m == 4) 3 else if (m >= 2) 2 else 1,
            .bare => if (m >= 2) 2 else 1,
        };
    }
};

fn diskBox(app: *App, r: Rect) void {
    const s = &app.scr;
    const d = &app.dir;
    const in = box(s, r, T().mem_box, "", "disks");
    if (in.r.w < 12 or in.r.h == 0) return;
    var ents: [24]DiskEnt = undefined;
    var n: usize = 0;
    // the only disk, when filesystems do not name theirs (macOS)
    var only_disk: ?[]const u8 = null;
    var ndisk: usize = 0;
    for (d.names) |name| if (std.mem.startsWith(u8, name, "d.") and std.mem.endsWith(u8, name, ".u") and name.len >= 4) {
        ndisk += 1;
        only_disk = name[2 .. name.len - 2];
    };
    if (ndisk != 1) only_disk = null;
    for (d.names) |name| {
        if (n + 2 >= ents.len) break;
        if (!std.mem.startsWith(u8, name, "fs.") or !std.mem.endsWith(u8, name, ".size") or name.len < 8) continue;
        const label = name[3 .. name.len - 5];
        var e = DiskEnt{ .label = label, .kind = .fs };
        var kb: [96]u8 = undefined;
        e.size = d.get(name) orelse 0;
        e.used = d.get(fmt(&kb, "fs.{s}.used", .{label})) orelse 0;
        var it = std.mem.splitScalar(u8, app.info.get(fmt(&kb, "fs.{s}.dev", .{label})) orelse (only_disk orelse ""), ',');
        while (it.next()) |dev| {
            if (dev.len == 0) continue;
            var nb: [96]u8 = undefined;
            const src = track(app, fmt(&nb, "d.{s}.u", .{dev}));
            if (src == .none) continue;
            if (e.ms.n < e.ms.srcs.len) {
                e.ms.srcs[e.ms.n] = src;
                e.ms.n += 1;
            }
            e.has_io = true;
            e.rd += d.get(fmt(&nb, "d.{s}.r", .{dev})) orelse 0;
            e.wr += d.get(fmt(&nb, "d.{s}.w", .{dev})) orelse 0;
        }
        ents[n] = e;
        n += 1;
    }
    const swap_total = d.get("swap.total") orelse 0;
    if (btheme.opts.swap_disk and swap_total > 0) {
        ents[n] = .{ .label = "swap", .kind = .swap, .size = swap_total, .used = d.get("swap.used") orelse 0 };
        n += 1;
    }
    // disks under no listed filesystem get an I/O entry (as classic shows)
    if (only_disk == null) for (d.names) |name| {
        if (n == ents.len) break;
        if (!std.mem.startsWith(u8, name, "d.") or !std.mem.endsWith(u8, name, ".u") or name.len < 4) continue;
        const dev = name[2 .. name.len - 2];
        var claimed = false;
        for (ents[0..n]) |e| {
            if (e.kind != .fs) continue;
            var kb: [96]u8 = undefined;
            var it = std.mem.splitScalar(u8, app.info.get(fmt(&kb, "fs.{s}.dev", .{e.label})) orelse "", ',');
            while (it.next()) |x| if (std.mem.eql(u8, x, dev)) {
                claimed = true;
            };
        }
        if (claimed) continue;
        var e = DiskEnt{ .label = dev, .kind = .bare, .has_io = true };
        e.ms.srcs[0] = track(app, name);
        e.ms.n = 1;
        var nb: [96]u8 = undefined;
        e.rd = d.get(fmt(&nb, "d.{s}.r", .{dev})) orelse 0;
        e.wr = d.get(fmt(&nb, "d.{s}.w", .{dev})) orelse 0;
        e.util = d.get(name);
        ents[n] = e;
        n += 1;
    };
    if (n == 0) {
        _ = in.text(0, 0, "no filesystems", plain);
        return;
    }
    // the most detailed mode that fits every entry
    var mode: usize = 4;
    while (mode > 1) : (mode -= 1) {
        var need: usize = 0;
        for (ents[0..n]) |*e| need += e.rows(mode);
        if (need <= in.r.h) break;
    }
    var y: usize = 0;
    for (ents[0..n], 0..) |*e, ei| {
        if (y >= in.r.h) break;
        const g = in.sub(0, y, in.r.w, e.rows(mode));
        y += e.rows(mode);
        var ec = e.*;
        var mb: [16]u8 = undefined;
        if (e.kind != .swap) ec.label = tui.masked(&mb, 2, "disk", ei + 1, e.label);
        diskEntry(app, g, &ec, mode);
    }
}

fn diskEntry(app: *App, g: Reg, e: *const DiskEnt, mode: usize) void {
    _ = app;
    const w = g.r.w;
    const lw: usize = @min(@max(ulen(e.label), 4), 12);
    const pct: ?f64 = if (e.size > 0) 100 * e.used / e.size else null;
    var sb: [16]u8 = undefined;
    var ub: [16]u8 = undefined;
    var pb: [8]u8 = undefined;
    if (mode == 1) {
        // name ■■■■ 45% 420G/1.9T   (or: name IO ⣀⣤ ▼1M ▲2M 12%)
        _ = g.text(0, 0, tui.ucut(e.label, lw), titleSt());
        if (e.kind == .bare) return ioLine(g, lw + 1, e, true);
        var tb: [40]u8 = undefined;
        const tail = fmt(&tb, "{s}/{s}", .{ mib(&ub, e.used), mib(&sb, e.size) });
        const mx = lw + 1;
        const room = w -| (mx + 5 + ulen(tail) + 1);
        if (room > 0) g.meterG(mx, 0, room, pct, T().used);
        g.textR(mx + room + 5, 0, if (pct) |p| fmt(&pb, "{d:.0}%", .{p}) else "", pctStyle(pct));
        g.textR(w, 0, tail, plain);
        return;
    }
    // header: "name ───── ▼1.2M ▲300K ── 1.81T"
    _ = g.text(0, 0, tui.ucut(e.label, lw), titleSt());
    const size_s: []const u8 = if (e.kind == .bare) "" else mib(&sb, e.size);
    var x: usize = @min(e.label.len, lw);
    const end = w -| (ulen(size_s) + 1);
    var rb: [48]u8 = undefined;
    var r1: [16]u8 = undefined;
    var r2: [16]u8 = undefined;
    const rates: []const u8 = if (e.has_io and btheme.opts.io_stat) fmt(&rb, " ▼{s} ▲{s} ", .{ human(&r1, e.rd * 1024, ""), human(&r2, e.wr * 1024, "") }) else "";
    const rx = end -| ulen(rates);
    while (x < w -| ulen(size_s)) : (x += 1) g.put(x, 0, 0x2500, divSt());
    if (rates.len > 0 and rx > lw + 2) _ = g.text(rx, 0, rates, plain);
    if (size_s.len > 0) g.textR(w, 0, size_s, plain);
    var y: usize = 1;
    // IO row (modes 3 and 4)
    if (mode >= 3 or e.kind == .bare) if (e.has_io and y < g.r.h) {
        ioLine(g.sub(0, y, w, 1), 0, e, false);
        y += 1;
    };
    if (e.kind == .bare) return;
    // Used / Free
    const rows_left = g.r.h -| y;
    const fields = [_]struct { l: []const u8, v: f64, grad: graph.Grad }{
        .{ .l = "Used:", .v = e.used, .grad = T().used },
        .{ .l = "Free:", .v = @max(0, e.size - e.used), .grad = T().free },
    };
    for (fields[0..@min(rows_left, 2)]) |f| {
        const fp: ?f64 = if (e.size > 0) 100 * f.v / e.size else null;
        const vs = mib(&ub, f.v);
        _ = g.text(1, y, f.l, plain);
        g.textR(11, y, if (fp) |p| fmt(&pb, "{d:.0}%", .{p}) else "", pctStyle(fp));
        const mx: usize = 12;
        if (w > mx + ulen(vs) + 2) g.meterG(mx, y, w - mx - ulen(vs) - 1, fp, f.grad);
        g.textR(w, y, vs, plain);
        y += 1;
    }
}

/// " IO% ⣀⣀⣤⣶" (and with `rates`: "▼1M ▲2M 12%" at the end).
fn ioLine(g: Reg, x0: usize, e: *const DiskEnt, rates: bool) void {
    const w = g.r.w;
    var tail_b: [48]u8 = undefined;
    var r1: [16]u8 = undefined;
    var r2: [16]u8 = undefined;
    var pb: [8]u8 = undefined;
    const tail: []const u8 = if (rates) fmt(&tail_b, "▼{s} ▲{s} {s}", .{ human(&r1, e.rd * 1024, ""), human(&r2, e.wr * 1024, ""), if (e.util) |v| fmt(&pb, "{d:3.0}%", .{v}) else "" }) else "";
    const tx = w -| ulen(tail);
    if (tail.len > 0 and tx > x0 + 1) g.textR(w, 0, tail, plain);
    _ = g.text(x0 + 1, 0, "IO%", plain);
    const gx = x0 + 5;
    const gend = if (tail.len > 0) tx -| 1 else w -| 1;
    if (gend > gx + 2) g.graphAt(gx, 0, gend - gx, 1, &e.ms, .{ .grad = T().cpu, .color = .value, .baseline = T().inactive_fg });
}

// ---------------------------------------------------------------- network

fn netBox(app: *App, r: Rect) void {
    const s = &app.scr;
    const d = &app.dir;
    const col = T().net_box;
    const in = box(s, r, col, "", "net");
    if (in.r.w < 10 or in.r.h < 2) return;
    // physical interfaces: the busiest names the box, totals are summed
    var best: []const u8 = "";
    var best_tot: f64 = -1;
    var rx_tot: ?f64 = null;
    var tx_tot: ?f64 = null;
    for (d.names) |name| {
        if (!std.mem.startsWith(u8, name, "n.") or !std.mem.endsWith(u8, name, ".rxtot") or name.len < 8) continue;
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
        for (d.names) |name| if (std.mem.startsWith(u8, name, "n.") and std.mem.endsWith(u8, name, ".rx") and name.len >= 5) {
            const ifn = name[2 .. name.len - 3];
            const kind = app.ifaceKind(ifn);
            if (std.mem.eql(u8, kind, "ether") or std.mem.eql(u8, kind, "wifi")) {
                best = ifn;
                break;
            }
        };
    }
    // title: "┐192.168.1.5┌" after the name; right: "┐sync┌┐auto┌┐en0┌"
    {
        var x: usize = 2 + tagWidth(&.{.{ .t = "net", .st = plain }});
        var kb: [64]u8 = undefined;
        const ip = if (best.len > 0 and tui.privacy == 0) app.info.get(fmt(&kb, "addr.{s}", .{best})) orelse "" else "";
        x += tag(s, r, x, 0, col, &.{.{ .t = ip, .st = titleSt() }}, false);
        var end = r.w - 1;
        if (tui.privacy < 2) end -|= tagR(s, r, end, 0, col, &.{.{ .t = best, .st = titleSt() }}, false);
        const sync_st: Style = if (app.net_sync) titleSt() else inactive();
        if (end > x + 8) _ = tagR(s, r, end, 0, col, &.{ .{ .t = "s", .st = hiSt() }, .{ .t = "ync", .st = sync_st } }, false);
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
            const t = fmt(&tl, "{s} ▼{s} ▲{s}", .{ tui.vpnLabel(), rateStr(&a1, ts_rx orelse 0), rateStr(&a2, ts_tx orelse 0) });
            if (!bare) _ = tagR(s, r, r.w - 1, r.h - 1, col, &.{.{ .t = t, .st = gtext() }}, true);
        }
    }
    const der = app.derive(&app.dir);
    const zoomed = app.zoomed();
    const rx_src = pick(app, &app.h_rx, app.z.rx[0..app.z.n]);
    const tx_src = pick(app, &app.h_tx, app.z.tx[0..app.z.n]);
    // rates box on the right when there is room, else two lines below
    const ib_w: usize = 27;
    const side = in.r.w >= ib_w + 20 and in.r.h >= 6;
    const info_rows: usize = if (side) 0 else @as(usize, @min(2, in.r.h -| 2));
    const gw = if (side) in.r.w - ib_w else in.r.w;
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
    in.graphAt(0, 0, gw, up_h, rx_src, .{ .top = rtop, .dir = .up, .grad = T().download });
    in.graphAt(0, up_h, gw, dn_h, tx_src, .{ .top = ttop, .dir = .down, .grad = T().upload });
    // scale labels: top-left and bottom-left
    var lb1: [24]u8 = undefined;
    var lb2: [24]u8 = undefined;
    if (gw > 8) {
        _ = in.text(0, 0, human(&lb1, rtop, ""), gtext());
        if (dn_h > 0) _ = in.text(0, gh_total - 1, human(&lb2, ttop, ""), gtext());
    }
    const rx = der.rx orelse 0;
    const tx = der.tx orelse 0;
    if (side) {
        // "▼ 5.97 KiB/s (0.05 Mbps)" / "▼ Top: …" / "▼ Total: …", then ▲
        const per: usize = if (in.r.h >= 10) 3 else if (in.r.h >= 8) 2 else 1;
        const gap: usize = if (in.r.h >= 2 * per + 3) 1 else 0;
        const bh = 2 * per + gap + 2;
        const br = Rect{ .x = in.r.x + gw, .y = in.r.y + (in.r.h -| bh) / 2, .w = ib_w, .h = @min(bh, in.r.h) };
        frame(s, br, T().div_line);
        _ = tag(s, br, 2, 0, T().div_line, &.{.{ .t = "download", .st = titleSt() }}, false);
        _ = tag(s, br, 2, br.h - 1, T().div_line, &.{.{ .t = "upload", .st = titleSt() }}, true);
        const g = (Reg{ .s = s, .r = br }).sub(1, 1, br.w - 2, br.h -| 2);
        netInfo(g, 0, per, "▼", T().download.e, rx, rx_max, rx_tot, zoomed);
        netInfo(g, per + gap, per, "▲", T().upload.e, tx, tx_max, tx_tot, zoomed);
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
            _ = in.text(0, y0 + 1, t2, plain);
        }
    }
}

fn netInfo(g: Reg, y: usize, rows: usize, arrow: []const u8, col: Ink, now: f64, top: f64, total: ?f64, zoomed: bool) void {
    if (rows == 0 or y >= g.r.h) return;
    var a: [24]u8 = undefined;
    var b: [24]u8 = undefined;
    var lb: [64]u8 = undefined;
    _ = g.text(0, y, arrow, st(col));
    _ = g.text(2, y, fmt(&lb, "{s} ({s})", .{ rateStr(&a, now), mbps(&b, now) }), plain);
    if (rows > 1 and y + 1 < g.r.h) {
        var c1: [24]u8 = undefined;
        _ = g.text(0, y + 1, arrow, st(col));
        _ = g.text(2, y + 1, if (zoomed) "Peak:" else "Top:", plain);
        g.textR(g.r.w, y + 1, rateStr(&c1, top), plain);
    }
    if (rows > 2 and y + 2 < g.r.h) if (total) |t| {
        var c2: [24]u8 = undefined;
        _ = g.text(0, y + 2, arrow, st(col));
        _ = g.text(2, y + 2, "Total:", plain);
        g.textR(g.r.w, y + 2, mib(&c2, t), plain);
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
        // with the process and sensors boxes, both ways of the `o` key
        for ([_]Opts{ .{ .has_power = true, .procs = true, .sensors = true }, .{ .procs = true }, .{ .has_power = true, .sensors = true } }) |o0| for ([_]bool{ false, true }) |flip| {
            var o = o0;
            o.flip = flip;
            const p = planWith(sz[0], sz[1], o);
            var cover: [200 * 60]u8 = @splat(0);
            for ([_]Rect{ p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors }) |r| {
                if (r.h == 0 or r.w == 0) continue;
                try testing.expect(r.w >= 4 and r.h >= 3);
                try testing.expect(r.x + r.w <= sz[0] and r.y + r.h <= p.footer_y);
                for (r.y..r.y + r.h) |y| for (r.x..r.x + r.w) |x| {
                    cover[y * 200 + x] += 1;
                };
            }
            for (0..p.footer_y) |y| for (0..sz[0]) |x| try testing.expectEqual(@as(u8, 1), cover[y * 200 + x]);
            const on = (p.procs.h > 0) or (p.sensors.h > 0);
            switch (p.kind) {
                // wide: on unless toggled off; medium: off unless toggled on
                .wide => try testing.expectEqual(!flip, on),
                .medium => try testing.expectEqual(flip, on),
                else => if (flip) try testing.expect(!on),
            }
        };
    }
    // narrow 60x40 has room for the process box after the others
    try testing.expect(planWith(60, 40, .{ .has_power = true, .procs = true, .sensors = true }).procs.h >= 6);
    // a strip 200 wide takes both
    const sp = planWith(200, 14, .{ .has_power = true, .procs = true, .sensors = true });
    try testing.expect(sp.procs.h > 0 and sp.sensors.h > 0);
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

pub fn fakeApp(gpa: std.mem.Allocator, cfg: *@import("config.zig").Config, mac: bool) !*App {
    const app = try gpa.create(App);
    app.* = App{
        .gpa = gpa,
        .cfg = cfg,
        .scr = .{ .gpa = gpa },
        .vscr = .{ .gpa = gpa },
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
        "host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"
    else
        "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n");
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

/// Give a fake app the process and sensors boxes: the info keys a new
/// daemon sends and one answer of each.
pub fn fakePanels(app: *App) void {
    var ib: [4096]u8 = undefined;
    const cur = app.info.buf[0..app.info.len];
    app.info.set(std.fmt.bufPrint(&ib, "{s}procs=cpu,mem,disk,energy\nsensors=1\n", .{cur}) catch unreachable);
    var pb: [8192]u8 = undefined;
    var n: usize = 0;
    const head = "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n";
    @memcpy(pb[0..head.len], head);
    n = head.len;
    for (0..60) |i| {
        const row = std.fmt.bufPrint(pb[n..], "{d}\tsecretuser\t{d}.5\t{d}\t{d}\t{d}\t-\t-\t{d}.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n", .{ 1000 + i, 99 - i, (60 - i) * 1048576, i * 4096, i * 512, i % 7 }) catch break;
        n += row.len;
    }
    app.pv.onProcs(app.gpa, pb[0..n]);
    const sens = "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\ndrives\tnvme0 Composite\tC\t41.85\t84.85\n" ++
        "board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n" ++
        "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n";
    app.pv.onSensors(app.gpa, sens);
}

pub fn freeApp(app: *App) void {
    const gpa = app.gpa;
    app.scr.deinit();
    app.vscr.deinit();
    app.dir.deinit();
    app.jobs.deinit();
    app.pv.deinit(gpa);
    app.tracks.deinit();
    app.hosts.deinit(gpa);
    gpa.destroy(app);
}

test "btop layout writes stay inside their boxes at every size" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const sizes = [_][2]usize{ .{ 200, 55 }, .{ 160, 50 }, .{ 120, 40 }, .{ 80, 30 }, .{ 40, 60 }, .{ 60, 40 }, .{ 100, 24 }, .{ 150, 24 },
        // strip (bottom pane), sidebar, ticker and in-between sizes
        .{ 200, 10 }, .{ 160, 12 }, .{ 120, 16 }, .{ 100, 8 }, .{ 60, 20 }, .{ 48, 6 }, .{ 24, 50 }, .{ 34, 40 }, .{ 16, 30 }, .{ 30, 12 }, .{ 120, 4 }, .{ 80, 3 }, .{ 20, 2 } };
    for ([_]bool{ false, true }) |mac| for ([_]u8{ 0, 1, 2 }) |pmode| {
        const app = try fakeApp(gpa, &cfg, mac);
        defer freeApp(app);
        // 0: an old daemon (no panels); 1: panels as default; 2: `o` pressed
        if (pmode > 0) fakePanels(app);
        app.panels_flip = pmode == 2;
        for (sizes) |sz| {
            try app.scr.resize(sz[0], sz[1]);
            // a page taller than the window is checked at every position
            app.vscroll = 0;
            var seen_procs = false;
            var seen_sensors = false;
            while (true) {
                app.scr.clear();
                app.scr.clipped = 0;
                draw(app);
                if (app.scr.clipped != 0) std.debug.print("clipped writes at {d}x{d} mac={} panels={d} scroll={d}: {d}\n", .{ sz[0], sz[1], mac, pmode, app.vscroll, app.scr.clipped });
                try testing.expectEqual(@as(usize, 0), app.scr.clipped);
                // the CPU box has its rounded corner and the last row is used
                // (footer, or a box bottom in short panes); the ticker is unboxed
                const want: u21 = if (sz[0] < bare_below and sz[1] >= 6 and plan(sz[0], sz[1], false, true).kind == .narrow) 0x2500 else 0x256D;
                if (sz[1] >= 6 and app.vscroll == 0) try testing.expectEqual(want, app.scr.back[0].ch);
                if (sz[1] >= 6 and sz[0] >= bare_below) try testing.expect(app.scr.back[(sz[1] - 1) * sz[0]].ch != ' ');
                seen_procs = seen_procs or screenHas(&app.scr, "sshd-session");
                seen_sensors = seen_sensors or screenHas(&app.scr, "cpu");
                if (app.vscroll >= app.vmax) break;
                app.vscroll = @min(app.vscroll + 3, app.vmax);
            }
            // the boxes show their rows wherever the layout gave them room
            const p = planWith(sz[0], sz[1], app.boxOpts(true));
            if (p.procs.h >= 4 and p.procs.w >= 30 and !seen_procs) {
                std.debug.print("no process rows at {d}x{d} mac={} panels={d}\n", .{ sz[0], sz[1], mac, pmode });
                var line: [4096]u8 = undefined;
                for (0..app.scr.h) |y| {
                    var n: usize = 0;
                    for (0..app.scr.w) |x| n += std.unicode.utf8Encode(app.scr.back[y * app.scr.w + x].ch, line[n..][0..4]) catch 0;
                    std.debug.print("{s}\n", .{line[0..n]});
                }
                return error.TestUnexpectedResult;
            }
            if (p.sensors.h >= 3 and p.sensors.w >= 24) try testing.expect(seen_sensors);
        }
    };
}

test "process box: sort keys, scrolling, only offered keys shown" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, false);
    defer freeApp(app);
    fakePanels(app);
    try app.scr.resize(200, 55);
    app.scr.clear();
    draw(app);
    try testing.expect(app.pv.want_procs and app.pv.want_sensors);
    try testing.expect(screenHas(&app.scr, "c cpu"));
    try testing.expect(screenHas(&app.scr, "e energy"));
    try testing.expect(!screenHas(&app.scr, "n net")); // not offered by this host
    try testing.expect(screenHas(&app.scr, "W est"));
    try testing.expect(screenHas(&app.scr, "37 other users"));
    try testing.expect(screenHas(&app.scr, "↑↓ 1-"));
    // keys: m sorts by memory, n (not offered) does nothing, ↓ scrolls
    try testing.expect(app.pv.onKey('m', &app.info));
    try testing.expect(!app.pv.onKey('n', &app.info));
    try testing.expectEqual(@import("procs.zig").Key.mem, app.pv.key);
    app.pv.scrollBy(5);
    try testing.expectEqual(@as(usize, 5), app.pv.scroll);
    app.pv.scrollBy(-100);
    try testing.expectEqual(@as(usize, 0), app.pv.scroll);
    app.pv.scrollBy(10_000); // clamped to the last page
    try testing.expect(app.pv.scroll + app.pv.visible <= 412);
    app.scr.clear();
    app.scr.clipped = 0;
    draw(app);
    try testing.expectEqual(@as(usize, 0), app.scr.clipped);
}

test "classic and fleet views do not ask for processes or sensors" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, true);
    defer freeApp(app);
    fakePanels(app);
    app.style = .classic;
    try app.scr.resize(200, 55);
    app.pv.want_procs = false;
    app.pv.want_sensors = false;
    app.scr.clear();
    app.draw();
    try testing.expect(!app.pv.want_procs and !app.pv.want_sensors);
}

test "leaving the btop view stops the process and sensor requests" {
    // regression: want_procs was reset only when the btop view drew, so after
    // `b` (classic) or `j` (jobs) the TUI kept asking every interval
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, false);
    defer freeApp(app);
    fakePanels(app);
    try app.scr.resize(200, 55);
    app.draw();
    try testing.expect(app.pv.want_procs and app.pv.want_sensors);
    app.style = .classic;
    app.draw();
    try testing.expect(!app.pv.want_procs and !app.pv.want_sensors);
    app.style = .btop;
    app.draw();
    try testing.expect(app.pv.want_procs);
    app.show_jobs = true;
    app.draw();
    try testing.expect(!app.pv.want_procs and !app.pv.want_sensors);
    app.show_jobs = false;
    // `o` hides the boxes
    app.panels_flip = true;
    app.draw();
    try testing.expect(!app.pv.want_procs and !app.pv.want_sensors);
    app.panels_flip = false;
    app.draw();
    try testing.expect(app.pv.want_procs);
    // too small to draw anything
    try app.scr.resize(10, 1);
    app.draw();
    try testing.expect(!app.pv.want_procs and !app.pv.want_sensors);
}

test "process box below 35 columns: the header lines up with the rows" {
    // regression: without the pid column the header drew its titles from
    // x = 0 and then wrote "Program" over them
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, false);
    defer freeApp(app);
    fakePanels(app);
    for ([_]usize{ 22, 28, 30, 34, 36, 40, 60 }) |w| {
        try app.scr.resize(w, 12);
        app.scr.clear();
        pbox.procBox(app, .{ .x = 0, .y = 0, .w = w, .h = 12 });
        var hb: [512]u8 = undefined;
        var rb: [512]u8 = undefined;
        const head = screenRow(&app.scr, 1, &hb);
        const row = screenRow(&app.scr, 2, &rb);
        // fakePanels' first row: cpu 99.5, name sshd-session
        const hc = std.mem.indexOf(u8, head, "Cpu%") orelse return error.TestUnexpectedResult;
        const rc = std.mem.indexOf(u8, row, "99.5") orelse return error.TestUnexpectedResult;
        try testing.expectEqual(hc, rc);
        const hp = std.mem.indexOf(u8, head, "Program") orelse return error.TestUnexpectedResult;
        const rp = std.mem.indexOf(u8, row, "sshd-session") orelse return error.TestUnexpectedResult;
        try testing.expectEqual(hp, rp);
    }
}

/// One screen row as ASCII ('?' for anything else), for column checks.
fn screenRow(sc: *const Screen, y: usize, buf: []u8) []const u8 {
    for (0..sc.w) |x| {
        const ch = sc.back[y * sc.w + x].ch;
        buf[x] = if (ch < 128) @intCast(ch) else '?';
    }
    return buf[0..sc.w];
}

test "btop boxes do not move when values change" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, false);
    defer freeApp(app);
    try app.scr.resize(160, 50);
    var first: [160 * 50]bool = undefined;
    for (0..12) |fr| {
        // values that add or drop lines in classic: n/a fields, pressure, parts
        for (app.dir.vals, 0..) |*v, i| v.* = if ((i + fr) % 5 == 0) series_missing else @intCast(5 + (i * 13 + fr * 29) % 95);
        app.scr.clear();
        app.scr.clipped = 0;
        draw(app);
        try testing.expectEqual(@as(usize, 0), app.scr.clipped);
        for (app.scr.back, 0..) |c, i| {
            const corner = c.ch == 0x256D or c.ch == 0x256F;
            if (fr == 0) first[i] = corner else try testing.expectEqual(first[i], corner);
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
        app.conn = if (conning) null else .{ .fd = sys.invalid_sock, .gpa = gpa };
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
    app.conn = .{ .fd = sys.invalid_sock, .gpa = gpa };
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
    app.conn = .{ .fd = sys.invalid_sock, .gpa = gpa }; // connected, frames pending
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

test "privacy 2 shows the tailnet traffic as vpn, not the product name" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, false);
    defer freeApp(app);
    defer tui.privacy = 0;
    // add a tailnet interface beside eno1
    var names: std.ArrayList([]const u8) = .empty;
    defer {
        for (names.items) |x| gpa.free(x);
        names.deinit(gpa);
    }
    for (app.dir.names) |n| try names.append(gpa, try gpa.dupe(u8, n));
    try names.append(gpa, try gpa.dupe(u8, "n.tailscale0.rx"));
    try names.append(gpa, try gpa.dupe(u8, "n.tailscale0.tx"));
    try app.dir.reset(names.items.len);
    for (names.items, 0..) |nm, i| {
        try app.dir.set(i, nm, 1);
        app.dir.vals[i] = @intCast(10 + (i * 37) % 90);
    }
    var ib: [4096]u8 = undefined;
    const cur = app.info.buf[0..app.info.len];
    app.info.set(try std.fmt.bufPrint(&ib, "{s}if.tailscale0=tailscale\n", .{cur}));
    for ([_]tui.Style_{ .btop, .classic }) |sty| {
        app.style = sty;
        try app.scr.resize(200, 55);
        for ([_]u8{ 0, 1, 2 }) |lvl| {
            tui.privacy = lvl;
            app.scr.clear();
            app.draw();
            try testing.expectEqual(lvl < 2, screenHas(&app.scr, "tailscale"));
            try testing.expectEqual(lvl >= 2, screenHas(&app.scr, "vpn ▼"));
        }
    }
}

test "privacy modes hide names, then hardware" {
    const gpa = testing.allocator;
    var cfg = @import("config.zig").Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    defer cfg.deinit();
    const app = try fakeApp(gpa, &cfg, false);
    defer freeApp(app);
    defer tui.privacy = 0;
    fakePanels(app);
    for ([_]tui.Style_{ .btop, .classic }) |sty| {
        app.style = sty;
        for ([_][2]usize{ .{ 200, 55 }, .{ 120, 40 }, .{ 60, 40 }, .{ 160, 12 } }) |sz| {
            try app.scr.resize(sz[0], sz[1]);
            for ([_]u8{ 0, 1, 2 }) |lvl| {
                tui.privacy = lvl;
                app.scr.clear();
                app.draw();
                // the names are there to hide in the first place
                if (lvl == 0 and sty == .btop and sz[0] == 200) {
                    try testing.expect(screenHas(&app.scr, "gpu-box"));
                    try testing.expect(screenHas(&app.scr, "Ryzen"));
                }
                if (lvl == 0 and sty == .btop and sz[0] == 200) {
                    try testing.expect(screenHas(&app.scr, "secretus"));
                    try testing.expect(screenHas(&app.scr, "--token"));
                }
                if (lvl >= 1) {
                    try testing.expect(!screenHas(&app.scr, "gpu-box"));
                    try testing.expect(!screenHas(&app.scr, "192.168"));
                    // process owners and command lines
                    try testing.expect(!screenHas(&app.scr, "secretus"));
                    try testing.expect(!screenHas(&app.scr, "--token"));
                }
                if (lvl >= 2) try testing.expect(!screenHas(&app.scr, "sshd")); // program names
                if (lvl >= 2) {
                    try testing.expect(!screenHas(&app.scr, "Ryzen"));
                    try testing.expect(!screenHas(&app.scr, "RTX"));
                    try testing.expect(!screenHas(&app.scr, "models"));
                    try testing.expect(!screenHas(&app.scr, "nvme"));
                }
            }
        }
    }
}

