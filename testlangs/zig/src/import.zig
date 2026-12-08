//! `vitals import-host-telemetry DIR`: import the archives of the older
//! Python host-telemetry collector (DIR = its state directory with raw/, 1m/
//! and 15m/ holding YYYY-MM-DD.htz (xz) and .csv files).
//!
//! - raw rows become raw chunks (when within raw retention) and are rolled up
//!   into the 1m and 15m tiers exactly as live data would be;
//! - for days without raw files, 1m archives are merged into the 1m and 15m
//!   tiers, and 15m archives into the 15m tier (min is unknown there and is
//!   stored as the average);
//! - hours that vitals already has a raw chunk for, and the current hour, are
//!   skipped, so existing data always wins. The daemon must not be running
//!   (the data directory lock is taken).
//!
//! Metric names are mapped to vitals names (see `mapName`); unknown metrics
//! are kept under an `ht.` prefix.
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const store = @import("store.zig");
const config = @import("config.zig");
const Allocator = std.mem.Allocator;
const MISSING = codec.MISSING;

extern "c" fn flock(fd: sys.c.fd_t, op: c_int) c_int;

const Segment = struct {
    specs: [][]const u8,
    cols: [][]i64,
    /// CSV only, while parsing: the columns as growable lists (cols is set
    /// from them at the end; appending to cols itself copied every column
    /// on every row, quadratic memory in an arena)
    grow: []std.ArrayList(i64) = &.{},
    fn rows(s: *const Segment) usize {
        return if (s.cols.len > 0) s.cols[0].len else 0;
    }
};

const Table = struct {
    host: []const u8 = "",
    segments: std.ArrayList(Segment) = .empty,
};

fn specName(spec: []const u8) []const u8 {
    return spec[0 .. std.mem.indexOfScalar(u8, spec, '/') orelse spec.len];
}

fn specScale(spec: []const u8) u32 {
    const i = std.mem.indexOfScalar(u8, spec, '/') orelse return 1;
    // "x/0" would write chunks with scale 0
    return @max(1, std.fmt.parseInt(u32, spec[i + 1 ..], 10) catch 1);
}

/// Timestamps an archive may hold: 1970 to about 2514. Others cannot be
/// real, and the hour and bucket loops over them would overflow or not end.
const max_import_time: i64 = 1 << 34;

/// Parse decompressed .htz text or live .csv text (allocations in `a`).
pub fn parseTable(a: Allocator, text: []const u8, archive: bool) !Table {
    var t = Table{};
    var lines = std.mem.splitScalar(u8, text, '\n');
    var cur: ?*Segment = null;
    while (lines.next()) |line| {
        if (line.len == 0) continue;
        if (line[0] == '#') {
            if (std.mem.startsWith(u8, line, "#ht1")) {
                var w = std.mem.tokenizeScalar(u8, line, ' ');
                while (w.next()) |word| if (std.mem.startsWith(u8, word, "host=")) {
                    t.host = word[5..];
                };
            } else if (std.mem.startsWith(u8, line, "#cols ")) {
                var specs: std.ArrayList([]const u8) = .empty;
                var it = std.mem.splitScalar(u8, line[6..], ',');
                while (it.next()) |sp| try specs.append(a, sp);
                const cols = try a.alloc([]i64, specs.items.len);
                for (cols) |*c| c.* = &.{};
                const grow: []std.ArrayList(i64) = if (archive) &.{} else try a.alloc(std.ArrayList(i64), cols.len);
                for (grow) |*g| g.* = .empty;
                try t.segments.append(a, .{ .specs = specs.items, .cols = cols, .grow = grow });
                cur = &t.segments.items[t.segments.items.len - 1];
                if (archive) {
                    const rl = lines.next() orelse return error.Corrupt;
                    if (!std.mem.startsWith(u8, rl, "#rows ")) return error.Corrupt;
                    const nrows = try std.fmt.parseInt(usize, std.mem.trim(u8, rl[6..], " \r"), 10);
                    for (cur.?.cols) |*col| {
                        const cl = lines.next() orelse return error.Corrupt;
                        col.* = try a.alloc(i64, nrows);
                        var prev: i64 = 0;
                        var k: usize = 0;
                        if (nrows > 0) {
                            var f = std.mem.splitScalar(u8, cl, ',');
                            while (f.next()) |field| : (k += 1) {
                                if (k >= nrows) return error.Corrupt;
                                if (field.len == 0) {
                                    col.*[k] = MISSING;
                                } else {
                                    const delta = try std.fmt.parseInt(i64, field, 10);
                                    prev = std.math.add(i64, prev, delta) catch return error.Corrupt;
                                    col.*[k] = prev;
                                }
                            }
                        }
                        if (k != nrows) return error.Corrupt;
                    }
                }
            }
            continue;
        }
        if (archive) continue;
        // live CSV row; a torn last line has the wrong field count
        const seg = cur orelse continue;
        var vals: [512]i64 = undefined;
        var n: usize = 0;
        var ok = true;
        var f = std.mem.splitScalar(u8, line, ',');
        while (f.next()) |field| : (n += 1) {
            if (n >= vals.len) {
                ok = false;
                break;
            }
            vals[n] = if (field.len == 0) MISSING else std.fmt.parseInt(i64, field, 10) catch {
                ok = false;
                break;
            };
        }
        if (!ok or n != seg.specs.len or vals[0] == MISSING) continue;
        for (seg.grow, 0..) |*col, i| try col.append(a, vals[i]);
    }
    for (t.segments.items) |*sg| for (sg.grow, 0..) |*g, i| {
        sg.cols[i] = g.items;
    };
    for (t.segments.items) |sg| if (sg.cols.len > 0) for (sg.cols[0]) |ts| {
        if (ts < 0 or ts >= max_import_time) return error.Corrupt;
    };
    return t;
}

const Target = struct { name: []const u8, scale: u32, mul: f64 = 1 };

/// host-telemetry metric -> vitals series (null = drop).
pub fn mapName(a: Allocator, name: []const u8) !?Target {
    const eql = std.mem.eql;
    const sw = std.mem.startsWith;
    const fixed = [_]struct { []const u8, []const u8, u32 }{
        .{ "cpu", "cpu", 10 },         .{ "usr", "cpu.usr", 1 },        .{ "sys", "cpu.sys", 1 },
        .{ "iow", "cpu.iow", 1 },      .{ "nic", "cpu.nice", 1 },       .{ "load1", "load1", 100 },
        .{ "run", "procs.run", 1 },    .{ "blk", "procs.blk", 1 },      .{ "forks", "forks", 1 },
        .{ "mused", "mem.used", 1 },   .{ "mavail", "mem.avail", 1 },   .{ "mcache", "mem.cache", 1 },
        .{ "swap", "swap.used", 1 },   .{ "zorig", "zram.orig", 1 },    .{ "zmem", "zram.mem", 1 },
        .{ "arc", "arc.size", 1 },     .{ "therm", "thermal", 1 },      .{ "batt", "batt", 1 },
        .{ "ac", "ac", 1 },            .{ "procs", "procs", 1 },
    };
    for (fixed) |f| if (eql(u8, name, f[0])) return .{ .name = f[1], .scale = f[2] };
    // exact stall time (ms per s) -> % of time stalled
    if (sw(u8, name, "st.")) {
        const rest = name[3..];
        const full = std.mem.endsWith(u8, rest, "f");
        const base = if (full) rest[0 .. rest.len - 1] else rest;
        return .{ .name = try std.fmt.allocPrint(a, "psi.{s}{s}", .{ base, if (full) ".f" else "" }), .scale = 1, .mul = 0.1 };
    }
    if (sw(u8, name, "psi.")) return null; // avg10 windows: vitals keeps exact totals
    if (sw(u8, name, "ag.")) return .{ .name = name, .scale = 1 };
    if (sw(u8, name, "t.")) return .{ .name = name, .scale = 1 };
    if ((sw(u8, name, "d.") and !std.mem.endsWith(u8, name, ".io")) or sw(u8, name, "n.")) return .{ .name = name, .scale = 1 };
    if (eql(u8, name, "p.in") or eql(u8, name, "p.batt")) return .{ .name = try std.fmt.allocPrint(a, "ht.{s}", .{name}), .scale = 10 };
    if (sw(u8, name, "p.")) return .{ .name = name, .scale = 10 };
    if (name.len > 3 and name[0] == 'g' and std.ascii.isDigit(name[1])) {
        return .{ .name = name, .scale = if (std.mem.endsWith(u8, name, ".pw")) 10 else 1 };
    }
    return .{ .name = try std.fmt.allocPrint(a, "ht.{s}", .{name}), .scale = 0 }; // 0 = keep source scale
}

fn convert(v: i64, from_scale: u32, tgt: Target) i64 {
    const scale = if (tgt.scale == 0) from_scale else tgt.scale;
    if (scale == from_scale and tgt.mul == 1) return v;
    const real = @as(f64, @floatFromInt(v)) / @as(f64, @floatFromInt(@max(from_scale, 1))) * tgt.mul;
    return sys.satI64(@round(real * @as(f64, @floatFromInt(scale))));
}

const Stats = struct { hours: usize = 0, skipped: usize = 0, raw_chunks: usize = 0, buckets_files: usize = 0, rows: usize = 0 };

pub fn run(gpa: Allocator, cfg: *config.Config, src_dir: []const u8) !void {
    try sys.mkdirp(cfg.data_dir);
    var lb: [1024]u8 = undefined;
    const lock_fd = try sys.openFlags(try sys.fmtz(&lb, "{s}/lock", .{cfg.data_dir}), .{ .ACCMODE = .RDWR, .CREAT = true }, 0o600);
    defer sys.close(lock_fd);
    if (flock(lock_fd, std.posix.LOCK.EX | std.posix.LOCK.NB) != 0) {
        sys.eprint("vitals: the daemon is using {s}; stop it first (or import into another --data directory)\n", .{cfg.data_dir});
        return error.BadArgs;
    }
    var scratch = codec.Scratch.init(gpa);
    defer scratch.deinit();
    // Files are written without syncs and made durable together (see
    // store.Batch); on an error the unflushed ones are dropped.
    var batch = store.Batch.init(gpa, cfg.data_dir);
    defer batch.deinit();
    var st = Stats{};
    var out = sys.Out{};
    defer out.flush();
    var raw_days: std.ArrayList([10]u8) = .empty;
    defer raw_days.deinit(gpa);
    var m1_days: std.ArrayList([10]u8) = .empty;
    defer m1_days.deinit(gpa);
    const now = sys.now();
    var hb: [256]u8 = undefined;
    const me = sys.hostname(&hb);

    for ([_][]const u8{ "raw", "1m", "15m" }) |tier_name| {
        var db: [1024]u8 = undefined;
        const dir = try std.fmt.bufPrint(&db, "{s}/{s}", .{ src_dir, tier_name });
        var files: std.ArrayList([16]u8) = .empty;
        defer files.deinit(gpa);
        if (sys.DirIter.open(dir)) |it_c| {
            var it = it_c;
            defer it.close();
            while (it.next()) |name| {
                if (name.len != 14 or !(std.mem.endsWith(u8, name, ".htz") or std.mem.endsWith(u8, name, ".csv"))) continue;
                var nb: [16]u8 = undefined;
                @memcpy(nb[0..14], name);
                try files.append(gpa, nb);
            }
        }
        std.mem.sort([16]u8, files.items, {}, struct {
            fn lt(_: void, x: [16]u8, y: [16]u8) bool {
                return std.mem.order(u8, x[0..14], y[0..14]) == .lt;
            }
        }.lt);
        for (files.items) |*nb| {
            const name = nb[0..14];
            const day = name[0..10];
            if (!std.mem.eql(u8, tier_name, "raw")) {
                var covered = false;
                for (raw_days.items) |*d| covered = covered or std.mem.eql(u8, d, day);
                if (std.mem.eql(u8, tier_name, "15m")) for (m1_days.items) |*d| {
                    covered = covered or std.mem.eql(u8, d, day);
                };
                if (covered) continue;
            }
            var arena = std.heap.ArenaAllocator.init(gpa);
            defer arena.deinit();
            const a = arena.allocator();
            var pb: [1024]u8 = undefined;
            const path = try sys.fmtz(&pb, "{s}/{s}", .{ dir, name });
            const blob = sys.readFileAlloc(a, path, 1 << 30) catch |e| {
                out.print("{s}: {s}\n", .{ path, @errorName(e) });
                continue;
            };
            const archive = std.mem.endsWith(u8, name, ".htz");
            const text = if (archive) xzText(a, blob) catch |e| {
                out.print("{s}: {s}\n", .{ path, @errorName(e) });
                continue;
            } else blob;
            const table = parseTable(a, text, archive) catch |e| {
                out.print("{s}: {s}\n", .{ path, @errorName(e) });
                continue;
            };
            if (table.host.len > 0 and !std.mem.eql(u8, table.host, me)) {
                out.print("note: {s} was recorded on host '{s}', importing into this host's data\n", .{ name, table.host });
            }
            var nrows: usize = 0;
            for (table.segments.items) |*sg| nrows += sg.rows();
            st.rows += nrows;
            if (std.mem.eql(u8, tier_name, "raw")) {
                var d: [10]u8 = undefined;
                @memcpy(&d, day);
                try raw_days.append(gpa, d);
                try importRaw(gpa, a, cfg, &scratch, &table, now, &st, &batch);
            } else {
                var d: [10]u8 = undefined;
                @memcpy(&d, day);
                if (std.mem.eql(u8, tier_name, "1m")) try m1_days.append(gpa, d);
                const targets: []const store.Tier = if (std.mem.eql(u8, tier_name, "1m")) &.{ cfg.tiers.m1, cfg.tiers.m15 } else &.{cfg.tiers.m15};
                try importBuckets(gpa, a, cfg, &scratch, &table, targets, now, &st, &batch);
            }
            if (batch.pending.items.len >= store.Batch.limit) try batch.flush();
            out.print("{s}/{s}: {d} rows\n", .{ tier_name, name, nrows });
        }
    }
    try batch.flush();
    out.print("imported {d} rows: {d} raw hours ({d} raw chunks written, {d} hours skipped because vitals already has them), {d} rollup-only files\n", .{ st.rows, st.hours, st.raw_chunks, st.skipped, st.buckets_files });
}

/// The first xz stream of `blob`, decompressed. std.compress.xz skips the
/// block checks (a TODO there) and treats an archive cut inside a block's
/// check field as a clean end, so a corrupt or truncated archive imported
/// part of a day silently. This walks the container itself (LZMA2 data
/// through std's decoder) and verifies everything:
/// - each block header's CRC32, its reserved flag bits, and the sizes it
///   declares;
/// - each block's check (CRC32, CRC64 or SHA-256 of its uncompressed data);
/// - the index: one record per block whose unpadded and uncompressed sizes
///   match the blocks read, zero padding, CRC32;
/// - the footer: CRC32, backward size, the header's stream flags, "YZ".
/// Bytes after the footer are ignored (std does the same). Errors are named
/// as std's are: EndOfStream, NotXzStream or WrongChecksum for the 12-byte
/// stream header, ReadFailed for anything after it (OutOfMemory as itself).
fn xzText(a: Allocator, blob: []const u8) ![]u8 {
    if (blob.len < 6) return error.EndOfStream;
    if (!std.mem.eql(u8, blob[0..6], &.{ 0xFD, '7', 'z', 'X', 'Z', 0x00 })) return error.NotXzStream;
    if (blob.len < 12) return error.EndOfStream;
    if (Crc32.hash(blob[6..8]) != std.mem.readInt(u32, blob[8..12], .little)) return error.WrongChecksum;
    return xzBody(a, blob) catch |e| switch (e) {
        error.OutOfMemory => error.OutOfMemory,
        else => error.ReadFailed,
    };
}

const Crc32 = std.hash.crc.@"CRC-32/ISO-HDLC";
const Crc64 = std.hash.crc.@"CRC-64/XZ";
const Sha256 = std.crypto.hash.sha2.Sha256;

fn xzBody(a: Allocator, blob: []const u8) ![]u8 {
    // stream flags: a zero byte, then the check type in the low 4 bits
    if (blob[6] != 0 or blob[7] & 0xf0 != 0) return error.CorruptInput;
    const check = blob[7];
    const check_len: usize = switch (check) {
        0x00 => 0,
        0x01 => 4,
        0x04 => 8,
        0x0a => Sha256.digest_length,
        else => return error.Unsupported,
    };
    var in = std.Io.Reader.fixed(blob);
    in.seek = 12;
    var out = std.Io.Writer.Allocating.init(a);
    errdefer out.deinit();
    // per block: unpadded size (header + data + check), uncompressed size
    var records: std.ArrayList([2]u64) = .empty;
    defer records.deinit(a);
    while (true) {
        const first = try in.peekByte();
        if (first == 0) break; // the index
        const hsize = (@as(usize, first) + 1) * 4;
        const hdr = try in.take(hsize);
        if (Crc32.hash(hdr[0 .. hsize - 4]) != std.mem.readInt(u32, hdr[hsize - 4 ..][0..4], .little)) return error.WrongChecksum;
        var hr = std.Io.Reader.fixed(hdr[0 .. hsize - 4]);
        hr.seek = 1;
        const flags = try hr.takeByte();
        if (flags & 0x3c != 0) return error.CorruptInput; // reserved bits
        if (flags & 0x03 != 0) return error.Unsupported; // more than one filter
        const packed_size: ?u64 = if (flags & 0x40 != 0) try hr.takeLeb128(u64) else null;
        const unpacked_size: ?u64 = if (flags & 0x80 != 0) try hr.takeLeb128(u64) else null;
        if (try hr.takeLeb128(u64) != 0x21) return error.Unsupported; // LZMA2 only
        if (try hr.takeLeb128(u64) != 1) return error.CorruptInput;
        _ = try hr.takeByte(); // dictionary size (std's decoder grows as needed)
        for (hr.buffered()) |b| if (b != 0) return error.CorruptInput;

        const before = out.writer.end;
        const packed_n = try lzma2Decompress(a, &in, &out);
        const data = out.written()[before..];
        if (packed_size) |n| if (n != packed_n) return error.CorruptInput;
        if (unpacked_size) |n| if (n != data.len) return error.CorruptInput;
        const pad = (4 - (hsize + packed_n) % 4) % 4;
        for (try in.take(@intCast(pad))) |b| if (b != 0) return error.CorruptInput;
        const want = try in.take(check_len);
        const ok = switch (check) {
            0x00 => true,
            0x01 => Crc32.hash(data) == std.mem.readInt(u32, want[0..4], .little),
            0x04 => Crc64.hash(data) == std.mem.readInt(u64, want[0..8], .little),
            else => blk: {
                var h: [Sha256.digest_length]u8 = undefined;
                Sha256.hash(data, &h, .{});
                break :blk std.mem.eql(u8, &h, want);
            },
        };
        if (!ok) return error.WrongChecksum;
        try records.append(a, .{ hsize + packed_n + check_len, data.len });
    }
    // index
    const istart = in.seek;
    in.toss(1);
    if (try in.takeLeb128(u64) != records.items.len) return error.CorruptInput;
    for (records.items) |r| {
        if (try in.takeLeb128(u64) != r[0]) return error.CorruptInput;
        if (try in.takeLeb128(u64) != r[1]) return error.CorruptInput;
    }
    for (try in.take((4 - (in.seek - istart) % 4) % 4)) |b| if (b != 0) return error.CorruptInput;
    const isize_ = in.seek - istart;
    if (Crc32.hash(blob[istart..in.seek]) != try in.takeInt(u32, .little)) return error.WrongChecksum;
    // footer: CRC32 of (backward size, flags), backward size, flags, "YZ"
    const foot = try in.take(12);
    if (Crc32.hash(foot[4..10]) != std.mem.readInt(u32, foot[0..4], .little)) return error.WrongChecksum;
    if ((@as(u64, std.mem.readInt(u32, foot[4..8], .little)) + 1) * 4 != isize_ + 4) return error.CorruptInput;
    if (!std.mem.eql(u8, foot[8..10], blob[6..8]) or !std.mem.eql(u8, foot[10..12], "YZ")) return error.CorruptInput;
    return out.toOwnedSlice();
}

/// The LZMA2 data of one block, appended to `out`; returns the compressed
/// bytes read. std.compress.lzma2.Decode with one check added: at the end
/// of each LZMA chunk the range coder must end with code 0, as liblzma, xz
/// and Python require (std accepts a chunk whose last bytes are damaged
/// when the decoded bytes come out the same). Uncompressed chunks, the
/// control byte, the reset rules and the size checks are std's.
fn lzma2Decompress(a: Allocator, in: *std.Io.Reader, out: *std.Io.Writer.Allocating) !u64 {
    const lzma = std.compress.lzma;
    var ld = try lzma.Decode.init(a, .{ .lc = 0, .lp = 0, .pb = 0 });
    defer ld.deinit(a);
    var accum = std.compress.lzma2.AccumBuffer.init(std.math.maxInt(usize));
    defer accum.deinit(a);
    var n_read: u64 = 0;
    while (true) {
        const status = try in.takeByte();
        n_read += 1;
        if (status == 0) break;
        if (status == 1 or status == 2) {
            // uncompressed chunk (1: with a dictionary reset)
            const size = @as(usize, try in.takeInt(u16, .big)) + 1;
            if (status == 1) try accum.reset(&out.writer);
            for (try in.take(size)) |b| try accum.appendByte(a, b);
            n_read += 2 + size;
            continue;
        }
        if (status & 0x80 == 0) return error.CorruptInput;
        const reset = (status >> 5) & 0x3; // 0 none, 1 state, 2 state+props, 3 all
        const unpacked = ((@as(u64, status & 0x1f) << 16) | try in.takeInt(u16, .big)) + 1;
        const packed_size = @as(u64, try in.takeInt(u16, .big)) + 1;
        n_read += 4;
        if (reset == 3) try accum.reset(&out.writer);
        if (reset >= 1) {
            var props = ld.properties;
            if (reset >= 2) {
                var b = try in.takeByte();
                n_read += 1;
                if (b >= 225) return error.CorruptInput;
                const lc: u4 = @intCast(b % 9);
                b /= 9;
                const lp: u3 = @intCast(b % 5);
                b /= 5;
                if (lc + lp > 4) return error.CorruptInput;
                props = .{ .lc = lc, .lp = lp, .pb = @intCast(b) };
            }
            try ld.resetState(a, props);
        }
        const want = accum.len + unpacked;
        const start = n_read;
        var rc = try lzma.RangeDecoder.initCounting(in, &n_read);
        while (accum.len < want) {
            switch (try ld.process(in, out, &accum, &rc, &n_read)) {
                .more => continue,
                .finished => break,
            }
        }
        if (accum.len != want) return error.DecompressedSizeMismatch;
        if (n_read - start != packed_size) return error.CompressedSizeMismatch;
        if (!rc.isFinished()) return error.CorruptInput; // liblzma: rc_is_finished
    }
    try accum.finish(&out.writer);
    return n_read;
}

const Mapped = struct { tgt: Target, from_scale: u32 };

fn mapSegment(a: Allocator, sg: *const Segment) ![]?Mapped {
    const m = try a.alloc(?Mapped, sg.specs.len);
    for (sg.specs, 0..) |sp, i| {
        const name = specName(sp);
        if (i == 0 or std.mem.eql(u8, name, "n") or std.mem.endsWith(u8, name, "~max")) {
            m[i] = null;
            continue;
        }
        const tgt = try mapName(a, name) orelse {
            m[i] = null;
            continue;
        };
        m[i] = .{ .tgt = tgt, .from_scale = specScale(sp) };
    }
    return m;
}

fn importRaw(gpa: Allocator, a: Allocator, cfg: *config.Config, scratch: *codec.Scratch, t: *const Table, now: i64, st: *Stats, batch: *store.Batch) !void {
    const iv: i64 = cfg.tiers.raw.interval;
    const slots: usize = cfg.tiers.raw.slots();
    var lo: i64 = std.math.maxInt(i64);
    var hi: i64 = std.math.minInt(i64);
    for (t.segments.items) |*sg| if (sg.rows() > 0) {
        lo = @min(lo, sg.cols[0][0]);
        hi = @max(hi, sg.cols[0][sg.rows() - 1]);
    };
    if (lo > hi) return;
    const maps = try a.alloc([]?Mapped, t.segments.items.len);
    for (t.segments.items, maps) |*sg, *m| m.* = try mapSegment(a, sg);
    var cursor = try a.alloc(usize, t.segments.items.len);
    @memset(cursor, 0);
    var rdb: [1024]u8 = undefined;
    const raw_dir = store.tierDir(&rdb, cfg.data_dir, "raw");
    try sys.mkdirp(raw_dir);
    var h = lo - @mod(lo, 3600);
    while (h <= hi) : (h += 3600) {
        if (h + 3600 > now - @mod(now, 3600)) break; // never the current hour
        var nb: [64]u8 = undefined;
        var pb: [1024]u8 = undefined;
        const exists = sys.exists(try batch.path(&pb, raw_dir, store.chunkName(&nb, h)));
        // hour's series
        var hour_arena = std.heap.ArenaAllocator.init(gpa);
        defer hour_arena.deinit();
        const ha = hour_arena.allocator();
        var raws: std.ArrayList(store.RawSeries) = .empty;
        var any = false;
        for (t.segments.items, maps, 0..) |*sg, m, si| {
            const times = sg.cols[0];
            var r = cursor[si];
            while (r < times.len and times[r] < h) r += 1;
            const first = r;
            while (r < times.len and times[r] < h + 3600) r += 1;
            cursor[si] = r;
            if (r == first or exists) continue;
            for (m, 0..) |mm, ci| {
                const mp = mm orelse continue;
                var slot_vals: ?[]i64 = null;
                const scale = if (mp.tgt.scale == 0) mp.from_scale else mp.tgt.scale;
                for (raws.items) |*rs| if (std.mem.eql(u8, rs.name, mp.tgt.name)) {
                    slot_vals = @constCast(rs.vals);
                };
                if (slot_vals == null) {
                    const v = try ha.alloc(i64, slots);
                    @memset(v, MISSING);
                    try raws.append(ha, .{ .name = mp.tgt.name, .scale = scale, .vals = v });
                    slot_vals = v;
                }
                for (first..r) |row| {
                    const v = sg.cols[ci][row];
                    if (v == MISSING) continue;
                    // rows out of time order can fall before the hour: skipped
                    const slot_i = @divFloor(times[row] - h, iv);
                    if (slot_i < 0 or slot_i >= slots) continue;
                    const slot: usize = @intCast(slot_i);
                    slot_vals.?[slot] = convert(v, mp.from_scale, mp.tgt);
                    any = true;
                }
            }
        }
        if (exists) {
            st.skipped += 1;
            continue;
        }
        if (!any) continue;
        st.hours += 1;
        if (h + 3600 > now - cfg.tiers.raw.retention) {
            var w = try store.ChunkWriter.init(gpa, scratch, .raw, h, @intCast(iv), @intCast(slots));
            defer w.deinit();
            for (raws.items) |rs| try w.addSeries(rs.name, rs.scale, &.{rs.vals});
            try batch.write(raw_dir, store.chunkName(&nb, h), try w.finish());
            st.raw_chunks += 1;
        }
        for (cfg.tiers.rollups()) |tier| {
            if (h + 3600 <= now - tier.retention) continue;
            try store.rollupInto(gpa, scratch, cfg.data_dir, tier, h, @intCast(iv), raws.items, batch);
        }
        if (batch.pending.items.len >= store.Batch.limit) try batch.flush();
    }
}

fn importBuckets(gpa: Allocator, a: Allocator, cfg: *config.Config, scratch: *codec.Scratch, t: *const Table, targets: []const store.Tier, now: i64, st: *Stats, batch: *store.Batch) !void {
    _ = gpa;
    var list: std.ArrayList(store.BucketSeries) = .empty;
    for (t.segments.items) |*sg| {
        const rows = sg.rows();
        if (rows == 0) continue;
        const times = sg.cols[0];
        // bucket width from the timestamps (60 or 900)
        var width: i64 = 0;
        for (1..rows) |r| {
            const d = times[r] - times[r - 1];
            if (d > 0 and (width == 0 or d < width)) width = d;
        }
        if (width <= 0) width = if (rows > 0 and @mod(times[0], 900) == 0) 900 else 60;
        // buckets wider than the 15m tier's chunk cannot be merged anywhere
        if (width > 7 * 86400) continue;
        const start = times[0];
        // rows out of time order: those before the first row are skipped,
        // and a segment whose last row is before its first has no span
        const span_i = @divFloor(times[rows - 1] - start, width) + 1;
        if (span_i <= 0) continue;
        const span: usize = @intCast(span_i);
        var n_col: ?[]i64 = null;
        for (sg.specs, 0..) |sp, i| if (std.mem.eql(u8, specName(sp), "n")) {
            n_col = sg.cols[i];
        };
        const m = try mapSegment(a, sg);
        for (m, 0..) |mm, ci| {
            const mp = mm orelse continue;
            // matching ~max column
            var max_col: ?[]i64 = null;
            const base = specName(sg.specs[ci]);
            for (sg.specs, 0..) |sp, k| {
                const nm = specName(sp);
                if (nm.len == base.len + 4 and std.mem.startsWith(u8, nm, base) and std.mem.endsWith(u8, nm, "~max")) max_col = sg.cols[k];
            }
            const n = try a.alloc(i64, span);
            const avg = try a.alloc(i64, span);
            const mx = try a.alloc(i64, span);
            @memset(n, 0);
            var any = false;
            for (0..rows) |r| {
                const v = sg.cols[ci][r];
                if (v == MISSING) continue;
                const b_i = @divFloor(times[r] - start, width);
                if (b_i < 0 or b_i >= span) continue;
                const b: usize = @intCast(b_i);
                const cnt = if (n_col) |nc| (if (nc[r] == MISSING) 1 else nc[r]) else 1;
                n[b] = @max(cnt, 1);
                avg[b] = convert(v, mp.from_scale, mp.tgt);
                const mv = if (max_col) |mc| (if (mc[r] == MISSING) v else mc[r]) else v;
                mx[b] = convert(mv, mp.from_scale, mp.tgt);
                any = true;
            }
            if (!any) continue;
            const scale = if (mp.tgt.scale == 0) mp.from_scale else mp.tgt.scale;
            try list.append(a, .{ .name = mp.tgt.name, .scale = scale, .start = start, .interval = @intCast(width), .n = n, .min = avg, .avg = avg, .max = mx });
        }
    }
    for (targets) |tier| {
        // skip data past this tier's retention
        if (list.items.len == 0) break;
        if (list.items[0].start + 86400 <= now - tier.retention) continue;
        if (@mod(@as(i64, tier.interval), @as(i64, list.items[0].interval)) != 0) continue;
        try store.mergeBuckets(a, scratch, cfg.data_dir, tier, list.items, batch);
    }
    st.buckets_files += 1;
}

// ---------------------------------------------------------------- tests

const testing = std.testing;

test "parse host-telemetry archive and csv text" {
    var arena = std.heap.ArenaAllocator.init(testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const archive =
        \\#ht1 host=gpu-box os=Linux interval=1
        \\#meta {"if":{"eth0":"ether"}}
        \\#cols t,cpu/10,mused
        \\#rows 3
        \\1796600000,1,1
        \\455,,5
        \\20000,0,-100
        \\
    ;
    const t = try parseTable(a, archive, true);
    try testing.expectEqualStrings("gpu-box", t.host);
    const sg = t.segments.items[0];
    try testing.expectEqual(@as(usize, 3), sg.rows());
    try testing.expectEqual(@as(i64, 1796600002), sg.cols[0][2]);
    try testing.expectEqual(MISSING, sg.cols[1][1]);
    try testing.expectEqual(@as(i64, 460), sg.cols[1][2]);
    try testing.expectEqual(@as(i64, 19900), sg.cols[2][2]);
    const csv =
        \\#ht1 host=gpu-box os=Linux interval=1
        \\#cols t,cpu/10,load1/100
        \\1796600000,455,120
        \\1796600001,,130
        \\1796600002,44
    ;
    const c = try parseTable(a, csv, false);
    try testing.expectEqual(@as(usize, 2), c.segments.items[0].rows()); // torn last line dropped
    try testing.expectEqual(MISSING, c.segments.items[0].cols[1][1]);
}

test "metric name mapping and conversion" {
    var arena = std.heap.ArenaAllocator.init(testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const io = (try mapName(a, "st.iof")).?;
    try testing.expectEqualStrings("psi.io.f", io.name);
    try testing.expectEqual(@as(i64, 25), convert(250, 1, io)); // 250 ms/s stalled = 25%
    const t = (try mapName(a, "t.cpu")).?;
    try testing.expectEqual(@as(i64, 73), convert(731, 10, t));
    const u = (try mapName(a, "cbusy")).?;
    try testing.expectEqualStrings("ht.cbusy", u.name);
    try testing.expectEqual(@as(i64, 7), convert(7, 1, u));
    try testing.expect((try mapName(a, "psi.cpu")) == null);
    try testing.expectEqualStrings("cpu.nice", (try mapName(a, "nic")).?.name);
    // regression: 9e18 in a cpu/1 column (scale 10) panicked @intFromFloat
    const cpu = (try mapName(a, "cpu")).?;
    try testing.expectEqual(@as(i64, std.math.maxInt(i64)), convert(9_000_000_000_000_000_000, 1, cpu));
    try testing.expectEqual(@as(i64, std.math.minInt(i64)), convert(-9_000_000_000_000_000_000, 1, cpu));
    try testing.expectEqual(@as(u32, 1), specScale("cpu/0"));
}

test "archives with impossible timestamps are corrupt" {
    var arena = std.heap.ArenaAllocator.init(testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    try testing.expectError(error.Corrupt, parseTable(a,
        \\#cols t,cpu/10
        \\#rows 2
        \\-9000000000000000000,1
        \\9000000000000000000,1
        \\
    , true));
    try testing.expectError(error.Corrupt, parseTable(a,
        \\#cols t,cpu/10
        \\#rows 2
        \\,1
        \\1,1
        \\
    , true));
    try testing.expectError(error.Corrupt, parseTable(a,
        \\#cols t,cpu/10
        \\9000000000000000000,5
        \\
    , false));
}

test "rows out of time order are skipped, not a panic" {
    // regression: raw rows 3700,100,7300 and 1m rows 1000,100 panicked on
    // a negative slot / span cast
    const gpa = testing.allocator;
    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const a = arena.allocator();
    var pbuf: [512]u8 = undefined;
    const root = try store.tmpDir(&pbuf, "import");
    defer store.rmTree(root);
    var cfg = config.Config{ .arena = std.heap.ArenaAllocator.init(gpa), .data_dir = root };
    defer cfg.deinit();
    var scratch = codec.Scratch.init(gpa);
    defer scratch.deinit();
    var st = Stats{};
    var batch = store.Batch.init(gpa, root);
    defer batch.deinit();
    const base: i64 = 1_796_594_400; // an hour boundary
    const raw_text = try std.fmt.allocPrint(a, "#cols t,cpu/10\n{d},5\n{d},6\n{d},7\n", .{ base + 3700, base + 100, base + 7300 });
    const raw = try parseTable(a, raw_text, false);
    try importRaw(gpa, a, &cfg, &scratch, &raw, base + 30 * 86400, &st, &batch);
    try testing.expectEqual(@as(usize, 2), st.hours);
    const m1_text = try std.fmt.allocPrint(a, "#cols t,cpu/10\n{d},5\n{d},6\n", .{ base + 1000, base + 100 });
    const m1 = try parseTable(a, m1_text, false);
    try importBuckets(gpa, a, &cfg, &scratch, &m1, &.{ cfg.tiers.m1, cfg.tiers.m15 }, base + 86400, &st, &batch);
    const m1b_text = try std.fmt.allocPrint(a, "#cols t,cpu/10\n{d},5\n{d},6\n{d},7\n", .{ base + 120, base + 60, base + 240 });
    const m1b = try parseTable(a, m1b_text, false);
    try importBuckets(gpa, a, &cfg, &scratch, &m1b, &.{ cfg.tiers.m1, cfg.tiers.m15 }, base + 86400, &st, &batch);
    try batch.flush();
}

fn unhex(comptime h: []const u8) [h.len / 2]u8 {
    @setEvalBranchQuota(10_000);
    var out: [h.len / 2]u8 = undefined;
    _ = std.fmt.hexToBytes(&out, h) catch unreachable;
    return out;
}

/// std.compress.xz's own decoder, for the regression checks below.
fn stdXz(a: Allocator, blob: []const u8) ![]u8 {
    var in = std.Io.Reader.fixed(blob);
    var dec = try std.compress.xz.Decompress.init(&in, a, try a.alloc(u8, 1 << 16));
    defer dec.deinit();
    return dec.reader.allocRemaining(a, .unlimited);
}

test "xz: block checks, index and footer are verified; any cut is an error" {
    // regression: std's decoder does not verify block checks, and an
    // archive cut inside a block's check field decoded as a clean end, so a
    // damaged archive imported part of a day without an error
    var arena = std.heap.ArenaAllocator.init(testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const text = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n";
    // python lzma (preset 0: one stored LZMA2 chunk, so a flipped data byte
    // still decodes) and `xz -0 --block-size=20` (three blocks with sizes)
    const crc32 = unhex("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a");
    const crc64 = unhex("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a");
    const sha = unhex("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a");
    const none = unhex("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a");
    const multi = unhex("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a");
    const all = [_][]const u8{ &crc32, &crc64, &sha, &none, &multi };
    for (all) |x| {
        try testing.expectEqualStrings(text, try xzText(a, x));
        // trailing bytes after the footer are ignored, as std does
        try testing.expectEqualStrings(text, try xzText(a, try std.mem.concat(a, u8, &.{ x, "\x00\x00\x00\x00junk" })));
        // every cut is an error (std's decoder returned the text so far for a
        // cut inside a check field)
        for (0..x.len) |n| {
            if (xzText(a, x[0..n])) |_| {
                std.debug.print("cut at {d} of {d} decoded\n", .{ n, x.len });
                return error.TestUnexpectedResult;
            } else |_| {}
        }
    }
    // std accepted the single-block CRC32 archive cut in its check field:
    // the block is lost with no error ("0 rows")
    const cut = crc32[0 .. 12 + 12 + 3 + 52 + 1 + 2];
    try testing.expectEqualStrings("", try stdXz(a, cut));
    try testing.expectError(error.ReadFailed, xzText(a, cut));
    // a data byte changed ("1,2" -> "1,3"): std imports the wrong value,
    // the check rejects it; so does a changed check or index byte
    for ([_][]const u8{ &crc32, &crc64, &sha, &multi }) |x| {
        const bad = try a.dupe(u8, x);
        const at = std.mem.lastIndexOf(u8, bad, "1,2\n").?;
        bad[at + 2] = '3';
        try testing.expect((try stdXz(a, bad)).len == text.len);
        try testing.expectError(error.ReadFailed, xzText(a, bad));
    }
    for (all, 0..) |x, xi| for (12..x.len) |i| {
        // a flipped bit anywhere after the stream header is caught (a
        // block with check none relies on the index's sizes and CRC)
        const bad = try a.dupe(u8, x);
        bad[i] ^= 0x10;
        if (xzText(a, bad)) |got| {
            if (!std.mem.eql(u8, got, text) and xi != 3) {
                std.debug.print("flip at {d} decoded wrong text\n", .{i});
                return error.TestUnexpectedResult;
            }
        } else |_| {}
    };
    // the stream header keeps std's error names
    try testing.expectError(error.NotXzStream, xzText(a, "not xz at all"));
    try testing.expectError(error.EndOfStream, xzText(a, crc32[0..8]));
    var hb = crc32;
    hb[7] = 4;
    try testing.expectError(error.WrongChecksum, xzText(a, &hb));
}

test "xz: an LZMA chunk whose range coder does not end at code 0 is corrupt" {
    // regression: std's LZMA decoder accepted a chunk whose last bytes were
    // damaged when the decoded bytes came out the same (the block check
    // then matches too); liblzma, xz and Python reject it ("Corrupt input
    // data"), and so does the import now (PATH: ReadFailed)
    var arena = std.heap.ArenaAllocator.init(testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const text = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n";
    // python lzma.compress(text, check=CHECK_CRC32, preset=0): one LZMA
    // chunk, its data at bytes 30..85
    const good = unhex("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a");
    try testing.expectEqualStrings(text, try xzText(a, &good));
    // the last data byte 0x00 -> 0x01: same text, but code != 0 at the end
    var bad = good;
    bad[84] ^= 0x01;
    var in = std.Io.Reader.fixed(&bad);
    in.seek = 24;
    var out = std.Io.Writer.Allocating.init(a);
    var dec = try std.compress.lzma2.Decode.init(a);
    try testing.expectEqual(@as(u64, 62), try dec.decompress(&in, &out));
    try testing.expectEqualStrings(text, out.written());
    try testing.expectEqualStrings(text, try stdXz(a, &bad));
    try testing.expectError(error.ReadFailed, xzText(a, &bad));
    // python rejects every one of the 440 single-bit flips of the LZMA
    // data; so does xzText (std accepted 20 of them with the right text)
    for (30..85) |i| for (0..8) |bit| {
        var y = good;
        y[i] ^= @as(u8, 1) << @intCast(bit);
        if (xzText(a, &y)) |_| {
            std.debug.print("flip {d}.{d} decoded\n", .{ i, bit });
            return error.TestUnexpectedResult;
        } else |_| {}
    };
}

test "csv rows: memory grows linearly with the row count" {
    // regression: every row copied each column to a new arena slice (the
    // old one cannot be freed), so a 9,065-row CSV peaked at 11 GB
    var cap: [3]usize = undefined;
    for ([_]usize{ 500, 1000, 2000 }, 0..) |rows, k| {
        var arena = std.heap.ArenaAllocator.init(testing.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        var text: std.ArrayList(u8) = .empty;
        defer text.deinit(testing.allocator);
        try text.appendSlice(testing.allocator, "#ht1 host=t\n#cols t,cpu/10,load1/100,mused,mfree,t.cpu/10\n");
        for (0..rows) |i| {
            var lb: [96]u8 = undefined;
            try text.appendSlice(testing.allocator, try std.fmt.bufPrint(&lb, "{d},{d},{d},{d},{d},{d}\n", .{ 1796600000 + i, i % 1000, i % 300, i, i * 2, 400 + i % 90 }));
        }
        const before = arena.queryCapacity();
        const t = try parseTable(a, text.items, false);
        try testing.expectEqual(rows, t.segments.items[0].rows());
        try testing.expectEqual(@as(i64, @intCast(1796600000 + rows - 1)), t.segments.items[0].cols[0][rows - 1]);
        try testing.expectEqual(@as(i64, @intCast(rows - 1)), t.segments.items[0].cols[3][rows - 1]);
        cap[k] = arena.queryCapacity() - before;
        // 6 columns × 8 bytes a row; growth by doubling leaves at most a few
        // times that (it was rows² / 2 × 48 bytes: 96 MB for 2000 rows)
        try testing.expect(cap[k] < 6 * 8 * rows * 8 + 64 * 1024);
    }
    // four times the rows: not sixteen times the memory (arena block sizes
    // make the ratio noisy; measured 5.9)
    try testing.expect(cap[2] < 10 * cap[0]);
}
