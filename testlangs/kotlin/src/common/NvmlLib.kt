package vitals

// The raw NVML library for nvml.zig: dlopen/dlsym on native, FFM
// (SymbolLookup.libraryLookup) on the JVM. Symbols are resolved once into
// indexes; calls are made by argument shape, with out-parameters in a native
// scratch area addressed by byte offset (little-endian, LP64). Device handles
// are pointer values as Long.

interface NvmlLib {
    /** Index of a resolved symbol, or -1 when the library lacks it. */
    fun sym(name: String): Int
    /** dlclose (FFM: close the library's arena). */
    fun close()

    /** f() */
    fun call0(f: Int): Int
    /** f(&out) */
    fun callP(f: Int, off: Int): Int
    /** f(u32, &out) */
    fun callUP(f: Int, a: Int, off: Int): Int
    /** f(dev, &out) */
    fun callDP(f: Int, dev: Long, off: Int): Int
    /** f(dev, buf, u32 len) */
    fun callDPU(f: Int, dev: Long, off: Int, n: Int): Int
    /** f(dev, i32, &out) */
    fun callDIP(f: Int, dev: Long, a: Int, off: Int): Int
    /** f(dev, &a, &b) */
    fun callDPP(f: Int, dev: Long, off1: Int, off2: Int): Int
    /** f(dev, &a, &b, u64) */
    fun callDPPL(f: Int, dev: Long, off1: Int, off2: Int, x: Long): Int

    fun getI32(off: Int): Int
    fun getI64(off: Int): Long
    fun setI32(off: Int, v: Int)
    fun setI64(off: Int, v: Long)
    fun fill(off: Int, n: Int, v: Int)
    fun bytes(off: Int, n: Int): ByteArray
}

/** Size of the scratch area every NvmlLib provides. */
const val NVML_SCRATCH = 16640

/** dlopen(name, RTLD_LAZY) and a scratch area, or null. */
expect fun nvmlOpen(name: String): NvmlLib?

/** madvise(addr, len, advice) == 0 (Linux; false elsewhere). */
expect fun lMadvise(addr: Long, len: Long, advice: Int): Boolean

/** The running executable for the RAPL helper search: /proc/self/exe on native; the jar on the JVM. */
expect fun selfExePath(): String?
