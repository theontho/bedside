package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;

import static java.lang.foreign.ValueLayout.*;

/**
 * Port of nvml.zig: the NVIDIA Management Library through dlopen
 * ("libnvidia-ml.so.1", via SymbolLookup.libraryLookup in its own Arena).
 * Every symbol is optional except init/count/handle. Without a usable
 * device NVML is shut down and the library unloaded again (closing the
 * arena dlcloses it).
 */
public final class Nvml {
    public static final int MAX_DEVS = 8;

    /** NVML read results: -1 / NaN when absent (Zig null). */
    public static final class Stats {
        public long util = -1, memUtil = -1;
        public long memUsed = Long.MIN_VALUE, memTotal = Long.MIN_VALUE; // u64 bytes
        public double powerW = Double.NaN, limitW = Double.NaN;
        public long temp = -1, smMhz = -1, memMhz = -1;
        public long reasons = Long.MIN_VALUE; // u64
        public long fan = -1;
        public long pstate = Long.MIN_VALUE; // i32
    }

    /** nvmlProcessInfo_t (v2/v3): pid u32 @0, used_gpu_memory u64 @8; 24 bytes. */
    public static final long PROC_INFO_SIZE = 24;
    /** nvmlProcessUtilizationSample_t: pid u32 @0, timestamp u64 @8, sm u32 @16, mem, enc, dec; 32 bytes. */
    public static final long PROC_UTIL_SIZE = 32;

    private final Arena arena;
    private final MethodHandle shutdown, name, util, mem, power, limit, temp, clock, reasons, fan, pstate, energy, compute, graphics, putil;
    private final MemorySegment[] devs = new MemorySegment[MAX_DEVS];
    private final String[] names = new String[MAX_DEVS];
    public int n = 0;
    private final long[] lastPutilTs = new long[MAX_DEVS];
    /** scratch for out-parameters (daemon thread only) */
    private final MemorySegment tmp;

    private static final FunctionDescriptor DEV_PTR = FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS);
    private static final FunctionDescriptor DEV_INT_PTR = FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT, ADDRESS);

    private static MethodHandle sym(SymbolLookup lib, String n, FunctionDescriptor fd) {
        return Native.fnIn(lib, n, fd);
    }

    private Nvml(Arena arena, SymbolLookup lib) {
        this.arena = arena;
        shutdown = sym(lib, "nvmlShutdown", FunctionDescriptor.of(JAVA_INT));
        name = sym(lib, "nvmlDeviceGetName", FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, JAVA_INT));
        util = sym(lib, "nvmlDeviceGetUtilizationRates", DEV_PTR);
        mem = sym(lib, "nvmlDeviceGetMemoryInfo", DEV_PTR);
        power = sym(lib, "nvmlDeviceGetPowerUsage", DEV_PTR);
        limit = sym(lib, "nvmlDeviceGetEnforcedPowerLimit", DEV_PTR);
        temp = sym(lib, "nvmlDeviceGetTemperature", DEV_INT_PTR);
        clock = sym(lib, "nvmlDeviceGetClockInfo", DEV_INT_PTR);
        MethodHandle r = sym(lib, "nvmlDeviceGetCurrentClocksEventReasons", DEV_PTR);
        reasons = r != null ? r : sym(lib, "nvmlDeviceGetCurrentClocksThrottleReasons", DEV_PTR);
        fan = sym(lib, "nvmlDeviceGetFanSpeed", DEV_PTR);
        pstate = sym(lib, "nvmlDeviceGetPerformanceState", DEV_PTR);
        energy = sym(lib, "nvmlDeviceGetTotalEnergyConsumption", DEV_PTR);
        FunctionDescriptor pfd = FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS);
        MethodHandle c = sym(lib, "nvmlDeviceGetComputeRunningProcesses_v3", pfd);
        compute = c != null ? c : sym(lib, "nvmlDeviceGetComputeRunningProcesses_v2", pfd);
        MethodHandle g = sym(lib, "nvmlDeviceGetGraphicsRunningProcesses_v3", pfd);
        graphics = g != null ? g : sym(lib, "nvmlDeviceGetGraphicsRunningProcesses_v2", pfd);
        putil = sym(lib, "nvmlDeviceGetProcessUtilization", FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS, JAVA_LONG));
        tmp = arena.allocate(128, 8);
    }

    /**
     * Load NVML and list its devices, or null. Without a usable device (or
     * when init fails) NVML is shut down and unloaded again: its init leaves
     * ~18 MiB resident.
     */
    public static Nvml load() {
        // no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda first
        if (Sys.IS_LINUX && !Parse.access("/proc/driver/nvidia/version", 0)) return null;
        Arena arena = Arena.ofShared();
        SymbolLookup lib = Native.lib("libnvidia-ml.so.1", arena);
        if (lib == null) {
            arena.close();
            return null;
        }
        MethodHandle init = sym(lib, "nvmlInit_v2", FunctionDescriptor.of(JAVA_INT));
        MethodHandle count = sym(lib, "nvmlDeviceGetCount_v2", FunctionDescriptor.of(JAVA_INT, ADDRESS));
        MethodHandle handle = sym(lib, "nvmlDeviceGetHandleByIndex_v2", FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS));
        if (init == null || count == null || handle == null) {
            arena.close();
            return null;
        }
        Nvml self = new Nvml(arena, lib);
        boolean inited = false;
        try {
            if ((int) init.invokeExact() != 0) throw new VErr("NoNvml");
            inited = true;
            MemorySegment cnt = arena.allocate(4);
            if ((int) count.invokeExact(cnt) != 0) throw new VErr("NoNvml");
            long total = Integer.toUnsignedLong(cnt.get(JAVA_INT, 0));
            MemorySegment h = arena.allocate(ADDRESS);
            MemorySegment nb = arena.allocate(96);
            for (long i = 0; i < total && self.n < MAX_DEVS; i++) {
                if ((int) handle.invokeExact((int) i, h) != 0) continue;
                MemorySegment dev = h.get(ADDRESS, 0);
                self.devs[self.n] = dev;
                nb.fill((byte) 0);
                String nm = "NVIDIA GPU";
                if (self.name != null && (int) self.name.invokeExact(dev, nb, 96) == 0) nm = Native.fromC(nb, 96);
                nm = strip(strip(nm, "NVIDIA "), "GeForce ");
                self.names[self.n] = Sys.utf8Prefix(nm, 63);
                self.n++;
            }
            if (self.n == 0) throw new VErr("NoNvml");
            return self;
        } catch (Throwable t) {
            if (inited && self.shutdown != null) {
                try {
                    int ignored = (int) self.shutdown.invokeExact();
                } catch (Throwable ignored) { /* ignore */ }
            }
            arena.close();
            return null;
        }
    }

    /** Shut NVML down and unload the library. */
    public void close() {
        if (shutdown != null) {
            try {
                int ignored = (int) shutdown.invokeExact();
            } catch (Throwable ignored) { /* ignore */ }
        }
        try {
            arena.close();
        } catch (IllegalStateException e) { /* already closed */ }
    }

    private static final MethodHandle MADVISE = Native.fn("madvise",
            FunctionDescriptor.of(JAVA_INT, JAVA_LONG, JAVA_LONG, JAVA_INT));

    /**
     * nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it
     * again: page those anonymous mappings out (MADV_PAGEOUT, Linux 5.4+).
     * Returns the bytes advised.
     */
    public static long pageOutInitMemory() {
        if (!Sys.IS_LINUX || MADVISE == null) return 0;
        byte[] maps;
        try {
            maps = Sys.readFile("/proc/self/maps", 64 << 20);
        } catch (VErr e) {
            return 0;
        }
        Parse.Split it = new Parse.Split(Sys.str(maps), '\n');
        boolean prevNv = false;
        long total = 0;
        String l;
        while ((l = it.next()) != null) {
            int sp = l.indexOf(' ');
            String range = sp < 0 ? l : l.substring(0, sp);
            String path = mapsPath(l);
            int dash = range.indexOf('-');
            if (dash >= 0) {
                Long lo = hex(range.substring(0, dash));
                Long hi = hex(range.substring(dash + 1));
                if (lo != null && hi != null) {
                    if (path.isEmpty() && prevNv && hi - lo >= (1 << 20)) {
                        try {
                            if ((int) MADVISE.invokeExact(lo.longValue(), hi - lo, 21) == 0) total += hi - lo;
                        } catch (Throwable t) { /* ignore */ }
                    }
                    prevNv = path.contains("libnvidia-ml") || path.contains("libcuda");
                }
            }
        }
        return total;
    }

    private static Long hex(String s) {
        if (s.isEmpty() || s.length() > 16) return null;
        long v = 0;
        for (int i = 0; i < s.length(); i++) {
            int d = Character.digit(s.charAt(i), 16);
            if (d < 0) return null;
            v = v << 4 | d;
        }
        return v;
    }

    /** The path of a /proc/self/maps line: everything after the five fields, spaces included. */
    static String mapsPath(String line) {
        int i = 0;
        for (int k = 0; k < 5; k++) {
            while (i < line.length() && line.charAt(i) == ' ') i++;
            while (i < line.length() && line.charAt(i) != ' ') i++;
        }
        while (i < line.length() && line.charAt(i) == ' ') i++;
        return line.substring(i);
    }

    private static String strip(String s, String prefix) {
        return s.startsWith(prefix) ? s.substring(prefix.length()) : s;
    }

    public String devName(int i) {
        return names[i];
    }

    private int call(MethodHandle f, MemorySegment h, MemorySegment out) {
        try {
            return (int) f.invokeExact(h, out);
        } catch (Throwable t) {
            return -1;
        }
    }

    private int call(MethodHandle f, MemorySegment h, int arg, MemorySegment out) {
        try {
            return (int) f.invokeExact(h, arg, out);
        } catch (Throwable t) {
            return -1;
        }
    }

    /**
     * Read device i. `slow` also reads the rarely changing, expensive fields
     * (fan, limit, pstate); the energy counter is never read per sample.
     */
    public Stats read(int i, boolean slow) {
        MemorySegment h = devs[i];
        Stats s = new Stats();
        MemorySegment x = tmp;
        if (util != null && call(util, h, x) == 0) {
            s.util = Integer.toUnsignedLong(x.get(JAVA_INT, 0));
            s.memUtil = Integer.toUnsignedLong(x.get(JAVA_INT, 4));
        }
        if (mem != null && call(mem, h, x) == 0) {
            s.memTotal = x.get(JAVA_LONG, 0);
            s.memUsed = x.get(JAVA_LONG, 16);
        }
        if (power != null && call(power, h, x) == 0) s.powerW = Integer.toUnsignedLong(x.get(JAVA_INT, 0)) / 1000.0;
        if (slow && limit != null && call(limit, h, x) == 0) s.limitW = Integer.toUnsignedLong(x.get(JAVA_INT, 0)) / 1000.0;
        if (temp != null && call(temp, h, 0, x) == 0) s.temp = Integer.toUnsignedLong(x.get(JAVA_INT, 0));
        if (clock != null) {
            if (call(clock, h, 1, x) == 0) s.smMhz = Integer.toUnsignedLong(x.get(JAVA_INT, 0)); // NVML_CLOCK_SM
            if (call(clock, h, 2, x) == 0) s.memMhz = Integer.toUnsignedLong(x.get(JAVA_INT, 0)); // NVML_CLOCK_MEM
        }
        if (reasons != null) {
            x.set(JAVA_LONG, 0, 0);
            if (call(reasons, h, x) == 0) s.reasons = x.get(JAVA_LONG, 0);
        }
        if (slow) {
            if (fan != null && call(fan, h, x) == 0) s.fan = Integer.toUnsignedLong(x.get(JAVA_INT, 0));
            if (pstate != null) {
                x.set(JAVA_INT, 0, 0);
                if (call(pstate, h, x) == 0) s.pstate = x.get(JAVA_INT, 0);
            }
        }
        return s;
    }

    /**
     * Processes using device i (compute and graphics): fills pids[] and vram[]
     * (bytes, u64) up to their length; returns the count. `buf` must hold
     * pids.length * PROC_INFO_SIZE bytes.
     */
    public int processes(int i, MemorySegment buf, long[] pids, long[] vram) {
        int cap = pids.length;
        int n = 0;
        MemorySegment cnt = tmp;
        for (MethodHandle f : new MethodHandle[] {compute, graphics}) {
            if (f == null) continue;
            int room = cap - n;
            if (room <= 0) continue;
            cnt.set(JAVA_INT, 0, room);
            int r;
            try {
                r = (int) f.invokeExact(devs[i], cnt, buf.asSlice(n * PROC_INFO_SIZE));
            } catch (Throwable t) {
                r = -1;
            }
            if (r != 0) continue;
            // trust the driver's count only up to the room it was given
            long got = Math.min(Integer.toUnsignedLong(cnt.get(JAVA_INT, 0)), room);
            for (int k = 0; k < got; k++) {
                long off = (n + k) * PROC_INFO_SIZE;
                pids[n + k] = Integer.toUnsignedLong(buf.get(JAVA_INT, off));
                vram[n + k] = buf.get(JAVA_LONG, off + 8);
            }
            n += (int) got;
        }
        return n;
    }

    /**
     * Per-process SM utilization samples since the previous call: fills
     * pids[] and sm[] (u32); returns the count. `buf` holds pids.length * PROC_UTIL_SIZE bytes.
     */
    public int processUtil(int i, MemorySegment buf, long[] pids, long[] sm) {
        if (putil == null) return 0;
        MemorySegment cnt = tmp;
        cnt.set(JAVA_INT, 0, pids.length);
        int r;
        try {
            r = (int) putil.invokeExact(devs[i], buf, cnt, lastPutilTs[i]);
        } catch (Throwable t) {
            return 0;
        }
        if (r != 0) return 0;
        int c = (int) Math.min(Integer.toUnsignedLong(cnt.get(JAVA_INT, 0)), pids.length);
        long newest = lastPutilTs[i];
        for (int k = 0; k < c; k++) {
            long off = k * PROC_UTIL_SIZE;
            pids[k] = Integer.toUnsignedLong(buf.get(JAVA_INT, off));
            long ts = buf.get(JAVA_LONG, off + 8);
            sm[k] = Integer.toUnsignedLong(buf.get(JAVA_INT, off + 16));
            if (Long.compareUnsigned(ts, newest) > 0) newest = ts;
        }
        lastPutilTs[i] = newest;
        return c;
    }
}
