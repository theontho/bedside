//! Colours and options for the btop-style view, read from the user's btop
//! setup so the view matches their btop: `btop.conf` names a theme
//! (`color_theme`), and theme files hold `theme[key]="#rrggbb"` lines.
//! "Default" is btop's built-in palette (its values, recorded as data).
//! Only btop.conf options that change what this view draws are read.
const std = @import("std");
const sys = @import("sys.zig");
const term = @import("term.zig");
const graph = @import("graph.zig");
const Ink = term.Ink;
const Grad = graph.Grad;

pub const Theme = struct {
    main_bg: Ink,
    main_fg: Ink,
    title: Ink,
    hi_fg: Ink,
    inactive_fg: Ink,
    graph_text: Ink,
    meter_bg: Ink,
    div_line: Ink,
    cpu_box: Ink,
    mem_box: Ink,
    net_box: Ink,
    proc_box: Ink,
    temp: Grad,
    cpu: Grad,
    free: Grad,
    cached: Grad,
    available: Grad,
    used: Grad,
    download: Grad,
    upload: Grad,
    process: Grad,
};

fn hex(comptime s: []const u8) Ink {
    @setEvalBranchQuota(100_000);
    const v = std.fmt.parseInt(u24, s, 16) catch unreachable;
    return Ink.rgb(@intCast(v >> 16), @intCast((v >> 8) & 0xff), @intCast(v & 0xff));
}
fn g3(comptime a: []const u8, comptime b: []const u8, comptime c: []const u8) Grad {
    return .{ .s = hex(a), .m = hex(b), .e = hex(c) };
}

/// btop's built-in "Default" theme.
pub const default_theme: Theme = blk: {
    @setEvalBranchQuota(100_000);
    break :blk .{
    .main_bg = hex("000000"),
    .main_fg = hex("cccccc"),
    .title = hex("eeeeee"),
    .hi_fg = hex("b54040"),
    .inactive_fg = hex("404040"),
    .graph_text = hex("606060"),
    .meter_bg = hex("404040"),
    .div_line = hex("303030"),
    .cpu_box = hex("556d59"),
    .mem_box = hex("6c6c4b"),
    .net_box = hex("5c588d"),
    .proc_box = hex("805252"),
    .temp = g3("4897d4", "5474e8", "ff40b6"),
    .cpu = g3("77ca9b", "cbc06c", "dc4c4c"),
    .free = g3("384f21", "b5e685", "dcff85"),
    .cached = g3("163350", "74e6fc", "26c5ff"),
    .available = g3("4e3f0e", "ffd77a", "ffb814"),
    .used = g3("592b26", "d9626d", "ff4769"),
    .download = g3("291f75", "4f43a3", "b0a9de"),
    .upload = g3("620665", "7d4180", "dcafde"),
    .process = g3("80d0a3", "dcd179", "d45454"),
    };
};

/// btop.conf options this view follows.
pub const Opts = struct {
    background: bool = true, // theme_background: paint main_bg
    rounded: bool = true, // rounded_corners
    single_graph: bool = false, // cpu_single_graph: no lower half
    invert_lower: bool = true, // cpu_invert_lower
    coretemp: bool = true, // show_coretemp
    cpu_freq: bool = true, // show_cpu_freq
    battery: bool = true, // show_battery
    battery_watts: bool = true, // show_battery_watts
    net_sync: bool = true, // net_sync (the initial state of the s toggle)
    swap_disk: bool = true, // swap_disk
    io_stat: bool = true, // show_io_stat
    uptime: bool = true, // show_uptime
    update_ms: u32 = 2000,
};

pub var cur: Theme = default_theme;
pub var opts: Opts = .{};
/// Where the theme came from ("Default", a theme file path), for --help/debug.
pub var source_buf: [512]u8 = undefined;
pub var source: []const u8 = "Default";

/// "#rrggbb", "#gg" (grey) or "r g b" (decimal). Null for anything else,
/// including "" (unset in the theme).
pub fn parseColor(v: []const u8) ?Ink {
    const t = std.mem.trim(u8, v, " \t");
    if (t.len == 7 and t[0] == '#') {
        const x = std.fmt.parseInt(u24, t[1..], 16) catch return null;
        return Ink.rgb(@intCast(x >> 16), @intCast((x >> 8) & 0xff), @intCast(x & 0xff));
    }
    if (t.len == 3 and t[0] == '#') {
        const x = std.fmt.parseInt(u8, t[1..], 16) catch return null;
        return Ink.rgb(x, x, x);
    }
    var it = std.mem.tokenizeAny(u8, t, " \t");
    var c: [3]u8 = undefined;
    for (&c) |*p| p.* = std.fmt.parseInt(u8, it.next() orelse return null, 10) catch return null;
    if (it.next() != null) return null;
    return Ink.rgb(c[0], c[1], c[2]);
}

/// Apply a theme file over `t`. Gradients follow btop: an unset mid makes a
/// two-stop gradient, an unset end a flat colour.
pub fn parseTheme(t: *Theme, text: []const u8) void {
    const grads = [_][]const u8{ "temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process" };
    var stops: [grads.len][3]?Ink = @splat(.{ null, null, null });
    var seen: [grads.len]bool = @splat(false);
    var lines = std.mem.splitScalar(u8, text, '\n');
    while (lines.next()) |raw| {
        const line = std.mem.trim(u8, raw, " \t\r");
        if (!std.mem.startsWith(u8, line, "theme[")) continue;
        const close = std.mem.indexOfScalar(u8, line, ']') orelse continue;
        const key = line[6..close];
        const eq = std.mem.indexOfScalarPos(u8, line, close, '=') orelse continue;
        const val = std.mem.trim(u8, line[eq + 1 ..], " \t\"'");
        const col = parseColor(val);
        inline for (.{ "main_bg", "main_fg", "title", "hi_fg", "inactive_fg", "graph_text", "meter_bg", "div_line", "cpu_box", "mem_box", "net_box", "proc_box" }) |f| {
            if (std.mem.eql(u8, key, f)) if (col) |c| {
                @field(t, f) = c;
            };
        }
        for (grads, 0..) |g, gi| {
            if (!std.mem.startsWith(u8, key, g) or key.len <= g.len or key[g.len] != '_') continue;
            const part = key[g.len + 1 ..];
            const k: usize = if (std.mem.eql(u8, part, "start")) 0 else if (std.mem.eql(u8, part, "mid")) 1 else if (std.mem.eql(u8, part, "end")) 2 else continue;
            stops[gi][k] = col;
            seen[gi] = true;
        }
    }
    inline for (.{ "temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process" }, 0..) |f, gi| {
        if (seen[gi]) if (stops[gi][0]) |s0| {
            const e = stops[gi][2] orelse s0;
            const m = stops[gi][1] orelse Ink.rgb(avg(s0.r8(), e.r8()), avg(s0.g8(), e.g8()), avg(s0.b8(), e.b8()));
            @field(t, f) = .{ .s = s0, .m = m, .e = e };
        };
    }
}

fn avg(a: u8, b: u8) u8 {
    return @intCast((@as(u16, a) + b + 1) / 2);
}

/// Read btop.conf: returns color_theme and fills the options.
pub fn parseConf(o: *Opts, text: []const u8) ?[]const u8 {
    var theme: ?[]const u8 = null;
    var lines = std.mem.splitScalar(u8, text, '\n');
    while (lines.next()) |raw| {
        const line = std.mem.trim(u8, raw, " \t\r");
        if (line.len == 0 or line[0] == '#') continue;
        const eq = std.mem.indexOfScalar(u8, line, '=') orelse continue;
        const key = std.mem.trim(u8, line[0..eq], " \t");
        const val = std.mem.trim(u8, line[eq + 1 ..], " \t\"");
        const yes = std.mem.eql(u8, val, "true") or std.mem.eql(u8, val, "True");
        const eql = std.mem.eql;
        if (eql(u8, key, "color_theme")) theme = val else if (eql(u8, key, "theme_background")) o.background = yes else if (eql(u8, key, "rounded_corners")) o.rounded = yes else if (eql(u8, key, "cpu_single_graph")) o.single_graph = yes else if (eql(u8, key, "cpu_invert_lower")) o.invert_lower = yes else if (eql(u8, key, "show_coretemp")) o.coretemp = yes else if (eql(u8, key, "show_cpu_freq")) o.cpu_freq = yes else if (eql(u8, key, "show_battery")) o.battery = yes else if (eql(u8, key, "show_battery_watts")) o.battery_watts = yes else if (eql(u8, key, "net_sync")) o.net_sync = yes else if (eql(u8, key, "swap_disk")) o.swap_disk = yes else if (eql(u8, key, "show_io_stat")) o.io_stat = yes else if (eql(u8, key, "show_uptime")) o.uptime = yes else if (eql(u8, key, "update_ms")) o.update_ms = std.fmt.parseInt(u32, val, 10) catch o.update_ms;
    }
    return theme;
}

fn readSmall(buf: []u8, path: []const u8) ?[]const u8 {
    var pb: [1024]u8 = undefined;
    const pz = sys.z(&pb, path) catch return null;
    const fd = std.c.open(pz, .{ .ACCMODE = .RDONLY });
    if (fd < 0) return null;
    defer _ = std.c.close(fd);
    var n: usize = 0;
    while (n < buf.len) {
        const r = std.c.read(fd, buf[n..].ptr, buf.len - n);
        if (r <= 0) break;
        n += @intCast(r);
    }
    return buf[0..n];
}

fn configDir(buf: []u8) ?[]const u8 {
    if (std.c.getenv("XDG_CONFIG_HOME")) |x| {
        const s = std.mem.span(x);
        if (s.len > 0) return std.fmt.bufPrint(buf, "{s}/btop", .{s}) catch null;
    }
    const home = std.c.getenv("HOME") orelse return null;
    return std.fmt.bufPrint(buf, "{s}/.config/btop", .{std.mem.span(home)}) catch null;
}

/// Load options from btop.conf and the theme it names; `override` (vitals
/// config `btop_theme`) is a theme name or path that wins over btop.conf.
pub fn load(override: []const u8) void {
    cur = default_theme;
    opts = .{};
    source = "Default";
    var db: [512]u8 = undefined;
    const dir = configDir(&db) orelse "";
    var cb: [64 * 1024]u8 = undefined;
    var name: []const u8 = "Default";
    var nb: [512]u8 = undefined;
    if (dir.len > 0) {
        var pb: [600]u8 = undefined;
        const p = std.fmt.bufPrint(&pb, "{s}/btop.conf", .{dir}) catch "";
        if (readSmall(&cb, p)) |text| if (parseConf(&opts, text)) |n| {
            @memcpy(nb[0..@min(n.len, nb.len)], n[0..@min(n.len, nb.len)]);
            name = nb[0..@min(n.len, nb.len)];
        };
    }
    if (override.len > 0) name = override;
    if (name.len == 0 or std.ascii.eqlIgnoreCase(name, "Default") or std.ascii.eqlIgnoreCase(name, "TTY")) return;
    var tb: [64 * 1024]u8 = undefined;
    var path_b: [600]u8 = undefined;
    const text = blk: {
        if (std.mem.indexOfScalar(u8, name, '/') != null) {
            const t = readSmall(&tb, name) orelse return;
            source = std.fmt.bufPrint(&source_buf, "{s}", .{name}) catch "";
            break :blk t;
        }
        const dirs = [_][]const u8{ dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop" };
        for (dirs) |d| {
            if (d.len == 0) continue;
            const p = std.fmt.bufPrint(&path_b, "{s}/themes/{s}.theme", .{ d, name }) catch continue;
            if (readSmall(&tb, p)) |t| {
                source = std.fmt.bufPrint(&source_buf, "{s}", .{p}) catch "";
                break :blk t;
            }
        }
        return;
    };
    parseTheme(&cur, text);
}

const testing = std.testing;

test "theme colours: hex, grey, decimal" {
    try testing.expectEqual(Ink.rgb(0x2d, 0x35, 0x3b), parseColor("#2d353b").?);
    try testing.expectEqual(Ink.rgb(0x60, 0x60, 0x60), parseColor("#60").?);
    try testing.expectEqual(Ink.rgb(10, 20, 30), parseColor("10 20 30").?);
    try testing.expect(parseColor("") == null);
}

test "theme file overrides the default; unset mid/end follow btop" {
    var t = default_theme;
    parseTheme(&t,
        \\# comment
        \\theme[main_bg]="#2d353b"
        \\theme[cpu_box]="#d699b6"
        \\theme[cpu_start]="#83c092"
        \\theme[cpu_mid]="#7fbbb3"
        \\theme[cpu_end]="#d699b6"
        \\theme[temp_start]="#000000"
        \\theme[temp_mid]=""
        \\theme[temp_end]="#ffffff"
        \\theme[used_start]="#a7c080"
        \\theme[used_mid]=""
        \\theme[used_end]=""
    );
    try testing.expectEqual(Ink.rgb(0x2d, 0x35, 0x3b), t.main_bg);
    try testing.expectEqual(Ink.rgb(0xd6, 0x99, 0xb6), t.cpu_box);
    try testing.expectEqual(Ink.rgb(0x7f, 0xbb, 0xb3), t.cpu.m);
    try testing.expectEqual(Ink.rgb(0x80, 0x80, 0x80), t.temp.m); // two-stop
    try testing.expectEqual(t.used.s, t.used.e); // flat
    try testing.expectEqual(default_theme.net_box, t.net_box); // untouched
}

test "btop.conf options" {
    var o = Opts{};
    const name = parseConf(&o,
        \\color_theme = "current"
        \\theme_background = false
        \\rounded_corners = true
        \\cpu_single_graph = false
        \\show_coretemp = false
        \\net_sync = true
        \\update_ms = 1500
    );
    try testing.expectEqualStrings("current", name.?);
    try testing.expect(!o.background and o.rounded and !o.coretemp and o.net_sync);
    try testing.expectEqual(@as(u32, 1500), o.update_ms);
}
