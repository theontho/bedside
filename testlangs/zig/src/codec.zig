//! Column codec: integer series -> compact bytes.
//!
//! A column is a fixed number of slots; each slot holds a scaled integer or is
//! missing. Encoding (see docs/FORMAT.md, "Column encoding"):
//!
//!   presence   varint run count, then run lengths (present, missing, present, ...)
//!   mode       u8: 0 empty, 1 const, 2 frame-of-reference, 3 delta, 4 delta-of-delta
//!   payload    mode-specific header varints + Simple-8b words
//!
//! The encoder tries every mode on the present values and keeps the smallest.
const std = @import("std");
const Allocator = std.mem.Allocator;

/// Missing value marker inside i64 columns.
pub const MISSING: i64 = std.math.minInt(i64);

pub const Mode = enum(u8) { empty = 0, constant = 1, frame = 2, delta = 3, dod = 4 };

pub const Error = error{ Corrupt, OutOfMemory };

pub inline fn zigzag(v: i64) u64 {
    return @bitCast((v << 1) ^ (v >> 63));
}

pub inline fn unzigzag(u: u64) i64 {
    const s: i64 = @bitCast(u >> 1);
    return s ^ -@as(i64, @intCast(u & 1));
}

/// Growable byte buffer with an attached allocator.
pub const Buf = struct {
    list: std.ArrayList(u8) = .empty,
    gpa: Allocator,

    pub fn init(gpa: Allocator) Buf {
        return .{ .gpa = gpa };
    }
    pub fn deinit(b: *Buf) void {
        b.list.deinit(b.gpa);
    }
    pub fn items(b: *const Buf) []u8 {
        return b.list.items;
    }
    pub fn len(b: *const Buf) usize {
        return b.list.items.len;
    }
    pub fn clear(b: *Buf) void {
        b.list.clearRetainingCapacity();
    }
    pub fn byte(b: *Buf, v: u8) !void {
        try b.list.append(b.gpa, v);
    }
    pub fn bytes(b: *Buf, v: []const u8) !void {
        try b.list.appendSlice(b.gpa, v);
    }
    pub fn varint(b: *Buf, v_in: u64) !void {
        var v = v_in;
        while (v >= 0x80) {
            try b.byte(@as(u8, @truncate(v)) | 0x80);
            v >>= 7;
        }
        try b.byte(@truncate(v));
    }
    pub fn svarint(b: *Buf, v: i64) !void {
        try b.varint(zigzag(v));
    }
    pub fn int(b: *Buf, comptime T: type, v: T) !void {
        var tmp: [@sizeOf(T)]u8 = undefined;
        std.mem.writeInt(T, &tmp, v, .little);
        try b.bytes(&tmp);
    }
    /// Length-prefixed (varint) string.
    pub fn str(b: *Buf, s: []const u8) !void {
        try b.varint(s.len);
        try b.bytes(s);
    }
};

/// Bounds-checked reader over a byte slice.
pub const Reader = struct {
    data: []const u8,
    pos: usize = 0,

    pub fn init(data: []const u8) Reader {
        return .{ .data = data };
    }
    pub fn rest(r: *const Reader) usize {
        return r.data.len - r.pos;
    }
    pub fn byte(r: *Reader) Error!u8 {
        if (r.pos >= r.data.len) return error.Corrupt;
        r.pos += 1;
        return r.data[r.pos - 1];
    }
    pub fn take(r: *Reader, n: usize) Error![]const u8 {
        if (n > r.rest()) return error.Corrupt;
        r.pos += n;
        return r.data[r.pos - n .. r.pos];
    }
    pub fn varint(r: *Reader) Error!u64 {
        var v: u64 = 0;
        var shift: u7 = 0;
        while (true) {
            const b = try r.byte();
            if (shift == 63 and b > 1) return error.Corrupt;
            v |= @as(u64, b & 0x7f) << @intCast(shift);
            if (b & 0x80 == 0) return v;
            shift += 7;
            if (shift > 63) return error.Corrupt;
        }
    }
    pub fn svarint(r: *Reader) Error!i64 {
        return unzigzag(try r.varint());
    }
    pub fn int(r: *Reader, comptime T: type) Error!T {
        const s = try r.take(@sizeOf(T));
        return std.mem.readInt(T, s[0..@sizeOf(T)], .little);
    }
    pub fn str(r: *Reader) Error![]const u8 {
        const n = try r.varint();
        if (n > r.rest()) return error.Corrupt;
        return r.take(@intCast(n));
    }
};

// ---------------------------------------------------------------- Simple-8b

/// (count, bits) per selector. Selectors 0 and 1 are runs of zeros.
const sel_count = [16]u8{ 240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1 };
const sel_bits = [16]u8{ 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60 };

pub const max_simple8b: u64 = (1 << 60) - 1;

fn bitsNeeded(v: u64) u8 {
    return if (v == 0) 0 else @intCast(64 - @clz(v));
}

/// Append Simple-8b words for `vals` (each must be <= max_simple8b).
/// Returns the number of words written.
pub fn simple8bEncode(out: *Buf, vals: []const u64) !usize {
    var i: usize = 0;
    var words: usize = 0;
    while (i < vals.len) {
        const remaining = vals.len - i;
        var sel: u8 = 0;
        while (sel < 16) : (sel += 1) {
            const n = @min(@as(usize, sel_count[sel]), remaining);
            // Zero-run selectors only for full runs, so the decoder knows n.
            if (sel < 2 and remaining < sel_count[sel]) continue;
            const bits = sel_bits[sel];
            var ok = true;
            for (vals[i .. i + n]) |v| {
                if (bitsNeeded(v) > bits) {
                    ok = false;
                    break;
                }
            }
            if (ok) break;
        }
        std.debug.assert(sel < 16);
        const n = @min(@as(usize, sel_count[sel]), remaining);
        var word: u64 = @as(u64, sel) << 60;
        if (sel >= 2) {
            const bits: u6 = @intCast(sel_bits[sel]);
            for (vals[i .. i + n], 0..) |v, k| {
                word |= v << @intCast(@as(u32, bits) * @as(u32, @intCast(k)));
            }
        }
        try out.int(u64, word);
        words += 1;
        i += n;
    }
    return words;
}

/// Decode exactly `out.len` values from `nwords` words read from `r`.
pub fn simple8bDecode(r: *Reader, nwords: usize, out: []u64) Error!void {
    var i: usize = 0;
    var w: usize = 0;
    while (w < nwords) : (w += 1) {
        const word = try r.int(u64);
        const sel: u4 = @intCast(word >> 60);
        const n: usize = sel_count[sel];
        const bits = sel_bits[sel];
        const take = @min(n, out.len - i);
        if (take == 0) return error.Corrupt;
        if (sel < 2) {
            if (n > out.len - i) return error.Corrupt;
            @memset(out[i .. i + n], 0);
        } else {
            const mask: u64 = (@as(u64, 1) << @intCast(bits)) - 1;
            var k: usize = 0;
            while (k < take) : (k += 1) {
                out[i + k] = (word >> @intCast(bits * k)) & mask;
            }
        }
        i += take;
    }
    if (i != out.len) return error.Corrupt;
}

// ---------------------------------------------------------------- columns

/// Scratch space reused across columns so steady-state encoding doesn't allocate.
pub const Scratch = struct {
    gpa: Allocator,
    vals: std.ArrayList(i64) = .empty,
    u: std.ArrayList(u64) = .empty,
    tmp: [4]Buf,

    pub fn init(gpa: Allocator) Scratch {
        return .{ .gpa = gpa, .tmp = .{ Buf.init(gpa), Buf.init(gpa), Buf.init(gpa), Buf.init(gpa) } };
    }
    pub fn deinit(s: *Scratch) void {
        s.vals.deinit(s.gpa);
        s.u.deinit(s.gpa);
        for (&s.tmp) |*t| t.deinit();
    }
};

fn encodeMode(s: *Scratch, out: *Buf, mode: Mode, vals: []const i64) !void {
    s.u.clearRetainingCapacity();
    try s.u.ensureTotalCapacity(s.gpa, vals.len);
    switch (mode) {
        .empty => {},
        .constant => try out.svarint(vals[0]),
        .frame => {
            var lo = vals[0];
            for (vals) |v| lo = @min(lo, v);
            try out.svarint(lo);
            for (vals) |v| s.u.appendAssumeCapacity(@as(u64, @bitCast(v -% lo)));
        },
        .delta => {
            try out.svarint(vals[0]);
            var prev = vals[0];
            for (vals[1..]) |v| {
                s.u.appendAssumeCapacity(zigzag(v -% prev));
                prev = v;
            }
        },
        .dod => {
            try out.svarint(vals[0]);
            if (vals.len >= 2) {
                var pd = vals[1] -% vals[0];
                try out.svarint(pd);
                var prev = vals[1];
                for (vals[2..]) |v| {
                    const d = v -% prev;
                    s.u.appendAssumeCapacity(zigzag(d -% pd));
                    pd = d;
                    prev = v;
                }
            }
        },
    }
    if (mode == .empty or mode == .constant) return;
    for (s.u.items) |x| if (x > max_simple8b) return error.Overflow;
    // Word count is written first, so encode into a sub-buffer.
    var words = &s.tmp[3];
    words.clear();
    const n = try simple8bEncode(words, s.u.items);
    try out.varint(n);
    try out.bytes(words.items());
}

/// Encode one column of `slots.len` slots (MISSING = absent) onto `out`.
pub fn encodeColumn(s: *Scratch, out: *Buf, slots: []const i64) !void {
    // presence runs
    s.vals.clearRetainingCapacity();
    {
        // count runs first
        var nruns: usize = 0;
        var present = true;
        var run: usize = 0;
        var i: usize = 0;
        var tmp = &s.tmp[0];
        tmp.clear();
        while (i < slots.len) : (i += 1) {
            const p = slots[i] != MISSING;
            if (p != present) {
                try tmp.varint(run);
                nruns += 1;
                run = 0;
                present = p;
            }
            run += 1;
            if (p) try s.vals.append(s.gpa, slots[i]);
        }
        try tmp.varint(run);
        nruns += 1;
        try out.varint(nruns);
        try out.bytes(tmp.items());
    }
    const vals = s.vals.items;
    if (vals.len == 0) return out.byte(@intFromEnum(Mode.empty));
    var all_same = true;
    for (vals) |v| if (v != vals[0]) {
        all_same = false;
        break;
    };
    if (all_same) {
        try out.byte(@intFromEnum(Mode.constant));
        return out.svarint(vals[0]);
    }
    var best: ?Mode = null;
    var best_len: usize = std.math.maxInt(usize);
    var cand = &s.tmp[1];
    const modes = [_]Mode{ .frame, .delta, .dod };
    for (modes) |m| {
        cand.clear();
        encodeMode(s, cand, m, vals) catch |e| switch (e) {
            error.Overflow => continue,
            else => return e,
        };
        if (cand.len() < best_len) {
            best_len = cand.len();
            best = m;
            std.mem.swap(Buf, &s.tmp[1], &s.tmp[2]);
            cand = &s.tmp[1];
        }
    }
    const m = best orelse return error.Overflow; // values span > 2^60
    try out.byte(@intFromEnum(m));
    try out.bytes(s.tmp[2].items());
}

fn readWords(r: *Reader, out: []u64) Error!void {
    const nw = try r.varint();
    if (nw > r.rest() / 8) return error.Corrupt;
    try simple8bDecode(r, @intCast(nw), out);
}

/// Decode a column into `out` (whose length is the slot count).
pub fn decodeColumn(r: *Reader, out: []i64, u_scratch: *std.ArrayList(u64), gpa: Allocator) Error!void {
    const nruns = try r.varint();
    if (nruns == 0 or nruns > out.len + 1) return error.Corrupt;
    // First pass: fill presence with a marker, count present.
    var pos: usize = 0;
    var present = true;
    var npresent: usize = 0;
    var k: u64 = 0;
    while (k < nruns) : (k += 1) {
        const run = try r.varint();
        if (run > out.len - pos) return error.Corrupt;
        const n: usize = @intCast(run);
        @memset(out[pos .. pos + n], if (present) 0 else MISSING);
        if (present) npresent += n;
        pos += n;
        present = !present;
    }
    if (pos != out.len) return error.Corrupt;
    const mode = std.enums.fromInt(Mode, try r.byte()) orelse return error.Corrupt;
    if (mode == .empty) {
        if (npresent != 0) return error.Corrupt;
        return;
    }
    if (npresent == 0) return error.Corrupt;
    u_scratch.clearRetainingCapacity();
    try u_scratch.resize(gpa, npresent);
    const vals = u_scratch.items; // reused as i64 via bitcast
    switch (mode) {
        .empty => unreachable,
        .constant => {
            const c = try r.svarint();
            for (vals) |*v| v.* = @bitCast(c);
        },
        .frame => {
            const lo = try r.svarint();
            try readWords(r, vals);
            for (vals) |*v| v.* = @bitCast(lo +% @as(i64, @bitCast(v.*)));
        },
        .delta => {
            var prev = try r.svarint();
            const tail = vals[1..];
            try readWords(r, tail);
            vals[0] = @bitCast(prev);
            for (tail) |*v| {
                prev +%= unzigzag(v.*);
                v.* = @bitCast(prev);
            }
        },
        .dod => {
            var prev = try r.svarint();
            vals[0] = @bitCast(prev);
            if (vals.len >= 2) {
                var d = try r.svarint();
                prev +%= d;
                vals[1] = @bitCast(prev);
                const tail = vals[2..];
                try readWords(r, tail);
                for (tail) |*v| {
                    d +%= unzigzag(v.*);
                    prev +%= d;
                    v.* = @bitCast(prev);
                }
            } else try readWords(r, vals[0..0]);
        },
    }
    var j: usize = 0;
    for (out) |*o| {
        if (o.* != MISSING) {
            o.* = @bitCast(vals[j]);
            j += 1;
        }
    }
}

// ---------------------------------------------------------------- tests

const testing = std.testing;

fn roundTrip(slots: []const i64) !usize {
    var s = Scratch.init(testing.allocator);
    defer s.deinit();
    var out = Buf.init(testing.allocator);
    defer out.deinit();
    try encodeColumn(&s, &out, slots);
    const back = try testing.allocator.alloc(i64, slots.len);
    defer testing.allocator.free(back);
    var u: std.ArrayList(u64) = .empty;
    defer u.deinit(testing.allocator);
    var r = Reader.init(out.items());
    try decodeColumn(&r, back, &u, testing.allocator);
    try testing.expectEqual(out.len(), r.pos);
    try testing.expectEqualSlices(i64, slots, back);
    return out.len();
}

test "zigzag" {
    const cases = [_]i64{ 0, 1, -1, 2, -2, std.math.maxInt(i64), std.math.minInt(i64) + 1, std.math.minInt(i64) };
    for (cases) |c| try testing.expectEqual(c, unzigzag(zigzag(c)));
    try testing.expectEqual(@as(u64, 1), zigzag(-1));
    try testing.expectEqual(@as(u64, 2), zigzag(1));
}

test "varint" {
    var b = Buf.init(testing.allocator);
    defer b.deinit();
    const cases = [_]u64{ 0, 1, 127, 128, 300, 1 << 35, std.math.maxInt(u64) };
    for (cases) |c| try b.varint(c);
    var r = Reader.init(b.items());
    for (cases) |c| try testing.expectEqual(c, try r.varint());
    try testing.expectError(error.Corrupt, r.varint());
}

test "simple8b round trip" {
    var b = Buf.init(testing.allocator);
    defer b.deinit();
    var vals: [1000]u64 = undefined;
    var prng = std.Random.DefaultPrng.init(1);
    const rnd = prng.random();
    for (&vals, 0..) |*v, i| v.* = if (i % 97 < 50) 0 else rnd.int(u64) >> @intCast(4 + rnd.uintLessThan(u32, 60));
    const n = try simple8bEncode(&b, &vals);
    var out: [1000]u64 = undefined;
    var r = Reader.init(b.items());
    try simple8bDecode(&r, n, &out);
    try testing.expectEqualSlices(u64, &vals, &out);
}

test "column modes" {
    // constant
    var c: [3600]i64 = undefined;
    @memset(&c, 42);
    try testing.expect(try roundTrip(&c) < 10);
    // all missing
    @memset(&c, MISSING);
    try testing.expect(try roundTrip(&c) < 6);
    // linear ramp (dod -> all zeros)
    for (&c, 0..) |*v, i| v.* = @as(i64, @intCast(i)) * 7 + 1000;
    try testing.expect(try roundTrip(&c) < 150);
    // gaps
    for (&c, 0..) |*v, i| v.* = if (i % 600 < 30) MISSING else @as(i64, @intCast(i % 17));
    _ = try roundTrip(&c);
    // single value, two values
    _ = try roundTrip(&[_]i64{5});
    _ = try roundTrip(&[_]i64{ 5, -9 });
    _ = try roundTrip(&[_]i64{ MISSING, 3 });
    // extremes
    _ = try roundTrip(&[_]i64{ std.math.maxInt(i32), std.math.minInt(i32), 0, std.math.maxInt(i32) });
}

test "column fuzz" {
    var prng = std.Random.DefaultPrng.init(0xC0FFEE);
    const rnd = prng.random();
    var buf: [4000]i64 = undefined;
    var iter: usize = 0;
    while (iter < 400) : (iter += 1) {
        const n = 1 + rnd.uintLessThan(usize, buf.len);
        const slots = buf[0..n];
        const style = rnd.uintLessThan(u8, 5);
        const amp: i64 = @as(i64, 1) << @intCast(rnd.uintLessThan(u6, 40));
        var x: i64 = rnd.intRangeAtMost(i64, -amp, amp);
        for (slots) |*v| {
            switch (style) {
                0 => x = rnd.intRangeAtMost(i64, -amp, amp),
                1 => x +%= rnd.intRangeAtMost(i64, -3, 3),
                2 => x +%= 5,
                3 => x = if (rnd.boolean()) 0 else amp,
                else => x = rnd.intRangeAtMost(i64, std.math.minInt(i32), std.math.maxInt(i32)),
            }
            v.* = if (rnd.uintLessThan(u8, 100) < 3) MISSING else x;
        }
        _ = try roundTrip(slots);
    }
}

test "decode garbage never crashes" {
    var prng = std.Random.DefaultPrng.init(7);
    const rnd = prng.random();
    var bytes: [256]u8 = undefined;
    var out: [500]i64 = undefined;
    var u: std.ArrayList(u64) = .empty;
    defer u.deinit(testing.allocator);
    var iter: usize = 0;
    while (iter < 5000) : (iter += 1) {
        const n = rnd.uintLessThan(usize, bytes.len);
        rnd.bytes(bytes[0..n]);
        const m = 1 + rnd.uintLessThan(usize, out.len);
        var r = Reader.init(bytes[0..n]);
        decodeColumn(&r, out[0..m], &u, testing.allocator) catch {};
    }
}
