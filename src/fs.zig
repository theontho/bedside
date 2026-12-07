//! Filesystem space: `fs.<label>.used` and `fs.<label>.size` in MiB, where
//! used = size - available-to-users (so used + free = size, as `df` users
//! expect on btrfs, ZFS and APFS where "free" is shared).
//!
//! Only local, persistent filesystems at least 1 GiB in size are listed, and
//! each device (Linux), ZFS pool or APFS container (macOS) appears once, under
//! its shortest mount point. Labels: "/" -> "root", otherwise the last path
//! component (sanitised); a ZFS pool is labelled with the pool name.
//!
//! The mount table and statfs are refreshed every 30 s; between refreshes the
//! cached values are written every sample so live views always have them.
const std = @import("std");
const builtin = @import("builtin");
const sys = @import("sys.zig");
const series = @import("series.zig");
const codec = @import("codec.zig");
const c = sys.c;

const Registry = series.Registry;
const Sample = series.Sample;

pub const max_fs = 16;
const refresh_ns = 30 * std.time.ns_per_s;
const min_size: u64 = 1 << 30;

const Str = struct {
    buf: [96]u8 = undefined,
    len: usize = 0,
    fn set(n: *Str, s: []const u8) void {
        const l = @min(s.len, n.buf.len);
        @memcpy(n.buf[0..l], s[0..l]);
        n.len = l;
    }
    fn get(n: *const Str) []const u8 {
        return n.buf[0..n.len];
    }
};

const Entry = struct {
    label: Str = .{},
    mount: Str = .{},
    key: Str = .{}, // device / pool / container identity
    devs: Str = .{}, // underlying block devices (Linux), comma-separated
    used_id: u32 = 0,
    size_id: u32 = 0,
    used_mib: ?i64 = null,
    size_mib: ?i64 = null,
    seen: bool = false,
};

/// One mounted filesystem as listed by the OS.
const Mnt = struct {
    key: []const u8,
    mount: []const u8,
    zfs_pool: ?[]const u8 = null,
    size: u64,
    avail: u64,
    used: u64, // size - free (for ZFS summing)
};

pub const Fs = struct {
    entries: [max_fs]Entry = undefined,
    n: usize = 0,
    last_ns: u64 = 0,

    /// Refresh if due, then write the cached values into the sample.
    pub fn sample(f: *Fs, reg: *Registry, s: *Sample, now_ns: u64) void {
        if (f.last_ns == 0 or now_ns - f.last_ns >= refresh_ns) {
            f.last_ns = now_ns;
            f.refresh(reg) catch {};
        }
        for (f.entries[0..f.n]) |e| {
            if (!e.seen) continue;
            if (e.used_mib) |v| s.set(e.used_id, v);
            if (e.size_mib) |v| s.set(e.size_id, v);
        }
    }

    /// `fs.<label>=<mount point>` lines for the host description.
    pub fn info(f: *Fs, out: *codec.Buf) !void {
        var tmp: [256]u8 = undefined;
        for (f.entries[0..f.n]) |e| {
            if (!e.seen) continue;
            try out.bytes(try std.fmt.bufPrint(&tmp, "fs.{s}={s}\n", .{ e.label.get(), e.mount.get() }));
            if (e.devs.len > 0) try out.bytes(try std.fmt.bufPrint(&tmp, "fs.{s}.dev={s}\n", .{ e.label.get(), e.devs.get() }));
        }
    }

    fn refresh(f: *Fs, reg: *Registry) !void {
        for (f.entries[0..f.n]) |*e| e.seen = false;
        var raw: [64]Mnt = undefined;
        var store: [64 * 2][96]u8 = undefined;
        const mnts = list(&raw, &store);
        // group: first by key; ZFS datasets of one pool share the pool's space.
        var i: usize = 0;
        while (i < mnts.len) : (i += 1) {
            const m = mnts[i];
            var done = false;
            for (mnts[0..i]) |p| if (std.mem.eql(u8, p.key, m.key)) {
                done = true;
            };
            if (done) continue;
            var size = m.size;
            var avail = m.avail;
            var mount = m.mount;
            if (m.zfs_pool != null) {
                // pool: size = avail + sum of used over its mounted datasets
                var used: u64 = 0;
                avail = std.math.maxInt(u64);
                for (mnts[i..]) |o| if (std.mem.eql(u8, o.key, m.key)) {
                    used += o.used;
                    avail = @min(avail, o.avail);
                    if (o.mount.len < mount.len) mount = o.mount;
                };
                size = used + avail;
            } else {
                for (mnts[i..]) |o| if (std.mem.eql(u8, o.key, m.key) and o.mount.len < mount.len) {
                    mount = o.mount;
                };
            }
            if (size < min_size) continue;
            var lb: [64]u8 = undefined;
            const label = if (m.zfs_pool) |pool| sanitize(&lb, pool) else labelFor(&lb, mount);
            const e = f.find(m.key) orelse blk: {
                if (f.n == max_fs) continue;
                const e = &f.entries[f.n];
                e.* = .{};
                e.key.set(m.key);
                e.label.set(label);
                e.used_id = try reg.addFmt(1, "fs.{s}.used", .{label});
                e.size_id = try reg.addFmt(1, "fs.{s}.size", .{label});
                if (comptime sys.is_linux) linuxDevs(m.key, m.zfs_pool != null, &e.devs);
                f.n += 1;
                break :blk e;
            };
            e.mount.set(mount);
            e.seen = true;
            e.size_mib = @intCast(size >> 20);
            e.used_mib = @intCast((size -| avail) >> 20);
        }
    }

    fn find(f: *Fs, key: []const u8) ?*Entry {
        for (f.entries[0..f.n]) |*e| if (std.mem.eql(u8, e.key.get(), key)) return e;
        return null;
    }
};

fn labelFor(buf: []u8, mount: []const u8) []const u8 {
    if (std.mem.eql(u8, mount, "/")) return "root";
    const base = if (std.mem.lastIndexOfScalar(u8, mount, '/')) |i| mount[i + 1 ..] else mount;
    return sanitize(buf, base);
}

fn sanitize(buf: []u8, s: []const u8) []const u8 {
    var n: usize = 0;
    for (s) |ch| {
        if (n == buf.len) break;
        buf[n] = if (std.ascii.isAlphanumeric(ch) or ch == '-' or ch == '_') ch else '_';
        n += 1;
    }
    return if (n == 0) "fs" else buf[0..n];
}

fn keep(store: *[96]u8, s: []const u8) []const u8 {
    const l = @min(s.len, store.len);
    @memcpy(store[0..l], s[0..l]);
    return store[0..l];
}

// ------------------------------------------------------------------ Linux

const linux_types = [_][]const u8{
    "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs", "reiserfs",
};

const LinuxStatfs = extern struct {
    f_type: i64,
    f_bsize: i64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [2]i32,
    f_namelen: i64,
    f_frsize: i64,
    f_flags: i64,
    f_spare: [4]i64,
};

/// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
fn unescape(buf: []u8, s: []const u8) []const u8 {
    var n: usize = 0;
    var i: usize = 0;
    while (i < s.len and n < buf.len) {
        if (s[i] == '\\' and i + 3 < s.len) {
            if (std.fmt.parseInt(u8, s[i + 1 .. i + 4], 8)) |v| {
                buf[n] = v;
                n += 1;
                i += 4;
                continue;
            } else |_| {}
        }
        buf[n] = s[i];
        n += 1;
        i += 1;
    }
    return buf[0..n];
}

fn listLinux(out: []Mnt, store: [][96]u8) []Mnt {
    var tb: [65536]u8 = undefined;
    const fd = sys.openRead("/proc/self/mounts") catch return out[0..0];
    defer sys.close(fd);
    const text = sys.preadAll(fd, &tb) catch return out[0..0];
    var n: usize = 0;
    var lines = std.mem.splitScalar(u8, text, '\n');
    while (lines.next()) |line| {
        if (n == out.len) break;
        var it = std.mem.tokenizeScalar(u8, line, ' ');
        const dev = it.next() orelse continue;
        const mnt_esc = it.next() orelse continue;
        const ty = it.next() orelse continue;
        if (std.mem.eql(u8, mnt_esc, "/boot") or std.mem.eql(u8, mnt_esc, "/efi") or std.mem.startsWith(u8, mnt_esc, "/boot/")) continue;
        var ok = false;
        for (linux_types) |t| if (std.mem.eql(u8, t, ty)) {
            ok = true;
        };
        if (!ok) continue;
        var mb: [256]u8 = undefined;
        const mnt = unescape(&mb, mnt_esc);
        var pb: [260]u8 = undefined;
        const path = sys.z(&pb, mnt) catch continue;
        var st: LinuxStatfs = undefined;
        const rc = std.os.linux.syscall2(.statfs, @intFromPtr(path.ptr), @intFromPtr(&st));
        if (@as(isize, @bitCast(rc)) < 0) continue;
        const bs: u64 = @intCast(if (st.f_frsize > 0) st.f_frsize else st.f_bsize);
        const is_zfs = std.mem.eql(u8, ty, "zfs");
        const pool = if (is_zfs) (if (std.mem.indexOfScalar(u8, dev, '/')) |k| dev[0..k] else dev) else dev;
        const key = keep(&store[2 * n], if (is_zfs) pool else dev);
        out[n] = .{
            .key = key,
            .mount = keep(&store[2 * n + 1], mnt),
            .zfs_pool = if (is_zfs) key else null,
            .size = st.f_blocks * bs,
            .avail = st.f_bavail * bs,
            .used = (st.f_blocks -| st.f_bfree) * bs,
        };
        n += 1;
    }
    return out[0..n];
}

/// Block devices (as in the `d.<d>` series) under a filesystem: partitions
/// map to their disk, device-mapper/md devices to their slaves, and a ZFS
/// pool to the disks whose udev record says zfs_member with the pool label.
fn linuxDevs(key: []const u8, is_zfs: bool, out: *Str) void {
    out.len = 0;
    if (is_zfs) {
        var it = sys.DirIter.open("/sys/class/block") orelse return;
        defer it.close();
        while (it.next()) |name| {
            var pb: [256]u8 = undefined;
            var db: [32]u8 = undefined;
            const dev = sys.readSmall(sys.fmtz(&pb, "/sys/class/block/{s}/dev", .{name}) catch continue, &db) orelse continue;
            var ub: [4096]u8 = undefined;
            const fd = sys.openRead(sys.fmtz(&pb, "/run/udev/data/b{s}", .{std.mem.trim(u8, dev, " \n")}) catch continue) catch continue;
            defer sys.close(fd);
            const text = sys.preadAll(fd, &ub) catch continue;
            if (std.mem.indexOf(u8, text, "E:ID_FS_TYPE=zfs_member\n") == null) continue;
            var lb: [128]u8 = undefined;
            const want = std.fmt.bufPrint(&lb, "E:ID_FS_LABEL={s}\n", .{key}) catch continue;
            if (std.mem.indexOf(u8, text, want) == null) continue;
            addDisk(out, name);
        }
        return;
    }
    if (!std.mem.startsWith(u8, key, "/dev/")) return;
    var kb: [256]u8 = undefined;
    var rb: [4096]u8 = undefined;
    const real = c.realpath(sys.z(&kb, key) catch return, &rb) orelse return;
    const rs = std.mem.sliceTo(real, 0);
    leaves(out, rs[(std.mem.lastIndexOfScalar(u8, rs, '/') orelse 0) + 1 ..], 0);
}

fn leaves(out: *Str, name: []const u8, depth: usize) void {
    if (depth > 4) return;
    var pb: [256]u8 = undefined;
    var it = sys.DirIter.open(std.fmt.bufPrint(&pb, "/sys/class/block/{s}/slaves", .{name}) catch return);
    var any = false;
    if (it) |*d| {
        defer d.close();
        while (d.next()) |sl| {
            any = true;
            var nb: [64]u8 = undefined;
            const n = std.fmt.bufPrint(&nb, "{s}", .{sl}) catch continue;
            leaves(out, n, depth + 1);
        }
    }
    if (!any) addDisk(out, name);
}

/// Append the whole disk of block device `name` (a partition's parent).
fn addDisk(out: *Str, name: []const u8) void {
    var pb: [256]u8 = undefined;
    var disk = name;
    var lb: [512]u8 = undefined;
    if (sys.exists(sys.fmtz(&pb, "/sys/class/block/{s}/partition", .{name}) catch return)) {
        const n = c.readlink(sys.fmtz(&pb, "/sys/class/block/{s}", .{name}) catch return, &lb, lb.len);
        if (n > 0) {
            const t = lb[0..@intCast(n)];
            const last = std.mem.lastIndexOfScalar(u8, t, '/') orelse return;
            const prev = std.mem.lastIndexOfScalar(u8, t[0..last], '/') orelse return;
            disk = t[prev + 1 .. last];
        }
    }
    var it = std.mem.splitScalar(u8, out.get(), ',');
    while (it.next()) |x| if (std.mem.eql(u8, x, disk)) return;
    var tmp: [96]u8 = undefined;
    const s = if (out.len == 0) std.fmt.bufPrint(&tmp, "{s}", .{disk}) catch return else std.fmt.bufPrint(&tmp, "{s},{s}", .{ out.get(), disk }) catch return;
    out.set(s);
}

// ------------------------------------------------------------------ macOS

const MacStatfs = extern struct {
    f_bsize: u32,
    f_iosize: i32,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [2]i32,
    f_owner: u32,
    f_type: u32,
    f_flags: u32,
    f_fssubtype: u32,
    f_fstypename: [16]u8,
    f_mntonname: [1024]u8,
    f_mntfromname: [1024]u8,
    f_flags_ext: u32,
    f_reserved: [7]u32,
};

const MNT_RDONLY: u32 = 0x1;
const MNT_LOCAL: u32 = 0x1000;
const MNT_DONTBROWSE: u32 = 0x100000;
const MNT_NOWAIT: c_int = 2;

const getfsstat = if (builtin.os.tag == .macos) @extern(*const fn (?[*]MacStatfs, c_int, c_int) callconv(.c) c_int, .{
    .name = if (builtin.cpu.arch == .x86_64) "getfsstat$INODE64" else "getfsstat",
}) else undefined;

fn listMac(out: []Mnt, store: [][96]u8) []Mnt {
    var buf: [48]MacStatfs = undefined;
    const cnt = getfsstat(&buf, @intCast(@sizeOf(@TypeOf(buf))), MNT_NOWAIT);
    if (cnt <= 0) return out[0..0];
    var n: usize = 0;
    for (buf[0..@intCast(cnt)]) |*st| {
        if (n == out.len) break;
        if (st.f_flags & MNT_LOCAL == 0) continue;
        const mnt = std.mem.sliceTo(&st.f_mntonname, 0);
        const from = std.mem.sliceTo(&st.f_mntfromname, 0);
        const ty = std.mem.sliceTo(&st.f_fstypename, 0);
        if (std.mem.eql(u8, ty, "devfs") or std.mem.eql(u8, ty, "autofs")) continue;
        // the sealed system volume and its siblings live under /System/Volumes;
        // "/" stands for the whole boot container.
        if (std.mem.startsWith(u8, mnt, "/System/Volumes/")) continue;
        if (st.f_flags & MNT_DONTBROWSE != 0 and !std.mem.eql(u8, mnt, "/")) continue;
        if (!std.mem.startsWith(u8, from, "/dev/disk")) continue;
        // APFS container identity: /dev/diskNsM[sK] -> diskN
        const dn = from[5..];
        var e: usize = 4;
        while (e < dn.len and std.ascii.isDigit(dn[e])) e += 1;
        const key = if (std.mem.eql(u8, ty, "apfs")) dn[0..e] else dn;
        const bs: u64 = st.f_bsize;
        out[n] = .{
            .key = keep(&store[2 * n], key),
            .mount = keep(&store[2 * n + 1], mnt),
            .size = st.f_blocks * bs,
            .avail = st.f_bavail * bs,
            .used = (st.f_blocks -| st.f_bfree) * bs,
        };
        n += 1;
    }
    return out[0..n];
}

fn list(out: []Mnt, store: [][96]u8) []Mnt {
    if (comptime sys.is_linux) return listLinux(out, store);
    if (comptime sys.is_macos) return listMac(out, store);
    return out[0..0];
}

test "labels" {
    var b: [64]u8 = undefined;
    try std.testing.expectEqualStrings("root", labelFor(&b, "/"));
    try std.testing.expectEqualStrings("models", labelFor(&b, "/mnt/models"));
    try std.testing.expectEqualStrings("My_Disk", labelFor(&b, "/Volumes/My Disk"));
    var u: [64]u8 = undefined;
    try std.testing.expectEqualStrings("/mnt/a b", unescape(&u, "/mnt/a\\040b"));
}
