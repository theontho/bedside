package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;
import java.util.ArrayList;

import static java.lang.foreign.ValueLayout.*;

/**
 * macOS sampler (collect_macos.zig; Apple Silicon and Intel), no sudo, no
 * subprocesses.
 *
 * - CPU: host_processor_info ticks per core; E/P cluster averages.
 * - Memory: host_statistics64, vm.swapusage, swap in/out and page-in rates.
 * - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
 *   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
 * - Disk: IOBlockStorageDriver "Statistics".
 * - Power and GPU: IOReport "Energy Model" and "GPU Stats"; SMC PSTR or the
 *   battery's SystemLoad for whole-machine power.
 * - Temperatures: IOHIDEventSystem sensors every 10 s; fans from the SMC.
 *
 * Every CF object this class creates or copies is released (keys made once
 * in the constructor, on close). Native buffers are allocated once and reused
 * between samples.
 */
public final class CollectMacos implements Collector {
    static final int MAX_CORES = 64, MAX_NETS = 8, MAX_DISKS = 4, MAX_TEMPS = 16, MAX_FANS = 4;
    static final long NS = 1_000_000_000L;
    static final long IOR_EVERY_NS = 3900L * 1_000_000L;

    public static Collector create(Series.Registry reg) {
        return new CollectMacos(reg);
    }

    // ------------------------------------------------------------ profiling (bench-sample)

    public static final long[] PROF_NS = new long[10];
    public static final String[] PROF_NAMES = {"scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"};
    private static final MethodHandle CLOCK_GETTIME = Native.fn("clock_gettime",
            FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS));
    private final MemorySegment ts;

    private long cpuNs() {
        try {
            int r = (int) CLOCK_GETTIME.invokeExact(16 /* CLOCK_THREAD_CPUTIME_ID */, ts);
        } catch (Throwable t) {
            return 0;
        }
        return ts.get(JAVA_LONG, 0) * NS + ts.get(JAVA_LONG, 8);
    }

    private long pt;

    private void mark(int slot) {
        long n = cpuNs();
        PROF_NS[slot] += n - pt;
        pt = n;
    }

    // ------------------------------------------------------------ state

    static String name32(String s) {
        return Sys.utf8Prefix(s, 32);
    }

    static final class Net {
        String name = "", kind = "";
        int index;
        int rx, tx, rxt, txt;
        boolean hasPrev;
        long prevI, prevO;
        boolean seen;
    }

    static final class Disk {
        int obj;
        String name = "";
        int r, w, u;
        long[] prev;
    }

    static final int T_CPU = 0, T_GPU = 1, T_SSD = 2, T_BATT = 3;

    record Temp(MemorySegment svc, int kind) {}

    /** An SMC key in the sensors panel (enumerated on the first request). */
    static final class SmcKey {
        int key;
        int[] info;
        String group, what;
        double value = Double.NaN;
        boolean rail;
    }

    /**
     * A reading worth listing: absent temperature sensors read 0 or a few
     * degrees, rails at 0 are off or unused, and round values of 100 W or
     * more, huge voltages or currents are limits or flags.
     */
    static boolean smcPlausible(char kind, double v) {
        switch (kind) {
            case 'T': return v > 10 && v < 150;
            case 'P': return v != 0 && Math.abs(v) < 400 && !(Math.abs(v) >= 100 && v == Sys.round(v));
            case 'V': return v != 0 && Math.abs(v) <= 60;
            default: return v != 0 && Math.abs(v) <= 40;
        }
    }

    private final Series.Registry reg;
    private final Shared shared = new Shared();
    private final Arena arena = Arena.ofShared();
    private final int host;
    private final int task;
    private long page = 16384;
    private int ncores = 0;
    private int nE = 0;
    private String cpuName = "";
    private final Fs fs = new Fs();
    private Darwin.Smc smc;
    private int[] smcSys;
    private int smcDispKey = 0;
    private int[] smcDisp;
    private int agx = 0;
    private final MemorySegment kPerf, kGin, kGalloc;
    private final long[][] prev = new long[MAX_CORES][4];
    private final long[][] cur = new long[MAX_CORES][4];
    private boolean havePrev = false;
    private boolean hasPrevVm = false;
    private long prevSwapins, prevSwapouts, prevPageins;
    private long prevNs = 0;
    private long memTotal = 0;
    private final Net[] nets = new Net[MAX_NETS];
    private int nnets = 0;
    private final Disk[] disks = new Disk[MAX_DISKS];
    private int ndisks = 0;
    private Arena rtArena = Arena.ofShared();
    private MemorySegment rtbuf;
    private long lastScan = 0;
    private boolean sysFromSmc = false;
    private long lastSlow = 0;
    private long lastProcs = 0;
    private final Darwin.PidList pids = new Darwin.PidList();
    // fans and battery power, every 10 s
    private final int[][] fanInfo = new int[MAX_FANS][];
    private final int[] fanIds = new int[MAX_FANS];
    private final double[] fanMax = {Double.NaN, Double.NaN, Double.NaN, Double.NaN};
    private final double[] fanMin = {Double.NaN, Double.NaN, Double.NaN, Double.NaN};
    private final double[] fanLast = {Double.NaN, Double.NaN, Double.NaN, Double.NaN};
    private int nfans = 0;
    private int battWId = -1;
    private double battWLast = Double.NaN;
    // sensors panel
    private final ArrayList<SmcKey> smcList = new ArrayList<>();
    private boolean smcEnumerated = false;
    private long smcTempsNs = 0;
    private int smcTcur = 0, smcRcur = 0;
    // IOReport
    private Darwin.IOReport ior;
    private MemorySegment iorSub = MemorySegment.NULL, iorChans = MemorySegment.NULL,
            iorSubbed = MemorySegment.NULL, iorPrev = MemorySegment.NULL;
    private long iorPrevNs = 0;
    /** cpu gpu ane dram W, gpu util % (NaN: none) */
    private final double[] powerLast = {Double.NaN, Double.NaN, Double.NaN, Double.NaN, Double.NaN};
    private final int[] powerIds = new int[5];
    // temperatures
    private Darwin.Hid hid;
    private Darwin.SC sc;
    private boolean scTried = false;
    private MemorySegment hidClient = MemorySegment.NULL, hidServices = MemorySegment.NULL;
    private final Temp[] temps = new Temp[MAX_TEMPS];
    private int ntemps = 0;
    private final double[] tempLast = {Double.NaN, Double.NaN, Double.NaN, Double.NaN};
    // battery
    private int batt = 0;
    private int thermalToken = -1;
    private boolean hasThermal = false;

    // CF keys, made once (released on close)
    private final MemorySegment kStats, kBytesR, kBytesW, kTimeR, kTimeW, kBsd, kTelemetry, kSysLoad, kCurCap,
            kMaxCap, kExt, kChannels, kProduct, kProtoChars, kPhysIc;
    private MemorySegment bVoltage, bAmperage, bCycles, bDesignCycles, bToEmpty, bToFull, bCharging, bFull,
            bData, bDesignCap, bRawMax, bNominal, bAdapter, bWatts, bTemp;

    // ids
    private final int idCpu, idUsr, idSys, idNice, idCpuE, idCpuP, idLoad1, idLoad5, idLoad15, idMtotal, idMavail,
            idMused, idMcache, idMapp, idMwired, idMcomp, idMfree, idSwtotal, idSwused, idSwin, idSwout, idMajflt,
            idProcs, idPCpu, idPGpu, idPAne, idPDram, idPSys, idPDisp, idGmem, idGmemt, idGpuU, idBatt, idAc, idThermal;
    private final int[] idAg = new int[3];
    private final int[] idT = new int[4];
    private final int[] coreIds = new int[MAX_CORES];

    // reusable native buffers
    private final MemorySegment ncpuSeg, pinfoSeg, cntSeg, vmSeg, vmCnt, xsw, lenSeg, loads, nameBuf, ifName,
            notifyState, mibRt, zSwapusage, zIOService;

    private CollectMacos(Series.Registry reg) {
        this.reg = reg;
        ts = arena.allocate(16, 8);
        ncpuSeg = arena.allocate(4, 4);
        pinfoSeg = arena.allocate(8, 8);
        cntSeg = arena.allocate(4, 4);
        vmSeg = arena.allocate(Darwin.Vm.SIZE, 8);
        vmCnt = arena.allocate(4, 4);
        xsw = arena.allocate(Darwin.XSW_SIZE, 8);
        lenSeg = arena.allocate(8, 8);
        loads = arena.allocate(24, 8);
        nameBuf = arena.allocate(64);
        ifName = arena.allocate(32);
        notifyState = arena.allocate(8, 8);
        mibRt = arena.allocate(24, 4);
        int[] mib = {4, 17, 0, 0, 6, 0}; // CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0
        for (int i = 0; i < 6; i++) mibRt.setAtIndex(JAVA_INT, i, mib[i]);
        zSwapusage = Native.cstr(arena, "vm.swapusage");
        zIOService = Native.cstr(arena, "IOService");
        rtbuf = rtArena.allocate(64 * 1024);
        for (int i = 0; i < MAX_NETS; i++) nets[i] = new Net();

        host = Darwin.machHostSelf();
        task = Darwin.machTaskSelf();
        kStats = Darwin.cfstr("Statistics");
        kBytesR = Darwin.cfstr("Bytes (Read)");
        kBytesW = Darwin.cfstr("Bytes (Write)");
        kTimeR = Darwin.cfstr("Total Time (Read)");
        kTimeW = Darwin.cfstr("Total Time (Write)");
        kBsd = Darwin.cfstr("BSD Name");
        kTelemetry = Darwin.cfstr("PowerTelemetryData");
        kSysLoad = Darwin.cfstr("SystemLoad");
        kCurCap = Darwin.cfstr("CurrentCapacity");
        kMaxCap = Darwin.cfstr("MaxCapacity");
        kExt = Darwin.cfstr("ExternalConnected");
        kChannels = Darwin.cfstr("IOReportChannels");
        kProduct = Darwin.cfstr("Product");
        kProtoChars = Darwin.cfstr("Protocol Characteristics");
        kPhysIc = Darwin.cfstr("Physical Interconnect");

        Long pg = Darwin.sysctlInt("hw.pagesize", 8);
        page = pg == null ? 16384 : pg;
        Long mt = Darwin.sysctlInt("hw.memsize", 8);
        memTotal = mt == null ? 0 : mt;
        Long nc = Darwin.sysctlInt("hw.ncpu", 4);
        ncores = (int) Math.min(nc == null ? 1 : Integer.toUnsignedLong((int) (long) nc), MAX_CORES);
        // On Apple Silicon the efficiency cores come first.
        Long npl = Darwin.sysctlInt("hw.nperflevels", 4);
        if ((npl == null ? 1 : Integer.toUnsignedLong((int) (long) npl)) > 1) {
            Long ne = Darwin.sysctlInt("hw.perflevel1.logicalcpu", 4);
            nE = ne == null ? 0 : (int) (long) ne;
        }
        String brand = Darwin.sysctlStr("machdep.cpu.brand_string", 128);
        cpuName = name32(brand == null ? "Mac" : brand);

        idCpu = reg.add("cpu", 10);
        idUsr = reg.add("cpu.usr", 1);
        idSys = reg.add("cpu.sys", 1);
        idNice = reg.add("cpu.nice", 1);
        idCpuE = reg.add("cpu.e", 1);
        idCpuP = reg.add("cpu.p", 1);
        idLoad1 = reg.add("load1", 100);
        idLoad5 = reg.add("load5", 100);
        idLoad15 = reg.add("load15", 100);
        idMtotal = reg.add("mem.total", 1);
        idMavail = reg.add("mem.avail", 1);
        idMused = reg.add("mem.used", 1);
        idMcache = reg.add("mem.cache", 1);
        idMapp = reg.add("mem.app", 1);
        idMwired = reg.add("mem.wired", 1);
        idMcomp = reg.add("mem.comp", 1);
        idMfree = reg.add("mem.free", 1);
        idSwtotal = reg.add("swap.total", 1);
        idSwused = reg.add("swap.used", 1);
        idSwin = reg.add("swap.in", 1);
        idSwout = reg.add("swap.out", 1);
        idMajflt = reg.add("majflt", 1);
        idProcs = reg.add("procs", 1);
        idAg[0] = reg.add("ag.claude", 1);
        idAg[1] = reg.add("ag.codex", 1);
        idAg[2] = reg.add("ag.node", 1);
        idPCpu = reg.add("p.cpu", 10);
        idPGpu = reg.add("p.gpu", 10);
        idPAne = reg.add("p.ane", 10);
        idPDram = reg.add("p.dram", 10);
        idPSys = reg.add("p.sys", 10);
        idPDisp = reg.add("p.display", 10);
        idGmem = reg.add("m0.mem", 1);
        idGmemt = reg.add("m0.memt", 1);
        idGpuU = reg.add("m0.u", 1);
        idT[0] = reg.add("t.cpu", 1);
        idT[1] = reg.add("m0.t", 1);
        idT[2] = reg.add("t.ssd", 1);
        idT[3] = reg.add("t.batt", 1);
        idBatt = reg.add("batt", 1);
        idAc = reg.add("ac", 1);
        idThermal = reg.add("thermal", 1);
        for (int i = 0; i < ncores; i++) coreIds[i] = reg.addFmt(1, "c." + i);
        powerIds[0] = idPCpu;
        powerIds[1] = idPGpu;
        powerIds[2] = idPAne;
        powerIds[3] = idPDram;
        powerIds[4] = idGpuU;
        initIOReport();
        initTemps();
        batt = Darwin.ioServiceGetMatchingService(Darwin.ioServiceMatching("AppleSmartBattery"));
        initSmc();
        bVoltage = Darwin.cfstr("Voltage");
        bAmperage = Darwin.cfstr("Amperage");
        bCycles = Darwin.cfstr("CycleCount");
        bDesignCycles = Darwin.cfstr("DesignCycleCount9C");
        bToEmpty = Darwin.cfstr("AvgTimeToEmpty");
        bToFull = Darwin.cfstr("AvgTimeToFull");
        bCharging = Darwin.cfstr("IsCharging");
        bFull = Darwin.cfstr("FullyCharged");
        bData = Darwin.cfstr("BatteryData");
        bDesignCap = Darwin.cfstr("DesignCapacity");
        bRawMax = Darwin.cfstr("AppleRawMaxCapacity");
        bNominal = Darwin.cfstr("NominalChargeCapacity");
        bAdapter = Darwin.cfstr("AdapterDetails");
        bWatts = Darwin.cfstr("Watts");
        bTemp = Darwin.cfstr("Temperature");
        if (batt != 0) battWId = reg.add("batt.w", 10);
        initFans();
        agx = Darwin.ioServiceGetMatchingService(Darwin.ioServiceMatching("AGXAccelerator"));
        kPerf = Darwin.cfstr("PerformanceStatistics");
        kGin = Darwin.cfstr("In use system memory");
        kGalloc = Darwin.cfstr("Alloc system memory");
        try (Arena a = Arena.ofConfined()) {
            MemorySegment tok = a.allocate(4);
            if (Darwin.notifyRegisterCheck(Native.cstr(a, "com.apple.system.thermalpressurelevel"), tok) == 0) {
                thermalToken = tok.get(JAVA_INT, 0);
                hasThermal = true;
            }
        }
        scan();
        // init just scanned: the first sample need not scan again
        lastScan = Sys.monoNs();
    }

    @Override
    public Shared shared() {
        return shared;
    }

    @Override
    public void close() {
        for (int i = 0; i < ndisks; i++) Darwin.ioObjectRelease(disks[i].obj);
        ndisks = 0;
        if (batt != 0) Darwin.ioObjectRelease(batt);
        batt = 0;
        if (agx != 0) Darwin.ioObjectRelease(agx);
        agx = 0;
        if (smc != null) smc.close();
        smc = null;
        Darwin.cfRelease(iorPrev);
        Darwin.cfRelease(iorSub);
        Darwin.cfRelease(iorChans);
        Darwin.cfRelease(iorSubbed);
        iorPrev = iorSub = iorChans = iorSubbed = MemorySegment.NULL;
        ior = null;
        Darwin.cfRelease(hidServices);
        Darwin.cfRelease(hidClient);
        hidServices = hidClient = MemorySegment.NULL;
        hid = null;
        ntemps = 0;
        if (hasThermal) Darwin.notifyCancel(thermalToken);
        hasThermal = false;
        for (MemorySegment k : new MemorySegment[] {kStats, kBytesR, kBytesW, kTimeR, kTimeW, kBsd, kTelemetry, kSysLoad,
                kCurCap, kMaxCap, kExt, kChannels, kProduct, kProtoChars, kPhysIc, kPerf, kGin, kGalloc,
                bVoltage, bAmperage, bCycles, bDesignCycles, bToEmpty, bToFull, bCharging, bFull, bData, bDesignCap,
                bRawMax, bNominal, bAdapter, bWatts, bTemp}) Darwin.cfRelease(k);
        pids.close();
        // mach_host_self() returned a send right
        Darwin.machPortDeallocate(task, host);
    }

    // ------------------------------------------------------------ setup

    static boolean wantChannel(String name) {
        if (name.contains("DTL")) return false;
        return name.equals("CPU Energy") || name.equals("GPU Energy") || name.equals("GPUPH") || name.startsWith("ANE")
                || name.startsWith("DRAM") || name.equals("GPU0");
    }

    static double energyJ(double v, String unit) {
        if (unit.equals("mJ")) return v / 1e3;
        if (unit.equals("uJ")) return v / 1e6;
        if (unit.equals("nJ")) return v / 1e9;
        return v / 1e3;
    }

    private void initIOReport() {
        Darwin.IOReport r = Darwin.IOReport.load();
        if (r == null) return;
        String[][] groups = {{"Energy Model", null}, {"GPU Stats", "GPU Performance States"}};
        MemorySegment chans = MemorySegment.NULL;
        for (String[] g : groups) {
            MemorySegment g0 = Darwin.cfstr(g[0]);
            MemorySegment g1 = g[1] != null ? Darwin.cfstr(g[1]) : MemorySegment.NULL;
            try {
                MemorySegment ch = r.copyChannelsInGroup(g0, g1);
                if (Darwin.isNull(ch)) continue;
                try {
                    if (Darwin.isNull(chans)) chans = Darwin.dictCreateMutableCopy(Darwin.dictCount(ch), ch);
                    else r.mergeChannels(chans, ch);
                } finally {
                    Darwin.cfRelease(ch);
                }
            } finally {
                Darwin.cfRelease(g0);
                Darwin.cfRelease(g1);
            }
        }
        if (Darwin.isNull(chans)) return;
        MemorySegment all = chans;
        try {
            // Subscribe only to the channels we read: sampling cost scales with
            // the channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
            MemorySegment ch = Darwin.dictCreateMutableCopy(0, all);
            if (Darwin.isNull(ch)) return;
            boolean ok = false;
            try {
                MemorySegment arr = Darwin.dictGet(all, kChannels);
                if (!Darwin.isNull(arr)) {
                    MemorySegment keep = Darwin.arrayCreateMutable();
                    if (Darwin.isNull(keep)) return;
                    try {
                        long n = Darwin.arrayCount(arr);
                        for (long i = 0; i < n; i++) {
                            MemorySegment it = Darwin.arrayGet(arr, i);
                            if (Darwin.isNull(it)) continue;
                            String name = Darwin.cfToStr(r.channelName(it), 64);
                            if (wantChannel(name)) Darwin.arrayAppend(keep, it);
                        }
                        Darwin.dictSet(ch, kChannels, keep);
                    } finally {
                        Darwin.cfRelease(keep);
                    }
                }
                MemorySegment subbedP = arena.allocate(ADDRESS);
                subbedP.set(ADDRESS, 0, MemorySegment.NULL);
                MemorySegment sub = r.createSubscription(ch, subbedP);
                MemorySegment subbed = subbedP.get(ADDRESS, 0);
                if (Darwin.isNull(sub)) {
                    Darwin.cfRelease(subbed);
                    return;
                }
                ok = true;
                ior = r;
                iorSub = sub;
                iorChans = ch;
                iorSubbed = subbed;
            } finally {
                if (!ok) Darwin.cfRelease(ch);
            }
        } finally {
            Darwin.cfRelease(all);
        }
    }

    /**
     * Sensor product name -> kind, for Apple Silicon generations seen so
     * far; -1 when none.
     */
    static int classifyTemp(String name) {
        if (name.startsWith("PMU tdie") || name.contains("ACC MTR Temp")) return T_CPU;
        if (name.startsWith("GPU MTR Temp")) return T_GPU;
        if (name.startsWith("PMU TP") && name.length() > 6 && name.charAt(name.length() - 1) == 'g') return T_GPU;
        if (name.startsWith("NAND")) return T_SSD;
        if (name.equals("gas gauge battery")) return T_BATT;
        return -1;
    }

    /** A HID temperature worth keeping (NaN fails every comparison). */
    static boolean plausibleTemp(double v) {
        return v > 0 && v <= 150;
    }

    private void initTemps() {
        Darwin.Hid h = Darwin.Hid.load();
        if (h == null) return;
        MemorySegment cl = h.clientCreate();
        if (Darwin.isNull(cl)) return;
        boolean ok = false;
        try {
            MemorySegment match = Darwin.dictCreateMutable();
            if (Darwin.isNull(match)) return;
            try {
                MemorySegment np = Darwin.numberCreateI32(0xff00);
                if (Darwin.isNull(np)) return;
                try {
                    MemorySegment nu = Darwin.numberCreateI32(5);
                    if (Darwin.isNull(nu)) return;
                    try {
                        MemorySegment kp = Darwin.cfstr("PrimaryUsagePage");
                        MemorySegment ku = Darwin.cfstr("PrimaryUsage");
                        Darwin.dictSet(match, kp, np);
                        Darwin.dictSet(match, ku, nu);
                        Darwin.cfRelease(kp);
                        Darwin.cfRelease(ku);
                    } finally {
                        Darwin.cfRelease(nu);
                    }
                } finally {
                    Darwin.cfRelease(np);
                }
                h.setMatching(cl, match);
            } finally {
                Darwin.cfRelease(match);
            }
            MemorySegment svcs = h.copyServices(cl);
            if (Darwin.isNull(svcs)) return;
            ok = true;
            hid = h;
            hidClient = cl;
            hidServices = svcs;
            // Keep a handful of sensors per kind: reading each one is an IPC.
            int[] per = new int[4];
            long n = Darwin.arrayCount(svcs);
            for (long i = 0; i < n; i++) {
                MemorySegment s = Darwin.arrayGet(svcs, i);
                if (Darwin.isNull(s)) continue;
                MemorySegment p = h.serviceCopyProperty(s, kProduct);
                if (Darwin.isNull(p)) continue;
                String name;
                try {
                    name = Darwin.cfToStr(p, 96);
                } finally {
                    Darwin.cfRelease(p);
                }
                int kind = classifyTemp(name);
                if (kind < 0) continue;
                int cap = kind == T_CPU ? 6 : kind == T_GPU ? 4 : 1;
                if (per[kind] >= cap || ntemps == MAX_TEMPS) continue;
                per[kind]++;
                temps[ntemps++] = new Temp(s, kind);
            }
        } finally {
            if (!ok) Darwin.cfRelease(cl);
        }
    }

    /** Discover interfaces and disks (startup and every 60 s). */
    private void scan() {
        scanNets();
        if (ndisks == 0) scanDisks();
    }

    private void scanNets() {
        // interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
        ArrayList<String> wifi = new ArrayList<>(), ether = new ArrayList<>();
        if (!scTried) {
            scTried = true;
            sc = Darwin.SC.load();
        }
        if (sc != null) {
            MemorySegment all = sc.copyAll();
            if (!Darwin.isNull(all)) {
                try {
                    long n = Darwin.arrayCount(all);
                    for (long i = 0; i < n; i++) {
                        MemorySegment ifc = Darwin.arrayGet(all, i);
                        if (Darwin.isNull(ifc)) continue;
                        String bsd = Darwin.cfToStr(sc.bsdName(ifc), 32);
                        String ty = Darwin.cfToStr(sc.type(ifc), 32);
                        if (bsd.isEmpty()) continue;
                        if (ty.equals("IEEE80211") && wifi.size() < 8) wifi.add(name32(bsd));
                        else if (ty.equals("Ethernet") && ether.size() < 8) ether.add(name32(bsd));
                    }
                } finally {
                    Darwin.cfRelease(all);
                }
            }
        }
        // Tailscale: utun with an IPv4 address in 100.64.0.0/10
        String tsName = "";
        try (Arena a = Arena.ofConfined()) {
            MemorySegment head = a.allocate(ADDRESS);
            if (Darwin.getifaddrs(head) == 0) {
                MemorySegment first = head.get(ADDRESS, 0);
                try {
                    MemorySegment it = first;
                    while (!Darwin.isNull(it)) {
                        MemorySegment ifa = it.reinterpret(56);
                        MemorySegment sa = ifa.get(ADDRESS, 24);
                        if (!Darwin.isNull(sa)) {
                            MemorySegment s = sa.reinterpret(16);
                            if ((s.get(JAVA_BYTE, 1) & 0xff) == Darwin.AF_INET) {
                                String nm = Native.fromC(ifa.get(ADDRESS, 8), 256);
                                int a0 = s.get(JAVA_BYTE, 4) & 0xff, a1 = s.get(JAVA_BYTE, 5) & 0xff;
                                if (nm != null && nm.startsWith("utun") && a0 == 100 && (a1 & 0xc0) == 64) tsName = name32(nm);
                            }
                        }
                        it = ifa.get(ADDRESS, 0);
                    }
                } finally {
                    Darwin.freeifaddrs(first);
                }
            }
        }
        for (int i = 0; i < nnets; i++) nets[i].seen = false;
        int len = rtLoad();
        if (len < 0) return;
        int pos = 0;
        long[] e = new long[4];
        while ((pos = rtNext(len, pos, e)) >= 0) {
            int index = (int) e[0];
            MemorySegment r = Darwin.ifIndexToName(index, ifName);
            if (Darwin.isNull(r)) continue;
            String name = Native.fromC(ifName, 32);
            String kind = null;
            if (!tsName.isEmpty() && name.equals(tsName)) kind = "tailscale";
            if (kind == null) for (String w : wifi) if (w.equals(name)) { kind = "wifi"; break; }
            if (kind == null) for (String w : ether) if (w.equals(name)) { kind = "ether"; break; }
            if (kind == null) continue;
            // only interfaces that are up and have carried traffic
            if ((e[1] & 1) == 0 || (e[2] == 0 && e[3] == 0)) continue;
            Net found = null;
            for (int i = 0; i < nnets; i++) if (nets[i].name.equals(name)) found = nets[i];
            if (found != null) {
                found.seen = true;
                found.index = index;
                continue;
            }
            if (nnets == MAX_NETS) continue;
            Net n = new Net();
            nets[nnets] = n;
            n.index = index;
            n.seen = true;
            n.name = name32(name);
            n.kind = name32(kind);
            try {
                n.rx = reg.addFmt(1, "n." + name + ".rx");
                n.tx = reg.addFmt(1, "n." + name + ".tx");
                n.rxt = reg.addFmt(1, "n." + name + ".rxtot");
                n.txt = reg.addFmt(1, "n." + name + ".txtot");
            } catch (VErr x) {
                continue;
            }
            nnets++;
        }
    }

    private void scanDisks() {
        int iter = Darwin.ioServiceGetMatchingServices(Darwin.ioServiceMatching("IOBlockStorageDriver"));
        if (iter == 0) return;
        try {
            while (true) {
                int obj = Darwin.ioIteratorNext(iter);
                if (obj == 0) break;
                String nm = "";
                int child = Darwin.ioRegistryEntryGetChildEntry(obj, zIOService);
                if (child != 0) {
                    MemorySegment p = Darwin.ioRegistryEntryCreateCFProperty(child, kBsd);
                    if (!Darwin.isNull(p)) {
                        nm = Darwin.cfToStr(p, 32);
                        Darwin.cfRelease(p);
                    }
                    Darwin.ioObjectRelease(child);
                }
                // physical disks only: skip disk images ("Virtual Interface") and idle readers
                if (nm.isEmpty() || ndisks == MAX_DISKS || isVirtual(obj) || !diskHasIo(obj)) {
                    Darwin.ioObjectRelease(obj);
                    continue;
                }
                Disk dk = new Disk();
                disks[ndisks] = dk;
                dk.obj = obj;
                dk.name = name32(nm);
                dk.r = reg.addFmt(1, "d." + nm + ".r");
                dk.w = reg.addFmt(1, "d." + nm + ".w");
                dk.u = reg.addFmt(1, "d." + nm + ".u");
                ndisks++;
            }
        } finally {
            Darwin.ioObjectRelease(iter);
        }
    }

    /**
     * NET_RT_IFLIST2 into rtbuf, grown to what sysctl says it needs (a fixed
     * 64 KiB lost every network series on hosts with many interfaces).
     * Returns the length, or -1.
     */
    private int rtLoad() {
        lenSeg.set(JAVA_LONG, 0, 0);
        if (Darwin.sysctl(mibRt, 6, MemorySegment.NULL, lenSeg, MemorySegment.NULL, 0) == 0) {
            long need = lenSeg.get(JAVA_LONG, 0);
            if (need > rtbuf.byteSize()) {
                Arena old = rtArena;
                rtArena = Arena.ofShared();
                rtbuf = rtArena.allocate(need + need / 4);
                old.close();
            }
        }
        lenSeg.set(JAVA_LONG, 0, rtbuf.byteSize());
        if (Darwin.sysctl(mibRt, 6, rtbuf, lenSeg, MemorySegment.NULL, 0) != 0) return -1;
        return (int) lenSeg.get(JAVA_LONG, 0);
    }

    /**
     * The next RTM_IFINFO2 message (struct if_msghdr2 with struct if_data64
     * at offset 32: ibytes at +64, obytes at +72) at or after `pos`: fills
     * e = {index, flags, ibytes, obytes} and returns the position after it,
     * or -1 at the end.
     */
    private int rtNext(int len, int pos, long[] e) {
        while (pos + 4 <= len) {
            int mlen = rtbuf.get(JAVA_SHORT_UNALIGNED, pos) & 0xffff;
            if (mlen < 4 || mlen > len - pos) return -1;
            int at = pos;
            pos += mlen;
            if ((rtbuf.get(JAVA_BYTE, at + 3) & 0xff) != 0x12 || mlen < 32 + 80) continue; // RTM_IFINFO2
            e[1] = Integer.toUnsignedLong(rtbuf.get(JAVA_INT_UNALIGNED, at + 8));
            e[0] = rtbuf.get(JAVA_SHORT_UNALIGNED, at + 12) & 0xffff;
            e[2] = rtbuf.get(JAVA_LONG_UNALIGNED, at + 32 + 64);
            e[3] = rtbuf.get(JAVA_LONG_UNALIGNED, at + 32 + 72);
            return pos;
        }
        return -1;
    }

    private boolean isVirtual(int obj) {
        MemorySegment pc = Darwin.ioRegistryEntrySearchCFProperty(obj, zIOService, kProtoChars, 3);
        if (Darwin.isNull(pc)) return false;
        try {
            if (Darwin.cfGetTypeId(pc) != Darwin.DICTIONARY_TYPE) return false;
            return Darwin.cfToStr(Darwin.dictGet(pc, kPhysIc), 64).equals("Virtual Interface");
        } finally {
            Darwin.cfRelease(pc);
        }
    }

    private boolean diskHasIo(int obj) {
        long[] st = diskStats(obj);
        return st != null && (st[0] != 0 || st[1] != 0);
    }

    private static long nonNeg(Long v) {
        return v == null ? 0 : Math.max(v, 0);
    }

    private long[] diskStats(int obj) {
        MemorySegment p = Darwin.ioRegistryEntryCreateCFProperty(obj, kStats);
        if (Darwin.isNull(p)) return null;
        try {
            if (Darwin.cfGetTypeId(p) != Darwin.DICTIONARY_TYPE) return null;
            long r = nonNeg(Darwin.dictI64(p, kBytesR));
            long w = nonNeg(Darwin.dictI64(p, kBytesW));
            long tr = nonNeg(Darwin.dictI64(p, kTimeR));
            long tw = nonNeg(Darwin.dictI64(p, kTimeW));
            return new long[] {r, w, Parse.satAddU(tr, tw)};
        } finally {
            Darwin.cfRelease(p);
        }
    }

    // ------------------------------------------------------------ sampling

    @Override
    public void sample(Series.Sample s) {
        long nowNs = Sys.monoNs();
        double dt = prevNs > 0 ? (double) (nowNs - prevNs) / 1e9 : 0;
        prevNs = nowNs;
        shared.dtS = dt;
        shared.busyUs = 0;
        shared.pkgW = Double.NaN;
        java.util.Arrays.fill(shared.gpuW, Double.NaN);
        pt = cpuNs();
        if (nowNs - lastScan > 60 * NS) {
            lastScan = nowNs;
            try {
                scan();
            } catch (VErr e) {
                // as Zig: scan() catch {}
            }
        }
        mark(0);
        sampleCpu(s);
        if (Darwin.getloadavg(loads, 3) == 3) {
            s.setF(idLoad1, 100, loads.getAtIndex(JAVA_DOUBLE, 0));
            s.setF(idLoad5, 100, loads.getAtIndex(JAVA_DOUBLE, 1));
            s.setF(idLoad15, 100, loads.getAtIndex(JAVA_DOUBLE, 2));
        }
        mark(1);
        sampleMem(s, dt);
        mark(2);
        sampleNet(s, dt);
        mark(3);
        sampleDisk(s, dt);
        fs.sample(reg, s, nowNs);
        mark(4);
        // IOReport sampling costs ~4.5 ms of CPU, so it runs every 4 s;
        // counters are cumulative, so energy stays exact.
        if (iorPrevNs == 0 || nowNs - iorPrevNs >= IOR_EVERY_NS) samplePower(nowNs);
        for (int i = 0; i < 5; i++) if (!Double.isNaN(powerLast[i])) s.setF(powerIds[i], i == 4 ? 1 : 10, powerLast[i]);
        shared.pkgW = powerLast[0];
        shared.gpuW[0] = powerLast[1];
        mark(5);
        // SMC first: the battery's SystemLoad is the fallback when PSTR
        // is missing or fails to read this sample
        sampleSmc(s);
        sampleBattery(s);
        sampleGpuMem(s);
        mark(6);
        if (nowNs - lastSlow >= 10 * NS || lastSlow == 0) {
            lastSlow = nowNs;
            readTemps();
            readFans();
            battWLast = batteryWatts();
        }
        for (int k = 0; k < nfans; k++) if (!Double.isNaN(fanLast[k])) s.setF(fanIds[k], 1, fanLast[k]);
        if (battWId >= 0 && !Double.isNaN(battWLast)) s.setF(battWId, 10, battWLast);
        for (int i = 0; i < 4; i++) if (!Double.isNaN(tempLast[i])) s.setF(idT[i], 1, tempLast[i]);
        mark(7);
        if (hasThermal && Darwin.notifyGetState(thermalToken, notifyState) == 0) {
            long st = notifyState.get(JAVA_LONG, 0);
            s.set(idThermal, Long.compareUnsigned(st, 100) < 0 ? st : 100);
        }
        mark(8);
        if (nowNs - lastProcs >= 30 * NS || lastProcs == 0) {
            lastProcs = nowNs;
            scanProcs(s);
        }
        mark(9);
    }

    private void sampleCpu(Series.Sample s) {
        if (Darwin.hostProcessorInfo(host, Darwin.PROCESSOR_CPU_LOAD_INFO, ncpuSeg, pinfoSeg, cntSeg) != 0) return;
        MemorySegment arrP = pinfoSeg.get(ADDRESS, 0);
        if (Darwin.isNull(arrP)) return;
        long cnt = Integer.toUnsignedLong(cntSeg.get(JAVA_INT, 0));
        MemorySegment arr = arrP.reinterpret(cnt * 4);
        try {
            int n = (int) Math.min(Integer.toUnsignedLong(ncpuSeg.get(JAVA_INT, 0)), ncores);
            n = (int) Math.min(n, cnt / 4);
            for (int i = 0; i < n; i++) {
                for (int k = 0; k < 4; k++) cur[i][k] = Integer.toUnsignedLong(arr.getAtIndex(JAVA_INT, i * 4L + k));
            }
            if (havePrev) {
                long[] tot = new long[4];
                double gEb = 0, gEa = 0, gPb = 0, gPa = 0;
                for (int i = 0; i < n; i++) {
                    long[] dl = new long[4];
                    long all = 0;
                    for (int k = 0; k < 4; k++) {
                        // u32 counters wrap
                        dl[k] = (cur[i][k] - prev[i][k]) & 0xffffffffL;
                        tot[k] += dl[k];
                        all += dl[k];
                    }
                    if (all == 0) continue;
                    long busy = all - dl[2];
                    double pct = 100 * Parse.u2d(busy) / Parse.u2d(all);
                    s.setF(coreIds[i], 1, pct);
                    if (i < nE) {
                        gEb += Parse.u2d(busy);
                        gEa += Parse.u2d(all);
                    } else {
                        gPb += Parse.u2d(busy);
                        gPa += Parse.u2d(all);
                    }
                }
                long all = tot[0] + tot[1] + tot[2] + tot[3];
                if (all != 0) {
                    double f = 100 / Parse.u2d(all);
                    s.setF(idCpu, 10, Parse.u2d(all - tot[2]) * f);
                    s.setF(idUsr, 1, Parse.u2d(tot[0]) * f);
                    s.setF(idSys, 1, Parse.u2d(tot[1]) * f);
                    s.setF(idNice, 1, Parse.u2d(tot[3]) * f);
                    // ticks are 1/100 s
                    shared.busyUs = Parse.u2d(all - tot[2]) * 10000;
                }
                if (nE > 0 && gEa > 0) s.setF(idCpuE, 1, 100 * gEb / gEa);
                if (nE > 0 && gPa > 0) s.setF(idCpuP, 1, 100 * gPb / gPa);
            }
            for (int i = 0; i < n; i++) System.arraycopy(cur[i], 0, prev[i], 0, 4);
            havePrev = true;
        } finally {
            Darwin.vmDeallocate(task, arrP.address(), cnt * 4);
        }
    }

    private int vmU32(int off) {
        return vmSeg.get(JAVA_INT, off);
    }

    private long vmU32L(int off) {
        return Integer.toUnsignedLong(vmSeg.get(JAVA_INT, off));
    }

    private void sampleMem(Series.Sample s, double dt) {
        vmCnt.set(JAVA_INT, 0, Darwin.Vm.COUNT);
        if (Darwin.hostStatistics64(host, Darwin.HOST_VM_INFO64, vmSeg, vmCnt) == 0) {
            long pg = page;
            long app = Parse.satSubU(vmU32L(Darwin.Vm.INTERNAL), vmU32L(Darwin.Vm.PURGEABLE)) * pg;
            long wired = vmU32L(Darwin.Vm.WIRE) * pg;
            long compressed = vmU32L(Darwin.Vm.COMPRESSOR_PAGES) * pg;
            long used = app + wired + compressed;
            long cache = (vmU32L(Darwin.Vm.EXTERNAL) + vmU32L(Darwin.Vm.PURGEABLE)) * pg;
            s.set(idMtotal, memTotal >>> 20);
            s.set(idMused, used >>> 20);
            s.set(idMavail, Parse.satSubU(memTotal, used) >>> 20);
            s.set(idMcache, cache >>> 20);
            s.set(idMapp, app >>> 20);
            s.set(idMwired, wired >>> 20);
            s.set(idMcomp, compressed >>> 20);
            s.set(idMfree, (vmU32L(Darwin.Vm.FREE) + vmU32L(Darwin.Vm.SPECULATIVE)) * pg >>> 20);
            long swapins = vmSeg.get(JAVA_LONG, Darwin.Vm.SWAPINS);
            long swapouts = vmSeg.get(JAVA_LONG, Darwin.Vm.SWAPOUTS);
            long pageins = vmSeg.get(JAVA_LONG, Darwin.Vm.PAGEINS);
            if (hasPrevVm && dt > 0) {
                s.setF(idSwin, 1, Parse.sig(Parse.u2d(Parse.satSubU(swapins, prevSwapins)) / dt, 2));
                s.setF(idSwout, 1, Parse.sig(Parse.u2d(Parse.satSubU(swapouts, prevSwapouts)) / dt, 2));
                s.setF(idMajflt, 1, Parse.sig(Parse.u2d(Parse.satSubU(pageins, prevPageins)) / dt, 2));
            }
            prevSwapins = swapins;
            prevSwapouts = swapouts;
            prevPageins = pageins;
            hasPrevVm = true;
        }
        lenSeg.set(JAVA_LONG, 0, Darwin.XSW_SIZE);
        if (Darwin.sysctlbyname(zSwapusage, xsw, lenSeg, MemorySegment.NULL, 0) == 0) {
            s.set(idSwtotal, xsw.get(JAVA_LONG, 0) >>> 20);
            s.set(idSwused, xsw.get(JAVA_LONG, 16) >>> 20);
        }
    }

    private final long[] rtE = new long[4];

    private void sampleNet(Series.Sample s, double dt) {
        if (nnets == 0) return;
        int len = rtLoad();
        if (len < 0) return;
        int pos = 0;
        long[] e = rtE;
        while ((pos = rtNext(len, pos, e)) >= 0) {
            for (int i = 0; i < nnets; i++) {
                Net n = nets[i];
                if (n.index != (int) e[0] || !n.seen) continue;
                if (n.hasPrev && dt > 0 && Long.compareUnsigned(e[2], n.prevI) >= 0 && Long.compareUnsigned(e[3], n.prevO) >= 0) {
                    s.setF(n.rx, 1, Parse.sig(Parse.u2d(e[2] - n.prevI) / 1024 / dt, 2));
                    s.setF(n.tx, 1, Parse.sig(Parse.u2d(e[3] - n.prevO) / 1024 / dt, 2));
                }
                n.hasPrev = true;
                n.prevI = e[2];
                n.prevO = e[3];
                s.set(n.rxt, e[2] >>> 20);
                s.set(n.txt, e[3] >>> 20);
            }
        }
    }

    private void sampleDisk(Series.Sample s, double dt) {
        for (int i = 0; i < ndisks; i++) {
            Disk dk = disks[i];
            long[] c = diskStats(dk.obj);
            if (c == null) continue;
            long[] p = dk.prev;
            if (p != null && dt > 0) {
                s.setF(dk.r, 1, Parse.sig(Parse.u2d(Parse.satSubU(c[0], p[0])) / 1024 / dt, 2));
                s.setF(dk.w, 1, Parse.sig(Parse.u2d(Parse.satSubU(c[1], p[1])) / 1024 / dt, 2));
                s.setF(dk.u, 1, Math.min(100, Parse.u2d(Parse.satSubU(c[2], p[2])) / 1e7 / dt));
            }
            dk.prev = c;
        }
    }

    private void samplePower(long nowNs) {
        Darwin.IOReport r = ior;
        if (r == null) return;
        MemorySegment cur = r.createSamples(iorSub, iorChans);
        if (Darwin.isNull(cur)) return;
        MemorySegment p = iorPrev;
        long prevNs0 = iorPrevNs;
        iorPrev = cur;
        iorPrevNs = nowNs;
        if (Darwin.isNull(p)) return;
        try {
            double dt = (double) (nowNs - prevNs0) / 1e9;
            if (dt <= 0) return;
            MemorySegment delta = r.createSamplesDelta(p, cur);
            if (Darwin.isNull(delta)) return;
            try {
                MemorySegment arr = Darwin.dictGet(delta, kChannels);
                if (Darwin.isNull(arr)) return;
                double cpuJ = 0, gpuJ = 0, aneJ = 0, dramJ = 0, gpuBusy = 0, gpuAll = 0, gpu0J = 0;
                boolean haveGpuEnergy = false;
                long n = Darwin.arrayCount(arr);
                for (long i = 0; i < n; i++) {
                    MemorySegment it = Darwin.arrayGet(arr, i);
                    if (Darwin.isNull(it)) continue;
                    String grp = Darwin.cfToStr(r.group(it), 32);
                    String name = Darwin.cfToStr(r.channelName(it), 64);
                    if (grp.equals("Energy Model")) {
                        // skip the per-state "DTL" breakdowns quickly
                        if (name.contains("DTL")) continue;
                        String unit = Darwin.cfToStr(r.unitLabel(it), 8);
                        double j = energyJ((double) r.simpleInt(it), unit);
                        if (name.equals("CPU Energy")) {
                            cpuJ += j;
                        } else if (name.equals("GPU Energy")) {
                            gpuJ += j;
                            haveGpuEnergy = true;
                        } else if (name.startsWith("GPU") && !name.startsWith("GPU SRAM")) {
                            gpu0J += j;
                        } else if (name.startsWith("ANE")) {
                            aneJ += j;
                        } else if (name.startsWith("DRAM")) {
                            dramJ += j;
                        }
                    } else if (grp.equals("GPU Stats") && name.equals("GPUPH")) {
                        int sc = r.stateCount(it);
                        for (int k = 0; k < sc; k++) {
                            double res = (double) r.stateResidency(it, k);
                            String st = Darwin.cfToStr(r.stateName(it, k), 32);
                            gpuAll += res;
                            if (!st.equals("OFF") && !st.equals("IDLE") && !st.equals("DOWN")) gpuBusy += res;
                        }
                    }
                }
                if (!haveGpuEnergy) gpuJ = gpu0J;
                powerLast[0] = cpuJ / dt;
                powerLast[1] = gpuJ / dt;
                powerLast[2] = aneJ / dt;
                powerLast[3] = dramJ / dt;
                powerLast[4] = gpuAll > 0 ? 100 * gpuBusy / gpuAll : Double.NaN;
            } finally {
                Darwin.cfRelease(delta);
            }
        } finally {
            Darwin.cfRelease(p);
        }
    }

    /**
     * SMC power keys (as macmon reads them): PSTR = whole-system power,
     * PDBR (M1-M4) or PBwo (M5) = built-in display backlight.
     */
    private void initSmc() {
        Darwin.Smc sm = Darwin.Smc.open();
        if (sm == null) return;
        smcSys = sm.keyInfo(Darwin.fourcc("PSTR"));
        for (String k : new String[] {"PDBR", "PBwo"}) {
            int[] inf = sm.keyInfo(Darwin.fourcc(k));
            if (inf != null) {
                smcDispKey = Darwin.fourcc(k);
                smcDisp = inf;
                break;
            }
        }
        // kept open even without power keys: fans and the sensors panel use it
        smc = sm;
    }

    private void sampleSmc(Series.Sample s) {
        sysFromSmc = false;
        Darwin.Smc sm = smc;
        if (sm == null) return;
        if (smcSys != null) {
            float w = sm.readFloat(Darwin.fourcc("PSTR"), smcSys);
            if (!Float.isNaN(w) && w > 0) {
                s.setF(idPSys, 10, w);
                sysFromSmc = true;
            }
        }
        if (smcDisp != null) {
            float w = sm.readFloat(smcDispKey, smcDisp);
            if (!Float.isNaN(w) && w >= 0) s.setF(idPDisp, 10, w);
        }
    }

    /** Unified memory the GPU has in use / has allocated (bytes -> MiB). */
    private void sampleGpuMem(Series.Sample s) {
        if (agx == 0) return;
        MemorySegment ps = Darwin.ioRegistryEntryCreateCFProperty(agx, kPerf);
        if (Darwin.isNull(ps)) return;
        try {
            if (Darwin.cfGetTypeId(ps) != Darwin.DICTIONARY_TYPE) return;
            Long used = Darwin.dictI64(ps, kGin);
            if (used == null) return;
            Long alloc = Darwin.dictI64(ps, kGalloc);
            if (alloc == null) return;
            if (used < 0 || alloc <= 0) return;
            s.set(idGmem, used >> 20);
            s.set(idGmemt, alloc >> 20);
        } finally {
            Darwin.cfRelease(ps);
        }
    }

    private void sampleBattery(Series.Sample s) {
        if (batt == 0) return;
        MemorySegment t = Darwin.ioRegistryEntryCreateCFProperty(batt, kTelemetry);
        if (!Darwin.isNull(t)) {
            try {
                if (Darwin.cfGetTypeId(t) == Darwin.DICTIONARY_TYPE && !sysFromSmc) {
                    Long mw = Darwin.dictI64(t, kSysLoad);
                    if (mw != null && mw > 0) s.setF(idPSys, 10, (double) mw / 1000);
                }
            } finally {
                Darwin.cfRelease(t);
            }
        }
        Long cur = prop(kCurCap);
        Long max = prop(kMaxCap);
        if (cur != null && max != null && max > 0) s.setF(idBatt, 1, 100 * (double) cur / (double) max);
        Long e = prop(kExt);
        if (e != null) s.set(idAc, e);
    }

    private Long prop(MemorySegment key) {
        MemorySegment p = Darwin.ioRegistryEntryCreateCFProperty(batt, key);
        if (Darwin.isNull(p)) return null;
        try {
            return Darwin.cfToI64(p);
        } finally {
            Darwin.cfRelease(p);
        }
    }

    private static String fanKey(int i, char a, char b) {
        return "F" + i + a + b;
    }

    /** Fans from the SMC: F<n>Ac (actual rpm), F<n>Mn / F<n>Mx (limits). */
    private void initFans() {
        Darwin.Smc sm = smc;
        if (sm == null) return;
        long n = 0;
        int[] fi = sm.keyInfo(Darwin.fourcc("FNum"));
        if (fi != null) {
            double v = sm.readValue(Darwin.fourcc("FNum"), fi);
            n = Sys.clampUsize(Double.isNaN(v) ? 0 : v, MAX_FANS);
        }
        for (int i = 0; i < Math.min(n, MAX_FANS); i++) {
            String kb = fanKey(i, 'A', 'c');
            if (kb.length() != 4) continue;
            int key = Darwin.fourcc(kb);
            int[] inf = sm.keyInfo(key);
            if (inf == null) continue;
            if (!Darwin.Smc.numericType(inf)) continue;
            int k = nfans;
            fanInfo[k] = inf;
            try {
                fanIds[k] = reg.addFmt(1, "fan." + k);
            } catch (VErr e) {
                continue;
            }
            char[] chs = {'x', 'n'};
            for (int j = 0; j < 2; j++) {
                int lk = Darwin.fourcc(fanKey(i, 'M', chs[j]));
                int[] li = sm.keyInfo(lk);
                if (li == null) continue;
                double v = sm.readValue(lk, li);
                if (j == 0) fanMax[k] = v;
                else fanMin[k] = v;
            }
            nfans++;
        }
    }

    private void readFans() {
        Darwin.Smc sm = smc;
        if (sm == null) return;
        for (int k = 0; k < nfans; k++) {
            int key = Darwin.fourcc(fanKey(k, 'A', 'c'));
            double v = sm.readValue(key, fanInfo[k]);
            fanLast[k] = !Double.isNaN(v) && v >= 0 && v < 30000 ? v : Double.NaN;
        }
    }

    /** Battery power: + charging, - discharging (Voltage mV x Amperage mA); NaN when unknown. */
    private double batteryWatts() {
        if (batt == 0) return Double.NaN;
        Long v = prop(bVoltage);
        if (v == null) return Double.NaN;
        Long a = prop(bAmperage);
        if (a == null) return Double.NaN;
        return (double) v * (double) a / 1e6;
    }

    private static double f(Long v) {
        return v == null ? Double.NaN : (double) v;
    }

    private Sensors.Battery battery(Series.Sample s) {
        if (batt == 0) return null;
        Sensors.Battery b = new Sensors.Battery();
        Long cur = prop(kCurCap);
        Long max = prop(kMaxCap);
        if (cur != null && max != null && max > 0) b.pct = 100 * (double) cur / (double) max;
        b.cycles = f(prop(bCycles));
        b.designCycles = f(prop(bDesignCycles));
        Long v = prop(bVoltage);
        if (v != null) b.volts = (double) v / 1000;
        Long a = prop(bAmperage);
        if (a != null) b.amps = (double) a / 1000;
        if (!Double.isNaN(b.volts) && !Double.isNaN(b.amps)) b.watts = b.volts * b.amps;
        Long ex = prop(kExt);
        boolean ext = (ex == null ? 0 : ex) != 0;
        Long ch = prop(bCharging);
        boolean charging = (ch == null ? 0 : ch) != 0;
        Long fu = prop(bFull);
        boolean full = (fu == null ? 0 : fu) != 0;
        b.state = charging ? "charging" : full ? "full" : ext ? "on AC, not charging" : "discharging";
        Long mins = charging ? prop(bToFull) : !ext ? prop(bToEmpty) : null;
        if (mins != null && mins > 0 && mins < 65535) b.minutes = (double) mins;
        MemorySegment dd = Darwin.ioRegistryEntryCreateCFProperty(batt, bData);
        if (!Darwin.isNull(dd)) {
            try {
                if (Darwin.cfGetTypeId(dd) == Darwin.DICTIONARY_TYPE) {
                    Long design = Darwin.dictI64(dd, bDesignCap);
                    Long raw = Darwin.dictI64(dd, bRawMax);
                    if (raw == null) raw = Darwin.dictI64(dd, bNominal);
                    b.designMah = f(design);
                    b.fullMah = f(raw);
                    if (design != null && raw != null && design > 0) b.health = 100 * (double) raw / (double) design;
                }
            } finally {
                Darwin.cfRelease(dd);
            }
        }
        MemorySegment ad = Darwin.ioRegistryEntryCreateCFProperty(batt, bAdapter);
        if (!Darwin.isNull(ad)) {
            try {
                if (ext && Darwin.cfGetTypeId(ad) == Darwin.DICTIONARY_TYPE) b.adapterW = f(Darwin.dictI64(ad, bWatts));
            } finally {
                Darwin.cfRelease(ad);
            }
        }
        // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
        Long t = prop(bTemp);
        if (t != null) b.temp = (double) t / 100;
        else if (s.get(idT[3]) != Series.MISSING) b.temp = (double) s.get(idT[3]);
        return b;
    }

    /** Every SMC temperature, power, voltage and current key, once. */
    private void enumerateSmc() {
        smcEnumerated = true;
        Darwin.Smc sm = smc;
        if (sm == null) return;
        long n = sm.keyCount();
        for (long i = 0; i < n && i < 8192; i++) {
            Integer key = sm.keyAt((int) i);
            if (key == null) continue;
            String kb = Darwin.fourccStr(key);
            Sensors.SmcGroup grp = Sensors.smcGroup(kb);
            if (grp == null) continue;
            int[] inf = sm.keyInfo(key);
            if (inf == null) continue;
            if (!Darwin.Smc.numericType(inf)) continue;
            double v = sm.readValue(key, inf);
            if (Double.isNaN(v)) continue;
            boolean rail = kb.charAt(0) != 'T';
            if (!smcPlausible(kb.charAt(0), v)) continue;
            SmcKey k = new SmcKey();
            k.key = key;
            k.info = inf;
            k.group = grp.group();
            k.what = grp.what();
            k.value = v;
            k.rail = rail;
            smcList.add(k);
        }
        smcTempsNs = Sys.monoNs();
    }

    /**
     * Sensor list for the sensors panel (the 'N' answer body). Each refresh
     * (at most every 4 s) re-reads a slice of the SMC keys in turn: 40
     * temperatures and 8 rails.
     */
    @Override
    public void sensorList(Codec.Buf out, Series.Sample s) {
        if (!smcEnumerated) enumerateSmc();
        long now = Sys.monoNs();
        if (Parse.satSubU(now, smcTempsNs) >= 4 * NS) {
            smcTempsNs = now;
            Darwin.Smc sm = smc;
            if (sm != null) {
                int n = smcList.size();
                int tc = 0, rc = 0;
                for (int i = 0; i < n && tc < 40; i++) {
                    smcTcur = (smcTcur + 1) % n;
                    SmcKey k = smcList.get(smcTcur);
                    if (k.rail) continue;
                    k.value = sm.readValue(k.key, k.info);
                    tc++;
                }
                for (int i = 0; i < n && rc < 8; i++) {
                    smcRcur = (smcRcur + 1) % n;
                    SmcKey k = smcList.get(smcRcur);
                    if (!k.rail) continue;
                    k.value = sm.readValue(k.key, k.info);
                    rc++;
                }
            }
        }
        for (SmcKey k : smcList) {
            String kb = Darwin.fourccStr(k.key);
            String label = !k.what.isEmpty() ? k.what + " " + kb : kb;
            String unit = switch (kb.charAt(0)) {
                case 'T' -> "C";
                case 'P' -> "W";
                case 'V' -> "V";
                default -> "A";
            };
            double v = !Double.isNaN(k.value) && smcPlausible(kb.charAt(0), k.value) ? k.value : Double.NaN;
            Sensors.writeRow(out, k.group, label, unit, v, Double.NaN);
        }
        for (int k = 0; k < nfans; k++) Sensors.writeRow(out, "fans", "Fan " + (k + 1), "rpm", fanLast[k], fanMax[k]);
        Sensors.Battery b = battery(s);
        if (b != null) b.write(out);
    }

    private void readTemps() {
        Darwin.Hid h = hid;
        if (h == null) return;
        double[] sum = new double[4], max = {-1000, -1000, -1000, -1000}, cnt = new double[4];
        for (int i = 0; i < ntemps; i++) {
            Temp t = temps[i];
            MemorySegment ev = h.serviceCopyEvent(t.svc(), 15, 0, 0);
            if (Darwin.isNull(ev)) continue;
            double v;
            try {
                v = h.eventGetFloatValue(ev, 15 << 16);
            } finally {
                Darwin.cfRelease(ev);
            }
            if (!plausibleTemp(v)) continue;
            int k = t.kind();
            sum[k] += v;
            cnt[k] += 1;
            max[k] = Math.max(max[k], v);
        }
        for (int k = 0; k < 4; k++) {
            // CPU: hottest die sensor; others: average
            tempLast[k] = cnt[k] == 0 ? Double.NaN : k == 0 ? max[k] : sum[k] / cnt[k];
        }
    }

    /** Agent kind of a process name (collect_linux.agentKind; private copy): 0 claude, 1 codex, 2 node, -1. */
    static int agentKind(String comm) {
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
        return -1;
    }

    private void scanProcs(Series.Sample s) {
        // sized from the kernel's count (a fixed 8192-entry buffer cut the list)
        int n = pids.load();
        if (n == 0) return;
        long[] ag = new long[3];
        byte[] nb = new byte[64];
        for (int i = 0; i < n; i++) {
            int k = Darwin.procName(pids.get(i), nameBuf, 64);
            if (k <= 0) continue;
            int len = Math.min(k, 64);
            MemorySegment.copy(nameBuf, JAVA_BYTE, 0, nb, 0, len);
            int a = agentKind(Sys.str(nb, 0, len));
            if (a >= 0) ag[a]++;
        }
        s.set(idProcs, n);
        for (int k = 0; k < 3; k++) s.set(idAg[k], ag[k]);
    }

    /** Host description for clients (key=value lines). */
    @Override
    public void info(Codec.Buf out) {
        out.str8("os=macos\n");
        fs.info(out);
        out.str8("cpu=" + cpuName + "\ncores=" + ncores + "\n");
        if (nE > 0) out.str8("cores.e=" + nE + "\n");
        try (Arena a = Arena.ofConfined()) {
            MemorySegment bt = a.allocate(16, 8);
            MemorySegment bl = a.allocate(8, 8);
            bl.set(JAVA_LONG, 0, 16);
            if (Darwin.sysctlbyname(Native.cstr(a, "kern.boottime"), bt, bl, MemorySegment.NULL, 0) == 0 && bt.get(JAVA_LONG, 0) > 0)
                out.str8("boot=" + bt.get(JAVA_LONG, 0) + "\n");
        }
        if (ior != null) out.str8("gpu.m0=" + cpuName + " GPU\n");
        for (int i = 0; i < nnets; i++) {
            Net n = nets[i];
            out.str8("if." + n.name + "=" + n.kind + "\n");
            String ad = Sys.ipv4Of(n.name);
            if (ad != null) out.str8("addr." + n.name + "=" + ad + "\n");
        }
        if (ior == null) out.str8("note.power=IOReport unavailable\n");
        for (int k = 0; k < nfans; k++) {
            out.str8("fan." + k + "=Fan " + (k + 1) + "\n");
            if (!Double.isNaN(fanMax[k])) out.str8("fan." + k + ".max=" + ZigFmt.fmt(fanMax[k], 0) + "\n");
        }
        if (smc != null || batt != 0) out.str8("sensors=1\n");
    }
}
