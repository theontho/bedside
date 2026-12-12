package vitals

// Stub for non-Windows native targets (Linux).

actual object WinApi {
    actual fun tickCountMs(): Long = 0L
    actual fun cpuName(): String? = null
    actual fun processorCount(): Int = 1
    actual fun cpuTimes(maxCores: Int): LongArray? = null
    actual fun cpuMhz(nCores: Int): Double? = null
    actual fun memInfo(): LongArray? = null
    actual fun battery(): IntArray? = null
    actual fun diskOpen(driveIndex: Int): Long = 0L
    actual fun diskClose(handle: Long) {}
    actual fun diskPerf(handle: Long, out: LongArray): Boolean = false
    actual fun netTable(): List<WinNetRow> = emptyList()
    actual fun netEntry(luid: Long, out: LongArray): Boolean = false
    actual fun ipv4ByIndex(): List<Pair<Int, String>> = emptyList()
    actual fun fixedDrives(): List<WinDrive> = emptyList()
    actual fun scanProcs(): List<WinProc>? = null
}
