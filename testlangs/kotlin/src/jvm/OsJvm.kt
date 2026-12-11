package vitals

import java.io.FileDescriptor
import java.io.FileOutputStream
import java.lang.foreign.Arena
import java.lang.foreign.FunctionDescriptor
import java.lang.foreign.MemorySegment
import java.nio.ByteBuffer
import java.nio.channels.FileChannel
import java.nio.file.AccessDeniedException
import java.nio.file.DirectoryNotEmptyException
import java.nio.file.FileAlreadyExistsException
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.NoSuchFileException
import java.nio.file.NotDirectoryException
import java.nio.file.Path
import java.nio.file.attribute.PosixFilePermission
import java.nio.file.attribute.PosixFilePermissions
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.locks.ReentrantLock
import vitals.Ffm.I
import vitals.Ffm.J
import vitals.Ffm.P

// Os for the JVM: java.nio for files and directories, java.time is not
// used (localtime_r and mktime come from libc through FFM so that times
// match the native build), FFM for the libc calls java.base lacks.

/** Byte-string path to a java.nio Path (the bytes are UTF-8 file names). */
fun jpath(p: String): Path = Path.of(p.utf8Decode())

/** A Java string (a file name) to a byte string. */
fun jbs(s: String): String = u8(s)

fun ioErr(e: Throwable): VErr = when (e) {
    is NoSuchFileException -> VErr("NotFound")
    is FileAlreadyExistsException -> VErr("Exists")
    is AccessDeniedException -> VErr("Access")
    is NotDirectoryException -> VErr("NotFound")
    is java.nio.file.FileSystemException -> {
        val r = e.reason ?: ""
        when {
            r.contains("No such file") -> VErr("NotFound")
            r.contains("Permission denied") || r.contains("Operation not permitted") -> VErr("Access")
            r.contains("File name too long") -> VErr("NameTooLong")
            else -> VErr("Sys")
        }
    }
    is java.nio.file.InvalidPathException -> VErr("NotFound")
    else -> VErr("Sys")
}

private fun perms(mode: Int): Set<PosixFilePermission> {
    val s = HashSet<PosixFilePermission>()
    val all = PosixFilePermission.entries
    // OWNER_READ, OWNER_WRITE, OWNER_EXECUTE, GROUP_..., OTHERS_...
    for (i in 0 until 9) if (mode and (1 shl (8 - i)) != 0) s.add(all[i])
    return s
}

private val openH = Ffm.fn("open", FunctionDescriptor.of(I, P, I, I), java.lang.foreign.Linker.Option.firstVariadicArg(2))
private val closeH = Ffm.fn("close", FunctionDescriptor.of(I, I))
private val flockH = Ffm.fn("flock", FunctionDescriptor.of(I, I, I))

class JChild(val p: Process) : Child {
    override val pid: Int = p.pid().toInt()
    private val ins = p.outputStream
    private val outs = p.inputStream
    override fun write(b: ByteArray): Boolean = try { ins.write(b); ins.flush(); true } catch (e: Exception) { false }
    override fun readTimeout(buf: ByteArray, off: Int, len: Int, ms: Int): Int {
        val deadline = System.nanoTime() + ms * 1_000_000L
        while (true) {
            try {
                val av = outs.available()
                if (av > 0) return outs.read(buf, off, minOf(av, len)).let { if (it < 0) 0 else it }
                if (!p.isAlive) return outs.read(buf, off, len).let { if (it < 0) 0 else it }
            } catch (e: Exception) { return 0 }
            if (System.nanoTime() >= deadline) return -1
            Thread.sleep(1)
        }
    }
    override fun kill(sig: Int) { if (sig == SIGKILL) p.destroyForcibly() else p.destroy() }
    override fun tryWait(): Int? = if (p.isAlive) null else p.exitValue()
    override fun waitFor(): Int = p.waitFor()
    override fun closePipes() {
        try { ins.close() } catch (_: Exception) {}
        try { outs.close() } catch (_: Exception) {}
    }
}

actual object Os {
    actual val isLinux: Boolean = Ffm.isLinux
    actual val isMacos: Boolean = Ffm.isMac

    actual fun nowNs(): Long {
        val i = java.time.Instant.now()
        return i.epochSecond * 1_000_000_000L + i.nano
    }
    actual fun now(): Long = System.currentTimeMillis().let { Math.floorDiv(it, 1000L) }
    private val clockH = Ffm.fn("clock_gettime", FunctionDescriptor.of(I, I, P))
    /** a timespec per thread, reused (the clocks are read every tick) */
    private val tsBuf = ThreadLocal.withInitial { Arena.ofAuto().allocate(16) }
    private fun clock(id: Int): Long {
        val ts = tsBuf.get()
        clockH!!.invokeExact(id, ts) as Int
        return ts.get(J, 0) * 1_000_000_000L + ts.get(J, 8)
    }

    /** CLOCK_MONOTONIC as Zig's sys.monoNs: since boot, counting sleep on macOS (System.nanoTime() is mach_absolute_time there, which stops in sleep). */
    actual fun monoNs(): Long = clock(Ffm.CLOCK_MONOTONIC)
    actual fun threadCpuNs(): Long = clock(Ffm.CLOCK_THREAD_CPUTIME_ID)

    actual fun sleepMs(ms: Long) {
        if (ms > 0) try { Thread.sleep(ms) } catch (_: InterruptedException) {}
    }

    private val localtimeH = Ffm.fn("localtime_r", FunctionDescriptor.of(P, P, P))
    private val mktimeH = Ffm.fn("mktime", FunctionDescriptor.of(J, P))

    actual fun localtime(t: Long): Tm = Arena.ofConfined().use { a ->
        val tt = a.allocate(8)
        tt.set(J, 0, t)
        val m = a.allocate(64)
        localtimeH!!.invokeExact(tt, m) as MemorySegment
        Tm(m.get(I, 0), m.get(I, 4), m.get(I, 8), m.get(I, 12), m.get(I, 16), m.get(I, 20), m.get(I, 24), m.get(I, 28), m.get(I, 32), m.get(J, 40))
    }

    actual fun mktime(tm: Tm): Long = Arena.ofConfined().use { a ->
        val m = a.allocate(64)
        m.set(I, 0, tm.sec); m.set(I, 4, tm.min); m.set(I, 8, tm.hour); m.set(I, 12, tm.mday)
        m.set(I, 16, tm.mon); m.set(I, 20, tm.year); m.set(I, 32, tm.isdst)
        mktimeH!!.invokeExact(m) as Long
    }

    actual fun getenv(name: String): String? = System.getenv(name.utf8Decode())?.let { jbs(it) }

    private val hostH = Ffm.fn("gethostname", FunctionDescriptor.of(I, P, J))
    actual fun gethostname(): String? = Arena.ofConfined().use { a ->
        val b = a.allocate(256)
        if (hostH!!.invokeExact(b, 255L) as Int != 0) return null
        Ffm.bstrAt(b)
    }

    actual fun getpid(): Int = ProcessHandle.current().pid().toInt()
    private val uidH = Ffm.fn("getuid", FunctionDescriptor.of(I))
    actual fun getuid(): Int = uidH!!.invokeExact() as Int
    private val pwH = Ffm.fn("getpwuid", FunctionDescriptor.of(P, I))
    actual fun userName(uid: Int): String? {
        val pw = pwH!!.invokeExact(uid) as MemorySegment
        if (pw.address() == 0L) return null
        val name = pw.reinterpret(8).get(P, 0)
        if (name.address() == 0L) return null
        return Ffm.bstrAt(name, 4096)
    }

    private val rusageH = Ffm.fn("getrusage", FunctionDescriptor.of(I, I, P))
    actual fun rusage(): Rusage = Arena.ofConfined().use { a ->
        val r = a.allocate(256)
        rusageH!!.invokeExact(0, r) as Int
        val maxrss = r.get(J, 32)
        // timeval: tv_sec (long) then tv_usec (int on macOS, long on Linux; little-endian)
        Rusage(r.get(J, 0) * 1_000_000L + r.get(I, 8), r.get(J, 16) * 1_000_000L + r.get(I, 24), if (isMacos) maxrss else maxrss * 1024)
    }

    actual fun exit(code: Int): Nothing {
        System.out.flush()
        kotlin.system.exitProcess(code)
    }

    actual fun ignoreSigpipe() {} // the JVM ignores SIGPIPE itself

    @Volatile private var stop = false
    private val stopped = CountDownLatch(1)
    actual fun installStopSignals() {
        // SIGTERM/SIGINT start the JVM's shutdown: let the daemon loop see the
        // flag and finish (final sync) before the JVM halts
        Runtime.getRuntime().addShutdownHook(Thread {
            stop = true
            stopped.await(10, TimeUnit.SECONDS)
        })
    }
    actual fun stopRequested(): Boolean = stop
    actual fun stopFinished() { stopped.countDown() }

    private val isattyH = Ffm.fn("isatty", FunctionDescriptor.of(I, I))
    actual fun isatty(fd: Int): Boolean = (isattyH!!.invokeExact(fd) as Int) == 1

    private val stdout = FileOutputStream(FileDescriptor.out)
    private val stderr = FileOutputStream(FileDescriptor.err)
    actual fun writeFd(fd: Int, b: ByteArray, off: Int, len: Int): Boolean = try {
        (if (fd == 2) stderr else stdout).write(b, off, len)
        true
    } catch (e: Exception) { false }

    private val getrlimitH = Ffm.fn("getrlimit", FunctionDescriptor.of(I, I, P))
    private val setrlimitH = Ffm.fn("setrlimit", FunctionDescriptor.of(I, I, P))
    actual fun raiseNofile(cap: Long): Long = Arena.ofConfined().use { a ->
        val rl = a.allocate(16)
        if (getrlimitH!!.invokeExact(Ffm.RLIMIT_NOFILE, rl) as Int != 0) return -1
        val cur = rl.get(J, 0)
        val max = rl.get(J, 8)
        val want = if (max < 0 || max > cap) cap else max
        if (cur in 0 until want) {
            rl.set(J, 0, want)
            setrlimitH!!.invokeExact(Ffm.RLIMIT_NOFILE, rl) as Int
            getrlimitH.invokeExact(Ffm.RLIMIT_NOFILE, rl) as Int
        }
        val c = rl.get(J, 0)
        if (c < 0 || c > cap) cap else c
    }

    private val sysconfH = Ffm.fn("sysconf", FunctionDescriptor.of(J, I))
    actual fun pageSize(): Long = sysconfH!!.invokeExact(Ffm.SC_PAGESIZE) as Long

    actual fun spawn(argv: List<String>, env: List<String>): Child? = try {
        val pb = ProcessBuilder(argv.map { it.utf8Decode() })
        pb.environment().clear()
        for (e in env) {
            val i = e.indexOf('=')
            if (i > 0) pb.environment()[e.substring(0, i).utf8Decode()] = e.substring(i + 1).utf8Decode()
        }
        pb.redirectError(ProcessBuilder.Redirect.INHERIT)
        JChild(pb.start())
    } catch (e: Exception) { null }

    // --- files
    actual fun open(path: String, flags: Int, mode: Int): VFile {
        var f = when (flags and 3) { O.WRONLY -> Fd.O_WRONLY; O.RDWR -> Fd.O_RDWR; else -> Ffm.O_RDONLY }
        if (flags and O.CREAT != 0) f = f or Fd.O_CREAT
        if (flags and O.TRUNC != 0) f = f or Fd.O_TRUNC
        if (flags and O.APPEND != 0) f = f or Fd.O_APPEND
        if (flags and O.EXCL != 0) f = f or Fd.O_EXCL
        if (path.length >= 4095) throw VErr("NameTooLong")
        val fd = Fd.open(path, f, mode)
        if (fd < 0) throw VErr(Fd.errName(-fd))
        return FdFile(fd)
    }

    actual fun openDirFd(path: String): Int = Fd.open(path, Ffm.O_RDONLY or Fd.O_DIRECTORY, 0).let { if (it < 0) -1 else it }

    actual fun openAtRd(dirFd: Int, name: String): VFile? {
        val fd = Fd.openatRd(dirFd, name)
        return if (fd < 0) null else FdFile(fd)
    }

    actual fun closeFd(fd: Int) = Fd.close(fd)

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

    actual fun listDir(path: String): List<String>? = try {
        Files.newDirectoryStream(jpath(path)).use { ds -> ds.map { jbs(it.fileName.toString()) } }
    } catch (e: Exception) { null }

    actual fun mkdir(path: String, mode: Int) {
        try { Files.createDirectory(jpath(path), PosixFilePermissions.asFileAttribute(perms(mode))) } catch (e: Exception) { throw ioErr(e) }
    }
    actual fun unlink(path: String): Boolean = try {
        val p = jpath(path)
        if (Files.isDirectory(p, LinkOption.NOFOLLOW_LINKS)) false else Files.deleteIfExists(p)
    } catch (e: Exception) { false }
    actual fun rmdir(path: String): Boolean = try {
        val p = jpath(path)
        Files.isDirectory(p, LinkOption.NOFOLLOW_LINKS) && Files.deleteIfExists(p)
    } catch (e: DirectoryNotEmptyException) { false } catch (e: Exception) { false }
    actual fun rename(from: String, to: String) {
        try { Files.move(jpath(from), jpath(to), java.nio.file.StandardCopyOption.ATOMIC_MOVE, java.nio.file.StandardCopyOption.REPLACE_EXISTING) } catch (e: Exception) { throw ioErr(e) }
    }
    actual fun exists(path: String): Boolean = try { Files.exists(jpath(path)) } catch (e: Exception) { false }
    actual fun isExecutable(path: String): Boolean = try { Files.isExecutable(jpath(path)) } catch (e: Exception) { false }
    actual fun isDir(path: String): Boolean = try { Files.isDirectory(jpath(path)) } catch (e: Exception) { false }
    actual fun fileSize(path: String): Long? = try {
        val p = jpath(path)
        if (Files.isRegularFile(p)) Files.size(p) else FileChannel.open(p).use { it.size() }
    } catch (e: Exception) { null }
    actual fun mtimeNs(path: String): Long? = try {
        Files.getLastModifiedTime(jpath(path)).to(TimeUnit.NANOSECONDS)
    } catch (e: Exception) { null }
    actual fun readlink(path: String): String? = try { jbs(Files.readSymbolicLink(jpath(path)).toString()) } catch (e: Exception) { null }
    actual fun realpath(path: String): String? = try { jbs(jpath(path).toRealPath().toString()) } catch (e: Exception) { null }
    actual fun chmod(path: String, mode: Int) {
        try { Files.setPosixFilePermissions(jpath(path), perms(mode)) } catch (_: Exception) {}
    }
    actual fun fsyncDir(dir: String) {
        val fd = Fd.open(dir, Ffm.O_RDONLY or Fd.O_DIRECTORY, 0)
        if (fd < 0) return
        Fd.sync(fd)
        Fd.close(fd)
    }

    private val statvfsH = Ffm.fn("statvfs", FunctionDescriptor.of(I, P, P))
    actual fun statvfs(path: String): StatVfs? = Arena.ofConfined().use { a ->
        val s = a.allocate(256)
        if (statvfsH!!.invokeExact(Ffm.cstr(a, path), s) as Int != 0) return null
        if (isMacos) {
            // f_bsize, f_frsize (unsigned long), then fsblkcnt_t/fsfilcnt_t as u32
            fun u32(o: Long) = s.get(I, o).toLong() and 0xffffffffL
            StatVfs(s.get(J, 8), u32(16), u32(20), u32(24), u32(28), u32(32))
        } else {
            StatVfs(s.get(J, 8), s.get(J, 16), s.get(J, 24), s.get(J, 32), s.get(J, 40), s.get(J, 48))
        }
    }

    actual fun lockFile(path: String): Any? = Arena.ofConfined().use { a ->
        val fd = openH!!.invokeExact(Ffm.cstr(a, path), Ffm.O_RDWR or Ffm.O_CREAT or Ffm.O_CLOEXEC, 0x180) as Int
        if (fd < 0) throw VErr("Access")
        if (flockH!!.invokeExact(fd, Ffm.LOCK_EX or Ffm.LOCK_NB) as Int != 0) {
            closeH!!.invokeExact(fd) as Int
            return null
        }
        fd
    }

    actual fun ipv4Addrs(): List<Pair<String, String>> {
        val out = ArrayList<Pair<String, String>>()
        try {
            for (ni in java.net.NetworkInterface.networkInterfaces()) {
                for (ia in ni.inetAddresses) {
                    if (ia is java.net.Inet4Address) out.add(jbs(ni.name) to ia.hostAddress)
                }
            }
        } catch (_: Exception) {}
        return out
    }
}

actual fun startThread(name: String, block: () -> Unit) {
    Thread.ofPlatform().name(name).daemon(true).start(block)
}

actual class VLock actual constructor() {
    private val l = ReentrantLock()
    actual fun lock() = l.lock()
    actual fun unlock() = l.unlock()
}

actual val IMPL: String = "ktjvm"

internal actual fun platformCrc32(b: ByteArray, off: Int, len: Int): Long {
    val c = java.util.zip.CRC32()
    c.update(b, off, len)
    return c.value
}

internal actual fun latin1(b: ByteArray, off: Int, len: Int): String = String(b, off, len, Charsets.ISO_8859_1)
