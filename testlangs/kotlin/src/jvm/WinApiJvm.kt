package vitals

import java.lang.foreign.Arena
import java.lang.foreign.FunctionDescriptor
import java.lang.foreign.MemorySegment
import vitals.Ffm.B
import vitals.Ffm.I
import vitals.Ffm.IU
import vitals.Ffm.J
import vitals.Ffm.JU
import vitals.Ffm.P
import vitals.Ffm.SU

// Windows Win32 and Native API implementation for Kotlin/JVM using JDK 27 FFM.
// Zero third-party libraries; only kernel32, ntdll, iphlpapi, powrprof, advapi32.

internal object WinKernel {
    private val getTickCount64H by lazy { Ffm.fnLib("kernel32.dll", "GetTickCount64", FunctionDescriptor.of(J)) }
    private val getActiveProcessorCountH by lazy { Ffm.fnLib("kernel32.dll", "GetActiveProcessorCount", FunctionDescriptor.of(I, I)) }
    private val globalMemoryStatusExH by lazy { Ffm.fnLib("kernel32.dll", "GlobalMemoryStatusEx", FunctionDescriptor.of(I, P)) }
    private val k32GetPerformanceInfoH by lazy { Ffm.fnLib("kernel32.dll", "K32GetPerformanceInfo", FunctionDescriptor.of(I, P, I)) }
    private val getSystemPowerStatusH by lazy { Ffm.fnLib("kernel32.dll", "GetSystemPowerStatus", FunctionDescriptor.of(I, P)) }
    private val createFileWH by lazy { Ffm.fnLib("kernel32.dll", "CreateFileW", FunctionDescriptor.of(J, P, I, I, P, I, I, J)) }
    private val closeHandleH by lazy { Ffm.fnLib("kernel32.dll", "CloseHandle", FunctionDescriptor.of(I, J)) }
    private val deviceIoControlH by lazy { Ffm.fnLib("kernel32.dll", "DeviceIoControl", FunctionDescriptor.of(I, J, I, P, I, P, I, P, P)) }
    private val getLogicalDriveStringsWH by lazy { Ffm.fnLib("kernel32.dll", "GetLogicalDriveStringsW", FunctionDescriptor.of(I, I, P)) }
    private val getDriveTypeWH by lazy { Ffm.fnLib("kernel32.dll", "GetDriveTypeW", FunctionDescriptor.of(I, P)) }
    private val getDiskFreeSpaceExWH by lazy { Ffm.fnLib("kernel32.dll", "GetDiskFreeSpaceExW", FunctionDescriptor.of(I, P, P, P, P)) }
    private val getCurrentProcessH by lazy { Ffm.fnLib("kernel32.dll", "GetCurrentProcess", FunctionDescriptor.of(J)) }
    private val getCurrentThreadH by lazy { Ffm.fnLib("kernel32.dll", "GetCurrentThread", FunctionDescriptor.of(J)) }
    private val getProcessTimesH by lazy { Ffm.fnLib("kernel32.dll", "GetProcessTimes", FunctionDescriptor.of(I, J, P, P, P, P)) }
    private val getThreadTimesH by lazy { Ffm.fnLib("kernel32.dll", "GetThreadTimes", FunctionDescriptor.of(I, J, P, P, P, P)) }
    private val k32GetProcessMemoryInfoH by lazy { Ffm.fnLib("kernel32.dll", "K32GetProcessMemoryInfo", FunctionDescriptor.of(I, J, P, I)) }
    private val getStdHandleH by lazy { Ffm.fnLib("kernel32.dll", "GetStdHandle", FunctionDescriptor.of(J, I)) }
    private val getConsoleModeH by lazy { Ffm.fnLib("kernel32.dll", "GetConsoleMode", FunctionDescriptor.of(I, J, P)) }
    private val setConsoleModeH by lazy { Ffm.fnLib("kernel32.dll", "SetConsoleMode", FunctionDescriptor.of(I, J, I)) }
    private val getConsoleScreenBufferInfoH by lazy { Ffm.fnLib("kernel32.dll", "GetConsoleScreenBufferInfo", FunctionDescriptor.of(I, J, P)) }
    private val setConsoleOutputCPH by lazy { Ffm.fnLib("kernel32.dll", "SetConsoleOutputCP", FunctionDescriptor.of(I, I)) }
    private val setConsoleCPH by lazy { Ffm.fnLib("kernel32.dll", "SetConsoleCP", FunctionDescriptor.of(I, I)) }

    private val ntQuerySystemInformationH by lazy { Ffm.fnLib("ntdll.dll", "NtQuerySystemInformation", FunctionDescriptor.of(I, I, P, I, P)) }
    private val callNtPowerInformationH by lazy { Ffm.fnLib("powrprof.dll", "CallNtPowerInformation", FunctionDescriptor.of(I, I, P, I, P, I)) }
    private val getIfTable2H by lazy { Ffm.fnLib("iphlpapi.dll", "GetIfTable2", FunctionDescriptor.of(I, P)) }
    private val getIfEntry2H by lazy { Ffm.fnLib("iphlpapi.dll", "GetIfEntry2", FunctionDescriptor.of(I, P)) }
    private val freeMibTableH by lazy { Ffm.fnLib("iphlpapi.dll", "FreeMibTable", FunctionDescriptor.ofVoid(P)) }
    private val getIpAddrTableH by lazy { Ffm.fnLib("iphlpapi.dll", "GetIpAddrTable", FunctionDescriptor.of(I, P, P, I)) }
    private val regGetValueWH by lazy { Ffm.fnLib("advapi32.dll", "RegGetValueW", FunctionDescriptor.of(I, J, P, P, I, P, P, P)) }

    private const val INVALID_HANDLE_VALUE = -1L
    private const val FILE_SHARE_READ = 1
    private const val FILE_SHARE_WRITE = 2
    private const val OPEN_EXISTING = 3
    private const val IOCTL_DISK_PERFORMANCE = 0x00070020
    private const val DRIVE_FIXED = 3
    private const val SYS_PROC_INFO = 5
    private const val SYS_CPU_PERF_INFO = 8
    private const val SYS_PAGEFILE_INFO = 18
    private const val PWR_PROC_INFO = 11
    private const val HKEY_LOCAL_MACHINE = 0x80000002L
    private const val RRF_RT_REG_SZ = 0x00000002

    fun tickCountMs(): Long = getTickCount64H?.let { it.invokeExact() as Long } ?: 0L

    fun processorCount(): Int {
        val n = getActiveProcessorCountH?.let { it.invokeExact(0xFFFF) as Int } ?: 0
        return if (n > 0) n else Runtime.getRuntime().availableProcessors().coerceAtLeast(1)
    }

    fun threadCpuNs(): Long = Arena.ofConfined().use { a ->
        val h = getCurrentThreadH?.let { it.invokeExact() as Long } ?: return 0L
        val cr = a.allocate(8)
        val ex = a.allocate(8)
        val kr = a.allocate(8)
        val us = a.allocate(8)
        val ok = getThreadTimesH?.let { it.invokeExact(h, cr, ex, kr, us) as Int } ?: 0
        if (ok == 0) return 0L
        (kr.get(JU, 0) + us.get(JU, 0)) * 100L
    }

    fun rusage(): Rusage = Arena.ofConfined().use { a ->
        val h = getCurrentProcessH?.let { it.invokeExact() as Long } ?: return Rusage(0, 0, 0)
        val cr = a.allocate(8)
        val ex = a.allocate(8)
        val kr = a.allocate(8)
        val us = a.allocate(8)
        var userUs = 0L
        var sysUs = 0L
        if ((getProcessTimesH?.let { it.invokeExact(h, cr, ex, kr, us) as Int } ?: 0) != 0) {
            userUs = us.get(JU, 0) / 10L
            sysUs = kr.get(JU, 0) / 10L
        }
        var maxRss = 0L
        val pmc = a.allocate(80, 8)
        pmc.set(I, 0, 80)
        if ((k32GetProcessMemoryInfoH?.let { it.invokeExact(h, pmc, 80) as Int } ?: 0) != 0) {
            maxRss = pmc.get(J, 8) // PeakWorkingSetSize
        }
        Rusage(userUs, sysUs, maxRss)
    }

    fun stdHandle(fd: Int): Long {
        val id = when (fd) {
            0 -> -10 // STD_INPUT_HANDLE
            1 -> -11 // STD_OUTPUT_HANDLE
            2 -> -12 // STD_ERROR_HANDLE
            else -> return INVALID_HANDLE_VALUE
        }
        return getStdHandleH?.let { it.invokeExact(id) as Long } ?: INVALID_HANDLE_VALUE
    }

    fun getConsoleMode(handle: Long): Int? {
        if (handle == 0L || handle == INVALID_HANDLE_VALUE) return null
        return Arena.ofConfined().use { a ->
            val m = a.allocate(4)
            if ((getConsoleModeH?.let { it.invokeExact(handle, m) as Int } ?: 0) != 0) m.get(I, 0) else null
        }
    }

    fun setConsoleMode(handle: Long, mode: Int): Boolean {
        if (handle == 0L || handle == INVALID_HANDLE_VALUE) return false
        return (setConsoleModeH?.let { it.invokeExact(handle, mode) as Int } ?: 0) != 0
    }

    fun consoleSize(): IntArray? {
        val h = stdHandle(1)
        if (h == 0L || h == INVALID_HANDLE_VALUE) return null
        return Arena.ofConfined().use { a ->
            val csbi = a.allocate(24, 2)
            if ((getConsoleScreenBufferInfoH?.let { it.invokeExact(h, csbi) as Int } ?: 0) == 0) return null
            val left = csbi.get(SU, 10).toInt()
            val top = csbi.get(SU, 12).toInt()
            val right = csbi.get(SU, 14).toInt()
            val bottom = csbi.get(SU, 16).toInt()
            val cols = right - left + 1
            val rows = bottom - top + 1
            if (cols > 0 && rows > 0) intArrayOf(cols, rows) else null
        }
    }

    fun setUtf8Console() {
        try {
            setConsoleOutputCPH?.let { it.invokeExact(65001) as Int }
            setConsoleCPH?.let { it.invokeExact(65001) as Int }
        } catch (_: Throwable) {}
    }

    fun regString(subKey: String, valueName: String): String? = Arena.ofConfined().use { a ->
        val sk = Ffm.wstr(a, subKey)
        val vn = Ffm.wstr(a, valueName)
        val buf = a.allocate(1024, 2)
        val sz = a.allocate(4)
        sz.set(I, 0, 1024)
        val r = regGetValueWH?.let { it.invokeExact(HKEY_LOCAL_MACHINE, sk, vn, RRF_RT_REG_SZ, MemorySegment.NULL, buf, sz) as Int } ?: -1
        if (r != 0) return null
        jbs(Ffm.fromWstr(buf, 0, 512))
    }

    fun cpuTimes(maxCores: Int): LongArray? = Arena.ofConfined().use { a ->
        val n = processorCount().coerceIn(1, maxCores)
        val stride = 48L
        val buf = a.allocate(n.toLong() * stride, 8)
        val ret = a.allocate(4)
        val st = ntQuerySystemInformationH?.let { it.invokeExact(SYS_CPU_PERF_INFO, buf, n * 48, ret) as Int } ?: -1
        if (st != 0) return null
        val got = minOf(ret.get(I, 0) / 48, n)
        if (got <= 0) return null
        val out = LongArray(got * 3)
        for (i in 0 until got) {
            val off = i.toLong() * stride
            out[i * 3] = buf.get(J, off)          // IdleTime
            out[i * 3 + 1] = buf.get(J, off + 8)  // KernelTime
            out[i * 3 + 2] = buf.get(J, off + 16) // UserTime
        }
        out
    }

    fun cpuMhz(nCores: Int): Double? = Arena.ofConfined().use { a ->
        val n = nCores.coerceAtLeast(1)
        val sz = n * 24
        val buf = a.allocate(sz.toLong(), 4)
        val st = callNtPowerInformationH?.let { it.invokeExact(PWR_PROC_INFO, MemorySegment.NULL, 0, buf, sz) as Int } ?: -1
        if (st != 0) return null
        var sum = 0.0
        var k = 0
        for (i in 0 until n) {
            val mhz = buf.get(I, i.toLong() * 24 + 8).toLong() and 0xffffffffL
            if (mhz > 0) {
                sum += mhz.toDouble()
                k++
            }
        }
        if (k > 0) sum / k else null
    }

    fun memInfo(): LongArray? = Arena.ofConfined().use { a ->
        val ms = a.allocate(64, 8)
        ms.set(I, 0, 64)
        val ok = (globalMemoryStatusExH?.let { it.invokeExact(ms) as Int } ?: 0) != 0
        val out = LongArray(7)
        out[5] = -1L
        if (ok) {
            out[0] = ms.get(J, 8)  // ullTotalPhys
            out[1] = ms.get(J, 16) // ullAvailPhys
        }
        val pi = a.allocate(104, 8)
        pi.set(I, 0, 104)
        if ((k32GetPerformanceInfoH?.let { it.invokeExact(pi, 104) as Int } ?: 0) != 0) {
            out[2] = pi.get(J, 80) // PageSize
            out[3] = pi.get(J, 72) // KernelNonpaged
            out[4] = pi.get(J, 48) // SystemCache
        }
        val pf = a.allocate(4096, 8)
        val ret = a.allocate(4)
        if ((ntQuerySystemInformationH?.let { it.invokeExact(SYS_PAGEFILE_INFO, pf, 4096, ret) as Int } ?: -1) == 0) {
            val got = ret.get(I, 0)
            var swTot = 0L
            var swUsed = 0L
            var off = 0
            while (off + 16 <= got) {
                val next = pf.get(IU, off.toLong())
                val totPages = pf.get(IU, off.toLong() + 4).toLong() and 0xffffffffL
                val usedPages = pf.get(IU, off.toLong() + 8).toLong() and 0xffffffffL
                swTot += totPages * 4096L
                swUsed += usedPages * 4096L
                if (next == 0) break
                off += next
            }
            out[5] = swTot
            out[6] = swUsed
        }
        if (!ok && out[5] < 0L) null else out
    }

    fun battery(): IntArray? = Arena.ofConfined().use { a ->
        val ps = a.allocate(12, 4)
        if ((getSystemPowerStatusH?.let { it.invokeExact(ps) as Int } ?: 0) == 0) return null
        intArrayOf(
            ps.get(B, 0).toInt() and 0xff,
            ps.get(B, 1).toInt() and 0xff,
            ps.get(B, 2).toInt() and 0xff,
            ps.get(I, 4),
        )
    }

    fun diskOpen(driveIndex: Int): Long = Arena.ofConfined().use { a ->
        val path = Ffm.wstr(a, "\\\\.\\PhysicalDrive$driveIndex")
        val h = createFileWH?.let {
            it.invokeExact(path, 0, FILE_SHARE_READ or FILE_SHARE_WRITE, MemorySegment.NULL, OPEN_EXISTING, 0, 0L) as Long
        } ?: INVALID_HANDLE_VALUE
        if (h == INVALID_HANDLE_VALUE) 0L else h
    }

    fun diskClose(handle: Long) {
        if (handle != 0L && handle != INVALID_HANDLE_VALUE) {
            closeHandleH?.let { it.invokeExact(handle) as Int }
        }
    }

    fun diskPerf(handle: Long, out: LongArray): Boolean = Arena.ofConfined().use { a ->
        val dp = a.allocate(88, 8)
        val ret = a.allocate(4)
        val ok = (deviceIoControlH?.let {
            it.invokeExact(handle, IOCTL_DISK_PERFORMANCE, MemorySegment.NULL, 0, dp, 88, ret, MemorySegment.NULL) as Int
        } ?: 0) != 0
        if (!ok) return false
        out[0] = dp.get(J, 0)  // BytesRead
        out[1] = dp.get(J, 8)  // BytesWritten
        out[2] = dp.get(J, 32) // IdleTime
        out[3] = dp.get(J, 56) // QueryTime
        true
    }

    private const val MIB_IF_ROW2_SIZE = 1352L

    fun netTable(): List<WinNetRow> = Arena.ofConfined().use { a ->
        val pp = a.allocate(8, 8)
        val st = getIfTable2H?.let { it.invokeExact(pp) as Int } ?: -1
        if (st != 0) return emptyList()
        val tblPtr = pp.get(P, 0)
        if (tblPtr.address() == 0L) return emptyList()
        try {
            val head = tblPtr.reinterpret(8)
            val count = head.get(I, 0)
            if (count <= 0) return emptyList()
            val full = tblPtr.reinterpret(8L + count.toLong() * MIB_IF_ROW2_SIZE)
            val out = ArrayList<WinNetRow>(count)
            for (i in 0 until count) {
                val base = 8L + i.toLong() * MIB_IF_ROW2_SIZE
                val luid = full.get(JU, base)
                val idx = full.get(IU, base + 8)
                val alias = jbs(Ffm.fromWstr(full, base + 28, 257))
                val type = full.get(IU, base + 1128)
                val flags = full.get(B, base + 1152).toInt() and 0xff
                out.add(WinNetRow(luid, idx, type, flags, alias))
            }
            out
        } finally {
            freeMibTableH?.invokeExact(tblPtr)
        }
    }

    fun netEntry(luid: Long, out: LongArray): Boolean = Arena.ofConfined().use { a ->
        val row = a.allocate(MIB_IF_ROW2_SIZE, 8)
        row.set(J, 0, luid)
        val st = getIfEntry2H?.let { it.invokeExact(row) as Int } ?: -1
        if (st != 0) return false
        out[0] = row.get(JU, 1208) // InOctets
        out[1] = row.get(JU, 1280) // OutOctets
        true
    }

    fun ipv4ByIndex(): List<Pair<Int, String>> = Arena.ofConfined().use { a ->
        val sz = a.allocate(4)
        sz.set(I, 0, 0)
        getIpAddrTableH?.let { it.invokeExact(MemorySegment.NULL, sz, 0) as Int }
        val need = sz.get(I, 0)
        if (need <= 4) return emptyList()
        val buf = a.allocate(need.toLong(), 4)
        val st = getIpAddrTableH?.let { it.invokeExact(buf, sz, 0) as Int } ?: -1
        if (st != 0) return emptyList()
        val count = buf.get(I, 0)
        val out = ArrayList<Pair<Int, String>>(count)
        for (i in 0 until count) {
            val base = 4L + i.toLong() * 24
            if (base + 8 > need) break
            val addr = buf.get(IU, base)
            val idx = buf.get(IU, base + 4)
            val ip = "${addr and 0xff}.${(addr ushr 8) and 0xff}.${(addr ushr 16) and 0xff}.${(addr ushr 24) and 0xff}"
            out.add(idx to ip)
        }
        out
    }

    fun fixedDrives(): List<WinDrive> = Arena.ofConfined().use { a ->
        val buf = a.allocate(512, 2)
        val chars = getLogicalDriveStringsWH?.let { it.invokeExact(255, buf) as Int } ?: 0
        if (chars <= 0) return emptyList()
        val out = ArrayList<WinDrive>()
        val avail = a.allocate(8, 8)
        val total = a.allocate(8, 8)
        val free = a.allocate(8, 8)
        var i = 0
        while (i < chars) {
            val s = Ffm.fromWstr(buf, i.toLong() * 2, chars - i)
            if (s.isEmpty()) break
            i += s.length + 1
            if (s.length >= 2 && s[1] == ':') {
                val ws = Ffm.wstr(a, s)
                val ty = getDriveTypeWH?.let { it.invokeExact(ws) as Int } ?: 0
                if (ty == DRIVE_FIXED) {
                    if ((getDiskFreeSpaceExWH?.let { it.invokeExact(ws, avail, total, free) as Int } ?: 0) != 0) {
                        out.add(WinDrive(s[0], total.get(J, 0), free.get(J, 0), avail.get(J, 0)))
                    }
                }
            }
        }
        out
    }

    fun statvfs(path: String): StatVfs? = Arena.ofConfined().use { a ->
        val ws = Ffm.wstr(a, path.utf8Decode())
        val avail = a.allocate(8, 8)
        val total = a.allocate(8, 8)
        val free = a.allocate(8, 8)
        if ((getDiskFreeSpaceExWH?.let { it.invokeExact(ws, avail, total, free) as Int } ?: 0) == 0) return null
        val blk = 4096L
        StatVfs(blk, total.get(J, 0) / blk, free.get(J, 0) / blk, avail.get(J, 0) / blk, 0L, 0L)
    }

    fun scanProcs(): List<WinProc>? = Arena.ofConfined().use { a ->
        var cap = 256 * 1024
        var buf: MemorySegment
        val ret = a.allocate(4)
        while (true) {
            buf = a.allocate(cap.toLong(), 8)
            val st = ntQuerySystemInformationH?.let { it.invokeExact(SYS_PROC_INFO, buf, cap, ret) as Int } ?: return null
            if (st == 0) break
            // STATUS_INFO_LENGTH_MISMATCH = 0xC0000004
            if (st != 0xC0000004.toInt()) return null
            val need = ret.get(I, 0)
            cap = maxOf(cap * 2, need + 65536)
            if (cap > 64 shl 20) return null
        }
        val got = ret.get(I, 0)
        val out = ArrayList<WinProc>(256)
        var off = 0
        while (off + 256 <= got) {
            val base = off.toLong()
            val next = buf.get(IU, base)
            val nThreads = buf.get(IU, base + 4)
            val userTime = buf.get(JU, base + 40)
            val kernelTime = buf.get(JU, base + 48)
            val nameLenBytes = buf.get(SU, base + 56).toInt() and 0xffff
            val namePtr = buf.get(P, base + 64)
            val pid = buf.get(JU, base + 80).toInt()
            val ws = buf.get(JU, base + 144)
            val rdBytes = buf.get(JU, base + 232)
            val wrBytes = buf.get(JU, base + 240)
            val name = if (nameLenBytes > 0 && namePtr.address() != 0L) {
                val nChars = nameLenBytes / 2
                jbs(Ffm.fromWstr(namePtr.reinterpret(nameLenBytes.toLong()), 0L, nChars))
            } else if (pid == 0) {
                "System Idle Process"
            } else {
                ""
            }
            var runnable = 0
            val threadBase = base + 256
            val maxT = minOf(nThreads, ((if (next > 0) next else (got - off)) - 256) / 80)
            for (t in 0 until maxT) {
                val tState = buf.get(IU, threadBase + t.toLong() * 80 + 68)
                if (tState == 1 || tState == 2) runnable++
            }
            out.add(WinProc(pid, name, runnable, userTime + kernelTime, ws, rdBytes, wrBytes))
            if (next == 0) break
            off += next
        }
        out
    }
}

actual object WinApi {
    actual fun tickCountMs(): Long = WinKernel.tickCountMs()
    actual fun cpuName(): String? = WinKernel.regString("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString")
    actual fun processorCount(): Int = WinKernel.processorCount()
    actual fun cpuTimes(maxCores: Int): LongArray? = WinKernel.cpuTimes(maxCores)
    actual fun cpuMhz(nCores: Int): Double? = WinKernel.cpuMhz(nCores)
    actual fun memInfo(): LongArray? = WinKernel.memInfo()
    actual fun battery(): IntArray? = WinKernel.battery()
    actual fun diskOpen(driveIndex: Int): Long = WinKernel.diskOpen(driveIndex)
    actual fun diskClose(handle: Long) = WinKernel.diskClose(handle)
    actual fun diskPerf(handle: Long, out: LongArray): Boolean = WinKernel.diskPerf(handle, out)
    actual fun netTable(): List<WinNetRow> = WinKernel.netTable()
    actual fun netEntry(luid: Long, out: LongArray): Boolean = WinKernel.netEntry(luid, out)
    actual fun ipv4ByIndex(): List<Pair<Int, String>> = WinKernel.ipv4ByIndex()
    actual fun fixedDrives(): List<WinDrive> = WinKernel.fixedDrives()
    actual fun scanProcs(): List<WinProc>? = WinKernel.scanProcs()
}
