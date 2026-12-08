//! Chunk files, rollup tiers, retention and range queries. See docs/FORMAT.md.
const std = @import("std");
const codec = @import("codec.zig");
const sys = @import("sys.zig");
const Allocator = std.mem.Allocator;
const Buf = codec.Buf;
const MISSING = codec.MISSING;

pub const magic = "VTLC";
pub const version: u16 = 1;
pub const Kind = enum(u8) { raw = 0, rollup = 1 };

/// Rollup columns per series.
pub const col_n = 0;
pub const col_min = 1;
pub const col_avg = 2;
pub const col_max = 3;

pub const Tier = struct {
    name: []const u8,
    interval: u32, // seconds per slot (raw tier: sampling interval)
    chunk_secs: u32,
    retention: i64, // seconds

    pub fn slots(t: Tier) u32 {
        return t.chunk_secs / t.interval;
    }
    pub fn chunkStart(t: Tier, ts: i64) i64 {
        return ts - @mod(ts, @as(i64, t.chunk_secs));
    }
};

pub const Tiers = struct {
    raw: Tier = .{ .name = "raw", .interval = 1, .chunk_secs = 3600, .retention = 30 * 86400 },
    m1: Tier = .{ .name = "1m", .interval = 60, .chunk_secs = 86400, .retention = 2 * 365 * 86400 },
    m15: Tier = .{ .name = "15m", .interval = 900, .chunk_secs = 7 * 86400, .retention = 10 * 365 * 86400 },

    pub fn rollups(t: *const Tiers) [2]Tier {
        return .{ t.m1, t.m15 };
    }
};

// ---------------------------------------------------------------- writer

pub const ChunkWriter = struct {
    out: Buf,
    body: Buf,
    scratch: *codec.Scratch,
    nseries: u32 = 0,
    ncols: u8,

    pub fn init(gpa: Allocator, scratch: *codec.Scratch, kind: Kind, start: i64, interval: u32, slots: u32) !ChunkWriter {
        var w = ChunkWriter{ .out = Buf.init(gpa), .body = Buf.init(gpa), .scratch = scratch, .ncols = if (kind == .raw) 1 else 4 };
        try w.out.bytes(magic);
        try w.out.int(u16, version);
        try w.out.byte(@intFromEnum(kind));
        try w.out.byte(0);
        try w.out.int(i64, start);
        try w.out.int(u32, interval);
        try w.out.int(u32, slots);
        try w.out.int(u32, 0); // nseries, patched in finish
        return w;
    }

    pub fn deinit(w: *ChunkWriter) void {
        w.out.deinit();
        w.body.deinit();
    }

    pub fn addSeries(w: *ChunkWriter, name: []const u8, scale: u32, cols: []const []const i64) !void {
        std.debug.assert(cols.len == w.ncols);
        w.body.clear();
        for (cols) |col| try codec.encodeColumn(w.scratch, &w.body, col);
        try w.out.str(name);
        try w.out.varint(scale);
        try w.out.byte(w.ncols);
        try w.out.varint(w.body.len());
        try w.out.bytes(w.body.items());
        w.nseries += 1;
    }

    /// Patch the series count, append the CRC; returns the encoded file.
    pub fn finish(w: *ChunkWriter) ![]const u8 {
        std.mem.writeInt(u32, w.out.items()[24..28], w.nseries, .little);
        const crc = std.hash.Crc32.hash(w.out.items());
        try w.out.int(u32, crc);
        return w.out.items();
    }
};

pub const header_len = 28;

// ---------------------------------------------------------------- reader

pub const Entry = struct {
    name: []const u8,
    scale: u32,
    ncols: u8,
    body: []const u8,
};

pub const ChunkReader = struct {
    data: []const u8,
    kind: Kind,
    start: i64,
    interval: u32,
    slots: u32,
    nseries: u32,
    r: codec.Reader,
    seen: u32 = 0,

    pub fn open(data: []const u8) codec.Error!ChunkReader {
        if (data.len < header_len + 4) return error.Corrupt;
        if (!std.mem.eql(u8, data[0..4], magic)) return error.Corrupt;
        const body = data[0 .. data.len - 4];
        const crc = std.mem.readInt(u32, data[data.len - 4 ..][0..4], .little);
        if (std.hash.Crc32.hash(body) != crc) return error.Corrupt;
        var r = codec.Reader.init(body);
        _ = try r.take(4);
        if (try r.int(u16) != version) return error.Corrupt;
        const kind = std.enums.fromInt(Kind, try r.byte()) orelse return error.Corrupt;
        _ = try r.byte();
        const start = try r.int(i64);
        const interval = try r.int(u32);
        const slots = try r.int(u32);
        const nseries = try r.int(u32);
        if (interval == 0 or slots == 0 or slots > 1 << 20) return error.Corrupt;
        return .{ .data = data, .kind = kind, .start = start, .interval = interval, .slots = slots, .nseries = nseries, .r = r };
    }

    pub fn next(cr: *ChunkReader) codec.Error!?Entry {
        if (cr.seen >= cr.nseries) return null;
        const name = try cr.r.str();
        const scale = try cr.r.varint();
        const ncols = try cr.r.byte();
        const blen = try cr.r.varint();
        if (blen > cr.r.rest()) return error.Corrupt;
        const body = try cr.r.take(@intCast(blen));
        cr.seen += 1;
        if (ncols != (if (cr.kind == .raw) @as(u8, 1) else 4)) return error.Corrupt;
        return .{ .name = name, .scale = @intCast(@min(scale, std.math.maxInt(u32))), .ncols = ncols, .body = body };
    }

    pub fn end(cr: *const ChunkReader) i64 {
        return cr.start + @as(i64, cr.slots) * cr.interval;
    }
};

/// Decode all columns of an entry. `outs.len` must equal e.ncols, each of slot length.
pub fn decodeEntry(e: Entry, outs: [][]i64, u: *std.ArrayList(u64), gpa: Allocator) codec.Error!void {
    var r = codec.Reader.init(e.body);
    for (outs) |o| try codec.decodeColumn(&r, o, u, gpa);
}

// ---------------------------------------------------------------- paths

pub fn tierDir(buf: []u8, root: []const u8, tier: []const u8) []const u8 {
    return std.fmt.bufPrint(buf, "{s}/{s}", .{ root, tier }) catch unreachable;
}

pub fn chunkName(buf: []u8, start: i64) []const u8 {
    return std.fmt.bufPrint(buf, "{d}.vch", .{start}) catch unreachable;
}

/// Parse "<start>.vch".
pub fn parseChunkName(name: []const u8) ?i64 {
    if (!std.mem.endsWith(u8, name, ".vch")) return null;
    return std.fmt.parseInt(i64, name[0 .. name.len - 4], 10) catch null;
}

/// Sorted chunk start times in a tier directory.
pub fn listChunks(gpa: Allocator, dir: []const u8) ![]i64 {
    var list: std.ArrayList(i64) = .empty;
    errdefer list.deinit(gpa);
    var it = sys.DirIter.open(dir) orelse return list.toOwnedSlice(gpa);
    defer it.close();
    while (it.next()) |name| {
        if (parseChunkName(name)) |s| try list.append(gpa, s);
    }
    std.mem.sort(i64, list.items, {}, std.sort.asc(i64));
    return list.toOwnedSlice(gpa);
}

pub fn readChunk(gpa: Allocator, dir: []const u8, start: i64) ![]u8 {
    var pbuf: [1024]u8 = undefined;
    const p = try sys.fmtz(&pbuf, "{s}/{d}.vch", .{ dir, start });
    return sys.readFileAlloc(gpa, p, 256 << 20);
}

// ---------------------------------------------------------------- batch

/// Deferred durable writes, for `import-host-telemetry` (see "Durability" in
/// docs/FORMAT.md). A chunk written through a batch goes to its temp file
/// `.tmp-<name>` with no sync and is not renamed; reads of it through the
/// batch (`path`) see the temp file. `flush` full-syncs every pending temp
/// file once, then renames the rollup-tier files and full-syncs their
/// directories, then renames the raw chunks and full-syncs the raw
/// directory. So until a flush the store is unchanged, a crash in a flush
/// can leave rollups updated for raw hours that are still missing (an
/// import run again writes those hours and the same buckets again) but
/// never a raw chunk whose rollups were not written, and no rename can
/// become durable ahead of its file's data. `deinit` without a flush
/// deletes the pending temp files.
pub const Batch = struct {
    gpa: Allocator,
    root: []const u8,
    pending: std.ArrayList(Pending) = .empty,

    const Pending = struct { dir: []u8, name: []u8 };

    /// Import flushes, at a whole raw hour or a whole source file, once this
    /// many files are pending: about ten days of raw hours with their
    /// rollups. Bounds the temp files, the batch's memory and the imported
    /// data a crash can lose.
    pub const limit = 256;

    pub fn init(gpa: Allocator, root: []const u8) Batch {
        return .{ .gpa = gpa, .root = root };
    }

    pub fn deinit(b: *Batch) void {
        for (b.pending.items) |p| {
            var buf: [1024]u8 = undefined;
            if (sys.fmtz(&buf, "{s}/.tmp-{s}", .{ p.dir, p.name })) |t| sys.unlink(t) else |_| {}
        }
        b.clear();
        b.pending.deinit(b.gpa);
    }

    fn clear(b: *Batch) void {
        for (b.pending.items) |p| {
            b.gpa.free(p.dir);
            b.gpa.free(p.name);
        }
        b.pending.clearRetainingCapacity();
    }

    fn find(b: *const Batch, dir: []const u8, name: []const u8) bool {
        for (b.pending.items) |p| if (std.mem.eql(u8, p.dir, dir) and std.mem.eql(u8, p.name, name)) return true;
        return false;
    }

    /// The file to read for dir/name: its pending temp file, or itself.
    pub fn path(b: *const Batch, buf: []u8, dir: []const u8, name: []const u8) sys.Error![:0]const u8 {
        if (b.find(dir, name)) return sys.fmtz(buf, "{s}/.tmp-{s}", .{ dir, name });
        return sys.fmtz(buf, "{s}/{s}", .{ dir, name });
    }

    pub fn write(b: *Batch, dir: []const u8, name: []const u8, data: []const u8) !void {
        var tbuf: [1024]u8 = undefined;
        const tmp = try sys.fmtz(&tbuf, "{s}/.tmp-{s}", .{ dir, name });
        const known = b.find(dir, name);
        if (!known) {
            try b.pending.ensureUnusedCapacity(b.gpa, 1);
            const d = try b.gpa.dupe(u8, dir);
            errdefer b.gpa.free(d);
            const n = try b.gpa.dupe(u8, name);
            b.pending.appendAssumeCapacity(.{ .dir = d, .name = n });
        }
        const fd = try sys.openFlags(tmp, .{ .ACCMODE = .WRONLY, .CREAT = true, .TRUNC = true }, 0o600);
        defer sys.close(fd);
        try sys.writeAll(fd, data);
    }

    pub fn flush(b: *Batch) !void {
        if (b.pending.items.len == 0) return;
        var rbuf: [1024]u8 = undefined;
        const raw_dir = tierDir(&rbuf, b.root, "raw");
        for (b.pending.items) |p| {
            var buf: [1024]u8 = undefined;
            try sys.fsyncPath(try sys.fmtz(&buf, "{s}/.tmp-{s}", .{ p.dir, p.name }));
        }
        sys.fsyncDir(b.root); // tier directories this import created
        for ([_]bool{ false, true }) |raw| {
            for (b.pending.items) |p| {
                if (std.mem.eql(u8, p.dir, raw_dir) != raw) continue;
                var tbuf: [1024]u8 = undefined;
                var fbuf: [1024]u8 = undefined;
                const tmp = try sys.fmtz(&tbuf, "{s}/.tmp-{s}", .{ p.dir, p.name });
                const final = try sys.fmtz(&fbuf, "{s}/{s}", .{ p.dir, p.name });
                if (sys.c.rename(tmp.ptr, final.ptr) != 0) return sys.errnoErr();
            }
            for (b.pending.items, 0..) |p, i| {
                if (std.mem.eql(u8, p.dir, raw_dir) != raw) continue;
                var seen = false;
                for (b.pending.items[0..i]) |q| seen = seen or std.mem.eql(u8, q.dir, p.dir);
                if (!seen) sys.fsyncDir(p.dir);
            }
        }
        b.clear();
    }
};

fn writeChunk(batch: ?*Batch, dir: []const u8, name: []const u8, data: []const u8) !void {
    if (batch) |b| return b.write(dir, name, data);
    return sys.writeAtomic(dir, name, data);
}

fn readChunkIn(gpa: Allocator, batch: ?*Batch, dir: []const u8, start: i64) ![]u8 {
    const b = batch orelse return readChunk(gpa, dir, start);
    var nbuf: [64]u8 = undefined;
    var pbuf: [1024]u8 = undefined;
    return sys.readFileAlloc(gpa, try b.path(&pbuf, dir, chunkName(&nbuf, start)), 256 << 20);
}

// ---------------------------------------------------------------- rollups

/// One raw series as input to rollups (slots at raw interval).
pub const RawSeries = struct {
    name: []const u8,
    scale: u32,
    vals: []const i64,
};

/// Merge buckets computed from a raw window into the rollup chunk for `tier`.
/// The raw window starts at `raw_start` with `raw_interval` seconds per slot.
/// Rewrites the tier chunk atomically. Streams one series at a time.
pub fn rollupInto(
    gpa: Allocator,
    scratch: *codec.Scratch,
    root: []const u8,
    tier: Tier,
    raw_start: i64,
    raw_interval: u32,
    raw: []const RawSeries,
    batch: ?*Batch,
) !void {
    var dbuf: [1024]u8 = undefined;
    const dir = tierDir(&dbuf, root, tier.name);
    try sys.mkdirp(dir);
    const cstart = tier.chunkStart(raw_start);
    const slots = tier.slots();
    const raw_len: usize = if (raw.len > 0) raw[0].vals.len else 0;
    const raw_end = raw_start + @as(i64, @intCast(raw_len)) * raw_interval;

    const old_data: ?[]u8 = readChunkIn(gpa, batch, dir, cstart) catch null;
    defer if (old_data) |d| gpa.free(d);
    var old: ?ChunkReader = null;
    if (old_data) |d| {
        old = ChunkReader.open(d) catch blk: {
            preserveCorrupt(dir, cstart);
            break :blk null;
        };
        if (old) |o| if (o.slots != slots or o.interval != tier.interval or o.start != cstart or o.kind != .rollup) {
            preserveCorrupt(dir, cstart);
            old = null;
        };
    }

    var w = try ChunkWriter.init(gpa, scratch, .rollup, cstart, tier.interval, slots);
    defer w.deinit();
    const colbuf = try gpa.alloc(i64, 4 * @as(usize, slots));
    defer gpa.free(colbuf);
    var cols: [4][]i64 = .{ colbuf[0..slots], colbuf[slots .. 2 * slots], colbuf[2 * slots .. 3 * slots], colbuf[3 * slots ..] };
    var u: std.ArrayList(u64) = .empty;
    defer u.deinit(gpa);
    const used = try gpa.alloc(bool, raw.len);
    defer gpa.free(used);
    @memset(used, false);

    if (old) |*o| {
        while (o.next() catch null) |e| {
            decodeEntry(e, &cols, &u, gpa) catch continue;
            var scale = e.scale;
            for (raw, 0..) |rs, i| {
                if (!used[i] and std.mem.eql(u8, rs.name, e.name)) {
                    used[i] = true;
                    bucketize(&cols, cstart, tier.interval, rs.vals, raw_start, raw_interval, e.scale, rs.scale);
                    scale = e.scale;
                    break;
                }
            }
            try w.addSeries(e.name, scale, &cols);
        }
    }
    for (raw, 0..) |rs, i| {
        if (used[i]) continue;
        var all_missing = true;
        for (rs.vals) |v| if (v != MISSING) {
            all_missing = false;
            break;
        };
        if (all_missing) continue;
        for (&cols) |col| @memset(col, MISSING);
        bucketize(&cols, cstart, tier.interval, rs.vals, raw_start, raw_interval, rs.scale, rs.scale);
        try w.addSeries(rs.name, rs.scale, &cols);
    }
    _ = raw_end;
    var nbuf: [64]u8 = undefined;
    try writeChunk(batch, dir, chunkName(&nbuf, cstart), try w.finish());
}

/// Pre-aggregated buckets for one series (e.g. imported rollups): `n`, `min`,
/// `avg`, `max` at `interval` seconds per bucket starting at `start`; buckets
/// with n <= 0 are absent.
pub const BucketSeries = struct {
    name: []const u8,
    scale: u32,
    start: i64,
    interval: u32,
    n: []const i64,
    min: []const i64,
    avg: []const i64,
    max: []const i64,
};

/// Merge pre-aggregated buckets into the `tier` chunk(s) they fall in.
/// Input buckets are combined into tier buckets (n summed, n-weighted avg,
/// min of mins, max of maxes); tier buckets that receive input are replaced,
/// others are kept. `in.interval` must divide `tier.interval`.
pub fn mergeBuckets(gpa: Allocator, scratch: *codec.Scratch, root: []const u8, tier: Tier, in: []const BucketSeries, batch: ?*Batch) !void {
    if (in.len == 0) return;
    var dbuf: [1024]u8 = undefined;
    const dir = tierDir(&dbuf, root, tier.name);
    try sys.mkdirp(dir);
    // chunk range covered by the input
    var lo: i64 = std.math.maxInt(i64);
    var hi: i64 = std.math.minInt(i64);
    for (in) |bs| {
        if (bs.n.len == 0 or !sys.saneTime(bs.start)) continue;
        lo = @min(lo, tier.chunkStart(bs.start));
        hi = @max(hi, tier.chunkStart(bs.start +| @as(i64, @intCast(bs.n.len - 1)) *| bs.interval));
    }
    if (lo > hi) return;
    const slots = tier.slots();
    const colbuf = try gpa.alloc(i64, 4 * @as(usize, slots));
    defer gpa.free(colbuf);
    var cols: [4][]i64 = .{ colbuf[0..slots], colbuf[slots .. 2 * slots], colbuf[2 * slots .. 3 * slots], colbuf[3 * slots ..] };
    const sums = try gpa.alloc(f64, slots);
    defer gpa.free(sums);
    const hit = try gpa.alloc(bool, slots);
    defer gpa.free(hit);
    var u: std.ArrayList(u64) = .empty;
    defer u.deinit(gpa);
    const used = try gpa.alloc(bool, in.len);
    defer gpa.free(used);
    var cstart = lo;
    while (cstart <= hi) : (cstart += tier.chunk_secs) {
        const old_data: ?[]u8 = readChunkIn(gpa, batch, dir, cstart) catch null;
        defer if (old_data) |d| gpa.free(d);
        var old: ?ChunkReader = null;
        if (old_data) |d| {
            old = ChunkReader.open(d) catch blk: {
                preserveCorrupt(dir, cstart);
                break :blk null;
            };
            if (old) |o| if (o.slots != slots or o.interval != tier.interval or o.start != cstart or o.kind != .rollup) {
                preserveCorrupt(dir, cstart);
                old = null;
            };
        }
        var w = try ChunkWriter.init(gpa, scratch, .rollup, cstart, tier.interval, slots);
        defer w.deinit();
        @memset(used, false);
        var any = false;
        if (old) |*o| {
            while (o.next() catch null) |e| {
                decodeEntry(e, &cols, &u, gpa) catch continue;
                for (in, 0..) |bs, i| if (!used[i] and std.mem.eql(u8, bs.name, e.name)) {
                    used[i] = true;
                    _ = combine(&cols, sums, hit, cstart, tier.interval, bs, e.scale);
                };
                try w.addSeries(e.name, e.scale, &cols);
                any = true;
            }
        }
        for (in, 0..) |bs, i| {
            if (used[i]) continue;
            for (&cols) |col| @memset(col, MISSING);
            if (!combine(&cols, sums, hit, cstart, tier.interval, bs, bs.scale)) continue;
            try w.addSeries(bs.name, bs.scale, &cols);
            any = true;
        }
        if (!any) continue;
        var nbuf: [64]u8 = undefined;
        try writeChunk(batch, dir, chunkName(&nbuf, cstart), try w.finish());
    }
}

/// Fold `bs` into rollup columns of the chunk at `cstart`, replacing every
/// bucket it has data for; returns whether any bucket received data.
/// `sums` and `hit` are scratch of slot length.
fn combine(cols: *[4][]i64, sums: []f64, hit: []bool, cstart: i64, interval: u32, bs: BucketSeries, to_scale: u32) bool {
    const slots = cols[0].len;
    const cend = cstart + @as(i64, @intCast(slots)) * interval;
    @memset(sums, 0);
    @memset(hit, false);
    var touched = false;
    if (!sys.saneTime(bs.start)) return false;
    for (bs.n, 0..) |n, i| {
        if (n <= 0) continue;
        const t = bs.start + @as(i64, @intCast(i)) * bs.interval;
        if (t < cstart or t >= cend) continue;
        const b: usize = @intCast(@divFloor(t - cstart, interval));
        if (!hit[b]) {
            hit[b] = true;
            cols[col_n][b] = 0;
            cols[col_min][b] = std.math.maxInt(i64);
            cols[col_max][b] = std.math.minInt(i64);
        }
        cols[col_n][b] +|= n;
        cols[col_min][b] = @min(cols[col_min][b], rescale(bs.min[i], bs.scale, to_scale));
        cols[col_max][b] = @max(cols[col_max][b], rescale(bs.max[i], bs.scale, to_scale));
        sums[b] += @as(f64, @floatFromInt(rescale(bs.avg[i], bs.scale, to_scale))) * @as(f64, @floatFromInt(n));
        touched = true;
    }
    for (0..slots) |b| {
        if (hit[b]) cols[col_avg][b] = sys.satI64(@round(sums[b] / @as(f64, @floatFromInt(cols[col_n][b]))));
    }
    return touched;
}

/// Convert a scaled value between scales. Scales come from disk, so a
/// corrupt one (0, or a huge ratio) saturates instead of panicking.
pub fn rescale(v: i64, from: u32, to: u32) i64 {
    if (from == to) return v;
    const f = @as(f64, @floatFromInt(v)) * @as(f64, @floatFromInt(to)) / @as(f64, @floatFromInt(from));
    return sys.satI64(@round(f));
}

/// Overwrite the buckets covered by the raw window with n/min/avg/max of raw values.
fn bucketize(cols: *[4][]i64, cstart: i64, interval: u32, vals: []const i64, raw_start: i64, raw_interval: u32, to_scale: u32, from_scale: u32) void {
    const slots = cols[0].len;
    var i: usize = 0;
    while (i < vals.len) {
        const t = raw_start + @as(i64, @intCast(i)) * raw_interval;
        const b_i = @divFloor(t - cstart, interval);
        const b_end_t = cstart + (b_i + 1) * interval;
        var n: i64 = 0;
        var lo: i64 = std.math.maxInt(i64);
        var hi: i64 = std.math.minInt(i64);
        var sum: i128 = 0;
        while (i < vals.len and raw_start + @as(i64, @intCast(i)) * raw_interval < b_end_t) : (i += 1) {
            const v = vals[i];
            if (v == MISSING) continue;
            n += 1;
            lo = @min(lo, v);
            hi = @max(hi, v);
            sum += v;
        }
        if (b_i < 0 or b_i >= slots) continue;
        const b: usize = @intCast(b_i);
        if (n == 0) {
            // keep whatever an earlier merge stored for this bucket
            continue;
        }
        const avg: i64 = @intCast(@divFloor(sum * 2 + n, 2 * @as(i128, n)));
        cols[col_n][b] = n;
        cols[col_min][b] = rescale(lo, from_scale, to_scale);
        cols[col_avg][b] = rescale(avg, from_scale, to_scale);
        cols[col_max][b] = rescale(hi, from_scale, to_scale);
    }
}

/// Move an unreadable chunk aside (name.bad) instead of overwriting it.
pub fn preserveCorrupt(dir: []const u8, start: i64) void {
    var a: [1024]u8 = undefined;
    var b: [1024]u8 = undefined;
    const from = sys.fmtz(&a, "{s}/{d}.vch", .{ dir, start }) catch return;
    const to = sys.fmtz(&b, "{s}/{d}.vch.bad", .{ dir, start }) catch return;
    _ = sys.c.rename(from.ptr, to.ptr);
}

// ---------------------------------------------------------------- retention

/// Delete chunks whose whole span is older than now - retention. Returns count removed.
pub fn applyRetention(gpa: Allocator, root: []const u8, tier: Tier, now: i64) !usize {
    var dbuf: [1024]u8 = undefined;
    const dir = tierDir(&dbuf, root, tier.name);
    const starts = try listChunks(gpa, dir);
    defer gpa.free(starts);
    var removed: usize = 0;
    for (starts) |s| {
        if (s +| tier.chunk_secs <= now - tier.retention) {
            var pbuf: [1024]u8 = undefined;
            const p = try sys.fmtz(&pbuf, "{s}/{d}.vch", .{ dir, s });
            sys.unlink(p);
            removed += 1;
        }
    }
    return removed;
}

// ---------------------------------------------------------------- queries

pub const Agg = struct {
    n: i64 = 0,
    min: i64 = std.math.maxInt(i64),
    max: i64 = std.math.minInt(i64),
    sum: f64 = 0,

    pub fn addRaw(a: *Agg, v: i64) void {
        a.n += 1;
        a.min = @min(a.min, v);
        a.max = @max(a.max, v);
        a.sum += @floatFromInt(v);
    }
    pub fn addRollup(a: *Agg, n: i64, lo: i64, mean: i64, hi: i64) void {
        a.n +|= n; // n comes from disk
        a.min = @min(a.min, lo);
        a.max = @max(a.max, hi);
        a.sum += @as(f64, @floatFromInt(mean)) * @as(f64, @floatFromInt(n));
    }
    pub fn avg(a: Agg) ?f64 {
        if (a.n == 0) return null;
        return a.sum / @as(f64, @floatFromInt(a.n));
    }
};

pub const SeriesResult = struct {
    name: []const u8,
    scale: u32 = 1,
    aggs: []Agg,
};

pub const Result = struct {
    gpa: Allocator,
    start: i64,
    step: u32,
    nb: usize,
    series: []SeriesResult,
    tier: []const u8,

    pub fn deinit(r: *Result) void {
        for (r.series) |s| {
            r.gpa.free(s.aggs);
            r.gpa.free(s.name);
        }
        r.gpa.free(r.series);
    }

    pub fn find(r: *const Result, name: []const u8) ?*const SeriesResult {
        for (r.series) |*s| if (std.mem.eql(u8, s.name, name)) return s;
        return null;
    }

    /// Add raw slots (e.g. from the in-memory open chunk) into the buckets.
    pub fn addRawSlots(r: *Result, si: usize, start: i64, interval: u32, vals: anytype, scale: u32) void {
        const s = &r.series[si];
        if (s.scale == 0) s.scale = scale;
        for (vals, 0..) |v_any, i| {
            const v: i64 = v_any;
            if (v == MISSING or v == std.math.minInt(i32)) continue;
            const t = start +| @as(i64, @intCast(i)) *| interval;
            if (t < r.start) continue;
            const b = @divFloor(std.math.sub(i64, t, r.start) catch continue, @as(i64, r.step));
            if (b >= r.nb) continue;
            s.aggs[@intCast(b)].addRaw(rescale(v, scale, s.scale));
        }
    }
};

pub fn newResult(gpa: Allocator, names: []const []const u8, start: i64, end: i64, step_in: u32, tier: []const u8) !Result {
    const step: u32 = @max(step_in, 1);
    // saturating: start and end may come from a client or the command line
    const span = @max(end -| start, 0);
    const nb: usize = @intCast(@divFloor(span, step) + @intFromBool(@mod(span, step) != 0));
    const series = try gpa.alloc(SeriesResult, names.len);
    for (names, series) |n, *s| {
        s.* = .{ .name = try gpa.dupe(u8, n), .scale = 0, .aggs = try gpa.alloc(Agg, nb) };
        @memset(s.aggs, .{});
    }
    return .{ .gpa = gpa, .start = start, .step = step, .nb = nb, .series = series, .tier = tier };
}

/// Choose the coarsest tier with slot interval <= step that still retains `start`.
pub fn pickTier(tiers: *const Tiers, start: i64, step: u32, now: i64) Tier {
    const all = [_]Tier{ tiers.raw, tiers.m1, tiers.m15 };
    var i: usize = all.len;
    while (i > 0) {
        i -= 1;
        const t = all[i];
        if (t.interval <= step and start >= now - t.retention) return t;
    }
    // Step finer than any tier that still holds the data: use the finest that does.
    for (all) |t| if (start >= now - t.retention) return t;
    return tiers.m15;
}

/// Fill `res` from chunk files of `tier` under root.
pub fn queryFiles(gpa: Allocator, root: []const u8, tier: Tier, res: *Result) !void {
    var dbuf: [1024]u8 = undefined;
    const dir = tierDir(&dbuf, root, tier.name);
    const starts = try listChunks(gpa, dir);
    defer gpa.free(starts);
    const end = res.start +| @as(i64, @intCast(res.nb)) *| res.step;
    var cols_buf: std.ArrayList(i64) = .empty;
    defer cols_buf.deinit(gpa);
    var u: std.ArrayList(u64) = .empty;
    defer u.deinit(gpa);
    for (starts) |s| {
        if (s >= end or s +| tier.chunk_secs <= res.start) continue;
        const data = readChunk(gpa, dir, s) catch continue;
        defer gpa.free(data);
        var cr = ChunkReader.open(data) catch continue;
        // A CRC-valid header with an absurd start (far from the file name)
        // would overflow the slot times below; it cannot hold real data.
        if (!sys.saneTime(cr.start)) continue;
        while (cr.next() catch null) |e| {
            const si = blk: {
                for (res.series, 0..) |rs, i| if (std.mem.eql(u8, rs.name, e.name)) break :blk i;
                continue;
            };
            const slots: usize = cr.slots;
            try cols_buf.resize(gpa, slots * e.ncols);
            var outs: [4][]i64 = undefined;
            for (0..e.ncols) |k| outs[k] = cols_buf.items[k * slots .. (k + 1) * slots];
            decodeEntry(e, outs[0..e.ncols], &u, gpa) catch continue;
            const sr = &res.series[si];
            if (sr.scale == 0) sr.scale = e.scale;
            for (0..slots) |i| {
                const t = cr.start + @as(i64, @intCast(i)) * cr.interval;
                if (t < res.start or t >= end) continue;
                const off = std.math.sub(i64, t, res.start) catch continue;
                const b: usize = @intCast(@divFloor(off, @as(i64, res.step)));
                if (b >= res.nb) continue;
                if (cr.kind == .raw) {
                    const v = outs[0][i];
                    if (v == MISSING) continue;
                    sr.aggs[b].addRaw(rescale(v, e.scale, sr.scale));
                } else {
                    const n = outs[col_n][i];
                    if (n == MISSING or n <= 0) continue;
                    sr.aggs[b].addRollup(n, rescale(outs[col_min][i], e.scale, sr.scale), rescale(outs[col_avg][i], e.scale, sr.scale), rescale(outs[col_max][i], e.scale, sr.scale));
                }
            }
        }
    }
}

// ---------------------------------------------------------------- tests

const testing = std.testing;

pub fn tmpDir(buf: []u8, tag: []const u8) ![]const u8 {
    const base = sys.getenv("TMPDIR") orelse "/tmp";
    const p = try std.fmt.bufPrint(buf, "{s}/vitals-test-{s}-{d}-{d}", .{ std.mem.trimEnd(u8, base, "/"), tag, sys.c.getpid(), @as(u64, @truncate(sys.monoNs())) });
    try sys.mkdirp(p);
    return p;
}

pub fn rmTree(path: []const u8) void {
    var it = sys.DirIter.open(path) orelse return;
    var names: [256][256]u8 = undefined;
    var lens: [256]usize = undefined;
    var n: usize = 0;
    while (it.next()) |name| {
        if (n == names.len) break;
        @memcpy(names[n][0..name.len], name);
        lens[n] = name.len;
        n += 1;
    }
    it.close();
    for (0..n) |i| {
        var buf: [1024]u8 = undefined;
        const p = sys.fmtz(&buf, "{s}/{s}", .{ path, names[i][0..lens[i]] }) catch continue;
        if (sys.c.unlink(p.ptr) != 0) rmTree(p);
    }
    var buf: [1024]u8 = undefined;
    const p = sys.z(&buf, path) catch return;
    _ = sys.c.rmdir(p.ptr);
}

test "chunk write/read round trip and crc" {
    const gpa = testing.allocator;
    var s = codec.Scratch.init(gpa);
    defer s.deinit();
    var w = try ChunkWriter.init(gpa, &s, .raw, 3600, 1, 3600);
    defer w.deinit();
    var a: [3600]i64 = undefined;
    for (&a, 0..) |*v, i| v.* = @intCast(i % 100);
    var b: [3600]i64 = undefined;
    @memset(&b, MISSING);
    b[5] = -7;
    try w.addSeries("cpu", 10, &.{&a});
    try w.addSeries("n.eth0.rx", 1, &.{&b});
    const data = try w.finish();
    var cr = try ChunkReader.open(data);
    try testing.expectEqual(@as(u32, 2), cr.nseries);
    var out: [3600]i64 = undefined;
    var u: std.ArrayList(u64) = .empty;
    defer u.deinit(gpa);
    var outs = [_][]i64{&out};
    const e1 = (try cr.next()).?;
    try testing.expectEqualStrings("cpu", e1.name);
    try testing.expectEqual(@as(u32, 10), e1.scale);
    try decodeEntry(e1, &outs, &u, gpa);
    try testing.expectEqualSlices(i64, &a, &out);
    const e2 = (try cr.next()).?;
    try decodeEntry(e2, &outs, &u, gpa);
    try testing.expectEqualSlices(i64, &b, &out);
    try testing.expect((try cr.next()) == null);
    // flip a byte: CRC must catch it
    const copy = try gpa.dupe(u8, data);
    defer gpa.free(copy);
    copy[40] ^= 0x10;
    try testing.expectError(error.Corrupt, ChunkReader.open(copy));
}

test "rollups merge hours and queries read them" {
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const root = try tmpDir(&pbuf, "rollup");
    defer rmTree(root);
    var s = codec.Scratch.init(gpa);
    defer s.deinit();
    const tiers = Tiers{};
    const day: i64 = 1_796_515_200; // a UTC midnight
    var vals: [3600]i64 = undefined;
    // hour 0: ramp 0..3599 ; hour 1: constant 50 with a gap
    for (&vals, 0..) |*v, i| v.* = @intCast(i);
    try rollupInto(gpa, &s, root, tiers.m1, day, 1, &.{.{ .name = "x", .scale = 1, .vals = &vals }}, null);
    try rollupInto(gpa, &s, root, tiers.m15, day, 1, &.{.{ .name = "x", .scale = 1, .vals = &vals }}, null);
    for (&vals, 0..) |*v, i| v.* = if (i < 600) MISSING else 50;
    try rollupInto(gpa, &s, root, tiers.m1, day + 3600, 1, &.{ .{ .name = "x", .scale = 1, .vals = &vals }, .{ .name = "y", .scale = 10, .vals = &vals } }, null);

    var res = try newResult(gpa, &.{ "x", "y", "z" }, day, day + 7200, 60, "1m");
    defer res.deinit();
    try queryFiles(gpa, root, tiers.m1, &res);
    const x = res.find("x").?;
    try testing.expectEqual(@as(i64, 60), x.aggs[0].n);
    try testing.expectEqual(@as(i64, 0), x.aggs[0].min);
    try testing.expectEqual(@as(i64, 59), x.aggs[0].max);
    try testing.expectApproxEqAbs(@as(f64, 29.5), x.aggs[0].avg().?, 0.51);
    try testing.expectEqual(@as(i64, 0), x.aggs[60].n); // gap in hour 1
    try testing.expectEqual(@as(i64, 50), x.aggs[70].min);
    const y = res.find("y").?;
    try testing.expectEqual(@as(u32, 10), y.scale);
    try testing.expectEqual(@as(i64, 0), y.aggs[0].n);
    try testing.expectEqual(@as(i64, 60), y.aggs[100].n);
    try testing.expectEqual(@as(i64, 0), res.find("z").?.aggs[0].n);

    // 15m tier, one bucket of 900 at 2h step
    var r2 = try newResult(gpa, &.{"x"}, day, day + 3600, 3600, "15m");
    defer r2.deinit();
    try queryFiles(gpa, root, tiers.m15, &r2);
    try testing.expectEqual(@as(i64, 3600), r2.series[0].aggs[0].n);
    try testing.expectEqual(@as(i64, 3599), r2.series[0].aggs[0].max);
    try testing.expectApproxEqAbs(@as(f64, 1799.5), r2.series[0].aggs[0].avg().?, 0.6);

    // retention removes old 1m day files
    var t2 = tiers.m1;
    t2.retention = 86400;
    try testing.expectEqual(@as(usize, 0), try applyRetention(gpa, root, t2, day + 86400 + 100));
    try testing.expectEqual(@as(usize, 1), try applyRetention(gpa, root, t2, day + 2 * 86400 + 100));
}

test "a batch changes nothing until flush, then renames everything" {
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const root = try tmpDir(&pbuf, "batch");
    defer rmTree(root);
    var s = codec.Scratch.init(gpa);
    defer s.deinit();
    const tiers = Tiers{};
    const day: i64 = 1_796_515_200;
    var vals: [3600]i64 = undefined;
    for (&vals, 0..) |*v, i| v.* = @intCast(i);
    const raw = [_]RawSeries{.{ .name = "x", .scale = 1, .vals = &vals }};
    // the same hours unbatched, as the reference
    var rb: [512]u8 = undefined;
    const ref = try tmpDir(&rb, "batchref");
    defer rmTree(ref);
    for (0..2) |k| {
        const h = day + @as(i64, @intCast(k)) * 3600;
        try rollupInto(gpa, &s, ref, tiers.m1, h, 1, &raw, null);
        try rollupInto(gpa, &s, ref, tiers.m15, h, 1, &raw, null);
    }
    var db: [1024]u8 = undefined;
    const m1 = tierDir(&db, root, "1m");
    var nb: [64]u8 = undefined;
    const name = chunkName(&nb, day);
    var fb: [1024]u8 = undefined;
    const final = try sys.fmtz(&fb, "{s}/{s}", .{ m1, name });
    {
        // dropped without a flush: no chunk, no temp file left
        var b = Batch.init(gpa, root);
        try rollupInto(gpa, &s, root, tiers.m1, day, 1, &raw, &b);
        try testing.expect(!sys.exists(final));
        b.deinit();
        const left = try listChunks(gpa, m1);
        defer gpa.free(left);
        try testing.expectEqual(@as(usize, 0), left.len);
        var tb: [1024]u8 = undefined;
        try testing.expect(!sys.exists(try sys.fmtz(&tb, "{s}/.tmp-{s}", .{ m1, name })));
    }
    var b = Batch.init(gpa, root);
    defer b.deinit();
    for (0..2) |k| {
        const h = day + @as(i64, @intCast(k)) * 3600;
        try rollupInto(gpa, &s, root, tiers.m1, h, 1, &raw, &b);
        try rollupInto(gpa, &s, root, tiers.m15, h, 1, &raw, &b);
    }
    try testing.expectEqual(@as(usize, 2), b.pending.items.len); // one file per tier, rewritten
    try testing.expect(!sys.exists(final));
    try b.flush();
    try testing.expectEqual(@as(usize, 0), b.pending.items.len);
    for ([_][]const u8{ "1m", "15m" }, [_]i64{ day, tiers.m15.chunkStart(day) }) |tn, cs| {
        var d1: [1024]u8 = undefined;
        var d2: [1024]u8 = undefined;
        const got = try readChunk(gpa, tierDir(&d1, root, tn), cs);
        defer gpa.free(got);
        const want = try readChunk(gpa, tierDir(&d2, ref, tn), cs);
        defer gpa.free(want);
        try testing.expectEqualSlices(u8, want, got);
    }
}

test "pickTier" {
    const t = Tiers{};
    const now: i64 = 1_800_000_000;
    try testing.expectEqualStrings("raw", pickTier(&t, now - 3600, 1, now).name);
    try testing.expectEqualStrings("1m", pickTier(&t, now - 86400, 120, now).name);
    try testing.expectEqualStrings("1m", pickTier(&t, now - 40 * 86400, 1, now).name);
    try testing.expectEqualStrings("15m", pickTier(&t, now - 30 * 86400, 3600, now).name);
}

test "mergeBuckets folds 1m buckets into the 15m tier" {
    const gpa = std.testing.allocator;
    var pbuf: [512]u8 = undefined;
    const root = try tmpDir(&pbuf, "merge");
    defer rmTree(root);
    var scratch = codec.Scratch.init(gpa);
    defer scratch.deinit();
    const tiers = Tiers{};
    const start: i64 = 1_796_601_600; // multiple of 900 and 60
    var n: [30]i64 = undefined;
    var mn: [30]i64 = undefined;
    var av: [30]i64 = undefined;
    var mx: [30]i64 = undefined;
    for (0..30) |i| {
        n[i] = 60;
        mn[i] = @intCast(i);
        av[i] = @intCast(10 + i);
        mx[i] = @intCast(100 + i);
    }
    n[5] = 0; // a gap
    const bs = [_]BucketSeries{.{ .name = "cpu", .scale = 10, .start = start, .interval = 60, .n = &n, .min = &mn, .avg = &av, .max = &mx }};
    try mergeBuckets(gpa, &scratch, root, tiers.m15, &bs, null);
    var res = try newResult(gpa, &.{"cpu"}, start, start + 1800, 900, "15m");
    defer res.deinit();
    try queryFiles(gpa, root, tiers.m15, &res);
    const s = res.find("cpu").?;
    try std.testing.expectEqual(@as(i64, 14 * 60), s.aggs[0].n);
    try std.testing.expectEqual(@as(i64, 0), s.aggs[0].min);
    try std.testing.expectEqual(@as(i64, 114), s.aggs[0].max);
    try std.testing.expectEqual(@as(i64, 15 * 60), s.aggs[1].n);
    try std.testing.expectEqual(@as(i64, 129), s.aggs[1].max);
    // avg of 10..24 without 15 -> (sum(10..24) - 15) / 14
    const want: f64 = @as(f64, @floatFromInt(@as(i64, 255 - 15))) / 14.0;
    try std.testing.expectApproxEqAbs(want, s.aggs[0].sum / @as(f64, @floatFromInt(s.aggs[0].n)), 0.5);
}

test "queries survive CRC-valid chunks with scale 0 or an absurd start" {
    // regressions: rescale from scale 0 panicked ("integer part of floating
    // point value out of bounds"), and a header start near maxInt(i64)
    // overflowed `cr.start + i * interval`; both reach export and daemon queries
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const root = try tmpDir(&pbuf, "badchunks");
    defer rmTree(root);
    var s = codec.Scratch.init(gpa);
    defer s.deinit();
    const tiers = Tiers{};
    const hour: i64 = 1_796_594_400;
    var dbuf: [1024]u8 = undefined;
    const dir = tierDir(&dbuf, root, "raw");
    try sys.mkdirp(dir);
    var vals: [3600]i64 = undefined;
    @memset(&vals, 50);
    const chunks = [_]struct { name_start: i64, hdr_start: i64, scale: u32 }{
        .{ .name_start = hour, .hdr_start = hour, .scale = 10 },
        .{ .name_start = hour + 3600, .hdr_start = hour + 3600, .scale = 0 },
        .{ .name_start = hour + 7200, .hdr_start = hour + 7200, .scale = 10 },
        .{ .name_start = hour + 10800, .hdr_start = std.math.maxInt(i64) - 100, .scale = 10 },
        .{ .name_start = hour + 14400, .hdr_start = std.math.minInt(i64) + 100, .scale = 10 },
    };
    for (chunks) |ch| {
        var w = try ChunkWriter.init(gpa, &s, .raw, ch.hdr_start, 1, 3600);
        defer w.deinit();
        try w.addSeries("x", ch.scale, &.{&vals});
        var nbuf: [64]u8 = undefined;
        try sys.writeAtomic(dir, chunkName(&nbuf, ch.name_start), try w.finish());
    }
    // a stray file name near maxInt(i64) must not overflow `s + chunk_secs`
    {
        var nbuf: [64]u8 = undefined;
        try sys.writeAtomic(dir, chunkName(&nbuf, std.math.maxInt(i64) - 5), "junk");
    }
    for ([_]u32{ 1, 2, 3600 }) |step| {
        var res = try newResult(gpa, &.{"x"}, hour, hour + 5 * 3600, step, "raw");
        defer res.deinit();
        try queryFiles(gpa, root, tiers.raw, &res);
        const x = res.find("x").?;
        try testing.expectEqual(@as(u32, 10), x.scale);
        try testing.expectEqual(@as(i64, 50), x.aggs[0].min);
        // the scale-0 hour saturates instead of panicking
        try testing.expect(x.aggs[@intCast(@divFloor(3600 + 5, step))].n > 0);
    }
    try testing.expectEqual(@as(usize, 0), try applyRetention(gpa, root, tiers.raw, hour));
    // rescale saturates, and maps NaN (0 * inf) to 0
    try testing.expectEqual(@as(i64, std.math.maxInt(i64)), rescale(5, 0, 10));
    try testing.expectEqual(@as(i64, std.math.minInt(i64)), rescale(-5, 0, 10));
    try testing.expectEqual(@as(i64, 0), rescale(0, 0, 10));
    try testing.expectEqual(@as(i64, std.math.maxInt(i64)), rescale(std.math.maxInt(i64), 1, 1000));
}

test "newResult saturates extreme ranges" {
    var res = try newResult(testing.allocator, &.{"x"}, std.math.maxInt(i64) - 10, std.math.minInt(i64), 1, "raw");
    defer res.deinit();
    try testing.expectEqual(@as(usize, 0), res.nb);
    var r2 = try newResult(testing.allocator, &.{"x"}, std.math.maxInt(i64) - 10, std.math.maxInt(i64), std.math.maxInt(u32), "raw");
    defer r2.deinit();
    try testing.expectEqual(@as(usize, 1), r2.nb);
}
