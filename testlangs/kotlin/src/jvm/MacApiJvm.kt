package vitals

import java.lang.foreign.Arena
import java.lang.foreign.FunctionDescriptor
import java.lang.foreign.MemorySegment
import java.lang.foreign.SymbolLookup
import java.lang.invoke.MethodHandle
import vitals.Ffm.B
import vitals.Ffm.D
import vitals.Ffm.I
import vitals.Ffm.J
import vitals.Ffm.P

// MacApi through FFM: libSystem from the default lookup, CoreFoundation,
// IOKit, libIOReport and SystemConfiguration with SymbolLookup.libraryLookup
// (dlopen of the dyld shared cache paths). Handles are addresses; every
// owned CF object goes back through cfRelease exactly as in the native
// build. Calls that need scratch memory share one global segment, guarded
// by the object's monitor (the collector runs on one thread; this keeps a
// second caller safe).

private fun seg(h: Long): MemorySegment = if (h == 0L) MemorySegment.NULL else MemorySegment.ofAddress(h)

actual object MacApi {
    private fun lib(path: String): SymbolLookup? =
        if (!Ffm.isMac) null else try { SymbolLookup.libraryLookup(path, Arena.global()) } catch (e: Exception) { null }

    private val cf by lazy { lib("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation") }
    private val iokit by lazy { lib("/System/Library/Frameworks/IOKit.framework/IOKit") }

    private fun fnIn(l: SymbolLookup?, name: String, fd: FunctionDescriptor): MethodHandle? =
        l?.find(name)?.map { Ffm.linker.downcallHandle(it, fd) }?.orElse(null)
    private fun sys(name: String, fd: FunctionDescriptor): MethodHandle? = if (!Ffm.isMac) null else fnIn(Ffm.libc, name, fd)
    private fun cfn(name: String, fd: FunctionDescriptor) = fnIn(cf, name, fd)
    private fun iok(name: String, fd: FunctionDescriptor) = fnIn(iokit, name, fd)
    private fun addrOf(l: SymbolLookup?, name: String): MemorySegment = l?.find(name)?.orElse(null) ?: MemorySegment.NULL

    private val scratch: MemorySegment by lazy { Arena.global().allocate(1024, 16) }

    // ---------------------------------------------------------------- Mach, libc
    private val hostSelfH by lazy { sys("mach_host_self", FunctionDescriptor.of(I)) }
    private val portDeallocH by lazy { sys("mach_port_deallocate", FunctionDescriptor.of(I, I, I)) }
    private val taskSelf: Int by lazy {
        val a = if (Ffm.isMac) Ffm.libc.find("mach_task_self_").orElse(null) else null
        a?.reinterpret(4)?.get(I, 0) ?: 0
    }
    private val hpiH by lazy { sys("host_processor_info", FunctionDescriptor.of(I, I, I, P, P, P)) }
    private val vmDeallocH by lazy { sys("vm_deallocate", FunctionDescriptor.of(I, I, J, J)) }
    private val hs64H by lazy { sys("host_statistics64", FunctionDescriptor.of(I, I, I, P, P)) }
    private val loadavgH by lazy { sys("getloadavg", FunctionDescriptor.of(I, P, I)) }
    private val sysctlH by lazy { sys("sysctl", FunctionDescriptor.of(I, P, I, P, P, P, J)) }
    private val rusageH by lazy { sys("proc_pid_rusage", FunctionDescriptor.of(I, I, I, P)) }
    private val procNameH by lazy { sys("proc_name", FunctionDescriptor.of(I, I, P, I)) }
    private val ifNameH by lazy { sys("if_indextoname", FunctionDescriptor.of(P, I, P)) }
    private val notifyRegH by lazy { sys("notify_register_check", FunctionDescriptor.of(I, P, P)) }
    private val notifyStateH by lazy { sys("notify_get_state", FunctionDescriptor.of(I, I, P)) }
    private val notifyCancelH by lazy { sys("notify_cancel", FunctionDescriptor.of(I, I)) }

    actual fun hostSelf(): Int = hostSelfH?.let { it.invokeExact() as Int } ?: 0
    actual fun portDeallocate(port: Int) { portDeallocH?.let { it.invokeExact(taskSelf, port) as Int } }

    @Synchronized actual fun cpuLoad(host: Int, out: IntArray): Int {
        val h = hpiH ?: return -1
        val s = scratch
        if (h.invokeExact(host, 2, s, s.asSlice(8), s.asSlice(16)) as Int != 0) return -1
        val ncpu = s.get(I, 0)
        val arrAddr = s.get(J, 8)
        val cnt = s.get(I, 16).toLong() and 0xffffffffL
        if (arrAddr == 0L) return -1
        val arr = MemorySegment.ofAddress(arrAddr).reinterpret(cnt * 4)
        val n = minOf(ncpu, out.size / 4, (cnt / 4).toInt())
        MemorySegment.copy(arr, I, 0, out, 0, n * 4)
        vmDeallocH?.let { it.invokeExact(taskSelf, arrAddr, cnt * 4) as Int }
        return ncpu
    }

    @Synchronized actual fun vmStats(host: Int, out: ByteArray): Boolean {
        val h = hs64H ?: return false
        val s = scratch
        s.set(I, 0, 38)
        val buf = s.asSlice(16, 152)
        if (h.invokeExact(host, 4, buf, s) as Int != 0) return false
        MemorySegment.copy(buf, B, 0, out, 0, 152)
        return true
    }

    @Synchronized actual fun loadavg(out: DoubleArray): Int {
        val h = loadavgH ?: return -1
        val n = h.invokeExact(scratch, 3) as Int
        if (n > 0) MemorySegment.copy(scratch, D, 0, out, 0, minOf(n, 3))
        return n
    }

    @Synchronized actual fun sysctlInto(mib: IntArray, buf: ByteArray, len: Int): Long {
        val h = sysctlH ?: return -1
        val s = scratch
        for (i in mib.indices) s.setAtIndex(I, i.toLong(), mib[i])
        val lenSeg = s.asSlice(64, 8)
        lenSeg.set(J, 0, len.toLong())
        if (len == 0) {
            if (h.invokeExact(s, mib.size, MemorySegment.NULL, lenSeg, MemorySegment.NULL, 0L) as Int != 0) return -1
            return lenSeg.get(J, 0)
        }
        if (big.byteSize() < len) big = Arena.global().allocate(len.toLong()) // kept: the process list asks for 256 KiB per row
        if (h.invokeExact(s, mib.size, big, lenSeg, MemorySegment.NULL, 0L) as Int != 0) return -1
        val n = lenSeg.get(J, 0)
        MemorySegment.copy(big, B, 0, buf, 0, n.toInt())
        return n
    }
    private var big: MemorySegment = MemorySegment.NULL

    @Synchronized actual fun procPidRusage(pid: Int, flavor: Int, out: LongArray): Boolean {
        val h = rusageH ?: return false
        val b = scratch.asSlice(0, 16 + 8 * 80)
        if (h.invokeExact(pid, flavor, b) as Int != 0) return false
        MemorySegment.copy(b, J, 16, out, 0, minOf(out.size, 80))
        return true
    }

    @Synchronized actual fun procName64(pid: Int): String? {
        val h = procNameH ?: return null
        val k = h.invokeExact(pid, scratch, 64) as Int
        if (k <= 0) return null
        return bs(Ffm.bytes(scratch, 0, k))
    }

    @Synchronized actual fun ifIndexToName(index: Int): String? {
        val h = ifNameH ?: return null
        val r = h.invokeExact(index, scratch) as MemorySegment
        if (r.address() == 0L) return null
        return Ffm.bstrAt(scratch.asSlice(0, 32))
    }

    @Synchronized actual fun notifyRegisterCheck(name: String): Int? {
        val h = notifyRegH ?: return null
        Arena.ofConfined().use { a ->
            if (h.invokeExact(Ffm.cstr(a, name), scratch) as Int != 0) return null
            return scratch.get(I, 0)
        }
    }
    @Synchronized actual fun notifyGetState(token: Int): Long? {
        val h = notifyStateH ?: return null
        if (h.invokeExact(token, scratch) as Int != 0) return null
        return scratch.get(J, 0)
    }
    actual fun notifyCancel(token: Int) { notifyCancelH?.let { it.invokeExact(token) as Int } }

    // ---------------------------------------------------------------- CoreFoundation
    private val cfStrCreateH by lazy { cfn("CFStringCreateWithCString", FunctionDescriptor.of(P, P, P, I)) }
    private val cfReleaseH by lazy { cfn("CFRelease", FunctionDescriptor.ofVoid(P)) }
    private val cfTypeIdH by lazy { cfn("CFGetTypeID", FunctionDescriptor.of(J, P)) }
    private val strTid by lazy { cfn("CFStringGetTypeID", FunctionDescriptor.of(J))?.let { it.invokeExact() as Long } ?: -1L }
    private val numTid by lazy { cfn("CFNumberGetTypeID", FunctionDescriptor.of(J))?.let { it.invokeExact() as Long } ?: -1L }
    private val dictTid by lazy { cfn("CFDictionaryGetTypeID", FunctionDescriptor.of(J))?.let { it.invokeExact() as Long } ?: -1L }
    private val boolTid by lazy { cfn("CFBooleanGetTypeID", FunctionDescriptor.of(J))?.let { it.invokeExact() as Long } ?: -1L }
    private val boolValH by lazy { cfn("CFBooleanGetValue", FunctionDescriptor.of(B, P)) }
    private val strGetH by lazy { cfn("CFStringGetCString", FunctionDescriptor.of(B, P, P, J, I)) }
    private val numGetH by lazy { cfn("CFNumberGetValue", FunctionDescriptor.of(B, P, J, P)) }
    private val dictGetH by lazy { cfn("CFDictionaryGetValue", FunctionDescriptor.of(P, P, P)) }
    private val dictCountH by lazy { cfn("CFDictionaryGetCount", FunctionDescriptor.of(J, P)) }
    private val dictMcH by lazy { cfn("CFDictionaryCreateMutableCopy", FunctionDescriptor.of(P, P, J, P)) }
    private val dictCmH by lazy { cfn("CFDictionaryCreateMutable", FunctionDescriptor.of(P, P, J, P, P)) }
    private val dictSetH by lazy { cfn("CFDictionarySetValue", FunctionDescriptor.ofVoid(P, P, P)) }
    private val arrCmH by lazy { cfn("CFArrayCreateMutable", FunctionDescriptor.of(P, P, J, P)) }
    private val arrAppH by lazy { cfn("CFArrayAppendValue", FunctionDescriptor.ofVoid(P, P)) }
    private val arrCountH by lazy { cfn("CFArrayGetCount", FunctionDescriptor.of(J, P)) }
    private val arrAtH by lazy { cfn("CFArrayGetValueAtIndex", FunctionDescriptor.of(P, P, J)) }
    private val numCreateH by lazy { cfn("CFNumberCreate", FunctionDescriptor.of(P, P, J, P)) }
    private val keyCb by lazy { addrOf(cf, "kCFTypeDictionaryKeyCallBacks") }
    private val valCb by lazy { addrOf(cf, "kCFTypeDictionaryValueCallBacks") }
    private val arrCb by lazy { addrOf(cf, "kCFTypeArrayCallBacks") }
    private const val UTF8 = 0x08000100

    actual fun cfstr(s: String): Long {
        val h = cfStrCreateH ?: return 0
        Arena.ofConfined().use { a -> return (h.invokeExact(MemorySegment.NULL, Ffm.cstr(a, s), UTF8) as MemorySegment).address() }
    }
    actual fun cfRelease(h: Long) { if (h != 0L) cfReleaseH?.invoke(seg(h)) }
    private fun typeId(h: Long): Long = cfTypeIdH!!.invokeExact(seg(h)) as Long
    actual fun cfIsDict(h: Long): Boolean = h != 0L && cfTypeIdH != null && typeId(h) == dictTid

    private val strBuf: MemorySegment by lazy { Arena.global().allocate(256) }
    @Synchronized actual fun cfToStr(h: Long, cap: Int): String {
        if (h == 0L || cfTypeIdH == null) return ""
        if (typeId(h) != strTid) return ""
        val b = if (cap <= 256) strBuf else Arena.global().allocate(cap.toLong())
        if ((strGetH!!.invokeExact(seg(h), b, cap.toLong(), UTF8) as Byte).toInt() == 0) return ""
        return Ffm.bstrAt(b.asSlice(0, cap.toLong()))
    }

    @Synchronized actual fun cfToI64(h: Long): Long? {
        if (h == 0L || cfTypeIdH == null) return null
        val t = typeId(h)
        if (t == boolTid) return (boolValH!!.invokeExact(seg(h)) as Byte).toLong() and 0xff
        if (t != numTid) return null
        if ((numGetH!!.invokeExact(seg(h), 4L, scratch) as Byte).toInt() == 0) return null
        return scratch.get(J, 0)
    }

    actual fun dictGet(d: Long, key: Long): Long = (dictGetH!!.invokeExact(seg(d), seg(key)) as MemorySegment).address()
    actual fun dictCount(d: Long): Long = dictCountH!!.invokeExact(seg(d)) as Long
    actual fun dictMutableCopy(cap: Long, d: Long): Long = (dictMcH!!.invokeExact(MemorySegment.NULL, cap, seg(d)) as MemorySegment).address()
    actual fun dictCreateMutable(): Long = (dictCmH!!.invokeExact(MemorySegment.NULL, 0L, keyCb, valCb) as MemorySegment).address()
    actual fun dictSet(d: Long, key: Long, value: Long) { dictSetH!!.invoke(seg(d), seg(key), seg(value)) }
    actual fun arrayCreateMutable(): Long = (arrCmH!!.invokeExact(MemorySegment.NULL, 0L, arrCb) as MemorySegment).address()
    actual fun arrayAppend(a: Long, v: Long) { arrAppH!!.invoke(seg(a), seg(v)) }
    actual fun arrayCount(a: Long): Long = arrCountH!!.invokeExact(seg(a)) as Long
    actual fun arrayAt(a: Long, i: Long): Long = (arrAtH!!.invokeExact(seg(a), i) as MemorySegment).address()
    @Synchronized actual fun numberI32(v: Int): Long {
        val h = numCreateH ?: return 0
        scratch.set(I, 0, v)
        return (h.invokeExact(MemorySegment.NULL, 3L, scratch) as MemorySegment).address()
    }

    // ---------------------------------------------------------------- IOKit
    private val matchingH by lazy { iok("IOServiceMatching", FunctionDescriptor.of(P, P)) }
    private val getSvcH by lazy { iok("IOServiceGetMatchingService", FunctionDescriptor.of(I, I, P)) }
    private val getSvcsH by lazy { iok("IOServiceGetMatchingServices", FunctionDescriptor.of(I, I, P, P)) }
    private val itNextH by lazy { iok("IOIteratorNext", FunctionDescriptor.of(I, I)) }
    private val objRelH by lazy { iok("IOObjectRelease", FunctionDescriptor.of(I, I)) }
    private val regPropH by lazy { iok("IORegistryEntryCreateCFProperty", FunctionDescriptor.of(P, I, P, P, I)) }
    private val regSearchH by lazy { iok("IORegistryEntrySearchCFProperty", FunctionDescriptor.of(P, I, P, P, P, I)) }
    private val regChildH by lazy { iok("IORegistryEntryGetChildEntry", FunctionDescriptor.of(I, I, P, P)) }
    private val regNameH by lazy { iok("IORegistryEntryGetName", FunctionDescriptor.of(I, I, P)) }
    private val svcOpenH by lazy { iok("IOServiceOpen", FunctionDescriptor.of(I, I, I, I, P)) }
    private val svcCloseH by lazy { iok("IOServiceClose", FunctionDescriptor.of(I, I)) }
    private val structH by lazy { iok("IOConnectCallStructMethod", FunctionDescriptor.of(I, I, I, P, J, P, P)) }

    actual fun serviceMatching(name: String): Long {
        val h = matchingH ?: return 0
        Arena.ofConfined().use { a -> return (h.invokeExact(Ffm.cstr(a, name)) as MemorySegment).address() }
    }
    actual fun getMatchingService(matching: Long): Int = getSvcH?.let { it.invokeExact(0, seg(matching)) as Int } ?: 0
    @Synchronized actual fun getMatchingServices(matching: Long): Int {
        val h = getSvcsH ?: return 0
        if (h.invokeExact(0, seg(matching), scratch) as Int != 0) return 0
        return scratch.get(I, 0)
    }
    actual fun iteratorNext(it: Int): Int = itNextH?.let { h -> h.invokeExact(it) as Int } ?: 0
    actual fun objectRelease(o: Int) { objRelH?.let { it.invokeExact(o) as Int } }
    actual fun regCreateProperty(e: Int, key: Long): Long =
        (regPropH!!.invokeExact(e, seg(key), MemorySegment.NULL, 0) as MemorySegment).address()
    actual fun regSearchProperty(e: Int, plane: String, key: Long, opts: Int): Long {
        Arena.ofConfined().use { a ->
            return (regSearchH!!.invokeExact(e, Ffm.cstr(a, plane), seg(key), MemorySegment.NULL, opts) as MemorySegment).address()
        }
    }
    actual fun regChild(e: Int, plane: String): Int {
        Arena.ofConfined().use { a ->
            val c = a.allocate(4)
            if (regChildH!!.invokeExact(e, Ffm.cstr(a, plane), c) as Int != 0) return 0
            return c.get(I, 0)
        }
    }
    @Synchronized actual fun regName(e: Int): String? {
        val b = scratch.asSlice(0, 128)
        if (regNameH!!.invokeExact(e, b) as Int != 0) return null
        return Ffm.bstrAt(b)
    }
    @Synchronized actual fun serviceOpen(svc: Int): Int {
        if (svcOpenH!!.invokeExact(svc, taskSelf, 0, scratch) as Int != 0) return 0
        return scratch.get(I, 0)
    }
    actual fun serviceClose(conn: Int) { svcCloseH?.let { it.invokeExact(conn) as Int } }
    @Synchronized actual fun smcCall(conn: Int, input: ByteArray, output: ByteArray): Boolean {
        val s = scratch
        val inp = s.asSlice(0, 80)
        val out = s.asSlice(128, 80)
        val sz = s.asSlice(256, 8)
        MemorySegment.copy(input, 0, inp, B, 0, 80)
        out.fill(0)
        sz.set(J, 0, 80L)
        if (structH!!.invokeExact(conn, 2, inp, 80L, out, sz) as Int != 0) return false
        MemorySegment.copy(out, B, 0, output, 0, 80)
        return true
    }

    // ---------------------------------------------------------------- IOReport
    private class Ior(val l: SymbolLookup) {
        fun f(n: String, fd: FunctionDescriptor): MethodHandle = l.find(n).map { Ffm.linker.downcallHandle(it, fd) }.orElseThrow()
        val copyChannelsInGroup = f("IOReportCopyChannelsInGroup", FunctionDescriptor.of(P, P, P, J, J, J))
        val mergeChannels = f("IOReportMergeChannels", FunctionDescriptor.ofVoid(P, P, P))
        val createSubscription = f("IOReportCreateSubscription", FunctionDescriptor.of(P, P, P, P, J, P))
        val createSamples = f("IOReportCreateSamples", FunctionDescriptor.of(P, P, P, P))
        val createSamplesDelta = f("IOReportCreateSamplesDelta", FunctionDescriptor.of(P, P, P, P))
        val channelGetGroup = f("IOReportChannelGetGroup", FunctionDescriptor.of(P, P))
        val channelGetSubGroup = f("IOReportChannelGetSubGroup", FunctionDescriptor.of(P, P))
        val channelGetChannelName = f("IOReportChannelGetChannelName", FunctionDescriptor.of(P, P))
        val channelGetUnitLabel = f("IOReportChannelGetUnitLabel", FunctionDescriptor.of(P, P))
        val simpleGetIntegerValue = f("IOReportSimpleGetIntegerValue", FunctionDescriptor.of(J, P, I))
        val stateGetCount = f("IOReportStateGetCount", FunctionDescriptor.of(I, P))
        val stateGetNameForIndex = f("IOReportStateGetNameForIndex", FunctionDescriptor.of(P, P, I))
        val stateGetResidency = f("IOReportStateGetResidency", FunctionDescriptor.of(J, P, I))
    }
    private var ior: Ior? = null

    actual fun iorLoad(): Boolean {
        if (ior != null) return true
        val l = lib("/usr/lib/libIOReport.dylib") ?: return false
        ior = try { Ior(l) } catch (e: Exception) { null }
        return ior != null
    }
    actual fun iorCopyChannelsInGroup(group: Long, subGroup: Long): Long =
        (ior!!.copyChannelsInGroup.invokeExact(seg(group), seg(subGroup), 0L, 0L, 0L) as MemorySegment).address()
    actual fun iorMergeChannels(a: Long, b: Long) { ior!!.mergeChannels.invoke(seg(a), seg(b), MemorySegment.NULL) }
    @Synchronized actual fun iorCreateSubscription(chans: Long, subbed: LongArray): Long {
        scratch.set(J, 0, 0L)
        val r = (ior!!.createSubscription.invokeExact(MemorySegment.NULL, seg(chans), scratch, 0L, MemorySegment.NULL) as MemorySegment).address()
        subbed[0] = scratch.get(J, 0)
        return r
    }
    actual fun iorCreateSamples(sub: Long, chans: Long): Long =
        (ior!!.createSamples.invokeExact(seg(sub), seg(chans), MemorySegment.NULL) as MemorySegment).address()
    actual fun iorCreateSamplesDelta(a: Long, b: Long): Long =
        (ior!!.createSamplesDelta.invokeExact(seg(a), seg(b), MemorySegment.NULL) as MemorySegment).address()
    actual fun iorChannelGroup(ch: Long): Long = (ior!!.channelGetGroup.invokeExact(seg(ch)) as MemorySegment).address()
    actual fun iorChannelName(ch: Long): Long = (ior!!.channelGetChannelName.invokeExact(seg(ch)) as MemorySegment).address()
    actual fun iorChannelUnit(ch: Long): Long = (ior!!.channelGetUnitLabel.invokeExact(seg(ch)) as MemorySegment).address()
    actual fun iorSimpleInt(ch: Long, i: Int): Long = ior!!.simpleGetIntegerValue.invokeExact(seg(ch), i) as Long
    actual fun iorStateCount(ch: Long): Int = ior!!.stateGetCount.invokeExact(seg(ch)) as Int
    actual fun iorStateName(ch: Long, i: Int): Long = (ior!!.stateGetNameForIndex.invokeExact(seg(ch), i) as MemorySegment).address()
    actual fun iorStateResidency(ch: Long, i: Int): Long = ior!!.stateGetResidency.invokeExact(seg(ch), i) as Long

    // ---------------------------------------------------------------- HID
    private class Hid(val l: SymbolLookup) {
        fun f(n: String, fd: FunctionDescriptor): MethodHandle = l.find(n).map { Ffm.linker.downcallHandle(it, fd) }.orElseThrow()
        val clientCreate = f("IOHIDEventSystemClientCreate", FunctionDescriptor.of(P, P))
        val setMatching = f("IOHIDEventSystemClientSetMatching", FunctionDescriptor.of(I, P, P))
        val copyServices = f("IOHIDEventSystemClientCopyServices", FunctionDescriptor.of(P, P))
        val serviceCopyProperty = f("IOHIDServiceClientCopyProperty", FunctionDescriptor.of(P, P, P))
        val serviceCopyEvent = f("IOHIDServiceClientCopyEvent", FunctionDescriptor.of(P, P, J, I, J))
        val eventGetFloatValue = f("IOHIDEventGetFloatValue", FunctionDescriptor.of(D, P, I))
    }
    private var hid: Hid? = null

    actual fun hidLoad(): Boolean {
        if (hid != null) return true
        val l = iokit ?: return false
        hid = try { Hid(l) } catch (e: Exception) { null }
        return hid != null
    }
    actual fun hidClientCreate(): Long = (hid!!.clientCreate.invokeExact(MemorySegment.NULL) as MemorySegment).address()
    actual fun hidSetMatching(client: Long, match: Long) { hid!!.setMatching.invokeExact(seg(client), seg(match)) as Int }
    actual fun hidCopyServices(client: Long): Long = (hid!!.copyServices.invokeExact(seg(client)) as MemorySegment).address()
    actual fun hidServiceCopyProperty(svc: Long, key: Long): Long =
        (hid!!.serviceCopyProperty.invokeExact(seg(svc), seg(key)) as MemorySegment).address()
    actual fun hidServiceCopyEvent(svc: Long, type: Long, options: Int, timeout: Long): Long =
        (hid!!.serviceCopyEvent.invokeExact(seg(svc), type, options, timeout) as MemorySegment).address()
    actual fun hidEventFloat(ev: Long, field: Int): Double = hid!!.eventGetFloatValue.invokeExact(seg(ev), field) as Double

    // ---------------------------------------------------------------- SystemConfiguration
    private class Sc(val l: SymbolLookup) {
        fun f(n: String, fd: FunctionDescriptor): MethodHandle = l.find(n).map { Ffm.linker.downcallHandle(it, fd) }.orElseThrow()
        val copyAll = f("SCNetworkInterfaceCopyAll", FunctionDescriptor.of(P))
        val getBSDName = f("SCNetworkInterfaceGetBSDName", FunctionDescriptor.of(P, P))
        val getType = f("SCNetworkInterfaceGetInterfaceType", FunctionDescriptor.of(P, P))
    }
    private var sc: Sc? = null

    actual fun scLoad(): Boolean {
        if (sc != null) return true
        val l = lib("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration") ?: return false
        sc = try { Sc(l) } catch (e: Exception) { null }
        return sc != null
    }
    actual fun scCopyAll(): Long = (sc!!.copyAll.invokeExact() as MemorySegment).address()
    actual fun scBsdName(ifc: Long): Long = (sc!!.getBSDName.invokeExact(seg(ifc)) as MemorySegment).address()
    actual fun scType(ifc: Long): Long = (sc!!.getType.invokeExact(seg(ifc)) as MemorySegment).address()
}
