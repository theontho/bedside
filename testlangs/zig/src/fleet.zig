//! Fleet view: every host in the hosts table at once, one btop-style box
//! each. The view keeps its own connections (one per host, opened while it
//! is shown, separate from the main single-host connection) with the same
//! reconnect backoff as the main view, and a short in-memory history per
//! host from live frames.
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const term = @import("term.zig");
const proto = @import("proto.zig");
const series = @import("series.zig");
const config = @import("config.zig");
const graph = @import("graph.zig");
const btheme = @import("btheme.zig");
const tui = @import("tui.zig");
const procs = @import("procs.zig");
const c = sys.c;
const Allocator = std.mem.Allocator;
const Screen = term.Screen;
const Style = term.Style;
const Ink = term.Ink;
const Hist = tui.Hist;
const ulen = tui.ulen;

/// Hosts the fleet view connects to and shows (more are counted in the
/// footer); the view scrolls when they do not fit.
pub const max_hosts = 256;
const max_gpu_rows = 2;

pub const State = enum { idle, connecting, live, down };

const max_addrs = 8;
const SockAddrStorage = if (sys.is_windows) [128]u8 else c.sockaddr.storage;
const SockLen = if (sys.is_windows) c_int else c.socklen_t;

/// A name lookup on its own thread, so slow DNS never freezes the UI. The
/// fleet abandons a lookup it no longer wants; whichever side finishes last
/// frees it (state: running -> done or abandoned).
const Resolve = struct {
    state: std.atomic.Value(u8) = .init(running),
    host: [256]u8 = undefined,
    port: [16]u8 = undefined,
    n: usize = 0,
    addrs: [max_addrs]SockAddrStorage = undefined,
    lens: [max_addrs]SockLen = undefined,
    fams: [max_addrs]c_int = undefined,

    const running = 0;
    const done = 1;
    const abandoned = 2;

    fn start(hz: [:0]const u8, pz: [:0]const u8) ?*Resolve {
        const r = std.heap.c_allocator.create(Resolve) catch return null;
        r.* = .{};
        @memcpy(r.host[0 .. hz.len + 1], hz.ptr[0 .. hz.len + 1]);
        @memcpy(r.port[0 .. pz.len + 1], pz.ptr[0 .. pz.len + 1]);
        const th = std.Thread.spawn(.{}, run, .{r}) catch {
            // no thread: resolve here (blocking, as before)
            r.lookup();
            r.state.store(done, .release);
            return r;
        };
        th.detach();
        return r;
    }

    fn lookup(r: *Resolve) void {
        if (comptime sys.is_windows) {
            sys.win.wsaInit();
            var hints: sys.win.ADDRINFOA = .{ .ai_socktype = sys.win.SOCK_STREAM };
            var res: ?*sys.win.ADDRINFOA = null;
            if (sys.win.getaddrinfo(@ptrCast(&r.host), @ptrCast(&r.port), &hints, &res) != 0 or res == null) return;
            defer sys.win.freeaddrinfo(res.?);
            var it = res;
            while (it) |ai| : (it = ai.ai_next) {
                if (r.n == max_addrs) break;
                const sa = ai.ai_addr orelse continue;
                if (ai.ai_addrlen > @sizeOf(SockAddrStorage)) continue;
                r.addrs[r.n] = @splat(0);
                @memcpy(r.addrs[r.n][0..ai.ai_addrlen], @as([*]const u8, @ptrCast(sa))[0..ai.ai_addrlen]);
                r.lens[r.n] = @intCast(ai.ai_addrlen);
                r.fams[r.n] = ai.ai_family;
                r.n += 1;
            }
        } else {
            var hints = std.mem.zeroes(c.addrinfo);
            hints.socktype = c.SOCK.STREAM;
            var res: ?*c.addrinfo = null;
            if (@intFromEnum(c.getaddrinfo(@ptrCast(&r.host), @ptrCast(&r.port), &hints, &res)) != 0) return;
            defer c.freeaddrinfo(res.?);
            var it = res;
            while (it) |ai| : (it = ai.next) {
                if (r.n == max_addrs) break;
                const sa = ai.addr orelse continue;
                if (ai.addrlen > @sizeOf(c.sockaddr.storage)) continue;
                r.addrs[r.n] = std.mem.zeroes(c.sockaddr.storage);
                @memcpy(std.mem.asBytes(&r.addrs[r.n])[0..ai.addrlen], @as([*]const u8, @ptrCast(sa))[0..ai.addrlen]);
                r.lens[r.n] = ai.addrlen;
                r.fams[r.n] = @intCast(ai.family);
                r.n += 1;
            }
        }
    }

    fn run(r: *Resolve) void {
        r.lookup();
        // the fleet gave up on it meanwhile: free it here
        if (r.state.cmpxchgStrong(running, done, .acq_rel, .acquire) != null) std.heap.c_allocator.destroy(r);
    }

    /// The fleet no longer wants the answer.
    fn abandon(r: *Resolve) void {
        if (r.state.cmpxchgStrong(running, abandoned, .acq_rel, .acquire) != null) std.heap.c_allocator.destroy(r);
    }
};

pub const Host = struct {
    name: []const u8,
    addr: []const u8,
    /// App host index (the key that opens this host in the main view).
    idx: usize,
    pbuf: [24]u8 = undefined,
    conn: ?proto.Conn = null,
    /// name lookup in progress (TCP hosts)
    res: ?*Resolve = null,
    /// its addresses, tried in order until one connects
    addrs: [max_addrs]SockAddrStorage = undefined,
    lens: [max_addrs]SockLen = undefined,
    fams: [max_addrs]c_int = undefined,
    n_addrs: usize = 0,
    addr_i: usize = 0,
    /// non-blocking connect in progress
    pend_fd: sys.Sock = sys.invalid_sock,
    pend_until_ns: u64 = 0,
    state: State = .idle,
    dir: tui.Dir,
    info: tui.Info = .{},
    have: bool = false,
    /// a live frame arrived on the current connection (until then a
    /// reconnected host is not "live", whatever it showed before)
    live_seen: bool = false,
    last_t: i64 = 0,
    last_frame_ns: u64 = 0,
    reconnect_at_ns: u64 = 0,
    backoff_ms: u64 = 0,
    interval_s: u32 = 1,
    /// Same machine as an earlier entry (e.g. "local" and its tailnet
    /// address): hidden and not reconnected.
    dup: bool = false,
    /// history asked for since the connection opened
    prefilled: bool = false,
    /// ... and received
    filled: bool = false,
    h_cpu: Hist = .{},
    h_gpu: [max_gpu_rows]Hist = @splat(.{}),
    h_ram: Hist = .{},
    h_watts: Hist = .{},
    /// busiest process (daemons with `procs=` in their info), every 5 s
    top_name: [32]u8 = undefined,
    top_len: usize = 0,
    top_cpu: ?f64 = null,
    top_req_ns: u64 = 0,

    fn label(h: *Host) []const u8 {
        return tui.masked(&h.pbuf, 1, "host ", h.idx + 1, h.info.get("host") orelse h.name);
    }
};

pub const Fleet = struct {
    gpa: Allocator,
    hosts: []Host,
    /// pollfd index -> host index, as filled by fds()
    fd_host: [max_hosts]usize = undefined,
    fd_n: usize = 0,
    open_: bool = false,
    /// hosts in the table beyond max_hosts (named in the footer)
    extra: usize = 0,
    /// first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End)
    scroll: usize = 0,
    /// the grid of the last frame (scroll limits, drag step)
    grid: Grid = .{},

    pub fn init(gpa: Allocator, hosts: []const config.Host) !*Fleet {
        const f = try gpa.create(Fleet);
        const n = @min(hosts.len, max_hosts);
        const hs = try gpa.alloc(Host, n);
        for (hosts[0..n], 0..) |h, i| hs[i] = .{ .name = h.name, .addr = h.addr, .idx = i, .dir = tui.Dir.init(gpa) };
        f.* = .{ .gpa = gpa, .hosts = hs, .extra = hosts.len - n };
        return f;
    }

    pub fn deinit(f: *Fleet) void {
        f.close();
        for (f.hosts) |*h| h.dir.deinit();
        f.gpa.free(f.hosts);
        f.gpa.destroy(f);
    }

    /// Start connecting to every host (non-blocking).
    pub fn open(f: *Fleet) void {
        f.open_ = true;
        for (f.hosts) |*h| {
            h.backoff_ms = 0;
            h.reconnect_at_ns = 0;
            if (h.conn == null and !sys.isValidSock(h.pend_fd) and !h.dup) f.startConnect(h);
        }
    }

    /// Close every connection (values and history stay for the next open).
    pub fn close(f: *Fleet) void {
        f.open_ = false;
        for (f.hosts) |*h| {
            if (h.conn) |*cn| cn.deinit();
            h.conn = null;
            if (sys.isValidSock(h.pend_fd)) sys.sockClose(h.pend_fd);
            h.pend_fd = sys.invalid_sock;
            if (h.res) |r| r.abandon();
            h.res = null;
            h.reconnect_at_ns = 0;
            h.state = .idle;
        }
    }

    // ------------------------------------------------------------ connections

    fn startConnect(f: *Fleet, h: *Host) void {
        h.state = .connecting;
        const addr = h.addr;
        var path = addr;
        if (std.mem.startsWith(u8, addr, "unix:")) path = addr[5..];
        const is_local = if (comptime sys.is_windows)
            (std.mem.startsWith(u8, addr, "unix:") or sys.win.isLocalAddr(path))
        else
            (path.len > 0 and (path[0] == '/' or path[0] == '.'));
        if (is_local) {
            const fd = proto.connect(addr) catch return f.failed(h);
            return f.established(h, fd);
        }
        var host = addr;
        var port: []const u8 = "7788";
        if (std.mem.lastIndexOfScalar(u8, addr, ':')) |colon| {
            host = addr[0..colon];
            port = addr[colon + 1 ..];
        }
        host = std.mem.trim(u8, host, "[]");
        var hb: [256]u8 = undefined;
        var pb: [16]u8 = undefined;
        const hz = sys.z(&hb, host) catch return f.failed(h);
        const pz = sys.z(&pb, port) catch return f.failed(h);
        // resolved again on every attempt (addresses change); the answer is
        // picked up by tick()
        h.res = Resolve.start(hz, pz) orelse return f.failed(h);
        h.pend_until_ns = sys.monoNs() + 10 * std.time.ns_per_s;
        f.takeResolve(h);
    }

    /// A finished lookup: connect to its first address.
    fn takeResolve(f: *Fleet, h: *Host) void {
        const r = h.res orelse return;
        if (r.state.load(.acquire) != Resolve.done) return;
        h.res = null;
        h.n_addrs = r.n;
        @memcpy(h.addrs[0..r.n], r.addrs[0..r.n]);
        @memcpy(h.lens[0..r.n], r.lens[0..r.n]);
        @memcpy(h.fams[0..r.n], r.fams[0..r.n]);
        std.heap.c_allocator.destroy(r);
        h.addr_i = 0;
        f.connectNext(h);
    }

    /// Non-blocking connect to the next address of the lookup; every
    /// address failed: down (retried with backoff).
    fn connectNext(f: *Fleet, h: *Host) void {
        while (h.addr_i < h.n_addrs) : (h.addr_i += 1) {
            const i = h.addr_i;
            if (comptime sys.is_windows) {
                sys.win.wsaInit();
                const fd = sys.win.socket(h.fams[i], sys.win.SOCK_STREAM, 0);
                if (fd == sys.win.INVALID_SOCKET) continue;
                sys.sockSetNonblock(fd, true);
                if (sys.win.connect(fd, @ptrCast(&h.addrs[i]), h.lens[i]) == 0) {
                    sys.sockSetNonblock(fd, false);
                    return f.established(h, fd);
                }
                const e = sys.win.WSAGetLastError();
                if (e != sys.win.WSAEWOULDBLOCK and e != sys.win.WSAEINPROGRESS) {
                    sys.sockClose(fd);
                    continue;
                }
                h.pend_fd = fd;
                h.pend_until_ns = sys.monoNs() + 3 * std.time.ns_per_s;
                return;
            } else {
                const fd = c.socket(@intCast(h.fams[i]), c.SOCK.STREAM, 0);
                if (fd < 0) continue;
                const fl = c.fcntl(fd, c.F.GETFL);
                _ = c.fcntl(fd, c.F.SETFL, fl | @as(c_int, @bitCast(c.O{ .NONBLOCK = true })));
                if (c.connect(fd, @ptrCast(&h.addrs[i]), h.lens[i]) == 0) {
                    _ = c.fcntl(fd, c.F.SETFL, fl);
                    return f.established(h, fd);
                }
                if (sys.errnoValue() != .INPROGRESS) {
                    sys.close(fd);
                    continue;
                }
                h.pend_fd = fd;
                h.pend_until_ns = sys.monoNs() + 3 * std.time.ns_per_s;
                return;
            }
        }
        f.failed(h);
    }

    /// The pending connect failed or timed out: the next address, if any.
    fn pendFailed(f: *Fleet, h: *Host) void {
        if (sys.isValidSock(h.pend_fd)) sys.sockClose(h.pend_fd);
        h.pend_fd = sys.invalid_sock;
        h.addr_i += 1;
        f.connectNext(h);
    }

    fn established(f: *Fleet, h: *Host, fd: sys.Sock) void {
        h.conn = .{ .fd = fd, .gpa = f.gpa };
        var b = codec.Buf.init(f.gpa);
        defer b.deinit();
        var at = proto.begin(&b, 'i') catch return f.lost(h);
        proto.end(&b, at);
        at = proto.begin(&b, 's') catch return f.lost(h);
        proto.end(&b, at);
        h.conn.?.send(b.items()) catch return f.lost(h);
        h.state = .live;
        h.live_seen = false;
        h.prefilled = false;
        h.filled = false;
        h.backoff_ms = 0;
        h.reconnect_at_ns = 0;
        h.last_frame_ns = sys.monoNs();
    }

    fn schedule(h: *Host) void {
        h.backoff_ms = if (h.backoff_ms == 0) 1000 else @min(h.backoff_ms * 2, 10_000);
        h.reconnect_at_ns = sys.monoNs() + h.backoff_ms * std.time.ns_per_ms;
        h.state = .down;
    }

    fn failed(f: *Fleet, h: *Host) void {
        _ = f;
        if (sys.isValidSock(h.pend_fd)) sys.sockClose(h.pend_fd);
        h.pend_fd = sys.invalid_sock;
        if (h.res) |r| r.abandon();
        h.res = null;
        schedule(h);
    }

    fn lost(f: *Fleet, h: *Host) void {
        _ = f;
        if (h.conn) |*cn| cn.deinit();
        h.conn = null;
        schedule(h);
    }

    /// The pollfds to wait on (connections and pending connects).
    pub fn fds(f: *Fleet, out: []sys.PollFd) usize {
        f.fd_n = 0;
        if (!f.open_) return 0;
        for (f.hosts, 0..) |*h, i| {
            if (f.fd_n == out.len) break;
            if (h.conn) |cn| {
                out[f.fd_n] = sys.sockPollFd(cn.fd, sys.POLL.IN);
            } else if (sys.isValidSock(h.pend_fd)) {
                out[f.fd_n] = sys.sockPollFd(h.pend_fd, sys.POLL.OUT);
            } else continue;
            f.fd_host[f.fd_n] = i;
            f.fd_n += 1;
        }
        return f.fd_n;
    }

    /// Handle poll results for the fds() set; true when something changed.
    pub fn handle(f: *Fleet, pfds: []const sys.PollFd) bool {
        var changed = false;
        for (pfds[0..@min(pfds.len, f.fd_n)], 0..) |p, k| {
            if (p.revents == 0) continue;
            const h = &f.hosts[f.fd_host[k]];
            changed = true;
            const is_pend = sys.isValidSock(h.pend_fd) and p.fd == sys.sockPollFd(h.pend_fd, 0).fd;
            if (is_pend) {
                var err: c_int = 0;
                if (comptime sys.is_windows) {
                    var elen: c_int = @sizeOf(c_int);
                    _ = sys.win.getsockopt(h.pend_fd, sys.win.SOL_SOCKET, sys.win.SO_ERROR, &err, &elen);
                } else {
                    var elen: c.socklen_t = @sizeOf(c_int);
                    _ = c.getsockopt(h.pend_fd, c.SOL.SOCKET, c.SO.ERROR, @ptrCast(&err), &elen);
                }
                if (err != 0 or p.revents & (sys.POLL.ERR | sys.POLL.HUP | sys.POLL.NVAL) != 0) {
                    f.pendFailed(h);
                    continue;
                }
                const fd = h.pend_fd;
                h.pend_fd = sys.invalid_sock;
                sys.sockSetNonblock(fd, false);
                f.established(h, fd);
                continue;
            }
            if (h.conn) |*cn| {
                if (cn.fill(0)) |alive| {
                    if (!alive) {
                        f.lost(h);
                        continue;
                    }
                    h.last_frame_ns = sys.monoNs();
                    f.drain(h);
                } else |_| {}
            }
        }
        return changed;
    }

    /// Timers: pending connects that took too long, silent connections,
    /// reconnects that are due. True when something changed.
    pub fn tick(f: *Fleet) bool {
        if (!f.open_) return false;
        const now = sys.monoNs();
        var changed = false;
        for (f.hosts) |*h| {
            if (h.dup) continue;
            if (h.res != null) {
                f.takeResolve(h);
                if (h.res == null) changed = true else if (now >= h.pend_until_ns) {
                    f.failed(h); // a lookup that does not finish
                    changed = true;
                }
            }
            if (sys.isValidSock(h.pend_fd) and now >= h.pend_until_ns) {
                f.pendFailed(h);
                changed = true;
            }
            if (h.conn) |*cn| if (h.have and (h.info.get("procs") orelse @as([]const u8, "")).len > 0 and now -| h.top_req_ns >= 5 * std.time.ns_per_s) {
                h.top_req_ns = now;
                const req = [_]u8{ 4, 0, 0, 0, 'p', 0, 1, 0 }; // cpu, n = 1
                cn.send(&req) catch {};
            };
            if (h.conn != null) {
                const quiet = @max(3 * @as(u64, h.interval_s) * std.time.ns_per_s, 10 * std.time.ns_per_s);
                if (now -| h.last_frame_ns > quiet) {
                    f.lost(h);
                    changed = true;
                }
            }
            if (h.conn == null and !sys.isValidSock(h.pend_fd) and h.reconnect_at_ns != 0 and now >= h.reconnect_at_ns) {
                h.reconnect_at_ns = 0;
                f.startConnect(h);
                changed = true;
            }
        }
        return changed;
    }

    /// Milliseconds until the next timer (capped at 1000).
    pub fn timeoutMs(f: *Fleet) c_int {
        if (!f.open_) return 1000;
        const now = sys.monoNs();
        var t: u64 = 1000 * std.time.ns_per_ms;
        for (f.hosts) |*h| {
            if (h.reconnect_at_ns != 0) t = @min(t, h.reconnect_at_ns -| now);
            if (sys.isValidSock(h.pend_fd)) t = @min(t, h.pend_until_ns -| now);
            // a lookup is checked for its answer every 50 ms
            if (h.res != null) t = @min(t, 50 * std.time.ns_per_ms);
        }
        return @intCast(t / std.time.ns_per_ms + 1);
    }

    /// Headless: wait until every visible host has a live frame (or failed),
    /// at most `ms`.
    pub fn gather(f: *Fleet, ms: u64) void {
        const until = sys.monoNs() + ms * std.time.ns_per_ms;
        while (sys.monoNs() < until) {
            var done = true;
            var resolving = false;
            for (f.hosts) |*h| {
                if (!h.dup and !(h.live_seen and h.filled) and h.state != .down) done = false;
                if (h.res != null) {
                    f.takeResolve(h);
                    resolving = resolving or h.res != null;
                }
            }
            if (done) break;
            var pfds: [max_hosts]sys.PollFd = undefined;
            const n = f.fds(&pfds);
            if (n == 0 and !resolving) break;
            _ = sys.poll(pfds[0..n], if (resolving) 20 else 100);
            _ = f.handle(pfds[0..n]);
            // only pending-connect timeouts here: no reconnects in a dump
            const now = sys.monoNs();
            for (f.hosts) |*h| if (sys.isValidSock(h.pend_fd) and now >= h.pend_until_ns) f.pendFailed(h);
        }
    }

    // ------------------------------------------------------------ frames

    fn drain(f: *Fleet, h: *Host) void {
        var cn = &(h.conn orelse return);
        while (cn.poll() catch null) |fr| {
            switch (fr.ty) {
                'D' => {
                    onDirectory(h, fr.payload) catch {};
                    if (!h.prefilled) f.prefill(h);
                },
                'L' => onLive(h, fr.payload) catch {},
                'R' => f.onResult(h, fr.payload),
                'P' => onTop(h, fr.payload),
                'I' => {
                    h.info.set(fr.payload);
                    if (h.info.num("interval")) |iv| h.interval_s = @intCast(@max(1, sys.clampUsize(iv, 3600)));
                    f.markDups();
                    // a duplicate's connection is closed: `cn` is gone
                    if (h.conn == null) return;
                },
                else => {},
            }
        }
    }

    fn onTop(h: *Host, payload: []const u8) void {
        var hdr: procs.Header = .{};
        var rows: [1]procs.Row = undefined;
        if (procs.parse(payload, &hdr, &rows) == 0) {
            h.top_len = 0;
            return;
        }
        // 32 characters, then at most 32 bytes ending on a character
        // boundary (a daemon other than ours may send any name)
        const n = sys.utf8Prefix(tui.ucut(rows[0].name, h.top_name.len), h.top_name.len).len;
        @memcpy(h.top_name[0..n], rows[0].name[0..n]);
        h.top_len = n;
        h.top_cpu = rows[0].cpu;
    }

    /// Ask for the last few minutes so the histories start full (the
    /// answer replaces the rings in onResult).
    fn prefill(f: *Fleet, h: *Host) void {
        h.prefilled = true;
        var cn = &(h.conn orelse return);
        var names: [24][]const u8 = undefined;
        var n: usize = 0;
        for (prefill_names) |x| {
            names[n] = x;
            n += 1;
        }
        var gd: [tui.max_gpus]tui.GpuDesc = undefined;
        const ng = tui.App.gpusOf(&h.info, &gd);
        var kb: [tui.max_gpus][2][16]u8 = undefined;
        for (gd[0..ng], 0..) |g, i| {
            if (n + 2 > names.len) break;
            names[n] = fmt(&kb[i][0], "{s}.u", .{g.prefix[0..g.plen]});
            names[n + 1] = fmt(&kb[i][1], "{s}.pw", .{g.prefix[0..g.plen]});
            n += 2;
        }
        const step: u32 = h.interval_s;
        const end = sys.now();
        var b = codec.Buf.init(f.gpa);
        defer b.deinit();
        proto.encodeQuery(&b, end - @as(i64, prefill_samples) * step, end, step, names[0..n]) catch return;
        cn.send(b.items()) catch {};
    }

    fn onResult(f: *Fleet, h: *Host, payload: []const u8) void {
        var arena = std.heap.ArenaAllocator.init(f.gpa);
        defer arena.deinit();
        const r = proto.decodeResult(arena.allocator(), payload) catch return;
        const Look = struct {
            r: *const proto.RFrame,
            i: usize,
            pub fn get(self: @This(), name: []const u8) ?f64 {
                const s = self.r.find(name) orelse return null;
                const bk = s.b[self.i];
                if (bk.n == 0) return null;
                return @as(f64, @floatFromInt(bk.avg)) / @as(f64, @floatFromInt(if (s.scale == 0) 1 else s.scale));
            }
        };
        var gd: [tui.max_gpus]tui.GpuDesc = undefined;
        const ng = tui.App.gpusOf(&h.info, &gd);
        h.h_cpu.clear();
        h.h_ram.clear();
        h.h_watts.clear();
        for (&h.h_gpu) |*g| g.clear();
        for (0..r.nb) |i| {
            const lk = Look{ .r = &r, .i = i };
            h.h_cpu.push(lk.get("cpu"));
            for (0..max_gpu_rows) |gi| {
                var kb: [16]u8 = undefined;
                h.h_gpu[gi].push(if (gi < ng) lk.get(fmt(&kb, "{s}.u", .{gd[gi].prefix[0..gd[gi].plen]})) else null);
            }
            h.h_ram.push(ramPct(lk));
            h.h_watts.push(tui.App.powerOf(&h.info, lk).total);
        }
        // the newest live value, so the rings end where the meters are
        if (h.have) pushHist(h);
        h.filled = true;
    }

    /// Hide every host that reports the same name as an earlier, visible
    /// one. Run over all hosts after each info frame, so the earlier entry
    /// wins whichever host answers first.
    fn markDups(f: *Fleet) void {
        for (f.hosts, 0..) |*h, i| {
            if (h.dup) continue;
            const name = h.info.get("host") orelse continue;
            for (f.hosts[0..i]) |*o| {
                if (o.dup) continue;
                const on = o.info.get("host") orelse continue;
                if (std.mem.eql(u8, on, name)) {
                    // hidden for good: drop its connection, and a reconnect
                    // in progress (its info is kept from the last connection)
                    h.dup = true;
                    if (h.conn) |*cn| cn.deinit();
                    h.conn = null;
                    if (sys.isValidSock(h.pend_fd)) sys.sockClose(h.pend_fd);
                    h.pend_fd = sys.invalid_sock;
                    if (h.res) |r| r.abandon();
                    h.res = null;
                    h.reconnect_at_ns = 0;
                    h.state = .idle;
                    break;
                }
            }
        }
    }

    fn onDirectory(h: *Host, p: []const u8) !void {
        var r = codec.Reader.init(p);
        _ = try r.int(u32);
        const n = try r.int(u16);
        try h.dir.reset(n);
        for (0..n) |i| {
            errdefer h.dir.keep(i);
            const name = try proto.readStr16(&r);
            const scale = try r.int(u32);
            try h.dir.set(i, name, scale);
        }
    }

    fn onLive(h: *Host, p: []const u8) !void {
        var r = codec.Reader.init(p);
        const t = try r.int(i64);
        const n = try r.int(u16);
        for (0..n) |i| {
            const v = try r.int(i32);
            if (i < h.dir.vals.len) h.dir.vals[i] = if (v == proto.NONE) series.MISSING else v;
        }
        h.last_t = t;
        h.have = true;
        h.live_seen = true;
        pushHist(h);
    }
};

/// Append the current values to the host's history rings.
pub fn pushHist(h: *Host) void {
    const d = &h.dir;
    h.h_cpu.push(d.get("cpu"));
    var gd: [tui.max_gpus]tui.GpuDesc = undefined;
    const ng = tui.App.gpusOf(&h.info, &gd);
    for (0..max_gpu_rows) |i| {
        var kb: [32]u8 = undefined;
        h.h_gpu[i].push(if (i < ng) d.get(std.fmt.bufPrint(&kb, "{s}.u", .{gd[i].prefix[0..gd[i].plen]}) catch "") else null);
    }
    h.h_ram.push(ramPct(d));
    h.h_watts.push(tui.App.powerOf(&h.info, d).total);
}

fn ramPct(look: anytype) ?f64 {
    const u = look.get("mem.used") orelse return null;
    const t = look.get("mem.total") orelse return null;
    return if (t > 0) 100 * u / t else null;
}

const prefill_samples = 300;
const prefill_names = [_][]const u8{ "cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg" };

// ---------------------------------------------------------------- drawing

fn T() *const btheme.Theme {
    return &btheme.cur;
}
fn st(k: Ink) Style {
    return .{ .fg = k };
}
fn titleSt() Style {
    return .{ .fg = T().title, .bold = true };
}
fn hiSt() Style {
    return .{ .fg = T().hi_fg, .bold = true };
}
fn gtext() Style {
    return st(T().graph_text);
}
fn warnSt() Style {
    return st(T().available.e);
}
fn pctStyle(p: ?f64) Style {
    const v = p orelse return st(T().inactive_fg);
    return st(T().cpu.at(v / 100));
}
fn fmt(buf: []u8, comptime f: []const u8, args: anytype) []const u8 {
    return std.fmt.bufPrint(buf, f, args) catch "";
}

const Rect = struct { x: usize, y: usize, w: usize, h: usize };

/// Writes clipped to a rectangle; a write starting outside it counts in
/// Screen.clipped (the layout test requires none).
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
    fn text(g: Reg, x: usize, y: usize, str: []const u8, sty: Style) usize {
        if (str.len == 0) return 0;
        if (x >= g.r.w or y >= g.r.h) {
            g.s.clipped += 1;
            return 0;
        }
        return g.s.text(g.r.x + x, g.r.y + y, str, sty, g.r.w - x);
    }
    fn textR(g: Reg, end: usize, y: usize, str: []const u8, sty: Style) void {
        const n = ulen(str);
        if (n == 0 or n > end) return;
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
    fn meter(g: Reg, x: usize, w: usize, pct: ?f64, grad: graph.Grad) void {
        if (w == 0) return;
        if (x + w > g.r.w or g.r.h == 0) {
            g.s.clipped += 1;
            return;
        }
        graph.meter(g.s, g.r.x + x, g.r.y, w, pct, .{ .grad = grad, .empty = T().meter_bg });
    }
};

fn frame(s: *Screen, r: Rect, col: Ink) void {
    const g = Reg{ .s = s, .r = r };
    if (r.w < 2 or r.h < 2) return;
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

const Seg = struct { t: []const u8, st: Style };

fn tagWidth(segs: []const Seg) usize {
    var n: usize = 2;
    for (segs) |sg| n += ulen(sg.t);
    return n;
}

/// "┐text┌" in row y of r at column x; skipped when it does not fit.
fn tag(s: *Screen, r: Rect, x: usize, y: usize, col: Ink, segs: []const Seg) usize {
    const w = tagWidth(segs);
    if (x < 1 or x + w + 1 > r.w or w == 2) return 0;
    const g = Reg{ .s = s, .r = r };
    const bottom = y > 0;
    g.put(x, y, if (bottom) 0x2518 else 0x2510, st(col));
    var cx = x + 1;
    for (segs) |sg| cx += g.text(cx, y, sg.t, sg.st);
    g.put(cx, y, if (bottom) 0x2514 else 0x250C, st(col));
    return w;
}

fn tagR(s: *Screen, r: Rect, end: usize, y: usize, col: Ink, segs: []const Seg) usize {
    const w = tagWidth(segs);
    if (end < w + 1) return 0;
    return tag(s, r, end - w, y, col, segs);
}

fn paintTheme(s: *Screen) void {
    const fg = T().main_fg;
    const bgk = T().main_bg;
    for (s.back) |*cl| {
        if (cl.st.fg.kind == .default) cl.st.fg = fg;
        if (btheme.opts.background and cl.st.bg.kind == .default) cl.st.bg = bgk;
    }
}

fn boxInk(i: usize) Ink {
    const t = T();
    return switch (i % 4) {
        0 => t.cpu_box,
        1 => t.mem_box,
        2 => t.net_box,
        else => t.proc_box,
    };
}

const superscript = [_][]const u8{ "¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹" };

/// Smallest card that shows CPU, RAM and the info line (border included):
/// below it the view scrolls instead of squeezing the cards.
pub const card_min = 5;

/// Cards in a grid: `cols` per row, `rows` rows in all, `vis` of them on
/// screen from row `first`; `avail` rows for the cards (the rest is the
/// footer). Scrolls when every row does not fit at card_min.
pub const Grid = struct {
    cols: usize = 1,
    rows: usize = 0,
    vis: usize = 0,
    first: usize = 0,
    avail: usize = 0,
    footer: bool = false,

    pub fn scrolls(g: Grid) bool {
        return g.vis < g.rows;
    }
    pub fn maxFirst(g: Grid) usize {
        return g.rows - g.vis;
    }
    /// Height of visible row `ri` (rows share the space, the first ones
    /// get the remainder).
    pub fn rowH(g: Grid, ri: usize) usize {
        if (g.vis == 0) return 0;
        return g.avail / g.vis + @as(usize, if (ri < g.avail % g.vis) 1 else 0);
    }
    /// Hosts above and below the visible rows.
    pub fn above(g: Grid) usize {
        return g.first * g.cols;
    }
    pub fn below(g: Grid, n: usize) usize {
        return n -| (g.first + g.vis) * g.cols;
    }
};

pub fn gridFor(w: usize, h: usize, n: usize, scroll: usize) Grid {
    // columns: in a short pane (under 24 rows) the hosts sit side by side,
    // as many as get 32 columns each, like the host view's strip; otherwise
    // two on wide screens, or when one column would leave boxes shorter
    // than their content
    var g = Grid{ .footer = h >= 12 };
    g.avail = if (g.footer) h - 1 else h;
    g.cols = if (n == 0) 1 else if (h < 24) std.math.clamp(w / 32, 1, n) else if (n >= 2 and (w >= 160 or (w >= 100 and g.avail / n < 6))) 2 else 1;
    g.rows = (n + g.cols - 1) / g.cols;
    g.vis = g.rows;
    if (g.rows > 0 and g.avail / g.rows < card_min) {
        // a short pane that scrolls gets a footer row for the "more" counts
        if (!g.footer and h >= 4) {
            g.footer = true;
            g.avail = h - 1;
        }
        g.vis = std.math.clamp(g.avail / card_min, 1, g.rows);
    }
    g.first = @min(scroll, g.rows - g.vis);
    return g;
}

/// The whole fleet view: boxes in a grid, then the footer (or `status`).
/// Clickable things (cards, the footer's keys and "more" counts) go to `hits`.
pub fn draw(f: *Fleet, s: *Screen, status: []const u8, hits: ?*tui.Hits) void {
    var vis: [max_hosts]*Host = undefined;
    var nv: usize = 0;
    for (f.hosts) |*h| {
        if (h.dup) continue;
        vis[nv] = h;
        nv += 1;
    }
    const g = gridFor(s.w, s.h, nv, f.scroll);
    f.grid = g;
    f.scroll = g.first;
    var y: usize = 0;
    for (0..g.vis) |vi| {
        const ri = g.first + vi;
        const bh = g.rowH(vi);
        const first = ri * g.cols;
        const in_row = @min(g.cols, nv - first);
        var x: usize = 0;
        for (0..in_row) |ci| {
            const bw = s.w / in_row + @as(usize, if (ci < s.w % in_row) 1 else 0);
            const h = vis[first + ci];
            hostBox(s, .{ .x = x, .y = y, .w = bw, .h = bh }, h, first + ci);
            if (hits) |ht| _ = ht.add(x, y, bw, bh, .{ .host = h.idx });
            x += bw;
        }
        y += bh;
    }
    // footer
    if (g.footer) {
        const fy = s.h - 1;
        var ab: [24]u8 = undefined;
        var bb: [24]u8 = undefined;
        const up = g.above();
        const down = g.below(nv);
        // only while there is something to scroll to; kept in view (the
        // other hints, or a status message, give way to them)
        const more = [_]tui.Hint{
            .{ .t = if (up > 0) fmt(&ab, "▲ {d} more", .{up}) else "", .act = .{ .nav = .page_up } },
            .{ .t = if (down > 0) fmt(&bb, "▼ {d} more", .{down}) else "", .act = .{ .nav = .page_down } },
        };
        if (status.len > 0) {
            tui.hintLine(s, fy, s.w, &(.{tui.Hint{ .t = status, .st = st(T().available.e) }} ++ more), 1, hits);
        } else {
            var nb: [24]u8 = undefined;
            var hb: [24]u8 = undefined;
            var mb: [32]u8 = undefined;
            const segs = [_]tui.Hint{
                .{ .t = "q quits" },
                .{ .t = "f host view", .act = .{ .key = 'f' } },
                .{ .t = fmt(&nb, "1-{d} open a host", .{@max(@min(f.hosts.len, 9), 1)}) },
                .{ .t = fmt(&hb, "{d} hosts", .{nv}) },
                // past the fleet's max_hosts: counted, never shown
                .{ .t = if (f.extra > 0) fmt(&mb, "+{d} not shown", .{f.extra}) else "" },
            } ++ more;
            tui.hintLine(s, fy, s.w, &segs, segs.len - 2, hits);
        }
    }
    paintTheme(s);
}

fn stateLabel(h: *const Host, buf: []u8) struct { t: []const u8, warn: bool } {
    const now = sys.monoNs();
    return switch (h.state) {
        .live => if (h.have and h.live_seen) blk: {
            const age = (now -| h.last_frame_ns) / std.time.ns_per_s;
            break :blk if (age > 2 * @as(u64, h.interval_s)) .{ .t = fmt(buf, "{d}s ago", .{age}), .warn = true } else .{ .t = "live", .warn = false };
        } else if (h.have) .{ .t = "reconnected · waiting…", .warn = true } else .{ .t = "loading…", .warn = false },
        .connecting => .{ .t = "connecting…", .warn = false },
        .idle => .{ .t = if (h.have) "paused" else "", .warn = false },
        .down => blk: {
            const secs = @max(1, (h.reconnect_at_ns -| now + std.time.ns_per_s - 1) / std.time.ns_per_s);
            break :blk .{ .t = if (h.have) fmt(buf, "lost · retrying in {d}s", .{secs}) else fmt(buf, "unreachable, retrying in {d}s", .{secs}), .warn = true };
        },
    };
}

fn hostBox(s: *Screen, r: Rect, h: *Host, i: usize) void {
    if (r.w < 4 or r.h < 2) return;
    const col = boxInk(i);
    frame(s, r, col);
    const num: []const u8 = if (h.idx < superscript.len) superscript[h.idx] else "";
    const name = h.label();
    var x: usize = 2;
    x += tag(s, r, x, 0, col, &.{ .{ .t = num, .st = hiSt() }, .{ .t = tui.ucut(name, r.w -| 6), .st = titleSt() } });
    var sb: [64]u8 = undefined;
    const sl = stateLabel(h, &sb);
    var pw: ?f64 = null;
    if (h.have) pw = tui.App.powerOf(&h.info, &h.dir).total;
    var end = r.w - 1;
    if (pw) |w| {
        var pb: [24]u8 = undefined;
        var wb: [16]u8 = undefined;
        const t = fmt(&pb, "↯{s}", .{tui.wattsStr(&wb, w)});
        if (end > x + ulen(t) + 4) end -|= tagR(s, r, end, 0, col, &.{.{ .t = t, .st = st(T().available.e) }});
    }
    // battery, as the host view shows it: BAT▼ 82% with a short meter
    if (h.have) if (h.dir.get("batt")) |bp| {
        const charging = (h.dir.get("ac") orelse 0) > 0;
        const sym: []const u8 = if (bp >= 99.5 and charging) "■" else if (charging) "▲" else "▼";
        var bb: [24]u8 = undefined;
        const bt = fmt(&bb, "BAT{s} {d:.0}%", .{ sym, bp });
        const bst: Style = if (bp < 20 and !charging) warnSt() else titleSt();
        const mw: usize = 8;
        if (end > x + ulen(bt) + mw + 3 + 12) {
            const w = ulen(bt) + 1 + mw + 2;
            const bx = end - w;
            _ = tag(s, r, bx, 0, col, &.{.{ .t = bt, .st = bst }});
            const mx = bx + 1 + ulen(bt);
            // the meter sits inside the tag, before its closing corner
            s.put(r.x + mx, r.y, ' ', .{});
            graph.meter(s, r.x + mx + 1, r.y, mw, bp, .{ .grad = T().cpu, .empty = T().meter_bg, .reverse = true });
            s.put(r.x + mx + 1 + mw, r.y, 0x250C, st(col));
            end = bx;
        } else if (end > x + ulen(bt) + 4 + 12) end -|= tagR(s, r, end, 0, col, &.{.{ .t = bt, .st = bst }});
    };
    if (sl.t.len > 0 and end > x + ulen(sl.t) + 3) _ = tagR(s, r, end, 0, col, &.{.{ .t = sl.t, .st = if (sl.warn) warnSt() else gtext() }});
    // bottom border: CPU model
    if (h.info.get("cpu")) |model| if (r.h > 2 and tui.privacy < 2) {
        const mc = tui.ucut(model, r.w -| 8);
        if (ulen(mc) > 4) _ = tag(s, r, 2, r.h - 1, col, &.{.{ .t = mc, .st = gtext() }});
    };
    const in = (Reg{ .s = s, .r = r }).sub(1, 1, r.w - 2, r.h - 2);
    if (in.r.w == 0 or in.r.h == 0) return;
    if (!h.have) {
        const msg = if (sl.t.len > 0) sl.t else "waiting…";
        const m = tui.ucut(msg, in.r.w);
        _ = in.text((in.r.w -| ulen(m)) / 2, in.r.h / 2, m, if (sl.warn) warnSt() else gtext());
        return;
    }
    body(in, h);
}

fn body(in: Reg, h: *Host) void {
    const d = &h.dir;
    var gd: [tui.max_gpus]tui.GpuDesc = undefined;
    const ng_all = tui.App.gpusOf(&h.info, &gd);
    const H = in.r.h;
    // rows by priority: CPU, RAM, info, first GPU, more GPUs
    const has_ram = d.map.contains("mem.total");
    var want_gpu = @min(ng_all, max_gpu_rows);
    var left = H;
    left -|= 1; // cpu
    const ram_on = has_ram and left > 0;
    if (ram_on) left -= 1;
    const info_on = left > 0;
    if (info_on) left -= 1;
    want_gpu = @min(want_gpu, left);
    left -= want_gpu;
    const meters = 1 + @as(usize, if (ram_on) 1 else 0) + @as(usize, if (info_on) 1 else 0) + want_gpu;
    var y: usize = 0;
    // spare rows: CPU history above the meters, GPU mirrored below it
    if (left >= 2) {
        const gh = left;
        const w = in.r.w;
        const mirror = want_gpu > 0 and gh >= 4;
        const up_h = if (mirror) gh - gh / 2 else gh;
        in.graphAt(0, 0, w, up_h, &h.h_cpu, .{ .grad = T().cpu });
        if (mirror) in.graphAt(0, up_h, w, gh - up_h, &h.h_gpu[0], .{ .grad = T().cpu, .dir = .down });
        // labels over the graph's left edge
        _ = in.text(0, 0, "cpu", gtext());
        if (mirror) _ = in.text(0, gh - 1, "gpu", gtext());
        y = gh;
    }
    _ = meters;
    // CPU ■■■■■■ 42% ⣀⣤⣶ 66°C
    {
        var tb: [16]u8 = undefined;
        const right: []const u8 = if (d.get("t.cpu")) |t| fmt(&tb, "{d:.0}°C", .{t}) else "";
        meterRow(in.sub(0, y, in.r.w, 1), "CPU", d.get("cpu"), &h.h_cpu, right, T().cpu);
        y += 1;
    }
    for (0..want_gpu) |gi| {
        const g = gd[gi];
        const pre = g.prefix[0..g.plen];
        var k: [3][32]u8 = undefined;
        const used = d.get(fmt(&k[0], "{s}.{s}", .{ pre, if (g.kind == .amd) "vram" else "mem" }));
        const total = d.get(fmt(&k[1], "{s}.{s}", .{ pre, if (g.kind == .amd) "vramt" else "memt" }));
        var rb: [40]u8 = undefined;
        var b1: [16]u8 = undefined;
        var b2: [16]u8 = undefined;
        const right: []const u8 = if (used != null and total != null and total.? > 0) fmt(&rb, "{s}/{s}", .{ tui.human(&b1, used.? * 1048576, ""), tui.human(&b2, total.? * 1048576, "") }) else "";
        var lb: [8]u8 = undefined;
        const label = if (ng_all > 1) fmt(&lb, "GPU{d}", .{gi}) else "GPU";
        meterRow(in.sub(0, y, in.r.w, 1), label, d.get(fmt(&k[2], "{s}.u", .{pre})), &h.h_gpu[gi], right, T().cpu);
        y += 1;
    }
    if (ram_on) {
        ramRow(in.sub(0, y, in.r.w, 1), d);
        y += 1;
    }
    if (info_on) infoRow(in.sub(0, y, in.r.w, 1), h);
}

/// "LBL ■■■■■■ 42% ⣀⣤⣶ right": label, meter, %, optional history, right text
/// (dropped first when narrow).
fn meterRow(g: Reg, label: []const u8, pct: ?f64, hist: *const Hist, right_in: []const u8, grad: graph.Grad) void {
    const w = g.r.w;
    const lw: usize = @max(ulen(label), 3) + 1;
    if (w < lw + 5) {
        var pb: [8]u8 = undefined;
        _ = g.text(0, 0, label, .{ .bold = true });
        g.textR(w, 0, if (pct) |p| fmt(&pb, "{d:.0}%", .{p}) else "n/a", pctStyle(pct));
        return;
    }
    var right = right_in;
    if (w < lw + 5 + 4 + ulen(right) + 1) right = "";
    const rw = if (right.len > 0) ulen(right) + 1 else 0;
    const room = w - lw - 5 - rw;
    const spark: usize = if (room >= 24) room / 3 else 0;
    const mw = room -| (if (spark > 0) spark + 1 else 0);
    _ = g.text(0, 0, label, .{ .bold = true });
    if (mw > 0) g.meter(lw, mw, pct, grad);
    var pb: [8]u8 = undefined;
    g.textR(lw + mw + 5, 0, if (pct) |p| fmt(&pb, "{d:.0}%", .{p}) else "n/a", pctStyle(pct));
    if (spark > 0) g.graphAt(lw + mw + 6, 0, spark, 1, hist, .{ .top = 100, .color = .value, .grad = grad, .baseline = T().inactive_fg });
    if (right.len > 0) g.textR(w, 0, right, .{});
}

/// vitals' four memory kinds in the theme's hues (as the btop mem box).
fn memInks() [4]Ink {
    const t = T();
    const u = t.used.e;
    const cc = t.cached.e;
    const comp = Ink.rgb(@intCast((@as(u16, u.r8()) + cc.r8()) / 2), @intCast((@as(u16, u.g8()) + cc.g8()) / 2), @intCast((@as(u16, u.b8()) + cc.b8()) / 2));
    return .{ u, t.available.e, comp, t.cached.m };
}

/// RAM ■■■■■■■■ 33% 20.4G/62.7G with app / wired / comp / cache stacked.
fn ramRow(g: Reg, d: *const tui.Dir) void {
    const total = d.get("mem.total") orelse return;
    const comp_name: ?[]const u8 = if (d.map.contains("mem.comp")) "mem.comp" else if (d.map.contains("zram.mem")) "zram.mem" else null;
    var v: [4]f64 = .{ d.get("mem.app") orelse 0, d.get("mem.wired") orelse 0, if (comp_name) |cn| d.get(cn) orelse 0 else 0, 0 };
    // hosts without the split: everything used is "app"
    if (v[0] == 0 and v[1] == 0) v[0] = d.get("mem.used") orelse 0;
    const free = d.get("mem.free") orelse 0;
    const rest = @max(0, total - v[0] - v[1] - v[2] - free);
    v[3] = @min(d.get("mem.cache") orelse rest, rest);
    const used = v[0] + v[1] + v[2];
    const pct = 100 * used / @max(total, 1);
    const w = g.r.w;
    var b1: [16]u8 = undefined;
    var b2: [16]u8 = undefined;
    var tb: [40]u8 = undefined;
    var right = fmt(&tb, "{s}/{s}", .{ tui.human(&b1, used * 1048576, ""), tui.human(&b2, total * 1048576, "") });
    if (w < 4 + 5 + 4 + ulen(right) + 1) right = "";
    const rw = if (right.len > 0) ulen(right) + 1 else 0;
    _ = g.text(0, 0, "RAM", .{ .bold = true });
    const bw = w -| (4 + 5 + rw);
    const inks = memInks();
    if (bw > 0) {
        var acc: f64 = 0;
        var drawn: usize = 0;
        for (0..4) |k| {
            acc += v[k];
            const upto: usize = @intFromFloat(@round(std.math.clamp(acc / total, 0, 1) * @as(f64, @floatFromInt(bw))));
            while (drawn < upto) : (drawn += 1) g.put(4 + drawn, 0, 0x25A0, .{ .fg = inks[k] });
        }
        while (drawn < bw) : (drawn += 1) g.put(4 + drawn, 0, 0x25A0, .{ .fg = T().meter_bg });
    }
    var pb: [8]u8 = undefined;
    if (w >= 4 + bw + 5) g.textR(4 + bw + 5, 0, fmt(&pb, "{d:.0}%", .{pct}), pctStyle(pct));
    if (right.len > 0) g.textR(w, 0, right, .{});
}

/// "▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8", parts that do not
/// fit are left out.
fn infoRow(g: Reg, h: *Host) void {
    const d = &h.dir;
    var bufs: [5][48]u8 = undefined;
    var parts: [5][]const u8 = undefined;
    var np: usize = 0;
    // network: physical interfaces only (as the main view's totals)
    var rx: f64 = 0;
    var tx: f64 = 0;
    var any_net = false;
    var disk: ?f64 = null;
    var tmax: ?f64 = null;
    for (d.names) |name| {
        if (std.mem.startsWith(u8, name, "n.")) {
            const is_rx = std.mem.endsWith(u8, name, ".rx");
            if ((!is_rx and !std.mem.endsWith(u8, name, ".tx")) or name.len < 5) continue;
            var kb: [64]u8 = undefined;
            const kind = h.info.get(fmt(&kb, "if.{s}", .{name[2 .. name.len - 3]})) orelse "";
            if (!std.mem.eql(u8, kind, "ether") and !std.mem.eql(u8, kind, "wifi")) continue;
            const v = d.get(name) orelse continue;
            any_net = true;
            if (is_rx) rx += v * 1024 else tx += v * 1024;
        } else if (std.mem.startsWith(u8, name, "d.") and std.mem.endsWith(u8, name, ".u")) {
            if (d.get(name)) |u| disk = @max(disk orelse 0, u);
        } else if (std.mem.startsWith(u8, name, "t.") or (name.len > 3 and std.ascii.isDigit(name[1]) and std.mem.endsWith(u8, name, ".t"))) {
            if (d.get(name)) |t| if (t > 0 and t < 150) {
                tmax = @max(tmax orelse 0, t);
            };
        }
    }
    if (any_net) {
        var b1: [16]u8 = undefined;
        var b2: [16]u8 = undefined;
        parts[np] = fmt(&bufs[np], "▼{s} ▲{s}", .{ tui.human(&b1, rx, "/s"), tui.human(&b2, tx, "/s") });
        np += 1;
    }
    if (disk) |u| {
        parts[np] = fmt(&bufs[np], "disk {d:.0}%", .{u});
        np += 1;
    }
    if (tmax) |t| {
        parts[np] = fmt(&bufs[np], "max {d:.0}°C", .{t});
        np += 1;
    }
    if (d.get("load1")) |l| {
        parts[np] = fmt(&bufs[np], "load {d:.1}", .{l});
        np += 1;
    }
    // the busiest process (its name hidden at privacy 2)
    if (h.top_len > 0) if (h.top_cpu) |cpu| {
        parts[np] = if (tui.privacy >= 2) fmt(&bufs[np], "top {d:.0}%", .{cpu}) else fmt(&bufs[np], "top {s} {d:.0}%", .{ h.top_name[0..h.top_len], cpu });
        np += 1;
    };
    var x: usize = 0;
    for (parts[0..np], 0..) |t, i| {
        const sep: usize = if (i > 0) 3 else 0;
        if (x + sep + ulen(t) > g.r.w) continue;
        if (i > 0 and x > 0) x += g.text(x, 0, " · ", gtext());
        x += g.text(x, 0, t, .{});
    }
}

// ---------------------------------------------------------------- tests

const testing = std.testing;

fn fakeHost(gpa: Allocator, f: *Fleet, i: usize, kind: u8) !void {
    const h = &f.hosts[i];
    if (kind == 'x') {
        h.state = .down;
        h.reconnect_at_ns = sys.monoNs() + 4 * std.time.ns_per_s;
        return;
    }
    const names = [_][]const u8{ "cpu", "load1", "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app", "mem.wired", "mem.comp", "mem.cache", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "g0.pl", "p.pkg", "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx" };
    try h.dir.reset(names.len);
    for (names, 0..) |nm, k| {
        try h.dir.set(k, nm, 1);
        h.dir.vals[k] = @intCast(5 + (k * 37) % 90);
    }
    h.dir.vals[3] = 64000;
    h.info.set(if (kind == 'g')
        "host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
    else
        "host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n");
    h.have = true;
    h.live_seen = true;
    h.state = .live;
    h.last_frame_ns = sys.monoNs();
    for (0..300) |_| pushHist(h);
    _ = gpa;
}

test "fleet layout writes stay inside the screen at every size" {
    const gpa = testing.allocator;
    const hosts = [_]config.Host{
        .{ .name = "local", .addr = "/nonexistent" },
        .{ .name = "gpu-box", .addr = "127.0.0.1:1" },
        .{ .name = "nas", .addr = "127.0.0.1:2" },
        .{ .name = "away", .addr = "127.0.0.1:3" },
    };
    const f = try Fleet.init(gpa, &hosts);
    defer f.deinit();
    try fakeHost(gpa, f, 0, 'g');
    try fakeHost(gpa, f, 1, 'g');
    f.hosts[1].info.set("host=gpu-box2\ngpu.g0=RTX 3090\n");
    try fakeHost(gpa, f, 2, 'n');
    try fakeHost(gpa, f, 3, 'x');
    var s = Screen{ .gpa = gpa };
    defer s.deinit();
    const sizes = [_][2]usize{ .{ 200, 55 }, .{ 120, 40 }, .{ 80, 24 }, .{ 40, 60 }, .{ 60, 40 }, .{ 30, 20 }, .{ 20, 5 }, .{ 160, 12 }, .{ 100, 10 } };
    for (sizes) |sz| {
        try s.resize(sz[0], sz[1]);
        s.clear();
        s.clipped = 0;
        draw(f, &s, "", null);
        if (s.clipped != 0) std.debug.print("fleet clipped at {d}x{d}: {d}\n", .{ sz[0], sz[1], s.clipped });
        try testing.expectEqual(@as(usize, 0), s.clipped);
    }
}

fn feedHost(f: *Fleet, h: *Host, frames: []const struct { ty: u8, p: []const u8 }) !void {
    if (h.conn == null) h.conn = .{ .fd = sys.invalid_sock, .gpa = f.gpa };
    var cn = &h.conn.?;
    for (frames) |fr| {
        var hdr: [5]u8 = undefined;
        std.mem.writeInt(u32, hdr[0..4], @intCast(fr.p.len + 1), .little);
        hdr[4] = fr.ty;
        try cn.in.appendSlice(f.gpa, &hdr);
        try cn.in.appendSlice(f.gpa, fr.p);
    }
    f.drain(h);
    if (h.conn) |*c2| {
        c2.in.clearRetainingCapacity();
        c2.start = 0;
    }
}

fn dropConns(f: *Fleet) void {
    for (f.hosts) |*h| if (h.conn) |*cn| {
        cn.in.deinit(f.gpa); // fd -1: nothing to close
        h.conn = null;
    };
}

test "fleet: a host found to be a duplicate mid-drain stops reading its closed connection" {
    const gpa = testing.allocator;
    const hosts = [_]config.Host{ .{ .name = "local", .addr = "/x" }, .{ .name = "mac", .addr = "/y" } };
    const f = try Fleet.init(gpa, &hosts);
    defer f.deinit();
    defer dropConns(f);
    f.hosts[0].info.set("host=mac\n");
    var live: [10]u8 = undefined;
    std.mem.writeInt(i64, live[0..8], 1, .little);
    std.mem.writeInt(u16, live[8..10], 0, .little);
    // the info frame closes the connection; the live frame behind it was
    // read from freed memory
    f.hosts[1].conn = .{ .fd = sys.invalid_sock, .gpa = gpa }; // deinit closes it: an fd that is never open
    try feedHost(f, &f.hosts[1], &.{ .{ .ty = 'I', .p = "host=mac\n" }, .{ .ty = 'L', .p = &live }, .{ .ty = 'L', .p = &live } });
    try testing.expect(f.hosts[1].dup and f.hosts[1].conn == null and !f.hosts[1].have);
}

test "fleet survives hostile and truncated frames" {
    const gpa = testing.allocator;
    const hosts = [_]config.Host{ .{ .name = "local", .addr = "/x" }, .{ .name = "h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9", .addr = "/y" } };
    const f = try Fleet.init(gpa, &hosts);
    defer f.deinit();
    defer dropConns(f);
    const h = &f.hosts[0];
    var d = codec.Buf.init(gpa);
    defer d.deinit();
    const names = [_][]const u8{ "cpu", "n.rx", "n.tx", "d.u", "g0.u", "g0.pw", "t.cpu", "mem.total", "mem.used", "load1" };
    try d.int(u32, 1);
    try d.int(u16, names.len);
    for (names) |n| {
        try proto.str16(&d, n);
        try d.int(u32, 1);
    }
    var l = codec.Buf.init(gpa);
    defer l.deinit();
    try l.int(i64, std.math.maxInt(i64));
    try l.int(u16, names.len);
    for (0..names.len) |i| try l.int(i32, if (i % 2 == 0) std.math.maxInt(i32) else std.math.minInt(i32) + 1);
    const info = "host=\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\nint=1\ninterval=1e300\ngpu.=x\ngpu.g0=G\nif.=ether\ncpu=\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\n";
    try feedHost(f, h, &.{ .{ .ty = 'I', .p = info }, .{ .ty = 'D', .p = d.items() }, .{ .ty = 'L', .p = l.items() } });
    var s = Screen{ .gpa = gpa };
    defer s.deinit();
    for ([_][2]usize{ .{ 120, 40 }, .{ 50, 20 }, .{ 23, 9 } }) |sz| {
        try s.resize(sz[0], sz[1]);
        s.clear();
        draw(f, &s, "", null);
    }
    // a cut directory keeps only whole entries
    for (1..d.len()) |cut| {
        try feedHost(f, h, &.{ .{ .ty = 'D', .p = d.items()[0..cut] }, .{ .ty = 'L', .p = l.items() } });
        for (h.dir.names) |n| _ = n.len;
        s.clear();
        draw(f, &s, "", null);
    }
}

test "fleet: the top process name is cut to 32 bytes on a character boundary" {
    // regression: ucut counted characters, so 20 × "Ä" (40 bytes) overran
    // the 32-byte top_name ("index out of bounds: index 40, len 32")
    const gpa = testing.allocator;
    const hosts = [_]config.Host{.{ .name = "local", .addr = "/x" }};
    const f = try Fleet.init(gpa, &hosts);
    defer f.deinit();
    defer dropConns(f);
    const h = &f.hosts[0];
    const cases = [_]struct { name: []const u8, want: []const u8 }{
        .{ .name = sys.repeat("\u{c4}", 20), .want = sys.repeat("\u{c4}", 16) }, // 2-byte: 32 bytes exactly
        .{ .name = sys.repeat("\u{20ac}", 20), .want = sys.repeat("\u{20ac}", 10) }, // 3-byte: 30, not 33
        .{ .name = sys.repeat("\u{1f600}", 9), .want = sys.repeat("\u{1f600}", 8) }, // 4-byte: 32
        .{ .name = sys.repeat("a", 40), .want = sys.repeat("a", 32) },
        .{ .name = sys.repeat("x", 31) ++ "\u{c4}", .want = sys.repeat("x", 31) }, // a character straddling byte 32
        .{ .name = "short \u{c4}", .want = "short \u{c4}" },
    };
    for (cases) |cs| {
        var b: [256]u8 = undefined;
        const p = try std.fmt.bufPrint(&b, "sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t{s}\t\n", .{cs.name});
        try feedHost(f, h, &.{.{ .ty = 'P', .p = p }});
        try testing.expectEqualStrings(cs.want, h.top_name[0..h.top_len]);
    }
}

test "fleet: duplicate hosts do not depend on which info frame arrives first" {
    // regression (RC3): the later entry's info arriving first left both shown
    const gpa = testing.allocator;
    const hosts = [_]config.Host{ .{ .name = "local", .addr = "/x" }, .{ .name = "mac", .addr = "/y" }, .{ .name = "other", .addr = "/z" } };
    for ([_][3]usize{ .{ 0, 1, 2 }, .{ 1, 0, 2 }, .{ 2, 1, 0 }, .{ 1, 2, 0 } }) |order| {
        const f = try Fleet.init(gpa, &hosts);
        defer f.deinit();
        defer dropConns(f);
        const names = [_][]const u8{ "host=mac\n", "host=mac\n", "host=gpu-box\n" };
        for (order) |i| try feedHost(f, &f.hosts[i], &.{.{ .ty = 'I', .p = names[i] }});
        try testing.expect(!f.hosts[0].dup and f.hosts[1].dup and !f.hosts[2].dup);
        try testing.expect(f.hosts[1].conn == null);
    }
}

test "fleet hides a host that reports the same name as an earlier one" {
    const gpa = testing.allocator;
    const hosts = [_]config.Host{ .{ .name = "local", .addr = "/x" }, .{ .name = "mac", .addr = "/y" } };
    const f = try Fleet.init(gpa, &hosts);
    defer f.deinit();
    f.hosts[0].info.set("host=mac\n");
    f.hosts[1].info.set("host=mac\n");
    f.markDups();
    try testing.expect(!f.hosts[0].dup and f.hosts[1].dup);
}

test "fleet: a reconnected host is not live before its first live frame" {
    // regression: established() marked the host live with the old values
    const gpa = testing.allocator;
    sys.ignoreSigpipe();
    const hosts = [_]config.Host{.{ .name = "gpu-box", .addr = "127.0.0.1:1" }};
    const f = try Fleet.init(gpa, &hosts);
    defer f.deinit();
    try fakeHost(gpa, f, 0, 'g');
    const h = &f.hosts[0];
    var buf: [64]u8 = undefined;
    try testing.expectEqualStrings("live", stateLabel(h, &buf).t);
    const fds = try sys.sockPair();
    defer sys.sockClose(fds[1]);
    f.lost(h);
    f.established(h, fds[0]);
    const sl = stateLabel(h, &buf);
    try testing.expect(!std.mem.eql(u8, sl.t, "live"));
    try testing.expect(sl.warn);
    var live: [10]u8 = undefined;
    std.mem.writeInt(i64, live[0..8], 1, .little);
    std.mem.writeInt(u16, live[8..10], 0, .little);
    try Fleet.onLive(h, &live);
    try testing.expectEqualStrings("live", stateLabel(h, &buf).t);
}

test "fleet tries every address of a host, not only the first" {
    // regression: fleet used the first getaddrinfo result only; a name
    // resolving to ::1 first failed while the daemon listened on 127.0.0.1
    const gpa = testing.allocator;
    if (comptime sys.is_windows) {
        sys.win.wsaInit();
        const lfd = sys.win.socket(sys.win.AF_INET, sys.win.SOCK_STREAM, 0);
        defer sys.sockClose(lfd);
        var sa: sys.win.sockaddr_in = .{ .sin_family = sys.win.AF_INET, .sin_port = 0, .sin_addr = .{ 127, 0, 0, 1 } };
        try testing.expectEqual(@as(c_int, 0), sys.win.bind(lfd, &sa, @sizeOf(sys.win.sockaddr_in)));
        try testing.expectEqual(@as(c_int, 0), sys.win.listen(lfd, 4));
        var sl: c_int = @sizeOf(sys.win.sockaddr_in);
        _ = sys.win.getsockname(lfd, &sa, &sl);
        var sa_bad: sys.win.sockaddr_in = .{ .sin_family = sys.win.AF_INET, .sin_port = std.mem.nativeToBig(u16, 1), .sin_addr = .{ 127, 0, 0, 1 } };
        const hosts = [_]config.Host{.{ .name = "x", .addr = "localhost:1" }};
        const f = try Fleet.init(gpa, &hosts);
        defer f.deinit();
        f.open_ = true;
        const h = &f.hosts[0];
        h.n_addrs = 2;
        h.addrs[0] = @splat(0);
        @memcpy(h.addrs[0][0..@sizeOf(sys.win.sockaddr_in)], std.mem.asBytes(&sa_bad));
        h.lens[0] = @sizeOf(sys.win.sockaddr_in);
        h.fams[0] = sys.win.AF_INET;
        h.addrs[1] = @splat(0);
        @memcpy(h.addrs[1][0..@sizeOf(sys.win.sockaddr_in)], std.mem.asBytes(&sa));
        h.lens[1] = @sizeOf(sys.win.sockaddr_in);
        h.fams[1] = sys.win.AF_INET;
        h.addr_i = 0;
        h.state = .connecting;
        f.connectNext(h);
        const until = sys.monoNs() + 5 * std.time.ns_per_s;
        while (h.conn == null and h.state != .down and sys.monoNs() < until) {
            var pfds: [max_hosts]sys.PollFd = undefined;
            const n = f.fds(&pfds);
            if (n == 0) break;
            _ = sys.poll(pfds[0..n], 100);
            _ = f.handle(pfds[0..n]);
        }
        try testing.expect(h.conn != null);
        try testing.expectEqual(State.live, h.state);
        try testing.expectEqual(@as(usize, 1), h.addr_i);
        return;
    }
    const lfd = c.socket(c.AF.INET, c.SOCK.STREAM, 0);
    defer sys.close(lfd);
    var sa = std.mem.zeroes(c.sockaddr.in);
    sa.family = c.AF.INET;
    sa.addr = std.mem.nativeToBig(u32, 0x7f000001);
    try testing.expectEqual(@as(c_int, 0), c.bind(lfd, @ptrCast(&sa), @sizeOf(c.sockaddr.in)));
    try testing.expectEqual(@as(c_int, 0), c.listen(lfd, 4));
    var sl: c.socklen_t = @sizeOf(c.sockaddr.in);
    _ = c.getsockname(lfd, @ptrCast(&sa), &sl);
    // a closed port on ::1 (or no IPv6 at all), then the listener
    var sa6 = std.mem.zeroes(c.sockaddr.in6);
    sa6.family = c.AF.INET6;
    sa6.port = sa.port;
    sa6.addr[15] = 1;
    const hosts = [_]config.Host{.{ .name = "x", .addr = "localhost:1" }};
    const f = try Fleet.init(gpa, &hosts);
    defer f.deinit();
    f.open_ = true;
    const h = &f.hosts[0];
    h.n_addrs = 2;
    h.addrs[0] = std.mem.zeroes(c.sockaddr.storage);
    @memcpy(std.mem.asBytes(&h.addrs[0])[0..@sizeOf(c.sockaddr.in6)], std.mem.asBytes(&sa6));
    h.lens[0] = @sizeOf(c.sockaddr.in6);
    h.fams[0] = c.AF.INET6;
    h.addrs[1] = std.mem.zeroes(c.sockaddr.storage);
    @memcpy(std.mem.asBytes(&h.addrs[1])[0..@sizeOf(c.sockaddr.in)], std.mem.asBytes(&sa));
    h.lens[1] = @sizeOf(c.sockaddr.in);
    h.fams[1] = c.AF.INET;
    h.addr_i = 0;
    h.state = .connecting;
    f.connectNext(h);
    const until = sys.monoNs() + 3 * std.time.ns_per_s;
    while (h.conn == null and h.state != .down and sys.monoNs() < until) {
        var pfds: [max_hosts]sys.PollFd = undefined;
        const n = f.fds(&pfds);
        if (n == 0) break;
        _ = sys.poll(pfds[0..n], 100);
        _ = f.handle(pfds[0..n]);
    }
    try testing.expect(h.conn != null);
    try testing.expectEqual(State.live, h.state);
    try testing.expectEqual(@as(usize, 1), h.addr_i);
}

test "fleet: lookups run off the UI thread and resolve numeric hosts" {
    const gpa = testing.allocator;
    const hosts = [_]config.Host{ .{ .name = "a", .addr = "127.0.0.1:1" }, .{ .name = "b", .addr = "127.0.0.1:2" } };
    const f = try Fleet.init(gpa, &hosts);
    defer f.deinit();
    f.open();
    const until = sys.monoNs() + 5 * std.time.ns_per_s;
    while ((f.hosts[0].state != .down or f.hosts[1].state != .down) and sys.monoNs() < until) {
        var pfds: [max_hosts]sys.PollFd = undefined;
        const n = f.fds(&pfds);
        _ = sys.poll(pfds[0..n], 20);
        _ = f.handle(pfds[0..n]);
        _ = f.tick();
    }
    // port 1 and 2 on localhost refuse: both down, lookups freed
    try testing.expectEqual(State.down, f.hosts[0].state);
    try testing.expect(f.hosts[0].res == null);
    // closing with a lookup in flight abandons it (freed by its thread)
    f.hosts[1].reconnect_at_ns = 1;
    _ = f.tick();
    f.close();
    try testing.expect(f.hosts[1].res == null);
}

fn screenLine(s: *const Screen, y: usize, buf: []u8) []const u8 {
    var n: usize = 0;
    for (s.back[y * s.w ..][0..s.w]) |cl| n += std.unicode.utf8Encode(cl.ch, buf[n..]) catch 0;
    return buf[0..n];
}

test "fleet scroll math: every host reachable, cards never squeezed" {
    const t = testing;
    const sizes = [_][2]usize{ .{ 40, 80 }, .{ 80, 24 }, .{ 120, 40 }, .{ 200, 60 }, .{ 50, 100 }, .{ 60, 40 }, .{ 100, 10 }, .{ 30, 5 } };
    for ([_]usize{ 1, 16, 40, 100 }) |n| for (sizes) |sz| {
        const g0 = gridFor(sz[0], sz[1], n, 0);
        try t.expect(g0.vis >= 1 and g0.vis <= g0.rows);
        try t.expect(g0.rows * g0.cols >= n and (g0.rows - 1) * g0.cols < n);
        // the rows shown share the space exactly
        var sum: usize = 0;
        for (0..g0.vis) |r| sum += g0.rowH(r);
        try t.expectEqual(g0.avail, sum);
        if (g0.scrolls()) {
            // scrolling instead of squeezing: every card gets card_min
            if (g0.avail >= card_min) try t.expect(g0.rowH(g0.vis - 1) >= card_min);
            try t.expect(g0.footer); // the "more" counts have a row
            try t.expectEqual(@as(usize, 0), g0.above());
            try t.expect(g0.below(n) > 0);
            // scrolled to the end: the last host is shown, nothing below
            const ge = gridFor(sz[0], sz[1], n, 1 << 20);
            try t.expectEqual(ge.rows - ge.vis, ge.first);
            try t.expectEqual(@as(usize, 0), ge.below(n));
            try t.expect(ge.above() > 0);
            // above + shown + below = every host, at every offset
            for (0..ge.first + 1) |sc| {
                const g = gridFor(sz[0], sz[1], n, sc);
                const shown = @min(n, (g.first + g.vis) * g.cols) - g.first * g.cols;
                try t.expectEqual(n, g.above() + shown + g.below(n));
            }
        } else {
            try t.expectEqual(@as(usize, 0), g0.below(n));
            if (g0.avail >= card_min * g0.rows) try t.expect(g0.rowH(g0.vis - 1) >= card_min);
        }
    };
    // one host never scrolls; a hundred do where one column holds few
    try t.expect(!gridFor(80, 24, 1, 0).scrolls());
    try t.expect(!gridFor(200, 60, 16, 0).scrolls());
    const g = gridFor(80, 24, 100, 0);
    try t.expectEqual(@as(usize, 1), g.cols);
    try t.expectEqual(@as(usize, 4), g.vis); // 23 rows / 5
    try t.expectEqual(@as(usize, 96), gridFor(80, 24, 100, 99).first);
    try t.expectEqual(@as(usize, 2), gridFor(200, 60, 100, 0).cols);
}

test "fleet scrolls past 16 hosts: counts only when there is more, cards clickable" {
    const t = testing;
    const gpa = t.allocator;
    var hosts: [100]config.Host = undefined;
    var names: [100][8]u8 = undefined;
    for (&hosts, 0..) |*h, i| h.* = .{ .name = fmt(&names[i], "h{d}", .{i}), .addr = "/nonexistent" };
    for ([_]usize{ 1, 16, 40, 100 }) |n| {
        const f = try Fleet.init(gpa, hosts[0..n]);
        defer f.deinit();
        try t.expectEqual(@as(usize, 0), f.extra);
        for (0..n) |i| try fakeHost(gpa, f, i, if (i % 3 == 0) 'g' else if (i % 3 == 1) 'n' else 'x');
        var s = Screen{ .gpa = gpa };
        defer s.deinit();
        for ([_][2]usize{ .{ 40, 80 }, .{ 80, 24 }, .{ 120, 40 }, .{ 200, 60 } }) |sz| {
            try s.resize(sz[0], sz[1]);
            f.scroll = 0;
            var sc: usize = 0;
            while (true) : (sc += 1) {
                f.scroll = sc;
                s.clear();
                s.clipped = 0;
                var hits = tui.Hits{};
                draw(f, &s, "", &hits);
                try t.expectEqual(@as(usize, 0), s.clipped);
                const g = f.grid;
                var lb: [1600]u8 = undefined;
                const foot = screenLine(&s, s.h - 1, &lb);
                // no misleading UI: a count only when it scrolls somewhere
                try t.expectEqual(g.above() > 0, std.mem.indexOf(u8, foot, "▲") != null);
                try t.expectEqual(g.below(n) > 0, std.mem.indexOf(u8, foot, "▼") != null);
                try t.expect(std.mem.indexOf(u8, foot, "not shown") == null);
                // the top-left card is the first host of the first row shown
                try t.expectEqual(@as(?tui.Act, .{ .host = g.first * g.cols }), hits.at(1, 1));
                if (g.below(n) > 0) try t.expect(hits.has(.{ .nav = .page_down }));
                if (g.above() > 0) try t.expect(hits.has(.{ .nav = .page_up }));
                // a hint is clickable exactly when it is shown whole
                try t.expectEqual(std.mem.indexOf(u8, foot, "f host view") != null, hits.has(.{ .key = 'f' }));
                if (sc >= g.first and sc > 0 or !g.scrolls()) break;
            }
            if (n == 100) try t.expect(f.grid.scrolls());
        }
    }
}

test "fleet footer counts hosts past the ones it can show" {
    // regression: hosts past the cap were dropped without a word
    const gpa = testing.allocator;
    const n = max_hosts + 4;
    const hosts = try gpa.alloc(config.Host, n);
    defer gpa.free(hosts);
    for (hosts) |*h| h.* = .{ .name = "h", .addr = "/nonexistent" };
    const f = try Fleet.init(gpa, hosts);
    defer f.deinit();
    try testing.expectEqual(@as(usize, 4), f.extra);
    var s = Screen{ .gpa = gpa };
    defer s.deinit();
    try s.resize(200, 60);
    s.clear();
    draw(f, &s, "", null);
    var line: [1600]u8 = undefined;
    try testing.expect(std.mem.indexOf(u8, screenLine(&s, s.h - 1, &line), "+4 not shown") != null);
}
