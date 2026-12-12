package vitals

import java.lang.foreign.Arena
import java.lang.foreign.FunctionDescriptor
import java.lang.foreign.Linker
import java.lang.foreign.MemorySegment
import java.lang.invoke.MethodHandle
import vitals.Ffm.I
import vitals.Ffm.J
import vitals.Ffm.P

// Files as plain fds through FFM, as the native build has them (NFile): open
// and openat, pread/read/write straight from and into the Java arrays (no
// FileChannel, no NIO bounce buffer), and a sync that is F_FULLFSYNC on
// macOS (falling back to fsync) and fsync on Linux on the file's own fd.

internal object Fd {
    private val ccs = Ffm.ccs
    // reads and writes of regular files and /proc: short calls, so the arrays are passed in place
    private val crit = Linker.Option.critical(true)

    val openH: MethodHandle by lazy { Ffm.fn("open", FunctionDescriptor.of(I, P, I, I), ccs, Linker.Option.firstVariadicArg(2))!! }
    val openatH: MethodHandle by lazy { Ffm.fn("openat", FunctionDescriptor.of(I, I, P, I, I), ccs, Linker.Option.firstVariadicArg(3))!! }
    val closeH: MethodHandle by lazy { Ffm.fn("close", FunctionDescriptor.of(I, I))!! }
    val preadH: MethodHandle by lazy { Ffm.fn("pread", FunctionDescriptor.of(J, I, P, J, J), ccs, crit)!! }
    val readH: MethodHandle by lazy { Ffm.fn("read", FunctionDescriptor.of(J, I, P, J), ccs, crit)!! }
    val writeH: MethodHandle by lazy { Ffm.fn("write", FunctionDescriptor.of(J, I, P, J), ccs, crit)!! }
    val fcntlH: MethodHandle by lazy { Ffm.fn("fcntl", FunctionDescriptor.of(I, I, I), Linker.Option.firstVariadicArg(2))!! }
    val fsyncH: MethodHandle by lazy { Ffm.fn("fsync", FunctionDescriptor.of(I, I))!! }
    val ftruncateH: MethodHandle by lazy { Ffm.fn("ftruncate", FunctionDescriptor.of(I, I, J), ccs)!! }
    val lseekH: MethodHandle by lazy { Ffm.fn("lseek", FunctionDescriptor.of(J, I, J, I), ccs)!! }

    // open(2) flags (macOS / Linux x86_64)
    val O_WRONLY = 1
    val O_RDWR = 2
    val O_CREAT = if (Ffm.isMac) 0x200 else 0x40
    val O_TRUNC = if (Ffm.isMac) 0x400 else 0x200
    val O_APPEND = if (Ffm.isMac) 0x8 else 0x400
    val O_EXCL = if (Ffm.isMac) 0x800 else 0x80
    // Linux x86-64 has 0x10000; arm64 (asm-generic) 0x4000, where 0x10000 is O_DIRECT
    val O_DIRECTORY = if (Ffm.isMac) 0x100000 else if (System.getProperty("os.arch") == "aarch64") 0x4000 else 0x10000
    val ENAMETOOLONG = if (Ffm.isMac) 63 else 36

    /** errno capture state, one per thread. */
    private val state = ThreadLocal.withInitial { Arena.global().allocate(Ffm.ccsLayout) }
    fun st(): MemorySegment = state.get()
    fun errno(s: MemorySegment): Int = Ffm.errnoOf(s)

    /** The errno name the native build uses (errnoName). */
    fun errName(e: Int): String = when (e) {
        2 -> "NotFound"
        17 -> "Exists"
        13, 1 -> "Access"
        ENAMETOOLONG -> "NameTooLong"
        else -> "Sys"
    }

    /** A byte-string path as a NUL-terminated C string in a heap segment (for the non-critical open calls: copied by the linker). */
    fun cz(a: Arena, s: String): MemorySegment = Ffm.cstr(a, s)

    fun sync(fd: Int): Boolean {
        // fsync() only hands the data to the drive; F_FULLFSYNC flushes its cache too
        if (Ffm.isMac && fcntlH.invokeExact(fd, Ffm.F_FULLFSYNC) as Int == 0) return true
        return fsyncH.invokeExact(fd) as Int == 0
    }

    /** open(2) with native flags: the fd, or -errno. */
    fun open(path: String, flags: Int, mode: Int): Int = Arena.ofConfined().use { a ->
        val s = st()
        val fd = openH.invokeExact(s, cz(a, path), flags or Ffm.O_CLOEXEC, mode) as Int
        if (fd < 0) -errno(s) else fd
    }

    /** openat(2) read-only relative to a directory fd: the fd, or -errno. */
    fun openatRd(dirFd: Int, name: String, extra: Int = 0): Int = Arena.ofConfined().use { a ->
        val s = st()
        val fd = openatH.invokeExact(s, dirFd, cz(a, name), Ffm.O_RDONLY or Ffm.O_CLOEXEC or extra, 0) as Int
        if (fd < 0) -errno(s) else fd
    }

    fun close(fd: Int) {
        if (fd >= 0) closeH.invokeExact(fd) as Int
    }
}

/** An open file as an fd (the JVM's NFile). */
class FdFile(var fd: Int) : VFile {
    override fun pread(buf: ByteArray, off: Int, len: Int, pos: Long): Int {
        if (len == 0) return 0
        val seg = MemorySegment.ofArray(buf).asSlice(off.toLong(), len.toLong())
        val s = Fd.st()
        while (true) {
            val r = Fd.preadH.invokeExact(s, fd, seg, len.toLong(), pos) as Long
            if (r < 0) {
                val e = Fd.errno(s)
                if (e == Ffm.EINTR) continue
                throw VErr(Fd.errName(e))
            }
            return r.toInt()
        }
    }

    override fun read(buf: ByteArray, off: Int, len: Int): Int {
        if (len == 0) return 0
        val seg = MemorySegment.ofArray(buf).asSlice(off.toLong(), len.toLong())
        val s = Fd.st()
        while (true) {
            val r = Fd.readH.invokeExact(s, fd, seg, len.toLong()) as Long
            if (r < 0) {
                val e = Fd.errno(s)
                if (e == Ffm.EINTR) continue
                throw VErr(Fd.errName(e))
            }
            return r.toInt()
        }
    }

    override fun writeAll(buf: ByteArray, off: Int, len: Int) {
        if (len == 0) return
        val all = MemorySegment.ofArray(buf)
        val s = Fd.st()
        var o = off
        val end = off + len
        while (o < end) {
            val r = Fd.writeH.invokeExact(s, fd, all.asSlice(o.toLong(), (end - o).toLong()), (end - o).toLong()) as Long
            if (r < 0) {
                val e = Fd.errno(s)
                if (e == Ffm.EINTR) continue
                throw VErr(Fd.errName(e))
            }
            o += r.toInt()
        }
    }

    override fun fsync(): Boolean = Fd.sync(fd)

    override fun size(): Long {
        val s = Fd.st()
        val cur = Fd.lseekH.invokeExact(s, fd, 0L, 1) as Long
        val end = Fd.lseekH.invokeExact(s, fd, 0L, 2) as Long
        val e = Fd.errno(s)
        if (cur >= 0) Fd.lseekH.invokeExact(s, fd, cur, 0) as Long
        if (end < 0) throw VErr(Fd.errName(e))
        return end
    }

    override fun truncate(n: Long) {
        val s = Fd.st()
        if (Fd.ftruncateH.invokeExact(s, fd, n) as Int != 0) throw VErr(Fd.errName(Fd.errno(s)))
    }

    override fun seek(pos: Long) {
        val s = Fd.st()
        if ((Fd.lseekH.invokeExact(s, fd, pos, 0) as Long) < 0) throw VErr(Fd.errName(Fd.errno(s)))
    }

    override fun close() {
        Fd.close(fd)
        fd = -1
    }
}

/** FileChannel-backed VFile used on Windows. */
class ChannelFile(private val ch: java.nio.channels.FileChannel, private val append: Boolean) : VFile {
    override fun pread(buf: ByteArray, off: Int, len: Int, pos: Long): Int {
        if (len == 0) return 0
        return try {
            val n = ch.read(java.nio.ByteBuffer.wrap(buf, off, len), pos)
            if (n < 0) 0 else n
        } catch (e: Exception) { throw ioErr(e) }
    }

    override fun read(buf: ByteArray, off: Int, len: Int): Int {
        if (len == 0) return 0
        return try {
            val n = ch.read(java.nio.ByteBuffer.wrap(buf, off, len))
            if (n < 0) 0 else n
        } catch (e: Exception) { throw ioErr(e) }
    }

    override fun writeAll(buf: ByteArray, off: Int, len: Int) {
        if (len == 0) return
        try {
            if (append) ch.position(ch.size())
            val bb = java.nio.ByteBuffer.wrap(buf, off, len)
            while (bb.hasRemaining()) ch.write(bb)
        } catch (e: Exception) { throw ioErr(e) }
    }

    override fun fsync(): Boolean = try {
        ch.force(true)
        true
    } catch (_: Exception) { false }

    override fun size(): Long = try { ch.size() } catch (e: Exception) { throw ioErr(e) }

    override fun truncate(n: Long) {
        try { ch.truncate(n) } catch (e: Exception) { throw ioErr(e) }
    }

    override fun seek(pos: Long) {
        try { ch.position(pos) } catch (e: Exception) { throw ioErr(e) }
    }

    override fun close() {
        try { ch.close() } catch (_: Exception) {}
    }
}
