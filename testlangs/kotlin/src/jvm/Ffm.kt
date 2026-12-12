package vitals

import java.lang.foreign.Arena
import java.lang.foreign.FunctionDescriptor
import java.lang.foreign.Linker
import java.lang.foreign.MemoryLayout
import java.lang.foreign.MemorySegment
import java.lang.foreign.SymbolLookup
import java.lang.foreign.ValueLayout
import java.lang.invoke.MethodHandle

// Foreign Function & Memory helpers for the JVM build: libc downcalls by
// name, C strings from byte strings, and per-OS constants.

object Ffm {
    val linker: Linker = Linker.nativeLinker()
    val libc: SymbolLookup = linker.defaultLookup()
    val isMac: Boolean = System.getProperty("os.name").lowercase().contains("mac")
    val isLinux: Boolean = System.getProperty("os.name").lowercase().contains("linux")
    val isWindows: Boolean = System.getProperty("os.name").lowercase().contains("win")

    val I: ValueLayout.OfInt = ValueLayout.JAVA_INT
    val J: ValueLayout.OfLong = ValueLayout.JAVA_LONG
    val P: java.lang.foreign.AddressLayout = ValueLayout.ADDRESS
    val S: ValueLayout.OfShort = ValueLayout.JAVA_SHORT
    val B: ValueLayout.OfByte = ValueLayout.JAVA_BYTE
    val D: ValueLayout.OfDouble = ValueLayout.JAVA_DOUBLE
    val IU: ValueLayout.OfInt = ValueLayout.JAVA_INT_UNALIGNED
    val JU: ValueLayout.OfLong = ValueLayout.JAVA_LONG_UNALIGNED
    val SU: ValueLayout.OfShort = ValueLayout.JAVA_SHORT_UNALIGNED

    private val cache = HashMap<String, MethodHandle?>()
    private val libs = HashMap<String, SymbolLookup?>()

    /** Load a native library (e.g. "kernel32.dll") into the global arena, cached. */
    fun lib(name: String): SymbolLookup? = synchronized(libs) {
        libs.getOrPut(name) {
            try { SymbolLookup.libraryLookup(name, Arena.global()) } catch (_: Throwable) { null }
        }
    }

    /** A downcall handle in a named native library, or null. */
    fun fnLib(libName: String, name: String, fd: FunctionDescriptor, vararg opts: Linker.Option): MethodHandle? = synchronized(cache) {
        val key = "$libName:$name:$fd:${opts.size}"
        cache.getOrPut(key) {
            lib(libName)?.find(name)?.map { linker.downcallHandle(it, fd, *opts) }?.orElse(null)
        }
    }

    /** NUL-terminated UTF-16LE wide string for Win32 *W APIs. */
    fun wstr(a: Arena, s: String): MemorySegment {
        val m = a.allocate((s.length.toLong() + 1) * 2, 2)
        for (i in s.indices) m.set(SU, i.toLong() * 2, s[i].code.toShort())
        m.set(SU, s.length.toLong() * 2, 0)
        return m
    }

    /** Read a NUL-terminated UTF-16LE wide string (up to maxChars) into a Java String. */
    fun fromWstr(m: MemorySegment, off: Long = 0L, maxChars: Int = 4096): String {
        val sb = StringBuilder()
        var i = 0
        while (i < maxChars && off + i.toLong() * 2 + 2 <= m.byteSize()) {
            val c = m.get(SU, off + i.toLong() * 2).toInt() and 0xffff
            if (c == 0) break
            sb.append(c.toChar())
            i++
        }
        return sb.toString()
    }

    /** A downcall handle for `name` in the default lookup (libc and what is loaded), or null. */
    fun fn(name: String, fd: FunctionDescriptor, vararg opts: Linker.Option): MethodHandle? = synchronized(cache) {
        val key = name + fd.toString() + opts.size
        cache.getOrPut(key) {
            libc.find(name).map { linker.downcallHandle(it, fd, *opts) }.orElse(null)
        }
    }

    /** A downcall handle for a symbol in a library loaded with SymbolLookup.libraryLookup. */
    fun fnIn(lib: SymbolLookup, name: String, fd: FunctionDescriptor): MethodHandle? =
        lib.find(name).map { linker.downcallHandle(it, fd) }.orElse(null)

    fun cstr(a: Arena, s: String): MemorySegment {
        val m = a.allocate(s.length.toLong() + 1)
        for (i in s.indices) m.set(B, i.toLong(), s[i].code.toByte())
        m.set(B, s.length.toLong(), 0)
        return m
    }

    /** A NUL-terminated C string at `p` as a byte string. */
    fun bstrAt(p: MemorySegment, max: Long = 1 shl 20): String {
        if (p.address() == 0L) return ""
        val q = if (p.byteSize() == 0L) p.reinterpret(max) else p
        val sb = StringBuilder()
        var i = 0L
        while (i < q.byteSize()) {
            val b = q.get(B, i).toInt() and 0xff
            if (b == 0) break
            sb.append(b.toChar())
            i++
        }
        return sb.toString()
    }

    fun bytes(m: MemorySegment, off: Long, n: Int): ByteArray {
        val b = ByteArray(n)
        MemorySegment.copy(m, B, off, b, 0, n)
        return b
    }

    // errno: a captured call state
    val ccs: Linker.Option = Linker.Option.captureCallState("errno")
    val ccsLayout: java.lang.foreign.StructLayout = Linker.Option.captureStateLayout()
    val errnoHandle: java.lang.invoke.VarHandle = ccsLayout.varHandle(MemoryLayout.PathElement.groupElement("errno"))
    fun errnoOf(state: MemorySegment): Int = errnoHandle.get(state, 0L) as Int

    // constants that differ between macOS and Linux (x86_64)
    val EINTR = 4
    val EAGAIN = if (isMac) 35 else 11
    val SC_PAGESIZE = if (isMac) 29 else 30
    val CLOCK_THREAD_CPUTIME_ID = if (isMac) 16 else 3
    val CLOCK_MONOTONIC = if (isMac) 6 else 1
    val F_FULLFSYNC = 51
    val O_RDONLY = 0
    val O_RDWR = 2
    val O_CREAT = if (isMac) 0x200 else 0x40
    val O_CLOEXEC = if (isMac) 0x1000000 else 0x80000
    val LOCK_EX = 2
    val LOCK_NB = 4
    val RLIMIT_NOFILE = if (isMac) 8 else 7
}

/** Call a handle that may be absent; null when it is. */
inline fun <T> ffmCall(h: MethodHandle?, f: (MethodHandle) -> T): T? = if (h == null) null else f(h)
