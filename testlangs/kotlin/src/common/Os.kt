package vitals

// The platform layer: everything vitals needs from the OS that is not a
// socket (Net.kt) or the terminal. Paths and texts are byte strings (see
// Bytes.kt). Failures throw VErr with Zig's error names: NotFound, Exists,
// Access, Sys, NameTooLong.
//
// Actuals: src/native/OsNative.kt (platform.posix, both macOS and Linux) and
// src/jvm/OsJvm.kt (java.nio for files, FFM for the few libc calls java.base
// has no equivalent for: flock, getrusage, localtime_r, mktime, ...).

/** Broken-down local time (struct tm fields). */
class Tm(
    var sec: Int = 0, var min: Int = 0, var hour: Int = 0, var mday: Int = 0, var mon: Int = 0,
    var year: Int = 0, var wday: Int = 0, var yday: Int = 0, var isdst: Int = 0, var gmtoff: Long = 0,
)

/** An open file. Reads at an offset are used for /proc and sysfs, which regenerate on each read. */
interface VFile {
    /** pread: bytes read (0 at end of file); throws VErr on error. Retries EINTR. */
    fun pread(buf: ByteArray, off: Int, len: Int, pos: Long): Int
    /** Sequential read; 0 at end of file. */
    fun read(buf: ByteArray, off: Int, len: Int): Int
    /** Write everything (sequentially, or at the end for append files). */
    fun writeAll(buf: ByteArray, off: Int = 0, len: Int = buf.size - off)
    /** Durable sync of data and metadata (F_FULLFSYNC on macOS, falling back to fsync). False on failure. */
    fun fsync(): Boolean
    fun size(): Long
    fun truncate(n: Long)
    fun seek(pos: Long)
    fun close()
}

/** Open flags for Os.open. */
object O {
    const val RDONLY = 0
    const val WRONLY = 1
    const val RDWR = 2
    const val CREAT = 0x100
    const val TRUNC = 0x200
    const val APPEND = 0x400
    const val EXCL = 0x800
}

/** resource usage of this process: user and system CPU in microseconds, max RSS in bytes. */
class Rusage(val userUs: Long, val sysUs: Long, val maxRssBytes: Long)

/** statvfs result (fragment size and block counts). */
class StatVfs(val frsize: Long, val blocks: Long, val bfree: Long, val bavail: Long, val files: Long, val ffree: Long)

/** A child process with pipes to its stdin and stdout. */
interface Child {
    val pid: Int
    /** Write to its stdin; false when the pipe is closed. */
    fun write(b: ByteArray): Boolean
    /** Read from its stdout waiting at most `ms`: n > 0 bytes, 0 at end of file, -1 on timeout. */
    fun readTimeout(buf: ByteArray, off: Int, len: Int, ms: Int): Int
    /** Send a signal (SIGTERM / SIGKILL). */
    fun kill(sig: Int)
    /** Exit status if it has exited (without waiting), else null. */
    fun tryWait(): Int?
    /** Wait for it to exit. */
    fun waitFor(): Int
    /** Close the pipes. */
    fun closePipes()
}

expect object Os {
    val isLinux: Boolean
    val isMacos: Boolean
    val isWindows: Boolean

    // --- time
    /** CLOCK_REALTIME in ns. */
    fun nowNs(): Long
    /** CLOCK_REALTIME seconds. */
    fun now(): Long
    /** CLOCK_MONOTONIC in ns. */
    fun monoNs(): Long
    /** CPU time of the calling thread in ns (CLOCK_THREAD_CPUTIME_ID). */
    fun threadCpuNs(): Long
    fun sleepMs(ms: Long)
    /** localtime_r of a (clamped by the caller) time. */
    fun localtime(t: Long): Tm
    /** mktime (tm.isdst -1 means "find out"). */
    fun mktime(tm: Tm): Long

    // --- process
    fun getenv(name: String): String?
    /** gethostname, whole (callers cut at the first dot), or null. */
    fun gethostname(): String?
    fun getpid(): Int
    fun getuid(): Int
    /** getpwuid(uid)->pw_name, or null. */
    fun userName(uid: Int): String?
    fun rusage(): Rusage
    fun exit(code: Int): Nothing
    /** SIGPIPE ignored, process-wide: writes to a closed peer fail with EPIPE. */
    fun ignoreSigpipe()
    /** SIGTERM and SIGINT set a flag read by `stopRequested` (the daemon's stop). */
    fun installStopSignals()
    fun stopRequested(): Boolean
    /** The daemon has finished after a stop request (the JVM's shutdown hook waits for this). */
    fun stopFinished()
    fun isatty(fd: Int): Boolean
    /** Write to fd 1 or 2 (all of it; errors ignored). */
    fun writeFd(fd: Int, b: ByteArray, off: Int = 0, len: Int = b.size - off): Boolean
    /** Raise RLIMIT_NOFILE's soft limit toward min(hard, cap); returns min(soft limit after, cap), or -1 when it cannot be read. */
    fun raiseNofile(cap: Long): Long
    fun pageSize(): Long
    /** Start argv[0] (absolute path) with the given argv and environment, stdin and stdout as pipes, stderr inherited. */
    fun spawn(argv: List<String>, env: List<String>): Child?

    // --- files (byte-string paths)
    fun open(path: String, flags: Int, mode: Int = 0x180): VFile
    /** A directory opened read-only as a bare fd (for openAtRd), or -1. */
    fun openDirFd(path: String): Int
    /** openat(dirFd, name, O_RDONLY): the file, or null on any failure. */
    fun openAtRd(dirFd: Int, name: String): VFile?
    fun closeFd(fd: Int)
    /** Whole file (at most `max` bytes, else VErr("Sys")). */
    fun readFile(path: String, max: Long): ByteArray
    /** Names in a directory without "." and "..", or null if it cannot be opened. */
    fun listDir(path: String): List<String>?
    fun mkdir(path: String, mode: Int = 0x1c0)
    fun unlink(path: String): Boolean
    fun rmdir(path: String): Boolean
    fun rename(from: String, to: String)
    fun exists(path: String): Boolean
    /** access(path, X_OK) */
    fun isExecutable(path: String): Boolean
    fun isDir(path: String): Boolean
    fun fileSize(path: String): Long?
    fun mtimeNs(path: String): Long?
    fun readlink(path: String): String?
    fun realpath(path: String): String?
    fun chmod(path: String, mode: Int)
    fun fsyncDir(dir: String)
    fun statvfs(path: String): StatVfs?
    /** flock(LOCK_EX|LOCK_NB) on path (created 0600); a handle to keep, or null when another process holds it. Throws VErr when it cannot be opened. */
    fun lockFile(path: String): Any?

    // --- network interfaces
    /** (interface name, dotted IPv4) for every IPv4 address. */
    fun ipv4Addrs(): List<Pair<String, String>>
}

// ------------------------------------------------------------ shared helpers

const val SIGTERM = 15
const val SIGKILL = 9

fun nowS(): Long = Os.now()

fun lastSep(p: String): Int = maxOf(p.lastIndexOf('/'), p.lastIndexOf('\\'))

fun tempDir(): String {
    val t = Os.getenv("TMPDIR") ?: Os.getenv("TEMP") ?: Os.getenv("TMP") ?: if (Os.isWindows) "." else "/tmp"
    return t.trimEndSet("/\\").ifEmpty { if (Os.isWindows) "." else "/tmp" }
}

fun mkdirp(path: String) {
    if (path.length >= 1024) verr("NameTooLong")
    var i = if (path.length >= 2 && path[1] == ':') 3 else 1
    while (i <= path.length) {
        if (i == path.length || path[i] == '/' || path[i] == '\\') {
            val sub = path.substring(0, i)
            if (sub.isNotEmpty() && !(sub.length == 2 && sub[1] == ':')) {
                try { Os.mkdir(sub) } catch (e: VErr) { if (e.name != "Exists") throw e }
            }
        }
        i++
    }
}

/** Read a small file (sysfs attribute): trimmed content, or null. */
fun readSmall(path: String, max: Int = 4096): String? {
    val f = try { Os.open(path, O.RDONLY) } catch (e: VErr) { return null }
    try {
        val buf = ByteArray(max)
        var n = 0
        while (n < max) {
            val r = try { f.pread(buf, n, max - n, n.toLong()) } catch (e: VErr) { return null }
            if (r == 0) break
            n += r
        }
        return bs(buf, 0, n).trimSet(" \t\r\n")
    } finally { f.close() }
}

/** Whole small file as a byte string, or null. */
fun readText(path: String, max: Long = 1L shl 24): String? =
    try { bs(Os.readFile(path, max)) } catch (e: VErr) { null }

/** Write `data` to dir/name atomically: temp file, fsync, rename, fsync dir. */
fun writeAtomic(dir: String, name: String, data: ByteArray) {
    val tmp = "$dir/.tmp-$name"
    val fin = "$dir/$name"
    if (tmp.length >= 1023) verr("NameTooLong")
    val f = Os.open(tmp, O.WRONLY or O.CREAT or O.TRUNC, 0x180)
    try {
        try {
            f.writeAll(data)
            if (!f.fsync()) verr("Sys")
        } finally { f.close() }
        Os.rename(tmp, fin)
    } catch (e: VErr) {
        Os.unlink(tmp)
        throw e
    }
    Os.fsyncDir(dir)
}

fun fsyncPath(path: String) {
    val f = Os.open(path, if (Os.isWindows) O.RDWR else O.RDONLY)
    try { if (!f.fsync()) verr("Sys") } finally { f.close() }
}

/** Host name cut at the first dot ("localhost" when it cannot be read). */
fun hostname(): String {
    val h = Os.gethostname() ?: return "localhost"
    val dot = h.indexOf('.')
    return if (dot >= 0) h.substring(0, dot) else h
}

fun ipv4Of(name: String): String? = Os.ipv4Addrs().firstOrNull { it.first == name }?.second

/** True when `addr` ("host:port" or "host") names this machine. */
fun isLocalAddr(addr: String): Boolean {
    val i = addr.lastIndexOf(':')
    val host = if (i >= 0) addr.substring(0, i) else addr
    if (host == "localhost" || host.startsWith("127.")) return true
    return Os.ipv4Addrs().any { it.second == host }
}

fun eprint(s: String) {
    val b = s.toBytes()
    Os.writeFd(2, b)
}

/** Buffered stdout (sys.Out), 64 KiB. */
class Out(val fd: Int = 1) {
    private val buf = Buf(CAP)
    fun write(s: String) {
        if (s.length > CAP - buf.len) flush()
        if (s.length > CAP) { Os.writeFd(fd, s.toBytes()); return }
        buf.str(s)
    }
    fun print(s: String) = write(s)
    fun bytes(b: ByteArray) {
        if (b.size > CAP - buf.len) flush()
        if (b.size > CAP) { Os.writeFd(fd, b); return }
        buf.bytes(b)
    }
    /** The buffer to format into directly, flushed first unless `need` bytes fit; call [done] after. */
    fun room(need: Int): Buf {
        if (need > CAP - buf.len) flush()
        return buf
    }
    /** After formatting into [room]: flush once the buffer is full (a long record may have grown it). */
    fun done() {
        if (buf.len >= CAP) flush()
    }
    fun flush() {
        if (buf.len > 0) Os.writeFd(fd, buf.a, 0, buf.len)
        buf.clear()
    }

    companion object { const val CAP = 65536 }
}

/** localTm clamped to years 0..9999, as Zig does. */
fun localTm(t: Long): Tm = Os.localtime(t.coerceIn(-62_167_219_200L + 86400, 253_402_300_799L - 86400))

private fun p2(v: Int) = v.toString().padStart(2, '0')

/** "2026-12-06 14:05" in local time. */
fun fmtLocal(t: Long): String {
    val tm = localTm(t)
    return "${(tm.year + 1900).toString().padStart(4, '0')}-${p2(tm.mon + 1)}-${p2(tm.mday)} ${p2(tm.hour)}:${p2(tm.min)}"
}

/** Parse a duration like 30s, 15m, 12h, 7d, 2w, 3mo, 1y -> seconds. */
fun parseDuration(s: String): Long? {
    if (s.isEmpty()) return null
    var i = 0
    while (i < s.length && s[i] in '0'..'9') i++
    if (i == 0) return null
    val n = parseI64(s.substring(0, i)) ?: return null
    val mult = when (s.substring(i)) {
        "", "s" -> 1L
        "m", "min" -> 60L
        "h" -> 3600L
        "d" -> 86400L
        "w" -> 7 * 86400L
        "mo" -> 30 * 86400L
        "y" -> 365 * 86400L
        else -> return null
    }
    val r = n * mult
    if (mult != 0L && r / mult != n) return null
    return r
}

/** Parse an absolute time: epoch seconds, "YYYY-MM-DD", "YYYY-MM-DDTHH:MM[:SS]" (local). */
fun parseTime(s: String, nowS: Long): Long? {
    val d = parseDuration(s)
    if (d != null) {
        if (s.none { it in "smhdwy" } && d > 1_000_000_000) return d
        return nowS - d
    }
    if (s.length < 10 || s[4] != '-' || s[7] != '-') return null
    fun pi(a: Int, b: Int): Int? = parseI64(s.substring(a, b))?.let { if (it < Int.MIN_VALUE || it > Int.MAX_VALUE) null else it.toInt() }
    val tm = Tm()
    tm.year = (pi(0, 4) ?: return null) - 1900
    tm.mon = (pi(5, 7) ?: return null) - 1
    tm.mday = pi(8, 10) ?: return null
    tm.isdst = -1
    if (s.length >= 16 && (s[10] == 'T' || s[10] == ' ')) {
        tm.hour = pi(11, 13) ?: return null
        tm.min = pi(14, 16) ?: return null
        if (s.length >= 19) tm.sec = pi(17, 19) ?: 0
    }
    return Os.mktime(tm)
}

fun humanBytes(n: Double): String {
    val units = arrayOf("B", "KiB", "MiB", "GiB", "TiB")
    var v = n
    var i = 0
    while (kotlin.math.abs(v) >= 1024 && i + 1 < units.size) { v /= 1024; i++ }
    if (i == 0) return "${zfmt(v, 0)} B"
    return "${zfmt(v, 1)} ${units[i]}"
}

/** The implementation name: "kt" (Kotlin/Native) or "ktjvm" (Kotlin/JVM). */
expect val IMPL: String
