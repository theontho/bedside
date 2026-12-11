package vitals

import kotlinx.cinterop.*
import platform.posix.*

// NvmlLib through dlopen/dlsym (both native targets; on macOS dlopen of
// libnvidia-ml.so.1 simply fails). Function pointers are called through
// typed CFunction pointers.

private typealias F0 = CFunction<() -> Int>
private typealias FP = CFunction<(COpaquePointer?) -> Int>
private typealias FUP = CFunction<(UInt, COpaquePointer?) -> Int>
private typealias FDP = CFunction<(COpaquePointer?, COpaquePointer?) -> Int>
private typealias FDPU = CFunction<(COpaquePointer?, COpaquePointer?, UInt) -> Int>
private typealias FDIP = CFunction<(COpaquePointer?, Int, COpaquePointer?) -> Int>
private typealias FDPP = CFunction<(COpaquePointer?, COpaquePointer?, COpaquePointer?) -> Int>
private typealias FDPPL = CFunction<(COpaquePointer?, COpaquePointer?, COpaquePointer?, ULong) -> Int>

private class NvmlDl(var lib: COpaquePointer?) : NvmlLib {
    private val fns = ArrayList<COpaquePointer>()
    private val scratch: CPointer<ByteVar> = nativeHeap.allocArray(NVML_SCRATCH)

    private fun at(off: Int): COpaquePointer = (scratch + off)!!
    private fun dev(d: Long): COpaquePointer? = d.toCPointer()

    override fun sym(name: String): Int {
        val l = lib ?: return -1
        val p = dlsym(l, name) ?: return -1
        fns.add(p)
        return fns.size - 1
    }

    override fun close() {
        lib?.let { dlclose(it) }
        lib = null
        nativeHeap.free(scratch)
    }

    override fun call0(f: Int): Int = fns[f].reinterpret<F0>()()
    override fun callP(f: Int, off: Int): Int = fns[f].reinterpret<FP>()(at(off))
    override fun callUP(f: Int, a: Int, off: Int): Int = fns[f].reinterpret<FUP>()(a.toUInt(), at(off))
    override fun callDP(f: Int, dev: Long, off: Int): Int = fns[f].reinterpret<FDP>()(dev(dev), at(off))
    override fun callDPU(f: Int, dev: Long, off: Int, n: Int): Int = fns[f].reinterpret<FDPU>()(dev(dev), at(off), n.toUInt())
    override fun callDIP(f: Int, dev: Long, a: Int, off: Int): Int = fns[f].reinterpret<FDIP>()(dev(dev), a, at(off))
    override fun callDPP(f: Int, dev: Long, off1: Int, off2: Int): Int = fns[f].reinterpret<FDPP>()(dev(dev), at(off1), at(off2))
    override fun callDPPL(f: Int, dev: Long, off1: Int, off2: Int, x: Long): Int =
        fns[f].reinterpret<FDPPL>()(dev(dev), at(off1), at(off2), x.toULong())

    override fun getI32(off: Int): Int = at(off).reinterpret<IntVar>().pointed.value
    override fun getI64(off: Int): Long = at(off).reinterpret<LongVar>().pointed.value
    override fun setI32(off: Int, v: Int) { at(off).reinterpret<IntVar>().pointed.value = v }
    override fun setI64(off: Int, v: Long) { at(off).reinterpret<LongVar>().pointed.value = v }
    override fun fill(off: Int, n: Int, v: Int) { memset(at(off), v, n.convert()) }
    override fun bytes(off: Int, n: Int): ByteArray = at(off).reinterpret<ByteVar>().readBytes(n)
}

actual fun nvmlOpen(name: String): NvmlLib? {
    val lib = dlopen(name, RTLD_LAZY) ?: return null
    return NvmlDl(lib)
}

actual fun lMadvise(addr: Long, len: Long, advice: Int): Boolean =
    madvise(addr.toCPointer<ByteVar>(), len.convert(), advice) == 0

actual fun selfExePath(): String? = Os.readlink("/proc/self/exe")
