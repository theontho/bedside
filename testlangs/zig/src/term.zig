//! Terminal output: a cell grid with front/back buffers; each frame writes
//! only changed cells (cursor moves + SGR + UTF-8) in one write(). Buffers are
//! sized on resize only, so steady-state rendering does not allocate.
const std = @import("std");
const sys = @import("sys.zig");
const c = sys.c;
const Allocator = std.mem.Allocator;

pub const Color = enum(u3) { default = 0, red, green, yellow, blue, magenta, cyan, white };

/// A colour: the terminal default, one of the 8 ANSI colours, a 256-colour
/// palette index or 24-bit RGB. Packed so a whole Style stays one integer
/// and cell comparison in the diff stays a single compare.
pub const Ink = packed struct(u26) {
    v: u24 = 0,
    kind: Kind = .default,

    pub const Kind = enum(u2) { default, ansi, x256, rgb };
    pub const none = Ink{};
    pub fn ansi(col: Color) Ink {
        return if (col == .default) .{} else .{ .kind = .ansi, .v = @intFromEnum(col) };
    }
    pub fn idx(i: u8) Ink {
        return .{ .kind = .x256, .v = i };
    }
    pub fn rgb(r: u8, g: u8, b: u8) Ink {
        return .{ .kind = .rgb, .v = (@as(u24, r) << 16) | (@as(u24, g) << 8) | b };
    }
    pub fn r8(k: Ink) u8 {
        return @truncate(k.v >> 16);
    }
    pub fn g8(k: Ink) u8 {
        return @truncate(k.v >> 8);
    }
    pub fn b8(k: Ink) u8 {
        return @truncate(k.v);
    }
};

pub const Style = packed struct(u64) {
    fg: Ink = .{},
    bg: Ink = .{},
    bold: bool = false,
    dim: bool = false,
    _pad: u10 = 0,

    pub const plain = Style{};
    pub const dim_ = Style{ .dim = true };
    pub const bold_ = Style{ .bold = true };
    pub fn fgc(col: Color) Style {
        return .{ .fg = Ink.ansi(col) };
    }
    pub fn ink(k: Ink) Style {
        return .{ .fg = k };
    }
    pub fn bits(st: Style) u64 {
        return @bitCast(st);
    }
};

/// How RGB inks are written: as 24-bit SGR when the terminal says it can
/// (COLORTERM=truecolor or 24bit), else mapped to the 256-colour cube.
pub const ColorMode = enum { truecolor, x256 };
pub var color_mode: ColorMode = .x256;

pub fn detectColorMode() ColorMode {
    const ct = sys.getenv("COLORTERM") orelse return .x256;
    if (std.mem.eql(u8, ct, "truecolor") or std.mem.eql(u8, ct, "24bit")) return .truecolor;
    return .x256;
}

/// Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp).
pub fn to256(r: u8, g: u8, b: u8) u8 {
    const q = struct {
        fn f(x: u8) u8 {
            if (x < 48) return 0;
            if (x < 115) return 1;
            return @intCast((@as(u16, x) - 35) / 40);
        }
        fn lvl(i: u8) i32 {
            return if (i == 0) 0 else 55 + @as(i32, i) * 40;
        }
    };
    const qr = q.f(r);
    const qg = q.f(g);
    const qb = q.f(b);
    const cube: u8 = 16 + 36 * qr + 6 * qg + qb;
    // grey candidate
    const avg: i32 = @divFloor(@as(i32, r) + g + b, 3);
    const gi: i32 = if (avg > 238) 23 else @max(0, @divFloor(avg - 3, 10));
    const gv: i32 = 8 + gi * 10;
    const d = struct {
        fn f(ar: i32, ag: i32, ab: i32, br: i32, bg: i32, bb: i32) i32 {
            return (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb);
        }
    }.f;
    const dc = d(r, g, b, q.lvl(qr), q.lvl(qg), q.lvl(qb));
    const dg = d(r, g, b, gv, gv, gv);
    return if (dg < dc) @intCast(232 + gi) else cube;
}

pub const Cell = struct {
    ch: u21 = ' ',
    st: Style = .{},
    fn eql(a: Cell, b: Cell) bool {
        return a.ch == b.ch and a.st.bits() == b.st.bits();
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
    /// Writes that fell outside the screen (clipped); layout tests expect 0.
    clipped: usize = 0,

    pub fn resize(s: *Screen, w: usize, h: usize) !void {
        if (w == s.w and h == s.h) return;
        s.gpa.free(s.back);
        s.gpa.free(s.front);
        s.gpa.free(s.out);
        s.back = try s.gpa.alloc(Cell, w * h);
        s.front = try s.gpa.alloc(Cell, w * h);
        // worst case per cell: cursor move (12) + SGR (max_sgr) + 4 bytes UTF-8
        s.out = try s.gpa.alloc(u8, w * h * (12 + max_sgr + 4) + 64);
        s.w = w;
        s.h = h;
        s.full = true;
    }

    /// A grid that is drawn into but never flushed (the host view's page
    /// taller than the window): no front buffer, no output buffer.
    pub fn resizeGrid(s: *Screen, w: usize, h: usize) !void {
        if (w == s.w and h == s.h) return;
        s.gpa.free(s.back);
        s.back = try s.gpa.alloc(Cell, w * h);
        s.w = w;
        s.h = h;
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
        if (x >= s.w or y >= s.h) {
            s.clipped += 1;
            return;
        }
        s.back[y * s.w + x] = .{ .ch = ch, .st = st };
    }

    /// Write text at (x, y), clipped at `maxw` cells; returns cells used.
    pub fn text(s: *Screen, x: usize, y: usize, str: []const u8, st: Style, maxw: usize) usize {
        var n: usize = 0;
        var i: usize = 0;
        // text from other hosts may be invalid UTF-8: each bad byte is U+FFFD
        while (i < str.len) {
            if (n >= maxw) break;
            var cp: u21 = 0xFFFD;
            var l: usize = 1;
            if (std.unicode.utf8ByteSequenceLength(str[i])) |sl| {
                if (i + sl <= str.len) if (std.unicode.utf8Decode(str[i..][0..sl])) |d| {
                    cp = d;
                    l = sl;
                } else |_| {};
            } else |_| {}
            s.put(x + n, y, cp, st);
            n += 1;
            i += l;
        }
        return n;
    }

    pub fn repeat(s: *Screen, x: usize, y: usize, ch: u21, n: usize, st: Style) void {
        for (0..n) |i| s.put(x + i, y, ch, st);
    }

    fn add(t: []u8, k: *usize, v: []const u8) void {
        @memcpy(t[k.*..][0..v.len], v);
        k.* += v.len;
    }

    fn inkSgr(t: []u8, k: *usize, ink: Ink, bg: bool) void {
        switch (ink.kind) {
            .default => {},
            .ansi => {
                const fgs = [_][]const u8{ "", ";31", ";32", ";33", ";34", ";35", ";36", ";37" };
                const bgs = [_][]const u8{ "", ";41", ";42", ";43", ";44", ";45", ";46", ";47" };
                add(t, k, (if (bg) bgs else fgs)[ink.v & 7]);
            },
            .x256 => {
                const m = std.fmt.bufPrint(t[k.*..], ";{d};5;{d}", .{ @as(u8, if (bg) 48 else 38), ink.v & 0xff }) catch return;
                k.* += m.len;
            },
            .rgb => {
                const m = if (color_mode == .truecolor)
                    std.fmt.bufPrint(t[k.*..], ";{d};2;{d};{d};{d}", .{ @as(u8, if (bg) 48 else 38), ink.r8(), ink.g8(), ink.b8() }) catch return
                else
                    std.fmt.bufPrint(t[k.*..], ";{d};5;{d}", .{ @as(u8, if (bg) 48 else 38), to256(ink.r8(), ink.g8(), ink.b8()) }) catch return;
                k.* += m.len;
            },
        }
    }

    /// Longest SGR sequence: "\x1b[0;1;2;38;2;255;255;255;48;2;255;255;255m".
    pub const max_sgr = 48;

    pub fn sgr(buf: []u8, pos: *usize, st: Style) void {
        var tmp: [64]u8 = undefined;
        var n: usize = 0;
        add(&tmp, &n, "\x1b[0");
        if (st.bold) add(&tmp, &n, ";1");
        if (st.dim) add(&tmp, &n, ";2");
        inkSgr(&tmp, &n, st.fg, false);
        inkSgr(&tmp, &n, st.bg, true);
        add(&tmp, &n, "m");
        @memcpy(buf[pos.*..][0..n], tmp[0..n]);
        pos.* += n;
    }

    /// Emit changed cells and swap. Returns bytes written.
    pub fn flush(s: *Screen, fd: sys.Fd) usize {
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
                if (cur_st == null or cur_st.?.bits() != b.st.bits()) {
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

/// Mouse reporting: button presses and releases (1000), motion while a
/// button is held (1002, touch drags), SGR coordinates (1006: no 223-column
/// limit, releases say which button). Wheel and swipe arrive as buttons 64/65.
pub const mouse_on = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
pub const mouse_off = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
const screen_on = "\x1b[?1049h\x1b[?25l";
const screen_off = "\x1b[0m\x1b[?25h\x1b[?1049l";

pub const Term = struct {
    fd_in: ?sys.Fd = null,
    fd_out: ?sys.Fd = null,
    /// the terminal's mode before enter (restored by leave)
    saved: if (sys.is_windows) void else ?c.termios = if (sys.is_windows) {} else null,
    /// mouse reporting wanted (the TUI: on unless --no-mouse or
    /// `mouse = false`)
    mouse: bool = false,
    /// mouse reporting is on now (leave turns it off)
    mouse_active: bool = false,
    /// in the alternate screen with the raw mode set
    active: bool = false,

    fn inFd(t: *const Term) sys.Fd {
        return t.fd_in orelse sys.stdinFd();
    }

    pub fn outFd(t: *const Term) sys.Fd {
        return t.fd_out orelse sys.stdoutFd();
    }

    pub fn enter(t: *Term) void {
        if (comptime sys.is_windows) {
            sys.win.consoleEnter();
            t.enterTty(sys.isTty(t.outFd()));
        } else {
            if (c.isatty(t.inFd()) != 0) {
                var tio: c.termios = undefined;
                if (c.tcgetattr(t.inFd(), &tio) == 0) t.saved = tio;
            }
            t.enterTty(c.isatty(t.outFd()) != 0);
        }
    }

    /// Raw mode, alternate screen, hidden cursor and (on a terminal, when
    /// wanted) mouse reporting. Also used on SIGCONT: the saved mode stays
    /// the one from before the first enter.
    pub fn enterTty(t: *Term, out_tty: bool) void {
        if (comptime !sys.is_windows) {
            if (t.saved) |s0| {
                var tio = s0;
                tio.lflag.ICANON = false;
                tio.lflag.ECHO = false;
                tio.cc[@intFromEnum(c.V.MIN)] = 1;
                tio.cc[@intFromEnum(c.V.TIME)] = 0;
                _ = c.tcsetattr(t.inFd(), .FLUSH, &tio);
            }
        }
        var b: [64]u8 = undefined;
        var n: usize = 0;
        @memcpy(b[0..screen_on.len], screen_on);
        n = screen_on.len;
        t.mouse_active = t.mouse and out_tty;
        if (t.mouse_active) {
            @memcpy(b[n..][0..mouse_on.len], mouse_on);
            n += mouse_on.len;
        }
        t.active = true;
        sys.writeAll(t.outFd(), b[0..n]) catch {};
    }

    /// Undo enter: mouse reporting off first (so a terminal never stays in
    /// mouse mode), then the main screen, the cursor and the saved mode.
    /// Async-signal-safe (write and tcsetattr only): also used from the
    /// signal and panic paths.
    pub fn leave(t: *Term) void {
        if (!t.active) return;
        var b: [64]u8 = undefined;
        var n: usize = 0;
        if (t.mouse_active) {
            @memcpy(b[0..mouse_off.len], mouse_off);
            n = mouse_off.len;
        }
        @memcpy(b[n..][0..screen_off.len], screen_off);
        n += screen_off.len;
        sys.writeAll(t.outFd(), b[0..n]) catch {};
        t.mouse_active = false;
        t.active = false;
        if (comptime sys.is_windows) {
            sys.win.consoleLeave();
        } else {
            if (t.saved) |tio| _ = c.tcsetattr(t.inFd(), .FLUSH, &tio);
        }
    }

    pub fn size(t: *Term) [2]usize {
        if (comptime sys.is_windows) {
            return sys.win.consoleSize() orelse .{ 80, 24 };
        } else {
            var ws: c.winsize = undefined;
            if (c.ioctl(t.outFd(), c.T.IOCGWINSZ, @intFromPtr(&ws)) == 0 and ws.col > 0 and ws.row > 0) {
                return .{ ws.col, ws.row };
            }
            return .{ 80, 24 };
        }
    }
};

test "terminal modes: mouse on only on a terminal, always off on leave" {
    const t = std.testing;
    var rd: sys.Fd = undefined;
    var wr: sys.Fd = undefined;
    if (comptime sys.is_windows) {
        try t.expect(sys.win.CreatePipe(&rd, &wr, null, 0) != 0);
    } else {
        var fds: [2]c.fd_t = undefined;
        try t.expectEqual(@as(c_int, 0), c.pipe(&fds));
        rd = fds[0];
        wr = fds[1];
    }
    defer sys.close(rd);
    defer sys.close(wr);
    var buf: [256]u8 = undefined;
    // on a terminal: alternate screen, cursor hidden, mouse reporting on;
    // leave turns mouse reporting off before leaving the alternate screen
    var tm = Term{ .fd_in = sys.invalid_fd, .fd_out = wr, .mouse = true };
    tm.enterTty(true);
    var n = try sys.read(rd, &buf);
    try t.expectEqualStrings(screen_on ++ mouse_on, buf[0..n]);
    tm.leave();
    n = try sys.read(rd, &buf);
    try t.expectEqualStrings(mouse_off ++ screen_off, buf[0..n]);
    try t.expect(std.mem.indexOf(u8, buf[0..n], "\x1b[?1000l") != null);
    try t.expect(std.mem.indexOf(u8, buf[0..n], "\x1b[?1002l") != null);
    try t.expect(std.mem.indexOf(u8, buf[0..n], "\x1b[?1006l") != null);
    // a second leave (signal path, then the normal exit) writes nothing
    tm.leave();
    tm.enterTty(true); // SIGCONT: the same sequences again
    n = try sys.read(rd, &buf);
    try t.expectEqualStrings(screen_on ++ mouse_on, buf[0..n]);
    tm.leave();
    n = try sys.read(rd, &buf);
    try t.expectEqualStrings(mouse_off ++ screen_off, buf[0..n]);
    // not a terminal, or --no-mouse: never enabled, so not disabled either
    tm.enterTty(false);
    tm.leave();
    n = try sys.read(rd, &buf);
    try t.expectEqualStrings(screen_on ++ screen_off, buf[0..n]);
    tm.mouse = false;
    tm.enterTty(true);
    tm.leave();
    n = try sys.read(rd, &buf);
    try t.expectEqualStrings(screen_on ++ screen_off, buf[0..n]);
}

test "screen diff only writes changes" {
    var s = Screen{ .gpa = std.testing.allocator };
    defer s.deinit();
    try s.resize(10, 2);
    s.clear();
    _ = s.text(0, 0, "hello", Style.bold_, 10);
    // write to null device
    const fd = try sys.openFlags(if (sys.is_windows) "NUL" else "/dev/null", .{ .ACCMODE = .WRONLY }, 0);
    defer sys.close(fd);
    const first = s.flush(fd);
    try std.testing.expect(first > 20);
    s.clear();
    _ = s.text(0, 0, "hello", Style.bold_, 10);
    try std.testing.expectEqual(@as(usize, 0), s.flush(fd));
    s.put(9, 1, 0x2588, Style.fgc(.red));
    const third = s.flush(fd);
    try std.testing.expect(third > 0 and third < 30);
}

test "256-colour mapping and colour SGR" {
    try std.testing.expectEqual(@as(u8, 16), to256(0, 0, 0));
    try std.testing.expectEqual(@as(u8, 231), to256(255, 255, 255));
    try std.testing.expectEqual(@as(u8, 196), to256(255, 0, 0));
    try std.testing.expectEqual(@as(u8, 46), to256(0, 255, 0));
    try std.testing.expectEqual(@as(u8, 244), to256(128, 128, 128));
    var buf: [64]u8 = undefined;
    var n: usize = 0;
    const saved = color_mode;
    defer color_mode = saved;
    color_mode = .truecolor;
    Screen.sgr(&buf, &n, .{ .fg = Ink.rgb(1, 2, 3), .bg = Ink.idx(236), .bold = true });
    try std.testing.expectEqualStrings("\x1b[0;1;38;2;1;2;3;48;5;236m", buf[0..n]);
    n = 0;
    color_mode = .x256;
    Screen.sgr(&buf, &n, .{ .fg = Ink.rgb(255, 0, 0) });
    try std.testing.expectEqualStrings("\x1b[0;38;5;196m", buf[0..n]);
    n = 0;
    Screen.sgr(&buf, &n, Style.fgc(.red));
    try std.testing.expectEqualStrings("\x1b[0;31m", buf[0..n]);
    // the longest sequence fits the per-cell budget
    n = 0;
    color_mode = .truecolor;
    Screen.sgr(&buf, &n, .{ .fg = Ink.rgb(255, 255, 255), .bg = Ink.rgb(255, 255, 255), .bold = true, .dim = true });
    try std.testing.expect(n <= Screen.max_sgr);
}

test "text from other hosts: invalid UTF-8 shows U+FFFD, never panics" {
    var s = Screen{ .gpa = std.testing.allocator };
    defer s.deinit();
    try s.resize(8, 1);
    s.clear();
    // a sequence cut short at the end, a stray continuation byte, a valid é
    try std.testing.expectEqual(@as(usize, 3), s.text(0, 0, "a\xe2\x82", .{}, 8));
    try std.testing.expectEqual(@as(usize, 2), s.text(3, 0, "\x80\xc3\xa9", .{}, 8));
    try std.testing.expectEqual(@as(u21, 'a'), s.back[0].ch);
    for (1..4) |i| try std.testing.expectEqual(@as(u21, 0xFFFD), s.back[i].ch);
    try std.testing.expectEqual(@as(u21, 0xE9), s.back[4].ch);
}
