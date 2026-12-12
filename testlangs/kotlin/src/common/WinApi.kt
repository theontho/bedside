package vitals

// Windows system APIs used by CollectWindows, Fs and Procs.
// Actuals: src/jvm/WinApiJvm.kt (FFM to kernel32/ntdll/iphlpapi/powrprof/advapi32/psapi),
// src/linux/WinApiStub.kt and src/macos/WinApiStub.kt (stubs),
// and src/mingw/WinApiMingw.kt (Kotlin/Native mingwX64).

class WinNetRow(
    val luid: Long,
    val index: Int,
    val type: Int,
    val flags: Int,
    val alias: String,
)

class WinDrive(
    val letter: Char,
    val total: Long,
    val free: Long,
    val avail: Long,
)

class WinProc(
    val pid: Int,
    val name: String,
    val runnable: Int,
    val cpuTicks100ns: Long,
    val workingSet: Long,
    val readBytes: Long,
    val writeBytes: Long,
)

expect object WinApi {
    /** GetTickCount64() in milliseconds. */
    fun tickCountMs(): Long

    /** ProcessorNameString from HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0, or null. */
    fun cpuName(): String?

    /** GetActiveProcessorCount(ALL_PROCESSOR_GROUPS), clamped >= 1. */
    fun processorCount(): Int

    /**
     * NtQuerySystemInformation(SystemProcessorPerformanceInformation):
     * flat LongArray of length 3 * nCores: [idle0, kernel0, user0, ...], or null.
     */
    fun cpuTimes(maxCores: Int): LongArray?

    /** CallNtPowerInformation(ProcessorInformation): average CurrentMhz across cores, or null. */
    fun cpuMhz(nCores: Int): Double?

    /**
     * Memory & pagefile stats:
     * [0]=totalPhys, [1]=availPhys, [2]=pageSize (0 if K32GetPerformanceInfo failed),
     * [3]=kernelNonpagedPages, [4]=systemCachePages,
     * [5]=swapTotalBytes (<0 if pagefile query failed), [6]=swapUsedBytes.
     */
    fun memInfo(): LongArray?

    /**
     * GetSystemPowerStatus:
     * [0]=acLineStatus, [1]=batteryFlag, [2]=batteryLifePercent, [3]=batteryLifeTime, or null.
     */
    fun battery(): IntArray?

    /** Open \\.\PhysicalDrive<n> for IOCTL_DISK_PERFORMANCE, returning native handle or 0. */
    fun diskOpen(driveIndex: Int): Long
    fun diskClose(handle: Long)

    /** IOCTL_DISK_PERFORMANCE -> out[0]=bytesRead, out[1]=bytesWritten, out[2]=idleTime, out[3]=queryTime. */
    fun diskPerf(handle: Long, out: LongArray): Boolean

    /** GetIfTable2 rows. */
    fun netTable(): List<WinNetRow>

    /** GetIfEntry2(luid) -> out[0]=inOctets, out[1]=outOctets. */
    fun netEntry(luid: Long, out: LongArray): Boolean

    /** (interfaceIndex, "A.B.C.D") from GetIpAddrTable. */
    fun ipv4ByIndex(): List<Pair<Int, String>>

    /** Fixed drives (C:, D:, ...) with capacity/free/available bytes. */
    fun fixedDrives(): List<WinDrive>

    /** NtQuerySystemInformation(SystemProcessInformation). */
    fun scanProcs(): List<WinProc>?
}
