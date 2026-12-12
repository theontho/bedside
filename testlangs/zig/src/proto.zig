//! Daemon wire protocol (read-only). See docs/PROTOCOL.md for the spec.
//!
//! Frame: u32 LE length N, then N bytes: u8 type, payload. All integers LE.
//! Strings: u16 LE length + bytes.
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const store = @import("store.zig");
const c = sys.c;
const Allocator = std.mem.Allocator;

pub const max_frame: u32 = 16 << 20;
pub const version: u32 = 1;
pub const port_default: u16 = 7788;
pub const NONE: i32 = std.math.minInt(i32);

pub const Req = enum(u8) {
    info = 'i',
    subscribe = 's',
    query = 'q',
    jobs = 'j',
    job_series = 'k',
    procs = 'p',
    sensors = 'n',
    _,
};

pub const Resp = enum(u8) {
    info = 'I',
    directory = 'D',
    live = 'L',
    result = 'R',
    jobs = 'J',
    procs = 'P',
    sensors = 'N',
    err = 'E',
    _,
};

/// Start a frame of `ty` in `b`; returns the offset to pass to `end`.
pub fn begin(b: *codec.Buf, ty: u8) !usize {
    const at = b.len();
    try b.int(u32, 0);
    try b.byte(ty);
    return at;
}

pub fn end(b: *codec.Buf, at: usize) void {
    const n: u32 = @intCast(b.len() - at - 4);
    std.mem.writeInt(u32, b.items()[at..][0..4], n, .little);
}

pub fn str16(b: *codec.Buf, s: []const u8) !void {
    const n: u16 = @intCast(@min(s.len, 65535));
    try b.int(u16, n);
    try b.bytes(s[0..n]);
}

pub fn readStr16(r: *codec.Reader) ![]const u8 {
    const n = try r.int(u16);
    return r.take(n);
}

/// Encode a query result ('R').
pub fn encodeResult(b: *codec.Buf, res: *const store.Result) !void {
    const at = try begin(b, @intFromEnum(Resp.result));
    try b.int(i64, res.start);
    try b.int(u32, res.step);
    try b.int(u32, @intCast(res.nb));
    try str16(b, res.tier);
    try b.int(u16, @intCast(res.series.len));
    for (res.series) |s| {
        try str16(b, s.name);
        try b.int(u32, if (s.scale == 0) 1 else s.scale);
        for (s.aggs) |a| {
            if (a.n == 0) {
                try b.int(i32, 0);
                try b.int(i32, NONE);
                try b.int(i32, NONE);
                try b.int(i32, NONE);
            } else {
                try b.int(i32, @intCast(@min(a.n, std.math.maxInt(i32))));
                try b.int(i32, clamp32(a.min));
                try b.int(i32, clamp32(sys.satI64(@round(a.avg().?))));
                try b.int(i32, clamp32(a.max));
            }
        }
    }
    end(b, at);
}

pub fn clamp32(v: i64) i32 {
    return @intCast(std.math.clamp(v, std.math.minInt(i32) + 1, std.math.maxInt(i32)));
}

/// Decoded 'R' frame. Values are scaled integers; NONE where n == 0.
pub const Bucket = struct { n: i32, min: i32, avg: i32, max: i32 };
pub const RSeries = struct { name: []const u8, scale: u32, b: []Bucket };
pub const RFrame = struct {
    start: i64,
    step: u32,
    nb: u32,
    tier: []const u8,
    series: []RSeries,

    pub fn find(f: *const RFrame, name: []const u8) ?*const RSeries {
        for (f.series) |*s| if (std.mem.eql(u8, s.name, name)) return s;
        return null;
    }
};

/// Decode an 'R' payload (after the type byte). Slices point into `a` / payload.
pub fn decodeResult(a: Allocator, payload: []const u8) !RFrame {
    var r = codec.Reader.init(payload);
    var f: RFrame = .{ .start = try r.int(i64), .step = try r.int(u32), .nb = try r.int(u32), .tier = "", .series = &.{} };
    f.tier = try readStr16(&r);
    const ns = try r.int(u16);
    f.series = try a.alloc(RSeries, ns);
    for (f.series) |*s| {
        s.name = try readStr16(&r);
        s.scale = try r.int(u32);
        if (@as(u64, f.nb) * 16 > r.rest()) return error.Corrupt;
        s.b = try a.alloc(Bucket, f.nb);
        for (s.b) |*bk| bk.* = .{ .n = try r.int(i32), .min = try r.int(i32), .avg = try r.int(i32), .max = try r.int(i32) };
    }
    return f;
}

pub fn encodeQuery(b: *codec.Buf, start: i64, stop: i64, step: u32, names: []const []const u8) !void {
    const at = try begin(b, @intFromEnum(Req.query));
    try b.int(i64, start);
    try b.int(i64, stop);
    try b.int(u32, step);
    try b.int(u16, @intCast(names.len));
    for (names) |n| try str16(b, n);
    end(b, at);
}

/// Validate a client's query before any arithmetic on it. Every field comes
/// from the socket or the TCP port, so extreme times must not overflow, and
/// the answer must fit in one frame rather than allocate without bound.
/// The CLI applies the same rule when it reads the data files itself.
pub fn checkQuery(start: i64, stop: i64, step: u32, names: []const []const u8) !void {
    if (!sys.saneTime(start) or !sys.saneTime(stop) or stop <= start) return error.BadRange;
    const span: u64 = @intCast(stop - start);
    if (span / @max(step, 1) > 200_000) return error.BadRange;
    const nb = std.math.divCeil(u64, span, @max(step, 1)) catch unreachable;
    // 'R' frame: type, start, step, nb, tier, count, then per series its
    // name, scale and 16 bytes per bucket
    var size: u64 = 1 + 8 + 4 + 4 + 2 + 3 + 2;
    for (names) |nm| size += 2 + nm.len + 4 + nb * 16;
    if (size > max_frame) return error.TooLarge;
}

// ---------------------------------------------------------------- connections

/// Connect to "unix:/path", "/path", "\\.\pipe\..." or "host:port" (default port 7788).
pub fn connect(addr: []const u8) !sys.Sock {
    var path = addr;
    if (std.mem.startsWith(u8, addr, "unix:")) path = addr[5..];
    if (comptime sys.is_windows) {
        if (std.mem.startsWith(u8, addr, "unix:") or sys.win.isLocalAddr(path)) {
            return sys.win.connectPipe(path);
        }
        sys.win.wsaInit();
        var host = addr;
        var port: []const u8 = "7788";
        if (std.mem.lastIndexOfScalar(u8, addr, ':')) |colon| {
            host = addr[0..colon];
            port = addr[colon + 1 ..];
        }
        host = std.mem.trim(u8, host, "[]");
        var hb: [256]u8 = undefined;
        var pb: [16]u8 = undefined;
        const hz = try sys.z(&hb, host);
        const pz = try sys.z(&pb, port);
        var hints: sys.win.ADDRINFOA = .{ .ai_socktype = sys.win.SOCK_STREAM };
        var res: ?*sys.win.ADDRINFOA = null;
        if (sys.win.getaddrinfo(hz.ptr, pz.ptr, &hints, &res) != 0 or res == null) return error.Resolve;
        defer sys.win.freeaddrinfo(res.?);
        var it = res;
        while (it) |ai| : (it = ai.ai_next) {
            const fd = sys.win.socket(ai.ai_family, sys.win.SOCK_STREAM, 0);
            if (fd == sys.win.INVALID_SOCKET) continue;
            if (connectTimeoutWin(fd, ai.ai_addr.?, @intCast(ai.ai_addrlen), 3000)) return fd;
            sys.sockClose(fd);
        }
        return error.Connect;
    } else {
        if (path.len > 0 and (path[0] == '/' or path[0] == '.')) return connectUnix(path);
        var host = addr;
        var port: []const u8 = "7788";
        if (std.mem.lastIndexOfScalar(u8, addr, ':')) |colon| {
            host = addr[0..colon];
            port = addr[colon + 1 ..];
        }
        host = std.mem.trim(u8, host, "[]");
        var hb: [256]u8 = undefined;
        var pb: [16]u8 = undefined;
        const hz = try sys.z(&hb, host);
        const pz = try sys.z(&pb, port);
        var hints = std.mem.zeroes(c.addrinfo);
        hints.socktype = c.SOCK.STREAM;
        var res: ?*c.addrinfo = null;
        if (@intFromEnum(c.getaddrinfo(hz.ptr, pz.ptr, &hints, &res)) != 0) return error.Resolve;
        defer c.freeaddrinfo(res.?);
        var it = res;
        while (it) |ai| : (it = ai.next) {
            const fd = c.socket(@intCast(ai.family), c.SOCK.STREAM, 0);
            if (fd < 0) continue;
            if (connectTimeout(fd, ai.addr.?, ai.addrlen, 3000)) return fd;
            sys.close(fd);
        }
        return error.Connect;
    }
}

fn connectTimeoutWin(fd: sys.Sock, addr: *const sys.win.sockaddr, len: c_int, ms: c_int) bool {
    sys.sockSetNonblock(fd, true);
    defer sys.sockSetNonblock(fd, false);
    if (sys.win.connect(fd, addr, len) == 0) return true;
    const e = sys.win.WSAGetLastError();
    if (e != sys.win.WSAEWOULDBLOCK and e != sys.win.WSAEINPROGRESS) return false;
    var pfd = [1]sys.PollFd{sys.sockPollFd(fd, sys.POLL.OUT)};
    if (sys.poll(&pfd, ms) <= 0) return false;
    var err: c_int = 0;
    var elen: c_int = @sizeOf(c_int);
    _ = sys.win.getsockopt(fd, sys.win.SOL_SOCKET, sys.win.SO_ERROR, &err, &elen);
    return err == 0;
}

fn connectTimeout(fd: c.fd_t, addr: *const c.sockaddr, len: c.socklen_t, ms: c_int) bool {
    const fl = c.fcntl(fd, c.F.GETFL);
    _ = c.fcntl(fd, c.F.SETFL, fl | @as(c_int, @bitCast(c.O{ .NONBLOCK = true })));
    defer _ = c.fcntl(fd, c.F.SETFL, fl);
    if (c.connect(fd, addr, len) == 0) return true;
    if (sys.errnoValue() != .INPROGRESS) return false;
    var pfd = [1]c.pollfd{.{ .fd = fd, .events = c.POLL.OUT, .revents = 0 }};
    if (c.poll(&pfd, 1, ms) <= 0) return false;
    var err: c_int = 0;
    var elen: c.socklen_t = @sizeOf(c_int);
    _ = c.getsockopt(fd, c.SOL.SOCKET, c.SO.ERROR, @ptrCast(&err), &elen);
    return err == 0;
}

pub fn unixAddr(path: []const u8) !c.sockaddr.un {
    var sa = std.mem.zeroes(c.sockaddr.un);
    sa.family = c.AF.UNIX;
    if (path.len >= sa.path.len) return error.NameTooLong;
    @memcpy(sa.path[0..path.len], path);
    return sa;
}

fn connectUnix(path: []const u8) !c.fd_t {
    const sa = try unixAddr(path);
    const fd = c.socket(c.AF.UNIX, c.SOCK.STREAM, 0);
    if (fd < 0) return error.Connect;
    if (c.connect(fd, @ptrCast(&sa), @sizeOf(c.sockaddr.un)) != 0) {
        sys.close(fd);
        return error.Connect;
    }
    return fd;
}

/// Blocking frame reader for clients.
pub const Conn = struct {
    fd: sys.Sock,
    gpa: Allocator,
    in: std.ArrayList(u8) = .empty,
    start: usize = 0,
    /// A write failed (EPIPE: the daemon closed first): the connection is
    /// lost even if nothing has been read from it yet.
    broken: bool = false,

    pub fn deinit(cn: *Conn) void {
        sys.sockClose(cn.fd);
        cn.in.deinit(cn.gpa);
    }

    pub fn send(cn: *Conn, data: []const u8) !void {
        sys.sockWriteAll(cn.fd, data) catch |e| {
            cn.broken = true;
            return e;
        };
    }

    /// Return the next complete frame (type, payload) already buffered, if any.
    pub fn poll(cn: *Conn) !?struct { ty: u8, payload: []const u8 } {
        const avail = cn.in.items[cn.start..];
        if (avail.len < 4) return null;
        const n = std.mem.readInt(u32, avail[0..4], .little);
        if (n == 0 or n > max_frame) return error.Corrupt;
        if (avail.len < 4 + n) return null;
        cn.start += 4 + n;
        return .{ .ty = avail[4], .payload = avail[5 .. 4 + n] };
    }

    /// Read more bytes from the socket (call when poll() returned null).
    /// Invalidates payloads returned earlier. Returns false on EOF.
    pub fn fill(cn: *Conn, timeout_ms: c_int) !bool {
        if (cn.start > 0) {
            const rest = cn.in.items.len - cn.start;
            std.mem.copyForwards(u8, cn.in.items[0..rest], cn.in.items[cn.start..]);
            cn.in.items.len = rest;
            cn.start = 0;
        }
        var pfd = [1]sys.PollFd{sys.sockPollFd(cn.fd, sys.POLL.IN)};
        const pr = sys.poll(&pfd, timeout_ms);
        if (pr == 0) return error.Timeout;
        if (pr < 0) return error.Interrupted;
        try cn.in.ensureUnusedCapacity(cn.gpa, 65536);
        const k = sys.sockReadRaw(cn.fd, cn.in.items.ptr[cn.in.items.len..cn.in.capacity]);
        if (k <= 0) return false;
        cn.in.items.len += @intCast(k);
        return true;
    }

    /// Wait for a frame of type `want` (skipping live frames), copying its payload.
    pub fn await(cn: *Conn, a: Allocator, want: Resp, timeout_ms: c_int) ![]u8 {
        while (true) {
            while (try cn.poll()) |f| {
                if (f.ty == @intFromEnum(want)) return a.dupe(u8, f.payload);
                if (f.ty == @intFromEnum(Resp.err)) {
                    sys.eprint("vitals: server error: {s}\n", .{f.payload});
                    return error.ServerError;
                }
            }
            if (!try cn.fill(timeout_ms)) return error.Closed;
        }
    }
};

test "result frame round trip" {
    const gpa = std.testing.allocator;
    var res = try store.newResult(gpa, &.{ "cpu", "mem.used" }, 1000, 1060, 10, "raw");
    defer res.deinit();
    res.series[0].scale = 10;
    res.series[0].aggs[0].addRaw(55);
    res.series[0].aggs[0].addRaw(65);
    var b = codec.Buf.init(gpa);
    defer b.deinit();
    try encodeResult(&b, &res);
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const n = std.mem.readInt(u32, b.items()[0..4], .little);
    try std.testing.expectEqual(@as(usize, n + 4), b.len());
    try std.testing.expectEqual(@as(u8, 'R'), b.items()[4]);
    const f = try decodeResult(arena.allocator(), b.items()[5..]);
    try std.testing.expectEqual(@as(u32, 6), f.nb);
    try std.testing.expectEqualStrings("raw", f.tier);
    const cpu = f.find("cpu").?;
    try std.testing.expectEqual(@as(u32, 10), cpu.scale);
    try std.testing.expectEqual(@as(i32, 2), cpu.b[0].n);
    try std.testing.expectEqual(@as(i32, 60), cpu.b[0].avg);
    try std.testing.expectEqual(NONE, cpu.b[1].avg);
}

test "result encoding saturates extreme averages from disk" {
    // regression: a rollup mean near maxInt(i64) panicked @intFromFloat
    const gpa = std.testing.allocator;
    var res = try store.newResult(gpa, &.{"x"}, 0, 60, 60, "1m");
    defer res.deinit();
    const big = std.math.maxInt(i64);
    res.series[0].aggs[0].addRollup(big, big, big, big);
    res.series[0].aggs[0].addRollup(big, big, big, big);
    var b = codec.Buf.init(gpa);
    defer b.deinit();
    try encodeResult(&b, &res);
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const f = try decodeResult(arena.allocator(), b.items()[5..]);
    try std.testing.expectEqual(@as(i32, std.math.maxInt(i32)), f.series[0].b[0].avg);
    try std.testing.expectEqual(@as(i32, std.math.maxInt(i32)), f.series[0].b[0].n);
}

test "send to a daemon that closed first fails with EPIPE and marks the connection lost" {
    // regression: the TUI died of SIGPIPE when the daemon closed first
    sys.ignoreSigpipe();
    const fds = try sys.sockPair();
    sys.sockClose(fds[1]);
    var cn = Conn{ .fd = fds[0], .gpa = std.testing.allocator };
    defer cn.deinit();
    // On Windows TCP loopback, the first small send after peer close can be
    // buffered before RST arrives; loop briefly until send fails.
    var failed = false;
    for (0..32) |_| {
        if (cn.send("\x01\x00\x00\x00i")) |_| {
            sys.sleepMs(5);
        } else |_| {
            failed = true;
            break;
        }
    }
    try std.testing.expect(failed);
    try std.testing.expect(cn.broken);
}
