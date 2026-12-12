package vitals

import kotlinx.cinterop.*
import platform.windows.CRITICAL_SECTION
import platform.windows.EnterCriticalSection
import platform.windows.InitializeCriticalSection
import platform.windows.LeaveCriticalSection

private fun winErr(code: Int): VErr = VErr(
    when (code) {
        1 -> "NotFound"
        2 -> "Exists"
        3 -> "Access"
        4 -> "NameTooLong"
        else -> "Sys"
    },
)

inline fun <T> String.withCzW(f: (CPointer<ByteVar>) -> T): T {
    val b = ByteArray(length + 1)
    for (i in indices) b[i] = this[i].code.toByte()
    return b.usePinned { f(it.addressOf(0)) }
}

class WFile(var handle: Long, private val append: Boolean) : VFile {
    override fun pread(buf: ByteArray, off: Int, len: Int, pos: Long): Int {
        if (len == 0) return 0
        val r = buf.usePinned { vsys_win.vsys_win_pread(handle, it.addressOf(off), len, pos) }
        if (r < 0) throw VErr("Sys")
        return r
    }

    override fun read(buf: ByteArray, off: Int, len: Int): Int {
        if (len == 0) return 0
        val r = buf.usePinned { vsys_win.vsys_win_read(handle, it.addressOf(off), len) }
        if (r < 0) throw VErr("Sys")
        return r
    }

    override fun writeAll(buf: ByteArray, off: Int, len: Int) {
        if (len == 0) return
        var o = off
        val end = off + len
        buf.usePinned { p ->
            while (o < end) {
                val r = vsys_win.vsys_win_write(handle, p.addressOf(o), end - o, if (append) 1 else 0)
                if (r <= 0) throw VErr("Sys")
                o += r
            }
        }
    }

    override fun fsync(): Boolean = vsys_win.vsys_win_fsync(handle) != 0

    override fun size(): Long {
        val sz = vsys_win.vsys_win_fsize(handle)
        if (sz < 0) throw VErr("Sys")
        return sz
    }

    override fun truncate(n: Long) {
        if (vsys_win.vsys_win_ftruncate(handle, n) != 0) throw VErr("Sys")
    }

    override fun seek(pos: Long) {
        if (vsys_win.vsys_win_fseek(handle, pos) != 0) throw VErr("Sys")
    }

    override fun close() {
        vsys_win.vsys_win_close(handle)
        handle = -1L
    }
}

actual object Os {
    actual val isLinux: Boolean = false
    actual val isMacos: Boolean = false
    actual val isWindows: Boolean = true

    actual fun nowNs(): Long = vsys_win.vsys_win_now_ns()
    actual fun now(): Long = Math.floorDiv(nowNs(), 1_000_000_000L)
    actual fun monoNs(): Long = vsys_win.vsys_win_mono_ns()
    actual fun threadCpuNs(): Long = vsys_win.vsys_win_thread_cpu_ns()
    actual fun sleepMs(ms: Long) = vsys_win.vsys_win_sleep_ms(ms)

    actual fun localtime(t: Long): Tm {
        val out = IntArray(10)
        val ok = out.usePinned { vsys_win.vsys_win_localtime(t, it.addressOf(0)) }
        if (ok != 0) return Tm()
        return Tm(out[0], out[1], out[2], out[3], out[4], out[5], out[6], out[7], out[8], out[9].toLong())
    }

    actual fun mktime(tm: Tm): Long =
        vsys_win.vsys_win_mktime(tm.sec, tm.min, tm.hour, tm.mday, tm.mon, tm.year, tm.isdst)

    actual fun getenv(name: String): String? {
        val buf = ByteArray(4096)
        val n = name.withCzW { nm -> buf.usePinned { vsys_win.vsys_win_getenv(nm, it.addressOf(0), buf.size) } }
        return if (n < 0) null else bs(buf, 0, n)
    }

    actual fun gethostname(): String? {
        val buf = ByteArray(256)
        val n = buf.usePinned { vsys_win.vsys_win_hostname(it.addressOf(0), buf.size) }
        return if (n <= 0) null else bs(buf, 0, n)
    }

    actual fun getpid(): Int = vsys_win.vsys_win_getpid()
    actual fun getuid(): Int = 0
    actual fun userName(uid: Int): String? {
        val buf = ByteArray(256)
        val n = buf.usePinned { vsys_win.vsys_win_username(it.addressOf(0), buf.size) }
        return if (n <= 0) null else bs(buf, 0, n)
    }

    actual fun rusage(): Rusage {
        val out = LongArray(3)
        out.usePinned { vsys_win.vsys_win_rusage(it.addressOf(0)) }
        return Rusage(out[0], out[1], out[2])
    }

    actual fun exit(code: Int): Nothing = kotlin.system.exitProcess(code)
    actual fun ignoreSigpipe() {}
    actual fun installStopSignals() = vsys_win.vsys_win_install_stop()
    actual fun stopRequested(): Boolean = vsys_win.vsys_win_stop_requested() != 0
    actual fun stopFinished() {}
    actual fun isatty(fd: Int): Boolean = vsys_win.vsys_win_isatty(fd) != 0

    actual fun writeFd(fd: Int, b: ByteArray, off: Int, len: Int): Boolean {
        if (len <= 0) return true
        b.usePinned { vsys_win.vsys_win_write_fd(fd, it.addressOf(off), len) }
        return true
    }

    actual fun raiseNofile(cap: Long): Long = -1L
    actual fun pageSize(): Long = 4096L
    actual fun spawn(argv: List<String>, env: List<String>): Child? = null

    actual fun open(path: String, flags: Int, mode: Int): VFile {
        if (path.length >= 4095) throw VErr("NameTooLong")
        val rw = flags and 3
        val creat = if (flags and O.CREAT != 0) 1 else 0
        val trunc = if (flags and O.TRUNC != 0) 1 else 0
        val excl = if (flags and O.EXCL != 0) 1 else 0
        val err = IntArray(1)
        val h = path.withCzW { p -> err.usePinned { vsys_win.vsys_win_open(p, rw, creat, trunc, excl, it.addressOf(0)) } }
        if (h < 0) throw winErr(err[0])
        return WFile(h, (flags and O.APPEND) != 0)
    }

    actual fun openDirFd(path: String): Int = -1
    actual fun openAtRd(dirFd: Int, name: String): VFile? = null
    actual fun closeFd(fd: Int) {}

    actual fun readFile(path: String, max: Long): ByteArray {
        val f = open(path, O.RDONLY)
        try {
            var buf = ByteArray(65536)
            var off = 0
            while (true) {
                if (buf.size - off < 65536) buf = buf.copyOf(buf.size * 2)
                val r = f.read(buf, off, buf.size - off)
                if (r == 0) break
                off += r
                if (off > max) throw VErr("Sys")
            }
            return buf.copyOf(off)
        } finally { f.close() }
    }

    actual fun listDir(path: String): List<String>? {
        val buf = ByteArray(256 * 1024)
        val n = path.withCzW { p -> buf.usePinned { vsys_win.vsys_win_list_dir(p, it.addressOf(0), buf.size) } }
        if (n < 0) return null
        if (n == 0) return emptyList()
        return bs(buf, 0, n).split('\n').filter { it.isNotEmpty() }
    }

    actual fun mkdir(path: String, mode: Int) {
        val e = path.withCzW { vsys_win.vsys_win_mkdir(it) }
        if (e != 0) throw winErr(e)
    }

    actual fun unlink(path: String): Boolean = path.withCzW { vsys_win.vsys_win_unlink(it) != 0 }
    actual fun rmdir(path: String): Boolean = path.withCzW { vsys_win.vsys_win_rmdir(it) != 0 }

    actual fun rename(from: String, to: String) {
        val e = from.withCzW { f -> to.withCzW { t -> vsys_win.vsys_win_rename(f, t) } }
        if (e != 0) throw winErr(e)
    }

    actual fun exists(path: String): Boolean = path.withCzW { vsys_win.vsys_win_exists(it) != 0 }
    actual fun isExecutable(path: String): Boolean = exists(path)
    actual fun isDir(path: String): Boolean = path.withCzW { vsys_win.vsys_win_is_dir(it) != 0 }

    actual fun fileSize(path: String): Long? {
        val sz = path.withCzW { vsys_win.vsys_win_file_size(it) }
        return if (sz < 0) null else sz
    }

    actual fun mtimeNs(path: String): Long? {
        val out = LongArray(1)
        val r = path.withCzW { p -> out.usePinned { vsys_win.vsys_win_mtime_ns(p, it.addressOf(0)) } }
        return if (r == 0) out[0] else null
    }

    actual fun readlink(path: String): String? = null

    actual fun realpath(path: String): String? {
        val buf = ByteArray(2048)
        val n = path.withCzW { p -> buf.usePinned { vsys_win.vsys_win_realpath(p, it.addressOf(0), buf.size) } }
        return if (n <= 0) null else bs(buf, 0, n)
    }

    actual fun chmod(path: String, mode: Int) {}
    actual fun fsyncDir(dir: String) {}

    actual fun statvfs(path: String): StatVfs? {
        val out = ULongArray(6)
        val r = path.withCzW { p -> out.usePinned { vsys_win.vsys_win_statvfs(p, it.addressOf(0)) } }
        if (r != 0) return null
        return StatVfs(out[0].toLong(), out[1].toLong(), out[2].toLong(), out[3].toLong(), out[4].toLong(), out[5].toLong())
    }

    actual fun lockFile(path: String): Any? {
        val h = path.withCzW { vsys_win.vsys_win_lock_file(it) }
        if (h < 0) throw VErr("Access")
        return if (h == 0L) null else h
    }

    actual fun ipv4Addrs(): List<Pair<String, String>> {
        return WinApi.ipv4ByIndex().map { (idx, ip) -> "$idx" to ip }
    }
}

private object Math {
    fun floorDiv(a: Long, b: Long): Long {
        var r = a / b
        if ((a xor b) < 0 && r * b != a) r--
        return r
    }
}

actual fun startThread(name: String, block: () -> Unit) {
    val w = kotlin.native.concurrent.Worker.start(name = name)
    w.executeAfter(0L, block)
    w.requestTermination(processScheduledJobs = true)
}

actual class VLock actual constructor() {
    private val cs = nativeHeap.alloc<CRITICAL_SECTION>().also { InitializeCriticalSection(it.ptr) }
    actual fun lock() { EnterCriticalSection(cs.ptr) }
    actual fun unlock() { LeaveCriticalSection(cs.ptr) }
}
