package vitals

fun main(args: Array<String>) = vmain(args)

actual val IMPL: String = "kt"

internal actual fun platformCrc32(b: ByteArray, off: Int, len: Int): Long = Crc.crc32Slice8(b, off, len)

internal actual fun latin1(b: ByteArray, off: Int, len: Int): String {
    var i = off
    val end = off + len
    while (i < end && b[i] >= 0) i++
    if (i == end) return b.decodeToString(off, end)
    val ca = CharArray(len)
    for (k in 0 until len) ca[k] = (b[off + k].toInt() and 0xff).toChar()
    return ca.concatToString()
}

actual fun nvmlOpen(name: String): NvmlLib? = null
actual fun lMadvise(addr: Long, len: Long, advice: Int): Boolean = false
actual fun selfExePath(): String? = null

actual object Darwin {
    actual fun sysctl(mib: IntArray): ByteArray? = null
    actual fun sysctlbyname(name: String): ByteArray? = null
    actual fun procPidRusage(pid: Int, flavor: Int): ByteArray? = null
    actual fun procPidinfo(pid: Int, flavor: Int, arg: Long, size: Int): ByteArray? = null
    actual fun listAllPids(): IntArray = IntArray(0)
    actual fun procName(pid: Int): String? = null
    actual fun machTimebase(): LongArray? = null
    actual fun getfsstat(): List<ByteArray> = emptyList()
}

actual object MacApi {
    actual fun hostSelf(): Int = 0
    actual fun portDeallocate(port: Int) {}
    actual fun cpuLoad(host: Int, out: IntArray): Int = -1
    actual fun vmStats(host: Int, out: ByteArray): Boolean = false
    actual fun loadavg(out: DoubleArray): Int = -1
    actual fun sysctlInto(mib: IntArray, buf: ByteArray, len: Int): Long = -1
    actual fun procPidRusage(pid: Int, flavor: Int, out: LongArray): Boolean = false
    actual fun procName64(pid: Int): String? = null
    actual fun ifIndexToName(index: Int): String? = null
    actual fun notifyRegisterCheck(name: String): Int? = null
    actual fun notifyGetState(token: Int): Long? = null
    actual fun notifyCancel(token: Int) {}
    actual fun cfstr(s: String): Long = 0
    actual fun cfRelease(h: Long) {}
    actual fun cfIsDict(h: Long): Boolean = false
    actual fun cfToStr(h: Long, cap: Int): String = ""
    actual fun cfToI64(h: Long): Long? = null
    actual fun dictGet(d: Long, key: Long): Long = 0
    actual fun dictCount(d: Long): Long = 0
    actual fun dictMutableCopy(cap: Long, d: Long): Long = 0
    actual fun dictCreateMutable(): Long = 0
    actual fun dictSet(d: Long, key: Long, value: Long) {}
    actual fun arrayCreateMutable(): Long = 0
    actual fun arrayAppend(a: Long, v: Long) {}
    actual fun arrayCount(a: Long): Long = 0
    actual fun arrayAt(a: Long, i: Long): Long = 0
    actual fun numberI32(v: Int): Long = 0
    actual fun serviceMatching(name: String): Long = 0
    actual fun getMatchingService(matching: Long): Int = 0
    actual fun getMatchingServices(matching: Long): Int = 0
    actual fun iteratorNext(it: Int): Int = 0
    actual fun objectRelease(o: Int) {}
    actual fun regCreateProperty(e: Int, key: Long): Long = 0
    actual fun regSearchProperty(e: Int, plane: String, key: Long, opts: Int): Long = 0
    actual fun regChild(e: Int, plane: String): Int = 0
    actual fun regName(e: Int): String? = null
    actual fun serviceOpen(svc: Int): Int = 0
    actual fun serviceClose(conn: Int) {}
    actual fun smcCall(conn: Int, input: ByteArray, output: ByteArray): Boolean = false
    actual fun iorLoad(): Boolean = false
    actual fun iorCopyChannelsInGroup(group: Long, subGroup: Long): Long = 0
    actual fun iorMergeChannels(a: Long, b: Long) {}
    actual fun iorCreateSubscription(chans: Long, subbed: LongArray): Long = 0
    actual fun iorCreateSamples(sub: Long, chans: Long): Long = 0
    actual fun iorCreateSamplesDelta(a: Long, b: Long): Long = 0
    actual fun iorChannelGroup(ch: Long): Long = 0
    actual fun iorChannelName(ch: Long): Long = 0
    actual fun iorChannelUnit(ch: Long): Long = 0
    actual fun iorSimpleInt(ch: Long, i: Int): Long = 0
    actual fun iorStateCount(ch: Long): Int = 0
    actual fun iorStateName(ch: Long, i: Int): Long = 0
    actual fun iorStateResidency(ch: Long, i: Int): Long = 0
    actual fun hidLoad(): Boolean = false
    actual fun hidClientCreate(): Long = 0
    actual fun hidSetMatching(client: Long, match: Long) {}
    actual fun hidCopyServices(client: Long): Long = 0
    actual fun hidServiceCopyProperty(svc: Long, key: Long): Long = 0
    actual fun hidServiceCopyEvent(svc: Long, type: Long, options: Int, timeout: Long): Long = 0
    actual fun hidEventFloat(ev: Long, field: Int): Double = 0.0
    actual fun scLoad(): Boolean = false
    actual fun scCopyAll(): Long = 0
    actual fun scBsdName(ifc: Long): Long = 0
    actual fun scType(ifc: Long): Long = 0
}
