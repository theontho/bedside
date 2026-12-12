package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.function.IntFunction;

import static java.lang.foreign.ValueLayout.*;

/**
 * Port of jobs.zig: per-job tracking for agent-coord leases.
 *
 * Linux (cgroup v2), every 2 s: discover agent-coord job cgroups, map them
 * to leases from agent-coord's state.json (read-only) and sample cpu.stat,
 * memory.current/peak, io.stat, pressure and NVML per-process VRAM/SM.
 * macOS (no cgroups): walk each lease's process tree from its pid in one
 * KERN_PROC_ALL snapshot, summing proc_pid_rusage. Series go to
 * jobs/&lt;day&gt;.vjs in 5-minute blocks; a summary line goes to
 * jobs/&lt;YYYY-MM&gt;.jsonl when the job ends.
 */
public final class Jobs {
    private Jobs() {}

    public static final int INTERVAL = 2;
    /** 5 minutes per block */
    public static final int BLOCK_SLOTS = 150;
    static final long GPU_EVERY = 10;
    static final int MAX_JOBS = 64;

    public static final String[] SERIES_NAMES = {"cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"};
    public static final long[] SERIES_SCALES = {100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10};
    static final int S_CPU = 0, S_CPU_SYS = 1, S_MEM = 2, S_IO_R = 3, S_IO_W = 4, S_PSI_CPU = 5, S_PSI_MEM = 6, S_PSI_IO = 7, S_VRAM = 8, S_SM = 9, S_W = 10;
    static final int NS = SERIES_NAMES.length;
    static final long MISSING = Codec.MISSING;
    static final int NONE32 = Integer.MIN_VALUE;

    /** Job tracking is off in the daemon's config. */
    public static final String MSG_OFF = "job tracking is off on this host (jobs = false in its vitals config)";
    /** The daemon predates job tracking on this OS (no `jobs` info key). */
    public static final String MSG_OLD = "this host's vitals daemon does not track agent-coord jobs (an older version)";
    /** No agent-coord state on the host: agent-coord is optional. */
    public static final String MSG_NO_AGENT_COORD = "agent-coord not found on this host (no state.json): no jobs to track";

    /** NAME_MAX: a unit name always fits whole; longer text is cut on a UTF-8 boundary. */
    static final int STR_MAX = 255;

    static boolean strFits(String v) {
        return v.length() <= STR_MAX;
    }

    static String strSet(String v) {
        return Sys.utf8Prefix(v, STR_MAX);
    }

    public static final class Lease {
        public String id = "";
        /** macOS: root of the job's process tree (0: none) */
        public long pid = 0;
        public String agent = "", label = "", repo = "", runUnit = "", unit = "", locks = "";
        public double cores = 0, mem = 0, granted = 0;
        public boolean gpuLock = false;
    }

    public static final class Job {
        public Lease lease;
        public String unit = "";
        final int[] fds = {-1, -1, -1, -1, -1, -1, -1, -1};
        public long start;
        long seenStart = 0;
        long lastSeen;
        Parse.CpuStat prevCpu = null;
        long[] prevIo = null;
        final Long[] prevPsi = {null, null, null};
        long prevNs = 0;
        Parse.CpuStat cpu = new Parse.CpuStat();
        long[] io = {0, 0};
        final long[] psiUs = {0, 0, 0};
        final Long[] psiBase = {null, null, null};
        Parse.CpuStat cpuBase = null;
        long[] ioBase = null;
        long memPeak = 0;
        double memSum = 0;
        long memN = 0;
        double coresMax = 0;
        final long[] hist = new long[256];
        long vramPeak = 0;
        double smSum = 0;
        long smN = 0;
        double gpuActiveS = 0;
        double eCpuJ = 0, eGpuJ = 0;
        long vramNow = 0;
        double smNow = 0;
        boolean smSeen = false;
        double cpuDeltaUs = 0;
        long blockStart = 0;
        final int[][] block = new int[NS][BLOCK_SLOTS];
        boolean blockUsed = false;
        final long[] last = new long[NS];
        final float[] spark = new float[60];
        int sparkHead = 0;
        public boolean alive = true;
        Tree tree = null;
        int treeRoot = 0;
        long treeStart = 0;
        final long[] lifeBase = {0, 0};
        Long prevE = null;

        Job(Lease lease, long start, long seenStart, long lastSeen) {
            this.lease = lease;
            this.start = start;
            this.seenStart = seenStart;
            this.lastSeen = lastSeen;
            Arrays.fill(last, MISSING);
            Arrays.fill(spark, Float.NaN);
        }

        void clearBlock(long start) {
            blockStart = start;
            for (int[] col : block) Arrays.fill(col, NONE32);
            blockUsed = false;
        }
    }

    // ---------------------------------------------------------------- macOS process trees

    /** One process of the system process table (macOS KERN_PROC_ALL). */
    public record ProcEntry(int pid, int ppid, long startUs) {}

    /** Cumulative counters of one process (proc_pid_rusage); u64 values in longs. */
    public static final class Usage {
        public long u, s, cu, cs, rd, wr, e, mem;
        public boolean hasE;

        Usage copy() {
            Usage x = new Usage();
            x.u = u; x.s = s; x.cu = cu; x.cs = cs; x.rd = rd; x.wr = wr; x.e = e; x.mem = mem; x.hasE = hasE;
            return x;
        }
    }

    static final class Member {
        final int pid, ppid;
        final long startUs;
        Usage use = new Usage();
        long credU = 0, credS = 0;
        boolean readOk = false;

        Member(int pid, int ppid, long startUs) {
            this.pid = pid;
            this.ppid = ppid;
            this.startUs = startUs;
        }
    }

    public static final int MAX_MEMBERS = 4096;

    /** A lease's process tree: its members at the last tick and monotonic totals. */
    public static final class Tree {
        List<Member> members = new ArrayList<>();
        List<Member> next = new ArrayList<>();
        public long u, s, rd, wr, e, mem;
        public boolean hasE;

        static Member byPid(List<Member> list, int pid) {
            int lo = 0, hi = list.size();
            while (lo < hi) {
                int mid = (lo + hi) >>> 1;
                if (list.get(mid).pid < pid) lo = mid + 1;
                else hi = mid;
            }
            return lo < list.size() && list.get(lo).pid == pid ? list.get(lo) : null;
        }

        static Member findIn(List<Member> list, int pid, long startUs) {
            Member m = byPid(list, pid);
            return m != null && m.startUs == startUs ? m : null;
        }

        /**
         * Walk the tree of `root` in `procs` (sorted by ppid, then pid) and add
         * what its members used since the last call. False: the root is gone.
         */
        public boolean sample(List<ProcEntry> procs, int root, long rootStartUs, IntFunction<Usage> reader) {
            ProcEntry re = null;
            for (ProcEntry p : procs) if (p.pid() == root) {
                re = p;
                break;
            }
            if (re == null) return false;
            if (re.startUs() != rootStartUs) return false;
            next.clear();
            next.add(new Member(re.pid(), re.ppid(), re.startUs()));
            for (int k = 0; k < next.size(); k++) {
                int pid = next.get(k).pid;
                int lo = 0, hi = procs.size();
                while (lo < hi) {
                    int mid = (lo + hi) >>> 1;
                    if (procs.get(mid).ppid() < pid) lo = mid + 1;
                    else hi = mid;
                }
                for (int i = lo; i < procs.size() && procs.get(i).ppid() == pid; i++) {
                    ProcEntry ch = procs.get(i);
                    if (ch.pid() == pid || ch.pid() <= 0) continue;
                    if (next.size() >= MAX_MEMBERS) break;
                    next.add(new Member(ch.pid(), ch.ppid(), ch.startUs()));
                }
            }
            next.sort((a, b) -> Integer.compare(a.pid, b.pid));
            for (Member m : next) {
                Usage u = reader.apply(m.pid);
                if (u != null) {
                    m.use = u;
                    m.readOk = true;
                } else {
                    Member o = findIn(members, m.pid, m.startUs);
                    if (o != null) {
                        // unreadable now: keep the last counters
                        m.use = o.use.copy();
                        m.use.mem = 0;
                    }
                }
            }
            // members that vanished: their counted CPU goes to the parent's credit
            for (Member o : members) {
                if (findIn(next, o.pid, o.startUs) != null) continue;
                Member p = byPid(next, o.ppid);
                if (p != null) {
                    p.credU = Parse.satAddU(p.credU, Parse.satAddU(Parse.satAddU(o.use.u, o.use.cu), o.credU));
                    p.credS = Parse.satAddU(p.credS, Parse.satAddU(Parse.satAddU(o.use.s, o.use.cs), o.credS));
                }
            }
            long memSum = 0;
            boolean anyE = false;
            Member zero = null;
            for (Member m : next) {
                Member o = findIn(members, m.pid, m.startUs);
                if (o == null) {
                    if (zero == null) zero = new Member(0, 0, 0);
                    o = zero;
                }
                long dcu = Parse.satSubU(m.use.cu, o.use.cu);
                long cred = Parse.satAddU(o.credU, m.credU);
                long take = Long.compareUnsigned(dcu, cred) <= 0 ? dcu : cred;
                dcu -= take;
                m.credU = cred - take;
                u = Parse.satAddU(u, Parse.satAddU(Parse.satSubU(m.use.u, o.use.u), dcu));
                long dcs = Parse.satSubU(m.use.cs, o.use.cs);
                cred = Parse.satAddU(o.credS, m.credS);
                take = Long.compareUnsigned(dcs, cred) <= 0 ? dcs : cred;
                dcs -= take;
                m.credS = cred - take;
                s = Parse.satAddU(s, Parse.satAddU(Parse.satSubU(m.use.s, o.use.s), dcs));
                rd = Parse.satAddU(rd, Parse.satSubU(m.use.rd, o.use.rd));
                wr = Parse.satAddU(wr, Parse.satSubU(m.use.wr, o.use.wr));
                e = Parse.satAddU(e, Parse.satSubU(m.use.e, o.use.e));
                if (m.readOk) memSum = Parse.satAddU(memSum, m.use.mem);
                anyE = anyE || m.use.hasE;
            }
            mem = memSum;
            hasE = anyE;
            List<Member> t = members;
            members = next;
            next = t;
            return true;
        }
    }

    /** The process table (macOS): one KERN_PROC_ALL snapshot, sorted by ppid then pid. */
    static final class ProcTable {
        MemorySegment raw = null;
        long rawLen = 0;
        final List<ProcEntry> procs = new ArrayList<>();
        static final int KP_SIZE = 648;

        boolean has(int pid) {
            for (ProcEntry p : procs) if (p.pid() == pid) return true;
            return false;
        }

        private void resize(long n) {
            MemorySegment b = Arena.ofAuto().allocate(Math.max(n, 1), 8);
            raw = b;
            rawLen = n;
        }

        boolean load() {
            if (!Sys.IS_MACOS) return false;
            procs.clear();
            try (Arena a = Arena.ofConfined()) {
                MemorySegment mib = a.allocate(JAVA_INT, 3);
                mib.setAtIndex(JAVA_INT, 0, 1);
                mib.setAtIndex(JAVA_INT, 1, 14);
                mib.setAtIndex(JAVA_INT, 2, 0);
                MemorySegment lenp = a.allocate(JAVA_LONG);
                for (int tries = 0; tries < 4; tries++) {
                    if (rawLen < 64L * KP_SIZE) {
                        lenp.set(JAVA_LONG, 0, 0);
                        if (Darwin.sysctl(mib, 3, MemorySegment.NULL, lenp, MemorySegment.NULL, 0) != 0) return false;
                        long need = lenp.get(JAVA_LONG, 0);
                        resize(need + need / 4 + 16L * KP_SIZE);
                    }
                    lenp.set(JAVA_LONG, 0, rawLen);
                    if (Darwin.sysctl(mib, 3, raw, lenp, MemorySegment.NULL, 0) != 0) {
                        // ENOMEM: the table grew past the buffer
                        lenp.set(JAVA_LONG, 0, 0);
                        if (Darwin.sysctl(mib, 3, MemorySegment.NULL, lenp, MemorySegment.NULL, 0) != 0) return false;
                        long need = lenp.get(JAVA_LONG, 0);
                        resize(Math.max(need + need / 4, rawLen * 2));
                        continue;
                    }
                    long len = lenp.get(JAVA_LONG, 0);
                    long n = len / KP_SIZE;
                    for (long i = 0; i < n; i++) {
                        long off = i * KP_SIZE;
                        long sec = raw.get(JAVA_LONG_UNALIGNED, off);
                        int usec = raw.get(JAVA_INT_UNALIGNED, off + 8);
                        long st = Math.max(sec, 0) * 1_000_000L + Math.max(usec, 0);
                        procs.add(new ProcEntry(raw.get(JAVA_INT_UNALIGNED, off + 40), raw.get(JAVA_INT_UNALIGNED, off + 560), st));
                    }
                    procs.sort((x, y) -> x.ppid() != y.ppid() ? Integer.compare(x.ppid(), y.ppid()) : Integer.compare(x.pid(), y.pid()));
                    return true;
                }
            }
            return false;
        }
    }

    /** proc_pid_rusage reader (macOS): v6 for energy, v4 before macOS 14. */
    static final class RusageReader implements IntFunction<Usage> {
        long tbNum = 1, tbDen = 1;
        boolean v6Ok = false;
        private Darwin.RusageV6 ri;

        @Override
        public Usage apply(int pid) {
            if (!Sys.IS_MACOS) return null;
            if (ri == null) ri = new Darwin.RusageV6();
            boolean v6 = true;
            if (ri.read(pid, 6) != 0) {
                v6 = false;
                if (v6Ok || ri.read(pid, 4) != 0) return null;
            }
            if (v6) v6Ok = true;
            Usage u = new Usage();
            u.u = Long.divideUnsigned(Parse.satMulU(ri.f(0), tbNum), tbDen);
            u.s = Long.divideUnsigned(Parse.satMulU(ri.f(1), tbNum), tbDen);
            u.cu = Long.divideUnsigned(Parse.satMulU(ri.f(10), tbNum), tbDen);
            u.cs = Long.divideUnsigned(Parse.satMulU(ri.f(11), tbNum), tbDen);
            u.rd = ri.f(16);
            u.wr = ri.f(17);
            u.e = v6 ? ri.f(40) : 0;
            u.mem = ri.f(7);
            u.hasE = v6;
            return u;
        }
    }

    // ---------------------------------------------------------------- profiling (bench-jobs)

    /** Per-phase thread CPU time for `vitals bench-jobs`. */
    public static final long[] profNs = new long[8];
    public static final String[] PROF_NAMES = {"leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util"};

    private static final MethodHandle CLOCK_GETTIME = Native.fn("clock_gettime", FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS));
    private static final int CLOCK_THREAD_CPUTIME_ID = Sys.IS_MACOS ? 16 : 3;
    private static final ThreadLocal<MemorySegment> TS = ThreadLocal.withInitial(() -> Arena.ofAuto().allocate(16, 8));

    static long cpuNs() {
        if (Sys.IS_WINDOWS) return Native.threadCpuNs();
        try {
            MemorySegment ts = TS.get();
            int r = (int) CLOCK_GETTIME.invokeExact(CLOCK_THREAD_CPUTIME_ID, ts);
            if (r != 0) return 0;
            return ts.get(JAVA_LONG, 0) * 1_000_000_000L + ts.get(JAVA_LONG, 8);
        } catch (Throwable t) {
            return 0;
        }
    }

    private static void mark(int slot, long[] t) {
        long n = cpuNs();
        profNs[slot] += n - t[0];
        t[0] = n;
    }

    // ---------------------------------------------------------------- tracker

    public static final class Tracker {
        final Config cfg;
        public final List<Job> jobs = new ArrayList<>();
        final List<Lease> leases = new ArrayList<>();
        long stateMtime = 0;
        long stateCheckedNs = 0;
        double accBusyUs = 0, accPkgJ = 0;
        boolean accPkgKnown = false;
        final double[] accGpuJ = new double[Nvml.MAX_DEVS];
        long lastGpuQuery = 0, lastPersist = 0, lastRetention = 0;
        public final String jobsDir;
        final Codec.Scratch scratch = new Codec.Scratch();
        MemorySegment procsBuf, putilBuf;
        final long[] pPid = new long[256], pVram = new long[256], uPid = new long[256], uSm = new long[256];
        boolean restored = false;
        final ProcTable table = new ProcTable();
        final RusageReader reader = new RusageReader();

        public Tracker(Config cfg, Collector col) {
            this.cfg = cfg;
            jobsDir = cfg.dataDir + "/jobs";
            Sys.mkdirp(jobsDir);
            if (Sys.IS_MACOS) {
                long[] tb = Darwin.machTimebaseInfo();
                if (tb != null) {
                    reader.tbNum = tb[0];
                    reader.tbDen = tb[1];
                }
            }
        }

        public void close() {
            persist(Sys.now());
            for (Job j : jobs) {
                flushBlock(j);
                closeJob(j);
            }
        }

        // ------------------------------------------------------------ agent-coord state

        /** Re-read the leases from state.json if it changed (rate-limited). */
        void refreshLeases(boolean force) {
            long nowNs = Sys.monoNs();
            if (!force && nowNs - stateCheckedNs < 60_000_000_000L) return;
            stateCheckedNs = nowNs;
            String path = cfg.agentCoordDir + "/state.json";
            if (path.length() >= 1023) return;
            long mt = Sys.mtimeNs(path);
            if (mt == Long.MIN_VALUE) return;
            if (mt == stateMtime) return;
            byte[] data;
            try {
                data = Sys.readFile(path, 64 << 20);
            } catch (VErr e) {
                return;
            }
            String slice = leasesSlice(Sys.str(data));
            if (slice == null) return;
            List<Object> arr = Json.arr(Json.parseOrNull(slice));
            if (arr == null) return;
            leases.clear();
            for (Object x : arr) {
                Map<String, Object> o = Json.obj(x);
                if (o == null) continue;
                Lease l = new Lease();
                l.id = strSet(Json.str(o.get("id")));
                l.agent = strSet(Json.str(o.get("agent")));
                l.label = strSet(Json.str(o.get("label")));
                double pid = Json.num(o.get("pid"));
                l.pid = (pid >= 1 && pid <= Integer.MAX_VALUE) ? (long) pid : 0;
                l.repo = strSet(Json.str(o.get("repo")));
                l.runUnit = strSet(Json.str(o.get("run_unit")));
                l.unit = strSet(Json.str(o.get("unit")));
                l.cores = Json.num(o.get("cores"));
                l.mem = Json.num(o.get("mem"));
                l.granted = Json.num(o.get("granted"));
                List<Object> lk = Json.arr(o.get("locks"));
                if (lk != null) {
                    StringBuilder lb = new StringBuilder();
                    for (Object item : lk) {
                        if (!(item instanceof String is)) continue;
                        if (is.equals("gpu")) l.gpuLock = true;
                        String w = (lb.length() > 0 ? "," : "") + is;
                        if (lb.length() + w.length() > 96) break;
                        lb.append(w);
                    }
                    l.locks = strSet(lb.toString());
                }
                if (!l.id.isEmpty()) leases.add(l);
            }
            stateMtime = mt;
        }

        Lease findLease(String id) {
            for (Lease l : leases) if (l.id.equals(id)) return l;
            return null;
        }

        Lease findLeaseByUnit(String unit) {
            for (Lease l : leases) {
                if ((!l.runUnit.isEmpty() && l.runUnit.equals(unit)) || (!l.unit.isEmpty() && l.unit.equals(unit))) return l;
            }
            return null;
        }

        // ------------------------------------------------------------ discovery

        Job findJob(String unit) {
            for (Job j : jobs) if (j.unit.equals(unit)) return j;
            return null;
        }

        void discover(long now) {
            List<String> slices = Sys.listDir(cfg.cgroupRoot);
            if (slices == null) return;
            for (String sliceName : slices) {
                if (!sliceName.endsWith(".slice")) continue;
                String sdir = cfg.cgroupRoot + "/" + sliceName;
                if (sdir.length() > 1024) continue;
                List<String> units = Sys.listDir(sdir);
                if (units == null) continue;
                for (String unit : units) {
                    boolean isScope = unit.startsWith("agent-coord-L") && unit.endsWith(".scope");
                    boolean isService = unit.endsWith(".service") && !unit.equals("agent-coord.service");
                    if (!isScope && !isService) continue;
                    if (!strFits(unit)) continue;
                    Job found = findJob(unit);
                    if (found != null) {
                        found.lastSeen = now;
                        continue;
                    }
                    Lease lease;
                    if (isScope) {
                        String rest = unit.substring("agent-coord-".length());
                        int dash = rest.indexOf('-');
                        String id = dash < 0 ? rest : rest.substring(0, dash);
                        lease = findLease(id);
                        if (lease == null) {
                            refreshLeases(true);
                            lease = findLease(id);
                            if (lease == null) {
                                lease = new Lease();
                                lease.id = strSet(id);
                            }
                        }
                    } else {
                        lease = findLeaseByUnit(unit);
                        if (lease == null) continue;
                    }
                    if (jobs.size() >= MAX_JOBS) return;
                    String cdir = sdir + "/" + unit;
                    if (cdir.length() > 1024) continue;
                    addJob(lease, unit, cdir, now);
                }
            }
        }

        void addJob(Lease lease, String unit, String cdir, long now) {
            // a restarted managed unit keeps its lease: reuse the finished entry
            for (Job j : jobs) {
                if (j.lease.id.equals(lease.id) && !lease.id.isEmpty()) {
                    closeJob(j);
                    j.unit = strSet(unit);
                    j.alive = true;
                    j.prevCpu = null;
                    j.prevIo = null;
                    Arrays.fill(j.prevPsi, null);
                    j.cpuBase = null;
                    j.ioBase = null;
                    Arrays.fill(j.psiBase, null);
                    openFds(j, cdir);
                    return;
                }
            }
            Job j = new Job(lease, grantTime(lease.granted, now), now, now);
            j.unit = strSet(unit);
            j.clearBlock(now - Math.floorMod(now, (long) INTERVAL));
            openFds(j, cdir);
            jobs.add(j);
            restore(j);
        }

        static final String[] CG_FILES = {"cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"};

        void openFds(Job j, String cdir) {
            for (int i = 0; i < CG_FILES.length; i++) {
                String p = cdir + "/" + CG_FILES[i];
                j.fds[i] = p.length() >= 1024 ? -1 : Parse.openRead(p);
            }
        }

        void closeJob(Job j) {
            for (int i = 0; i < j.fds.length; i++) {
                if (j.fds[i] >= 0) {
                    Parse.close(j.fds[i]);
                    j.fds[i] = -1;
                }
            }
        }

        // ------------------------------------------------------------ sampling

        /** Called every daemon tick (1 s); samples jobs every 2 s. */
        public void tick(long now, Collector col) {
            Collector.Shared sh = col.shared();
            accBusyUs += sh.busyUs;
            if (!Double.isNaN(sh.pkgW)) {
                accPkgJ += sh.pkgW * sh.dtS;
                accPkgKnown = true;
            }
            for (int i = 0; i < Nvml.MAX_DEVS && i < sh.gpuW.length; i++) {
                if (!Double.isNaN(sh.gpuW[i])) accGpuJ[i] += sh.gpuW[i] * sh.dtS;
            }
            if (Math.floorMod(now, (long) INTERVAL) != 0) return;
            if (!restored) restored = true;
            long[] pt = {cpuNs()};
            if (Sys.IS_MACOS) {
                accBusyUs = 0;
                accPkgJ = 0;
                accPkgKnown = false;
                Arrays.fill(accGpuJ, 0);
                tickTrees(now, pt);
                endTick(now, pt);
                return;
            }
            refreshLeases(false);
            mark(0, pt);
            discover(now);
            mark(1, pt);
            long nowNs = Sys.monoNs();
            // per-job cgroup counters
            double totalJobCpu = 0;
            for (Job j : jobs) {
                if (!j.alive) continue;
                sampleJob(j, nowNs);
                totalJobCpu += j.cpuDeltaUs;
            }
            mark(2, pt);
            sampleGpu(col, now);
            mark(3, pt);
            // energy apportioning
            double busy = Sensors.zmax(accBusyUs, totalJobCpu);
            double smTotal = 0;
            int lockHolders = 0;
            for (Job j : jobs) {
                if (!j.alive) continue;
                if (j.smSeen) smTotal += j.smNow;
                if (j.lease.gpuLock) lockHolders++;
            }
            double gpuJ = 0;
            for (double x : accGpuJ) gpuJ += x;
            for (Job j : jobs) {
                if (!j.alive) continue;
                double ej = 0;
                if (accPkgKnown && busy > 0) ej = accPkgJ * (j.cpuDeltaUs / busy);
                double eg = 0;
                if (smTotal > 0) eg = gpuJ * (j.smNow / smTotal);
                else if (lockHolders > 0 && j.lease.gpuLock) eg = gpuJ / lockHolders;
                j.eCpuJ += ej;
                j.eGpuJ += eg;
                double w = (ej + eg) / INTERVAL;
                record(j, now, S_W, Sys.satI64(Sys.round(w * 10)));
                if (j.vramNow != 0 || j.smSeen) {
                    record(j, now, S_VRAM, j.vramNow >>> 20);
                    record(j, now, S_SM, Sys.satI64(Sys.round(j.smNow)));
                }
            }
            accBusyUs = 0;
            accPkgJ = 0;
            accPkgKnown = false;
            Arrays.fill(accGpuJ, 0);
            endTick(now, pt);
        }

        /** Drop finished jobs (summary line), persist and apply retention. */
        void endTick(long now, long[] pt) {
            int i = 0;
            while (i < jobs.size()) {
                Job j = jobs.get(i);
                if (!j.alive && now - j.lastSeen > 10) {
                    finish(j, now);
                    // swapRemove
                    int lastI = jobs.size() - 1;
                    jobs.set(i, jobs.get(lastI));
                    jobs.remove(lastI);
                } else i++;
            }
            mark(5, pt);
            if (now - lastPersist >= 60) {
                persist(now);
                lastPersist = now;
            }
            if (now - lastRetention >= 86400) {
                retention(now);
                lastRetention = now;
            }
            mark(4, pt);
        }

        // ------------------------------------------------------------ macOS trees

        void tickTrees(long now, long[] pt) {
            refreshLeases(true);
            mark(0, pt);
            for (Job j : jobs) j.alive = false;
            boolean wantNew = false;
            for (Lease l : leases) {
                if (l.pid <= 0) continue;
                Job j = jobOfLease(l.id);
                if (j == null) {
                    wantNew = true;
                    continue;
                }
                if (j.treeRoot != l.pid) restartTree(j, l);
                j.alive = true;
            }
            boolean any = wantNew;
            for (Job j : jobs) any = any || j.alive;
            if (!any) return;
            if (!table.load()) return;
            mark(1, pt);
            if (wantNew) {
                for (Lease l : leases) {
                    if (l.pid <= 0 || jobOfLease(l.id) != null) continue;
                    if (jobs.size() >= MAX_JOBS) break;
                    if (!table.has((int) l.pid)) continue;
                    addTreeJob(l, now);
                }
            }
            long nowNs = Sys.monoNs();
            for (Job j : jobs) {
                if (!j.alive) continue;
                sampleTree(j, now, nowNs);
            }
            mark(2, pt);
        }

        Job jobOfLease(String id) {
            for (Job j : jobs) if (j.lease.id.equals(id)) return j;
            return null;
        }

        static String treeUnit(Lease l) {
            if (!l.runUnit.isEmpty()) return strSet(l.runUnit);
            if (!l.unit.isEmpty()) return strSet(l.unit);
            return "pid-" + l.pid;
        }

        void addTreeJob(Lease l, long now) {
            Job j = new Job(l, grantTime(l.granted, now), now, now);
            j.tree = new Tree();
            j.treeRoot = (int) l.pid;
            j.unit = treeUnit(l);
            j.clearBlock(now - Math.floorMod(now, (long) INTERVAL));
            jobs.add(j);
            restore(j);
        }

        /** The lease's pid changed: follow the new tree; the job's totals keep counting. */
        void restartTree(Job j, Lease l) {
            j.treeRoot = (int) l.pid;
            j.treeStart = 0;
            if (j.tree != null) j.tree.members.clear();
            j.unit = treeUnit(l);
        }

        void sampleTree(Job j, long now, long nowNs) {
            Tree tr = j.tree;
            if (tr == null) {
                j.alive = false;
                return;
            }
            if (j.treeStart == 0) {
                for (ProcEntry p : table.procs) if (p.pid() == j.treeRoot) j.treeStart = p.startUs();
                if (j.treeStart == 0) {
                    j.alive = false;
                    return;
                }
            }
            boolean ok = tr.sample(table.procs, j.treeRoot, j.treeStart, reader);
            if (!ok) {
                j.alive = false;
                return;
            }
            j.lastSeen = now;
            double dt = j.prevNs > 0 ? (double) (nowNs - j.prevNs) / 1e9 : 0;
            j.cpuDeltaUs = 0;
            // a root older than the grant (hold --pid of a shell): its earlier
            // CPU time is not the job's
            if (j.cpuBase == null) {
                double rootS = Parse.u2d(j.treeStart) / 1e6;
                if (j.lease.granted > 0 && rootS < j.lease.granted - 2) {
                    j.lifeBase[0] = tr.u;
                    j.lifeBase[1] = tr.s;
                }
            }
            long userUs = Long.divideUnsigned(Parse.satSubU(tr.u, j.lifeBase[0]), 1000);
            long sysUs = Long.divideUnsigned(Parse.satSubU(tr.s, j.lifeBase[1]), 1000);
            recordCpu(j, now, dt, new Parse.CpuStat(userUs + sysUs, userUs, sysUs));
            recordMem(j, now, tr.mem);
            recordIo(j, now, dt, new long[] {tr.rd, tr.wr});
            if (tr.hasE) {
                if (j.prevE != null && dt > 0) {
                    double ej = Parse.u2d(Parse.satSubU(tr.e, j.prevE)) / 1e9;
                    j.eCpuJ += ej;
                    record(j, now, S_W, Sys.satI64(Sys.round(ej / dt * 10)));
                }
                j.prevE = tr.e;
            }
            j.prevNs = nowNs;
        }

        static String readFd(int fd) {
            if (fd < 0) return null;
            return Parse.preadAll(fd, 4096);
        }

        void sampleJob(Job j, long nowNs) {
            double dt = j.prevNs > 0 ? (double) (nowNs - j.prevNs) / 1e9 : 0;
            j.cpuDeltaUs = 0;
            long now = Sys.now();
            String cpuText = readFd(j.fds[0]);
            if (cpuText == null) {
                j.alive = false;
                return;
            }
            j.lastSeen = now;
            Parse.CpuStat cs = Parse.parseCpuStat(cpuText);
            recordCpu(j, now, dt, cs);
            String m = readFd(j.fds[1]);
            if (m != null) {
                Long cur = Parse.parseU64(Sys.trim(m, " \n"));
                if (cur != null) recordMem(j, now, cur);
            }
            m = readFd(j.fds[2]);
            if (m != null) {
                Long pk = Parse.parseU64(Sys.trim(m, " \n"));
                if (pk != null && Long.compareUnsigned(pk, j.memPeak) > 0) j.memPeak = pk;
            }
            m = readFd(j.fds[3]);
            if (m != null) recordIo(j, now, dt, Parse.parseIoStat(m));
            for (int k = 0; k < 3; k++) {
                String text = readFd(j.fds[4 + k]);
                if (text == null) continue;
                Parse.Pressure ps = Parse.parsePressure(text);
                if (ps.someUs == null) continue;
                long v = ps.someUs;
                if (j.psiBase[k] == null) j.psiBase[k] = v;
                if (j.prevPsi[k] != null && dt > 0) {
                    record(j, now, S_PSI_CPU + k, Sys.satI64(Sys.round(Math.min(100, Parse.u2d(Parse.satSubU(v, j.prevPsi[k])) / (dt * 1e4)))));
                }
                j.prevPsi[k] = v;
                j.psiUs[k] = v;
            }
            j.prevNs = nowNs;
        }

        /** Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline. */
        void recordCpu(Job j, long now, double dt, Parse.CpuStat cs) {
            if (j.cpuBase == null) j.cpuBase = cs;
            if (j.prevCpu != null && dt > 0) {
                Parse.CpuStat p = j.prevCpu;
                double du = Parse.u2d(Parse.satSubU(cs.usageUs, p.usageUs));
                j.cpuDeltaUs = du;
                double cores = du / 1e6 / dt;
                record(j, now, S_CPU, Sys.satI64(Sys.round(cores * 100)));
                record(j, now, S_CPU_SYS, Sys.satI64(Sys.round(Parse.u2d(Parse.satSubU(cs.systemUs, p.systemUs)) / 1e6 / dt * 100)));
                j.coresMax = Sensors.zmax(j.coresMax, cores);
                int b = (int) Sys.clampUsize(Math.min(255, Sys.round(cores * 4)), 255);
                j.hist[b]++;
                j.spark[j.sparkHead] = (float) cores;
                j.sparkHead = (j.sparkHead + 1) % j.spark.length;
            }
            j.prevCpu = cs;
            j.cpu = cs;
        }

        /** Memory in use now (bytes): the mem series, average and peak. */
        void recordMem(Job j, long now, long cur) {
            record(j, now, S_MEM, cur >>> 20);
            j.memSum += Parse.u2d(cur);
            j.memN++;
            if (Long.compareUnsigned(cur, j.memPeak) > 0) j.memPeak = cur;
        }

        /** Cumulative disk bytes read and written: the io.r and io.w series. */
        void recordIo(Job j, long now, double dt, long[] io) {
            if (j.ioBase == null) j.ioBase = io;
            if (j.prevIo != null && dt > 0) {
                record(j, now, S_IO_R, Sys.satI64(Parse.sig(Parse.u2d(Parse.satSubU(io[0], j.prevIo[0])) / 1024 / dt, 2)));
                record(j, now, S_IO_W, Sys.satI64(Parse.sig(Parse.u2d(Parse.satSubU(io[1], j.prevIo[1])) / 1024 / dt, 2)));
            }
            j.prevIo = io;
            j.io = io;
        }

        /**
         * Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup,
         * every 10 s (values held in between; skipped when no job runs).
         */
        void sampleGpu(Collector col, long now) {
            if (!Sys.IS_LINUX) return;
            if (!(col instanceof CollectLinux cl)) return;
            Nvml nv = cl.nvml();
            if (nv == null) return;
            boolean any = false;
            for (Job j : jobs) any = any || j.alive;
            if (any && now - lastGpuQuery >= GPU_EVERY) {
                lastGpuQuery = now;
                if (procsBuf == null) {
                    procsBuf = Arena.ofAuto().allocate(256 * Nvml.PROC_INFO_SIZE, 8);
                    putilBuf = Arena.ofAuto().allocate(256 * Nvml.PROC_UTIL_SIZE, 8);
                }
                for (Job j : jobs) {
                    j.vramNow = 0;
                    j.smNow = 0;
                    j.smSeen = false;
                }
                for (int d = 0; d < nv.n; d++) {
                    long[] pt = {cpuNs()};
                    int np = nv.processes(d, procsBuf, pPid, pVram);
                    mark(6, pt);
                    for (int k = 0; k < np; k++) {
                        int ji = jobOfPid(pPid[k]);
                        if (ji < 0) continue;
                        Job j = jobs.get(ji);
                        if (Long.compareUnsigned(pVram[k], 1L << 50) < 0) j.vramNow += pVram[k];
                    }
                    mark(6, pt);
                    int nu = nv.processUtil(d, putilBuf, uPid, uSm);
                    mark(7, pt);
                    // several samples per pid are possible: average them per pid
                    for (int k = 0; k < nu; k++) {
                        boolean dup = false;
                        for (int e = 0; e < k; e++) dup = dup || uPid[e] == uPid[k];
                        if (dup) continue;
                        double sum = 0, cnt = 0;
                        for (int e = k; e < nu; e++) {
                            if (uPid[e] == uPid[k]) {
                                sum += uSm[e];
                                cnt += 1;
                            }
                        }
                        int ji = jobOfPid(uPid[k]);
                        if (ji < 0) continue;
                        Job j = jobs.get(ji);
                        j.smNow += sum / cnt;
                        j.smSeen = true;
                    }
                }
                for (Job j : jobs) j.smNow = Math.min(j.smNow, 100);
            }
            for (Job j : jobs) {
                if (!j.alive) continue;
                if (Long.compareUnsigned(j.vramNow, j.vramPeak) > 0) j.vramPeak = j.vramNow;
                if (j.smSeen) {
                    j.smSum += j.smNow;
                    j.smN++;
                    if (j.smNow > 0) j.gpuActiveS += INTERVAL;
                }
            }
        }

        int jobOfPid(long pid) {
            String text = Parse.readSmall("/proc/" + pid + "/cgroup", 1024);
            if (text == null) return -1;
            String cg = Parse.cgroupV2Path(text);
            if (cg == null) return -1;
            for (int i = 0; i < jobs.size(); i++) {
                Job j = jobs.get(i);
                if (j.alive && cg.contains(j.unit)) return i;
            }
            return -1;
        }

        void record(Job j, long now, int s, long v) {
            if (now >= j.blockStart + (long) BLOCK_SLOTS * INTERVAL) {
                flushBlock(j);
                j.clearBlock(now - Math.floorMod(now, (long) INTERVAL));
            }
            if (now < j.blockStart) return;
            int slot = (int) Math.floorDiv(now - j.blockStart, (long) INTERVAL);
            j.block[s][slot] = (int) Sys.clamp(v, Integer.MIN_VALUE + 1L, Integer.MAX_VALUE);
            j.blockUsed = true;
            j.last[s] = v;
        }

        // ------------------------------------------------------------ files

        static long dayStart(long ts) {
            return ts - Math.floorMod(ts, 86400L);
        }

        /** Append the job's current block to jobs/&lt;day&gt;.vjs (framed, CRC-checked). */
        void flushBlock(Job j) {
            if (!j.blockUsed) return;
            Codec.Buf p = new Codec.Buf(4096);
            encodeBlock(p, scratch, j.lease.id, j.unit, j.blockStart, j.block);
            Codec.Buf frame = new Codec.Buf(p.len() + 8);
            frame.u32(p.len());
            frame.u32(Store.crc32(p.a, 0, p.n));
            frame.bytes(p.a, 0, p.n);
            String path = jobsDir + "/" + dayStart(j.blockStart) + ".vjs";
            if (path.length() >= 1024) return;
            if (!appendFile(path, frame)) return;
            j.blockUsed = false;
        }

        void finish(Job j, long now) {
            flushBlock(j);
            closeJob(j);
            Codec.Buf b = new Codec.Buf(1024);
            summaryJson(b, j, now);
            b.byte_('\n');
            String path = jobsDir + "/" + monthName(now) + ".jsonl";
            if (path.length() >= 1024) return;
            appendFile(path, b);
        }

        /** Persist live accumulators so a daemon restart keeps job energy and peaks. */
        void persist(long now) {
            Codec.Buf b = new Codec.Buf(256);
            for (Job j : jobs) {
                if (!j.alive) continue;
                String line = j.unit + " " + j.start + " " + ZigFmt.fmt(j.eCpuJ, 3) + " " + ZigFmt.fmt(j.eGpuJ, 3) + " "
                        + ZigFmt.fmt(j.coresMax, 3) + " " + Long.toUnsignedString(j.memPeak) + " " + Long.toUnsignedString(j.vramPeak) + " "
                        + ZigFmt.fmt(j.smSum, 1) + " " + Long.toUnsignedString(j.smN) + " " + ZigFmt.fmt(j.gpuActiveS, 1) + "\n";
                if (line.length() > 512) continue;
                b.str8(line);
            }
            try {
                Sys.writeAtomic(jobsDir, "live.state", b.a, b.n);
            } catch (VErr e) { /* ignore */ }
        }

        void restore(Job j) {
            String path = jobsDir + "/live.state";
            byte[] data;
            try {
                data = Sys.readFile(path, 1 << 20);
            } catch (VErr e) {
                return;
            }
            Parse.Split it = new Parse.Split(Sys.str(data), '\n');
            String line;
            while ((line = it.next()) != null) {
                Parse.Tok f = new Parse.Tok(line, " ");
                String unit = f.next();
                if (unit == null) continue;
                if (!unit.equals(j.unit)) continue;
                Long st = Sys.parseI64(orZ(f.next()));
                long stv = st == null ? j.start : st;
                if (Sys.saneTime(stv)) j.start = stv;
                j.eCpuJ = pf(f.next());
                j.eGpuJ = pf(f.next());
                j.coresMax = pf(f.next());
                j.memPeak = pu(f.next());
                j.vramPeak = pu(f.next());
                j.smSum = pf(f.next());
                j.smN = pu(f.next());
                j.gpuActiveS = pf(f.next());
                return;
            }
        }

        private static String orZ(String s) {
            return s == null ? "0" : s;
        }

        private static double pf(String s) {
            Double d = Sys.parseFloat(orZ(s));
            return d == null ? 0 : d;
        }

        private static long pu(String s) {
            Long v = Sys.parseU64(orZ(s));
            return v == null ? 0 : v;
        }

        void retention(long now) {
            List<String> names = Sys.listDir(jobsDir);
            if (names == null) return;
            long cutoff = Sys.satSub(now, cfg.jobsRetention);
            List<String> old = new ArrayList<>();
            for (String name : names) {
                boolean isOld = false;
                if (name.endsWith(".vjs")) {
                    Long s = Sys.parseI64(name.substring(0, name.length() - 4));
                    if (s == null) continue;
                    isOld = Sys.satAdd(s, 86400) < cutoff;
                } else if (name.endsWith(".jsonl") && name.length() == 13) {
                    // YYYY-MM.jsonl: drop when the whole month is past the cutoff
                    Long y = Sys.parseInt(name.substring(0, 4), Integer.MIN_VALUE, Integer.MAX_VALUE);
                    Long m = Sys.parseInt(name.substring(5, 7), Integer.MIN_VALUE, Integer.MAX_VALUE);
                    if (y == null || m == null) continue;
                    long monthEnd = m == 12 ? monthStart(y + 1, 1) : monthStart(y, m + 1);
                    isOld = monthEnd < cutoff;
                }
                if (isOld && name.length() < 64) old.add(name);
            }
            for (String n : old) {
                String p = jobsDir + "/" + n;
                if (p.length() >= 1024) continue;
                Sys.unlink(p);
            }
        }

        // ------------------------------------------------------------ API

        /** JSON for the 'j' request: live jobs plus summaries ended since `since`. */
        public void writeJson(Codec.Buf out, long since) {
            long now = Sys.now();
            out.str8("{\"live\":[");
            boolean first = true;
            for (Job j : jobs) {
                if (!j.alive) continue;
                if (!first) out.byte_(',');
                first = false;
                liveJson(out, j, now);
            }
            out.str8("],\"done\":[");
            if (since > 0) appendSummaries(jobsDir, since, out);
            // agent-coord is optional: say whether its state file exists
            String p = cfg.agentCoordDir + "/state.json";
            boolean found = p.length() < 1024 && Sys.mtimeNs(p) != Long.MIN_VALUE;
            out.str8(found ? "],\"agent_coord\":true}" : "],\"agent_coord\":false}");
        }

        /** Series of one job (by lease id or unit) as a query result. */
        public Store.Result series(String key) {
            Job live = null;
            for (Job j : jobs) if (j.lease.id.equals(key) || j.unit.equals(key)) live = j;
            Store.Result res = readJobSeries(jobsDir, key, live != null ? live.start : 0);
            if (live != null && live.blockUsed) {
                long[] v64 = new long[BLOCK_SLOTS];
                for (int s = 0; s < NS; s++) {
                    for (int i = 0; i < BLOCK_SLOTS; i++) v64[i] = live.block[s][i] == NONE32 ? MISSING : live.block[s][i];
                    res.addRawSlots(s, live.blockStart, INTERVAL, v64, SERIES_SCALES[s]);
                }
            }
            return res;
        }
    }

    // ---------------------------------------------------------------- file helpers

    private static final MethodHandle WRITE = Native.fn("write", FunctionDescriptor.of(JAVA_LONG, JAVA_INT, ADDRESS, JAVA_LONG));

    /** open(O_WRONLY|O_CREAT|O_APPEND, 0600), write all, fsync, close; false on error. */
    static boolean appendFile(String path, Codec.Buf data) {
        if (Sys.IS_WINDOWS) {
            try (java.nio.channels.FileChannel ch = java.nio.channels.FileChannel.open(
                    java.nio.file.Path.of(path),
                    java.nio.file.StandardOpenOption.WRITE,
                    java.nio.file.StandardOpenOption.CREATE,
                    java.nio.file.StandardOpenOption.APPEND)) {
                java.nio.ByteBuffer bb = java.nio.ByteBuffer.wrap(data.a, 0, data.n);
                while (bb.hasRemaining()) ch.write(bb);
                ch.force(true);
                return true;
            } catch (java.io.IOException e) {
                return false;
            }
        }
        int fd = Native.open(path, Native.O_WRONLY | Native.O_CREAT | Native.O_APPEND, 0600);
        if (fd < 0) return false;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment seg = a.allocate(Math.max(data.n, 1));
            MemorySegment.copy(data.a, 0, seg, JAVA_BYTE, 0, data.n);
            long off = 0;
            while (off < data.n) {
                long r = (long) WRITE.invokeExact(fd, seg.asSlice(off), (long) data.n - off);
                if (r < 0) return false;
                off += r;
            }
            Native.fsync(fd);
            return true;
        } catch (Throwable t) {
            return false;
        } finally {
            Native.close(fd);
        }
    }

    // ---------------------------------------------------------------- encoding helpers

    static void encodeBlock(Codec.Buf p, Codec.Scratch scratch, String lease, String unit, long start, int[][] block) {
        p.str(lease);
        p.str(unit);
        p.i64(start);
        p.u32(INTERVAL);
        p.u32(BLOCK_SLOTS);
        p.varint(NS);
        long[] v64 = new long[BLOCK_SLOTS];
        for (int s = 0; s < NS; s++) {
            p.str(SERIES_NAMES[s]);
            p.varint(SERIES_SCALES[s]);
            for (int i = 0; i < BLOCK_SLOTS; i++) v64[i] = block[s][i] == NONE32 ? MISSING : block[s][i];
            Codec.encodeColumn(scratch, p, v64);
        }
    }

    /** Read every block of job `key` from jobs/*.vjs into a Result at 2 s steps. */
    public static Store.Result readJobSeries(String dir, String key, long startHint) {
        long lo = Long.MAX_VALUE, hi = Long.MIN_VALUE;
        List<Long> files = new ArrayList<>();
        List<String> names = Sys.listDir(dir);
        if (names != null) {
            for (String name : names) {
                if (!name.endsWith(".vjs")) continue;
                Long d = Sys.parseI64(name.substring(0, name.length() - 4));
                if (d == null || !Sys.saneTime(d)) continue;
                if (startHint > 0 && d + 86400 < startHint) continue;
                files.add(d);
            }
        }
        Collections.sort(files);
        List<byte[]> blocks = new ArrayList<>();
        for (long d : files) {
            byte[] data;
            try {
                data = Sys.readFile(dir + "/" + d + ".vjs", 1L << 30);
            } catch (VErr e) {
                continue;
            }
            FrameIter it = new FrameIter(data);
            int[] pl;
            while ((pl = it.next()) != null) {
                Codec.Reader r = new Codec.Reader(data, pl[0], pl[1]);
                try {
                    String lease = r.str();
                    String unit = r.str();
                    if (!lease.equals(key) && !unit.equals(key)) continue;
                    long st = r.i64();
                    // a CRC-valid block with an absurd start would overflow below
                    if (!Sys.saneTime(st)) continue;
                    lo = Math.min(lo, st);
                    hi = Math.max(hi, st + (long) BLOCK_SLOTS * INTERVAL);
                    blocks.add(Arrays.copyOfRange(data, pl[0], pl[0] + pl[1]));
                } catch (VErr e) {
                    // continue with the next frame
                }
            }
        }
        if (startHint > 0 && Sys.saneTime(startHint)) {
            lo = Math.min(lo, startHint - Math.floorMod(startHint, (long) INTERVAL));
            hi = Math.max(hi, Sys.now() + INTERVAL);
        }
        if (lo > hi) {
            lo = 0;
            hi = INTERVAL;
        }
        // keep at most ~4000 buckets
        long span = hi - lo;
        long step = Math.max(INTERVAL, Math.floorDiv(span + 3999, 4000L)) & 0xffffffffL;
        long alignedStep = step + Math.floorMod(INTERVAL - step % INTERVAL, (long) INTERVAL);
        Store.Result res = Store.newResult(Arrays.asList(SERIES_NAMES), lo, hi, alignedStep, "job");
        for (int i = 0; i < res.series.length; i++) res.series[i].scale = SERIES_SCALES[i];
        long[] col = new long[BLOCK_SLOTS];
        Codec.DecodeScratch ds = new Codec.DecodeScratch();
        for (byte[] payload : blocks) {
            Codec.Reader r = new Codec.Reader(payload);
            long st, iv, n, ns;
            try {
                r.str();
                r.str();
                st = r.i64();
                iv = r.u32();
                n = r.u32();
                if (n != BLOCK_SLOTS || iv != INTERVAL) continue;
                ns = r.varint();
            } catch (VErr e) {
                continue;
            }
            for (long k = 0; Long.compareUnsigned(k, ns) < 0; k++) {
                String name;
                long scale;
                try {
                    name = r.str();
                    scale = r.varint();
                    Codec.decodeColumn(r, col, ds);
                } catch (VErr e) {
                    break;
                }
                if (scale == 0 || Long.compareUnsigned(scale, 0xffffffffL) > 0) continue;
                for (int si = 0; si < SERIES_NAMES.length; si++) {
                    if (SERIES_NAMES[si].equals(name)) res.addRawSlots(si, st, iv, col, scale);
                }
            }
        }
        return res;
    }

    /** Frames of a .vjs file: u32 length, u32 CRC-32, payload; stops at a torn or bad frame. */
    public static final class FrameIter {
        final byte[] data;
        int pos = 0;

        public FrameIter(byte[] data) { this.data = data; }

        /** {offset, length} of the next payload, or null. */
        public int[] next() {
            if (data.length - pos < 8) return null;
            long len = Codec.le32(data, pos) & 0xffffffffL;
            long crc = Codec.le32(data, pos + 4) & 0xffffffffL;
            if (len > data.length - pos - 8) return null;
            int at = pos + 8;
            if (Store.crc32(data, at, (int) len) != crc) return null;
            pos += 8 + (int) len;
            return new int[] {at, (int) len};
        }
    }

    /** The text of the top-level "leases": [...] array of agent-coord's state.json, or null. */
    public static String leasesSlice(String data) {
        String key = "\"leases\"";
        int at = data.indexOf(key);
        if (at < 0) return null;
        int i = at + key.length();
        while (i < data.length() && data.charAt(i) != '[') {
            char ch = data.charAt(i);
            if (ch != ' ' && ch != ':' && ch != '\n' && ch != '\t' && ch != '\r') return null;
            i++;
        }
        int start = i;
        long depth = 0;
        boolean inStr = false;
        for (; i < data.length(); i++) {
            char ch = data.charAt(i);
            if (inStr) {
                if (ch == '\\') i++;
                else if (ch == '"') inStr = false;
                continue;
            }
            switch (ch) {
                case '"' -> inStr = true;
                case '[', '{' -> depth++;
                case ']', '}' -> {
                    depth--;
                    if (depth == 0) return data.substring(start, i + 1);
                }
                default -> {}
            }
        }
        return null;
    }

    private static final char[] HEX = "0123456789abcdef".toCharArray();

    public static void jsonStr(Codec.Buf b, String s) {
        b.byte_('"');
        for (int i = 0; i < s.length(); i++) {
            char ch = s.charAt(i);
            switch (ch) {
                case '"' -> b.str8("\\\"");
                case '\\' -> b.str8("\\\\");
                case '\n' -> b.str8("\\n");
                case '\r' -> b.str8("\\r");
                case '\t' -> b.str8("\\t");
                default -> {
                    if (ch < 32) {
                        b.str8("\\u00");
                        b.byte_(HEX[ch >> 4]);
                        b.byte_(HEX[ch & 15]);
                    } else b.byte_(ch);
                }
            }
        }
        b.byte_('"');
    }

    private static void kvRaw(Codec.Buf b, String key, String v) {
        b.byte_(',');
        jsonStr(b, key);
        b.byte_(':');
        // Zig formats into 128 bytes: "0" when it does not fit
        b.str8(v.length() > 128 ? "0" : v);
    }

    private static void kvF(Codec.Buf b, String key, double v, int prec) {
        kvRaw(b, key, ZigFmt.fmt(v, prec));
    }

    static double coresP95(Job j) {
        long n = 0;
        for (long x : j.hist) n += x;
        if (n == 0) return 0;
        long target = (n * 95 + 99) / 100;
        long acc = 0;
        for (int i = 0; i < j.hist.length; i++) {
            acc += j.hist[i];
            if (acc >= target) return i / 4.0;
        }
        return j.coresMax;
    }

    static void commonJson(Codec.Buf b, Job j, long now) {
        b.str8("{\"v\":1,\"lease\":");
        jsonStr(b, j.lease.id);
        b.str8(",\"unit\":");
        jsonStr(b, j.unit);
        b.str8(",\"label\":");
        jsonStr(b, j.lease.label);
        b.str8(",\"as\":");
        jsonStr(b, j.lease.agent);
        b.str8(",\"repo\":");
        jsonStr(b, j.lease.repo);
        b.str8(",\"locks\":");
        jsonStr(b, j.lease.locks);
        kvRaw(b, "start", Long.toString(j.start));
        kvRaw(b, "wall", Long.toString(now - j.start));
        kvF(b, "res_cores", j.lease.cores, 2);
        kvF(b, "res_mem", j.lease.mem, 0);
        Parse.CpuStat base = j.cpuBase != null ? j.cpuBase : j.cpu;
        double userS = Parse.u2d(Parse.satSubU(j.cpu.userUs, base.userUs)) / 1e6;
        double sysS = Parse.u2d(Parse.satSubU(j.cpu.systemUs, base.systemUs)) / 1e6;
        // CPU time since the cgroup was created when we saw it from the start
        double totalUser = Parse.u2d(j.cpu.userUs) / 1e6;
        double totalSys = Parse.u2d(j.cpu.systemUs) / 1e6;
        kvF(b, "cpu_user_s", totalUser, 1);
        kvF(b, "cpu_sys_s", totalSys, 1);
        kvF(b, "cpu_seen_s", userS + sysS, 1);
        double wall = (double) Math.max(now - j.start, 1);
        // without a grant time the cgroup may predate what we saw: use observed CPU only
        double avg = j.lease.granted > 0 ? (totalUser + totalSys) / wall : (userS + sysS) / (double) Math.max(now - j.seenStart, 1);
        kvF(b, "cores_avg", avg, 2);
        kvF(b, "cores_p95", coresP95(j), 2);
        kvF(b, "cores_max", j.coresMax, 2);
        kvRaw(b, "mem_peak", Long.toUnsignedString(j.memPeak));
        kvF(b, "mem_avg", j.memN > 0 ? j.memSum / Parse.u2d(j.memN) : 0, 0);
        kvRaw(b, "io_r", Long.toUnsignedString(j.io[0]));
        kvRaw(b, "io_w", Long.toUnsignedString(j.io[1]));
        if (j.tree != null) {
            // macOS process trees: no pressure, no per-process GPU
            for (String k : new String[] {"psi_cpu_s", "psi_mem_s", "psi_io_s", "vram_peak", "sm_avg", "gpu_active_s"}) kvRaw(b, k, "null");
        } else {
            kvF(b, "psi_cpu_s", Parse.u2d(j.psiUs[0]) / 1e6, 1);
            kvF(b, "psi_mem_s", Parse.u2d(j.psiUs[1]) / 1e6, 1);
            kvF(b, "psi_io_s", Parse.u2d(j.psiUs[2]) / 1e6, 1);
            kvRaw(b, "vram_peak", Long.toUnsignedString(j.vramPeak));
            kvF(b, "sm_avg", j.smN > 0 ? j.smSum / Parse.u2d(j.smN) : 0, 1);
            kvF(b, "gpu_active_s", j.gpuActiveS, 0);
        }
        kvF(b, "e_cpu_wh", j.eCpuJ / 3600, 3);
        kvF(b, "e_gpu_wh", j.eGpuJ / 3600, 3);
        kvF(b, "e_wh", (j.eCpuJ + j.eGpuJ) / 3600, 3);
    }

    static void summaryJson(Codec.Buf b, Job j, long now) {
        commonJson(b, j, now);
        kvRaw(b, "end", Long.toString(now));
        b.byte_('}');
    }

    /** Zig "{d:.N}" of an f32: precision applied to the f32's shortest digits. */
    static String fmtF32(float x, int prec) {
        if (Float.isNaN(x) || Float.isInfinite(x)) return ZigFmt.fmt((double) x, prec);
        return ZigFmt.fmt(Double.parseDouble(Float.toString(x)), prec);
    }

    static void liveJson(Codec.Buf b, Job j, long now) {
        commonJson(b, j, now);
        b.str8(",\"now\":{");
        boolean first = true;
        for (int s = 0; s < NS; s++) {
            if (j.last[s] == MISSING) continue;
            if (!first) b.byte_(',');
            first = false;
            jsonStr(b, SERIES_NAMES[s]);
            String v = ":" + ZigFmt.fmt((double) j.last[s] / (double) SERIES_SCALES[s]);
            b.str8(v.length() > 64 ? "0" : v);
        }
        b.str8("},\"spark\":[");
        for (int i = 0; i < j.spark.length; i++) {
            if (i > 0) b.byte_(',');
            float x = j.spark[(j.sparkHead + i) % j.spark.length];
            if (Float.isNaN(x)) b.str8("null");
            else {
                String v = fmtF32(x, 2);
                b.str8(v.length() > 32 ? "null" : v);
            }
        }
        b.str8("]}");
    }

    /** Unix time of a lease's grant, or `now` when missing or implausible. */
    static long grantTime(double granted, long now) {
        if (!(granted > 0)) return now;
        long t = Sys.satI64(granted);
        return Sys.saneTime(t) ? t : now;
    }

    /** Latest time monthName handles: the end of year 9999. */
    static final long MAX_MONTH_TS = 253_402_300_799L;

    /** "YYYY-MM" of a Unix time (UTC), clamped to 1970-01 .. 9999-12. */
    public static String monthName(long ts) {
        long t = Sys.clamp(ts, 0, MAX_MONTH_TS);
        long z = t / 86400 + 719468;
        long era = Math.floorDiv(z, 146097);
        long doe = z - era * 146097;
        long yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        long y = yoe + era * 400;
        long doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        long mp = (5 * doy + 2) / 153;
        long m = mp < 10 ? mp + 3 : mp - 9;
        if (m <= 2) y++;
        return Sys.pad0(y, 4) + "-" + Sys.pad0(m, 2);
    }

    static long monthStart(long y, long m) {
        // days from civil (Howard Hinnant)
        long yy = m <= 2 ? y - 1 : y;
        long era = Math.floorDiv(yy, 400);
        long yoe = yy - era * 400;
        long mp = Math.floorMod(m + 9, 12);
        long doy = Math.floorDiv(153 * mp + 2, 5);
        long doe = yoe * 365 + Math.floorDiv(yoe, 4) - Math.floorDiv(yoe, 100) + doy;
        return (era * 146097 + doe - 719468) * 86400;
    }

    /** Append summary objects (comma-separated) ended at or after `since`. */
    public static void appendSummaries(String dir, long since, Codec.Buf out) {
        List<String> names = new ArrayList<>();
        List<String> all = Sys.listDir(dir);
        if (all != null) {
            for (String name : all) {
                if (name.length() != 13 || !name.endsWith(".jsonl")) continue;
                names.add(name);
            }
        }
        // directory order depends on the filesystem: sort for stable output
        Collections.sort(names);
        String sinceMonth = monthName(since);
        boolean first = true;
        for (String name : names) {
            if (name.substring(0, 7).compareTo(sinceMonth) < 0) continue;
            byte[] data;
            try {
                data = Sys.readFile(dir + "/" + name, 256L << 20);
            } catch (VErr e) {
                continue;
            }
            Parse.Split it = new Parse.Split(Sys.str(data), '\n');
            String line;
            while ((line = it.next()) != null) {
                if (line.length() < 2 || line.charAt(0) != '{' || line.charAt(line.length() - 1) != '}') continue;
                int e = line.indexOf("\"end\":");
                if (e < 0) continue;
                int k = e + 6;
                while (k < line.length() && ((line.charAt(k) >= '0' && line.charAt(k) <= '9') || line.charAt(k) == '-')) k++;
                Long end = Sys.parseI64(line.substring(e + 6, k));
                if (end == null) continue;
                if (end < since) continue;
                if (!first) out.byte_(',');
                first = false;
                out.str8(line);
            }
        }
    }
}
