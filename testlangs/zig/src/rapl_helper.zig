//! vitals-rapl: the only vitals binary that needs a capability.
//!
//! Install with `sudo setcap cap_dac_read_search=ep /usr/local/bin/vitals-rapl`.
//! It opens the RAPL package and core `energy_uj` counters (root-only since the
//! 2020 PLATYPUS fix) plus their `max_energy_range_uj`, then drops every
//! capability and sets no_new_privs before reading any input. It never opens
//! another file.
//!
//! Protocol (stdin/stdout, one line each way; see docs/PROTOCOL.md):
//!   at start      prints "<pkg_uj>\n"                       (legacy-compatible)
//!   "z\n"         prints "<pkg_uj> <core_uj> <pkg_max> <core_max>\n"  ("-" if absent)
//!   any other line prints "<pkg_uj>\n"
//! It exits on EOF.
const std = @import("std");
const builtin = @import("builtin");
const c = std.c;

const zones = [_][*:0]const u8{
    "/sys/class/powercap/intel-rapl:0/energy_uj",
    "/sys/class/powercap/intel-rapl:0:0/energy_uj",
    "/sys/class/powercap/intel-rapl:0/max_energy_range_uj",
    "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj",
};

fn readNum(fd: c.fd_t, out: []u8) []const u8 {
    if (fd < 0) return "-";
    var buf: [32]u8 = undefined;
    const n = c.pread(fd, &buf, buf.len, 0);
    if (n <= 0) return "-";
    var s: []const u8 = buf[0..@intCast(n)];
    s = std.mem.trim(u8, s, " \n");
    if (s.len == 0 or s.len > out.len) return "-";
    for (s) |ch| if (!std.ascii.isDigit(ch)) return "-";
    @memcpy(out[0..s.len], s);
    return out[0..s.len];
}

fn closeInheritedFds() void {
    if (builtin.os.tag != .linux) return;
    const linux = std.os.linux;
    const rc = linux.syscall3(.close_range, 3, std.math.maxInt(u32), 0);
    if (linux.errno(rc) != .SUCCESS) {
        var fd: c.fd_t = 3;
        while (fd < 1024) : (fd += 1) _ = c.close(fd);
    }
}

fn dropPrivileges() bool {
    if (builtin.os.tag != .linux) return true;
    const linux = std.os.linux;
    var hdr = linux.cap_user_header_t{ .version = 0x20080522, .pid = 0 };
    const data = [2]linux.cap_user_data_t{ .{ .effective = 0, .permitted = 0, .inheritable = 0 }, .{ .effective = 0, .permitted = 0, .inheritable = 0 } };
    _ = linux.capset(&hdr, &data[0]);
    _ = linux.prctl(@intFromEnum(linux.PR.SET_NO_NEW_PRIVS), 1, 0, 0, 0);
    // The kernel clears pdeath_signal on execve of a setcap binary, so set it
    // here after execve; exit immediately if the parent already died.
    _ = linux.prctl(@intFromEnum(linux.PR.SET_PDEATHSIG), @intFromEnum(linux.SIG.TERM), 0, 0, 0);
    return linux.getppid() != 1;
}

fn emit(line: []const u8) bool {
    var off: usize = 0;
    while (off < line.len) {
        const n = c.write(1, line[off..].ptr, line.len - off);
        if (n <= 0) return false;
        off += @intCast(n);
    }
    return true;
}

pub fn main() void {
    if (comptime builtin.os.tag != .linux) return;
    closeInheritedFds();
    var fds: [zones.len]c.fd_t = undefined;
    for (zones, &fds) |p, *fd| fd.* = c.open(p, .{ .ACCMODE = .RDONLY, .CLOEXEC = true });
    if (!dropPrivileges()) return;

    var line: [128]u8 = undefined;
    var a: [24]u8 = undefined;
    var b: [24]u8 = undefined;
    var m1: [24]u8 = undefined;
    var m2: [24]u8 = undefined;
    {
        const pkg = readNum(fds[0], &a);
        const s = std.fmt.bufPrint(&line, "{s}\n", .{pkg}) catch return;
        if (!emit(s)) return;
    }
    var in: [256]u8 = undefined;
    var have: usize = 0;
    while (true) {
        const n = c.read(0, in[have..].ptr, in.len - have);
        if (n <= 0) return;
        have += @intCast(n);
        while (std.mem.indexOfScalar(u8, in[0..have], '\n')) |nl| {
            const req = std.mem.trim(u8, in[0..nl], " \r");
            const s = if (std.mem.eql(u8, req, "z"))
                std.fmt.bufPrint(&line, "{s} {s} {s} {s}\n", .{ readNum(fds[0], &a), readNum(fds[1], &b), readNum(fds[2], &m1), readNum(fds[3], &m2) }) catch return
            else
                std.fmt.bufPrint(&line, "{s}\n", .{readNum(fds[0], &a)}) catch return;
            if (!emit(s)) return;
            std.mem.copyForwards(u8, in[0..], in[nl + 1 .. have]);
            have -= nl + 1;
        }
        if (have == in.len) have = 0; // overlong line: discard
    }
}
