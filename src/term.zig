//! Terminal output: a cell grid with front/back buffers; each frame writes
//! only changed cells (cursor moves + SGR + UTF-8) in one write(). Buffers are
//! sized on resize only, so steady-state rendering does not allocate.
const std = @import("std");
const sys = @import("sys.zig");
const c = sys.c;
const Allocator = std.mem.Allocator;

pub const Color = enum(u3) { default = 0, red, green, yellow, blue, magenta, cyan, white };

pub const Style = packed struct(u8) {
    fg: Color = .default,
    bold: bool = false,
    dim: bool = false,
    _pad: u3 = 0,

    pub const plain = Style{};
    pub const dim_ = Style{ .dim = true };
    pub const bold_ = Style{ .bold = true };
    pub fn fgc(col: Color) Style {
        return .{ .fg = col };
    }
};

pub const Cell = struct {
    ch: u21 = ' ',
    st: Style = .{},
    fn eql(a: Cell, b: Cell) bool {
        return a.ch == b.ch and @as(u8, @bitCast(a.st)) == @as(u8, @bitCast(b.st));
    }
};

pub const Screen = struct {
    gpa: Allocator,
    w: usize = 0,
    h: usize = 0,
    back: []Cell = &.{},
    front: []Cell = &.{},
    out: []u8 = &.{},
    full: bool = true,

    pub fn resize(s: *Screen, w: usize, h: usize) !void {
        if (w == s.w and h == s.h) return;
        s.gpa.free(s.back);
        s.gpa.free(s.front);
        s.gpa.free(s.out);
        s.back = try s.gpa.alloc(Cell, w * h);
        s.front = try s.gpa.alloc(Cell, w * h);
        // worst case per cell: cursor move (12) + SGR (16) + 4 bytes UTF-8
        s.out = try s.gpa.alloc(u8, w * h * 32 + 64);
        s.w = w;
        s.h = h;
        s.full = true;
    }

    pub fn deinit(s: *Screen) void {
        s.gpa.free(s.back);
        s.gpa.free(s.front);
        s.gpa.free(s.out);
    }

    pub fn clear(s: *Screen) void {
        @memset(s.back, .{});
    }

    pub fn put(s: *Screen, x: usize, y: usize, ch: u21, st: Style) void {
        if (x >= s.w or y >= s.h) return;
        s.back[y * s.w + x] = .{ .ch = ch, .st = st };
    }

    /// Write text at (x, y), clipped at `maxw` cells; returns cells used.
    pub fn text(s: *Screen, x: usize, y: usize, str: []const u8, st: Style, maxw: usize) usize {
        var n: usize = 0;
        var it = std.unicode.Utf8View.initUnchecked(str).iterator();
        while (it.nextCodepoint()) |cp| {
            if (n >= maxw) break;
            s.put(x + n, y, cp, st);
            n += 1;
        }
        return n;
    }

    pub fn repeat(s: *Screen, x: usize, y: usize, ch: u21, n: usize, st: Style) void {
        for (0..n) |i| s.put(x + i, y, ch, st);
    }

    fn sgr(buf: []u8, pos: *usize, st: Style) void {
        var tmp: [32]u8 = undefined;
        var n: usize = 0;
        const add = struct {
            fn f(t: []u8, k: *usize, v: []const u8) void {
                @memcpy(t[k.*..][0..v.len], v);
                k.* += v.len;
            }
        }.f;
        add(&tmp, &n, "\x1b[0");
        if (st.bold) add(&tmp, &n, ";1");
        if (st.dim) add(&tmp, &n, ";2");
        if (st.fg != .default) {
            const codes = [_][]const u8{ "", ";31", ";32", ";33", ";34", ";35", ";36", ";37" };
            add(&tmp, &n, codes[@intFromEnum(st.fg)]);
        }
        add(&tmp, &n, "m");
        @memcpy(buf[pos.*..][0..n], tmp[0..n]);
        pos.* += n;
    }

    /// Emit changed cells and swap. Returns bytes written.
    pub fn flush(s: *Screen, fd: c.fd_t) usize {
        var p: usize = 0;
        const o = s.out;
        if (s.full) {
            const cl = "\x1b[0m\x1b[2J";
            @memcpy(o[0..cl.len], cl);
            p = cl.len;
        }
        var cur_st: ?Style = null;
        var cx: usize = std.math.maxInt(usize);
        var cy: usize = std.math.maxInt(usize);
        for (0..s.h) |y| {
            for (0..s.w) |x| {
                const i = y * s.w + x;
                const b = s.back[i];
                if (!s.full and b.eql(s.front[i])) continue;
                if (cy != y or cx != x) {
                    const m = std.fmt.bufPrint(o[p..], "\x1b[{d};{d}H", .{ y + 1, x + 1 }) catch unreachable;
                    p += m.len;
                }
                if (cur_st == null or @as(u8, @bitCast(cur_st.?)) != @as(u8, @bitCast(b.st))) {
                    sgr(o, &p, b.st);
                    cur_st = b.st;
                }
                p += std.unicode.utf8Encode(b.ch, o[p..][0..4]) catch blk: {
                    o[p] = '?';
                    break :blk 1;
                };
                cx = x + 1;
                cy = y;
            }
        }
        if (p > 0) {
            const tail = "\x1b[0m";
            @memcpy(o[p..][0..tail.len], tail);
            p += tail.len;
            sys.writeAll(fd, o[0..p]) catch {};
        }
        @memcpy(s.front, s.back);
        s.full = false;
        return p;
    }
};

// ---------------------------------------------------------------- terminal mode

pub const Term = struct {
    fd_in: c.fd_t = 0,
    fd_out: c.fd_t = 1,
    saved: ?c.termios = null,

    pub fn enter(t: *Term) void {
        if (c.isatty(t.fd_in) != 0) {
            var tio: c.termios = undefined;
            if (c.tcgetattr(t.fd_in, &tio) == 0) {
                t.saved = tio;
                tio.lflag.ICANON = false;
                tio.lflag.ECHO = false;
                tio.cc[@intFromEnum(c.V.MIN)] = 1;
                tio.cc[@intFromEnum(c.V.TIME)] = 0;
                _ = c.tcsetattr(t.fd_in, .FLUSH, &tio);
            }
        }
        sys.writeAll(t.fd_out, "\x1b[?1049h\x1b[?25l") catch {};
    }

    pub fn leave(t: *Term) void {
        sys.writeAll(t.fd_out, "\x1b[0m\x1b[?25h\x1b[?1049l") catch {};
        if (t.saved) |tio| _ = c.tcsetattr(t.fd_in, .FLUSH, &tio);
    }

    pub fn size(t: *Term) [2]usize {
        var ws: c.winsize = undefined;
        if (c.ioctl(t.fd_out, c.T.IOCGWINSZ, @intFromPtr(&ws)) == 0 and ws.col > 0 and ws.row > 0) {
            return .{ ws.col, ws.row };
        }
        return .{ 80, 24 };
    }
};

test "screen diff only writes changes" {
    var s = Screen{ .gpa = std.testing.allocator };
    defer s.deinit();
    try s.resize(10, 2);
    s.clear();
    _ = s.text(0, 0, "hello", Style.bold_, 10);
    // write to /dev/null
    const fd = c.open("/dev/null", .{ .ACCMODE = .WRONLY });
    defer _ = c.close(fd);
    const first = s.flush(fd);
    try std.testing.expect(first > 20);
    s.clear();
    _ = s.text(0, 0, "hello", Style.bold_, 10);
    try std.testing.expectEqual(@as(usize, 0), s.flush(fd));
    s.put(9, 1, 0x2588, Style.fgc(.red));
    const third = s.flush(fd);
    try std.testing.expect(third > 0 and third < 30);
}
