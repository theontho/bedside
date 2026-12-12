package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.VarHandle;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Optional;

import static java.lang.foreign.ValueLayout.*;

/**
 * Native Windows (Win32 / NT) FFM bindings (no JNI, no C code, no third-party
 * libraries). Loaded lazily/guarded by {@link Native#WIN} so Linux and macOS
 * never touch Windows DLLs.
 */
public final class Win32 {
    private Win32() {}

    static final Linker L = Native.LINKER;
    static final Arena G = Arena.global();

    static final SymbolLookup KERNEL32 = Native.WIN ? Native.lib("kernel32.dll", G) : null;
    static final SymbolLookup NTDLL = Native.WIN ? Native.lib("ntdll.dll", G) : null;
    static final SymbolLookup ADVAPI32 = Native.WIN ? Native.lib("advapi32.dll", G) : null;
    static final SymbolLookup POWRPROF = Native.WIN ? Native.lib("powrprof.dll", G) : null;
    static final SymbolLookup IPHLPAPI = Native.WIN ? Native.lib("iphlpapi.dll", G) : null;

    static final Linker.Option CAPTURE_GLE = Linker.Option.captureCallState("GetLastError");
    static final VarHandle GLE_VH = Native.WIN
            ? Native.CAPTURE.varHandle(MemoryLayout.PathElement.groupElement("GetLastError"))
            : null;

    public static int lastError(MemorySegment state) {
        return GLE_VH == null ? 0 : (int) GLE_VH.get(state, 0L);
    }

    static MethodHandle fn(SymbolLookup lib, String name, FunctionDescriptor fd) {
        return Native.fnIn(lib, name, fd);
    }

    static MethodHandle fnGle(SymbolLookup lib, String name, FunctionDescriptor fd) {
        if (lib == null) return null;
        Optional<MemorySegment> s = lib.find(name);
        if (s.isEmpty()) return null;
        return L.downcallHandle(s.get(), fd, CAPTURE_GLE);
    }

    // ------------------------------------------------------------ constants

    public static final long INVALID_HANDLE_VALUE = -1L;

    public static final int STD_INPUT_HANDLE = -10;
    public static final int STD_OUTPUT_HANDLE = -11;
    public static final int STD_ERROR_HANDLE = -12;

    public static final int ENABLE_PROCESSED_INPUT = 0x1;
    public static final int ENABLE_LINE_INPUT = 0x2;
    public static final int ENABLE_ECHO_INPUT = 0x4;
    public static final int ENABLE_WINDOW_INPUT = 0x8;
    public static final int ENABLE_EXTENDED_FLAGS = 0x80;
    public static final int ENABLE_VIRTUAL_TERMINAL_INPUT = 0x200;
    public static final int ENABLE_PROCESSED_OUTPUT = 0x1;
    public static final int ENABLE_VIRTUAL_TERMINAL_PROCESSING = 0x4;
    public static final int DISABLE_NEWLINE_AUTO_RETURN = 0x8;
    public static final int CP_UTF8 = 65001;

    public static final int KEY_EVENT = 1;
    public static final int WINDOW_BUFFER_SIZE_EVENT = 4;

    public static final int GENERIC_READ = 0x8000_0000;
    public static final int GENERIC_WRITE = 0x4000_0000;
    public static final int FILE_SHARE_READ = 1;
    public static final int FILE_SHARE_WRITE = 2;
    public static final int OPEN_EXISTING = 3;

    public static final int PIPE_ACCESS_DUPLEX = 3;
    public static final int FILE_FLAG_OVERLAPPED = 0x4000_0000;
    public static final int FILE_FLAG_FIRST_PIPE_INSTANCE = 0x0008_0000;
    public static final int PIPE_TYPE_BYTE = 0;
    public static final int PIPE_REJECT_REMOTE_CLIENTS = 8;
    public static final int PIPE_UNLIMITED_INSTANCES = 255;
    public static final int SECURITY_SQOS_PRESENT = 0x0010_0000;
    public static final int SECURITY_IDENTIFICATION = 0x0001_0000;

    public static final int ERROR_ACCESS_DENIED = 5;
    public static final int ERROR_BROKEN_PIPE = 109;
    public static final int ERROR_PIPE_BUSY = 231;
    public static final int ERROR_NO_DATA = 232;
    public static final int ERROR_PIPE_CONNECTED = 535;
    public static final int ERROR_OPERATION_ABORTED = 995;
    public static final int ERROR_IO_PENDING = 997;

    public static final int WAIT_OBJECT_0 = 0;
    public static final int INFINITE = 0xFFFF_FFFF;

    public static final int SE_KERNEL_OBJECT = 6;
    public static final int OWNER_SECURITY_INFORMATION = 1;
    public static final int SDDL_REVISION_1 = 1;
    public static final int TOKEN_QUERY = 0x0008;
    public static final int TokenUser = 1;

    public static final int DRIVE_FIXED = 3;

    public static final int SystemProcessInformation = 5;
    public static final int SystemProcessorPerformanceInformation = 8;
    public static final int SystemPageFileInformation = 18;
    public static final int STATUS_INFO_LENGTH_MISMATCH = 0xC000_0004;
    public static final int ProcessorInformation = 11;
    public static final int IOCTL_DISK_PERFORMANCE = 0x0007_0020;

    public static final long HKEY_LOCAL_MACHINE = 0x8000_0002L;
    public static final int RRF_RT_REG_SZ = 0x2;
    public static final int ComputerNameDnsHostname = 1;

    // Struct sizes (x86_64/aarch64 Windows)
    public static final int MEMORYSTATUSEX_SIZE = 64;
    public static final int PERFORMANCE_INFO_SIZE = 104;
    public static final int PROCESS_MEMORY_COUNTERS_EX_SIZE = 80;
    public static final int SYS_PROC_PERF_INFO_SIZE = 48;
    public static final int SYS_PROCESS_INFO_SIZE = 256;
    public static final int SYS_THREAD_INFO_SIZE = 80;
    public static final int PROC_POWER_INFO_SIZE = 24;
    public static final int SYS_POWER_STATUS_SIZE = 12;
    public static final int DISK_PERFORMANCE_SIZE = 88;
    public static final int MIB_IF_ROW2_SIZE = 1352;
    public static final int CONSOLE_SCREEN_BUFFER_INFO_SIZE = 22;
    public static final int INPUT_RECORD_SIZE = 20;
    public static final int OVERLAPPED_SIZE = 32;
    public static final int SECURITY_ATTRIBUTES_SIZE = 24;

    // ------------------------------------------------------------ UTF-16 helpers

    /** Allocate a NUL-terminated UTF-16LE wide string from a Java String or UTF-8 byte string. */
    public static MemorySegment wideJava(Arena a, String s) {
        int n = s.length();
        MemorySegment m = a.allocate((long) (n + 1) * 2, 2);
        for (int i = 0; i < n; i++) m.set(JAVA_CHAR, (long) i * 2, s.charAt(i));
        m.set(JAVA_CHAR, (long) n * 2, '\0');
        return m;
    }

    /** Allocate a NUL-terminated UTF-16LE wide string from a vitals byte string (UTF-8 bytes). */
    public static MemorySegment wide(Arena a, String bstr) {
        return wideJava(a, Sys.utf8(bstr));
    }

    /** Read a NUL-terminated UTF-16LE string from seg[off..off+maxChars*2] into a Java String. */
    public static String fromWideJava(MemorySegment seg, long off, int maxChars) {
        int n = 0;
        while (n < maxChars && seg.get(JAVA_CHAR_UNALIGNED, off + (long) n * 2) != 0) n++;
        char[] c = new char[n];
        for (int i = 0; i < n; i++) c[i] = seg.get(JAVA_CHAR_UNALIGNED, off + (long) i * 2);
        return new String(c);
    }

    /** Read a NUL-terminated UTF-16LE string into a vitals UTF-8 byte string. */
    public static String fromWide(MemorySegment seg, long off, int maxChars) {
        return Sys.u(fromWideJava(seg, off, maxChars));
    }

    /** Read exact `nChars` UTF-16LE code units into a vitals UTF-8 byte string. */
    public static String fromWideLen(MemorySegment seg, long off, int nChars) {
        if (nChars <= 0) return "";
        char[] c = new char[nChars];
        for (int i = 0; i < nChars; i++) c[i] = seg.get(JAVA_CHAR_UNALIGNED, off + (long) i * 2);
        return Sys.u(new String(c));
    }

    // ------------------------------------------------------------ handles

    static final MethodHandle CLOSE_HANDLE = fn(KERNEL32, "CloseHandle", FunctionDescriptor.of(JAVA_INT, ADDRESS));
    static final MethodHandle GET_CURRENT_PID = fn(KERNEL32, "GetCurrentProcessId", FunctionDescriptor.of(JAVA_INT));
    static final MethodHandle GET_CURRENT_PROCESS = fn(KERNEL32, "GetCurrentProcess", FunctionDescriptor.of(ADDRESS));
    static final MethodHandle GET_CURRENT_THREAD = fn(KERNEL32, "GetCurrentThread", FunctionDescriptor.of(ADDRESS));
    static final MethodHandle GET_TICK_COUNT64 = fn(KERNEL32, "GetTickCount64", FunctionDescriptor.of(JAVA_LONG));
    static final MethodHandle QPC = fn(KERNEL32, "QueryPerformanceCounter", FunctionDescriptor.of(JAVA_INT, ADDRESS));
    static final MethodHandle QPF = fn(KERNEL32, "QueryPerformanceFrequency", FunctionDescriptor.of(JAVA_INT, ADDRESS));
    static final MethodHandle GET_THREAD_TIMES = fn(KERNEL32, "GetThreadTimes",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle GET_PROCESS_TIMES = fn(KERNEL32, "GetProcessTimes",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle K32_GET_PROC_MEM = fn(KERNEL32, "K32GetProcessMemoryInfo",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, JAVA_INT));
    static final MethodHandle GET_COMPUTER_NAME_EX = fn(KERNEL32, "GetComputerNameExW",
            FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle GLOBAL_MEMORY_STATUS_EX = fn(KERNEL32, "GlobalMemoryStatusEx",
            FunctionDescriptor.of(JAVA_INT, ADDRESS));
    static final MethodHandle K32_GET_PERF_INFO = fn(KERNEL32, "K32GetPerformanceInfo",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT));
    static final MethodHandle GET_ACTIVE_PROC_COUNT = fn(KERNEL32, "GetActiveProcessorCount",
            FunctionDescriptor.of(JAVA_INT, JAVA_SHORT));
    static final MethodHandle GET_SYS_POWER_STATUS = fn(KERNEL32, "GetSystemPowerStatus",
            FunctionDescriptor.of(JAVA_INT, ADDRESS));
    static final MethodHandle CREATE_FILE_W = fnGle(KERNEL32, "CreateFileW",
            FunctionDescriptor.of(ADDRESS, ADDRESS, JAVA_INT, JAVA_INT, ADDRESS, JAVA_INT, JAVA_INT, ADDRESS));
    static final MethodHandle DEVICE_IO_CONTROL = fn(KERNEL32, "DeviceIoControl",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT, ADDRESS, JAVA_INT, ADDRESS, JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle GET_LOGICAL_DRIVE_STRINGS = fn(KERNEL32, "GetLogicalDriveStringsW",
            FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS));
    static final MethodHandle GET_DRIVE_TYPE = fn(KERNEL32, "GetDriveTypeW",
            FunctionDescriptor.of(JAVA_INT, ADDRESS));
    static final MethodHandle GET_DISK_FREE_SPACE_EX = fn(KERNEL32, "GetDiskFreeSpaceExW",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle GET_STD_HANDLE = fn(KERNEL32, "GetStdHandle", FunctionDescriptor.of(ADDRESS, JAVA_INT));
    static final MethodHandle GET_CONSOLE_MODE = fn(KERNEL32, "GetConsoleMode", FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle SET_CONSOLE_MODE = fn(KERNEL32, "SetConsoleMode", FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT));
    static final MethodHandle GET_CSBI = fn(KERNEL32, "GetConsoleScreenBufferInfo", FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle READ_CONSOLE_INPUT_W = fn(KERNEL32, "ReadConsoleInputW",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, JAVA_INT, ADDRESS));
    static final MethodHandle GET_CONSOLE_OUTPUT_CP = fn(KERNEL32, "GetConsoleOutputCP", FunctionDescriptor.of(JAVA_INT));
    static final MethodHandle SET_CONSOLE_OUTPUT_CP = fn(KERNEL32, "SetConsoleOutputCP", FunctionDescriptor.of(JAVA_INT, JAVA_INT));
    static final MethodHandle WRITE_FILE = fnGle(KERNEL32, "WriteFile",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle READ_FILE = fnGle(KERNEL32, "ReadFile",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle LOCAL_FREE = fn(KERNEL32, "LocalFree", FunctionDescriptor.of(ADDRESS, ADDRESS));

    static final MethodHandle CREATE_NAMED_PIPE_W = fnGle(KERNEL32, "CreateNamedPipeW",
            FunctionDescriptor.of(ADDRESS, ADDRESS, JAVA_INT, JAVA_INT, JAVA_INT, JAVA_INT, JAVA_INT, JAVA_INT, ADDRESS));
    static final MethodHandle CONNECT_NAMED_PIPE = fnGle(KERNEL32, "ConnectNamedPipe",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle WAIT_NAMED_PIPE_W = fnGle(KERNEL32, "WaitNamedPipeW",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT));
    static final MethodHandle GET_OVERLAPPED_RESULT = fnGle(KERNEL32, "GetOverlappedResult",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS, JAVA_INT));
    static final MethodHandle CREATE_EVENT_W = fnGle(KERNEL32, "CreateEventW",
            FunctionDescriptor.of(ADDRESS, ADDRESS, JAVA_INT, JAVA_INT, ADDRESS));
    static final MethodHandle SET_EVENT = fn(KERNEL32, "SetEvent", FunctionDescriptor.of(JAVA_INT, ADDRESS));
    static final MethodHandle WAIT_FOR_SINGLE = fn(KERNEL32, "WaitForSingleObject", FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT));
    static final MethodHandle WAIT_FOR_MULTIPLE = fn(KERNEL32, "WaitForMultipleObjects",
            FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS, JAVA_INT, JAVA_INT));
    static final MethodHandle CANCEL_IO_EX = fn(KERNEL32, "CancelIoEx", FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS));

    static final MethodHandle NT_QUERY_SYS_INFO = fn(NTDLL, "NtQuerySystemInformation",
            FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS, JAVA_INT, ADDRESS));

    static final MethodHandle CALL_NT_POWER_INFO = fn(POWRPROF, "CallNtPowerInformation",
            FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS, JAVA_INT, ADDRESS, JAVA_INT));

    static final MethodHandle REG_GET_VALUE_W = fn(ADVAPI32, "RegGetValueW",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS, JAVA_INT, ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle OPEN_PROCESS_TOKEN = fn(ADVAPI32, "OpenProcessToken",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT, ADDRESS));
    static final MethodHandle GET_TOKEN_INFO = fn(ADVAPI32, "GetTokenInformation",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT, ADDRESS, JAVA_INT, ADDRESS));
    static final MethodHandle CONVERT_SID_TO_STRING_W = fn(ADVAPI32, "ConvertSidToStringSidW",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle CONVERT_SDDL_TO_SD_W = fn(ADVAPI32, "ConvertStringSecurityDescriptorToSecurityDescriptorW",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT, ADDRESS, ADDRESS));
    static final MethodHandle GET_SECURITY_INFO = fn(ADVAPI32, "GetSecurityInfo",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT, JAVA_INT, ADDRESS, ADDRESS, ADDRESS, ADDRESS, ADDRESS));
    static final MethodHandle GET_USER_NAME_W = fn(ADVAPI32, "GetUserNameW",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS));

    static final MethodHandle GET_IF_TABLE2 = fn(IPHLPAPI, "GetIfTable2", FunctionDescriptor.of(JAVA_INT, ADDRESS));
    static final MethodHandle GET_IF_ENTRY2 = fn(IPHLPAPI, "GetIfEntry2", FunctionDescriptor.of(JAVA_INT, ADDRESS));
    static final MethodHandle FREE_MIB_TABLE = fn(IPHLPAPI, "FreeMibTable", FunctionDescriptor.ofVoid(ADDRESS));
    static final MethodHandle GET_IP_ADDR_TABLE = fn(IPHLPAPI, "GetIpAddrTable",
            FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, JAVA_INT));

    // ------------------------------------------------------------ convenience wrappers

    public static void closeHandle(MemorySegment h) {
        if (h == null || h.address() == 0 || h.address() == INVALID_HANDLE_VALUE) return;
        try { int r = (int) CLOSE_HANDLE.invokeExact(h); } catch (Throwable t) { /* ignore */ }
    }

    public static int getpid() {
        try { return (int) GET_CURRENT_PID.invokeExact(); } catch (Throwable t) { return 0; }
    }

    public static long tickCount64() {
        try { return (long) GET_TICK_COUNT64.invokeExact(); } catch (Throwable t) { return 0; }
    }

    private static final long QPC_FREQ = initQpcFreq();

    private static long initQpcFreq() {
        if (!Native.WIN || QPF == null) return 1_000_000_000L;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment f = a.allocate(8, 8);
            if ((int) QPF.invokeExact(f) != 0) {
                long v = f.get(JAVA_LONG, 0);
                if (v > 0) return v;
            }
        } catch (Throwable t) { /* ignore */ }
        return 1_000_000_000L;
    }

    private static final ThreadLocal<MemorySegment> TL64 = ThreadLocal.withInitial(() -> G.allocate(64, 8));

    public static long monotonicNs() {
        try {
            MemorySegment c = TL64.get();
            if ((int) QPC.invokeExact(c) == 0) return System.nanoTime();
            long v = c.get(JAVA_LONG, 0);
            long q = v / QPC_FREQ;
            long r = v % QPC_FREQ;
            return q * 1_000_000_000L + (r * 1_000_000_000L) / QPC_FREQ;
        } catch (Throwable t) {
            return System.nanoTime();
        }
    }

    public static long threadCpuNs() {
        try {
            MemorySegment h = (MemorySegment) GET_CURRENT_THREAD.invokeExact();
            MemorySegment b = TL64.get();
            if ((int) GET_THREAD_TIMES.invokeExact(h, b.asSlice(0, 8), b.asSlice(8, 8),
                    b.asSlice(16, 8), b.asSlice(24, 8)) == 0) return 0;
            return (b.get(JAVA_LONG, 16) + b.get(JAVA_LONG, 24)) * 100L;
        } catch (Throwable t) {
            return 0;
        }
    }

    public static long processCpuNs() {
        try {
            MemorySegment h = (MemorySegment) GET_CURRENT_PROCESS.invokeExact();
            MemorySegment b = TL64.get();
            if ((int) GET_PROCESS_TIMES.invokeExact(h, b.asSlice(0, 8), b.asSlice(8, 8),
                    b.asSlice(16, 8), b.asSlice(24, 8)) == 0) return 0;
            return (b.get(JAVA_LONG, 16) + b.get(JAVA_LONG, 24)) * 100L;
        } catch (Throwable t) {
            return 0;
        }
    }

    /** Peak working set of this process in KiB (for Tui.rusage). */
    public static long processPeakRssKib() {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment h = (MemorySegment) GET_CURRENT_PROCESS.invokeExact();
            MemorySegment pmc = a.allocate(PROCESS_MEMORY_COUNTERS_EX_SIZE, 8);
            pmc.set(JAVA_INT, 0, PROCESS_MEMORY_COUNTERS_EX_SIZE);
            if ((int) K32_GET_PROC_MEM.invokeExact(h, pmc, PROCESS_MEMORY_COUNTERS_EX_SIZE) == 0) return 0;
            return pmc.get(JAVA_LONG, 8) >>> 10;
        } catch (Throwable t) {
            return 0;
        }
    }

    public static String computerName() {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment buf = a.allocate(512, 2);
            MemorySegment n = a.allocate(4, 4);
            n.set(JAVA_INT, 0, 256);
            if ((int) GET_COMPUTER_NAME_EX.invokeExact(ComputerNameDnsHostname, buf, n) == 0) return null;
            return fromWideLen(buf, 0, n.get(JAVA_INT, 0));
        } catch (Throwable t) {
            return null;
        }
    }

    public static String regString(String subKey, String valueName) {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment sub = wideJava(a, subKey);
            MemorySegment val = wideJava(a, valueName);
            MemorySegment sz = a.allocate(4, 4);
            MemorySegment hklm = MemorySegment.ofAddress(HKEY_LOCAL_MACHINE);
            if ((int) REG_GET_VALUE_W.invokeExact(hklm, sub, val, RRF_RT_REG_SZ,
                    MemorySegment.NULL, MemorySegment.NULL, sz) != 0) return "";
            int bytes = sz.get(JAVA_INT, 0);
            if (bytes <= 0 || bytes > 4096) return "";
            MemorySegment data = a.allocate(bytes, 2);
            if ((int) REG_GET_VALUE_W.invokeExact(hklm, sub, val, RRF_RT_REG_SZ,
                    MemorySegment.NULL, data, sz) != 0) return "";
            return fromWide(data, 0, bytes / 2);
        } catch (Throwable t) {
            return "";
        }
    }

    /** (interface index string, dotted IPv4) pairs from GetIpAddrTable. */
    public static List<String[]> ipv4Addrs() {
        List<String[]> out = new ArrayList<>();
        if (GET_IP_ADDR_TABLE == null) return out;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment sz = a.allocate(4, 4);
            sz.set(JAVA_INT, 0, 0);
            int r = (int) GET_IP_ADDR_TABLE.invokeExact(MemorySegment.NULL, sz, 0);
            int bytes = sz.get(JAVA_INT, 0);
            if (bytes < 4 || bytes > (1 << 20)) return out;
            MemorySegment buf = a.allocate(bytes, 8);
            if ((int) GET_IP_ADDR_TABLE.invokeExact(buf, sz, 0) != 0) return out;
            int n = buf.get(JAVA_INT, 0);
            // MIB_IPADDRTABLE: dwNumEntries (4), then MIB_IPADDRROW[n] (each 24 bytes)
            for (int i = 0; i < n; i++) {
                long off = 4L + (long) i * 24;
                if (off + 24 > bytes) break;
                int addr = buf.get(JAVA_INT_UNALIGNED, off);
                int idx = buf.get(JAVA_INT_UNALIGNED, off + 4);
                if (addr == 0) continue;
                int b0 = addr & 0xff, b1 = (addr >>> 8) & 0xff, b2 = (addr >>> 16) & 0xff, b3 = (addr >>> 24) & 0xff;
                if (b0 == 127) continue;
                out.add(new String[] {Integer.toUnsignedString(idx), b0 + "." + b1 + "." + b2 + "." + b3});
            }
        } catch (Throwable t) { /* ignore */ }
        return out;
    }

    // ------------------------------------------------------------ user / SID

    private static volatile String cachedSid = null;
    private static volatile boolean sidLoaded = false;

    public static String mySid() {
        if (sidLoaded) return cachedSid;
        synchronized (Win32.class) {
            if (sidLoaded) return cachedSid;
            try (Arena a = Arena.ofConfined()) {
                MemorySegment proc = (MemorySegment) GET_CURRENT_PROCESS.invokeExact();
                MemorySegment tokPtr = a.allocate(ADDRESS);
                if ((int) OPEN_PROCESS_TOKEN.invokeExact(proc, TOKEN_QUERY, tokPtr) != 0) {
                    MemorySegment tok = tokPtr.get(ADDRESS, 0);
                    try {
                        MemorySegment buf = a.allocate(512, 8);
                        MemorySegment ret = a.allocate(4, 4);
                        if ((int) GET_TOKEN_INFO.invokeExact(tok, TokenUser, buf, 512, ret) != 0) {
                            MemorySegment sid = buf.get(ADDRESS, 0);
                            cachedSid = sidToString(sid);
                        }
                    } finally {
                        closeHandle(tok);
                    }
                }
            } catch (Throwable t) { /* ignore */ }
            sidLoaded = true;
            return cachedSid;
        }
    }

    public static String sidToString(MemorySegment sid) {
        if (sid == null || sid.equals(MemorySegment.NULL)) return null;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment outPtr = a.allocate(ADDRESS);
            if ((int) CONVERT_SID_TO_STRING_W.invokeExact(sid, outPtr) == 0) return null;
            MemorySegment p = outPtr.get(ADDRESS, 0);
            if (p.equals(MemorySegment.NULL)) return null;
            try {
                return fromWide(p.reinterpret(512), 0, 256);
            } finally {
                MemorySegment ignored = (MemorySegment) LOCAL_FREE.invokeExact(p);
            }
        } catch (Throwable t) {
            return null;
        }
    }

    public static String myUser() {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment buf = a.allocate(514, 2);
            MemorySegment n = a.allocate(4, 4);
            n.set(JAVA_INT, 0, 257);
            if ((int) GET_USER_NAME_W.invokeExact(buf, n) != 0) {
                return fromWide(buf, 0, 256);
            }
        } catch (Throwable t) { /* ignore */ }
        String u = Sys.getenv("USERNAME");
        return u != null ? u : "user";
    }

    // ------------------------------------------------------------ console / VT

    public static MemorySegment stdHandle(int fd) {
        int which = fd == 0 ? STD_INPUT_HANDLE : (fd == 2 ? STD_ERROR_HANDLE : STD_OUTPUT_HANDLE);
        try {
            return (MemorySegment) GET_STD_HANDLE.invokeExact(which);
        } catch (Throwable t) {
            return MemorySegment.ofAddress(INVALID_HANDLE_VALUE);
        }
    }

    public static int consoleMode(MemorySegment h) {
        if (h == null || h.address() == 0 || h.address() == INVALID_HANDLE_VALUE) return -1;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment m = a.allocate(4, 4);
            if ((int) GET_CONSOLE_MODE.invokeExact(h, m) == 0) return -1;
            return m.get(JAVA_INT, 0);
        } catch (Throwable t) {
            return -1;
        }
    }

    public static boolean isatty(int fd) {
        return consoleMode(stdHandle(fd)) >= 0;
    }

    private static int savedInMode = -1;
    private static int savedOutMode = -1;
    private static int savedCp = 0;

    public static synchronized void consoleEnter() {
        MemorySegment hi = stdHandle(0);
        MemorySegment ho = stdHandle(1);
        int mi = consoleMode(hi);
        if (mi >= 0) {
            if (savedInMode < 0) savedInMode = mi;
            int raw = ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_PROCESSED_INPUT | ENABLE_EXTENDED_FLAGS;
            try { int r = (int) SET_CONSOLE_MODE.invokeExact(hi, raw); } catch (Throwable t) { /* ignore */ }
        }
        int mo = consoleMode(ho);
        if (mo >= 0) {
            if (savedOutMode < 0) savedOutMode = mo;
            try {
                int r = (int) SET_CONSOLE_MODE.invokeExact(ho,
                        mo | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN);
                int cp = (int) GET_CONSOLE_OUTPUT_CP.invokeExact();
                if (cp != CP_UTF8) {
                    savedCp = cp;
                    int r2 = (int) SET_CONSOLE_OUTPUT_CP.invokeExact(CP_UTF8);
                }
            } catch (Throwable t) { /* ignore */ }
        }
    }

    public static synchronized void consoleLeave() {
        if (savedInMode >= 0) {
            try { int r = (int) SET_CONSOLE_MODE.invokeExact(stdHandle(0), savedInMode); } catch (Throwable t) { /* ignore */ }
            savedInMode = -1;
        }
        if (savedOutMode >= 0) {
            try { int r = (int) SET_CONSOLE_MODE.invokeExact(stdHandle(1), savedOutMode); } catch (Throwable t) { /* ignore */ }
            savedOutMode = -1;
        }
        if (savedCp != 0) {
            try { int r = (int) SET_CONSOLE_OUTPUT_CP.invokeExact(savedCp); } catch (Throwable t) { /* ignore */ }
            savedCp = 0;
        }
    }

    public static int[] consoleSize(int fdOut) {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment info = a.allocate(CONSOLE_SCREEN_BUFFER_INFO_SIZE, 2);
            if ((int) GET_CSBI.invokeExact(stdHandle(fdOut), info) != 0) {
                int left = info.get(JAVA_SHORT, 10);
                int top = info.get(JAVA_SHORT, 12);
                int right = info.get(JAVA_SHORT, 14);
                int bottom = info.get(JAVA_SHORT, 16);
                int w = right - left + 1;
                int h = bottom - top + 1;
                if (w > 0 && h > 0) return new int[] {w, h};
            }
        } catch (Throwable t) { /* ignore */ }
        return new int[] {80, 24};
    }

    private static final Object WRITE_LOCK = new Object();
    private static MemorySegment writeSeg = MemorySegment.NULL;

    public static void writeStd(int fd, byte[] buf, int n) {
        if (n <= 0) return;
        MemorySegment h = stdHandle(fd);
        if (h == null || h.address() == 0 || h.address() == INVALID_HANDLE_VALUE) return;
        synchronized (WRITE_LOCK) {
            if (writeSeg.byteSize() < n) writeSeg = G.allocate(Math.max(n, 65536));
            MemorySegment.copy(buf, 0, writeSeg, JAVA_BYTE, 0, n);
            try (Arena a = Arena.ofConfined()) {
                MemorySegment gle = a.allocate(Native.CAPTURE);
                MemorySegment written = a.allocate(4, 4);
                int off = 0;
                while (off < n) {
                    int ok = (int) WRITE_FILE.invokeExact(gle, h, writeSeg.asSlice(off), n - off, written, MemorySegment.NULL);
                    int w = written.get(JAVA_INT, 0);
                    if (ok == 0 || w <= 0) return;
                    off += w;
                }
            } catch (Throwable t) { /* ignore */ }
        }
    }

    /**
     * Read console input loop for the TUI on Windows: reads VT/UTF-16 key
     * events and writes UTF-8 bytes into `sink`, calling `onResize` on
     * WINDOW_BUFFER_SIZE_EVENT.
     */
    public static void readConsoleLoop(java.nio.channels.Pipe.SinkChannel sink, Runnable onResize) {
        MemorySegment hi = stdHandle(0);
        try (Arena a = Arena.ofConfined()) {
            MemorySegment recs = a.allocate((long) 64 * INPUT_RECORD_SIZE, 4);
            MemorySegment nRead = a.allocate(4, 4);
            StringBuilder sb = new StringBuilder(64);
            char high = 0;
            while (true) {
                int ok = (int) READ_CONSOLE_INPUT_W.invokeExact(hi, recs, 64, nRead);
                if (ok == 0) return;
                int cnt = nRead.get(JAVA_INT, 0);
                sb.setLength(0);
                boolean resized = false;
                for (int i = 0; i < cnt; i++) {
                    long off = (long) i * INPUT_RECORD_SIZE;
                    int evType = recs.get(JAVA_SHORT, off) & 0xffff;
                    if (evType == KEY_EVENT) {
                        int keyDown = recs.get(JAVA_INT, off + 4);
                        int repeat = Math.max(recs.get(JAVA_SHORT, off + 8) & 0xffff, 1);
                        char ch = recs.get(JAVA_CHAR, off + 14);
                        if (keyDown != 0 && ch != 0) {
                            if (Character.isHighSurrogate(ch)) {
                                high = ch;
                            } else if (Character.isLowSurrogate(ch) && high != 0) {
                                for (int r = 0; r < repeat; r++) {
                                    sb.append(high).append(ch);
                                }
                                high = 0;
                            } else {
                                high = 0;
                                for (int r = 0; r < repeat; r++) sb.append(ch);
                            }
                        }
                    } else if (evType == WINDOW_BUFFER_SIZE_EVENT) {
                        resized = true;
                    }
                }
                if (sb.length() > 0) {
                    byte[] bytes = sb.toString().getBytes(StandardCharsets.UTF_8);
                    java.nio.ByteBuffer bb = java.nio.ByteBuffer.wrap(bytes);
                    while (bb.hasRemaining()) sink.write(bb);
                }
                if (resized && onResize != null) onResize.run();
            }
        } catch (Throwable t) {
            // exit loop on close/error
        }
    }
}
