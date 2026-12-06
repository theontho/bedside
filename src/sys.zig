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

pub fn fsync(fd: c.fd_t) void {
    _ = c.fsync(fd);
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
    _ = c.fsync(fd);
    _ = c.close(fd);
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
        if (c.fsync(fd) != 0) return errnoErr();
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

/// Buffered stdout writer for CLI output (no std.Io dependency).
pub const Out = struct {
    fd: c.fd_t = 1,
    buf: [8192]u8 = undefined,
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
        var tmp: [4096]u8 = undefined;
        const s = std.fmt.bufPrint(&tmp, f, args) catch {
            // too long for the temp buffer: allocate
            const big = std.fmt.allocPrint(std.heap.c_allocator, f, args) catch return;
            defer std.heap.c_allocator.free(big);
            o.write(big);
            return;
        };
        o.write(s);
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
    return n * mult;
}

test "parseDuration" {
    try std.testing.expectEqual(@as(?i64, 7 * 86400), parseDuration("7d"));
    try std.testing.expectEqual(@as(?i64, 90), parseDuration("90"));
    try std.testing.expectEqual(@as(?i64, 1800), parseDuration("30m"));
    try std.testing.expectEqual(@as(?i64, null), parseDuration("x"));
}
