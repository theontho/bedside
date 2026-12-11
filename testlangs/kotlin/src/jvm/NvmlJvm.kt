package vitals

import java.lang.foreign.Arena
import java.lang.foreign.FunctionDescriptor
import java.lang.foreign.MemorySegment
import java.lang.foreign.SymbolLookup
import java.lang.foreign.ValueLayout
import java.lang.invoke.MethodHandle

// NvmlLib through FFM: SymbolLookup.libraryLookup loads the library into a
// shared arena; closing the arena unloads it (dlclose).

private class NvmlFfm(val arena: Arena, val lib: SymbolLookup) : NvmlLib {
    private val I = Ffm.I
    private val J = Ffm.J
    private val P = Ffm.P
    private val syms = ArrayList<MemorySegment>()
    private val handles = HashMap<Long, MethodHandle>()
    private val scratch: MemorySegment = arena.allocate(NVML_SCRATCH.toLong(), 8)

    private fun at(off: Int): MemorySegment = scratch.asSlice(off.toLong())
    private fun dev(d: Long): MemorySegment = MemorySegment.ofAddress(d)

    private fun h(f: Int, shape: Int, fd: () -> FunctionDescriptor): MethodHandle {
        val key = (f.toLong() shl 8) or shape.toLong()
        return handles.getOrPut(key) { Ffm.linker.downcallHandle(syms[f], fd()) }
    }

    override fun sym(name: String): Int {
        val s = lib.find(name).orElse(null) ?: return -1
        syms.add(s)
        return syms.size - 1
    }

    override fun close() {
        try { arena.close() } catch (_: Exception) {}
    }

    override fun call0(f: Int): Int = h(f, 0) { FunctionDescriptor.of(I) }.invokeExact() as Int
    override fun callP(f: Int, off: Int): Int = h(f, 1) { FunctionDescriptor.of(I, P) }.invokeExact(at(off)) as Int
    override fun callUP(f: Int, a: Int, off: Int): Int = h(f, 2) { FunctionDescriptor.of(I, I, P) }.invokeExact(a, at(off)) as Int
    override fun callDP(f: Int, dev: Long, off: Int): Int = h(f, 3) { FunctionDescriptor.of(I, P, P) }.invokeExact(dev(dev), at(off)) as Int
    override fun callDPU(f: Int, dev: Long, off: Int, n: Int): Int =
        h(f, 4) { FunctionDescriptor.of(I, P, P, I) }.invokeExact(dev(dev), at(off), n) as Int
    override fun callDIP(f: Int, dev: Long, a: Int, off: Int): Int =
        h(f, 5) { FunctionDescriptor.of(I, P, I, P) }.invokeExact(dev(dev), a, at(off)) as Int
    override fun callDPP(f: Int, dev: Long, off1: Int, off2: Int): Int =
        h(f, 6) { FunctionDescriptor.of(I, P, P, P) }.invokeExact(dev(dev), at(off1), at(off2)) as Int
    override fun callDPPL(f: Int, dev: Long, off1: Int, off2: Int, x: Long): Int =
        h(f, 7) { FunctionDescriptor.of(I, P, P, P, J) }.invokeExact(dev(dev), at(off1), at(off2), x) as Int

    override fun getI32(off: Int): Int = scratch.get(ValueLayout.JAVA_INT_UNALIGNED, off.toLong())
    override fun getI64(off: Int): Long = scratch.get(ValueLayout.JAVA_LONG_UNALIGNED, off.toLong())
    override fun setI32(off: Int, v: Int) = scratch.set(ValueLayout.JAVA_INT_UNALIGNED, off.toLong(), v)
    override fun setI64(off: Int, v: Long) = scratch.set(ValueLayout.JAVA_LONG_UNALIGNED, off.toLong(), v)
    override fun fill(off: Int, n: Int, v: Int) { scratch.asSlice(off.toLong(), n.toLong()).fill(v.toByte()) }
    override fun bytes(off: Int, n: Int): ByteArray = Ffm.bytes(scratch, off.toLong(), n)
}

actual fun nvmlOpen(name: String): NvmlLib? {
    val arena = Arena.ofShared()
    val lib = try { SymbolLookup.libraryLookup(name, arena) } catch (e: Throwable) {
        arena.close()
        return null
    }
    return NvmlFfm(arena, lib)
}

private val madviseH: MethodHandle? by lazy { Ffm.fn("madvise", FunctionDescriptor.of(Ffm.I, Ffm.P, Ffm.J, Ffm.I)) }

actual fun lMadvise(addr: Long, len: Long, advice: Int): Boolean {
    if (!Ffm.isLinux) return false
    val h = madviseH ?: return false
    return (h.invokeExact(MemorySegment.ofAddress(addr), len, advice) as Int) == 0
}

/** The jar (the JVM's /proc/self/exe is the java binary): vitals-rapl is looked for next to it. */
actual fun selfExePath(): String? = try {
    val src = NvmlFfm::class.java.protectionDomain?.codeSource?.location ?: null
    if (src == null) null else bs(java.io.File(src.toURI()).absolutePath.encodeToByteArray())
} catch (_: Exception) { null }
