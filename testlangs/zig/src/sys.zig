//! Thin libc wrappers. Zig 0.17's std.posix no longer exposes most syscalls
//! directly and std.Io needs an event loop, so vitals talks to libc itself.
const std = @import("std");
const builtin = @import("builtin");
pub const c = std.c;
const Allocator = std.mem.Allocator;

pub const is_linux = builtin.os.tag == .linux;
pub const is_macos = builtin.os.tag.isDarwin();

pub const Error = error{ NotFound, Exists, Access, Sys, NameTooLong, OutOfMemory };

pub fn errnoErr() Error {
    return switch (@as(c.E, @enumFromInt(c._errno().*))) {
        .NOENT => error.NotFound,
        .EXIST => error.Exists,
        .ACCES, .PERM => error.Access,
        else => error.Sys,
    };
}

pub fn errnoValue() c.E {
    return @enumFromInt(c._errno().*);
}

/// Null-terminate a path into `buf`.
pub fn z(buf: []u8, s: []const u8) Error![:0]const u8 {
    if (s.len + 1 > buf.len) return error.NameTooLong;
    @memcpy(buf[0..s.len], s);
    buf[s.len] = 0;
    return buf[0..s.len :0];
}

/// Format and null-terminate into `buf`.
pub fn fmtz(buf: []u8, comptime f: []const u8, args: anytype) Error![:0]const u8 {
    const s = std.fmt.bufPrint(buf[0 .. buf.len - 1], f, args) catch return error.NameTooLong;
    buf[s.len] = 0;
    return buf[0..s.len :0];
}

pub fn openRead(path: [:0]const u8) Error!c.fd_t {
    const fd = c.open(path.ptr, .{ .ACCMODE = .RDONLY, .CLOEXEC = true });
    if (fd < 0) return errnoErr();
    return fd;
}

pub fn openFlags(path: [:0]const u8, flags: c.O, mode: c.mode_t) Error!c.fd_t {
    var f = flags;
    f.CLOEXEC = true;
    const fd = c.open(path.ptr, f, mode);
    if (fd < 0) return errnoErr();
    return fd;
}

pub fn close(fd: c.fd_t) void {
    _ = c.close(fd);
}

/// One pread at offset 0, for files the kernel generates whole on each read:
/// /proc/<pid>/{stat,io,status} and sysfs attributes (one seq_file record or
/// one sysfs show()). Such a read returns everything that fits in `buf`, so
/// the extra pread that preadAll makes to see end of file (about 0.3 to
/// 0.8 us each on /proc) would only return 0. Not for multi-record files
/// such as /proc/stat or /proc/diskstats, where a read can stop at a page.
pub fn preadOnce(fd: c.fd_t, buf: []u8) Error![]u8 {
    while (true) {
        const r = c.pread(fd, buf.ptr, buf.len, 0);
        if (r < 0) {
            if (errnoValue() == .INTR) continue;
            return errnoErr();
        }
        return buf[0..@intCast(r)];
    }
}

/// pread at offset 0 into buf; /proc and sysfs regenerate content on each read.
pub fn preadAll(fd: c.fd_t, buf: []u8) Error![]u8 {
    var n: usize = 0;
    while (n < buf.len) {
        const r = c.pread(fd, buf[n..].ptr, buf.len - n, @intCast(n));
        if (r < 0) {
            if (errnoValue() == .INTR) continue;
            return errnoErr();
        }
        if (r == 0) break;
        n += @intCast(r);
    }
    return buf[0..n];
}

pub fn readAt(fd: c.fd_t, buf: []u8, off: u64) Error!usize {
    while (true) {
        const r = c.pread(fd, buf.ptr, buf.len, @intCast(off));
        if (r < 0) {
            if (errnoValue() == .INTR) continue;
            return errnoErr();
        }
        return @intCast(r);
    }
}

pub fn read(fd: c.fd_t, buf: []u8) Error!usize {
    while (true) {
        const r = c.read(fd, buf.ptr, buf.len);
        if (r < 0) {
            const e = errnoValue();
            if (e == .INTR) continue;
            if (e == .AGAIN) return error.Sys;
            return errnoErr();
        }
        return @intCast(r);
    }
}

/// A peer that closes first (a daemon restarting, or at its client cap)
/// must not kill the TUI or a CLI command with SIGPIPE: writes fail with
/// EPIPE instead and the connection counts as lost. Process-wide, as Rust
/// and Nim do.
pub fn ignoreSigpipe() void {
    var ign = std.mem.zeroes(c.Sigaction);
    ign.handler = .{ .handler = c.SIG.IGN };
    _ = c.sigaction(c.SIG.PIPE, &ign, null);
}

pub fn writeAll(fd: c.fd_t, data: []const u8) Error!void {
    var off: usize = 0;
    while (off < data.len) {
        const r = c.write(fd, data[off..].ptr, data.len - off);
        if (r < 0) {
            if (errnoValue() == .INTR) continue;
            return errnoErr();
        }
        off += @intCast(r);
    }
}

/// Read a small file (sysfs attribute) into buf; returns trimmed content.
pub fn readSmall(path: [:0]const u8, buf: []u8) ?[]const u8 {
    const fd = openRead(path) catch return null;
    defer close(fd);
    const s = preadAll(fd, buf) catch return null;
    return std.mem.trim(u8, s, " \t\r\n");
}

pub fn readFileAlloc(gpa: Allocator, path: [:0]const u8, max: usize) Error![]u8 {
    const fd = try openRead(path);
    defer close(fd);
    var list: std.ArrayList(u8) = .empty;
    errdefer list.deinit(gpa);
    var off: usize = 0;
    while (true) {
        try list.ensureTotalCapacity(gpa, off + 65536);
        list.items.len = list.capacity;
        const r = c.read(fd, list.items[off..].ptr, list.items.len - off);
        if (r < 0) {
            if (errnoValue() == .INTR) continue;
            list.items.len = off;
            return errnoErr();
        }
        if (r == 0) break;
        off += @intCast(r);
        if (off > max) {
            list.items.len = off;
            return error.Sys;
        }
    }
    list.items.len = off;
    return list.toOwnedSlice(gpa);
}

/// Make a file's data and metadata durable; 0 or -1 with errno, like fsync.
/// On macOS fsync() only hands the data to the drive, which may keep it in
/// its write cache; F_FULLFSYNC also flushes that cache. It falls back to
/// fsync() where the file system does not support it.
pub fn fsync(fd: c.fd_t) c_int {
    if (builtin.os.tag.isDarwin()) {
        if (c.fcntl(fd, c.F.FULLFSYNC) == 0) return 0;
    }
    return c.fsync(fd);
}

pub fn mkdirp(path: []const u8) Error!void {
    var buf: [1024]u8 = undefined;
    if (path.len >= buf.len) return error.NameTooLong;
    var i: usize = 1;
    while (i <= path.len) : (i += 1) {
        if (i == path.len or path[i] == '/') {
            const p = try z(&buf, path[0..i]);
            if (c.mkdir(p.ptr, 0o700) != 0) {
                const e = errnoValue();
                if (e != .EXIST) return errnoErr();
            }
        }
    }
}

pub fn fsyncDir(dir: []const u8) void {
    var buf: [1024]u8 = undefined;
    const p = z(&buf, dir) catch return;
    const fd = c.open(p.ptr, .{ .ACCMODE = .RDONLY, .CLOEXEC = true, .DIRECTORY = true });
    if (fd < 0) return;
    _ = fsync(fd);
    _ = c.close(fd);
}

/// Full-sync a file by name (see `fsync`).
pub fn fsyncPath(path: [:0]const u8) Error!void {
    const fd = try openRead(path);
    defer close(fd);
    if (fsync(fd) != 0) return errnoErr();
}

/// Write `data` to dir/name atomically: temp file, fsync, rename, fsync dir.
pub fn writeAtomic(dir: []const u8, name: []const u8, data: []const u8) Error!void {
    var tbuf: [1024]u8 = undefined;
    var fbuf: [1024]u8 = undefined;
    const tmp = try fmtz(&tbuf, "{s}/.tmp-{s}", .{ dir, name });
    const final = try fmtz(&fbuf, "{s}/{s}", .{ dir, name });
    const fd = try openFlags(tmp, .{ .ACCMODE = .WRONLY, .CREAT = true, .TRUNC = true }, 0o600);
    errdefer _ = c.unlink(tmp.ptr);
    {
        defer close(fd);
        try writeAll(fd, data);
        if (fsync(fd) != 0) return errnoErr();
    }
    if (c.rename(tmp.ptr, final.ptr) != 0) return errnoErr();
    fsyncDir(dir);
}

pub fn unlink(path: [:0]const u8) void {
    _ = c.unlink(path.ptr);
}

pub fn exists(path: [:0]const u8) bool {
    return c.access(path.ptr, 0) == 0;
}

pub fn fileSize(path: [:0]const u8) ?u64 {
    const fd = openRead(path) catch return null;
    defer close(fd);
    const end = c.lseek(fd, 0, c.SEEK.END);
    if (end < 0) return null;
    return @intCast(end);
}

/// Modification time in ns (statx on Linux, where std.c.Stat is void in 0.17).
pub fn mtimeNs(path: [:0]const u8) ?i128 {
    if (comptime is_linux) {
        const linux = std.os.linux;
        var sx: linux.Statx = undefined;
        if (linux.errno(linux.statx(linux.AT.FDCWD, path.ptr, 0, .{ .MTIME = true }, &sx)) != .SUCCESS) return null;
        return @as(i128, sx.mtime.sec) * std.time.ns_per_s + sx.mtime.nsec;
    } else {
        var st: c.Stat = undefined;
        if (c.stat(path.ptr, &st) != 0) return null;
        return @as(i128, st.mtime().sec) * std.time.ns_per_s + st.mtime().nsec;
    }
}

/// Iterate directory entry names (skips . and ..).
pub const DirIter = struct {
    dir: *c.DIR,
    pub fn open(path: []const u8) ?DirIter {
        var buf: [1024]u8 = undefined;
        const p = z(&buf, path) catch return null;
        const d = c.opendir(p.ptr) orelse return null;
        return .{ .dir = d };
    }
    pub fn next(it: *DirIter) ?[]const u8 {
        while (true) {
            const ent = c.readdir(it.dir) orelse return null;
            const name = std.mem.sliceTo(&ent.name, 0);
            if (std.mem.eql(u8, name, ".") or std.mem.eql(u8, name, "..")) continue;
            return name;
        }
    }
    pub fn close(it: *DirIter) void {
        _ = c.closedir(it.dir);
    }
};

pub fn nowNs() i128 {
    var ts: c.timespec = undefined;
    _ = c.clock_gettime(c.CLOCK.REALTIME, &ts);
    return @as(i128, ts.sec) * std.time.ns_per_s + ts.nsec;
}

pub fn now() i64 {
    var ts: c.timespec = undefined;
    _ = c.clock_gettime(c.CLOCK.REALTIME, &ts);
    return @intCast(ts.sec);
}

pub fn monoNs() u64 {
    var ts: c.timespec = undefined;
    _ = c.clock_gettime(c.CLOCK.MONOTONIC, &ts);
    return @as(u64, @intCast(ts.sec)) * std.time.ns_per_s + @as(u64, @intCast(ts.nsec));
}

pub fn getenv(name: [:0]const u8) ?[]const u8 {
    const v = c.getenv(name.ptr) orelse return null;
    return std.mem.sliceTo(v, 0);
}

pub fn sleepMs(ms: u64) void {
    var ts: c.timespec = .{ .sec = @intCast(ms / 1000), .nsec = @intCast((ms % 1000) * std.time.ns_per_ms) };
    while (c.nanosleep(&ts, &ts) != 0) {}
}

pub fn hostname(buf: []u8) []const u8 {
    if (c.gethostname(buf.ptr, buf.len) != 0) return "localhost";
    const s = std.mem.sliceTo(buf, 0);
    if (std.mem.indexOfScalar(u8, s, '.')) |dot| return s[0..dot];
    return s;
}

const IfAddrsC = extern struct {
    next: ?*IfAddrsC,
    name: [*:0]const u8,
    flags: c_uint,
    addr: ?*const [16]u8,
    netmask: ?*anyopaque,
    ifu: ?*anyopaque,
    data: ?*anyopaque,
};
const getifaddrs_c = @extern(*const fn (*?*IfAddrsC) callconv(.c) c_int, .{ .name = "getifaddrs" });
const freeifaddrs_c = @extern(*const fn (?*IfAddrsC) callconv(.c) void, .{ .name = "freeifaddrs" });

/// First IPv4 address of interface `name` as dotted text, or null.
pub fn ipv4Of(name: []const u8, buf: []u8) ?[]const u8 {
    var head: ?*IfAddrsC = null;
    if (getifaddrs_c(&head) != 0) return null;
    defer freeifaddrs_c(head);
    var it = head;
    while (it) |ifa| : (it = ifa.next) {
        if (!std.mem.eql(u8, std.mem.sliceTo(ifa.name, 0), name)) continue;
        const a = ifa.addr orelse continue;
        // sockaddr_in: BSD has (len u8, family u8), Linux (family u16 LE)
        const fam = if (is_macos) a[1] else a[0];
        if (fam != 2) continue;
        return std.fmt.bufPrint(buf, "{d}.{d}.{d}.{d}", .{ a[4], a[5], a[6], a[7] }) catch null;
    }
    return null;
}

/// True when `addr` ("host:port" or "host") names this machine: localhost,
/// 127.x, or an IPv4 address of one of its interfaces (e.g. its tailnet IP).
pub fn isLocalAddr(addr: []const u8) bool {
    const host = if (std.mem.lastIndexOfScalar(u8, addr, ':')) |i| addr[0..i] else addr;
    if (std.mem.eql(u8, host, "localhost") or std.mem.startsWith(u8, host, "127.")) return true;
    var head: ?*IfAddrsC = null;
    if (getifaddrs_c(&head) != 0) return false;
    defer freeifaddrs_c(head);
    var it = head;
    while (it) |ifa| : (it = ifa.next) {
        const a = ifa.addr orelse continue;
        const fam = if (is_macos) a[1] else a[0];
        if (fam != 2) continue;
        var buf: [16]u8 = undefined;
        const t = std.fmt.bufPrint(&buf, "{d}.{d}.{d}.{d}", .{ a[4], a[5], a[6], a[7] }) catch continue;
        if (std.mem.eql(u8, t, host)) return true;
    }
    return false;
}

/// Float to i64 that cannot panic: NaN is 0, out-of-range values saturate.
/// For values that come from another host or from disk.
pub fn satI64(v: f64) i64 {
    if (std.math.isNan(v)) return 0;
    if (v >= 0x1p63) return std.math.maxInt(i64);
    if (v <= -0x1p63) return std.math.minInt(i64);
    return @intFromFloat(v);
}

/// Float to usize clamped to [0, max] (NaN is 0).
pub fn clampUsize(v: f64, max: usize) usize {
    if (std.math.isNan(v) or v <= 0) return 0;
    const m: f64 = @floatFromInt(max);
    if (v >= m) return max;
    return @intFromFloat(v);
}

/// Times from disk or the network outside ±2^62 s cannot be real and would
/// overflow slot arithmetic (start + i * interval); callers skip them.
pub const sane_time: i64 = 1 << 62;
pub fn saneTime(t: i64) bool {
    return t > -sane_time and t < sane_time;
}

/// The longest prefix of `s` of at most `max` bytes that does not end in the
/// middle of a UTF-8 sequence.
pub fn utf8Prefix(s: []const u8, max: usize) []const u8 {
    if (s.len <= max) return s;
    var n = max;
    // back off continuation bytes (10xxxxxx), then the lead byte if its
    // sequence does not fit
    while (n > 0 and s[n] & 0xC0 == 0x80) n -= 1;
    return s[0..n];
}

test "utf8Prefix" {
    try std.testing.expectEqualStrings("ab", utf8Prefix("ab", 5));
    try std.testing.expectEqualStrings("a", utf8Prefix("a\u{00e9}", 2)); // é is 2 bytes
    try std.testing.expectEqualStrings("a\u{00e9}", utf8Prefix("a\u{00e9}b", 3));
    try std.testing.expectEqualStrings("", utf8Prefix("\u{20ac}", 2));
    try std.testing.expectEqualStrings("", utf8Prefix("abc", 0));
}

/// `n` copies of `s` (the `**` operator is gone in Zig 0.17).
pub fn repeat(comptime s: []const u8, comptime n: usize) *const [s.len * n]u8 {
    const S = struct {
        const v: [s.len * n]u8 = blk: {
            var out: [s.len * n]u8 = undefined;
            for (0..n) |i| @memcpy(out[i * s.len ..][0..s.len], s);
            break :blk out;
        };
    };
    return &S.v;
}

/// Format into `buf`. Text that does not fit is cut rather than dropped:
/// the longest prefix that ends on a UTF-8 boundary and leaves room for
/// "…" (3 bytes), then "…". A buffer under 3 bytes keeps the cut prefix only.
pub fn fmtCut(buf: []u8, comptime f: []const u8, args: anytype) []const u8 {
    var w = std.Io.Writer.fixed(buf);
    w.print(f, args) catch {
        const ell = "\u{2026}";
        if (buf.len < ell.len) return utf8Prefix(buf[0..w.end], w.end -| 1);
        const keep = utf8Prefix(buf[0..w.end], buf.len - ell.len).len;
        @memcpy(buf[keep..][0..ell.len], ell);
        return buf[0 .. keep + ell.len];
    };
    return buf[0..w.end];
}

test "fmtCut keeps what fits and ends a cut text with an ellipsis" {
    var b: [10]u8 = undefined;
    try std.testing.expectEqualStrings("abc 12", fmtCut(&b, "{s} {d}", .{ "abc", 12 }));
    try std.testing.expectEqualStrings("0123456789", fmtCut(&b, "{s}", .{"0123456789"})); // exactly full
    try std.testing.expectEqualStrings("0123456\u{2026}", fmtCut(&b, "{s}", .{"0123456789a"}));
    // never inside a character: "é" (2 bytes) would straddle byte 7
    try std.testing.expectEqualStrings("abcdef\u{2026}", fmtCut(&b, "abcdef{s}", .{"\u{00e9}\u{00e9}\u{00e9}"}));
    try std.testing.expectEqualStrings("\u{20ac}\u{20ac}\u{2026}", fmtCut(&b, "{s}", .{"\u{20ac}\u{20ac}\u{20ac}\u{20ac}"}));
    var t: [2]u8 = undefined;
    try std.testing.expectEqualStrings("a", fmtCut(&t, "abc", .{}));
}

/// Buffered stdout writer for CLI output (no std.Io dependency).
pub const Out = struct {
    fd: c.fd_t = 1,
    buf: [65536]u8 = undefined,
    n: usize = 0,

    pub fn write(o: *Out, s: []const u8) void {
        if (s.len > o.buf.len - o.n) o.flush();
        if (s.len > o.buf.len) {
            writeAll(o.fd, s) catch {};
            return;
        }
        @memcpy(o.buf[o.n..][0..s.len], s);
        o.n += s.len;
    }
    pub fn print(o: *Out, comptime f: []const u8, args: anytype) void {
        // Format straight into the free part of the buffer (flushing once if
        // it does not fit). A 4 KB stack temporary here was filled with 0xaa
        // on every call in safe builds (`undefined`), once per cell in export.
        if (std.fmt.bufPrint(o.buf[o.n..], f, args)) |s| {
            o.n += s.len;
            return;
        } else |_| {}
        o.flush();
        if (std.fmt.bufPrint(&o.buf, f, args)) |s| {
            o.n = s.len;
            return;
        } else |_| {}
        // too long for the buffer: allocate
        const big = std.fmt.allocPrint(std.heap.c_allocator, f, args) catch return;
        defer std.heap.c_allocator.free(big);
        o.write(big);
    }
    /// `{d}` (prec null) or `{d:.N}` of an f64, exactly as std.fmt prints
    /// it, with an integer fast path: a whole number below 2^53 is its own
    /// shortest representation, so its digits are written directly instead
    /// of running Ryu. Everything else goes to std.fmt.
    pub fn float(o: *Out, v: f64, comptime prec: ?usize) void {
        const a = @abs(v);
        if (a < 9007199254740992.0 and a == @trunc(a)) {
            const p = prec orelse 0;
            if (o.buf.len - o.n < 24 + p) o.flush();
            if (std.math.signbit(v)) {
                o.buf[o.n] = '-';
                o.n += 1;
            }
            var m: u64 = @intFromFloat(a);
            var d: [20]u8 = undefined;
            var k: usize = d.len;
            while (true) {
                k -= 1;
                d[k] = @intCast('0' + m % 10);
                m /= 10;
                if (m == 0) break;
            }
            @memcpy(o.buf[o.n..][0 .. d.len - k], d[k..]);
            o.n += d.len - k;
            if (p > 0) {
                o.buf[o.n] = '.';
                @memset(o.buf[o.n + 1 ..][0..p], '0');
                o.n += 1 + p;
            }
            return;
        }
        if (prec) |p| o.print(std.fmt.comptimePrint("{{d:.{d}}}", .{p}), .{v}) else o.print("{d}", .{v});
    }
    pub fn flush(o: *Out) void {
        writeAll(o.fd, o.buf[0..o.n]) catch {};
        o.n = 0;
    }
};

pub fn eprint(comptime f: []const u8, args: anytype) void {
    var tmp: [2048]u8 = undefined;
    const s = std.fmt.bufPrint(&tmp, f, args) catch f;
    writeAll(2, s) catch {};
}

/// Parse a duration like 30s, 15m, 12h, 7d, 2w, 3mo, 1y -> seconds.
pub fn parseDuration(s: []const u8) ?i64 {
    if (s.len == 0) return null;
    var i: usize = 0;
    while (i < s.len and std.ascii.isDigit(s[i])) i += 1;
    if (i == 0) return null;
    const n = std.fmt.parseInt(i64, s[0..i], 10) catch return null;
    const unit = s[i..];
    const mult: i64 = if (unit.len == 0 or std.mem.eql(u8, unit, "s"))
        1
    else if (std.mem.eql(u8, unit, "m") or std.mem.eql(u8, unit, "min"))
        60
    else if (std.mem.eql(u8, unit, "h"))
        3600
    else if (std.mem.eql(u8, unit, "d"))
        86400
    else if (std.mem.eql(u8, unit, "w"))
        7 * 86400
    else if (std.mem.eql(u8, unit, "mo"))
        30 * 86400
    else if (std.mem.eql(u8, unit, "y"))
        365 * 86400
    else
        return null;
    return std.math.mul(i64, n, mult) catch null;
}

test "parseDuration" {
    try std.testing.expectEqual(@as(?i64, 7 * 86400), parseDuration("7d"));
    try std.testing.expectEqual(@as(?i64, 90), parseDuration("90"));
    try std.testing.expectEqual(@as(?i64, 1800), parseDuration("30m"));
    try std.testing.expectEqual(@as(?i64, null), parseDuration("x"));
    try std.testing.expectEqual(@as(?i64, null), parseDuration("999999999999999999y")); // overflowed
}

pub const Tm = extern struct {
    sec: c_int,
    min: c_int,
    hour: c_int,
    mday: c_int,
    mon: c_int,
    year: c_int,
    wday: c_int,
    yday: c_int,
    isdst: c_int,
    gmtoff: c_long,
    zone: ?[*:0]const u8,
};
extern "c" fn localtime_r(t: *const c.time_t, out: *Tm) ?*Tm;
extern "c" fn mktime(tm: *Tm) c.time_t;

pub fn localTm(t: i64) Tm {
    var tm: Tm = std.mem.zeroes(Tm);
    // years 0..9999 only: callers print tm.year + 1900 as unsigned, and times
    // can come from another host or from disk
    const tt: c.time_t = @intCast(std.math.clamp(t, -62_167_219_200 + 86400, 253_402_300_799 - 86400));
    _ = localtime_r(&tt, &tm);
    return tm;
}

test "localTm stays within printable years" {
    for ([_]i64{ std.math.minInt(i64), -1e15, 0, std.math.maxInt(i64) }) |t| {
        const tm = localTm(t);
        try std.testing.expect(tm.year + 1900 >= 0 and tm.year + 1900 <= 9999);
    }
    var b: [32]u8 = undefined;
    _ = fmtLocal(&b, std.math.minInt(i64));
}

/// "2026-12-06 14:05" in local time.
pub fn fmtLocal(buf: []u8, t: i64) []const u8 {
    const tm = localTm(t);
    return std.fmt.bufPrint(buf, "{d:0>4}-{d:0>2}-{d:0>2} {d:0>2}:{d:0>2}", .{ @as(u32, @intCast(tm.year + 1900)), @as(u32, @intCast(tm.mon + 1)), @as(u32, @intCast(tm.mday)), @as(u32, @intCast(tm.hour)), @as(u32, @intCast(tm.min)) }) catch "?";
}

/// Parse an absolute time: epoch seconds, "YYYY-MM-DD", "YYYY-MM-DDTHH:MM[:SS]" (local).
pub fn parseTime(s: []const u8, now_s: i64) ?i64 {
    if (parseDuration(s)) |d| {
        // a bare number is epoch seconds when it's large
        if (std.mem.indexOfAny(u8, s, "smhdwy") == null and d > 1_000_000_000) return d;
        return now_s - d;
    }
    if (s.len < 10 or s[4] != '-' or s[7] != '-') return null;
    var tm: Tm = std.mem.zeroes(Tm);
    tm.year = (std.fmt.parseInt(c_int, s[0..4], 10) catch return null) - 1900;
    tm.mon = (std.fmt.parseInt(c_int, s[5..7], 10) catch return null) - 1;
    tm.mday = std.fmt.parseInt(c_int, s[8..10], 10) catch return null;
    tm.isdst = -1;
    if (s.len >= 16 and (s[10] == 'T' or s[10] == ' ')) {
        tm.hour = std.fmt.parseInt(c_int, s[11..13], 10) catch return null;
        tm.min = std.fmt.parseInt(c_int, s[14..16], 10) catch return null;
        if (s.len >= 19) tm.sec = std.fmt.parseInt(c_int, s[17..19], 10) catch 0;
    }
    return @intCast(mktime(&tm));
}

pub fn humanBytes(buf: []u8, n: f64) []const u8 {
    const units = [_][]const u8{ "B", "KiB", "MiB", "GiB", "TiB" };
    var v = n;
    var i: usize = 0;
    while (@abs(v) >= 1024 and i + 1 < units.len) : (i += 1) v /= 1024;
    if (i == 0) return std.fmt.bufPrint(buf, "{d:.0} B", .{v}) catch "?";
    return std.fmt.bufPrint(buf, "{d:.1} {s}", .{ v, units[i] }) catch "?";
}

/// CRC-32 (ISO-HDLC, as zlib and std.hash.Crc32), slicing-by-8: eight
/// 256-entry tables, eight bytes per step. std's Crc32 is one table, byte at
/// a time; every port without a stdlib CRC uses this same algorithm.
const crc_tables: [8][256]u32 = blk: {
    @setEvalBranchQuota(20000);
    var t: [8][256]u32 = undefined;
    for (0..256) |i| {
        var x: u32 = i;
        for (0..8) |_| x = if (x & 1 != 0) (x >> 1) ^ 0xedb88320 else x >> 1;
        t[0][i] = x;
    }
    for (0..256) |i| {
        for (1..8) |k| t[k][i] = (t[k - 1][i] >> 8) ^ t[0][t[k - 1][i] & 0xff];
    }
    break :blk t;
};

pub fn crc32(data: []const u8) u32 {
    const t = &crc_tables;
    var crc: u32 = 0xffffffff;
    var p = data;
    while (p.len >= 8) {
        const one = std.mem.readInt(u32, p[0..4], .little) ^ crc;
        const two = std.mem.readInt(u32, p[4..8], .little);
        crc = t[7][one & 0xff] ^ t[6][(one >> 8) & 0xff] ^ t[5][(one >> 16) & 0xff] ^ t[4][one >> 24] ^
            t[3][two & 0xff] ^ t[2][(two >> 8) & 0xff] ^ t[1][(two >> 16) & 0xff] ^ t[0][two >> 24];
        p = p[8..];
    }
    for (p) |b| crc = (crc >> 8) ^ t[0][(crc ^ b) & 0xff];
    return ~crc;
}

test "crc32 slicing-by-8 matches std Crc32" {
    try std.testing.expectEqual(@as(u32, 0xcbf43926), crc32("123456789"));
    try std.testing.expectEqual(@as(u32, 0), crc32(""));
    var prng = std.Random.DefaultPrng.init(42);
    var buf: [4096]u8 = undefined;
    prng.random().bytes(&buf);
    for (0..300) |i| {
        const off = i % 13;
        const len = prng.random().uintLessThan(usize, buf.len - off);
        try std.testing.expectEqual(std.hash.Crc32.hash(buf[off..][0..len]), crc32(buf[off..][0..len]));
    }
}

test "Out.float prints as std.fmt does" {
    const vals = [_]f64{ 0, -0.0, 1, -1, 0.5, -0.5, 1.5, 2.5, 123456789, -42, 1e15, 1e16, 9007199254740991, 9007199254740992, 9007199254740994, 18014398509481984, -9007199254740991, -9007199254740992, 1e300, 5e-324, std.math.inf(f64), -std.math.inf(f64), std.math.nan(f64), 0.1, 99.95, 1e-7, 4503599627370495.5 };
    var prng = std.Random.DefaultPrng.init(7);
    const r = prng.random();
    var o = Out{};
    var want: [512]u8 = undefined;
    for (0..20000 + vals.len) |i| {
        const v: f64 = if (i < vals.len) vals[i] else switch (i % 4) {
            0 => @floatFromInt(r.int(i64) >> r.uintLessThan(u6, 63)),
            1 => @as(f64, @bitCast(r.int(u64))),
            2 => @as(f64, @floatFromInt(r.intRangeAtMost(i64, -1000000, 1000000))) / 10,
            else => (r.float(f64) - 0.5) * 1e6,
        };
        inline for (.{ @as(?usize, null), @as(?usize, 0), @as(?usize, 1), @as(?usize, 2), @as(?usize, 3), @as(?usize, 4) }) |p| {
            o.n = 0;
            o.float(v, p);
            const w = if (p) |q| try std.fmt.bufPrint(&want, std.fmt.comptimePrint("{{d:.{d}}}", .{q}), .{v}) else try std.fmt.bufPrint(&want, "{d}", .{v});
            try std.testing.expectEqualStrings(w, o.buf[0..o.n]);
        }
    }
}
