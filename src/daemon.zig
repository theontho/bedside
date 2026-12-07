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

pub fn installSignals() void {
    var act = std.mem.zeroes(c.Sigaction);
    act.handler = .{ .handler = onSignal };
    _ = c.sigaction(c.SIG.TERM, &act, null);
    _ = c.sigaction(c.SIG.INT, &act, null);
    var ign = std.mem.zeroes(c.Sigaction);
    ign.handler = .{ .handler = c.SIG.IGN };
    _ = c.sigaction(c.SIG.PIPE, &ign, null);
}

pub fn stopping() bool {
    return stop_flag.load(.acquire);
}

extern "c" fn flock(fd: c.fd_t, op: c_int) c_int;

const Client = struct {
    fd: c.fd_t,
    in: std.ArrayList(u8) = .empty,
    out: codec.Buf,
    subscribed: bool = false,
    dir_gen: u32 = std.math.maxInt(u32),
    tcp: bool,
    dead: bool = false,
};

const max_clients = 64;
const max_out = 8 << 20;

pub const Server = struct {
    gpa: Allocator,
    listeners: std.ArrayList(c.fd_t) = .empty,
    tcp_listeners: std.ArrayList(bool) = .empty,
    clients: std.ArrayList(*Client) = .empty,
    socket_path: []const u8 = "",

    pub fn listenUnix(s: *Server, path: []const u8) !void {
        // A stale socket from a crashed daemon: remove it if nobody answers.
        if (proto.connect(path)) |fd| {
            sys.close(fd);
            return error.AlreadyRunning;
        } else |_| {}
        var pb: [512]u8 = undefined;
        sys.unlink(try sys.z(&pb, path));
        if (std.mem.lastIndexOfScalar(u8, path, '/')) |slash| try sys.mkdirp(path[0..slash]);
        const sa = try proto.unixAddr(path);
        const fd = c.socket(c.AF.UNIX, c.SOCK.STREAM, 0);
        if (fd < 0) return error.Socket;
        errdefer sys.close(fd);
        if (c.bind(fd, @ptrCast(&sa), @sizeOf(c.sockaddr.un)) != 0) return error.Bind;
        _ = c.chmod((try sys.z(&pb, path)).ptr, 0o600);
        if (c.listen(fd, 16) != 0) return error.Listen;
        try s.addListener(fd, false);
        s.socket_path = path;
    }

    pub fn listenTcp(s: *Server, addr: []const u8) !void {
        var host = addr;
        var port: []const u8 = "7777";
        if (std.mem.lastIndexOfScalar(u8, addr, ':')) |colon| {
            host = addr[0..colon];
            port = addr[colon + 1 ..];
        }
        host = std.mem.trim(u8, host, "[]");
        var hb: [256]u8 = undefined;
        var pb: [16]u8 = undefined;
        var hints = std.mem.zeroes(c.addrinfo);
        hints.socktype = c.SOCK.STREAM;
        hints.flags = .{ .PASSIVE = true, .NUMERICHOST = true };
        var res: ?*c.addrinfo = null;
        if (@intFromEnum(c.getaddrinfo((try sys.z(&hb, host)).ptr, (try sys.z(&pb, port)).ptr, &hints, &res)) != 0) return error.Resolve;
        defer c.freeaddrinfo(res.?);
        const ai = res.?;
        const fd = c.socket(@intCast(ai.family), c.SOCK.STREAM, 0);
        if (fd < 0) return error.Socket;
        errdefer sys.close(fd);
        const one: c_int = 1;
        _ = c.setsockopt(fd, c.SOL.SOCKET, c.SO.REUSEADDR, @ptrCast(&one), @sizeOf(c_int));
        if (c.bind(fd, ai.addr.?, ai.addrlen) != 0) return error.Bind;
        if (c.listen(fd, 16) != 0) return error.Listen;
        try s.addListener(fd, true);
    }

    fn addListener(s: *Server, fd: c.fd_t, tcp: bool) !void {
        _ = c.fcntl(fd, c.F.SETFD, @as(c_int, c.FD_CLOEXEC));
        setNonblock(fd);
        try s.listeners.append(s.gpa, fd);
        try s.tcp_listeners.append(s.gpa, tcp);
    }

    pub fn deinit(s: *Server) void {
        for (s.listeners.items) |fd| sys.close(fd);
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
        sys.close(cl.fd);
        cl.in.deinit(s.gpa);
        cl.out.deinit();
        s.gpa.destroy(cl);
    }

    fn accept(s: *Server, lfd: c.fd_t, tcp: bool) void {
        while (true) {
            const fd = c.accept(lfd, null, null);
            if (fd < 0) return;
            if (s.clients.items.len >= max_clients) {
                sys.close(fd);
                continue;
            }
            _ = c.fcntl(fd, c.F.SETFD, @as(c_int, c.FD_CLOEXEC));
            setNonblock(fd);
            const cl = s.gpa.create(Client) catch {
                sys.close(fd);
                return;
            };
            cl.* = .{ .fd = fd, .out = codec.Buf.init(s.gpa), .tcp = tcp };
            s.clients.append(s.gpa, cl) catch {
                s.freeClient(cl);
                return;
            };
        }
    }

    fn flushClient(cl: *Client) void {
        while (cl.out.len() > 0) {
            const n = c.write(cl.fd, cl.out.items().ptr, cl.out.len());
            if (n < 0) {
                const e = sys.errnoValue();
                if (e == .AGAIN or e == .INTR) break;
                cl.dead = true;
                return;
            }
            const k: usize = @intCast(n);
            const rest = cl.out.len() - k;
            std.mem.copyForwards(u8, cl.out.items()[0..rest], cl.out.items()[k..]);
            cl.out.list.items.len = rest;
        }
        if (cl.out.len() > max_out) cl.dead = true;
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

fn setNonblock(fd: c.fd_t) void {
    const fl = c.fcntl(fd, c.F.GETFL);
    _ = c.fcntl(fd, c.F.SETFL, fl | @as(c_int, @bitCast(c.O{ .NONBLOCK = true })));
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
    lock_fd: c.fd_t = -1,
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
        if (flock(d.lock_fd, std.posix.LOCK.EX | std.posix.LOCK.NB) != 0) return error.AlreadyRunning;
        d.db = try dbm.Db.init(gpa, cfg.data_dir, cfg.tiers, &d.reg);
        d.db.sync_every_ns = @as(u64, cfg.fsync_seconds) * std.time.ns_per_s;
        d.col = try collect.Collector.init(gpa, &d.reg);
        if (cfg.plug.url.len > 0) d.plug = plug_mod.Plug.init(gpa, cfg.plug, &d.reg) catch null;
        if (sys.is_linux and cfg.jobs) d.jobs = try jobs_mod.Tracker.init(gpa, cfg, &d.col);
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
        if (d.lock_fd >= 0) sys.close(d.lock_fd);
    }

    fn buildInfo(d: *Daemon) !void {
        d.info.clear();
        var tmp: [512]u8 = undefined;
        try d.info.bytes(try std.fmt.bufPrint(&tmp, "host={s}\nversion={s}\nproto={d}\ninterval={d}\nsource=daemon\n", .{ d.host, version_string, proto.version, d.cfg.interval }));
        try d.col.info(&d.info);
        if (d.cfg.price_per_kwh) |p| try d.info.bytes(try std.fmt.bufPrint(&tmp, "price_per_kwh={d}\ncurrency={s}\n", .{ p, d.cfg.currency }));
        try d.info.bytes(try std.fmt.bufPrint(&tmp, "baseline_watts={d}\npsu_efficiency={d}\n", .{ d.cfg.baseline_watts, d.cfg.psu_efficiency }));
        if (d.jobs != null) try d.info.bytes("jobs=1\n");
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
        var pfds: std.ArrayList(c.pollfd) = .empty;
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
            for (d.server.listeners.items) |fd| try pfds.append(d.gpa, .{ .fd = fd, .events = c.POLL.IN, .revents = 0 });
            for (d.server.clients.items) |cl| {
                var ev: i16 = c.POLL.IN;
                if (cl.out.len() > 0) ev |= c.POLL.OUT;
                try pfds.append(d.gpa, .{ .fd = cl.fd, .events = ev, .revents = 0 });
            }
            const ms: c_int = @intCast(@min(@divFloor(wait_ns, std.time.ns_per_ms) + 1, 1000));
            const n = c.poll(pfds.items.ptr, @intCast(pfds.items.len), ms);
            if (n <= 0) continue;
            const nl = d.server.listeners.items.len;
            for (pfds.items[0..nl], 0..) |p, i| {
                if (p.revents & c.POLL.IN != 0) d.server.accept(p.fd, d.server.tcp_listeners.items[i]);
            }
            const ncl = pfds.items.len - nl;
            for (pfds.items[nl..][0..ncl], 0..) |p, i| {
                const cl = d.server.clients.items[i];
                if (p.revents & (c.POLL.IN | c.POLL.HUP | c.POLL.ERR) != 0) d.readClient(cl);
                if (p.revents & c.POLL.OUT != 0) Server.flushClient(cl);
            }
            d.server.reap();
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
        // processes: every tick while asked, but at most every 2 s (a scan
        // reads a few files per process: ~5 ms for 600 processes)
        if (sys.monoNs() < d.procs_until_ns and sys.monoNs() -| d.procs.last_ns >= procs_period - 100 * std.time.ns_per_ms) d.procs.scan(sys.monoNs(), d.cpuWatts());
        // nobody is asking any more: drop the kept /proc fds and old readings
        if (sys.monoNs() >= d.procs_until_ns and d.procs.last_ns != 0) d.procs.reset();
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
            if (cl.dir_gen != d.reg.generation) {
                d.writeDirectory(&cl.out) catch {};
                cl.dir_gen = d.reg.generation;
            }
            d.writeLive(&cl.out) catch {};
            Server.flushClient(cl);
        }
        d.server.reap();
    }

    const procs_period = 2 * std.time.ns_per_s;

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
            d.procs.scan(now, d.cpuWatts());
        } else if (now -| d.procs.last_ns >= procs_period) {
            // a second request before the next tick: fresh rates
            d.procs.scan(now, d.cpuWatts());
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
        var buf: [16384]u8 = undefined;
        while (true) {
            const n = c.read(cl.fd, &buf, buf.len);
            if (n == 0) {
                cl.dead = true;
                return;
            }
            if (n < 0) {
                const e = sys.errnoValue();
                if (e == .AGAIN or e == .INTR) break;
                cl.dead = true;
                return;
            }
            cl.in.appendSlice(d.gpa, buf[0..@intCast(n)]) catch {
                cl.dead = true;
                return;
            };
            if (cl.in.items.len > 1 << 20) {
                cl.dead = true;
                return;
            }
        }
        var start: usize = 0;
        while (cl.in.items.len - start >= 4) {
            const len = std.mem.readInt(u32, cl.in.items[start..][0..4], .little);
            if (len == 0 or len > 1 << 20) {
                cl.dead = true;
                return;
            }
            if (cl.in.items.len - start < 4 + len) break;
            const ty = cl.in.items[start + 4];
            const payload = cl.in.items[start + 5 .. start + 4 + len];
            d.handle(cl, ty, payload) catch |e| {
                d.sendError(cl, @errorName(e));
            };
            start += 4 + len;
        }
        const rest = cl.in.items.len - start;
        std.mem.copyForwards(u8, cl.in.items[0..rest], cl.in.items[start..]);
        cl.in.items.len = rest;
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

/// Validate a client's query before any arithmetic on it. Every field comes
/// from the socket or the TCP port, so extreme times must not overflow, and
/// the answer must fit in one frame rather than allocate without bound.
pub fn checkQuery(start: i64, stop: i64, step: u32, names: []const []const u8) !void {
    if (!sys.saneTime(start) or !sys.saneTime(stop) or stop <= start) return error.BadRange;
    const span: u64 = @intCast(stop - start);
    if (span / @max(step, 1) > 200_000) return error.BadRange;
    const nb = std.math.divCeil(u64, span, @max(step, 1)) catch unreachable;
    // 'R' frame: type, start, step, nb, tier, count, then per series its
    // name, scale and 16 bytes per bucket
    var size: u64 = 1 + 8 + 4 + 4 + 2 + 3 + 2;
    for (names) |nm| size += 2 + nm.len + 4 + nb * 16;
    if (size > proto.max_frame) return error.TooLarge;
}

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
