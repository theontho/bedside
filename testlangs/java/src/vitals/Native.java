package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;
import java.util.Optional;

/**
 * Foreign Function and Memory helpers: libc and framework lookups.
 * Every native call in vitals-java goes through a MethodHandle made here.
 */
public final class Native {
    private Native() {}

    public static final Linker LINKER = Linker.nativeLinker();
    public static final SymbolLookup LIBC = LINKER.defaultLookup();
    public static final boolean MAC = System.getProperty("os.name").toLowerCase().contains("mac");
    public static final boolean LINUX = System.getProperty("os.name").toLowerCase().contains("linux");
    public static final boolean WIN = System.getProperty("os.name").toLowerCase().contains("win");

    public static final ValueLayout.OfInt C_INT = ValueLayout.JAVA_INT;
    public static final ValueLayout.OfLong C_LONG = ValueLayout.JAVA_LONG;
    public static final AddressLayout C_PTR = ValueLayout.ADDRESS;

    /** Function `name` from libc (the default lookup), or null when absent. */
    public static MethodHandle fn(String name, FunctionDescriptor fd) {
        Optional<MemorySegment> s = LIBC.find(name);
        if (s.isEmpty()) return null;
        return LINKER.downcallHandle(s.get(), fd);
    }

    /** Like fn, but errno is captured (call with errnoState() as the first argument). */
    public static MethodHandle fnErrno(String name, FunctionDescriptor fd) {
        Optional<MemorySegment> s = LIBC.find(name);
        if (s.isEmpty()) return null;
        return LINKER.downcallHandle(s.get(), fd, Linker.Option.captureCallState("errno"));
    }

    public static final StructLayout CAPTURE = Linker.Option.captureStateLayout();
    private static final java.lang.invoke.VarHandle ERRNO =
            CAPTURE.varHandle(MemoryLayout.PathElement.groupElement("errno"));

    public static int errno(MemorySegment state) {
        return (int) ERRNO.get(state, 0L);
    }

    /** A library opened with dlopen semantics (System.load lookups), or null. */
    public static SymbolLookup lib(String path, Arena arena) {
        try {
            return SymbolLookup.libraryLookup(path, arena);
        } catch (IllegalArgumentException | IllegalCallerException e) {
            return null;
        }
    }

    public static MethodHandle fnIn(SymbolLookup lib, String name, FunctionDescriptor fd) {
        if (lib == null) return null;
        Optional<MemorySegment> s = lib.find(name);
        if (s.isEmpty()) return null;
        return LINKER.downcallHandle(s.get(), fd);
    }

    /** NUL-terminated copy of a byte string (Latin-1 chars as bytes). */
    public static MemorySegment cstr(Arena a, String bstr) {
        byte[] b = Sys.bytes(bstr);
        MemorySegment m = a.allocate(b.length + 1);
        MemorySegment.copy(b, 0, m, ValueLayout.JAVA_BYTE, 0, b.length);
        m.set(ValueLayout.JAVA_BYTE, b.length, (byte) 0);
        return m;
    }

    /** Byte string from a NUL-terminated C string (at most max bytes). */
    public static String fromC(MemorySegment p, long max) {
        if (p == null || p.equals(MemorySegment.NULL)) return null;
        MemorySegment s = p.byteSize() == 0 ? p.reinterpret(max) : p;
        long lim = Math.min(max, s.byteSize());
        int n = 0;
        while (n < lim && s.get(ValueLayout.JAVA_BYTE, n) != 0) n++;
        byte[] b = new byte[n];
        MemorySegment.copy(s, ValueLayout.JAVA_BYTE, 0, b, 0, n);
        return Sys.str(b, 0, n);
    }

    // ------------------------------------------------------------ common libc calls

    private static final MethodHandle GETUID = fn("getuid", FunctionDescriptor.of(C_INT));
    private static final MethodHandle GETPID = fn("getpid", FunctionDescriptor.of(C_INT));
    private static final MethodHandle ISATTY = fn("isatty", FunctionDescriptor.of(C_INT, C_INT));
    private static final MethodHandle FLOCK = fn("flock", FunctionDescriptor.of(C_INT, C_INT, C_INT));
    private static final MethodHandle OPEN = fn("open", FunctionDescriptor.of(C_INT, C_PTR, C_INT, C_INT),
            Linker.Option.firstVariadicArg(2)); // open is variadic: on arm64 macOS the mode goes on the stack
    private static final MethodHandle CLOSE = fn("close", FunctionDescriptor.of(C_INT, C_INT));
    private static final MethodHandle CHMOD = fn("chmod", FunctionDescriptor.of(C_INT, C_PTR, ValueLayout.JAVA_SHORT));
    private static final MethodHandle CHMOD_I = fn("chmod", FunctionDescriptor.of(C_INT, C_PTR, C_INT));
    private static final MethodHandle GETHOSTNAME = fn("gethostname", FunctionDescriptor.of(C_INT, C_PTR, C_LONG));
    private static final MethodHandle FSYNC = fn("fsync", FunctionDescriptor.of(C_INT, C_INT));
    private static final MethodHandle FCNTL = fn("fcntl", FunctionDescriptor.of(C_INT, C_INT, C_INT),
            Linker.Option.firstVariadicArg(2));

    private static MethodHandle fn(String name, FunctionDescriptor fd, Linker.Option... o) {
        Optional<MemorySegment> s = LIBC.find(name);
        if (s.isEmpty()) return null;
        return LINKER.downcallHandle(s.get(), fd, o);
    }

    public static int getuid() {
        if (WIN) return 0;
        try { return (int) GETUID.invokeExact(); } catch (Throwable t) { throw new RuntimeException(t); }
    }

    public static int getpid() {
        if (WIN) return Win32.getpid();
        try { return (int) GETPID.invokeExact(); } catch (Throwable t) { throw new RuntimeException(t); }
    }

    public static boolean isatty(int fd) {
        if (WIN) return Win32.isatty(fd);
        try { return (int) ISATTY.invokeExact(fd) == 1; } catch (Throwable t) { return false; }
    }

    /** open(2) with O_CLOEXEC added; returns fd or -1. */
    public static int open(String path, int flags, int mode) {
        if (WIN) return -1;
        try (Arena a = Arena.ofConfined()) {
            return (int) OPEN.invokeExact(cstr(a, path), flags | O_CLOEXEC, mode);
        } catch (Throwable t) { return -1; }
    }

    public static int close(int fd) {
        if (WIN) return -1;
        try { return (int) CLOSE.invokeExact(fd); } catch (Throwable t) { return -1; }
    }

    public static int flock(int fd, int op) {
        if (WIN) return -1;
        try { return (int) FLOCK.invokeExact(fd, op); } catch (Throwable t) { return -1; }
    }

    /** fsync, or F_FULLFSYNC first on macOS (see Sys.fsync in Zig). */
    public static int fsync(int fd) {
        if (WIN) return -1;
        try {
            if (MAC && (int) FCNTL.invokeExact(fd, 51 /* F_FULLFSYNC */) == 0) return 0;
            return (int) FSYNC.invokeExact(fd);
        } catch (Throwable t) { return -1; }
    }

    public static void chmod(String path, int mode) {
        if (WIN) return;
        try (Arena a = Arena.ofConfined()) {
            if (MAC) { int r = (int) CHMOD.invokeExact(cstr(a, path), (short) mode); }
            else { int r = (int) CHMOD_I.invokeExact(cstr(a, path), mode); }
        } catch (Throwable t) { /* ignore */ }
    }

    public static String gethostname() {
        if (WIN) return Win32.computerName();
        try (Arena a = Arena.ofConfined()) {
            MemorySegment b = a.allocate(256);
            if ((int) GETHOSTNAME.invokeExact(b, 256L) != 0) return null;
            return fromC(b, 256);
        } catch (Throwable t) { return null; }
    }

    private static final MethodHandle CLOCK_GETTIME = fn("clock_gettime", FunctionDescriptor.of(C_INT, C_INT, C_PTR));

    /** CPU time of the calling thread in ns (CLOCK_THREAD_CPUTIME_ID). */
    public static long threadCpuNs() { return WIN ? Win32.threadCpuNs() : clockNs(MAC ? 16 : 3); }

    /** CPU time of the whole process in ns (CLOCK_PROCESS_CPUTIME_ID). */
    public static long processCpuNs() { return WIN ? Win32.processCpuNs() : clockNs(MAC ? 12 : 2); }

    /** CLOCK_MONOTONIC in ns, as Zig's sys.monoNs (counts from boot, not from JVM start). */
    public static long monotonicNs() { return WIN ? Win32.monotonicNs() : clockNs(MAC ? 6 : 1); }

    private static final ThreadLocal<MemorySegment> TS = ThreadLocal.withInitial(() -> Arena.global().allocate(16));

    private static long clockNs(int clock) {
        try {
            MemorySegment ts = TS.get();
            int r = (int) CLOCK_GETTIME.invokeExact(clock, ts);
            return ts.get(ValueLayout.JAVA_LONG, 0) * 1_000_000_000L + ts.get(ValueLayout.JAVA_LONG, 8);
        } catch (Throwable t) { return 0; }
    }

    public static final int O_RDONLY = 0, O_WRONLY = 1, O_RDWR = 2;
    public static final int O_CREAT = MAC ? 0x200 : 0x40;
    public static final int O_TRUNC = MAC ? 0x400 : 0x200;
    public static final int O_APPEND = MAC ? 0x8 : 0x400;
    // Linux x86-64 has 0x10000; arm64 (asm-generic) 0x4000, where 0x10000 is O_DIRECT
    public static final int O_DIRECTORY = MAC ? 0x100000
            : System.getProperty("os.arch").equals("aarch64") ? 0x4000 : 0x10000;
    public static final int O_CLOEXEC = MAC ? 0x1000000 : 0x80000;
    public static final int O_NONBLOCK = MAC ? 0x4 : 0x800;
    public static final int LOCK_EX = 2, LOCK_NB = 4;
}
