//! Filesystem space: `fs.<label>.used` and `fs.<label>.size` in MiB, where
//! used = size - available-to-users (so used + free = size, as `df` users
//! expect on btrfs, ZFS and APFS where "free" is shared).
//!
//! Only local, persistent filesystems at least 1 GiB in size are listed, and
//! each device (Linux), ZFS pool or APFS container (macOS) appears once, under
//! its shortest mount point. Labels: "/" -> "root", otherwise the last path
//! component (sanitised); a ZFS pool is labelled with the pool name. When two
//! filesystems would share a label (/mnt/a/data and /mnt/b/data), both take
//! more of their path ("a-data", "b-data"); a label, once given to a
//! filesystem, is kept while the daemon runs.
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

pub const max_fs = 32;
/// Longest mount path kept (PATH_MAX on macOS; longer Linux paths are cut).
const path_max = 1024;
const refresh_ns = 30 * std.time.ns_per_s;
const min_size: u64 = 1 << 30;

const Str = struct {
    buf: [path_max]u8 = undefined,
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
        var tmp: [path_max + 128]u8 = undefined;
        for (f.entries[0..f.n]) |e| {
            if (!e.seen) continue;
            try out.bytes(try std.fmt.bufPrint(&tmp, "fs.{s}={s}\n", .{ e.label.get(), e.mount.get() }));
            if (e.devs.len > 0) try out.bytes(try std.fmt.bufPrint(&tmp, "fs.{s}.dev={s}\n", .{ e.label.get(), e.devs.get() }));
        }
    }

    fn refresh(f: *Fs, reg: *Registry) !void {
        for (f.entries[0..f.n]) |*e| e.seen = false;
        const gpa = std.heap.c_allocator;
        const raw = try gpa.alloc(Mnt, max_mounts);
        defer gpa.free(raw);
        const store = try gpa.alloc([path_max]u8, max_mounts * 2);
        defer gpa.free(store);
        const mnts = list(raw, store);
        // the filesystems this refresh will list (one per key) and their
        // labels, made unique among themselves before any is registered
        var picks: [max_fs]Pick = undefined;
        const np = pickAll(mnts, &picks);
        for (picks[0..np]) |pk| {
            const e = f.find(pk.key) orelse blk: {
                if (f.n == max_fs) continue;
                // a label taken by an earlier filesystem (one that went away
                // or was relabelled) gets a numeric suffix
                var lb2: [80]u8 = undefined;
                var label = pk.label.get();
                var k: usize = 2;
                while (f.labelUsed(label)) : (k += 1) label = std.fmt.bufPrint(&lb2, "{s}-{d}", .{ pk.label.get(), k }) catch break;
                const e = &f.entries[f.n];
                e.* = .{};
                e.key.set(pk.key);
                e.label.set(label);
                e.used_id = try reg.addFmt(1, "fs.{s}.used", .{label});
                e.size_id = try reg.addFmt(1, "fs.{s}.size", .{label});
                if (comptime sys.is_linux) linuxDevs(pk.key, pk.zfs, &e.devs);
                f.n += 1;
                break :blk e;
            };
            e.mount.set(pk.mount);
            e.seen = true;
            e.size_mib = @intCast(pk.size >> 20);
            e.used_mib = @intCast((pk.size -| pk.avail) >> 20);
        }
    }

    fn labelUsed(f: *Fs, label: []const u8) bool {
        for (f.entries[0..f.n]) |*e| if (std.mem.eql(u8, e.label.get(), label)) return true;
        return false;
    }

    fn find(f: *Fs, key: []const u8) ?*Entry {
        for (f.entries[0..f.n]) |*e| if (std.mem.eql(u8, e.key.get(), key)) return e;
        return null;
    }
};

const max_mounts = 512;

const Pick = struct {
    key: []const u8,
    mount: []const u8,
    zfs: bool,
    size: u64,
    avail: u64,
    label: Lbl = .{},
};
const Lbl = struct {
    buf: [80]u8 = undefined,
    len: usize = 0,
    fn get(l: *const Lbl) []const u8 {
        return l.buf[0..l.len];
    }
    fn set(l: *Lbl, s: []const u8) void {
        const n = @min(s.len, l.buf.len);
        @memcpy(l.buf[0..n], s[0..n]);
        l.len = n;
    }
};

/// One pick per key (device, ZFS pool, APFS container): its size, its
/// shortest mount, and a label unique among the picks.
fn pickAll(mnts: []const Mnt, out: []Pick) usize {
    var n: usize = 0;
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
        if (size < min_size or n == out.len) continue;
        out[n] = .{ .key = m.key, .mount = mount, .zfs = m.zfs_pool != null, .size = size, .avail = avail };
        var lb: [80]u8 = undefined;
        out[n].label.set(if (m.zfs_pool) |pool| sanitize(&lb, pool) else labelFor(&lb, mount, 1));
        n += 1;
    }
    uniqueLabels(out[0..n]);
    return n;
}

/// Picks sharing a label take one more path component each round
/// ("data" -> "a-data"), up to the whole path; any left equal get "-2"...
fn uniqueLabels(ps: []Pick) void {
    var depth: usize = 2;
    while (depth <= 16) : (depth += 1) {
        // find every clashing pick first, then lengthen them together
        var hit: [max_fs]bool = @splat(false);
        var clash = false;
        for (ps, 0..) |p, i| {
            for (ps, 0..) |q, j| if (i != j and std.mem.eql(u8, p.label.get(), q.label.get())) {
                hit[i] = !p.zfs;
                clash = clash or hit[i];
            };
        }
        if (!clash) return;
        for (ps, 0..) |*p, i| if (hit[i]) {
            var lb: [80]u8 = undefined;
            p.label.set(labelFor(&lb, p.mount, depth));
        };
    }
    for (ps, 0..) |*p, i| {
        var k: usize = 2;
        for (ps[0..i]) |q| if (std.mem.eql(u8, p.label.get(), q.label.get())) {
            var lb: [80]u8 = undefined;
            p.label.set(std.fmt.bufPrint(&lb, "{s}-{d}", .{ p.label.get(), k }) catch p.label.get());
            k += 1;
        };
    }
}

/// The last `parts` path components joined with '-', sanitised; "/" is root.
fn labelFor(buf: []u8, mount: []const u8, parts: usize) []const u8 {
    if (std.mem.eql(u8, mount, "/")) return "root";
    const trimmed = std.mem.trimEnd(u8, mount, "/");
    var start = trimmed.len;
    var k: usize = 0;
    while (k < parts and start > 0) : (k += 1) {
        start = if (std.mem.lastIndexOfScalar(u8, trimmed[0..start], '/')) |i| i else 0;
        if (k + 1 < parts and start > 0) continue;
    }
    var rest = std.mem.trimStart(u8, trimmed[start..], "/");
    var tb: [80]u8 = undefined;
    var n: usize = 0;
    while (rest.len > 0 and n < tb.len) {
        const e = std.mem.indexOfScalar(u8, rest, '/') orelse rest.len;
        if (n > 0 and n < tb.len) {
            tb[n] = '-';
            n += 1;
        }
        const l = @min(e, tb.len - n);
        @memcpy(tb[n..][0..l], rest[0..l]);
        n += l;
        rest = if (e < rest.len) rest[e + 1 ..] else rest[rest.len..];
    }
    return sanitize(buf, tb[0..n]);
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

fn keep(store: *[path_max]u8, s: []const u8) []const u8 {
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

fn listLinux(out: []Mnt, store: [][path_max]u8) []Mnt {
    // the mount table can be large (containers, snaps): read it whole
    const gpa = std.heap.c_allocator;
    var cap: usize = 256 * 1024;
    var tb = gpa.alloc(u8, cap) catch return out[0..0];
    defer gpa.free(tb);
    var text: []const u8 = undefined;
    while (true) {
        const fd = sys.openRead("/proc/self/mounts") catch return out[0..0];
        defer sys.close(fd);
        text = sys.preadAll(fd, tb) catch return out[0..0];
        if (text.len < tb.len or cap >= 64 << 20) break;
        cap *= 4;
        gpa.free(tb);
        tb = gpa.alloc(u8, cap) catch return out[0..0];
    }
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
        var mb: [path_max]u8 = undefined;
        const mnt = unescape(&mb, mnt_esc);
        var pb: [path_max + 4]u8 = undefined;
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

fn listMac(out: []Mnt, store: [][path_max]u8) []Mnt {
    // as many entries as are mounted (getfsstat with no buffer counts them)
    const want = getfsstat(null, 0, MNT_NOWAIT);
    if (want <= 0) return out[0..0];
    const gpa = std.heap.c_allocator;
    const buf = gpa.alloc(MacStatfs, @as(usize, @intCast(want)) + 16) catch return out[0..0];
    defer gpa.free(buf);
    const cnt = getfsstat(buf.ptr, @intCast(buf.len * @sizeOf(MacStatfs)), MNT_NOWAIT);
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

fn list(out: []Mnt, store: [][path_max]u8) []Mnt {
    if (comptime sys.is_linux) return listLinux(out, store);
    if (comptime sys.is_macos) return listMac(out, store);
    return out[0..0];
}

test "labels" {
    var b: [64]u8 = undefined;
    try std.testing.expectEqualStrings("root", labelFor(&b, "/", 1));
    try std.testing.expectEqualStrings("models", labelFor(&b, "/mnt/models", 1));
    try std.testing.expectEqualStrings("My_Disk", labelFor(&b, "/Volumes/My Disk", 1));
    try std.testing.expectEqualStrings("a-data", labelFor(&b, "/mnt/a/data", 2));
    try std.testing.expectEqualStrings("mnt-a-data", labelFor(&b, "/mnt/a/data", 5));
    var u: [64]u8 = undefined;
    try std.testing.expectEqualStrings("/mnt/a b", unescape(&u, "/mnt/a\\040b"));
}

test "same last component gets distinct labels" {
    const mnts = [_]Mnt{
        .{ .key = "/dev/sda1", .mount = "/mnt/a/data", .size = 2 << 30, .avail = 1 << 30, .used = 1 << 30 },
        .{ .key = "/dev/sdb1", .mount = "/mnt/b/data", .size = 2 << 30, .avail = 1 << 30, .used = 1 << 30 },
        .{ .key = "/dev/sdc1", .mount = "/srv/models", .size = 2 << 30, .avail = 1 << 30, .used = 1 << 30 },
        .{ .key = "/dev/sdd1", .mount = "/x/data", .size = 2 << 30, .avail = 1 << 30, .used = 1 << 30 },
        .{ .key = "/dev/sde1", .mount = "/y/data", .size = 2 << 30, .avail = 1 << 30, .used = 1 << 30 },
    };
    var picks: [8]Pick = undefined;
    const n = pickAll(&mnts, &picks);
    try std.testing.expectEqual(@as(usize, 5), n);
    try std.testing.expectEqualStrings("a-data", picks[0].label.get());
    try std.testing.expectEqualStrings("b-data", picks[1].label.get());
    try std.testing.expectEqualStrings("models", picks[2].label.get());
    try std.testing.expectEqualStrings("x-data", picks[3].label.get());
    try std.testing.expectEqualStrings("y-data", picks[4].label.get());
}

test "mount paths longer than the old 96-byte cap are kept" {
    var e: Entry = .{};
    const long = "/Volumes/" ++ @as([200]u8, @splat('a'));
    e.mount.set(long);
    try std.testing.expectEqualStrings(long, e.mount.get());
}
