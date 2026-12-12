package vitals

import kotlinx.cinterop.*
import platform.posix.*

// Os for Kotlin/Native (macOS and Linux): platform.posix. The few calls whose
// structs differ between the two (stat times, statvfs, F_FULLFSYNC,
// ifaddrs, rusage units) are in src/macos and src/linux (NativeTarget.kt).

/** A byte-string path as a NUL-terminated C string for the duration of `f`. */
inline fun <T> String.withCz(f: (CPointer<ByteVar>) -> T): T {
    val b = ByteArray(length + 1)
    for (i in indices) b[i] = this[i].code.toByte()
    return b.usePinned { f(it.addressOf(0)) }
}

fun CPointer<ByteVar>.bstr(): String {
    val n = strlen(this).toInt()
    return bs(readBytes(n))
}

fun errnoErr(): VErr = VErr(errnoName(errno))

fun errnoName(e: Int): String = when (e) {
    ENOENT -> "NotFound"
    EEXIST -> "Exists"
    EACCES, EPERM -> "Access"
    ENAMETOOLONG -> "NameTooLong"
    else -> "Sys"
}

class NFile(var fd: Int) : VFile {
    override fun pread(buf: ByteArray, off: Int, len: Int, pos: Long): Int {
        if (len == 0) return 0
        while (true) {
            val r = buf.usePinned { platform.posix.pread(fd, it.addressOf(off), len.convert(), pos.convert()) }
            if (r < 0) {
                if (errno == EINTR) continue
                throw errnoErr()
            }
            return r.toInt()
        }
    }

    override fun read(buf: ByteArray, off: Int, len: Int): Int {
        if (len == 0) return 0
        while (true) {
            val r = buf.usePinned { platform.posix.read(fd, it.addressOf(off), len.convert()) }
            if (r < 0) {
                if (errno == EINTR) continue
                throw errnoErr()
            }
            return r.toInt()
        }
    }

    override fun writeAll(buf: ByteArray, off: Int, len: Int) {
        if (!writeAllFd(fd, buf, off, len)) throw errnoErr()
    }

    override fun fsync(): Boolean = fullFsync(fd)

    override fun size(): Long {
        val cur = lseek(fd, 0, SEEK_CUR)
        val end = lseek(fd, 0, SEEK_END)
        if (cur >= 0) lseek(fd, cur, SEEK_SET)
        if (end < 0) throw errnoErr()
        return end
    }

    override fun truncate(n: Long) {
        if (ftruncate(fd, n.convert()) != 0) throw errnoErr()
    }

    override fun seek(pos: Long) {
        if (lseek(fd, pos.convert(), SEEK_SET) < 0) throw errnoErr()
    }

    override fun close() {
        if (fd >= 0) platform.posix.close(fd)
        fd = -1
    }
}

fun writeAllFd(fd: Int, b: ByteArray, off: Int, len: Int): Boolean {
    if (len == 0) return true
    var o = off
    val end = off + len
    return b.usePinned { p ->
        while (o < end) {
            val r = platform.posix.write(fd, p.addressOf(o), (end - o).convert())
            if (r < 0) {
                if (errno == EINTR) continue
                return@usePinned false
            }
            o += r.toInt()
        }
        true
    }
}

class NChild(override val pid: Int, var inFd: Int, var outFd: Int) : Child {
    override fun write(b: ByteArray): Boolean = inFd >= 0 && writeAllFd(inFd, b, 0, b.size)
    override fun readTimeout(buf: ByteArray, off: Int, len: Int, ms: Int): Int {
        if (outFd < 0) return 0
        memScoped {
            val p = alloc<pollfd>()
            p.fd = outFd
            p.events = POLLIN.toShort()
            p.revents = 0
            val r = poll(p.ptr, 1u, ms)
            if (r <= 0) return -1
        }
        val n = buf.usePinned { platform.posix.read(outFd, it.addressOf(off), len.convert()) }
        return if (n < 0) 0 else n.toInt()
    }
    override fun kill(sig: Int) { platform.posix.kill(pid, sig) }
    override fun tryWait(): Int? = memScoped {
        val st = alloc<IntVar>()
        val r = waitpid(pid, st.ptr, WNOHANG)
        if (r == pid) st.value else null
    }
    override fun waitFor(): Int = memScoped {
        val st = alloc<IntVar>()
        while (waitpid(pid, st.ptr, 0) < 0 && errno == EINTR) {}
        st.value
    }
    override fun closePipes() {
        if (inFd >= 0) close(inFd)
        if (outFd >= 0) close(outFd)
        inFd = -1
        outFd = -1
    }
}

class FlockHandle(val fd: Int)

actual object Os {
    actual val isLinux: Boolean = Platform.osFamily == OsFamily.LINUX
    actual val isMacos: Boolean = Platform.osFamily == OsFamily.MACOSX
    actual val isWindows: Boolean = Platform.osFamily == OsFamily.WINDOWS

    private fun clock(id: Int): Long = memScoped {
        val ts = alloc<timespec>()
        clock_gettime(id.convert(), ts.ptr)
        ts.tv_sec.toLong() * 1_000_000_000L + ts.tv_nsec.toLong()
    }

    actual fun nowNs(): Long = clock(CLOCK_REALTIME.toInt())
    actual fun now(): Long = memScoped {
        val ts = alloc<timespec>()
        clock_gettime(CLOCK_REALTIME.convert(), ts.ptr)
        ts.tv_sec.toLong()
    }
    actual fun monoNs(): Long = clock(CLOCK_MONOTONIC.toInt())
    actual fun threadCpuNs(): Long = clock(CLOCK_THREAD_CPUTIME_ID.toInt())

    actual fun sleepMs(ms: Long) {
        memScoped {
            val ts = alloc<timespec>()
            ts.tv_sec = (ms / 1000).convert()
            ts.tv_nsec = ((ms % 1000) * 1_000_000).convert()
            while (nanosleep(ts.ptr, ts.ptr) != 0) {}
        }
    }

    actual fun localtime(t: Long): Tm = memScoped {
        val tt = alloc<time_tVar>()
        tt.value = t.convert()
        val r = alloc<tm>()
        localtime_r(tt.ptr, r.ptr)
        Tm(r.tm_sec, r.tm_min, r.tm_hour, r.tm_mday, r.tm_mon, r.tm_year, r.tm_wday, r.tm_yday, r.tm_isdst, r.tm_gmtoff.toLong())
    }

    actual fun mktime(tm: Tm): Long = memScoped {
        val r = alloc<tm>()
        r.tm_sec = tm.sec; r.tm_min = tm.min; r.tm_hour = tm.hour; r.tm_mday = tm.mday
        r.tm_mon = tm.mon; r.tm_year = tm.year; r.tm_isdst = tm.isdst
        platform.posix.mktime(r.ptr).toLong()
    }

    actual fun getenv(name: String): String? = platform.posix.getenv(name)?.bstr()

    actual fun gethostname(): String? = memScoped {
        val b = allocArray<ByteVar>(256)
        if (platform.posix.gethostname(b, 255u) != 0) return null
        b[255] = 0
        b.bstr()
    }

    actual fun getpid(): Int = platform.posix.getpid()
    actual fun getuid(): Int = platform.posix.getuid().toInt()
    actual fun userName(uid: Int): String? = getpwuid(uid.toUInt())?.pointed?.pw_name?.bstr()
    actual fun rusage(): Rusage = memScoped {
        val o = allocArray<LongVar>(3)
        vsys.vsys_rusage(o)
        Rusage(o[0], o[1], o[2])
    }
    actual fun exit(code: Int): Nothing {
        platform.posix.exit(code)
        throw IllegalStateException()
    }
    actual fun ignoreSigpipe() = vsys.vsys_ignore_sigpipe()
    actual fun installStopSignals() = vsys.vsys_install_stop()
    actual fun stopRequested(): Boolean = vsys.vsys_stop_requested() != 0
    actual fun stopFinished() {}
    actual fun isatty(fd: Int): Boolean = platform.posix.isatty(fd) != 0
    actual fun writeFd(fd: Int, b: ByteArray, off: Int, len: Int): Boolean = writeAllFd(fd, b, off, len)

    actual fun raiseNofile(cap: Long): Long = vsys.vsys_raise_nofile(cap)

    actual fun pageSize(): Long = sysconf(_SC_PAGESIZE)

    actual fun spawn(argv: List<String>, env: List<String>): Child? = nativeSpawn(argv, env)

    // --- files
    actual fun open(path: String, flags: Int, mode: Int): VFile {
        var f = O_CLOEXEC
        f = f or when (flags and 3) { O.WRONLY -> O_WRONLY; O.RDWR -> O_RDWR; else -> O_RDONLY }
        if (flags and O.CREAT != 0) f = f or O_CREAT
        if (flags and O.TRUNC != 0) f = f or O_TRUNC
        if (flags and O.APPEND != 0) f = f or O_APPEND
        if (flags and O.EXCL != 0) f = f or O_EXCL
        if (path.length >= 4095) throw VErr("NameTooLong")
        val fd = path.withCz { platform.posix.open(it, f, mode) }
        if (fd < 0) throw errnoErr()
        return NFile(fd)
    }

    actual fun openDirFd(path: String): Int =
        path.withCz { platform.posix.open(it, O_RDONLY or O_CLOEXEC or O_DIRECTORY) }.let { if (it < 0) -1 else it }

    actual fun openAtRd(dirFd: Int, name: String): VFile? {
        val fd = name.withCz { vsys.vsys_openat_rd(dirFd, it) }
        return if (fd < 0) null else NFile(fd)
    }

    actual fun closeFd(fd: Int) { if (fd >= 0) platform.posix.close(fd) }

    actual fun readFile(path: String, max: Long): ByteArray {
        val f = open(path, O.RDONLY) as NFile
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
        val d = path.withCz { opendir(it) } ?: return null
        val out = ArrayList<String>()
        try {
            while (true) {
                val e = readdir(d) ?: break
                val name = e.pointed.d_name.bstrOfArray()
                if (name == "." || name == "..") continue
                out.add(name)
            }
        } finally { closedir(d) }
        return out
    }

    actual fun mkdir(path: String, mode: Int) {
        if (path.withCz { platform.posix.mkdir(it, mode.convert()) } != 0) throw errnoErr()
    }
    actual fun unlink(path: String): Boolean = path.withCz { platform.posix.unlink(it) } == 0
    actual fun rmdir(path: String): Boolean = path.withCz { platform.posix.rmdir(it) } == 0
    actual fun rename(from: String, to: String) {
        val r = from.withCz { a -> to.withCz { b -> platform.posix.rename(a, b) } }
        if (r != 0) throw errnoErr()
    }
    actual fun exists(path: String): Boolean = path.withCz { access(it, F_OK) } == 0
    actual fun isExecutable(path: String): Boolean = path.withCz { access(it, X_OK) } == 0
    actual fun isDir(path: String): Boolean {
        val d = path.withCz { opendir(it) } ?: return false
        closedir(d)
        return true
    }
    actual fun fileSize(path: String): Long? {
        val f = try { open(path, O.RDONLY) } catch (e: VErr) { return null }
        try { return f.size() } catch (e: VErr) { return null } finally { f.close() }
    }
    actual fun mtimeNs(path: String): Long? = nativeMtimeNs(path)
    actual fun readlink(path: String): String? = memScoped {
        val b = allocArray<ByteVar>(4096)
        val n = path.withCz { platform.posix.readlink(it, b, 4095u) }
        if (n < 0) null else bs(b.readBytes(n.toInt()))
    }
    actual fun realpath(path: String): String? = memScoped {
        val b = allocArray<ByteVar>(4096)
        val r = path.withCz { platform.posix.realpath(it, b) } ?: return null
        r.bstr()
    }
    actual fun chmod(path: String, mode: Int) { path.withCz { platform.posix.chmod(it, mode.convert()) } }
    actual fun fsyncDir(dir: String) {
        val fd = dir.withCz { platform.posix.open(it, O_RDONLY or O_CLOEXEC or O_DIRECTORY) }
        if (fd < 0) return
        fullFsync(fd)
        close(fd)
    }
    actual fun statvfs(path: String): StatVfs? = memScoped {
        val o = allocArray<ULongVar>(6)
        if (path.withCz { vsys.vsys_statvfs(it, o) } != 0) return null
        StatVfs(o[0].toLong(), o[1].toLong(), o[2].toLong(), o[3].toLong(), o[4].toLong(), o[5].toLong())
    }
    actual fun lockFile(path: String): Any? {
        val f = open(path, O.RDWR or O.CREAT, 0x180) as NFile
        if (vsys.vsys_flock_ex_nb(f.fd) != 0) {
            f.close()
            return null
        }
        return FlockHandle(f.fd)
    }

    actual fun ipv4Addrs(): List<Pair<String, String>> = memScoped {
        val b = allocArray<ByteVar>(8192)
        val n = vsys.vsys_ipv4_addrs(b, 8192)
        if (n <= 0) return emptyList()
        bs(b.readBytes(n)).split('\n').filter { it.isNotEmpty() }.map { val t = it.indexOf('\t'); it.substring(0, t) to it.substring(t + 1) }
    }
}

/** A C char array field (d_name) as a byte string. */
fun CArrayPointer<ByteVar>.bstrOfArray(): String = this.bstr()

// per target (src/macos, src/linux)
expect fun fullFsync(fd: Int): Boolean
expect fun nativeMtimeNs(path: String): Long?
expect fun nativeSpawn(argv: List<String>, env: List<String>): Child?

actual fun startThread(name: String, block: () -> Unit) {
    val w = kotlin.native.concurrent.Worker.start(name = name)
    w.executeAfter(0L, block)
    w.requestTermination(processScheduledJobs = true)
}

actual class VLock actual constructor() {
    private val m = nativeHeap.alloc<pthread_mutex_t>().also { pthread_mutex_init(it.ptr, null) }
    actual fun lock() { pthread_mutex_lock(m.ptr) }
    actual fun unlock() { pthread_mutex_unlock(m.ptr) }
}

fun spawnPosix(argv: List<String>, env: List<String>): Child? = memScoped {
    val av = allocArray<CPointerVar<ByteVar>>(argv.size + 1)
    argv.forEachIndexed { i, s -> av[i] = s.toBytes().plus(0).toCValues().ptr.reinterpret() }
    av[argv.size] = null
    val ev = allocArray<CPointerVar<ByteVar>>(env.size + 1)
    env.forEachIndexed { i, s -> ev[i] = s.toBytes().plus(0).toCValues().ptr.reinterpret() }
    ev[env.size] = null
    val inFd = alloc<IntVar>()
    val outFd = alloc<IntVar>()
    val pid = vsys.vsys_spawn(av[0], av, ev, inFd.ptr, outFd.ptr)
    if (pid <= 0) null else NChild(pid, inFd.value, outFd.value)
}

actual val IMPL: String = "kt"

internal actual fun platformCrc32(b: ByteArray, off: Int, len: Int): Long = Crc.crc32Slice8(b, off, len)

/** Latin-1 bytes to a String: ASCII (the usual case) decodes in one copy; otherwise char by char. */
internal actual fun latin1(b: ByteArray, off: Int, len: Int): String {
    var i = off
    val end = off + len
    while (i < end && b[i] >= 0) i++
    if (i == end) return b.decodeToString(off, end)
    val ca = CharArray(len)
    for (k in 0 until len) ca[k] = (b[off + k].toInt() and 0xff).toChar()
    return ca.concatToString()
}
