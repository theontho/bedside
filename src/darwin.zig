//! macOS FFI: Mach host statistics, sysctl, libproc, notify, CoreFoundation and
//! IOKit (linked), plus private IOReport / IOHIDEventSystem symbols that are
//! resolved with dlopen/dlsym at runtime (the SDK ships no stubs for them).
const std = @import("std");

pub const kern_return_t = c_int;
pub const mach_port_t = c_uint;
pub const natural_t = c_uint;

pub extern "c" fn mach_host_self() mach_port_t;
pub extern "c" fn mach_task_self() mach_port_t;
pub extern "c" fn host_processor_info(host: mach_port_t, flavor: c_int, out_count: *natural_t, info: *?[*]c_int, info_count: *c_uint) kern_return_t;
pub extern "c" fn host_statistics64(host: mach_port_t, flavor: c_int, info: *anyopaque, count: *c_uint) kern_return_t;
pub extern "c" fn vm_deallocate(task: mach_port_t, addr: usize, size: usize) kern_return_t;
pub extern "c" fn mach_port_deallocate(task: mach_port_t, name: mach_port_t) kern_return_t;
pub extern "c" fn getloadavg(loads: [*]f64, n: c_int) c_int;
pub extern "c" fn sysctl(name: [*]const c_int, namelen: c_uint, oldp: ?*anyopaque, oldlenp: *usize, newp: ?*anyopaque, newlen: usize) c_int;
pub extern "c" fn sysctlbyname(name: [*:0]const u8, oldp: ?*anyopaque, oldlenp: *usize, newp: ?*anyopaque, newlen: usize) c_int;
pub extern "c" fn proc_listallpids(buf: ?*anyopaque, size: c_int) c_int;
pub extern "c" fn proc_name(pid: c_int, buf: [*]u8, size: u32) c_int;
pub extern "c" fn proc_pid_rusage(pid: c_int, flavor: c_int, buf: *RusageV6) c_int;
pub extern "c" fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buf: *anyopaque, size: c_int) c_int;
pub extern "c" fn mach_timebase_info(info: *TimebaseInfo) kern_return_t;

pub const TimebaseInfo = extern struct { numer: u32 = 0, denom: u32 = 0 };

/// struct rusage_info_v6 (sys/resource.h): a 16-byte UUID, then u64 fields.
/// `f[k]` is the k-th u64: 0 user_time, 1 system_time (mach absolute units),
/// 7 phys_footprint, 8 proc_start_abstime, 16/17 diskio bytes read/written,
/// 31 billed_energy, 40 energy_nj. Sized past every SDK's v6 so a newer
/// kernel's longer struct never overruns it.
pub const RusageV6 = extern struct {
    uuid: [16]u8,
    f: [80]u64,
};

/// struct proc_bsdshortinfo (PROC_PIDTBSDSHORTINFO = 13), 64 bytes.
pub const BsdShortInfo = extern struct {
    pid: u32,
    ppid: u32,
    pgid: u32,
    status: u32,
    comm: [16]u8,
    flags: u32,
    uid: u32,
    gid: u32,
    ruid: u32,
    rgid: u32,
    svuid: u32,
    svgid: u32,
    rfu: u32,
};

comptime {
    if (@sizeOf(BsdShortInfo) != 64) @compileError("proc_bsdshortinfo must be 64 bytes");
}

/// Every pid, in a buffer grown to what the kernel reports (plus slack for
/// processes started meanwhile; a full buffer is grown and asked again).
pub fn listAllPids(gpa: std.mem.Allocator, buf: *std.ArrayList(c_int)) []const c_int {
    while (true) {
        const need = proc_listallpids(null, 0);
        const want: usize = @intCast(@max(need, 64) + 64);
        if (buf.items.len < want) buf.resize(gpa, want + want / 4) catch return &.{};
        const n = proc_listallpids(buf.items.ptr, @intCast(buf.items.len * @sizeOf(c_int)));
        if (n <= 0) return &.{};
        const k: usize = @intCast(n);
        if (k < buf.items.len) return buf.items[0..k];
        buf.resize(gpa, buf.items.len * 2) catch return buf.items[0..k];
    }
}
pub extern "c" fn if_indextoname(index: c_uint, name: [*]u8) ?[*:0]u8;
pub extern "c" fn notify_register_check(name: [*:0]const u8, token: *c_int) u32;
pub extern "c" fn notify_get_state(token: c_int, state: *u64) u32;
pub extern "c" fn notify_cancel(token: c_int) u32;
pub extern "c" fn dlopen(path: [*:0]const u8, mode: c_int) ?*anyopaque;
pub extern "c" fn dlsym(handle: ?*anyopaque, name: [*:0]const u8) ?*anyopaque;

pub const SockAddr = extern struct { len: u8, family: u8, data: [14]u8 };
pub const IfAddrs = extern struct {
    next: ?*IfAddrs,
    name: [*:0]const u8,
    flags: c_uint,
    addr: ?*SockAddr,
    netmask: ?*SockAddr,
    dstaddr: ?*SockAddr,
    data: ?*anyopaque,
};
pub extern "c" fn getifaddrs(ifap: *?*IfAddrs) c_int;
pub extern "c" fn freeifaddrs(ifa: ?*IfAddrs) void;
pub const AF_INET: u8 = 2;

pub const PROCESSOR_CPU_LOAD_INFO: c_int = 2;
pub const HOST_VM_INFO64: c_int = 4;

pub const VmStats64 = extern struct {
    free_count: natural_t,
    active_count: natural_t,
    inactive_count: natural_t,
    wire_count: natural_t,
    zero_fill_count: u64,
    reactivations: u64,
    pageins: u64,
    pageouts: u64,
    faults: u64,
    cow_faults: u64,
    lookups: u64,
    hits: u64,
    purges: u64,
    purgeable_count: natural_t,
    speculative_count: natural_t,
    decompressions: u64,
    compressions: u64,
    swapins: u64,
    swapouts: u64,
    compressor_page_count: natural_t,
    throttled_count: natural_t,
    external_page_count: natural_t,
    internal_page_count: natural_t,
    total_uncompressed_pages_in_compressor: u64,
};

pub const XswUsage = extern struct {
    total: u64,
    avail: u64,
    used: u64,
    pagesize: u32,
    encrypted: u32,
};

pub fn sysctlInt(comptime T: type, name: [*:0]const u8) ?T {
    var v: T = 0;
    var len: usize = @sizeOf(T);
    if (sysctlbyname(name, &v, &len, null, 0) != 0) return null;
    return v;
}

pub fn sysctlStr(name: [*:0]const u8, buf: []u8) ?[]const u8 {
    var len: usize = buf.len;
    if (sysctlbyname(name, buf.ptr, &len, null, 0) != 0 or len == 0) return null;
    return std.mem.sliceTo(buf[0..len], 0);
}

// ---------------------------------------------------------------- CoreFoundation

pub const CFTypeRef = *const anyopaque;
pub const CFStringRef = *const anyopaque;
pub const CFDictionaryRef = *const anyopaque;
pub const CFMutableDictionaryRef = *anyopaque;
pub const CFArrayRef = *const anyopaque;
pub const CFNumberRef = *const anyopaque;
pub const CFIndex = isize;

pub extern "c" fn CFRelease(cf: CFTypeRef) void;
pub extern "c" fn CFRetain(cf: CFTypeRef) CFTypeRef;
pub extern "c" fn CFGetTypeID(cf: CFTypeRef) usize;
pub extern "c" fn CFStringGetTypeID() usize;
pub extern "c" fn CFNumberGetTypeID() usize;
pub extern "c" fn CFDictionaryGetTypeID() usize;
pub extern "c" fn CFBooleanGetTypeID() usize;
pub extern "c" fn CFBooleanGetValue(b: CFTypeRef) u8;
pub extern "c" fn CFStringCreateWithCString(alloc: ?*anyopaque, s: [*:0]const u8, enc: u32) ?CFStringRef;
pub extern "c" fn CFStringGetCString(s: CFStringRef, buf: [*]u8, size: CFIndex, enc: u32) u8;
pub extern "c" fn CFDictionaryGetValue(d: CFDictionaryRef, key: *const anyopaque) ?*const anyopaque;
pub extern "c" fn CFDictionaryGetCount(d: CFDictionaryRef) CFIndex;
pub extern "c" fn CFDictionaryCreateMutableCopy(alloc: ?*anyopaque, cap: CFIndex, d: CFDictionaryRef) ?CFMutableDictionaryRef;
pub extern "c" fn CFDictionaryCreateMutable(alloc: ?*anyopaque, cap: CFIndex, kcb: ?*const anyopaque, vcb: ?*const anyopaque) ?CFMutableDictionaryRef;
pub extern "c" fn CFDictionarySetValue(d: CFMutableDictionaryRef, key: *const anyopaque, value: *const anyopaque) void;
pub extern "c" fn CFArrayCreateMutable(alloc: ?*anyopaque, cap: CFIndex, cb: ?*const anyopaque) ?*anyopaque;
pub extern "c" fn CFArrayAppendValue(a: *anyopaque, v: *const anyopaque) void;
pub extern "c" var kCFTypeArrayCallBacks: [64]u8;
pub extern "c" fn CFArrayGetCount(a: CFArrayRef) CFIndex;
pub extern "c" fn CFArrayGetValueAtIndex(a: CFArrayRef, i: CFIndex) ?*const anyopaque;
pub extern "c" fn CFNumberCreate(alloc: ?*anyopaque, ty: CFIndex, v: *const anyopaque) ?CFNumberRef;
pub extern "c" fn CFNumberGetValue(n: CFNumberRef, ty: CFIndex, v: *anyopaque) u8;
pub extern "c" var kCFTypeDictionaryKeyCallBacks: [64]u8;
pub extern "c" var kCFTypeDictionaryValueCallBacks: [64]u8;

pub const utf8: u32 = 0x08000100;
pub const kCFNumberSInt32Type: CFIndex = 3;
pub const kCFNumberSInt64Type: CFIndex = 4;
pub const kCFNumberDoubleType: CFIndex = 13;

/// A CFString constant created once (never released: lives for the process).
pub fn cfstr(s: [*:0]const u8) CFStringRef {
    return CFStringCreateWithCString(null, s, utf8).?;
}

pub fn cfToStr(s: ?*const anyopaque, buf: []u8) []const u8 {
    const x = s orelse return "";
    if (CFGetTypeID(x) != CFStringGetTypeID()) return "";
    if (CFStringGetCString(x, buf.ptr, @intCast(buf.len), utf8) == 0) return "";
    return std.mem.sliceTo(buf, 0);
}

pub fn cfToI64(v: ?*const anyopaque) ?i64 {
    const x = v orelse return null;
    const t = CFGetTypeID(x);
    if (t == CFBooleanGetTypeID()) return CFBooleanGetValue(x);
    if (t != CFNumberGetTypeID()) return null;
    var out: i64 = 0;
    if (CFNumberGetValue(x, kCFNumberSInt64Type, &out) == 0) return null;
    return out;
}

pub fn dictI64(d: CFDictionaryRef, key: CFStringRef) ?i64 {
    return cfToI64(CFDictionaryGetValue(d, key));
}

// ---------------------------------------------------------------- IOKit

pub const io_object_t = mach_port_t;
pub extern "c" fn IOServiceMatching(name: [*:0]const u8) ?CFMutableDictionaryRef;
pub extern "c" fn IOServiceGetMatchingService(main: mach_port_t, matching: ?CFDictionaryRef) io_object_t;
pub extern "c" fn IOServiceGetMatchingServices(main: mach_port_t, matching: ?CFDictionaryRef, it: *io_object_t) kern_return_t;
pub extern "c" fn IOIteratorNext(it: io_object_t) io_object_t;
pub extern "c" fn IOObjectRelease(o: io_object_t) kern_return_t;
pub extern "c" fn IORegistryEntryCreateCFProperty(e: io_object_t, key: CFStringRef, alloc: ?*anyopaque, opts: u32) ?CFTypeRef;
pub extern "c" fn IORegistryEntrySearchCFProperty(e: io_object_t, plane: [*:0]const u8, key: CFStringRef, alloc: ?*anyopaque, opts: u32) ?CFTypeRef;
pub extern "c" fn IORegistryEntryGetChildEntry(e: io_object_t, plane: [*:0]const u8, child: *io_object_t) kern_return_t;

pub extern "c" fn IORegistryEntryGetName(e: io_object_t, name: *[128]u8) kern_return_t;
pub extern "c" fn IOServiceOpen(svc: io_object_t, task: mach_port_t, ty: u32, conn: *io_object_t) kern_return_t;
pub extern "c" fn IOServiceClose(conn: io_object_t) kern_return_t;
pub extern "c" fn IOConnectCallStructMethod(conn: io_object_t, sel: u32, in: *const anyopaque, in_size: usize, out: *anyopaque, out_size: *usize) kern_return_t;

// ---------------------------------------------------------------- SMC
// AppleSMC user client (no root needed), as used by macmon: open the
// "AppleSMCKeysEndpoint" service and call selector 2 with SMCKeyData_t.

pub const SmcKeyData = extern struct {
    key: u32 = 0,
    vers: [8]u8 = @splat(0), // major, minor, build, reserved, u16 release, 2 pad
    plimit: [16]u8 = @splat(0),
    info_size: u32 = 0,
    info_type: u32 = 0,
    info_attr: u8 = 0,
    _pad0: [3]u8 = @splat(0),
    result: u8 = 0,
    status: u8 = 0,
    data8: u8 = 0,
    _pad1: u8 = 0,
    data32: u32 = 0,
    bytes: [32]u8 = @splat(0),
};

comptime {
    if (@sizeOf(SmcKeyData) != 80) @compileError("SMCKeyData_t must be 80 bytes");
}

pub fn fourcc(k: *const [4]u8) u32 {
    return @as(u32, k[0]) << 24 | @as(u32, k[1]) << 16 | @as(u32, k[2]) << 8 | k[3];
}

pub const Smc = struct {
    conn: io_object_t,

    pub fn open() ?Smc {
        var it: io_object_t = 0;
        if (IOServiceGetMatchingServices(0, IOServiceMatching("AppleSMC"), &it) != 0) return null;
        defer _ = IOObjectRelease(it);
        while (true) {
            const o = IOIteratorNext(it);
            if (o == 0) return null;
            defer _ = IOObjectRelease(o);
            var nb: [128]u8 = undefined;
            if (IORegistryEntryGetName(o, &nb) != 0) continue;
            if (!std.mem.eql(u8, std.mem.sliceTo(&nb, 0), "AppleSMCKeysEndpoint")) continue;
            var conn: io_object_t = 0;
            if (IOServiceOpen(o, mach_task_self(), 0, &conn) != 0) return null;
            return .{ .conn = conn };
        }
    }

    pub fn close(s: *Smc) void {
        _ = IOServiceClose(s.conn);
    }

    fn call(s: *Smc, in: *const SmcKeyData) ?SmcKeyData {
        var out = SmcKeyData{};
        var sz: usize = @sizeOf(SmcKeyData);
        if (IOConnectCallStructMethod(s.conn, 2, in, @sizeOf(SmcKeyData), &out, &sz) != 0) return null;
        if (out.result != 0) return null;
        return out;
    }

    /// Key info (size, type) for `key`, or null if the key does not exist.
    pub fn keyInfo(s: *Smc, key: u32) ?[2]u32 {
        const out = s.call(&.{ .key = key, .data8 = 9 }) orelse return null;
        return .{ out.info_size, out.info_type };
    }

    /// The key at `index` (0 .. keyCount), for enumeration.
    pub fn keyAt(s: *Smc, index: u32) ?u32 {
        const out = s.call(&.{ .data8 = 8, .data32 = index }) orelse return null;
        return out.key;
    }

    /// Number of keys ('#KEY', big-endian ui32).
    pub fn keyCount(s: *Smc) u32 {
        const inf = s.keyInfo(fourcc("#KEY")) orelse return 0;
        const out = s.call(&.{ .key = fourcc("#KEY"), .info_size = inf[0], .info_type = inf[1], .data8 = 5 }) orelse return 0;
        return std.mem.readInt(u32, out.bytes[0..4], .big);
    }

    /// Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78'
    /// (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'.
    pub fn readValue(s: *Smc, key: u32, info: [2]u32) ?f64 {
        if (!numericType(info)) return null;
        if (info[1] == fourcc("flt ")) return if (s.readFloat(key, info)) |f| @floatCast(f) else null;
        const out = s.call(&.{ .key = key, .info_size = info[0], .info_type = info[1], .data8 = 5 }) orelse return null;
        const b = out.bytes;
        return switch (info[1]) {
            fourcc("sp78") => @as(f64, @floatFromInt(std.mem.readInt(i16, b[0..2], .big))) / 256,
            fourcc("fpe2") => @as(f64, @floatFromInt(std.mem.readInt(u16, b[0..2], .big))) / 4,
            fourcc("ui8 ") => @floatFromInt(b[0]),
            fourcc("ui16") => @floatFromInt(std.mem.readInt(u16, b[0..2], .big)),
            fourcc("ui32") => @floatFromInt(std.mem.readInt(u32, b[0..4], .big)),
            else => null,
        };
    }

    pub fn numericType(info: [2]u32) bool {
        return switch (info[1]) {
            fourcc("flt ") => info[0] == 4,
            fourcc("sp78"), fourcc("fpe2"), fourcc("ui16") => info[0] == 2,
            fourcc("ui8 ") => info[0] == 1,
            fourcc("ui32") => info[0] == 4,
            else => false,
        };
    }

    /// Read a 'flt ' key (little-endian f32). `info` comes from keyInfo.
    pub fn readFloat(s: *Smc, key: u32, info: [2]u32) ?f32 {
        if (info[0] != 4 or info[1] != fourcc("flt ")) return null;
        const out = s.call(&.{ .key = key, .info_size = info[0], .info_type = info[1], .data8 = 5 }) orelse return null;
        const v: f32 = @bitCast(std.mem.readInt(u32, out.bytes[0..4], .little));
        return if (std.math.isFinite(v)) v else null;
    }
};

// ---------------------------------------------------------------- private (dlsym)

pub const IOReport = struct {
    copyChannelsInGroup: *const fn (?CFStringRef, ?CFStringRef, u64, u64, u64) callconv(.c) ?CFDictionaryRef,
    mergeChannels: *const fn (CFDictionaryRef, CFDictionaryRef, ?CFTypeRef) callconv(.c) void,
    createSubscription: *const fn (?*anyopaque, CFMutableDictionaryRef, *?CFMutableDictionaryRef, u64, ?CFTypeRef) callconv(.c) ?*anyopaque,
    createSamples: *const fn (*anyopaque, CFMutableDictionaryRef, ?CFTypeRef) callconv(.c) ?CFDictionaryRef,
    createSamplesDelta: *const fn (CFDictionaryRef, CFDictionaryRef, ?CFTypeRef) callconv(.c) ?CFDictionaryRef,
    channelGetGroup: *const fn (CFDictionaryRef) callconv(.c) ?CFStringRef,
    channelGetSubGroup: *const fn (CFDictionaryRef) callconv(.c) ?CFStringRef,
    channelGetChannelName: *const fn (CFDictionaryRef) callconv(.c) ?CFStringRef,
    channelGetUnitLabel: *const fn (CFDictionaryRef) callconv(.c) ?CFStringRef,
    simpleGetIntegerValue: *const fn (CFDictionaryRef, i32) callconv(.c) i64,
    stateGetCount: *const fn (CFDictionaryRef) callconv(.c) i32,
    stateGetNameForIndex: *const fn (CFDictionaryRef, i32) callconv(.c) ?CFStringRef,
    stateGetResidency: *const fn (CFDictionaryRef, i32) callconv(.c) i64,

    pub fn load() ?IOReport {
        const h = dlopen("/usr/lib/libIOReport.dylib", 1) orelse return null;
        var r: IOReport = undefined;
        inline for (.{
            .{ "copyChannelsInGroup", "IOReportCopyChannelsInGroup" },
            .{ "mergeChannels", "IOReportMergeChannels" },
            .{ "createSubscription", "IOReportCreateSubscription" },
            .{ "createSamples", "IOReportCreateSamples" },
            .{ "createSamplesDelta", "IOReportCreateSamplesDelta" },
            .{ "channelGetGroup", "IOReportChannelGetGroup" },
            .{ "channelGetSubGroup", "IOReportChannelGetSubGroup" },
            .{ "channelGetChannelName", "IOReportChannelGetChannelName" },
            .{ "channelGetUnitLabel", "IOReportChannelGetUnitLabel" },
            .{ "simpleGetIntegerValue", "IOReportSimpleGetIntegerValue" },
            .{ "stateGetCount", "IOReportStateGetCount" },
            .{ "stateGetNameForIndex", "IOReportStateGetNameForIndex" },
            .{ "stateGetResidency", "IOReportStateGetResidency" },
        }) |p| {
            const sym = dlsym(h, p[1]) orelse return null;
            @field(r, p[0]) = @ptrCast(@alignCast(sym));
        }
        return r;
    }
};

pub const Hid = struct {
    clientCreate: *const fn (?*anyopaque) callconv(.c) ?*anyopaque,
    setMatching: *const fn (*anyopaque, CFDictionaryRef) callconv(.c) c_int,
    copyServices: *const fn (*anyopaque) callconv(.c) ?CFArrayRef,
    serviceCopyProperty: *const fn (*const anyopaque, CFStringRef) callconv(.c) ?CFTypeRef,
    serviceCopyEvent: *const fn (*const anyopaque, i64, i32, i64) callconv(.c) ?CFTypeRef,
    eventGetFloatValue: *const fn (CFTypeRef, i32) callconv(.c) f64,

    pub fn load() ?Hid {
        const h = dlopen("/System/Library/Frameworks/IOKit.framework/IOKit", 1) orelse return null;
        var r: Hid = undefined;
        inline for (.{
            .{ "clientCreate", "IOHIDEventSystemClientCreate" },
            .{ "setMatching", "IOHIDEventSystemClientSetMatching" },
            .{ "copyServices", "IOHIDEventSystemClientCopyServices" },
            .{ "serviceCopyProperty", "IOHIDServiceClientCopyProperty" },
            .{ "serviceCopyEvent", "IOHIDServiceClientCopyEvent" },
            .{ "eventGetFloatValue", "IOHIDEventGetFloatValue" },
        }) |p| {
            const sym = dlsym(h, p[1]) orelse return null;
            @field(r, p[0]) = @ptrCast(@alignCast(sym));
        }
        return r;
    }
};

pub const SC = struct {
    copyAll: *const fn () callconv(.c) ?CFArrayRef,
    getBSDName: *const fn (*const anyopaque) callconv(.c) ?CFStringRef,
    getType: *const fn (*const anyopaque) callconv(.c) ?CFStringRef,

    pub fn load() ?SC {
        const h = dlopen("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", 1) orelse return null;
        return .{
            .copyAll = @ptrCast(@alignCast(dlsym(h, "SCNetworkInterfaceCopyAll") orelse return null)),
            .getBSDName = @ptrCast(@alignCast(dlsym(h, "SCNetworkInterfaceGetBSDName") orelse return null)),
            .getType = @ptrCast(@alignCast(dlsym(h, "SCNetworkInterfaceGetInterfaceType") orelse return null)),
        };
    }
};
