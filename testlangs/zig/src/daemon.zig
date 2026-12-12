//! `vitals daemon`: sample every interval, append to the store, serve the
//! read-only API on a Unix socket and optional TCP listeners.
const std = @import("std");
const builtin = @import("builtin");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const store = @import("store.zig");
const series = @import("series.zig");
const dbm = @import("db.zig");
const proto = @import("proto.zig");
const config = @import("config.zig");
const collect = @import("collect.zig");
const jobs_mod = @import("jobs.zig");
const plug_mod = @import("plug.zig");
const procs_mod = @import("procs.zig");
const c = sys.c;
const Allocator = std.mem.Allocator;

pub const version_string = "0.1.0";

var stop_flag = std.atomic.Value(bool).init(false);

fn onSignal(_: c.SIG) callconv(.c) void {
    stop_flag.store(true, .release);
}

fn onWinCtrl(_: u32) callconv(.winapi) sys.win.BOOL {
    stop_flag.store(true, .release);
    return 1;
}

pub fn installSignals() void {
    if (comptime sys.is_windows) {
        sys.win.wsaInit();
        _ = sys.win.SetConsoleCtrlHandler(onWinCtrl, 1);
    } else {
        var act = std.mem.zeroes(c.Sigaction);
        act.handler = .{ .handler = onSignal };
        _ = c.sigaction(c.SIG.TERM, &act, null);
        _ = c.sigaction(c.SIG.INT, &act, null);
        var ign = std.mem.zeroes(c.Sigaction);
        ign.handler = .{ .handler = c.SIG.IGN };
        _ = c.sigaction(c.SIG.PIPE, &ign, null);
    }
}

pub fn stopping() bool {
    return stop_flag.load(.acquire);
}

const Client = struct {
    fd: sys.Sock,
    in: std.ArrayList(u8) = .empty,
    out: codec.Buf,
    /// bytes of `out` already written to the socket
    out_pos: usize = 0,
    subscribed: bool = false,
    dir_gen: u32 = std.math.maxInt(u32),
    tcp: bool,
    dead: bool = false,
    /// last accept, complete request or successful write (monotonic ns)
    active_ns: u64 = 0,

    fn pending(cl: *const Client) usize {
        return cl.out.len() - cl.out_pos;
    }
};

pub const max_clients = 64;
/// Requests are not answered while more than this much output is unread;
/// one answer (at most `proto.max_frame`) may go beyond it.
pub const max_out = 8 << 20;
/// A client whose unread output passes this is dropped (cannot happen to a
/// client that sends requests: see `max_out`; a stalled subscriber is
/// dropped at `max_out`).
pub const max_out_hard = max_out + proto.max_frame + (1 << 20);
/// Largest request frame (type + payload), as in docs/PROTOCOL.md.
pub const max_req = 1 << 20;
/// A client that has not subscribed and has neither sent a request nor
/// taken output for this long is closed.
pub const idle_ns: u64 = 30 * std.time.ns_per_s;

pub const Server = struct {
    gpa: Allocator,
    listeners: std.ArrayList(sys.Sock) = .empty,
    tcp_listeners: std.ArrayList(bool) = .empty,
    clients: std.ArrayList(*Client) = .empty,
    socket_path: []const u8 = "",
    pipe_server: if (sys.is_windows) ?*sys.win.PipeServer else void = if (sys.is_windows) null else {},

    pub fn listenUnix(s: *Server, path: []const u8) !void {
        if (comptime sys.is_windows) {
            const started = try sys.win.PipeServer.start(path);
            s.pipe_server = started.server;
            try s.addListener(started.lfd, false);
            return;
        } else {
            // A stale socket from a crashed daemon: remove it if nobody answers.
            if (proto.connect(path)) |fd| {
                sys.sockClose(fd);
                return error.AlreadyRunning;
            } else |_| {}
            var pb: [512]u8 = undefined;
            sys.unlink(try sys.z(&pb, path));
            if (std.mem.lastIndexOfScalar(u8, path, '/')) |slash| try sys.mkdirp(path[0..slash]);
            const sa = try proto.unixAddr(path);
            const fd = c.socket(c.AF.UNIX, c.SOCK.STREAM, 0);
            if (fd < 0) return error.Socket;
            errdefer sys.sockClose(fd);
            if (c.bind(fd, @ptrCast(&sa), @sizeOf(c.sockaddr.un)) != 0) return error.Bind;
            _ = c.chmod((try sys.z(&pb, path)).ptr, 0o600);
            if (c.listen(fd, 16) != 0) return error.Listen;
            try s.addListener(fd, false);
            s.socket_path = path;
        }
    }

    pub fn listenTcp(s: *Server, addr: []const u8) !void {
        var host = addr;
        var port: []const u8 = "7788";
        if (std.mem.lastIndexOfScalar(u8, addr, ':')) |colon| {
            host = addr[0..colon];
            port = addr[colon + 1 ..];
        }
        host = std.mem.trim(u8, host, "[]");
        var hb: [256]u8 = undefined;
        var pb: [16]u8 = undefined;
        if (comptime sys.is_windows) {
            sys.win.wsaInit();
            var hints: sys.win.ADDRINFOA = .{ .ai_socktype = sys.win.SOCK_STREAM, .ai_flags = sys.win.AI_PASSIVE | sys.win.AI_NUMERICHOST };
            var res: ?*sys.win.ADDRINFOA = null;
            if (sys.win.getaddrinfo((try sys.z(&hb, host)).ptr, (try sys.z(&pb, port)).ptr, &hints, &res) != 0 or res == null) return error.Resolve;
            defer sys.win.freeaddrinfo(res.?);
            const ai = res.?;
            const fd = sys.win.socket(ai.ai_family, sys.win.SOCK_STREAM, 0);
            if (fd == sys.win.INVALID_SOCKET) return error.Socket;
            errdefer sys.sockClose(fd);
            var one: c_int = 1;
            _ = sys.win.setsockopt(fd, sys.win.SOL_SOCKET, sys.win.SO_REUSEADDR, &one, @sizeOf(c_int));
            if (sys.win.bind(fd, ai.ai_addr.?, @intCast(ai.ai_addrlen)) != 0) return error.Bind;
            if (sys.win.listen(fd, 16) != 0) return error.Listen;
            try s.addListener(fd, true);
        } else {
            var hints = std.mem.zeroes(c.addrinfo);
            hints.socktype = c.SOCK.STREAM;
            hints.flags = .{ .PASSIVE = true, .NUMERICHOST = true };
            var res: ?*c.addrinfo = null;
            if (@intFromEnum(c.getaddrinfo((try sys.z(&hb, host)).ptr, (try sys.z(&pb, port)).ptr, &hints, &res)) != 0) return error.Resolve;
            defer c.freeaddrinfo(res.?);
            const ai = res.?;
            const fd = c.socket(@intCast(ai.family), c.SOCK.STREAM, 0);
            if (fd < 0) return error.Socket;
            errdefer sys.sockClose(fd);
            const one: c_int = 1;
            _ = c.setsockopt(fd, c.SOL.SOCKET, c.SO.REUSEADDR, @ptrCast(&one), @sizeOf(c_int));
            if (c.bind(fd, ai.addr.?, ai.addrlen) != 0) return error.Bind;
            if (c.listen(fd, 16) != 0) return error.Listen;
            try s.addListener(fd, true);
        }
    }

    fn addListener(s: *Server, fd: sys.Sock, tcp: bool) !void {
        sys.sockSetCloexec(fd);
        setNonblock(fd);
        try s.listeners.append(s.gpa, fd);
        try s.tcp_listeners.append(s.gpa, tcp);
    }

    pub fn deinit(s: *Server) void {
        if (comptime sys.is_windows) {
            if (s.pipe_server) |ps| {
                ps.stopAndDetach();
                s.pipe_server = null;
            }
        }
        for (s.listeners.items) |fd| sys.sockClose(fd);
        for (s.clients.items) |cl| s.freeClient(cl);
        s.listeners.deinit(s.gpa);
        s.tcp_listeners.deinit(s.gpa);
        s.clients.deinit(s.gpa);
        if (s.socket_path.len > 0) {
            var pb: [512]u8 = undefined;
            if (sys.z(&pb, s.socket_path)) |p| sys.unlink(p) else |_| {}
        }
    }

    fn freeClient(s: *Server, cl: *Client) void {
        sys.sockClose(cl.fd);
        cl.in.deinit(s.gpa);
        cl.out.deinit();
        s.gpa.destroy(cl);
    }

    fn accept(s: *Server, lfd: sys.Sock, tcp: bool) void {
        while (true) {
            const fd: sys.Sock = if (comptime sys.is_windows) sys.win.accept(lfd, null, null) else c.accept(lfd, null, null);
            if (!sys.isValidSock(fd)) return;
            s.addClient(fd, tcp, sys.monoNs()) catch {};
        }
    }

    /// Serve a new connection. When all slots are taken, the client that
    /// has been idle longest (not subscribed) makes room; if every client
    /// is subscribed, the new one is closed.
    fn addClient(s: *Server, fd: sys.Sock, tcp: bool, now: u64) !void {
        errdefer sys.sockClose(fd);
        s.reap();
        if (s.clients.items.len >= max_clients) {
            const victim = s.oldestIdle() orelse return error.Full;
            const cl = s.clients.swapRemove(victim);
            s.freeClient(cl);
        }
        sys.sockSetCloexec(fd);
        setNonblock(fd);
        const cl = try s.gpa.create(Client);
        cl.* = .{ .fd = fd, .out = codec.Buf.init(s.gpa), .tcp = tcp, .active_ns = now };
        s.clients.append(s.gpa, cl) catch |e| {
            cl.out.deinit();
            s.gpa.destroy(cl);
            return e;
        };
    }

    fn oldestIdle(s: *Server) ?usize {
        var best: ?usize = null;
        for (s.clients.items, 0..) |cl, i| {
            if (cl.subscribed) continue;
            if (best == null or cl.active_ns < s.clients.items[best.?].active_ns) best = i;
        }
        return best;
    }

    /// Close clients that have not subscribed and have been idle for
    /// `idle_ns` (no request, no output taken): idle or half-open
    /// connections must not hold the 64 slots.
    fn sweepIdle(s: *Server, now: u64) void {
        for (s.clients.items) |cl| {
            if (!cl.subscribed and now -| cl.active_ns >= idle_ns) cl.dead = true;
        }
    }

    fn flushClient(cl: *Client) void {
        while (cl.pending() > 0) {
            const n = sys.sockWriteRaw(cl.fd, cl.out.items()[cl.out_pos..]);
            if (n == -2) break;
            if (n < 0) {
                cl.dead = true;
                return;
            }
            if (n > 0) cl.active_ns = sys.monoNs();
            cl.out_pos += @intCast(n);
        }
        if (cl.out_pos == cl.out.len()) {
            cl.out.clear();
            cl.out_pos = 0;
        } else if (cl.out_pos >= 1 << 20) {
            const rest = cl.pending();
            std.mem.copyForwards(u8, cl.out.items()[0..rest], cl.out.items()[cl.out_pos..]);
            cl.out.list.items.len = rest;
            cl.out_pos = 0;
        }
        if (cl.pending() > max_out_hard) cl.dead = true;
    }

    /// Read what the socket has, keeping at most one full request frame
    /// buffered beyond what has been answered. While a client's unread
    /// output is over `max_out` nothing is read (back-pressure).
    fn readInput(s: *Server, cl: *Client) void {
        var buf: [16384]u8 = undefined;
        while (cl.pending() <= max_out and cl.in.items.len < 4 + max_req) {
            const room = @min(buf.len, 4 + max_req - cl.in.items.len);
            const n = sys.sockReadRaw(cl.fd, buf[0..room]);
            if (n == 0) {
                cl.dead = true;
                return;
            }
            if (n == -2) break;
            if (n < 0) {
                cl.dead = true;
                return;
            }
            cl.in.appendSlice(s.gpa, buf[0..@intCast(n)]) catch {
                cl.dead = true;
                return;
            };
            // whole frames are taken out by nextFrame between reads
            if (cl.in.items.len >= 4) {
                const len = std.mem.readInt(u32, cl.in.items[0..4], .little);
                if (len == 0 or len > max_req) {
                    cl.dead = true;
                    return;
                }
                if (cl.in.items.len >= 4 + len) break;
            }
        }
    }

    const Frame = struct { ty: u8, payload: []const u8, size: usize };

    /// The next complete request, if the client may be answered now (its
    /// unread output is at most `max_out`). Call `consume` after handling.
    fn nextFrame(cl: *Client) ?Frame {
        if (cl.dead or cl.pending() > max_out or cl.in.items.len < 4) return null;
        const len = std.mem.readInt(u32, cl.in.items[0..4], .little);
        if (len == 0 or len > max_req) {
            cl.dead = true;
            return null;
        }
        if (cl.in.items.len < 4 + len) return null;
        return .{ .ty = cl.in.items[4], .payload = cl.in.items[5 .. 4 + len], .size = 4 + len };
    }

    fn consume(cl: *Client, f: Frame) void {
        const rest = cl.in.items.len - f.size;
        std.mem.copyForwards(u8, cl.in.items[0..rest], cl.in.items[f.size..]);
        cl.in.items.len = rest;
        cl.active_ns = sys.monoNs();
    }

    fn reap(s: *Server) void {
        var i: usize = 0;
        while (i < s.clients.items.len) {
            const cl = s.clients.items[i];
            if (cl.dead) {
                _ = s.clients.swapRemove(i);
                s.freeClient(cl);
            } else i += 1;
        }
    }
};

fn setNonblock(fd: sys.Sock) void {
    sys.sockSetNonblock(fd, true);
}

pub const Daemon = struct {
    gpa: Allocator,
    cfg: *config.Config,
    reg: series.Registry,
    db: dbm.Db,
    col: collect.Collector,
    sample: series.Sample,
    server: Server,
    info: codec.Buf,
    frame: codec.Buf,
    jobs: ?jobs_mod.Tracker = null,
    plug: ?plug_mod.Plug = null,
    host_buf: [256]u8 = undefined,
    host: []const u8 = "",
    lock_fd: sys.Fd = sys.invalid_fd,
    last_info_ns: u64 = 0,
    ticks: u64 = 0,
    sample_ns_total: u64 = 0,
    /// TCP listen addresses that failed to bind (e.g. at boot before the
    /// tailnet address exists, or port in use); retried every 30 s.
    pending_listen: std.ArrayList([]const u8) = .empty,
    last_listen_try_ns: u64 = 0,
    /// process panel: scanned every tick while a client asked within 10 s
    procs: procs_mod.Scanner,
    procs_until_ns: u64 = 0,
    /// CPU package power over the current scan window (energy split)
    procs_w: procs_mod.PowerMean = .{},

    pub fn init(d: *Daemon, gpa: Allocator, cfg: *config.Config) !void {
        d.* = .{
            .gpa = gpa,
            .cfg = cfg,
            .reg = series.Registry.init(gpa),
            .db = undefined,
            .col = undefined,
            .sample = series.Sample.init(gpa),
            .server = .{ .gpa = gpa },
            .info = codec.Buf.init(gpa),
            .frame = codec.Buf.init(gpa),
            .procs = procs_mod.Scanner.init(gpa),
        };
        d.host = sys.hostname(&d.host_buf);
        try sys.mkdirp(cfg.data_dir);
        var pb: [1024]u8 = undefined;
        d.lock_fd = try sys.openFlags(try sys.fmtz(&pb, "{s}/lock", .{cfg.data_dir}), .{ .ACCMODE = .RDWR, .CREAT = true }, 0o600);
        if (!sys.tryLockExclusive(d.lock_fd)) return error.AlreadyRunning;
        d.db = try dbm.Db.init(gpa, cfg.data_dir, cfg.tiers, &d.reg);
        d.db.sync_every_ns = @as(u64, cfg.fsync_seconds) * std.time.ns_per_s;
        d.col = try collect.Collector.init(gpa, &d.reg);
        if (cfg.plug.url.len > 0) d.plug = plug_mod.Plug.init(gpa, cfg.plug, &d.reg) catch null;
        if (cfg.jobs) d.jobs = try jobs_mod.Tracker.init(gpa, cfg, &d.col);
    }

    pub fn deinit(d: *Daemon) void {
        d.db.close();
        if (d.jobs) |*j| j.deinit();
        if (d.plug) |*p| p.deinit();
        d.server.deinit();
        d.col.deinit();
        d.db.deinit();
        d.reg.deinit();
        d.sample.deinit();
        d.info.deinit();
        d.frame.deinit();
        d.procs.deinit();
        if (sys.isValidFd(d.lock_fd)) sys.close(d.lock_fd);
    }

    fn buildInfo(d: *Daemon) !void {
        d.info.clear();
        var tmp: [512]u8 = undefined;
        try d.info.bytes(try std.fmt.bufPrint(&tmp, "host={s}\nversion={s}\nproto={d}\ninterval={d}\nsource=daemon\n", .{ d.host, version_string, proto.version, d.cfg.interval }));
        try d.col.info(&d.info);
        if (d.cfg.price_per_kwh) |p| try d.info.bytes(try std.fmt.bufPrint(&tmp, "price_per_kwh={d}\ncurrency={s}\n", .{ p, d.cfg.currency }));
        try d.info.bytes(try std.fmt.bufPrint(&tmp, "baseline_watts={d}\npsu_efficiency={d}\n", .{ d.cfg.baseline_watts, d.cfg.psu_efficiency }));
        try d.info.bytes(if (d.jobs != null) "jobs=1\n" else "jobs=0\n");
        var kb: [64]u8 = undefined;
        try d.info.bytes(try std.fmt.bufPrint(&tmp, "procs={s}\n", .{d.procs.keysText(&kb)}));
    }

    pub fn run(d: *Daemon) !void {
        const now = sys.now();
        try d.db.recover(now);
        d.server.listenUnix(d.cfg.socket) catch |e| {
            sys.eprint("vitals: cannot listen on {s}: {s}\n", .{ d.cfg.socket, @errorName(e) });
            if (e == error.AlreadyRunning) return e;
        };
        for (d.cfg.listen) |addr| d.server.listenTcp(addr) catch |e| {
            sys.eprint("vitals: cannot listen on {s}: {s}; retrying every 30 s\n", .{ addr, @errorName(e) });
            try d.pending_listen.append(d.gpa, addr);
        };
        defer d.pending_listen.deinit(d.gpa);
        d.last_listen_try_ns = sys.monoNs();
        // prime rate counters
        d.sample.reset(d.reg.count(), now);
        try d.col.sample(&d.sample);
        try d.buildInfo();
        d.last_info_ns = sys.monoNs();
        const iv: i64 = d.cfg.interval;
        var next_ns: i128 = @divFloor(sys.nowNs(), iv * std.time.ns_per_s) * iv * std.time.ns_per_s + iv * std.time.ns_per_s;
        var pfds: std.ArrayList(sys.PollFd) = .empty;
        defer pfds.deinit(d.gpa);
        while (!stopping()) {
            const wait_ns = next_ns - sys.nowNs();
            if (wait_ns <= 0) {
                const t: i64 = @intCast(@divFloor(next_ns, std.time.ns_per_s));
                d.tick(t) catch |e| sys.eprint("vitals: tick failed: {s}\n", .{@errorName(e)});
                next_ns += iv * std.time.ns_per_s;
                const behind = sys.nowNs() - next_ns;
                if (behind > 0) next_ns += @divFloor(behind, iv * std.time.ns_per_s) * iv * std.time.ns_per_s + iv * std.time.ns_per_s;
                continue;
            }
            pfds.clearRetainingCapacity();
            for (d.server.listeners.items) |fd| try pfds.append(d.gpa, sys.sockPollFd(fd, sys.POLL.IN));
            for (d.server.clients.items) |cl| {
                // over the output cap: only write until the client catches up
                var ev: i16 = if (cl.pending() > max_out) 0 else sys.POLL.IN;
                if (cl.pending() > 0) ev |= sys.POLL.OUT;
                try pfds.append(d.gpa, sys.sockPollFd(cl.fd, ev));
            }
            const ms: c_int = @intCast(@min(@divFloor(wait_ns, std.time.ns_per_ms) + 1, 1000));
            const n = sys.poll(pfds.items, ms);
            d.server.sweepIdle(sys.monoNs());
            if (n <= 0) {
                d.server.reap();
                continue;
            }
            const nl = d.server.listeners.items.len;
            // clients first: accepting may evict one and reorder the list
            const ncl = pfds.items.len - nl;
            for (pfds.items[nl..][0..ncl], 0..) |p, i| {
                const cl = d.server.clients.items[i];
                if (p.revents & (sys.POLL.IN | sys.POLL.HUP | sys.POLL.ERR) != 0) d.readClient(cl);
                if (p.revents & sys.POLL.OUT != 0) {
                    Server.flushClient(cl);
                    // requests held back by the output cap
                    d.answer(cl);
                }
                // the peer is gone while output is held back: nothing to read
                if (p.revents & (sys.POLL.HUP | sys.POLL.ERR) != 0 and cl.pending() > max_out) cl.dead = true;
            }
            d.server.reap();
            for (pfds.items[0..nl], 0..) |p, i| {
                if (p.revents & sys.POLL.IN != 0) d.server.accept(d.server.listeners.items[i], d.server.tcp_listeners.items[i]);
            }
        }
        d.db.sync();
    }

    fn retryListeners(d: *Daemon) void {
        var i: usize = 0;
        while (i < d.pending_listen.items.len) {
            const addr = d.pending_listen.items[i];
            if (d.server.listenTcp(addr)) {
                sys.eprint("vitals: now listening on {s}\n", .{addr});
                _ = d.pending_listen.swapRemove(i);
            } else |_| i += 1;
        }
    }

    fn tick(d: *Daemon, t: i64) !void {
        const t0 = sys.monoNs();
        d.sample.reset(d.reg.count(), t);
        try d.col.sample(&d.sample);
        if (d.plug) |*p| p.sample(&d.sample);
        if (d.jobs) |*j| j.tick(t, &d.col) catch |e| sys.eprint("vitals: jobs: {s}\n", .{@errorName(e)});
        // processes: while asked, every 2 s, or 4 s on hosts with many
        // processes (procs.nextPeriod; a scan reads a file or two per
        // process: ~5 ms for 600 processes)
        if (sys.monoNs() < d.procs_until_ns) {
            d.procs_w.add(d.cpuWatts());
            if (d.procs.due(sys.monoNs(), 100 * std.time.ns_per_ms)) d.procs.scan(sys.monoNs(), d.procs_w.take(d.cpuWatts()));
        }
        // nobody is asking any more: drop the kept /proc fds and old readings
        if (sys.monoNs() >= d.procs_until_ns and d.procs.last_ns != 0) {
            d.procs.reset();
            d.procs_w = .{};
        }
        try d.db.append(t, d.sample.vals.items);
        d.sample_ns_total += sys.monoNs() - t0;
        d.ticks += 1;
        if (d.pending_listen.items.len > 0 and sys.monoNs() - d.last_listen_try_ns >= 30 * std.time.ns_per_s) {
            d.last_listen_try_ns = sys.monoNs();
            d.retryListeners();
        }
        if (sys.monoNs() - d.last_info_ns > 60 * std.time.ns_per_s) {
            d.buildInfo() catch {};
            d.last_info_ns = sys.monoNs();
        }
        // live stream
        for (d.server.clients.items) |cl| {
            if (!cl.subscribed or cl.dead) continue;
            // a subscriber that stopped reading
            if (cl.pending() > max_out) {
                cl.dead = true;
                continue;
            }
            if (cl.dir_gen != d.reg.generation) {
                d.writeDirectory(&cl.out) catch {};
                cl.dir_gen = d.reg.generation;
            }
            d.writeLive(&cl.out) catch {};
            Server.flushClient(cl);
        }
        d.server.reap();
    }

    /// CPU package power for the Linux per-process energy estimate.
    fn cpuWatts(d: *Daemon) ?f64 {
        for ([_][]const u8{ "p.pkg", "p.apu.cpu" }) |name| {
            const id = d.reg.find(name) orelse continue;
            const v = d.sample.get(id);
            if (v == codec.MISSING) continue;
            return @as(f64, @floatFromInt(v)) / @as(f64, @floatFromInt(d.reg.get(id).scale));
        }
        return null;
    }

    /// Answer a process request. A cold start (nobody asked in the last
    /// 10 s) scans once and answers without rates (window=0); clients ask
    /// again a second later. The daemon never sleeps for a client.
    fn answerProcs(d: *Daemon, cl: *Client, payload: []const u8) !void {
        var r = codec.Reader.init(payload);
        const kraw = r.byte() catch 0;
        const n = r.int(u16) catch 20;
        var key: procs_mod.Key = @enumFromInt(kraw);
        if (kraw >= procs_mod.key_names.len or !d.procs.keys()[kraw]) key = .cpu;
        const now = sys.monoNs();
        if (key == .net) d.procs.wantNet(now);
        if (now >= d.procs_until_ns or d.procs.last_ns == 0) {
            d.procs.reset();
            d.procs_w = .{};
            d.procs.scan(now, d.cpuWatts());
        } else if (d.procs.due(now, 0)) {
            // a request before the next tick: fresh rates
            d.procs.scan(now, d.procs_w.take(d.cpuWatts()));
        }
        d.procs_until_ns = sys.monoNs() + 10 * std.time.ns_per_s;
        const args = if (std.mem.eql(u8, d.cfg.proc_args, "all")) true else if (std.mem.eql(u8, d.cfg.proc_args, "none")) false else !cl.tcp;
        const at = try proto.begin(&cl.out, @intFromEnum(proto.Resp.procs));
        try d.procs.write(&cl.out, .{ .key = key, .n = @max(n, 1), .args = args });
        proto.end(&cl.out, at);
    }

    fn writeDirectory(d: *Daemon, b: *codec.Buf) !void {
        const at = try proto.begin(b, @intFromEnum(proto.Resp.directory));
        try b.int(u32, d.reg.generation);
        try b.int(u16, @intCast(d.reg.count()));
        for (d.reg.list.items) |s| {
            try proto.str16(b, s.name);
            try b.int(u32, s.scale);
        }
        proto.end(b, at);
    }

    fn writeLive(d: *Daemon, b: *codec.Buf) !void {
        const at = try proto.begin(b, @intFromEnum(proto.Resp.live));
        try b.int(i64, d.sample.t);
        const vals = d.sample.vals.items;
        try b.int(u16, @intCast(vals.len));
        for (vals) |v| try b.int(i32, if (v == codec.MISSING) proto.NONE else proto.clamp32(v));
        proto.end(b, at);
    }

    fn readClient(d: *Daemon, cl: *Client) void {
        while (!cl.dead) {
            const before = cl.in.items.len;
            d.server.readInput(cl);
            d.answer(cl);
            // stop when the socket had nothing new or output is over the cap
            if (cl.in.items.len == before or cl.pending() > max_out) break;
        }
    }

    /// Answer buffered requests while the client's unread output allows.
    fn answer(d: *Daemon, cl: *Client) void {
        while (Server.nextFrame(cl)) |f| {
            d.handle(cl, f.ty, f.payload) catch |e| {
                d.sendError(cl, @errorName(e));
            };
            Server.consume(cl, f);
        }
        Server.flushClient(cl);
    }

    fn sendError(d: *Daemon, cl: *Client, msg: []const u8) void {
        _ = d;
        const at = proto.begin(&cl.out, @intFromEnum(proto.Resp.err)) catch return;
        cl.out.bytes(msg) catch return;
        proto.end(&cl.out, at);
    }

    fn handle(d: *Daemon, cl: *Client, ty: u8, payload: []const u8) !void {
        switch (@as(proto.Req, @enumFromInt(ty))) {
            .info => {
                const at = try proto.begin(&cl.out, @intFromEnum(proto.Resp.info));
                try cl.out.bytes(d.info.items());
                proto.end(&cl.out, at);
            },
            .subscribe => {
                cl.subscribed = true;
                try d.writeDirectory(&cl.out);
                cl.dir_gen = d.reg.generation;
                if (d.sample.t != 0) try d.writeLive(&cl.out);
            },
            .query => {
                var r = codec.Reader.init(payload);
                const start = try r.int(i64);
                const stop = try r.int(i64);
                const step = @max(try r.int(u32), 1);
                const n = try r.int(u16);
                var names: std.ArrayList([]const u8) = .empty;
                defer names.deinit(d.gpa);
                var i: usize = 0;
                while (i < n) : (i += 1) try names.append(d.gpa, try proto.readStr16(&r));
                try checkQuery(start, stop, step, names.items);
                var res = try d.db.query(names.items, start, stop, step);
                defer res.deinit();
                try proto.encodeResult(&cl.out, &res);
            },
            .jobs => {
                var r = codec.Reader.init(payload);
                const since = r.int(i64) catch 0;
                const at = try proto.begin(&cl.out, @intFromEnum(proto.Resp.jobs));
                if (d.jobs) |*j| try j.writeJson(&cl.out, since) else try cl.out.bytes("{\"live\":[],\"done\":[]}");
                proto.end(&cl.out, at);
            },
            .job_series => {
                var r = codec.Reader.init(payload);
                const key = try proto.readStr16(&r);
                const j = if (d.jobs) |*jj| jj else return error.NoJobs;
                var res = try j.series(key);
                defer res.deinit();
                try proto.encodeResult(&cl.out, &res);
            },
            .procs => try d.answerProcs(cl, payload),
            .sensors => {
                const at = try proto.begin(&cl.out, @intFromEnum(proto.Resp.sensors));
                var tb: [32]u8 = undefined;
                try cl.out.bytes(try std.fmt.bufPrint(&tb, "t={d}\n\n", .{d.sample.t}));
                try d.col.sensorList(&cl.out, &d.sample);
                proto.end(&cl.out, at);
            },
            _ => return error.UnknownRequest,
        }
    }
};

pub const checkQuery = proto.checkQuery;

test "checkQuery rejects extreme or oversized ranges" {
    const t = std.testing;
    const names = [_][]const u8{ "cpu", "mem.used" };
    try checkQuery(1_800_000_000, 1_800_003_600, 1, &names);
    // regression: stop - start overflowed i64 and stopped the daemon
    try t.expectError(error.BadRange, checkQuery(std.math.minInt(i64), std.math.maxInt(i64), 1, &names));
    try t.expectError(error.BadRange, checkQuery(std.math.minInt(i64), 0, std.math.maxInt(u32), &names));
    try t.expectError(error.BadRange, checkQuery(0, std.math.maxInt(i64), std.math.maxInt(u32), &names));
    try t.expectError(error.BadRange, checkQuery(5, 5, 1, &names));
    try t.expectError(error.BadRange, checkQuery(0, 200_001, 1, &names));
    try checkQuery(0, 200_000, 1, names[0..1]);
    // 80 series of 200 000 buckets would be a 256 MB answer
    var many: [80][]const u8 = undefined;
    @memset(&many, "x");
    try t.expectError(error.TooLarge, checkQuery(0, 200_000, 1, &many));
    try checkQuery(0, 3600, 1, &many);
}

pub fn main(gpa: Allocator, cfg: *config.Config) !void {
    installSignals();
    var d: Daemon = undefined;
    d.init(gpa, cfg) catch |e| {
        if (e == error.AlreadyRunning) sys.eprint("vitals: another daemon already uses {s}\n", .{cfg.data_dir});
        return e;
    };
    defer d.deinit();
    sys.eprint("vitals: daemon on {s}: {d} series, data in {s}, socket {s}\n", .{ d.host, d.reg.count(), cfg.data_dir, cfg.socket });
    try d.run();
    sys.eprint("vitals: stopping after {d} samples (avg {d} us/sample)\n", .{ d.ticks, if (d.ticks > 0) d.sample_ns_total / d.ticks / 1000 else 0 });
}

fn testPair() ![2]sys.Sock {
    return sys.sockPair() catch error.SocketPair;
}

test "idle clients are closed after 30 s and evicted when all slots are taken" {
    // regression: 64 idle connections locked every other client out
    const t = std.testing;
    sys.ignoreSigpipe();
    var s = Server{ .gpa = t.allocator };
    defer s.deinit();
    var peers: [max_clients + 2]sys.Sock = undefined;
    defer for (peers) |p| sys.sockClose(p);
    for (0..max_clients) |i| {
        const fds = try testPair();
        peers[i] = fds[1];
        try s.addClient(fds[0], true, 1000 + i);
    }
    // the TUI keeps its subscription however long it is quiet
    s.clients.items[0].subscribed = true;
    const sub_fd = s.clients.items[0].fd;
    const oldest_idle_fd = s.clients.items[1].fd;
    {
        const fds = try testPair();
        peers[max_clients] = fds[1];
        try s.addClient(fds[0], true, 5000);
    }
    try t.expectEqual(@as(usize, max_clients), s.clients.items.len);
    var have_sub = false;
    for (s.clients.items) |cl| {
        try t.expect(cl.fd != oldest_idle_fd);
        if (cl.fd == sub_fd) have_sub = true;
    }
    try t.expect(have_sub);
    // every slot subscribed: the newcomer is refused, nobody is evicted
    for (s.clients.items) |cl| cl.subscribed = true;
    {
        const fds = try testPair();
        peers[max_clients + 1] = fds[1];
        try t.expectError(error.Full, s.addClient(fds[0], true, 6000));
    }
    try t.expectEqual(@as(usize, max_clients), s.clients.items.len);
    // idle sweep: only clients without a subscription
    for (s.clients.items[1..]) |cl| cl.subscribed = false;
    s.sweepIdle(5000 + idle_ns - 1);
    s.reap();
    // left: the subscriber and the newest client (active at 5000)
    try t.expectEqual(@as(usize, 2), s.clients.items.len);
    s.sweepIdle(5000 + idle_ns);
    s.reap();
    try t.expectEqual(@as(usize, 1), s.clients.items.len);
    try t.expectEqual(sub_fd, s.clients.items[0].fd);
    s.sweepIdle(std.math.maxInt(u64));
    s.reap();
    try t.expectEqual(@as(usize, 1), s.clients.items.len);
}

test "a request of exactly 1 MiB is served, a larger one drops the client" {
    // regression: the buffered frame, header included, was compared to 1 MiB
    const t = std.testing;
    var s = Server{ .gpa = t.allocator };
    defer s.deinit();
    for ([_]u32{ max_req, max_req + 1 }) |len| {
        const fds = try testPair();
        defer sys.sockClose(fds[1]);
        setNonblock(fds[1]);
        try s.addClient(fds[0], false, 0);
        const cl = s.clients.items[s.clients.items.len - 1];
        const frame = try t.allocator.alloc(u8, 4 + len);
        defer t.allocator.free(frame);
        @memset(frame, 0);
        std.mem.writeInt(u32, frame[0..4], len, .little);
        frame[4] = 'i';
        var sent: usize = 0;
        var got: ?Server.Frame = null;
        while (!cl.dead and got == null) {
            if (sent < frame.len) {
                const n = sys.sockWriteRaw(fds[1], frame[sent..]);
                if (n > 0) sent += @intCast(n);
            }
            s.readInput(cl);
            got = Server.nextFrame(cl);
        }
        if (len == max_req) {
            try t.expect(!cl.dead);
            try t.expectEqual(@as(u8, 'i'), got.?.ty);
            try t.expectEqual(@as(usize, max_req - 1), got.?.payload.len);
            Server.consume(cl, got.?);
            try t.expectEqual(@as(usize, 0), cl.in.items.len);
        } else try t.expect(cl.dead);
    }
}

test "an answer over the 8 MiB backlog is delivered; requests wait until it drains" {
    // regression: an 8-16 MiB answer the socket could not take at once
    // dropped the client without an R or E frame
    const t = std.testing;
    sys.ignoreSigpipe();
    var s = Server{ .gpa = t.allocator };
    defer s.deinit();
    const fds = try testPair();
    defer sys.sockClose(fds[1]);
    try s.addClient(fds[0], false, 0);
    const cl = s.clients.items[0];
    // an 11 MB answer (65 535 one-letter names over 10 buckets) passes checkQuery
    var names: [65535][]const u8 = undefined;
    @memset(&names, "x");
    try checkQuery(0, 10, 1, &names);
    const answer_len: usize = 11 << 20;
    try cl.out.list.appendNTimes(t.allocator, 'R', answer_len);
    // a second request is already buffered
    try t.expectEqual(@as(isize, 5), sys.sockWriteRaw(fds[1], "\x01\x00\x00\x00i"));
    s.readInput(cl);
    Server.flushClient(cl);
    try t.expect(!cl.dead);
    try t.expect(cl.pending() > max_out);
    try t.expect(Server.nextFrame(cl) == null);
    // the client reads its answer; then the next request is answered
    setNonblock(fds[1]);
    var buf: [65536]u8 = undefined;
    var got: usize = 0;
    while (got < answer_len) {
        const n = sys.sockReadRaw(fds[1], &buf);
        if (n > 0) got += @intCast(n);
        Server.flushClient(cl);
        try t.expect(!cl.dead);
    }
    s.readInput(cl);
    try t.expectEqual(@as(u8, 'i'), Server.nextFrame(cl).?.ty);
    // past the hard cap (a client that never reads) it is dropped
    try cl.out.list.appendNTimes(t.allocator, 'L', max_out_hard + (4 << 20));
    Server.flushClient(cl);
    try t.expect(cl.dead);
}
