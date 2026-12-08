//! TUI jobs view: live agent-coord jobs (reserved vs used cores, memory, GPU,
//! power, energy) plus jobs that ended in the last 24 h. Data comes from the
//! daemon's 'j' request every 2 s; parsing uses an arena that keeps its
//! capacity, so the steady state does not allocate from the system.
const std = @import("std");
const term = @import("term.zig");
const proto = @import("proto.zig");
const codec = @import("codec.zig");
const sys = @import("sys.zig");
const tui = @import("tui.zig");
const jobs_mod = @import("jobs.zig");
const Style = term.Style;

const max_rows = 48;

const Row = struct {
    lease: []const u8 = "",
    label: []const u8 = "",
    as: []const u8 = "",
    locks: []const u8 = "",
    wall: f64 = 0,
    res_cores: f64 = 0,
    res_mem: f64 = 0, // bytes (agent-coord "mem")
    cores_now: ?f64 = null,
    cores_avg: f64 = 0,
    cores_p95: f64 = 0,
    mem_now: ?f64 = null, // MiB
    mem_peak: f64 = 0, // bytes
    vram: ?f64 = null, // MiB
    vram_peak: f64 = 0,
    sm: ?f64 = null,
    sm_avg: f64 = 0,
    watts: ?f64 = null,
    e_wh: f64 = 0,
    end: f64 = 0,
    spark: [60]?f32 = @splat(null),
};

pub const View = struct {
    gpa: std.mem.Allocator,
    arena: std.heap.ArenaAllocator,
    last_req_ns: u64 = 0,
    live: [max_rows]Row = undefined,
    n_live: usize = 0,
    done: [max_rows]Row = undefined,
    n_done: usize = 0,
    have: bool = false,
    /// Last jobs answer as received (the per-host cache keeps a copy).
    raw: std.ArrayList(u8) = .empty,
    /// When the shown list was cached (restored from the host cache), or 0
    /// when it is fresh from the daemon.
    cached_at: i64 = 0,
    price: ?f64 = null,
    currency: []const u8 = "$",
    /// The host is macOS: jobs are process trees (measured energy, no
    /// pressure or per-process GPU).
    macos: bool = false,
    /// The daemon's config turns job tracking off (info `jobs=0`).
    off: bool = false,
    /// agent-coord's state.json exists on the host (the jobs answer's
    /// `agent_coord`; an older daemon does not say, and counts as found).
    agent_coord: bool = true,

    pub fn init(gpa: std.mem.Allocator) View {
        return .{ .gpa = gpa, .arena = std.heap.ArenaAllocator.init(gpa) };
    }

    pub fn deinit(v: *View) void {
        v.arena.deinit();
        v.raw.deinit(v.gpa);
    }

    pub fn maybeRequest(v: *View, cn: *proto.Conn) void {
        const now = sys.monoNs();
        if (now - v.last_req_ns < 2 * std.time.ns_per_s and v.last_req_ns != 0) return;
        v.last_req_ns = now;
        var b: [16]u8 = undefined;
        std.mem.writeInt(u32, b[0..4], 9, .little);
        b[4] = 'j';
        std.mem.writeInt(i64, b[5..13], sys.now() - 86400, .little);
        cn.send(b[0..13]) catch {};
    }

    /// A jobs answer from the daemon: fresh.
    pub fn onJobs(v: *View, payload: []const u8) void {
        v.raw.clearRetainingCapacity();
        v.raw.appendSlice(v.gpa, payload) catch {};
        v.cached_at = 0;
        v.parse(payload);
    }

    /// Show a cached answer saved at `saved` (marked with its age).
    pub fn restore(v: *View, payload: []const u8, saved: i64) void {
        v.raw.clearRetainingCapacity();
        v.raw.appendSlice(v.gpa, payload) catch {};
        v.parse(payload);
        v.cached_at = if (v.have) saved else 0;
    }

    /// Forget the shown list (host switch): loading until an answer comes.
    pub fn reset(v: *View) void {
        v.have = false;
        v.n_live = 0;
        v.n_done = 0;
        v.cached_at = 0;
        v.raw.clearRetainingCapacity();
        v.last_req_ns = 0;
    }

    fn parse(v: *View, payload: []const u8) void {
        _ = v.arena.reset(.retain_capacity);
        const a = v.arena.allocator();
        const val = std.json.parseFromSliceLeaky(std.json.Value, a, payload, .{ .allocate = .alloc_always }) catch return;
        if (val != .object) return;
        v.agent_coord = if (val.object.get("agent_coord")) |x| !(x == .bool and !x.bool) else true;
        v.n_live = fill(&v.live, val.object.get("live"));
        v.n_done = fill(&v.done, val.object.get("done"));
        // most recent first
        std.mem.sort(Row, v.done[0..v.n_done], {}, struct {
            fn lt(_: void, x: Row, y: Row) bool {
                return x.end > y.end;
            }
        }.lt);
        std.mem.sort(Row, v.live[0..v.n_live], {}, struct {
            fn lt(_: void, x: Row, y: Row) bool {
                return (x.watts orelse 0) > (y.watts orelse 0);
            }
        }.lt);
        v.have = true;
    }

    fn fill(rows: *[max_rows]Row, arr: ?std.json.Value) usize {
        const x = arr orelse return 0;
        if (x != .array) return 0;
        var n: usize = 0;
        for (x.array.items) |o| {
            if (o != .object or n == max_rows) continue;
            const m = o.object;
            var r = Row{
                .lease = str(m.get("lease")),
                .label = str(m.get("label")),
                .as = str(m.get("as")),
                .locks = str(m.get("locks")),
                .wall = num(m.get("wall")) orelse 0,
                .res_cores = num(m.get("res_cores")) orelse 0,
                .res_mem = num(m.get("res_mem")) orelse 0,
                .cores_avg = num(m.get("cores_avg")) orelse 0,
                .cores_p95 = num(m.get("cores_p95")) orelse 0,
                .mem_peak = num(m.get("mem_peak")) orelse 0,
                .vram_peak = num(m.get("vram_peak")) orelse 0,
                .sm_avg = num(m.get("sm_avg")) orelse 0,
                .e_wh = num(m.get("e_wh")) orelse 0,
                .end = num(m.get("end")) orelse 0,
            };
            if (m.get("now")) |nw| if (nw == .object) {
                r.cores_now = num(nw.object.get("cpu"));
                r.mem_now = num(nw.object.get("mem"));
                r.vram = num(nw.object.get("vram"));
                r.sm = num(nw.object.get("sm"));
                r.watts = num(nw.object.get("w"));
            };
            if (m.get("spark")) |sp| if (sp == .array) {
                for (sp.array.items, 0..) |e, i| {
                    if (i >= r.spark.len) break;
                    r.spark[i] = if (num(e)) |f| @floatCast(f) else null;
                }
            };
            rows[n] = r;
            n += 1;
        }
        return n;
    }

    fn str(x: ?std.json.Value) []const u8 {
        const v = x orelse return "";
        return if (v == .string) v.string else "";
    }

    fn num(x: ?std.json.Value) ?f64 {
        const v = x orelse return null;
        return switch (v) {
            .integer => |i| @floatFromInt(i),
            .float => |f| f,
            .number_string => |s| std.fmt.parseFloat(f64, s) catch null,
            else => null,
        };
    }

    fn dur(buf: []u8, s_in: f64) []const u8 {
        const s: u64 = sys.clampUsize(s_in, std.math.maxInt(u64));
        if (s < 3600) return std.fmt.bufPrint(buf, "{d}m{d:0>2}s", .{ s / 60, s % 60 }) catch "?";
        if (s < 86400) return std.fmt.bufPrint(buf, "{d}h{d:0>2}m", .{ s / 3600, s % 3600 / 60 }) catch "?";
        return std.fmt.bufPrint(buf, "{d}d{d:0>2}h", .{ s / 86400, s % 86400 / 3600 }) catch "?";
    }

    fn name(r: *const Row) []const u8 {
        return if (r.label.len > 0) r.label else r.lease;
    }

    /// `tracked`: null while the host's info is unknown, false when its daemon
    /// does not track agent-coord jobs (`jobs = false`: `off`, or an older daemon).
    pub fn draw(v: *View, s: *term.Screen, host: []const u8, connected: bool, tracked: ?bool) void {
        var y: usize = 0;
        _ = s.text(0, y, host, Style.bold_, s.w);
        const title = " · jobs";
        const hw = tui.ulen(host); // columns, not bytes
        const tx = hw + s.text(hw, y, title, Style.dim_, s.w -| hw);
        if (v.cached_at != 0 and v.have) {
            var ab: [48]u8 = undefined;
            const age = @max(0, sys.now() - v.cached_at);
            _ = s.text(tx, y, std.fmt.bufPrint(&ab, " · cached {d}s ago", .{age}) catch "", Style.dim_, s.w -| tx);
        }
        y += 1;
        if (!connected) {
            _ = s.text(0, y + 1, "jobs need a daemon (vitals daemon)", Style.dim_, s.w);
            return;
        }
        if (tracked == null) {
            _ = s.text(0, y + 1, "loading…", Style.dim_, s.w);
            return;
        }
        if (!tracked.?) {
            _ = s.text(0, y + 1, if (v.off) jobs_mod.msg_off else jobs_mod.msg_old, Style.dim_, s.w);
            return;
        }
        if (!v.have) {
            _ = s.text(0, y + 1, "loading…", Style.dim_, s.w);
            return;
        }
        const w = s.w;
        // live jobs: two lines each
        s.repeat(0, y, 0x2500, w, Style.dim_);
        var hb: [64]u8 = undefined;
        _ = s.text(2, y, std.fmt.bufPrint(&hb, " running {d} ", .{v.n_live}) catch "", Style.bold_, w);
        y += 1;
        if (v.n_live == 0) {
            _ = s.text(0, y, if (v.agent_coord) "no agent-coord jobs running" else jobs_mod.msg_no_agent_coord, Style.dim_, w);
            y += 1;
        }
        const name_w: usize = @min(28, w / 4);
        for (v.live[0..v.n_live]) |*r| {
            if (y + 2 >= s.h) break;
            var lb: [256]u8 = undefined;
            var x = s.text(0, y, name(r), Style.bold_, name_w);
            x = name_w + 1;
            const who = sys.fmtCut(&lb, "{s} {s}", .{ r.as, r.lease });
            _ = s.text(x, y, who, Style.dim_, w -| x);
            var db: [32]u8 = undefined;
            const wall = dur(&db, r.wall);
            if (w > wall.len) _ = s.text(w - wall.len, y, wall, Style.dim_, wall.len);
            y += 1;
            // cores: used/reserved bar + sparkline
            const cn = r.cores_now orelse 0;
            const pct: ?f64 = if (r.res_cores > 0) cn / r.res_cores * 100 else null;
            const head = std.fmt.bufPrint(&lb, "CPU {d:>5.2}/{d:<4.1}", .{ cn, r.res_cores }) catch "";
            x = s.text(0, y, head, tui.pctColor(pct), w);
            x += 1;
            const sw: usize = @min(30, w / 4);
            var top: f32 = @floatCast(@max(r.res_cores, 1));
            for (r.spark) |p| if (p) |q| {
                top = @max(top, q);
            };
            for (0..sw) |i| {
                const idx = r.spark.len - sw + i;
                const val = r.spark[idx] orelse continue;
                const lvl: usize = sys.clampUsize(@round(val / top * 8), 8);
                const sty = if (r.res_cores > 0 and val > r.res_cores * 1.05) Style.fgc(.red) else Style.fgc(.cyan);
                s.put(x + i, y, ([_]u21{ ' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588 })[lvl], sty);
            }
            x += sw + 2;
            var mb: [16]u8 = undefined;
            var pb: [16]u8 = undefined;
            var rb: [16]u8 = undefined;
            const mem = std.fmt.bufPrint(&lb, "mem {s} pk {s}/{s}", .{
                tui.human(&mb, (r.mem_now orelse 0) * 1024 * 1024, ""),
                tui.human(&pb, r.mem_peak, ""),
                if (r.res_mem > 0) tui.human(&rb, r.res_mem, "") else "-",
            }) catch "";
            x += s.text(x, y, mem, Style.plain, w -| x) + 2;
            if (r.vram != null or r.vram_peak > 0) {
                var vb: [16]u8 = undefined;
                const g = std.fmt.bufPrint(&lb, "GPU {d:.0}% {s}", .{ r.sm orelse 0, tui.human(&vb, (r.vram orelse 0) * 1024 * 1024, "") }) catch "";
                x += s.text(x, y, g, tui.pctColor(r.sm), w -| x) + 2;
            }
            var wb: [16]u8 = undefined;
            const pw = std.fmt.bufPrint(&lb, "{s} {d:.1}Wh{s}", .{ if (r.watts) |wv| tui.wattsStr(&wb, wv) else "n/a", r.e_wh, v.costStr(r.e_wh) }) catch "";
            if (w > x + pw.len) _ = s.text(w - pw.len, y, pw, Style.fgc(.yellow), pw.len) else _ = s.text(x, y, pw, Style.fgc(.yellow), w -| x);
            y += 1;
        }
        // finished jobs: one line each
        if (y + 2 < s.h) {
            s.repeat(0, y, 0x2500, w, Style.dim_);
            _ = s.text(2, y, std.fmt.bufPrint(&hb, " ended in 24h: {d} ", .{v.n_done}) catch "", Style.bold_, w);
            y += 1;
        }
        for (v.done[0..v.n_done]) |*r| {
            if (y + 1 >= s.h) break;
            var lb: [256]u8 = undefined;
            _ = s.text(0, y, name(r), Style.plain, name_w);
            var db: [32]u8 = undefined;
            var pb: [16]u8 = undefined;
            const tm = sys.localTm(sys.satI64(r.end));
            const line = std.fmt.bufPrint(&lb, "{d:0>2}:{d:0>2} {s:>7} cores {d:.1}/{d:.1} p95 {d:.1}  pk {s}  {d:.1}Wh{s}", .{
                @as(u32, @intCast(tm.hour)), @as(u32, @intCast(tm.min)),
                dur(&db, r.wall),         r.cores_avg,
                r.res_cores,              r.cores_p95,
                tui.human(&pb, r.mem_peak, ""), r.e_wh,
                v.costStr(r.e_wh),
            }) catch "";
            const over = r.res_cores > 0 and r.cores_p95 > r.res_cores * 1.1;
            _ = s.text(name_w + 1, y, line, if (over) Style.fgc(.yellow) else Style.dim_, w -| (name_w + 1));
            y += 1;
        }
        const foot = if (v.macos) "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a" else "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM";
        _ = s.text(0, s.h - 1, foot, Style.dim_, w);
    }

    fn costStr(v: *View, wh: f64) []const u8 {
        const S = struct {
            threadlocal var buf: [32]u8 = undefined;
        };
        const p = v.price orelse return "";
        return std.fmt.bufPrint(&S.buf, " {s}{d:.2}", .{ v.currency, wh / 1000 * p }) catch "";
    }
};

test "untracked host says so instead of 'no jobs'; unknown host says loading" {
    const testing = std.testing;
    var s = term.Screen{ .gpa = testing.allocator };
    defer s.deinit();
    try s.resize(100, 6);
    var v = View.init(testing.allocator);
    defer v.deinit();
    v.have = true; // even an (empty) jobs answer must not read as "no jobs" on an untracked host
    const has = struct {
        fn f(sc: *term.Screen, needle: []const u8) bool {
            var line: [512]u8 = undefined;
            for (0..sc.h) |y| {
                var n: usize = 0;
                for (0..sc.w) |x| n += std.unicode.utf8Encode(sc.back[y * sc.w + x].ch, line[n..][0..4]) catch 0;
                if (std.mem.indexOf(u8, line[0..n], needle) != null) return true;
            }
            return false;
        }
    }.f;
    s.clear();
    v.draw(&s, "mac", true, false);
    try testing.expect(has(&s, "does not track agent-coord jobs (an older version)"));
    try testing.expect(!has(&s, "no agent-coord jobs running"));
    v.off = true;
    s.clear();
    v.draw(&s, "mac", true, false);
    try testing.expect(has(&s, "job tracking is off on this host"));
    v.off = false;
    s.clear();
    v.draw(&s, "mac", true, null);
    try testing.expect(has(&s, "loading"));
    s.clear();
    v.draw(&s, "gpu-box", true, true);
    try testing.expect(has(&s, "no agent-coord jobs running"));
    // no state.json: agent-coord is not installed (an answer without the key: found)
    v.onJobs("{\"live\":[],\"done\":[],\"agent_coord\":false}");
    s.clear();
    v.draw(&s, "gpu-box", true, true);
    try testing.expect(has(&s, "agent-coord not found on this host"));
    try testing.expect(!has(&s, "no agent-coord jobs running"));
    v.onJobs("{\"live\":[],\"done\":[]}");
    s.clear();
    v.draw(&s, "gpu-box", true, true);
    try testing.expect(has(&s, "no agent-coord jobs running"));
    // " · jobs" follows the host name by columns, not bytes
    s.clear();
    v.draw(&s, "h\u{00f6}st", true, true);
    try testing.expectEqual(@as(u21, ' '), s.back[4].ch);
    try testing.expectEqual(@as(u21, 0xB7), s.back[5].ch);
}

test "hostile job values (negative spark, huge wall and end) draw without panicking" {
    const testing = std.testing;
    var s = term.Screen{ .gpa = testing.allocator };
    defer s.deinit();
    try s.resize(140, 20);
    var v = View.init(testing.allocator);
    defer v.deinit();
    v.onJobs(
        \\{"live":[{"label":"a","wall":1e300,"res_cores":2,"spark":[-1,-1e30,1e30,3],"now":{"cpu":1}}],
        \\ "done":[{"label":"b","end":1e300,"wall":-1e300},{"label":"c","end":-1e300,"wall":1e999}]}
    );
    try testing.expectEqual(@as(usize, 1), v.n_live);
    s.clear();
    v.draw(&s, "h", true, true);
}
