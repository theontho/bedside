//! Optional smart plug: whole-machine power at the wall, recorded as `p.wall`.
//!
//! A background thread polls the plug's local HTTP API (plain HTTP on the LAN
//! or tailnet; no auth) every `interval` seconds and publishes the last
//! reading atomically; readings older than 3 intervals are dropped.
//!
//! [plug]
//! type = "shelly"     # shelly (Gen2+/Plus RPC, falls back to Gen1) | tasmota
//! url = "http://192.0.2.10"
//! channel = 0
//! interval = 2
//!
//! Endpoints: Shelly Gen2+ `GET /rpc/Switch.GetStatus?id=N` ("apower"),
//! Shelly Gen1 `GET /meter/N` ("power"), Tasmota `GET /cm?cmnd=Status%208`
//! ("Power" in StatusSNS.ENERGY).
const std = @import("std");
const sys = @import("sys.zig");
const config = @import("config.zig");
const series = @import("series.zig");
const proto = @import("proto.zig");
const c = sys.c;

const State = struct {
    host: [256]u8 = undefined, // "host:port"
    host_len: usize = 0,
    hostname_len: usize = 0,
    kind: Kind = .shelly,
    channel: u32 = 0,
    interval_s: u32 = 2,
    watts_bits: std.atomic.Value(u64) = .init(0),
    stamp_ns: std.atomic.Value(u64) = .init(0),
    stop: std.atomic.Value(bool) = .init(false),
};

const Kind = enum { shelly, shelly1, tasmota };

pub const Plug = struct {
    gpa: std.mem.Allocator,
    st: *State,
    id: u32,
    thread: ?std.Thread = null,

    pub fn init(gpa: std.mem.Allocator, cfg: config.Plug, reg: *series.Registry) !Plug {
        const st = try gpa.create(State);
        errdefer gpa.destroy(st);
        st.* = .{};
        var url = cfg.url;
        if (std.mem.startsWith(u8, url, "http://")) url = url[7..];
        if (std.mem.startsWith(u8, url, "https://")) return error.HttpsUnsupported;
        if (std.mem.indexOfScalar(u8, url, '/')) |i| url = url[0..i];
        if (url.len == 0 or url.len > 200) return error.BadUrl;
        const has_port = std.mem.lastIndexOfScalar(u8, url, ':') != null and url[0] != '[';
        const hp = try std.fmt.bufPrint(&st.host, "{s}{s}", .{ url, if (has_port) "" else ":80" });
        st.host_len = hp.len;
        st.hostname_len = if (has_port) std.mem.lastIndexOfScalar(u8, url, ':').? else url.len;
        st.kind = if (std.mem.eql(u8, cfg.kind, "tasmota")) .tasmota else if (std.mem.eql(u8, cfg.kind, "shelly1")) .shelly1 else .shelly;
        st.channel = cfg.channel;
        st.interval_s = @max(cfg.interval, 1);
        return .{ .gpa = gpa, .st = st, .id = try reg.add("p.wall", 10) };
    }

    pub fn deinit(p: *Plug) void {
        p.st.stop.store(true, .release);
        if (p.thread) |t| t.join();
        p.gpa.destroy(p.st);
    }

    pub fn sample(p: *Plug, s: *series.Sample) void {
        if (p.thread == null) p.thread = std.Thread.spawn(.{ .stack_size = 64 * 1024 }, poll, .{p.st}) catch null;
        const stamp = p.st.stamp_ns.load(.acquire);
        if (stamp == 0 or sys.monoNs() - stamp > 3 * @as(u64, p.st.interval_s) * std.time.ns_per_s) return;
        s.setF(p.id, 10, @bitCast(p.st.watts_bits.load(.acquire)));
    }
};

fn poll(st: *State) void {
    var buf: [16 * 1024]u8 = undefined;
    var fails: u32 = 0;
    while (!st.stop.load(.acquire)) {
        const t0 = sys.monoNs();
        if (readOnce(st, &buf)) |w| {
            st.watts_bits.store(@bitCast(w), .release);
            st.stamp_ns.store(sys.monoNs(), .release);
            fails = 0;
        } else {
            fails += 1;
            // Shelly Gen1 has no RPC endpoint: switch after a few failures
            if (st.kind == .shelly and fails >= 3) st.kind = .shelly1;
        }
        // sleep in small steps so shutdown is quick; back off when failing
        const period_ms: u64 = @as(u64, st.interval_s) * 1000 * @min(@as(u64, fails) + 1, 15);
        while (!st.stop.load(.acquire) and (sys.monoNs() - t0) / std.time.ns_per_ms < period_ms) sys.sleepMs(100);
    }
}

fn readOnce(st: *State, buf: []u8) ?f64 {
    var pb: [96]u8 = undefined;
    const path = switch (st.kind) {
        .shelly => std.fmt.bufPrint(&pb, "/rpc/Switch.GetStatus?id={d}", .{st.channel}),
        .shelly1 => std.fmt.bufPrint(&pb, "/meter/{d}", .{st.channel}),
        .tasmota => std.fmt.bufPrint(&pb, "/cm?cmnd=Status%208", .{}),
    } catch return null;
    const body = httpGet(st.host[0..st.host_len], st.host[0..st.hostname_len], path, buf) orelse return null;
    return parsePower(st.kind, body);
}

/// Minimal HTTP/1.0 GET with 3 s timeouts; returns the body.
fn httpGet(hostport: []const u8, hostname: []const u8, path: []const u8, buf: []u8) ?[]const u8 {
    const fd = proto.connect(hostport) catch return null;
    defer sys.sockClose(fd);
    if (comptime sys.is_windows) {
        var ms: u32 = 3000;
        _ = sys.win.setsockopt(fd, sys.win.SOL_SOCKET, sys.win.SO_RCVTIMEO, &ms, @sizeOf(u32));
        _ = sys.win.setsockopt(fd, sys.win.SOL_SOCKET, sys.win.SO_SNDTIMEO, &ms, @sizeOf(u32));
    } else {
        const tv = c.timeval{ .sec = 3, .usec = 0 };
        _ = c.setsockopt(fd, c.SOL.SOCKET, c.SO.RCVTIMEO, std.mem.asBytes(&tv), @sizeOf(c.timeval));
        _ = c.setsockopt(fd, c.SOL.SOCKET, c.SO.SNDTIMEO, std.mem.asBytes(&tv), @sizeOf(c.timeval));
    }
    var rb: [512]u8 = undefined;
    const req = std.fmt.bufPrint(&rb, "GET {s} HTTP/1.0\r\nHost: {s}\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n", .{ path, hostname }) catch return null;
    sys.sockWriteAll(fd, req) catch return null;
    var n: usize = 0;
    while (n < buf.len) {
        const k = sys.sockReadRaw(fd, buf[n..]);
        if (k <= 0) break;
        n += @intCast(k);
    }
    const resp = buf[0..n];
    if (!std.mem.startsWith(u8, resp, "HTTP/1.") or resp.len < 12 or resp[9] != '2') return null;
    const hdr_end = std.mem.indexOf(u8, resp, "\r\n\r\n") orelse return null;
    return resp[hdr_end + 4 ..];
}

/// Power in watts from the plug's JSON (number after the kind's key).
pub fn parsePower(kind: Kind, body: []const u8) ?f64 {
    const key: []const u8 = switch (kind) {
        .shelly => "\"apower\"",
        .shelly1 => "\"power\"",
        .tasmota => "\"Power\"",
    };
    const at = std.mem.indexOf(u8, body, key) orelse return null;
    var i = at + key.len;
    while (i < body.len and (body[i] == ' ' or body[i] == ':')) i += 1;
    var j = i;
    while (j < body.len and (std.ascii.isDigit(body[j]) or body[j] == '.' or body[j] == '-' or body[j] == 'e' or body[j] == 'E' or body[j] == '+')) j += 1;
    const v = std.fmt.parseFloat(f64, body[i..j]) catch return null;
    if (!std.math.isFinite(v) or v < 0 or v > 100_000) return null;
    return v;
}

test "parsePower" {
    try std.testing.expectEqual(@as(f64, 12.3), parsePower(.shelly, "{\"id\":0,\"source\":\"init\",\"output\":true,\"apower\":12.3,\"voltage\":230.1}").?);
    try std.testing.expectEqual(@as(f64, 101.5), parsePower(.shelly1, "{\"power\":101.5,\"overpower\":0.00,\"is_valid\":true}").?);
    try std.testing.expectEqual(@as(f64, 87), parsePower(.tasmota, "{\"StatusSNS\":{\"Time\":\"x\",\"ENERGY\":{\"Total\":1.2,\"Power\":87,\"Voltage\":231}}}").?);
    try std.testing.expect(parsePower(.shelly, "{\"power\":5}") == null);
}
