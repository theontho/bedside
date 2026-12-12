//! Per-process statistics for the process panel (live only, never stored).
//!
//! The daemon scans processes only while a client asks for them (a `p`
//! request in the last 10 s); otherwise this costs nothing. A scan reads, per
//! process, CPU time, memory, disk bytes and (macOS) energy; rates are deltas
//! against the previous scan, over the time between the two scans. Hosts
//! with many processes scan less often (see `nextPeriod`). Names, users and command lines are looked up
//! only for the rows sent. See docs/PROTOCOL.md (`p` / `P`) for the text format.
//!
//! What each OS gives without root:
//! - Linux: /proc/<pid>/stat for every process (CPU, RSS); /proc/<pid>/io
//!   (disk) only for processes of the daemon's user; per-process network
//!   needs eBPF or netlink sock_diag with root, so it is not offered; energy
//!   is an estimate: CPU package power split by CPU time share ("est").
//! - macOS: proc_pid_rusage for processes of the daemon's user only (others
//!   are counted as unreadable): CPU time, phys_footprint, disk bytes and
//!   ri_energy_nj (measured energy). Network per process comes from
//!   /usr/bin/nettop, run once per refresh while a client sorts by network
//!   (NetworkStatistics.framework needs the com.apple.private.network.statistics
//!   entitlement that only nettop has).
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const c = sys.c;
const Allocator = std.mem.Allocator;

pub const Key = enum(u8) {
    cpu = 0,
    mem = 1,
    disk = 2,
    net = 3,
    energy = 4,
    _,
};
pub const key_names = [_][]const u8{ "cpu", "mem", "disk", "net", "energy" };

pub fn keyName(k: Key) []const u8 {
    const i = @intFromEnum(k);
    return if (i < key_names.len) key_names[i] else "cpu";
}

pub fn keyFromName(s: []const u8) ?Key {
    for (key_names, 0..) |n, i| if (std.mem.eql(u8, n, s)) return @enumFromInt(i);
    return null;
}

/// One process in a scan. Rates are null when unknown (first scan, or not
/// readable for this process).
pub const Proc = struct {
    pid: i32,
    cpu: ?f32 = null, // % of one core
    mem: ?u64 = null, // bytes (Linux RSS, macOS phys_footprint)
    rd: ?f64 = null, // disk bytes/s
    wr: ?f64 = null,
    rx: ?f64 = null, // network bytes/s
    tx: ?f64 = null,
    watts: ?f32 = null,
    name: [32]u8 = undefined,
    name_len: u8 = 0,

    pub fn nameStr(p: *const Proc) []const u8 {
        return p.name[0..p.name_len];
    }
    fn setName(p: *Proc, s: []const u8) void {
        const v = sys.utf8Prefix(s, p.name.len);
        @memcpy(p.name[0..v.len], v);
        p.name_len = @intCast(v.len);
    }

    /// The value a sort key ranks by (higher first); -1 when unknown.
    pub fn rank(p: *const Proc, k: Key) f64 {
        return switch (k) {
            .mem => if (p.mem) |m| @floatFromInt(m) else -1,
            .disk => if (p.rd == null and p.wr == null) -1 else (p.rd orelse 0) + (p.wr orelse 0),
            .net => if (p.rx == null and p.tx == null) -1 else (p.rx orelse 0) + (p.tx orelse 0),
            .energy => if (p.watts) |w| w else -1,
            else => if (p.cpu) |x| x else -1,
        };
    }
};

/// Indices of the `n` highest-ranked processes for `k` (ties: lower pid).
pub fn topN(gpa: Allocator, list: []const Proc, k: Key, n: usize) ![]u32 {
    const idx = try gpa.alloc(u32, list.len);
    for (idx, 0..) |*x, i| x.* = @intCast(i);
    const Ctx = struct {
        l: []const Proc,
        k: Key,
        fn lt(cx: @This(), a: u32, b: u32) bool {
            const ra = cx.l[a].rank(cx.k);
            const rb = cx.l[b].rank(cx.k);
            if (ra != rb) return ra > rb;
            return cx.l[a].pid < cx.l[b].pid;
        }
    };
    std.mem.sort(u32, idx, Ctx{ .l = list, .k = k }, Ctx.lt);
    if (!gpa.resize(idx, @min(n, idx.len))) {
        const out = try gpa.dupe(u32, idx[0..@min(n, idx.len)]);
        gpa.free(idx);
        return out;
    }
    return idx[0..@min(n, idx.len)];
}

// ---------------------------------------------------------------- Linux parsers

pub const StatFields = struct {
    comm: []const u8,
    state: u8,
    ppid: i32,
    ticks: u64, // utime + stime
    threads: u32,
    start: u64, // starttime, clock ticks after boot
    rss_pages: u64,
};

/// Parse /proc/<pid>/stat. The command name may hold spaces and parentheses,
/// so the fields start after the last ')'.
pub fn parseStat(text: []const u8) ?StatFields {
    const open = std.mem.indexOfScalar(u8, text, '(') orelse return null;
    const close = std.mem.lastIndexOfScalar(u8, text, ')') orelse return null;
    if (close < open or close + 2 > text.len) return null;
    // the first 22 fields after the name, split on spaces and newlines
    // (runs of them count as one), without a tokenizer: this runs for every
    // process on every scan
    var f: [22][]const u8 = undefined;
    var n: usize = 0;
    var i: usize = close + 1;
    while (n < f.len) {
        while (i < text.len and (text[i] == ' ' or text[i] == '\n')) i += 1;
        if (i == text.len) break;
        const b = i;
        while (i < text.len and text[i] != ' ' and text[i] != '\n') i += 1;
        f[n] = text[b..i];
        n += 1;
    }
    if (n < 22) return null;
    return .{
        .comm = text[open + 1 .. close],
        .state = if (f[0].len > 0) f[0][0] else '?',
        .ppid = std.fmt.parseInt(i32, f[1], 10) catch 0,
        .ticks = statU64(f[11]) +| statU64(f[12]),
        .threads = @intCast(@min(statU64(f[17]), std.math.maxInt(u32))),
        .start = statU64(f[19]),
        .rss_pages = statU64(f[21]),
    };
}

/// A decimal field of /proc/<pid>/stat; 0 when it is not a number or
/// overflows (as std.fmt.parseInt(u64, s, 10) catch 0, which also takes a
/// leading '+' and '_' separators: kept for identical results).
fn statU64(s: []const u8) u64 {
    var v: u64 = 0;
    for (s) |ch| {
        if (ch < '0' or ch > '9') return std.fmt.parseInt(u64, s, 10) catch 0;
        v = std.math.mul(u64, v, 10) catch return 0;
        v = std.math.add(u64, v, ch - '0') catch return 0;
    }
    if (s.len == 0) return 0;
    return v;
}

/// read_bytes and write_bytes from /proc/<pid>/io (storage I/O, not cache).
pub fn parseIo(text: []const u8) ?[2]u64 {
    var out: [2]?u64 = .{ null, null };
    var it = std.mem.splitScalar(u8, text, '\n');
    while (it.next()) |line| {
        const keys = [_][]const u8{ "read_bytes:", "write_bytes:" };
        for (keys, 0..) |k, i| if (std.mem.startsWith(u8, line, k)) {
            out[i] = std.fmt.parseInt(u64, std.mem.trim(u8, line[k.len..], " \t"), 10) catch null;
        };
    }
    return if (out[0] != null and out[1] != null) .{ out[0].?, out[1].? } else null;
}

/// Real uid from /proc/<pid>/status ("Uid:\treal\teffective...").
pub fn parseStatusUid(text: []const u8) ?u32 {
    var it = std.mem.splitScalar(u8, text, '\n');
    while (it.next()) |line| {
        if (!std.mem.startsWith(u8, line, "Uid:")) continue;
        var f = std.mem.tokenizeAny(u8, line[4..], " \t");
        return std.fmt.parseInt(u32, f.next() orelse return null, 10) catch null;
    }
    return null;
}

/// /proc/<pid>/cmdline (NUL-separated) as one line, tabs and controls
/// replaced, into `buf`.
pub fn cmdline(raw: []const u8, buf: []u8) []const u8 {
    var s = raw;
    while (s.len > 0 and s[s.len - 1] == 0) s = s[0 .. s.len - 1];
    const n = @min(s.len, buf.len);
    for (s[0..n], 0..) |ch, i| buf[i] = if (ch < 0x20 or ch == 0x7f) ' ' else ch;
    return sys.utf8Prefix(buf[0..n], n);
}

/// macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
/// Returns the arguments joined by spaces.
pub fn procArgs2(raw: []const u8, buf: []u8) []const u8 {
    if (raw.len < 4) return "";
    const argc = std.mem.readInt(i32, raw[0..4], .little);
    var i: usize = 4;
    while (i < raw.len and raw[i] != 0) i += 1; // exec path
    while (i < raw.len and raw[i] == 0) i += 1; // padding
    var o: usize = 0;
    var k: i32 = 0;
    while (k < argc and i < raw.len and o < buf.len) : (k += 1) {
        if (k > 0) {
            buf[o] = ' ';
            o += 1;
        }
        while (i < raw.len and raw[i] != 0 and o < buf.len) : (i += 1) {
            const ch = raw[i];
            buf[o] = if (ch < 0x20 or ch == 0x7f) ' ' else ch;
            o += 1;
        }
        i += 1;
    }
    return sys.utf8Prefix(buf[0..o], o);
}

/// One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,".
pub fn parseNettopLine(line: []const u8) ?struct { pid: i32, rx: u64, tx: u64 } {
    var it = std.mem.splitScalar(u8, line, ',');
    const who = it.next() orelse return null;
    const dot = std.mem.lastIndexOfScalar(u8, who, '.') orelse return null;
    const pid = std.fmt.parseInt(i32, who[dot + 1 ..], 10) catch return null;
    const rx = std.fmt.parseInt(u64, it.next() orelse return null, 10) catch return null;
    const tx = std.fmt.parseInt(u64, it.next() orelse return null, 10) catch return null;
    return .{ .pid = pid, .rx = rx, .tx = tx };
}

// ---------------------------------------------------------------- wire format

/// Options for an answer.
pub const Opts = struct {
    key: Key = .cpu,
    n: usize = 20,
    /// send command lines (the Unix socket); TCP clients get names only by default
    args: bool = true,
};

/// Header fields of a `P` answer.
pub const Header = struct {
    sort: Key = .cpu,
    keys: [key_names.len]bool = @splat(false),
    energy_est: bool = false,
    procs: usize = 0,
    unreadable: usize = 0,
    window: f64 = 0,
    /// seconds between the daemon's scans (0: not sent, an older daemon)
    interval: f64 = 0,
};

pub const Row = struct {
    pid: i32 = 0,
    user: []const u8 = "",
    cpu: ?f64 = null,
    mem: ?f64 = null,
    rd: ?f64 = null,
    wr: ?f64 = null,
    rx: ?f64 = null,
    tx: ?f64 = null,
    watts: ?f64 = null,
    name: []const u8 = "",
    args: []const u8 = "",

    pub fn rank(r: *const Row, k: Key) f64 {
        return switch (k) {
            .mem => r.mem orelse -1,
            .disk => if (r.rd == null and r.wr == null) -1 else (r.rd orelse 0) + (r.wr orelse 0),
            .net => if (r.rx == null and r.tx == null) -1 else (r.rx orelse 0) + (r.tx orelse 0),
            .energy => r.watts orelse -1,
            else => r.cpu orelse -1,
        };
    }
};

fn optNum(s: []const u8) ?f64 {
    if (s.len == 0 or std.mem.eql(u8, s, "-")) return null;
    const v = std.fmt.parseFloat(f64, s) catch return null;
    return if (std.math.isFinite(v)) v else null;
}

/// Parse a `P` payload: header lines (key=value) up to an empty line, then
/// one tab-separated row per process. Slices point into `text`. Unknown
/// header keys and extra columns are ignored.
pub fn parse(text: []const u8, hdr: *Header, rows: []Row) usize {
    hdr.* = .{};
    var it = std.mem.splitScalar(u8, text, '\n');
    while (it.next()) |line| {
        if (line.len == 0) break;
        const eq = std.mem.indexOfScalar(u8, line, '=') orelse continue;
        const k = line[0..eq];
        const v = line[eq + 1 ..];
        const eql = std.mem.eql;
        if (eql(u8, k, "sort")) {
            hdr.sort = keyFromName(v) orelse .cpu;
        } else if (eql(u8, k, "keys")) {
            var ki = std.mem.splitScalar(u8, v, ',');
            while (ki.next()) |name| if (keyFromName(name)) |kk| {
                hdr.keys[@intFromEnum(kk)] = true;
            };
        } else if (eql(u8, k, "energy")) {
            hdr.energy_est = eql(u8, v, "est");
        } else if (eql(u8, k, "procs")) {
            hdr.procs = std.fmt.parseInt(usize, v, 10) catch 0;
        } else if (eql(u8, k, "unreadable")) {
            hdr.unreadable = std.fmt.parseInt(usize, v, 10) catch 0;
        } else if (eql(u8, k, "window")) {
            hdr.window = optNum(v) orelse 0;
        } else if (eql(u8, k, "interval")) {
            hdr.interval = optNum(v) orelse 0;
        }
    }
    var n: usize = 0;
    while (it.next()) |line| {
        if (n == rows.len) break;
        if (line.len == 0) continue;
        var f = std.mem.splitScalar(u8, line, '\t');
        var r = Row{};
        r.pid = std.fmt.parseInt(i32, f.next() orelse continue, 10) catch continue;
        r.user = f.next() orelse "";
        r.cpu = optNum(f.next() orelse "");
        r.mem = optNum(f.next() orelse "");
        r.rd = optNum(f.next() orelse "");
        r.wr = optNum(f.next() orelse "");
        r.rx = optNum(f.next() orelse "");
        r.tx = optNum(f.next() orelse "");
        r.watts = optNum(f.next() orelse "");
        r.name = f.next() orelse "";
        r.args = f.next() orelse "";
        rows[n] = r;
        n += 1;
    }
    return n;
}

/// Text field with tabs and line breaks replaced (they delimit the format).
fn field(out: *codec.Buf, s: []const u8) !void {
    for (s) |ch| try out.byte(if (ch == '\t' or ch == '\n' or ch == '\r') ' ' else ch);
}

fn num(out: *codec.Buf, v: ?f64, comptime f: []const u8) !void {
    var b: [48]u8 = undefined;
    const x = v orelse return out.bytes("-");
    if (!std.math.isFinite(x)) return out.bytes("-");
    try out.bytes(std.fmt.bufPrint(&b, f, .{x}) catch "-");
}

/// Write one row (see parse for the column order).
pub fn writeRow(out: *codec.Buf, p: *const Proc, user: []const u8, args: []const u8) !void {
    var b: [16]u8 = undefined;
    try out.bytes(std.fmt.bufPrint(&b, "{d}\t", .{p.pid}) catch "0\t");
    try field(out, user);
    try out.byte('\t');
    try num(out, if (p.cpu) |x| x else null, "{d:.1}");
    try out.byte('\t');
    try num(out, if (p.mem) |m| @floatFromInt(m) else null, "{d:.0}");
    try out.byte('\t');
    try num(out, p.rd, "{d:.0}");
    try out.byte('\t');
    try num(out, p.wr, "{d:.0}");
    try out.byte('\t');
    try num(out, p.rx, "{d:.0}");
    try out.byte('\t');
    try num(out, p.tx, "{d:.0}");
    try out.byte('\t');
    try num(out, if (p.watts) |w| w else null, "{d:.3}");
    try out.byte('\t');
    try field(out, p.nameStr());
    try out.byte('\t');
    try field(out, args);
    try out.byte('\n');
}

// ---------------------------------------------------------------- users

/// uid -> user name, cached (getpwuid once per uid).
pub const Users = struct {
    map: std.AutoHashMapUnmanaged(u32, [24]u8) = .empty,

    pub fn deinit(u: *Users, gpa: Allocator) void {
        u.map.deinit(gpa);
    }
    pub fn name(u: *Users, gpa: Allocator, uid: u32, buf: *[24]u8) []const u8 {
        if (u.map.get(uid)) |v| {
            buf.* = v;
            return std.mem.sliceTo(buf, 0);
        }
        var v: [24]u8 = @splat(0);
        if (comptime !sys.is_windows) {
            if (getpwuid(uid)) |pw| {
                const s = std.mem.sliceTo(pw.name, 0);
                const k = sys.utf8Prefix(s, v.len - 1);
                @memcpy(v[0..k.len], k);
            } else {
                _ = std.fmt.bufPrint(&v, "{d}", .{uid}) catch {};
            }
        } else {
            _ = std.fmt.bufPrint(&v, "{d}", .{uid}) catch {};
        }
        u.map.put(gpa, uid, v) catch {};
        buf.* = v;
        return std.mem.sliceTo(buf, 0);
    }
};
const Passwd = extern struct { name: [*:0]const u8 };
const getpwuid = if (!sys.is_windows) @extern(*const fn (u32) callconv(.c) ?*const Passwd, .{ .name = "getpwuid" }) else undefined;

// ---------------------------------------------------------------- scan period

/// How often to scan while a client wants process data. A scan costs about
/// the same per process (mostly the kernel generating /proc/<pid>/stat), so
/// a host with many processes scans half as often: every 2 s up to about
/// 1,000 processes, every 4 s above (gpu-box, ~2,200 processes, spent
/// 1.1 to 1.3% of a core at 2 s). The choice is made from the last scan's
/// count (processes seen, unreadable ones included) with hysteresis so it
/// does not flap: 2 s -> 4 s above `large_above`, 4 s -> 2 s below
/// `small_below`. Rates are always computed over the actual time between
/// the two scans, so they stay right at either period.
pub const period_small_ns: u64 = 2 * std.time.ns_per_s;
pub const period_large_ns: u64 = 4 * std.time.ns_per_s;
pub const large_above: usize = 1100;
pub const small_below: usize = 900;

/// The period after a scan that saw `procs` processes, from the current one.
pub fn nextPeriod(cur: u64, procs: usize) u64 {
    if (cur == period_large_ns) return if (procs < small_below) period_small_ns else period_large_ns;
    return if (procs > large_above) period_large_ns else period_small_ns;
}

/// The mean CPU package power over a scan window, for the Linux energy
/// split: the caller adds each sample taken since the last scan and takes
/// the mean at the next one, so a 4 s window splits 4 s of power, not the
/// last second's.
pub const PowerMean = struct {
    sum: f64 = 0,
    n: u32 = 0,

    pub fn add(m: *PowerMean, w: ?f64) void {
        const x = w orelse return;
        if (!std.math.isFinite(x)) return;
        m.sum += x;
        m.n += 1;
    }

    /// The mean since the last take (`fallback` when nothing was added); clears.
    pub fn take(m: *PowerMean, fallback: ?f64) ?f64 {
        const r = if (m.n > 0) m.sum / @as(f64, @floatFromInt(m.n)) else fallback;
        m.* = .{};
        return r;
    }
};

// ---------------------------------------------------------------- scanner

const Prev = struct {
    start: u64,
    cpu: u64, // Linux clock ticks; macOS ns
    rd: ?u64 = null,
    wr: ?u64 = null,
    energy: ?u64 = null, // nJ
    io_denied: bool = false,
    /// Linux: /proc/<pid>/stat and /proc/<pid>/io kept open (pread is ~2.5x
    /// cheaper than openat + read + close); owned by whichever map holds
    /// the entry
    stat_fd: sys.Fd = sys.invalid_fd,
    io_fd: sys.Fd = sys.invalid_fd,
};

const no_dticks = std.math.maxInt(u64);

pub const Scanner = struct {
    gpa: Allocator,
    list: std.ArrayList(Proc) = .empty,
    /// Linux: per list entry, CPU ticks since the previous scan of the same
    /// process (no_dticks: none), for the energy split
    dticks: std.ArrayList(u64) = .empty,
    prev: std.AutoHashMapUnmanaged(i32, Prev) = .empty,
    next: std.AutoHashMapUnmanaged(i32, Prev) = .empty,
    last_ns: u64 = 0,
    window_s: f64 = 0,
    unreadable: usize = 0,
    /// scan period chosen from the last scan's process count (nextPeriod)
    period_ns: u64 = period_small_ns,
    users: Users = .{},
    energy_est: bool = sys.is_linux,
    // Linux
    root: [:0]const u8 = "/proc",
    proc_fd: sys.Fd = sys.invalid_fd,
    page: u64 = 4096,
    /// stat files kept open, and how many may be (below RLIMIT_NOFILE)
    open_fds: usize = 0,
    fd_budget: usize = 0,
    // Windows
    win_buf: std.ArrayList(u64) = .empty,
    // macOS
    pids: std.ArrayList(c_int) = .empty,
    tb_num: u64 = 1,
    tb_den: u64 = 1,
    // network (macOS nettop), on demand
    net_until_ns: u64 = 0,
    net_last_ns: u64 = 0,
    net_prev: std.AutoHashMapUnmanaged(i32, [2]u64) = .empty,
    net_rates: std.AutoHashMapUnmanaged(i32, [2]f64) = .empty,
    net_ok: bool = false,
    args_buf: []u8 = &.{},
    /// proc_pid_rusage v6 works on this kernel
    v6_ok: bool = false,

    pub fn init(gpa: Allocator) Scanner {
        return initAt(gpa, "/proc");
    }

    /// A scanner of another proc root (tests use a fake one; Linux only).
    pub fn initAt(gpa: Allocator, root: [:0]const u8) Scanner {
        var s = Scanner{ .gpa = gpa, .root = root };
        if (sys.is_linux) {
            s.proc_fd = c.open(root.ptr, .{ .ACCMODE = .RDONLY, .DIRECTORY = true, .CLOEXEC = true });
            const ps = c.sysconf(@intFromEnum(c._SC.PAGESIZE));
            if (ps > 0) s.page = @intCast(ps);
            // room for a stat fd per process: raise the soft limit toward
            // the hard one, and leave 512 for clients and collectors
            var rl: c.rlimit = undefined;
            if (c.getrlimit(.NOFILE, &rl) == 0) {
                const want: c.rlim_t = @min(rl.max, 16384);
                if (rl.cur < want) {
                    rl.cur = want;
                    _ = c.setrlimit(.NOFILE, &rl);
                    _ = c.getrlimit(.NOFILE, &rl);
                }
                s.fd_budget = @intCast(@min(rl.cur, 16384) -| 512);
            }
        }
        if (sys.is_macos) {
            var tb: d.TimebaseInfo = .{};
            if (d.mach_timebase_info(&tb) == 0 and tb.denom > 0) {
                s.tb_num = tb.numer;
                s.tb_den = tb.denom;
            }
            s.net_ok = c.access("/usr/bin/nettop", 1) == 0; // X_OK
        }
        return s;
    }

    fn closeFds(s: *Scanner, m: *std.AutoHashMapUnmanaged(i32, Prev)) void {
        var it = m.valueIterator();
        while (it.next()) |v| {
            s.dropFd(&v.stat_fd);
            s.dropFd(&v.io_fd);
        }
    }

    fn dropFd(s: *Scanner, fd: *sys.Fd) void {
        if (!sys.isValidFd(fd.*)) return;
        sys.close(fd.*);
        fd.* = sys.invalid_fd;
        s.open_fds -|= 1;
    }

    pub fn deinit(s: *Scanner) void {
        s.closeFds(&s.prev);
        s.closeFds(&s.next);
        if (sys.isValidFd(s.proc_fd)) sys.close(s.proc_fd);
        s.win_buf.deinit(s.gpa);
        s.list.deinit(s.gpa);
        s.dticks.deinit(s.gpa);
        s.prev.deinit(s.gpa);
        s.next.deinit(s.gpa);
        s.pids.deinit(s.gpa);
        s.users.deinit(s.gpa);
        s.net_prev.deinit(s.gpa);
        s.net_rates.deinit(s.gpa);
        if (s.args_buf.len > 0) s.gpa.free(s.args_buf);
    }

    /// Forget previous readings (a scan after a long pause would average
    /// rates over the whole pause). The period is kept: it follows the
    /// host's process count, not the client.
    pub fn reset(s: *Scanner) void {
        s.closeFds(&s.prev);
        s.prev.clearRetainingCapacity();
        s.last_ns = 0;
        s.window_s = 0;
    }

    /// Time from the last scan to the next one. A scan without rates (the
    /// first after a pause) is followed by one at the short period, so a
    /// client that just opened the box sees rates as soon as on a small host.
    pub fn periodNow(s: *const Scanner) u64 {
        return if (s.window_s == 0) period_small_ns else s.period_ns;
    }

    /// A scan is due at `now` (`slack`: how early a periodic caller may be).
    pub fn due(s: *const Scanner, now_ns: u64, slack_ns: u64) bool {
        return s.last_ns == 0 or now_ns -| s.last_ns + slack_ns >= s.periodNow();
    }

    /// Sort keys this host can answer.
    pub fn keys(s: *const Scanner) [key_names.len]bool {
        var k: [key_names.len]bool = @splat(true);
        k[@intFromEnum(Key.net)] = sys.is_macos and s.net_ok;
        return k;
    }

    pub fn keysText(s: *const Scanner, buf: []u8) []const u8 {
        var n: usize = 0;
        for (s.keys(), 0..) |on, i| if (on) {
            if (n > 0 and n < buf.len) {
                buf[n] = ',';
                n += 1;
            }
            const nm = key_names[i];
            if (n + nm.len > buf.len) break;
            @memcpy(buf[n..][0..nm.len], nm);
            n += nm.len;
        };
        return buf[0..n];
    }

    /// Read every process; rates are against the previous scan. `cpu_w` is
    /// the CPU package power for the Linux energy estimate (null: none).
    pub fn scan(s: *Scanner, now_ns: u64, cpu_w: ?f64) void {
        const dt = if (s.last_ns > 0 and now_ns > s.last_ns) @as(f64, @floatFromInt(now_ns - s.last_ns)) / 1e9 else 0;
        s.list.clearRetainingCapacity();
        s.next.clearRetainingCapacity();
        s.unreadable = 0;
        if (sys.is_linux) s.scanLinux(dt, cpu_w) else if (sys.is_macos) s.scanMac(dt) else if (sys.is_windows) s.scanWindows(dt);
        s.closeFds(&s.prev); // processes that are gone
        std.mem.swap(std.AutoHashMapUnmanaged(i32, Prev), &s.prev, &s.next);
        s.window_s = dt;
        s.last_ns = now_ns;
        s.period_ns = nextPeriod(s.period_ns, s.list.items.len + s.unreadable);
        if (sys.is_macos and now_ns < s.net_until_ns and now_ns -| s.net_last_ns >= 4900 * std.time.ns_per_ms) s.sampleNet(now_ns);
        if (sys.is_macos and s.net_rates.count() > 0 and now_ns < s.net_until_ns) {
            for (s.list.items) |*p| if (s.net_rates.get(p.pid)) |r| {
                p.rx = r[0];
                p.tx = r[1];
            };
        }
    }

    fn scanWindows(s: *Scanner, dt: f64) void {
        if (comptime !sys.is_windows) return;
        const Ctx = struct { s: *Scanner, dt: f64 };
        var ctx = Ctx{ .s = s, .dt = dt };
        _ = sys.win.scanProcs(s.gpa, &s.win_buf, &ctx, struct {
            fn cb(c_: *Ctx, wp: sys.win.WinProc) void {
                const pid: i32 = @intCast(@min(wp.pid, std.math.maxInt(i32)));
                var p = Proc{
                    .pid = pid,
                    .mem = wp.mem,
                };
                p.setName(wp.name);
                if (c_.s.prev.get(pid)) |old| {
                    if (old.start == wp.start and c_.dt > 0) {
                        if (wp.cpu_ns >= old.cpu) {
                            p.cpu = @floatCast(100.0 * @as(f64, @floatFromInt(wp.cpu_ns - old.cpu)) / (c_.dt * 1e9));
                        }
                        if (old.rd) |ord| if (wp.rd >= ord) {
                            p.rd = @as(f64, @floatFromInt(wp.rd - ord)) / c_.dt;
                        };
                        if (old.wr) |owr| if (wp.wr >= owr) {
                            p.wr = @as(f64, @floatFromInt(wp.wr - owr)) / c_.dt;
                        };
                    }
                }
                c_.s.next.put(c_.s.gpa, pid, .{ .start = wp.start, .cpu = wp.cpu_ns, .rd = wp.rd, .wr = wp.wr }) catch {};
                c_.s.list.append(c_.s.gpa, p) catch {};
            }
        }.cb);
    }

    fn scanLinux(s: *Scanner, dt: f64, cpu_w: ?f64) void {
        if (comptime !sys.is_linux) return;
        if (s.proc_fd < 0) return;
        var it = sys.DirIter.open(s.root) orelse return;
        defer it.close();
        s.dticks.clearRetainingCapacity();
        var total_dticks: u64 = 0;
        var buf: [1024]u8 = undefined;
        while (it.next()) |name| {
            if (name.len == 0 or !std.ascii.isDigit(name[0])) continue;
            const pid = std.fmt.parseInt(i32, name, 10) catch continue;
            var pb: [48]u8 = undefined;
            // the previous reading; its fds move to the new one or stay for
            // closeFds (a process that is gone)
            const oldp = s.prev.getPtr(pid);
            // the stat fd kept from the last scan (a read fails once its
            // process is gone, even if the pid was reused), else open it
            var fd: c.fd_t = -1;
            var text: ?[]const u8 = null;
            if (oldp) |o| if (o.stat_fd >= 0) {
                fd = o.stat_fd;
                o.stat_fd = -1;
                text = sys.preadOnce(fd, &buf) catch null;
                if (text == null) {
                    sys.close(fd);
                    s.open_fds -|= 1;
                    fd = -1;
                }
            };
            if (text == null) {
                const z = sys.fmtz(&pb, "{s}/stat", .{name}) catch continue;
                fd = c.openat(s.proc_fd, z.ptr, .{ .ACCMODE = .RDONLY, .CLOEXEC = true }, @as(c.mode_t, 0));
                if (fd < 0) continue;
                text = sys.preadOnce(fd, &buf) catch null;
                if (text == null or s.open_fds >= s.fd_budget) {
                    sys.close(fd);
                    fd = -1;
                } else s.open_fds += 1;
            }
            const st = parseStat(text orelse continue) orelse {
                if (fd >= 0) {
                    sys.close(fd);
                    s.open_fds -|= 1;
                }
                continue;
            };
            var p = Proc{ .pid = pid, .mem = st.rss_pages * s.page };
            p.setName(st.comm);
            const same = oldp != null and oldp.?.start == st.start;
            const old: Prev = if (same) oldp.?.* else .{ .start = 0, .cpu = 0 };
            var np = Prev{ .start = st.start, .cpu = st.ticks, .stat_fd = fd };
            var dtk: u64 = no_dticks;
            if (same) {
                dtk = st.ticks -| old.cpu;
                if (dt > 0) {
                    total_dticks += dtk;
                    p.cpu = @floatCast(@as(f64, @floatFromInt(dtk)) / 100.0 / dt * 100);
                }
            }
            // storage I/O: readable for our own processes only; a denied
            // process is not retried. /proc/<pid>/io sums every thread and
            // costs as much as stat, so a process that used no CPU since the
            // last scan (it cannot have issued I/O) keeps its counters. Its
            // fd is kept like stat's (only for the same process: a reused
            // pid opens afresh)
            const idle = same and st.ticks == old.cpu and !old.io_denied;
            if (idle) {
                np.rd = old.rd;
                np.wr = old.wr;
                np.io_denied = old.io_denied;
                np.io_fd = old.io_fd;
                oldp.?.io_fd = -1;
                if (dt > 0 and np.rd != null) {
                    p.rd = 0;
                    p.wr = 0;
                }
            } else if (!(same and old.io_denied)) {
                var ib: [512]u8 = undefined;
                if (s.readIo(if (same) oldp.? else null, name, &np.io_fd, &ib)) |io_text| {
                    if (parseIo(io_text)) |io| {
                        np.rd = io[0];
                        np.wr = io[1];
                        if (same and dt > 0) if (old.rd) |r0| if (old.wr) |w0| {
                            p.rd = @as(f64, @floatFromInt(io[0] -| r0)) / dt;
                            p.wr = @as(f64, @floatFromInt(io[1] -| w0)) / dt;
                        };
                    }
                } else np.io_denied = true;
            } else np.io_denied = true;
            s.next.put(s.gpa, pid, np) catch {
                s.dropFd(&np.stat_fd);
                s.dropFd(&np.io_fd);
                // as before: without an entry the energy share is not given
                dtk = no_dticks;
            };
            s.list.append(s.gpa, p) catch continue;
            s.dticks.append(s.gpa, dtk) catch {
                _ = s.list.pop();
                continue;
            };
        }
        // energy estimate: package power split by each process's CPU time
        if (cpu_w) |w| if (total_dticks > 0 and dt > 0) {
            for (s.list.items, s.dticks.items) |*p, dtk| if (dtk != no_dticks) {
                const share = @as(f64, @floatFromInt(dtk)) / @as(f64, @floatFromInt(total_dticks));
                p.watts = @floatCast(share * w);
            };
        };
    }

    /// /proc/<pid>/io through the fd kept for the same process (`old`), else
    /// a fresh open. The fd is kept in `keep` (within the fd budget) only for
    /// a process seen before that used CPU: a process's first read does not
    /// keep one, so idle processes do not each pin an open file and its
    /// page-sized kernel buffer. A kept fd that fails (the process changed
    /// its credentials) is retried by a fresh open, as without kept fds.
    fn readIo(s: *Scanner, old: ?*Prev, name: []const u8, keep: *c.fd_t, buf: []u8) ?[]const u8 {
        if (old) |o| if (o.io_fd >= 0) {
            const fd = o.io_fd;
            o.io_fd = -1;
            if (sys.preadOnce(fd, buf)) |t| {
                keep.* = fd;
                return t;
            } else |_| {
                sys.close(fd);
                s.open_fds -|= 1;
            }
        };
        var pb: [48]u8 = undefined;
        const z = sys.fmtz(&pb, "{s}/io", .{name}) catch return null;
        const fd = c.openat(s.proc_fd, z.ptr, .{ .ACCMODE = .RDONLY, .CLOEXEC = true }, @as(c.mode_t, 0));
        if (fd < 0) return null;
        const t = sys.preadOnce(fd, buf) catch {
            sys.close(fd);
            return null;
        };
        if (old != null and s.open_fds < s.fd_budget) {
            keep.* = fd;
            s.open_fds += 1;
        } else sys.close(fd);
        return t;
    }

    fn scanMac(s: *Scanner, dt: f64) void {
        if (!sys.is_macos) return;
        const pids = d.listAllPids(s.gpa, &s.pids);
        var ri: d.RusageV6 = undefined;
        for (pids) |pid| {
            if (pid <= 0) continue;
            var energy_ok = true;
            if (d.proc_pid_rusage(pid, 6, &ri) != 0) {
                energy_ok = false;
                // macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6
                // worked, a failure means no access: skip the second call.
                if (s.v6_ok or d.proc_pid_rusage(pid, 4, &ri) != 0) {
                    s.unreadable += 1;
                    continue;
                }
            }
            if (energy_ok) s.v6_ok = true;
            const cpu_ns = (ri.f[0] +| ri.f[1]) * s.tb_num / s.tb_den;
            const energy: ?u64 = if (energy_ok and ri.f[40] > 0) ri.f[40] else if (ri.f[31] > 0) ri.f[31] else null;
            var p = Proc{ .pid = pid, .mem = ri.f[7] };
            const np = Prev{ .start = ri.f[8], .cpu = cpu_ns, .rd = ri.f[16], .wr = ri.f[17], .energy = energy };
            if (s.prev.get(pid)) |old| if (old.start == np.start and dt > 0) {
                p.cpu = @floatCast(@as(f64, @floatFromInt(cpu_ns -| old.cpu)) / 1e9 / dt * 100);
                p.rd = @as(f64, @floatFromInt(np.rd.? -| (old.rd orelse 0))) / dt;
                p.wr = @as(f64, @floatFromInt(np.wr.? -| (old.wr orelse 0))) / dt;
                if (energy) |e| if (old.energy) |e0| {
                    p.watts = @floatCast(@as(f64, @floatFromInt(e -| e0)) / 1e9 / dt);
                };
            };
            s.next.put(s.gpa, pid, np) catch {};
            s.list.append(s.gpa, p) catch {};
        }
    }

    /// Per-process network bytes from one run of nettop (macOS). Its
    /// counters are per open socket, so a closed socket lowers a total:
    /// such deltas count as 0.
    fn sampleNet(s: *Scanner, now_ns: u64) void {
        if (!sys.is_macos or !s.net_ok) return;
        const dt = if (s.net_last_ns > 0) @as(f64, @floatFromInt(now_ns - s.net_last_ns)) / 1e9 else 0;
        s.net_last_ns = now_ns;
        var out: std.ArrayList(u8) = .empty;
        defer out.deinit(s.gpa);
        runCapture(s.gpa, &.{ "/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out" }, &out, 1500) catch return;
        var cur: std.AutoHashMapUnmanaged(i32, [2]u64) = .empty;
        s.net_rates.clearRetainingCapacity();
        var it = std.mem.splitScalar(u8, out.items, '\n');
        while (it.next()) |line| {
            const e = parseNettopLine(line) orelse continue;
            cur.put(s.gpa, e.pid, .{ e.rx, e.tx }) catch continue;
            if (dt > 0) if (s.net_prev.get(e.pid)) |p| {
                s.net_rates.put(s.gpa, e.pid, .{ @as(f64, @floatFromInt(e.rx -| p[0])) / dt, @as(f64, @floatFromInt(e.tx -| p[1])) / dt }) catch {};
            };
        }
        s.net_prev.deinit(s.gpa);
        s.net_prev = cur;
    }

    /// Keep network sampling on while a client sorts by network.
    pub fn wantNet(s: *Scanner, now_ns: u64) void {
        if (!sys.is_macos or !s.net_ok) return;
        const was = now_ns < s.net_until_ns;
        s.net_until_ns = now_ns + 10 * std.time.ns_per_s;
        if (!was) {
            s.net_last_ns = 0;
            s.sampleNet(now_ns);
        }
    }

    /// Answer: header, then the top `o.n` rows for `o.key`.
    pub fn write(s: *Scanner, out: *codec.Buf, o: Opts) !void {
        var hb: [256]u8 = undefined;
        var kb: [64]u8 = undefined;
        try out.bytes(try std.fmt.bufPrint(&hb, "sort={s}\nkeys={s}\nenergy={s}\nprocs={d}\nunreadable={d}\nwindow={d:.2}\ninterval={d}\n\n", .{
            keyName(o.key),                          s.keysText(&kb),
            if (s.energy_est) "est" else "measured", s.list.items.len + s.unreadable,
            s.unreadable,                            s.window_s,
            s.period_ns / std.time.ns_per_s,
        }));
        const top = try topN(s.gpa, s.list.items, o.key, @min(o.n, 500));
        defer s.gpa.free(top);
        var ab: [512]u8 = undefined;
        var ub: [24]u8 = undefined;
        for (top) |i| {
            const p = &s.list.items[i];
            var user: []const u8 = "";
            var args: []const u8 = "";
            if (sys.is_linux) {
                var pb: [48]u8 = undefined;
                var sb: [2048]u8 = undefined;
                if (readAt(s.proc_fd, sys.fmtz(&pb, "{d}/status", .{p.pid}) catch "", &sb, .once)) |t| {
                    if (parseStatusUid(t)) |uid| user = s.users.name(s.gpa, uid, &ub);
                }
                if (o.args) {
                    var cb: [512]u8 = undefined;
                    if (readAt(s.proc_fd, sys.fmtz(&pb, "{d}/cmdline", .{p.pid}) catch "", &cb, .all)) |t| args = cmdline(t, &ab);
                }
            } else if (sys.is_macos) {
                var nb: [64]u8 = undefined;
                const k = d.proc_name(p.pid, &nb, nb.len);
                if (k > 0) p.setName(nb[0..@intCast(k)]);
                var si: d.BsdShortInfo = undefined;
                if (d.proc_pidinfo(p.pid, 13, 0, &si, @sizeOf(d.BsdShortInfo)) == @sizeOf(d.BsdShortInfo)) {
                    user = s.users.name(s.gpa, si.uid, &ub);
                    if (p.name_len == 0) p.setName(std.mem.sliceTo(&si.comm, 0));
                }
                if (o.args) {
                    // the argument area includes the environment: it can be
                    // far over a page, and a short buffer fails the call
                    if (s.args_buf.len == 0) s.args_buf = s.gpa.alloc(u8, 256 * 1024) catch &.{};
                    var len: usize = s.args_buf.len;
                    var mib = [_]c_int{ 1, 49, p.pid }; // CTL_KERN, KERN_PROCARGS2
                    if (len > 0 and d.sysctl(&mib, 3, s.args_buf.ptr, &len, null, 0) == 0) args = procArgs2(s.args_buf[0..len], &ab);
                }
            }
            try writeRow(out, p, user, args);
        }
    }
};

/// Read a file under /proc. `.once` for files generated whole on each read
/// (see sys.preadOnce); cmdline is read from the process's memory and
/// keeps `.all`.
fn readAt(dirfd: sys.Fd, path: [:0]const u8, buf: []u8, how: enum { once, all }) ?[]const u8 {
    if (comptime sys.is_windows) return null;
    if (dirfd < 0 or path.len == 0) return null;
    const fd = c.openat(dirfd, path.ptr, .{ .ACCMODE = .RDONLY, .CLOEXEC = true }, @as(c.mode_t, 0));
    if (fd < 0) return null;
    defer sys.close(fd);
    return switch (how) {
        .once => sys.preadOnce(fd, buf),
        .all => sys.preadAll(fd, buf),
    } catch null;
}

/// Run a program (no shell) and collect its stdout, waiting at most `ms`.
fn runCapture(gpa: Allocator, argv: []const [*:0]const u8, out: *std.ArrayList(u8), ms: u64) !void {
    if (comptime sys.is_windows) return error.Sys;
    var p: [2]c.fd_t = undefined;
    if (c.pipe(&p) != 0) return error.Pipe;
    const pid = c.fork();
    if (pid < 0) {
        sys.close(p[0]);
        sys.close(p[1]);
        return error.Fork;
    }
    if (pid == 0) {
        _ = c.dup2(p[1], 1);
        const devnull = c.open("/dev/null", .{ .ACCMODE = .RDWR });
        if (devnull >= 0) {
            _ = c.dup2(devnull, 0);
            _ = c.dup2(devnull, 2);
        }
        var av: [16:null]?[*:0]const u8 = @splat(null);
        for (argv, 0..) |a, i| av[i] = a;
        const envp = [_:null]?[*:0]const u8{null};
        _ = c.execve(av[0].?, &av, &envp);
        c._exit(127);
    }
    sys.close(p[1]);
    defer sys.close(p[0]);
    const deadline = sys.monoNs() + ms * std.time.ns_per_ms;
    var buf: [8192]u8 = undefined;
    while (true) {
        const now = sys.monoNs();
        if (now >= deadline) break;
        var pfd = [1]c.pollfd{.{ .fd = p[0], .events = c.POLL.IN, .revents = 0 }};
        if (c.poll(&pfd, 1, @intCast((deadline - now) / std.time.ns_per_ms + 1)) <= 0) break;
        const n = c.read(p[0], &buf, buf.len);
        if (n <= 0) break;
        try out.appendSlice(gpa, buf[0..@intCast(n)]);
        if (out.items.len > 4 << 20) break;
    }
    var st: c_int = 0;
    if (c.waitpid(pid, &st, c.W.NOHANG) == 0) {
        _ = c.kill(pid, c.SIG.KILL);
        _ = c.waitpid(pid, &st, 0);
    }
}

const d = if (sys.is_macos) @import("darwin.zig") else struct {};

// ---------------------------------------------------------------- tests

const testing = std.testing;

test "parse /proc/<pid>/stat with a hostile command name" {
    const text = "4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 15400960 2468 18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n";
    const st = parseStat(text).?;
    try testing.expectEqualStrings("tmux: server (x) ", st.comm);
    try testing.expectEqual(@as(u8, 'S'), st.state);
    try testing.expectEqual(@as(i32, 1), st.ppid);
    try testing.expectEqual(@as(u64, 165), st.ticks);
    try testing.expectEqual(@as(u32, 3), st.threads);
    try testing.expectEqual(@as(u64, 99887766), st.start);
    try testing.expectEqual(@as(u64, 2468), st.rss_pages);
    try testing.expect(parseStat("12 (x) S 1 2") == null);
    try testing.expect(parseStat("garbage") == null);
}

test "parse /proc/<pid>/io, status uid and cmdline" {
    const io = "rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n";
    try testing.expectEqual([2]u64{ 4096, 8192 }, parseIo(io).?);
    try testing.expect(parseIo("rchar: 1\n") == null);
    try testing.expectEqual(@as(?u32, 1000), parseStatusUid("Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n"));
    var b: [64]u8 = undefined;
    try testing.expectEqualStrings("python3 -c print(1) ", cmdline("python3\x00-c\x00print(1)\t\x00", &b));
    try testing.expectEqualStrings("", cmdline("", &b));
}

test "macOS KERN_PROCARGS2 and nettop lines" {
    var raw: [64]u8 = undefined;
    std.mem.writeInt(i32, raw[0..4], 2, .little);
    const body = "/bin/zsh\x00\x00\x00zsh\x00-l\x00HOME=/x\x00";
    @memcpy(raw[4..][0..body.len], body);
    var b: [64]u8 = undefined;
    try testing.expectEqualStrings("zsh -l", procArgs2(raw[0 .. 4 + body.len], &b));
    const e = parseNettopLine("com.apple.WebKi.8123,3141120,3747468,").?;
    try testing.expectEqual(@as(i32, 8123), e.pid);
    try testing.expectEqual(@as(u64, 3141120), e.rx);
    try testing.expect(parseNettopLine(",bytes_in,bytes_out,") == null);
}

test "top-N by each key, unknown values last" {
    const gpa = testing.allocator;
    var list = [_]Proc{
        .{ .pid = 10, .cpu = 5, .mem = 300, .rd = 10, .wr = 0, .watts = 0.5 },
        .{ .pid = 11, .cpu = 50, .mem = 100 },
        .{ .pid = 12, .cpu = null, .mem = 900, .rd = 0, .wr = 1000, .rx = 5, .watts = 2 },
        .{ .pid = 13, .cpu = 50, .mem = 200 },
    };
    const exp = [_]struct { k: Key, first: [2]i32 }{
        .{ .k = .cpu, .first = .{ 11, 13 } },
        .{ .k = .mem, .first = .{ 12, 10 } },
        .{ .k = .disk, .first = .{ 12, 10 } },
        .{ .k = .net, .first = .{ 12, 10 } },
        .{ .k = .energy, .first = .{ 12, 10 } },
    };
    for (exp) |e| {
        const top = try topN(gpa, &list, e.k, 2);
        defer gpa.free(top);
        try testing.expectEqual(@as(usize, 2), top.len);
        try testing.expectEqual(e.first[0], list[top[0]].pid);
        try testing.expectEqual(e.first[1], list[top[1]].pid);
    }
    const all = try topN(gpa, &list, .cpu, 99);
    defer gpa.free(all);
    try testing.expectEqual(@as(i32, 12), list[all[3]].pid); // unknown cpu last
}

test "P payload round trip" {
    const gpa = testing.allocator;
    var b = codec.Buf.init(gpa);
    defer b.deinit();
    try b.bytes("sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n");
    var p = Proc{ .pid = 77, .cpu = 12.34, .mem = 1 << 30, .rd = 512, .wr = null, .watts = 1.5 };
    p.setName("my\tproc");
    try writeRow(&b, &p, "alice", "my proc --flag\twith tab");
    try b.bytes("88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n");
    var hdr: Header = .{};
    var rows: [4]Row = undefined;
    const n = parse(b.items(), &hdr, &rows);
    try testing.expectEqual(@as(usize, 2), n);
    try testing.expectEqual(Key.mem, hdr.sort);
    try testing.expect(hdr.keys[@intFromEnum(Key.disk)] and !hdr.keys[@intFromEnum(Key.net)]);
    try testing.expect(hdr.energy_est);
    try testing.expectEqual(@as(usize, 412), hdr.procs);
    try testing.expectEqual(@as(usize, 3), hdr.unreadable);
    try testing.expectEqual(@as(f64, 4), hdr.interval);
    try testing.expectEqual(@as(i32, 77), rows[0].pid);
    try testing.expectEqualStrings("alice", rows[0].user);
    try testing.expectApproxEqAbs(@as(f64, 12.3), rows[0].cpu.?, 0.001);
    try testing.expectEqual(@as(f64, 1 << 30), rows[0].mem.?);
    try testing.expect(rows[0].wr == null and rows[0].rx == null);
    try testing.expectEqualStrings("my proc", rows[0].name);
    try testing.expectEqualStrings("my proc --flag with tab", rows[0].args);
    try testing.expectEqualStrings("sh", rows[1].name);
    try testing.expect(rows[1].mem == null);
    // an old or garbled answer: no rows, defaults
    try testing.expectEqual(@as(usize, 0), parse("", &hdr, &rows));
    try testing.expectEqual(@as(usize, 0), parse("sort=bogus\n\nnot-a-pid\tx\n", &hdr, &rows));
    try testing.expectEqual(Key.cpu, hdr.sort);
}

test "a live scan of this machine" {
    var s = Scanner.init(testing.allocator);
    defer s.deinit();
    s.scan(sys.monoNs(), 10);
    sys.sleepMs(50);
    s.scan(sys.monoNs(), 10);
    try testing.expect(s.list.items.len > 0);
    // our own process is readable and has memory
    const me: i32 = sys.pid();
    var found = false;
    for (s.list.items) |p| if (p.pid == me) {
        found = true;
        try testing.expect(p.mem.? > 0);
        try testing.expect(p.cpu != null);
    };
    try testing.expect(found);
    var b = codec.Buf.init(testing.allocator);
    defer b.deinit();
    try s.write(&b, .{ .key = .mem, .n = 5 });
    var hdr: Header = .{};
    var rows: [8]Row = undefined;
    const n = parse(b.items(), &hdr, &rows);
    try testing.expect(n > 0 and n <= 5);
    try testing.expect(rows[0].name.len > 0);
    if (n > 1) try testing.expect(rows[0].mem.? >= rows[1].mem.?);
}

test "Linux keeps stat fds between scans and drops them on reset" {
    if (!sys.is_linux) return error.SkipZigTest;
    var s = Scanner.init(testing.allocator);
    defer s.deinit();
    s.scan(sys.monoNs(), null);
    const n1 = s.open_fds;
    try testing.expect(n1 > 0 and n1 <= s.fd_budget);
    sys.sleepMs(20);
    s.scan(sys.monoNs(), 10);
    // the same processes reuse their fds: no growth beyond new arrivals
    try testing.expect(s.open_fds <= n1 + 64);
    var held: usize = 0;
    var it = s.prev.valueIterator();
    while (it.next()) |v| {
        if (v.stat_fd >= 0) held += 1;
        if (v.io_fd >= 0) held += 1;
    }
    try testing.expectEqual(s.open_fds, held);
    s.reset();
    try testing.expectEqual(@as(usize, 0), s.open_fds);
}

/// Rewrite a file in place (same inode): a kept fd then reads the new
/// content, as with /proc.
fn overwrite(dir: []const u8, name: []const u8, data: []const u8) !void {
    var pb: [512]u8 = undefined;
    try sys.mkdirp(dir);
    const fd = try sys.openFlags(try sys.fmtz(&pb, "{s}/{s}", .{ dir, name }), .{ .ACCMODE = .WRONLY, .CREAT = true, .TRUNC = true }, 0o600);
    defer sys.close(fd);
    try sys.writeAll(fd, data);
}

fn fakeProc(root: []const u8, pid: i32, ticks: u64, start: u64, rd: u64) !void {
    var db: [256]u8 = undefined;
    var tb: [512]u8 = undefined;
    const dir = try std.fmt.bufPrint(&db, "{s}/{d}", .{ root, pid });
    try overwrite(dir, "stat", try std.fmt.bufPrint(&tb, "{d} (x y) S 1 1 1 0 -1 0 0 0 0 0 {d} 0 0 0 20 0 1 0 {d} 100 25 0\n", .{ pid, ticks, start }));
    try overwrite(dir, "io", try std.fmt.bufPrint(&tb, "rchar: 1\nread_bytes: {d}\nwrite_bytes: 0\n", .{rd}));
}

fn findProc(s: *const Scanner, pid: i32) ?Proc {
    for (s.list.items) |p| if (p.pid == pid) return p;
    return null;
}

test "Linux scan of a fake proc root: rates, kept io fds, a reused pid" {
    if (!sys.is_linux) return error.SkipZigTest;
    const store = @import("store.zig");
    var rb: [256]u8 = undefined;
    const root_s = try store.tmpDir(&rb, "fakeproc");
    defer store.rmTree(root_s);
    var zb: [256]u8 = undefined;
    const root = try sys.fmtz(&zb, "{s}", .{root_s});
    try fakeProc(root, 100, 1000, 77, 0);
    try fakeProc(root, 200, 500, 88, 0);
    var db: [256]u8 = undefined;
    try overwrite(try std.fmt.bufPrint(&db, "{s}/300", .{root}), "stat", "300 (noio) S 1 1 1 0 -1 0 0 0 0 0 9 0 0 0 20 0 1 0 99 100 25 0\n");
    var s = Scanner.initAt(testing.allocator, root);
    defer s.deinit();
    const ms = std.time.ns_per_ms;
    s.scan(1000 * ms, 10);
    try testing.expectEqual(@as(usize, 3), s.list.items.len);
    try testing.expect(findProc(&s, 100).?.cpu == null);
    try testing.expectEqual(@as(u64, 25 * s.page), findProc(&s, 100).?.mem.?);
    // a first reading keeps no io fd; 300 has no io file: denied
    try testing.expectEqual(@as(c.fd_t, -1), s.prev.get(100).?.io_fd);
    try testing.expect(s.prev.get(300).?.io_denied);

    // 100 runs 50 ticks and reads 4096 bytes in 2 s; 200 stays idle
    try fakeProc(root, 100, 1050, 77, 4096);
    s.scan(3000 * ms, 10);
    const p = findProc(&s, 100).?;
    try testing.expectApproxEqAbs(@as(f32, 25), p.cpu.?, 0.001);
    try testing.expectEqual(@as(f64, 2048), p.rd.?);
    try testing.expectApproxEqAbs(@as(f32, 10), p.watts.?, 0.001); // all the ticks
    try testing.expectEqual(@as(f64, 0), findProc(&s, 200).?.rd.?);
    try testing.expect(findProc(&s, 300).?.rd == null);
    try testing.expect(s.prev.get(100).?.io_fd >= 0); // active: kept

    // the kept io fd reads the new counters
    try fakeProc(root, 100, 1060, 77, 6096);
    s.scan(5000 * ms, 10);
    try testing.expectEqual(@as(f64, 1000), findProc(&s, 100).?.rd.?);
    try testing.expect(s.prev.get(100).?.io_fd >= 0);

    // pid 100 reused (another start time): no rates, its old io fd closed
    try fakeProc(root, 100, 3, 999, 50);
    s.scan(7000 * ms, 10);
    const q = findProc(&s, 100).?;
    try testing.expect(q.cpu == null and q.rd == null and q.watts == null);
    try testing.expectEqual(@as(c.fd_t, -1), s.prev.get(100).?.io_fd);
    var held: usize = 0;
    var it = s.prev.valueIterator();
    while (it.next()) |v| {
        if (v.stat_fd >= 0) held += 1;
        if (v.io_fd >= 0) held += 1;
    }
    try testing.expectEqual(s.open_fds, held);
    s.reset();
    try testing.expectEqual(@as(usize, 0), s.open_fds);
}

test "scan period: 2 s up to about 1,000 processes, 4 s above, with hysteresis" {
    const S = period_small_ns;
    const L = period_large_ns;
    try testing.expectEqual(S, nextPeriod(S, 0));
    try testing.expectEqual(S, nextPeriod(S, 1100));
    try testing.expectEqual(L, nextPeriod(S, 1101));
    try testing.expectEqual(L, nextPeriod(L, 1101));
    try testing.expectEqual(L, nextPeriod(L, 1000)); // between: no flapping
    try testing.expectEqual(L, nextPeriod(L, 900));
    try testing.expectEqual(S, nextPeriod(L, 899));
    try testing.expectEqual(S, nextPeriod(S, 1000));
    var m: PowerMean = .{};
    try testing.expectEqual(@as(?f64, 7), m.take(7));
    try testing.expectEqual(@as(?f64, null), m.take(null));
    m.add(10);
    m.add(null);
    m.add(std.math.nan(f64));
    m.add(20);
    try testing.expectEqual(@as(?f64, 15), m.take(99));
    try testing.expectEqual(@as(?f64, 99), m.take(99)); // cleared
}

fn fakeStatOnly(root: []const u8, pid: i32) !void {
    var db: [256]u8 = undefined;
    var tb: [256]u8 = undefined;
    try overwrite(try std.fmt.bufPrint(&db, "{s}/{d}", .{ root, pid }), "stat", try std.fmt.bufPrint(&tb, "{d} (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 {d} 100 25 0\n", .{ pid, pid }));
}

test "Linux fake proc root: the period follows the process count; rates over the elapsed time" {
    if (!sys.is_linux) return error.SkipZigTest;
    const store = @import("store.zig");
    var rb: [256]u8 = undefined;
    const root_s = try store.tmpDir(&rb, "fakeproc-period");
    defer store.rmTree(root_s);
    var zb: [256]u8 = undefined;
    const root = try sys.fmtz(&zb, "{s}", .{root_s});
    try fakeProc(root, 100, 1000, 77, 0);
    try fakeProc(root, 200, 500, 88, 0);
    // 1,148 idle processes: 1,150 in all
    for (0..1148) |i| try fakeStatOnly(root, @intCast(1000 + i));
    var s = Scanner.initAt(testing.allocator, root);
    defer s.deinit();
    const ms = std.time.ns_per_ms;
    try testing.expectEqual(period_small_ns, s.period_ns);
    s.scan(1000 * ms, 10);
    try testing.expectEqual(@as(usize, 1150), s.list.items.len);
    // above 1,100: 4 s, but the scan after a first reading comes at 2 s
    try testing.expectEqual(period_large_ns, s.period_ns);
    try testing.expectEqual(period_small_ns, s.periodNow());
    try testing.expect(!s.due(2900 * ms, 0) and s.due(3000 * ms, 0));
    s.scan(3000 * ms, 10);
    try testing.expectEqual(period_large_ns, s.periodNow());
    try testing.expect(!s.due(6900 * ms, 0) and s.due(6900 * ms, 100 * ms) and s.due(7000 * ms, 0));
    {
        var b = codec.Buf.init(testing.allocator);
        defer b.deinit();
        try s.write(&b, .{ .n = 1, .args = false });
        var hdr: Header = .{};
        var rows: [1]Row = undefined;
        _ = parse(b.items(), &hdr, &rows);
        try testing.expectEqual(@as(f64, 4), hdr.interval);
        try testing.expectEqual(@as(usize, 1150), hdr.procs);
    }

    // 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
    // too; package power over the window is 12 W: rates are per second of
    // the 4 s, not of 2 s
    try fakeProc(root, 100, 1200, 77, 8192);
    try fakeProc(root, 200, 700, 88, 0);
    s.scan(7000 * ms, 12);
    const p = findProc(&s, 100).?;
    try testing.expectApproxEqAbs(@as(f64, 4), s.window_s, 1e-9);
    try testing.expectApproxEqAbs(@as(f32, 50), p.cpu.?, 0.001);
    try testing.expectEqual(@as(f64, 2048), p.rd.?);
    try testing.expectApproxEqAbs(@as(f32, 6), p.watts.?, 0.001); // half the ticks
    try testing.expectApproxEqAbs(@as(f32, 6), findProc(&s, 200).?.watts.?, 0.001);
    try testing.expectEqual(@as(f32, 0), findProc(&s, 1000).?.cpu.?);

    // down to 950 (between the thresholds): stays at 4 s
    var db: [256]u8 = undefined;
    for (948..1148) |i| store.rmTree(try std.fmt.bufPrint(&db, "{s}/{d}", .{ root_s, 1000 + i }));
    s.scan(11000 * ms, 10);
    try testing.expectEqual(@as(usize, 950), s.list.items.len);
    try testing.expectEqual(period_large_ns, s.period_ns);
    // below 900: back to 2 s
    for (848..948) |i| store.rmTree(try std.fmt.bufPrint(&db, "{s}/{d}", .{ root_s, 1000 + i }));
    s.scan(15000 * ms, 10);
    try testing.expectEqual(@as(usize, 850), s.list.items.len);
    try testing.expectEqual(period_small_ns, s.period_ns);
    // up to 1,050 (between): stays at 2 s
    for (848..1048) |i| try fakeStatOnly(root, @intCast(1000 + i));
    s.scan(17000 * ms, 10);
    try testing.expectEqual(@as(usize, 1050), s.list.items.len);
    try testing.expectEqual(period_small_ns, s.period_ns);
    // a pause keeps the period (it follows the host) but needs a new window
    s.reset();
    try testing.expect(s.due(17001 * ms, 0));
    try testing.expectEqual(period_small_ns, s.periodNow());
}
