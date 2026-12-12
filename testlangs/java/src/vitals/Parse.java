package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;

/**
 * Port of parse.zig: allocation-light parsers for /proc and /sys text, plus
 * the raw-fd helpers the Linux collector, sensors and jobs tracker share
 * (Zig's sys.openRead / preadAll / preadOnce / readSmall with a byte cap).
 * Text is a byte string (Latin-1 chars as bytes). u64 values are held in a
 * long and compared unsigned where they could exceed 2^63.
 */
public final class Parse {
    private Parse() {}

    // ================================================================ numbers

    /** std.fmt.parseInt(u64, s, 10), or null. */
    public static Long parseU64(String s) {
        return s == null ? null : Sys.parseU64(s);
    }

    /** parseInt(i64) of s trimmed of " \n\t", or null. */
    public static Long parseI64(String s) {
        return s == null ? null : Sys.parseI64(Sys.trim(s, " \n\t"));
    }

    /** u64 (held in a long) to f64 as @floatFromInt does. */
    public static double u2d(long v) {
        if (v >= 0) return (double) v;
        // unsigned: halve, convert, double (round-to-odd keeps it exact enough)
        return ((double) ((v >>> 1) | (v & 1))) * 2.0;
    }

    /** min(u64 v, maxInt(i64)) (Zig toI64). */
    public static long toI64(long v) {
        return v < 0 ? Long.MAX_VALUE : v;
    }

    /** Unsigned saturating add (Zig +| on u64). */
    public static long satAddU(long a, long b) {
        long r = a + b;
        return Long.compareUnsigned(r, a) < 0 ? -1L : r;
    }

    /** Unsigned saturating subtract (Zig -| on u64). */
    public static long satSubU(long a, long b) {
        return Long.compareUnsigned(a, b) <= 0 ? 0 : a - b;
    }

    /** Unsigned saturating multiply (Zig *| on u64). */
    public static long satMulU(long a, long b) {
        long hi = Math.unsignedMultiplyHigh(a, b);
        return hi != 0 ? -1L : a * b;
    }

    /** Round to `digits` significant figures (rates rarely need more; it compresses). */
    public static double sig(double v, int digits) {
        if (!(v > 0)) return 0;
        double mag = Math.floor(Math.log10(v)) + 1;
        double p = Math.pow(10, mag - digits);
        if (p <= 1) return Sys.round(v);
        return Sys.round(v / p) * p;
    }

    // ================================================================ iterators

    /** std.mem.splitScalar(text, '\n'): yields a trailing "" after a final newline. */
    public static final class Lines {
        private final String s;
        private int pos;
        private boolean done;

        public Lines(String s) { this.s = s; }

        public String next() {
            if (done) return null;
            int nl = s.indexOf('\n', pos);
            if (nl < 0) {
                done = true;
                return s.substring(pos);
            }
            String r = s.substring(pos, nl);
            pos = nl + 1;
            return r;
        }
    }

    public static Lines lines(String text) { return new Lines(text); }

    /** std.mem.splitScalar over any byte. */
    public static final class Split {
        private final String s;
        private final char sep;
        private int pos;
        private boolean done;

        public Split(String s, char sep) { this.s = s; this.sep = sep; }

        public String next() {
            if (done) return null;
            int nl = s.indexOf(sep, pos);
            if (nl < 0) {
                done = true;
                return s.substring(pos);
            }
            String r = s.substring(pos, nl);
            pos = nl + 1;
            return r;
        }
    }

    /** std.mem.tokenizeAny(line, delims): non-empty tokens. */
    public static final class Tok {
        private final String s;
        private final String delims;
        private int pos;

        public Tok(String s, String delims) { this.s = s; this.delims = delims; }

        public String next() {
            int n = s.length();
            while (pos < n && delims.indexOf(s.charAt(pos)) >= 0) pos++;
            if (pos >= n) return null;
            int st = pos;
            while (pos < n && delims.indexOf(s.charAt(pos)) < 0) pos++;
            return s.substring(st, pos);
        }

        /** Rest from the current position (tokenizer's rest()). */
        public String rest() {
            int n = s.length();
            int p = pos;
            while (p < n && delims.indexOf(s.charAt(p)) >= 0) p++;
            return s.substring(p);
        }
    }

    /** Fields separated by spaces and tabs. */
    public static Tok fields(String line) { return new Tok(line, " \t"); }

    // ================================================================ /proc/stat

    /** user nice system idle iowait irq softirq steal */
    public static final int TICKS = 8;

    public static final class Stat {
        public final long[] total = new long[TICKS];
        public int ncores;
        public long procsRunning, procsBlocked, forks;
    }

    /** Parse /proc/stat; per-core ticks go into `cores` (up to its length). */
    public static Stat parseStat(String text, long[][] cores) {
        Stat st = new Stat();
        Lines it = lines(text);
        String line;
        while ((line = it.next()) != null) {
            if (line.startsWith("cpu")) {
                Tok f = fields(line);
                String name = f.next();
                if (name == null) continue;
                long[] ticks = name.length() == 3 ? st.total : (st.ncores < cores.length ? cores[st.ncores] : null);
                long[] tmp = ticks != null ? ticks : new long[TICKS];
                for (int i = 0; i < TICKS; i++) {
                    String t = f.next();
                    Long v = parseU64(t == null ? "0" : t);
                    tmp[i] = v == null ? 0 : v;
                }
                if (name.length() != 3 && st.ncores < cores.length) st.ncores++;
            } else if (line.startsWith("procs_running ")) {
                st.procsRunning = orZero(parseU64(line.substring(14)));
            } else if (line.startsWith("procs_blocked ")) {
                st.procsBlocked = orZero(parseU64(line.substring(14)));
            } else if (line.startsWith("processes ")) {
                st.forks = orZero(parseU64(line.substring(10)));
            }
        }
        return st;
    }

    static long orZero(Long v) { return v == null ? 0 : v; }

    public record CpuSplit(double busy, double usr, double sys, double iow, double nice, double steal) {}

    public static CpuSplit cpuSplit(long[] prev, long[] cur) {
        double[] d = new double[8];
        double total = 0;
        for (int i = 0; i < 8; i++) {
            d[i] = Long.compareUnsigned(cur[i], prev[i]) >= 0 ? u2d(cur[i] - prev[i]) : 0;
            total += d[i];
        }
        if (total <= 0) return null;
        double k = 100 / total;
        return new CpuSplit((total - d[3] - d[4]) * k, d[0] * k, (d[2] + d[5] + d[6]) * k, d[4] * k, d[1] * k, d[7] * k);
    }

    /** Busy fraction only (cpuSplit(...).busy) without allocating; NaN when null. */
    public static double cpuBusy(long[] prev, long[] cur) {
        double total = 0, idle = 0;
        for (int i = 0; i < 8; i++) {
            double d = Long.compareUnsigned(cur[i], prev[i]) >= 0 ? u2d(cur[i] - prev[i]) : 0;
            total += d;
            if (i == 3 || i == 4) idle += d;
        }
        if (total <= 0) return Double.NaN;
        // same operation order as cpuSplit: (total - d3 - d4) * (100 / total)
        double d3 = Long.compareUnsigned(cur[3], prev[3]) >= 0 ? u2d(cur[3] - prev[3]) : 0;
        double d4 = Long.compareUnsigned(cur[4], prev[4]) >= 0 ? u2d(cur[4] - prev[4]) : 0;
        return (total - d3 - d4) * (100 / total);
    }

    // ================================================================ meminfo

    public static final class MemInfo {
        public long total, free, available, buffers, cached, sreclaimable, swapTotal, swapFree,
                sunreclaim, kernelStack, pageTables, percpu;

        /** Kernel memory that cannot be reclaimed (kB): the Linux "wired". */
        public long wired() {
            return satAddU(satAddU(satAddU(sunreclaim, kernelStack), pageTables), percpu);
        }
    }

    /** Values in kB. */
    public static MemInfo parseMeminfo(String text) {
        MemInfo m = new MemInfo();
        Lines it = lines(text);
        String line;
        while ((line = it.next()) != null) {
            int colon = line.indexOf(':');
            if (colon < 0) continue;
            String key = line.substring(0, colon);
            String tok = fields(line.substring(colon + 1)).next();
            if (tok == null) continue;
            Long pv = parseU64(tok);
            if (pv == null) continue;
            long v = pv;
            switch (key) {
                case "MemTotal" -> m.total = v;
                case "MemFree" -> m.free = v;
                case "MemAvailable" -> m.available = v;
                case "Buffers" -> m.buffers = v;
                case "Cached" -> m.cached = v;
                case "SReclaimable" -> m.sreclaimable = v;
                case "SwapTotal" -> m.swapTotal = v;
                case "SwapFree" -> m.swapFree = v;
                case "SUnreclaim" -> m.sunreclaim = v;
                case "KernelStack" -> m.kernelStack = v;
                case "PageTables" -> m.pageTables = v;
                case "Percpu" -> m.percpu = v;
                default -> {}
            }
        }
        return m;
    }

    // ================================================================ vmstat

    public static final class VmStat {
        public long pswpin, pswpout, pgmajfault;
    }

    public static VmStat parseVmstat(String text) {
        VmStat v = new VmStat();
        Lines it = lines(text);
        String line;
        while ((line = it.next()) != null) {
            Tok f = fields(line);
            String k = f.next();
            if (k == null) continue;
            String ns = f.next();
            if (ns == null) continue;
            Long n = parseU64(ns);
            if (n == null) continue;
            switch (k) {
                case "pswpin" -> v.pswpin = n;
                case "pswpout" -> v.pswpout = n;
                case "pgmajfault" -> v.pgmajfault = n;
                default -> {}
            }
        }
        return v;
    }

    // ================================================================ pressure

    /** some_us / full_us: null when absent; someAvg10 NaN when absent. */
    public static final class Pressure {
        public Long someUs, fullUs;
        public double someAvg10 = Double.NaN;
        public boolean hasAvg10;
    }

    /** /proc/pressure/* or a cgroup's *.pressure. */
    public static Pressure parsePressure(String text) {
        Pressure p = new Pressure();
        Lines it = lines(text);
        String line;
        while ((line = it.next()) != null) {
            Tok f = fields(line);
            String kind = f.next();
            if (kind == null) continue;
            Long total = null;
            Double avg10 = null;
            String kv;
            while ((kv = f.next()) != null) {
                if (kv.startsWith("total=")) total = parseU64(kv.substring(6));
                if (kv.startsWith("avg10=")) avg10 = Sys.parseFloat(kv.substring(6));
            }
            if (kind.equals("some")) {
                p.someUs = total;
                p.hasAvg10 = avg10 != null;
                p.someAvg10 = avg10 == null ? Double.NaN : avg10;
            } else if (kind.equals("full")) p.fullUs = total;
        }
        return p;
    }

    // ================================================================ diskstats / net

    public record Disk(String name, long rdSectors, long wrSectors, long ioMs) {}

    public static final class DiskIter {
        private final Lines it;

        DiskIter(String text) { it = lines(text); }

        public Disk next() {
            String line;
            String[] cols = new String[14];
            while ((line = it.next()) != null) {
                Tok f = fields(line);
                int n = 0;
                while (n < 14) {
                    String c = f.next();
                    if (c == null) break;
                    cols[n++] = c;
                }
                if (n < 14) continue;
                return new Disk(cols[2], orZero(parseU64(cols[5])), orZero(parseU64(cols[9])), orZero(parseU64(cols[12])));
            }
            return null;
        }
    }

    public static DiskIter diskstats(String text) { return new DiskIter(text); }

    public record Net(String name, long rx, long tx) {}

    public static final class NetIter {
        private final Lines it;

        NetIter(String text) { it = lines(text); }

        public Net next() {
            String line;
            long[] cols = new long[9];
            while ((line = it.next()) != null) {
                int colon = line.indexOf(':');
                if (colon < 0) continue;
                String name = Sys.trim(line.substring(0, colon), " ");
                Tok f = fields(line.substring(colon + 1));
                int n = 0;
                while (n < 9) {
                    String c = f.next();
                    if (c == null) break;
                    cols[n++] = orZero(parseU64(c));
                }
                if (n < 9) continue;
                return new Net(name, cols[0], cols[8]);
            }
            return null;
        }
    }

    public static NetIter netdev(String text) { return new NetIter(text); }

    // ================================================================ zfs / zram / misc

    public static final class Arc {
        public long size, hits, misses;
    }

    public static Arc parseArcstats(String text) {
        Arc a = new Arc();
        Lines it = lines(text);
        String line;
        while ((line = it.next()) != null) {
            Tok f = fields(line);
            String k = f.next();
            if (k == null) continue;
            if (f.next() == null) continue;
            String vs = f.next();
            if (vs == null) continue;
            Long v = parseU64(vs);
            if (v == null) continue;
            switch (k) {
                case "size" -> a.size = v;
                case "hits" -> a.hits = v;
                case "misses" -> a.misses = v;
                default -> {}
            }
        }
        return a;
    }

    /** zram mm_stat: (orig_data_size, compr_data_size, mem_used_total) bytes, or null. */
    public static long[] parseMmStat(String text) {
        Tok f = fields(text);
        long[] out = new long[3];
        for (int i = 0; i < 3; i++) {
            String t = f.next();
            if (t == null) return null;
            Long v = parseU64(t);
            if (v == null) return null;
            out[i] = v;
        }
        return out;
    }

    /** NaN when absent. */
    public static double parseLoad1(String text) {
        double[] l = parseLoad(text);
        return l == null ? Double.NaN : l[0];
    }

    /** 1, 5 and 15-minute load averages from /proc/loadavg, or null. */
    public static double[] parseLoad(String text) {
        Tok f = fields(text);
        double[] out = new double[3];
        for (int i = 0; i < 3; i++) {
            String t = f.next();
            if (t == null) return null;
            Double v = Sys.parseFloat(t);
            if (v == null) return null;
            out[i] = v;
        }
        return out;
    }

    /** "btime N" from /proc/stat: boot time in Unix seconds, or null. */
    public static Long parseBtime(String text) {
        Lines it = lines(text);
        String line;
        while ((line = it.next()) != null) {
            if (line.startsWith("btime ")) return parseI64(line.substring(6));
        }
        return null;
    }

    /** Average "cpu MHz" over the processors listed in /proc/cpuinfo; NaN when none. */
    public static double parseCpuinfoMhz(String text) {
        Lines it = lines(text);
        double sum = 0;
        int n = 0;
        String line;
        while ((line = it.next()) != null) {
            if (!line.startsWith("cpu MHz")) continue;
            int colon = line.indexOf(':');
            if (colon < 0) continue;
            Double v = Sys.parseFloat(Sys.trim(line.substring(colon + 1), " \t"));
            if (v == null) continue;
            sum += v;
            n++;
        }
        return n > 0 ? sum / n : Double.NaN;
    }

    /** coretemp label "Core 7" -> 7, or -1. */
    public static long coreLabel(String label) {
        String l = Sys.trim(label, " \n");
        if (!l.startsWith("Core ")) return -1;
        Long v = Sys.parseInt(l.substring(5), 0, 0xffffffffL);
        return v == null ? -1 : v;
    }

    /** APU power split from an amdgpu gpu_metrics v2.x table (watts); NaN for null. */
    public record ApuSplit(double socket, double cpu, double soc, double gfx) {}

    public static ApuSplit parseGpuMetricsV2(byte[] b, int len) {
        if (len < 64 || b[2] != 2) return null;
        int sock = u16le(b, 40), cpu = u16le(b, 42), soc = u16le(b, 44), gfx = u16le(b, 46);
        if (cpu == 0xFFFF || soc == 0xFFFF) return null;
        double socket = (sock > 0 && sock < 1000) ? sock : Double.NaN;
        double cpuW = cpu / 1000.0;
        double socW = soc / 1000.0;
        if (!Double.isNaN(socket) && cpuW > socket * 1.5 + 5) return null;
        return new ApuSplit(socket, cpuW, socW, gfx == 0xFFFF ? Double.NaN : gfx / 1000.0);
    }

    private static int u16le(byte[] b, int off) {
        return (b[off] & 0xff) | (b[off + 1] & 0xff) << 8;
    }

    /** cgroup cpu.stat: usage/user/system usec. */
    public static final class CpuStat {
        public long usageUs, userUs, systemUs;

        public CpuStat() {}

        public CpuStat(long usage, long user, long system) {
            usageUs = usage;
            userUs = user;
            systemUs = system;
        }
    }

    public static CpuStat parseCpuStat(String text) {
        CpuStat c = new CpuStat();
        Lines it = lines(text);
        String line;
        while ((line = it.next()) != null) {
            Tok f = fields(line);
            String k = f.next();
            if (k == null) continue;
            String vs = f.next();
            if (vs == null) continue;
            Long v = parseU64(vs);
            if (v == null) continue;
            switch (k) {
                case "usage_usec" -> c.usageUs = v;
                case "user_usec" -> c.userUs = v;
                case "system_usec" -> c.systemUs = v;
                default -> {}
            }
        }
        return c;
    }

    /** cgroup io.stat summed over devices: rbytes, wbytes. */
    public static long[] parseIoStat(String text) {
        long[] out = {0, 0};
        Lines it = lines(text);
        String line;
        while ((line = it.next()) != null) {
            Tok f = fields(line);
            if (f.next() == null) continue;
            String kv;
            while ((kv = f.next()) != null) {
                if (kv.startsWith("rbytes=")) out[0] = satAddU(out[0], orZero(parseU64(kv.substring(7))));
                if (kv.startsWith("wbytes=")) out[1] = satAddU(out[1], orZero(parseU64(kv.substring(7))));
            }
        }
        return out;
    }

    /** The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path"), or null. */
    public static String cgroupV2Path(String text) {
        Lines it = lines(text);
        String line;
        while ((line = it.next()) != null) {
            if (line.startsWith("0::")) return line.substring(3);
        }
        return null;
    }

    /**
     * Increase of a counter that wraps at `max` (RAPL energy_uj): a counter
     * that went down wrapped once, unless the range is unknown or the previous
     * value lies above the stated maximum (then the delta is unknown: 0).
     */
    public static long wrapDelta(long cur, long prev, long max) {
        if (Long.compareUnsigned(cur, prev) >= 0) return cur - prev;
        if (max == 0 || Long.compareUnsigned(prev, max) > 0) return 0;
        return satAddU(cur, max - prev);
    }

    /** Topology of logical CPU `cpu`: {core, pkg}; null when the CPU has no core_id. */
    public static long[] readCpuTopo(String root, int cpu) {
        String cid = readSmall(root + "/cpu" + cpu + "/topology/core_id", 16);
        if (cid == null) return null;
        String pid = readSmall(root + "/cpu" + cpu + "/topology/physical_package_id", 16);
        if (pid == null) pid = "0";
        Long c = parseU64(cid);
        Long p = parseU64(pid);
        return new long[] {c == null ? 999999 : c, p == null ? 0 : p};
    }

    // ================================================================ raw fd I/O (sys.zig)

    private static final MethodHandle PREAD = Native.fn("pread",
            FunctionDescriptor.of(ValueLayout.JAVA_LONG, Native.C_INT, Native.C_PTR, ValueLayout.JAVA_LONG, ValueLayout.JAVA_LONG));
    private static final MethodHandle READLINK = Native.fn("readlink",
            FunctionDescriptor.of(ValueLayout.JAVA_LONG, Native.C_PTR, Native.C_PTR, ValueLayout.JAVA_LONG));
    private static final MethodHandle REALPATH = Native.fn("realpath",
            FunctionDescriptor.of(Native.C_PTR, Native.C_PTR, Native.C_PTR));
    private static final MethodHandle ACCESS = Native.fn("access",
            FunctionDescriptor.of(Native.C_INT, Native.C_PTR, Native.C_INT));

    /** Per-thread native scratch for reads (grown on demand, never freed). */
    private static final class Scratch {
        MemorySegment seg = Arena.global().allocate(64 * 1024, 16);
        byte[] arr = new byte[64 * 1024];
        MemorySegment path = Arena.global().allocate(4096 + 1, 8);

        MemorySegment ensure(long n) {
            if (seg.byteSize() < n) seg = Arena.ofAuto().allocate(Math.max(n, seg.byteSize() * 2), 16);
            if (arr.length < n) arr = new byte[(int) Math.max(n, arr.length * 2L)];
            return seg;
        }

        /** NUL-terminated path in the reusable segment (null if too long). */
        MemorySegment cpath(String p) {
            int n = p.length();
            if (n > 4096) return null;
            for (int i = 0; i < n; i++) path.set(ValueLayout.JAVA_BYTE, i, (byte) p.charAt(i));
            path.set(ValueLayout.JAVA_BYTE, n, (byte) 0);
            return path;
        }
    }

    private static final ThreadLocal<Scratch> SCRATCH = ThreadLocal.withInitial(Scratch::new);

    private static final java.util.concurrent.ConcurrentHashMap<Integer, java.nio.channels.FileChannel> WIN_FDS =
            Sys.IS_WINDOWS ? new java.util.concurrent.ConcurrentHashMap<>() : null;
    private static final java.util.concurrent.atomic.AtomicInteger WIN_FD_SEQ =
            Sys.IS_WINDOWS ? new java.util.concurrent.atomic.AtomicInteger(1000) : null;

    /** open(path, O_RDONLY | O_CLOEXEC): fd or -1. */
    public static int openRead(String path) {
        if (path.indexOf('\0') >= 0) return -1;
        if (Sys.IS_WINDOWS) {
            try {
                java.nio.channels.FileChannel ch = java.nio.channels.FileChannel.open(
                        java.nio.file.Path.of(path), java.nio.file.StandardOpenOption.READ);
                int fd = WIN_FD_SEQ.getAndIncrement();
                WIN_FDS.put(fd, ch);
                return fd;
            } catch (java.io.IOException | java.nio.file.InvalidPathException e) {
                return -1;
            }
        }
        return Native.open(path, Native.O_RDONLY, 0);
    }

    public static void close(int fd) {
        if (fd < 0) return;
        if (Sys.IS_WINDOWS) {
            java.nio.channels.FileChannel ch = WIN_FDS.remove(fd);
            if (ch != null) try { ch.close(); } catch (java.io.IOException e) { /* ignore */ }
            return;
        }
        Native.close(fd);
    }

    private static long pread(int fd, MemorySegment buf, long len, long off) {
        try {
            return (long) PREAD.invokeExact(fd, buf.asSlice(off), len, off);
        } catch (Throwable t) {
            return -1;
        }
    }

    /**
     * preadAll: pread from offset 0 until `cap` bytes or end of file.
     * Returns the bytes as a byte string, or null on error.
     */
    public static String preadAll(int fd, int cap) {
        int n = preadAllInto(fd, cap);
        if (n < 0) return null;
        return Sys.str(SCRATCH.get().arr, 0, n);
    }

    /** preadAll into the thread's scratch array (see {@link #scratchBytes}); length or -1. */
    public static int preadAllInto(int fd, int cap) {
        if (fd < 0) return -1;
        Scratch s = SCRATCH.get();
        if (Sys.IS_WINDOWS) {
            java.nio.channels.FileChannel ch = WIN_FDS.get(fd);
            if (ch == null) return -1;
            s.ensure(cap);
            int n = 0;
            try {
                while (n < cap) {
                    int r = ch.read(java.nio.ByteBuffer.wrap(s.arr, n, cap - n), n);
                    if (r <= 0) break;
                    n += r;
                }
                return n;
            } catch (java.io.IOException e) {
                return -1;
            }
        }
        MemorySegment seg = s.ensure(cap);
        long n = 0;
        while (n < cap) {
            long r = pread(fd, seg, cap - n, n);
            if (r < 0) return -1;
            if (r == 0) break;
            n += r;
        }
        MemorySegment.copy(seg, ValueLayout.JAVA_BYTE, 0, s.arr, 0, (int) n);
        return (int) n;
    }

    /** The current thread's scratch array after preadAllInto/preadOnceInto. */
    public static byte[] scratchBytes() { return SCRATCH.get().arr; }

    /** One pread at offset 0 (a sysfs attribute or /proc/PID file); null on error. */
    public static String preadOnce(int fd, int cap) {
        if (fd < 0) return null;
        Scratch s = SCRATCH.get();
        if (Sys.IS_WINDOWS) {
            java.nio.channels.FileChannel ch = WIN_FDS.get(fd);
            if (ch == null) return null;
            s.ensure(cap);
            try {
                int r = ch.read(java.nio.ByteBuffer.wrap(s.arr, 0, cap), 0);
                if (r < 0) return "";
                return Sys.str(s.arr, 0, r);
            } catch (java.io.IOException e) {
                return null;
            }
        }
        MemorySegment seg = s.ensure(cap);
        long r = pread(fd, seg, cap, 0);
        if (r < 0) return null;
        MemorySegment.copy(seg, ValueLayout.JAVA_BYTE, 0, s.arr, 0, (int) r);
        return Sys.str(s.arr, 0, (int) r);
    }

    /** sys.readSmall: up to `cap` bytes of a file, trimmed of " \t\r\n"; null on error. */
    public static String readSmall(String path, int cap) {
        int fd = openRead(path);
        if (fd < 0) return null;
        try {
            String s = preadAll(fd, cap);
            return s == null ? null : Sys.trim(s, " \t\r\n");
        } finally {
            close(fd);
        }
    }

    /** readlink(2) into a buffer of `cap` bytes; null on error (or an empty link). */
    public static String readlink(String path, int cap) {
        Scratch s = SCRATCH.get();
        MemorySegment p = s.cpath(path);
        if (p == null) return null;
        MemorySegment seg = s.ensure(cap);
        try {
            long n = (long) READLINK.invokeExact(p, seg, (long) cap);
            if (n <= 0) return null;
            MemorySegment.copy(seg, ValueLayout.JAVA_BYTE, 0, s.arr, 0, (int) n);
            return Sys.str(s.arr, 0, (int) n);
        } catch (Throwable t) {
            return null;
        }
    }

    /** realpath(3), or null. */
    public static String realpath(String path) {
        Scratch s = SCRATCH.get();
        MemorySegment p = s.cpath(path);
        if (p == null) return null;
        MemorySegment seg = s.ensure(4096);
        try {
            MemorySegment r = (MemorySegment) REALPATH.invokeExact(p, seg);
            if (r.equals(MemorySegment.NULL)) return null;
            return Native.fromC(seg, 4096);
        } catch (Throwable t) {
            return null;
        }
    }

    /** access(2) == 0. */
    public static boolean access(String path, int mode) {
        if (Sys.IS_WINDOWS) return Sys.exists(path);
        MemorySegment p = SCRATCH.get().cpath(path);
        if (p == null) return false;
        try {
            return (int) ACCESS.invokeExact(p, mode) == 0;
        } catch (Throwable t) {
            return false;
        }
    }

    /** sys.exists (stat succeeds, following links). */
    public static boolean exists(String path) {
        return access(path, 0);
    }
}
