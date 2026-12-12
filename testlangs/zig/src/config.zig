//! ~/.config/vitals-zig/config.toml: a small TOML subset (see README "Configuration").
//! Supports `[section]`, `key = value` with numbers, "strings", true/false and
//! ["string", ...] arrays, and # comments. Keys flatten to "section.key".
const std = @import("std");
const sys = @import("sys.zig");
const store = @import("store.zig");
const Allocator = std.mem.Allocator;

pub const Host = struct { name: []const u8, addr: []const u8 };

pub const Plug = struct {
    kind: []const u8 = "",
    url: []const u8 = "",
    channel: u32 = 0,
    interval: u32 = 10,
};

pub const Config = struct {
    arena: std.heap.ArenaAllocator,
    data_dir: []const u8 = "",
    socket: []const u8 = "",
    interval: u32 = if (sys.is_macos) 2 else 1,
    fsync_seconds: u32 = 5,
    price_per_kwh: ?f64 = null,
    currency: []const u8 = "$",
    baseline_watts: f64 = 30,
    psu_efficiency: f64 = 0.9,
    tiers: store.Tiers = .{},
    jobs_retention: i64 = 180 * 86400,
    listen: []const []const u8 = &.{},
    hosts: []const Host = &.{},
    plug: Plug = .{},
    agent_coord_dir: []const u8 = "",
    cgroup_root: []const u8 = "",
    jobs: bool = true,
    /// TUI: mouse reporting (clicks, wheel, swipes). Off keeps the
    /// terminal's own text selection without holding Shift.
    mouse: bool = true,
    /// TUI look: "classic" or "btop".
    style: []const u8 = "btop",
    /// btop view memory box: "merged" (stacked bar + stacked graph) or "split"
    mem_graphs: []const u8 = "merged",
    /// btop view theme: a btop theme name or path ("" = what btop.conf says)
    btop_theme: []const u8 = "",
    /// TUI: how long a host switched away from keeps its state ([cache] ttl)
    cache_ttl: i64 = 900,
    /// [api] proc_args: who gets process command lines: "local" (the Unix
    /// socket only; TCP clients get names), "all" or "none"
    proc_args: []const u8 = "local",

    pub fn deinit(c: *Config) void {
        c.arena.deinit();
    }
};

pub fn homePath(a: Allocator, rel: []const u8) ![]const u8 {
    if (comptime sys.is_windows) {
        const home = sys.getenv("USERPROFILE") orelse sys.getenv("HOME") orelse sys.getenv("TEMP") orelse ".";
        return std.fmt.allocPrint(a, "{s}/{s}", .{ home, rel });
    } else {
        const home = sys.getenv("HOME") orelse "/tmp";
        return std.fmt.allocPrint(a, "{s}/{s}", .{ home, rel });
    }
}

fn expand(a: Allocator, p: []const u8) ![]const u8 {
    if (std.mem.startsWith(u8, p, "~/")) return homePath(a, p[2..]);
    return a.dupe(u8, p);
}

/// Load config from `path` (or the default location); missing file = defaults.
pub fn load(gpa: Allocator, path: ?[]const u8) !Config {
    var cfg = Config{ .arena = std.heap.ArenaAllocator.init(gpa) };
    errdefer cfg.arena.deinit();
    const a = cfg.arena.allocator();
    const p = if (path) |pp| try a.dupe(u8, pp) else blk: {
        if (comptime sys.is_windows) {
            if (sys.getenv("APPDATA")) |x| break :blk try std.fmt.allocPrint(a, "{s}/vitals-zig/config.toml", .{x});
            break :blk try homePath(a, ".config/vitals-zig/config.toml");
        } else {
            if (sys.getenv("XDG_CONFIG_HOME")) |x| break :blk try std.fmt.allocPrint(a, "{s}/vitals-zig/config.toml", .{x});
            break :blk try homePath(a, ".config/vitals-zig/config.toml");
        }
    };
    var pb: [1024]u8 = undefined;
    const text: []const u8 = sys.readFileAlloc(a, try sys.z(&pb, p), 1 << 20) catch |e| switch (e) {
        error.NotFound => if (path != null) return e else "",
        else => return e,
    };
    try apply(&cfg, text);
    if (cfg.data_dir.len == 0) {
        if (comptime sys.is_windows) {
            cfg.data_dir = if (sys.getenv("LOCALAPPDATA")) |x|
                try std.fmt.allocPrint(a, "{s}/vitals-zig", .{x})
            else
                try homePath(a, ".local/state/vitals-zig");
        } else {
            cfg.data_dir = if (sys.getenv("XDG_STATE_HOME")) |x|
                try std.fmt.allocPrint(a, "{s}/vitals-zig", .{x})
            else
                try homePath(a, ".local/state/vitals-zig");
        }
    }
    if (cfg.socket.len == 0) cfg.socket = try defaultSocket(a, cfg.data_dir);
    if (cfg.agent_coord_dir.len == 0) cfg.agent_coord_dir = try homePath(a, ".local/state/agent-coord");
    if (cfg.cgroup_root.len == 0 and sys.is_linux) {
        cfg.cgroup_root = try std.fmt.allocPrint(a, "/sys/fs/cgroup/user.slice/user-{d}.slice/user@{d}.service", .{ sys.c.getuid(), sys.c.getuid() });
    }
    cfg.tiers.raw.interval = cfg.interval;
    return cfg;
}

pub fn defaultSocket(a: Allocator, data_dir: []const u8) ![]const u8 {
    if (comptime sys.is_windows) {
        var sbuf: [128]u8 = undefined;
        const who = sys.win.mySid(&sbuf) orelse sys.getenv("USERNAME") orelse "user";
        return std.fmt.allocPrint(a, "\\\\.\\pipe\\vitals-zig-{s}", .{who});
    } else {
        if (sys.getenv("XDG_RUNTIME_DIR")) |x| return std.fmt.allocPrint(a, "{s}/vitals-zig.sock", .{x});
        return std.fmt.allocPrint(a, "{s}/sock", .{data_dir});
    }
}

fn unquote(v: []const u8) []const u8 {
    if (v.len >= 2 and (v[0] == '"' or v[0] == '\'') and v[v.len - 1] == v[0]) return v[1 .. v.len - 1];
    return v;
}

fn stripComment(line: []const u8) []const u8 {
    var in_str: u8 = 0;
    for (line, 0..) |ch, i| {
        if (in_str != 0) {
            if (ch == in_str) in_str = 0;
        } else if (ch == '"' or ch == '\'') {
            in_str = ch;
        } else if (ch == '#') return line[0..i];
    }
    return line;
}

fn parseArray(a: Allocator, v: []const u8) ![]const []const u8 {
    var list: std.ArrayList([]const u8) = .empty;
    const inner = std.mem.trim(u8, v, " []");
    var it = std.mem.tokenizeScalar(u8, inner, ',');
    while (it.next()) |item| {
        const t = unquote(std.mem.trim(u8, item, " "));
        if (t.len > 0) try list.append(a, try a.dupe(u8, t));
    }
    return list.toOwnedSlice(a);
}

fn duration(v: []const u8) !i64 {
    // a bare number in the retention section means days
    const d = if (std.fmt.parseInt(i64, v, 10)) |n|
        std.math.mul(i64, n, 86400) catch return error.BadConfig
    else |_|
        sys.parseDuration(v) orelse return error.BadConfig;
    // `now - retention` must not overflow
    return std.math.clamp(d, 0, sys.sane_time);
}

/// A config number as u32 in [lo, hi]: NaN is lo, and huge values saturate
/// instead of panicking the float-to-int cast.
fn toU32(v: f64, lo: u32, hi: u32) u32 {
    if (!(v >= @as(f64, @floatFromInt(lo)))) return lo;
    if (v >= @as(f64, @floatFromInt(hi))) return hi;
    return @intFromFloat(v);
}

pub fn apply(cfg: *Config, text: []const u8) !void {
    const a = cfg.arena.allocator();
    var section: []const u8 = "";
    var hosts: std.ArrayList(Host) = .empty;
    var it = std.mem.splitScalar(u8, text, '\n');
    var lineno: usize = 0;
    while (it.next()) |raw| {
        lineno += 1;
        const line = std.mem.trim(u8, stripComment(raw), " \t\r");
        if (line.len == 0) continue;
        if (line[0] == '[') {
            section = std.mem.trim(u8, line, " []");
            continue;
        }
        const eq = std.mem.indexOfScalar(u8, line, '=') orelse {
            sys.eprint("vitals: config line {d}: expected key = value\n", .{lineno});
            return error.BadConfig;
        };
        const key = unquote(std.mem.trim(u8, line[0..eq], " \t"));
        const val_raw = std.mem.trim(u8, line[eq + 1 ..], " \t");
        const val = unquote(val_raw);
        const eql = std.mem.eql;
        const num = struct {
            fn f(v: []const u8) !f64 {
                return std.fmt.parseFloat(f64, v) catch error.BadConfig;
            }
        }.f;
        if (section.len == 0 or eql(u8, section, "power")) {
            if (eql(u8, key, "data_dir") or eql(u8, key, "dir")) cfg.data_dir = try expand(a, val) else if (eql(u8, key, "interval")) cfg.interval = toU32(try num(val), 1, 3600) else if (eql(u8, key, "fsync_seconds")) cfg.fsync_seconds = toU32(try num(val), 1, std.math.maxInt(u32)) else if (eql(u8, key, "price_per_kwh")) cfg.price_per_kwh = try num(val) else if (eql(u8, key, "currency")) cfg.currency = try a.dupe(u8, val) else if (eql(u8, key, "baseline_watts")) cfg.baseline_watts = try num(val) else if (eql(u8, key, "psu_efficiency")) cfg.psu_efficiency = try num(val) else if (eql(u8, key, "agent_coord_dir")) cfg.agent_coord_dir = try expand(a, val) else if (eql(u8, key, "cgroup_root")) cfg.cgroup_root = try a.dupe(u8, val) else if (eql(u8, key, "jobs")) cfg.jobs = !eql(u8, val, "false") else if (eql(u8, key, "style")) cfg.style = try a.dupe(u8, val) else if (eql(u8, key, "mouse")) cfg.mouse = !eql(u8, val, "false") else if (eql(u8, key, "mem_graphs")) cfg.mem_graphs = try a.dupe(u8, val) else if (eql(u8, key, "btop_theme")) cfg.btop_theme = try expand(a, val);
        } else if (eql(u8, section, "retention")) {
            const d = try duration(val);
            if (eql(u8, key, "raw")) cfg.tiers.raw.retention = d else if (eql(u8, key, "1m")) cfg.tiers.m1.retention = d else if (eql(u8, key, "15m")) cfg.tiers.m15.retention = d else if (eql(u8, key, "jobs")) cfg.jobs_retention = d;
        } else if (eql(u8, section, "cache")) {
            if (eql(u8, key, "ttl")) cfg.cache_ttl = sys.parseDuration(val) orelse return error.BadConfig;
        } else if (eql(u8, section, "api")) {
            if (eql(u8, key, "socket")) cfg.socket = try expand(a, val) else if (eql(u8, key, "listen")) cfg.listen = try parseArray(a, val_raw) else if (eql(u8, key, "proc_args")) cfg.proc_args = try a.dupe(u8, val);
        } else if (eql(u8, section, "hosts")) {
            try hosts.append(a, .{ .name = try a.dupe(u8, key), .addr = try a.dupe(u8, val) });
        } else if (eql(u8, section, "plug") or eql(u8, section, "power.plug")) {
            if (eql(u8, key, "type")) cfg.plug.kind = try a.dupe(u8, val) else if (eql(u8, key, "url")) cfg.plug.url = try a.dupe(u8, val) else if (eql(u8, key, "channel")) cfg.plug.channel = toU32(try num(val), 0, std.math.maxInt(u32)) else if (eql(u8, key, "interval")) cfg.plug.interval = toU32(try num(val), 1, std.math.maxInt(u32));
        }
    }
    if (hosts.items.len > 0) cfg.hosts = try hosts.toOwnedSlice(a);
}

test "config parse" {
    var cfg = Config{ .arena = std.heap.ArenaAllocator.init(std.testing.allocator) };
    defer cfg.deinit();
    try apply(&cfg,
        \\# vitals config
        \\price_per_kwh = 0.55   # USD
        \\baseline_watts = 25
        \\style = "btop"
        \\mem_graphs = "split"
        \\[retention]
        \\raw = "14d"
        \\1m = 365
        \\[cache]
        \\ttl = "10m"
        \\[api]
        \\listen = ["100.64.0.1:7777", "127.0.0.1:7778"]
        \\[hosts]
        \\gpu-box = "100.64.0.1:7777"
        \\nas = "nas.example:7777"
        \\[plug]
        \\type = "shelly"
        \\url = "http://192.0.2.10"
    );
    try std.testing.expectEqual(@as(?f64, 0.55), cfg.price_per_kwh);
    try std.testing.expectEqual(@as(f64, 25), cfg.baseline_watts);
    try std.testing.expectEqualStrings("btop", cfg.style);
    try std.testing.expectEqualStrings("split", cfg.mem_graphs);
    try std.testing.expectEqual(@as(i64, 600), cfg.cache_ttl);
    try std.testing.expectEqual(@as(i64, 14 * 86400), cfg.tiers.raw.retention);
    try std.testing.expectEqual(@as(i64, 365 * 86400), cfg.tiers.m1.retention);
    try std.testing.expectEqual(@as(usize, 2), cfg.listen.len);
    try std.testing.expectEqualStrings("127.0.0.1:7778", cfg.listen[1]);
    try std.testing.expectEqual(@as(usize, 2), cfg.hosts.len);
    try std.testing.expectEqualStrings("nas", cfg.hosts[1].name);
    try std.testing.expectEqualStrings("shelly", cfg.plug.kind);
}

test "config numbers out of range saturate" {
    // regression: a huge or NaN interval / fsync_seconds panicked @intFromFloat
    var cfg = Config{ .arena = std.heap.ArenaAllocator.init(std.testing.allocator) };
    defer cfg.deinit();
    try apply(&cfg,
        \\interval = 1e30
        \\fsync_seconds = nan
        \\[retention]
        \\raw = 999999999y
        \\1m = -106751991167300
        \\[plug]
        \\channel = -3
        \\interval = inf
    );
    try std.testing.expectEqual(@as(u32, 3600), cfg.interval);
    try std.testing.expectEqual(@as(u32, 1), cfg.fsync_seconds);
    try std.testing.expectEqual(@as(u32, 0), cfg.plug.channel);
    try std.testing.expectEqual(@as(u32, std.math.maxInt(u32)), cfg.plug.interval);
    try std.testing.expectEqual(@as(i64, 0), cfg.tiers.m1.retention);
    try std.testing.expectError(error.BadConfig, apply(&cfg, "[retention]\nraw = 999999999999999999"));
    try apply(&cfg, "interval = 2.5\nfsync_seconds = 1e10");
    try std.testing.expectEqual(@as(u32, 2), cfg.interval);
    try std.testing.expectEqual(@as(u32, std.math.maxInt(u32)), cfg.fsync_seconds);
}
