//! NVIDIA Management Library through dlopen("libnvidia-ml.so.1"). No process
//! is ever spawned. Every symbol is optional except init/count/handle.
const std = @import("std");
const builtin = @import("builtin");
const c = std.c;
const is_windows = builtin.os.tag == .windows;
const win = if (is_windows) std.os.windows else void;

extern "kernel32" fn LoadLibraryA(lpLibFileName: [*:0]const u8) callconv(.winapi) ?*anyopaque;
extern "kernel32" fn GetProcAddress(hModule: *anyopaque, lpProcName: [*:0]const u8) callconv(.winapi) ?*anyopaque;
extern "kernel32" fn FreeLibrary(hLibModule: *anyopaque) callconv(.winapi) i32;

const Ret = c_int;
const Dev = ?*anyopaque;

pub const Utilization = extern struct { gpu: c_uint, memory: c_uint };
pub const Memory = extern struct { total: c_ulonglong, free: c_ulonglong, used: c_ulonglong };
/// nvmlProcessInfo_t (v2/v3 layout).
pub const ProcessInfo = extern struct { pid: c_uint, used_gpu_memory: c_ulonglong, gpu_instance_id: c_uint, compute_instance_id: c_uint };
pub const ProcessUtil = extern struct { pid: c_uint, timestamp: c_ulonglong, sm_util: c_uint, mem_util: c_uint, enc_util: c_uint, dec_util: c_uint };

const F = struct {
    init: *const fn () callconv(.c) Ret,
    shutdown: ?*const fn () callconv(.c) Ret = null,
    count: *const fn (*c_uint) callconv(.c) Ret,
    handle: *const fn (c_uint, *Dev) callconv(.c) Ret,
    name: ?*const fn (Dev, [*]u8, c_uint) callconv(.c) Ret = null,
    util: ?*const fn (Dev, *Utilization) callconv(.c) Ret = null,
    mem: ?*const fn (Dev, *Memory) callconv(.c) Ret = null,
    power: ?*const fn (Dev, *c_uint) callconv(.c) Ret = null,
    limit: ?*const fn (Dev, *c_uint) callconv(.c) Ret = null,
    temp: ?*const fn (Dev, c_int, *c_uint) callconv(.c) Ret = null,
    clock: ?*const fn (Dev, c_int, *c_uint) callconv(.c) Ret = null,
    reasons: ?*const fn (Dev, *c_ulonglong) callconv(.c) Ret = null,
    fan: ?*const fn (Dev, *c_uint) callconv(.c) Ret = null,
    pstate: ?*const fn (Dev, *c_int) callconv(.c) Ret = null,
    energy: ?*const fn (Dev, *c_ulonglong) callconv(.c) Ret = null,
    compute: ?*const fn (Dev, *c_uint, [*]ProcessInfo) callconv(.c) Ret = null,
    graphics: ?*const fn (Dev, *c_uint, [*]ProcessInfo) callconv(.c) Ret = null,
    putil: ?*const fn (Dev, [*]ProcessUtil, *c_uint, c_ulonglong) callconv(.c) Ret = null,
};

pub const Stats = struct {
    util: ?u32 = null,
    mem_util: ?u32 = null,
    mem_used: ?u64 = null,
    mem_total: ?u64 = null,
    power_w: ?f64 = null,
    limit_w: ?f64 = null,
    temp: ?u32 = null,
    sm_mhz: ?u32 = null,
    mem_mhz: ?u32 = null,
    reasons: ?u64 = null,
    fan: ?u32 = null,
    pstate: ?i32 = null,
    energy_mj: ?u64 = null,
};

pub const max_devs = 8;

pub const Nvml = struct {
    lib: *anyopaque,
    f: F,
    devs: [max_devs]Dev = undefined,
    names: [max_devs][64]u8 = undefined,
    name_lens: [max_devs]usize = @splat(0),
    n: usize = 0,
    last_putil_ts: [max_devs]u64 = @splat(0),

    fn sym(lib: *anyopaque, comptime T: type, name: [:0]const u8) ?T {
        const p = if (is_windows)
            GetProcAddress(lib, name.ptr)
        else
            c.dlsym(lib, name.ptr);
        const ptr = p orelse return null;
        return @ptrCast(@alignCast(ptr));
    }

    /// Load NVML and list its devices. Without a usable device (the library
    /// is installed but there is no NVIDIA GPU, or init fails) NVML is shut
    /// down and unloaded again: its init leaves ~18 MiB resident.
    pub fn load() ?Nvml {
        // no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
        // first, which stays mapped after dlclose
        if (!driverLoaded("/proc/driver/nvidia/version")) return null;
        const lib = if (is_windows)
            LoadLibraryA("nvml.dll") orelse return null
        else
            c.dlopen("libnvidia-ml.so.1", .{ .LAZY = true }) orelse return null;
        var inited = false;
        var f: F = undefined;
        return loadFrom(lib, &f, &inited) catch {
            if (inited) if (f.shutdown) |sd| {
                _ = sd();
            };
            if (is_windows) {
                _ = FreeLibrary(lib);
            } else {
                _ = c.dlclose(lib);
            }
            return null;
        };
    }

    fn loadFrom(lib: *anyopaque, f: *F, inited: *bool) !Nvml {
        f.* = F{
            .init = sym(lib, @FieldType(F, "init"), "nvmlInit_v2") orelse return error.NoNvml,
            .count = sym(lib, @FieldType(F, "count"), "nvmlDeviceGetCount_v2") orelse return error.NoNvml,
            .handle = sym(lib, @FieldType(F, "handle"), "nvmlDeviceGetHandleByIndex_v2") orelse return error.NoNvml,
        };
        f.shutdown = sym(lib, @typeInfo(@FieldType(F, "shutdown")).optional.child, "nvmlShutdown");
        f.name = sym(lib, @typeInfo(@FieldType(F, "name")).optional.child, "nvmlDeviceGetName");
        f.util = sym(lib, @typeInfo(@FieldType(F, "util")).optional.child, "nvmlDeviceGetUtilizationRates");
        f.mem = sym(lib, @typeInfo(@FieldType(F, "mem")).optional.child, "nvmlDeviceGetMemoryInfo");
        f.power = sym(lib, @typeInfo(@FieldType(F, "power")).optional.child, "nvmlDeviceGetPowerUsage");
        f.limit = sym(lib, @typeInfo(@FieldType(F, "limit")).optional.child, "nvmlDeviceGetEnforcedPowerLimit");
        f.temp = sym(lib, @typeInfo(@FieldType(F, "temp")).optional.child, "nvmlDeviceGetTemperature");
        f.clock = sym(lib, @typeInfo(@FieldType(F, "clock")).optional.child, "nvmlDeviceGetClockInfo");
        f.reasons = sym(lib, @typeInfo(@FieldType(F, "reasons")).optional.child, "nvmlDeviceGetCurrentClocksEventReasons") orelse
            sym(lib, @typeInfo(@FieldType(F, "reasons")).optional.child, "nvmlDeviceGetCurrentClocksThrottleReasons");
        f.fan = sym(lib, @typeInfo(@FieldType(F, "fan")).optional.child, "nvmlDeviceGetFanSpeed");
        f.pstate = sym(lib, @typeInfo(@FieldType(F, "pstate")).optional.child, "nvmlDeviceGetPerformanceState");
        f.energy = sym(lib, @typeInfo(@FieldType(F, "energy")).optional.child, "nvmlDeviceGetTotalEnergyConsumption");
        f.compute = sym(lib, @typeInfo(@FieldType(F, "compute")).optional.child, "nvmlDeviceGetComputeRunningProcesses_v3") orelse
            sym(lib, @typeInfo(@FieldType(F, "compute")).optional.child, "nvmlDeviceGetComputeRunningProcesses_v2");
        f.graphics = sym(lib, @typeInfo(@FieldType(F, "graphics")).optional.child, "nvmlDeviceGetGraphicsRunningProcesses_v3") orelse
            sym(lib, @typeInfo(@FieldType(F, "graphics")).optional.child, "nvmlDeviceGetGraphicsRunningProcesses_v2");
        f.putil = sym(lib, @typeInfo(@FieldType(F, "putil")).optional.child, "nvmlDeviceGetProcessUtilization");
        if (f.init() != 0) return error.NoNvml;
        inited.* = true;
        var self = Nvml{ .lib = lib, .f = f.* };
        var count: c_uint = 0;
        if (f.count(&count) != 0) return error.NoNvml;
        var i: c_uint = 0;
        while (i < count and self.n < max_devs) : (i += 1) {
            var h: Dev = null;
            if (f.handle(i, &h) != 0) continue;
            self.devs[self.n] = h;
            var buf: [96]u8 = @splat(0);
            var name: []const u8 = "NVIDIA GPU";
            if (f.name) |fname| if (fname(h, &buf, buf.len) == 0) {
                name = std.mem.sliceTo(&buf, 0);
            };
            name = strip(strip(name, "NVIDIA "), "GeForce ");
            const kept = @import("sys.zig").utf8Prefix(name, 63);
            @memcpy(self.names[self.n][0..kept.len], kept);
            self.name_lens[self.n] = kept.len;
            self.n += 1;
        }
        if (self.n == 0) return error.NoNvml;
        return self;
    }

    /// nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it
    /// again. Ask the kernel to page those anonymous mappings out
    /// (MADV_PAGEOUT, Linux 5.4+): contents are preserved in swap/zram, where
    /// zero pages cost nothing. Without swap this is a no-op.
    pub fn pageOutInitMemory() usize {
        if (comptime builtin.os.tag != .linux) return 0;
        const sys = @import("sys.zig");
        // read the whole map: a cut table could end in the middle of the
        // NVIDIA mappings (the C allocator is fine here: this runs once)
        const maps = sys.readFileAlloc(std.heap.c_allocator, "/proc/self/maps", 64 << 20) catch return 0;
        defer std.heap.c_allocator.free(maps);
        var it = std.mem.splitScalar(u8, maps, '\n');
        var prev_nv = false;
        var total: usize = 0;
        while (it.next()) |l| {
            const range = std.mem.sliceTo(l, ' ');
            const path = mapsPath(l);
            const dash = std.mem.indexOfScalar(u8, range, '-') orelse continue;
            const lo = std.fmt.parseInt(usize, range[0..dash], 16) catch continue;
            const hi = std.fmt.parseInt(usize, range[dash + 1 ..], 16) catch continue;
            if (path.len == 0 and prev_nv and hi - lo >= 1 << 20) {
                if (c.madvise(@ptrFromInt(lo), hi - lo, 21) == 0) total += hi - lo;
            }
            prev_nv = std.mem.indexOf(u8, path, "libnvidia-ml") != null or std.mem.indexOf(u8, path, "libcuda") != null;
        }
        return total;
    }

    fn driverLoaded(path: [:0]const u8) bool {
        if (comptime builtin.os.tag != .linux) return true;
        return c.access(path.ptr, c.F_OK) == 0;
    }

    /// The path of a /proc/self/maps line: everything after the five fields
    /// (address, perms, offset, dev, inode), spaces included.
    fn mapsPath(line: []const u8) []const u8 {
        var i: usize = 0;
        for (0..5) |_| {
            while (i < line.len and line[i] == ' ') i += 1;
            while (i < line.len and line[i] != ' ') i += 1;
        }
        while (i < line.len and line[i] == ' ') i += 1;
        return line[i..];
    }

    fn strip(s: []const u8, prefix: []const u8) []const u8 {
        return if (std.mem.startsWith(u8, s, prefix)) s[prefix.len..] else s;
    }

    pub fn devName(self: *const Nvml, i: usize) []const u8 {
        return self.names[i][0..self.name_lens[i]];
    }

    /// Read device i. `slow` also reads the rarely changing, expensive fields
    /// (fan: ~0.5 ms CPU; limit, pstate); the energy counter is never read per
    /// sample because it costs ~4 ms of CPU per call on recent drivers.
    pub fn read(self: *Nvml, i: usize, slow: bool) Stats {
        const h = self.devs[i];
        var s = Stats{};
        if (self.f.util) |f| {
            var u: Utilization = undefined;
            if (f(h, &u) == 0) {
                s.util = u.gpu;
                s.mem_util = u.memory;
            }
        }
        if (self.f.mem) |f| {
            var m: Memory = undefined;
            if (f(h, &m) == 0) {
                s.mem_used = m.used;
                s.mem_total = m.total;
            }
        }
        var x: c_uint = 0;
        if (self.f.power) |f| if (f(h, &x) == 0) {
            s.power_w = @as(f64, @floatFromInt(x)) / 1000;
        };
        if (slow) if (self.f.limit) |f| if (f(h, &x) == 0) {
            s.limit_w = @as(f64, @floatFromInt(x)) / 1000;
        };
        if (self.f.temp) |f| if (f(h, 0, &x) == 0) {
            s.temp = x;
        };
        if (self.f.clock) |f| {
            if (f(h, 1, &x) == 0) s.sm_mhz = x; // NVML_CLOCK_SM
            if (f(h, 2, &x) == 0) s.mem_mhz = x; // NVML_CLOCK_MEM
        }
        if (self.f.reasons) |f| {
            var r: c_ulonglong = 0;
            if (f(h, &r) == 0) s.reasons = r;
        }
        if (slow) {
            if (self.f.fan) |f| if (f(h, &x) == 0) {
                s.fan = x;
            };
            if (self.f.pstate) |f| {
                var p: c_int = 0;
                if (f(h, &p) == 0) s.pstate = p;
            }
        }
        return s;
    }

    /// Processes using device i (compute and graphics), VRAM in bytes.
    pub fn processes(self: *Nvml, i: usize, out: []ProcessInfo) usize {
        var n: usize = 0;
        inline for (.{ self.f.compute, self.f.graphics }) |maybe| {
            if (maybe) |f| {
                var cnt: c_uint = @intCast(out.len - n);
                // trust the driver's count only up to the room it was given
                if (cnt > 0 and f(self.devs[i], &cnt, out[n..].ptr) == 0) n += @min(cnt, out.len - n);
            }
        }
        return n;
    }

    /// Per-process SM utilization samples since the previous call.
    pub fn processUtil(self: *Nvml, i: usize, out: []ProcessUtil) usize {
        const f = self.f.putil orelse return 0;
        var cnt: c_uint = @intCast(out.len);
        const r = f(self.devs[i], out.ptr, &cnt, self.last_putil_ts[i]);
        if (r != 0) return 0;
        cnt = @min(cnt, out.len);
        var newest = self.last_putil_ts[i];
        for (out[0..cnt]) |p| newest = @max(newest, p.timestamp);
        self.last_putil_ts[i] = newest;
        return cnt;
    }
};

test "maps path keeps spaces" {
    // regression: the path was the sixth space-separated token, so
    // "/opt/my libs/libnvidia-ml.so.1" was cut to "/opt/my"
    const t = std.testing;
    try t.expectEqualStrings("/opt/my libs/libnvidia-ml.so.1", Nvml.mapsPath("7f0000000000-7f0000100000 r-xp 00000000 08:01 1234                       /opt/my libs/libnvidia-ml.so.1"));
    try t.expectEqualStrings("", Nvml.mapsPath("7f0000100000-7f0001300000 rw-p 00000000 00:00 0 "));
    try t.expectEqualStrings("", Nvml.mapsPath("7f0000100000-7f0001300000 rw-p 00000000 00:00 0"));
    try t.expectEqualStrings("[heap]", Nvml.mapsPath("55d0-55e0 rw-p 00000000 00:00 0      [heap]"));
}
