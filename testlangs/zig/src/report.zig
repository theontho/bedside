//! `vitals summary`, `vitals jobs` and `vitals export`.
//!
//! Data comes from the daemon (local socket, or `--host` name/address), which
//! includes the open hour; without a daemon the local chunk files are read
//! directly (the last, unsealed hour is then missing).
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const proto = @import("proto.zig");
const store = @import("store.zig");
const series = @import("series.zig");
const config = @import("config.zig");
const energy = @import("energy.zig");
const jobs_mod = @import("jobs.zig");
const Allocator = std.mem.Allocator;

/// Max buckets per series fetched for statistics (percentiles use bucket
/// averages, so they are exact while one bucket holds one sample).
const max_buckets = 50_000;

pub const Source = struct {
    gpa: Allocator,
    arena: std.heap.ArenaAllocator,
    cfg: *config.Config,
    conn: ?proto.Conn = null,
    info_text: []const u8 = "",
    names: [][]const u8 = &.{},
    interval: u32 = 1,
    label: []const u8 = "",

    pub fn open(gpa: Allocator, cfg: *config.Config, host_arg: ?[]const u8) !Source {
        var s = Source{ .gpa = gpa, .arena = std.heap.ArenaAllocator.init(gpa), .cfg = cfg };
        errdefer s.arena.deinit();
        const a = s.arena.allocator();
        var addr: []const u8 = cfg.socket;
        if (host_arg) |h| {
            addr = h;
            for (cfg.hosts) |ho| if (std.mem.eql(u8, ho.name, h)) {
                addr = ho.addr;
            };
        }
        if (proto.connect(addr)) |fd| {
            s.conn = .{ .fd = fd, .gpa = gpa };
            var b = codec.Buf.init(gpa);
            defer b.deinit();
            var at = try proto.begin(&b, 'i');
            proto.end(&b, at);
            at = try proto.begin(&b, 's');
            proto.end(&b, at);
            try s.conn.?.send(b.items());
            s.info_text = try s.conn.?.await(a, .info, 5000);
            const dir = try s.conn.?.await(a, .directory, 5000);
            // close and reconnect without the live subscription
            s.conn.?.deinit();
            s.conn = .{ .fd = try proto.connect(addr), .gpa = gpa };
            var r = codec.Reader.init(dir);
            _ = try r.int(u32);
            const n = try r.int(u16);
            s.names = try a.alloc([]const u8, n);
            for (s.names) |*nm| {
                nm.* = try a.dupe(u8, try proto.readStr16(&r));
                _ = try r.int(u32);
            }
            s.interval = remoteInterval(s.num("interval"));
            s.label = s.get("host") orelse addr;
        } else |_| {
            if (host_arg != null) {
                sys.eprint("vitals: cannot connect to {s}\n", .{addr});
                return error.Connect;
            }
            s.names = try localNames(a, cfg.data_dir);
            s.interval = cfg.interval;
            var hb: [256]u8 = undefined;
            s.label = try std.fmt.allocPrint(a, "{s} (files; open hour not included)", .{sys.hostname(&hb)});
            var ib = codec.Buf.init(a);
            var tmp: [256]u8 = undefined;
            try ib.bytes(try std.fmt.bufPrint(&tmp, "baseline_watts={d}\npsu_efficiency={d}\ncurrency={s}\n", .{ cfg.baseline_watts, cfg.psu_efficiency, cfg.currency }));
            if (cfg.price_per_kwh) |p| try ib.bytes(try std.fmt.bufPrint(&tmp, "price_per_kwh={d}\n", .{p}));
            s.info_text = ib.items();
        }
        return s;
    }

    pub fn deinit(s: *Source) void {
        if (s.conn) |*cn| cn.deinit();
        s.arena.deinit();
    }

    pub fn get(s: *const Source, key: []const u8) ?[]const u8 {
        var it = std.mem.splitScalar(u8, s.info_text, '\n');
        while (it.next()) |line| {
            const eq = std.mem.indexOfScalar(u8, line, '=') orelse continue;
            if (std.mem.eql(u8, line[0..eq], key)) return line[eq + 1 ..];
        }
        return null;
    }

    pub fn num(s: *const Source, key: []const u8) ?f64 {
        return std.fmt.parseFloat(f64, s.get(key) orelse return null) catch null;
    }

    pub fn params(s: *const Source) energy.Params {
        return .{ .baseline_watts = s.num("baseline_watts") orelse 30, .psu_efficiency = s.num("psu_efficiency") orelse 0.9 };
    }

    /// Query buckets; the frame lives in `a`.
    pub fn query(s: *Source, a: Allocator, names: []const []const u8, start: i64, end: i64, step: u32) !proto.RFrame {
        if (s.conn) |*cn| {
            var b = codec.Buf.init(s.gpa);
            defer b.deinit();
            try proto.encodeQuery(&b, start, end, step, names);
            try cn.send(b.items());
            const payload = try cn.await(a, .result, 60_000);
            const f = try proto.decodeResult(a, payload);
            // callers index series by position: a daemon must answer every name
            if (f.series.len != names.len) return error.Corrupt;
            return f;
        }
        // the daemon's limits: a huge --since must not allocate gigabytes
        try proto.checkQuery(start, end, step, names);
        const tier = store.pickTier(&s.cfg.tiers, start, step, sys.now());
        var res = try store.newResult(s.gpa, names, start, end, step, tier.name);
        defer res.deinit();
        try store.queryFiles(s.gpa, s.cfg.data_dir, tier, &res);
        return toFrame(a, &res);
    }

    pub fn jobsJson(s: *Source, a: Allocator, since: i64) ![]const u8 {
        if (s.conn) |*cn| {
            var b: [13]u8 = undefined;
            std.mem.writeInt(u32, b[0..4], 9, .little);
            b[4] = 'j';
            std.mem.writeInt(i64, b[5..13], since, .little);
            try cn.send(&b);
            return cn.await(a, .jobs, 30_000);
        }
        var out = codec.Buf.init(a);
        try out.bytes("{\"live\":[],\"done\":[");
        var pb: [1024]u8 = undefined;
        try jobs_mod.appendSummaries(a, try std.fmt.bufPrint(&pb, "{s}/jobs", .{s.cfg.data_dir}), since, &out);
        try out.bytes("]}");
        return out.items();
    }
};

fn toFrame(a: Allocator, res: *const store.Result) !proto.RFrame {
    const f = proto.RFrame{ .start = res.start, .step = res.step, .nb = @intCast(res.nb), .tier = try a.dupe(u8, res.tier), .series = try a.alloc(proto.RSeries, res.series.len) };
    for (res.series, f.series) |sr, *fs| {
        fs.* = .{ .name = try a.dupe(u8, sr.name), .scale = if (sr.scale == 0) 1 else sr.scale, .b = try a.alloc(proto.Bucket, res.nb) };
        for (sr.aggs, fs.b) |ag, *bk| {
            if (ag.n == 0) {
                bk.* = .{ .n = 0, .min = proto.NONE, .avg = proto.NONE, .max = proto.NONE };
            } else {
                bk.* = .{ .n = @intCast(@min(ag.n, std.math.maxInt(i32))), .min = proto.clamp32(ag.min), .avg = proto.clamp32(sys.satI64(@round(ag.sum / @as(f64, @floatFromInt(ag.n))))), .max = proto.clamp32(ag.max) };
            }
        }
    }
    return f;
}

/// Series names from the newest raw chunks (no daemon running).
fn localNames(a: Allocator, root: []const u8) ![][]const u8 {
    var db: [1024]u8 = undefined;
    const dir = store.tierDir(&db, root, "raw");
    const starts = try store.listChunks(a, dir);
    var list: std.ArrayList([]const u8) = .empty;
    var i = starts.len;
    var seen: usize = 0;
    while (i > 0 and seen < 3) : (seen += 1) {
        i -= 1;
        const data = store.readChunk(a, dir, starts[i]) catch continue;
        var cr = store.ChunkReader.open(data) catch continue;
        while (cr.next() catch null) |e| {
            var dup = false;
            for (list.items) |n| dup = dup or std.mem.eql(u8, n, e.name);
            if (!dup) try list.append(a, try a.dupe(u8, e.name));
        }
    }
    return list.toOwnedSlice(a);
}

/// The daemon's sampling interval, clamped to 1 s .. 1 day: 0 divided by
/// zero in `summary`, and a huge value panicked the float-to-int cast.
fn remoteInterval(v: ?f64) u32 {
    return @intCast(@max(1, sys.clampUsize(v orelse 1, 86400)));
}

test "remoteInterval" {
    try std.testing.expectEqual(@as(u32, 1), remoteInterval(null));
    try std.testing.expectEqual(@as(u32, 1), remoteInterval(0));
    try std.testing.expectEqual(@as(u32, 1), remoteInterval(-5));
    try std.testing.expectEqual(@as(u32, 1), remoteInterval(std.math.nan(f64)));
    try std.testing.expectEqual(@as(u32, 86400), remoteInterval(1e30));
    try std.testing.expectEqual(@as(u32, 86400), remoteInterval(std.math.inf(f64)));
    try std.testing.expectEqual(@as(u32, 2), remoteInterval(2));
}

fn real(v: i32, scale: u32) f64 {
    return @as(f64, @floatFromInt(v)) / @as(f64, @floatFromInt(@max(scale, 1)));
}

fn pickStep(interval: u32, span: i64, cap: usize) u32 {
    const per: i64 = @divFloor(span +| @as(i64, @intCast(cap)) - 1, @as(i64, @intCast(cap)));
    // at most a year per bucket (a span of thousands of years is not data)
    var step: u32 = @intCast(std.math.clamp(per, interval, 365 * 86400));
    // round to a whole multiple of the interval (and of a minute past an hour)
    if (step > 60) step = (step + 59) / 60 * 60 else step = (step + interval - 1) / interval * interval;
    return step;
}

fn fmtTime(buf: []u8, t: i64) []const u8 {
    const tm = sys.localTm(t);
    return std.fmt.bufPrint(buf, "{d:0>4}-{d:0>2}-{d:0>2} {d:0>2}:{d:0>2}", .{ @as(u32, @intCast(tm.year + 1900)), @as(u32, @intCast(tm.mon + 1)), @as(u32, @intCast(tm.mday)), @as(u32, @intCast(tm.hour)), @as(u32, @intCast(tm.min)) }) catch "?";
}

fn parseSince(args_since: ?[]const u8, default: []const u8) !i64 {
    const txt = args_since orelse default;
    if (sys.parseTime(txt, sys.now())) |t| return t;
    const d = sys.parseDuration(txt) orelse {
        sys.eprint("vitals: bad --since '{s}' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n", .{txt});
        return error.BadArgs;
    };
    return sys.now() - d;
}

fn jsonNum(out: *sys.Out, v: ?f64) void {
    if (v) |x| {
        if (std.math.isFinite(x)) out.float(x, 3) else out.write("null");
    } else out.write("null");
}

fn jsonStr(out: *sys.Out, s: []const u8) void {
    var b = codec.Buf.init(std.heap.page_allocator);
    defer b.deinit();
    jobs_mod.jsonStr(&b, s) catch return;
    out.write(b.items());
}

// ---------------------------------------------------------------- summary

const Stats = struct {
    name: []const u8,
    unit: []const u8,
    avg: f64,
    p5: f64,
    p50: f64,
    p95: f64,
    max: f64,
    thr: ?f64,
    above: ?f64, // % of time above thr
};

fn computeStats(gpa: Allocator, s: *const proto.RSeries, interval: u32) !?Stats {
    var vals: std.ArrayList(f64) = .empty;
    defer vals.deinit(gpa);
    var sum: f64 = 0;
    var n: f64 = 0;
    var mx: f64 = -std.math.inf(f64);
    const thr = series.defaultThreshold(s.name);
    var above: f64 = 0;
    for (s.b) |bk| {
        if (bk.n <= 0) continue;
        const v = real(bk.avg, s.scale);
        const w: f64 = @floatFromInt(bk.n);
        try vals.append(gpa, v);
        sum += v * w;
        n += w;
        mx = @max(mx, real(bk.max, s.scale));
        if (thr) |t| if (v > t) {
            above += w;
        };
    }
    _ = interval;
    if (vals.items.len == 0) return null;
    std.mem.sort(f64, vals.items, {}, std.sort.asc(f64));
    const q = struct {
        fn f(v: []const f64, p: f64) f64 {
            const idx: usize = @intFromFloat(@round(p * @as(f64, @floatFromInt(v.len - 1))));
            return v[idx];
        }
    }.f;
    return .{
        .name = s.name,
        .unit = series.unitSuffix(series.unitOf(s.name)),
        .avg = sum / n,
        .p5 = q(vals.items, 0.05),
        .p50 = q(vals.items, 0.5),
        .p95 = q(vals.items, 0.95),
        .max = mx,
        .thr = thr,
        .above = if (thr != null) 100 * above / n else null,
    };
}

fn summaryWanted(name: []const u8) bool {
    if (std.mem.startsWith(u8, name, "c.")) return false; // per-core: see cpu
    return true;
}

const EnergyStats = struct {
    kwh: f64 = 0,
    covered_s: f64 = 0,
    avg_w: f64 = 0,
    idle_w: ?f64 = null,
    method: ?energy.Method = null,
};

fn computeEnergy(gpa: Allocator, src: *Source, a: Allocator, start: i64, end: i64, step: u32) !EnergyStats {
    var inputs: std.ArrayList([]const u8) = .empty;
    defer inputs.deinit(gpa);
    try energy.inputs(src.names, &inputs, gpa);
    var es = EnergyStats{};
    if (inputs.items.len == 0) return es;
    const f = try src.query(a, inputs.items, start, end, step);
    var ws: std.ArrayList(f64) = .empty;
    defer ws.deinit(gpa);
    const Look = struct {
        f: *const proto.RFrame,
        i: usize,
        pub fn get(l: @This(), name: []const u8) ?f64 {
            const s = l.f.find(name) orelse return null;
            const bk = s.b[l.i];
            if (bk.n <= 0) return null;
            return real(bk.avg, s.scale);
        }
    };
    const p = src.params();
    var j: f64 = 0;
    for (0..f.nb) |i| {
        // samples in this bucket: the most-covered input
        var n: i32 = 0;
        for (f.series) |s| n = @max(n, s.b[i].n);
        if (n <= 0) continue;
        const wl = energy.wall(Look{ .f = &f, .i = i }, src.names, p) orelse continue;
        es.method = wl.method;
        const secs = @as(f64, @floatFromInt(n)) * @as(f64, @floatFromInt(src.interval));
        // rollup buckets count samples of the underlying interval
        const covered = @min(secs, @as(f64, @floatFromInt(step)));
        j += wl.w * covered;
        es.covered_s += covered;
        try ws.append(gpa, wl.w);
    }
    es.kwh = j / 3.6e6;
    if (es.covered_s > 0) es.avg_w = j / es.covered_s;
    if (ws.items.len > 0) {
        std.mem.sort(f64, ws.items, {}, std.sort.asc(f64));
        es.idle_w = ws.items[@intFromFloat(@round(0.05 * @as(f64, @floatFromInt(ws.items.len - 1))))];
    }
    return es;
}

pub fn summary(gpa: Allocator, cfg: *config.Config, host: ?[]const u8, since_arg: ?[]const u8, as_json: bool) !void {
    var src = try Source.open(gpa, cfg, host);
    defer src.deinit();
    const now = sys.now();
    const start_raw = try parseSince(since_arg, "7d");
    const span = now - start_raw;
    const step = pickStep(src.interval, span, max_buckets);
    const start = start_raw - @mod(start_raw, step);
    var stats: std.ArrayList(Stats) = .empty;
    defer stats.deinit(gpa);
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    var tier: []const u8 = "";
    var coverage: f64 = 0;
    for (src.names) |name| {
        if (!summaryWanted(name)) continue;
        _ = arena.reset(.retain_capacity);
        const f = try src.query(arena.allocator(), &.{name}, start, now, step);
        tier = try src.arena.allocator().dupe(u8, f.tier);
        if (std.mem.eql(u8, name, "cpu")) {
            var n: f64 = 0;
            for (f.series[0].b) |bk| if (bk.n > 0) {
                n += @floatFromInt(bk.n);
            };
            const per_bucket = @as(f64, @floatFromInt(step)) / @as(f64, @floatFromInt(src.interval));
            const rollup_n = !std.mem.eql(u8, f.tier, "raw");
            _ = rollup_n;
            coverage = 100 * n / (per_bucket * @as(f64, @floatFromInt(f.nb)));
        }
        const st = try computeStats(gpa, &f.series[0], src.interval) orelse continue;
        var copy = st;
        copy.name = try src.arena.allocator().dupe(u8, st.name);
        try stats.append(gpa, copy);
    }
    _ = arena.reset(.retain_capacity);
    const es = try computeEnergy(gpa, &src, arena.allocator(), start, now, step);
    const price = src.num("price_per_kwh");
    const cur = src.get("currency") orelse "$";
    var out = sys.Out{};
    defer out.flush();
    var t1: [32]u8 = undefined;
    var t2: [32]u8 = undefined;
    if (as_json) {
        out.write("{\"host\":");
        jsonStr(&out, src.label);
        out.print(",\"start\":{d},\"end\":{d},\"step\":{d},\"tier\":", .{ start, now, step });
        jsonStr(&out, tier);
        out.write(",\"coverage_pct\":");
        jsonNum(&out, coverage);
        out.write(",\"series\":[");
        for (stats.items, 0..) |s, i| {
            if (i > 0) out.write(",");
            out.write("{\"name\":");
            jsonStr(&out, s.name);
            out.write(",\"unit\":");
            jsonStr(&out, s.unit);
            inline for (.{ "avg", "p5", "p50", "p95", "max" }) |k| {
                out.write(",\"" ++ k ++ "\":");
                jsonNum(&out, @field(s, k));
            }
            out.write(",\"threshold\":");
            jsonNum(&out, s.thr);
            out.write(",\"above_pct\":");
            jsonNum(&out, s.above);
            out.write("}");
        }
        out.write("],\"energy\":{\"kwh\":");
        jsonNum(&out, es.kwh);
        out.write(",\"avg_w\":");
        jsonNum(&out, es.avg_w);
        out.write(",\"covered_s\":");
        jsonNum(&out, es.covered_s);
        out.write(",\"cost\":");
        jsonNum(&out, if (price) |p| es.kwh * p else null);
        out.write(",\"currency\":");
        jsonStr(&out, cur);
        out.write(",\"idle_w\":");
        jsonNum(&out, es.idle_w);
        out.write(",\"idle_kwh_year\":");
        jsonNum(&out, if (es.idle_w) |w| w * 8.766 else null);
        out.write(",\"idle_cost_year\":");
        jsonNum(&out, if (es.idle_w != null and price != null) es.idle_w.? * 8.766 * price.? else null);
        out.write(",\"method\":");
        jsonStr(&out, if (es.method) |m| @tagName(m) else "none");
        out.write("}}\n");
        return;
    }
    out.print("{s}  ·  {s} → {s}  ·  coverage {d:.1}%  ·  {s} tier, {d}s buckets\n\n", .{ src.label, fmtTime(&t1, start), fmtTime(&t2, now), coverage, tier, step });
    out.print("{s:<18} {s:>6} {s:>9} {s:>9} {s:>9} {s:>9} {s:>9}  {s}\n", .{ "series", "unit", "avg", "p5", "p50", "p95", "max", "time above" });
    for (stats.items) |s| {
        var ab: [48]u8 = undefined;
        const above: []const u8 = if (s.above) |p| (std.fmt.bufPrint(&ab, "{d:>5.1}% >{d}", .{ p, s.thr.? }) catch "") else "";
        out.print("{s:<18} {s:>6} {d:>9.1} {d:>9.1} {d:>9.1} {d:>9.1} {d:>9.1}  {s}\n", .{ s.name, s.unit, s.avg, s.p5, s.p50, s.p95, s.max, above });
    }
    out.write("\n");
    if (es.method) |m| {
        out.print("energy   {d:.2} kWh over {d:.1} h  ·  avg {d:.0} W  ·  {s}\n", .{ es.kwh, es.covered_s / 3600, es.avg_w, energy.methodText(m) });
        if (price) |p| out.print("cost     {s}{d:.2} at {s}{d}/kWh\n", .{ cur, es.kwh * p, cur, p });
        if (es.idle_w) |w| {
            out.print("idle     floor (p5) {d:.0} W  ·  {d:.0} kWh/year", .{ w, w * 8.766 });
            if (price) |p| out.print("  ·  {s}{d:.0}/year", .{ cur, w * 8.766 * p });
            out.write("\n");
        }
    } else out.write("energy   no power series recorded\n");
}

// ---------------------------------------------------------------- jobs

const JobRow = struct {
    key: []const u8,
    count: usize = 0,
    live: usize = 0,
    wall: f64 = 0,
    res_core_s: f64 = 0,
    used_core_s: f64 = 0,
    p95_max: f64 = 0,
    mem_peak: f64 = 0,
    res_mem: f64 = 0,
    vram_peak: f64 = 0,
    gpu_s: f64 = 0,
    wh: f64 = 0,
    last_end: f64 = 0,
};

/// Group the daemon's `J` reply into rows. The reply comes from the socket
/// or the network: anything but an object is `Corrupt`.
fn jobRows(a: Allocator, text: []const u8, key_field: ?[]const u8) !std.ArrayList(JobRow) {
    const v = std.json.parseFromSliceLeaky(std.json.Value, a, text, .{}) catch return error.Corrupt;
    if (v != .object) return error.Corrupt;
    var rows: std.ArrayList(JobRow) = .empty;
    for ([_][]const u8{ "live", "done" }) |part| {
        const arr = v.object.get(part) orelse continue;
        if (arr != .array) continue;
        for (arr.array.items) |o| {
            if (o != .object) continue;
            const m = o.object;
            const key = if (key_field) |k| jstr(m.get(k)) else jstr(m.get("lease"));
            var row: ?*JobRow = null;
            if (key_field != null) for (rows.items) |*r| if (std.mem.eql(u8, r.key, key)) {
                row = r;
            };
            if (row == null) {
                try rows.append(a, .{ .key = if (key_field == null and jstr(m.get("label")).len > 0) jstr(m.get("label")) else key });
                row = &rows.items[rows.items.len - 1];
            }
            const r = row.?;
            const wall = jnum(m.get("wall"));
            r.count += 1;
            if (std.mem.eql(u8, part, "live")) r.live += 1;
            r.wall += wall;
            r.res_core_s += jnum(m.get("res_cores")) * wall;
            r.used_core_s += jnum(m.get("cores_avg")) * wall;
            r.p95_max = @max(r.p95_max, jnum(m.get("cores_p95")));
            r.mem_peak = @max(r.mem_peak, jnum(m.get("mem_peak")));
            r.res_mem = @max(r.res_mem, jnum(m.get("res_mem")));
            r.vram_peak = @max(r.vram_peak, jnum(m.get("vram_peak")));
            r.gpu_s += jnum(m.get("gpu_active_s"));
            r.wh += jnum(m.get("e_wh"));
            r.last_end = @max(r.last_end, if (m.get("end") != null) jnum(m.get("end")) else @as(f64, @floatFromInt(sys.now())));
        }
    }
    return rows;
}

pub fn jobs(gpa: Allocator, cfg: *config.Config, host: ?[]const u8, since_arg: ?[]const u8, by: ?[]const u8, as_json: bool) !void {
    var src = try Source.open(gpa, cfg, host);
    defer src.deinit();
    const since = try parseSince(since_arg, "7d");
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const a = arena.allocator();
    const text = try src.jobsJson(a, since);
    var out = sys.Out{};
    defer out.flush();
    if (as_json and by == null) {
        out.write(text);
        out.write("\n");
        return;
    }
    const key_field: ?[]const u8 = if (by) |b| (if (std.mem.eql(u8, b, "label") or std.mem.eql(u8, b, "as") or std.mem.eql(u8, b, "repo")) b else if (std.mem.eql(u8, b, "agent") or std.mem.eql(u8, b, "requester")) "as" else {
        sys.eprint("vitals: --by takes label, as (requester) or repo\n", .{});
        return error.BadArgs;
    }) else null;
    const rows = try jobRows(a, text, key_field);
    std.mem.sort(JobRow, rows.items, {}, struct {
        fn lt(_: void, x: JobRow, y: JobRow) bool {
            return x.wh > y.wh;
        }
    }.lt);
    const price = src.num("price_per_kwh");
    const cur = src.get("currency") orelse "$";
    if (as_json) {
        out.write("[");
        for (rows.items, 0..) |r, i| {
            if (i > 0) out.write(",");
            out.write("{\"key\":");
            jsonStr(&out, r.key);
            out.print(",\"jobs\":{d},\"live\":{d},\"wall_s\":{d:.0},\"reserved_core_h\":{d:.2},\"used_core_h\":{d:.2},\"cores_p95_max\":{d:.2},\"mem_peak\":{d:.0},\"res_mem\":{d:.0},\"vram_peak\":{d:.0},\"gpu_active_s\":{d:.0},\"wh\":{d:.2},\"cost\":", .{ r.count, r.live, r.wall, r.res_core_s / 3600, r.used_core_s / 3600, r.p95_max, r.mem_peak, r.res_mem, r.vram_peak, r.gpu_s, r.wh });
            jsonNum(&out, if (price) |p| r.wh / 1000 * p else null);
            out.write("}");
        }
        out.write("]\n");
        return;
    }
    var t1: [32]u8 = undefined;
    out.print("{s}  ·  jobs since {s}{s}\n\n", .{ src.label, fmtTime(&t1, since), if (src.conn == null) " (finished jobs only)" else "" });
    out.print("{s:<30} {s:>4} {s:>8} {s:>13} {s:>5} {s:>15} {s:>7} {s:>6} {s:>9} {s:>8}\n", .{ if (key_field) |k| k else "job", "n", "wall", "core-h used/res", "p95", "mem peak/res", "vram", "gpu-h", "energy", "cost" });
    for (rows.items) |r| {
        var wb: [16]u8 = undefined;
        var cb: [24]u8 = undefined;
        var mb: [24]u8 = undefined;
        var m1: [16]u8 = undefined;
        var m2: [16]u8 = undefined;
        var vb: [16]u8 = undefined;
        var eb: [16]u8 = undefined;
        var kb: [16]u8 = undefined;
        const key = if (r.key.len == 0) "(none)" else sys.utf8Prefix(r.key, 30);
        out.print("{s:<30} {d:>4} {s:>8} {s:>13} {d:>5.1} {s:>15} {s:>7} {d:>6.1} {s:>9} {s:>8}{s}\n", .{
            key,
            r.count,
            dur(&wb, r.wall),
            std.fmt.bufPrint(&cb, "{d:.1}/{d:.1}", .{ r.used_core_s / 3600, r.res_core_s / 3600 }) catch "",
            r.p95_max,
            std.fmt.bufPrint(&mb, "{s}/{s}", .{ bytes(&m1, r.mem_peak), if (r.res_mem > 0) bytes(&m2, r.res_mem) else "-" }) catch "",
            if (r.vram_peak > 0) bytes(&vb, r.vram_peak) else "-",
            r.gpu_s / 3600,
            std.fmt.bufPrint(&eb, "{d:.1}Wh", .{r.wh}) catch "",
            if (price) |p| (std.fmt.bufPrint(&kb, "{s}{d:.2}", .{ cur, r.wh / 1000 * p }) catch "") else "-",
            if (r.live > 0) "  (running)" else "",
        });
    }
    if (rows.items.len == 0) out.print("{s}\n", .{noJobsNote(a, text, src.get("jobs"))});
}

/// Why `vitals jobs` lists nothing: tracking off (info `jobs=0`), agent-coord
/// not installed (the answer's `agent_coord` is false), or no jobs.
fn noJobsNote(a: Allocator, text: []const u8, jobs_info: ?[]const u8) []const u8 {
    if (jobs_info) |j| if (std.mem.eql(u8, j, "0")) return jobs_mod.msg_off;
    const val = std.json.parseFromSliceLeaky(std.json.Value, a, text, .{}) catch return "no agent-coord jobs in this period";
    if (val == .object) if (val.object.get("agent_coord")) |x| if (x == .bool and !x.bool) return jobs_mod.msg_no_agent_coord;
    return "no agent-coord jobs in this period";
}

fn dur(buf: []u8, s_in: f64) []const u8 {
    // wall times come from the daemon's JSON: NaN, inf or 1e300 must not panic
    const s: u64 = @intCast(sys.satI64(@max(s_in, 0)));
    if (s < 3600) return std.fmt.bufPrint(buf, "{d}m{d:0>2}s", .{ s / 60, s % 60 }) catch "?";
    if (s < 86400 * 2) return std.fmt.bufPrint(buf, "{d}h{d:0>2}m", .{ s / 3600, s % 3600 / 60 }) catch "?";
    return std.fmt.bufPrint(buf, "{d}d{d:0>2}h", .{ s / 86400, s % 86400 / 3600 }) catch "?";
}

fn bytes(buf: []u8, n: f64) []const u8 {
    return sys.humanBytes(buf, @max(n, 0));
}

fn jstr(v: ?std.json.Value) []const u8 {
    const x = v orelse return "";
    return if (x == .string) x.string else "";
}

fn jnum(v: ?std.json.Value) f64 {
    const x = v orelse return 0;
    return switch (x) {
        .integer => |i| @floatFromInt(i),
        .float => |f| f,
        .number_string => |s| std.fmt.parseFloat(f64, s) catch 0,
        else => 0,
    };
}

// ---------------------------------------------------------------- export

pub fn exportCsv(gpa: Allocator, cfg: *config.Config, host: ?[]const u8, since_arg: ?[]const u8, until_arg: ?[]const u8, step_arg: ?[]const u8, series_arg: ?[]const u8, with_wall: bool) !void {
    var src = try Source.open(gpa, cfg, host);
    defer src.deinit();
    const start_raw = try parseSince(since_arg, "1d");
    const end: i64 = if (until_arg) |u| (sys.parseTime(u, sys.now()) orelse return error.BadArgs) else sys.now();
    if (end <= start_raw) return error.BadArgs;
    const span = end - start_raw;
    // the store cannot hold times outside ±2^62 s; refusing them here keeps
    // the bucket arithmetic below from overflowing
    if (!sys.saneTime(start_raw) or !sys.saneTime(end)) return error.BadArgs;
    var step: u32 = if (step_arg) |s| std.math.cast(u32, sys.parseDuration(s) orelse return error.BadArgs) orelse return error.BadArgs else pickStep(src.interval, span, 200_000);
    step = @max(step, src.interval);
    if (@divFloor(span, step) > 200_000) step = pickStep(src.interval, span, 200_000);
    const start = start_raw - @mod(start_raw, step);
    // before the columns are allocated (daemon or not)
    try proto.checkQuery(start, end, step, &.{});
    var names: std.ArrayList([]const u8) = .empty;
    defer names.deinit(gpa);
    if (series_arg) |list| {
        var it = std.mem.tokenizeScalar(u8, list, ',');
        while (it.next()) |n| try names.append(gpa, n);
    } else {
        for (src.names) |n| if (summaryWanted(n)) try names.append(gpa, n);
    }
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const a = arena.allocator();
    // one column at a time keeps frames small
    const nb: usize = @intCast(@divFloor(end - start + step - 1, step));
    const cols = try a.alloc([]f64, names.items.len);
    // each column's answer (payload and decoded frame) lives only until it
    // is copied into its column; keeping them all held 3 to 4 times the
    // columns' size (about 200 MB for a day of 60 series at 1 s)
    var qarena = std.heap.ArenaAllocator.init(gpa);
    defer qarena.deinit();
    for (names.items, cols) |n, *col| {
        col.* = try a.alloc(f64, nb);
        @memset(col.*, std.math.nan(f64));
        _ = qarena.reset(.retain_capacity);
        const f = try src.query(qarena.allocator(), &.{n}, start, end, step);
        const s = &f.series[0];
        for (s.b, 0..) |bk, i| if (bk.n > 0 and i < nb) {
            col.*[i] = real(bk.avg, s.scale);
        };
    }
    var wall_col: ?[]f64 = null;
    if (with_wall) {
        var inputs: std.ArrayList([]const u8) = .empty;
        defer inputs.deinit(gpa);
        try energy.inputs(src.names, &inputs, gpa);
        if (inputs.items.len > 0) {
            const f = try src.query(a, inputs.items, start, end, step);
            const wc = try a.alloc(f64, nb);
            @memset(wc, std.math.nan(f64));
            const Look = struct {
                f: *const proto.RFrame,
                i: usize,
                pub fn get(l: @This(), name: []const u8) ?f64 {
                    const s = l.f.find(name) orelse return null;
                    const bk = s.b[l.i];
                    if (bk.n <= 0) return null;
                    return real(bk.avg, s.scale);
                }
            };
            for (0..@min(nb, f.nb)) |i| if (energy.wall(Look{ .f = &f, .i = i }, src.names, src.params())) |w| {
                wc[i] = w.w;
            };
            wall_col = wc;
        }
    }
    var out = sys.Out{};
    defer out.flush();
    out.write("time,unix");
    for (names.items) |n| out.print(",{s}", .{n});
    if (wall_col != null) out.write(",wall_w");
    out.write("\n");
    for (0..nb) |i| {
        var any = false;
        for (cols) |col| any = any or !std.math.isNan(col[i]);
        if (!any) continue;
        const t = start + @as(i64, @intCast(i)) * step;
        var tb: [32]u8 = undefined;
        const tm = sys.localTm(t);
        out.write(std.fmt.bufPrint(&tb, "{d:0>4}-{d:0>2}-{d:0>2}T{d:0>2}:{d:0>2}:{d:0>2}", .{ @as(u32, @intCast(tm.year + 1900)), @as(u32, @intCast(tm.mon + 1)), @as(u32, @intCast(tm.mday)), @as(u32, @intCast(tm.hour)), @as(u32, @intCast(tm.min)), @as(u32, @intCast(tm.sec)) }) catch "");
        out.print(",{d}", .{t});
        for (cols) |col| {
            if (std.math.isNan(col[i])) out.write(",") else {
                out.write(",");
                out.float(col[i], null);
            }
        }
        if (wall_col) |wc| {
            if (std.math.isNan(wc[i])) out.write(",") else {
                out.write(",");
                out.float(wc[i], 1);
            }
        }
        out.write("\n");
    }
}

test "dur saturates remote values" {
    var b: [32]u8 = undefined;
    try std.testing.expectEqualStrings("1m05s", dur(&b, 65));
    try std.testing.expectEqualStrings("0m00s", dur(&b, -1e300));
    try std.testing.expectEqualStrings("0m00s", dur(&b, std.math.nan(f64)));
    try std.testing.expectEqualStrings("106751991167300d15h", dur(&b, 1e300));
    try std.testing.expectEqualStrings("106751991167300d15h", dur(&b, std.math.inf(f64)));
}

test "pickStep" {
    try std.testing.expectEqual(@as(u32, 365 * 86400), pickStep(1, std.math.maxInt(i64), 50_000));
    try std.testing.expectEqual(@as(u32, 1), pickStep(1, 3600, 50_000));
    try std.testing.expectEqual(@as(u32, 13), pickStep(1, 7 * 86400, 50_000));
    try std.testing.expectEqual(@as(u32, 120), pickStep(1, 60 * 86400, 50_000));
    try std.testing.expectEqual(@as(u32, 4), pickStep(2, 3 * 86400, 100_000));
}

test "file-mode queries refuse a huge --since like the daemon (BadRange)" {
    // regression: export --since 999999999999d without a daemon allocated
    // ~22 GB (2.7e9 one-year buckets per column)
    const gpa = std.testing.allocator;
    var pbuf: [512]u8 = undefined;
    const root = try store.tmpDir(&pbuf, "report");
    defer store.rmTree(root);
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa), .data_dir = root };
    defer cfg.deinit();
    var src = Source{ .gpa = gpa, .arena = std.heap.ArenaAllocator.init(gpa), .cfg = &cfg };
    defer src.deinit();
    const now = sys.now();
    const start_raw = now - 999999999999 * 86400;
    const step = pickStep(1, now - start_raw, 200_000);
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    try std.testing.expectError(error.BadRange, src.query(arena.allocator(), &.{"cpu"}, start_raw - @mod(start_raw, step), now, step));
    // an ordinary range still reads the (empty) files
    const f = try src.query(arena.allocator(), &.{"cpu"}, now - 3600, now, 60);
    try std.testing.expectEqual(@as(u32, 60), f.nb);
}

test "jobs reply that is not a JSON object is Corrupt, not a crash" {
    // regression: an array or scalar J reply panicked on `.object`
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    for ([_][]const u8{ "[1,2]", "3", "\"x\"", "null", "{", "" }) |text| {
        try std.testing.expectError(error.Corrupt, jobRows(a, text, null));
    }
    const rows = try jobRows(a, "{\"live\":[],\"done\":[{\"lease\":\"L1\",\"label\":\"b\",\"wall\":10,\"e_wh\":2},3,[]]}", null);
    try std.testing.expectEqual(@as(usize, 1), rows.items.len);
    try std.testing.expectEqualStrings("b", rows.items[0].key);
    _ = try jobRows(a, "{\"live\":5,\"done\":{}}", "label");
}
