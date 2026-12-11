package vitals

// The thin macOS calls behind collect_macos.zig (MacCollector) and the macOS
// process scan: Mach, notify(3), CoreFoundation, IOKit (the AppleSMC user
// client among them) and the private IOReport / IOHIDEventSystem /
// SystemConfiguration symbols that darwin.zig resolves with dlopen/dlsym.
//
// Handles are plain numbers: CF objects and other pointers are Longs (0 is
// NULL), Mach ports and io_object_t are Ints (0 is MACH_PORT_NULL). Whoever
// gets a handle from a Create/Copy call owns it and calls cfRelease (or
// objectRelease for io objects), exactly as in darwin.zig; Get calls return
// borrowed handles. All the logic (which keys, how values combine, naming)
// is in common code; the actuals only make calls.
//
// Actuals: src/macos (cinterop: platform.CoreFoundation, platform.IOKit,
// dlsym for the private symbols), src/jvm (FFM; macOS at run time) and
// src/linux (a stub: everything fails).

expect object MacApi {
    // ---------------------------------------------------------------- Mach, libc
    fun hostSelf(): Int
    /** mach_port_deallocate(mach_task_self(), port) */
    fun portDeallocate(port: Int)
    /** host_processor_info(PROCESSOR_CPU_LOAD_INFO) into `out` (4 ticks per CPU: user, system, idle, nice; u32 as Int); the CPU count, or -1. */
    fun cpuLoad(host: Int, out: IntArray): Int
    /** host_statistics64(HOST_VM_INFO64) into `out` (152 bytes, struct vm_statistics64); false on failure. */
    fun vmStats(host: Int, out: ByteArray): Boolean
    /** getloadavg(out, 3): how many were read. */
    fun loadavg(out: DoubleArray): Int
    /** sysctl(mib) into buf[0, len): the length read, or -1 (a value larger than len fails, as in C). With len 0: the size needed, or -1. */
    fun sysctlInto(mib: IntArray, buf: ByteArray, len: Int): Long
    /** proc_pid_rusage(pid, flavor) into `out` (u64 fields after the 16-byte UUID; out.size of them at most); false on failure. */
    fun procPidRusage(pid: Int, flavor: Int, out: LongArray): Boolean
    /** proc_name(pid, buf, 64): the name, or null when the call returns <= 0. */
    fun procName64(pid: Int): String?
    fun ifIndexToName(index: Int): String?
    /** notify_register_check: the token, or null. */
    fun notifyRegisterCheck(name: String): Int?
    /** notify_get_state: the state, or null. */
    fun notifyGetState(token: Int): Long?
    fun notifyCancel(token: Int)

    // ---------------------------------------------------------------- CoreFoundation
    /** CFStringCreateWithCString(UTF-8) of a byte string (owned). */
    fun cfstr(s: String): Long
    fun cfRelease(h: Long)
    fun cfIsDict(h: Long): Boolean
    /** darwin.cfToStr: a CFString's UTF-8 bytes when they fit a `cap`-byte buffer with the NUL, else "" (also for non-strings and 0). */
    fun cfToStr(h: Long, cap: Int): String
    /** darwin.cfToI64: CFBoolean 0/1, CFNumber as SInt64 (null when not exact), else null. */
    fun cfToI64(h: Long): Long?
    /** CFDictionaryGetValue (borrowed; 0 when absent). */
    fun dictGet(d: Long, key: Long): Long
    fun dictCount(d: Long): Long
    fun dictMutableCopy(cap: Long, d: Long): Long
    /** CFDictionaryCreateMutable with the CFType key and value callbacks. */
    fun dictCreateMutable(): Long
    fun dictSet(d: Long, key: Long, value: Long)
    /** CFArrayCreateMutable with kCFTypeArrayCallBacks. */
    fun arrayCreateMutable(): Long
    fun arrayAppend(a: Long, v: Long)
    fun arrayCount(a: Long): Long
    /** CFArrayGetValueAtIndex (borrowed). */
    fun arrayAt(a: Long, i: Long): Long
    /** CFNumberCreate(kCFNumberSInt32Type). */
    fun numberI32(v: Int): Long

    // ---------------------------------------------------------------- IOKit
    /** IOServiceMatching(name) (owned unless passed to getMatchingService(s), which consume it). */
    fun serviceMatching(name: String): Long
    /** IOServiceGetMatchingService(kIOMainPortDefault, matching) */
    fun getMatchingService(matching: Long): Int
    /** IOServiceGetMatchingServices: the iterator, or 0 on failure. */
    fun getMatchingServices(matching: Long): Int
    fun iteratorNext(it: Int): Int
    fun objectRelease(o: Int)
    /** IORegistryEntryCreateCFProperty(e, key, NULL, 0) (owned; 0 when absent). */
    fun regCreateProperty(e: Int, key: Long): Long
    /** IORegistryEntrySearchCFProperty(e, plane, key, NULL, opts) (owned). */
    fun regSearchProperty(e: Int, plane: String, key: Long, opts: Int): Long
    /** IORegistryEntryGetChildEntry: the child (owned), or 0. */
    fun regChild(e: Int, plane: String): Int
    /** IORegistryEntryGetName, or null. */
    fun regName(e: Int): String?
    /** IOServiceOpen(svc, mach_task_self(), 0): the connection, or 0. */
    fun serviceOpen(svc: Int): Int
    fun serviceClose(conn: Int)
    /** IOConnectCallStructMethod(conn, sel, input, 80 bytes, output, 80 bytes) == KERN_SUCCESS (SMCKeyData_t). */
    fun smcCall(conn: Int, input: ByteArray, output: ByteArray): Boolean

    // ---------------------------------------------------------------- IOReport (libIOReport.dylib, dlsym)
    /** Load every IOReport symbol darwin.zig uses; false when any is missing. */
    fun iorLoad(): Boolean
    fun iorCopyChannelsInGroup(group: Long, subGroup: Long): Long
    fun iorMergeChannels(a: Long, b: Long)
    /** IOReportCreateSubscription(NULL, chans, &subbed, 0, NULL): the subscription; subbed[0] receives the out dictionary. */
    fun iorCreateSubscription(chans: Long, subbed: LongArray): Long
    fun iorCreateSamples(sub: Long, chans: Long): Long
    fun iorCreateSamplesDelta(a: Long, b: Long): Long
    fun iorChannelGroup(ch: Long): Long
    fun iorChannelName(ch: Long): Long
    fun iorChannelUnit(ch: Long): Long
    fun iorSimpleInt(ch: Long, i: Int): Long
    fun iorStateCount(ch: Long): Int
    fun iorStateName(ch: Long, i: Int): Long
    fun iorStateResidency(ch: Long, i: Int): Long

    // ---------------------------------------------------------------- IOHIDEventSystem (IOKit, dlsym)
    fun hidLoad(): Boolean
    fun hidClientCreate(): Long
    fun hidSetMatching(client: Long, match: Long)
    fun hidCopyServices(client: Long): Long
    fun hidServiceCopyProperty(svc: Long, key: Long): Long
    fun hidServiceCopyEvent(svc: Long, type: Long, options: Int, timeout: Long): Long
    fun hidEventFloat(ev: Long, field: Int): Double

    // ---------------------------------------------------------------- SystemConfiguration (dlsym)
    fun scLoad(): Boolean
    fun scCopyAll(): Long
    fun scBsdName(ifc: Long): Long
    fun scType(ifc: Long): Long
}
