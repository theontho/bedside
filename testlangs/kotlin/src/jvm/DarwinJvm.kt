package vitals

import java.lang.foreign.Arena
import java.lang.foreign.FunctionDescriptor
import java.lang.foreign.MemorySegment
import java.lang.invoke.MethodHandle
import vitals.Ffm.I
import vitals.Ffm.J
import vitals.Ffm.P

// darwin.zig's raw calls through FFM (libSystem). Only used on macOS; on
// Linux the symbols are missing and every call returns null / empty.

private fun dfn(name: String, fd: FunctionDescriptor): MethodHandle? =
    if (!Ffm.isMac) null else Ffm.libc.find(name).map { Ffm.linker.downcallHandle(it, fd) }.orElse(null)

actual object Darwin {
    private val sysctlH by lazy { dfn("sysctl", FunctionDescriptor.of(I, P, I, P, P, P, J)) }
    private val sysctlbynameH by lazy { dfn("sysctlbyname", FunctionDescriptor.of(I, P, P, P, P, J)) }
    private val rusageH by lazy { dfn("proc_pid_rusage", FunctionDescriptor.of(I, I, I, P)) }
    private val pidinfoH by lazy { dfn("proc_pidinfo", FunctionDescriptor.of(I, I, I, J, P, I)) }
    private val listH by lazy { dfn("proc_listallpids", FunctionDescriptor.of(I, P, I)) }
    private val tbH by lazy { dfn("mach_timebase_info", FunctionDescriptor.of(I, P)) }
    private val fsstatH by lazy { dfn("getfsstat", FunctionDescriptor.of(I, P, I, I)) }

    private const val ENOMEM = 12

    actual fun sysctl(mib: IntArray): ByteArray? {
        val h = sysctlH ?: return null
        Arena.ofConfined().use { a ->
            val m = a.allocate(4L * mib.size)
            for (i in mib.indices) m.setAtIndex(I, i.toLong(), mib[i])
            val len = a.allocate(8)
            repeat(8) {
                len.set(J, 0, 0L)
                if (h.invokeExact(m, mib.size, MemorySegment.NULL, len, MemorySegment.NULL, 0L) as Int != 0) return null
                val want = len.get(J, 0) + len.get(J, 0) / 8 + 64
                val b = a.allocate(want)
                len.set(J, 0, want)
                if (h.invokeExact(m, mib.size, b, len, MemorySegment.NULL, 0L) as Int == 0) return Ffm.bytes(b, 0, len.get(J, 0).toInt())
            }
        }
        return null
    }

    actual fun sysctlbyname(name: String): ByteArray? {
        val h = sysctlbynameH ?: return null
        Arena.ofConfined().use { a ->
            val cn = Ffm.cstr(a, name)
            val len = a.allocate(8)
            repeat(8) {
                len.set(J, 0, 0L)
                if (h.invokeExact(cn, MemorySegment.NULL, len, MemorySegment.NULL, 0L) as Int != 0) return null
                val want = len.get(J, 0) + 16
                val b = a.allocate(want)
                len.set(J, 0, want)
                if (h.invokeExact(cn, b, len, MemorySegment.NULL, 0L) as Int == 0) return Ffm.bytes(b, 0, len.get(J, 0).toInt())
            }
        }
        return null
    }

    actual fun procPidRusage(pid: Int, flavor: Int): ByteArray? {
        val h = rusageH ?: return null
        Arena.ofConfined().use { a ->
            val b = a.allocate(656)
            if (h.invokeExact(pid, flavor, b) as Int != 0) return null
            return Ffm.bytes(b, 0, 656)
        }
    }

    actual fun procPidinfo(pid: Int, flavor: Int, arg: Long, size: Int): ByteArray? {
        val h = pidinfoH ?: return null
        if (size <= 0) return null
        Arena.ofConfined().use { a ->
            val b = a.allocate(size.toLong())
            if (h.invokeExact(pid, flavor, arg, b, size) as Int != size) return null
            return Ffm.bytes(b, 0, size)
        }
    }

    actual fun listAllPids(): IntArray {
        val h = listH ?: return IntArray(0)
        var cap = 0
        Arena.ofConfined().use { a ->
            while (true) {
                val need = h.invokeExact(MemorySegment.NULL, 0) as Int
                val want = maxOf(need, 64) + 64
                if (cap < want) cap = want + want / 4
                val b = a.allocate(4L * cap)
                val n = h.invokeExact(b, cap * 4) as Int
                if (n <= 0) return IntArray(0)
                if (n < cap) return IntArray(n) { b.getAtIndex(I, it.toLong()) }
                cap *= 2
            }
        }
    }

    actual fun procName(pid: Int): String? = MacApi.procName64(pid)

    actual fun machTimebase(): LongArray? {
        val h = tbH ?: return null
        Arena.ofConfined().use { a ->
            val t = a.allocate(8)
            if (h.invokeExact(t) as Int != 0) return null
            return longArrayOf(t.get(I, 0).toLong() and 0xffffffffL, t.get(I, 4).toLong() and 0xffffffffL)
        }
    }

    actual fun getfsstat(): List<ByteArray> {
        val h = fsstatH ?: return emptyList()
        val sz = 2168
        val n0 = h.invokeExact(MemorySegment.NULL, 0, 2) as Int // MNT_NOWAIT
        if (n0 <= 0) return emptyList()
        val cap = n0 + 8
        Arena.ofConfined().use { a ->
            val b = a.allocate(cap.toLong() * sz)
            val n = h.invokeExact(b, cap * sz, 2) as Int
            if (n <= 0) return emptyList()
            return List(minOf(n, cap)) { Ffm.bytes(b, it.toLong() * sz, sz) }
        }
    }
}
