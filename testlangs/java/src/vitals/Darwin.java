package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;

import static java.lang.foreign.ValueLayout.*;

/**
 * macOS FFI (darwin.zig): Mach host statistics, sysctl, libproc, notify,
 * CoreFoundation and IOKit, plus the private IOReport / IOHIDEventSystem /
 * SystemConfiguration symbols. Everything goes through FFM MethodHandles
 * made once; on Linux every handle is null and nothing here is called.
 *
 * Conventions: a CF object or an IOKit object is a MemorySegment (address
 * only, size 0) or an int (mach port). Wrappers swallow Throwable from
 * invokeExact into an error result, the way the Zig externs cannot throw.
 */
public final class Darwin {
    private Darwin() {}

    static final Arena G = Arena.global();
    static final Linker L = Native.LINKER;
    static final MemorySegment NULL = MemorySegment.NULL;

    static final SymbolLookup CF_LIB = Native.MAC
            ? Native.lib("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", G) : null;
    static final SymbolLookup IOKIT_LIB = Native.MAC
            ? Native.lib("/System/Library/Frameworks/IOKit.framework/IOKit", G) : null;

    private static MethodHandle c(String name, FunctionDescriptor fd) {
        return Native.MAC ? Native.fn(name, fd) : null;
    }

    private static MethodHandle cf(String name, FunctionDescriptor fd) {
        return Native.fnIn(CF_LIB, name, fd);
    }

    private static MethodHandle io(String name, FunctionDescriptor fd) {
        return Native.fnIn(IOKIT_LIB, name, fd);
    }

    private static FunctionDescriptor fd(MemoryLayout ret, MemoryLayout... args) {
        return ret == null ? FunctionDescriptor.ofVoid(args) : FunctionDescriptor.of(ret, args);
    }

    static RuntimeException rt(Throwable t) {
        return t instanceof RuntimeException r ? r : new RuntimeException(t);
    }

    // ------------------------------------------------------------ libSystem

    static final MethodHandle MACH_HOST_SELF = c("mach_host_self", fd(JAVA_INT));
    static final MethodHandle MACH_TASK_SELF = c("mach_task_self", fd(JAVA_INT));
    static final MethodHandle HOST_PROCESSOR_INFO = c("host_processor_info",
            fd(JAVA_INT, JAVA_INT, JAVA_INT, ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle HOST_STATISTICS64 = c("host_statistics64",
            fd(JAVA_INT, JAVA_INT, JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle VM_DEALLOCATE = c("vm_deallocate", fd(JAVA_INT, JAVA_INT, JAVA_LONG, JAVA_LONG));
    static final MethodHandle MACH_PORT_DEALLOCATE = c("mach_port_deallocate", fd(JAVA_INT, JAVA_INT, JAVA_INT));
    static final MethodHandle GETLOADAVG = c("getloadavg", fd(JAVA_INT, ADDRESS, JAVA_INT));
    static final MethodHandle SYSCTL = c("sysctl", fd(JAVA_INT, ADDRESS, JAVA_INT, ADDRESS, ADDRESS, ADDRESS, JAVA_LONG));
    static final MethodHandle SYSCTLBYNAME = c("sysctlbyname", fd(JAVA_INT, ADDRESS, ADDRESS, ADDRESS, ADDRESS, JAVA_LONG));
    static final MethodHandle PROC_LISTALLPIDS = c("proc_listallpids", fd(JAVA_INT, ADDRESS, JAVA_INT));
    static final MethodHandle PROC_NAME = c("proc_name", fd(JAVA_INT, JAVA_INT, ADDRESS, JAVA_INT));
    static final MethodHandle PROC_PID_RUSAGE = c("proc_pid_rusage", fd(JAVA_INT, JAVA_INT, JAVA_INT, ADDRESS));
    static final MethodHandle PROC_PIDINFO = c("proc_pidinfo", fd(JAVA_INT, JAVA_INT, JAVA_INT, JAVA_LONG, ADDRESS, JAVA_INT));
    static final MethodHandle MACH_TIMEBASE_INFO = c("mach_timebase_info", fd(JAVA_INT, ADDRESS));
    static final MethodHandle IF_INDEXTONAME = c("if_indextoname", fd(ADDRESS, JAVA_INT, ADDRESS));
    static final MethodHandle NOTIFY_REGISTER_CHECK = c("notify_register_check", fd(JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle NOTIFY_GET_STATE = c("notify_get_state", fd(JAVA_INT, JAVA_INT, ADDRESS));
    static final MethodHandle NOTIFY_CANCEL = c("notify_cancel", fd(JAVA_INT, JAVA_INT));
    static final MethodHandle GETIFADDRS = c("getifaddrs", fd(JAVA_INT, ADDRESS));
    static final MethodHandle FREEIFADDRS = c("freeifaddrs", fd(null, ADDRESS));
    static final MethodHandle ACCESS = c("access", fd(JAVA_INT, ADDRESS, JAVA_INT));

    public static final int PROCESSOR_CPU_LOAD_INFO = 2;
    public static final int HOST_VM_INFO64 = 4;
    public static final int AF_INET = 2;

    public static int machHostSelf() {
        try { return (int) MACH_HOST_SELF.invokeExact(); } catch (Throwable t) { throw rt(t); }
    }

    public static int machTaskSelf() {
        try { return (int) MACH_TASK_SELF.invokeExact(); } catch (Throwable t) { throw rt(t); }
    }

    /** host_processor_info; outCount, info (pointer) and infoCount are out-parameters. */
    public static int hostProcessorInfo(int host, int flavor, MemorySegment outCount, MemorySegment info, MemorySegment infoCount) {
        try { return (int) HOST_PROCESSOR_INFO.invokeExact(host, flavor, outCount, info, infoCount); } catch (Throwable t) { return -1; }
    }

    public static int hostStatistics64(int host, int flavor, MemorySegment info, MemorySegment count) {
        try { return (int) HOST_STATISTICS64.invokeExact(host, flavor, info, count); } catch (Throwable t) { return -1; }
    }

    public static int vmDeallocate(int task, long addr, long size) {
        try { return (int) VM_DEALLOCATE.invokeExact(task, addr, size); } catch (Throwable t) { return -1; }
    }

    public static int machPortDeallocate(int task, int name) {
        try { return (int) MACH_PORT_DEALLOCATE.invokeExact(task, name); } catch (Throwable t) { return -1; }
    }

    public static int getloadavg(MemorySegment loads, int n) {
        try { return (int) GETLOADAVG.invokeExact(loads, n); } catch (Throwable t) { return -1; }
    }

    /** sysctl(3): mib is n ints; oldp may be NULL; oldlenp points at a size_t. */
    public static int sysctl(MemorySegment mib, int n, MemorySegment oldp, MemorySegment oldlenp, MemorySegment newp, long newlen) {
        try { return (int) SYSCTL.invokeExact(mib, n, oldp, oldlenp, newp, newlen); } catch (Throwable t) { return -1; }
    }

    public static int sysctlbyname(MemorySegment name, MemorySegment oldp, MemorySegment oldlenp, MemorySegment newp, long newlen) {
        try { return (int) SYSCTLBYNAME.invokeExact(name, oldp, oldlenp, newp, newlen); } catch (Throwable t) { return -1; }
    }

    public static int procListAllPids(MemorySegment buf, int size) {
        try { return (int) PROC_LISTALLPIDS.invokeExact(buf, size); } catch (Throwable t) { return -1; }
    }

    public static int procName(int pid, MemorySegment buf, int size) {
        try { return (int) PROC_NAME.invokeExact(pid, buf, size); } catch (Throwable t) { return -1; }
    }

    /** proc_pid_rusage(pid, flavor, buf): buf at least RUSAGE_SIZE bytes. */
    public static int procPidRusage(int pid, int flavor, MemorySegment buf) {
        try { return (int) PROC_PID_RUSAGE.invokeExact(pid, flavor, buf); } catch (Throwable t) { return -1; }
    }

    public static int procPidinfo(int pid, int flavor, long arg, MemorySegment buf, int size) {
        try { return (int) PROC_PIDINFO.invokeExact(pid, flavor, arg, buf, size); } catch (Throwable t) { return -1; }
    }

    /** {numer, denom} of mach_timebase_info, or null when it fails or denom is 0. */
    public static long[] machTimebaseInfo() {
        if (MACH_TIMEBASE_INFO == null) return null;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment tb = a.allocate(8);
            if ((int) MACH_TIMEBASE_INFO.invokeExact(tb) != 0) return null;
            long num = Integer.toUnsignedLong(tb.get(JAVA_INT, 0));
            long den = Integer.toUnsignedLong(tb.get(JAVA_INT, 4));
            if (den == 0) return null;
            return new long[] {num, den};
        } catch (Throwable t) {
            return null;
        }
    }

    public static MemorySegment ifIndexToName(int index, MemorySegment name) {
        try { return (MemorySegment) IF_INDEXTONAME.invokeExact(index, name); } catch (Throwable t) { return NULL; }
    }

    public static int notifyRegisterCheck(MemorySegment name, MemorySegment token) {
        try { return (int) NOTIFY_REGISTER_CHECK.invokeExact(name, token); } catch (Throwable t) { return -1; }
    }

    public static int notifyGetState(int token, MemorySegment state) {
        try { return (int) NOTIFY_GET_STATE.invokeExact(token, state); } catch (Throwable t) { return -1; }
    }

    public static int notifyCancel(int token) {
        try { return (int) NOTIFY_CANCEL.invokeExact(token); } catch (Throwable t) { return -1; }
    }

    public static int getifaddrs(MemorySegment head) {
        try { return (int) GETIFADDRS.invokeExact(head); } catch (Throwable t) { return -1; }
    }

    public static void freeifaddrs(MemorySegment ifa) {
        try { FREEIFADDRS.invokeExact(ifa); } catch (Throwable t) { /* ignore */ }
    }

    /** access(2) with mode (1 = X_OK). */
    public static boolean access(String path, int mode) {
        if (ACCESS == null) return false;
        try (Arena a = Arena.ofConfined()) {
            return (int) ACCESS.invokeExact(Native.cstr(a, path), mode) == 0;
        } catch (Throwable t) {
            return false;
        }
    }

    // ------------------------------------------------------------ structs

    /**
     * struct rusage_info_v6 (sys/resource.h): a 16-byte UUID, then u64 fields.
     * f(k) is the k-th u64: 0 user_time, 1 system_time (mach absolute units),
     * 7 phys_footprint, 8 proc_start_abstime, 10/11 child user/system,
     * 16/17 diskio bytes read/written, 31 billed_energy, 40 energy_nj. Sized
     * past every SDK's v6 so a newer kernel's longer struct never overruns it.
     */
    public static final long RUSAGE_SIZE = 16 + 80 * 8;

    /** A reusable rusage buffer (one per reader; not thread-safe). */
    public static final class RusageV6 {
        public final MemorySegment seg;

        public RusageV6(Arena a) {
            seg = a.allocate(RUSAGE_SIZE, 8);
        }

        public RusageV6() {
            this(Arena.ofAuto());
        }

        /** proc_pid_rusage(pid, flavor) into this buffer; 0 on success. */
        public int read(int pid, int flavor) {
            return procPidRusage(pid, flavor, seg);
        }

        /** The k-th u64 field (as a Java long holding the u64 bits). */
        public long f(int k) {
            return seg.get(JAVA_LONG_UNALIGNED, 16 + 8L * k);
        }
    }

    /** struct proc_bsdshortinfo (PROC_PIDTBSDSHORTINFO = 13), 64 bytes. */
    public static final int BSD_SHORT_INFO_SIZE = 64;
    public static final int BSD_SHORT_COMM_OFF = 16;
    public static final int BSD_SHORT_UID_OFF = 36;

    /** struct kinfo_proc (LP64): 648 bytes; p_starttime at 0, p_pid at 40, e_ppid at 560. */
    public static final int KINFO_PROC_SIZE = 648;

    /** VmStats64 field offsets (vm_statistics64). */
    public static final class Vm {
        public static final int SIZE = 152;
        public static final int FREE = 0, ACTIVE = 4, INACTIVE = 8, WIRE = 12;
        public static final int ZERO_FILL = 16, REACTIVATIONS = 24, PAGEINS = 32, PAGEOUTS = 40, FAULTS = 48,
                COW_FAULTS = 56, LOOKUPS = 64, HITS = 72, PURGES = 80;
        public static final int PURGEABLE = 88, SPECULATIVE = 92;
        public static final int DECOMPRESSIONS = 96, COMPRESSIONS = 104, SWAPINS = 112, SWAPOUTS = 120;
        public static final int COMPRESSOR_PAGES = 128, THROTTLED = 132, EXTERNAL = 136, INTERNAL = 140;
        public static final int TOTAL_UNCOMPRESSED = 144;
        /** host_statistics64 count in natural_t units */
        public static final int COUNT = SIZE / 4;
    }

    /** struct xsw_usage: total, avail, used (u64), pagesize, encrypted. */
    public static final int XSW_SIZE = 32;

    // ------------------------------------------------------------ sysctl helpers

    /** sysctlbyname integer of `size` bytes (4 or 8), or null. */
    public static Long sysctlInt(String name, int size) {
        if (SYSCTLBYNAME == null) return null;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment v = a.allocate(8);
            MemorySegment len = a.allocate(8);
            len.set(JAVA_LONG, 0, size);
            if (sysctlbyname(Native.cstr(a, name), v, len, NULL, 0) != 0) return null;
            return size == 8 ? v.get(JAVA_LONG, 0) : (long) v.get(JAVA_INT, 0);
        }
    }

    /** sysctlbyname string (up to cap bytes, sliced at the first NUL), or null. */
    public static String sysctlStr(String name, int cap) {
        if (SYSCTLBYNAME == null) return null;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment v = a.allocate(cap);
            MemorySegment len = a.allocate(8);
            len.set(JAVA_LONG, 0, cap);
            if (sysctlbyname(Native.cstr(a, name), v, len, NULL, 0) != 0) return null;
            long n = len.get(JAVA_LONG, 0);
            if (n == 0) return null;
            return Native.fromC(v, Math.min(n, cap));
        }
    }

    /** sysctl by MIB into `buf` (len bytes); returns the length written or -1. */
    public static long sysctlMib(int[] mibv, MemorySegment buf, long len) {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment mib = a.allocate(4L * mibv.length);
            for (int i = 0; i < mibv.length; i++) mib.setAtIndex(JAVA_INT, i, mibv[i]);
            MemorySegment lp = a.allocate(8);
            lp.set(JAVA_LONG, 0, len);
            if (sysctl(mib, mibv.length, buf == null ? NULL : buf, lp, NULL, 0) != 0) return -1;
            return lp.get(JAVA_LONG, 0);
        }
    }

    /**
     * Every pid, in a buffer grown to what the kernel reports (plus slack for
     * processes started meanwhile; a full buffer is grown and asked again).
     * Sized from proc_listallpids(NULL, 0) as the Swift port does: the Zig
     * port once capped the buffer at 8,192 pids.
     */
    public static final class PidList {
        private Arena arena = Arena.ofShared();
        public MemorySegment buf = MemorySegment.NULL;
        public int cap = 0;
        public int n = 0;

        private void resize(int want) {
            Arena old = arena;
            arena = Arena.ofShared();
            buf = arena.allocate(4L * want, 4);
            cap = want;
            old.close();
        }

        /** Refresh; returns the count (0 on failure). */
        public int load() {
            n = 0;
            if (PROC_LISTALLPIDS == null) return 0;
            while (true) {
                int need = procListAllPids(NULL, 0);
                int want = Math.max(need, 64) + 64;
                if (cap < want) resize(want + want / 4);
                int k = procListAllPids(buf, cap * 4);
                if (k <= 0) return 0;
                if (k < cap) {
                    n = k;
                    return k;
                }
                resize(cap * 2);
            }
        }

        public int get(int i) {
            return buf.getAtIndex(JAVA_INT, i);
        }

        public void close() {
            arena.close();
            arena = Arena.ofShared();
            buf = MemorySegment.NULL;
            cap = 0;
            n = 0;
        }
    }

    // ------------------------------------------------------------ CoreFoundation

    static final MethodHandle CF_RELEASE = cf("CFRelease", fd(null, ADDRESS));
    static final MethodHandle CF_RETAIN = cf("CFRetain", fd(ADDRESS, ADDRESS));
    static final MethodHandle CF_GET_TYPE_ID = cf("CFGetTypeID", fd(JAVA_LONG, ADDRESS));
    static final MethodHandle CF_STRING_GET_TYPE_ID = cf("CFStringGetTypeID", fd(JAVA_LONG));
    static final MethodHandle CF_NUMBER_GET_TYPE_ID = cf("CFNumberGetTypeID", fd(JAVA_LONG));
    static final MethodHandle CF_DICTIONARY_GET_TYPE_ID = cf("CFDictionaryGetTypeID", fd(JAVA_LONG));
    static final MethodHandle CF_ARRAY_GET_TYPE_ID = cf("CFArrayGetTypeID", fd(JAVA_LONG));
    static final MethodHandle CF_DATA_GET_TYPE_ID = cf("CFDataGetTypeID", fd(JAVA_LONG));
    static final MethodHandle CF_BOOLEAN_GET_TYPE_ID = cf("CFBooleanGetTypeID", fd(JAVA_LONG));
    static final MethodHandle CF_BOOLEAN_GET_VALUE = cf("CFBooleanGetValue", fd(JAVA_BYTE, ADDRESS));
    static final MethodHandle CF_STRING_CREATE_WITH_CSTRING = cf("CFStringCreateWithCString",
            fd(ADDRESS, ADDRESS, ADDRESS, JAVA_INT));
    static final MethodHandle CF_STRING_GET_CSTRING = cf("CFStringGetCString",
            fd(JAVA_BYTE, ADDRESS, ADDRESS, JAVA_LONG, JAVA_INT));
    static final MethodHandle CF_DICTIONARY_GET_VALUE = cf("CFDictionaryGetValue", fd(ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle CF_DICTIONARY_GET_COUNT = cf("CFDictionaryGetCount", fd(JAVA_LONG, ADDRESS));
    static final MethodHandle CF_DICTIONARY_CREATE_MUTABLE_COPY = cf("CFDictionaryCreateMutableCopy",
            fd(ADDRESS, ADDRESS, JAVA_LONG, ADDRESS));
    static final MethodHandle CF_DICTIONARY_CREATE_MUTABLE = cf("CFDictionaryCreateMutable",
            fd(ADDRESS, ADDRESS, JAVA_LONG, ADDRESS, ADDRESS));
    static final MethodHandle CF_DICTIONARY_SET_VALUE = cf("CFDictionarySetValue", fd(null, ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle CF_ARRAY_CREATE_MUTABLE = cf("CFArrayCreateMutable", fd(ADDRESS, ADDRESS, JAVA_LONG, ADDRESS));
    static final MethodHandle CF_ARRAY_APPEND_VALUE = cf("CFArrayAppendValue", fd(null, ADDRESS, ADDRESS));
    static final MethodHandle CF_ARRAY_GET_COUNT = cf("CFArrayGetCount", fd(JAVA_LONG, ADDRESS));
    static final MethodHandle CF_ARRAY_GET_VALUE_AT_INDEX = cf("CFArrayGetValueAtIndex", fd(ADDRESS, ADDRESS, JAVA_LONG));
    static final MethodHandle CF_NUMBER_CREATE = cf("CFNumberCreate", fd(ADDRESS, ADDRESS, JAVA_LONG, ADDRESS));
    static final MethodHandle CF_NUMBER_GET_VALUE = cf("CFNumberGetValue", fd(JAVA_BYTE, ADDRESS, JAVA_LONG, ADDRESS));
    static final MethodHandle CF_DATA_GET_LENGTH = cf("CFDataGetLength", fd(JAVA_LONG, ADDRESS));
    static final MethodHandle CF_DATA_GET_BYTE_PTR = cf("CFDataGetBytePtr", fd(ADDRESS, ADDRESS));

    private static MemorySegment sym(SymbolLookup lib, String name) {
        if (lib == null) return NULL;
        return lib.find(name).orElse(NULL);
    }

    public static final MemorySegment K_CF_TYPE_ARRAY_CALLBACKS = sym(CF_LIB, "kCFTypeArrayCallBacks");
    public static final MemorySegment K_CF_TYPE_DICTIONARY_KEY_CALLBACKS = sym(CF_LIB, "kCFTypeDictionaryKeyCallBacks");
    public static final MemorySegment K_CF_TYPE_DICTIONARY_VALUE_CALLBACKS = sym(CF_LIB, "kCFTypeDictionaryValueCallBacks");

    public static final int UTF8 = 0x08000100;
    public static final long K_CF_NUMBER_SINT32 = 3;
    public static final long K_CF_NUMBER_SINT64 = 4;
    public static final long K_CF_NUMBER_DOUBLE = 13;

    public static final long STRING_TYPE = typeId(CF_STRING_GET_TYPE_ID);
    public static final long NUMBER_TYPE = typeId(CF_NUMBER_GET_TYPE_ID);
    public static final long DICTIONARY_TYPE = typeId(CF_DICTIONARY_GET_TYPE_ID);
    public static final long ARRAY_TYPE = typeId(CF_ARRAY_GET_TYPE_ID);
    public static final long DATA_TYPE = typeId(CF_DATA_GET_TYPE_ID);
    public static final long BOOLEAN_TYPE = typeId(CF_BOOLEAN_GET_TYPE_ID);

    private static long typeId(MethodHandle h) {
        if (h == null) return -1;
        try { return (long) h.invokeExact(); } catch (Throwable t) { return -1; }
    }

    public static boolean isNull(MemorySegment p) {
        return p == null || p.address() == 0;
    }

    public static void cfRelease(MemorySegment cf) {
        if (isNull(cf)) return;
        try { CF_RELEASE.invokeExact(cf); } catch (Throwable t) { throw rt(t); }
    }

    public static MemorySegment cfRetain(MemorySegment cf) {
        try { return (MemorySegment) CF_RETAIN.invokeExact(cf); } catch (Throwable t) { throw rt(t); }
    }

    public static long cfGetTypeId(MemorySegment cf) {
        try { return (long) CF_GET_TYPE_ID.invokeExact(cf); } catch (Throwable t) { throw rt(t); }
    }

    /** A CFString for a byte string; the caller releases it (or keeps it for the process). */
    public static MemorySegment cfStringCreate(String s) {
        try (Arena a = Arena.ofConfined()) {
            return (MemorySegment) CF_STRING_CREATE_WITH_CSTRING.invokeExact(NULL, Native.cstr(a, s), UTF8);
        } catch (Throwable t) {
            throw rt(t);
        }
    }

    /** A CFString constant created once (never released: lives for the process). */
    public static MemorySegment cfstr(String s) {
        return cfStringCreate(s);
    }

    private static final ThreadLocal<MemorySegment> STRBUF = ThreadLocal.withInitial(() -> Arena.global().allocate(512));

    /** A CFString's UTF-8 bytes (up to cap-1 bytes, cap <= 512), "" when not a string. */
    public static String cfToStr(MemorySegment s, int cap) {
        if (isNull(s)) return "";
        if (cfGetTypeId(s) != STRING_TYPE) return "";
        MemorySegment buf = STRBUF.get();
        int n = Math.min(cap, 512);
        try {
            if ((byte) CF_STRING_GET_CSTRING.invokeExact(s, buf, (long) n, UTF8) == 0) return "";
        } catch (Throwable t) {
            return "";
        }
        return Native.fromC(buf, n);
    }

    /** CFNumber (as i64) or CFBoolean (0/1) value, or null. */
    public static Long cfToI64(MemorySegment v) {
        if (isNull(v)) return null;
        long t = cfGetTypeId(v);
        try {
            if (t == BOOLEAN_TYPE) return (long) (byte) CF_BOOLEAN_GET_VALUE.invokeExact(v);
            if (t != NUMBER_TYPE) return null;
            MemorySegment out = NUMBUF.get();
            out.set(JAVA_LONG, 0, 0);
            if ((byte) CF_NUMBER_GET_VALUE.invokeExact(v, K_CF_NUMBER_SINT64, out) == 0) return null;
            return out.get(JAVA_LONG, 0);
        } catch (Throwable e) {
            return null;
        }
    }

    private static final ThreadLocal<MemorySegment> NUMBUF = ThreadLocal.withInitial(() -> Arena.global().allocate(8, 8));

    /** CFNumber as a double (kCFNumberDoubleType), or NaN. */
    public static double cfToF64(MemorySegment v) {
        if (isNull(v) || cfGetTypeId(v) != NUMBER_TYPE) return Double.NaN;
        MemorySegment out = NUMBUF.get();
        try {
            if ((byte) CF_NUMBER_GET_VALUE.invokeExact(v, K_CF_NUMBER_DOUBLE, out) == 0) return Double.NaN;
        } catch (Throwable e) {
            return Double.NaN;
        }
        return out.get(JAVA_DOUBLE, 0);
    }

    public static MemorySegment dictGet(MemorySegment d, MemorySegment key) {
        if (isNull(d)) return NULL;
        try { return (MemorySegment) CF_DICTIONARY_GET_VALUE.invokeExact(d, key); } catch (Throwable t) { throw rt(t); }
    }

    public static Long dictI64(MemorySegment d, MemorySegment key) {
        return cfToI64(dictGet(d, key));
    }

    public static long dictCount(MemorySegment d) {
        try { return (long) CF_DICTIONARY_GET_COUNT.invokeExact(d); } catch (Throwable t) { throw rt(t); }
    }

    public static MemorySegment dictCreateMutableCopy(long cap, MemorySegment d) {
        try { return (MemorySegment) CF_DICTIONARY_CREATE_MUTABLE_COPY.invokeExact(NULL, cap, d); } catch (Throwable t) { throw rt(t); }
    }

    public static MemorySegment dictCreateMutable() {
        try {
            return (MemorySegment) CF_DICTIONARY_CREATE_MUTABLE.invokeExact(NULL, 0L,
                    K_CF_TYPE_DICTIONARY_KEY_CALLBACKS, K_CF_TYPE_DICTIONARY_VALUE_CALLBACKS);
        } catch (Throwable t) {
            throw rt(t);
        }
    }

    public static void dictSet(MemorySegment d, MemorySegment k, MemorySegment v) {
        try { CF_DICTIONARY_SET_VALUE.invokeExact(d, k, v); } catch (Throwable t) { throw rt(t); }
    }

    public static MemorySegment arrayCreateMutable() {
        try { return (MemorySegment) CF_ARRAY_CREATE_MUTABLE.invokeExact(NULL, 0L, K_CF_TYPE_ARRAY_CALLBACKS); } catch (Throwable t) { throw rt(t); }
    }

    public static void arrayAppend(MemorySegment a, MemorySegment v) {
        try { CF_ARRAY_APPEND_VALUE.invokeExact(a, v); } catch (Throwable t) { throw rt(t); }
    }

    public static long arrayCount(MemorySegment a) {
        if (isNull(a)) return 0;
        try { return (long) CF_ARRAY_GET_COUNT.invokeExact(a); } catch (Throwable t) { throw rt(t); }
    }

    public static MemorySegment arrayGet(MemorySegment a, long i) {
        try { return (MemorySegment) CF_ARRAY_GET_VALUE_AT_INDEX.invokeExact(a, i); } catch (Throwable t) { throw rt(t); }
    }

    /** A CFNumber of type `ty` from the value at `v`; the caller releases it. */
    public static MemorySegment numberCreate(long ty, MemorySegment v) {
        try { return (MemorySegment) CF_NUMBER_CREATE.invokeExact(NULL, ty, v); } catch (Throwable t) { throw rt(t); }
    }

    public static MemorySegment numberCreateI32(int v) {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment m = a.allocate(4);
            m.set(JAVA_INT, 0, v);
            return numberCreate(K_CF_NUMBER_SINT32, m);
        }
    }

    /** The bytes of a CFData, or null when `v` is not one. */
    public static byte[] cfData(MemorySegment v) {
        if (isNull(v) || cfGetTypeId(v) != DATA_TYPE) return null;
        try {
            long n = (long) CF_DATA_GET_LENGTH.invokeExact(v);
            MemorySegment p = (MemorySegment) CF_DATA_GET_BYTE_PTR.invokeExact(v);
            if (n <= 0 || isNull(p)) return new byte[0];
            return p.reinterpret(n).toArray(JAVA_BYTE);
        } catch (Throwable t) {
            return null;
        }
    }

    // ------------------------------------------------------------ IOKit

    static final MethodHandle IO_SERVICE_MATCHING = io("IOServiceMatching", fd(ADDRESS, ADDRESS));
    static final MethodHandle IO_SERVICE_GET_MATCHING_SERVICE = io("IOServiceGetMatchingService", fd(JAVA_INT, JAVA_INT, ADDRESS));
    static final MethodHandle IO_SERVICE_GET_MATCHING_SERVICES = io("IOServiceGetMatchingServices",
            fd(JAVA_INT, JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle IO_ITERATOR_NEXT = io("IOIteratorNext", fd(JAVA_INT, JAVA_INT));
    static final MethodHandle IO_OBJECT_RELEASE = io("IOObjectRelease", fd(JAVA_INT, JAVA_INT));
    static final MethodHandle IO_REGISTRY_ENTRY_CREATE_CF_PROPERTY = io("IORegistryEntryCreateCFProperty",
            fd(ADDRESS, JAVA_INT, ADDRESS, ADDRESS, JAVA_INT));
    static final MethodHandle IO_REGISTRY_ENTRY_SEARCH_CF_PROPERTY = io("IORegistryEntrySearchCFProperty",
            fd(ADDRESS, JAVA_INT, ADDRESS, ADDRESS, ADDRESS, JAVA_INT));
    static final MethodHandle IO_REGISTRY_ENTRY_GET_CHILD_ENTRY = io("IORegistryEntryGetChildEntry",
            fd(JAVA_INT, JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle IO_REGISTRY_ENTRY_GET_NAME = io("IORegistryEntryGetName", fd(JAVA_INT, JAVA_INT, ADDRESS));
    static final MethodHandle IO_SERVICE_OPEN = io("IOServiceOpen", fd(JAVA_INT, JAVA_INT, JAVA_INT, JAVA_INT, ADDRESS));
    static final MethodHandle IO_SERVICE_CLOSE = io("IOServiceClose", fd(JAVA_INT, JAVA_INT));
    static final MethodHandle IO_CONNECT_CALL_STRUCT_METHOD = io("IOConnectCallStructMethod",
            fd(JAVA_INT, JAVA_INT, JAVA_INT, ADDRESS, JAVA_LONG, ADDRESS, ADDRESS));

    /** IOServiceMatching(name): a dictionary the matching call consumes. */
    public static MemorySegment ioServiceMatching(String name) {
        try (Arena a = Arena.ofConfined()) {
            return (MemorySegment) IO_SERVICE_MATCHING.invokeExact(Native.cstr(a, name));
        } catch (Throwable t) {
            throw rt(t);
        }
    }

    /** IOServiceGetMatchingService (consumes `matching`); 0 when none. */
    public static int ioServiceGetMatchingService(MemorySegment matching) {
        try { return (int) IO_SERVICE_GET_MATCHING_SERVICE.invokeExact(0, matching); } catch (Throwable t) { throw rt(t); }
    }

    /** IOServiceGetMatchingServices (consumes `matching`): the iterator, or 0. */
    public static int ioServiceGetMatchingServices(MemorySegment matching) {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment it = a.allocate(4);
            if ((int) IO_SERVICE_GET_MATCHING_SERVICES.invokeExact(0, matching, it) != 0) return 0;
            return it.get(JAVA_INT, 0);
        } catch (Throwable t) {
            throw rt(t);
        }
    }

    public static int ioIteratorNext(int it) {
        try { return (int) IO_ITERATOR_NEXT.invokeExact(it); } catch (Throwable t) { throw rt(t); }
    }

    public static void ioObjectRelease(int o) {
        if (o == 0) return;
        try { int r = (int) IO_OBJECT_RELEASE.invokeExact(o); } catch (Throwable t) { throw rt(t); }
    }

    /** IORegistryEntryCreateCFProperty (the caller releases a non-NULL result). */
    public static MemorySegment ioRegistryEntryCreateCFProperty(int e, MemorySegment key) {
        try { return (MemorySegment) IO_REGISTRY_ENTRY_CREATE_CF_PROPERTY.invokeExact(e, key, NULL, 0); } catch (Throwable t) { throw rt(t); }
    }

    public static MemorySegment ioRegistryEntrySearchCFProperty(int e, MemorySegment plane, MemorySegment key, int opts) {
        try { return (MemorySegment) IO_REGISTRY_ENTRY_SEARCH_CF_PROPERTY.invokeExact(e, plane, key, NULL, opts); } catch (Throwable t) { throw rt(t); }
    }

    /** The child entry in `plane`, or 0. */
    public static int ioRegistryEntryGetChildEntry(int e, MemorySegment plane) {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment ch = a.allocate(4);
            if ((int) IO_REGISTRY_ENTRY_GET_CHILD_ENTRY.invokeExact(e, plane, ch) != 0) return 0;
            return ch.get(JAVA_INT, 0);
        } catch (Throwable t) {
            throw rt(t);
        }
    }

    /** IORegistryEntryGetName, or null. */
    public static String ioRegistryEntryGetName(int e) {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment nb = a.allocate(128);
            if ((int) IO_REGISTRY_ENTRY_GET_NAME.invokeExact(e, nb) != 0) return null;
            return Native.fromC(nb, 128);
        } catch (Throwable t) {
            throw rt(t);
        }
    }

    // ------------------------------------------------------------ SMC

    /** big-endian four-character code */
    public static int fourcc(String k) {
        return (k.charAt(0) & 0xff) << 24 | (k.charAt(1) & 0xff) << 16 | (k.charAt(2) & 0xff) << 8 | (k.charAt(3) & 0xff);
    }

    public static String fourccStr(int k) {
        return new String(new char[] {(char) ((k >>> 24) & 0xff), (char) ((k >>> 16) & 0xff), (char) ((k >>> 8) & 0xff), (char) (k & 0xff)});
    }

    static final int FLT = fourcc("flt "), SP78 = fourcc("sp78"), FPE2 = fourcc("fpe2"),
            UI8 = fourcc("ui8 "), UI16 = fourcc("ui16"), UI32 = fourcc("ui32");

    /**
     * AppleSMC user client (no root needed), as used by macmon: open the
     * "AppleSMCKeysEndpoint" service and call selector 2 with SMCKeyData_t
     * (80 bytes: key@0, info_size@28, info_type@32, result@40, data8@42,
     * data32@44, bytes@48). The in/out buffers are allocated once.
     */
    public static final class Smc {
        final int conn;
        private final Arena arena = Arena.ofShared();
        private final MemorySegment in = arena.allocate(80, 8);
        private final MemorySegment out = arena.allocate(80, 8);
        private final MemorySegment sz = arena.allocate(8, 8);

        private Smc(int conn) {
            this.conn = conn;
        }

        public static Smc open() {
            if (IO_SERVICE_MATCHING == null) return null;
            int it = ioServiceGetMatchingServices(ioServiceMatching("AppleSMC"));
            if (it == 0) return null;
            try {
                while (true) {
                    int o = ioIteratorNext(it);
                    if (o == 0) return null;
                    try {
                        String nm = ioRegistryEntryGetName(o);
                        if (nm == null || !nm.equals("AppleSMCKeysEndpoint")) continue;
                        try (Arena a = Arena.ofConfined()) {
                            MemorySegment conn = a.allocate(4);
                            if ((int) IO_SERVICE_OPEN.invokeExact(o, machTaskSelf(), 0, conn) != 0) return null;
                            return new Smc(conn.get(JAVA_INT, 0));
                        } catch (Throwable t) {
                            return null;
                        }
                    } finally {
                        ioObjectRelease(o);
                    }
                }
            } finally {
                ioObjectRelease(it);
            }
        }

        public void close() {
            try { int r = (int) IO_SERVICE_CLOSE.invokeExact(conn); } catch (Throwable t) { /* ignore */ }
            arena.close();
        }

        /** One call; true when out holds a result with result == 0. */
        private boolean call(int key, int infoSize, int infoType, int data8, int data32) {
            in.fill((byte) 0);
            in.set(JAVA_INT, 0, key);
            in.set(JAVA_INT, 28, infoSize);
            in.set(JAVA_INT, 32, infoType);
            in.set(JAVA_BYTE, 42, (byte) data8);
            in.set(JAVA_INT, 44, data32);
            out.fill((byte) 0);
            sz.set(JAVA_LONG, 0, 80);
            try {
                if ((int) IO_CONNECT_CALL_STRUCT_METHOD.invokeExact(conn, 2, in, 80L, out, sz) != 0) return false;
            } catch (Throwable t) {
                return false;
            }
            return out.get(JAVA_BYTE, 40) == 0;
        }

        /** Key info {size, type} for `key`, or null if the key does not exist. */
        public int[] keyInfo(int key) {
            if (!call(key, 0, 0, 9, 0)) return null;
            return new int[] {out.get(JAVA_INT, 28), out.get(JAVA_INT, 32)};
        }

        /** The key at `index` (0 .. keyCount), for enumeration; null on failure. */
        public Integer keyAt(int index) {
            if (!call(0, 0, 0, 8, index)) return null;
            return out.get(JAVA_INT, 0);
        }

        /** Number of keys ('#KEY', big-endian ui32). */
        public long keyCount() {
            int k = fourcc("#KEY");
            int[] inf = keyInfo(k);
            if (inf == null) return 0;
            if (!call(k, inf[0], inf[1], 5, 0)) return 0;
            return Integer.toUnsignedLong(Integer.reverseBytes(out.get(JAVA_INT, 48)));
        }

        public static boolean numericType(int[] info) {
            int t = info[1];
            if (t == FLT) return info[0] == 4;
            if (t == SP78 || t == FPE2 || t == UI16) return info[0] == 2;
            if (t == UI8) return info[0] == 1;
            if (t == UI32) return info[0] == 4;
            return false;
        }

        private int be16() {
            return ((out.get(JAVA_BYTE, 48) & 0xff) << 8) | (out.get(JAVA_BYTE, 49) & 0xff);
        }

        /**
         * Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78'
         * (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'.
         * NaN when unreadable.
         */
        public double readValue(int key, int[] info) {
            if (!numericType(info)) return Double.NaN;
            if (info[1] == FLT) {
                float f = readFloat(key, info);
                return Float.isNaN(f) ? Double.NaN : (double) f;
            }
            if (!call(key, info[0], info[1], 5, 0)) return Double.NaN;
            int t = info[1];
            if (t == SP78) return (double) (short) be16() / 256;
            if (t == FPE2) return (double) be16() / 4;
            if (t == UI8) return out.get(JAVA_BYTE, 48) & 0xff;
            if (t == UI16) return be16();
            if (t == UI32) return Integer.toUnsignedLong(Integer.reverseBytes(out.get(JAVA_INT, 48)));
            return Double.NaN;
        }

        /** Read a 'flt ' key (little-endian f32); NaN when unreadable or not finite. */
        public float readFloat(int key, int[] info) {
            if (info[0] != 4 || info[1] != FLT) return Float.NaN;
            if (!call(key, info[0], info[1], 5, 0)) return Float.NaN;
            float v = Float.intBitsToFloat(out.get(JAVA_INT, 48));
            return Float.isFinite(v) ? v : Float.NaN;
        }
    }

    // ------------------------------------------------------------ private frameworks

    /** IOReport (libIOReport.dylib), resolved at runtime; null when absent. */
    public static final class IOReport {
        final MethodHandle copyChannelsInGroup, mergeChannels, createSubscription, createSamples,
                createSamplesDelta, channelGetGroup, channelGetSubGroup, channelGetChannelName,
                channelGetUnitLabel, simpleGetIntegerValue, stateGetCount, stateGetNameForIndex, stateGetResidency;

        private IOReport(SymbolLookup h) {
            copyChannelsInGroup = need(h, "IOReportCopyChannelsInGroup", fd(ADDRESS, ADDRESS, ADDRESS, JAVA_LONG, JAVA_LONG, JAVA_LONG));
            mergeChannels = need(h, "IOReportMergeChannels", fd(null, ADDRESS, ADDRESS, ADDRESS));
            createSubscription = need(h, "IOReportCreateSubscription", fd(ADDRESS, ADDRESS, ADDRESS, ADDRESS, JAVA_LONG, ADDRESS));
            createSamples = need(h, "IOReportCreateSamples", fd(ADDRESS, ADDRESS, ADDRESS, ADDRESS));
            createSamplesDelta = need(h, "IOReportCreateSamplesDelta", fd(ADDRESS, ADDRESS, ADDRESS, ADDRESS));
            channelGetGroup = need(h, "IOReportChannelGetGroup", fd(ADDRESS, ADDRESS));
            channelGetSubGroup = need(h, "IOReportChannelGetSubGroup", fd(ADDRESS, ADDRESS));
            channelGetChannelName = need(h, "IOReportChannelGetChannelName", fd(ADDRESS, ADDRESS));
            channelGetUnitLabel = need(h, "IOReportChannelGetUnitLabel", fd(ADDRESS, ADDRESS));
            simpleGetIntegerValue = need(h, "IOReportSimpleGetIntegerValue", fd(JAVA_LONG, ADDRESS, JAVA_INT));
            stateGetCount = need(h, "IOReportStateGetCount", fd(JAVA_INT, ADDRESS));
            stateGetNameForIndex = need(h, "IOReportStateGetNameForIndex", fd(ADDRESS, ADDRESS, JAVA_INT));
            stateGetResidency = need(h, "IOReportStateGetResidency", fd(JAVA_LONG, ADDRESS, JAVA_INT));
        }

        public static IOReport load() {
            if (!Native.MAC) return null;
            SymbolLookup h = Native.lib("/usr/lib/libIOReport.dylib", G);
            if (h == null) return null;
            try {
                return new IOReport(h);
            } catch (IllegalStateException e) {
                return null;
            }
        }

        public MemorySegment copyChannelsInGroup(MemorySegment group, MemorySegment sub) {
            try { return (MemorySegment) copyChannelsInGroup.invokeExact(group, sub, 0L, 0L, 0L); } catch (Throwable t) { throw rt(t); }
        }

        public void mergeChannels(MemorySegment a, MemorySegment b) {
            try { mergeChannels.invokeExact(a, b, NULL); } catch (Throwable t) { throw rt(t); }
        }

        /** createSubscription(NULL, chans, &subscribed, 0, NULL); `subbed` receives the subscribed dictionary. */
        public MemorySegment createSubscription(MemorySegment chans, MemorySegment subbed) {
            try { return (MemorySegment) createSubscription.invokeExact(NULL, chans, subbed, 0L, NULL); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment createSamples(MemorySegment sub, MemorySegment chans) {
            try { return (MemorySegment) createSamples.invokeExact(sub, chans, NULL); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment createSamplesDelta(MemorySegment a, MemorySegment b) {
            try { return (MemorySegment) createSamplesDelta.invokeExact(a, b, NULL); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment group(MemorySegment ch) {
            try { return (MemorySegment) channelGetGroup.invokeExact(ch); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment subGroup(MemorySegment ch) {
            try { return (MemorySegment) channelGetSubGroup.invokeExact(ch); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment channelName(MemorySegment ch) {
            try { return (MemorySegment) channelGetChannelName.invokeExact(ch); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment unitLabel(MemorySegment ch) {
            try { return (MemorySegment) channelGetUnitLabel.invokeExact(ch); } catch (Throwable t) { throw rt(t); }
        }

        public long simpleInt(MemorySegment ch) {
            try { return (long) simpleGetIntegerValue.invokeExact(ch, 0); } catch (Throwable t) { throw rt(t); }
        }

        public int stateCount(MemorySegment ch) {
            try { return (int) stateGetCount.invokeExact(ch); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment stateName(MemorySegment ch, int i) {
            try { return (MemorySegment) stateGetNameForIndex.invokeExact(ch, i); } catch (Throwable t) { throw rt(t); }
        }

        public long stateResidency(MemorySegment ch, int i) {
            try { return (long) stateGetResidency.invokeExact(ch, i); } catch (Throwable t) { throw rt(t); }
        }
    }

    private static MethodHandle need(SymbolLookup h, String name, FunctionDescriptor d) {
        MethodHandle m = Native.fnIn(h, name, d);
        if (m == null) throw new IllegalStateException(name);
        return m;
    }

    /** IOHIDEventSystemClient (private IOKit symbols); null when absent. */
    public static final class Hid {
        final MethodHandle clientCreate, setMatching, copyServices, serviceCopyProperty, serviceCopyEvent, eventGetFloatValue;

        private Hid(SymbolLookup h) {
            clientCreate = need(h, "IOHIDEventSystemClientCreate", fd(ADDRESS, ADDRESS));
            setMatching = need(h, "IOHIDEventSystemClientSetMatching", fd(JAVA_INT, ADDRESS, ADDRESS));
            copyServices = need(h, "IOHIDEventSystemClientCopyServices", fd(ADDRESS, ADDRESS));
            serviceCopyProperty = need(h, "IOHIDServiceClientCopyProperty", fd(ADDRESS, ADDRESS, ADDRESS));
            serviceCopyEvent = need(h, "IOHIDServiceClientCopyEvent", fd(ADDRESS, ADDRESS, JAVA_LONG, JAVA_INT, JAVA_LONG));
            eventGetFloatValue = need(h, "IOHIDEventGetFloatValue", fd(JAVA_DOUBLE, ADDRESS, JAVA_INT));
        }

        public static Hid load() {
            if (IOKIT_LIB == null) return null;
            try {
                return new Hid(IOKIT_LIB);
            } catch (IllegalStateException e) {
                return null;
            }
        }

        public MemorySegment clientCreate() {
            try { return (MemorySegment) clientCreate.invokeExact(NULL); } catch (Throwable t) { throw rt(t); }
        }

        public int setMatching(MemorySegment client, MemorySegment match) {
            try { return (int) setMatching.invokeExact(client, match); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment copyServices(MemorySegment client) {
            try { return (MemorySegment) copyServices.invokeExact(client); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment serviceCopyProperty(MemorySegment svc, MemorySegment key) {
            try { return (MemorySegment) serviceCopyProperty.invokeExact(svc, key); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment serviceCopyEvent(MemorySegment svc, long type, int opts, long ts) {
            try { return (MemorySegment) serviceCopyEvent.invokeExact(svc, type, opts, ts); } catch (Throwable t) { throw rt(t); }
        }

        public double eventGetFloatValue(MemorySegment ev, int field) {
            try { return (double) eventGetFloatValue.invokeExact(ev, field); } catch (Throwable t) { throw rt(t); }
        }
    }

    /** SystemConfiguration interface listing; null when absent. */
    public static final class SC {
        final MethodHandle copyAll, getBSDName, getType;

        private SC(SymbolLookup h) {
            copyAll = need(h, "SCNetworkInterfaceCopyAll", fd(ADDRESS));
            getBSDName = need(h, "SCNetworkInterfaceGetBSDName", fd(ADDRESS, ADDRESS));
            getType = need(h, "SCNetworkInterfaceGetInterfaceType", fd(ADDRESS, ADDRESS));
        }

        public static SC load() {
            if (!Native.MAC) return null;
            SymbolLookup h = Native.lib("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", G);
            if (h == null) return null;
            try {
                return new SC(h);
            } catch (IllegalStateException e) {
                return null;
            }
        }

        public MemorySegment copyAll() {
            try { return (MemorySegment) copyAll.invokeExact(); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment bsdName(MemorySegment ifc) {
            try { return (MemorySegment) getBSDName.invokeExact(ifc); } catch (Throwable t) { throw rt(t); }
        }

        public MemorySegment type(MemorySegment ifc) {
            try { return (MemorySegment) getType.invokeExact(ifc); } catch (Throwable t) { throw rt(t); }
        }
    }
}
