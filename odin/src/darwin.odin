#+build darwin
// macOS FFI: Mach host statistics, sysctl, libproc, notify, CoreFoundation and
// IOKit (linked), plus private IOReport / IOHIDEventSystem / SystemConfiguration
// symbols resolved with dlopen/dlsym at runtime.
package vitals

import "core:c"
import "core:sys/posix"

foreign import mac_libsystem "system:System.framework"
foreign import mac_cf "system:CoreFoundation.framework"
foreign import mac_iokit "system:IOKit.framework"

mach_port_t :: c.uint
natural_t :: c.uint
kern_return_t :: c.int
io_object_t :: mach_port_t

CFTypeRef :: rawptr
CFStringRef :: rawptr
CFDictionaryRef :: rawptr
CFArrayRef :: rawptr
CFIndex :: int

MAC_PROCESSOR_CPU_LOAD_INFO :: 2
MAC_HOST_VM_INFO64 :: 4
MAC_UTF8 :: u32(0x08000100)
kCFNumberSInt32Type :: CFIndex(3)
kCFNumberSInt64Type :: CFIndex(4)

VmStats64 :: struct {
	free_count:                             natural_t,
	active_count:                           natural_t,
	inactive_count:                         natural_t,
	wire_count:                             natural_t,
	zero_fill_count:                        u64,
	reactivations:                          u64,
	pageins:                                u64,
	pageouts:                               u64,
	faults:                                 u64,
	cow_faults:                             u64,
	lookups:                                u64,
	hits:                                   u64,
	purges:                                 u64,
	purgeable_count:                        natural_t,
	speculative_count:                      natural_t,
	decompressions:                         u64,
	compressions:                           u64,
	swapins:                                u64,
	swapouts:                               u64,
	compressor_page_count:                  natural_t,
	throttled_count:                        natural_t,
	external_page_count:                    natural_t,
	internal_page_count:                    natural_t,
	total_uncompressed_pages_in_compressor: u64,
}

XswUsage :: struct {
	total:     u64,
	avail:     u64,
	used:      u64,
	pagesize:  u32,
	encrypted: u32,
}

MacSockAddr :: struct {
	len:    u8,
	family: u8,
	data:   [14]u8,
}

MacIfAddrs :: struct {
	next:    ^MacIfAddrs,
	name:    cstring,
	flags:   c.uint,
	addr:    ^MacSockAddr,
	netmask: ^MacSockAddr,
	dstaddr: ^MacSockAddr,
	data:    rawptr,
}

@(default_calling_convention = "c")
foreign mac_libsystem {
	mach_host_self :: proc() -> mach_port_t ---
	mach_task_self :: proc() -> mach_port_t ---
	mach_port_deallocate :: proc(task: mach_port_t, name: mach_port_t) -> c.int ---
	host_processor_info :: proc(host: mach_port_t, flavor: c.int, out_count: ^natural_t, info: ^[^]c.int, info_count: ^c.uint) -> kern_return_t ---
	host_statistics64 :: proc(host: mach_port_t, flavor: c.int, info: rawptr, count: ^c.uint) -> kern_return_t ---
	vm_deallocate :: proc(task: mach_port_t, addr: uint, size: uint) -> kern_return_t ---
	@(link_name = "getloadavg") mac_getloadavg :: proc(loads: [^]f64, n: c.int) -> c.int ---
	sysctl :: proc(name: [^]c.int, namelen: c.uint, oldp: rawptr, oldlenp: ^uint, newp: rawptr, newlen: uint) -> c.int ---
	sysctlbyname :: proc(name: cstring, oldp: rawptr, oldlenp: ^uint, newp: rawptr, newlen: uint) -> c.int ---
	proc_listallpids :: proc(buf: rawptr, size: c.int) -> c.int ---
	proc_name :: proc(pid: c.int, buf: [^]u8, size: u32) -> c.int ---
	proc_pid_rusage :: proc(pid: c.int, flavor: c.int, buf: ^Rusage_V6) -> c.int ---
	proc_pidinfo :: proc(pid: c.int, flavor: c.int, arg: u64, buf: rawptr, size: c.int) -> c.int ---
	mach_timebase_info :: proc(info: ^Timebase_Info) -> kern_return_t ---
	if_indextoname :: proc(index: c.uint, name: [^]u8) -> cstring ---
	notify_register_check :: proc(name: cstring, token: ^c.int) -> u32 ---
	notify_get_state :: proc(token: c.int, state: ^u64) -> u32 ---
	@(link_name = "getifaddrs") mac_getifaddrs :: proc(ifap: ^^MacIfAddrs) -> c.int ---
	@(link_name = "freeifaddrs") mac_freeifaddrs :: proc(ifa: ^MacIfAddrs) ---
}

@(default_calling_convention = "c")
foreign mac_cf {
	CFRelease :: proc(cf: CFTypeRef) ---
	CFGetTypeID :: proc(cf: CFTypeRef) -> uint ---
	CFStringGetTypeID :: proc() -> uint ---
	CFNumberGetTypeID :: proc() -> uint ---
	CFDictionaryGetTypeID :: proc() -> uint ---
	CFBooleanGetTypeID :: proc() -> uint ---
	CFBooleanGetValue :: proc(b: CFTypeRef) -> u8 ---
	CFStringCreateWithCString :: proc(alloc: rawptr, s: cstring, enc: u32) -> CFStringRef ---
	CFStringGetCString :: proc(s: CFStringRef, buf: [^]u8, size: CFIndex, enc: u32) -> u8 ---
	CFDictionaryGetValue :: proc(d: CFDictionaryRef, key: rawptr) -> rawptr ---
	CFDictionaryGetCount :: proc(d: CFDictionaryRef) -> CFIndex ---
	CFDictionaryCreateMutableCopy :: proc(alloc: rawptr, cap: CFIndex, d: CFDictionaryRef) -> CFDictionaryRef ---
	CFDictionaryCreateMutable :: proc(alloc: rawptr, cap: CFIndex, kcb: rawptr, vcb: rawptr) -> CFDictionaryRef ---
	CFDictionarySetValue :: proc(d: CFDictionaryRef, key: rawptr, value: rawptr) ---
	CFArrayCreateMutable :: proc(alloc: rawptr, cap: CFIndex, cb: rawptr) -> CFArrayRef ---
	CFArrayAppendValue :: proc(a: CFArrayRef, v: rawptr) ---
	CFArrayGetCount :: proc(a: CFArrayRef) -> CFIndex ---
	CFArrayGetValueAtIndex :: proc(a: CFArrayRef, i: CFIndex) -> rawptr ---
	CFNumberCreate :: proc(alloc: rawptr, ty: CFIndex, v: rawptr) -> CFTypeRef ---
	CFNumberGetValue :: proc(n: CFTypeRef, ty: CFIndex, v: rawptr) -> u8 ---
	kCFTypeArrayCallBacks: [64]u8
	kCFTypeDictionaryKeyCallBacks: [64]u8
	kCFTypeDictionaryValueCallBacks: [64]u8
}

@(default_calling_convention = "c")
foreign mac_iokit {
	IOServiceMatching :: proc(name: cstring) -> CFDictionaryRef ---
	IOServiceGetMatchingService :: proc(main: mach_port_t, matching: CFDictionaryRef) -> io_object_t ---
	IOServiceGetMatchingServices :: proc(main: mach_port_t, matching: CFDictionaryRef, it: ^io_object_t) -> kern_return_t ---
	IOIteratorNext :: proc(it: io_object_t) -> io_object_t ---
	IOObjectRelease :: proc(o: io_object_t) -> kern_return_t ---
	IORegistryEntryCreateCFProperty :: proc(e: io_object_t, key: CFStringRef, alloc: rawptr, opts: u32) -> CFTypeRef ---
	IORegistryEntrySearchCFProperty :: proc(e: io_object_t, plane: cstring, key: CFStringRef, alloc: rawptr, opts: u32) -> CFTypeRef ---
	IORegistryEntryGetChildEntry :: proc(e: io_object_t, plane: cstring, child: ^io_object_t) -> kern_return_t ---
	IORegistryEntryGetName :: proc(e: io_object_t, name: ^[128]u8) -> kern_return_t ---
	IOServiceOpen :: proc(svc: io_object_t, task: mach_port_t, ty: u32, conn: ^io_object_t) -> kern_return_t ---
	IOServiceClose :: proc(conn: io_object_t) -> kern_return_t ---
	IOConnectCallStructMethod :: proc(conn: io_object_t, sel: u32, input: rawptr, in_size: uint, output: rawptr, out_size: ^uint) -> kern_return_t ---
}

mac_sysctl_u64 :: proc(name: cstring) -> (u64, bool) {
	v: u64
	l := uint(size_of(u64))
	if sysctlbyname(name, &v, &l, nil, 0) != 0 do return 0, false
	// the kernel may return 4 bytes for int sysctls
	if l == 4 do v &= 0xffff_ffff
	return v, true
}

mac_sysctl_u32 :: proc(name: cstring) -> (u32, bool) {
	v: u32
	l := uint(size_of(u32))
	if sysctlbyname(name, &v, &l, nil, 0) != 0 do return 0, false
	return v, true
}

mac_sysctl_str :: proc(name: cstring, buf: []u8) -> (string, bool) {
	l := uint(len(buf))
	if sysctlbyname(name, raw_data(buf), &l, nil, 0) != 0 || l == 0 do return "", false
	return string(cstring(raw_data(buf))), true
}

// A CFString (caller releases, or keeps for the process lifetime).
cfstr :: proc(s: cstring) -> CFStringRef {
	return CFStringCreateWithCString(nil, s, MAC_UTF8)
}

cf_release :: proc(x: CFTypeRef) {
	if x != nil do CFRelease(x)
}

cf_to_str :: proc(s: rawptr, buf: []u8) -> string {
	if s == nil do return ""
	if CFGetTypeID(s) != CFStringGetTypeID() do return ""
	if CFStringGetCString(s, raw_data(buf), CFIndex(len(buf)), MAC_UTF8) == 0 do return ""
	return string(cstring(raw_data(buf)))
}

cf_to_i64 :: proc(x: rawptr) -> (i64, bool) {
	if x == nil do return 0, false
	t := CFGetTypeID(x)
	if t == CFBooleanGetTypeID() do return i64(CFBooleanGetValue(x)), true
	if t != CFNumberGetTypeID() do return 0, false
	out: i64
	if CFNumberGetValue(x, kCFNumberSInt64Type, &out) == 0 do return 0, false
	return out, true
}

cf_dict_i64 :: proc(d: CFDictionaryRef, key: CFStringRef) -> (i64, bool) {
	return cf_to_i64(CFDictionaryGetValue(d, key))
}

Timebase_Info :: struct {
	numer, denom: u32,
}

// struct rusage_info_v6 (sys/resource.h): a 16-byte UUID, then u64 fields.
// f[k] is the k-th u64: 0 user_time, 1 system_time (mach absolute units),
// 7 phys_footprint, 8 proc_start_abstime, 16/17 diskio bytes read/written,
// 31 billed_energy, 40 energy_nj. Sized past every SDK's v6 so a newer
// kernel's longer struct never overruns it.
Rusage_V6 :: struct {
	uuid: [16]u8,
	f:    [80]u64,
}

// struct proc_bsdshortinfo (PROC_PIDTBSDSHORTINFO = 13), 64 bytes.
Bsd_Short_Info :: struct {
	pid, ppid, pgid, status: u32,
	comm:                    [16]u8,
	flags, uid, gid:         u32,
	ruid, rgid:              u32,
	svuid, svgid:            u32,
	rfu:                     u32,
}
#assert(size_of(Bsd_Short_Info) == 64)

// Every pid, in a buffer grown to what the kernel reports (plus slack for
// processes started meanwhile; a full buffer is grown and asked again).
list_all_pids :: proc(buf: ^[dynamic]c.int) -> []c.int {
	for {
		need := proc_listallpids(nil, 0)
		want := int(max(need, 64) + 64)
		if len(buf) < want do resize(buf, want + want / 4)
		n := proc_listallpids(raw_data(buf^), c.int(len(buf) * size_of(c.int)))
		if n <= 0 do return nil
		k := int(n)
		if k < len(buf) do return buf[:k]
		resize(buf, len(buf) * 2)
	}
}

// ---------------------------------------------------------------- SMC

SmcKeyData :: struct {
	key:       u32,
	vers:      [8]u8,
	plimit:    [16]u8,
	info_size: u32,
	info_type: u32,
	info_attr: u8,
	_pad0:     [3]u8,
	result:    u8,
	status:    u8,
	data8:     u8,
	_pad1:     u8,
	data32:    u32,
	bytes:     [32]u8,
}
#assert(size_of(SmcKeyData) == 80)

fourcc :: proc(k: string) -> u32 {
	return u32(k[0]) << 24 | u32(k[1]) << 16 | u32(k[2]) << 8 | u32(k[3])
}

Smc :: struct {
	conn: io_object_t,
}

smc_open :: proc() -> (Smc, bool) {
	it: io_object_t
	if IOServiceGetMatchingServices(0, IOServiceMatching("AppleSMC"), &it) != 0 do return {}, false
	defer IOObjectRelease(it)
	for {
		o := IOIteratorNext(it)
		if o == 0 do return {}, false
		defer IOObjectRelease(o)
		nb: [128]u8
		if IORegistryEntryGetName(o, &nb) != 0 do continue
		if string(cstring(&nb[0])) != "AppleSMCKeysEndpoint" do continue
		conn: io_object_t
		if IOServiceOpen(o, mach_task_self(), 0, &conn) != 0 do return {}, false
		return Smc{conn}, true
	}
}

smc_close :: proc(s: ^Smc) {
	IOServiceClose(s.conn)
}

@(private = "file")
smc_call :: proc(s: ^Smc, input: ^SmcKeyData) -> (SmcKeyData, bool) {
	out: SmcKeyData
	sz := uint(size_of(SmcKeyData))
	if IOConnectCallStructMethod(s.conn, 2, input, size_of(SmcKeyData), &out, &sz) != 0 do return {}, false
	if out.result != 0 do return {}, false
	return out, true
}

// Key info (size, type) for key, or false if the key does not exist.
smc_key_info :: proc(s: ^Smc, key: u32) -> ([2]u32, bool) {
	inp := SmcKeyData{key = key, data8 = 9}
	out, ok := smc_call(s, &inp)
	if !ok do return {}, false
	return {out.info_size, out.info_type}, true
}

// The key at index (0 .. key count), for enumeration.
smc_key_at :: proc(s: ^Smc, index: u32) -> (u32, bool) {
	inp := SmcKeyData{data8 = 8, data32 = index}
	out, ok := smc_call(s, &inp)
	if !ok do return 0, false
	return out.key, true
}

// Number of keys ('#KEY', big-endian ui32).
smc_key_count :: proc(s: ^Smc) -> u32 {
	inf, ok := smc_key_info(s, fourcc("#KEY"))
	if !ok do return 0
	inp := SmcKeyData{key = fourcc("#KEY"), info_size = inf[0], info_type = inf[1], data8 = 5}
	out, ok2 := smc_call(s, &inp)
	if !ok2 do return 0
	b := out.bytes
	return u32(b[0]) << 24 | u32(b[1]) << 16 | u32(b[2]) << 8 | u32(b[3])
}

smc_numeric_type :: proc(info: [2]u32) -> bool {
	switch info[1] {
	case fourcc("flt "), fourcc("ui32"):
		return info[0] == 4
	case fourcc("sp78"), fourcc("fpe2"), fourcc("ui16"):
		return info[0] == 2
	case fourcc("ui8 "):
		return info[0] == 1
	}
	return false
}

// Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78' (Intel
// temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'.
smc_read_value :: proc(s: ^Smc, key: u32, info: [2]u32) -> (f64, bool) {
	if !smc_numeric_type(info) do return 0, false
	if info[1] == fourcc("flt ") {
		f, ok := smc_read_float(s, key, info)
		return f64(f), ok
	}
	inp := SmcKeyData{key = key, info_size = info[0], info_type = info[1], data8 = 5}
	out, ok := smc_call(s, &inp)
	if !ok do return 0, false
	b := out.bytes
	switch info[1] {
	case fourcc("sp78"):
		return f64(i16(u16(b[0]) << 8 | u16(b[1]))) / 256, true
	case fourcc("fpe2"):
		return f64(u16(b[0]) << 8 | u16(b[1])) / 4, true
	case fourcc("ui8 "):
		return f64(b[0]), true
	case fourcc("ui16"):
		return f64(u16(b[0]) << 8 | u16(b[1])), true
	case fourcc("ui32"):
		return f64(u32(b[0]) << 24 | u32(b[1]) << 16 | u32(b[2]) << 8 | u32(b[3])), true
	}
	return 0, false
}

// Read a 'flt ' key (little-endian f32).
smc_read_float :: proc(s: ^Smc, key: u32, info: [2]u32) -> (f32, bool) {
	if info[0] != 4 || info[1] != fourcc("flt ") do return 0, false
	inp := SmcKeyData{key = key, info_size = info[0], info_type = info[1], data8 = 5}
	out, ok := smc_call(s, &inp)
	if !ok do return 0, false
	v := transmute(f32)get_u32(out.bytes[0:4])
	if v != v || v > 1e30 || v < -1e30 do return 0, false
	return v, true
}

// ---------------------------------------------------------------- private (dlsym)

IOReport :: struct {
	copyChannelsInGroup:   proc "c" (CFStringRef, CFStringRef, u64, u64, u64) -> CFDictionaryRef,
	mergeChannels:         proc "c" (CFDictionaryRef, CFDictionaryRef, CFTypeRef),
	createSubscription:    proc "c" (rawptr, CFDictionaryRef, ^CFDictionaryRef, u64, CFTypeRef) -> rawptr,
	createSamples:         proc "c" (rawptr, CFDictionaryRef, CFTypeRef) -> CFDictionaryRef,
	createSamplesDelta:    proc "c" (CFDictionaryRef, CFDictionaryRef, CFTypeRef) -> CFDictionaryRef,
	channelGetGroup:       proc "c" (CFDictionaryRef) -> CFStringRef,
	channelGetSubGroup:    proc "c" (CFDictionaryRef) -> CFStringRef,
	channelGetChannelName: proc "c" (CFDictionaryRef) -> CFStringRef,
	channelGetUnitLabel:   proc "c" (CFDictionaryRef) -> CFStringRef,
	simpleGetIntegerValue: proc "c" (CFDictionaryRef, i32) -> i64,
	stateGetCount:         proc "c" (CFDictionaryRef) -> i32,
	stateGetNameForIndex:  proc "c" (CFDictionaryRef, i32) -> CFStringRef,
	stateGetResidency:     proc "c" (CFDictionaryRef, i32) -> i64,
}

@(private = "file")
dl_sym :: proc(h: posix.Symbol_Table, name: cstring, out: ^rawptr) -> bool {
	p := posix.dlsym(h, name)
	out^ = p
	return p != nil
}

ioreport_load :: proc() -> (r: IOReport, ok: bool) {
	h := posix.dlopen("/usr/lib/libIOReport.dylib", {.LAZY})
	if h == nil do return
	dl_sym(h, "IOReportCopyChannelsInGroup", cast(^rawptr)&r.copyChannelsInGroup) or_return
	dl_sym(h, "IOReportMergeChannels", cast(^rawptr)&r.mergeChannels) or_return
	dl_sym(h, "IOReportCreateSubscription", cast(^rawptr)&r.createSubscription) or_return
	dl_sym(h, "IOReportCreateSamples", cast(^rawptr)&r.createSamples) or_return
	dl_sym(h, "IOReportCreateSamplesDelta", cast(^rawptr)&r.createSamplesDelta) or_return
	dl_sym(h, "IOReportChannelGetGroup", cast(^rawptr)&r.channelGetGroup) or_return
	dl_sym(h, "IOReportChannelGetSubGroup", cast(^rawptr)&r.channelGetSubGroup) or_return
	dl_sym(h, "IOReportChannelGetChannelName", cast(^rawptr)&r.channelGetChannelName) or_return
	dl_sym(h, "IOReportChannelGetUnitLabel", cast(^rawptr)&r.channelGetUnitLabel) or_return
	dl_sym(h, "IOReportSimpleGetIntegerValue", cast(^rawptr)&r.simpleGetIntegerValue) or_return
	dl_sym(h, "IOReportStateGetCount", cast(^rawptr)&r.stateGetCount) or_return
	dl_sym(h, "IOReportStateGetNameForIndex", cast(^rawptr)&r.stateGetNameForIndex) or_return
	dl_sym(h, "IOReportStateGetResidency", cast(^rawptr)&r.stateGetResidency) or_return
	return r, true
}

Hid :: struct {
	clientCreate:        proc "c" (rawptr) -> rawptr,
	setMatching:         proc "c" (rawptr, CFDictionaryRef) -> c.int,
	copyServices:        proc "c" (rawptr) -> CFArrayRef,
	serviceCopyProperty: proc "c" (rawptr, CFStringRef) -> CFTypeRef,
	serviceCopyEvent:    proc "c" (rawptr, i64, i32, i64) -> CFTypeRef,
	eventGetFloatValue:  proc "c" (CFTypeRef, i32) -> f64,
}

hid_load :: proc() -> (r: Hid, ok: bool) {
	h := posix.dlopen("/System/Library/Frameworks/IOKit.framework/IOKit", {.LAZY})
	if h == nil do return
	dl_sym(h, "IOHIDEventSystemClientCreate", cast(^rawptr)&r.clientCreate) or_return
	dl_sym(h, "IOHIDEventSystemClientSetMatching", cast(^rawptr)&r.setMatching) or_return
	dl_sym(h, "IOHIDEventSystemClientCopyServices", cast(^rawptr)&r.copyServices) or_return
	dl_sym(h, "IOHIDServiceClientCopyProperty", cast(^rawptr)&r.serviceCopyProperty) or_return
	dl_sym(h, "IOHIDServiceClientCopyEvent", cast(^rawptr)&r.serviceCopyEvent) or_return
	dl_sym(h, "IOHIDEventGetFloatValue", cast(^rawptr)&r.eventGetFloatValue) or_return
	return r, true
}

SC :: struct {
	copyAll:    proc "c" () -> CFArrayRef,
	getBSDName: proc "c" (rawptr) -> CFStringRef,
	getType:    proc "c" (rawptr) -> CFStringRef,
}

sc_load :: proc() -> (r: SC, ok: bool) {
	h := posix.dlopen("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", {.LAZY})
	if h == nil do return
	dl_sym(h, "SCNetworkInterfaceCopyAll", cast(^rawptr)&r.copyAll) or_return
	dl_sym(h, "SCNetworkInterfaceGetBSDName", cast(^rawptr)&r.getBSDName) or_return
	dl_sym(h, "SCNetworkInterfaceGetInterfaceType", cast(^rawptr)&r.getType) or_return
	return r, true
}
