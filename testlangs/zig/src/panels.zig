//! The btop view's process and sensors boxes: request state (answers from
//! the daemon's `p` / `n` requests, or the local collector), key handling and
//! drawing. Requests are sent only while a box is on screen and only to
//! daemons that advertise them (`procs=` / `sensors=1` info keys), so older
//! daemons never see an unknown request.
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const proto = @import("proto.zig");
const procs = @import("procs.zig");
const sensors = @import("sensors.zig");
const btop = @import("btop.zig");
const tui = @import("tui.zig");
const term = @import("term.zig");
const Allocator = std.mem.Allocator;
const App = tui.App;
const Rect = btop.Rect;
const Reg = btop.Reg;
const Seg = btop.Seg;
const Style = term.Style;
const ulen = tui.ulen;
const fmt = btop.fmt;

pub const max_rows = 500;
pub const max_sensors = 1024;

/// Hotkeys of the sort keys, in procs.Key order.
pub const sort_keys = [_]u8{ 'c', 'm', 'd', 'n', 'e' };

pub const State = struct {
    key: procs.Key = .cpu,
    scroll: usize = 0,
    praw: std.ArrayList(u8) = .empty,
    hdr: procs.Header = .{},
    rows: [max_rows]procs.Row = undefined,
    nrows: usize = 0,
    have_procs: bool = false,
    sraw: std.ArrayList(u8) = .empty,
    ents: [max_sensors]sensors.Entry = undefined,
    nents: usize = 0,
    have_sensors: bool = false,
    p_req_ns: u64 = 0,
    s_req_ns: u64 = 0,
    /// set while drawing: the boxes are on screen (requests are made only then)
    want_procs: bool = false,
    want_sensors: bool = false,
    /// process rows that fit in the box (scroll paging, request size)
    visible: usize = 20,

    pub fn deinit(p: *State, gpa: Allocator) void {
        p.praw.deinit(gpa);
        p.sraw.deinit(gpa);
    }

    /// Another host: nothing of the previous one stays.
    pub fn reset(p: *State) void {
        p.nrows = 0;
        p.nents = 0;
        p.have_procs = false;
        p.have_sensors = false;
        p.p_req_ns = 0;
        p.s_req_ns = 0;
        p.scroll = 0;
        p.hdr = .{};
    }

    pub fn onProcs(p: *State, gpa: Allocator, payload: []const u8) void {
        p.praw.clearRetainingCapacity();
        p.praw.appendSlice(gpa, payload) catch return;
        p.nrows = procs.parse(p.praw.items, &p.hdr, &p.rows);
        p.have_procs = true;
    }

    pub fn onSensors(p: *State, gpa: Allocator, payload: []const u8) void {
        p.sraw.clearRetainingCapacity();
        p.sraw.appendSlice(gpa, payload) catch return;
        p.nents = sensors.parse(p.sraw.items, &p.ents);
        p.have_sensors = true;
    }

    fn wantRows(p: *const State) usize {
        return @min(max_rows, @max(40, p.scroll + p.visible + 20));
    }

    /// Ask the daemon for what the visible boxes show: processes every
    /// sampling interval, at least 2 s and at least the daemon's scan
    /// interval (`interval=` in the P header: 4 s on hosts with many
    /// processes), sensors every 5 s. Old daemons (no info key) are never
    /// asked.
    pub fn maybeRequest(p: *State, cn: *proto.Conn, info: *const tui.Info, interval_s: u32) void {
        const now = sys.monoNs();
        // the first answer after a pause has no rates (window=0): ask again in 1 s
        // (the daemon rescans at most every `interval` s, so asking faster
        // gains nothing)
        const scan_s: u64 = if (p.hdr.interval >= 1 and p.hdr.interval <= 60) @intFromFloat(p.hdr.interval) else 0;
        const every: u64 = if (p.have_procs and p.hdr.window == 0) std.time.ns_per_s else @max(@as(u64, interval_s), 2, scan_s) * std.time.ns_per_s;
        if (p.want_procs and supportsProcs(info) and (p.p_req_ns == 0 or now -| p.p_req_ns >= every)) {
            p.p_req_ns = now;
            var b: [16]u8 = undefined;
            std.mem.writeInt(u32, b[0..4], 4, .little);
            b[4] = 'p';
            b[5] = @intFromEnum(p.key);
            std.mem.writeInt(u16, b[6..8], @intCast(p.wantRows()), .little);
            cn.send(b[0..8]) catch {};
        }
        if (p.want_sensors and supportsSensors(info) and (p.s_req_ns == 0 or now -| p.s_req_ns >= 5 * std.time.ns_per_s)) {
            p.s_req_ns = now;
            var b: [5]u8 = undefined;
            std.mem.writeInt(u32, b[0..4], 1, .little);
            b[4] = 'n';
            cn.send(&b) catch {};
        }
    }

    /// Standalone TUI: the same answers from an in-process scanner and collector.
    pub fn localRefresh(p: *State, gpa: Allocator, sc: *procs.Scanner, pw: *procs.PowerMean, col: anytype, sample: anytype, cpu_w: ?f64) void {
        var b = codec.Buf.init(gpa);
        defer b.deinit();
        if (p.want_procs) {
            if (p.key == .net) sc.wantNet(sys.monoNs());
            // every refresh on small hosts (as before); at the long period
            // on hosts with many processes, re-sorting the last scan in
            // between when the key or the scroll position changed
            const now0 = sys.monoNs();
            const scan = sc.period_ns <= procs.period_small_ns or sc.window_s == 0 or sc.due(now0, 100 * std.time.ns_per_ms);
            if (scan) sc.scan(now0, pw.take(cpu_w));
            if (scan or p.p_req_ns == 0) {
                p.p_req_ns = now0;
                sc.write(&b, .{ .key = p.key, .n = p.wantRows() }) catch return;
                p.onProcs(gpa, b.items());
            }
        }
        const now = sys.monoNs();
        if (p.want_sensors and (p.s_req_ns == 0 or now -| p.s_req_ns >= 5 * std.time.ns_per_s)) {
            p.s_req_ns = now;
            b.clear();
            b.bytes("t=0\n\n") catch return;
            col.sensorList(&b, sample) catch return;
            p.onSensors(gpa, b.items());
        }
    }

    /// A key for the boxes; true when handled. Sort keys the host does not
    /// offer do nothing (they are not shown either).
    pub fn onKey(p: *State, k: u8, info: *const tui.Info) bool {
        for (sort_keys, 0..) |sk, i| if (k == sk) {
            if (!hasKey(info, @enumFromInt(i))) return false;
            p.key = @enumFromInt(i);
            p.scroll = 0;
            p.p_req_ns = 0;
            return true;
        };
        return false;
    }

    /// Scroll the process list by `n` rows (negative: up).
    pub fn scrollBy(p: *State, n: isize) void {
        const max = p.maxScroll();
        const cur: isize = @intCast(p.scroll);
        p.scroll = @intCast(std.math.clamp(cur + n, 0, @as(isize, @intCast(max))));
        p.p_req_ns = 0;
    }

    fn maxScroll(p: *const State) usize {
        const total = @max(p.hdr.procs -| p.hdr.unreadable, p.nrows);
        return @min(total, max_rows) -| p.visible;
    }
};

pub fn supportsProcs(info: *const tui.Info) bool {
    const v: []const u8 = info.get("procs") orelse return false;
    return v.len > 0;
}
pub fn supportsSensors(info: *const tui.Info) bool {
    return info.get("sensors") != null;
}

pub fn hasKey(info: *const tui.Info, k: procs.Key) bool {
    var it = std.mem.splitScalar(u8, info.get("procs") orelse "", ',');
    while (it.next()) |name| if (std.mem.eql(u8, name, procs.keyName(k))) return true;
    return false;
}

// ---------------------------------------------------------------- drawing

fn cutTo(s: []const u8, n: usize) []const u8 {
    return tui.ucut(s, n);
}

/// Bytes/s in 7 columns: "1.2M/s", "0B/s".
/// A byte rate for a column headed "/s": "1.2M", "0".
fn rate(buf: []u8, v: ?f64) []const u8 {
    const x = v orelse return "-";
    if (x < 0.5) return "0";
    return tui.human(buf, x, "");
}

/// The command line without what the name already says: arguments after
/// argv[0] when argv[0] is the program itself, else argv[0]'s base name
/// and the arguments.
pub fn argsTail(name: []const u8, args: []const u8) []const u8 {
    // a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
    if (args.len > 0 and args[0] == '/' and name.len > 0) {
        var pos: usize = 0;
        while (std.mem.indexOfPos(u8, args, pos, name)) |at| : (pos = at + 1) {
            const end = at + name.len;
            if (at > 0 and args[at - 1] == '/' and (end == args.len or args[end] == ' ')) {
                if (std.mem.indexOfScalar(u8, args[0..at], ' ') == null or std.mem.indexOf(u8, args[0..at], ".app/") != null)
                    return std.mem.trimStart(u8, args[end..], " ");
            }
        }
    }
    const sp = std.mem.indexOfScalar(u8, args, ' ') orelse args.len;
    const argv0 = args[0..sp];
    const base = argv0[(std.mem.lastIndexOfScalar(u8, argv0, '/') orelse return args) + 1 ..];
    const rest = std.mem.trimStart(u8, args[sp..], " ");
    // macOS truncates p_comm to 16 bytes
    if (std.mem.eql(u8, base, name) or (name.len >= 15 and std.mem.startsWith(u8, base, name))) return rest;
    return args[argv0.len - base.len ..];
}

const Col = enum { pid, name, user, cpu, mem, disk, net, energy };

/// The process box: a header row and one row per process, sorted by the
/// chosen key; the sort keys the host offers are tags in the top border,
/// the scroll position in the bottom one.
pub fn procBox(app: *App, r: Rect) void {
    const s = &app.scr;
    const pv = &app.pv;
    pv.want_procs = true;
    // the wheel over the box scrolls the list
    app.procs_on_screen = app.hits.add(r.x, r.y, r.w, r.h, .procs);
    const col = btop.T().proc_box;
    const in = btop.box(s, r, col, "", "proc");
    // sort keys, right-aligned in the top border: "c cpu" with the hotkey
    // lit; narrower: "c▼ m d"; narrower still: only the active key. The
    // title ("proc", 8 columns with its corner) is never overwritten.
    {
        var full_w: usize = 0;
        var short_w: usize = 0;
        for (0..sort_keys.len) |i| {
            if (!hasKey(&app.info, @enumFromInt(i))) continue;
            full_w += 2 + 2 + procs.key_names[i].len + (if (pv.key == @as(procs.Key, @enumFromInt(i))) @as(usize, 1) else 0);
            short_w += 2 + 1 + (if (pv.key == @as(procs.Key, @enumFromInt(i))) @as(usize, 1) else 0);
        }
        const title_w: usize = 9;
        const mode: u8 = if (full_w + title_w <= r.w) 2 else if (short_w + title_w <= r.w) 1 else 0;
        var end = r.w -| 1;
        var i: usize = sort_keys.len;
        while (i > 0) {
            i -= 1;
            const k: procs.Key = @enumFromInt(i);
            if (!hasKey(&app.info, k)) continue;
            const active = pv.key == k;
            if (mode == 0 and !active) continue;
            var segs: [2]Seg = undefined;
            const kb: [1]u8 = .{sort_keys[i]};
            segs[0] = .{ .t = &kb, .st = btop.hiSt() };
            var name_b: [16]u8 = undefined;
            segs[1] = .{ .t = if (mode == 2) fmt(&name_b, " {s}{s}", .{ procs.key_names[i], if (active) "▼" else "" }) else if (active) "▼" else "", .st = if (active) btop.titleSt() else btop.inactive() };
            if (end < title_w + btop.tagWidth(&segs)) break;
            const w = btop.tagR(s, r, end, 0, col, &segs, false);
            if (w == 0) break;
            // a click on the tag sorts as its key does
            _ = app.hits.add(r.x + end - w, r.y, w, 1, .{ .key = sort_keys[i] });
            end -= w;
        }
    }
    if (in.r.w < 14 or in.r.h < 2) return;
    var lb: [96]u8 = undefined;
    if (!pv.have_procs) {
        const m = if (app.loadingMsg(&lb)) |x| x else "loading…";
        _ = in.text((in.r.w -| ulen(m)) / 2, in.r.h / 2, cutTo(m, in.r.w), btop.plain);
        return;
    }
    const W = in.r.w;
    const H = in.r.h;
    pv.visible = H - 1;
    if (pv.scroll > pv.maxScroll()) pv.scroll = pv.maxScroll();
    const hdr = &pv.hdr;
    const has = struct {
        fn f(h: *const procs.Header, k: procs.Key) bool {
            return h.keys[@intFromEnum(k)];
        }
    }.f;
    // command lines come only over the Unix socket (proc_args = "local")
    var any_args = false;
    for (pv.rows[0..pv.nrows]) |row| if (row.args.len > 0) {
        any_args = true;
    };
    var net_data = false;
    for (pv.rows[0..pv.nrows]) |row| if (row.rx != null or row.tx != null) {
        net_data = true;
    };
    // columns (right to left priority: what is dropped first when narrow)
    const want = [_]struct { c: Col, w: usize, on: bool }{
        .{ .c = .pid, .w = 8, .on = true }, // Linux pids reach 7 digits
        .{ .c = .user, .w = 9, .on = tui.privacy == 0 and W >= 66 },
        .{ .c = .cpu, .w = 6, .on = true },
        .{ .c = .mem, .w = 7, .on = true },
        .{ .c = .disk, .w = 8, .on = has(hdr, .disk) },
        .{ .c = .net, .w = 8, .on = has(hdr, .net) and (net_data or pv.key == .net) },
        .{ .c = .energy, .w = 7, .on = has(hdr, .energy) },
    };
    var on: [want.len]bool = undefined;
    for (want, 0..) |x, i| on[i] = x.on;
    const name_min: usize = 14;
    const drop_order = [_]Col{ .user, .net, .disk, .energy, .pid, .mem };
    while (true) {
        var used: usize = 0;
        for (want, 0..) |x, i| if (on[i]) {
            used += x.w;
        };
        if (used + name_min <= W) break;
        var dropped = false;
        for (drop_order) |dc| {
            for (want, 0..) |x, i| if (x.c == dc and on[i] and !isSortCol(dc, pv.key)) {
                on[i] = false;
                dropped = true;
                break;
            };
            if (dropped) break;
        }
        if (!dropped) break;
    }
    var fixed: usize = 0;
    for (want, 0..) |x, i| if (on[i]) {
        fixed += x.w;
    };
    const name_w = W -| fixed;
    // header row, laid out as the rows are: without the pid column the
    // name comes first
    {
        var x: usize = 0;
        const hs = btop.titleSt();
        const prog = if (tui.privacy == 0 and any_args and name_w >= 18) "Program  Command" else "Program";
        if (!on[0]) {
            _ = in.text(0, 0, prog, hs);
            x = name_w;
        }
        for (want, 0..) |c_, i| {
            if (!on[i]) continue;
            if (c_.c == .pid) {
                in.textR(x + c_.w - 1, 0, "Pid", hs);
                x += c_.w;
                _ = in.text(x, 0, prog, hs);
                x += name_w;
                continue;
            }
            const label: []const u8 = switch (c_.c) {
                .user => "User",
                .cpu => "Cpu%",
                .mem => "Mem",
                .disk => "Disk/s",
                .net => "Net/s",
                .energy => if (hdr.energy_est) "W est" else "Watts",
                else => "",
            };
            const sort_mark = isSortCol(c_.c, pv.key);
            if (c_.c == .user) {
                _ = in.text(x, 0, label, hs);
            } else in.textR(x + c_.w, 0, label, if (sort_mark) btop.hiSt() else hs);
            x += c_.w;
        }
    }
    // rows
    var y: usize = 1;
    var ri = pv.scroll;
    while (y < H and ri < pv.nrows) : ({
        y += 1;
        ri += 1;
    }) {
        const row = &pv.rows[ri];
        var x: usize = 0;
        if (!on[0]) {
            procName(in, 0, y, name_w, row, ri);
            x = name_w;
        }
        for (want, 0..) |c_, i| {
            if (!on[i]) continue;
            var b: [24]u8 = undefined;
            switch (c_.c) {
                .pid => {
                    in.textR(x + c_.w - 1, y, fmt(&b, "{d}", .{row.pid}), btop.gtext());
                    x += c_.w;
                    procName(in, x, y, name_w, row, ri);
                    x += name_w;
                    continue;
                },
                .user => _ = in.text(x, y, cutTo(row.user, c_.w - 1), btop.inactive()),
                .cpu => in.textR(x + c_.w, y, if (row.cpu) |v| (if (v >= 100) fmt(&b, "{d:.0}", .{v}) else fmt(&b, "{d:.1}", .{v})) else "-", btop.pctStyle(if (row.cpu) |v| @min(v, 100) else null)),
                .mem => in.textR(x + c_.w, y, if (row.mem) |v| tui.human(&b, v, "") else "-", btop.plain),
                .disk => in.textR(x + c_.w, y, if (row.rd == null and row.wr == null) "-" else rate(&b, (row.rd orelse 0) + (row.wr orelse 0)), btop.plain),
                .net => in.textR(x + c_.w, y, if (row.rx == null and row.tx == null) "-" else rate(&b, (row.rx orelse 0) + (row.tx orelse 0)), btop.plain),
                .energy => in.textR(x + c_.w, y, if (row.watts) |v| (if (v >= 10) fmt(&b, "{d:.1}", .{v}) else fmt(&b, "{d:.2}", .{v})) else "-", btop.plain),
                else => {},
            }
            x += c_.w;
        }
    }
    if (pv.nrows == 0) _ = in.text(0, 1, "no readable processes", btop.inactive());
    // bottom border: position and what was not readable
    if (!btop.bare and r.h >= 3) {
        var pb: [48]u8 = undefined;
        const total = @max(hdr.procs -| hdr.unreadable, pv.nrows);
        const first = @min(pv.scroll + 1, pv.nrows);
        const last = @min(pv.scroll + H - 1, pv.nrows);
        const scrollable = total > H - 1;
        const pos = if (scrollable) fmt(&pb, "↑↓ {d}-{d}/{d}", .{ first, last, total }) else fmt(&pb, "{d} processes", .{total});
        const w1 = btop.tag(s, r, 2, r.h - 1, col, &.{.{ .t = pos, .st = btop.gtext() }}, true);
        if (hdr.unreadable > 0) {
            var ub: [48]u8 = undefined;
            const t = fmt(&ub, "{d} other users' not readable", .{hdr.unreadable});
            if (2 + w1 + ulen(t) + 6 <= r.w) _ = btop.tagR(s, r, r.w -| 1, r.h - 1, col, &.{.{ .t = t, .st = btop.inactive() }}, true);
        }
    }
}

fn isSortCol(c_: Col, k: procs.Key) bool {
    return switch (k) {
        .cpu => c_ == .cpu,
        .mem => c_ == .mem,
        .disk => c_ == .disk,
        .net => c_ == .net,
        .energy => c_ == .energy,
        _ => false,
    };
}

/// Program name, then (privacy off, room left) its command line dimmed.
/// Privacy 1 hides command lines and users, 2 also program names.
fn procName(in: Reg, x: usize, y: usize, w: usize, row: *const procs.Row, i: usize) void {
    if (w < 2) return;
    var nb: [32]u8 = undefined;
    const name = if (tui.privacy >= 2) fmt(&nb, "process {d}", .{i + 1}) else if (row.name.len > 0) row.name else "?";
    const nw = @min(ulen(name), w - 1);
    _ = in.text(x, y, cutTo(name, nw), btop.plain);
    if (tui.privacy > 0 or row.args.len == 0) return;
    const room = w -| (nw + 2);
    if (room < 6) return;
    const tail = argsTail(row.name, row.args);
    if (tail.len > 0) _ = in.text(x + nw + 1, y, cutTo(tail, room), btop.inactive());
}

// ---------------------------------------------------------------- sensors

fn unitText(buf: []u8, e: *const sensors.Entry) []const u8 {
    const v = e.value orelse return if (e.text.len > 0) e.text else "-";
    const u = e.unit;
    const eql = std.mem.eql;
    if (eql(u8, u, "C")) return fmt(buf, "{d:.0}°C", .{v});
    if (eql(u8, u, "rpm")) return fmt(buf, "{d:.0}rpm", .{v});
    if (eql(u8, u, "V")) return fmt(buf, "{d:.2}V", .{v});
    if (eql(u8, u, "A")) return fmt(buf, "{d:.2}A", .{v});
    if (eql(u8, u, "W")) return if (@abs(v) < 10) fmt(buf, "{d:.2}W", .{v}) else fmt(buf, "{d:.1}W", .{v});
    if (eql(u8, u, "%")) return fmt(buf, "{d:.0}%", .{v});
    if (eql(u8, u, "min")) return fmt(buf, "{d}h{d:0>2}m", .{ @as(u64, @intFromFloat(@max(v, 0))) / 60, @as(u64, @intFromFloat(@max(v, 0))) % 60 });
    if (eql(u8, u, "mAh")) return fmt(buf, "{d:.0}mAh", .{v});
    if (eql(u8, u, "Wh")) return fmt(buf, "{d:.1}Wh", .{v});
    return fmt(buf, "{d:.0}", .{v});
}

fn valueStyle(e: *const sensors.Entry) Style {
    const v = e.value orelse return btop.inactive();
    if (std.mem.eql(u8, e.unit, "C")) return btop.tempStyle(v);
    if (e.max) |m| if (m > 0) return btop.pctStyle(100 * v / m);
    return btop.plain;
}

const GroupSpan = struct { name: []const u8, first: usize, n: usize, shown: usize = 0, max: ?f64 = null, temps: bool = false };

/// Indices of the entries of `g`, hottest (largest) first when not all fit.
/// Each entry's group rank is computed once, not per comparison.
fn groupOrder(pv: *const State, idx: []u32) void {
    var rank: [max_sensors]u8 = undefined;
    for (idx) |i| rank[i] = @intCast(sensors.groupRank(pv.ents[i].group));
    const Ctx = struct { p: *const State, rank: *const [max_sensors]u8 };
    std.mem.sort(u32, idx, Ctx{ .p = pv, .rank = &rank }, struct {
        fn lt(cx: Ctx, a: u32, b: u32) bool {
            const ga = cx.rank[a];
            const gb = cx.rank[b];
            if (ga != gb) return ga < gb;
            if (ga == sensors.groups.len) {
                const o = std.mem.order(u8, cx.p.ents[a].group, cx.p.ents[b].group);
                if (o != .eq) return o == .lt;
            }
            return a < b;
        }
    }.lt);
}

/// The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
/// board, power, other, voltage, current) flowing down columns. When not
/// every reading fits, each group shows its hottest (largest) readings and
/// how many more it has.
pub fn sensorsBox(app: *App, r: Rect) void {
    const s = &app.scr;
    const pv = &app.pv;
    pv.want_sensors = true;
    const col = btop.T().cpu_box;
    const in = btop.box(s, r, col, "", "sensors");
    if (in.r.w < 12 or in.r.h < 1) return;
    var lb: [96]u8 = undefined;
    if (!pv.have_sensors) {
        const m = if (app.loadingMsg(&lb)) |x| x else "loading…";
        _ = in.text((in.r.w -| ulen(m)) / 2, in.r.h / 2, cutTo(m, in.r.w), btop.plain);
        return;
    }
    if (pv.nents == 0) {
        _ = in.text(0, 0, "no sensors readable on this host", btop.inactive());
        return;
    }
    var idx: [max_sensors]u32 = undefined;
    const n = pv.nents;
    for (0..n) |i| idx[i] = @intCast(i);
    groupOrder(pv, idx[0..n]);
    var spans: [32]GroupSpan = undefined;
    var ns: usize = 0;
    for (idx[0..n], 0..) |e, i| {
        const g = pv.ents[e].group;
        if (ns == 0 or !std.mem.eql(u8, spans[ns - 1].name, g)) {
            if (ns == spans.len) break;
            spans[ns] = .{ .name = g, .first = i, .n = 0 };
            ns += 1;
        }
        const sp = &spans[ns - 1];
        sp.n += 1;
        if (pv.ents[e].value) |v| if (std.mem.eql(u8, pv.ents[e].unit, "C")) {
            sp.temps = true;
            sp.max = if (sp.max) |m| @max(m, v) else v;
        };
    }
    const cw_min: usize = 24;
    const ncols = @max(1, @min(in.r.w / cw_min, 6));
    const cw = in.r.w / ncols;
    const budget = ncols * in.r.h;
    // too little room for a header and a reading per group: one summary
    // line per group (its hottest or largest reading)
    if (budget < 2 * ns) {
        for (spans[0..ns], 0..) |sp, gi| {
            const cx = gi / in.r.h;
            if (cx >= ncols) break;
            const g = in.sub(cx * cw, 0, cw - 1, in.r.h);
            const y = gi % in.r.h;
            var best: ?u32 = null;
            for (idx[sp.first .. sp.first + sp.n]) |e| {
                const v = pv.ents[e].value orelse continue;
                if (sp.temps and !std.mem.eql(u8, pv.ents[e].unit, "C")) continue;
                if (best == null or v > pv.ents[best.?].value.?) best = e;
            }
            _ = g.text(0, y, sp.name, btop.titleSt());
            var cb: [16]u8 = undefined;
            const cnt = fmt(&cb, " {d}", .{sp.n});
            if (ulen(sp.name) + ulen(cnt) + 10 <= g.r.w) _ = g.text(ulen(sp.name), y, cnt, btop.inactive());
            if (best) |e| {
                var vb: [24]u8 = undefined;
                g.textR(g.r.w, y, unitText(&vb, &pv.ents[e]), valueStyle(&pv.ents[e]));
            }
        }
        return;
    }
    // one header line per group, then entries round-robin across groups
    var left = budget -| ns;
    var progress = true;
    while (left > 0 and progress) {
        progress = false;
        for (spans[0..ns]) |*sp| {
            if (left == 0) break;
            if (sp.shown < sp.n) {
                sp.shown += 1;
                left -= 1;
                progress = true;
            }
        }
    }
    // a group whose header alone would end a column moves to the next one
    var cx: usize = 0;
    var cy: usize = 0;
    for (spans[0..ns]) |*sp| {
        if (cx >= ncols) break;
        if (cy + 1 >= in.r.h and sp.shown > 0 and cy > 0) {
            cx += 1;
            cy = 0;
            if (cx >= ncols) break;
        }
        const g = in.sub(cx * cw, 0, cw - 1, in.r.h);
        // header: name, and "+N" / max temperature when entries are hidden
        _ = g.text(0, cy, sp.name, btop.titleSt());
        var hb: [32]u8 = undefined;
        if (sp.shown < sp.n) {
            const more = if (sp.temps and sp.max != null) fmt(&hb, "+{d} max {d:.0}°C", .{ sp.n - sp.shown, sp.max.? }) else fmt(&hb, "+{d}", .{sp.n - sp.shown});
            if (ulen(sp.name) + 1 + ulen(more) <= g.r.w) g.textR(g.r.w, cy, more, btop.inactive());
        }
        cy += 1;
        // the shown entries: all in order, or the largest values first
        var pick: [max_sensors]u32 = undefined;
        const members = idx[sp.first .. sp.first + sp.n];
        @memcpy(pick[0..sp.n], members);
        if (sp.shown < sp.n) std.mem.sort(u32, pick[0..sp.n], pv, struct {
            fn lt(p: *const State, a: u32, b: u32) bool {
                return (p.ents[a].value orelse -1e9) > (p.ents[b].value orelse -1e9);
            }
        }.lt);
        var shown: usize = 0;
        for (pick[0..sp.n], 0..) |e, k| {
            if (shown == sp.shown) break;
            if (cy >= in.r.h) {
                cx += 1;
                cy = 0;
                if (cx >= ncols) break;
            }
            const gg = in.sub(cx * cw, 0, cw - 1, in.r.h);
            const ent = &pv.ents[e];
            var vb: [24]u8 = undefined;
            const val = unitText(&vb, ent);
            var nb: [32]u8 = undefined;
            const label = if (tui.privacy >= 2) sys.fmtCut(&nb, "{s} {d}", .{ sp.name, k + 1 }) else ent.label;
            const room = gg.r.w -| (ulen(val) + 1);
            _ = gg.text(0, cy, cutTo(label, room), btop.plain);
            gg.textR(gg.r.w, cy, val, valueStyle(ent));
            cy += 1;
            shown += 1;
        }
    }
}

// ---------------------------------------------------------------- tests

const testing = std.testing;

test "command line tail drops the program path" {
    try testing.expectEqualStrings("--x 1", argsTail("bun", "/opt/bin/bun --x 1"));
    try testing.expectEqualStrings("", argsTail("corespotlightd", "/System/Library/corespotlightd"));
    try testing.expectEqualStrings("claude --flag", argsTail("2.1.337", "claude --flag"));
    try testing.expectEqualStrings("node a.js", argsTail("MainThread", "/usr/bin/node a.js"));
    try testing.expectEqualStrings("-l", argsTail("identityservice", "/System/x/identityservicesd -l"));
    try testing.expectEqualStrings("--type=gpu", argsTail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu"));
}

test "sort keys: only offered keys respond" {
    var info = tui.Info{};
    info.set("host=x\nprocs=cpu,mem,disk,energy\n");
    var st = State{};
    try testing.expect(st.onKey('m', &info));
    try testing.expectEqual(procs.Key.mem, st.key);
    try testing.expect(!st.onKey('n', &info)); // no per-process network here
    try testing.expectEqual(procs.Key.mem, st.key);
    try testing.expect(!st.onKey('x', &info));
    info.set("host=x\n"); // an older daemon
    try testing.expect(!st.onKey('c', &info));
    try testing.expect(!supportsProcs(&info) and !supportsSensors(&info));
}

test "requests reach only daemons that offer them; answers round trip" {
    const gpa = testing.allocator;
    var fds: [2]std.c.fd_t = undefined;
    try testing.expectEqual(@as(c_int, 0), std.c.socketpair(std.c.AF.UNIX, std.c.SOCK.STREAM, 0, &fds));
    var cn = proto.Conn{ .fd = fds[0], .gpa = gpa };
    defer cn.deinit();
    var peer = proto.Conn{ .fd = fds[1], .gpa = gpa };
    defer peer.deinit();
    var st = State{};
    defer st.deinit(gpa);
    st.want_procs = true;
    st.want_sensors = true;
    var info = tui.Info{};
    // an older daemon: nothing is sent
    info.set("host=x\nproto=1\n");
    st.maybeRequest(&cn, &info, 1);
    var pfd = [1]std.c.pollfd{.{ .fd = fds[1], .events = std.c.POLL.IN, .revents = 0 }};
    try testing.expectEqual(@as(c_int, 0), std.c.poll(&pfd, 1, 50));
    // a new one: `p` (key, n) and `n`
    info.set("host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n");
    _ = st.onKey('m', &info);
    st.maybeRequest(&cn, &info, 1);
    _ = try peer.fill(500);
    const f1 = (try peer.poll()).?;
    try testing.expectEqual(@as(u8, 'p'), f1.ty);
    try testing.expectEqual(@as(u8, @intFromEnum(procs.Key.mem)), f1.payload[0]);
    try testing.expect(std.mem.readInt(u16, f1.payload[1..3], .little) >= 40);
    const f2 = (try peer.poll()) orelse blk: {
        _ = try peer.fill(500);
        break :blk (try peer.poll()).?;
    };
    try testing.expectEqual(@as(u8, 'n'), f2.ty);
    // answers, framed as the daemon frames them
    var b = codec.Buf.init(gpa);
    defer b.deinit();
    var at = try proto.begin(&b, @intFromEnum(proto.Resp.procs));
    try b.bytes("sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n");
    proto.end(&b, at);
    at = try proto.begin(&b, @intFromEnum(proto.Resp.sensors));
    try b.bytes("t=1\n\nfans\tFan 1\trpm\t1200\t5000\n");
    proto.end(&b, at);
    try peer.send(b.items());
    var got: usize = 0;
    while (got < 2) {
        _ = try cn.fill(500);
        while (try cn.poll()) |fr| switch (fr.ty) {
            'P' => {
                st.onProcs(gpa, fr.payload);
                got += 1;
            },
            'N' => {
                st.onSensors(gpa, fr.payload);
                got += 1;
            },
            else => {},
        };
    }
    try testing.expectEqual(@as(usize, 1), st.nrows);
    try testing.expectEqualStrings("init", st.rows[0].name);
    try testing.expectEqual(@as(?f64, 4096), st.rows[0].mem);
    try testing.expect(st.rows[0].rd == null);
    try testing.expectEqual(@as(usize, 1), st.nents);
    try testing.expectEqual(@as(?f64, 5000), st.ents[0].max);
    // within the interval nothing is asked again
    st.maybeRequest(&cn, &info, 2);
    try testing.expectEqual(@as(c_int, 0), std.c.poll(&pfd, 1, 50));
}
