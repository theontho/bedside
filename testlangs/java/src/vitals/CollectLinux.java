package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;
import java.util.List;

import static java.lang.foreign.ValueLayout.*;

/**
 * Port of collect_linux.zig: /proc and /sys through file descriptors kept
 * open and re-read with pread (FFM), NVML through dlopen, RAPL through
 * powercap or the vitals-rapl helper (spawned with posix_spawn, talked to
 * over pipes with poll(2), so no fd_set limit). No process is spawned per
 * sample.
 */
public final class CollectLinux implements Collector {
    public static final int MAX_CORES = 256;
    static final int MAX_ITEMS = 32;
    static final long RESCAN_NS = 60_000_000_000L;
    static final long SLOW_NS = 30_000_000_000L;
    static final long MEDIUM_NS = 5_000_000_000L;
    static final int USER_HZ = 100;
    static final int MAX_CORETEMPS = 128;
    static final int NAME_MAX = 255;

    /** Per-phase time for `vitals bench-sample` (slots as in Zig). */
    public static boolean profile = false;
    public static final long[] profNs = new long[12];
    public static final String[] PROF_NAMES = {"temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"};

    static boolean nameFits(String s) {
        return s.length() <= NAME_MAX;
    }

    static String nameSet(String s) {
        return Sys.utf8Prefix(s, NAME_MAX);
    }

    static final class DiskState {
        String name;
        int r, w, u;
        long[] prev;
        boolean seen;
    }

    static final class NetState {
        String name, kind;
        int rx, tx, rxt, txt;
        long[] prev;
        boolean seen;
    }

    static final class TempState {
        String name;
        int fd = -1;
        int id;
        long last;
        boolean hasLast;
    }

    static final class AmdState {
        String dev = "";
        boolean apu;
        int busy = -1, vram = -1, gtt = -1, power = -1, metrics = -1, temp = -1;
        long vramTotal, gttTotal;
        /** u vram vramt gtt gttt pw cpu soc gfx t */
        final int[] ids = new int[10];
    }

    // ================================================================ RAPL

    /** Package/core energy from powercap (direct) or the vitals-rapl helper. */
    public static final class Rapl {
        public static final int NONE = 0, DIRECT = 1, HELPER = 2;
        public int mode = NONE;
        final int[] fds = {-1, -1};
        final long[] max = {0, 0};
        int pid = -1, to = -1, from = -1;
        public boolean legacy;
        final long[] prev = {0, 0};
        final boolean[] hasPrev = {false, false};
        long prevNs = 0;
        public String problem = "";

        static final String[] ZONE_E = {"/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj"};
        static final String[] ZONE_M = {"/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"};

        public void init() {
            if (!Parse.exists(ZONE_E[0])) {
                problem = "no RAPL powercap zone";
                return;
            }
            for (int i = 0; i < 2; i++) {
                String s = Parse.readSmall(ZONE_M[i], 32);
                if (s != null) max[i] = Parse.orZero(Parse.parseU64(s));
            }
            int fd = Parse.openRead(ZONE_E[0]);
            if (fd >= 0) {
                if (Parse.preadAll(fd, 32) != null) {
                    fds[0] = fd;
                    fds[1] = Parse.openRead(ZONE_E[1]);
                    mode = DIRECT;
                    return;
                }
                Parse.close(fd);
            }
            spawnHelper();
        }

        /** Directory of the running vitals-java (the jar's directory), or null. */
        private static String selfDir() {
            try {
                var src = CollectLinux.class.getProtectionDomain().getCodeSource();
                if (src == null) return null;
                java.nio.file.Path p = java.nio.file.Path.of(src.getLocation().toURI());
                java.nio.file.Path d = p.getParent();
                return d == null ? null : Sys.fromJavaName(d.toString());
            } catch (Exception | Error e) {
                return null;
            }
        }

        private void spawnHelper() {
            // Zig looks next to its own executable; for the JVM that is the
            // directory of vitals-java.jar (bin/java would never hold it)
            String dir = selfDir();
            String[] paths = {dir == null ? null : dir + "/vitals-rapl", "/usr/local/bin/vitals-rapl"};
            for (String p : paths) {
                if (p == null || p.length() >= 1023) continue;
                if (!Parse.access(p, 1)) continue; // X_OK
                if (tryHelper(p)) return;
            }
            problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)";
        }

        private boolean tryHelper(String path) {
            int[] pin = Posix.pipe();
            if (pin == null) return false;
            int[] pout = Posix.pipe();
            if (pout == null) {
                Parse.close(pin[0]);
                Parse.close(pin[1]);
                return false;
            }
            int p = Posix.spawn(path, pin[0], pout[1]);
            if (p < 0) {
                for (int fd : new int[] {pin[0], pin[1], pout[0], pout[1]}) Parse.close(fd);
                return false;
            }
            Parse.close(pin[0]);
            Parse.close(pout[1]);
            pid = p;
            to = pin[1];
            from = pout[0];
            String first = readLine();
            if (first == null || Parse.parseU64(first) == null) {
                stopHelper();
                return false;
            }
            // probe the extended request; a legacy helper answers with one number
            String resp = request();
            if (resp == null) {
                stopHelper();
                return false;
            }
            Parse.Tok f = Parse.fields(resp);
            int count = 0;
            while (f.next() != null) count++;
            legacy = count < 4;
            mode = HELPER;
            return true;
        }

        private String readLine() {
            byte[] buf = new byte[128];
            int n = 0;
            while (n < buf.length) {
                if (Posix.pollIn(from, 500) <= 0) return null;
                int k = Posix.read(from, buf, n, buf.length - n);
                if (k <= 0) return null;
                n += k;
                for (int i = 0; i < n; i++) {
                    if (buf[i] == '\n') return Sys.trim(Sys.str(buf, 0, i), " \r");
                }
            }
            return null;
        }

        private String request() {
            if (!Posix.writeAll(to, "z\n")) return null;
            return readLine();
        }

        private void stopHelper() {
            if (to >= 0) Parse.close(to);
            if (from >= 0) Parse.close(from);
            to = -1;
            from = -1;
            if (pid > 0) {
                Posix.kill(pid, 15);
                Posix.waitpid(pid);
            }
            pid = -1;
            mode = NONE;
        }

        public void deinit() {
            if (mode == HELPER) stopHelper();
            for (int fd : fds) if (fd >= 0) Parse.close(fd);
        }

        /** Current (pkg, core) energy counters in microjoules; null entries when absent. */
        private Long[] read() {
            Long[] out = {null, null};
            switch (mode) {
                case DIRECT -> {
                    for (int i = 0; i < 2; i++) {
                        if (fds[i] < 0) continue;
                        String s = Parse.preadAll(fds[i], 32);
                        if (s == null) continue;
                        out[i] = Parse.parseU64(Sys.trim(s, " \n"));
                    }
                }
                case HELPER -> {
                    String resp = request();
                    if (resp == null) {
                        stopHelper();
                        problem = "vitals-rapl helper stopped answering";
                        return out;
                    }
                    out = parseHelperReply(resp, legacy, max);
                }
                default -> {}
            }
            return out;
        }

        /** "&lt;pkg_uj&gt; &lt;core_uj&gt; &lt;pkg_max&gt; &lt;core_max&gt;" ("-" if absent; a legacy helper sends only pkg). */
        static Long[] parseHelperReply(String resp, boolean legacy, long[] max) {
            Parse.Tok f = Parse.fields(resp);
            String t = f.next();
            Long[] out = {Parse.parseU64(t == null ? "-" : t), null};
            if (legacy) return out;
            t = f.next();
            out[1] = Parse.parseU64(t == null ? "-" : t);
            for (int i = 0; i < 2; i++) {
                t = f.next();
                Long v = Parse.parseU64(t == null ? "-" : t);
                if (max[i] == 0) max[i] = v == null ? 0 : v;
            }
            return out;
        }

        /** Watts for (pkg, core) since the previous call; NaN when unknown. */
        public double[] watts(long nowNs) {
            Long[] e = read();
            double[] out = {Double.NaN, Double.NaN};
            double dt = Parse.u2d(nowNs - prevNs) / 1e9;
            for (int i = 0; i < 2; i++) {
                if (e[i] != null && hasPrev[i] && dt > 0.05) {
                    long d = Parse.wrapDelta(e[i], prev[i], max[i]);
                    out[i] = Parse.u2d(d) / 1e6 / dt;
                }
                hasPrev[i] = e[i] != null;
                prev[i] = e[i] == null ? 0 : e[i];
            }
            prevNs = nowNs;
            return out;
        }
    }

    /** posix_spawn, pipes and poll through FFM (Linux). */
    static final class Posix {
        private static final MethodHandle PIPE2 = Native.fn("pipe2", FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT));
        private static final MethodHandle FA_INIT = Native.fn("posix_spawn_file_actions_init", FunctionDescriptor.of(JAVA_INT, ADDRESS));
        private static final MethodHandle FA_DESTROY = Native.fn("posix_spawn_file_actions_destroy", FunctionDescriptor.of(JAVA_INT, ADDRESS));
        private static final MethodHandle FA_DUP2 = Native.fn("posix_spawn_file_actions_adddup2", FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT, JAVA_INT));
        private static final MethodHandle FA_OPEN = Native.fn("posix_spawn_file_actions_addopen", FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_INT, ADDRESS, JAVA_INT, JAVA_INT));
        private static final MethodHandle SPAWN = Native.fn("posix_spawn", FunctionDescriptor.of(JAVA_INT, ADDRESS, ADDRESS, ADDRESS, ADDRESS, ADDRESS, ADDRESS));
        private static final MethodHandle POLL = Native.fn("poll", FunctionDescriptor.of(JAVA_INT, ADDRESS, JAVA_LONG, JAVA_INT));
        private static final MethodHandle READ = Native.fn("read", FunctionDescriptor.of(JAVA_LONG, JAVA_INT, ADDRESS, JAVA_LONG));
        private static final MethodHandle WRITE = Native.fn("write", FunctionDescriptor.of(JAVA_LONG, JAVA_INT, ADDRESS, JAVA_LONG));
        private static final MethodHandle KILL = Native.fn("kill", FunctionDescriptor.of(JAVA_INT, JAVA_INT, JAVA_INT));
        private static final MethodHandle WAITPID = Native.fn("waitpid", FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS, JAVA_INT));
        private static final MemorySegment IO = Arena.global().allocate(256, 8);

        static int[] pipe() {
            try (Arena a = Arena.ofConfined()) {
                MemorySegment p = a.allocate(8, 4);
                if ((int) PIPE2.invokeExact(p, Native.O_CLOEXEC) != 0) return null;
                return new int[] {p.get(JAVA_INT, 0), p.get(JAVA_INT, 4)};
            } catch (Throwable t) {
                return null;
            }
        }

        /** Spawn `path` (no args, empty environment) with stdin=in, stdout=out, stderr=/dev/null. */
        static int spawn(String path, int in, int out) {
            if (SPAWN == null) return -1;
            try (Arena a = Arena.ofConfined()) {
                MemorySegment fa = a.allocate(512, 16);
                if ((int) FA_INIT.invokeExact(fa) != 0) return -1;
                try {
                    int r = (int) FA_DUP2.invokeExact(fa, in, 0);
                    r |= (int) FA_DUP2.invokeExact(fa, out, 1);
                    r |= (int) FA_OPEN.invokeExact(fa, 2, Native.cstr(a, "/dev/null"), Native.O_WRONLY, 0);
                    if (r != 0) return -1;
                    MemorySegment p = Native.cstr(a, path);
                    MemorySegment argv = a.allocate(ADDRESS, 2);
                    argv.setAtIndex(ADDRESS, 0, p);
                    argv.setAtIndex(ADDRESS, 1, MemorySegment.NULL);
                    MemorySegment envp = a.allocate(ADDRESS, 1);
                    envp.setAtIndex(ADDRESS, 0, MemorySegment.NULL);
                    MemorySegment pid = a.allocate(4, 4);
                    if ((int) SPAWN.invokeExact(pid, p, fa, MemorySegment.NULL, argv, envp) != 0) return -1;
                    return pid.get(JAVA_INT, 0);
                } finally {
                    int ignored = (int) FA_DESTROY.invokeExact(fa);
                }
            } catch (Throwable t) {
                return -1;
            }
        }

        static int pollIn(int fd, int ms) {
            try {
                MemorySegment p = IO.asSlice(0, 8);
                p.set(JAVA_INT, 0, fd);
                p.set(JAVA_SHORT, 4, (short) 1); // POLLIN
                p.set(JAVA_SHORT, 6, (short) 0);
                return (int) POLL.invokeExact(p, 1L, ms);
            } catch (Throwable t) {
                return -1;
            }
        }

        static int read(int fd, byte[] buf, int off, int len) {
            try {
                MemorySegment b = IO.asSlice(8, 128);
                long r = (long) READ.invokeExact(fd, b, (long) Math.min(len, 128));
                if (r > 0) MemorySegment.copy(b, JAVA_BYTE, 0, buf, off, (int) r);
                return (int) r;
            } catch (Throwable t) {
                return -1;
            }
        }

        static boolean writeAll(int fd, String s) {
            try {
                MemorySegment b = IO.asSlice(136, 64);
                int n = s.length();
                for (int i = 0; i < n; i++) b.set(JAVA_BYTE, i, (byte) s.charAt(i));
                int off = 0;
                while (off < n) {
                    long r = (long) WRITE.invokeExact(fd, b.asSlice(off), (long) (n - off));
                    if (r < 0) return false;
                    off += (int) r;
                }
                return true;
            } catch (Throwable t) {
                return false;
            }
        }

        static void kill(int pid, int sig) {
            try {
                int ignored = (int) KILL.invokeExact(pid, sig);
            } catch (Throwable t) { /* ignore */ }
        }

        static void waitpid(int pid) {
            try (Arena a = Arena.ofConfined()) {
                int ignored = (int) WAITPID.invokeExact(pid, a.allocate(4, 4), 0);
            } catch (Throwable t) { /* ignore */ }
        }
    }

    // ================================================================ collector state

    final Series.Registry reg;
    private int bufCap = 256 * 1024;
    private long[][] coresPrev = new long[MAX_CORES][Parse.TICKS];
    private long[][] coresCur = new long[MAX_CORES][Parse.TICKS];
    int ncores = 0;
    private long[] totalPrev = null;
    private long forksPrev;
    private boolean hasForksPrev;
    private long prevNs = 0;
    private int fdStat = -1, fdLoad = -1, fdMem = -1, fdVm = -1, fdDisk = -1, fdNet = -1;
    private final int[] fdPsi = {-1, -1, -1};
    private final long[][] psiPrev = new long[3][2];
    private final boolean[][] psiHas = new boolean[3][2];
    private Parse.VmStat vmPrev = null;
    private int fdArc = -1;
    private Parse.Arc arcPrev = null;
    private final int[] zram = {-1, -1, -1, -1, -1, -1, -1, -1};
    private int nzram = 0;
    final DiskState[] disks = new DiskState[MAX_ITEMS];
    int ndisks = 0;
    final NetState[] nets = new NetState[MAX_ITEMS];
    int nnets = 0;
    final TempState[] temps = new TempState[MAX_ITEMS];
    int ntemps = 0;
    final AmdState[] amd = new AmdState[4];
    int namd = 0;
    /** NVML (Zig's col.nv), null without a usable NVIDIA GPU. */
    Nvml nv = null;
    private final int[][] nvIds = new int[Nvml.MAX_DEVS][12];
    /** held slow fields per GPU: limit_w, fan, pstate (NaN = null) */
    private final double[][] nvSlow = new double[Nvml.MAX_DEVS][3];
    private long lastSlowDev = 0;
    private long nvPaged = 0;
    final Rapl rapl = new Rapl();
    private long lastScan = 0;
    private long lastSlow = 0;
    final Fs fs = new Fs();
    String cpuName = "";
    Long bootTime = null;
    private final int[] freqFds = new int[MAX_CORES];
    private int nfreq = 0;
    private int fdCpuinfo = -1;
    private double mhzLast = Double.NaN;
    private long lastMedium = 0;
    private final int[] ctFds = new int[MAX_CORETEMPS];
    private int nct = 0;
    private final long[] ctLast = new long[MAX_CORETEMPS];
    private final boolean[] ctHas = new boolean[MAX_CORETEMPS];
    private final short[] ctOfCpu = new short[MAX_CORES];
    private final int[] ctIds = new int[MAX_CORES];
    private boolean ctScanned = false;
    private final Collector.Shared shared = new Collector.Shared();
    /** every hwmon reading: the sensors panel (on demand), t.board and fan.N */
    final Sensors.Hwmon hw = new Sensors.Hwmon();
    private int boardId = -1;
    private final int[] fanIds = new int[16];
    private final int[] fanItems = new int[16];
    int nfans = 0;
    private int battId = -1;
    static final int BATT_BUF = 2048;

    // fixed ids
    private int idCpu, idUsr, idSys, idIow, idNice, idLoad1, idLoad5, idLoad15, idMhz = -1, idRun, idBlk, idForks;
    private final int[] idPsi = new int[6];
    private int idMtotal, idMavail, idMused, idMcache, idMfree, idMwired, idMapp, idSwused, idSwtotal, idSwin, idSwout, idMajflt;
    private int idZorig, idZmem, idArc, idArchit, idPkg = -1, idCore = -1, idProcs;
    private final int[] idAg = new int[3];
    private final int[] coreIds = new int[MAX_CORES];

    private CollectLinux(Series.Registry reg) {
        this.reg = reg;
        java.util.Arrays.fill(freqFds, -1);
        java.util.Arrays.fill(ctFds, -1);
        java.util.Arrays.fill(ctOfCpu, (short) -1);
        for (double[] x : nvSlow) java.util.Arrays.fill(x, Double.NaN);
    }

    public static Collector create(Series.Registry reg) {
        CollectLinux l = new CollectLinux(reg);
        l.init();
        return l;
    }

    /** The NVML handle (Zig's col.nv) for the jobs tracker; null without a GPU. */
    public Nvml nvml() {
        return nv;
    }

    private void init() {
        fdStat = Parse.openRead("/proc/stat");
        fdLoad = Parse.openRead("/proc/loadavg");
        fdMem = Parse.openRead("/proc/meminfo");
        fdVm = Parse.openRead("/proc/vmstat");
        fdDisk = Parse.openRead("/proc/diskstats");
        fdNet = Parse.openRead("/proc/net/dev");
        fdPsi[0] = Parse.openRead("/proc/pressure/cpu");
        fdPsi[1] = Parse.openRead("/proc/pressure/memory");
        fdPsi[2] = Parse.openRead("/proc/pressure/io");
        fdArc = Parse.openRead("/proc/spl/kstat/zfs/arcstats");
        registerFixed();
        readCpuName();
        openFreq();
        nv = Nvml.load();
        if (nv != null) {
            nv.read(0, true);
            nvPaged = Nvml.pageOutInitMemory();
            String[] names = {"u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps"};
            int[] scales = {1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1};
            for (int i = 0; i < nv.n; i++) {
                for (int k = 0; k < names.length; k++) nvIds[i][k] = reg.addFmt(scales[k], "g" + i + "." + names[k]);
            }
        }
        rapl.init();
        if (rapl.mode != Rapl.NONE) {
            idPkg = reg.add("p.pkg", 10);
            idCore = reg.add("p.core", 10);
        }
        rescan();
        lastScan = Sys.monoNs();
    }

    @Override
    public void close() {
        rapl.deinit();
        hw.deinit();
        if (nv != null) {
            nv.close();
            nv = null;
        }
    }

    private void registerFixed() {
        Series.Registry r = reg;
        idCpu = r.add("cpu", 10);
        idUsr = r.add("cpu.usr", 1);
        idSys = r.add("cpu.sys", 1);
        idIow = r.add("cpu.iow", 1);
        idNice = r.add("cpu.nice", 1);
        idLoad1 = r.add("load1", 100);
        idLoad5 = r.add("load5", 100);
        idLoad15 = r.add("load15", 100);
        idRun = r.add("procs.run", 1);
        idBlk = r.add("procs.blk", 1);
        idForks = r.add("forks", 1);
        String[] pn = {"psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"};
        for (int i = 0; i < pn.length; i++) idPsi[i] = r.add(pn[i], 1);
        idMtotal = r.add("mem.total", 1);
        idMavail = r.add("mem.avail", 1);
        idMused = r.add("mem.used", 1);
        idMcache = r.add("mem.cache", 1);
        idMfree = r.add("mem.free", 1);
        idMwired = r.add("mem.wired", 1);
        idMapp = r.add("mem.app", 1);
        idSwused = r.add("swap.used", 1);
        idSwtotal = r.add("swap.total", 1);
        idSwin = r.add("swap.in", 1);
        idSwout = r.add("swap.out", 1);
        idMajflt = r.add("majflt", 1);
        idProcs = r.add("procs", 1);
        idAg[0] = r.add("ag.claude", 1);
        idAg[1] = r.add("ag.codex", 1);
        idAg[2] = r.add("ag.node", 1);
        if (fdArc >= 0) {
            idArc = r.add("arc.size", 1);
            idArchit = r.add("arc.hit", 1);
        }
    }

    private void openFreq() {
        for (int i = 0; i < MAX_CORES; i++) {
            int fd = Parse.openRead("/sys/devices/system/cpu/cpu" + i + "/cpufreq/scaling_cur_freq");
            if (fd < 0) break;
            freqFds[i] = fd;
            nfreq++;
        }
        if (nfreq == 0) {
            fdCpuinfo = Parse.openRead("/proc/cpuinfo");
            if (fdCpuinfo < 0) return;
        }
        idMhz = reg.add("cpu.mhz", 1);
    }

    private double readMhz() {
        if (nfreq > 0) {
            double sum = 0;
            int n = 0;
            for (int i = 0; i < nfreq; i++) {
                long v = readNum(freqFds[i]);
                if (v == NO_NUM) continue;
                sum += Parse.u2d(v);
                n++;
            }
            return n > 0 ? sum / n / 1000 : Double.NaN;
        }
        String text = readFd(fdCpuinfo);
        if (text == null) return Double.NaN;
        return Parse.parseCpuinfoMhz(text);
    }

    /** Map coretemp "Core K" inputs of package P to the logical CPUs of (P, K). */
    private void scanCoreTemps(String hw) {
        long pkg = 0;
        String target = Parse.readlink("/sys/class/hwmon/" + hw + "/device", 128);
        if (target != null) {
            String base = target.substring(target.lastIndexOf('/') + 1);
            int dot = base.lastIndexOf('.');
            if (dot >= 0) {
                Long p = Sys.parseInt(base.substring(dot + 1), 0, 0xffffffffL);
                pkg = p == null ? 0 : p;
            }
        }
        for (int k = 1; k < 256; k++) {
            String label = Parse.readSmall("/sys/class/hwmon/" + hw + "/temp" + k + "_label", 32);
            if (label == null) {
                if (k > 2) break;
                continue;
            }
            long core = Parse.coreLabel(label);
            if (core < 0) continue;
            if (nct == MAX_CORETEMPS) return;
            int fd = Parse.openRead("/sys/class/hwmon/" + hw + "/temp" + k + "_input");
            if (fd < 0) continue;
            int slot = nct;
            ctFds[slot] = fd;
            nct++;
            for (int cpu = 0; cpu < MAX_CORES; cpu++) {
                long[] topo = Parse.readCpuTopo("/sys/devices/system/cpu", cpu);
                if (topo == null) break;
                if (topo[0] != core || topo[1] != pkg) continue;
                ctOfCpu[cpu] = (short) slot;
                ctIds[cpu] = reg.addFmt(1, "t.c." + cpu);
            }
        }
    }

    private void readCpuName() {
        int fd = Parse.openRead("/proc/stat");
        if (fd >= 0) {
            // btime comes after the per-CPU and intr lines: read it whole
            String text = readFd(fd);
            if (text != null) bootTime = Parse.parseBtime(text);
            Parse.close(fd);
        }
        fd = Parse.openRead("/proc/cpuinfo");
        if (fd < 0) return;
        try {
            String text = Parse.preadAll(fd, 16384);
            if (text == null) return;
            Parse.Lines it = Parse.lines(text);
            String line;
            while ((line = it.next()) != null) {
                if (!line.startsWith("model name")) continue;
                int colon = line.indexOf(':');
                if (colon < 0) continue;
                cpuName = nameSet(cleanCpuName(Sys.trim(line.substring(colon + 1), " "), 48));
                return;
            }
            cpuName = "CPU";
        } finally {
            Parse.close(fd);
        }
    }

    // ================================================================ discovery

    private void rescan() {
        scanDisks();
        scanNets();
        scanTemps();
        ctScanned = true; // coretemp inputs are fixed; map them once
        scanZram();
        scanAmd();
        scanSensors();
    }

    /** Board temperatures and chassis fans become series (t.board, fan.N); a battery gives batt.w. */
    private void scanSensors() {
        hw.scan();
        hw.scanNs = Sys.monoNs();
        nfans = 0;
        for (int i = 0; i < hw.items.size(); i++) {
            Sensors.Item it = hw.items.get(i);
            if (it.board && boardId < 0) {
                try {
                    boardId = reg.add("t.board", 1);
                } catch (VErr e) { /* ignore */ }
            }
            if (it.kind == Sensors.FAN && it.group.equals("fans") && nfans < fanIds.length) {
                try {
                    fanIds[nfans] = reg.addFmt(1, "fan." + nfans);
                } catch (VErr e) {
                    continue;
                }
                fanItems[nfans] = i;
                nfans++;
            }
        }
        if (battId < 0 && Sensors.linuxBattery(BATT_BUF) != null) battId = reg.add("batt.w", 10);
    }

    @Override
    public void sensorList(Codec.Buf out, Series.Sample s) {
        hw.refreshAll(Sys.monoNs());
        hw.write(out);
        if (rapl.mode != Rapl.NONE) {
            Sensors.writeRow(out, "cpu", "CPU package", "W", sval(reg, s, idPkg), Double.NaN);
            Sensors.writeRow(out, "cpu", "CPU cores", "W", sval(reg, s, idCore), Double.NaN);
        }
        if (nv != null) {
            for (int i = 0; i < nv.n; i++) {
                int[] ids = nvIds[i];
                String name = nv.devName(i);
                Sensors.writeRow(out, "gpu", name + " temperature", "C", sval(reg, s, ids[6]), Double.NaN);
                Sensors.writeRow(out, "gpu", name + " fan", "%", sval(reg, s, ids[10]), 100);
                Sensors.writeRow(out, "gpu", name + " power", "W", sval(reg, s, ids[4]), sval(reg, s, ids[5]));
            }
        }
        for (int i = 0; i < namd; i++) {
            AmdState a = amd[i];
            if (!a.apu) continue;
            Sensors.writeRow(out, "power", "APU package", "W", sval(reg, s, a.ids[5]), Double.NaN);
            Sensors.writeRow(out, "power", "APU CPU", "W", sval(reg, s, a.ids[6]), Double.NaN);
            Sensors.writeRow(out, "power", "APU SoC", "W", sval(reg, s, a.ids[7]), Double.NaN);
            Sensors.writeRow(out, "power", "APU GFX", "W", sval(reg, s, a.ids[8]), Double.NaN);
        }
        Sensors.Battery b = Sensors.linuxBattery(BATT_BUF);
        if (b != null) b.write(out);
    }

    private static final String[] DISK_SKIP = {"loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"};

    private void scanDisks() {
        List<String> names = Sys.listDir("/sys/block");
        if (names == null) return;
        for (int i = 0; i < ndisks; i++) disks[i].seen = false;
        for (String name : names) {
            boolean bad = false;
            for (String p : DISK_SKIP) if (name.startsWith(p)) bad = true;
            if (bad || !nameFits(name)) continue;
            if (("/sys/block/" + name + "/device").length() >= 256) continue;
            if (!Parse.exists("/sys/block/" + name + "/device")) continue;
            DiskState d = findDisk(name);
            if (d == null) {
                if (ndisks == MAX_ITEMS) continue;
                d = new DiskState();
                d.name = nameSet(name);
                d.r = reg.addFmt(1, "d." + name + ".r");
                d.w = reg.addFmt(1, "d." + name + ".w");
                d.u = reg.addFmt(1, "d." + name + ".u");
                disks[ndisks++] = d;
            }
            d.seen = true;
        }
    }

    private DiskState findDisk(String name) {
        for (int i = 0; i < ndisks; i++) if (disks[i].name.equals(name)) return disks[i];
        return null;
    }

    private void scanNets() {
        List<String> names = Sys.listDir("/sys/class/net");
        if (names == null) return;
        for (int i = 0; i < nnets; i++) nets[i].seen = false;
        for (String name : names) {
            if (!nameFits(name)) continue;
            String kind;
            if (name.startsWith("tailscale")) kind = "tailscale";
            else if (name.startsWith("wg")) kind = "vpn";
            else {
                if (("/sys/class/net/" + name + "/phy80211").length() >= 256) continue;
                if (!Parse.exists("/sys/class/net/" + name + "/device")) continue;
                boolean wireless = Parse.exists("/sys/class/net/" + name + "/wireless") || Parse.exists("/sys/class/net/" + name + "/phy80211");
                kind = wireless ? "wifi" : "ether";
            }
            NetState n = findNet(name);
            if (n == null) {
                if (nnets == MAX_ITEMS) continue;
                n = new NetState();
                n.name = nameSet(name);
                n.kind = kind;
                n.rx = reg.addFmt(1, "n." + name + ".rx");
                n.tx = reg.addFmt(1, "n." + name + ".tx");
                n.rxt = reg.addFmt(1, "n." + name + ".rxtot");
                n.txt = reg.addFmt(1, "n." + name + ".txtot");
                nets[nnets++] = n;
            }
            n.seen = true;
        }
    }

    private NetState findNet(String name) {
        for (int i = 0; i < nnets; i++) if (nets[i].name.equals(name)) return nets[i];
        return null;
    }

    private void addTemp(String name, String path) {
        if (!nameFits(name)) return;
        for (int i = 0; i < ntemps; i++) if (temps[i].name.equals(name)) return;
        if (ntemps == MAX_ITEMS) return;
        int fd = Parse.openRead(path);
        if (fd < 0) return;
        TempState t = new TempState();
        t.fd = fd;
        t.name = nameSet(name);
        temps[ntemps] = t;
        t.id = reg.addFmt(1, "t." + name);
        ntemps++;
    }

    private void scanTemps() {
        List<String> hws = Sys.listDir("/sys/class/hwmon");
        if (hws == null) return;
        int nvmeN = 0;
        for (String h : hws) {
            String name = Parse.readSmall("/sys/class/hwmon/" + h + "/name", 64);
            if (name == null) continue;
            String in = "/sys/class/hwmon/" + h + "/temp1_input";
            if (in.length() >= 256) continue;
            if (name.equals("k10temp") || name.equals("zenpower")) {
                addTemp("cpu", in);
            } else if (name.equals("coretemp")) {
                addTemp("cpu", in);
                if (!ctScanned) scanCoreTemps(h);
            } else if (name.equals("nvme")) {
                String devName = "";
                String target = Parse.readlink("/sys/class/hwmon/" + h + "/device", 256);
                if (target != null) devName = target.substring(target.lastIndexOf('/') + 1);
                String key = devName.startsWith("nvme") ? devName : "nvme" + nvmeN;
                nvmeN++;
                addTemp(key, in);
            } else if (name.equals("drivetemp")) {
                List<String> bl = Sys.listDir("/sys/class/hwmon/" + h + "/device/block");
                if (bl == null || bl.isEmpty()) continue;
                String disk = bl.get(0);
                if (disk.length() > 48) continue;
                addTemp(disk, in);
            }
        }
    }

    private void scanZram() {
        if (nzram > 0) return;
        List<String> names = Sys.listDir("/sys/block");
        if (names == null) return;
        for (String name : names) {
            if (!name.startsWith("zram") || nzram == zram.length) continue;
            int fd = Parse.openRead("/sys/block/" + name + "/mm_stat");
            if (fd < 0) continue;
            zram[nzram++] = fd;
        }
        if (nzram > 0) {
            idZorig = reg.add("zram.orig", 1);
            idZmem = reg.add("zram.mem", 1);
        }
    }

    private void scanAmd() {
        if (namd > 0) return;
        List<String> cards = Sys.listDir("/sys/class/drm");
        if (cards == null) return;
        for (String card : cards) {
            if (!card.startsWith("card") || card.indexOf('-') >= 0) continue;
            if (namd == amd.length) break;
            String vendor = Parse.readSmall("/sys/class/drm/" + card + "/device/vendor", 64);
            if (vendor == null || !vendor.equals("0x1002")) continue;
            String dev = "/sys/class/drm/" + card + "/device";
            if (dev.length() > 128) continue;
            AmdState a = new AmdState();
            a.dev = dev;
            a.busy = Parse.openRead(dev + "/gpu_busy_percent");
            a.vram = Parse.openRead(dev + "/mem_info_vram_used");
            a.gtt = Parse.openRead(dev + "/mem_info_gtt_used");
            a.metrics = Parse.openRead(dev + "/gpu_metrics");
            String s = Parse.readSmall(dev + "/mem_info_vram_total", 64);
            if (s != null) a.vramTotal = Parse.orZero(Parse.parseU64(s));
            s = Parse.readSmall(dev + "/mem_info_gtt_total", 64);
            if (s != null) a.gttTotal = Parse.orZero(Parse.parseU64(s));
            a.apu = Long.compareUnsigned(a.vramTotal, 2L << 30) <= 0;
            // hwmon power + temp
            String hdir = dev + "/hwmon";
            List<String> hl = Sys.listDir(hdir);
            if (hl != null && !hl.isEmpty()) {
                String h = hl.get(0);
                a.power = Parse.openRead(hdir + "/" + h + "/power1_average");
                if (a.power < 0) a.power = Parse.openRead(hdir + "/" + h + "/power1_input");
                a.temp = Parse.openRead(hdir + "/" + h + "/temp1_input");
            }
            int i = namd;
            String[] names = {"u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"};
            for (int k = 0; k < names.length; k++) {
                if (names[k].isEmpty()) continue;
                a.ids[k] = reg.addFmt(k == 5 ? 10 : 1, "a" + i + "." + names[k]);
            }
            if (a.apu) {
                a.ids[5] = reg.add("p.apu", 10);
                a.ids[6] = reg.add("p.apu.cpu", 10);
                a.ids[7] = reg.add("p.apu.soc", 10);
                a.ids[8] = reg.add("p.apu.gfx", 10);
            }
            amd[namd++] = a;
        }
    }

    // ================================================================ sampling

    /** Read a whole /proc or /sys file; the buffer grows (up to 64 MiB) rather than cutting it. */
    private String readFd(int fd) {
        if (fd < 0) return null;
        while (true) {
            int n = Parse.preadAllInto(fd, bufCap);
            if (n < 0) return null;
            if (n < bufCap || bufCap >= (64 << 20)) return Sys.str(Parse.scratchBytes(), 0, n);
            bufCap *= 2;
        }
    }

    static final long NO_NUM = Long.MIN_VALUE + 1;

    /** u64 from a small file, or NO_NUM. */
    private static long readNum(int fd) {
        if (fd < 0) return NO_NUM;
        String s = Parse.preadAll(fd, 64);
        if (s == null) return NO_NUM;
        Long v = Parse.parseU64(Sys.trim(s, " \n"));
        return v == null ? NO_NUM : v;
    }

    /** i64 from a small file, or null. */
    private static Long readSigned(int fd) {
        if (fd < 0) return null;
        String s = Parse.preadAll(fd, 64);
        if (s == null) return null;
        return Parse.parseI64(s);
    }

    private static long milli(long v) {
        return Math.floorDiv(Sys.satAdd(v, 500), 1000);
    }

    private long pt;

    private void mark(int slot) {
        if (!profile) return;
        long t = Sys.monoNs();
        profNs[slot] += t - pt;
        pt = t;
    }

    @Override
    public void sample(Series.Sample s) {
        long nowNs = Sys.monoNs();
        pt = nowNs;
        if (nowNs - lastScan >= RESCAN_NS) {
            try {
                rescan();
            } catch (VErr e) { /* ignore */ }
            lastScan = nowNs;
        }
        boolean havePrev = prevNs != 0;
        double dt = havePrev ? (double) (nowNs - prevNs) / 1e9 : 0;
        shared.dtS = dt;
        // a failed /proc/stat read must not leave the last busy figure to be
        // counted again in job energy
        shared.busyUs = 0;

        // CPU
        String text = readFd(fdStat);
        if (text != null) {
            Parse.Stat st = Parse.parseStat(text, coresCur);
            if (st.ncores != ncores) {
                for (int i = ncores; i < st.ncores; i++) coreIds[i] = reg.addFmt(1, "c." + i);
            }
            if (totalPrev != null) {
                Parse.CpuSplit sp = Parse.cpuSplit(totalPrev, st.total);
                if (sp != null) {
                    s.setF(idCpu, 10, sp.busy());
                    s.setF(idUsr, 1, sp.usr());
                    s.setF(idSys, 1, sp.sys());
                    s.setF(idIow, 1, sp.iow());
                    s.setF(idNice, 1, sp.nice());
                    double busyTicks = 0;
                    for (int k = 0; k < 8; k++) {
                        if (k == 3 || k == 4) continue;
                        busyTicks += Parse.u2d(Parse.satSubU(st.total[k], totalPrev[k]));
                    }
                    shared.busyUs = busyTicks * (1e6 / (double) USER_HZ);
                }
            }
            if (st.ncores == ncores) {
                for (int i = 0; i < st.ncores; i++) {
                    double b = Parse.cpuBusy(coresPrev[i], coresCur[i]);
                    if (!Double.isNaN(b)) s.setF(coreIds[i], 1, b);
                }
            }
            if (totalPrev == null) totalPrev = new long[Parse.TICKS];
            System.arraycopy(st.total, 0, totalPrev, 0, Parse.TICKS);
            ncores = st.ncores;
            long[][] t = coresPrev;
            coresPrev = coresCur;
            coresCur = t;
            s.set(idRun, Parse.toI64(st.procsRunning));
            s.set(idBlk, Parse.toI64(st.procsBlocked));
            if (hasForksPrev && dt > 0) s.setF(idForks, 1, Parse.sig(Parse.u2d(Parse.satSubU(st.forks, forksPrev)) / dt, 2));
            forksPrev = st.forks;
            hasForksPrev = true;
        }
        text = readFd(fdLoad);
        if (text != null) {
            double[] v = Parse.parseLoad(text);
            if (v != null) {
                s.setF(idLoad1, 100, v[0]);
                s.setF(idLoad5, 100, v[1]);
                s.setF(idLoad15, 100, v[2]);
            }
        }
        mark(5);

        // PSI: % of the interval stalled (exact, from the total= counters)
        for (int k = 0; k < 3; k++) {
            text = readFd(fdPsi[k]);
            if (text == null) continue;
            Parse.Pressure p = Parse.parsePressure(text);
            Long[] cur = {p.someUs, p.fullUs};
            for (int j = 0; j < 2; j++) {
                if (cur[j] != null && psiHas[k][j] && dt > 0) {
                    s.setF(idPsi[k * 2 + j], 1, Math.min(100, Parse.u2d(Parse.satSubU(cur[j], psiPrev[k][j])) / (dt * 1e4)));
                }
                psiHas[k][j] = cur[j] != null;
                psiPrev[k][j] = cur[j] == null ? 0 : cur[j];
            }
        }
        mark(6);

        // memory
        Parse.MemInfo meminfo = null;
        text = readFd(fdMem);
        if (text != null) {
            Parse.MemInfo m = Parse.parseMeminfo(text);
            meminfo = m;
            s.set(idMtotal, mib(m.total));
            s.set(idMavail, mib(m.available));
            s.set(idMused, mib(Parse.satSubU(m.total, m.available)));
            s.set(idMcache, mib(Parse.satAddU(Parse.satAddU(m.buffers, m.cached), m.sreclaimable)));
            s.set(idSwtotal, mib(m.swapTotal));
            s.set(idSwused, mib(Parse.satSubU(m.swapTotal, m.swapFree)));
            s.set(idMfree, mib(m.free));
            s.set(idMwired, mib(m.wired()));
        }
        text = readFd(fdVm);
        if (text != null) {
            Parse.VmStat v = Parse.parseVmstat(text);
            if (vmPrev != null && dt > 0) {
                s.setF(idSwin, 1, Parse.sig(Parse.u2d(Parse.satSubU(v.pswpin, vmPrev.pswpin)) / dt, 2));
                s.setF(idSwout, 1, Parse.sig(Parse.u2d(Parse.satSubU(v.pswpout, vmPrev.pswpout)) / dt, 2));
                s.setF(idMajflt, 1, Parse.sig(Parse.u2d(Parse.satSubU(v.pgmajfault, vmPrev.pgmajfault)) / dt, 2));
            }
            vmPrev = v;
        }
        long zramKb = 0;
        if (nzram > 0) {
            long orig = 0, used = 0;
            for (int i = 0; i < nzram; i++) {
                String zt = readFd(zram[i]);
                if (zt == null) continue;
                long[] mm = Parse.parseMmStat(zt);
                if (mm == null) continue;
                orig = Parse.satAddU(orig, mm[0]);
                used = Parse.satAddU(used, mm[2]);
            }
            s.set(idZorig, orig >>> 20);
            s.set(idZmem, used >>> 20);
            zramKb = used >>> 10;
        }
        // app = used - wired - compressed (zram), as macOS splits it
        if (meminfo != null) {
            long a = Parse.satSubU(Parse.satSubU(Parse.satSubU(meminfo.total, meminfo.available), meminfo.wired()), zramKb);
            s.set(idMapp, Long.divideUnsigned(Parse.satAddU(a, 512), 1024));
        }
        if (fdArc >= 0) {
            text = readFd(fdArc);
            if (text != null) {
                Parse.Arc a = Parse.parseArcstats(text);
                s.set(idArc, a.size >>> 20);
                if (arcPrev != null) {
                    long h = Parse.satSubU(a.hits, arcPrev.hits);
                    long m = Parse.satSubU(a.misses, arcPrev.misses);
                    long hm = Parse.satAddU(h, m);
                    if (hm != 0) s.setF(idArchit, 1, 100 * Parse.u2d(h) / Parse.u2d(hm));
                }
                arcPrev = a;
            }
        }
        mark(7);

        // disks
        text = readFd(fdDisk);
        if (text != null) {
            Parse.DiskIter it = Parse.diskstats(text);
            Parse.Disk d;
            while ((d = it.next()) != null) {
                DiskState ds = findDisk(d.name());
                if (ds == null || !ds.seen) continue;
                long[] cur = {d.rdSectors(), d.wrSectors(), d.ioMs()};
                if (ds.prev != null && dt > 0) {
                    s.setF(ds.r, 1, Parse.sig(Parse.u2d(Parse.satSubU(cur[0], ds.prev[0])) * 0.5 / dt, 2));
                    s.setF(ds.w, 1, Parse.sig(Parse.u2d(Parse.satSubU(cur[1], ds.prev[1])) * 0.5 / dt, 2));
                    s.setF(ds.u, 1, Math.min(100, Parse.u2d(Parse.satSubU(cur[2], ds.prev[2])) / 10 / dt));
                }
                ds.prev = cur;
            }
        }
        // network
        text = readFd(fdNet);
        if (text != null) {
            Parse.NetIter it = Parse.netdev(text);
            Parse.Net n;
            while ((n = it.next()) != null) {
                NetState ns = findNet(n.name());
                if (ns == null || !ns.seen) continue;
                if (ns.prev != null && dt > 0 && Long.compareUnsigned(n.rx(), ns.prev[0]) >= 0 && Long.compareUnsigned(n.tx(), ns.prev[1]) >= 0) {
                    s.setF(ns.rx, 1, Parse.sig(Parse.u2d(n.rx() - ns.prev[0]) / 1024 / dt, 2));
                    s.setF(ns.tx, 1, Parse.sig(Parse.u2d(n.tx() - ns.prev[1]) / 1024 / dt, 2));
                }
                ns.prev = new long[] {n.rx(), n.tx()};
                s.set(ns.rxt, n.rx() >>> 20);
                s.set(ns.txt, n.tx() >>> 20);
            }
        }
        mark(8);

        // temperatures (millidegrees). Only the CPU sensor every sample: NVMe
        // and drive sensors issue device commands, so they refresh every 10 s.
        boolean slowTick = nowNs - lastSlowDev >= 10_000_000_000L;
        for (int i = 0; i < ntemps; i++) {
            TempState t = temps[i];
            if (slowTick || !t.hasLast || t.name.equals("cpu")) {
                Long v = readSigned(t.fd);
                if (v != null) {
                    t.last = milli(v);
                    t.hasLast = true;
                }
            }
            if (t.hasLast) s.set(t.id, t.last);
        }
        boolean mediumTick = nowNs - lastMedium >= MEDIUM_NS;
        if (mediumTick) {
            lastMedium = nowNs;
            for (int k = 0; k < nct; k++) {
                Long v = readSigned(ctFds[k]);
                ctHas[k] = v != null;
                ctLast[k] = v == null ? 0 : milli(v);
            }
            if (nfreq > 0 || fdCpuinfo >= 0) mhzLast = readMhz();
        }
        if (nct > 0) {
            int lim = Math.min(ncores, MAX_CORES);
            for (int cpu = 0; cpu < lim; cpu++) {
                int slot = ctOfCpu[cpu];
                if (slot < 0) continue;
                if (ctHas[slot]) s.set(ctIds[cpu], ctLast[slot]);
            }
        }
        if (!Double.isNaN(mhzLast)) s.setF(idMhz, 1, mhzLast);

        if (slowTick) hw.refreshStored(nowNs);
        if (boardId >= 0) {
            double v = hw.boardMax();
            if (!Double.isNaN(v)) s.set(boardId, (long) Sys.round(v));
        }
        for (int k = 0; k < nfans; k++) {
            double v = hw.valueAt(fanItems[k]);
            if (!Double.isNaN(v)) s.set(fanIds[k], (long) Sys.round(v));
        }
        if (battId >= 0) {
            Sensors.Battery b = Sensors.linuxBattery(BATT_BUF);
            if (b != null && !Double.isNaN(b.watts)) s.setF(battId, 10, b.watts);
        }
        mark(0);

        // RAPL
        if (rapl.mode != Rapl.NONE) {
            double[] w = rapl.watts(nowNs);
            if (!Double.isNaN(w[0])) s.setF(idPkg, 10, w[0]);
            if (!Double.isNaN(w[1])) s.setF(idCore, 10, w[1]);
            shared.pkgW = w[0];
        }
        mark(1);

        // NVIDIA
        if (nv != null) {
            for (int i = 0; i < nv.n; i++) {
                Nvml.Stats g = nv.read(i, slowTick);
                int[] ids = nvIds[i];
                // hold the slow fields between refreshes
                if (slowTick) {
                    nvSlow[i][0] = g.limitW;
                    nvSlow[i][1] = g.fan >= 0 ? (double) g.fan : Double.NaN;
                    nvSlow[i][2] = g.pstate != Long.MIN_VALUE ? (double) g.pstate : Double.NaN;
                } else {
                    g.limitW = nvSlow[i][0];
                    if (!Double.isNaN(nvSlow[i][1])) g.fan = (long) nvSlow[i][1];
                    if (!Double.isNaN(nvSlow[i][2])) g.pstate = (long) nvSlow[i][2];
                }
                if (g.util >= 0) s.set(ids[0], g.util);
                if (g.memUtil >= 0) s.set(ids[1], g.memUtil);
                if (g.memUsed != Long.MIN_VALUE) s.set(ids[2], g.memUsed >>> 20);
                if (g.memTotal != Long.MIN_VALUE) s.set(ids[3], g.memTotal >>> 20);
                double pw = g.powerW;
                if (!Double.isNaN(pw)) s.setF(ids[4], 10, pw);
                shared.gpuW[i] = pw;
                if (!Double.isNaN(g.limitW)) s.setF(ids[5], 1, g.limitW);
                if (g.temp >= 0) s.set(ids[6], g.temp);
                if (g.smMhz >= 0) s.set(ids[7], g.smMhz);
                if (g.memMhz >= 0) s.set(ids[8], g.memMhz);
                if (g.reasons != Long.MIN_VALUE) s.set(ids[9], g.reasons & 0x7fffffffL);
                if (g.fan >= 0) s.set(ids[10], g.fan);
                if (g.pstate != Long.MIN_VALUE) s.set(ids[11], g.pstate);
            }
        }
        mark(2);

        // AMD
        for (int i = 0; i < namd; i++) {
            AmdState a = amd[i];
            long v = readNum(a.busy);
            if (v != NO_NUM) s.set(a.ids[0], Parse.toI64(v));
            v = readNum(a.vram);
            if (v != NO_NUM) s.set(a.ids[1], v >>> 20);
            s.set(a.ids[2], a.vramTotal >>> 20);
            v = readNum(a.gtt);
            if (v != NO_NUM) s.set(a.ids[3], v >>> 20);
            s.set(a.ids[4], a.gttTotal >>> 20);
            Long tv = readSigned(a.temp);
            if (tv != null) s.set(a.ids[9], milli(tv));
            double pw = Double.NaN;
            v = readNum(a.power);
            if (v != NO_NUM) pw = Parse.u2d(v) / 1e6;
            if (a.apu && a.metrics >= 0) {
                int n = Parse.preadAllInto(a.metrics, 512);
                Parse.ApuSplit sp = n < 0 ? null : Parse.parseGpuMetricsV2(Parse.scratchBytes(), n);
                if (sp != null) {
                    if (!Double.isNaN(sp.socket())) pw = sp.socket();
                    s.setF(a.ids[6], 10, sp.cpu());
                    if (!Double.isNaN(sp.gfx())) {
                        s.setF(a.ids[8], 10, sp.gfx());
                        s.setF(a.ids[7], 10, Sensors.zmax(0, sp.soc() - sp.gfx()));
                    } else s.setF(a.ids[7], 10, sp.soc());
                }
            }
            if (!Double.isNaN(pw)) s.setF(a.ids[5], 10, pw);
        }
        mark(3);

        if (slowTick) lastSlowDev = nowNs;
        fs.sample(reg, s, nowNs);
        // sparse: process and agent counts
        if (nowNs - lastSlow >= SLOW_NS) {
            lastSlow = nowNs;
            scanProcs(s);
        }
        mark(4);
        prevNs = nowNs;
    }

    private static long mib(long kb) {
        return Long.divideUnsigned(Parse.satAddU(kb, 512), 1024);
    }

    private void scanProcs(Series.Sample s) {
        List<String> names = Sys.listDir("/proc");
        if (names == null) return;
        long total = 0;
        long[] ag = {0, 0, 0};
        for (String name : names) {
            if (name.isEmpty() || name.charAt(0) < '0' || name.charAt(0) > '9') continue;
            total++;
            if (name.length() > 50) continue;
            String comm = Parse.readSmall("/proc/" + name + "/comm", 32);
            if (comm == null) continue;
            Integer k = agentKind(comm);
            if (k != null) ag[k]++;
        }
        s.set(idProcs, total);
        for (int k = 0; k < 3; k++) s.set(idAg[k], ag[k]);
    }

    /** Host description for clients (key=value lines; see docs/PROTOCOL.md). */
    @Override
    public void info(Codec.Buf out) {
        out.str8("os=linux\n");
        fs.info(out);
        out.str8("cpu=" + cpuName + "\ncores=" + ncores + "\n");
        if (bootTime != null) out.str8("boot=" + bootTime + "\n");
        if (nv != null) for (int i = 0; i < nv.n; i++) out.str8("gpu.g" + i + "=" + nv.devName(i) + "\n");
        for (int i = 0; i < namd; i++) out.str8("gpu.a" + i + "=" + (amd[i].apu ? "Radeon (integrated)" : "Radeon") + "\n");
        List<String[]> addrs = null;
        for (int i = 0; i < nnets; i++) {
            NetState n = nets[i];
            out.str8("if." + n.name + "=" + n.kind + "\n");
            if (addrs == null) addrs = Sys.ipv4Addrs();
            for (String[] a : addrs) {
                if (a[0].equals(n.name)) {
                    out.str8("addr." + n.name + "=" + a[1] + "\n");
                    break;
                }
            }
        }
        if (!rapl.problem.isEmpty() && rapl.mode == Rapl.NONE) out.str8("note.rapl=" + rapl.problem + "\n");
        if (rapl.mode == Rapl.HELPER) out.str8(rapl.legacy ? "rapl=helper-legacy\n" : "rapl=helper\n");
        if (rapl.mode == Rapl.DIRECT) out.str8("rapl=direct\n");
        for (int k = 0; k < nfans; k++) {
            Sensors.Item it = hw.items.get(fanItems[k]);
            out.str8("fan." + k + "=" + it.labelStr() + "\n");
            if (!Double.isNaN(it.max)) out.str8("fan." + k + ".max=" + ZigFmt.fmt(it.max, 0) + "\n");
        }
        out.str8("sensors=1\n");
        if (nvPaged > 0) out.str8("nvml_paged_kib=" + (nvPaged / 1024) + "\n");
    }

    @Override
    public Collector.Shared shared() {
        return shared;
    }

    /** A sample value in real units, or NaN. */
    public static double sval(Series.Registry reg, Series.Sample s, int id) {
        if (id < 0 || id >= reg.count()) return Double.NaN;
        long v = s.get(id);
        if (v == Series.MISSING) return Double.NaN;
        return (double) v / (double) reg.get(id).scale();
    }

    /** Agent process classification from comm: 0 claude, 1 codex, 2 node; null otherwise. */
    public static Integer agentKind(String comm) {
        if (comm.equals("claude")) return 0;
        // Claude Code's native binary is named after its version (e.g. 2.1.3)
        int dots = 0;
        boolean ok = !comm.isEmpty();
        for (int i = 0; i < comm.length(); i++) {
            char ch = comm.charAt(i);
            if (ch == '.') dots++;
            else if (ch < '0' || ch > '9') ok = false;
        }
        if (ok && dots == 2) return 0;
        if (comm.equals("codex")) return 1;
        if (comm.equals("node") || comm.startsWith("node-")) return 2;
        return null;
    }

    private static final String[] JUNK = {"AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics"};

    /** "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core" (into an `outLen`-byte buffer). */
    public static String cleanCpuName(String raw, int outLen) {
        StringBuilder tmp = new StringBuilder();
        int i = 0;
        outer:
        while (i < raw.length()) {
            for (String j : JUNK) {
                if (raw.startsWith(j, i)) {
                    i += j.length();
                    continue outer;
                }
            }
            if (tmp.length() < 256) tmp.append(raw.charAt(i));
            i++;
        }
        int n = tmp.length();
        if (n == 256) {
            // cut at tmp's end: drop a trailing partial UTF-8 sequence
            while (n > 0 && (tmp.charAt(n - 1) & 0xC0) == 0x80) n--;
            if (n > 0 && tmp.charAt(n - 1) >= 0xC0) n--;
        }
        StringBuilder out = new StringBuilder();
        int words = 0;
        Parse.Tok it = new Parse.Tok(tmp.substring(0, n), " ");
        String w;
        while ((w = it.next()) != null) {
            if (words == 4) break;
            if (out.length() > 0 && out.length() < outLen) out.append(' ');
            out.append(Sys.utf8Prefix(w, outLen - out.length()));
            words++;
        }
        return out.toString();
    }
}
