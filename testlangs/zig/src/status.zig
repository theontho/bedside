//! `vitals status` and `vitals fsck`.
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const store = @import("store.zig");
const proto = @import("proto.zig");
const config = @import("config.zig");
const Allocator = std.mem.Allocator;

const TierUse = struct { files: usize = 0, bytes: u64 = 0, oldest: i64 = 0, newest: i64 = 0, full_bytes: u64 = 0, full_files: usize = 0 };

fn tierUse(gpa: Allocator, root: []const u8, tier: store.Tier, now: i64) !TierUse {
    var dbuf: [1024]u8 = undefined;
    const dir = store.tierDir(&dbuf, root, tier.name);
    const starts = try store.listChunks(gpa, dir);
    defer gpa.free(starts);
    var u = TierUse{ .files = starts.len };
    for (starts, 0..) |s, i| {
        var pb: [1024]u8 = undefined;
        const size = sys.fileSize(try sys.fmtz(&pb, "{s}/{d}.vch", .{ dir, s })) orelse 0;
        u.bytes += size;
        if (i == 0) u.oldest = s;
        u.newest = s;
        // only complete, fully covered chunks count toward the per-day rate
        if (s +| tier.chunk_secs <= now and i > 0) {
            u.full_bytes += size;
            u.full_files += 1;
        }
    }
    return u;
}

pub fn status(gpa: Allocator, cfg: *config.Config, args: anytype) !void {
    _ = args;
    var out = sys.Out{};
    defer out.flush();
    const now = sys.now();
    // daemon
    if (proto.connect(cfg.socket)) |fd| {
        var cn = proto.Conn{ .fd = fd, .gpa = gpa };
        defer cn.deinit();
        var b = codec.Buf.init(gpa);
        defer b.deinit();
        const at = try proto.begin(&b, 'i');
        proto.end(&b, at);
        try cn.send(b.items());
        const info = cn.await(gpa, .info, 3000) catch "";
        defer if (info.len > 0) gpa.free(info);
        out.print("daemon     running ({s})\n", .{cfg.socket});
        var it = std.mem.splitScalar(u8, info, '\n');
        while (it.next()) |line| if (line.len > 0) out.print("  {s}\n", .{line});
    } else |_| out.print("daemon     not running (no answer on {s})\n", .{cfg.socket});
    out.print("data       {s}\n", .{cfg.data_dir});
    var hb: [32]u8 = undefined;
    var pb: [1024]u8 = undefined;
    if (sys.fileSize(try sys.fmtz(&pb, "{s}/wal", .{cfg.data_dir}))) |w| out.print("wal        {s}\n", .{sys.humanBytes(&hb, @floatFromInt(w))});
    const tiers = [_]store.Tier{ cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15 };
    var projected: f64 = 0;
    out.print("{s:<6} {s:>6} {s:>11} {s:>12} {s:>17}  {s}\n", .{ "tier", "files", "size", "per day", "oldest", "retention" });
    for (tiers) |t| {
        const u = try tierUse(gpa, cfg.data_dir, t, now);
        var b1: [32]u8 = undefined;
        var b2: [32]u8 = undefined;
        var b3: [32]u8 = undefined;
        const per_day: f64 = if (u.full_files > 0) @as(f64, @floatFromInt(u.full_bytes)) / @as(f64, @floatFromInt(u.full_files)) * 86400.0 / @as(f64, @floatFromInt(t.chunk_secs)) else 0;
        projected += per_day * @as(f64, @floatFromInt(@divFloor(t.retention, 86400)));
        out.print("{s:<6} {d:>6} {s:>11} {s:>12} {s:>17}  {d}d\n", .{
            t.name,                                      u.files,
            sys.humanBytes(&b1, @floatFromInt(u.bytes)), if (u.full_files > 0) sys.humanBytes(&b2, per_day) else "-",
            if (u.files > 0) sys.fmtLocal(&b3, u.oldest) else "-", @divFloor(t.retention, 86400),
        });
    }
    var b4: [32]u8 = undefined;
    out.print("full-retention projection: {s} (from complete chunks so far)\n", .{sys.humanBytes(&b4, projected)});
    var jb: [1024]u8 = undefined;
    const jdir = try std.fmt.bufPrint(&jb, "{s}/jobs", .{cfg.data_dir});
    var jbytes: u64 = 0;
    var jfiles: usize = 0;
    if (sys.DirIter.open(jdir)) |it_c| {
        var it = it_c;
        defer it.close();
        while (it.next()) |name| {
            var p2: [1024]u8 = undefined;
            jbytes += sys.fileSize(try sys.fmtz(&p2, "{s}/{s}", .{ jdir, name })) orelse 0;
            jfiles += 1;
        }
    }
    var b5: [32]u8 = undefined;
    if (jfiles > 0) out.print("jobs       {d} files, {s}\n", .{ jfiles, sys.humanBytes(&b5, @floatFromInt(jbytes)) });
}

/// Verify every chunk file: CRC, header and every column decodes. Returns bad count.
pub fn fsck(gpa: Allocator, cfg: *config.Config) !usize {
    var out = sys.Out{};
    defer out.flush();
    const tiers = [_]store.Tier{ cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15 };
    var bad: usize = 0;
    var total: usize = 0;
    var u: std.ArrayList(u64) = .empty;
    defer u.deinit(gpa);
    var cols: std.ArrayList(i64) = .empty;
    defer cols.deinit(gpa);
    for (tiers) |t| {
        var dbuf: [1024]u8 = undefined;
        const dir = store.tierDir(&dbuf, cfg.data_dir, t.name);
        const starts = try store.listChunks(gpa, dir);
        defer gpa.free(starts);
        var nseries: usize = 0;
        for (starts) |s| {
            total += 1;
            const data = store.readChunk(gpa, dir, s) catch {
                out.print("{s}/{d}.vch: unreadable\n", .{ dir, s });
                bad += 1;
                continue;
            };
            defer gpa.free(data);
            const ok = blk: {
                var cr = store.ChunkReader.open(data) catch break :blk false;
                if (cr.start != s or cr.interval != t.interval or cr.slots != t.slots()) {
                    out.print("{s}/{d}.vch: header does not match tier (interval {d}, slots {d})\n", .{ dir, s, cr.interval, cr.slots });
                }
                while (cr.next() catch break :blk false) |e| {
                    try cols.resize(gpa, @as(usize, cr.slots) * e.ncols);
                    var outs: [4][]i64 = undefined;
                    for (0..e.ncols) |k| outs[k] = cols.items[k * cr.slots .. (k + 1) * cr.slots];
                    store.decodeEntry(e, outs[0..e.ncols], &u, gpa) catch break :blk false;
                    nseries += 1;
                }
                break :blk cr.seen == cr.nseries;
            };
            if (!ok) {
                out.print("{s}/{d}.vch: CORRUPT\n", .{ dir, s });
                bad += 1;
            }
        }
        out.print("{s:<4} {d} chunks, {d} series columns checked\n", .{ t.name, starts.len, nseries });
    }
    out.print("{d} of {d} chunk files OK\n", .{ total - bad, total });
    return bad;
}

/// Development: per-series encoded size of one chunk file (`vitals chunk-stats FILE`).
pub fn chunkStats(gpa: Allocator, path: []const u8) !void {
    var pb: [1024]u8 = undefined;
    const data = try sys.readFileAlloc(gpa, try sys.fmtz(&pb, "{s}", .{path}), 256 << 20);
    defer gpa.free(data);
    var cr = try store.ChunkReader.open(data);
    var out = sys.Out{};
    defer out.flush();
    var u: std.ArrayList(u64) = .empty;
    defer u.deinit(gpa);
    const col = try gpa.alloc(i64, @as(usize, cr.slots) * 4);
    defer gpa.free(col);
    var total: usize = 0;
    while (try cr.next()) |e| {
        var outs: [4][]i64 = undefined;
        for (0..e.ncols) |k| outs[k] = col[k * cr.slots .. (k + 1) * cr.slots];
        try store.decodeEntry(e, outs[0..e.ncols], &u, gpa);
        var present: usize = 0;
        var distinct_runs: usize = 0;
        var prev: i64 = codec.MISSING;
        for (outs[0]) |v| {
            if (v != codec.MISSING) present += 1;
            if (v != prev) distinct_runs += 1;
            prev = v;
        }
        // mode byte of the first column (see FORMAT.md)
        const mode = if (e.body.len > 0) e.body[0] else 0;
        out.print("{s:<20} {d:>6} B  {d:>5} present  {d:>5} changes  {d:.2} bits/value  mode {d}\n", .{ e.name, e.body.len, present, distinct_runs, @as(f64, @floatFromInt(e.body.len * 8)) / @as(f64, @floatFromInt(@max(present, 1))), mode });
        total += e.body.len;
    }
    out.print("total {d} B of {d} (header+names {d})\n", .{ total, data.len, data.len - total });
}
