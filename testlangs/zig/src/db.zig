//! Live time-series database: the open raw chunk in memory, an append-only WAL
//! for crash safety, hourly sealing into chunk files, rollups and retention.
const std = @import("std");
const codec = @import("codec.zig");
const store = @import("store.zig");
const sys = @import("sys.zig");
const series = @import("series.zig");
const Allocator = std.mem.Allocator;
const Buf = codec.Buf;
const MISSING = codec.MISSING;
pub const NONE32: i32 = std.math.minInt(i32);

pub const Db = struct {
    gpa: Allocator,
    root: []const u8,
    tiers: store.Tiers,
    reg: *series.Registry,
    interval: u32,
    open_start: i64 = 0,
    slots: u32,
    /// Per registry id: open-chunk column (lazily allocated).
    cols: std.ArrayList(?[]i32) = .empty,
    scratch: codec.Scratch,
    // WAL
    wal_fd: sys.Fd = sys.invalid_fd,
    wal_buf: Buf,
    wal_defined: std.ArrayList(bool) = .empty,
    wal_prev: std.ArrayList(i64) = .empty,
    last_sync_ns: u64 = 0,
    sync_every_ns: u64 = 5 * std.time.ns_per_s,
    wal_bytes: u64 = 0,
    /// Unix time of the last sample appended.
    last_t: i64 = 0,
    /// Stats for `status`.
    sealed: u64 = 0,
    log: *const fn ([]const u8) void = defaultLog,

    fn defaultLog(msg: []const u8) void {
        sys.eprint("vitals: {s}\n", .{msg});
    }

    pub fn init(gpa: Allocator, root: []const u8, tiers: store.Tiers, reg: *series.Registry) !Db {
        try sys.mkdirp(root);
        var dbuf: [1024]u8 = undefined;
        try sys.mkdirp(store.tierDir(&dbuf, root, "raw"));
        return .{
            .gpa = gpa,
            .root = root,
            .tiers = tiers,
            .reg = reg,
            .interval = tiers.raw.interval,
            .slots = tiers.raw.slots(),
            .scratch = codec.Scratch.init(gpa),
            .wal_buf = Buf.init(gpa),
        };
    }

    pub fn deinit(db: *Db) void {
        for (db.cols.items) |c| if (c) |cc| db.gpa.free(cc);
        db.cols.deinit(db.gpa);
        db.scratch.deinit();
        db.wal_buf.deinit();
        db.wal_defined.deinit(db.gpa);
        db.wal_prev.deinit(db.gpa);
        if (sys.isValidFd(db.wal_fd)) sys.close(db.wal_fd);
    }

    fn walPath(db: *Db, buf: []u8) ![:0]const u8 {
        return sys.fmtz(buf, "{s}/wal", .{db.root});
    }

    // ------------------------------------------------------------ open chunk

    fn col(db: *Db, id: u32) !?[]i32 {
        while (db.cols.items.len <= id) try db.cols.append(db.gpa, null);
        return db.cols.items[id];
    }

    fn colAlloc(db: *Db, id: u32) ![]i32 {
        if (try db.col(id)) |c| return c;
        const c = try db.gpa.alloc(i32, db.slots);
        @memset(c, NONE32);
        db.cols.items[id] = c;
        return c;
    }

    fn clearOpen(db: *Db) void {
        for (db.cols.items) |*c| if (c.*) |cc| {
            db.gpa.free(cc);
            c.* = null;
        };
    }

    fn put(db: *Db, id: u32, slot: u32, v: i64) !void {
        const c = try db.colAlloc(id);
        c[slot] = @intCast(std.math.clamp(v, std.math.minInt(i32) + 1, std.math.maxInt(i32)));
    }

    /// Value of series `id` at the slot for time t, or MISSING.
    pub fn valueAt(db: *const Db, id: u32, t: i64) i64 {
        if (id >= db.cols.items.len) return MISSING;
        const c = db.cols.items[id] orelse return MISSING;
        if (t < db.open_start) return MISSING;
        const slot = @divFloor(t - db.open_start, db.interval);
        if (slot >= db.slots) return MISSING;
        const v = c[@intCast(slot)];
        return if (v == NONE32) MISSING else v;
    }

    // ------------------------------------------------------------ WAL

    fn walRecord(db: *Db, payload: []const u8) !void {
        try db.wal_buf.int(u32, @intCast(payload.len));
        try db.wal_buf.int(u32, sys.crc32(payload));
        try db.wal_buf.bytes(payload);
    }

    fn walHeader(db: *Db) !void {
        var p = Buf.init(db.gpa);
        defer p.deinit();
        try p.byte('H');
        try p.int(i64, db.open_start);
        try p.int(u32, db.interval);
        try db.walRecord(p.items());
        db.wal_defined.clearRetainingCapacity();
        db.wal_prev.clearRetainingCapacity();
    }

    fn walSample(db: *Db, slot: u32, vals: []const i64) !void {
        var p = Buf.init(db.gpa);
        defer p.deinit();
        // definitions for new series first
        while (db.wal_defined.items.len < vals.len) {
            const id: u32 = @intCast(db.wal_defined.items.len);
            const s = db.reg.get(id);
            p.clear();
            try p.byte('D');
            try p.varint(id);
            try p.varint(s.scale);
            try p.str(s.name);
            try db.walRecord(p.items());
            try db.wal_defined.append(db.gpa, true);
            try db.wal_prev.append(db.gpa, 0);
        }
        p.clear();
        try p.byte('S');
        try p.varint(slot);
        try p.varint(vals.len);
        for (vals, 0..) |v, i| {
            if (v == MISSING) {
                try p.varint(0);
            } else {
                const cv = std.math.clamp(v, std.math.minInt(i32) + 1, std.math.maxInt(i32));
                try p.varint(codec.zigzag(cv - db.wal_prev.items[i]) + 1);
                db.wal_prev.items[i] = cv;
            }
        }
        try db.walRecord(p.items());
    }

    /// Write buffered WAL records and fsync.
    pub fn sync(db: *Db) void {
        if (db.wal_buf.len() == 0) return;
        if (!sys.isValidFd(db.wal_fd)) return;
        sys.writeAll(db.wal_fd, db.wal_buf.items()) catch |e| {
            sys.eprint("vitals: WAL write failed: {s}\n", .{@errorName(e)});
            return;
        };
        db.wal_bytes += db.wal_buf.len();
        _ = sys.fsync(db.wal_fd);
        db.wal_buf.clear();
    }

    fn walReset(db: *Db) !void {
        var pbuf: [1024]u8 = undefined;
        const p = try db.walPath(&pbuf);
        if (sys.isValidFd(db.wal_fd)) sys.close(db.wal_fd);
        db.wal_fd = try sys.openFlags(p, .{ .ACCMODE = .WRONLY, .CREAT = true, .TRUNC = true, .APPEND = true }, 0o600);
        db.wal_buf.clear();
        db.wal_bytes = 0;
        try db.walHeader();
    }

    /// Recover the open chunk from the WAL (tolerating a torn tail), then start
    /// a fresh WAL. A stale chunk (not the current hour) is sealed right away.
    pub fn recover(db: *Db, now: i64) !void {
        var pbuf: [1024]u8 = undefined;
        const p = try db.walPath(&pbuf);
        const data = sys.readFileAlloc(db.gpa, p, 1 << 30) catch |e| switch (e) {
            error.NotFound => {
                db.open_start = db.tiers.raw.chunkStart(now);
                return db.walReset();
            },
            else => return e,
        };
        defer db.gpa.free(data);
        const res = try db.replay(data);
        if (res.ok) {
            var cbuf: [1024]u8 = undefined;
            var dbuf: [1024]u8 = undefined;
            const already = sys.exists(try sys.fmtz(&cbuf, "{s}/{d}.vch", .{ store.tierDir(&dbuf, db.root, "raw"), db.open_start }));
            if (already) {
                // Sealed but not truncated before a crash: the chunk file is complete.
                db.clearOpen();
                db.open_start = db.tiers.raw.chunkStart(now);
            } else if (db.open_start + db.tiers.raw.chunk_secs <= now) {
                try db.sealOpen();
                db.open_start = db.tiers.raw.chunkStart(now);
            }
            if (res.torn) {
                var m: [128]u8 = undefined;
                db.log(std.fmt.bufPrint(&m, "WAL: dropped torn tail after {d} samples", .{res.samples}) catch "WAL torn tail");
            }
        } else {
            db.open_start = db.tiers.raw.chunkStart(now);
        }
        // Rewrite the WAL with the recovered open chunk under current ids.
        try db.walReset();
        try db.rewriteWal();
        db.sync();
    }

    const Replay = struct { ok: bool, torn: bool, samples: usize };

    fn replay(db: *Db, data: []const u8) !Replay {
        var r = codec.Reader.init(data);
        var map: std.ArrayList(u32) = .empty; // wal id -> registry id
        defer map.deinit(db.gpa);
        var prev: std.ArrayList(i64) = .empty;
        defer prev.deinit(db.gpa);
        var have_header = false;
        var samples: usize = 0;
        while (r.rest() > 0) {
            if (r.rest() < 8) return .{ .ok = have_header, .torn = true, .samples = samples };
            const len = r.int(u32) catch unreachable;
            const crc = r.int(u32) catch unreachable;
            if (len > r.rest()) return .{ .ok = have_header, .torn = true, .samples = samples };
            const payload = r.take(len) catch unreachable;
            if (sys.crc32(payload) != crc or payload.len == 0) return .{ .ok = have_header, .torn = true, .samples = samples };
            var pr = codec.Reader.init(payload);
            const ty = pr.byte() catch unreachable;
            switch (ty) {
                'H' => {
                    const st = pr.int(i64) catch return .{ .ok = false, .torn = true, .samples = 0 };
                    const iv = pr.int(u32) catch return .{ .ok = false, .torn = true, .samples = 0 };
                    if (iv != db.interval) return .{ .ok = false, .torn = false, .samples = 0 };
                    // a CRC-valid header with an absurd start would overflow
                    // slot times (start + slot * interval) and the seal check
                    if (!sys.saneTime(st)) return .{ .ok = false, .torn = false, .samples = 0 };
                    db.open_start = st;
                    have_header = true;
                },
                'D' => {
                    const id = pr.varint() catch break;
                    const scale = pr.varint() catch break;
                    const name = pr.str() catch break;
                    if (id != map.items.len) break;
                    try map.append(db.gpa, try db.reg.add(name, @intCast(std.math.clamp(scale, 1, 1 << 30))));
                    try prev.append(db.gpa, 0);
                },
                'S' => {
                    if (!have_header) break;
                    const slot = pr.varint() catch break;
                    const n = pr.varint() catch break;
                    if (slot >= db.slots or n > map.items.len) break;
                    var i: usize = 0;
                    while (i < n) : (i += 1) {
                        const x = pr.varint() catch break;
                        if (x == 0) continue;
                        // wrapping: a CRC-valid record with wild deltas must
                        // not stop the daemon from starting (the WAL is input)
                        prev.items[i] +%= codec.unzigzag(x - 1);
                        try db.put(map.items[i], @intCast(slot), prev.items[i]);
                    }
                    samples += 1;
                    db.last_t = db.open_start + @as(i64, @intCast(slot)) * db.interval;
                },
                else => break,
            }
        }
        return .{ .ok = have_header, .torn = false, .samples = samples };
    }

    fn rewriteWal(db: *Db) !void {
        const nreg = db.reg.count();
        const vals = try db.gpa.alloc(i64, nreg);
        defer db.gpa.free(vals);
        var slot: u32 = 0;
        while (slot < db.slots) : (slot += 1) {
            var any = false;
            for (vals, 0..) |*v, id| {
                v.* = MISSING;
                if (id < db.cols.items.len) if (db.cols.items[id]) |c| if (c[slot] != NONE32) {
                    v.* = c[slot];
                    any = true;
                };
            }
            if (any) try db.walSample(slot, vals);
        }
    }

    // ------------------------------------------------------------ append / seal

    /// Append a sample (values indexed by registry id) at unix time t.
    pub fn append(db: *Db, t: i64, vals: []const i64) !void {
        if (!sys.isValidFd(db.wal_fd)) try db.recover(t);
        if (t < db.open_start) return; // clock went backwards; drop
        if (t >= db.open_start + db.tiers.raw.chunk_secs) {
            try db.sealOpen();
            db.open_start = db.tiers.raw.chunkStart(t);
            try db.walReset();
        }
        const slot: u32 = @intCast(@divFloor(t - db.open_start, db.interval));
        for (vals, 0..) |v, id| {
            if (v != MISSING) try db.put(@intCast(id), slot, v);
        }
        try db.walSample(slot, vals);
        db.last_t = t;
        const mono = sys.monoNs();
        if (mono - db.last_sync_ns >= db.sync_every_ns) {
            db.sync();
            db.last_sync_ns = mono;
        }
    }

    /// Encode the open chunk to raw/<start>.vch, update rollups, apply retention.
    pub fn sealOpen(db: *Db) !void {
        var any = false;
        for (db.cols.items) |c| if (c != null) {
            any = true;
            break;
        };
        if (!any) return;
        const gpa = db.gpa;
        var w = try store.ChunkWriter.init(gpa, &db.scratch, .raw, db.open_start, db.interval, db.slots);
        defer w.deinit();
        // i64 copies of every column, kept for the rollups
        var raws: std.ArrayList(store.RawSeries) = .empty;
        defer {
            for (raws.items) |rs| gpa.free(rs.vals);
            raws.deinit(gpa);
        }
        for (db.cols.items, 0..) |c, id| {
            const cc = c orelse continue;
            const v64 = try gpa.alloc(i64, db.slots);
            for (cc, v64) |x, *y| y.* = if (x == NONE32) MISSING else x;
            const s = db.reg.get(@intCast(id));
            try raws.append(gpa, .{ .name = s.name, .scale = s.scale, .vals = v64 });
            try w.addSeries(s.name, s.scale, &.{v64});
        }
        var dbuf: [1024]u8 = undefined;
        const dir = store.tierDir(&dbuf, db.root, "raw");
        var nbuf: [64]u8 = undefined;
        try sys.writeAtomic(dir, store.chunkName(&nbuf, db.open_start), try w.finish());
        for (db.tiers.rollups()) |tier| {
            store.rollupInto(gpa, &db.scratch, db.root, tier, db.open_start, db.interval, raws.items, null) catch |e| {
                sys.eprint("vitals: rollup {s} failed: {s}\n", .{ tier.name, @errorName(e) });
            };
        }
        db.clearOpen();
        db.sealed += 1;
        db.retention(sys.now());
    }

    pub fn retention(db: *Db, now: i64) void {
        const all = [_]store.Tier{ db.tiers.raw, db.tiers.m1, db.tiers.m15 };
        for (all) |t| _ = store.applyRetention(db.gpa, db.root, t, now) catch 0;
    }

    /// Flush and close (the open chunk stays in the WAL for the next start).
    pub fn close(db: *Db) void {
        db.sync();
    }

    // ------------------------------------------------------------ queries

    /// Range query across files of the chosen tier plus the open chunk.
    pub fn query(db: *Db, names: []const []const u8, start: i64, end: i64, step: u32) !store.Result {
        const tier = store.pickTier(&db.tiers, start, step, sys.now());
        var res = try store.newResult(db.gpa, names, start, end, step, tier.name);
        errdefer res.deinit();
        try store.queryFiles(db.gpa, db.root, tier, &res);
        // Rollup tiers lack the open hour; raw tier files lack it too.
        for (res.series, 0..) |s, si| {
            const id = db.reg.find(s.name) orelse continue;
            if (id >= db.cols.items.len) continue;
            const c = db.cols.items[id] orelse continue;
            res.addRawSlots(si, db.open_start, db.interval, c, db.reg.get(id).scale);
        }
        return res;
    }
};

// ---------------------------------------------------------------- tests

const testing = std.testing;

fn quietLog(_: []const u8) void {}

test "append, recover after crash with torn tail, seal" {
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const root = try store.tmpDir(&pbuf, "db");
    defer store.rmTree(root);
    const hour: i64 = 1_796_594_400;
    {
        var reg = series.Registry.init(gpa);
        defer reg.deinit();
        var db = try Db.init(gpa, root, .{}, &reg);
        defer db.deinit();
        try db.recover(hour + 10);
        const a = try reg.add("cpu", 10);
        const b = try reg.add("mem.used", 1);
        _ = a;
        _ = b;
        var t: i64 = hour + 10;
        while (t < hour + 110) : (t += 1) {
            try db.append(t, &.{ @rem(t, 7) * 10, 1000 + @rem(t, 3) });
        }
        db.sync();
        // simulate a torn write: append half a record
        var wbuf: [1024]u8 = undefined;
        const fd = try sys.openFlags(try db.walPath(&wbuf), .{ .ACCMODE = .WRONLY, .APPEND = true }, 0);
        try sys.writeAll(fd, &.{ 50, 0, 0, 0, 1, 2 });
        sys.close(fd);
        // no close(): crash
    }
    {
        var reg = series.Registry.init(gpa);
        defer reg.deinit();
        // a different registration order after restart
        _ = try reg.add("mem.used", 1);
        var db = try Db.init(gpa, root, .{}, &reg);
        defer db.deinit();
        db.log = quietLog;
        try db.recover(hour + 200);
        const cpu = reg.find("cpu").?;
        const mem = reg.find("mem.used").?;
        try testing.expectEqual(@as(i64, @rem(hour + 50, 7) * 10), db.valueAt(cpu, hour + 50));
        try testing.expectEqual(@as(i64, 1000 + @rem(hour + 109, 3)), db.valueAt(mem, hour + 109));
        try testing.expectEqual(MISSING, db.valueAt(mem, hour + 110));
        // keep appending after recovery, then cross the hour -> seal
        var vals = [_]i64{ 5, MISSING };
        vals[mem] = 7;
        vals[cpu] = 3;
        try db.append(hour + 200, &vals);
        try db.append(hour + 3600 + 5, &vals);
        var q = try db.query(&.{ "cpu", "mem.used" }, hour, hour + 7200, 60);
        defer q.deinit();
        try testing.expectEqualStrings("1m", q.tier);
        try testing.expectEqual(@as(i64, 50), q.find("cpu").?.aggs[1].n);
        try testing.expectEqual(@as(i64, 1), q.find("cpu").?.aggs[60].n); // open chunk
        var r = try db.query(&.{"cpu"}, hour, hour + 7200, 1);
        defer r.deinit();
        try testing.expectEqualStrings("raw", r.tier);
        try testing.expectEqual(@as(i64, 3), r.series[0].aggs[200].min);
        db.close();
    }
    {
        // restart in the new hour: WAL holds hour+3605; earlier hour sealed
        var reg = series.Registry.init(gpa);
        defer reg.deinit();
        var db = try Db.init(gpa, root, .{}, &reg);
        defer db.deinit();
        try db.recover(hour + 3700);
        try testing.expectEqual(@as(i64, 3), db.valueAt(reg.find("cpu").?, hour + 3605));
        // restart much later: stale WAL chunk is sealed on recovery
        db.sync();
    }
    {
        var reg = series.Registry.init(gpa);
        defer reg.deinit();
        var db = try Db.init(gpa, root, .{}, &reg);
        defer db.deinit();
        try db.recover(hour + 4 * 3600);
        var dbuf: [1024]u8 = undefined;
        const starts = try store.listChunks(gpa, store.tierDir(&dbuf, root, "raw"));
        defer gpa.free(starts);
        try testing.expectEqualSlices(i64, &.{ hour, hour + 3600 }, starts);
    }
}

test "WAL garbage is tolerated" {
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const root = try store.tmpDir(&pbuf, "walfuzz");
    defer store.rmTree(root);
    var prng = std.Random.DefaultPrng.init(99);
    const rnd = prng.random();
    var iter: usize = 0;
    while (iter < 50) : (iter += 1) {
        var reg = series.Registry.init(gpa);
        defer reg.deinit();
        var db = try Db.init(gpa, root, .{}, &reg);
        defer db.deinit();
        db.log = quietLog;
        var wbuf: [1024]u8 = undefined;
        const wp = try db.walPath(&wbuf);
        // valid prefix then random garbage
        var junk: [300]u8 = undefined;
        rnd.bytes(&junk);
        try sys.writeAtomic(root, "wal", junk[0..rnd.uintLessThan(usize, junk.len)]);
        _ = wp;
        try db.recover(1_796_594_400 + 5);
    }
}

test "WAL replay survives CRC-valid records with overflowing deltas" {
    // regression: `prev += unzigzag(x - 1)` overflowed i64 and the daemon
    // could not start until the WAL was deleted
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const root = try store.tmpDir(&pbuf, "waloverflow");
    defer store.rmTree(root);
    var reg = series.Registry.init(gpa);
    defer reg.deinit();
    var db = try Db.init(gpa, root, .{}, &reg);
    defer db.deinit();
    db.log = quietLog;
    const now: i64 = 1_796_594_400 + 5;
    var wal = Buf.init(gpa);
    defer wal.deinit();
    var p = Buf.init(gpa);
    defer p.deinit();
    const rec = struct {
        fn add(w: *Buf, payload: []const u8) !void {
            try w.int(u32, @intCast(payload.len));
            try w.int(u32, sys.crc32(payload));
            try w.bytes(payload);
        }
    }.add;
    try p.byte('H');
    try p.int(i64, db.tiers.raw.chunkStart(now));
    try p.int(u32, db.interval);
    try rec(&wal, p.items());
    p.clear();
    try p.byte('D');
    try p.varint(0);
    try p.varint(1);
    try p.str("x");
    try rec(&wal, p.items());
    for (0..3) |slot| {
        p.clear();
        try p.byte('S');
        try p.varint(slot);
        try p.varint(1);
        try p.varint(std.math.maxInt(u64) - 1); // zigzag of maxInt(i64), plus 1
        try rec(&wal, p.items());
    }
    try sys.writeAtomic(root, "wal", wal.items());
    try db.recover(now);
}

test "WAL replay ignores a CRC-valid header with an absurd start" {
    // regression: start + slot * interval overflowed i64 (daemon crash loop)
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const root = try store.tmpDir(&pbuf, "walstart");
    defer store.rmTree(root);
    const now: i64 = 1_796_594_400 + 5;
    for ([_]i64{ std.math.maxInt(i64) - 100, std.math.minInt(i64) + 7, 1_796_594_400 }) |start| {
        var reg = series.Registry.init(gpa);
        defer reg.deinit();
        var db = try Db.init(gpa, root, .{}, &reg);
        defer db.deinit();
        db.log = quietLog;
        var wal = Buf.init(gpa);
        defer wal.deinit();
        var p = Buf.init(gpa);
        defer p.deinit();
        const rec = struct {
            fn add(w: *Buf, payload: []const u8) !void {
                try w.int(u32, @intCast(payload.len));
                try w.int(u32, sys.crc32(payload));
                try w.bytes(payload);
            }
        }.add;
        try p.byte('H');
        try p.int(i64, start);
        try p.int(u32, db.interval);
        try rec(&wal, p.items());
        p.clear();
        try p.byte('D');
        try p.varint(0);
        try p.varint(0); // scale 0 is invalid too
        try p.str("x");
        try rec(&wal, p.items());
        p.clear();
        try p.byte('S');
        try p.varint(3599);
        try p.varint(1);
        try p.varint(5);
        try rec(&wal, p.items());
        try sys.writeAtomic(root, "wal", wal.items());
        try db.recover(now);
        try testing.expectEqual(db.tiers.raw.chunkStart(now), db.open_start);
        if (reg.find("x")) |id| {
            try testing.expect(sys.saneTime(start)); // replayed only from a sane header
            try testing.expectEqual(@as(u32, 1), reg.get(id).scale);
            try testing.expectEqual(@as(i64, 2), db.valueAt(id, start + 3599)); // unzigzag(5 - 1)
            try db.append(now + 1, &.{7});
        } else {
            try testing.expect(!sys.saneTime(start));
            try db.append(now + 1, &.{});
        }
    }
}
