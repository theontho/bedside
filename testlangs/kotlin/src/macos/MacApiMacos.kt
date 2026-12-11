package vitals

import kotlinx.cinterop.*
import platform.posix.*
import platform.darwin.*
import platform.CoreFoundation.*
import platform.IOKit.*

// MacApi through cinterop: platform.CoreFoundation and platform.IOKit are
// linked; IOReport, the IOHIDEventSystem client and SystemConfiguration are
// resolved with dlopen/dlsym as darwin.zig does (no SDK stubs for the
// private ones) and called through C function pointers.

private fun Long.cp(): COpaquePointer? = this.toCPointer<CPointed>()
private fun CPointer<*>?.h(): Long = this?.rawValue?.toLong() ?: 0L

private typealias OPtr = COpaquePointer?
private typealias F1 = CPointer<CFunction<(OPtr) -> OPtr>>
private typealias F2 = CPointer<CFunction<(OPtr, OPtr) -> OPtr>>
private typealias F3 = CPointer<CFunction<(OPtr, OPtr, OPtr) -> OPtr>>

private class Ior(
    val copyChannelsInGroup: CPointer<CFunction<(OPtr, OPtr, ULong, ULong, ULong) -> OPtr>>,
    val mergeChannels: CPointer<CFunction<(OPtr, OPtr, OPtr) -> Unit>>,
    val createSubscription: CPointer<CFunction<(OPtr, OPtr, CPointer<COpaquePointerVar>?, ULong, OPtr) -> OPtr>>,
    val createSamples: F3,
    val createSamplesDelta: F3,
    val channelGetGroup: F1,
    val channelGetSubGroup: F1,
    val channelGetChannelName: F1,
    val channelGetUnitLabel: F1,
    val simpleGetIntegerValue: CPointer<CFunction<(OPtr, Int) -> Long>>,
    val stateGetCount: CPointer<CFunction<(OPtr) -> Int>>,
    val stateGetNameForIndex: CPointer<CFunction<(OPtr, Int) -> OPtr>>,
    val stateGetResidency: CPointer<CFunction<(OPtr, Int) -> Long>>,
)

private class Hid(
    val clientCreate: F1,
    val setMatching: CPointer<CFunction<(OPtr, OPtr) -> Int>>,
    val copyServices: F1,
    val serviceCopyProperty: F2,
    val serviceCopyEvent: CPointer<CFunction<(OPtr, Long, Int, Long) -> OPtr>>,
    val eventGetFloatValue: CPointer<CFunction<(OPtr, Int) -> Double>>,
)

private class Sc(val copyAll: CPointer<CFunction<() -> OPtr>>, val getBSDName: F1, val getType: F1)

actual object MacApi {
    private var ior: Ior? = null
    private var hid: Hid? = null
    private var sc: Sc? = null

    private fun <T : CPointed> sym(h: COpaquePointer?, name: String): CPointer<T>? = platform.posix.dlsym(h, name)?.reinterpret()

    // ---------------------------------------------------------------- Mach, libc
    actual fun hostSelf(): Int = mach_host_self().toInt()
    actual fun portDeallocate(port: Int) { mach_port_deallocate(mach_task_self_, port.toUInt()) }

    actual fun cpuLoad(host: Int, out: IntArray): Int = memScoped {
        val ncpu = alloc<UIntVar>()
        val info = alloc<CPointerVar<IntVar>>()
        val cnt = alloc<UIntVar>()
        if (host_processor_info(host.toUInt(), 2, ncpu.ptr, info.ptr, cnt.ptr) != 0) return -1
        val arr = info.value ?: return -1
        val n = minOf(ncpu.value.toInt(), out.size / 4)
        for (i in 0 until n * 4) out[i] = arr[i]
        vm_deallocate(mach_task_self_, arr.rawValue.toLong().toULong(), (cnt.value.toLong() * 4).toULong())
        ncpu.value.toInt()
    }

    actual fun vmStats(host: Int, out: ByteArray): Boolean = memScoped {
        val cnt = alloc<UIntVar>()
        cnt.value = 38u
        out.usePinned { host_statistics64(host.toUInt(), 4, it.addressOf(0).reinterpret(), cnt.ptr) } == 0
    }

    actual fun loadavg(out: DoubleArray): Int = out.usePinned { platform.posix.getloadavg(it.addressOf(0), 3) }

    actual fun sysctlInto(mib: IntArray, buf: ByteArray, len: Int): Long = memScoped {
        val m = allocArray<IntVar>(mib.size)
        for (i in mib.indices) m[i] = mib[i]
        val l = alloc<ULongVar>()
        l.value = len.toULong()
        val r = if (len == 0) sysctl(m, mib.size.convert(), null, l.ptr, null, 0u)
        else buf.usePinned { sysctl(m, mib.size.convert(), it.addressOf(0), l.ptr, null, 0u) }
        if (r != 0) -1L else l.value.toLong()
    }

    private val rbuf = nativeHeap.allocArray<ULongVar>(2 + 80)
    actual fun procPidRusage(pid: Int, flavor: Int, out: LongArray): Boolean {
        if (platform.osx.proc_pid_rusage(pid, flavor, rbuf.reinterpret()) != 0) return false
        val n = minOf(out.size, 80)
        for (i in 0 until n) out[i] = rbuf[2 + i].toLong()
        return true
    }

    actual fun procName64(pid: Int): String? = memScoped {
        val b = allocArray<kotlinx.cinterop.ByteVar>(64)
        val k = platform.osx.proc_name(pid, b, 64u)
        if (k <= 0) null else bs(b.readBytes(k))
    }

    actual fun ifIndexToName(index: Int): String? = memScoped {
        val b = allocArray<kotlinx.cinterop.ByteVar>(32)
        if_indextoname(index.toUInt(), b)?.bstr()
    }

    actual fun notifyRegisterCheck(name: String): Int? = memScoped {
        val t = alloc<IntVar>()
        if (name.withCz { notify_register_check(it, t.ptr) } != 0u) null else t.value
    }
    actual fun notifyGetState(token: Int): Long? = memScoped {
        val st = alloc<ULongVar>()
        if (notify_get_state(token, st.ptr) != 0u) null else st.value.toLong()
    }
    actual fun notifyCancel(token: Int) { notify_cancel(token) }

    // ---------------------------------------------------------------- CoreFoundation
    actual fun cfstr(s: String): Long = s.withCz { CFStringCreateWithCString(null, it, kCFStringEncodingUTF8) }.h()
    actual fun cfRelease(h: Long) { if (h != 0L) CFRelease(h.cp()) }
    actual fun cfIsDict(h: Long): Boolean = h != 0L && CFGetTypeID(h.cp()) == CFDictionaryGetTypeID()

    actual fun cfToStr(h: Long, cap: Int): String {
        if (h == 0L) return ""
        if (CFGetTypeID(h.cp()) != CFStringGetTypeID()) return ""
        memScoped {
            val b = allocArray<kotlinx.cinterop.ByteVar>(cap)
            if (!CFStringGetCString(h.toCPointer(), b, cap.toLong(), kCFStringEncodingUTF8)) return ""
            return b.bstr()
        }
    }

    actual fun cfToI64(h: Long): Long? {
        if (h == 0L) return null
        val t = CFGetTypeID(h.cp())
        if (t == CFBooleanGetTypeID()) return if (CFBooleanGetValue(h.toCPointer())) 1 else 0
        if (t != CFNumberGetTypeID()) return null
        memScoped {
            val v = alloc<LongVar>()
            if (!CFNumberGetValue(h.toCPointer(), kCFNumberSInt64Type, v.ptr)) return null
            return v.value
        }
    }

    actual fun dictGet(d: Long, key: Long): Long = CFDictionaryGetValue(d.toCPointer(), key.cp()).h()
    actual fun dictCount(d: Long): Long = CFDictionaryGetCount(d.toCPointer())
    actual fun dictMutableCopy(cap: Long, d: Long): Long = CFDictionaryCreateMutableCopy(null, cap, d.toCPointer()).h()
    actual fun dictCreateMutable(): Long =
        CFDictionaryCreateMutable(null, 0, kCFTypeDictionaryKeyCallBacks.ptr, kCFTypeDictionaryValueCallBacks.ptr).h()
    actual fun dictSet(d: Long, key: Long, value: Long) { CFDictionarySetValue(d.toCPointer(), key.cp(), value.cp()) }
    actual fun arrayCreateMutable(): Long = CFArrayCreateMutable(null, 0, kCFTypeArrayCallBacks.ptr).h()
    actual fun arrayAppend(a: Long, v: Long) { CFArrayAppendValue(a.toCPointer(), v.cp()) }
    actual fun arrayCount(a: Long): Long = CFArrayGetCount(a.toCPointer())
    actual fun arrayAt(a: Long, i: Long): Long = CFArrayGetValueAtIndex(a.toCPointer(), i).h()
    actual fun numberI32(v: Int): Long = memScoped {
        val x = alloc<IntVar>()
        x.value = v
        CFNumberCreate(null, kCFNumberSInt32Type, x.ptr).h()
    }

    // ---------------------------------------------------------------- IOKit
    actual fun serviceMatching(name: String): Long = IOServiceMatching(name).h()
    actual fun getMatchingService(matching: Long): Int = IOServiceGetMatchingService(0u, matching.toCPointer()).toInt()
    actual fun getMatchingServices(matching: Long): Int = memScoped {
        val it = alloc<UIntVar>()
        if (IOServiceGetMatchingServices(0u, matching.toCPointer(), it.ptr) != 0) 0 else it.value.toInt()
    }
    actual fun iteratorNext(it: Int): Int = IOIteratorNext(it.toUInt()).toInt()
    actual fun objectRelease(o: Int) { IOObjectRelease(o.toUInt()) }
    actual fun regCreateProperty(e: Int, key: Long): Long = IORegistryEntryCreateCFProperty(e.toUInt(), key.toCPointer(), null, 0u).h()
    actual fun regSearchProperty(e: Int, plane: String, key: Long, opts: Int): Long =
        memScoped { IORegistryEntrySearchCFProperty(e.toUInt(), plane.cstr.getPointer(this), key.toCPointer(), null, opts.toUInt()).h() }
    actual fun regChild(e: Int, plane: String): Int = memScoped {
        val c = alloc<UIntVar>()
        if (IORegistryEntryGetChildEntry(e.toUInt(), plane.cstr.getPointer(this), c.ptr) != 0) 0 else c.value.toInt()
    }
    actual fun regName(e: Int): String? = memScoped {
        val b = allocArray<kotlinx.cinterop.ByteVar>(128)
        if (IORegistryEntryGetName(e.toUInt(), b) != 0) null else b.bstr()
    }
    actual fun serviceOpen(svc: Int): Int = memScoped {
        val c = alloc<UIntVar>()
        if (IOServiceOpen(svc.toUInt(), mach_task_self_, 0u, c.ptr) != 0) 0 else c.value.toInt()
    }
    actual fun serviceClose(conn: Int) { IOServiceClose(conn.toUInt()) }
    actual fun smcCall(conn: Int, input: ByteArray, output: ByteArray): Boolean = memScoped {
        val sz = alloc<ULongVar>()
        sz.value = 80u
        input.usePinned { i -> output.usePinned { o -> IOConnectCallStructMethod(conn.toUInt(), 2u, i.addressOf(0), 80u, o.addressOf(0), sz.ptr) } } == 0
    }

    // ---------------------------------------------------------------- IOReport
    actual fun iorLoad(): Boolean {
        if (ior != null) return true
        val h = platform.posix.dlopen("/usr/lib/libIOReport.dylib", 1) ?: return false
        ior = Ior(
            sym(h, "IOReportCopyChannelsInGroup") ?: return false,
            sym(h, "IOReportMergeChannels") ?: return false,
            sym(h, "IOReportCreateSubscription") ?: return false,
            sym(h, "IOReportCreateSamples") ?: return false,
            sym(h, "IOReportCreateSamplesDelta") ?: return false,
            sym(h, "IOReportChannelGetGroup") ?: return false,
            sym(h, "IOReportChannelGetSubGroup") ?: return false,
            sym(h, "IOReportChannelGetChannelName") ?: return false,
            sym(h, "IOReportChannelGetUnitLabel") ?: return false,
            sym(h, "IOReportSimpleGetIntegerValue") ?: return false,
            sym(h, "IOReportStateGetCount") ?: return false,
            sym(h, "IOReportStateGetNameForIndex") ?: return false,
            sym(h, "IOReportStateGetResidency") ?: return false,
        )
        return true
    }
    actual fun iorCopyChannelsInGroup(group: Long, subGroup: Long): Long = ior!!.copyChannelsInGroup(group.cp(), subGroup.cp(), 0u, 0u, 0u).h()
    actual fun iorMergeChannels(a: Long, b: Long) { ior!!.mergeChannels(a.cp(), b.cp(), null) }
    actual fun iorCreateSubscription(chans: Long, subbed: LongArray): Long = memScoped {
        val o = alloc<COpaquePointerVar>()
        o.value = null
        val r = ior!!.createSubscription(null, chans.cp(), o.ptr, 0u, null).h()
        subbed[0] = o.value.h()
        r
    }
    actual fun iorCreateSamples(sub: Long, chans: Long): Long = ior!!.createSamples(sub.cp(), chans.cp(), null).h()
    actual fun iorCreateSamplesDelta(a: Long, b: Long): Long = ior!!.createSamplesDelta(a.cp(), b.cp(), null).h()
    actual fun iorChannelGroup(ch: Long): Long = ior!!.channelGetGroup(ch.cp()).h()
    actual fun iorChannelName(ch: Long): Long = ior!!.channelGetChannelName(ch.cp()).h()
    actual fun iorChannelUnit(ch: Long): Long = ior!!.channelGetUnitLabel(ch.cp()).h()
    actual fun iorSimpleInt(ch: Long, i: Int): Long = ior!!.simpleGetIntegerValue(ch.cp(), i)
    actual fun iorStateCount(ch: Long): Int = ior!!.stateGetCount(ch.cp())
    actual fun iorStateName(ch: Long, i: Int): Long = ior!!.stateGetNameForIndex(ch.cp(), i).h()
    actual fun iorStateResidency(ch: Long, i: Int): Long = ior!!.stateGetResidency(ch.cp(), i)

    // ---------------------------------------------------------------- HID
    actual fun hidLoad(): Boolean {
        if (hid != null) return true
        val h = platform.posix.dlopen("/System/Library/Frameworks/IOKit.framework/IOKit", 1) ?: return false
        hid = Hid(
            sym(h, "IOHIDEventSystemClientCreate") ?: return false,
            sym(h, "IOHIDEventSystemClientSetMatching") ?: return false,
            sym(h, "IOHIDEventSystemClientCopyServices") ?: return false,
            sym(h, "IOHIDServiceClientCopyProperty") ?: return false,
            sym(h, "IOHIDServiceClientCopyEvent") ?: return false,
            sym(h, "IOHIDEventGetFloatValue") ?: return false,
        )
        return true
    }
    actual fun hidClientCreate(): Long = hid!!.clientCreate(null).h()
    actual fun hidSetMatching(client: Long, match: Long) { hid!!.setMatching(client.cp(), match.cp()) }
    actual fun hidCopyServices(client: Long): Long = hid!!.copyServices(client.cp()).h()
    actual fun hidServiceCopyProperty(svc: Long, key: Long): Long = hid!!.serviceCopyProperty(svc.cp(), key.cp()).h()
    actual fun hidServiceCopyEvent(svc: Long, type: Long, options: Int, timeout: Long): Long =
        hid!!.serviceCopyEvent(svc.cp(), type, options, timeout).h()
    actual fun hidEventFloat(ev: Long, field: Int): Double = hid!!.eventGetFloatValue(ev.cp(), field)

    // ---------------------------------------------------------------- SystemConfiguration
    actual fun scLoad(): Boolean {
        if (sc != null) return true
        val h = platform.posix.dlopen("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", 1) ?: return false
        sc = Sc(sym(h, "SCNetworkInterfaceCopyAll") ?: return false, sym(h, "SCNetworkInterfaceGetBSDName") ?: return false, sym(h, "SCNetworkInterfaceGetInterfaceType") ?: return false)
        return true
    }
    actual fun scCopyAll(): Long = sc!!.copyAll().h()
    actual fun scBsdName(ifc: Long): Long = sc!!.getBSDName(ifc.cp()).h()
    actual fun scType(ifc: Long): Long = sc!!.getType(ifc.cp()).h()
}
