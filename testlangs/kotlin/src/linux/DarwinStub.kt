package vitals

// TEMPORARY: replaced by the real Darwin actual.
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
