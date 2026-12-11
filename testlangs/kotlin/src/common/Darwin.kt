package vitals

// darwin.zig's raw calls, returning plain bytes so that the struct layouts
// are decoded once, in common code (little-endian, LP64). Actuals:
// src/macos (cinterop), src/jvm (FFM, macOS at run time), src/linux (a stub:
// never called there). Every function returns null when the call fails.
//
// The macOS collector (collect_macos.zig) adds its own higher-level calls
// (CoreFoundation, IOKit, IOReport, SMC, IOHID) next to these.

expect object Darwin {
    /** sysctl(mib): the whole value (sized by asking first, retried when it grew). */
    fun sysctl(mib: IntArray): ByteArray?
    /** sysctlbyname: the whole value. */
    fun sysctlbyname(name: String): ByteArray?
    /** proc_pid_rusage(pid, flavor): the raw rusage_info struct (16-byte UUID, then u64 fields), 656 bytes. */
    fun procPidRusage(pid: Int, flavor: Int): ByteArray?
    /** proc_pidinfo(pid, flavor, arg, size): the first `size` bytes (null unless the call returned exactly size). */
    fun procPidinfo(pid: Int, flavor: Int, arg: Long, size: Int): ByteArray?
    /** proc_listallpids: every pid (sized by asking first). */
    fun listAllPids(): IntArray
    /** proc_name. */
    fun procName(pid: Int): String?
    /** mach_timebase_info: [numer, denom]. */
    fun machTimebase(): LongArray?
    /** getfsstat(MNT_NOWAIT): every mounted file system's struct statfs (2168 bytes each, 64-bit inode layout). */
    fun getfsstat(): List<ByteArray>
}
