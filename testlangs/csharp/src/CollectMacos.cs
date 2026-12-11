// collect_macos.zig: macOS sampler (Apple Silicon and Intel), no sudo, no
// subprocesses.
//
// - CPU: host_processor_info ticks per core; E/P cluster averages.
// - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
//   compressed), vm.swapusage, swap in/out and page-in rates.
// - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
//   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
// - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
// - Power and GPU: IOReport "Energy Model" (CPU/GPU/ANE/DRAM energy) and
//   "GPU Stats" residency, as macmon does; whole-machine power from
//   AppleSmartBattery PowerTelemetryData (SystemLoad).
// - Temperatures: IOHIDEventSystem sensors (no SMC, no sudo), every 10 s.
// - Thermal pressure via notify(3); battery percent and AC state.
//
// Zig's module has its own `Shared` (same fields as collect_linux.Shared,
// gpu_w sized 8); here the collector's shared figures are the base class's
// CollectLinux.Shared.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using D = Vitals.Darwin;

namespace Vitals;

public static unsafe partial class CollectMacos
{
    const int MaxCores = 64;
    const int MaxNets = 8;
    const int MaxDisks = 4;
    const int MaxTemps = 16;
    const ulong IorEveryNs = 3900UL * 1_000_000;
    const ulong NsPerS = 1_000_000_000;

    /// A name in a 32-byte buffer (Zig `Name`): longer names are cut at a
    /// character boundary, as Zig shows them (cpu= and gpu.m0= included).
    sealed class Name
    {
        string v = "";
        public void Set(string s) => v = Sys.Utf8Prefix(s, 32); // never cut inside a character
        public string Get() => v;
    }

    sealed class Net
    {
        public Name Name_ = new();
        public Name Kind = new();
        public uint Index;
        public uint Rx, Tx, Rxt, Txt;
        public (ulong, ulong)? Prev;
        public bool Seen;
    }

    sealed class Disk
    {
        public uint Obj;
        public Name Name_ = new();
        public uint R, W, U;
        public (ulong, ulong, ulong)? Prev;
    }

    public enum TempKind { Cpu, Gpu, Ssd, Batt }
    struct Temp { public nint Svc; public TempKind Kind; }

    /// An SMC key in the sensors panel (enumerated on the first request).
    sealed class SmcKey
    {
        public uint Key;
        public (uint, uint) Info;
        public string Group = "";
        public string What = "";
        public double? Value;
        public bool Rail; // P/V/I (8 per refresh) or a temperature (40 per refresh)
    }
    const int MaxFans = 4;

    /// A reading worth listing: absent temperature sensors read 0 or a few
    /// degrees, rails at 0 are off or unused, and round values of 100 W or more,
    /// huge voltages or currents are limits or flags, not measurements.
    static bool SmcPlausible(char kind, double v) => kind switch
    {
        'T' => v > 10 && v < 150,
        'P' => v != 0 && Math.Abs(v) < 400 && !(Math.Abs(v) >= 100 && v == Math.Round(v, MidpointRounding.AwayFromZero)),
        'V' => v != 0 && Math.Abs(v) <= 60,
        _ => v != 0 && Math.Abs(v) <= 40,
    };

    public static ulong[] ProfNs = new ulong[10];
    public static readonly string[] ProfNames = { "scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs" };
    static ulong CpuNs() => (ulong)Libc.ClockNs(Libc.CLOCK_THREAD_CPUTIME_ID);
    static void Mark(int slot, ref ulong t)
    {
        ulong n = CpuNs();
        ProfNs[slot] = unchecked(ProfNs[slot] + (n - t));
        t = n;
    }

    public sealed class Mac : Collector
    {
        readonly Series.Registry reg;
        uint host;
        ulong page = 16384;
        int ncores;
        int nE;
        readonly Name cpuName = new();
        readonly Fs fs = new();
        D.Smc? smc;
        (uint, uint)? smcSys; // PSTR key info
        uint smcDispKey;
        (uint, uint)? smcDisp; // PDBR / PBwo key info
        uint agx;
        nint kPerf, kGin, kGalloc;
        readonly ulong[][] prev = new ulong[MaxCores][];
        bool havePrev;
        D.VmStats64? prevVm;
        ulong prevNs;
        ulong memTotal;
        readonly Net[] nets = new Net[MaxNets];
        int nnets;
        readonly Disk[] disks = new Disk[MaxDisks];
        int ndisks;
        byte[] rtbuf = new byte[64 * 1024];
        ulong lastScan;
        bool sysFromSmc;
        ulong lastSlow;
        ulong lastProcs;
        int[] pids = Array.Empty<int>();
        // fans (SMC F<n>Ac) and battery power, every 10 s
        readonly (uint, uint)[] fanInfo = new (uint, uint)[MaxFans];
        readonly uint[] fanIds = new uint[MaxFans];
        readonly double?[] fanMax = new double?[MaxFans];
        readonly double?[] fanMin = new double?[MaxFans];
        readonly double?[] fanLast = new double?[MaxFans];
        int nfans;
        uint? battWId;
        double? battWLast;
        // sensors panel: every SMC temperature, power, voltage and current key
        readonly List<SmcKey> smcList = new();
        bool smcEnumerated;
        ulong smcTempsNs;
        int smcTcur;
        int smcRcur;
        BattKeys bk = null!;
        // IOReport
        D.IOReport? ior;
        nint iorSub;
        nint iorChans;
        nint iorSubbed;
        nint iorPrev;
        ulong iorPrevNs;
        readonly double?[] powerLast = new double?[5]; // cpu gpu ane dram W, gpu util %
        readonly uint[] powerIds = new uint[5];
        // temperatures
        D.Hid? hid;
        /// SystemConfiguration, loaded on the first interface scan and kept
        D.SC? sc;
        bool scTried;
        nint hidClient;
        nint hidServices;
        readonly Temp[] temps = new Temp[MaxTemps];
        int ntemps;
        readonly double?[] tempLast = new double?[4];
        // battery
        uint batt;
        int? thermalToken;
        readonly Keys k;
        readonly Ids id;
        readonly uint[] coreIds = new uint[MaxCores];
        bool disposed;

        sealed class Keys
        {
            public nint Stats = D.Cfstr("Statistics");
            public nint BytesR = D.Cfstr("Bytes (Read)");
            public nint BytesW = D.Cfstr("Bytes (Write)");
            public nint TimeR = D.Cfstr("Total Time (Read)");
            public nint TimeW = D.Cfstr("Total Time (Write)");
            public nint Bsd = D.Cfstr("BSD Name");
            public nint Telemetry = D.Cfstr("PowerTelemetryData");
            public nint SysLoad = D.Cfstr("SystemLoad");
            public nint CurCap = D.Cfstr("CurrentCapacity");
            public nint MaxCap = D.Cfstr("MaxCapacity");
            public nint Ext = D.Cfstr("ExternalConnected");
            public nint Channels = D.Cfstr("IOReportChannels");
            public nint Product = D.Cfstr("Product");
            public nint ProtoChars = D.Cfstr("Protocol Characteristics");
            public nint PhysIc = D.Cfstr("Physical Interconnect");
            public nint[] All() => new[] { Stats, BytesR, BytesW, TimeR, TimeW, Bsd, Telemetry, SysLoad, CurCap, MaxCap, Ext, Channels, Product, ProtoChars, PhysIc };
        }

        sealed class BattKeys
        {
            public nint Voltage = D.Cfstr("Voltage");
            public nint Amperage = D.Cfstr("Amperage");
            public nint Cycles = D.Cfstr("CycleCount");
            public nint DesignCycles = D.Cfstr("DesignCycleCount9C");
            public nint ToEmpty = D.Cfstr("AvgTimeToEmpty");
            public nint ToFull = D.Cfstr("AvgTimeToFull");
            public nint Charging = D.Cfstr("IsCharging");
            public nint Full = D.Cfstr("FullyCharged");
            public nint Data = D.Cfstr("BatteryData");
            public nint DesignCap = D.Cfstr("DesignCapacity");
            public nint RawMax = D.Cfstr("AppleRawMaxCapacity");
            public nint Nominal = D.Cfstr("NominalChargeCapacity");
            public nint Adapter = D.Cfstr("AdapterDetails");
            public nint Watts = D.Cfstr("Watts");
            public nint Temp = D.Cfstr("Temperature");
            public nint[] All() => new[] { Voltage, Amperage, Cycles, DesignCycles, ToEmpty, ToFull, Charging, Full, Data, DesignCap, RawMax, Nominal, Adapter, Watts, Temp };
        }

        sealed class Ids
        {
            public uint Cpu, Usr, Sys, Nice, CpuE, CpuP, Load1, Load5, Load15;
            public uint Mtotal, Mavail, Mused, Mcache, Mapp, Mwired, Mcomp, Mfree;
            public uint Swtotal, Swused, Swin, Swout, Majflt, Procs;
            public uint[] Ag = new uint[3];
            public uint PCpu, PGpu, PAne, PDram, PSys, PDisp, Gmem, Gmemt, GpuU;
            public uint[] T = new uint[4];
            public uint Batt, Ac, Thermal;
        }

        public Mac(Series.Registry reg)
        {
            this.reg = reg;
            host = D.MachHostSelf();
            k = new Keys();
            for (int i = 0; i < MaxNets; i++) nets[i] = new Net();
            for (int i = 0; i < MaxDisks; i++) disks[i] = new Disk();
            page = D.SysctlU64("hw.pagesize") ?? 16384;
            memTotal = D.SysctlU64("hw.memsize") ?? 0;
            ncores = (int)Math.Min(D.SysctlU32("hw.ncpu") ?? 1, MaxCores);
            // On Apple Silicon the efficiency cores come first.
            if ((D.SysctlU32("hw.nperflevels") ?? 1) > 1) nE = (int)(D.SysctlU32("hw.perflevel1.logicalcpu") ?? 0);
            cpuName.Set(D.SysctlStr("machdep.cpu.brand_string", 128) ?? "Mac");
            id = new Ids
            {
                Cpu = reg.Add("cpu", 10),
                Usr = reg.Add("cpu.usr", 1),
                Sys = reg.Add("cpu.sys", 1),
                Nice = reg.Add("cpu.nice", 1),
                CpuE = reg.Add("cpu.e", 1),
                CpuP = reg.Add("cpu.p", 1),
                Load1 = reg.Add("load1", 100),
                Load5 = reg.Add("load5", 100),
                Load15 = reg.Add("load15", 100),
                Mtotal = reg.Add("mem.total", 1),
                Mavail = reg.Add("mem.avail", 1),
                Mused = reg.Add("mem.used", 1),
                Mcache = reg.Add("mem.cache", 1),
                Mapp = reg.Add("mem.app", 1),
                Mwired = reg.Add("mem.wired", 1),
                Mcomp = reg.Add("mem.comp", 1),
                Mfree = reg.Add("mem.free", 1),
                Swtotal = reg.Add("swap.total", 1),
                Swused = reg.Add("swap.used", 1),
                Swin = reg.Add("swap.in", 1),
                Swout = reg.Add("swap.out", 1),
                Majflt = reg.Add("majflt", 1),
                Procs = reg.Add("procs", 1),
                Ag = new[] { reg.Add("ag.claude", 1), reg.Add("ag.codex", 1), reg.Add("ag.node", 1) },
                PCpu = reg.Add("p.cpu", 10),
                PGpu = reg.Add("p.gpu", 10),
                PAne = reg.Add("p.ane", 10),
                PDram = reg.Add("p.dram", 10),
                PSys = reg.Add("p.sys", 10),
                PDisp = reg.Add("p.display", 10),
                Gmem = reg.Add("m0.mem", 1),
                Gmemt = reg.Add("m0.memt", 1),
                GpuU = reg.Add("m0.u", 1),
                T = new[] { reg.Add("t.cpu", 1), reg.Add("m0.t", 1), reg.Add("t.ssd", 1), reg.Add("t.batt", 1) },
                Batt = reg.Add("batt", 1),
                Ac = reg.Add("ac", 1),
                Thermal = reg.Add("thermal", 1),
            };
            for (int i = 0; i < ncores; i++) coreIds[i] = reg.Add("c." + Z.D(i), 1);
            powerIds[0] = id.PCpu;
            powerIds[1] = id.PGpu;
            powerIds[2] = id.PAne;
            powerIds[3] = id.PDram;
            powerIds[4] = id.GpuU;
            InitIOReport();
            InitTemps();
            batt = D.IOServiceGetMatchingService(0, D.IOServiceMatching("AppleSmartBattery"));
            InitSmc();
            bk = new BattKeys();
            if (batt != 0) battWId = reg.Add("batt.w", 10);
            InitFans();
            agx = D.IOServiceGetMatchingService(0, D.IOServiceMatching("AGXAccelerator"));
            kPerf = D.Cfstr("PerformanceStatistics");
            kGin = D.Cfstr("In use system memory");
            kGalloc = D.Cfstr("Alloc system memory");
            int tok = 0;
            fixed (byte* nm = Libc.Z("com.apple.system.thermalpressurelevel"))
                if (D.NotifyRegisterCheck(nm, &tok) == 0) thermalToken = tok;
            Scan();
            // init just scanned: the first sample need not scan again
            lastScan = Sys.MonoNs();
        }

        public override void Dispose()
        {
            if (disposed) return;
            disposed = true;
            for (int i = 0; i < ndisks; i++) D.IOObjectRelease(disks[i].Obj);
            if (batt != 0) D.IOObjectRelease(batt);
            if (agx != 0) D.IOObjectRelease(agx);
            smc?.Close();
            if (iorPrev != 0) D.CFRelease(iorPrev);
            if (iorSub != 0) D.CFRelease(iorSub);
            if (iorChans != 0) D.CFRelease(iorChans);
            if (iorSubbed != 0) D.CFRelease(iorSubbed);
            if (hidServices != 0) D.CFRelease(hidServices);
            if (hidClient != 0) D.CFRelease(hidClient);
            if (thermalToken is int t) D.NotifyCancel(t);
            foreach (var x in k.All()) if (x != 0) D.CFRelease(x);
            foreach (var x in new[] { kPerf, kGin, kGalloc }) if (x != 0) D.CFRelease(x);
            foreach (var x in bk.All()) if (x != 0) D.CFRelease(x);
            // mach_host_self() returned a send right
            D.MachPortDeallocate(D.MachTaskSelf(), host);
        }

        // ------------------------------------------------------------ setup

        void InitIOReport()
        {
            var r = D.IOReport.Load();
            if (r == null) return;
            (string, string?)[] groups = { ("Energy Model", null), ("GPU Stats", "GPU Performance States") };
            nint chans = 0;
            foreach (var g in groups)
            {
                nint g0 = D.Cfstr(g.Item1);
                nint g1 = g.Item2 is string s1 ? D.Cfstr(s1) : 0;
                try
                {
                    nint chg = r.CopyChannelsInGroup(g0, g1, 0, 0, 0);
                    if (chg == 0) continue;
                    try
                    {
                        if (chans == 0) chans = D.CFDictionaryCreateMutableCopy(0, D.CFDictionaryGetCount(chg), chg);
                        else r.MergeChannels(chans, chg, 0);
                    }
                    finally { D.CFRelease(chg); }
                }
                finally
                {
                    D.CFRelease(g0);
                    if (g1 != 0) D.CFRelease(g1);
                }
            }
            nint all = chans;
            if (all == 0) return;
            try
            {
                // Subscribe only to the channels we read: sampling cost scales with
                // the channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
                nint ch = D.CFDictionaryCreateMutableCopy(0, 0, all);
                if (ch == 0) return;
                bool ok = false;
                try
                {
                    nint arr = D.CFDictionaryGetValue(all, k.Channels);
                    if (arr != 0)
                    {
                        nint keep = D.CFArrayCreateMutable(0, 0, D.KCFTypeArrayCallBacks);
                        if (keep == 0) return;
                        try
                        {
                            long n = D.CFArrayGetCount(arr);
                            for (long i = 0; i < n; i++)
                            {
                                nint it = D.CFArrayGetValueAtIndex(arr, (nint)i);
                                if (it == 0) continue;
                                string name = D.CfToStr(r.ChannelGetChannelName(it), 64);
                                if (WantChannel(name)) D.CFArrayAppendValue(keep, it);
                            }
                            D.CFDictionarySetValue(ch, k.Channels, keep);
                        }
                        finally { D.CFRelease(keep); }
                    }
                    nint subbed = 0;
                    nint sub = r.CreateSubscription(0, ch, &subbed, 0, 0);
                    if (sub == 0)
                    {
                        if (subbed != 0) D.CFRelease(subbed);
                        return;
                    }
                    ok = true;
                    ior = r;
                    iorSub = sub;
                    iorChans = ch;
                    iorSubbed = subbed;
                }
                finally { if (!ok) D.CFRelease(ch); }
            }
            finally { D.CFRelease(all); }
        }

        void InitTemps()
        {
            var h = D.Hid.Load();
            if (h == null) return;
            nint cl = h.ClientCreate(0);
            if (cl == 0) return;
            bool ok = false;
            try
            {
                nint match = D.CFDictionaryCreateMutable(0, 0, D.KCFTypeDictionaryKeyCallBacks, D.KCFTypeDictionaryValueCallBacks);
                if (match == 0) return;
                try
                {
                    int pg = 0xff00;
                    int usage = 5;
                    nint np = D.CFNumberCreate(0, D.kCFNumberSInt32Type, &pg);
                    if (np == 0) return;
                    try
                    {
                        nint nu = D.CFNumberCreate(0, D.kCFNumberSInt32Type, &usage);
                        if (nu == 0) return;
                        try
                        {
                            nint kp = D.Cfstr("PrimaryUsagePage");
                            nint ku = D.Cfstr("PrimaryUsage");
                            try
                            {
                                D.CFDictionarySetValue(match, kp, np);
                                D.CFDictionarySetValue(match, ku, nu);
                                h.SetMatching(cl, match);
                                nint svcs = h.CopyServices(cl);
                                if (svcs == 0) return;
                                ok = true;
                                hid = h;
                                hidClient = cl;
                                hidServices = svcs;
                            }
                            finally
                            {
                                D.CFRelease(kp);
                                D.CFRelease(ku);
                            }
                        }
                        finally { D.CFRelease(nu); }
                    }
                    finally { D.CFRelease(np); }
                }
                finally { D.CFRelease(match); }
            }
            finally { if (!ok) D.CFRelease(cl); }
            // Keep a handful of sensors per kind: reading each one is an IPC.
            var per = new int[4];
            long cnt = D.CFArrayGetCount(hidServices);
            for (long i = 0; i < cnt; i++)
            {
                nint s = D.CFArrayGetValueAtIndex(hidServices, (nint)i);
                if (s == 0) continue;
                nint p = h.ServiceCopyProperty(s, k.Product);
                if (p == 0) continue;
                try
                {
                    string name = D.CfToStr(p, 96);
                    if (ClassifyTemp(name) is not TempKind kind) continue;
                    int cap = kind switch { TempKind.Cpu => 6, TempKind.Gpu => 4, _ => 1 };
                    if (per[(int)kind] >= cap || ntemps == MaxTemps) continue;
                    per[(int)kind]++;
                    temps[ntemps] = new Temp { Svc = s, Kind = kind };
                    ntemps++;
                }
                finally { D.CFRelease(p); }
            }
        }

        /// Discover interfaces and disks (startup and every 60 s).
        void Scan()
        {
            ScanNets();
            if (ndisks == 0) ScanDisks();
        }

        void ScanNets()
        {
            // interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
            var wifi = new List<string>();
            var ether = new List<string>();
            if (!scTried)
            {
                scTried = true;
                sc = D.SC.Load();
            }
            if (sc != null)
            {
                nint all = sc.CopyAll();
                if (all != 0)
                {
                    try
                    {
                        long n = D.CFArrayGetCount(all);
                        for (long i = 0; i < n; i++)
                        {
                            nint ifc = D.CFArrayGetValueAtIndex(all, (nint)i);
                            if (ifc == 0) continue;
                            string bsd = D.CfToStr(sc.GetBSDName(ifc), 32);
                            string ty = D.CfToStr(sc.GetType_(ifc), 32);
                            if (bsd.Length == 0) continue;
                            if (ty == "IEEE80211" && wifi.Count < 8) wifi.Add(Sys.Utf8Prefix(bsd, 32));
                            else if (ty == "Ethernet" && ether.Count < 8) ether.Add(Sys.Utf8Prefix(bsd, 32));
                        }
                    }
                    finally { D.CFRelease(all); }
                }
            }
            // Tailscale: utun with an IPv4 address in 100.64.0.0/10
            var tsName = new Name();
            D.IfAddrs* ifap = null;
            if (D.Getifaddrs(&ifap) == 0)
            {
                try
                {
                    for (var ifa = ifap; ifa != null; ifa = ifa->Next)
                    {
                        var sa = ifa->Addr;
                        if (sa == null) continue;
                        if (sa->Family != D.AF_INET) continue;
                        byte* a = sa->Data + 2; // sin_port, then sin_addr
                        string nm = CStr(ifa->Name, int.MaxValue);
                        if (B.StartsWith(nm, "utun") && a[0] == 100 && (a[1] & 0xc0) == 64) tsName.Set(nm);
                    }
                }
                finally { D.Freeifaddrs(ifap); }
            }
            for (int i = 0; i < nnets; i++) nets[i].Seen = false;
            var it = RtIterNow();
            if (it == null) return;
            byte* nb = stackalloc byte[32];
            while (it.Next() is RtIter.Entry e)
            {
                byte* np = D.IfIndextoname(e.Index, nb);
                if (np == null) continue;
                string name = CStr(np, 32);
                string? kind = null;
                if (tsName.Get().Length > 0 && name == tsName.Get()) kind = "tailscale";
                if (kind == null) foreach (var w in wifi) if (w == name) { kind = "wifi"; break; }
                if (kind == null) foreach (var w in ether) if (w == name) { kind = "ether"; break; }
                if (kind == null) continue;
                // only interfaces that are up and have carried traffic
                if ((e.Flags & 1) == 0 || (e.Ibytes == 0 && e.Obytes == 0)) continue;
                Net? found = null;
                for (int i = 0; i < nnets; i++) if (nets[i].Name_.Get() == name) found = nets[i];
                if (found != null)
                {
                    found.Seen = true;
                    found.Index = e.Index;
                    continue;
                }
                if (nnets == MaxNets) continue;
                var n = new Net { Index = e.Index, Seen = true };
                nets[nnets] = n;
                n.Name_.Set(name);
                n.Kind.Set(kind);
                n.Rx = reg.Add("n." + name + ".rx", 1);
                n.Tx = reg.Add("n." + name + ".tx", 1);
                n.Rxt = reg.Add("n." + name + ".rxtot", 1);
                n.Txt = reg.Add("n." + name + ".txtot", 1);
                nnets++;
            }
        }

        static string CStr(byte* p, int max)
        {
            int n = 0;
            while (n < max && p[n] != 0) n++;
            return B.FromBytes(new ReadOnlySpan<byte>(p, n));
        }

        void ScanDisks()
        {
            uint iter = 0;
            if (D.IOServiceGetMatchingServices(0, D.IOServiceMatching("IOBlockStorageDriver"), &iter) != 0) return;
            try
            {
                fixed (byte* plane = Libc.Z("IOService"))
                {
                    while (true)
                    {
                        uint obj = D.IOIteratorNext(iter);
                        if (obj == 0) break;
                        uint child = 0;
                        string nm = "";
                        if (D.IORegistryEntryGetChildEntry(obj, plane, &child) == 0)
                        {
                            nint p = D.IORegistryEntryCreateCFProperty(child, k.Bsd, 0, 0);
                            if (p != 0)
                            {
                                nm = D.CfToStr(p, 32);
                                D.CFRelease(p);
                            }
                            D.IOObjectRelease(child);
                        }
                        // physical disks only: skip disk images ("Virtual Interface") and idle readers
                        if (nm.Length == 0 || ndisks == MaxDisks || IsVirtual(obj) || !DiskHasIo(obj))
                        {
                            D.IOObjectRelease(obj);
                            continue;
                        }
                        var dk = new Disk { Obj = obj };
                        disks[ndisks] = dk;
                        dk.Name_.Set(nm);
                        dk.R = reg.Add("d." + nm + ".r", 1);
                        dk.W = reg.Add("d." + nm + ".w", 1);
                        dk.U = reg.Add("d." + nm + ".u", 1);
                        ndisks++;
                    }
                }
            }
            finally { D.IOObjectRelease(iter); }
        }

        /// The interface list, with the buffer grown to what sysctl says it
        /// needs (a fixed 64 KiB lost every network series on hosts with many
        /// interfaces).
        RtIter? RtIterNow()
        {
            int* mib = stackalloc int[6] { 4, 17, 0, 0, 6, 0 };
            nuint need = 0;
            if (D.Sysctl(mib, 6, null, &need, null, 0) == 0 && need > (nuint)rtbuf.Length)
                rtbuf = new byte[(int)need + (int)need / 4];
            return RtIter.Init(rtbuf);
        }

        bool IsVirtual(uint obj)
        {
            // keys made once in init (cfstr creates a string each call: it leaked
            // two per disk on every rescan)
            nint pc;
            fixed (byte* plane = Libc.Z("IOService"))
                pc = D.IORegistryEntrySearchCFProperty(obj, plane, k.ProtoChars, 0, 3);
            if (pc == 0) return false;
            try
            {
                if (D.CFGetTypeID(pc) != D.CFDictionaryGetTypeID()) return false;
                string v = D.CfToStr(D.CFDictionaryGetValue(pc, k.PhysIc), 64);
                return v == "Virtual Interface";
            }
            finally { D.CFRelease(pc); }
        }

        bool DiskHasIo(uint obj)
        {
            if (DiskStats(obj) is not (ulong r, ulong w, _)) return false;
            return Z.SatAddU(r, w) > 0;
        }

        (ulong, ulong, ulong)? DiskStats(uint obj)
        {
            nint p = D.IORegistryEntryCreateCFProperty(obj, k.Stats, 0, 0);
            if (p == 0) return null;
            try
            {
                if (D.CFGetTypeID(p) != D.CFDictionaryGetTypeID()) return null;
                ulong r = (ulong)Math.Max(D.DictI64(p, k.BytesR) ?? 0, 0);
                ulong w = (ulong)Math.Max(D.DictI64(p, k.BytesW) ?? 0, 0);
                ulong tr = (ulong)Math.Max(D.DictI64(p, k.TimeR) ?? 0, 0);
                ulong tw = (ulong)Math.Max(D.DictI64(p, k.TimeW) ?? 0, 0);
                return (r, w, Z.SatAddU(tr, tw));
            }
            finally { D.CFRelease(p); }
        }

        // ------------------------------------------------------------ sampling

        public override void Sample(Series.Sample s)
        {
            ulong nowNs = Sys.MonoNs();
            double dt = prevNs > 0 ? (double)(nowNs - prevNs) / 1e9 : 0;
            prevNs = nowNs;
            Shared = new CollectLinux.Shared { DtS = dt };
            ulong pt = CpuNs();
            if (nowNs - lastScan > 60 * NsPerS)
            {
                lastScan = nowNs;
                try { Scan(); } catch (ZErr) { }
            }
            Mark(0, ref pt);
            SampleCpu(s);
            double* la = stackalloc double[3];
            if (D.Getloadavg(la, 3) == 3)
            {
                s.SetF(id.Load1, 100, la[0]);
                s.SetF(id.Load5, 100, la[1]);
                s.SetF(id.Load15, 100, la[2]);
            }
            Mark(1, ref pt);
            SampleMem(s, dt);
            Mark(2, ref pt);
            SampleNet(s, dt);
            Mark(3, ref pt);
            SampleDisk(s, dt);
            fs.Sample(reg, s, nowNs);
            Mark(4, ref pt);
            // IOReport sampling costs ~4.5 ms of CPU (mostly inside the Energy
            // Model driver), so it runs every 4 s; counters are cumulative, so
            // energy stays exact and the held power is the 4 s average.
            if (iorPrevNs == 0 || nowNs - iorPrevNs >= IorEveryNs) SamplePower(nowNs);
            for (int i = 0; i < powerLast.Length; i++)
                if (powerLast[i] is double w) s.SetF(powerIds[i], i == 4 ? 1u : 10u, w);
            Shared.PkgW = powerLast[0];
            Shared.GpuW[0] = powerLast[1];
            Mark(5, ref pt);
            // SMC first: the battery's SystemLoad is the fallback when PSTR
            // is missing or fails to read this sample
            SampleSmc(s);
            SampleBattery(s);
            SampleGpuMem(s);
            Mark(6, ref pt);
            if (nowNs - lastSlow >= 10 * NsPerS || lastSlow == 0)
            {
                lastSlow = nowNs;
                ReadTemps();
                ReadFans();
                battWLast = BatteryWatts();
            }
            for (int i = 0; i < nfans; i++) if (fanLast[i] is double v) s.SetF(fanIds[i], 1, v);
            if (battWId is uint bid && battWLast is double bw) s.SetF(bid, 10, bw);
            for (int i = 0; i < 4; i++) if (tempLast[i] is double v) s.SetF(id.T[i], 1, v);
            Mark(7, ref pt);
            if (thermalToken is int tok)
            {
                ulong st = 0;
                if (D.NotifyGetState(tok, &st) == 0) s.Set(id.Thermal, (long)Math.Min(st, 100UL));
            }
            Mark(8, ref pt);
            if (nowNs - lastProcs >= 30 * NsPerS || lastProcs == 0)
            {
                lastProcs = nowNs;
                ScanProcs(s);
            }
            Mark(9, ref pt);
        }

        void SampleCpu(Series.Sample s)
        {
            uint ncpu = 0;
            int* pinfo = null;
            uint cnt = 0;
            if (D.HostProcessorInfo(host, D.PROCESSOR_CPU_LOAD_INFO, &ncpu, &pinfo, &cnt) != 0) return;
            if (pinfo == null) return;
            try
            {
                int n = Math.Min((int)ncpu, ncores);
                var cur = new ulong[n][];
                for (int i = 0; i < n; i++)
                {
                    cur[i] = new ulong[4];
                    for (int j = 0; j < 4; j++) cur[i][j] = unchecked((uint)pinfo[i * 4 + j]);
                }
                if (havePrev)
                {
                    var tot = new ulong[4];
                    double e0 = 0, e1 = 0, p0 = 0, p1 = 0; // [e/p][busy,total]
                    for (int i = 0; i < n; i++)
                    {
                        var dl = new ulong[4];
                        ulong all = 0;
                        for (int j = 0; j < 4; j++)
                        {
                            dl[j] = unchecked(cur[i][j] - prev[i][j]);
                            // u32 counters wrap
                            dl[j] &= 0xffff_ffff;
                            tot[j] += dl[j];
                            all += dl[j];
                        }
                        if (all == 0) continue;
                        ulong busy = all - dl[2];
                        double pct = 100 * (double)busy / (double)all;
                        s.SetF(coreIds[i], 1, pct);
                        if (i < nE) { e0 += busy; e1 += all; }
                        else { p0 += busy; p1 += all; }
                    }
                    ulong tall = tot[0] + tot[1] + tot[2] + tot[3];
                    if (tall > 0)
                    {
                        double f = 100 / (double)tall;
                        s.SetF(id.Cpu, 10, (double)(tall - tot[2]) * f);
                        s.SetF(id.Usr, 1, (double)tot[0] * f);
                        s.SetF(id.Sys, 1, (double)tot[1] * f);
                        s.SetF(id.Nice, 1, (double)tot[3] * f);
                        // ticks are 1/100 s
                        Shared.BusyUs = (double)(tall - tot[2]) * 10000;
                    }
                    if (nE > 0 && e1 > 0) s.SetF(id.CpuE, 1, 100 * e0 / e1);
                    if (nE > 0 && p1 > 0) s.SetF(id.CpuP, 1, 100 * p0 / p1);
                }
                for (int i = 0; i < n; i++) prev[i] = cur[i];
                havePrev = true;
            }
            finally
            {
                D.VmDeallocate(D.MachTaskSelf(), (nuint)pinfo, (nuint)cnt * sizeof(int));
            }
        }

        void SampleMem(Series.Sample s, double dt)
        {
            D.VmStats64 vm = default;
            uint cnt = (uint)(sizeof(D.VmStats64) / sizeof(int));
            if (D.HostStatistics64(host, D.HOST_VM_INFO64, &vm, &cnt) == 0)
            {
                ulong pg = page;
                ulong app = Z.SatSubU(vm.InternalPageCount, vm.PurgeableCount) * pg;
                ulong wired = (ulong)vm.WireCount * pg;
                ulong compressed = (ulong)vm.CompressorPageCount * pg;
                ulong used = app + wired + compressed;
                ulong cache = ((ulong)vm.ExternalPageCount + vm.PurgeableCount) * pg;
                s.Set(id.Mtotal, (long)(memTotal >> 20));
                s.Set(id.Mused, (long)(used >> 20));
                s.Set(id.Mavail, (long)(Z.SatSubU(memTotal, used) >> 20));
                s.Set(id.Mcache, (long)(cache >> 20));
                s.Set(id.Mapp, (long)(app >> 20));
                s.Set(id.Mwired, (long)(wired >> 20));
                s.Set(id.Mcomp, (long)(compressed >> 20));
                s.Set(id.Mfree, (long)(((ulong)vm.FreeCount + vm.SpeculativeCount) * pg >> 20));
                if (prevVm is D.VmStats64 p && dt > 0)
                {
                    s.SetF(id.Swin, 1, Parse.Sig((double)Z.SatSubU(vm.Swapins, p.Swapins) / dt, 2));
                    s.SetF(id.Swout, 1, Parse.Sig((double)Z.SatSubU(vm.Swapouts, p.Swapouts) / dt, 2));
                    s.SetF(id.Majflt, 1, Parse.Sig((double)Z.SatSubU(vm.Pageins, p.Pageins) / dt, 2));
                }
                prevVm = vm;
            }
            D.XswUsage xs = default;
            nuint len = (nuint)sizeof(D.XswUsage);
            int rc;
            fixed (byte* nm = Libc.Z("vm.swapusage")) rc = D.Sysctlbyname(nm, &xs, &len, null, 0);
            if (rc == 0)
            {
                s.Set(id.Swtotal, (long)(xs.Total >> 20));
                s.Set(id.Swused, (long)(xs.Used >> 20));
            }
        }

        void SampleNet(Series.Sample s, double dt)
        {
            if (nnets == 0) return;
            var it = RtIterNow();
            if (it == null) return;
            while (it.Next() is RtIter.Entry e)
            {
                for (int i = 0; i < nnets; i++)
                {
                    var n = nets[i];
                    if (n.Index != e.Index || !n.Seen) continue;
                    if (n.Prev is (ulong p0, ulong p1) && dt > 0 && e.Ibytes >= p0 && e.Obytes >= p1)
                    {
                        s.SetF(n.Rx, 1, Parse.Sig((double)(e.Ibytes - p0) / 1024 / dt, 2));
                        s.SetF(n.Tx, 1, Parse.Sig((double)(e.Obytes - p1) / 1024 / dt, 2));
                    }
                    n.Prev = (e.Ibytes, e.Obytes);
                    s.Set(n.Rxt, (long)(e.Ibytes >> 20));
                    s.Set(n.Txt, (long)(e.Obytes >> 20));
                }
            }
        }

        void SampleDisk(Series.Sample s, double dt)
        {
            for (int i = 0; i < ndisks; i++)
            {
                var dk = disks[i];
                if (DiskStats(dk.Obj) is not (ulong c0, ulong c1, ulong c2)) continue;
                if (dk.Prev is (ulong p0, ulong p1, ulong p2) && dt > 0)
                {
                    s.SetF(dk.R, 1, Parse.Sig((double)Z.SatSubU(c0, p0) / 1024 / dt, 2));
                    s.SetF(dk.W, 1, Parse.Sig((double)Z.SatSubU(c1, p1) / 1024 / dt, 2));
                    s.SetF(dk.U, 1, Math.Min(100, (double)Z.SatSubU(c2, p2) / 1e7 / dt));
                }
                dk.Prev = (c0, c1, c2);
            }
        }

        void SamplePower(ulong nowNs)
        {
            var r = ior;
            if (r == null) return;
            nint cur = r.CreateSamples(iorSub, iorChans, 0);
            if (cur == 0) return;
            nint prevS = iorPrev;
            ulong prevSNs = iorPrevNs;
            iorPrev = cur;
            iorPrevNs = nowNs;
            if (prevS == 0) return;
            try
            {
                double dt = (double)(nowNs - prevSNs) / 1e9;
                if (dt <= 0) return;
                nint delta = r.CreateSamplesDelta(prevS, cur, 0);
                if (delta == 0) return;
                try
                {
                    nint arr = D.CFDictionaryGetValue(delta, k.Channels);
                    if (arr == 0) return;
                    double cpuJ = 0, gpuJ = 0, aneJ = 0, dramJ = 0, gpuBusy = 0, gpuAll = 0, gpu0J = 0;
                    bool haveGpuEnergy = false;
                    long n = D.CFArrayGetCount(arr);
                    for (long i = 0; i < n; i++)
                    {
                        nint it = D.CFArrayGetValueAtIndex(arr, (nint)i);
                        if (it == 0) continue;
                        string grp = D.CfToStr(r.ChannelGetGroup(it), 32);
                        string name = D.CfToStr(r.ChannelGetChannelName(it), 64);
                        if (grp == "Energy Model")
                        {
                            // skip the per-state "DTL" breakdowns quickly
                            if (B.IndexOf(name, "DTL") >= 0) continue;
                            string unit = D.CfToStr(r.ChannelGetUnitLabel(it), 8);
                            double j = EnergyJ((double)r.SimpleGetIntegerValue(it, 0), unit);
                            if (name == "CPU Energy") cpuJ += j;
                            else if (name == "GPU Energy") { gpuJ += j; haveGpuEnergy = true; }
                            else if (B.StartsWith(name, "GPU") && !B.StartsWith(name, "GPU SRAM")) gpu0J += j;
                            else if (B.StartsWith(name, "ANE")) aneJ += j;
                            else if (B.StartsWith(name, "DRAM")) dramJ += j;
                        }
                        else if (grp == "GPU Stats" && name == "GPUPH")
                        {
                            int sc = r.StateGetCount(it);
                            for (int kk = 0; kk < sc; kk++)
                            {
                                double res = (double)r.StateGetResidency(it, kk);
                                string st = D.CfToStr(r.StateGetNameForIndex(it, kk), 32);
                                gpuAll += res;
                                if (st != "OFF" && st != "IDLE" && st != "DOWN") gpuBusy += res;
                            }
                        }
                    }
                    if (!haveGpuEnergy) gpuJ = gpu0J;
                    powerLast[0] = cpuJ / dt;
                    powerLast[1] = gpuJ / dt;
                    powerLast[2] = aneJ / dt;
                    powerLast[3] = dramJ / dt;
                    powerLast[4] = gpuAll > 0 ? 100 * gpuBusy / gpuAll : null;
                }
                finally { D.CFRelease(delta); }
            }
            finally { D.CFRelease(prevS); }
        }

        /// SMC power keys (as macmon reads them): PSTR = whole-system power,
        /// PDBR (M1-M4) or PBwo (M5) = built-in display backlight. Both are
        /// instantaneous watts, read every sample.
        void InitSmc()
        {
            var sm = D.Smc.Open();
            if (sm == null) return;
            smcSys = sm.KeyInfo(D.Fourcc("PSTR"));
            foreach (var key in new[] { "PDBR", "PBwo" })
            {
                if (sm.KeyInfo(D.Fourcc(key)) is (uint, uint) inf)
                {
                    smcDispKey = D.Fourcc(key);
                    smcDisp = inf;
                    break;
                }
            }
            // kept open even without power keys: fans and the sensors panel use it
            smc = sm;
        }

        void SampleSmc(Series.Sample s)
        {
            sysFromSmc = false;
            var sm = smc;
            if (sm == null) return;
            if (smcSys is (uint, uint) inf && sm.ReadFloat(D.Fourcc("PSTR"), inf) is float w)
            {
                if (w > 0)
                {
                    s.SetF(id.PSys, 10, w);
                    sysFromSmc = true;
                }
            }
            if (smcDisp is (uint, uint) di && sm.ReadFloat(smcDispKey, di) is float dw)
            {
                if (dw >= 0) s.SetF(id.PDisp, 10, dw);
            }
        }

        /// Unified memory the GPU has in use / has allocated (bytes -> MiB).
        void SampleGpuMem(Series.Sample s)
        {
            if (agx == 0) return;
            nint ps = D.IORegistryEntryCreateCFProperty(agx, kPerf, 0, 0);
            if (ps == 0) return;
            try
            {
                if (D.CFGetTypeID(ps) != D.CFDictionaryGetTypeID()) return;
                if (D.DictI64(ps, kGin) is not long used) return;
                if (D.DictI64(ps, kGalloc) is not long alloc) return;
                if (used < 0 || alloc <= 0) return;
                s.Set(id.Gmem, used >> 20);
                s.Set(id.Gmemt, alloc >> 20);
            }
            finally { D.CFRelease(ps); }
        }

        void SampleBattery(Series.Sample s)
        {
            if (batt == 0) return;
            nint t = D.IORegistryEntryCreateCFProperty(batt, k.Telemetry, 0, 0);
            if (t != 0)
            {
                try
                {
                    if (D.CFGetTypeID(t) == D.CFDictionaryGetTypeID())
                    {
                        if (!sysFromSmc && D.DictI64(t, k.SysLoad) is long mw && mw > 0) s.SetF(id.PSys, 10, (double)mw / 1000);
                    }
                }
                finally { D.CFRelease(t); }
            }
            long? cur = Prop(k.CurCap);
            long? max = Prop(k.MaxCap);
            if (cur != null && max != null && max.Value > 0) s.SetF(id.Batt, 1, 100 * (double)cur.Value / (double)max.Value);
            if (Prop(k.Ext) is long e) s.Set(id.Ac, e);
        }

        long? Prop(nint key)
        {
            nint p = D.IORegistryEntryCreateCFProperty(batt, key, 0, 0);
            if (p == 0) return null;
            try { return D.CfToI64(p); }
            finally { D.CFRelease(p); }
        }

        /// Fans from the SMC: F<n>Ac (actual rpm), F<n>Mn / F<n>Mx (limits).
        void InitFans()
        {
            var sm = smc;
            if (sm == null) return;
            long n = 0;
            if (sm.KeyInfo(D.Fourcc("FNum")) is (uint, uint) fi) n = Sys.ClampUsize(sm.ReadValue(D.Fourcc("FNum"), fi) ?? 0, MaxFans);
            for (int i = 0; i < Math.Min(n, MaxFans); i++)
            {
                uint key = D.Fourcc("F" + Z.D(i) + "Ac");
                if (sm.KeyInfo(key) is not (uint, uint) inf) continue;
                if (!D.Smc.NumericType(inf)) continue;
                int kx = nfans;
                fanInfo[kx] = inf;
                fanIds[kx] = reg.Add("fan." + Z.D(kx), 1);
                char[] lim = { 'x', 'n' };
                for (int j = 0; j < 2; j++)
                {
                    uint lk = D.Fourcc("F" + Z.D(i) + "M" + lim[j]);
                    if (sm.KeyInfo(lk) is not (uint, uint) li) continue;
                    double? v = sm.ReadValue(lk, li);
                    if (j == 0) fanMax[kx] = v; else fanMin[kx] = v;
                }
                nfans++;
            }
        }

        void ReadFans()
        {
            var sm = smc;
            if (sm == null) return;
            for (int i = 0; i < nfans; i++)
            {
                // Zig reads F<k>Ac with the fan's slot number, not its SMC index
                uint key = D.Fourcc("F" + Z.D(i) + "Ac");
                double? v = sm.ReadValue(key, fanInfo[i]);
                fanLast[i] = v is double x ? (x >= 0 && x < 30000 ? x : null) : null;
            }
        }

        /// Battery power: + charging, - discharging (Voltage mV x Amperage mA).
        double? BatteryWatts()
        {
            if (batt == 0) return null;
            if (Prop(bk.Voltage) is not long v) return null;
            if (Prop(bk.Amperage) is not long a) return null;
            return (double)v * (double)a / 1e6;
        }

        Sensors.Battery? Battery(Series.Sample s)
        {
            if (batt == 0) return null;
            var b = new Sensors.Battery();
            long? cur = Prop(k.CurCap);
            long? max = Prop(k.MaxCap);
            if (cur != null && max != null && max.Value > 0) b.Pct = 100 * (double)cur.Value / (double)max.Value;
            static double? F(long? v) => v is long y ? (double)y : null;
            b.Cycles = F(Prop(bk.Cycles));
            b.DesignCycles = F(Prop(bk.DesignCycles));
            if (Prop(bk.Voltage) is long vv) b.Volts = (double)vv / 1000;
            if (Prop(bk.Amperage) is long aa) b.Amps = (double)aa / 1000;
            if (b.Volts != null && b.Amps != null) b.Watts = b.Volts.Value * b.Amps.Value;
            bool ext = (Prop(k.Ext) ?? 0) != 0;
            bool charging = (Prop(bk.Charging) ?? 0) != 0;
            bool full = (Prop(bk.Full) ?? 0) != 0;
            b.State = charging ? "charging" : full ? "full" : ext ? "on AC, not charging" : "discharging";
            long? mins = charging ? Prop(bk.ToFull) : !ext ? Prop(bk.ToEmpty) : null;
            if (mins is long tm && tm > 0 && tm < 65535) b.Minutes = (double)tm;
            nint dd = D.IORegistryEntryCreateCFProperty(batt, bk.Data, 0, 0);
            if (dd != 0)
            {
                try
                {
                    if (D.CFGetTypeID(dd) == D.CFDictionaryGetTypeID())
                    {
                        long? design = D.DictI64(dd, bk.DesignCap);
                        long? raw = D.DictI64(dd, bk.RawMax) ?? D.DictI64(dd, bk.Nominal);
                        b.DesignMah = F(design);
                        b.FullMah = F(raw);
                        if (design != null && raw != null && design.Value > 0) b.Health = 100 * (double)raw.Value / (double)design.Value;
                    }
                }
                finally { D.CFRelease(dd); }
            }
            nint ad = D.IORegistryEntryCreateCFProperty(batt, bk.Adapter, 0, 0);
            if (ad != 0)
            {
                try
                {
                    if (ext && D.CFGetTypeID(ad) == D.CFDictionaryGetTypeID()) b.AdapterW = F(D.DictI64(ad, bk.Watts));
                }
                finally { D.CFRelease(ad); }
            }
            // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
            if (Prop(bk.Temp) is long tt) b.Temp = (double)tt / 100;
            else if (s.Get(id.T[3]) != Series.MISSING) b.Temp = (double)s.Get(id.T[3]);
            return b;
        }

        static string KeyText(uint key)
        {
            Span<byte> kb = stackalloc byte[4];
            BinaryPrimitives.WriteUInt32BigEndian(kb, key);
            return B.FromBytes(kb);
        }

        /// Every SMC temperature, power, voltage and current key, once (about
        /// 0.4 s on an M1 Pro: 2000+ keys, one call each).
        void EnumerateSmc()
        {
            smcEnumerated = true;
            var sm = smc;
            if (sm == null) return;
            uint n = sm.KeyCount();
            for (uint i = 0; i < n && i < 8192; i++)
            {
                if (sm.KeyAt(i) is not uint key) continue;
                string kb = KeyText(key);
                if (Sensors.SmcGroup(kb) is not (string group, string what)) continue;
                if (sm.KeyInfo(key) is not (uint, uint) inf) continue;
                if (!D.Smc.NumericType(inf)) continue;
                if (sm.ReadValue(key, inf) is not double v) continue;
                bool rail = kb[0] != 'T';
                if (!SmcPlausible(kb[0], v)) continue;
                smcList.Add(new SmcKey { Key = key, Info = inf, Group = group, What = what, Value = v, Rail = rail });
            }
            smcTempsNs = Sys.MonoNs();
        }

        /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`). SMC
        /// reads cost about 90 us each and there are hundreds of keys, so each
        /// refresh (at most every 4 s, however many clients ask) re-reads a
        /// slice of them in turn: 40 temperatures and 8 rails, about 4 ms.
        public override void SensorList(Codec.Buf output, Series.Sample s)
        {
            if (!smcEnumerated) EnumerateSmc();
            ulong now = Sys.MonoNs();
            if (Z.SatSubU(now, smcTempsNs) >= 4 * NsPerS)
            {
                smcTempsNs = now;
                if (smc is D.Smc sm)
                {
                    int n = smcList.Count;
                    int ntemp = 0, nrail = 0, i = 0;
                    // temperatures from one cursor, rails from the other
                    while (i < n && ntemp < 40)
                    {
                        i++;
                        smcTcur = (smcTcur + 1) % n;
                        var kk = smcList[smcTcur];
                        if (kk.Rail) continue;
                        kk.Value = sm.ReadValue(kk.Key, kk.Info);
                        ntemp++;
                    }
                    i = 0;
                    while (i < n && nrail < 8)
                    {
                        i++;
                        smcRcur = (smcRcur + 1) % n;
                        var kk = smcList[smcRcur];
                        if (!kk.Rail) continue;
                        kk.Value = sm.ReadValue(kk.Key, kk.Info);
                        nrail++;
                    }
                }
            }
            foreach (var kk in smcList)
            {
                string kb = KeyText(kk.Key);
                string label = kb;
                if (kk.What.Length > 0)
                {
                    string t = kk.What + " " + kb; // bufPrint into 48 bytes, else the key
                    if (t.Length <= 48) label = t;
                }
                string unit = kb[0] switch { 'T' => "C", 'P' => "W", 'V' => "V", _ => "A" };
                double? v = kk.Value is double x ? (SmcPlausible(kb[0], x) ? x : null) : null;
                Sensors.WriteRow(output, kk.Group, label, unit, v, null);
            }
            for (int i = 0; i < nfans; i++)
            {
                string lb = "Fan " + Z.D(i + 1);
                Sensors.WriteRow(output, "fans", lb.Length <= 16 ? lb : "Fan", "rpm", fanLast[i], fanMax[i]);
            }
            if (Battery(s) is Sensors.Battery b) b.Write(output);
        }

        /// A HID temperature worth keeping: NaN fails every comparison, so it
        /// is tested the positive way (it reached @intFromFloat before).
        public static bool PlausibleTemp(double v) => v > 0 && v <= 150;

        void ReadTemps()
        {
            var h = hid;
            if (h == null) return;
            var sum = new double[4];
            var max = new double[] { -1000, -1000, -1000, -1000 };
            var cnt = new double[4];
            for (int i = 0; i < ntemps; i++)
            {
                var t = temps[i];
                nint ev = h.ServiceCopyEvent(t.Svc, 15, 0, 0);
                if (ev == 0) continue;
                try
                {
                    double v = h.EventGetFloatValue(ev, 15 << 16);
                    if (!PlausibleTemp(v)) continue;
                    int kx = (int)t.Kind;
                    sum[kx] += v;
                    cnt[kx] += 1;
                    max[kx] = Math.Max(max[kx], v);
                }
                finally { D.CFRelease(ev); }
            }
            for (int kx = 0; kx < 4; kx++)
            {
                // CPU: hottest die sensor (matches what throttling reacts to); others: average
                tempLast[kx] = cnt[kx] == 0 ? null : kx == 0 ? max[kx] : sum[kx] / cnt[kx];
            }
        }

        void ScanProcs(Series.Sample s)
        {
            // sized from the kernel's count: a fixed 8192-entry buffer cut the
            // list (and the counts) on hosts with more processes
            int np = D.ListAllPids(ref pids);
            if (np == 0) return;
            long n = np;
            var ag = new long[3];
            byte* nb = stackalloc byte[64];
            for (int i = 0; i < np; i++)
            {
                int kk = D.ProcName(pids[i], nb, 64);
                if (kk <= 0) continue;
                if (CollectLinux.AgentKind(B.FromBytes(new ReadOnlySpan<byte>(nb, kk))) is int a) ag[a] += 1;
            }
            s.Set(id.Procs, n);
            for (int i = 0; i < 3; i++) s.Set(id.Ag[i], ag[i]);
        }

        /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
        public override void Info(Codec.Buf output)
        {
            output.Text("os=macos\n");
            fs.Info(output);
            output.Text("cpu=" + cpuName.Get() + "\ncores=" + Z.D(ncores) + "\n");
            if (nE > 0) output.Text("cores.e=" + Z.D(nE) + "\n");
            long* bt = stackalloc long[2] { 0, 0 }; // struct timeval
            nuint bl = 16;
            int rc;
            fixed (byte* nm = Libc.Z("kern.boottime")) rc = D.Sysctlbyname(nm, bt, &bl, null, 0);
            if (rc == 0 && bt[0] > 0) output.Text("boot=" + Z.D(bt[0]) + "\n");
            if (ior != null) output.Text("gpu.m0=" + cpuName.Get() + " GPU\n");
            for (int i = 0; i < nnets; i++)
            {
                var n = nets[i];
                output.Text("if." + n.Name_.Get() + "=" + n.Kind.Get() + "\n");
                if (Sys.Ipv4Of(n.Name_.Get()) is string a) output.Text("addr." + n.Name_.Get() + "=" + a + "\n");
            }
            if (ior == null) output.Text("note.power=IOReport unavailable\n");
            for (int i = 0; i < nfans; i++)
            {
                output.Text("fan." + Z.D(i) + "=Fan " + Z.D(i + 1) + "\n");
                if (fanMax[i] is double x) output.Text("fan." + Z.D(i) + ".max=" + Z.D(x, 0) + "\n");
            }
            if (smc != null || batt != 0) output.Text("sensors=1\n");
        }
    }

    static bool WantChannel(string name)
    {
        if (B.IndexOf(name, "DTL") >= 0) return false;
        return name == "CPU Energy" || name == "GPU Energy" || name == "GPUPH" || B.StartsWith(name, "ANE") ||
            B.StartsWith(name, "DRAM") || name == "GPU0";
    }

    static double EnergyJ(double v, string unit)
    {
        if (unit == "mJ") return v / 1e3;
        if (unit == "uJ") return v / 1e6;
        if (unit == "nJ") return v / 1e9;
        return v / 1e3;
    }

    /// Sensor product name -> kind, for Apple Silicon generations seen so far:
    /// M1/M1 Pro "PMU tdie*" (CPU die) and "PMU TP*g" (GPU); M2+ "pACC/eACC MTR
    /// Temp Sensor*" and "GPU MTR Temp Sensor*"; "NAND CH0 temp"; "gas gauge battery".
    public static TempKind? ClassifyTemp(string name)
    {
        if (B.StartsWith(name, "PMU tdie") || B.IndexOf(name, "ACC MTR Temp") >= 0) return TempKind.Cpu;
        if (B.StartsWith(name, "GPU MTR Temp")) return TempKind.Gpu;
        if (B.StartsWith(name, "PMU TP") && name.Length > 6 && name[name.Length - 1] == 'g') return TempKind.Gpu;
        if (B.StartsWith(name, "NAND")) return TempKind.Ssd;
        if (name == "gas gauge battery") return TempKind.Batt;
        return null;
    }

    /// Walks sysctl NET_RT_IFLIST2 RTM_IFINFO2 messages (struct if_msghdr2 with
    /// struct if_data64 at offset 32: ibytes at +64, obytes at +72).
    sealed class RtIter
    {
        byte[] buf = Array.Empty<byte>();
        int len;
        int pos;

        public struct Entry { public uint Index; public uint Flags; public ulong Ibytes; public ulong Obytes; }

        public static RtIter? Init(byte[] buf)
        {
            int* mib = stackalloc int[6] { 4, 17, 0, 0, 6, 0 }; // CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0
            nuint l = (nuint)buf.Length;
            fixed (byte* p = buf)
                if (D.Sysctl(mib, 6, p, &l, null, 0) != 0) return null;
            return new RtIter { buf = buf, len = (int)l };
        }

        public Entry? Next()
        {
            while (pos + 4 <= len)
            {
                var msg = buf.AsSpan(pos, len - pos);
                int mlen = BinaryPrimitives.ReadUInt16LittleEndian(msg);
                if (mlen < 4 || mlen > msg.Length) return null;
                pos += mlen;
                if (msg[3] != 0x12 || mlen < 32 + 80) continue; // RTM_IFINFO2
                return new Entry
                {
                    Flags = BinaryPrimitives.ReadUInt32LittleEndian(msg.Slice(8)),
                    Index = BinaryPrimitives.ReadUInt16LittleEndian(msg.Slice(12)),
                    Ibytes = BinaryPrimitives.ReadUInt64LittleEndian(msg.Slice(32 + 64)),
                    Obytes = BinaryPrimitives.ReadUInt64LittleEndian(msg.Slice(32 + 72)),
                };
            }
            return null;
        }
    }
}
