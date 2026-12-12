//! Sensor list for the sensors panel: every temperature, fan, voltage,
//! current and power reading the host exposes, grouped, plus battery
//! details. Read on demand (an `n` request) and throttled; a few readings
//! are also stored as series by the collectors (temperatures, fans and
//! battery power; see docs/PROTOCOL.md). The text format is in
//! docs/PROTOCOL.md (`n` / `N`).
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const c = sys.c;
const Allocator = std.mem.Allocator;

/// Group order for display. Unknown groups sort last.
pub const groups = [_][]const u8{ "cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage", "current" };

pub fn groupRank(g: []const u8) usize {
    for (groups, 0..) |x, i| if (std.mem.eql(u8, x, g)) return i;
    return groups.len;
}

pub const Entry = struct {
    group: []const u8 = "",
    label: []const u8 = "",
    unit: []const u8 = "", // C rpm V A W % mAh min cycles, or "" (count or text)
    value: ?f64 = null,
    /// upper bound for a meter: fan max rpm, critical temperature, design capacity
    max: ?f64 = null,
    /// non-numeric value (battery state)
    text: []const u8 = "",
};

fn field(out: *codec.Buf, s: []const u8) !void {
    for (s) |ch| try out.byte(if (ch == '\t' or ch == '\n' or ch == '\r') ' ' else ch);
}

fn fmtVal(buf: []u8, unit: []const u8, v: f64) []const u8 {
    const eql = std.mem.eql;
    if (eql(u8, unit, "V") or eql(u8, unit, "A")) return std.fmt.bufPrint(buf, "{d:.3}", .{v}) catch "-";
    if (eql(u8, unit, "W") or eql(u8, unit, "C")) return std.fmt.bufPrint(buf, "{d:.2}", .{v}) catch "-";
    return std.fmt.bufPrint(buf, "{d:.0}", .{v}) catch "-";
}

/// group TAB label TAB unit TAB value [TAB max]
pub fn writeRow(out: *codec.Buf, group: []const u8, label: []const u8, unit: []const u8, value: ?f64, max: ?f64) !void {
    var b: [48]u8 = undefined;
    const v = value orelse return;
    if (!std.math.isFinite(v)) return;
    try field(out, group);
    try out.byte('\t');
    try field(out, label);
    try out.byte('\t');
    try field(out, unit);
    try out.byte('\t');
    try out.bytes(fmtVal(&b, unit, v));
    if (max) |m| if (std.math.isFinite(m) and m > 0) {
        try out.byte('\t');
        try out.bytes(fmtVal(&b, unit, m));
    };
    try out.byte('\n');
}

/// A text value (unit empty): "battery TAB State TAB TAB charging".
pub fn writeText(out: *codec.Buf, group: []const u8, label: []const u8, text: []const u8) !void {
    try field(out, group);
    try out.byte('\t');
    try field(out, label);
    try out.bytes("\t\t");
    try field(out, text);
    try out.byte('\n');
}

/// Parse an `N` payload: `key=value` header lines up to an empty line, then
/// rows. Slices point into `text`.
pub fn parse(text: []const u8, rows: []Entry) usize {
    var it = std.mem.splitScalar(u8, text, '\n');
    while (it.next()) |line| if (line.len == 0) break;
    var n: usize = 0;
    while (it.next()) |line| {
        if (n == rows.len) break;
        if (line.len == 0) continue;
        var f = std.mem.splitScalar(u8, line, '\t');
        var e = Entry{ .group = f.next() orelse continue, .label = f.next() orelse continue, .unit = f.next() orelse continue };
        const v = f.next() orelse continue;
        e.value = blk: {
            const x = std.fmt.parseFloat(f64, v) catch break :blk null;
            break :blk if (std.math.isFinite(x)) x else null;
        };
        if (e.value == null) e.text = v;
        if (f.next()) |m| e.max = std.fmt.parseFloat(f64, m) catch null;
        rows[n] = e;
        n += 1;
    }
    return n;
}

// ---------------------------------------------------------------- battery

/// Battery details (macOS AppleSmartBattery, Linux power_supply).
pub const Battery = struct {
    pct: ?f64 = null,
    state: []const u8 = "", // charging, discharging, full, not charging, on AC
    cycles: ?f64 = null,
    design_cycles: ?f64 = null,
    health: ?f64 = null, // % of design capacity
    full_mah: ?f64 = null,
    design_mah: ?f64 = null,
    full_wh: ?f64 = null,
    design_wh: ?f64 = null,
    watts: ?f64 = null, // + charging, - discharging
    volts: ?f64 = null,
    amps: ?f64 = null,
    temp: ?f64 = null,
    minutes: ?f64 = null, // to empty (discharging) or to full (charging)
    adapter_w: ?f64 = null,

    pub fn write(b: *const Battery, out: *codec.Buf) !void {
        const g = "battery";
        try writeRow(out, g, "Charge", "%", b.pct, 100);
        if (b.state.len > 0) try writeText(out, g, "State", b.state);
        try writeRow(out, g, "Health", "%", b.health, 100);
        try writeRow(out, g, "Cycles", "cycles", b.cycles, b.design_cycles);
        try writeRow(out, g, "Full charge", "mAh", b.full_mah, b.design_mah);
        try writeRow(out, g, "Full charge", "Wh", b.full_wh, b.design_wh);
        try writeRow(out, g, "Power", "W", b.watts, null);
        try writeRow(out, g, "Voltage", "V", b.volts, null);
        try writeRow(out, g, "Current", "A", b.amps, null);
        try writeRow(out, g, "Temperature", "C", b.temp, null);
        try writeRow(out, g, if (b.watts != null and b.watts.? > 0) "Time to full" else "Time left", "min", b.minutes, null);
        try writeRow(out, g, "Adapter", "W", b.adapter_w, null);
    }
};

/// Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines).
pub fn parseUevent(text: []const u8) Battery {
    var b = Battery{};
    var st: []const u8 = "";
    var en_now: ?f64 = null;
    var ch_now: ?f64 = null;
    var cur: ?f64 = null;
    var pw: ?f64 = null;
    var it = std.mem.splitScalar(u8, text, '\n');
    while (it.next()) |line| {
        const eq = std.mem.indexOfScalar(u8, line, '=') orelse continue;
        if (!std.mem.startsWith(u8, line, "POWER_SUPPLY_")) continue;
        const k = line["POWER_SUPPLY_".len..eq];
        const v = line[eq + 1 ..];
        const x: ?f64 = std.fmt.parseFloat(f64, v) catch null;
        const eql = std.mem.eql;
        if (eql(u8, k, "STATUS")) st = v else if (eql(u8, k, "CAPACITY")) b.pct = x else if (eql(u8, k, "CYCLE_COUNT")) b.cycles = x else if (eql(u8, k, "ENERGY_FULL")) b.full_wh = if (x) |y| y / 1e6 else null else if (eql(u8, k, "ENERGY_FULL_DESIGN")) b.design_wh = if (x) |y| y / 1e6 else null else if (eql(u8, k, "ENERGY_NOW")) en_now = if (x) |y| y / 1e6 else null else if (eql(u8, k, "CHARGE_FULL")) b.full_mah = if (x) |y| y / 1e3 else null else if (eql(u8, k, "CHARGE_FULL_DESIGN")) b.design_mah = if (x) |y| y / 1e3 else null else if (eql(u8, k, "CHARGE_NOW")) ch_now = if (x) |y| y / 1e3 else null else if (eql(u8, k, "POWER_NOW")) pw = if (x) |y| y / 1e6 else null else if (eql(u8, k, "CURRENT_NOW")) cur = if (x) |y| y / 1e6 else null else if (eql(u8, k, "VOLTAGE_NOW")) b.volts = if (x) |y| y / 1e6 else null else if (eql(u8, k, "TEMP")) b.temp = if (x) |y| y / 10 else null;
    }
    const eql = std.mem.eql;
    b.state = if (eql(u8, st, "Charging")) "charging" else if (eql(u8, st, "Discharging")) "discharging" else if (eql(u8, st, "Full")) "full" else if (eql(u8, st, "Not charging")) "not charging" else "";
    const sign: f64 = if (eql(u8, b.state, "discharging")) -1 else 1;
    if (pw == null) if (cur) |a| if (b.volts) |v| {
        pw = a * v;
    };
    if (pw) |p| b.watts = sign * @abs(p);
    if (cur) |a| b.amps = sign * @abs(a);
    if (b.full_wh != null and b.design_wh != null and b.design_wh.? > 0) b.health = 100 * b.full_wh.? / b.design_wh.? else if (b.full_mah != null and b.design_mah != null and b.design_mah.? > 0) b.health = 100 * b.full_mah.? / b.design_mah.?;
    // time left from energy (or charge) and the current draw
    if (b.watts) |w| if (@abs(w) > 0.05) {
        if (en_now) |e| {
            const full = b.full_wh orelse e;
            b.minutes = 60 * (if (w < 0) e else @max(full - e, 0)) / @abs(w);
        } else if (ch_now) |q| if (b.amps) |a| if (@abs(a) > 0.001) {
            const full = b.full_mah orelse q;
            b.minutes = 60 * (if (a < 0) q else @max(full - q, 0)) / 1000 / @abs(a);
        };
    };
    if (b.state.len == 0 and b.pct == null) return .{};
    return b;
}

// ---------------------------------------------------------------- Linux hwmon

/// Group of an hwmon chip by its driver name.
pub fn chipGroup(name: []const u8) []const u8 {
    const sw = std.mem.startsWith;
    const eql = std.mem.eql;
    if (eql(u8, name, "k10temp") or eql(u8, name, "zenpower") or eql(u8, name, "coretemp") or eql(u8, name, "cpu_thermal") or sw(u8, name, "x86_pkg")) return "cpu";
    if (eql(u8, name, "amdgpu") or eql(u8, name, "radeon") or eql(u8, name, "nouveau") or eql(u8, name, "i915") or eql(u8, name, "xe")) return "gpu";
    if (eql(u8, name, "nvme") or eql(u8, name, "drivetemp")) return "drives";
    if (eql(u8, name, "spd5118") or eql(u8, name, "jc42")) return "memory";
    if (sw(u8, name, "BAT") or eql(u8, name, "battery")) return "battery";
    if (sw(u8, name, "nct") or sw(u8, name, "it8") or sw(u8, name, "w83") or sw(u8, name, "f71") or sw(u8, name, "asus") or
        eql(u8, name, "gigabyte_wmi") or eql(u8, name, "dell_smm") or eql(u8, name, "thinkpad") or sw(u8, name, "applesmc")) return "board";
    return "other";
}

/// Motherboard (Super I/O, WMI, EC) temperatures make up `t.board`.
pub fn isBoardChip(name: []const u8) bool {
    return std.mem.eql(u8, chipGroup(name), "board");
}

pub const Kind = enum { temp, fan, in, curr, power };
const kind_prefix = [_][]const u8{ "temp", "fan", "in", "curr", "power" };
const kind_unit = [_][]const u8{ "C", "rpm", "V", "A", "W" };
const kind_div = [_]f64{ 1000, 1, 1000, 1000, 1e6 };

/// "temp3_input" -> (temp, 3); also power1_average.
pub fn hwmonFile(name: []const u8) ?struct { kind: Kind, n: u32 } {
    const us = std.mem.indexOfScalar(u8, name, '_') orelse return null;
    const suffix = name[us + 1 ..];
    if (!std.mem.eql(u8, suffix, "input") and !std.mem.eql(u8, suffix, "average")) return null;
    for (kind_prefix, 0..) |p, k| {
        if (!std.mem.startsWith(u8, name, p)) continue;
        const digits = name[p.len..us];
        if (digits.len == 0) continue;
        const n = std.fmt.parseInt(u32, digits, 10) catch continue;
        const kind: Kind = @enumFromInt(k);
        // power: prefer *_input, *_average only when no input exists (checked by the caller)
        if (!std.mem.eql(u8, suffix, "input") and kind != .power) return null;
        return .{ .kind = kind, .n = n };
    }
    return null;
}

/// A plausible reading (absent sensors report 0, -273 or huge values).
pub fn plausible(kind: Kind, v: f64) bool {
    return switch (kind) {
        .temp => v > -40 and v < 200 and v != 0,
        .fan => v >= 0 and v < 30000,
        .in => v > -100 and v < 1000,
        .curr => v > -1000 and v < 1000,
        .power => v >= 0 and v < 5000,
    };
}

pub const Item = struct {
    fd: sys.Fd,
    kind: Kind,
    group: []const u8,
    label: [64]u8 = undefined,
    label_len: usize = 0,
    max: ?f64 = null,
    slow: bool = false, // nvme / drivetemp: device commands, every 10 s
    board: bool = false,
    /// read periodically by the collector (t.board, fan.N)
    stored: bool = false,
    value: ?f64 = null,
    pub fn labelStr(i: *const Item) []const u8 {
        return i.label[0..i.label_len];
    }
};

/// Every hwmon reading (Linux), re-scanned every 60 s, read on demand at
/// most every 2 s (drive sensors every 10 s).
pub const Hwmon = struct {
    gpa: Allocator,
    root: []const u8 = "/sys/class/hwmon",
    items: std.ArrayList(Item) = .empty,
    scan_ns: u64 = 0,
    read_ns: u64 = 0,
    slow_ns: u64 = 0,

    pub fn init(gpa: Allocator) Hwmon {
        return .{ .gpa = gpa };
    }
    pub fn deinit(h: *Hwmon) void {
        h.closeAll();
        h.items.deinit(h.gpa);
    }
    fn closeAll(h: *Hwmon) void {
        for (h.items.items) |it| sys.close(it.fd);
        h.items.clearRetainingCapacity();
    }

    pub fn scan(h: *Hwmon) void {
        h.closeAll();
        var it = sys.DirIter.open(h.root) orelse return;
        defer it.close();
        var names: [64][16]u8 = undefined;
        var nn: usize = 0;
        while (it.next()) |hw| {
            if (nn == names.len) break;
            const k = @min(hw.len, 15);
            @memcpy(names[nn][0..k], hw[0..k]);
            names[nn][k] = 0;
            nn += 1;
        }
        // hwmonN in numeric order, so the list order is stable
        std.mem.sort([16]u8, names[0..nn], {}, struct {
            fn lt(_: void, a: [16]u8, b: [16]u8) bool {
                const x = std.mem.sliceTo(&a, 0);
                const y = std.mem.sliceTo(&b, 0);
                if (x.len != y.len) return x.len < y.len;
                return std.mem.lessThan(u8, x, y);
            }
        }.lt);
        for (names[0..nn]) |*nb| h.scanChip(std.mem.sliceTo(nb, 0));
    }

    fn scanChip(h: *Hwmon, hw: []const u8) void {
        var pb: [512]u8 = undefined;
        var vb: [64]u8 = undefined;
        const chip_raw = sys.readSmall(sys.fmtz(&pb, "{s}/{s}/name", .{ h.root, hw }) catch return, &vb) orelse return;
        var chip_b: [64]u8 = undefined;
        var chip: []const u8 = chip_b[0..@min(chip_raw.len, chip_b.len)];
        @memcpy(chip_b[0..chip.len], chip_raw[0..chip.len]);
        const group = chipGroup(chip);
        // a drive's sensors are named after the drive (nvme0, sda)
        var db: [64]u8 = undefined;
        if (std.mem.eql(u8, chip, "nvme")) {
            if (comptime sys.is_linux) {
                var lb: [256]u8 = undefined;
                const n = c.readlink((sys.fmtz(&pb, "{s}/{s}/device", .{ h.root, hw }) catch return).ptr, &lb, lb.len);
                if (n > 0) {
                    const t = lb[0..@intCast(n)];
                    const base = t[(std.mem.lastIndexOfScalar(u8, t, '/') orelse 0) + 1 ..];
                    if (std.mem.startsWith(u8, base, "nvme")) {
                        const k = @min(base.len, db.len);
                        @memcpy(db[0..k], base[0..k]);
                        chip = db[0..k];
                    }
                }
            }
        } else if (std.mem.eql(u8, chip, "drivetemp")) {
            const bdir = std.fmt.bufPrint(&pb, "{s}/{s}/device/block", .{ h.root, hw }) catch return;
            if (sys.DirIter.open(bdir)) |bi_c| {
                var bi = bi_c;
                defer bi.close();
                if (bi.next()) |disk| {
                    const k = @min(disk.len, db.len);
                    @memcpy(db[0..k], disk[0..k]);
                    chip = db[0..k];
                }
            }
        }
        const dir = std.fmt.bufPrint(&pb, "{s}/{s}", .{ h.root, hw }) catch return;
        var files: [128][24]u8 = undefined;
        var nf: usize = 0;
        if (sys.DirIter.open(dir)) |di_c| {
            var di = di_c;
            defer di.close();
            while (di.next()) |f| {
                if (nf == files.len or f.len >= 24 or hwmonFile(f) == null) continue;
                @memcpy(files[nf][0..f.len], f);
                files[nf][f.len] = 0;
                nf += 1;
            }
        }
        std.mem.sort([24]u8, files[0..nf], {}, struct {
            fn lt(_: void, a: [24]u8, b: [24]u8) bool {
                const fa = hwmonFile(std.mem.sliceTo(&a, 0)).?;
                const fb = hwmonFile(std.mem.sliceTo(&b, 0)).?;
                if (fa.kind != fb.kind) return @intFromEnum(fa.kind) < @intFromEnum(fb.kind);
                if (fa.n != fb.n) return fa.n < fb.n;
                // *_input before *_average
                return std.mem.endsWith(u8, std.mem.sliceTo(&a, 0), "_input") and !std.mem.endsWith(u8, std.mem.sliceTo(&b, 0), "_input");
            }
        }.lt);
        for (files[0..nf], 0..) |*fb, fi| {
            const f = std.mem.sliceTo(fb, 0);
            const hf = hwmonFile(f).?;
            // power: skip *_average when *_input of the same sensor exists
            if (hf.kind == .power and std.mem.endsWith(u8, f, "_average") and fi > 0) {
                const prev = std.mem.sliceTo(&files[fi - 1], 0);
                if (hwmonFile(prev)) |pf| if (pf.kind == .power and pf.n == hf.n) continue;
            }
            var fp: [512]u8 = undefined;
            const fd = sys.openRead(sys.fmtz(&fp, "{s}/{s}", .{ dir, f }) catch continue) catch continue;
            var item = Item{ .fd = fd, .kind = hf.kind, .group = if (hf.kind == .fan and !std.mem.eql(u8, group, "gpu")) "fans" else switch (hf.kind) {
                .in => if (std.mem.eql(u8, group, "gpu")) group else "voltage",
                .curr => if (std.mem.eql(u8, group, "gpu")) group else "current",
                else => group,
            } };
            item.board = std.mem.eql(u8, group, "board") and hf.kind == .temp;
            item.slow = std.mem.eql(u8, group, "drives");
            item.stored = item.board or (hf.kind == .fan and std.mem.eql(u8, item.group, "fans"));
            const pre = kind_prefix[@intFromEnum(hf.kind)];
            var lb2: [64]u8 = undefined;
            const lab = sys.readSmall(sys.fmtz(&fp, "{s}/{s}{d}_label", .{ dir, pre, hf.n }) catch "", &lb2);
            var tb: [64]u8 = undefined;
            const text = if (lab) |l| (if (l.len > 0) std.fmt.bufPrint(&tb, "{s} {s}", .{ chip, l }) catch chip else chip) else std.fmt.bufPrint(&tb, "{s} {s}{d}", .{ chip, pre, hf.n }) catch chip;
            const v = sys.utf8Prefix(text, item.label.len);
            @memcpy(item.label[0..v.len], v);
            item.label_len = v.len;
            var mb: [32]u8 = undefined;
            const div = kind_div[@intFromEnum(hf.kind)];
            const max_name: []const u8 = switch (hf.kind) {
                .temp => "crit",
                .fan, .in, .curr => "max",
                .power => "cap",
            };
            if (sys.readSmall(sys.fmtz(&fp, "{s}/{s}{d}_{s}", .{ dir, pre, hf.n, max_name }) catch "", &mb)) |ms| {
                if (std.fmt.parseFloat(f64, ms)) |m| {
                    if (m > 0) item.max = m / div;
                } else |_| {}
            }
            h.items.append(h.gpa, item) catch sys.close(fd);
        }
    }

    /// Read every item for the panel (scan first if needed), at most every
    /// 2 s; drive sensors (device commands) at most every 10 s.
    pub fn refreshAll(h: *Hwmon, now_ns: u64) void {
        if (h.scan_ns == 0) {
            h.scan();
            h.scan_ns = now_ns;
        }
        if (h.read_ns != 0 and now_ns - h.read_ns < 2 * std.time.ns_per_s) return;
        h.read_ns = now_ns;
        const slow = h.slow_ns == 0 or now_ns - h.slow_ns >= 10 * std.time.ns_per_s;
        if (slow) h.slow_ns = now_ns;
        for (h.items.items) |*it| {
            if (it.slow and !slow and it.value != null) continue;
            readItem(it);
        }
    }

    /// Read only the items kept as series (board temperatures, fans).
    pub fn refreshStored(h: *Hwmon, now_ns: u64) void {
        _ = now_ns;
        for (h.items.items) |*it| if (it.stored) readItem(it);
    }

    pub fn valueAt(h: *const Hwmon, i: usize) ?f64 {
        return if (i < h.items.items.len) h.items.items[i].value else null;
    }

    fn readItem(it: *Item) void {
        var b: [32]u8 = undefined;
        // a sysfs attribute is one show(): a single read gets all of it
        const s = sys.preadOnce(it.fd, &b) catch {
            it.value = null;
            return;
        };
        const x = std.fmt.parseFloat(f64, std.mem.trim(u8, s, " \n")) catch {
            it.value = null;
            return;
        };
        const v = x / kind_div[@intFromEnum(it.kind)];
        it.value = if (plausible(it.kind, v)) v else null;
    }

    pub fn write(h: *const Hwmon, out: *codec.Buf) !void {
        for (h.items.items) |*it| try writeRow(out, it.group, it.labelStr(), kind_unit[@intFromEnum(it.kind)], it.value, it.max);
    }

    /// Hottest motherboard temperature (t.board), from the last refresh.
    pub fn boardMax(h: *const Hwmon) ?f64 {
        var m: ?f64 = null;
        for (h.items.items) |it| if (it.board) if (it.value) |v| {
            m = if (m) |x| @max(x, v) else v;
        };
        return m;
    }
};

/// Linux batteries: the first power_supply of type Battery (uevent).
pub fn linuxBattery(buf: []u8) ?Battery {
    var it = sys.DirIter.open("/sys/class/power_supply") orelse return null;
    defer it.close();
    while (it.next()) |name| {
        var pb: [256]u8 = undefined;
        var tb: [32]u8 = undefined;
        const ty = sys.readSmall(sys.fmtz(&pb, "/sys/class/power_supply/{s}/type", .{name}) catch continue, &tb) orelse continue;
        if (!std.mem.eql(u8, ty, "Battery")) continue;
        const fd = sys.openRead(sys.fmtz(&pb, "/sys/class/power_supply/{s}/uevent", .{name}) catch continue) catch continue;
        defer sys.close(fd);
        const text = sys.preadAll(fd, buf) catch continue;
        const b = parseUevent(text);
        if (b.pct != null or b.state.len > 0) return b;
    }
    return null;
}

// ---------------------------------------------------------------- macOS SMC keys

/// Group and descriptive label prefix of an Apple Silicon SMC key. Key
/// meanings beyond these prefixes are model-specific and undocumented, so
/// labels keep the raw key ("P-core Tp01").
pub fn smcGroup(key: []const u8) ?struct { group: []const u8, what: []const u8 } {
    if (key.len != 4) return null;
    const k1 = key[1];
    switch (key[0]) {
        'T' => {
            if (std.mem.eql(u8, key[2..], "0P") and (k1 == 's')) return .{ .group = "other", .what = "Palm rest" };
            return switch (k1) {
                'p' => .{ .group = "cpu", .what = "P-core" },
                'e' => .{ .group = "cpu", .what = "E-core" },
                'C' => .{ .group = "cpu", .what = "CPU" },
                'g', 'G' => .{ .group = "gpu", .what = "GPU" },
                'm' => .{ .group = "memory", .what = "Memory" },
                's', 'S' => .{ .group = "soc", .what = "SoC" },
                'B' => .{ .group = "battery", .what = "Battery" },
                'H' => .{ .group = "drives", .what = "SSD" },
                'a' => .{ .group = "other", .what = "Airflow" },
                'W' => .{ .group = "other", .what = "Wi-Fi" },
                else => .{ .group = "other", .what = "" },
            };
        },
        'P' => return .{ .group = "power", .what = smcPowerName(key) },
        'V' => return .{ .group = "voltage", .what = if (std.mem.eql(u8, key, "VD0R")) "DC in" else "" },
        'I' => return .{ .group = "current", .what = if (std.mem.eql(u8, key, "ID0R")) "DC in" else "" },
        else => return null,
    }
}

fn smcPowerName(key: []const u8) []const u8 {
    const names = [_][2][]const u8{ .{ "PSTR", "System total" }, .{ "PDTR", "DC in" }, .{ "PPBR", "Battery" }, .{ "PDBR", "Display" }, .{ "PBwo", "Display" } };
    for (names) |n| if (std.mem.eql(u8, n[0], key)) return n[1];
    return "";
}

// ---------------------------------------------------------------- tests

const testing = std.testing;

test "N payload round trip" {
    const gpa = testing.allocator;
    var b = codec.Buf.init(gpa);
    defer b.deinit();
    try b.bytes("t=1800000000\nfuture=1\n\n");
    try writeRow(&b, "cpu", "k10temp Tctl", "C", 70.875, 95);
    try writeRow(&b, "fans", "nct6798 fan2\twith tab", "rpm", 1203, null);
    try writeRow(&b, "voltage", "in0", "V", null, null); // missing: no row
    try writeText(&b, "battery", "State", "charging");
    try b.bytes("gpu\tg0\tW\t-\nbad line\n");
    var rows: [8]Entry = undefined;
    const n = parse(b.items(), &rows);
    try testing.expectEqual(@as(usize, 4), n);
    try testing.expectEqualStrings("cpu", rows[0].group);
    try testing.expectEqualStrings("k10temp Tctl", rows[0].label);
    try testing.expectApproxEqAbs(@as(f64, 70.88), rows[0].value.?, 0.001);
    try testing.expectEqual(@as(f64, 95), rows[0].max.?);
    try testing.expectEqualStrings("nct6798 fan2 with tab", rows[1].label);
    try testing.expectEqual(@as(f64, 1203), rows[1].value.?);
    try testing.expect(rows[1].max == null);
    try testing.expectEqualStrings("charging", rows[2].text);
    try testing.expect(rows[2].value == null);
    try testing.expect(rows[3].value == null);
    try testing.expect(groupRank("cpu") < groupRank("fans") and groupRank("bogus") == groups.len);
}

test "hwmon file names and chip groups" {
    try testing.expectEqual(Kind.temp, hwmonFile("temp3_input").?.kind);
    try testing.expectEqual(@as(u32, 3), hwmonFile("temp3_input").?.n);
    try testing.expectEqual(Kind.power, hwmonFile("power1_average").?.kind);
    try testing.expect(hwmonFile("temp1_label") == null);
    try testing.expect(hwmonFile("fan1_average") == null);
    try testing.expect(hwmonFile("in_input") == null);
    try testing.expect(hwmonFile("uevent") == null);
    try testing.expectEqualStrings("cpu", chipGroup("k10temp"));
    try testing.expectEqualStrings("board", chipGroup("nct6798"));
    try testing.expectEqualStrings("board", chipGroup("gigabyte_wmi"));
    try testing.expectEqualStrings("drives", chipGroup("nvme"));
    try testing.expectEqualStrings("gpu", chipGroup("amdgpu"));
    try testing.expectEqualStrings("other", chipGroup("iwlwifi_1"));
    try testing.expectEqualStrings("other", chipGroup("acpitz"));
    try testing.expect(!plausible(.temp, 0) and plausible(.temp, 45) and !plausible(.temp, -273));
}

/// Build a fake /sys/class/hwmon tree under `root`.
fn fakeHwmon(root: []const u8) !void {
    const files = [_][2][]const u8{
        .{ "hwmon0/name", "k10temp\n" },     .{ "hwmon0/temp1_input", "70875\n" },   .{ "hwmon0/temp1_label", "Tctl\n" },
        .{ "hwmon0/temp3_input", "75250\n" }, .{ "hwmon0/temp3_label", "Tccd1\n" },  .{ "hwmon2/name", "nct6798\n" },
        .{ "hwmon2/fan2_input", "1203\n" },   .{ "hwmon2/fan2_max", "2400\n" },      .{ "hwmon2/in0_input", "1218\n" },
        .{ "hwmon2/temp1_input", "41000\n" }, .{ "hwmon2/temp2_input", "-273000\n" }, .{ "hwmon2/temp7_input", "52000\n" },
        .{ "hwmon2/temp7_crit", "100000\n" }, .{ "hwmon10/name", "amdgpu\n" },        .{ "hwmon10/power1_input", "32000000\n" },
        .{ "hwmon10/power1_average", "31000000\n" }, .{ "hwmon10/in0_input", "949\n" }, .{ "hwmon10/in0_label", "vddnb\n" },
    };
    for (files) |f| {
        var pb: [512]u8 = undefined;
        const path = try std.fmt.bufPrint(&pb, "{s}/{s}", .{ root, f[0] });
        if (std.mem.lastIndexOfScalar(u8, path, '/')) |slash| try sys.mkdirp(path[0..slash]);
        const dir = path[0..std.mem.lastIndexOfScalar(u8, path, '/').?];
        try sys.writeAtomic(dir, path[dir.len + 1 ..], f[1]);
    }
}

test "hwmon tree: every reading, labels, groups, board max" {
    const gpa = testing.allocator;
    var tb: [256]u8 = undefined;
    const store = @import("store.zig");
    const root = try store.tmpDir(&tb, "hwmon");
    defer store.rmTree(root);
    try fakeHwmon(root);
    var h = Hwmon.init(gpa);
    defer h.deinit();
    h.root = root;
    h.refreshAll(sys.monoNs());
    var b = codec.Buf.init(gpa);
    defer b.deinit();
    try b.bytes("\n");
    try h.write(&b);
    var rows: [32]Entry = undefined;
    const n = parse(b.items(), &rows);
    // hwmon0 (k10temp) first, hwmon2 before hwmon10; the -273 sensor is dropped
    try testing.expectEqualStrings("k10temp Tctl", rows[0].label);
    try testing.expectEqualStrings("cpu", rows[0].group);
    try testing.expectEqualStrings("k10temp Tccd1", rows[1].label);
    try testing.expectEqualStrings("nct6798 temp1", rows[2].label);
    try testing.expectEqualStrings("board", rows[2].group);
    try testing.expectEqualStrings("nct6798 temp7", rows[3].label);
    try testing.expectEqual(@as(f64, 100), rows[3].max.?);
    try testing.expectEqualStrings("fans", rows[4].group);
    try testing.expectEqual(@as(f64, 2400), rows[4].max.?);
    try testing.expectEqualStrings("voltage", rows[5].group);
    try testing.expectApproxEqAbs(@as(f64, 1.218), rows[5].value.?, 1e-9);
    try testing.expectEqualStrings("amdgpu vddnb", rows[6].label);
    try testing.expectEqualStrings("gpu", rows[6].group);
    try testing.expectEqualStrings("amdgpu power1", rows[7].label);
    try testing.expectEqual(@as(f64, 32), rows[7].value.?); // input, not average
    try testing.expectEqual(@as(usize, 8), n);
    try testing.expectEqual(@as(?f64, 52), h.boardMax());
}

test "battery uevent: health, signed power, time left" {
    const text =
        \\POWER_SUPPLY_NAME=BAT0
        \\POWER_SUPPLY_TYPE=Battery
        \\POWER_SUPPLY_STATUS=Discharging
        \\POWER_SUPPLY_CYCLE_COUNT=412
        \\POWER_SUPPLY_VOLTAGE_NOW=11800000
        \\POWER_SUPPLY_POWER_NOW=9500000
        \\POWER_SUPPLY_ENERGY_FULL_DESIGN=57000000
        \\POWER_SUPPLY_ENERGY_FULL=48450000
        \\POWER_SUPPLY_ENERGY_NOW=19000000
        \\POWER_SUPPLY_CAPACITY=39
        \\POWER_SUPPLY_TEMP=312
        \\
    ;
    const b = parseUevent(text);
    try testing.expectEqualStrings("discharging", b.state);
    try testing.expectEqual(@as(f64, 39), b.pct.?);
    try testing.expectEqual(@as(f64, 412), b.cycles.?);
    try testing.expectApproxEqAbs(@as(f64, 85), b.health.?, 1e-9);
    try testing.expectApproxEqAbs(@as(f64, -9.5), b.watts.?, 1e-9);
    try testing.expectApproxEqAbs(@as(f64, 120), b.minutes.?, 1e-6);
    try testing.expectApproxEqAbs(@as(f64, 31.2), b.temp.?, 1e-9);
    // charge-based battery charging, power from current x voltage
    const c2 = parseUevent("POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\nPOWER_SUPPLY_CHARGE_FULL=4000000\nPOWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\nPOWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n");
    try testing.expectApproxEqAbs(@as(f64, 18), c2.watts.?, 1e-9);
    try testing.expectApproxEqAbs(@as(f64, 80), c2.health.?, 1e-9);
    try testing.expectApproxEqAbs(@as(f64, 60), c2.minutes.?, 1e-6);
    try testing.expectEqual(@as(?f64, null), parseUevent("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").pct);
}

test "smc key groups" {
    try testing.expectEqualStrings("cpu", smcGroup("Tp01").?.group);
    try testing.expectEqualStrings("E-core", smcGroup("Te05").?.what);
    try testing.expectEqualStrings("gpu", smcGroup("Tg0D").?.group);
    try testing.expectEqualStrings("Palm rest", smcGroup("Ts0P").?.what);
    try testing.expectEqualStrings("System total", smcGroup("PSTR").?.what);
    try testing.expectEqualStrings("voltage", smcGroup("VD0R").?.group);
    try testing.expect(smcGroup("F0Ac") == null and smcGroup("Tp0") == null);
}
