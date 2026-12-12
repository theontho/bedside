package vitals;

import java.lang.foreign.*;
import java.util.ArrayList;
import java.util.List;

import static java.lang.foreign.ValueLayout.*;

/**
 * Native Windows collector using Win32 and NT APIs via FFM (no WMI, no PDH,
 * no administrator rights). Modeled on {@code src/collect/windows.rs}.
 */
public final class CollectWindows implements Collector {
    private static final int MAX_CORES = 1024;
    private static final int MAX_DISKS = 16;
    private static final int MAX_NETS = 16;
    private static final long RESCAN_NS = 60_000_000_000L;
    private static final long MEDIUM_NS = 5_000_000_000L;
    private static final long LOAD_NS = 5_000_000_000L;

    private final Series.Registry reg;
    private final Shared shared = new Shared();
    private final Arena arena = Arena.ofShared();
    private final Fs fs = new Fs();

    // Series IDs
    private int idCpu, idUsr, idSys;
    private int idLoad1, idLoad5, idLoad15, idRun;
    private int idMtotal, idMavail, idMused, idMcache, idMfree, idMwired, idMapp;
    private int idSwused, idSwtotal;
    private int idProcs;
    private final int[] idAg = new int[3];
    private int idCmax, idCbusy, idMhz;
    private int[] battIds = null;
    private final List<Integer> coreIds = new ArrayList<>();

    // CPU state
    private int ncores = 0;
    private long[] prevIdle = new long[0];
    private long[] prevKernel = new long[0];
    private long[] prevUser = new long[0];
    private MemorySegment cpuBuf = MemorySegment.NULL;
    private int cpuBufCores = 0;
    private final double[] busyTmp = new double[MAX_CORES];

    // Timing / cached state
    private long prevNs = 0;
    private long lastScanNs = 0;
    private long lastMediumNs = Long.MIN_VALUE;
    private long lastLoadNs = Long.MIN_VALUE;
    private double mhzLast = Double.NaN;
    private double[] load = null;
    private String cpuName = "CPU";
    private long boot = 0;

    // Reusable native buffers
    private MemorySegment procBuf = MemorySegment.NULL;
    private MemorySegment pfBuf = MemorySegment.NULL;
    private final MemorySegment memStat = arena.allocate(Win32.MEMORYSTATUSEX_SIZE, 8);
    private final MemorySegment perfInfo = arena.allocate(Win32.PERFORMANCE_INFO_SIZE, 8);
    private final MemorySegment pwrStat = arena.allocate(Win32.SYS_POWER_STATUS_SIZE, 4);
    private final MemorySegment diskPerf = arena.allocate(Win32.DISK_PERFORMANCE_SIZE, 8);
    private final MemorySegment ifRow = arena.allocate(Win32.MIB_IF_ROW2_SIZE, 8);
    private final MemorySegment retLen = arena.allocate(4, 4);

    static final class Disk {
        final String name;
        final MemorySegment handle;
        final int rId, wId, uId;
        boolean hasPrev = false;
        long prevR, prevW, prevIdle, prevQuery;

        Disk(String name, MemorySegment handle, int rId, int wId, int uId) {
            this.name = name;
            this.handle = handle;
            this.rId = rId;
            this.wId = wId;
            this.uId = uId;
        }
    }

    static final class Net {
        final long luid;
        final int index;
        final String name;
        final String kind;
        final int rxId, txId, rxtId, txtId;
        boolean hasPrev = false;
        long prevRx, prevTx;
        boolean seen = false;

        Net(long luid, int index, String name, String kind, int rxId, int txId, int rxtId, int txtId) {
            this.luid = luid;
            this.index = index;
            this.name = name;
            this.kind = kind;
            this.rxId = rxId;
            this.txId = txId;
            this.rxtId = rxtId;
            this.txtId = txtId;
        }
    }

    private final List<Disk> disks = new ArrayList<>();
    private final List<Net> nets = new ArrayList<>();

    private CollectWindows(Series.Registry reg) {
        this.reg = reg;
        this.boot = Sys.now() - Math.floorDiv(Win32.tickCount64(), 1000L);
        idCpu = reg.add("cpu", 10);
        idUsr = reg.add("cpu.usr", 1);
        idSys = reg.add("cpu.sys", 1);
        idLoad1 = reg.add("load1", 100);
        idLoad5 = reg.add("load5", 100);
        idLoad15 = reg.add("load15", 100);
        idRun = reg.add("procs.run", 1);
        idMtotal = reg.add("mem.total", 1);
        idMavail = reg.add("mem.avail", 1);
        idMused = reg.add("mem.used", 1);
        idMcache = reg.add("mem.cache", 1);
        idMfree = reg.add("mem.free", 1);
        idMwired = reg.add("mem.wired", 1);
        idMapp = reg.add("mem.app", 1);
        idSwused = reg.add("swap.used", 1);
        idSwtotal = reg.add("swap.total", 1);
        idProcs = reg.add("procs", 1);
        idAg[0] = reg.add("ag.claude", 1);
        idAg[1] = reg.add("ag.codex", 1);
        idAg[2] = reg.add("ag.node", 1);
        idCmax = reg.add("cpu.max", 10);
        idCbusy = reg.add("cpu.nbusy", 1);
        idMhz = reg.add("cpu.mhz", 1);

        String rawCpu = Win32.regString("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString");
        cpuName = rawCpu.isEmpty() ? "CPU" : CollectLinux.cleanCpuName(rawCpu, 48);

        try {
            pwrStat.fill((byte) 0);
            if ((int) Win32.GET_SYS_POWER_STATUS.invokeExact(pwrStat) != 0) {
                int flag = pwrStat.get(JAVA_BYTE, 1) & 0xff;
                if (flag != 128 && flag != 255) {
                    battIds = new int[] {reg.add("batt", 1), reg.add("ac", 1), reg.add("batt.min", 1)};
                }
            }
        } catch (Throwable t) { /* ignore */ }

        scanDisks();
        lastScanNs = Sys.monoNs();
    }

    public static CollectWindows create(Series.Registry reg) {
        return new CollectWindows(reg);
    }

    /** "Ethernet 2" -> "ethernet-2": series names keep [a-z0-9_.-]. */
    static String netName(String alias) {
        StringBuilder out = new StringBuilder();
        for (int i = 0; i < alias.length(); i++) {
            char c = alias.charAt(i);
            if (c >= 'A' && c <= 'Z') out.append((char) (c + 32));
            else if ((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_' || c == '-') out.append(c);
            else if (out.length() == 0 || out.charAt(out.length() - 1) != '-') out.append('-');
        }
        String t = Sys.trim(out.toString(), "-");
        if (t.isEmpty()) return "if";
        return t.length() > 32 ? t.substring(0, 32) : t;
    }

    /** Exponentially damped moving averages as Unix kernels keep them. */
    static void damp(double[] load, double n, double dt) {
        double[] periods = {60.0, 300.0, 900.0};
        for (int i = 0; i < 3; i++) {
            double e = Math.exp(-dt / periods[i]);
            load[i] = load[i] * e + n * (1.0 - e);
        }
    }

    private static double kibPerS(long bytes, double dt) {
        return Parse.sig((double) bytes / 1024.0 / dt, 2);
    }

    private static long mib(long bytes) {
        long half = 1L << 19;
        long sum = Long.compareUnsigned(bytes, -1L - half) > 0 ? -1L : bytes + half;
        return sum >>> 20;
    }

    private void scanDisks() {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment gle = a.allocate(Native.CAPTURE);
            for (int n = 0; n < MAX_DISKS; n++) {
                String name = "disk" + n;
                boolean have = false;
                for (Disk d : disks) if (d.name.equals(name)) { have = true; break; }
                if (have) continue;
                MemorySegment path = Win32.wideJava(a, "\\\\.\\PhysicalDrive" + n);
                MemorySegment h = (MemorySegment) Win32.CREATE_FILE_W.invokeExact(
                        gle, path, 0, Win32.FILE_SHARE_READ | Win32.FILE_SHARE_WRITE,
                        MemorySegment.NULL, Win32.OPEN_EXISTING, 0, MemorySegment.NULL);
                if (h.address() == Win32.INVALID_HANDLE_VALUE || h.equals(MemorySegment.NULL)) continue;
                if (!queryDiskPerf(h)) {
                    Win32.closeHandle(h);
                    continue;
                }
                int rId = reg.addFmt(1, "d." + name + ".r");
                int wId = reg.addFmt(1, "d." + name + ".w");
                int uId = reg.addFmt(1, "d." + name + ".u");
                disks.add(new Disk(name, h, rId, wId, uId));
            }
        } catch (Throwable t) { /* ignore */ }
    }

    private boolean queryDiskPerf(MemorySegment h) {
        try {
            diskPerf.fill((byte) 0);
            retLen.set(JAVA_INT, 0, 0);
            int ok = (int) Win32.DEVICE_IO_CONTROL.invokeExact(
                    h, Win32.IOCTL_DISK_PERFORMANCE,
                    MemorySegment.NULL, 0,
                    diskPerf, Win32.DISK_PERFORMANCE_SIZE,
                    retLen, MemorySegment.NULL);
            return ok != 0;
        } catch (Throwable t) {
            return false;
        }
    }

    @Override
    public void sample(Series.Sample s) {
        long nowNs = Sys.monoNs();
        boolean rescan = (nowNs - lastScanNs) >= RESCAN_NS;
        if (rescan) {
            scanDisks();
            lastScanNs = nowNs;
        }
        double dt = prevNs != 0 ? (double) (nowNs - prevNs) / 1e9 : 0.0;
        shared.dtS = dt;

        sampleCpu(s);

        if (lastLoadNs == Long.MIN_VALUE || (nowNs - lastLoadNs) >= LOAD_NS) {
            double ldt = lastLoadNs == Long.MIN_VALUE ? 0.0 : (double) (nowNs - lastLoadNs) / 1e9;
            lastLoadNs = nowNs;
            sampleProcs(s, ldt);
        }
        if (load != null) {
            s.setF(idLoad1, 100, load[0]);
            s.setF(idLoad5, 100, load[1]);
            s.setF(idLoad15, 100, load[2]);
        }

        sampleMem(s);
        sampleDisks(s, dt);
        sampleNets(s, dt, rescan || prevNs == 0);

        if (lastMediumNs == Long.MIN_VALUE || (nowNs - lastMediumNs) >= MEDIUM_NS) {
            lastMediumNs = nowNs;
            mhzLast = queryCpuMhz(Math.max(ncores, 1));
        }
        if (!Double.isNaN(mhzLast)) {
            s.setF(idMhz, 1, mhzLast);
        }

        sampleBattery(s);
        fs.sample(reg, s, nowNs);
        prevNs = nowNs;
    }

    private void sampleCpu(Series.Sample s) {
        shared.busyUs = 0.0;
        int n;
        try {
            n = (int) Win32.GET_ACTIVE_PROC_COUNT.invokeExact((short) 0xFFFF);
        } catch (Throwable t) {
            return;
        }
        n = Math.max(1, Math.min(n, MAX_CORES));
        if (cpuBufCores < n) {
            cpuBuf = arena.allocate((long) n * Win32.SYS_PROC_PERF_INFO_SIZE, 8);
            cpuBufCores = n;
        }
        retLen.set(JAVA_INT, 0, 0);
        int st;
        try {
            st = (int) Win32.NT_QUERY_SYS_INFO.invokeExact(
                    Win32.SystemProcessorPerformanceInformation, cpuBuf, n * Win32.SYS_PROC_PERF_INFO_SIZE, retLen);
        } catch (Throwable t) {
            return;
        }
        if (st != 0) return;
        int got = Math.min(retLen.get(JAVA_INT, 0) / Win32.SYS_PROC_PERF_INFO_SIZE, n);
        while (coreIds.size() < got) {
            coreIds.add(reg.addFmt(1, "c." + coreIds.size()));
        }
        if (prevIdle.length == got) {
            long tot = 0, idle = 0, user = 0;
            int nb = 0;
            double mx = -1;
            int busyCnt = 0;
            for (int i = 0; i < got; i++) {
                long off = (long) i * Win32.SYS_PROC_PERF_INFO_SIZE;
                long cIdle = cpuBuf.get(JAVA_LONG, off);
                long cKern = cpuBuf.get(JAVA_LONG, off + 8);
                long cUser = cpuBuf.get(JAVA_LONG, off + 16);
                long di = Math.max(0L, cIdle - prevIdle[i]);
                long dk = Math.max(0L, cKern - prevKernel[i]);
                long du = Math.max(0L, cUser - prevUser[i]);
                long t = dk + du; // KernelTime includes IdleTime
                long ci = Math.min(di, t);
                tot += t;
                idle += ci;
                user += du;
                if (t > 0) {
                    double b = 100.0 * (double) (t - ci) / (double) t;
                    s.setF(coreIds.get(i), 1, b);
                    busyTmp[nb++] = b;
                    if (b > mx) mx = b;
                    if (b >= 50.0) busyCnt++;
                }
            }
            if (tot > 0) {
                double b = (double) (tot - idle);
                s.setF(idCpu, 10, 100.0 * b / (double) tot);
                s.setF(idUsr, 1, 100.0 * (double) user / (double) tot);
                s.setF(idSys, 1, 100.0 * Math.max(0.0, b - (double) user) / (double) tot);
                shared.busyUs = b / 10.0;
            }
            if (nb > 0) {
                s.setF(idCmax, 10, mx);
                s.set(idCbusy, busyCnt);
            }
        }
        ncores = got;
        if (prevIdle.length != got) {
            prevIdle = new long[got];
            prevKernel = new long[got];
            prevUser = new long[got];
        }
        for (int i = 0; i < got; i++) {
            long off = (long) i * Win32.SYS_PROC_PERF_INFO_SIZE;
            prevIdle[i] = cpuBuf.get(JAVA_LONG, off);
            prevKernel[i] = cpuBuf.get(JAVA_LONG, off + 8);
            prevUser[i] = cpuBuf.get(JAVA_LONG, off + 16);
        }
    }

    /** Callback for {@link #scanProcessTable}. */
    public interface ProcVisitor {
        void visit(int pid, int ppid, String name, long startFt, long cpuNs,
                   long memBytes, long rdBytes, long wrBytes, int threads, char state, int runnable);
    }

    /**
     * Scan every Windows process via {@code NtQuerySystemInformation(SystemProcessInformation)}.
     * {@code bufHolder[0]} is reused/grown across calls; caller owns its Arena.
     */
    public static boolean scanProcessTable(MemorySegment[] bufHolder, Arena a, ProcVisitor v) {
        if (Win32.NT_QUERY_SYS_INFO == null) return false;
        if (bufHolder[0] == null || bufHolder[0].equals(MemorySegment.NULL)) {
            bufHolder[0] = a.allocate(512 * 1024, 8);
        }
        try (Arena tmp = Arena.ofConfined()) {
            MemorySegment ret = tmp.allocate(4, 4);
            boolean ok = false;
            for (int tries = 0; tries < 5; tries++) {
                MemorySegment buf = bufHolder[0];
                ret.set(JAVA_INT, 0, 0);
                int st = (int) Win32.NT_QUERY_SYS_INFO.invokeExact(
                        Win32.SystemProcessInformation, buf, (int) buf.byteSize(), ret);
                if (st == Win32.STATUS_INFO_LENGTH_MISMATCH) {
                    long need = Math.max(Integer.toUnsignedLong(ret.get(JAVA_INT, 0)), buf.byteSize());
                    long nextSz = Math.min((need * 5) / 4 + 4096, 64L << 20);
                    bufHolder[0] = a.allocate(nextSz, 8);
                    continue;
                }
                ok = (st == 0);
                break;
            }
            if (!ok) return false;

            MemorySegment buf = bufHolder[0];
            long total = buf.byteSize();
            long off = 0;
            while (off + Win32.SYS_PROCESS_INFO_SIZE <= total) {
                int nextOff = buf.get(JAVA_INT, off);
                int nThreads = buf.get(JAVA_INT, off + 4);
                long privWs = buf.get(JAVA_LONG, off + 8);
                long createTime = buf.get(JAVA_LONG, off + 32);
                long userTime = buf.get(JAVA_LONG, off + 40);
                long kernTime = buf.get(JAVA_LONG, off + 48);
                int imgLenBytes = buf.get(JAVA_SHORT, off + 56) & 0xffff;
                MemorySegment imgPtr = buf.get(ADDRESS, off + 64);
                int pid = (int) buf.get(JAVA_LONG, off + 80);
                int ppid = (int) buf.get(JAVA_LONG, off + 88);
                long rdBytes = buf.get(JAVA_LONG, off + 232);
                long wrBytes = buf.get(JAVA_LONG, off + 240);

                if (pid != 0) {
                    String name = "";
                    if (!imgPtr.equals(MemorySegment.NULL) && imgLenBytes > 0) {
                        int chars = Math.min(imgLenBytes / 2, 260);
                        name = Win32.fromWideLen(imgPtr.reinterpret((long) chars * 2), 0, chars);
                    }
                    char state = 'S';
                    int runnable = 0;
                    long t0 = off + Win32.SYS_PROCESS_INFO_SIZE;
                    if (nThreads > 0 && t0 + (long) nThreads * Win32.SYS_THREAD_INFO_SIZE <= total) {
                        int suspended = 0;
                        for (int k = 0; k < nThreads; k++) {
                            long to = t0 + (long) k * Win32.SYS_THREAD_INFO_SIZE;
                            int tState = buf.get(JAVA_INT, to + 68);
                            int waitReason = buf.get(JAVA_INT, to + 72);
                            if (tState == 1 || tState == 2 || tState == 7) {
                                state = 'R';
                                runnable++;
                            } else if (tState == 5 && waitReason == 5) {
                                suspended++;
                            }
                        }
                        if (state != 'R' && suspended == nThreads) state = 'T';
                    }
                    v.visit(pid, ppid, name, createTime, (userTime + kernTime) * 100L,
                            Math.max(0L, privWs), Math.max(0L, rdBytes), Math.max(0L, wrBytes),
                            nThreads, state, runnable);
                }
                if (nextOff == 0) break;
                off += Integer.toUnsignedLong(nextOff);
            }
            return true;
        } catch (Throwable t) {
            return false;
        }
    }

    private void sampleProcs(Series.Sample s, double dt) {
        final long[] counts = new long[5]; // procs, run, claude, codex, node
        MemorySegment[] holder = new MemorySegment[] {procBuf};
        boolean ok = scanProcessTable(holder, arena, (pid, ppid, name, start, cpuNs, mem, rd, wr, threads, state, runnable) -> {
            counts[0]++;
            counts[1] += runnable;
            String lower = name.toLowerCase();
            if (lower.endsWith(".exe")) lower = lower.substring(0, lower.length() - 4);
            Integer k = CollectLinux.agentKind(lower);
            if (k != null) counts[2 + k]++;
        });
        procBuf = holder[0];
        if (!ok) return;
        s.set(idProcs, counts[0]);
        s.set(idRun, counts[1]);
        for (int i = 0; i < 3; i++) s.set(idAg[i], counts[2 + i]);
        double r = (double) counts[1];
        if (load == null) {
            load = new double[] {r, r, r};
        } else if (dt > 0.0) {
            damp(load, r, dt);
        }
    }

    private void sampleMem(Series.Sample s) {
        try {
            memStat.fill((byte) 0);
            memStat.set(JAVA_INT, 0, Win32.MEMORYSTATUSEX_SIZE);
            boolean ok = (int) Win32.GLOBAL_MEMORY_STATUS_EX.invokeExact(memStat) != 0;
            perfInfo.fill((byte) 0);
            perfInfo.set(JAVA_INT, 0, Win32.PERFORMANCE_INFO_SIZE);
            boolean okPi = (int) Win32.K32_GET_PERF_INFO.invokeExact(perfInfo, Win32.PERFORMANCE_INFO_SIZE) != 0;
            if (ok) {
                long totalPhys = memStat.get(JAVA_LONG, 8);
                long availPhys = memStat.get(JAVA_LONG, 16);
                long used = Sys.satSubU(totalPhys, availPhys);
                s.set(idMtotal, mib(totalPhys));
                s.set(idMavail, mib(availPhys));
                s.set(idMused, mib(used));
                if (okPi) {
                    long page = perfInfo.get(JAVA_LONG, 80);
                    long wired = perfInfo.get(JAVA_LONG, 72) * page;
                    long cache = perfInfo.get(JAVA_LONG, 48) * page;
                    s.set(idMwired, mib(wired));
                    s.set(idMcache, mib(cache));
                    s.set(idMfree, mib(Sys.satSubU(availPhys, cache)));
                    s.set(idMapp, mib(Sys.satSubU(used, wired)));
                }
            }
            long[] pf = queryPagefiles();
            if (pf != null) {
                s.set(idSwtotal, mib(pf[0]));
                s.set(idSwused, mib(pf[1]));
            }
        } catch (Throwable t) { /* ignore */ }
    }

    private long[] queryPagefiles() {
        try {
            if (pfBuf.equals(MemorySegment.NULL)) pfBuf = arena.allocate(4096, 8);
            retLen.set(JAVA_INT, 0, 0);
            int st = (int) Win32.NT_QUERY_SYS_INFO.invokeExact(
                    Win32.SystemPageFileInformation, pfBuf, (int) pfBuf.byteSize(), retLen);
            if (st != 0) return null;
            int lim = retLen.get(JAVA_INT, 0);
            long page = 4096L;
            long total = 0, used = 0;
            int off = 0;
            while (off + 16 <= lim) {
                int nextOff = pfBuf.get(JAVA_INT, off);
                long totPages = Integer.toUnsignedLong(pfBuf.get(JAVA_INT, off + 4));
                long usePages = Integer.toUnsignedLong(pfBuf.get(JAVA_INT, off + 8));
                total += totPages * page;
                used += usePages * page;
                if (nextOff == 0) break;
                off += nextOff;
            }
            return new long[] {total, used};
        } catch (Throwable t) {
            return null;
        }
    }

    private void sampleDisks(Series.Sample s, double dt) {
        for (Disk d : disks) {
            if (!queryDiskPerf(d.handle)) continue;
            long r = diskPerf.get(JAVA_LONG, 0);
            long w = diskPerf.get(JAVA_LONG, 8);
            long idle = diskPerf.get(JAVA_LONG, 32);
            long q = diskPerf.get(JAVA_LONG, 56);
            if (d.hasPrev && dt > 0.0) {
                s.setF(d.rId, 1, kibPerS(Sys.satSubU(r, d.prevR), dt));
                s.setF(d.wId, 1, kibPerS(Sys.satSubU(w, d.prevW), dt));
                long dq = Sys.satSubU(q, d.prevQuery);
                if (dq > 0) {
                    long di = Math.min(Sys.satSubU(idle, d.prevIdle), dq);
                    s.setF(d.uId, 1, 100.0 * (double) (dq - di) / (double) dq);
                }
            }
            d.prevR = r;
            d.prevW = w;
            d.prevIdle = idle;
            d.prevQuery = q;
            d.hasPrev = true;
        }
    }

    private void sampleNets(Series.Sample s, double dt, boolean rescan) {
        if (rescan) scanNets();
        for (Net n : nets) {
            try {
                ifRow.fill((byte) 0);
                ifRow.set(JAVA_LONG, 0, n.luid);
                n.seen = (int) Win32.GET_IF_ENTRY2.invokeExact(ifRow) == 0;
                if (!n.seen) {
                    n.hasPrev = false;
                    continue;
                }
                long rx = ifRow.get(JAVA_LONG, 1208);
                long tx = ifRow.get(JAVA_LONG, 1280);
                if (n.hasPrev && dt > 0.0 && Long.compareUnsigned(rx, n.prevRx) >= 0
                        && Long.compareUnsigned(tx, n.prevTx) >= 0) {
                    s.setF(n.rxId, 1, kibPerS(rx - n.prevRx, dt));
                    s.setF(n.txId, 1, kibPerS(tx - n.prevTx, dt));
                }
                n.prevRx = rx;
                n.prevTx = tx;
                n.hasPrev = true;
                s.set(n.rxtId, rx >>> 20);
                s.set(n.txtId, tx >>> 20);
            } catch (Throwable t) {
                n.seen = false;
                n.hasPrev = false;
            }
        }
    }

    private void scanNets() {
        if (Win32.GET_IF_TABLE2 == null) return;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment tPtr = a.allocate(ADDRESS);
            if ((int) Win32.GET_IF_TABLE2.invokeExact(tPtr) != 0) return;
            MemorySegment tbl = tPtr.get(ADDRESS, 0);
            if (tbl.equals(MemorySegment.NULL)) return;
            try {
                MemorySegment hdr = tbl.reinterpret(8);
                int count = hdr.get(JAVA_INT, 0);
                if (count <= 0 || count > 4096) return;
                MemorySegment full = tbl.reinterpret(8L + (long) count * Win32.MIB_IF_ROW2_SIZE);
                for (int i = 0; i < count && nets.size() < MAX_NETS; i++) {
                    long off = 8L + (long) i * Win32.MIB_IF_ROW2_SIZE;
                    long luid = full.get(JAVA_LONG, off);
                    boolean exists = false;
                    for (Net n : nets) if (n.luid == luid) { exists = true; break; }
                    if (exists) continue;
                    int idx = full.get(JAVA_INT, off + 8);
                    String alias = Win32.fromWide(full, off + 28, 257);
                    int type = full.get(JAVA_INT, off + 1128);
                    int flags = full.get(JAVA_BYTE, off + 1152) & 0xff;
                    boolean hw = (flags & 1) != 0;
                    boolean filter = (flags & 2) != 0;
                    String kind;
                    if (alias.toLowerCase().startsWith("tailscale")) kind = "tailscale";
                    else if (!hw || filter) continue;
                    else if (type == 71) kind = "wifi";
                    else if (type == 6) kind = "ether";
                    else continue;

                    String name = netName(alias);
                    boolean clash = false;
                    for (Net n : nets) if (n.name.equals(name)) { clash = true; break; }
                    if (clash) name = name + "-" + Integer.toUnsignedString(idx);
                    int rxId = reg.addFmt(1, "n." + name + ".rx");
                    int txId = reg.addFmt(1, "n." + name + ".tx");
                    int rxtId = reg.addFmt(1, "n." + name + ".rxtot");
                    int txtId = reg.addFmt(1, "n." + name + ".txtot");
                    nets.add(new Net(luid, idx, name, kind, rxId, txId, rxtId, txtId));
                }
            } finally {
                Win32.FREE_MIB_TABLE.invokeExact(tbl);
            }
        } catch (Throwable t) { /* ignore */ }
    }

    private double queryCpuMhz(int n) {
        if (Win32.CALL_NT_POWER_INFO == null) return Double.NaN;
        try (Arena a = Arena.ofConfined()) {
            int sz = n * Win32.PROC_POWER_INFO_SIZE;
            MemorySegment buf = a.allocate(sz, 4);
            int st = (int) Win32.CALL_NT_POWER_INFO.invokeExact(
                    Win32.ProcessorInformation, MemorySegment.NULL, 0, buf, sz);
            if (st != 0) return Double.NaN;
            double sum = 0;
            int k = 0;
            for (int i = 0; i < n; i++) {
                int mhz = buf.get(JAVA_INT, (long) i * Win32.PROC_POWER_INFO_SIZE + 8);
                if (mhz > 0) {
                    sum += Integer.toUnsignedLong(mhz);
                    k++;
                }
            }
            return k > 0 ? sum / k : Double.NaN;
        } catch (Throwable t) {
            return Double.NaN;
        }
    }

    private void sampleBattery(Series.Sample s) {
        if (battIds == null) return;
        try {
            pwrStat.fill((byte) 0);
            if ((int) Win32.GET_SYS_POWER_STATUS.invokeExact(pwrStat) == 0) return;
            int ac = pwrStat.get(JAVA_BYTE, 0) & 0xff;
            int pct = pwrStat.get(JAVA_BYTE, 2) & 0xff;
            int life = pwrStat.get(JAVA_INT, 4);
            if (pct <= 100) s.set(battIds[0], pct);
            if (ac <= 1) s.set(battIds[1], ac);
            if (life != -1 && ac == 0) s.set(battIds[2], Integer.toUnsignedLong(life) / 60L);
        } catch (Throwable t) { /* ignore */ }
    }

    @Override
    public void sensorList(Codec.Buf out, Series.Sample s) {
        // No sensors without kernel driver/WMI admin rights on Windows.
    }

    @Override
    public void info(Codec.Buf out) {
        out.str8("os=windows\n");
        fs.info(out);
        out.str8("cpu=" + cpuName + "\ncores=" + ncores + "\nboot=" + boot + "\n");
        List<String[]> addrs = Sys.ipv4Addrs();
        for (Net n : nets) {
            if (!n.seen) continue;
            out.str8("if." + n.name + "=" + n.kind + "\n");
            String idxStr = Integer.toUnsignedString(n.index);
            for (String[] p : addrs) {
                if (p[0].equals(idxStr)) {
                    out.str8("addr." + n.name + "=" + p[1] + "\n");
                    break;
                }
            }
        }
    }

    @Override
    public Shared shared() {
        return shared;
    }

    @Override
    public void close() {
        for (Disk d : disks) Win32.closeHandle(d.handle);
        disks.clear();
        arena.close();
    }
}
